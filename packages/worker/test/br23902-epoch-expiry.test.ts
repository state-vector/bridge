import { Miniflare } from "miniflare";
import { existsSync, realpathSync } from "node:fs";
import { afterAll, beforeAll, beforeEach, describe, expect, it } from "vitest";
import { executorRequest, readyGateway } from "./executor-fixture";
import { trainWaitEpochExpired } from "../src/kb/core";

/**
 * BR#23902 — epoch-scoped wait expiry (the typed merge-train wait lifecycle
 * closes over the vanished-epoch state). Pinned RED on pristine main; every
 * case drives a REAL hub door against the bundled worker — never an internal
 * API. Three legs:
 *
 *  (1) THE SPECIMEN (BR#19051): a card in_progress with a typed merge-train
 *      `awaiting-ci` wait whose PR leg carries a settled merge receipt — the
 *      train's derived queue reaped the car (BR#22592 resolved-leg law), the
 *      train can never act again, and reviewObservedMerge's "the train owns
 *      this merge" retain parked it forever. The epoch-scoped expiry
 *      terminal-processes the wait: the observed merge submits for
 *      INDEPENDENT REVIEW (audit: train_wait_epoch_expired) — the delivery
 *      closeout still rides review admission, never a todo bypass;
 *  (2) THE SIBLING CLASS (BR#21136): a typed pr_merged binding on a repo the
 *      hub cannot observe (zero train ledger / lane / provenance /
 *      reconcile-observation rows for that repo — the ledger-only
 *      conservatism law makes the atom never-firing by construction) is
 *      bounded: past `unobservable_wait_hours` (default 72) the park releases
 *      to the pool with an audit trail + one per-episode alarm
 *      (unobservable_wait_released / unobservable_wait_alarm) — never a
 *      silent park. Inside the TTL the park stands (lawful pacing);
 *  (3) the fence that must NOT move: a car with a LIVE train epoch (queued
 *      legs with no settled receipts) is not released by the unobservable
 *      TTL — the train epoch still exists, the train still owns the exit;
 *  (4) the pure predicate's own table (trainWaitEpochExpired): only
 *      queued/awaiting-ci/conflicting WITH legs, ALL resolved (landed / dead
 *      / receipt-settled past the settle window), is an expired epoch.
 *
 * Clock discipline: cards and receipts are stamped on the real clock with
 * past merged_at values; the drill doors take `now` — future clocks instead
 * of sleeping. Each scenario owns its SQLite hub.
 */

let mf: Miniflare;
let kbNs: any;
let scenario = 0;
let hubName = "bootstrap";
const t0 = Date.now();
const HOUR = 3_600_000;
const MERGE_SHA = "ebcfdc7cd0000000000000000000000000000001";
const HEAD_SHA = "360f9633d000000000000000000000000000000002";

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

beforeEach(async () => {
  hubName = `br23902-scenario-${++scenario}`;
  await kbJson("/orient", {});
});

afterAll(async () => { await mf?.dispose(); });

const taskById = async (id: string) => (await kbJson("/get", { id })).body;

async function mkTask(title: string, meta: object = {}, roles: string[] = []) {
  const r = await kbJson("/create", { type: "task", title, qualified: true, actor: "drill", meta, roles });
  expect(r.status, `create failed: ${JSON.stringify(r.body)}`).toBe(200);
  return String(r.body.id);
}

const events = async () => (await kbJson("/events?since=0&limit=500")).body?.events ?? [];
const auditExists = async (op: string, artefactId?: string) =>
  (await events()).some((e: any) => e.op === op && (!artefactId || e.artefact_id === artefactId));

/** Stamp a REAL train merge receipt for repo#pr through the hub's own doors
 *  (lane spec → lease → train.event merged): provenance + train_events, the
 *  same provenance the sweeps read. */
async function stampTrainMerge(repo: string, pr: number, taskId: string) {
  const lane = await kbJson("/train.lane", { repo, base: "main", actor: "drill", spec: { required_workflows: ["Test"] } });
  expect(lane.status, JSON.stringify(lane.body)).toBe(200);
  const lease = await kbJson("/train.lease", { repo, base: "main", action: "acquire" });
  expect(lease.status, `lease failed: ${JSON.stringify(lease.body)}`).toBe(200);
  const ev = await kbJson("/train.event", {
    repo, base: "main", kind: "merged", pr, merge_sha: MERGE_SHA, head_sha: HEAD_SHA,
    task_id: taskId, signer: "drill-signer",
  });
  expect(ev.status, `train.event failed: ${JSON.stringify(ev.body)}`).toBe(200);
  await kbJson("/train.lease", { repo, base: "main", action: "release" });
}

describe("BR#23902 — epoch-scoped wait expiry (real DO)", () => {
  it("(1) THE SPECIMEN: an in_progress awaiting-ci car whose train epoch vanished submits for review — audited, never a todo bypass", async () => {
    const card = await mkTask("br23902 specimen — the train epoch vanished under the wait");
    const claim = await kbJson("/transition", { id: card, to: "in_progress", actor: "drill-exec", session: "drill-exec" });
    expect(claim.status, JSON.stringify(claim.body)).toBe(200);

    // the BR#19051 shape: the car queued on its own PR, the train stamped the
    // merge receipt, the settle never came, the derived queue reaped the car
    const upd = await kbJson("/update", {
      id: card, actor: "drill-exec",
      meta: {
        prs: [{ repo: "state-vector/superpositional", number: 3749, head_sha_at_acceptance: HEAD_SHA, base: "main" }],
        merge_train: {
          state: "awaiting-ci", repo: "state-vector/superpositional", pr: 3749,
          legs: { 3749: { state: "awaiting-ci", merge_sha: MERGE_SHA, merged_at: t0 - 20 * 60_000 } },
        },
      },
    });
    expect(upd.status, `update failed: ${JSON.stringify(upd.body)}`).toBe(200);
    await stampTrainMerge("state-vector/superpositional", 3749, card);

    const sweep = await kbJson("/admin.merged_park_sweep", { now: t0 + HOUR });
    expect(sweep.status, JSON.stringify(sweep.body)).toBeLessThan(500);

    const c = await taskById(card);
    expect(c.status, "the vanished-epoch car submits for INDEPENDENT REVIEW (the delivery closeout rides review admission, never a todo bypass)").toBe("in_review");
    expect(c.meta?.review_target?.kind, "the observed merge carries the review target").toBe("pull_request");
    expect(await auditExists("train_wait_epoch_expired", card), "the epoch expiry is audited — never a silent park").toBe(true);
  });

  it("(2) THE SIBLING CLASS: a never-firing binding on an unobservable repo releases past the bounded TTL — audit + alarm", async () => {
    const card = await mkTask("br23902 sibling — pr_merged honojs/hono#5063 (BR#21136 shape)", { depends_on: ["BR#19051"] });
    const park = await kbJson("/transition", {
      id: card, to: "blocked", actor: "drill", session: "",
      note: "parked on the external prerequisite (br23902 drill)",
      unblock_condition: "honojs/hono#5063 merges",
      await_event: { event: "pr_merged", repo: "honojs/hono", n: 5063 },
    });
    expect(park.status, `park failed: ${JSON.stringify(park.body)}`).toBe(200);

    // inside the bounded-observability TTL (72h default): the park stands
    const within = await kbJson("/admin.unblock_proxy_sweep", { now: t0 + 2 * HOUR });
    expect(within.status, JSON.stringify(within.body)).toBeLessThan(500);
    expect((await taskById(card)).status, "inside the TTL the park stands (lawful pacing)").toBe("blocked");

    // past the TTL: the hub holds ZERO observation rows for honojs/hono (no
    // train ledger, lane, provenance or reconcile observation) — the binding
    // is never-firing by construction. Release to the pool, audited + alarmed.
    const sweep = await kbJson("/admin.unblock_proxy_sweep", { now: t0 + 73 * HOUR });
    expect(sweep.status, JSON.stringify(sweep.body)).toBeLessThan(500);

    const c = await taskById(card);
    expect(c.status, "the never-firing binding releases to the pool").toBe("todo");
    expect(c.meta?.blocked, "the wait is consumed").toBeUndefined();
    expect(c.meta?.proxy_check?.verdict, "the stamp names the exit honestly").toBe("unobservable_wait");
    expect(await auditExists("unobservable_wait_released", card), "the release is audited").toBe(true);
    expect(await auditExists("unobservable_wait_alarm"), "the episode alarm fired").toBe(true);
  });

  it("(3) the fence that must not move: a LIVE train epoch is not released by the unobservable TTL", async () => {
    const card = await mkTask("br23902 live-epoch car — queued on its own repo, awaiting a foreign PR", {
      depends_on: ["BR#19051"],
      prs: [{ repo: "state-vector/superpositional", number: 4711, base: "main" }],
      merge_train: { state: "queued", repo: "state-vector/superpositional", pr: 4711 },
    });
    const park = await kbJson("/transition", {
      id: card, to: "blocked", actor: "drill", session: "",
      note: "parked on the foreign prerequisite (br23902 drill)",
      unblock_condition: "honojs/hono#5063 merges",
      await_event: { event: "pr_merged", repo: "honojs/hono", n: 5063 },
    });
    expect(park.status, `park failed: ${JSON.stringify(park.body)}`).toBe(200);

    const sweep = await kbJson("/admin.unblock_proxy_sweep", { now: t0 + 73 * HOUR });
    expect(sweep.status, JSON.stringify(sweep.body)).toBeLessThan(500);

    const c = await taskById(card);
    expect(c.status, "the live train epoch still owns the exit — the train can still act on leg 4711").toBe("blocked");
    expect(await auditExists("unobservable_wait_released", card), "no release is audited").toBe(false);
  });

  it("(4) the pure predicate: only a queued/awaiting-ci/conflicting wait whose EVERY leg is resolved is an expired epoch", () => {
    const settled = (mergedAt: number) => ({
      state: "awaiting-ci", repo: "r/x", pr: 1,
      legs: { 1: { state: "awaiting-ci", merge_sha: MERGE_SHA, merged_at: mergedAt } },
    });
    const now = t0 + 16 * 60_000;
    // live epochs
    expect(trainWaitEpochExpired({}, now)).toBe(false);
    expect(trainWaitEpochExpired({ merge_train: { state: "queued" } }, now)).toBe(false);
    expect(trainWaitEpochExpired({ merge_train: { state: "landed" } }, now)).toBe(false);
    expect(trainWaitEpochExpired({
      merge_train: { state: "queued", legs: {} },
      prs: [{ repo: "r/x", number: 1 }],
    }, now), "legs with no receipts are unresolved — the train can still act").toBe(false);
    expect(trainWaitEpochExpired({
      merge_train: settled(now - 5 * 60_000),
      prs: [{ repo: "r/x", number: 1 }],
    }, now), "a receipt inside the settle window is not yet fact — BR#22592 pacing holds").toBe(false);
    // expired epochs
    expect(trainWaitEpochExpired({
      merge_train: settled(now - 20 * 60_000),
      prs: [{ repo: "r/x", number: 1 }],
    }, now), "a receipt past the settle window with no unresolved legs — the epoch is gone").toBe(true);
    expect(trainWaitEpochExpired({
      merge_train: { state: "conflicting", legs: { 1: { state: "dead" } } },
      prs: [{ repo: "r/x", number: 1 }],
    }, now), "a dead leg can never land — the epoch is gone").toBe(true);
    expect(trainWaitEpochExpired({
      merge_train: { state: "awaiting-ci", legs: { 1: { state: "landed", merge_sha: MERGE_SHA } } },
      prs: [{ repo: "r/x", number: 1 }],
    }, now), "a landed leg whose card never closed — the epoch is gone").toBe(true);
    expect(trainWaitEpochExpired({
      merge_train: { state: "awaiting-ci", legs: { 1: { state: "landed" }, 2: { state: "awaiting-ci" } } },
      prs: [{ repo: "r/x", number: 1 }, { repo: "r/x", number: 2 }],
    }, now), "ONE unresolved leg keeps the epoch alive").toBe(false);
  });

  it("(5) the drill door itself exists and reports the merged-park sweep", async () => {
    const sweep = await kbJson("/admin.merged_park_sweep", { now: t0 });
    expect(sweep.status, JSON.stringify(sweep.body)).toBe(200);
    expect(sweep.body, "the drill reports the closed count").toHaveProperty("closed");
  });
});
