use serde::{Deserialize, Serialize};

fn default_recall_token_budget() -> usize {
    512
}

// ---------------------------------------------------------------------------
// Memory sub-config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub auto_recall: bool,
    pub auto_retain: bool,
    pub recall_limit: usize,
    #[serde(default = "default_recall_token_budget")]
    pub recall_token_budget: usize,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            auto_recall: true,
            auto_retain: true,
            recall_limit: 5,
            recall_token_budget: default_recall_token_budget(),
        }
    }
}
