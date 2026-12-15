use super::{
    posts,
    receipt::{self, Receipt},
    Result,
};
use crate::localization::Lang;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

pub(super) const FLASH: &str = "gemini-3.8-flash";
pub(super) const HYDROGEN: &str = "gemini-4-hydrogen";
pub(super) const EXP: &str = "wrapped-2026-v2";

pub(super) fn seed(channel: &str) -> [u8; 32] {
    Sha256::digest(format!("wrapped-2026-v1:{channel}")).into()
}
pub(super) fn model(channel: &str) -> &'static str {
    if seed(channel)[0] < 128 {
        FLASH
    } else {
        HYDROGEN
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Report {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub free: String,
    pub awards: Vec<Award>,
    #[serde(default)]
    pub count: usize,
    #[serde(default, deserialize_with = "receipt::optional")]
    pub receipt: Option<Receipt>,
    #[serde(default)]
    pub date: Option<chrono::NaiveDate>,
}
#[derive(Deserialize, Serialize)]
pub(super) struct Award {
    #[serde(default)]
    pub category: String,
    pub title: String,
    pub body: String,
    pub ids: Vec<i32>,
    #[serde(default, deserialize_with = "receipt::optional")]
    pub receipt: Option<Receipt>,
}

fn cost_usd(model: &str, input: u64, total: u64, date: chrono::NaiveDate) -> f64 {
    // https://ai.google.dev/gemini-api/docs/pricing#gemini-3.8-flash
    let (prompt, completion) =
        if model == FLASH && date < chrono::NaiveDate::from_ymd_opt(2027, 1, 1).unwrap() {
            (0.75, 3.75)
        } else {
            (1.5, 7.5)
        };
    (input as f64 * prompt + total.saturating_sub(input) as f64 * completion) / 1e6
}

fn prompt(lang: Lang) -> String {
    let editor = match lang {
        Lang::Ru => include_str!("ru.txt"),
        Lang::En => include_str!("en.txt"),
    };
    format!("{}\n\n{editor}", include_str!("common.txt"))
}

fn input(
    all: &[posts::Post],
    channel: &str,
    system: &str,
    photo_count: usize,
) -> Result<Vec<posts::Post>> {
    let tokenizer = tiktoken_rs::o200k_base_singleton();
    let mut budget =
        24500usize.saturating_sub(tokenizer.encode_ordinary(system).len() + photo_count * 1100);
    let mut selected = vec![];
    for p in posts::sample(all, seed(channel)) {
        let cost = tokenizer.encode_ordinary(&serde_json::to_string(p)?).len() + 2;
        if cost <= budget {
            budget -= cost;
            selected.push(p.clone())
        }
    }
    selected.sort_by_key(|p| p.id);
    Ok(selected)
}

fn parts(
    mut posts: Vec<posts::Post>,
    photos: Vec<crate::photos::Photo>,
) -> Result<(Vec<Value>, Vec<i32>)> {
    // A post with no caption and a failed/unsampled image is not evidence.
    posts.retain(|p| !p.text.is_empty() || photos.iter().any(|photo| photo.id == p.id));
    if posts.len() < 3 {
        return Err("insufficient posts".into());
    }
    let mut parts = vec![json!({"text":serde_json::to_string(&posts)?})];
    for photo in photos {
        parts.push(json!({"text":format!("Photo for post {}:",photo.id)}));
        parts.push(json!({"inlineData":{"mimeType":"image/jpeg","data":photo.jpeg}}));
    }
    Ok((parts, posts.iter().map(|p| p.id).collect()))
}

pub(super) async fn generate(
    channel: &str,
    lang: Lang,
    model: &str,
    all: Vec<posts::Post>,
    attempted: &mut bool,
) -> Result<(Report, Value, f64)> {
    let stats = receipt::stats(&all);
    let system = format!(
        "{}\nstats: {}",
        prompt(lang),
        serde_json::to_string(&stats)?
    );
    let name = channel.to_owned();
    let instructions = system.clone();
    let limit = crate::photos::budget(all.iter().map(|p| (p.text.as_str(), p.photo.is_some())));
    let posts =
        tokio::task::spawn_blocking(move || input(&all, &name, &instructions, limit)).await??;
    let sources = posts
        .iter()
        .filter_map(|p| Some((p.id, p.photo.clone()?)))
        .collect();
    let (parts, ids) = parts(posts, crate::photos::load(sources, limit).await)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(110))
        .build()?;
    let request = client
        .post(format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
        ))
        .header("x-goog-api-key", std::env::var("GEMINI_API_KEY")?)
        .json(&json!({
            "systemInstruction": {"parts":[{"text":system}]},
            "contents": [{"parts":parts}],
            "generationConfig": {
                "responseMimeType":"application/json",
                "maxOutputTokens":8192,
                "thinkingConfig":{"thinkingLevel":"LOW"}
            }
        }));
    *attempted = true;
    let response = request.send().await?;
    let status = response.status();
    let response_body = response.bytes().await?;
    if !status.is_success() {
        crate::utils::alert::provider_error(
            model,
            Some(status.as_u16()),
            &String::from_utf8_lossy(&response_body),
        );
        let reply: Value = serde_json::from_slice(&response_body).unwrap_or_default();
        return Err(format!(
            "Wrapped provider {status}: {} {}",
            reply["error"]["code"], reply["error"]["param"]
        )
        .into());
    }
    let reply: Value = serde_json::from_slice(&response_body)?;
    let (text, usage, price) = {
        let u = &reply["usageMetadata"];
        let input = u["promptTokenCount"]
            .as_u64()
            .ok_or("missing input usage")?;
        let total = u["totalTokenCount"].as_u64().ok_or("missing usage")?;
        let text = reply["candidates"][0]["content"]["parts"]
            .as_array()
            .and_then(|a| a.iter().rev().find(|p| p["thought"] != true))
            .and_then(|p| p["text"].as_str());
        (
            text,
            u,
            cost_usd(model, input, total, chrono::Utc::now().date_naive()),
        )
    };
    let mut report: Report = serde_json::from_str(text.ok_or("empty report")?)?;
    report.count = stats["posts"] as usize;
    report.date = Some(chrono::Utc::now().date_naive());
    report.free.clear();
    report.receipt = None;
    for award in &mut report.awards {
        award.receipt = Some(receipt::resolve(award.receipt.take(), &stats, lang));
    }
    let fits = |s: &str, max| !s.trim().is_empty() && s.chars().count() <= max;
    let mut titles = std::collections::HashSet::new();
    if report.awards.len() != 5
        || report.awards.iter().any(|a| {
            !titles.insert(a.title.trim().to_lowercase())
                || !fits(&a.title, 90)
                || !fits(&a.body, 480)
                || !(1..=3).contains(&a.ids.len())
                || a.ids.iter().any(|id| !ids.contains(id))
        })
    {
        return Err("invalid Wrapped report or sources".into());
    }
    Ok((report, usage.clone(), price))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_only_cites_loaded_photos_or_text() {
        let rows = (1..=4)
            .map(|id| posts::Post {
                id,
                views: 1,
                date: "2026-03-01".into(),
                text: if id <= 2 {
                    format!("post {id}")
                } else {
                    String::new()
                },
                photo: Some("private-url".into()),
            })
            .collect::<Vec<_>>();
        assert!(parts(rows.clone(), vec![]).is_err());
        let (payload, ids) = parts(
            rows,
            vec![crate::photos::Photo {
                id: 3,
                jpeg: "YWJj".into(),
            }],
        )
        .unwrap();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(payload[2]["inlineData"]["data"], "YWJj");
        assert!(!serde_json::to_string(&payload)
            .unwrap()
            .contains("private-url"));
    }
    #[test]
    fn flash_discount_ends_in_january() {
        let dec = chrono::NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        assert_eq!(cost_usd(FLASH, 1_000_000, 2_000_000, dec), 4.5);
        assert_eq!(
            cost_usd(FLASH, 1_000_000, 2_000_000, dec.succ_opt().unwrap()),
            9.
        );
        assert_eq!(cost_usd(HYDROGEN, 1_000_000, 2_000_000, dec), 9.);
    }
    #[test]
    fn wrapped_deep_links() {
        use crate::bot::Command;
        use teloxide::utils::command::BotCommands;
        assert!(matches!(
            Command::parse("/start w_0123", "bot"),
            Ok(Command::Start)
        ));
        assert!(matches!(
            Command::parse("/wrapped", "bot"),
            Ok(Command::Wrapped)
        ));
    }
    #[tokio::test]
    #[ignore = "live provider call, costs tokens"]
    async fn live_wrapped() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        dotenvy::dotenv().ok();
        let model = std::env::var("WRAPPED_TEST_MODEL").unwrap_or(FLASH.into());
        let lang = if std::env::var("WRAPPED_TEST_LANG").as_deref() == Ok("en") {
            Lang::En
        } else {
            Lang::Ru
        };
        let (r, u, price) = generate(
            "partially_unsupervised",
            lang,
            &model,
            posts::history("partially_unsupervised").await.unwrap(),
            &mut false,
        )
        .await
        .unwrap();
        println!("{u} {price} {}", serde_json::to_string_pretty(&r).unwrap());
        if let Ok(path) = std::env::var("WRAPPED_SAMPLE") {
            std::fs::write(path, serde_json::to_vec(&r).unwrap()).unwrap();
        }
    }
}
