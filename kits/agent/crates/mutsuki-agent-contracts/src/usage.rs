use serde::{Deserialize, Serialize};

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_read_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_creation_tokens: u64,
}

impl AgentUsage {
    pub fn new(input_tokens: u64, output_tokens: u64) -> Self {
        Self {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens.saturating_add(output_tokens),
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        }
    }

    pub fn with_cache(
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_creation_tokens: u64,
    ) -> Self {
        Self {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens.saturating_add(output_tokens),
            cache_read_tokens,
            cache_creation_tokens,
        }
    }

    pub fn add(&mut self, other: &AgentUsage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_add(other.cache_creation_tokens);
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        let denominator = self.input_tokens.max(self.cache_read_tokens);
        if denominator == 0 {
            None
        } else {
            Some((self.cache_read_tokens as f64 / denominator as f64).clamp(0.0, 1.0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_three_field_json_deserializes_with_zero_cache_tokens() {
        let legacy = r#"{"input_tokens":120,"output_tokens":30,"total_tokens":150}"#;
        let parsed: AgentUsage = serde_json::from_str(legacy).expect("legacy usage parses");
        assert_eq!(parsed.input_tokens, 120);
        assert_eq!(parsed.output_tokens, 30);
        assert_eq!(parsed.total_tokens, 150);
        assert_eq!(parsed.cache_read_tokens, 0);
        assert_eq!(parsed.cache_creation_tokens, 0);
        assert_eq!(parsed.cache_hit_ratio(), Some(0.0));
        let serialized = serde_json::to_string(&parsed).expect("zero-cache usage serializes");
        assert!(!serialized.contains("cache_read_tokens"));
        assert!(!serialized.contains("cache_creation_tokens"));
    }

    #[test]
    fn usage_accumulates_cache_tokens_and_computes_hit_ratio() {
        let mut total = AgentUsage::default();
        assert_eq!(total.cache_hit_ratio(), None);

        total.add(&AgentUsage::with_cache(100, 20, 80, 20));
        total.add(&AgentUsage::with_cache(100, 10, 60, 0));

        assert_eq!(total.input_tokens, 200);
        assert_eq!(total.output_tokens, 30);
        assert_eq!(total.total_tokens, 230);
        assert_eq!(total.cache_read_tokens, 140);
        assert_eq!(total.cache_creation_tokens, 20);
        assert_eq!(total.cache_hit_ratio(), Some(0.7));
        let serialized = serde_json::to_string(&total).expect("non-zero usage serializes");
        assert!(serialized.contains("\"cache_read_tokens\":140"));
        assert!(serialized.contains("\"cache_creation_tokens\":20"));
        let decoded: AgentUsage = serde_json::from_str(&serialized).expect("round-trips");
        assert_eq!(decoded, total);
    }
}
