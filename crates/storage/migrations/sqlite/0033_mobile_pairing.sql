-- 手机设备配对与商品条码目录。
ALTER TABLE user_sessions ADD COLUMN session_kind TEXT NOT NULL DEFAULT 'desktop';
ALTER TABLE user_sessions ADD COLUMN device_name TEXT NULL;
CREATE TABLE product_barcodes (
    tenant_id BLOB NOT NULL,
    sku_id    BLOB NOT NULL,
    barcode   TEXT NOT NULL,
    PRIMARY KEY (tenant_id, barcode),
    FOREIGN KEY (sku_id) REFERENCES product_skus(id)
);

CREATE TABLE mobile_pairings (
    id         BLOB PRIMARY KEY,
    tenant_id  BLOB NOT NULL REFERENCES tenants(id),
    user_id    BLOB NOT NULL REFERENCES user_accounts(id),
    code_hash  TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);
CREATE INDEX idx_mobile_pairings_expiry ON mobile_pairings (expires_at);
