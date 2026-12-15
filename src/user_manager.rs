mod analyses;
mod referrals;
use deadpool_postgres::Pool;
use log::{error, info};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::fmt;
use std::sync::Arc;

#[derive(Debug)]
pub enum UserManagerError {
    UserNotFound(i32),        // user_id
    InsufficientCredits(i32), // user_id
    DatabaseError(Box<dyn Error + Send + Sync>),
}

impl fmt::Display for UserManagerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UserManagerError::UserNotFound(user_id) => {
                write!(f, "User with id {} not found", user_id)
            }
            UserManagerError::InsufficientCredits(user_id) => {
                write!(f, "User with id {} has insufficient credits", user_id)
            }
            UserManagerError::DatabaseError(e) => write!(f, "Database error: {}", e),
        }
    }
}

impl Error for UserManagerError {}

impl From<tokio_postgres::Error> for UserManagerError {
    fn from(err: tokio_postgres::Error) -> Self {
        UserManagerError::DatabaseError(Box::new(err))
    }
}

impl From<deadpool_postgres::PoolError> for UserManagerError {
    fn from(err: deadpool_postgres::PoolError) -> Self {
        UserManagerError::DatabaseError(Box::new(err))
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct User {
    pub id: i32,
    pub telegram_user_id: i64,
    pub username: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub analysis_credits: i32,
    pub total_analyses_performed: i32,
    pub referred_by_user_id: Option<i32>,
    pub referrals_count: i32,
    pub paid_referrals_count: i32,
    pub language: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PendingAnalysis {
    pub id: i32,
    pub user_id: i32,
    pub telegram_user_id: i64, // kept for bot notification purposes
    pub channel_name: String,
    pub analysis_type: String,
    pub language: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ReferralRewardInfo {
    pub milestone_rewards: i32,
    pub paid_rewards: i32,
    pub total_credits_awarded: i32,
    pub referrer_telegram_id: Option<i64>,
    pub referrer_user_id: Option<i32>,
    pub is_celebration_milestone: bool,
    pub referral_count: i32,
}

impl User {
    fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            id: row.get("id"),
            telegram_user_id: row.get("telegram_user_id"),
            username: row.get("username"),
            first_name: row.get("first_name"),
            last_name: row.get("last_name"),
            analysis_credits: row.get("analysis_credits"),
            total_analyses_performed: row.get("total_analyses_performed"),
            referred_by_user_id: row.get("referred_by_user_id"),
            referrals_count: row.get("referrals_count"),
            paid_referrals_count: row.get("paid_referrals_count"),
            language: row.get("language"),
        }
    }
}

pub struct UserManager {
    pool: Arc<Pool>,
}

impl UserManager {
    pub fn pool(&self) -> Arc<Pool> {
        self.pool.clone()
    }

    pub async fn suppress_campaigns(
        &self,
        telegram_user_id: i64,
        reason: &str,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let mut client = self.pool.get().await?;
        let transaction = client.transaction().await?;
        transaction
            .execute(
                "INSERT INTO campaign_suppressions (telegram_user_id, reason)
                 VALUES ($1, $2)
                 ON CONFLICT (telegram_user_id) DO UPDATE
                 SET reason = EXCLUDED.reason, created_at = NOW()",
                &[&telegram_user_id, &reason],
            )
            .await?;
        transaction
            .execute(
                "UPDATE message_queue
                 SET status = 'failed', last_error_code = 'user_opt_out',
                     error_message = 'User opted out before delivery'
                 WHERE telegram_user_id = $1 AND campaign_id IS NOT NULL
                   AND status = 'pending'",
                &[&telegram_user_id],
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    /// gets existing user or creates new user with default credits
    pub async fn get_or_create_user(
        &self,
        telegram_user_id: i64,
        username: Option<&str>,
        first_name: Option<&str>,
        last_name: Option<&str>,
        referrer_user_id: Option<i32>,
        language_code: Option<&str>,
    ) -> Result<(User, Option<ReferralRewardInfo>), Box<dyn Error + Send + Sync>> {
        self.register(
            telegram_user_id,
            username,
            first_name,
            last_name,
            language_code,
            (referrer_user_id, None),
        )
        .await
    }

    pub(crate) async fn register(
        &self,
        telegram_user_id: i64,
        username: Option<&str>,
        first_name: Option<&str>,
        last_name: Option<&str>,
        language_code: Option<&str>,
        (referrer_user_id, wrapped): (Option<i32>, Option<(&str, bool)>),
    ) -> Result<(User, Option<ReferralRewardInfo>), Box<dyn Error + Send + Sync>> {
        let mut client = self.pool.get().await?;
        let transaction = client.transaction().await?;
        // Serialize first-time registration before checking existence, so concurrent
        // requests return the same user and process its referral exactly once. The
        // prefix separates these lock keys from campaign keys and fixed worker locks.
        transaction
            .query_one(
                "SELECT pg_advisory_xact_lock(hashtextextended('user-registration:' || $1::BIGINT::TEXT, 0))",
                &[&telegram_user_id],
            )
            .await?;

        // try to get existing user first
        if let Some(row) = transaction
            .query_opt(
                "SELECT id, telegram_user_id, username, first_name, last_name, analysis_credits, total_analyses_performed, referred_by_user_id, referrals_count, paid_referrals_count, language 
                 FROM users WHERE telegram_user_id = $1",
                &[&telegram_user_id],
            )
            .await?
        {
            // Language updates remain best-effort outside the registration transaction.
            transaction.commit().await?;
            let mut user = User::from_row(&row);

            // update language if provided and different from stored
            if let Some(lang) = language_code {
                if user.language.as_deref() != Some(lang) {
                    if let Err(e) = client
                        .execute(
                            "UPDATE users SET language = $1, updated_at = NOW() WHERE telegram_user_id = $2",
                            &[&lang, &telegram_user_id],
                        )
                        .await
                    {
                        error!("Failed to update user language: {}", e);
                    } else {
                        user.language = Some(lang.to_string());
                        info!("Updated language for user {} to {}", telegram_user_id, lang);
                    }
                }
            }

            info!("Found existing user: {} (credits: {}, language: {:?})", telegram_user_id, user.analysis_credits, user.language);
            return Ok((user, None));
        }

        // create new user and process any referral atomically in one transaction,
        // so a referral-processing failure rolls back the user insert rather than
        // leaving referred_by_user_id set with no referrer increment
        let row = transaction
            .query_one(
                "INSERT INTO users (telegram_user_id, username, first_name, last_name, analysis_credits, total_analyses_performed, referred_by_user_id, referrals_count, paid_referrals_count, language)
                 VALUES ($1, $2, $3, $4, 1, 0, $5, 0, 0, $6)
                 RETURNING id, telegram_user_id, username, first_name, last_name, analysis_credits, total_analyses_performed, referred_by_user_id, referrals_count, paid_referrals_count, language",
                &[&telegram_user_id, &username, &first_name, &last_name, &referrer_user_id, &language_code],
            )
            .await?;

        let user = User::from_row(&row);

        info!(
            "Created new user: {} with {} credits",
            telegram_user_id, user.analysis_credits
        );

        if let Some((payload, premium)) = wrapped {
            let (slot, token) = match payload.split_once('_') {
                Some((slot, token)) => (slot.parse::<i16>().ok(), token),
                None => (None, payload),
            };
            transaction
                .execute(
                    "INSERT INTO wrapped_entries(user_id,token,premium,slot)
                SELECT $1,token,$3,$4 FROM wrapped_cards c JOIN wrapped_runs r ON r.id=c.run_id
                WHERE token=$2 AND user_id<>$1 AND (
                    ($4::smallint IS NULL AND r.experiment='wrapped-2026-v1'
                      AND CASE WHEN $3 THEN premium_sent_at ELSE delivered_at END IS NOT NULL)
                    OR ($4=ANY(sent_slots) AND $3=($4<>free_slot)))",
                    &[&user.id, &token, &premium, &slot],
                )
                .await?;
        }
        let reward_info = match referrer_user_id {
            Some(referrer_id) => {
                info!(
                    "Processing new referral: user {} was referred by user {}",
                    telegram_user_id, referrer_id
                );
                Self::process_new_referral_tx(&transaction, referrer_id).await?
            }
            None => {
                info!("New user {} created without referrer", telegram_user_id);
                None
            }
        };

        transaction.commit().await?;
        Ok((user, reward_info))
    }

    /// idempotently records a successful Telegram payment and credits the user.
    /// returns Ok(Some(new_balance)) on first processing, Ok(None) if this charge id
    /// was already processed (duplicate redelivery), so the caller skips re-crediting.
    pub async fn process_payment(
        &self,
        user_id: i32,
        telegram_payment_charge_id: &str,
        credits: i32,
        stars_amount: i32,
        invoice_payload: &str,
    ) -> Result<Option<i32>, Box<dyn Error + Send + Sync>> {
        let mut client = self.pool.get().await?;
        let transaction = client.transaction().await?;

        let inserted = transaction
            .execute(
                "INSERT INTO payments (telegram_payment_charge_id, user_id, credits, stars_amount, invoice_payload)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (telegram_payment_charge_id) DO NOTHING",
                &[&telegram_payment_charge_id, &user_id, &credits, &stars_amount, &invoice_payload],
            )
            .await?;

        if inserted == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }

        let new_balance: i32 = transaction
            .query_one(
                "UPDATE users SET analysis_credits = analysis_credits + $2, updated_at = NOW() WHERE id = $1 RETURNING analysis_credits",
                &[&user_id, &credits],
            )
            .await?
            .get(0);

        transaction.commit().await?;
        info!(
            "Processed payment {} for user {}: +{} credits, new balance {}",
            telegram_payment_charge_id, user_id, credits, new_balance
        );
        Ok(Some(new_balance))
    }
}
