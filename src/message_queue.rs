use crate::cache::CacheManager;
use chrono::{DateTime, Duration, NaiveTime, Utc};
use deadpool_postgres::Pool;
use log::{error, info};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use teloxide::{prelude::*, types::ParseMode, ApiError, RequestError};

struct QueuedMessage {
    id: i32,
    telegram_user_id: i64,
    message: String,
    parse_mode: String,
    campaign_id: Option<i64>,
    attempt_count: i32,
    max_attempts: i32,
    timezone: Option<String>,
    window_start: Option<NaiveTime>,
    window_end: Option<NaiveTime>,
    lease_token: String,
}

const LOCK_ID: i64 = 7_623_417_991;
const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
const WATCHDOG_POLL: std::time::Duration = std::time::Duration::from_secs(10);
const BACKOFF_HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) fn start(bot: Arc<Bot>) {
    // The watchdog uses an OS thread so it can terminate a process even if the Tokio task
    // running the database driver loses a wake-up while a queue query is in flight.
    let queue_heartbeat = Arc::new(AtomicU64::new(0));
    spawn_watchdog(queue_heartbeat.clone());

    // Isolate the queue's pool and database driver on their own runtime. The production bot
    // runtime has intermittently lost the wake-up for a completed FOR UPDATE response, while
    // the same query consistently completes in a standalone runtime.
    spawn_worker(bot, queue_heartbeat);
}

fn spawn_watchdog(heartbeat: Arc<AtomicU64>) {
    std::thread::Builder::new()
        .name("queue-watchdog".to_string())
        .spawn(move || {
            let mut observed = heartbeat.load(Ordering::Relaxed);
            let mut last_progress = std::time::Instant::now();
            loop {
                std::thread::sleep(WATCHDOG_POLL);
                let current = heartbeat.load(Ordering::Relaxed);
                if current != observed {
                    observed = current;
                    last_progress = std::time::Instant::now();
                } else if last_progress.elapsed() >= STALL_TIMEOUT {
                    eprintln!(
                        "Message queue made no progress for {}s; terminating for systemd restart",
                        STALL_TIMEOUT.as_secs()
                    );
                    std::process::exit(70);
                }
            }
        })
        .expect("failed to start message queue watchdog");
}

fn spawn_worker(bot: Arc<Bot>, heartbeat: Arc<AtomicU64>) {
    std::thread::Builder::new()
        .name("message-queue".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("failed to build message queue runtime");
            runtime.block_on(async move {
                let pool = match CacheManager::create_pool().await {
                    Ok(pool) => Arc::new(pool),
                    Err(error) => {
                        eprintln!("Failed to create message queue pool: {error}");
                        std::process::exit(71);
                    }
                };
                process_queue(bot, pool, heartbeat).await;
            });
            eprintln!("Message queue worker exited unexpectedly");
            std::process::exit(71);
        })
        .expect("failed to start message queue worker");
}

async fn sleep_with_heartbeats(delay: std::time::Duration, heartbeat: &AtomicU64) {
    let deadline = tokio::time::Instant::now() + delay;
    loop {
        heartbeat.fetch_add(1, Ordering::Relaxed);
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        tokio::time::sleep_until(std::cmp::min(deadline, now + BACKOFF_HEARTBEAT)).await;
    }
}

async fn process_queue(bot: Arc<Bot>, pool: Arc<Pool>, heartbeat: Arc<AtomicU64>) {
    info!("Starting message queue processor");
    let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(2));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        heartbeat.fetch_add(1, Ordering::Relaxed);
        let mut client = match pool.get().await {
            Ok(client) => client,
            Err(e) => {
                error!(
                    "Failed to get database connection for queue processor: {}",
                    e
                );
                tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;
                continue;
            }
        };
        let transaction = match client.transaction().await {
            Ok(transaction) => transaction,
            Err(e) => {
                error!("Failed to start queue claim transaction: {}", e);
                continue;
            }
        };
        // The transaction-scoped advisory lock serializes claims across replicas and is
        // always released by PostgreSQL on commit/rollback/connection loss.
        let owns_lock: bool = match transaction
            .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&LOCK_ID])
            .await
        {
            Ok(row) => row.get(0),
            Err(e) => {
                error!("Failed to coordinate queue claim: {}", e);
                continue;
            }
        };
        if !owns_lock {
            continue;
        }

        if let Err(e) = transaction
            .execute(
                "UPDATE message_queue
                     SET status = 'delivery_unknown', lease_token = NULL, leased_until = NULL,
                         last_error_code = 'lease_expired',
                         error_message = 'Delivery outcome unknown after worker interruption'
                     WHERE status = 'processing'
                       AND (leased_until IS NULL OR leased_until < NOW())",
                &[],
            )
            .await
        {
            error!("Failed to reconcile expired queue leases: {}", e);
            continue;
        }

        let lease_token = format!("{:032x}", rand::random::<u128>());
        let row = match transaction
            .query_opt(
                r#"
                    SELECT mq.id, mq.telegram_user_id, mq.message, mq.parse_mode,
                           mq.campaign_id, mq.attempt_count, mq.max_attempts,
                           c.timezone, c.send_window_start, c.send_window_end,
                           c.cadence_seconds
                    FROM message_queue mq
                    LEFT JOIN campaigns c ON c.id = mq.campaign_id
                    WHERE mq.status = 'pending'
                      AND mq.attempt_count < mq.max_attempts
                      AND mq.scheduled_at <= NOW()
                      AND mq.next_attempt_at <= NOW()
                      AND NOT EXISTS (
                          SELECT 1 FROM campaign_suppressions cs
                          WHERE cs.telegram_user_id = mq.telegram_user_id
                      )
                      AND (
                          mq.campaign_id IS NULL
                          OR (
                              c.status = 'active'
                              AND c.next_send_at <= NOW()
                              AND (CURRENT_TIMESTAMP AT TIME ZONE c.timezone)::time
                                  >= c.send_window_start
                              AND (CURRENT_TIMESTAMP AT TIME ZONE c.timezone)::time
                                  < c.send_window_end
                          )
                      )
                    ORDER BY mq.next_attempt_at, mq.scheduled_at, mq.id
                    LIMIT 1
                    FOR UPDATE OF mq SKIP LOCKED
                    "#,
                &[],
            )
            .await
        {
            Ok(row) => row,
            Err(e) => {
                error!("Message queue selection failed: {}", e);
                continue;
            }
        };
        let Some(row) = row else {
            if let Err(e) = transaction.commit().await {
                error!("Failed to commit empty queue claim: {}", e);
            }
            continue;
        };

        let queued = QueuedMessage {
            id: row.get(0),
            telegram_user_id: row.get(1),
            message: row.get(2),
            parse_mode: row.get(3),
            campaign_id: row.get(4),
            attempt_count: row.get::<_, i32>(5) + 1,
            max_attempts: row.get(6),
            timezone: row.get(7),
            window_start: row.get(8),
            window_end: row.get(9),
            lease_token,
        };
        if let Err(e) = transaction
            .execute(
                "UPDATE message_queue
                     SET status = 'processing', attempt_count = attempt_count + 1,
                         lease_token = $2, leased_until = NOW() + INTERVAL '5 minutes'
                     WHERE id = $1",
                &[&queued.id, &queued.lease_token],
            )
            .await
        {
            error!("Message queue claim update failed: {}", e);
            continue;
        }
        if let Some(campaign_id) = queued.campaign_id {
            let cadence_seconds: i32 = row.get(10);
            if let Err(e) = transaction
                .execute(
                    "UPDATE campaigns
                         SET next_send_at = NOW() + ($2::INTEGER * INTERVAL '1 second'),
                             updated_at = NOW()
                         WHERE id = $1",
                    &[&campaign_id, &cadence_seconds],
                )
                .await
            {
                error!("Failed to advance campaign pacing: {}", e);
                continue;
            }
        }
        if let Err(e) = transaction.commit().await {
            error!("Failed to commit message queue claim: {}", e);
            continue;
        }

        if queued.campaign_id.is_some() {
            match client
                .query_opt(
                    "SELECT 1 FROM campaign_suppressions WHERE telegram_user_id = $1",
                    &[&queued.telegram_user_id],
                )
                .await
            {
                Ok(Some(_)) => {
                    let _ = finish_queue_row(
                        &client,
                        &queued,
                        "failed",
                        "user_opt_out",
                        "Recipient opted out before delivery",
                    )
                    .await;
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    error!(
                            "Could not verify suppression for queue row {}; leaving lease for safe reconciliation: {}",
                            queued.id, e
                        );
                    continue;
                }
            }
        }

        let parse_mode = match queued.parse_mode.as_str() {
            "HTML" => ParseMode::Html,
            "MarkdownV2" => ParseMode::MarkdownV2,
            _ => {
                error!("Queue row {} has invalid parse mode", queued.id);
                let _ = finish_queue_row(
                    &client,
                    &queued,
                    "failed",
                    "invalid_parse_mode",
                    "Invalid parse mode",
                )
                .await;
                continue;
            }
        };

        match bot
            .send_message(ChatId(queued.telegram_user_id), &queued.message)
            .parse_mode(parse_mode)
            .await
        {
            Ok(_) => match client
                .execute(
                    "UPDATE message_queue
                         SET status = 'sent', sent_at = NOW(), lease_token = NULL,
                             leased_until = NULL, error_message = NULL, last_error_code = NULL
                         WHERE id = $1 AND status = 'processing' AND lease_token = $2",
                    &[&queued.id, &queued.lease_token],
                )
                .await
            {
                Ok(1) => {}
                Ok(_) => error!(
                    "Queue row {} lost its lease after Telegram accepted it",
                    queued.id
                ),
                Err(e) => error!(
                    "Telegram accepted queue row {}, but recording success failed: {}",
                    queued.id, e
                ),
            },
            Err(e) => {
                if let Err(update_error) = handle_queue_error(&client, &queued, &e).await {
                    error!(
                        "Failed to record delivery error for queue row {}: {}",
                        queued.id, update_error
                    );
                }
                if matches!(e, RequestError::Api(ApiError::InvalidToken)) {
                    error!("Telegram rejected the bot token; queue worker backing off");
                    drop(client);
                    sleep_with_heartbeats(tokio::time::Duration::from_secs(3600), &heartbeat).await;
                }
            }
        }
    }
}

async fn finish_queue_row(
    client: &deadpool_postgres::Object,
    queued: &QueuedMessage,
    status: &str,
    error_code: &str,
    error_message: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let updated = client
        .execute(
            "UPDATE message_queue
                 SET status = $3, lease_token = NULL, leased_until = NULL,
                     last_error_code = $4, error_message = $5
                 WHERE id = $1 AND status = 'processing' AND lease_token = $2",
            &[
                &queued.id,
                &queued.lease_token,
                &status,
                &error_code,
                &error_message,
            ],
        )
        .await?;
    if updated != 1 {
        return Err(format!("queue row {} lease was lost", queued.id).into());
    }
    Ok(())
}

fn retry_delay(attempt_count: i32) -> Duration {
    let exponent = u32::try_from((attempt_count - 1).clamp(0, 4)).unwrap_or(0);
    Duration::seconds((30_i64 * 4_i64.pow(exponent)).min(3600))
}

fn normalize_queue_retry(
    queued: &QueuedMessage,
    candidate: DateTime<Utc>,
) -> Result<DateTime<Utc>, Box<dyn std::error::Error + Send + Sync>> {
    match (
        queued.timezone.as_deref(),
        queued.window_start,
        queued.window_end,
    ) {
        (Some(timezone), Some(start), Some(end)) => {
            crate::campaign_schedule::normalize_retry_time(candidate, timezone, start, end)
        }
        _ => Ok(candidate),
    }
}

async fn retry_queue_row(
    client: &deadpool_postgres::Object,
    queued: &QueuedMessage,
    candidate: DateTime<Utc>,
    error_code: &str,
    error_message: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if queued.attempt_count >= queued.max_attempts {
        return finish_queue_row(
            client,
            queued,
            "failed",
            "attempts_exhausted",
            "Maximum delivery attempts exhausted",
        )
        .await;
    }
    let retry_at = normalize_queue_retry(queued, candidate)?;
    let updated = client
        .execute(
            "UPDATE message_queue
                 SET status = 'pending', next_attempt_at = $3, lease_token = NULL,
                     leased_until = NULL, last_error_code = $4, error_message = $5
                 WHERE id = $1 AND status = 'processing' AND lease_token = $2",
            &[
                &queued.id,
                &queued.lease_token,
                &retry_at,
                &error_code,
                &error_message,
            ],
        )
        .await?;
    if updated != 1 {
        return Err(format!("queue row {} lease was lost", queued.id).into());
    }
    Ok(())
}

async fn handle_queue_error(
    client: &deadpool_postgres::Object,
    queued: &QueuedMessage,
    error: &RequestError,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match error {
        RequestError::RetryAfter(delay) => {
            let candidate = Utc::now() + delay.chrono_duration() + Duration::seconds(1);
            retry_queue_row(
                client,
                queued,
                candidate,
                "telegram_retry_after",
                "Telegram requested a delayed retry",
            )
            .await
        }
        RequestError::MigrateToChatId(new_chat_id) => {
            let updated = client
                .execute(
                    "UPDATE message_queue
                         SET telegram_user_id = $3
                         WHERE id = $1 AND status = 'processing' AND lease_token = $2",
                    &[&queued.id, &queued.lease_token, &new_chat_id.0],
                )
                .await?;
            if updated != 1 {
                return Err(format!("queue row {} lease was lost", queued.id).into());
            }
            retry_queue_row(
                client,
                queued,
                Utc::now(),
                "migrate_to_chat",
                "Telegram migrated the chat identifier",
            )
            .await
        }
        RequestError::Network(source) if source.is_connect() => {
            let candidate = Utc::now() + retry_delay(queued.attempt_count);
            retry_queue_row(
                client,
                queued,
                candidate,
                "network_connect",
                "Could not connect to Telegram",
            )
            .await
        }
        RequestError::Network(_) | RequestError::InvalidJson { .. } => {
            finish_queue_row(
                client,
                queued,
                "delivery_unknown",
                "ambiguous_delivery",
                "Telegram delivery may have succeeded; automatic retry suppressed",
            )
            .await
        }
        RequestError::Io(_) => {
            let candidate = Utc::now() + retry_delay(queued.attempt_count);
            retry_queue_row(
                client,
                queued,
                candidate,
                "local_io",
                "Local I/O failure before delivery",
            )
            .await
        }
        RequestError::Api(
            ApiError::BotBlocked
            | ApiError::UserDeactivated
            | ApiError::CantInitiateConversation
            | ApiError::ChatNotFound
            | ApiError::CantTalkWithBots
            | ApiError::BotKicked
            | ApiError::BotKickedFromSupergroup
            | ApiError::BotKickedFromChannel,
        ) => {
            client
                .execute(
                    "INSERT INTO campaign_suppressions (telegram_user_id, reason)
                         VALUES ($1, 'telegram_permanent_failure')
                         ON CONFLICT (telegram_user_id) DO NOTHING",
                    &[&queued.telegram_user_id],
                )
                .await?;
            client
                .execute(
                    "UPDATE message_queue
                         SET status = 'failed', last_error_code = 'recipient_unreachable',
                             error_message = 'Recipient suppressed after permanent Telegram failure'
                         WHERE telegram_user_id = $1 AND campaign_id IS NOT NULL
                           AND status = 'pending'",
                    &[&queued.telegram_user_id],
                )
                .await?;
            finish_queue_row(
                client,
                queued,
                "failed",
                "recipient_unreachable",
                "Telegram recipient is permanently unreachable",
            )
            .await
        }
        RequestError::Api(
            ApiError::MessageIsTooLong
            | ApiError::MessageTextIsEmpty
            | ApiError::CantParseEntities(_)
            | ApiError::CantParseUrl
            | ApiError::WrongHttpUrl
            | ApiError::RequestEntityTooLarge,
        ) => {
            if let Some(campaign_id) = queued.campaign_id {
                client
                    .execute(
                        "UPDATE campaigns SET status = 'paused', updated_at = NOW()
                             WHERE id = $1",
                        &[&campaign_id],
                    )
                    .await?;
            }
            finish_queue_row(
                client,
                queued,
                "failed",
                "invalid_content",
                "Campaign paused because Telegram rejected the message content",
            )
            .await
        }
        RequestError::Api(ApiError::InvalidToken) => {
            client
                .execute(
                    "UPDATE campaigns SET status = 'paused', updated_at = NOW()
                         WHERE status = 'active'",
                    &[],
                )
                .await?;
            retry_queue_row(
                client,
                queued,
                Utc::now() + Duration::hours(1),
                "invalid_bot_token",
                "All campaigns paused because Telegram rejected the bot token",
            )
            .await
        }
        RequestError::Api(_) => {
            let candidate = Utc::now() + retry_delay(queued.attempt_count);
            retry_queue_row(
                client,
                queued,
                candidate,
                "telegram_api",
                "Telegram rejected the request; scheduled for bounded retry",
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retries_back_off_and_cap_at_one_hour() {
        let seconds = [1, 2, 3, 4, 5, 6].map(|n| retry_delay(n).num_seconds());
        assert_eq!(seconds, [30, 120, 480, 1920, 3600, 3600]);
    }

    #[test]
    fn campaign_retries_respect_closing_time_but_direct_messages_do_not_wait() {
        let mut row = QueuedMessage {
            id: 1,
            telegram_user_id: 42,
            message: String::new(),
            parse_mode: "HTML".into(),
            campaign_id: Some(7),
            attempt_count: 1,
            max_attempts: 6,
            timezone: Some("UTC".into()),
            window_start: NaiveTime::from_hms_opt(8, 0, 0),
            window_end: NaiveTime::from_hms_opt(20, 0, 0),
            lease_token: String::new(),
        };
        let close = "2026-12-15T20:00:00Z".parse::<DateTime<Utc>>().unwrap();
        assert_eq!(
            normalize_queue_retry(&row, close).unwrap(),
            close + Duration::hours(12)
        );
        row.campaign_id = None;
        row.timezone = None;
        row.window_start = None;
        row.window_end = None;
        assert_eq!(normalize_queue_retry(&row, close).unwrap(), close);
    }
}
