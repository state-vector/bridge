import { Miniflare } from "miniflare";
import { existsSync, realpathSync } from "node:fs";
import { afterAll, beforeAll, describe, expect, it } from "vitest";

/**
 * BR#29110 — a coverage bounce of a delivered card may never rest in
 * unowned `todo` on a note no role can act on.
 *
 * The BR#28571 shape (2026-12-14→17, 55h parked): a delivered card queued on
 * the merge train took one authored push; the executor coverage-bounced it
 * (blocked → todo, "the verify pool re-verifies at the new head") — but the
 * hub spawns a Verify only when a card ENTERS in_review, the bounced parent
 * keeps roles:[impl] so no review-pool agent can claim it, and its old Verify
 * child is done for the OLD head. Nothing could advance the card for ~55h
 * while the CRITICAL fix sat green, signed, unmerged; a recovery duty even
 * closed "repaired_reconciled" on the premise that the bounce had "already
 * routed" the parent to the verify pool — nothing was routed.
 *
 * Laws pinned here (acceptance, observable):
 *   1. Within the same pass, the coverage bounce of a delivered card mints a
 *      fresh role:review re-verify duty AT THE NEW HEAD — child_of the card,
 *      review_offer pinned to the bounce head (the machine analogue of the
 *      BR#20312 resubmission pin), acceptance criteria snapshot riding — so
 *      a verify-pool agent can claim it and accept the new head.
 *   2. The loop closes: a fresh-session verifier accepts the minted duty at
 *      the pinned head and the card re-queues onto the train (the exact
 *      BR#29107 recovery, minus the 55 hours).
 *   3. No duplicate rounds: an OPEN verify child already bound to the card
 *      suppresses a second mint (one round per bounce episode; the open
 *      duty IS the fresh Verify).
 *   4. A recovery duty closing on a coverage-bounced subject that claims the
 *      parent was "already routed to the verify pool" must CITE the open
 *      verify child it observed — no open child, no such close (gate).
 */

let mf: Miniflare;
let kbNs: any;

const kbJson = async (path: string, body?: unknown): Promise<{ status: number; body: any }> => {
  const stub: any = await kbNs.get(kbNs.idFromName("global"));
  const res = await stub.fetch(`https://kb${path}`, {
    method: body === undefined ? "GET" : "POST",
    headers: { "content-type": "application/json", "x-kb-admin": "1" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  return { status: res.status, body: (await res.json()) as any };
};

const task = async (title: string, extra: Record<string, unknown> = {}) => {
  const r = await kbJson("/create", { type: "task", title, ...extra });
  expect(r.status, `create failed: ${JSON.stringify(r.body)}`).toBe(200);
  return String(r.body.id);
};

async function healthyLane(repo: string, gw: string): Promise<void> {
  const lane = await kbJson("/train.lane", { repo, base: "main", actor: "drill", spec: { required_workflows: ["Test"] } });
  expect(lane.body.error ?? "").toBe("");
  const a = await kbJson("/train.lease", { repo, base: "main", action: "acquire", actor: gw });
  expect(a.body.error ?? "", `lease failed: ${JSON.stringify(a.body)}`).toBe("");
}

/** The delivered-and-queued shape the executor walks: impl claim, typed
 *  pr_merged park, independent fixture review accepting the PR at `head`. */
async function queuedDeliveredCard(repo: string, pr: number, head: string): Promise<string> {
  const id = await task(`BR#29110 delivered card specimen ${pr}`);
  expect((await kbJson("/transition", { id, to: "in_progress", actor: "impl-br29110", note: "impl" })).status).toBe(200);
  const park = await kbJson("/transition", {
    id, to: "blocked", actor: "impl-br29110",
    note: `merge-train: queued — VERIFY ACCEPT (drill). PR ${repo}#${pr} head ${head}.`,
    await_event: { event: "pr_merged", repo, n: pr },
  });
  expect(park.status, `park failed: ${JSON.stringify(park.body)}`).toBe(200);
  await completePrReview(id, [{ repo, number: pr, head_sha_at_acceptance: head }]);
  expect((await kbJson("/get", { id })).body.meta?.merge_train?.state).toBe("queued");
  return id;
}

/** The completion-fixture independent review: a REAL verify duty claimed and
 *  closed accepted_pr through the hub's own gates — never a stamped row. */
async function completePrReview(task_id: string, legs: { repo: string; number: number; head_sha_at_acceptance: string }[]) {
  const session = `fixture-review-${crypto.randomUUID()}`;
  const duty = await kbJson("/create", { type: "task", title: "Independent fixture PR review", roles: ["review"], session });
  expect(duty.status).toBe(200);
  const id = String(duty.body.id);
  expect((await kbJson("/link", { src: id, relation: "child_of", dst: task_id })).status).toBe(200);
  expect((await kbJson("/transition", { id, to: "in_progress", actor: "fixture-reviewer", session })).status).toBe(200);
  const subject = (await kbJson("/get", { id })).body.meta?.review_subject;
  expect(subject, "the hub must capture the review subject before acceptance").toBeTruthy();
  const close = await kbJson("/transition", {
    id, to: "done", actor: "fixture-reviewer", session,
    note: legs.map(l => `https://github.com/${l.repo}/pull/${l.number} head ${l.head_sha_at_acceptance}`).join("; "),
    review_result: { kind: "accepted_pr", task_id, subject_revision: subject.revision, legs },
  });
  expect(close.status, `review close failed: ${JSON.stringify(close.body)}`).toBe(200);
  return id;
}

/** OPEN `Verify:` duties child_of `parentId`, read through the relations door. */
async function verifyDutyChildrenOf(parentId: string): Promise<string[]> {
  const rel = await kbJson("/relations", { id: parentId });
  expect(rel.status).toBe(200);
  const childIds = (rel.body?.relations ?? [])
    .filter((r: any) => r.relation === "child_of" && r.dir === "in")
    .map((r: any) => String(r.artefact_id));
  if (!childIds.length) return [];
  const open = ((await kbJson("/list", { type: "task", limit: 200 })).body?.artefacts ?? []).filter(
    (t: any) => childIds.includes(String(t.id))
      && String(t.title ?? "").startsWith("Verify:")
      && !["done", "superseded"].includes(String(t.status)),
  );
  return open.map((t: any) => String(t.id));
}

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
      compatibilityDate: "2025-09-25",
      durableObjects: { KB: { className: "KnowledgeHub", useSQLite: true } },
    }],
  });
  kbNs = await mf.getDurableObjectNamespace("KB");
  await kbJson("/orient", {});
});

afterAll(async () => {
  await mf?.dispose();
});

describe("BR#29110 leg 1 — the coverage bounce mints the re-verify round (the red replay)", () => {
  it("coverage bounce of a delivered card → an OPEN role:review re-verify duty exists at the new head, in the SAME pass", async () => {
    const REPO = "state-vector/bounce-reverify";
    await healthyLane(REPO, "gw-br29110-a");
    const headA = "a".repeat(40);
    const headB = "b".repeat(40);
    const id = await queuedDeliveredCard(REPO, 310, headA);

    // the BR#28571 bounce: one authored CI-marker push, head moved past the
    // accepted verdict, the executor coverage-bounces the queued card
    const bounced = await kbJson("/train.event", {
      repo: REPO, base: "main", kind: "bounced", actor: "gw-br29110-a",
      pr: 310, task_id: id, head_sha: headB, bounce_kind: "coverage",
      reason: `PR #310 head moved past the accepted verdict ${headA.slice(0, 9)} — the verify pool re-verifies at the new head`,
    });
    expect(bounced.body.error ?? "", `bounce failed: ${JSON.stringify(bounced.body)}`).toBe("");
    expect(bounced.body.bounce_kind).toBe("coverage");

    const cur = (await kbJson("/get", { id })).body;
    // the release itself stays legal (todo, repair pool) …
    expect(cur.status).toBe("todo");
    // … but the card must NOT rest there on the note alone: the same pass
    // mints the fresh verify round the note promises
    const duties = await verifyDutyChildrenOf(id);
    expect(duties.length, "no open verify child at the new head — the bounced card rests unowned (the BR#28571 defect)").toBe(1);
    const dutyId = duties[0];
    const duty = (await kbJson("/get", { id: dutyId })).body;
    expect(duty.roles).toContain("review");
    // the duty names the bounce and the head it must verify
    expect(String(duty.body_md ?? "")).toContain(headB.slice(0, 9));
    expect(String(duty.body_md ?? "")).toContain("coverage bounce");
    // the machine pin: the parent's review target names the NEW head (the
    // BR#20312 resubmission analogue) and the duty's offer matches it
    const pin = cur.meta?.review_target;
    expect(pin?.kind).toBe("pull_request");
    expect(pin?.legs?.[0]?.repo).toBe(REPO);
    expect(pin?.legs?.[0]?.number).toBe(310);
    expect(pin?.legs?.[0]?.head_sha_at_acceptance).toBe(headB);
    expect(duty.meta?.review_offer?.target?.legs?.[0]?.head_sha_at_acceptance).toBe(headB);
    expect(duty.meta?.review_offer?.revision).toBe(cur.meta?.work_revision ?? "legacy");
    // the starvation boost rides (BR#4068) — the bounced card is hot work
    expect(Number(cur.meta?.boosted ?? 0)).toBeGreaterThan(0);
  });
});

describe("BR#29110 leg 2 — the loop closes: fresh verify accepts the new head, the train re-queues", () => {
  it("a fresh-session verifier claims the minted duty, accepts at the pinned head, and the card re-queues onto the train", async () => {
    const REPO = "state-vector/bounce-requeue";
    await healthyLane(REPO, "gw-br29110-b");
    const headA = "c".repeat(40);
    const headB = "d".repeat(40);
    const id = await queuedDeliveredCard(REPO, 320, headA);
    const bounced = await kbJson("/train.event", {
      repo: REPO, base: "main", kind: "bounced", actor: "gw-br29110-b",
      pr: 320, task_id: id, head_sha: headB, bounce_kind: "coverage",
      reason: `PR #320 head moved past the accepted verdict ${headA.slice(0, 9)} — the verify pool re-verifies at the new head`,
    });
    expect(bounced.body.error ?? "").toBe("");
    const duties = await verifyDutyChildrenOf(id);
    expect(duties.length).toBe(1);
    const dutyId = duties[0];

    // the BR#29107 recovery, minus the 55 hours: a fresh session verifies the
    // new head and accepts through the hub's own gates
    const session = `fresh-verifier-${crypto.randomUUID()}`;
    expect((await kbJson("/transition", { id: dutyId, to: "in_progress", actor: "fixture-reviewer", session })).status).toBe(200);
    const subject = (await kbJson("/get", { id: dutyId })).body.meta?.review_subject;
    expect(subject?.task_id ?? "").toBe(id);
    const close = await kbJson("/transition", {
      id: dutyId, to: "done", actor: "fixture-reviewer", session,
      note: `re-verified at the bounce head https://github.com/${REPO}/pull/320 head ${headB}`,
      review_result: { kind: "accepted_pr", task_id: id, subject_revision: subject.revision,
        legs: [{ repo: REPO, number: 320, head_sha_at_acceptance: headB }] },
    });
    expect(close.status, `accept close failed: ${JSON.stringify(close.body)}`).toBe(200);

    const cur = (await kbJson("/get", { id })).body;
    expect(cur.status).toBe("blocked");
    expect(cur.meta?.merge_train?.state).toBe("queued");
    const leg = (cur.meta?.prs ?? cur.meta?.merge_train?.legs ?? []).find?.((l: any) => Number(l.number) === 320) ?? cur.meta?.pr;
    expect(String(leg?.head_sha_at_acceptance ?? "")).toBe(headB);
  });
});

describe("BR#29110 leg 3 — one round per bounce episode (no duplicate mints)", () => {
  it("a second coverage bounce while the re-verify duty is open does NOT mint a duplicate round", async () => {
    const REPO = "state-vector/bounce-dedupe";
    await healthyLane(REPO, "gw-br29110-c");
    const headA = "e".repeat(40);
    const headB = "f".repeat(40);
    const headC = "1".repeat(40);
    const id = await queuedDeliveredCard(REPO, 330, headA);
    expect((await kbJson("/train.event", {
      repo: REPO, base: "main", kind: "bounced", actor: "gw-br29110-c",
      pr: 330, task_id: id, head_sha: headB, bounce_kind: "coverage",
      reason: "head moved past the accepted verdict — the verify pool re-verifies at the new head",
    })).body.error ?? "").toBe("");
    const first = await verifyDutyChildrenOf(id);
    expect(first.length).toBe(1);

    // the head moves AGAIN while the first round is still open (verifier
    // mid-flight): no second duty — the open round IS the fresh Verify
    expect((await kbJson("/train.event", {
      repo: REPO, base: "main", kind: "bounced", actor: "gw-br29110-c",
      pr: 330, task_id: id, head_sha: headC, bounce_kind: "coverage",
      reason: "head moved past the accepted verdict — the verify pool re-verifies at the new head",
    })).body.error ?? "").toBe("");
    expect((await verifyDutyChildrenOf(id)).length).toBe(1);
    expect((await verifyDutyChildrenOf(id))[0]).toBe(first[0]);
    // the open round's pin was not moved mid-flight
    const duty = (await kbJson("/get", { id: first[0] })).body;
    expect(duty.meta?.review_offer?.target?.legs?.[0]?.head_sha_at_acceptance).toBe(headB);
  });
});

describe("BR#29110 leg 4 — a recovery duty may not close on the bounce note's word alone", () => {
  it("closing on 'already routed to the verify pool' requires citing the open verify child it observed", async () => {
    const REPO = "state-vector/bounce-recovery";
    await healthyLane(REPO, "gw-br29110-d");
    const headA = "2".repeat(40);
    const headB = "3".repeat(40);
    const id = await queuedDeliveredCard(REPO, 340, headA);
    expect((await kbJson("/train.event", {
      repo: REPO, base: "main", kind: "bounced", actor: "gw-br29110-d",
      pr: 340, task_id: id, head_sha: headB, bounce_kind: "coverage",
      reason: "head moved past the accepted verdict — the verify pool re-verifies at the new head",
    })).body.error ?? "").toBe("");
    const duties = await verifyDutyChildrenOf(id);
    expect(duties.length).toBe(1);

    // the BR#28604 shape: a queue-binding recovery duty submits
    // "repaired_reconciled" premised on the bounce note's routing claim
    const session = `recovery-${crypto.randomUUID()}`;
    const duty = await task(`Recovery duty for ${id}`, {
      roles: ["impl"],
      meta: {
        completion: { kind: "execution", outcome: "The affected task has a verified delivery path, or a receipt-backed terminal disposition." },
        machine_duty: { by: "recovery", kind: "task-recovery", subject: id, reason: "queue_binding" },
      },
    });
    expect((await kbJson("/transition", { id: duty, to: "in_progress", actor: "recovery-br29110", session })).status).toBe(200);

    // WITHOUT a citation (and with the verify child it names absent): the
    // disposition submission is refused — the claim describes state that
    // does not exist
    const bare = await kbJson("/transition", {
      id: duty, to: "in_review", actor: "recovery-br29110", session,
      note: "repaired_reconciled — the parent's resume condition is already routed by the train coverage bounce to the verify pool",
      execution_result: { outcome: "repaired_reconciled — resume condition already routed to the verify pool", receipts: ["bounce note quoted verbatim"] },
    });
    expect(bare.status, `the routing claim submitted WITHOUT citing an open verify child: ${JSON.stringify(bare.body)}`).toBeGreaterThanOrEqual(400);
    expect(String(bare.body.error ?? "")).toMatch(/gate:/);
    expect(String(bare.body.error ?? "")).toMatch(/verify (child|pool)/i);

    // WITH the citation (the open child this duty actually observed): accepted
    const cited = await kbJson("/transition", {
      id: duty, to: "in_review", actor: "recovery-br29110", session,
      note: `repaired_reconciled — observed open verify child ${duties[0]} at the new head; the verify pool owns the re-verify`,
      execution_result: { outcome: "repaired_reconciled — resume condition routed to the verify pool", receipts: [`open verify child ${duties[0]} observed first-hand`] },
    });
    expect(cited.status, `the cited submission refused: ${JSON.stringify(cited.body)}`).toBe(200);
    expect((await kbJson("/get", { id: duty })).body.status).toBe("in_review");
  });
});
