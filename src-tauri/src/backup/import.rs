use base64::{engine::general_purpose::STANDARD as B64, Engine};
use sqlx::{Row, SqlitePool};
use std::collections::HashMap;

use super::bundle::BackupBundle;
use super::crypto::{derive_key, passphrase_decrypt};
use super::error::{BackupError, BackupResult};
use super::export::read_stored_passphrase;
use super::sensitive::is_sensitive_setting_key;
use crate::key::store::encrypt_api_key;

/// Decrypt-sensitive columns back to DB-insertable values and write all tables.
/// On any error before the transaction begins, the DB is left untouched.
pub async fn import_bundle(
    pool: &SqlitePool,
    bytes: &[u8],
    passphrase: Option<&str>,
) -> BackupResult<()> {
    // 1. Parse + decrypt-validate BEFORE touching the DB.
    let bundle: BackupBundle = serde_json::from_slice(bytes)?;
    if bundle.version != 1 {
        return Err(BackupError::UnsupportedVersion(bundle.version));
    }
    let passphrase = match passphrase {
        Some(p) => p.to_string(),
        None => read_stored_passphrase(pool).await?,
    };
    let salt = B64
        .decode(&bundle.kdf.salt)
        .map_err(|_| BackupError::InvalidFormat)?;
    let key = derive_key(&passphrase, &salt);

    // Decrypt sensitive fields back to DB form.
    let mut data = bundle.data;
    // Defensive: never let an imported bundle clobber machine-bound secrets.
    // These are set per-machine via the passphrase / sync-config UIs.
    data.settings.retain(|row| {
        let k = row.get("key").and_then(|v| v.as_str()).unwrap_or("");
        !matches!(k, "backup_passphrase" | "sync_webdav_password")
    });
    decrypt_api_keys(&mut data.api_keys, &key)?;
    decrypt_codex_accounts(&mut data.codex_accounts, &key)?;
    decrypt_sensitive_settings(&mut data.settings, &key)?;
    decrypt_mcp_secrets(&mut data.mcp_servers, &key)?;

    // 2. Transactional DELETE + INSERT per table. Atomicity is guaranteed by the
    // transaction — the old `write_pre_restore_snapshot` was a no-op that lied
    // about saving a snapshot (it computed a bundle then discarded it).
    let int_cols = integer_columns(pool).await?;
    // codex_accounts (migration 031) is the only optional table: a schema that
    // predates it must not fail the whole import — codex rows are simply not
    // restored there (production always runs init_db first, so this only
    // guards exotic/manual schemas).
    let has_codex_accounts: bool = sqlx::query_scalar(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'codex_accounts'",
    )
    .fetch_one(pool)
    .await
    .unwrap_or(false);
    let mut tx = pool.begin().await?;
    let mut tables: Vec<(&str, &Vec<serde_json::Value>)> = vec![
        ("providers", &data.providers),
        ("provider_protocols", &data.provider_protocols),
        ("provider_models", &data.provider_models),
        ("api_keys", &data.api_keys),
        ("interceptor_rules", &data.interceptor_rules),
        ("virtual_models", &data.virtual_models),
        ("virtual_model_mappings", &data.virtual_model_mappings),
        ("mcp_servers", &data.mcp_servers),
        ("mcp_app_bindings", &data.mcp_app_bindings),
        ("app_configs", &data.app_configs),
        ("users", &data.users),
        ("settings", &data.settings),
    ];
    if has_codex_accounts {
        tables.push(("codex_accounts", &data.codex_accounts));
    }
    for (table, rows) in tables {
        sqlx::query(&format!("DELETE FROM {}", table))
            .execute(&mut *tx)
            .await?;
        for row in rows {
            insert_row(&mut tx, table, row, &int_cols).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Column names whose declared type is INTEGER for each backed-up table.
///
/// Used to undo the legacy export corruption where NULL was flattened to `""`:
/// an empty string bound into an INTEGER column is stored as TEXT `''` (SQLite
/// only converts numeric-looking text), which later breaks `Option<i64>` decode.
/// Tables/columns are hardcoded constants from the import list, not user input.
async fn integer_columns(pool: &SqlitePool) -> BackupResult<HashMap<&'static str, Vec<String>>> {
    let tables = [
        "providers",
        "provider_protocols",
        "provider_models",
        "api_keys",
        "codex_accounts",
        "interceptor_rules",
        "virtual_models",
        "virtual_model_mappings",
        "mcp_servers",
        "mcp_app_bindings",
        "app_configs",
        "users",
        "settings",
    ];
    let mut out = HashMap::new();
    for table in tables {
        let cols = sqlx::query(&format!("PRAGMA table_info({})", table))
            .fetch_all(pool)
            .await?;
        let mut ints = Vec::new();
        for col in &cols {
            let ty: String = col.try_get("type").unwrap_or_default();
            if ty.to_ascii_uppercase() == "INTEGER" {
                ints.push(col.try_get::<String, _>("name")?);
            }
        }
        out.insert(table, ints);
    }
    Ok(out)
}

/// Schema knowledge: which (table, column) pairs are BLOB. api_keys and
/// codex_accounts carry encrypted BLOB pairs; all other columns are
/// TEXT/INTEGER and are stored/restored as strings — SQLite applies column
/// affinity on insert.
fn is_blob_column(table: &str, col: &str) -> bool {
    matches!(
        (table, col),
        ("api_keys", "encrypted_key")
            | ("api_keys", "nonce")
            | ("codex_accounts", "encrypted_access_token")
            | ("codex_accounts", "access_nonce")
            | ("codex_accounts", "encrypted_refresh_token")
            | ("codex_accounts", "refresh_nonce")
            | ("codex_accounts", "encrypted_id_token")
            | ("codex_accounts", "id_nonce")
    )
}

async fn insert_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    table: &str,
    row: &serde_json::Value,
    int_cols: &HashMap<&'static str, Vec<String>>,
) -> BackupResult<()> {
    let obj = row.as_object().ok_or(BackupError::InvalidFormat)?;
    let cols: Vec<&String> = obj.keys().collect();
    let placeholders: Vec<&str> = cols.iter().map(|_| "?").collect();
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        table,
        cols.iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>()
            .join(","),
        placeholders.join(",")
    );
    let ints = int_cols.get(table).cloned().unwrap_or_default();
    let mut q = sqlx::query(&sql);
    for c in &cols {
        let v = &obj[*c];
        // Bind the value according to its JSON type so SQLite column affinity is
        // applied correctly. INTEGER columns must be bound as i64 (NOT as the
        // string form of the number), otherwise CHECK constraints or affinity
        // rules that compare numerically can reject the row. NULL stays NULL.
        if v.is_null() {
            q = q.bind(None::<String>);
        } else if is_blob_column(table, c) {
            // BLOB column: value is a base64 string → decode back to bytes so the
            // stored BLOB has the right bytes (and affinity keeps it BLOB).
            let s = v.as_str().unwrap_or_default().to_string();
            if s.is_empty() {
                // Non-string BLOB value (shouldn't happen) → fall back to its
                // JSON string form so decoding can still be attempted.
                return Err(BackupError::InvalidFormat);
            }
            let bytes = B64.decode(&s).map_err(|_| BackupError::InvalidFormat)?;
            q = q.bind(bytes);
        } else if let Some(n) = v.as_i64() {
            q = q.bind(n);
        } else if let Some(f) = v.as_f64() {
            q = q.bind(f);
        } else if let Some(b) = v.as_bool() {
            q = q.bind(b);
        } else if let Some(s) = v.as_str() {
            // Legacy bundles flattened NULL to ""; for INTEGER columns bind that
            // as NULL so the column keeps integer affinity ("" would be stored
            // as TEXT and break Option<i64> decoding). Non-empty strings in
            // INTEGER columns are left as-is (SQLite applies affinity).
            if s.is_empty() && ints.iter().any(|ic| ic == *c) {
                q = q.bind(None::<String>);
            } else {
                q = q.bind(s);
            }
        } else {
            // Fallback: bind the JSON stringification (numbers already handled
            // above; this catches objects/arrays which shouldn't appear in a row).
            q = q.bind(v.to_string());
        }
    }
    q.execute(&mut **tx).await?;
    Ok(())
}

fn decrypt_api_keys(rows: &mut [serde_json::Value], key: &[u8; 32]) -> BackupResult<()> {
    for row in rows.iter_mut() {
        let obj = row.as_object_mut().ok_or(BackupError::InvalidFormat)?;
        let ct_b64 = obj
            .get("encrypted_key")
            .and_then(|v| v.as_str())
            .ok_or(BackupError::InvalidFormat)?;
        let nonce_b64 = obj
            .get("nonce")
            .and_then(|v| v.as_str())
            .ok_or(BackupError::InvalidFormat)?;
        let ct = B64.decode(ct_b64).map_err(|_| BackupError::InvalidFormat)?;
        let nonce_bytes = B64
            .decode(nonce_b64)
            .map_err(|_| BackupError::InvalidFormat)?;
        let nonce_arr: [u8; 12] = nonce_bytes
            .as_slice()
            .try_into()
            .map_err(|_| BackupError::InvalidFormat)?;
        let plain = passphrase_decrypt(&ct, &nonce_arr, key)?; // plaintext key bytes
                                                               // Re-encrypt with machine master key, store as base64 (will be decoded to bytes on insert)
        let (new_ct, new_nonce) =
            encrypt_api_key(std::str::from_utf8(&plain).map_err(|_| BackupError::InvalidFormat)?)
                .map_err(|e| BackupError::Other(e.to_string()))?;
        obj.insert("encrypted_key".into(), B64.encode(new_ct).into());
        obj.insert("nonce".into(), B64.encode(new_nonce).into());
    }
    Ok(())
}

/// Inverse of `encrypt_codex_accounts`: passphrase-encrypted token pairs back
/// to machine-master-key BLOBs. Pre-031 bundles have an empty list → no-op.
/// `id_token` is optional (pre-032 / legacy rows).
fn decrypt_codex_accounts(rows: &mut [serde_json::Value], key: &[u8; 32]) -> BackupResult<()> {
    for row in rows.iter_mut() {
        let obj = row.as_object_mut().ok_or(BackupError::InvalidFormat)?;
        for (blob_col, nonce_col, required) in [
            ("encrypted_access_token", "access_nonce", true),
            ("encrypted_refresh_token", "refresh_nonce", true),
            ("encrypted_id_token", "id_nonce", false),
        ] {
            let ct_b64 = obj.get(blob_col).and_then(|v| v.as_str());
            let nonce_b64 = obj.get(nonce_col).and_then(|v| v.as_str());
            match (ct_b64, nonce_b64) {
                (Some(ct_b64), Some(nonce_b64)) if !ct_b64.is_empty() && !nonce_b64.is_empty() => {
                    let ct = B64.decode(ct_b64).map_err(|_| BackupError::InvalidFormat)?;
                    let nonce_bytes = B64
                        .decode(nonce_b64)
                        .map_err(|_| BackupError::InvalidFormat)?;
                    let nonce_arr: [u8; 12] = nonce_bytes
                        .as_slice()
                        .try_into()
                        .map_err(|_| BackupError::InvalidFormat)?;
                    let plain = passphrase_decrypt(&ct, &nonce_arr, key)?;
                    let (new_ct, new_nonce) = encrypt_api_key(
                        std::str::from_utf8(&plain).map_err(|_| BackupError::InvalidFormat)?,
                    )
                    .map_err(|e| BackupError::Other(e.to_string()))?;
                    obj.insert(blob_col.into(), B64.encode(new_ct).into());
                    obj.insert(nonce_col.into(), B64.encode(new_nonce).into());
                }
                _ if required => return Err(BackupError::InvalidFormat),
                _ => {}
            }
        }
    }
    Ok(())
}

fn decrypt_sensitive_settings(rows: &mut [serde_json::Value], key: &[u8; 32]) -> BackupResult<()> {
    for row in rows.iter_mut() {
        let obj = row.as_object_mut().ok_or(BackupError::InvalidFormat)?;
        let k = obj
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if is_sensitive_setting_key(&k) {
            if let Some(val) = obj.get("value").and_then(|v| v.as_str()).map(String::from) {
                if let Some(rest) = val.strip_prefix("enc:") {
                    let parts: Vec<&str> = rest.splitn(2, ':').collect();
                    if parts.len() == 2 {
                        let nonce = B64
                            .decode(parts[0])
                            .map_err(|_| BackupError::InvalidFormat)?;
                        let ct = B64
                            .decode(parts[1])
                            .map_err(|_| BackupError::InvalidFormat)?;
                        let nonce_arr: [u8; 12] = nonce
                            .as_slice()
                            .try_into()
                            .map_err(|_| BackupError::InvalidFormat)?;
                        let plain = passphrase_decrypt(&ct, &nonce_arr, key)?;
                        obj.insert(
                            "value".into(),
                            String::from_utf8(plain)
                                .map_err(|_| BackupError::InvalidFormat)?
                                .into(),
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

fn decrypt_mcp_secrets(rows: &mut [serde_json::Value], key: &[u8; 32]) -> BackupResult<()> {
    for row in rows.iter_mut() {
        let obj = row.as_object_mut().ok_or(BackupError::InvalidFormat)?;
        for col in &["env", "headers"] {
            if let Some(val) = obj.get(*col).and_then(|v| v.as_str()).map(String::from) {
                if let Some(rest) = val.strip_prefix("enc:") {
                    let parts: Vec<&str> = rest.splitn(2, ':').collect();
                    if parts.len() == 2 {
                        let nonce = B64
                            .decode(parts[0])
                            .map_err(|_| BackupError::InvalidFormat)?;
                        let ct = B64
                            .decode(parts[1])
                            .map_err(|_| BackupError::InvalidFormat)?;
                        let nonce_arr: [u8; 12] = nonce
                            .as_slice()
                            .try_into()
                            .map_err(|_| BackupError::InvalidFormat)?;
                        let plain = passphrase_decrypt(&ct, &nonce_arr, key)?;
                        obj.insert(
                            (*col).into(),
                            String::from_utf8(plain)
                                .map_err(|_| BackupError::InvalidFormat)?
                                .into(),
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use super::super::sensitive::mcp_json_has_secret;

    #[test]
    fn mcp_secret_helper_compiles() {
        // Smoke test ensuring the sensitive helper is reachable.
        assert!(mcp_json_has_secret(r#"{"token":"x"}"#));
    }
}
