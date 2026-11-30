//! ID 类型。主键由应用层生成 UUIDv7，不依赖数据库自增（规格 7.2.4 规则 3）。
//!
//! 用类型别名而不是包装类型，读代码时一眼能看出就是 `Uuid`。

use uuid::Uuid;

pub type TenantId = Uuid;
pub type OrganizationId = Uuid;
pub type WarehouseId = Uuid;
pub type SkuId = Uuid;
pub type ReelId = Uuid;
pub type UserId = Uuid;
pub type PartnerId = Uuid;
pub type RoleId = Uuid;
pub type TeamId = Uuid;
pub type DocumentId = Uuid;

/// 生成新的时间有序 ID。
pub fn new_id() -> Uuid {
    Uuid::now_v7()
}
