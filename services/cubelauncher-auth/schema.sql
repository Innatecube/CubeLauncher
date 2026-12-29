CREATE TABLE IF NOT EXISTS users (
  uuid TEXT PRIMARY KEY,
  username TEXT NOT NULL UNIQUE COLLATE NOCASE,
  username_lower TEXT NOT NULL UNIQUE,
  password_hash TEXT NOT NULL,
  skin_hash TEXT,
  skin_model TEXT NOT NULL DEFAULT 'classic',
  cape_hash TEXT,
  created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tokens (
  access_token TEXT PRIMARY KEY,
  client_token TEXT NOT NULL,
  user_uuid TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  FOREIGN KEY (user_uuid) REFERENCES users(uuid) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS join_sessions (
  server_id TEXT PRIMARY KEY,
  user_uuid TEXT NOT NULL,
  selected_profile TEXT NOT NULL,
  expires_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS textures (
  hash TEXT PRIMARY KEY,
  png_b64 TEXT NOT NULL,
  size INTEGER NOT NULL,
  created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_tokens_user ON tokens(user_uuid);
CREATE INDEX IF NOT EXISTS idx_users_skin ON users(skin_hash);
