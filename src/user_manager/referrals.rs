use super::{ReferralRewardInfo, UserManager};
use log::info;
use std::error::Error;

impl UserManager {
    /// number of milestone rewards earned at a given referral count.
    /// canonical schedule (one credit each): 1, 5, 10, 20, 30, 40, ...
    pub fn milestones_reached(referral_count: i32) -> i32 {
        match referral_count {
            n if n < 1 => 0,
            n if n < 5 => 1,
            n if n < 10 => 2,
            n => 2 + n / 10, // 10->3, 20->4, 30->5, ...
        }
    }

    /// referral count that triggers the next milestone after `referral_count`
    pub fn next_milestone(referral_count: i32) -> i32 {
        match referral_count {
            n if n < 1 => 1,
            n if n < 5 => 5,
            n if n < 10 => 10,
            n => ((n / 10) + 1) * 10,
        }
    }

    /// true when `referral_count` lands exactly on a celebration milestone: 1, 5, 10, 20, 30, ...
    fn is_celebration_milestone(referral_count: i32) -> bool {
        match referral_count {
            1 | 5 => true,
            n if n >= 10 && n % 10 == 0 => true,
            _ => false,
        }
    }

    /// processes a new referral within an open transaction: increments the referrer's
    /// count (locking the row) and awards any newly-reached milestone rewards idempotently
    pub(super) async fn process_new_referral_tx(
        transaction: &tokio_postgres::Transaction<'_>,
        referrer_user_id: i32,
    ) -> Result<Option<ReferralRewardInfo>, Box<dyn Error + Send + Sync>> {
        // increment referrals count (row lock held for the transaction) and get new count
        let row = transaction
            .query_one(
                "UPDATE users SET referrals_count = referrals_count + 1 WHERE id = $1 RETURNING referrals_count, telegram_user_id",
                &[&referrer_user_id],
            )
            .await?;

        let new_referral_count: i32 = row.get(0);
        let telegram_user_id: i64 = row.get(1);

        let milestone_rewards =
            Self::award_milestone_rewards(transaction, referrer_user_id, new_referral_count)
                .await?;

        let is_celebration = Self::is_celebration_milestone(new_referral_count);
        info!(
            "Referral processed for referrer {} (telegram_id: {}): count={}, milestone_credits={}, celebration={}",
            referrer_user_id, telegram_user_id, new_referral_count, milestone_rewards, is_celebration
        );

        if milestone_rewards > 0 || is_celebration {
            Ok(Some(ReferralRewardInfo {
                milestone_rewards,
                paid_rewards: 0,
                total_credits_awarded: milestone_rewards,
                referrer_telegram_id: Some(telegram_user_id),
                referrer_user_id: Some(referrer_user_id),
                is_celebration_milestone: is_celebration,
                referral_count: new_referral_count,
            }))
        } else {
            Ok(None)
        }
    }

    /// awards credits for every milestone ordinal newly reached at `referral_count`.
    /// idempotent: the partial unique index on (referrer_user_id, milestone) makes a
    /// concurrent or repeated grant of the same ordinal a no-op. returns credits granted.
    async fn award_milestone_rewards(
        transaction: &tokio_postgres::Transaction<'_>,
        referrer_user_id: i32,
        referral_count: i32,
    ) -> Result<i32, Box<dyn Error + Send + Sync>> {
        let target = Self::milestones_reached(referral_count);
        let existing = transaction
            .query_one(
                "SELECT COUNT(*) FROM referral_rewards WHERE referrer_user_id = $1 AND reward_type = 'unpaid_milestone'",
                &[&referrer_user_id],
            )
            .await?
            .get::<_, i64>(0) as i32;

        let mut granted = 0;
        for ordinal in (existing + 1)..=target {
            let inserted = transaction
                .execute(
                    "INSERT INTO referral_rewards (referrer_user_id, referee_user_id, reward_type, credits_awarded, milestone)
                     VALUES ($1, $1, 'unpaid_milestone', 1, $2)
                     ON CONFLICT (referrer_user_id, milestone) WHERE reward_type = 'unpaid_milestone' DO NOTHING",
                    &[&referrer_user_id, &ordinal],
                )
                .await?;
            if inserted == 1 {
                transaction
                    .execute(
                        "UPDATE users SET analysis_credits = analysis_credits + 1 WHERE id = $1",
                        &[&referrer_user_id],
                    )
                    .await?;
                granted += 1;
            }
        }
        if granted > 0 {
            info!(
                "Awarded {} milestone credits to user {} (target ordinal {})",
                granted, referrer_user_id, target
            );
        }
        Ok(granted)
    }

    /// validates that a user ID exists and can be used as a referrer
    pub async fn validate_referrer(
        &self,
        user_id: i32,
    ) -> Result<bool, Box<dyn Error + Send + Sync>> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt("SELECT 1 FROM users WHERE id = $1", &[&user_id])
            .await?;
        Ok(row.is_some())
    }

    /// awards the one-time paid-referral bonus when a referred user makes their FIRST payment.
    /// idempotent per-referee via users.first_payment_rewarded, so repeat payments grant nothing.
    /// `referee_id` is the paying user.
    pub async fn record_paid_referral(
        &self,
        referee_id: i32,
    ) -> Result<Option<ReferralRewardInfo>, Box<dyn Error + Send + Sync>> {
        let mut client = self.pool.get().await?;
        let transaction = client.transaction().await?;

        // claim the first-payment bonus for this referee (row-locks via the conditional update)
        let claimed = transaction
            .execute(
                "UPDATE users SET first_payment_rewarded = TRUE WHERE id = $1 AND first_payment_rewarded = FALSE",
                &[&referee_id],
            )
            .await?;

        if claimed == 0 {
            // already rewarded for a prior payment, or user does not exist
            transaction.rollback().await?;
            return Ok(None);
        }

        let referred_by: Option<i32> = transaction
            .query_one(
                "SELECT referred_by_user_id FROM users WHERE id = $1",
                &[&referee_id],
            )
            .await?
            .get(0);

        let Some(referrer_id) = referred_by else {
            // first payment, but this user was not referred by anyone
            transaction.commit().await?;
            return Ok(None);
        };

        // award the referrer one credit and increment their paid count (row-locked by the update)
        let row = transaction
            .query_one(
                "UPDATE users SET paid_referrals_count = paid_referrals_count + 1, analysis_credits = analysis_credits + 1, updated_at = NOW()
                 WHERE id = $1 RETURNING telegram_user_id, referrals_count",
                &[&referrer_id],
            )
            .await?;
        let referrer_telegram_id: i64 = row.get(0);
        let referrals_count: i32 = row.get(1);

        transaction
            .execute(
                "INSERT INTO referral_rewards (referrer_user_id, referee_user_id, reward_type, credits_awarded, milestone) VALUES ($1, $2, 'paid_user', 1, NULL)",
                &[&referrer_id, &referee_id],
            )
            .await?;

        transaction.commit().await?;

        info!(
            "Awarded paid-referral bonus: referee {} first payment -> referrer {} +1 credit",
            referee_id, referrer_id
        );

        Ok(Some(ReferralRewardInfo {
            milestone_rewards: 0,
            paid_rewards: 1,
            total_credits_awarded: 1,
            referrer_telegram_id: Some(referrer_telegram_id),
            referrer_user_id: Some(referrer_id),
            is_celebration_milestone: false,
            referral_count: referrals_count,
        }))
    }
}
