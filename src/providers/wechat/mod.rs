//! Personal WeChat channel backed by Tencent's official iLink bot protocol.
//!
//! The wire protocol is a pure HTTP/JSON API against `ilinkai.weixin.qq.com`:
//! QR-code login, long-poll `getUpdates`, `sendMessage`, `getConfig` (typing
//! ticket), and `sendTyping`. Media transfer additionally uses a CDN with
//! AES-128-ECB encryption; that part is currently not implemented in this
//! module and is tracked as a follow-up.
//!
//! This implementation was informed by the MIT-licensed
//! `@tencent-weixin/openclaw-weixin` plugin and the standalone
//! `wechat-harness-bot` reference implementation.

use crate::config::WeChatConfig;
use crate::traits::{Channel, ChannelMessage, SendMessage};
use anyhow::Context as _;
use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use uuid::Uuid;

const ILINK_APP_ID: &str = "bot";
const ILINK_APP_CLIENT_VERSION: &str = "256";
const DEFAULT_BOT_AGENT: &str = "OpenHuman/0.1.0";
const DEFAULT_LONG_POLL_TIMEOUT_MS: u64 = 35_000;
const DEFAULT_API_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_CONFIG_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_EXPIRED_ERRCODE: i64 = -14;
const SESSION_PAUSE: Duration = Duration::from_secs(60 * 60);
const MAX_CONSECUTIVE_FAILURES: u32 = 3;
const BACKOFF_DELAY: Duration = Duration::from_secs(30);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const DEDUP_CAPACITY: usize = 10_000;

pub mod login;

/// Message type constants from the iLink JSON protocol.
pub mod message_type {
    pub const NONE: i64 = 0;
    pub const USER: i64 = 1;
    pub const BOT: i64 = 2;
}

/// Message item type constants from the iLink JSON protocol.
pub mod message_item_type {
    pub const NONE: i64 = 0;
    pub const TEXT: i64 = 1;
    pub const IMAGE: i64 = 2;
    pub const VOICE: i64 = 3;
    pub const FILE: i64 = 4;
    pub const VIDEO: i64 = 5;
}

/// Message state constants from the iLink JSON protocol.
pub mod message_state {
    pub const NEW: i64 = 0;
    pub const GENERATING: i64 = 1;
    pub const FINISH: i64 = 2;
}

/// Typing status constants from the iLink JSON protocol.
pub mod typing_status {
    pub const TYPING: i64 = 1;
    pub const CANCEL: i64 = 2;
}

fn base_info() -> Value {
    json!({
        "channel_version": env!("CARGO_PKG_VERSION"),
        "bot_agent": DEFAULT_BOT_AGENT,
    })
}

fn random_wechat_uin() -> String {
    let n: u32 = rand::random();
    base64::engine::general_purpose::STANDARD.encode(n.to_string())
}

fn ensure_base_url(url: &str) -> String {
    url.trim_end_matches('/').to_string()
}

fn is_user_allowed(allowed_users: &[String], user_id: &str) -> bool {
    allowed_users.iter().any(|u| u == "*" || u == user_id)
}

async fn api_post(
    client: &reqwest::Client,
    base_url: &str,
    endpoint: &str,
    token: &str,
    body: Value,
    timeout: Duration,
) -> anyhow::Result<Value> {
    let url = format!("{}/{}", ensure_base_url(base_url), endpoint);
    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("AuthorizationType", "ilink_bot_token")
        .header("X-WECHAT-UIN", random_wechat_uin())
        .header("iLink-App-Id", ILINK_APP_ID)
        .header("iLink-App-ClientVersion", ILINK_APP_CLIENT_VERSION)
        .bearer_auth(token)
        .json(&body)
        .timeout(timeout)
        .send()
        .await
        .with_context(|| format!("WeChat {endpoint} request failed"))?;

    let status = resp.status();
    let text = resp
        .text()
        .await
        .with_context(|| format!("WeChat {endpoint} response read failed"))?;
    if !status.is_success() {
        anyhow::bail!("WeChat {endpoint} failed ({status}): {text}");
    }
    serde_json::from_str(&text).with_context(|| format!("WeChat {endpoint} returned invalid JSON"))
}

/// Personal WeChat channel using the iLink HTTP bot API.
pub struct WeChatChannel {
    token: String,
    base_url: String,
    cdn_base_url: String,
    allowed_users: Vec<String>,
    default_user: Option<String>,
    http_client: reqwest::Client,
    dedup: Arc<Mutex<HashSet<String>>>,
    context_tokens: Arc<Mutex<HashMap<String, String>>>,
    typing_tickets: Arc<Mutex<HashMap<String, String>>>,
    paused_until: Arc<Mutex<Option<Instant>>>,
}

impl WeChatChannel {
    pub fn new(bot_token: String, allowed_users: Vec<String>) -> Self {
        Self::from_config(WeChatConfig {
            bot_token,
            allowed_users,
            ..WeChatConfig::default()
        })
    }

    pub fn from_config(config: WeChatConfig) -> Self {
        Self {
            token: config.bot_token,
            base_url: config.base_url,
            cdn_base_url: config.cdn_base_url,
            allowed_users: config.allowed_users,
            default_user: config.default_user,
            http_client: reqwest::Client::new(),
            dedup: Arc::new(Mutex::new(HashSet::new())),
            context_tokens: Arc::new(Mutex::new(HashMap::new())),
            typing_tickets: Arc::new(Mutex::new(HashMap::new())),
            paused_until: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_http_client(
        bot_token: String,
        allowed_users: Vec<String>,
        http_client: reqwest::Client,
    ) -> Self {
        Self::with_http_client_from_config(
            WeChatConfig {
                bot_token,
                allowed_users,
                ..WeChatConfig::default()
            },
            http_client,
        )
    }

    pub fn with_http_client_from_config(
        config: WeChatConfig,
        http_client: reqwest::Client,
    ) -> Self {
        Self {
            token: config.bot_token,
            base_url: config.base_url,
            cdn_base_url: config.cdn_base_url,
            allowed_users: config.allowed_users,
            default_user: config.default_user,
            http_client,
            dedup: Arc::new(Mutex::new(HashSet::new())),
            context_tokens: Arc::new(Mutex::new(HashMap::new())),
            typing_tickets: Arc::new(Mutex::new(HashMap::new())),
            paused_until: Arc::new(Mutex::new(None)),
        }
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn cdn_base_url(&self) -> &str {
        &self.cdn_base_url
    }

    fn is_duplicate(&self, msg_id: &str) -> bool {
        if msg_id.is_empty() {
            return false;
        }
        let mut dedup = self.dedup.lock().expect("wechat dedup lock poisoned");
        if dedup.contains(msg_id) {
            return true;
        }
        if dedup.len() >= DEDUP_CAPACITY {
            let to_remove: Vec<String> = dedup.iter().take(DEDUP_CAPACITY / 2).cloned().collect();
            for key in to_remove {
                dedup.remove(&key);
            }
        }
        dedup.insert(msg_id.to_string());
        false
    }

    fn set_context_token(&self, user_id: &str, token: &str) {
        if token.is_empty() {
            return;
        }
        self.context_tokens
            .lock()
            .expect("wechat context lock poisoned")
            .insert(user_id.to_string(), token.to_string());
    }

    fn context_token(&self, user_id: &str) -> Option<String> {
        self.context_tokens
            .lock()
            .expect("wechat context lock poisoned")
            .get(user_id)
            .cloned()
    }

    async fn get_updates(&self, get_updates_buf: &str, timeout_ms: u64) -> anyhow::Result<Value> {
        let body = json!({
            "get_updates_buf": get_updates_buf,
            "base_info": base_info(),
        });
        let timeout = Duration::from_millis(timeout_ms.max(1000));
        match api_post(
            &self.http_client,
            &self.base_url,
            "ilink/bot/getupdates",
            &self.token,
            body,
            timeout,
        )
        .await
        {
            Ok(value) => Ok(value),
            Err(err)
                if err
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(|e| e.is_timeout()) =>
            {
                // A client-side timeout on the long poll is normal.
                Ok(json!({
                    "ret": 0,
                    "msgs": [],
                    "get_updates_buf": get_updates_buf,
                }))
            }
            Err(err) => Err(err),
        }
    }

    async fn send_message_value(&self, body: Value) -> anyhow::Result<()> {
        let mut payload = body.as_object().cloned().unwrap_or_default();
        payload.insert("base_info".into(), base_info());
        api_post(
            &self.http_client,
            &self.base_url,
            "ilink/bot/sendmessage",
            &self.token,
            Value::Object(payload),
            DEFAULT_API_TIMEOUT,
        )
        .await?;
        Ok(())
    }

    async fn send_text(&self, to: &str, text: &str) -> anyhow::Result<()> {
        let mut msg = serde_json::Map::new();
        msg.insert("from_user_id".into(), Value::String(String::new()));
        msg.insert("to_user_id".into(), Value::String(to.to_string()));
        msg.insert(
            "client_id".into(),
            Value::String(Uuid::new_v4().to_string()),
        );
        msg.insert("message_type".into(), json!(message_type::BOT));
        msg.insert("message_state".into(), json!(message_state::FINISH));
        msg.insert(
            "item_list".into(),
            json!([{
                "type": message_item_type::TEXT,
                "text_item": { "text": text },
            }]),
        );
        if let Some(token) = self.context_token(to) {
            msg.insert("context_token".into(), Value::String(token));
        }
        self.send_message_value(json!({ "msg": Value::Object(msg) }))
            .await
    }

    async fn get_config(
        &self,
        ilink_user_id: &str,
        context_token: Option<&str>,
    ) -> anyhow::Result<Value> {
        let body = json!({
            "ilink_user_id": ilink_user_id,
            "context_token": context_token.unwrap_or(""),
            "base_info": base_info(),
        });
        api_post(
            &self.http_client,
            &self.base_url,
            "ilink/bot/getconfig",
            &self.token,
            body,
            DEFAULT_CONFIG_TIMEOUT,
        )
        .await
    }

    async fn typing_ticket_for(&self, user_id: &str) -> Option<String> {
        if let Some(ticket) = self
            .typing_tickets
            .lock()
            .expect("wechat typing lock poisoned")
            .get(user_id)
            .cloned()
        {
            return Some(ticket);
        }
        let context_token = self.context_token(user_id);
        let resp = match self.get_config(user_id, context_token.as_deref()).await {
            Ok(resp) => resp,
            Err(_) => return None,
        };
        if resp.get("ret").and_then(Value::as_i64).unwrap_or(0) != 0 {
            return None;
        }
        let ticket = resp
            .get("typing_ticket")
            .and_then(Value::as_str)
            .map(str::to_string)?;
        self.typing_tickets
            .lock()
            .expect("wechat typing lock poisoned")
            .insert(user_id.to_string(), ticket.clone());
        Some(ticket)
    }

    async fn send_typing(&self, user_id: &str, ticket: &str, status: i64) -> anyhow::Result<()> {
        let body = json!({
            "ilink_user_id": user_id,
            "typing_ticket": ticket,
            "status": status,
            "base_info": base_info(),
        });
        api_post(
            &self.http_client,
            &self.base_url,
            "ilink/bot/sendtyping",
            &self.token,
            body,
            DEFAULT_CONFIG_TIMEOUT,
        )
        .await?;
        Ok(())
    }

    fn extract_text(item_list: &[Value]) -> String {
        for item in item_list {
            let item_type = item.get("type").and_then(Value::as_i64).unwrap_or(0);
            if item_type == message_item_type::TEXT {
                if let Some(text) = item
                    .pointer("/text_item/text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return text.to_string();
                }
            } else if item_type == message_item_type::VOICE
                && let Some(text) = item
                    .pointer("/voice_item/text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                return text.to_string();
            }
        }
        String::new()
    }

    async fn handle_inbound(
        &self,
        full: &Value,
        tx: &mpsc::Sender<ChannelMessage>,
    ) -> anyhow::Result<()> {
        let from_user_id = full
            .get("from_user_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if from_user_id.is_empty() {
            return Ok(());
        }

        let msg_id = full
            .get("message_id")
            .or_else(|| full.get("client_id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if self.is_duplicate(&msg_id) {
            return Ok(());
        }

        let context_token = full
            .get("context_token")
            .and_then(Value::as_str)
            .unwrap_or("");
        self.set_context_token(&from_user_id, context_token);

        let item_list = full
            .get("item_list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let content = Self::extract_text(&item_list);
        if content.is_empty() {
            return Ok(());
        }

        if !is_user_allowed(&self.allowed_users, &from_user_id) {
            tracing::warn!("WeChat: ignoring message from unauthorized user: {from_user_id}");
            return Ok(());
        }

        let timestamp = full
            .get("create_time_ms")
            .and_then(Value::as_u64)
            .map(|ms| ms / 1000)
            .unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
            });

        let channel_msg = ChannelMessage {
            id: if msg_id.is_empty() {
                Uuid::new_v4().to_string()
            } else {
                msg_id
            },
            sender: from_user_id.clone(),
            reply_target: from_user_id,
            content,
            channel: "wechat".to_string(),
            timestamp,
            thread_ts: None,
        };

        tx.send(channel_msg)
            .await
            .map_err(|_| anyhow::anyhow!("WeChat: message channel closed"))
    }
}

#[async_trait]
impl Channel for WeChatChannel {
    fn name(&self) -> &str {
        "wechat"
    }

    async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
        self.send_text(&message.recipient, &message.content).await
    }

    async fn listen(&self, tx: mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        let mut get_updates_buf = String::new();
        let mut next_timeout_ms = DEFAULT_LONG_POLL_TIMEOUT_MS;
        let mut consecutive_failures = 0_u32;

        loop {
            let paused_remaining = self
                .paused_until
                .lock()
                .expect("wechat pause lock poisoned")
                .and_then(|until| {
                    let dur = until.saturating_duration_since(Instant::now());
                    (!dur.is_zero()).then_some(dur)
                });
            if let Some(remaining) = paused_remaining {
                tracing::warn!(
                    "WeChat: session expired, pausing for {}s",
                    remaining.as_secs()
                );
                tokio::time::sleep(remaining).await;
                *self
                    .paused_until
                    .lock()
                    .expect("wechat pause lock poisoned") = None;
                continue;
            }

            match self.get_updates(&get_updates_buf, next_timeout_ms).await {
                Ok(resp) => {
                    if let Some(timeout) = resp
                        .get("longpolling_timeout_ms")
                        .and_then(Value::as_u64)
                        .filter(|t| *t > 0)
                    {
                        next_timeout_ms = timeout;
                    }

                    let ret = resp.get("ret").and_then(Value::as_i64).unwrap_or(0);
                    let errcode = resp.get("errcode").and_then(Value::as_i64).unwrap_or(0);
                    if ret != 0 || errcode != 0 {
                        if ret == SESSION_EXPIRED_ERRCODE || errcode == SESSION_EXPIRED_ERRCODE {
                            *self
                                .paused_until
                                .lock()
                                .expect("wechat pause lock poisoned") =
                                Some(Instant::now() + SESSION_PAUSE);
                            consecutive_failures = 0;
                            continue;
                        }
                        consecutive_failures += 1;
                        tracing::error!(
                            "WeChat: getUpdates failed ret={ret} errcode={errcode} errmsg={}",
                            resp.get("errmsg").and_then(|v| v.as_str()).unwrap_or("")
                        );
                        let delay = if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                            consecutive_failures = 0;
                            BACKOFF_DELAY
                        } else {
                            RETRY_DELAY
                        };
                        tokio::time::sleep(delay).await;
                        continue;
                    }

                    consecutive_failures = 0;
                    if let Some(buf) = resp
                        .get("get_updates_buf")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        get_updates_buf = buf.to_string();
                    }

                    if let Some(msgs) = resp.get("msgs").and_then(Value::as_array) {
                        for full in msgs {
                            self.handle_inbound(full, &tx).await?;
                        }
                    }
                }
                Err(err) => {
                    consecutive_failures += 1;
                    tracing::error!(
                        "WeChat: getUpdates error ({consecutive_failures}/{MAX_CONSECUTIVE_FAILURES}): {err:#}"
                    );
                    let delay = if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                        consecutive_failures = 0;
                        BACKOFF_DELAY
                    } else {
                        RETRY_DELAY
                    };
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    async fn health_check(&self) -> bool {
        !self.token.is_empty()
    }

    async fn start_typing(&self, recipient: &str) -> anyhow::Result<()> {
        if let Some(ticket) = self.typing_ticket_for(recipient).await {
            self.send_typing(recipient, &ticket, typing_status::TYPING)
                .await?;
        }
        Ok(())
    }

    async fn stop_typing(&self, recipient: &str) -> anyhow::Result<()> {
        let ticket = self
            .typing_tickets
            .lock()
            .expect("wechat typing lock poisoned")
            .get(recipient)
            .cloned();
        if let Some(ticket) = ticket {
            self.send_typing(recipient, &ticket, typing_status::CANCEL)
                .await?;
        }
        Ok(())
    }

    fn proactive_target(&self) -> Option<String> {
        self.default_user.clone()
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
