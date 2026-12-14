use grammers_client::{types::Chat, Client, Config, InitParams};
use grammers_session::Session;
use log::{error, info, warn};
use lru::LruCache;
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::env;
use std::num::NonZeroUsize;
use std::sync::Arc;
use tokio::time::sleep;

use crate::backend_config::{Backend, API_INTERVAL, WEB_INTERVAL};
use crate::cache::CacheManager;
use crate::llm::{calculate_delay, MAX_RETRIES};
use crate::rate_limiters::telegram::TelegramRateLimiter;
use crate::session_manager::SessionManager;
use crate::web_scraper::TelegramWebScraper;
use deadpool_postgres::Pool;
use std::time::Duration;
use tokio::time::timeout;

#[derive(Serialize, Deserialize, Debug, Hash)]
pub struct MessageDict {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<String>>,
}

#[derive(Debug)]
pub struct AnalysisData {
    pub messages: Vec<MessageDict>,
    pub cache_key: String,
}

impl MessageDict {
    pub fn has_text(&self) -> bool {
        self.message
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
    }
}

pub struct AnalysisEngine {
    pub cache: CacheManager,
    web: Backend<TelegramWebScraper>,
    api: Backend<TelegramApi>,
}

struct TelegramApi {
    client: Option<Client>,
    api_id: i32,
    api_hash: String,
    resolved_channels: LruCache<String, Arc<Chat>>,
    rate_limiter: TelegramRateLimiter,
    session_files: Vec<String>,
}

impl AnalysisEngine {
    // Used by auxiliary binaries through the library crate; the main binary includes this
    // module separately and uses new_with_sessions after startup validation.
    #[allow(dead_code)]
    pub fn new(pool: Arc<Pool>) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let session_files = SessionManager::discover_sessions()?;
        Self::new_with_sessions(pool, session_files)
    }

    pub fn new_with_sessions(
        pool: Arc<Pool>,
        session_files: Vec<String>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let api_id = env::var("TG_API_ID")
            .map_err(|_| "TG_API_ID environment variable is required")?
            .parse::<i32>()
            .map_err(|_| "TG_API_ID must be a valid integer")?;

        let api_hash =
            env::var("TG_API_HASH").map_err(|_| "TG_API_HASH environment variable is required")?;

        let cache = CacheManager::new(pool);

        if session_files.is_empty() {
            return Err("No valid Telegram sessions provided".into());
        }
        info!("Configured {} validated session files", session_files.len());

        let web_scraper = TelegramWebScraper::new()
            .map_err(|e| format!("Failed to initialize web scraper: {}", e))?;

        let api = TelegramApi {
            client: None,
            api_id,
            api_hash,
            // bounded cache of resolved channels; arbitrary user-supplied usernames would
            // otherwise grow this map unbounded for the process lifetime
            resolved_channels: LruCache::new(NonZeroUsize::new(1024).unwrap()),
            rate_limiter: TelegramRateLimiter::new(),
            session_files,
        };
        Ok(Self {
            cache,
            api: Backend::new(api, API_INTERVAL),
            web: Backend::new(web_scraper, WEB_INTERVAL),
        })
    }

    // Called by the custom_prompt binary through the library.
    #[allow(dead_code)]
    pub async fn validate_channel(
        &self,
        channel: &str,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        self.api
            .acquire()
            .await
            .client()
            .validate_channel(channel)
            .await
    }

    pub async fn prepare_analysis_data(
        &self,
        channel: &str,
    ) -> Result<AnalysisData, Box<dyn std::error::Error + Send + Sync>> {
        let messages = if let Some(cached) = self.cache.load_channel_messages(channel).await {
            cached
        } else {
            let mut messages = tokio::select! {
                biased;
                mut web = self.web.acquire() => {
                    let url = format!("https://t.me/{}", channel.trim_start_matches('@'));
                    timeout(Duration::from_secs(90), web.client().scrape_channel_messages(&url, 10)).await??
                }
                mut api = self.api.acquire() => {
                    let api = api.client();
                    timeout(Duration::from_secs(90), async {
                        if !api.validate_channel(channel).await? {
                            return Err("Channel not found or not accessible".into());
                        }
                        api.get_all_messages_api(channel).await
                    }).await??
                }
            };
            messages.retain(MessageDict::has_text);
            if !messages.is_empty() {
                if let Err(e) = self.cache.save_channel_messages(channel, &messages).await {
                    error!("Failed to cache messages for {channel}: {e}");
                }
            }
            messages
        };
        let cache_key = self.cache.get_analysis_cache_key(&messages);
        Ok(AnalysisData {
            messages,
            cache_key,
        })
    }
}

impl TelegramApi {
    fn get_random_session(&self) -> &String {
        let mut rng = rand::thread_rng();
        let index = rng.gen_range(0..self.session_files.len());
        &self.session_files[index]
    }

    async fn ensure_client(&mut self) -> Result<&Client, Box<dyn std::error::Error + Send + Sync>> {
        if self.client.is_none() {
            info!("Initializing Telegram client...");

            for attempt in 0..=MAX_RETRIES {
                let session_file = self.get_random_session();
                let session = match Session::load_file(session_file) {
                    Ok(session) => {
                        info!("Loaded existing session: {}", session_file);
                        session
                    }
                    Err(_) => {
                        info!("Failed to load session {}, creating new one", session_file);
                        Session::new()
                    }
                };

                let config = Config {
                    session,
                    api_id: self.api_id,
                    api_hash: self.api_hash.clone(),
                    params: InitParams {
                        ..Default::default()
                    },
                };

                let client = match Client::connect(config).await {
                    Ok(client) => client,
                    Err(e) => {
                        if attempt == MAX_RETRIES {
                            error!(
                                "Failed to connect Telegram client after {} attempts: {}",
                                MAX_RETRIES + 1,
                                e
                            );
                            return Err(e.into());
                        }

                        let delay = calculate_delay(attempt);
                        warn!(
                            "Failed to connect Telegram client (attempt {}/{}): {}. Retrying in {}ms",
                            attempt + 1,
                            MAX_RETRIES + 1,
                            e,
                            delay.as_millis()
                        );
                        sleep(delay).await;
                        continue;
                    }
                };

                match client.is_authorized().await {
                    Ok(true) => {
                        info!(
                            "Client connected and authorized successfully (attempt {})",
                            attempt + 1
                        );
                        self.client = Some(client);
                        break;
                    }
                    Ok(false) => {
                        return Err("Client is not authorized. Please run the standalone analyzer first to authorize.".into());
                    }
                    Err(e) => {
                        if attempt == MAX_RETRIES {
                            error!(
                                "Failed to check client authorization after {} attempts: {}",
                                MAX_RETRIES + 1,
                                e
                            );
                            return Err(e.into());
                        }

                        let delay = calculate_delay(attempt);
                        warn!(
                            "Failed to check client authorization (attempt {}/{}): {}. Retrying in {}ms",
                            attempt + 1,
                            MAX_RETRIES + 1,
                            e,
                            delay.as_millis()
                        );
                        sleep(delay).await;
                    }
                }
            }
        }

        Ok(self.client.as_ref().unwrap())
    }

    pub async fn validate_channel(
        &mut self,
        channel_username: &str,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let clean_username = channel_username
            .strip_prefix('@')
            .unwrap_or(channel_username);

        info!("Validating channel: {}", clean_username);

        for attempt in 0..=MAX_RETRIES {
            self.rate_limiter.wait_for_username_resolution().await;

            let client = match self.ensure_client().await {
                Ok(client) => client,
                Err(e) => {
                    if attempt == MAX_RETRIES {
                        error!(
                            "Failed to get client for channel validation after {} attempts: {}",
                            MAX_RETRIES + 1,
                            e
                        );
                        return Err(e);
                    }

                    let delay = calculate_delay(attempt);
                    warn!(
                        "Failed to get client for channel validation (attempt {}/{}): {}. Retrying in {}ms",
                        attempt + 1,
                        MAX_RETRIES + 1,
                        e,
                        delay.as_millis()
                    );
                    sleep(delay).await;
                    continue;
                }
            };

            match client.resolve_username(clean_username).await {
                Ok(Some(chat)) => {
                    info!(
                        "Channel {} is valid and accessible (attempt {})",
                        clean_username,
                        attempt + 1
                    );
                    // cache the resolved channel
                    self.resolved_channels
                        .put(clean_username.to_string(), Arc::new(chat));
                    return Ok(true);
                }
                Ok(None) => {
                    info!("Channel {} not found", clean_username);
                    return Ok(false);
                }
                Err(e) => {
                    if attempt == MAX_RETRIES {
                        error!(
                            "Error validating channel {} after {} attempts: {}",
                            clean_username,
                            MAX_RETRIES + 1,
                            e
                        );
                        return Err(e.into());
                    }

                    let delay = calculate_delay(attempt);
                    warn!(
                        "Channel validation failed for {} (attempt {}/{}): {}. Retrying in {}ms",
                        clean_username,
                        attempt + 1,
                        MAX_RETRIES + 1,
                        e,
                        delay.as_millis()
                    );
                    sleep(delay).await;
                    // reset client and clear channel cache on connection errors
                    self.client = None;
                    self.resolved_channels.pop(clean_username);
                }
            }
        }

        unreachable!()
    }

    async fn get_all_messages_api(
        &mut self,
        channel_username: &str,
    ) -> Result<Vec<MessageDict>, Box<dyn std::error::Error + Send + Sync>> {
        let clean_username = channel_username
            .strip_prefix('@')
            .unwrap_or(channel_username);

        // check for cached channel first, fallback to resolution if needed
        let cached_channel = self.resolved_channels.get(clean_username).cloned();
        let channel = if let Some(cached_channel) = cached_channel {
            info!("Using cached channel for {}", clean_username);
            Some(cached_channel)
        } else {
            info!("No cached channel found, resolving {}", clean_username);
            // get client reference
            let client = self.client.as_ref().ok_or("Client not initialized")?;
            // retry channel resolution
            let mut attempt = 0;
            loop {
                self.rate_limiter.wait_for_username_resolution().await;
                match client.resolve_username(clean_username).await {
                    Ok(channel) => {
                        if let Some(ref ch) = channel {
                            // cache the newly resolved channel
                            self.resolved_channels
                                .put(clean_username.to_string(), Arc::new(ch.clone()));
                        }
                        break channel.map(Arc::new);
                    }
                    Err(e) => {
                        if attempt == MAX_RETRIES {
                            error!(
                                "Failed to resolve channel {} after {} attempts: {}",
                                clean_username,
                                MAX_RETRIES + 1,
                                e
                            );
                            return Err(e.into());
                        }

                        let delay = calculate_delay(attempt);
                        warn!(
                            "Failed to resolve channel {} for message fetching (attempt {}/{}): {}. Retrying in {}ms",
                            clean_username,
                            attempt + 1,
                            MAX_RETRIES + 1,
                            e,
                            delay.as_millis()
                        );
                        sleep(delay).await;
                        attempt += 1;
                    }
                }
            }
        };

        let mut messages = Vec::new();
        let mut skipped = 0;

        if let Some(chat) = channel {
            let client = self.client.as_ref().ok_or("Client not initialized")?;
            for attempt in 0..=MAX_RETRIES {
                self.rate_limiter.wait_for_message_iteration().await;
                let mut message_iter = client.iter_messages(chat.as_ref());
                let mut current_messages = Vec::new();
                let mut current_skipped = 0;

                match async {
                    // Bound scanned posts, not just accepted ones: a channel may have
                    // years of only forwards or short captions.
                    for _ in 0..500 {
                        let Some(message) = message_iter.next().await? else {
                            break;
                        };
                        if message.forward_header().is_some() {
                            current_skipped += 1;
                            continue;
                        }
                        if message.text().trim().len() < 32 {
                            current_skipped += 1;
                            continue;
                        }

                        current_messages.push(MessageDict {
                            date: Some(message.date().format("%Y-%m-%d").to_string()),
                            message: Some(message.text().to_string()),
                            images: None, // Telegram API messages don't include images in this context
                        });

                        if current_messages.len() >= 100 {
                            break;
                        }
                    }
                    Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
                }
                .await
                {
                    Ok(_) => {
                        messages = current_messages;
                        skipped = current_skipped;
                        info!(
                            "Retrieved {} messages, skipped {} (attempt {})",
                            messages.len(),
                            skipped,
                            attempt + 1
                        );
                        break;
                    }
                    Err(e) => {
                        if attempt == MAX_RETRIES {
                            error!(
                                "Failed to fetch messages from {} after {} attempts: {}",
                                clean_username,
                                MAX_RETRIES + 1,
                                e
                            );
                            return Err(e);
                        }

                        let delay = calculate_delay(attempt);
                        warn!(
                            "Failed to fetch messages from {} (attempt {}/{}): {}. Retrying in {}ms",
                            clean_username,
                            attempt + 1,
                            MAX_RETRIES + 1,
                            e,
                            delay.as_millis()
                        );
                        sleep(delay).await;
                        // clear channel cache on message fetching errors
                        self.resolved_channels.pop(clean_username);
                    }
                }
            }
        }

        info!("Retrieved {} messages, skipped {}", messages.len(), skipped);
        Ok(messages)
    }
}
