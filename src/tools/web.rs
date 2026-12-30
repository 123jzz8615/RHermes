//! 联网工具：web_search / web_fetch（含 SSRF 防护）

use std::sync::OnceLock;

use async_trait::async_trait;
use serde_json::Value;

use crate::tools::search::bing::BingEngine;
use crate::tools::search::duckduckgo::DuckDuckGoEngine;
use crate::tools::search::{MultiEngineSearcher, SearchCache};
use crate::tools::{ParamDef, ParamType, Tool, ToolError, get_string_arg};

use super::web_digest::{
    DIGEST_BUDGET, ParsedDoc, parse_document_structure, render_digest, render_section,
};

use super::registry_ext::GLOBAL_CONFIG;

// ---------------------------------------------------------------------------
// web_search — 非并行安全（网络请求）
// ---------------------------------------------------------------------------

/// 全局搜索引擎实例（懒初始化）
static GLOBAL_SEARCHER: OnceLock<MultiEngineSearcher> = OnceLock::new();

fn get_searcher() -> &'static MultiEngineSearcher {
    GLOBAL_SEARCHER.get_or_init(|| {
        let config = GLOBAL_CONFIG.get().map(|c| &c.search);
        let global_proxy = config.and_then(|s| s.proxy.as_deref());
        let timeout = config
            .map(|s| std::time::Duration::from_secs(s.timeout_secs))
            .unwrap_or_else(|| std::time::Duration::from_secs(10));
        let cache_size = config.map(|s| s.cache_size).unwrap_or(100);
        let cache_ttl = config
            .map(|s| std::time::Duration::from_secs(s.cache_ttl_secs))
            .unwrap_or_else(|| std::time::Duration::from_secs(600));

        // 引擎优先级列表（从配置读取，默认: serper, duckduckgo, bing, baidu）
        let engine_order: Vec<String> = config.map(|s| s.engines.clone()).unwrap_or_else(|| {
            vec![
                "serper".into(),
                "duckduckgo".into(),
                "bing".into(),
                "baidu".into(),
            ]
        });

        // 需要走代理的引擎列表
        let engine_proxy: Vec<String> = config.map(|s| s.engine_proxy.clone()).unwrap_or_default();

        let serper_key = config.and_then(|s| {
            if s.serper_api_key.is_empty() {
                None
            } else {
                Some(s.serper_api_key.clone())
            }
        });
        let searxng_url = config.and_then(|s| s.searxng_url.clone());

        let mut engines: Vec<Box<dyn crate::tools::search::SearchEngine>> = Vec::new();

        for name in &engine_order {
            // 按引擎名决定是否走代理
            let use_proxy = engine_proxy.iter().any(|p| p == name);
            let proxy_url = if use_proxy {
                global_proxy.or_else(|| {
                    // 如果引擎在 proxy 列表中但没有全局 proxy，尝试从全局 config.proxy 读
                    GLOBAL_CONFIG.get().and_then(|c| c.proxy.url.as_deref())
                })
            } else {
                None
            };

            match name.as_str() {
                "serper" => {
                    if let Some(ref key) = serper_key {
                        engines.push(Box::new(crate::tools::search::serper::SerperEngine::new(
                            key.clone(),
                            proxy_url,
                        )));
                    }
                }
                "duckduckgo" | "ddg" => {
                    engines.push(Box::new(DuckDuckGoEngine::new(proxy_url)));
                }
                "bing" => {
                    engines.push(Box::new(BingEngine::new(proxy_url)));
                }
                "baidu" => {
                    engines.push(Box::new(crate::tools::search::baidu::BaiduEngine::new(
                        proxy_url,
                    )));
                }
                "searxng" => {
                    if let Some(ref url) = searxng_url {
                        engines.push(Box::new(crate::tools::search::searxng::SearXngEngine::new(
                            url, proxy_url,
                        )));
                    }
                }
                other => {
                    tracing::warn!("未知搜索引擎: {}，跳过", other);
                }
            }
        }

        // 如果没有任何引擎（配置错误），加默认 DDG + Bing
        if engines.is_empty() {
            tracing::warn!("没有可用的搜索引擎，使用默认 DDG + Bing");
            engines.push(Box::new(DuckDuckGoEngine::new(global_proxy)));
            engines.push(Box::new(BingEngine::new(global_proxy)));
        }

        let cache = SearchCache::new(cache_size, cache_ttl);
        MultiEngineSearcher::new(engines, cache, timeout)
    })
}

/// 搜索网络信息
///
/// 使用 DuckDuckGo HTML 搜索（免费、无需 API Key）。
/// 支持多引擎降级和结果缓存。
pub struct WebSearch;

#[async_trait]
impl Tool for WebSearch {
    fn name(&self) -> String {
        "web_search".into()
    }
    fn description(&self) -> String {
        "搜索网络获取最新信息。返回标题、摘要和链接。支持中英文查询。".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("query", ParamType::String, "搜索关键词"),
            ParamDef::optional(
                "max_results",
                ParamType::Integer,
                "最大结果数（默认 5，最大 10）",
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let query = get_string_arg(&args, "query")?;
        let max_results = args
            .get("max_results")
            .and_then(|v| v.as_u64())
            .unwrap_or(5)
            .min(10) as usize;

        let searcher = get_searcher();
        Ok(searcher.search(&query, max_results).await)
    }
}

// ---------------------------------------------------------------------------
// web_fetch — 非并行安全（网络请求）
// ---------------------------------------------------------------------------

/// 获取网页内容
///
/// 下载指定 URL 的内容并提取可读文本。
pub struct WebFetch {
    /// 按配置创建（可能经代理）
    http: reqwest::Client,
    /// 显式直连客户端：代理不可用时回退
    direct: reqwest::Client,
    /// 配置启用的代理地址（None = 未启用代理）
    proxy_url: Option<String>,
}

impl WebFetch {
    pub fn new(http: reqwest::Client, direct: reqwest::Client, proxy_url: Option<String>) -> Self {
        Self {
            http,
            direct,
            proxy_url,
        }
    }
}

// ---------------------------------------------------------------------------
// SSRF 防护（web_fetch）
// ---------------------------------------------------------------------------

/// 手动跟随的最大重定向跳数
const MAX_REDIRECTS: usize = 5;

/// 单个 IP 是否属于禁止访问的范围
///
/// 覆盖回环、私有、链路本地、未指定、组播、广播、文档网段、0/8 与
/// 运营商级 NAT（100.64/10；`Ipv4Addr::is_shared` 尚未稳定，手写判断）。
pub(crate) fn ip_is_blocked(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (64..=127).contains(&b))
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| ip_is_blocked(IpAddr::V4(v4)))
        }
    }
}

/// 拒绝解析到内网地址的主机；域名解析失败按失败处理
pub(crate) async fn ensure_host_allowed(url: &reqwest::Url) -> Result<(), String> {
    let host = url.host_str().ok_or_else(|| "URL 缺少主机名".to_string())?;
    let lower = host.to_ascii_lowercase();
    let denied = || format!("⛔ SSRF: 不允许访问内网地址 '{lower}'");

    const BLOCKED_HOSTS: &[&str] = &[
        "localhost",
        "metadata.google.internal",
        "metadata.azure.com",
    ];
    if BLOCKED_HOSTS.contains(&lower.as_str()) || lower.ends_with(".localhost") {
        return Err(denied());
    }

    // IP 字面量（含 IPv6）。Url::host_str 对 IPv6 保留方括号（"[::1]"），
    // 直接 parse 会失败并落到 DNS 分支，各平台解析行为不一致
    let bare_host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare_host.parse::<std::net::IpAddr>() {
        return if ip_is_blocked(ip) {
            Err(denied())
        } else {
            Ok(())
        };
    }

    // 域名：解析出全部 IP，任一落入内网即拒绝
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs = tokio::net::lookup_host((bare_host, port))
        .await
        .map_err(|e| format!("域名解析失败 '{host}': {e}"))?;
    for addr in addrs {
        if ip_is_blocked(addr.ip()) {
            return Err(denied());
        }
    }
    Ok(())
}

/// 二进制/媒体扩展名预检：命中时返回该扩展名
pub(crate) fn blocked_url_extension(url: &reqwest::Url) -> Option<String> {
    url.path()
        .rsplit('.')
        .next()
        .map(|e| e.to_lowercase())
        .filter(|e| {
            matches!(
                e.as_str(),
                "pdf"
                    | "doc"
                    | "docx"
                    | "xls"
                    | "xlsx"
                    | "ppt"
                    | "pptx"
                    | "zip"
                    | "tar"
                    | "gz"
                    | "rar"
                    | "7z"
                    | "bz2"
                    | "exe"
                    | "msi"
                    | "dmg"
                    | "iso"
                    | "mp3"
                    | "mp4"
                    | "avi"
                    | "mkv"
                    | "mov"
                    | "wmv"
                    | "flv"
                    | "ogg"
                    | "wav"
                    | "flac"
                    | "ape"
                    | "jpg"
                    | "jpeg"
                    | "png"
                    | "gif"
                    | "bmp"
                    | "webp"
                    | "ico"
                    | "svg"
                    | "ttf"
                    | "woff"
                    | "woff2"
                    | "eot"
            )
        })
}

/// 发送请求并手动跟随重定向；每一跳都重新做 SSRF 与扩展名检查
pub(crate) async fn fetch_following_redirects(
    client: &reqwest::Client,
    start: &str,
) -> Result<reqwest::Response, String> {
    let mut current = reqwest::Url::parse(start).map_err(|e| format!("URL 解析失败: {e}"))?;

    for hop in 0..=MAX_REDIRECTS {
        if let Some(ext) = blocked_url_extension(&current) {
            return Err(format!(
                "该 URL 指向 .{ext} 文件，web_fetch 仅支持文本网页。如需处理此文件请使用专门的工具"
            ));
        }

        let resp = client
            .get(current.clone())
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_redirection() {
            return Ok(resp);
        }
        if hop == MAX_REDIRECTS {
            break;
        }

        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| "重定向缺少 Location 头".to_string())?;
        let next = current
            .join(location)
            .map_err(|e| format!("重定向地址无效: {e}"))?;
        if next.scheme() != "http" && next.scheme() != "https" {
            return Err("重定向到不支持的协议".to_string());
        }
        ensure_host_allowed(&next).await?;
        tracing::info!(from = %current, to = %next, "web_fetch 跟随重定向");
        current = next;
    }

    Err(format!("重定向次数超过 {MAX_REDIRECTS} 次"))
}

/// 代理与直连都失败时的错误文案：显式点名代理地址并给出关闭开关
pub(crate) fn proxy_fallback_error(proxy: &str, proxy_err: &str, direct_err: &str) -> String {
    format!(
        "请求失败：经代理 {proxy} 失败（{proxy_err}）；已回退直连仍失败（{direct_err}）。\
若代理不可用，可在 config.toml 把 [proxy.rules] 的 web_fetch 设为 false 后重试"
    )
}

/// 流式读取响应体，超过 `limit` 立即中止（不等读完）
///
/// 只依赖 Content-Length 是不够的：chunked 编码或恶意的无 CL 响应会把内存打爆。
async fn read_body_limited(
    resp: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, ToolError> {
    use futures_util::StreamExt;
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| ToolError::ExecutionFailed(format!("读取响应失败: {e}")))?;
        push_limited(&mut buf, &chunk, limit)?;
    }
    Ok(buf)
}

/// 把一块字节并入缓冲，超过上限就报错（纯函数，便于测试）
fn push_limited(buf: &mut Vec<u8>, chunk: &[u8], limit: usize) -> Result<(), ToolError> {
    if buf.len() + chunk.len() > limit {
        return Err(ToolError::ExecutionFailed(format!(
            "目标文件过大（超过 5MB），web_fetch 限制 5MB"
        )));
    }
    buf.extend_from_slice(chunk);
    Ok(())
}

/// 外部内容统一用 `<untrusted>` 包裹（安全约束，所有返回路径共用）
pub(crate) fn wrap_untrusted(body: &str) -> String {
    format!("<untrusted>
{body}
</untrusted>")
}

/// 按 section 参数渲染：有 section → 该节全文；无 → 结构摘要（预算内）
/// 摘要硬上限（与工具输出分级 8000 一致；3800 只是默认预算，不是上限）
const DIGEST_HARD_CAP: usize = 8000;

fn render_doc_body(
    doc: &ParsedDoc,
    section: Option<usize>,
    max_chars_arg: Option<usize>,
) -> Result<String, ToolError> {
    match section {
        // 取整节：显式 max_chars 优先，默认 5000
        Some(n) => render_section(doc, n, max_chars_arg.unwrap_or(5000))
            .map_err(ToolError::ExecutionFailed),
        None => {
            let requested = max_chars_arg.unwrap_or(DIGEST_BUDGET);
            let budget = requested.min(DIGEST_HARD_CAP);
            let mut digest = render_digest(doc, budget);
            if requested > DIGEST_HARD_CAP {
                digest.push_str(&format!(
                    "
（max_chars={requested} 超过摘要硬上限 {DIGEST_HARD_CAP}，已按上限截断）"
                ));
            }
            Ok(digest)
        }
    }
}

#[async_trait]
impl Tool for WebFetch {
    fn name(&self) -> String {
        "web_fetch".into()
    }
    fn description(&self) -> String {
        "获取网页内容并提取可读文本".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("url", ParamType::String, "要获取的网页 URL"),
            ParamDef::optional("max_chars", ParamType::Integer, "最大字符数（默认 5000）"),
            ParamDef::optional(
                "section",
                ParamType::Integer,
                "取第 n 节全文（1 基；不带该参数返回结构摘要：标题/大纲/开头正文）",
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let url = get_string_arg(&args, "url")?;

        // 1. URL scheme 检查：只允许 http/https
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(ToolError::ExecutionFailed(
                "不支持的 URL 协议，仅支持 http/https".into(),
            ));
        }

        // 2. SSRF 防护：主机名黑名单 + IP 字面量 + 域名解析结果
        //    （扩展名预检与逐跳重定向检查在 fetch_following_redirects 内完成）
        let parsed = reqwest::Url::parse(&url)
            .map_err(|e| ToolError::ExecutionFailed(format!("URL 解析失败: {e}")))?;
        ensure_host_allowed(&parsed)
            .await
            .map_err(ToolError::ExecutionFailed)?;

        // 摘要预算：显式 max_chars 优先；未传时用 DIGEST_BUDGET（3800）作为默认。
        // 硬上限 8000（与工具输出分级一致），超过时在摘要末尾注明。
        let max_chars_arg = args.get("max_chars").and_then(|v| v.as_u64()).map(|n| n as usize);
        let max_chars = max_chars_arg.unwrap_or(5000);
        let section_req = args
            .get("section")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize);

        // 5a：命中文档缓存（TTL 1h / LRU 32）→ 直接用解析结果，不再下载。
        // 二次 `section=<n>` 取整节、或重复抓同一页都走这里。
        if let Some(page) = crate::tools::web_digest::cached_document(&url) {
            let body = render_doc_body(&page.doc, section_req, max_chars_arg)?;
            let result = format!(
                "[{}] HTTP {} · {}
{}",
                url, page.status, page.content_type, body
            );
            return Ok(wrap_untrusted(&result));
        }

        let resp = match fetch_following_redirects(&self.http, &url).await {
            Ok(resp) => resp,
            Err(proxy_err) => match self.proxy_url.as_deref() {
                // 代理已配置但请求失败（常见：代理进程退出、订阅节点失效）：
                // 回退直连一次，避免整个 web_fetch 不可用；仍失败则两条错误都报。
                Some(proxy) => {
                    tracing::warn!(
                        url = %url,
                        proxy = proxy,
                        error = %proxy_err,
                        "web_fetch 代理请求失败，回退直连"
                    );
                    match fetch_following_redirects(&self.direct, &url).await {
                        Ok(resp) => {
                            tracing::info!(url = %url, proxy = proxy, "web_fetch 直连回退成功");
                            resp
                        }
                        Err(direct_err) => {
                            return Err(ToolError::ExecutionFailed(proxy_fallback_error(
                                proxy,
                                &proxy_err,
                                &direct_err,
                            )));
                        }
                    }
                }
                None => {
                    return Err(ToolError::ExecutionFailed(format!("请求失败: {proxy_err}")));
                }
            },
        };

        let status = resp.status();
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        // 3. Content-Type 检查
        let ct_check = content_type
            .split(';')
            .next()
            .unwrap_or(&content_type)
            .trim()
            .to_lowercase();
        if !ct_check.is_empty()
            && !ct_check.starts_with("text/")
            && ct_check != "application/json"
            && ct_check != "application/xml"
            && ct_check != "application/javascript"
            && ct_check != "application/xhtml+xml"
        {
            if ct_check.starts_with("image/")
                || ct_check.starts_with("audio/")
                || ct_check.starts_with("video/")
                || ct_check == "application/octet-stream"
            {
                return Err(ToolError::ExecutionFailed(format!(
                    "目标文件类型为 {content_type}，web_fetch 仅支持文本网页"
                )));
            }
        }

        // 4. Content-Length 预检（>5MB 拒绝）；没有 CL（chunked）时靠流式上限兜底
        const MAX_SIZE: u64 = 5 * 1024 * 1024;
        if let Some(cl) = resp.headers().get("content-length") {
            if let Some(size) = cl.to_str().ok().and_then(|s| s.parse::<u64>().ok()) {
                if size > MAX_SIZE {
                    return Err(ToolError::ExecutionFailed(format!(
                        "目标文件过大（{} 字节），web_fetch 限制 5MB",
                        size
                    )));
                }
            }
        }

        // 流式读取 + 硬上限：chunked / 无 Content-Length 的响应也不能无限吃内存
        let body_bytes = read_body_limited(resp, MAX_SIZE as usize).await?;
        let body = String::from_utf8_lossy(&body_bytes).to_string();

        // HTML：解析成结构文档 → 写入缓存 → 默认返回结构摘要（section=<n> 取整节）
        if content_type.contains("text/html") {
            let doc = std::sync::Arc::new(parse_document_structure(&body));
            crate::tools::web_digest::store_document(
                &url,
                status.as_u16(),
                &content_type,
                std::sync::Arc::clone(&doc),
            );
            let rendered = render_doc_body(&doc, section_req, max_chars_arg)?;
            let result = format!("[{url}] HTTP {status} · {content_type}
{rendered}");
            return Ok(wrap_untrusted(&result));
        }

        // 非 HTML（json/text/xml）：行为保持不变（整段文本 + max_chars 截断）
        let text = body.clone();

        // 截断
        let text: String = text.chars().take(max_chars).collect();
        let total_len = body.len();
        let text_len = text.len();

        let extra = if text_len < total_len {
            format!("\n...(显示 {} 字符，共 {} 字符)", text_len, total_len)
        } else {
            String::new()
        };
        let result = format!(
            "[{}] HTTP {status} · {content_type}\n{}{}",
            url, text, extra,
        );
        Ok(format!("<untrusted>\n{result}\n</untrusted>"))
    }
}

#[cfg(test)]
mod s2_tests {
    use super::*;

    /// 8：无 Content-Length 时按块累计，超限立即中止
    #[test]
    fn test_push_limited_enforces_hard_cap() {
        let mut buf = Vec::new();
        push_limited(&mut buf, &vec![b'a'; 1024], 5 * 1024 * 1024).unwrap();
        assert_eq!(buf.len(), 1024);

        let mut small = Vec::new();
        let err = push_limited(&mut small, &vec![b'x'; 2048], 1024).unwrap_err();
        assert!(err.to_string().contains("目标文件过大"), "{err}");
        assert!(small.is_empty(), "超限块不应写入缓冲");
    }
}

#[cfg(test)]
mod m_tests {
    use super::*;

    fn sample_doc() -> ParsedDoc {
        parse_document_structure(
            "<html><head><title>T</title></head><body><h1>A</h1><p>one</p><h2>B</h2><p>two</p></body></html>",
        )
    }

    /// 18：max_chars 是默认预算，不是 3800 硬上限；超过 8000 时明说
    #[test]
    fn test_digest_budget_is_default_not_hard_cap() {
        let doc = sample_doc();
        // 默认（不传 max_chars）→ 3800 预算级别
        let default_digest = render_doc_body(&doc, None, None).unwrap();
        assert!(default_digest.chars().count() <= DIGEST_BUDGET + 50);

        // 小预算可控
        // 极小预算：大纲/提示等固定开销无法再压，但正文部分会被压到极小
        let tiny = render_doc_body(&doc, None, Some(80)).unwrap();
        assert!(tiny.chars().count() < 300, "{}", tiny.chars().count());

        // 超过 8000 → 按上限截断并注明
        let big = render_doc_body(&doc, None, Some(20_000)).unwrap();
        assert!(
            big.contains("超过摘要硬上限 8000"),
            "应明说被硬上限截断: {big}"
        );
        assert!(big.chars().count() <= DIGEST_HARD_CAP + 100);
    }
}
