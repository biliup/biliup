use crate::client::StatefulClient;
use futures::Future;
use reqwest::header;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::error::{Kind, Result};
use crate::uploader::bilibili::{BiliBili, ResponseData};
use base64::{Engine as _, engine::general_purpose};
use cookie::Cookie;
use md5::{Digest, Md5};
use reqwest::header::{COOKIE, ORIGIN, REFERER, USER_AGENT};

use rsa::{Pkcs1v15Encrypt, RsaPublicKey, pkcs8::DecodePublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{debug, info};
use url::Url;

// const APP_KEY: &str = "ae57252b0c09105d";
// const APPSEC: &str = "c75875c596a69eb55bd119e74b07cfe3";
// const APP_KEY: &str = "783bbb7264451d82";
// const APPSEC: &str = "2653583c8873dea268ab9386918b1d65";
// const APP_KEY: &str = "4409e2ce8ffd12b8";
// const APPSEC: &str = "59b43e04ad6965f34319062b478f83dd";
// const APP_KEY: &str = "37207f2beaebf8d7";
// const APPSEC: &str = "e988e794d4d4b6dd43bc0e89d6e90c43";
// const APP_KEY: &str = "bca7e84c2d947ac6";
// const APPSEC: &str = "60698ba2f68e01ce44738920a0ffe768";
// const APP_KEY: &str = "bb3101000e232e27";
// const APPSEC: &str = "36efcfed79309338ced0380abd824ac1";
pub(crate) enum AppKeyStore {
    BiliTV,
    Android,
    BCutAndroid,
}

impl AppKeyStore {
    pub fn app_key(&self) -> &'static str {
        match self {
            AppKeyStore::BiliTV => "4409e2ce8ffd12b8",
            AppKeyStore::Android => "783bbb7264451d82",
            AppKeyStore::BCutAndroid => "5dce947fe22167f9",
        }
    }

    pub fn appsec(&self) -> &'static str {
        match self {
            AppKeyStore::BiliTV => "59b43e04ad6965f34319062b478f83dd",
            AppKeyStore::Android => "2653583c8873dea268ab9386918b1d65",
            AppKeyStore::BCutAndroid => "5491a31c6bc11fb764a9b1f8d4acf092",
        }
    }
}

pub fn bilibili_from_cookies(file: impl AsRef<Path>, proxy: Option<&str>) -> Result<BiliBili> {
    let file = std::fs::File::options().read(true).open(file)?;
    let login_info: LoginInfo = serde_json::from_reader(std::io::BufReader::new(&file))?;
    bilibili_from_info(login_info, proxy)
}

static CREDENTIAL_FILE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>> =
    OnceLock::new();

fn replace_credential_file(temporary_path: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        std::fs::rename(temporary_path, destination)
    }
    #[cfg(windows)]
    {
        if !destination.exists() {
            return std::fs::rename(temporary_path, destination);
        }
        let parent = destination.parent().unwrap_or_else(|| Path::new("."));
        let backup = parent.join(format!(
            ".biliup-replace-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::rename(destination, &backup)?;
        if let Err(error) = std::fs::rename(temporary_path, destination) {
            let _ = std::fs::rename(&backup, destination);
            return Err(error);
        }
        std::fs::remove_file(backup)
    }
}

/// Resolve a credential path to a stable, absolute lock key.
///
/// Existing paths (including symlinks) are canonicalized. For a file that has
/// not been created yet, the nearest existing parent is canonicalized and the
/// remaining normal components are appended.
pub fn normalize_credential_path(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    let path = path.as_ref();
    if path.exists() {
        return path.canonicalize();
    }

    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut existing = absolute.as_path();
    let mut suffix = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "credential path has no existing parent",
            ));
        };
        suffix.push(name.to_os_string());
        existing = existing.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "credential path has no existing parent",
            )
        })?;
    }

    let mut normalized = existing.canonicalize()?;
    for component in suffix.into_iter().rev() {
        let component_path = Path::new(&component);
        if !matches!(
            component_path.components().next(),
            Some(Component::Normal(_))
        ) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "credential path contains an invalid component",
            ));
        }
        normalized.push(component);
    }
    Ok(normalized)
}

/// Serialize credential reads, refreshes, writes, registration and deletion
/// inside the current process using the normalized physical path.
pub async fn lock_credential_file(path: impl AsRef<Path>) -> std::io::Result<OwnedMutexGuard<()>> {
    let key = normalize_credential_path(path)?;
    let lock = {
        let locks = CREDENTIAL_FILE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut locks = locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks
            .entry(key)
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    };
    Ok(lock.lock_owned().await)
}

fn write_login_info_unlocked(path: &Path, login_info: &LoginInfo) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("credentials");
    let mut temporary_path;
    let mut temporary_file;
    loop {
        temporary_path = parent.join(format!(
            ".{file_name}.biliup-write-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temporary_path) {
            Ok(file) => {
                temporary_file = file;
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }

    let write_result = (|| -> Result<()> {
        serde_json::to_writer_pretty(&mut temporary_file, login_info)?;
        temporary_file.write_all(b"\n")?;
        temporary_file.sync_all()?;
        replace_credential_file(&temporary_path, path)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temporary_path);
    }
    write_result
}

/// Atomically write a credential file with owner-only permissions on Unix.
pub async fn save_login_info(path: impl AsRef<Path>, login_info: &LoginInfo) -> Result<()> {
    let path = normalize_credential_path(path)?;
    let _guard = lock_credential_file(&path).await?;
    write_login_info_unlocked(&path, login_info)
}

/// Refresh one credential file while holding the same lock used by readers and
/// atomic writers.
pub async fn renew_login_info_file(path: impl AsRef<Path>, proxy: Option<&str>) -> Result<()> {
    let path = normalize_credential_path(path)?;
    let _guard = lock_credential_file(&path).await?;
    let file = std::fs::File::options().read(true).open(&path)?;
    let login_info: LoginInfo = serde_json::from_reader(std::io::BufReader::new(file))?;
    let new_info = Credential::new(proxy).renew_tokens(login_info).await?;
    write_login_info_unlocked(&path, &new_info)
}

pub fn bilibili_from_info(login_info: LoginInfo, proxy: Option<&str>) -> Result<BiliBili> {
    let client = Credential::new(proxy);
    client.set_cookie(&login_info.cookie_info)?;
    debug!("通过cookie登录");
    Ok(BiliBili {
        client: client.0.client,
        login_info,
    })
}

pub async fn login_by_cookies(file: impl AsRef<Path>, proxy: Option<&str>) -> Result<BiliBili> {
    let path = normalize_credential_path(file)?;
    let _guard = lock_credential_file(&path).await?;
    let file = std::fs::File::options().read(true).open(&path)?;
    let login_info: LoginInfo = serde_json::from_reader(std::io::BufReader::new(&file))?;

    let client: Credential = Credential::new(proxy);
    let need_refresh = client.validate_tokens(&login_info).await?;

    if need_refresh {
        let new_info = client.renew_tokens(login_info).await?;
        drop(file);
        write_login_info_unlocked(&path, &new_info)?;
        bilibili_from_info(new_info, proxy)
    } else {
        debug!("无需更新cookie");
        bilibili_from_info(login_info, proxy)
    }
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum ResponseValue {
    Login(LoginInfo),
    OAuth(OAuthInfo),
    Value(serde_json::Value),
}

#[derive(Deserialize, Serialize, Clone)]
pub struct LoginInfo {
    pub cookie_info: serde_json::Value,
    // message: String,
    pub sso: Vec<String>,
    // status: u8,
    pub token_info: TokenInfo,
    // url: String,
    pub platform: Option<String>,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct TokenInfo {
    pub access_token: String,
    expires_in: u32,
    pub mid: u64,
    refresh_token: String,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct OAuthInfo {
    pub mid: u64,
    pub access_token: String,
    pub expires_in: u32,
    pub refresh: bool,
}

impl std::fmt::Debug for ResponseValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Login(info) => f.debug_tuple("Login").field(info).finish(),
            Self::OAuth(info) => f.debug_tuple("OAuth").field(info).finish(),
            Self::Value(_) => f.debug_tuple("Value").field(&"[redacted]").finish(),
        }
    }
}

impl std::fmt::Debug for LoginInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginInfo")
            .field("cookie_info", &"[redacted]")
            .field("sso", &"[redacted]")
            .field("token_info", &self.token_info)
            .field("platform", &self.platform)
            .finish()
    }
}

impl std::fmt::Debug for TokenInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenInfo")
            .field("access_token", &"[redacted]")
            .field("expires_in", &self.expires_in)
            .field("mid", &self.mid)
            .field("refresh_token", &"[redacted]")
            .finish()
    }
}

impl std::fmt::Debug for OAuthInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthInfo")
            .field("mid", &self.mid)
            .field("access_token", &"[redacted]")
            .field("expires_in", &self.expires_in)
            .field("refresh", &self.refresh)
            .finish()
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::{
        LoginInfo, OAuthInfo, ResponseValue, TokenInfo, bilibili_from_info, save_login_info,
    };
    use serde_json::json;

    fn login_info(token: &str) -> LoginInfo {
        LoginInfo {
            cookie_info: json!({"cookies": [{"name": "SESSDATA", "value": token}]}),
            sso: vec!["example.com".into()],
            token_info: TokenInfo {
                access_token: token.into(),
                expires_in: 3600,
                mid: 42,
                refresh_token: token.into(),
            },
            platform: Some("Android".into()),
        }
    }

    #[test]
    fn credential_debug_output_redacts_all_secret_material() {
        let mut login = login_info("cookie-secret");
        login.token_info.access_token = "access-secret".into();
        login.token_info.refresh_token = "refresh-secret".into();
        let login_debug = format!("{login:?}");
        for secret in ["cookie-secret", "access-secret", "refresh-secret"] {
            assert!(!login_debug.contains(secret));
        }
        assert!(login_debug.contains("[redacted]"));
        assert!(login_debug.contains("42"));

        let oauth = OAuthInfo {
            mid: 42,
            access_token: "oauth-secret".into(),
            expires_in: 3600,
            refresh: true,
        };
        assert!(!format!("{oauth:?}").contains("oauth-secret"));
        assert!(
            !format!("{:?}", ResponseValue::Value(json!({"token": "raw-secret"})))
                .contains("raw-secret")
        );
    }

    #[test]
    fn malformed_cookie_info_returns_an_error_without_panicking_or_leaking_values() {
        for cookies in [
            json!(null),
            json!({}),
            json!({"cookies": {}}),
            json!({"cookies": [{"value": "cookie-secret"}]}),
            json!({"cookies": [{"name": "", "value": "cookie-secret"}]}),
            json!({"cookies": [{"name": "SESSDATA", "value": 42}]}),
        ] {
            let mut login = login_info("cookie-secret");
            login.cookie_info = cookies;
            let error = bilibili_from_info(login, None).unwrap_err();
            assert!(!error.to_string().contains("cookie-secret"));
        }
    }

    #[test]
    fn valid_cookie_info_loads_every_cookie() {
        use reqwest::cookie::CookieStore;

        let credential = super::Credential::new(None);
        credential
            .set_cookie(&json!({"cookies": [
                {"name": "SESSDATA", "value": "session"},
                {"name": "bili_jct", "value": "csrf"}
            ]}))
            .unwrap();
        let header = credential
            .0
            .cookie_store
            .cookies(&url::Url::parse("https://member.bilibili.com/").unwrap())
            .unwrap();
        let header = header.to_str().unwrap();
        assert!(header.contains("SESSDATA=session"));
        assert!(header.contains("bili_jct=csrf"));
    }

    #[tokio::test]
    async fn get_key_sends_query_params_without_request_body_on_http_get() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = axum::Router::new().route(
            "/x/passport-login/web/key",
            axum::routing::get(
                |headers: axum::http::HeaderMap,
                 axum::extract::Query(params): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >,
                 body: axum::body::Bytes| async move {
                    assert!(
                        body.is_empty(),
                        "HTTP GET /web/key must not carry a request body, got {} bytes",
                        body.len()
                    );
                    assert!(
                        headers.get(axum::http::header::CONTENT_TYPE).is_none(),
                        "HTTP GET /web/key must not send Content-Type header"
                    );
                    let expected_key = super::AppKeyStore::Android.app_key();
                    let expected_sign = super::Credential::sign(
                        &format!("appkey={expected_key}"),
                        super::AppKeyStore::Android.appsec(),
                    );
                    assert_eq!(params.get("appkey").map(String::as_str), Some(expected_key));
                    assert_eq!(
                        params.get("sign").map(String::as_str),
                        Some(expected_sign.as_str())
                    );
                    axum::Json(json!({
                        "code": 0,
                        "data": {
                            "hash": "deadbeef",
                            "key": "-----BEGIN PUBLIC KEY-----\nTEST\n-----END PUBLIC KEY-----"
                        }
                    }))
                },
            ),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let cred = super::Credential::new(None);
        let (hash, key) = cred
            .get_key_at(&format!("http://{addr}/x/passport-login/web/key"))
            .await
            .unwrap();
        assert_eq!(hash, "deadbeef");
        assert!(key.contains("BEGIN PUBLIC KEY"));
        server.abort();
    }

    #[test]
    fn web_qrcode_oauth_key_rejects_missing_empty_or_nonzero_code() {
        assert!(
            super::Credential::extract_web_qrcode_oauth_key(&json!({
                "code": -400,
                "data": {"oauthKey": "still_present"}
            }))
            .is_err()
        );
        assert!(super::Credential::extract_web_qrcode_oauth_key(&json!({"code": 0})).is_err());
        assert!(
            super::Credential::extract_web_qrcode_oauth_key(&json!({
                "code": 0,
                "data": {"oauthKey": ""}
            }))
            .is_err()
        );
        assert_eq!(
            super::Credential::extract_web_qrcode_oauth_key(&json!({
                "code": 0,
                "data": {"oauthKey": "oauth_abc"}
            }))
            .unwrap(),
            "oauth_abc"
        );
    }

    #[test]
    fn malformed_cookie_refresh_preserves_the_previous_cookie_store() {
        use reqwest::cookie::CookieStore;

        let credential = super::Credential::new(None);
        credential
            .set_cookie(&json!({"cookies": [
                {"name": "SESSDATA", "value": "previous-session"}
            ]}))
            .unwrap();
        let error = credential
            .set_cookie(&json!({"cookies": [
                {"name": "SESSDATA", "value": "replacement-secret"},
                {"name": "bili_jct", "value": null}
            ]}))
            .unwrap_err();
        assert!(!error.to_string().contains("replacement-secret"));

        let origin = url::Url::parse("https://member.bilibili.com/").unwrap();
        let header = credential.0.cookie_store.cookies(&origin).unwrap();
        assert_eq!(header.to_str().unwrap(), "SESSDATA=previous-session");
    }

    #[tokio::test]
    async fn concurrent_credential_writes_remain_atomic_and_parseable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.json");
        let mut tasks = Vec::new();
        for index in 0..12 {
            let path = path.clone();
            tasks.push(tokio::spawn(async move {
                save_login_info(path, &login_info(&format!("token-{index}")))
                    .await
                    .unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }

        let saved: LoginInfo =
            serde_json::from_reader(std::fs::File::open(&path).unwrap()).unwrap();
        assert!(saved.token_info.access_token.starts_with("token-"));
        assert_eq!(
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .count(),
            1
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_save_updates_a_symlink_target_without_replacing_the_link() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.json");
        let link = dir.path().join("cookies.json");
        save_login_info(&target, &login_info("before"))
            .await
            .unwrap();
        symlink(&target, &link).unwrap();

        save_login_info(&link, &login_info("after")).await.unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let saved: LoginInfo =
            serde_json::from_reader(std::fs::File::open(target).unwrap()).unwrap();
        assert_eq!(saved.token_info.access_token, "after");
    }

    #[test]
    fn rsa_password_encryption_rejects_bad_pem_and_oversized_input_without_panicking() {
        // Test PKCS#8 public key (deterministic test fixture, non-sensitive).
        use base64::Engine as _;
        use rsa::{
            Pkcs1v15Encrypt, RsaPrivateKey,
            pkcs8::{EncodePublicKey, LineEnding},
        };

        let secret_pwd = "my-super-secret-password";
        let bad_pem_err =
            super::encrypt_login_password("hash1234", "not-a-valid-pem", secret_pwd).unwrap_err();
        assert!(bad_pem_err.to_string().contains("parse RSA public key"));
        assert!(!bad_pem_err.to_string().contains(secret_pwd));

        let mut rng = rand::thread_rng();
        let priv_key = RsaPrivateKey::new(&mut rng, 1024).unwrap();
        let pub_pem = priv_key
            .to_public_key()
            .to_public_key_pem(LineEnding::LF)
            .unwrap();

        // 1024-bit RSA PKCS#1 v1.5 max payload is 117 bytes; >300 bytes must return Err cleanly.
        let long_pwd = format!("{secret_pwd}-{}", "x".repeat(300));
        let too_long_err =
            super::encrypt_login_password("hash1234", &pub_pem, &long_pwd).unwrap_err();
        assert!(too_long_err.to_string().contains("encrypt password"));
        assert!(!too_long_err.to_string().contains(secret_pwd));

        let encoded = super::encrypt_login_password("hash1234", &pub_pem, secret_pwd).unwrap();
        let cipher = super::general_purpose::STANDARD_NO_PAD
            .decode(encoded)
            .unwrap();
        let plain = priv_key.decrypt(Pkcs1v15Encrypt, &cipher).unwrap();
        assert_eq!(plain, format!("hash1234{secret_pwd}").as_bytes());
    }
}

fn encrypt_login_password(key_hash: &str, pub_key_pem: &str, password: &str) -> Result<String> {
    let mut rng = rand::thread_rng();
    let pub_key = RsaPublicKey::from_public_key_pem(pub_key_pem)
        .map_err(|e| Kind::Custom(format!("failed to parse RSA public key: {e}")))?;
    let mut plaintext = String::with_capacity(key_hash.len() + password.len());
    plaintext.push_str(key_hash);
    plaintext.push_str(password);
    let enc_data = pub_key
        .encrypt(&mut rng, Pkcs1v15Encrypt, plaintext.as_bytes())
        .map_err(|e| Kind::Custom(format!("failed to encrypt password: {e}")))?;
    Ok(general_purpose::STANDARD_NO_PAD.encode(enc_data))
}

#[derive(Debug)]
pub struct Credential(StatefulClient);

impl Credential {
    pub fn new(proxy: Option<&str>) -> Self {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            "Referer",
            header::HeaderValue::from_static("https://www.bilibili.com/"),
        );
        Self(StatefulClient::new(headers, proxy))
    }

    pub async fn validate_tokens(&self, login_info: &LoginInfo) -> Result<bool> {
        let keypair = match login_info.platform.as_deref() {
            Some("BiliTV") => AppKeyStore::BiliTV,
            Some("Android") | None => AppKeyStore::Android,
            Some(_) => return Err("未知平台".into()),
        };

        let payload = {
            let mut payload = json!({
                "access_key": login_info.token_info.access_token,
                "actionKey": "appkey",
                "appkey": keypair.app_key(),
                "ts": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
            });

            let urlencoded = serde_urlencoded::to_string(&payload)?;
            let sign = Self::sign(&urlencoded, keypair.appsec());
            payload["sign"] = Value::from(sign);
            payload
        };

        let response: ResponseData<ResponseValue> = self
            .0
            .client
            .get("https://passport.bilibili.com/x/passport-login/oauth2/info")
            .query(&payload)
            .send()
            .await?
            .json()
            .await?;
        // if response.code != 0 {
        //     return Err(CustomError::Custom(response.to_string()));
        // }

        let response_code = response.code;
        let refresh = match response {
            ResponseData {
                data: Some(ResponseValue::OAuth(OAuthInfo { refresh, .. })),
                ..
            } => refresh,
            _ => {
                return Err(Kind::Custom(format!(
                    "credential validation failed with Bilibili code {response_code}"
                )));
            }
        };

        debug!("验证cookie");
        Ok(refresh)
    }

    pub async fn renew_tokens(&self, login_info: LoginInfo) -> Result<LoginInfo> {
        let keypair = match login_info.platform.as_deref() {
            Some("BiliTV") => AppKeyStore::BiliTV,
            Some("Android") | None => AppKeyStore::Android,
            Some(_) => return Err("未知平台".into()),
        };
        let payload = {
            let mut payload = json!({
                "access_key": login_info.token_info.access_token,
                "actionKey": "appkey",
                "appkey": keypair.app_key(),
                "refresh_token": login_info.token_info.refresh_token,
                "ts": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
            });

            let urlencoded = serde_urlencoded::to_string(&payload)?;
            let sign = Self::sign(&urlencoded, keypair.appsec());
            payload["sign"] = Value::from(sign);
            payload
        };
        let response: ResponseData<ResponseValue> = self
            .0
            .client
            .post("https://passport.bilibili.com/x/passport-login/oauth2/refresh_token")
            .form(&payload)
            .send()
            .await?
            .json()
            .await?;
        info!("更新cookie");
        let response_code = response.code;
        match response.data {
            Some(ResponseValue::Login(info)) if !info.cookie_info.is_null() => {
                self.set_cookie(&info.cookie_info)?;
                Ok(LoginInfo {
                    platform: login_info.platform,
                    ..info
                })
            }
            _ => Err(Kind::Custom(format!(
                "credential refresh failed with Bilibili code {response_code}"
            ))),
        }
    }

    pub async fn login_by_password(&self, username: &str, password: &str) -> Result<LoginInfo> {
        // The type of `payload` is `serde_json::Value`
        let (key_hash, pub_key) = self.get_key().await?;
        let encrypt_password = encrypt_login_password(&key_hash, &pub_key, password)?;
        let mut payload = json!({
            "actionKey": "appkey",
            "appkey": AppKeyStore::Android.app_key(),
            "build": 6270200,
            "captcha": "",
            "challenge": "",
            "channel": "bili",
            "device": "phone",
            "mobi_app": "android",
            "password": encrypt_password,
            "permission": "ALL",
            "platform": "android",
            "seccode": "",
            "subid": 1,
            "ts": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
            "username": username,
            "validate": "",
        });
        let urlencoded = serde_urlencoded::to_string(&payload)?;
        let sign = Self::sign(&urlencoded, AppKeyStore::Android.appsec());
        payload["sign"] = Value::from(sign);
        let response: ResponseData<ResponseValue> = self
            .0
            .client
            .post("https://passport.bilibili.com/x/passport-login/oauth2/login")
            .form(&payload)
            .send()
            .await?
            .json()
            .await?;
        info!("通过密码登录");
        let response_code = response.code;
        match response.data {
            Some(ResponseValue::Login(info)) if !info.cookie_info.is_null() => {
                self.set_cookie(&info.cookie_info)?;
                Ok(LoginInfo {
                    platform: Some("Android".to_string()),
                    ..info
                })
            }
            _ => Err(Kind::Custom(format!(
                "password login failed with Bilibili code {response_code}"
            ))),
        }
    }

    pub async fn login_by_sms(
        &self,
        code: u32,
        mut payload: serde_json::Value,
    ) -> Result<LoginInfo> {
        payload["code"] = Value::from(code);
        let urlencoded = serde_urlencoded::to_string(&payload)?;
        let sign = Self::sign(&urlencoded, AppKeyStore::Android.appsec());
        payload["sign"] = Value::from(sign);
        let res: ResponseData<ResponseValue> = self
            .0
            .client
            .post("https://passport.bilibili.com/x/passport-login/login/sms")
            .form(&payload)
            .send()
            .await?
            .json()
            .await?;
        let response_code = res.code;
        match res.data {
            Some(ResponseValue::Login(info)) => {
                self.set_cookie(&info.cookie_info)?;
                Ok(LoginInfo {
                    platform: Some("Android".to_string()),
                    ..info
                })
            }
            _ => Err(Kind::Custom(format!(
                "SMS login failed with Bilibili code {response_code}"
            ))),
        }
    }

    pub async fn send_sms(
        &self,
        phone_number: u64,
        country_code: u32,
    ) -> Result<serde_json::Value> {
        self.send_sms_with_recaptcha(phone_number, country_code, None, None, None)
            .await
    }

    pub async fn send_sms_handle_recaptcha<F, Fut>(
        &self,
        phone_number: u64,
        country_code: u32,
        recaptcha_handler: F,
    ) -> Result<serde_json::Value>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Result<(String, String)>>,
    {
        let url_string = match self
            .send_sms_with_recaptcha(phone_number, country_code, None, None, None)
            .await
        {
            Ok(res) => return Ok(res),
            Err(Kind::NeedRecaptcha(url)) => url,
            Err(e) => return Err(e),
        };

        let recaptcha = {
            Url::parse(&url_string)
                .map_err(|_| Kind::from("url parse error"))?
                .query_pairs()
                .find(|(k, _)| k == "recaptcha_token")
                .map(|(_, v)| v.to_string())
                .ok_or(Kind::from("cannot find recaptcha_token"))
        }?;

        info!("需要滑动验证码");
        let (challenge, validate) = recaptcha_handler(url_string).await?;

        self.send_sms_with_recaptcha(
            phone_number,
            country_code,
            Some(challenge.as_str()),
            Some(validate.as_str()),
            Some(recaptcha.as_ref()),
        )
        .await
    }

    pub async fn send_sms_with_recaptcha(
        &self,
        phone_number: u64,
        country_code: u32,
        challenge: Option<&str>,
        validate: Option<&str>,
        recaptcha: Option<&str>,
    ) -> Result<serde_json::Value> {
        let mut payload = json!({
            "actionKey": "appkey",
            "appkey": AppKeyStore::Android.app_key(),
            "build": 6510400,
            "buvid": &self.0.buvid,
            "channel": "bili",
            "cid": country_code,
            "device": "phone",
            "mobi_app": "android",
            "platform": "android",
            // "platform": "pc",
            "tel": phone_number,
            "ts": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
        });

        if let (Some(c), Some(v), Some(r)) = (challenge, validate, recaptcha) {
            payload["gee_challenge"] = Value::from(c);
            payload["gee_seccode"] = Value::from(format!("{v}|jordan"));
            payload["gee_validate"] = Value::from(v);
            payload["recaptcha_token"] = Value::from(r);
        }

        let urlencoded = serde_urlencoded::to_string(&payload)?;
        let sign = Self::sign(&urlencoded, AppKeyStore::Android.appsec());
        let urlencoded = format!("{}&sign={}", urlencoded, sign);
        // let mut form = payload.clone();
        // form["sign"] = Value::from(sign);
        let res: ResponseData<ResponseValue> = self
            .0
            .client
            .post("https://passport.bilibili.com/x/passport-login/sms/send")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(urlencoded)
            .send()
            .await?
            .json()
            .await?;
        // println!("{}", res);
        let response_code = res.code;
        match res.data {
            Some(ResponseValue::Value(mut data))
                if !data["captcha_key"]
                    .as_str()
                    .ok_or("send sms error")?
                    .is_empty() =>
            {
                payload["captcha_key"] = data["captcha_key"].take();
                Ok(payload)
            }
            Some(ResponseValue::Value(data))
                if !data["recaptcha_url"].as_str().unwrap_or("").is_empty() =>
            {
                let url = data["recaptcha_url"].as_str().unwrap().to_string();
                Err(Kind::NeedRecaptcha(url))
            }
            _ => Err(Kind::Custom(format!(
                "SMS request failed with Bilibili code {response_code}"
            ))),
        }
    }

    pub async fn login_by_qrcode(&self, value: Value) -> Result<LoginInfo> {
        const QRCODE_POLL_TOTAL_TIMEOUT: Duration = Duration::from_secs(300);
        self.login_by_qrcode_with_endpoint(
            value,
            "https://passport.bilibili.com/x/passport-tv-login/qrcode/poll",
            QRCODE_POLL_TOTAL_TIMEOUT,
        )
        .await
    }

    async fn login_by_qrcode_with_endpoint(
        &self,
        value: Value,
        poll_url: &str,
        total_timeout: Duration,
    ) -> Result<LoginInfo> {
        let auth_code = value["data"]["auth_code"].clone();
        tokio::time::timeout(total_timeout, async {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let mut form = json!({
                    "appkey": AppKeyStore::BiliTV.app_key(),
                    "auth_code": auth_code,
                    "local_id": "0",
                    "ts": ts,
                });
                let urlencoded = serde_urlencoded::to_string(&form)?;
                let sign = Self::sign(&urlencoded, AppKeyStore::BiliTV.appsec());
                form["sign"] = Value::from(sign);

                let raw = self
                    .0
                    .client
                    .post(poll_url)
                    .form(&form)
                    .send()
                    .await?
                    .error_for_status()?;
                let full = raw.bytes().await?;

                let res: ResponseData<ResponseValue> =
                    serde_json::from_slice(&full).map_err(|_| {
                        Kind::Custom(format!(
                            "error decoding credential API response body ({} bytes)",
                            full.len()
                        ))
                    })?;
                match res {
                    ResponseData {
                        code: 0,
                        data: Some(ResponseValue::Login(info)),
                        ..
                    } => {
                        self.set_cookie(&info.cookie_info)?;
                        break Ok(LoginInfo {
                            platform: Some("BiliTV".to_string()),
                            ..info
                        });
                    }
                    ResponseData {
                        code: 86039 | 86090,
                        ..
                    } => {
                        // 二维码尚未扫码确认，继续轮询直至总超时上限
                    }
                    _ => {
                        break Err(Kind::Custom(format!("{res:#?}")));
                    }
                }
            }
        })
        .await
        .map_err(|_| {
            Kind::Custom(format!(
                "QR code login timed out after {}s waiting for confirmation",
                total_timeout.as_secs()
            ))
        })?
    }

    /// 获取 Web 端 buvid3 和 buvid4
    pub async fn get_web_buvid(&self) -> Result<(String, String)> {
        let res: ResponseData<Value> = self
            .0
            .client
            .get("https://api.bilibili.com/x/frontend/finger/spi")
            .send()
            .await?
            .json()
            .await?;
        match res.data {
            Some(value) => {
                let buvid3 = value["b_3"].as_str().ok_or("cannot find b_3")?.to_owned();
                let buvid4 = value["b_4"].as_str().ok_or("cannot find b_4")?.to_owned();
                Ok((buvid3, buvid4))
            }
            None => Err(Kind::Custom(format!("cannot find buvid: {:#?}", res))),
        }
    }

    pub async fn get_qrcode(&self) -> Result<Value> {
        let mut form = json!({
            "appkey": AppKeyStore::BiliTV.app_key(),
            "local_id": "0",
            "ts": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
        });
        let urlencoded = serde_urlencoded::to_string(&form)?;
        let sign = Self::sign(&urlencoded, AppKeyStore::BiliTV.appsec());
        form["sign"] = Value::from(sign);
        Ok(self
            .0
            .client
            .post("https://passport.bilibili.com/x/passport-tv-login/qrcode/auth_code")
            .form(&form)
            .send()
            .await?
            .json()
            .await?)
    }

    pub async fn get_key(&self) -> Result<(String, String)> {
        self.get_key_at("https://passport.bilibili.com/x/passport-login/web/key")
            .await
    }

    async fn get_key_at(&self, url: &str) -> Result<(String, String)> {
        let appkey = AppKeyStore::Android.app_key();
        let sign = Credential::sign(&format!("appkey={appkey}"), AppKeyStore::Android.appsec());
        let response: Value = self
            .0
            .client
            .get(url)
            .query(&[("appkey", appkey), ("sign", sign.as_str())])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if response
            .get("code")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0)
        {
            return Err(Kind::Custom(response.to_string()));
        }
        let response = response
            .get("data")
            .ok_or_else(|| Kind::Custom(response.to_string()))?;
        let hash = response
            .get("hash")
            .and_then(Value::as_str)
            .ok_or_else(|| Kind::Custom(response.to_string()))?;
        let key = response
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(|| Kind::Custom(response.to_string()))?;
        Ok((hash.to_string(), key.to_string()))
    }

    fn extract_web_qrcode_oauth_key(qrcode: &Value) -> Result<&str> {
        if qrcode
            .get("code")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0)
        {
            return Err(Kind::Custom(format!(
                "getLoginUrl returned error response: {qrcode}"
            )));
        }
        qrcode["data"]["oauthKey"]
            .as_str()
            .filter(|key| !key.is_empty())
            .ok_or_else(|| {
                Kind::Custom(format!(
                    "missing oauthKey in getLoginUrl response: {qrcode}"
                ))
            })
    }

    pub async fn login_by_web_qrcode(
        &self,
        sess_data: &str,
        dede_user_id: &str,
    ) -> Result<LoginInfo> {
        info!("login_by_web_qrcode");
        let qrcode: Value = self.0.client
            .get("https://passport.bilibili.com/qrcode/getLoginUrl")
            .header(USER_AGENT, "Mozilla/5.0 (X11; Linux x86_64; rv:38.0) Gecko/20100101 Firefox/38.0 Iceweasel/38.2.1 BiliApp")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let oauth_key = Self::extract_web_qrcode_oauth_key(&qrcode)?;
        let cookies = format!("SESSDATA={sess_data}; DedeUserID={dede_user_id}");
        self.0.client
            .post("https://passport.bilibili.com/qrcode/login/confirm")
            .header(USER_AGENT, "Mozilla/5.0 (X11; Linux x86_64; rv:38.0) Gecko/20100101 Firefox/38.0 Iceweasel/38.2.1 BiliApp")
            .header(COOKIE, cookies)
            .header(REFERER, "https://passport.bilibili.com/mobile/h5-confirm.html")
            .header(ORIGIN, "https://passport.bilibili.com")
            .form(&[("oauthKey", oauth_key)])
            .send()
            .await?.error_for_status()?;
        self.0.client
            .post("https://passport.bilibili.com/qrcode/getLoginInfo")
            .header(USER_AGENT, "Mozilla/5.0 (X11; Linux x86_64; rv:38.0) Gecko/20100101 Firefox/38.0 Iceweasel/38.2.1 BiliApp")
            .form(&[("oauthKey", oauth_key)])
            .send()
            .await?.error_for_status()?;
        let sess_data = self.get_cookie("SESSDATA")?;
        let bili_jct = self.get_cookie("bili_jct")?;
        self.login_by_web_cookies(&sess_data, &bili_jct).await
    }

    pub async fn login_by_web_cookies(&self, sess_data: &str, bili_jct: &str) -> Result<LoginInfo> {
        info!("获取二维码");
        let qrcode = self.get_qrcode().await?;
        let auth_code = qrcode["data"]["auth_code"]
            .as_str()
            .ok_or("Cannot get auth_code")?;
        self.web_confirm_qrcode(auth_code, sess_data, bili_jct)
            .await?;
        self.login_by_qrcode(qrcode).await
    }

    async fn web_confirm_qrcode(
        &self,
        auth_code: &str,
        sess_data: &str,
        bili_jct: &str,
    ) -> Result<()> {
        let form = json!({
            "auth_code": auth_code,
            "csrf": bili_jct,
            "scanning_type": 3,
        });
        let cookies = format!("SESSDATA={}; bili_jct={}", sess_data, bili_jct);
        info!("自动确认二维码");
        let response = self.0.client
            .post("https://passport.bilibili.com/x/passport-tv-login/h5/qrcode/confirm")
            .header("Cookie", cookies)
            // .header("native_api_from", "h5")
            .header(USER_AGENT, "Mozilla/5.0 (X11; Linux x86_64; rv:38.0) Gecko/20100101 Firefox/38.0 Iceweasel/38.2.1 BiliApp")
            .form(&form)
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(Kind::Custom(format!(
                "Web QR confirmation failed with HTTP {}",
                response.status()
            )));
        }
        let res: ResponseData = response.json().await?;
        if res.code != 0 {
            return Err(Kind::Custom(format!(
                "Web QR confirmation failed with Bilibili code {}",
                res.code
            )));
        }
        Ok(())
    }

    pub fn sign(param: &str, app_sec: &str) -> String {
        let mut hasher = Md5::new();
        // process input message
        hasher.update(format!("{}{}", param, app_sec));
        // acquire hash digest in the form of GenericArray,
        // which in this case is equivalent to [u8; 16]
        format!("{:x}", hasher.finalize())
    }

    fn set_cookie(&self, cookie_info: &serde_json::Value) -> Result<()> {
        let cookies = cookie_info["cookies"]
            .as_array()
            .ok_or_else(|| Kind::Custom("credential cookies must be an array".into()))?;
        let mut store = self
            .0
            .cookie_store
            .lock()
            .map_err(|_| Kind::Custom("credential cookie store is unavailable".into()))?;
        let mut updated = store.clone();
        let origin = Url::parse("https://bilibili.com/").expect("static cookie origin");
        for (index, cookie) in cookies.iter().enumerate() {
            let name = cookie["name"]
                .as_str()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| Kind::Custom(format!("credential cookie {index} has no name")))?;
            let value = cookie["value"].as_str().ok_or_else(|| {
                Kind::Custom(format!("credential cookie {index} has no string value"))
            })?;
            let cookie = Cookie::build((name, value)).domain("bilibili.com").into();

            updated
                .insert_raw(&cookie, &origin)
                .map_err(|_| Kind::Custom(format!("credential cookie {index} is invalid")))?;
        }
        *store = updated;
        Ok(())
    }

    fn get_cookie(&self, name: &str) -> Result<String> {
        let store = self.0.cookie_store.lock().unwrap();
        for item in store.iter_any() {
            if item.name() == name {
                return Ok(item.value().to_string());
            }
        }
        Err(Kind::Custom(format!("{name} not exist")))
    }
}

impl Default for Credential {
    fn default() -> Self {
        Self::new(None)
    }
}

#[cfg(test)]
mod qrcode_poll_tests {
    use super::Credential;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[tokio::test]
    async fn qrcode_login_polling_times_out_when_unconfirmed_forever() {
        let app = axum::Router::new().route(
            "/poll",
            axum::routing::post(|| async {
                axum::Json(json!({
                    "code": 86039,
                    "message": "二维码尚未确认",
                    "data": null
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let cred = Credential::new(None);
        let err = cred
            .login_by_qrcode_with_endpoint(
                json!({ "data": { "auth_code": "test-auth-code" } }),
                &format!("http://{addr}/poll"),
                Duration::from_millis(1200),
            )
            .await
            .expect_err("unconfirmed QR code polling must time out");
        assert!(
            err.to_string().contains("QR code login timed out"),
            "unexpected error: {err}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn qrcode_login_polling_succeeds_after_pending_states() {
        let calls = Arc::new(Mutex::new(0usize));
        let calls_route = calls.clone();
        let app = axum::Router::new().route(
            "/poll",
            axum::routing::post(move || {
                let calls = calls_route.clone();
                async move {
                    let mut n = calls.lock().unwrap();
                    *n += 1;
                    if *n == 1 {
                        axum::Json(json!({ "code": 86039, "message": "未扫码", "data": null }))
                    } else if *n == 2 {
                        axum::Json(
                            json!({ "code": 86090, "message": "已扫码未确认", "data": null }),
                        )
                    } else {
                        axum::Json(json!({
                            "code": 0,
                            "message": "0",
                            "data": {
                                "cookie_info": {
                                    "cookies": [
                                        { "name": "SESSDATA", "value": "sess_ok" },
                                        { "name": "bili_jct", "value": "csrf_ok" }
                                    ]
                                },
                                "sso": [],
                                "token_info": {
                                    "access_token": "tok_ok",
                                    "expires_in": 2592000,
                                    "mid": 12345,
                                    "refresh_token": "ref_ok"
                                }
                            }
                        }))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let cred = Credential::new(None);
        let info = cred
            .login_by_qrcode_with_endpoint(
                json!({ "data": { "auth_code": "test-auth-code" } }),
                &format!("http://{addr}/poll"),
                Duration::from_secs(10),
            )
            .await
            .expect("QR code login should succeed on 3rd poll");
        assert_eq!(info.token_info.access_token, "tok_ok");
        assert_eq!(cred.get_cookie("SESSDATA").unwrap(), "sess_ok");
        assert_eq!(*calls.lock().unwrap(), 3);
        server.abort();
    }
}
