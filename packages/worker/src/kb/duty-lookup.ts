/** A small, durable secondary lookup. Building a JSON expression index over
 * historical artefact metadata synchronously can reset the DO. Backfill this
 * mirror in committed pages, yielding between them; triggers cover new writes.
 */
export const DUTY_LOOKUP_SCHEMA = `
  CREATE TABLE IF NOT EXISTS machine_duty_subjects (
    task_id TEXT PRIMARY KEY, subject TEXT NOT NULL
  );
  CREATE INDEX IF NOT EXISTS machine_duty_subject_lookup ON machine_duty_subjects(subject);
  CREATE TRIGGER IF NOT EXISTS machine_duty_subject_insert AFTER INSERT ON artefacts
  WHEN new.type='task' AND json_type(new.meta,'$.machine_duty.subject')='text' BEGIN
    INSERT OR REPLACE INTO machine_duty_subjects VALUES(new.id,json_extract(new.meta,'$.machine_duty.subject'));
  END;
  CREATE TRIGGER IF NOT EXISTS machine_duty_subject_update AFTER UPDATE OF meta,type ON artefacts BEGIN
    DELETE FROM machine_duty_subjects WHERE task_id=new.id;
    INSERT INTO machine_duty_subjects SELECT new.id,json_extract(new.meta,'$.machine_duty.subject')
      WHERE new.type='task' AND json_type(new.meta,'$.machine_duty.subject')='text';
  END;
  CREATE TRIGGER IF NOT EXISTS machine_duty_subject_delete AFTER DELETE ON artefacts BEGIN
    DELETE FROM machine_duty_subjects WHERE task_id=old.id;
  END;
`;

// Use the existing projection only to find candidate IDs. The artefact
// continues to own the duty's kind, episode, wait route and disposition.
const subjectCards = `FROM machine_duty_subjects d INDEXED BY machine_duty_subject_lookup
  CROSS JOIN artefacts a ON a.id=d.task_id WHERE d.subject=? AND a.type='task'
    AND json_extract(a.meta,'$.machine_duty.subject')=d.subject`;
const unindexedSubjectCards = `FROM artefacts a WHERE json_extract(a.meta,'$.machine_duty.subject')=? AND a.type='task'`;

const activeTaskRecoverySql = (cards: string) => `SELECT a.id ${cards}
  AND a.status NOT IN ('done','superseded')
  AND (json_extract(a.meta,'$.machine_duty.kind')='task-recovery'
    OR (?='execution_environment' AND json_extract(a.meta,'$.machine_duty.kind') IN ('diagnostic','line_recovery')))
  AND coalesce(json_extract(a.meta,'$.machine_duty.wait_episode'),'')=?
  AND NOT coalesce(?='conflict' AND a.status='blocked'
    AND json_extract(a.meta,'$.machine_duty.reason')='queue_binding'
    AND json_extract(a.meta,'$.blocked.await_event.event')='pr_merged'
    AND json_extract(a.meta,'$.blocked.await_event.repo')=?
    AND json_extract(a.meta,'$.blocked.await_event.n')=?,0)
  ORDER BY a.created_ts DESC LIMIT 1`;

const terminalTaskRecoverySql = (cards: string) => `SELECT a.id,a.status,a.created_ts,a.meta ${cards}
  AND a.status IN ('done','superseded')
  AND json_extract(a.meta,'$.machine_duty.kind')='task-recovery'
  AND coalesce(json_extract(a.meta,'$.machine_duty.wait_episode'),'')=?
  ORDER BY a.created_ts DESC LIMIT 1`;

export const ACTIVE_TASK_RECOVERY_SQL = activeTaskRecoverySql(subjectCards);
export const TERMINAL_TASK_RECOVERY_SQL = terminalTaskRecoverySql(subjectCards);
export const ACTIVE_TASK_RECOVERY_BACKFILL_SQL = activeTaskRecoverySql(unindexedSubjectCards);
export const TERMINAL_TASK_RECOVERY_BACKFILL_SQL = terminalTaskRecoverySql(unindexedSubjectCards);

export async function backfillDutyLookup(sql: SqlStorage): Promise<void> {
  const key = 'machine_duty_subject_cursor_v1';
  const saved = sql.exec<{value: string}>(`SELECT value FROM settings WHERE key=?`, key).toArray()[0];
  const previous: string = saved ? JSON.parse(saved.value) : '';
  if (previous === 'done') return;
  let cursor = previous;
  while (true) {
    // Select primary keys first; only these rows' JSON is read this turn.
    const page = sql.exec<{id: string}>(`SELECT id FROM artefacts WHERE id>? ORDER BY id LIMIT 32`, cursor).toArray();
    if (!page.length) {
      sql.exec(`INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)`, key, JSON.stringify('done'));
      return;
    }
    const end = page[page.length - 1].id;
    sql.exec(`INSERT OR IGNORE INTO machine_duty_subjects(task_id,subject)
      SELECT id,json_extract(meta,'$.machine_duty.subject') FROM artefacts
      WHERE id>? AND id<=? AND type='task' AND json_type(meta,'$.machine_duty.subject')='text'`, cursor, end);
    sql.exec(`INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)`, key, JSON.stringify(end));
    cursor = end;
    await new Promise<void>(resolve => setTimeout(resolve, 0));
  }
}
