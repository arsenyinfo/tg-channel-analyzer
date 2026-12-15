use super::{PendingAnalysis, UserManager, UserManagerError};
use log::info;

impl UserManager {
    /// marks analysis as failed
    pub async fn mark_analysis_failed(
        &self,
        analysis_id: i32,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let client = self.pool.get().await?;
        // only a still-pending analysis may be failed; never clobber a completed
        // (charged) row. a completed-but-undelivered analysis is handled by refund_analysis.
        let updated = client
            .execute(
                "UPDATE user_analyses SET status = 'failed' WHERE id = $1 AND status = 'pending'",
                &[&analysis_id],
            )
            .await?;
        if updated == 1 {
            info!("Marked analysis {} as failed", analysis_id);
        }
        Ok(())
    }

    /// refunds a completed (charged) analysis whose result could not be delivered.
    /// no-op unless the analysis is in 'completed' state, so it is safe to call redundantly.
    pub async fn refund_analysis(
        &self,
        analysis_id: i32,
        user_id: i32,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut client = self.pool.get().await?;
        let transaction = client.transaction().await?;
        let updated = transaction
            .execute(
                "UPDATE user_analyses SET status = 'failed' WHERE id = $1 AND status = 'completed'",
                &[&analysis_id],
            )
            .await?;
        if updated == 1 {
            transaction
                .execute(
                    "UPDATE users SET analysis_credits = analysis_credits + 1, updated_at = NOW() WHERE id = $1",
                    &[&user_id],
                )
                .await?;
            transaction.commit().await?;
            info!(
                "Refunded analysis {} for user {} (delivery failed)",
                analysis_id, user_id
            );
        } else {
            transaction.rollback().await?;
        }
        Ok(())
    }

    /// marks a completed analysis as delivered
    pub async fn mark_analysis_delivered(
        &self,
        analysis_id: i32,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let client = self.pool.get().await?;
        client
            .execute(
                "UPDATE user_analyses SET delivered_at = NOW() WHERE id = $1 AND status = 'completed'",
                &[&analysis_id],
            )
            .await?;
        Ok(())
    }

    /// Claims a Telegram callback and creates its pending analysis without consuming credit.
    /// Returns `None` when the callback was already claimed by another delivery.
    pub async fn create_pending_analysis(
        &self,
        user_id: i32,
        channel_name: &str,
        analysis_type: &str,
        language: Option<&str>,
        telegram_callback_query_id: &str,
    ) -> Result<Option<i32>, UserManagerError> {
        let mut client = self.pool.get().await?;
        let transaction = client.transaction().await?;

        // A Telegram callback ID only deduplicates redelivery of the same tap. A user can tap
        // several buttons while the first analysis is waiting behind the engine lock, producing
        // distinct callback IDs and duplicate work. Serialize claims per user/channel and allow
        // only one pending analysis for that channel at a time.
        transaction
            .query_one(
                "SELECT pg_advisory_xact_lock($1, hashtext(LOWER($2)))",
                &[&user_id, &channel_name],
            )
            .await?;

        let already_pending = transaction
            .query_opt(
                "SELECT id FROM user_analyses
                 WHERE user_id = $1 AND LOWER(channel_name) = LOWER($2)
                   AND status = 'pending'
                 LIMIT 1",
                &[&user_id, &channel_name],
            )
            .await?
            .is_some();
        if already_pending {
            transaction.commit().await?;
            info!(
                "Analysis already pending for user {} and channel {}; skipping duplicate tap",
                user_id, channel_name
            );
            return Ok(None);
        }

        let analysis_id = transaction
            .query_opt(
                "INSERT INTO user_analyses
                    (user_id, channel_name, credits_used, analysis_type, status, language,
                     telegram_callback_query_id, experiment_campaign_id)
                 VALUES ($1, $2, 0, $3, 'pending', $4, $5, (
                     SELECT cr.campaign_id
                     FROM campaign_recipients cr
                     LEFT JOIN message_queue mq
                       ON mq.campaign_id = cr.campaign_id AND mq.user_id = cr.user_id
                     WHERE cr.user_id = $1
                       AND cr.enrolled_at >= NOW() - INTERVAL '30 days'
                       AND (cr.variant IN ('holdout', 'message_credit') OR mq.sent_at IS NOT NULL)
                     ORDER BY COALESCE(mq.sent_at, cr.enrolled_at) DESC
                     LIMIT 1
                 ))
                 ON CONFLICT (telegram_callback_query_id) DO NOTHING
                 RETURNING id",
                &[
                    &user_id,
                    &channel_name,
                    &analysis_type,
                    &language,
                    &telegram_callback_query_id,
                ],
            )
            .await?
            .map(|row| row.get::<_, i32>(0));

        transaction.commit().await?;

        if let Some(analysis_id) = analysis_id {
            info!(
                "Created pending analysis {} for user {} (channel: {}, lang: {:?})",
                analysis_id, user_id, channel_name, language
            );
        } else {
            info!("Callback query was already claimed; skipping duplicate analysis");
        }
        Ok(analysis_id)
    }

    /// atomically consumes credit, marks analysis completed, and returns remaining credits
    pub async fn atomic_complete_analysis(
        &self,
        analysis_id: i32,
        user_id: i32,
        result_source: &str,
        llm_cache_key: Option<&str>,
    ) -> Result<i32, UserManagerError> {
        let mut client = self.pool.get().await?;
        let transaction = client.transaction().await?;

        // guard against double-completion; no-op if already completed
        let updated = transaction
            .execute(
                "UPDATE user_analyses
                 SET status = 'completed', credits_used = 1,
                     result_source = $3, llm_cache_key = $4
                 WHERE id = $1 AND user_id = $2 AND status = 'pending'",
                &[&analysis_id, &user_id, &result_source, &llm_cache_key],
            )
            .await?;

        if updated == 0 {
            // No pending analysis was claimed, so this call must not consume credit.
            transaction.rollback().await?;
            info!(
                "Analysis {} already completed, skipping charge for user {}",
                analysis_id, user_id
            );
            let row = client
                .query_opt(
                    "SELECT analysis_credits FROM users WHERE id = $1",
                    &[&user_id],
                )
                .await?
                .ok_or(UserManagerError::UserNotFound(user_id))?;
            return Ok(row.get(0));
        }

        // consume credit only if user has sufficient credits
        let row = transaction
            .query_opt(
                "UPDATE users SET analysis_credits = analysis_credits - 1, total_analyses_performed = total_analyses_performed + 1, updated_at = NOW()
                 WHERE id = $1 AND analysis_credits > 0
                 RETURNING analysis_credits",
                &[&user_id],
            )
            .await?;

        let remaining_credits = match row {
            Some(row) => row.get::<_, i32>(0),
            None => {
                // check if user exists to provide more specific error
                let user_exists = transaction
                    .query_opt("SELECT 1 FROM users WHERE id = $1", &[&user_id])
                    .await?
                    .is_some();

                transaction.rollback().await?;

                return if user_exists {
                    Err(UserManagerError::InsufficientCredits(user_id))
                } else {
                    Err(UserManagerError::UserNotFound(user_id))
                };
            }
        };

        transaction.commit().await?;

        info!(
            "Atomically completed analysis {} for user {} (remaining credits: {})",
            analysis_id, user_id, remaining_credits
        );
        Ok(remaining_credits)
    }

    /// gets all pending analyses for recovery
    pub async fn get_pending_analyses(
        &self,
    ) -> Result<Vec<PendingAnalysis>, Box<dyn std::error::Error + Send + Sync>> {
        let client = self.pool.get().await?;
        let rows = client
            .query(
                "SELECT ua.id, ua.user_id, u.telegram_user_id, ua.channel_name, ua.analysis_type, ua.language
                 FROM user_analyses ua
                 JOIN users u ON ua.user_id = u.id
                 WHERE ua.status = 'pending'
                 ORDER BY ua.analysis_timestamp ASC",
                &[],
            )
            .await?;

        let pending_analyses: Vec<PendingAnalysis> = rows
            .into_iter()
            .map(|row| PendingAnalysis {
                id: row.get(0),
                user_id: row.get(1),
                telegram_user_id: row.get(2),
                channel_name: row.get(3),
                analysis_type: row.get(4),
                language: row.get(5),
            })
            .collect();

        info!(
            "Found {} pending analyses for recovery",
            pending_analyses.len()
        );
        Ok(pending_analyses)
    }

    /// refunds and fails any analysis that was charged but never delivered (e.g. the bot
    /// crashed between the credit deduction and result delivery). returns the count reconciled.
    /// run once at startup before recovery.
    pub async fn reconcile_undelivered_analyses(
        &self,
    ) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        let mut client = self.pool.get().await?;
        let transaction = client.transaction().await?;

        let rows = transaction
            .query(
                "SELECT id, user_id FROM user_analyses WHERE status = 'completed' AND delivered_at IS NULL FOR UPDATE",
                &[],
            )
            .await?;

        if rows.is_empty() {
            transaction.rollback().await?;
            return Ok(0);
        }

        let ids: Vec<i32> = rows.iter().map(|r| r.get(0)).collect();
        for row in &rows {
            let user_id: i32 = row.get(1);
            transaction
                .execute(
                    "UPDATE users SET analysis_credits = analysis_credits + 1, updated_at = NOW() WHERE id = $1",
                    &[&user_id],
                )
                .await?;
        }
        transaction
            .execute(
                "UPDATE user_analyses SET status = 'failed' WHERE id = ANY($1)",
                &[&ids],
            )
            .await?;
        transaction.commit().await?;

        info!(
            "Reconciled {} charged-but-undelivered analyses (refunded)",
            ids.len()
        );
        Ok(ids.len())
    }
}
