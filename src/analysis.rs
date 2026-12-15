use grammers_client::{types::Chat, Client, Config, InitParams};
use grammers_session::Session;
use log::{error, info, warn};
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::env;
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
}

impl MessageDict {
    pub(crate) fn photo(&self) -> Option<&str> {
        self.images
            .as_ref()?
            .iter()
            .find(|url| crate::photos::supported(url))
            .map(String::as_str)
    }
    pub(crate) fn usable(&self) -> bool {
        self.has_text() || self.photo().is_some()
    }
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
    rate_limiter: TelegramRateLimiter,
    session_files: Vec<String>,
}

type History = Result<Vec<MessageDict>, Box<dyn std::error::Error + Send + Sync>>;

fn usable_history(history: History) -> History {
    history.map(|mut rows| {
        rows.retain(MessageDict::usable);
        rows
    })
}

async fn via_web(web: &mut TelegramWebScraper, channel: &str) -> History {
    let url = format!("https://t.me/{}", channel.trim_start_matches('@'));
    Ok(web.scrape_channel_messages(&url, 10).await?)
}

async fn via_api(api: &mut TelegramApi, channel: &str) -> History {
    timeout(Duration::from_secs(90), async {
        let name = channel.trim_start_matches('@');
        let chat = api.resolve_channel(name).await?;
        api.get_all_messages_api(name, &chat).await
    })
    .await?
}

impl AnalysisEngine {
    async fn fetch_history(&self, channel: &str) -> History {
        // Race only acquisition, never the requests. Release the first lease before fallback.
        let (first, used_web) = tokio::select! {
            biased;
            mut web=self.web.acquire()=>(via_web(web.client(),channel).await,true),
            mut api=self.api.acquire()=>(via_api(api.client(),channel).await,false),
        };
        let first = usable_history(first);
        if first.as_ref().is_ok_and(|v| !v.is_empty()) {
            return first;
        }
        // Never queue a fallback behind the 10-minute API cooldown.
        let wait = Duration::from_secs(3);
        if used_web {
            let Ok(mut api) = timeout(wait, self.api.acquire()).await else {
                return first;
            };
            usable_history(via_api(api.client(), channel).await)
        } else {
            let Ok(mut web) = timeout(wait, self.web.acquire()).await else {
                return first;
            };
            usable_history(via_web(web.client(), channel).await)
        }
    }

    // Used by auxiliary binaries through the library crate; the main binary includes this
    // module separately and uses new_with_sessions after startup validation.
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
            rate_limiter: TelegramRateLimiter::new(),
            session_files,
        };
        Ok(Self {
            cache,
            api: Backend::new(api, API_INTERVAL),
            web: Backend::new(web_scraper, WEB_INTERVAL),
        })
    }

    pub async fn prepare_analysis_data(
        &self,
        channel: &str,
    ) -> Result<AnalysisData, Box<dyn std::error::Error + Send + Sync>> {
        let messages = if let Some(cached) = self.cache.load_channel_messages(channel).await {
            cached
        } else {
            let messages = self.fetch_history(channel).await?;
            if !messages.is_empty() {
                if let Err(e) = self.cache.save_channel_messages(channel, &messages).await {
                    error!("Failed to cache messages for {channel}: {e}");
                }
            }
            messages
        };
        Ok(AnalysisData { messages })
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

    async fn resolve_channel(
        &mut self,
        clean_username: &str,
    ) -> Result<Chat, Box<dyn std::error::Error + Send + Sync>> {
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
                    return Ok(chat);
                }
                Ok(None) => {
                    info!("Channel {} not found", clean_username);
                    return Err("Channel not found or not accessible".into());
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
                    // reset client on connection errors
                    self.client = None;
                }
            }
        }

        unreachable!()
    }

    async fn get_all_messages_api(&mut self, clean_username: &str, chat: &Chat) -> History {
        let client = self.client.as_ref().ok_or("Client not initialized")?;
        for attempt in 0..=MAX_RETRIES {
            self.rate_limiter.wait_for_message_iteration().await;
            let mut message_iter = client.iter_messages(chat);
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
                    let photo = matches!(
                        message.media(),
                        Some(grammers_client::types::Media::Photo(_))
                    );
                    if !photo && message.text().trim().len() < 32 {
                        current_skipped += 1;
                        continue;
                    }

                    current_messages.push(MessageDict {
                        date: Some(message.date().format("%Y-%m-%d").to_string()),
                        message: Some(message.text().to_string()),
                        images: photo
                            .then(|| vec![format!("post:{clean_username}/{}", message.id())]),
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
                    info!(
                        "Retrieved {} messages, skipped {} (attempt {})",
                        current_messages.len(),
                        current_skipped,
                        attempt + 1
                    );
                    return Ok(current_messages);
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
                }
            }
        }
        unreachable!()
    }
}
