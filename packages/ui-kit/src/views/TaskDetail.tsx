import { useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Btn, Chip, type ChipTone, TextArea, TextInput } from "./index-kit";
import { kbApi } from "../server/kb";
import type { KbAsk } from "../server/kb";
import { md, AskOptions, askOptionVariant } from "./decide";
import { AskContext } from "./AskContext";
import { AskActionBtn, askActionPlan } from "./askTemplate";
import type { KbArtefact, KbVersion } from "../server/kb";
import { kindOf, rel } from "../server/views";
import { linkifyHtml, escHtml, getCardLinkOpener } from "./refs";
import { useKb } from "../server/kbStore";
import { ClaimLocallyBtn } from "./claimLocally";
import { CopyContextBtn } from "./copyContext";
import { SupersedeBtn } from "./supersede";
import { OwnerOverrides } from "./ownerOverrides";
import { ExecutionModel, ExecutionStatus } from "./ExecutionModel";
import { CompletionBar, ProgressPercentage } from "./TaskProgress";
import { ExecutionHistoryEventSchema, executionHistorySummary } from "@bridge/contracts";
import { StartupWaitNotice } from "./StartupWaitNotice";
import { LaneDetail, isLaneCard } from "./LaneDetail";

export const SENTIMENT_CHIP: Record<string, ChipTone> = {
  going_well: "done",
  neutral: "neutral",
  struggling: "diag",
  converging: "scope",
  diverging: "urgent",
};

/** Unified history: one log holds progress notes AND state changes, typed. */
export const HISTORY_CHIP: Record<string, ChipTone> = {
  execution: "scope",
  progress: "scope",
  transition: "warn",
  create: "done",
  update: "muted",
  reassign: "urgent",
};
export const HISTORY_LABEL: Record<string, string> = {
  execution: "execution",
  progress: "log",
  transition: "state",
  create: "created",
  update: "edited",
  reassign: "reaped",
};

/** related is enrichment (dep-graph titles fall back to the live board store) —
 *  bounded so a cold DO can't hold the panel hostage (BR#3462 leg 3). */
const RELATED_TIMEOUT_MS = 5000;
/** essential sections (card + history) get a longer leash than the
 *  non-essential related enrichment — but NEVER none: a hung fetch used to
 *  leave the panel a bare shell with no error and no retry (the desktop
 *  detail-window "minimal content" report, 2026-10-26). */
const SECTION_TIMEOUT_MS = 15000;

/** race a section's fetch against a timeout — every section answers, one way or another */
async function withTimeout<T>(promise: Promise<T>, ms: number, label: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      promise,
      new Promise<never>((_, reject) => {
        timer = setTimeout(() => reject(new Error(`${label}: no answer in ${ms / 1000}s — retry`)), ms);
      }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

export function SentimentBar({ tasks }: { tasks: KbArtefact[] }) {
  const inFlight = tasks.filter((t) => ["in_progress", "blocked", "todo"].includes(t.status));
  const sentiments = inFlight
    .map((t) => (t.meta as any)?.last_progress?.sentiment as string | undefined)
    .filter(Boolean) as string[];
  if (sentiments.length === 0) return null;
  const counts: Record<string, number> = {};
  for (const s of sentiments) counts[s] = (counts[s] ?? 0) + 1;
  const order = ["going_well", "converging", "neutral", "diverging", "struggling"];
  const total = sentiments.length;
  const dominant = order.find((s) => counts[s]) ?? "";
  return (
    <div className="sentiment-bar-box" title="aggregate sentiment across in-flight tasks">
      <div className="sentiment-bar">
        {order.map((s) =>
          counts[s] ? (
            <div
              key={s}
              className={`sb-seg sb-${s}`}
              style={{ width: `${(counts[s] / total) * 100}%` }}
              title={`${s}: ${counts[s]}`}
            />
          ) : null,
        )}
      </div>
      <span className="muted-note">
        {total} in flight · leaning <b>{dominant.replace("_", " ")}</b>
        {counts.struggling ? ` · ${counts.struggling} struggling` : ""}
      </span>
    </div>
  );
}


/** Delegated click on a linkified container: card refs (a[data-task-ref]) on
 *  a plain left click resolve local handler → shell opener (desktop: open an
 *  OS window) → browser default (follow the permalink href). Modified clicks
 *  (cmd/ctrl/shift/alt/middle) always fall through, so the browser does what
 *  the href promises — new tab, copy link address (BR#4015). */
function refClickNav(onOpen?: (id: string) => void) {
  return (e: React.MouseEvent<HTMLElement>) => {
    if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey || e.button !== 0) return;
    const a = (e.target as HTMLElement | null)?.closest?.("a[data-task-ref]");
    if (!a) return;
    const id = a.getAttribute("data-task-ref");
    if (!id) return;
    const open = onOpen ?? getCardLinkOpener();
    if (!open) return;
    e.preventDefault();
    e.stopPropagation();
    open(id);
  };
}

/** Linkified plain text (BR#4015): card refs as real anchors, URLs and
 *  github refs auto-linked. No markdown — titles, facts. */
export function RefText({ text, onOpen }: { text: string; onOpen?: (id: string) => void }) {
  return (
    <span
      onClick={refClickNav(onOpen)}
      dangerouslySetInnerHTML={{ __html: linkifyHtml(escHtml(text)) }}
    />
  );
}

/** Show the kernel of a long text; full text behind a "more" toggle. Both
 *  halves render linkified — blocked reasons are the ref-dense text there is. */
export function LongText({ text, limit, onOpen }: { text: string | undefined; limit: number; onOpen?: (id: string) => void }) {
  const t = (text ?? "").trim();
  if (!t) return null;
  const linked = (s: string) => (
    <span
      onClick={refClickNav(onOpen)}
      dangerouslySetInnerHTML={{ __html: linkifyHtml(escHtml(s)) }}
    />
  );
  if (t.length <= limit) return linked(t);
  return (
    <details className="longtext">
      <summary>{t.slice(0, limit).trimEnd()}… <span className="lt-toggle">more</span></summary>
      <span className="lt-full">{linked(t)}</span>
    </details>
  );
}

/** Resume contracts enumerate their conditions "(1) … (2) …" — split them into
 *  discrete items so the panel shows a checklist, not a wall. */
export function splitConditions(s: string | undefined): string[] {
  const t = (s ?? "").trim();
  if (!t) return [];
  const marks = t.match(/\(\d\)/g);
  if (!marks || marks.length < 2) return [t];
  const parts = t.split(/\(\d\)\s*/).map((x) => x.trim()).filter(Boolean);
  return parts.length > 1 ? parts : [t];
}

function trunc(s: string | undefined, n: number): string {
  const t = (s ?? "").trim();
  return t.length > n ? `${t.slice(0, n).trimEnd()}…` : t;
}


/** Markdown rendered for reading, linkified (BR#4015): card refs navigate
 *  in-panel (delegated click), URLs + github refs open in a new tab.
 *  `repo` resolves PR/issue-number refs (card meta.provenance.repo). */
export function MdRef({ text, onOpen, repo }: { text: string | undefined; onOpen?: (id: string) => void; repo?: string }) {
  const html = linkifyHtml(md(text ?? ""), { repo });
  if (!html.trim()) return null;
  return (
    <span
      onClick={refClickNav(onOpen)}
      dangerouslySetInnerHTML={{ __html: html }}
    />
  );
}


/** Long-form markdown that starts collapsed at its kernel. */
function MdLong({ text, limit = 260, onOpen, repo }: { text: string | undefined; limit?: number; onOpen?: (id: string) => void; repo?: string }) {
  const s = (text ?? "").trim();
  if (!s) return null;
  if (s.length <= limit) return <div className="md-body"><MdRef text={s} onOpen={onOpen} repo={repo} /></div>;
  return (
    <details className="longtext">
      <summary>{s.slice(0, limit).trimEnd()}… <span className="lt-toggle">more</span></summary>
      <div className="md-body lt-full"><MdRef text={s} onOpen={onOpen} repo={repo} /></div>
    </details>
  );
}

/** Typed execution events retain their full reason even when ledger summaries are bounded. */
export function TaskHistoryLine({ version: v, onOpen, repo }: { version: KbVersion; onOpen?: (id: string) => void; repo?: string }) {
  const event = v.action === "execution" ? ExecutionHistoryEventSchema.safeParse(v.data) : null;
  const label = event?.success ? event.data.kind === "model_escalated" ? "escalation" : event.data.kind === "model_started" ? "model" : "handoff"
    : HISTORY_LABEL[v.action] ?? v.action;
  const summary = event?.success ? executionHistorySummary(event.data) : v.summary;
  return (
    <li className="card-history-entry">
      <div className="card-history-note"><MdLong text={summary} limit={400} onOpen={onOpen} repo={repo} /></div>
      <div className="card-history-meta">
        {v.actor && <span>{v.actor}</span>}
        <time dateTime={new Date(v.ts).toISOString()}>{rel(v.ts)}</time>
        <Chip tone={HISTORY_CHIP[v.action] ?? "muted"}>{label}</Chip>
      </div>
    </li>
  );
}

const HISTORY_PAGE_SIZE = 5;

function TaskFacts({ facts }: { facts: Array<[string, ReactNode]> }) {
  return (
    <dl className="audit task-facts">
      {facts.filter(([, value]) => value !== undefined).map(([label, value]) => (
        <div key={label} className="fact-row"><dt>{label}</dt><dd>{value}</dd></div>
      ))}
    </dl>
  );
}

interface TaskMeta {
  session?: string;
  blocked?: { reason?: string; unblock_condition?: string; ts?: number };
  superseded_reason?: string;
  superseded_by?: string;
  last_progress?: { note?: string; sentiment?: string; actor?: string; ts?: number; completion_pct?: number; confidence_pct?: number; risk_pct?: number; context_pct?: number };
  attempt?: { by?: string; attempts?: number; last_reason?: string };
  qualification?: { state?: string; how?: string; by?: string; bars?: string[] };
  /** BR#14366 (ADR BR#14118): structured acceptance criteria authored by analysis/human. */
  acceptance?: { criteria: { id: string; statement: string; kind: "machine" | "receipt" | "human" }[]; authored_by: string; basis: string };
  /** Per-criterion verdicts once a verify round carries them (BR#14366). */
  review_result?: { kind?: string; criteria?: { id: string; verdict: "met" | "unmet" | "na"; receipt: string }[] };
  subprocess?: { reason?: string; budget_minutes?: number; deadline_ts?: number };
  awaiting_ask?: { ask_id?: string };
  kind?: string;
  github?: string;
  provenance?: { repo: string; pr: number; merge_sha?: string; head_sha?: string; verdict_id?: string | null; session?: string | null; signer: string; merged_at?: number };
  [k: string]: unknown;
}

/** Full state of the item: identity, gauges, structured meta, facts. Read-only —
 *  the forms (progress / status) live further down; this is the display half.
 *  Shared with KnowledgeView (any artefact type gets the same treatment). */
export function TaskStateCard({ task, onChanged, onOpen, inCardDetail = false }: {
  task: KbArtefact & { meta?: TaskMeta; status_ts?: number; project?: string; created_by?: string };
  onChanged?: () => void;
  onOpen?: (id: string) => void;
  inCardDetail?: boolean;
}) {
  const m = (task.meta ?? {}) as TaskMeta;
  const lp = m.last_progress;
  const [ask, setAsk] = useState<KbAsk | null>(null);
  const [answerText, setAnswerText] = useState("");
  const [busy, setBusy] = useState(false);
  const [cardErr, setCardErrState] = useState<{ msg: string; ask?: string } | null>(null);
  // BR#22008 F5 — errors surface their typed fields: owns_exit_ask routes
  // the human to the open ask that owns the exit (struct, not prose regex).
  const setCardErr = (e: unknown, fallback: string) =>
    setCardErrState({ msg: (e as Error).message || fallback, ask: (e as any)?.owns_exit_ask || undefined });

  useEffect(() => {
    const id = m.awaiting_ask?.ask_id;
    if (!id) { setAsk(null); return; }
    let on = true;
    if (/^BR#\d+$/.test(id)) {
      // question NODE: it is a task — read it from the live board, artefact as fallback
      const fromBoard = useKb.getState().tasks.find((t) => t.id === id);
      if (fromBoard) {
        const am = (fromBoard.meta ?? {}) as any;
        setAsk({
          id, display: id, to: am.ask?.to ?? "any", question: fromBoard.title,
          options: am.ask?.options ?? [], urgency: am.ask?.urgency ?? "normal",
          status: ["done", "superseded"].includes(fromBoard.status) ? "answered" : "open",
          artefact_id: am.ask?.artefact_id, created_ts: fromBoard.created_ts,
        });
        return;
      }
      kbApi.artefact(id).then((a) => {
        if (!on) return;
        const am = (a.meta ?? {}) as any;
        setAsk({
          id, display: id, to: am.ask?.to ?? "any", question: a.title,
          options: am.ask?.options ?? [], urgency: am.ask?.urgency ?? "normal",
          status: ["done", "superseded"].includes(a.status) ? "answered" : "open",
          artefact_id: am.ask?.artefact_id, created_ts: a.created_ts,
        });
      }).catch(() => { if (on) setAsk(null); });
      return;
    }
    kbApi.ask(id).then((a) => { if (on) setAsk(a); }).catch(() => { if (on) setAsk(null); });
    return () => { on = false; };
  }, [m.awaiting_ask?.ask_id]);

  const answerAsk = async (answer: string) => {
    if (!ask || !m.awaiting_ask?.ask_id) return;
    setBusy(true);
    try {
      await kbApi.askAnswer(m.awaiting_ask.ask_id, answer);
      await useKb.getState().refresh();
      onChanged?.();
    } catch (e) { setCardErr(e, "failed"); useKb.getState().reportError("ask answer / unblock", e); } finally {
      setBusy(false);
    }
  };
  const unblock = async () => {
    setBusy(true);
    try {
      if (ask && m.awaiting_ask?.ask_id) await answerAsk("unblocked by human");
      else await kbApi.transition(task.id, "in_progress", { note: "unblocked by human — condition satisfied" });
      await useKb.getState().refresh();
      onChanged?.();
    } catch (e) { setCardErr(e, "failed"); useKb.getState().reportError("ask answer / unblock", e); } finally {
      setBusy(false);
    }
  };
  // BR#6135: the takeover click — the same in_progress door with takeover:true;
  // the server verifies the web-session human anchor, flips holder+owner atomically.
  const takeover = async () => {
    setBusy(true);
    try {
      await kbApi.transition(task.id, "in_progress", { takeover: true, note: "interactive takeover — human took the live claim" });
      await useKb.getState().refresh();
      onChanged?.();
    } catch (e) { setCardErr(e, "takeover failed"); useKb.getState().reportError("claim takeover", e); } finally {
      setBusy(false);
    }
  };
  // BR#16195: the human sign-off click — the done edge the sign-off fence
  // reserves for humans. role:human cards rest in_review with their accepted
  // verdict bound (BR#15659): machine closes are refused by design (machine.ts
  // human-signoff-done), so THIS click is the one legal close. It rides the
  // human web plane — the worker stamps actor `web:<login>` (HUMAN_ACTOR) —
  // and every gate the card already owes (accepted review, bound
  // execution_result) is re-checked server-side; any refusal renders inline.
  const signOff = async () => {
    setBusy(true);
    try {
      await kbApi.transition(task.id, "done", { note: "done — human sign-off (web plane, BR#15659 law)" });
      await useKb.getState().refresh();
      onChanged?.();
    } catch (e) { setCardErr(e, "sign-off failed"); useKb.getState().reportError("human sign-off", e); } finally {
      setBusy(false);
    }
  };
  // BR#4962 (per accepted BR#4960): an Awaiting review park's unblock IS the
  // force-review — approve re-anchors the verdict at the parked head and
  // re-queues the train; request_changes bounces impl. No ask was filed;
  // this row is the human leg.
  const isAwaiting = task.status === "blocked" && String((m as any).merge_train?.state ?? "") === "awaiting";
  const forceReview = async (decision: "approve" | "request_changes") => {
    setBusy(true);
    try {
      await kbApi.forceReview(task.id, decision);
      await useKb.getState().refresh();
      onChanged?.();
    } catch (e) { setCardErr(e, "failed"); useKb.getState().reportError("force-review", e); } finally {
      setBusy(false);
    }
  };
  const gauges = [
    { label: "Confidence", value: lp?.confidence_pct, gauge: "confidence" as const },
    { label: "Risk", value: lp?.risk_pct, gauge: "risk" as const },
    { label: "Context", value: lp?.context_pct, gauge: "context" as const },
  ].filter(({ value }) => value != null);
  const summaryFacts: Array<[string, ReactNode]> = [
    ["Owner", task.owner || undefined],
    ["Model size", task.type === "task" ? <ExecutionModel value={task.execution} /> : undefined],
    ["Execution state", task.type === "task" ? <ExecutionStatus value={task.execution} /> : undefined],
  ];
  const detailFacts: Array<[string, ReactNode]> = [
    ["ID", inCardDetail ? undefined : task.id],
    ["Type", task.type !== "task" && !inCardDetail ? task.type : undefined],
    ["Status", inCardDetail ? undefined : task.status?.replaceAll("_", " ")],
    ["Session", m.session],
    ["Model", task.execution?.current.kind === "managed" ? task.execution.current.model ?? undefined : undefined],
    ["Minimum tier", task.execution?.minimum_tier ?? undefined],
    ["Kind", m.kind],
    ["Project", task.project || undefined],
    ["Created by", task.created_by || undefined],
    ["Created", rel(task.created_ts)],
    ["In lane", task.status_ts ? rel(task.status_ts) : undefined],
    ["Updated", rel(task.updated_ts)],
  ];
  return (
    <div className="task-state-card">
      {(lp?.completion_pct != null || gauges.length > 0) && (
        <dl className="task-gauges">
          {lp?.completion_pct != null && (
            <div className="task-completion">
              <dt>Completion</dt>
              <dd className="topc-bar"><CompletionBar value={lp.completion_pct} /></dd>
            </div>
          )}
          {gauges.map(({ label, value, gauge }) => (
            <div className="task-gauge" key={label}>
              <dt>{label}</dt>
              <dd><ProgressPercentage value={value} gauge={gauge} /></dd>
            </div>
          ))}
        </dl>
      )}
      {m.blocked && !["done", "superseded"].includes(task.status) && (
        <div className="task-blocked-info">
          <div className="progress-note"><b>why blocked:</b> <LongText text={m.blocked.reason} limit={220} onOpen={onOpen} /></div>
          {(splitConditions(m.blocked.unblock_condition).length > 0) && (
            <div className="progress-note">
              <b>resumes when:</b>
              <ol className="cond-list">
                {splitConditions(m.blocked.unblock_condition).map((c, i) => (
                  <li key={i}><LongText text={c} limit={160} onOpen={onOpen} /></li>
                ))}
              </ol>
            </div>
          )}
          {isAwaiting ? (
            <div className="row" style={{ marginTop: 6 }}>
              <Btn
                size="sm" variant="accept" disabled={busy}
                title="Approve: the accepted verdict re-anchors at the parked head (carry legs, via force-review) and the card re-queues on the train — the train's own flow lands it"
                onClick={() => void forceReview("approve")}
              >Approve — re-queue train</Btn>
              <Btn
                size="sm" variant="reject" disabled={busy}
                title="Request changes: bounce to impl as a repair leg — the parked verdict is NOT carried (human-resolved invalidates)"
                onClick={() => void forceReview("request_changes")}
              >Request changes — bounce impl</Btn>
              <span className="muted-note">
                force-review (BR#4960): no ask was filed — this row is the human leg. Approve re-anchors the verdict at the parked head; changes requested bounce impl.
              </span>
              {/* BR#3910: the kill switch still rides — a wrongly-parked card
                  can be superseded without pretending to be a review verdict */}
              <SupersedeBtn task={task as any} onChanged={onChanged} />
            </div>
          ) : (
            <div className="row" style={{ marginTop: 6 }}>
              <Btn
                size="sm" variant="accept" disabled={busy}
                title={m.blocked.unblock_condition ? `Mark satisfied and resume now: "${trunc(m.blocked.unblock_condition, 110)}"` : "Resume the task now"}
                onClick={() => void unblock()}
              >Unblock now</Btn>
              <span className="muted-note">
                {m.blocked.unblock_condition ? `resume before the gate: "${trunc(m.blocked.unblock_condition, 90)}"` : "resume the task now"}
              </span>
              {/* BR#3910: the kill switch beside the resume switch — a dead-premise
                  card must not force "unblock" as the only exit (the BR#3905
                  timer-spin class: undiscoverable supersede → endless re-checks) */}
              <SupersedeBtn task={task as any} onChanged={onChanged} />
            </div>
          )}
        </div>
      )}
      {/* unclaimed todo cards: the same kill switch, no blocked box to host it
          (ask-cards host theirs in the ask action row instead — one button, one place) */}
      {!m.blocked && task.type === "task" && task.status === "todo" && !(task.meta as TaskMeta | undefined)?.ask && (
        <div className="row" style={{ marginBottom: 6 }}>
          <SupersedeBtn task={task as any} onChanged={onChanged} />
        </div>
      )}
      {/* BR#6135: interactive claim takeover — a runner-held in_progress claim can
          be flipped to the human in ONE atomic write (holder + owner move together,
          no pool pass, the ex-holder is stood down by the next gate it hits). The
          affordance targets the interactive loop's runner-held claims (BR#6159);
          authority is still server-verified on click (owner/web anchor, BR#2673)
          and any refusal renders inline — never a silent no-op. */}
      {!m.blocked && task.type === "task" && task.status === "in_progress" && /^dispatch-/.test(String(m.session ?? "")) && (
        <div className="task-claim-control">
          <span className="task-claim-holder">Held by <span className="gw-mono">{m.session}</span></span>
          <p className="task-claim-note">Taking over stops the current runner and transfers the claim to you.</p>
          <Btn size="sm" disabled={busy} onClick={() => void takeover()}>Take over claim</Btn>
          {cardErr && <span className="k-err">{cardErr.msg}{cardErr.ask && <> — answer the open decision <RefText text={cardErr.ask} onOpen={onOpen} /></>}</span>}
        </div>
      )}
      {/* BR#16195: the Done control — the human sign-off row. A role:human card
          in in_review is the BR#15659 designed hold: the machine close is
          fence-refused (human-signoff-done) and the card waits for exactly this
          click from the logged-in human authority. The row renders ONLY here —
          role:human cards, in_review, human web plane — so non-authorised
          viewers (any non-human plane; cards without the human role) still see
          no Done, and the fence itself is untouched (their transition attempt
          is still refused server-side, failing loudly per ADR BR#2673). */}
      {!m.blocked && task.type === "task" && task.status === "in_review" && (task.roles ?? []).includes("human") && (
        <div className="task-blocked-info" style={{ marginBottom: 6 }}>
          <div className="row" style={{ marginTop: 0 }}>
            <Btn
              size="sm" variant="accept" disabled={busy}
              title="Sign off: your click is the legal done edge for this card (BR#15659). The machine close stays fence-refused; your accepted verdict stays bound and the card closes as human-authoritative delivery."
              onClick={() => void signOff()}
            >Done — sign off</Btn>
            <span className="muted-note">
              human sign-off (BR#15659): this card rests in_review until you mark it done — machine closes are refused by design; your web click is the one legal close.
            </span>
            {cardErr && <span className="k-err">{cardErr.msg}{cardErr.ask && <> — an open decision (<RefText text={cardErr.ask} onOpen={onOpen} />) is asking exactly this; answer it there</>}</span>}
          </div>
        </div>
      )}
      {((task.meta as TaskMeta | undefined)?.superseded_by || (task.meta as TaskMeta | undefined)?.superseded_reason) && (
        <div className="progress-note" title="supersede lineage (BR#3910) — the replacement link opens the successor card">
          <b>superseded</b>
          {(task.meta as TaskMeta | undefined)?.superseded_by && (
            <> — replacement: <RefText text={(task.meta as TaskMeta | undefined)!.superseded_by!} onOpen={onOpen} /></>
          )}
          {(task.meta as TaskMeta | undefined)?.superseded_reason && (
            <>{((task.meta as TaskMeta | undefined)?.superseded_by ? " · " : " — ")}{(task.meta as TaskMeta | undefined)!.superseded_reason}</>
          )}
        </div>
      )}
      {/* BR#21657: the owner overrides row — the human escape hatch for wedged
          claims (BR#3625 class). Renders on any non-terminal task card that
          carries a claim or a hold marker; the component hides itself when
          neither applies. Authority is re-verified server-side (admin-mint
          web session); refusals render inline, never a silent no-op. */}
      {task.type === "task" && !inCardDetail && (
        <OwnerOverrides task={task as any} onChanged={onChanged} />
      )}
      {ask && ask.status === "open" && (
        <div className="task-blocked-info">
          <div className="progress-note">
            <b>{ask.urgency === "urgent" ? "URGENT ask" : "Ask"}</b> {ask.display ?? ask.id} · to {ask.to} · asked {rel(ask.created_ts)}
          </div>
          <div className="progress-note"><MdLong text={ask.question} limit={260} /></div>
          {ask.options.length > 0 && (
            <div className="row" style={{ marginTop: 8, flexWrap: "wrap", gap: 4 }}>
              {ask.options.map((o) => (
                <Btn key={o} size="sm" variant={askOptionVariant(o)} disabled={busy} title={`answer: ${o} — the task auto-resumes`} onClick={() => void answerAsk(o)}>{o}</Btn>
              ))}
            </div>
          )}
          <div className="row" style={{ marginTop: 6 }}>
            <TextInput
              value={answerText} placeholder="or answer in your own words…"
              onChange={(e) => setAnswerText(e.target.value)}
              onKeyDown={(e) => { if (e.key === "Enter" && answerText.trim()) void answerAsk(answerText.trim()); }}
            />
            <Btn size="sm" disabled={busy || !answerText.trim()} onClick={() => void answerAsk(answerText.trim())}>Answer</Btn>
            <Btn size="sm" quiet disabled={busy} title="answer 'unblocked' — resumes the task" onClick={() => void unblock()}>Unblock</Btn>
            {cardErr && <span className="k-err">{cardErr.msg}{cardErr.ask && <> — an open decision (<RefText text={cardErr.ask} onOpen={onOpen} />) is asking exactly this; answer it there</>}</span>}
          </div>
        </div>
      )}
      {m.subprocess && typeof m.subprocess.deadline_ts === "number" && (
        <div className="progress-note"><b>subprocess wait</b> until {rel(m.subprocess.deadline_ts)} ({m.subprocess.budget_minutes ?? "?"}m budget){m.subprocess.reason ? ` — ${m.subprocess.reason}` : ""}</div>
      )}
      {m.awaiting_ask?.ask_id && (
        <div className="progress-note"><b>awaiting answer:</b> {m.awaiting_ask.ask_id}</div>
      )}
      {m.attempt && (m.attempt.attempts ?? 0) > 0 && (
        <div className="progress-note"><b>attempted {m.attempt.attempts}x</b>{m.attempt.by ? ` (last: ${m.attempt.by})` : ""}{m.attempt.last_reason ? ` — ${m.attempt.last_reason}` : ""}</div>
      )}
      {m.qualification?.state && (
        <div className="progress-note"><b>qualification:</b> {m.qualification.state}{m.qualification.how ? ` (${m.qualification.how})` : ""}{(m.qualification.bars ?? []).length ? ` · bars: ${(m.qualification.bars ?? []).join(", ")}` : ""}</div>
      )}
      {/* BR#14366 (ADR BR#14118): the task's acceptance criteria — authored by
          analysis/human, dispositioned per-criterion by the verify duty.
          Collapsed by default; a review verdict carrying criteria shows each
          verdict (met/unmet/na + receipt) inline. */}
      {(m.acceptance?.criteria ?? []).length > 0 && (() => {
        const criteria = m.acceptance!.criteria;
        const verdicts = m.review_result?.criteria ?? [];
        const byId = new Map(verdicts.map((v) => [v.id, v]));
        return (
          <details className="progress-note" style={{ marginTop: 4 }}>
            <summary style={{ cursor: "pointer" }}>
              <b>acceptance criteria ({criteria.length})</b>
              {verdicts.length > 0 && (
                <> · {verdicts.filter((v) => v.verdict === "met").length} met · {verdicts.filter((v) => v.verdict === "unmet").length} unmet · {verdicts.filter((v) => v.verdict === "na").length} na</>
              )}
            </summary>
            <ul style={{ margin: "6px 0 0", paddingLeft: 18 }}>
              {criteria.map((c) => {
                const v = byId.get(c.id);
                return (
                  <li key={c.id} style={{ marginBottom: 2 }}>
                    <span className="gw-mono">{c.id}</span> [{c.kind}] {c.statement}
                    {v && <> — <b>{v.verdict === "met" ? "✓ met" : v.verdict === "unmet" ? "✗ unmet" : "– na"}</b>{v.receipt ? <>: {v.receipt}</> : null}</>}
                  </li>
                );
              })}
            </ul>
            <div className="muted-note">authored by {m.acceptance!.authored_by || "?"} · basis {m.acceptance!.basis || "?"} — each verify round dispositions the criteria frozen at its spawn (BR#14118)</div>
          </details>
        );
      })()}
      {inCardDetail ? (
        <>
          {summaryFacts.some(([, value]) => value !== undefined) && <TaskFacts facts={summaryFacts} />}
          <details className="card-execution-details">
            <summary>Execution details</summary>
            <TaskFacts facts={detailFacts} />
          </details>
        </>
      ) : (
        <TaskFacts facts={[...summaryFacts, ...detailFacts]} />
      )}
      {m.provenance && (
        <div className="progress-note" title="PR provenance (BR#3287): merge → producing task → verify verdict → agent session. Board-side storage of record (BR#3291).">
          <b>provenance:</b>{" "}
          <a href={`https://github.com/${m.provenance.repo}/pull/${m.provenance.pr}`} target="_blank" rel="noreferrer" className="gw-mono">{m.provenance.repo}#{m.provenance.pr}</a>
          {" · merged "}<span className="gw-mono">{m.provenance.merge_sha}</span>
          {m.provenance.verdict_id && <> · verified <span className="gw-mono">{m.provenance.verdict_id}</span></>}
          {m.provenance.session && <> · session <span className="gw-mono">{m.provenance.session}</span></>}
          {" · signer "}<span className="gw-mono">{m.provenance.signer}</span>
        </div>
      )}
      {(task.tags ?? []).length > 0 && (
        <div className="task-tags">{(task.tags as string[]).map((t) => <Chip key={t} tone="scope">{t}</Chip>)}</div>
      )}
    </div>
  );
}


/** BR#3911 — the human-claim hold band for OPEN question cards: "Claim — I'll
 *  handle it" stamps a 10-minute hold that dismisses the question from the
 *  agent pool; a live hold renders the countdown chip ("in hand by <who>") and
 *  an early Release. Claim ≠ answer — the question still closes via the
 *  author's ADR; answering or closing cancels the timer server-side. */
function QuestionHoldBand({ task, onChanged }: { task: KbArtefact & { meta?: any }; onChanged?: () => void }) {
  const [now, setNow] = useState(() => Date.now());
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, []);
  if (task.type !== "question" || ["done", "superseded"].includes(task.status)) return null;
  const c = (task.meta?.human_claimed ?? null) as { by?: string; ts?: number; expires_ts?: number } | null;
  const live = c && typeof c.expires_ts === "number" && c.expires_ts > now ? c : null;
  const claim = async () => {
    setBusy(true); setErr("");
    try {
      await kbApi.questionClaim(task.id);
      await useKb.getState().refresh();
      onChanged?.();
    } catch (e) { setErr((e as Error).message || "claim failed"); } finally { setBusy(false); }
  };
  const release = async () => {
    setBusy(true); setErr("");
    try {
      await kbApi.questionRelease(task.id);
      await useKb.getState().refresh();
      onChanged?.();
    } catch (e) { setErr((e as Error).message || "release failed"); } finally { setBusy(false); }
  };
  const msLeft = live ? Math.max(0, (c!.expires_ts ?? 0) - now) : 0;
  const mm = Math.floor(msLeft / 60000);
  const ss = Math.floor((msLeft % 60000) / 1000);
  return (
    <div className="task-blocked-info" style={{ marginBottom: 10 }}>
      {live ? (
        <div className="ask-chips">
          <Chip tone="scope" title="a human has this question in hand — agents stand down; it auto-reopens when the hold expires">in hand by {live.by || "human"}</Chip>
          <span className="gw-mono" title="time left before the hold auto-expires">{mm}:{String(ss).padStart(2, "0")}</span>
          <Btn size="sm" quiet disabled={busy} title="put it back now — the question re-enters the agent pool immediately" onClick={() => void release()}>Release</Btn>
          {err && <span className="k-err">{err}</span>}
        </div>
      ) : (
        <div className="row" style={{ marginTop: 4, flexWrap: "wrap", gap: 6 }}>
          <Btn size="sm" disabled={busy} title="I (named human) am picking this up — dismisses it from the agent pool for 10 minutes; auto-reopens if unanswered; answering or closing cancels the timer" onClick={() => void claim()}>Claim — I'll handle it</Btn>
          <span className="muted-note">10-min hold — agents stand down; auto-reopens if unanswered</span>
          {err && <span className="k-err">{err}</span>}
        </div>
      )}
    </div>
  );
}

/** The answering surface when the viewed task IS a question node:
 *  question rendered for reading, options as one-click buttons, free-text
 *  refinement, subject context. Common to any task — this is the detail view. */
function AskSelfCard({ task, onChanged }: { task: KbArtefact & { meta?: any }; onChanged?: () => void; onOpen?: (id: string) => void }) {
  const ask = task.meta?.ask ?? {};
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const [text, setText] = useState("");
  const [reframeText, setReframeText] = useState("");
  // the promoted executable choice to skip in the option list (BR#22008:
  // the one-click button submits the typed choice; the server applies the
  // action — the client no longer resolves an action target)
  const promoted = askActionPlan(ask, task.id)?.answer;
  const answer = async (a: string) => {
    if (!a.trim()) return;
    setBusy(true);
    setErr("");
    try {
      await kbApi.askAnswer(task.id, a.trim());
      await useKb.getState().refresh();
      onChanged?.();
    } catch (e) {
      setErr((e as Error).message || "answer failed");
      useKb.getState().reportError("answer ask", e);
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="task-blocked-info" style={{ marginBottom: 10 }}>
      <div className="ask-chips">
        <Chip tone="needs">ASK</Chip>
        {ask.urgency === "urgent" && <Chip tone="urgent">URGENT</Chip>}
        <span className="gw-mono ab-id">{task.id}</span>
        <span className="why-line">to {ask.to ?? "any"} · from {ask.from ?? "agent"} · asked {rel(task.created_ts)}</span>
      </div>
      <AskContext body={task.body_md} ask={ask} />
      <AskActionBtn askId={task.id} ask={ask} disabled={busy} onDone={() => onChanged?.()} />
      {(ask.options ?? []).length > 0 && (
        <AskOptions options={ask.options as string[]} choices={ask.decision?.choices} busy={busy} skip={promoted} onPick={(o) => void answer(o)} />
      )}
      <div className="steer-box" style={{ marginTop: 8 }}>
        <TextArea rows={2} value={text} placeholder="or answer in your own words…" onChange={(e) => setText(e.target.value)} />
        <Btn disabled={busy || !text.trim()} onClick={() => void answer(text)}>Answer</Btn>
      </div>
      <div className="steer-box">
        {ask.reframe ? (
          <span className="muted-note">reframed by {ask.reframe.by} — awaiting structured re-ask: {ask.reframe.feedback}</span>
        ) : (
          <>
            <TextArea rows={1} value={reframeText} placeholder="Reframe: kick back to the asker to restructure (optional feedback)…" onChange={(e) => setReframeText(e.target.value)} />
            <Btn size="sm" quiet disabled={busy} onClick={() => {
              setBusy(true);
              kbApi.askReframe(task.id, reframeText.trim() || undefined)
                .then(() => { setReframeText(""); useKb.getState().refresh(); onChanged?.(); })
                .catch((e) => { setErr((e as Error).message); useKb.getState().reportError("reframe ask", e); })
                .finally(() => setBusy(false));
            }}>Reframe this</Btn>
          </>
        )}
        <ClaimLocallyBtn task={task} ask={{ reason: ask.reason, options: ask.options as string[] | undefined, to: ask.to, from: ask.from }} />
        {/* BR#3910: the supersede action in the same action row — visible where
            the human is already steering, not buried in admin (the misfire
            class: GO answers landed while the click had nowhere to land) */}
        {["blocked", "todo"].includes(task.status) && (
          <SupersedeBtn task={task} onChanged={onChanged} />
        )}
      </div>
      {err && <p className="k-err">{err}</p>}
    </div>
  );
}

function CardDetailDialog({ taskId, titleId, onClose, children }: {
  taskId: string; titleId: string; onClose: () => void; children: ReactNode;
}) {
  const dialogRef = useRef<HTMLDialogElement>(null);

  useLayoutEffect(() => {
    const dialog = dialogRef.current!;
    dialog.showModal();
    return () => dialog.close();
  }, []);

  useLayoutEffect(() => {
    dialogRef.current?.scrollTo(0, 0);
  }, [taskId]);

  return (
    <dialog
      className="card-detail"
      ref={dialogRef}
      aria-labelledby={titleId}
      onCancel={(event) => {
        event.preventDefault();
        onClose();
      }}
      onClick={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      {children}
    </dialog>
  );
}

export function TaskDetail({ taskId, onClose, onOpen, standalone = false }: {
  taskId: string; openBlocked?: boolean; onClose: () => void; onOpen?: (id: string) => void; standalone?: boolean;
}) {
  const titleId = useId();
  // 1s tick — "time spent" on spawned work counts up live while the panel is open
  const [, setTick] = useState(0);
  useEffect(() => {
    const t = setInterval(() => setTick((x) => x + 1), 1000);
    return () => clearInterval(t);
  }, []);
  const [task, setTask] = useState<(KbArtefact & { meta?: TaskMeta; status_ts?: number }) | null>(null);
  const [relations, setRelations] = useState<Array<{ relation: string; artefact_id: string; dir: string }>>([]);
  const [related, setRelated] = useState<KbArtefact[]>([]);
  const [note, setNote] = useState("");
  const [showComment, setShowComment] = useState(false);
  const [historyLimit, setHistoryLimit] = useState(HISTORY_PAGE_SIZE);
  const [commentStatus, setCommentStatus] = useState<{ message: string; failed: boolean } | null>(null);
  const [body, setBody] = useState<string | null>(null);
  const [showBody, setShowBody] = useState(false);
  // BR#1108 full task edit — prefilled from the fetched artefact; meta is
  // deliberately NOT part of the form (see saveEdit for why).
  const [title, setTitle] = useState("");
  const [tags, setTags] = useState("");
  const [msg, setMsg] = useState("");
  const [busy, setBusy] = useState(false);
  const [history, setHistory] = useState<{ id: string; versions: KbVersion[] } | null>(null);
  const versions = history?.id === taskId ? history.versions : [];
  const [reloadKey, setReloadKey] = useState(0);
  // per-section load errors (BR#3462 leg 3): a section's failure must not
  // blank the sections after it, and the label must name the section
  const [taskErr, setTaskErr] = useState("");
  const [relErr, setRelErr] = useState("");
  const [histErr, setHistErr] = useState("");

  useEffect(() => {
    setShowComment(false);
    setNote("");
    setCommentStatus(null);
    setHistoryLimit(HISTORY_PAGE_SIZE);
  }, [taskId]);

  const boardTasks = useKb((s) => s.tasks) as any[];
  // children resolve from the LIVE board store first (complete + realtime via
  // WS) — the semantic `related` call misses most children (embedding-ranked,
  // limit ~6), which is why the work tree used to render empty
  const childIndex = useMemo(() => {
    const m = new Map<string, any>();
    for (const t of boardTasks) m.set(t.id, t);
    for (const r of related) if (!m.has(r.id)) m.set(r.id, r);
    return m;
  }, [boardTasks, related]);

  useEffect(() => {
    let on = true;
    const errOf = (e: unknown) => (e instanceof Error ? e.message : String(e));
    // Handle each response as it arrives. A slow history or related query
    // cannot delay the task, its actions, or its own error and retry.
    const failed = (label: string, setError: (message: string) => void) => (error: unknown) => {
      if (!on) return;
      setError(errOf(error));
      useKb.getState().reportError(label, error);
    };
    void withTimeout(kbApi.artefact(taskId), SECTION_TIMEOUT_MS, "load task").then(art => {
      if (!on) return;
      setTask(art as KbArtefact & { meta?: TaskMeta });
      setBody(art.body_md ?? "");
      setTitle(art.title);
      setTags((art.tags ?? []).join(", "));
      setRelations(art.relations ?? []);
      setTaskErr("");
    }, failed("load task", setTaskErr));
    void withTimeout(kbApi.related(taskId), RELATED_TIMEOUT_MS, "load related tasks").then(result => {
      if (!on) return;
      setRelated(result.artefacts ?? []);
      setRelErr("");
    }, failed("load related tasks", setRelErr));
    void withTimeout(kbApi.history(taskId), SECTION_TIMEOUT_MS, "load history").then(result => {
      if (!on) return;
      setHistory({ id: taskId, versions: result.versions ?? [] });
      setHistErr("");
    }, failed("load history", setHistErr));
    return () => { on = false; };
  }, [taskId, reloadKey]);
  // per-section retry: the loads are parallel + idempotent GETs, so re-running
  // the whole set is the honest retry (no stale-mix risk)
  const reload = () => setReloadKey((x) => x + 1);

    // navigate to another task inside the same panel (task refs / dep graph)
  const nav = (id: string) => {
    if (!onOpen) return;
    onOpen(id);
  };
  const comment = async () => {
    if (!note.trim() || task?.id !== taskId) return;
    setBusy(true);
    setCommentStatus(null);
    try {
      await kbApi.progress(taskId, note.trim());
      setNote("");
      setShowComment(false);
      setCommentStatus({ message: "Comment posted.", failed: false });
      reload();
    } catch (e) {
      useKb.getState().reportError("post comment", e);
      setCommentStatus({ message: "Could not post comment. " + (e as Error).message, failed: true });
    } finally {
      setBusy(false);
    }
  };

  // BR#1108: the detail panel's edit form save. Human-owned fields (title,
  // body, tags) ride kbApi.update; meta is deliberately OMITTED — the service
  // merges meta per-key and preserves every omitted key (BR#5807: lane/lease/
  // blocked/ask/review bindings are machinery-owned state), while echoing a
  // wholesale meta object back would trip the lane_revision presence gate.
  // Omission IS the lossless metadata round-trip on the current contract:
  // every meta key passes through the update untouched, nothing is amputated.
  const saveEdit = async () => {
    if (!task || !title.trim()) return;
    setBusy(true);
    try {
      await kbApi.update(taskId, {
        title: title.trim(),
        body_md: body ?? "",
        tags: tags.split(",").map((t) => t.trim()).filter(Boolean),
      });
      setMsg("saved");
      setTimeout(() => setMsg(""), 1500);
      setShowBody(false);
      reload();
    } catch (e) {
      // surface the server's message — gate rejections (meta ownership,
      // delivery bindings) must be diagnosable from the UI, not a bare
      // "save failed" (BR#3462 leg 1 convention)
      useKb.getState().reportError("save task", e);
      setMsg(`save failed: ${(e as Error).message}`);
    } finally {
      setBusy(false);
    }
  };

  if (task?.id === taskId && isLaneCard(task)) {
    return <LaneDetail key={taskId} task={task} onClose={onClose} onOpen={onOpen} />;
  }

  const historyEntries = versions.filter((version) =>
    !/^(runner:|opencode finished in ~|grace declared|watchdog\.)/i.test(version.summary ?? ""));
  const visibleHistory = historyEntries.slice(0, historyLimit);
  const lastProgress = task?.meta?.last_progress;
  const progressInHistory = visibleHistory.some((entry) =>
    entry.action === "progress" && entry.summary?.trim() === lastProgress?.note?.trim());

  const content = (
    <>
      <header className="card-detail-header">
        <div className="ask-chips">
          <Chip tone="scope">{taskId}</Chip>
          <Chip>{task?.type ?? "task"}</Chip>
          <span className={`kind-pill kp-${kindOf((task ?? {}) as any)}`}>{kindOf((task ?? {}) as any)}</span>
          <Chip>{task?.status?.replaceAll("_", " ") ?? "…"}</Chip>
        </div>
        <div className="card-detail-tools">
          {task && <CopyContextBtn task={task} versions={versions} />}
          {task?.id === taskId && task.type === "task" && (
            <OwnerOverrides key={task.id} task={task} toolbar onChanged={reload} />
          )}
        </div>
        <button type="button" className="icon-btn card-detail-close" aria-label="Close card" onClick={onClose}>✕</button>
        <h2 className="detail-question" id={titleId}>
          <RefText text={task?.title ?? taskId} onOpen={nav} />
        </h2>
      </header>
      <div className="card-detail-content">
        {taskErr && (
          <div className="detail-block">
            <span className="k-err">load task failed: {taskErr}</span>{" "}
            <Btn size="sm" quiet onClick={reload}>Retry</Btn>
          </div>
        )}

        {!task && !taskErr && (
          <div className="detail-block">
            <span className="ask-spinner" aria-hidden="true"></span>{" "}
            <span className="muted-note">loading task…</span>
          </div>
        )}

        {task && <StartupWaitNotice wait={task.meta?.startup_wait} />}

        {task && !!(task.meta as TaskMeta)?.ask && !["done", "superseded"].includes(task.status) && (
          <AskSelfCard task={{ ...(task as any), meta: (task.meta ?? {}) as any }} onChanged={() => setReloadKey((x) => x + 1)} onOpen={nav} />
        )}

        {task && (
          <QuestionHoldBand task={{ ...(task as any), meta: (task.meta ?? {}) as any }} onChanged={() => setReloadKey((x) => x + 1)} />
        )}

        <div className="card-detail-columns">
          <div className="card-detail-description">
            {body !== null && (
              <div className="detail-block">
                <div className="card-section-head">
                  <h3>Description</h3>
                  <Btn size="sm" quiet onClick={() => setShowBody(!showBody)}>{showBody ? "View description" : "Edit card"}</Btn>
                  {msg && <span className="ok">{msg}</span>}
                </div>
                {showBody ? (
                  <>
                    <label>Title</label>
                    <TextInput value={title} onChange={(e) => setTitle(e.target.value)} placeholder="Title" />
                    <TextArea rows={8} value={body} onChange={(e) => setBody(e.target.value)} />
                    <label>Tags</label>
                    <TextInput value={tags} onChange={(e) => setTags(e.target.value)} placeholder="comma-separated" />
                    <Btn disabled={busy || !title.trim()} onClick={() => void saveEdit()}>
                      Save task
                    </Btn>
                    <span className="muted-note"> edits title, description and tags — metadata (lane, lease, blocked/ask state, review bindings) is preserved server-side.</span>
                  </>
                ) : (
                  <div className="md-body know-body"><MdRef text={body || "—"} onOpen={nav} repo={(task?.meta as any)?.provenance?.repo} /></div>
                )}
              </div>
            )}
          </div>
          {task && (
            <section className="card-detail-state" aria-label="Card status and execution">
              <TaskStateCard task={task} inCardDetail onChanged={reload} onOpen={nav} />
              {lastProgress?.note && !progressInHistory && (
                <p className="task-progress-line">
                  <Chip tone={SENTIMENT_CHIP[lastProgress.sentiment ?? ""] ?? "neutral"}>
                    {lastProgress.sentiment ?? "progress"}
                  </Chip>
                  <span>{lastProgress.note}</span>
                </p>
              )}
            </section>
          )}
          <div className="card-detail-activity">
            <section className="detail-block card-history" aria-label="History">
              <div className="card-section-head">
                <h3>History</h3>
                {task?.id === taskId && !showComment && (
                  <Btn size="sm" quiet onClick={() => { setCommentStatus(null); setShowComment(true); }}>Add comment</Btn>
                )}
              </div>
              {showComment && task?.id === taskId && (
                <form className="card-history-composer" onSubmit={(event) => { event.preventDefault(); void comment(); }}>
                  <TextArea rows={3} value={note} autoFocus aria-label="Comment" placeholder="Write a comment" onChange={(e) => setNote(e.target.value)} />
                  <div className="card-history-actions">
                    <Btn type="button" size="sm" quiet disabled={busy} onClick={() => { setShowComment(false); setCommentStatus(null); }}>Cancel</Btn>
                    <Btn type="submit" size="sm" variant="primary" disabled={!note.trim() || busy}>Post comment</Btn>
                  </div>
                </form>
              )}
              {commentStatus && <p role={commentStatus.failed ? "alert" : "status"} className={commentStatus.failed ? "k-err" : "ok"}>{commentStatus.message}</p>}
              {histErr && <div className="card-history-actions">
                <span className="k-err">Could not load history. {histErr}</span>
                <Btn size="sm" quiet onClick={reload}>Retry</Btn>
              </div>}
              {!histErr && history?.id !== taskId && <span className="muted-note">Loading history…</span>}
              {!histErr && history?.id === taskId && historyEntries.length === 0 && <span className="muted-note">No history yet.</span>}
              {visibleHistory.length > 0 && (
                <ol className="card-history-list">
                  {visibleHistory.map((version) => <TaskHistoryLine key={version.seq} version={version} onOpen={nav} repo={task?.meta?.provenance?.repo} />)}
                </ol>
              )}
              {historyEntries.length > historyLimit && (
                <div className="card-history-actions">
                  <Btn size="sm" quiet onClick={() => setHistoryLimit((limit) => limit + HISTORY_PAGE_SIZE)}>Show older events</Btn>
                </div>
              )}
            </section>

            {relations.length > 0 && (
              <div className="detail-block">
                <label>Dependency graph</label>
                {relErr && <span className="muted-note">related tasks unavailable ({relErr}) — </span>}
                {relErr && <Btn size="sm" quiet onClick={reload}>Retry</Btn>}
                <DepGraph selfId={taskId} selfTitle={task?.title ?? ""} relations={relations} related={related} onOpen={nav} />
              </div>
            )}

            {relations.filter((r) => r.dir === "in").length > 0 && (
              <div className="detail-block history-block">
                <label>Work tree — spawned tasks, live</label>
                <div className="worktree-list">
                  {relations.filter((r) => r.dir === "in").map((r) => {
                    const child = childIndex.get(r.artefact_id);
                    if (!child) return null;
                    return <WorkTreeRow key={r.artefact_id} child={child} relation={r.relation} nav={nav} now={Date.now()} />;
                  })}
                </div>
              </div>
            )}

          </div>
        </div>
      </div>
    </>
  );

  return standalone ? (
    <article className="card-detail" aria-labelledby={titleId}>{content}</article>
  ) : (
    <CardDetailDialog taskId={taskId} titleId={titleId} onClose={onClose}>{content}</CardDetailDialog>
  );
}

/** One spawned task in the work tree: state, live time-in-state, last signal.
 *  Live = the row re-renders every second (panel has a 1s clock), so "time
 *  spent" counts up in real time for active work. Re-verified rounds show
 *  attempt counts. Click navigates into the child. */
function WorkTreeRow({ child, relation, nav, now }: {
  child: any; relation: string; nav: (id: string) => void; now: number;
}) {
  const m = child.meta ?? {};
  const p = m.last_progress ?? {};
  const status = child.status;
  const state = status === "done" ? "done" : status === "in_review" ? "review" : status === "blocked" ? "blocked" : status === "todo" ? "queued" : "active";
  const stateClass = { done: "wt-done", review: "wt-review", blocked: "wt-error", queued: "wt-queued", active: "wt-active" }[state] ?? "wt-active";
  const statusTs = (child as any).status_ts ?? child.updated_ts;
  const spent = statusTs ? Math.max(0, now - statusTs) : 0;
  const spentTxt = spent > 3600_000
    ? `${Math.floor(spent / 3600_000)}h ${Math.floor((spent % 3600_000) / 60_000)}m`
    : `${Math.floor(spent / 60_000)}m ${Math.floor((spent % 60_000) / 1000)}s`;
  const sinceSignal = p.ts ? now - p.ts : Infinity;
  const stale = state === "active" && sinceSignal > 10 * 60_000;
  const attempts = m.attempt?.attempts ?? 0;
  const kind = (child.tags ?? []).includes("role:review") ? "verify"
    : (child.tags ?? []).includes("role:analysis") ? "analysis"
    : (child.tags ?? []).includes("role:unblock") ? "unblock"
    : (child.tags ?? []).includes("role:impl") ? "impl" : relation;
  const lastNote = (p.note ?? "").slice(0, 90);
  return (
    <div className={`wt-row ${stateClass}`} onClick={() => nav(child.id)} title={lastNote ? `last: ${lastNote}` : child.title}>
      <span className={`wt-dot ${stateClass}${stale ? " wt-stale" : ""}`} title={stale ? "active but no signal >10m" : state} />
      <span className="wt-kind">{kind}</span>
      <span className="wt-title" title={child.title}>{child.title.length > 64 ? child.title.slice(0, 64) + "…" : child.title}</span>
      {attempts > 0 && <Chip tone="urgent" className="wt-att" title={`attempted ${attempts}x`}>×{attempts}</Chip>}
      <span className="wt-state">{state}</span>
      <span className="wt-time top-num" title="time in current state (live)">{spentTxt}</span>
    </div>
  );
}

/** Dependency graph: upstream (this task depends on / belongs to) on the left,
 *  downstream (children / dependents) on the right. Click a node to open it. */
function DepGraph({ selfId, selfTitle, relations, related, onOpen }: {
  selfId: string; selfTitle: string;
  relations: Array<{ relation: string; artefact_id: string; dir: string }>;
  related: KbArtefact[]; onOpen: (id: string) => void;
}) {
  const titleOf = (id: string): { id: string; title: string } => {
    const r = related.find((a) => a.id === id);
    return { id, title: r?.title ?? id };
  };
  const up = relations.filter((r) => r.dir === "out");
  const down = relations.filter((r) => r.dir === "in");
  const upNodes = up.map((r) => ({ ...titleOf(r.artefact_id), relation: r.relation }));
  const downNodes = down.map((r) => ({ ...titleOf(r.artefact_id), relation: r.relation }));
  const rows = Math.max(1, upNodes.length, downNodes.length);
  const NODE_H = 30, GAP = 8, MID_W = 130, SIDE = 180;
  const width = SIDE + MID_W + SIDE + 40;
  const height = rows * (NODE_H + GAP) + 34;
  const midY = height / 2 - NODE_H / 2;
  const trunc = (s: string, n = 26) => (s.length > n ? s.slice(0, n) + "…" : s);
  return (
    <div className="dep-graph">
      <svg viewBox={`0 0 ${width} ${height}`} width="100%" height={height}>
        <text x={width / 2 - MID_W / 2} y={midY + NODE_H + 14} textAnchor="middle" className="dep-label">this task</text>
        {upNodes.map((n, i) => {
          const y = (i * (NODE_H + GAP)) + 6;
          return (
            <g key={`u${i}`} className="dep-node dep-parent" onClick={() => onOpen(n.id)}>
              <rect x={0} y={y} width={SIDE} height={NODE_H} rx={5} />
              <text x={8} y={y + 13} className="dep-title">{trunc(`${n.id} ${trunc(n.title, 18)}`)}</text>
              <text x={8} y={y + 24} className="dep-label">{n.relation}</text>
              <path className="dep-edge" d={`M ${SIDE} ${y + NODE_H / 2} C ${SIDE + 40} ${y + NODE_H / 2}, ${width / 2 - MID_W / 2 - 40} ${midY + NODE_H / 2}, ${width / 2 - MID_W / 2} ${midY + NODE_H / 2}`} />
            </g>
          );
        })}
        {downNodes.map((n, i) => {
          const y = (i * (NODE_H + GAP)) + 6;
          return (
            <g key={`d${i}`} className="dep-node dep-child" onClick={() => onOpen(n.id)}>
              <rect x={width - SIDE} y={y} width={SIDE} height={NODE_H} rx={5} />
              <text x={width - SIDE + 8} y={y + 13} className="dep-title">{trunc(`${n.id} ${trunc(n.title, 18)}`)}</text>
              <text x={width - SIDE + 8} y={y + 24} className="dep-label">{n.relation}</text>
              <path className="dep-edge" d={`M ${width - SIDE} ${y + NODE_H / 2} C ${width - SIDE - 40} ${y + NODE_H / 2}, ${width / 2 + MID_W / 2 + 40} ${midY + NODE_H / 2}, ${width / 2 + MID_W / 2} ${midY + NODE_H / 2}`} />
            </g>
          );
        })}
        <g className="dep-node" onClick={() => onOpen(selfId)}>
          <rect x={width / 2 - MID_W / 2} y={midY} width={MID_W} height={NODE_H} rx={5} style={{ fill: "color-mix(in srgb, var(--accent) 10%, var(--bg-raised))", stroke: "var(--accent)" }} />
          <text x={width / 2} y={midY + 19} textAnchor="middle" className="dep-title" style={{ fontWeight: 700 }}>{trunc(selfId + " " + trunc(selfTitle, 14), 20)}</text>
        </g>
      </svg>
    </div>
  );
}
