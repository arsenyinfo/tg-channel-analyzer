use super::BotContext;
use crate::{
    cache::AnalysisResult, localization::Lang, user_manager::PendingAnalysis,
    utils::MessageFormatter,
};
use log::{error, info};
use std::sync::Arc;
use teloxide::{
    prelude::*,
    types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, ParseMode},
};
use tokio::sync::Mutex;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

impl BotContext {
    // Live callbacks and startup recovery use the same locks, billing and failure path.
    pub async fn run_analysis(&self, job: PendingAnalysis) -> Result<()> {
        let id = job.id;
        let result = self.process_analysis(job).await;
        if result.is_err() {
            if let Err(e) = self.user_manager.mark_analysis_failed(id).await {
                error!("Failed to mark analysis {id} as failed: {e}");
            }
        }
        result
    }

    async fn process_analysis(&self, job: PendingAnalysis) -> Result<()> {
        let user_chat_id = ChatId(job.telegram_user_id);
        let lang = Lang::from_code(job.language.as_deref());
        let analysis_id = job.id;
        let user_id = job.user_id;
        let channel_name = job.channel_name.as_str();
        let analysis_type = job.analysis_type.as_str();
        let bot = &self.bot;
        let analysis_engine = &self.analysis_engine;
        info!(
            "Starting {} analysis for channel: {}",
            analysis_type, channel_name
        );

        bot.send_message(user_chat_id, lang.analysis_in_progress(analysis_type))
            .await?;

        let channel_lock = {
            let mut locks = self.channel_locks.lock().await;
            // sweep out idle locks (strong_count == 1 means only the map holds it) so this
            // map does not grow unbounded with one entry per channel ever analyzed
            if locks.len() > 256 {
                locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            }
            locks
                .entry(channel_name.to_ascii_lowercase())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };

        let channel_guard = channel_lock.lock().await;

        let analysis_data = {
            match analysis_engine.prepare_analysis_data(channel_name).await {
                Ok(data) => data,
                Err(e) => {
                    error!(
                        "Failed to prepare analysis data for channel {}: {}",
                        channel_name, e
                    );
                    bot.send_message(user_chat_id, lang.error_analysis_prepare(channel_name))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Err(e);
                }
            }
        };

        if analysis_data.messages.is_empty() {
            bot.send_message(user_chat_id, lang.error_no_messages())
                .parse_mode(ParseMode::Html)
                .await?;
            return Err("No messages found in channel".into());
        }

        let cache = &analysis_engine.cache;
        let cached_result = cache
            .load_llm_result(&analysis_data.cache_key)
            .await
            .filter(|result| result.has_section(analysis_type));

        let (result, result_source) = if let Some(cached_result) = cached_result {
            info!("Using cached LLM result for channel {}", channel_name);
            (cached_result, "cache")
        } else {
            let prompt =
                match crate::prompts::analysis::generate_analysis_prompt(&analysis_data.messages) {
                    Ok(p) => p,
                    Err(e) => {
                        error!(
                            "Failed to generate analysis prompt for channel {}: {}",
                            channel_name, e
                        );
                        bot.send_message(user_chat_id, lang.error_prompt_generation())
                            .parse_mode(ParseMode::Html)
                            .await?;
                        return Err(e);
                    }
                };

            info!(
                "Querying LLM for {} analysis of channel {}...",
                analysis_type, channel_name
            );
            let llm_context = crate::llm::LlmRunContext::new(
                self.user_manager.pool(),
                "channel_analysis",
                Some(analysis_id),
            );
            let mut result =
                match crate::llm::analysis_query::query_and_parse_analysis(&prompt, &llm_context)
                    .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        error!(
                            "Failed to query LLM for {} analysis of channel {}: {}",
                            analysis_type, channel_name, e
                        );
                        bot.send_message(user_chat_id, lang.error_ai_service())
                            .parse_mode(ParseMode::Html)
                            .await?;
                        return Err(e);
                    }
                };
            result.messages_count = analysis_data.messages.len();

            if !result.has_section(analysis_type) {
                bot.send_message(user_chat_id, lang.error_no_analysis_content(analysis_type))
                    .await?;
                return Err("Missing requested analysis section".into());
            }
            if let Err(e) = cache
                .save_llm_result(&analysis_data.cache_key, &result)
                .await
            {
                error!("Failed to cache analysis result for channel {channel_name}: {e}");
            }
            (result, "generated")
        };
        drop(channel_guard);

        let remaining_credits = self
            .user_manager
            .atomic_complete_analysis(
                analysis_id,
                user_id,
                result_source,
                Some(&analysis_data.cache_key),
            )
            .await?;
        self.deliver_or_refund(&job, result, remaining_credits)
            .await
    }

    async fn deliver_or_refund(
        &self,
        job: &PendingAnalysis,
        result: AnalysisResult,
        remaining_credits: i32,
    ) -> Result<()> {
        let analysis_id = job.id;
        let user_manager = &self.user_manager;
        let user_id = job.user_id;
        let lang = Lang::from_code(job.language.as_deref());
        let delivery = async {
            self.bot
                .send_message(
                    ChatId(job.telegram_user_id),
                    lang.analysis_complete(&job.analysis_type, user_id, remaining_credits),
                )
                .parse_mode(ParseMode::Html)
                .await?;
            self.send_single_analysis_to_user(job, result, lang).await
        }
        .await;

        match delivery {
            Ok(()) => {
                // if this write fails the row stays delivered_at=NULL and the next startup
                // reconciliation will refund an already-delivered analysis (a rare, user-favoring
                // double-benefit requiring a DB failure in this exact window); log it loudly
                if let Err(e) = user_manager.mark_analysis_delivered(analysis_id).await {
                    error!("Failed to mark analysis {} delivered: {}", analysis_id, e);
                }
                Ok(())
            }
            Err(e) => {
                error!(
                    "Delivery failed for analysis {}, refunding credit: {}",
                    analysis_id, e
                );
                if let Err(re) = user_manager.refund_analysis(analysis_id, user_id).await {
                    error!("Failed to refund analysis {}: {}", analysis_id, re);
                }
                Err(e)
            }
        }
    }

    async fn send_single_analysis_to_user(
        &self,
        job: &PendingAnalysis,
        result: AnalysisResult,
        lang: Lang,
    ) -> Result<()> {
        let user_id = job.user_id;
        let channel_name = job.channel_name.as_str();
        let analysis_type = job.analysis_type.as_str();
        let user_chat_id = ChatId(job.telegram_user_id);
        let bot = &self.bot;
        let (analysis_content, quote) = match analysis_type {
            "professional" => (result.professional, result.quotes.professional),
            "personal" => (result.personal, result.quotes.personal),
            "roast" => (result.roast, result.quotes.roast),
            _ => (None, None),
        };

        match analysis_content {
            Some(content) if !content.trim().is_empty() => {
                // convert LLM markdown content to HTML first
                let html_content = MessageFormatter::markdown_to_html_safe(&content);

                // prepare header template that will be added to each part
                let header = lang
                    .analysis_result_header(&MessageFormatter::escape_html(channel_name), user_id);
                let analysis_header = lang.analysis_type_header(analysis_type);
                let quote_header = quote.as_deref().map_or_else(String::new, |quote| {
                    format!("<b>{}</b>\n\n", MessageFormatter::escape_html(quote))
                });

                // calculate available space for content after headers (using UTF-16 code units as Telegram does)
                const MAX_MESSAGE_LENGTH: usize = 3584;
                let headers_length = MessageFormatter::count_utf16_code_units(&header)
                    + MessageFormatter::count_utf16_code_units(&analysis_header)
                    + MessageFormatter::count_utf16_code_units(&quote_header);
                let available_content_length =
                    MAX_MESSAGE_LENGTH.saturating_sub(headers_length + 100); // buffer for part indicators

                // split content if needed
                let content_chunks = MessageFormatter::split_message_into_chunks(
                    &html_content,
                    available_content_length,
                );

                if content_chunks.iter().all(|chunk| chunk.trim().is_empty()) {
                    return Err("No deliverable analysis content".into());
                }
                for (i, chunk) in content_chunks.iter().enumerate() {
                    let lead = if i == 0 { quote_header.as_str() } else { "" };
                    let mut full_message = format!("{header}{analysis_header}{lead}{chunk}");
                    if content_chunks.len() > 1 {
                        full_message
                            .push_str(&lang.analysis_part_indicator(i + 1, content_chunks.len()));
                    }

                    let mut request = bot
                        .send_message(user_chat_id, full_message)
                        .parse_mode(ParseMode::Html);
                    if i == 0 {
                        if let Some(quote) = quote.as_deref() {
                            let referral_url =
                                format!("https://t.me/ScratchAuthorEgoBot?start={user_id}");
                            let mut share_url = reqwest::Url::parse("https://t.me/share/url")?;
                            share_url
                                .query_pairs_mut()
                                .append_pair("url", &referral_url)
                                .append_pair("text", &format!("{channel_name}\n{quote}"));
                            request = request.reply_markup(InlineKeyboardMarkup::new([[
                                InlineKeyboardButton::url(lang.share_analysis_button(), share_url),
                            ]]));
                        }
                    }
                    request.await?;
                }

                info!(
                    "Sent {} analysis results to user for channel: {} ({} parts)",
                    analysis_type,
                    channel_name,
                    content_chunks.len()
                );
            }
            _ => {
                error!(
                    "No {} analysis content available for channel: {} (user: {})",
                    analysis_type, channel_name, user_chat_id
                );
                bot.send_message(user_chat_id, lang.error_no_analysis_content(analysis_type))
                    .await?;
                return Err("No deliverable analysis section".into());
            }
        }

        Ok(())
    }
}
