mod generate;
mod posts;
mod receipt;
mod render;
mod store;
pub use store::{report_budget, unlock};

use crate::{
    bot::{BotContext, TelegramBot},
    handlers::payment_handler::{
        BULK_PACKAGE_AMOUNT, BULK_PACKAGE_PRICE, SINGLE_PACKAGE_AMOUNT, SINGLE_PACKAGE_PRICE,
    },
    localization::Lang,
    user_manager::UserManager,
};
use deadpool_postgres::Pool;
use store::Card;
use teloxide::{
    prelude::*,
    types::{
        InlineKeyboardButton as Button, InlineKeyboardMarkup as Keys, InputFile, LabeledPrice,
        ParseMode, PreCheckoutQuery,
    },
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(crate) fn providers_configured() -> bool {
    ["OPENAI_API_KEY", "GEMINI_API_KEY"]
        .iter()
        .all(|k| std::env::var(k).is_ok_and(|s| !s.trim().is_empty()))
}
fn tr(lang: Lang, ru: &'static str, en: &'static str) -> &'static str {
    if lang == Lang::Ru {
        ru
    } else {
        en
    }
}
pub(crate) fn channel_menu(channel: &str, lang: Lang, credits: i32) -> (String, Keys) {
    let title = tr(lang, "Итоги 2026", "2026 Wrapped");
    let hook = tr(
        lang,
        "Какая шутка оказалась прогнозом? А какой пост хочется тихо удалить?",
        "Which joke turned out to be a prediction? Which post would you quietly delete?",
    );
    let offer = tr(
        lang,
        "Пять историй по постам канала. <b>Первая карточка бесплатно.</b>",
        "Five stories from the channel’s posts. <b>First card free.</b>",
    );
    let primary = Button::callback(
        tr(lang, "🎁 Открыть Итоги 2026", "🎁 Open 2026 Wrapped"),
        format!("w:new:{channel}"),
    );
    let (note, secondary) = if credits > 0 {
        let note = match lang {
            Lang::Ru => format!("Другие разборы — по 1 💳 · Баланс: {credits}"),
            Lang::En => format!("Other analyses: 1 💳 each · Balance: {credits}"),
        };
        let buttons = [
            ("professional", tr(lang, "💼 Работа", "💼 Career")),
            ("personal", tr(lang, "🧠 Личность", "🧠 Personal")),
            ("roast", tr(lang, "🔥 Прожарка", "🔥 Roast")),
        ]
        .into_iter()
        .map(|(kind, label)| Button::callback(label, format!("analysis_{kind}_{channel}")))
        .collect();
        (note, buttons)
    } else {
        let note = tr(
            lang,
            "Кредиты для других разборов",
            "Credits for other analyses",
        );
        let buttons = vec![
            Button::callback(
                format!("{SINGLE_PACKAGE_AMOUNT} 💳 · {SINGLE_PACKAGE_PRICE} ⭐"),
                "buy_single",
            ),
            Button::callback(
                format!("{BULK_PACKAGE_AMOUNT} 💳 · {BULK_PACKAGE_PRICE} ⭐"),
                "buy_bulk",
            ),
        ];
        (note.to_owned(), buttons)
    };
    let text = format!(
        "<b>{title}</b> · {}\n\n{hook}\n\n{offer}\n\n<i>{note}</i>",
        html_escape::encode_text(channel)
    );
    (text, Keys::new([vec![primary], secondary]))
}

pub(crate) async fn welcome(
    ctx: BotContext,
    msg: Message,
    lang: Lang,
    source: Option<(String, bool)>,
) -> ResponseResult<()> {
    if !msg.chat.is_private() {
        return Ok(());
    }
    let Some(u) = msg.from.as_ref() else {
        return Ok(());
    };
    let entry = source.as_ref().map(|(s, p)| (s.as_str(), *p));
    let registration = ctx
        .user_manager
        .register(
            u.id.0 as i64,
            u.username.as_deref(),
            Some(&u.first_name),
            u.last_name.as_deref(),
            u.language_code.as_deref(),
            (None, entry),
        )
        .await;
    let text = if registration.is_err() {
        lang.error_processing_request()
    } else if providers_configured() {
        tr(lang,"🎁 Каким был твой 2026-й? Пришли ссылку на публичный канал и выбери «Итоги 2026». Одна карточка бесплатно, ещё четыре — 1 кредит или 100 ⭐.","🎁 What did your posts say about 2026? Send a public channel link and tap 2026 Wrapped. One card free, four more for 1 credit or 100 ⭐.")
    } else {
        tr(
            lang,
            "Итоги пока недоступны.",
            "Wrapped is currently unavailable.",
        )
    };
    ctx.bot.send_message(msg.chat.id, text).await?;
    Ok(())
}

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

async fn send_card(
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
                tr(l, "Открыть снова", "Read again")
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

async fn user(pool: &Pool, chat: ChatId) -> Result<i32> {
    Ok(pool
        .get()
        .await?
        .query_one("SELECT id FROM users WHERE telegram_user_id=$1", &[&chat.0])
        .await?
        .get(0))
}

pub(crate) async fn checkout(ctx: BotContext, q: PreCheckoutQuery) -> ResponseResult<()> {
    let pool = ctx.user_manager.pool();
    let check = async {
        let uid = user(&pool, ChatId(q.from.id.0 as i64)).await?;
        let card = store::card(&pool, uid, q.invoice_payload.trim_start_matches("wrap:")).await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
            !card.open && q.invoice_payload == format!("wrap:{}", card.token),
        )
    };
    let valid = q.currency == "XTR" && q.total_amount == 100 && check.await.unwrap_or(false);
    let req = ctx.bot.answer_pre_checkout_query(q.id, valid);
    if valid {
        req.await?;
    } else {
        req.error_message("Invoice expired / Счёт устарел").await?;
    }
    Ok(())
}

pub(crate) async fn paid(
    manager: &UserManager,
    bot: &Bot,
    uid: i32,
    chat: ChatId,
    token: &str,
    charge: &str,
    lang: Lang,
) -> ResponseResult<()> {
    let pool = manager.pool();
    let result: Result<()> = async {
        if !unlock(&pool, uid, token, Some(charge)).await? {
            return Err("charge conflict".into());
        }
        let c = store::card(&pool, uid, token).await?;
        send_card(bot, chat, &pool, &c, true, lang).await
    }
    .await;
    if let Err(e) = result {
        log::error!("Wrapped payment delivery: {e}");
        bot.send_message(chat, lang.error_payment_processing())
            .await?;
    }
    Ok(())
}

pub(crate) async fn callback(
    ctx: BotContext,
    chat: ChatId,
    data: &str,
    lang: Lang,
) -> ResponseResult<()> {
    let Some((action, arg)) = data[2..].split_once(':') else {
        return Ok(());
    };
    let pool = ctx.user_manager.pool();
    if matches!(action, "new" | "ru" | "en") && providers_configured() {
        let choice = match action {
            "ru" => Some(Lang::Ru),
            "en" => Some(Lang::En),
            _ => None,
        };
        let Some(channel) = TelegramBot::validate_and_normalize_channel(arg) else {
            return Ok(());
        };
        let channel = channel[1..].to_ascii_lowercase();
        static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let Ok(permit) = WORKERS.try_acquire() else {
            ctx.bot
                .send_message(
                    chat,
                    tr(
                        lang,
                        "Много запросов, попробуй через минуту.",
                        "Busy — try again in a minute.",
                    ),
                )
                .await?;
            return Ok(());
        };
        ctx.bot
            .send_message(
                chat,
                tr(
                    lang,
                    "🎁 Перечитываю посты за 2026 год…",
                    "🎁 Reading the 2026 archive…",
                ),
            )
            .await?;
        tokio::spawn(async move {
            let _permit = permit;
            let result: Result<()> = async {
                let uid = user(&pool, chat).await?;
                let Some(c) = store::issue(&pool, uid, &channel, choice).await? else {
                    ctx.bot
                        .send_message(
                            chat,
                            tr(
                                lang,
                                "На каком языке сделать карточки?",
                                "Which language should the cards be in?",
                            ),
                        )
                        .reply_markup(Keys::new([[
                            Button::callback("Русский", format!("w:ru:@{channel}")),
                            Button::callback("English", format!("w:en:@{channel}")),
                        ]]))
                        .await?;
                    return Ok(());
                };
                send_card(&ctx.bot, chat, &pool, &c, false, lang).await
            }
            .await;
            if let Err(e) = result {
                log::warn!("Wrapped: {e}");
                let reason=match e.to_string().as_str(){
                    "already running"=>tr(lang,"Карточка уже готовится.","Already working on it."),
                    "daily limit"=>tr(lang,"Лимит: 3 новых канала за 24 часа.","Limit: 3 new channels per 24 hours."),
                    "budget exhausted"=>tr(lang,"Новые итоги временно недоступны.","New Wrapped requests are paused."),
                    _=>tr(lang,"Не удалось собрать итоги. Нужно хотя бы три публичных текстовых поста за 2026 год.","Couldn't build Wrapped. At least three public text posts from 2026 are required.")
                };
                let _ = ctx.bot.send_message(chat, reason).await;
            }
        });
        return Ok(());
    }
    if !matches!(action, "buy" | "open") {
        return Ok(());
    }
    let result: Result<()> = async {
        let uid = user(&pool, chat).await?;
        let c = store::card(&pool, uid, arg).await?;
        if c.open || (action == "open" && unlock(&pool, uid, arg, None).await?) {
            send_card(&ctx.bot, chat, &pool, &c, true, lang).await?;
        } else if action == "buy" {
            ctx.bot
                .send_invoice(
                    chat,
                    "Wrapped 2026",
                    format!(
                        "@{} · {}",
                        c.channel,
                        tr(lang, "Четыре карточки", "Four cards")
                    ),
                    format!("wrap:{arg}"),
                    "XTR",
                    vec![LabeledPrice {
                        label: "Wrapped 2026".into(),
                        amount: 100,
                    }],
                )
                .provider_token("")
                .await?;
        } else {
            ctx.bot
                .send_message(
                    chat,
                    tr(
                        lang,
                        "Нет кредитов. Можно открыть за 100 ⭐.",
                        "No credits left. You can unlock for 100 ⭐.",
                    ),
                )
                .await?;
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        log::warn!("Wrapped unlock: {e}");
        let text = if e.to_string() == "wrapped invalidated" {
            tr(
                lang,
                "Этот выпуск сброшен. Пришли канал заново и нажми «Итоги 2026».",
                "This edition was reset. Send the channel again and tap 2026 Wrapped.",
            )
        } else {
            lang.error_processing_request()
        };
        ctx.bot.send_message(chat, text).await?;
    }
    Ok(())
}

#[cfg(test)]
mod menu_tests {
    use super::*;
    use teloxide::types::InlineKeyboardButtonKind;

    #[test]
    fn wrapped_is_a_full_row_without_changing_actions() {
        for lang in [Lang::Ru, Lang::En] {
            for credits in [0, 3] {
                let (text, keys) = channel_menu("@some_channel", lang, credits);
                assert!(text.contains(tr(lang, "Первая карточка бесплатно", "First card free")));
                let rows = keys.inline_keyboard;
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].len(), 1);
                let actions = rows
                    .iter()
                    .flatten()
                    .map(|btn| match &btn.kind {
                        InlineKeyboardButtonKind::CallbackData(data) => data.as_str(),
                        _ => panic!("expected callback"),
                    })
                    .collect::<Vec<_>>();
                assert_eq!(actions[0], "w:new:@some_channel");
                if credits == 0 {
                    assert_eq!(actions[1..], ["buy_single", "buy_bulk"]);
                } else {
                    assert_eq!(
                        actions[1..],
                        [
                            "analysis_professional_@some_channel",
                            "analysis_personal_@some_channel",
                            "analysis_roast_@some_channel"
                        ]
                    );
                }
            }
        }
    }
}
