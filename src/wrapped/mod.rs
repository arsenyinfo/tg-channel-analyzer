mod generate;
mod posts;
mod render;
mod store;
pub use store::unlock;

use crate::{
    bot::{BotContext, TelegramBot},
    localization::Lang,
    user_manager::UserManager,
};
use deadpool_postgres::Pool;
use store::Card;
use teloxide::{
    prelude::*,
    types::{
        InlineKeyboardButton as Button, InlineKeyboardMarkup as Keys, InputFile, LabeledPrice,
        PreCheckoutQuery,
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
pub(crate) fn button(channel: &str, lang: Lang) -> Button {
    Button::callback(
        tr(lang, "🎁 Итоги 2026 · бесплатно", "🎁 2026 Wrapped · free"),
        format!("w:new:{channel}"),
    )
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
        tr(lang,"🎁 Каким был твой 2026-й? Пришли ссылку на публичный канал и выбери «Итоги 2026». Первая карточка бесплатно, продолжение — 1 кредит или 100 ⭐.","🎁 What did your posts say about 2026? Send a public channel link and tap 2026 Wrapped. First card free, full edition for 1 credit or 100 ⭐.")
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

async fn send_card(bot: &Bot, chat: ChatId, pool: &Pool, c: &Card, premium: bool) -> Result<()> {
    let l = c.lang;
    let a = &c.report.awards[0];
    let (title, body, kind) = if premium {
        (&a.title[..], &a.body[..], "p")
    } else {
        (
            tr(l, "Год в одной фразе", "Your year in one line"),
            &c.report.free[..],
            "w",
        )
    };
    let link = format!("https://t.me/ScratchAuthorEgoBot?start={kind}_{}", c.token);
    let footer = format!(
        "{} {}",
        tr(l, "Текстовых постов:", "Text posts:"),
        c.report.count
    );
    let caption = format!(
        "{}\n{} {link}",
        body,
        tr(l, "🎁 Мои итоги →", "🎁 Get yours →")
    );
    let args = (c.channel.clone(), title.to_owned(), body.to_owned(), footer);
    let image = tokio::task::spawn_blocking(move || {
        render::png(&args.0, &args.1, &args.2, &args.3, premium)
    })
    .await?;
    if let Ok(bytes) = image {
        bot.send_photo(chat, InputFile::memory(bytes))
            .caption(format!(
                "{} {link}",
                tr(l, "🎁 Получить свои итоги →", "🎁 Get yours →")
            ))
            .await?;
    } else {
        bot.send_message(
            chat,
            format!("@{} · Wrapped 2026\n{title}\n{caption}", c.channel),
        )
        .await?;
    }
    if premium {
        let mut text = String::new();
        for award in &c.report.awards {
            let sources = award
                .ids
                .iter()
                .map(|id| format!("https://t.me/{}/{id}", c.channel))
                .collect::<Vec<_>>()
                .join(" ");
            text.push_str(&format!("{}\n{}\n{}\n\n", award.title, award.body, sources));
        }
        bot.send_message(chat, text).await?;
        pool.get().await?.execute("UPDATE wrapped_cards SET premium_sent_at=coalesce(premium_sent_at,now()) WHERE token=$1",&[&c.token]).await?;
    } else {
        pool.get()
            .await?
            .execute(
                "UPDATE wrapped_cards SET delivered_at=coalesce(delivered_at,now()) WHERE token=$1",
                &[&c.token],
            )
            .await?;
        let mut keys = vec![vec![Button::callback(
            if c.open {
                tr(l, "Открыть снова", "Read again")
            } else {
                tr(l, "🔓 Открыть · 1 кредит", "🔓 Unlock · 1 credit")
            },
            format!("w:open:{}", c.token),
        )]];
        if !c.open {
            keys.push(vec![Button::callback(
                tr(l, "Открыть за 100 ⭐", "Unlock for 100 ⭐"),
                format!("w:buy:{}", c.token),
            )])
        }
        bot.send_message(
            chat,
            format!(
                "{}\n\n{}",
                c.report.hook,
                tr(
                    l,
                    "Ответ и ещё три номинации — в полных итогах.",
                    "Unlock the answer and three more awards."
                )
            ),
        )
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
        send_card(bot, chat, &pool, &c, true).await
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
    if action == "new" && providers_configured() {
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
                let c = store::issue(&pool, uid, &channel, lang).await?;
                send_card(&ctx.bot, chat, &pool, &c, false).await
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
            send_card(&ctx.bot, chat, &pool, &c, true).await?;
        } else if action == "buy" {
            ctx.bot
                .send_invoice(
                    chat,
                    "Wrapped 2026",
                    format!(
                        "@{} · {}",
                        c.channel,
                        tr(lang, "Четыре номинации", "Four awards")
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
        ctx.bot
            .send_message(chat, lang.error_processing_request())
            .await?;
    }
    Ok(())
}
