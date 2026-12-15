use log::error;
use teloxide::prelude::*;
use teloxide::types::{
    CallbackQuery, ChatId, InlineKeyboardButton, InlineKeyboardMarkup, MaybeInaccessibleMessage,
};

use crate::bot::BotContext;
use crate::handlers::payment_handler::{
    PaymentHandler, BULK_PACKAGE_AMOUNT, BULK_PACKAGE_PRICE, SINGLE_PACKAGE_AMOUNT,
    SINGLE_PACKAGE_PRICE,
};
use crate::localization::Lang;
use crate::user_manager::UserManagerError;

pub struct CallbackHandler;

impl CallbackHandler {
    fn get_chat_id(message: &MaybeInaccessibleMessage) -> ChatId {
        match message {
            MaybeInaccessibleMessage::Regular(msg) => msg.chat.id,
            MaybeInaccessibleMessage::Inaccessible(msg) => msg.chat.id,
        }
    }

    pub fn create_payment_keyboard(lang: Lang) -> InlineKeyboardMarkup {
        let single_button = InlineKeyboardButton::callback(
            lang.btn_buy_single(SINGLE_PACKAGE_AMOUNT, SINGLE_PACKAGE_PRICE),
            "buy_single",
        );
        let bulk_button = InlineKeyboardButton::callback(
            lang.btn_buy_bulk(BULK_PACKAGE_AMOUNT, BULK_PACKAGE_PRICE),
            "buy_bulk",
        );

        InlineKeyboardMarkup::new(vec![vec![single_button], vec![bulk_button]])
    }

    pub fn create_analysis_selection_keyboard(
        channel_name: &str,
        lang: Lang,
    ) -> InlineKeyboardMarkup {
        let professional_button = InlineKeyboardButton::callback(
            format!("{} · 1 💳", lang.btn_professional_analysis()),
            format!("analysis_professional_{}", channel_name),
        );
        let personal_button = InlineKeyboardButton::callback(
            format!("{} · 1 💳", lang.btn_personal_analysis()),
            format!("analysis_personal_{}", channel_name),
        );
        let roast_button = InlineKeyboardButton::callback(
            format!("{} · 1 💳", lang.btn_roast_analysis()),
            format!("analysis_roast_{}", channel_name),
        );

        InlineKeyboardMarkup::new(vec![
            vec![professional_button],
            vec![personal_button],
            vec![roast_button],
        ])
    }

    pub async fn handle_callback_query(
        ctx: BotContext,
        query: CallbackQuery,
    ) -> ResponseResult<()> {
        let lang = Lang::from_code(query.from.language_code.as_deref());

        if let Some(data) = &query.data {
            if let Some(message) = &query.message {
                match data.as_str() {
                    d if d.starts_with("w:") => {
                        let _ = ctx.bot.answer_callback_query(&query.id).await;
                        let chat = Self::get_chat_id(message);
                        if chat.0 == query.from.id.0 as i64 {
                            crate::wrapped::callback(ctx, chat, d, lang).await?;
                        }
                    }
                    "buy_single" => {
                        Self::handle_buy_single_callback(ctx, message, &query, lang).await?;
                    }
                    "buy_bulk" => {
                        Self::handle_buy_bulk_callback(ctx, message, &query, lang).await?;
                    }
                    callback_data if callback_data.starts_with("analysis_") => {
                        Self::handle_analysis_callback(ctx, message, &query, callback_data, lang)
                            .await?;
                    }
                    _ => {
                        ctx.bot.answer_callback_query(&query.id).await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn handle_buy_single_callback(
        ctx: BotContext,
        message: &MaybeInaccessibleMessage,
        query: &CallbackQuery,
        lang: Lang,
    ) -> ResponseResult<()> {
        PaymentHandler::send_payment_invoice(
            ctx.bot.clone(),
            Self::get_chat_id(message),
            SINGLE_PACKAGE_AMOUNT,
            SINGLE_PACKAGE_PRICE,
            lang.invoice_single_title(),
            lang.invoice_single_description(),
        )
        .await?;

        ctx.bot.answer_callback_query(&query.id).await?;
        Ok(())
    }

    async fn handle_buy_bulk_callback(
        ctx: BotContext,
        message: &MaybeInaccessibleMessage,
        query: &CallbackQuery,
        lang: Lang,
    ) -> ResponseResult<()> {
        let discount = (SINGLE_PACKAGE_PRICE * BULK_PACKAGE_AMOUNT as u32) - BULK_PACKAGE_PRICE;
        PaymentHandler::send_payment_invoice(
            ctx.bot.clone(),
            Self::get_chat_id(message),
            BULK_PACKAGE_AMOUNT,
            BULK_PACKAGE_PRICE,
            lang.invoice_bulk_title(),
            &lang.invoice_bulk_description(discount),
        )
        .await?;

        ctx.bot.answer_callback_query(&query.id).await?;
        Ok(())
    }

    async fn handle_analysis_callback(
        ctx: BotContext,
        message: &MaybeInaccessibleMessage,
        query: &CallbackQuery,
        callback_data: &str,
        lang: Lang,
    ) -> ResponseResult<()> {
        // parse analysis type and channel from callback data
        let parts: Vec<&str> = callback_data.splitn(3, '_').collect();
        if parts.len() >= 3 {
            let analysis_type = parts[1]; // professional, personal, or roast
            let channel_name = parts[2];

            // reject anything but the known analysis types; callback data is user-controlled,
            // and an unknown/empty type would otherwise fail the DB CHECK or panic downstream
            if !matches!(analysis_type, "professional" | "personal" | "roast") {
                error!(
                    "Invalid analysis type in callback data: {:?}",
                    analysis_type
                );
                ctx.bot.answer_callback_query(&query.id).await?;
                return Ok(());
            }

            // Stop Telegram's loading spinner immediately. The database and analysis engine may
            // be busy, but acknowledging the tap must not wait behind either of them.
            if let Err(e) = ctx.bot.answer_callback_query(&query.id).await {
                error!("Failed to acknowledge analysis callback: {}", e);
            }

            let telegram_user_id = query.from.id.0 as i64;

            // check if user has credits before starting analysis
            let user = match ctx
                .user_manager
                .get_or_create_user(
                    telegram_user_id,
                    query.from.username.as_deref(),
                    Some(query.from.first_name.as_str()),
                    query.from.last_name.as_deref(),
                    None, // no referral in callback queries
                    query.from.language_code.as_deref(),
                )
                .await
            {
                Ok((user, _)) => user,
                Err(e) => {
                    error!("Failed to get user: {}", e);
                    ctx.bot
                        .send_message(Self::get_chat_id(message), lang.error_check_credits())
                        .await?;
                    return Ok(());
                }
            };

            if user.analysis_credits <= 0 {
                // no credits available, send payment options
                ctx.bot
                    .send_message(Self::get_chat_id(message), lang.no_credits_short())
                    .reply_markup(Self::create_payment_keyboard(lang))
                    .await?;

                return Ok(());
            }

            // create pending analysis record first
            let analysis_id = match ctx
                .user_manager
                .create_pending_analysis(
                    user.id,
                    channel_name,
                    analysis_type,
                    query.from.language_code.as_deref(),
                    &query.id,
                )
                .await
            {
                Ok(Some(id)) => id,
                Ok(None) => {
                    return Ok(());
                }
                Err(e) => {
                    let error_msg = match e {
                        UserManagerError::UserNotFound(_) => lang.error_user_not_found(),
                        _ => lang.error_start_analysis(),
                    };
                    let _ = ctx
                        .bot
                        .send_message(Self::get_chat_id(message), error_msg)
                        .await;
                    return Ok(());
                }
            };

            // This prompt asks for one choice. Remove its keyboard once a choice is claimed so
            // the same message cannot be used to enqueue more analyses accidentally.
            if let Err(e) = ctx
                .bot
                .edit_message_reply_markup(Self::get_chat_id(message), message.id())
                .await
            {
                error!("Failed to remove used analysis keyboard: {}", e);
            }

            let chat = Self::get_chat_id(message);
            let job = crate::user_manager::PendingAnalysis {
                id: analysis_id,
                user_id: user.id,
                telegram_user_id: chat.0,
                channel_name: channel_name.to_owned(),
                analysis_type: analysis_type.to_owned(),
                language: query.from.language_code.clone(),
            };
            tokio::spawn(async move {
                if let Err(e) = ctx.run_analysis(job).await {
                    error!("Analysis {analysis_id} failed: {e}");
                    // Other errors already have a specific message in the analysis path.
                    if let Some(err) = e.downcast_ref::<UserManagerError>() {
                        let text = match err {
                            UserManagerError::InsufficientCredits(_) => {
                                lang.error_insufficient_credits()
                            }
                            _ => lang.error_system(),
                        };
                        let _ = ctx.bot.send_message(chat, text).await;
                    }
                }
            });
        } else {
            ctx.bot.answer_callback_query(&query.id).await?;
        }
        Ok(())
    }
}
