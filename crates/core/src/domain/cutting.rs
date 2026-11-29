//! 切割配盘（规格 27）：把销售需求分配到具体盘号上，输出可解释的方案。
//!
//! 规则：
//! - 一根成品只能来自一盘，不拼接。
//! - 每切一刀多消耗一段端头/锯缝损耗。
//! - 剩余长度低于“最小可售余料”时，这部分算废料。
//! - 结果确定性：同样的输入和算法版本一定得到同样的结果。

use crate::domain::quantity::Meters;
use crate::domain::DomainError;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// 一条需求：某张订单行要多少根、每根多长。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutDemand {
    pub order_line_id: Uuid,
    pub length: Meters,
    pub quantity: u32,
}

/// 候选盘号的可用情况（调用方从库存查出来的快照）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReelSnapshot {
    pub reel_id: Uuid,
    pub reel_code: String,
    /// 可用长度 = 剩余长度 - 已预留长度。
    pub available: Meters,
    pub location: String,
    /// FIFO 顺序，数字越小越早入库。
    pub fifo_rank: u32,
}

/// 切割参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutPolicy {
    /// 每切一刀的端头/锯缝损耗。
    pub loss_per_cut: Meters,
    /// 低于这个长度的剩余部分不算可售余料。
    pub min_sellable_remnant: Meters,
}

/// 一刀的分配结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutAllocation {
    pub order_line_id: Uuid,
    pub reel_id: Uuid,
    pub reel_code: String,
    pub cut_length: Meters,
    pub loss: Meters,
    /// 这一刀切完后盘上还剩多少。
    pub remaining_after: Meters,
}

/// 配盘方案。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutPlan {
    /// `true` 表示所有需求都已安排；`false` 时看 `shortages`。
    pub feasible: bool,
    /// 废料总长度（最后一刀后低于最小可售余料的部分）。
    pub waste_length: Meters,
    /// 可再利用余料总长度。
    pub reusable_remnant_length: Meters,
    /// 用到的盘数。
    pub reel_count: usize,
    /// 需要去几个库位拣货。
    pub pick_location_count: usize,
    pub allocations: Vec<CutAllocation>,
    /// 不能安排的需求及缺口长度。
    pub shortages: Vec<Shortage>,
    /// 给用户看的说明。
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shortage {
    pub order_line_id: Uuid,
    /// 还差几根。
    pub missing_count: u32,
    pub message: String,
}

/// 计算配盘方案。
///
/// `heuristic` 决定候选盘的选择顺序：
/// - `BestFit`：优先用刚好够切的盘（余料最少）。
/// - `FirstFit`：按传入顺序（通常按 FIFO）用第一个够切的盘。
pub fn propose_cut_plan(
    demands: &[CutDemand],
    reels: &[ReelSnapshot],
    policy: CutPolicy,
    heuristic: Heuristic,
) -> Result<CutPlan, DomainError> {
    // 1. 把“数量”展开成一根一根的成品，长的先切（大的先放，余料更整齐）。
    let mut pieces: Vec<(Uuid, Meters)> = Vec::new();
    for demand in demands {
        if demand.length.is_zero() {
            return Err(DomainError::NotPositive {
                field: "demand.length",
            });
        }
        for _ in 0..demand.quantity {
            pieces.push((demand.order_line_id, demand.length));
        }
    }
    pieces.sort_by_key(|piece| std::cmp::Reverse(piece.1.value()));

    // 2. 每次从候选盘里挑一盘。
    let mut remaining: Vec<(usize, Meters)> = Vec::new();
    for (index, reel) in reels.iter().enumerate() {
        remaining.push((index, reel.available));
    }

    let mut allocations: Vec<CutAllocation> = Vec::new();
    let mut shortages: Vec<Shortage> = Vec::new();

    for (order_line_id, length) in pieces {
        let chosen = choose_reel(&remaining, reels, length, policy, heuristic);
        match chosen {
            Some(position) => {
                let (reel_index, available) = remaining[position];
                let reel = &reels[reel_index];
                let consumed = length + policy.loss_per_cut;
                let remaining_after = match available.checked_sub(consumed) {
                    Some(value) => value,
                    None => {
                        return Err(DomainError::BalanceInvariant(
                            "配盘时出现负余量".to_string(),
                        ))
                    }
                };

                allocations.push(CutAllocation {
                    order_line_id,
                    reel_id: reel.reel_id,
                    reel_code: reel.reel_code.clone(),
                    cut_length: length,
                    loss: policy.loss_per_cut,
                    remaining_after,
                });
                remaining[position] = (reel_index, remaining_after);
            }
            None => add_shortage(&mut shortages, order_line_id, "没有可用长度足够的盘"),
        }
    }

    // 3. 统计废料、可售余料、盘数、库位数。
    let mut waste = Meters::ZERO;
    let mut reusable = Meters::ZERO;
    let mut used_reels: Vec<usize> = Vec::new();
    for (reel_index, available) in &remaining {
        let reel = &reels[*reel_index];
        if *available == reel.available {
            continue; // 这盘一根都没切，跳过
        }
        used_reels.push(*reel_index);
        if *available < policy.min_sellable_remnant {
            waste = waste + *available;
        } else {
            reusable = reusable + *available;
        }
    }

    let mut locations: Vec<String> = Vec::new();
    for index in &used_reels {
        let location = reels[*index].location.clone();
        if !locations.contains(&location) {
            locations.push(location);
        }
    }

    let mut notes = Vec::new();
    if !shortages.is_empty() {
        notes.push("有需求没有足够的库存长度，请先采购或允许拼接后再算。".to_string());
    }
    if !waste.is_zero() {
        notes.push(format!("有 {waste} 米低于最小可售余料，计为废料。"));
    }
    notes.push(format!(
        "按 {heuristic} 策略计算；相同输入一定得到相同方案。"
    ));

    Ok(CutPlan {
        feasible: shortages.is_empty(),
        waste_length: waste,
        reusable_remnant_length: reusable,
        reel_count: used_reels.len(),
        pick_location_count: locations.len(),
        allocations,
        shortages,
        notes,
    })
}

/// 候选盘选择策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Heuristic {
    /// 余料最少优先。
    BestFit,
    /// 按传入顺序（FIFO）优先。
    FirstFit,
}

impl std::fmt::Display for Heuristic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Heuristic::BestFit => "最佳适配",
            Heuristic::FirstFit => "先进先出",
        };
        write!(f, "{text}")
    }
}

/// 找出能切 `length` 的最佳候选盘，返回它在 `remaining` 里的下标。
fn choose_reel(
    remaining: &[(usize, Meters)],
    reels: &[ReelSnapshot],
    length: Meters,
    policy: CutPolicy,
    heuristic: Heuristic,
) -> Option<usize> {
    let mut best: Option<usize> = None;

    for position in 0..remaining.len() {
        let (reel_index, available) = remaining[position];
        let needed = length + policy.loss_per_cut;
        if available < needed {
            continue; // 这盘不够切
        }

        let is_first = best.is_none();
        if is_first {
            best = Some(position);
            continue;
        }

        let current = best.unwrap();
        let better = match heuristic {
            Heuristic::BestFit => remaining[position].1 < remaining[current].1,
            Heuristic::FirstFit => {
                reels[reel_index].fifo_rank < reels[remaining[current].0].fifo_rank
            }
        };
        if better {
            best = Some(position);
        }
    }

    best
}

fn add_shortage(shortages: &mut Vec<Shortage>, order_line_id: Uuid, message: &str) {
    for shortage in shortages.iter_mut() {
        if shortage.order_line_id == order_line_id {
            shortage.missing_count += 1;
            return;
        }
    }
    shortages.push(Shortage {
        order_line_id,
        missing_count: 1,
        message: message.to_string(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn meters(text: &str) -> Meters {
        Meters::new(Decimal::from_str(text).unwrap(), "test").unwrap()
    }

    fn policy() -> CutPolicy {
        CutPolicy {
            loss_per_cut: meters("0.5"),
            min_sellable_remnant: meters("5"),
        }
    }

    fn reel(code: &str, available: &str, location: &str, fifo_rank: u32) -> ReelSnapshot {
        ReelSnapshot {
            reel_id: Uuid::now_v7(),
            reel_code: code.to_string(),
            available: meters(available),
            location: location.to_string(),
            fifo_rank,
        }
    }

    fn demand(line: Uuid, length: &str, quantity: u32) -> CutDemand {
        CutDemand {
            order_line_id: line,
            length: meters(length),
            quantity,
        }
    }

    #[test]
    fn exact_single_cut_leaves_zero_remnant() {
        // 一盘 120.5 米，切 120 米，损耗 0.5，正好用完。
        let reels = vec![reel("R1", "120.5", "A-01", 1)];
        let demands = vec![demand(Uuid::now_v7(), "120", 1)];
        let plan = propose_cut_plan(&demands, &reels, policy(), Heuristic::BestFit).unwrap();

        assert!(plan.feasible);
        assert_eq!(plan.allocations.len(), 1);
        assert_eq!(plan.allocations[0].remaining_after, Meters::ZERO);
        assert_eq!(plan.waste_length, Meters::ZERO);
    }

    #[test]
    fn one_reel_cuts_two_pieces() {
        // 300 米切两根 120 米，每刀损耗 0.5：剩余 300 - 241 = 59 米。
        let reels = vec![reel("R1", "300", "A-01", 1)];
        let line = Uuid::now_v7();
        let demands = vec![demand(line, "120", 2)];
        let plan = propose_cut_plan(&demands, &reels, policy(), Heuristic::BestFit).unwrap();

        assert_eq!(plan.allocations.len(), 2);
        assert_eq!(plan.reel_count, 1);
        assert_eq!(plan.pick_location_count, 1);
        assert_eq!(plan.allocations[1].remaining_after, meters("59"));
        assert_eq!(plan.reusable_remnant_length, meters("59"));
    }

    #[test]
    fn huge_demand_is_reported_as_shortage_not_negative() {
        let reels = vec![reel("R1", "100", "A-01", 1)];
        let line = Uuid::now_v7();
        let demands = vec![demand(line, "200", 1)];
        let plan = propose_cut_plan(&demands, &reels, policy(), Heuristic::BestFit).unwrap();

        assert!(!plan.feasible);
        assert!(plan.allocations.is_empty());
        assert_eq!(plan.shortages.len(), 1);
        assert_eq!(plan.shortages[0].missing_count, 1);
    }

    #[test]
    fn shortage_counts_each_missing_piece() {
        let reels = vec![reel("R1", "10", "A-01", 1)];
        let line = Uuid::now_v7();
        // 10 米够切 1 根（每根 9 米 + 0.5 损耗，切完剩 0.5 米），第二根缺。
        let demands = vec![demand(line, "9", 2)];
        let plan = propose_cut_plan(&demands, &reels, policy(), Heuristic::BestFit).unwrap();
        assert!(!plan.feasible);
        assert_eq!(plan.allocations.len(), 1);
        assert_eq!(plan.shortages[0].missing_count, 1);
    }

    #[test]
    fn shortage_counts_when_no_reel_fits() {
        let reels = vec![reel("R1", "8", "A-01", 1)];
        let line = Uuid::now_v7();
        // 8 米连一根（9 + 0.5）都切不了，两根都缺。
        let demands = vec![demand(line, "9", 2)];
        let plan = propose_cut_plan(&demands, &reels, policy(), Heuristic::BestFit).unwrap();
        assert_eq!(plan.shortages[0].missing_count, 2);
    }

    #[test]
    fn short_leftover_becomes_waste() {
        // 105 米切一根 100 米：剩 4.5 米，低于最小可售 5 米，算废料。
        let reels = vec![reel("R1", "105", "A-01", 1)];
        let demands = vec![demand(Uuid::now_v7(), "100", 1)];
        let plan = propose_cut_plan(&demands, &reels, policy(), Heuristic::BestFit).unwrap();

        assert_eq!(plan.waste_length, meters("4.5"));
        assert_eq!(plan.reusable_remnant_length, Meters::ZERO);
    }

    #[test]
    fn best_fit_prefers_the_tighter_reel() {
        let big = reel("BIG", "1000", "A-01", 1);
        let tight = reel("TIGHT", "121", "B-02", 2);
        let reels = vec![big, tight];
        let demands = vec![demand(Uuid::now_v7(), "120", 1)];
        let plan = propose_cut_plan(&demands, &reels, policy(), Heuristic::BestFit).unwrap();
        assert_eq!(plan.allocations[0].reel_code, "TIGHT");
    }

    #[test]
    fn first_fit_follows_fifo_rank() {
        let big = reel("BIG", "1000", "A-01", 1);
        let tight = reel("TIGHT", "121", "B-02", 2);
        let reels = vec![tight, big];
        let demands = vec![demand(Uuid::now_v7(), "120", 1)];
        let plan = propose_cut_plan(&demands, &reels, policy(), Heuristic::FirstFit).unwrap();
        assert_eq!(plan.allocations[0].reel_code, "BIG", "FIFO 应选先入库的盘");
    }

    #[test]
    fn same_input_gives_same_plan() {
        let reels = vec![reel("R1", "300", "A-01", 1), reel("R2", "200", "B-01", 2)];
        let line = Uuid::now_v7();
        let demands = vec![demand(line, "120", 3)];
        let first = propose_cut_plan(&demands, &reels, policy(), Heuristic::BestFit).unwrap();
        let second = propose_cut_plan(&demands, &reels, policy(), Heuristic::BestFit).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn two_locations_are_counted() {
        let reels = vec![reel("R1", "100", "A-01", 1), reel("R2", "100", "B-01", 2)];
        let line = Uuid::now_v7();
        // 每根 60 米，一盘只够切一根，所以两盘都要用。
        let demands = vec![demand(line, "60", 2)];
        let plan = propose_cut_plan(&demands, &reels, policy(), Heuristic::BestFit).unwrap();
        assert_eq!(plan.reel_count, 2);
        assert_eq!(plan.pick_location_count, 2);
    }
}
