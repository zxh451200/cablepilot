ALTER TABLE outbox_events ADD COLUMN aggregate_type TEXT;
ALTER TABLE outbox_events ADD COLUMN aggregate_id TEXT;
ALTER TABLE outbox_events ADD COLUMN event_version INTEGER NOT NULL DEFAULT 1;
ALTER TABLE outbox_events ADD COLUMN occurred_at TEXT;
ALTER TABLE outbox_events ADD COLUMN attempt_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE outbox_events ADD COLUMN next_attempt_at TEXT;
ALTER TABLE outbox_events ADD COLUMN last_error TEXT;
ALTER TABLE outbox_events ADD COLUMN dead_lettered_at TEXT;
ALTER TABLE outbox_events ADD COLUMN lease_token TEXT;
ALTER TABLE outbox_events ADD COLUMN lease_until TEXT;

UPDATE outbox_events SET occurred_at = created_at WHERE occurred_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_outbox_pending
ON outbox_events (tenant_id, event_type, next_attempt_at, created_at)
WHERE published_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_outbox_lease
ON outbox_events (lease_until)
WHERE published_at IS NULL AND lease_token IS NOT NULL;

CREATE TABLE IF NOT EXISTS background_jobs (
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    organization_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'cancel_requested', 'waiting_input', 'succeeded', 'failed', 'cancelled')),
    input_json TEXT NOT NULL,
    progress_json TEXT NOT NULL,
    result_json TEXT NOT NULL,
    error_code TEXT,
    error_message TEXT,
    created_by TEXT NOT NULL,
    version INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    max_attempts INTEGER NOT NULL DEFAULT 5 CHECK (max_attempts BETWEEN 1 AND 20),
    next_run_at TEXT,
    timeout_seconds INTEGER NOT NULL DEFAULT 300 CHECK (timeout_seconds BETWEEN 1 AND 86400),
    timeout_at TEXT,
    cancel_requested INTEGER NOT NULL DEFAULT 0,
    lease_token TEXT,
    lease_until TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    started_at TEXT,
    finished_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_background_jobs_org_status
ON background_jobs (tenant_id, organization_id, status, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_background_jobs_claim
ON background_jobs (tenant_id, kind, status, next_run_at, created_at);

CREATE INDEX IF NOT EXISTS idx_background_jobs_lease
ON background_jobs (lease_until)
WHERE status IN ('running', 'cancel_requested') AND lease_token IS NOT NULL;
