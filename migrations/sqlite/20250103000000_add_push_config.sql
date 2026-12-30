-- Push configuration columns for push subscriptions
ALTER TABLE subscriptions ADD COLUMN push_endpoint TEXT;
ALTER TABLE subscriptions ADD COLUMN retry_min_backoff_seconds INTEGER;
ALTER TABLE subscriptions ADD COLUMN retry_max_backoff_seconds INTEGER;
ALTER TABLE subscriptions ADD COLUMN retry_max_attempts INTEGER;
ALTER TABLE subscriptions ADD COLUMN push_timeout_seconds INTEGER;

CREATE INDEX IF NOT EXISTS idx_subscriptions_push_endpoint ON subscriptions(push_endpoint);
