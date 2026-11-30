import { Miniflare } from "miniflare";
import { readFileSync, realpathSync } from "node:fs";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { executorRequest } from "./executor-fixture";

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
    export class DebugRig extends KnowledgeHub {
      async fetch(request) {
        const path = new URL(request.url).pathname;
        if (path === "/fixture/incidents") {
          const rows = this.state.storage.sql.exec("SELECT * FROM scheduler_provider_incidents").toArray();
          return Response.json({ incidents: rows });
        }
        if (path === "/fixture/inspect-state") {
          const { id } = await request.json();
          const row = this.state.storage.sql.exec("SELECT state FROM execution_state WHERE task_id=?", id).toArray()[0];
          return Response.json(row ? JSON.parse(String(row.state)) : { generation: 0, attempt: null });
        }
        if (path === "/fixture/audits") {
          const rows = this.state.storage.sql.exec("SELECT action, data FROM ledger WHERE action LIKE '%provider_account%' ORDER BY rowid DESC LIMIT 10").toArray();
          return Response.json({ audits: rows.map(r => ({ action: r.action, detail: r.data })) });
        }
        if (path === "/fixture/asks-by-title") {
          const { prefix } = await request.json();
          const rows = this.state.storage.sql.exec("SELECT id, title, status, meta FROM artefacts WHERE type='question' AND substr(title,1,?)=?", prefix.length, prefix).toArray();
          return Response.json({ asks: rows.map(r => ({ id: r.id, title: r.title, status: r.status, meta: JSON.parse(String(r.meta ?? "{}")) })) });
        }
        if (path === "/fixture/answer-ask") {
          const { id, answer, actor = "human", answered_ts } = await request.json();
          const row = this.state.storage.sql.exec("SELECT meta, status FROM artefacts WHERE id=?", id).toArray()[0];
          if (!row) return Response.json({ ok: false });
          const meta = JSON.parse(String(row.meta ?? "{}"));
          meta.ask = { ...(meta.ask ?? {}), answer, answered_by: actor, answered_ts: Number(answered_ts ?? Date.now()) };
          this.state.storage.sql.exec("UPDATE artefacts SET status='done', meta=? WHERE id=?", JSON.stringify(meta), id);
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
        if (path === "/fixture/touch-incident") {
          const { incident_key, set } = await request.json();
          const assignments = Object.entries(set).map(([k]) => \`\${k}=?\`);
          this.state.storage.sql.exec(\`UPDATE scheduler_provider_incidents SET \${assignments.join(", ")} WHERE incident_key=?\`, ...Object.values(set), incident_key);
          return Response.json({ ok: true });
        }
        return super.fetch(request);
      }
    }`;
  mf = new Miniflare({ modulesRoot: root, modules: [
    { type: "ESModule", path: root + "/debug-rig.js", contents: rig },
    { type: "ESModule", path: bundle, contents: readFileSync(bundle, "utf8") },
  ], compatibilityDate: "2025-09-06", durableObjects: { KB: { className: "DebugRig", useSQLite: true } } });
  const ns = await mf.getDurableObjectNamespace("KB");
  stub = await ns.get(ns.idFromName("debug")) as unknown as typeof stub;
  await post("orient", { actor: "test" });
});

afterEach(async () => { await mf?.dispose(); });

const accountCause = () => ({
  class: "account_action", backend: "opencode", model: "test/small", code: -32603,
  error_name: "provider.quota", message: "Credit exhausted",
  data: { status: 402 }, at_ms: Date.now(),
});

describe("debug", () => {
  it("traces one typed failure end to end", async () => {
    const project = "dbg-1";
    const host = `dbg-${++serial}`;
    const token = await post("admin.mint", { label: host, tags: ["gateway"] });
    const identity = await post("auth.identify", { bearer: token.secret });
    const provisioned = await post("agent.provision", { label: `${host}/worker`, actor: host });
    const auth = { actor: host, token_id: identity.token_id, gateway: true, agent: `${host}/worker`, session: `gw-${serial}`, inventory_protocol: 2 };
    const capabilities = { inventory_revision: 2, tier: "small", tools: ["git"], environment: ["linux"], backend: "opencode", model: "test/small", config_revision: "one", capacity: 1, projects: [project], worker: { kind: "provisioned", label: `${host}/worker` } };
    const cmd = (command: object, command_id = `c-${++serial}`, id = "gateway", session = auth.session) => post("execution", { ...auth, id, session, command_id, command });
    expect((await cmd({ kind: "advertise", capabilities })).ok).toBe(true);

    const created = await post("create", { actor: "author", type: "task", title: `dbg task ${serial}`, body_md: "x", project, qualified: true, meta: { execution_requirements: { tier: "small", tools: [], environment: [] } } });
    const id = created.id as string;

    const reserve = await cmd({ kind: "schedule", mode: "reserve" });
    console.log("RESERVE:", JSON.stringify(reserve).slice(0, 400));
    const claim = reserve.result ?? reserve;
    const began = await cmd({ kind: "begin", attempt_id: `${id}-a1`, worker: auth.agent, action_budget_ms: 60_000,
      selection: { backend: "opencode", model: "test/small", tier: "small" } }, undefined, id, claim.session);
    console.log("BEGIN:", JSON.stringify(began).slice(0, 400));

    const failReceipt = { generation: began.attempt?.generation, attempt_id: began.attempt?.attempt_id, writers: "process_group_empty",
      outcome: { kind: "failed", exit_code: 1, stdout_tail: "", stderr_tail: "acp session/prompt failed: provider quota",
        cause: { class: "account_action", backend: "opencode", model: "test/small", code: -32603, error_name: "provider.quota",
          message: "Credit exhausted", data: { service: "session", errorName: "provider.quota" }, at_ms: Date.now() } } };
    await cmd({ kind: "stopped", ...failReceipt }, undefined, id, claim.session);
    await cmd({ kind: "finalize", ...failReceipt }, undefined, id, claim.session);
    console.log("FAIL-FINALIZE: ok");
    // Mirror test 4: sync → mint ask → answer → churn-guard sync → probe.
    await post("admin.provider_account_ask_sync", {});
    const asksBefore = (await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks;
    console.log("ASKS-BEFORE-PROBE:", JSON.stringify(asksBefore.map((a: any) => ({ id: a.id, status: a.status }))));
    await stub.fetch("https://kb/fixture/answer-ask", { method: "POST", body: JSON.stringify({ id: asksBefore[0]?.id, answer: "Done — account fixed / topped up", answered_ts: Date.now() }) }).then(r => r.json());
    await post("admin.provider_account_ask_sync", {});
    console.log("ASKS-AFTER-ANSWER:", JSON.stringify((await fixture("/fixture/asks-by-title", { prefix: "Provider account action required for opencode/test/small" })).asks.map((a: any) => ({ id: a.id, status: a.status }))));
    console.log("INCIDENTS-AFTER-FAIL:", JSON.stringify((await fixture("/fixture/incidents", {})).incidents));

    // Age the account window so the next dispatch is the probe.
    await stub.fetch("https://kb/fixture/touch-incident", { method: "POST", body: JSON.stringify({ incident_key: "account_action|opencode|test/small|one", set: { last_seen: Date.now() - 31 * 60_000 } }) }).then(r => r.json());
    await stub.fetch("https://kb/fixture/age-activity", { method: "POST", body: JSON.stringify({ id, age_ms: 31 * 60_000 }) }).then(r => r.json());
    const claim2 = await cmd({ kind: "schedule", mode: "reserve" });
    console.log("RESERVE2:", JSON.stringify({ kind: claim2.kind, task_id: claim2.task_id, session: claim2.session }));
    const began2 = await cmd({ kind: "begin", attempt_id: `${id}-a2`, worker: auth.agent, action_budget_ms: 60_000,
      selection: { backend: "opencode", model: "test/small", tier: "small" } }, undefined, id, claim2.session);
    console.log("BEGIN2:", JSON.stringify({ error: began2.error, generation: began2.attempt?.generation }));
    const receipt = { generation: began2.attempt?.generation, attempt_id: began2.attempt?.attempt_id, writers: "process_group_empty",
      outcome: { kind: "completed", exit_code: 0, stdout_tail: "Reply OK", stderr_tail: "", acp_parent_prompt_observed_at: Date.now() } };
    const stopped = await cmd({ kind: "stopped", ...receipt }, undefined, id, claim2.session);
    console.log("STOPPED:", JSON.stringify(stopped).slice(0, 300));
    const final = await cmd({ kind: "finalize", ...receipt }, undefined, id, claim2.session);
    console.log("FINALIZE:", JSON.stringify(final).slice(0, 500));

    const state = await fixture("/fixture/inspect-state", { id });
    console.log("STATE:", JSON.stringify({ generation: state.generation, budget: state.budget_exhaustions, terminal: state.terminal, attempt_executor: state.attempt?.executor }));
    const incidents = (await fixture("/fixture/incidents", {})).incidents;
    console.log("INCIDENTS:", JSON.stringify(incidents));
    const unwrapped = await stub.fetch("https://kb/admin.provider_account_ask_sync", { method: "POST", headers: { "content-type": "application/json", "x-kb-admin": "1" }, body: JSON.stringify({ now: Date.now() }) }).then(r => r.json());
    console.log("SYNC-UNWRAPPED:", JSON.stringify(unwrapped).slice(0, 300));
    const audits2 = (await fixture("/fixture/audits", {})).audits;
    console.log("AUDITS2:", JSON.stringify(audits2).slice(0, 600));
    const audits = (await fixture("/fixture/audits", {})).audits;
    console.log("AUDITS:", JSON.stringify(audits).slice(0, 1200));
    for (const prefix of ["Provider account", "Provider account action", "Provider account action required for opencode", "Provider account action required for opencode/test", "opencode/test/small"]) {
      try {
        const r = await stub.fetch("https://kb/fixture/asks-by-title", { method: "POST", body: JSON.stringify({ prefix }) }).then(x => x.json());
        console.log("LIKE-OK:", prefix, "→", (r as any).asks?.length);
      } catch (e) { console.log("LIKE-THREW:", prefix, "→", String(e).slice(0, 80)); }
    }
    const askRows = await stub.fetch("https://kb/fixture/asks-by-title", { method: "POST", body: JSON.stringify({ prefix: "Provider account action required for opencode/test/small" }) }).then(r => r.json());
    console.log("ASKS:", JSON.stringify(askRows).slice(0, 600));
    expect(true).toBe(true);
  });
});
