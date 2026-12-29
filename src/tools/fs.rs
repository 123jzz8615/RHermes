//! 文件系统工具：read_file / search_content / read_pdf / glob / write_file

use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};


use async_trait::async_trait;
use regex::Regex;
use serde_json::Value;

use crate::tools::{ParamDef, ParamType, Tool, ToolError, get_optional_string, get_string_arg};

use super::security::{
    atomic_write_with_tmp, check_protected_write_target, is_protected_path,
    is_protected_path_or_stream, real_target_forbidden, reject_directory_target,
};
use super::workspace::{canonical_roots, resolve_within_roots, resolve_within_workspace};

// ---------------------------------------------------------------------------
// read_file — 并行安全
// ---------------------------------------------------------------------------

/// 解析 range 参数，格式 "start-end"（行号从 1 开始）
/// 返回 Some((start, end)) 或 None（格式无效）
fn parse_range(range: &str) -> Option<(usize, usize)> {
    let (s, e) = range.split_once('-')?;
    let start: usize = s.trim().parse().ok()?;
    let end: usize = e.trim().parse().ok()?;
    if start == 0 || end == 0 || start > end {
        return None;
    }
    Some((start, end))
}

// ---------------------------------------------------------------------------
// read_file 的内容缓存（LRU）
//
// key = (解析后的绝对路径, mtime, 文件大小) —— 文件一改（mtime/size 变）自然不命中；
// 容量双上限：条数 64 + 总字节 8MB（大文件超预算直接不缓存）。
// 只缓存原始文本，行号/head/tail/range 的切片逻辑仍每次执行，语义不变。
// ---------------------------------------------------------------------------

/// 最多缓存多少个文件内容
const FILE_CACHE_CAPACITY: usize = 64;
/// 缓存内容总字节上限（8MB）
const FILE_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq, Hash)]
struct FileCacheKey {
    path: String,
    mtime: std::time::SystemTime,
    size: u64,
}

struct FileCacheState {
    map: lru::LruCache<FileCacheKey, Arc<String>>,
    bytes: usize,
    hits: u64,
    misses: u64,
}

static FILE_CACHE: LazyLock<Mutex<FileCacheState>> = LazyLock::new(|| {
    Mutex::new(FileCacheState {
        map: lru::LruCache::new(
            std::num::NonZeroUsize::new(FILE_CACHE_CAPACITY).expect("容量常量非 0"),
        ),
        bytes: 0,
        hits: 0,
        misses: 0,
    })
});

/// 缓存统计：`(hits, misses)`（测试/诊断用；不改变 read_file 输出）
pub fn file_cache_stats() -> (u64, u64) {
    let guard = FILE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    (guard.hits, guard.misses)
}

/// 清空缓存并归零统计（测试隔离用）
pub fn clear_file_cache() {
    let mut guard = FILE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    guard.map.clear();
    guard.bytes = 0;
    guard.hits = 0;
    guard.misses = 0;
}

/// 让某路径的所有缓存条目失效（write_file 写成功后调用）
pub fn invalidate_file_cache(path: &str) {
    let mut guard = FILE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let stale: Vec<FileCacheKey> = guard
        .map
        .iter()
        .filter(|(k, _)| k.path == path)
        .map(|(k, _)| k.clone())
        .collect();
    for key in stale {
        if let Some(old) = guard.map.pop(&key) {
            guard.bytes = guard.bytes.saturating_sub(old.len());
        }
    }
}

/// 查缓存（命中则记 hits，并刷新 LRU 顺序）
fn cache_lookup(key: &FileCacheKey) -> Option<Arc<String>> {
    let mut guard = FILE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let hit = guard.map.get(key).cloned();
    if hit.is_some() {
        guard.hits += 1;
    } else {
        guard.misses += 1;
    }
    hit
}

/// 入缓存（超过字节预算的文件不缓存；超条数/字节时按 LRU 淘汰）
fn cache_store(key: FileCacheKey, content: Arc<String>) {
    let len = content.len();
    if len > FILE_CACHE_MAX_BYTES {
        return;
    }
    let mut guard = FILE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(old) = guard.map.pop(&key) {
        guard.bytes = guard.bytes.saturating_sub(old.len());
    }
    // 淘汰到头（条数由 LruCache 保证，字节由这里保证）
    while guard.bytes + len > FILE_CACHE_MAX_BYTES {
        match guard.map.pop_lru() {
            Some((_, old)) => guard.bytes = guard.bytes.saturating_sub(old.len()),
            None => break,
        }
    }
    guard.map.put(key, Arc::clone(&content));
    guard.bytes += len;
}

/// 读文件内容：同 (路径, mtime, size) 命中缓存，否则读盘并入缓存
async fn read_file_cached(path: &str) -> Result<Arc<String>, ToolError> {
    let key = match tokio::fs::metadata(path).await {
        Ok(meta) if meta.is_file() => Some(FileCacheKey {
            path: path.to_string(),
            mtime: meta.modified().unwrap_or(std::time::UNIX_EPOCH),
            size: meta.len(),
        }),
        // 不存在 / 目录 / 元数据不可读：交给 read_to_string 保持原有错误语义
        _ => None,
    };

    if let Some(key) = key.as_ref() {
        if let Some(hit) = cache_lookup(key) {
            return Ok(hit);
        }
    }

    let content = tokio::fs::read_to_string(path)
        .await
        .map_err(ToolError::Io)?;
    let arc = Arc::new(content);
    // 读取后再取一次元数据：读到的是这份内容对应的 (mtime, size)
    if let (Some(mut key), Ok(meta)) = (key, tokio::fs::metadata(path).await) {
        if meta.is_file() {
            key.mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            key.size = meta.len();
            cache_store(key, Arc::clone(&arc));
        }
    } else if let Ok(meta) = tokio::fs::metadata(path).await {
        if meta.is_file() {
            cache_store(
                FileCacheKey {
                    path: path.to_string(),
                    mtime: meta.modified().unwrap_or(std::time::UNIX_EPOCH),
                    size: meta.len(),
                },
                Arc::clone(&arc),
            );
        }
    }
    Ok(arc)
}

pub struct ReadFile;

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> String {
        "read_file".into()
    }
    fn description(&self) -> String {
        "读取文件内容，可指定行范围（head/tail/range）".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("path", ParamType::String, "文件路径"),
            ParamDef::optional("head", ParamType::Integer, "只返回前 N 行"),
            ParamDef::optional("tail", ParamType::Integer, "只返回后 N 行"),
            ParamDef::optional("range", ParamType::String, "行范围如 \"50-100\""),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let raw_path = get_string_arg(&args, "path")?;

        // 安全检查: 工作目录边界（读取也需限制）
        // 额外放行 data_root（home/）——知识库落盘资料（sources/）、图谱、bento 等应用自有数据
        // 统一走 resolve_within_workspace：lexical normalize 消解 `..` + 祖先 canonicalize，
        // 杜绝 `<ws>/../../secret` 这类字符串穿越
        let path = resolve_within_workspace(&raw_path)
            .map_err(ToolError::ExecutionFailed)?
            .to_string_lossy()
            .to_string();
        if is_protected_path(&path) {
            return Err(ToolError::ExecutionFailed(format!(
                "⛔ 路径 '{path}' 是受保护文件，不可 Agent 读取"
            )));
        }

        // 内容走进程内 LRU（key = 路径 + mtime + size）；输出/参数/错误语义不变
        let content = read_file_cached(&path).await?;
        let text: &str = content.as_str();

        let head = args.get("head").and_then(|v| v.as_u64());
        let tail = args.get("tail").and_then(|v| v.as_u64());
        let range = args.get("range").and_then(|v| v.as_str());

        let result = if let Some(n) = head {
            text
                .lines()
                .take(n as usize)
                .collect::<Vec<_>>()
                .join("\n")
        } else if let Some(n) = tail {
            let lines: Vec<&str> = text.lines().collect();
            let len = lines.len();
            lines[len.saturating_sub(n as usize)..].join("\n")
        } else if let Some(range_str) = range {
            // 解析 range 参数，格式如 "50-100"
            if let Some((start, end)) = parse_range(range_str) {
                let lines: Vec<&str> = text.lines().collect();
                let total = lines.len();
                let s = start.saturating_sub(1).min(total);
                let e = end.min(total).max(s);
                lines[s..e].join("\n")
            } else {
                return Err(ToolError::InvalidParam(format!(
                    "无效的 range 格式: '{range_str}'，期望如 '50-100'"
                )));
            }
        } else {
            text.to_string()
        };

        Ok(format!("[{path}] ({} 字节)\n{result}", result.len()))
    }
}

/// 将 glob 模式转换为编译后的正则表达式
fn glob_to_regex(glob: &str) -> Result<Regex, String> {
    let mut re_str = String::with_capacity(glob.len() + 4);
    re_str.push('^');
    for ch in glob.chars() {
        match ch {
            '*' => re_str.push_str(".*"),
            '?' => re_str.push('.'),
            '.' => re_str.push_str("\\."),
            '\\' => re_str.push_str("\\\\"),
            '/' => re_str.push('/'),
            c if c.is_ascii_punctuation() && c != '_' && c != '|' => {
                re_str.push('\\');
                re_str.push(c);
            }
            c => re_str.push(c),
        }
    }
    re_str.push('$');
    Regex::new(&re_str).map_err(|e| format!("glob 模式无效: {e}"))
}

// ---------------------------------------------------------------------------
// search_content — 并行安全（基于 ripgrep 库）
// ---------------------------------------------------------------------------

use grep_regex::RegexMatcher;
use grep_searcher::{Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::WalkBuilder;

pub struct SearchContent;

/// search_content 的结果接收器
///
/// 便捷的 `sinks::UTF8` 会忽略上下文行（该 sink 明确丢弃 context/context_break），
/// 使得 `context_lines` 参数形同虚设；这里直接实现 `Sink`：
/// 命中行 `路径:行号:内容`，上下文行 `路径-行号-内容`，非连续片段之间输出 `--`
/// （与 ripgrep 一致）。`max_matches` 只统计命中行。
struct ContentSink<'a> {
    results: &'a mut Vec<String>,
    /// 命中行总数（跨文件累计）
    matches: &'a mut usize,
    max_matches: usize,
    path: &'a str,
    with_context: bool,
}

impl ContentSink<'_> {
    fn push_line(&mut self, sep: char, line_number: Option<u64>, bytes: &[u8]) {
        let mut text = String::from_utf8_lossy(bytes).into_owned();
        while text.ends_with('\n') || text.ends_with('\r') {
            text.pop();
        }
        let lnum = line_number.unwrap_or(0);
        self.results
            .push(format!("{}{sep}{lnum}{sep}{text}", self.path));
    }
}

impl Sink for ContentSink<'_> {
    type Error = std::io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        // 已达上限：再遇到命中即停止（本条及之前命中行的下文已输出）
        if *self.matches >= self.max_matches {
            return Ok(false);
        }
        *self.matches += 1;
        self.push_line(':', mat.line_number(), mat.bytes());
        Ok(true)
    }

    fn context(
        &mut self,
        _searcher: &Searcher,
        ctx: &SinkContext<'_>,
    ) -> Result<bool, Self::Error> {
        self.push_line('-', ctx.line_number(), ctx.bytes());
        Ok(true)
    }

    fn context_break(&mut self, _searcher: &Searcher) -> Result<bool, Self::Error> {
        if self.with_context && !self.results.is_empty() {
            self.results.push("--".to_string());
        }
        Ok(true)
    }
}

#[async_trait]
impl Tool for SearchContent {
    fn name(&self) -> String {
        "search_content".into()
    }
    fn description(&self) -> String {
        "在文件中搜索文本模式，返回匹配的文件:行号（基于 ripgrep）".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("pattern", ParamType::String, "搜索模式（支持正则）"),
            ParamDef::optional("path", ParamType::String, "搜索目录（默认项目根）"),
            ParamDef::optional("glob", ParamType::String, "文件名过滤"),
            ParamDef::optional(
                "context_lines",
                ParamType::Integer,
                "上下文行数（默认 0，最大 3）",
            ),
            ParamDef::optional(
                "max_results",
                ParamType::Integer,
                "最大结果数（默认 200，最大 1000）",
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let pattern = get_string_arg(&args, "pattern")?;
        let search_path = get_optional_string(&args, "path").unwrap_or_else(|| ".".into());
        // 统一走边界校验：lexical normalize 消解 `..` + 祖先 canonicalize，
        // 并用 `path_within` 做按路径段比较（避免 `ws` / `ws2` 前缀误放行）。
        let resolved_search_path = resolve_within_roots(&search_path, false)
            .map_err(ToolError::ExecutionFailed)?
            .to_string_lossy()
            .to_string();
        // 工作目录根的 canonical 形式，显式路径校验与目录遍历共用。
        // 必须在 spawn_blocking 之外算好：阻塞线程读不到 task-local 的会话作用域，
        // 进去再算会退化成启动期的全局默认工作区
        let canon_roots = Arc::new(canonical_roots(false));
        // 与 read_file / read_pdf 同一口径：受保护文件（配置/密钥）不可搜索。
        // 不限定「必须是文件」：目录名撞上受保护名单时同样拒绝；真实目标也查一次，
        // 因为工作目录内的符号链接可以换个名字指向 .env
        if is_protected_path_or_stream(&resolved_search_path)
            || real_target_forbidden(Path::new(&resolved_search_path), &canon_roots)
        {
            return Err(ToolError::ExecutionFailed(format!(
                "⛔ 路径 '{resolved_search_path}' 是受保护文件，不可 Agent 读取"
            )));
        }
        let glob_filter = get_optional_string(&args, "glob");
        // 预编译 glob 正则（避免遍历时每个文件重复编译）
        let glob_re = match &glob_filter {
            Some(g) => Some(glob_to_regex(g).map_err(|e| ToolError::InvalidParam(e))?),
            None => None,
        };
        let context_lines = args
            .get("context_lines")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .min(3) as usize;
        let max_results = args
            .get("max_results")
            .and_then(|v| v.as_u64())
            .unwrap_or(200)
            .min(1000) as usize;

        // spawn_blocking：grep-searcher 是同步 API
        let result = tokio::task::spawn_blocking(move || {
            let matcher = RegexMatcher::new(&pattern).map_err(|e| format!("正则无效: {e}"))?;

            let mut builder = SearcherBuilder::new();
            builder.line_number(true);
            if context_lines > 0 {
                builder.before_context(context_lines);
                builder.after_context(context_lines);
            }
            let mut searcher = builder.build();

            let mut results: Vec<String> = Vec::new();
            // 命中行计数（max_results 只统计命中行；上下文行不占额度）
            let mut matches = 0usize;
            let path = std::path::Path::new(&resolved_search_path);

            if path.is_file() {
                let display = path.display().to_string();
                let sink = ContentSink {
                    results: &mut results,
                    matches: &mut matches,
                    max_matches: max_results,
                    path: &display,
                    with_context: context_lines > 0,
                };
                searcher
                    .search_path(&matcher, path, sink)
                    .map_err(|e| format!("搜索失败: {e}"))?;
            } else {
                let walk = WalkBuilder::new(path)
                    .hidden(false)
                    .git_ignore(true)
                    .build();
                use ignore::DirEntry;
                for entry in walk.filter_map(|e: Result<DirEntry, ignore::Error>| e.ok()) {
                    if matches >= max_results {
                        break;
                    }
                    let file_path = entry.path().to_path_buf();
                    // 与显式路径同一口径：hidden(false) 会把 .env 这类隐藏文件也遍历进来；
                    // 链接条目按真实目标判断（可能指向工作目录之外，或换个名字指向受保护文件）
                    if is_protected_path(&file_path.to_string_lossy())
                        || (entry.file_type().is_some_and(|ft| ft.is_symlink())
                            && real_target_forbidden(&file_path, &canon_roots))
                    {
                        continue;
                    }
                    if let Some(ref gre) = glob_re {
                        let name = file_path.to_string_lossy();
                        if !glob_matches(gre, &name) {
                            continue;
                        }
                    }
                    let display = file_path.display().to_string();
                    let sink = ContentSink {
                        results: &mut results,
                        matches: &mut matches,
                        max_matches: max_results,
                        path: &display,
                        with_context: context_lines > 0,
                    };
                    let _ = searcher.search_path(&matcher, &file_path, sink);
                }
            }

            if matches == 0 {
                Ok(format!("未找到匹配 \"{pattern}\" 的内容"))
            } else {
                Ok(format!(
                    "找到 {} 处匹配:\n{}",
                    matches,
                    results.join("\n")
                ))
            }
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("搜索线程崩溃: {e}")))?
        .map_err(|e| ToolError::ExecutionFailed(e))?;

        Ok(result)
    }
}

/// 使用 glob 模式过滤文件路径（用于 search_content 遍历）
fn glob_matches(glob_re: &Regex, file_rel_path: &str) -> bool {
    let name = file_rel_path.replace('\\', "/");
    glob_re.is_match(&name)
}

// ---------------------------------------------------------------------------
// read_pdf — 并行安全
// ---------------------------------------------------------------------------

/// 全局显示配置（由 main.rs 设置，供 read_pdf 读取预览上限）
static GLOBAL_DISPLAY_CONFIG: OnceLock<crate::core::DisplayConfig> = OnceLock::new();

/// 设置全局显示配置
pub fn set_display_config(cfg: crate::core::DisplayConfig) {
    let _ = GLOBAL_DISPLAY_CONFIG.set(cfg);
}

pub struct ReadPdf;

#[async_trait]
impl Tool for ReadPdf {
    fn name(&self) -> String {
        "read_pdf".into()
    }
    fn description(&self) -> String {
        "仅提取 PDF 文字层（无 OCR、不还原版式）；文本型 PDF 需要纯文本时首选。扫描件/图片型/需要版式或截图请用 parse_document / screenshot_document。".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![ParamDef::required(
            "path",
            ParamType::String,
            "PDF 文件路径",
        )]
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let raw_path = get_string_arg(&args, "path")?;

        // 安全检查: 与 read_file 同一口径（工作目录 + data_root），相对路径按工作目录解析
        let path = resolve_within_workspace(&raw_path)
            .map_err(ToolError::ExecutionFailed)?
            .to_string_lossy()
            .to_string();
        if is_protected_path(&path) {
            return Err(ToolError::ExecutionFailed(format!(
                "⛔ 路径 '{path}' 是受保护文件，不可 Agent 读取"
            )));
        }

        let start = std::time::Instant::now();

        let max_chars = GLOBAL_DISPLAY_CONFIG
            .get()
            .map(|c| c.read_pdf_max_chars)
            .unwrap_or(30000);

        // spawn_blocking：pdf-extract 是同步 API
        let text = tokio::task::spawn_blocking(move || {
            pdf_extract::extract_text(&path).map_err(|e| format!("读取 PDF 失败: {e}"))
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("PDF 线程崩溃: {e}")))?
        .map_err(|e| ToolError::ExecutionFailed(e))?;

        let elapsed = start.elapsed();
        let total_chars = text.chars().count();
        let show_chars = total_chars.min(max_chars);
        let preview: String = text.chars().take(show_chars).collect();
        let truncated = if total_chars > show_chars {
            format!("（截断，共 {total_chars} 字符）")
        } else {
            String::new()
        };
        Ok(format!(
            "📄 PDF (显示 {show_chars}/{total_chars} 字符，耗时 {:.1}s){truncated}:\n{preview}",
            elapsed.as_secs_f64()
        ))
    }
}

// ---------------------------------------------------------------------------
// glob — 并行安全
// ---------------------------------------------------------------------------

pub struct Glob;

#[async_trait]
impl Tool for Glob {
    fn name(&self) -> String {
        "glob".into()
    }
    fn description(&self) -> String {
        "按 glob 模式列出文件".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("pattern", ParamType::String, "glob 模式如 '**/*.rs'"),
            ParamDef::optional("path", ParamType::String, "搜索目录"),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let pattern = get_string_arg(&args, "pattern")?;
        let root = get_optional_string(&args, "path").unwrap_or_else(|| ".".into());
        // 同 search_content：lexical normalize + 祖先 canonicalize + 路径段比较
        let ar = resolve_within_roots(&root, false)
            .map_err(ToolError::ExecutionFailed)?
            .to_string_lossy()
            .to_string();

        // Convert glob pattern to regex
        let re = glob_to_regex(&pattern).map_err(|e| ToolError::ExecutionFailed(e))?;

        const MAX_RESULTS: usize = 500;

        let result = tokio::task::spawn_blocking(move || {
            // 用已解析的绝对路径遍历（`root` 可能是 "."，依赖进程 cwd 会
            // 在会话作用域与进程目录不一致时搜错地方）
            let root_path = std::path::Path::new(&ar);
            let mut files: Vec<String> = Vec::new();

            if root_path.is_file() {
                let name = root_path.to_string_lossy();
                if re.is_match(&name.replace('\\', "/")) {
                    files.push(name.to_string());
                }
            } else {
                // WalkBuilder 全过滤关闭（hidden/git_ignore/ignore/parents），
                // 与原 WalkDir 语义一致：不跳过隐藏文件与被 gitignore 的文件
                let walk = WalkBuilder::new(root_path)
                    .hidden(false)
                    .git_ignore(false)
                    .ignore(false)
                    .parents(false)
                    .follow_links(false)
                    .build();
                for entry in walk.filter_map(|e| e.ok()) {
                    if files.len() >= MAX_RESULTS {
                        break;
                    }
                    let path = entry.path();
                    if path.is_file() {
                        let name = path.to_string_lossy();
                        // glob 模式用 `/` 书写；Windows 的 to_string_lossy 是 `\`，
                        // 不归一会导致 `**/*.txt` 永远匹配不到。
                        if re.is_match(&name.replace('\\', "/")) {
                            files.push(name.to_string());
                        }
                    }
                }
            }

            if files.is_empty() {
                format!("No files matching \"{}\" found", pattern)
            } else {
                format!("Found {} files:\n{}", files.len(), files.join("\n"))
            }
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("glob thread crashed: {e}")))?;

        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// write_file — 非并行安全（副作用）
// ---------------------------------------------------------------------------

pub struct WriteFile;

#[async_trait]
impl Tool for WriteFile {
    fn name(&self) -> String {
        "write_file".into()
    }
    fn description(&self) -> String {
        "写入文件（创建或覆盖）".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("path", ParamType::String, "文件路径"),
            ParamDef::required("content", ParamType::String, "文件内容"),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let raw_path = get_string_arg(&args, "path")?;

        // 安全检查: 配置文件保护
        if is_protected_path(&raw_path) {
            tracing::warn!("⛔ 写保护: 拒绝写入受保护文件 {raw_path}");
            return Err(ToolError::ExecutionFailed(format!(
                "⛔ 安全策略: 路径 '{raw_path}' 是受保护文件（配置/密钥/系统文件），不可通过 Agent 修改。"
            )));
        }

        // 安全检查: 工作目录边界（lexical normalize + 祖先 canonicalize）
        // 写类工具沿用原有更严边界：只允许工作目录，不放行 data_root(home/)
        let path = resolve_within_roots(&raw_path, false)
            .map_err(ToolError::ExecutionFailed)?
            .to_string_lossy()
            .to_string();

        // 解析结果再按归一后的路径、以及目标已存在时的真实目标查一次受保护名单
        // （与 Office 写入工具共用同一复检，必须赶在建目录 / 写 tmp 之前）
        check_protected_write_target(&raw_path, &path).map_err(|msg| {
            tracing::warn!("⛔ 写保护: 拒绝写入受保护文件 {raw_path}");
            ToolError::ExecutionFailed(msg)
        })?;

        // 写入目标是已存在的目录时提前拒绝（tmp 会落在目录的父目录，可能越出允许根）
        reject_directory_target(&raw_path, &path).map_err(ToolError::ExecutionFailed)?;

        let content = get_string_arg(&args, "content")?;

        // 确保父目录存在
        if let Some(parent) = Path::new(&path).parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(ToolError::Io)?;
        }

        // 原子写入：先写 tmp 文件再 rename，避免崩溃时产生损坏文件
        atomic_write_with_tmp(&path, ".write_file.tmp", content.as_bytes()).await?;
        // 写后立刻让内容缓存失效：同一秒内「写 → 读」也能读到新内容
        invalidate_file_cache(&path);

        Ok(format!("已写入 {} ({} 字节)", path, content.len()))
    }
}
