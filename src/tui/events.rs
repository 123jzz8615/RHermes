//! TUI 事件消费：API 事件流（流式回复/工具调用/用量统计）、
//! 外部通道入站消息轮询与 TUI 出站队列上屏。
//!
//! 自 mod.rs 机械拆出，逻辑零改动。

use std::time::Duration;

use super::types::{Message, Role};
use super::{App, InputMode, PendingApproval};
use crate::api::ApiEvent;

impl App {
    // ---- 外部通道消息轮询（非阻塞） ----

    /// 非阻塞检查外部通道（微信/Telegram）入站消息
    pub(super) fn poll_inbound_messages(&mut self) {
        if let Some(ref mut rx) = self.inbound_rx {
            // 非阻塞接收所有待处理消息（仅显示通知，实际处理由后台 SessionRouter 完成）
            while let Ok(inbound) = rx.try_recv() {
                tracing::info!(
                    "[Channel] {} 收到消息 [{}]: {:.60}",
                    inbound.channel,
                    inbound.sender_id,
                    inbound.content
                );
                self.messages.push(Message::system(format!(
                    "📱 [{}] {}: {}",
                    inbound.channel, inbound.sender_id, inbound.content
                )));
            }
        }
    }

    // ---- API 事件处理 ----

    pub(super) fn handle_api_events(&mut self) {
        // 检测请求停滞：超过 20 秒无响应则提示
        // （审批弹窗等待用户输入期间不算停滞）
        if self.running && self.pending_approval.is_none() && !self.stall_warned {
            if let Some(start) = self.response_start {
                let elapsed = start.elapsed();
                if elapsed > Duration::from_secs(20) {
                    self.stall_warned = true;
                    let secs = elapsed.as_secs();
                    let warn_msg = format!(
                        "⚠ 请求已发送 {secs} 秒，仍未收到响应。网络可能较慢或 API 服务异常。"
                    );
                    self.messages.push(Message::system(&warn_msg));
                    tracing::warn!("{warn_msg}");
                }
            }
        }

        while let Ok(event) = self.event_rx.try_recv() {
            // 1.8：取消后丢弃迟到的事件，等 Done 收尾（不再上屏半截回复）
            if self.cancelled_turn {
                if matches!(event, ApiEvent::Done) {
                    self.cancelled_turn = false;
                    self.running = false;
                    self.streaming_buffer.clear();
                    self.thinking_buffer.clear();
                    self.messages.retain(|m| {
                        !(m.role == Role::System
                            && (m.content.starts_with("⏳") || m.content.starts_with("🔧")))
                    });
                    // 被取消的本轮收尾后：若有排队消息则继续发下一条
                    self.drain_queued_input();
                }
                continue;
            }
            match event {
                ApiEvent::StreamChunk(chunk) => {
                    // 移除之前的系统提示（⏳🔧），让位给实际回复
                    self.messages
                        .retain(|m| !(m.role == Role::System && m.content.starts_with("⏳")));
                    self.streaming_buffer.push_str(&chunk);
                    self.running = true;
                    // 用户留在底部才跟随新流式内容；滚上去阅读时保持视口
                    if !self.user_scrolled {
                        self.scroll_offset = 0;
                    }
                }
                ApiEvent::ApprovalRequest {
                    tool,
                    tier,
                    summary,
                    respond,
                } => {
                    // Approval Gate：弹窗接管输入；y 允许一次 · a 本次会话始终允许 · n/Esc 拒绝。
                    // M7：记录进入前的模式（可能是 Transcript 模态），审批结束后恢复，
                    // 否则 Transcript 弹窗会永久失去按键控制。
                    self.mode_before_approval = Some(self.input_mode);
                    self.pending_approval = Some(PendingApproval {
                        tool,
                        tier,
                        summary,
                        respond: Some(respond),
                    });
                    self.input_mode = InputMode::Approval;
                    self.running = true;
                }
                ApiEvent::Done => {
                    // 清除所有系统提示（⏳🔧），只保留实际对话
                    self.messages.retain(|m| {
                        !(m.role == Role::System
                            && (m.content.starts_with("⏳") || m.content.starts_with("🔧")))
                    });
                    // 流结束，停止计时
                    if let Some(start) = self.response_start.take() {
                        self.last_response_secs = start.elapsed().as_secs();
                    }
                    // 先输出思考流（如果开启且有内容）— 折叠展示，超过 200 字截断
                    if self.show_thinking && !self.thinking_buffer.is_empty() {
                        let thinking = self.thinking_buffer.clone();
                        let display = if thinking.chars().count() > 200 {
                            let head: String = thinking.chars().take(180).collect();
                            format!(
                                "> 🤔 **思考过程** ({} 字)\n> {}\n> …（已截断，共 {} 字）",
                                thinking.chars().count(),
                                head.lines().collect::<Vec<_>>().join("\n> "),
                                thinking.chars().count()
                            )
                        } else {
                            format!(
                                "> 🤔 **思考过程**\n> {}",
                                thinking.lines().collect::<Vec<_>>().join("\n> ")
                            )
                        };
                        self.messages.push(Message::system(&display));
                    }
                    self.thinking_buffer.clear();
                    // 将缓冲内容作为完整消息
                    let content = self.streaming_buffer.clone();
                    if !content.is_empty() {
                        self.messages.push(Message::assistant(&content));
                    }
                    self.streaming_buffer.clear();
                    self.running = false;
                    if !self.user_scrolled {
                        self.scroll_offset = 0;
                    }
                    // 本轮已结束：残留的审批弹窗（如已超时/已取消）一并清掉
                    self.clear_pending_approval();
                    // Steer 排队：本轮结束后自动发送队列里的下一条
                    self.drain_queued_input();
                }
                ApiEvent::Balance(balance) => {
                    self.stats.balance_cny = balance;
                }
                ApiEvent::ToolCalls(calls) => {
                    let details: String = calls
                        .iter()
                        .map(|c| {
                            // P4：参数摘要截 80 字符（原"完整展示参数"会把 write_file
                            // 等超长参数整段刷进聊天区；完整输出看结果 cell 的 └ 预览）
                            let args = if c.arguments.chars().count() > 80 {
                                let head: String = c.arguments.chars().take(80).collect();
                                format!("{head}…")
                            } else {
                                c.arguments.clone()
                            };
                            format!("{}({})", c.name, args)
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.messages
                        .push(Message::system(format!("🔧 正在执行: {}", details)));
                    self.running = true;
                    if !self.user_scrolled {
                        self.scroll_offset = 0;
                    }
                }
                ApiEvent::Usage(usage) => {
                    let pricing = self.current_config.as_ref().map(|c| &c.pricing);
                    self.stats.update_from_usage(&usage, pricing);
                }
                ApiEvent::Thinking(text) => {
                    // 累积思考流到 buffer，Done 时一次性展示
                    // P1 修复：原为空实现导致思考流内容在流式期间丢失
                    self.thinking_buffer.push_str(&text);
                }
                ApiEvent::ProviderMeta(meta) => {
                    // 记录 provider 元数据用于状态栏展示
                    if let Some(ref m) = meta.routed_model {
                        self.stats.routed_model = m.clone();
                    }
                    if let Some(latency) = meta.latency_ms {
                        self.stats.last_latency_ms = latency;
                    }
                    self.last_provider_meta = Some(meta);
                }
                ApiEvent::Status(text) => {
                    // P4 可见性：中间过程（重试/超时/空响应）上屏。
                    // ◌ 前缀区别于 ⏳/🔧（会被 Done 清理）与 ⚠（错误），
                    // 保留在对话流中作为"当时发生了什么"的审计记录
                    self.messages.push(Message::system(&format!("◌ {text}")));
                    if !self.user_scrolled {
                        self.scroll_offset = 0;
                    }
                }
                ApiEvent::ToolResult {
                    name,
                    duration_ms,
                    success,
                    output,
                    preview,
                } => {
                    // P4 可见性：Codex 式工具 cell——工具输出此前在 TUI 完全不可见
                    let mark = if success { "✓" } else { "✗" };
                    let mut cell = format!("• {} · {}ms {}", name, duration_ms, mark);
                    let trimmed = preview.trim();
                    if !trimmed.is_empty() {
                        let lines: Vec<&str> = trimmed.lines().collect();
                        let head = 6;
                        let tail = 4;
                        let shown = if lines.len() > head + tail {
                            let mut kept: Vec<String> = lines[..head]
                                .iter()
                                .map(|line| (*line).to_string())
                                .collect();
                            kept.push(format!("… +{} lines", lines.len() - head - tail));
                            kept.extend(lines[lines.len() - tail..].iter().map(|line| line.to_string()));
                            let mut text = kept.join("\n");
                            let max_chars = 400;
                            if text.chars().count() > max_chars {
                                let head_chars: String = text.chars().take(max_chars).collect();
                                text = format!("{head_chars}…");
                            }
                            text
                        } else {
                            trimmed.to_string()
                        };
                        cell.push_str(&format!("\n└ {shown}"));
                    }
                    let mut message = Message::system(&cell);
                    message.tool_output = Some(output);
                    self.messages.push(message);
                    if !self.user_scrolled {
                        self.scroll_offset = 0;
                    }
                }
                ApiEvent::Error(err) => {
                    if let Some(ref d) = self.debug {
                        if let Ok(mut dbg) = d.lock() {
                            dbg.record_error("api", &err);
                        }
                    }
                    self.response_start.take();
                    self.messages.push(Message::system(format!("⚠ {err}")));
                    self.streaming_buffer.clear();
                    self.thinking_buffer.clear();
                    self.running = false;
                    // 本轮已结束：残留的审批弹窗（如已超时）一并清掉
                    self.clear_pending_approval();
                    // Steer 排队：本轮出错结束后仍把排队消息发出去
                    self.drain_queued_input();
                }
            }
        }
    }

    /// 消费 TUI 出站队列（TuiChannel.send_message → 这里上屏）
    ///
    /// router 的命令回复（/learn list、/model 等 reply_to_channel 短路返回）不经
    /// ApiEvent 流，因此收到出站消息即视为本轮完成：清 running/计时，防“等待响应”卡死。
    pub(super) fn poll_outbound_messages(&mut self) {
        if let Some(ref mut rx) = self.outbound_rx {
            let mut got = false;
            while let Ok(text) = rx.try_recv() {
                if !text.is_empty() {
                    tracing::debug!("[tui] 出站消息上屏: {:.60}", text);
                    self.messages.push(Message::assistant(&text));
                    if !self.user_scrolled {
                        self.scroll_offset = 0;
                    }
                    got = true;
                }
            }
            if got {
                // 命令回复到达 = 本轮结束（普通对话的 Done 事件也会先清一次，双保险）
                if self.running && self.streaming_buffer.is_empty() {
                    self.running = false;
                    self.response_start.take();
                    self.messages.retain(|m| {
                        !(m.role == Role::System
                            && (m.content.starts_with("⏳") || m.content.starts_with("🔧")))
                    });
                }
                // Steer 排队：本轮结束后自动发送下一条
                self.drain_queued_input();
            }
        }
    }
}
