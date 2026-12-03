use crate::auth::{idempotency_key, Auth};
use crate::error::ApiError;
use crate::routes::{require_object, require_organization};
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use cablepilot_core::domain::finance::{
    AgingBucket, FinanceAgingQuery, FinanceAgingReport, FinancePaymentResult, NewPaymentAllocation,
};
use cablepilot_core::domain::identity::{permission, AuthContext};
use cablepilot_core::domain::purchase::{FinanceDocument, FinancePayment};
use cablepilot_core::AppError;
use rust_decimal::Decimal;
use serde::Deserialize;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

/// 财务查看是独立只读权限；不再用综合管理权限隐式放行列表或导出。
pub(crate) fn require_finance_view(auth: &AuthContext) -> Result<(), ApiError> {
    auth.require(permission::FINANCE_VIEW).map_err(Into::into)
}

fn require_finance_amount(auth: &AuthContext) -> Result<(), ApiError> {
    if auth.allows_field("finance.amount") {
        Ok(())
    } else {
        Err(AppError::Forbidden("当前授权范围不含财务金额字段".into()).into())
    }
}

async fn require_document_scope(
    s: &AppState,
    auth: &AuthContext,
    document_id: Uuid,
) -> Result<FinanceDocument, ApiError> {
    let document = s
        .finance
        .list_documents(s.company.tenant_id, s.company.organization_id)
        .await?
        .into_iter()
        .find(|document| document.id == document_id)
        .ok_or_else(|| AppError::NotFound(format!("财务单据 {document_id}")))?;
    require_object(
        auth,
        "finance_document",
        s.company.organization_id,
        None,
        document.id,
    )?;
    Ok(document)
}

async fn require_payment_scope(
    s: &AppState,
    auth: &AuthContext,
    payment_id: Uuid,
) -> Result<FinancePayment, ApiError> {
    let (payment, allocations) = s
        .finance
        .list_payments(s.company.tenant_id, s.company.organization_id)
        .await?
        .into_iter()
        .find(|(payment, _)| payment.id == payment_id)
        .ok_or_else(|| AppError::NotFound(format!("收付款 {payment_id}")))?;
    require_object(auth, "payment", s.company.organization_id, None, payment.id)?;
    for allocation in allocations {
        require_document_scope(s, auth, allocation.finance_document_id).await?;
    }
    Ok(payment)
}

/// GET /api/v1/finance/documents —— 应收应付列表。
pub async fn list_documents(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<Json<Vec<FinanceDocument>>, ApiError> {
    require_finance_view(&auth)?;
    require_organization(&auth.0, "finance_document", s.company.organization_id)?;
    require_finance_amount(&auth.0)?;
    let documents = s
        .finance
        .list_documents(s.company.tenant_id, s.company.organization_id)
        .await?
        .into_iter()
        .filter(|document| {
            auth.0.allows_object(
                "finance_document",
                s.company.organization_id,
                None,
                None,
                &[],
                document.id,
            )
        })
        .collect();
    Ok(Json(documents))
}

#[derive(Deserialize)]
pub struct RecordPaymentRequest {
    amount: Decimal,
    method: String,
    note: Option<String>,
}

/// POST /api/v1/finance/documents/{id}/payments —— 收款 / 付款并核销。
pub async fn record_payment(
    State(s): State<AppState>,
    auth: Auth,
    Path(document_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<RecordPaymentRequest>,
) -> Result<Json<(FinancePayment, FinanceDocument)>, ApiError> {
    auth.require(permission::FINANCE_PAYMENT_POST)?;
    require_organization(&auth.0, "payment", s.company.organization_id)?;
    require_finance_amount(&auth.0)?;
    require_document_scope(&s, &auth.0, document_id).await?;
    let idempotency_key = idempotency_key(&headers)?;
    let payment = s
        .finance
        .record_payment_with_key_and_actor(
            s.company.tenant_id,
            s.company.organization_id,
            document_id,
            req.amount,
            &req.method,
            req.note,
            &idempotency_key,
            Some(auth.0.user_id),
        )
        .await?;
    Ok(Json(payment))
}

#[derive(Deserialize)]
pub struct AllocatedPaymentRequest {
    allocations: Vec<NewPaymentAllocation>,
    method: String,
    note: Option<String>,
}

/// POST /api/v1/finance/payments —— 一笔收付款跨单分配。
pub async fn record_allocated_payment(
    State(s): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
    Json(req): Json<AllocatedPaymentRequest>,
) -> Result<Json<FinancePaymentResult>, ApiError> {
    auth.require(permission::FINANCE_PAYMENT_POST)?;
    require_organization(&auth.0, "payment", s.company.organization_id)?;
    require_finance_amount(&auth.0)?;
    for allocation in &req.allocations {
        require_document_scope(&s, &auth.0, allocation.finance_document_id).await?;
    }
    let idempotency_key = idempotency_key(&headers)?;
    let result = s
        .finance
        .record_allocated_payment_with_key_and_actor(
            s.company.tenant_id,
            s.company.organization_id,
            req.allocations,
            &req.method,
            req.note,
            &idempotency_key,
            Some(auth.0.user_id),
        )
        .await?;
    Ok(Json(result))
}

/// GET /api/v1/finance/payments —— 收付款头与分配明细。
pub async fn list_payments(
    State(s): State<AppState>,
    auth: Auth,
) -> Result<
    Json<
        Vec<(
            FinancePayment,
            Vec<cablepilot_core::domain::finance::PaymentAllocation>,
        )>,
    >,
    ApiError,
> {
    require_finance_view(&auth)?;
    require_organization(&auth.0, "payment", s.company.organization_id)?;
    require_finance_amount(&auth.0)?;
    let mut payments = Vec::new();
    for (payment, allocations) in s
        .finance
        .list_payments(s.company.tenant_id, s.company.organization_id)
        .await?
    {
        if !auth.0.allows_object(
            "payment",
            s.company.organization_id,
            None,
            None,
            &[],
            payment.id,
        ) {
            continue;
        }
        // 付款头金额覆盖全部分配。只过滤明细会把不可见金额保留在付款头上，
        // 因此任一分配单据不可见时就隐藏整笔付款，保持现有响应结构不变。
        let all_allocations_visible = allocations.iter().all(|allocation| {
            auth.0.allows_object(
                "finance_document",
                s.company.organization_id,
                None,
                None,
                &[],
                allocation.finance_document_id,
            )
        });
        if all_allocations_visible {
            payments.push((payment, allocations));
        }
    }
    Ok(Json(payments))
}

#[derive(Deserialize)]
pub struct VoidDocumentRequest {
    expected_version: i64,
    reason: String,
}

/// POST /api/v1/finance/documents/{id}/void —— 作废未核销的正向财务单据。
pub async fn void_document(
    State(s): State<AppState>,
    auth: Auth,
    Path(document_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<VoidDocumentRequest>,
) -> Result<Json<FinanceDocument>, ApiError> {
    auth.require(permission::FINANCE_MANAGE)?;
    require_organization(&auth.0, "finance_document", s.company.organization_id)?;
    require_finance_amount(&auth.0)?;
    require_document_scope(&s, &auth.0, document_id).await?;
    let idempotency_key = idempotency_key(&headers)?;
    let document = s
        .finance
        .void_document(
            s.company.tenant_id,
            s.company.organization_id,
            document_id,
            auth.0.user_id,
            req.expected_version,
            &req.reason,
            &idempotency_key,
        )
        .await?;
    Ok(Json(document))
}

#[derive(Deserialize)]
pub struct ReversePaymentRequest {
    reason: String,
}

/// POST /api/v1/finance/payments/{id}/reverse —— 整笔退款/冲销。
pub async fn reverse_payment(
    State(s): State<AppState>,
    auth: Auth,
    Path(payment_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<ReversePaymentRequest>,
) -> Result<Json<FinancePaymentResult>, ApiError> {
    auth.require(permission::FINANCE_REVERSAL_POST)?;
    require_organization(&auth.0, "payment", s.company.organization_id)?;
    require_finance_amount(&auth.0)?;
    require_payment_scope(&s, &auth.0, payment_id).await?;
    let idempotency_key = idempotency_key(&headers)?;
    let result = s
        .finance
        .reverse_payment_with_key_and_actor(
            s.company.tenant_id,
            s.company.organization_id,
            payment_id,
            req.reason,
            &idempotency_key,
            Some(auth.0.user_id),
        )
        .await?;
    Ok(Json(result))
}

#[derive(Deserialize)]
pub struct AgingQueryParams {
    as_of: Option<String>,
    direction: Option<cablepilot_core::domain::purchase::FinanceDirection>,
    partner_id: Option<Uuid>,
    due_from: Option<String>,
    due_to: Option<String>,
    bucket: Option<AgingBucket>,
}

fn parse_date(value: Option<String>, field: &str) -> Result<Option<Date>, ApiError> {
    value
        .map(|value| {
            Date::parse(
                &value,
                time::macros::format_description!("[year]-[month]-[day]"),
            )
            .map_err(|_| AppError::Validation(format!("{field} 必须为 YYYY-MM-DD")))
        })
        .transpose()
        .map_err(Into::into)
}

/// GET /api/v1/finance/aging —— 按到期日和账龄区间查询未核销项目。
pub async fn aging(
    State(s): State<AppState>,
    auth: Auth,
    Query(params): Query<AgingQueryParams>,
) -> Result<Json<FinanceAgingReport>, ApiError> {
    require_finance_view(&auth)?;
    require_organization(&auth.0, "finance_document", s.company.organization_id)?;
    require_finance_amount(&auth.0)?;
    let query = FinanceAgingQuery {
        as_of: parse_date(params.as_of, "as_of")?
            .unwrap_or_else(|| OffsetDateTime::now_utc().date()),
        direction: params.direction,
        partner_id: params.partner_id,
        due_from: parse_date(params.due_from, "due_from")?,
        due_to: parse_date(params.due_to, "due_to")?,
        bucket: params.bucket,
    };
    let mut report = s
        .finance
        .aging(s.company.tenant_id, s.company.organization_id, query)
        .await?;
    report.items.retain(|item| {
        auth.0.allows_object(
            "finance_document",
            s.company.organization_id,
            None,
            None,
            &[],
            item.document.id,
        )
    });
    report.receivable_total = cablepilot_core::domain::quantity::Money::ZERO;
    report.payable_total = cablepilot_core::domain::quantity::Money::ZERO;
    report.overdue_total = cablepilot_core::domain::quantity::Money::ZERO;
    for bucket in report.buckets.values_mut() {
        *bucket = cablepilot_core::domain::quantity::Money::ZERO;
    }
    for item in &report.items {
        let bucket = report.buckets.get_mut(&item.bucket).expect("账龄桶完整");
        *bucket = *bucket + item.outstanding;
        match item.document.direction {
            cablepilot_core::domain::purchase::FinanceDirection::Receivable => {
                report.receivable_total = report.receivable_total + item.outstanding;
            }
            cablepilot_core::domain::purchase::FinanceDirection::Payable => {
                report.payable_total = report.payable_total + item.outstanding;
            }
        }
        if item.days_overdue.is_some_and(|days| days > 0) {
            report.overdue_total = report.overdue_total + item.outstanding;
        }
    }
    Ok(Json(report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::router;
    use axum::http::StatusCode;
    use cablepilot_core::ai::AiToolRegistry;
    use cablepilot_core::domain::identity::{
        AccessEffect, AuthorizationPolicy, DataScopeRule, FieldPermissionRule, NewUser, Role,
        ScopeType,
    };
    use cablepilot_core::domain::ids::new_id;
    use cablepilot_core::domain::purchase::{FinanceDirection, FinanceStatus};
    use cablepilot_core::domain::quantity::Money;
    use cablepilot_core::export::ExportService;
    use cablepilot_core::repository::Database;
    use cablepilot_core::services::identity::IdentityStore;
    use cablepilot_core::services::{
        AttachmentService, FinanceService, FulfillmentService, IdentityService, InventoryService,
        PartnerService, PurchaseService, QualityService, SalesService, SetupService,
    };
    use cablepilot_storage::{FileSystemAttachmentStore, SqliteDatabase};
    use serde_json::Value;
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct TestServer {
        addr: SocketAddr,
        tokens: HashMap<&'static str, String>,
        document_id: Uuid,
        admin_user_id: Uuid,
        limited_user_id: Uuid,
        company: cablepilot_core::domain::master::Company,
        db: Arc<SqliteDatabase>,
        export_dir: std::path::PathBuf,
        _attachment_dir: tempfile::TempDir,
    }

    #[derive(Debug)]
    struct HttpResponse {
        status: StatusCode,
        body: Vec<u8>,
    }

    async fn spawn_server() -> TestServer {
        let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
        let setup = SetupService::new(db.clone());
        let company = setup.create_company("财务权限测试公司").await.unwrap();
        let identity = IdentityService::new(db.clone());
        identity
            .seed_default_roles(company.tenant_id)
            .await
            .unwrap();

        let mut tx = db.begin().await.unwrap();
        let mut custom_role_ids = Vec::new();
        for (role_code, role_name, permissions) in [
            (
                "finance_view",
                "财务查看",
                vec![permission::FINANCE_VIEW.into()],
            ),
            (
                "finance_payment_only",
                "收付款过账",
                vec![permission::FINANCE_PAYMENT_POST.into()],
            ),
            (
                "finance_reversal_only",
                "整笔冲销",
                vec![permission::FINANCE_REVERSAL_POST.into()],
            ),
            (
                "finance_manage_only",
                "旧财务审批",
                vec![permission::FINANCE_MANAGE.into()],
            ),
            (
                "finance_manage_limited",
                "受限财务作废",
                vec![permission::FINANCE_MANAGE.into()],
            ),
            (
                "finance_manage_no_amount",
                "无金额字段财务作废",
                vec![permission::FINANCE_MANAGE.into()],
            ),
            (
                "finance_limited",
                "受限财务查看",
                vec![permission::FINANCE_VIEW.into()],
            ),
        ] {
            let role = Role {
                id: new_id(),
                tenant_id: company.tenant_id,
                role_code: role_code.into(),
                role_name: role_name.into(),
                permissions,
                version: 1,
                deleted_at: None,
            };
            custom_role_ids.push(role.id);
            tx.upsert_role(&role).await.unwrap();
        }
        let document = FinanceDocument {
            id: new_id(),
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            document_no: "FIN-TEST-001".into(),
            direction: FinanceDirection::Receivable,
            partner_id: None,
            source_document_type: "sales_order".into(),
            source_document_id: new_id(),
            amount: Money::new(Decimal::from(100), "amount").unwrap(),
            settled_amount: Money::ZERO,
            status: FinanceStatus::Open,
            due_date: None,
            version: 1,
        };
        tx.insert_finance_document(&document).await.unwrap();
        tx.commit().await.unwrap();
        for role_id in custom_role_ids {
            let mut auth_tx = db.begin_identity().await.unwrap();
            auth_tx
                .replace_authorization(
                    company.tenant_id,
                    "role",
                    role_id,
                    &AuthorizationPolicy::unrestricted(),
                )
                .await
                .unwrap();
            auth_tx.commit().await.unwrap();
        }
        for (role_code, policy) in [
            (
                "finance_manage_limited",
                AuthorizationPolicy {
                    data_scopes: vec![
                        DataScopeRule::allow("*", ScopeType::Tenant, None),
                        DataScopeRule::deny(
                            "finance_document",
                            ScopeType::Explicit,
                            Some(document.id.to_string()),
                        ),
                    ],
                    field_permissions: vec![FieldPermissionRule {
                        field: "*".into(),
                        effect: AccessEffect::Allow,
                    }],
                },
            ),
            (
                "finance_manage_no_amount",
                AuthorizationPolicy {
                    data_scopes: vec![DataScopeRule::allow("*", ScopeType::Tenant, None)],
                    field_permissions: vec![
                        FieldPermissionRule {
                            field: "*".into(),
                            effect: AccessEffect::Allow,
                        },
                        FieldPermissionRule {
                            field: "finance.amount".into(),
                            effect: AccessEffect::Deny,
                        },
                    ],
                },
            ),
        ] {
            let role = db
                .list_roles(company.tenant_id)
                .await
                .unwrap()
                .into_iter()
                .find(|role| role.role_code == role_code)
                .unwrap();
            let mut auth_tx = db.begin_identity().await.unwrap();
            auth_tx
                .replace_authorization(company.tenant_id, "role", role.id, &policy)
                .await
                .unwrap();
            auth_tx.commit().await.unwrap();
        }

        let mut tokens = HashMap::new();
        let mut admin_id = Uuid::nil();
        let mut limited_user_id = Uuid::nil();
        for role in [
            "admin",
            "manager",
            "finance",
            "sales",
            "warehouse",
            "finance_view",
            "finance_payment_only",
            "finance_reversal_only",
            "finance_manage_only",
            "finance_manage_limited",
            "finance_manage_no_amount",
            "finance_limited",
        ] {
            let user = identity
                .create_user(
                    company.tenant_id,
                    NewUser {
                        login_name: format!("user-{role}"),
                        display_name: role.into(),
                        password: None,
                    },
                    &[role],
                )
                .await
                .unwrap();
            let (token, _) = identity
                .issue_session(company.tenant_id, user.id, user.display_name)
                .await
                .unwrap();
            if role == "admin" {
                admin_id = user.id;
            }
            if role == "finance_limited" {
                limited_user_id = user.id;
            }
            tokens.insert(role, token);
        }

        let export_dir =
            std::env::temp_dir().join(format!("cablepilot-finance-permissions-{}", Uuid::now_v7()));
        let attachment_dir = tempfile::tempdir().unwrap();
        let attachment_objects = Arc::new(
            FileSystemAttachmentStore::new(attachment_dir.path())
                .await
                .unwrap(),
        );
        let state = AppState {
            company: company.clone(),
            setup,
            inventory: InventoryService::new(db.clone()),
            fulfillment: FulfillmentService::new(db.clone(), InventoryService::new(db.clone())),
            shipments: cablepilot_core::services::ShipmentService::new(db.clone()),
            partners: PartnerService::new(db.clone()),
            purchase: PurchaseService::new(db.clone(), InventoryService::new(db.clone())),
            sales: SalesService::new(db.clone(), InventoryService::new(db.clone())),
            finance: FinanceService::new(db.clone()),
            quality: QualityService::new(db.clone()),
            attachments: AttachmentService::new(db.clone(), attachment_objects),
            upload_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            ai_tools: AiToolRegistry::new(db.clone()),
            export: ExportService::new(db.clone()),
            export_dir: export_dir.to_string_lossy().into_owned(),
            identity,
            bootstrap_token: Some(Arc::new(
                "finance-permissions-bootstrap-token-0123456789".into(),
            )),
            bootstrap_context: AuthContext {
                tenant_id: company.tenant_id,
                user_id: admin_id,
                display_name: "引导管理员".into(),
                permissions: permission::ALL.iter().map(|p| p.to_string()).collect(),
                authorization: AuthorizationPolicy::unrestricted(),
                team_ids: Vec::new(),
            },
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });

        TestServer {
            addr,
            tokens,
            document_id: document.id,
            admin_user_id: admin_id,
            limited_user_id,
            company: company.clone(),
            db,
            export_dir,
            _attachment_dir: attachment_dir,
        }
    }

    async fn request(
        server: &TestServer,
        method: &str,
        path: &str,
        role: &str,
        body: Option<&str>,
        idempotency_key: Option<&str>,
    ) -> HttpResponse {
        let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
        let token = &server.tokens[role];
        let body = body.unwrap_or_default();
        let mut headers = format!(
            "Host: {}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n",
            server.addr
        );
        if !body.is_empty() {
            headers.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            ));
        }
        if let Some(key) = idempotency_key {
            headers.push_str(&format!("Idempotency-Key: {key}\r\n"));
        }
        stream
            .write_all(format!("{method} {path} HTTP/1.0\r\n{headers}\r\n{body}").as_bytes())
            .await
            .unwrap();

        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let header_end = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("HTTP response headers");
        let headers = std::str::from_utf8(&response[..header_end]).unwrap();
        let status = headers
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|status| status.parse::<u16>().ok())
            .and_then(|status| StatusCode::from_u16(status).ok())
            .expect("HTTP response status");
        HttpResponse {
            status,
            body: response[header_end + 4..].to_vec(),
        }
    }

    fn assert_forbidden(response: &HttpResponse) {
        assert_eq!(response.status, StatusCode::FORBIDDEN, "{response:?}");
        let problem: Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(problem["status"], 403);
        assert_eq!(problem["code"], "FORBIDDEN");
    }

    fn assert_ok(response: &HttpResponse) -> Value {
        assert_eq!(response.status, StatusCode::OK, "{response:?}");
        serde_json::from_slice(&response.body).unwrap()
    }

    async fn insert_document(
        server: &TestServer,
        document_no: &str,
        amount: i64,
        settled_amount: i64,
        status: FinanceStatus,
    ) -> FinanceDocument {
        let document = FinanceDocument {
            id: new_id(),
            tenant_id: server.company.tenant_id,
            organization_id: server.company.organization_id,
            document_no: document_no.into(),
            direction: FinanceDirection::Receivable,
            partner_id: None,
            // 负数金额为贷项，按 schema 约束必须来源于采购退货；
            // 正数仍记为销售订单来源，保持既有测试语义。
            source_document_type: if amount < 0 {
                "purchase_return"
            } else {
                "sales_order"
            }
            .into(),
            source_document_id: new_id(),
            amount: Money::new(Decimal::from(amount), "amount").unwrap(),
            settled_amount: Money::new(Decimal::from(settled_amount), "settled").unwrap(),
            status,
            due_date: None,
            version: 1,
        };
        let mut tx = server.db.begin().await.unwrap();
        tx.insert_finance_document(&document).await.unwrap();
        tx.commit().await.unwrap();
        document
    }

    #[tokio::test]
    async fn finance_void_is_scoped_idempotent_audited_and_aging_aware() {
        let server = spawn_server().await;
        let path = format!("/api/v1/finance/documents/{}/void", server.document_id);
        let body = r#"{"expected_version":1,"reason":"重复登记，作废"}"#;
        let today = time::OffsetDateTime::now_utc().date();
        let tomorrow = today + time::Duration::days(1);

        for role in [
            "finance_view",
            "finance_payment_only",
            "finance_reversal_only",
            "finance_manage_limited",
            "finance_manage_no_amount",
            "sales",
            "warehouse",
        ] {
            assert_forbidden(
                &request(
                    &server,
                    "POST",
                    &path,
                    role,
                    Some(body),
                    Some(&format!("void-denied-{role}")),
                )
                .await,
            );
        }
        assert_eq!(
            request(&server, "POST", &path, "admin", Some(body), None)
                .await
                .status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            request(
                &server,
                "POST",
                &path,
                "admin",
                Some(r#"{"expected_version":1,"reason":"  "}"#),
                Some("void-blank-reason"),
            )
            .await
            .status,
            StatusCode::UNPROCESSABLE_ENTITY
        );

        let stale_document =
            insert_document(&server, "FIN-STALE-VOID", 40, 0, FinanceStatus::Open).await;
        let stale_path = format!("/api/v1/finance/documents/{}/void", stale_document.id);
        assert_eq!(
            request(
                &server,
                "POST",
                &stale_path,
                "admin",
                Some(r#"{"expected_version":0,"reason":"过期版本"}"#),
                Some("void-stale"),
            )
            .await
            .status,
            StatusCode::CONFLICT
        );
        let documents = assert_ok(
            &request(
                &server,
                "GET",
                "/api/v1/finance/documents",
                "finance_view",
                None,
                None,
            )
            .await,
        );
        let stale = documents
            .as_array()
            .unwrap()
            .iter()
            .find(|document| document["id"] == stale_document.id.to_string())
            .unwrap();
        assert_eq!(stale["status"], "open");
        assert_eq!(stale["version"], 1);
        assert!(server
            .db
            .list_audit_events(
                server.company.tenant_id,
                "finance_document",
                stale_document.id,
            )
            .await
            .unwrap()
            .is_empty());

        let voided = assert_ok(
            &request(
                &server,
                "POST",
                &path,
                "admin",
                Some(body),
                Some("finance-void-success"),
            )
            .await,
        );
        assert_eq!(voided["status"], "void");
        assert_eq!(voided["version"], 2);
        assert_eq!(voided["amount"], "100");
        assert_eq!(voided["settled_amount"], "0");

        let replay = assert_ok(
            &request(
                &server,
                "POST",
                &path,
                "admin",
                Some(body),
                Some("finance-void-success"),
            )
            .await,
        );
        assert_eq!(replay, voided);
        assert_eq!(
            request(
                &server,
                "POST",
                &path,
                "admin",
                Some(r#"{"expected_version":1,"reason":"不同原因"}"#),
                Some("finance-void-success"),
            )
            .await
            .status,
            StatusCode::CONFLICT
        );
        assert_eq!(
            request(
                &server,
                "POST",
                &path,
                "admin",
                Some(r#"{"expected_version":2,"reason":"再次作废"}"#),
                Some("finance-void-again"),
            )
            .await
            .status,
            StatusCode::CONFLICT
        );

        let audits = server
            .db
            .list_audit_events(
                server.company.tenant_id,
                "finance_document",
                server.document_id,
            )
            .await
            .unwrap();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].action, "finance.document_voided");
        assert_eq!(audits[0].actor_user_id, Some(server.admin_user_id));
        assert_eq!(audits[0].detail["reason"], "重复登记，作废");
        assert_eq!(audits[0].detail["previous_version"], 1);
        assert_eq!(audits[0].detail["version"], 2);
        let outbox = server
            .db
            .list_outbox_events(server.company.tenant_id, "finance.document_voided")
            .await
            .unwrap();
        assert_eq!(outbox.len(), 1);
        assert_eq!(
            outbox[0].payload["finance_document_id"],
            server.document_id.to_string()
        );
        assert_eq!(outbox[0].payload["reason"], "重复登记，作废");

        let partial = insert_document(
            &server,
            "FIN-PARTIAL-VOID",
            100,
            30,
            FinanceStatus::PartiallySettled,
        )
        .await;
        let settled = insert_document(
            &server,
            "FIN-SETTLED-VOID",
            100,
            100,
            FinanceStatus::Settled,
        )
        .await;
        let credit = insert_document(&server, "FIN-CREDIT-VOID", -10, 0, FinanceStatus::Open).await;
        for (document, key) in [
            (partial, "void-partial"),
            (settled, "void-settled"),
            (credit, "void-credit"),
        ] {
            let path = format!("/api/v1/finance/documents/{}/void", document.id);
            let body = format!(r#"{{"expected_version":1,"reason":"不允许的作废"}}"#,);
            assert_eq!(
                request(&server, "POST", &path, "admin", Some(&body), Some(key),)
                    .await
                    .status,
                StatusCode::CONFLICT
            );
            assert!(server
                .db
                .list_audit_events(server.company.tenant_id, "finance_document", document.id,)
                .await
                .unwrap()
                .is_empty());
        }

        let today = today.to_string();
        let tomorrow = tomorrow.to_string();
        let today_aging = assert_ok(
            &request(
                &server,
                "GET",
                &format!("/api/v1/finance/aging?as_of={today}"),
                "finance_view",
                None,
                None,
            )
            .await,
        );
        // 主单据已在本测试前半段被作废；作废单据不属于未核销账龄项目。
        // 作废发生在今天，早于 as_of=today/tomorrow 的快照边界，时点还原不会
        // 把它恢复为 Open，因此两个快照都不应包含它。
        assert!(!today_aging["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["document"]["id"] == server.document_id.to_string()));
        let tomorrow_aging = assert_ok(
            &request(
                &server,
                "GET",
                &format!("/api/v1/finance/aging?as_of={tomorrow}"),
                "finance_view",
                None,
                None,
            )
            .await,
        );
        assert!(!tomorrow_aging["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["document"]["id"] == server.document_id.to_string()));
    }

    #[tokio::test]
    async fn finance_list_and_export_require_independent_finance_view() {
        let server = spawn_server().await;

        for role in [
            "sales",
            "warehouse",
            "finance_payment_only",
            "finance_reversal_only",
            "finance_manage_only",
        ] {
            assert_forbidden(
                &request(
                    &server,
                    "GET",
                    "/api/v1/finance/documents",
                    role,
                    None,
                    None,
                )
                .await,
            );
            assert_forbidden(
                &request(&server, "GET", "/api/v1/export/finance", role, None, None).await,
            );
        }
        assert!(!server.export_dir.exists());

        for role in ["finance_view", "finance", "manager", "admin"] {
            let documents = assert_ok(
                &request(
                    &server,
                    "GET",
                    "/api/v1/finance/documents",
                    role,
                    None,
                    None,
                )
                .await,
            );
            assert_eq!(documents.as_array().unwrap().len(), 1);
            assert_eq!(documents[0]["document_no"], "FIN-TEST-001");
            assert_eq!(documents[0]["amount"], "100");

            let exported = assert_ok(
                &request(&server, "GET", "/api/v1/export/finance", role, None, None).await,
            );
            assert_eq!(exported["rows"], 1);
            let export_path = std::path::PathBuf::from(exported["path"].as_str().unwrap());
            assert_eq!(export_path.parent(), Some(server.export_dir.as_path()));
            let csv = std::fs::read_to_string(export_path).unwrap();
            assert!(csv.contains("FIN-TEST-001"));
            assert!(csv.contains("100"));
        }

        std::fs::remove_dir_all(&server.export_dir).unwrap();
    }

    #[tokio::test]
    async fn finance_payment_requires_payment_post_and_records_reconciliation() {
        let server = spawn_server().await;
        let path = format!("/api/v1/finance/documents/{}/payments", server.document_id);
        let body = r#"{"amount":"1","method":"bank","note":null}"#;

        for role in [
            "finance_view",
            "finance_reversal_only",
            "finance_manage_only",
            "sales",
            "warehouse",
        ] {
            assert_forbidden(
                &request(
                    &server,
                    "POST",
                    &path,
                    role,
                    Some(body),
                    Some(&format!("denied-{role}")),
                )
                .await,
            );
        }

        let before = assert_ok(
            &request(
                &server,
                "GET",
                "/api/v1/finance/documents",
                "finance_view",
                None,
                None,
            )
            .await,
        );
        assert_eq!(before[0]["settled_amount"], "0");

        for role in ["finance_payment_only", "finance", "manager", "admin"] {
            let paid = assert_ok(
                &request(
                    &server,
                    "POST",
                    &path,
                    role,
                    Some(body),
                    Some(&format!("allowed-{role}")),
                )
                .await,
            );
            assert_eq!(paid[0]["amount"], "1");
            assert_eq!(paid[1]["status"], "partially_settled");
        }

        let after = assert_ok(
            &request(
                &server,
                "GET",
                "/api/v1/finance/documents",
                "finance",
                None,
                None,
            )
            .await,
        );
        assert_eq!(after[0]["settled_amount"], "4");
    }

    #[tokio::test]
    async fn finance_payment_replays_idempotency_key_and_rejects_mismatch() {
        let server = spawn_server().await;
        let path = format!("/api/v1/finance/documents/{}/payments", server.document_id);
        let body = r#"{"amount":"2","method":"bank","note":null}"#;
        let first = assert_ok(
            &request(
                &server,
                "POST",
                &path,
                "finance",
                Some(body),
                Some("finance-replay"),
            )
            .await,
        );
        let replay = assert_ok(
            &request(
                &server,
                "POST",
                &path,
                "finance",
                Some(body),
                Some("finance-replay"),
            )
            .await,
        );
        assert_eq!(first, replay);
        assert_eq!(first[1]["settled_amount"], "2");

        let mismatch = request(
            &server,
            "POST",
            &path,
            "finance",
            Some(r#"{"amount":"3","method":"bank","note":null}"#),
            Some("finance-replay"),
        )
        .await;
        assert_eq!(mismatch.status, StatusCode::CONFLICT);
        let documents = assert_ok(
            &request(
                &server,
                "GET",
                "/api/v1/finance/documents",
                "finance_view",
                None,
                None,
            )
            .await,
        );
        assert_eq!(documents[0]["settled_amount"], "2");
    }

    #[tokio::test]
    async fn finance_cross_document_payment_reversal_and_aging_routes() {
        let mut server = spawn_server().await;
        for role in ["sales", "warehouse"] {
            assert_forbidden(
                &request(&server, "GET", "/api/v1/finance/payments", role, None, None).await,
            );
            assert_forbidden(
                &request(&server, "GET", "/api/v1/finance/aging", role, None, None).await,
            );
        }
        let as_of = time::OffsetDateTime::now_utc().date().to_string();
        for role in ["finance_view", "finance", "manager", "admin"] {
            let payments = assert_ok(
                &request(&server, "GET", "/api/v1/finance/payments", role, None, None).await,
            );
            assert_eq!(payments.as_array().unwrap().len(), 0);
            let aging = assert_ok(
                &request(
                    &server,
                    "GET",
                    &format!("/api/v1/finance/aging?as_of={as_of}"),
                    role,
                    None,
                    None,
                )
                .await,
            );
            assert_eq!(aging["items"].as_array().unwrap().len(), 1);
            assert_eq!(aging["items"][0]["bucket"], "undated");
        }

        let second = FinanceDocument {
            id: new_id(),
            tenant_id: server.company.tenant_id,
            organization_id: server.company.organization_id,
            document_no: "FIN-TEST-002".into(),
            direction: FinanceDirection::Receivable,
            partner_id: None,
            source_document_type: "sales_order".into(),
            source_document_id: new_id(),
            amount: Money::new(Decimal::from(50), "amount").unwrap(),
            settled_amount: Money::ZERO,
            status: FinanceStatus::Open,
            due_date: Some("2025-01-01".into()),
            version: 1,
        };
        let mut tx = server.db.begin().await.unwrap();
        tx.insert_finance_document(&second).await.unwrap();
        tx.commit().await.unwrap();

        let body = serde_json::json!({
            "allocations": [
                { "finance_document_id": server.document_id, "amount": "20" },
                { "finance_document_id": second.id, "amount": "30" }
            ],
            "method": "bank",
            "note": "跨单收款"
        })
        .to_string();
        assert_eq!(
            request(
                &server,
                "POST",
                "/api/v1/finance/payments",
                "admin",
                Some(&body),
                None
            )
            .await
            .status,
            StatusCode::BAD_REQUEST,
            "跨单收付款必须提供幂等键"
        );
        for role in [
            "finance_view",
            "finance_reversal_only",
            "finance_manage_only",
            "sales",
            "warehouse",
        ] {
            assert_forbidden(
                &request(
                    &server,
                    "POST",
                    "/api/v1/finance/payments",
                    role,
                    Some(&body),
                    Some(&format!("cross-denied-{role}")),
                )
                .await,
            );
        }
        let posted = assert_ok(
            &request(
                &server,
                "POST",
                "/api/v1/finance/payments",
                "admin",
                Some(&body),
                Some("cross-posted"),
            )
            .await,
        );
        assert_eq!(posted["payment"]["amount"], "50");
        assert_eq!(posted["allocations"].as_array().unwrap().len(), 2);
        assert_eq!(posted["documents"].as_array().unwrap().len(), 2);
        let replay = assert_ok(
            &request(
                &server,
                "POST",
                "/api/v1/finance/payments",
                "admin",
                Some(&body),
                Some("cross-posted"),
            )
            .await,
        );
        assert_eq!(posted, replay);
        let mismatch_body = body.replace("\"20\"", "\"21\"");
        assert_eq!(
            request(
                &server,
                "POST",
                "/api/v1/finance/payments",
                "admin",
                Some(&mismatch_body),
                Some("cross-posted"),
            )
            .await
            .status,
            StatusCode::CONFLICT
        );
        let payments = assert_ok(
            &request(
                &server,
                "GET",
                "/api/v1/finance/payments",
                "finance_view",
                None,
                None,
            )
            .await,
        );
        assert_eq!(payments.as_array().unwrap().len(), 1);
        assert_eq!(payments[0][1].as_array().unwrap().len(), 2);

        let limited_role = server
            .db
            .list_roles(server.company.tenant_id)
            .await
            .unwrap()
            .into_iter()
            .find(|role| role.role_code == "finance_limited")
            .unwrap();
        let mut auth_tx = server.db.begin_identity().await.unwrap();
        auth_tx
            .replace_authorization(
                server.company.tenant_id,
                "role",
                limited_role.id,
                &AuthorizationPolicy {
                    data_scopes: vec![
                        DataScopeRule::allow("*", ScopeType::Tenant, None),
                        DataScopeRule::deny(
                            "finance_document",
                            ScopeType::Explicit,
                            Some(second.id.to_string()),
                        ),
                    ],
                    field_permissions: vec![FieldPermissionRule {
                        field: "*".into(),
                        effect: AccessEffect::Allow,
                    }],
                },
            )
            .await
            .unwrap();
        auth_tx.commit().await.unwrap();
        let (limited_token, _) = IdentityService::new(server.db.clone())
            .issue_session(
                server.company.tenant_id,
                server.limited_user_id,
                "受限财务查看".to_string(),
            )
            .await
            .unwrap();
        server.tokens.insert("finance_limited", limited_token);
        let limited_payments = assert_ok(
            &request(
                &server,
                "GET",
                "/api/v1/finance/payments",
                "finance_limited",
                None,
                None,
            )
            .await,
        );
        assert!(
            limited_payments.as_array().unwrap().is_empty(),
            "任一分配单据不可见时不得泄露付款头金额"
        );

        let aging = assert_ok(
            &request(
                &server,
                "GET",
                &format!("/api/v1/finance/aging?as_of={as_of}&direction=receivable"),
                "finance_view",
                None,
                None,
            )
            .await,
        );
        // 账龄口径是未核销余额：原应收 150，跨单核销 50 后剩余 100。
        assert_eq!(aging["receivable_total"], "100");
        assert_eq!(aging["overdue_total"], "20");
        assert_eq!(aging["buckets"]["over_90"], "20");
        let aging_bucket = assert_ok(
            &request(
                &server,
                "GET",
                &format!("/api/v1/finance/aging?as_of={as_of}&bucket=over_90"),
                "finance_view",
                None,
                None,
            )
            .await,
        );
        assert_eq!(aging_bucket["items"].as_array().unwrap().len(), 1);
        assert_eq!(aging_bucket["items"][0]["bucket"], "over_90");
        assert_eq!(
            request(
                &server,
                "GET",
                "/api/v1/finance/aging?as_of=not-a-date",
                "finance_view",
                None,
                None,
            )
            .await
            .status,
            StatusCode::UNPROCESSABLE_ENTITY
        );

        let payment_id = posted["payment"]["id"].as_str().unwrap();
        let reverse_path = format!("/api/v1/finance/payments/{payment_id}/reverse");
        let reverse_body = r#"{"reason":"整笔退款"}"#;
        for role in [
            "finance_view",
            "finance_payment_only",
            "finance_manage_only",
            "sales",
            "warehouse",
        ] {
            assert_forbidden(
                &request(
                    &server,
                    "POST",
                    &reverse_path,
                    role,
                    Some(reverse_body),
                    Some(&format!("cross-reverse-denied-{role}")),
                )
                .await,
            );
        }
        let reversed = assert_ok(
            &request(
                &server,
                "POST",
                &reverse_path,
                "finance_reversal_only",
                Some(reverse_body),
                Some("cross-reversed"),
            )
            .await,
        );
        assert_eq!(reversed["payment"]["reversal_of_id"], payment_id);
        assert!(reversed["allocations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|line| line["amount"].as_str().unwrap().starts_with('-')));
        assert!(reversed["documents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|document| document["settled_amount"] == "0"));
        let reverse_replay = assert_ok(
            &request(
                &server,
                "POST",
                &reverse_path,
                "admin",
                Some(reverse_body),
                Some("cross-reversed"),
            )
            .await,
        );
        assert_eq!(reversed, reverse_replay);
        assert_eq!(
            request(
                &server,
                "POST",
                &reverse_path,
                "admin",
                Some(reverse_body),
                Some("cross-reversed-again"),
            )
            .await
            .status,
            StatusCode::CONFLICT
        );
        let documents = assert_ok(
            &request(
                &server,
                "GET",
                "/api/v1/finance/documents",
                "finance_view",
                None,
                None,
            )
            .await,
        );
        assert!(documents
            .as_array()
            .unwrap()
            .iter()
            .all(|document| document["settled_amount"] == "0"));
    }
}
