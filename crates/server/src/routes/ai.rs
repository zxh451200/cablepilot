use crate::auth::Auth;
use crate::error::ApiError;
use crate::state::AppState;
use axum::extract::State;
use axum::Json;
use cablepilot_core::ai::AiTool;
use cablepilot_core::domain::identity::permission;
use serde::Deserialize;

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
