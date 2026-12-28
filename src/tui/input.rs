//! TUI 键盘输入：提交（Enter）、粘贴、Normal/Selection/Transcript
//! 三态按键状态机与命令面板补全。
//!
//! 自 mod.rs 机械拆出，逻辑零改动。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::App;
use super::command_registry;
use super::selection::{SelectionItem, SelectionPopup};
use super::theme;
use super::transcript::TranscriptPopup;
use super::types::{Message, Role};
use super::{InputMode, SelectionKind};
use crate::channel::InboundMessage;
use crate::core::Config;

/// 运行中可以立即执行的「本地即时命令」白名单（只读 / 界面类，不影响进行中的回合）
///
/// 只按命令名判断（不看参数形态）：`/config set`、`/theme set` 之类也放行，
/// 它们改的是本地配置，不会与进行中的模型回合抢会话状态。
fn local_instant_command(input: &str) -> bool {
    let name = input
        .split([' ', '\u{3000}'])
        .next()
        .unwrap_or_default();
    matches!(
        name,
        "/help"
            | "/?"
            | "/version"
            | "/tools"
            | "/thinking"
            | "/clear"
            | "/theme"
            | "/config"
            | "/quit"
            | "/exit"
    )
}

impl App {
    // ---- 输入提交与命令分发（P1 拆分：原 KeyCode::Enter 臂 ~700 行单体） ----

    /// 提交当前输入：解析并分发（原 Enter 臂主体，语义逐行保持）。
    ///
    /// 流程：running/空输入短路 → router 白名单转发（统一注册表判定）→
    /// 未知斜杠命令给相近命令建议（P1 新语义，不外发、保留输入）→
    /// 本地命令分发 → 普通消息兜底（/plan 包装 + router/cmd_tx/模拟三路径）→
    /// 输入历史维护。
    fn handle_submit(&mut self, text: String) {
        if self.running {
            // M1：本地即时命令（/help /version /theme /config /clear …）运行中也立即执行，
            // 不入队 —— 它们只是读状态 / 切界面，不碰模型回合，排队只会让用户干等。
            // 其余本地命令（/note /归档 /compress /new /init …）与 Router 命令仍排队：
            // 它们会写文件/记忆、转发到会话侧或重置会话状态，插进正在跑的回合会造成竞争。
            let trimmed = text.trim();
            let is_instant = local_instant_command(trimmed);
            if !is_instant {
                // 其余输入（普通消息 / Router 命令）入队（FIFO，本轮结束后自动发送）
                let input = trimmed.to_string();
                if input.is_empty() {
                    return;
                }
                self.queued_inputs.push_back(input.clone());
                let preview: String = input.chars().take(40).collect();
                self.messages.push(Message::system(format!(
                    "📥 已排队（第 {} 条），本轮结束后自动发送：{preview}",
                    self.queued_inputs.len()
                )));
                // 与正常提交一致：记入输入历史并清空输入框
                self.input_history.push(input);
                if self.input_history.len() > 50 {
                    self.input_history.remove(0);
                }
                self.history_idx = self.input_history.len();
                self.composer.set_text("");
                self.cmd_suggestions.clear();
                self.suggestion_idx = 0;
                return;
            }
            // 本地命令：不 return —— 继续走下面的本地分发（运行中立即执行）
        }
        let input = text.trim().to_string();
        if input.is_empty() {
            return;
        }

        // P3：/model use 无参数形态 → 弹窗选择提供商（在 router 转发之前拦截）。
        // 构建失败（配置加载失败 / 无可用 provider）时降级走原转发路径，语义不变；
        // 弹窗打开时 composer 不清空（Esc 取消后回到原输入态）。
        if self.tui_router_mode
            && self.channel_inbound_tx.is_some()
            && input == "/model use"
        {
            if let Some(popup) = self.build_provider_selection() {
                self.selection = Some(popup);
                self.input_mode = InputMode::Selection;
                return;
            }
        }

        // router 模式：agent 相关命令转发给 SessionRouter（与外部通道一致）
        if self.tui_router_mode {
            if let command_registry::LookupResult::Router = command_registry::lookup(&input) {
                if let Some(tx) = &self.channel_inbound_tx {
                    // 状态栏 📚 本地显示同步（真实 kb_mode 在 router 会话里）
                    if input == "/stop" || input.starts_with("/stop ") {
                        self.learn_topic = None;
                    } else if let Some(rest) = input.strip_prefix("/learn ") {
                        if let Some(name) = rest.split_whitespace().next() {
                            if name != "list" && name != "列表" {
                                self.learn_topic = Some(name.to_string());
                            }
                        }
                    }
                    self.messages.push(Message::user(&input));
                    let _ = tx.send(InboundMessage::new("tui", "local", input.clone()));
                    // 输入历史维护（与正常路径一致）
                    let trimmed = input.clone();
                    if !trimmed.is_empty() {
                        self.input_history.push(trimmed);
                        if self.input_history.len() > 50 {
                            self.input_history.remove(0);
                        }
                    }
                    self.history_idx = self.input_history.len();
                    self.composer.set_text("");
                    self.cmd_suggestions.clear();
                    self.suggestion_idx = 0;
                    return;
                }
            }
        }

        // 未知斜杠命令：给相近命令建议，不外发（P1 新语义；P3 命令面板的前置）。
        // 与裸 /plan 一致：保持输入框内容不变，方便修正后重新提交。
        if let command_registry::LookupResult::UnknownWithSuggestions(ref suggestions) =
            command_registry::lookup(&input)
        {
            if !suggestions.is_empty() {
                self.messages.push(Message::system(format!(
                    "未知命令「{input}」。相近命令: {}",
                    suggestions.join("  ")
                )));
                return;
            }
        }

        // 解析命令名与参数（按第一个空格切分，ASCII / 全角空格均可；
        // 无参数时 rest 为空。全角空格切分保留 /回忆　关键词 的原语义）
        let (cmd, rest) = match input.split_once(' ') {
            Some(pair) => pair,
            None => match input.split_once('\u{3000}') {
                Some(pair) => pair,
                None => (input.as_str(), ""),
            },
        };

        // 本地命令分发；未命中走普通消息兜底
        if !self.dispatch_local_command(cmd, rest) && !self.dispatch_plain_message(&input) {
            // 裸 /plan 只显示用法：保持输入框与历史不变（与拆分前 return 语义一致）
            return;
        }

        // 保存到输入历史（最多 50 条）
        let trimmed = input.clone();
        if !trimmed.is_empty() {
            self.input_history.push(trimmed);
            if self.input_history.len() > 50 {
                self.input_history.remove(0);
            }
        }
        self.history_idx = self.input_history.len();
        self.composer.set_text("");
        self.cmd_suggestions.clear();
        self.suggestion_idx = 0;
    }

    /// 括号粘贴入口（Event::Paste）：截断到 100_000 字符后插入 composer。
    /// 多行粘贴可含换行，**绝不触发提交**（提交只走 Enter）。
    pub(super) fn handle_paste(&mut self, text: String) {
        const PASTE_MAX_CHARS: usize = 100_000;
        let truncated: String = text.chars().take(PASTE_MAX_CHARS).collect();
        self.composer.paste(&truncated);
    }

    // ---- 键盘事件 ----

    pub(super) fn handle_key(&mut self, key: KeyEvent) {
        // P1 状态机：按输入模式分流（P3 接线 Selection：选择弹窗接管按键）
        match self.input_mode {
            // 命令面板是 Normal 模式内的覆盖层（由 cmd_suggestions 驱动，不切模式），
            // Palette 预留位保持与 Normal 一致的行为
            InputMode::Normal | InputMode::Palette => self.handle_key_normal(key),
            InputMode::Selection => self.handle_key_selection(key),
            InputMode::Transcript => self.handle_key_transcript(key),
            InputMode::Approval => self.handle_key_approval(key),
        }
    }

    /// Approval 模式按键处理（Approval Gate 弹窗接管）：
    /// `y` / Enter → 允许一次 · `a` → 本次会话始终允许 · `n` / Esc → 拒绝 · 其余键忽略。
    /// 弹窗意外缺失时回 Normal 防死锁。
    fn handle_key_approval(&mut self, key: KeyEvent) {
        if self.pending_approval.is_none() {
            self.input_mode = InputMode::Normal;
            return;
        }
        // Ctrl+C：与 Normal 模式语义一致——取消本轮（审批按拒绝回包）
        if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
            self.resolve_pending_approval(crate::tools::approval::ApprovalDecision::Deny);
            if self.running {
                if let Some(signal) = &self.cancel_signal {
                    signal.cancel();
                }
                self.cancelled_turn = true;
                self.running = false;
                self.response_start = None;
                self.messages
                    .retain(|m| !(m.role == Role::System && m.content.starts_with("⏳")));
                // Ctrl+C = 全停：排队消息一并清空
                let dropped = self.clear_queued_inputs();
                let msg = if dropped > 0 {
                    format!("⏹ 已取消本轮（清空 {dropped} 条排队消息）")
                } else {
                    "⏹ 已取消本轮".to_string()
                };
                self.messages.push(Message::system(&msg));
            }
            return;
        }
        let decision = match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                Some(crate::tools::approval::ApprovalDecision::AllowOnce)
            }
            KeyCode::Char('a') | KeyCode::Char('A') => {
                Some(crate::tools::approval::ApprovalDecision::AllowAlways)
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                Some(crate::tools::approval::ApprovalDecision::Deny)
            }
            _ => None,
        };
        if let Some(decision) = decision {
            self.resolve_pending_approval(decision);
        }
    }

    /// 回传审批决定并关闭弹窗（回包通道已断则静默忽略——例如已超时/已取消）
    fn resolve_pending_approval(&mut self, decision: crate::tools::approval::ApprovalDecision) {
        if let Some(pending) = self.pending_approval.take() {
            if let Some(respond) = pending.respond {
                let _ = respond.send(decision);
            }
        }
        self.restore_mode_after_approval();
    }

    /// 丢弃待处理审批弹窗（不回包；oneshot 关闭 → 闸门按拒绝处理）
    pub(super) fn clear_pending_approval(&mut self) {
        if self.pending_approval.take().is_some() {
            self.restore_mode_after_approval();
        }
    }

    /// M7：审批结束后恢复进入前的模式
    ///
    /// Transcript 弹窗在审批期间仍然开着（remder 时审批在上层），如果直接回 Normal，
    /// 弹窗的 Esc/↑↓ 就再也没人处理。恢复时确认弹窗仍存在，否则回 Normal。
    fn restore_mode_after_approval(&mut self) {
        let prev = self.mode_before_approval.take();
        if self.input_mode != InputMode::Approval {
            // 用户/事件在审批期间已切走了模式：尊重现状
            return;
        }
        self.input_mode = match prev {
            Some(InputMode::Transcript) if self.transcript.is_some() => InputMode::Transcript,
            Some(InputMode::Selection) if self.selection.is_some() => InputMode::Selection,
            _ => InputMode::Normal,
        };
    }

    /// 本轮结束后自动发送队列里的下一条消息（Steer 排队）
    pub(super) fn drain_queued_input(&mut self) {
        if self.running || self.queued_inputs.is_empty() {
            return;
        }
        if let Some(next) = self.queued_inputs.pop_front() {
            let preview: String = next.chars().take(40).collect();
            self.messages.push(Message::system(format!(
                "📤 发送排队的消息（剩余 {} 条）：{preview}",
                self.queued_inputs.len()
            )));
            self.handle_submit(next);
        }
    }

    /// 清空排队消息（Ctrl+C 全停），返回清掉的条数
    fn clear_queued_inputs(&mut self) -> usize {
        let n = self.queued_inputs.len();
        self.queued_inputs.clear();
        n
    }

    /// Selection 模式按键处理（P3：选择弹窗接管）：
    /// ↑↓ 循环移动 · Enter 确认 · Esc 取消 · 数字 1-9 直达并确认 · 其余键忽略。
    /// 弹窗意外缺失时回 Normal 防死锁。
    fn handle_key_selection(&mut self, key: KeyEvent) {
        if self.selection.is_none() {
            // 状态不一致（不应发生）：直接回 Normal，避免按键黑洞
            self.input_mode = InputMode::Normal;
            return;
        }
        match key.code {
            KeyCode::Up => {
                if let Some(popup) = self.selection.as_mut() {
                    popup.move_up();
                }
                self.preview_theme_selection();
            }
            KeyCode::Down => {
                if let Some(popup) = self.selection.as_mut() {
                    popup.move_down();
                }
                self.preview_theme_selection();
            }
            KeyCode::Enter => self.confirm_selection(),
            KeyCode::Esc => self.cancel_selection(),
            // 数字键 1-9 直达：越界忽略（不关弹窗不误触）；带修饰键（如 Ctrl+数字）不响应
            KeyCode::Char(c) if c.is_ascii_digit() && c != '0' && key.modifiers.is_empty() => {
                let idx = (c as u8 - b'1') as usize;
                let valid = self
                    .selection
                    .as_ref()
                    .map_or(false, |p| idx < p.len());
                if valid {
                    if let Some(popup) = self.selection.as_mut() {
                        popup.select_index(idx);
                    }
                    self.preview_theme_selection();
                    self.confirm_selection();
                }
            }
            _ => {} // 其余键忽略（不透传到 composer）
        }
    }

    /// P3 选择弹窗确认：把选中项作为 `/model use {name}` 发给 router，
    /// 关闭弹窗回 Normal、清空 composer（与正常提交一致）、推 system 提示。
    fn confirm_selection(&mut self) {
        let name = match self
            .selection
            .as_ref()
            .and_then(|popup| popup.selected_item())
        {
            Some(item) => item.label.clone(),
            None => {
                // 空列表防御：直接关闭
                self.selection = None;
                self.input_mode = InputMode::Normal;
                return;
            }
        };
        self.selection = None;
        self.input_mode = InputMode::Normal;

        // 主题选择：落盘并保留，不走 router
        if self.selection_kind == SelectionKind::Theme {
            self.selection_kind = SelectionKind::Provider;
            self.theme_before_popup = None;
            let outcome = theme::load_in(&name, &self.theme_dir);
            if let Some(warning) = outcome.warning {
                self.messages
                    .push(Message::system(format!("⚠ {warning}（主题未切换）")));
                return;
            }
            match self.apply_theme(outcome.theme, true) {
                Ok(()) => self
                    .messages
                    .push(Message::system(format!("🎨 已切换主题: {name}"))),
                Err(e) => self
                    .messages
                    .push(Message::system(format!("⚠ {e}"))),
            }
            return;
        }

        match &self.channel_inbound_tx {
            Some(tx) => {
                let _ = tx.send(InboundMessage::new(
                    "tui",
                    "local",
                    format!("/model use {name}"),
                ));
                // 与正常提交一致：清空输入与建议
                self.composer.set_text("");
                self.cmd_suggestions.clear();
                self.suggestion_idx = 0;
                self.messages.push(Message::system(format!(
                    " ◇ 已选择提供商: {name}（切换中…）"
                )));
            }
            None => {
                // 无发送通道（理论不可达：开弹窗前置校验过）；仅关闭弹窗
            }
        }
    }

    /// P3 选择弹窗取消（Esc）：仅关弹窗回 Normal，composer 原样保留。
    fn cancel_selection(&mut self) {
        // 主题弹窗：先回滚到打开前的主题（预览未落盘，配置无需回写）
        if self.selection_kind == SelectionKind::Theme {
            if let Some(previous) = self.theme_before_popup.take() {
                let _ = self.apply_theme(previous, false);
            }
        }
        self.selection_kind = SelectionKind::Provider;
        self.selection = None;
        self.input_mode = InputMode::Normal;
    }

    /// P4 完整会话记录弹窗按键：↑↓ 滚动，PageUp/Home 顶部，PageDown/End 底部。
    fn handle_key_transcript(&mut self, key: KeyEvent) {
        if self.transcript.is_none() {
            self.input_mode = InputMode::Normal;
            return;
        }
        match key.code {
            KeyCode::Up => {
                if let Some(popup) = self.transcript.as_mut() {
                    popup.scroll_up();
                }
            }
            KeyCode::Down => {
                if let Some(popup) = self.transcript.as_mut() {
                    popup.scroll_down();
                }
            }
            KeyCode::PageUp | KeyCode::Home => {
                if let Some(popup) = self.transcript.as_mut() {
                    popup.scroll_top();
                }
            }
            KeyCode::PageDown | KeyCode::End => {
                if let Some(popup) = self.transcript.as_mut() {
                    popup.scroll_bottom();
                }
            }
            KeyCode::Esc => self.close_transcript(),
            KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.close_transcript();
            }
            _ => {}
        }
    }

    /// 打开完整会话记录弹窗并持有当前消息快照。
    pub(super) fn open_transcript(&mut self) {
        let popup = TranscriptPopup::from_messages(&self.messages, &self.theme);
        self.transcript = Some(popup);
        self.input_mode = InputMode::Transcript;
    }

    /// 关闭完整会话记录弹窗。
    fn close_transcript(&mut self) {
        self.transcript = None;
        self.input_mode = InputMode::Normal;
    }

    /// Normal 模式按键处理（P2：单行 input → 多行 composer；历史浏览语义保持）
    fn handle_key_normal(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if key.modifiers == KeyModifiers::CONTROL => {
                self.archive_session();
                self.save_session();
                self.should_quit = true;
            }

            // 1.8：一轮进行中 Ctrl+C 取消本轮；空闲时不绑定（避免误退出/误插字符）
            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                if self.running {
                    if let Some(signal) = &self.cancel_signal {
                        signal.cancel();
                    }
                    self.cancelled_turn = true;
                    self.running = false;
                    self.response_start = None;
                    self.messages.retain(|m| {
                        !(m.role == Role::System && m.content.starts_with("⏳"))
                    });
                    // Ctrl+C = 全停：排队消息一并清空
                    let dropped = self.clear_queued_inputs();
                    let msg = if dropped > 0 {
                        format!("⏹ 已取消本轮（清空 {dropped} 条排队消息）")
                    } else {
                        "⏹ 已取消本轮".to_string()
                    };
                    self.messages.push(Message::system(&msg));
                }
            }

            // ---- Ctrl+T：完整会话记录弹窗（P4） ----
            KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_transcript();
            }

            // ---- Shift+Enter：换行（多行输入） ----
            // 不启用 kitty keyboard protocol（部分终端不支持且会改变全部按键编码）；
            // 拿不到 Shift+Enter 的终端统一用 Ctrl+J 换行。
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.composer.newline();
            }

            // ---- Enter：提交（取 composer 全文快照；保留路径不清空输入） ----
            // P3 命令面板确认：面板可见且输入为裸 '/' 或以空格结尾时，
            // Enter 只补全高亮命令、不提交（让用户继续补参数）
            KeyCode::Enter => {
                if self.palette_confirm_completes_only() {
                    return;
                }
                let text = self.composer.text();
                self.handle_submit(text);
            }

            // ---- Ctrl+J：换行（Shift+Enter 的兜底键位） ----
            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.composer.newline();
            }

            // ---- 退格：按字符删除（行首则与上一行合并） ----
            KeyCode::Backspace => {
                self.composer.backspace();
                // 退格时不触发自动补全，等用户输入下一字符
                self.cmd_suggestions.clear();
                self.just_autocompleted = false;
            }

            // ---- 删除：按字符删除（行尾则与下一行合并） ----
            KeyCode::Delete => {
                self.composer.delete();
            }

            // ---- ↑↓：命令建议选择 → composer 行间移动 → 输入历史 ----
            KeyCode::Up => {
                if !self.cmd_suggestions.is_empty() {
                    // 命令补全模式：向上选择
                    let len = self.cmd_suggestions.len();
                    self.suggestion_idx = (self.suggestion_idx + len - 1) % len;
                } else if self.composer.row() > 0 {
                    // 多行时先在行间移动光标
                    self.composer.up();
                } else {
                    // 光标在首行再按 ↑：浏览输入历史（上一条）
                    if !self.input_history.is_empty() {
                        if self.history_idx > 0 {
                            self.history_idx -= 1;
                        }
                        self.composer
                            .set_text(&self.input_history[self.history_idx]);
                    }
                }
            }
            KeyCode::Down => {
                if !self.cmd_suggestions.is_empty() {
                    // 命令补全模式：向下选择
                    let len = self.cmd_suggestions.len();
                    self.suggestion_idx = (self.suggestion_idx + 1) % len;
                } else if self.composer.row() + 1 < self.composer.line_count() {
                    // 多行时先在行间移动光标
                    self.composer.down();
                } else {
                    // 光标在末行再按 ↓：浏览输入历史（下一条；越界则清空输入）
                    if !self.input_history.is_empty()
                        && self.history_idx < self.input_history.len()
                    {
                        self.history_idx += 1;
                        if self.history_idx < self.input_history.len() {
                            self.composer
                                .set_text(&self.input_history[self.history_idx]);
                        } else {
                            self.composer.set_text("");
                        }
                    }
                }
            }
            // PageUp/Down：滚动对话
            KeyCode::PageUp => {
                self.scroll_offset += 10;
                self.user_scrolled = true;
            }
            KeyCode::PageDown => {
                self.scroll_offset = self.scroll_offset.saturating_sub(10);
                if self.scroll_offset == 0 {
                    self.user_scrolled = false;
                }
            }

            // ---- 光标移动（按字符，非字节） ----
            KeyCode::Left => self.composer.left(),
            KeyCode::Right => self.composer.right(),
            KeyCode::Home => self.composer.home(),
            KeyCode::End => self.composer.end(),

            // ---- 命令补全：Tab 补全 / 循环 ----
            KeyCode::Tab => {
                if self.cmd_suggestions.is_empty() {
                    return;
                }
                // 如果当前输入和选中的命令不完全匹配，直接补全
                let selected = self.cmd_suggestions[self.suggestion_idx];
                if self.composer.text() != selected {
                    self.composer.set_text(selected);
                    self.update_suggestions();
                    return;
                }
                // 已完全匹配，Tab 切换到下一条
                self.suggestion_idx = (self.suggestion_idx + 1) % self.cmd_suggestions.len();
                let next = self.cmd_suggestions[self.suggestion_idx];
                self.composer.set_text(next);
            }

            // ---- 字符输入（按字符插入） ----
            KeyCode::Char(ch) => {
                self.composer.insert_char(ch);
                self.update_suggestions();
            }

            _ => {}
        }
    }

    // ---- 命令补全 ----

    /// P3 命令面板「确认只补不交」：面板可见且输入为裸 '/' 或以空格结尾时，
    /// Enter 补全当前高亮命令并保持未提交状态（返回 true = 已处理，不走提交路径）。
    /// 其余情形返回 false，Enter 保持 P1 提交语义。
    fn palette_confirm_completes_only(&mut self) -> bool {
        if self.cmd_suggestions.is_empty() {
            return false;
        }
        let text = self.composer.text();
        // 裸 '/' + Enter → 补全高亮项；命令后空格 + Enter → 同样只补（用户正在补参数）
        if text == "/" || text.ends_with(' ') {
            let idx = self
                .suggestion_idx
                .min(self.cmd_suggestions.len().saturating_sub(1));
            let selected = self.cmd_suggestions[idx];
            self.composer.set_text(selected);
            self.update_suggestions();
            return true;
        }
        false
    }

    /// P3：构建提供商选择弹窗（/model use 无参数形态）。
    /// 现读 config（Config::load，router 每次切换后保存过，比 current_config 新鲜），
    /// 过滤规则与 router render_model_list 一致：api_key 非空 或 名为 ollama/lmstudio；
    /// 按名排序；当前 default_provider 的 hint 追加 " ★"。
    /// 配置加载失败或无可用 provider 返回 None（调用方降级走原转发路径）。
    fn build_provider_selection(&self) -> Option<SelectionPopup> {
        let cfg = Config::load(&self.config_path).ok()?;
        // 过滤 + 取名（HashMap 无序 → 排序保证稳定展示）
        let mut names: Vec<String> = cfg
            .providers
            .iter()
            .filter(|(name, p)| {
                !p.api_key.is_empty() || matches!(name.as_str(), "ollama" | "lmstudio")
            })
            .map(|(name, _)| name.clone())
            .collect();
        if names.is_empty() {
            return None;
        }
        names.sort();
        let items: Vec<SelectionItem> = names
            .iter()
            .map(|name| {
                let model = cfg
                    .providers
                    .get(name)
                    .and_then(|p| p.model.clone())
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| "-".to_string());
                let hint = if *name == cfg.agent.default_provider {
                    format!("{model} ★")
                } else {
                    model
                };
                SelectionItem {
                    label: name.clone(),
                    hint,
                }
            })
            .collect();
        Some(SelectionPopup::new("选择提供商", items))
    }

    /// 更新命令建议列表（唯一匹配时自动补全）
    pub(super) fn update_suggestions(&mut self) {
        // 取 composer 全文快照再 trim（局部 String，避免与下方 set_text 的借用冲突）
        let text = self.composer.text();
        // P3：命令面板只在 composer 单逻辑行时出现（多行输入是正文编辑，不弹面板）
        if self.composer.line_count() > 1 {
            self.cmd_suggestions.clear();
            self.suggestion_idx = 0;
            return;
        }
        let input = text.trim();
        if input.starts_with('/') && input.len() > 1 {
            let lower = input.to_lowercase();
            // 先按前缀匹配，再按 contains 匹配
            // P1：命令候选由统一注册表派生（单一事实来源）
            let names: Vec<&'static str> = command_registry::commands()
                .iter()
                .map(|e| e.name)
                .collect();
            let mut matches: Vec<&'static str> = names
                .iter()
                .copied()
                .filter(|c| c.starts_with(&lower))
                .collect();
            // 如果前缀匹配为空，尝试 contains 匹配（更灵活）
            if matches.is_empty() {
                // 去掉开头的 / 再匹配，方便用户直接输入关键词
                let search = lower.trim_start_matches('/');
                matches = names
                    .iter()
                    .copied()
                    .filter(|c| c.contains(&lower) || c.contains(search))
                    .collect();
            }
            if matches.len() == 1 && !self.just_autocompleted && input.len() < matches[0].len() {
                // 唯一匹配 + 未刚补全 + 输入比匹配短 → 自动补全
                // （set_text 光标落文本末尾，与旧 cursor_pos = 全文长度一致）
                self.composer.set_text(matches[0]);
                self.cmd_suggestions.clear();
                self.just_autocompleted = true;
                return;
            }
            // 动态匹配：仅显示匹配的命令，无匹配则不显示
            self.cmd_suggestions = matches;
            self.suggestion_idx = 0;
            self.just_autocompleted = false;
        } else if input == "/" {
            // P1：由统一注册表派生全部命令名
            self.cmd_suggestions = command_registry::commands()
                .iter()
                .map(|e| e.name)
                .collect();
            self.suggestion_idx = 0;
            self.just_autocompleted = false;
        } else {
            self.cmd_suggestions.clear();
            self.suggestion_idx = 0;
        }
    }
}
