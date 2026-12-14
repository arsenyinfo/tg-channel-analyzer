use super::Result;
use chrono::{DateTime, Datelike};
use rand::{seq::SliceRandom, SeedableRng};
use scraper::{Html, Selector};
use serde::Serialize;
use std::time::Duration;

#[derive(Debug, Serialize)]
pub(super) struct Post {
    pub id: i32,
    pub date: String,
    pub views: u64,
    pub text: String,
}

fn views(s: &str) -> u64 {
    let s = s.trim();
    let (value, scale) = if let Some(v) = s.strip_suffix('K') {
        (v, 1000.)
    } else if let Some(v) = s.strip_suffix('M') {
        (v, 1_000_000.)
    } else {
        (s, 1.)
    };
    (value.replace(',', ".").parse::<f64>().unwrap_or_default() * scale) as u64
}

// Move the cursor even for forwarded and media-only posts.
fn page(html: &str, channel: &str, mut before: i32, posts: &mut Vec<Post>) -> Result<(i32, bool)> {
    let doc = Html::parse_document(html);
    let select = |s| Selector::parse(s).unwrap();
    let (time, body, count, forward) = (
        select("time"),
        select(".tgme_widget_message_text"),
        select(".tgme_widget_message_views"),
        select(".tgme_widget_message_forwarded_from"),
    );
    let end = select("a.tme_messages_more[data-before]");
    let mut done = doc.select(&end).next().is_none();
    let upper = before;
    let mut found = false;
    for row in doc.select(&select(".tgme_widget_message[data-post]")) {
        let Some((name, id)) = row.attr("data-post").and_then(|v| v.split_once('/')) else {
            continue;
        };
        if !name.eq_ignore_ascii_case(channel) {
            continue;
        }
        let id: i32 = id.parse()?;
        if id >= upper {
            continue;
        }
        found = true;
        before = before.min(id);
        let date = DateTime::parse_from_rfc3339(
            row.select(&time)
                .next()
                .and_then(|n| n.attr("datetime"))
                .ok_or("missing date")?,
        )?
        .to_utc();
        if date.year() < 2026 {
            done = true;
            continue;
        }
        if date.year() != 2026 || row.select(&forward).next().is_some() {
            continue;
        }
        let Some(node) = row.select(&body).next() else {
            continue;
        };
        let text = node.text().collect::<Vec<_>>().join(" ");
        if text.trim().is_empty() {
            continue;
        }
        let views = row
            .select(&count)
            .next()
            .map(|n| views(&n.text().collect::<String>()))
            .unwrap_or_default();
        posts.push(Post {
            id,
            date: date.date_naive().to_string(),
            views,
            text,
        });
    }
    if !found {
        return Err("no public channel history".into());
    }
    Ok((before, done))
}

pub(super) async fn history(channel: &str) -> Result<Vec<Post>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()?;
    let mut posts = vec![];
    let mut before = i32::MAX;
    for i in 0..150 {
        let mut req = client.get(format!("https://t.me/s/{channel}"));
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(350)).await;
            req = req.query(&[("before", before)]);
        }
        let html = req.send().await?.error_for_status()?.text().await?;
        let (next, done) = page(&html, channel, before, &mut posts)?;
        before = next;
        if done || before <= 1 {
            posts.sort_by_key(|r| r.id);
            posts.dedup_by_key(|r| r.id);
            if posts.len() < 3 {
                return Err("insufficient posts".into());
            }
            return Ok(posts);
        }
    }
    Err("history incomplete".into())
}

pub(super) fn sample(posts: &[Post], seed: [u8; 32]) -> Vec<&Post> {
    let mut rng = rand::rngs::StdRng::from_seed(seed);
    let mut buckets: [Vec<&Post>; 12] = Default::default();
    for p in posts {
        buckets[p.date[5..7].parse::<usize>().unwrap() - 1].push(p)
    }
    let mut rest = vec![];
    let mut taken = [0; 12];
    for (m, b) in buckets.iter_mut().enumerate() {
        if b.is_empty() {
            continue;
        }
        b.sort_by_key(|p| std::cmp::Reverse(p.views));
        let median = b[b.len() / 2].views.max(1);
        let mut others = b.split_off(b.len().min(5));
        others.shuffle(&mut rng);
        b.extend(others.drain(..others.len().min(2)));
        taken[m] = b.len();
        rest.extend(
            others
                .into_iter()
                .map(|p| (p.views as f64 / median as f64, m, p)),
        );
    }
    // Round robin first, so even a tight token limit covers the year.
    let mut ordered = vec![];
    for i in 0..7 {
        for b in &buckets {
            if let Some(p) = b.get(i) {
                ordered.push(*p)
            }
        }
    }
    rest.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut overflow = vec![];
    for (_, m, p) in rest {
        if taken[m] < 12 {
            ordered.push(p);
            taken[m] += 1
        } else {
            overflow.push(p)
        }
    }
    ordered.extend(overflow);
    ordered.truncate(100);
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn balances_months() {
        let posts = (0..1200)
            .map(|id| Post {
                id,
                date: format!("2026-{:02}-01", id / 100 + 1),
                views: (1200 - id) as u64,
                text: "x".into(),
            })
            .collect::<Vec<_>>();
        let got = sample(&posts, [7; 32]);
        assert_eq!(got.len(), 100);
        for m in 0..12 {
            assert!((7..=12).contains(&got.iter().filter(|p| p.id / 100 == m).count()));
            assert!(got.iter().any(|p| p.id == m * 100));
        }
    }
    #[test]
    fn public_page() {
        let mut posts = vec![];
        let (_,done)=page(r#"<div class="tgme_widget_message" data-post="foo/8"><time datetime="2026-01-03T00:00:00Z"></time><div class="tgme_widget_message_text">one<br>two</div><span class="tgme_widget_message_views">1.2K</span></div>"#,"foo",99,&mut posts).unwrap();
        assert!(done);
        assert_eq!(posts[0].views, 1200);
        assert_eq!(posts[0].text, "one two");
    }
}
