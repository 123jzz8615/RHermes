//! RHermes 长期记忆系统
//!
//! 三层记忆架构：
//! - **Session Memory** — 当前会话上下文（自动管理）
//! - **Working Memory** — 跨会话活跃知识（当前项目相关）
//! - **Long-term Memory** — 持久化知识库（永久保存）
//!
//! 存储：SQLite + FTS5 全文索引

use std::path::Path;

use chrono::Utc;
use rusqlite::{Connection, params};

// ---------------------------------------------------------------------------
// simple 扩展（中文 jieba 分词 + 拼音检索）
//
// sqlite 扩展按平台分发在 vendor/simple/ 下（libsimple.so / simple.dll），
// 加载失败时自动回退到 FTS5 默认 tokenizer（unicode61），不阻断启动。
// ---------------------------------------------------------------------------

/// 收集 vendor/simple/ 下所有存在的扩展库候选路径（exe 同目录优先，其次 cwd）
fn simple_ext_candidates() -> Vec<std::path::PathBuf> {
    const CANDIDATES: &[&str] = &[
        "vendor/simple/simple.dll",      // Windows x64
        "vendor/simple/libsimple.so",    // Linux x64
        "vendor/simple/libsimple.dylib", // macOS
    ];
    // 优先 exe 同目录（生产部署），其次当前目录（开发/测试 cwd=仓库根）
    let bases: Vec<std::path::PathBuf> = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .into_iter()
        .chain(std::env::current_dir().ok())
        .collect();
    let mut found = Vec::new();
    for base in bases {
        for cand in CANDIDATES {
            let p = base.join(cand);
            if p.exists() && !found.contains(&p) {
                found.push(p);
            }
        }
    }
    found
}

/// 尝试加载 simple 扩展；成功返回扩展库路径（顺带挂载 jieba 词典）
fn try_load_simple_ext(conn: &Connection) -> Option<std::path::PathBuf> {
    let candidates = simple_ext_candidates();
    if candidates.is_empty() {
        return None;
    }
    unsafe {
        if conn.load_extension_enable().is_err() {
            return None;
        }
        let mut loaded_path = None;
        for ext in &candidates {
            let Some(ext_str) = ext.to_str() else {
                continue;
            };
            if conn.load_extension(ext_str, None).is_ok() {
                loaded_path = Some(ext.clone());
                break;
            }
        }
        if let Some(ext) = &loaded_path {
            // 指定 jieba 词典目录（v0.7.1 发行包布局：dict/ 与扩展同目录），失败不致命
            if let Some(dict_dir) = ext.parent().map(|d| d.join("dict")) {
                if dict_dir.is_dir() {
                    if let Some(ds) = dict_dir.to_str() {
                        let _ = conn.query_row("SELECT jieba_dict(?1)", params![ds], |r| {
                            r.get::<_, rusqlite::types::Value>(0)
                        });
                    }
                }
            }
        }
        let _ = conn.load_extension_disable();
        loaded_path
    }
}

/// 探测 memories_fts 是否已用 simple tokenizer 建表（含 tokenize 配置即为非默认）
fn fts_uses_simple(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name='memories_fts'",
        [],
        |r| r.get::<_, String>(0),
    )
    .map(|sql| sql.contains("tokenize"))
    .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 记忆类型
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MemoryType {
    /// 当前会话（自动管理，session 结束后可转为 working）
    Session,
    /// 跨会话活跃知识（当前项目相关）
    Working,
    /// 长期持久化知识
    LongTerm,
}

impl MemoryType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Working => "working",
            Self::LongTerm => "long_term",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "session" => Some(Self::Session),
            "working" => Some(Self::Working),
            "long_term" => Some(Self::LongTerm),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// 记忆条目
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MemoryEntry {
    pub id: i64,
    pub memory_type: MemoryType,
    pub content: String,
    pub tags: Vec<String>,
    pub project: String,
    pub created_at: String,
    pub last_accessed: String,
    pub access_count: u64,
    /// 记忆作用域 = 会话 key（`channel:chat_id`，如 `tui:local` / `telegram:123`）
    /// 会话召回只在本作用域内检索（多用户不串记忆）；`""` 仅历史迁移前的旧值
    pub scope: String,
}

/// 历史数据迁移时旧条目（scope = ''）归属的默认作用域（旧版单用户 TUI 形态）
pub const TUI_SCOPE: &str = "tui:local";

/// 召回相对阈值：相关度低于最佳命中这个比例的结果丢弃（0.25 = 只保留 ≥25% 最佳相关度的）
pub const RECALL_RELATIVE_FLOOR: f64 = 0.25;

/// 把一个会话 scope 转成安全的目录名（纯函数）
///
/// - 只保留 ASCII 字母数字、`_`、`-`；其余字符按 UTF-8 字节转义成 `%XX`
///   （`:`、`/`、`\`、`<`、`>`、`|`、`?`、`*`、`"`、`.` 等全部不落进路径）；
/// - 末尾追加 scope 的 8 位 FNV-1a 哈希，保证**大小写不敏感文件系统**上
///   `Telegram:1` 与 `telegram:1` 也不会落进同一目录（转义本身是单射的，
///   哈希只用来区分大小写折叠后的撞名）。
pub fn scope_dir_name(scope: &str) -> String {
    let mut out = String::with_capacity(scope.len() * 3 + 9);
    for ch in scope.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            let mut buf = [0u8; 4];
            for b in ch.encode_utf8(&mut buf).bytes() {
                out.push('%');
                out.push(char::from_digit((b >> 4) as u32, 16).unwrap().to_ascii_uppercase());
                out.push(char::from_digit((b & 0xf) as u32, 16).unwrap().to_ascii_uppercase());
            }
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    let mut hash: u32 = 0x811c_9dc5;
    for b in scope.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{out}-{hash:08x}")
}

/// 旧版全局记忆文件路径（`memories/{USER.md,MEMORY.md}`）
///
/// 升级前所有会话共用这一份；现在语义上归 `tui:local` 所有。
pub fn legacy_memory_files(memories_dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    (memories_dir.join("USER.md"), memories_dir.join("MEMORY.md"))
}

/// 指定 scope 的记忆文件路径（`memories/scopes/<安全目录名>/{USER.md,MEMORY.md}`）
pub fn scoped_memory_files(
    memories_dir: &Path,
    scope: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = memories_dir.join("scopes").join(scope_dir_name(scope));
    (dir.join("USER.md"), dir.join("MEMORY.md"))
}

/// 读写记忆文件实际使用的路径
///
/// 向后兼容：`tui:local` 且旧的全局文件仍存在时继续用旧路径（升级不丢记忆，
/// 也不产生两份互相覆盖的副本）；其它情况一律走 scope 目录。
pub fn resolve_memory_files(
    memories_dir: &Path,
    scope: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let (legacy_user, legacy_memory) = legacy_memory_files(memories_dir);
    if scope == TUI_SCOPE && (legacy_user.exists() || legacy_memory.exists()) {
        return (legacy_user, legacy_memory);
    }
    scoped_memory_files(memories_dir, scope)
}

/// 读取某 scope 的 USER.md / MEMORY.md，拼成系统提示词里的记忆段
///
/// TUI 传 [`TUI_SCOPE`]；Router 在创建会话时按该会话的 scope 注入（Gateway 的
/// 系统提示词是全局一份，不能在那里按 scope 注入）。文件不存在 / 为空 → 空串。
pub fn memory_md_section(memories_dir: &Path, scope: &str) -> String {
    let mut parts = Vec::new();
    let (user_md, memory_md) = resolve_memory_files(memories_dir, scope);
    if let Ok(content) = std::fs::read_to_string(&user_md) {
        if !content.trim().is_empty() {
            parts.push(format!("\n## 持久记忆（跨会话保留）\n{}\n", content.trim()));
        }
    }
    if let Ok(content) = std::fs::read_to_string(&memory_md) {
        if !content.trim().is_empty() {
            parts.push(format!("\n## 笔记记忆\n{}\n", content.trim()));
        }
    }
    parts.join("")
}

impl MemoryEntry {
    pub fn tags_str(&self) -> String {
        self.tags.join(", ")
    }
}

// ---------------------------------------------------------------------------
// 记忆系统
// ---------------------------------------------------------------------------

/// 三层记忆系统
pub struct MemorySystem {
    db: Connection,
}

/// 收集查询行，跳过并 warn 记录解码失败的行（不再静默当作 0 条）
fn collect_ok<T, E: std::fmt::Display>(
    rows: impl Iterator<Item = Result<T, E>>,
    what: &str,
) -> Vec<T> {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    for row in rows {
        match row {
            Ok(v) => out.push(v),
            Err(e) => {
                skipped += 1;
                tracing::warn!("{what}: 行解码失败（已跳过）: {e}");
            }
        }
    }
    if skipped > 0 {
        tracing::warn!("{what}: 共 {skipped} 行读取失败被跳过（结果可能不完整）");
    }
    out
}

impl MemorySystem {
    /// 打开或创建记忆数据库
    pub fn open(path: impl AsRef<Path>) -> Result<Self, MemoryError> {
        let db = Connection::open(path.as_ref()).map_err(MemoryError::Open)?;

        // 启用 WAL 模式提升并发性能
        db.execute_batch("PRAGMA journal_mode=WAL;")
            .map_err(MemoryError::Execute)?;

        // 创建主表
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS memories (
                id              INTEGER PRIMARY KEY AUTOINCREMENT,
                memory_type     TEXT NOT NULL,
                content         TEXT NOT NULL,
                tags            TEXT NOT NULL DEFAULT '',
                project         TEXT NOT NULL DEFAULT '',
                created_at      TEXT NOT NULL,
                last_accessed   TEXT NOT NULL,
                access_count    INTEGER NOT NULL DEFAULT 0,
                scope           TEXT NOT NULL DEFAULT ''
            );

            CREATE INDEX IF NOT EXISTS idx_memories_type
                ON memories(memory_type);

            CREATE INDEX IF NOT EXISTS idx_memories_project
                ON memories(project);

            CREATE INDEX IF NOT EXISTS idx_memories_accessed
                ON memories(last_accessed DESC);",
        )
        .map_err(MemoryError::Execute)?;

        // 创建 FTS5 全文索引；simple 扩展加载成功则用 simple tokenizer（中文+拼音）
        let simple_loaded = try_load_simple_ext(&db).is_some();
        if simple_loaded {
            db.execute_batch(
                "CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts
                    USING fts5(content, tags, content=memories, content_rowid=id,
                               tokenize = 'simple');",
            )
            .map_err(MemoryError::Execute)?;
        } else {
            db.execute_batch(
                "CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts
                    USING fts5(content, tags, content=memories, content_rowid=id);",
            )
            .map_err(MemoryError::Execute)?;
        }

        // 创建用户画像表
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS user_profile (
                key     TEXT PRIMARY KEY,
                value   TEXT NOT NULL DEFAULT ''
            );

            CREATE TABLE IF NOT EXISTS session_messages (
                session_id  TEXT NOT NULL,
                round       INTEGER NOT NULL DEFAULT 0,
                role        TEXT NOT NULL,
                content     TEXT NOT NULL,
                created_at  TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_session_messages_id
                ON session_messages(session_id);",
        )
        .map_err(MemoryError::Execute)?;

        // 存量索引迁移：fts 表已存在但仍是默认 tokenizer（unicode61）时，
        // 在 simple 扩展可用且库内有数据的前提下重建索引。
        if simple_loaded && !fts_uses_simple(&db) {
            let n: i64 = db
                .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
                .unwrap_or(0);
            if n > 0 {
                let _ = db.execute_batch(
                    "DROP TABLE memories_fts;
                     CREATE VIRTUAL TABLE memories_fts
                        USING fts5(content, tags, content=memories, content_rowid=id,
                                   tokenize = 'simple');
                     INSERT INTO memories_fts(memories_fts) VALUES('rebuild');",
                );
            }
        }
        // 反向保护：曾用过 simple tokenizer 但本次扩展加载失败（dll 被移走）时，
        // 降级回默认 tokenizer 并重建索引，保证检索仍可用。
        if !simple_loaded && fts_uses_simple(&db) {
            let _ = db.execute_batch(
                "DROP TABLE memories_fts;
                 CREATE VIRTUAL TABLE memories_fts
                    USING fts5(content, tags, content=memories, content_rowid=id);
                 INSERT INTO memories_fts(memories_fts) VALUES('rebuild');",
            );
        }

        // 同步 FTS 索引（首次创建后需要）
        db.execute_batch(
            "INSERT OR REPLACE INTO memories_fts(rowid, content, tags)
             SELECT id, content, tags FROM memories;",
        )
        .ok(); // 可能为空表，忽略错误

        // scope 列迁移：老库没有 scope 列 → ALTER 补列，并把历史条目
        // （scope=''）归入 tui:local（旧版单用户形态，避免旧数据变成"人人可见"）
        let has_scope: bool = db
            .prepare("PRAGMA table_info(memories)")
            .ok()
            .and_then(|mut stmt| {
                stmt.query_map([], |row| row.get::<_, String>(1))
                    .ok()
                    .map(|rows| rows.filter_map(|r| r.ok()).any(|name| name == "scope"))
            })
            .unwrap_or(false);
        if !has_scope {
            let _ = db.execute(
                "ALTER TABLE memories ADD COLUMN scope TEXT NOT NULL DEFAULT ''",
                [],
            );
            let _ = db.execute(
                "UPDATE memories SET scope = ?1 WHERE scope = ''",
                params![TUI_SCOPE],
            );
        }
        let _ = db.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_memories_scope ON memories(scope);",
        );

        Ok(Self { db })
    }

    // ---- 写入 ----

    /// 存储一条记忆
    pub fn store(&mut self, entry: StoreMemory) -> Result<i64, MemoryError> {
        let now = Utc::now().to_rfc3339();
        let tags_str = entry.tags.join(",");

        // 去重：同作用域 + 同内容已存在 → 不重复插入（返回既有 id，刷新访问计数）
        // 自动入库（每轮问答）会被反复触发同一内容，靠这条拦住堆积
        let existing: Option<i64> = self
            .db
            .query_row(
                "SELECT id FROM memories WHERE scope = ?1 AND content = ?2 ORDER BY id LIMIT 1",
                params![entry.scope, entry.content],
                |row| row.get(0),
            )
            .ok();
        if let Some(id) = existing {
            let _ = self.db.execute(
                "UPDATE memories SET last_accessed = ?1, access_count = access_count + 1 WHERE id = ?2",
                params![now, id],
            );
            return Ok(id);
        }

        // M5：memories 与 FTS 索引双写必须原子 —— 中途失败会留下「有行、无索引」
        // （检索永远搜不到）或半截状态。包一个事务，任一步失败整体回滚。
        let tx = self.db.transaction().map_err(MemoryError::Execute)?;
        tx.execute(
            "INSERT INTO memories (memory_type, content, tags, project, created_at, last_accessed, scope)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                entry.memory_type.as_str(),
                entry.content,
                tags_str,
                entry.project,
                now,
                now,
                entry.scope,
            ],
        )
        .map_err(MemoryError::Execute)?;

        let id = tx.last_insert_rowid();

        // 同步 FTS 索引（同一事务）
        tx.execute(
            "INSERT INTO memories_fts(rowid, content, tags) VALUES (?1, ?2, ?3)",
            params![id, entry.content, tags_str],
        )
        .map_err(MemoryError::Execute)?;
        tx.commit().map_err(MemoryError::Execute)?;

        Ok(id)
    }

    /// 快速记住（简化接口；等价 `remember_scoped(..., TUI_SCOPE)`，保留旧签名兼容调用方）
    pub fn remember(
        &mut self,
        content: &str,
        tags: &[&str],
        project: &str,
    ) -> Result<i64, MemoryError> {
        self.remember_scoped(content, tags, project, TUI_SCOPE)
    }

    /// 快速记住到指定作用域（`scope` 为会话 key，如 `tui:local` / `telegram:123`）
    pub fn remember_scoped(
        &mut self,
        content: &str,
        tags: &[&str],
        project: &str,
        scope: &str,
    ) -> Result<i64, MemoryError> {
        self.store(StoreMemory {
            memory_type: MemoryType::Working,
            content: content.to_string(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
            project: project.to_string(),
            scope: scope.to_string(),
        })
    }

    /// 保留带指定标签的 Working 记忆中最新的 `keep` 条，删除更旧的条目
    ///
    /// 供会话自动落库（`auto,conversation`）做保留上限：这类原始问答
    /// 每回合都会写入，若不设上限，SQLite 与 FTS 索引会无限膨胀。
    /// 只影响同时满足「memory_type=working」且标签精确匹配的条目，
    /// 不会动 `memory` 工具写入的长期记忆。
    ///
    /// 返回删除条数。
    pub fn prune_tagged_working(&mut self, tag: &str, keep: usize) -> Result<usize, MemoryError> {
        let pattern = format!(",{tag},");
        let mut stmt = self
            .db
            .prepare(
                "SELECT id FROM memories
                 WHERE memory_type = ?1 AND instr(',' || tags || ',', ?2) > 0
                 ORDER BY id DESC LIMIT -1 OFFSET ?3",
            )
            .map_err(MemoryError::Prepare)?;
        let ids: Vec<i64> = stmt
            .query_map(
                params![MemoryType::Working.as_str(), pattern, keep as i64],
                |row| row.get(0),
            )
            .map_err(MemoryError::Query)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(MemoryError::Query)?;
        drop(stmt);
        if ids.is_empty() {
            return Ok(0);
        }

        let tx = self.db.transaction().map_err(MemoryError::Execute)?;
        for id in &ids {
            tx.execute("DELETE FROM memories WHERE id = ?1", params![id])
                .map_err(MemoryError::Execute)?;
            tx.execute("DELETE FROM memories_fts WHERE rowid = ?1", params![id])
                .map_err(MemoryError::Execute)?;
        }
        tx.commit().map_err(MemoryError::Execute)?;
        Ok(ids.len())
    }

    // ---- 读取 ----

    /// 通过 ID 获取记忆
    pub fn get(&mut self, id: i64) -> Result<Option<MemoryEntry>, MemoryError> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT id, memory_type, content, tags, project, created_at, last_accessed, access_count, scope
                 FROM memories WHERE id = ?1",
            )
            .map_err(MemoryError::Prepare)?;

        let entry = stmt
            .query_row(params![id], |row| {
                let tags_str: String = row.get(3)?;
                Ok(MemoryEntry {
                    id: row.get(0)?,
                    memory_type: MemoryType::from_str(&row.get::<_, String>(1)?)
                        .unwrap_or(MemoryType::Working),
                    content: row.get(2)?,
                    tags: tags_str
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                    project: row.get(4)?,
                    created_at: row.get(5)?,
                    last_accessed: row.get(6)?,
                    access_count: row.get::<_, i64>(7)? as u64,
                    scope: row.get(8)?,
                })
            })
            .ok();

        // 更新访问计数
        if entry.is_some() {
            self.db
                .execute(
                    "UPDATE memories SET access_count = access_count + 1, last_accessed = ?1 WHERE id = ?2",
                    params![Utc::now().to_rfc3339(), id],
                )
                .map_err(MemoryError::Execute)?;
        }

        Ok(entry)
    }

    // ---- 搜索 ----

    /// 全文搜索记忆。
    ///
    /// simple 扩展可用时走 jieba_query()（词级分词 + 拼音命中），否则回退
    /// 默认 MATCH。查询前做保留字/通配符清理，防 FTS5 语法炸与语义漂移。
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<MemoryEntry>, MemoryError> {
        self.search_in_scope(None, query, limit)
    }

    /// 限定作用域的全文搜索（会话召回用：只能看到自己 scope 的记忆）
    ///
    /// 多用户场景（gateway 渠道）下不同用户/会话的 scope 互不可见，避免串记忆。
    pub fn search_scoped(
        &self,
        scope: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        self.search_in_scope(Some(scope), query, limit)
    }

    fn search_in_scope(
        &self,
        scope: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        let cleaned = query.trim();
        if cleaned.is_empty() {
            return Ok(Vec::new());
        }
        // 扩展不可用时兜底：剥掉 FTS5 保留字符，避免裸 MATCH 语法错误
        let safe_q: String = cleaned
            .chars()
            .filter(|c| !matches!(c, '"' | '*' | '(' | ')' | '^' | ':' | '{' | '}' | '[' | ']'))
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");

        // 多取一倍候选（limit*2）给「相对阈值 + access_count 加权」后筛掉再截断
        let fetch_limit = (limit.saturating_mul(2)).max(limit) as i64;

        // 优先 jieba_query（simple 扩展），失败回退 sanitize 后的裸 MATCH；
        // 第 10 列 bm25(memories_fts) 用于相关度阈值与排序（越小越相关，负数）
        let (jieba_sql, plain_sql) = if scope.is_some() {
            (
                "SELECT m.id, m.memory_type, m.content, m.tags, m.project,
                        m.created_at, m.last_accessed, m.access_count, m.scope,
                        bm25(memories_fts) AS bm25_score
                 FROM memories_fts f
                 JOIN memories m ON f.rowid = m.id
                 WHERE memories_fts MATCH jieba_query(?1) AND m.scope = ?3
                 ORDER BY bm25_score ASC
                 LIMIT ?2",
                "SELECT m.id, m.memory_type, m.content, m.tags, m.project,
                        m.created_at, m.last_accessed, m.access_count, m.scope,
                        bm25(memories_fts) AS bm25_score
                 FROM memories_fts f
                 JOIN memories m ON f.rowid = m.id
                 WHERE memories_fts MATCH ?1 AND m.scope = ?3
                 ORDER BY bm25_score ASC
                 LIMIT ?2",
            )
        } else {
            (
                "SELECT m.id, m.memory_type, m.content, m.tags, m.project,
                        m.created_at, m.last_accessed, m.access_count, m.scope,
                        bm25(memories_fts) AS bm25_score
                 FROM memories_fts f
                 JOIN memories m ON f.rowid = m.id
                 WHERE memories_fts MATCH jieba_query(?1)
                 ORDER BY bm25_score ASC
                 LIMIT ?2",
                "SELECT m.id, m.memory_type, m.content, m.tags, m.project,
                        m.created_at, m.last_accessed, m.access_count, m.scope,
                        bm25(memories_fts) AS bm25_score
                 FROM memories_fts f
                 JOIN memories m ON f.rowid = m.id
                 WHERE memories_fts MATCH ?1
                 ORDER BY bm25_score ASC
                 LIMIT ?2",
            )
        };
        let stmts: [&str; 2] = [jieba_sql, plain_sql];

        let mut scored: Vec<(MemoryEntry, f64)> = Vec::new();
        for sql in &stmts {
            let Ok(mut stmt) = self.db.prepare(sql) else {
                continue; // jieba_query 不存在（扩展未加载）→ 落到下一条兜底 SQL
            };
            let rows = match scope {
                Some(s) => stmt.query_map(params![safe_q, fetch_limit, s], Self::map_scored),
                None => stmt.query_map(params![safe_q, fetch_limit], Self::map_scored),
            };
            match rows {
                Ok(iter) => {
                    scored = collect_ok(iter, "memory search");
                    break; // 执行成功即以该层结果为准（jieba 命中或零命中都不再降级）
                }
                Err(_) => continue, // 执行异常（扩展中途失效等）→ 试兜底 SQL
            }
        }

        let mut entries: Vec<MemoryEntry> = Self::rank_scored(scored, limit);

        // 中文兜底：simple 扩展不可用时 unicode61 把整段中文当一个 token（中文查询 0 命中）。
        // FTS 零命中且查询含非 ASCII 字符 → 退回 LIKE 子串匹配（全表扫，个人库可接受）。
        if entries.is_empty() && cleaned.chars().any(|c| !c.is_ascii()) {
            let escaped = cleaned
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            let pattern = format!("%{escaped}%");
            let (sql, scoped) = if scope.is_some() {
                (
                    "SELECT id, memory_type, content, tags, project, created_at, last_accessed, access_count, scope
                     FROM memories WHERE content LIKE ?1 ESCAPE '\\' AND scope = ?2
                     ORDER BY last_accessed DESC LIMIT ?3",
                    true,
                )
            } else {
                (
                    "SELECT id, memory_type, content, tags, project, created_at, last_accessed, access_count, scope
                     FROM memories WHERE content LIKE ?1 ESCAPE '\\'
                     ORDER BY last_accessed DESC LIMIT ?2",
                    false,
                )
            };
            if let Ok(mut stmt) = self.db.prepare(sql) {
                let rows = if scoped {
                    stmt.query_map(
                        params![pattern, scope.unwrap_or(""), limit as i64],
                        Self::map_entry,
                    )
                } else {
                    stmt.query_map(params![pattern, limit as i64], Self::map_entry)
                };
                if let Ok(iter) = rows {
                    entries = collect_ok(iter, "memory search (LIKE)");
                }
            }
        }

        Ok(entries)
    }

    /// 对 bm25 命中的 `(entry, bm25)` 做阈值过滤 + 排序：
    ///
    /// - 相关度 `rel = -bm25`（越大越相关；bm25 为负值）
    /// - 相对阈值：`rel` 明显弱于最佳命中（`< best * RECALL_RELATIVE_FLOOR`）→ 丢弃
    /// - 最终分 = `rel + 0.05 * ln(1 + access_count)`（访问频次作小幅加权）
    /// - 按最终分降序取前 `limit` 条
    fn rank_scored(scored: Vec<(MemoryEntry, f64)>, limit: usize) -> Vec<MemoryEntry> {
        if scored.is_empty() {
            return Vec::new();
        }
        let best = scored.iter().map(|(_, b)| -b).fold(0.0_f64, f64::max);
        let floor = best * RECALL_RELATIVE_FLOOR;
        let mut kept: Vec<(MemoryEntry, f64)> = scored
            .into_iter()
            .filter(|(_, b)| -b >= floor)
            .map(|(e, b)| {
                let rel = -b;
                let final_score = rel + 0.05 * ((1 + e.access_count) as f64).ln();
                (e, final_score)
            })
            .collect();
        kept.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        kept.into_iter().take(limit).map(|(e, _)| e).collect()
    }

    /// 按类型列出记忆
    pub fn list(
        &self,
        memory_type: Option<MemoryType>,
        project: &str,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        let (sql, type_filter) = if memory_type.is_some() {
            ("SELECT id, memory_type, content, tags, project, created_at, last_accessed, access_count, scope
              FROM memories WHERE project = ?1 AND memory_type = ?2
              ORDER BY last_accessed DESC LIMIT ?3", true)
        } else {
            ("SELECT id, memory_type, content, tags, project, created_at, last_accessed, access_count, scope
              FROM memories WHERE project = ?1
              ORDER BY last_accessed DESC LIMIT ?2", false)
        };

        let mut stmt = self.db.prepare(sql).map_err(MemoryError::Prepare)?;

        let rows = if type_filter {
            let mtype = memory_type.unwrap();
            stmt.query_map(
                params![project, mtype.as_str(), limit as i64],
                Self::map_entry,
            )?
        } else {
            stmt.query_map(params![project, limit as i64], Self::map_entry)?
        };
        let entries = collect_ok(rows, "memory list");

        Ok(entries)
    }

    // ---- 删除 ----

    /// 删除记忆
    pub fn delete(&mut self, id: i64) -> Result<bool, MemoryError> {
        let affected = self
            .db
            .execute("DELETE FROM memories WHERE id = ?1", params![id])
            .map_err(MemoryError::Execute)?;

        // 同步 FTS
        self.db
            .execute("DELETE FROM memories_fts WHERE rowid = ?1", params![id])
            .ok();

        Ok(affected > 0)
    }

    /// 更新一条记忆的内容（SQLite 侧此前只有 store/delete，没有 update）
    ///
    /// 同步 FTS 索引（删旧插新）；保留 memory_type / tags / project / scope。
    /// 返回是否命中并更新。
    pub fn update(&mut self, id: i64, content: &str) -> Result<bool, MemoryError> {
        // 旧值必须先读出：memories_fts 是外部内容表（content=memories），
        // 删索引必须用 FTS5 的 'delete' 指令并带上旧的 content/tags，
        // 直接 DELETE 索引行不会被删除（旧词会继续命中）。
        let old: Option<(String, String)> = self
            .db
            .query_row(
                "SELECT content, tags FROM memories WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        let Some((old_content, tags)) = old else {
            return Ok(false);
        };

        // M5：主表 UPDATE + FTS 删旧插新必须原子（否则索引与正文永久不一致）
        let tx = self.db.transaction().map_err(MemoryError::Execute)?;
        tx.execute(
            "UPDATE memories SET content = ?1, last_accessed = ?2 WHERE id = ?3",
            params![content, Utc::now().to_rfc3339(), id],
        )
        .map_err(MemoryError::Execute)?;
        // 删旧索引（'delete' 指令 + 旧列值）→ 插新索引
        tx.execute(
            "INSERT INTO memories_fts(memories_fts, rowid, content, tags) VALUES ('delete', ?1, ?2, ?3)",
            params![id, old_content, tags],
        )
        .map_err(MemoryError::Execute)?;
        tx.execute(
            "INSERT INTO memories_fts(rowid, content, tags) VALUES (?1, ?2, ?3)",
            params![id, content, tags],
        )
        .map_err(MemoryError::Execute)?;
        tx.commit().map_err(MemoryError::Execute)?;
        Ok(true)
    }

    /// 删除某作用域的全部记忆（`/memory forget`）；返回删除条数，并重建 FTS 索引
    pub fn delete_by_scope(&mut self, scope: &str) -> Result<usize, MemoryError> {
        let n = self
            .db
            .execute("DELETE FROM memories WHERE scope = ?1", params![scope])
            .map_err(MemoryError::Execute)?;
        if n > 0 {
            // 外部内容表：删完行后整体 rebuild 索引，保证不残留旧索引条目
            let _ = self
                .db
                .execute_batch("INSERT INTO memories_fts(memories_fts) VALUES('rebuild');");
        }
        Ok(n)
    }

    // ---- 统计 ----

    /// 记忆总数
    pub fn count(&self, project: &str) -> Result<u64, MemoryError> {
        self.db
            .query_row(
                "SELECT COUNT(*) FROM memories WHERE project = ?1",
                params![project],
                |row| row.get::<_, i64>(0),
            )
            .map(|c| c as u64)
            .map_err(MemoryError::Query)
    }

    /// 最近 N 条记忆
    pub fn recent(&self, project: &str, n: usize) -> Result<Vec<MemoryEntry>, MemoryError> {
        self.list(None, project, n)
    }

    // ---- 辅助 ----

    /// 带 bm25 分值的行映射（第 10 列；search_in_scope 的排序查询专用）
    fn map_scored(row: &rusqlite::Row) -> rusqlite::Result<(MemoryEntry, f64)> {
        let bm25: f64 = row.get(9)?;
        Ok((Self::map_entry(row)?, bm25))
    }

    fn map_entry(row: &rusqlite::Row) -> rusqlite::Result<MemoryEntry> {
        let tags_str: String = row.get(3)?;
        Ok(MemoryEntry {
            id: row.get(0)?,
            memory_type: MemoryType::from_str(&row.get::<_, String>(1)?)
                .unwrap_or(MemoryType::Working),
            content: row.get(2)?,
            tags: tags_str
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            project: row.get(4)?,
            created_at: row.get(5)?,
            last_accessed: row.get(6)?,
            access_count: row.get::<_, i64>(7)? as u64,
            scope: row.get(8)?,
        })
    }

    // ============================================================
    // 用户画像（user_profile 表 + USER.md 文件）
    // ============================================================

    /// 加载用户画像
    pub fn load_profile(&self) -> Result<UserProfile, MemoryError> {
        let mut p = UserProfile::default();

        // 从 SQLite 读取
        p.preferred_languages = self
            .db
            .query_row(
                "SELECT value FROM user_profile WHERE key='preferred_languages'",
                [],
                |r| r.get(0),
            )
            .unwrap_or_default();
        p.common_tasks = self
            .db
            .query_row(
                "SELECT value FROM user_profile WHERE key='common_tasks'",
                [],
                |r| r.get(0),
            )
            .unwrap_or_default();
        p.expertise_level = self
            .db
            .query_row(
                "SELECT value FROM user_profile WHERE key='expertise_level'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap_or_else(|_| "中级".into());
        p.interaction_style = self
            .db
            .query_row(
                "SELECT value FROM user_profile WHERE key='interaction_style'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap_or_else(|_| "混合".into());
        p.skill_preferences = self
            .db
            .query_row(
                "SELECT value FROM user_profile WHERE key='skill_preferences'",
                [],
                |r| r.get(0),
            )
            .unwrap_or_default();
        p.session_count = self
            .db
            .query_row(
                "SELECT value FROM user_profile WHERE key='session_count'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as u32;
        p.total_messages = self
            .db
            .query_row(
                "SELECT value FROM user_profile WHERE key='total_messages'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as u32;

        Ok(p)
    }

    /// 保存用户画像（SQLite + USER.md 文件）
    /// 如果 `max_chars` > 0，USER.md 超出时自动截断
    pub fn save_profile(
        &self,
        profile: &UserProfile,
        user_md_path: Option<&std::path::Path>,
    ) -> Result<(), MemoryError> {
        self.save_profile_with_limit(profile, user_md_path, 0)
    }

    /// 保存用户画像，带字数限制
    pub fn save_profile_with_limit(
        &self,
        profile: &UserProfile,
        user_md_path: Option<&std::path::Path>,
        max_chars: usize,
    ) -> Result<(), MemoryError> {
        let upsert = "INSERT INTO user_profile (key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=?2";
        self.db.execute(
            upsert,
            params!["preferred_languages", &profile.preferred_languages],
        )?;
        self.db
            .execute(upsert, params!["common_tasks", &profile.common_tasks])?;
        self.db
            .execute(upsert, params!["expertise_level", &profile.expertise_level])?;
        self.db.execute(
            upsert,
            params!["interaction_style", &profile.interaction_style],
        )?;
        self.db.execute(
            upsert,
            params!["skill_preferences", &profile.skill_preferences],
        )?;
        self.db.execute(
            upsert,
            params!["session_count", &profile.session_count.to_string()],
        )?;
        self.db.execute(
            upsert,
            params!["total_messages", &profile.total_messages.to_string()],
        )?;

        // 同步到 USER.md 文件（用户可编辑）
        if let Some(path) = user_md_path {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let content = format!(
                "# 用户画像

> ⚠ 此文件可手动编辑，AI 也会自动更新。

## 基础信息

- 常用语言/框架: {}
- 常见任务: {}
- 用户水平: {}
- 交互风格: {}
- 偏好技能: {}
- 会话次数: {}
- 消息总数: {}
- 最后更新: {}
",
                profile.preferred_languages,
                profile.common_tasks,
                profile.expertise_level,
                profile.interaction_style,
                profile.skill_preferences,
                profile.session_count,
                profile.total_messages,
                chrono::Utc::now().to_rfc3339(),
            );
            // 字数限制：超出时保留前半部分（关键信息）+ 截断后半部分
            if max_chars > 0 && content.len() > max_chars {
                let trunc: String = content.chars().take(max_chars).collect();
                let _ = std::fs::write(path, &trunc);
            } else {
                let _ = std::fs::write(path, content);
            }
        }

        Ok(())
    }

    // ============================================================
    // 会话消息持久化（替代 session.json）
    // ============================================================

    /// 保存会话消息到数据库
    pub fn save_session_messages(
        &self,
        session_id: &str,
        messages: &[crate::tui::Message],
    ) -> Result<(), MemoryError> {
        // M4：DELETE + 逐条 INSERT 必须在同一事务里 —— 中途失败原本会留下「旧数据
        // 已删、新数据只写了一半」的会话记录，--resume 时读到残缺上下文。
        let tx = self
            .db
            .unchecked_transaction()
            .map_err(MemoryError::Execute)?;
        tx.execute(
            "DELETE FROM session_messages WHERE session_id = ?1",
            params![session_id],
        )
        .map_err(MemoryError::Execute)?;

        let now = chrono::Utc::now().to_rfc3339();
        for (i, msg) in messages.iter().enumerate() {
            let role_str = match msg.role {
                crate::tui::Role::User => "user",
                crate::tui::Role::Assistant => "assistant",
                crate::tui::Role::System => "system",
            };
            tx.execute(
                "INSERT INTO session_messages (session_id, round, role, content, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![session_id, i as u32, role_str, msg.content, now],
            )
            .map_err(MemoryError::Execute)?;
        }
        tx.commit().map_err(MemoryError::Execute)?;
        Ok(())
    }

    /// 从数据库加载最近的会话消息（按 session_id）
    pub fn load_session_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::tui::Message>, MemoryError> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT role, content FROM session_messages
             WHERE session_id = ?1
             ORDER BY round ASC",
            )
            .map_err(MemoryError::Execute)?;

        let messages = stmt
            .query_map(params![session_id], |row| {
                let role_str: String = row.get(0)?;
                let content: String = row.get(1)?;
                let role = match role_str.as_str() {
                    "user" => crate::tui::Role::User,
                    "assistant" => crate::tui::Role::Assistant,
                    _ => crate::tui::Role::System,
                };
                Ok(crate::tui::Message {
                    role,
                    content,
                    tool_output: None,
                })
            })
            .map_err(MemoryError::Execute)?
            .filter_map(|r| r.ok())
            .collect();

        Ok(messages)
    }

    /// 获取最新会话的 session_id
    pub fn latest_session_id(&self) -> Result<Option<String>, MemoryError> {
        let result = self.db.query_row(
            "SELECT session_id FROM session_messages
             ORDER BY rowid DESC LIMIT 1",
            [],
            |row| row.get(0),
        );
        match result {
            Ok(id) => Ok(Some(id)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(MemoryError::Execute(e)),
        }
    }
}

// ---------------------------------------------------------------------------
// 用户画像结构体
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct UserProfile {
    pub preferred_languages: String,
    pub common_tasks: String,
    pub expertise_level: String,
    pub interaction_style: String,
    pub skill_preferences: String,
    pub session_count: u32,
    pub total_messages: u32,
}

impl Default for UserProfile {
    fn default() -> Self {
        Self {
            preferred_languages: String::new(),
            common_tasks: String::new(),
            expertise_level: "中级".into(),
            interaction_style: "混合".into(),
            skill_preferences: String::new(),
            session_count: 0,
            total_messages: 0,
        }
    }
}

impl UserProfile {
    /// 生成画像摘要（注入 Context 用）
    pub fn summarize(&self) -> String {
        let mut parts = vec!["📊 用户画像".to_string()];
        if !self.preferred_languages.is_empty() {
            parts.push(format!("  常用语言/框架: {}", self.preferred_languages));
        }
        if !self.common_tasks.is_empty() {
            parts.push(format!("  常见任务: {}", self.common_tasks));
        }
        parts.push(format!(
            "  用户水平: {} · 交互风格: {}",
            self.expertise_level, self.interaction_style
        ));
        if !self.skill_preferences.is_empty() {
            parts.push(format!("  偏好技能: {}", self.skill_preferences));
        }
        parts.push(format!(
            "  会话 {} 次 · 共 {} 条消息",
            self.session_count, self.total_messages
        ));
        parts.join("\n")
    }
}

// ---------------------------------------------------------------------------
// 存储接口
// ---------------------------------------------------------------------------

/// 存储一条记忆的参数
pub struct StoreMemory {
    pub memory_type: MemoryType,
    pub content: String,
    pub tags: Vec<String>,
    pub project: String,
    /// 作用域（会话 key，见 [`MemoryEntry::scope`]）
    pub scope: String,
}

// ---------------------------------------------------------------------------
// 错误类型
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("打开数据库失败: {0}")]
    Open(rusqlite::Error),
    #[error("数据库执行失败: {0}")]
    Execute(rusqlite::Error),
    #[error("SQL 准备失败: {0}")]
    Prepare(rusqlite::Error),
    #[error("查询失败: {0}")]
    Query(#[from] rusqlite::Error),
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_memory() -> (tempfile::TempDir, MemorySystem) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("memory.db");
        let ms = MemorySystem::open(&path).unwrap();
        (tmp, ms)
    }

    #[test]
    fn test_prune_tagged_working_keeps_newest() {
        let (_tmp, mut ms) = setup_memory();
        for i in 0..5 {
            ms.remember(&format!("auto-{i}"), &["auto", "conversation"], "rhermes")
                .unwrap();
        }
        ms.remember("manual", &["manual"], "rhermes").unwrap();

        let removed = ms.prune_tagged_working("auto", 2).unwrap();
        assert_eq!(removed, 3, "应删除最旧的 3 条 auto 记忆");

        let all = ms.list(None, "rhermes", 100).unwrap();
        let autos: Vec<&str> = all
            .iter()
            .filter(|e| e.tags.iter().any(|t| t == "auto"))
            .map(|e| e.content.as_str())
            .collect();
        assert_eq!(autos.len(), 2, "auto 只应保留最新 2 条: {autos:?}");
        assert!(autos.iter().any(|c| *c == "auto-4"));
        assert!(autos.iter().any(|c| *c == "auto-3"));
        assert!(
            all.iter().any(|e| e.content == "manual"),
            "非 auto 标签的记忆不应被清理"
        );
    }

    #[test]
    fn test_store_and_get() {
        let (_tmp, mut ms) = setup_memory();
        let id = ms
            .remember("Rust 的所有权系统", &["rust", "memory"], "rhermes")
            .unwrap();
        assert!(id > 0);

        let entry = ms.get(id).unwrap().unwrap();
        assert_eq!(entry.content, "Rust 的所有权系统");
        assert!(entry.tags.contains(&"rust".to_string()));
    }

    #[test]
    fn test_search() {
        let (_tmp, mut ms) = setup_memory();
        ms.remember("Rust 的所有权系统", &["rust"], "rhermes")
            .unwrap();
        ms.remember("tokio 异步运行时", &["rust", "async"], "rhermes")
            .unwrap();
        ms.remember("SQLite 数据库", &["database"], "rhermes")
            .unwrap();

        let results = ms.search("rust", 10).unwrap();
        assert_eq!(results.len(), 2); // 前两条包含 rust
    }

    #[test]
    fn test_search_no_results() {
        let (_tmp, ms) = setup_memory();
        let results = ms.search("nonexistent", 10).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn test_search_chinese_word() {
        let (_tmp, mut ms) = setup_memory();
        ms.remember("513530港股通红利ETF做T策略，三层网格", &[], "rhermes")
            .unwrap();
        ms.remember("588000科创50ETF趋势跟踪", &[], "rhermes")
            .unwrap();

        // 关键验证：搜任意词（"网格"）必须命中整句记忆（旧 unicode61 tokenizer 下为 0 命中）。
        // 无扩展环境（CI 无 vendor/simple）时 unicode61 仍是 0 命中——此时只验证不 panic。
        let results = ms.search("网格", 10).unwrap();
        if std::path::Path::new("vendor/simple").exists() {
            assert_eq!(results.len(), 1);
            assert!(results[0].content.contains("513530"));
        } else {
            let _ = results; // 无扩展：保持旧行为即可
        }
    }

    #[test]
    fn test_search_pinyin() {
        let (_tmp, mut ms) = setup_memory();
        ms.remember("王奋金负责记忆检索模块", &[], "rhermes")
            .unwrap();

        // 拼音首字母命中
        let abbr = ms.search("wfj", 10).unwrap();
        // 全拼命中
        let full = ms.search("wangfenjin", 10).unwrap();
        // simple 扩展加载成功时两者都应命中；未加载（CI 无扩展）则跳过断言
        if std::path::Path::new("vendor/simple").exists() {
            assert!(!abbr.is_empty(), "拼音首字母 wfj 应命中含'王'的记忆");
            assert!(!full.is_empty(), "全拼 wangfenjin 应命中含'王'的记忆");
        } else {
            let _ = (abbr, full); // 无扩展环境（CI）不校验拼音
        }
    }

    #[test]
    fn test_search_english_substring_word() {
        let (_tmp, mut ms) = setup_memory();
        ms.remember("tokio runtime scheduling", &[], "rhermes")
            .unwrap();

        // 整词命中
        assert_eq!(ms.search("tokio", 10).unwrap().len(), 1);
        // simple 的 jieba_query() 把纯英文前缀生成 prefix 查询（输入即搜），
        // "toki" 前缀命中 "tokio" 是预期设计行为；无扩展时 unicode61 词级索引为空
        let prefix = ms.search("toki", 10).unwrap();
        if std::path::Path::new("vendor/simple").exists() {
            assert_eq!(prefix.len(), 1);
        } else {
            assert!(prefix.is_empty());
        }
    }

    #[test]
    fn test_search_fts_syntax_injection_safe() {
        let (_tmp, mut ms) = setup_memory();
        ms.remember("网格交易策略笔记", &[], "rhermes").unwrap();
        // FTS5 保留字符不应炸查询（裸 MATCH 遇 `"网格"` 会语法错误）
        let r1 = ms.search("\"网格\"", 10);
        let r2 = ms.search("网格 OR 异步", 10);
        assert!(r1.is_ok());
        assert!(r2.is_ok());
    }

    #[test]
    fn test_search_empty_query() {
        let (_tmp, ms) = setup_memory();
        assert!(ms.search("", 10).unwrap().is_empty());
        assert!(ms.search("   ", 10).unwrap().is_empty());
    }

    #[test]
    fn test_delete() {
        let (_tmp, mut ms) = setup_memory();
        let id = ms.remember("测试内容", &["test"], "rhermes").unwrap();

        assert!(ms.delete(id).unwrap());
        assert!(ms.get(id).unwrap().is_none());
    }

    #[test]
    fn test_list_by_type() {
        let (_tmp, mut ms) = setup_memory();

        ms.store(StoreMemory {
            memory_type: MemoryType::Working,
            content: "工作记忆".into(),
            tags: vec![],
            project: "rhermes".into(),
            scope: TUI_SCOPE.into(),
        })
        .unwrap();

        ms.store(StoreMemory {
            memory_type: MemoryType::LongTerm,
            content: "长期记忆".into(),
            tags: vec![],
            project: "rhermes".into(),
            scope: TUI_SCOPE.into(),
        })
        .unwrap();

        let working = ms.list(Some(MemoryType::Working), "rhermes", 10).unwrap();
        assert_eq!(working.len(), 1);
        assert_eq!(working[0].content, "工作记忆");

        let longterm = ms.list(Some(MemoryType::LongTerm), "rhermes", 10).unwrap();
        assert_eq!(longterm.len(), 1);
    }

    #[test]
    fn test_count() {
        let (_tmp, mut ms) = setup_memory();
        ms.remember("记忆1", &[], "rhermes").unwrap();
        ms.remember("记忆2", &[], "rhermes").unwrap();
        ms.remember("记忆3", &[], "other").unwrap();

        assert_eq!(ms.count("rhermes").unwrap(), 2);
        assert_eq!(ms.count("other").unwrap(), 1);
    }

    #[test]
    fn test_recent() {
        let (_tmp, mut ms) = setup_memory();
        for i in 0..5 {
            ms.remember(&format!("测试记忆{i}"), &[], "rhermes")
                .unwrap();
        }

        let recent = ms.recent("rhermes", 3).unwrap();
        assert_eq!(recent.len(), 3);
        for entry in &recent {
            assert!(entry.content.starts_with("测试记忆"));
        }
    }

    #[test]
    fn test_access_count_increments() {
        let (_tmp, mut ms) = setup_memory();
        let id = ms.remember("高频记忆", &[], "rhermes").unwrap();

        // get() 返回更新前的值，执行 3 次后数据库里是 3
        ms.get(id).unwrap(); // 第1次: 读0，写1
        ms.get(id).unwrap(); // 第2次: 读1，写2
        let entry = ms.get(id).unwrap().unwrap(); // 第3次: 读2，写3，返回2
        assert_eq!(entry.access_count, 2); // 返回更新前的计数值
        // 再读一次验证数据库已更新
        let entry2 = ms.get(id).unwrap().unwrap();
        assert_eq!(entry2.access_count, 3);
    }

    #[test]
    fn test_memory_type_conversion() {
        assert_eq!(MemoryType::from_str("session"), Some(MemoryType::Session));
        assert_eq!(MemoryType::from_str("working"), Some(MemoryType::Working));
        assert_eq!(
            MemoryType::from_str("long_term"),
            Some(MemoryType::LongTerm)
        );
        assert_eq!(MemoryType::from_str("invalid"), None);
    }

    // ---- scope 隔离（多用户不串记忆）----

    #[test]
    fn test_search_scoped_only_returns_own_scope() {
        let (_tmp, mut ms) = setup_memory();
        // 用 ASCII 单词（不依赖 simple 扩展的中文分词；无扩展环境也能跑）
        ms.remember_scoped("alphaword memory for user one", &[], "rhermes", "telegram:1001")
            .unwrap();
        ms.remember_scoped("alphaword memory for user two", &[], "rhermes", "telegram:2002")
            .unwrap();

        let a = ms.search_scoped("telegram:1001", "alphaword", 10).unwrap();
        assert_eq!(a.len(), 1, "A 只能搜到自己作用域的记忆: {a:?}");
        assert!(a[0].content.contains("user one"));
        assert_eq!(a[0].scope, "telegram:1001");

        let b = ms.search_scoped("telegram:2002", "alphaword", 10).unwrap();
        assert_eq!(b.len(), 1);
        assert!(b[0].content.contains("user two"));

        // 没有该作用域的记忆 → 空
        assert!(ms.search_scoped("qq:9999", "alphaword", 10).unwrap().is_empty());
    }

    #[test]
    fn test_search_global_still_sees_all_scopes() {
        let (_tmp, mut ms) = setup_memory();
        ms.remember_scoped("sharedtoken one", &[], "rhermes", "telegram:1").unwrap();
        ms.remember_scoped("sharedtoken two", &[], "rhermes", "telegram:2").unwrap();
        assert_eq!(ms.search("sharedtoken", 10).unwrap().len(), 2, "全局 search 保持旧语义");
    }

    #[test]
    fn test_legacy_db_migration_backfills_scope() {
        // 造一个没有 scope 列的旧库 → open 后自动 ALTER + 回填 tui:local
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("legacy.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE memories (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    memory_type TEXT NOT NULL,
                    content TEXT NOT NULL,
                    tags TEXT NOT NULL DEFAULT '',
                    project TEXT NOT NULL DEFAULT '',
                    created_at TEXT NOT NULL,
                    last_accessed TEXT NOT NULL,
                    access_count INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO memories (memory_type, content, tags, project, created_at, last_accessed)
                VALUES ('working', 'oldlegacy memory item', '', 'rhermes', '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z');",
            )
            .unwrap();
        }
        let ms = MemorySystem::open(&path).unwrap();
        let hits = ms.search_scoped(TUI_SCOPE, "oldlegacy", 10).unwrap();
        assert_eq!(hits.len(), 1, "旧条目应回填到 tui:local 且可被该作用域召回: {hits:?}");
        assert_eq!(hits[0].scope, TUI_SCOPE);
        // 其他作用域看不到旧条目
        assert!(ms.search_scoped("telegram:123", "oldlegacy", 10).unwrap().is_empty());
    }

    // ---- 去重 / 更新 / 中文 LIKE 兜底 ----

    #[test]
    fn test_store_dedupes_same_scope_and_content() {
        let (_tmp, mut ms) = setup_memory();
        let id1 = ms
            .remember_scoped("dedupe phrase alpha", &[], "rhermes", "chat:1")
            .unwrap();
        let id2 = ms
            .remember_scoped("dedupe phrase alpha", &[], "rhermes", "chat:1")
            .unwrap();
        assert_eq!(id1, id2, "同作用域同内容应复用既有 id");
        assert_eq!(ms.list(None, "rhermes", 10).unwrap().len(), 1, "不应重复插入");

        // 不同作用域同内容 → 各自独立（不串）
        let id3 = ms
            .remember_scoped("dedupe phrase alpha", &[], "rhermes", "chat:2")
            .unwrap();
        assert_ne!(id1, id3);
        assert_eq!(ms.list(None, "rhermes", 10).unwrap().len(), 2);
    }

    #[test]
    fn test_update_memory_syncs_fts() {
        let (_tmp, mut ms) = setup_memory();
        let id = ms
            .remember_scoped("oldword content alpha", &["t1"], "rhermes", "chat:1")
            .unwrap();
        assert!(ms.update(id, "newword content beta").unwrap());

        let entry = ms.get(id).unwrap().expect("条目仍应存在");
        assert_eq!(entry.content, "newword content beta");
        assert_eq!(entry.tags, vec!["t1".to_string()], "tags 应保留");
        assert_eq!(entry.scope, "chat:1", "scope 应保留");

        // FTS 同步：新词可搜到，旧词搜不到
        assert_eq!(ms.search_scoped("chat:1", "newword", 10).unwrap().len(), 1);
        assert!(ms.search_scoped("chat:1", "oldword", 10).unwrap().is_empty());

        // 不存在的 id → false
        assert!(!ms.update(999999, "nope").unwrap());
    }

    #[test]
    fn test_chinese_like_fallback_without_simple_ext() {
        let (_tmp, mut ms) = setup_memory();
        ms.remember_scoped("513530港股通红利ETF做T策略，三层网格", &[], "rhermes", "chat:1")
            .unwrap();
        ms.remember_scoped("另一条中文记忆：网格交易", &[], "rhermes", "chat:2")
            .unwrap();

        // 有 simple 扩展时走 FTS 命中；没有时退回 LIKE 子串 —— 两种环境都应命中本作用域那条
        let hits = ms.search_scoped("chat:1", "网格", 10).unwrap();
        assert_eq!(hits.len(), 1, "中文查询应命中本作用域记忆: {hits:?}");
        assert!(hits[0].content.contains("513530"));
        assert!(hits[0].content.contains("网格"));
    }

    // ---- 文件型记忆注入（按 scope 隔离）----

    #[test]
    fn test_memory_md_section_includes_user_and_memory_files() {
        let dir = tempfile::tempdir().unwrap();
        // 空目录 → 空串
        assert!(memory_md_section(dir.path(), TUI_SCOPE).is_empty());

        std::fs::write(dir.path().join("USER.md"), "用户偏好简洁回复\n").unwrap();
        std::fs::write(dir.path().join("MEMORY.md"), "项目用 pytest\n").unwrap();
        // 旧全局文件属于 tui:local（向后兼容）
        let section = memory_md_section(dir.path(), TUI_SCOPE);
        assert!(section.contains("## 持久记忆（跨会话保留）"), "应含 USER.md 段: {section}");
        assert!(section.contains("用户偏好简洁回复"));
        assert!(section.contains("## 笔记记忆"), "应含 MEMORY.md 段: {section}");
        assert!(section.contains("项目用 pytest"));

        // 空白内容文件 → 不产生空段
        std::fs::write(dir.path().join("USER.md"), "   \n").unwrap();
        let section = memory_md_section(dir.path(), TUI_SCOPE);
        assert!(!section.contains("持久记忆"), "空白 USER.md 不应成段: {section}");
        assert!(section.contains("笔记记忆"));
    }

    /// S2：scope → 目录名必须可落在文件系统里，且不同 scope 不撞名
    #[test]
    fn test_scope_dir_name_is_filesystem_safe_and_unique() {
        let name = scope_dir_name("telegram:123456");
        assert!(!name.contains(':'), "不得保留 ':'：{name}");
        assert!(!name.contains('/') && !name.contains('\\'), "不得含路径分隔符：{name}");
        assert!(!name.contains('*') && !name.contains('?') && !name.contains('|'));
        assert!(name.starts_with("telegram%3A123456"), "可读前缀应保留：{name}");

        // 不同 scope → 不同目录名（含大小写折叠场景）
        assert_ne!(scope_dir_name("telegram:123"), scope_dir_name("telegram:124"));
        assert_ne!(scope_dir_name("Telegram:123"), scope_dir_name("telegram:123"));
        assert_ne!(scope_dir_name("wechat:a/b"), scope_dir_name("wechat:a_b"));
        assert_ne!(scope_dir_name(".."), scope_dir_name("."));
        // 同一 scope 稳定
        assert_eq!(scope_dir_name("tui:local"), scope_dir_name("tui:local"));
        // 产物永远不是 "." / ".."
        for s in ["", ".", "..", "/", "\\", "a b"] {
            let n = scope_dir_name(s);
            assert!(!n.is_empty() && n != "." && n != "..", "scope={s:?} → {n}");
        }
    }

    /// S2：两个微信会话的文件型记忆互不可见
    #[test]
    fn test_file_memory_isolated_per_scope() {
        let dir = tempfile::tempdir().unwrap();
        let (a_user, a_memory) = scoped_memory_files(dir.path(), "wechat:userA");
        let (b_user, b_memory) = scoped_memory_files(dir.path(), "wechat:userB");
        std::fs::create_dir_all(a_user.parent().unwrap()).unwrap();
        std::fs::create_dir_all(b_user.parent().unwrap()).unwrap();
        std::fs::write(&a_user, "A 的画像\n").unwrap();
        std::fs::write(&a_memory, "A 的笔记\n").unwrap();
        std::fs::write(&b_user, "B 的画像\n").unwrap();
        std::fs::write(&b_memory, "B 的笔记\n").unwrap();

        let a = memory_md_section(dir.path(), "wechat:userA");
        assert!(a.contains("A 的画像") && a.contains("A 的笔记"), "{a}");
        assert!(!a.contains("B 的画像") && !a.contains("B 的笔记"), "A 不应看到 B: {a}");

        let b = memory_md_section(dir.path(), "wechat:userB");
        assert!(b.contains("B 的画像") && !b.contains("A 的画像"), "{b}");

        // 未写过的新会话 → 空串（不会兜底到别人的文件）
        assert!(memory_md_section(dir.path(), "telegram:999").is_empty());
        // 旧全局文件只属于 tui:local，其它 scope 不继承
        std::fs::write(dir.path().join("USER.md"), "旧全局画像\n").unwrap();
        assert!(memory_md_section(dir.path(), "wechat:userA").contains("A 的画像"));
        assert!(!memory_md_section(dir.path(), "wechat:userA").contains("旧全局画像"));
        assert!(memory_md_section(dir.path(), TUI_SCOPE).contains("旧全局画像"));
    }

    /// S2 向后兼容：旧全局文件存在时 tui:local 仍读写旧路径（升级不丢记忆）
    #[test]
    fn test_legacy_files_still_belong_to_tui_scope() {
        let dir = tempfile::tempdir().unwrap();
        let (legacy_user, legacy_memory) = legacy_memory_files(dir.path());
        std::fs::write(&legacy_user, "老用户画像\n").unwrap();
        std::fs::write(&legacy_memory, "老笔记\n").unwrap();

        let (user, memory) = resolve_memory_files(dir.path(), TUI_SCOPE);
        assert_eq!(user, legacy_user, "旧文件存在时应继续用旧路径");
        assert_eq!(memory, legacy_memory);

        // 其它 scope 走各自目录，不碰旧文件
        let (other_user, other_memory) = resolve_memory_files(dir.path(), "telegram:1");
        assert_ne!(other_user, legacy_user);
        assert_ne!(other_memory, legacy_memory);
        assert!(other_user.to_string_lossy().contains("scopes"));

        // 旧文件不存在时，tui:local 也落到 scopes 目录（新装环境）
        let fresh = tempfile::tempdir().unwrap();
        let (fresh_user, _) = resolve_memory_files(fresh.path(), TUI_SCOPE);
        assert!(fresh_user.to_string_lossy().contains("scopes"));
    }

    // ---- 召回：相关度阈值 + access_count 加权 ----

    #[test]
    fn test_ranking_prefers_more_accessed_when_relevance_equal() {
        let (_tmp, mut ms) = setup_memory();
        ms.remember_scoped("rankword alpha document", &[], "rhermes", "chat:1").unwrap();
        let id_b = ms
            .remember_scoped("rankword beta document", &[], "rhermes", "chat:1")
            .unwrap();
        // 未访问前：顺序由 bm25 决定（两文档等长同词频 → 平手）
        let first = ms.search_scoped("chat:1", "rankword", 10).unwrap();
        assert_eq!(first.len(), 2);
        // 给 beta 刷访问次数 → 加权后应排到前面
        for _ in 0..30 {
            let _ = ms.get(id_b).unwrap();
        }
        let after = ms.search_scoped("chat:1", "rankword", 10).unwrap();
        assert!(after[0].content.contains("beta"), "access_count 高者应排前: {:?}", after.iter().map(|e| &e.content).collect::<Vec<_>>());
    }

    #[test]
    fn test_recall_relative_threshold_drops_weak_matches() {
        let (_tmp, mut ms) = setup_memory();
        ms.remember_scoped("zebraword zebraword zebraword", &[], "rhermes", "chat:1").unwrap();
        let long = format!("zebraword {}", "filler ".repeat(80));
        ms.remember_scoped(&long, &[], "rhermes", "chat:1").unwrap();
        for i in 0..3 {
            ms.remember_scoped(&format!("unrelated document number {i}"), &[], "rhermes", "chat:1")
                .unwrap();
        }
        let hits = ms.search_scoped("chat:1", "zebraword", 10).unwrap();
        assert!(hits.len() >= 1, "至少应有强命中");
        assert!(
            hits.iter().all(|e| e.content.contains("zebraword zebraword zebraword")),
            "明显弱于最佳命中的长文档应被相对阈值筛掉: {:?}",
            hits.iter().map(|e| e.content.chars().take(40).collect::<String>()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_delete_by_scope_only_clears_that_scope() {
        let (_tmp, mut ms) = setup_memory();
        ms.remember_scoped("scopeone remember me", &[], "rhermes", "chat:1").unwrap();
        ms.remember_scoped("scopetwo remember me", &[], "rhermes", "chat:2").unwrap();
        let n = ms.delete_by_scope("chat:1").unwrap();
        assert_eq!(n, 1);
        assert!(ms.search_scoped("chat:1", "scopeone", 10).unwrap().is_empty());
        assert_eq!(ms.search_scoped("chat:2", "scopetwo", 10).unwrap().len(), 1);
        // 再删一次 → 0
        assert_eq!(ms.delete_by_scope("chat:1").unwrap(), 0);
    }
}

#[cfg(test)]
mod m_tests {
    use super::*;

    /// M-4：坏行不再被静默吞掉（保留好行，坏行 warn + 计数）
    #[test]
    fn test_collect_ok_keeps_good_rows_and_counts_bad() {
        let rows: Vec<Result<i32, String>> = vec![Ok(1), Err("bad row".into()), Ok(3)];
        let got = collect_ok(rows.into_iter(), "test");
        assert_eq!(got, vec![1, 3]);
    }
}
