-- AI 租户公开控制配置与原子用量计数；不存储 Provider 密钥或提示词内容。

CREATE TABLE ai_tenant_controls (
    tenant_id                             BLOB PRIMARY KEY REFERENCES tenants(id),
    requests_per_window                   INTEGER NOT NULL DEFAULT 120 CHECK (requests_per_window BETWEEN 1 AND 1000000),
    window_seconds                        INTEGER NOT NULL DEFAULT 60 CHECK (window_seconds BETWEEN 1 AND 86400),
    max_concurrent_requests               INTEGER NOT NULL DEFAULT 4 CHECK (max_concurrent_requests BETWEEN 1 AND 1024),
    budget_micros                         INTEGER NULL CHECK (budget_micros IS NULL OR budget_micros >= 0),
    input_price_micros_per_1k_tokens      INTEGER NOT NULL DEFAULT 0 CHECK (input_price_micros_per_1k_tokens BETWEEN 0 AND 1000000000),
    output_price_micros_per_1k_tokens     INTEGER NOT NULL DEFAULT 0 CHECK (output_price_micros_per_1k_tokens BETWEEN 0 AND 1000000000),
    version                               INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1)
);

CREATE TABLE ai_usage_counters (
    tenant_id                BLOB PRIMARY KEY REFERENCES tenants(id),
    window_started_at        TEXT NOT NULL,
    request_count            INTEGER NOT NULL CHECK (request_count >= 0),
    active_requests          INTEGER NOT NULL CHECK (active_requests >= 0),
    reserved_budget_micros   INTEGER NOT NULL DEFAULT 0 CHECK (reserved_budget_micros >= 0)
);

INSERT INTO ai_tenant_controls (tenant_id) SELECT id FROM tenants;
