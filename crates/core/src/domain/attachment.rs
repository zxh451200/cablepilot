//! 附件元数据、对象键和上传校验。
//!
//! 业务来源使用封闭枚举，不建立无法由数据库执行的多态外键。来源存在性由
//! AttachmentService 通过租户/组织限定的专用 Repository 查询验证。

use crate::domain::identity::permission;
use crate::domain::ids::{new_id, OrganizationId, TenantId, UserId};
use crate::domain::DomainError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

/// 单个附件上限（25 MiB）。HTTP 层仍应另行限制请求体，避免大文件进入内存。
pub const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

/// 明确支持附件关联的业务来源；新增类型必须同时补 Repository 存在性查询。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentSourceType {
    ProductSku,
    BusinessPartner,
    SalesQuote,
    SalesOrder,
    PurchaseOrder,
    GoodsReceipt,
    SalesDelivery,
    QualityInspection,
}

impl AttachmentSourceType {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::ProductSku => "product_sku",
            Self::BusinessPartner => "business_partner",
            Self::SalesQuote => "sales_quote",
            Self::SalesOrder => "sales_order",
            Self::PurchaseOrder => "purchase_order",
            Self::GoodsReceipt => "goods_receipt",
            Self::SalesDelivery => "sales_delivery",
            Self::QualityInspection => "quality_inspection",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "product_sku" => Some(Self::ProductSku),
            "business_partner" => Some(Self::BusinessPartner),
            "sales_quote" => Some(Self::SalesQuote),
            "sales_order" => Some(Self::SalesOrder),
            "purchase_order" => Some(Self::PurchaseOrder),
            "goods_receipt" => Some(Self::GoodsReceipt),
            "sales_delivery" => Some(Self::SalesDelivery),
            "quality_inspection" => Some(Self::QualityInspection),
            _ => None,
        }
    }

    /// 下载必须持有来源业务的读取权限；上传使用对应的管理/操作权限。
    pub fn read_permission(self) -> &'static str {
        match self {
            Self::ProductSku => permission::SKU_MANAGE,
            Self::BusinessPartner => permission::PARTNER_MANAGE,
            Self::SalesQuote | Self::SalesOrder => permission::SALES_MANAGE,
            Self::PurchaseOrder => permission::PURCHASE_MANAGE,
            Self::GoodsReceipt => permission::INVENTORY_RECEIVE,
            Self::SalesDelivery => permission::INVENTORY_ISSUE,
            Self::QualityInspection => permission::INVENTORY_VIEW,
        }
    }

    pub fn write_permission(self) -> &'static str {
        match self {
            Self::ProductSku => permission::SKU_MANAGE,
            Self::BusinessPartner => permission::PARTNER_MANAGE,
            Self::SalesQuote | Self::SalesOrder => permission::SALES_MANAGE,
            Self::PurchaseOrder => permission::PURCHASE_MANAGE,
            Self::GoodsReceipt => permission::INVENTORY_RECEIVE,
            Self::SalesDelivery => permission::INVENTORY_ISSUE,
            Self::QualityInspection => permission::INVENTORY_ADJUST,
        }
    }
}

/// 附件的可见范围。Private 仅上传人；Organization 限同组织；Tenant 限同租户。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentVisibility {
    Private,
    Organization,
    Tenant,
}

impl AttachmentVisibility {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Organization => "organization",
            Self::Tenant => "tenant",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "private" => Some(Self::Private),
            "organization" => Some(Self::Organization),
            "tenant" => Some(Self::Tenant),
            _ => None,
        }
    }
}

/// ACL 元数据。读取权限由来源类型推导，调用方不能自行提升权限。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentAcl {
    pub visibility: AttachmentVisibility,
    pub read_permission: String,
}

impl AttachmentAcl {
    pub fn for_source(source: AttachmentSourceType, visibility: AttachmentVisibility) -> Self {
        Self {
            visibility,
            read_permission: source.read_permission().to_string(),
        }
    }
}

/// 不透明对象键。只能使用服务端生成的 staging/objects 两级格式，禁止用户路径拼接。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AttachmentObjectKey(String);

impl TryFrom<String> for AttachmentObjectKey {
    type Error = DomainError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::from_stored(&value)
    }
}

impl AttachmentObjectKey {
    pub(crate) fn staging() -> Self {
        Self(format!("staging/{}", new_id().simple()))
    }

    pub(crate) fn object() -> Self {
        Self(format!("objects/{}", new_id().simple()))
    }

    /// 存储适配器反序列化使用；仍严格校验服务端键格式。
    pub fn from_stored(value: &str) -> Result<Self, DomainError> {
        let mut parts = value.split('/');
        let kind = parts.next();
        let id = parts.next();
        if parts.next().is_some() {
            return Err(attachment_error("对象键格式不正确"));
        }
        let valid_kind = matches!(kind, Some("staging" | "objects"));
        let valid_id = id.is_some_and(|id| {
            Uuid::parse_str(id).is_ok_and(|parsed| parsed.simple().to_string() == id)
        });
        if !valid_kind || !valid_id {
            return Err(attachment_error("对象键格式不正确"));
        }
        Ok(Self(value.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_staging(&self) -> bool {
        self.0.starts_with("staging/")
    }

    pub fn is_object(&self) -> bool {
        self.0.starts_with("objects/")
    }
}

impl From<AttachmentObjectKey> for String {
    fn from(value: AttachmentObjectKey) -> Self {
        value.0
    }
}

/// 不可变附件元数据。没有更新/删除入口；数据库迁移另外禁止物理删除。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub source_type: AttachmentSourceType,
    pub source_id: Uuid,
    pub original_name: String,
    pub object_key: AttachmentObjectKey,
    pub sha256: String,
    pub size_bytes: u64,
    pub mime_type: String,
    pub acl: AttachmentAcl,
    pub created_by: UserId,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

impl Attachment {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tenant_id: TenantId,
        organization_id: OrganizationId,
        source_type: AttachmentSourceType,
        source_id: Uuid,
        file: ValidatedAttachmentFile,
        object_key: AttachmentObjectKey,
        visibility: AttachmentVisibility,
        created_by: UserId,
        created_at: OffsetDateTime,
    ) -> Self {
        Self {
            id: new_id(),
            tenant_id,
            organization_id,
            source_type,
            source_id,
            original_name: file.original_name,
            object_key,
            sha256: file.sha256,
            size_bytes: file.size_bytes,
            mime_type: file.mime_type,
            acl: AttachmentAcl::for_source(source_type, visibility),
            created_by,
            created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedAttachmentFile {
    pub(crate) original_name: String,
    pub(crate) sha256: String,
    pub(crate) size_bytes: u64,
    pub(crate) mime_type: String,
}

/// 在接触对象存储前校验文件名、扩展名、声明 MIME、大小和文件头。
pub fn validate_attachment_file(
    original_name: &str,
    declared_mime: &str,
    bytes: &[u8],
) -> Result<ValidatedAttachmentFile, DomainError> {
    validate_original_name(original_name)?;
    if bytes.is_empty() {
        return Err(attachment_error("附件不能为空"));
    }
    if bytes.len() as u64 > MAX_ATTACHMENT_BYTES {
        return Err(attachment_error(format!(
            "附件超过 {MAX_ATTACHMENT_BYTES} 字节上限"
        )));
    }
    let extension = original_name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .ok_or_else(|| attachment_error("附件必须有受支持的扩展名"))?;
    let mime_type = match extension.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "csv" => "text/csv",
        "txt" => "text/plain",
        _ => return Err(attachment_error("附件扩展名不在允许列表")),
    };
    if !declared_mime.eq_ignore_ascii_case(mime_type) {
        return Err(attachment_error("扩展名与声明的 MIME 类型不匹配"));
    }
    verify_magic(mime_type, bytes)?;
    Ok(ValidatedAttachmentFile {
        original_name: original_name.to_string(),
        sha256: hex::encode(Sha256::digest(bytes)),
        size_bytes: bytes.len() as u64,
        mime_type: mime_type.to_string(),
    })
}

fn validate_original_name(name: &str) -> Result<(), DomainError> {
    if name.is_empty()
        || name.len() > 255
        || name.trim() != name
        || name == "."
        || name == ".."
        || name.starts_with('.')
        || name.ends_with('.')
    {
        return Err(attachment_error("附件原文件名不正确"));
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '"' | '<' | '>' | '|' | '?'))
    {
        return Err(attachment_error("附件原文件名包含路径或控制字符"));
    }
    Ok(())
}

fn verify_magic(mime: &str, bytes: &[u8]) -> Result<(), DomainError> {
    let valid = match mime {
        "application/pdf" => bytes.starts_with(b"%PDF-"),
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "image/webp" => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => {
            bytes.starts_with(b"PK\x03\x04")
                && contains(bytes, b"[Content_Types].xml")
                && contains(bytes, b"xl/workbook.xml")
        }
        "text/csv" | "text/plain" => std::str::from_utf8(bytes).is_ok_and(|text| {
            !text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
        }),
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(attachment_error("附件内容与 MIME/文件头不匹配"))
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|part| part == needle)
}

fn attachment_error(message: impl Into<String>) -> DomainError {
    DomainError::AttachmentValidation(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_name_mime_size_and_magic() {
        let png = b"\x89PNG\r\n\x1a\nrest";
        let file = validate_attachment_file("photo.png", "image/png", png).unwrap();
        assert_eq!(file.size_bytes, png.len() as u64);
        assert!(validate_attachment_file("../photo.png", "image/png", png).is_err());
        assert!(validate_attachment_file("photo.png\n", "image/png", png).is_err());
        assert!(validate_attachment_file("photo.png", "image/jpeg", png).is_err());
        assert!(validate_attachment_file("photo.png", "image/png", b"not a png").is_err());
        assert!(validate_attachment_file("photo.exe", "image/png", png).is_err());
        let oversized = vec![b' '; (MAX_ATTACHMENT_BYTES + 1) as usize];
        assert!(validate_attachment_file("large.txt", "text/plain", &oversized).is_err());
    }

    #[test]
    fn purchase_order_source_round_trips_with_purchase_permission() {
        let source = AttachmentSourceType::from_code("purchase_order").unwrap();
        assert_eq!(source, AttachmentSourceType::PurchaseOrder);
        assert_eq!(source.as_code(), "purchase_order");
        assert_eq!(source.read_permission(), permission::PURCHASE_MANAGE);
        assert_eq!(source.write_permission(), permission::PURCHASE_MANAGE);
        assert_eq!(
            AttachmentAcl::for_source(source, AttachmentVisibility::Organization).read_permission,
            permission::PURCHASE_MANAGE
        );
    }

    #[test]
    fn object_keys_reject_paths_and_noncanonical_ids() {
        assert!(AttachmentObjectKey::from_stored("objects/../secret").is_err());
        assert!(AttachmentObjectKey::from_stored("objects/../../secret").is_err());
        assert!(AttachmentObjectKey::from_stored(&format!("objects/{}", new_id())).is_err());
        assert!(
            AttachmentObjectKey::from_stored(&format!("objects/{}", new_id().simple())).is_ok()
        );
        let key = AttachmentObjectKey::object();
        assert!(key.is_object());
        assert!(AttachmentObjectKey::from_stored(key.as_str()).is_ok());
    }
}
