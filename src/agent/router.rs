//! SessionRouter — 多会话路由
//!
//! 管理多个 AgentSession，按 `channel:chat_id` 分配会话。
//! 每个外部消息来源自动获得或复用对应的会话实例。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use crate::agent::MemorySystem;
use crate::agent::SkillEngine;
use crate::agent::event_sink::{ChannelSink, EventSink, TuiSink};
use crate::agent::session::{AgentSession, SessionConfig};
use crate::channel::telegram::TelegramSink;
use crate::channel::{ChannelManager, InboundMessage};
use crate::provider::Transport;
use crate::tools::ToolDispatcher;

/// 会话路由器 — 按 `channel:chat_id` 管理 AgentSession
/// 知识库学习模式命令种类（dispatch 拦截层使用）
enum KbCommand {
    Learn,
    Summary,
    Stop,
}

/// 一个已签出的会话回合：调用方独占 AgentSession 执行慢段，期间不持有路由器
pub struct RouterTurn {
    key: String,
    session: AgentSession,
    inbound: InboundMessage,
    /// 回合是否被用户取消（取消后仍走 finish_turn 收尾，只影响记账/日志）
    cancelled: bool,
}

impl RouterTurn {
    /// 执行本回合（LLM 循环 + 工具）。慢段：可能几十秒到几分钟，不持有 SessionRouter。
    pub async fn run(&mut self) {
        self.session.handle_message(&self.inbound.content).await;
    }

    /// 标记本回合被取消（由调用方在取消分支调用，随后仍应调用 finish_turn）
    pub fn mark_cancelled(&mut self) {
        self.cancelled = true;
    }
}

pub struct SessionRouter {
    sessions: HashMap<String, AgentSession>,
    /// 已签出（正在执行回合）的会话 key：防止同一会话被并发签到
    in_flight: std::collections::HashSet<String>,
    dispatcher: Option<ToolDispatcher>,
    memory: Option<Arc<Mutex<MemorySystem>>>,
    skill_engine: Option<Arc<Mutex<SkillEngine>>>,
    transport: Arc<dyn Transport>,
    channel_mgr: Arc<ChannelManager>,
    config: SessionConfig,
    system_prompt: String,
    debug: Option<Arc<Mutex<crate::debug::SessionDebug>>>,
    /// 配置文件路径（用于 /model 等斜杠命令）
    config_path: std::path::PathBuf,
    /// TUI 事件发送端（tui 会话用 TuiSink 渲染到终端）
    tui_event_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::api::ApiEvent>>,
    /// volatile 层文本（时间/画像/AGENTS.md，会话创建时注入，与 TUI 本地会话对齐）
    volatile_text: String,
    /// 取消信号（TUI Ctrl+C → 当前轮协作式退出）；Gateway 不注入
    cancel: Option<Arc<crate::agent::CancelSignal>>,
    /// 3.4：--resume 恢复的屏幕历史（只回填给首个 TUI 本地会话，用后即弃）
    resume_history: Vec<crate::tui::Message>,
    /// 待回填的会话 key（如 "tui:local"）；None 表示不再回填
    resume_key: Option<String>,
}

/// 学习资料分块读取 + 落盘中转
///
/// 解决 /learn 大文件内容丢失问题：
/// - 二进制文档（pdf/docx/pptx/xlsx/png 等）用 parse_document 解析为文本
/// - 文本文件 read_to_string
/// - 内容 ≤ 24000 字符：直接返回全文，内联注入 kickoff
/// - 内容 > 24000 字符：按行分块（每块 ≤ CHUNK_CHARS），逐块落盘到
///   data_root/knowledge/sources/<stem>/part_NNNN.md，返回文件清单，
///   Agent 按清单逐段 read_file，100% 覆盖全文
const CHUNK_CHARS: usize = 20000;

/// 二进制文档解析出的正文最低字符数（低于此值视为未提取到文字）
const MIN_STUDY_CHARS: usize = 50;

/// 用 pdf-extract 提取 PDF 文本（纯 Rust 实现，不依赖 pdfium 等运行时库）
async fn extract_pdf_text(path: &str) -> Result<String, String> {
    let path = path.to_string();
    tokio::task::spawn_blocking(move || {
        pdf_extract::extract_text(&path).map_err(|e| format!("pdf-extract: {e}"))
    })
    .await
    .map_err(|e| format!("PDF 解析线程崩溃: {e}"))?
}

/// 二进制文档扩展名（需 parse_document 解析）
fn is_binary_doc(ext: &str) -> bool {
    matches!(
        ext,
        "pdf"
            | "docx"
            | "pptx"
            | "xlsx"
            | "xls"
            | "png"
            | "jpg"
            | "jpeg"
            | "bmp"
            | "gif"
            | "webp"
            | "tif"
            | "tiff"
    )
}

/// 清洗文件名：保留字母/数字/汉字和 - _，其余替换为下划线
fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// 斜杠命令前缀匹配（带边界校验）：消息（先 trim）完整等于命令本身，
/// 或命令后紧跟空白分隔的参数 —— 避免 `/model` 被 `/models`、`/modelxxx` 误触发
fn matches_command(msg: &str, cmd: &str) -> bool {
    let msg = msg.trim();
    msg == cmd || msg.starts_with(&format!("{cmd} "))
}

/// 建库校验：返回指定知识库当前的节点总数（库不存在返回 0）
fn kb_build_check(name: &str) -> usize {
    use crate::knowledge as kb;
    kb::open_db()
        .ok()
        .and_then(|c| kb::store::topic_id(&c, name).ok().flatten())
        .and_then(|tid| {
            kb::open_db()
                .ok()
                .and_then(|c| kb::store::stats(&c, tid, kb::store::REVIEW_FLOOR_DEFAULT).ok())
        })
        .map(|s| s.total_nodes)
        .unwrap_or(0)
}

/// 建库重试上限
const KB_BUILD_MAX_RETRIES: usize = 3;
/// 建库成功最低节点数（kickoff 要求 8-40 个，取宽松阈值避免误判）
const KB_BUILD_MIN_NODES: usize = 5;
/// 建库心跳间隔（秒）：建库执行期间每分钟推送一次进度，让用户知道库还在建
const KB_BUILD_HEARTBEAT_SECS: u64 = 60;

/// 启动建库进度心跳：建库执行期间每分钟向通道推送一次实时进度
/// （查库取当前节点数；TUI 通道本身有实时工具进度显示，由调用方跳过）
fn spawn_build_heartbeat(
    channel_mgr: Arc<ChannelManager>,
    channel: String,
    chat_id: String,
    name: String,
    done: Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;
    tokio::spawn(async move {
        let mut minutes = 0u32;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(KB_BUILD_HEARTBEAT_SECS)).await;
            if done.load(Ordering::Relaxed) {
                break;
            }
            minutes += 1;
            let nodes = kb_build_check(&name);
            let text = if nodes >= KB_BUILD_MIN_NODES {
                format!(
                    "🔨 「{name}」建库进行中：已建 {nodes} 个知识点，仍在补充完善…（已运行 {minutes} 分钟）"
                )
            } else {
                format!("⏳ 「{name}」正在阅读资料并抽取知识点…（已运行 {minutes} 分钟）")
            };
            if let Some(ch) = channel_mgr.get(&channel) {
                let _ = ch.send_message(&chat_id, &text).await;
            }
        }
    });
}

/// 读取学习资料，返回 (全文或空, 分块文件清单, 总字符数)
/// - 全文可直接注入时返回空清单
/// - 分块时返回按序排列的 part 文件绝对路径
async fn load_study_material(
    file_path: &str,
    stem: &str,
) -> Result<(String, Vec<std::path::PathBuf>, usize), String> {
    let ext = std::path::Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    // 1) 读入：二进制走 parse_document，文本走 read_to_string
    let content = if is_binary_doc(&ext) {
        let parsed = match crate::tools::liteparse::parse_document_text(file_path).await {
            Ok(text) => Ok(text),
            Err(e) => {
                tracing::warn!("[learn] parse_document 解析 {file_path} 失败: {e}");
                // PDF 再用 pdf-extract 试一次（纯 Rust，可作为 pdfium 缺失/扫描件之外的回退）
                if ext == "pdf" {
                    extract_pdf_text(file_path).await
                } else {
                    Err(e.to_string())
                }
            }
        };

        // 提取不到文字时明确报错，不要把空内容当成教材继续建库
        match parsed {
            Ok(text) if text.trim().chars().count() >= MIN_STUDY_CHARS => text,
            Ok(_) => {
                return Err(format!(
                    "文档解析失败：无法从该 {} 提取文字（可能是扫描件或空白文档）。请改用纯文本或 Markdown 文件，或先做 OCR。",
                    ext.to_uppercase()
                ));
            }
            Err(e) => return Err(format!("文档解析失败：{file_path}（{e}）")),
        }
    } else {
        std::fs::read_to_string(file_path)
            .map_err(|e| format!("读取文件失败: {file_path}（{e}）"))?
    };

    let total_chars = content.chars().count();
    if total_chars <= 24000 {
        return Ok((content, Vec::new(), total_chars));
    }

    // 2) 大文件：按行分块落盘
    let dir = crate::knowledge::sources_dir().join(stem);
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建分段目录失败: {e}"))?;

    let mut parts: Vec<std::path::PathBuf> = Vec::new();
    let mut buf = String::new();
    let mut buf_chars = 0usize;
    let mut part_no = 0usize;

    for line in content.lines() {
        let line_chars = line.chars().count() + 1; // +1 换行
        if buf_chars + line_chars > CHUNK_CHARS && !buf.is_empty() {
            part_no += 1;
            let p = dir.join(format!("part_{part_no:04}.md"));
            std::fs::write(&p, &buf).map_err(|e| format!("写入分段文件失败: {e}"))?;
            parts.push(p);
            buf.clear();
            buf_chars = 0;
        }
        buf.push_str(line);
        buf.push('\n');
        buf_chars += line_chars;
    }
    if !buf.is_empty() {
        part_no += 1;
        let p = dir.join(format!("part_{part_no:04}.md"));
        std::fs::write(&p, &buf).map_err(|e| format!("写入分段文件失败: {e}"))?;
        parts.push(p);
    }

    tracing::info!(
        "[learn] 大文件 {file_path} 已分 {part_no} 段落盘到 {}（{total_chars} 字符）",
        dir.display()
    );
    Ok((String::new(), parts, total_chars))
}

impl SessionRouter {
    pub fn new(
        dispatcher: Option<ToolDispatcher>,
        memory: Option<Arc<Mutex<MemorySystem>>>,
        skill_engine: Option<Arc<Mutex<SkillEngine>>>,
        transport: Arc<dyn Transport>,
        channel_mgr: Arc<ChannelManager>,
        config: &SessionConfig,
        system_prompt: String,
        debug: Option<Arc<Mutex<crate::debug::SessionDebug>>>,
        config_path: std::path::PathBuf,
    ) -> Self {
        Self {
            sessions: HashMap::new(),
            in_flight: std::collections::HashSet::new(),
            dispatcher,
            memory,
            skill_engine,
            transport,
            channel_mgr,
            config: config.clone(),
            system_prompt,
            debug,
            config_path: config_path.clone(),
            tui_event_tx: None,
            volatile_text: String::new(),
            cancel: None,
            resume_history: Vec::new(),
            resume_key: None,
        }
    }

    /// 注入取消信号（TUI 与 Router 共享同一份；Gateway 不注入即不可取消）
    pub fn set_cancel_signal(&mut self, cancel: Arc<crate::agent::CancelSignal>) {
        self.cancel = Some(cancel);
    }

    /// 注入 TUI 事件发送端（tui 会话经 TuiSink 直接渲染到终端）
    pub fn set_tui_event_tx(
        &mut self,
        tx: tokio::sync::mpsc::UnboundedSender<crate::api::ApiEvent>,
    ) {
        self.tui_event_tx = Some(tx);
    }

    /// 注入 volatile 层文本（所有新建会话统一注入）
    pub fn set_volatile_text(&mut self, text: String) {
        self.volatile_text = text;
    }

    /// 3.4：注入 --resume 恢复的屏幕历史
    ///
    /// 只回填给首个 TUI 本地会话（`tui:local`）的模型上下文，回填一次后即丢弃：
    /// 其他通道、以及 /new 之后新建的会话都不会再带上这些历史。
    pub fn set_resume_history(&mut self, history: Vec<crate::tui::Message>) {
        if !history.is_empty() {
            self.resume_key = Some("tui:local".to_string());
            self.resume_history = history;
        }
    }

    /// 路由一条入站消息到对应的 AgentSession（顺序执行版：签到 → 回合 → 收敛）
    ///
    /// 单线程调用方（测试、旧路径）用这个；Gateway 走 [`Self::checkout_turn`] +
    /// [`RouterTurn::run`] + [`Self::finish_turn`]，让不同会话的回合真正并发。
    pub async fn dispatch(&mut self, inbound: InboundMessage) {
        if let Some(mut turn) = self.checkout_turn(inbound).await {
            turn.run().await;
            self.finish_turn(turn).await;
        }
    }

    /// dispatch 的「快段」：命令拦截 / 建会话 / 会话签到（把会话从 map 取出，独占执行一轮）
    ///
    /// 返回 `Some(turn)` 时调用方应在**不持有 `SessionRouter`** 的情况下
    /// `turn.run().await`（慢段），随后 `finish_turn(turn)` 交回会话；返回 `None`
    /// 表示该消息已被就地处理（命令回复、/new、/side 等）。
    ///
    /// 同一 key 不允许并发签到（`in_flight` 守卫）：正常由 Gateway 的每会话
    /// 串行车道保证，守卫只是防止误用时把在建会话丢掉。
    pub async fn checkout_turn(&mut self, inbound: InboundMessage) -> Option<RouterTurn> {
        let key = format!("{}:{}", inbound.channel, inbound.chat_id);

        if self.in_flight.contains(&key) {
            tracing::warn!("[router] 会话 {key} 已有回合在执行，跳过并发签到（应由每会话车道串行化）");
            return None;
        }

        // 1.8：新一轮开始前复位取消信号（上一轮的取消不应波及本轮）
        if let Some(ref cancel) = self.cancel {
            cancel.reset();
        }

        // /new：丢弃当前会话（Context / 折叠账本 / kb_mode 随 AgentSession 一起销毁），
        // 下一条消息会重建空白会话；长期记忆与技能不受影响。
        if matches_command(&inbound.content, "/new") {
            let existed = self.sessions.remove(&key).is_some();
            tracing::info!("[router] /new 重置会话 {key}（此前存在: {existed}）");
            let reply = if existed {
                "🆕 已开始新会话（旧会话上下文已丢弃；记忆与技能保留）"
            } else {
                "🆕 已开始新会话"
            };
            self.reply_to_channel(&inbound.channel, &inbound.chat_id, reply)
                .await;
            return None;
        }

        // 拦截斜杠命令（Gateway 模式）——边界匹配：/model 完整命中或后跟空白参数
        if matches_command(&inbound.content, "/model") {
            tracing::info!("[router] /model 命令命中拦截臂: {:.40}", inbound.content);
            let reply = self.handle_model_command(&inbound.content);
            if !reply.is_empty() {
                self.reply_to_channel(&inbound.channel, &inbound.chat_id, &reply)
                    .await;
                return None;
            }
        }

        // 拦截 Side Chat（旁路提问）：/side <问题>
        // 带当前会话上下文问一个支线问题，不写入主上下文（不动 log / 折叠账本）
        if matches_command(&inbound.content, "/side") {
            self.handle_side_question(&inbound).await;
            return None;
        }

        // 拦截 /incognito：切换本会话隐身模式（不召回、不写记忆、不蒸馏）
        if matches_command(&inbound.content, "/incognito") {
            let msg = match self.sessions.get_mut(&key) {
                Some(session) => {
                    if session.toggle_incognito() {
                        "🔏 隐身模式已开启：本会话不召回、不写入记忆".to_string()
                    } else {
                        "🔓 隐身模式已关闭：恢复正常记忆读写".to_string()
                    }
                }
                None => "当前还没有会话，先发一条消息再用 /incognito".to_string(),
            };
            self.reply_to_channel(&inbound.channel, &inbound.chat_id, &msg)
                .await;
            return None;
        }

        // 拦截 /memory：记忆管理（/memory forget 清空本会话作用域的记忆）
        if matches_command(&inbound.content, "/memory") {
            let arg = inbound
                .content
                .trim()
                .strip_prefix("/memory")
                .unwrap_or("")
                .trim();
            let msg = if arg == "forget" {
                let scope = self
                    .sessions
                    .get(&key)
                    .map(|s| s.memory_scope())
                    .unwrap_or_else(|| key.clone());
                match self.memory.clone() {
                    Some(mem) => match mem.lock() {
                        Ok(mut m) => match m.delete_by_scope(&scope) {
                            Ok(n) => format!("🧹 已清空本会话作用域（{scope}）的记忆：{n} 条"),
                            Err(e) => format!("⚠ 清空记忆失败: {e}"),
                        },
                        Err(e) => format!("⚠ 记忆库锁失败: {e}"),
                    },
                    None => "⚠ 记忆系统未启用".to_string(),
                }
            } else {
                "用法: /memory forget — 清空本会话作用域的记忆".to_string()
            };
            self.reply_to_channel(&inbound.channel, &inbound.chat_id, &msg)
                .await;
            return None;
        }

        // 拦截知识库学习模式命令（Gateway 模式，全通道）
        // /learn 进入/续学/文件建库；/stop 退出并总结。会话级 kb_mode 由 AgentSession 持有。
        {
            let content = inbound.content.trim();
            let is_learn = matches_command(content, "/learn");
            let is_stop = matches_command(content, "/stop");
            let is_summary = matches_command(content, "/summary") || matches_command(content, "/总结");
            if is_learn || is_stop || is_summary {
                let cmd = if is_learn {
                    KbCommand::Learn
                } else if is_summary {
                    KbCommand::Summary
                } else {
                    KbCommand::Stop
                };
                self.handle_kb_mode_command(&inbound, cmd).await;
                return None;
            }
        }

        // 如果 session 不存在，创建一个新的
        if !self.sessions.contains_key(&key) {
            let sink = self.make_sink(&inbound.channel, &inbound.chat_id);

            let mut session = AgentSession::new(
                key.clone(),
                self.system_prompt.clone(),
                self.dispatcher.clone(),
                self.memory.clone(),
                self.skill_engine.clone(),
                self.transport.clone(),
                sink,
                self.config.clone(),
                self.debug.clone(),
            );

            // 1.8：挂接取消信号（TUI Ctrl+C 可中止本轮）
            if let Some(ref cancel) = self.cancel {
                session.attach_cancel(cancel.subscribe());
            }

            // Approval Gate：按来源注入审批器（仅 tui + ask 模式需要交互弹窗）
            if let Some(approver) = self.make_approver(&inbound.channel) {
                session.attach_approver(approver);
            }

            // volatile 层注入（时间/画像/项目上下文——TUI 本地会话有的，router 会话也要有）
            if !self.volatile_text.is_empty() {
                session.append_volatile(&self.volatile_text);
            }

            // 文件型记忆（USER.md / MEMORY.md）按本会话 scope 注入（S2）。
            // Gateway 的系统提示词是全局一份，不能在那里注入——否则 A 的画像会进
            // B 的提示词。这里 scope = session key（`channel:chat_id`）。
            let memories_dir = crate::core::PathManager::detect()
                .data_root()
                .join("memories");
            let mem_section =
                crate::agent::memory_md_section(&memories_dir, &session.memory_scope());
            if !mem_section.is_empty() {
                session.append_volatile(&mem_section);
            }

            // 3.4：--resume 恢复的屏幕历史回填模型上下文（仅首个 TUI 本地会话，
            // 且必须在 append_volatile 之后灌入；超长历史由既有折叠机制处理）
            if self.resume_key.as_deref() == Some(key.as_str()) {
                let seeded = session.seed_history(&self.resume_history);
                tracing::info!("[router] --resume 回填 {seeded} 条历史到模型上下文");
                self.resume_key = None;
                self.resume_history.clear();
            }

            self.sessions.insert(key.clone(), session);
        }

        // 签到：把会话从 map 取出，交给调用方在不持有路由器时执行慢段（S4）
        let session = self.sessions.remove(&key)?;
        self.in_flight.insert(key.clone());
        Some(RouterTurn {
            key,
            session,
            inbound,
            cancelled: false,
        })
    }

    /// 回合收敛：渠道会话消息落盘 + 会话放回 map
    pub async fn finish_turn(&mut self, turn: RouterTurn) {
        let RouterTurn {
            key,
            session,
            inbound,
            cancelled,
        } = turn;
        if cancelled {
            tracing::info!("[Router] 回合被用户取消，仍执行收尾（key={key}）");
        }

        // 渠道会话消息落盘（session_messages 表）：此前只有 TUI 存。
        // TUI 自己有保存路径（用 TUI 的 session_id），这里只为非 tui 渠道写（session key 作 id）。
        // M6：隐身会话不落盘 —— /incognito 承诺「不留痕」，这里的持久化必须一起跳过。
        if inbound.channel != "tui" && !session.is_incognito() {
            if let Some(mem) = self.memory.clone() {
                let ctx = session.context_handle();
                let msgs: Vec<crate::tui::Message> = match ctx.lock() {
                    Ok(g) => g.messages(),
                    Err(p) => p.into_inner().messages(),
                }
                .into_iter()
                .map(|m| crate::tui::Message {
                    role: m.role,
                    content: m.content,
                    tool_output: None,
                })
                .collect();
                if let Ok(m) = mem.lock() {
                    if let Err(e) = m.save_session_messages(&key, &msgs) {
                        tracing::warn!("渠道会话消息落盘失败: {e}");
                    }
                }
            }
        }

        self.sessions.insert(key.clone(), session);
        self.in_flight.remove(&key);
    }

    /// Side Chat（旁路提问）：`/side <问题>`
    ///
    /// 带当前会话上下文问一个支线问题：只读 Context 的 API 消息快照 + 一句旁路提示，
    /// 发一次非流式请求（不带工具）；回答经 `reply_to_channel` 回到来源通道。
    /// **不写入主上下文**（不动 log / 折叠账本 / 会话状态）—— 问完就忘。
    async fn handle_side_question(&mut self, inbound: &InboundMessage) {
        let key = format!("{}:{}", inbound.channel, inbound.chat_id);
        let question = inbound
            .content
            .trim()
            .strip_prefix("/side")
            .unwrap_or("")
            .trim()
            .to_string();
        if question.is_empty() {
            self.reply_to_channel(
                &inbound.channel,
                &inbound.chat_id,
                "用法: /side <问题> — 带当前对话上下文问一个支线问题（不影响主对话）",
            )
            .await;
            return;
        }

        // 当前会话上下文快照（无会话/无历史 → 空列表，仍可回答通用问题）
        let mut messages: Vec<crate::core::ApiMessage> = match self.sessions.get(&key) {
            Some(session) => {
                let ctx = session.context_handle();
                let guard = ctx.lock().unwrap_or_else(|e| e.into_inner());
                guard.get_messages()
            }
            None => Vec::new(),
        };
        messages.push(crate::core::ApiMessage {
            role: "user".into(),
            content: format!("[旁路提问 · 仅本次回答，不影响主对话]\n{question}"),
            tool_calls: None,
            tool_call_id: None,
        });

        let request = crate::api::ChatRequest {
            model: self.transport.model_name().to_string(),
            messages,
            stream: false,
            max_tokens: Some(2048),
            temperature: None,
            tools: None,
            reasoning_effort: None,
        };
        match self.transport.chat(request).await {
            Ok(resp) => {
                let answer = resp
                    .choices
                    .first()
                    .and_then(|c| c.message.content.clone())
                    .unwrap_or_default();
                let text = if answer.trim().is_empty() {
                    "💬 旁路回答：（模型没有返回内容）".to_string()
                } else {
                    format!("💬 旁路回答：\n{answer}")
                };
                self.reply_to_channel(&inbound.channel, &inbound.chat_id, &text)
                    .await;
            }
            Err(e) => {
                self.reply_to_channel(
                    &inbound.channel,
                    &inbound.chat_id,
                    &format!("⚠ 旁路提问失败: {e}"),
                )
                .await;
            }
        }
    }

    /// 知识库学习模式命令（Gateway 全通道）：/learn [名称|文件路径|list] · /summary · /stop
    ///
    /// 与 TUI 版行为一致：
    /// - /learn list         列出所有知识库
    /// - /learn <文件路径>   文件内容建库（库名=文件名去扩展名；小文件注入全文，大文件给预览+分批读取指引）
    /// - /learn <名称> [提示] 存在则续学（带进度），不存在则问主题
    /// - /stop               退出并 kb_stats html=true 总结
    /// - /summary            阶段总结（不退出学习模式，学习中随时可用）
    async fn handle_kb_mode_command(&mut self, inbound: &InboundMessage, cmd: KbCommand) {
        let content = inbound.content.trim().to_string();
        let key = format!("{}:{}", inbound.channel, inbound.chat_id);

        if matches!(cmd, KbCommand::Stop) {
            // /stop：退出学习模式 + 总结
            let topic = self
                .sessions
                .get_mut(&key)
                .and_then(|s| s.kb_mode().map(|t| t.to_string()));
            match topic {
                Some(t) => {
                    if let Some(session) = self.sessions.get_mut(&key) {
                        session.exit_kb_mode();
                        let kickoff = format!(
                            "[系统] 用户结束了「{t}」的学习。请先调用 kb_graph(topic=\"{t}\") 更新知识图谱（学习后节点掌握度已变化），再调用 kb_stats(topic=\"{t}\", html=true) 生成 Bento 战绩，把两个 HTML 文件路径（图谱 + 战绩，浏览器打开）连同简短学习小结一起给用户，然后停止教学行为。注意：不要向用户展示你的思考过程、计划步骤或任何内部推理，直接给出最终结果。回复必须全部使用中文。"
                        );
                        session.handle_message(&kickoff).await;
                    }
                    return;
                }
                None => {
                    let reply = "当前不在学习模式中。用 /learn <名称> 或 /learn <文件路径> 开始。";
                    self.reply_to_channel(&inbound.channel, &inbound.chat_id, reply)
                        .await;
                    return;
                }
            }
        }

        if matches!(cmd, KbCommand::Summary) {
            // /summary（/总结）：阶段总结，不退出学习模式，学习中随时可用
            let topic = self
                .sessions
                .get_mut(&key)
                .and_then(|s| s.kb_mode().map(|t| t.to_string()));
            match topic {
                Some(t) => {
                    if let Some(session) = self.sessions.get_mut(&key) {
                        let kickoff = format!(
                            "[系统] 用户想看「{t}」的阶段总结（不退出学习模式）。请先调用 kb_graph(topic=\"{t}\") 更新知识图谱（反映当前掌握度），再调用 kb_stats(topic=\"{t}\", html=true) 生成 Bento 战绩，把两个 HTML 文件路径（图谱 + 战绩，浏览器打开）连同阶段性小结（已点亮节点、平均掌握度、薄弱点、下一步建议）一起给用户，然后询问是继续下一个知识点还是休息。注意：不要向用户展示你的思考过程、计划步骤或任何内部推理，直接给出最终结果。回复必须全部使用中文。"
                        );
                        session.handle_message(&kickoff).await;
                    }
                    return;
                }
                None => {
                    let reply = "当前不在学习模式中。/summary 仅学习模式可用；用 /learn <名称> 或 /learn <文件路径> 开始。";
                    self.reply_to_channel(&inbound.channel, &inbound.chat_id, reply)
                        .await;
                    return;
                }
            }
        }

        // /learn ...
        let arg = content
            .strip_prefix("/learn")
            .unwrap_or("")
            .trim()
            .to_string();

        // /learn list
        if arg == "list" || arg == "列表" {
            use crate::knowledge as kb;
            let reply = match kb::open_db().and_then(|c| kb::store::list_topics(&c)) {
                Ok(rows) if rows.is_empty() => "📚 还没有任何知识库。/learn <文件路径> 从文件建库，或 /learn <名称> 后告诉我想学什么。".to_string(),
                Ok(rows) => {
                    let lines: Vec<String> = rows.iter().map(|(name, source, total, lit, avg)| {
                        format!("📚 {name}（{source}）— 点亮 {lit}/{total} · 平均掌握 {avg}%")
                    }).collect();
                    format!("📚 我的知识库（用 /learn <名称> 继续）：\n{}", lines.join("\n"))
                }
                Err(e) => format!("⚠ 知识库读取失败: {e}"),
            };
            self.reply_to_channel(&inbound.channel, &inbound.chat_id, &reply)
                .await;
            return;
        }

        // /learn export / 导出：导出知识库（纯本地数据操作，不经过 LLM）
        if arg == "export"
            || arg == "导出"
            || arg.starts_with("export ")
            || arg.starts_with("导出 ")
        {
            let reply = self.handle_kb_export_command(&arg);
            self.reply_to_channel(&inbound.channel, &inbound.chat_id, &reply)
                .await;
            return;
        }

        // /learn import / 导入：导入 .kb.json 导出文件
        if arg == "import"
            || arg == "导入"
            || arg.starts_with("import ")
            || arg.starts_with("导入 ")
        {
            let reply = self.handle_kb_import_command(&arg);
            self.reply_to_channel(&inbound.channel, &inbound.chat_id, &reply)
                .await;
            return;
        }

        // /learn reset <名称> / 复位：清空学习进度（纯本地操作，零 token）
        if arg == "reset" || arg == "复位" || arg.starts_with("reset ") || arg.starts_with("复位 ")
        {
            let reply = self.handle_kb_reset_command(&arg);
            self.reply_to_channel(&inbound.channel, &inbound.chat_id, &reply)
                .await;
            return;
        }

        if arg.is_empty() {
            let reply = "用法：\n  /learn <文件路径> — 从文件内容建库学习\n  /learn <名称> [主题提示] — 继续或创建知识库\n  /learn list — 列出所有知识库\n  /learn export <名称> [--kb] — 导出知识库（默认含学习记录；--kb 只导库结构）\n  /learn import <路径> [--as 新名] — 导入知识库导出文件\n  /learn reset <名称> — 复位学习进度（清空掌握度/测验史，保留知识点）\n  /stop — 退出学习模式\n  /summary — 阶段总结（不退出，随时可用）";
            self.reply_to_channel(&inbound.channel, &inbound.chat_id, reply)
                .await;
            return;
        }

        // 参数是文件路径？
        let first_token = arg.split_whitespace().next().unwrap_or("").to_string();
        let looks_like_file = first_token.contains('.')
            || first_token.contains('\\')
            || first_token.starts_with('/')
            || first_token.starts_with("~/")
            || first_token.starts_with("./")
            || std::path::Path::new(&first_token).exists();

        use crate::knowledge as kb;
        // (库名, kickoff 指令, 用户提示, 是否需要建库校验重试)
        let (name, kickoff, user_notice, need_build_check): (String, String, String, bool) =
            if looks_like_file {
                let file_path = if first_token.starts_with("~/") {
                    let home = std::env::var("HOME").unwrap_or_default();
                    first_token.replacen("~", &home, 1)
                } else {
                    first_token.clone()
                };
                // 支持目录和文件
                let meta = std::fs::metadata(&file_path).ok();
                if let Some(ref m) = meta {
                    if m.is_dir() {
                        // 目录模式：收集文本文件
                        let mut files = Vec::new();
                        if let Ok(entries) = std::fs::read_dir(&file_path) {
                            for entry in entries.filter_map(|e| e.ok()) {
                                let p = entry.path();
                                if p.is_file() {
                                    let ext = p
                                        .extension()
                                        .and_then(|e| e.to_str())
                                        .unwrap_or("")
                                        .to_lowercase();
                                    if [
                                        "txt", "md", "pdf", "docx", "pptx", "xlsx", "html", "csv",
                                        "json",
                                    ]
                                    .contains(&ext.as_str())
                                    {
                                        files.push(p.display().to_string());
                                    }
                                }
                            }
                        }
                        files.sort();
                        let d_stem = std::path::Path::new(&file_path)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("study")
                            .to_string();
                        let fc = files.len();
                        // 按扩展名标注每个文件的读取方式：二进制→parse_document，文本→read_file 分批
                        let fl: Vec<String> = files
                            .iter()
                            .map(|f| {
                                let ext = std::path::Path::new(f)
                                    .extension()
                                    .and_then(|e| e.to_str())
                                    .unwrap_or("")
                                    .to_lowercase();
                                let method = if is_binary_doc(&ext) {
                                    "parse_document(file_path=...)"
                                } else {
                                    "read_file(path=...) 分段读取"
                                };
                                format!("  {f}\n    → {method}")
                            })
                            .collect();
                        let fl = fl.join("\n");
                        let d_kickoff = format!(
                            "[学习模式·目录建库] 请遍历目录 {file_path} 下的 {fc} 个文件，构建知识库「{d_stem}」并开始教学。\n要求：逐个读完全部文件（按标注方式），大文本文件用 read_file 分段读完，再用 kb_create 建库，kb_graph 出图，kb_learn 开始教学。\n库名纪律：kb_create 与 kb_append 的 topic 必须原样使用「{d_stem}」（中文名直接支持），禁止翻译成英文、拼音或下划线。\n建库纪律：kb_create 必须成功，若调用失败（参数不合法/输出被截断等）必须分析原因修正后重新调用，直到建库成功，禁止放弃；内容过长时先用 kb_create 建核心骨架（8-15 个节点），再用 kb_append(topic=\"{d_stem}\", nodes=..., edges=...) 分批追加剩余节点。\n注意：不要向用户展示你的思考过程、计划步骤或任何内部推理，直接给出最终结果。回复必须全部使用中文。\n\n===== 文件列表（含读取方式）=====\n{fl}"
                        );
                        let d_notice = format!(
                            "📚 学习模式：{d_stem}（目录 {fc} 个文件）\n正在遍历并构建知识库…"
                        );
                        (d_stem, d_kickoff, d_notice, true)
                    } else if m.is_file() {
                        let size_kb = m.len() / 1024;
                        let stem = std::path::Path::new(&file_path)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("study")
                            .to_string();
                        let rest_hint = arg
                            .strip_prefix(&first_token)
                            .unwrap_or("")
                            .trim()
                            .to_string();

                        match kb::open_db()
                            .and_then(|c| kb::store::topic_id(&c, &stem))
                            .ok()
                            .flatten()
                        {
                            Some(tid) => {
                                let st = kb::open_db().ok().and_then(|c| {
                                    kb::store::stats(&c, tid, kb::store::REVIEW_FLOOR_DEFAULT).ok()
                                });
                                let progress = st
                                    .map(|s| {
                                        format!(
                                            "（已点亮 {}/{} 节点 · 平均掌握度 {}%{}）",
                                            s.lit_nodes,
                                            s.total_nodes,
                                            s.avg_mastery,
                                            if s.due_reviews > 0 {
                                                format!(" · 待复习 {} 个", s.due_reviews)
                                            } else {
                                                String::new()
                                            }
                                        )
                                    })
                                    .unwrap_or_default();
                                let kickoff = format!(
                                    "[学习模式·继续] 知识库「{stem}」{progress}。请用 kb_learn(topic=\"{stem}\") 取下一个知识点开始持续教学：讲完一个知识点立即用 kb_quiz 出题判分，判分后不要询问用户是否继续，直接 kb_learn 取下一个，循环到全部节点掌握度 ≥80%（kb_learn 会返回学习完成）或用户 /stop 停止。注意：不要向用户展示你的思考过程、计划步骤或任何内部推理，直接给出最终结果。回复必须全部使用中文。"
                                );
                                (
                                    stem.clone(),
                                    kickoff,
                                    format!(
                                        "📚 学习模式：{stem}（来源文件 {size_kb}KB，已有进度，继续学习）"
                                    ),
                                    false,
                                )
                            }
                            None => {
                                // 大文件分段管线：二进制→parse_document，文本→read_to_string，
                                // 超限内容分段落盘到 data_root/knowledge/sources/<stem>/
                                let (content, parts, total_chars) =
                                    match load_study_material(&file_path, &stem).await {
                                        Ok(v) => v,
                                        Err(e) => {
                                            let reply = format!("⚠ 读取学习资料失败: {e}");
                                            self.reply_to_channel(
                                                &inbound.channel,
                                                &inbound.chat_id,
                                                &reply,
                                            )
                                            .await;
                                            return;
                                        }
                                    };

                                let content_block = if parts.is_empty() {
                                    // 小文件：全文注入
                                    format!("\n\n===== 文件内容（{file_path}）=====\n{content}")
                                } else {
                                    // 大文件：给出分块清单 + 强制读取指令
                                    let part_lines: Vec<String> = parts
                                        .iter()
                                        .enumerate()
                                        .map(|(i, p)| {
                                            format!(
                                                "  第{}段: read_file(path=\"{}\")",
                                                i + 1,
                                                p.display()
                                            )
                                        })
                                        .collect();
                                    format!(
                                        "\n\n【文件较大】已分段落盘（共 {} 字符，{} 段）。必须按顺序用 read_file 逐段读完，一段都不能遗漏：\n{}\n\n全部读完后，综合所有段的内容抽取 8-40 个知识点，用 kb_create 一次性建库。",
                                        total_chars,
                                        parts.len(),
                                        part_lines.join("\n")
                                    )
                                };
                                let hint = if rest_hint.is_empty() {
                                    String::new()
                                } else {
                                    format!("用户补充要求：{rest_hint}。")
                                };
                                let kickoff = format!(
                                    "[学习模式·文件建库] 请基于文件为用户构建知识库「{stem}」并开始教学。{hint}\n要求：通读内容，抽取 8-40 个知识点，用 kb_create 建库，kb_graph 出图，kb_learn 开始教学。\n库名纪律：kb_create 与 kb_append 的 topic 必须原样使用「{stem}」（中文名直接支持），禁止翻译成英文、拼音或下划线。\n建库纪律：kb_create 必须成功，若调用失败（参数不合法/输出被截断等）必须分析原因修正后重新调用，直到建库成功，禁止放弃；内容过长时先用 kb_create 建核心骨架（8-15 个节点），再用 kb_append(topic=\"{stem}\", nodes=..., edges=...) 分批追加剩余节点。\n注意：不要向用户展示你的思考过程、计划步骤或任何内部推理，直接给出最终结果。回复必须全部使用中文。{content_block}"
                                );
                                let notice = if parts.is_empty() {
                                    format!(
                                        "📚 学习模式：{stem}（来源文件 {size_kb}KB）\n正在读取并构建知识库…"
                                    )
                                } else {
                                    format!(
                                        "📚 学习模式：{stem}（来源文件 {size_kb}KB，大文件已分 {n} 段）\n正在读取并构建知识库…",
                                        n = parts.len()
                                    )
                                };
                                (stem.clone(), kickoff, notice, true)
                            }
                        }
                    } else {
                        let reply = format!("⚠ {file_path} 不是普通文件或目录");
                        self.reply_to_channel(&inbound.channel, &inbound.chat_id, &reply)
                            .await;
                        return;
                    }
                } else {
                    let reply = format!("⚠ 路径不存在: {file_path}");
                    self.reply_to_channel(&inbound.channel, &inbound.chat_id, &reply)
                        .await;
                    return;
                }
            } else {
                // 名称模式
                let mut parts = arg.splitn(2, char::is_whitespace);
                let name = parts.next().unwrap_or("").trim().to_string();
                let topic_hint = parts.next().unwrap_or("").trim().to_string();
                match kb::open_db()
                    .and_then(|c| kb::store::topic_id(&c, &name))
                    .ok()
                    .flatten()
                {
                    Some(tid) => {
                        let st = kb::open_db().ok().and_then(|c| {
                            kb::store::stats(&c, tid, kb::store::REVIEW_FLOOR_DEFAULT).ok()
                        });
                        let progress = st
                            .map(|s| {
                                format!(
                                    "（已点亮 {}/{} 节点 · 平均掌握度 {}%{}）",
                                    s.lit_nodes,
                                    s.total_nodes,
                                    s.avg_mastery,
                                    if s.due_reviews > 0 {
                                        format!(" · 待复习 {} 个", s.due_reviews)
                                    } else {
                                        String::new()
                                    }
                                )
                            })
                            .unwrap_or_default();
                        let kickoff = format!(
                            "[学习模式·继续] 知识库「{name}」{progress}。请用 kb_learn(topic=\"{name}\") 取下一个知识点开始持续教学：讲完一个知识点立即用 kb_quiz 出题判分，判分后不要询问用户是否继续，直接 kb_learn 取下一个，循环到全部节点掌握度 ≥80%（kb_learn 会返回学习完成）或用户 /stop 停止。注意：不要向用户展示你的思考过程、计划步骤或任何内部推理，直接给出最终结果。回复必须全部使用中文。"
                        );
                        (
                            name.clone(),
                            kickoff,
                            format!("📚 学习模式：{name}{progress}\n正在载入下一个知识点…"),
                            false,
                        )
                    }
                    None => {
                        let hint = if topic_hint.is_empty() {
                            String::new()
                        } else {
                            format!("用户主题提示：{topic_hint}。")
                        };
                        let kickoff = format!(
                            "[学习模式·新建] 知识库「{name}」尚不存在。{hint}请询问用户想学的具体主题或资料路径，然后按 knowledge-base-tutor 技能用 kb_create 建库（节点规模由内容决定），kb_graph 出图后开始教学。\n库名纪律：kb_create 的 topic 必须原样使用「{name}」（中文名直接支持，存储与图谱文件名都会保留中文），禁止翻译成英文、拼音或改写为下划线形式；后续 kb_graph/kb_learn/kb_quiz 等全部沿用该名。\n注意：不要向用户展示你的思考过程、计划步骤或任何内部推理，直接给出最终结果。回复必须全部使用中文。"
                        );
                        (
                            name.clone(),
                            kickoff,
                            format!(
                                "📚 学习模式：{name}（新库）\n请告诉我想学的主题，或提供资料路径。"
                            ),
                            false,
                        )
                    }
                }
            };

        // 确保 session 存在（若首次消息就是 /learn，session 尚未创建，需要先建）
        if !self.sessions.contains_key(&key) {
            let sink = self.make_sink(&inbound.channel, &inbound.chat_id);
            let mut session = AgentSession::new(
                key.clone(),
                self.system_prompt.clone(),
                self.dispatcher.clone(),
                self.memory.clone(),
                self.skill_engine.clone(),
                self.transport.clone(),
                sink,
                self.config.clone(),
                self.debug.clone(),
            );
            // Approval Gate：按来源注入审批器（与主路径一致）
            if let Some(approver) = self.make_approver(&inbound.channel) {
                session.attach_approver(approver);
            }
            self.sessions.insert(key.clone(), session);
        }

        self.reply_to_channel(&inbound.channel, &inbound.chat_id, &user_notice)
            .await;
        if let Some(session) = self.sessions.get_mut(&key) {
            session.enter_kb_mode(&name);

            // 建库心跳：kickoff + 重试循环全程，每分钟向通道推送进度
            // （TUI 通道本身有实时工具进度显示，跳过）
            let hb_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            if need_build_check && inbound.channel != "tui" {
                spawn_build_heartbeat(
                    self.channel_mgr.clone(),
                    inbound.channel.clone(),
                    inbound.chat_id.clone(),
                    name.clone(),
                    hb_done.clone(),
                );
            }

            session.handle_message(&kickoff).await;

            // 建库闭环校验：文件/目录建库完成后查库确认是否真的建成，
            // 未建成则注入系统重试消息，直到建库成功（最多 KB_BUILD_MAX_RETRIES 次）
            if need_build_check {
                for attempt in 1..=KB_BUILD_MAX_RETRIES {
                    let node_count = kb_build_check(&name);
                    if node_count >= KB_BUILD_MIN_NODES {
                        break;
                    }
                    if attempt == KB_BUILD_MAX_RETRIES {
                        let reply = format!(
                            "⚠ 建库仍未成功（自动重试 {} 次后「{name}」只有 {node_count} 个知识点）。\n可再发一次 /learn <文件路径> 重试，或用 /learn {name} 手动指导建库。",
                            KB_BUILD_MAX_RETRIES - 1
                        );
                        self.reply_to_channel(&inbound.channel, &inbound.chat_id, &reply)
                            .await;
                        break;
                    }
                    tracing::warn!(
                        "[learn] 建库校验未通过（第 {attempt} 次）：「{name}」当前 {node_count} 个节点，注入重试指令"
                    );
                    let retry_kickoff = format!(
                        "[系统] 建库校验未通过：知识库「{name}」尚未成功创建（当前仅 {node_count} 个知识点，要求至少 {KB_BUILD_MIN_NODES} 个）。这是第 {attempt}/{KB_BUILD_MAX_RETRIES} 次重试，必须完成建库，禁止放弃。\n请重新执行建库：重新通读资料，用 kb_create 建库。若上次因内容过长导致输出截断，先用 kb_create 只建核心骨架（8-15 个节点），再用 kb_append(topic=\"{name}\", nodes=..., edges=...) 分批追加剩余节点。\n建库成功后 kb_graph 出图并开始教学。注意：不要向用户展示你的思考过程、计划步骤或任何内部推理，直接给出最终结果。回复必须全部使用中文。"
                    );
                    session.handle_message(&retry_kickoff).await;
                }
            }

            // 建库流程结束（成功/重试完毕），停止心跳
            hb_done.store(true, std::sync::atomic::Ordering::Relaxed);
        } else {
            let reply = "⚠ 会话未就绪，请稍后再试".to_string();
            self.reply_to_channel(&inbound.channel, &inbound.chat_id, &reply)
                .await;
        }
    }

    /// /learn export <名称> [--kb]：导出知识库为 .kb.json（纯本地操作，零 token）
    fn handle_kb_export_command(&self, arg: &str) -> String {
        use crate::knowledge as kb;

        // 解析参数：名称（可含空格）+ 可选 --kb 标记（位置不限）
        let rest = arg
            .splitn(2, char::is_whitespace)
            .nth(1)
            .unwrap_or("")
            .trim();
        let mut name_parts: Vec<&str> = Vec::new();
        let mut kb_only = false;
        for t in rest.split_whitespace() {
            if t == "--kb" || t == "--kb-only" {
                kb_only = true;
            } else {
                name_parts.push(t);
            }
        }
        let name = name_parts.join(" ");
        if name.is_empty() {
            return "用法：/learn export <名称> [--kb]\n  默认导出库＋学习记录（掌握度/测验史/会话）；--kb 只导库结构，适合分享他人从零学习".to_string();
        }

        let conn = match kb::open_db() {
            Ok(c) => c,
            Err(e) => return format!("⚠ 知识库打开失败: {e}"),
        };
        let tid = match kb::store::topic_id(&conn, &name) {
            Ok(Some(tid)) => tid,
            Ok(None) => return format!("⚠ 知识库「{name}」不存在。/learn list 查看已有库。"),
            Err(e) => return format!("⚠ 查询失败: {e}"),
        };
        let data = match kb::store::export_topic(&conn, tid, !kb_only) {
            Ok(d) => d,
            Err(e) => return format!("⚠ 导出失败: {e}"),
        };
        let json = match serde_json::to_string_pretty(&data) {
            Ok(j) => j,
            Err(e) => return format!("⚠ 序列化失败: {e}"),
        };
        let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let path = kb::exports_dir().join(format!("{}-{ts}.kb.json", sanitize_filename(&name)));
        if let Err(e) = std::fs::write(&path, json) {
            return format!("⚠ 写入导出文件失败: {e}");
        }

        let n = data.graph.nodes.len();
        let e = data.graph.edges.len();
        if kb_only {
            format!(
                "📦 导出完成：「{name}」纯库模式\n   知识点 {n} 个 · 关系 {e} 条\n   文件：{}\n   分享给他人从零学习；用 /learn import <路径> 导入",
                path.display()
            )
        } else {
            let l = data.learning.as_ref();
            let quiz = l.map(|x| x.quiz_log.len()).unwrap_or(0);
            let steps = l.map(|x| x.sessions.len()).unwrap_or(0);
            format!(
                "📦 导出完成：「{name}」完整版（含学习记录）\n   知识点 {n} 个 · 关系 {e} 条 · 测验记录 {quiz} 条 · 学习会话 {steps} 次\n   文件：{}\n   备份/换机：拷贝此文件到新机器，/learn import <路径> 导入后进度无损续接",
                path.display()
            )
        }
    }

    /// /learn import <路径> [--as 新名]：导入 .kb.json 导出文件（纯本地操作，零 token）
    fn handle_kb_import_command(&self, arg: &str) -> String {
        use crate::knowledge as kb;

        // 解析参数：文件路径 + 可选 --as 新名
        let rest = arg
            .splitn(2, char::is_whitespace)
            .nth(1)
            .unwrap_or("")
            .trim();
        let mut tokens = rest.split_whitespace();
        let mut path_parts: Vec<&str> = Vec::new();
        let mut new_name: Option<String> = None;
        while let Some(t) = tokens.next() {
            if t == "--as" {
                new_name = tokens.next().map(|s| s.to_string());
            } else {
                path_parts.push(t);
            }
        }
        let path_raw = path_parts.join(" ");
        if path_raw.is_empty() {
            return "用法：/learn import <文件路径> [--as 新名]\n  导入 .kb.json 导出文件；目标库已存在时用 --as 换名导入".to_string();
        }
        let file_path = if path_raw.starts_with("~/") {
            let home = std::env::var("HOME").unwrap_or_default();
            path_raw.replacen("~", &home, 1)
        } else {
            path_raw
        };

        let text = match std::fs::read_to_string(&file_path) {
            Ok(t) => t,
            Err(e) => return format!("⚠ 读取导出文件失败: {file_path}（{e}）"),
        };
        let data: kb::store::KbExport = match serde_json::from_str(&text) {
            Ok(d) => d,
            Err(e) => return format!("⚠ 不是有效的知识库导出文件（{file_path}）: {e}"),
        };
        let conn = match kb::open_db() {
            Ok(c) => c,
            Err(e) => return format!("⚠ 知识库打开失败: {e}"),
        };
        match kb::store::import_topic(&conn, &data, new_name.as_deref()) {
            Ok(rep) => {
                let mut lines = format!(
                    "✅ 导入成功：「{}」\n   知识点 {} 个 · 关系 {} 条（跳过 {}）",
                    rep.topic, rep.nodes_imported, rep.edges_ok, rep.edges_skipped
                );
                if rep.with_learning {
                    lines.push_str(&format!(
                        "\n   学习记录已还原：测验 {} 条 · 会话 {} 次",
                        rep.quiz_log_imported, rep.sessions_imported
                    ));
                }
                lines.push_str(&format!("\n   输入 /learn {} 开始学习", rep.topic));
                lines
            }
            Err(e) => format!("⚠ 导入失败: {e}"),
        }
    }

    /// /learn reset <名称>：复位学习进度（清空掌握度/测验史/会话，保留知识结构）
    fn handle_kb_reset_command(&self, arg: &str) -> String {
        use crate::knowledge as kb;

        let rest = arg
            .splitn(2, char::is_whitespace)
            .nth(1)
            .unwrap_or("")
            .trim();
        let name = rest.trim();
        if name.is_empty() {
            return "用法：/learn reset <名称>\n  复位该知识库的学习进度（掌握度/测验史/学习会话归零），知识点与关系保留。".to_string();
        }

        let conn = match kb::open_db() {
            Ok(c) => c,
            Err(e) => return format!("⚠ 知识库打开失败: {e}"),
        };
        let tid = match kb::store::topic_id(&conn, name) {
            Ok(Some(tid)) => tid,
            Ok(None) => return format!("⚠ 知识库「{name}」不存在。/learn list 查看已有库。"),
            Err(e) => return format!("⚠ 查询失败: {e}"),
        };
        match kb::store::reset_topic_progress(&conn, tid) {
            Ok((nodes, quiz, sessions)) => format!(
                "✅ 学习进度已复位：「{name}」\n   保留知识点 {nodes} 个（结构不变）\n   已清除测验记录 {quiz} 条 · 学习会话 {sessions} 次\n   掌握度全部归零。输入 /learn {name} 从头开始学习。"
            ),
            Err(e) => format!("⚠ 复位失败: {e}"),
        }
    }

    /// `/model` 命令族 —— 提供商与模型的选择/查看
    ///
    /// 用法：
    /// - `/model`                   当前 provider + 模型
    /// - `/model list`              列出全部 provider 及其模型（★ 标记当前）
    /// - `/model use <provider>`    切换 provider（粘性，立即生效）
    /// - `/model set <model>`       切换当前 provider 的模型（立即生效）
    fn handle_model_command(&self, input: &str) -> String {
        // 先 trim（matches_command 允许带首尾空白的消息路由进来），再剥掉 /model 前缀
        let rest = input.trim().strip_prefix("/model").unwrap_or("").trim();
        let current_provider = self.transport.current_provider();
        let current_model = self.transport.model_name();

        if rest.is_empty() {
            // 概览：当前 provider + 模型 + 快捷提示
            format!(
                "当前提供商: {}\n当前模型:   {}\n\n\
                 切换提供商: /model use <名称>\n\
                 切换模型:   /model set <模型名>\n\
                 查看全部:   /model list",
                current_provider.as_deref().unwrap_or("(未确定)"),
                current_model
            )
        } else if let Some(target) = rest.strip_prefix("use ") {
            let target = target.trim();
            if target.is_empty() {
                return "用法: /model use <提供商名称>（先 /model list 查看）".into();
            }
            if self.transport.set_provider(target) {
                // 持久化：把 default_provider 写入 config.toml，重启后仍生效
                if let Ok(mut cfg) = crate::core::Config::load(&self.config_path) {
                    cfg.agent.default_provider = target.to_string();
                    let _ = cfg.save(&self.config_path);
                }
                format!(
                    "✅ 提供商已切换为: {target}（模型: {}，已立即生效）",
                    self.transport.model_name()
                )
            } else {
                let names = self.transport.provider_names();
                if names.is_empty() {
                    "当前为单提供商模式，无可切换目标。".into()
                } else {
                    format!(
                        "❌ 未找到提供商 `{target}`\n可用: {}",
                        names.join(" / ")
                    )
                }
            }
        } else if let Some(new_model) = rest.strip_prefix("set ") {
            let new_model = new_model.trim();
            if new_model.is_empty() {
                "用法: /model set <模型名称>".into()
            } else {
                // 热切换 + 持久化到 config.toml（写入当前 provider 的 model 字段）
                self.transport.set_model(new_model);
                if let Ok(mut cfg) = crate::core::Config::load(&self.config_path) {
                    cfg.api.model = new_model.to_string();
                    let provider_name = if cfg.agent.default_provider.is_empty() {
                        "deepseek".to_string()
                    } else {
                        cfg.agent.default_provider.clone()
                    };
                    if let Some(p) = cfg.providers.get_mut(&provider_name) {
                        p.model = Some(new_model.to_string());
                    }
                    let _ = cfg.save(&self.config_path);
                }
                format!("✅ 模型已切换为: {new_model}（已立即生效）")
            }
        } else if rest == "list" {
            self.render_model_list()
        } else {
            "用法:\n  /model                  — 当前提供商与模型\n  /model list             — 列出全部提供商与模型\n  /model use <提供商>      — 切换提供商（立即生效）\n  /model set <模型名>      — 切换模型（立即生效）".into()
        }
    }

    /// `/model list` 渲染：合并「池内实际可用 provider」与「config.toml 中已配置项」，
    /// 用 ★ 标出当前生效者，并显示每个 provider 的模型名与 base_url 摘要。
    fn render_model_list(&self) -> String {
        let cfg = crate::core::Config::load(&self.config_path).unwrap_or_default();
        let pool_names = self.transport.provider_names();
        let current_provider = self.transport.current_provider();

        // 池内 provider 优先（真正可切换的目标），再补 config 中其余有 key 的项
        let mut ordered: Vec<String> = pool_names.clone();
        for (name, p) in &cfg.providers {
            if ordered.contains(name) {
                continue;
            }
            if p.api_key.is_empty() && !matches!(name.as_str(), "ollama" | "lmstudio") {
                continue;
            }
            ordered.push(name.clone());
        }

        let mut lines = Vec::new();
        for name in &ordered {
            let p = cfg.providers.get(name);
            let in_pool = pool_names.contains(name);
            let is_current = current_provider.as_deref() == Some(name.as_str());
            let mark = if is_current { "★" } else { "·" };
            let model = if is_current {
                // 当前节点以运行时模型为准（可能被 /model set 热改过）
                self.transport.model_name()
            } else {
                p.and_then(|p| p.model.clone())
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| "(默认模型)".into())
            };
            let base = p
                .and_then(|p| p.base_url.clone())
                .unwrap_or_else(|| {
                    crate::provider::default_provider_base_url(name).to_string()
                });
            let weight = p.and_then(|p| p.weight).map(|w| w.to_string());
            let weight_str = weight
                .map(|w| format!(" w={w}"))
                .unwrap_or_default();
            let tag = if in_pool { "" } else { " [未启用]" };
            lines.push(format!("{mark} {name}{tag}\n    模型: {model}\n    地址: {base}{weight_str}"));
        }

        if lines.is_empty() {
            return "未发现可用的提供商配置（请在 config.toml 的 [providers.*] 中配置）".into();
        }

        format!(
            "提供商与模型（★ = 当前生效）:\n\n{}\n\n切换: /model use <提供商>  |  /model set <模型名>",
            lines.join("\n")
        )
    }

    /// 直接回复到外部通道（不经过 AgentSession）
    async fn reply_to_channel(&self, channel: &str, chat_id: &str, text: &str) {
        if let Some(ch) = self.channel_mgr.get(channel) {
            let _ = ch.send_message(chat_id, text).await;
        } else {
            // 静默丢弃曾掩盖 /model list 无反应问题（m02096）：通道未注册必须留痕
            tracing::warn!("[router] 命令回复无处投递：channel={channel} 未注册");
        }
    }

    /// 按来源通道选择事件 sink（会话创建时调用一次，随会话终身使用）
    ///
    /// - `tui`：TuiSink（事件进终端渲染循环；event_tx 未就绪时回退 ChannelSink）
    /// - `telegram`：TelegramSink（MarkdownV2 格式）
    /// - 其余：ChannelSink（文本缓冲后整条发送）
    fn make_sink(&self, channel: &str, chat_id: &str) -> Arc<dyn EventSink> {
        match channel {
            "tui" => match self.tui_event_tx.clone() {
                Some(tx) => Arc::new(TuiSink::new(tx)),
                None => Arc::new(ChannelSink::new(
                    self.channel_mgr.clone(),
                    channel.to_string(),
                    chat_id.to_string(),
                )),
            },
            "telegram" => Arc::new(TelegramSink::new(
                self.channel_mgr.clone(),
                chat_id.to_string(),
            )),
            _ => Arc::new(ChannelSink::new(
                self.channel_mgr.clone(),
                channel.to_string(),
                chat_id.to_string(),
            )),
        }
    }

    /// 按来源构造审批器（Approval Gate）
    ///
    /// - 仅 `ask` 模式 + `tui` 来源（且有事件通道）才注入 `TuiApprover`（弹窗交互）
    /// - 其余来源不注入：闸门 `Ask` 时无审批通道 → 默认拒绝（见 dispatcher::approval_gate）
    fn make_approver(&self, channel: &str) -> Option<Arc<dyn crate::tools::approval::Approver>> {
        if self.config.approval.mode_for(channel) != crate::core::ApprovalMode::Ask {
            return None;
        }
        match channel {
            "tui" => self.tui_event_tx.clone().map(|tx| {
                Arc::new(crate::tools::approval::TuiApprover::new(
                    tx,
                    self.config.approval.timeout_secs,
                )) as Arc<dyn crate::tools::approval::Approver>
            }),
            _ => None,
        }
    }

    /// 获取会话数量
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// 热切换模型（所有 session 共享同一个 transport，切换后立即生效）
    pub fn set_model(&self, model: &str) {
        self.transport.set_model(model);
    }
}

// ----------------------------------------------------------------------------
// 测试
// ----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // ---- /learn 文档读取 ----

    #[tokio::test]
    async fn test_load_study_material_rejects_unparsable_pdf() {
        // 无法提取文字的 PDF 必须返回明确错误，而不是 Ok(空串) 继续建库
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("scan.pdf");
        std::fs::write(&path, b"%PDF-1.4\n%%EOF\n").expect("写测试文件失败");

        let err = load_study_material(&path.to_string_lossy(), "scan")
            .await
            .expect_err("应返回明确错误");
        assert!(
            err.contains("文档解析失败"),
            "错误信息应说明解析失败，实际: {err}"
        );
    }

    // ---- /model 前缀 ----

    #[test]
    fn model_exact_match() {
        assert!(matches_command("/model", "/model"));
    }

    #[test]
    fn model_trailing_space_only() {
        // 仅尾随空白：trim 后即完整命令，应命中
        assert!(matches_command("/model ", "/model"));
        assert!(matches_command("  /model\t", "/model"));
    }

    #[test]
    fn model_with_arg() {
        assert!(matches_command("/model gpt", "/model"));
        assert!(matches_command("/model set deepseek-chat", "/model"));
    }

    #[test]
    fn models_longer_word_not_matched() {
        // /models 是更长的单词，不应被 /model 误触发
        assert!(!matches_command("/models", "/model"));
    }

    #[test]
    fn modelxxx_not_matched() {
        assert!(!matches_command("/modelxxx", "/model"));
        assert!(!matches_command("/modeling", "/model"));
    }

    #[test]
    fn model_leading_whitespace_trimmed() {
        // 消息先 trim：带首部空白的 /model 也应命中
        assert!(matches_command("  /model", "/model"));
        assert!(matches_command("  /model gpt", "/model"));
    }

    // ---- 中文命令 /总结 ----

    #[test]
    fn zongjie_exact_match() {
        assert!(matches_command("/总结", "/总结"));
    }

    #[test]
    fn zongjie_with_space_arg() {
        assert!(matches_command("/总结 一下", "/总结"));
    }

    #[test]
    fn zongjie_yixia_no_space_not_matched() {
        // 无空白分隔的粘连词不应触发路由
        assert!(!matches_command("/总结一下", "/总结"));
    }

    // ---- 其余活前缀 /learn /stop /summary ----

    #[test]
    fn learn_stop_summary_prefixes() {
        assert!(matches_command("/learn", "/learn"));
        assert!(matches_command("/learn list", "/learn"));
        assert!(!matches_command("/learned", "/learn"));
        assert!(matches_command("/stop", "/stop"));
        assert!(matches_command("/stop now", "/stop"));
        assert!(!matches_command("/stopped", "/stop"));
        assert!(matches_command("/summary", "/summary"));
        assert!(!matches_command("/summaryx", "/summary"));
    }

    // ---- 普通消息 ----

    #[test]
    fn plain_message_not_matched() {
        assert!(!matches_command("今天天气不错", "/model"));
        assert!(!matches_command("hello world", "/learn"));
        assert!(!matches_command("总结一下今天的内容", "/总结"));
    }

    // ---- /model list 端到端链路（复现 m02096：TUI 输 /model list 无反应）----

    /// 只关心身份的网络桩：命令拦截路径不应触网
    struct NoopTransport;

    #[async_trait::async_trait]
    impl Transport for NoopTransport {
        async fn chat(
            &self,
            _request: crate::api::ChatRequest,
        ) -> Result<crate::api::ChatResponse, crate::api::ApiError> {
            Err(crate::api::ApiError::RetryExhausted)
        }

        async fn chat_stream(
            &self,
            _request: crate::api::ChatRequest,
            _tx: tokio::sync::mpsc::UnboundedSender<crate::api::ApiEvent>,
        ) -> Result<(), crate::api::ApiError> {
            Err(crate::api::ApiError::RetryExhausted)
        }

        async fn get_balance(&self) -> Result<f64, crate::api::ApiError> {
            Ok(0.0)
        }

        fn model_name(&self) -> String {
            "stub-model".into()
        }

        fn set_model(&self, _model: &str) {}
    }

    /// 记录每次 chat_stream 请求消息的 Transport（空回复 + Done）
    struct SpyTransport(Arc<std::sync::Mutex<Vec<Vec<crate::core::ApiMessage>>>>);

    #[async_trait::async_trait]
    impl Transport for SpyTransport {
        async fn chat(
            &self,
            _request: crate::api::ChatRequest,
        ) -> Result<crate::api::ChatResponse, crate::api::ApiError> {
            Err(crate::api::ApiError::RetryExhausted)
        }

        async fn chat_stream(
            &self,
            request: crate::api::ChatRequest,
            tx: tokio::sync::mpsc::UnboundedSender<crate::api::ApiEvent>,
        ) -> Result<(), crate::api::ApiError> {
            self.0.lock().unwrap().push(request.messages);
            let _ = tx.send(crate::api::ApiEvent::Done);
            Ok(())
        }

        async fn get_balance(&self) -> Result<f64, crate::api::ApiError> {
            Ok(0.0)
        }

        fn model_name(&self) -> String {
            "spy-model".into()
        }

        fn set_model(&self, _model: &str) {}
    }

    /// 单轮会话配置（测试用，护栏关闭）
    fn spy_session_config() -> SessionConfig {
        SessionConfig {
            max_rounds: 1,
            compress_ratio: 0.5,
            creation_nudge_interval: 0,
            memory_nudge_interval: 0,
            tool_result_max_chars: 100,
            guardrails_enabled: false,
            guardrails_max_retries: 1,
            guardrails_storm_window_secs: 60,
            guardrails_storm_max_repeats: 3,
            window_tokens: 128000,
            nudge_ratio: 0.6,
            hard_ratio: 0.9,
            approval: Default::default(),
            distill_enabled: true,
        }
    }

    /// 挂接 SpyTransport 的 Router（无 dispatcher/memory/skill）
    fn spy_router(
        captured: Arc<std::sync::Mutex<Vec<Vec<crate::core::ApiMessage>>>>,
    ) -> SessionRouter {
        SessionRouter::new(
            None,
            None,
            None,
            Arc::new(SpyTransport(captured)),
            Arc::new(ChannelManager::new()),
            &spy_session_config(),
            "test prompt".into(),
            None,
            std::path::PathBuf::from("Z:\\__rhermes_no_such_config__.toml"),
        )
    }

    /// M6：隐身会话不落盘会话消息（/incognito 的「不留痕」必须覆盖持久化）
    #[tokio::test]
    async fn test_incognito_skips_session_message_persist() {
        let tmp = tempfile::tempdir().unwrap();
        let ms = MemorySystem::open(&tmp.path().join("m.db")).unwrap();
        let mem = Arc::new(Mutex::new(ms));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut router = SessionRouter::new(
            None,
            Some(Arc::clone(&mem)),
            None,
            Arc::new(SpyTransport(captured)),
            Arc::new(ChannelManager::new()),
            &spy_session_config(),
            "test prompt".into(),
            None,
            std::path::PathBuf::from("Z:\\__rhermes_no_such_config__.toml"),
        );

        router
            .dispatch(InboundMessage::new("test", "u1", "第一句话"))
            .await;
        {
            let m = mem.lock().unwrap();
            let before = m.load_session_messages("test:u1").unwrap();
            assert!(!before.is_empty(), "正常会话应落盘");
        }

        router
            .dispatch(InboundMessage::new("test", "u1", "/incognito"))
            .await;
        router
            .dispatch(InboundMessage::new("test", "u1", "隐身里的第二句话"))
            .await;
        let m = mem.lock().unwrap();
        let after = m.load_session_messages("test:u1").unwrap();
        assert!(
            !after
                .iter()
                .any(|msg| msg.content.contains("隐身里的第二句话")),
            "隐身期间的消息不应落盘: {after:?}"
        );
    }

    /// S4：一个会话的回合签出执行中，其它会话的入站不被阻塞
    ///
    /// 签出后慢段（LLM 回合）不持有 SessionRouter，因此 u2 的 dispatch 能完整跑完；
    /// 同一 key 在签出期间拒绝并发签到（同会话保序的前提）。
    #[tokio::test]
    async fn test_turn_checkout_does_not_block_other_sessions() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut router = spy_router(captured.clone());

        // u1 的慢回合正在执行：会话已签出（模拟 handle_message 还没返回）
        let mut turn = router
            .checkout_turn(InboundMessage::new("test", "u1", "慢回合"))
            .await
            .expect("u1 应签到成功");
        assert_eq!(router.session_count(), 0, "签出期间会话不在 map 里");

        // 同一 key 的并发签到必须被拒（同会话保序；正常由 gateway 车道保证）
        assert!(
            router
                .checkout_turn(InboundMessage::new("test", "u1", "并发消息"))
                .await
                .is_none(),
            "同一会话不允许并发签到"
        );

        // 另一个会话的完整 dispatch 必须能在短期内跑完，而不是等 u1
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            router.dispatch(InboundMessage::new("test", "u2", "另一会话")),
        )
        .await
        .expect("u2 不应被 u1 的进行中回合阻塞");
        assert_eq!(router.session_count(), 1, "u2 会话应已建好（u1 仍签出）");

        // u1 收敛回 map：会话没有丢
        turn.run().await;
        router.finish_turn(turn).await;
        assert_eq!(router.session_count(), 2, "u1 收敛后两个会话都在");
        // u1 的消息真的进了它自己的上下文
        assert!(
            captured
                .lock()
                .unwrap()
                .iter()
                .any(|msgs| msgs.iter().any(|m| m.content.contains("慢回合"))),
            "u1 的回合应真的执行过"
        );
    }

    /// 1.7：/new 丢弃会话，下一条消息拿到空白上下文
    #[tokio::test]
    async fn new_command_drops_session_context() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut router = spy_router(captured.clone());

        router
            .dispatch(InboundMessage::new("test", "u1", "第一句话"))
            .await;
        assert_eq!(router.session_count(), 1);

        router
            .dispatch(InboundMessage::new("test", "u1", "/new"))
            .await;
        assert_eq!(router.session_count(), 0, "/new 应丢弃会话");

        router
            .dispatch(InboundMessage::new("test", "u1", "第二句话"))
            .await;
        let calls = captured.lock().unwrap();
        let last = calls.last().expect("应有第二次模型调用");
        assert!(
            !last.iter().any(|m| m.content.contains("第一句话")),
            "新会话不应带上旧对话: {last:?}"
        );
        assert!(
            last.iter().any(|m| m.content.contains("第二句话")),
            "新会话应包含新消息: {last:?}"
        );
    }

    /// 3.4：--resume 恢复的历史回填首个 TUI 会话的模型上下文，
    /// 且只回填一次（System 提示不上送；其他通道与 /new 之后不再回填）
    #[tokio::test]
    async fn resume_history_seeds_first_tui_session_once() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut router = spy_router(captured.clone());
        router.set_resume_history(vec![
            crate::tui::Message::user("上次的问题"),
            crate::tui::Message::assistant("上次的回答"),
            crate::tui::Message::system("📂 已恢复上一次会话"),
        ]);

        router
            .dispatch(InboundMessage::new("tui", "local", "新问题"))
            .await;
        {
            let calls = captured.lock().unwrap();
            let last = calls.last().expect("应有模型调用");
            let non_system: Vec<&str> = last
                .iter()
                .filter(|m| m.role != "system")
                .map(|m| m.content.as_str())
                .collect();
            assert_eq!(
                non_system,
                vec!["上次的问题", "上次的回答", "新问题"],
                "恢复的历史应按序回填，System 提示不应上送: {last:?}"
            );
        }

        // 其他通道不应拿到 TUI 的恢复历史
        router
            .dispatch(InboundMessage::new("wechat", "u1", "另一通道消息"))
            .await;
        {
            let calls = captured.lock().unwrap();
            let last = calls.last().expect("应有第二次模型调用");
            assert!(
                !last.iter().any(|m| m.content.contains("上次的问题")),
                "非 TUI 会话不应带恢复历史: {last:?}"
            );
        }

        // /new 丢弃会话后不再回填（--resume 只恢复一次）
        router
            .dispatch(InboundMessage::new("tui", "local", "/new"))
            .await;
        router
            .dispatch(InboundMessage::new("tui", "local", "第三条"))
            .await;
        {
            let calls = captured.lock().unwrap();
            let last = calls.last().expect("应有第三次模型调用");
            assert!(
                !last.iter().any(|m| m.content.contains("上次的问题")),
                "回填应只发生一次，/new 后不应复活: {last:?}"
            );
        }
    }

    #[tokio::test]
    async fn model_list_command_replies_via_tui_outbound() {
        // 完整链路：dispatch 拦截 → handle_model_command → reply_to_channel
        // → TuiChannel::send_message → TUI_OUTBOUND 队列 →（生产环境 App 上屏）
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let _ = crate::tui::channel::TUI_OUTBOUND.set(tx);

        let mut channel_mgr = ChannelManager::new();
        channel_mgr.register(Arc::new(crate::tui::channel::TuiChannel));

        let session_config = SessionConfig {
            max_rounds: 1,
            compress_ratio: 0.5,
            creation_nudge_interval: 0,
            memory_nudge_interval: 0,
            tool_result_max_chars: 100,
            guardrails_enabled: false,
            guardrails_max_retries: 1,
            guardrails_storm_window_secs: 60,
            guardrails_storm_max_repeats: 3,
            // D23 §2.6 新增字段（SessionConfig 扩展连带适配，session-integration）
            window_tokens: 128000,
            nudge_ratio: 0.6,
            hard_ratio: 0.9,
            approval: Default::default(),
            distill_enabled: true,
        };

        let mut router = SessionRouter::new(
            None,
            None,
            None,
            Arc::new(NoopTransport),
            Arc::new(channel_mgr),
            &session_config,
            "test prompt".into(),
            None,
            // 指向不存在的配置：列表为空也应回复"(无已配置的 provider)"
            std::path::PathBuf::from("Z:\\__rhermes_no_such_config__.toml"),
        );

        router
            .dispatch(InboundMessage::new("tui", "local", "/model list"))
            .await;

        let reply = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await;
        let reply = reply
            .expect("2 秒内应收到 TUI 出站回复（m02096：/model list 无反应）")
            .expect("TUI 出站通道不应关闭");
        // 空配置下回复空列表提示；正常配置下回复「提供商与模型」清单
        assert!(
            reply.contains("提供商"),
            "回复应包含提供商列表文本: {reply}"
        );
    }

    // ---- Side Chat（旁路提问 /side）----

    /// 记录 chat（非流式）请求并返回固定答案的 mock Transport
    struct SideSpyTransport {
        captured: Arc<std::sync::Mutex<Vec<Vec<crate::core::ApiMessage>>>>,
    }

    #[async_trait::async_trait]
    impl Transport for SideSpyTransport {
        async fn chat(
            &self,
            request: crate::api::ChatRequest,
        ) -> Result<crate::api::ChatResponse, crate::api::ApiError> {
            self.captured.lock().unwrap().push(request.messages);
            Ok(crate::api::ChatResponse {
                id: "side-1".into(),
                choices: vec![crate::api::Choice {
                    index: 0,
                    message: crate::api::ResponseMessage {
                        role: "assistant".into(),
                        content: Some("旁路答案".into()),
                        reasoning_content: None,
                        tool_calls: None,
                    },
                    finish_reason: Some("stop".into()),
                }],
                usage: None,
            })
        }

        async fn chat_stream(
            &self,
            _request: crate::api::ChatRequest,
            _tx: tokio::sync::mpsc::UnboundedSender<crate::api::ApiEvent>,
        ) -> Result<(), crate::api::ApiError> {
            Err(crate::api::ApiError::RetryExhausted)
        }

        async fn get_balance(&self) -> Result<f64, crate::api::ApiError> {
            Ok(0.0)
        }

        fn model_name(&self) -> String {
            "side-spy".into()
        }

        fn set_model(&self, _model: &str) {}
    }

    /// 记录出站文本的测试通道
    struct RecordingChannel(Arc<std::sync::Mutex<Vec<String>>>);

    #[async_trait::async_trait]
    impl crate::channel::Channel for RecordingChannel {
        fn start(
            self: Arc<Self>,
            _inbound_tx: tokio::sync::mpsc::UnboundedSender<InboundMessage>,
            _shutdown_rx: tokio::sync::broadcast::Receiver<()>,
        ) -> tokio::task::JoinHandle<()> {
            tokio::spawn(async {})
        }

        async fn send_message(
            &self,
            _chat_id: &str,
            text: &str,
        ) -> Result<(), crate::channel::ChannelError> {
            self.0.lock().unwrap().push(text.to_string());
            Ok(())
        }

        fn name(&self) -> &'static str {
            "test"
        }
    }

    fn side_router(
        captured: Arc<std::sync::Mutex<Vec<Vec<crate::core::ApiMessage>>>>,
        replies: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> SessionRouter {
        let mut channel_mgr = ChannelManager::new();
        channel_mgr.register(Arc::new(RecordingChannel(replies)));
        SessionRouter::new(
            None,
            None,
            None,
            Arc::new(SideSpyTransport { captured }),
            Arc::new(channel_mgr),
            &spy_session_config(),
            "test prompt".into(),
            None,
            std::path::PathBuf::from("Z:\\__rhermes_no_such_config__.toml"),
        )
    }

    /// /side 带当前会话上下文提问，且不写入主上下文
    #[tokio::test]
    async fn side_question_uses_context_without_mutating_it() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let replies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut router = side_router(captured.clone(), replies.clone());

        // 先发一句，让会话里有一段对话上下文（chat_stream 报错不影响用户消息入 log）
        router
            .dispatch(InboundMessage::new("test", "u1", "第一句话"))
            .await;
        assert_eq!(router.session_count(), 1);
        let before = {
            let session = router.sessions.get("test:u1").expect("会话应存在");
            let ctx = session.context_handle();
            let guard = ctx.lock().unwrap();
            (guard.log_len(), guard.estimated_tokens())
        };

        router
            .dispatch(InboundMessage::new("test", "u1", "/side 这个函数是干嘛的"))
            .await;

        // 旁路请求：非流式 chat 收到一次，上下文快照 + 旁路提示
        let sent = captured.lock().unwrap();
        assert_eq!(sent.len(), 1, "应恰好发出一次旁路 chat 请求");
        let msgs = &sent[0];
        assert!(
            msgs.iter().any(|m| m.content.contains("第一句话")),
            "旁路请求应包含当前会话上下文"
        );
        let last = msgs.last().expect("应有旁路提示消息");
        assert!(last.content.contains("旁路提问"), "最后一条应为旁路提示: {}", last.content);
        assert!(last.content.contains("这个函数是干嘛的"));

        // 回答回到通道
        let rep = replies.lock().unwrap();
        assert!(
            rep.iter().any(|t| t.contains("旁路回答") && t.contains("旁路答案")),
            "应回复旁路答案: {rep:?}"
        );

        // 主上下文未被改动
        let session = router.sessions.get("test:u1").expect("会话仍在");
        let ctx = session.context_handle();
        let guard = ctx.lock().unwrap();
        assert_eq!(
            (guard.log_len(), guard.estimated_tokens()),
            before,
            "/side 不应修改主上下文"
        );
    }

    /// /side 无参数 → 用法提示，不建会话、不发请求
    #[tokio::test]
    async fn side_without_question_replies_usage() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let replies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut router = side_router(captured.clone(), replies.clone());

        router
            .dispatch(InboundMessage::new("test", "u2", "/side"))
            .await;

        assert_eq!(router.session_count(), 0, "用法提示不应建会话");
        assert!(captured.lock().unwrap().is_empty(), "不应发请求");
        let rep = replies.lock().unwrap();
        assert!(rep.iter().any(|t| t.contains("用法")), "应回复用法: {rep:?}");
    }

    // ---- /incognito · /memory forget · 渠道会话消息落盘 ----

    #[tokio::test]
    async fn incognito_toggles_session_and_replies() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let replies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut router = side_router(captured.clone(), replies.clone());

        // 无会话时提示先发消息
        router
            .dispatch(InboundMessage::new("test", "u9", "/incognito"))
            .await;
        assert!(replies
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.contains("还没有会话")));

        // 建会话后切换
        router
            .dispatch(InboundMessage::new("test", "u9", "你好"))
            .await;
        replies.lock().unwrap().clear();

        router
            .dispatch(InboundMessage::new("test", "u9", "/incognito"))
            .await;
        assert!(router.sessions.get("test:u9").unwrap().is_incognito());
        assert!(replies
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.contains("隐身模式已开启")));

        router
            .dispatch(InboundMessage::new("test", "u9", "/incognito"))
            .await;
        assert!(!router.sessions.get("test:u9").unwrap().is_incognito());
        assert!(replies
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.contains("隐身模式已关闭")));
    }

    #[tokio::test]
    async fn memory_forget_clears_current_scope_only() {
        let tmp = tempfile::tempdir().unwrap();
        let mem = Arc::new(std::sync::Mutex::new(
            crate::agent::MemorySystem::open(tmp.path().join("mem.db")).unwrap(),
        ));
        mem.lock()
            .unwrap()
            .remember_scoped("forgettable token alpha", &[], "rhermes", "test:u5")
            .unwrap();
        mem.lock()
            .unwrap()
            .remember_scoped("keep token alpha", &[], "rhermes", "other:1")
            .unwrap();
        let replies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut channel_mgr = ChannelManager::new();
        channel_mgr.register(Arc::new(RecordingChannel(replies.clone())));
        let mut router = SessionRouter::new(
            None,
            Some(mem.clone()),
            None,
            Arc::new(SideSpyTransport {
                captured: Arc::new(std::sync::Mutex::new(Vec::new())),
            }),
            Arc::new(channel_mgr),
            &spy_session_config(),
            "test prompt".into(),
            None,
            std::path::PathBuf::from("Z:\\__rhermes_no_such_config__.toml"),
        );

        router
            .dispatch(InboundMessage::new("test", "u5", "/memory forget"))
            .await;
        {
            let rep = replies.lock().unwrap();
            assert!(
                rep.iter().any(|t| t.contains("已清空") && t.contains("1 条")),
                "应回复清空条数: {rep:?}"
            );
        }
        assert!(mem
            .lock()
            .unwrap()
            .search_scoped("test:u5", "forgettable", 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            mem.lock()
                .unwrap()
                .search_scoped("other:1", "keep", 10)
                .unwrap()
                .len(),
            1,
            "其他作用域的记忆不应被清"
        );
    }

    #[tokio::test]
    async fn channel_session_messages_are_persisted() {
        let tmp = tempfile::tempdir().unwrap();
        let mem = Arc::new(std::sync::Mutex::new(
            crate::agent::MemorySystem::open(tmp.path().join("mem.db")).unwrap(),
        ));
        let replies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut channel_mgr = ChannelManager::new();
        channel_mgr.register(Arc::new(RecordingChannel(replies.clone())));
        let mut router = SessionRouter::new(
            None,
            Some(mem.clone()),
            None,
            Arc::new(SideSpyTransport {
                captured: Arc::new(std::sync::Mutex::new(Vec::new())),
            }),
            Arc::new(channel_mgr),
            &spy_session_config(),
            "test prompt".into(),
            None,
            std::path::PathBuf::from("Z:\\__rhermes_no_such_config__.toml"),
        );

        router
            .dispatch(InboundMessage::new("test", "u6", "remember me question"))
            .await;
        let msgs = mem
            .lock()
            .unwrap()
            .load_session_messages("test:u6")
            .unwrap();
        assert!(
            msgs.iter().any(|m| m.content.contains("remember me question")),
            "渠道会话消息应落盘: {msgs:?}"
        );
    }
}
