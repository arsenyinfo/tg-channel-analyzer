-- Compare mature cards over the same seven days after their first delivery.
WITH cards AS (
    SELECT r.lang, r.model, r.channel, c.token,
           r.report->'awards'->(c.free_slot::int)->>'category' AS free_category,
           count(e.user_id) FILTER (WHERE NOT e.premium) AS free_starts,
           count(e.user_id) FILTER (WHERE e.premium) AS premium_starts,
           CASE WHEN c.unlocked_at < c.delivered_at + interval '7 days' THEN c.paid_with END AS method
    FROM wrapped_cards c
    JOIN wrapped_runs r ON r.id=c.run_id
    LEFT JOIN wrapped_entries e ON e.token=c.token AND e.created_at < c.delivered_at + interval '7 days'
    WHERE r.experiment='wrapped-2026-v2' AND c.delivered_at <= now()-interval '7 days'
    GROUP BY r.id, c.token
)
SELECT lang,model,free_category,count(DISTINCT channel) AS channels,count(*) AS cards,
       round(100.0*sum(free_starts)/count(*),2) AS new_users_per_100_free_cards,
       count(*) FILTER (WHERE free_starts>0) AS cards_with_conversions,
       count(*) FILTER (WHERE free_starts>=10) AS viral_cards,
       sum(premium_starts) AS new_users_via_premium,
       count(*) FILTER (WHERE method='credit') AS credit_unlocks,
       count(*) FILTER (WHERE method='stars') AS stars_unlocks
FROM cards GROUP BY GROUPING SETS ((lang,model), (lang,model,free_category)) ORDER BY lang,model,free_category;
