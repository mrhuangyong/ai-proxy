//! Provider `sort_order` (migration 034): list order, create append, reorder.
//!
//! NOTE: `ProviderManager` routes through a process-global pool (OnceLock), so
//! all scenarios live inside one test binary / one init.

use ai_proxy_lib::provider::manager::ProviderManager;
use sqlx::SqlitePool;

async fn setup_global() -> SqlitePool {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.db");
    let path = db_path.to_str().unwrap().to_string();
    // Leak the tempdir so the DB file survives for the process lifetime.
    std::mem::forget(dir);
    ai_proxy_lib::db::init::init_db(&path).await.unwrap();
    SqlitePool::connect(&format!("sqlite:{}", path))
        .await
        .unwrap()
}

#[tokio::test]
async fn sort_order_list_reorder_and_append() {
    let pool = setup_global().await;

    // --- migration-style init by name ASC ---
    for (id, name) in [("p1", "zeta"), ("p2", "alpha"), ("p3", "mu")] {
        sqlx::query(
            "INSERT INTO providers (id, name, base_url, format, endpoint_path, upstream_user_agent, enabled) \
             VALUES (?, ?, 'https://x', 'completions', '/v1/chat/completions', '', 1)",
        )
        .bind(id)
        .bind(name)
        .execute(&pool)
        .await
        .unwrap();
    }

    let ids: Vec<(String,)> = sqlx::query_as("SELECT id FROM providers ORDER BY name ASC")
        .fetch_all(&pool)
        .await
        .unwrap();
    for (i, (id,)) in ids.into_iter().enumerate() {
        sqlx::query("UPDATE providers SET sort_order = ? WHERE id = ?")
            .bind(i as i64)
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
    }

    let listed = ProviderManager::list().await.unwrap();
    let names: Vec<_> = listed.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "mu", "zeta"]);
    assert_eq!(listed[0].sort_order, 0);
    assert_eq!(listed[1].sort_order, 1);
    assert_eq!(listed[2].sort_order, 2);

    // --- reorder: zeta, alpha, mu ---
    for (i, id) in ["p1", "p2", "p3"].iter().enumerate() {
        sqlx::query("UPDATE providers SET sort_order = ? WHERE id = ?")
            .bind(i as i64)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }

    let listed = ProviderManager::list().await.unwrap();
    let names: Vec<_> = listed.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["zeta", "alpha", "mu"]);

    // --- append at end via MAX+1 ---
    let next_sort: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(sort_order), -1) + 1 FROM providers")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(next_sort, 3);

    sqlx::query(
        "INSERT INTO providers (id, name, base_url, format, endpoint_path, upstream_user_agent, enabled, sort_order) \
         VALUES ('p4', 'omega', 'https://x', 'completions', '/v1/chat/completions', '', 1, ?)",
    )
    .bind(next_sort)
    .execute(&pool)
    .await
    .unwrap();

    let listed = ProviderManager::list().await.unwrap();
    let names: Vec<_> = listed.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["zeta", "alpha", "mu", "omega"]);
    assert_eq!(listed[3].sort_order, 3);
}
