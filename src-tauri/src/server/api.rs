use axum::extract::ws::{WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query};
use axum::routing;
use axum::Json;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[cfg(feature = "desktop")]
use crate::apps::handlers;
use crate::converter::generators::anthropic::AnthropicGenerator;
use crate::converter::generators::completions::CompletionsGenerator;
use crate::converter::generators::gemini::GeminiGenerator;
use crate::converter::generators::responses::ResponsesGenerator;
use crate::converter::ir::{ClientFormat, IrContentPart, IrMessage, IrRequest, IrRole};
use crate::converter::parsers::anthropic::AnthropicParser;
use crate::converter::parsers::completions::CompletionsParser;
use crate::converter::parsers::gemini::GeminiParser;
use crate::converter::parsers::responses::ResponsesParser;
use crate::converter::{FormatGenerator, FormatParser};
use crate::db::get_pool;
use crate::get_log_layer;
use crate::key::rotation::{KeyRotation, RotationStrategy};
use crate::key::store::decrypt_api_key;
use crate::key::store::encrypt_api_key;
use crate::logging::store::log_request;
use crate::provider::endpoint::Provider;
use crate::provider::manager::ProviderManager;
use crate::usage::pricing::PricingTable;
use sqlx::Row;

// --- Unified response types ---

#[derive(Serialize)]
pub struct ApiResponse<T: Serialize> {
    pub success: bool,
    pub data: T,
}

#[derive(Serialize)]
pub struct ApiError {
    pub success: bool,
    pub error: String,
}

pub fn ok<T: Serialize>(data: T) -> Json<ApiResponse<T>> {
    Json(ApiResponse {
        success: true,
        data,
    })
}

pub fn err_json(msg: impl Into<String>) -> Json<ApiError> {
    Json(ApiError {
        success: false,
        error: msg.into(),
    })
}

/// Validate a provider name. Rules: ASCII letters/digits plus `-`/`_`, must
/// start with a letter, no spaces or other special characters. This keeps
/// `provider_name/model_name` unambiguous (split on the first `/`).
fn validate_provider_name(name: &str) -> Result<(), Json<ApiError>> {
    let ok = name.len() >= 1
        && name
            .chars()
            .all(|c| c.is_ascii_alphabetic() || c.is_ascii_digit() || c == '-' || c == '_')
        && name
            .chars()
            .next()
            .map(|c| c.is_ascii_alphabetic())
            .unwrap_or(false);
    if ok {
        Ok(())
    } else {
        Err(err_json(
            "供应商名称仅支持英文字母、数字、- 与 _，必须以字母开头",
        ))
    }
}

/// Case-insensitive duplicate check. `exclude_id` skips the provider being
/// edited (the DB UNIQUE constraint is case-sensitive, but routing matches
/// provider names case-insensitively, so we reject case-variants here too).
async fn provider_name_exists(pool: &sqlx::SqlitePool, name: &str, exclude_id: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM providers WHERE name = ? COLLATE NOCASE AND id != ? LIMIT 1",
    )
    .bind(name)
    .bind(exclude_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
        == Some(1)
}

// --- Provider handlers ---

/// Provider plus its Codex account summary (`codex_account` present only for
/// `provider_kind = "codex_oauth"` rows; never contains tokens).
#[derive(Serialize)]
struct ProviderWithCodex {
    #[serde(flatten)]
    provider: Provider,
    #[serde(skip_serializing_if = "Option::is_none")]
    codex_account: Option<crate::codex::store::CodexAccountSummary>,
}

async fn list_providers() -> Result<Json<ApiResponse<Vec<ProviderWithCodex>>>, Json<ApiError>> {
    match ProviderManager::list().await {
        Ok(providers) => {
            let mut out = Vec::with_capacity(providers.len());
            for provider in providers {
                let codex_account = if provider.provider_kind == crate::codex::PROVIDER_KIND_CODEX {
                    crate::codex::store::summary_for_provider(&provider.id)
                        .await
                        .map_err(|e| err_json(e.to_string()))?
                } else {
                    None
                };
                out.push(ProviderWithCodex {
                    provider,
                    codex_account,
                });
            }
            Ok(ok(out))
        }
        Err(e) => {
            tracing::error!("list_providers error: {}", e);
            Err(err_json(e.to_string()))
        }
    }
}

#[derive(Deserialize)]
struct CreateProviderBody {
    name: String,
    base_url: String,
    format: String,
    endpoint_path: Option<String>,
    upstream_user_agent: Option<String>,
    /// Empty is allowed (and expected) for `provider_kind = "codex_oauth"`.
    api_key: String,
    models: Vec<ModelInput>,
    /// `standard` (default) | `codex_oauth` — Codex ChatGPT OAuth channel
    /// whose credential lives in `codex_accounts` (migration 031).
    provider_kind: Option<String>,
    /// Full upstream protocol list (migration 028). When present it replaces
    /// the provider's protocols; the primary row is mirrored onto
    /// `providers.format` / `providers.endpoint_path` for legacy callers.
    /// Omitted → single-protocol behaviour, unchanged.
    protocols: Option<Vec<ProtocolInput>>,
}

/// Normalize the incoming provider kind: the frontend sends the pseudo value
/// `"codex"` for the Codex official option; everything else maps to standard.
fn normalize_provider_kind(kind: Option<&str>) -> &str {
    match kind {
        Some(k) if k == "codex" || k == crate::codex::PROVIDER_KIND_CODEX => {
            crate::codex::PROVIDER_KIND_CODEX
        }
        _ => crate::codex::PROVIDER_KIND_STANDARD,
    }
}

/// One upstream protocol entry ({format, base_url?, endpoint_path?, is_primary}).
#[derive(Deserialize, Clone)]
struct ProtocolInput {
    format: String,
    base_url: Option<String>,
    endpoint_path: Option<String>,
    #[serde(default)]
    is_primary: bool,
}

/// Validate and normalize a protocol list: at least one entry, valid formats,
/// no duplicates, exactly one primary (first entry wins when none is marked).
/// Returns an error string for the API response on failure.
fn normalize_protocols(protocols: &mut [ProtocolInput]) -> Result<(), String> {
    if protocols.is_empty() {
        return Err("至少需要配置一条上游协议".to_string());
    }
    let mut seen = std::collections::HashSet::new();
    for p in protocols.iter() {
        crate::provider::manager::parse_client_format(&p.format)
            .map_err(|_| format!("无效的协议格式: {}", p.format))?;
        if !seen.insert(p.format.as_str()) {
            return Err(format!("协议 '{}' 重复配置", p.format));
        }
    }
    let primary_count = protocols.iter().filter(|p| p.is_primary).count();
    match primary_count {
        0 => protocols[0].is_primary = true,
        1 => {}
        _ => return Err("只能设置一个默认协议".to_string()),
    }
    Ok(())
}

/// Replace a provider's protocol rows and mirror the primary row onto the
/// flat `providers.format` / `providers.endpoint_path` columns.
async fn save_provider_protocols(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
    protocols: &[ProtocolInput],
) -> Result<(), Json<ApiError>> {
    sqlx::query("DELETE FROM provider_protocols WHERE provider_id = ?")
        .bind(provider_id)
        .execute(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;

    let mut primary_format: Option<&str> = None;
    let mut primary_endpoint: Option<String> = None;
    for p in protocols {
        sqlx::query(
            "INSERT INTO provider_protocols (id, provider_id, format, base_url, endpoint_path, is_primary) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(provider_id)
        .bind(&p.format)
        .bind(p.base_url.as_deref().filter(|s| !s.is_empty()))
        .bind(p.endpoint_path.as_deref().filter(|s| !s.is_empty()))
        .bind(p.is_primary as i64)
        .execute(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
        if p.is_primary {
            primary_format = Some(&p.format);
            primary_endpoint = p.endpoint_path.clone().filter(|s| !s.is_empty());
        }
    }

    if let Some(fmt) = primary_format {
        sqlx::query(
            "UPDATE providers SET format = ?, endpoint_path = ?, updated_at = datetime('now') WHERE id = ?",
        )
        .bind(fmt)
        .bind(primary_endpoint)
        .bind(provider_id)
        .execute(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    }
    Ok(())
}

#[derive(Clone, Deserialize)]
struct ModelInput {
    /// Provider-model row id. Present when editing an existing provider's
    /// models so we can UPDATE in place and preserve the row id (which
    /// `virtual_model_mappings` references via FK).
    id: Option<String>,
    model_name: String,
    target_model: Option<String>,
    context_window: Option<i64>,
    /// Per-model capability flags (migration 026). Omitted/partial → defaults
    /// are permissive (everything allowed), so existing callers behave the
    /// same as before.
    #[serde(default)]
    capabilities: Option<CapabilitiesInput>,
}

/// Incoming capability overrides. Every field is optional; `None` keeps the
/// DB column at its permissive default (1, or NULL for `max_output_tokens`).
#[derive(Clone, Deserialize, Default)]
struct CapabilitiesInput {
    supports_thinking: Option<bool>,
    supports_tools: Option<bool>,
    supports_temperature: Option<bool>,
    supports_top_p: Option<bool>,
    supports_top_k: Option<bool>,
    supports_presence_penalty: Option<bool>,
    supports_frequency_penalty: Option<bool>,
    supports_seed: Option<bool>,
    supports_response_format: Option<bool>,
    supports_stream_options: Option<bool>,
    supports_stop: Option<bool>,
    supports_vision: Option<bool>,
    max_output_tokens: Option<i64>,
    extra_passthrough: Option<bool>,
}

async fn create_provider(
    axum::Json(body): axum::Json<CreateProviderBody>,
) -> Result<Json<ApiResponse<String>>, Json<ApiError>> {
    let pool = get_pool().await;
    let id = uuid::Uuid::new_v4().to_string();

    validate_provider_name(&body.name)?;
    if provider_name_exists(&pool, &body.name, "").await {
        return Err(err_json(format!("供应商名称 '{}' 已存在", body.name)));
    }

    let is_codex =
        normalize_provider_kind(body.provider_kind.as_deref()) == crate::codex::PROVIDER_KIND_CODEX;

    // Codex OAuth channels are fixed-shape: official ChatGPT backend over the
    // Responses wire. Ignore caller-supplied base_url/format/endpoint when
    // they would break that contract.
    let (base_url, format, endpoint_path) = if is_codex {
        (
            crate::codex::DEFAULT_BASE_URL.to_string(),
            "responses".to_string(),
            Some(crate::codex::DEFAULT_ENDPOINT_PATH.to_string()),
        )
    } else {
        (
            body.base_url.clone(),
            body.format.clone(),
            body.endpoint_path.clone(),
        )
    };

    let next_sort: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(sort_order), -1) + 1 FROM providers")
            .fetch_one(pool)
            .await
            .map_err(|e| err_json(e.to_string()))?;

    sqlx::query(
        "INSERT INTO providers (id, name, base_url, format, endpoint_path, upstream_user_agent, provider_kind, sort_order) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&body.name)
    .bind(&base_url)
    .bind(&format)
    .bind(&endpoint_path)
    .bind(body.upstream_user_agent.as_deref().unwrap_or(""))
    .bind(normalize_provider_kind(body.provider_kind.as_deref()))
    .bind(next_sort)
    .execute(pool)
    .await
    .map_err(|e| err_json(e.to_string()))?;

    // Codex channels seed the official model slugs when the caller sent none.
    let models = if is_codex && body.models.is_empty() {
        crate::codex::DEFAULT_MODELS
            .iter()
            .map(|slug| ModelInput {
                id: None,
                model_name: slug.to_string(),
                target_model: None,
                context_window: None,
                capabilities: None,
            })
            .collect::<Vec<_>>()
    } else {
        body.models.clone()
    };

    for m in &models {
        let model_id = uuid::Uuid::new_v4().to_string();
        let caps = cap_overrides_for(m.capabilities.as_ref());
        sqlx::query(
            "INSERT INTO provider_models \
             (id, provider_id, model_name, target_model, context_window, \
              supports_thinking, supports_tools, supports_temperature, supports_top_p, supports_top_k, \
              supports_presence_penalty, supports_frequency_penalty, supports_seed, \
              supports_response_format, supports_stream_options, supports_stop, supports_vision, \
              max_output_tokens, extra_passthrough) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&model_id).bind(&id).bind(&m.model_name).bind(&m.target_model).bind(m.context_window.unwrap_or(272000i64))
        .bind(caps.supports_thinking).bind(caps.supports_tools).bind(caps.supports_temperature)
        .bind(caps.supports_top_p).bind(caps.supports_top_k)
        .bind(caps.supports_presence_penalty).bind(caps.supports_frequency_penalty)
        .bind(caps.supports_seed).bind(caps.supports_response_format)
        .bind(caps.supports_stream_options).bind(caps.supports_stop).bind(caps.supports_vision)
        .bind(caps.max_output_tokens).bind(caps.extra_passthrough)
        .execute(pool).await.map_err(|e| err_json(e.to_string()))?;
    }

    if body.api_key.is_empty() && !is_codex {
        return Err(err_json("API Key 不能为空"));
    }
    if !body.api_key.is_empty() {
        let (encrypted, nonce) =
            encrypt_api_key(&body.api_key).map_err(|e| err_json(e.to_string()))?;
        let key_id = uuid::Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO api_keys (id, provider_id, label, encrypted_key, nonce) VALUES (?, ?, ?, ?, ?)")
            .bind(&key_id).bind(&id).bind(&body.name).bind(&encrypted).bind(&nonce.as_slice())
            .execute(pool).await.map_err(|e| err_json(e.to_string()))?;
    }

    if let Some(mut protocols) = body.protocols.clone() {
        normalize_protocols(&mut protocols).map_err(err_json)?;
        save_provider_protocols(pool, &id, &protocols).await?;
    } else if is_codex {
        // Single responses protocol pinned to the official endpoint.
        sqlx::query(
            "INSERT INTO provider_protocols (id, provider_id, format, base_url, endpoint_path, is_primary) VALUES (?, ?, ?, NULL, ?, 1)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&id)
        .bind("responses")
        .bind(crate::codex::DEFAULT_ENDPOINT_PATH)
        .execute(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    } else {
        // Legacy single-protocol create: seed the primary row so
        // provider_protocols stays authoritative for routing.
        sqlx::query(
            "INSERT INTO provider_protocols (id, provider_id, format, base_url, endpoint_path, is_primary) VALUES (?, ?, ?, NULL, ?, 1)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&id)
        .bind(&body.format)
        .bind(body.endpoint_path.as_deref().filter(|s| !s.is_empty()))
        .execute(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    }

    mark_sync_dirty(pool).await;
    Ok(ok(id))
}

#[derive(Deserialize)]
struct UpdateProviderBody {
    name: Option<String>,
    base_url: Option<String>,
    format: Option<String>,
    endpoint_path: Option<Option<String>>,
    upstream_user_agent: Option<String>,
    /// Empty string = unchanged (the edit form echoes the stored key).
    api_key: Option<String>,
    models: Option<Vec<ModelInput>>,
    /// Present → change the provider kind (codex ↔ standard migration).
    provider_kind: Option<String>,
    /// Full protocol list replacement (see `CreateProviderBody`). Omitted →
    /// protocols untouched; the flat format/endpoint_path fields keep working.
    protocols: Option<Vec<ProtocolInput>>,
}

async fn update_provider(
    Path(id): Path<String>,
    axum::Json(body): axum::Json<UpdateProviderBody>,
) -> Result<Json<ApiResponse<()>>, Json<ApiError>> {
    let pool = get_pool().await;

    let current: (String, String, String, Option<String>, String, String) =
        sqlx::query_as("SELECT name, base_url, format, endpoint_path, upstream_user_agent, COALESCE(provider_kind, 'standard') FROM providers WHERE id = ?")
            .bind(&id)
            .fetch_one(pool)
            .await
            .map_err(|e| err_json(e.to_string()))?;

    let name = body.name.unwrap_or(current.0);
    let mut base_url = body.base_url.unwrap_or(current.1);
    let mut format = body.format.clone().unwrap_or(current.2);
    let mut endpoint_path = body.endpoint_path.clone().unwrap_or(current.3);
    let upstream_user_agent = body.upstream_user_agent.unwrap_or(current.4);
    let kind = match body.provider_kind.as_deref() {
        Some(k) => normalize_provider_kind(Some(k)).to_string(),
        None => current.5,
    };
    let is_codex = kind == crate::codex::PROVIDER_KIND_CODEX;
    if is_codex {
        // Re-pin the fixed Codex contract when kind switches to codex_oauth.
        base_url = crate::codex::DEFAULT_BASE_URL.to_string();
        format = "responses".to_string();
        endpoint_path = Some(crate::codex::DEFAULT_ENDPOINT_PATH.to_string());
    }

    validate_provider_name(&name)?;
    if provider_name_exists(&pool, &name, &id).await {
        return Err(err_json(format!("供应商名称 '{}' 已存在", name)));
    }

    sqlx::query("UPDATE providers SET name = ?, base_url = ?, format = ?, endpoint_path = ?, upstream_user_agent = ?, provider_kind = ?, updated_at = datetime('now') WHERE id = ?")
        .bind(&name).bind(&base_url).bind(&format).bind(&endpoint_path).bind(&upstream_user_agent).bind(&kind).bind(&id)
        .execute(pool).await.map_err(|e| err_json(e.to_string()))?;

    if let Some(models) = body.models {
        update_provider_models(pool, &id, &models).await?;
    }

    if let Some(mut protocols) = body.protocols.clone() {
        normalize_protocols(&mut protocols).map_err(err_json)?;
        save_provider_protocols(pool, &id, &protocols).await?;
    } else if body.format.is_some() || body.endpoint_path.is_some() || body.provider_kind.is_some()
    {
        // Legacy flat update without a protocol list: keep the primary row in
        // sync so routing (which prefers provider_protocols) agrees with the
        // flat columns. Drop any non-primary row that would now collide with
        // the new primary format (UNIQUE(provider_id, format)).
        sqlx::query(
            "DELETE FROM provider_protocols WHERE provider_id = ? AND format = ? AND is_primary = 0",
        )
        .bind(&id)
        .bind(&format)
        .execute(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
        sqlx::query(
            "UPDATE provider_protocols SET format = ?, endpoint_path = ? WHERE provider_id = ? AND is_primary = 1",
        )
        .bind(&format)
        .bind(endpoint_path.as_deref().filter(|s| !s.is_empty()))
        .bind(&id)
        .execute(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    }

    if let Some(ref plaintext_key) = body.api_key {
        if !plaintext_key.is_empty() {
            let (encrypted, nonce) =
                encrypt_api_key(plaintext_key).map_err(|e| err_json(e.to_string()))?;
            sqlx::query(
                "UPDATE api_keys SET encrypted_key = ?, nonce = ?, label = ? WHERE provider_id = ?",
            )
            .bind(&encrypted)
            .bind(&nonce.as_slice())
            .bind(&name)
            .bind(&id)
            .execute(pool)
            .await
            .map_err(|e| err_json(e.to_string()))?;
        }
    }

    mark_sync_dirty(pool).await;
    Ok(ok(()))
}

/// Decrypt the provider's stored API key (first row by created_at, mirroring
/// `fetch_api_keys_info` ordering) so the edit form can echo it back.
/// `Ok(None)` when the provider has no key. Read-only: unlike
/// `stored_provider_key`, usage counters are not touched.
async fn get_provider_api_key(
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<Option<String>>>, Json<ApiError>> {
    let pool = get_pool().await;
    let row: Option<(Vec<u8>, Vec<u8>)> =
        sqlx::query_as("SELECT encrypted_key, nonce FROM api_keys WHERE provider_id = ? ORDER BY created_at LIMIT 1")
            .bind(&id)
            .fetch_optional(pool)
            .await
            .map_err(|e| err_json(e.to_string()))?;

    let Some((encrypted_key, nonce)) = row else {
        return Ok(ok(None));
    };
    if nonce.len() != 12 {
        return Err(err_json("已存 API Key 的 Nonce 格式错误"));
    }
    let mut nonce_arr = [0u8; 12];
    nonce_arr.copy_from_slice(&nonce);
    let key = decrypt_api_key(&encrypted_key, &nonce_arr)
        .map_err(|e| err_json(format!("已存 API Key 解密失败: {}", e)))?;
    Ok(ok(Some(key)))
}

/// Diff/upsert a provider's models while preserving existing row ids.
///
/// `virtual_model_mappings.provider_model_id` references `provider_models.id`
/// with `ON DELETE CASCADE`, so we must NOT delete+re-insert rows that are
/// merely being edited — that would wipe their failover mappings. Instead we
/// UPDATE matched rows in place, INSERT genuinely new rows, and only DELETE
/// rows the user actually removed.
async fn update_provider_models(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
    models: &[ModelInput],
) -> Result<(), Json<ApiError>> {
    use std::collections::HashSet;

    // Snapshot existing rows (id, model_name) for this provider.
    let existing: Vec<(String, String)> =
        sqlx::query_as("SELECT id, model_name FROM provider_models WHERE provider_id = ?")
            .bind(provider_id)
            .fetch_all(pool)
            .await
            .map_err(|e| err_json(e.to_string()))?;

    // Validate that any incoming `id` actually belongs to this provider;
    // a foreign id is ignored (treated as a new row) to avoid cross-provider
    // row hijacking.
    let own_ids: HashSet<&str> = existing.iter().map(|(id, _)| id.as_str()).collect();

    // Track which existing rows the client still references; anything not
    // touched here gets deleted below.
    let mut seen_ids: HashSet<&str> = HashSet::new();

    for m in models {
        let caps = cap_overrides_for(m.capabilities.as_ref());
        // Only honour `id` when it belongs to this provider.
        if let Some(ref mid) = m.id {
            if own_ids.contains(mid.as_str()) {
                seen_ids.insert(mid.as_str());
                sqlx::query(
                    "UPDATE provider_models SET model_name = ?, target_model = ?, context_window = ?, \
                     supports_thinking = ?, supports_tools = ?, supports_temperature = ?, supports_top_p = ?, supports_top_k = ?, \
                     supports_presence_penalty = ?, supports_frequency_penalty = ?, supports_seed = ?, \
                     supports_response_format = ?, supports_stream_options = ?, supports_stop = ?, supports_vision = ?, \
                     max_output_tokens = ?, extra_passthrough = ? WHERE id = ? AND provider_id = ?",
                )
                .bind(&m.model_name)
                .bind(&m.target_model)
                .bind(m.context_window.unwrap_or(272000i64))
                .bind(caps.supports_thinking).bind(caps.supports_tools).bind(caps.supports_temperature)
                .bind(caps.supports_top_p).bind(caps.supports_top_k)
                .bind(caps.supports_presence_penalty).bind(caps.supports_frequency_penalty)
                .bind(caps.supports_seed).bind(caps.supports_response_format)
                .bind(caps.supports_stream_options).bind(caps.supports_stop).bind(caps.supports_vision)
                .bind(caps.max_output_tokens).bind(caps.extra_passthrough)
                .bind(mid)
                .bind(provider_id)
                .execute(pool)
                .await
                .map_err(|e| err_json(e.to_string()))?;
                continue;
            }
        }

        // New row. Use ON CONFLICT(provider_id, model_name) so a duplicate
        // model_name (e.g. client omitted id for an existing row) becomes an
        // in-place UPDATE instead of a constraint error.
        let new_id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO provider_models \
             (id, provider_id, model_name, target_model, context_window, \
              supports_thinking, supports_tools, supports_temperature, supports_top_p, supports_top_k, \
              supports_presence_penalty, supports_frequency_penalty, supports_seed, \
              supports_response_format, supports_stream_options, supports_stop, supports_vision, \
              max_output_tokens, extra_passthrough) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(provider_id, model_name) DO UPDATE SET \
               target_model = excluded.target_model, context_window = excluded.context_window, \
               supports_thinking = excluded.supports_thinking, supports_tools = excluded.supports_tools, \
               supports_temperature = excluded.supports_temperature, supports_top_p = excluded.supports_top_p, \
               supports_top_k = excluded.supports_top_k, supports_presence_penalty = excluded.supports_presence_penalty, \
               supports_frequency_penalty = excluded.supports_frequency_penalty, supports_seed = excluded.supports_seed, \
               supports_response_format = excluded.supports_response_format, supports_stream_options = excluded.supports_stream_options, \
               supports_stop = excluded.supports_stop, supports_vision = excluded.supports_vision, \
               max_output_tokens = excluded.max_output_tokens, \
               extra_passthrough = excluded.extra_passthrough",
        )
        .bind(&new_id)
        .bind(provider_id)
        .bind(&m.model_name)
        .bind(&m.target_model)
        .bind(m.context_window.unwrap_or(272000i64))
        .bind(caps.supports_thinking).bind(caps.supports_tools).bind(caps.supports_temperature)
        .bind(caps.supports_top_p).bind(caps.supports_top_k)
        .bind(caps.supports_presence_penalty).bind(caps.supports_frequency_penalty)
        .bind(caps.supports_seed).bind(caps.supports_response_format)
        .bind(caps.supports_stream_options).bind(caps.supports_stop).bind(caps.supports_vision)
        .bind(caps.max_output_tokens).bind(caps.extra_passthrough)
        .execute(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    }

    // Delete rows the user removed. Mappings referencing them are cleaned up
    // by the existing ON DELETE CASCADE — that's the intended behaviour.
    let to_delete: Vec<&str> = own_ids.difference(&seen_ids).copied().collect();
    for did in to_delete {
        sqlx::query("DELETE FROM provider_models WHERE id = ? AND provider_id = ?")
            .bind(did)
            .bind(provider_id)
            .execute(pool)
            .await
            .map_err(|e| err_json(e.to_string()))?;
    }

    Ok(())
}

/// Resolve incoming capability overrides into concrete SQL-bound values.
///
/// `None` (the caller omitted capabilities entirely) → all permissive
/// (booleans = 1, `max_output_tokens` = NULL). Any individual `Option<bool>`
/// left `None` inside `CapabilitiesInput` also falls back to permissive, so a
/// frontend that only toggles one switch does not clobber the rest.
struct CapOverrides {
    supports_thinking: i64,
    supports_tools: i64,
    supports_temperature: i64,
    supports_top_p: i64,
    supports_top_k: i64,
    supports_presence_penalty: i64,
    supports_frequency_penalty: i64,
    supports_seed: i64,
    supports_response_format: i64,
    supports_stream_options: i64,
    supports_stop: i64,
    supports_vision: i64,
    /// None → NULL (no clamp).
    max_output_tokens: Option<i64>,
    extra_passthrough: i64,
}

fn cap_overrides_for(caps: Option<&CapabilitiesInput>) -> CapOverrides {
    fn b(v: Option<bool>) -> i64 {
        v.unwrap_or(true).into()
    }
    match caps {
        None => CapOverrides {
            supports_thinking: 1,
            supports_tools: 1,
            supports_temperature: 1,
            supports_top_p: 1,
            supports_top_k: 1,
            supports_presence_penalty: 1,
            supports_frequency_penalty: 1,
            supports_seed: 1,
            supports_response_format: 1,
            supports_stream_options: 1,
            supports_stop: 1,
            supports_vision: 1,
            max_output_tokens: None,
            extra_passthrough: 1,
        },
        Some(c) => CapOverrides {
            supports_thinking: b(c.supports_thinking),
            supports_tools: b(c.supports_tools),
            supports_temperature: b(c.supports_temperature),
            supports_top_p: b(c.supports_top_p),
            supports_top_k: b(c.supports_top_k),
            supports_presence_penalty: b(c.supports_presence_penalty),
            supports_frequency_penalty: b(c.supports_frequency_penalty),
            supports_seed: b(c.supports_seed),
            supports_response_format: b(c.supports_response_format),
            supports_stream_options: b(c.supports_stream_options),
            supports_stop: b(c.supports_stop),
            supports_vision: b(c.supports_vision),
            max_output_tokens: c.max_output_tokens,
            extra_passthrough: b(c.extra_passthrough),
        },
    }
}

#[derive(Deserialize)]
struct ReorderProvidersBody {
    ids: Vec<String>,
}

async fn reorder_providers(
    axum::Json(body): axum::Json<ReorderProvidersBody>,
) -> Result<Json<ApiResponse<()>>, Json<ApiError>> {
    if body.ids.is_empty() {
        return Err(err_json("ids 不能为空"));
    }

    let pool = get_pool().await;
    let mut tx = pool.begin().await.map_err(|e| err_json(e.to_string()))?;

    for (i, id) in body.ids.iter().enumerate() {
        let result = sqlx::query("UPDATE providers SET sort_order = ? WHERE id = ?")
            .bind(i as i64)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|e| err_json(e.to_string()))?;
        if result.rows_affected() == 0 {
            return Err(err_json(format!("供应商不存在: {}", id)));
        }
    }

    tx.commit().await.map_err(|e| err_json(e.to_string()))?;
    mark_sync_dirty(pool).await;
    Ok(ok(()))
}

async fn delete_provider(Path(id): Path<String>) -> Result<Json<ApiResponse<()>>, Json<ApiError>> {
    let pool = get_pool().await;
    // Explicit account cleanup: SQLite FK cascade only fires with
    // `PRAGMA foreign_keys = ON`, which is not guaranteed here.
    sqlx::query("DELETE FROM codex_accounts WHERE provider_id = ?")
        .bind(&id)
        .execute(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    sqlx::query("DELETE FROM providers WHERE id = ?")
        .bind(&id)
        .execute(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    mark_sync_dirty(pool).await;
    Ok(ok(()))
}

async fn toggle_provider(
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<serde_json::Value>>, Json<ApiError>> {
    match ProviderManager::toggle_enabled(&id).await {
        Ok(new_enabled) => {
            let pool = get_pool().await;
            mark_sync_dirty(pool).await;
            Ok(ok(serde_json::json!({ "enabled": new_enabled })))
        }
        Err(e) => Err(err_json(e.to_string())),
    }
}

// --- Log handlers ---

#[derive(Debug, Clone, Serialize)]
struct LogEntry {
    id: i64,
    request_id: String,
    client_format: String,
    provider_name: String,
    provider_format: String,
    model: String,
    target_model: String,
    stream: bool,
    status_code: Option<i64>,
    duration_ms: Option<i64>,
    prompt_tokens: i64,
    completion_tokens: i64,
    total_tokens: i64,
    cached_tokens: i64,
    ttft_ms: Option<i64>,
    error_message: Option<String>,
    created_at: String,
    final_usage_json: Option<String>,
    upstream_usage_events_json: Option<String>,
    client_user_agent: Option<String>,
    is_passthrough: bool,
}

#[derive(Debug, Deserialize)]
struct LogQuery {
    #[serde(default = "default_page")]
    page: i64,
    #[serde(default = "default_limit")]
    limit: i64,
    model: Option<String>,
    start_date: Option<String>,
    end_date: Option<String>,
}

fn default_page() -> i64 {
    1
}
fn default_limit() -> i64 {
    20
}

#[derive(Serialize)]
struct LogList {
    logs: Vec<LogEntry>,
    total: i64,
}

async fn list_logs(
    Query(query): Query<LogQuery>,
) -> Result<Json<ApiResponse<LogList>>, Json<ApiError>> {
    let pool = get_pool().await;
    let offset = (query.page - 1).max(0) * query.limit;

    let mut conditions: Vec<String> = Vec::new();
    let mut params: Vec<String> = Vec::new();

    if let Some(ref model) = query.model {
        if !model.trim().is_empty() {
            conditions.push("(model LIKE ? OR target_model LIKE ?)".to_string());
            let like = format!("%{}%", model.trim());
            params.push(like.clone());
            params.push(like);
        }
    }

    if let Some(ref start) = query.start_date {
        conditions.push("created_at >= ?".to_string());
        params.push(start.clone());
    }

    if let Some(ref end) = query.end_date {
        if let Ok(d) = chrono::NaiveDate::parse_from_str(end, "%Y-%m-%d") {
            let next = (d + chrono::Duration::days(1))
                .format("%Y-%m-%d")
                .to_string();
            conditions.push("created_at < ?".to_string());
            params.push(next);
        }
    }

    let select_cols = "id, request_id, client_format, provider_name, provider_format, model, target_model, stream, status_code, duration_ms, prompt_tokens, completion_tokens, total_tokens, error_message, cached_tokens, ttft_ms, created_at, final_usage_json, upstream_usage_events_json, client_user_agent, is_passthrough";
    let where_clause = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };

    let count_sql = format!("SELECT COUNT(*) FROM request_logs{}", where_clause);
    let data_sql = format!(
        "SELECT {} FROM request_logs{} ORDER BY id DESC LIMIT ? OFFSET ?",
        select_cols, where_clause
    );

    let mut count_q = sqlx::query_as::<_, (i64,)>(&count_sql);
    let mut data_q = sqlx::query(&data_sql);

    for p in &params {
        count_q = count_q.bind(p);
        data_q = data_q.bind(p);
    }
    data_q = data_q.bind(query.limit).bind(offset);

    let total: (i64,) = count_q
        .fetch_one(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    let rows = data_q
        .fetch_all(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;

    let logs = rows
        .into_iter()
        .map(|row| LogEntry {
            id: row.get(0),
            request_id: row.get(1),
            client_format: row.get(2),
            provider_name: row.get(3),
            provider_format: row.get(4),
            model: row.get(5),
            target_model: row.get(6),
            stream: row.get::<i32, _>(7) != 0,
            status_code: row.get(8),
            duration_ms: row.get(9),
            prompt_tokens: row.get::<Option<i64>, _>(10).unwrap_or(0),
            completion_tokens: row.get::<Option<i64>, _>(11).unwrap_or(0),
            total_tokens: row.get::<Option<i64>, _>(12).unwrap_or(0),
            error_message: row.get(13),
            cached_tokens: row.get::<Option<i64>, _>(14).unwrap_or(0),
            ttft_ms: row.get(15),
            created_at: row.get(16),
            final_usage_json: row.get(17),
            upstream_usage_events_json: row.get(18),
            client_user_agent: row.get(19),
            is_passthrough: row.get::<i32, _>(20) != 0,
        })
        .collect();

    Ok(ok(LogList {
        logs,
        total: total.0,
    }))
}

async fn get_log(Path(id): Path<i64>) -> Result<Json<ApiResponse<LogEntry>>, Json<ApiError>> {
    let pool = get_pool().await;
    let row = sqlx::query(
        "SELECT id, request_id, client_format, provider_name, provider_format, model, target_model, stream, status_code, duration_ms, prompt_tokens, completion_tokens, total_tokens, error_message, cached_tokens, ttft_ms, created_at, final_usage_json, upstream_usage_events_json, client_user_agent, is_passthrough FROM request_logs WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool).await.map_err(|e| err_json(e.to_string()))?;

    Ok(ok(LogEntry {
        id: row.get(0),
        request_id: row.get(1),
        client_format: row.get(2),
        provider_name: row.get(3),
        provider_format: row.get(4),
        model: row.get(5),
        target_model: row.get(6),
        stream: row.get::<i32, _>(7) != 0,
        status_code: row.get(8),
        duration_ms: row.get(9),
        prompt_tokens: row.get::<Option<i64>, _>(10).unwrap_or(0),
        completion_tokens: row.get::<Option<i64>, _>(11).unwrap_or(0),
        total_tokens: row.get::<Option<i64>, _>(12).unwrap_or(0),
        error_message: row.get(13),
        cached_tokens: row.get::<Option<i64>, _>(14).unwrap_or(0),
        ttft_ms: row.get(15),
        created_at: row.get(16),
        final_usage_json: row.get(17),
        upstream_usage_events_json: row.get(18),
        client_user_agent: row.get(19),
        is_passthrough: row.get::<i32, _>(20) != 0,
    }))
}

async fn clear_logs() -> Result<Json<ApiResponse<serde_json::Value>>, Json<ApiError>> {
    let pool = get_pool().await;
    sqlx::query("DELETE FROM request_logs")
        .execute(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(serde_json::json!({ "deleted": true })))
}

// --- Usage handlers ---

#[derive(Debug, Clone, Serialize)]
struct UsageStat {
    model: String,
    target_model: String,
    provider_name: String,
    prompt_tokens: i64,
    completion_tokens: i64,
    total_tokens: i64,
    cached_tokens: i64,
    cost_estimate: f64,
    request_count: i64,
}

#[derive(Debug, Clone, Serialize)]
struct UsageSummary {
    stats: Vec<UsageStat>,
    total_cost: f64,
    total_requests: i64,
}

#[derive(Deserialize)]
struct UsageQuery {
    #[serde(default = "default_days")]
    days: i64,
    /// Day offset for the `days == 1` branch: 0 = today, 1 = yesterday, etc.
    #[serde(default)]
    offset: i64,
}

fn default_days() -> i64 {
    7
}

async fn get_usage(
    Query(query): Query<UsageQuery>,
) -> Result<Json<ApiResponse<UsageSummary>>, Json<ApiError>> {
    let pool = get_pool().await;
    let (sql, param): (&str, String) = if query.days == 1 {
        // Single-day branch supports an offset (0 = today, 1 = yesterday, ...).
        ("SELECT model, target_model, provider_name, \
         SUM(prompt_tokens), SUM(completion_tokens), SUM(total_tokens), COUNT(*), SUM(cached_tokens) \
         FROM request_logs \
         WHERE date(created_at, 'localtime') = date('now', 'localtime', ?) AND status_code = 200 \
         GROUP BY model, target_model, provider_name \
         ORDER BY SUM(total_tokens) DESC", format!("-{} day", query.offset))
    } else {
        ("SELECT model, target_model, provider_name, \
         SUM(prompt_tokens), SUM(completion_tokens), SUM(total_tokens), COUNT(*), SUM(cached_tokens) \
         FROM request_logs \
         WHERE created_at >= datetime('now', 'localtime', ? || ' days') AND status_code = 200 \
         GROUP BY model, target_model, provider_name \
         ORDER BY SUM(total_tokens) DESC", format!("-{}", query.days))
    };
    let rows: Vec<(String, String, String, i64, i64, i64, i64, i64)> = sqlx::query_as(sql)
        .bind(&param)
        .fetch_all(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;

    let pricing = PricingTable::default();
    let mut total_cost = 0.0;
    let mut total_requests = 0i64;
    let stats: Vec<UsageStat> = rows
        .into_iter()
        .map(
            |(
                model,
                target_model,
                provider_name,
                prompt_tokens,
                completion_tokens,
                total_tokens,
                request_count,
                cached_tokens,
            )| {
                // Price by the actual model consumed upstream (target_model), falling back to model.
                let cost_model = if target_model.is_empty() {
                    &model
                } else {
                    &target_model
                };
                let cost_estimate =
                    pricing.get_cost(cost_model, prompt_tokens as u32, completion_tokens as u32);
                total_cost += cost_estimate;
                total_requests += request_count;
                UsageStat {
                    model,
                    target_model,
                    provider_name,
                    prompt_tokens,
                    completion_tokens,
                    total_tokens,
                    cached_tokens,
                    cost_estimate,
                    request_count,
                }
            },
        )
        .collect();

    Ok(ok(UsageSummary {
        stats,
        total_cost,
        total_requests,
    }))
}

#[derive(Debug, Clone, Serialize)]
struct UsageTrendPoint {
    date: String,
    model: String,
    prompt_tokens: i64,
    completion_tokens: i64,
    total_tokens: i64,
}

async fn get_usage_trend(
    Query(query): Query<UsageQuery>,
) -> Result<Json<ApiResponse<Vec<UsageTrendPoint>>>, Json<ApiError>> {
    let pool = get_pool().await;
    let (sql, param): (&str, String) = if query.days == 1 {
        ("SELECT strftime('%H:00', created_at, 'localtime'), target_model, SUM(prompt_tokens), SUM(completion_tokens), SUM(total_tokens) \
         FROM request_logs \
         WHERE date(created_at, 'localtime') = date('now', 'localtime') AND status_code = 200 \
         GROUP BY strftime('%H:00', created_at, 'localtime'), target_model \
         ORDER BY strftime('%H:00', created_at, 'localtime') ASC, target_model ASC", String::new())
    } else {
        ("SELECT DATE(created_at, 'localtime'), target_model, SUM(prompt_tokens), SUM(completion_tokens), SUM(total_tokens) \
         FROM request_logs WHERE created_at >= datetime('now', 'localtime', ? || ' days') AND status_code = 200 \
         GROUP BY DATE(created_at, 'localtime'), target_model ORDER BY DATE(created_at, 'localtime') ASC, target_model ASC", format!("-{}", query.days))
    };
    let rows: Vec<(String, String, i64, i64, i64)> = if query.days == 1 {
        sqlx::query_as(sql)
            .fetch_all(pool)
            .await
            .map_err(|e| err_json(e.to_string()))?
    } else {
        sqlx::query_as(sql)
            .bind(&param)
            .fetch_all(pool)
            .await
            .map_err(|e| err_json(e.to_string()))?
    };

    Ok(ok(rows
        .into_iter()
        .map(
            |(date, model, prompt_tokens, completion_tokens, total_tokens)| UsageTrendPoint {
                date,
                model,
                prompt_tokens,
                completion_tokens,
                total_tokens,
            },
        )
        .collect()))
}

async fn clear_usage() -> Result<Json<ApiResponse<serde_json::Value>>, Json<ApiError>> {
    let pool = get_pool().await;
    sqlx::query("DELETE FROM request_logs")
        .execute(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(serde_json::json!({ "deleted": true })))
}

// --- Rule handlers ---

use crate::interceptor::rules::InterceptorRule;

async fn list_rules() -> Result<Json<ApiResponse<Vec<InterceptorRule>>>, Json<ApiError>> {
    let pool = get_pool().await;
    let rows: Vec<(String, String, String, String, String, String, i64, i64)> = sqlx::query_as(
        "SELECT id, name, phase, rule_type, condition_json, action_json, priority, enabled FROM interceptor_rules ORDER BY priority DESC",
    )
    .fetch_all(pool).await.map_err(|e| err_json(e.to_string()))?;

    use crate::interceptor::rules::{RuleAction, RuleCondition, RulePhase};
    let rules: Vec<InterceptorRule> = rows
        .into_iter()
        .map(
            |(id, name, phase, _rule_type, condition_json, action_json, priority, enabled)| {
                let rule_phase = RulePhase::from_str(&phase).unwrap_or(RulePhase::Pre);
                let condition: RuleCondition =
                    serde_json::from_str(&condition_json).unwrap_or(RuleCondition::Always);
                let action: RuleAction =
                    serde_json::from_str(&action_json).unwrap_or(RuleAction::SetHeader {
                        name: "x-no-op".into(),
                        value: "true".into(),
                    });
                InterceptorRule {
                    id,
                    name,
                    phase: rule_phase,
                    condition,
                    action,
                    priority,
                    enabled: enabled != 0,
                }
            },
        )
        .collect();

    Ok(ok(rules))
}

#[derive(Deserialize)]
struct CreateRuleBody {
    name: String,
    phase: String,
    condition: serde_json::Value,
    action: serde_json::Value,
    priority: Option<i64>,
    enabled: Option<bool>,
}

async fn create_rule(
    axum::Json(body): axum::Json<CreateRuleBody>,
) -> Result<Json<ApiResponse<InterceptorRule>>, Json<ApiError>> {
    let pool = get_pool().await;
    let id = uuid::Uuid::new_v4().to_string();
    let priority = body.priority.unwrap_or(0);
    let enabled = body.enabled.unwrap_or(true) as i32;

    let condition_json =
        serde_json::to_string(&body.condition).map_err(|e| err_json(e.to_string()))?;
    let action_json = serde_json::to_string(&body.action).map_err(|e| err_json(e.to_string()))?;

    sqlx::query(
        "INSERT INTO interceptor_rules (id, name, phase, rule_type, condition_json, action_json, priority, enabled) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id).bind(&body.name).bind(&body.phase).bind("custom")
    .bind(&condition_json).bind(&action_json).bind(priority).bind(enabled)
    .execute(pool).await.map_err(|e| err_json(e.to_string()))?;

    use crate::interceptor::rules::{RuleAction, RuleCondition, RulePhase};
    let rule_phase = RulePhase::from_str(&body.phase).unwrap_or(RulePhase::Pre);
    let condition: RuleCondition =
        serde_json::from_value(body.condition).unwrap_or(RuleCondition::Always);
    let action: RuleAction = serde_json::from_value(body.action).unwrap_or(RuleAction::SetHeader {
        name: "x-no-op".into(),
        value: "true".into(),
    });

    mark_sync_dirty(pool).await;
    Ok(ok(InterceptorRule {
        id,
        name: body.name,
        phase: rule_phase,
        condition,
        action,
        priority,
        enabled: enabled != 0,
    }))
}

#[derive(Deserialize)]
struct UpdateRuleBody {
    name: Option<String>,
    phase: Option<String>,
    condition: Option<serde_json::Value>,
    action: Option<serde_json::Value>,
    priority: Option<i64>,
    enabled: Option<bool>,
}

async fn update_rule(
    Path(id): Path<String>,
    axum::Json(body): axum::Json<UpdateRuleBody>,
) -> Result<Json<ApiResponse<()>>, Json<ApiError>> {
    let pool = get_pool().await;
    let current: (String, String, String, String, i64, i64) = sqlx::query_as(
        "SELECT name, phase, condition_json, action_json, priority, enabled FROM interceptor_rules WHERE id = ?",
    ).bind(&id).fetch_one(pool).await.map_err(|e| err_json(e.to_string()))?;

    let name = body.name.unwrap_or(current.0);
    let phase = body.phase.unwrap_or(current.1);
    let condition_json = body
        .condition
        .map(|c| serde_json::to_string(&c).unwrap_or_default())
        .unwrap_or(current.2);
    let action_json = body
        .action
        .map(|a| serde_json::to_string(&a).unwrap_or_default())
        .unwrap_or(current.3);
    let priority = body.priority.unwrap_or(current.4);
    let enabled = body.enabled.map(|e| e as i32).unwrap_or(current.5 as i32);

    sqlx::query(
        "UPDATE interceptor_rules SET name = ?, phase = ?, condition_json = ?, action_json = ?, priority = ?, enabled = ? WHERE id = ?",
    ).bind(&name).bind(&phase).bind(&condition_json).bind(&action_json).bind(priority).bind(enabled).bind(&id)
    .execute(pool).await.map_err(|e| err_json(e.to_string()))?;

    mark_sync_dirty(pool).await;
    Ok(ok(()))
}

async fn delete_rule(Path(id): Path<String>) -> Result<Json<ApiResponse<()>>, Json<ApiError>> {
    let pool = get_pool().await;
    sqlx::query("DELETE FROM interceptor_rules WHERE id = ?")
        .bind(&id)
        .execute(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    mark_sync_dirty(pool).await;
    Ok(ok(()))
}

// --- Settings handlers ---

#[derive(Serialize)]
struct Settings {
    http_port: String,
    upstream_max_retries: String,
    upstream_retry_backoff_base_ms: String,
    log_retention_days: String,
    record_request_body: String,
    proxy_auth_enabled: String,
    proxy_auth_key: String,
    request_timeout: String,
    connect_timeout: String,
    max_request_body_mb: String,
    codex_preserve_auth: String,
    /// `apikey` | `preserve` | `inject` — preferred over `codex_preserve_auth`.
    codex_auth_mode: String,
    /// provider_id of the Codex OAuth account used for inject mode.
    codex_inject_provider_id: String,
    extract_system_from_messages: String,
    upstream_invisible_retry_mode: String,
    upstream_invisible_retry_total_timeout_secs: String,
    upstream_invisible_retry_buffer_limit_mb: String,
    upstream_user_agent: String,
    passthrough_enabled: String,
}

async fn get_settings() -> Result<Json<ApiResponse<Settings>>, Json<ApiError>> {
    let pool = get_pool().await;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT key, value FROM settings WHERE key IN ('http_port', 'log_retention_days', 'record_request_body', 'proxy_auth_enabled', 'proxy_auth_key', 'request_timeout', 'connect_timeout', 'max_request_body_mb', 'codex_preserve_auth', 'codex_auth_mode', 'codex_inject_provider_id', 'upstream_max_retries', 'upstream_retry_backoff_base_ms', 'extract_system_from_messages', 'upstream_invisible_retry_mode', 'upstream_invisible_retry_total_timeout_secs', 'upstream_invisible_retry_buffer_limit_mb', 'upstream_user_agent', 'passthrough_enabled')"
    ).fetch_all(pool).await.map_err(|e| err_json(e.to_string()))?;

    let map: HashMap<String, String> = rows.into_iter().collect();
    let preserve_auth = map
        .get("codex_preserve_auth")
        .cloned()
        .unwrap_or_else(|| "false".into());
    let auth_mode = map
        .get("codex_auth_mode")
        .cloned()
        .filter(|s| matches!(s.as_str(), "apikey" | "preserve" | "inject"))
        .unwrap_or_else(|| {
            if preserve_auth == "true" {
                "preserve".into()
            } else {
                "apikey".into()
            }
        });
    Ok(ok(Settings {
        http_port: map
            .get("http_port")
            .cloned()
            .unwrap_or_else(|| crate::server::default_http_port().to_string()),
        log_retention_days: map
            .get("log_retention_days")
            .cloned()
            .unwrap_or_else(|| "30".into()),
        record_request_body: map
            .get("record_request_body")
            .cloned()
            .unwrap_or_else(|| "false".into()),
        proxy_auth_enabled: map
            .get("proxy_auth_enabled")
            .cloned()
            .unwrap_or_else(|| "false".into()),
        proxy_auth_key: map.get("proxy_auth_key").cloned().unwrap_or_default(),
        request_timeout: map
            .get("request_timeout")
            .cloned()
            .unwrap_or_else(|| "1200".into()),
        connect_timeout: map
            .get("connect_timeout")
            .cloned()
            .unwrap_or_else(|| "30".into()),
        max_request_body_mb: map
            .get("max_request_body_mb")
            .cloned()
            .unwrap_or_else(|| crate::server::handlers::DEFAULT_MAX_REQUEST_BODY_MB.to_string()),
        codex_preserve_auth: preserve_auth,
        codex_auth_mode: auth_mode,
        codex_inject_provider_id: map
            .get("codex_inject_provider_id")
            .cloned()
            .unwrap_or_default(),
        upstream_max_retries: map
            .get("upstream_max_retries")
            .cloned()
            .unwrap_or_else(|| "10".into()),
        upstream_retry_backoff_base_ms: map
            .get("upstream_retry_backoff_base_ms")
            .cloned()
            .unwrap_or_else(|| "500".into()),
        extract_system_from_messages: map
            .get("extract_system_from_messages")
            .cloned()
            .unwrap_or_else(|| "true".into()),
        upstream_invisible_retry_mode: map
            .get("upstream_invisible_retry_mode")
            .cloned()
            .unwrap_or_else(|| "pre_first_token".into()),
        upstream_invisible_retry_total_timeout_secs: map
            .get("upstream_invisible_retry_total_timeout_secs")
            .cloned()
            .unwrap_or_else(|| "600".into()),
        upstream_invisible_retry_buffer_limit_mb: map
            .get("upstream_invisible_retry_buffer_limit_mb")
            .cloned()
            .unwrap_or_else(|| "32".into()),
        upstream_user_agent: map.get("upstream_user_agent").cloned().unwrap_or_default(),
        passthrough_enabled: map
            .get("passthrough_enabled")
            .cloned()
            .unwrap_or_else(|| "true".into()),
    }))
}

#[derive(Deserialize)]
struct UpdateSettingsBody {
    upstream_max_retries: Option<String>,
    upstream_retry_backoff_base_ms: Option<String>,
    http_port: Option<String>,
    log_retention_days: Option<String>,
    record_request_body: Option<String>,
    proxy_auth_enabled: Option<String>,
    proxy_auth_key: Option<String>,
    request_timeout: Option<String>,
    connect_timeout: Option<String>,
    max_request_body_mb: Option<String>,
    codex_preserve_auth: Option<String>,
    codex_auth_mode: Option<String>,
    codex_inject_provider_id: Option<String>,
    extract_system_from_messages: Option<String>,
    upstream_invisible_retry_mode: Option<String>,
    upstream_invisible_retry_total_timeout_secs: Option<String>,
    upstream_invisible_retry_buffer_limit_mb: Option<String>,
    upstream_user_agent: Option<String>,
    passthrough_enabled: Option<String>,
}

async fn update_settings(
    axum::Json(body): axum::Json<UpdateSettingsBody>,
) -> Result<Json<ApiResponse<()>>, Json<ApiError>> {
    let pool = get_pool().await;
    let updates = [
        ("http_port", body.http_port),
        ("log_retention_days", body.log_retention_days),
        ("record_request_body", body.record_request_body),
        ("proxy_auth_enabled", body.proxy_auth_enabled),
        ("proxy_auth_key", body.proxy_auth_key),
        ("request_timeout", body.request_timeout),
        ("connect_timeout", body.connect_timeout),
        ("max_request_body_mb", body.max_request_body_mb),
        ("codex_preserve_auth", body.codex_preserve_auth),
        ("codex_auth_mode", body.codex_auth_mode),
        ("codex_inject_provider_id", body.codex_inject_provider_id),
        ("upstream_max_retries", body.upstream_max_retries),
        (
            "upstream_retry_backoff_base_ms",
            body.upstream_retry_backoff_base_ms,
        ),
        (
            "extract_system_from_messages",
            body.extract_system_from_messages,
        ),
        (
            "upstream_invisible_retry_mode",
            body.upstream_invisible_retry_mode,
        ),
        (
            "upstream_invisible_retry_total_timeout_secs",
            body.upstream_invisible_retry_total_timeout_secs,
        ),
        (
            "upstream_invisible_retry_buffer_limit_mb",
            body.upstream_invisible_retry_buffer_limit_mb,
        ),
        ("upstream_user_agent", body.upstream_user_agent),
        ("passthrough_enabled", body.passthrough_enabled),
    ];
    for (key, value) in updates {
        if let Some(v) = value {
            sqlx::query("INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
                .bind(key).bind(&v)
                .execute(pool).await.map_err(|e| err_json(e.to_string()))?;
        }
    }
    mark_sync_dirty(pool).await;
    Ok(ok(()))
}

// --- Model test handlers ---

#[derive(Deserialize)]
struct TestModelBody {
    model_name: String,
    provider_id: Option<String>,
}

#[derive(Serialize)]
struct TestModelResult {
    success: bool,
    message: String,
    response_text: Option<String>,
    duration_ms: Option<i64>,
    error: Option<String>,
}

// --- Upstream model list probe ---

#[derive(Deserialize)]
struct ProbeModelsBody {
    /// Edit mode with a blank key field: fall back to the stored key.
    provider_id: Option<String>,
    base_url: String,
    format: String,
    endpoint_path: Option<String>,
    api_key: Option<String>,
    upstream_user_agent: Option<String>,
    /// Frontend hint for the Codex official option (probe is unsupported there).
    provider_kind: Option<String>,
}

#[derive(Serialize)]
struct ProbeModelItem {
    id: String,
    display_name: Option<String>,
}

#[derive(Serialize)]
struct ProbeModelsResult {
    success: bool,
    message: String,
    models: Vec<ProbeModelItem>,
    error: Option<String>,
}

fn probe_fail(message: &str, error: Option<String>) -> Json<ApiResponse<ProbeModelsResult>> {
    ok(ProbeModelsResult {
        success: false,
        message: message.into(),
        models: vec![],
        error,
    })
}

/// Derive the upstream models-list URL from the base URL and the effective
/// chat endpoint path: strip the trailing operation segment (`/v1/chat/completions`
/// -> `/v1`) so custom version prefixes like `/api/v3` also resolve. Falls back
/// to the standard per-format version prefix.
fn probe_models_url(base_url: &str, format: &ClientFormat, endpoint_path: Option<&str>) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let effective = endpoint_path
        .map(str::trim)
        .filter(|p| !p.is_empty() && p.starts_with('/'))
        .map(String::from)
        .unwrap_or_else(|| match format {
            // Same version-less default as `default_path_for_format`; the
            // version segment, when needed, lives in the base URL.
            ClientFormat::Completions => "/chat/completions".into(),
            ClientFormat::Responses => "/v1/responses".into(),
            ClientFormat::Anthropic => "/v1/messages".into(),
            ClientFormat::Gemini => "/v1beta/models/:generateContent".into(),
        });

    let root = match format {
        ClientFormat::Gemini => effective
            .split_once("/models/")
            .map(|(prefix, _)| prefix.to_string())
            .unwrap_or_else(|| "/v1beta".into()),
        _ => [
            "/chat/completions",
            "/completions",
            "/responses",
            "/messages",
        ]
        .iter()
        .find_map(|suffix| effective.strip_suffix(suffix))
        .map(str::to_string)
        .unwrap_or_else(|| "/v1".into()),
    };
    crate::provider::manager::join_base_url_and_path(base, &format!("{root}/models"))
}

/// Decrypt the provider's next rotated key for management-side upstream calls.
/// Ok(None) when no provider id was given.
async fn stored_provider_key(
    provider_id: Option<&str>,
) -> Result<Option<String>, (String, String)> {
    let pid = match provider_id {
        Some(p) => p,
        None => return Ok(None),
    };
    let selected = KeyRotation::get_next_key(pid, &RotationStrategy::LeastUsed)
        .await
        .map_err(|e| ("未找到可用的 API Key".into(), e.to_string()))?;
    if selected.nonce.len() != 12 {
        return Err((
            "已存 API Key 的 Nonce 格式错误".into(),
            "invalid nonce length".into(),
        ));
    }
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&selected.nonce);
    let key = decrypt_api_key(&selected.encrypted_key, &nonce)
        .map_err(|e| ("已存 API Key 解密失败".into(), e.to_string()))?;
    Ok(Some(key))
}

async fn probe_models(
    axum::Json(body): axum::Json<ProbeModelsBody>,
) -> Result<Json<ApiResponse<ProbeModelsResult>>, Json<ApiError>> {
    if normalize_provider_kind(body.provider_kind.as_deref()) == crate::codex::PROVIDER_KIND_CODEX {
        return Ok(probe_fail(
            "Codex 官方渠道请使用「刷新官方模型」，不支持通用探测",
            None,
        ));
    }
    if body.base_url.trim().trim_end_matches('/').is_empty() {
        return Ok(probe_fail("Base URL 不能为空", None));
    }

    let format = match crate::provider::manager::parse_client_format(&body.format) {
        Ok(f) => f,
        Err(e) => return Ok(probe_fail("不支持的格式", Some(e.to_string()))),
    };

    // Key resolution: form input first, then the provider's stored key, else
    // anonymous (local endpoints like ollama need no auth).
    let form_key = body
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(String::from);
    let api_key: Option<String> = match form_key {
        Some(k) => Some(k),
        None => match stored_provider_key(body.provider_id.as_deref()).await {
            Ok(k) => k,
            Err((msg, err)) => return Ok(probe_fail(&msg, Some(err))),
        },
    };

    let url = probe_models_url(&body.base_url, &format, body.endpoint_path.as_deref());

    let http_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap_or_default();

    let mut req_builder = http_client.get(&url);

    // User-Agent: form override > global setting > none (same priority as test_model).
    let mut final_ua = body
        .upstream_user_agent
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_string();
    if final_ua.is_empty() {
        let pool = get_pool().await;
        let global_ua: Option<String> = sqlx::query_scalar::<_, String>(
            "SELECT value FROM settings WHERE key = 'upstream_user_agent'",
        )
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        if let Some(g) = global_ua {
            final_ua = g.trim().to_string();
        }
    }
    if !final_ua.is_empty() {
        req_builder = req_builder.header("User-Agent", &final_ua);
    }

    if let Some(key) = api_key.as_ref() {
        match format {
            ClientFormat::Anthropic => {
                req_builder = req_builder.header("x-api-key", key);
                req_builder = req_builder.header("anthropic-version", "2023-06-01");
            }
            _ => {
                req_builder = req_builder.bearer_auth(key);
            }
        }
    }

    let resp = match req_builder.send().await {
        Ok(r) => r,
        Err(e) => return Ok(probe_fail("请求上游供应商失败", Some(e.to_string()))),
    };

    let status = resp.status();
    let resp_body = match resp.text().await {
        Ok(t) => t,
        Err(e) => return Ok(probe_fail("读取响应失败", Some(e.to_string()))),
    };

    if !status.is_success() {
        let err_msg: String = resp_body.chars().take(500).collect();
        return Ok(probe_fail(
            &format!("上游返回错误状态: {status}"),
            Some(err_msg),
        ));
    }

    let resp_value: serde_json::Value = match serde_json::from_str(&resp_body) {
        Ok(v) => v,
        Err(e) => return Ok(probe_fail("上游响应不是有效 JSON", Some(e.to_string()))),
    };

    let mut items: Vec<ProbeModelItem> = match format {
        ClientFormat::Gemini => resp_value
            .get("models")
            .and_then(|m| m.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|entry| {
                        let name = entry.get("name")?.as_str()?;
                        let id = name.strip_prefix("models/").unwrap_or(name);
                        if id.is_empty() {
                            return None;
                        }
                        Some(ProbeModelItem {
                            id: id.to_string(),
                            display_name: entry
                                .get("displayName")
                                .and_then(|d| d.as_str())
                                .map(String::from),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        _ => resp_value
            .get("data")
            .and_then(|d| d.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|entry| {
                        let id = entry.get("id")?.as_str()?;
                        if id.is_empty() {
                            return None;
                        }
                        Some(ProbeModelItem {
                            id: id.to_string(),
                            display_name: entry
                                .get("display_name")
                                .and_then(|d| d.as_str())
                                .map(String::from),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
    };

    if items.is_empty() {
        let snippet: String = resp_body.chars().take(300).collect();
        return Ok(probe_fail("上游响应中未找到模型列表", Some(snippet)));
    }

    // Keep upstream order (newest-first for Anthropic-style APIs) so the probe
    // dialog matches what a raw curl of the models endpoint returns.
    items.dedup_by(|a, b| a.id.eq_ignore_ascii_case(&b.id));

    Ok(ok(ProbeModelsResult {
        success: true,
        message: format!("探测到 {} 个模型", items.len()),
        models: items,
        error: None,
    }))
}

fn get_generator(format: &ClientFormat) -> Box<dyn FormatGenerator> {
    match format {
        ClientFormat::Completions => Box::new(CompletionsGenerator),
        ClientFormat::Responses => Box::new(ResponsesGenerator),
        ClientFormat::Anthropic => Box::new(AnthropicGenerator),
        ClientFormat::Gemini => Box::new(GeminiGenerator),
    }
}

fn get_parser(format: &ClientFormat) -> Box<dyn FormatParser> {
    match format {
        ClientFormat::Completions => Box::new(CompletionsParser),
        ClientFormat::Responses => Box::new(ResponsesParser),
        ClientFormat::Anthropic => Box::new(AnthropicParser),
        ClientFormat::Gemini => Box::new(GeminiParser),
    }
}

async fn test_model(
    axum::Json(body): axum::Json<TestModelBody>,
) -> Result<Json<ApiResponse<TestModelResult>>, Json<ApiError>> {
    let start = std::time::Instant::now();

    let route = match ProviderManager::find_for_model_on_provider(
        &body.model_name,
        body.provider_id.as_deref(),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(ok(TestModelResult {
                success: false,
                message: "路由解析失败".into(),
                response_text: None,
                duration_ms: None,
                error: Some(e.to_string()),
            }));
        }
    };

    let mut extra_codex_headers: HashMap<String, String> = HashMap::new();
    let api_key: String = if route.provider_kind == crate::codex::PROVIDER_KIND_CODEX {
        // Codex OAuth channel: the credential is the refreshed access token.
        let mut headers = HashMap::new();
        match crate::codex::resolve_outbound_auth(&route, &mut headers).await {
            Ok(Some(token)) => {
                extra_codex_headers = headers;
                token
            }
            Ok(None) => unreachable!("codex route always yields a token"),
            Err(e) => {
                return Ok(ok(TestModelResult {
                    success: false,
                    message: "Codex 凭证不可用".into(),
                    response_text: None,
                    duration_ms: None,
                    error: Some(e.to_string()),
                }));
            }
        }
    } else {
        let selected_key =
            match KeyRotation::get_next_key(&route.provider_id, &RotationStrategy::LeastUsed).await
            {
                Ok(k) => k,
                Err(e) => {
                    return Ok(ok(TestModelResult {
                        success: false,
                        message: "未找到可用的 API Key".into(),
                        response_text: None,
                        duration_ms: None,
                        error: Some(e.to_string()),
                    }));
                }
            };

        let nonce_slice = selected_key.nonce;
        let mut nonce_array = [0u8; 12];
        if nonce_slice.len() == 12 {
            nonce_array.copy_from_slice(&nonce_slice);
        } else {
            return Ok(ok(TestModelResult {
                success: false,
                message: "Nonce 格式错误".into(),
                response_text: None,
                duration_ms: None,
                error: Some("invalid nonce length".into()),
            }));
        }

        match decrypt_api_key(&selected_key.encrypted_key, &nonce_array) {
            Ok(k) => k,
            Err(e) => {
                return Ok(ok(TestModelResult {
                    success: false,
                    message: "API Key 解密失败".into(),
                    response_text: None,
                    duration_ms: None,
                    error: Some(e.to_string()),
                }));
            }
        }
    };

    let ir_request = IrRequest {
        model: route.target_model.clone(),
        messages: vec![IrMessage {
            role: IrRole::User,
            content: vec![IrContentPart::Text {
                text: "Hi, reply with 'OK'.".into(),
                citations: None,
            }],
            name: None,
            tool_call_id: None,
            tool_calls: None,
        }],
        tools: None,
        tool_choice: None,
        temperature: None,
        top_p: None,
        top_k: None,
        max_tokens: Some(32),
        stream: true,
        stop_sequences: None,
        response_format: None,
        presence_penalty: None,
        frequency_penalty: None,
        seed: None,
        thinking: None,
        stream_options: None,
        metadata: HashMap::new(),
        extra: HashMap::new(),
    };

    let generator = get_generator(&route.target_format);
    let target_body = match generator.generate_request(&ir_request) {
        Ok(b) => b,
        Err(e) => {
            return Ok(ok(TestModelResult {
                success: false,
                message: "请求格式转换失败".into(),
                response_text: None,
                duration_ms: None,
                error: Some(e.to_string()),
            }));
        }
    };

    let url =
        crate::provider::manager::join_base_url_and_path(&route.base_url, &route.endpoint_path);

    let http_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap_or_default();

    // NOTE: `.json()` already sets `Content-Type: application/json`; adding it
    // again appends a SECOND value which strict upstreams reject with 415.
    let mut req_builder = http_client.post(&url).json(&target_body);

    // Inject custom upstream User-Agent so the test request honors the same UA config
    // (provider override > global > none).
    {
        let pool = crate::db::get_pool().await;
        let global_ua: Option<String> = sqlx::query_scalar::<_, String>(
            "SELECT value FROM settings WHERE key = 'upstream_user_agent'",
        )
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        let final_ua: &str = if !route.upstream_user_agent.is_empty() {
            &route.upstream_user_agent
        } else if let Some(ref g) = global_ua {
            if !g.is_empty() {
                g.as_str()
            } else {
                ""
            }
        } else {
            ""
        };
        if !final_ua.is_empty() {
            req_builder = req_builder.header("User-Agent", final_ua);
        }
    }

    match route.target_format {
        ClientFormat::Anthropic => {
            req_builder = req_builder.header("x-api-key", &api_key);
            req_builder = req_builder.header("anthropic-version", "2023-06-01");
        }
        _ => {
            req_builder = req_builder.bearer_auth(&api_key);
        }
    }
    for (k, v) in &extra_codex_headers {
        req_builder = req_builder.header(k.as_str(), v.as_str());
    }

    let resp = match req_builder.send().await {
        Ok(r) => r,
        Err(e) => {
            let duration = start.elapsed().as_millis() as i64;
            let _ = log_request(
                &format!("test-{}", uuid::Uuid::new_v4()),
                "test",
                &route.provider_name,
                &format!("{:?}", route.target_format).to_lowercase(),
                &body.model_name,
                &route.target_model,
                false,
                0,
                duration,
                Some(&e.to_string()),
                0,
                0,
                0,
                None,
                None,
                None,
                0,
                None,
                None,
                false,
            )
            .await;
            return Ok(ok(TestModelResult {
                success: false,
                message: "请求上游供应商失败".into(),
                response_text: None,
                duration_ms: Some(duration),
                error: Some(e.to_string()),
            }));
        }
    };

    let status = resp.status();
    let resp_body = match resp.text().await {
        Ok(t) => t,
        Err(e) => {
            return Ok(ok(TestModelResult {
                success: false,
                message: "读取响应失败".into(),
                response_text: None,
                duration_ms: Some(start.elapsed().as_millis() as i64),
                error: Some(e.to_string()),
            }));
        }
    };

    let duration = start.elapsed().as_millis() as i64;

    if !status.is_success() {
        let err_msg: String = resp_body.chars().take(500).collect();
        let _ = log_request(
            &format!("test-{}", uuid::Uuid::new_v4()),
            "test",
            &route.provider_name,
            &format!("{:?}", route.target_format).to_lowercase(),
            &body.model_name,
            &route.target_model,
            false,
            status.as_u16(),
            duration,
            Some(&err_msg),
            0,
            0,
            0,
            None,
            None,
            None,
            0,
            None,
            None,
            false,
        )
        .await;
        return Ok(ok(TestModelResult {
            success: false,
            message: format!("上游返回错误状态: {}", status),
            response_text: None,
            duration_ms: Some(duration),
            error: Some(err_msg),
        }));
    }

    let response_text = if resp_body.starts_with("data:") || resp_body.starts_with("event:") {
        // SSE streaming response — extract text from delta events
        extract_text_from_sse(&resp_body, &route.target_format)
    } else if let Ok(resp_value) = serde_json::from_str::<serde_json::Value>(&resp_body) {
        // Non-streaming JSON response (fallback)
        let parser = get_parser(&route.target_format);
        match parser.parse_response(&resp_value) {
            Ok(ir_resp) => {
                let mut text_parts: Vec<String> = Vec::new();
                for part in &ir_resp.message.content {
                    if let IrContentPart::Text { text, .. } = part {
                        text_parts.push(text.clone());
                    }
                }
                if text_parts.is_empty() {
                    None
                } else {
                    Some(text_parts.join(""))
                }
            }
            Err(_) => Some(resp_body.chars().take(200).collect()),
        }
    } else {
        Some(resp_body.chars().take(200).collect())
    };

    let _ = log_request(
        &format!("test-{}", uuid::Uuid::new_v4()),
        "test",
        &route.provider_name,
        &format!("{:?}", route.target_format).to_lowercase(),
        &body.model_name,
        &route.target_model,
        false,
        status.as_u16(),
        duration,
        None,
        0,
        0,
        0,
        None,
        None,
        None,
        0,
        None,
        None,
        false,
    )
    .await;

    Ok(ok(TestModelResult {
        success: true,
        message: "测试成功".into(),
        response_text,
        duration_ms: Some(duration),
        error: None,
    }))
}

/// Extract concatenated text from SSE streaming response.
/// Handles Anthropic, OpenAI, and Gemini SSE event formats.
fn extract_text_from_sse(resp_body: &str, format: &ClientFormat) -> Option<String> {
    let mut text_parts: Vec<String> = Vec::new();

    for line in resp_body.lines() {
        let data = if let Some(d) = line.strip_prefix("data:") {
            d.trim()
        } else {
            continue;
        };

        if data == "[DONE]" || data.is_empty() {
            continue;
        }

        let Ok(json) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };

        match format {
            ClientFormat::Anthropic => {
                // Anthropic SSE: {"type":"content_block_delta","delta":{"type":"text_delta","text":"..."}}
                if json.get("type").and_then(|v| v.as_str()) == Some("content_block_delta") {
                    if let Some(text) = json.pointer("/delta/text").and_then(|v| v.as_str()) {
                        text_parts.push(text.to_string());
                    }
                }
            }
            ClientFormat::Completions | ClientFormat::Responses => {
                // OpenAI SSE: {"choices":[{"delta":{"content":"..."}}]}
                if let Some(content) = json
                    .pointer("/choices/0/delta/content")
                    .and_then(|v| v.as_str())
                {
                    text_parts.push(content.to_string());
                }
            }
            ClientFormat::Gemini => {
                // Gemini SSE: {"candidates":[{"content":{"parts":[{"text":"..."}]}}]}
                if let Some(text) = json
                    .pointer("/candidates/0/content/parts/0/text")
                    .and_then(|v| v.as_str())
                {
                    text_parts.push(text.to_string());
                }
            }
        }
    }

    if text_parts.is_empty() {
        None
    } else {
        Some(text_parts.join(""))
    }
}

// --- Runtime log handlers ---

async fn get_runtime_logs(
) -> Result<Json<ApiResponse<Vec<crate::logging::layer::LogEntry>>>, Json<ApiError>> {
    let layer = get_log_layer();
    let buffer = layer.buffer();
    let entries = buffer.lock().unwrap().snapshot();
    Ok(ok(entries))
}

async fn clear_runtime_logs() -> Result<Json<ApiResponse<serde_json::Value>>, Json<ApiError>> {
    let layer = get_log_layer();
    let buffer = layer.buffer();
    buffer.lock().unwrap().clear();
    Ok(ok(serde_json::json!({ "cleared": true })))
}

async fn runtime_logs_ws(ws: WebSocketUpgrade) -> axum::response::Response {
    ws.on_upgrade(handle_runtime_logs_ws)
}

async fn handle_runtime_logs_ws(mut socket: WebSocket) {
    let mut rx = get_log_layer().subscribe();
    loop {
        match rx.recv().await {
            Ok(entry) => {
                let msg = serde_json::to_string(&entry).unwrap_or_default();
                if socket
                    .send(axum::extract::ws::Message::Text(msg.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(_) => break,
        }
    }
}

// --- Backup handlers ---

/// Mark sync_dirty=true if sync_on_change is enabled. Best-effort, never fails the caller.
pub(crate) async fn mark_sync_dirty(pool: &sqlx::SqlitePool) {
    let on: Option<(String,)> =
        sqlx::query_as("SELECT value FROM settings WHERE key = 'sync_on_change'")
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    if on.as_ref().map(|(v,)| v.as_str()) == Some("true") {
        let _ = sqlx::query(
            "UPDATE settings SET value='true', updated_at=datetime('now') WHERE key='sync_dirty'",
        )
        .execute(pool)
        .await;
    }
}

#[derive(Serialize)]
struct BackupStatus {
    passphrase_set: bool,
}

async fn backup_status() -> Result<Json<ApiResponse<BackupStatus>>, Json<ApiError>> {
    let pool = get_pool().await;
    let set = crate::backup::export::read_stored_passphrase(pool)
        .await
        .is_ok();
    Ok(ok(BackupStatus {
        passphrase_set: set,
    }))
}

#[derive(Deserialize)]
struct SetPassphraseBody {
    new_passphrase: String,
    old_passphrase: Option<String>,
}

async fn set_passphrase(
    axum::Json(body): axum::Json<SetPassphraseBody>,
) -> Result<Json<ApiResponse<()>>, Json<ApiError>> {
    if body.new_passphrase.len() < 8 {
        return Err(err_json("口令至少需要 8 位"));
    }
    let pool = get_pool().await;
    // If a passphrase already exists, require correct old_passphrase.
    if let Ok(existing) = crate::backup::export::read_stored_passphrase(pool).await {
        let old = body.old_passphrase.as_deref().unwrap_or("");
        if old != existing {
            return Err(err_json("当前口令不正确"));
        }
    }
    crate::backup::export::store_passphrase(pool, &body.new_passphrase)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(()))
}

#[derive(Serialize)]
struct ExportResult {
    data: String, // base64-encoded JSON bytes
}

async fn export_backup() -> Result<Json<ApiResponse<ExportResult>>, Json<ApiError>> {
    let pool = get_pool().await;
    let _guard = crate::backup::backup_lock().lock().await;
    let bytes = crate::backup::export::export_bundle(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    Ok(ok(ExportResult {
        data: B64.encode(&bytes),
    }))
}

#[derive(Deserialize)]
struct ImportBody {
    file_bytes: String, // base64-encoded
    passphrase: Option<String>,
}

#[derive(Serialize)]
struct ImportResult {
    snapshot_saved: bool,
}

async fn import_backup(
    axum::Json(body): axum::Json<ImportBody>,
) -> Result<Json<ApiResponse<ImportResult>>, Json<ApiError>> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    let bytes = B64
        .decode(&body.file_bytes)
        .map_err(|e| err_json(e.to_string()))?;
    let pool = get_pool().await;
    let _guard = crate::backup::backup_lock().lock().await;
    crate::backup::import::import_bundle(pool, &bytes, body.passphrase.as_deref())
        .await
        .map_err(|e| err_json(e.to_string()))?;
    // No pre-restore snapshot is written: the import is atomic (single
    // transaction), and the previous `snapshot_saved: true` was a lie (the
    // snapshot helper computed a bundle then discarded it). Frontend does
    // not read this field; returned false to stay honest.
    Ok(ok(ImportResult {
        snapshot_saved: false,
    }))
}

// --- Sync handlers ---

#[derive(Serialize)]
struct SyncConfigResponse {
    enabled: bool,
    webdav_url: String,
    webdav_username: String,
    webdav_password: String,
    webdav_path: String,
    auto_enabled: bool,
    auto_interval_minutes: u32,
    sync_on_change: bool,
    retention_count: u32,
}

impl From<crate::sync::config::SyncConfig> for SyncConfigResponse {
    fn from(c: crate::sync::config::SyncConfig) -> Self {
        Self {
            enabled: c.enabled,
            webdav_url: c.webdav_url,
            webdav_username: c.webdav_username,
            webdav_password: c.webdav_password,
            webdav_path: c.webdav_path,
            auto_enabled: c.auto_enabled,
            auto_interval_minutes: c.auto_interval_minutes,
            sync_on_change: c.sync_on_change,
            retention_count: c.retention_count,
        }
    }
}

async fn get_sync_config() -> Result<Json<ApiResponse<SyncConfigResponse>>, Json<ApiError>> {
    let pool = get_pool().await;
    let cfg = crate::sync::config::load_config(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(SyncConfigResponse::from(cfg)))
}

#[derive(Deserialize)]
struct UpdateSyncConfigBody {
    enabled: Option<bool>,
    webdav_url: Option<String>,
    webdav_username: Option<String>,
    webdav_password: Option<String>,
    webdav_path: Option<String>,
    auto_enabled: Option<bool>,
    auto_interval_minutes: Option<u32>,
    sync_on_change: Option<bool>,
    retention_count: Option<u32>,
}

async fn update_sync_config(
    axum::Json(body): axum::Json<UpdateSyncConfigBody>,
) -> Result<Json<ApiResponse<()>>, Json<ApiError>> {
    let pool = get_pool().await;
    let mut cfg = crate::sync::config::load_config(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    if let Some(v) = body.enabled {
        cfg.enabled = v;
    }
    if let Some(v) = body.webdav_url {
        cfg.webdav_url = v;
    }
    if let Some(v) = body.webdav_username {
        cfg.webdav_username = v;
    }
    if let Some(v) = body.webdav_password {
        cfg.webdav_password = v;
    }
    if let Some(v) = body.webdav_path {
        cfg.webdav_path = v;
    }
    if let Some(v) = body.auto_enabled {
        cfg.auto_enabled = v;
    }
    if let Some(v) = body.auto_interval_minutes {
        cfg.auto_interval_minutes = v;
    }
    if let Some(v) = body.sync_on_change {
        cfg.sync_on_change = v;
    }
    if let Some(v) = body.retention_count {
        cfg.retention_count = v;
    }
    crate::sync::config::save_config(pool, &cfg)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    // Enforce retention immediately: prune on save so the configured limit
    // takes effect without waiting for the next upload. Best-effort.
    if cfg.enabled && cfg.retention_count > 0 {
        if let Ok(client) = crate::sync::webdav::WebDavClient::from_config(&cfg) {
            if let Ok(removed) = client.prune(cfg.retention_count as usize).await {
                if !removed.is_empty() {
                    tracing::info!(
                        "pruned {} old backup(s) on config save, keeping {}",
                        removed.len(),
                        cfg.retention_count
                    );
                }
            }
        }
    }
    Ok(ok(()))
}

async fn test_sync_connection() -> Result<Json<ApiResponse<serde_json::Value>>, Json<ApiError>> {
    let pool = get_pool().await;
    let cfg = crate::sync::config::load_config(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    let client = match crate::sync::webdav::WebDavClient::from_config(&cfg) {
        Ok(c) => c,
        Err(e) => {
            return Ok(ok(
                serde_json::json!({"success": false, "error": e.to_string()}),
            ))
        }
    };
    match client.test_connection().await {
        Ok(()) => Ok(ok(serde_json::json!({"success": true}))),
        Err(e) => Ok(ok(
            serde_json::json!({"success": false, "error": e.to_string()}),
        )),
    }
}

#[derive(Serialize)]
struct UploadResult {
    filename: String,
    size: usize,
}

async fn sync_upload() -> Result<Json<ApiResponse<UploadResult>>, Json<ApiError>> {
    let pool = get_pool().await;
    let _guard = crate::backup::backup_lock().lock().await;
    let cfg = crate::sync::config::load_config(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    let bytes = crate::backup::export::export_bundle(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    let size = bytes.len();
    let filename = format!(
        "ai-proxy-backup-{}.json",
        chrono::Utc::now().format("%Y-%m-%dT%H-%M-%SZ")
    );
    let client = crate::sync::webdav::WebDavClient::from_config(&cfg)
        .map_err(|e| err_json(e.to_string()))?;
    client
        .upload(&filename, &bytes)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    if cfg.retention_count > 0 {
        match client.prune(cfg.retention_count as usize).await {
            Ok(removed) if !removed.is_empty() => {
                tracing::info!(
                    "pruned {} old backup(s), keeping {}",
                    removed.len(),
                    cfg.retention_count
                );
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("backup prune failed: {}", e),
        }
    }
    crate::sync::config::update_sync_status(pool, "success", "")
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(UploadResult { filename, size }))
}

async fn sync_versions(
) -> Result<Json<ApiResponse<Vec<crate::sync::webdav::RemoteBackup>>>, Json<ApiError>> {
    let pool = get_pool().await;
    let cfg = crate::sync::config::load_config(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    let client = crate::sync::webdav::WebDavClient::from_config(&cfg)
        .map_err(|e| err_json(e.to_string()))?;
    let versions = client
        .list_versions()
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(versions))
}

#[derive(Serialize)]
struct PruneResult {
    removed: usize,
    remaining: usize,
}

async fn sync_prune() -> Result<Json<ApiResponse<PruneResult>>, Json<ApiError>> {
    let pool = get_pool().await;
    let cfg = crate::sync::config::load_config(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    let client = crate::sync::webdav::WebDavClient::from_config(&cfg)
        .map_err(|e| err_json(e.to_string()))?;
    let versions = client
        .list_versions()
        .await
        .map_err(|e| err_json(e.to_string()))?;
    let keep = cfg.retention_count as usize;
    let removed = client
        .prune(keep)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(PruneResult {
        removed: removed.len(),
        remaining: versions.len().saturating_sub(removed.len()),
    }))
}

#[derive(Deserialize)]
struct SyncRestoreBody {
    filename: String,
    passphrase: Option<String>,
}

async fn sync_restore(
    axum::Json(body): axum::Json<SyncRestoreBody>,
) -> Result<Json<ApiResponse<()>>, Json<ApiError>> {
    let pool = get_pool().await;
    let cfg = crate::sync::config::load_config(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    let client = crate::sync::webdav::WebDavClient::from_config(&cfg)
        .map_err(|e| err_json(e.to_string()))?;
    let bytes = client
        .download(&body.filename)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    let _guard = crate::backup::backup_lock().lock().await;
    crate::backup::import::import_bundle(pool, &bytes, body.passphrase.as_deref())
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(()))
}

async fn delete_sync_version(
    axum::extract::Path(filename): axum::extract::Path<String>,
) -> Result<Json<ApiResponse<()>>, Json<ApiError>> {
    let pool = get_pool().await;
    let cfg = crate::sync::config::load_config(pool)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    let client = crate::sync::webdav::WebDavClient::from_config(&cfg)
        .map_err(|e| err_json(e.to_string()))?;
    client
        .delete(&filename)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(()))
}

#[derive(Serialize)]
struct SyncLastStatus {
    last_upload_at: String,
    last_upload_status: String,
    last_error: String,
}

async fn sync_last_status() -> Result<Json<ApiResponse<SyncLastStatus>>, Json<ApiError>> {
    let pool = get_pool().await;
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM settings WHERE key IN ('sync_last_upload_at','sync_last_upload_status','sync_last_error')")
            .fetch_all(pool).await.map_err(|e| err_json(e.to_string()))?;
    let map: HashMap<String, String> = rows.into_iter().collect();
    Ok(ok(SyncLastStatus {
        last_upload_at: map.get("sync_last_upload_at").cloned().unwrap_or_default(),
        last_upload_status: map
            .get("sync_last_upload_status")
            .cloned()
            .unwrap_or_default(),
        last_error: map.get("sync_last_error").cloned().unwrap_or_default(),
    }))
}

// --- Codex OAuth channel management ---

#[derive(Deserialize)]
struct CodexLoginStartBody {
    provider_id: String,
}

#[derive(Serialize)]
struct CodexLoginStartResult {
    login_id: String,
    authorize_url: String,
}

async fn codex_login_start(
    axum::Json(body): axum::Json<CodexLoginStartBody>,
) -> Result<Json<ApiResponse<CodexLoginStartResult>>, Json<ApiError>> {
    let (login_id, authorize_url) = crate::codex::login::start_login(&body.provider_id)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(CodexLoginStartResult {
        login_id,
        authorize_url,
    }))
}

async fn codex_login_status(
    Path(login_id): Path<String>,
) -> Result<Json<ApiResponse<serde_json::Value>>, Json<ApiError>> {
    match crate::codex::login::login_status(&login_id).await {
        Some(status) => Ok(ok(serde_json::json!({ "result": status }))),
        None => Err(err_json("登录会话不存在或已过期")),
    }
}

async fn codex_login_cancel(Path(_login_id): Path<String>) -> Json<ApiResponse<()>> {
    crate::codex::login::cancel_active("已手动取消登录").await;
    ok(())
}

#[derive(Deserialize)]
struct CodexImportLocalBody {
    provider_id: String,
}

async fn codex_import_local(
    axum::Json(body): axum::Json<CodexImportLocalBody>,
) -> Result<Json<ApiResponse<crate::codex::store::CodexAccountSummary>>, Json<ApiError>> {
    let summary = crate::codex::login::import_from_local_auth(&body.provider_id)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(summary))
}

#[derive(Deserialize)]
struct CodexImportJsonBody {
    provider_id: String,
    /// Full official `auth.json` document or the inner `tokens` object —
    /// either as a JSON string or as an inline object.
    credential_json: serde_json::Value,
}

async fn codex_import_json(
    axum::Json(body): axum::Json<CodexImportJsonBody>,
) -> Result<Json<ApiResponse<crate::codex::store::CodexAccountSummary>>, Json<ApiError>> {
    let summary =
        crate::codex::login::import_credential_value(&body.provider_id, body.credential_json)
            .await
            .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(summary))
}

async fn codex_account_refresh(
    Path(provider_id): Path<String>,
) -> Result<Json<ApiResponse<crate::codex::store::CodexAccountSummary>>, Json<ApiError>> {
    let summary = crate::codex::store::force_refresh(&provider_id)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(summary))
}

/// Fetch the official Codex catalog and replace this channel's model list.
async fn codex_account_sync_models(
    Path(provider_id): Path<String>,
) -> Result<Json<ApiResponse<crate::codex::models::SyncModelsResult>>, Json<ApiError>> {
    let pool = get_pool().await;
    let kind: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(provider_kind, 'standard') FROM providers WHERE id = ?",
    )
    .bind(&provider_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| err_json(e.to_string()))?;
    match kind.as_deref() {
        None => return Err(err_json("供应商不存在")),
        Some(k) if k != crate::codex::PROVIDER_KIND_CODEX => {
            return Err(err_json("该供应商不是 Codex 官方渠道"));
        }
        _ => {}
    }
    let result = crate::codex::models::sync_official_models(&provider_id)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(result))
}

/// Echo the channel's stored credentials as an auth.json-shaped document
/// (plaintext — local-trust management API, mirrors the api-key echo).
async fn codex_account_credential(
    Path(provider_id): Path<String>,
) -> Result<Json<ApiResponse<serde_json::Value>>, Json<ApiError>> {
    let doc = crate::codex::store::credential_document(&provider_id)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(doc))
}

#[derive(Deserialize)]
struct CodexUsageQuery {
    #[serde(default)]
    force: Option<String>,
}

fn parse_force(q: &CodexUsageQuery) -> bool {
    matches!(q.force.as_deref(), Some("1") | Some("true") | Some("yes"))
}

async fn codex_account_usage(
    Path(provider_id): Path<String>,
    Query(q): Query<CodexUsageQuery>,
) -> Result<Json<ApiResponse<crate::codex::usage::CodexUsageSnapshot>>, Json<ApiError>> {
    let pool = get_pool().await;
    let kind: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(provider_kind, 'standard') FROM providers WHERE id = ?",
    )
    .bind(&provider_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| err_json(e.to_string()))?;
    match kind.as_deref() {
        None => return Err(err_json("供应商不存在")),
        Some(k) if k != crate::codex::PROVIDER_KIND_CODEX => {
            return Err(err_json("该供应商不是 Codex 官方渠道"));
        }
        _ => {}
    }
    let snap = crate::codex::usage::fetch_usage(&provider_id, parse_force(&q))
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(snap))
}

async fn codex_account_delete(
    Path(provider_id): Path<String>,
) -> Result<Json<ApiResponse<()>>, Json<ApiError>> {
    crate::codex::store::delete_by_provider(&provider_id)
        .await
        .map_err(|e| err_json(e.to_string()))?;
    Ok(ok(()))
}

/// Apply a Codex OAuth account's tokens onto the local `~/.codex` install
/// (backup + overwrite auth.json only; does not change config.toml model).
#[cfg(feature = "desktop")]
async fn codex_account_apply_local(
    Path(provider_id): Path<String>,
) -> Result<Json<ApiResponse<crate::apps::config::ApplyLocalResult>>, Json<ApiError>> {
    let pool = get_pool().await;
    let kind: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(provider_kind, 'standard') FROM providers WHERE id = ?",
    )
    .bind(&provider_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| err_json(e.to_string()))?;
    match kind.as_deref() {
        None => return Err(err_json("供应商不存在")),
        Some(k) if k != crate::codex::PROVIDER_KIND_CODEX => {
            return Err(err_json("该供应商不是 Codex 官方渠道"));
        }
        _ => {}
    }

    let tokens = crate::codex::store::tokens_for_auth_json(&provider_id)
        .await
        .map_err(|e| err_json(e.to_string()))?;

    let result = crate::apps::config::apply_official_credentials_to_local(&tokens)
        .await
        .map_err(err_json)?;
    Ok(ok(result))
}

// --- Route registration ---

pub fn api_routes() -> axum::Router {
    let mut router = axum::Router::new()
        .route(
            "/providers",
            axum::routing::get(list_providers).post(create_provider),
        )
        .route("/providers/reorder", routing::put(reorder_providers))
        .route("/providers/probe-models", axum::routing::post(probe_models))
        .route(
            "/providers/:id",
            routing::put(update_provider).delete(delete_provider),
        )
        .route("/providers/:id/toggle", routing::put(toggle_provider))
        .route("/providers/:id/api-key", routing::get(get_provider_api_key))
        .route("/logs", axum::routing::get(list_logs).delete(clear_logs))
        .route("/logs/:id", axum::routing::get(get_log))
        .route("/usage", axum::routing::get(get_usage).delete(clear_usage))
        .route("/usage/trend", axum::routing::get(get_usage_trend))
        .route("/models/test", axum::routing::post(test_model))
        .route("/rules", axum::routing::get(list_rules).post(create_rule))
        .route("/rules/:id", routing::put(update_rule).delete(delete_rule))
        .route(
            "/settings",
            axum::routing::get(get_settings).put(update_settings),
        )
        .route(
            "/runtime-logs",
            axum::routing::get(get_runtime_logs).delete(clear_runtime_logs),
        )
        .route("/runtime-logs/stream", axum::routing::get(runtime_logs_ws))
        .route(
            "/skills-marketplace/search",
            axum::routing::get(search_skills_marketplace),
        )
        // Virtual models (failover routing)
        .route(
            "/virtual-models",
            axum::routing::get(crate::virtual_model::api::list_virtual_models)
                .post(crate::virtual_model::api::create_virtual_model),
        )
        .route(
            "/virtual-models/:id",
            routing::put(crate::virtual_model::api::update_virtual_model)
                .delete(crate::virtual_model::api::delete_virtual_model),
        )
        .route(
            "/virtual-models/:id/sticky",
            routing::put(crate::virtual_model::api::set_sticky),
        )
        .route(
            "/virtual-models/:id/mappings",
            axum::routing::post(crate::virtual_model::api::create_mapping),
        )
        .route(
            "/virtual-models/mappings/:mid",
            routing::put(crate::virtual_model::api::update_mapping)
                .delete(crate::virtual_model::api::delete_mapping),
        )
        .route(
            "/virtual-models/mappings/:mid/available",
            routing::put(crate::virtual_model::api::set_mapping_available),
        )
        .route(
            "/virtual-models/real-models",
            axum::routing::get(crate::virtual_model::api::list_real_models),
        )
        // Backup & sync
        .route("/backup/status", axum::routing::get(backup_status))
        .route("/backup/passphrase", axum::routing::put(set_passphrase))
        .route("/backup/export", axum::routing::post(export_backup))
        .route("/backup/import", axum::routing::post(import_backup))
        .route(
            "/sync/config",
            axum::routing::get(get_sync_config).put(update_sync_config),
        )
        .route("/sync/test", axum::routing::post(test_sync_connection))
        .route("/sync/upload", axum::routing::post(sync_upload))
        .route("/sync/prune", axum::routing::post(sync_prune))
        .route("/sync/versions", axum::routing::get(sync_versions))
        .route("/sync/restore", axum::routing::post(sync_restore))
        .route(
            "/sync/versions/:filename",
            axum::routing::delete(delete_sync_version),
        )
        .route("/sync/last", axum::routing::get(sync_last_status))
        // Codex OAuth channel management
        .route("/codex/login/start", axum::routing::post(codex_login_start))
        .route(
            "/codex/login/:login_id/status",
            axum::routing::get(codex_login_status),
        )
        .route(
            "/codex/login/:login_id/cancel",
            axum::routing::post(codex_login_cancel),
        )
        .route(
            "/codex/import-local",
            axum::routing::post(codex_import_local),
        )
        .route("/codex/import-json", axum::routing::post(codex_import_json))
        .route(
            "/codex/accounts/:provider_id/refresh",
            axum::routing::post(codex_account_refresh),
        )
        .route(
            "/codex/accounts/:provider_id/models",
            axum::routing::post(codex_account_sync_models),
        )
        .route(
            "/codex/accounts/:provider_id/credential",
            axum::routing::get(codex_account_credential),
        )
        .route(
            "/codex/accounts/:provider_id/usage",
            axum::routing::get(codex_account_usage),
        )
        .route(
            "/codex/accounts/:provider_id",
            axum::routing::delete(codex_account_delete),
        );

    // Desktop mode: app launcher routes + apply Codex credentials to local machine
    #[cfg(feature = "desktop")]
    {
        router = router
            .route("/apps", axum::routing::get(handlers::list_apps))
            .route("/apps/launch", axum::routing::post(handlers::launch_app))
            .route(
                "/apps/:app_type/path",
                axum::routing::put(handlers::set_app_path),
            )
            .route(
                "/codex/accounts/:provider_id/apply-local",
                axum::routing::post(codex_account_apply_local),
            );
    }

    // Server mode: add JWT auth middleware to all API routes
    #[cfg(feature = "server")]
    {
        router = router.layer(axum::middleware::from_fn(
            crate::auth::middleware::jwt_auth_middleware,
        ));
    }

    router
}

#[derive(Debug, Deserialize)]
struct MarketplaceSearchQuery {
    q: String,
    #[serde(default = "marketplace_default_limit")]
    limit: u32,
}

fn marketplace_default_limit() -> u32 {
    20
}

async fn search_skills_marketplace(
    Query(query): Query<MarketplaceSearchQuery>,
) -> Result<Json<ApiResponse<serde_json::Value>>, Json<ApiError>> {
    let url = format!(
        "https://www.skills.sh/api/search?q={}&limit={}",
        query.q.replace(' ', "+"),
        query.limit
    );

    let client = reqwest::Client::new();
    let resp = client
        .get(&url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| err_json(format!("搜索请求失败: {}", e)))?;

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| err_json(format!("解析响应失败: {}", e)))?;

    Ok(ok(body))
}

#[cfg(test)]
mod tests {
    use super::validate_provider_name;

    #[test]
    fn valid_provider_names_pass() {
        // `-` and `_` were allowed by 67bbf98 (feat(providers): allow - and _)
        for name in [
            "opencode",
            "OpenCode",
            "openai123",
            "A",
            "a1b2c3",
            "opencode-go",
            "opencode_go",
        ] {
            assert!(validate_provider_name(name).is_ok(), "{name} should pass");
        }
    }

    #[test]
    fn invalid_provider_names_fail() {
        for name in [
            "",
            "1opencode",
            "opencode go",
            "opencode/",
            "中文",
            "opencode!",
            "a b",
            "-opencode",
            "_opencode",
        ] {
            assert!(validate_provider_name(name).is_err(), "{name} should fail");
        }
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::{normalize_protocols, ProtocolInput};

    fn input(format: &str, is_primary: bool) -> ProtocolInput {
        ProtocolInput {
            format: format.to_string(),
            base_url: None,
            endpoint_path: None,
            is_primary,
        }
    }

    #[test]
    fn rejects_empty_duplicate_and_multiple_primary() {
        assert!(normalize_protocols(&mut []).is_err());
        assert!(normalize_protocols(&mut [
            input("completions", true),
            input("completions", false)
        ])
        .is_err());
        assert!(
            normalize_protocols(&mut [input("completions", true), input("anthropic", true)])
                .is_err()
        );
        assert!(normalize_protocols(&mut [input("bogus", true)]).is_err());
    }

    #[test]
    fn defaults_first_row_to_primary_when_unmarked() {
        let mut protocols = [input("anthropic", false), input("completions", false)];
        normalize_protocols(&mut protocols).unwrap();
        assert!(protocols[0].is_primary);
        assert!(!protocols[1].is_primary);
    }

    #[test]
    fn accepts_valid_list_with_single_primary() {
        let mut protocols = [input("completions", false), input("anthropic", true)];
        normalize_protocols(&mut protocols).unwrap();
        assert!(!protocols[0].is_primary);
        assert!(protocols[1].is_primary);
    }
}
