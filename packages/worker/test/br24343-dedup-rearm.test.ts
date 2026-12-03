import { Miniflare } from "miniflare";
import { existsSync, realpathSync } from "node:fs";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { decisionFixture } from "./ask-fixture";

/**
 * BR#24343 — the BR#3668 stale-true dedup must RE-ARM when the referenced
 * spawn closed terminal without moving the parent (the satisfied-wait
 * ledger gap: BR#22079 / BR#21136 / BR#18336).
 *
 * Real DO drill against the bundled worker (the closure-sweep harness
 * shape). Each instance replay parks a card on a machine atom that reads
 * TRUE, closes the park-time round, lets the sweep spawn a receipts-block
 * duty, closes THAT duty done with findings only (the BR#22958 design —
 * the parent is never moved), and re-sweeps past the flood window. Before
 * BR#24343 the receipt-identical dedup suppressed every later spawn ("no
 * changed receipt since last fire") and the already-true atom sat inert
 * forever — the typed wait still owned the exit, so no interactive claim
 * could take the card either. After it a fresh duty fires. The three live
 * instances are the fixture, distinguished by the hold that keeps the
 * consumed-wait auto-resume refused:
 *   BR#22079 — an open bound human-decision ask (awaiting_ask, "Resume now" unapplied);
 *   BR#21136 — the merge train owns the exit (merge_train queued) on a
 *              pr_merged atom the provenance ledger stamps merged;
 *   BR#18336 — the operator gate (a human clears the gate; the live card's
 *              stale cancelled bound ask hold is the same human-owned class).
 * The LIVE-spawn dedup (an open child) and the BR#2893 spawner cap (3
 * rounds ever) bound the re-armed churn, and both are asserted.
 */

let mf: Miniflare;
const t0 = Date.now();
let clock = t0;
const tick = (min: number) => (clock += min * 60_000);

async function kbJson(path: string, body?: unknown): Promise<{ status: number; body: any }> {
  const kb = (globalThis as any).__kb as (p: string, i?: RequestInit) => Promise<Response>;
  const r = await kb(path, {
    method: body === undefined ? "GET" : "POST",
    headers: { "content-type": "application/json", "x-kb-admin": "1" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  return { status: r.status, body: await r.json().catch(() => ({})) };
}

const taskById = async (id: string) => (await kbJson("/get", { id })).body;

const unblockDuties = async () =>
  ((await kbJson("/list", { type: "task", limit: 300 })).body?.artefacts ?? []).filter((a: any) =>
    typeof a.title === "string" && a.title.startsWith("Unblock: "));

const openRounds = (prefix: string) =>
  unblockDuties().then((xs: any[]) => xs.filter((x) => x.title.startsWith(prefix) && ["todo", "in_progress", "blocked"].includes(x.status)));

const sweepDuties = (prefix: string) =>
  unblockDuties().then((xs: any[]) => xs.filter((x) => x.title.startsWith(prefix) && String(x.body_md).includes("MACHINE PROXY")));

async function block(id: string, actor: string, condition: string, reason: string) {
  return kbJson("/transition", { id, to: "blocked", actor, session: actor, note: reason, unblock_condition: condition });
}

async function patchMeta(id: string, meta: Record<string, unknown>): Promise<void> {
  const r = await kbJson("/update", { id, meta });
  expect(r.status, `patchMeta ${id}: ${JSON.stringify(r.body)}`).toBe(200);
}

async function newCard(title: string, session: string): Promise<string> {
  const c = await kbJson("/create", { type: "task", title, qualified: true, session });
  expect(c.status, JSON.stringify(c.body)).toBe(200);
  const id = String(c.body.id);
  const p = await kbJson("/transition", { id, to: "in_progress", actor: session, session });
  expect(p.status, `in_progress ${id}: ${JSON.stringify(p.body)}`).toBe(200);
  return id;
}

/** An analysis-role card closes done on its own typed result — the S1
 *  specimen's shape (a plain task would hit the done-unreviewed gate). */
async function newCardAnalysis(title: string, session: string): Promise<string> {
  const c = await kbJson("/create", { type: "task", title, roles: ["analysis"], qualified: true, session });
  expect(c.status, JSON.stringify(c.body)).toBe(200);
  const id = String(c.body.id);
  const p = await kbJson("/transition", { id, to: "in_progress", actor: session, session });
  expect(p.status, `in_progress ${id}: ${JSON.stringify(p.body)}`).toBe(200);
  return id;
}

/** Close a duty done with findings only — the parent is NOT moved (the
 *  BR#22958 design whose interaction with the BR#3668 dedup stranded the
 *  three instance cards). */
async function closeDone(dutyId: string, actor: string, outcome: string): Promise<void> {
  const c = await kbJson("/transition", { id: dutyId, to: "in_progress", actor, session: actor });
  expect(c.status, `claim ${dutyId}: ${JSON.stringify(c.body)}`).toBe(200);
  const d = await kbJson("/transition", {
    id: dutyId, to: "done", actor,
    execution_result: { outcome, receipts: [dutyId] },
    note: `${outcome} — findings only; the parent is NOT moved (BR#22958 design)`,
  });
  expect(d.status, `done ${dutyId}: ${JSON.stringify(d.body)}`).toBe(200);
}

const sweep = async (): Promise<number> => {
  const now = tick(70); // > flood (60m) and > sweep pacing (15m) each call
  const s = await kbJson("/admin.unblock_proxy_sweep", { now });
  expect(s.status, JSON.stringify(s.body)).toBeLessThan(500);
  expect(s.body.error).toBeUndefined();
  return now;
};

/** The defect replay. `condition` parks the card on an atom that evaluates
 *  TRUE on every sweep; `refuse` stamps the hold that keeps the
 *  consumed-wait auto-resume refused (the live instance's hold). */
async function replayDefect(opts: {
  label: string;
  session: string;
  condition: (cardId: string) => Promise<string>;
  refuse: (cardId: string) => Promise<void>;
  findings: string;
}): Promise<void> {
  const prefix = `Unblock: IMPL: ${opts.label}`;
  const card = await newCard(`IMPL: ${opts.label}`, opts.session);
  const cond = await opts.condition(card);
  const park = await block(card, opts.session, cond, "parked on a satisfied atom (drill)");
  expect(park.status, JSON.stringify(park.body)).toBe(200);

  // close the park-time round so the ≤1-open-child cap cannot mask the sweep
  const parkRound = (await openRounds(prefix)).find((x: any) => !String(x.body_md).includes("MACHINE PROXY"));
  expect(parkRound, "the park-time unblock round must exist").toBeTruthy();
  await closeDone(parkRound.id, `${opts.session}-u0`, "checked first-hand — findings recorded");

  // the live hold that refuses the consumed-wait auto-resume
  await opts.refuse(card);
  expect((await taskById(card)).status).toBe("blocked");

  // sweep 1 — the sweep-spawned duty (the receipts block) fires
  await sweep();
  const d1s = await sweepDuties(prefix);
  expect(d1s.length, "the first sweep spawn must fire").toBe(1);
  expect((await taskById(card)).meta.proxy_check.spawned).toBe(d1s[0].id);

  // close it done with findings only — the parent is NOT moved
  await closeDone(d1s[0].id, `${opts.session}-u1`, opts.findings);
  expect((await taskById(card)).status).toBe("blocked");

  // sweep 2 — THE DEFECT SHAPE: true atom + done duty + no parent transition.
  // Before BR#24343 the receipt-identical dedup suppressed this forever
  // ("receipt-identical to the BR#N spawn"); the re-arm must spawn fresh.
  await sweep();
  const d2s = await sweepDuties(prefix);
  expect(d2s.length, "the dedup must RE-ARM — a fresh spawn fires").toBe(2);
  const d2 = d2s.find((x: any) => x.id !== d1s[0].id);
  const check = (await taskById(card)).meta.proxy_check;
  expect(check.spawned).toBe(d2.id);
  expect(check.spawn_skipped, "no dedup suppression may stand").toBeUndefined();

  // sweep 3 — the LIVE-spawn dedup is preserved: duty#2 is still open
  await sweep();
  expect((await sweepDuties(prefix)).length).toBe(2);
  expect(String((await taskById(card)).meta.proxy_check.spawn_skipped ?? "")).toContain("existing unblock child");

  // close duty#2 with findings only; sweep 4 — the churn is bounded by the
  // BR#2893 spawner cap (3 unblock rounds ever): the first cap hit takes the
  // BR#16864 per-satisfaction-epoch re-arm (ONE fresh round), then the cap
  // suppresses with the escalation stamped on the human ledger
  await closeDone(d2.id, `${opts.session}-u2`, opts.findings);
  await sweep();
  const d3s = await sweepDuties(prefix);
  expect(d3s.length, "the first cap hit re-arms exactly one fresh round (BR#16864)").toBe(3);
  const d3 = d3s.find((x: any) => x.id !== d1s[0].id && x.id !== d2.id);
  expect((await taskById(card)).meta.proxy_check.spawned).toBe(d3.id);
  await closeDone(d3.id, `${opts.session}-u3`, opts.findings);
  await sweep();
  expect((await sweepDuties(prefix)).length).toBe(3);
  const meta = (await taskById(card)).meta;
  expect(meta.unblock_escalated, "the cap escalation must stand").toBeTruthy();
  expect(String(meta.escalate?.reason ?? "")).toContain("cap 3");
  // the card never moved: a satisfied atom alone must not consume the hold
  expect((await taskById(card)).status).toBe("blocked");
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
      compatibilityDate: "2025-09-06",
      bindings: { GH_TOKEN: "test-token" },
      durableObjects: {
        HUB: { className: "FlowsHub", useSQLite: true },
        KB: { className: "KnowledgeHub", useSQLite: true },
      },
    }],
  });
  const ns = await mf.getDurableObjectNamespace("KB");
  const stub: any = await ns.get(ns.idFromName("global"));
  (globalThis as any).__kb = (path: string, init?: RequestInit) => stub.fetch(`https://kb${path}`, init);
  await kbJson("/orient", {});
});

afterAll(async () => {
  await mf?.dispose();
});

describe("BR#24343 — the stale-true dedup re-arms when the referenced spawn closed without moving the parent", () => {
  it("BR#22079 shape: born-true atom + done sweep duty + open bound human-decision ask ⇒ a fresh spawn fires", async () => {
    await replayDefect({
      label: "br24343 held ask (BR#22079 shape)",
      session: "drill-b24343a",
      condition: async (cardId) => {
        // the born-true target: done BEFORE the park — the atom reads true on every sweep
        const target = await newCardAnalysis("Canonical: br24343a satisfied target", "drill-b24343a-target");
        const d = await kbJson("/transition", {
          id: target, to: "done", actor: "drill-b24343a-target",
          execution_result: { outcome: "satisfied before the park", receipts: [target] }, note: "born-true specimen",
        });
        expect(d.status, JSON.stringify(d.body)).toBe(200);
        return `Machine proxy: ${target} done. Then a fresh session closes the leg.`;
      },
      refuse: async (cardId) => {
        // BR#24344's shape: an OPEN human-decision ask is bound to the card
        const ask = await kbJson("/ask.create", {
          to: "human",
          question: "Resume the satisfied-wait card now?",
          reason: "drill — the human leg owns the exit",
          details: "BR#22079 shape: the atom reads true, the previous unblock duty closed done with findings, and the bound human ask is unanswered.",
          options: ["(Recommended) Resume now", "Keep holding"],
          artefact_id: null,
          decision: decisionFixture(cardId, ["(Recommended) Resume now", "Keep holding"]),
        });
        expect(ask.status, JSON.stringify(ask.body)).toBe(200);
        await patchMeta(cardId, { awaiting_ask: { ask_id: String(ask.body.id) } });
      },
      findings: "the atom is true; the bound human ask still owns the exit",
    });
  });

  it("BR#21136 shape: pr_merged the provenance ledger stamps merged + the queued train owns the exit ⇒ a fresh spawn fires", async () => {
    // BR#25054: managed fixture repo — the hub-side train.event merged stamp
    // is fail-closed to unmanaged repos now (the 2026-12-03 drizzle leak was
    // exactly a foreign-repo stamp); this drill pins the dedup re-arm on
    // merged provenance, not repo authority.
    const REPO = "state-vector/hono-drill";
    const N = 5063;
    // the ledger fact the hub owns (BR#3620): train.event merged stamps provenance
    const lane = await kbJson("/train.lane", { repo: REPO, base: "main", actor: "drill", spec: { required_workflows: ["Test"] } });
    expect(lane.status, JSON.stringify(lane.body)).toBeLessThan(500);
    const lease = await kbJson("/train.lease", { repo: REPO, base: "main", action: "acquire" });
    expect(lease.status, JSON.stringify(lease.body)).toBe(200);
    const ev = await kbJson("/train.event", {
      repo: REPO, base: "main", kind: "merged", pr: N,
      merge_sha: "b24343c0ffee853682ff0e5b9e361c0ce7edd5", head_sha: "f180fc0f7aa8",
      signer: "drill-signer",
    });
    expect(ev.status, `train.event failed: ${JSON.stringify(ev.body)}`).toBe(200);
    await kbJson("/train.lease", { repo: REPO, base: "main", action: "release" });

    await replayDefect({
      label: "br24343 queued train (BR#21136 shape)",
      session: "drill-b24343b",
      condition: async () =>
        `Machine proxy: PR https://github.com/${REPO}/pull/${N} mergeCommit non-null (state=MERGED). Then a fresh session closes it done.`,
      refuse: async (cardId) => {
        // the merge train owns the exit (the liveExecutor guard reads merge_train.state)
        await patchMeta(cardId, { merge_train: { state: "queued" } });
      },
      findings: "the PR is merged per the provenance ledger; the train still owns the exit",
    });
  });

  it("BR#18336 shape: born-true atom + done sweep duty + the operator gate (a human clears it) ⇒ a fresh spawn fires", async () => {
    await replayDefect({
      label: "br24343 interactive hold (BR#18336 shape)",
      session: "drill-b24343c",
      condition: async () => {
        const target = await newCardAnalysis("Canonical: br24343c satisfied target", "drill-b24343c-target");
        const d = await kbJson("/transition", {
          id: target, to: "done", actor: "drill-b24343c-target",
          execution_result: { outcome: "satisfied before the park", receipts: [target] }, note: "born-true specimen",
        });
        expect(d.status, JSON.stringify(d.body)).toBe(200);
        return `Machine proxy: ${target} done. Then a fresh session closes the leg.`;
      },
      refuse: async (cardId) => {
        // the BR#18336 hold class: the exit is operator-gated — a human clears
        // the gate; interactive_execution itself is lifecycle-owned metadata
        // (executionMutationGuard) and cannot be caller-stamped
        await patchMeta(cardId, { operator_gated: true });
      },
      findings: "the atom is true; the operator gate still owns the exit",
    });
  });
});
