// THE task lifecycle law — one table, one total executor. Every transition
// rule lives here as a declarative row; do.ts persists and executes the
// effects but never invents legality. Adding a rule = adding a row (+ its
// guard test); the matrix suite then covers it mechanically.
//
// Layering: core.ts LIFECYCLES owns the per-type edge shape (which statuses
// may follow which); this module owns the ROLE + INTENT law layered on top —
// who may move what, carrying what evidence. Verdict duties (role:review,
// role:unblock) are done-only terminals: blocked/in_review are not in their
// alphabet (the only carve-out is an ask-gate, which auto-resumes on answer).
//
// Contract (BR#2419 item 2): decide() is TOTAL and PURE — it returns
// Applied(effects) | Rejection{code, rule, message}. Effects (spawn, escalate,
// supersede cascades) are DECIDED here and EXECUTED by do.ts. No legality and
// no spawn/escalate decision lives outside this file.
import { parseTags, validateTransition, releaseHold, trainPrLeg } from "./core";
import { mergeCompletesTask, ExecutionResultSchema, dutyOutcome } from "@bridge/contracts";
import { ownsInteractiveClaim } from "./execution-work";
import { parseCloseLegs, parseClosureReceipt, doneWhenSection, legLabel, RECEIPT_CONTRACT, parseForceClose, FORCE_CLOSE_DOC, validateAwaitEvent, parseProxyCondition, awaitEventFromAtoms, describeAwaitEvent, isSelfAwait, AWAIT_GRAMMAR_DOC, type CloseLeg } from "./closure";

export type Role = "impl" | "analysis" | "review" | "unblock" | "human" | "plain";

/** A task's lane from its roles column (bare names, JSON array). Tags never
 *  carry roles — they are inert user labels (decision BR#2983). */
export function effectiveRole(roles: string[]): Role {
  if (roles.includes("review")) return "review";
  if (roles.includes("unblock")) return "unblock";
  if (roles.includes("analysis")) return "analysis";
  if (roles.includes("impl")) return "impl";
  if (roles.includes("human")) return "human";
  return "plain";
}

export const VERDICT_ROLES: Role[] = ["review", "unblock"];

// BR#6432: exported for the batch-auth application leg in do.ts — the same
// human-principal test the answer dispatch's authority rests on.
const HUMAN_ACTOR = /^(web:|human:)/;
export { HUMAN_ACTOR };
// system actors (watchdog, churn-guard, separation) act ON claims — releases
// they perform are the machinery working, not agents dumping each other's work.
// Exported for the BR#5807 meta-integrity guard (do.ts update): the same
// human/machinery authority that protects lane cards from closing protects
// their lane-config meta keys from meta_delete.
export const OWNER_RELEASE_EXEMPT = /^(web:|human:|system:)/;

export interface RuleInput {
  id: string;
  type: string;
  status: string;
  to: string;
  roles: string[];
  tags: string[];
  meta: any;
  actor: string;
  body: any;
  owner?: string; // current claim holder — release-ownership rule reads it
  now?: number; // executor clock (injected; keeps decide() pure/testable)
}

/** Lazy, memoization-friendly accessors — do.ts backs these with SQL; guards
 *  only touch what they need so cheap transitions stay cheap. */
export interface RuleCtx {
  qualify(kind: "analysis" | "review"): { ok: boolean; via?: string } | Promise<{ ok: boolean; via?: string }>;
  unmetBars(): string[] | Promise<string[]>;
  session(): string | null | Promise<string | null>;
  evidence(id: string): { type: string; roles?: string[]; tags?: string[]; meta: any } | null | Promise<{ type: string; roles?: string[]; tags?: string[]; meta: any } | null>;
  parent(): { id: string; status?: string; meta: any } | null | Promise<{ id: string; status?: string; meta: any } | null>;
  openChildren(): number | Promise<number>;
  /** every OPEN child id (self-edges excluded — BR#3819: state that cannot
   *  exist is never read); the force-close grammar validates against it */
  openChildIds(): string[] | Promise<string[]>;
  /** the open children WITH their statuses (BR#5370: the done-open-children
   *  rejection names ids + statuses so attempt 1 points at the right
   *  action); same exclusions as openChildren */
  openChildDetails(): { id: string; status: string }[] | Promise<{ id: string; status: string }[]>;
  /** verify-of-verify / nesting-cap guard: the spawn-blocker reason or null */
  spawnGuard(): string | null | Promise<string | null>;
  /** newest OPEN role:review child (reuse candidate), or null */
  openVerifyChild(): { id: string } | null | Promise<{ id: string } | null>;
  /** BR#6518: the subject's stamped DETACHED verify round (meta.verify_round)
   *  while that duty is still an OPEN role:review task, or null — a detached
   *  duty has no child_of edge, so openVerifyChild cannot see it */
  openVerifyRound(): { id: string } | null | Promise<{ id: string } | null>;
  /** newest OPEN role:unblock child (cap ≤1 per parent), or null */
  openUnblockChild(): { id: string } | null | Promise<{ id: string } | null>;
  /** the task's own body_md (the Done-when section lives there) */
  cardBody(): string | Promise<string>;
  /** a CLOSED child task of this task that owns the given close leg (its
   *  title/body names the close and the issue) — BR#3361 terminal-leg ownership */
  closeLegChildClosed(leg: CloseLeg): boolean | Promise<boolean>;
  /** recent version-log rows (newest first) for the silent-churn fold */
  recentEvents(): { ts: number; actor: string; action: string; summary: string }[] | Promise<{ ts: number; actor: string; action: string; summary: string }[]>;
}

export type Guard = (i: RuleInput, c: RuleCtx) => string | null | Promise<string | null>;

export interface Rule {
  name: string;
  when: (i: RuleInput) => boolean;
  guard: Guard;
}

const role = (i: RuleInput) => effectiveRole(i.roles ?? []);
const isTask = (i: RuleInput) => i.type === "task";
const noteOf = (i: RuleInput) => String(i.body?.note ?? i.body?.resolution ?? i.body?.reason ?? "").trim();
const hasEvidenceLink = (s: string) =>
  /https?:\/\/\S+|(^|\s)PR[\s#:]/i.test(s) ||
  /(?:^|[\s(—–-])(?:commit|landed(?:\s+direct(?:ly)?\s+to\s+main)?(?:\s+on\s+main)?(?:\s+as)?|main\s+commit)[\s#:@=/]+[0-9a-f]{7,40}\b/i.test(s);
const hasReceipts = (s: string) => /https?:\/\/\S+|(^|\s)(PR|commit|merged|passed|unblocked|still blocked)\b/i.test(s);
/** BR#4295: the receipts shape hasReceipts accepts — one source of truth for
 *  the guard's rejection text (so an agent obeying it verbatim passes on the
 *  retry, never flails: each rejection is a breach event) and for every
 *  unblock-duty spawn template (do.ts), so future duties close first-try.
 *  Specimen BR#3735/BR#4291: the old message invited "the check you ran" and
 *  "the unblock verdict" — prose the matcher can never accept. */
export const RECEIPTS_DOC = "any URL, or one of the verdict tokens (PR / merged / passed / unblocked / still blocked)";

/** SQL rows carry meta as a JSON string; tests and callers may pass objects.
 *  Parse tolerantly either way — garbage parses as empty, never throws. */
export function metaOf(m: unknown): any {
  if (typeof m === "string") {
    try {
      return JSON.parse(m || "{}");
    } catch {
      return {};
    }
  }
  return m ?? {};
}

// Churn policy (server-side single source): a task released to the pool this
// many times without completing stops re-entering silently.
export const CHURN_REDIRECT_ATTEMPTS = 5; // impl/analysis: release redirects to blocked
export const CHURN_ESCALATE_ATTEMPTS = 3; // verdict roles: escalate to human (they may not block)

/** What the release path does with a task re-entering the pool. */
export type ChurnOutcome = "pass" | "escalate" | "redirect";

/**
 * The churn decision for one release, as a pure function so every host obeys
 * the same counter (BR#2404/BR#2420 — the silent-dispatch loop class: claim →
 * stall → watchdog release → re-claim, forever). Verdict duties
 * (role:review/role:unblock) may not block, so at CHURN_ESCALATE_ATTEMPTS they
 * escalate to a human instead of redirecting; everything else stops silently
 * re-entering at CHURN_REDIRECT_ATTEMPTS — the release becomes an honest
 * blocked record. Releasing an already-blocked task is a deliberate act and
 * never re-redirects.
 */
export function churnRelease(nextAttempts: number, verdictDuty: boolean, fromStatus: string): ChurnOutcome {
  if (verdictDuty && nextAttempts >= CHURN_ESCALATE_ATTEMPTS) return "escalate";
  if (nextAttempts >= CHURN_REDIRECT_ATTEMPTS && fromStatus !== "blocked") return "redirect";
  return "pass";
}

// Silent-churn policy: zero-output watchdog stall cycles, folded server-side
// from the version log (a stall with NO interleaved agent output is one
// cycle). Escalation must trip at ≤5 cycles per BR#2419 — no runner counter,
// no cross-host signature.
export const SILENT_ESCALATE_CYCLES = 3; // verdict duties
export const SILENT_REDIRECT_CYCLES = 5; // impl/analysis

/** BR#4248: the churn redirect parks on a typed COOLDOWN TIMER, not prose.
 *  The park's await_event ({event:"time"}) is the machine-readable exit the
 *  proxy sweep evaluates; on fire the unblock duty re-checks and releases
 *  (a proven-unblock release resets the attempt counter). 24h matches the
 *  gate-rejection reaper fuse (do.ts reapAbandoned idleLimit): both
 *  mechanisms promise the same thing — nobody will look at this for a day,
 *  then it comes back on its own. */

// Flood guard: a superseded unblock round still counts while fresh (<60m) and
// the exit condition is unchanged — the BR#909 class spawned one child per
// churn cycle (17 cards) because each cycle superseded the last.
export const UNBLOCK_FLOOD_MS = 60 * 60_000;

// ---------- effects: decided here, executed by do.ts ----------

/** Whether url parses as a shape the runner's scm registry can clone: a GitHub
 *  repo or PR reference, or a full .git clone URL. Anything else (truncated
 *  fragments, runs/issues pages of unknown repos, prose) is not a receipt the
 *  runner should clone. */
export function isClonableRepoRef(url: string): boolean {
  return /^https:\/\/github\.com\/[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+(?:\/(?:pull\/\d+|commit\/[0-9a-f]{7,40}))?\/?$/.test(url)
    || /^https?:\/\/\S+\.git$/.test(url);
}

/** The PR/repo receipt a spawned verify body may cite, extracted from the
 *  handoff note. The runner captures agent output at terminal width and
 *  hard-wraps mid-word, so the first URL in a note is routinely split across
 *  lines ("…/state-vector/super\npositional/pull/2343"); the old bare
 *  `https?://\S+` scrape stamped the truncated prefix
 *  (https://github.com/state-vector/super) into verify bodies and the runner
 *  cloned the ghost repo — dispatch skipped, task churned (BR#3845 ×11).
 *  Unwrap line breaks first, then accept only a clonable reference — else
 *  null (the verify body renders "see note": a repo-less dispatch, never a
 *  ghost clone). */
export function prFromNote(note: string): string | null {
  const flat = note.replace(/\r?\n/g, "");
  for (const m of flat.matchAll(/https?:\/\/\S+/g)) {
    const url = m[0].replace(/[.,;:!?)\]>'"]+$/, "");
    if (isClonableRepoRef(url)) return url;
  }
  return null;
}

/** The GitHub PR(s) a card covers — BR#5874: the verify-round supersede has to
 *  tell the parent's OWN verify duty from a disposition duty covering a
 *  DIFFERENT PR, and auto-spawned verify duties carry NO meta.pr stamp (the
 *  binding lives on the parent; the duty's PR surfaces in its body URL and
 *  title). Resolution order per card:
 *  1. meta.pr / meta.prs legs (repo+number — the authoritative binding),
 *  2. canonical github.com owner/repo/pull/N URLs in the body,
 *  3. "…slug PR #N" (or bare "PR #N") mentions in the title.
 *  Empty array = no PR signal anywhere on the card. */
export function prTargetsOf(row: { meta?: unknown; body_md?: unknown; title?: unknown } | null | undefined): { repo?: string; number: number }[] {
  if (!row) return [];
  const out: { repo?: string; number: number }[] = [];
  const push = (t: { repo?: string; number: number }) => {
    if (!Number.isInteger(t.number) || t.number <= 0) return;
    if (out.some((x) => x.number === t.number && (x.repo ?? undefined) === (t.repo ?? undefined))) return;
    out.push(t);
  };
  let m: any = {};
  try { m = typeof row.meta === "string" ? JSON.parse(row.meta) : (row.meta ?? {}); } catch { m = {}; }
  const bound = (leg: any) => {
    const repo = String(leg?.repo ?? "");
    return repo.includes("/") && Number.isInteger(Number(leg?.number)) ? { repo, number: Number(leg.number) } : null;
  };
  const direct = bound(m?.pr);
  if (direct) push(direct);
  if (Array.isArray(m?.prs)) for (const leg of m.prs) { const t = bound(leg); if (t) push(t); }
  if (out.length) return out; // a meta binding wins — body/title only for unbound duties
  const body = String(row.body_md ?? "");
  for (const u of body.matchAll(/github\.com\/([\w.-]+)\/([\w.-]+)\/pull\/(\d+)/g)) push({ repo: `${u[1]}/${u[2]}`, number: Number(u[3]) });
  if (out.length) return out;
  const title = String(row.title ?? "");
  for (const t of title.matchAll(/([\w.-]+)[/ ]PR #(\d+)/gi)) push({ repo: t[1], number: Number(t[2]) });
  if (!out.length) {
    const bare = title.match(/\bPR #(\d+)\b/i);
    if (bare) push({ number: Number(bare[1]) });
  }
  return out;
}

/** Do two PR targets denote the same pull request? Numbers must be equal;
 *  slugs compare case-insensitively, equal on the full slug OR the repo's
 *  local segment (a title may carry the bare slug — "superpositional PR
 *  #2329" vs the binding's "state-vector/superpositional"). A target with no
 *  slug (bare "PR #N" in a title) matches on the number alone — PR numbers
 *  are per-repo sequences, but a duty that names only a number under a parent
 *  whose world is one repo is best read as naming that repo's PR. */
export function prTargetMatch(a: { repo?: string; number: number } | null | undefined, b: { repo?: string; number: number } | null | undefined): boolean {
  if (!a || !b || a.number !== b.number) return false;
  if (!a.repo || !b.repo) return true;
  const la = a.repo.toLowerCase(), lb = b.repo.toLowerCase();
  return la === lb || la.split("/").pop() === lb.split("/").pop();
}

export type Effect =
  | { kind: "spawn_verify"; parent: string; pr: string | null; detached?: boolean; reroute?: string }
  | { kind: "reuse_verify"; parent: string; verify: string }
  | { kind: "skip_verify_spawn"; parent: string; reason: string }
  | { kind: "spawn_unblock"; parent: string; reason: string; exit_condition: string }
  | { kind: "skip_unblock_spawn"; parent: string; reason: string; flood?: boolean; reuse?: boolean }
  | { kind: "supersede_children"; parent: string; tag: "review" | "unblock" | "question"; keep_newest: boolean; cause: string }
  | { kind: "escalate"; attempts: number; silent_cycles: number; reason: string }
  | { kind: "interactive_handoff"; previous_attempt: unknown }
  | { kind: "release_redirect"; attempts: number; silent_cycles: number };

/** meta_patch: entries with value `undefined` DELETE the key (typed stamping). */
export interface Applied {
  ok: true;
  status: string; // final status to write — the churn redirect may override the requested edge
  owner_clear: boolean; // release semantics: drop the claim
  tags_add: string[];
  meta_patch: Record<string, unknown | undefined>;
  effects: Effect[];
}

export type RejectionCode = "illegal-edge" | "guard-failed";

export interface Rejection {
  ok: false;
  code: RejectionCode; // illegal-edge = not a lifecycle edge; guard-failed = a table row refused it
  rule: string; // "lifecycle" for illegal edges, else the table row's name
  message: string;
}

export type Verdict = Applied | Rejection;

// ---------- blocked-park law (BR#2893): the parking lot gets a clock ----------
//
// Blocked cards had no clock: the watchdog swept in_progress (silence) and
// in_review (stalled rounds) but blocked rows were swept by NOTHING, and the
// only legal releasers are the card's owner or a human — so a park whose
// owner is a dead runner label stayed parked forever. This classifier names
// each park: the two DEAD shapes (churn-guard boilerplate — a retry
// instruction stamped as a block; unresolvable ASK- refs — a wait that can
// never fire) drain automatically; true external gates (dated checkpoint,
// GitHub lane, red-main) are exempt and render under "awaiting external
// input"; everything else ages out past the blocked-staleness bar.

/** The churn guard's own unblock boilerplate (do.ts release_redirect path) —
 *  a retry instruction, not a blocker. Textually identical to the client
 *  mirror in ui-kit server/views.ts; change both together. */
export const CHURN_UNBLOCK_RX = /read the task history \(get_history\) and the last gate error/i;
export const CHURN_REASON_RX = /^churn guard:/i;

/** BR#22008 — typed churn-park recognition, the ONE authority. The churn
 *  guard's park is TYPED at birth (release_redirect below stamps
 *  await_event {event:"recovery_required", cause:"repeated_failure"}); the
 *  prose reason ("churn guard: …") is the human label, never the dispatch
 *  key. The string fallbacks are READ adapters for rows stamped before the
 *  typed event existed (event-less parks, and the intermediate time-event
 *  era) — they classify legacy rows only; every current writer stamps the
 *  typed event. The scattered `reason.startsWith("churn guard:")` tests
 *  (do.ts reclaim/recovery/stall paths) are deleted in favour of this
 *  predicate: they silently rotted when the birth stamp changed shape —
 *  exactly the free-text failure class BR#22008 closes. */
export function isChurnPark(meta: any): boolean {
  const b = meta?.blocked ?? {};
  const ev = (b.await_event ?? {}).event;
  if (ev === "recovery_required") return true;
  return String(b.reason ?? "").startsWith("churn guard:") && (ev === "time" || !ev);
}

/** ASK- references inside unblock conditions ("Ray answers ASK-xyz-abc"). */
// BR#4563: left word-boundary. Without it, a prose unblock_condition naming a
// task id ("…a FRESH verify session closes TASK-016 done…") yields the phantom
// ref "ASK-016" — the substring inside the id — every ask-liveness lookup
// misses, blockedParkVerdict misclassifies the park dead-ask, and the
// blocked-staleness drain re-attempts a machine release every sweep tick; the
// BR#4067 backstop refuses each attempt and the rejection stream piles up as
// breach cards (specimen TASK-016 / BR#4563). \b fails inside "TASK" (T|A are
// both word chars) and still matches real refs after whitespace, string start,
// "(" or "#".
export const ASK_REF_RX = /\bASK-[a-zA-Z0-9._-]+/g;

const PARK_DATE_RX = /\b(20\d{2})-(\d{2})-(\d{2})(?!\d)/g;
const PARK_GH_LANE_RX = /github\.com\/[\w.-]+\/[\w.-]+\/(issues|pull)\/\d+|\bGH#\d+\b/i;
const PARK_RED_MAIN_RX = /\bred\s+main\b|\bmain\s+is\s+red\b|\bstop-the-line\b|\buntil main (is )?green\b/i;

export type BlockedParkClass = "churn-park" | "dead-ask" | "external" | "plain";

/** Classify one parked blocked card. Pure — do.ts supplies the ask-liveness
 *  lookup, tests supply fixtures. Order matters: dead shapes win over
 *  external markers (a churn park that name-drops a date is still a churn
 *  park), and ask refs are judged only when EVERY referenced ask is closed. */
export function blockedParkVerdict(input: {
  reason: string;
  unblockCondition: string;
  now: number;
  staleMs: number;
  blockedTs?: number;
  askIsOpen?: (id: string) => boolean;
  /** BR#22008 typed-first: the blocked record's typed await_event. A
   *  recovery_required event IS the churn park (the guard's typed birth
   *  stamp) — classified by type, never prose. The regexes below remain
   *  the legacy read adapter for rows that predate the typed stamp. */
  awaitEvent?: { event?: string; [k: string]: unknown } | null;
}): { klass: BlockedParkClass; why: string } {
  const reason = String(input.reason ?? "");
  const unblock = String(input.unblockCondition ?? "");
  // 1. BR#22008 typed-first: a typed await_event IS the classification —
  //    prose never reclassifies a typed park. recovery_required is the
  //    churn guard's typed birth stamp (a retry instruction: dead at any
  //    age); every other typed event is a machine-owned wait whose own
  //    exit (the proxy watch / the answer / the timer) owns the park.
  if (input.awaitEvent?.event === "recovery_required")
    return { klass: "churn-park", why: "typed churn-guard park (await_event recovery_required) — a retry instruction, machine-authored" };
  if (input.awaitEvent)
    return { klass: "external", why: `typed wait (${String(input.awaitEvent.event)}) — the wait's own exit owns the park` };
  // 2. legacy churn parks (no typed event): the guard's own boilerplate —
  //    dead at any age. Read adapter for rows that predate the typed stamp.
  if (CHURN_REASON_RX.test(reason) || CHURN_UNBLOCK_RX.test(unblock))
    return { klass: "churn-park", why: "churn-guard park — a retry instruction stamped as a block (legacy prose adapter)" };
  // 2. ask-ref parks: every referenced ask is gone/expired/answered — the
  //    wait can never fire (an OPEN ask keeps the card ask-gated upstream)
  const refs = [...new Set(unblock.match(ASK_REF_RX) ?? [])];
  if (refs.length) {
    const dead = refs.filter((r) => !(input.askIsOpen ? input.askIsOpen(r) : true));
    if (dead.length === refs.length)
      return { klass: "dead-ask", why: `unresolvable ask ref(s) ${dead.join(", ")} — none is open` };
  }
  // 3. true external gates: future-dated checkpoint, a GitHub lane, red-main
  for (const m of unblock.matchAll(PARK_DATE_RX)) {
    const t = Date.parse(`${m[1]}-${m[2]}-${m[3]}T00:00:00Z`);
    if (!Number.isNaN(t) && t >= input.now - 24 * 3_600_000)
      return { klass: "external", why: `dated checkpoint ${m[0]}` };
  }
  if (PARK_GH_LANE_RX.test(unblock)) return { klass: "external", why: "GitHub issue/PR lane" };
  if (PARK_RED_MAIN_RX.test(unblock)) return { klass: "external", why: "destination-main health gate" };
  // 4. an honest park that still ages out
  const age = input.now - (input.blockedTs ?? 0);
  if (input.blockedTs && age > input.staleMs)
    return { klass: "plain", why: `parked ${Math.round(age / 3_600_000)}h with no external gate (bar: ${Math.round(input.staleMs / 3_600_000)}h)` };
  return { klass: "plain", why: "parked" };
}

/** Unblock-spawner cap (BR#2893): a blocked parent spawns at most this many
 *  unblock duties EVER. Each failed round is one more card manufacturing
 *  work about work; at the cap the spawner stops and escalates once. */
export const UNBLOCK_SPAWN_CAP = 3;

export const RULES: Rule[] = [
  {
    // BR#6135 interactive claim takeover — the stand-down half. A takeover
    // atomically flips meta.session to the taker; the EX-holder (the
    // dispatched runner session named in meta.taken_over.from_session) must
    // not act on the card afterwards — its finish/bounce/state writes are
    // the BR#3348 two-writers class. This rule makes the stand-down law
    // ENFORCED, not advisory: any transition by the ex-holder's session
    // while the new holder's claim is live is refused with a named order
    // (checkpoint last_will via log_progress — which stays open, additive —
    // then exit). Keyed on the SERVER-stamped taken_over record, never a
    // client claim. The watchdog (system:watchdog) and web/human planes
    // carry no session and are structurally unaffected; a pooled re-claim
    // (todo → in_progress) restamps meta.session, ending the refusal for
    // whoever legitimately re-claimed.
    name: "takeover-stale-holder",
    when: (i) =>
      isTask(i) &&
      i.status === "in_progress" &&
      !!i.meta?.taken_over &&
      !!i.body?.session &&
      String(i.body.session) === String(i.meta.taken_over.from_session ?? "") &&
      !!i.meta?.session &&
      String(i.meta.session) !== String(i.body.session),
    guard: (i) =>
      `the claim on ${i.id} was taken over by ${String(i.meta.taken_over?.to_session ?? i.meta.taken_over?.by ?? "another session")} (interactive takeover, BR#6135/BR#6436) — you are the superseded holder. ` +
      "STAND DOWN: checkpoint your state via log_progress (last_will: worktree, branch, done/next — log_progress stays open to you), push nothing to this card, and end your run. Do not retry this transition; the claim is not yours to finish.",
  },
  {
    name: "gateway-cannot-author-completion",
    when: (i) => isTask(i) && ["in_review", "done"].includes(i.to) && i.body?.gateway === true,
    guard: (i) => `gateway infrastructure cannot submit or complete ${i.id}. Report the exact process outcome through execution.finalize; the task agent submits its outcome and an independent reviewer authors acceptance. Exit status, output and task titles are not verdicts.`,
  },
  {
    name: "verdict-no-in_review",
    when: (i) => isTask(i) && i.to === "in_review" && VERDICT_ROLES.includes(role(i)),
    guard: (i) => `${i.id} is a ${role(i) === "review" ? "verify" : "unblock"} task — verification is its own terminal state. ${role(i) === "review" ? "Verify" : "Unblock"} tasks close directly via done with receipts; they are never reviewed again.`,
  },
  {
    name: "verdict-no-blocked",
    when: (i) => isTask(i) && i.to === "blocked" && VERDICT_ROLES.includes(role(i)) && !i.body?.awaiting_ask_id,
    guard: (i) => `${i.id} is a ${role(i) === "review" ? "verify" : "unblock"} task — verdict duties cannot block. They either render the verdict (done with receipts) or record findings and close done; "cannot proceed" is itself a verdict. Escalate via ask_agent instead.`,
  },
  {
    name: "release-needs-ownership",
    when: (i) =>
      isTask(i) &&
      i.to === "todo" &&
      !!i.owner &&
      i.owner !== i.actor &&
      !OWNER_RELEASE_EXEMPT.test(i.actor) &&
      // BR#3611: gateway SELF-release of its own attributed claim. A
      // gateway's claim is attributed — owner = attributedAgent
      // (`owner = attributedAgent ?? actor`, do.ts claim path) — so the
      // gateway's raw actor differs from the owner by construction and the
      // gate above structurally refuses every self-release (the stale-claim
      // path in dispatch.rs never succeeded live). `body.gateway` is derived
      // from the token's gateway tag (mcp.ts, never client args) and
      // `body.agent` is the attributed agent — a plain agent token cannot
      // forge the pair. A DIFFERENT gateway's agent ≠ owner → still gated
      // (claim-race semantics preserved).
      !(i.body?.gateway === true && !!i.body?.agent && i.body.agent === i.owner) &&
      // PROVEN-UNBLOCK RELEASE (2026-10-25, Ray GO): a role:unblock duty that
      // VERIFIED the card's exit condition met may release a PARKED card —
      // scope: from-status blocked (a park, not a live claim) + the release
      // note cites the proof. Live claims stay owner/human-only.
      !(i.status === "blocked" && role(i) === "unblock" && !!noteOf(i)),
    guard: (i) =>
      `task ${i.id} is claimed by ${i.owner} — only the owner, a human, or an unblock duty holding proof of the met exit condition can release it. If the work overlaps yours, coordinate via ask_agent instead.`,
  },
  {
    // BR#5377 F1 (Ray directive 2026-11-01): a verify-verdict decision is a
    // MACHINE verdict, not a consensus-seeking proposal — the verifier files
    // receipts; the hub accepts it at create as `system:verifier` and the
    // accept-side hook (do.ts) applies it to its target (bounce → in_progress,
    // verify duty → done, impl → the merge-train queue per BR#3516). That
    // narrow pair — actor system:verifier AND decision_class verify-verdict —
    // is the ONLY exemption; every other decision class stays
    // human-authoritative. An agent session proposing a verify-verdict still
    // cannot accept it (the exemption is keyed on the machinery actor, so the
    // verifier never self-ratifies beyond the hub's own create-time apply).
    name: "decision-acceptance-human",
    when: (i) =>
      i.type === "decision" &&
      i.to === "accepted" &&
      !HUMAN_ACTOR.test(i.actor) &&
      !(String(i.actor) === "system:verifier" && metaOf(i.meta)?.decision_class === "verify-verdict"),
    guard: (i) =>
      `decision ${i.id} acceptance is human-authoritative — agents propose, a human accepts in the webapp. Route it to a human for the final say (an ask, or the decisions panel). The one exception: verify-verdicts (decision_class verify-verdict) are machine verdicts — the hub applies them at create as system:verifier (BR#5377).`,
  },
  {
    // BR#3913 / BR#2508(a): blocked → superseded is a parked card's one drop
    // edge, and it is not agent-executable — dropping work is a
    // human-authority act (BR#2480). It arrives as an ANSWERED ask whose
    // options offer SUPERSEDE (the answer is the authorisation; the askAnswer
    // dispatch leg acts as system:question(<answerer>)) or as a web/admin
    // action. A bare agent session is refused; the machinery (system:) and
    // humans (web:/human:) pass — the same exemption the release-ownership
    // rule uses ("releases are the machinery working, not agents dumping
    // each other's work").
    name: "supersede-authority",
    when: (i) => isTask(i) && i.to === "superseded" && !OWNER_RELEASE_EXEMPT.test(i.actor),
    guard: (i) =>
      `task ${i.id} cannot be superseded by an agent session — dropping a card is a human-authority act (BR#2480). Route it through an answered ask whose options offer SUPERSEDE (the answer is the authorisation) or the web.`,
  },
  {
    // BR#5061 infrastructure close-protection, tightened by BR#5151:
    // standing-state cards — merge-train lanes (meta.lane) and anything
    // tagged infrastructure — ARE live subsystems; closing one retires it
    // (a done lane card stops the train from ever ticking that lane again,
    // BR#4977). The 2026-10-29 outage: a duty session closed the
    // state-vector/bridge@main lane card done as a close-reflex and the lane
    // could not self-heal for hours. done/superseded on these cards is
    // human- (web:/human:) or machinery-only (system:) — NO owner leg: the
    // BR#5050 incident was the reconcile daemon itself, whose actor IS the
    // lane card's owner, closing it via the provenance path (the old
    // `i.owner !== i.actor` exemption let it through). A duty reaching this
    // edge gets a NAMED rejection and records its findings instead
    // (done-with-findings is the duty's own terminal state, never the
    // lane's).
    name: "infrastructure-close-protection",
    when: (i) =>
      isTask(i) &&
      (i.to === "done" || i.to === "superseded") &&
      (!!i.meta?.lane || (i.tags ?? []).includes("infrastructure")) &&
      !OWNER_RELEASE_EXEMPT.test(i.actor),
    guard: (i) =>
      `task ${i.id} is an infrastructure/merge-train lane card — closing it retires a live subsystem (BR#4977: a done lane card is never ticked again; BR#5061; owner identity removed as an exemption by BR#5151). Only a human (web/human:) or the machinery (system:) may close it. If your duty reached this card, close YOURSELF done-with-findings instead — never the lane card.`,
  },
  {
    name: "human-signoff-done",
    when: (i) => isTask(i) && i.to === "done" && role(i) === "human" && !HUMAN_ACTOR.test(i.actor),
    guard: (i) =>
      `task ${i.id} is a human sign-off task (role: human) — completion is human-authoritative; a human marks it done in the webapp.`,
  },
  {
    name: "claim-bars",
    // BR#23279: an interrupted card resumes through the same claim bars as a
    // fresh todo claim — the park preserved the work, not a bypass.
    when: (i) => isTask(i) && ["todo", "interrupted"].includes(i.status) && i.to === "in_progress",
    guard: async (i, c) => {
      const bars = await c.unmetBars();
      if (!bars.length) return null;
      return `task ${i.id} is qualified but its publisher requested further confirmation before it goes ready — unmet bars: ${bars.join(", ")}. Satisfy them with a done child task of that role or an accepted decision.`;
    },
  },
  {
    name: "claim-separation-of-duties",
    // BR#23279: resumed work keeps separation of duties — the session that
    // did the analysis still cannot claim the impl leg off an interrupted park.
    when: (i) => isTask(i) && ["todo", "interrupted"].includes(i.status) && i.to === "in_progress",
    guard: async (i, c) => {
      const q = await c.qualify("analysis");
      if (!q.ok || !q.via || q.via === "declared" || String(q.via).startsWith("parent:")) return null;
      const ev = await c.evidence(String(q.via));
      if (!ev || ev.type !== "task" || !(ev.roles ?? []).includes("analysis")) return null;
      const evSession = metaOf(ev.meta).session;
      const sess = await c.session();
      if (evSession && sess && evSession === sess)
        return `separation of duties: session "${sess}" completed the analysis on ${i.id} — analysis and impl are separate sessions. End this session, start a new one, then claim ${i.id} for implementation.`;
      return null;
    },
  },
  {
    name: "question-not-claimable",
    when: (i) => i.type === "question" && i.to === "in_progress",
    guard: (i) =>
      `task ${i.id} is a question — questions are answered, not claimed. Contribute via log_progress {id, did, will}; the author closes it with an ADR (decision artefact, derived_from this task).`,
  },
  {
    name: "operator-gated",
    when: (i) => isTask(i) && i.to === "in_progress" && i.meta?.operator_gated,
    guard: (i) =>
      `task ${i.id} is operator-gated (${i.meta.operator_gated}) — a human clears this by updating the task (remove operator_gated from meta) before it can be claimed.`,
  },
  {
    name: "unblock-needs-resolution",
    when: (i) => i.status === "blocked" && i.to === "in_progress",
    guard: (i) =>
      noteOf(i)
        ? null
        : `moving out of blocked requires a resolution (note) — the card promised an unblock condition; cite how it resolved`,
  },
  {
    // BR#23279 — the lost-executor park is machinery-written, full stop. An
    // agent cannot park itself (or anyone) interrupted: the carve-out exists
    // precisely because a dead executor cannot speak for its card, and a
    // live one that wants to hand back work releases to todo (rule 9) or
    // declares silence (rule 4b). Only hub/system actors write this edge.
    name: "interrupted-park-authority",
    when: (i) => isTask(i) && i.to === "interrupted",
    guard: (i) =>
      /^(system:|hub:)/i.test(String(i.actor ?? ""))
        ? null
        : `task ${i.id} cannot be parked interrupted by an agent — the interrupted park (BR#23279) is the watchdog's narrow carve-out for a lost in-flight executor (an in_progress card whose owner has no live session). Keep your claim alive with log_progress heartbeats, declare a silence window, or release to todo yourself (rule 9); the hub parks interrupted only when your session is gone.`,
  },
  {
    name: "execution-submission-needs-outcome",
    when: (i) => isTask(i) && i.to === "in_review" && (role(i) === "analysis" || !mergeCompletesTask(i.meta ?? {})),
    guard: (i) => ExecutionResultSchema.safeParse(i.body?.execution_result).success ? null
      : `execution submission for ${i.id} requires execution_result {outcome,receipts} from this submission. A commit link, old result or process exit cannot establish the actual outcome.`,
  },
  {
    name: "execution-done-needs-outcome",
    when: (i) => isTask(i) && i.to === "done" && !i.meta?.lane && !mergeCompletesTask(i.meta ?? {}) && !VERDICT_ROLES.includes(role(i)),
    guard: (i) => ExecutionResultSchema.safeParse(i.body?.execution_result ?? i.meta?.execution_result).success ? null
      : `execution completion for ${i.id} requires execution_result {outcome,receipts}; prerequisite delivery is not task completion.`,
  },
  {
    name: "review-needs-pr",
    when: (i) => isTask(i) && i.to === "in_review",
    guard: (i) =>
      hasEvidenceLink(noteOf(i)) || (!mergeCompletesTask(i.meta ?? {}) && ExecutionResultSchema.safeParse(i.body?.execution_result ?? i.meta?.execution_result).success)
        ? null
        : `moving to in_review requires the PR link in the note (you stay owner until the verdict — done requires review acceptance, not your call)`,
  },
  {
    name: "bounce-needs-findings",
    when: (i) => i.status === "in_review" && i.to === "in_progress",
    guard: (i) =>
      noteOf(i)
        ? null
        : `bouncing back from review requires the reviewer's findings (note) — "no" without reasons is not an answer`,
  },
  {
    // BR#3578: a blocked card must AWAIT something typed — a machine event,
    // an open ask, or a timer. Machine-managed parks (subprocess budgets,
    // merge-train leases) carry their own trip-wires. Free text alone is
    // optional annotation, never the exit condition.
    name: "blocked-needs-typed-await",
    when: (i) => i.to === "blocked",
    guard: (i) => {
      const reason = String(i.body?.note ?? i.body?.reason ?? "").trim();
      if (!reason) return "moving to blocked requires a reason (note)";
      if (i.body?.awaiting_ask_id) return null; // bound open ask — the active human leg
      if (i.body?.merge_train || i.body?.class === "subprocess") return null; // machine-managed park, own trip-wires
      const selfMsg = `self-referential await — ${i.id} cannot await its own done: a br_done event naming the parked card can never fire while the card is blocked (the BR#136 deadlock, BR#3986). A br_pr_merged naming the card is legal — the train stamps its provenance row while the card is blocked (BR#3620). Await the real upstream leg.`;
      const unsupportedIssue = "GitHub issue closure has no machine observer. Use an observable delivery prerequisite or a Bridge recovery task.";
      if (i.body?.await_event !== undefined) {
        const ev = validateAwaitEvent(i.body.await_event);
        if (!ev) return `malformed await_event — the grammar is a closed set: ${AWAIT_GRAMMAR_DOC}`;
        if (ev.event === "issue_closed") return unsupportedIssue;
        if (ev.event === "recovery_required") return "execution recovery waits are created by the scheduler";
        if (ev.event === "executor_capability") return "executor capability waits are machine-only and retired as a block condition (BR#23279): executor readiness never blocks a card — never-started work stays todo while the scheduler holds dispatch, and a lost in-flight executor parks `interrupted`, which only the watchdog writes. Await a typed external event, or bind an ask";
        if (isSelfAwait(String(i.id), ev)) return selfMsg;
        return null;
      }
      // compat shim: legacy text conditions that parse cleanly to ONE atom
      // are derived typed events at write time; unparseable/no-atom text is
      // exactly the "blocked forever" class the law kills.
      const text = String(i.body?.unblock_condition ?? "").trim();
      if (text) {
        const { atoms, unparseable } = parseProxyCondition(text);
        if (!unparseable && atoms.length > 1) {
          // BR#3986: the extractors now collect EVERY match, so a conjunction
          // parses to N atoms — but a park awaits ONE typed event. Reject
          // loud naming the atoms instead of letting the sweep gate on the
          // first one while the rest vanish from the machine gate.
          // BR#4303: name each atom in SHORT form. `raw` is the whole
          // 200-char line slice, so raw-based formatting spent the do.ts
          // 300-char audit budget on atom 1's line alone — the audit trail
          // (and the breach fold that samples it) could never show the leg
          // to drop, and the rejected author blind-retries the same park
          // (the BR#4301 verifier loop).
          const shortAtom = (a: (typeof atoms)[number]) => {
            const ev = awaitEventFromAtoms([a]);
            return ev ? describeAwaitEvent(ev) : a.raw.slice(0, 80);
          };
          return `condition text parses to ${atoms.length} machine atoms (${atoms.map(shortAtom).join(" | ")}). A park awaits ONE typed event — ${AWAIT_GRAMMAR_DOC}. Name a single machine leg in await_event, or carry the rest as prose: multi-atom conjunctions never self-migrate (BR#3986).`;
        }
        if (!unparseable && atoms.length === 1) {
          const single = awaitEventFromAtoms(atoms);
          if (single?.event === "issue_closed") return unsupportedIssue;
          if (single && isSelfAwait(String(i.id), single)) return selfMsg;
          if (single) return null;
        }
      }
      return `moving to blocked requires a typed await_event — ${AWAIT_GRAMMAR_DOC}. Pass it as the transition's await_event param (bridge_transition takes it directly; until_ts is epoch ms), or cite it in prose as "typed await_event <event> key=value" (BR#4062), or bind an ask via ask_agent — the human leg. Free text alone is annotation, never an exit condition (BR#3578)`;
    },
  },
  {
    name: "verdict-done-needs-receipts",
    when: (i) => isTask(i) && i.to === "done" && (role(i) === "review" || role(i) === "unblock"),
    guard: (i) =>
      dutyOutcome(role(i), i.body ?? {})
        ? null
        : `${role(i)} ${i.id} cannot complete without a typed outcome: ${role(i) === "review" ? "supply review_result (accepted_pr, accepted_direct_main, accepted_execution, findings, or stronger_implementation_required)" : "supply execution_result {outcome,receipts} or unblock_result {kind:reblocked,parent_id,reason,next,await_event}"}. Notes, exit zero and transcripts are not outcome receipts.`,
  },
  {
    name: "analysis-done-needs-outcome",
    when: (i) => isTask(i) && i.to === "done" && role(i) === "analysis",
    guard: (i) => dutyOutcome("analysis", i.body ?? {}) ? null
      : `analysis ${i.id} requires execution_result {outcome,receipts} describing its actual findings. A process exit or a completed diagnostic does not prove the incident recovered.`,
  },
  {
    name: "review-separation-of-duties",
    when: (i) => isTask(i) && i.to === "done" && (role(i) === "review" || role(i) === "unblock"),
    guard: async (i, c) => {
      const parent = await c.parent();
      const implSession = parent ? metaOf(parent.meta).session : undefined;
      const reviewSession = metaOf(i.meta).session;
      if (implSession && reviewSession && implSession === reviewSession)
        return `separation of duties: session "${reviewSession}" implemented ${parent?.id} — it cannot also produce the review. Review from a different session.`;
      return null;
    },
  },
  {
    // BR#3819 (B+C): a gate must never read state that cannot exist. A
    // self-edge (child_of src == dst) counted the parent as its own open
    // child forever — every →done rejected "still has 1 open child" with no
    // agent-repairable exit (BR#3423 specimen). Two layers here:
    //   (B) openChildren() excludes self-edges — the impossible state is
    //       invisible to the gate (defense-in-depth; the write path now
    //       rejects self-edges and the migration deleted the existing ones).
    //   (C) the explicit force-close-with-reason: the agent-executable exit
    //       for relation-gated cards. It must name EVERY open child and say
    //       why — do.ts stamps + audits each forced close (loud, never
    //       silent). A partial list is refused.
    name: "done-open-children",
    when: (i) => isTask(i) && i.to === "done",
    guard: async (i, c) => {
      const open = await c.openChildren();
      if (open <= 0) return null;
      const fc = parseForceClose(noteOf(i));
      if (fc) {
        const openIds = (await c.openChildIds()).map((x) => String(x).toUpperCase());
        const missing = openIds.filter((x) => !fc.ids.map((y) => y.toUpperCase()).includes(x));
        if (missing.length)
          return `force-close must name EVERY open child task — missing: ${missing.join(", ")}. ${FORCE_CLOSE_DOC}`;
        return null; // deliberate, complete, reasoned — do.ts logs the repair
      }
      // BR#5370 (occurrence #7 finding B): name the open children — ids AND
      // statuses — so attempt 1 points at the right action. The old bare
      // count sent the BR#5349 duty session chasing its already-closed twin
      // and retrying a terminal semantic rejection 3x (BR#4403 breaches).
      const details = await c.openChildDetails();
      const named = details.length ? ` Open child: ${details.map((d) => `${d.id} (${d.status})`).join(", ")}.` : "";
      return `parent ${i.id} still has ${open} open child task(s) — finish or close them first (decomposition owns its children).${named} If a child is genuinely unclosable, ${FORCE_CLOSE_DOC}`;
    },
  },
  {
    // BR#3361 (b)+(c): terminal close-leg ownership + the closure receipt.
    // A done card whose Done-when (or done note) ends in "close GH #N" must
    // either carry the receipt for every leg it claims, or own the leg with
    // a CLOSED close-duty child. Retrying the done auto-derives the child
    // (do.ts executes that on this rejection) — no orphan terminal legs.
    name: "done-close-legs",
    when: (i) => isTask(i) && i.to === "done",
    guard: async (i, c) => {
      const note = noteOf(i);
      const legs = parseCloseLegs(`${doneWhenSection(await c.cardBody())}\n${note}`);
      if (!legs.length) return null;
      const unowned: CloseLeg[] = [];
      for (const leg of legs) {
        if (parseClosureReceipt(note, leg)?.closed) continue;
        if (await c.closeLegChildClosed(leg)) continue;
        unowned.push(leg);
      }
      if (!unowned.length) return null;
      const labeled = unowned.map((l) => `${l.repo ? `${l.repo}#` : "#"}${l.number}`).join(", ");
      return `terminal close leg(s) not receipted: ${labeled} — a done card claiming a GH close must carry the closure receipt (${RECEIPT_CONTRACT}) in the done note, or own the leg with a closed close-duty child. Retrying this done auto-derives the close-duty child (BR#3361).`;
    },
  },
  {
    name: "done-unreviewed",
    when: (i) => isTask(i) && i.to === "done" && !["analysis", "review", "unblock"].includes(role(i)),
    guard: async (i, c) => (await c.qualify("review")).ok ? null
      : `task ${i.id} cannot be completed unreviewed — require an independent typed acceptance of its actual delivered code or execution outcome; a findings close, decision note or absent claim bars is not acceptance`,
  },
];

/** Total executor (BR#2419): base lifecycle + every role/intent rule, first
 *  failing rule wins, then effects are decided. Never throws. do.ts
 *  persists Applied and executes its effects; Rejection is surfaced as-is. */
export async function decide(i: RuleInput, c: RuleCtx): Promise<Verdict> {
  // ---- the law: edge shape first, then the table, first fail wins ----
  const base = validateTransition(i.type as any, i.status, i.to);
  if (base.ok === false) return { ok: false, code: "illegal-edge", rule: "lifecycle", message: base.reason };
  // A train repair handoff is scheduling, not an agent claim or failed run.
  // Only the internal train actor can use this edge out of a bounced park.
  const repairMeta = metaOf(i.meta);
  const repairAwait = repairMeta.blocked?.await_event;
  const trainRepairRelease = i.type === "task" && i.to === "todo" &&
    (i.status === "blocked" || i.status === "in_progress") &&
    i.actor === "system:merge-train" && i.body?.demote_bounced_reentry === true &&
    repairMeta.merge_train?.state === "bounced" && !repairMeta.awaiting_ask && !repairMeta.subprocess &&
    (!repairAwait || ["pr_merged", "pr_checks_green"].includes(String(repairAwait.event)));
  // BR#4067 — queue-slot durability: a MACHINE silence-release (watchdog /
  // system sweeps) must never destroy merge-train state or a typed wait. A
  // card the train owns (meta.merge_train queued/awaiting-ci/bounced/awaiting
  // with a live PR leg) is parked on the typed pr_merged proxy; a card with
  // a typed
  // await_event or a bound ask parks on that wait — the proxy watch / the
  // answer owns the exit, not the staleness sweep. Humans and owners still
  // release freely (rule-9 / web). The sweeps hold BEFORE attempting a todo
  // release (they park blocked); this backstop catches any machine-actor
  // path that slips past them. A human_verdict body flag (the answered-ask
  // dispatch — the human's typed/clicked RELEASE riding a system actor as
  // its pen) is exempt: the human decided, the machine only typed.
  if (i.type === "task" && i.to === "todo" && (i.status === "blocked" || i.status === "in_progress" || i.status === "interrupted") && /^(system:|hub:|watchdog)/i.test(String(i.actor ?? "")) && !i.body?.human_verdict) {
    const m = metaOf(i.meta);
    const mtq = ((m.merge_train ?? {}) as Record<string, unknown>);
    const st = String(mtq.state ?? "");
    const pr = trainPrLeg(m);
    // BR#4494 carve-out: the stall sweep's bounce re-entry demote. Bounced is
    // the ONE train state whose next leg the train does NOT own — it handed
    // the leg back to the board (re-entry is a fresh verify/impl round), so
    // the demote to a claimable todo destroys no queue slot; the train meta
    // rides along and the fresh accept re-queues. Keyed on the explicit body
    // flag the sweep sets + in_progress (a live re-entry, never a park) +
    // state bounced — queued/awaiting-ci stay protected even with a forged
    // flag, and so does a bounced card parked BLOCKED.
    // BR#5750 — the carve-out widens to awaiting + stopped: an in_progress
    // card is NEVER a live awaiting park (the human-leg park lives on
    // blocked) nor a live stop-park; only the blocked parks stay protected,
    // flag or no flag.
    const demoteReentry =
      ((st === "bounced" || st === "awaiting" || st === "stopped") &&
       i.status === "in_progress" &&
       i.body?.demote_bounced_reentry === true) || trainRepairRelease;
    if ((st === "queued" || st === "awaiting-ci" || st === "bounced" || st === "awaiting") && pr && !demoteReentry) {
      const repo = String((m.pr as any)?.repo ?? mtq.repo ?? "repo");
      return {
        ok: false,
        code: "guard-failed",
        rule: "release-holds-train-queue",
        message: `card is merge-train ${st} (typed await pr_merged ${repo}#${pr}) — the train owns delivery; a machine silence-release must not destroy the queue slot. Wait out the proxy (pr_merged flip closes it) or re-queue explicitly; do not release to the pool.`,
      };
    }
    const hold = releaseHold(m);
    if (hold && !demoteReentry) {
      const aw = m.blocked?.await_event
        ? `typed await_event (${String((m.blocked.await_event as any).event ?? "unknown")})`
        : `bound ask (${String(m.awaiting_ask?.ask_id ?? "")})`;
      return {
        ok: false,
        code: "guard-failed",
        rule: "release-holds-typed-await",
        message: `card parks on a ${aw} — the proxy watch / the answer owns the exit; a machine release must not destroy the wait (BR#4067). Wait it out or let a human/owner release.`,
      };
    }
  }
  for (const r of RULES) {
    if (!r.when(i)) continue;
    const err = await r.guard(i, c);
    if (err) return { ok: false, code: "guard-failed", rule: r.name, message: err };
  }
  if (i.type !== "task") {
    // decisions: the auto-spawned consensus round (BR#903) is ephemeral the
    // same way verify/unblock rounds are — when the decision resolves
    // (accepted, or superseded: the human decided), the round closes. The
    // tally + reasons stay in the round's history; the decision's acceptance
    // is never gated by the round.
    const fx: Effect[] =
      i.type === "decision" && (i.to === "accepted" || i.to === "superseded")
        ? [{ kind: "supersede_children", parent: i.id, tag: "question", keep_newest: false, cause: `${i.id} ${i.to} — consensus round closed (the human decided; the round informed, it never gated)` }]
        : [];
    return { ok: true, status: i.to, owner_clear: false, tags_add: [], meta_patch: {}, effects: fx };
  }

  // ---- effects: every spawn/escalate/stamp/supersede decision lives here ----
  const now = i.now ?? Date.now();
  const meta = metaOf(i.meta);
  const r = role(i);
  const patch: Record<string, unknown | undefined> = {};
  const tagsAdd: string[] = [];
  const effects: Effect[] = [];
  let status = i.to;
  let ownerClear = false;

  // release to the pool: attempt stamp, churn escalate/redirect — decided, not improvised
  const interactiveHandoff = i.status === "in_progress" && i.to === "todo" && !!noteOf(i)
    && !i.actor.startsWith("system:")
    && ownsInteractiveClaim(meta, String(i.body?.token_id ?? ""), String(i.body?.session ?? ""));
  if (trainRepairRelease || interactiveHandoff) {
    ownerClear = true;
    if (interactiveHandoff) {
      // This is an authenticated owner's deliberate preserved-work handoff,
      // not another failed automated attempt. Keep its old retry history in
      // an explicit event while starting the new execution round honestly.
      effects.push({ kind: "interactive_handoff", previous_attempt: meta.attempt ?? null });
      patch.attempt = meta.attempt ? { ...meta.attempt, attempts: 0 } : undefined;
    }
  } else if (i.to === "todo") {
    // PROVEN-UNBLOCK RELEASE: an unblock duty releasing a parked card with
    // proof is a FRESH START, not a churn attempt — the attempts counter
    // resets so the release never trips escalate/redirect (the card is
    // unblocking, not failing).
    const provenUnblock = i.status === "blocked" && r === "unblock" && !!noteOf(i);
    const nextAttempts = provenUnblock ? 0 : ((meta.attempt?.attempts as number) ?? 0) + 1;
    const silent = silentCycles(await c.recentEvents());
    const verdictDuty = r === "review" || r === "unblock";
    const lastReason = String(i.body?.note ?? "").trim() || meta.attempt?.last_reason;
    const attempt = provenUnblock
      ? undefined
      : { by: i.actor, at: now, attempts: nextAttempts, last_reason: lastReason, last_will: meta.last_progress?.will };
    if (verdictDuty && (nextAttempts >= CHURN_ESCALATE_ATTEMPTS || silent >= SILENT_ESCALATE_CYCLES)) {
      // verdict duties may not block (the table refuses it) — repeated gate
      // rejections or silent churn escalate to a human instead
      const reason =
        silent >= SILENT_ESCALATE_CYCLES && nextAttempts < CHURN_ESCALATE_ATTEMPTS
          ? `verdict duty went silent ${silent} watchdog cycles with no agent output — server-side churn escalation (last: ${String(lastReason ?? "").slice(0, 200)}). Human: review get_history, fix the recurring failure, or re-scope`
          : `verdict duty released ${nextAttempts} times without completing — the same gate keeps rejecting the handoff (last: ${String(lastReason ?? "").slice(0, 200)}). Human: review get_history, fix the recurring failure, or re-scope`;
      patch.escalate = { at: now, attempts: nextAttempts, silent_cycles: silent, reason };
      patch.attempt = attempt;
      ownerClear = true;
      effects.push({ kind: "escalate", attempts: nextAttempts, silent_cycles: silent, reason });
    } else if (!verdictDuty && i.status !== "blocked" && (nextAttempts >= CHURN_REDIRECT_ATTEMPTS || silent >= SILENT_REDIRECT_CYCLES)) {
      // churn guard: the pool has re-run this task N times (or N silent
      // cycles) and a gate keeps rejecting the completion. Re-releasing loops
      // claim → dispatch → reject forever — redirect the release into an
      // honest block: reason and exit are on the card.
      const blockReason =
        silent >= SILENT_REDIRECT_CYCLES && nextAttempts < CHURN_REDIRECT_ATTEMPTS
          ? `churn guard: ${silent} consecutive zero-output watchdog cycles — silent churn, server-side escalated`
          : `churn guard: released to the pool ${nextAttempts} times without completing — the same gate keeps rejecting the handoff (last: ${String(lastReason ?? "").slice(0, 200)})`;
      status = "blocked";
      patch.blocked = {
        reason: blockReason,
        unblock_condition: "Bridge diagnoses the repeated failure and establishes a reviewed recovery condition.",
        await_event: { event: "recovery_required", cause: "repeated_failure" },
        ts: now,
      };
      patch.attempt = attempt;
      effects.push({ kind: "release_redirect", attempts: nextAttempts, silent_cycles: silent });
    } else {
      ownerClear = true;
      if (!provenUnblock) {
        patch.attempt = {
          by: i.actor,
          at: now,
          attempts: nextAttempts,
          last_reason: meta.blocked?.reason ?? (String(i.body?.note ?? "").trim() || undefined),
          last_will: meta.last_progress?.will,
        };
        if (!i.tags.includes("attempted")) tagsAdd.push("attempted");
      } else {
        patch.attempt = undefined; // proven-unblock: fresh start, no attempt stamp
      }
    }
  } else if (i.to === "interrupted") {
    // BR#23279 — the lost-executor park: the watchdog is the only writer
    // (interrupted-park-authority refuses every other actor), so the body's
    // record is machinery-authored. The owner clears — the executor is gone
    // and nothing is claimed — while the resume state (last will, session,
    // worktree) rides the card so the returning owner or a fresh executor
    // can pick the work back up; the bounded budget (deadline_ts) owns the
    // lapse to todo. Not an attempt, not a release: an interruption.
    ownerClear = true;
    const b = (i.body?.interrupted ?? {}) as Record<string, unknown>;
    patch.interrupted = { ...b, ts: Number(b.ts ?? now) };
  }

  // completion resets the churn counter (BR#2503 residual: the lifetime
  // counter tripped churn on the FIRST release of an old, completed task).
  // Shape kept for display: the last attempt is still visible, count zeroed.
  if ((i.to === "done" || i.to === "superseded") && meta.attempt && typeof meta.attempt === "object")
    patch.attempt = { ...meta.attempt, attempts: 0 };

  // entering review: the verification duty. Recursion-guarded; reuse over spawn.
  if (i.to === "in_review" && r !== "review") {
    const open = (await c.openVerifyChild()) ?? (await c.openVerifyRound());
    if (open) {
      effects.push({ kind: "reuse_verify", parent: i.id, verify: open.id });
    } else {
      const guard = await c.spawnGuard();
      // BR#6518: the guard used to SKIP the spawn outright — a depth-capped
      // subject (≥3 child_of ancestors, the BR#532 cap) got NO review leg at
      // all: the card sat in in_review believing a verifier existed, and the
      // skip folded a spawn-while-open breach on the guard's own working (the
      // same detection-noise class BR#4282 flood and BR#4702 spawn-cap fixed
      // for the unblock spawner). The depth leg can no longer cost the review
      // leg: a verify duty cannot recurse (review cards never spawn one — the
      // r !== "review" gate above), so when the cap fires the duty rides
      // DETACHED — no child_of edge, the BR#532 nesting cap holds by the
      // letter — stamped on the subject (meta.verify_round) so a bounce
      // re-entry reuses the round instead of stacking a duplicate.
      if (guard) {
        effects.push({
          kind: "spawn_verify",
          parent: i.id,
          detached: true,
          reroute: guard,
          pr: prFromNote(String(i.body?.note ?? "")),
        });
      } else {
        effects.push({
          kind: "spawn_verify",
          parent: i.id,
          pr: prFromNote(String(i.body?.note ?? "")),
        });
      }
    }
  }

  // supersede cascades: children are ephemeral — when the parent moves on,
  // their round closes (review rounds keep their newest child alive across a
  // bounce so the same round re-enters). superseded counts: a dropped parent's
  // rounds are dead by definition (BR#3913 — the SUPERSEDE answer dispatch
  // lands here; done/verify rounds of a dropped card must not linger open).
  if (["in_progress", "todo", "done", "superseded"].includes(i.to)) {
    const cause =
      i.to === "in_progress" && i.status === "blocked"
        ? `${i.id} resumed from blocked — unblock confirmed, child superseded`
        : i.to === "in_progress" && i.status === "in_review"
          ? `${i.id} bounced — unblock round closed`
          : `${i.id} → ${i.to} — unblock round closed`;
    effects.push({ kind: "supersede_children", parent: i.id, tag: "unblock", keep_newest: false, cause });
    // BR#4282: a resume CONSUMES the round — the exit condition was verified
    // and the card moved. Clear the stamp so a post-resume silence issues a
    // FRESH round (the owned done-close) instead of flooding against a stamp
    // whose round no longer exists. Dedup keeps suppressing duplicates of an
    // UNCONSUMED round; a consumed one is not a duplicate.
    if (i.to === "in_progress" && i.status === "blocked") patch.last_unblock_spawn = undefined;
    // BR#23279 — a resume consumes the interrupted park: the claimer has read
    // the resume state (worktree, last will) off the card's history; the park
    // record would otherwise read as a live budget that never lapses.
    if (i.to === "in_progress" && i.status === "interrupted") patch.interrupted = undefined;
  }
  if (i.to === "done" || i.to === "superseded" || (i.status === "in_review" && i.to === "in_progress")) {
    const isBounce = i.status === "in_review" && i.to === "in_progress";
    effects.push({
      kind: "supersede_children",
      parent: i.id,
      tag: "review",
      keep_newest: isBounce,
      cause: isBounce
        ? `${i.id} bounced — older verification rounds superseded (newest kept for re-entry)`
        : i.to === "superseded"
          ? `${i.id} superseded — verification round closed`
          : `${i.id} done — verification round closed`,
    });
  }

  // entering blocked: at most ONE live unblock child per parent, ever. Ask
  // gates auto-resume (a spawned child would race the answer); subprocess
  // declarations are silence-on-a-working-task, not a block; unblock duties
  // don't spawn their own kind. Merge-train parks (BR#3516 §2) are
  // machine-managed: the train itself is the unblock path, and a spawned
  // child would race the executor's CAS lease. The train's OWN transitions
  // mark the park with body.merge_train; agent re-parks follow the
  // verify-duty contract instead, which marks it in the NOTE ("merge-train:
  // queued — …" — the canonical prefix the verify template in do.ts
  // instructs). Missing the agent flavor made every re-queue spawn an
  // unblock child that the next bounce superseded (keep_newest: false) and
  // the re-park after it flood-guarded on the stale stamp — spawn →
  // supersede → flood-skip → threshold-1 breach card, one loop per train
  // bounce (specimen BR#3990 rounds 4→6, breach BR#4135). Scope: the SPAWN
  // gate only — the typed-await exemption (blocked-needs-typed-await) stays
  // keyed on body.merge_train so prose cannot dodge the grammar by
  // prefixing a note (BR#3578 fail-closed).
  const mergeTrainPark =
    Boolean(i.body?.merge_train) || /^merge-train:/i.test(String(i.body?.note ?? "").trimStart());
  if (
    i.to === "blocked" &&
    r !== "unblock" &&
    !meta.awaiting_ask &&
    !i.body?.awaiting_ask_id &&
    i.body?.class !== "subprocess" &&
    !mergeTrainPark
  ) {
    const open = await c.openUnblockChild();
    if (open) {
      // BR#15833: a reuse skip is the ONE-OPEN-CHILD dedup WORKING — the
      // existing round already owns this exit, no second child is spawned.
      // The flag lets the executor audit it observably (spawn_child_reused)
      // without folding a breach card: pre-fix the reuse arm was the last
      // skip that still audited foldable spawn_skipped, so every re-park of
      // a parent whose child was still open raised a threshold-1
      // spawn-while-open card on the dedup's own working (specimen BR#15616:
      // the human-signoff re-park loop reused unblock child BR#15829 and the
      // fold raised BR#15833 on exactly that reuse).
      effects.push({ kind: "skip_unblock_spawn", parent: i.id, reason: `existing unblock child ${open.id} reused`, reuse: true });
    } else {
      const exit = String(i.body?.unblock_condition ?? "").trim();
      const last = meta.last_unblock_spawn;
      if (last && typeof last.at === "number" && now - last.at < UNBLOCK_FLOOD_MS && String(last.exit ?? "") === exit) {
        effects.push({
          kind: "skip_unblock_spawn",
          parent: i.id,
          reason: `unblock round issued ${Math.round((now - last.at) / 60_000)}m ago with the same exit condition — flood guard`,
          // BR#4282: a flood skip is the dedup WORKING (the round for this
          // exact exit is already on the case), not a double-spawn attempt —
          // the executor audits it observably and never folds a breach card.
          flood: true,
        });
      } else {
        effects.push({
          kind: "spawn_unblock",
          parent: i.id,
          reason: String(i.body?.note ?? i.body?.reason ?? "").trim(),
          exit_condition: exit,
        });
      }
    }
  }

  // BR#4248 — structural invariant, not a point-fix: ANY internal patch that
  // lands status = blocked (entered the pipeline as ≠ blocked) must carry a
  // grammar-valid typed await. The churn redirect enters as → todo, so the
  // door gate (blocked-needs-typed-await) never evaluates it — that bypass is
  // how prose-only parks (the BR#4235 "awaits nothing" ask factory) were
  // minted. Actor transitions to blocked are already gated at the door; this
  // post-condition closes the internal path, for every flip site, forever.
  // A rejection here means a generator regressed to prose-only parks.
  if (i.to !== "blocked" && status === "blocked" && !validateAwaitEvent((patch.blocked as any)?.await_event))
    return {
      ok: false,
      code: "guard-failed",
      rule: "blocked-await-invariant",
      message: `internal redirect to blocked without a grammar-valid await_event — prose-only parks are structurally impossible (BR#3578/BR#4248): stamp a typed await (${AWAIT_GRAMMAR_DOC})`,
    };

  return { ok: true, status, owner_clear: ownerClear, tags_add: tagsAdd, meta_patch: patch, effects };
}

/** Compatibility shim over decide(): the rejection message or null. (The
 *  matrix suite asserts on messages; do.ts consumes the typed Verdict.) */
export async function check(i: RuleInput, c: RuleCtx): Promise<string | null> {
  const v = await decide(i, c);
  if (v.ok === false) return v.message;
  return null;
}

// ---------- invariants: post-conditions on the single write path ----------

/** Structural facts that must hold for any stored artefact. Violations are
 *  breaches (loud trail + quarantine), never silently repaired. */
export function invariants(a: { type: string; status: string; roles?: string[]; tags?: string[]; meta: any }): string[] {
  const v: string[] = [];
  const r = effectiveRole(a.roles ?? []);
  if (a.type === "task") {
    if (VERDICT_ROLES.includes(r) && a.status === "blocked")
      v.push(`verdict role ${r} is blocked — verdict duties are done-only terminals`);
    if (VERDICT_ROLES.includes(r) && a.status === "in_review")
      v.push(`verdict role ${r} is in_review — verdict duties are never reviewed`);
    if (!a.meta?.blocked && a.status === "blocked")
      v.push("status is blocked with no meta.blocked record (reason + unblock condition missing)");
    if (a.meta?.blocked && a.status !== "blocked")
      v.push("meta.blocked record on a non-blocked task (stale dead-end record)");
  }
  if (a.type === "question" && a.status === "in_progress")
    v.push("question is in_progress — questions are answered, not claimed");
  return v;
}

// ---------- silent-churn fold: zero-output watchdog cycles from the version log ----------

export interface CycleEvent {
  ts: number;
  actor: string;
  action: string;
  summary: string;
}

const isAgentOutput = (e: CycleEvent) => !/^system:/.test(e.actor);
const isWatchdogStall = (e: CycleEvent) => /^system:/.test(e.actor) && /stall|releas|redirect/i.test(e.summary);

/** Count consecutive zero-output watchdog stall cycles (server-side, from
 *  the version log — no runner counter, no cross-host signature). A stall
 *  with interleaved agent output resets the run. */
export function silentCycles(events: CycleEvent[]): number {
  const asc = [...events].sort((a, b) => a.ts - b.ts);
  let run = 0;
  for (const e of asc) {
    if (isAgentOutput(e)) run = 0;
    else if (isWatchdogStall(e)) run++;
  }
  return run;
}

// ---------- replay consistency: fold the version log, compare to stored state ----------

export interface ReplayEvent {
  action: string;
  data: any;
}

/** Fold transition events forward from the log. The fold RE-ANCHORS at every
 *  chain gap (a row whose `from` doesn't match the folded state — a silent
 *  status write, a stale/duplicate stamp, out-of-order history): the log's
 *  own chain continues from the row's `to`, so one historical gap cannot
 *  poison every future fold (BR#3322: the early-return contract made the
 *  BR#903 pre-gate rows re-fire the replay breach on every transition,
 *  forever). The gap count is the integrity signal; the replay LAW —
 *  fold(events) == stored_state (BR#2419 item 6) — is enforced by the
 *  caller comparing `status` with the stored status.
 *  - `ok`: the log chained without any gap.
 *  - `breaks`: how many gaps were re-anchored across.
 *  - `tailBreak`: the LAST transition row is itself a gap — fresh damage,
 *    worth an audit line the moment it lands. */
export function replayStatus(from: string, versions: ReplayEvent[]): { status: string; ok: boolean; breaks: number; tailBreak: boolean } {
  let expected = from;
  let anchored = false;
  let breaks = 0;
  let tailBreak = false;
  for (const v of versions) {
    if (v.action !== "transition") continue;
    const to = v.data?.to;
    if (typeof to !== "string") continue;
    if (anchored && v.data?.from !== expected) {
      breaks++;
      tailBreak = true; // provisional — a later row that chains clears it
    } else {
      tailBreak = false;
    }
    expected = to; // re-anchor: the log's own chain continues from here
    anchored = true;
  }
  return { status: expected, ok: breaks === 0, breaks, tailBreak };
}

// ---------- breach detection: fold over the audit stream, deduped ----------

export interface BreachEvent {
  ts: number;
  task: string;
  op: string; // transition_rejected | invariant_violation | spawn_skipped | replay_mismatch
  reason: string;
}

export interface Breach {
  key: string; // (task, class) — one OPEN breach per key, reoccurrences coalesce
  task: string;
  klass: string;
  count: number;
  first_ts: number;
  last_ts: number;
  sample: string;
}

export const BREACH_WINDOW_MS = 30 * 60_000;
export const BREACH_THRESHOLD = 3;

/** Per-class thresholds: storms (same-gate rejections) need repetition;
 *  the other classes are breaches on the FIRST event — a double-spawn
 *  attempt, an invariant violation, or a replay mismatch is never noise.
 *  BR#3337: claim races (lifecycle-edge rejections) are retryable by
 *  definition — they must never raise a breach card, no matter how many
 *  pile up in a dispatch storm. BR#4562: release_held joins that family —
 *  the BR#4067 hold guard REFUSING a machine release is the system working
 *  (zero state destroyed, the wait owns the exit), never a breach. */
export const BREACH_THRESHOLDS: Record<string, number> = {
  invariant: 1,
  replay: 1,
  "spawn-while-open": 1,
  claim_race: Number.POSITIVE_INFINITY,
  release_held: Number.POSITIVE_INFINITY,
  // BR#6654 — the BR#4563 NAMED held classes classify the very same benign
  // BR#4067 refusals (the tagged shape: "… [rule: release-holds-train-queue]"),
  // but only the umbrella `release_held` was priced never-a-breach — the
  // named spellings fell through to the default threshold of 3, so three
  // hold refusals in a 30-min window re-armed breach cards on exactly the
  // events BR#4562 ruled benign (specimen BR#4687: 3 owner-death attempts on
  // an awaiting-ci car, 2026-11-05 14:09–14:11Z, one per alarm tick). The
  // names exist so the Log says WHAT held — the pricing law is unchanged:
  // the guard refusing is the system working, never a breach.
  "release:held-typed-await": Number.POSITIVE_INFINITY,
  "release:held-train-queue": Number.POSITIVE_INFINITY,
  // BR#7008/BR#7028 — the durable-execution mutation fence (do.ts
  // executionMutationGuard): a write from a bound runner token whose
  // execution attempt is not a live bound running attempt (expired lease,
  // quiesced/stopping attempt, claim/generation mismatch) is refused with
  // "gate: execution mutation fenced — stop and checkpoint; runner must
  // verify restore/quiescence before resuming". The fence refusing a stale
  // writer is the system working — the BR#4562/BR#6654 pricing law again:
  // zero state destroyed, and the refusal's own instruction is to stop,
  // checkpoint and re-establish before resuming. The specimens complied
  // (3 fence events on BR#5971, 2026-11-06 13:26–13:28Z, folded
  // "unclassified" and raised BR#7008; sibling BR#3630/BR#7028 same shape —
  // both runners stopped, checkpointed and delivered). The class is named
  // so the Log says WHAT fenced; the pricing is never-a-breach.
  execution_fence: Number.POSITIVE_INFINITY,
  // BR#7684 — the review round's revision fence (do.ts review-result guard):
  // a verify duty closing with a verdict whose echoed review_subject revision
  // is missing or does not match the subject's live work_revision is refused
  // with "gate: stale or missing review subject_revision — echo this duty's
  // captured review_subject revision and re-verify changed work in a fresh
  // review round". The fence refusing a stale verdict binding IS the system
  // working — the BR#4562/BR#6654/BR#7008 pricing law again: zero state
  // destroyed, verdicts stay fenced to the exact reviewed submission, and the
  // refusal's own instruction names the cure (re-verify changed work in a
  // fresh review round — lifecycle auto-spawns that round with the correct
  // binding). The specimens complied: 3 fence events on BR#7509 (2026-11-07
  // 08:35–08:49Z, a duty captured at the attempt-1 'legacy' sentinel while
  // the parent re-submitted attempt-2) folded "unclassified" and raised
  // BR#7684; the round closed in the auto-spawned successor duty and the
  // parent landed done — and 3 further events on BR#7761 (2026-11-07
  // 16:44–17:09Z, a verify duty holding a stale review_subject capture while
  // BR#5989's fresh round spun up; breach card BR#8034, which reconciled to
  // this fix) coalesced the same way while this class awaited its merge.
  // Named so the Log says WHAT fenced; priced never-a-breach.
  review_fence: Number.POSITIVE_INFINITY,
  // BR#17878 — the unclaimed-review submission fence (do.ts claim-time
  // binding guard, reached from the doTransition in_progress path): claiming
  // a review-role duty that has no captured review_subject yet re-reads the
  // subject's LIVE work_revision and compares it to the duty's spawn-time
  // review_offer; a rotated submission (every parent in_review resubmission
  // spins a new revision) is refused with "gate: this unclaimed review
  // belongs to a different submission; request the current independent
  // review". The fence refusing a stale claim binding IS the system working
  // — the BR#4562/BR#6654/BR#7008/BR#7684 never-a-breach pricing family
  // again: zero state destroyed, the duty stays fenced to the submission it
  // was spawned for, and the refusal's own instruction is the cure (request
  // the current independent review — the same guard auto-spawns it when the
  // subject is resting in_review; BR#22567 closes the orphan arm — a
  // subject outside in_review can never auto-spawn the cure, so the
  // deterministic three-strike proof now retires that duty server-side,
  // superseded with a version row, instead of parking it forever). The specimen complied: 3 claim attempts
  // on BR#17846 (the verify duty for BR#17812 / superpositional PR #3583,
  // spawned 2026-11-20 11:42:50Z with review_offer revision 3530bc46 /
  // PR head 4912a279) hit the fence 12:53:23–12:53:26Z after the parent
  // re-submitted twice — folded "unclassified" (default threshold 3) and
  // raised breach card BR#17878; the parent's delivery completed through its
  // user-authorized separate-review path (PR #3583 merged 13:00:52Z). The
  // throw is bare — no [rule:] tag — so the rule-tag table can't own it.
  // Named so the Log says WHAT held: a claim, held by a stale review
  // submission; priced never-a-breach.
  "claim:held-stale-review": Number.POSITIVE_INFINITY,
  // BR#9703 — the recovery review's replacement-binding gate (do.ts:7387,
  // the doTransition unblock_result path): a task-recovery duty submitting
  // unblock_result {kind:"reblocked"} whose binding does not match the
  // parent's fenced repairing binding (this duty, the captured wait episode,
  // the parent id, the reblocked kind, a genuinely different observable
  // condition, non-empty reason/next) is refused with "gate: recovery review
  // requires a different observable condition bound to this blocked task".
  // The gate refusing an invalid replacement binding IS the system working —
  // zero state destroyed, the parent's typed wait stays intact, and the
  // duty's legal path (a valid replacement or a receipt-backed disposition)
  // stays open — the BR#4562/BR#6654/BR#7008/BR#7684 pricing law again.
  // The specimen complied: 3 terminal gate rejections on BR#9662 (2026-11-09
  // 13:21:53–13:26:19Z) after the hub re-fenced the parent's repairing
  // binding to a successor duty; the duty stopped per the retry law,
  // documented the reblocked arm structurally infeasible, and closed done on
  // a receipt-backed disposition. The events folded "unclassified" (default
  // threshold 3) and raised breach card BR#9703. Named so the Log says WHAT
  // fenced; priced never-a-breach.
  rebind_fence: Number.POSITIVE_INFINITY,
  // BR#14512 — the wait-recovery close fence (do.ts:7754): a task-recovery
  // duty carrying a wait_episode that transitions to in_review WITHOUT
  // unblock_result while its subject is still blocked with the
  // blocked.repairing binding on this duty + episode is refused with
  // "gate: this wait recovery must submit an observable replacement or
  // record an authorized disposition before review". The refusal IS the
  // close contract working (zero state destroyed; the parent's typed wait
  // stays intact; the duty's legal paths — a genuinely different observable
  // via unblock_result {kind:"reblocked"}, or a receipt-backed disposition
  // while the coordinated parent release dissolves the binding — stay
  // open), so it joins the BR#4562/BR#6654/BR#7008/BR#7684/BR#9703
  // never-a-breach pricing family. Specimen: 3 compliant fence events on
  // BR#13588, 2026-11-13 12:04:24–12:19:32Z (two executor generations;
  // gen-2 recorded the receipt-backed disposition BR#14504, gen-3
  // reconciled), folded "unclassified" (default threshold 3) and raised
  // breach card BR#14512. Named so the Log says WHAT fenced; priced
  // never-a-breach.
  wait_close_fence: Number.POSITIVE_INFINITY,
  // BR#6740 — the doTransition exit gate for typed execution waits (do.ts,
  // isExecutionWait / local handoff preparing|waiting): ANY ordinary
  // transition/ask/timeout on a card whose exit a durable execution wait owns
  // is refused with "gate: typed local/capability wait owns this exit;
  // ordinary transitions/asks/timeout cannot release it" — a bare throw, no
  // [rule:] tag. The gate refusing IS the wait owning the exit (the BR#4067
  // law: zero state destroyed, the sweep/writer just doesn't get to move the
  // card), so it joins the BR#4562/BR#6654/BR#7008 never-a-breach pricing
  // family. Specimen: 3 watchdog release attempts on BR#6642, 2026-11-05
  // 23:30:41–58Z, folded "unclassified" (default threshold 3) and raised
  // breach card BR#6740. The class is named so the Log says WHAT held.
  "release:held-execution-wait": Number.POSITIVE_INFINITY,
  // BR#9534 — the done-close-legs receipts fence (machine.ts done-close-legs
  // rule, BR#3361): a done whose text derives terminal GH close legs with
  // neither a closure receipt nor a closed close-duty child is refused, and
  // the retry auto-derives the close-duty child — the refusal IS the
  // receipts contract working (zero orphan legs; a receipt that lies about a
  // closure is the closure audit's beat, not this gate's), so it joins the
  // BR#4562/BR#6654/BR#7008/BR#7684 never-a-breach pricing family. One
  // compliant close flow emits 2-3 of these events, so the default threshold
  // of 3 re-arms breach cards on exactly the enforcement the message
  // prescribes (specimen BR#9497: 3 events 2026-11-09 10:10:36–10:13:07Z on
  // the GH#3089 verify done — the train closed the issue at merge a0794a3c,
  // zero orphan legs — folded "unclassified" and raised BR#9534). Named so
  // the Log says WHAT fenced.
  close_leg_fence: Number.POSITIVE_INFINITY,
  // BR#7721 — the execution-acceptance review gate (do.ts:7622, the
  // doTransition review_result path): a verify duty closing in_review with
  // review_result {kind:"accepted_execution"} on a card whose completion
  // contract is not an execution contract, or whose submitted
  // execution_result is absent, is refused with "gate: execution acceptance
  // requires an execution contract and the subject's submitted
  // execution_result". The gate refusing IS the completion-kind enforcement
  // working — the BR#4562/BR#6654/BR#7008/BR#7684 pricing family again: zero
  // state destroyed, and the refusal names its own cure (submit the
  // execution_result the card's declared contract demands). Specimen: 3
  // gate rejections on BR#7699, 2026-11-07 09:20:32–09:23:47Z, folded
  // "unclassified" (default threshold 3) and raised breach card BR#7721.
  // Named so the Log says WHAT fenced; priced never-a-breach.
  execution_acceptance_fence: Number.POSITIVE_INFINITY,
  // BR#14689 — the interactive-claim human-decision fence (execution-work.ts
  // assertInteractiveClaim :117, reached from the interactive claim op
  // do.ts:6471 and the direct-interactive-claim transition path do.ts:7819):
  // a claim attempt on a card whose exit an open human decision owns — a
  // bound ask, or an open human-routed child question — is refused with
  // "gate: an open human decision owns this exit; answer it before
  // claiming". The refusal IS the BR#6068 pause law working: the open ask
  // owns the exit until it is answered, zero state is destroyed, and the
  // refusal's own instruction is the cure (answer it; the answer
  // auto-resumes the flow) — so it joins the BR#4562/BR#6654/BR#7008/
  // BR#7684 never-a-breach pricing family. Pricing it FINITE would re-arm
  // breach cards on exactly the enforcement the pause law prescribes (the
  // BR#6654 lesson). Named so the Log says WHAT held: a claim, held by a
  // human decision. Specimen: BR#14684, 3 refusals 2026-11-15
  // 12:44:57–12:47:17Z during the open human gate ask BR#14688 — the ask
  // was answered 12:48:17Z and the re-claim succeeded 12:48:42Z; the events
  // folded "unclassified" (default threshold 3) and raised breach card
  // BR#14689.
  "claim:held-human-decision": Number.POSITIVE_INFINITY,
  // BR#15659 — the human sign-off completion fence (machine.ts
  // human-signoff-done rule): a machine `done` on a role:["human"] task is
  // refused with "task <id> is a human sign-off task (role: human) —
  // completion is human-authoritative; a human marks it done in the webapp."
  // The refusal IS the completion-authority fence working (zero state
  // destroyed, the accepted review stays bound, and the refusal's own
  // instruction is the cure: a human completes the sign-off in the webapp) —
  // the BR#4562/BR#6654/BR#7008/BR#7684/BR#14689/BR#15643 never-a-breach
  // pricing family. Pricing it FINITE would re-arm breach cards on exactly
  // the completion authority the roles law prescribes (the BR#6654 lesson).
  // The live storm's emitter was the hub's own acceptance machinery
  // (applyCurrentReview, reached from the review-duty close hook and the
  // review-reconcile sweep) retrying the impossible close on every pass; that
  // emitter now defers once and stands down, so a compliant acceptance emits
  // ZERO of these refusals. Named so the Log says WHAT held: the close, held
  // for a human sign-off. Specimen: BR#15615, 3 events 2026-11-16
  // 23:44:05–23:55:08Z, folded "unclassified" (default threshold 3) and
  // raised breach card BR#15659.
  "close:held-human-signoff": Number.POSITIVE_INFINITY,
  // BR#15643 — the publisher-confirmation claim-bars gate (machine.ts
  // claim-bars rule): a claim on a QUALIFIED task whose publisher set
  // confirmation bars (meta.qualification.bars) is refused with "gate: task
  // <id> is qualified but its publisher requested further confirmation
  // before it goes ready — unmet bars: <ids>. Satisfy them with a done child
  // task of that role or an accepted decision. [rule: claim-bars]" until the
  // bars are satisfied (a done role-tagged child of the task, or an accepted
  // decision supporting it — the bar id selects the evidence KIND, it is not
  // itself the evidence). The refusal IS the publisher-confirmation flow
  // working: the task stays parked until the confirmation its publisher
  // asked for exists, zero state is destroyed, and the refusal's own
  // instruction names the cure — the BR#4562/BR#6654/BR#7008/BR#7684/
  // BR#14689 never-a-breach pricing family again (pricing it FINITE would
  // re-arm breach cards on exactly the enforcement the publisher asked
  // for). Named so the Log says WHAT held: a claim, held by a publisher bar.
  // Specimen: BR#14714 (publisher bars [BR#14683], set by opencode-ray) — 3
  // refusals 2026-11-16 23:31:24–23:34:39Z from the sibling breach card
  // BR#15638's investigator session resolving the parent's open-children
  // deadlock: one single-attempt unclosability claim probe (refused while
  // the parent was still open) and two advisory writes refused by the same
  // gate after the parent's audited force-close — note the bar does NOT
  // flip on the bar task's own done (bar-as-evidence-kind semantics), which
  // is why the third refusal fired 2m46s after BR#14683 went done. The
  // events folded "unclassified" (default threshold 3) and raised breach
  // card BR#15643.
  "claim:held-publisher-bars": Number.POSITIVE_INFINITY,
  // BR#17493 — the recovery-disposition close gate (BR#17396,
  // requireAttemptDiagnosisContinuation, do.ts): a task-recovery duty's
  // in_review/done submission is refused with "gate: diagnosis of <subject>
  // still needs a continuation — reconcile the effect, record an admissible
  // retry, or bind a real repair dependency or a decision to that task"
  // while the subject's live execution diagnosis has no actionable
  // continuation (a valid recovery permit, a startup ask, a real typed
  // repair wait, a live board-side binding — a depends_on edge or bound
  // decision — plus the duty's own receipt-backed result, or a demonstrably
  // cleared dispatch gate on the subject, BR#17881). The refusal IS the recovery-disposition contract working:
  // zero state destroyed, the subject's admission hold stays bound, and the
  // message names its own cure (the BR#17396 test parks the subject on a
  // br_done repair wait and resubmits successfully) — the BR#4562/BR#6654/
  // BR#7008/BR#7684/BR#14689 never-a-breach pricing family (pricing it
  // FINITE would re-arm breach cards on exactly the disposition the
  // recovery law prescribes). Named so the Log says WHAT held: a recovery
  // duty's close, held for its subject's unresolved diagnosis. Specimen:
  // BR#17432 (system:recovery duty for BR#16941's gen-9 stopped attempt,
  // hold retry_budget) — 3 close-leg refusals 2026-11-20 00:09:29–00:13:22Z,
  // the gate's FIRST live firings 49 minutes after BR#17396 landed it
  // (breach card BR#17493).
  "recovery:held-diagnosis": Number.POSITIVE_INFINITY,
  // BR#18402 — the review-acceptance legs-coverage fence (do.ts:8801, the
  // doTransition review_result path): a verify duty closing done with
  // review_result {kind:"accepted_pr"} whose legs do not cover the exact
  // submitted pull request legs (or an accepted_direct_main that is not the
  // recorded landing commit) is refused with "gate: review acceptance must
  // cover the exact submitted pull request legs or recorded landing
  // commit". The refusal IS the acceptance-coverage law working (the
  // BR#6740 coverage rule: a verdict is fenced to the exact submitted legs;
  // matchesSubmittedSha binds every schema-legal acceptance — full 40-hex —
  // as a prefix-match against the submitted leg), zero state destroyed, and
  // the duty's legal exit — review_result {kind:"findings"} plus a bounce
  // naming the exact repair — stays open, so it joins the BR#4562/BR#6654/
  // BR#7008/BR#7684 never-a-breach pricing family (pricing it FINITE would
  // re-arm breach cards on exactly the coverage fence the acceptance law
  // prescribes). The stem below also owns the sibling direct-main arm
  // (do.ts:8805, "…must cover the exact submitted commit") — the same
  // coverage fence for commit-kind submissions. Named so the Log says WHAT
  // held: an acceptance, held by the submitted legs. Specimen: BR#18399
  // (verify duty for BR#18391 / superpositional cure PR #3644) — the
  // parent's review_target pinned #3644 to head_sha_at_acceptance
  // "93cdc3732", the bound RED BASE head abbreviated, not a prefix of the
  // PR's real head 3794d0eb…, so NO schema-legal acceptance could ever
  // match it; 3 gate refusals 2026-11-21 02:28:42–02:31:26Z, then the duty
  // lawfully closed done on findings with the leg-sha-rebind bounce
  // (breach card BR#18402).
  "review:held-submitted-legs": Number.POSITIVE_INFINITY,
  // BR#17095: the human-authority supersede fences (BR#2480/BR#3913) — a
  // bare agent session's blocked→superseded attempt refused by the
  // supersede-authority rule (machine.ts, bare throw), and the
  // recorded-human-disposition drop refused by applyBatchAuthorization's
  // server-side verification fence (do.ts — the batch-auth-* [rule:] tagged
  // refusals). The refusal IS the drop-authority law working: zero state is
  // destroyed, the executor supplies an ask reference and never the
  // authority itself, and the human's web click or the answered-ask
  // dispatch stays the one legal executor — so it joins the
  // BR#4562/BR#6654/BR#7008/BR#7684 never-a-breach pricing family (pricing
  // it FINITE would re-arm breach cards on exactly the authority fence the
  // drop law prescribes). Named so the Log says WHAT held: a drop, held for
  // human authority. Specimen: BR#16528 (the BR#16926 conflict-disposition
  // duty), 3 refusals 2026-11-19 06:53:39–07:15:06Z — the plain supersede
  // attempt, the batch_auth attempt citing the answered per-card decision
  // ask BR#17074, and the post-staging-park retry — folded "unclassified"
  // and raised breach card BR#17095; the sibling batch-auth-not-batch storm
  // (BR#8911, breach card BR#8996) folds into the same class.
  "drop:held-human-authority": Number.POSITIVE_INFINITY,
  // BR#27353 — the infrastructure close-protection fence (machine.ts
  // infrastructure-close-protection rule, BR#5061 tightened by BR#5151): an
  // agent-actor done/superseded on a standing card (meta.lane or tagged
  // infrastructure) is refused with "task <id> is an
  // infrastructure/merge-train lane card — closing it retires a live
  // subsystem (BR#4977 …). Only a human (web/human:) or the machinery
  // (system:) may close it. If your duty reached this card, close YOURSELF
  // done-with-findings instead — never the lane card." The refusal IS the
  // close-protection law working: zero state is destroyed, the standing card
  // stays open (a done lane card is never ticked again, BR#4977), and the
  // refusal's own instruction names the cure — the reaching duty closes
  // ITSELF done-with-findings, the standing card waits for a human or the
  // machinery — so it joins the BR#4562/BR#6654/BR#7008/BR#7684/BR#15659
  // never-a-breach pricing family (pricing it FINITE would re-arm breach
  // cards on exactly the close-protection the infrastructure law
  // prescribes). The message runs ~370 chars, so the trailing " [rule:
  // infrastructure-close-protection]" tag never survives the 300-char audit
  // slice — the rule-tag table can't own this class (the BR#9534
  // done-close-legs case); the ladder stem below owns every form. Named so
  // the Log says WHAT held: a close, held for infrastructure/machinery
  // authority. Specimen: BR#27348 (the merge-lane root-fix card, tagged
  // infrastructure), 3 refused agent-actor done attempts 2026-12-11
  // 02:24:55–02:30:21Z shortly after its cure landed to main — folded
  // "unclassified" (default threshold 3) and raised breach card BR#27353
  // (the BR#15659 fix had pinned this exact wording as "a different
  // specimen's to-do").
  "close:held-infrastructure": Number.POSITIVE_INFINITY,
  default: BREACH_THRESHOLD,
};

/** Classify an audit event into a stable breach class. Known gates get named
 *  classes; unknown reasons fall into `unclassified` — an HONEST catch-all
 *  (Ray, 2026-10-27: "we shouldn't have 'other' — be clearer about the
 *  categories"): it reads as what it is, a classifier GAP, not a mystery
 *  defect. The fold's card states the action for it (add a pattern or fix
 *  the flow), so an unclassified pile points at breachClass itself. */
/** BR#4295: rule name → breach class for rejections that carry the audited
 *  " [rule: <name>]" tag (do.ts appends it to every guard rejection; it
 *  survives the 300-char audit slice for short messages). Only the gates
 *  whose message-ladder classification was wrong or unreachable need an
 *  entry — everything else keeps classifying through the stems below. */
const RULE_BREACH_CLASSES: Record<string, string> = {
  // the receipts gate's own message embeds "PR link", so the ladder's
  // earlier "pr link" test folded EVERY verdict-done-needs-receipts
  // rejection as gate:review-needs-pr — the dedicated class was unreachable
  // for its own gate (specimens BR#3735, BR#4291/BR#4294).
  "verdict-done-needs-receipts": "gate:verdict-receipts",
  "review-needs-pr": "gate:review-needs-pr",
  // accepted classification ruling BR#3430: ownership-gate rejections are
  // the claim_race family — observable, never a breach.
  "release-needs-ownership": "claim_race",
  // BR#4562 (specimen TASK-001): the BR#4067 release-hold backstop — a
  // machine silence/owner-death release attempt on a card parked on a typed
  // wait or a merge-train queue slot is REFUSED by design ("wait it out or
  // let a human/owner release"). The guard succeeding is not a breach —
  // same never-a-breach family as claim_race — but it gets its own honest
  // name (release_held, the audit op the sibling sweeps already emit for
  // holds) instead of borrowing the race label: the Log should say WHAT
  // held, and unbounded refusal storms are fixed at the emitter.
  "release-holds-typed-await": "release:held-typed-await",
  "release-holds-train-queue": "release:held-train-queue",
  // BR#6135 claim takeover (interactive claim interception): every takeover
  // refusal is the ownership machinery working, never a breach —
  // authority/target rejections join the claim_race family (BR#3429
  // symmetry: a non-owner probing a takeover is the same observable as a
  // non-owner probing a release), a held wait joins release_held (BR#4562
  // symmetry), the verdict-duty refusal is the SoD gate (BR#2997), and the
  // ex-holder stand-down rejection is the lost-claim race settling (5d).
  "takeover-authority": "claim_race",
  "takeover-target": "claim_race",
  "takeover-held": "release_held",
  "recovery-priority": "release_held",
  "takeover-verdict-duty": "gate:separation",
  "takeover-stale-holder": "claim_race",
  // BR#9820: the execution receipts gates (execution-submission-needs-outcome,
  // machine.ts:552; execution-done-needs-outcome, :558) refusing an
  // in_review submission / a done completion that carries no
  // from-this-submission execution_result {outcome,receipts} — "A commit
  // link, old result or process exit cannot establish the actual outcome."
  // The refusal IS the execution-completion contract working, same
  // receipts-contract family as verdict-done-needs-receipts. Both messages
  // are short enough that the trailing [rule: …] tag survives the 300-char
  // audit slice (submission ≈224 chars with the tag, done ≈196), so these
  // entries alone classify the live specimens' folded reasons; the ladder
  // arm below owns the tag-cut/bare forms (BR#4295 anchoring: the entry
  // fires first, the stem is the fallback). Priced DEFAULT (no
  // BREACH_THRESHOLDS entry): the fence working is benign, but a
  // 3-refusal storm is a real struggle — a writer that cannot produce
  // receipts keeps refusing — same family as
  // gate:review-needs-pr/gate:verdict-receipts. The named class coalesces
  // the pile and the Log says WHAT gated. Specimens (one shared class,
  // coalescing): BR#9692, 3 events 2026-11-10 00:16:43–00:19:05Z (breach
  // card BR#9820) and BR#9664, 3 events 2026-11-09 14:29:48–14:33:55Z
  // (breach card BR#9761 — cited in this commit's coalesce list per
  // answered coordination ask BR#10579). The analysis-done gate's reasons
  // belong to the analysis receipts class (gate:analysis-outcome, PR #450)
  // and are kept out of this one.
  "execution-submission-needs-outcome": "gate:execution-result-missing",
  "execution-done-needs-outcome": "gate:execution-result-missing",
  // BR#14071: the analysis-done receipts gate (analysis-done-needs-outcome)
  // refusing a done that carries no execution_result {outcome,receipts} —
  // the lifecycle receipts contract for analysis cards, same family as
  // verdict-done-needs-receipts. The gate's reason is short enough that its
  // tag survives the 300-char audit slice intact (209 chars), so this entry
  // alone classifies the live storm's folded reasons; the ladder stem below
  // owns the wrapper forms (the BR#9510 emitter appends its own suffix
  // AFTER the message+tag, which defeats the anchored tag match).
  "analysis-done-needs-outcome": "gate:analysis-outcome",
  // BR#15659: the human sign-off completion fence (machine.ts
  // human-signoff-done rule, :502) refusing a machine `done` on a
  // role:["human"] task — "task <id> is a human sign-off task (role: human) —
  // completion is human-authoritative; a human marks it done in the webapp."
  // The refusal IS the completion-authority fence working: zero state is
  // destroyed, the subject's accepted review stays bound, and the refusal's
  // own instruction is the cure (a human completes the sign-off in the webapp
  // — HUMAN_ACTOR passes the gate). It joins the BR#4562/BR#6654/BR#7008/
  // BR#7684 never-a-breach pricing family. The message is short enough that
  // the trailing [rule: human-signoff-done] tag survives the 300-char audit
  // slice, so this entry alone classifies the live specimens' folded reasons;
  // the ladder arm below owns the tag-cut/bare forms (BR#4295 anchoring).
  // The LIVE emitter was the hub's own acceptance machinery: applyCurrentReview
  // (do.ts, reached from the review-duty close hook and the review-reconcile
  // sweep — ~1 watchdog pass ≈5 min) retried the impossible close on every
  // pass until BR#15659's emitter fix defers once and stands down. Specimens
  // (one shared class, coalescing): BR#15615, 3 events 2026-11-16
  // 23:44:05–23:55:08Z (breach card BR#15659) — the first event is the same
  // millisecond as accepted_execution review duty BR#15644's own close
  // (version seq 1374220), the next two are sweep passes.
  "human-signoff-done": "close:held-human-signoff",
  // BR#15643: the publisher-confirmation claim-bars gate (machine.ts
  // claim-bars rule) refusing a claim on a qualified task whose publisher
  // set unmet confirmation bars — "task <id> is qualified but its publisher
  // requested further confirmation before it goes ready — unmet bars: …".
  // The refusal IS the publisher-confirmation flow working (see the
  // BREACH_THRESHOLDS entry above for the pricing law and the specimen).
  // The message is short enough that its trailing [rule: claim-bars] tag
  // survives the 300-char audit slice for typical ids (~216 chars with one
  // bar), so this entry alone classifies the live specimens; the ladder
  // stem below owns the tag-cut forms (a long bar list pushes the tag past
  // the slice — the BR#4562 tag-cut case).
  "claim-bars": "claim:held-publisher-bars",
  // BR#17095: the recorded-human-disposition drop fence (do.ts
  // applyBatchAuthorization) — every refusal is the server-side authority
  // verification working (BR#2480/BR#6432): the executor supplies an ask
  // reference, never the authority itself, and each refusal names its own
  // cure (file the ask and let a human answer it; recheck the target's live
  // park state; name the ids in the answer). They join
  // drop:held-human-authority (pricing above). The messages are short
  // enough that their trailing [rule: …] tags survive the 300-char audit
  // slice, so these entries own the anchored forms; the ladder stem below
  // owns the tag-cut forms (BR#8911's interpolated answer text pushed the
  // batch-auth-not-batch tag past the slice — breach card BR#8996).
  "batch-auth-ask-id": "drop:held-human-authority",
  "batch-auth-ask-missing": "drop:held-human-authority",
  "batch-auth-unanswered": "drop:held-human-authority",
  "batch-auth-not-human": "drop:held-human-authority",
  "batch-auth-not-batch": "drop:held-human-authority",
  "batch-auth-target-not-parked": "drop:held-human-authority",
  "batch-auth-target-protected": "drop:held-human-authority",
  "batch-auth-target-rebound": "drop:held-human-authority",
  "batch-auth-target-out-of-scope": "drop:held-human-authority",
};

export function breachClass(reason: string): string {
  const r = reason.toLowerCase();
  // BR#4295: the audited rule tag classifies FIRST. Anchored at the end —
  // a tag cut mid-way by the 300-char slice fails this match and falls
  // through to the message ladder, exactly like a suffix-less legacy reason.
  const ruleTag = r.match(/\[rule: ([a-z0-9-]+)\]$/);
  if (ruleTag && RULE_BREACH_CLASSES[ruleTag[1]]) return RULE_BREACH_CLASSES[ruleTag[1]];
  // BR#3337: lifecycle-edge rejections are claim races — two dispatchers
  // raced for one card and the lifecycle table refused the double-claim
  // (`task: 'in_progress' → 'in_progress' not allowed (allowed: …)` /
  // `status 'x' is terminal for task`). Benign and self-healing: the loser
  // skips and the winner proceeds. Observable as claim_race, never a breach.
  if (r.includes("not allowed (allowed:") || r.includes("is terminal for")) return "claim_race";
  // BR#6135 takeover refusals, tag-cut variant: the takeover messages
  // interpolate ids/actors/principals, so a >300-char audit slice can cut
  // the trailing [rule: takeover-*] tag (BR#4295 anchoring) — the ladder
  // owns the structural shape then, folding to the same never-breach
  // families the tag table uses (the BR#3611 lesson: match the structure,
  // not a sentence literal). Verdict-duty needs no leg of its own — its
  // text carries "separation of duties" and falls to gate:separation below.
  if (r.includes("claim takeover applies to an in_progress task")) return "claim_race"; // takeover-target
  if (r.includes("owner/web/human-anchored")) return "claim_race"; // takeover-authority
  if (r.includes("was taken over by") || r.includes("you are the superseded holder")) return "claim_race"; // takeover-stale-holder
  if (r.includes("the wait owns the exit, not the executor")) return "release_held"; // takeover-held
  // BR#3429: ownership-gate rejections are claim races too — a non-owner
  // (dispatched session vs runner-held claim) tried to release a claimed
  // card. The gate refuses, the loser skips, the owner/human decides.
  // Symmetric with the runner (dispatch.rs is_claim_race_error). Specimen: BR#3427.
  // BR#3611: match the STRUCTURAL pair, not a sentence literal — the runner
  // already does (`is_claim_race_error`: "claimed by" + "only the owner").
  // PR #210 (8a1acbd) edited the guard's wording ("a human" → "a human, or
  // an unblock duty holding proof of the met exit condition") and the old
  // literal stopped matching, silently re-arming breach cards on the
  // ownership key (specimen BR#3610). Both wordings contain
  // `is claimed by <owner> — only the owner`; future wording edits stop
  // re-breaking this classifier.
  if (r.includes("claimed by") && r.includes("only the owner")) return "claim_race";
  if (r.includes("pr link")) return "gate:review-needs-pr";
  if (r.includes("unreviewed")) return "gate:done-unreviewed";
  if (r.includes("references no git repository")) return "gate:no-repo";
  if (r.includes("without receipts")) return "gate:verdict-receipts";
  if (r.includes("separation of duties")) return "gate:separation";
  if (r.includes("open child")) return "gate:open-children";
  if (r.includes("cannot block")) return "gate:verdict-no-blocked";
  if (r.includes("never reviewed")) return "gate:verdict-no-in_review";
  // BR#3738: the BR#3578 fail-closed typed-await park gates. Both rejections
  // come from one rule (blocked-needs-typed-await), but the causes differ: a
  // park with no grammar-valid await_event at all vs a park whose await_event
  // fails the closed grammar (specimen BR#3731 event 1, 2026-10-26: a
  // run_success await with run_id as a NUMBER — validateAwaitEvent refuses,
  // the corrected string retry 32s later succeeded, proving the gate not the
  // park was rejected). The audited reason is the thrown message sliced to
  // 300 chars (do.ts) and both messages embed AWAIT_GRAMMAR_DOC (~290 chars),
  // so the "[rule: …]" tag never survives the slice — these matches key on
  // the message stems, which live inside it. Structural fragments, not
  // sentence literals (BR#3612's wording-drift lesson).
  if (r.includes("malformed await_event")) return "gate:malformed-await-event";
  if (r.includes("requires a typed await_event")) return "gate:blocked-needs-typed-await";
  // BR#3986: the multi-atom + self-referential park rejections (same rule,
  // distinct causes — a conjunction the sweep could only partially gate vs a
  // park deadlocked on its own done).
  if (r.includes("self-referential await")) return "gate:self-referential-await";
  if (r.includes("machine atoms (")) return "gate:multi-atom-condition";
  // BR#4563: the BR#4067 release-hold backstop (decide()) refusing a MACHINE
  // silence/owner-death release — benign by design: the typed wait / the
  // train queue owns the exit, the sweep holds ("wait it out or let a
  // human/owner release"). Match the rule identifiers — code names, stable
  // under message wording drift (BR#3611/BR#3612 lesson), and present in the
  // audited reason whether or not the " [rule: …]" tag survived the 300-char
  // slice. Specimens: TASK-016 (typed pr_merged park, BR#4563),
  // BR#3727/BR#4068 (merge-train bounced, BR#4573/BR#4578).
  if (r.includes("release-holds-typed-await")) return "release:held-typed-await";
  if (r.includes("release-holds-train-queue")) return "release:held-train-queue";
  // BR#4562: the release-hold guards' invariant language, for when the
  // "[rule: …]" tag is cut by the 300-char audit slice — the train-queue
  // message runs 302 chars with a long repo name
  // (state-vector/superpositional), slicing the tag mid-way exactly like the
  // AWAIT_GRAMMAR_DOC case above. The invariant stems live well inside the
  // slice; both guards' messages carry exactly one of them.
  if (r.includes("must not destroy the wait") || r.includes("must not destroy the queue slot"))
    return "release_held";
  // BR#7008/BR#7028: the durable-execution mutation fence refusing a stale
  // bound writer — expired lease, quiesced/stopping attempt, claim or
  // generation mismatch. The message's own instruction is stop/checkpoint/
  // re-establish before resuming; complying runners are the flow working,
  // so the refusal is priced never-a-breach (thresholds above). Match the
  // structural fragment "execution mutation fenced", not the whole sentence
  // (BR#3611/BR#3612 wording-drift lesson); it sits ~15 chars in, far inside
  // the 300-char audit slice, so the classification survives any tail.
  if (r.includes("execution mutation fenced")) return "execution_fence";
  // BR#7684: the review round's revision fence refusing a stale or mismatched
  // verdict binding — the duty's captured review_subject revision is missing
  // or does not equal the subject's live work_revision (do.ts review-result
  // guard, do.ts:6647). Match the structural fragment "stale or missing
  // review subject_revision", not the whole sentence (BR#3611/BR#3612
  // wording-drift lesson); it sits ~7 chars in, far inside the 300-char
  // audit slice, so the classification survives any tail. Specimens: 3
  // compliant fence events on BR#7509 (2026-11-07, captured 'legacy'
  // sentinel vs re-submitted parent) folded "unclassified" and raised
  // BR#7684; second specimen BR#7761 (3 events 2026-11-07 16:44–17:09Z,
  // breach card BR#8034) coalesced identically; priced never-a-breach above.
  if (r.includes("stale or missing review subject_revision")) return "review_fence";
  // BR#17878: the unclaimed-review submission fence's tag-cut/bare backstop
  // (do.ts claim-time binding guard): claiming a review duty whose spawn-time
  // review_offer no longer matches the subject's live work_revision is
  // refused with "gate: this unclaimed review belongs to a different
  // submission; request the current independent review" — the fence refusing
  // a stale claim binding is the system working (the duty stays fenced to
  // the submission it was spawned for; the refusal's own instruction names
  // the cure, and the same guard auto-spawns the fresh round when the
  // subject rests in_review), priced never-a-breach above. The throw is
  // bare — no [rule:] tag — so the rule-tag table can't own it; match the
  // structural fragment "unclaimed review belongs to a different
  // submission", not the whole sentence (BR#3611/BR#3612 wording-drift
  // lesson); it sits ~11 chars in, far inside the 300-char audit slice, so
  // the classification survives any tail. Specimen: BR#17846, 3 claim
  // refusals 2026-11-20 12:53:23–12:53:26Z after the parent re-submitted
  // twice past the duty's spawn offer (breach card BR#17878).
  if (r.includes("unclaimed review belongs to a different submission"))
    return "claim:held-stale-review";
  // BR#18402: the review-acceptance legs-coverage fence (do.ts:8801, the
  // doTransition review_result path): an accepted_pr verdict whose legs do
  // not cover the exact submitted pull request legs — or an
  // accepted_direct_main that is not the recorded landing commit — is
  // refused with "gate: review acceptance must cover the exact submitted
  // pull request legs or recorded landing commit". The refusal IS the
  // acceptance-coverage law working: the verdict stays fenced to the exact
  // submitted legs (BR#6740), zero state destroyed, and the duty's legal
  // exit — a findings verdict plus a bounce naming the exact repair —
  // stays open, so it joins the never-a-breach family (thresholds above).
  // The throw is bare — no [rule:] tag — so the rule-tag table can't own
  // it; match the structural fragment "review acceptance must cover the
  // exact submitted", not the whole sentence (BR#3611/BR#3612
  // wording-drift lesson); it sits ~6 chars in (after "gate: "), far
  // inside the 300-char audit slice, so the classification survives any
  // tail. The shared stem also owns the sibling direct-main arm (do.ts:8805,
  // "…must cover the exact submitted commit") — the same fence for
  // commit-kind submissions. Specimen: BR#18399 (verify duty for BR#18391 /
  // superpositional cure PR #3644): the parent's submitted leg pinned
  // #3644 to "93cdc3732" — the bound red base head, abbreviated, not a
  // prefix of the PR's real head 3794d0eb… — so no legal acceptance could
  // ever cover it; 3 refusals 2026-11-21 02:28:42–02:31:26Z, then a lawful
  // findings close with the leg-sha-rebind bounce (breach card BR#18402).
  if (r.includes("review acceptance must cover the exact submitted"))
    return "review:held-submitted-legs";
  // BR#9703: the recovery review's replacement-binding gate (do.ts:7387, the
  // doTransition unblock_result path): a task-recovery duty closing in_review
  // with unblock_result {kind:"reblocked"} is refused with "gate: recovery
  // review requires a different observable condition bound to this blocked
  // task" unless the parent's blocked.repairing binding points at THIS duty
  // with the matching wait episode and the replacement await_event is a
  // genuinely different observable condition (isRepairReplacement). The gate
  // refusing an invalid replacement binding is the system working — zero
  // state destroyed, the parent's typed wait stays intact, and the duty's
  // legal path (a valid replacement or a receipt-backed disposition) stays
  // open — so it joins the BR#4562/BR#6654/BR#7008/BR#7684 never-a-breach
  // pricing family. Match the structural fragment "different observable
  // condition", not the whole sentence (BR#3611/BR#3612 wording-drift
  // lesson); the throw carries no [rule:] tag and the stem sits ~33 chars
  // in, far inside the 300-char audit slice, so the classification survives
  // any tail. Specimen: BR#9662, 3 terminal gate rejections 2026-11-09
  // 13:21:53–13:26:19Z after the hub re-fenced the parent's repairing
  // binding to a successor duty — the duty stopped per the retry law,
  // documented the reblocked arm structurally infeasible, and closed done on
  // a receipt-backed disposition (breach card BR#9703).
  if (r.includes("different observable condition")) return "rebind_fence";
  // BR#14512: the wait-recovery close fence (do.ts:7754, the doTransition
  // in_review path): a task-recovery duty carrying a wait_episode that
  // transitions to in_review with NO unblock_result while its subject is
  // still blocked with the blocked.repairing binding on THIS duty + episode
  // is refused with "gate: this wait recovery must submit an observable
  // replacement or record an authorized disposition before review". The gate
  // refusing a bare close IS the system working — zero state destroyed, the
  // parent's typed wait stays intact, and the duty's legal paths (submit a
  // genuinely different observable via unblock_result {kind:"reblocked"}, or
  // record a receipt-backed disposition and let the coordinated parent
  // release dissolve the binding) stay open — so it joins the
  // BR#4562/BR#6654/BR#7008/BR#7684/BR#9703 never-a-breach pricing family.
  // Match the structural fragment "observable replacement or record an
  // authorized disposition", not the whole sentence (BR#3611/BR#3612
  // wording-drift lesson); the throw carries no [rule:] tag and the stem
  // sits ~40 chars in, far inside the 300-char audit slice, so the
  // classification survives any tail. Specimen: BR#13588 (task-recovery
  // repeated_failure duty on BR#42), 3 terminal gate rejections 2026-11-13
  // 12:04:24–12:19:32Z across two executor generations — gen-2 answered the
  // fence by recording the receipt-backed disposition (BR#14504) and gen-3
  // reconciled it before any repeat; neither destroyed state, and both
  // stopped per the retry law (breach card BR#14512).
  if (r.includes("observable replacement or record an authorized disposition")) return "wait_close_fence";
  // BR#6740: the doTransition exit gate for typed execution waits — an
  // ordinary transition/ask/timeout on a card whose exit a durable execution
  // wait owns (meta.blocked.await_event local_handoff/executor_capability, or
  // a local handoff preparing/waiting). The refusal IS the wait owning the
  // exit — the BR#4562 pricing law again: the gate succeeding is the system
  // working. Match the structural fragment "typed local/capability wait owns
  // this exit", not the whole sentence (BR#3611/BR#3612 wording-drift
  // lesson); the throw carries no [rule:] tag and runs ~104 chars, well
  // inside the 300-char audit slice, so the classification survives any tail.
  // Specimen: BR#6642, 3 events 2026-11-05 23:30:41–58Z (breach card BR#6740).
  if (r.includes("typed local/capability wait owns this exit")) return "release:held-execution-wait";
  // BR#9534: the done-close-legs receipts gate (machine.ts done-close-legs
  // rule, BR#3361) refusing a done whose Done-when/note derives terminal GH
  // close legs with neither a closure receipt nor a closed close-duty child.
  // The refusal IS the receipts contract working — the message prescribes
  // its own cure (carry the receipt, or the retry auto-derives the
  // close-duty child, do.ts spawnCloseLegDuty), so one compliant close flow
  // emits 2-3 of these events (attempt → refusal → auto-derive → clarified
  // done → child superseded). Match the structural fragment "terminal close
  // leg(s) not receipted" — it OPENS the message, far inside the 300-char
  // audit slice; the trailing " [rule: done-close-legs]" tag does NOT
  // survive it (the message runs ~340 chars — the BR#4562 tag-cut case), so
  // the rule-tag table can't own this class. Specimen: 3 events on BR#9497,
  // 2026-11-09 10:10:36–10:13:07Z (the verify done for GH#3089 derived a leg
  // the merge train owned; the train closed the issue at merge a0794a3c —
  // zero orphan legs, fully compliant), folded "unclassified" and raised
  // breach card BR#9534. The class is named so the Log says WHAT fenced.
  if (r.includes("terminal close leg(s) not receipted")) return "close_leg_fence";
  // BR#7721: the execution-acceptance review gate (do.ts:7622) — a verify
  // duty's accepted_execution verdict on a card with no execution
  // completion contract or no submitted execution_result is refused with
  // "gate: execution acceptance requires an execution contract and the
  // subject's submitted execution_result". The refusal IS the
  // completion-kind enforcement working — the BR#4562/BR#6654/BR#7008/
  // BR#7684 pricing family again. Match the structural fragment "execution
  // acceptance requires", not the whole sentence (BR#3611/BR#3612
  // wording-drift lesson); it sits ~6 chars in, far inside the 300-char
  // audit slice, so the classification survives any tail. Specimen:
  // BR#7699, 3 events 2026-11-07 09:20:32–09:23:47Z (breach card BR#7721).
  if (r.includes("execution acceptance requires")) return "execution_acceptance_fence";
  // BR#9820: the execution receipts gates' tag-cut/bare backstop (the same
  // two rules whose anchored [rule: …] tags the table above owns). Match
  // the structural PAIR, not a sentence literal (BR#3611/BR#3612 lesson):
  // "requires execution_result" AND one of the rule-openers "execution
  // submission" / "execution completion". The pair keeps the
  // analysis-done gate's reasons ("analysis <id> requires execution_result
  // …" — no execution-submission/completion stem) OUT of this class: they
  // belong to the analysis receipts gate (PR #450, gate:analysis-outcome),
  // whose loose "requires execution_result" stem must stay AFTER this arm
  // when rebasing so the execution gates classify under their own name.
  // The pair also owns the bare do.ts backstop throw ("execution
  // completion requires execution_result with the actual outcome and
  // receipts; …") which carries no [rule:] tag at all. Both stems sit well
  // inside the 300-char audit slice (the pair opens the message), so the
  // classification survives any tail. Specimens: BR#9692 (breach card
  // BR#9820) and BR#9664 (breach card BR#9761, coordination ask BR#10579).
  if (r.includes("requires execution_result") && (r.includes("execution submission") || r.includes("execution completion")))
    return "gate:execution-result-missing";
  // BR#14689: the interactive-claim human-decision fence (execution-work.ts
  // assertInteractiveClaim :117, reached from the interactive claim op
  // do.ts:6471 and the direct-interactive-claim transition path do.ts:7819)
  // refusing a claim on a card whose exit an open human decision owns — a
  // bound ask, or an open human-routed child question — with "gate: an open
  // human decision owns this exit; answer it before claiming". The refusal
  // IS the BR#6068 pause law working: the open ask owns the exit until it is
  // answered, zero state destroyed, and the refusal's own instruction is the
  // cure (answer it; the answer auto-resumes the flow). The throw carries no
  // [rule:] tag, so the table above can't own it; match the structural
  // fragment "an open human decision owns this exit", not the whole sentence
  // (BR#3611/BR#3612 wording-drift lesson); it sits ~7 chars in, far inside
  // the 300-char audit slice, so the classification survives any tail.
  // Specimen: BR#14684, 3 refusals 2026-11-15 12:44:57–12:47:17Z during the
  // open human gate ask BR#14688 (main-red merge hold) — answered 12:48:17Z,
  // re-claim succeeded 12:48:42Z; folded "unclassified" and raised breach
  // card BR#14689. Priced never-a-breach (thresholds above). BR#22008: the
  // fence throw now carries the typed rule tag — match it FIRST; the prose
  // fragment stays as the pre-typing backstop.
  if (r.includes("[rule: human-decision-owns-exit]") || r.includes("an open human decision owns this exit")) return "claim:held-human-decision";
  // BR#15643: the publisher-confirmation claim-bars gate's tag-cut backstop
  // (the same rule whose anchored [rule: claim-bars] tag the table above
  // owns). Match the structural fragments "unmet bars" / "requested further
  // confirmation" — invariant stems of the message (the BR#3611/BR#3612
  // wording-drift lesson), both sitting well inside the 300-char audit
  // slice, so the classification survives any tail. The claim:held-human-
  // decision arm above keeps its own wording, and the claim-bars message's
  // "a done child task" phrase contains neither "open child" nor any other
  // captured stem, so done-open-children rejections stay in
  // gate:open-children.
  if (r.includes("unmet bars") || r.includes("requested further confirmation"))
    return "claim:held-publisher-bars";
  // BR#14071: the analysis-done gate (machine.ts analysis-done-needs-outcome
  // rule) refusing a done whose body carries no execution_result
  // {outcome,receipts} — "analysis <id> requires execution_result
  // {outcome,receipts} describing its actual findings. …". The refusal IS
  // the analysis receipts contract working. Match the structural fragment
  // "requires execution_result" — it sits ~18 chars in, far inside any
  // slice, so the classification survives every tail (the BR#3611/BR#3612
  // wording-drift lesson). The tag table owns the anchored form (the live
  // storm's folded reasons — the gap was simply no entry anywhere); this
  // stem owns the wrapper forms, where text follows the tag and the
  // anchored tag match fails (the BR#9510 merged-provenance close's own
  // summary appends "; the landed legs stamp stands …" after the
  // message+tag). Specimen: 3+ events on BR#6074, 2026-11-12
  // 21:04–21:08Z, folded "unclassified", raised breach card BR#14071. The
  // emitter now derives the execution_result for analysis parents (do.ts
  // closeAdmittedMergedCard), so a compliant machine close emits ZERO of
  // these refusals — the default threshold 3 prices only genuinely
  // stubborn loops; no BREACH_THRESHOLDS entry.
  if (r.includes("requires execution_result")) return "gate:analysis-outcome";
  // BR#15659: the human sign-off completion fence, tag-cut/bare form — the
  // structural fragment "human sign-off task" (the guard's message,
  // machine.ts human-signoff-done rule) survives any slice; the anchored
  // [rule: human-signoff-done] tag above fires first (BR#4295 anchoring).
  // Fragment uniqueness: the only generator of this text is the
  // human-signoff-done guard, so no sister gate can be captured.
  if (r.includes("human sign-off task")) return "close:held-human-signoff";
  // BR#27353: the infrastructure close-protection fence (machine.ts
  // infrastructure-close-protection rule, BR#5061 tightened by BR#5151),
  // tag-cut/bare form — the message runs ~370 chars, so the trailing
  // [rule: infrastructure-close-protection] tag never survives the 300-char
  // audit slice and the rule-tag table can't own it (the BR#9534
  // done-close-legs case); this stem owns every form. Match the structural
  // fragment "infrastructure/merge-train lane card", not the whole sentence
  // (BR#3611/BR#3612 wording-drift lesson); it sits ~15 chars in, far
  // inside the 300-char audit slice, so the classification survives any
  // tail. Fragment uniqueness: the only generator of this text is the
  // infrastructure-close-protection guard — the sibling
  // batch-auth-target-protected refusal says "standing lane/infrastructure
  // card" and keeps its own drop:held-human-authority class. Specimen:
  // BR#27348, 3 refused agent-actor done attempts 2026-12-11
  // 02:24:55–02:30:21Z shortly after its cure landed to main (breach card
  // BR#27353).
  if (r.includes("infrastructure/merge-train lane card")) return "close:held-infrastructure";
  // BR#17493: the recovery-disposition close gate (do.ts:17738,
  // requireAttemptDiagnosisContinuation, reached from the doTransition write
  // boundary do.ts:8570 for an in_review/done submission by a task-recovery
  // duty): closing an execution-environment recovery duty is refused with
  // "gate: diagnosis of <subject> still needs a continuation — reconcile the
  // effect, record an admissible retry, or bind a real repair dependency or
  // a decision to that task" while the subject's execution_diagnosis is live
  // (matching generation+hold) and has no actionable continuation — a valid
  // recovery permit, a startup ask, a real typed repair wait, a live
  // board-side binding (depends_on edge or bound decision) plus the duty's
  // own receipt-backed result, or a demonstrably cleared dispatch gate on
  // the subject (BR#17396, exits BR#17881).
  // The refusal IS the recovery-disposition contract working: zero state is
  // destroyed, the subject's admission hold stays bound, and the message
  // names its own cure (the BR#17396 test parks the subject on a br_done
  // repair wait and the same submission then passes). The throw carries no
  // [rule:] tag, so the table above can't own it; match the structural
  // fragment "still needs a continuation", not the whole sentence
  // (BR#3611/BR#3612 wording-drift lesson); it sits ~28 chars in, far inside
  // the 300-char audit slice, so the classification survives any tail, and
  // it is unique to this throw (no sister gate generates the phrase).
  // Specimen: BR#17432 (system:recovery duty for BR#16941's gen-9 stopped
  // attempt, hold retry_budget), 3 close-leg refusals 2026-11-20
  // 00:09:29–00:13:22Z while the duty's reconciled-delivered close legs
  // fired before the bound disposition existed (decision BR#17489 proposed
  // mid-window) — the gate's FIRST live firings, 49 minutes after BR#17396
  // landed it; folded "unclassified" and raised breach card BR#17493.
  if (r.includes("still needs a continuation")) return "recovery:held-diagnosis";
  // BR#17095: the human-authority supersede fences, tag-cut/bare forms.
  // (a) The supersede-authority guard (machine.ts, BR#2480/BR#3913) is a
  // BARE throw — no [rule:] tag — so only this stem can own it; the stem
  // sits ~12 chars in (after "task BR#NNNNN "), far inside the 300-char
  // audit slice, so the classification survives any tail. (b)
  // applyBatchAuthorization's batch-auth-not-batch refusal, whose
  // interpolated answer text can push the trailing [rule: …] tag past the
  // slice (BR#8911's form — breach card BR#8996). Match the structural
  // fragments, not sentence literals (BR#3611/BR#3612 wording-drift
  // lesson); each fragment is unique to its generator (the
  // close:held-human-signoff message says "human-authoritative", never
  // "cannot be superseded by an agent session").
  if (r.includes("cannot be superseded by an agent session")) return "drop:held-human-authority";
  if (r.includes("not a batch supersede authorization")) return "drop:held-human-authority";
  return "unclassified";
}

/** Per-event breach class: the four op shapes are their own classes; a
 *  transition_rejected is classified by its rejection reason (breachClass).
 *  Exported for the fold (BR#3443) — the caller needs the same per-key
 *  classification to advance open cards' high-water marks. */
export function classOf(e: BreachEvent): string {
  if (e.op === "invariant_violation") return "invariant";
  if (e.op === "spawn_skipped") return "spawn-while-open";
  if (e.op === "replay_mismatch") return "replay";
  return breachClass(e.reason);
}

/** Fold events into breaches: same (task, class) within the window is ONE
 *  breach once its threshold is crossed, and never re-raised while its key
 *  is open. Raising is the caller's guarded effect. BR#3443: the caller can
 *  also pass a per-key fold high-water — events at or below it were already
 *  folded into a prior breach card (open coalescing + closed adjudication),
 *  so a closed card's close never re-arms its key. */
export function detectBreaches(
  events: BreachEvent[],
  openKeys: Set<string>,
  opts?: { windowMs?: number; highWater?: Map<string, number> },
): Breach[] {
  const windowMs = opts?.windowMs ?? BREACH_WINDOW_MS;
  const highWater = opts?.highWater;
  const relevant = events.filter((e) =>
    ["transition_rejected", "invariant_violation", "spawn_skipped", "replay_mismatch"].includes(e.op),
  );
  relevant.sort((a, b) => a.ts - b.ts);
  const groups = new Map<string, Breach>();
  for (const e of relevant) {
    const klass = classOf(e);
    const key = `${e.task}|${klass}`;
    // BR#3443: events at or below the key's high-water were already folded
    // into a prior breach card — they never re-qualify on a later trigger.
    const hw = highWater?.get(key);
    if (hw !== undefined && e.ts <= hw) continue;
    const g = groups.get(key);
    if (g) {
      if (e.ts - g.first_ts <= windowMs) {
        g.count++;
        g.last_ts = e.ts;
      }
    } else {
      groups.set(key, { key, task: e.task, klass, count: 1, first_ts: e.ts, last_ts: e.ts, sample: e.reason.slice(0, 200) });
    }
  }
  return [...groups.values()].filter((b) => b.count >= (BREACH_THRESHOLDS[b.klass] ?? BREACH_THRESHOLDS.default) && !openKeys.has(b.key));
}
