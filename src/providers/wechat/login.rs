//! iLink QR-code login flow for the WeChat channel.
//!
//! This is a Rust-native port of the login state machine from the MIT-licensed
//! `wechat-harness-bot` reference implementation. It keeps active login
//! sessions in memory, long-polls `get_qrcode_status`, refreshes expired QR
//! codes, and returns the confirmed `bot_token` so OpenHuman can persist the
//! channel config without asking the user to paste a token manually.

use anyhow::Context as _;
use base64::Engine as _;
use parking_lot::Mutex;
use reqwest::Client;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::{ILINK_APP_CLIENT_VERSION, ILINK_APP_ID};

pub const DEFAULT_ILINK_BOT_TYPE: &str = "3";
const LOGIN_TTL: Duration = Duration::from_secs(5 * 60);
const QR_POLL_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_API_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const MAX_QR_REFRESH_COUNT: u32 = 3;

/// A freshly fetched QR code.
#[derive(Clone, Debug)]
pub struct WeChatQrCode {
    pub qrcode: String,
    pub qrcode_url: String,
}

/// Stable login status for RPC/UI consumers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WeChatLoginStatus {
    Wait,
    Scanned,
    NeedVerifyCode,
    Expired,
    VerifyCodeBlocked,
    BindRedirect,
    Confirmed,
    Failed,
}

impl WeChatLoginStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Wait => "wait",
            Self::Scanned => "scanned",
            Self::NeedVerifyCode => "need_verifycode",
            Self::Expired => "expired",
            Self::VerifyCodeBlocked => "verify_code_blocked",
            Self::BindRedirect => "binded_redirect",
            Self::Confirmed => "confirmed",
            Self::Failed => "failed",
        }
    }
}

/// One polling result returned by [`WeChatLoginManager::poll`].
#[derive(Clone, Debug)]
pub struct WeChatLoginPoll {
    pub status: WeChatLoginStatus,
    pub qrcode_url: Option<String>,
    pub bot_token: Option<String>,
    pub account_id: Option<String>,
    pub base_url: Option<String>,
    pub user_id: Option<String>,
    pub redirect_host: Option<String>,
    pub message: Option<String>,
}

#[derive(Clone)]
struct LoginSession {
    qrcode: String,
    qrcode_url: String,
    started_at: Instant,
    pending_verify_code: Option<String>,
    current_api_base_url: String,
    qr_refresh_count: u32,
}

impl LoginSession {
    fn is_fresh(&self) -> bool {
        self.started_at.elapsed() < LOGIN_TTL
    }
}

fn random_wechat_uin() -> String {
    let n: u32 = rand::random();
    base64::engine::general_purpose::STANDARD.encode(n.to_string())
}

fn ensure_base_url(url: &str) -> String {
    url.trim_end_matches('/').to_string()
}

fn parse_common_http_error(resp: reqwest::Response, label: &str) -> anyhow::Error {
    let status = resp.status();
    anyhow::anyhow!("{label} HTTP {status}")
}

async fn api_get(
    client: &Client,
    base_url: &str,
    endpoint: &str,
    timeout: Duration,
) -> anyhow::Result<Value> {
    let url = format!("{}/{}", ensure_base_url(base_url), endpoint);
    let resp = client
        .get(&url)
        .header("iLink-App-Id", ILINK_APP_ID)
        .header("iLink-App-ClientVersion", ILINK_APP_CLIENT_VERSION)
        .timeout(timeout)
        .send()
        .await
        .with_context(|| format!("WeChat QR GET {endpoint}"))?;
    if !resp.status().is_success() {
        return Err(parse_common_http_error(resp, "WeChat QR GET"));
    }
    resp.json::<Value>()
        .await
        .with_context(|| format!("WeChat QR GET {endpoint}: invalid JSON"))
}

async fn api_post_qr(
    client: &Client,
    base_url: &str,
    endpoint: &str,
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
        .json(&body)
        .timeout(timeout)
        .send()
        .await
        .with_context(|| format!("WeChat QR POST {endpoint}"))?;
    if !resp.status().is_success() {
        return Err(parse_common_http_error(resp, "WeChat QR POST"));
    }
    resp.json::<Value>()
        .await
        .with_context(|| format!("WeChat QR POST {endpoint}: invalid JSON"))
}

async fn fetch_qrcode(
    client: &Client,
    base_url: &str,
    bot_type: &str,
    local_token_list: &[String],
) -> anyhow::Result<Value> {
    let endpoint = format!(
        "ilink/bot/get_bot_qrcode?bot_type={}",
        urlencoding::encode(bot_type)
    );
    api_post_qr(
        client,
        base_url,
        &endpoint,
        json!({ "local_token_list": local_token_list }),
        DEFAULT_API_TIMEOUT,
    )
    .await
}

async fn poll_qrcode_status(
    client: &Client,
    base_url: &str,
    qrcode: &str,
    verify_code: Option<&str>,
) -> anyhow::Result<Value> {
    let mut endpoint = format!(
        "ilink/bot/get_qrcode_status?qrcode={}",
        urlencoding::encode(qrcode)
    );
    if let Some(code) = verify_code {
        endpoint.push_str(&format!("&verify_code={}", urlencoding::encode(code)));
    }
    api_get(client, base_url, &endpoint, QR_POLL_TIMEOUT).await
}

fn is_timeout(err: &anyhow::Error) -> bool {
    if let Some(re) = err.downcast_ref::<reqwest::Error>() {
        return re.is_timeout();
    }
    let text = err.to_string().to_ascii_lowercase();
    text.contains("timeout") || text.contains("timed out")
}

/// In-memory manager for concurrent iLink QR login flows.
pub struct WeChatLoginManager {
    client: Client,
    sessions: Mutex<HashMap<String, LoginSession>>,
}

impl Default for WeChatLoginManager {
    fn default() -> Self {
        Self::new()
    }
}

impl WeChatLoginManager {
    pub fn new() -> Self {
        Self::with_client(Client::new())
    }

    pub fn with_client(client: Client) -> Self {
        Self {
            client,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn purge_expired_locked(sessions: &mut HashMap<String, LoginSession>) {
        sessions.retain(|_, s| s.is_fresh());
    }

    /// Start a login flow and return the QR content (image/data URL).
    ///
    /// Reuses an existing fresh QR for the same `session_key` unless the caller
    /// passes `force = true`.
    pub async fn start(
        &self,
        session_key: &str,
        base_url: &str,
        bot_type: Option<&str>,
        local_token_list: &[String],
        force: bool,
    ) -> anyhow::Result<WeChatQrCode> {
        {
            let mut sessions = self.sessions.lock();
            Self::purge_expired_locked(&mut sessions);

            if !force
                && let Some(existing) = sessions.get(session_key)
                && existing.is_fresh()
                && !existing.qrcode_url.is_empty()
            {
                return Ok(WeChatQrCode {
                    qrcode: existing.qrcode.clone(),
                    qrcode_url: existing.qrcode_url.clone(),
                });
            }
        }

        let bot_type = bot_type.unwrap_or(DEFAULT_ILINK_BOT_TYPE);
        let qr = fetch_qrcode(&self.client, base_url, bot_type, local_token_list).await?;
        let qrcode = qr
            .get("qrcode")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("WeChat QR response missing qrcode"))?
            .to_string();
        let qrcode_url = qr
            .get("qrcode_img_content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        self.sessions.lock().insert(
            session_key.to_string(),
            LoginSession {
                qrcode: qrcode.clone(),
                qrcode_url: qrcode_url.clone(),
                started_at: Instant::now(),
                pending_verify_code: None,
                current_api_base_url: ensure_base_url(base_url),
                qr_refresh_count: 0,
            },
        );

        Ok(WeChatQrCode { qrcode, qrcode_url })
    }

    /// Store the verification code shown on the user's phone.
    pub fn submit_verify_code(&self, session_key: &str, code: &str) -> anyhow::Result<()> {
        let mut sessions = self.sessions.lock();
        let session = sessions
            .get_mut(session_key)
            .ok_or_else(|| anyhow::anyhow!("WeChat login session not found"))?;
        session.pending_verify_code = Some(code.trim().to_string());
        Ok(())
    }

    /// Long-poll the QR status until the login is confirmed, expired, needs a
    /// verification code, or `timeout` elapses.
    pub async fn poll(
        &self,
        session_key: &str,
        timeout: Duration,
    ) -> anyhow::Result<WeChatLoginPoll> {
        let timeout = timeout.max(Duration::from_secs(1));
        let deadline = Instant::now() + timeout;
        let bot_type = DEFAULT_ILINK_BOT_TYPE.to_string();

        loop {
            let session = {
                let sessions = self.sessions.lock();
                sessions.get(session_key).cloned()
            };
            let Some(mut session) = session else {
                return Ok(WeChatLoginPoll {
                    status: WeChatLoginStatus::Failed,
                    qrcode_url: None,
                    bot_token: None,
                    account_id: None,
                    base_url: None,
                    user_id: None,
                    redirect_host: None,
                    message: Some("WeChat login session not found".to_string()),
                });
            };

            if !session.is_fresh() {
                self.sessions.lock().remove(session_key);
                return Ok(WeChatLoginPoll {
                    status: WeChatLoginStatus::Expired,
                    qrcode_url: Some(session.qrcode_url.clone()),
                    bot_token: None,
                    account_id: None,
                    base_url: None,
                    user_id: None,
                    redirect_host: None,
                    message: Some("二维码已过期，请重新生成".to_string()),
                });
            }

            let status_value = match poll_qrcode_status(
                &self.client,
                &session.current_api_base_url,
                &session.qrcode,
                session.pending_verify_code.as_deref(),
            )
            .await
            {
                Ok(v) => v,
                Err(e) if is_timeout(&e) => {
                    // A long-poll timeout is normal; keep waiting.
                    if Instant::now() >= deadline {
                        return Ok(WeChatLoginPoll {
                            status: WeChatLoginStatus::Wait,
                            qrcode_url: Some(session.qrcode_url.clone()),
                            bot_token: None,
                            account_id: None,
                            base_url: None,
                            user_id: None,
                            redirect_host: None,
                            message: Some("等待扫码".to_string()),
                        });
                    }
                    tokio::time::sleep(POLL_INTERVAL).await;
                    continue;
                }
                Err(e) => return Err(e),
            };

            let status = status_value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("wait")
                .to_string();

            match status.as_str() {
                "wait" => {}
                "scaned" => {
                    session.pending_verify_code = None;
                }
                "need_verifycode" => {
                    let qrcode_url = status_value
                        .get("qrcode_img_content")
                        .and_then(Value::as_str)
                        .unwrap_or(&session.qrcode_url)
                        .to_string();
                    self.sessions
                        .lock()
                        .insert(session_key.to_string(), session);
                    return Ok(WeChatLoginPoll {
                        status: WeChatLoginStatus::NeedVerifyCode,
                        qrcode_url: Some(qrcode_url),
                        bot_token: None,
                        account_id: None,
                        base_url: None,
                        user_id: None,
                        redirect_host: None,
                        message: Some("输入手机微信显示的数字，以继续连接".to_string()),
                    });
                }
                "expired" => {
                    session.qr_refresh_count += 1;
                    if session.qr_refresh_count > MAX_QR_REFRESH_COUNT {
                        self.sessions.lock().remove(session_key);
                        return Ok(WeChatLoginPoll {
                            status: WeChatLoginStatus::Expired,
                            qrcode_url: Some(session.qrcode_url.clone()),
                            bot_token: None,
                            account_id: None,
                            base_url: None,
                            user_id: None,
                            redirect_host: None,
                            message: Some("二维码多次失效，连接流程已停止".to_string()),
                        });
                    }
                    match fetch_qrcode(&self.client, &session.current_api_base_url, &bot_type, &[])
                        .await
                    {
                        Ok(qr) => {
                            session.qrcode = qr
                                .get("qrcode")
                                .and_then(Value::as_str)
                                .unwrap_or(&session.qrcode)
                                .to_string();
                            session.qrcode_url = qr
                                .get("qrcode_img_content")
                                .and_then(Value::as_str)
                                .unwrap_or(&session.qrcode_url)
                                .to_string();
                            session.started_at = Instant::now();
                            session.pending_verify_code = None;
                            self.sessions
                                .lock()
                                .insert(session_key.to_string(), session);
                        }
                        Err(_) => {
                            self.sessions.lock().remove(session_key);
                            return Ok(WeChatLoginPoll {
                                status: WeChatLoginStatus::Failed,
                                qrcode_url: Some(session.qrcode_url),
                                bot_token: None,
                                account_id: None,
                                base_url: None,
                                user_id: None,
                                redirect_host: None,
                                message: Some("刷新二维码失败".to_string()),
                            });
                        }
                    }
                    continue;
                }
                "verify_code_blocked" => {
                    session.qr_refresh_count += 1;
                    session.pending_verify_code = None;
                    if session.qr_refresh_count > MAX_QR_REFRESH_COUNT {
                        self.sessions.lock().remove(session_key);
                        return Ok(WeChatLoginPoll {
                            status: WeChatLoginStatus::VerifyCodeBlocked,
                            qrcode_url: Some(session.qrcode_url.clone()),
                            bot_token: None,
                            account_id: None,
                            base_url: None,
                            user_id: None,
                            redirect_host: None,
                            message: Some("多次输入错误，请稍后再试".to_string()),
                        });
                    }
                    match fetch_qrcode(&self.client, &session.current_api_base_url, &bot_type, &[])
                        .await
                    {
                        Ok(qr) => {
                            session.qrcode = qr
                                .get("qrcode")
                                .and_then(Value::as_str)
                                .unwrap_or(&session.qrcode)
                                .to_string();
                            session.qrcode_url = qr
                                .get("qrcode_img_content")
                                .and_then(Value::as_str)
                                .unwrap_or(&session.qrcode_url)
                                .to_string();
                            session.started_at = Instant::now();
                            self.sessions
                                .lock()
                                .insert(session_key.to_string(), session);
                        }
                        Err(_) => {
                            self.sessions.lock().remove(session_key);
                            return Ok(WeChatLoginPoll {
                                status: WeChatLoginStatus::Failed,
                                qrcode_url: Some(session.qrcode_url),
                                bot_token: None,
                                account_id: None,
                                base_url: None,
                                user_id: None,
                                redirect_host: None,
                                message: Some("刷新二维码失败".to_string()),
                            });
                        }
                    }
                    continue;
                }
                "binded_redirect" => {
                    self.sessions.lock().remove(session_key);
                    return Ok(WeChatLoginPoll {
                        status: WeChatLoginStatus::BindRedirect,
                        qrcode_url: Some(session.qrcode_url),
                        bot_token: None,
                        account_id: None,
                        base_url: None,
                        user_id: None,
                        redirect_host: None,
                        message: Some("已连接过此机器人，无需重复连接".to_string()),
                    });
                }
                "scaned_but_redirect" => {
                    if let Some(host) = status_value
                        .get("redirect_host")
                        .and_then(Value::as_str)
                        .filter(|h| !h.is_empty())
                    {
                        session.current_api_base_url = format!("https://{host}");
                    }
                }
                "confirmed" => {
                    let bot_token = status_value
                        .get("bot_token")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            anyhow::anyhow!("WeChat login confirmed but bot_token missing")
                        })?
                        .to_string();
                    let account_id = status_value
                        .get("ilink_bot_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let base_url = status_value
                        .get("baseurl")
                        .and_then(Value::as_str)
                        .unwrap_or(&session.current_api_base_url)
                        .to_string();
                    let user_id = status_value
                        .get("ilink_user_id")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    self.sessions.lock().remove(session_key);
                    return Ok(WeChatLoginPoll {
                        status: WeChatLoginStatus::Confirmed,
                        qrcode_url: Some(session.qrcode_url),
                        bot_token: Some(bot_token),
                        account_id: Some(account_id),
                        base_url: Some(base_url),
                        user_id,
                        redirect_host: None,
                        message: Some("已连接微信".to_string()),
                    });
                }
                _ => {}
            }

            let qrcode_url = session.qrcode_url.clone();
            self.sessions
                .lock()
                .insert(session_key.to_string(), session);

            if Instant::now() >= deadline {
                let current_status = if status.as_str() == "scaned" {
                    WeChatLoginStatus::Scanned
                } else {
                    WeChatLoginStatus::Wait
                };
                return Ok(WeChatLoginPoll {
                    status: current_status,
                    qrcode_url: Some(qrcode_url),
                    bot_token: None,
                    account_id: None,
                    base_url: None,
                    user_id: None,
                    redirect_host: None,
                    message: Some("等待扫码".to_string()),
                });
            }

            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_status_as_str_matches_protocol_values() {
        assert_eq!(WeChatLoginStatus::Wait.as_str(), "wait");
        assert_eq!(WeChatLoginStatus::Scanned.as_str(), "scanned");
        assert_eq!(
            WeChatLoginStatus::NeedVerifyCode.as_str(),
            "need_verifycode"
        );
        assert_eq!(WeChatLoginStatus::Expired.as_str(), "expired");
        assert_eq!(WeChatLoginStatus::Confirmed.as_str(), "confirmed");
    }

    #[test]
    fn random_uin_is_base64_of_decimal_string() {
        let uin = random_wechat_uin();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&uin)
            .expect("uin should be valid base64");
        let text = String::from_utf8(decoded).expect("uin should decode to utf8");
        assert!(text.parse::<u32>().is_ok());
    }

    #[test]
    fn ensure_base_url_strips_trailing_slash() {
        assert_eq!(
            ensure_base_url("https://ilinkai.weixin.qq.com/"),
            "https://ilinkai.weixin.qq.com"
        );
        assert_eq!(
            ensure_base_url("https://ilinkai.weixin.qq.com"),
            "https://ilinkai.weixin.qq.com"
        );
    }
}
