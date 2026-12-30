//! web_fetch 的结构化摘要：HTML → 标题 / H1–H3 分节 / 大纲 / 摘要 / 取节
//!
//! 全部为纯函数（除进程级页面缓存），便于不依赖网络的单元测试。
//! 输出仍由调用方用 `<untrusted>` 包裹（安全约束不变）。

use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// 摘要正文预算（字符），仍受 max_chars 与外部硬上限约束
pub const DIGEST_BUDGET: usize = 3800;
/// 解析后文档的缓存条数上限
pub const PAGE_CACHE_CAPACITY: usize = 32;
/// 缓存 TTL
pub const PAGE_CACHE_TTL: Duration = Duration::from_secs(3600);

/// 文档中的一节（H1–H3；level=0 为正文开头/无标题段落）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocSection {
    pub level: u8,
    pub heading: String,
    pub body: String,
}

impl DocSection {
    pub fn chars(&self) -> usize {
        self.body.chars().count()
    }
}

/// 解析后的文档结构
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDoc {
    pub title: String,
    pub sections: Vec<DocSection>,
    pub total_chars: usize,
}

/// 从 HTML 提取标题 + H1–H3 分节（纯函数）
pub fn parse_document_structure(html: &str) -> ParsedDoc {
    let document = scraper::Html::parse_document(html);

    let title = {
        let sel = scraper::Selector::parse("title").expect("静态选择器");
        document
            .select(&sel)
            .next()
            .map(|el| el.text().collect::<Vec<_>>().join(" ").trim().to_string())
            .filter(|s| !s.is_empty())
    };

    let mut sections: Vec<DocSection> = Vec::new();
    let mut current: usize = 0;
    let body_sel = scraper::Selector::parse("body").expect("静态选择器");
    if let Some(body) = document.select(&body_sel).next() {
        walk_sections(&body, &mut sections, &mut current, 0);
    }

    let title = title
        .or_else(|| {
            sections
                .iter()
                .find(|s| s.level == 1 && !s.heading.is_empty())
                .map(|s| s.heading.clone())
        })
        .unwrap_or_default();
    let total_chars = sections.iter().map(|s| s.chars()).sum();

    ParsedDoc {
        title,
        sections,
        total_chars,
    }
}

/// 递归遍历：遇到 h1–h3 开新节，文本追加到当前节（跳过脚本/导航等噪声）
fn walk_sections(
    node: &scraper::ElementRef<'_>,
    sections: &mut Vec<DocSection>,
    current: &mut usize,
    depth: usize,
) {
    use scraper::ElementRef;
    // 深度上限：防深层嵌套 HTML 递归爆栈（超过后停止下钻，已收集的保留）
    const MAX_DEPTH: usize = 256;
    if depth >= MAX_DEPTH {
        return;
    }
    for child in node.children() {
        if let Some(el) = ElementRef::wrap(child) {
            let tag = el.value().name();
            match tag {
                "script" | "style" | "nav" | "header" | "footer" | "aside" | "noscript"
                | "iframe" | "form" | "button" => continue,
                "h1" | "h2" | "h3" => {
                    let level = tag.as_bytes()[1] - b'0';
                    let heading = el
                        .text()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    sections.push(DocSection {
                        level,
                        heading,
                        body: String::new(),
                    });
                    *current = sections.len() - 1;
                }
                _ => walk_sections(&el, sections, current, depth + 1),
            }
        } else if let Some(text) = child.value().as_text() {
            let text = text.trim();
            if !text.is_empty() {
                if sections.is_empty() {
                    sections.push(DocSection {
                        level: 0,
                        heading: "开头".into(),
                        body: String::new(),
                    });
                    *current = 0;
                }
                let body = &mut sections[*current].body;
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(text);
            }
        }
    }
}

/// 大纲一行：`1. [H2] 标题 (1234 字符)`
fn outline_line(index: usize, section: &DocSection) -> String {
    let tag = if section.level == 0 {
        "开头".to_string()
    } else {
        format!("H{}", section.level)
    };
    let heading = if section.heading.is_empty() {
        "（无标题）"
    } else {
        section.heading.as_str()
    };
    format!(
        "  {}. [{}] {} ({} 字符)",
        index + 1,
        tag,
        heading,
        section.chars()
    )
}

/// 渲染结构摘要（纯函数）：标题 + 总字数 + 大纲 + 开头正文（预算内）+ 取节提示
pub fn render_digest(doc: &ParsedDoc, budget: usize) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "【结构摘要】{}\n总字符数: {} · 分节: {}（H1–H3）\n",
        if doc.title.is_empty() {
            "（无标题）"
        } else {
            doc.title.as_str()
        },
        doc.total_chars,
        doc.sections.len()
    ));

    let mut outline = String::from("大纲:\n");
    for (i, section) in doc.sections.iter().enumerate() {
        outline.push_str(&outline_line(i, section));
        outline.push('\n');
    }
    out.push_str(&outline);

    let used = out.chars().count();
    let hint = if doc.sections.is_empty() {
        String::new()
    } else {
        format!(
            "\n提示：想看某节全文，调用 web_fetch 并加参数 section=<n>（1..{}）。",
            doc.sections.len()
        )
    };
    let hint_len = hint.chars().count();
    let mut remaining = budget.saturating_sub(used + hint_len);

    let mut preview = String::from("\n正文摘要（开头）:\n");
    remaining = remaining.saturating_sub(preview.chars().count());
    let mut truncated = false;
    'outer: for section in &doc.sections {
        if section.body.is_empty() {
            continue;
        }
        let header = if section.level == 0 {
            String::new()
        } else {
            format!(
                "\n## {} {}\n",
                "—".repeat(section.level as usize),
                section.heading
            )
        };
        let header_len = header.chars().count();
        if header_len >= remaining {
            truncated = true;
            break;
        }
        preview.push_str(&header);
        remaining -= header_len;
        for ch in section.body.chars() {
            if remaining == 0 {
                truncated = true;
                break 'outer;
            }
            preview.push(ch);
            remaining -= 1;
        }
        preview.push('\n');
    }
    if truncated {
        preview.push_str("\n…（摘要已达预算，用 section=<n> 取整节）");
    }
    if doc.sections.is_empty() {
        preview.push_str("（正文为空）");
    }
    out.push_str(&preview);
    out.push_str(&hint);
    out
}

/// 取第 `index`（1 基）节全文，按 max_chars 截断（纯函数）
pub fn render_section(doc: &ParsedDoc, index: usize, max_chars: usize) -> Result<String, String> {
    if index == 0 || index > doc.sections.len() {
        return Err(format!(
            "section 越界：共 {} 节（1..{}）；不带 section 可先看结构摘要",
            doc.sections.len(),
            doc.sections.len()
        ));
    }
    let section = &doc.sections[index - 1];
    let total = section.chars();
    let mut body: String = section.body.chars().take(max_chars).collect();
    if total > max_chars {
        body.push_str(&format!("\n…(本节显示 {max_chars} 字符，共 {total} 字符)"));
    }
    let tag = if section.level == 0 {
        "开头".to_string()
    } else {
        format!("H{}", section.level)
    };
    Ok(format!(
        "【第 {index} 节 · {tag}】{}\n{body}",
        if section.heading.is_empty() {
            "（无标题）"
        } else {
            section.heading.as_str()
        }
    ))
}

/// 缓存中的一份页面
#[derive(Clone)]
pub struct CachedPage {
    pub status: u16,
    pub content_type: String,
    pub doc: Arc<ParsedDoc>,
    pub fetched_at: Instant,
}

/// URL → 解析后文档的 LRU + TTL 缓存（可独立实例化，便于测试）
pub struct PageCache {
    map: lru::LruCache<String, CachedPage>,
}

impl PageCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            map: lru::LruCache::new(std::num::NonZeroUsize::new(capacity).expect("缓存容量非 0")),
        }
    }

    /// 命中且未过期才返回
    pub fn get(&mut self, url: &str, now: Instant) -> Option<CachedPage> {
        let hit = self.map.get(url).cloned()?;
        if now.duration_since(hit.fetched_at) > PAGE_CACHE_TTL {
            self.map.pop(url);
            return None;
        }
        Some(hit)
    }

    pub fn insert(&mut self, url: &str, page: CachedPage) {
        self.map.put(url.to_string(), page);
    }

    #[allow(dead_code)] // 测试/诊断用
    pub fn len(&self) -> usize {
        self.map.len()
    }

    #[allow(dead_code)] // 测试/诊断用
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

static PAGE_CACHE: LazyLock<Mutex<PageCache>> =
    LazyLock::new(|| Mutex::new(PageCache::new(PAGE_CACHE_CAPACITY)));

fn page_cache() -> &'static Mutex<PageCache> {
    &PAGE_CACHE
}

/// 规范化 URL 作为缓存 key（避免同一页面因大小写/尾斜杠重复缓存）
///
/// 只做安全的最小规范化：scheme/host 小写、去掉默认端口、路径去尾斜杠；
/// query/fragment 原样保留（它们通常代表不同内容）。
pub fn normalize_cache_key(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut u) => {
            let _ = u.set_scheme(&u.scheme().to_ascii_lowercase());
            let host = u.host_str().unwrap_or("").to_ascii_lowercase();
            if !host.is_empty() {
                let _ = u.set_host(Some(&host));
            }
            let path = u.path().trim_end_matches('/').to_string();
            u.set_path(if path.is_empty() { "/" } else { &path });
            u.to_string()
        }
        Err(_) => url.trim_end_matches('/').to_ascii_lowercase(),
    }
}

/// 取缓存（进程级；二次取 section 不重新下载）
pub fn cached_document(url: &str) -> Option<CachedPage> {
    let key = normalize_cache_key(url);
    page_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key, Instant::now())
}

/// 写入缓存（仅缓存成功解析的 HTML 文档）
pub fn store_document(url: &str, status: u16, content_type: &str, doc: Arc<ParsedDoc>) {
    // 只缓存成功页：错误页（404/500/限流页）缓存 1h 会把临时故障放大成"长期错误"
    if !(200..300).contains(&status) {
        return;
    }
    let key = normalize_cache_key(url);
    page_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            &key,
            CachedPage {
                status,
                content_type: content_type.to_string(),
                doc,
                fetched_at: Instant::now(),
            },
        );
}

/// 清空页面缓存（测试隔离用）
#[allow(dead_code)]
pub fn clear_page_cache() {
    let mut guard = page_cache().lock().unwrap_or_else(|e| e.into_inner());
    *guard = PageCache::new(PAGE_CACHE_CAPACITY);
}


#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<!doctype html><html><head><title>示例文档</title></head>
<body>
  <nav>导航噪声</nav>
  <h1>第一章</h1>
  <p>第一章正文，包含一些内容。</p>
  <h2>1.1 小节</h2>
  <p>小节正文。</p>
  <h3>1.1.1 细节</h3>
  <p>细节正文。</p>
  <h1>第二章</h1>
  <p>第二章正文。</p>
</body></html>"#;

    #[test]
    fn test_parse_sections_levels_and_chars() {
        let doc = parse_document_structure(SAMPLE);
        assert_eq!(doc.title, "示例文档");
        // 第 1 节是 H1（开头无独立段落）
        assert_eq!(doc.sections.len(), 4, "应切出 4 节: {:?}", doc.sections);
        assert_eq!(doc.sections[0].level, 1);
        assert_eq!(doc.sections[0].heading, "第一章");
        assert!(doc.sections[0].body.contains("第一章正文"));
        assert_eq!(doc.sections[1].level, 2);
        assert_eq!(doc.sections[1].heading, "1.1 小节");
        assert_eq!(doc.sections[2].level, 3);
        assert!(doc.sections[2].body.contains("细节正文"));
        assert_eq!(doc.sections[3].heading, "第二章");
        // 导航文本不应进正文
        assert!(!doc.sections.iter().any(|s| s.body.contains("导航噪声")));
        // 总字符数 = 各节正文之和
        let sum: usize = doc.sections.iter().map(|s| s.chars()).sum();
        assert_eq!(doc.total_chars, sum);
        assert!(sum > 0);
    }

    #[test]
    fn test_digest_outline_numbering_and_budget() {
        let doc = parse_document_structure(SAMPLE);
        let digest = render_digest(&doc, 600);
        assert!(digest.contains("【结构摘要】示例文档"));
        assert!(digest.contains("总字符数:"));
        // 编号 + 层级 + 标题
        assert!(digest.contains("1. [H1] 第一章"));
        assert!(digest.contains("2. [H2] 1.1 小节"));
        assert!(digest.contains("3. [H3] 1.1.1 细节"));
        assert!(digest.contains("4. [H1] 第二章"));
        // 取节提示
        assert!(digest.contains("section=<n>"));
        // 预算内（600 字符，另加截断提示的少量余量）
        assert!(
            digest.chars().count() <= 600 + 40,
            "摘要应在预算内，实际 {}",
            digest.chars().count()
        );
    }

    #[test]
    fn test_section_render_and_out_of_range_message() {
        let doc = parse_document_structure(SAMPLE);
        let s2 = render_section(&doc, 2, 500).expect("第 2 节应可渲染");
        assert!(s2.contains("【第 2 节 · H2】1.1 小节"), "{s2}");
        assert!(s2.contains("小节正文"));

        // 越界 / 0 → 明确错误文案
        for bad in [0usize, 99] {
            let err = render_section(&doc, bad, 500).unwrap_err();
            assert!(err.contains("section 越界"), "实际: {err}");
            assert!(err.contains("共 4 节"), "应说明总节数: {err}");
        }

        // 截断：max_chars 小于正文长度
        let long = render_section(&doc, 2, 3).expect("应可渲染");
        assert!(long.contains("本节显示 3 字符"), "{long}");
    }

    #[test]
    fn test_page_cache_hit_ttl_and_lru() {
        let doc = Arc::new(parse_document_structure(SAMPLE));
        let mut cache = PageCache::new(2);
        assert!(cache.is_empty());

        let t0 = Instant::now();
        cache.insert(
            "https://example.com/a",
            CachedPage {
                status: 200,
                content_type: "text/html".into(),
                doc: Arc::clone(&doc),
                fetched_at: t0,
            },
        );
        // TTL 内命中
        let hit = cache.get("https://example.com/a", t0 + Duration::from_secs(10));
        assert!(hit.is_some(), "TTL 内应命中");
        assert_eq!(hit.unwrap().doc.title, "示例文档");

        // TTL 过期 → 不命中且被移除
        assert!(
            cache
                .get("https://example.com/a", t0 + PAGE_CACHE_TTL + Duration::from_secs(1))
                .is_none(),
            "过期应失效"
        );
        assert_eq!(cache.len(), 0, "过期条目应被清掉");

        // LRU：容量 2，插 3 条最旧被淘汰
        for (i, url) in ["u1", "u2", "u3"].iter().enumerate() {
            cache.insert(
                url,
                CachedPage {
                    status: 200,
                    content_type: "text/html".into(),
                    doc: Arc::clone(&doc),
                    fetched_at: t0 + Duration::from_secs(i as u64),
                },
            );
        }
        let now = t0 + Duration::from_secs(5);
        assert!(cache.get("u1", now).is_none(), "最旧条目应被 LRU 淘汰");
        assert!(cache.get("u3", now).is_some());
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn test_untrusted_wrapper_still_applied() {
        let wrapped = crate::tools::web::wrap_untrusted("payload");
        assert!(wrapped.starts_with("<untrusted>\n"));
        assert!(wrapped.ends_with("\n</untrusted>"));
        assert!(wrapped.contains("payload"));
    }
}

#[cfg(test)]
mod m_tests {
    use super::*;

    /// 19：缓存 key 规范化（大小写/尾斜杠视为同一页）
    #[test]
    fn test_normalize_cache_key() {
        assert_eq!(
            normalize_cache_key("HTTPS://Example.COM/a/"),
            "https://example.com/a"
        );
        assert_eq!(
            normalize_cache_key("https://example.com/a"),
            "https://example.com/a"
        );
        assert_ne!(
            normalize_cache_key("https://example.com/a?x=1"),
            normalize_cache_key("https://example.com/a")
        );
    }

    /// 19：只缓存 2xx，错误页不进缓存
    #[test]
    fn test_cache_only_success_status() {
        clear_page_cache();
        let doc = Arc::new(parse_document_structure(
            "<html><head><title>T</title></head><body><p>x</p></body></html>",
        ));
        store_document("https://err.example.com/", 404, "text/html", Arc::clone(&doc));
        assert!(cached_document("https://err.example.com/").is_none(), "404 不应缓存");

        store_document("https://ok.example.com/", 200, "text/html", doc);
        assert!(
            cached_document("https://OK.example.com").is_some(),
            "200 应缓存，且 key 已规范化"
        );
        clear_page_cache();
    }
}

#[cfg(test)]
mod s2_tests {
    use super::*;

    /// 9：深层嵌套 HTML 不应爆栈（超过深度上限停止下钻）
    #[test]
    fn test_deep_nesting_does_not_overflow() {
        let depth = 600;
        let mut html = String::from("<html><body>");
        for _ in 0..depth {
            html.push_str("<div>");
        }
        html.push_str("<h1>深层标题</h1><p>深层正文</p>");
        for _ in 0..depth {
            html.push_str("</div>");
        }
        html.push_str("</body></html>");

        // 能正常返回即说明没有栈溢出；深度 600 > 上限 256，深层内容会被截断但不 panic
        let doc = parse_document_structure(&html);
        assert!(doc.sections.len() <= 1, "深层超限不应切出多节: {}", doc.sections.len());
    }
}
