use axum::Json;
use serde_json::{json, Value};

/// GET /api/v1/health —— 不需要令牌，供负载均衡和运维检查。
pub async fn health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}
