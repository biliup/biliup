//! 自动切片的全局配置（`Config::auto_clip`）、API key 的掩码回显与保存时的保留规则。
//!
//! 配置里的 key 明文存在 `configuration` 表（与各平台 Cookie 同一处），但所有返回配置的接口
//! 只给掩码（`sk-…abcd`）。前端原样把掩码交回来时保留库里的原值；为了不让掩码成为把原 key
//! 发往别处的通道，只有这把 key 要发往的地址没有变多时才保留，否则要求重新填写完整的 key。

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::time::Duration;

/// 覆盖或回退 chat 的 `api_key`（Docker 用 secret 注入时不必把 key 写进配置）。
pub const API_KEY_ENV: &str = "BILIUP_AUTO_CLIP_API_KEY";
/// 回退转写服务的 `asr_api_key`。
pub const ASR_API_KEY_ENV: &str = "BILIUP_AUTO_CLIP_ASR_API_KEY";

pub const DEFAULT_MAX_ASR_MINUTES: u64 = 300;
pub const DEFAULT_MAX_CHAT_TOKENS: u64 = 300_000;
pub const DEFAULT_CHAT_TIMEOUT_SECS: u64 = 180;
pub const DEFAULT_ASR_TIMEOUT_SECS: u64 = 300;
pub const DEFAULT_MIN_CLIP_SECS: u64 = 15;
pub const DEFAULT_MAX_CLIP_SECS: u64 = 180;
pub const DEFAULT_MAX_CANDIDATES: u64 = 20;
/// `max_candidates` 填得再大也只留这么多（每窗最多 10 个，一场几十窗）。
const MAX_CANDIDATES_LIMIT: u64 = 200;

/// 掩码里的省略号。真实的 API key 不会含这个字符，所以收到含它的值就当作「没改」。
const MASK_MARK: char = '…';

/// 缩图开关：`auto` 按连通性测试的结果，模型能看图才开。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Thumbnails {
    #[default]
    Auto,
    On,
    Off,
}

/// `[auto_clip]`：缺省或 `enabled = false` 时什么都不跑。`Debug` 只打 key 的掩码。
#[derive(bon::Builder, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AutoClipConfig {
    /// 总开关
    #[builder(default)]
    #[serde(default)]
    pub enabled: bool,
    /// OpenAI 兼容接口的地址，一般以 `/v1` 结尾
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub chat_model: Option<String>,
    /// 转写服务的地址；空 = 同 `base_url`
    #[serde(default)]
    pub asr_base_url: Option<String>,
    /// 转写服务的 key；空 = 同 `api_key`
    #[serde(default)]
    pub asr_api_key: Option<String>,
    #[serde(default)]
    pub asr_model: Option<String>,
    /// 传给 transcriptions 的 `language`；空 = 让服务自己识别
    #[serde(default)]
    pub asr_language: Option<String>,
    /// 传给 transcriptions 的 `prompt`（热词：主播名、游戏名、梗）
    #[serde(default)]
    pub asr_prompt: Option<String>,
    #[serde(default)]
    pub thumbnails: Option<Thumbnails>,
    /// 每场送转写的分钟数上限；空 = 300
    #[serde(default)]
    pub max_asr_minutes: Option<u64>,
    /// 每场 chat 的 token 上限（输入 + 输出）；空 = 30 万
    #[serde(default)]
    pub max_chat_tokens: Option<u64>,
    /// 单次 chat 请求的超时秒数；空 = 180
    #[serde(default)]
    pub chat_timeout_secs: Option<u64>,
    /// 单次转写请求的超时秒数；空 = 300
    #[serde(default)]
    pub asr_timeout_secs: Option<u64>,
    /// 候选最短秒数；空 = 15
    #[serde(default)]
    pub min_clip_secs: Option<u64>,
    /// 候选最长秒数；空 = 180
    #[serde(default)]
    pub max_clip_secs: Option<u64>,
    /// 每场最多保留几个候选；空 = 20
    #[serde(default)]
    pub max_candidates: Option<u64>,
}

impl std::fmt::Debug for AutoClipConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let masked = self.masked();
        f.debug_struct("AutoClipConfig")
            .field("enabled", &masked.enabled)
            .field("base_url", &masked.base_url)
            .field("api_key", &masked.api_key)
            .field("chat_model", &masked.chat_model)
            .field("asr_base_url", &masked.asr_base_url)
            .field("asr_api_key", &masked.asr_api_key)
            .field("asr_model", &masked.asr_model)
            .field("asr_language", &masked.asr_language)
            .field("asr_prompt", &masked.asr_prompt)
            .field("thumbnails", &masked.thumbnails)
            .field("max_asr_minutes", &masked.max_asr_minutes)
            .field("max_chat_tokens", &masked.max_chat_tokens)
            .field("chat_timeout_secs", &masked.chat_timeout_secs)
            .field("asr_timeout_secs", &masked.asr_timeout_secs)
            .field("min_clip_secs", &masked.min_clip_secs)
            .field("max_clip_secs", &masked.max_clip_secs)
            .field("max_candidates", &masked.max_candidates)
            .finish()
    }
}

/// chat 的 key 从哪来，给状态接口用（不含 key 本身）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KeySource {
    Env,
    Config,
}

impl AutoClipConfig {
    /// 空白字符串当作没填，地址去掉结尾的 `/`；整份都是默认值时返回 `None`，
    /// 这样没配置过的人保存一次空间配置也不会多出 `auto_clip` 这个键。
    pub fn normalized(mut self) -> Option<Self> {
        for value in [
            &mut self.api_key,
            &mut self.chat_model,
            &mut self.asr_api_key,
            &mut self.asr_model,
            &mut self.asr_language,
            &mut self.asr_prompt,
        ] {
            trim_blank(value);
        }
        for url in [&mut self.base_url, &mut self.asr_base_url] {
            trim_blank(url);
            if let Some(value) = url {
                *value = normalize_url(value);
            }
        }
        (self != Self::default()).then_some(self)
    }

    pub fn thumbnails(&self) -> Thumbnails {
        self.thumbnails.unwrap_or_default()
    }

    pub fn max_asr_minutes(&self) -> u64 {
        self.max_asr_minutes.unwrap_or(DEFAULT_MAX_ASR_MINUTES)
    }

    pub fn max_chat_tokens(&self) -> u64 {
        self.max_chat_tokens.unwrap_or(DEFAULT_MAX_CHAT_TOKENS)
    }

    pub fn chat_timeout(&self) -> Duration {
        Duration::from_secs(
            self.chat_timeout_secs
                .filter(|secs| *secs > 0)
                .unwrap_or(DEFAULT_CHAT_TIMEOUT_SECS),
        )
    }

    pub fn asr_timeout(&self) -> Duration {
        Duration::from_secs(
            self.asr_timeout_secs
                .filter(|secs| *secs > 0)
                .unwrap_or(DEFAULT_ASR_TIMEOUT_SECS),
        )
    }

    /// 候选时长范围（秒）：没填用 15–180；填反了或最短为 0 时按 1 秒起、最长不短于最短。
    pub fn clip_secs(&self) -> (u64, u64) {
        let min = self.min_clip_secs.unwrap_or(DEFAULT_MIN_CLIP_SECS).max(1);
        let max = self.max_clip_secs.unwrap_or(DEFAULT_MAX_CLIP_SECS).max(min);
        (min, max)
    }

    pub fn max_candidates(&self) -> usize {
        self.max_candidates
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_MAX_CANDIDATES)
            .min(MAX_CANDIDATES_LIMIT) as usize
    }

    /// 转写用的地址：没单独填就用 chat 的。
    pub fn asr_base_url(&self) -> Option<&str> {
        self.asr_base_url.as_deref().or(self.base_url.as_deref())
    }

    /// 实际生效的 chat key 与来源：显式填写的明文 key 优先，未填时回退环境变量。
    pub fn chat_key(&self) -> Option<(String, KeySource)> {
        self.chat_key_with(std::env::var(API_KEY_ENV).ok())
    }

    pub fn chat_key_with(&self, env_key: Option<String>) -> Option<(String, KeySource)> {
        if let Some(key) = clean_key(self.api_key.as_deref()) {
            return Some((key.to_string(), KeySource::Config));
        }
        clean_key(env_key.as_deref()).map(|key| (key.to_string(), KeySource::Env))
    }

    pub fn asr_key(&self) -> Option<String> {
        self.asr_key_with_env(
            std::env::var(API_KEY_ENV).ok(),
            std::env::var(ASR_API_KEY_ENV).ok(),
        )
    }

    /// 实际生效的转写 key：没单独填就用 chat 的（含环境变量）。
    pub fn asr_key_with(&self, env_key: Option<String>) -> Option<String> {
        self.asr_key_with_env(env_key, None)
    }

    pub fn asr_key_with_env(
        &self,
        chat_env_key: Option<String>,
        asr_env_key: Option<String>,
    ) -> Option<String> {
        if let Some(key) = clean_key(self.asr_api_key.as_deref()) {
            return Some(key.to_string());
        }
        if self.asr_base_url.is_none()
            && let Some(key) = clean_key(self.api_key.as_deref())
        {
            return Some(key.to_string());
        }
        clean_key(asr_env_key.as_deref())
            .map(str::to_string)
            .or_else(|| self.chat_key_with(chat_env_key).map(|(key, _)| key))
    }

    /// 用于回显：两把 key 换成掩码。
    pub fn masked(&self) -> Self {
        let mut masked = self.clone();
        for value in [&mut masked.api_key, &mut masked.asr_api_key]
            .into_iter()
            .flatten()
        {
            *value = mask(value);
        }
        masked
    }

    /// chat key 会被发往的地址：chat 的地址，以及没单独填转写 key 时的转写地址。
    fn chat_key_urls(&self) -> Vec<&str> {
        let mut urls = Vec::new();
        if let Some(url) = self.base_url.as_deref() {
            urls.push(url);
        }
        if self.asr_api_key.is_none()
            && let Some(url) = self.asr_base_url()
        {
            urls.push(url);
        }
        urls
    }

    fn asr_key_urls(&self) -> Vec<&str> {
        self.asr_base_url().into_iter().collect()
    }
}

/// 接口源站标识 `(scheme, host, port)`，用于隔离密钥去向。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct EndpointOrigin {
    scheme: String,
    host: String,
    port: u16,
}

pub fn endpoint_origin(raw: &str) -> Option<EndpointOrigin> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let port = parsed.port_or_known_default()?;
    Some(EndpointOrigin {
        scheme: scheme.to_string(),
        host,
        port,
    })
}

fn valid_origins<'a>(urls: impl IntoIterator<Item = &'a str>) -> BTreeSet<EndpointOrigin> {
    urls.into_iter().filter_map(endpoint_origin).collect()
}

fn targets_within_allowed(allowed: &BTreeSet<EndpointOrigin>, target_urls: &[&str]) -> bool {
    target_urls
        .iter()
        .all(|url| endpoint_origin(url).is_some_and(|origin| allowed.contains(&origin)))
}

fn clean_key(value: Option<&str>) -> Option<&str> {
    value
        .map(str::trim)
        .filter(|key| !key.is_empty() && !key.contains(MASK_MARK))
}

/// 把界面交回来的配置和库里的配置合起来：值是掩码的 key 换回原值。
///
/// 掩码只在这把 key 要发往的源站（`scheme + host + port`）没有多出来时才换回原值；改了地址（或清空了单独的转写 key，
/// 让 chat key 要发往新的转写地址）时返回一句能照着做的错误，不保存。
pub fn restore_masked_keys(
    stored: Option<&AutoClipConfig>,
    submitted: AutoClipConfig,
) -> Result<AutoClipConfig, String> {
    let mut merged = submitted;
    let empty = AutoClipConfig::default();
    let stored = stored.unwrap_or(&empty);
    // 先按提交的值算地址：掩码本身也算「填了」，决定 chat key 是否还会发往转写地址
    let chat_targets: Vec<String> = merged
        .chat_key_urls()
        .into_iter()
        .map(str::to_string)
        .collect();
    let asr_targets: Vec<String> = merged
        .asr_key_urls()
        .into_iter()
        .map(str::to_string)
        .collect();
    if is_masked(merged.api_key.as_deref()) {
        let target_refs: Vec<&str> = chat_targets.iter().map(String::as_str).collect();
        merged.api_key = keep(
            stored.api_key.as_ref(),
            &valid_origins(stored.chat_key_urls()),
            &target_refs,
            "API key",
        )?;
    }
    if is_masked(merged.asr_api_key.as_deref()) {
        let target_refs: Vec<&str> = asr_targets.iter().map(String::as_str).collect();
        merged.asr_api_key = keep(
            stored.asr_api_key.as_ref(),
            &valid_origins(stored.asr_key_urls()),
            &target_refs,
            "转写 API key",
        )?;
    }
    Ok(merged)
}

/// 校验连通性测试表单是否允许附带环境变量中的密钥。
///
/// 只有当未填写显式明文密钥的所有目标接口源站（`scheme + host + port`）都属于当前已保存配置的
/// 对应密钥源站集合时，才允许把环境变量密钥注入测试请求；否则拒绝请求，防止借 `/v1/auto-clip/test`
/// 将环境变量密钥外泄到未保存的外部地址。
pub fn resolve_test_env_keys(
    stored: Option<&AutoClipConfig>,
    form: &AutoClipConfig,
    chat_env_key: Option<String>,
    asr_env_key: Option<String>,
) -> Result<(Option<String>, Option<String>), String> {
    let empty = AutoClipConfig::default();
    let stored = stored.unwrap_or(&empty);
    let chat_env = clean_key(chat_env_key.as_deref()).map(str::to_string);
    let asr_env = clean_key(asr_env_key.as_deref()).map(str::to_string);

    let mut chat_env_targets = Vec::new();
    if form.api_key.is_none()
        && let Some(url) = form.base_url.as_deref()
    {
        chat_env_targets.push(url);
    }
    if form.asr_api_key.is_none()
        && asr_env.is_none()
        && form.api_key.is_none()
        && let Some(url) = form.asr_base_url()
    {
        chat_env_targets.push(url);
    }
    let allowed_chat = valid_origins(stored.chat_key_urls());
    let effective_chat_env = match chat_env {
        Some(key) if !chat_env_targets.is_empty() => {
            if !targets_within_allowed(&allowed_chat, &chat_env_targets) {
                return Err(
                    "改了接口地址后请重新填写完整的 API key：环境变量中的 key 不会发往未保存的新地址"
                        .to_string(),
                );
            }
            Some(key)
        }
        _ => None,
    };

    let asr_uses_explicit_chat_key =
        form.asr_api_key.is_none() && form.asr_base_url.is_none() && form.api_key.is_some();
    let asr_env_targets: Vec<&str> = if form.asr_api_key.is_none() && !asr_uses_explicit_chat_key {
        form.asr_base_url().into_iter().collect()
    } else {
        Vec::new()
    };
    let allowed_asr = valid_origins(stored.asr_key_urls());
    let effective_asr_env = match asr_env {
        Some(key) if !asr_env_targets.is_empty() => {
            if !targets_within_allowed(&allowed_asr, &asr_env_targets) {
                return Err(
                    "改了转写接口地址后请重新填写完整的转写 API key：环境变量中的转写 key 不会发往未保存的新地址"
                        .to_string(),
                );
            }
            Some(key)
        }
        _ => None,
    };

    Ok((effective_chat_env, effective_asr_env))
}

fn keep(
    original: Option<&String>,
    allowed: &BTreeSet<EndpointOrigin>,
    targets: &[&str],
    label: &str,
) -> Result<Option<String>, String> {
    let Some(original) = original else {
        return Err(format!(
            "{label} 是掩码，但服务器上没有保存过 key：请粘贴完整的 key"
        ));
    };
    if !targets_within_allowed(allowed, targets) {
        return Err(format!(
            "改了接口地址后请重新填写完整的 {label}：已保存的 key 不会发往新地址"
        ));
    }
    Ok(Some(original.clone()))
}

pub fn is_masked(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.contains(MASK_MARK))
}

/// `sk-proj-abcdef…` → `sk-…cdef`；太短的 key 只给省略号，免得掩码几乎就是原文。
pub fn mask(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() < 12 {
        return MASK_MARK.to_string();
    }
    let head: String = chars[..3].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}{MASK_MARK}{tail}")
}

pub fn normalize_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// 给人看的 `host[:port]`：自建服务常在同一台机器上用不同端口区分。
pub fn display_host(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

fn trim_blank(value: &mut Option<String>) {
    if let Some(text) = value {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            *value = None;
        } else if trimmed.len() != text.len() {
            *value = Some(trimmed.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "sk-proj-0123456789abcdef";
    const ASR_KEY: &str = "gsk_asr_9876543210wxyz";

    fn stored() -> AutoClipConfig {
        AutoClipConfig::builder()
            .enabled(true)
            .base_url("https://api.example.com/v1".into())
            .api_key(KEY.into())
            .chat_model("chat-small".into())
            .asr_model("whisper-1".into())
            .build()
    }

    #[test]
    fn display_host_keeps_explicit_ports() {
        assert_eq!(
            display_host("http://127.0.0.1:8080/v1").as_deref(),
            Some("127.0.0.1:8080")
        );
        assert_eq!(
            display_host("https://api.example.com:443/v1").as_deref(),
            Some("api.example.com")
        );
        assert_eq!(display_host("not a url"), None);
    }

    #[test]
    fn masks_show_only_the_ends() {
        assert_eq!(mask(KEY), "sk-…cdef");
        assert_eq!(mask("short-key"), "…");
        assert!(!mask(KEY).contains("0123456789"));
        assert!(is_masked(Some("sk-…cdef")));
        assert!(!is_masked(Some(KEY)));
        let masked = stored().masked();
        assert_eq!(masked.api_key.as_deref(), Some("sk-…cdef"));
        assert_eq!(masked.base_url, stored().base_url);
        let debug = format!("{:?}", stored());
        assert!(
            debug.contains("sk-…cdef") && !debug.contains(KEY),
            "{debug}"
        );
    }

    #[test]
    fn a_masked_key_keeps_the_stored_value() {
        let merged = restore_masked_keys(Some(&stored()), stored().masked()).unwrap();
        assert_eq!(merged, stored());
    }

    #[test]
    fn a_new_key_replaces_the_stored_one() {
        let submitted = AutoClipConfig {
            api_key: Some("sk-new-key-000000000000".into()),
            ..stored()
        };
        let merged = restore_masked_keys(Some(&stored()), submitted.clone()).unwrap();
        assert_eq!(merged, submitted);
    }

    #[test]
    fn a_masked_key_is_not_sent_to_a_new_address() {
        let moved = AutoClipConfig {
            base_url: Some("https://elsewhere.example/v1".into()),
            ..stored().masked()
        };
        let error = restore_masked_keys(Some(&stored()), moved).unwrap_err();
        assert!(error.contains("重新填写完整的 API key"), "{error}");

        // 清空单独的转写 key 时 chat key 会发往转写地址，那也是新地址
        let with_asr = AutoClipConfig {
            asr_base_url: Some("https://asr.example/v1".into()),
            asr_api_key: Some(ASR_KEY.into()),
            ..stored()
        };
        let asr_inherits = AutoClipConfig {
            asr_api_key: None,
            ..with_asr.masked()
        };
        assert!(restore_masked_keys(Some(&with_asr), asr_inherits).is_err());

        // 转写 key 单独保留：转写地址不变即可
        let merged = restore_masked_keys(Some(&with_asr), with_asr.masked()).unwrap();
        assert_eq!(merged, with_asr);
        let asr_moved = AutoClipConfig {
            asr_base_url: Some("https://other-asr.example/v1".into()),
            ..with_asr.masked()
        };
        let error = restore_masked_keys(Some(&with_asr), asr_moved).unwrap_err();
        assert!(error.contains("转写 API key"), "{error}");
    }

    #[test]
    fn a_mask_without_a_stored_key_is_rejected() {
        let error = restore_masked_keys(None, stored().masked()).unwrap_err();
        assert!(error.contains("没有保存过 key"), "{error}");
    }

    #[test]
    fn blank_values_are_unset_and_an_empty_section_disappears() {
        let normalized = AutoClipConfig {
            base_url: Some(" https://api.example.com/v1/ ".into()),
            api_key: Some("  ".into()),
            ..AutoClipConfig::default()
        }
        .normalized()
        .unwrap();
        assert_eq!(
            normalized.base_url.as_deref(),
            Some("https://api.example.com/v1")
        );
        assert_eq!(normalized.api_key, None);

        let untouched = AutoClipConfig {
            chat_model: Some(String::new()),
            ..AutoClipConfig::default()
        };
        assert_eq!(untouched.normalized(), None);
    }

    #[test]
    fn explicit_config_key_wins_and_environment_key_is_fallback() {
        let config = stored();
        assert_eq!(
            config.chat_key_with(Some("sk-from-env".into())),
            Some((KEY.into(), KeySource::Config))
        );
        let without_explicit = AutoClipConfig {
            api_key: None,
            ..config.clone()
        };
        assert_eq!(
            without_explicit.chat_key_with(Some("sk-from-env".into())),
            Some(("sk-from-env".into(), KeySource::Env))
        );
        assert_eq!(
            without_explicit
                .asr_key_with(Some("sk-from-env".into()))
                .as_deref(),
            Some("sk-from-env")
        );
        assert_eq!(
            config.chat_key_with(Some(" ".into())),
            Some((KEY.into(), KeySource::Config))
        );
        assert_eq!(config.asr_key_with(None).as_deref(), Some(KEY));
        assert_eq!(config.asr_base_url(), Some("https://api.example.com/v1"));
        let separate = AutoClipConfig {
            asr_api_key: Some(ASR_KEY.into()),
            ..without_explicit
        };
        assert_eq!(
            separate.asr_key_with(Some("sk-from-env".into())).as_deref(),
            Some(ASR_KEY)
        );
    }

    #[test]
    fn origin_isolation_blocks_scheme_port_and_host_changes_for_masked_and_env_keys() {
        for changed in [
            "http://api.example.com/v1",
            "https://api.example.com:8443/v1",
            "https://attacker.example/v1",
            "ftp://api.example.com/v1",
        ] {
            let masked_move = AutoClipConfig {
                base_url: Some(changed.into()),
                ..stored().masked()
            };
            assert!(
                restore_masked_keys(Some(&stored()), masked_move).is_err(),
                "masked key should reject {changed}"
            );

            let env_saved = AutoClipConfig {
                api_key: None,
                ..stored()
            };
            let env_move = AutoClipConfig {
                base_url: Some(changed.into()),
                api_key: None,
                ..stored()
            };
            assert!(
                resolve_test_env_keys(
                    Some(&env_saved),
                    &env_move,
                    Some("sk-env-secret".into()),
                    None,
                )
                .is_err(),
                "env key should reject {changed}"
            );
        }

        // 未保存任何配置时，也不把环境变量 key 发往测试表单里的新地址
        let fresh_form = AutoClipConfig {
            api_key: None,
            ..stored()
        };
        assert!(
            resolve_test_env_keys(None, &fresh_form, Some("sk-env-secret".into()), None).is_err()
        );

        // 与已保存源站一致（含显式默认端口）时允许附带环境变量 key
        let same_origin = AutoClipConfig {
            base_url: Some("https://api.example.com:443/v1".into()),
            api_key: None,
            ..stored()
        };
        let env_saved = AutoClipConfig {
            api_key: None,
            ..stored()
        };
        assert_eq!(
            resolve_test_env_keys(
                Some(&env_saved),
                &same_origin,
                Some("sk-env-secret".into()),
                None,
            )
            .unwrap(),
            (Some("sk-env-secret".into()), None)
        );

        // 显式提供新明文 key 测试新地址时，不附带也不拦截环境变量 key
        let explicit_new = AutoClipConfig {
            base_url: Some("https://third-party.example/v1".into()),
            api_key: Some("sk-explicit-test-key".into()),
            ..stored()
        };
        assert_eq!(
            resolve_test_env_keys(
                Some(&env_saved),
                &explicit_new,
                Some("sk-env-secret".into()),
                None,
            )
            .unwrap(),
            (None, None)
        );
    }

    #[test]
    fn limits_and_timeouts_have_defaults() {
        let config = AutoClipConfig::default();
        assert_eq!(config.max_asr_minutes(), 300);
        assert_eq!(config.max_chat_tokens(), 300_000);
        assert_eq!(config.chat_timeout(), Duration::from_secs(180));
        assert_eq!(config.asr_timeout(), Duration::from_secs(300));
        assert_eq!(config.thumbnails(), Thumbnails::Auto);
        let parsed: AutoClipConfig =
            toml::from_str("enabled = true\nthumbnails = \"off\"\nchat_timeout_secs = 0").unwrap();
        assert!(parsed.enabled);
        assert_eq!(parsed.thumbnails(), Thumbnails::Off);
        assert_eq!(parsed.chat_timeout(), Duration::from_secs(180));
    }
}
