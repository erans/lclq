//! Integration tests for SQLite subscription storage with push config

use lclq::storage::StorageBackend;
use lclq::storage::sqlite::{SqliteBackend, SqliteConfig};
use lclq::types::{PushConfig, QueueConfig, QueueType, RetryPolicy, SubscriptionConfig};

#[tokio::test]
async fn test_sqlite_push_subscription() {
    // Create SQLite backend with in-memory database
    let config = SqliteConfig {
        database_path: "file:memdb_push_sub?mode=memory&cache=shared".to_string(),
        max_connections: 5,
    };

    let backend = SqliteBackend::new(config)
        .await
        .expect("Failed to create backend");

    // Create topic first (required for foreign key constraint)
    let topic = QueueConfig {
        id: "test:topic".to_string(),
        name: "test-topic".to_string(),
        queue_type: QueueType::PubSubTopic,
        visibility_timeout: 30,
        message_retention_period: 604800,
        max_message_size: 262144,
        delay_seconds: 0,
        dlq_config: None,
        content_based_deduplication: false,
        tags: std::collections::HashMap::new(),
        redrive_allow_policy: None,
    };
    backend
        .create_queue(topic)
        .await
        .expect("Failed to create topic");

    // Create push subscription
    let push_sub = SubscriptionConfig {
        id: "test:push-sub".to_string(),
        name: "test-push-sub".to_string(),
        topic_id: "test:topic".to_string(),
        ack_deadline_seconds: 30,
        message_retention_duration: 604800,
        enable_message_ordering: false,
        filter: None,
        dead_letter_policy: None,
        push_config: Some(PushConfig {
            endpoint: "https://example.com/webhook".to_string(),
            retry_policy: Some(RetryPolicy {
                min_backoff_seconds: 10,
                max_backoff_seconds: 600,
                max_attempts: 5,
            }),
            timeout_seconds: Some(30),
            attributes: [("x-source".to_string(), "lclq".to_string())]
                .into_iter()
                .collect(),
        }),
    };

    let created = backend
        .create_subscription(push_sub.clone())
        .await
        .expect("Failed to create push subscription");
    assert_eq!(created.id, push_sub.id);
    assert!(created.push_config.is_some());

    // Retrieve push subscription
    let retrieved = backend
        .get_subscription(&push_sub.id)
        .await
        .expect("Failed to get push subscription");
    assert!(retrieved.push_config.is_some());

    let push_config = retrieved.push_config.unwrap();
    assert_eq!(push_config.endpoint, "https://example.com/webhook");
    assert!(push_config.retry_policy.is_some());

    let retry = push_config.retry_policy.unwrap();
    assert_eq!(retry.min_backoff_seconds, 10);
    assert_eq!(retry.max_backoff_seconds, 600);
    assert_eq!(retry.max_attempts, 5);
    assert_eq!(push_config.timeout_seconds, Some(30));
    assert_eq!(
        push_config.attributes.get("x-source").map(String::as_str),
        Some("lclq")
    );
}

#[tokio::test]
async fn test_sqlite_pull_subscription() {
    let config = SqliteConfig {
        database_path: "file:memdb_pull_sub?mode=memory&cache=shared".to_string(),
        max_connections: 5,
    };

    let backend = SqliteBackend::new(config)
        .await
        .expect("Failed to create backend");

    // Create topic first (required for foreign key constraint)
    let topic = QueueConfig {
        id: "test:topic".to_string(),
        name: "test-topic".to_string(),
        queue_type: QueueType::PubSubTopic,
        visibility_timeout: 30,
        message_retention_period: 604800,
        max_message_size: 262144,
        delay_seconds: 0,
        dlq_config: None,
        content_based_deduplication: false,
        tags: std::collections::HashMap::new(),
        redrive_allow_policy: None,
    };
    backend
        .create_queue(topic)
        .await
        .expect("Failed to create topic");

    // Create pull subscription (no push config)
    let pull_sub = SubscriptionConfig {
        id: "test:pull-sub".to_string(),
        name: "test-pull-sub".to_string(),
        topic_id: "test:topic".to_string(),
        ack_deadline_seconds: 30,
        message_retention_duration: 604800,
        enable_message_ordering: false,
        filter: None,
        dead_letter_policy: None,
        push_config: None,
    };

    let created = backend
        .create_subscription(pull_sub.clone())
        .await
        .expect("Failed to create pull subscription");
    assert!(created.push_config.is_none());

    let retrieved = backend
        .get_subscription(&pull_sub.id)
        .await
        .expect("Failed to get pull subscription");
    assert!(retrieved.push_config.is_none());
}

#[tokio::test]
async fn test_sqlite_list_subscriptions() {
    let config = SqliteConfig {
        database_path: "file:memdb_list_subs?mode=memory&cache=shared".to_string(),
        max_connections: 5,
    };

    let backend = SqliteBackend::new(config)
        .await
        .expect("Failed to create backend");

    // Create topic first (required for foreign key constraint)
    let topic = QueueConfig {
        id: "test:topic".to_string(),
        name: "test-topic".to_string(),
        queue_type: QueueType::PubSubTopic,
        visibility_timeout: 30,
        message_retention_period: 604800,
        max_message_size: 262144,
        delay_seconds: 0,
        dlq_config: None,
        content_based_deduplication: false,
        tags: std::collections::HashMap::new(),
        redrive_allow_policy: None,
    };
    backend
        .create_queue(topic)
        .await
        .expect("Failed to create topic");

    // Create both push and pull subscriptions
    let push_sub = SubscriptionConfig {
        id: "test:push-sub".to_string(),
        name: "test-push-sub".to_string(),
        topic_id: "test:topic".to_string(),
        ack_deadline_seconds: 30,
        message_retention_duration: 604800,
        enable_message_ordering: false,
        filter: None,
        dead_letter_policy: None,
        push_config: Some(PushConfig {
            endpoint: "https://example.com/webhook".to_string(),
            retry_policy: None,
            timeout_seconds: None,
            attributes: Default::default(),
        }),
    };

    let pull_sub = SubscriptionConfig {
        id: "test:pull-sub".to_string(),
        name: "test-pull-sub".to_string(),
        topic_id: "test:topic".to_string(),
        ack_deadline_seconds: 30,
        message_retention_duration: 604800,
        enable_message_ordering: false,
        filter: None,
        dead_letter_policy: None,
        push_config: None,
    };

    backend
        .create_subscription(push_sub)
        .await
        .expect("Failed to create push subscription");
    backend
        .create_subscription(pull_sub)
        .await
        .expect("Failed to create pull subscription");

    // List and verify
    let subs = backend
        .list_subscriptions()
        .await
        .expect("Failed to list subscriptions");
    assert_eq!(subs.len(), 2);

    let push_subs: Vec<_> = subs.iter().filter(|s| s.push_config.is_some()).collect();
    let pull_subs: Vec<_> = subs.iter().filter(|s| s.push_config.is_none()).collect();
    assert_eq!(push_subs.len(), 1);
    assert_eq!(pull_subs.len(), 1);
}

#[tokio::test]
async fn test_sqlite_delete_subscription() {
    let config = SqliteConfig {
        database_path: "file:memdb_delete_sub?mode=memory&cache=shared".to_string(),
        max_connections: 5,
    };

    let backend = SqliteBackend::new(config)
        .await
        .expect("Failed to create backend");

    // Create topic first (required for foreign key constraint)
    let topic = QueueConfig {
        id: "test:topic".to_string(),
        name: "test-topic".to_string(),
        queue_type: QueueType::PubSubTopic,
        visibility_timeout: 30,
        message_retention_period: 604800,
        max_message_size: 262144,
        delay_seconds: 0,
        dlq_config: None,
        content_based_deduplication: false,
        tags: std::collections::HashMap::new(),
        redrive_allow_policy: None,
    };
    backend
        .create_queue(topic)
        .await
        .expect("Failed to create topic");

    let sub = SubscriptionConfig {
        id: "test:delete-me".to_string(),
        name: "test-delete-me".to_string(),
        topic_id: "test:topic".to_string(),
        ack_deadline_seconds: 30,
        message_retention_duration: 604800,
        enable_message_ordering: false,
        filter: None,
        dead_letter_policy: None,
        push_config: None,
    };

    backend
        .create_subscription(sub.clone())
        .await
        .expect("Failed to create subscription");
    backend
        .delete_subscription(&sub.id)
        .await
        .expect("Failed to delete subscription");

    let result = backend.get_subscription(&sub.id).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn test_sqlite_publish_to_two_subscriptions() {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use base64::Engine as _;
    use lclq::pubsub::rest::{RestState, create_router};
    use std::sync::Arc;
    use tower::ServiceExt;

    let config = SqliteConfig {
        database_path: "file:memdb_fanout_two_subs?mode=memory&cache=shared".to_string(),
        max_connections: 5,
    };
    let backend = Arc::new(SqliteBackend::new(config).await.expect("backend"));
    let app = create_router(RestState::new(backend, None));

    async fn send(
        app: axum::Router,
        method: Method,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> StatusCode {
        let mut req = Request::builder().method(method).uri(uri);
        let bytes = if let Some(json) = body {
            req = req.header("content-type", "application/json");
            serde_json::to_vec(&json).unwrap()
        } else {
            Vec::new()
        };
        let response = app
            .oneshot(req.body(Body::from(bytes)).unwrap())
            .await
            .unwrap();
        response.status()
    }

    let status = send(
        app.clone(),
        Method::PUT,
        "/v1/projects/test/topics/fanout-topic",
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    for sub in ["sub-one", "sub-two"] {
        let status = send(
            app.clone(),
            Method::PUT,
            &format!("/v1/projects/test/subscriptions/{sub}"),
            Some(serde_json::json!({
                "topic": "projects/test/topics/fanout-topic"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    let data = base64::engine::general_purpose::STANDARD.encode("fanout");
    let status = send(
        app,
        Method::POST,
        "/v1/projects/test/topics/fanout-topic:publish",
        Some(serde_json::json!({"messages": [{"data": data}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}
