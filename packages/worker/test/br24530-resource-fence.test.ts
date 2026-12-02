import { Miniflare } from "miniflare";
import { realpathSync } from "node:fs";
import { afterAll, beforeAll, beforeEach, describe, expect, it } from "vitest";
import { ExecutionStateSchema } from "@bridge/contracts";
import { executorRequest } from "./executor-fixture";

/**
 * BR#24530 — a task that cannot complete for RESOURCES must SAY SO and
 * escalate (Ray directive 2026-12-01). The per-workspace memory ceiling
 * (systemd MemoryMax + OOMPolicy=continue on the bridge-worker unit) turns
 * an oversized build into a named terminal receipt: the worker reads its own
 * cgroup's memory.events oom/oom_kill counters around the run and stamps the
 * typed resource cause (Rust: resource_fence_cause — kernel deltas only).
 * The hub then, end to end through REAL doors (/execution begin→quiesce→
 * stopped→finalize, /admin.resource_waits_sweep, /admin.hold_ttl_sweep,
 * /ask.answer, /events):
 *
 *  (1) release: a resource-class finalize NEVER re-enters plain todo churn —
 *      no failure charge (a bigger model under the same wall changes
 *      nothing), and the card parks on the typed resource wait
 *      (meta.execution_wait {kind:"resource"}) held from dispatch by
 *      isExecutionWait; the audited resource_fence_release signal carries
 *      the ceiling/headroom numbers, and the fence counts as launch-circuit
 *      evidence (watchdog.launch_fence);
 *  (2) cadence: sweepResourceWaits re-enters the card on the bounded retry
 *      window (ONE fresh dispatch generation per window — never a hot loop
 *      against the starved host), visible in the sweep's own census and the
 *      hold census (pin resource_wait under independent_wait);
 *  (3) escalation: once the retry budget is spent, ONE human_decision ask
 *      with the ceiling/headroom numbers is minted and bound to the card;
 *      the ask's typed answer owns the exit — resume releases now, hold
 *      re-arms one window. A plain failure never parks a resource wait.
 */

let mf: Miniflare;
let ns: any;
let hubName = "bootstrap";
let serial = 0;

async function post<T = Record<string, unknown>>(op: string, body: object): Promise<{ status: number; data: T & { error?: string } }> {
  const target = await ns.get(ns.idFromName(hubName));
  const r = await target.fetch(`https://kb/${op}`, { method: "POST", headers: { "content-type": "application/json", "x-kb-admin": "1" }, body: JSON.stringify(executorRequest(body)) });
  return { status: r.status, data: await r.json() as T & { error?: string } };
}

beforeAll(async () => {
  const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
  mf = new Miniflare({ workers: [{ name: "main", scriptPath: bundle, modulesRoot: bundle.slice(0, bundle.lastIndexOf("/")), modules: true, compatibilityDate: "2025-09-06", durableObjects: { HUB: { className: "FlowsHub", useSQLite: true }, KB: { className: "KnowledgeHub", useSQLite: true } } }] });
  ns = await (mf as any).getDurableObjectNamespace("KB");
});

beforeEach(async () => { hubName = `br24530-scenario-${++serial}`; });
afterAll(async () => { await mf?.dispose(); });

const events = async () => {
  const target = await ns.get(ns.idFromName(hubName));
  const r = await target.fetch("https://kb/events?since=0&limit=500", { method: "GET" });
  return ((await r.json()) as any).events ?? [];
};
const signals = async (op: string) => (await events()).filter((e: any) => e.op === op);

const card = async (id: string) => (await post<any>("get", { id })).data;
const cardMeta = async (id: string) => (await card(id))?.meta ?? {};
const cardStatus = async (id: string) => String((await card(id))?.status ?? "");
const sweepResource = async (now?: number) => (await post<{ census: any }>("admin.resource_waits_sweep", now ? { now } : {})).data?.census ?? {};
const holdSweep = async () => (await post<{ census: any }>("admin.hold_ttl_sweep", {})).data?.census ?? {};
const settingsMap = async () => (await post<{ settings: Record<string, any> }>("admin.settings_get", {})).data?.settings ?? {};

const GIB = 1024 ** 3;
const CEILING = 8 * GIB;
const evidenceLine = `memory fence: memcg oom 0→3 (oom_kill 0→1) under MemoryMax ${CEILING} bytes`;

/** A gateway (memory facts advertised) + one qualified todo card. The
 *  advertise's memory block is the additive wire shape the Rust gateway
 *  emits — parsing it end-to-end is part of the contract. */
async function fencedCard() {
  const name = `fence-host-${++serial}`;
  const gateway = (await post<{ secret: string }>("admin.mint", { label: name, tags: ["gateway"] })).data;
  const identity = (await post<{ token_id: string }>("auth.identify", { bearer: gateway.secret })).data;
  await post("agent.provision", { label: `${name}/worker`, actor: name });
  const base = { actor: name, token_id: identity.token_id, gateway: true, agent: `${name}/worker`, session: `dispatch-${name}` };
  const advertised = await post("execution", { ...base, id: "gateway", command_id: "advertise", command: { kind: "advertise", capabilities: {
    tier: "large", backend: "opencode", model: "test/fixture", tools: ["git"], environment: ["linux"], capacity: 4,
    worker: { kind: "provisioned", label: `${name}/worker` },
    memory: { total_bytes: 32 * GIB, swap_bytes: 16 * GIB, session_ceiling_bytes: CEILING },
  } } });
  expect(advertised.status, JSON.stringify(advertised.data)).toBeLessThan(500);
  const task = (await post<{ id: string }>("create", { actor: name, type: "task", title: `Memory-fenced build ${serial}`, project: "bridge", roles: ["impl"], qualified: true })).data;
  return { id: String(task.id), auth: { ...base, id: task.id }, name };
}

/** One full runtime episode on a card whose terminal receipt either NAMES
 *  the memory fence (kernel evidence, ceiling) or fails plainly. Returns
 *  the finalize response (the reduced execution state + task_status). */
async function fencedAttempt(auth: object, name: string, attempt: string, resource = true) {
  expect((await post("transition", { ...auth, to: "in_progress" })).data.error).toBeUndefined();
  expect((await post("execution", { ...auth, command_id: `begin-${attempt}`, command: { kind: "begin", attempt_id: attempt, worker: `${name}/worker`, action_budget_ms: 60_000 } })).data.error).toBeUndefined();
  const state = ExecutionStateSchema.parse((await post("execution", { ...auth, command_id: `inspect-${attempt}`, command: { kind: "inspect" } })).data);
  const fence = { generation: state.attempt?.generation ?? 1, attempt_id: attempt };
  const command = (command_id: string, cmd: object) => post("execution", { ...auth, command_id, command: { ...fence, ...cmd } });
  await command(`quiesce-${attempt}`, { kind: "quiesce", writers: "process_group_empty" });
  const outcome: any = resource
    ? { kind: "failed", exit_code: 137, stdout_tail: "", stderr_tail: "linker: signal 9 (Killed)",
        resource: { class: "memory_ceiling", ceiling_bytes: CEILING, total_memory_bytes: 48 * GIB, evidence_line: evidenceLine, at_ms: Date.now() } }
    : { kind: "failed", exit_code: 1, stdout_tail: "", stderr_tail: "build failed: missing symbol" };
  await command(`stopped-${attempt}`, { kind: "stopped", writers: "process_group_empty", outcome });
  const finalize = await command(`finalize-${attempt}`, { kind: "finalize", writers: "process_group_empty", outcome });
  expect(finalize.status, JSON.stringify(finalize.data)).toBeLessThan(500);
  return finalize.data as any;
}

/** Advance the clock past the card's retry window and run the sweep. */
async function releaseRetryWindow(id: string) {
  const meta = await cardMeta(id);
  const retryAt = Number(meta.execution_wait?.retry_at ?? 0);
  expect(retryAt, "the parked card carries a retry_at").toBeGreaterThan(0);
  return await sweepResource(retryAt + 1_000);
}

describe("BR#24530 — resource-class releases say so and escalate", () => {
  it("(1) a resource-fenced finalize parks the card on the typed resource wait — no failure charge, audit carries the ceiling, launch circuit counts it", async () => {
    const { id, auth, name } = await fencedCard();
    const finalize = await fencedAttempt(auth, name, "r1");
    // the typed wait, not a plain release
    expect(finalize.task_status, "the response parks the card todo on the resource wait").toBe("todo");
    expect(await cardStatus(id)).toBe("todo");
    const meta = await cardMeta(id);
    expect(meta.execution_wait).toMatchObject({ kind: "resource" });
    expect(Number(meta.execution_wait.retry_at)).toBeGreaterThan(Date.now());
    // the evidence is immutable on the card: class, ceiling, kernel line
    expect(meta.resource_fence).toMatchObject({
      class: "memory_ceiling", ceiling_bytes: CEILING, total_memory_bytes: 48 * GIB,
      evidence_line: evidenceLine, attempts: 1,
    });
    // no failure charge: the task did not fail on its own merits
    expect(finalize.failure_charged_generation ?? 0).toBe(0);
    // the signal row names the fence with the numbers (the loud "say so")
    const releases = (await signals("resource_fence_release")).filter((e: any) => e.artefact_id === id);
    expect(releases.length).toBe(1);
    expect(releases[0].detail).toMatchObject({ class: "memory_ceiling", ceiling_bytes: CEILING, total_memory_bytes: 48 * GIB, attempts: 1 });
    // launch-circuit evidence: the persisted fence state counted the release
    const circuit = (await settingsMap())["watchdog.launch_fence"];
    expect(Number(circuit?.consecutive ?? 0)).toBeGreaterThanOrEqual(1);
  });

  it("(2) the typed resource wait holds dispatch and is visible in the hold census (independent_wait) + the sweep's own census", async () => {
    const { id, auth, name } = await fencedCard();
    await fencedAttempt(auth, name, "r2");
    // holdTtlSweep classifies the card independent_wait — the sweep's own
    // vocabulary, never dispatchable while the cadence owns the exit
    const hold = await holdSweep();
    expect(Number(hold?.held?.independent_wait ?? 0)).toBeGreaterThanOrEqual(1);
    // the resource sweep's census names the wait as held-before-retry
    const sweep = await sweepResource();
    expect(Number(sweep?.held_waiting_retry ?? 0)).toBe(1);
    expect(sweep?.ids).toContain(id);
  });

  it("(3) past the bounded retry window the card re-enters dispatch for ONE fresh generation — then a new fence counts the episode", async () => {
    const { id, auth, name } = await fencedCard();
    await fencedAttempt(auth, name, "r3a");
    expect(Number((await cardMeta(id)).resource_fence.attempts)).toBe(1);
    // before the window: held
    const early = await sweepResource();
    expect(Number(early?.held_waiting_retry ?? 0)).toBe(1);
    expect(await cardStatus(id)).toBe("todo");
    // past the window: released exactly once (one fresh dispatch generation)
    const release = await releaseRetryWindow(id);
    expect(Number(release?.released_retry ?? 0)).toBe(1);
    const released = await cardMeta(id);
    expect(released.execution_wait).toBeUndefined();
    expect(released.resource_retry).toMatchObject({ released: "retry_cadence", attempts: 1 });
    // a second episode on the SAME card counts: attempts 2, wait re-parked
    // (never plain todo churn)
    await fencedAttempt(auth, name, "r3b");
    const second = await cardMeta(id);
    expect(Number(second.resource_fence.attempts)).toBe(2);
    expect(Number(second.resource_fence.first_seen)).toBeGreaterThan(0);
    expect(second.execution_wait?.kind).toBe("resource");
  });

  it("(4) budget spent: ONE escalation ask with the ceiling numbers is minted and holds the card; the typed answer owns the exit", async () => {
    const { id, auth, name } = await fencedCard();
    // episodes 1..3 stay under the budget (each released on its window);
    // episode 4 spends it
    for (let round = 1; round <= 3; round++) {
      await fencedAttempt(auth, name, `r4-${round}`);
      await releaseRetryWindow(id);
    }
    await fencedAttempt(auth, name, "r4-4");
    const spent = await cardMeta(id);
    expect(Number(spent.resource_fence.attempts)).toBe(4);
    // past the window with the budget spent: the escalation ask mints
    const sweep = await releaseRetryWindow(id);
    expect(Number(sweep?.held_escalated ?? 0)).toBe(1);
    const askId = String((await cardMeta(id)).resource_fence.ask_id ?? "");
    expect(askId).toMatch(/^BR#\d+$/);
    const ask = await card(askId);
    // the ask is a self-contained human brief with the numbers
    expect(String(ask.meta?.ask?.decision?.task_id ?? "")).toBe(id);
    expect(String(ask.meta?.ask?.decision?.choices?.[0]?.action ?? "")).toBe("resume");
    expect(String(ask.body_md ?? "")).toContain("8.0 GiB");
    expect(String(ask.body_md ?? "")).toContain("BRIDGE_SESSION_MEMORY_CEILING_MB");
    expect(String(ask.body_md ?? "")).toContain("Kernel evidence");
    // the card STILL holds: the open ask + the typed wait, no plain release
    expect((await cardMeta(id)).execution_wait?.kind).toBe("resource");
    expect(await cardStatus(id)).toBe("todo");
    const hold = await holdSweep();
    expect(Number(hold?.held?.independent_wait ?? 0)).toBeGreaterThanOrEqual(1);
    // answering with the recommended choice releases: the typed answer owns
    // the exit (exact-label law)
    const answered = await post("ask.answer", { id: askId, answer: "(Recommended) Raised the ceiling on the host — retry now" });
    expect(answered.status, JSON.stringify(answered.data)).toBe(200);
    const after = await sweepResource();
    expect(Number(after?.released_answered ?? 0)).toBe(1);
    expect((await cardMeta(id)).execution_wait).toBeUndefined();
    expect(await cardStatus(id)).toBe("todo");
    expect(Number((await cardMeta(id)).resource_fence.answered_ts ?? 0)).toBeGreaterThan(0);
  });

  it("(5) a HOLD answer re-arms the cadence for one window, and a plain failure never parks a resource wait", async () => {
    const { id, auth, name } = await fencedCard();
    for (let round = 1; round <= 3; round++) {
      await fencedAttempt(auth, name, `r5-${round}`);
      await releaseRetryWindow(id);
    }
    await fencedAttempt(auth, name, "r5-4");
    await releaseRetryWindow(id); // mints the ask
    const askId = String((await cardMeta(id)).resource_fence.ask_id ?? "");
    expect(askId).toMatch(/^BR#\d+$/);
    const answered = await post("ask.answer", { id: askId, answer: "Hold one more window" });
    expect(answered.status, JSON.stringify(answered.data)).toBe(200);
    const rearm = await sweepResource();
    expect(Number(rearm?.rearmed_hold ?? 0)).toBe(1);
    const rearmed = await cardMeta(id);
    expect(rearmed.execution_wait?.kind).toBe("resource");
    expect(Number(rearmed.execution_wait.retry_at ?? 0)).toBeGreaterThan(Date.now());
    expect(Number(rearmed.resource_fence.answered_ts ?? 0)).toBeGreaterThan(0);

    // the negative shape: a PLAIN failed finalize (no resource cause)
    // releases through the ordinary path — charged, no resource wait, no
    // fence evidence, no resource signal
    const plain = await fencedCard();
    const plainFinalize = await fencedAttempt(plain.auth, plain.name, "r5-plain", false);
    expect(plainFinalize.task_status).toBe("todo");
    expect(plainFinalize.failure_charged_generation).toBe(1);
    const plainMeta = await cardMeta(plain.id);
    expect(plainMeta.execution_wait).toBeUndefined();
    expect(plainMeta.resource_fence).toBeUndefined();
    expect((await signals("resource_fence_release")).filter((e: any) => e.artefact_id === plain.id).length).toBe(0);
  });
});
