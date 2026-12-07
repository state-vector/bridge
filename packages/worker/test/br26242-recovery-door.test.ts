import { Miniflare } from "miniflare";
import { readFileSync, realpathSync } from "node:fs";
import { afterEach, beforeEach, expect, it } from "vitest";
import { SchedulingOutcomeSchema } from "@bridge/contracts";
import { executorRequest } from "./executor-fixture";

/**
 * BR#26242 — the alarm tick serves a PRE-deploy bundle for hours (Cloudflare
 * pins a Durable Object's alarm handler to the version that scheduled it;
 * the 60s re-arm plus the BR#4806 SSE keepalive never let this hub go idle),
 * so a recovery fix that only the tick knows sits invisible past a green
 * drift alarm — the live BR-24428 incident: the orphaned executor_start_claims
 * fence starved scheduleAttemptDiagnosis for 7.5h past two green deploys
 * (bf7d4a9b 10:48:50Z, 16a58b36 14:49:52Z). The fetch path is the opposite:
 * every request is answered by a FRESH isolate.
 *
 * Pinned here (the fetch-path recovery door, do.ts maybeRunRecoveryDoor):
 * 1. THE DOOR PERFORMS THE FULL RECOVERY WITH NO ALARM TICK — one fetch-path
 *    entry reaps the orphan claim AND the same pass assigns the diagnosis
 *    duty (the exact alarmSweep order), leaving the park parked and unowned.
 *    The rig never invokes alarms: every effect below arrives through fetch.
 * 2. THE DOOR COALESCES TO THE ALARM CADENCE — a second entry inside 60s
 *    runs nothing (an orphan created in between is not reaped, not assigned);
 *    the next entry past the window picks it up. No double duty for the
 *    first specimen (the diagnosis sweep's own dedup holds).
 * 3. THE DOOR DEGRADES, NEVER FAILS THE REQUEST — a faulted recovery phase
 *    is counted in storageFaults["recovery_door"] while the fetch itself
 *    answers ok, so a broken door cannot brown out the hub (the alarm tick
 *    still runs both phases on its own cadence).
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
    export class DoorRig extends KnowledgeHub {
      async fetch(request) {
        const path = new URL(request.url).pathname;
        // The door under test, driven with an injected clock so the 60s
        // coalescing window is deterministic (real wall time never advances
        // 60s inside a test).
        if (path === "/fixture/recovery-door") {
          const { now } = await request.json();
          await this.maybeRunRecoveryDoor(now);
          return Response.json({ ok: true });
        }
        if (path === "/fixture/storage-faults") {
          return Response.json({ faults: this.storageFaults ?? {} });
        }
        if (path === "/fixture/drop-execution-state-table") {
          this.state.storage.sql.exec("DROP TABLE execution_state");
          return Response.json({ ok: true });
        }
        if (path === "/fixture/start-claims") {
          const { id } = await request.json();
          const rows = this.state.storage.sql.exec("SELECT task_id, token_id, session FROM executor_start_claims WHERE task_id=?", id).toArray();
          return Response.json({ claims: rows });
        }
        // The churn guard's park write is a DIRECT UPDATE (no central write),
        // so it must NOT release the writer's durable claim — the exact
        // BR-24428 orphan shape the door has to clear.
        if (path === "/fixture/park-blocked-orphaned") {
          const { id, await_event } = await request.json();
          const row = this.state.storage.sql.exec("SELECT meta FROM artefacts WHERE id=?", id).toArray()[0];
          const meta = JSON.parse(String(row.meta ?? "{}"));
          delete meta.session;
          meta.blocked = { reason: "fixture churn park", unblock_condition: "fixture churn park", await_event, ts: Date.now() };
          this.state.storage.sql.exec("UPDATE artefacts SET status='blocked',owner='',meta=? WHERE id=?", JSON.stringify(meta), id);
          return Response.json({ ok: true });
        }
        // Aging the attempt's lease clocks: past the reap grace AND past the
        // operations/budget decay windows so the hold classifies as
        // unreconciled_terminal (the live BR-24428 shape).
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
    { type: "ESModule", path: root + "/door-rig.js", contents: rig },
    { type: "ESModule", path: bundle, contents: readFileSync(bundle, "utf8") },
  ], compatibilityDate: "2025-09-06", durableObjects: { KB: { className: "DoorRig", useSQLite: true } } });
  const ns = await mf.getDurableObjectNamespace("KB");
  stub = await ns.get(ns.idFromName("scheduler")) as unknown as typeof stub;
});
afterEach(async () => { await mf?.dispose(); });

async function gateway(project: string, capacity = 1) {
  const host = `door-${++serial}`;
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
  const result = await post("create", { actor: "author", type: "task", title: `Recovery door specimen ${++serial}`, body_md: "Repair repository input", project, qualified: true, roles: ["impl"] });
  expect(result.error).toBeUndefined();
  return result.id as string;
}
async function reserve(g: Awaited<ReturnType<typeof gateway>>, key?: string) {
  return SchedulingOutcomeSchema.parse(await g.cmd({ kind: "schedule", mode: "reserve" }, key));
}
/** The BR-24428 writer cycle, minus the runner's own exit: begin, prepare
 *  the gated dry-run dispatch, quiesce, capture the terminal, vanish — the
 *  claim binding is never released and the prepared operation is the live
 *  unreconciled_terminal shape the door's diagnosis pass must admit. */
async function orphanedWriterCycle(g: Awaited<ReturnType<typeof gateway>>, subject: string) {
  const claim = await reserve(g);
  if (claim.kind !== "reserved" || claim.task_id !== subject) throw new Error("expected reservation: " + JSON.stringify(claim));
  const fence = { generation: 1, attempt_id: `door-writer-${subject}` };
  await g.cmd({ kind: "begin", attempt_id: fence.attempt_id, worker: g.auth.agent, action_budget_ms: 60_000 }, `begin-${subject}`, subject, claim.session);
  await g.cmd({ kind: "prepare", ...fence, operation_id: "publish", input_revision: "old-head", action: "Dispatch the gated dry-run", budget_ms: 60_000 }, `prepare-${subject}`, subject, claim.session);
  await g.cmd({ kind: "quiesce", ...fence, writers: "process_group_empty" }, `quiesce-${subject}`, subject, claim.session);
  const terminal = { ...fence, writers: "process_group_empty", outcome: { kind: "completed", exit_code: 0, stdout_tail: "parked on the deploy atom", stderr_tail: "" } };
  await g.cmd({ kind: "stopped", ...terminal }, `stopped-${subject}`, subject, claim.session);
  return fence;
}
async function orphan(project: string, g: Awaited<ReturnType<typeof gateway>>) {
  const id = await task(project);
  await orphanedWriterCycle(g, id);
  expect(await post("fixture/park-blocked-orphaned", { id, await_event: { event: "recovery_required", cause: "repeated_failure" } })).toEqual({ ok: true });
  expect(await post("fixture/budget-pile", { ids: [id], age_ms: 49 * 3600_000 })).toEqual({ ok: true, stamped: 1 });
  return id;
}

it("one fetch-path door entry reaps the orphan and assigns the duty with no alarm tick (BR#26242)", async () => {
  const project = "recovery-door-reap", g = await gateway(project, 5);
  const id = await orphan(project, g);
  expect(await post("fixture/start-claims", { id })).toMatchObject({ claims: [{ task_id: id }] });

  // The FIRST door entry past the boot memo runs the full alarmSweep order.
  // No runAlarm is ever invoked in this rig — the reaped claim, the assigned
  // duty and the untouched park all arrive through fetch alone.
  const t0 = Date.now() + 61_000;
  expect(await post("fixture/recovery-door", { now: t0 })).toEqual({ ok: true });

  // the dead binding is freed and the same pass assigns the diagnosis duty
  expect(await post("fixture/start-claims", { id })).toEqual({ claims: [] });
  const scheduled = (await post("get", { id })).meta.execution_diagnosis;
  expect(scheduled).toMatchObject({ generation: 1, hold: "unreconciled_terminal" });
  expect((await post("get", { id: scheduled.duty })).meta.machine_duty).toMatchObject({ subject: id, reason: "execution_environment" });

  // the park stays parked and unowned — the door moves no card
  const parked = await post("get", { id });
  expect(parked.status).toBe("blocked");
  expect(parked.owner).toBe("");
  expect(parked.meta.blocked.await_event).toMatchObject({ event: "recovery_required", cause: "repeated_failure" });
});

it("coalesces to the 60s cadence: a second entry inside the window runs nothing (BR#26242)", async () => {
  const project = "recovery-door-coalesce", g = await gateway(project, 5);
  const a = await orphan(project, g);
  const t0 = Date.now() + 61_000;
  expect(await post("fixture/recovery-door", { now: t0 })).toEqual({ ok: true });
  const aScheduled = (await post("get", { id: a })).meta.execution_diagnosis;
  expect(await post("fixture/start-claims", { id: a })).toEqual({ claims: [] });

  // an orphan created AFTER the first entry must wait for the next window.
  // Fresh project + gateway: the phase-1 diagnosis duty must not win the
  // reserve that builds this specimen.
  const g2 = await gateway("recovery-door-coalesce-2", 5);
  const b = await orphan("recovery-door-coalesce-2", g2);
  expect(await post("fixture/recovery-door", { now: t0 + 30_000 })).toEqual({ ok: true });
  expect(await post("fixture/start-claims", { id: b })).toMatchObject({ claims: [{ task_id: b }] });
  expect((await post("get", { id: b })).meta.execution_diagnosis).toBeUndefined();

  // past the window the door picks it up; specimen A's duty is unchanged
  // (no double assignment — the sweep's dedup holds across door entries)
  expect(await post("fixture/recovery-door", { now: t0 + 61_000 })).toEqual({ ok: true });
  expect(await post("fixture/start-claims", { id: b })).toEqual({ claims: [] });
  const bScheduled = (await post("get", { id: b })).meta.execution_diagnosis;
  expect(bScheduled).toMatchObject({ generation: 1, hold: "unreconciled_terminal" });
  expect(bScheduled.duty).not.toBe(aScheduled.duty);
  expect((await post("get", { id: a })).meta.execution_diagnosis).toEqual(aScheduled);
});

it("a faulted door degrades the request, never fails it (BR#26242)", async () => {
  const project = "recovery-door-degrade", g = await gateway(project, 5);
  const id = await task(project);
  await orphanedWriterCycle(g, id);
  // Break the recovery phase's own table: the door must count the fault and
  // still answer every request — no 500, no brownout, no unhandled rejection.
  expect(await post("fixture/drop-execution-state-table", {})).toEqual({ ok: true });
  const t0 = Date.now() + 61_000;
  expect(await post("fixture/recovery-door", { now: t0 })).toEqual({ ok: true });
  const faults = await post("fixture/storage-faults", {});
  expect(faults.faults.recovery_door.n).toBeGreaterThanOrEqual(1);
  // the DO is healthy: ordinary requests keep flowing
  expect(await post("fixture/start-claims", { id })).toMatchObject({ claims: [{ task_id: id }] });
});
