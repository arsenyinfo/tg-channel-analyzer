use super::{receipt, render, store::Card, tr, Result};
use crate::localization::Lang;
use deadpool_postgres::Pool;
use teloxide::{
    prelude::*,
    types::{InlineKeyboardButton as Button, InlineKeyboardMarkup as Keys, InputFile, ParseMode},
};
async fn send_one(bot: &Bot, chat: ChatId, pool: &Pool, c: &Card, slot: usize) -> Result<()> {
    let l = c.lang;
    let premium = slot != c.free_slot;
    let kind = if premium { "p" } else { "w" };
    let award = &c.report.awards[slot];
    let body = &award.body;
    let link = format!(
        "https://t.me/ScratchAuthorEgoBot?start={kind}_{slot}_{}",
        c.token
    );
    let rows = award
        .receipt
        .clone()
        .unwrap_or_else(|| receipt::legacy(c.report.count, 4, l));
    let sources = award
        .ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            format!(
                r#" <a href="https://t.me/{}/{id}">[{}]</a>"#,
                c.channel,
                i + 1
            )
        })
        .collect::<String>();
    let caption = format!(
        "<b>{}</b>{sources}\n<a href=\"{link}\">🎁 {}</a>",
        html_escape::encode_text(&award.title),
        tr(l, "Получить свои итоги", "Get yours")
    );
    let details = render::lines(&rows).join("\n");
    let channel = c.channel.clone();
    let date = c.report.date;
    let story = body.to_owned();
    let image =
        tokio::task::spawn_blocking(move || render::png(&channel, &story, &rows, date, l, premium))
            .await?;
    if let Ok(bytes) = image {
        bot.send_photo(chat, InputFile::memory(bytes))
            .caption(caption)
            .parse_mode(ParseMode::Html)
            .await?;
    } else {
        let text = html_escape::encode_text(&format!("@{} · Wrapped 2026\n{body}", c.channel))
            .into_owned();
        bot.send_message(
            chat,
            format!(
                "{text}\n\n<pre>{}</pre>\n{caption}",
                html_escape::encode_text(&details)
            ),
        )
        .parse_mode(ParseMode::Html)
        .await?;
    }
    pool.get()
        .await?
        .execute(
            "UPDATE wrapped_cards SET sent_slots=array_append(sent_slots,$2),
        delivered_at=CASE WHEN free_slot=$2 THEN coalesce(delivered_at,now()) ELSE delivered_at END
        WHERE token=$1 AND NOT ($2=ANY(sent_slots))",
            &[&c.token, &(slot as i16)],
        )
        .await?;
    Ok(())
}

pub(super) async fn send_card(
    bot: &Bot,
    chat: ChatId,
    pool: &Pool,
    c: &Card,
    premium: bool,
    l: Lang,
) -> Result<()> {
    let others = (0..5).filter(|i| *i != c.free_slot);
    if premium {
        for (n, slot) in others.enumerate() {
            if n > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            send_one(bot, chat, pool, c, slot).await?;
        }
        pool.get().await?.execute("UPDATE wrapped_cards SET premium_sent_at=coalesce(premium_sent_at,now()) WHERE token=$1",&[&c.token]).await?;
    } else {
        send_one(bot, chat, pool, c, c.free_slot).await?;
        let mut keys = vec![vec![Button::callback(
            if c.open {
                tr(l, "Показать ещё 4 карточки", "Show 4 more cards")
            } else {
                tr(
                    l,
                    "🔓 Открыть все 4 · 1 кредит",
                    "🔓 Unlock all 4 · 1 credit",
                )
            },
            format!("w:open:{}", c.token),
        )]];
        if !c.open {
            keys.push(vec![Button::callback(
                tr(l, "Открыть за 100 ⭐", "Unlock for 100 ⭐"),
                format!("w:buy:{}", c.token),
            )])
        }
        let titles = others
            .map(|i| {
                format!(
                    "{} {}",
                    if c.open { "•" } else { "🔒" },
                    c.report.awards[i].title
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let intro = tr(
            l,
            "В твоих итогах ещё кое-что есть 👀",
            "There's more to your 2026 👀",
        );
        bot.send_message(chat, format!("{intro}\n\n{titles}"))
            .reply_markup(Keys::new(keys))
            .await?;
    }
    Ok(())
}
