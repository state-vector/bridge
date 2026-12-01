import { Miniflare } from "miniflare";
import { existsSync, readFileSync, realpathSync } from "node:fs";
import { afterAll, beforeAll, beforeEach, describe, expect, it } from "vitest";
import { executorRequest, readyGateway } from "./executor-fixture";

/**
 * BR#24504 — the BR#14696 launch-fence re-arm latch, root fix.
 *
 * The circuit block re-armed the per-host claim pause on EVERY ~1m sweep
 * evaluation while consecutive ≥ 3 (not "on every subsequent fence" as its
 * comment claimed), so until_ts was always ~5m ahead: executorReadiness and
 * the claim-grant path refused claims forever, no launch could ever happen,
 * healthyLaunch was unreachable and the circuit could NEVER reset — even
 * resume_claims was re-absorbed by the next sweep. A designed anti-churn
 * guard had become a permanent dispatch stop (live incident: circuit tripped
 * 18:17:30Z, dispatch fenced 1h+, 41 todo frozen, gateway alive and refused).
 *
 * The fix: the pause arms on the trip and re-arms ONLY on a fence that lands
 * during the sweep itself (consecutive up / last_failed_ts moved past the
 * sweep-start baseline). The trip's own window then lapses into a probe —
 * a healthy probe resets the circuit, a dead probe IS a new fence and
 * re-trips with a fresh window: one probe launch per pause window, a
 * bounded cadence, never a latch.
 *
 * Clock discipline: the sweep and the circuit take a synthetic `now`
 * (admin.stall_sweep), but the reserve path reads the REAL wall clock — so
 * trips are reaped by a PAST-dated sweep over backdated claims, which puts
 * the armed pause row's until_ts in the real past. That is the only way to
 * observe a lapsed window without sleeping the test.
 */

const MIN = 60_000;
/** The pre-fix pause reason text, exactly as the live SQLite rows carry it
 *  (the upgrade-path scenario seeds rows with this verbatim string). */
const LEGACY_REASON = "launch-fence: 3 consecutive dead-at-launch launches (BR#14696) — claims paused until a healthy launch resets the circuit";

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

const fixture = async (path: string, body: unknown): Promise<any> => {
  const stub: any = await kbNs.get(kbNs.idFromName(hubName));
  const res = await stub.fetch(`https://kb/fixture/${path}`, {
    method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body),
  });
  return await res.json();
};

beforeAll(async () => {
  const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
  if (!existsSync(bundle)) {
    throw new Error("bundle missing — run: npx wrangler deploy --dry-run --outdir ../../.kb-bundle (before vitest)");
  }
  const root = bundle.slice(0, bundle.lastIndexOf("/"));
  const rig = `import { KnowledgeHub } from "./index.js";
    export class Br24504Rig extends KnowledgeHub {
      async fetch(request) {
        const path = new URL(request.url).pathname;
        // Backdate a claim's status_ts (the fence reads it as claimedAt) AND
        // the claim-time session ping (sessionTouch stamps last_seen_ts at
        // real claim time — left alone it reads as a first signal newer than
        // the backdated claim and the card looks healthy, not dead) so a
        // past-dated sweep reaps the card dead-at-launch — the claim-liveness
        // rig's own backdate law, reused for the trip fixture.
        if (path === "/fixture/br24504-backdate-claim") {
          const { id, ts, session } = await request.json();
          this.state.storage.sql.exec("UPDATE artefacts SET status_ts=? WHERE id=?", ts, id);
          if (session) this.state.storage.sql.exec("UPDATE sessions SET last_seen_ts=? WHERE name=?", ts, session);
          return Response.json({ ok: true });
        }
        // Read the raw claim-pause row: until_ts is the re-arm evidence the
        // black-box surfaces cannot expose (readiness only says paused).
        if (path === "/fixture/br24504-pause-row") {
          const { token_id } = await request.json();
          const rows = this.state.storage.sql.exec(
            "SELECT token_id, until_ts, reason FROM executor_claim_pauses WHERE token_id=?", token_id).toArray();
          return Response.json({ row: rows[0] ?? null });
        }
        // Seed the PRE-FIX world exactly as the live hub holds it at deploy:
        // the persisted tripped watchdog.launch_fence state plus legacy
        // launch-fence pause rows (the upgrade path's starting shape).
        if (path === "/fixture/br24504-seed-legacy") {
          const { fence, rows } = await request.json();
          this.state.storage.sql.exec(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('watchdog.launch_fence', ?)", JSON.stringify(fence));
          for (const r of rows ?? []) {
            this.state.storage.sql.exec(
              "INSERT INTO executor_claim_pauses (token_id, until_ts, reason) VALUES (?,?,?) ON CONFLICT(token_id) DO UPDATE SET until_ts=excluded.until_ts, reason=excluded.reason",
              r.token_id, r.until_ts, r.reason);
          }
          return Response.json({ ok: true });
        }
        return super.fetch(request);
      }
    }
    export default {fetch(){return new Response("fixture");}};`;
  mf = new Miniflare({ modulesRoot: root, modules: [
    { type: "ESModule", path: root + "/br24504-rig.js", contents: rig },
    { type: "ESModule", path: bundle, contents: readFileSync(bundle, "utf8") },
  ], compatibilityDate: "2025-09-06", durableObjects: { KB: { className: "Br24504Rig", useSQLite: true } } });
  kbNs = await mf.getDurableObjectNamespace("KB");
});

// Every scenario owns its SQLite hub — fence counters, circuit state, settings
// and pause rows must never leak between tests regardless of CI speed.
beforeEach(async () => {
  hubName = `br24504-scenario-${++scenario}`;
  await kbJson("/orient", {});
});

afterAll(async () => { await mf?.dispose(); });

/** A gateway host with a provisioned worker and a live capability advertisement. */
async function gatewayHost(label: string, capacity = 4): Promise<{ label: string; tokenId: string }> {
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

/** A card no reserve can ever claim (an environment no host advertises) — the
 *  alarm sink, so the trip's class alarm duty has a real anchor. */
async function blockedSink(title: string): Promise<string> {
  const created = await kbJson("/create", {
    type: "task", title, project: "bridge", qualified: true, roles: ["impl"],
    meta: { execution_requirements: { tier: "large", environment: ["offline-only"] } },
  });
  expect(created.body.status).toBe("todo");
  return String(created.body.id);
}

/** The audit-pairing optimization swallows the release's signal row when the
 *  claim's own transition was the last mutation — a cheap unrelated write in
 *  between keeps the classifier's exact input present under test speed. */
async function canary(n: number): Promise<void> {
  const r = await kbJson("/create", { type: "task", title: `BR#24504 canary ${n} (never claimed)`, qualified: true });
  expect(r.status, JSON.stringify(r.body)).toBe(200);
}

/** Claim an existing todo card directly with the host's gateway credential —
 *  the durable claim→gateway binding (executor_start_claims) is what the
 *  circuit pauses, and the session never pings after claim, so the claim is
 *  provably dead-at-launch (no first signal). */
async function claimDirectly(host: Host, id: string, session: string): Promise<void> {
  const claim = await kbJson("/transition", {
    id, to: "in_progress", actor: host.label, token_id: host.tokenId, gateway: true,
    agent: `${host.label}/fixture-worker`, session, note: "direct gateway claim (BR#24504 fixture)",
  });
  expect(claim.status, JSON.stringify(claim.body)).toBeLessThan(400);
}

const sweep = (now: number) => kbJson("/admin.stall_sweep", { now });

async function stats(): Promise<any> {
  const r = await kbJson("/stats", {});
  expect(r.status, JSON.stringify(r.body)).toBe(200);
  return r.body;
}

const pauseRow = async (host: Host): Promise<{ token_id: string; until_ts: number; reason: string } | null> =>
  (await fixture("br24504-pause-row", { token_id: host.tokenId })).row ?? null;

const eventsOf = async (): Promise<any[]> =>
  ((await kbJson("/events?since=0&limit=500")).body.events ?? []) as any[];

/** Trip the circuit the honest way: three never-signaling gateway claims,
 *  backdated so a sweep at `tripNow` (a PAST synthetic clock) reaps all three
 *  at once and arms the pause with until_ts = tripNow + 5m — in the real
 *  past, so the window is observable as lapsed on the real clock. */
async function tripCircuit(host: Host, n: number, tripNow: number): Promise<void> {
  const sink = await blockedSink(`BR#24504 alarm sink ${n}`);
  expect((await kbJson("/admin.settings_set", { settings: { train_alarm_sink_id: sink } })).status).toBe(200);
  for (let i = 1; i <= 3; i++) {
    const created = await kbJson("/create", { type: "task", title: `BR#24504 dead-at-launch specimen ${n}-${i}`, project: "bridge", qualified: true, roles: ["impl"] });
    expect(created.status, JSON.stringify(created.body)).toBe(200);
    const session = `dispatch-direct-${n * 10 + i}`;
    await claimDirectly(host, String(created.body.id), session);
    expect(await fixture("br24504-backdate-claim", { id: String(created.body.id), ts: tripNow - 3 * MIN, session })).toMatchObject({ ok: true });
  }
  await canary(n);
  await sweep(tripNow);
  // the trip itself: three fences, breaker open, pause armed for 5m
  expect((await stats()).launch_circuit).toMatchObject({ consecutive: 3, tripped: true });
  const row = await pauseRow(host);
  expect(row, "the trip arms the failing host's claim pause").not.toBeNull();
  expect(Number(row!.until_ts)).toBe(tripNow + 5 * MIN);
}

describe("BR#24504: the launch circuit's pause is a bounded probe cadence, never a latch", () => {
  it("(a) a tripped circuit with no new fences does not re-arm once the pause row expires", async () => {
    const a = await gatewayHost("lapse-host-a");
    const t0 = Date.now();
    const trip = t0 - 7 * MIN; // pause until = trip + 5m = t0 - 2m: lapsed on the real clock
    await tripCircuit(a, 1, trip);

    // sweeps after the window (no in_progress work, no new fences, no healthy
    // launch) — the latch re-armed the pause on every one of these bare
    // evaluations; the fixed law must leave the expired row alone
    await sweep(t0 + 1 * MIN);
    await sweep(t0 + 2 * MIN);
    const frozen = await pauseRow(a);
    expect(frozen, "the expired row is not deleted, just never re-armed").not.toBeNull();
    expect(Number(frozen!.until_ts)).toBe(trip + 5 * MIN); // frozen, not rolled forward

    // the circuit state itself stays honest — still open until a healthy
    // launch; only the pause cadence changed, never the breaker's truth
    expect((await stats()).launch_circuit).toMatchObject({ consecutive: 3, tripped: true });

    // and the expired pause no longer fences the host: a claim is granted
    const probe = await exec(a, "gateway", "probe-a-1", { kind: "schedule", mode: "reserve" });
    expect(probe.body, JSON.stringify(probe.body)).toMatchObject({ kind: "reserved" });
  });

  it("(b) a claim granted after the lapse + a healthy first signal resets the circuit and deletes the pause rows", async () => {
    const a = await gatewayHost("reset-host-a");
    const t0 = Date.now();
    await tripCircuit(a, 1, t0 - 7 * MIN);

    // the probe claim is granted through the lapsed window
    const probe = await exec(a, "gateway", "probe-b-1", { kind: "schedule", mode: "reserve" });
    expect(probe.body, JSON.stringify(probe.body)).toMatchObject({ kind: "reserved" });
    const probeId = String(probe.body.task_id);
    const claimedAt = Number((await kbJson("/get", { id: probeId })).body.status_ts);

    // the probe run boots and signals (61s past the claim clears the
    // claim-time registration skew — the first real signal since claim)
    await kbJson("/update", { id: probeId, meta: { session_alive_ts: claimedAt + 61_000 } });
    await sweep(claimedAt + 3 * MIN);
    expect((await kbJson("/get", { id: probeId })).body.status).toBe("in_progress"); // signalled work is never fenced

    // the circuit resets, receipted: stats omits it, the pause row is gone
    expect((await stats()).launch_circuit).toBeUndefined();
    expect(await pauseRow(a)).toBeNull();
    expect((await eventsOf()).some(e => e.op === "launch_circuit_reset")).toBe(true);

    // dispatch keeps flowing through the reset host
    const again = await exec(a, "gateway", "probe-b-2", { kind: "schedule", mode: "reserve" });
    expect(again.body, JSON.stringify(again.body)).toMatchObject({ kind: "reserved" });
  });

  it("(c) a dead probe launch after the lapse increments consecutive and re-trips with a fresh window", async () => {
    const a = await gatewayHost("retrip-host-a");
    const t0 = Date.now();
    await tripCircuit(a, 1, t0 - 7 * MIN);

    // the probe claim is granted through the lapsed window — and dies without
    // ever signaling: the fence reaps it, a NEW fence
    const probe = await exec(a, "gateway", "probe-c-1", { kind: "schedule", mode: "reserve" });
    expect(probe.body, JSON.stringify(probe.body)).toMatchObject({ kind: "reserved" });
    const probeId = String(probe.body.task_id);
    const claimedAt = Number((await kbJson("/get", { id: probeId })).body.status_ts);
    await canary(2);
    await sweep(claimedAt + 3 * MIN);
    expect((await kbJson("/get", { id: probeId })).body.status).toBe("todo"); // dead-at-launch, released

    // the dead probe re-tripped the breaker with a FRESH window
    expect((await stats()).launch_circuit).toMatchObject({ consecutive: 4, tripped: true });
    const row = await pauseRow(a);
    expect(row, "the dead probe re-arms the pause").not.toBeNull();
    expect(Number(row!.until_ts)).toBe(claimedAt + 3 * MIN + 5 * MIN);
    expect(String(row!.reason)).toContain("launch-fence:");

    // the re-arm is receipted exactly once — a probe event, not a per-sweep drumbeat
    expect((await eventsOf()).filter(e => e.op === "launch_circuit_rearm")).toHaveLength(1);

    // and a second sweep with no further fences does NOT extend the fresh window
    await sweep(claimedAt + 4 * MIN);
    expect(Number((await pauseRow(a))!.until_ts)).toBe(claimedAt + 3 * MIN + 5 * MIN);

    // the host is fenced again for the fresh window — one probe per window
    const refused = await exec(a, "gateway", "probe-c-2", { kind: "schedule", mode: "reserve" });
    expect(refused.body, JSON.stringify(refused.body)).toMatchObject({ kind: "gateway_not_ready" });
    expect(String(refused.body.reason)).toContain("launch-fence:");
  });

  it("(d) a pre-existing tripped circuit (the upgrade path) clears with no manual state surgery", async () => {
    const a = await gatewayHost("legacy-host-a");
    const b = await gatewayHost("legacy-host-b");
    const t0 = Date.now();
    for (let i = 1; i <= 3; i++) {
      const created = await kbJson("/create", { type: "task", title: `BR#24504 upgrade specimen ${i}`, project: "bridge", qualified: true, roles: ["impl"] });
      expect(created.status, JSON.stringify(created.body)).toBe(200);
    }

    // the LIVE pre-fix world, exactly as SQLite holds it at deploy: a tripped
    // watchdog.launch_fence + launch-fence pause rows — one still inside its
    // 5m window, one already lapsed (the hub deploys somewhere in that window)
    await fixture("br24504-seed-legacy", {
      fence: { consecutive: 3, trip: true, trip_at: t0 - 8 * 3_600_000, tokens: [a.tokenId, b.tokenId], last_failed_ts: t0 - 8 * 3_600_000 },
      rows: [
        { token_id: a.tokenId, until_ts: t0 + 3 * MIN, reason: LEGACY_REASON },
        { token_id: b.tokenId, until_ts: t0 - 1 * MIN, reason: LEGACY_REASON },
      ],
    });
    expect((await stats()).launch_circuit).toMatchObject({ consecutive: 3, tripped: true });

    // post-deploy sweeps (no new fences, no healthy launch): the legacy rows
    // are never extended — the latch's rolling re-arm is gone
    await sweep(t0);
    await sweep(t0 + 1 * MIN);
    await sweep(t0 + 4 * MIN);
    expect(Number((await pauseRow(a))!.until_ts)).toBe(t0 + 3 * MIN); // frozen mid-window
    expect(Number((await pauseRow(b))!.until_ts)).toBe(t0 - 1 * MIN); // frozen lapsed

    // the lapsed row stays dead: dispatch resumes through it on its own
    const probe = await exec(b, "gateway", "probe-d-1", { kind: "schedule", mode: "reserve" });
    expect(probe.body, JSON.stringify(probe.body)).toMatchObject({ kind: "reserved" });
    const probeId = String(probe.body.task_id);
    const claimedAt = Number((await kbJson("/get", { id: probeId })).body.status_ts);

    // the probe signals healthy: the PRE-EXISTING circuit resets and BOTH
    // legacy rows go — even host a's, still inside its own window
    await kbJson("/update", { id: probeId, meta: { session_alive_ts: claimedAt + 61_000 } });
    await sweep(claimedAt + 3 * MIN);
    expect((await stats()).launch_circuit).toBeUndefined();
    expect(await pauseRow(a)).toBeNull();
    expect(await pauseRow(b)).toBeNull();
  });

  it("(e) resume_claims on a tripped circuit is no longer re-absorbed within one sweep", async () => {
    const a = await gatewayHost("resume-host-a");
    const t0 = Date.now();
    const trip = t0 - 2 * MIN; // pause until = trip + 5m = t0 + 3m: LIVE on the real clock
    await tripCircuit(a, 1, trip);

    // the pause is live: the host's claims are refused
    const refused = await exec(a, "gateway", "probe-e-1", { kind: "schedule", mode: "reserve" });
    expect(refused.body, JSON.stringify(refused.body)).toMatchObject({ kind: "gateway_not_ready" });
    expect(String(refused.body.reason)).toContain("launch-fence:");

    // the designed escape: the gateway resumes its own claims
    const resumed = await exec(a, "gateway", "resume-e-1", { kind: "resume_claims" });
    expect(resumed.body, JSON.stringify(resumed.body)).toMatchObject({ kind: "claims_resumed" });
    expect(await pauseRow(a)).toBeNull();

    // one sweep later — still tripped, no new fences, no healthy launch: the
    // pause must NOT come back (the latch re-inserted it here, absorbing the
    // escape forever). The breaker's own state stays honest throughout.
    await sweep(Date.now() + 10_000);
    expect(await pauseRow(a)).toBeNull();
    expect((await stats()).launch_circuit).toMatchObject({ consecutive: 3, tripped: true });

    // dispatch flows immediately through the resumed host
    const probe = await exec(a, "gateway", "probe-e-2", { kind: "schedule", mode: "reserve" });
    expect(probe.body, JSON.stringify(probe.body)).toMatchObject({ kind: "reserved" });
  });
});
