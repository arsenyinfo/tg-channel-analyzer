WITH payment_tracking AS (
    SELECT applied_at FROM schema_migrations WHERE version = 6
)
SELECT u.id, u.telegram_user_id, u.language, u.analysis_credits,
       CASE
         WHEN EXISTS (SELECT 1 FROM payments p WHERE p.user_id = u.id) THEN 'paid'
         WHEN u.created_at >= COALESCE((SELECT applied_at FROM payment_tracking), 'infinity') THEN 'free'
         ELSE 'legacy_unknown'
       END AS cohort
FROM users u
WHERE u.created_at < NOW() - ($2::INTEGER * INTERVAL '1 day')
  AND EXISTS (
      SELECT 1 FROM user_analyses ua
      WHERE ua.user_id = u.id
        AND ua.status = 'completed'
        AND ua.delivered_at IS NOT NULL
  )
  AND COALESCE((
      SELECT MAX(ua.delivered_at) FROM user_analyses ua
      WHERE ua.user_id = u.id
        AND ua.status = 'completed'
        AND ua.delivered_at IS NOT NULL
  ), u.created_at) < NOW() - ($2::INTEGER * INTERVAL '1 day')
  AND NOT EXISTS (
      SELECT 1 FROM user_analyses ua
      WHERE ua.user_id = u.id
        AND (
            ua.status = 'pending'
            OR (ua.status = 'completed' AND ua.delivered_at IS NULL)
        )
  )
  AND u.analysis_credits = 0
  AND NOT EXISTS (
      SELECT 1 FROM payments p
      WHERE p.user_id = u.id
        AND p.created_at >= NOW() - ($2::INTEGER * INTERVAL '1 day')
  )
  AND NOT EXISTS (
      SELECT 1 FROM campaign_suppressions cs
      WHERE cs.telegram_user_id = u.telegram_user_id
  )
  AND NOT EXISTS (
      SELECT 1 FROM campaign_recipients cr
      WHERE cr.campaign_id = $1 AND cr.user_id = u.id
  )
  AND NOT EXISTS (
      SELECT 1 FROM campaign_recipients prior
      WHERE prior.user_id = u.id
        AND prior.enrolled_at >= NOW() - ($3::INTEGER * INTERVAL '1 day')
  )
ORDER BY (
    SELECT MAX(ua.delivered_at) FROM user_analyses ua
    WHERE ua.user_id = u.id AND ua.delivered_at IS NOT NULL
), u.id
LIMIT $4
