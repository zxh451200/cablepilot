use crate::auth::Auth;
use crate::error::ApiError;
use crate::routes::to_json;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::Json;
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::domain::partner::{BusinessPartner, PartnerType};
use rust_decimal::Decimal;
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize)]
pub struct ListQuery {
    /// 可选筛选：customer / supplier。
    partner_type: Option<String>,
}

fn redact_partner(mut value: serde_json::Value, auth: &AuthContext) -> serde_json::Value {
    for (field, permission) in [
        ("tax_identifier", "partner.tax_identifier"),
        ("phone", "partner.phone"),
        ("email", "partner.email"),
        ("credit_limit", "partner.credit_limit"),
    ] {
        if !auth.allows_field(permission) {
            value.as_object_mut().map(|object| object.remove(field));
        }
    }
    value
}

fn redact_contact(mut value: serde_json::Value, auth: &AuthContext) -> serde_json::Value {
    for (field, permission) in [("phone", "partner.phone"), ("email", "partner.email")] {
        if !auth.allows_field(permission) {
            value.as_object_mut().map(|object| object.remove(field));
        }
    }
    value
}

async fn require_partner_scope(
    s: &AppState,
    auth: &AuthContext,
    partner_id: Uuid,
) -> Result<BusinessPartner, ApiError> {
    let partner = s
        .partners
        .get_partner(s.company.tenant_id, partner_id)
        .await?;
    if !auth.allows_object(
        "partner",
        s.company.organization_id,
        None,
        None,
        &[],
        partner.id,
    ) {
        return Err(
            cablepilot_core::AppError::Forbidden("当前授权范围不含该业务伙伴".into()).into(),
        );
    }
    Ok(partner)
}

/// GET /api/v1/partners —— 客户 / 供应商列表。
pub async fn list(
    State(s): State<AppState>,
    auth: Auth,
    Query(q): Query<ListQuery>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::PARTNER_MANAGE)?;
    let partner_type = match q.partner_type.as_deref() {
        None | Some("") => None,
        Some(code) => match PartnerType::from_code(code) {
            Some(kind) => Some(kind),
            None => {
                return Err(ApiError::bad_request(
                    "partner_type 只能是 customer / supplier",
                ))
            }
        },
    };
    let partners = s
        .partners
        .list_partners(s.company.tenant_id, partner_type)
        .await?
        .into_iter()
        .filter(|partner| {
            auth.0.allows_object(
                "partner",
                s.company.organization_id,
                None,
                None,
                &[],
                partner.id,
            )
        })
        .map(|partner| to_json(partner).map(|value| redact_partner(value, &auth.0)))
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(partners))
}

#[derive(Deserialize)]
pub struct CreateRequest {
    partner_code: String,
    partner_type: String,
    legal_name: String,
    display_name: String,
    tax_identifier: Option<String>,
    phone: Option<String>,
    email: Option<String>,
    payment_term_days: u32,
    credit_limit: Decimal,
}

/// POST /api/v1/partners —— 新建业务伙伴。
pub async fn create(
    State(s): State<AppState>,
    auth: Auth,
    Json(req): Json<CreateRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::PARTNER_MANAGE)?;
    if !auth
        .0
        .allows_organization("partner", s.company.organization_id)
    {
        return Err(
            cablepilot_core::AppError::Forbidden("当前授权范围不允许新建业务伙伴".into()).into(),
        );
    }
    let partner_type = match PartnerType::from_code(&req.partner_type) {
        Some(kind) => kind,
        None => {
            return Err(ApiError::bad_request(
                "partner_type 只能是 customer / supplier / both",
            ))
        }
    };
    let partner = s
        .partners
        .create_partner(
            s.company.tenant_id,
            &req.partner_code,
            partner_type,
            &req.legal_name,
            &req.display_name,
            req.tax_identifier,
            req.phone,
            req.email,
            req.payment_term_days,
            req.credit_limit,
        )
        .await?;
    Ok(Json(redact_partner(
        serde_json::to_value(partner).map_err(|error| {
            ApiError::from(cablepilot_core::AppError::Storage(error.to_string()))
        })?,
        &auth.0,
    )))
}

#[derive(Deserialize)]
pub struct UpdateStatusRequest {
    blocked: bool,
    expected_version: i64,
}

/// PATCH /api/v1/partners/{id} —— 冻结 / 解冻。
pub async fn update_status(
    State(s): State<AppState>,
    auth: Auth,
    Path(partner_id): Path<Uuid>,
    Json(req): Json<UpdateStatusRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::PARTNER_MANAGE)?;
    require_partner_scope(&s, &auth.0, partner_id).await?;
    let partner = s
        .partners
        .set_partner_status(
            s.company.tenant_id,
            partner_id,
            req.blocked,
            req.expected_version,
        )
        .await?;
    Ok(Json(redact_partner(
        serde_json::to_value(partner).map_err(|error| {
            ApiError::from(cablepilot_core::AppError::Storage(error.to_string()))
        })?,
        &auth.0,
    )))
}

#[derive(Deserialize)]
pub struct AddContactRequest {
    name: String,
    phone: Option<String>,
    email: Option<String>,
    role_title: Option<String>,
    is_primary: bool,
}

/// GET /api/v1/partners/{id}/contacts
pub async fn list_contacts(
    State(s): State<AppState>,
    auth: Auth,
    Path(partner_id): Path<Uuid>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    auth.require(permission::PARTNER_MANAGE)?;
    require_partner_scope(&s, &auth.0, partner_id).await?;
    let contacts = s
        .partners
        .list_contacts(s.company.tenant_id, partner_id)
        .await?
        .into_iter()
        .map(|contact| to_json(contact).map(|value| redact_contact(value, &auth.0)))
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(contacts))
}

/// POST /api/v1/partners/{id}/contacts
pub async fn add_contact(
    State(s): State<AppState>,
    auth: Auth,
    Path(partner_id): Path<Uuid>,
    Json(req): Json<AddContactRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::PARTNER_MANAGE)?;
    require_partner_scope(&s, &auth.0, partner_id).await?;
    let contact = s
        .partners
        .add_contact(
            s.company.tenant_id,
            partner_id,
            &req.name,
            req.phone,
            req.email,
            req.role_title,
            req.is_primary,
        )
        .await?;
    Ok(Json(redact_contact(
        serde_json::to_value(contact).map_err(|error| {
            ApiError::from(cablepilot_core::AppError::Storage(error.to_string()))
        })?,
        &auth.0,
    )))
}

/// DELETE /api/v1/partners/{id}/contacts/{contact_id}
pub async fn remove_contact(
    State(s): State<AppState>,
    auth: Auth,
    Path((partner_id, contact_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::PARTNER_MANAGE)?;
    require_partner_scope(&s, &auth.0, partner_id).await?;
    s.partners
        .remove_contact_for_partner(s.company.tenant_id, partner_id, contact_id)
        .await?;
    Ok(Json(
        serde_json::json!({ "removed": contact_id, "partner": partner_id }),
    ))
}
