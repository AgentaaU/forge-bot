-- A failed history update must not leave an archived attempt occupying a
-- worker. Keep the retirement timestamp independently of the run payload.
CREATE TABLE retired_runs (
    run_id INTEGER PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,
    retired_at TEXT NOT NULL
);
CREATE VIEW active_runs AS
    SELECT id, session_key, payload FROM runs
    WHERE finished_at IS NULL
      AND NOT EXISTS (SELECT 1 FROM retired_runs WHERE run_id = runs.id);
