import { Miniflare } from "miniflare";
import { readFileSync, realpathSync } from "node:fs";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { ACP_STARTUP_INTERRUPT_STDERR } from "@bridge/contracts";
import { executorRequest } from "./executor-fixture";

/**
 * BR#24969 / BR#24925 — the startup-interrupt escalation hold must have a
 * spawn owner.
 *
 * The live defect (2026-12-03, specimens BR#24935 + BR#24913, hub
 * 00c271ec937fbabf): BR#24916's startup_reconcile escalation (past
 * STARTUP_INTERRUPT_ESCALATION_THRESHOLD same-signature dead-at-launch
 * blips the card stops re-dispatching; the duty's acceptance is the only
 * consumption) routes through scheduleAttemptDiagnosis — but that sweep's
 * candidate SQL admits only positive budgets, retry strategies, unresolved
 * operations or NON-quiesced attempts. A dead-at-launch corpse is
 * budget-exempt (an interrupted outcome never charges), strategy-less,
 * operation-free and already quiesced, so the escalated card never reached
 * its own hold handler: BR#24935 burned its 5-attempt chain in 7 minutes
 * (the exact 30s→60s→120s→240s backoff ladder) and then sat 55+ minutes
 * with execution_resume {kind: terminal_result, generation: 5} and no
 * re-drive; 21 startup_reconcile holds accumulated live.
 *
 * Law pinned here:
 *   1. A quiesced startup-escalated subject (zero budget exhaustions, null
 *      retry strategy, settled operations) IS a diagnosis candidate: the
 *      sweep routes exactly ONE typed recovery duty for the exact stopped
 *      generation and stamps execution_diagnosis {hold: startup_reconcile}.
 *   2. No direct release: the subject stays todo + unowned — the duty's
 *      accepted diagnosis is the only consumption.
 *   3. The already-diagnosed attempt spawns nothing on a second pass.
 *   4. A BELOW-threshold corpse (the backoff cadence's own exit) is not a
 *      candidate — the arm admits only the escalated counter.
 */

let mf: Miniflare;
let stub: { fetch(url: string, init?: RequestInit): Promise<Response> };
let serial = 0;
async function post<T = Record<string, any>>(op: string, body: object): Promise<T> {
  const response = await stub.fetch(`https://kb/${op}`, { method: "POST", headers: { "content-type": "application/json", "x-kb-admin": "1" }, body: JSON.stringify(executorRequest(body)) });
  return await response.json() as T;
}

beforeEach(async () => {
  const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
  const root = bundle.slice(0, bundle.lastIndexOf("/"));
  const rig = `import { KnowledgeHub } from "./index.js";
    export class EscalationRig extends KnowledgeHub {
      async fetch(request) {
        const path = new URL(request.url).pathname;
        // Stamp the exact dead-at-launch corpse shape: quiesced attempt with
        // a matching acp_startup_interrupt terminal, zero budget, null
        // strategy, settled operations, escalated (or not) cadence counter.
        if (path === "/fixture/startup-escalated") {
          const { id, consecutive } = await request.json();
          const now = Date.now();
          const began = now - 60_000;
          const stderr = ${JSON.stringify(ACP_STARTUP_INTERRUPT_STDERR)};
          const state = {
            policy_version: 1, revision: 0, generation: 16,
            attempt: { generation: 16, attempt_id: "gen-16-attempt", phase: "quiesced",
              host: "escalation-host", session: "escalation-session",
              lease_until: began + 60_000, action_deadline: began + 60_000,
              checkpoint: null, restored_tree: null, executor: null, began_at: began },
            requirements: {}, messages: [], operations: [],
            budget_exhaustions: 0, budget_exhausted_at: 0, failure_charged_generation: null,
            retry_strategy: null, attempt_diagnosis: null,
            startup_interrupt: consecutive === null ? null : {
              consecutive, backoff_until: began + 600_000, generation: 16, attempt_id: "gen-16-attempt", at: began },
            recovery_permit: null, delivery: null, handoff: { phase: "none" },
            terminal: { generation: 16, attempt_id: "gen-16-attempt",
              outcome: { kind: "interrupted", exit_code: null, stdout_tail: "", stderr_tail: stderr,
                cause: { class: "diagnostic", backend: "opencode", model: null, code: null,
                  error_name: "acp_startup_interrupt", message: stderr, evidence_line: stderr, at_ms: began } },
              writers: "process_group_empty" },
            external_wait: null, coordination_wait_intent: null,
          };
          this.state.storage.sql.exec(
            "INSERT INTO execution_state (task_id, state, worker_token_id) VALUES (?, ?, '') ON CONFLICT(task_id) DO UPDATE SET state=excluded.state",
            id, JSON.stringify(state));
          return Response.json({ ok: true, consecutive });
        }
        if (path === "/fixture/attempt-diagnosis") {
          await this.scheduleAttemptDiagnosis();
          return Response.json({ ok: true });
        }
        // Every task-recovery duty bound to a subject — the spawn count the
        // law pins (exactly one per stopped generation).
        if (path === "/fixture/recovery-duties") {
          const { id } = await request.json();
          const rows = this.state.storage.sql.exec(
            "SELECT id, status, meta FROM artefacts WHERE type='task' AND json_extract(meta,'$.machine_duty.kind')='task-recovery' AND json_extract(meta,'$.machine_duty.subject')=?", id).toArray();
          return Response.json({ duties: rows.map(r => ({ id: String(r.id), status: String(r.status), reason: JSON.parse(String(r.meta ?? "{}"))?.machine_duty?.reason ?? null })) });
        }
        return super.fetch(request);
      }
    }
    export default {fetch(){return new Response("fixture");}};`;
  mf = new Miniflare({ modulesRoot: root, modules: [
    { type: "ESModule", path: root + "/escalation-rig.js", contents: rig },
    { type: "ESModule", path: bundle, contents: readFileSync(bundle, "utf8") },
  ], compatibilityDate: "2025-09-25", durableObjects: { KB: { className: "EscalationRig", useSQLite: true } } });
  const ns = await mf.getDurableObjectNamespace("KB");
  stub = await ns.get(ns.idFromName(`br24969-${++serial}`)) as unknown as typeof stub;
});
afterEach(async () => { await mf?.dispose(); });

async function subject(title: string) {
  const created = await post<{ id: string }>("create", { type: "task", title, project: "bridge", qualified: true, roles: ["impl"] });
  expect(created.id).toBeTruthy();
  return created.id;
}

describe("BR#24969 — the startup_reconcile escalation routes a reconciliation duty (no orphan hold)", () => {
  it("routes exactly one typed duty for the exact stopped generation, stamps the hold, and never releases the subject directly", async () => {
    const id = await subject("BR#24969 specimen: escalated dead-at-launch corpse");
    expect(await post("fixture/startup-escalated", { id, consecutive: 4 })).toEqual({ ok: true, consecutive: 4 });
    expect(await post("fixture/attempt-diagnosis", {})).toEqual({ ok: true });

    const stamped = await post<{ status: string; owner: string; meta: { execution_diagnosis?: { generation: number; hold: string; duty: string } } }>("get", { id });
    // The sweep ROUTES a duty; it never releases the card itself.
    expect(stamped.status).toBe("todo");
    expect(stamped.owner).toBe("");
    expect(stamped.meta.execution_diagnosis).toMatchObject({ generation: 16, hold: "startup_reconcile" });
    const dutyId = String(stamped.meta.execution_diagnosis?.duty ?? "");
    expect(dutyId).toBeTruthy();

    // Exactly ONE typed duty, for this subject, execution-environment class.
    const duties = (await post<{ duties: { id: string; status: string; reason: string }[] }>("fixture/recovery-duties", { id })).duties;
    expect(duties).toHaveLength(1);
    expect(duties[0].id).toBe(dutyId);
    expect(duties[0].reason).toBe("execution_environment");
    const duty = await post<{ status: string; meta: { machine_duty?: { kind: string; subject: string; reason: string } } }>("get", { id: dutyId });
    expect(duty.status).toBe("todo");
    expect(duty.meta.machine_duty).toMatchObject({ kind: "task-recovery", subject: id, reason: "execution_environment" });

    // The routing is receipted on the subject's history.
    const hist = await stub.fetch(`https://kb/history?id=${encodeURIComponent(id)}`, { headers: { "x-kb-admin": "1" } });
    const history = ((await hist.json()) as { versions?: { action?: string }[] }).versions ?? [];
    expect(history.some(v => v.action === "execution_diagnosis_scheduled")).toBe(true);

    // The already-diagnosed attempt spawns nothing on a second pass (the
    // live duty owns the exit until its accepted verdict stamps).
    expect(await post("fixture/attempt-diagnosis", {})).toEqual({ ok: true });
    const after = (await post<{ duties: unknown[] }>("fixture/recovery-duties", { id })).duties;
    expect(after).toHaveLength(1);
  });

  it("does not candidate a below-threshold corpse — the backoff cadence keeps its own exit", async () => {
    const id = await subject("BR#24969 control: backoff-cadence corpse (consecutive 2)");
    expect(await post("fixture/startup-escalated", { id, consecutive: 2 })).toEqual({ ok: true, consecutive: 2 });
    expect(await post("fixture/attempt-diagnosis", {})).toEqual({ ok: true });

    const clean = await post<{ status: string; owner: string; meta: { execution_diagnosis?: unknown } }>("get", { id });
    expect(clean.status).toBe("todo");
    expect(clean.owner).toBe("");
    expect(clean.meta.execution_diagnosis).toBeUndefined();
    expect((await post<{ duties: unknown[] }>("fixture/recovery-duties", { id })).duties).toHaveLength(0);
  });
});
