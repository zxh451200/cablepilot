use crate::auth::Auth;
use crate::error::ApiError;
use crate::routes::require_reel_scope;
use crate::state::AppState;
use axum::extract::State;
use axum::Json;
use cablepilot_core::domain::cutting::{
    propose_cut_plan, CutDemand, CutPlan, CutPolicy, Heuristic, ReelSnapshot,
};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::quantity::Meters;
use rust_decimal::Decimal;
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize)]
pub struct ProposeRequest {
    /// 需求：订单行、每根长度、根数。
    pub demands: Vec<DemandInput>,
    /// 只在这些盘号里选（不传则用当前仓库的全部可用盘）。
    pub reel_ids: Option<Vec<Uuid>>,
    /// 每刀损耗，米。
    pub loss_per_cut_m: Decimal,
    /// 最小可售余料，米。
    pub min_sellable_remnant_m: Decimal,
    /// `best_fit`（余料最少）或 `first_fit`（先进先出）。
    pub heuristic: String,
}

#[derive(Deserialize)]
pub struct DemandInput {
    pub order_line_id: Uuid,
    pub length_m: Decimal,
    pub quantity: u32,
}

/// POST /api/v1/cut-plans/propose —— 计算切割配盘方案（只给方案，不扣库存）。
pub async fn propose(
    State(s): State<AppState>,
    auth: Auth,
    Json(req): Json<ProposeRequest>,
) -> Result<Json<CutPlan>, ApiError> {
    auth.require(permission::INVENTORY_VIEW)?;
    // 1. 组装需求
    let mut demands = Vec::new();
    for item in req.demands {
        demands.push(CutDemand {
            order_line_id: item.order_line_id,
            length: Meters::positive(item.length_m, "length_m")?,
            quantity: item.quantity,
        });
    }

    // 2. 从库存里取候选盘号快照
    let policy = CutPolicy {
        loss_per_cut: Meters::new(req.loss_per_cut_m, "loss_per_cut_m")?,
        min_sellable_remnant: Meters::new(req.min_sellable_remnant_m, "min_sellable_remnant_m")?,
    };
    let heuristic = match req.heuristic.as_str() {
        "first_fit" => Heuristic::FirstFit,
        _ => Heuristic::BestFit,
    };

    if let Some(ids) = &req.reel_ids {
        for reel_id in ids {
            require_reel_scope(&s, &auth.0, *reel_id).await?;
        }
    }
    let warehouses = s.setup.warehouses(s.company.tenant_id).await?;
    let reels = s.inventory.list_reels(s.company.tenant_id).await?;
    let mut snapshots = Vec::new();
    for reel in reels {
        if let Some(ids) = &req.reel_ids {
            if !ids.contains(&reel.id) {
                continue;
            }
        }
        let Some(warehouse) = warehouses
            .iter()
            .find(|warehouse| warehouse.id == reel.warehouse_id)
        else {
            continue;
        };
        if warehouse.tenant_id != s.company.tenant_id
            || warehouse.organization_id != s.company.organization_id
            || !auth.allows_object(
                "reel",
                warehouse.organization_id,
                Some(reel.warehouse_id),
                None,
                &[],
                reel.id,
            )
        {
            continue;
        }
        snapshots.push(ReelSnapshot {
            reel_id: reel.id,
            reel_code: reel.reel_code.clone(),
            available: reel.available_length(),
            location: reel.warehouse_id.to_string(),
            fifo_rank: 0,
        });
    }

    // 3. 计算方案
    let plan = propose_cut_plan(&demands, &snapshots, policy, heuristic)?;
    Ok(Json(plan))
}
