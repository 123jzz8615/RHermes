//! 知识库学习工具组（kb_*）

use rusqlite::OptionalExtension;

use serde_json::Value;

use crate::tools::{ParamDef, ParamType, Tool, ToolError};

// ---------------------------------------------------------------------------
// 知识库学习工具组（kb_*）— 见 src/knowledge/
// ---------------------------------------------------------------------------

/// 建知识库：Agent 先用 LLM 从主题/资料抽取 nodes+edges JSON，再调本工具落库
pub struct KbCreate;

#[async_trait::async_trait]
impl Tool for KbCreate {
    fn name(&self) -> String {
        "kb_create".into()
    }
    fn description(&self) -> String {
        "创建知识库。参数: topic(库名), nodes(JSON数组[{name,summary}]), edges(JSON数组[{from,to,relation}]), source(topic|file:路径)。topic 必须使用用户提供的原名（中文名直接支持，无需转英文或下划线）。节点规模由内容决定，关系类型: 依赖/包含/相关。".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::new("topic", ParamType::String, "知识库名称", true),
            ParamDef::new("nodes", ParamType::String, "节点JSON数组", true),
            ParamDef::new("edges", ParamType::String, "边JSON数组", false),
            ParamDef::new(
                "source",
                ParamType::String,
                "来源: topic 或 file:路径",
                false,
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        use crate::knowledge as kb;
        let topic = str_arg(&args, "topic")?;
        let nodes_json = str_arg(&args, "nodes")?;
        let source = args
            .get("source")
            .and_then(|v| v.as_str())
            .unwrap_or("topic")
            .to_string();

        let nodes: Vec<kb::store::NodeIn> = serde_json::from_str(&nodes_json)
            .map_err(|e| ToolError::InvalidParam(format!("nodes JSON 解析失败: {e}")))?;
        if nodes.is_empty() {
            return Err(ToolError::InvalidParam("nodes 不能为空".into()));
        }
        let edges: Vec<kb::store::EdgeIn> = match args.get("edges").and_then(|v| v.as_str()) {
            Some(ej) => serde_json::from_str(ej)
                .map_err(|e| ToolError::InvalidParam(format!("edges JSON 解析失败: {e}")))?,
            None => Vec::new(),
        };

        let conn = kb::open_db()
            .map_err(|e| ToolError::ExecutionFailed(format!("打开知识库失败: {e}")))?;
        let tid = kb::store::create_topic(&conn, &topic, &source)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let n = kb::store::add_nodes(&conn, tid, &nodes)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let (e_ok, e_skip) = kb::store::add_edges(&conn, tid, &edges)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        kb::store::recompute_layers(&conn, tid)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

        Ok(format!(
            "知识库 '{topic}' 创建成功：{n} 个知识点，{e_ok} 条关系（跳过 {e_skip} 条无效）。用 kb_graph 生成图谱，kb_learn 开始学习。"
        ))
    }
}

/// 向已有知识库追加知识点（分段建库用）
///
/// 大文件/多文件学习场景：Agent 逐段阅读后分批追加节点，
/// 全部追加完成后再 kb_graph 出图、kb_learn 开始教学。
pub struct KbAppend;

#[async_trait::async_trait]
impl Tool for KbAppend {
    fn name(&self) -> String {
        "kb_append".into()
    }
    fn description(&self) -> String {
        "向已有知识库追加知识点（分段建库）。参数: topic(库名，须已存在), nodes(JSON数组[{name,summary}]), edges(JSON数组[{from,to,relation}])。重复节点自动跳过。".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::new("topic", ParamType::String, "知识库名称（须已存在）", true),
            ParamDef::new("nodes", ParamType::String, "节点JSON数组", true),
            ParamDef::new("edges", ParamType::String, "边JSON数组", false),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        use crate::knowledge as kb;
        let topic = str_arg(&args, "topic")?;
        let nodes_json = str_arg(&args, "nodes")?;

        let nodes: Vec<kb::store::NodeIn> = serde_json::from_str(&nodes_json)
            .map_err(|e| ToolError::InvalidParam(format!("nodes JSON 解析失败: {e}")))?;
        if nodes.is_empty() {
            return Err(ToolError::InvalidParam("nodes 不能为空".into()));
        }
        let edges: Vec<kb::store::EdgeIn> = match args.get("edges").and_then(|v| v.as_str()) {
            Some(ej) => serde_json::from_str(ej)
                .map_err(|e| ToolError::InvalidParam(format!("edges JSON 解析失败: {e}")))?,
            None => Vec::new(),
        };

        let conn = kb::open_db()
            .map_err(|e| ToolError::ExecutionFailed(format!("打开知识库失败: {e}")))?;
        let tid = kb::store::topic_id(&conn, &topic)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?
            .ok_or_else(|| {
                ToolError::InvalidParam(format!("知识库 '{topic}' 不存在，请先用 kb_create 创建"))
            })?;
        let n = kb::store::add_nodes(&conn, tid, &nodes)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let (e_ok, e_skip) = kb::store::add_edges(&conn, tid, &edges)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        kb::store::recompute_layers(&conn, tid)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

        Ok(format!(
            "知识库 '{topic}' 追加成功：新增 {n} 个知识点（重复跳过），{e_ok} 条关系（跳过 {e_skip} 条无效）。"
        ))
    }
}

/// 生成图谱（浏览器 HTML）+ 返回终端概览
pub struct KbGraph {
    pub review_floor: i64,
}

impl KbGraph {
    pub fn new(review_floor: i64) -> Self {
        Self { review_floor }
    }
}

#[async_trait::async_trait]
impl Tool for KbGraph {
    fn name(&self) -> String {
        "kb_graph".into()
    }
    fn description(&self) -> String {
        "生成知识图谱（SVG HTML，浏览器查看）。参数: topic。返回文件路径+进度概览。节点颜色按当前有效掌握度（遗忘后自动降档变浅）：灰=未学习/黄=初识/浅绿=掌握中/亮绿=精通。".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![ParamDef::new(
            "topic",
            ParamType::String,
            "知识库名称",
            true,
        )]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        use crate::knowledge as kb;
        let topic = str_arg(&args, "topic")?;
        let conn = kb::open_db().map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let tid = kb::store::topic_id(&conn, &topic)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?
            .ok_or_else(|| {
                ToolError::InvalidParam(format!("知识库 '{topic}' 不存在，先 kb_create"))
            })?;

        let snap = kb::store::snapshot(&conn, tid)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let st = kb::store::stats(&conn, tid, self.review_floor)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

        let mut path = kb::graphs_dir();
        path.push(format!("{}.html", sanitize_filename(&topic)));
        kb::svg::render_svg(&snap, &st, &path)
            .map_err(|e| ToolError::ExecutionFailed(format!("图谱渲染失败: {e}")))?;

        let mut overview = format!(
            "图谱已生成 -> {}\n学习进度 {}/{} 节点点亮 · 平均掌握度 {}%{}\n",
            path.display(),
            st.lit_nodes,
            st.total_nodes,
            st.avg_mastery,
            if st.due_reviews > 0 {
                format!(" · 待复习 {} 个", st.due_reviews)
            } else {
                String::new()
            }
        );
        let mut by_layer: Vec<(i64, Vec<&kb::store::NodeRow>)> = Vec::new();
        for node in &snap.nodes {
            if let Some(slot) = by_layer.iter_mut().find(|(l, _)| *l == node.layer) {
                slot.1.push(node);
            } else {
                by_layer.push((node.layer, vec![node]));
            }
        }
        for (layer, nodes) in by_layer {
            overview.push_str(&format!("\nL{layer}: "));
            for node in nodes {
                let sym = match kb::store::mastery_stage(node.mastery) {
                    0 => "░",
                    1 => "◐",
                    2 => "◉",
                    _ => "●",
                };
                overview.push_str(&format!("{sym}{}({}%) ", node.name, node.mastery));
            }
        }
        Ok(overview)
    }
}

/// 学习会话：返回下一个该学的节点（拓扑序+薄弱优先）+ 上下文
pub struct KbLearn {
    pub review_floor: i64,
}

impl KbLearn {
    pub fn new(review_floor: i64) -> Self {
        Self { review_floor }
    }
}

#[async_trait::async_trait]
impl Tool for KbLearn {
    fn name(&self) -> String {
        "kb_learn".into()
    }
    fn description(&self) -> String {
        "学习一个知识点。参数: topic, node(可选，默认自动选下一个)。调度：① 到期复习（effective < review_floor，effective 升序）→ ② 未学（layer/id 升序）→ ③ 薄弱巩固（effective<80 升序）。返回节点摘要+前置/后续关联+学习或复习轮标记+难度 EF（1.3–2.8，越低越难，可据此调整讲解深度），Agent 据此讲解或检验后用 kb_quiz 验证。".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::new("topic", ParamType::String, "知识库名称", true),
            ParamDef::new(
                "node",
                ParamType::String,
                "节点名（可选，默认自动选择）",
                false,
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        use crate::knowledge as kb;
        let topic = str_arg(&args, "topic")?;
        let conn = kb::open_db().map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let tid = kb::store::topic_id(&conn, &topic)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?
            .ok_or_else(|| ToolError::InvalidParam(format!("知识库 '{topic}' 不存在")))?;

        let picked = match args.get("node").and_then(|v| v.as_str()) {
            Some(n) => kb::store::find_node(&conn, tid, n, self.review_floor)
                .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?
                .ok_or_else(|| ToolError::InvalidParam(format!("节点 '{n}' 不存在")))?,
            None => kb::store::next_node(&conn, tid, self.review_floor)
                .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?
                .ok_or_else(|| {
                    ToolError::ExecutionFailed(format!(
                        "全部节点有效掌握 ≥ {}，学习完成！用 kb_stats 看战绩",
                        self.review_floor
                    ))
                })?,
        };
        let node = &picked.node;

        let (prereq, next) = kb::store::node_context(&conn, tid, &node.name)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        // 复习轮不重复计入学习步数（步数只统计新学推进）
        if !picked.is_review {
            kb::store::log_session(&conn, tid, &node.name)
                .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        }

        let head = if picked.is_review {
            format!(
                "【复习轮·到期】{}（层L{}，当前有效 {}% · 历史 {}%，上次复习 {} 天前，难度 EF {:.1}）",
                node.name,
                node.layer,
                picked.effective_mastery,
                node.mastery,
                picked.days_since.unwrap_or(0),
                node.easiness
            )
        } else if node.mastery > 0 {
            format!(
                "【学习节点】{}（层L{}，当前有效 {}% · 历史 {}%，难度 EF {:.1}）",
                node.name, node.layer, picked.effective_mastery, node.mastery, node.easiness
            )
        } else {
            format!(
                "【学习节点】{}（层L{}，当前有效 {}%）",
                node.name, node.layer, picked.effective_mastery
            )
        };
        let tail = if picked.is_review {
            "【复习要求】该知识点已达标但记忆已衰减，请勿重复讲授。就易错点/关键原理向用户提出 1 个检验性问题，待用户作答后判定 score 并用 kb_quiz 回填；判分后不要询问用户是否继续，直接调用 kb_learn 取下一个知识点，直到 kb_learn 返回「学习完成」或用户明确喊停。"
        } else {
            "【持续教学】请就以上知识点向用户讲解（一段一问），讲完立即用 kb_quiz 出题并判分。判分后不要询问用户是否继续，直接调用 kb_learn 取下一个知识点继续讲；如此循环，直到 kb_learn 返回「学习完成」或用户明确喊停。"
        };

        Ok(format!(
            "{head}\n【摘要】{}\n【前置】{}\n【后续】{}\n---\n{tail}",
            if node.summary.is_empty() {
                "（无预置摘要，请根据主题上下文讲解）"
            } else {
                &node.summary
            },
            if prereq.is_empty() {
                "无".to_string()
            } else {
                prereq.join("、")
            },
            if next.is_empty() {
                "无".to_string()
            } else {
                next.join("、")
            },
        ))
    }
}

/// 测验：Agent 出题判分后回填，或从预留题库抽题
pub struct KbQuiz;

#[async_trait::async_trait]
impl Tool for KbQuiz {
    fn name(&self) -> String {
        "kb_quiz".into()
    }
    fn description(&self) -> String {
        "记录测验结果并更新掌握度(EMA)。参数: topic, node, score(0-100), question, answer(用户作答)。或 draw=true 从题库抽题。同节点同日取最高分防刷分。".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::new("topic", ParamType::String, "知识库名称", true),
            ParamDef::new("node", ParamType::String, "节点名", true),
            ParamDef::new("score", ParamType::Integer, "得分 0-100", false),
            ParamDef::new("question", ParamType::String, "题目（记录用）", false),
            ParamDef::new("answer", ParamType::String, "用户作答（记录用）", false),
            ParamDef::new(
                "draw",
                ParamType::Boolean,
                "true=从题库抽题（预留功能）",
                false,
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        use crate::knowledge as kb;
        let topic = str_arg(&args, "topic")?;
        let node_name = str_arg(&args, "node")?;
        let conn = kb::open_db().map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let tid = kb::store::topic_id(&conn, &topic)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?
            .ok_or_else(|| ToolError::InvalidParam(format!("知识库 '{topic}' 不存在")))?;
        let node_id: i64 = conn
            .query_row(
                "SELECT id FROM nodes WHERE topic_id = ?1 AND name = ?2",
                rusqlite::params![tid, node_name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?
            .ok_or_else(|| ToolError::InvalidParam(format!("节点 '{node_name}' 不存在")))?;

        if args.get("draw").and_then(|v| v.as_bool()).unwrap_or(false) {
            let qs = kb::store::draw_questions(&conn, node_id, 3)
                .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
            if qs.is_empty() {
                return Ok("题库暂无此节点题目（MVP 未填充）。请 Agent 自由出题：向用户提问后，将判分结果以 score 回填 kb_quiz。".to_string());
            }
            let lines: Vec<String> = qs
                .iter()
                .map(|(q, opts, _)| format!("题: {q}\n选项: {opts}"))
                .collect();
            return Ok(format!(
                "从题库抽出 {} 题:\n{}",
                qs.len(),
                lines.join("\n\n")
            ));
        }

        let score = args
            .get("score")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| ToolError::MissingParam("score (0-100)".into()))?;
        let question = args.get("question").and_then(|v| v.as_str()).unwrap_or("");
        let answer = args.get("answer").and_then(|v| v.as_str()).unwrap_or("");

        let (mastery, applied) = kb::store::record_quiz(&conn, node_id, score, question, answer)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let stage = kb::store::stage_name(kb::store::mastery_stage(mastery));
        if applied {
            Ok(format!(
                "已记录：'{node_name}' 掌握度 -> {mastery}%（{stage}）。\n【持续教学】不要询问用户是否继续，立即调用 kb_learn(topic=\"{topic}\") 取下一个知识点继续讲，直到全部掌握（kb_learn 返回「学习完成」）或用户喊停。"
            ))
        } else {
            Ok(format!(
                "今日该节点已有更高分，本次不计入。'{node_name}' 掌握度保持 {mastery}%（{stage}）。\n【持续教学】继续调用 kb_learn(topic=\"{topic}\") 取下一个知识点讲解。"
            ))
        }
    }
}

/// 学习统计（终端 Bento / HTML Bento）
pub struct KbStatsTool {
    pub review_floor: i64,
}

impl KbStatsTool {
    pub fn new(review_floor: i64) -> Self {
        Self { review_floor }
    }
}

#[async_trait::async_trait]
impl Tool for KbStatsTool {
    fn name(&self) -> String {
        "kb_stats".into()
    }
    fn description(&self) -> String {
        "学习统计。参数: topic, html(true=生成浏览器Bento面板)。终端默认输出 Bento 风格战绩，含遗忘曲线相关字段（有效掌握度均值、平均保持率、到期复习清单）。".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::new("topic", ParamType::String, "知识库名称", true),
            ParamDef::new(
                "html",
                ParamType::Boolean,
                "生成 HTML Bento（浏览器查看）",
                false,
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        use crate::knowledge as kb;
        let topic = str_arg(&args, "topic")?;
        let conn = kb::open_db().map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let tid = kb::store::topic_id(&conn, &topic)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?
            .ok_or_else(|| ToolError::InvalidParam(format!("知识库 '{topic}' 不存在")))?;
        let st = kb::store::stats(&conn, tid, self.review_floor)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

        let mut out = kb::bento::render_terminal(&st);
        if st.due_reviews > 0 {
            out.push_str(&format!(
                "\n🔁 到期该复习：{} 个节点（effective < {}，kb_learn 会优先安排）",
                st.due_reviews, self.review_floor
            ));
            if !st.due_review_names.is_empty() {
                let lines: Vec<String> = st
                    .due_review_names
                    .iter()
                    .map(|(n, e)| format!("  · {} (有效 {}%)", n, e))
                    .collect();
                out.push_str(&format!("\n{}", lines.join("\n")));
            }
        }
        out.push_str(&format!(
            "\n📈 遗忘曲线：平均有效掌握 {}% · 平均记忆保持率 {}% · 复习红线 {}",
            st.avg_mastery, st.avg_retention, self.review_floor
        ));
        if args.get("html").and_then(|v| v.as_bool()).unwrap_or(false) {
            let mut path = kb::bento_dir();
            path.push(format!("{}.html", sanitize_filename(&topic)));
            kb::bento::render_svg_bento(&st, &path)
                .map_err(|e| ToolError::ExecutionFailed(format!("Bento 渲染失败: {e}")))?;
            out.push_str(&format!("\nBento 面板 -> {}", path.display()));
        }
        Ok(out)
    }
}

/// 列出所有知识库
pub struct KbList;

#[async_trait::async_trait]
impl Tool for KbList {
    fn name(&self) -> String {
        "kb_list".into()
    }
    fn description(&self) -> String {
        "列出所有知识库及学习进度。无参数。".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![]
    }
    async fn execute(&self, _args: Value) -> Result<String, ToolError> {
        use crate::knowledge as kb;
        let conn = kb::open_db().map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let rows =
            kb::store::list_topics(&conn).map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        if rows.is_empty() {
            return Ok(
                "还没有知识库。用 kb_create 创建（可先给主题或资料让 Agent 抽取知识点）。"
                    .to_string(),
            );
        }
        let lines: Vec<String> = rows
            .iter()
            .map(|(name, source, total, lit, avg)| {
                format!("- {name}（来源 {source}）：{lit}/{total} 点亮 · 平均掌握 {avg}%")
            })
            .collect();
        Ok(lines.join("\n"))
    }
}

/// 复位学习进度：清空掌握度/测验史/会话，保留知识结构
pub struct KbReset;

#[async_trait::async_trait]
impl Tool for KbReset {
    fn name(&self) -> String {
        "kb_reset".into()
    }
    fn description(&self) -> String {
        "复位知识库学习进度：掌握度/复习次数归零，清空测验记录与学习会话，保留知识点与关系结构。参数: topic。用于重新从头学习。".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![ParamDef::new(
            "topic",
            ParamType::String,
            "知识库名称",
            true,
        )]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        use crate::knowledge as kb;
        let topic = str_arg(&args, "topic")?;
        let conn = kb::open_db().map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let tid = kb::store::topic_id(&conn, &topic)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?
            .ok_or_else(|| ToolError::InvalidParam(format!("知识库 '{topic}' 不存在")))?;
        let (nodes, quiz, sessions) = kb::store::reset_topic_progress(&conn, tid)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        Ok(format!(
            "✅ 学习进度已复位：「{topic}」\n   保留知识点 {nodes} 个（结构不变）\n   已清除测验记录 {quiz} 条 · 学习会话 {sessions} 次\n   掌握度全部归零，可用 kb_learn 从头开始学习。"
        ))
    }
}

fn str_arg(args: &Value, key: &str) -> Result<String, ToolError> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| ToolError::MissingParam(key.to_string()))
}

pub(crate) fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => c,
            // Unicode 字母数字（中文/日韩文等）是合法文件名字符，保留原样
            c if c.is_alphanumeric() => c,
            // 空格/标点/路径分隔符/控制字符等仍替换为下划线
            _ => '_',
        })
        .collect()
}
