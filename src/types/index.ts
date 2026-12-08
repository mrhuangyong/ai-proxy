export type ProviderFormat = 'completions' | 'responses' | 'anthropic' | 'gemini'

/**
 * Provider credential kind. `standard` = static API key (default);
 * `codex_oauth` = Codex 官方渠道 (ChatGPT OAuth, credential in codex_accounts).
 */
export type ProviderKind = 'standard' | 'codex_oauth'

/** Codex account summary attached to a codex_oauth provider (never carries tokens). */
export interface CodexAccountSummary {
  id: string
  provider_id: string
  chatgpt_account_id: string | null
  email: string | null
  plan_type: string | null
  expires_at: string | null
  last_refresh_at: string | null
  /** Last token-refresh failure reason (migration 033); null when healthy. */
  last_error?: string | null
  /** active | expired | missing (no account bound yet) */
  status: 'active' | 'expired' | 'missing' | string
}

/** Codex OAuth login session status (polled while the browser flow runs). */
export interface CodexLoginStatus {
  status: 'pending' | 'completed' | 'failed'
  /** Present when failed. */
  error?: string
  /** Present when completed (nested; never flatten — summary also has `status`). */
  account?: CodexAccountSummary
}

/** One Codex usage-quota window (e.g. 5h / weekly). Percents may be floats. */
export interface CodexUsageWindow {
  label: string
  limit_window_seconds: number
  used_percent: number
  remaining_percent: number
  reset_at: string | null
  reset_after_seconds: number | null
}

/** Codex usage quota snapshot from GET /api/codex/accounts/:provider_id/usage. */
export interface CodexUsageSnapshot {
  plan_type: string | null
  allowed: boolean
  limit_reached: boolean
  windows: CodexUsageWindow[]
  fetched_at: string
}

/** One upstream protocol a provider speaks (base_url/endpoint optionally override the provider defaults). */
export interface ProviderProtocol {
  format: ProviderFormat
  /** Empty/null → use the provider-level base_url. */
  base_url?: string | null
  /** Empty/null → the default path for the format. */
  endpoint_path?: string | null
  /** Primary protocol = conversion target when the client protocol has no match. */
  is_primary: boolean
}

export interface Provider {
  id: string
  name: string
  base_url: string
  format: ProviderFormat
  endpoint_path?: string | null
  upstream_user_agent?: string
  enabled: boolean
  /** standard (default) | codex_oauth (migration 031) */
  provider_kind?: ProviderKind
  /** UI card order (migration 034). Lower values appear first. */
  sort_order?: number
  /** Present only on codex_oauth providers. */
  codex_account?: CodexAccountSummary | null
  models: ProviderModel[]
  api_keys: ApiKeyInfo[]
  protocols: ProviderProtocol[]
}

export interface ModelCapabilities {
  supports_thinking: boolean
  supports_tools: boolean
  supports_temperature: boolean
  supports_top_p: boolean
  supports_top_k: boolean
  supports_presence_penalty: boolean
  supports_frequency_penalty: boolean
  supports_seed: boolean
  supports_response_format: boolean
  supports_stream_options: boolean
  supports_stop: boolean
  /** When false, Codex gets text-only input_modalities and images are stripped. */
  supports_vision: boolean
  /** Null = do not clamp. */
  max_output_tokens: number | null
  /** When false, the unguarded `extra` passthrough is cleared. */
  extra_passthrough: boolean
}

export interface ProviderModel {
  id: string
  provider_id: string
  model_name: string
  target_model: string | null
  context_window: number
  enabled: boolean
  created_at: string
  capabilities: ModelCapabilities
}

export interface ApiKeyInfo {
  id: string
  label: string
  is_active: boolean
  usage_count: number
  last_used_at: string | null
  created_at: string
}

export interface RequestLog {
  id: number
  request_id: string
  client_format: string
  provider_name: string
  provider_format: string
  model: string
  target_model: string
  stream: boolean
  status_code: number | null
  duration_ms: number | null
  prompt_tokens: number
  completion_tokens: number
  total_tokens: number
  cached_tokens: number
  ttft_ms: number | null
  error_message: string | null
  created_at: string
  final_usage_json?: string | null
  upstream_usage_events_json?: string | null
  client_user_agent?: string | null
  is_passthrough?: boolean
}

export interface UsageSummary {
  model: string
  target_model: string
  provider_name: string
  total_prompt_tokens: number
  total_completion_tokens: number
  total_tokens: number
  total_cost: number
  request_count: number
}

export interface UsageTrendPoint {
  date: string
  model: string
  prompt_tokens: number
  completion_tokens: number
  total_tokens: number
}

export interface InterceptorRule {
  id: string
  name: string
  phase: 'pre' | 'post'
  condition: RuleCondition
  action: RuleAction
  priority: number
  enabled: boolean
}

export type RuleCondition =
  | { type: 'model_matches'; pattern: string }
  | { type: 'path_contains'; substring: string }
  | { type: 'header_exists'; name: string }
  | { type: 'always' }

export type RuleAction =
  | { type: 'replace_model'; model: string }
  | { type: 'set_header'; name: string; value: string }
  | { type: 'remove_header'; name: string }
  | { type: 'inject_system_prompt'; prompt: string }
  | { type: 'override_parameter'; parameter: string; value: unknown }
  | { type: 'filter_response'; patterns: string[] }

export type AppType = 'codex_cli' | 'codex_desktop' | 'claude_cli' | 'claude_desktop' | 'opencode_cli'

export interface AppConfig {
  app_type: AppType
  installed: boolean
  install_path: string | null
  config_path: string | null
  model: string | null
  model_haiku: string | null
  model_sonnet: string | null
  model_opus: string | null
  opencode_models: string[] | null
  /** codex only: models shown in codex's /model picker; empty = all. */
  visible_models: string[] | null
  work_dir: string | null
  proxy_url: string | null
  launched_at: string | null
  status: 'success' | 'config_error' | 'launch_error' | null
}

/** How Codex launch treats ~/.codex/auth.json. */
export type CodexAuthMode = 'apikey' | 'preserve' | 'inject'

export interface LaunchRequest {
  app_type: AppType
  model: string
  model_haiku?: string
  model_sonnet?: string
  model_opus?: string
  models?: string[]
  /** codex only: see AppConfig.visible_models. */
  visible_models?: string[]
  work_dir?: string
  /** codex only: apikey | preserve | inject. */
  codex_auth_mode?: CodexAuthMode
  /** codex only: provider_id of the Codex OAuth account to inject. */
  codex_account_provider_id?: string
}

export interface SetPathRequest {
  install_path: string
}

export type { McpServer, McpAppBinding, McpServerWithBindings, McpAppBindingInput, CreateMcpServerBody, UpdateMcpServerBody, ImportResult, ApplyResult } from './mcp'

export type {
  SkillSource,
  SkillSourceWithCount,
  Skill,
  SkillDetail,
  CreateSkillSourceBody,
  CreateSkillBody,
  UpdateSkillMdBody,
  InstallSkillBody,
  UninstallSkillBody,
  InstallFromUrlBody,
} from './skill'

export type {
  VirtualModel,
  VirtualModelMapping,
  RealModelOption,
  CreateMappingInput,
  CreateVirtualModelBody,
  UpdateVirtualModelBody,
  UpdateMappingBody,
  SetAvailableBody,
  SetStickyBody,
} from './virtualModel'
