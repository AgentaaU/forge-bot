-- Delivery bookkeeping only. Open state, ownership and waits come from the forge.
-- A linked PR shares its conversation's budget but keeps its own destination.
CREATE TABLE idle_receipts (
    conversation TEXT PRIMARY KEY COLLATE NOCASE,
    object TEXT UNIQUE COLLATE NOCASE NOT NULL,
    session_key TEXT NOT NULL REFERENCES sessions(key) ON DELETE CASCADE,
    cycle TEXT UNIQUE NOT NULL,
    user_id TEXT NOT NULL,
    request TEXT NOT NULL,
    receipt TEXT NOT NULL,
    activity INTEGER NOT NULL,
    checked INTEGER NOT NULL DEFAULT 0,
    posts INTEGER NOT NULL DEFAULT 0,
    sender TEXT,
    body TEXT,
    pending INTEGER NOT NULL DEFAULT 0,
    delivered INTEGER NOT NULL DEFAULT 0,
    alerted INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idle_check ON idle_receipts(checked,activity) WHERE alerted=0;
CREATE INDEX idle_session ON idle_receipts(session_key);
