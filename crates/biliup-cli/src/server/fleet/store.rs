//! `data/fleet.sqlite3` 的读写。表结构见 `fleet_migrations/`。

use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::connection_pool::ConnectionPool;
use error_stack::ResultExt;
use iroh::SecretKey;
use rand::RngCore;
use rand::rngs::OsRng;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

use super::ticket::{SECRET_LEN, TOKEN_ID_LEN};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct NodeRow {
    pub id: i64,
    pub name: String,
    pub endpoint_id: String,
    pub labels: String,
    pub allow_hooks: bool,
    pub trust_room_settings: bool,
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
    pub last_version: Option<String>,
    pub last_summary: Option<String>,
    pub revoked_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TokenRow {
    pub id: String,
    #[serde(skip)]
    pub secret_hash: String,
    pub created_by: Option<i64>,
    pub created_at: i64,
    pub expires_at: i64,
    pub used_at: Option<i64>,
    pub used_by_node: Option<i64>,
    pub trust_room_settings: bool,
}

/// join 秘密校验的结果
#[derive(Debug, PartialEq, Eq)]
pub enum Redeem {
    /// 节点已登记，令牌已作废
    Joined(NodeRow),
    /// 令牌不存在、已用过、已过期或秘密不对
    InvalidToken,
    /// 这个公钥之前被移除过
    Revoked,
}

fn db_error(what: &'static str) -> AppError {
    AppError::Custom(format!("fleet database: {what}"))
}

pub fn hash_secret(secret: &[u8]) -> String {
    hex(&Sha256::digest(secret))
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

pub fn parse_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (index, chunk) in text.as_bytes().chunks(2).enumerate() {
        out[index] = u8::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
    }
    Some(out)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// 收紧控制面 SQLite 主文件及 `-wal` / `-shm` / `-journal` 旁路文件的访问权限（Unix `0600`，Windows 仅当前用户受保护 DACL），
/// 防止 `fleet_identity.secret_key` 在写前日志或数据库文件中被同机其他用户读取。
pub fn tighten_sqlite_files(db_path: &Path) -> AppResult<()> {
    let base = db_path.as_os_str();
    let mut targets = Vec::with_capacity(4);
    targets.push((db_path.to_path_buf(), true));
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut s = base.to_os_string();
        s.push(suffix);
        targets.push((PathBuf::from(s), false));
    }
    for (file, required) in targets {
        match tighten_single_file(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !required => {}
            Err(error) => return Err(error).change_context(db_error("tighten sqlite permissions")),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn tighten_single_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(windows)]
fn tighten_single_file(path: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, DACL_SECURITY_INFORMATION,
        GetLengthSid, GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor,
        PROTECTED_DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED, SECURITY_DESCRIPTOR,
        SetFileSecurityW, SetSecurityDescriptorControl, SetSecurityDescriptorDacl, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // 确认文件存在（对不存在的可选 -wal/-shm 返回标准的 NotFound）
    let _ = std::fs::metadata(path)?;

    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let _token = TokenGuard(token);

        let mut needed: u32 = 0;
        let _ = GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut token_buf = vec![0u64; (needed as usize).div_ceil(8)];
        if GetTokenInformation(
            token,
            TokenUser,
            token_buf.as_mut_ptr().cast(),
            (token_buf.len() * 8) as u32,
            &mut needed,
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let token_user = &*(token_buf.as_ptr().cast::<TOKEN_USER>());
        let user_sid = token_user.User.Sid;
        let sid_len = GetLengthSid(user_sid) as usize;

        let raw_acl_len = std::mem::size_of::<ACL>() + std::mem::size_of::<ACCESS_ALLOWED_ACE>()
            - std::mem::size_of::<u32>()
            + sid_len;
        let acl_len = (raw_acl_len + 3) & !3;
        let mut acl_buf = vec![0u32; acl_len / 4];
        let acl_ptr = acl_buf.as_mut_ptr().cast::<ACL>();

        if InitializeAcl(acl_ptr, acl_len as u32, ACL_REVISION) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if AddAccessAllowedAce(acl_ptr, ACL_REVISION, FILE_ALL_ACCESS, user_sid) == 0 {
            return Err(std::io::Error::last_os_error());
        }

        let mut sd: SECURITY_DESCRIPTOR = std::mem::zeroed();
        let sd_ptr = (&mut sd as *mut SECURITY_DESCRIPTOR).cast();
        if InitializeSecurityDescriptor(sd_ptr, 1) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if SetSecurityDescriptorDacl(sd_ptr, 1, acl_ptr, 0) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if SetSecurityDescriptorControl(sd_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0 {
            return Err(std::io::Error::last_os_error());
        }

        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        if SetFileSecurityW(
            wide.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            sd_ptr,
        ) == 0
        {
            let err = std::io::Error::last_os_error();
            // FAT32 / exFAT 等不支持安全描述符的文件系统降级放行
            if matches!(err.raw_os_error(), Some(1 | 50)) {
                return Ok(());
            }
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn tighten_single_file(path: &Path) -> std::io::Result<()> {
    let _ = std::fs::metadata(path)?;
    Ok(())
}

async fn tighten_pool_sqlite_files(pool: &ConnectionPool) -> AppResult<()> {
    let dbs: Vec<(i64, String, String)> = sqlx::query_as("PRAGMA database_list")
        .fetch_all(pool)
        .await
        .change_context(db_error("inspect database_list"))?;
    for (_, name, file) in dbs {
        if name == "main" && !file.is_empty() && !file.starts_with("file:") {
            tighten_sqlite_files(Path::new(&file))?;
        }
    }
    Ok(())
}

/// 控制面的 iroh 私钥；首次以控制面角色启动时生成并落库，读写前后强制收紧数据库及 WAL 旁路权限。
pub async fn identity(pool: &ConnectionPool, now: i64) -> AppResult<SecretKey> {
    tighten_pool_sqlite_files(pool).await?;
    let existing: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT secret_key FROM fleet_identity WHERE id = 1")
            .fetch_optional(pool)
            .await
            .change_context(db_error("read identity"))?;
    if let Some(bytes) = existing {
        let bytes: [u8; 32] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| db_error("identity key has the wrong length"))?;
        return Ok(SecretKey::from_bytes(&bytes));
    }
    let key = SecretKey::generate();
    sqlx::query("INSERT INTO fleet_identity (id, secret_key, created_at) VALUES (1, ?, ?)")
        .bind(key.to_bytes().to_vec())
        .bind(now)
        .execute(pool)
        .await
        .change_context(db_error("write identity"))?;
    tighten_pool_sqlite_files(pool).await?;
    Ok(key)
}

fn random_token_id() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut bytes = [0u8; TOKEN_ID_LEN];
    OsRng.fill_bytes(&mut bytes);
    bytes
        .iter()
        .map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char)
        .collect()
}

/// 生成一张一次性令牌，返回令牌行与明文秘密（只在这一次返回，库里只存摘要）。
#[cfg(test)]
pub async fn create_token(
    pool: &ConnectionPool,
    created_by: Option<i64>,
    now: i64,
    expires_at: i64,
) -> AppResult<(TokenRow, [u8; SECRET_LEN])> {
    create_join_token(pool, created_by, now, expires_at, false).await
}

pub async fn create_join_token(
    pool: &ConnectionPool,
    created_by: Option<i64>,
    now: i64,
    expires_at: i64,
    trust_room_settings: bool,
) -> AppResult<(TokenRow, [u8; SECRET_LEN])> {
    let mut secret = [0u8; SECRET_LEN];
    OsRng.fill_bytes(&mut secret);
    let secret_hash = hash_secret(&secret);
    // 36^6 ≈ 2.2e9，撞上已有 id 的概率可以忽略，撞上了就换一个
    for _ in 0..8 {
        let id = random_token_id();
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO fleet_join_tokens (id, secret_hash, created_by, created_at, expires_at, trust_room_settings) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&secret_hash)
        .bind(created_by)
        .bind(now)
        .bind(expires_at)
        .bind(trust_room_settings)
        .execute(pool)
        .await
        .change_context(db_error("create join token"))?
        .rows_affected();
        if inserted == 1 {
            let row = TokenRow {
                id,
                secret_hash,
                created_by,
                created_at: now,
                expires_at,
                used_at: None,
                used_by_node: None,
                trust_room_settings,
            };
            return Ok((row, secret));
        }
    }
    Err(db_error("could not allocate a join token id").into())
}

pub async fn list_tokens(pool: &ConnectionPool) -> AppResult<Vec<TokenRow>> {
    sqlx::query_as("SELECT * FROM fleet_join_tokens ORDER BY created_at DESC")
        .fetch_all(pool)
        .await
        .change_context(db_error("list join tokens"))
}

/// 作废（删掉）一张令牌；不存在时返回 `false`。
pub async fn delete_token(pool: &ConnectionPool, id: &str) -> AppResult<bool> {
    let affected = sqlx::query("DELETE FROM fleet_join_tokens WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await
        .change_context(db_error("delete join token"))?
        .rows_affected();
    Ok(affected > 0)
}

/// relay 准入用：令牌存在、没用过、没过期。只看 id，不校验秘密（秘密只在 iroh 加密连接里出示）。
pub async fn token_is_open(pool: &ConnectionPool, id: &str, now: i64) -> AppResult<bool> {
    let open: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM fleet_join_tokens WHERE id = ? AND used_at IS NULL AND expires_at > ?",
    )
    .bind(id)
    .bind(now)
    .fetch_optional(pool)
    .await
    .change_context(db_error("check join token"))?;
    Ok(open.is_some())
}

/// 校验 join 秘密并登记节点；校验、登记与作废令牌在同一个事务里，同一张票据只能成功一次。
pub async fn redeem_token(
    pool: &ConnectionPool,
    token: &str,
    secret: &[u8],
    endpoint_id: &str,
    name: &str,
    allow_hooks: bool,
    now: i64,
) -> AppResult<Redeem> {
    let mut tx = pool
        .begin()
        .await
        .change_context(db_error("begin transaction"))?;
    let row: Option<TokenRow> = sqlx::query_as(
        "SELECT * FROM fleet_join_tokens WHERE id = ? AND used_at IS NULL AND expires_at > ?",
    )
    .bind(token)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await
    .change_context(db_error("read join token"))?;
    let Some(row) = row else {
        return Ok(Redeem::InvalidToken);
    };
    if !constant_time_eq(hash_secret(secret).as_bytes(), row.secret_hash.as_bytes()) {
        return Ok(Redeem::InvalidToken);
    }

    let existing: Option<NodeRow> =
        sqlx::query_as("SELECT * FROM fleet_nodes WHERE endpoint_id = ?")
            .bind(endpoint_id)
            .fetch_optional(&mut *tx)
            .await
            .change_context(db_error("read node"))?;
    let node = match existing {
        Some(node) if node.revoked_at.is_some() => return Ok(Redeem::Revoked),
        // 同一把钥匙重复 join（例如上次写 node.json 失败）：沿用原来的节点
        Some(node) => node,
        None => sqlx::query_as(
            "INSERT INTO fleet_nodes (name, endpoint_id, allow_hooks, created_at, last_seen_at, trust_room_settings) \
             VALUES (?, ?, ?, ?, ?, ?) RETURNING *",
        )
        .bind(name)
        .bind(endpoint_id)
        .bind(allow_hooks)
        .bind(now)
        .bind(now)
        .bind(row.trust_room_settings)
        .fetch_one(&mut *tx)
        .await
        .change_context(db_error("insert node"))?,
    };
    sqlx::query("UPDATE fleet_join_tokens SET used_at = ?, used_by_node = ? WHERE id = ?")
        .bind(now)
        .bind(node.id)
        .bind(token)
        .execute(&mut *tx)
        .await
        .change_context(db_error("consume join token"))?;
    tx.commit()
        .await
        .change_context(db_error("commit transaction"))?;
    Ok(Redeem::Joined(node))
}

/// 不经票据直接登记一台节点：控制面进程内嵌的「本机」节点（见 [`super::local`]）
pub async fn insert_node(
    pool: &ConnectionPool,
    endpoint_id: &str,
    name: &str,
    allow_hooks: bool,
    now: i64,
) -> AppResult<NodeRow> {
    sqlx::query_as(
        "INSERT INTO fleet_nodes (name, endpoint_id, allow_hooks, created_at, last_seen_at, local_member) \
         VALUES (?, ?, ?, ?, ?, 1) RETURNING *",
    )
    .bind(name)
    .bind(endpoint_id)
    .bind(allow_hooks)
    .bind(now)
    .bind(now)
    .fetch_one(pool)
    .await
    .change_context(db_error("insert node"))
}

pub async fn node_by_endpoint(
    pool: &ConnectionPool,
    endpoint_id: &str,
) -> AppResult<Option<NodeRow>> {
    sqlx::query_as("SELECT * FROM fleet_nodes WHERE endpoint_id = ?")
        .bind(endpoint_id)
        .fetch_optional(pool)
        .await
        .change_context(db_error("read node"))
}

pub async fn node(pool: &ConnectionPool, id: i64) -> AppResult<Option<NodeRow>> {
    sqlx::query_as("SELECT * FROM fleet_nodes WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .change_context(db_error("read node"))
}

/// 未被移除的节点，按加入顺序
pub async fn list_nodes(pool: &ConnectionPool) -> AppResult<Vec<NodeRow>> {
    sqlx::query_as("SELECT * FROM fleet_nodes WHERE revoked_at IS NULL ORDER BY id")
        .fetch_all(pool)
        .await
        .change_context(db_error("list nodes"))
}

/// 移除节点：只写 `revoked_at`，公钥之后再连上来也会被拒。返回被移除节点的公钥。
pub async fn revoke_node(pool: &ConnectionPool, id: i64, now: i64) -> AppResult<Option<String>> {
    let mut tx = pool
        .begin()
        .await
        .change_context(db_error("begin revoke"))?;
    let endpoint=sqlx::query_scalar("UPDATE fleet_nodes SET revoked_at=? WHERE id=? AND revoked_at IS NULL RETURNING endpoint_id")
        .bind(now).bind(id).fetch_optional(&mut *tx).await.change_context(db_error("revoke node"))?;
    if endpoint.is_some() {
        // If the release acknowledgement was lost, retain the configuration but never start a second recording.
        let transfers: Vec<(bool, String)> = sqlx::query_as(
            "DELETE FROM fleet_room_intake WHERE source=? RETURNING approved,payload",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await
        .change_context(db_error("retire intake"))?;
        for (_, payload) in transfers.into_iter().filter(|(approved, _)| *approved) {
            let mut o: super::intake::Offer =
                serde_json::from_str(&payload).change_context(db_error("read intake"))?;
            o.paused = true;
            super::assignments::import_recording(&mut tx, &o, None, now).await?;
        }
    }
    tx.commit()
        .await
        .change_context(db_error("commit revoke"))?;
    Ok(endpoint)
}

/// 节点连上时按它 `node.json` 里的 `allow_hooks` 更新：是否接受钩子是节点自己的意愿
pub async fn set_allow_hooks(pool: &ConnectionPool, id: i64, allow_hooks: bool) -> AppResult<()> {
    sqlx::query("UPDATE fleet_nodes SET allow_hooks = ? WHERE id = ?")
        .bind(allow_hooks)
        .bind(id)
        .execute(pool)
        .await
        .change_context(db_error("update node allow_hooks"))?;
    Ok(())
}

/// 改节点标签（调用方先 [`super::labels::normalize`]）；节点不存在或已移除时返回 `false`。
pub async fn set_labels(pool: &ConnectionPool, id: i64, labels: &[String]) -> AppResult<bool> {
    let affected =
        sqlx::query("UPDATE fleet_nodes SET labels = ? WHERE id = ? AND revoked_at IS NULL")
            .bind(super::labels::to_json(labels))
            .bind(id)
            .execute(pool)
            .await
            .change_context(db_error("update node labels"))?
            .rows_affected();
    Ok(affected > 0)
}

pub async fn record_seen(
    pool: &ConnectionPool,
    id: i64,
    seen_at: i64,
    version: &str,
    summary: Option<&str>,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE fleet_nodes SET last_seen_at = ?, last_version = ?, \
         last_summary = COALESCE(?, last_summary) WHERE id = ?",
    )
    .bind(seen_at)
    .bind(version)
    .bind(summary)
    .bind(id)
    .execute(pool)
    .await
    .change_context(db_error("record node heartbeat"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::fleet::FLEET_MIGRATOR;
    use crate::server::infrastructure::connection_pool::ConnectionManager;

    async fn pool() -> (tempfile::TempDir, ConnectionPool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.sqlite3");
        let pool = ConnectionManager::new_pool_with(path.to_str().unwrap(), &FLEET_MIGRATOR)
            .await
            .unwrap();
        (dir, pool)
    }

    #[tokio::test]
    async fn identity_is_generated_once_and_then_reused() {
        let (_dir, pool) = pool().await;
        let first = identity(&pool, 1).await.unwrap();
        let second = identity(&pool, 2).await.unwrap();
        assert_eq!(first.public(), second.public());
    }

    #[tokio::test]
    async fn a_token_redeems_exactly_once() {
        let (_dir, pool) = pool().await;
        let (token, secret) = create_token(&pool, Some(1), 1_000, 10_000).await.unwrap();
        assert!(super::super::ticket::is_token_id(&token.id));
        assert!(token_is_open(&pool, &token.id, 2_000).await.unwrap());

        let joined = redeem_token(&pool, &token.id, &secret, "aa", "nas", false, 2_000)
            .await
            .unwrap();
        let Redeem::Joined(node) = joined else {
            panic!("{joined:?}")
        };
        assert_eq!(node.name, "nas");
        assert!(!token_is_open(&pool, &token.id, 2_000).await.unwrap());

        let again = redeem_token(&pool, &token.id, &secret, "bb", "pi", false, 2_001)
            .await
            .unwrap();
        assert_eq!(again, Redeem::InvalidToken);
        assert_eq!(list_nodes(&pool).await.unwrap().len(), 1);

        let tokens = list_tokens(&pool).await.unwrap();
        assert_eq!(tokens[0].used_by_node, Some(node.id));
    }

    #[tokio::test]
    async fn wrong_secret_and_expired_tokens_are_rejected() {
        let (_dir, pool) = pool().await;
        let (token, mut secret) = create_token(&pool, None, 1_000, 10_000).await.unwrap();
        let expired = redeem_token(&pool, &token.id, &secret, "aa", "n", false, 10_000)
            .await
            .unwrap();
        assert_eq!(expired, Redeem::InvalidToken);
        assert!(!token_is_open(&pool, &token.id, 10_000).await.unwrap());

        secret[0] ^= 1;
        let wrong = redeem_token(&pool, &token.id, &secret, "aa", "n", false, 2_000)
            .await
            .unwrap();
        assert_eq!(wrong, Redeem::InvalidToken);
        // 秘密不对不会把令牌用掉
        assert!(token_is_open(&pool, &token.id, 2_000).await.unwrap());
    }

    #[tokio::test]
    async fn revoked_keys_cannot_join_again() {
        let (_dir, pool) = pool().await;
        let (token, secret) = create_token(&pool, None, 1_000, 10_000).await.unwrap();
        let Redeem::Joined(node) = redeem_token(&pool, &token.id, &secret, "aa", "n", false, 2_000)
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(
            revoke_node(&pool, node.id, 3_000).await.unwrap().as_deref(),
            Some("aa")
        );
        assert_eq!(revoke_node(&pool, node.id, 3_001).await.unwrap(), None);
        assert!(list_nodes(&pool).await.unwrap().is_empty());

        let (token, secret) = create_token(&pool, None, 4_000, 10_000).await.unwrap();
        let again = redeem_token(&pool, &token.id, &secret, "aa", "n", false, 5_000)
            .await
            .unwrap();
        assert_eq!(again, Redeem::Revoked);
    }

    #[tokio::test]
    async fn deleting_a_token_voids_it() {
        let (_dir, pool) = pool().await;
        let (token, _) = create_token(&pool, None, 1_000, 10_000).await.unwrap();
        assert!(delete_token(&pool, &token.id).await.unwrap());
        assert!(!delete_token(&pool, &token.id).await.unwrap());
        assert!(!token_is_open(&pool, &token.id, 2_000).await.unwrap());
    }

    #[tokio::test]
    async fn heartbeat_summary_is_kept_when_absent() {
        let (_dir, pool) = pool().await;
        let (token, secret) = create_token(&pool, None, 1_000, 10_000).await.unwrap();
        let Redeem::Joined(node) = redeem_token(&pool, &token.id, &secret, "aa", "n", true, 2_000)
            .await
            .unwrap()
        else {
            panic!()
        };
        record_seen(&pool, node.id, 3_000, "1.2.8", Some("{\"rooms\":1}"))
            .await
            .unwrap();
        record_seen(&pool, node.id, 4_000, "1.2.8", None)
            .await
            .unwrap();
        let row = node_by_endpoint(&pool, "aa").await.unwrap().unwrap();
        assert_eq!(row.last_seen_at, Some(4_000));
        assert_eq!(row.last_summary.as_deref(), Some("{\"rooms\":1}"));
        assert!(row.allow_hooks);
    }

    #[tokio::test]
    async fn labels_are_stored_as_a_json_array() {
        let (_dir, pool) = pool().await;
        let (token, secret) = create_token(&pool, None, 1_000, 10_000).await.unwrap();
        let Redeem::Joined(node) = redeem_token(&pool, &token.id, &secret, "aa", "n", false, 2_000)
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(node.labels, "[]");
        let labels = vec!["海外".to_string(), "家庭宽带".to_string()];
        assert!(set_labels(&pool, node.id, &labels).await.unwrap());
        let row = super::node(&pool, node.id).await.unwrap().unwrap();
        assert_eq!(super::super::labels::parse(&row.labels), labels);
        assert!(!set_labels(&pool, node.id + 1, &labels).await.unwrap());
        revoke_node(&pool, node.id, 3_000).await.unwrap();
        assert!(!set_labels(&pool, node.id, &[]).await.unwrap());
    }

    #[test]
    fn hex_round_trips() {
        let bytes = [0u8, 1, 0xab, 0xff];
        assert_eq!(hex(&bytes), "0001abff");
        assert_eq!(parse_hex::<4>("0001abff"), Some(bytes));
        assert_eq!(parse_hex::<4>("0001abf"), None);
        assert_eq!(parse_hex::<4>("0001abfg"), None);
    }

    #[tokio::test]
    async fn identity_tightens_sqlite_and_sidecar_permissions_to_owner_only() {
        fn assert_owner_only(file: &Path) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(file).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600, "{} must be 0600", file.display());
            }
            #[cfg(windows)]
            unsafe {
                use std::os::windows::ffi::OsStrExt;
                use windows_sys::Win32::Security::{
                    ACL, DACL_SECURITY_INFORMATION, GetFileSecurityW, GetSecurityDescriptorControl,
                    GetSecurityDescriptorDacl, SE_DACL_PROTECTED,
                };
                let wide: Vec<u16> = file.as_os_str().encode_wide().chain(Some(0)).collect();
                let mut needed: u32 = 0;
                let _ = GetFileSecurityW(
                    wide.as_ptr(),
                    DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    0,
                    &mut needed,
                );
                assert!(needed > 0);
                let mut sd_buf = vec![0u64; (needed as usize).div_ceil(8)];
                let sd_ptr = sd_buf.as_mut_ptr().cast();
                assert_ne!(
                    GetFileSecurityW(
                        wide.as_ptr(),
                        DACL_SECURITY_INFORMATION,
                        sd_ptr,
                        (sd_buf.len() * 8) as u32,
                        &mut needed,
                    ),
                    0
                );
                let mut control: u16 = 0;
                let mut rev: u32 = 0;
                assert_ne!(
                    GetSecurityDescriptorControl(sd_ptr, &mut control, &mut rev),
                    0
                );
                assert_ne!(
                    control & SE_DACL_PROTECTED,
                    0,
                    "{} DACL must be protected against parent inheritance",
                    file.display()
                );
                let mut present = 0;
                let mut dacl: *mut ACL = std::ptr::null_mut();
                let mut defaulted = 0;
                assert_ne!(
                    GetSecurityDescriptorDacl(sd_ptr, &mut present, &mut dacl, &mut defaulted),
                    0
                );
                assert_ne!(present, 0);
                assert!(!dacl.is_null());
                assert_eq!(
                    (*dacl).AceCount,
                    1,
                    "{} DACL must grant access only to current owner",
                    file.display()
                );
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("fleet.sqlite3");
        let wal_path = dir.path().join("fleet.sqlite3-wal");
        let journal_path = dir.path().join("fleet.sqlite3-journal");
        let pool = ConnectionManager::new_pool_with(db_path.to_str().unwrap(), &FLEET_MIGRATOR)
            .await
            .unwrap();
        assert!(wal_path.exists(), "WAL file should exist after migrations");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in [&db_path, &wal_path] {
                std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
        }

        let _key = identity(&pool, 100).await.unwrap();
        for file in [&db_path, &wal_path] {
            assert_owner_only(file);
        }
        pool.close().await;

        // 关池后再验证遗留 -journal 旁路文件同样会被收紧权限（连接打开期间创建假 -journal 会触发 SQLite 热日志锁）
        std::fs::write(&journal_path, b"journal-placeholder").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&journal_path, std::fs::Permissions::from_mode(0o644))
                .unwrap();
        }
        tighten_sqlite_files(&db_path).unwrap();
        assert_owner_only(&journal_path);
        let _ = std::fs::remove_file(&journal_path);
    }
}
