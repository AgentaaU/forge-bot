CREATE TABLE sessions (
    key TEXT PRIMARY KEY,
    repository TEXT NOT NULL,
    location TEXT NOT NULL,
    agent TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX sessions_activity ON sessions(updated_at);

-- Each attempt gets its own row, even when recovery reuses a job id.
-- Project the common queries from the serialized record so the payload and
-- its indexes cannot diverge. Insertion order preserves ties in run times.
CREATE TABLE runs (
    id INTEGER PRIMARY KEY,
    session_key TEXT NOT NULL REFERENCES sessions(key) ON DELETE CASCADE,
    payload TEXT NOT NULL,
    job_id TEXT AS (payload ->> 'job_id') STORED,
    finished_at TEXT AS (payload ->> 'finished_at') STORED,
    model TEXT AS (payload ->> 'model') STORED,
    usage_model TEXT AS (coalesce(model, 'unknown')),
    prompt_tokens INTEGER AS (payload ->> '$.cache.prompt_tokens') STORED,
    cached_tokens INTEGER AS (payload ->> '$.cache.cached_tokens') STORED
);
CREATE INDEX runs_history ON runs(session_key, id);
CREATE INDEX runs_attempts ON runs(job_id, id);
CREATE INDEX runs_active ON runs(session_key) WHERE finished_at IS NULL;
CREATE INDEX runs_dispatch ON runs(session_key, id) WHERE payload ->> 'prompt' IS NOT NULL;
CREATE INDEX runs_review ON runs(session_key, id) WHERE payload ->> 'pr_review_job' IS NOT NULL;
CREATE INDEX runs_usage ON runs(session_key, usage_model, prompt_tokens, cached_tokens);

-- A Navigator sequence uses its stable parent id as the cursor. Archived
-- and rejected sequences retain their id but never enter recovery.
CREATE TABLE jobs (
    id TEXT PRIMARY KEY,
    session_key TEXT,
    created_at TEXT,
    state TEXT NOT NULL CHECK(state IN ('pending', 'halt', 'waiting', 'done')),
    payload TEXT,
    CHECK(state IN ('done', 'waiting') OR
          (session_key IS NOT NULL AND created_at IS NOT NULL AND payload IS NOT NULL))
);
CREATE INDEX jobs_queue ON jobs(created_at) WHERE state IN ('pending', 'halt');
CREATE INDEX jobs_session ON jobs(session_key) WHERE state IN ('pending', 'halt');

CREATE TABLE agent_sessions (slot TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE agent_settings (user TEXT PRIMARY KEY, payload TEXT NOT NULL);
CREATE TABLE repository_agent_settings (
    repository TEXT NOT NULL, user TEXT NOT NULL, payload TEXT NOT NULL,
    PRIMARY KEY(repository, user)
);
CREATE TABLE conversation_selections (key TEXT PRIMARY KEY, payload TEXT NOT NULL);
CREATE TABLE ascensions (key TEXT PRIMARY KEY, offset INTEGER NOT NULL);
CREATE TABLE poller_cursors (repository TEXT PRIMARY KEY, payload TEXT NOT NULL);
CREATE TABLE auto_triggers (id INTEGER PRIMARY KEY, key TEXT NOT NULL UNIQUE);
CREATE TABLE push_subscriptions (
    endpoint TEXT PRIMARY KEY, recipient TEXT NOT NULL, payload TEXT NOT NULL
);
CREATE INDEX push_recipient ON push_subscriptions(recipient COLLATE NOCASE);
