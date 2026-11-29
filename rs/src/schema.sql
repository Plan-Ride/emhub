PRAGMA journal_mode=WAL;
CREATE TABLE IF NOT EXISTS map_stops (
  station_id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  lat REAL NOT NULL,
  lon REAL NOT NULL,
  orig_lat REAL,
  orig_lon REAL,
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS map_stations (
  station_id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  data TEXT NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS map_children (
  child_id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  parent_id TEXT NOT NULL,
  data TEXT NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS map_segments (
  segment TEXT PRIMARY KEY,
  points TEXT NOT NULL,
  source TEXT NOT NULL DEFAULT 'manual',
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS users (
  id INTEGER PRIMARY KEY,
  username TEXT UNIQUE NOT NULL,
  password_hash TEXT NOT NULL,
  email TEXT NOT NULL DEFAULT '',
  oidc_sub TEXT UNIQUE,
  oidc_name TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS crowd_reports (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  trip_key TEXT NOT NULL,
  level INTEGER NOT NULL,
  reporter TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS crowd_trip ON crowd_reports(trip_key, created_at);
CREATE TABLE IF NOT EXISTS submissions (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  kind TEXT NOT NULL,
  name TEXT NOT NULL,
  email TEXT NOT NULL DEFAULT '',
  data TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'new',
  note TEXT NOT NULL DEFAULT '',
  reviewed_by TEXT NOT NULL DEFAULT '',
  reviewed_at INTEGER
);
CREATE TABLE IF NOT EXISTS saved_replies (
  id INTEGER PRIMARY KEY,
  title TEXT NOT NULL,
  body_sk TEXT NOT NULL DEFAULT '',
  body_en TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS releases (
  version TEXT PRIMARY KEY,
  released_at INTEGER,
  notes_en TEXT NOT NULL DEFAULT '',
  notes_sk TEXT NOT NULL DEFAULT '',
  notified INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS map_history (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  username TEXT NOT NULL,
  action TEXT NOT NULL,
  tbl TEXT NOT NULL,
  key_col TEXT NOT NULL,
  key TEXT NOT NULL,
  before TEXT,
  after TEXT,
  undone_at INTEGER
);
CREATE TABLE IF NOT EXISTS search_stats (
  day TEXT NOT NULL,
  kind TEXT NOT NULL,
  a TEXT NOT NULL,
  b TEXT NOT NULL DEFAULT '',
  n INTEGER NOT NULL DEFAULT 0,
  empty INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (day, kind, a, b)
);
CREATE TABLE IF NOT EXISTS feed_history (
  day TEXT NOT NULL,
  feed TEXT NOT NULL,
  trips INTEGER,
  result TEXT NOT NULL DEFAULT '',
  alerted INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (day, feed)
);
CREATE TABLE IF NOT EXISTS build_snapshots (
  built INTEGER PRIMARY KEY,
  data TEXT NOT NULL,
  changes TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS notices (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  level TEXT NOT NULL DEFAULT 'info',
  title_sk TEXT NOT NULL DEFAULT '',
  title_en TEXT NOT NULL DEFAULT '',
  body_sk TEXT NOT NULL DEFAULT '',
  body_en TEXT NOT NULL DEFAULT '',
  lines TEXT NOT NULL DEFAULT '',
  stops TEXT NOT NULL DEFAULT '',
  starts_at INTEGER,
  ends_at INTEGER
);
CREATE TABLE IF NOT EXISTS audit_log (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  username TEXT NOT NULL,
  action TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS trip_links (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  username TEXT NOT NULL DEFAULT '',
  data TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS admin_lines (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL,
  data TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS map_vias (
  segment TEXT PRIMARY KEY,
  points TEXT NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS map_ways (
  way_key TEXT PRIMARY KEY,
  data TEXT NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS map_routes (
  route_key TEXT PRIMARY KEY,
  stations TEXT NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
  token_hash TEXT PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  expires_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS oidc_states (
  state TEXT PRIMARY KEY,
  verifier TEXT NOT NULL,
  mode TEXT NOT NULL,
  user_id INTEGER,
  created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS bugs (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  status TEXT NOT NULL DEFAULT 'new',
  category TEXT NOT NULL DEFAULT 'other',
  title TEXT NOT NULL,
  description TEXT NOT NULL,
  name TEXT NOT NULL DEFAULT '',
  email TEXT NOT NULL DEFAULT '',
  platform TEXT NOT NULL DEFAULT '',
  app_version TEXT NOT NULL DEFAULT '',
  device TEXT NOT NULL DEFAULT '',
  logs TEXT NOT NULL DEFAULT '',
  consent_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS openday_answers (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  lang TEXT NOT NULL,
  liked TEXT NOT NULL DEFAULT '',
  download TEXT NOT NULL DEFAULT '',
  travel TEXT NOT NULL DEFAULT '',
  rating INTEGER,
  comment TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS submission_images (
  id INTEGER PRIMARY KEY,
  submission_id INTEGER NOT NULL REFERENCES submissions(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  mime TEXT NOT NULL,
  data BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS bug_images (
  id INTEGER PRIMARY KEY,
  bug_id INTEGER NOT NULL REFERENCES bugs(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  mime TEXT NOT NULL,
  data BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS bug_messages (
  id INTEGER PRIMARY KEY,
  bug_id INTEGER NOT NULL REFERENCES bugs(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  kind TEXT NOT NULL,            -- reply | note | status | system
  author TEXT NOT NULL DEFAULT '',
  body TEXT NOT NULL,
  mail_status TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS community_reports (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  trip_key TEXT NOT NULL,
  line TEXT NOT NULL,
  stop_index INTEGER NOT NULL,
  stop_name TEXT NOT NULL,
  scheduled_ms INTEGER NOT NULL,
  delay_s INTEGER NOT NULL,
  reporter TEXT NOT NULL,
  platform TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS community_trip ON community_reports(trip_key, created_at);
CREATE INDEX IF NOT EXISTS community_time ON community_reports(created_at);
CREATE TABLE IF NOT EXISTS blocked_reporters (
  reporter TEXT PRIMARY KEY,
  created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS email_templates (
  name TEXT PRIMARY KEY,
  html TEXT NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS site_pages (
  name TEXT NOT NULL,
  lang TEXT NOT NULL,
  html TEXT NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (name, lang)
);
CREATE TABLE IF NOT EXISTS invites (
  token_hash TEXT PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  expires_at INTEGER NOT NULL
);
