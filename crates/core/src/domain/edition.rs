use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use time::OffsetDateTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Edition {
    Solo,
    Business,
    Advanced,
}

impl Edition {
    pub fn supports(self, required: Self) -> bool {
        self >= required
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Solo => "Solo",
            Self::Business => "Business",
            Self::Advanced => "Advanced",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct License {
    pub schema_version: u32,
    pub product: String,
    pub edition: Edition,
    pub licensee: String,
    #[serde(default)]
    pub organization_id: Option<uuid::Uuid>,
    #[serde(default)]
    pub valid_until: Option<String>,
    #[serde(default)]
    pub feature_flags: BTreeSet<String>,
}

impl License {
    pub fn parse(json: &str, now: OffsetDateTime) -> Result<Self, String> {
        if json.len() > 65_536 {
            return Err("许可文件超过 64 KiB 限制".to_string());
        }
        let license: Self =
            serde_json::from_str(json).map_err(|_| "许可文件不是有效的 JSON".to_string())?;
        license.validate(now)?;
        Ok(license)
    }

    pub fn validate(&self, now: OffsetDateTime) -> Result<(), String> {
        if self.schema_version != 1 || self.product != "CablePilot" {
            return Err("许可文件的产品或版本不受支持".to_string());
        }
        if self.licensee.trim().is_empty() || self.licensee.len() > 200 {
            return Err("许可接收方无效".to_string());
        }
        for feature in &self.feature_flags {
            if feature.is_empty()
                || feature.len() > 64
                || !feature
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
            {
                return Err("功能开关名称无效".to_string());
            }
        }
        if let Some(valid_until) = &self.valid_until {
            let expiry = time::Date::parse(
                valid_until,
                &time::macros::format_description!("[year]-[month]-[day]"),
            )
            .map_err(|_| "许可有效期必须使用 YYYY-MM-DD".to_string())?;
            if expiry < now.date() {
                return Err("许可已过期".to_string());
            }
        }
        Ok(())
    }

    pub fn allows_feature(&self, feature: &str) -> bool {
        self.feature_flags.contains(feature)
    }

    pub fn is_valid_at(&self, now: OffsetDateTime) -> bool {
        self.validate(now).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn json() -> String {
        r#"{"schema_version":1,"product":"CablePilot","edition":"business","licensee":"示例公司","valid_until":"2026-12-31","feature_flags":["advanced_cutting"]}"#.to_string()
    }

    #[test]
    fn parses_and_validates_local_license() {
        let license = License::parse(&json(), datetime!(2026-11-30 00:00 UTC)).unwrap();
        assert_eq!(license.edition, Edition::Business);
        assert!(license.edition.supports(Edition::Solo));
        assert!(!license.edition.supports(Edition::Advanced));
        assert!(license.allows_feature("advanced_cutting"));
        assert!(!license.allows_feature("unknown_feature"));
    }

    #[test]
    fn rejects_expired_unknown_and_invalid_licenses() {
        assert!(License::parse(&json(), datetime!(2027-01-01 00:00 UTC)).is_err());
        let unknown = json().replace("CablePilot", "Other");
        assert!(License::parse(&unknown, datetime!(2026-11-30 00:00 UTC)).is_err());
        let invalid_feature = json().replace("advanced_cutting", "Bad-Flag");
        assert!(License::parse(&invalid_feature, datetime!(2026-11-30 00:00 UTC)).is_err());
        let unknown_field = json().replace("\"licensee\":", "\"extra\":true,\"licensee\":");
        assert!(License::parse(&unknown_field, datetime!(2026-11-30 00:00 UTC)).is_err());
        assert!(License::parse(&" ".repeat(65_537), datetime!(2026-11-30 00:00 UTC)).is_err());
    }
}
