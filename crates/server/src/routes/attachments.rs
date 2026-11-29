//! 附件 HTTP 边界：严格 JSON base64 上传、来源列表、元数据、下载和哈希核对。
//!
//! 租户、组织、来源权限与 ACL 均由 AttachmentService 强制；本模块不接受客户端
//! 指定租户/组织，也不生成对象路径。已发布附件没有更新或删除接口。

use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::{require_object, require_organization, require_reel_scope};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use cablepilot_core::domain::attachment::{
    Attachment, AttachmentSourceType, AttachmentVisibility, MAX_ATTACHMENT_BYTES,
};
use cablepilot_core::domain::identity::AuthContext;
use cablepilot_core::domain::DomainError;
use cablepilot_core::services::attachment::{AttachmentHashVerification, UploadAttachmentCommand};
use cablepilot_core::AppError;
use serde::Deserialize;
use std::fmt::Write as _;
use uuid::Uuid;

/// base64 会将文件放大约 4/3；JSON 元数据另留 8 KiB。请求体在解码前即受此上限约束。
const JSON_OVERHEAD_BYTES: u64 = 8 * 1024;
const MAX_BASE64_BYTES: u64 = MAX_ATTACHMENT_BYTES.div_ceil(3) * 4;
const MAX_HTTP_BODY_BYTES: u64 = MAX_BASE64_BYTES + JSON_OVERHEAD_BYTES;

#[derive(Deserialize)]
pub struct ListAttachmentsQuery {
    pub source_type: AttachmentSourceType,
    pub source_id: Uuid,
}

#[derive(Deserialize)]
pub struct VerifyHashQuery {
    pub expected_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadRequest {
    source_type: AttachmentSourceType,
    source_id: Uuid,
    original_name: String,
    declared_mime: String,
    visibility: AttachmentVisibility,
    content_base64: String,
}

async fn require_source_scope(
    state: &AppState,
    auth: &AuthContext,
    source_type: AttachmentSourceType,
    source_id: Uuid,
) -> Result<(), ApiError> {
    let organization_id = state.company.organization_id;
    match source_type {
        AttachmentSourceType::ProductSku => {
            let sku = state
                .setup
                .get_sku(state.company.tenant_id, source_id)
                .await?;
            require_object(auth, "sku", organization_id, None, sku.id)?;
        }
        AttachmentSourceType::BusinessPartner => {
            let partner = state
                .partners
                .get_partner(state.company.tenant_id, source_id)
                .await?;
            require_object(auth, "partner", organization_id, None, partner.id)?;
        }
        AttachmentSourceType::SalesQuote => {
            let quote = state
                .sales
                .quote_service()
                .list_quotes(state.company.tenant_id)
                .await?
                .into_iter()
                .map(|(quote, _)| quote)
                .find(|quote| quote.id == source_id)
                .ok_or_else(|| AppError::NotFound(format!("报价单 {source_id}")))?;
            if quote.organization_id != organization_id {
                return Err(AppError::NotFound(format!("报价单 {source_id}")).into());
            }
            require_object(
                auth,
                "sales_quote",
                organization_id,
                Some(quote.warehouse_id),
                quote.id,
            )?;
        }
        AttachmentSourceType::SalesOrder => {
            let order = state
                .sales
                .list_orders(state.company.tenant_id)
                .await?
                .into_iter()
                .map(|(order, _)| order)
                .find(|order| order.id == source_id)
                .ok_or_else(|| AppError::NotFound(format!("销售订单 {source_id}")))?;
            if order.organization_id != organization_id {
                return Err(AppError::NotFound(format!("销售订单 {source_id}")).into());
            }
            require_object(
                auth,
                "sales_order",
                organization_id,
                Some(order.warehouse_id),
                order.id,
            )?;
        }
        AttachmentSourceType::PurchaseOrder => {
            let order = state
                .purchase
                .list_orders(state.company.tenant_id)
                .await?
                .into_iter()
                .map(|(order, _)| order)
                .find(|order| order.id == source_id)
                .ok_or_else(|| AppError::NotFound(format!("采购订单 {source_id}")))?;
            if order.organization_id != organization_id {
                return Err(AppError::NotFound(format!("采购订单 {source_id}")).into());
            }
            require_object(
                auth,
                "purchase_order",
                organization_id,
                Some(order.warehouse_id),
                order.id,
            )?;
        }
        AttachmentSourceType::GoodsReceipt => {
            let receipt = state
                .purchase
                .list_receipts(state.company.tenant_id)
                .await?
                .into_iter()
                .map(|(receipt, _)| receipt)
                .find(|receipt| receipt.id == source_id)
                .ok_or_else(|| AppError::NotFound(format!("收货单 {source_id}")))?;
            if receipt.organization_id != organization_id {
                return Err(AppError::NotFound(format!("收货单 {source_id}")).into());
            }
            require_object(
                auth,
                "goods_receipt",
                organization_id,
                Some(receipt.warehouse_id),
                receipt.id,
            )?;
        }
        AttachmentSourceType::SalesDelivery => {
            let delivery = state
                .sales
                .list_deliveries(state.company.tenant_id, None)
                .await?
                .into_iter()
                .map(|(delivery, _)| delivery)
                .find(|delivery| delivery.id == source_id)
                .ok_or_else(|| AppError::NotFound(format!("销售交付 {source_id}")))?;
            if delivery.organization_id != organization_id {
                return Err(AppError::NotFound(format!("销售交付 {source_id}")).into());
            }
            require_object(
                auth,
                "sales_delivery",
                organization_id,
                Some(delivery.warehouse_id),
                delivery.id,
            )?;
        }
        AttachmentSourceType::QualityInspection => {
            let inspection = state
                .quality
                .get_inspection(state.company.tenant_id, organization_id, source_id)
                .await?;
            require_reel_scope(state, auth, inspection.reel_id).await?;
            require_object(
                auth,
                "quality_inspection",
                organization_id,
                None,
                inspection.id,
            )?;
        }
    }
    Ok(())
}

async fn require_attachment_scope(
    state: &AppState,
    auth: &AuthContext,
    attachment: &Attachment,
) -> Result<(), ApiError> {
    require_source_scope(state, auth, attachment.source_type, attachment.source_id).await?;
    require_object(
        auth,
        "attachment",
        state.company.organization_id,
        None,
        attachment.id,
    )
}

/// `POST /api/v1/attachments`。content_base64 必须是带标准 padding 的规范 base64，
/// 不允许空白或 URL-safe 字符；文件大小、MIME/魔数仍由 AttachmentService 校验。
pub async fn upload(
    State(state): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
    request: Request,
) -> Result<Json<Attachment>, ApiError> {
    let media_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next().map(str::trim))
        .ok_or_else(|| ApiError::bad_request("上传附件需要 application/json 内容类型"))?;
    if !media_type.eq_ignore_ascii_case("application/json") {
        return Err(ApiError::bad_request(
            "上传附件需要 application/json 内容类型",
        ));
    }

    // 在读取/解码请求体前拒绝已知超限请求；未知长度请求由流式 body limit 兜底。
    if let Some(content_length) = headers
        .get(header::CONTENT_LENGTH)
        .map(|value| {
            value
                .to_str()
                .map_err(|_| ApiError::bad_request("Content-Length 不合法"))
        })
        .transpose()?
    {
        let content_length = content_length
            .parse::<u64>()
            .map_err(|_| ApiError::bad_request("Content-Length 不合法"))?;
        if content_length > MAX_HTTP_BODY_BYTES {
            return Err(payload_too_large(
                "附件请求体超过 base64 编码后的总体大小上限",
            ));
        }
    }
    let key = idempotency_key(&headers)?;
    let _upload_slot = state
        .upload_slots
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| AppError::Storage("附件上传服务已停止".into()))?;
    let mut request = request;
    let body_limit = usize::try_from(MAX_HTTP_BODY_BYTES)
        .map_err(|_| AppError::Storage("附件请求大小常量超出平台容量".into()))?;
    DefaultBodyLimit::max(body_limit).apply(&mut request);
    let body = Bytes::from_request(request, &state)
        .await
        .map_err(bytes_rejection)?;
    let request: UploadRequest = serde_json::from_slice(&body)
        .map_err(|error| validation(format!("附件上传 JSON 不合法：{error}")))?;
    auth.0.require(request.source_type.write_permission())?;
    require_source_scope(&state, &auth.0, request.source_type, request.source_id).await?;
    require_organization(&auth.0, "attachment", state.company.organization_id)?;
    let content = decode_base64(&request.content_base64)?;
    let attachment = state
        .attachments
        .upload(UploadAttachmentCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            source_type: request.source_type,
            source_id: request.source_id,
            original_name: request.original_name,
            declared_mime: request.declared_mime,
            visibility: request.visibility,
            idempotency_key: key,
            actor: auth.0,
            content,
        })
        .await
        .map_err(attachment_error)?;
    Ok(Json(attachment))
}

/// `GET /api/v1/attachments?source_type=product_sku&source_id=...`。
pub async fn list(
    State(state): State<AppState>,
    auth: Auth,
    Query(query): Query<ListAttachmentsQuery>,
) -> Result<Json<Vec<Attachment>>, ApiError> {
    auth.0.require(query.source_type.read_permission())?;
    require_source_scope(&state, &auth.0, query.source_type, query.source_id).await?;
    let mut attachments = state
        .attachments
        .list(
            state.company.tenant_id,
            state.company.organization_id,
            query.source_type,
            query.source_id,
            &auth.0,
        )
        .await
        .map_err(attachment_error)?;
    attachments.retain(|attachment| {
        auth.0.allows_object(
            "attachment",
            state.company.organization_id,
            None,
            None,
            &[],
            attachment.id,
        )
    });
    Ok(Json(attachments))
}

/// `GET /api/v1/attachments/{id}`。
pub async fn get(
    State(state): State<AppState>,
    auth: Auth,
    Path(attachment_id): Path<Uuid>,
) -> Result<Json<Attachment>, ApiError> {
    let attachment = state
        .attachments
        .get(
            state.company.tenant_id,
            state.company.organization_id,
            attachment_id,
            &auth.0,
        )
        .await
        .map_err(attachment_error)?;
    require_attachment_scope(&state, &auth.0, &attachment).await?;
    Ok(Json(attachment))
}

/// `GET /api/v1/attachments/{id}/download`。只有大小和哈希均核对成功才返回字节。
pub async fn download(
    State(state): State<AppState>,
    auth: Auth,
    Path(attachment_id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let attachment = state
        .attachments
        .get(
            state.company.tenant_id,
            state.company.organization_id,
            attachment_id,
            &auth.0,
        )
        .await
        .map_err(attachment_error)?;
    require_attachment_scope(&state, &auth.0, &attachment).await?;
    let download = state
        .attachments
        .download(
            state.company.tenant_id,
            state.company.organization_id,
            attachment_id,
            &auth.0,
        )
        .await
        .map_err(attachment_error)?;
    let mime = HeaderValue::from_str(&download.attachment.mime_type)
        .map_err(|_| AppError::Storage("附件元数据 MIME 不合法".into()))?;
    let disposition =
        HeaderValue::from_str(&content_disposition(&download.attachment.original_name))
            .map_err(|_| AppError::Storage("附件下载文件名不合法".into()))?;
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            (header::CONTENT_DISPOSITION, disposition),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store, max-age=0"),
            ),
            (
                HeaderName::from_static("pragma"),
                HeaderValue::from_static("no-cache"),
            ),
            (
                HeaderName::from_static("x-content-type-options"),
                HeaderValue::from_static("nosniff"),
            ),
        ],
        download.bytes,
    )
        .into_response())
}

/// `GET /api/v1/attachments/{id}/verify-hash?expected_sha256=<小写十六进制>`。
pub async fn verify_hash(
    State(state): State<AppState>,
    auth: Auth,
    Path(attachment_id): Path<Uuid>,
    Query(query): Query<VerifyHashQuery>,
) -> Result<Json<AttachmentHashVerification>, ApiError> {
    let attachment = state
        .attachments
        .get(
            state.company.tenant_id,
            state.company.organization_id,
            attachment_id,
            &auth.0,
        )
        .await
        .map_err(attachment_error)?;
    require_attachment_scope(&state, &auth.0, &attachment).await?;
    Ok(Json(
        state
            .attachments
            .verify_hash(
                state.company.tenant_id,
                state.company.organization_id,
                attachment_id,
                query.expected_sha256.as_deref(),
                &auth.0,
            )
            .await
            .map_err(attachment_error)?,
    ))
}

/// 严格标准 base64：仅 ASCII 字母/数字/+//，长度是 4 的倍数，padding 最多两位且
/// 只能位于末尾，未使用的 pad bit 必须为零，从而保证同一字节串只有一种表示。
pub(crate) fn decode_base64(input: &str) -> Result<Vec<u8>, ApiError> {
    if input.is_empty()
        || !input.len().is_multiple_of(4)
        || input.len() as u64 > MAX_BASE64_BYTES
        || !input
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
    {
        return Err(validation("content_base64 不是规范的标准 base64"));
    }
    let bytes = input.as_bytes();
    let padding = if bytes.ends_with(b"==") {
        2
    } else if bytes.ends_with(b"=") {
        1
    } else {
        0
    };
    if bytes[..bytes.len() - padding].contains(&b'=') {
        return Err(validation("base64 padding 只能位于末尾"));
    }
    let mut output = Vec::with_capacity(bytes.len() / 4 * 3);
    for (index, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let last = index + 1 == bytes.len() / 4;
        let a = base64_value(chunk[0])?;
        let b = base64_value(chunk[1])?;
        let c = if chunk[2] == b'=' {
            if !last || padding != 2 {
                return Err(validation("base64 padding 位置不合法"));
            }
            0
        } else {
            base64_value(chunk[2])?
        };
        let d = if chunk[3] == b'=' {
            if !last || padding == 0 {
                return Err(validation("base64 padding 位置不合法"));
            }
            0
        } else {
            base64_value(chunk[3])?
        };
        if (padding == 2 && chunk[2] == b'=' && b & 0x0f != 0)
            || (padding == 1 && chunk[3] == b'=' && c & 0x03 != 0)
        {
            return Err(validation("base64 包含非零 pad bit"));
        }
        output.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            output.push((b << 4) | (c >> 2));
        }
        if chunk[3] != b'=' {
            output.push((c << 6) | d);
        }
    }
    Ok(output)
}

fn base64_value(byte: u8) -> Result<u8, ApiError> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(validation("content_base64 包含非法字符")),
    }
}

fn attachment_error(error: AppError) -> ApiError {
    match error {
        AppError::Domain(DomainError::AttachmentValidation(detail)) => validation(detail),
        other => other.into(),
    }
}

fn bytes_rejection(error: axum::extract::rejection::BytesRejection) -> ApiError {
    match error.status() {
        StatusCode::PAYLOAD_TOO_LARGE => {
            payload_too_large("附件请求体超过 base64 编码后的总体大小上限")
        }
        StatusCode::INTERNAL_SERVER_ERROR => AppError::Storage(error.body_text()).into(),
        _ => ApiError::bad_request(error.body_text()),
    }
}

fn validation(detail: impl Into<String>) -> ApiError {
    AppError::Validation(detail.into()).into()
}

fn payload_too_large(detail: impl Into<String>) -> ApiError {
    ApiError::payload_too_large(detail)
}

/// 原文件名已由 core 校验；这里再生成纯 HeaderValue，并同时提供 ASCII 回退名和
/// RFC 5987 UTF-8 名称，避免 Unicode 文件名或 CR/LF 进入响应头。
fn content_disposition(original_name: &str) -> String {
    let fallback: String = original_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let fallback = if fallback.is_empty() {
        "attachment".to_string()
    } else {
        fallback
    };
    let mut encoded = String::from("UTF-8''");
    for byte in original_name.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(*byte));
        } else {
            write!(&mut encoded, "%{byte:02X}").expect("写入 String 不会失败");
        }
    }
    format!("attachment; filename=\"{fallback}\"; filename*={encoded}")
}
