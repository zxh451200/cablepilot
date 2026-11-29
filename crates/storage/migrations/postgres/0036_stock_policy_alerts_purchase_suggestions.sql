-- #57 SKU 库存阈值、仓库补货策略、告警 episode、采购建议与申请草稿。
-- 旧 SKU 的最低/安全库存默认 0；不自动为历史仓库 + SKU 启用补货策略或生成告警。

ALTER TABLE product_skus ADD COLUMN min_stock NUMERIC(24,9) NOT NULL DEFAULT 0 CHECK (min_stock >= 0);
ALTER TABLE product_skus ADD COLUMN safety_stock NUMERIC(24,9) NOT NULL DEFAULT 0 CHECK (safety_stock >= 0);
ALTER TABLE product_skus ADD CONSTRAINT product_skus_tenant_id_unique UNIQUE (tenant_id, id);

CREATE TABLE warehouse_stock_policies (
    id                 UUID PRIMARY KEY,
    tenant_id          UUID NOT NULL REFERENCES tenants(id),
    organization_id    UUID NOT NULL,
    warehouse_id       UUID NOT NULL,
    sku_id             UUID NOT NULL,
    target_stock       NUMERIC(24,9) NOT NULL CHECK (target_stock >= 0),
    min_order_qty      NUMERIC(24,9) NOT NULL CHECK (min_order_qty >= 0),
    order_multiple     NUMERIC(24,9) NOT NULL CHECK (order_multiple > 0),
    lead_time_days     INTEGER NOT NULL DEFAULT 0 CHECK (lead_time_days >= 0),
    enabled            BOOLEAN NOT NULL DEFAULT FALSE,
    version            BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_at         TIMESTAMPTZ NOT NULL,
    updated_at         TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, organization_id, id),
    UNIQUE (tenant_id, organization_id, warehouse_id, sku_id),
    CHECK (updated_at >= created_at),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id)
        REFERENCES warehouses(tenant_id, organization_id, id),
    FOREIGN KEY (tenant_id, sku_id) REFERENCES product_skus(tenant_id, id)
);
CREATE INDEX idx_stock_policies_scope ON warehouse_stock_policies(tenant_id, organization_id, enabled, warehouse_id, sku_id);

CREATE TABLE stock_alert_episodes (
    id                       UUID PRIMARY KEY,
    tenant_id                UUID NOT NULL,
    organization_id          UUID NOT NULL,
    warehouse_id             UUID NOT NULL,
    sku_id                   UUID NOT NULL,
    alert_type               VARCHAR(24) NOT NULL CHECK (alert_type = 'safety_stock'),
    status                   VARCHAR(20) NOT NULL CHECK (status IN ('open','acknowledged','resolved')),
    episode_no               BIGINT NOT NULL CHECK (episode_no > 0),
    policy_version           BIGINT NOT NULL CHECK (policy_version > 0),
    threshold_stock          NUMERIC(24,9) NOT NULL CHECK (threshold_stock >= 0),
    first_detected_at        TIMESTAMPTZ NOT NULL,
    last_detected_at         TIMESTAMPTZ NOT NULL,
    resolved_at              TIMESTAMPTZ NULL,
    inventory_snapshot_json  JSONB NOT NULL,
    acknowledged_at          TIMESTAMPTZ NULL,
    acknowledged_by          UUID NULL,
    created_at               TIMESTAMPTZ NOT NULL,
    updated_at               TIMESTAMPTZ NOT NULL,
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
    id                        UUID PRIMARY KEY,
    tenant_id                 UUID NOT NULL,
    organization_id           UUID NOT NULL,
    warehouse_id              UUID NOT NULL,
    sku_id                    UUID NOT NULL,
    policy_version            BIGINT NOT NULL CHECK (policy_version > 0),
    assessment_json           JSONB NOT NULL,
    inventory_snapshot_json   JSONB NOT NULL,
    status                    VARCHAR(20) NOT NULL CHECK (status IN ('open','converted','dismissed')),
    draft_id                  UUID NULL,
    generated_at              TIMESTAMPTZ NOT NULL,
    updated_at                TIMESTAMPTZ NOT NULL,
    version                   BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, organization_id, id),
    UNIQUE (tenant_id, organization_id, warehouse_id, sku_id, id),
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
    id                    UUID PRIMARY KEY,
    tenant_id             UUID NOT NULL,
    organization_id       UUID NOT NULL,
    document_no           VARCHAR(128) NOT NULL CHECK (document_no = btrim(document_no) AND length(document_no) > 0),
    source_suggestion_id  UUID NOT NULL,
    line_no               INTEGER NOT NULL DEFAULT 1 CHECK (line_no = 1),
    warehouse_id          UUID NOT NULL,
    sku_id                UUID NOT NULL,
    quantity              NUMERIC(24,9) NOT NULL CHECK (quantity > 0),
    unit                  VARCHAR(24) NOT NULL CHECK (unit = btrim(unit) AND length(unit) > 0),
    supplier_id           UUID NULL REFERENCES business_partners(id),
    need_by_date          TEXT NULL,
    note                  TEXT NULL,
    status                VARCHAR(20) NOT NULL DEFAULT 'draft' CHECK (status IN ('draft','cancelled')),
    created_at            TIMESTAMPTZ NOT NULL,
    updated_at            TIMESTAMPTZ NOT NULL,
    version               BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, organization_id, id),
    UNIQUE (tenant_id, organization_id, warehouse_id, sku_id, id),
    UNIQUE (tenant_id, organization_id, document_no),
    UNIQUE (tenant_id, organization_id, source_suggestion_id),
    CHECK (updated_at >= created_at),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id, sku_id, source_suggestion_id)
        REFERENCES purchase_suggestions(tenant_id, organization_id, warehouse_id, sku_id, id),
    FOREIGN KEY (tenant_id, organization_id, warehouse_id)
        REFERENCES warehouses(tenant_id, organization_id, id),
    FOREIGN KEY (tenant_id, sku_id) REFERENCES product_skus(tenant_id, id)
);
CREATE INDEX idx_purchase_request_drafts_scope ON purchase_request_drafts(tenant_id, organization_id, status, created_at DESC, id DESC);

ALTER TABLE purchase_suggestions ADD CONSTRAINT purchase_suggestions_draft_scope
    FOREIGN KEY (tenant_id, organization_id, warehouse_id, sku_id, draft_id)
    REFERENCES purchase_request_drafts(tenant_id, organization_id, warehouse_id, sku_id, id);
