//! TUI 渲染：主对话面板、标题栏、状态栏、底部快捷键栏与命令面板弹窗。
//!
//! 自 mod.rs 机械拆出，逻辑零改动。

use chrono::Local;

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{
        Block, BorderType, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation,
        ScrollbarState, Wrap,
    },
};

use super::command_registry::{self, CommandEntry, CommandSource};
use super::theme::Theme;
use super::types::Role;
use super::{App, PendingApproval};

impl App {
    // ---- 渲染 ----

    pub(super) fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        // D27：全屏画布。默认 bg=Reset 时不铺任何像素（与改造前一致）；
        // 浅色主题靠这一层让主区域真正变亮，而不是只改文字色。
        if self.theme.c.bg != Color::Reset {
            frame.render_widget(
                Block::default().style(Style::default().bg(self.theme.c.bg)),
                area,
            );
        }
        // composer 高度：软折行可视行数（限 1..8）+ 边框上下 2 行
        // 可用内宽 = 区域宽 - 左右边框 2 列
        let avail_width = area.width.saturating_sub(2);
        let composer_h = (self.composer.visual_height(avail_width).clamp(1, 8) + 2) as u16;
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(2),
                Constraint::Length(1),
                Constraint::Length(composer_h),
            ])
            .split(area);

        self.render_title_bar(frame, chunks[0]);
        self.render_main_panel(frame, chunks[1]);
        self.render_stats_bar(frame, chunks[2]);
        self.render_footer(frame, chunks[3]);
        // 命令面板弹窗（P3 Codex 风格，锚定输入栏上方；宽高由弹窗内部计算）
        if !self.cmd_suggestions.is_empty() {
            self.render_suggestion_popup(frame, chunks[4]);
        }
        self.render_input_bar(frame, chunks[4]);
        // P3：通用选择弹窗（/model use 等）最后渲染，Clear 清背景压在最上层
        if let Some(popup) = &self.selection {
            popup.render(frame, chunks[4], &self.theme);
        }
        // Approval Gate：工具审批弹窗（压在最上层）
        if let Some(pending) = &self.pending_approval {
            Self::render_approval_popup(frame, chunks[4], &self.theme, pending);
        }
        // P4：完整记录弹窗最后渲染，全屏覆盖
        if let Some(popup) = self.transcript.as_mut() {
            popup.render(frame, area, &self.theme);
        }
    }

    /// Approval Gate：在 composer 上方居中渲染工具审批弹窗
    ///
    /// 内容三行：工具 + 档位 · 操作摘要 · 键位提示。
    fn render_approval_popup(
        frame: &mut Frame,
        anchor: Rect,
        theme: &Theme,
        pending: &PendingApproval,
    ) {
        // M2：弹窗加宽 + 摘要按显示宽度自动换行（两行），让长命令能看全，
        // 而不是被压成一行 60 列截断。
        let width = anchor.width.min(100);
        if width < 20 || anchor.y < 5 {
            // 极端小窗口：放不下就不画（键盘仍可用：y/a/n 已绑定）
            return;
        }
        let height = 6u16; // 上边框 + 工具行 + 2 行摘要 + 键位行 + 下边框
        let x = anchor.x + anchor.width.saturating_sub(width) / 2;
        let y = anchor.y.saturating_sub(height);
        let area = Rect {
            x,
            y,
            width,
            height,
        };

        // 清背景，压在已有内容之上
        frame.render_widget(Clear, area);
        frame.render_widget(
            Block::default().style(Style::default().bg(theme.c.panel_bg)),
            area,
        );

        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.c.warning))
            .title(format!(" 工具审批 · {}档 ", pending.tier.label()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        // 摘要压平换行；换行交给 Paragraph::wrap（CJK 宽度由 ratatui 处理），
        // 超出两行的部分仍会被裁掉，但 100 列 × 2 行足以展示 240 字摘要的大半。
        let flat = pending.summary.replace(['\r', '\n'], " ");
        let lines = vec![
            Line::from(vec![
                Span::styled("工具 ", Style::default().fg(theme.c.dim)),
                Span::styled(
                    pending.tool.clone(),
                    Style::default()
                        .fg(theme.c.fg)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled("内容 ", Style::default().fg(theme.c.dim)),
                Span::styled(flat, Style::default().fg(theme.c.fg)),
            ]),
            Line::from(Span::styled(
                " y 允许一次 · a 本次会话始终允许（run_command 仅这一条命令）· n 拒绝 ",
                Style::default().fg(theme.c.dim),
            )),
        ];
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
    }

    /// P4 底部快捷键 + Context 余量提示。
    fn render_footer(&self, frame: &mut Frame, area: Rect) {
        // Router/session 模式下活跃 Context 在全局句柄；本地 fallback 仍读 self.context。
        let estimated_tokens = crate::core::with_global_context_read(|context| {
            context.estimated_tokens()
        })
        .or_else(|| {
            self.context
                .as_ref()
                .map(|context| context.estimated_tokens())
        })
        .unwrap_or(0);
        let window_tokens = self
            .current_config
            .as_ref()
            .map(|config| config.context.window_tokens)
            .unwrap_or(0);
        let context_text = if window_tokens > 0 {
            format!("{estimated_tokens} / {window_tokens} tokens")
        } else {
            format!("~{estimated_tokens} tokens")
        };
        let footer = Paragraph::new(Line::from(vec![
            Span::styled("/help 帮助", Style::default().fg(self.theme.c.dim)),
            Span::raw(" · "),
            Span::styled("Ctrl+T 记录", Style::default().fg(self.theme.c.dim)),
            Span::raw(" · "),
            Span::styled("Shift+Enter 换行", Style::default().fg(self.theme.c.dim)),
            Span::raw(" · "),
            Span::styled(
                format!("折叠预算 {context_text}"),
                Style::default().fg(self.theme.c.dim),
            ),
        ]))
        .style(Style::default().bg(self.theme.c.panel_bg));
        frame.render_widget(footer, area);
    }

    fn render_title_bar(&self, frame: &mut Frame, area: Rect) {
        let now = Local::now().format("%H:%M:%S");
        // 如果 OMNIRoute 路由到了与配置不同的后端模型，显示出来
        let model_display =
            if !self.stats.routed_model.is_empty() && self.stats.routed_model != self.stats.model {
                format!("{} → {}", self.stats.model, self.stats.routed_model)
            } else {
                self.stats.model.clone()
            };
        let latency_display = if self.stats.last_latency_ms > 0 {
            format!(" · {}ms", self.stats.last_latency_ms)
        } else {
            String::new()
        };
        let title = format!(
            " RHermes v{} · {} · 部署:{} · 模型:{}{} ",
            env!("CARGO_PKG_VERSION"),
            now,
            self.stats.mode,
            model_display,
            latency_display,
        );

        let bar = Paragraph::new(Text::from(Line::from(Span::styled(
            &title,
            Style::default()
                .fg(self.theme.c.accent)
                .add_modifier(Modifier::BOLD),
        ))))
        .style(
            Style::default()
                .bg(self.theme.c.surface_bg)
                .fg(self.theme.c.surface_fg),
        );
        frame.render_widget(bar, area);
    }

    fn render_main_panel(&mut self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(self.theme.c.border));

        let inner = block.inner(area);
        frame.render_widget(block, area);

        // ---- 计算每条消息的视觉高度（宽度感知 + 渲染缓存） ----
        struct MsgBlock {
            role: Role,
            prefix_style: (Color, Modifier),
            content: String,
            content_rows: usize,
            /// 是否为流式块（渲染走纯文本快路径）
            streaming: bool,
            /// 是否为思考流预览块（P1：💭 前缀 + DIM 暗色展示）
            thinking: bool,
        }

        // 内容宽度：内容渲染在 chunks[1]，占满 inner 宽度（前缀是独立一行，不缩进内容）。
        // 预留最右 1 列给滚动条，避免滚动条压住正文最后一列。
        // 注意：这里的宽度必须与下方实际渲染的 Paragraph 宽度一致，否则折行数会算错、
        // 滚动位置随之漂移。
        let content_width = inner.width.saturating_sub(1).max(1);

        let mut blocks: Vec<MsgBlock> = Vec::new();

        for msg in &self.messages {
            let (color, modifier) = match msg.role {
                Role::User => (self.theme.c.user, Modifier::BOLD),
                Role::Assistant => (self.theme.c.assistant, Modifier::BOLD),
                Role::System => (self.theme.c.system, Modifier::DIM),
            };
            // 已完成的消息走完整 Markdown 解析，行数按真实折行测量
            let content_rows = self
                .render_cache
                .get(&msg.content, content_width, false, &self.theme, self.theme_gen)
                .rows;
            blocks.push(MsgBlock {
                role: msg.role.clone(),
                prefix_style: (color, modifier),
                content: msg.content.clone(),
                content_rows,
                streaming: false,
                thinking: false,
            });
        }

        // 思考流尾部预览（P1 修复 Thinking 空 bug 的展示侧）：流式期间在回复块
        // 上方展示最近 ≤3 行思考（DIM 暗色、💭 前缀；show_thinking=false 时不显示）
        if self.running && self.show_thinking && !self.thinking_buffer.is_empty() {
            if let Some(tail) = Self::thinking_tail(&self.thinking_buffer, 3) {
                let think_rows = self
                    .render_cache
                    .get(&tail, content_width, true, &self.theme, self.theme_gen)
                    .rows;
                blocks.push(MsgBlock {
                    role: Role::System,
                    prefix_style: (self.theme.c.dim, Modifier::DIM),
                    content: tail,
                    content_rows: think_rows,
                    streaming: true,
                    thinking: true,
                });
            }
        }

        // 流式缓冲：流式期间走纯文本快路径（避免每个 chunk 都重新跑 syntect）
        if self.running && !self.streaming_buffer.is_empty() {
            let stream_rows = self
                .render_cache
                .get(
                    &self.streaming_buffer,
                    content_width,
                    true,
                    &self.theme,
                    self.theme_gen,
                )
                .rows;
            blocks.push(MsgBlock {
                role: Role::Assistant,
                prefix_style: (self.theme.c.assistant, Modifier::BOLD),
                content: self.streaming_buffer.clone(),
                content_rows: stream_rows + 1, // +1 for cursor
                streaming: true,
                thinking: false,
            });
        }

        // ---- 计算总高度，确定滚动偏移 ----
        let visible_height = inner.height.max(3) as usize;
        // 每条 = prefix(1) + content_rows + 空行分隔(1)
        let heights: Vec<usize> = blocks.iter().map(|b| 1 + b.content_rows + 1).collect();
        let total_rows: usize = heights.iter().sum();

        // 滚动偏移：scroll_offset = 距底部行数（0 = 贴底显示最新，底部锚定）。
        // 把 clamp 后的值写回 scroll_offset，否则 PageUp 连按会让内部偏移无限增大，
        // 表现为「先滚不动、再突然跳回」，指示器数字也会与实际不符。
        // P4 修复：原实现的窗口计算实际是顶部锚定——scroll=0 显示最旧消息，
        // 与滚轮/PageUp/Done 粘底的底部锚定语义相反（用户反馈"滚动的方向反了"）。
        let scroll = if total_rows > visible_height {
            self.scroll_offset
                .min(total_rows.saturating_sub(visible_height))
        } else {
            0
        };
        self.scroll_offset = scroll;

        // ---- 底部锚定视口：窗口 = [total - visible - scroll, total - scroll) ----
        // 从最旧端跳过 skip_from_top 行；scroll=0 → 跳过 (total-visible) → 显示最新
        let skip_from_top = total_rows.saturating_sub(visible_height + scroll);
        let (first_visible, first_skip) = visible_window(&heights, skip_from_top);
        let visible_blocks: Vec<&MsgBlock> = blocks.iter().skip(first_visible).collect();

        // ---- 逐块渲染到 inner ----
        let mut y_pos = 0u16;

        for (bi, b) in visible_blocks.iter().enumerate() {
            let h = 1u16 + b.content_rows as u16 + 1u16;
            // P4：首块被窗口上边界裁掉顶部 first_skip 行（视觉高度 h - first_skip）；
            // 其余块从上一块末尾完整渲染
            let head_skip = if bi == 0 { first_skip } else { 0 };
            let vis_h = h.saturating_sub(head_skip);
            if y_pos >= visible_height as u16 {
                break;
            }
            let block_end = (y_pos + vis_h).min(visible_height as u16);
            if block_end <= y_pos {
                y_pos += vis_h;
                continue;
            }

            let block_rect = Rect {
                x: inner.x,
                y: inner.y + y_pos,
                width: inner.width,
                height: block_end - y_pos,
            };
            // 子布局：prefix(1) + content(n) + separator(1)
            let content_rows = b.content_rows as u16;
            let chunks = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(content_rows),
                Constraint::Length(1),
            ])
            .split(block_rect);

            // 裁剪首块：prefix 行已被滚出视口，内容从第 (first_skip-1) 行开始
            let is_cropped_head = head_skip > 0;
            let content_rect = if is_cropped_head {
                Rect {
                    x: inner.x,
                    y: block_rect.y,
                    width: content_width,
                    height: block_rect.height,
                }
            } else {
                // 内容区右移出 1 列给滚动条，宽度与 content_width 保持一致
                Rect {
                    x: chunks[1].x,
                    y: chunks[1].y,
                    width: content_width,
                    height: chunks[1].height,
                }
            };

            // 前缀行（思考流预览块用 💭 思考 标识）——裁剪首块不渲染 prefix
            if !is_cropped_head {
                let prefix = if b.thinking {
                    " 💭 思考"
                } else {
                    match b.role {
                        Role::User => " ▶ 你",
                        Role::Assistant => " ◇ RHermes",
                        Role::System => " ● 系统",
                    }
                };
                frame.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::styled(
                            prefix,
                            Style::default()
                                .fg(b.prefix_style.0)
                                .add_modifier(b.prefix_style.1),
                        ),
                        Span::raw(" │ "),
                    ])),
                    chunks[0],
                );
            }

            // 内容（已渲染的行，来自缓存，避免每帧重解析）；
            // 裁剪首块用 Paragraph.scroll 跳过被滚出的行
            if !b.content.is_empty() {
                let md_lines = self
                    .render_cache
                    .get(&b.content, content_width, b.streaming, &self.theme, self.theme_gen)
                    .lines
                    .clone();
                let mut paragraph = Paragraph::new(Text::from(md_lines))
                    .style(if b.thinking {
                        // 思考流预览：DIM 弱化色，与正文区分
                        Style::default()
                            .fg(self.theme.c.thinking_fg)
                            .add_modifier(Modifier::DIM)
                    } else {
                        Style::default().fg(self.theme.c.fg)
                    })
                    .wrap(Wrap { trim: false });
                if is_cropped_head {
                    paragraph = paragraph.scroll((head_skip - 1, 0));
                }
                frame.render_widget(paragraph, content_rect);
            }

            // 流式缓冲末尾光标（裁剪首块不是流式末块的场景，跳过）
            if bi == visible_blocks.len() - 1
                && !is_cropped_head
                && self.running
                && !self.streaming_buffer.is_empty()
            {
                let cy = chunks[1].y + chunks[1].height - 1;
                if cy >= block_rect.y && cy < block_rect.y + block_rect.height {
                    frame.render_widget(
                        Paragraph::new(Line::from(Span::styled(
                            "▊",
                            Style::default()
                                .fg(self.theme.c.accent)
                                .add_modifier(Modifier::SLOW_BLINK),
                        ))),
                        Rect {
                            x: chunks[1].x,
                            y: cy,
                            width: chunks[1].width,
                            height: 1,
                        },
                    );
                }
            }

            y_pos += vis_h;
        }

        // 滚动条：贴在右侧边框内沿，位置/长度精确反映当前视口
        if total_rows > visible_height {
            let max_scroll = total_rows.saturating_sub(visible_height);
            // P4：底部锚定语义——scroll=0（贴底/最新）滑块应在最底端，
            // scroll=max（顶/最旧）滑块在最顶端，故 position = max_scroll - scroll
            let mut sb_state = ScrollbarState::new(max_scroll + 1)
                .position(max_scroll - scroll)
                .viewport_content_length(visible_height);
            let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .style(Style::default().fg(self.theme.c.dim))
                .begin_symbol(Some("↑"))
                .end_symbol(Some("↓"))
                .track_symbol(Some("│"))
                .thumb_symbol("▐");
            frame.render_stateful_widget(scrollbar, inner, &mut sb_state);
        }
    }

    fn render_stats_bar(&self, frame: &mut Frame, area: Rect) {
        let s = &self.stats;

        // 成本颜色
        let cost_color = if s.round_cost_cny >= 1.44 {
            self.theme.c.error
        } else if s.round_cost_cny >= 0.36 {
            self.theme.c.warning
        } else {
            self.theme.c.success
        };

        // 缓存命中率颜色
        let cache_color = if s.cache_hit_rate >= 90.0 {
            self.theme.c.success
        } else if s.cache_hit_rate >= 50.0 {
            self.theme.c.warning
        } else {
            self.theme.c.error
        };

        // 响应状态（P4a：运行中显示活计时——每帧刷新，此前只有完成后才更新，
        // 长等待期间状态栏像卡死；完成后回显上次耗时）
        let timer_secs = if self.running {
            self.response_start
                .map(|s| s.elapsed().as_secs())
                .unwrap_or(self.last_response_secs)
        } else {
            self.last_response_secs
        };
        let timer_text = if timer_secs >= 60 {
            format!("{}m {:02}s", timer_secs / 60, timer_secs % 60)
        } else {
            format!("{timer_secs}s")
        };
        let status_icon = if self.running && !self.streaming_buffer.is_empty() {
            "⏳"
        } else if self.running {
            "🔧"
        } else {
            "💬"
        };

        let mut parts = vec![
            // 响应时间 & 状态（最前面）
            Span::styled(
                format!(" ⏱ {timer_text} "),
                Style::default()
                    .fg(self.theme.c.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                status_icon,
                Style::default().fg(if self.running {
                    self.theme.c.warning
                } else {
                    self.theme.c.success
                }),
            ),
            Span::raw(" │ "),
            // 本轮成本
            Span::styled(
                format!("⚡ 估算 ¥{:.4} ", s.round_cost_cny),
                Style::default().fg(cost_color).add_modifier(Modifier::BOLD),
            ),
            Span::raw("│ "),
            // 累计
            Span::styled(
                format!(" 📊 估算 ¥{:.4} ", s.total_cost_cny),
                Style::default().fg(self.theme.c.warning),
            ),
            Span::raw(" │ "),
            // Token 用量
            Span::styled(
                format!("📝 {}→{} ", s.input_tokens, s.output_tokens),
                Style::default().fg(self.theme.c.accent),
            ),
            Span::raw(" │ "),
            // 缓存命中
            Span::styled(
                format!(
                    "🔄 {:.1}% h={} m={} ",
                    s.cache_hit_rate, s.cache_hit_tokens, s.cache_miss_tokens
                ),
                Style::default().fg(cache_color),
            ),
            Span::raw(" │ "),
            // 余额
            {
                if s.balance_cny > 0.0 {
                    Span::styled(
                        format!(" 💰 ¥{:.2} ", s.balance_cny),
                        Style::default()
                            .fg(self.theme.c.success)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    Span::styled(" 💰 --- ", Style::default().fg(self.theme.c.dim))
                }
            },
        ];
        if let Some(t) = &self.learn_topic {
            parts.push(Span::styled(
                format!(" 📚 {t} "),
                Style::default()
                    .fg(self.theme.c.success)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        let bar = Paragraph::new(Line::from(parts))
            .style(
                Style::default()
                    .bg(self.theme.c.panel_bg)
                    .fg(self.theme.c.fg),
            );
        frame.render_widget(bar, area);
    }

    /// 命令面板弹窗（P3 Codex 风格，锚定输入栏上方）
    ///
    /// - 每行 `› /命令名  描述`：名称 Cyan、描述 DarkGray；
    ///   选中行反显（Cyan 粗体 + DarkGray 底，描述降 Gray 保可读）
    /// - Router 命令描述前加 "→ " 前缀标示转发
    /// - 宽 = min(终端宽-2, 64)，高 = min(条数, 8)+2（超 8 条内部滚动，▲/▼ 指示）
    /// - `area` 为输入栏（composer）矩形，弹窗挂在其正上方；composer 焦点共存
    fn render_suggestion_popup(&self, frame: &mut Frame, area: Rect) {
        if self.cmd_suggestions.is_empty() {
            return;
        }
        // 数据：由 cmd_suggestions 查注册表取完整条目（保持 update_suggestions 的精确优先序）
        let entries: Vec<&CommandEntry> = self
            .cmd_suggestions
            .iter()
            .filter_map(|name| command_registry::commands().iter().find(|e| e.name == *name))
            .collect();
        if entries.is_empty() {
            return;
        }
        let idx = self.suggestion_idx.min(entries.len() - 1);

        // 面积：宽 min(终端宽-2, 64)，高 min(条数, 8)+2，锚在输入区上方
        let width = area.width.saturating_sub(2).min(64);
        let visible = entries.len().min(8);
        let height = visible as u16 + 2;
        let popup_area = Rect {
            x: area.x,
            y: area.y.saturating_sub(height),
            width,
            height,
        };

        // 滚动窗口：保证选中行始终可见
        let top = if idx >= visible {
            idx + 1 - visible
        } else {
            0
        };

        let mut lines = Vec::new();
        for (row, entry) in entries.iter().enumerate().skip(top).take(visible) {
            let selected = row == idx;
            // Router 命令描述加 "→ " 前缀标示转发
            let desc = if entry.source == CommandSource::Router {
                format!("→ {}", entry.description)
            } else {
                entry.description.to_string()
            };
            // 选中行反显：selection_fg 粗体 + selection_bg（描述降 muted 保可读）
            let name_style = if selected {
                Style::default()
                    .fg(self.theme.c.selection_fg)
                    .bg(self.theme.c.selection_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(self.theme.c.accent)
            };
            let desc_style = if selected {
                Style::default()
                    .fg(self.theme.c.muted)
                    .bg(self.theme.c.selection_bg)
            } else {
                Style::default().fg(self.theme.c.dim)
            };
            lines.push(Line::from(vec![
                Span::styled(format!("› {}", entry.name), name_style),
                Span::styled(format!("  {desc}"), desc_style),
            ]));
        }

        // 边框 + 标题（右侧对齐挂滚动指示：▲ 上方还有 / ▼ 下方还有）
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(self.theme.c.border))
            .title(" 命令 ");
        if top > 0 || top + visible < entries.len() {
            let mut indicator = String::new();
            if top > 0 {
                indicator.push('▲');
            }
            if top + visible < entries.len() {
                indicator.push('▼');
            }
            block = block.title(Line::from(indicator).right_aligned());
        }

        let bar = Paragraph::new(Text::from(lines))
            .block(block)
            .style(Style::default().bg(self.theme.c.panel_bg));
        // 先清背景再画弹窗：否则空闲单元格会透出底层状态栏/输入栏的文字（issue #3 透字）
        frame.render_widget(Clear, popup_area);
        frame.render_widget(bar, popup_area);
    }
}

/// 计算底部锚定视口下第一个可见块的下标，以及该块顶部应裁掉的行数。
///
/// `heights` 是每个消息块的视觉高度，`skip_from_top` 是从最旧端要跳过的行数。
/// 只有尚未选中任何可见块时才允许整块跳过；一旦某块进入视口，就锁定首块
/// 顶部裁剪量 `first_skip`，其后所有块无条件可见（由渲染循环按视口高度截断）。
///
/// issue #4：原实现在首块入列后仍保留 `skip_remain`，后续高度 ≤ 残留值的
/// 短消息会被整块跳过而静默消失，同时 `first_skip` 也被扣小导致顶部回弹。
pub(super) fn visible_window(heights: &[usize], skip_from_top: usize) -> (usize, u16) {
    let mut skip_remain = skip_from_top;
    for (i, h) in heights.iter().enumerate() {
        if skip_remain >= *h {
            skip_remain -= *h;
            continue;
        }
        return (i, skip_remain as u16);
    }
    // 全部块都被跳完（极端：总高度不足视口等）：从末尾起，无首块裁剪
    (heights.len(), 0)
}
