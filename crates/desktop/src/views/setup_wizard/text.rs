//! 向导文案。改文案只改这里。

use cablepilot_core::domain::deployment::DeploymentMode;

pub const TITLE: &str = "选择使用方式";
pub const DESCRIPTION: &str = "业务数据只在这台电脑，还是让多台电脑实时共享？";
pub const CONFIRM_TITLE: &str = "确认使用方式";
pub const CONFIRM_DESCRIPTION: &str = "确认后会按所选方式打开工作区；点击前仍可返回修改。";
pub const HELP_TITLE: &str = "帮我判断";
pub const HELP_DESCRIPTION: &str = "回答三个问题，获取建议。推荐不会自动确认。";
pub const ANSWER_ALL: &str = "请回答全部三个问题。";
pub const EXIT: &str = "暂不选择，退出向导";
pub const HELP: &str = "不确定？帮我判断";
pub const BACK: &str = "返回";
pub const BACK_TO_MODIFY: &str = "返回修改";
pub const CONFIRM: &str = "确认并继续";
pub const SELECT: &str = "选择";
pub const SELECTED: &str = "已选择";
pub const SHOW_DETAILS: &str = "查看详细区别";
pub const HIDE_DETAILS: &str = "收起详细区别";
pub const COMPARE_TITLE: &str = "详细区别";

pub struct OptionText {
    pub title: &'static str,
    pub subtitle: &'static str,
    pub limitation: &'static str,
}

pub const SOLO: OptionText = OptionText {
    title: "仅此电脑使用",
    subtitle: "数据保存在这台电脑，不需要服务器，可离线开单。",
    limitation: "其他电脑不会实时共享这份数据。",
};

pub const BUSINESS: OptionText = OptionText {
    title: "多台电脑协作",
    subtitle: "多台电脑共享实时数据，需要服务器和网络。",
    limitation: "断网时，关键业务写入会暂停。",
};

pub const HELP_QUESTIONS: [&str; 3] = [
    "是否有第二台电脑需要查看或修改同一套实时库存和单据？",
    "是否需要两个或更多仓库/门店共享实时数据？",
    "是否需要在家里、外地或不同电脑访问同一套数据？",
];

pub fn recommendation(mode: DeploymentMode) -> &'static str {
    match mode {
        DeploymentMode::Solo => "建议：仅此电脑使用。三个问题均为“否”时，不需要多台电脑实时共享。",
        DeploymentMode::Business => {
            "建议：多台电脑协作。任意一项为“是”，都需要实时共享同一套数据。"
        }
    }
}

pub fn confirmation(mode: DeploymentMode) -> &'static str {
    match mode {
        DeploymentMode::Solo => "确认后将在这台电脑创建业务账套，请按备份提醒配置外部备份。",
        DeploymentMode::Business => "确认后将进入企业服务器和网络配置，连接完成前不能多人共享。",
    }
}

pub fn accessibility_label(mode: DeploymentMode, selected: bool) -> String {
    let option = match mode {
        DeploymentMode::Solo => SOLO,
        DeploymentMode::Business => BUSINESS,
    };
    format!(
        "{}{}。{}。主要限制：{}",
        option.title,
        if selected {
            "，已选择"
        } else {
            "，未选择"
        },
        option.subtitle,
        option.limitation,
    )
}

pub struct ComparisonRow {
    pub label: &'static str,
    pub solo: &'static str,
    pub business: &'static str,
}

pub const COMPARISON: [ComparisonRow; 8] = [
    ComparisonRow {
        label: "使用电脑",
        solo: "当前这一台",
        business: "两台及以上",
    },
    ComparisonRow {
        label: "数据位置",
        solo: "当前电脑",
        business: "企业服务器/受控托管环境",
    },
    ComparisonRow {
        label: "是否需要服务器",
        solo: "不需要",
        business: "需要长期在线服务器",
    },
    ComparisonRow {
        label: "第二台电脑实时看到新库存",
        solo: "不可以",
        business: "可以",
    },
    ComparisonRow {
        label: "本机/网络断开",
        solo: "本机核心业务继续",
        business: "关键业务写操作暂停",
    },
    ComparisonRow {
        label: "谁负责维护",
        solo: "用户维护当前电脑和外部备份",
        business: "企业管理员维护服务器、网络和备份",
    },
    ComparisonRow {
        label: "主要成本",
        solo: "较低",
        business: "服务器/托管和运维成本",
    },
    ComparisonRow {
        label: "以后扩展",
        solo: "可以迁移到多台电脑协作",
        business: "可以扩展终端、仓库和组织",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choice_copy_stays_brief_and_explicit() {
        assert_eq!(TITLE, "选择使用方式");
        assert_eq!(
            DESCRIPTION,
            "业务数据只在这台电脑，还是让多台电脑实时共享？"
        );
        assert_eq!(COMPARISON.len(), 8);
        assert!(SOLO.subtitle.contains("不需要服务器"));
        assert!(BUSINESS.subtitle.contains("需要服务器和网络"));
    }

    #[test]
    fn confirmation_and_recommendation_do_not_display_database_brands() {
        for mode in [DeploymentMode::Solo, DeploymentMode::Business] {
            let copy = confirmation(mode);
            assert!(!copy.contains("SQLite"));
            assert!(!copy.contains("PostgreSQL"));
        }
        assert!(confirmation(DeploymentMode::Solo).contains("外部备份"));
        assert!(confirmation(DeploymentMode::Business).contains("企业服务器和网络配置"));
        assert!(BUSINESS.limitation.contains("断网时，关键业务写入会暂停"));
    }
}
