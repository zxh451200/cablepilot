-- 手机设备配对与商品条码目录。
ALTER TABLE user_sessions ADD COLUMN session_kind VARCHAR(20) NOT NULL DEFAULT 'desktop';
ALTER TABLE user_sessions ADD COLUMN device_name VARCHAR(120) NULL;
CREATE TABLE IF NOT EXISTS product_barcodes (
    tenant_id UUID NOT NULL,
    sku_id    UUID NOT NULL REFERENCES product_skus(id),
    barcode   VARCHAR(120) NOT NULL,
    PRIMARY KEY (tenant_id, barcode)
);

CREATE TABLE IF NOT EXISTS mobile_pairings (
    id         UUID PRIMARY KEY,
    tenant_id  UUID NOT NULL REFERENCES tenants(id),
    user_id    UUID NOT NULL REFERENCES user_accounts(id),
    code_hash  CHAR(64) NOT NULL UNIQUE,
    created_at TIMESTAMPTZ NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_mobile_pairings_expiry ON mobile_pairings (expires_at);
