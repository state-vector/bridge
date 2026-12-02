export const SESSION_RECENCY_SCHEMA = `
  CREATE INDEX IF NOT EXISTS idx_sessions_board_recency ON sessions(last_seen_ts DESC);
  CREATE INDEX IF NOT EXISTS idx_sessions_token_recency ON sessions(token_id,last_seen_ts DESC);
`;

export const BOARD_SESSIONS_SQL = `SELECT s.token_id, s.name, s.worktree, s.first_seen_ts, s.last_seen_ts, t.label
  FROM sessions s INDEXED BY idx_sessions_board_recency
  LEFT JOIN auth_tokens t ON t.id=s.token_id
  ORDER BY s.last_seen_ts DESC, s.id ASC LIMIT 100`;

// The sessions table owns presence. Seek the latest timestamp per token and
// keep both the legacy label and principal paths, including rotated tokens.
const latestForToken = `(SELECT s.last_seen_ts FROM sessions s INDEXED BY idx_sessions_token_recency
  WHERE s.token_id=t.id ORDER BY s.last_seen_ts DESC LIMIT 1)`;

export const OWNER_SESSION_SEEN_SQL = `SELECT MAX(${latestForToken}) AS seen
  FROM auth_tokens t WHERE t.label=? OR t.principal=?`;

export const ALL_OWNER_SESSIONS_SQL = `SELECT t.label,t.principal,${latestForToken} AS seen FROM auth_tokens t`;
