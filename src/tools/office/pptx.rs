//! PowerPoint 读写工具
//!
//! 使用 zip + quick-xml 解析 .pptx（本质是 ZIP 容器），
//! 提取每页幻灯片的文本内容；写入时手工拼装最小 OOXML 包。

use std::io::{Read, Seek, Write};

use async_trait::async_trait;
use quick_xml::Reader;
use quick_xml::events::Event;
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use crate::tools::office::{check_workspace, ensure_parent_dir};
use crate::tools::{ParamDef, ParamType, Tool, ToolError};

/// 读取 PowerPoint 文件，提取每页文字
pub struct ReadPptx;

#[async_trait]
impl Tool for ReadPptx {
    fn name(&self) -> String {
        "read_pptx".into()
    }
    fn description(&self) -> String {
        "读取 PowerPoint(.pptx) 文件，提取每页幻灯片的文字内容".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("path", ParamType::String, "PowerPoint 文件路径(.pptx)"),
            ParamDef::optional(
                "max_slides",
                ParamType::Integer,
                "最多返回的幻灯片数（默认 100）",
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let path = crate::tools::get_string_arg(&args, "path")?;
        let max_slides = args
            .get("max_slides")
            .and_then(|v| v.as_u64())
            .unwrap_or(100) as usize;

        let abs = check_workspace(&path).map_err(ToolError::ExecutionFailed)?;

        let result = tokio::task::spawn_blocking(move || -> Result<String, String> {
            let file = std::fs::File::open(&abs).map_err(|e| format!("打开文件失败: {e}"))?;
            let mut archive =
                zip::ZipArchive::new(file).map_err(|e| format!("解析 ZIP 失败: {e}"))?;

            // 收集所有 ppt/slides/slideN.xml 文件
            let mut slide_files: Vec<(usize, Vec<u8>)> = Vec::new();

            for i in 0..archive.len() {
                let mut entry = archive
                    .by_index(i)
                    .map_err(|e| format!("读取 ZIP 条目失败: {e}"))?;
                let name = entry.name().to_string();

                // 匹配 ppt/slides/slideN.xml
                if name.starts_with("ppt/slides/slide") && name.ends_with(".xml") {
                    // 提取 slide 编号
                    let slide_num = extract_slide_number(&name).unwrap_or(0);
                    let mut buf = Vec::new();
                    entry
                        .read_to_end(&mut buf)
                        .map_err(|e| format!("读取 slide XML 失败: {e}"))?;
                    slide_files.push((slide_num, buf));
                }
            }

            // 按 slide 编号排序
            slide_files.sort_by_key(|(n, _)| *n);

            let total = slide_files.len();
            if total == 0 {
                return Ok(format!("📑 PPTX 文件中没有找到幻灯片"));
            }

            let limited = total.min(max_slides);
            let mut output = format!("📑 PPTX ({total} 页):\n");

            for (i, (_num, xml)) in slide_files.iter().take(limited).enumerate() {
                output.push_str(&format!("\n── 第 {} 页 ──\n", i + 1));
                let texts = extract_text_from_slide(xml);
                for t in &texts {
                    output.push_str(t);
                    output.push('\n');
                }
            }

            if total > limited {
                output.push_str(&format!("\n（截断，共 {total} 页，显示前 {limited} 页）"));
            }

            Ok(output)
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("pptx 线程崩溃: {e}")))?
        .map_err(ToolError::ExecutionFailed)?;

        Ok(result)
    }
}

/// 从文件名 ppt/slides/slide5.xml 提取编号 5
fn extract_slide_number(name: &str) -> Option<usize> {
    // name 形如 "ppt/slides/slide1.xml"
    let basename = name.rsplit('/').next()?;
    // basename = "slide1.xml"
    let num_part = basename.strip_prefix("slide")?;
    // num_part = "1.xml"
    let end = num_part.find('.')?;
    num_part[..end].parse().ok()
}

/// 从 slide XML 中提取所有 <a:t>...</a:t> 文本
fn extract_text_from_slide(xml: &[u8]) -> Vec<String> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(true);

    let mut texts = Vec::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let local = e.name();
                if local.as_ref() == b"a:t" {
                    // 读取文本内容
                    if let Ok(Event::Text(t)) = reader.read_event_into(&mut buf) {
                        let text = t.unescape().unwrap_or_default().to_string();
                        if !text.trim().is_empty() {
                            texts.push(text);
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    texts
}

// ---- write_pptx ----

/// 单页幻灯片输入
struct SlideSpec {
    title: Option<String>,
    bullets: Vec<String>,
}

/// 生成 PowerPoint 文件（每页标题 + 项目符号）
pub struct WritePptx;

#[async_trait]
impl Tool for WritePptx {
    fn name(&self) -> String {
        "write_pptx".into()
    }
    fn description(&self) -> String {
        "生成 PowerPoint(.pptx) 文件。slides 为页数组，每页 {\"title\":\"标题\",\"bullets\":[\"要点1\",\"要点2\"]}"
            .into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("path", ParamType::String, "输出文件路径(.pptx)"),
            ParamDef::required(
                "slides",
                ParamType::Array,
                "幻灯片数组：[{\"title\":\"标题\",\"bullets\":[\"要点1\",\"要点2\"]}, ...]",
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let path = crate::tools::get_string_arg(&args, "path")?;
        let slides = args
            .get("slides")
            .ok_or_else(|| ToolError::MissingParam("slides".into()))?
            .as_array()
            .ok_or_else(|| ToolError::InvalidParam("slides 必须是数组".into()))?;
        if slides.is_empty() {
            return Err(ToolError::InvalidParam("slides 不能为空".into()));
        }

        let mut specs = Vec::with_capacity(slides.len());
        for (i, slide) in slides.iter().enumerate() {
            let title = slide
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let bullets = match slide.get("bullets") {
                None | Some(Value::Null) => Vec::new(),
                Some(value) => value
                    .as_array()
                    .ok_or_else(|| {
                        ToolError::InvalidParam(format!("slides[{i}].bullets 必须是数组"))
                    })?
                    .iter()
                    .map(|b| {
                        b.as_str().map(str::to_string).ok_or_else(|| {
                            ToolError::InvalidParam(format!("slides[{i}].bullets 必须是字符串数组"))
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            };
            if title.is_none() && bullets.is_empty() {
                return Err(ToolError::InvalidParam(format!(
                    "slides[{i}] 至少需要 title 或 bullets"
                )));
            }
            specs.push(SlideSpec { title, bullets });
        }

        let abs = check_workspace(&path).map_err(ToolError::ExecutionFailed)?;
        ensure_parent_dir(&abs).await?;

        let count = specs.len();
        // 先在内存里拼完整个包：生成中途失败不会在目标路径留下半截文件，
        // 也不会毁掉那里原有的 PPT
        let bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
            let mut buf = std::io::Cursor::new(Vec::new());
            build_pptx(&mut buf, &specs)?;
            Ok(buf.into_inner())
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("pptx 写入线程崩溃: {e}")))?
        .map_err(ToolError::ExecutionFailed)?;

        // 与 write_file 一致：先写 tmp 再 rename，替换目标是原子操作
        let tmp_path = format!("{abs}.write_pptx.tmp");
        // create_new：tmp 路径上已有文件（含指向别处的链接）时直接报错，
        // 不会覆盖它、也不会跟随链接去截断工作目录外或受保护的文件
        let mut tmp = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .await
            .map_err(ToolError::Io)?;
        let write_res = tmp.write_all(&bytes).await;
        // 替换 / 清理之前确保句柄已关闭（Windows 上被占用的文件既不能被替换，也删不干净）
        drop(tmp.into_std().await);
        // tmp 没写完整就不留着：半截文件没有用途，还会挡住下一次写入
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(ToolError::Io(e));
        }
        tokio::fs::rename(&tmp_path, &abs).await.map_err(|e| {
            // rename 失败时尽力清理 tmp 文件
            let _ = std::fs::remove_file(&tmp_path);
            ToolError::Io(e)
        })?;

        Ok(format!("✅ 已生成 {path} ({count} 页)"))
    }
}

/// 写入一个 ZIP 部件
fn write_part<W: Write + Seek>(
    zip: &mut zip::ZipWriter<W>,
    name: &str,
    content: &str,
    options: zip::write::SimpleFileOptions,
) -> Result<(), String> {
    zip.start_file(name, options)
        .map_err(|e| format!("写入 {name} 失败: {e}"))?;
    zip.write_all(content.as_bytes())
        .map_err(|e| format!("写入 {name} 失败: {e}"))
}

/// 生成最小但完整的 PPTX 包（母版 + 空白版式 + 主题 + 幻灯片）
fn build_pptx<W: Write + Seek>(writer: W, slides: &[SlideSpec]) -> Result<(), String> {
    let mut zip = zip::ZipWriter::new(writer);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);

    write_part(
        &mut zip,
        "[Content_Types].xml",
        &content_types_xml(slides.len()),
        options,
    )?;
    write_part(&mut zip, "_rels/.rels", ROOT_RELS_XML, options)?;
    write_part(
        &mut zip,
        "ppt/presentation.xml",
        &presentation_xml(slides.len()),
        options,
    )?;
    write_part(
        &mut zip,
        "ppt/_rels/presentation.xml.rels",
        &presentation_rels_xml(slides.len()),
        options,
    )?;
    write_part(
        &mut zip,
        "ppt/slideMasters/slideMaster1.xml",
        SLIDE_MASTER_XML,
        options,
    )?;
    write_part(
        &mut zip,
        "ppt/slideMasters/_rels/slideMaster1.xml.rels",
        SLIDE_MASTER_RELS_XML,
        options,
    )?;
    write_part(
        &mut zip,
        "ppt/slideLayouts/slideLayout1.xml",
        SLIDE_LAYOUT_XML,
        options,
    )?;
    write_part(
        &mut zip,
        "ppt/slideLayouts/_rels/slideLayout1.xml.rels",
        SLIDE_LAYOUT_RELS_XML,
        options,
    )?;
    write_part(&mut zip, "ppt/theme/theme1.xml", THEME_XML, options)?;

    for (i, slide) in slides.iter().enumerate() {
        write_part(
            &mut zip,
            &format!("ppt/slides/slide{}.xml", i + 1),
            &slide_xml(slide),
            options,
        )?;
        write_part(
            &mut zip,
            &format!("ppt/slides/_rels/slide{}.xml.rels", i + 1),
            SLIDE_RELS_XML,
            options,
        )?;
    }

    zip.finish().map_err(|e| format!("打包 pptx 失败: {e}"))?;
    Ok(())
}

/// XML 文本转义，并替换 XML 1.0 不允许的字符
///
/// 标题 / 要点里的控制字符（如 PDF 提取文本常见的换页符 `\u{0C}`、垂直制表符 `\u{0B}`）
/// 和非字符 U+FFFE / U+FFFF 会让 slideN.xml 不再良构，PowerPoint 打开时提示修复并丢弃该页内容；
/// 这类字符替换为 U+FFFD。
fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // XML 1.0 的 Char 产生式：#x9 | #xA | #xD | [#x20-#xD7FF] | [#xE000-#xFFFD] | [#x10000-#x10FFFF]
            '\t'
            | '\n'
            | '\r'
            | '\u{20}'..='\u{D7FF}'
            | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}' => out.push(ch),
            _ => out.push('\u{FFFD}'),
        }
    }
    out
}

/// 每页幻灯片对应的内容类型
fn content_types_xml(slide_count: usize) -> String {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>
<Override PartName="/ppt/slideMasters/slideMaster1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml"/>
<Override PartName="/ppt/slideLayouts/slideLayout1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml"/>
<Override PartName="/ppt/theme/theme1.xml" ContentType="application/vnd.openxmlformats-officedocument.theme+xml"/>
"#,
    );
    for i in 1..=slide_count {
        xml.push_str(&format!(
            r#"<Override PartName="/ppt/slides/slide{i}.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
"#
        ));
    }
    xml.push_str("</Types>");
    xml
}

/// 演示文稿主部件：母版引用 + 幻灯片列表 + 16:9 画布
fn presentation_xml(slide_count: usize) -> String {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:presentation xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
<p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst>
<p:sldIdLst>"#,
    );
    for i in 0..slide_count {
        xml.push_str(&format!(
            r#"<p:sldId id="{}" r:id="rId{}"/>"#,
            256 + i,
            i + 2
        ));
    }
    xml.push_str(
        r#"</p:sldIdLst>
<p:sldSz cx="12192000" cy="6858000"/>
<p:notesSz cx="6858000" cy="9144000"/>
</p:presentation>"#,
    );
    xml
}

/// 演示文稿关系：rId1 母版，rId2.. 幻灯片，最后一页之后是主题
fn presentation_rels_xml(slide_count: usize) -> String {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="slideMasters/slideMaster1.xml"/>
"#,
    );
    for i in 1..=slide_count {
        xml.push_str(&format!(
            r#"<Relationship Id="rId{}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide{i}.xml"/>
"#,
            i + 1
        ));
    }
    xml.push_str(&format!(
        r#"<Relationship Id="rId{}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/>
</Relationships>"#,
        slide_count + 2
    ));
    xml
}

/// 单页幻灯片：标题文本框 + 项目符号文本框
fn slide_xml(spec: &SlideSpec) -> String {
    let mut shapes = String::new();

    if let Some(title) = &spec.title {
        shapes.push_str(&format!(
            r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="609600" y="365760"/><a:ext cx="10972800" cy="1143000"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:noFill/></p:spPr><p:txBody><a:bodyPr wrap="square"><a:normAutofit/></a:bodyPr><a:lstStyle/><a:p><a:r><a:rPr lang="zh-CN" sz="3200" b="1"/><a:t>{}</a:t></a:r></a:p></p:txBody></p:sp>"#,
            xml_escape(title)
        ));
    }

    if !spec.bullets.is_empty() {
        let mut paragraphs = String::new();
        for bullet in &spec.bullets {
            paragraphs.push_str(&format!(
                r#"<a:p><a:pPr marL="285750" indent="-285750"><a:buFont typeface="Arial"/><a:buChar char="•"/></a:pPr><a:r><a:rPr lang="zh-CN" sz="2000"/><a:t>{}</a:t></a:r></a:p>"#,
                xml_escape(bullet)
            ));
        }
        shapes.push_str(&format!(
            r#"<p:sp><p:nvSpPr><p:cNvPr id="3" name="Content 1"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="609600" y="1600200"/><a:ext cx="10972800" cy="4419600"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:noFill/></p:spPr><p:txBody><a:bodyPr wrap="square"><a:normAutofit/></a:bodyPr><a:lstStyle/>{paragraphs}</p:txBody></p:sp>"#
        ));
    }

    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>{shapes}</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sld>"#
    )
}

const ROOT_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>
</Relationships>"#;

const SLIDE_MASTER_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldMaster xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
<p:cSld><p:bg><p:bgRef idx="1001"><a:schemeClr val="bg1"/></p:bgRef></p:bg><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/></p:spTree></p:cSld>
<p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" hlink="hlink" folHlink="folHlink"/>
<p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst>
<p:txStyles><p:titleStyle><a:lvl1pPr><a:defRPr sz="3200" b="1"/></a:lvl1pPr></p:titleStyle><p:bodyStyle><a:lvl1pPr><a:defRPr sz="2000"/></a:lvl1pPr></p:bodyStyle><p:otherStyle><a:lvl1pPr><a:defRPr/></a:lvl1pPr></p:otherStyle></p:txStyles>
</p:sldMaster>"#;

const SLIDE_MASTER_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="../theme/theme1.xml"/>
</Relationships>"#;

const SLIDE_LAYOUT_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldLayout xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" type="blank" preserve="1">
<p:cSld name="Blank"><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/></p:spTree></p:cSld>
<p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr>
</p:sldLayout>"#;

const SLIDE_LAYOUT_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="../slideMasters/slideMaster1.xml"/>
</Relationships>"#;

const SLIDE_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
</Relationships>"#;

const THEME_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="Office">
<a:themeElements>
<a:clrScheme name="Office">
<a:dk1><a:sysClr val="windowText" lastClr="000000"/></a:dk1>
<a:lt1><a:sysClr val="window" lastClr="FFFFFF"/></a:lt1>
<a:dk2><a:srgbClr val="44546A"/></a:dk2>
<a:lt2><a:srgbClr val="E7E6E6"/></a:lt2>
<a:accent1><a:srgbClr val="4472C4"/></a:accent1>
<a:accent2><a:srgbClr val="ED7D31"/></a:accent2>
<a:accent3><a:srgbClr val="A5A5A5"/></a:accent3>
<a:accent4><a:srgbClr val="FFC000"/></a:accent4>
<a:accent5><a:srgbClr val="5B9BD5"/></a:accent5>
<a:accent6><a:srgbClr val="70AD47"/></a:accent6>
<a:hlink><a:srgbClr val="0563C1"/></a:hlink>
<a:folHlink><a:srgbClr val="954F72"/></a:folHlink>
</a:clrScheme>
<a:fontScheme name="Office">
<a:majorFont><a:latin typeface="Calibri Light"/><a:ea typeface=""/><a:cs typeface=""/></a:majorFont>
<a:minorFont><a:latin typeface="Calibri"/><a:ea typeface=""/><a:cs typeface=""/></a:minorFont>
</a:fontScheme>
<a:fmtScheme name="Office">
<a:fillStyleLst>
<a:solidFill><a:schemeClr val="phClr"/></a:solidFill>
<a:solidFill><a:schemeClr val="phClr"><a:tint val="50000"/></a:schemeClr></a:solidFill>
<a:solidFill><a:schemeClr val="phClr"><a:shade val="50000"/></a:schemeClr></a:solidFill>
</a:fillStyleLst>
<a:lnStyleLst>
<a:ln w="6350" cap="flat" cmpd="sng" algn="ctr"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill><a:prstDash val="solid"/></a:ln>
<a:ln w="12700" cap="flat" cmpd="sng" algn="ctr"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill><a:prstDash val="solid"/></a:ln>
<a:ln w="19050" cap="flat" cmpd="sng" algn="ctr"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill><a:prstDash val="solid"/></a:ln>
</a:lnStyleLst>
<a:effectStyleLst>
<a:effectStyle><a:effectLst/></a:effectStyle>
<a:effectStyle><a:effectLst/></a:effectStyle>
<a:effectStyle><a:effectLst/></a:effectStyle>
</a:effectStyleLst>
<a:bgFillStyleLst>
<a:solidFill><a:schemeClr val="phClr"/></a:solidFill>
<a:solidFill><a:schemeClr val="phClr"><a:tint val="95000"/></a:schemeClr></a:solidFill>
<a:solidFill><a:schemeClr val="phClr"><a:shade val="95000"/></a:schemeClr></a:solidFill>
</a:bgFillStyleLst>
</a:fmtScheme>
</a:themeElements>
</a:theme>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_slide_number() {
        assert_eq!(extract_slide_number("ppt/slides/slide1.xml"), Some(1));
        assert_eq!(extract_slide_number("ppt/slides/slide10.xml"), Some(10));
        assert_eq!(extract_slide_number("ppt/slides/foo.xml"), None);
    }

    #[test]
    fn test_extract_text_from_slide() {
        let xml = br#"<?xml version="1.0"?>
        <sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <a:t>Title</a:t>
            <a:t>Content1</a:t>
            <a:t>Content2</a:t>
        </sld>"#;
        let texts = extract_text_from_slide(xml);
        assert_eq!(texts.len(), 3);
        assert_eq!(texts[0], "Title");
        assert_eq!(texts[1], "Content1");
    }

    /// 4.3-K：生成的 PPTX 结构完整，文本可被自身的读取逻辑解析
    #[test]
    fn test_build_pptx_structure() {
        let slides = vec![
            SlideSpec {
                title: Some("标题 & <演示>".into()),
                bullets: vec!["要点一".into(), "要点二".into()],
            },
            SlideSpec {
                title: None,
                bullets: vec!["只有正文".into()],
            },
        ];

        let mut cursor = std::io::Cursor::new(Vec::new());
        build_pptx(&mut cursor, &slides).expect("生成 pptx 失败");

        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(cursor.into_inner()))
            .expect("解析生成的 pptx 失败");
        for name in [
            "[Content_Types].xml",
            "_rels/.rels",
            "ppt/presentation.xml",
            "ppt/_rels/presentation.xml.rels",
            "ppt/slideMasters/slideMaster1.xml",
            "ppt/slideLayouts/slideLayout1.xml",
            "ppt/theme/theme1.xml",
            "ppt/slides/slide1.xml",
            "ppt/slides/slide2.xml",
        ] {
            assert!(archive.by_name(name).is_ok(), "缺少部件 {name}");
        }

        // 第 1 页：标题与要点都能被读取，且 XML 已转义
        let mut xml1 = Vec::new();
        archive
            .by_name("ppt/slides/slide1.xml")
            .unwrap()
            .read_to_end(&mut xml1)
            .unwrap();
        let texts = extract_text_from_slide(&xml1);
        assert_eq!(texts, vec!["标题 & <演示>", "要点一", "要点二"]);

        // 第 2 页：只有正文时不应生成标题形状
        let mut xml2 = String::new();
        archive
            .by_name("ppt/slides/slide2.xml")
            .unwrap()
            .read_to_string(&mut xml2)
            .unwrap();
        assert!(xml2.contains("只有正文"));
        assert!(!xml2.contains("Title 1"));
    }

    /// slides 为空时直接拒绝
    #[test]
    fn test_write_pptx_rejects_empty_slides() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(WritePptx.execute(serde_json::json!({
            "path": "unused.pptx",
            "slides": []
        })));
        assert!(matches!(result, Err(ToolError::InvalidParam(_))));
    }

    /// 4.3-K：write_pptx 生成的文件可被 read_pptx 读回
    #[test]
    fn test_write_pptx_roundtrip() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let path_str = dir.path().join("deck.pptx").to_string_lossy().to_string();
        // 目标位置先放一个旧文件：证明旧文件被整个换掉，而不是被追加或跳过
        std::fs::write(dir.path().join("deck.pptx"), "OLD").unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();

        rt.block_on(WritePptx.execute(serde_json::json!({
            "path": &path_str,
            "slides": [
                {"title": "第一页", "bullets": ["甲", "乙"]},
                {"title": "第二页"}
            ]
        })))
        .expect("生成 pptx 失败");

        let content = rt
            .block_on(ReadPptx.execute(serde_json::json!({ "path": &path_str })))
            .expect("读回 pptx 失败");
        assert!(content.contains("第一页"), "{content}");
        assert!(content.contains("甲"), "{content}");
        assert!(content.contains("第二页"), "{content}");
        assert_ne!(
            std::fs::read(dir.path().join("deck.pptx")).unwrap(),
            b"OLD",
            "原有文件应被新内容替换"
        );
        // 先写 tmp 再 rename：成功后不留临时文件（失败路径见 test_write_pptx_cleans_tmp_when_rename_fails）
        assert!(
            !dir.path().join("deck.pptx.write_pptx.tmp").exists(),
            "临时文件未清理"
        );
    }

    /// rename 失败（目标位置是已存在的目录）：返回错误、不残留 tmp、该目录原样保留
    #[test]
    fn test_write_pptx_cleans_tmp_when_rename_fails() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        std::fs::create_dir(dir.path().join("deck.pptx")).unwrap();
        let path_str = dir.path().join("deck.pptx").to_string_lossy().to_string();
        let rt = tokio::runtime::Runtime::new().unwrap();

        rt.block_on(WritePptx.execute(serde_json::json!({
            "path": &path_str,
            "slides": [{"title": "标题"}]
        })))
        .expect_err("目标位置是目录时 rename 必须失败");
        assert!(
            dir.path().join("deck.pptx").is_dir(),
            "已存在的目录不应被改动"
        );
        assert!(
            !dir.path().join("deck.pptx.write_pptx.tmp").exists(),
            "rename 失败后临时文件应被清理"
        );
    }

    /// tmp 路径上已有文件：不覆盖也不跟随，直接报错，已有文件与目标文件都保持原样
    #[test]
    fn test_write_pptx_refuses_existing_tmp_file() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        std::fs::write(dir.path().join("deck.pptx"), "OLD").unwrap();
        std::fs::write(dir.path().join("deck.pptx.write_pptx.tmp"), "KEEP").unwrap();
        let path_str = dir.path().join("deck.pptx").to_string_lossy().to_string();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let err = rt
            .block_on(WritePptx.execute(serde_json::json!({
                "path": &path_str,
                "slides": [{"title": "标题"}]
            })))
            .expect_err("tmp 路径已被占用时必须报错");
        assert!(
            matches!(err, ToolError::Io(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists),
            "应为 AlreadyExists，实际: {err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("deck.pptx")).unwrap(),
            "OLD",
            "目标文件不应被改动"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("deck.pptx.write_pptx.tmp")).unwrap(),
            "KEEP",
            "tmp 路径上已有的文件不应被覆盖"
        );
    }

    /// tmp 路径上是指向工作目录外的符号链接：写入不跟随链接，外部文件内容不变
    #[cfg(any(unix, windows))]
    #[test]
    fn test_write_pptx_tmp_symlink_not_followed() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let outside = tempfile::tempdir().expect("创建临时目录失败");
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "KEEP_OUTSIDE").unwrap();
        let tmp = dir.path().join("deck.pptx.write_pptx.tmp");

        // 无权限创建符号链接时（如 Windows 未开启开发者模式）跳过本用例
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&secret, &tmp).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&secret, &tmp).is_ok();
        if !linked {
            eprintln!("跳过：当前环境无法创建符号链接");
            return;
        }

        let path_str = dir.path().join("deck.pptx").to_string_lossy().to_string();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(WritePptx.execute(serde_json::json!({
                "path": &path_str,
                "slides": [{"title": "标题"}]
            })))
            .expect_err("tmp 路径被符号链接占用时必须报错");
        assert!(
            matches!(err, ToolError::Io(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists),
            "应为 AlreadyExists，实际: {err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&secret).unwrap(),
            "KEEP_OUTSIDE",
            "不应经 tmp 符号链接改动工作目录外的文件"
        );
    }

    /// 与 write_file 同一口径：受保护文件不可被 write_pptx 覆盖
    #[test]
    fn test_write_pptx_rejects_protected_file() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let env = dir.path().join(".env");
        std::fs::write(&env, "KEEP=1").unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let err = rt
            .block_on(WritePptx.execute(serde_json::json!({
                "path": env.to_string_lossy(),
                "slides": [{"title": "标题"}]
            })))
            .expect_err("必须拒绝写入受保护文件");
        assert!(
            err.to_string().contains("受保护文件"),
            "错误信息应说明受保护，实际: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&env).unwrap(),
            "KEEP=1",
            "受保护文件内容不应被改动"
        );
    }

    /// XML 1.0 不允许的控制字符 / 非字符不能原样进入 slide XML（否则生成的 PPTX 损坏）
    #[test]
    fn test_xml_escape_replaces_illegal_xml_chars() {
        assert_eq!(
            xml_escape("a\u{0C}b\u{0B}\u{0}c\u{FFFE}\u{FFFF}d\u{1F}"),
            "a\u{FFFD}b\u{FFFD}\u{FFFD}c\u{FFFD}\u{FFFD}d\u{FFFD}"
        );
        // 合法字符原样保留：制表 / 换行 / 回车、中文、emoji
        assert_eq!(xml_escape("a\tb\nc\rd 中文 🚀"), "a\tb\nc\rd 中文 🚀");
    }
}
