CREATE TABLE opening_stock_batches (
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL REFERENCES tenants(id),
    organization_id TEXT NOT NULL REFERENCES organizations(id),
    file_name TEXT NOT NULL,
    file_sha256 TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('draft', 'approved', 'posted', 'cancelled')),
    reason TEXT NOT NULL,
    created_by TEXT NOT NULL,
    approved_by TEXT,
    version INTEGER NOT NULL,
    total_rows INTEGER NOT NULL DEFAULT 0,
    valid_rows INTEGER NOT NULL DEFAULT 0,
    invalid_rows INTEGER NOT NULL DEFAULT 0,
    total_reels INTEGER NOT NULL DEFAULT 0,
    total_length_e6 INTEGER NOT NULL DEFAULT 0,
    total_quantity_e6 INTEGER NOT NULL DEFAULT 0,
    total_cost_e6 INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    posted_at TEXT
);

CREATE UNIQUE INDEX idx_opening_stock_idempotency
ON opening_stock_batches (tenant_id, organization_id, idempotency_key);
CREATE UNIQUE INDEX idx_opening_stock_posted_file
ON opening_stock_batches (tenant_id, organization_id, file_sha256)
WHERE status = 'posted';
CREATE INDEX idx_opening_stock_org_status
ON opening_stock_batches (tenant_id, organization_id, status, created_at DESC);

CREATE TABLE opening_stock_lines (
    batch_id TEXT NOT NULL REFERENCES opening_stock_batches(id) ON DELETE CASCADE,
    row_no INTEGER NOT NULL,
    sku_id TEXT REFERENCES product_skus(id),
    warehouse_id TEXT REFERENCES warehouses(id),
    location_id TEXT REFERENCES warehouse_locations(id),
    reel_id TEXT REFERENCES cable_reels(id),
    reel_code TEXT,
    lot_code TEXT,
    quantity_e6 INTEGER NOT NULL,
    cost_value_e6 INTEGER NOT NULL,
    quality_status TEXT NOT NULL CHECK (quality_status IN ('pending', 'released', 'quarantined', 'rejected')),
    status TEXT NOT NULL CHECK (status IN ('valid', 'invalid')),
    errors_json TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY (batch_id, row_no)
);

CREATE INDEX idx_opening_stock_lines_sku
ON opening_stock_lines (batch_id, sku_id);
