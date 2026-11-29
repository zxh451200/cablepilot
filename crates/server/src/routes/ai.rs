use crate::ai_runtime::AiRuntime;
use crate::auth::Auth;
use crate::error::ApiError;
use crate::routes::require_organization;
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::Json;
use cablepilot_core::ai::AiTool;
use cablepilot_core::ai_provider::{AiChatRequest, AiChatResponse};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::services::knowledge::{IndexKnowledgeDocumentCommand, KnowledgeSearchResult};
use serde::Deserialize;
use serde_json::json;

/// GET /api/v1/ai/tools —— 工具目录（schema）。
pub async fn list_tools(auth: Auth) -> Result<Json<Vec<AiTool>>, ApiError> {
    auth.require(permission::AI_INVOKE)?;
    Ok(Json(cablepilot_core::ai::AiToolRegistry::catalog()))
}

#[derive(Deserialize)]
pub struct InvokeRequest {
    tool: String,
    #[serde(default)]
    params: serde_json::Value,
}

/// POST /api/v1/ai/tools/invoke —— 执行工具（权限 + 审计）。
pub async fn invoke_tool(
    State(s): State<AppState>,
    auth: Auth,
    Json(req): Json<InvokeRequest>,
) -> Result<Json<cablepilot_core::ai::AiToolResult>, ApiError> {
    auth.require(permission::AI_INVOKE)?;
    let result = s
        .ai_tools
        .invoke(
            s.company.tenant_id,
            s.company.organization_id,
            &auth.0,
            &req.tool,
            &req.params,
        )
        .await?;
    Ok(Json(result))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatRequest {
    pub request: AiChatRequest,
}

pub async fn chat(
    State(state): State<AppState>,
    axum::Extension(runtime): axum::Extension<AiRuntime>,
    auth: Auth,
    Json(request): Json<ChatRequest>,
) -> Result<Json<AiChatResponse>, ApiError> {
    auth.require(permission::AI_INVOKE)?;
    require_organization(&auth.0, "attachment", state.company.organization_id)?;
    let result = runtime.chat(&request.request).await;
    runtime
        .audit(
            state.company.tenant_id,
            &auth.0,
            "ai.chat.invoked",
            json!({ "success": result.is_ok(), "messages": request.request.messages.len() }),
        )
        .await?;
    Ok(Json(result?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnowledgeIndexRequest {
    pub attachment_id: uuid::Uuid,
    pub title: String,
    pub version: String,
}

pub async fn index_knowledge(
    State(state): State<AppState>,
    axum::Extension(runtime): axum::Extension<AiRuntime>,
    auth: Auth,
    Json(request): Json<KnowledgeIndexRequest>,
) -> Result<Json<cablepilot_core::services::knowledge::KnowledgeDocument>, ApiError> {
    auth.require(permission::AI_INVOKE)?;
    require_organization(&auth.0, "attachment", state.company.organization_id)?;
    let result = runtime
        .index_knowledge(IndexKnowledgeDocumentCommand {
            tenant_id: state.company.tenant_id,
            organization_id: state.company.organization_id,
            actor: auth.0.clone(),
            attachment_id: request.attachment_id,
            title: request.title,
            version: request.version,
        })
        .await;
    runtime
        .audit(
            state.company.tenant_id,
            &auth.0,
            "ai.knowledge.indexed",
            json!({ "attachment_id": request.attachment_id, "success": result.is_ok() }),
        )
        .await?;
    Ok(Json(result?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnowledgeQuery {
    pub query: String,
    pub limit: Option<usize>,
}

pub async fn search_knowledge(
    State(state): State<AppState>,
    axum::Extension(runtime): axum::Extension<AiRuntime>,
    auth: Auth,
    Query(query): Query<KnowledgeQuery>,
) -> Result<Json<Vec<KnowledgeSearchResult>>, ApiError> {
    auth.require(permission::AI_INVOKE)?;
    require_organization(&auth.0, "attachment", state.company.organization_id)?;
    let limit = query.limit.unwrap_or(5);
    let result = runtime
        .search_knowledge(
            state.company.tenant_id,
            state.company.organization_id,
            &auth.0,
            &query.query,
            limit,
        )
        .await;
    runtime
        .audit(
            state.company.tenant_id,
            &auth.0,
            "ai.knowledge.searched",
            json!({ "success": result.is_ok(), "query_chars": query.query.chars().count() }),
        )
        .await?;
    Ok(Json(result?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroundedChatRequest {
    pub query: String,
    pub limit: Option<usize>,
}

pub async fn grounded_chat(
    State(state): State<AppState>,
    axum::Extension(runtime): axum::Extension<AiRuntime>,
    auth: Auth,
    Json(request): Json<GroundedChatRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::AI_INVOKE)?;
    require_organization(&auth.0, "attachment", state.company.organization_id)?;
    let sources = runtime
        .search_knowledge(
            state.company.tenant_id,
            state.company.organization_id,
            &auth.0,
            &request.query,
            request.limit.unwrap_or(5),
        )
        .await?;
    let result = runtime.grounded_chat(&request.query, sources.clone()).await;
    runtime
        .audit(
            state.company.tenant_id,
            &auth.0,
            "ai.grounded_chat.invoked",
            json!({
                "success": result.is_ok(),
                "citations": sources.iter().map(|source| {
                    json!({ "attachment_id": source.attachment_id, "version": source.version, "location": source.page_or_paragraph })
                }).collect::<Vec<_>>()
            }),
        )
        .await?;
    let response = result?;
    Ok(Json(json!({ "response": response, "sources": sources })))
}

pub async fn provider_status(
    axum::Extension(runtime): axum::Extension<AiRuntime>,
    auth: Auth,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require(permission::AI_INVOKE)?;
    Ok(Json(json!({
        "configured": runtime.public_config.is_some(),
        "provider": runtime.public_config,
        "cloud_data_upload": runtime
            .public_config
            .as_ref()
            .is_some_and(cablepilot_core::ai_provider::AiProviderPublicConfig::uploads_data),
    })))
}

pub async fn evaluate(
    axum::Extension(runtime): axum::Extension<AiRuntime>,
    auth: Auth,
) -> Result<Json<cablepilot_core::ai_evaluation::AiEvaluationReport>, ApiError> {
    auth.require(permission::ADMIN_MANAGE)?;
    let report = cablepilot_core::ai_evaluation::run_domain_evaluations();
    runtime
        .audit(
            auth.0.tenant_id,
            &auth.0,
            "ai.evaluation.executed",
            json!({ "passed": report.passed, "failed": report.failed }),
        )
        .await?;
    Ok(Json(report))
}
