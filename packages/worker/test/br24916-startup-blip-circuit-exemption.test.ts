import { Miniflare } from "miniflare";
import { existsSync, realpathSync } from "node:fs";
import { afterAll, beforeAll, beforeEach, describe, expect, it } from "vitest";
import { STARTUP_BLIP_RESULT_CLASS } from "../src/kb/core.ts";
import { ACP_STARTUP_INTERRUPT_STDERR } from "@bridge/contracts";
import { executorRequest, readyGateway } from "./executor-fixture";

/**
 * BR#24916 (fix #3) — the startup-blip circuit exemption, end to end.
 *
 * Fire #5: cards whose writer was cancelled at startup (the
 * acp_startup_interrupt class — a dispatch-path cadence fault on ONE card)
 * were re-dispatched, cancelled again, and EVERY corpse counted toward the
 * fleet launch circuit (BR#14696). Eight same-signature blips tripped the
 * breaker and parked every healthy card behind it — 33 minutes of
 * zero-throughput dispatch on a host whose environment was fine.
 *
 * The law under test: a fence whose captured terminal names the
 * acp_startup_interrupt cause class is NOT evidence about the host
 * environment. It releases the card with its own named result class
 * (startup_blip), leaves fence.consecutive untouched, arms no claim pause,
 * fires no class alarm — and the per-card cadence (contracts
 * STARTUP_INTERRUPT_ESCALATION_THRESHOLD → startup_reconcile) owns the
 * churn instead. A genuine dead launch still counts.
 */

const MIN = 60_000;

let mf: Miniflare;
let kbNs: any;
let scenario = 0;
let hubName = "bootstrap";

const kbJson = async (path: string, body?: unknown): Promise<{ status: number; body: any }> => {
  const stub: any = await kbNs.get(kbNs.idFromName(hubName));
  const res = await stub.fetch(`https://kb${path}`, {
    method: body === undefined ? "GET" : "POST",
    headers: { "content-type": "application/json", "x-kb-admin": "1" },
    body: body === undefined ? undefined : JSON.stringify(executorRequest(body)),
  });
  return { status: res.status, body: (await res.json()) as any };
};

beforeAll(async () => {
  const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
  if (!existsSync(bundle)) {
    throw new Error("bundle missing — run: npx wrangler deploy --dry-run --outdir ../../.kb-bundle (before vitest)");
  }
  mf = new Miniflare({
    workers: [{
      name: "main",
      scriptPath: bundle,
      modulesRoot: bundle.slice(0, bundle.lastIndexOf("/")),
      modules: true,
      compatibilityDate: "2025-09-06",
      durableObjects: { KB: { className: "KnowledgeHub", useSQLite: true } },
    }],
  });
  kbNs = await mf.getDurableObjectNamespace("KB");
});

// Every scenario owns its SQLite hub — fence counters, circuit state and
// pause rows must never leak between tests regardless of CI speed.
beforeEach(async () => {
  hubName = `br24916-scenario-${++scenario}`;
  await kbJson("/orient", {});
});

afterAll(async () => { await mf?.dispose(); });

/** A gateway host with a provisioned worker and a live capability advertisement. */
async function gatewayHost(label: string, capacity = 8): Promise<{ label: string; tokenId: string }> {
  const mint = await kbJson("/admin.mint", { label, tags: ["gateway"] });
  expect(mint.status, JSON.stringify(mint.body)).toBe(200);
  const identity = await kbJson("/auth.identify", { bearer: mint.body.secret });
  const call = async (path: string, body: unknown) => {
    const r = await kbJson(path, body);
    return { status: r.status, body: r.body };
  };
  await readyGateway(call, identity.body.token_id, label, capacity);
  return { label, tokenId: identity.body.token_id };
}

type Host = Awaited<ReturnType<typeof gatewayHost>>;

const exec = (host: Host, id: string, command_id: string, command: object, session?: string) =>
  kbJson("/execution", {
    actor: host.label, token_id: host.tokenId, gateway: true, agent: `${host.label}/fixture-worker`,
    ...(session ? { session } : {}), id, command_id, command,
  });

/** Create a dispatchable specimen and get it claimed by the gateway's real
 *  reserve path. Returns the claim time the fence reads (status_ts) and the
 *  reserved dispatch session. */
async function claimedCard(host: Host, n: number, title = `Startup-blip specimen ${n}`): Promise<{ id: string; session: string; status_ts: number }> {
  const created = await kbJson("/create", { type: "task", title, project: "bridge", qualified: true, roles: ["impl"] });
  expect(created.status, JSON.stringify(created.body)).toBe(200);
  const reserve = await exec(host, "gateway", `reserve-${host.label}-${n}`, { kind: "schedule", mode: "reserve" });
  expect(reserve.body, JSON.stringify(reserve.body)).toMatchObject({ kind: "reserved" });
  const id = String(reserve.body.task_id);
  const card = await kbJson("/get", { id });
  return { id, session: String(reserve.body.session), status_ts: Number(card.body.status_ts) };
}

/** A card no reserve can ever claim (an environment no host advertises), so
 *  it is safe to use as the alarm sink (the BR#23279 law, reused). */
async function blockedSink(title: string): Promise<string> {
  const created = await kbJson("/create", {
    type: "task", title, project: "bridge", qualified: true, roles: ["impl"],
    meta: { execution_requirements: { tier: "large", environment: ["offline-only"] } },
  });
  expect(created.body.status, JSON.stringify(created.body)).toBe("todo");
  return String(created.body.id);
}

async function alarmDuties(sinkId: string): Promise<any[]> {
  const rel = await kbJson("/relations", { id: sinkId });
  const childIds = (rel.body.relations as any[]).filter(r => r.relation === "child_of" && r.dir === "in").map(r => String(r.artefact_id));
  const duties: any[] = [];
  for (const cid of childIds) {
    const c = await kbJson("/get", { id: cid });
    if (c.body.meta?.machine_duty?.kind === "task-recovery" && c.body.meta?.machine_duty?.subject === sinkId) duties.push(c.body);
  }
  return duties;
}

const sweep = (now: number) => kbJson("/admin.stall_sweep", { now });

/** See the br14696 harness: keeps the watchdog transition's signal row out of
 *  the audit-pairing collapse so the classifier's exact input always exists. */
async function canary(n: number): Promise<void> {
  const r = await kbJson("/create", { type: "task", title: `BR#24916 canary ${n} (never claimed)`, qualified: true });
  expect(r.status, JSON.stringify(r.body)).toBe(200);
}

async function fenceReleaseNote(id: string): Promise<string> {
  const history = await kbJson("/get_history", { id });
  const release = (history.body.versions as any[]).filter(v => v.action === "transition" && v.data?.to === "todo")[0];
  expect(release, JSON.stringify(history.body)).toBeTruthy();
  return String(release.data.note ?? "");
}

const releaseClass = async (id: string): Promise<string | undefined> => {
  const events = await kbJson("/events?since=0&limit=500");
  const watch = (events.body.events as any[]).filter(e => e.op === "transition" && e.actor === "system:watchdog" && e.artefact_id === id);
  return watch.at(-1)?.detail?.result_class;
};

async function stats(): Promise<any> {
  const r = await kbJson("/stats", {});
  expect(r.status, JSON.stringify(r.body)).toBe(200);
  return r.body;
}

describe("BR#24916: the startup-blip circuit exemption", () => {
  it("same-signature startup blips release their cards but never advance the fleet launch circuit; a genuine dead launch still counts", async () => {
    const sink = await blockedSink("BR#24916 alarm sink");
    expect((await kbJson("/admin.settings_set", { settings: { train_alarm_sink_id: sink } })).status).toBe(200);
    const host = await gatewayHost("blip-host");

    // Three blipped launches in a row — the fire-#5 shape: each dispatch
    // begins, the writer is cancelled at startup with zero effect, and the
    // captured terminal names the interrupt class. Pre-fix these were three
    // dead-at-launch corpses; at eight the breaker parked the host.
    const blipped: string[] = [];
    for (let n = 1; n <= 3; n++) {
      const card = await claimedCard(host, n);
      const begin = await exec(host, card.id, `begin-${n}`, { kind: "begin", attempt_id: "one", worker: `${host.label}/fixture-worker`, action_budget_ms: 60_000 }, card.session);
      expect(begin.body.error).toBeUndefined();
      const stopped = await exec(host, card.id, `stop-${n}`, {
        kind: "stopped", generation: 1, attempt_id: "one", writers: "process_group_empty",
        outcome: { kind: "interrupted", exit_code: null, stdout_tail: "", stderr_tail: ACP_STARTUP_INTERRUPT_STDERR },
      }, card.session);
      expect(stopped.body.error).toBeUndefined();
      blipped.push(card.id);
    }
    // the audit-pairing optimization (see br14696) swallows the release's
    // signal row when the claim's own transition was the last mutation — a
    // cheap unrelated write in between keeps the classifier's exact input.
    await canary(1);
    await sweep(Date.now() + 3 * MIN);

    for (const id of blipped) {
      expect((await kbJson("/get", { id })).body.status).toBe("todo");
      const note = await fenceReleaseNote(id);
      expect(note).toContain("startup_interrupt — acp_startup_interrupt blip");
      expect(note).toContain("cancel-at-startup interrupt");
      expect(note).toContain("EXEMPT from the fleet launch circuit");
      // the classifier's exact input: the watchdog transition carries the class
      expect(await releaseClass(id)).toBe(STARTUP_BLIP_RESULT_CLASS);
    }
    const board = await stats();
    // THE LAW: blips are not evidence about the environment — the circuit
    // never moved (consecutive 0 / trip false → the stats key is omitted),
    // and the blip churn surfaces on its own counter instead.
    expect(board.launch_circuit).toBeUndefined();
    expect(board.startup_blips_1h).toBeGreaterThanOrEqual(3);
    // no class alarm fired — the environment fault class never saw these
    expect(await alarmDuties(sink)).toHaveLength(0);
    // the host can still claim: no claim pause armed. The specimen created
    // here is the ONLY eligible card (the blipped ones hold their backoff),
    // so this reserve doubles as the contrast corpse: a genuine dead launch
    // (no captured interrupt — the writer died before any receipt) counts
    // toward the circuit as before.
    const dead = await claimedCard(host, 4, "Dead-at-launch contrast specimen");
    await canary(2);
    await sweep(dead.status_ts + 3 * MIN);
    expect((await kbJson("/get", { id: dead.id })).body.status).toBe("todo");
    expect(await fenceReleaseNote(dead.id)).toContain("launch_failed — no first signal");
    expect(await releaseClass(dead.id)).toBe("launch_failed");
    expect((await stats()).launch_circuit).toMatchObject({ consecutive: 1, tripped: false });
  });
});
