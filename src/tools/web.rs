//! 联网工具：web_search / web_fetch（含 SSRF 防护）

use std::sync::OnceLock;

use async_trait::async_trait;
use serde_json::Value;

use crate::tools::search::bing::BingEngine;
use crate::tools::search::duckduckgo::DuckDuckGoEngine;
use crate::tools::search::{MultiEngineSearcher, SearchCache};
use crate::tools::{ParamDef, ParamType, Tool, ToolError, get_string_arg};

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

        let max_chars = args
            .get("max_chars")
            .and_then(|v| v.as_u64())
            .unwrap_or(5000) as usize;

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

        // 4. Content-Length 检查（>5MB 拒绝）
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

        let body = resp
            .text()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("读取响应失败: {e}")))?;

        // 提取可读文本
        let text = if content_type.contains("text/html") {
            extract_article_text(&body)
        } else {
            body.clone()
        };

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

/// 简单的 HTML 标签剥离
fn strip_html_tags(html: &str) -> String {
    let mut result = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut in_script = false;
    let mut in_style = false;

    let lower = html.to_lowercase();
    let bytes = html.as_bytes();
    let lower_bytes = lower.as_bytes();

    let mut i = 0;
    while i < bytes.len() {
        if !in_tag && bytes[i] == b'<' {
            // 检测 <script 和 <style
            let rest_lower = &lower[i..];
            in_script = rest_lower.starts_with("<script");
            in_style = rest_lower.starts_with("<style");
            in_tag = true;
            i += 1;
            continue;
        }
        if in_tag && bytes[i] == b'>' {
            // 检测 </script> 和 </style>
            if (in_script
                && lower_bytes[i.saturating_sub(8)..=i]
                    .windows(9)
                    .any(|w| w == b"</script>"))
                || (in_style
                    && lower_bytes[i.saturating_sub(6)..=i]
                        .windows(7)
                        .any(|w| w == b"</style>"))
            {
                in_script = false;
                in_style = false;
            }
            in_tag = false;
            i += 1;
            if !in_script && !in_style {
                result.push(' ');
            }
            continue;
        }
        if in_tag || in_script || in_style {
            i += 1;
            continue;
        }
        // 合并多个空白
        if bytes[i] == b' ' || bytes[i] == b'\t' || bytes[i] == b'\n' || bytes[i] == b'\r' {
            if !result.ends_with(' ') {
                result.push(' ');
            }
        } else {
            result.push(bytes[i] as char);
        }
        i += 1;
    }

    result.trim().to_string()
}

/// 用 scraper 提取网页正文（优先 article/main，移除噪声元素）
fn extract_article_text(html: &str) -> String {
    let document = scraper::Html::parse_document(html);
    let body_sel = scraper::Selector::parse("body").unwrap();
    let remove_sel = scraper::Selector::parse(
        "script, style, nav, header, footer, aside, noscript, iframe, form, button",
    )
    .unwrap();

    // 优先从 article 或 main 提取
    let main_sel = scraper::Selector::parse("article, main, [role='main']").unwrap();
    let root = document
        .select(&main_sel)
        .next()
        .or_else(|| document.select(&body_sel).next());

    let Some(root) = root else {
        return strip_html_tags(html);
    };

    // 收集文本
    let mut parts = Vec::new();
    collect_text(&root, &remove_sel, &mut parts);
    let text = parts.join("\n");

    if text.trim().is_empty() {
        // fallback: 用旧方法
        return strip_html_tags(html);
    }
    text
}

/// 递归收集文本，跳过需要移除的元素
fn collect_text(
    node: &scraper::ElementRef<'_>,
    remove_sel: &scraper::Selector,
    parts: &mut Vec<String>,
) {
    use scraper::ElementRef;

    for child in node.children() {
        if let Some(child_ref) = ElementRef::wrap(child) {
            let tag = child_ref.value().name();
            if matches!(
                tag,
                "script"
                    | "style"
                    | "nav"
                    | "header"
                    | "footer"
                    | "aside"
                    | "noscript"
                    | "iframe"
                    | "form"
                    | "button"
            ) {
                continue;
            }
            collect_text(&child_ref, remove_sel, parts);
        } else if let Some(text) = child.value().as_text() {
            let text = text.trim();
            if !text.is_empty() {
                parts.push(text.to_string());
            }
        }
    }
}
