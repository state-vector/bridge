import { Miniflare } from "miniflare";
import { existsSync, realpathSync } from "node:fs";
import { afterAll, beforeAll, beforeEach, describe, expect, it } from "vitest";
import { reviewOutcome } from "./completion-fixture";

/**
 * BR#25026 — the cancelled-as-superseded deploy wrapper: a merge commit whose
 * own wrapper was CANCELLED-AS-SUPERSEDED (its sha is an ancestor of a newer
 * tip that deployed green — the machine self-heal behind a hung admission
 * lock) must settle on the SUPERSEDING tip's receipts instead of orphaning
 * the awaiting-CI hold. The two defect legs pinned here:
 *
 *  (1) slot consumption on stop-clear: a `checks_unconfirmed` stop never
 *      bounces a culprit (GH#480 — no culprit, no bounce), yet both
 *      stop-clear paths (`train.lease release line_green` and the `train.ci`
 *      stop-green arm) consumed `meta.currently` on the bounced assumption —
 *      the merge card stayed blocked-queued forever while its content sat
 *      deployed green on main (the BR#23914 shape). Bounce-aware: a bounced
 *      merge's exit IS the bounce (still consumed); an un-bounced merge
 *      keeps its settle slot (phase restored to awaiting-ci).
 *
 *  (2) the stale-CI-report wall: `train.ci` refused any evidence sha ≠
 *      merge_sha, so the tip's green receipts could never reach the settle.
 *      The executor-fed `descendants_of_merge` ancestry proof (git
 *      merge-base --is-ancestor — the hub holds no VCS credentials, BR#3516;
 *      the same executor-fed shape as the burst pass's ancestors_of_settled)
 *      re-routes the settle: green on a proven descendant tip lands the
 *      merge with `superseded_settle`/`evidence_sha` provenance and clears
 *      the moot unconfirmed stop on the dead merge sha.
 *
 *  Fail-closed edges kept: an unproved foreign sha still throws stale CI
 *  report; a foreign-sha RED never settles or stops the in-flight merge; a
 *  foreign-sha PENDING returns honest pending; a BOUNCED merge keeps its
 *  bounce exit (never resurrected by a later tip). Secondary (stale-
 *  snapshot class): pinned in br25026-ask-proxy-check.test.ts.
 */

let mf: Miniflare;
let kbNs: any;
let scenario = 0;
let hubName = "bootstrap";

const kbJson = async (path: string, b?: unknown): Promise<{ status: number; body: any }> => {
  const stub: any = await kbNs.get(kbNs.idFromName(hubName));
  const res = await stub.fetch(`https://kb${path}`, {
    method: b === undefined ? "GET" : "POST",
    headers: { "content-type": "application/json", "x-kb-admin": "1" },
    body: b === undefined ? undefined : JSON.stringify(b),
  });
  return { status: res.status, body: (await res.json()) as any };
};

const check = (id: number, name: string, conclusion: string | null, url = `https://example/ci/${id}`) =>
  ({ id, name, status: conclusion == null ? "in_progress" : "completed", conclusion, html_url: url });
const acceptedPrFn = (task_id: string, repo: string, number: number, head: string) =>
  ({ kind: "accepted_pr" as const, task_id, legs: [{ repo, number, head_sha_at_acceptance: head }] });

beforeAll(async () => {
  const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
  if (!existsSync(bundle)) {
    throw new Error("bundle missing — run: npx wrangler deploy --dry-run --outdir ../../.kb-bundle (before vitest)");
  }
  mf = new Miniflare({
    port: 0,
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

beforeEach(async () => {
  hubName = `br25026-scenario-${++scenario}`;
  await kbJson("/orient", {});
});

afterAll(async () => {
  await mf?.dispose();
});

const acquire = (repo: string, actor: string, extra: Record<string, unknown> = {}) =>
  kbJson("/train.lease", { repo, base: "main", action: "acquire", actor, ...extra });

async function laneSnap(repo: string): Promise<any> {
  const { body } = await kbJson("/train.status", { repo });
  expect(body.hub_commit).toMatch(/^[0-9a-f]{40}$/);
  return body.lanes[0];
}

const acceptedPr = null;
async function queueViaAccept(opts: { repo: string; pr: number; head?: string | null; title?: string }): Promise<string> {
  const lane = await kbJson("/train.lane", { repo: opts.repo, base: "main", actor: "drill" });
  if (String(lane.body.error ?? "").includes("lane config refused")) {
    await kbJson("/train.lane", { repo: opts.repo, base: "main", actor: "drill", spec: { required_workflows: ["Test"] } });
  }
  const impl = await kbJson("/create", { type: "task", title: opts.title ?? "IMPL: BR#25026 drill", session: "" });
  expect(impl.status).toBe(200);
  const implId = String(impl.body.id);
  const verify = await kbJson("/create", {
    type: "task", title: `VERIFY: BR#25026 drill ${implId}`, roles: ["review"],
    session: "bridge-task-BR-25026-drill-verify",
  });
  expect(verify.status).toBe(200);
  const verifyId = String(verify.body.id);
  await kbJson("/link", { src: verifyId, relation: "child_of", dst: implId });
  const head = opts.head ?? "a".repeat(40);
  const note = `verified head ${head} (drill) — PR https://github.com/${opts.repo}/pull/${opts.pr}`;
  await kbJson("/transition", { id: verifyId, to: "in_progress", actor: "drill-verifier", note: "drill: verifying" });
  const closed = await kbJson("/transition", { id: verifyId, to: "done", actor: "drill-verifier", note,
    review_result: await reviewOutcome(kbJson, verifyId, acceptedPrFn(implId, opts.repo, opts.pr, head)) });
  expect(closed.status, `verify close failed: ${JSON.stringify(closed.body)}`).toBeLessThan(400);
  return implId;
}

describe("BR#25026 superseded-wrapper settle re-route", () => {
  it("incident replay: checks_unconfirmed stop → line_green release PRESERVES the settle slot (un-bounced) → the superseding tip's green receipts land the merge with superseded_settle provenance", async () => {
    const repo = "state-vector/lane-br25026-incident", actor = "gw-25026";
    await acquire(repo, actor, { required_workflows: ["Test"] });
    const H = "a".repeat(40), M = "b".repeat(40);
    const card = await queueViaAccept({ repo, pr: 2501, head: H, title: "IMPL: BR#25026 incident drill" });
    await kbJson("/train.event", {
      repo, base: "main", kind: "merged", actor, pr: 2501,
      merge_sha: M, head_sha: H, task_id: card, merged_at: Date.now() - 90 * 60_000,
    });
    // CI unknown past the fail-closed bound → stop with NO culprit, NO bounce
    const ci = await kbJson("/train.ci", { repo, base: "main", actor, sha: M, checks: [] });
    expect(ci.body.decided).toBe("stopped_bound");
    const laneId = (await laneSnap(repo)).card;
    const stopped = (await kbJson("/get", { id: laneId })).body.meta;
    expect(stopped.stop.kind).toBe("checks_unconfirmed");
    expect(stopped.stop.culprit_task).toBeUndefined();
    // the wrapper of M is cancelled-as-superseded; the executor attests the
    // line green (the incident's release line_green). OLD: this consumed
    // meta.currently and orphaned the settle slot. NEW: the card was never
    // bounced — the slot survives, phase restored to awaiting-ci.
    const rel = await kbJson("/train.lease", { repo, base: "main", action: "release", actor, line_green: true });
    expect(rel.status).toBeLessThan(400);
    const preserved = (await kbJson("/get", { id: laneId })).body.meta;
    expect(preserved.stop ?? null).toBeNull();
    expect(preserved.currently?.phase).toBe("awaiting-ci");
    expect(preserved.currently?.merge_sha).toBe(M);
    // the card stayed parked awaiting-ci — never orphaned blocked-queued
    const parked = (await kbJson("/get", { id: card })).body;
    expect(parked.meta?.merge_train?.state).toBe("awaiting-ci");
    // re-acquire and feed the SUPERSEDING tip's receipts with executor-fed
    // commit ancestry (T is a verified descendant of M — git merge-base
    // --is-ancestor; the proof list must cover the evidence sha itself)
    await acquire(repo, actor);
    const T = "c".repeat(40);
    const tip = await kbJson("/train.ci", { repo, base: "main", actor, sha: T, checks: [check(1, "Test", "success")], descendants_of_merge: [T] });
    expect(tip.status, JSON.stringify(tip.body)).toBeLessThan(400);
    expect(tip.body.decided).toBe("landed");
    expect(tip.body.superseded_settle).toBe(T);
    expect(tip.body.merge_sha).toBe(M);
    // the merge card closed on the tip's receipts; the lane is idle
    const done = (await kbJson("/get", { id: card })).body;
    expect(done.status).toBe("done");
    const lane = (await kbJson("/get", { id: laneId })).body.meta;
    expect(lane.currently ?? null).toBeNull();
    expect(lane.stop ?? null).toBeNull();
    await kbJson("/train.lease", { repo, base: "main", action: "release", actor });
  });

  it("re-route from awaiting-ci (no stop): the superseding tip's green receipts land the merge; a SHORT sha in the proof covers its full form", async () => {
    const repo = "state-vector/lane-br25026-reroute", actor = "gw-25026b";
    await acquire(repo, actor, { required_workflows: ["Test"] });
    const H = "d".repeat(40), M = "e".repeat(40);
    const card = await queueViaAccept({ repo, pr: 2502, head: H, title: "IMPL: BR#25026 reroute drill" });
    await kbJson("/train.event", { repo, base: "main", kind: "merged", actor, pr: 2502, merge_sha: M, head_sha: H, task_id: card, merged_at: Date.now() });
    const T = "f".repeat(40);
    // the executor feeds ancestry in SHORT form (7-hex) — prefix-covers the
    // evidence sha T (full sha and short form are the same commit)
    const tip = await kbJson("/train.ci", { repo, base: "main", actor, sha: T, checks: [check(2, "Test", "success")], descendants_of_merge: [T.slice(0, 7)] });
    expect(tip.status, JSON.stringify(tip.body)).toBeLessThan(400);
    expect(tip.body.decided).toBe("landed");
    expect(tip.body.superseded_settle).toBe(T);
    expect((await kbJson("/get", { id: card })).body.status).toBe("done");
    await kbJson("/train.lease", { repo, base: "main", action: "release", actor });
  });

  it("fail-closed edges: unproved foreign sha still throws stale CI report; a foreign-sha RED never settles or stops; foreign-sha PENDING stays honest; a BOUNCED merge keeps its exit", async () => {
    const repo = "state-vector/lane-br25026-failclosed", actor = "gw-25026c";
    await acquire(repo, actor, { required_workflows: ["Test"] });
    const H = "1".repeat(40), M = "2".repeat(40);
    const card = await queueViaAccept({ repo, pr: 2503, head: H, title: "IMPL: BR#25026 fail-closed drill" });
    await kbJson("/train.event", { repo, base: "main", kind: "merged", actor, pr: 2503, merge_sha: M, head_sha: H, task_id: card, merged_at: Date.now() });
    const T = "3".repeat(40);
    // (a) green tip, NO ancestry proof → the stale-CI wall stands (now naming the fix)
    const unproved = await kbJson("/train.ci", { repo, base: "main", actor, sha: T, checks: [check(3, "Test", "success")] });
    expect(unproved.status).toBeGreaterThanOrEqual(400);
    expect(String(unproved.body.error)).toContain("stale CI report");
    expect(String(unproved.body.error)).toContain("BR#25026");
    // (b) proof present but the tip is RED → never settles, never stops
    const redTip = await kbJson("/train.ci", { repo, base: "main", actor, sha: T, checks: [check(4, "Test", "failure")], descendants_of_merge: [T] });
    expect(redTip.status).toBeGreaterThanOrEqual(400);
    expect(String(redTip.body.error)).toContain("foreign-sha red never settles");
    const afterRed = (await kbJson("/get", { id: (await laneSnap(repo)).card })).body.meta;
    expect(afterRed.stop ?? null).toBeNull(); // a foreign red must NOT stop the lane
    expect(afterRed.currently?.merge_sha).toBe(M); // the merge slot untouched
    // (c) proof present, tip still settling → honest pending, nothing moves
    const pendingTip = await kbJson("/train.ci", { repo, base: "main", actor, sha: T, checks: [check(5, "Test", null)], descendants_of_merge: [T] });
    expect(pendingTip.status).toBeLessThan(400);
    expect(pendingTip.body.decided).toBe("pending");
    expect(pendingTip.body.superseding_tip).toBe(true);
    expect((await kbJson("/get", { id: card })).body.status).toBe("blocked");
    await kbJson("/train.lease", { repo, base: "main", action: "release", actor });

    // (d) the bounced class: a CONFIRMED red stop bounces the culprit, and
    // the line-green release still consumes the slot (the bounce owns the
    // exit) — a later tip feed finds the lane idle, never resurrects it
    const repo2 = "state-vector/lane-br25026-bounced", actor2 = "gw-25026d";
    await acquire(repo2, actor2, { required_workflows: ["Test"] });
    const H2 = "4".repeat(40), M2 = "5".repeat(40);
    const card2 = await queueViaAccept({ repo: repo2, pr: 2504, head: H2, title: "IMPL: BR#25026 bounced drill" });
    await kbJson("/train.event", { repo: repo2, base: "main", kind: "merged", actor: actor2, pr: 2504, merge_sha: M2, head_sha: H2, task_id: card2, merged_at: Date.now() });
    const stopRed = await kbJson("/train.ci", { repo: repo2, base: "main", actor: actor2, sha: M2, checks: [check(6, "Test", "failure")] });
    expect(stopRed.body.decided).toBe("stopped");
    const bounced = (await kbJson("/get", { id: card2 })).body;
    expect(bounced.meta?.merge_train?.state).toBe("stopped");
    const laneId2 = (await laneSnap(repo2)).card;
    await kbJson("/train.lease", { repo: repo2, base: "main", action: "release", actor: actor2, line_green: true });
    const consumed = (await kbJson("/get", { id: laneId2 })).body.meta;
    expect(consumed.currently ?? null).toBeNull(); // legacy consume preserved for bounced merges
    await acquire(repo2, actor2);
    const T2 = "6".repeat(40);
    const idle = await kbJson("/train.ci", { repo: repo2, base: "main", actor: actor2, sha: T2, checks: [check(7, "Test", "success")], descendants_of_merge: [M2] });
    expect(idle.body.decided).toBe("idle"); // the bounce owns the card — no resurrection
    expect((await kbJson("/get", { id: card2 })).body.meta?.merge_train?.state).toBe("stopped");
    await kbJson("/train.lease", { repo: repo2, base: "main", action: "release", actor: actor2 });
  });

  it("BR#5679 cross-gateway stop-clear preserved: a non-holder's exact-head green returns line_green (never throws, never lands) and keeps the slot for the lease holder", async () => {
    const repo = "state-vector/lane-br25026-leaseless", holder = "gw-25026e";
    await acquire(repo, holder, { required_workflows: ["Test"] });
    const H = "7".repeat(40), M = "8".repeat(40);
    const card = await queueViaAccept({ repo, pr: 2505, head: H, title: "IMPL: BR#25026 leaseless drill" });
    await kbJson("/train.event", { repo, base: "main", kind: "merged", actor: holder, pr: 2505, merge_sha: M, head_sha: H, task_id: card, merged_at: Date.now() - 90 * 60_000 });
    const ci = await kbJson("/train.ci", { repo, base: "main", actor: holder, sha: M, checks: [] });
    expect(ci.body.decided).toBe("stopped_bound");
    // a DIFFERENT gateway (no lease) feeds the exact-head green — BR#5679's
    // stop-clear-from-elsewhere receipt must keep working
    const other = await kbJson("/train.ci", { repo, base: "main", actor: "gw-elsewhere", sha: M, checks: [check(8, "Test", "success")] });
    expect(other.status, JSON.stringify(other.body)).toBeLessThan(400);
    expect(other.body.decided).toBe("line_green");
    const laneId = (await laneSnap(repo)).card;
    const after = (await kbJson("/get", { id: laneId })).body.meta;
    expect(after.stop ?? null).toBeNull();
    expect(after.currently?.phase).toBe("awaiting-ci"); // slot kept for the holder
    expect((await kbJson("/get", { id: card })).body.status).toBe("blocked");
    // the HOLDER settles on this very call
    const settle = await kbJson("/train.ci", { repo, base: "main", actor: holder, sha: M, checks: [check(9, "Test", "success")] });
    expect(settle.body.decided).toBe("landed");
    expect(settle.body.superseded_settle ?? null).toBeNull(); // same-sha evidence
    expect((await kbJson("/get", { id: card })).body.status).toBe("done");
    await kbJson("/train.lease", { repo, base: "main", action: "release", actor: holder });
  });

  it("train.event landed: an un-bounced stopped merge lands on green evidence (the evidence the stop was missing); with a superseding head + ancestry the landed stamps superseded_settle; a bounced stop and an unproved head still refuse", async () => {
    // (a) un-bounced stopped merge lands directly on its own green evidence
    const repo = "state-vector/lane-br25026-landed", actor = "gw-25026f";
    await acquire(repo, actor, { required_workflows: ["Test"] });
    const H = "9".repeat(40), M = "b".repeat(40);
    const card = await queueViaAccept({ repo, pr: 2506, head: H, title: "IMPL: BR#25026 landed drill" });
    await kbJson("/train.event", { repo, base: "main", kind: "merged", actor, pr: 2506, merge_sha: M, head_sha: H, task_id: card, merged_at: Date.now() - 90 * 60_000 });
    await kbJson("/train.ci", { repo, base: "main", actor, sha: M, checks: [] }); // bound stop
    const landed = await kbJson("/train.event", { repo, base: "main", kind: "landed", actor, pr: 2506, merge_sha: M, checks: [check(10, "Test", "success")] });
    expect(landed.status, JSON.stringify(landed.body)).toBeLessThan(400);
    expect(landed.body.kind).toBe("landed");
    expect((await kbJson("/get", { id: card })).body.status).toBe("done");
    await kbJson("/train.lease", { repo, base: "main", action: "release", actor });

    // (b) landed citing a SUPERSEDING head with ancestry proof → lands with provenance
    const repo2 = "state-vector/lane-br25026-landed-tip", actor2 = "gw-25026g";
    await acquire(repo2, actor2, { required_workflows: ["Test"] });
    const H2 = "c".repeat(40), M2 = "d".repeat(40);
    const card2 = await queueViaAccept({ repo: repo2, pr: 2507, head: H2, title: "IMPL: BR#25026 landed-tip drill" });
    await kbJson("/train.event", { repo: repo2, base: "main", kind: "merged", actor: actor2, pr: 2507, merge_sha: M2, head_sha: H2, task_id: card2, merged_at: Date.now() - 90 * 60_000 });
    await kbJson("/train.ci", { repo: repo2, base: "main", actor: actor2, sha: M2, checks: [] }); // bound stop
    const T2 = "e".repeat(40);
    const landedTip = await kbJson("/train.event", { repo: repo2, base: "main", kind: "landed", actor: actor2, pr: 2507, merge_sha: M2, head_sha: T2, checks: [check(11, "Test", "success")], descendants_of_merge: [T2] });
    expect(landedTip.status, JSON.stringify(landedTip.body)).toBeLessThan(400);
    expect(landedTip.body.superseded_settle).toBe(T2);
    expect(landedTip.body.merge_sha).toBe(M2);
    expect((await kbJson("/get", { id: card2 })).body.status).toBe("done");
    await kbJson("/train.lease", { repo: repo2, base: "main", action: "release", actor2 });

    // (c) landed citing a foreign head WITHOUT the proof → refused
    const repo3 = "state-vector/lane-br25026-landed-noproof", actor3 = "gw-25026h";
    await acquire(repo3, actor3, { required_workflows: ["Test"] });
    const H3 = "f".repeat(40), M3 = "0".repeat(40);
    const card3 = await queueViaAccept({ repo: repo3, pr: 2508, head: H3, title: "IMPL: BR#25026 landed-noproof drill" });
    await kbJson("/train.event", { repo: repo3, base: "main", kind: "merged", actor: actor3, pr: 2508, merge_sha: M3, head_sha: H3, task_id: card3, merged_at: Date.now() });
    const T3 = "2".repeat(40);
    const noProof = await kbJson("/train.event", { repo: repo3, base: "main", kind: "landed", actor: actor3, pr: 2508, merge_sha: M3, head_sha: T3, checks: [check(12, "Test", "success")] });
    expect(noProof.status).toBeGreaterThanOrEqual(400);
    expect(String(noProof.body.error)).toContain("descendants_of_merge");
    expect(String(noProof.body.error)).toContain("BR#25026");
    // (d) a BOUNCED stop still refuses the landed (the bounce owns the exit)
    const redStop = await kbJson("/train.ci", { repo: repo3, base: "main", actor: actor3, sha: M3, checks: [check(13, "Test", "failure")] });
    expect(redStop.body.decided).toBe("stopped");
    const refused = await kbJson("/train.event", { repo: repo3, base: "main", kind: "landed", actor: actor3, pr: 2508, merge_sha: M3, checks: [check(14, "Test", "success")] });
    expect(refused.status).toBeGreaterThanOrEqual(400);
    expect(String(refused.body.error)).toContain("train:landed with no awaiting-CI merge on the lane");
    expect((await kbJson("/get", { id: card3 })).body.meta?.merge_train?.state).toBe("stopped");
    await kbJson("/train.lease", { repo: repo3, base: "main", action: "release", actor: actor3 });
  });
});
