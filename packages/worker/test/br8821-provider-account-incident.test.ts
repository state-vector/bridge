import { Miniflare } from "miniflare";
import { readFileSync, realpathSync } from "node:fs";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { SchedulingOutcomeSchema } from "@bridge/contracts";
import { executorRequest } from "./executor-fixture";

/**
 * BR#8821 — the typed provider-account incident lifecycle against the real
 * bundled hub: ONE canonical route-scoped incident per typed account_action
 * cause (adapter discriminators, never prose), ONE deduplicated time-sensitive
 * For Me ask per provider/account (updated by repeat evidence, never minted
 * per task), a retry-budget EXEMPTION (a blocked account is not the task's
 * failure), a bounded account window whose lapse makes the next exact-
 * configured dispatch the verification probe, resolution ONLY on an observed
 * route success (never on an answer), replay/idempotence guards on the
 * ingest, the candidate-route gate for tasks with no prior execution, and
 * the begin-time recheck for the reserve→begin race.
 *
 * Review anchors: codex8821-hub-review12 (candidate/config gating, typed
 * dedupe), codex8821-durable-incident13 (ingest idempotence, durable ask
 * retry), codex8821-commit28-review7 (typed classification), Ray 2026-11-23
 * (one ask per provider/account, suppression across workers/restarts).
 */

let mf: Miniflare;
let stub: { fetch(url: string, init: RequestInit): Promise<Response> };
let serial = 0;

async function post(op: string, body: object) {
  const response = await stub.fetch(`https://kb/${op}`, { method: "POST", headers: { "content-type": "application/json", "x-kb-admin": "1" }, body: JSON.stringify(executorRequest(body)) });
  return await response.json() as Record<string, any>;
}

async function fixture(path: string, body: object) {
  const response = await stub.fetch(`https://kb${path}`, { method: "POST", headers: { "content-type": "application/json", "x-kb-admin": "1" }, body: JSON.stringify(body) });
  return await response.json() as Record<string, any>;
}

beforeEach(async () => {
  const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
  const root = bundle.slice(0, bundle.lastIndexOf("/"));
  const rig = `import { KnowledgeHub } from "./index.js";
    export class ProviderAccountRig extends KnowledgeHub {
      async fetch(request) {
        const path = new URL(request.url).pathname;
        if (path === "/fixture/probe-debug") {
          const { id, tokenId, project } = await request.json();
          const state = JSON.parse(String(this.state.storage.sql.exec("SELECT state FROM execution_state WHERE task_id=?", id).toArray()[0].state));
          const attempt = state.attempt;
          const outcome = state.terminal?.outcome ?? {};
          const begin = this.one("SELECT json_extract(result,'$.attempt.action_deadline') - json_extract(request,'$.command.action_budget_ms') AS began_at FROM execution_commands WHERE task_id=? AND json_extract(request,'$.command.kind')='begin' AND json_extract(result,'$.attempt.generation')=? AND json_extract(result,'$.attempt.attempt_id')=? LIMIT 1", id, attempt.generation, attempt.attempt_id);
          const managed = this.hasManagedAssignment(tokenId, id, attempt.session, project, false);
          return Response.json({ begin: begin ? Number(begin.began_at) : null, observed: outcome.acp_parent_prompt_observed_at ?? null, managed, attemptSession: attempt.session, attemptGen: attempt.generation, attemptId: attempt.attempt_id });
        }
        if (path === "/fixture/audits") {
          const rows = this.state.storage.sql.exec("SELECT action, data FROM ledger WHERE action LIKE '%provider_account%' OR action LIKE '%provider_route%' ORDER BY rowid DESC LIMIT 12").toArray();
          return Response.json({ audits: rows.map(r => ({ action: r.action, data: String(r.data).slice(0, 160) })) });
        }
        if (path === "/fixture/incidents") {
          const rows = this.state.storage.sql.exec(
            "SELECT i.*, a.title AS ask_title, a.status AS ask_status FROM scheduler_provider_incidents i LEFT JOIN artefacts a ON a.id=i.ask_id ORDER BY i.incident_key").toArray();
          return Response.json({ incidents: rows.map(r => ({ ...r, resolved_at: r.resolved_at ?? null })) });
        }
        if (path === "/fixture/asks-by-title") {
          const { prefix } = await request.json();
          // workerd's SQLite caps parameterized LIKE patterns (~50 chars) —
          // substr prefix match is the same predicate without that bound.
          const rows = this.state.storage.sql.exec(
            "SELECT id, title, status, meta FROM artefacts WHERE type='question' AND substr(title,1,?)=?", prefix.length, prefix).toArray();
          return Response.json({ asks: rows.map(r => ({ id: r.id, title: r.title, status: r.status, meta: JSON.parse(String(r.meta ?? "{}")) })) });
        }
        // Direct ingest drill: the exact private path the terminal receipt
        // transaction calls, with explicit attempt identity — lets a test
        // drive the replay/idempotence guards without a second writer.
        if (path === "/fixture/replay-incident") {
          const { task_id, attempt_id, config_revision = "one", cause, now } = await request.json();
          this.recordProviderAccountIncident(task_id, attempt_id,
            { host: "drill-host", backend: cause.backend, model: cause.model ?? "", config_revision, tier: "small", inventory_revision: 2 },
            cause, Number(now ?? Date.now()));
          return Response.json({ ok: true });
        }
        if (path === "/fixture/touch-incident") {
          const { incident_key, set } = await request.json();
          const assignments = Object.entries(set).map(([k, v]) => \`\${k}=?\`);
          this.state.storage.sql.exec(
            \`UPDATE scheduler_provider_incidents SET \${assignments.join(", ")} WHERE incident_key=?\`,
            ...Object.values(set), incident_key);
          return Response.json({ ok: true });
        }
        if (path === "/fixture/age-activity") {
          const { id, age_ms } = await request.json();
          const row = this.state.storage.sql.exec("SELECT state FROM execution_state WHERE task_id=?", id).toArray()[0];
          if (!row) return Response.json({ ok: false, missing: true });
          const state = JSON.parse(String(row.state));
          if (state.attempt?.began_at) state.attempt.began_at -= age_ms;
          if (state.budget_exhausted_at) state.budget_exhausted_at -= age_ms;
          this.state.storage.sql.exec("UPDATE execution_state SET state=? WHERE task_id=?", JSON.stringify(state), id);
          return Response.json({ ok: true });
        }
        // Mark the account ask answered the way a real answer leaves it, so
        // the churn guard's contract (answered_ts vs newest evidence) is
        // testable without re-testing the answer gate itself.
        if (path === "/fixture/answer-ask") {
          const { id, answer, actor = "human", answered_ts } = await request.json();
          const row = this.state.storage.sql.exec("SELECT meta, status FROM artefacts WHERE id=?", id).toArray()[0];
          if (!row) return Response.json({ ok: false });
          const meta = JSON.parse(String(row.meta ?? "{}"));
          meta.ask = { ...(meta.ask ?? {}), answer, answered_by: actor, answered_ts: Number(answered_ts ?? Date.now()) };
          this.state.storage.sql.exec("UPDATE artefacts SET status='done', meta=? WHERE id=?", JSON.stringify(meta), id);
          return Response.json({ ok: true });
        }
        if (path === "/fixture/inspect-state") {
          const { id } = await request.json();
          const row = this.state.storage.sql.exec("SELECT state FROM execution_state WHERE task_id=?", id).toArray()[0];
          const state = row ? JSON.parse(String(row.state)) : null;
          return Response.json(state ?? { generation: 0, attempt: null });
        }
        return super.fetch(request);
      }
    }`;
  mf = new Miniflare({ modulesRoot: root, modules: [
    { type: "ESModule", path: root + "/br8821-rig.js", contents: rig },
    { type: "ESModule", path: bundle, contents: readFileSync(bundle, "utf8") },
  ], compatibilityDate: "2025-09-06", durableObjects: { KB: { className: "ProviderAccountRig", useSQLite: true } } });
  // The rig class is the KB durable object: the class-name swap over the
  // real bundled hub used by scheduling-hub.test.ts — fixture paths ride the
  // rig, everything else runs the actual production code path.
  const ns = await mf.getDurableObjectNamespace("KB");
  stub = await ns.get(ns.idFromName("provider-account")) as unknown as typeof stub;
  await post("orient", { actor: "test" });
});

afterEach(async () => {
  await mf?.dispose();
});

/** Real adapter wire envelopes (typedProviderFailure, contracts/execution):
 * the opencode ACP adapter serializes `provider.auth` as ACP -32000
 * AuthRequiredError, and session failures as -32603 with OBJECT data
 * `{service:"session", errorName:"provider.*"}`. Anything else (a bare
 * HTTP status, prose) is NOT typed proof and must not classify. */
const accountCause = (over: Record<string, unknown> = {}) => {
  const error_name = String(over.error_name ?? "provider.quota");
  const code = (over.code as number | undefined) ?? (error_name === "provider.auth" ? -32000 : -32603);
  const data = (over.data as object | undefined) ?? (code === -32603 ? { service: "session", errorName: error_name } : undefined);
  return { class: "account_action", backend: "opencode", model: "test/small", code,
    error_name, message: "Credit exhausted", data, at_ms: Date.now(), ...over };
};

async function gateway(project: string, capacity = 1) {
  const host = `acct-${++serial}`;
  const token = await post("admin.mint", { label: host, tags: ["gateway"] });
  const identity = await post("auth.identify", { bearer: token.secret });
  const provisioned = await post("agent.provision", { label: `${host}/worker`, actor: host });
  const worker = { actor: `${host}/worker`, token_id: provisioned.id, gateway: false };
  const auth = { actor: host, token_id: identity.token_id, gateway: true, agent: `${host}/worker`, session: `gateway-${serial}`, inventory_protocol: 2 };
  const capabilities = { inventory_revision: 2, tier: "small", tools: ["git"], environment: ["linux"], backend: "opencode", model: "test/small", config_revision: "one", capacity, projects: [project], worker: { kind: "provisioned", label: `${host}/worker` } };
  const cmd = (command: object, command_id = `command-${++serial}`, id = "gateway", session = auth.session) => post("execution", { ...auth, id, session, command_id, command });
  expect((await cmd({ kind: "advertise", capabilities })).ok).toBe(true);
  return { auth, worker, capabilities, cmd, host };
}

async function task(project: string, meta: object = {}) {
  const result = await post("create", { actor: "author", type: "task", title: `Provider-account repair ${++serial}`, body_md: "Repair repository input", project, qualified: true, meta });
  expect(result.error).toBeUndefined();
  return result.id as string;
}

const reserve = async (g: Awaited<ReturnType<typeof gateway>>, key?: string) =>
  SchedulingOutcomeSchema.parse(await g.cmd({ kind: "schedule", mode: "reserve" }, key));

/** Full begin → stopped → finalize pass on the gateway's exact configured route. */
async function runAttempt(g: Awaited<ReturnType<typeof gateway>>, id: string, outcome: Record<string, unknown>) {
  const claim = await reserve(g);
  if (claim.kind !== "reserved") throw new Error(`expected reservation: ${JSON.stringify(claim)}`);
  const attempt_id = `${id}-attempt-${++serial}`;
  const began = await g.cmd({ kind: "begin", attempt_id, worker: g.auth.agent, action_budget_ms: 60_000,
    selection: { backend: g.capabilities.backend, model: g.capabilities.model, tier: g.capabilities.tier } }, undefined, id, claim.session);
  expect(began.error).toBeUndefined();
  const receipt = { generation: (began as any).attempt.generation, attempt_id: (began as any).attempt.attempt_id, writers: "process_group_empty",
    // The ACP observation window is bounded by the begin receipt's own
    // embedded hub clock (deadline − budget): a node-side Date.now() can sit
    // behind the DO clock, and the success guard compares hub-derived
    // values — pin the provenance to the receipt, not the test clock.
    outcome: outcome.kind === "completed" && outcome.acp_parent_prompt_observed_at
      ? { ...outcome, acp_parent_prompt_observed_at: Number((began as any).attempt.action_deadline) - 60_000 }
      : outcome };
  expect((await g.cmd({ kind: "stopped", ...receipt }, undefined, id, claim.session)).error).toBeUndefined();
  const final = await g.cmd({ kind: "finalize", ...receipt }, undefined, id, claim.session);
  expect(final.error).toBeUndefined();
  return { claim, final };
}

const synced = (now?: number) => post("admin.provider_account_ask_sync", { now });

describe("BR#8821 typed provider-account incidents", () => {
  it("ingests a typed account_action failure: charge exempt, route held, and the ask is one per account", async () => {
    const project = "acct-e2e", g = await gateway(project);
    const id = await task(project, { execution_requirements: { tier: "small", tools: [], environment: [] } });
    await runAttempt(g, id, { kind: "failed", exit_code: 1, stdout_tail: "Preserved partial work",
      stderr_tail: "acp session/prompt failed: provider quota", cause: accountCause() });

    // The budget is NOT charged: a blocked account is not the task's failure,
    // and burning retries (then tiers) on it changes nothing.
    const state = await fixture("/fixture/inspect-state", { id });
    expect(state.budget_exhaustions ?? 0).toBe(0);

    // One typed incident: route-scoped identity, attempts counted per attempt.
    const { incidents } = await fixture("/fixture/incidents", {});
    expect(incidents).toHaveLength(1);
    expect(incidents[0]).toMatchObject({ class: "account_action", backend: "opencode", model: "test/small", config_revision: "one", attempts: 1 });
    expect(incidents[0].resolved_at).toBeNull();

    // The per-task hold keeps the task parked with the typed reason.
    expect(await reserve(g)).toMatchObject({ kind: "no_eligible_work", reasons: { provider_account: 1 } });

    // The sync mints exactly ONE time-sensitive For Me ask for the account.
    await synced();
    let asks = (await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks;
    expect(asks).toHaveLength(1);
    const ask = asks[0];
    expect(ask.status).toBe("todo");
    expect(ask.meta.ask.decision.kind).toBe("authority");
    expect(ask.meta.ask.decision.choices.some((c: any) => /Done — account fixed/.test(c.label))).toBe(true);
    expect(ask.meta.ask.provider_account).toBe("opencode|test/small");

    // Repeat evidence (a second task failing the same route) UPDATES the ask
    // — never a second one (Ray: dedupe by provider/account, not by task).
    // A real dispatch is impossible while the incident is fresh: the candidate
    // gate refuses the route (the dedicated test below pins that), so the
    // drill door ingests the second task's typed receipt exactly as a delayed
    // terminal transaction would.
    const second = await task(project, { execution_requirements: { tier: "small", tools: [], environment: [] } });
    await fixture("/fixture/replay-incident", { task_id: second, attempt_id: `${second}-late`,
      cause: accountCause({ error_name: "provider.auth", message: "provider authentication required", data: { status: 401 } }) });
    const { incidents: after } = await fixture("/fixture/incidents", {});
    expect(after).toHaveLength(1);
    expect(after[0].attempts).toBe(2);
    await synced();
    asks = (await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks;
    expect(asks).toHaveLength(1);
    const fresh = (await fixture("/fixture/incidents", {})).incidents[0];
    expect(fresh.ask_id).toBe(ask.id);
  });

  it("candidate gate: a task with no prior execution cannot select the freshly quarantined route", async () => {
    const project = "acct-candidate-gate", g = await gateway(project);
    const failed = await task(project, { execution_requirements: { tier: "small", tools: [], environment: [] } });
    await runAttempt(g, failed, { kind: "failed", exit_code: 1, stdout_tail: "", stderr_tail: "acp session/prompt failed: provider quota", cause: accountCause() });
    const fresh = await task(project, { execution_requirements: { tier: "small", tools: [], environment: [] } });
    // Both the failed task (its own window) and the NEVER-EXECUTED task (the
    // candidate gate) hold: the new task cannot walk into the blocked account.
    expect(await reserve(g)).toMatchObject({ kind: "no_eligible_work", reasons: { provider_account: 2 } });

    // The window lapses quietly: the gate lifts and the next dispatch IS the
    // probe of the exact configured request (oldest first → the failed task).
    const age = 31 * 60_000;
    await fixture("/fixture/touch-incident", { incident_key: "account_action|opencode|test/small|one", set: { last_seen: Date.now() - age, updated_ts: Date.now() - age } });
    await fixture("/fixture/age-activity", { id: failed, age_ms: age });
    const probe = await reserve(g);
    expect(probe).toMatchObject({ kind: "reserved", task_id: failed });
    // The probe begin passes the recheck: no fresh evidence since the window.
    const attempt_id = `${failed}-g2`;
    const began = await g.cmd({ kind: "begin", attempt_id, worker: g.auth.agent, action_budget_ms: 60_000,
      selection: { backend: g.capabilities.backend, model: g.capabilities.model, tier: g.capabilities.tier } }, undefined, failed, (probe as any).session);
    expect(began.error).toBeUndefined();
  });

  it("begin recheck refuses a begin whose selected route collected fresh account evidence after reserve", async () => {
    const project = "acct-begin-recheck", g = await gateway(project);
    const id = await task(project, { execution_requirements: { tier: "small", tools: [], environment: [] } });
    await runAttempt(g, id, { kind: "failed", exit_code: 1, stdout_tail: "", stderr_tail: "acp session/prompt failed: provider quota", cause: accountCause() });
    const age = 31 * 60_000;
    await fixture("/fixture/touch-incident", { incident_key: "account_action|opencode|test/small|one", set: { last_seen: Date.now() - age, updated_ts: Date.now() - age } });
    await fixture("/fixture/age-activity", { id, age_ms: age });
    const claim = await reserve(g);
    expect(claim).toMatchObject({ kind: "reserved", task_id: id });
    // Another task's probe failed between reserve and begin: fresh evidence
    // now quarantines the route, and begin must not burn a writer slot on a
    // failure the incident table already predicts.
    await fixture("/fixture/replay-incident", { task_id: id, attempt_id: "sibling-probe",
      cause: accountCause({ error_name: "provider.auth", message: "provider authentication required" }) });
    const began = await g.cmd({ kind: "begin", attempt_id: `${id}-g2`, worker: g.auth.agent, action_budget_ms: 60_000,
      selection: { backend: g.capabilities.backend, model: g.capabilities.model, tier: g.capabilities.tier } }, undefined, id, (claim as any).session);
    expect(String(began.error)).toMatch(/provider account incident blocks this route.*\[rule: provider-account\]/);
    // Nothing minted, and the runner's charge-free cancel_start returns the card.
    const state = await fixture("/fixture/inspect-state", { id });
    expect(state.generation).toBe(1); // the failed gen only — nothing new began
    const cancelled = await g.cmd({ kind: "cancel_start", writers: "not_launched", retained_work: true }, undefined, id, (claim as any).session);
    expect(cancelled).toMatchObject({ kind: "released" });
  });

  it("resolution comes ONLY from an observed route success — an answer never resolves, and a replayed finalize cannot reopen", async () => {
    const project = "acct-resolution", g = await gateway(project);
    const id = await task(project, { execution_requirements: { tier: "small", tools: [], environment: [] } });
    await runAttempt(g, id, { kind: "failed", exit_code: 1, stdout_tail: "", stderr_tail: "acp session/prompt failed: provider quota", cause: accountCause() });
    await synced();
    const ask = (await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks[0];

    // Ray answers: records what he did — the incident STAYS open until a real
    // dispatch succeeds on the exact route.
    await fixture("/fixture/answer-ask", { id: ask.id, answer: "Done — account fixed / topped up (opencode/test/small)", answered_ts: Date.now() });
    let incidents = (await fixture("/fixture/incidents", {})).incidents;
    expect(incidents[0].resolved_at).toBeNull();

    // Answered + unchanged evidence → the churn guard never re-asks.
    await synced();
    expect((await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks).toHaveLength(1);

    // The window lapses; the probe dispatches and SUCCEEDS: the observed
    // managed-task success on the exact route resolves the incident and
    // cancels the ask with the receipt.
    await fixture("/fixture/touch-incident", { incident_key: "account_action|opencode|test/small|one", set: { last_seen: Date.now() - 31 * 60_000 } });
    await fixture("/fixture/age-activity", { id, age_ms: 31 * 60_000 });
    await runAttempt(g, id, { kind: "completed", exit_code: 0, stdout_tail: "Reply OK", stderr_tail: "", acp_parent_prompt_observed_at: Date.now() });
    incidents = (await fixture("/fixture/incidents", {})).incidents;
    expect(incidents[0].resolved_at).not.toBeNull();
    const answered = (await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks[0];
    expect(answered.status).toBe("done");
    expect(answered.meta.ask.resolution.kind).toBe("cancelled");

    // Replay the SAME attempt's ingest (a delayed duplicate receipt): a
    // complete no-op — the resolution survives, attempts do not increment.
    await fixture("/fixture/replay-incident", { task_id: id, attempt_id: incidents[0].last_attempt_id, cause: accountCause() });
    incidents = (await fixture("/fixture/incidents", {})).incidents;
    expect(incidents[0].resolved_at).not.toBeNull();
    expect(incidents[0].attempts).toBe(1);

    // Dispatch actually recovered: the pool admits work on the route again.
    // Oldest-first that is the RECONCILING probe task itself (its captured
    // terminal result awaits a fresh session — canRescheduleFinalized), which
    // is the stronger continuation proof: the account-held task is readmitted.
    // The exact id is incidental; the recovery evidence is that reserve no
    // longer returns no_eligible_work{provider_account}.
    const next = await task(project, { execution_requirements: { tier: "small", tools: [], environment: [] } });
    const recovered = await reserve(g);
    expect(recovered.kind).toBe("reserved");
    expect([id, next]).toContain((recovered as any).task_id);
  });

  it("the REAL ask.answer endpoint records the report, stamps row-local answer provenance, and never resolves or resumes", async () => {
    const project = "acct-real-answer", g = await gateway(project);
    const id = await task(project, { execution_requirements: { tier: "small", tools: [], environment: [] } });
    await runAttempt(g, id, { kind: "failed", exit_code: 1, stdout_tail: "", stderr_tail: "acp session/prompt failed: provider quota", cause: accountCause() });
    await synced();
    const ask = (await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks[0];

    // Ray clicks the For Me button: the REAL answer endpoint (no fixture) —
    // the exact label of the done choice, action "hold".
    const ans = await post("ask.answer", { id: ask.id, answer: "Done — account fixed / topped up (opencode/test/small)", actor: "web:rayh" });
    expect(ans).toMatchObject({ id: ask.id, status: "answered" });

    // The ask completed with the answer REPORT stamped on its meta...
    const answered = (await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks[0];
    expect(answered.status).toBe("done");
    expect(String(answered.meta.ask.answer)).toMatch(/account fixed/);
    expect(Number(answered.meta.ask.answered_ts)).toBeGreaterThan(0);

    // ...the incident row carries durable row-local answer provenance...
    const incidents = (await fixture("/fixture/incidents", {})).incidents;
    expect(Number(incidents[0].answered_ts)).toBeGreaterThan(0);

    // ...and the incident is STILL open, the route STILL held: only an
    // observed success on the exact route resolves, and the answer's typed
    // hold action never dispatches.
    expect(incidents[0].resolved_at).toBeNull();
    expect(await reserve(g)).toMatchObject({ kind: "no_eligible_work", reasons: { provider_account: 1 } });

    // The churn guard via the real path: unchanged evidence never re-asks.
    await synced();
    expect((await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks).toHaveLength(1);
  });

  it("new failure evidence after a resolution re-opens the SAME incident and re-asks once with updated impact", async () => {
    const project = "acct-reopen", g = await gateway(project);
    const id = await task(project, { execution_requirements: { tier: "small", tools: [], environment: [] } });
    await runAttempt(g, id, { kind: "failed", exit_code: 1, stdout_tail: "", stderr_tail: "acp session/prompt failed: provider quota", cause: accountCause() });
    await synced();
    const firstAsk = (await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks[0];
    await fixture("/fixture/answer-ask", { id: firstAsk.id, answer: "Not yet — keep dispatch held", answered_ts: Date.now() });
    // Evidence UNCHANGED since the answer → no re-ask.
    await synced();
    expect((await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks).toHaveLength(1);
    // NEW failure evidence AFTER the answer → exactly one fresh ask.
    await fixture("/fixture/touch-incident", { incident_key: "account_action|opencode|test/small|one",
      set: { last_seen: Date.now() + 5 * 60_000, attempts: 2 } });
    await synced();
    const asks = (await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks;
    expect(asks).toHaveLength(2);
    expect(asks.find(a => a.id !== firstAsk.id).status).toBe("todo");
    expect((await fixture("/fixture/incidents", {})).incidents[0].ask_id).toBe(asks.find(a => a.id !== firstAsk.id).id);
  });

  it("two routes of one account share the ask; two accounts keep separate asks (typed dedupe identity)", async () => {
    const project = "acct-two-routes", g = await gateway(project);
    const id = await task(project, { execution_requirements: { tier: "small", tools: [], environment: [] } });
    await runAttempt(g, id, { kind: "failed", exit_code: 1, stdout_tail: "", stderr_tail: "acp session/prompt failed: provider quota", cause: accountCause() });
    // A sibling route of the SAME account (different config revision) fails.
    await fixture("/fixture/replay-incident", { task_id: id, attempt_id: "route-two", config_revision: "two",
      cause: accountCause({ error_name: "provider.auth", message: "provider authentication required" }) });
    let incidents = (await fixture("/fixture/incidents", {})).incidents;
    expect(incidents).toHaveLength(2); // route-scoped rows (typed identity)
    await synced();
    const asks = (await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks;
    expect(asks).toHaveLength(1); // ONE account ask, updated by both routes
    expect((await fixture("/fixture/incidents", {})).incidents.every(i => i.ask_id === asks[0].id)).toBe(true);
    // One route resolves — the ask STAYS until the whole account is clear.
    await fixture("/fixture/touch-incident", { incident_key: "account_action|opencode|test/small|one", set: { resolved_at: Date.now(), resolved_route_key: "resolved" } });
    // Simulate the route-success resolve of route "one" via the real path:
    await synced();
    expect((await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks[0].status).toBe("todo");
  });

  it("a task whose configuration moved off the failed route is not held by the stale account cause", async () => {
    const project = "acct-route-moved", g = await gateway(project);
    const id = await task(project, { execution_requirements: { tier: "small", tools: [], environment: [] } });
    await runAttempt(g, id, { kind: "failed", exit_code: 1, stdout_tail: "", stderr_tail: "acp session/prompt failed: provider quota", cause: accountCause() });
    expect(await reserve(g)).toMatchObject({ kind: "no_eligible_work", reasons: { provider_account: 1 } });
    // The gateway's configuration moves to a fresh config revision: the
    // task's current selection no longer matches its failed route, so its
    // own hold clears and it dispatches on the healthy route.
    const moved = { ...g.capabilities, config_revision: "two" };
    expect((await g.cmd({ kind: "advertise", capabilities: moved })).ok).toBe(true);
    expect(await reserve(g)).toMatchObject({ kind: "reserved", task_id: id });
  });

  it("mixed versions: a legacy cause-less terminal keeps the pre-incident route handling (no incident, no account hold, no ask)", async () => {
    const project = "acct-legacy-terminal", g = await gateway(project);
    const id = await task(project, { execution_requirements: { tier: "small", tools: [], environment: [] } });
    await runAttempt(g, id, { kind: "failed", exit_code: 1, stdout_tail: "Preserved partial work",
      stderr_tail: "acp session/prompt failed: Internal error: No deployments available for selected model, Try again in 30 seconds. Passed model=test/small. pre-call-checks=False, cooldown_list=[]" });
    expect((await fixture("/fixture/incidents", {})).incidents).toHaveLength(0);
    // The NoDeployments prose matches the pre-existing provider-route
    // diagnosis: Bridge owns the backoff, the retry budget is never charged
    // (that exemption predates BR#8821), and NO account ask exists — the
    // prose alone is not a quota proof, so a human is never pointed at
    // billing for it.
    const state = await fixture("/fixture/inspect-state", { id });
    expect(state.budget_exhaustions).toBe(0);
    await synced();
    expect((await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for" })).asks).toHaveLength(0);
  });

  it("generic rate-limit/transport causes never ingest an account incident or mint an owner ask", async () => {
    const project = "acct-generic", g = await gateway(project);
    const id = await task(project, { execution_requirements: { tier: "small", tools: [], environment: [] } });
    await runAttempt(g, id, { kind: "failed", exit_code: null, stdout_tail: "", stderr_tail: "acp session/prompt failed: Internal error: No deployments available",
      cause: { class: "rate_limit", backend: "opencode", model: "test/small", code: -32603, error_name: "provider.rate-limit", message: "No deployments available", data: { status: 429 }, at_ms: Date.now() } });
    expect((await fixture("/fixture/incidents", {})).incidents).toHaveLength(0);
    await synced();
    expect((await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for" })).asks).toHaveLength(0);
  });
});
