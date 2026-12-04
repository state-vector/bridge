import { Miniflare } from "miniflare";
import { realpathSync } from "node:fs";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { executorRequest } from "./executor-fixture";

let mf: Miniflare;
let stub: { fetch: (url: string, init: RequestInit) => Promise<Response> };
let hub: (name: string) => Promise<typeof stub>;
async function post<T = Record<string, unknown>>(op: string, body: object): Promise<{ status: number; data: T & { error?: string; readiness?: { kind?: string; reason?: string } } }> {
  const r = await stub.fetch(`https://kb/${op}`, { method: "POST", headers: { "content-type": "application/json", "x-kb-admin": "1" }, body: JSON.stringify(executorRequest(body)) });
  return { status: r.status, data: await r.json() as T & { error?: string; readiness?: { kind?: string; reason?: string } } };
}
beforeAll(async () => {
  const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
  mf = new Miniflare({ workers: [{ name: "main", scriptPath: bundle, modulesRoot: bundle.slice(0, bundle.lastIndexOf("/")), modules: true, compatibilityDate: "2025-09-06", durableObjects: { HUB: { className: "FlowsHub", useSQLite: true }, KB: { className: "KnowledgeHub", useSQLite: true } } }] });
  const ns = await mf.getDurableObjectNamespace("KB");
  hub = async name => {
    const durable = await ns.get(ns.idFromName(name)) as unknown as typeof stub;
    return { fetch: (url, init) => durable.fetch(url, init) };
  };
  stub = await hub("global");
});
afterAll(async () => { await mf.dispose(); });

let serial = 0;

/** BR#25163 — live specimen (2026-12-04): a disk-floor resource hold
 * launders itself into a persistent repair_required executor start barrier
 * via the begin gate's refusal text. While the gateway sat below its
 * workspace disk floor, the begin gate threw the gateway's own fence text
 * ("gate: gateway readiness before begin: disk headroom: …"); the runner
 * classifies every "gate:" prefix as failure_class "prerequisite", so
 * nextExecutorStartBarrier minted repair_required — which persisted for
 * hours AFTER the disk crossed back over the floor (eligible=0, 73 todo
 * parked, starve watch blind, the barrier check masking the live resource
 * check). Two pins: (1) a begin during a resource hold must refuse with the
 * admission-changed retry shape (already in the recoverable set), never the
 * readiness dump; (2) a start_failed carrying the verbatim old-hub refusal
 * text stamps a bounded 60s cooldown, never a repair_required barrier. */
describe("resource-held begin refusals never fence the executor permanently", () => {
  const DISK_HOLD = "disk headroom: 5162160128 bytes free on /home/hermes/bridge-work below the 5368709120-byte floor; workspace reclamation continues";
  const INCIDENT_REASON = `gate: gateway readiness before begin: ${DISK_HOLD}`;

  async function provisioned() {
    const host = `br25163-host-${++serial}`;
    const gateway = (await post<{ secret: string }>("admin.mint", { label: host, tags: ["gateway"] })).data;
    const identity = (await post<{ token_id: string }>("auth.identify", { bearer: gateway.secret })).data;
    const worker = (await post<{ id: string; secret: string }>("agent.provision", { label: `${host}/worker`, actor: host })).data;
    const capabilities = { tier: "medium", model: "test/medium", tools: ["git"], environment: ["linux"], config_revision: "initial", worker: { kind: "provisioned", label: `${host}/worker` } };
    const auth = { actor: host, token_id: identity.token_id, gateway: true, agent: `${host}/worker`, session: `dispatch-br25163-${serial}` };
    const cmd = (command_id: string, command: object) => post("execution", { ...auth, id: "gateway", command_id, command });
    expect((await cmd("ready", { kind: "advertise", capabilities })).data.ok).toBe(true);
    return { host, auth, capabilities, cmd };
  }

  it("refuses a begin during a resource hold with the retry shape, not the readiness dump", async () => {
    const { host, auth, capabilities, cmd } = await provisioned();
    const task = (await post<{ id: string }>("create", { type: "task", title: `BR#25163 begin retry ${serial}`, roles: ["review"], qualified: true, actor: host })).data;
    const begin = (command_id: string) => post("execution", { ...auth, id: task.id, command_id, command: { kind: "begin", worker: `${host}/worker`, attempt_id: "held", action_budget_ms: 60_000 } });

    // The claim is taken while healthy — exactly the incident shape: the
    // runner holds the claim, the volume dips below the floor, then the
    // runner attempts the begin.
    expect((await post("transition", { ...auth, id: task.id, to: "in_progress" })).data.error).toBeUndefined();

    // The gateway drops below its disk floor and honestly declares the hold.
    const held = await cmd("disk-held", { kind: "advertise", capabilities: { ...capabilities, resource_hold: { reason: DISK_HOLD } } });
    expect(held.data.ok).toBe(false);
    expect(held.data.readiness).toMatchObject({ kind: "resource_held", reason: DISK_HOLD });

    // The begin refusal must carry the admission-changed retry shape —
    // the message already in the recoverable set — so the runner can never
    // classify it into a persistent prerequisite barrier.
    const refusal = await begin("begin-while-held");
    expect(refusal.data.error).toMatch(/gateway admission changed before begin; retry through the scheduler/);
    expect(refusal.data.error).not.toMatch(/gateway readiness before begin/);

    // The refusal is charge-free: the claim survives untouched (no release,
    // no watchdog abandonment) and the moment the hold clears the begin
    // succeeds with no credential or configuration change.
    expect((await post<{ status: string }>("get", { id: task.id })).data.status).toBe("in_progress");
    expect((await cmd("recovered", { kind: "advertise", capabilities })).data.ok).toBe(true);
    expect((await begin("begin-after-recovery")).data.error).toBeUndefined();
  });

  it("stamps the historical refusal text as a bounded cooldown, never repair_required", async () => {
    const { host, auth, capabilities, cmd } = await provisioned();
    const task = (await post<{ id: string }>("create", { type: "task", title: `BR#25163 barrier stamp ${serial}`, roles: ["review"], qualified: true, actor: host })).data;
    const taskAuth = { ...auth, id: task.id };
    const tcmd = (command_id: string, command: object) => post("execution", { ...taskAuth, command_id, command });
    expect((await post("transition", { ...taskAuth, to: "in_progress" })).data.error).toBeUndefined();
    expect((await tcmd("begin", { kind: "begin", worker: `${host}/worker`, attempt_id: "stamped", action_budget_ms: 60_000 })).data.error).toBeUndefined();
    await tcmd("quiet", { kind: "quiesce", generation: 1, attempt_id: "stamped", writers: "process_group_empty" });

    // The verbatim old-hub refusal text, reported by a runner that still
    // classifies every "gate:" prefix as prerequisite: the recoverable-set
    // evidence in the reason wins — a 60s cooldown, never a barrier that
    // only a refused begin could clear.
    const release = await tcmd("disk-refusal", { kind: "start_failed", stage: "begin", reason: INCIDENT_REASON, retained_work: false, failure_class: "prerequisite" });
    expect(release.data).toMatchObject({ kind: "released", barrier: { kind: "cooldown", failures: 1 } });
    expect((release.data as { barrier?: { kind?: string } }).barrier?.kind).not.toBe("repair_required");

    // The cooldown honestly holds the gateway for its window — then the
    // same unchanged credential/configuration is claimable again (the
    // fingerprint-scoped cooldown, not a repair demand).
    expect((await cmd("cooling", { kind: "advertise", capabilities })).data.ok).toBe(false);
    expect((await cmd("cooling-readiness", { kind: "advertise", capabilities })).data.readiness).toMatchObject({ kind: "cooldown" });
    expect((await cmd("config-bumped", { kind: "advertise", capabilities: { ...capabilities, config_revision: "post-incident" } })).data.ok).toBe(true);
  });
});
