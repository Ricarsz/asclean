//! magic-context 的会话存储（`context.db`）：探测、统计与连带删除。
//!
//! magic-context 是 opencode 的上下文/记忆插件，把每个 opencode 会话的
//! 索引、隔间、标签与记忆状态存进自己的 SQLite 库，`session_id` 就是
//! opencode 的会话 id（`ses_...`），所以能按 id 一一对应。
//!
//! 除了带 `session_id` 列的表，插件还会留下几类按会话归属的附带数据：
//! `dream_runs.parent_session_id`、`schema_migrations_meta` 里包含会话 id
//! 的键、`lkg-recovery-fences/<哈希>.json` 以及 `token-counts/<哈希>.counts`。
//! 这里统一按会话 id 清理，跨会话的 `memories` 等数据不碰。
//!
//! 数据根默认是 `~/.local/share/cortexkit/magic-context`，可用
//! `ASCLEAN_MAGIC_DIR` 覆盖（多个用 `:` 分隔，指向数据根或 `context.db`）。
//!
//! 插件自己在 opencode 里收到 `session.deleted` 事件时会清理这些数据；
//! asclean 直接删 opencode.db 的记录不产生事件，所以要在这里补一刀。

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};

use crate::model::{Client, MagicMeta, Session};
use crate::util;

/// 覆盖 magic-context 数据根目录。
pub const ENV_DIR: &str = "ASCLEAN_MAGIC_DIR";

/// magic-context 存储的总体情况，供 doctor 与界面提示使用。
#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub databases: Vec<PathBuf>,
    /// 与 opencode 会话对上的记录数。
    pub linked: usize,
    /// 数据库或附带文件里还在、但 opencode 侧已经没有同名会话的残留会话数。
    pub orphans: usize,
    /// 所有记录里的隔间总数。
    pub compartments: u32,
    pub errors: Vec<String>,
}

impl Summary {
    pub fn known(&self) -> bool {
        !self.databases.is_empty()
    }
}

/// 一次清理删除的行与附带文件数量。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Cleanup {
    pub sessions: usize,
    pub rows: usize,
    pub files: usize,
    pub bytes: u64,
}

/// 带这些列的表按会话 id 归属；`source_session_id`（memories）跨会话保留，
/// `cursor_session_id` 是全局回填进度，都不在这里。
const SESSION_COLUMNS: [&str; 2] = ["session_id", "parent_session_id"];

/// 插件按 `sha256(harness + NUL + session_id)` 的 UTF-16LE 字节命名 token 缓存。
const HARNESSES: [&str; 4] = ["opencode", "opencode2", "pi", "omp"];

/// 本机所有可用的 magic-context 数据库文件（不存在就返回空）。
pub fn databases() -> Vec<PathBuf> {
    let mut found = Vec::new();
    for root in roots() {
        let db = if root.extension().is_some_and(|ext| ext == "db") {
            root
        } else {
            root.join("context.db")
        };
        if db.is_file() && !found.contains(&db) {
            found.push(db);
        }
    }
    found
}

fn roots() -> Vec<PathBuf> {
    if let Some(raw) = env::var_os(ENV_DIR) {
        return env::split_paths(&raw)
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
    }
    let base = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home().join(".local").join("share"));
    vec![base.join("cortexkit").join("magic-context")]
}

fn home() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 把 magic-context 记录贴到同名 opencode 会话上，并统计残留。
///
/// 找不到任何 magic-context 数据库时返回 `None`（表示本机没装这个插件）。
pub fn attach(sessions: &mut [Session]) -> Option<Summary> {
    let databases = databases();
    if databases.is_empty() {
        return None;
    }
    let mut summary = Summary {
        databases: databases.clone(),
        ..Summary::default()
    };
    let opencode_ids: HashSet<String> = sessions
        .iter()
        .filter(|session| session.client == Client::Opencode)
        .map(|session| session.id.clone())
        .collect();
    let mut meta: Vec<(String, MagicMeta)> = Vec::new();
    let mut orphan_ids: HashSet<String> = HashSet::new();
    for db in &databases {
        match load(db) {
            Ok(rows) => meta.extend(rows),
            Err(error) => summary.errors.push(format!("{}：{error:#}", db.display())),
        }
        match known_ids(db) {
            Ok(ids) => {
                for id in ids {
                    if !opencode_ids.contains(&id) {
                        orphan_ids.insert(id);
                    }
                }
            }
            Err(error) => summary.errors.push(format!("{}：{error:#}", db.display())),
        }
    }
    let mut linked = HashSet::new();
    for (_, record) in &meta {
        summary.compartments += record.compartments;
    }
    for session in sessions.iter_mut() {
        if session.client != Client::Opencode {
            continue;
        }
        if let Some((_, record)) = meta.iter().find(|(id, _)| id == &session.id) {
            session.magic = Some(record.clone());
            linked.insert(session.id.clone());
        }
    }
    summary.linked = linked.len();
    summary.orphans = orphan_ids.len();
    Some(summary)
}

fn load(db: &Path) -> Result<Vec<(String, MagicMeta)>> {
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("打开 {}", db.display()))?;
    conn.busy_timeout(Duration::from_secs(1))?;
    const SQL: &str = "
        SELECT s.session_id,
               COALESCE(s.harness, ''),
               COALESCE(s.last_response_time, 0),
               (SELECT COUNT(*) FROM compartments c WHERE c.session_id = s.session_id)
        FROM session_meta s";
    let mut stmt = conn
        .prepare(SQL)
        .with_context(|| format!("读取 {}", db.display()))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .map(|(id, status, updated_at, compartments)| {
            (
                id,
                MagicMeta {
                    db: db.to_path_buf(),
                    compartments: compartments.max(0) as u32,
                    updated: util::system_time_from_millis(updated_at),
                    status,
                },
            )
        })
        .collect())
}

/// 一个 magic-context 数据库里出现过的所有会话 id（含只有附带数据的旧会话）。
fn known_ids(db: &Path) -> Result<HashSet<String>> {
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("打开 {}", db.display()))?;
    conn.busy_timeout(Duration::from_secs(1))?;
    discover_ids(&conn, db.parent().unwrap_or_else(|| Path::new(".")))
}

/// 在 magic-context 数据库与附带文件里删掉一个会话的所有数据。
///
/// 表结构随插件版本变化（当前 100 多张表），所以不写死表名：先扫
/// `sqlite_master`，凡是带 `session_id` / `parent_session_id` 列的表都按
/// id 删一遍，再清 `schema_migrations_meta` 里包含该 id 的键。数据库里
/// 已经没有该会话时不算错误，仍会顺手清理残留的栅栏与统计缓存。
pub fn delete_session(db: &Path, id: &str) -> Result<Cleanup> {
    validate(db)?;
    let root = db.parent().unwrap_or_else(|| Path::new("."));
    let sidecars = sidecar_paths(root, id)?;
    let mut conn = Connection::open(db).with_context(|| format!("打开 {}", db.display()))?;
    conn.busy_timeout(Duration::from_secs(3))?;
    let tx = conn.transaction()?;
    let columns = session_columns(&tx)?;
    let rows = delete_rows(&tx, &columns, id)?;
    tx.commit()?;
    let (files, bytes) = remove_paths(&sidecars)?;
    let sessions = usize::from(rows > 0 || files > 0);
    Ok(Cleanup {
        sessions,
        rows,
        files,
        bytes,
    })
}

/// 统计当前库里已经没有 opencode 会话对应的残留会话与数据。
pub fn plan_orphans(db: &Path, live: &HashSet<String>) -> Result<Cleanup> {
    validate(db)?;
    let root = db.parent().unwrap_or_else(|| Path::new("."));
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("打开 {}", db.display()))?;
    conn.busy_timeout(Duration::from_secs(1))?;
    let columns = session_columns(&conn)?;
    let ids = orphan_ids(&conn, root, live)?;
    let mut cleanup = Cleanup {
        sessions: ids.len(),
        ..Cleanup::default()
    };
    for id in ids {
        cleanup.rows += count_rows(&conn, &columns, &id)?;
        let paths = sidecar_paths(root, &id)?;
        cleanup.files += paths.len();
        cleanup.bytes += paths_size(&paths);
    }
    Ok(cleanup)
}

/// 删掉当前库里已经没有 opencode 会话对应的全部残留会话与附带文件。
pub fn delete_orphans(db: &Path, live: &HashSet<String>) -> Result<Cleanup> {
    validate(db)?;
    let root = db.parent().unwrap_or_else(|| Path::new("."));
    let mut conn = Connection::open(db).with_context(|| format!("打开 {}", db.display()))?;
    conn.busy_timeout(Duration::from_secs(3))?;
    let tx = conn.transaction()?;
    let columns = session_columns(&tx)?;
    let ids = orphan_ids(&tx, root, live)?;
    let mut rows = 0usize;
    for id in &ids {
        rows += delete_rows(&tx, &columns, id)?;
    }
    tx.commit()?;
    let mut cleanup = Cleanup {
        sessions: ids.len(),
        rows,
        ..Cleanup::default()
    };
    for id in &ids {
        let paths = sidecar_paths(root, id)?;
        let (files, bytes) = remove_paths(&paths)?;
        cleanup.files += files;
        cleanup.bytes += bytes;
    }
    Ok(cleanup)
}

fn validate(db: &Path) -> Result<()> {
    if db.file_name().and_then(|name| name.to_str()) != Some("context.db") {
        bail!("不是 magic-context 数据库：{}", db.display());
    }
    if !db.is_file() {
        bail!("数据库不存在：{}", db.display());
    }
    Ok(())
}

/// 当前库里所有带会话归属列的用户表及列名。
fn session_columns(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for name in names {
        let mut info = conn.prepare(&format!("PRAGMA table_info(\"{}\")", quote(&name)))?;
        let columns = info
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for target in SESSION_COLUMNS {
            if columns.iter().any(|column| column == target) {
                out.push((name.clone(), target.to_string()));
            }
        }
    }
    Ok(out)
}

fn has_migration_meta(conn: &Connection) -> Result<bool> {
    let found: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations_meta'",
        [],
        |row| row.get(0),
    )?;
    Ok(found > 0)
}

fn count_rows(conn: &Connection, columns: &[(String, String)], id: &str) -> Result<usize> {
    let mut total = 0usize;
    for (table, column) in columns {
        let sql = format!(
            "SELECT COUNT(*) FROM \"{}\" WHERE \"{}\" = ?1",
            quote(table),
            quote(column)
        );
        let count: i64 = conn
            .query_row(&sql, [id], |row| row.get(0))
            .with_context(|| format!("统计 {table}"))?;
        total += count.max(0) as usize;
    }
    if has_migration_meta(conn)? {
        let sql = "SELECT COUNT(*) FROM schema_migrations_meta
                   WHERE instr(key, ?1) > 0
                      OR instr(COALESCE(CAST(value AS TEXT), ''), ?1) > 0";
        let count: i64 = conn
            .query_row(sql, [id], |row| row.get(0))
            .context("统计 schema_migrations_meta")?;
        total += count.max(0) as usize;
    }
    Ok(total)
}

fn delete_rows(conn: &Connection, columns: &[(String, String)], id: &str) -> Result<usize> {
    let mut total = 0usize;
    for (table, column) in columns {
        total += conn
            .execute(
                &format!(
                    "DELETE FROM \"{}\" WHERE \"{}\" = ?1",
                    quote(table),
                    quote(column)
                ),
                [id],
            )
            .with_context(|| format!("清理 {table}"))?;
    }
    if has_migration_meta(conn)? {
        total += conn
            .execute(
                "DELETE FROM schema_migrations_meta
                 WHERE instr(key, ?1) > 0
                    OR instr(COALESCE(CAST(value AS TEXT), ''), ?1) > 0",
                [id],
            )
            .context("清理 schema_migrations_meta")?;
    }
    Ok(total)
}

/// 库里（含附带文件）出现、但不在当前 opencode 会话集合里的会话 id。
fn orphan_ids(conn: &Connection, root: &Path, live: &HashSet<String>) -> Result<BTreeSet<String>> {
    Ok(discover_ids(conn, root)?
        .into_iter()
        .filter(|id| !live.contains(id))
        .collect())
}

/// 收集 magic-context 数据里所有会话 id：带会话列的表、迁移键与栅栏文件。
fn discover_ids(conn: &Connection, root: &Path) -> Result<HashSet<String>> {
    let mut ids = HashSet::new();
    for (table, column) in session_columns(conn)? {
        let sql = format!(
            "SELECT DISTINCT \"{}\" FROM \"{}\" WHERE \"{}\" IS NOT NULL",
            quote(&column),
            quote(&table),
            quote(&column)
        );
        let mut stmt = conn.prepare(&sql)?;
        let values = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids.extend(
            values
                .into_iter()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
        );
    }
    if has_migration_meta(conn)? {
        let mut stmt = conn.prepare(
            "SELECT key, COALESCE(CAST(value AS TEXT), '') FROM schema_migrations_meta
             WHERE instr(key, 'ses_') > 0 OR instr(COALESCE(CAST(value AS TEXT), ''), 'ses_') > 0",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (key, value) in rows {
            ids.extend(extract_ses_ids(&key));
            ids.extend(extract_ses_ids(&value));
        }
    }
    ids.extend(fence_ids(root));
    Ok(ids)
}

fn extract_ses_ids(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    while let Some(found) = text[offset..].find("ses_") {
        let start = offset + found;
        let mut end = start + 4;
        for (index, ch) in text[start + 4..].char_indices() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                end = start + 4 + index + ch.len_utf8();
            } else {
                break;
            }
        }
        if end > start + 4 {
            out.push(text[start..end].to_string());
        }
        offset = end.max(start + 4);
    }
    out
}

fn fence_ids(root: &Path) -> Vec<String> {
    let dir = root.join("lkg-recovery-fences");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        if let Some(id) = fence_session_id(&path) {
            out.push(id);
        }
    }
    out
}

fn fence_session_id(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .get("sessionId")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// 某个会话在数据库旁边的附带文件（恢复栅栏、token 统计缓存）。
fn sidecar_paths(root: &Path, id: &str) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let fence_dir = root.join("lkg-recovery-fences");
    if let Ok(entries) = fs::read_dir(&fence_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            if fence_session_id(&path).as_deref() == Some(id) {
                let locks = PathBuf::from(format!("{}.locks", path.display()));
                out.push(path);
                if locks.exists() {
                    out.push(locks);
                }
            }
        }
    }
    let token_dir = root.join("token-counts");
    if token_dir.is_dir() {
        let hashes = token_hashes(id);
        if let Ok(entries) = fs::read_dir(&token_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let matches = hashes.iter().any(|hash| {
                    name == format!("{hash}.counts") || name.starts_with(&format!("{hash}.counts."))
                });
                if matches {
                    out.push(entry.path());
                }
            }
        }
    }
    Ok(out)
}

fn token_hashes(id: &str) -> Vec<String> {
    HARNESSES
        .iter()
        .map(|harness| token_hash(harness, id))
        .collect()
}

fn token_hash(harness: &str, id: &str) -> String {
    let text = format!("{harness}\0{id}");
    let mut bytes = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let digest = Sha256::digest(&bytes);
    format!("{digest:x}").chars().take(32).collect()
}

fn paths_size(paths: &[PathBuf]) -> u64 {
    paths
        .iter()
        .map(|path| {
            let meta = fs::symlink_metadata(path);
            match meta {
                Ok(meta) if meta.is_dir() => util::dir_size(path),
                Ok(meta) => meta.len(),
                Err(_) => 0,
            }
        })
        .sum()
}

fn remove_paths(paths: &[PathBuf]) -> Result<(usize, u64)> {
    let mut files = 0usize;
    let mut bytes = 0u64;
    for path in paths {
        if !path.exists() {
            continue;
        }
        bytes += paths_size(std::slice::from_ref(path));
        if path.is_dir() {
            fs::remove_dir_all(path).with_context(|| format!("删除 {}", path.display()))?;
        } else {
            fs::remove_file(path).with_context(|| format!("删除 {}", path.display()))?;
        }
        files += 1;
    }
    Ok((files, bytes))
}

fn quote(name: &str) -> String {
    name.replace('"', "\"\"")
}

/// 数据库旁边的 WAL 文件，供 doctor 提示并发风险。
pub fn side_files(db: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for suffix in ["-wal", "-shm"] {
        let path = PathBuf::from(format!("{}{suffix}", db.display()));
        if path.is_file() {
            out.push(path);
        }
    }
    out
}

/// 数据库最后被写入的时间。
pub fn modified(db: &Path) -> Option<SystemTime> {
    fs::metadata(db).and_then(|meta| meta.modified()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let stamp = std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or_default();
            let path = env::temp_dir().join(format!("asclean-{name}-{stamp}"));
            fs::create_dir_all(&path).expect("建目录");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_sidecars(root: &Path, id: &str) {
        let fences = root.join("lkg-recovery-fences");
        fs::create_dir_all(&fences).expect("建栅栏目录");
        let file = fences.join(format!("{}.json", token_hash("opencode2", id)));
        fs::write(&file, format!("{{\"sessionId\":\"{id}\"}}")).expect("写栅栏");
        let locks = PathBuf::from(format!("{}.locks", file.display()));
        fs::create_dir_all(&locks).expect("建锁目录");
        fs::write(locks.join("a"), "x").expect("写锁文件");
        let tokens = root.join("token-counts");
        fs::create_dir_all(&tokens).expect("建统计目录");
        fs::write(
            tokens.join(format!("{}.counts", token_hash("opencode2", id))),
            b"counts",
        )
        .expect("写统计缓存");
    }

    fn fixture() -> (Scratch, PathBuf) {
        let dir = Scratch::new("magic");
        let db = dir.path().join("context.db");
        let conn = Connection::open(&db).expect("建库");
        conn.execute_batch(
            "CREATE TABLE session_meta (session_id TEXT PRIMARY KEY, harness TEXT,
                last_response_time INTEGER NOT NULL);
             CREATE TABLE compartments (session_id TEXT NOT NULL, seq INTEGER NOT NULL);
             CREATE TABLE tags (session_id TEXT NOT NULL, tag TEXT NOT NULL);
             CREATE TABLE dream_runs (id INTEGER PRIMARY KEY, parent_session_id TEXT);
             CREATE TABLE schema_migrations_meta (key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO session_meta VALUES ('ses_mine', 'opencode2', 1700000000000);
             INSERT INTO session_meta VALUES ('ses_keep', 'opencode2', 1700000000000);
             INSERT INTO compartments VALUES ('ses_mine', 0);
             INSERT INTO compartments VALUES ('ses_mine', 1);
             INSERT INTO compartments VALUES ('ses_keep', 0);
             INSERT INTO tags VALUES ('ses_mine', 'a');
             INSERT INTO dream_runs VALUES (1, 'ses_mine');
             INSERT INTO dream_runs VALUES (2, 'ses_keep');
             INSERT INTO schema_migrations_meta VALUES ('tag_revision:ses_mine', '1:2');
             INSERT INTO schema_migrations_meta VALUES ('tag_revision:ses_keep', '1:3');
             INSERT INTO schema_migrations_meta VALUES ('schema', 'v95');",
        )
        .expect("建表");
        write_sidecars(dir.path(), "ses_mine");
        write_sidecars(dir.path(), "ses_keep");
        (dir, db)
    }

    #[test]
    fn deletes_only_the_named_session() {
        let (_dir, db) = fixture();
        let cleanup = delete_session(&db, "ses_mine").expect("删除");
        assert_eq!(cleanup.sessions, 1);
        assert_eq!(cleanup.files, 3);
        let conn = Connection::open(&db).expect("打开");
        let count =
            |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get(0)).expect("计数") };
        assert_eq!(count("SELECT COUNT(*) FROM session_meta"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM compartments"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM tags"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM dream_runs"), 1);
        assert_eq!(
            count("SELECT COUNT(*) FROM schema_migrations_meta"),
            2,
            "其它会话与无关迁移键不该被碰"
        );
        let fences = db.parent().unwrap().join("lkg-recovery-fences");
        let names: Vec<String> = fs::read_dir(&fences)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            names.iter().filter(|name| name.ends_with(".json")).count(),
            1
        );
        assert!(names.iter().any(|name| name.ends_with(".json.locks")));
        let keep_stem = token_hash("opencode2", "ses_keep");
        assert!(fences.join(format!("{keep_stem}.json")).is_file());
        assert!(fences.join(format!("{keep_stem}.json.locks")).is_dir());
        let tokens = db.parent().unwrap().join("token-counts");
        assert_eq!(fs::read_dir(&tokens).unwrap().count(), 1);
    }

    #[test]
    fn unknown_session_is_a_noop() {
        let (_dir, db) = fixture();
        let cleanup = delete_session(&db, "ses_missing").expect("空删");
        assert_eq!(cleanup, Cleanup::default());
    }

    #[test]
    fn orphan_cleanup_removes_residual_sessions_only() {
        let (_dir, db) = fixture();
        let live: HashSet<String> = ["ses_keep".to_string()].into_iter().collect();
        let plan = plan_orphans(&db, &live).expect("统计");
        assert_eq!(plan.sessions, 1);
        assert!(plan.rows >= 4);
        assert_eq!(plan.files, 3);
        let removed = delete_orphans(&db, &live).expect("清理");
        assert_eq!(removed.sessions, 1);
        assert_eq!(removed.files, 3);
        let after = plan_orphans(&db, &live).expect("复查");
        assert_eq!(after, Cleanup::default());
        let conn = Connection::open(&db).expect("打开");
        let sessions: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_meta", [], |row| row.get(0))
            .expect("计数");
        assert_eq!(sessions, 1);
    }

    #[test]
    fn discovers_ids_in_schema_keys_and_fences() {
        let (dir, db) = fixture();
        let conn = Connection::open(&db).expect("打开");
        conn.execute_batch(
            "DELETE FROM session_meta;
             DELETE FROM compartments;
             DELETE FROM tags;
             DELETE FROM dream_runs;",
        )
        .expect("清表");
        let mut ids = discover_ids(&conn, dir.path()).expect("发现");
        assert!(ids.remove("ses_mine"));
        assert!(ids.remove("ses_keep"));
    }

    #[test]
    fn rejects_non_context_db_paths() {
        let error = delete_session(Path::new("/tmp/index.db"), "x").unwrap_err();
        assert!(error.to_string().contains("不是 magic-context 数据库"));
    }
}
