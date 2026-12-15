use super::{posts::Post, tr};
use crate::localization::Lang;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

pub(super) type Stats = BTreeMap<String, u64>;

pub(super) fn stats(posts: &[Post]) -> Stats {
    let mut stats = Stats::from([
        ("posts".into(), posts.len() as u64),
        (
            "words".into(),
            posts
                .iter()
                .map(|p| p.text.split_whitespace().count() as u64)
                .sum(),
        ),
        (
            "active_days".into(),
            posts.iter().map(|p| &p.date).collect::<HashSet<_>>().len() as u64,
        ),
        (
            "peak_views".into(),
            posts.iter().map(|p| p.views).max().unwrap_or_default(),
        ),
    ]);
    // Per-post counts, not occurrences. Never extrapolate from the LLM sample.
    for p in posts {
        let text = p.text.to_lowercase();
        for (key, terms) in [
            ("agents", ["агент", "agent"]),
            ("tokens", ["токен", "token"]),
            ("books", ["книг", "book"]),
            ("claude", ["клод", "claude"]),
        ] {
            if terms.iter().any(|term| text.contains(term)) {
                *stats.entry(key.to_string()).or_default() += 1;
            }
        }
    }
    stats
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub(super) struct Row {
    pub label: String,
    pub value: String,
}
pub(super) type Receipt = [Row; 3];

// An invalid optional receipt must not invalidate an otherwise usable paid report.
pub(super) fn optional<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Receipt>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(value).ok())
}

fn metric(key: &str, n: u64, l: Lang) -> Option<Row> {
    let label = match key {
        "posts" => tr(l, "Постов за год", "Posts"),
        "words" => tr(l, "Слов", "Words"),
        "active_days" => tr(l, "Дней с постами", "Posting days"),
        "peak_views" => tr(l, "Пик просмотров", "Peak views"),
        "agents" => tr(l, "Постов об агентах", "Posts with agents"),
        "tokens" => tr(l, "Постов с токенами", "Posts with tokens"),
        "books" => tr(l, "Постов с книгами", "Posts with books"),
        "claude" => tr(l, "Постов с Claude", "Posts with Claude"),
        _ => return None,
    };
    Some(Row {
        label: label.to_uppercase(),
        value: n.to_string(),
    })
}

pub(super) fn resolve(rows: Option<Receipt>, stats: &Stats, l: Lang) -> Receipt {
    let fallback = || ["posts", "words", "active_days"].map(|k| metric(k, stats[k], l).unwrap());
    let Some(mut rows) = rows else {
        return fallback();
    };
    for row in &mut rows {
        if let Some(key) = row.value.trim().strip_prefix('$') {
            let Some(replacement) = stats.get(key).and_then(|n| metric(key, *n, l)) else {
                return fallback();
            };
            *row = replacement;
        } else {
            for (s, limit) in [(&mut row.label, 20), (&mut row.value, 14)] {
                *s = s
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_uppercase();
                if s.is_empty()
                    || s.chars().count() > limit
                    || s.contains(['$', '<', '>'])
                    || s.chars().any(char::is_numeric)
                {
                    return fallback();
                }
            }
        }
    }
    if rows[0].label == rows[1].label
        || rows[0].label == rows[2].label
        || rows[1].label == rows[2].label
    {
        return fallback();
    }
    rows
}

pub(super) fn legacy(count: usize, awards: usize, l: Lang) -> Receipt {
    [
        metric("posts", count as u64, l).unwrap(),
        Row {
            label: tr(l, "НОМИНАЦИЙ", "AWARDS").into(),
            value: awards.to_string(),
        },
        Row {
            label: tr(l, "ГОД", "YEAR").into(),
            value: "2026".into(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wrapped::generate::Report;

    #[test]
    fn totals_count_distinct_days_and_posts_not_occurrences() {
        let mut posts = vec![];
        for id in 1..=120 {
            posts.push(Post {
                photo: None,
                id,
                date: "2026-02-14".into(),
                views: id as u64,
                text: "Agent агент Claude".into(),
            });
        }
        let s = stats(&posts);
        assert_eq!(
            (
                s["posts"],
                s["active_days"],
                s["words"],
                s["agents"],
                s["peak_views"]
            ),
            (120, 1, 360, 120, 120)
        );
    }

    #[test]
    fn use_verified_metrics_and_reject_invented_or_oversize_rows() {
        let stats = Stats::from([
            ("posts".into(), 33),
            ("active_days".into(), 31),
            ("words".into(), 1400),
        ]);
        let mut rows = ["$posts", "Jetson", "Dinner"].map(|v| Row {
            label: v.into(),
            value: v.into(),
        });
        let verified = resolve(Some(rows.clone()), &stats, Lang::En);
        assert_eq!(verified[0].value, "33");
        assert_eq!(verified[2].value, "DINNER");
        for bad in ["$missing", "9999", "WAY TOO MANY CHARACTERS", "  "] {
            rows[2].value = bad.into();
            let fallback = resolve(Some(rows.clone()), &stats, Lang::En);
            assert_eq!(fallback[1].value, "1400");
        }
    }

    #[test]
    fn legacy_or_malformed_receipts_do_not_break_old_unlocks() {
        let mut old = serde_json::json!({"free":"intro","hook":"question","count":33,
          "awards":[{"title":"A","body":"B","ids":[1]}]});
        for value in [
            None,
            Some(serde_json::json!([])),
            Some(serde_json::json!({"wrong":true})),
        ] {
            if let Some(v) = value {
                old["receipt"] = v;
            }
            let r: Report = serde_json::from_value(old.clone()).unwrap();
            assert!(r.awards[0].receipt.is_none());
            assert!(r.date.is_none());
            assert_eq!(
                r.receipt
                    .unwrap_or_else(|| legacy(r.count, r.awards.len(), Lang::Ru))[0]
                    .value,
                "33"
            );
        }
    }
}
