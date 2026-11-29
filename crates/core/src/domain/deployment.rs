//! 使用方式（部署模式）决策规则（规格 7.1.1、首次启动向导文案 §4）。
//!
//! 判断标准是“是否有多台电脑共享同一套实时数据”，不是员工人数。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentMode {
    /// 仅此电脑使用，本地 SQLite。
    Solo,
    /// 多台电脑/多人协作，CablePilot Server + PostgreSQL。
    Business,
}

/// “帮我判断”三问的回答。`None` 表示尚未回答。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionAnswers {
    pub second_computer_needs_same_data: Option<bool>,
    pub multiple_sites_share_stock: Option<bool>,
    pub remote_access_needed: Option<bool>,
}

impl DecisionAnswers {
    /// 任意一题回答“是”→ 推荐 Business；三题都回答“否”→ 推荐 Solo；还没答完 → 不推荐。
    pub fn recommendation(&self) -> Option<DeploymentMode> {
        let answers = [
            self.second_computer_needs_same_data,
            self.multiple_sites_share_stock,
            self.remote_access_needed,
        ];

        let mut all_answered_no = true;
        for answer in answers {
            match answer {
                Some(true) => return Some(DeploymentMode::Business),
                Some(false) => {}
                None => all_answered_no = false,
            }
        }

        if all_answered_no {
            Some(DeploymentMode::Solo)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ten_staff_on_one_computer_is_solo() {
        // 员工人数不是输入项：10 人同一台电脑轮班，三问全为“否”。
        let a = DecisionAnswers {
            second_computer_needs_same_data: Some(false),
            multiple_sites_share_stock: Some(false),
            remote_access_needed: Some(false),
        };
        assert_eq!(a.recommendation(), Some(DeploymentMode::Solo));
    }

    #[test]
    fn one_staff_two_computers_is_business() {
        let a = DecisionAnswers {
            second_computer_needs_same_data: Some(true),
            ..Default::default()
        };
        assert_eq!(a.recommendation(), Some(DeploymentMode::Business));
    }

    #[test]
    fn incomplete_answers_give_no_recommendation() {
        let a = DecisionAnswers {
            second_computer_needs_same_data: Some(false),
            ..Default::default()
        };
        assert_eq!(a.recommendation(), None);
    }
}
