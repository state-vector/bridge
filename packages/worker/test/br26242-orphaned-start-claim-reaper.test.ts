import { Miniflare } from "miniflare";
import { readFileSync, realpathSync } from "node:fs";
import { afterEach, beforeEach, expect, it } from "vitest";
import { SchedulingOutcomeSchema } from "@bridge/contracts";
import { executorRequest } from "./executor-fixture";

/**
 * BR#26242 — post-begin orphaned executor_start_claims starve the diagnosis
 * sweep. The claim→gateway binding is inserted on a gateway todo→in_progress
 * claim (the dispatch door) and released by the central write or the runner's
 * own stop paths; a writer that stops through the ENVIRONMENT (terminal
 * writers process_group_empty) without reaching any of those deletes leaves
 * the row behind forever. One orphaned row then fences every board-local exit
 * at once — reconcilableBlockedWait reads it first (do.ts), so
 * receiptSettleableParked refuses and scheduleAttemptDiagnosis silently skips
 * the parked candidate BEFORE any guard stamp: no silence_hold, no ledger
 * signal, no diagnosis duty, forever. BR-24428 held this shape for days past
 * every decay window with a receipt-settleable prepared operation nothing may
 * settle.
 *
 * Pinned here:
 * 1. THE ORPHAN IS THE FENCE — a quiesced process_group_empty writer whose
 *    card parks blocked through a non-central write (the churn guard's direct
 *    UPDATE, as on BR-24428) keeps its claim, and the diagnosis sweep then
 *    skips it silently: no execution_diagnosis stamp, no silence_hold stamp.
 * 2. THE REAPER FREES ONLY THE DEAD BINDING — after
 *    reconcileOrphanedStartClaims, the same sweep assigns the diagnosis duty
 *    (execution_environment, matching generation + hold), the park stays
 *    parked and unowned, and a second pass dedupes onto the live duty.
 * 3. NO LIVE DISPATCH IS TOUCHED — an in_progress card whose fresh claim
 *    predates its begin (attempt still shows the prior quiesced terminal) and
 *    a card whose attempt is still running both keep their claims: a fresh
 *    todo→in_progress claim writes its row before begin flips the attempt.
 */
let mf: Miniflare;
let stub: { fetch(url: string, init: RequestInit): Promise<Response> };
let serial = 0;
async function post(op: string, body: object) {
  const response = await stub.fetch(`https://kb/${op}`, { method: "POST", headers: { "content-type": "application/json", "x-kb-admin": "1" }, body: JSON.stringify(executorRequest(body)) });
  return await response.json() as Record<string, any>; // JSON transport boundary, schemas validate outcomes
}

beforeEach(async () => {
  const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
  const root = bundle.slice(0, bundle.lastIndexOf("/"));
  const rig = `import { KnowledgeHub } from "./index.js";
    export class ReaperRig extends KnowledgeHub {
      async fetch(request) {
        const path = new URL(request.url).pathname;
        if (path === "/fixture/attempt-diagnosis") {
          await this.scheduleAttemptDiagnosis();
          return Response.json({ ok: true });
        }
        if (path === "/fixture/reap-start-claims") {
          this.reconcileOrphanedStartClaims(Date.now());
          return Response.json({ ok: true });
        }
        if (path === "/fixture/start-claims") {
          const { id } = await request.json();
          const rows = this.state.storage.sql.exec("SELECT task_id, token_id, session FROM executor_start_claims WHERE task_id=?", id).toArray();
          return Response.json({ claims: rows });
        }
        // The watchdog's todo release: a direct write that deletes no claim —
        // exactly the stale shape a re-dispatch of an orphan-bearing card
        // starts from.
        if (path === "/fixture/watchdog-release") {
          const { id } = await request.json();
          const row = this.state.storage.sql.exec("SELECT meta FROM artefacts WHERE id=?", id).toArray()[0];
          const meta = JSON.parse(String(row.meta ?? "{}"));
          delete meta.session;
          this.state.storage.sql.exec("UPDATE artefacts SET status='todo',owner='',meta=? WHERE id=?", JSON.stringify(meta), id);
          return Response.json({ ok: true });
        }
        // BR#26242 — the churn guard's park write is a DIRECT UPDATE (no
        // central write), so unlike fixture/park-blocked it must NOT release
        // the writer's durable claim: this models BR-24428's live shape.
        if (path === "/fixture/park-blocked-orphaned") {
          const { id, await_event } = await request.json();
          const row = this.state.storage.sql.exec("SELECT meta FROM artefacts WHERE id=?", id).toArray()[0];
          const meta = JSON.parse(String(row.meta ?? "{}"));
          delete meta.session;
          meta.blocked = { reason: "fixture churn park", unblock_condition: "fixture churn park", await_event, ts: Date.now() };
          this.state.storage.sql.exec("UPDATE artefacts SET status='blocked',owner='',meta=? WHERE id=?", JSON.stringify(meta), id);
          return Response.json({ ok: true });
        }
        // The scheduling-hub budget fixture, plus aging the attempt's lease
        // clocks: the orphan's lease must be lapsed past the reap grace for
        // the sweep to touch it, and the same aging moves the hold past the
        // operations/budget decay windows into unreconciled_terminal.
        if (path === "/fixture/budget-pile") {
          const { ids, age_ms = 60_000 } = await request.json();
          const now = Date.now();
          let stamped = 0;
          for (const id of ids) {
            const row = this.state.storage.sql.exec("SELECT state FROM execution_state WHERE task_id=?", id).toArray()[0];
            const state = row ? JSON.parse(row.state) : { policy_version: 1, revision: 0, generation: 0, attempt: null, requirements: {}, messages: [], operations: [] };
            state.budget_exhaustions = 3;
            state.budget_exhausted_at = now - age_ms;
            if (state.attempt) {
              state.attempt.began_at = now - age_ms;
              state.attempt.lease_until = now - age_ms;
              state.attempt.action_deadline = now - age_ms;
            }
            this.state.storage.sql.exec("INSERT INTO execution_state (task_id, state, worker_token_id) VALUES (?, ?, '') ON CONFLICT(task_id) DO UPDATE SET state=excluded.state", id, JSON.stringify(state));
            stamped++;
          }
          return Response.json({ ok: true, stamped });
        }
        return super.fetch(request);
      }
    }
    export default { fetch() { return new Response("fixture"); } };`;
  mf = new Miniflare({ modulesRoot: root, modules: [
    { type: "ESModule", path: root + "/reaper-rig.js", contents: rig },
    { type: "ESModule", path: bundle, contents: readFileSync(bundle, "utf8") },
  ], compatibilityDate: "2025-09-06", durableObjects: { KB: { className: "ReaperRig", useSQLite: true } } });
  const ns = await mf.getDurableObjectNamespace("KB");
  stub = await ns.get(ns.idFromName("scheduler")) as unknown as typeof stub;
});
afterEach(async () => { await mf?.dispose(); });

async function gateway(project: string, capacity = 1) {
  const host = `reaper-${++serial}`;
  const token = await post("admin.mint", { label: host, tags: ["gateway"] });
  const identity = await post("auth.identify", { bearer: token.secret });
  const provisioned = await post("agent.provision", { label: `${host}/worker`, actor: host });
  const auth = { actor: host, token_id: identity.token_id, gateway: true, agent: `${host}/worker`, session: `gateway-${serial}` };
  const capabilities = { tier: "small", tools: ["git"], environment: ["linux"], backend: "opencode", model: "test/small", config_revision: "one", capacity, projects: [project], worker: { kind: "provisioned", label: `${host}/worker` } };
  const cmd = (command: object, command_id = `command-${++serial}`, id = "gateway", session = auth.session) => post("execution", { ...auth, id, session, command_id, command });
  expect((await cmd({ kind: "advertise", capabilities })).ok).toBe(true);
  return { auth, cmd, host };
}
async function task(project: string) {
  const result = await post("create", { actor: "author", type: "task", title: `Orphan claim specimen ${++serial}`, body_md: "Repair repository input", project, qualified: true, roles: ["impl"] });
  expect(result.error).toBeUndefined();
  return result.id as string;
}
async function reserve(g: Awaited<ReturnType<typeof gateway>>, key?: string) {
  return SchedulingOutcomeSchema.parse(await g.cmd({ kind: "schedule", mode: "reserve" }, key));
}
/** The BR#24428 writer cycle, minus the runner's own exit: begin, prepare a
 *  gated dry-run dispatch, quiesce the writers, capture the terminal — then
 *  vanish. No finalize, no coordination park: the claim binding is never
 *  released by any delete path, and the attempt rests quiesced. */
async function orphanedWriterCycle(g: Awaited<ReturnType<typeof gateway>>, subject: string, operation_id: string, withOp = true) {
  const claim = await reserve(g);
  if (claim.kind !== "reserved" || claim.task_id !== subject) throw new Error("expected reservation: " + JSON.stringify(claim));
  const fence = { generation: 1, attempt_id: `parked-writer-${subject}` };
  await g.cmd({ kind: "begin", attempt_id: fence.attempt_id, worker: g.auth.agent, action_budget_ms: 60_000 }, `begin-${subject}`, subject, claim.session);
  if (withOp) await g.cmd({ kind: "prepare", ...fence, operation_id, input_revision: "old-head", action: "Dispatch the gated dry-run", budget_ms: 60_000 }, `prepare-${subject}`, subject, claim.session);
  await g.cmd({ kind: "quiesce", ...fence, writers: "process_group_empty" }, `quiesce-${subject}`, subject, claim.session);
  const terminal = { ...fence, writers: "process_group_empty", outcome: { kind: "completed", exit_code: 0, stdout_tail: "parked on the deploy atom", stderr_tail: "" } };
  await g.cmd({ kind: "stopped", ...terminal }, `stopped-${subject}`, subject, claim.session);
  return fence;
}

it("reaps an orphaned start claim so the parked diagnosis arm assigns the duty the fence starved (BR#26242)", async () => {
  const project = "orphan-claim-reap", g = await gateway(project, 5);
  const id = await task(project);
  await orphanedWriterCycle(g, id, "publish");
  // The dispatch door wrote the durable claim; the environment stop released
  // nothing (no finalize, no coordination park).
  expect(await post("fixture/start-claims", { id })).toMatchObject({ claims: [{ task_id: id }] });
  // Park through the churn guard's shape: a direct write, claim untouched.
  expect(await post("fixture/park-blocked-orphaned", { id, await_event: { event: "recovery_required", cause: "repeated_failure" } })).toEqual({ ok: true });
  expect(await post("fixture/budget-pile", { ids: [id], age_ms: 49 * 3600_000 })).toEqual({ ok: true, stamped: 1 });

  // (1) the orphan silently starves the parked diagnosis arm — no duty stamp,
  // and not even a silence_hold names the fence (the skip precedes guarding).
  expect(await post("fixture/attempt-diagnosis", {})).toEqual({ ok: true });
  const starved = await post("get", { id });
  expect(starved.status).toBe("blocked");
  expect(starved.meta.execution_diagnosis).toBeUndefined();
  expect(starved.meta.silence_hold).toBeUndefined();

  // (2) the reaper frees the dead binding; the same sweep now assigns.
  expect(await post("fixture/reap-start-claims", {})).toEqual({ ok: true });
  expect(await post("fixture/start-claims", { id })).toEqual({ claims: [] });
  expect(await post("fixture/attempt-diagnosis", {})).toEqual({ ok: true });
  const scheduled = (await post("get", { id })).meta.execution_diagnosis;
  expect(scheduled).toMatchObject({ generation: 1, hold: "unreconciled_terminal" });
  expect((await post("get", { id: scheduled.duty })).meta.machine_duty).toMatchObject({ subject: id, reason: "execution_environment" });
  // the park stays parked and unowned — the reaper moves no card
  const parked = await post("get", { id });
  expect(parked.status).toBe("blocked");
  expect(parked.owner).toBe("");
  expect(parked.meta.blocked.await_event).toMatchObject({ event: "recovery_required", cause: "repeated_failure" });
  // a second pass dedupes onto the live duty
  await post("fixture/attempt-diagnosis", {});
  expect((await post("get", { id })).meta.execution_diagnosis).toEqual(scheduled);
});

it("never touches a live dispatch: an in_progress card keeps its claim across a prior quiesced terminal (BR#26242)", async () => {
  const project = "orphan-claim-live", g = await gateway(project, 5);
  const redo = await task(project);
  // A completed prior attempt is on record and the card is back in dispatch:
  // release it to todo (claim intact), then re-reserve — the fresh claim was
  // written by the central write before any begin, so the attempt still shows
  // the quiesced terminal — exactly the race window. No prepared operation and
  // no aging: the card must stay dispatchable for the re-reserve.
  await orphanedWriterCycle(g, redo, "publish-again", false);
  expect(await post("fixture/watchdog-release", { id: redo })).toEqual({ ok: true });
  const fresh = await reserve(g);
  if (fresh.kind !== "reserved" || fresh.task_id !== redo) throw new Error("expected re-reservation: " + JSON.stringify(fresh));
  expect(await post("fixture/reap-start-claims", {})).toEqual({ ok: true });
  expect(await post("fixture/start-claims", { id: redo })).toMatchObject({ claims: [{ task_id: redo }] });
  // and a still-running attempt is equally untouched
  const live = await task(project);
  const claim = await reserve(g);
  if (claim.kind !== "reserved" || claim.task_id !== live) throw new Error("expected reservation: " + JSON.stringify(claim));
  await g.cmd({ kind: "begin", attempt_id: "running-writer", worker: g.auth.agent, action_budget_ms: 600_000 }, `begin-${live}`, live, claim.session);
  expect(await post("fixture/reap-start-claims", {})).toEqual({ ok: true });
  expect(await post("fixture/start-claims", { id: live })).toMatchObject({ claims: [{ task_id: live }] });
});
