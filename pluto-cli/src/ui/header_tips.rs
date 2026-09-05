//! Release-owned session-header tips, validated before a screen is bootstrapped.

use serde::Deserialize;

const BUNDLED_TIPS: &str = include_str!("../../assets/header-tips.json");

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TipFile {
    version: u32,
    tips: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct HeaderTips {
    tips: Vec<String>,
}

impl HeaderTips {
    pub(crate) fn bundled() -> Result<Self, String> {
        Self::parse(BUNDLED_TIPS)
    }

    fn parse(input: &str) -> Result<Self, String> {
        let file: TipFile = serde_json::from_str(input)
            .map_err(|error| format!("invalid bundled header tips: {error}"))?;
        if file.version != 1 {
            return Err(format!(
                "unsupported header tip catalog version {}",
                file.version
            ));
        }
        if file.tips.is_empty() {
            return Err("header tip catalog is empty".to_string());
        }
        if file.tips.iter().any(|tip| tip.trim().is_empty()) {
            return Err("header tip catalog contains a blank tip".to_string());
        }
        Ok(Self { tips: file.tips })
    }

    /// FNV-1a is stable across platform hashers and process executions.
    pub(crate) fn for_session(&self, session_id: &str) -> String {
        let hash = session_id
            .bytes()
            .fold(0xcbf29ce484222325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
            });
        // Reduce before narrowing so the same session selects the same tip
        // on 32-bit and 64-bit hosts. The remainder fits the slice index.
        let index = u128::from(hash) % self.tips.len() as u128;
        #[allow(clippy::cast_possible_truncation)] // index < self.tips.len() <= usize::MAX
        let index = index as usize;
        self.tips[index].clone()
    }
}

#[cfg(test)]
mod tests {
    use super::HeaderTips;
    #[test]
    fn validates_schema_and_selects_stably() {
        let catalog = HeaderTips::parse(r#"{"version":1,"tips":["one","two"]}"#).unwrap();
        assert_eq!(
            catalog.for_session("session"),
            catalog.for_session("session")
        );
        assert!(!catalog.for_session("session").is_empty());
    }
    #[test]
    fn rejects_invalid_catalogs() {
        for input in [
            r#"{"version":2,"tips":["one"]}"#,
            r#"{"version":1,"tips":[]}"#,
            r#"{"version":1,"tips":[" "]}"#,
            r#"{"version":1,"tips":["one"],"extra":true}"#,
            r#"{"version":1}"#,
        ] {
            assert!(HeaderTips::parse(input).is_err(), "{input}");
        }
    }
}
