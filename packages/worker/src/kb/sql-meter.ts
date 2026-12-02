const MAX_SHAPES = 2048;
const MAX_PENDING = 256;
const TOP_QUERIES = 40;

type Counts = { calls: number; rows_read: number; rows_written: number };
type QueryCounts = Counts & { site: string; max_rows_read: number };
const empty = (): Counts => ({ calls: 0, rows_read: 0, rows_written: 0 });

function fingerprint(sql: string): number {
  let hash = 2166136261;
  for (let i = 0; i < sql.length; i++) hash = Math.imul(hash ^ sql.charCodeAt(i), 16777619);
  return hash >>> 0;
}

function callSite(): string {
  // Export only a symbol and two numeric coordinates, never the stack or file
  // path. The coordinates address the deployed Worker bundle.
  for (const frame of (new Error().stack ?? "").split("\n").slice(2)) {
    const match = /^\s*at (?:async )?([\w.$]{1,100}) \([^()\n]*:(\d{1,7}):(\d{1,6})\)$/.exec(frame);
    if (match && !/\.(?:exec|track|countsFor|readRows|one)$/.test(match[1])) {
      return `${match[1]}:${match[2]}:${match[3]}`;
    }
  }
  return "unknown";
}

/** Captures rows after synchronous cursor consumption. This isolates metering
 * from native query execution, cursors, transactions and retry behavior. */
export class SqlMeter {
  private installed = false;
  private dropped = 0;
  private scheduled = false;
  private pending: Array<{ cursor: SqlStorageCursor<Record<string, SqlStorageValue>>; shape: QueryCounts }> = [];
  private readonly total = empty();
  private readonly shapes = new Map<number, QueryCounts>();
  private readonly overflow: QueryCounts = { ...empty(), site: "overflow", max_rows_read: 0 };

  install(sql: SqlStorage) {
    try {
      const nativeExec = sql.exec.bind(sql);
      const meter = this;
      // The native storage accessor returns the same JS object for this isolate.
      // Only this instance is observed. Every helper still uses native storage,
      // and receives precisely the native cursor from the original exec call.
      const exec: SqlStorage["exec"] = function(query, ...bindings) {
        const cursor = nativeExec(query, ...bindings);
        try {
          meter.track(query, cursor);
        } catch {
          meter.dropped++;
        }
        return cursor;
      };
      Object.defineProperty(sql, "exec", { value: exec, writable: true, configurable: true });
      this.installed = sql.exec === exec;
    } catch {
      // Observation is optional if a runtime does not support the hook.
    }
  }

  private countsFor(query: string): QueryCounts {
    const key = fingerprint(query);
    const existing = this.shapes.get(key);
    if (existing) return existing;
    if (this.shapes.size >= MAX_SHAPES) return this.overflow;
    const created = { ...empty(), site: callSite(), max_rows_read: 0 };
    this.shapes.set(key, created);
    return created;
  }

  private track(query: string, cursor: SqlStorageCursor<Record<string, SqlStorageValue>>) {
    // Flush older cursors before the queue grows; the just-returned cursor is
    // never sampled before its caller has had a chance to consume it.
    if (this.pending.length >= MAX_PENDING) this.flush();
    this.pending.push({ cursor, shape: this.countsFor(query) });
    if (!this.scheduled) {
      this.scheduled = true;
      queueMicrotask(() => {
        this.scheduled = false;
        this.flush();
      });
    }
  }

  private flush() {
    const pending = this.pending;
    this.pending = [];
    for (const { cursor, shape } of pending) {
      try {
        const reads = cursor.rowsRead;
        const writes = cursor.rowsWritten;
        this.total.calls++;
        this.total.rows_read += reads;
        this.total.rows_written += writes;
        shape.calls++;
        shape.rows_read += reads;
        shape.rows_written += writes;
        shape.max_rows_read = Math.max(shape.max_rows_read, reads);
      } catch {
        this.dropped++;
      }
    }
  }

  snapshot() {
    this.flush();
    return {
      installed: this.installed,
      dropped_cursors: this.dropped,
      ...this.total,
      by_reads: this.top("rows_read"),
      by_writes: this.top("rows_written"),
    };
  }

  private top(dimension: "rows_read" | "rows_written"): QueryCounts[] {
    const bySite = new Map<string, QueryCounts>();
    for (const shape of [...this.shapes.values(), this.overflow]) {
      if (!shape[dimension]) continue;
      const site = bySite.get(shape.site) ?? { ...empty(), site: shape.site, max_rows_read: 0 };
      site.calls += shape.calls;
      site.rows_read += shape.rows_read;
      site.rows_written += shape.rows_written;
      site.max_rows_read = Math.max(site.max_rows_read, shape.max_rows_read);
      bySite.set(shape.site, site);
    }
    return [...bySite.values()].sort((a, b) => b[dimension] - a[dimension]).slice(0, TOP_QUERIES);
  }
}
