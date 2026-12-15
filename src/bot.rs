mod analysis_job;

use log::{error, info};
use std::collections::HashMap;
use std::sync::Arc;
use teloxide::prelude::*;
use teloxide::types::{CallbackQuery, ParseMode, PreCheckoutQuery, SuccessfulPayment};
use teloxide::utils::command::BotCommands;
use tokio::sync::Mutex;

use crate::analysis::AnalysisEngine;
use crate::handlers::{
    payment_handler::{BULK_PACKAGE_AMOUNT, BULK_PACKAGE_PRICE, SINGLE_PACKAGE_PRICE},
    CallbackHandler, CommandHandler, PaymentHandler,
};
use crate::localization::Lang;
use crate::user_manager::UserManager;
use crate::utils::MessageFormatter;

// per-channel locks to prevent concurrent LLM calls for the same channel
type ChannelLocks = Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>;

#[derive(BotCommands, Clone)]
#[command(rename_rule = "lowercase", description = "Supported commands:")]
pub enum Command {
    #[command(description = "start the bot")]
    Start,
    #[command(description = "2026 Wrapped")]
    Wrapped,
    #[command(description = "stop campaign notifications")]
    Stop,
    #[command(description = "buy 1 analysis for 100 stars")]
    Buy1,
    #[command(description = "buy 10 analyses for 500 stars")]
    Buy10,
}

#[derive(Clone)]
pub struct BotContext {
    pub bot: Arc<Bot>,
    pub analysis_engine: Arc<AnalysisEngine>,
    pub user_manager: Arc<UserManager>,
    pub payment_handler: PaymentHandler,
    channel_locks: ChannelLocks,
}

/// Both text messages and Wrapped callbacks accept the same public channel formats.
pub(crate) fn normalize_channel(text: &str) -> Option<String> {
    let name = ["@", "t.me/", "https://t.me/", "http://t.me/"]
        .into_iter()
        .find_map(|prefix| text.strip_prefix(prefix))?;
    ((5..=32).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .then(|| format!("@{name}"))
}

impl BotContext {
    pub fn new(
        bot_token: &str,
        user_manager: Arc<UserManager>,
        analysis_engine: Arc<AnalysisEngine>,
    ) -> Self {
        let bot = Arc::new(Bot::new(bot_token));
        let payment_handler = PaymentHandler::new(user_manager.clone());

        Self {
            bot,
            analysis_engine,
            user_manager,
            payment_handler,
            channel_locks: Default::default(),
        }
    }

    pub async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        info!("Starting Telegram bot...");
        // Operator overrides are loaded once, before dispatch. No extra DB wait on taps.
        let overrides: HashMap<u64, String> = self.user_manager.pool().get().await?
            .query(
                "SELECT telegram_user_id, language_override FROM users WHERE language_override IS NOT NULL",
                &[],
            ).await?
            .into_iter()
            .map(|r| (r.get::<_, i64>(0) as u64, r.get(1)))
            .collect();
        let apply_language = move |user: &mut teloxide::types::User| {
            if let Some(code) = overrides.get(&user.id.0) {
                user.language_code = Some(code.clone());
            }
        };
        let callback_language = apply_language.clone();

        crate::message_queue::start(self.bot.clone());

        let handler = dptree::entry()
            .branch(Update::filter_pre_checkout_query().endpoint(Self::pre_checkout))
            .branch(
                Update::filter_callback_query()
                    .map(move |mut query: CallbackQuery| {
                        callback_language(&mut query.from);
                        query
                    })
                    .endpoint(CallbackHandler::handle_callback_query),
            )
            .branch(
                Update::filter_message()
                    .map(move |mut msg: Message| {
                        if let Some(user) = msg.from.as_mut() {
                            apply_language(user);
                        }
                        msg
                    })
                    .branch(
                        dptree::entry()
                            .filter_command::<Command>()
                            .endpoint(CommandHandler::handle_command),
                    )
                    .branch(
                        dptree::entry()
                            .filter_map(|msg: Message| msg.successful_payment().cloned())
                            .endpoint(Self::successful_payment),
                    )
                    .branch(dptree::endpoint(Self::handle_message)),
            );

        Dispatcher::builder(self.bot.clone(), handler)
            .dependencies(dptree::deps![self.clone()])
            .error_handler(
                teloxide::error_handlers::LoggingErrorHandler::with_custom_text(
                    "An error from the update listener",
                ),
            )
            .enable_ctrlc_handler()
            .build()
            .dispatch()
            .await;

        Ok(())
    }

    async fn pre_checkout(ctx: BotContext, query: PreCheckoutQuery) -> ResponseResult<()> {
        if query.invoice_payload.starts_with("wrap:") {
            return crate::wrapped::checkout(ctx, query).await;
        }
        PaymentHandler::handle_pre_checkout_query(ctx.bot, query).await
    }

    async fn successful_payment(
        ctx: BotContext,
        msg: Message,
        payment: SuccessfulPayment,
    ) -> ResponseResult<()> {
        ctx.payment_handler
            .handle_successful_payment(ctx.bot, msg, payment)
            .await
    }

    async fn handle_message(ctx: BotContext, msg: Message) -> ResponseResult<()> {
        let lang = Lang::from_code(
            msg.from
                .as_ref()
                .and_then(|user| user.language_code.as_deref()),
        );

        if let Some(text) = msg.text() {
            let text = text.trim();

            // validate and normalize channel input
            if let Some(channel_name) = normalize_channel(text) {
                info!("Received channel analysis request: {}", channel_name);

                // get user info from telegram message
                let telegram_user_id = msg.from.as_ref().map(|user| user.id.0 as i64).unwrap_or(0);
                let username = msg.from.as_ref().and_then(|user| user.username.as_deref());
                let first_name = msg.from.as_ref().map(|user| user.first_name.as_str());
                let last_name = msg.from.as_ref().and_then(|user| user.last_name.as_deref());
                let language_code = msg
                    .from
                    .as_ref()
                    .and_then(|user| user.language_code.as_deref());

                // get or create user and check credits
                let user = match ctx
                    .user_manager
                    .get_or_create_user(
                        telegram_user_id,
                        username,
                        first_name,
                        last_name,
                        None,
                        language_code,
                    )
                    .await
                {
                    Ok((user, _)) => user,
                    Err(e) => {
                        error!("Failed to get/create user: {}", e);
                        ctx.bot
                            .send_message(msg.chat.id, lang.error_processing_request())
                            .await?;
                        return Ok(());
                    }
                };

                if crate::wrapped::providers_configured() && msg.chat.is_private() {
                    let (text, keys) =
                        crate::wrapped::channel_menu(&channel_name, lang, user.analysis_credits);
                    ctx.bot
                        .send_message(msg.chat.id, text)
                        .parse_mode(ParseMode::Html)
                        .reply_markup(keys)
                        .await?;
                    return Ok(());
                }
                // check if user has credits
                if user.analysis_credits <= 0 {
                    let bulk_discount =
                        (SINGLE_PACKAGE_PRICE * BULK_PACKAGE_AMOUNT as u32) - BULK_PACKAGE_PRICE;
                    let no_credits_msg = lang.no_credits_available(
                        SINGLE_PACKAGE_PRICE,
                        BULK_PACKAGE_PRICE,
                        bulk_discount,
                        user.analysis_credits,
                        user.total_analyses_performed,
                    );

                    ctx.bot
                        .send_message(msg.chat.id, no_credits_msg)
                        .parse_mode(ParseMode::Html)
                        .reply_markup(CallbackHandler::create_payment_keyboard(lang))
                        .await?;
                    return Ok(());
                }

                // send immediate response with credit info
                let credits_msg = lang.analysis_starting(user.analysis_credits - 1);
                ctx.bot
                    .send_message(msg.chat.id, credits_msg)
                    .parse_mode(ParseMode::Html)
                    .await?;

                // show analysis type selection directly (validation will happen during analysis)
                let selection_msg =
                    lang.analysis_select_type(&MessageFormatter::escape_html(&channel_name));

                ctx.bot
                    .send_message(msg.chat.id, selection_msg)
                    .parse_mode(ParseMode::Html)
                    .reply_markup(CallbackHandler::create_analysis_selection_keyboard(
                        &channel_name,
                        lang,
                    ))
                    .await?;
            } else {
                // send help message for invalid input
                ctx.bot
                    .send_message(msg.chat.id, lang.error_invalid_channel())
                    .await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_channel;
    #[test]
    fn public_channel_formats_share_one_normalization() {
        for prefix in ["@", "t.me/", "http://t.me/", "https://t.me/"] {
            assert_eq!(
                normalize_channel(&format!("{prefix}Ab_42")).as_deref(),
                Some("@Ab_42")
            );
        }
        assert!(normalize_channel(&format!("@{}", "a".repeat(32))).is_some());
        for invalid in [
            "@abcd",
            "@abcde/1",
            "@abcde?start=x",
            "https://example.com/abcde",
            "abcde",
            "@канал",
            "@a-bcd",
        ] {
            assert_eq!(normalize_channel(invalid), None);
        }
        assert!(normalize_channel(&format!("@{}", "a".repeat(33))).is_none());
    }
}
