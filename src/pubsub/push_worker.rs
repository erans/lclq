//! Push worker pool for HTTP delivery.

use crate::error::{Error, Result};
use crate::pubsub::push_queue::{DeliveryQueue, DeliveryTask};
use crate::pubsub::types::{ResourceName, subscription_queue_id};
use crate::storage::StorageBackend;
use crate::types::{Message, MessageAttributeValue, MessageId, RetryPolicy, SubscriptionConfig};
use chrono::Utc;
use reqwest::Client;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

const DEFAULT_TIMEOUT_SECONDS: u32 = 30;
/// Maximum number of concurrent in-flight HTTP push deliveries.
const MAX_CONCURRENT_DELIVERIES: usize = 16;

/// Push worker pool for delivering messages to HTTP endpoints.
pub struct PushWorkerPool {
    workers: Vec<JoinHandle<()>>,
    shutdown_signal: Arc<AtomicBool>,
    delivery_queue: DeliveryQueue,
}

impl PushWorkerPool {
    /// Create a new worker pool.
    ///
    /// # Arguments
    /// * `num_workers` - Number of worker threads (default: 2, or LCLQ_PUSH_WORKERS env var)
    /// * `delivery_queue` - Shared delivery queue
    /// * `backend` - Storage backend for DLT publishing
    pub fn new(
        num_workers: Option<usize>,
        delivery_queue: DeliveryQueue,
        backend: Arc<dyn StorageBackend>,
    ) -> Self {
        let num_workers = num_workers.unwrap_or_else(|| {
            std::env::var("LCLQ_PUSH_WORKERS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(2)
        });
        let num_workers = num_workers.max(1);
        let shutdown_signal = Arc::new(AtomicBool::new(false));
        // Bounds concurrent in-flight HTTP deliveries across all workers.
        let concurrency = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DELIVERIES));

        let workers = (0..num_workers)
            .map(|id| {
                spawn_worker(
                    id,
                    delivery_queue.clone(),
                    backend.clone(),
                    shutdown_signal.clone(),
                    concurrency.clone(),
                )
            })
            .collect();

        info!("Started push worker pool with {} workers", num_workers);

        Self {
            workers,
            shutdown_signal,
            delivery_queue,
        }
    }

    /// Get a reference to the delivery queue.
    pub fn queue(&self) -> DeliveryQueue {
        self.delivery_queue.clone()
    }

    /// Shutdown the worker pool gracefully.
    pub async fn shutdown(self) {
        info!("Shutting down push worker pool");
        self.shutdown_signal.store(true, Ordering::SeqCst);

        for worker in self.workers {
            let _ = worker.await;
        }

        info!("Push worker pool shutdown complete");
    }
}

/// Spawn a single worker.
fn spawn_worker(
    id: usize,
    queue: DeliveryQueue,
    backend: Arc<dyn StorageBackend>,
    shutdown_signal: Arc<AtomicBool>,
    concurrency: Arc<tokio::sync::Semaphore>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let client = Client::builder()
            .build()
            .expect("Failed to create HTTP client");

        debug!("Push worker {} started", id);

        loop {
            // Check shutdown signal
            if shutdown_signal.load(Ordering::SeqCst) {
                debug!("Push worker {} received shutdown signal", id);
                break;
            }

            // Wait for next task
            let task = tokio::select! {
                task = queue.wait_and_dequeue() => task,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    // Timeout to check shutdown signal periodically
                    continue;
                }
            };

            if let Some(task) = task {
                let Ok(permit) = concurrency.clone().acquire_owned().await else {
                    break;
                };
                let client = client.clone();
                let queue = queue.clone();
                let backend = backend.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_delivery_task(task, &client, &queue, backend.as_ref()).await;
                });
            }
        }

        debug!("Push worker {} stopped", id);
    })
}

/// Handle a single delivery task.
async fn handle_delivery_task(
    task: DeliveryTask,
    client: &Client,
    queue: &DeliveryQueue,
    backend: &dyn StorageBackend,
) {
    let subscription = task.subscription.clone();
    let push_config = match &subscription.push_config {
        Some(config) => config,
        None => {
            error!("Task has no push config, skipping");
            return;
        }
    };

    if backend.get_subscription(&subscription.id).await.is_err() {
        info!(
            "Subscription {} no longer exists, dropping push task for message {}",
            subscription.id, task.message.id
        );
        let _ = backend
            .delete_message_by_id(&subscription_queue_id(&subscription.id), &task.message.id.0)
            .await;
        return;
    }

    debug!(
        "Worker delivering message {} to {} (attempt {})",
        task.message.id, push_config.endpoint, task.attempt
    );

    // Execute HTTP delivery
    let result = deliver_message(
        client,
        &push_config.endpoint,
        &task.message,
        &subscription.name,
        push_config
            .timeout_seconds
            .unwrap_or(DEFAULT_TIMEOUT_SECONDS),
    )
    .await;

    match result {
        Ok(_) => {
            info!(
                "Successfully delivered message {} to {}",
                task.message.id, push_config.endpoint
            );
            if let Err(e) = backend
                .delete_message_by_id(&subscription_queue_id(&subscription.id), &task.message.id.0)
                .await
            {
                warn!(
                    "Failed to delete delivered message {} from subscription {}: {}",
                    task.message.id, subscription.id, e
                );
            }
        }
        Err(e) => {
            warn!(
                "Failed to deliver message {} to {}: {}",
                task.message.id, push_config.endpoint, e
            );

            // Calculate retry
            let retry_policy = retry_policy_for(&subscription);

            if let Some(retry_task) = calculate_retry(task.clone(), &retry_policy) {
                // Re-enqueue for retry
                queue.enqueue(retry_task).await;
            } else {
                // Max attempts exceeded, send to DLT
                handle_max_retries(task, &subscription, backend, queue).await;
            }
        }
    }
}

/// Deliver a message via HTTP POST.
async fn deliver_message(
    client: &Client,
    endpoint: &str,
    message: &Message,
    subscription_name: &str,
    timeout_seconds: u32,
) -> Result<()> {
    // Build JSON payload matching GCP Pub/Sub format
    // Note: message.body is already base64-encoded by the publisher
    let payload = json!({
        "message": {
            "data": message.body,
            "attributes": message.attributes.iter().map(|(k, v)| {
                (k.clone(), v.string_value.clone().unwrap_or_default())
            }).collect::<std::collections::HashMap<String, String>>(),
            "messageId": message.id.to_string(),
            "publishTime": message.sent_timestamp.to_rfc3339(),
        },
        "subscription": subscription_name,
    });

    let response = client
        .post(endpoint)
        .header("Content-Type", "application/json")
        .header(
            "User-Agent",
            format!("lclq-push/{}", env!("CARGO_PKG_VERSION")),
        )
        .timeout(Duration::from_secs(timeout_seconds as u64))
        .json(&payload)
        .send()
        .await
        .map_err(|e| Error::Internal(format!("HTTP request failed: {}", e)))?;

    if response.status().is_success() {
        Ok(())
    } else {
        Err(Error::Internal(format!(
            "HTTP request failed with status: {}",
            response.status()
        )))
    }
}

/// Effective retry policy for a push subscription; the dead letter policy's
/// max delivery attempts caps the retry policy's max attempts.
fn retry_policy_for(subscription: &SubscriptionConfig) -> RetryPolicy {
    let mut policy = subscription
        .push_config
        .as_ref()
        .and_then(|pc| pc.retry_policy.clone())
        .unwrap_or_default();
    if let Some(dlp) = &subscription.dead_letter_policy {
        policy.max_attempts = dlp.max_delivery_attempts;
    }
    policy
}

/// Calculate next retry attempt with exponential backoff.
fn calculate_retry(task: DeliveryTask, policy: &RetryPolicy) -> Option<DeliveryTask> {
    let next_attempt = task.attempt + 1;

    if next_attempt >= policy.max_attempts {
        return None;
    }

    // Exponential backoff: min(min * 2^attempt, max)
    let backoff_secs = policy
        .min_backoff_seconds
        .saturating_mul(2_u32.saturating_pow(task.attempt))
        .min(policy.max_backoff_seconds);

    Some(DeliveryTask {
        message: task.message,
        subscription: task.subscription,
        attempt: next_attempt,
        scheduled_time: Instant::now() + Duration::from_secs(backoff_secs as u64),
    })
}

/// Route a message that exhausted retries to the dead-letter topic's subscriptions.
async fn route_to_dead_letter_topic(
    task: &DeliveryTask,
    subscription: &SubscriptionConfig,
    dlp: &crate::types::DeadLetterPolicy,
    backend: &dyn StorageBackend,
    delivery_queue: &DeliveryQueue,
) {
    let dlq_topic_id = match ResourceName::parse(&dlp.dead_letter_topic) {
        Ok(ResourceName::Topic { project, topic }) => format!("{}:{}", project, topic),
        _ => {
            error!("Invalid dead letter topic name: {}", dlp.dead_letter_topic);
            return;
        }
    };

    if let Err(e) = backend.get_queue(&dlq_topic_id).await {
        error!(
            "Dead letter topic not found: {} ({})",
            dlp.dead_letter_topic, e
        );
        return;
    }

    // Build message for DLT with metadata
    let mut attributes = task.message.attributes.clone();
    attributes.insert(
        "original_subscription".to_string(),
        MessageAttributeValue {
            data_type: "String".to_string(),
            string_value: Some(subscription.name.clone()),
            binary_value: None,
        },
    );
    attributes.insert(
        "failure_reason".to_string(),
        MessageAttributeValue {
            data_type: "String".to_string(),
            string_value: Some("max_push_attempts_exceeded".to_string()),
            binary_value: None,
        },
    );
    attributes.insert(
        "attempts".to_string(),
        MessageAttributeValue {
            data_type: "String".to_string(),
            string_value: Some((task.attempt + 1).to_string()),
            binary_value: None,
        },
    );

    let dlq_message = Message {
        id: MessageId::new(),
        body: task.message.body.clone(),
        attributes,
        queue_id: dlq_topic_id.clone(),
        sent_timestamp: Utc::now(),
        receive_count: 0,
        message_group_id: None,
        deduplication_id: None,
        sequence_number: None,
        delay_seconds: None,
    };

    // Fan out to the DLT topic's subscriptions, like a publish does
    let dlq_subscriptions = match backend.list_subscriptions().await {
        Ok(subs) => subs,
        Err(e) => {
            error!("Failed to list subscriptions for DLT: {}", e);
            return;
        }
    };
    let dlq_subscriptions: Vec<_> = dlq_subscriptions
        .into_iter()
        .filter(|sub| sub.topic_id == dlq_topic_id)
        .collect();
    if dlq_subscriptions.is_empty() {
        warn!(
            "Dead letter topic {} has no subscriptions, message {} dropped",
            dlp.dead_letter_topic, task.message.id
        );
        return;
    }

    for sub in dlq_subscriptions {
        let mut msg = dlq_message.clone();
        msg.id = MessageId::new();
        msg.queue_id = subscription_queue_id(&sub.id);
        if let Err(e) = backend
            .send_message(&subscription_queue_id(&sub.id), msg.clone())
            .await
        {
            error!(
                "Failed to send message {} to dead letter subscription {}: {}",
                task.message.id, sub.id, e
            );
            continue;
        }
        if sub.push_config.is_some() {
            delivery_queue
                .enqueue(DeliveryTask {
                    message: msg,
                    subscription: Arc::new(sub),
                    attempt: 0,
                    scheduled_time: Instant::now(),
                })
                .await;
        }
    }
}

/// Handle max retries exceeded - publish to DLT if configured.
async fn handle_max_retries(
    task: DeliveryTask,
    subscription: &SubscriptionConfig,
    backend: &dyn StorageBackend,
    delivery_queue: &DeliveryQueue,
) {
    if let Some(dlp) = &subscription.dead_letter_policy {
        warn!(
            "Max retries exceeded for message {}, sending to DLT: {}",
            task.message.id, dlp.dead_letter_topic
        );
        route_to_dead_letter_topic(&task, subscription, dlp, backend, delivery_queue).await;
    } else {
        error!(
            "Max retries exceeded for message {}, no DLT configured - dropping message",
            task.message.id
        );
    }

    if let Err(e) = backend
        .delete_message_by_id(&subscription_queue_id(&subscription.id), &task.message.id.0)
        .await
    {
        warn!(
            "Failed to delete exhausted message {} from subscription {}: {}",
            task.message.id, subscription.id, e
        );
    }
}

/// Re-enqueue undelivered messages for push subscriptions after a restart.
pub async fn recover_pending_push_messages(
    backend: &dyn StorageBackend,
    delivery_queue: &DeliveryQueue,
) {
    let subscriptions = match backend.list_subscriptions().await {
        Ok(subs) => subs,
        Err(e) => {
            error!("Failed to list subscriptions for push recovery: {}", e);
            return;
        }
    };

    let mut recovered = 0usize;
    for sub in subscriptions {
        if sub.push_config.is_none() {
            continue;
        }
        match backend.list_messages(&subscription_queue_id(&sub.id)).await {
            Ok(messages) => {
                for message in messages {
                    recovered += 1;
                    delivery_queue
                        .enqueue(DeliveryTask {
                            message,
                            subscription: Arc::new(sub.clone()),
                            attempt: 0,
                            scheduled_time: Instant::now(),
                        })
                        .await;
                }
            }
            Err(e) => warn!(
                "Failed to list pending messages for subscription {}: {}",
                sub.id, e
            ),
        }
    }

    if recovered > 0 {
        info!("Recovered {} pending push deliveries", recovered);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::memory::InMemoryBackend;
    use crate::types::{
        DeadLetterPolicy, MessageAttributes, PushConfig, QueueConfig, QueueType, ReceiveOptions,
    };

    fn queue_config(id: &str, name: &str) -> QueueConfig {
        QueueConfig {
            id: id.to_string(),
            name: name.to_string(),
            queue_type: QueueType::PubSubTopic,
            visibility_timeout: 30,
            message_retention_period: 604800,
            max_message_size: 262144,
            delay_seconds: 0,
            dlq_config: None,
            content_based_deduplication: false,
            tags: std::collections::HashMap::new(),
            redrive_allow_policy: None,
        }
    }

    fn create_test_policy() -> RetryPolicy {
        RetryPolicy {
            min_backoff_seconds: 10,
            max_backoff_seconds: 600,
            max_attempts: 5,
        }
    }

    #[test]
    fn test_calculate_retry_exponential_backoff() {
        let policy = create_test_policy();
        let subscription = Arc::new(SubscriptionConfig {
            id: "test-sub".to_string(),
            name: "test-sub".to_string(),
            topic_id: "test-topic".to_string(),
            ack_deadline_seconds: 30,
            message_retention_duration: 604800,
            enable_message_ordering: false,
            filter: None,
            dead_letter_policy: None,
            push_config: Some(PushConfig {
                endpoint: "https://example.com/webhook".to_string(),
                retry_policy: Some(policy.clone()),
                timeout_seconds: Some(30),
                attributes: Default::default(),
            }),
        });

        let message = Message {
            id: MessageId::from_string("test-msg".to_string()),
            body: "test".to_string(),
            attributes: MessageAttributes::new(),
            queue_id: "test-topic".to_string(),
            sent_timestamp: Utc::now(),
            receive_count: 0,
            message_group_id: None,
            deduplication_id: None,
            sequence_number: None,
            delay_seconds: None,
        };

        // Attempt 0 -> 1: 10 * 2^0 = 10 seconds
        let task = DeliveryTask {
            message: message.clone(),
            subscription: subscription.clone(),
            attempt: 0,
            scheduled_time: Instant::now(),
        };
        let retry = calculate_retry(task, &policy).unwrap();
        assert_eq!(retry.attempt, 1);

        // Attempt 1 -> 2: 10 * 2^1 = 20 seconds
        let task = DeliveryTask {
            message: message.clone(),
            subscription: subscription.clone(),
            attempt: 1,
            scheduled_time: Instant::now(),
        };
        let retry = calculate_retry(task, &policy).unwrap();
        assert_eq!(retry.attempt, 2);

        // Attempt 4 -> 5: max attempts reached
        let task = DeliveryTask {
            message: message.clone(),
            subscription: subscription.clone(),
            attempt: 4,
            scheduled_time: Instant::now(),
        };
        let retry = calculate_retry(task, &policy);
        assert!(retry.is_none());
    }

    #[test]
    fn test_calculate_retry_max_backoff() {
        let policy = RetryPolicy {
            min_backoff_seconds: 10,
            max_backoff_seconds: 100,
            max_attempts: 10,
        };
        let subscription = Arc::new(SubscriptionConfig {
            id: "test-sub".to_string(),
            name: "test-sub".to_string(),
            topic_id: "test-topic".to_string(),
            ack_deadline_seconds: 30,
            message_retention_duration: 604800,
            enable_message_ordering: false,
            filter: None,
            dead_letter_policy: None,
            push_config: Some(PushConfig {
                endpoint: "https://example.com/webhook".to_string(),
                retry_policy: Some(policy.clone()),
                timeout_seconds: Some(30),
                attributes: Default::default(),
            }),
        });

        let message = Message {
            id: MessageId::from_string("test-msg".to_string()),
            body: "test".to_string(),
            attributes: MessageAttributes::new(),
            queue_id: "test-topic".to_string(),
            sent_timestamp: Utc::now(),
            receive_count: 0,
            message_group_id: None,
            deduplication_id: None,
            sequence_number: None,
            delay_seconds: None,
        };

        // Attempt 7: 10 * 2^7 = 1280 > 100, should cap at 100
        let task = DeliveryTask {
            message,
            subscription,
            attempt: 7,
            scheduled_time: Instant::now(),
        };
        let retry = calculate_retry(task, &policy).unwrap();
        assert_eq!(retry.attempt, 8);
        // We can't directly check scheduled_time, but backoff should be capped
    }

    #[tokio::test]
    async fn test_handle_max_retries_publishes_to_dead_letter_topic() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::new());

        // Dead-letter topic with one subscription
        backend
            .create_queue(queue_config("test:dlq", "projects/test/topics/dlq"))
            .await
            .unwrap();
        backend
            .create_queue(queue_config(
                &subscription_queue_id("test:dlq-sub"),
                "projects/test/subscriptions/dlq-sub",
            ))
            .await
            .unwrap();
        backend
            .create_subscription(SubscriptionConfig {
                id: "test:dlq-sub".to_string(),
                name: "projects/test/subscriptions/dlq-sub".to_string(),
                topic_id: "test:dlq".to_string(),
                ack_deadline_seconds: 30,
                message_retention_duration: 604800,
                enable_message_ordering: false,
                filter: None,
                dead_letter_policy: None,
                push_config: None,
            })
            .await
            .unwrap();

        let subscription = SubscriptionConfig {
            id: "test:push-sub".to_string(),
            name: "projects/test/subscriptions/push-sub".to_string(),
            topic_id: "test:topic".to_string(),
            ack_deadline_seconds: 30,
            message_retention_duration: 604800,
            enable_message_ordering: false,
            filter: None,
            dead_letter_policy: Some(DeadLetterPolicy {
                dead_letter_topic: "projects/test/topics/dlq".to_string(),
                max_delivery_attempts: 5,
            }),
            push_config: Some(PushConfig {
                endpoint: "https://example.com/hook".to_string(),
                retry_policy: None,
                timeout_seconds: None,
                attributes: Default::default(),
            }),
        };

        let task = DeliveryTask {
            message: Message {
                id: MessageId::new(),
                body: "dead message".to_string(),
                attributes: MessageAttributes::new(),
                queue_id: "test:push-sub".to_string(),
                sent_timestamp: Utc::now(),
                receive_count: 0,
                message_group_id: None,
                deduplication_id: None,
                sequence_number: None,
                delay_seconds: None,
            },
            subscription: Arc::new(subscription.clone()),
            attempt: 4,
            scheduled_time: Instant::now(),
        };

        // The exhausted message also lives in the push subscription's queue
        backend
            .create_queue(queue_config(
                &subscription_queue_id("test:push-sub"),
                "projects/test/subscriptions/push-sub",
            ))
            .await
            .unwrap();
        backend
            .send_message(
                &subscription_queue_id("test:push-sub"),
                task.message.clone(),
            )
            .await
            .unwrap();

        handle_max_retries(task, &subscription, backend.as_ref(), &DeliveryQueue::new()).await;

        assert!(
            backend
                .list_messages(&subscription_queue_id("test:push-sub"))
                .await
                .unwrap()
                .is_empty(),
            "exhausted message should be deleted from the source subscription queue"
        );

        let received = backend
            .receive_messages(
                &subscription_queue_id("test:dlq-sub"),
                ReceiveOptions {
                    max_messages: 10,
                    visibility_timeout: Some(30),
                    wait_time_seconds: 0,
                    attribute_names: vec![],
                    message_attribute_names: vec![],
                },
            )
            .await
            .unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].message.body, "dead message");
        assert_eq!(
            received[0]
                .message
                .attributes
                .get("attempts")
                .and_then(|a| a.string_value.as_deref()),
            Some("5")
        );
    }

    #[tokio::test]
    async fn test_recover_pending_push_messages_enqueues_undelivered() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::new());
        backend
            .create_queue(queue_config("test:topic", "projects/test/topics/topic"))
            .await
            .unwrap();
        backend
            .create_queue(queue_config(
                &subscription_queue_id("test:push-sub"),
                "projects/test/subscriptions/push-sub",
            ))
            .await
            .unwrap();
        backend
            .create_subscription(SubscriptionConfig {
                id: "test:push-sub".to_string(),
                name: "projects/test/subscriptions/push-sub".to_string(),
                topic_id: "test:topic".to_string(),
                ack_deadline_seconds: 30,
                message_retention_duration: 604800,
                enable_message_ordering: false,
                filter: None,
                dead_letter_policy: None,
                push_config: Some(PushConfig {
                    endpoint: "https://example.com/hook".to_string(),
                    retry_policy: None,
                    timeout_seconds: None,
                    attributes: Default::default(),
                }),
            })
            .await
            .unwrap();
        let message_id = MessageId::new();
        backend
            .send_message(
                &subscription_queue_id("test:push-sub"),
                Message {
                    id: message_id.clone(),
                    body: "pending".to_string(),
                    attributes: MessageAttributes::new(),
                    queue_id: "test:push-sub".to_string(),
                    sent_timestamp: Utc::now(),
                    receive_count: 0,
                    message_group_id: None,
                    deduplication_id: None,
                    sequence_number: None,
                    delay_seconds: None,
                },
            )
            .await
            .unwrap();

        let queue = DeliveryQueue::new();
        recover_pending_push_messages(backend.as_ref(), &queue).await;

        let task = queue
            .dequeue_ready()
            .await
            .expect("pending push delivery should be recovered");
        assert_eq!(task.message.id, message_id);
        assert_eq!(task.subscription.id, "test:push-sub");
    }

    #[test]
    fn test_retry_policy_honors_max_delivery_attempts() {
        let subscription = SubscriptionConfig {
            id: "test:push-sub".to_string(),
            name: "projects/test/subscriptions/push-sub".to_string(),
            topic_id: "test:topic".to_string(),
            ack_deadline_seconds: 30,
            message_retention_duration: 604800,
            enable_message_ordering: false,
            filter: None,
            dead_letter_policy: Some(DeadLetterPolicy {
                dead_letter_topic: "projects/test/topics/dlq".to_string(),
                max_delivery_attempts: 3,
            }),
            push_config: Some(PushConfig {
                endpoint: "https://example.com/hook".to_string(),
                retry_policy: Some(RetryPolicy::default()),
                timeout_seconds: None,
                attributes: Default::default(),
            }),
        };
        assert_eq!(retry_policy_for(&subscription).max_attempts, 3);
    }

    #[tokio::test]
    async fn test_worker_pool_spawns_at_least_one_worker() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::new());
        let pool = PushWorkerPool::new(Some(0), DeliveryQueue::new(), backend);
        assert_eq!(pool.workers.len(), 1);
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn test_deleted_subscription_stops_retrying() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::new());
        let queue = DeliveryQueue::new();
        let client = Client::new();
        let subscription = SubscriptionConfig {
            id: "test:gone-sub".to_string(),
            name: "projects/test/subscriptions/gone-sub".to_string(),
            topic_id: "test:topic".to_string(),
            ack_deadline_seconds: 30,
            message_retention_duration: 604800,
            enable_message_ordering: false,
            filter: None,
            dead_letter_policy: None,
            push_config: Some(PushConfig {
                endpoint: "http://127.0.0.1:1/hook".to_string(),
                retry_policy: Some(RetryPolicy::default()),
                timeout_seconds: Some(1),
                attributes: Default::default(),
            }),
        };
        let task = DeliveryTask {
            message: Message {
                id: MessageId::new(),
                body: "gone".to_string(),
                attributes: MessageAttributes::new(),
                queue_id: "test:gone-sub".to_string(),
                sent_timestamp: Utc::now(),
                receive_count: 0,
                message_group_id: None,
                deduplication_id: None,
                sequence_number: None,
                delay_seconds: None,
            },
            subscription: Arc::new(subscription),
            attempt: 0,
            scheduled_time: Instant::now(),
        };

        handle_delivery_task(task, &client, &queue, backend.as_ref()).await;

        assert!(
            queue.is_empty().await,
            "a deleted subscription must not schedule retries"
        );
    }
}
