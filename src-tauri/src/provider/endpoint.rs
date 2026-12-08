use serde::{Deserialize, Serialize};

use crate::converter::sanitize::ModelCapabilities;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub format: String,
    pub endpoint_path: Option<String>,
    pub enabled: bool,
    pub upstream_user_agent: String,
    /// `standard` (static API key, default) or `codex_oauth` (ChatGPT OAuth
    /// channel; bearer token comes from `codex_accounts`, migration 031).
    #[serde(default)]
    pub provider_kind: String,
    /// UI card order (migration 034). Lower values appear first.
    #[serde(default)]
    pub sort_order: i64,
    pub models: Vec<ProviderModel>,
    pub api_keys: Vec<ApiKeyInfo>,
    /// Upstream protocols this provider speaks. The primary row mirrors
    /// `format` / `endpoint_path`; extra rows enable direct passthrough when
    /// the downstream client protocol matches (migration 028).
    #[serde(default)]
    pub protocols: Vec<ProviderProtocol>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderProtocol {
    pub format: String,
    /// Empty/None → use the provider-level `base_url`.
    pub base_url: Option<String>,
    /// Empty/None → the default path for `format`.
    pub endpoint_path: Option<String>,
    pub is_primary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderModel {
    pub id: String,
    pub provider_id: String,
    pub model_name: String,
    pub target_model: Option<String>,
    pub context_window: u64,
    pub enabled: bool,
    pub created_at: String,
    #[serde(default = "ModelCapabilities::permissive")]
    pub capabilities: ModelCapabilities,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKeyInfo {
    pub id: String,
    pub label: String,
    pub is_active: bool,
    pub usage_count: u32,
    pub last_used_at: Option<String>,
    pub created_at: String,
}
