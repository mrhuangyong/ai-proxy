//! Integration tests for the Codex official (ChatGPT OAuth) channel.
//!
//! Pins the outbound contract end to end: the refreshed OAuth bearer token is
//! used instead of a static API key, the ChatGPT account headers
//! (`chatgpt-account-id`, `OpenAI-Beta`, `originator`) are injected, Responses
//! SSE is relayed byte-for-byte through the passthrough fast-path, and an
//! expiring token triggers a refresh-token grant (JSON, per the official
//! client) whose new credentials are persisted.
//!
//! All scenarios run inside ONE #[tokio::test]: the app uses a process-global
//! DB pool (OnceLock), so a single test binary may only initialize it once.
//! The OAuth token endpoint is redirected to a mock IdP via
//! `AI_PROXY_CODEX_TOKEN_URL` (mirrors the official override env var).

use ai_proxy_lib::codex::oauth;
use ai_proxy_lib::key::store::{decrypt_api_key, encrypt_api_key};
use ai_proxy_lib::server::router::create_router;
use base64::Engine;
use sqlx::SqlitePool;
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Minimal Responses SSE fixture relayed through the codex channel.
const RESPONSES_SSE: &str = concat!(
    "event: response.created\n",
    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
    "event: response.output_text.delta\n",
    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\",\"sequence_number\":1}\n\n",
    "event: response.completed\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}}\n\n",
);

fn make_id_token(exp_offset_secs: i64) -> String {
    let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let payload = serde_json::json!({
        "iss": "https://auth.openai.com",
        "exp": chrono::Utc::now().timestamp() + exp_offset_secs,
        "email": "user@example.com",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acc-test-123",
            "chatgpt_plan_type": "plus"
        }
    });
    format!(
        "{}.{}.{}",
        encode(br#"{"alg":"RS256"}"#),
        encode(serde_json::to_string(&payload).unwrap().as_bytes()),
        "fake-signature"
    )
}

async fn seed_codex_provider(pool: &SqlitePool, upstream_uri: &str, pid: &str, model_name: &str) {
    sqlx::query(&format!(
        "INSERT INTO providers (id, name, base_url, format, endpoint_path, upstream_user_agent, enabled, provider_kind) \
         VALUES ('{pid}','codex-{pid}','{uri}/codex','responses','/responses','',1,'codex_oauth')",
        pid = pid,
        uri = upstream_uri,
    ))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(&format!(
        "INSERT INTO provider_protocols (id, provider_id, format, base_url, endpoint_path, is_primary) \
         VALUES ('pp-{pid}','{pid}','responses',NULL,'/responses',1)",
        pid = pid,
    ))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(&format!(
        "INSERT INTO provider_models (id, provider_id, model_name, target_model, enabled, context_window) \
         VALUES ('m-{pid}','{pid}','{model}',NULL,1,272000)",
        pid = pid,
        model = model_name,
    ))
    .execute(pool)
    .await
    .unwrap();
}

/// Insert a codex_accounts row for `pid` with the given tokens/expiry.
async fn seed_codex_account(
    pool: &SqlitePool,
    pid: &str,
    access_token: &str,
    refresh_token: &str,
    expires_in_secs: i64,
) {
    let (enc_access, access_nonce) = encrypt_api_key(access_token).unwrap();
    let (enc_refresh, refresh_nonce) = encrypt_api_key(refresh_token).unwrap();
    let expires_at = chrono::Utc::now().timestamp() + expires_in_secs;
    sqlx::query(
        "INSERT INTO codex_accounts \
         (id, provider_id, chatgpt_account_id, email, plan_type, \
          encrypted_access_token, access_nonce, encrypted_refresh_token, refresh_nonce, \
          expires_at, last_refresh_at, status) \
         VALUES (?1, ?2, 'acc-test-123', 'user@example.com', 'plus', ?3, ?4, ?5, ?6, ?7, NULL, 'active')",
    )
    .bind(format!("acc-{}", pid))
    .bind(pid)
    .bind(&enc_access)
    .bind(access_nonce.to_vec())
    .bind(&enc_refresh)
    .bind(refresh_nonce.to_vec())
    .bind(expires_at.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn mount_responses_sse(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(RESPONSES_SSE.as_bytes().to_vec(), "text/event-stream"),
        )
        .mount(server)
        .await;
}

async fn post_responses(addr: &std::net::SocketAddr, model: &str) -> (reqwest::StatusCode, String) {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{}/v1/responses", addr))
        .header("authorization", "Bearer any")
        .json(&serde_json::json!({
            "model": model,
            "stream": true,
            "input": "hi",
        }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    (status, resp.text().await.unwrap())
}

#[tokio::test]
async fn codex_channel_end_to_end() {
    // Point OAuth grants at a mock IdP (set before any request can refresh).
    let idp = MockServer::start().await;
    std::env::set_var(
        "AI_PROXY_CODEX_TOKEN_URL",
        format!("{}/oauth/token", idp.uri()),
    );

    // Global DB init (runs migrations incl. 031) — once per process.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.db");
    ai_proxy_lib::db::init::init_db(db_path.to_str().unwrap())
        .await
        .unwrap();
    let pool = SqlitePool::connect(&format!("sqlite:{}", db_path.to_str().unwrap()))
        .await
        .unwrap();

    let router = create_router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    // ── Scenario 1: fresh token → bearer + account headers + SSE relay ────
    let server1 = MockServer::start().await;
    mount_responses_sse(&server1).await;
    seed_codex_provider(&pool, &server1.uri(), "codex1", "gpt-5.1-codex").await;
    seed_codex_account(
        &pool,
        "codex1",
        "fresh-access-token",
        "fresh-refresh-token",
        3600,
    )
    .await;

    let (status, body) = post_responses(&addr, "gpt-5.1-codex").await;
    assert_eq!(status, 200, "codex passthrough request should succeed");
    assert_eq!(body, RESPONSES_SSE, "SSE must be relayed byte-for-byte");

    let received = server1.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let headers = &received[0].headers;
    assert_eq!(
        headers.get("authorization").and_then(|v| v.to_str().ok()),
        Some("Bearer fresh-access-token"),
        "the OAuth access token must be the bearer credential"
    );
    assert_eq!(
        headers
            .get("chatgpt-account-id")
            .and_then(|v| v.to_str().ok()),
        Some("acc-test-123"),
        "chatgpt-account-id header required"
    );
    assert_eq!(
        headers.get("openai-beta").and_then(|v| v.to_str().ok()),
        Some("responses=experimental"),
        "OpenAI-Beta header required"
    );
    assert_eq!(
        headers.get("originator").and_then(|v| v.to_str().ok()),
        Some("codex_cli_rs"),
        "originator header required"
    );
    let upstream_body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    assert_eq!(upstream_body["model"], "gpt-5.1-codex");

    // ── Scenario 2: expired token → proactive JSON refresh → new bearer ───
    let new_id_token = make_id_token(7200);
    let new_exp = {
        let payload_b64 = new_id_token.split('.').nth(1).unwrap();
        let payload: serde_json::Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload_b64)
                .unwrap(),
        )
        .unwrap();
        payload["exp"].as_i64().unwrap()
    };
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_json(serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": "app_EMoamEEZ73f0CkXaXp7hrann",
            "refresh_token": "stale-refresh-token"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id_token": new_id_token,
            "access_token": "refreshed-access-token",
            "refresh_token": "rotated-refresh-token"
        })))
        .expect(1)
        .mount(&idp)
        .await;

    let server2 = MockServer::start().await;
    mount_responses_sse(&server2).await;
    seed_codex_provider(&pool, &server2.uri(), "codex2", "gpt-5-codex").await;
    seed_codex_account(
        &pool,
        "codex2",
        "stale-access-token",
        "stale-refresh-token",
        -60,
    )
    .await;

    let (status, body) = post_responses(&addr, "gpt-5-codex").await;
    assert_eq!(status, 200);
    assert_eq!(body, RESPONSES_SSE);

    let received = server2.received_requests().await.unwrap();
    assert_eq!(
        received[0]
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer refreshed-access-token"),
        "the refreshed token must be used for the upstream call"
    );

    // The refresh grant hit the mock IdP (expect(1) above enforces the count).
    // Persisted credentials must be rotated in the DB (incl. id_token for auth.json inject).
    let row: (Vec<u8>, Vec<u8>, String, Option<Vec<u8>>, Option<Vec<u8>>) = sqlx::query_as(
        "SELECT encrypted_access_token, access_nonce, expires_at, encrypted_id_token, id_nonce \
         FROM codex_accounts WHERE provider_id = 'codex2'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&row.1);
    let stored_access = decrypt_api_key(&row.0, &nonce).unwrap();
    assert_eq!(stored_access, "refreshed-access-token");
    assert_eq!(row.2, new_exp.to_string());
    let enc_id = row.3.expect("id_token must be persisted after refresh");
    let id_nonce_bytes = row.4.expect("id_nonce must be persisted after refresh");
    let mut id_nonce = [0u8; 12];
    id_nonce.copy_from_slice(&id_nonce_bytes);
    let stored_id = decrypt_api_key(&enc_id, &id_nonce).unwrap();
    assert_eq!(stored_id, new_id_token);

    // ── Scenario 3: permanent refresh failure → account marked expired ────
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_json(serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": "app_EMoamEEZ73f0CkXaXp7hrann",
            "refresh_token": "dead-refresh-token"
        })))
        .respond_with(
            ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": "invalid_grant"})),
        )
        .mount(&idp)
        .await;

    let server3 = MockServer::start().await;
    mount_responses_sse(&server3).await;
    seed_codex_provider(&pool, &server3.uri(), "codex3", "gpt-5").await;
    seed_codex_account(
        &pool,
        "codex3",
        "stale-access-token",
        "dead-refresh-token",
        -60,
    )
    .await;

    let (status, _) = post_responses(&addr, "gpt-5").await;
    assert_eq!(
        status, 502,
        "permanent refresh failure must surface an error"
    );

    let status: String =
        sqlx::query_scalar("SELECT status FROM codex_accounts WHERE provider_id = 'codex3'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "expired", "account must be marked expired");

    // ── Scenario 4: codex provider with no account → clear error ──────────
    let server4 = MockServer::start().await;
    mount_responses_sse(&server4).await;
    seed_codex_provider(&pool, &server4.uri(), "codex4", "gpt-5.1").await;

    let (status, body) = post_responses(&addr, "gpt-5.1").await;
    assert_eq!(status, 502);
    assert!(
        body.contains("尚未登录") || body.contains("登录"),
        "error should tell the user to log in first: {}",
        body
    );

    // ── Scenario 5: refresh error classification (permanent vs transient) ─
    // Distinct refresh tokens route to per-outcome mocks on the same IdP.
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_json(serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": "app_EMoamEEZ73f0CkXaXp7hrann",
            "refresh_token": "classify-permanent"
        })))
        .respond_with(
            ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": "invalid_grant"})),
        )
        .mount(&idp)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_json(serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": "app_EMoamEEZ73f0CkXaXp7hrann",
            "refresh_token": "classify-transient"
        })))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&idp)
        .await;

    match oauth::refresh_tokens("classify-permanent").await {
        Err(oauth::RefreshError::Permanent(msg)) => {
            assert!(msg.contains("invalid_grant"), "got: {}", msg);
        }
        other => panic!("expected Permanent, got {:?}", other.map(|_| ())),
    }
    match oauth::refresh_tokens("classify-transient").await {
        Err(oauth::RefreshError::Transient(_)) => {}
        other => panic!("expected Transient, got {:?}", other.map(|_| ())),
    }

    // ── Scenario 6: expired account auto-recovers from a matching local ───
    // ~/.codex/auth.json (the rotation-sharing case: the local CLI refreshed
    // first, our stored token died). Also exercises the OpenAI-style object
    // rejection body + 401 classification.
    let home_tmp = tempfile::tempdir().unwrap();
    let codex_dir = home_tmp.path().join(".codex");
    std::fs::create_dir_all(&codex_dir).unwrap();
    let local_id_token = make_id_token(3600);
    std::fs::write(
        codex_dir.join("auth.json"),
        serde_json::json!({
            "tokens": {
                "id_token": local_id_token,
                "access_token": "local-access",
                "refresh_token": "local-fresh-refresh",
                "account_id": "acc-test-123"
            }
        })
        .to_string(),
    )
    .unwrap();
    std::env::set_var("HOME", home_tmp.path());

    // The dead stored token gets the real-world 401 object-form rejection.
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_json(serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": "app_EMoamEEZ73f0CkXaXp7hrann",
            "refresh_token": "dead-shared-token"
        })))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "error": {
                "message": "Invalid refresh token.",
                "type": "invalid_request_error",
                "param": null,
                "code": "invalid_refresh_token"
            }
        })))
        .mount(&idp)
        .await;
    // The auth.json token still works.
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_json(serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": "app_EMoamEEZ73f0CkXaXp7hrann",
            "refresh_token": "local-fresh-refresh"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id_token": make_id_token(7200),
            "access_token": "recovered-access-token",
            "refresh_token": "recovered-refresh-token"
        })))
        .mount(&idp)
        .await;

    let server6 = MockServer::start().await;
    mount_responses_sse(&server6).await;
    seed_codex_provider(&pool, &server6.uri(), "codex6", "gpt-5.1-codex-mini").await;
    seed_codex_account(
        &pool,
        "codex6",
        "dead-access-token",
        "dead-shared-token",
        -60,
    )
    .await;
    // Mirror the stuck state: the account was already marked expired.
    sqlx::query("UPDATE codex_accounts SET status = 'expired' WHERE provider_id = 'codex6'")
        .execute(&pool)
        .await
        .unwrap();

    let (status, body) = post_responses(&addr, "gpt-5.1-codex-mini").await;
    assert_eq!(status, 200, "recovery should unblock the request: {}", body);

    let received = server6.received_requests().await.unwrap();
    assert_eq!(
        received[0]
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer recovered-access-token"),
        "the recovered token must be used for the upstream call"
    );

    let (status, last_error): (String, Option<String>) = sqlx::query_as(
        "SELECT status, last_error FROM codex_accounts WHERE provider_id = 'codex6'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        status, "active",
        "account must be re-activated after recovery"
    );
    assert!(
        last_error.is_none(),
        "last_error must be cleared: {:?}",
        last_error
    );

    // ── Scenario 7: auth.json fossil — SAME dead refresh token ────────────
    // The imported channel and auth.json share one token that the server
    // rejects (e.g. the local CLI moved credentials to the keyring). Recovery
    // must refuse, mark expired, and the error must tell the user precisely
    // why import cannot save the channel.
    let home_tmp7 = tempfile::tempdir().unwrap();
    let codex_dir7 = home_tmp7.path().join(".codex");
    std::fs::create_dir_all(&codex_dir7).unwrap();
    std::fs::write(
        codex_dir7.join("auth.json"),
        serde_json::json!({
            "tokens": {
                "id_token": make_id_token(3600),
                "access_token": "fossil-access",
                "refresh_token": "fossil-dead-token",
                "account_id": "acc-test-123"
            }
        })
        .to_string(),
    )
    .unwrap();
    std::env::set_var("HOME", home_tmp7.path());

    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_json(serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": "app_EMoamEEZ73f0CkXaXp7hrann",
            "refresh_token": "fossil-dead-token"
        })))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "error": {
                "message": "Invalid refresh token.",
                "type": "invalid_request_error",
                "code": "invalid_refresh_token"
            }
        })))
        .mount(&idp)
        .await;

    let server7 = MockServer::start().await;
    mount_responses_sse(&server7).await;
    // Unique model slug: "gpt-5-codex" would collide with codex2's model and
    // route there instead of this provider.
    seed_codex_provider(&pool, &server7.uri(), "codex7", "gpt-5-codex-fossil").await;
    seed_codex_account(&pool, "codex7", "fossil-access", "fossil-dead-token", -60).await;

    let (status, _) = post_responses(&addr, "gpt-5-codex-fossil").await;
    assert_eq!(status, 502);

    let (status, last_error): (String, Option<String>) = sqlx::query_as(
        "SELECT status, last_error FROM codex_accounts WHERE provider_id = 'codex7'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "expired");
    let last_error = last_error.expect("fossil case must record a reason");
    assert!(
        last_error.contains("auth.json") && last_error.contains("重新登录"),
        "fossil refusal must explain the situation: {}",
        last_error
    );

    // ── Scenario 8: paste credential JSON → bound & active, then echoed ───
    // The management endpoint accepts a full auth.json document or the bare
    // tokens object and binds it to the channel. Server-mode /api sits behind
    // the JWT middleware, so mint a token with the same secret first.
    let server8 = MockServer::start().await;
    mount_responses_sse(&server8).await;
    seed_codex_provider(&pool, &server8.uri(), "codex8", "gpt-5-codex-paste").await;

    let jwt_secret = std::env::var("AI_PROXY_JWT_SECRET")
        .unwrap_or_else(|_| "ai-proxy-default-jwt-secret-change-in-production".into());
    let now = chrono::Utc::now().timestamp() as usize;
    let jwt_claims = serde_json::json!({
        "sub": "tester",
        "username": "tester",
        "role": "admin",
        "exp": now + 3600,
    });
    let jwt = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &jwt_claims,
        &jsonwebtoken::EncodingKey::from_secret(jwt_secret.as_bytes()),
    )
    .unwrap();

    let paste_id_token = make_id_token(3600);
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{}/api/codex/import-json", addr))
        .header("authorization", format!("Bearer {jwt}"))
        .json(&serde_json::json!({
            "provider_id": "codex8",
            "credential_json": {
                "id_token": paste_id_token,
                "access_token": "pasted-access-token",
                "refresh_token": "pasted-refresh-token"
            }
        }))
        .send()
        .await
        .unwrap();
    let import_status = resp.status();
    let import_body = resp.text().await.unwrap_or_default();
    assert_eq!(
        import_status, 200,
        "import-json must succeed, body: {}",
        import_body
    );
    let body: serde_json::Value =
        serde_json::from_str(&import_body).expect("import-json must return JSON");
    assert_eq!(body["success"], true);
    assert_eq!(body["data"]["status"], "active");
    assert_eq!(body["data"]["chatgpt_account_id"], "acc-test-123");

    let (status, account): (String, Option<String>) = sqlx::query_as(
        "SELECT status, chatgpt_account_id FROM codex_accounts WHERE provider_id = 'codex8'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "active");
    assert_eq!(account.as_deref(), Some("acc-test-123"));

    // The bound token is live: a chat request refreshes against the IdP with
    // the pasted refresh token and uses the rotated access token upstream.
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_json(serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": "app_EMoamEEZ73f0CkXaXp7hrann",
            "refresh_token": "pasted-refresh-token"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id_token": make_id_token(7200),
            "access_token": "pasted-rotated-access",
            "refresh_token": "pasted-rotated-refresh"
        })))
        .mount(&idp)
        .await;
    // Seed a PAST expiry so the request triggers a refresh through the paste.
    sqlx::query("UPDATE codex_accounts SET expires_at = ? WHERE provider_id = 'codex8'")
        .bind((chrono::Utc::now().timestamp() - 30).to_string())
        .execute(&pool)
        .await
        .unwrap();

    let (status, _) = post_responses(&addr, "gpt-5-codex-paste").await;
    assert_eq!(status, 200);
    let received = server8.received_requests().await.unwrap();
    assert_eq!(
        received[0]
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer pasted-rotated-access"),
        "the pasted credential chain must drive the upstream call"
    );

    // Echo: GET the stored credential back as an auth.json-shaped document.
    let resp = client
        .get(format!(
            "http://{}/api/codex/accounts/codex8/credential",
            addr
        ))
        .header("authorization", format!("Bearer {jwt}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "credential echo must succeed");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["success"], true);
    let doc = &body["data"];
    assert_eq!(doc["auth_mode"], "chatgpt");
    assert_eq!(doc["tokens"]["access_token"], "pasted-rotated-access");
    assert_eq!(doc["tokens"]["refresh_token"], "pasted-rotated-refresh");
    assert_eq!(doc["tokens"]["account_id"], "acc-test-123");
}
