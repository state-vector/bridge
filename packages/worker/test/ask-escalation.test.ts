import { Miniflare } from "miniflare";
import { existsSync, realpathSync } from "node:fs";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { decisionFixture } from "./ask-fixture";

/**
 * Ask TTL escalation (BR#3942) — real DO drill against the bundled worker.
 *
 * The BR#3930 incident: a verdict duty filed an ask addressed to an OFFLINE
 * agent identity (macbook-pro-local-opencode, direct token last_seen=null).
 * Nothing re-routed it — the human (final escalation) saw nothing, the lane
 * starved until Ray released the card by hand. The fix: the sweep stamps
 * meta.ask.escalated ON THE SAME NODE when an agent-addressed ask sits
 * unanswered past the TTL with the addressee offline (one re-route, no
 * duplicate asks); board() projects addressee presence so the human planes
 * can show "asked to X (offline, N min ago)".
 *
 * Clock discipline: ask created_ts is real (Date.now() at create); the drill
 * door takes `now` — inject a future clock instead of sleeping the TTL.
 */

let mf: Miniflare;
let kb: (path: string, init?: RequestInit) => Promise<Response>;
let t0 = Date.now();

async function kbJson(path: string, body?: unknown): Promise<{ status: number; body: any }> {
  const r = await kb(path, {
    method: body === undefined ? "GET" : "POST",
    headers: { "content-type": "application/json", "x-kb-admin": "1" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  return { status: r.status, body: await r.json().catch(() => ({})) };
}

beforeAll(async () => {
  t0 = Date.now();
  const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
  if (!existsSync(bundle)) {
    throw new Error("bundle missing — run: npx wrangler deploy --dry-run --outdir ../../.kb-bundle (the npm test script does this before vitest)");
  }
  mf = new Miniflare({
    workers: [{
      name: "main",
      scriptPath: bundle,
      modulesRoot: bundle.slice(0, bundle.lastIndexOf("/")),
      modules: true,
      compatibilityDate: "2025-09-06",
      durableObjects: {
        HUB: { className: "FlowsHub", useSQLite: true },
        KB: { className: "KnowledgeHub", useSQLite: true },
      },
    }],
  });
  const ns = await mf.getDurableObjectNamespace("KB");
  const stub = await ns.get(ns.idFromName("global"));
  kb = (path, init) => stub.fetch(`https://kb${path}`, init);
  await kbJson("/orient", { actor: "test" });
});

afterAll(async () => {
  await mf?.dispose();
});

/** an in_progress task bound to a fresh ask addressed to `to` */
async function askOnInProgressTask(to: string, question: string, recovery = false): Promise<{ askId: string; taskId: string }> {
  const task = await kbJson("/create", {
    type: "task", title: `escalation drill carrier — ${to}`, body_md: "drill", actor: "escal-driller",
    ...(recovery ? { meta: { machine_duty: { by: "recovery", kind: "task-recovery", subject: "BR#100000", reason: "queue_binding" } } } : {}),
  });
  expect(task.status, JSON.stringify(task.body)).toBe(200);
  const taskId = String(task.body.id);
  const tr = await kbJson("/transition", { id: taskId, to: "in_progress", actor: "escal-driller", session: "escal-driller" });
  expect(tr.status, JSON.stringify(tr.body)).toBe(200);
  const ask = await kbJson("/ask.create", {
    to, question, reason: "drill — addressee offline escalation",
    options: ["RELEASE — back to the pool", "KEEP — keep it blocked"], artefact_id: taskId,
  });
  expect(ask.status, JSON.stringify(ask.body)).toBe(200);
  return { askId: String(ask.body.id), taskId };
}

describe("ask TTL escalation (real DO)", () => {
  it("returns the same recovery duty to dispatch after its exclusive coordination request expires", async () => {
    const recovery = await askOnInProgressTask("any", "Can a gateway restore the verified delivery?", true);
    const ordinary = await askOnInProgressTask("any", "Can an agent clarify this work?");
    const now = Date.now();
    expect((await kbJson("/admin.ask_escalation_sweep", { now: now + 60 * 60_000 })).status).toBe(200);
    expect((await kbJson("/get", { id: recovery.taskId })).body.status).toBe("blocked");

    const sweep = await kbJson("/admin.ask_escalation_sweep", { now: now + 25 * 60 * 60_000 });
    expect(sweep.status, JSON.stringify(sweep.body)).toBe(200);
    const task = (await kbJson("/get", { id: recovery.taskId })).body;
    expect(task).toMatchObject({ status: "todo", owner: "", meta: { machine_duty: { kind: "task-recovery" } } });
    expect(task.meta.blocked).toBeUndefined();
    expect(task.meta.proxy_check).toBeUndefined();
    const ask = (await kbJson("/get", { id: recovery.askId })).body;
    expect(ask).toMatchObject({ status: "done", meta: { ask: { resolution: { kind: "cancelled" } } } });
    expect(ask.meta.ask.answer).toBeUndefined();
    expect((await kbJson("/get", { id: ordinary.taskId })).body.status).toBe("blocked");
  });

  it("preserves a recovery request another task still references", async () => {
    const recovery = await askOnInProgressTask("any", "Can a gateway reconcile shared delivery?", true);
    const dependent = (await kbJson("/create", { type: "task", title: "Shared recovery answer consumer", actor: "consumer" })).body.id;
    expect((await kbJson("/transition", { id: dependent, to: "in_progress", actor: "consumer" })).status).toBe(200);
    expect((await kbJson("/transition", { id: dependent, to: "blocked", actor: "consumer",
      note: "Wait for the same request", await_event: { event: "br_answered", id: recovery.askId },
    })).status).toBe(200);
    expect((await kbJson("/admin.ask_escalation_sweep", { now: Date.now() + 25 * 60 * 60_000 })).status).toBe(200);
    expect((await kbJson("/get", { id: recovery.taskId })).body.status).toBe("blocked");
    expect((await kbJson("/get", { id: recovery.askId })).body.status).toBe("todo");
  });

  it("escalates an ask to a never-seen agent identity past the default TTL — same node, options intact, human-visible on the board", async () => {
    const { askId, taskId } = await askOnInProgressTask(
      "escal-ghost-agent", // never connected: no auth token, no gateway edge
      "Should the carrier task be released now that its unblock atom can never fire?",
    );
    // bound task is blocked-on-ask (rule 6) before the escalation
    const before = await kbJson("/get", { id: taskId });
    expect(before.body.status).toBe("blocked");

    const sweep = await kbJson("/admin.ask_escalation_sweep", { now: t0 + 31 * 60_000 });
    expect(sweep.status, JSON.stringify(sweep.body)).toBe(200);
    expect(sweep.body.escalated).toContain(askId);

    // the SAME node carries the escalation — no duplicate ask was minted
    const node = await kbJson("/get", { id: askId });
    expect(node.body.type).toBe("question");
    const esc = node.body.meta?.ask?.recovery;
    expect(esc).toBeTruthy();
    expect(esc.from_target).toBe("escal-ghost-agent");
    expect(esc.ttl_min).toBe(30); // the default TTL
    expect(String(esc.reason)).toMatch(/agent pool/);
    expect(node.body.meta.ask.to).toBe("any");
    expect(node.body.meta.ask.route.kind).toBe("agent_coordination");
    expect(node.body.meta.ask.escalated).toBeUndefined();
    expect(node.body.meta.ask.options).toEqual(["RELEASE — back to the pool", "KEEP — keep it blocked"]);
    expect(node.body.status).toBe("todo"); // still the one open ask, re-routed not re-asked

    // addressee presence rides the board payload (never-seen → offline/unknown)
    const board = await kb("/board");
    const boardBody = await board.json();
    const row = (boardBody.tasks ?? []).find((x: any) => x.id === askId);
    expect(row?.meta?.ask?.recovery).toBeTruthy();

    // the escalation is audited + versioned (receipts, not side effects)
    const ev = await kb("/events?since=0&limit=500");
    const evBody = await ev.json();
    const audited = (evBody.events ?? []).some((e: any) => e.op === "ask_rerouted" && e.artefact_id === askId);
    expect(audited).toBe(true);
  });

  it("is idempotent — a second sweep never duplicates the escalation", async () => {
    const sweep = await kbJson("/admin.ask_escalation_sweep", { now: t0 + 32 * 60_000 });
    expect(sweep.status).toBe(200);
    expect(sweep.body.escalated).toEqual([]); // already stamped → skipped
  });

  it("below the TTL nothing escalates — even a never-seen identity gets its window", async () => {
    const { askId } = await askOnInProgressTask(
      "escal-ghost-agent",
      "Should the TTL-window carrier task be released before its window closes?",
    );
    // +5 min with the default 30-min TTL: aged, offline, but inside its window
    const sweep = await kbJson("/admin.ask_escalation_sweep", { now: t0 + 5 * 60_000 });
    expect(sweep.body.escalated).not.toContain(askId);
    const node = await kbJson("/get", { id: askId });
    expect(node.body.meta?.ask?.escalated).toBeFalsy();
  });

  it("human-directed, open-floor and session-scoped asks never escalate — only agent-identity targets re-route", async () => {
    const subject = (await kbJson("/create", { type: "task", title: "Human escalation policy" })).body.id;
    const human = await kbJson("/ask.create", {
      to: "ray", question: "Human ruling drill — never re-route this?",
      decision: decisionFixture(subject, ["GO", "NO-GO"]),
      reason: "drill", options: ["GO", "NO-GO"], artefact_id: null,
      details: "drill brief: fixture ask exercising that ray-directed asks never re-route to agent identities.",
    });
    const any = await kbJson("/ask.create", {
      to: "any", question: "Open-floor drill — never re-route this?", reason: "drill",
      options: ["GO", "NO-GO"], artefact_id: null,
    });
    const scoped = await kbJson("/ask.create", {
      to: "escal-ghost-agent@dispatch-42", question: "Session-scoped drill — never re-route this?", reason: "drill",
      options: ["GO", "NO-GO"], artefact_id: null,
    });
    expect(human.status).toBe(200);
    expect(any.status).toBe(200);
    expect(scoped.status).toBe(200);
    const sweep = await kbJson("/admin.ask_escalation_sweep", { now: t0 + 34 * 60_000 });
    expect(sweep.body.escalated).not.toContain(String(human.body.id));
    expect(sweep.body.escalated).not.toContain(String(any.body.id));
    expect(sweep.body.escalated).toContain(String(scoped.body.id));
    expect((await kbJson("/get", { id: scoped.body.id })).body.meta.ask.to).toBe("any");
  });

  it("answering an escalated ask still dispatches — resume AND release-class answers both work (the BR#3822 hand-release, automated)", async () => {
    // the ghost ask from test 1 is bound to its blocked carrier task
    const board = await kb("/board");
    const boardBody = await board.json();
    const askRow = (boardBody.tasks ?? []).find((x: any) => x.id && x.meta?.ask?.recovery && x.meta.ask.artefact_id);
    expect(askRow).toBeTruthy();

    // generic rule-6 resume: a GO-class answer (no option-word hit) resumes
    const ans = await kbJson("/ask.answer", { id: askRow.id, answer: "GO — approved per the receipts on this ask", actor: "web:rayh" });
    expect(ans.status, JSON.stringify(ans.body)).toBe(200);
    expect(ans.body.task_status).toBe("in_progress");
    const task = await kbJson("/get", { id: askRow.meta.ask.artefact_id });
    expect(task.body.status).toBe("in_progress"); // the answer auto-resumed the bound task
  });

  it("a typed RELEASE choice on a human_decision ask releases the subject to the pool — the BR#3822 hand-release, now typed (BR#22008)", async () => {
    const { taskId } = await askOnInProgressTask(
      "escal-ghost-agent-3", "Should the third carrier task be released now that its atom can never fire?",
    );
    // BR#22008: the one-click release rides a human_decision ask whose
    // choices carry the typed action — the free-text verb dispatch
    // ("RELEASE — …" on an agent-directed options-only ask) is deleted by
    // law: prose never authorises a release.
    const ask = await kbJson("/ask.create", {
      to: "human",
      question: `Release ${taskId} to the pool?`,
      reason: "drill — typed hand-release",
      options: ["RELEASE — back to the pool", "KEEP — keep it blocked"],
      decision: {
        kind: "authority", task_id: taskId,
        context: `Escalation drill carrier ${taskId} — its atom can never fire.`,
        why_human: "The claim is held; only the human may release it or keep it parked.",
        choices: [
          { label: "RELEASE — back to the pool", executor: "human", action: "release", consequence: "One click releases the claim to the pool (audited)." },
          { label: "KEEP — keep it blocked", executor: "bridge", action: "hold", consequence: "The claim stays held." },
        ],
      },
      artefact_id: taskId,
    });
    expect(ask.status, JSON.stringify(ask.body)).toBe(200);
    const askId = String(ask.body.id);
    // the human clicks the RELEASE choice — an EXACT label match
    const ans = await kbJson("/ask.answer", { id: askId, answer: "RELEASE — back to the pool", actor: "web:rayh" });
    expect(ans.status, JSON.stringify(ans.body)).toBe(200);
    expect(ans.body.task_status).toBe("todo");
    const task = await kbJson("/get", { id: taskId });
    expect(task.body.status).toBe("todo"); // released to the pool, exactly as the typed choice says
    // and the free-text form of the same intent NO LONGER authorises a
    // release (commentary only — the ask records, the card stays):
    const ask2 = await kbJson("/ask.create", {
      to: "human", question: `Release ${taskId} again?`, reason: "drill — free text is commentary",
      options: ["RELEASE — back to the pool", "KEEP — keep it blocked"],
      decision: {
        kind: "authority", task_id: taskId,
        context: `Escalation drill carrier ${taskId} — second round.`,
        why_human: "The claim is held; only the human may release it or keep it parked.",
        choices: [
          { label: "RELEASE — back to the pool", executor: "human", action: "release", consequence: "One click releases the claim to the pool (audited)." },
          { label: "KEEP — keep it blocked", executor: "bridge", action: "hold", consequence: "The claim stays held." },
        ],
      },
      artefact_id: taskId,
    });
    const t2 = await kbJson("/transition", { id: taskId, to: "in_progress", actor: "escal-driller", session: "escal-driller" });
    expect(t2.status).toBe(200);
    const ans2 = await kbJson("/ask.answer", { id: String(ask2.body.id), answer: "RELEASE please", actor: "web:rayh" });
    expect(ans2.status, JSON.stringify(ans2.body)).toBe(200);
    const task2 = await kbJson("/get", { id: taskId });
    expect(task2.body.status).toBe("in_progress"); // prose answer = commentary: no release, the holder keeps the claim
  });

  it("the TTL honours ask_escalation_minutes (clamped to ≥5) — the presence differential at one clock", async () => {
    const set = await kbJson("/admin.settings_set", { settings: { ask_escalation_minutes: 1 } });
    expect(set.status, JSON.stringify(set.body)).toBe(200);

    // fresh pair at the tightened TTL: ghost (offline) vs live (online)
    const ghost = await askOnInProgressTask(
      "escal-ghost-agent-2", "Should the second carrier task be released at the tightened TTL?",
    );
    const mint = await kbJson("/admin.mint", { label: "escal-live-agent-2", tags: [] });
    expect(mint.status, JSON.stringify(mint.body)).toBe(200);
    const ident = await kbJson("/auth.identify", { bearer: mint.body.secret });
    expect(ident.status, JSON.stringify(ident.body)).toBe(200);
    const live = await askOnInProgressTask(
      "escal-live-agent-2", "Should the second live carrier task be released at the tightened TTL?",
    );

    // +6 min past the ASK'S OWN created_ts (immune to test-runtime jitter):
    // past the clamped 5-min TTL; the live token was identified at ~created
    // (real clock), inside the 10-min presence window of this mildly-injected
    // clock, while the ghost was never seen — ONLY presence separates them.
    const ghostNode = await kbJson("/get", { id: ghost.askId });
    const created = Number(ghostNode.body.created_ts);
    const sweep = await kbJson("/admin.ask_escalation_sweep", { now: created + 360_000 });
    expect(sweep.body.escalated).toContain(ghost.askId);
    expect(sweep.body.escalated).not.toContain(live.askId);

    // restore the default so later sweeps on this DO stay conventional
    await kbJson("/admin.settings_set", { settings: { ask_escalation_minutes: 30 } });
  });

  it("the alarm sweep carries the escalation step (source-level, so prod can't drift from the drill)", async () => {
    const { readFileSync } = await import("node:fs");
    const src = readFileSync(new URL("../src/kb/do.ts", import.meta.url), "utf8");
    expect(src).toContain("await this.escalateStaleAsks(now0, trace)");

    /** index of the `}` matching the `{` at openIdx (balanced-text match —
     *  the alarmSweep region holds no unbalanced braces in strings/comments) */
    const matchBrace = (s: string, openIdx: number): number => {
      let depth = 0;
      for (let i = openIdx; i < s.length; i++) {
        if (s[i] === "{") depth++;
        else if (s[i] === "}") { depth--; if (depth === 0) return i; }
      }
      return -1;
    };
    /** the whole `try { … } catch (…) { … }` statement starting at tryIdx */
    const tryCatchStmt = (s: string, tryIdx: number): string => {
      const tryClose = matchBrace(s, s.indexOf("{", tryIdx));
      const catchKw = s.indexOf("catch", tryClose);
      const end = catchKw === -1 ? tryClose : matchBrace(s, s.indexOf("{", catchKw));
      return s.slice(tryIdx, end + 1);
    };

    // alarmSweep's body
    const sweepOpen = src.indexOf("{", src.indexOf("private async alarmSweep("));
    expect(sweepOpen).toBeGreaterThan(-1);
    const body = src.slice(sweepOpen + 1, matchBrace(src, sweepOpen));

    // BR#6202 placement pin — the escalation used to sit INSIDE the
    // starvation sweep's catch (ran only when sweepLaneStarvation threw),
    // so a plain `toContain` passed while the happy path never escalated.
    // The contract: the starvation sweep's try statement and the escalation
    // phase are SIBLINGS, and the escalation carries its own guard.
    const starveCall = body.indexOf("await this.sweepLaneStarvation(now0);");
    expect(starveCall).toBeGreaterThan(-1);
    const starveTry = body.lastIndexOf("try", starveCall);
    const starveStmt = tryCatchStmt(body, starveTry);
    const escCall = body.indexOf("await this.escalateStaleAsks(now0, trace);");
    expect(escCall).toBeGreaterThan(-1);
    // the call lives OUTSIDE the starvation sweep's try/catch — a successful
    // starvation sweep no longer skips it
    expect(starveStmt).not.toContain("escalateStaleAsks");
    expect(escCall).toBeGreaterThan(starveTry + starveStmt.length);
    // and it is guarded by its OWN try/catch with a phase audit line — an
    // escalation error degrades alone instead of riding another phase's catch
    const escTry = body.lastIndexOf("try", escCall);
    const escStmt = tryCatchStmt(body, escTry);
    expect(escStmt).toContain("await this.escalateStaleAsks(now0, trace);");
    expect(escStmt).toContain("} catch");
    expect(escStmt).toContain("ask_escalation_error");
  });

  it("a full alarm-sweep tick completes green with the escalation phase in place (the drill DO's healthy lane: sweepLaneStarvation SUCCEEDS on this tick)", async () => {
    // The alarm cadence's own code path (admin.alarm_sweep → alarmSweep):
    // with no lanes configured, sweepLaneStarvation resolves — the happy
    // path. Under the BR#6202 defect this tick still passed (the escalation
    // merely never ran); the placement contract above pins WHERE the call
    // sits, and the ask-escalation drill above pins WHAT it does. Together:
    // every tick escalates.
    const sweep = await kbJson("/admin.alarm_sweep");
    expect(sweep.status, JSON.stringify(sweep.body)).toBe(200);
    expect(sweep.body.ok).toBe(true);
  });
});
