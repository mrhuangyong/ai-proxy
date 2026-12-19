//! Fetch the ChatGPT Codex model catalog (`GET .../codex/models`) and
//! persist it onto a channel's `provider_models` rows.

use serde::Serialize;
use serde_json::Value;

use super::{
    default_user_agent, store, DEFAULT_BASE_URL, DEFAULT_MODELS, HEADER_CHATGPT_ACCOUNT_ID,
    HEADER_OPENAI_BETA, HEADER_ORIGINATOR, OPENAI_BETA_VALUE, ORIGINATOR,
};
use crate::error::ProxyError;
use crate::http::SHARED_HTTP_CLIENT;

/// Codex client version advertised on the catalog request. The upstream
/// catalog is keyed by this query parameter.
pub const CLIENT_VERSION: &str = "0.178.0";
const DEFAULT_CONTEXT_WINDOW: i64 = 272000;
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const ERROR_BODY_MAX_CHARS: usize = 200;

/// One catalog entry after filtering empty slugs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogModel {
    pub slug: String,
    pub context_window: i64,
    pub hidden: bool,
    pub priority: i64,
}

/// Result of syncing a Codex channel's models.
#[derive(Debug, Clone, Serialize)]
pub struct SyncModelsResult {
    pub source: String,
    pub models: Vec<SyncedModel>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncedModel {
    pub model_name: String,
    pub context_window: i64,
}

/// Effective catalog URL. `AI_PROXY_CODEX_MODELS_URL` overrides the default
/// (tests point it at a mock). `client_version` is appended when missing.
pub fn models_endpoint() -> String {
    let base = std::env::var("AI_PROXY_CODEX_MODELS_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{}/models", DEFAULT_BASE_URL.trim_end_matches('/')));
    if base.contains("client_version=") {
        base
    } else if base.contains('?') {
        format!("{}&client_version={}", base, CLIENT_VERSION)
    } else {
        format!("{}?client_version={}", base, CLIENT_VERSION)
    }
}

/// Parse a Codex `/models` payload into catalog entries.
///
/// Accepts `slug` or `id`. Empty slugs are dropped. Entries are sorted by
/// `priority` ascending (missing priority sorts last), then slug.
pub fn parse_catalog(raw: &Value) -> Result<Vec<CatalogModel>, ProxyError> {
    let Some(arr) = raw.get("models").and_then(Value::as_array) else {
        return Err(ProxyError::Provider(
            "官方模型目录响应缺少 models 数组".into(),
        ));
    };
    let mut models = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in arr {
        let slug = item
            .get("slug")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(slug) = slug else { continue };
        if !seen.insert(slug.to_string()) {
            continue;
        }
        let context_window = json_i64(item.get("context_window"))
            .or_else(|| json_i64(item.get("max_context_window")))
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_CONTEXT_WINDOW);
        let hidden = item
            .get("visibility")
            .and_then(Value::as_str)
            .map(|v| v.eq_ignore_ascii_case("hide"))
            .unwrap_or(false);
        let priority = json_i64(item.get("priority")).unwrap_or(i64::MAX);
        models.push(CatalogModel {
            slug: slug.to_string(),
            context_window,
            hidden,
            priority,
        });
    }
    if models.is_empty() {
        return Err(ProxyError::Provider("官方模型目录为空".into()));
    }
    models.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.slug.cmp(&b.slug))
    });
    Ok(models)
}

fn json_i64(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    v.as_u64().and_then(|u| i64::try_from(u).ok())
}

fn truncate_body(body: &str) -> String {
    let mut out: String = body.chars().take(ERROR_BODY_MAX_CHARS).collect();
    if body.chars().count() > ERROR_BODY_MAX_CHARS {
        out.push('…');
    }
    out
}

/// GET the official catalog using the channel's stored OAuth tokens.
pub async fn fetch_official_catalog(provider_id: &str) -> Result<Vec<CatalogModel>, ProxyError> {
    let (token, account_id) = store::get_valid_access_token(provider_id).await?;
    let mut req = SHARED_HTTP_CLIENT
        .get(models_endpoint())
        .timeout(REQUEST_TIMEOUT)
        .header("Authorization", format!("Bearer {}", token))
        .header("Accept", "application/json")
        .header(HEADER_ORIGINATOR, ORIGINATOR)
        .header(HEADER_OPENAI_BETA, OPENAI_BETA_VALUE)
        .header("User-Agent", default_user_agent());
    if let Some(aid) = account_id.as_deref().filter(|s| !s.is_empty()) {
        req = req.header(HEADER_CHATGPT_ACCOUNT_ID, aid);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| ProxyError::Network(format!("拉取官方模型列表失败: {}", e)))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| ProxyError::Network(format!("读取官方模型列表失败: {}", e)))?;
    if !status.is_success() {
        return Err(ProxyError::Provider(format!(
            "拉取官方模型列表失败 HTTP {}: {}",
            status.as_u16(),
            truncate_body(&body)
        )));
    }
    let raw: Value = serde_json::from_str(&body)
        .map_err(|e| ProxyError::Provider(format!("官方模型列表解析失败: {}", e)))?;
    parse_catalog(&raw)
}

/// Replace a Codex channel's models with `entries`. Existing capability
/// overrides on a matching slug are left untouched.
pub async fn replace_provider_models(
    provider_id: &str,
    entries: &[(String, i64)],
) -> Result<(), ProxyError> {
    let pool = crate::db::get_pool().await;
    let mut tx = pool.begin().await.map_err(|e| ProxyError::Database(e))?;

    let existing: Vec<(String, String)> =
        sqlx::query_as("SELECT id, model_name FROM provider_models WHERE provider_id = ?")
            .bind(provider_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(ProxyError::Database)?;

    let mut keep_ids = std::collections::HashSet::new();
    for (slug, context_window) in entries {
        if let Some((id, _)) = existing
            .iter()
            .find(|(_, name)| name.eq_ignore_ascii_case(slug))
        {
            sqlx::query(
                "UPDATE provider_models SET model_name = ?, context_window = ?, enabled = 1 \
                 WHERE id = ? AND provider_id = ?",
            )
            .bind(slug)
            .bind(*context_window)
            .bind(id)
            .bind(provider_id)
            .execute(&mut *tx)
            .await
            .map_err(ProxyError::Database)?;
            keep_ids.insert(id.clone());
        } else {
            let id = uuid::Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO provider_models \
                 (id, provider_id, model_name, target_model, context_window, enabled) \
                 VALUES (?, ?, ?, NULL, ?, 1)",
            )
            .bind(&id)
            .bind(provider_id)
            .bind(slug)
            .bind(*context_window)
            .execute(&mut *tx)
            .await
            .map_err(ProxyError::Database)?;
            keep_ids.insert(id);
        }
    }

    for (id, _) in &existing {
        if !keep_ids.contains(id) {
            sqlx::query("DELETE FROM provider_models WHERE id = ? AND provider_id = ?")
                .bind(id)
                .bind(provider_id)
                .execute(&mut *tx)
                .await
                .map_err(ProxyError::Database)?;
        }
    }

    tx.commit().await.map_err(ProxyError::Database)?;
    crate::server::api::mark_sync_dirty(pool).await;
    Ok(())
}

fn preset_entries() -> Vec<(String, i64)> {
    DEFAULT_MODELS
        .iter()
        .map(|slug| ((*slug).to_string(), DEFAULT_CONTEXT_WINDOW))
        .collect()
}

async fn current_model_count(provider_id: &str) -> Result<i64, ProxyError> {
    let pool = crate::db::get_pool().await;
    sqlx::query_scalar("SELECT COUNT(*) FROM provider_models WHERE provider_id = ?")
        .bind(provider_id)
        .fetch_one(pool)
        .await
        .map_err(ProxyError::Database)
}

/// Fetch the official catalog and write it to the channel.
pub async fn sync_official_models(provider_id: &str) -> Result<SyncModelsResult, ProxyError> {
    let catalog = fetch_official_catalog(provider_id).await?;
    let entries: Vec<(String, i64)> = catalog
        .iter()
        .map(|m| (m.slug.clone(), m.context_window))
        .collect();
    replace_provider_models(provider_id, &entries).await?;
    Ok(SyncModelsResult {
        source: "official".into(),
        models: catalog
            .into_iter()
            .map(|m| SyncedModel {
                model_name: m.slug,
                context_window: m.context_window,
            })
            .collect(),
    })
}

/// After login / import: try the official catalog; on failure keep existing
/// models, or seed the local preset when the channel has none.
pub async fn sync_after_auth(provider_id: &str) {
    match sync_official_models(provider_id).await {
        Ok(result) => {
            tracing::info!(
                "[codex] provider {} synced {} official models",
                provider_id,
                result.models.len()
            );
        }
        Err(e) => {
            tracing::warn!(
                "[codex] provider {} official model sync failed: {}",
                provider_id,
                e
            );
            match current_model_count(provider_id).await {
                Ok(0) => {
                    if let Err(seed_err) =
                        replace_provider_models(provider_id, &preset_entries()).await
                    {
                        tracing::warn!(
                            "[codex] provider {} preset model seed failed: {}",
                            provider_id,
                            seed_err
                        );
                    }
                }
                Ok(_) => {}
                Err(count_err) => {
                    tracing::warn!(
                        "[codex] provider {} model count failed: {}",
                        provider_id,
                        count_err
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_keeps_slugs_sorted_by_priority_and_reads_context() {
        let raw = json!({
            "models": [
                {"slug": "gpt-6-luna", "visibility": "list", "priority": 8, "context_window": 272000},
                {"slug": "gpt-6.3-astra", "visibility": "list", "priority": 1, "context_window": 272000},
                {"slug": "gpt-5.6-sol", "visibility": "hide", "priority": 10, "context_window": 272000},
                {"slug": "", "visibility": "list", "priority": 99},
                {"id": "gpt-6.2-sol", "visibility": "list", "priority": 3, "max_context_window": 500000}
            ]
        });
        let models = parse_catalog(&raw).expect("parse");
        assert_eq!(
            models.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(),
            vec!["gpt-6.3-astra", "gpt-6.2-sol", "gpt-6-luna", "gpt-5.6-sol"]
        );
        assert_eq!(models[1].context_window, 500000);
        assert!(models[3].hidden);
    }

    #[test]
    fn parse_rejects_empty_or_unusable_catalog() {
        assert!(parse_catalog(&json!({"models": []})).is_err());
        assert!(parse_catalog(&json!({"data": []})).is_err());
        assert!(parse_catalog(&json!({"models": [{"visibility": "list"}]})).is_err());
    }
}
