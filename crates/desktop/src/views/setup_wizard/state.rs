//! 向导状态：当前步骤、用户的选择和“帮我判断”的回答。
//!
//! 规则：不预先选中任何方式；必须先选择、再看确认摘要、再点“确认并继续”；退出向导不创建数据库。

use cablepilot_core::domain::deployment::{DecisionAnswers, DeploymentMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardStep {
    /// 展示两种使用方式，等待明确选择。
    Choose,
    /// “帮我判断”三问。
    HelpMeDecide,
    /// 选中后的确认摘要。
    Confirm,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WizardState {
    pub step: WizardStep,
    pub selected: Option<DeploymentMode>,
    pub answers: DecisionAnswers,
    pub details_expanded: bool,
}

impl Default for WizardState {
    fn default() -> Self {
        Self {
            step: WizardStep::Choose,
            selected: None,
            answers: DecisionAnswers::default(),
            details_expanded: false,
        }
    }
}

impl WizardState {
    pub fn select(&mut self, mode: DeploymentMode) {
        self.selected = Some(mode);
        self.step = WizardStep::Confirm;
    }

    pub fn back_to_choose(&mut self) {
        self.step = WizardStep::Choose;
    }

    pub fn open_help(&mut self) {
        self.step = WizardStep::HelpMeDecide;
    }

    pub fn toggle_details(&mut self) {
        self.details_expanded = !self.details_expanded;
    }

    /// 记录“帮我判断”第 `index` 题（0~2）的回答。只给推荐，不替用户选择。
    pub fn set_answer(&mut self, index: usize, yes: bool) {
        let slot = match index {
            0 => &mut self.answers.second_computer_needs_same_data,
            1 => &mut self.answers.multiple_sites_share_stock,
            _ => &mut self.answers.remote_access_needed,
        };
        *slot = Some(yes);
    }

    /// 只有在确认页、且已明确选择时才返回结果。
    pub fn confirm(&self) -> Option<DeploymentMode> {
        match self.step {
            WizardStep::Confirm => self.selected,
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_preselected_and_confirm_needs_explicit_choice() {
        let mut w = WizardState::default();
        assert_eq!(w.selected, None);
        assert_eq!(w.confirm(), None);
        w.select(DeploymentMode::Solo);
        assert_eq!(w.confirm(), Some(DeploymentMode::Solo));
        w.back_to_choose();
        assert_eq!(w.confirm(), None, "返回修改后不能直接确认");
    }

    #[test]
    fn details_are_collapsed_until_requested() {
        let mut w = WizardState::default();
        assert!(!w.details_expanded);
        w.toggle_details();
        assert!(w.details_expanded);
        w.toggle_details();
        assert!(!w.details_expanded);
    }

    #[test]
    fn recommendations_never_choose_or_confirm_for_the_user() {
        let mut w = WizardState::default();
        w.open_help();
        for index in 0..3 {
            w.set_answer(index, false);
        }
        assert_eq!(w.answers.recommendation(), Some(DeploymentMode::Solo));
        assert_eq!(w.selected, None);
        assert_eq!(w.confirm(), None);
        w.set_answer(2, true);
        assert_eq!(w.answers.recommendation(), Some(DeploymentMode::Business));
        assert_eq!(w.selected, None);
        assert_eq!(w.confirm(), None);
        w.back_to_choose();
        assert_eq!(w.step, WizardStep::Choose);
        assert_eq!(w.selected, None);
    }
}
