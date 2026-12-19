use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::permissions::Role;
use axum_login::{AuthUser, AuthnBackend, UserId};
use password_auth::{generate_hash, verify_password};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr};
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};
use tokio::task;

pub const SETUP_TOKEN_ENV: &str = "BILIUP_SETUP_TOKEN";

const MAX_CONCURRENT_PASSWORD_TASKS: usize = 4;
pub const MAX_CONCURRENT_LOGIN_REQUESTS: usize = 16;
static PASSWORD_TASKS: OnceLock<Arc<Semaphore>> = OnceLock::new();

pub const MIN_PASSWORD_BYTES: usize = 8;
pub const MAX_PASSWORD_BYTES: usize = 1024;
pub const MAX_USERNAME_CHARS: usize = 32;

/// 同一 `(客户端 IP, 用户名)` 连续失败这么多次后锁定 [`LOGIN_LOCK`]。
const MAX_LOGIN_FAILURES: u32 = 5;
/// 同一客户端 IP 跨用户名累计失败这么多次后锁定 [`LOGIN_LOCK`]，防止单 IP 横向喷洒口令。
const MAX_IP_LOGIN_FAILURES: u32 = 20;
const LOGIN_LOCK: Duration = Duration::from_secs(30);
const LOGIN_FAILURE_WINDOW: Duration = Duration::from_secs(300);
/// 限流表只在内存里；带严格 LRU 上界，任意数量外部 IP 也不能无界增长内存。
const MAX_TRACKED_USERNAMES: usize = 4096;
const MAX_TRACKED_IPS: usize = 4096;

async fn acquire_password_task_permit() -> OwnedSemaphorePermit {
    PASSWORD_TASKS
        .get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_PASSWORD_TASKS)))
        .clone()
        .acquire_owned()
        .await
        .expect("the password-task semaphore is never closed")
}

/// Argon2 很慢，放到阻塞线程池里算，并受全局 4 路信号量约束。
pub async fn hash_password(password: String) -> Result<String, task::JoinError> {
    let permit = acquire_password_task_permit().await;
    task::spawn_blocking(move || {
        let _permit = permit;
        generate_hash(password)
    })
    .await
}

async fn password_matches(password: String, hash: String) -> Result<bool, task::JoinError> {
    let permit = acquire_password_task_permit().await;
    task::spawn_blocking(move || {
        let _permit = permit;
        verify_password(password, &hash).is_ok()
    })
    .await
}

/// 用户不存在时也跑一次同等代价的校验，免得靠响应时间枚举用户名。
fn dummy_hash() -> String {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY
        .get_or_init(|| generate_hash("biliup-timing-equalizer"))
        .clone()
}

pub fn validate_username(username: &str) -> Result<(), &'static str> {
    if username.is_empty()
        || username.trim() != username
        || username.chars().count() > MAX_USERNAME_CHARS
        || username.chars().any(char::is_control)
    {
        return Err("用户名须为 1 至 32 个字符，且首尾不能有空白");
    }
    Ok(())
}

pub fn validate_new_password(password: &str) -> Result<(), &'static str> {
    if password.len() < MIN_PASSWORD_BYTES || password.len() > MAX_PASSWORD_BYTES {
        return Err("密码须为 8 至 1024 字节");
    }
    Ok(())
}

#[derive(FromRow)]
struct UserRow {
    id: i64,
    username: String,
    password_hash: String,
    role: String,
    disabled: bool,
    session_version: i64,
    created_at: i64,
    last_login_at: Option<i64>,
}

const USER_COLUMNS: &str =
    "id, username, password_hash, role, disabled, session_version, created_at, last_login_at";

/// Web 用户（`web_users` 表）。
#[derive(Clone, Serialize, Deserialize)]
pub struct User {
    pub id: i64,
    pub username: String,
    password_hash: String,
    pub role: Role,
    pub disabled: bool,
    session_version: i64,
    pub created_at: i64,
    pub last_login_at: Option<i64>,
    #[serde(skip)]
    auth_hash: Vec<u8>,
}

impl TryFrom<UserRow> for User {
    type Error = sqlx::Error;

    fn try_from(row: UserRow) -> Result<Self, Self::Error> {
        let role = Role::from_str(&row.role)
            .map_err(|_| sqlx::Error::Decode(format!("unknown role {:?}", row.role).into()))?;
        let auth_hash = session_auth_hash(&row.password_hash, row.session_version);
        Ok(User {
            id: row.id,
            username: row.username,
            password_hash: row.password_hash,
            role,
            disabled: row.disabled,
            session_version: row.session_version,
            created_at: row.created_at,
            last_login_at: row.last_login_at,
            auth_hash,
        })
    }
}

/// 会话校验值：密码哈希 ‖ 会话版本。改密、重置、强制下线都会让它变化，从而让旧会话失效。
///
/// 版本为 0 时只用密码哈希 —— 与迁移 6 之前的单管理员一致，升级后已登录的浏览器不掉线。
fn session_auth_hash(password_hash: &str, session_version: i64) -> Vec<u8> {
    if session_version == 0 {
        password_hash.as_bytes().to_vec()
    } else {
        format!("{password_hash}:{session_version}").into_bytes()
    }
}

// 手动实现 Debug，避免把密码哈希打进日志
impl std::fmt::Debug for User {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("User")
            .field("id", &self.id)
            .field("username", &self.username)
            .field("role", &self.role)
            .field("disabled", &self.disabled)
            .field("password", &"[redacted]")
            .finish()
    }
}

impl AuthUser for User {
    type Id = i64;

    fn id(&self) -> Self::Id {
        self.id
    }

    fn session_auth_hash(&self) -> &[u8] {
        &self.auth_hash
    }
}

/// 接口里返回给前端的用户信息（不含哈希）。
#[derive(Debug, Clone, Serialize)]
pub struct UserSummary {
    pub id: i64,
    pub username: String,
    pub role: Role,
    pub disabled: bool,
    pub created_at: i64,
    pub last_login_at: Option<i64>,
}

impl From<&User> for UserSummary {
    fn from(user: &User) -> Self {
        UserSummary {
            id: user.id,
            username: user.username.clone(),
            role: user.role,
            disabled: user.disabled,
            created_at: user.created_at,
            last_login_at: user.last_login_at,
        }
    }
}

// 认证凭据结构，用于从表单中提取认证字段
#[derive(Clone, Deserialize)]
pub struct Credentials {
    pub username: String,
    pub password: String,
    /// 登录后跳转的URL（可选）
    pub next: Option<String>,
}

// 手动实现Debug trait以避免意外记录密码
impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("next", &self.next)
            .field("username", &self.username)
            .field("password", &"[redacted]")
            .finish()
    }
}

/// 首次管理员注册请求体（`POST /v1/users/register`）。
#[derive(Clone, Deserialize)]
pub struct RegisterCredentials {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub setup_token: Option<String>,
}

impl std::fmt::Debug for RegisterCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisterCredentials")
            .field("username", &self.username)
            .field("password", &"[redacted]")
            .field("setup_token", &"[redacted]")
            .finish()
    }
}

fn random_32_bytes() -> [u8; 32] {
    let mut bytes = [0u8; 32];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        bytes = rand::random::<[u8; 32]>();
    }
    bytes
}

fn generate_random_setup_token() -> String {
    let bytes = random_32_bytes();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

struct ActiveSetupToken {
    /// 启动阶段用于 `tracing::warn!` 输出或测试断言；一旦首次注册完成整个结构被置为 `None`。
    token: String,
    /// 使用每实例随机密钥 + `ring::hmac::verify` 做常量时间比对，既不泄露令牌内容也不泄露长度。
    verify_key: hmac::Key,
    expected_tag: hmac::Tag,
}

impl ActiveSetupToken {
    fn new(token: String) -> Self {
        let key_bytes = random_32_bytes();
        let verify_key = hmac::Key::new(hmac::HMAC_SHA256, &key_bytes);
        let expected_tag = hmac::sign(&verify_key, token.as_bytes());
        Self {
            token,
            verify_key,
            expected_tag,
        }
    }

    fn matches_constant_time(&self, provided: &str) -> bool {
        hmac::verify(
            &self.verify_key,
            provided.as_bytes(),
            self.expected_tag.as_ref(),
        )
        .is_ok()
    }
}

struct SetupTokenInner {
    /// 尚未被首次注册消费前保留在内存中；管理员初始化完成后立即清空。
    active: Option<ActiveSetupToken>,
    /// 是否由非空环境变量 `BILIUP_SETUP_TOKEN` 显式指定。
    explicit: bool,
}

struct SetupTokenState {
    inner: Mutex<SetupTokenInner>,
}

impl SetupTokenState {
    fn from_configured_env(configured: Option<&str>) -> Self {
        let configured = configured.map(str::trim).filter(|value| !value.is_empty());
        let (token, explicit) = match configured {
            Some(token) => (token.to_owned(), true),
            None => (generate_random_setup_token(), false),
        };
        Self {
            inner: Mutex::new(SetupTokenInner {
                active: Some(ActiveSetupToken::new(token)),
                explicit,
            }),
        }
    }

    fn is_explicit(&self) -> bool {
        self.inner.lock().unwrap().explicit
    }

    fn verify(&self, provided: Option<&str>) -> bool {
        let Some(provided) = provided.map(str::trim).filter(|value| !value.is_empty()) else {
            return false;
        };
        let guard = self.inner.lock().unwrap();
        let Some(active) = guard.active.as_ref() else {
            return false;
        };
        active.matches_constant_time(provided)
    }

    fn consume(&self) {
        self.inner.lock().unwrap().active = None;
    }
}

#[derive(Clone)]
struct Attempts {
    failures: u32,
    last_failure: Option<Instant>,
    locked_until: Option<Instant>,
}

impl Default for Attempts {
    fn default() -> Self {
        Self {
            failures: 0,
            last_failure: None,
            locked_until: None,
        }
    }
}

impl Attempts {
    fn is_expired(&self, now: Instant) -> bool {
        match self.locked_until {
            Some(until) => until <= now,
            None => self
                .last_failure
                .is_none_or(|last| now.saturating_duration_since(last) > LOGIN_FAILURE_WINDOW),
        }
    }
}

/// 固定容量的 LRU 表：先淘汰已过期的记录，仍满时淘汰最久未触碰的记录，保证内存严格有界。
struct BoundedLru<K, V> {
    capacity: usize,
    next_seq: u64,
    entries: HashMap<K, (V, u64)>,
    order: BTreeMap<u64, K>,
}

impl<K: Clone + Eq + std::hash::Hash, V> BoundedLru<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            next_seq: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn touch_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        if !self.entries.contains_key(key) {
            return None;
        }
        let seq = self.touch_seq();
        let entry = self.entries.get_mut(key).expect("checked above");
        let old_seq = std::mem::replace(&mut entry.1, seq);
        self.order.remove(&old_seq);
        self.order.insert(seq, key.clone());
        Some(&mut entry.0)
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        let (value, seq) = self.entries.remove(key)?;
        self.order.remove(&seq);
        Some(value)
    }

    fn get_or_insert_default(&mut self, key: K, is_expired: impl Fn(&V) -> bool) -> &mut V
    where
        V: Default,
    {
        if self.entries.contains_key(&key) {
            return self.get_mut(&key).expect("checked above");
        }
        if self.entries.len() >= self.capacity {
            let expired_seqs: Vec<u64> = self
                .entries
                .iter()
                .filter_map(|(_, (v, seq))| is_expired(v).then_some(*seq))
                .collect();
            for seq in expired_seqs {
                if let Some(old_key) = self.order.remove(&seq) {
                    self.entries.remove(&old_key);
                }
            }
            while self.entries.len() >= self.capacity {
                let Some((_, oldest_key)) = self.order.pop_first() else {
                    break;
                };
                self.entries.remove(&oldest_key);
            }
        }
        let seq = self.touch_seq();
        self.order.insert(seq, key.clone());
        &mut self
            .entries
            .entry(key)
            .or_insert_with(|| (V::default(), seq))
            .0
    }
}

struct LoginLimiterInner {
    by_ip_user: BoundedLru<(IpAddr, String), Attempts>,
    by_ip: BoundedLru<IpAddr, Attempts>,
}

/// 按 `(客户端 IP, 用户名)` 与单 IP 聚合双维度登录限流：
/// - 同一 IP 对同一用户名连续失败 5 次锁 30 秒（外部 IP 无法锁死合法管理员自己的 IP）；
/// - 同一 IP 跨用户名累计失败 20 次锁 30 秒（拦截单 IP 横向口令喷洒）；
/// - 两张表均采用有界 LRU，任意海量随机 IP 或用户名也不会无界撑大内存。
struct LoginLimiter {
    inner: Mutex<LoginLimiterInner>,
}

impl Default for LoginLimiter {
    fn default() -> Self {
        Self {
            inner: Mutex::new(LoginLimiterInner {
                by_ip_user: BoundedLru::new(MAX_TRACKED_USERNAMES),
                by_ip: BoundedLru::new(MAX_TRACKED_IPS),
            }),
        }
    }
}

impl LoginLimiter {
    fn canonical_ip(client_ip: Option<IpAddr>) -> IpAddr {
        client_ip
            .map(|ip| ip.to_canonical())
            .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
    }

    fn key(client_ip: Option<IpAddr>, username: &str) -> (IpAddr, String) {
        (Self::canonical_ip(client_ip), username.to_lowercase())
    }

    #[cfg(test)]
    fn is_locked(&self, client_ip: Option<IpAddr>, username: &str, now: Instant) -> bool {
        self.retry_after(client_ip, username, now).is_some()
    }

    #[cfg(test)]
    fn record_failure(&self, client_ip: Option<IpAddr>, username: &str, now: Instant) {
        let mut guard = self.inner.lock().unwrap();
        let ip = Self::canonical_ip(client_ip);
        let key = Self::key(client_ip, username);
        Self::count(&mut guard.by_ip_user, key, MAX_LOGIN_FAILURES, now);
        Self::count(&mut guard.by_ip, ip, MAX_IP_LOGIN_FAILURES, now);
    }

    fn retry_after(
        &self,
        client_ip: Option<IpAddr>,
        username: &str,
        now: Instant,
    ) -> Option<Duration> {
        let mut guard = self.inner.lock().unwrap();
        let ip = Self::canonical_ip(client_ip);
        let key = Self::key(client_ip, username);
        let user_wait = Self::locked_remaining(&mut guard.by_ip_user, &key, now);
        let ip_wait = Self::locked_remaining(&mut guard.by_ip, &ip, now);
        match (user_wait, ip_wait) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// 开始一次登录尝试：锁定中返回 `Err(retry_after)`。否则先把这次尝试按失败记账再放行，
    /// 成功由 [`Self::record_success`] 清零。检查与记账在同一把锁里：还在校验密码的尝试也算数，
    /// 并发涌来的一批猜测里只有前 [`MAX_LOGIN_FAILURES`] 个能真正去校验，限流不会被并发绕过。
    fn begin_attempt(
        &self,
        client_ip: Option<IpAddr>,
        username: &str,
        now: Instant,
    ) -> Result<(), Duration> {
        let mut guard = self.inner.lock().unwrap();
        let ip = Self::canonical_ip(client_ip);
        let key = Self::key(client_ip, username);
        let user_wait = Self::locked_remaining(&mut guard.by_ip_user, &key, now);
        let ip_wait = Self::locked_remaining(&mut guard.by_ip, &ip, now);
        if let Some(wait) = user_wait.into_iter().chain(ip_wait).max() {
            return Err(wait);
        }
        Self::count(&mut guard.by_ip_user, key, MAX_LOGIN_FAILURES, now);
        Self::count(&mut guard.by_ip, ip, MAX_IP_LOGIN_FAILURES, now);
        Ok(())
    }

    fn locked_remaining<K: Clone + Eq + std::hash::Hash>(
        map: &mut BoundedLru<K, Attempts>,
        key: &K,
        now: Instant,
    ) -> Option<Duration> {
        let entry = map.get_mut(key)?;
        match entry.locked_until {
            Some(until) if until > now => Some(until.duration_since(now)),
            Some(_) => {
                *entry = Attempts::default();
                None
            }
            None => {
                if entry
                    .last_failure
                    .is_some_and(|last| now.saturating_duration_since(last) > LOGIN_FAILURE_WINDOW)
                {
                    *entry = Attempts::default();
                }
                None
            }
        }
    }

    fn count<K: Clone + Eq + std::hash::Hash>(
        map: &mut BoundedLru<K, Attempts>,
        key: K,
        threshold: u32,
        now: Instant,
    ) {
        let entry = map.get_or_insert_default(key, |item| item.is_expired(now));
        if entry.locked_until.is_none()
            && entry
                .last_failure
                .is_some_and(|last| now.saturating_duration_since(last) > LOGIN_FAILURE_WINDOW)
        {
            *entry = Attempts::default();
        }
        entry.failures = entry.failures.saturating_add(1);
        entry.last_failure = Some(now);
        if entry.failures >= threshold {
            entry.locked_until = Some(now + LOGIN_LOCK);
        }
    }

    fn record_success(&self, client_ip: Option<IpAddr>, username: &str) {
        let mut guard = self.inner.lock().unwrap();
        let ip = Self::canonical_ip(client_ip);
        let key = Self::key(client_ip, username);
        guard.by_ip_user.remove(&key);
        if let Some(ip_entry) = guard.by_ip.get_mut(&ip)
            && ip_entry.locked_until.is_none()
        {
            ip_entry.failures = ip_entry.failures.saturating_sub(1);
            if ip_entry.failures == 0 {
                guard.by_ip.remove(&ip);
            }
        }
    }
}

/// 登录认证结果（供 HTTP 登录接口区分密码错误与防爆破限流）。
#[derive(Debug)]
pub enum AuthOutcome {
    Authenticated(User),
    InvalidCredentials,
    RateLimited { retry_after: Duration },
}

/// 认证后端
#[derive(Clone)]
pub struct Backend {
    db: ConnectionPool,
    limiter: Arc<LoginLimiter>,
    login_slots: Arc<Semaphore>,
    setup_token: Arc<SetupTokenState>,
    bootstrap_lock: Arc<AsyncMutex<()>>,
}

impl std::fmt::Debug for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Backend").finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CreateUserError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("setup token is required or invalid")]
    InvalidSetupToken,
    #[error("the username is already taken or the administrator has already been initialized")]
    AlreadyExists,
    #[error("database error")]
    Database(#[source] sqlx::Error),
    #[error("password hashing task failed")]
    HashingTask(#[source] task::JoinError),
}

impl From<sqlx::Error> for CreateUserError {
    fn from(error: sqlx::Error) -> Self {
        match error {
            sqlx::Error::Database(db_err) if db_err.is_unique_violation() => {
                CreateUserError::AlreadyExists
            }
            error => CreateUserError::Database(error),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UpdateUserError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("user not found")]
    NotFound,
    #[error("the last enabled administrator cannot be removed, disabled or demoted")]
    LastAdmin,
    #[error("database error")]
    Database(#[from] sqlx::Error),
    #[error("password hashing task failed")]
    HashingTask(#[from] task::JoinError),
}

/// 认证相关的错误类型
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),

    #[error(transparent)]
    TaskJoin(#[from] task::JoinError),
}

/// `PUT /v1/web-users/{id}` 的可选改动；缺省字段保持原值。
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserChanges {
    pub role: Option<Role>,
    pub disabled: Option<bool>,
    pub password: Option<String>,
}

impl Backend {
    pub fn new(db: ConnectionPool) -> Self {
        let configured = std::env::var(SETUP_TOKEN_ENV).ok();
        Self::with_setup_token_env(db, configured.as_deref())
    }

    pub fn with_setup_token_env(db: ConnectionPool, configured_token: Option<&str>) -> Self {
        Self {
            db,
            limiter: Arc::new(LoginLimiter::default()),
            login_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_LOGIN_REQUESTS)),
            setup_token: Arc::new(SetupTokenState::from_configured_env(configured_token)),
            bootstrap_lock: Arc::new(AsyncMutex::new(())),
        }
    }

    /// 获取单次 HTTP 登录在途并发槽位；满载时立即拒绝，避免洪泛请求在 Argon2/SQLite 前堆积。
    pub fn try_acquire_login_slot(&self) -> Option<OwnedSemaphorePermit> {
        self.login_slots.clone().try_acquire_owned().ok()
    }

    pub fn pool(&self) -> &ConnectionPool {
        &self.db
    }

    /// 是否通过非空 `BILIUP_SETUP_TOKEN` 环境变量显式强制要求首次注册安装令牌。
    pub fn setup_token_explicitly_configured(&self) -> bool {
        self.setup_token.is_explicit()
    }

    #[cfg(test)]
    pub(crate) fn current_setup_token(&self) -> Option<String> {
        self.setup_token
            .inner
            .lock()
            .unwrap()
            .active
            .as_ref()
            .map(|active| active.token.clone())
    }

    /// 启动阶段（`--auth`）若尚未创建任何管理员，则在日志中输出一次性安装令牌提示；
    /// 若管理员已存在，则立即清除内存中的初始令牌。
    pub async fn announce_setup_token_if_uninitialized(&self) -> Result<(), sqlx::Error> {
        if self.exists().await? {
            self.setup_token.consume();
            return Ok(());
        }
        let (token, explicit) = {
            let guard = self.setup_token.inner.lock().unwrap();
            (
                guard.active.as_ref().map(|active| active.token.clone()),
                guard.explicit,
            )
        };
        if let Some(token) = token {
            if explicit {
                tracing::warn!(
                    "尚未创建 Web 管理员账户；首次注册须提供环境变量 {SETUP_TOKEN_ENV} 配置的一次性安装令牌 (Setup Token)"
                );
            } else {
                tracing::warn!(
                    setup_token = %token,
                    "尚未创建 Web 管理员账户；非本机环回或反向代理访问首次注册须提供一次性安装令牌 (Setup Token): {token}"
                );
            }
        }
        Ok(())
    }

    /// 是否已有任何 Web 用户（`GET /v1/users/biliup` 据此决定登录页进不进注册模式）。
    pub async fn exists(&self) -> Result<bool, sqlx::Error> {
        let exists: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM web_users)")
            .fetch_one(&self.db)
            .await?;
        Ok(exists != 0)
    }

    /// 首次注册（进程内本地调用入口）：仅在显式配置了 `BILIUP_SETUP_TOKEN` 时要求安装令牌。
    pub async fn bootstrap_admin(&self, creds: Credentials) -> Result<User, CreateUserError> {
        self.register_admin(
            RegisterCredentials {
                username: creds.username,
                password: creds.password,
                setup_token: None,
            },
            self.setup_token_explicitly_configured(),
        )
        .await
    }

    /// 首次注册：只在没有任何 Web 用户时可用，创建的是超管。
    /// 当 `require_setup_token` 为真时，必须提供与一次性 Setup Token 常量时间匹配的值，
    /// 并在管理员成功落库后原子销毁该一次性令牌。
    pub async fn register_admin(
        &self,
        creds: RegisterCredentials,
        require_setup_token: bool,
    ) -> Result<User, CreateUserError> {
        // 公开接口：已初始化时直接拒绝，不白白消耗 Argon2 的 CPU。
        if self.exists().await? {
            self.setup_token.consume();
            return Err(CreateUserError::AlreadyExists);
        }
        if require_setup_token && !self.setup_token.verify(creds.setup_token.as_deref()) {
            return Err(CreateUserError::InvalidSetupToken);
        }

        validate_username(&creds.username).map_err(CreateUserError::Invalid)?;
        validate_new_password(&creds.password).map_err(CreateUserError::Invalid)?;

        let _bootstrap_guard = self.bootstrap_lock.lock().await;
        if self.exists().await? {
            self.setup_token.consume();
            return Err(CreateUserError::AlreadyExists);
        }
        if require_setup_token && !self.setup_token.verify(creds.setup_token.as_deref()) {
            return Err(CreateUserError::InvalidSetupToken);
        }

        let permit = acquire_password_task_permit().await;
        let password = creds.password;
        let (password_hash, _permit) =
            task::spawn_blocking(move || (generate_hash(password), permit))
                .await
                .map_err(CreateUserError::HashingTask)?;
        // 条件插入是并发首次注册的最终裁决：同一时刻只有一条能插进去。
        let row: Option<UserRow> = sqlx::query_as(&format!(
            "INSERT INTO web_users (username, password_hash, role)
             SELECT ?, ?, 'admin' WHERE NOT EXISTS (SELECT 1 FROM web_users)
             RETURNING {USER_COLUMNS}"
        ))
        .bind(&creds.username)
        .bind(&password_hash)
        .fetch_optional(&self.db)
        .await?;
        self.setup_token.consume();
        row.ok_or(CreateUserError::AlreadyExists)?
            .try_into()
            .map_err(CreateUserError::Database)
    }

    pub async fn list_users(&self) -> Result<Vec<User>, sqlx::Error> {
        let rows: Vec<UserRow> =
            sqlx::query_as(&format!("SELECT {USER_COLUMNS} FROM web_users ORDER BY id"))
                .fetch_all(&self.db)
                .await?;
        rows.into_iter().map(User::try_from).collect()
    }

    pub async fn find_by_id(&self, id: i64) -> Result<Option<User>, sqlx::Error> {
        let row: Option<UserRow> = sqlx::query_as(&format!(
            "SELECT {USER_COLUMNS} FROM web_users WHERE id = ?"
        ))
        .bind(id)
        .fetch_optional(&self.db)
        .await?;
        row.map(User::try_from).transpose()
    }

    pub async fn find_by_username(&self, username: &str) -> Result<Option<User>, sqlx::Error> {
        let row: Option<UserRow> = sqlx::query_as(&format!(
            "SELECT {USER_COLUMNS} FROM web_users WHERE username = ?"
        ))
        .bind(username)
        .fetch_optional(&self.db)
        .await?;
        row.map(User::try_from).transpose()
    }

    pub async fn create_user(
        &self,
        username: &str,
        password: String,
        role: Role,
    ) -> Result<User, CreateUserError> {
        validate_username(username).map_err(CreateUserError::Invalid)?;
        validate_new_password(&password).map_err(CreateUserError::Invalid)?;
        let password_hash = hash_password(password)
            .await
            .map_err(CreateUserError::HashingTask)?;
        let row: UserRow = sqlx::query_as(&format!(
            "INSERT INTO web_users (username, password_hash, role) VALUES (?, ?, ?)
             RETURNING {USER_COLUMNS}"
        ))
        .bind(username)
        .bind(&password_hash)
        .bind(role.as_str())
        .fetch_one(&self.db)
        .await?;
        row.try_into().map_err(CreateUserError::Database)
    }

    /// 改角色 / 禁用 / 重置密码。重置密码会让该用户的所有会话失效。
    ///
    /// 「至少保留一个启用中的超管」写在同一条 UPDATE 的条件里，并发请求也绕不过去。
    pub async fn update_user(
        &self,
        id: i64,
        changes: UserChanges,
    ) -> Result<User, UpdateUserError> {
        let password_hash = match changes.password {
            Some(password) => {
                validate_new_password(&password).map_err(UpdateUserError::Invalid)?;
                Some(hash_password(password).await?)
            }
            None => None,
        };
        let result = sqlx::query(
            "UPDATE web_users SET
                role = COALESCE(?2, role),
                disabled = COALESCE(?3, disabled),
                password_hash = COALESCE(?4, password_hash),
                session_version = session_version + (?4 IS NOT NULL OR (COALESCE(?3, 0) = 1 AND disabled = 0)),
                updated_at = unixepoch()
             WHERE id = ?1
               AND (
                    (COALESCE(?2, role) = 'admin' AND COALESCE(?3, disabled) = 0)
                    OR role != 'admin' OR disabled = 1
                    OR EXISTS (SELECT 1 FROM web_users o
                               WHERE o.role = 'admin' AND o.disabled = 0 AND o.id != ?1)
               )",
        )
        .bind(id)
        .bind(changes.role.map(Role::as_str))
        .bind(changes.disabled)
        .bind(password_hash)
        .execute(&self.db)
        .await?;
        if result.rows_affected() == 0 {
            return Err(match self.find_by_id(id).await? {
                Some(_) => UpdateUserError::LastAdmin,
                None => UpdateUserError::NotFound,
            });
        }
        self.find_by_id(id).await?.ok_or(UpdateUserError::NotFound)
    }

    pub async fn delete_user(&self, id: i64) -> Result<(), UpdateUserError> {
        let result = sqlx::query(
            "DELETE FROM web_users
             WHERE id = ?1
               AND (role != 'admin' OR disabled = 1
                    OR EXISTS (SELECT 1 FROM web_users o
                               WHERE o.role = 'admin' AND o.disabled = 0 AND o.id != ?1))",
        )
        .bind(id)
        .execute(&self.db)
        .await?;
        if result.rows_affected() == 0 {
            return Err(match self.find_by_id(id).await? {
                Some(_) => UpdateUserError::LastAdmin,
                None => UpdateUserError::NotFound,
            });
        }
        Ok(())
    }

    /// 强制下线：递增会话版本，该用户所有已签发的会话在下一个请求时失效。
    pub async fn logout_everywhere(&self, id: i64) -> Result<(), UpdateUserError> {
        let result = sqlx::query(
            "UPDATE web_users SET session_version = session_version + 1, updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(id)
        .execute(&self.db)
        .await?;
        if result.rows_affected() == 0 {
            return Err(UpdateUserError::NotFound);
        }
        Ok(())
    }

    /// 用户自己改密：校验旧密码，成功后递增会话版本并返回新的用户（调用方据此重新登录当前会话）。
    pub async fn change_own_password(
        &self,
        id: i64,
        old_password: String,
        new_password: String,
    ) -> Result<Option<User>, UpdateUserError> {
        validate_new_password(&new_password).map_err(UpdateUserError::Invalid)?;
        let Some(user) = self.find_by_id(id).await? else {
            return Err(UpdateUserError::NotFound);
        };
        if old_password.len() > MAX_PASSWORD_BYTES
            || !password_matches(old_password, user.password_hash.clone()).await?
        {
            return Ok(None);
        }
        let password_hash = hash_password(new_password).await?;
        self.set_own_password_if_current(&user, &password_hash)
            .await
    }

    /// Password verification and hashing can take long enough for another request to
    /// reset credentials or revoke sessions. Only the verified account version may
    /// authorize this password change.
    async fn set_own_password_if_current(
        &self,
        verified: &User,
        password_hash: &str,
    ) -> Result<Option<User>, UpdateUserError> {
        let row: Option<UserRow> = sqlx::query_as(&format!(
            "UPDATE web_users SET password_hash = ?1,
                session_version = session_version + 1, updated_at = unixepoch()
             WHERE id = ?2 AND password_hash = ?3 AND session_version = ?4 AND disabled = 0
             RETURNING {USER_COLUMNS}"
        ))
        .bind(password_hash)
        .bind(verified.id)
        .bind(&verified.password_hash)
        .bind(verified.session_version)
        .fetch_optional(&self.db)
        .await?;
        row.map(User::try_from)
            .transpose()
            .map_err(UpdateUserError::Database)
    }

    /// CLI 用：按用户名重置密码并让该用户所有会话失效。
    pub async fn reset_password(
        &self,
        username: &str,
        password: String,
    ) -> Result<User, UpdateUserError> {
        let user = self
            .find_by_username(username)
            .await?
            .ok_or(UpdateUserError::NotFound)?;
        let changes = UserChanges {
            password: Some(password),
            ..Default::default()
        };
        self.update_user(user.id, changes).await
    }
    /// 带客户端 IP 限流与 Argon2 并发信号量保护的登录校验。
    pub async fn authenticate_from_ip(
        &self,
        creds: Credentials,
        client_ip: Option<IpAddr>,
    ) -> Result<AuthOutcome, Error> {
        let client_ip = client_ip.map(|ip| ip.to_canonical());
        if creds.username.is_empty()
            || creds.username.chars().count() > MAX_USERNAME_CHARS
            || creds.password.is_empty()
            || creds.password.len() > MAX_PASSWORD_BYTES
        {
            if let Some(retry_after) =
                self.limiter
                    .retry_after(client_ip, &creds.username, Instant::now())
            {
                return Ok(AuthOutcome::RateLimited { retry_after });
            }
            return Ok(AuthOutcome::InvalidCredentials);
        }
        if let Err(retry_after) =
            self.limiter
                .begin_attempt(client_ip, &creds.username, Instant::now())
        {
            return Ok(AuthOutcome::RateLimited { retry_after });
        }
        let user = self
            .find_by_username(&creds.username)
            .await?
            .filter(|user| !user.disabled);
        let hash = user
            .as_ref()
            .map(|user| user.password_hash.clone())
            .unwrap_or_else(dummy_hash);
        let matches = password_matches(creds.password, hash).await?;
        // 失败在 begin_attempt 里已经记过账
        let Some(user) = user.filter(|_| matches) else {
            return Ok(AuthOutcome::InvalidCredentials);
        };
        self.limiter.record_success(client_ip, &creds.username);
        sqlx::query("UPDATE web_users SET last_login_at = unixepoch() WHERE id = ?")
            .bind(user.id)
            .execute(&self.db)
            .await?;
        Ok(AuthOutcome::Authenticated(user))
    }
}

impl AuthnBackend for Backend {
    type User = User;
    type Credentials = Credentials;
    type Error = Error;

    async fn authenticate(
        &self,
        creds: Self::Credentials,
    ) -> Result<Option<Self::User>, Self::Error> {
        match self.authenticate_from_ip(creds, None).await? {
            AuthOutcome::Authenticated(user) => Ok(Some(user)),
            AuthOutcome::InvalidCredentials | AuthOutcome::RateLimited { .. } => Ok(None),
        }
    }

    /// axum-login 每个请求都会调一次：禁用、删除、改角色都即时生效。
    async fn get_user(&self, user_id: &UserId<Self>) -> Result<Option<Self::User>, Self::Error> {
        Ok(self
            .find_by_id(*user_id)
            .await?
            .filter(|user| !user.disabled))
    }
}

pub type AuthSession = axum_login::AuthSession<Backend>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::infrastructure::connection_pool::ConnectionManager;

    fn credentials(username: &str, password: &str) -> Credentials {
        Credentials {
            username: username.into(),
            password: password.into(),
            next: None,
        }
    }

    async fn backend() -> (tempfile::TempDir, Backend) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        (dir, Backend::new(pool))
    }

    /// 把一个全新库回退成迁移 6 之前的样子，并按旧版本的方式登记单管理员。
    async fn legacy_single_admin_database(password: &str) -> (tempfile::TempDir, String, i64) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 6")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DROP TABLE web_users")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO configuration (key, value) VALUES ('streamers', '{}')")
            .execute(&pool)
            .await
            .unwrap();
        let hash = hash_password(password.to_string()).await.unwrap();
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO configuration (key, value) VALUES ('biliup', ?) RETURNING id",
        )
        .bind(&hash)
        .fetch_one(&pool)
        .await
        .unwrap();
        pool.close().await;
        (dir, hash, id)
    }

    /// 老的单用户安装升级后无需任何操作：同一个 id、同一个密码、原来的会话照样有效。
    #[tokio::test]
    async fn upgrading_a_single_admin_install_keeps_login_and_sessions() {
        let (dir, legacy_hash, legacy_id) = legacy_single_admin_database("old-password").await;
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .expect("迁移 6 必须能在旧库上跑通");
        let backend = Backend::new(pool.clone());

        let users = backend.list_users().await.unwrap();
        assert_eq!(users.len(), 1);
        let admin = &users[0];
        assert_eq!(admin.id, legacy_id, "user id 不变，旧会话才能找回用户");
        assert_eq!(admin.username, "biliup");
        assert_eq!(admin.role, Role::Admin);
        assert!(!admin.disabled);
        assert_eq!(
            AuthUser::session_auth_hash(admin),
            legacy_hash.as_bytes(),
            "auth hash 与旧版本一致，已登录的浏览器不会掉线"
        );

        let logged_in = backend
            .authenticate(credentials("biliup", "old-password"))
            .await
            .unwrap()
            .expect("原密码必须还能登录");
        assert_eq!(logged_in.id, legacy_id);
        assert!(
            backend.exists().await.unwrap(),
            "升级后不能重新进入初始化流程"
        );

        let kept: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM configuration WHERE key = 'biliup'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(kept, 1, "旧行保留，回退旧版本时仍可登录");
    }

    /// 从未设置过密码的库升级后仍是空的，照常走首次注册。
    #[tokio::test]
    async fn upgrading_an_install_without_password_stays_uninitialized() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let backend = Backend::new(pool);
        assert!(!backend.exists().await.unwrap());
        assert!(backend.list_users().await.unwrap().is_empty());
        let admin = backend
            .bootstrap_admin(credentials("owner", "a-long-password"))
            .await
            .unwrap();
        assert_eq!(admin.role, Role::Admin);
    }

    #[tokio::test]
    async fn administrator_bootstrap_is_one_time_and_passwords_are_checked() {
        let (_dir, backend) = backend().await;

        assert!(matches!(
            backend
                .bootstrap_admin(credentials("biliup", "short"))
                .await,
            Err(CreateUserError::Invalid(_))
        ));
        assert!(matches!(
            backend
                .bootstrap_admin(credentials("biliup", &"x".repeat(1025)))
                .await,
            Err(CreateUserError::Invalid(_))
        ));
        assert!(matches!(
            backend
                .bootstrap_admin(credentials(" padded", "correct horse"))
                .await,
            Err(CreateUserError::Invalid(_))
        ));
        let admin = backend
            .bootstrap_admin(credentials("owner", "correct horse"))
            .await
            .unwrap();
        assert_eq!(admin.role, Role::Admin);
        assert!(matches!(
            backend
                .bootstrap_admin(credentials("second", "second password"))
                .await,
            Err(CreateUserError::AlreadyExists)
        ));
        assert!(
            backend
                .authenticate(credentials("owner", "wrong password"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            backend
                .authenticate(credentials("OWNER", "correct horse"))
                .await
                .unwrap()
                .is_some(),
            "用户名大小写不敏感"
        );
        assert!(
            backend
                .authenticate(credentials("owner", &"x".repeat(1025)))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn concurrent_bootstrap_creates_exactly_one_administrator() {
        let (_dir, backend) = backend().await;

        let mut tasks = Vec::new();
        for index in 0..4 {
            let backend = backend.clone();
            tasks.push(tokio::spawn(async move {
                backend
                    .bootstrap_admin(credentials(&format!("admin{index}"), "password-123"))
                    .await
            }));
        }

        let mut created = 0;
        let mut rejected = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => created += 1,
                Err(CreateUserError::AlreadyExists) => rejected += 1,
                Err(error) => panic!("unexpected bootstrap error: {error}"),
            }
        }
        assert_eq!(created, 1);
        assert_eq!(rejected, 3);
        assert_eq!(backend.list_users().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn usernames_are_unique_case_insensitively() {
        let (_dir, backend) = backend().await;
        backend
            .bootstrap_admin(credentials("biliup", "password-1"))
            .await
            .unwrap();
        assert!(matches!(
            backend
                .create_user("BiliUp", "password-2".into(), Role::Viewer)
                .await,
            Err(CreateUserError::AlreadyExists)
        ));
    }

    #[tokio::test]
    async fn the_last_enabled_admin_cannot_be_removed() {
        let (_dir, backend) = backend().await;
        let admin = backend
            .bootstrap_admin(credentials("biliup", "password-1"))
            .await
            .unwrap();
        let demote = UserChanges {
            role: Some(Role::Operator),
            ..Default::default()
        };
        let disable = UserChanges {
            disabled: Some(true),
            ..Default::default()
        };
        assert!(matches!(
            backend.update_user(admin.id, demote.clone()).await,
            Err(UpdateUserError::LastAdmin)
        ));
        assert!(matches!(
            backend.update_user(admin.id, disable.clone()).await,
            Err(UpdateUserError::LastAdmin)
        ));
        assert!(matches!(
            backend.delete_user(admin.id).await,
            Err(UpdateUserError::LastAdmin)
        ));

        // 一个被禁用的超管不算数
        let spare = backend
            .create_user("spare", "password-2".into(), Role::Admin)
            .await
            .unwrap();
        backend
            .update_user(spare.id, disable.clone())
            .await
            .unwrap();
        assert!(matches!(
            backend.delete_user(admin.id).await,
            Err(UpdateUserError::LastAdmin)
        ));

        let enable = UserChanges {
            disabled: Some(false),
            ..Default::default()
        };
        backend.update_user(spare.id, enable).await.unwrap();
        backend.update_user(admin.id, demote).await.unwrap();
        assert!(matches!(
            backend.update_user(spare.id, disable).await,
            Err(UpdateUserError::LastAdmin)
        ));
        assert!(matches!(
            backend.delete_user(9999).await,
            Err(UpdateUserError::NotFound)
        ));
    }

    #[tokio::test]
    async fn concurrent_demotions_leave_one_admin() {
        let (_dir, backend) = backend().await;
        let a = backend
            .bootstrap_admin(credentials("a", "password-1"))
            .await
            .unwrap();
        let b = backend
            .create_user("b", "password-2".into(), Role::Admin)
            .await
            .unwrap();
        let demote = UserChanges {
            role: Some(Role::Viewer),
            ..Default::default()
        };
        let (ra, rb) = tokio::join!(
            backend.update_user(a.id, demote.clone()),
            backend.update_user(b.id, demote)
        );
        assert_eq!(ra.is_ok() as u8 + rb.is_ok() as u8, 1);
        let admins = backend
            .list_users()
            .await
            .unwrap()
            .into_iter()
            .filter(|user| user.role == Role::Admin)
            .count();
        assert_eq!(admins, 1);
    }

    #[tokio::test]
    async fn disabled_users_cannot_log_in_or_keep_sessions() {
        let (_dir, backend) = backend().await;
        backend
            .bootstrap_admin(credentials("biliup", "password-1"))
            .await
            .unwrap();
        let viewer = backend
            .create_user("viewer", "password-2".into(), Role::Viewer)
            .await
            .unwrap();
        assert!(backend.get_user(&viewer.id).await.unwrap().is_some());
        let disable = UserChanges {
            disabled: Some(true),
            ..Default::default()
        };
        backend.update_user(viewer.id, disable).await.unwrap();
        assert!(backend.get_user(&viewer.id).await.unwrap().is_none());
        assert!(
            backend
                .authenticate(credentials("viewer", "password-2"))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn password_resets_and_forced_logout_change_the_session_hash() {
        let (_dir, backend) = backend().await;
        let admin = backend
            .bootstrap_admin(credentials("biliup", "password-1"))
            .await
            .unwrap();
        let original = admin.session_auth_hash().to_vec();
        assert_eq!(
            original,
            admin.password_hash.as_bytes(),
            "版本 0 与旧版会话兼容"
        );

        backend.logout_everywhere(admin.id).await.unwrap();
        let after_logout = backend.find_by_id(admin.id).await.unwrap().unwrap();
        assert_ne!(after_logout.session_auth_hash(), original.as_slice());

        let changed = backend
            .change_own_password(admin.id, "wrong-old".into(), "password-new".into())
            .await
            .unwrap();
        assert!(changed.is_none(), "旧密码不对不能改");
        let changed = backend
            .change_own_password(admin.id, "password-1".into(), "password-new".into())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            changed.session_auth_hash(),
            after_logout.session_auth_hash()
        );
        assert!(
            backend
                .authenticate(credentials("biliup", "password-new"))
                .await
                .unwrap()
                .is_some()
        );

        let reset = backend
            .reset_password("biliup", "password-cli".into())
            .await
            .unwrap();
        assert_ne!(reset.session_auth_hash(), changed.session_auth_hash());
        assert!(matches!(
            backend
                .reset_password("nobody", "password-cli".into())
                .await,
            Err(UpdateUserError::NotFound)
        ));
    }

    #[tokio::test]
    async fn pending_password_changes_cannot_override_resets_or_revocations() {
        let (_dir, backend) = backend().await;
        let admin = backend
            .bootstrap_admin(credentials("biliup", "password-1"))
            .await
            .unwrap();
        let viewer = backend
            .create_user("viewer", "password-2".into(), Role::Viewer)
            .await
            .unwrap();

        // This snapshot represents credentials verified before another request
        // finishes a reset, logout or disable operation.
        let reset = backend
            .reset_password("viewer", "password-reset".into())
            .await
            .unwrap();
        assert!(
            backend
                .set_own_password_if_current(&viewer, &admin.password_hash)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            backend
                .find_by_id(viewer.id)
                .await
                .unwrap()
                .unwrap()
                .password_hash,
            reset.password_hash
        );

        backend.logout_everywhere(viewer.id).await.unwrap();
        assert!(
            backend
                .set_own_password_if_current(&reset, &admin.password_hash)
                .await
                .unwrap()
                .is_none()
        );

        let before_disable = backend.find_by_id(viewer.id).await.unwrap().unwrap();
        let disabled = backend
            .update_user(
                viewer.id,
                UserChanges {
                    disabled: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_ne!(
            disabled.session_auth_hash(),
            before_disable.session_auth_hash()
        );
        assert!(
            backend
                .set_own_password_if_current(&before_disable, &admin.password_hash)
                .await
                .unwrap()
                .is_none()
        );
        let enabled = backend
            .update_user(
                viewer.id,
                UserChanges {
                    disabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_ne!(
            enabled.session_auth_hash(),
            before_disable.session_auth_hash()
        );
        assert!(
            backend
                .set_own_password_if_current(&before_disable, &admin.password_hash)
                .await
                .unwrap()
                .is_none(),
            "re-enabling an account must not restore a revoked session"
        );

        let changed = backend
            .set_own_password_if_current(&enabled, &admin.password_hash)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(changed.session_auth_hash(), enabled.session_auth_hash());
        assert!(
            backend
                .set_own_password_if_current(&enabled, &reset.password_hash)
                .await
                .unwrap()
                .is_none(),
            "two requests verified against the same password cannot both commit"
        );
    }

    #[tokio::test]
    async fn repeated_failures_lock_the_username_for_a_while() {
        let (_dir, backend) = backend().await;
        backend
            .bootstrap_admin(credentials("biliup", "password-1"))
            .await
            .unwrap();
        for _ in 0..MAX_LOGIN_FAILURES {
            assert!(
                backend
                    .authenticate(credentials("biliup", "nope-nope"))
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert!(
            backend
                .authenticate(credentials("biliup", "password-1"))
                .await
                .unwrap()
                .is_none(),
            "锁定期间正确密码也按失败处理"
        );

        // 锁到期后恢复
        let limiter = LoginLimiter::default();
        let ip: IpAddr = "203.0.113.10".parse().unwrap();
        let start = Instant::now();
        for _ in 0..MAX_LOGIN_FAILURES {
            limiter.record_failure(Some(ip), "x", start);
        }
        assert!(limiter.is_locked(Some(ip), "X", start));
        assert!(!limiter.is_locked(Some(ip), "x", start + LOGIN_LOCK + Duration::from_secs(1)));
        limiter.record_failure(Some(ip), "x", start + LOGIN_LOCK + Duration::from_secs(1));
        assert!(!limiter.is_locked(Some(ip), "x", start + LOGIN_LOCK + Duration::from_secs(1)));
    }

    #[tokio::test]
    async fn external_ip_failures_cannot_lock_out_admin_from_another_ip() {
        let (_dir, backend) = backend().await;
        backend
            .bootstrap_admin(credentials("biliup", "password-1"))
            .await
            .unwrap();

        let attacker_v4: IpAddr = "203.0.113.55".parse().unwrap();
        let attacker_mapped: IpAddr = "::ffff:203.0.113.55".parse().unwrap();
        let admin_ip: IpAddr = "198.51.100.7".parse().unwrap();

        // 外部攻击者连续猜错 5 次后自身（含 IPv4-mapped IPv6 等价表示）进入限流
        for _ in 0..MAX_LOGIN_FAILURES {
            let outcome = backend
                .authenticate_from_ip(credentials("biliup", "wrong-pass"), Some(attacker_v4))
                .await
                .unwrap();
            assert!(matches!(outcome, AuthOutcome::InvalidCredentials));
        }
        let mapped_outcome = backend
            .authenticate_from_ip(credentials("biliup", "password-1"), Some(attacker_mapped))
            .await
            .unwrap();
        assert!(
            matches!(mapped_outcome, AuthOutcome::RateLimited { .. }),
            "同一 IP 的 IPv4-mapped IPv6 形式也必须共享限流计数"
        );

        // 真实管理员从自己的 IP 登录完全不受外部错误请求干扰
        let admin_outcome = backend
            .authenticate_from_ip(credentials("biliup", "password-1"), Some(admin_ip))
            .await
            .unwrap();
        assert!(
            matches!(admin_outcome, AuthOutcome::Authenticated(user) if user.username == "biliup")
        );
    }

    #[test]
    fn single_ip_username_spray_locks_that_ip_only() {
        let limiter = LoginLimiter::default();
        let start = Instant::now();
        let spray_ip: IpAddr = "203.0.113.99".parse().unwrap();
        let clean_ip: IpAddr = "198.51.100.42".parse().unwrap();

        for i in 0..MAX_IP_LOGIN_FAILURES {
            assert!(
                limiter
                    .begin_attempt(Some(spray_ip), &format!("victim-{i}"), start)
                    .is_ok()
            );
        }
        assert!(
            limiter
                .begin_attempt(Some(spray_ip), "another-victim", start)
                .is_err(),
            "单 IP 跨用户名累计失败达阈值后必须封禁该 IP"
        );
        assert!(
            limiter
                .begin_attempt(Some(clean_ip), "another-victim", start)
                .is_ok(),
            "其它正常 IP 不受喷洒 IP 影响"
        );
    }

    /// 限流不能被并发绕过：一批同时到达的猜测都在第一次失败落账之前过了锁定检查，就会全部真的去
    /// 校验密码，「5 次锁 30 秒」形同虚设。还没出结果的尝试也要算数：同一用户名同时在途的尝试
    /// 到了上限，后来的请求（哪怕密码是对的）一律按失败处理。
    #[tokio::test]
    async fn concurrent_guesses_cannot_outrun_the_lock() {
        let (_dir, backend) = backend().await;
        backend
            .bootstrap_admin(credentials("biliup", "password-1"))
            .await
            .unwrap();
        // 占住全部 Argon2 许可：猜测都停在算哈希之前，没有一次失败来得及落账
        let mut held = Vec::new();
        for _ in 0..MAX_CONCURRENT_PASSWORD_TASKS {
            held.push(acquire_password_task_permit().await);
        }
        let guesses: Vec<_> = (0..MAX_LOGIN_FAILURES)
            .map(|index| {
                let backend = backend.clone();
                tokio::spawn(async move {
                    backend
                        .authenticate(credentials("biliup", &format!("guess-{index}")))
                        .await
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let late = tokio::spawn({
            let backend = backend.clone();
            async move {
                backend
                    .authenticate(credentials("biliup", "password-1"))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(held);
        for guess in guesses {
            assert!(guess.await.unwrap().unwrap().is_none());
        }
        assert!(
            late.await.unwrap().unwrap().is_none(),
            "上限个尝试还在途时，后来的请求不能再去校验密码"
        );
    }

    #[test]
    fn the_limiter_table_is_bounded_even_when_all_entries_are_locked() {
        let limiter = LoginLimiter::default();
        let now = Instant::now();
        for index in 0..(MAX_TRACKED_USERNAMES * 2) {
            let ip = IpAddr::V4(Ipv4Addr::from(index as u32 + 1));
            for _ in 0..MAX_LOGIN_FAILURES {
                limiter.record_failure(Some(ip), &format!("user-{index}"), now);
            }
        }
        let guard = limiter.inner.lock().unwrap();
        assert!(guard.by_ip_user.len() <= MAX_TRACKED_USERNAMES);
        assert!(guard.by_ip.len() <= MAX_TRACKED_IPS);
    }

    #[tokio::test]
    async fn setup_token_is_generated_verified_and_consumed_once() {
        let (_dir, backend) = backend().await;
        assert!(!backend.setup_token_explicitly_configured());
        let token = backend
            .current_setup_token()
            .expect("fresh backend must generate a one-time setup token");
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|ch| ch.is_ascii_hexdigit()));

        assert!(matches!(
            backend
                .register_admin(
                    RegisterCredentials {
                        username: "owner".into(),
                        password: "correct horse".into(),
                        setup_token: None,
                    },
                    true,
                )
                .await,
            Err(CreateUserError::InvalidSetupToken)
        ));
        assert!(matches!(
            backend
                .register_admin(
                    RegisterCredentials {
                        username: "owner".into(),
                        password: "correct horse".into(),
                        setup_token: Some("wrong-setup-token".into()),
                    },
                    true,
                )
                .await,
            Err(CreateUserError::InvalidSetupToken)
        ));

        // Validation failure (short password) must not burn the valid setup token.
        assert!(matches!(
            backend
                .register_admin(
                    RegisterCredentials {
                        username: "owner".into(),
                        password: "short".into(),
                        setup_token: Some(token.clone()),
                    },
                    true,
                )
                .await,
            Err(CreateUserError::Invalid(_))
        ));
        assert_eq!(
            backend.current_setup_token().as_deref(),
            Some(token.as_str())
        );

        let admin = backend
            .register_admin(
                RegisterCredentials {
                    username: "owner".into(),
                    password: "correct horse".into(),
                    setup_token: Some(format!("  {token}  ")),
                },
                true,
            )
            .await
            .unwrap();
        assert_eq!(admin.role, Role::Admin);
        assert!(
            backend.current_setup_token().is_none(),
            "setup token must be consumed immediately upon initial admin creation"
        );

        // Even if the web_users table were emptied externally, the consumed token cannot be reused.
        sqlx::query("DELETE FROM web_users")
            .execute(backend.pool())
            .await
            .unwrap();
        assert!(matches!(
            backend
                .register_admin(
                    RegisterCredentials {
                        username: "owner2".into(),
                        password: "correct horse".into(),
                        setup_token: Some(token),
                    },
                    true,
                )
                .await,
            Err(CreateUserError::InvalidSetupToken)
        ));
    }

    #[tokio::test]
    async fn explicit_env_setup_token_is_enforced_even_for_local_bootstrap() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();

        let empty_env_backend = Backend::with_setup_token_env(pool.clone(), Some("   "));
        assert!(!empty_env_backend.setup_token_explicitly_configured());

        let backend = Backend::with_setup_token_env(pool, Some("  preset-env-token\n"));
        assert!(backend.setup_token_explicitly_configured());
        assert_eq!(
            backend.current_setup_token().as_deref(),
            Some("preset-env-token")
        );

        assert!(matches!(
            backend
                .bootstrap_admin(credentials("owner", "a-long-password"))
                .await,
            Err(CreateUserError::InvalidSetupToken)
        ));

        let admin = backend
            .register_admin(
                RegisterCredentials {
                    username: "owner".into(),
                    password: "a-long-password".into(),
                    setup_token: Some("preset-env-token".into()),
                },
                true,
            )
            .await
            .unwrap();
        assert_eq!(admin.role, Role::Admin);
        assert!(backend.current_setup_token().is_none());
    }
}
