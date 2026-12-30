//! Tests for SQLite migration compatibility across released schema versions.

use lclq::storage::StorageBackend;
use lclq::storage::sqlite::{SqliteBackend, SqliteConfig};
use sha2::{Digest, Sha384};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

fn temp_db_path(name: &str) -> String {
    let path = std::env::temp_dir().join(format!("lclq_{}_{}.db", name, uuid::Uuid::new_v4()));
    path.to_string_lossy().into_owned()
}

async fn open_pool(path: &str) -> sqlx::SqlitePool {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap()
}

const MIGRATIONS_TABLE: &str = r#"
CREATE TABLE IF NOT EXISTS _sqlx_migrations (
    version BIGINT PRIMARY KEY,
    description TEXT NOT NULL,
    installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    success BOOLEAN NOT NULL,
    checksum BLOB NOT NULL,
    execution_time BIGINT NOT NULL
);
"#;

async fn assert_push_subscription_works(backend: &SqliteBackend) {
    use lclq::types::{PushConfig, RetryPolicy, SubscriptionConfig};
    use std::collections::HashMap;

    backend
        .create_queue(lclq::types::QueueConfig {
            id: "p:t".to_string(),
            name: "projects/p/topics/t".to_string(),
            queue_type: lclq::types::QueueType::PubSubTopic,
            visibility_timeout: 30,
            message_retention_period: 604800,
            max_message_size: 262144,
            delay_seconds: 0,
            dlq_config: None,
            content_based_deduplication: false,
            tags: HashMap::new(),
            redrive_allow_policy: None,
        })
        .await
        .unwrap();

    backend
        .create_subscription(SubscriptionConfig {
            id: "p:s".to_string(),
            name: "projects/p/subscriptions/s".to_string(),
            topic_id: "p:t".to_string(),
            ack_deadline_seconds: 30,
            message_retention_duration: 604800,
            enable_message_ordering: false,
            filter: None,
            dead_letter_policy: None,
            push_config: Some(PushConfig {
                endpoint: "https://example.com/hook".to_string(),
                retry_policy: Some(RetryPolicy {
                    min_backoff_seconds: 10,
                    max_backoff_seconds: 600,
                    max_attempts: 5,
                }),
                timeout_seconds: Some(30),
                attributes: Default::default(),
            }),
        })
        .await
        .unwrap();

    let sub = backend.get_subscription("p:s").await.unwrap();
    assert_eq!(
        sub.push_config.unwrap().endpoint,
        "https://example.com/hook"
    );
}

/// A database created by v0.1.0 only has the original initial migration applied.
#[tokio::test]
async fn test_v010_database_upgrades_and_supports_push_subscriptions() {
    let path = temp_db_path("v010_upgrade");
    let initial_sql = include_str!("../migrations/sqlite/20250101000000_initial_schema.sql");
    let checksum = Sha384::digest(initial_sql.as_bytes());

    let pool = open_pool(&path).await;
    sqlx::raw_sql(initial_sql).execute(&pool).await.unwrap();
    sqlx::raw_sql(MIGRATIONS_TABLE)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (20250101000000, 'initial schema', TRUE, ?, 0)",
    )
    .bind(&checksum[..])
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let backend = SqliteBackend::new(SqliteConfig {
        database_path: path.clone(),
        max_connections: 2,
    })
    .await
    .expect("v0.1.0 database must open");

    assert_push_subscription_works(&backend).await;
    let _ = std::fs::remove_file(&path);
}

/// A database created by v0.2.0-v0.2.2 recorded a checksum for the edited
/// initial migration and already has the push columns in `subscriptions`.
#[tokio::test]
async fn test_v022_database_upgrades_after_initial_migration_restore() {
    let path = temp_db_path("v022_upgrade");

    // Create a current database, then rewrite its migration history to look like v0.2.2.
    let backend = SqliteBackend::new(SqliteConfig {
        database_path: path.clone(),
        max_connections: 2,
    })
    .await
    .unwrap();
    assert_push_subscription_works(&backend).await;

    let pool = open_pool(&path).await;
    sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = 20250101000000")
        .bind(&b"edited initial migration"[..])
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 20250103000000")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let reopened = SqliteBackend::new(SqliteConfig {
        database_path: path.clone(),
        max_connections: 2,
    })
    .await
    .expect("v0.2.2 database must still open");

    let sub = reopened.get_subscription("p:s").await.unwrap();
    assert_eq!(
        sub.push_config.unwrap().endpoint,
        "https://example.com/hook"
    );
    let _ = std::fs::remove_file(&path);
}
