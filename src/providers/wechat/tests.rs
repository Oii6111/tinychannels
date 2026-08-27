use super::*;

#[test]
fn channel_name_is_wechat() {
    let ch = WeChatChannel::new("token".into(), vec![]);
    assert_eq!(ch.name(), "wechat");
}

#[test]
fn user_allowed_checks_wildcard_and_exact_match() {
    assert!(is_user_allowed(&["*".into()], "u1@im.wechat"));
    assert!(is_user_allowed(&["u1@im.wechat".into()], "u1@im.wechat"));
    assert!(!is_user_allowed(&["u2@im.wechat".into()], "u1@im.wechat"));
    assert!(!is_user_allowed(&[], "u1@im.wechat"));
}

#[test]
fn dedup_tracks_message_ids() {
    let ch = WeChatChannel::new("token".into(), vec![]);
    assert!(!ch.is_duplicate("msg-1"));
    assert!(ch.is_duplicate("msg-1"));
    assert!(!ch.is_duplicate("msg-2"));
    assert!(!ch.is_duplicate(""));
}

#[test]
fn extract_text_reads_text_and_voice_transcription() {
    let items = vec![
        json!({"type": 1, "text_item": {"text": "  hello  "}}),
        json!({"type": 3, "voice_item": {"text": "voice"}}),
    ];
    assert_eq!(WeChatChannel::extract_text(&items), "hello");

    let voice_only = vec![json!({"type": 3, "voice_item": {"text": "voice"}})];
    assert_eq!(WeChatChannel::extract_text(&voice_only), "voice");

    let empty = vec![json!({"type": 2, "image_item": {}})];
    assert_eq!(WeChatChannel::extract_text(&empty), "");
}

#[test]
fn config_serde_defaults_urls_and_allowlist() {
    let toml_str = r#"
bot_token = "tok"
allowed_users = ["u1@im.wechat"]
"#;
    let config: crate::config::WeChatConfig = toml::from_str(toml_str).unwrap();
    assert_eq!(config.bot_token, "tok");
    assert_eq!(config.base_url, "https://ilinkai.weixin.qq.com");
    assert_eq!(config.cdn_base_url, "https://novac2c.cdn.weixin.qq.com/c2c");
    assert_eq!(config.allowed_users, vec!["u1@im.wechat".to_string()]);
    assert_eq!(config.default_user, None);
}

#[test]
fn context_token_is_stored_and_retrieved() {
    let ch = WeChatChannel::new("token".into(), vec![]);
    ch.set_context_token("u1@im.wechat", "ctx-1");
    assert_eq!(ch.context_token("u1@im.wechat").as_deref(), Some("ctx-1"));
    assert_eq!(ch.context_token("u2@im.wechat"), None);
}

#[test]
fn base_info_contains_bot_agent() {
    let info = base_info();
    assert_eq!(info["bot_agent"].as_str(), Some("OpenHuman/0.1.0"));
    assert!(info["channel_version"].is_string());
}
