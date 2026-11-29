-- 销售出库履约：计划 -> 拣货 -> 独立复核 -> 原子过账。
-- 数量沿用 SQLite 的 *_e6 约定；扫码与复核证据不可覆盖或删除。

CREATE TABLE fulfillment_plans (
    id                   BLOB PRIMARY KEY,
    tenant_id            BLOB NOT NULL REFERENCES tenants(id),
    organization_id      BLOB NOT NULL REFERENCES organizations(id),
    sales_order_id       BLOB NOT NULL REFERENCES sales_orders(id),
    customer_id          BLOB NOT NULL REFERENCES business_partners(id),
    warehouse_id         BLOB NOT NULL REFERENCES warehouses(id),
    document_no          TEXT NOT NULL,
    status               TEXT NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','allocated','completed','cancelled')),
    allocation_rule      TEXT NOT NULL CHECK (length(trim(allocation_rule)) > 0),
    algorithm_version    TEXT NOT NULL CHECK (length(trim(algorithm_version)) > 0),
    created_by           BLOB NOT NULL,
    created_at           TEXT NOT NULL,
    updated_at           TEXT NOT NULL,
    allocated_at         TEXT NULL,
    completed_at         TEXT NULL,
    cancelled_at         TEXT NULL,
    cancellation_reason  TEXT NULL,
    version              INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, document_no),
    CHECK (
        (status = 'allocated' AND allocated_at IS NOT NULL)
        OR (status = 'completed' AND allocated_at IS NOT NULL AND completed_at IS NOT NULL)
        OR (status = 'cancelled' AND cancelled_at IS NOT NULL
            AND cancellation_reason IS NOT NULL AND length(trim(cancellation_reason)) > 0)
        OR status = 'draft'
    )
);
CREATE UNIQUE INDEX uq_fulfillment_plan_active_order
    ON fulfillment_plans (tenant_id, sales_order_id)
    WHERE status IN ('draft', 'allocated');
CREATE INDEX idx_fulfillment_plans_order
    ON fulfillment_plans (tenant_id, sales_order_id, created_at, id);

CREATE TABLE fulfillment_plan_lines (
    id                       BLOB PRIMARY KEY,
    tenant_id                BLOB NOT NULL REFERENCES tenants(id),
    organization_id          BLOB NOT NULL REFERENCES organizations(id),
    plan_id                  BLOB NOT NULL REFERENCES fulfillment_plans(id),
    line_no                  INTEGER NOT NULL CHECK (line_no > 0),
    sales_order_line_id      BLOB NOT NULL REFERENCES sales_order_lines(id),
    reservation_id           BLOB NOT NULL REFERENCES stock_reservations(id),
    sku_id                   BLOB NOT NULL REFERENCES product_skus(id),
    warehouse_id             BLOB NOT NULL REFERENCES warehouses(id),
    reel_id                  BLOB NULL REFERENCES cable_reels(id),
    lot_code                 TEXT NULL,
    location_code            TEXT NULL,
    sku_code_snapshot       TEXT NOT NULL,
    unit_code                TEXT NOT NULL,
    planned_qty_e6           INTEGER NOT NULL CHECK (planned_qty_e6 > 0),
    tolerance_e6             INTEGER NOT NULL DEFAULT 0 CHECK (tolerance_e6 >= 0),
    version                  INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, plan_id, line_no),
    UNIQUE (tenant_id, reservation_id)
);
CREATE INDEX idx_fulfillment_plan_lines_order
    ON fulfillment_plan_lines (tenant_id, sales_order_line_id);

CREATE TABLE picking_tasks (
    id                       BLOB PRIMARY KEY,
    tenant_id                BLOB NOT NULL REFERENCES tenants(id),
    organization_id          BLOB NOT NULL REFERENCES organizations(id),
    plan_id                  BLOB NOT NULL REFERENCES fulfillment_plans(id),
    plan_line_id             BLOB NOT NULL REFERENCES fulfillment_plan_lines(id),
    status                   TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending','picking','picked','review_pending','approved','posted')),
    assigned_to              BLOB NOT NULL,
    picked_by                BLOB NULL,
    actual_qty_e6            INTEGER NULL CHECK (actual_qty_e6 > 0),
    carrier                  TEXT NULL,
    tracking_no              TEXT NULL,
    review_snapshot_id       BLOB NULL REFERENCES fulfillment_review_snapshots(id),
    reviewed_by              BLOB NULL,
    reviewed_at              TEXT NULL,
    review_rejection_reason  TEXT NULL,
    created_at               TEXT NOT NULL,
    started_at               TEXT NULL,
    picked_at                TEXT NULL,
    posted_at                TEXT NULL,
    version                  INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, plan_line_id),
    CHECK (reviewed_by IS NULL OR picked_by IS NULL OR reviewed_by <> picked_by),
    CHECK (status <> 'posted' OR posted_at IS NOT NULL)
);
CREATE INDEX idx_picking_tasks_plan ON picking_tasks (tenant_id, plan_id, id);

CREATE TABLE fulfillment_review_snapshots (
    id                       BLOB PRIMARY KEY,
    tenant_id                BLOB NOT NULL REFERENCES tenants(id),
    organization_id          BLOB NOT NULL REFERENCES organizations(id),
    plan_id                  BLOB NOT NULL REFERENCES fulfillment_plans(id),
    plan_line_id             BLOB NOT NULL REFERENCES fulfillment_plan_lines(id),
    task_id                  BLOB NOT NULL REFERENCES picking_tasks(id),
    revision                 INTEGER NOT NULL CHECK (revision >= 1),
    status                   TEXT NOT NULL
        CHECK (status IN ('pending','approved','rejected','invalidated')),
    plan_version             INTEGER NOT NULL CHECK (plan_version >= 1),
    plan_line_version        INTEGER NOT NULL CHECK (plan_line_version >= 1),
    task_version             INTEGER NOT NULL CHECK (task_version >= 1),
    actual_qty_e6            INTEGER NOT NULL CHECK (actual_qty_e6 > 0),
    sales_order_id           BLOB NOT NULL REFERENCES sales_orders(id),
    sales_order_line_id      BLOB NOT NULL REFERENCES sales_order_lines(id),
    customer_id              BLOB NOT NULL REFERENCES business_partners(id),
    document_no              TEXT NOT NULL,
    warehouse_id             BLOB NOT NULL REFERENCES warehouses(id),
    sku_id                   BLOB NOT NULL REFERENCES product_skus(id),
    reel_id                  BLOB NULL REFERENCES cable_reels(id),
    lot_code                 TEXT NULL,
    location_code            TEXT NULL,
    planned_qty_e6           INTEGER NOT NULL CHECK (planned_qty_e6 > 0),
    tolerance_e6             INTEGER NOT NULL CHECK (tolerance_e6 >= 0),
    picked_by                BLOB NULL,
    carrier                  TEXT NULL,
    tracking_no              TEXT NULL,
    captured_at              TEXT NOT NULL,
    reviewed_by              BLOB NULL,
    reviewed_at              TEXT NULL,
    invalidated_at           TEXT NULL,
    invalidation_reason      TEXT NULL,
    UNIQUE (tenant_id, task_id, revision),
    CHECK (reviewed_by IS NULL OR picked_by IS NULL OR reviewed_by <> picked_by),
    CHECK (
        (status = 'pending' AND reviewed_at IS NULL)
        OR status = 'invalidated'
        OR (status IN ('approved','rejected') AND reviewed_by IS NOT NULL AND reviewed_at IS NOT NULL)
    )
);
CREATE INDEX idx_fulfillment_review_history
    ON fulfillment_review_snapshots (tenant_id, plan_id, task_id, revision);

CREATE TABLE pick_scan_events (
    id                       BLOB PRIMARY KEY,
    tenant_id                BLOB NOT NULL REFERENCES tenants(id),
    task_id                  BLOB NOT NULL REFERENCES picking_tasks(id),
    scan_key                 TEXT NOT NULL CHECK (length(trim(scan_key)) > 0 AND length(scan_key) <= 200),
    content_json             TEXT NOT NULL CHECK (json_valid(content_json)),
    scanned_by               BLOB NOT NULL,
    scanned_at               TEXT NOT NULL,
    result                   TEXT NOT NULL CHECK (result IN ('matched','mismatch')),
    mismatch                 TEXT NULL
        CHECK (mismatch IN ('wrong_sku','wrong_warehouse','wrong_reel','wrong_location','quantity_mismatch')),
    UNIQUE (tenant_id, scan_key),
    CHECK ((result = 'matched' AND mismatch IS NULL) OR (result = 'mismatch' AND mismatch IS NOT NULL))
);
CREATE INDEX idx_pick_scan_events_task ON pick_scan_events (tenant_id, task_id, scanned_at, id);

CREATE TABLE fulfillment_delivery_lines (
    id                       BLOB PRIMARY KEY,
    tenant_id                BLOB NOT NULL REFERENCES tenants(id),
    organization_id          BLOB NOT NULL REFERENCES organizations(id),
    plan_id                  BLOB NOT NULL REFERENCES fulfillment_plans(id),
    plan_line_id             BLOB NOT NULL REFERENCES fulfillment_plan_lines(id),
    task_id                  BLOB NOT NULL REFERENCES picking_tasks(id),
    sales_order_id           BLOB NOT NULL REFERENCES sales_orders(id),
    sales_order_line_id      BLOB NOT NULL REFERENCES sales_order_lines(id),
    sales_delivery_id        BLOB NOT NULL REFERENCES sales_deliveries(id),
    sales_delivery_line_id   BLOB NOT NULL REFERENCES sales_delivery_lines(id),
    line_no                  INTEGER NOT NULL CHECK (line_no > 0),
    sku_id                   BLOB NOT NULL REFERENCES product_skus(id),
    warehouse_id             BLOB NOT NULL REFERENCES warehouses(id),
    reel_id                  BLOB NULL REFERENCES cable_reels(id),
    lot_code                 TEXT NULL,
    unit_code                TEXT NOT NULL,
    delivered_qty_e6         INTEGER NOT NULL CHECK (delivered_qty_e6 > 0),
    posted_at                TEXT NOT NULL,
    version                  INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, plan_line_id),
    UNIQUE (tenant_id, task_id),
    UNIQUE (sales_delivery_line_id)
);
CREATE INDEX idx_fulfillment_delivery_order
    ON fulfillment_delivery_lines (tenant_id, sales_order_id, line_no);

CREATE TRIGGER pick_scan_events_no_update
BEFORE UPDATE ON pick_scan_events
BEGIN SELECT RAISE(ABORT, 'pick scan events are append-only'); END;
CREATE TRIGGER pick_scan_events_no_delete
BEFORE DELETE ON pick_scan_events
BEGIN SELECT RAISE(ABORT, 'pick scan events are append-only'); END;

CREATE TRIGGER fulfillment_review_snapshots_no_delete
BEFORE DELETE ON fulfillment_review_snapshots
BEGIN SELECT RAISE(ABORT, 'review snapshots are append-only history'); END;

CREATE TRIGGER fulfillment_review_snapshots_content_immutable
BEFORE UPDATE OF id, tenant_id, organization_id, plan_id, plan_line_id, task_id, revision,
    plan_version, plan_line_version, task_version, actual_qty_e6, sales_order_id,
    sales_order_line_id, customer_id, document_no, warehouse_id, sku_id, reel_id, lot_code,
    location_code, planned_qty_e6, tolerance_e6, picked_by, carrier, tracking_no, captured_at
ON fulfillment_review_snapshots
BEGIN SELECT RAISE(ABORT, 'review snapshot content is immutable'); END;

CREATE TRIGGER fulfillment_delivery_lines_no_update
BEFORE UPDATE ON fulfillment_delivery_lines
BEGIN SELECT RAISE(ABORT, 'fulfillment delivery lines are append-only'); END;
CREATE TRIGGER fulfillment_delivery_lines_no_delete
BEFORE DELETE ON fulfillment_delivery_lines
BEGIN SELECT RAISE(ABORT, 'fulfillment delivery lines are append-only'); END;
