import { Miniflare } from "miniflare";
import { existsSync, realpathSync } from "node:fs";
import { afterAll, beforeAll, describe, expect, it } from "vitest";

/**
 * BR#10510 — the bounded, machinery-owned ghost-lane retirement adapter
 * (`lane.retire_ghost`), and its application grammar.
 *
 * A ghost lane is a standing merge-train lane card whose GitHub repo cannot
 * exist (owner AND repo both 404 — the BR#5324 misparse class). Lane cards
 * are infrastructure (close-protected, BR#4977/BR#5061/BR#5151): the batch
 * path structurally refuses them, and agents have no supersede edge. The
 * adapter is the ONE sanctioned machinery close, and every precondition is
 * re-verified server-side at apply time, fail-closed:
 *
 *   (a) ghost lane + bound answered SUPERSEDE GO → machinery supersedes with
 *       full provenance (batch_auth ask receipt + ghost_retirement evidence),
 *       consuming the expired park timer atomically — and the same ask
 *       applied twice is the same result (consume-once idempotency);
 *   (b) a non-lane target is refused — the adapter retires ONLY lane cards;
 *   (c) a live repo (probe resolves) is refused;
 *   (d) an ask bound to another card is refused;
 *   (e) a superseded ask is refused;
 *   (f) a refusal-verb (KEEP) answer and batch-scoped SUPERSEDE grammar are
 *       refused — recorded authority only, never a generic ask consumption;
 *   (g) a stale (>10 min) gh probe is refused — the hub holds no VCS
 *       credentials (BR#3507); the executor's probe must be first-hand fresh.
 */

let mf: Miniflare;
let stub: any;

async function call(op: string, body: object = {}) {
  const response = await stub.fetch(`https://kb/${op}`, { method: "POST", headers: { "content-type": "application/json", "x-kb-admin": "1" }, body: JSON.stringify(body) });
  return { status: response.status, body: await response.json() as any };
}

beforeAll(async () => {
  const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
  if (!existsSync(bundle)) throw new Error("bundle missing — run: npx wrangler deploy --dry-run --outdir ../../.kb-bundle (before vitest)");
  mf = new Miniflare({ workers: [{ name: "main", scriptPath: bundle, modulesRoot: bundle.slice(0, bundle.lastIndexOf("/")), modules: true, compatibilityDate: "2025-09-06", durableObjects: { KB: { className: "KnowledgeHub", useSQLite: true } } }] });
  const ns = await mf.getDurableObjectNamespace("KB");
  stub = await ns.get(ns.idFromName("br10510-lane-retire-ghost"));
  await call("orient", { actor: "test" });
});

afterAll(async () => { await mf?.dispose(); });

const GHOST_REPO = "tb-pulse/BR";

/** A standing lane card for repo@base. Hand-minted (mirroring how the
 *  BR#5324 misparse class actually reached the board — pre-validator): the
 *  ghost repos are the "impossible" keys laneEnsure now refuses (BR#5329). */
const makeLane = async (repo: string, base = "main") => {
  const key = `${repo}@${base}`;
  const r = await call("create", {
    type: "task",
    title: `Merge lane: ${repo}@${base}`,
    qualified: true,
    body_md: `Drill lane card (BR#10510 fixture) — standing merge-train automation card for ${key}.`,
    meta: { lane: { repo, base, required_workflows: ["Test"], ci_typical_minutes: 10, key }, lease: null, currently: null, stop: null },
    tags: ["merge-train", "infrastructure"],
  });
  expect(r.status, JSON.stringify(r.body)).toBe(200);
  const id = String(r.body.id);
  const park = await call("transition", { id, to: "blocked", actor: "gw-drill", note: "merge-train: awaiting an available gateway", merge_train: true, unblock_condition: "the train advances this card — run bridge train on a gateway (doctor-gated)" });
  expect(park.status, JSON.stringify(park.body)).toBe(200);
  const lane = (await call("get", { id })).body;
  expect(lane.status).toBe("blocked");
  expect(lane.meta?.lane?.repo).toBe(repo);
  return id;
};

/** A human_decision ask bound to the lane card, mirroring the recorded
 *  BR#6826 grammar (verb-first SUPERSEDE choice + KEEP choice, decision
 *  bound to the lane). */
const makeRetireAsk = async (laneId: string, artefactId = laneId, supersedeLabel?: string) => {
  const label = supersedeLabel ?? `SUPERSEDE (Recommended) — retire ghost lane ${laneId} now (drill GO on record)`;
  const r = await call("ask.create", {
    route: { kind: "human_decision" },
    to: "human",
    question: `Shall this click supersede ghost merge lane ${laneId} (repo 404 drill)?`,
    reason: "Lane cards are close-protected; only the human click or the sanctioned machinery pen may close.",
    details: "Drill: standing merge-lane card for a repo that 404s on GitHub; the machinery drop executes only on the recorded SUPERSEDE answer bound to this exact card.",
    options: [label, "KEEP — leave the lane parked"],
    artefact_id: artefactId,
    decision: {
      kind: "authority", task_id: artefactId,
      context: "ghost-lane retirement drill (BR#10510)",
      why_human: "Infrastructure-close-protection reserves lane-card close for the human click or the sanctioned machinery adapter.",
      choices: [
        { label, executor: "bridge", consequence: "Hub machinery retires the lane card with full ask + probe provenance.", action: "resume" },
        { label: "KEEP — leave the lane parked", executor: "human", consequence: "The card stays parked; nothing executes.", action: "hold" },
      ],
    },
  });
  expect(r.status, JSON.stringify(r.body)).toBe(200);
  return { askId: String(r.body.id), label };
};

const answerByHuman = async (askId: string, label: string) => {
  const r = await call("ask.answer", { id: askId, answer: label, actor: "web:rayh" });
  expect(r.status, JSON.stringify(r.body)).toBe(200);
  return r;
};

/** Mirror the live watchdog re-park: blocked with an EXPIRED time timer
 *  (the BR#5733 park shape the adapter replaces). Skips when the card is
 *  already parked. */
const reParkExpired = async (id: string) => {
  const cur = (await call("get", { id })).body;
  if (cur.status !== "blocked") {
    const rp = await call("transition", { id, to: "blocked", actor: "gw-drill", note: "watchdog re-park drill — expired timer", merge_train: true, unblock_condition: "timer drill", await_event: { event: "time", until_ts: Date.now() - 60_000 } });
    expect(rp.status, JSON.stringify(rp.body)).toBe(200);
  }
  expect((await call("get", { id })).body.status).toBe("blocked");
};

const ghostProbe = () => ({ repos_status: 404, users_status: 404, observed_at: Date.now(), receipt: "gh api repos/tb-pulse/BR → 404; gh api users/tb-pulse → 404 (drill)" });

const retire = (laneId: string, askId: string, probe: any) =>
  call("lane.retire_ghost", { id: laneId, ask_id: askId, probe, actor: "gw-drill", session: "br10510-drill" });

/** Typed gate refusal: 4xx carrying the [rule: ghost-lane-*] tag (BR#4390). */
const expectRefusal = async (r: { status: number; body: any }, rule: string) => {
  expect(r.status, JSON.stringify(r.body)).toBeGreaterThanOrEqual(400);
  expect(String(r.body?.error ?? "")).toContain(`[rule: ${rule}]`);
};

describe("BR#10510 — lane.retire_ghost: the bounded machinery ghost-lane close", () => {
  it("(a) ghost lane + bound answered SUPERSEDE GO → machinery supersedes with provenance; consume-once idempotent", async () => {
    const lane = await makeLane(GHOST_REPO);
    const { askId, label } = await makeRetireAsk(lane);
    await answerByHuman(askId, label);
    await reParkExpired(lane); // the live BR#5733 shape: expired time timer
    await reParkExpired(lane);

    const r = await retire(lane, askId, ghostProbe());
    expect(r.status, JSON.stringify(r.body)).toBe(200);
    expect(r.body.status).toBe("superseded");
    expect(r.body.batch_auth?.ask).toBe(askId);
    expect(r.body.batch_auth?.answered_by).toBe("web:rayh");
    expect(r.body.ghost_retirement?.probe?.repos_status).toBe(404);
    expect(r.body.ghost_retirement?.derived_queue_len).toBe(0);

    const card = (await call("get", { id: lane })).body;
    expect(card.status).toBe("superseded");
    expect(card.meta?.batch_auth?.ask).toBe(askId);
    expect(card.meta?.ghost_retirement?.ask).toBe(askId);
    expect(card.meta?.ghost_retirement?.probe?.users_status).toBe(404);
    expect(String(card.meta?.superseded_reason ?? "")).toContain("Ghost-lane retirement");
    expect(card.meta?.blocked).toBeUndefined(); // the expired timer was consumed, not re-parked

    // consume-once idempotency: the same ask re-applied is the same result
    const again = await retire(lane, askId, ghostProbe());
    expect(again.status).toBe(200);
    expect(again.body.status).toBe("superseded");
    expect(again.body.batch_auth?.ask).toBe(askId);
    // a DIFFERENT ask cannot re-retire the terminal card
    const { askId: ask2 } = await makeRetireAsk(lane);
    await answerByHuman(ask2, `SUPERSEDE (Recommended) — retire ghost lane ${lane} now (second GO drill)`);
    await expectRefusal(await retire(lane, ask2, ghostProbe()), "ghost-lane-target-not-parked");
  });

  it("(b) non-lane target refused — the adapter retires ONLY lane cards", async () => {
    const task = (await call("create", { type: "task", title: "plain blocked task — not a lane", qualified: true })).body.id;
    await call("transition", { id: task, to: "in_progress", actor: "gw-drill" });
    await call("transition", { id: task, to: "blocked", actor: "gw-drill", note: "parked drill", await_event: { event: "time", until_ts: Date.now() - 1000 } });
    const { askId, label } = await makeRetireAsk(task);
    await answerByHuman(askId, label);
    await expectRefusal(await retire(task, askId, ghostProbe()), "ghost-lane-target");
  });

  it("(c) live repo refused — a resolving probe is not a ghost", async () => {
    const lane = await makeLane("state-vector/bridge");
    const { askId, label } = await makeRetireAsk(lane);
    await answerByHuman(askId, label);
    await reParkExpired(lane);
    await expectRefusal(await retire(lane, askId, { repos_status: 200, users_status: 200, observed_at: Date.now() }), "ghost-lane-probe");
    await expectRefusal(await retire(lane, askId, { repos_status: 404, users_status: 200, observed_at: Date.now() }), "ghost-lane-probe");
  });

  it("(d) mis-bound ask refused — authority only from an ask bound to the exact card", async () => {
    const lane = await makeLane(GHOST_REPO, "develop");
    const other = (await call("create", { type: "task", title: "unrelated drill card the ask is bound to", qualified: true })).body.id;
    const { askId, label } = await makeRetireAsk(lane, other); // bound to OTHER
    await answerByHuman(askId, label);
    await reParkExpired(lane);
    await expectRefusal(await retire(lane, askId, ghostProbe()), "ghost-lane-ask-binding");
  });

  it("(e) superseded ask refused — a superseded ask is not recorded authority", async () => {
    const lane = await makeLane("4365/BR"); // unique key: DO state is shared across this file's tests
    const { askId } = await makeRetireAsk(lane);
    const sup = await call("transition", { id: askId, to: "superseded", actor: "gw-drill", note: "ADR drill — replaced ask" });
    expect(sup.status, JSON.stringify(sup.body)).toBe(200);
    await reParkExpired(lane);
    await expectRefusal(await retire(lane, askId, ghostProbe()), "ghost-lane-ask-superseded");
  });

  it("(f) refusal-verb answer and batch-grammar answer refused — never a generic ask consumption", async () => {
    const lane = await makeLane(GHOST_REPO, "release");
    const keep = await makeRetireAsk(lane, lane, `SUPERSEDE (Recommended) — retire ghost lane ${lane} now`);
    await answerByHuman(keep.askId, "KEEP — leave the lane parked");
    await reParkExpired(lane);
    await expectRefusal(await retire(lane, keep.askId, ghostProbe()), "ghost-lane-ask-refused");

    const lane2 = await makeLane("5563/BR");
    const batch = await makeRetireAsk(lane2, lane2, "SUPERSEDE all 6 ghost lanes in the census");
    await answerByHuman(batch.askId, "SUPERSEDE all 6 ghost lanes in the census");
    await reParkExpired(lane2);
    await expectRefusal(await retire(lane2, batch.askId, ghostProbe()), "ghost-lane-ask-grammar");
  });

  it("(g) stale gh probe refused — the probe must be first-hand fresh at apply time", async () => {
    const lane = await makeLane("5022/BR");
    const { askId, label } = await makeRetireAsk(lane);
    await answerByHuman(askId, label);
    await reParkExpired(lane);
    await expectRefusal(await retire(lane, askId, { repos_status: 404, users_status: 404, observed_at: Date.now() - 11 * 60_000 }), "ghost-lane-probe");
    await expectRefusal(await retire(lane, askId, undefined), "ghost-lane-probe");
  });
});
