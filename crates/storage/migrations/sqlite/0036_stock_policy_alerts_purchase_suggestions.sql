-- #57 SKU 库存阈值、仓库补货策略、告警 episode、采购建议与申请草稿。
-- 旧 SKU 的最低/安全库存默认 0；不自动为历史仓库 + SKU 启用补货策略或生成告警。

ALTER TABLE product_skus ADD COLUMN min_stock_e6 INTEGER NOT NULL DEFAULT 0 CHECK (min_stock_e6 >= 0);
ALTER TABLE product_skus ADD COLUMN safety_stock_e6 INTEGER NOT NULL DEFAULT 0 CHECK (safety_stock_e6 >= 0);
CREATE UNIQUE INDEX product_skus_tenant_id ON product_skus(tenant_id, id);

CREATE TABLE warehouse_stock_policies (
    id                 BLOB PRIMARY KEY,
    tenant_id          BLOB NOT NULL REFERENCES tenants(id),
    organization_id    BLOB NOT NULL,
    warehouse_id       BLOB NOT NULL,
    sku_id             BLOB NOT NULL,
    target_stock_e6    INTEGER NOT NULL CHECK (target_stock_e6 >= 0),
    min_order_qty_e6   INTEGER NOT NULL CHECK (min_order_qty_e6 >= 0),
    order_multiple_e6  INTEGER NOT NULL CHECK (order_multiple_e6 > 0),
    lead_time_days     INTEGER NOT NULL DEFAULT 0 CHECK (lead_time_days >= 0),
    enabled            INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0,1)),
    version            INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_at         TEXT NOT NULL,
    updated_at         TEXT NOT NULL,
    UNIQUE (tenant_id, organization_id, id),
    UNIQUE (tenant_id, organization_id, warehouse_id, sku_id),
    CHECK (updated_at >= created_at),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id)
        REFERENCES warehouses(tenant_id, organization_id, id),
    FOREIGN KEY (tenant_id, sku_id) REFERENCES product_skus(tenant_id, id)
);
CREATE INDEX idx_stock_policies_scope ON warehouse_stock_policies(tenant_id, organization_id, enabled, warehouse_id, sku_id);

CREATE TABLE stock_alert_episodes (
    id                       BLOB PRIMARY KEY,
    tenant_id                BLOB NOT NULL,
    organization_id          BLOB NOT NULL,
    warehouse_id             BLOB NOT NULL,
    sku_id                   BLOB NOT NULL,
    alert_type               TEXT NOT NULL CHECK (alert_type = 'safety_stock'),
    status                   TEXT NOT NULL CHECK (status IN ('open','acknowledged','resolved')),
    episode_no               INTEGER NOT NULL CHECK (episode_no > 0),
    policy_version           INTEGER NOT NULL CHECK (policy_version > 0),
    threshold_stock_e6       INTEGER NOT NULL CHECK (threshold_stock_e6 >= 0),
    first_detected_at        TEXT NOT NULL,
    last_detected_at         TEXT NOT NULL,
    resolved_at              TEXT NULL,
    inventory_snapshot_json  TEXT NOT NULL CHECK (json_valid(inventory_snapshot_json)),
    acknowledged_at          TEXT NULL,
    acknowledged_by          BLOB NULL,
    created_at               TEXT NOT NULL,
    updated_at               TEXT NOT NULL,
    UNIQUE (tenant_id, organization_id, id),
    UNIQUE (tenant_id, organization_id, warehouse_id, sku_id, alert_type, episode_no),
    CHECK (last_detected_at >= first_detected_at),
    CHECK (updated_at >= created_at),
    CHECK ((status = 'resolved' AND resolved_at IS NOT NULL AND resolved_at >= last_detected_at)
        OR (status IN ('open','acknowledged') AND resolved_at IS NULL)),
    CHECK ((status = 'open' AND acknowledged_at IS NULL AND acknowledged_by IS NULL)
        OR (status = 'acknowledged' AND acknowledged_at IS NOT NULL AND acknowledged_by IS NOT NULL AND acknowledged_at >= first_detected_at)
        OR (status = 'resolved' AND ((acknowledged_at IS NULL AND acknowledged_by IS NULL)
            OR (acknowledged_at IS NOT NULL AND acknowledged_by IS NOT NULL AND acknowledged_at >= first_detected_at)))),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id, sku_id)
        REFERENCES warehouse_stock_policies(tenant_id, organization_id, warehouse_id, sku_id)
);
CREATE INDEX idx_stock_alerts_active ON stock_alert_episodes(tenant_id, organization_id, status, warehouse_id, sku_id, episode_no DESC);
CREATE INDEX idx_stock_alerts_latest ON stock_alert_episodes(tenant_id, organization_id, warehouse_id, sku_id, alert_type, episode_no DESC);

CREATE TABLE purchase_suggestions (
    id                        BLOB PRIMARY KEY,
    tenant_id                 BLOB NOT NULL,
    organization_id           BLOB NOT NULL,
    warehouse_id              BLOB NOT NULL,
    sku_id                    BLOB NOT NULL,
    policy_version            INTEGER NOT NULL CHECK (policy_version > 0),
    assessment_json           TEXT NOT NULL CHECK (json_valid(assessment_json)),
    inventory_snapshot_json   TEXT NOT NULL CHECK (json_valid(inventory_snapshot_json)),
    status                    TEXT NOT NULL CHECK (status IN ('open','converted','dismissed')),
    draft_id                  BLOB NULL,
    generated_at              TEXT NOT NULL,
    updated_at                TEXT NOT NULL,
    version                   INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, organization_id, id),
    UNIQUE (tenant_id, organization_id, draft_id),
    CHECK (updated_at >= generated_at),
    CHECK ((status = 'converted' AND draft_id IS NOT NULL)
        OR (status IN ('open','dismissed') AND draft_id IS NULL)),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id, sku_id)
        REFERENCES warehouse_stock_policies(tenant_id, organization_id, warehouse_id, sku_id)
);
CREATE INDEX idx_purchase_suggestions_scope ON purchase_suggestions(tenant_id, organization_id, status, warehouse_id, sku_id, generated_at DESC, id DESC);
CREATE INDEX idx_purchase_suggestions_latest ON purchase_suggestions(tenant_id, organization_id, warehouse_id, sku_id, generated_at DESC, id DESC);

CREATE TABLE purchase_request_drafts (
    id                    BLOB PRIMARY KEY,
    tenant_id             BLOB NOT NULL,
    organization_id       BLOB NOT NULL,
    document_no           TEXT NOT NULL CHECK (document_no = trim(document_no) AND length(document_no) > 0 AND length(document_no) <= 128),
    source_suggestion_id  BLOB NOT NULL,
    line_no               INTEGER NOT NULL DEFAULT 1 CHECK (line_no = 1),
    warehouse_id          BLOB NOT NULL,
    sku_id                BLOB NOT NULL,
    quantity_e6           INTEGER NOT NULL CHECK (quantity_e6 > 0),
    unit                  TEXT NOT NULL CHECK (unit = trim(unit) AND length(unit) > 0 AND length(unit) <= 24),
    supplier_id           BLOB NULL REFERENCES business_partners(id),
    need_by_date          TEXT NULL,
    note                  TEXT NULL,
    status                TEXT NOT NULL DEFAULT 'draft' CHECK (status IN ('draft','cancelled')),
    created_at            TEXT NOT NULL,
    updated_at            TEXT NOT NULL,
    version               INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, organization_id, id),
    UNIQUE (tenant_id, organization_id, document_no),
    UNIQUE (tenant_id, organization_id, source_suggestion_id),
    CHECK (updated_at >= created_at),
    FOREIGN KEY (tenant_id, organization_id, source_suggestion_id)
        REFERENCES purchase_suggestions(tenant_id, organization_id, id),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id)
        REFERENCES warehouses(tenant_id, organization_id, id),
    FOREIGN KEY (tenant_id, sku_id) REFERENCES product_skus(tenant_id, id)
);
CREATE INDEX idx_purchase_request_drafts_scope ON purchase_request_drafts(tenant_id, organization_id, status, created_at DESC, id DESC);

-- SQLite 不能在 ALTER TABLE 中补声明循环外键，用触发器保证双向关联和维度一致。
CREATE TRIGGER purchase_request_drafts_source_scope_insert BEFORE INSERT ON purchase_request_drafts
WHEN NOT EXISTS (
    SELECT 1 FROM purchase_suggestions suggestion
    WHERE suggestion.id = NEW.source_suggestion_id
      AND suggestion.tenant_id = NEW.tenant_id
      AND suggestion.organization_id = NEW.organization_id
      AND suggestion.warehouse_id = NEW.warehouse_id
      AND suggestion.sku_id = NEW.sku_id
      AND suggestion.status = 'open'
      AND suggestion.draft_id IS NULL
)
BEGIN SELECT RAISE(ABORT, 'purchase request draft source must be an open suggestion in the same dimension'); END;
CREATE TRIGGER purchase_request_drafts_source_scope_update BEFORE UPDATE ON purchase_request_drafts
WHEN NOT EXISTS (
    SELECT 1 FROM purchase_suggestions suggestion
    WHERE suggestion.id = NEW.source_suggestion_id
      AND suggestion.tenant_id = NEW.tenant_id
      AND suggestion.organization_id = NEW.organization_id
      AND suggestion.warehouse_id = NEW.warehouse_id
      AND suggestion.sku_id = NEW.sku_id
)
BEGIN SELECT RAISE(ABORT, 'purchase request draft source dimension changed'); END;
CREATE TRIGGER purchase_suggestions_draft_scope_insert BEFORE INSERT ON purchase_suggestions
WHEN NEW.draft_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM purchase_request_drafts draft
    WHERE draft.id = NEW.draft_id
      AND draft.tenant_id = NEW.tenant_id
      AND draft.organization_id = NEW.organization_id
      AND draft.warehouse_id = NEW.warehouse_id
      AND draft.sku_id = NEW.sku_id
      AND draft.source_suggestion_id = NEW.id
)
BEGIN SELECT RAISE(ABORT, 'suggestion draft association is out of scope'); END;
CREATE TRIGGER purchase_suggestions_draft_scope_update BEFORE UPDATE ON purchase_suggestions
WHEN NEW.draft_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM purchase_request_drafts draft
    WHERE draft.id = NEW.draft_id
      AND draft.tenant_id = NEW.tenant_id
      AND draft.organization_id = NEW.organization_id
      AND draft.warehouse_id = NEW.warehouse_id
      AND draft.sku_id = NEW.sku_id
      AND draft.source_suggestion_id = NEW.id
)
BEGIN SELECT RAISE(ABORT, 'suggestion draft association is out of scope'); END;
