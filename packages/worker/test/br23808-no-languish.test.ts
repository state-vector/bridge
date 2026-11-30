import { Miniflare } from "miniflare";
import { existsSync, realpathSync } from "node:fs";
import { afterAll, beforeAll, beforeEach, describe, expect, it } from "vitest";
import { executorRequest, readyGateway } from "./executor-fixture";

/**
 * BR#23808 — the no-languish law (Ray directive 2026-11-30). Pinned RED on
 * pristine main; every case drives a REAL hub door (transition, supersede,
 * ask.create, admin drills, gateway advertise) against the bundled worker —
 * never an internal API. Four legs, six cases:
 *
 *  (1) terminal wait-cascade: a br_done target retired WITHOUT successor
 *      releases its parked waiter in the SAME transaction — no sweep pass,
 *      no unblock duty to starve (audit: park_orphaned_by_retirement);
 *  (2) terminal wait-cascade: a br_done target reaching done resumes its
 *      waiter INLINE at the terminal write — the release is the write, not
 *      a later sweep;
 *  (3) chain-liveness: a park whose wait chain head is todo-unclaimed and
 *      quiet past starve_hours (default 24h) auto-releases to todo with a
 *      census audit + a starvation boost on the head (BR#5513 lane/train
 *      parks are exempt — not exercised here, they keep their owner);
 *  (4) capacity contract: a dispatch hold past its class TTL releases the
 *      pin + audits (independent_wait via a stale external_checks wait);
 *      a qualification hold past its TTL audits WITHOUT releasing the
 *      evidence gate — unqualified never becomes dispatchable by age;
 *  (5) capacity contract invariant: eligible=0 while a live gateway demands
 *      work with capacity free raises the eligible_zero_with_demand alarm;
 *  (6) ask SLA: a bound ask carries addressee + ttl at bind; past the SLA
 *      the sweep escalates (audit + visible stamp, human inbox route) —
 *      never a silent park.
 *
 * Clock discipline: cards/asks are created on the real clock; the drill
 * doors take `now` — future clocks instead of sleeping.
 */

let mf: Miniflare;
let kbNs: any;
let scenario = 0;
let hubName = "bootstrap";
const t0 = Date.now();
const HOUR = 3_600_000;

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
  mf = new Miniflare({
    workers: [{
      name: "main",
      scriptPath: bundle,
      modulesRoot: bundle.slice(0, bundle.lastIndexOf("/")),
      modules: true,
      compatibilityDate: "2025-09-06",
      bindings: { GH_TOKEN: "test-token" },
      durableObjects: { KB: { className: "KnowledgeHub", useSQLite: true } },
    }],
  });
  kbNs = await mf.getDurableObjectNamespace("KB");
});

// every scenario owns its SQLite hub — hold TTLs, ask SLA stamps and
// dispatch observations must never leak between tests on CI-speed clocks
beforeEach(async () => {
  hubName = `br23808-scenario-${++scenario}`;
  await kbJson("/orient", {});
});

afterAll(async () => { await mf?.dispose(); });

const taskById = async (id: string) => (await kbJson("/get", { id })).body;

async function mkTask(title: string, meta: object = {}, roles: string[] = []) {
  const r = await kbJson("/create", { type: "task", title, qualified: true, actor: "drill", meta, roles });
  expect(r.status, `create failed: ${JSON.stringify(r.body)}`).toBe(200);
  return String(r.body.id);
}

/** Park a task on a typed br_done wait — session-less, so no live holder
 *  fences the release; the hub's own door, straight from todo. */
async function parkOn(id: string, target: string) {
  const r = await kbJson("/transition", {
    id, to: "blocked", actor: "drill", session: "",
    note: `parked on ${target} (br23808 drill)`,
    unblock_condition: `${target} is done`,
    await_event: { event: "br_done", id: target },
  });
  expect(r.status, `park failed: ${JSON.stringify(r.body)}`).toBe(200);
}

const events = async () => (await kbJson("/events?since=0&limit=500")).body?.events ?? [];
const auditExists = async (op: string, artefactId?: string) =>
  (await events()).some((e: any) => e.op === op && (!artefactId || e.artefact_id === artefactId));

/** A todo card pinned out of dispatch by a typed external-checks wait
 *  (the BR#18328 independent_wait shape — the wake evaluator owns the LIVE
 *  wait; here the CI never reports, so the wait is dead). */
async function mkExternalChecksWaitCard(title: string) {
  const id = await mkTask(title);
  const upd = await kbJson("/update", {
    id, actor: "drill",
    meta: { execution_wait: { kind: "external_checks", repo: "state-vector/superpositional", pr: 4321, checks: [] } },
  });
  expect(upd.status, `update failed: ${JSON.stringify(upd.body)}`).toBe(200);
  return id;
}

describe("BR#23808 — the no-languish law (real DO)", () => {
  it("(1) superseded-without-successor releases its parked waiter in the same transaction — no sweep, no duty", async () => {
    const dep = await mkTask("br23808 retired dependency (superseded, no successor)");
    const waiter = await mkTask("br23808 waiter on the retired dependency");
    await parkOn(waiter, dep);

    const sup = await kbJson("/supersede.task", { id: dep, note: "retired without successor (br23808 drill)" });
    expect(sup.status, `supersede failed: ${JSON.stringify(sup.body)}`).toBe(200);
    expect((await taskById(dep)).status).toBe("superseded");

    // the release rode the retirement write itself: no sweep pass ran
    const w = await taskById(waiter);
    expect(w.status, "the parked waiter must be released to todo by the retirement transaction").toBe("todo");
    expect(w.owner).toBe("");
    expect(w.meta?.blocked).toBeUndefined();
    expect(await auditExists("park_orphaned_by_retirement", waiter), "the orphaned release is audited").toBe(true);
  });

  it("(2) a br_done target reaching done resumes its waiter inline — the terminal write is the release", async () => {
    // the analysis role is the done gate's own exemption (br14544 idiom)
    const dep = await mkTask("br23808 done dependency", {}, ["analysis"]);
    const claim = await kbJson("/transition", { id: dep, to: "in_progress", actor: "dep-worker", session: "dep-worker" });
    expect(claim.status, JSON.stringify(claim.body)).toBe(200);
    const waiter = await mkTask("br23808 waiter on the done dependency");
    await parkOn(waiter, dep);

    const done = await kbJson("/transition", {
      id: dep, to: "done", actor: "dep-worker", session: "dep-worker",
      execution_result: { outcome: "Dependency delivered (br23808 drill)", receipts: [dep] },
      note: "done",
    });
    expect(done.status, `done failed: ${JSON.stringify(done.body)}`).toBe(200);

    // inline resume: no admin.unblock_proxy_sweep, no park_liveness_sweep,
    // no duty spawn — the true atom's resolution is part of the terminal write
    const w = await taskById(waiter);
    expect(w.status, "the waiter resumes at the terminal write, not on a later sweep").toBe("todo");
    expect(w.owner).toBe("");
    expect(w.meta?.blocked).toBeUndefined();
  });

  it("(3) a park whose wait chain head is todo-unclaimed past starve_hours auto-releases (audit + head boost)", async () => {
    const head = await mkTask("br23808 starved chain head (todo, unclaimed, quiet)");
    const waiter = await mkTask("br23808 park on the starved head");
    await parkOn(waiter, head);

    // head created on the real clock; drill at +25h → the head is a full day
    // past starve_hours (default 24) and still todo-unclaimed: starved chain
    const sweep = await kbJson("/admin.park_liveness_sweep", { now: t0 + 25 * HOUR });
    expect(sweep.status, JSON.stringify(sweep.body)).toBeLessThan(500);

    const w = await taskById(waiter);
    expect(w.status, "the starved-chain park releases to the pool").toBe("todo");
    expect(w.meta?.blocked).toBeUndefined();
    expect(await auditExists("park_starved_chain_released", waiter), "the chain release is audited").toBe(true);

    // the head is boosted out of the starvation (dispatch priority surface)
    const h = await taskById(head);
    expect(h.meta?.starved_chain_head, "the starved head carries its boost stamp").toBeTruthy();
  });

  it("(4) a dispatch hold past its class TTL releases the pin and audits (independent_wait / external_checks)", async () => {
    const held = await mkExternalChecksWaitCard("br23808 held card (external CI wait that never wakes)");

    // inside the 24h independent_wait TTL: the pin is lawful pacing, kept
    const within = await kbJson("/admin.hold_ttl_sweep", { now: t0 + 2 * HOUR });
    expect(within.status, JSON.stringify(within.body)).toBeLessThan(500);
    expect((await taskById(held)).meta?.execution_wait).toBeTruthy();

    // past the TTL: the wait can never wake (nothing live owns it) — the pin
    // releases, the card re-enters dispatchability, the expiry is audited
    const sweep = await kbJson("/admin.hold_ttl_sweep", { now: t0 + 25 * HOUR });
    expect(sweep.status, JSON.stringify(sweep.body)).toBeLessThan(500);
    const h = await taskById(held);
    expect(h.status).toBe("todo");
    expect(h.meta?.execution_wait, "the stale wait pin is released").toBeUndefined();
    expect(await auditExists("hold_expired", held), "the hold expiry is audited").toBe(true);
  });

  it("(4b) a qualification hold past its TTL audits without releasing the evidence gate — age is not evidence", async () => {
    // qualification meta is hub-stamped, not create-passthrough — /update is
    // the board's own door for meta (the park-liveness silence() idiom)
    const unq = await mkTask("br23808 unqualified card (bars unmet)");
    const upd = await kbJson("/update", {
      id: unq, actor: "drill",
      meta: { qualification: { state: "open", bars: ["analysis: pin the failure with file:line receipts"] } },
    });
    expect(upd.status, `update failed: ${JSON.stringify(upd.body)}`).toBe(200);

    const sweep = await kbJson("/admin.hold_ttl_sweep", { now: t0 + 3 * HOUR });
    expect(sweep.status, JSON.stringify(sweep.body)).toBeLessThan(500);

    const c = await taskById(unq);
    expect(c.status).toBe("todo");
    expect(c.meta?.qualification?.bars ?? [], "the qualification gate itself is untouched").toHaveLength(1);
    expect(await auditExists("hold_expired", unq), "the qualification starvation is audited").toBe(true);
  });

  it("(5) eligible=0 with dispatchable demand and free capacity raises the invariant alarm", async () => {
    // the ONLY todo card is held (independent_wait, inside its TTL) → the
    // live gateway's dispatch observation records no_eligible_work with
    // held reasons, while its capacity is free: the invariant is violated
    await mkExternalChecksWaitCard("br23808 the only board card is held");

    const mint = await kbJson("/admin.mint", { label: "br23808-gw", tags: ["gateway"] });
    expect(mint.status, JSON.stringify(mint.body)).toBe(200);
    const identity = await kbJson("/auth.identify", { bearer: mint.body.secret });
    expect(identity.status, JSON.stringify(identity.body)).toBe(200);
    const tokenId = String(identity.body.token_id);
    await readyGateway((p, b) => kbJson(p, b), tokenId, "br23808-gw", 4);

    // the gateway DEMANDS work (schedule inspect — the real dispatch door):
    // the only todo card is held → the observation records no_eligible_work
    // with held reasons while its capacity sits free
    const sched = await kbJson("/execution", {
      id: "gateway", actor: "br23808-gw", token_id: tokenId, session: "br23808-schedule",
      command_id: "br23808:inspect-1", command: { kind: "schedule", mode: "inspect" },
    });
    expect(sched.status, `schedule failed: ${JSON.stringify(sched.body)}`).toBe(200);
    expect(sched.body.kind ?? sched.body.outcome?.kind, "the dispatch outcome itself is the demand signal").toBe("no_eligible_work");

    const sweep = await kbJson("/admin.hold_ttl_sweep", { now: t0 + 90 * 60_000 });
    expect(sweep.status, JSON.stringify(sweep.body)).toBeLessThan(500);
    expect(await auditExists("eligible_zero_with_demand"), "the capacity invariant fires an alarm").toBe(true);
  });

  it("(6) a bound ask carries addressee + ttl; past the SLA the sweep escalates — never a silent park", async () => {
    const carrier = await mkTask("br23808 ask SLA carrier");
    const claim = await kbJson("/transition", { id: carrier, to: "in_progress", actor: "sla-driller", session: "sla-driller" });
    expect(claim.status, JSON.stringify(claim.body)).toBe(200);

    const ask = await kbJson("/ask.create", {
      to: "any", question: "Will the pool release the carrier once its atom is dead?",
      reason: "drill — bound ask SLA escalation", options: ["RELEASE — back to the pool", "KEEP — keep it blocked"],
      artefact_id: carrier,
    });
    expect(ask.status, JSON.stringify(ask.body)).toBe(200);
    const askId = String(ask.body.id);

    // bind stamps the SLA: the addressee and the expiry are on the ask node
    const bound = await taskById(askId);
    expect(bound.meta?.ask?.sla, "the bound ask carries its SLA (addressee + expiry)").toMatchObject({ addressee: "any" });
    expect(typeof bound.meta?.ask?.sla?.expires_ts).toBe("number");

    // inside the SLA window: silent — the pool gets its window
    const within = await kbJson("/admin.ask_escalation_sweep", { now: t0 + 30 * 60_000 });
    expect(within.status, JSON.stringify(within.body)).toBeLessThan(500);
    expect((await taskById(askId)).meta?.ask?.sla?.escalated).toBeFalsy();

    // past the SLA: escalate to the human inbox route — audited, stamped on
    // the node, visible on the bound card. The park was never silent.
    const sweep = await kbJson("/admin.ask_escalation_sweep", { now: t0 + 5 * HOUR });
    expect(sweep.status, JSON.stringify(sweep.body)).toBeLessThan(500);

    const node = await taskById(askId);
    expect(node.status, "escalation re-routes the ask, it does not close it").toBe("todo");
    expect(node.meta?.ask?.sla?.escalated, "the escalation is stamped on the ask node").toBeTruthy();
    expect(node.meta?.ask?.to, "the pool ask is escalated to the human inbox").toBe("ray");
    expect(await auditExists("ask_sla_escalated", askId), "the SLA escalation is audited").toBe(true);

    // the bound card names the escalation — the wait is visible, not parked
    const task = await taskById(carrier);
    expect(String(task.meta?.blocked?.reason ?? "")).toMatch(/escalat/i);
  });
});
