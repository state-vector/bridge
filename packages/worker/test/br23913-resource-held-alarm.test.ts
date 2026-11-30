import { Miniflare } from "miniflare";
import { existsSync, readFileSync, realpathSync } from "node:fs";
import { afterAll, beforeAll, beforeEach, describe, expect, it } from "vitest";
import { executorRequest } from "./executor-fixture";

/**
 * BR#23913 — the resource-held park must PAGE, not read as an idle board.
 * The Nov-30 recurrence of the BR#6992 class: the whole fleet fenced on
 * workspace disk admission (the gateway-side park at Idle→Request), 99 todo
 * cards, eligible 0, active 0 — and the hub's dispatch_health watch deleted
 * the starve row for every non-ready host, so starved_since stayed NULL,
 * starve_1h stayed 0 and no alarm fired for hours. Two legs, closed:
 *
 *  (1) the starve watch: a live resource-held gateway with todo demand keeps
 *      its dispatch_health episode and raises the throttled dispatch_starved
 *      signal with reason "resource_held" — starved_1h and the /stats census
 *      (starve_reason) name the parked fleet exactly as they name a starved
 *      loop;
 *  (2) the capacity invariant: BR#23808's eligible_zero_with_demand alarm
 *      fires for the same park through the live advertised resource fence
 *      (capabilities.resource_hold) — the observation leg is structurally
 *      blind to a parked gateway (it never reaches the schedule call), so
 *      the fence IS the demand signal. Same alarm, same throttle, same
 *      surface — composed, never forked;
 *  (3) fail-closed noise: a resource-held gateway with an EMPTY board (no
 *      todo demand) pages nothing — a park without demand is not starvation.
 *
 * Every case drives REAL hub doors (/execution advertise, admin.hold_ttl_sweep,
 * /stats, /events). The one fixture door seeds exactly what the alarm
 * cadence's own first pass writes (the dispatch_health episode row) and moves
 * the episode clock past the 120s starve window — the real cadence ticks at
 * 60s and the drill-door `now` override does not exist for it, so waiting
 * two real minutes is the only alternative (clock discipline: same law as
 * br23808 — future clocks instead of sleeping, applied to the episode row).
 */
let mf: Miniflare;
let kbNs: any;
let scenario = 0;
let hubName = "bootstrap";
let serial = 0;

const kbJson = async (path: string, body?: unknown): Promise<{ status: number; body: any }> => {
  const stub: any = await kbNs.get(kbNs.idFromName(hubName));
  const res = await stub.fetch(`https://kb${path}`, {
    method: body === undefined ? "GET" : "POST",
    headers: { "content-type": "application/json", "x-kb-admin": "1" },
    body: body === undefined ? undefined : JSON.stringify(executorRequest(body)),
  });
  return { status: res.status, body: await res.json().catch(() => ({})) };
};

beforeAll(async () => {
  const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
  if (!existsSync(bundle)) {
    throw new Error("bundle missing — run: npx wrangler deploy --dry-run --outdir ../../.kb-bundle (before vitest)");
  }
  const root = bundle.slice(0, bundle.lastIndexOf("/"));
  const rig = `import { KnowledgeHub } from "./index.js";
    export class ResourceHeldRig extends KnowledgeHub {
      async fetch(request) {
        const path = new URL(request.url).pathname;
        if (path === "/fixture/resource-held-clock") {
          const { age_s = 200 } = await request.json();
          const now = Date.now();
          // /orient primed the fleet scheduling memo (60s TTL, durable) with
          // an EMPTY host list before the gateway advertised; the real alarm
          // cadence always re-reads past a TTL boundary within 60s — simulate
          // the boundary so the sweep reconciles against live hosts.
          this.schedulingMemo = null;
          this.state.storage.sql.exec("DELETE FROM settings WHERE key='scheduling.memo'");
          // Seed the episode row exactly as the alarm cadence's first pass
          // does (INSERT OR IGNORE, since=now), then backdate the episode
          // past the 120s starve window: the cadence ticks at 60s and has no
          // drill-door clock override, so this is the episode row's own
          // clock, not a fabricated shape.
          this.state.storage.sql.exec(
            "INSERT OR IGNORE INTO dispatch_health(token_id, since) SELECT h.token_id, ? FROM execution_hosts h JOIN auth_tokens t ON t.id=h.token_id WHERE t.revoked_ts IS NULL", now,
          );
          this.state.storage.sql.exec("UPDATE dispatch_health SET since=?", now - age_s * 1000);
          this.reconcileSchedulingHealth(Date.now());
          // The sweep's own recompute memoized the fleet census (60s TTL)
          // BEFORE the loop mutated dispatch_health — an immediate /stats
          // read would serve that stale health object. In production the
          // census read that follows is a later poll, past the TTL; simulate
          // the boundary so the census reflects the sweep's effects.
          this.schedulingMemo = null;
          this.state.storage.sql.exec("DELETE FROM settings WHERE key='scheduling.memo'");
          return Response.json({ ok: true });
        }
        return super.fetch(request);
      }
    }
    export default { fetch() { return new Response("fixture"); } };`;
  mf = new Miniflare({
    modulesRoot: root,
    modules: [
      { type: "ESModule", path: root + "/resource-held-rig.js", contents: rig },
      { type: "ESModule", path: bundle, contents: readFileSync(bundle, "utf8") },
    ],
    compatibilityDate: "2025-09-06",
    durableObjects: { KB: { className: "ResourceHeldRig", useSQLite: true } },
  });
  kbNs = await mf.getDurableObjectNamespace("KB");
});

// every scenario owns its own SQLite hub — starve throttles and alarm
// stamps must never leak between cases on CI-speed clocks
beforeEach(async () => {
  hubName = `br23913-scenario-${++scenario}`;
  await kbJson("/orient", {});
});

afterAll(async () => { await mf?.dispose(); });

const events = async () => (await kbJson("/events?since=0&limit=500")).body?.events ?? [];
const signals = async (op: string) => (await events()).filter((e: any) => e.op === op);

async function mkTask(title: string) {
  const r = await kbJson("/create", { type: "task", title, qualified: true, actor: "drill" });
  expect(r.status, `create failed: ${JSON.stringify(r.body)}`).toBe(200);
  return String(r.body.id);
}

/** Advertise a live gateway fenced on its own workspace-disk resource hold —
 *  the exact inventory shape dispatch.rs emits while the budget leg holds
 *  (BR#6992's loud fence: the whole Nov-30 fleet advertised this). */
async function advertiseResourceHeldGateway(capacity = 4) {
  const host = `br23913-gw-${++serial}`;
  const mint = await kbJson("/admin.mint", { label: host, tags: ["gateway"] });
  expect(mint.status, `mint failed: ${JSON.stringify(mint.body)}`).toBe(200);
  const identity = await kbJson("/auth.identify", { bearer: mint.body.secret });
  expect(identity.status, `identify failed: ${JSON.stringify(identity.body)}`).toBe(200);
  const tokenId = String(identity.body.token_id);
  const worker = `${host}/fixture-worker`;
  const provisioned = await kbJson("/agent.provision", { label: worker, actor: host });
  expect(provisioned.status, `provision failed: ${JSON.stringify(provisioned.body)}`).toBe(200);
  const fence = "workspace disk budget: 390.8 GB owned vs 200 GB budget, dispatch parked on disk_ready (br23913 drill)";
  const ready = await kbJson("/execution", {
    id: "gateway", actor: host, token_id: tokenId, session: "br23913-advertise",
    command_id: `br23913:${host}`, command: { kind: "advertise", capabilities: {
      tier: "large", model: "test/fixture", tools: ["git"], environment: ["test"], capacity, worker: { kind: "provisioned", label: worker },
      resource_hold: { reason: fence },
    } },
  });
  // the advertise door's own readiness verdict names the fence (BR#6992's
  // board-facing hold), and the row must persist (never keepReady-clobbered)
  expect(ready.status, `advertise failed: ${JSON.stringify(ready.body)}`).toBe(200);
  expect(ready.body.readiness?.kind, "the live gateway advertises the resource hold").toBe("resource_held");
  return { host, tokenId, fence };
}

describe("BR#23913 — a resource-held park pages, never reads idle", () => {
  it("(1) a live resource-held gateway with todo demand raises dispatch_starved (reason resource_held) and the census names the park", async () => {
    const { host, fence } = await advertiseResourceHeldGateway();
    await mkTask("br23913 todo card awaiting dispatch (Nov-30 shape: 99 deep)");

    // the pre-fix blindness pinned: before any episode window exists, no
    // starve signal can have fired
    expect((await signals("dispatch_starved")).length).toBe(0);

    // the episode clock: the cadence's own first pass writes the row, the
    // backdate moves it past the 120s window, the REAL sweep runs
    const sweep = await kbJson("/fixture/resource-held-clock", { age_s: 200 });
    expect(sweep.status, JSON.stringify(sweep.body)).toBeLessThan(500);

    // the alarm: dispatch_starved with the resource_held class, naming the
    // host, the parked reason (the fence prose) and the todo demand
    const starved = await signals("dispatch_starved");
    expect(starved.length, "the parked fleet pages exactly once inside the throttle window").toBe(1);
    expect(starved[0].detail).toMatchObject({ host, reason: "resource_held" });
    expect(String(starved[0].detail.parked_reason)).toBe(fence);
    expect(Number(starved[0].detail.todo_demand)).toBeGreaterThanOrEqual(1);

    // the /stats census: the board reads WHICH starvation it is looking at —
    // starved_since set, starve_reason resource_held, ready resource_held,
    // the host live, nothing active — plus the starved_1h counter
    const stats = await kbJson("/stats");
    const row = (stats.body?.scheduler ?? []).find((s: any) => s.host === host);
    expect(row, "the census carries the parked host").toBeTruthy();
    expect(row).toMatchObject({ live: true, ready: "resource_held", starve_reason: "resource_held", active: 0, reserved: 0 });
    expect(row.starved_since).toEqual(expect.any(Number));
    // BR#24029 — the class without the fence text laundered the ENOSPC
    // wedge into an opaque resource_held; the census must carry the
    // gateway's verbatim parked reason beside the closed enum.
    expect(row.starve_detail).toBe(fence);
    expect(Number(stats.body?.starved_1h ?? 0)).toBeGreaterThanOrEqual(1);

    // the throttle: a repeat pass inside the 30m window does not re-page
    const again = await kbJson("/fixture/resource-held-clock", { age_s: 200 });
    expect(again.status, JSON.stringify(again.body)).toBeLessThan(500);
    expect((await signals("dispatch_starved")).length, "the ledger-durable throttle holds across the repeat").toBe(1);
  });

  it("(2) the capacity invariant fires for the resource-held park through the advertised fence — composed with BR#23808, never forked", async () => {
    const { host, fence } = await advertiseResourceHeldGateway();
    await mkTask("br23913 invariant carrier (todo demand, capacity fenced)");

    // the real drill door for the hold-TTL + invariant cadence (BR#23808's
    // own door; the observation leg is blind here — the gateway never
    // reaches the schedule call — so the advertised fence is the signal)
    const sweep = await kbJson("/admin.hold_ttl_sweep", {});
    expect(sweep.status, JSON.stringify(sweep.body)).toBeLessThan(500);
    expect(sweep.body?.census?.alarm, "the invariant alarm fires for the parked fleet").toBe(true);

    const alarms = await signals("eligible_zero_with_demand");
    expect(alarms.length, "the invariant pages exactly once").toBe(1);
    expect(alarms[0].detail).toMatchObject({ host, resource_held: true, eligible: 0 });
    expect(String(alarms[0].detail.reason)).toBe(fence);
    expect(Number(alarms[0].detail.todo)).toBeGreaterThanOrEqual(1);
    expect(Number(alarms[0].detail.active) + Number(alarms[0].detail.reserved)).toBeLessThan(Number(alarms[0].detail.admission_cap));
  });

  it("(3) an empty board does not page — a resource-held park without demand is not starvation", async () => {
    const { host } = await advertiseResourceHeldGateway();
    // no todo cards: the park is real but nothing demands dispatch

    const sweep = await kbJson("/fixture/resource-held-clock", { age_s: 200 });
    expect(sweep.status, JSON.stringify(sweep.body)).toBeLessThan(500);
    expect((await signals("dispatch_starved")).length, "no demand, no starve page").toBe(0);

    // the dead-shape law still applies: the episode row is dropped (the next
    // live episode starts from a fresh window), the census reads clear
    const stats = await kbJson("/stats");
    const row = (stats.body?.scheduler ?? []).find((s: any) => s.host === host);
    expect(row?.starved_since ?? null, "no starve window without demand").toBeNull();
    expect(row?.starve_reason ?? undefined).toBeUndefined();

    const invariant = await kbJson("/admin.hold_ttl_sweep", {});
    expect(invariant.status, JSON.stringify(invariant.body)).toBeLessThan(500);
    expect(invariant.body?.census?.alarm, "no todo demand, no invariant violation").toBe(false);
    expect((await signals("eligible_zero_with_demand")).length).toBe(0);
  });
});
