//! 基础资料：企业账套、组织、仓库、商品 SKU。

use crate::domain::ids::{new_id, OrganizationId, SkuId, TenantId, WarehouseId};
use crate::domain::DomainError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Company {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Warehouse {
    pub id: WarehouseId,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub code: String,
    pub name: String,
}

/// 商品 SKU。线缆按盘号管理时 `reel_tracked = true`，基本单位固定为米（m）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sku {
    pub id: SkuId,
    pub tenant_id: TenantId,
    pub code: String,
    /// 例如 "YJV 3×120+1×70 0.6/1kV"
    pub name: String,
    pub base_unit_code: String,
    pub reel_tracked: bool,
    /// 可选规格说明；空字符串在写入时规范化为 None。
    #[serde(default)]
    pub specification: Option<String>,
    #[serde(default)]
    pub status: SkuStatus,
    /// SKU 最低库存；与安全库存一样属于商品，不属于仓库策略。
    #[serde(default = "decimal_zero")]
    pub min_stock: Decimal,
    /// SKU 安全库存；available <= safety_stock 触发告警。
    #[serde(default = "decimal_zero")]
    pub safety_stock: Decimal,
    /// 乐观锁版本号。
    #[serde(default = "default_sku_version")]
    pub version: i64,
}

fn decimal_zero() -> Decimal {
    Decimal::ZERO
}

fn default_sku_version() -> i64 {
    1
}

/// SKU 生命周期状态。停用不删除商品，也不影响历史单据和库存读取。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkuStatus {
    #[default]
    Active,
    Inactive,
}

impl SkuStatus {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Inactive => "inactive",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "active" => Some(Self::Active),
            "inactive" => Some(Self::Inactive),
            _ => None,
        }
    }
}

/// SKU 可编辑字段。编码和基本单位不出现在命令中，仓储更新也不会修改它们。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateSkuCommand {
    pub tenant_id: TenantId,
    pub sku_id: SkuId,
    pub name: String,
    pub specification: Option<String>,
    pub reel_tracked: bool,
    pub expected_version: i64,
}

/// SKU 库存阈值独立编辑契约；避免普通资料 PATCH 意外覆盖补货字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateSkuStockCommand {
    pub tenant_id: TenantId,
    pub sku_id: SkuId,
    pub min_stock: Decimal,
    pub safety_stock: Decimal,
    pub expected_version: i64,
}

impl Sku {
    /// 创建活跃 SKU；旧的无规格创建入口使用版本 1 和零库存阈值。
    pub fn new(
        tenant_id: TenantId,
        code: &str,
        name: &str,
        reel_tracked: bool,
    ) -> Result<Self, DomainError> {
        Self::new_with_stock_levels(
            tenant_id,
            code,
            name,
            reel_tracked,
            Decimal::ZERO,
            Decimal::ZERO,
        )
    }

    /// 创建 SKU 并持久化商品级最低/安全库存。
    pub fn new_with_stock_levels(
        tenant_id: TenantId,
        code: &str,
        name: &str,
        reel_tracked: bool,
        min_stock: Decimal,
        safety_stock: Decimal,
    ) -> Result<Self, DomainError> {
        let code = code.trim();
        let name = name.trim();
        if code.is_empty() || name.is_empty() {
            return Err(DomainError::BalanceInvariant(
                "商品编码和名称不能为空".into(),
            ));
        }
        let min_stock = Self::normalize_stock(min_stock, "min_stock")?;
        let safety_stock = Self::normalize_stock(safety_stock, "safety_stock")?;
        Ok(Self {
            id: new_id(),
            tenant_id,
            code: code.to_string(),
            name: name.to_string(),
            base_unit_code: if reel_tracked { "m" } else { "pcs" }.into(),
            reel_tracked,
            specification: None,
            status: SkuStatus::Active,
            min_stock,
            safety_stock,
            version: 1,
        })
    }

    fn normalize_stock(value: Decimal, field: &'static str) -> Result<Decimal, DomainError> {
        if value < Decimal::ZERO {
            return Err(DomainError::Negative { field });
        }
        Ok(value.normalize())
    }

    /// 应用资料编辑并推进版本；租户、编码和基本单位保持不变。
    pub fn apply_update(&mut self, command: &UpdateSkuCommand) -> Result<(), DomainError> {
        if command.tenant_id != self.tenant_id || command.sku_id != self.id {
            return Err(DomainError::BalanceInvariant(
                "商品编辑命令与目标商品不属于同一租户".into(),
            ));
        }
        let name = command.name.trim();
        if name.is_empty() {
            return Err(DomainError::BalanceInvariant("商品名称不能为空".into()));
        }
        if command.expected_version != self.version {
            return Err(DomainError::BalanceInvariant(format!(
                "商品 {} 版本不匹配（期望 {}，当前 {}）",
                self.code, command.expected_version, self.version
            )));
        }
        self.name = name.to_string();
        self.specification = command
            .specification
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        self.reel_tracked = command.reel_tracked;
        self.version += 1;
        Ok(())
    }

    /// 按版本 CAS 更新商品级库存阈值；普通资料和仓库补货参数保持不变。
    pub fn apply_stock_update(
        &mut self,
        command: &UpdateSkuStockCommand,
    ) -> Result<(), DomainError> {
        if command.tenant_id != self.tenant_id || command.sku_id != self.id {
            return Err(DomainError::BalanceInvariant(
                "商品库存阈值命令与目标商品不属于同一租户".into(),
            ));
        }
        if command.expected_version != self.version {
            return Err(DomainError::BalanceInvariant(format!(
                "商品 {} 版本不匹配（期望 {}，当前 {}）",
                self.code, command.expected_version, self.version
            )));
        }
        self.min_stock = Self::normalize_stock(command.min_stock, "min_stock")?;
        self.safety_stock = Self::normalize_stock(command.safety_stock, "safety_stock")?;
        self.version += 1;
        Ok(())
    }

    /// 启停是逻辑状态变更，不执行物理删除；已有业务引用不受影响。
    pub fn set_status(&mut self, status: SkuStatus) {
        self.status = status;
        self.version += 1;
    }

    /// 新建采购、销售、报价、预留和库存业务的统一守卫。
    pub fn ensure_active(&self) -> Result<(), DomainError> {
        if self.status != SkuStatus::Active {
            return Err(DomainError::BalanceInvariant(format!(
                "商品 {} 已停用，不能创建新业务",
                self.code
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_sku_json_uses_lifecycle_defaults() {
        let json = serde_json::json!({
            "id": SkuId::new_v4(),
            "tenant_id": TenantId::new_v4(),
            "code": "LEGACY-SKU",
            "name": "历史商品",
            "base_unit_code": "m",
            "reel_tracked": true,
        });
        let sku: Sku = serde_json::from_value(json).unwrap();
        assert_eq!(sku.version, 1);
        assert_eq!(sku.status, SkuStatus::Active);
        assert_eq!(sku.specification, None);
        assert_eq!(sku.min_stock, Decimal::ZERO);
        assert_eq!(sku.safety_stock, Decimal::ZERO);
    }

    #[test]
    fn sku_owns_stock_thresholds_and_updates_them_with_cas() {
        let mut sku = Sku::new_with_stock_levels(
            TenantId::new_v4(),
            "SKU-STOCK",
            "库存商品",
            false,
            Decimal::from(4),
            Decimal::from(9),
        )
        .unwrap();
        assert_eq!(sku.min_stock, Decimal::from(4));
        assert_eq!(sku.safety_stock, Decimal::from(9));
        let before = sku.clone();
        let stale = UpdateSkuStockCommand {
            tenant_id: sku.tenant_id,
            sku_id: sku.id,
            min_stock: Decimal::from(5),
            safety_stock: Decimal::from(10),
            expected_version: 2,
        };
        assert!(sku.apply_stock_update(&stale).is_err());
        assert_eq!(sku, before);
        let command = UpdateSkuStockCommand {
            expected_version: 1,
            ..stale
        };
        sku.apply_stock_update(&command).unwrap();
        assert_eq!(sku.min_stock, Decimal::from(5));
        assert_eq!(sku.safety_stock, Decimal::from(10));
        assert_eq!(sku.version, 2);
        let negative = UpdateSkuStockCommand {
            safety_stock: Decimal::from(-1),
            ..command
        };
        assert!(sku.apply_stock_update(&negative).is_err());
    }
}
