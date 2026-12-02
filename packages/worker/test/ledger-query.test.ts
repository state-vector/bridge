import { ALL_OWNER_SESSIONS_SQL, BOARD_SESSIONS_SQL, OWNER_SESSION_SEEN_SQL, SESSION_RECENCY_SCHEMA } from "../src/kb/session-query";
import { LATEST_PROGRESS_SQL, NEW_PROGRESS_SQL, ScoreProgressWindow } from "../src/kb/score-progress";
import { Miniflare } from "miniflare";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { ARTEFACT_SEARCH_SCHEMA, ARTEFACT_SEARCH_LEGACY_TRIGGER_SQL, ARTEFACT_SEARCH_MIGRATION_SQL } from "../src/kb/artefact-search-schema";
import { ACTIVE_TASK_RECOVERY_BACKFILL_SQL, ACTIVE_TASK_RECOVERY_SQL, DUTY_LOOKUP_SCHEMA, TERMINAL_TASK_RECOVERY_BACKFILL_SQL, TERMINAL_TASK_RECOVERY_SQL } from "../src/kb/duty-lookup";
import { DONE_TRANSITIONS_SQL, HISTORY_WINDOW_SCHEMA, RECENT_DONE_TASKS_SQL, RECENT_SCOREABLE_CREATIONS_SQL, RECENT_WATCHDOG_TRANSITIONS_SQL, EVENTS_AFTER_SQL, RECENT_EVENTS_SQL, CONSENSUS_PROGRESS_SQL, LEDGER_LOOKUP_SCHEMA, RECENT_TASK_MUTATIONS_SQL, TASK_HISTORY_SQL, LAST_ACTOR_SIGNAL_SQL, LAST_NUDGE_SQL, RECENT_PROGRESS_SQL, STALL_SWEEP_PAGE_SQL, STALL_SESSION_PINGS_SQL, STALL_SESSION_LOOKUP_SCHEMA, BREACH_EVENTS_SQL, BREACH_CARDS_SQL, BREACH_CARD_LOOKUP_SCHEMA } from "../src/kb/ledger-query";

let mf: Miniflare;
let stub: { fetch(url: string, init: RequestInit): Promise<Response> };
async function query(sql: string, args: (string | number | null)[] = []) {
  const response = await stub.fetch("https://query/", { method: "POST", body: JSON.stringify({ sql, args }) });
  expect(response.status, await response.clone().text()).toBe(200);
  return await response.json() as { rows: Record<string, unknown>[]; reads: number; writes: number };
}
const probes = [
  { sql: RECENT_TASK_MUTATIONS_SQL, args: ["absent"] },
  { sql: TASK_HISTORY_SQL, args: ["absent", 20] },
  { sql: LAST_ACTOR_SIGNAL_SQL, args: ["absent", "worker"] },
  { sql: LAST_NUDGE_SQL, args: ["absent"] },
  { sql: RECENT_PROGRESS_SQL, args: [200_000] },
];
const before: Awaited<ReturnType<typeof query>>[] = [];
beforeAll(async () => {
  // Production SQL and DDL, on workerd's SQLite. No SQL endpoint exists in the
  // application; this isolated fixture exposes cursor row-read accounting.
  mf = new Miniflare({ modules: true, compatibilityDate: "2025-09-06", durableObjects: { QUERY: { className: "QueryRig", useSQLite: true } },
    script: `export class QueryRig { constructor(state){this.sql=state.storage.sql;}
      async fetch(request){const {sql,args}=await request.json();const cursor=this.sql.exec(sql,...args);const rows=cursor.toArray();return Response.json({rows,reads:cursor.rowsRead,writes:cursor.rowsWritten});}
    } export default {fetch(){return new Response('query fixture');}};` });
  const ns = await mf.getDurableObjectNamespace("QUERY");
  stub = await ns.get(ns.idFromName("retained-ledger")) as unknown as typeof stub;
  await query(`CREATE TABLE ledger(seq INTEGER PRIMARY KEY AUTOINCREMENT,ts INTEGER NOT NULL,actor TEXT NOT NULL,kind TEXT NOT NULL DEFAULT 'signal',action TEXT NOT NULL,artefact_id TEXT,summary TEXT NOT NULL DEFAULT '',data TEXT NOT NULL DEFAULT '{}');
    CREATE VIEW events AS SELECT seq,ts,actor,action AS op,artefact_id,data AS detail FROM ledger WHERE kind='signal';
    CREATE VIEW artefact_versions AS SELECT seq,ts,actor,action,artefact_id,summary,data FROM ledger WHERE kind='mutation';
    WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100000)
      INSERT INTO ledger(ts,actor,kind,action,artefact_id) SELECT i,'other',CASE WHEN i%2=0 THEN 'mutation' ELSE 'signal' END,CASE WHEN i%3=0 THEN 'progress' ELSE 'other' END,'unrelated-'||i FROM n`);
  for (const probe of probes) before.push(await query(probe.sql, probe.args));
  await query(LEDGER_LOOKUP_SCHEMA);
}, 20_000);
afterAll(async () => { await mf?.dispose(); });

describe("canonical ledger lookups with retained unrelated receipts", () => {
  it("reproduces the old full scans and bounds empty card/window results without changing them", async () => {
    for (const [index, probe] of probes.entries()) {
      const after = await query(probe.sql, probe.args);
      expect(before[index].reads).toBeGreaterThanOrEqual(100_000);
      expect(after.rows).toEqual(before[index].rows);
      expect(after.reads).toBeLessThan(20);
    }
    console.log(JSON.stringify({ retained: 100_000, unindexed_reads: before.map(result => result.reads) }));
  });
  it("reads recent board progress in sequence order without sorting retained history", async () => {
    for (const [view, action] of [["events", "op"], ["artefact_versions", "action"]]) {
      const sql = `SELECT seq FROM ${view} WHERE ${action}='progress' ORDER BY seq DESC LIMIT 120`;
      const recent = await query(sql);
      expect(recent.rows).toHaveLength(120);
      expect(recent.reads).toBeLessThan(500);
      expect(recent.rows.map(r => Number(r.seq))).toEqual(recent.rows.map(r => Number(r.seq)).sort((a,b) => b-a));
      const plan = await query("EXPLAIN QUERY PLAN " + sql);
      expect(JSON.stringify(plan.rows)).toContain("idx_ledger_kind_action_seq");
      expect(JSON.stringify(plan.rows)).not.toContain("TEMP B-TREE");
    }
  });
  it("keeps history in sequence order, excludes signals and respects its exact limit", async () => {
    await query(`INSERT INTO ledger(ts,actor,kind,action,artefact_id,summary) VALUES
      (300,'worker','mutation','transition','history','first'),
      (100,'worker','mutation','progress','history','second'),
      (999,'worker','signal','transition','history','not a mutation'),
      (100,'other','mutation','transition','history','third')`);
    const recent = await query(RECENT_TASK_MUTATIONS_SQL, ["history"]);
    expect(recent.rows.map(row => row.summary)).toEqual(["third", "second", "first"]);
    expect(recent.reads).toBeLessThan(20);
    const history = await query(TASK_HISTORY_SQL, ["history", 2]);
    expect(history.rows.map(row => row.summary)).toEqual(["third", "second"]);
    expect(history.reads).toBeLessThan(20);
  });
  it("retains exact actor, signal-kind, nudge and timestamp predicates", async () => {
    await query(`INSERT INTO ledger(ts,actor,kind,action,artefact_id) VALUES
      (300,'worker','signal','progress','signals'),(900,'other','signal','progress','signals'),
      (999,'worker','mutation','progress','signals'),(400,'worker','signal','nudge','signals'),
      (200,'other','signal','nudge','signals'),(9999,'worker','signal','nudge','different')`);
    expect((await query(LAST_ACTOR_SIGNAL_SQL, ["signals", "worker"])).rows).toEqual([{ ts: 400 }]);
    expect((await query(LAST_ACTOR_SIGNAL_SQL, ["signals", "missing"])).rows).toEqual([{ ts: null }]);
    expect((await query(LAST_NUDGE_SQL, ["signals"])).rows).toEqual([{ ts: 400 }]);
  });
  it("preserves the inclusive progress window and index migration is idempotent without dropping receipts", async () => {
    await query(`INSERT INTO ledger(ts,actor,kind,action,artefact_id,data) VALUES
      (200000,'worker','mutation','progress','window','{"note":"at boundary"}'),
      (200001,'worker','mutation','progress','window','{"note":"newer"}'),
      (200002,'worker','signal','progress','window','{}'),
      (199999,'worker','mutation','progress','window','{}')`);
    const recent = await query(RECENT_PROGRESS_SQL, [200_000]);
    expect(recent.rows.map(row => JSON.parse(String(row.data)).note)).toEqual(["at boundary", "newer"]);
    expect(recent.reads).toBeLessThan(20);
    const count = await query(`SELECT COUNT(*) AS n FROM ledger`);
    await query(LEDGER_LOOKUP_SCHEMA);
    expect((await query(`SELECT COUNT(*) AS n FROM ledger`)).rows).toEqual(count.rows);
  });
});


it("seeks only newly appended score receipts through the ledger index", async () => {
  const before = await query("SELECT MAX(seq) AS seq FROM ledger");
  const seq = Number(before.rows[0].seq);
  await query(`INSERT INTO ledger(ts,actor,kind,action,data) VALUES
    (210000,'worker','signal','progress','{}'),
    (210001,'worker','mutation','comment','{}'),
    (200000,'worker','mutation','progress','{"note":"at the boundary"}'),
    (199999,'worker','mutation','progress','{"note":"too old"}');`);
  const delta = await query(NEW_PROGRESS_SQL, [seq]);
  expect(delta.rows).toEqual([
    { seq: seq + 3, ts: 200_000, actor: "worker", data: '{"note":"at the boundary"}' },
    { seq: seq + 4, ts: 199_999, actor: "worker", data: '{"note":"too old"}' },
  ]);
  const frontier = await query(LATEST_PROGRESS_SQL);
  expect(frontier.rows).toEqual(delta.rows.slice(-1));
  expect(frontier.reads).toBeLessThan(10);
  expect(delta.reads).toBeLessThan(10);
  expect((await query(NEW_PROGRESS_SQL, [seq + 4])).reads).toBeLessThan(5);
});

it("folds committed in-window progress on warm reads and replays after a backward clock step or restart", () => {
  const receipts = [{ seq: 1, ts: 100, actor: "one", data: '{"note":"brief"}' }];
  const calls: Array<[string, ...number[]]> = [];
  const read = (sql: string, ...args: number[]) => {
    calls.push([sql, ...args]);
    if (sql === LATEST_PROGRESS_SQL) return receipts.slice(-1);
    return sql === NEW_PROGRESS_SQL
      ? receipts.filter(row => row.seq > args[0])
      : receipts.filter(row => row.ts >= args[0]);
  };
  const window = new ScoreProgressWindow();
  expect(window.read(100, read)).toEqual([{ ts: 100, actor: "one", gauge: false, thin: true }]);
  receipts.push({ seq: 2, ts: 101, actor: "two", data: '{"note":"found the issue","confidence_pct":0}' });
  const expected = [{ ts: 101, actor: "two", gauge: true, thin: false }];
  expect(window.read(101, read)).toEqual(expected);
  expect(window.read(101, read)).toEqual(expected);
  expect(calls).toEqual([[LATEST_PROGRESS_SQL], [RECENT_PROGRESS_SQL, 100], [NEW_PROGRESS_SQL, 1], [NEW_PROGRESS_SQL, 2]]);
  expect(window.read(99, read)).toHaveLength(2);
  expect(calls.at(-1)).toEqual([RECENT_PROGRESS_SQL, 99]);
  expect(new ScoreProgressWindow().read(101, read)).toEqual(expected);
  const empty = new ScoreProgressWindow();
  expect(empty.read(102, read)).toEqual([]);
  expect(empty.read(102, read)).toEqual([]);
  expect(calls.at(-1)).toEqual([NEW_PROGRESS_SQL, 2]);
  const bounded = new ScoreProgressWindow(1);
  expect(bounded.read(100, read)).toHaveLength(2);
  expect(bounded.read(101, read)).toEqual(expected);
  expect(calls.at(-1)).toEqual([RECENT_PROGRESS_SQL, 101]);
});

it("seeks reporting and score windows without scanning unrelated retained history", async () => {
  await query(`CREATE TABLE artefacts(id TEXT PRIMARY KEY,type TEXT,status TEXT,owner TEXT,title TEXT,meta TEXT,status_ts INTEGER,created_ts INTEGER,updated_ts INTEGER,body_md TEXT);
    CREATE INDEX idx_artefacts_type_status ON artefacts(type, status);
    CREATE INDEX idx_ledger_action_ts ON ledger(action, ts);
    WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<12000)
    INSERT INTO artefacts(id,type,status,owner,status_ts,created_ts,body_md)
      SELECT 'retained-'||i,'task','done','worker',i,i,printf('%0200d',i) FROM n;
    WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<12000)
    INSERT INTO ledger(ts,actor,kind,action,artefact_id,data)
      SELECT 300010+i,'worker','mutation','transition','retained-'||i,'{"to":"blocked"}' FROM n;
    INSERT INTO artefacts(id,type,status,owner,status_ts,created_ts,body_md) VALUES
      ('completed','task','todo','worker',300000,300000,printf('%0200d',1)),
      ('fallback','task','done','worker',300000,300000,'too short'),
      ('decision','decision','done','',300000,300000,printf('%0200d',1));
    INSERT INTO ledger(ts,actor,kind,action,artefact_id,data) VALUES
      (300000,'worker','mutation','transition','completed','{"to":"done"}'),
      (299999,'worker','mutation','transition','completed','{"to":"done"}'),
      (300001,'worker','mutation','transition','decision','{"to":"done"}'),
      (300002,'worker','mutation','transition','missing','{"to":"done"}'),
      (300003,'worker','signal','transition','completed','{"to":"done"}'),
      (300004,'worker','mutation','transition','completed','{"status":"done"}');`);
  const previousCompletions = await query(DONE_TRANSITIONS_SQL.replace("idx_ledger_done_time", "idx_ledger_action_time"), [300_000]);
  const previousFallback = await query(`SELECT id, status_ts FROM artefacts WHERE type = 'task' AND status = 'done' AND status_ts >= ?`, [300_000]);
  const previousScores = await query(`SELECT owner, COUNT(*) AS n FROM artefacts
    WHERE created_ts >= ? AND LENGTH(body_md) >= 200 AND owner != '' GROUP BY owner`, [300_000]);
  await query(HISTORY_WINDOW_SCHEMA);

  const completions = await query(DONE_TRANSITIONS_SQL, [300_000]);
  const fallback = await query(RECENT_DONE_TASKS_SQL, [300_000]);
  const scores = await query(RECENT_SCOREABLE_CREATIONS_SQL, [300_000]);
  expect(completions.rows).toEqual([{ ts: 300_000, artefact_id: "completed", data: '{"to":"done"}' }]);
  expect(fallback.rows).toEqual([{ id: "fallback", status_ts: 300_000 }]);
  expect(scores.rows).toEqual([{ owner: "worker", n: 1 }]);
  for (const [before, after] of [[previousCompletions, completions], [previousFallback, fallback], [previousScores, scores]]) {
    expect(before.reads).toBeGreaterThanOrEqual(12_000);
    expect(after.rows).toEqual(before.rows);
    expect(after.reads).toBeLessThan(20);
  }
  await query("UPDATE artefacts SET owner='worker' WHERE id='decision'; UPDATE artefacts SET status='todo' WHERE id='fallback';");
  expect((await query(RECENT_SCOREABLE_CREATIONS_SQL, [300_000])).rows).toEqual([{ owner: "worker", n: 2 }]);
  expect((await query(RECENT_DONE_TASKS_SQL, [300_000])).rows).toEqual([]);
  await query(`WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<12000)
    INSERT INTO ledger(ts,actor,kind,action,artefact_id)
      SELECT 300000+i,'worker','signal','transition','retained-'||i FROM n;
    INSERT INTO ledger(ts,actor,kind,action,artefact_id,data) VALUES
      (300000,'system:watchdog','signal','transition','completed','{"released_owner":"worker"}'),
      (300000,'system:watchdog','mutation','transition','completed','{}'),
      (299999,'system:watchdog','signal','transition','completed','{}'),
      (300001,'system:watchdog','signal','transition','missing','{}');`);
  const watchdog = await query(RECENT_WATCHDOG_TRANSITIONS_SQL, [300_000]);
  expect(watchdog.rows).toEqual([{ owner: "worker", detail: '{"released_owner":"worker"}' }]);
  expect(watchdog.reads).toBeLessThan(20);
  await query("DROP TABLE artefacts;");
});

it("reads only one consensus round's progress in ledger order", async () => {
  await query(`INSERT INTO ledger(ts,actor,kind,action,artefact_id,summary) VALUES
    (300,'alpha','mutation','progress','round-fixture','first contribution'),
    (400,'alpha','mutation','transition','round-fixture','not a contribution'),
    (500,'alpha','signal','progress','round-fixture','not a mutation'),
    (100,'beta','mutation','progress','round-fixture','second contribution');`);
  const archive = await query(`SELECT actor,summary FROM ledger INDEXED BY idx_ledger_kind_action_seq
    WHERE artefact_id=? AND kind='mutation' AND action='progress' ORDER BY seq ASC`, ["round-fixture"]);
  const bounded = await query(CONSENSUS_PROGRESS_SQL, ["round-fixture"]);
  expect(archive.reads).toBeGreaterThan(10_000);
  expect(bounded.rows).toEqual(archive.rows);
  expect(bounded.rows).toEqual([
    { actor: "alpha", summary: "first contribution" },
    { actor: "beta", summary: "second contribution" },
  ]);
  expect(bounded.reads).toBeLessThan(20);
  expect((await query(CONSENSUS_PROGRESS_SQL, ["missing-round"])).reads).toBeLessThan(5);
});

it("seeks forward and backward event pages without sorting the signal archive", async () => {
  const forward = await query(EVENTS_AFTER_SQL, [200, 100]);
  const legacy = await query(`SELECT seq,ts,actor,op,artefact_id,detail FROM events WHERE seq>? ORDER BY seq ASC LIMIT ?`, [200, 100]);
  expect(forward.rows).toEqual(legacy.rows);
  expect(forward.rows).toHaveLength(100);
  expect(forward.reads).toBeLessThan(300);
  const recent = await query(RECENT_EVENTS_SQL, [25]);
  expect(recent.rows).toEqual((await query(`SELECT seq,ts,actor,op,artefact_id,detail FROM events WHERE seq>0 ORDER BY seq DESC LIMIT 25`)).rows);
  expect(recent.reads).toBeLessThan(70);
  expect((await query(EVENTS_AFTER_SQL, [Number.MAX_SAFE_INTEGER, 100])).rows).toEqual([]);
  const plan = await query("EXPLAIN QUERY PLAN " + EVENTS_AFTER_SQL, [200, 100]);
  expect(JSON.stringify(plan.rows)).toContain("INTEGER PRIMARY KEY");
  expect(JSON.stringify(plan.rows)).not.toContain("TEMP B-TREE");
});

it("reads only the named session and preserves all-session and worker-only signals", async () => {
  await query(`CREATE TABLE artefacts(id TEXT,type TEXT,status TEXT,owner TEXT,title TEXT,meta TEXT,status_ts INTEGER,created_ts INTEGER,updated_ts INTEGER);
    CREATE TABLE sessions(id INTEGER PRIMARY KEY,token_id TEXT,name TEXT,last_seen_ts INTEGER,kind TEXT,
      worktree TEXT,first_seen_ts INTEGER NOT NULL DEFAULT 0,UNIQUE(token_id,name));
    WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<12000)
    INSERT INTO sessions(token_id,name,last_seen_ts,kind) SELECT 'token','unrelated-'||i,i,'worker' FROM n;
    INSERT INTO sessions(token_id,name,last_seen_ts,kind) VALUES
      ('agent','active',100,'agent'),('gateway','active',300,'gateway'),('legacy','active',200,NULL);`);
  const before = await query(STALL_SESSION_PINGS_SQL, ["active"]);
  await query(STALL_SESSION_LOOKUP_SCHEMA);
  const after = await query(STALL_SESSION_PINGS_SQL, ["active"]);
  expect(before.reads).toBeGreaterThan(12000);
  expect(after.rows).toEqual([{ seen: 300, worker_seen: 200 }]);
  expect(after.reads).toBeLessThan(10);
  expect((await query(STALL_SESSION_PINGS_SQL, ["missing"])).rows).toEqual([{ seen: null, worker_seen: null }]);
});

it("seeks board recency and watchdog presence across rotated tokens without reading session history", async () => {
  await query(`CREATE TABLE auth_tokens(id TEXT PRIMARY KEY,label TEXT,principal TEXT);
    INSERT INTO auth_tokens VALUES ('token','worker','principal'),('agent','new-label','principal'),
      ('gateway','other','other'),('no-session','worker','principal');
    UPDATE sessions SET last_seen_ts=20000 WHERE token_id='agent';
    INSERT INTO sessions(token_id,name,last_seen_ts,kind) VALUES ('legacy','newest-orphan',21000,'worker'),
      ('token','same-time',20000,'worker');`);
  const beforeBoard = await query(`SELECT s.token_id,s.name,s.worktree,s.first_seen_ts,s.last_seen_ts,t.label
    FROM sessions s LEFT JOIN auth_tokens t ON t.id=s.token_id
    ORDER BY s.last_seen_ts DESC,s.id ASC LIMIT 100`);
  const beforeOwner = await query(`SELECT MAX(s.last_seen_ts) AS seen FROM sessions s JOIN auth_tokens t ON t.id=s.token_id
    WHERE t.label=? OR t.principal=?`, ["principal", "principal"]);
  const bulkBefore = await query(`SELECT t.label,t.principal,MAX(s.last_seen_ts) AS seen
    FROM sessions s JOIN auth_tokens t ON t.id=s.token_id GROUP BY t.label,t.principal`);
  const update = `UPDATE sessions SET last_seen_ts=last_seen_ts+1 WHERE token_id='legacy' AND name='active'`;
  const beforeWrite = await query(update);
  await query(SESSION_RECENCY_SCHEMA);
  const board = await query(BOARD_SESSIONS_SQL);
  expect(beforeBoard.reads).toBeGreaterThan(12_000);
  expect(board.rows).toEqual(beforeBoard.rows);
  expect(board.rows[0]).toMatchObject({ name: "newest-orphan", label: null });
  expect(board.reads).toBeLessThan(400);
  const owner = await query(OWNER_SESSION_SEEN_SQL, ["principal", "principal"]);
  expect(owner.rows).toEqual(beforeOwner.rows);
  expect(owner.rows).toEqual([{ seen: 20000 }]);
  expect(owner.reads).toBeLessThan(25);
  expect((await query(OWNER_SESSION_SEEN_SQL, ["missing", "missing"])).rows).toEqual([{ seen: null }]);
  const bulk = await query(ALL_OWNER_SESSIONS_SQL);
  // The caller already folds matching labels/principals using MAX and skips
  // tokens without sessions. Compare that projection for both query shapes.
  const byOwner = (rows: Record<string, unknown>[]) => {
    const owners = new Map<string, number>();
    for (const row of rows) {
      if (row.seen == null) continue;
      for (const name of [row.label, row.principal]) {
        if (name) owners.set(String(name), Math.max(owners.get(String(name)) ?? 0, Number(row.seen)));
      }
    }
    return Object.fromEntries(owners);
  };
  expect(byOwner(bulk.rows)).toEqual(byOwner(bulkBefore.rows));
  expect(bulk.reads).toBeLessThan(30);
  expect((await query(update)).writes - beforeWrite.writes).toBe(2);
});

it("folds only this card's breach signals and finds closed and legacy breach cards by key", async () => {
  await query(`INSERT INTO ledger(ts,actor,kind,action,artefact_id) VALUES
    (300,'hub','signal','transition_rejected','BR#42'),(200,'hub','signal','replay_mismatch','BR#42'),
    (900,'hub','mutation','transition_rejected','BR#42'),(100,'hub','signal','transition_rejected','BR#42'),
    (900,'hub','signal','transition_rejected','BR#420');`);
  const events = await query(BREACH_EVENTS_SQL, ["BR#42", 100]);
  expect(events.rows.map(row => row.ts)).toEqual([300, 200]);
  expect(events.reads).toBeLessThan(20);
  await query(`WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<12000)
    INSERT INTO artefacts(id,type,status,meta,status_ts,created_ts)
      SELECT 'unrelated-'||i,'task','done',json_object('breach_key','other|'||i),0,0 FROM n;
    INSERT INTO artefacts(id,type,status,meta,status_ts,created_ts) VALUES ('legacy','task','done','{"breach_key":"BR#42|scope"}',0,0),
      ('open','task','todo','{"breach_key":"BR#42|state"}',0,0),('wrong','task','todo','{"breach_key":"BR#420|state"}',0,0);`);
  await query(BREACH_CARD_LOOKUP_SCHEMA);
  const cards = await query(BREACH_CARDS_SQL, ["BR#42|", "BR#42}"]);
  expect(cards.rows.map(row => row.id).sort()).toEqual(["legacy", "open"]);
  expect(cards.reads).toBeLessThan(10);
});


it("seeks only active rows, with a stable cursor and bounded pages", async () => {
  await query(`WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<12)
    INSERT INTO artefacts(id,type,status) SELECT 'running-'||i,'task','in_progress' FROM n`);
  const end = await query("SELECT MAX(rowid) AS cursor FROM artefacts");
  const limit = Number(end.rows[0].cursor);
  const first = await query(STALL_SWEEP_PAGE_SQL, [0, limit]);
  expect(first.rows.map(row => row.id)).toEqual(["running-1", "running-2", "running-3", "running-4"]);
  expect(first.reads).toBeLessThan(12);
  await query("UPDATE artefacts SET status='done' WHERE id='running-5'");
  const second = await query(STALL_SWEEP_PAGE_SQL, [Number(first.rows.at(-1)!.cursor), limit]);
  expect(second.rows.map(row => row.id)).toEqual(["running-6", "running-7", "running-8", "running-9"]);
  expect(second.reads).toBeLessThan(12);
});


it("seeks recovery duties by subject and preserves episode, repair and disposition matching", async () => {
  await query("CREATE UNIQUE INDEX artefacts_fixture_id ON artefacts(id)");
  await query(DUTY_LOOKUP_SCHEMA);
  await query(`INSERT INTO artefacts(id,type,status,created_ts,meta) VALUES
    ('repair','task','todo',10,'{"machine_duty":{"subject":"BR#42","kind":"task-recovery","wait_episode":"a"}}'),
    ('tracking','task','blocked',20,'{"machine_duty":{"subject":"BR#42","kind":"task-recovery","wait_episode":"a","reason":"queue_binding"},"blocked":{"await_event":{"event":"pr_merged","repo":"owner/repo","n":42}}}'),
    ('diagnostic','task','todo',30,'{"machine_duty":{"subject":"BR#42","kind":"diagnostic","wait_episode":"a"}}'),
    ('done-duty','task','done',40,'{"machine_duty":{"subject":"BR#42","kind":"task-recovery","wait_episode":"a"},"execution_result":{"outcome":"stale"}}'),
    ('other-episode','task','superseded',50,'{"machine_duty":{"subject":"BR#42","kind":"task-recovery","wait_episode":"b"}}'),
    ('other-subject','task','done',60,'{"machine_duty":{"subject":"BR#420","kind":"task-recovery","wait_episode":"a"}}')`);
  const cases = [
    { reason: "conflict", repo: "owner/repo", pr: 42, expected: "repair" },
    { reason: "conflict", repo: "owner/repo", pr: 43, expected: "tracking" },
    { reason: "execution_environment", repo: null, pr: null, expected: "diagnostic" },
  ];
  for (const { reason, repo, pr, expected } of cases) {
    const args = ["BR#42", reason, "a", reason, repo, pr];
    const active = await query(ACTIVE_TASK_RECOVERY_SQL, args);
    expect(active.rows).toEqual([{ id: expected }]);
    expect((await query(ACTIVE_TASK_RECOVERY_BACKFILL_SQL, args)).rows).toEqual(active.rows);
    expect(active.reads).toBeLessThan(40);
  }
  const terminal = await query(TERMINAL_TASK_RECOVERY_SQL, ["BR#42", "a"]);
  expect(terminal.rows).toMatchObject([{ id: "done-duty", status: "done", created_ts: 40 }]);
  expect(JSON.parse(String(terminal.rows[0].meta)).execution_result.outcome).toBe("stale");
  expect(terminal.reads).toBeLessThan(40);
  const legacy = await query(TERMINAL_TASK_RECOVERY_BACKFILL_SQL, ["BR#42", "a"]);
  expect(legacy.rows).toEqual(terminal.rows);
  expect(legacy.reads).toBeGreaterThan(12_000);
  expect((await query(TERMINAL_TASK_RECOVERY_SQL, ["missing", "a"])).rows).toEqual([]);
});

it("migrates the old FTS trigger and indexes only effective title or body changes", async () => {
  await query(`ALTER TABLE artefacts ADD COLUMN body_md TEXT DEFAULT '';`);
  await query(ARTEFACT_SEARCH_SCHEMA);
  await query(`DROP TRIGGER artefacts_au; CREATE TRIGGER artefacts_au AFTER UPDATE ON artefacts BEGIN
    INSERT INTO artefacts_fts(artefacts_fts,rowid,title,body_md) VALUES('delete',old.rowid,old.title,old.body_md);
    INSERT INTO artefacts_fts(rowid,title,body_md) VALUES(new.rowid,new.title,new.body_md);
  END;
  INSERT INTO artefacts(id,type,status,title,body_md,meta) VALUES
    ('fts-fixture','task','todo','original title','original body','{}');`);
  const old = await query(`UPDATE artefacts SET meta='{"heartbeat":1}' WHERE id='fts-fixture'`);
  expect((await query(ARTEFACT_SEARCH_LEGACY_TRIGGER_SQL)).rows).toHaveLength(1);
  await query(ARTEFACT_SEARCH_MIGRATION_SQL);
  await query(ARTEFACT_SEARCH_SCHEMA);
  expect((await query(ARTEFACT_SEARCH_LEGACY_TRIGGER_SQL)).rows).toHaveLength(0);
  expect((await query(`UPDATE artefacts SET meta='{"heartbeat":2}' WHERE id='fts-fixture'`)).writes).toBe(1);
  expect(old.writes).toBeGreaterThan(1);
  expect((await query(`UPDATE artefacts SET title=title,body_md=body_md WHERE id='fts-fixture'`)).writes).toBe(1);
  const search = (term: string) => query("SELECT rowid FROM artefacts_fts WHERE artefacts_fts MATCH ?", [term]);
  expect((await search("original")).rows).toHaveLength(1);
  await query(`UPDATE artefacts SET title='replacement',body_md='new passage' WHERE id='fts-fixture'`);
  expect((await search("original")).rows).toEqual([]);
  expect((await search("replacement")).rows).toHaveLength(1);
  expect((await search("passage")).rows).toHaveLength(1);
  await query(`DELETE FROM artefacts WHERE id='fts-fixture'`);
  expect((await search("replacement")).rows).toEqual([]);
});
