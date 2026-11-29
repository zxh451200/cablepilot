-- SKU 维护闭环：逻辑启停、可选规格和乐观锁版本。
-- 旧数据通过列默认值回填为活跃、版本 1、无规格；不删除或改写业务引用。

ALTER TABLE product_skus ADD COLUMN specification TEXT NULL;
ALTER TABLE product_skus ADD COLUMN status VARCHAR(16) NOT NULL DEFAULT 'active'
    CHECK (status IN ('active', 'inactive'));
ALTER TABLE product_skus ADD COLUMN version BIGINT NOT NULL DEFAULT 1
    CHECK (version > 0);

UPDATE product_skus
SET version = 1, status = 'active', specification = NULL;
