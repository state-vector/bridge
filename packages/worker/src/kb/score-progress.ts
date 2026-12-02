import { RECENT_PROGRESS_SQL } from "./ledger-query";

export const LATEST_PROGRESS_SQL = `SELECT seq, ts, actor, data
  FROM ledger INDEXED BY idx_ledger_kind_action_seq
  WHERE kind = 'mutation' AND action = 'progress' ORDER BY seq DESC LIMIT 1`;

export const NEW_PROGRESS_SQL = `SELECT seq, ts, actor, data
  FROM ledger INDEXED BY idx_ledger_kind_action_seq
  WHERE kind = 'mutation' AND action = 'progress' AND seq > ?
  ORDER BY seq`;

type ProgressRow = { seq: number; ts: number; actor: string; data: string };
type Contribution = { ts: number; actor: string; gauge: boolean; thin: boolean };
type ReadProgress = (query: string, ...args: number[]) => ProgressRow[];

function contribution(row: ProgressRow): Contribution {
  const data = JSON.parse(row.data ?? "{}");
  return {
    ts: row.ts,
    actor: row.actor,
    gauge: data.completion_pct != null || data.confidence_pct != null || data.risk_pct != null,
    thin: String(data.note ?? "").trim().length < 10,
  };
}

/** A bounded isolate-local view of immutable progress receipts. The ledger owns
 * the sequence and data. A cold isolate (or a backward clock step) replays the
 * window. Fetch and fold committed receipts synchronously from the score read. */
export class ScoreProgressWindow {
  private snapshot: { from: number; seq: number; rows: Contribution[] } | undefined;

  constructor(private readonly capacity = 30_000) {}

  read(from: number, readProgress: ReadProgress): Contribution[] {
    const prior = this.snapshot && from >= this.snapshot.from ? this.snapshot : undefined;
    // A cold empty window still needs the frontier; starting from zero would
    // re-read every expired receipt on each warm score refresh.
    let seq = prior?.seq ?? readProgress(LATEST_PROGRESS_SQL)[0]?.seq ?? 0;
    const receipts = prior ? readProgress(NEW_PROGRESS_SQL, seq) : readProgress(RECENT_PROGRESS_SQL, from);
    const rows = prior ? prior.rows.filter(row => row.ts >= from) : [];
    for (const receipt of receipts) {
      seq = Math.max(seq, receipt.seq);
      if (receipt.ts >= from) rows.push(contribution(receipt));
    }
    this.snapshot = rows.length <= this.capacity ? { from, seq, rows } : undefined;
    return rows;
  }
}
