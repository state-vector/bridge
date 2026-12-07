import { Miniflare } from "miniflare";
import { existsSync, readFileSync, realpathSync } from "node:fs";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { decideRecoveryCoalesce } from "../src/kb/core.ts";
import { reviewOutcome } from "./completion-fixture";

/**
 * BR#26407 — the stopped-attempt diagnosis sweep can never assign a CLOSED
 * duty as the live diagnostician.
 *
 * The live defect (2026-12-07, specimen BR#26309): the scoped verifier's
 * gen11 attempt 949750-1796671196931 stopped quiesced (writers
 * process_group_empty) behind the unreconciled prepared operation
 * br26309-gen11-scoped-fixture-redispatch-02, so the hold is
 * unknown_operations. The sweep's re-arm consumed ensureTaskRecovery's
 * BR#14583 coalesce cite: for an UNPARKED subject (park.blockedTs null)
 * the stability check is trivially true, so the most recent DONE
 * task-recovery duty for the subject — BR#26322, which had diagnosed the
 * EARLIER gen10 retry_budget hold and closed done with an accepted
 * execution review — came back as the "assigned" duty. The sweep then
 * stamped meta.execution_diagnosis = {generation: 11, hold:
 * "unknown_operations", duty: "BR#26322"} on every sweep tick (live
 * history seq 2950335 → 2950723, five minutes apart). A done card can
 * never be claimed or settled, and the BR#18198 self-heal cannot fire
 * either (acceptAttemptDiagnosis refuses while a prepared operation
 * exists — correctly), so the starved hold never gets a live diagnostic
 * and the subject's ordinary continuation stays fenced forever.
 *
 * Law pinned here (repairBlockedWait's BR#14583 done-duty bind guard,
 * extended to the diagnosis stage):
 *   1. A closed coalesce cite is never consumed as a live diagnosis
 *      assignment: requireOpenDuty makes decideRecoveryCoalesce spawn
 *      fresh for a done/superseded lastDuty, and the sweep refuses to
 *      stamp any closed duty id (audited; the refusal precedes the
 *      stamp write).
 *   2. The fresh duty is a real claimable task-recovery duty (todo,
 *      unowned, subject-bound) and the stamp names IT.
 *   3. The pre-existing live stale-stamp shape (a stamp already pointing
 *      at the done duty) heals on the next pass: the BR#18198 self-heal
 *      still refuses (prepared op), the re-arm spawns fresh, the stamp
 *      moves to the fresh duty.
 *   4. Stability: with the stamp naming the open fresh duty, subsequent
 *      passes neither re-spawn nor re-stamp.
 *   5. No regression: live-duty dedupe and the legitimate closed-duty
 *      cite for reference-only callers are unchanged (pure decision
 *      pinned).
 */

let mf: Miniflare;
let kbNs: any;

const rig = `import { KnowledgeHub } from "./index.js";
  export class DiagnosisCiteRig extends KnowledgeHub {
    async fetch(request) {
      const path = new URL(request.url).pathname;
      if (path === "/fixture/stopped-attempt") {
        const { id, op_id, attempt_id, done_duty, stale_stamp } = await request.json();
        const now = Date.now();
        const state = {
          policy_version: 1, revision: 0, generation: 11,
          attempt: { generation: 11, attempt_id, host: "fixture-host", session: "fixture-session-" + id,
            lease_until: now - 20 * 60_000, action_deadline: now - 18 * 60_000,
            executor: null, began_at: now - 40 * 60_000, phase: "quiesced", checkpoint: null, restored_tree: null },
          requirements: {}, messages: [],
          operations: [{ id: op_id, action: "fixture external dispatch", input_revision: "main=fc0c5d43a7e55b72309f42002d34d9dd9f2ad115",
            deadline: now + 30 * 60_000, state: "prepared", receipts: [] }],
          budget_exhaustions: 9, budget_exhausted_at: now - 25 * 60_000, failure_charged_generation: 11,
          retry_strategy: null,
          attempt_diagnosis: { generation: 10, attempt_id: "949750-1796670409316", hold: "retry_budget", duty: done_duty,
            accepted_by: "system:recovery", accepted_at: now - 10 * 60_000 },
          startup_interrupt: null, recovery_permit: null, delivery: null, handoff: { phase: "none" },
          terminal: { generation: 11, attempt_id, host: "fixture-host", session: "fixture-session-" + id,
            phase: "quiesced", writers: "process_group_empty",
            outcome: { kind: "interrupted", exit_code: null, stdout_tail: "fixture", stderr_tail: "acp timed out (budget + grace exhausted)" } },
          external_wait: null, coordination_wait_intent: null,
        };
        this.state.storage.sql.exec("INSERT INTO execution_state (task_id, state, worker_token_id) VALUES (?, ?, '') ON CONFLICT(task_id) DO UPDATE SET state=excluded.state", id, JSON.stringify(state));
        if (stale_stamp) {
          this.state.storage.sql.exec("UPDATE artefacts SET meta=json_set(meta,'$.execution_diagnosis',json(?)) WHERE id=?",
            JSON.stringify({ generation: 11, hold: "unknown_operations", duty: done_duty }), id);
        }
        return Response.json({ ok: true });
      }
      if (path === "/fixture/attempt-diagnosis") {
        await this.scheduleAttemptDiagnosis();
        return Response.json({ ok: true });
      }
      if (path === "/fixture/duties-of") {
        const { subject } = await request.json();
        const rows = this.state.storage.sql.exec(
          "SELECT a.id, a.status, a.owner FROM artefacts a WHERE a.type='task' AND json_extract(a.meta,'$.machine_duty.subject')=? ORDER BY a.created_ts, a.id",
          subject).toArray();
        return Response.json({ duties: rows.map(r => ({ id: r.id, status: r.status, owner: r.owner })) });
      }
      return super.fetch(request);
    }
  }
  export default { fetch() { return new Response("fixture"); } };`;

const kbJson = async (path: string, body?: unknown): Promise<{ status: number; body: any }> => {
  const stub: any = await kbNs.get(kbNs.idFromName("global"));
  const res = await stub.fetch(`https://kb${path}`, {
    method: body === undefined ? "GET" : "POST",
    headers: { "content-type": "application/json", "x-kb-admin": "1" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  return { status: res.status, body: (await res.json()) as any };
};

const get = async (id: string) => (await kbJson("/get", { id })).body;

/** Accept the subject's exact submission via the hub-SPAWNED verify duty —
 *  the acceptance event that drives applyCurrentReview (br17626 pattern). */
const acceptSpawnedExecutionReview = async (dutyId: string, task_id: string, receipts: string[]) => {
  const session = `fixture-review-${crypto.randomUUID()}`;
  expect((await kbJson("/transition", { id: dutyId, to: "in_progress", actor: "fixture-reviewer", session })).status).toBe(200);
  const closed = await kbJson("/transition", { id: dutyId, to: "done", actor: "fixture-reviewer", session,
    review_result: await reviewOutcome(kbJson, dutyId, { kind: "accepted_execution", task_id, receipts }) });
  expect(closed.status, `spawned duty close failed: ${JSON.stringify(closed.body)}`).toBe(200);
};

/** Create the prior duty for the subject and run it through the real gated
 *  close: in_progress → in_review (execution_result) → spawned verify
 *  accepted → done. Leaves a disposition + accepted_execution review — the
 *  exact BR#26322 (closed) / BR#26324 (accepted) live shape. */
const seedDoneDuty = async (subject: string): Promise<string> => {
  const created = await kbJson("/create", { type: "task",
    title: "Restore execution environment: BR#26407 fixture prior duty",
    // createTaskRecovery stamps completion {kind:"execution"} on every
    // spawned recovery duty — without it completionContract defaults to
    // "delivery" and the review-needs-pr gate expects a PR link.
    meta: { completion: { kind: "execution", outcome: "The affected task has a verified delivery path, or a receipt-backed terminal disposition." },
      machine_duty: { by: "recovery", kind: "task-recovery", subject, reason: "execution_environment" } } });
  expect(created.status, JSON.stringify(created.body)).toBe(200);
  const duty = String(created.body.id);
  const session = `fixture-recovery-${crypto.randomUUID()}`;
  expect((await kbJson("/transition", { id: duty, to: "in_progress", actor: "fixture-recovery", session })).status).toBe(200);
  const submission = await kbJson("/transition", { id: duty, to: "in_review", actor: "fixture-recovery", session,
    execution_result: { outcome: "environment_restored fixture disposition (covers an earlier generation, not gen11)",
      receipts: ["fixture://prior-disposition"] } });
  expect(submission.status, `submission failed: ${JSON.stringify(submission.body)}`).toBe(200);
  const verify = String(submission.body.verify_task);
  expect(verify).toBeTruthy();
  await acceptSpawnedExecutionReview(verify, duty, ["fixture://prior-disposition"]);
  expect((await get(duty)).status).toBe("done");
  return duty;
};

const seedSubject = async (title: string): Promise<string> => {
  const created = await kbJson("/create", { type: "task", title,
    meta: { completion: { kind: "execution", outcome: "A live assigned diagnostic settles the prepared operation receipt." } } });
  expect(created.status, JSON.stringify(created.body)).toBe(200);
  return String(created.body.id);
};

beforeAll(async () => {
  const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
  if (!existsSync(bundle)) throw new Error("bundle missing — run: npx wrangler deploy --dry-run --outdir ../../.kb-bundle (before vitest)");
  const root = bundle.slice(0, bundle.lastIndexOf("/"));
  mf = new Miniflare({
    modulesRoot: root,
    modules: [
      { type: "ESModule", path: root + "/diagnosis-cite-rig.js", contents: rig },
      { type: "ESModule", path: bundle, contents: readFileSync(bundle, "utf8") },
    ],
    compatibilityDate: "2025-09-06",
    durableObjects: { KB: { className: "DiagnosisCiteRig", useSQLite: true } },
  });
  kbNs = await mf.getDurableObjectNamespace("KB");
  await kbJson("/orient", {});
});

afterAll(async () => { await mf?.dispose(); });

describe("BR#26407 — the diagnosis sweep never assigns a closed duty as the live diagnostician", () => {
  it("an unreconciled prepared op on an unparked subject spawns a FRESH duty; the done cite is never stamped", async () => {
    const subject = await seedSubject("BR#26407 specimen: scoped verifier with an unreconciled dispatch");
    const doneDuty = await seedDoneDuty(subject);
    expect((await kbJson("/fixture/stopped-attempt", { id: subject, op_id: "br26407-fixture-redispatch-02",
      attempt_id: "949750-1796671196931", done_duty: doneDuty })).body).toEqual({ ok: true });

    expect((await kbJson("/fixture/attempt-diagnosis", {})).body).toEqual({ ok: true });

    const subjectAfter = await get(subject);
    const stamp = subjectAfter.meta.execution_diagnosis;
    expect(stamp).toMatchObject({ generation: 11, hold: "unknown_operations" });
    // THE defect pin: on the unfixed sweep this was the done duty's id.
    expect(String(stamp.duty)).not.toBe(doneDuty);
    const fresh = await get(String(stamp.duty));
    expect(fresh.status).toBe("todo");
    expect(fresh.owner == null || fresh.owner === "").toBe(true);
    expect(fresh.meta.machine_duty).toMatchObject({ kind: "task-recovery", subject, reason: "execution_environment" });
    // a real spawn: the subject carries the recovery pointer to the fresh duty
    expect(subjectAfter.meta.recovery).toMatchObject({ kind: "duty", task_id: String(stamp.duty) });

    // stability: the open fresh duty owns the stamp — no re-spawn, no churn
    const before = await kbJson("/fixture/duties-of", { subject });
    expect((await kbJson("/fixture/attempt-diagnosis", {})).body).toEqual({ ok: true });
    const after = await kbJson("/fixture/duties-of", { subject });
    expect(after.body.duties.length).toBe(before.body.duties.length);
    expect((await get(subject)).meta.execution_diagnosis.duty).toBe(stamp.duty);
  });

  it("a pre-existing stamp pointing at the done duty heals on the next pass", async () => {
    const subject = await seedSubject("BR#26407 specimen: live stale-stamp shape");
    const doneDuty = await seedDoneDuty(subject);
    expect((await kbJson("/fixture/stopped-attempt", { id: subject, op_id: "br26407-fixture-redispatch-03",
      attempt_id: "949750-1796671196931", done_duty: doneDuty, stale_stamp: true })).body).toEqual({ ok: true });
    // the live starvation shape: the closed cite already owns the stamp
    expect(String((await get(subject)).meta.execution_diagnosis.duty)).toBe(doneDuty);

    expect((await kbJson("/fixture/attempt-diagnosis", {})).body).toEqual({ ok: true });

    const stamp = (await get(subject)).meta.execution_diagnosis;
    expect(stamp).toMatchObject({ generation: 11, hold: "unknown_operations" });
    expect(String(stamp.duty)).not.toBe(doneDuty);
    expect((await get(String(stamp.duty))).status).toBe("todo");
    // the closed duty is untouched
    expect((await get(doneDuty)).status).toBe("done");

    const before = await kbJson("/fixture/duties-of", { subject });
    expect((await kbJson("/fixture/attempt-diagnosis", {})).body).toEqual({ ok: true });
    const after = await kbJson("/fixture/duties-of", { subject });
    expect(after.body.duties.length).toBe(before.body.duties.length);
    expect((await get(subject)).meta.execution_diagnosis.duty).toBe(stamp.duty);
  });
});

describe("decideRecoveryCoalesce requireOpenDuty (BR#26407, pure)", () => {
  const park = { awaitEvent: null, blockedTs: null };
  const closedDuty = { id: "BR#26322", status: "done", created_ts: 1_000, disposition: "environment_restored: earlier generation" };

  it("an assignment consumer never receives a closed cite — spawn", () => {
    expect(decideRecoveryCoalesce({ subjectId: "s", waitEpisode: "", lastDuty: closedDuty, park, requireOpenDuty: true }))
      .toEqual({ kind: "spawn" });
  });

  it("without the flag the closed cite still coalesces — reference-only callers unchanged", () => {
    expect(decideRecoveryCoalesce({ subjectId: "s", waitEpisode: "", lastDuty: closedDuty, park }))
      .toMatchObject({ kind: "coalesce", duty: "BR#26322" });
  });

  it("a live duty still dedupes for assignment consumers", () => {
    expect(decideRecoveryCoalesce({ subjectId: "s", waitEpisode: "", lastDuty: { ...closedDuty, status: "todo" }, park, requireOpenDuty: true }))
      .toEqual({ kind: "dedupe", duty: "BR#26322" });
  });

  it("a stranded closed duty (no disposition) still spawns regardless of the flag", () => {
    expect(decideRecoveryCoalesce({ subjectId: "s", waitEpisode: "", lastDuty: { ...closedDuty, disposition: null }, park, requireOpenDuty: true }))
      .toEqual({ kind: "spawn" });
    expect(decideRecoveryCoalesce({ subjectId: "s", waitEpisode: "", lastDuty: { ...closedDuty, disposition: null }, park }))
      .toEqual({ kind: "spawn" });
  });
});
