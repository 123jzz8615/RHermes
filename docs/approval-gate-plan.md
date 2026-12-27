# 审批分级（Approval Gate）落地方案

日期：2026-12-27
状态：**阶段一 + 阶段二已实施**（2026-12-27）— 本文档的下方设计稿保留为评审原貌，
实现与设计的偏差见文末「§8 实现记录」
基线：本 worktree `3821b40`

---

## 1. 现状（为什么做）

当前 RHermes 对工具调用的"安全"只有两层，且都**不与用户交互**：

| 机制 | 位置 | 行为 |
|---|---|---|
| 命令黑名单 + shell 元字符 + 受保护文件 | `src/tools/builtin.rs:222` `check_command_security` | 直接 `Err`，模型看到报错 |
| 命令白名单 + `command_require_confirm` | 同上 `241-255` | 不在白名单且 require_confirm=true → 直接 `Err("请联系管理员添加白名单")`，**没有审批机会** |

而 ACP 模式**已经有一套**交互审批闸门 `PermissionGate`（`src/acp/proxy.rs:32`，allow_once / allow_always / reject_once），但它绑死在 ACP 协议连接上，TUI 和微信/企微/QQ/Telegram 渠道用不到。

覆盖情况：

| 入口 | 是否过审批 | 说明 |
|---|---|---|
| TUI | ❌ 只有硬拦截 | 非白名单命令直接被拒，无法"这次就让我跑一下" |
| Gateway 渠道（微信/企微/QQ/Telegram） | ❌ 只有硬拦截 | 同上 |
| ACP | ✅ `PermissionGate` | 写文件 + 执行命令都问过编辑器客户端 |

此外所有**写类**工具（`write_file` / `write_excel` / `write_docx` / `write_pptx`）和**联网**工具（`web_search` / `web_fetch`）完全不在任何审批范围内 —— TUI 里模型直接写盘。

工具执行只有一个统一出口：`ToolDispatcher::execute_tool_call`（`src/tools/dispatcher.rs:161`），串行与并行（`JoinSet` 派生时已复制会话作用域）都经过它。这是加闸门的天然位置，一处覆盖全部入口。

---

## 2. 目标 / 非目标

**目标**

1. 工具按风险分 4 档（只读 / 写 / 执行 / 联网），外部工具（`mcp__*`、Wasm 插件）默认按执行档。
2. 每个来源（tui / acp / 各渠道）有独立策略：`ask`（询问）/ `auto`（放行）/ `deny`（拒绝）/ `legacy`（维持现状）。
3. TUI 有可交互的审批弹窗：允许一次 / 本次会话始终允许 / 拒绝；超时、取消、审批通道断开一律按拒绝处理。
4. 非交互来源（渠道）默认拒绝危险档，白名单放行。
5. 不改默认行为：默认 `legacy`，现有用户升级后零变化；显式配置 `[approval]` 才启用。

**非目标**

- 不替换 ACP 的 `PermissionGate`（第一阶段原样保留，见 §4 阶段三）。
- 不改变 `check_command_security` 的黑名单 / shell 元字符 / 受保护文件拦截 —— **硬拦截永远在闸门之前，不可被审批绕过**。
- 不做「渠道里回复 y 批准一次」的交互（v1 渠道只 deny，留作后续）。

---

## 3. 设计

### 3.1 风险分级

新模块 `src/tools/approval.rs`：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskTier { ReadOnly, Write, Exec, Network }

/// 工具 → 风险档。未知名字（mcp__* / wasm 插件）一律按 Exec 处理。
pub fn risk_tier(tool: &str) -> RiskTier {
    match tool {
        // 只读本地
        "read_file" | "search_content" | "glob" | "get_current_time"
        | "read_pdf" | "read_excel" | "read_docx" | "read_pptx"
        | "parse_document" | "screenshot_document" | "check_document_complexity"
        | "skill_list" | "skill_search"
        | "kb_list" | "kb_stats" | "kb_graph" | "kb_quiz" | "kb_learn"
        | "bcp_status" | "bcp_search_context" => RiskTier::ReadOnly,

        // 写本地 / 改自身状态
        "write_file" | "write_excel" | "write_docx" | "write_pptx"
        | "memory" | "skill_create" | "skill_patch" | "skill_manage"
        | "kb_create" | "kb_append" | "kb_reset"
        | "bcp_compress" | "bcp_decompress" => RiskTier::Write,

        // 联网
        "web_search" | "web_fetch" => RiskTier::Network,

        // 执行 / 委派
        "run_command" | "run_skill" | "delegate_task" => RiskTier::Exec,

        // mcp__<server>__<name>、Wasm 插件工具：外部代码，保守按 Exec
        _ => RiskTier::Exec,
    }
}
```

> 分级表用单测锁死：遍历 `builtin_registry()` 里每个工具名断言 `risk_tier` 有明确分支（不落入 `_` 兜底）。新增内置工具时测试会提醒补分级。

### 3.2 策略：决策模型

```rust
// 纯函数，无 IO —— 单测全矩阵覆盖
pub fn decide(tier: RiskTier, cfg: &ApprovalConfig, origin: &str) -> Decision {
    if tier == RiskTier::ReadOnly { return Decision::Allow; }  // 只读不问
    match cfg.mode_for(origin) {
        Mode::Legacy => Decision::GateInactive, // 不出闸门，走旧路径
        Mode::Auto   => Decision::Allow,
        Mode::Deny   => Decision::Deny,
        Mode::Ask    => Decision::Ask,
    }
}

pub enum Decision { Allow, Ask, Deny, GateInactive }
pub enum ApprovalDecision { AllowOnce, AllowAlways, Deny }
```

配置（`src/core/config.rs` 新增 `ApprovalConfig`，挂到 `Config`）：

```toml
[approval]
# 未列出来源的缺省策略：ask | auto | deny | legacy
mode = "legacy"
# 不询问直接放行的工具（即使属于危险档），如 ["run_command"]
allow_tools = []
# 询问超时（秒），超时按拒绝处理；0 = 不超时
timeout_secs = 120

# 按来源覆盖：tui / acp / telegram / wechat / wecom / qq（来源 = session key 的前缀）
[approval.origins]
tui = "ask"
acp = "legacy"        # 继续走 ACP 协议自己的 PermissionGate
telegram = "deny"
wechat = "deny"
wecom = "deny"
qq = "deny"
```

语义：

| mode | Write / Exec / Network 档 |
|---|---|
| `ask` | 交给 `Approver` 询问（TUI 弹窗）；超时 / 取消 / 审批通道断开 → 拒绝 |
| `auto` | 直接放行（yolo） |
| `deny` | 直接拒绝，错误文本回给模型：「⛔ 该操作需要人工审批，当前渠道默认拒绝…」 |
| `legacy` | 闸门不生效，行为与现在完全一致（**默认值**） |

`run_command` 在闸门之前仍先过 `check_command_security`（硬拦截）；白名单命中视为 Allowed（不询问）。即白名单判断在闸门内先于 `mode`：

```rust
// run_command 特判：命中 command_allowed_prefixes → 直接 Allow
if tool == "run_command" && command_in_whitelist(cmd) { return Decision::Allow; }
```

> 注意：`check_command_security` 里**现有的**白名单分支（`builtin.rs:241-255`）在闸门启用时不能先触发，否则永远到不了询问。
> 做法：把该分支从 `check_command_security` 拆成 `command_whitelist_verdict()` 供闸门调用；`legacy` 路径仍维持原逻辑（现有单测 `test_check_command_security_shared_by_acp_proxy` 不变）。
> 副作用：ACP 走 `legacy`，不受影响。

### 3.3 Approver trait

```rust
pub struct ApprovalRequest {
    pub tool: String,
    pub tier: RiskTier,
    /// 给用户看的一行摘要：write_file → 路径；run_command → 命令原文；
    /// web_fetch → URL；其余 → 参数 JSON 截 120 字符
    pub summary: String,
}

#[async_trait::async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, req: ApprovalRequest) -> ApprovalDecision;
}
```

实现：

| 实现 | 用在 | 行为 |
|---|---|---|
| `PolicyApprover` | 所有渠道来源 | 纯配置：调 `decide`；`Deny`/`Allow` 立即返回，`Ask` 但无交互能力 → Deny |
| `TuiApprover` | `tui` 来源 | 发 `ApiEvent::ApprovalRequest{..}` → 等 `oneshot` 回包（带超时）；内部持 `tokio::sync::Mutex<()>` 串行化询问 + `Mutex<HashSet<String>>` 记 `allow_always`（工具名级，会话级） |
| `AcpApprover`（阶段三） | `acp` 来源 | 包现有 `PermissionGate` |

会话级 `allow_always` 集合：和 `PermissionGate` 一致，按工具名记（`run_command` 放行就是本会话所有命令放行 —— 待拍板，见 §7）。

### 3.4 闸门位置：dispatcher 唯一出口

`src/tools/dispatcher.rs`：

- `ToolDispatcher` 增加字段 `approval: ApprovalConfig`（`ToolDispatcher::new(registry).with_approval(cfg.approval.clone())`）。
- `execute_tool_call(registry, call)` 改为 `execute_tool_call(registry, call, &approval)`：

```rust
async fn execute_tool_call(registry: &ToolRegistry, call: ToolCall, cfg: &ApprovalConfig) -> ToolResult {
    let tool_name = call.name.clone();
    let tier = risk_tier(&tool_name);

    // 来源与 approver 从任务局部作用域取（并行子任务已复制作用域）
    let Some(scope) = crate::core::current_scope() else { /* 无作用域：保持旧行为 */ };
    match decide(tier, cfg, &scope.origin) {
        Decision::Allow | Decision::GateInactive => {}
        Decision::Deny => return ToolResult::error(call.id, tool_name, "⛔ 该操作需要人工审批…"),
        Decision::Ask => {
            let Some(approver) = scope.approver.clone() else {
                return ToolResult::error(call.id, tool_name, "⛔ 无审批通道，默认拒绝…");
            };
            match approver.approve(build_request(&tool_name, tier, &call.arguments)).await {
                ApprovalDecision::AllowOnce | ApprovalDecision::AllowAlways => {}
                ApprovalDecision::Deny => return ToolResult::error(call.id, tool_name, "用户拒绝了此操作；请换一种方式或先与用户确认意图"),
            }
        }
    }
    // 之后才真正 tool.execute(...)
}
```

要点：

- **ReadOnly 档不经过 approver**，因此并行批次里的只读工具不受影响；需要询问的并行工具（如 `web_fetch` 若标记 parallel_safe）由 `TuiApprover` 内部的异步锁排队，一次只弹一个。
- 取消（Ctrl+C）时 session 丢弃 dispatch future → 未完成的 `oneshot` Sender 被 drop → 超时前即得到 Deny。无需额外处理。
- `delegate_task` 子代理经会话作用域继承同一个 approver（D26 P2 已保证作用域随 `JoinSet` 子任务复制），子代理内的 `run_command` 同样要过闸门。

### 3.5 来源与接线

`SessionScope`（`src/core/session_scope.rs:24`）加两个字段：

```rust
pub struct SessionScope {
    pub workspace: String,
    pub context: Arc<Mutex<Context>>,
    /// 来源通道名（"tui" / "telegram" / "wechat" …）—— 取自 session_id 前缀
    pub origin: String,
    /// 审批器（None = 无审批通道）
    pub approver: Option<Arc<dyn Approver>>,
}
```

- `AgentSession::session_scope()`（`src/agent/session.rs:302`）填 `origin` 与 `approver`。`AgentSession` 新增字段 `approver: Option<Arc<dyn Approver>>`，构造后由 router 注入（`with_approver(Arc<dyn Approver>)`，与 `attach_cancel` 同风格）。
- `SessionRouter`（`src/agent/router.rs`）创建会话时（`378` 行附近）按 `inbound.channel` 构造：
  - `"tui"` → 若 `tui_event_tx` 已就绪则 `TuiApprover::new(tx)`，否则 `PolicyApprover`
  - 其余 → `PolicyApprover::new(cfg.approval.clone())`
- `ToolDispatcher` 的 `with_approval(cfg)` 在三处构造点接上：`src/lib.rs:569`、`src/gateway/mod.rs:276`、`src/acp/mod.rs:339`（ACP 保持 legacy 可传默认值）。
- `gateway` 一个 dispatcher 被所有渠道共享 —— 因为策略看的是任务作用域里的 `origin`，不是 dispatcher 自身，所以没问题。

### 3.6 TUI 交互

- `src/api/mod.rs` 的 `ApiEvent` 新增（`ApiEvent` 不是 `Clone`，`oneshot::Sender` 可放）：

```rust
ApprovalRequest {
    tool: String,
    tier: RiskTier,
    summary: String,
    respond: tokio::sync::oneshot::Sender<ApprovalDecision>,
},
```

- `App` 新增 `pending_approval: Option<PendingApproval>`（`tool / tier / summary / respond`）。
- `handle_api_events`（`src/tui/mod.rs:926`）收到 `ApprovalRequest` → 存入 `pending_approval`，同时 `running = true`。
- `handle_key`（`2275`）最前面加分支：`pending_approval.is_some()` → 走 `handle_key_approval`：
  - `y` / `Enter` → `AllowOnce`
  - `a` → `AllowAlways`（回包后由 approver 记录，下次不再弹）
  - `n` / `Esc` → `Deny`
  - 其它键忽略
- 渲染：在输入框上方复用主题 token 画一个三行弹窗（工具名 + 档位 + 摘要 + 提示）。**不**复用 `SelectionPopup`（它是 `select_index` 异步 UI，不回传 oneshot）。
- 超时由 approver 侧 `tokio::time::timeout(cfg.timeout_secs)` 负责，超时后 TUI 若还挂着弹窗，可由下一次 `handle_api_events` 的 `Status` 事件清掉 —— 或直接 `pending_approval = None`（收到回包失败即清）。

### 3.7 审计

- 每次拒绝/放行 `tracing::info!` 一行（`approval: tool=run_command tier=Exec origin=tui decision=deny`）。
- v1 不落独立审计文件（tracing 已带文件日志）。

---

## 4. 分阶段实施

### 阶段一：核心 + 策略（可单独合并，TUI 无感）

| # | 文件 | 改动 |
|---|---|---|
| 1 | `src/tools/approval.rs`（新，~250 行含测试） | `RiskTier` / `Mode` / `Decision` / `ApprovalDecision` / `ApprovalRequest` / `Approver` trait / `risk_tier` / `decide` / 单测 |
| 2 | `src/tools/mod.rs` | `pub mod approval;` |
| 3 | `src/core/config.rs` | `ApprovalConfig` + `Config.approval`（`#[serde(default)]`）+ 默认值 + `config.example.toml` 模板段 |
| 4 | `src/core/session_scope.rs` | `SessionScope` 加 `origin` / `approver` |
| 5 | `src/agent/session.rs` | `AgentSession` 加 `approver` 字段 + `with_approver()`；`session_scope()` 填两字段 |
| 6 | `src/tools/dispatcher.rs` | `with_approval(cfg)`；`execute_tool_call` 前插闸门 |
| 7 | `src/agent/router.rs` | 创建会话时按渠道构造 `PolicyApprover` / `TuiApprover` 并注入 |
| 8 | `src/lib.rs` / `src/gateway/mod.rs` / `src/acp/mod.rs` | dispatcher 构造点传 `approval` 配置 |

### 阶段二：TUI 交互

| # | 文件 | 改动 |
|---|---|---|
| 9 | `src/api/mod.rs` | `ApiEvent::ApprovalRequest` |
| 10 | `src/tui/mod.rs` | `pending_approval` 状态 + `handle_key_approval` + 弹窗绘制 |
| 11 | `src/agent/event_sink.rs` | 无需改（TuiSink 已有 `event_tx`，`TuiApprover` 直接用同一个 tx） |

### 阶段三（可选）：ACP 收编

12. `AcpApprover` 包 `PermissionGate`，让 `GatedTool` 退役 —— 不在本轮范围。

---

## 5. 测试计划

**新增单测（阶段一）**

- `decide()` 全矩阵：4 档 × 4 种 Mode × 白名单命中/未命中。
- `risk_tier` 覆盖：遍历 `builtin_registry()` 所有工具，断言没有一个落进 `_ => Exec` 的兜底（或对兜底显式列出允许）。
- `dispatcher` 闸门：mock `Approver` 返回 `Deny` → `ToolResult.success == false` 且 `output` 含「拒绝」；返回 `AllowOnce` → 工具正常执行；`ReadOnly` 工具不被调用 approver。
- `PolicyApprover`：`deny` 模式下 Write/Exec 档被拒；`legacy` 直接 `GateInactive`。
- 配置反序列化：`[approval]` 缺省 → `mode = legacy`、`timeout_secs = 120`。

**回归**

- 全量 `cargo test` 与当前分支基线一致；`cargo build --all-targets` 零警告。
- `legacy` 默认值下，现有全部行为不变（`check_command_security` 相关单测原样通过）。

**手工清单（阶段二验收）**

1. 默认配置（`legacy`）：与现在完全一致，不弹窗。
2. `[approval]` `mode = "ask"`（origin tui）：非白名单 `run_command` → 弹窗；`y` 执行成功，`n` → 模型收到拒绝并改道；`a` 后本会话同类工具不再问。
3. 只读工具（`read_file` / `glob`）不弹窗。
4. Gateway 渠道（`deny`）：`run_command` 被拒，模型收到拒绝文本；`allow_tools = ["run_command"]` 时放行。
5. 弹窗挂起 ≥ `timeout_secs` → 自动拒绝，后续正常。
6. 弹窗挂起时 Ctrl+C → 本轮取消，不悬挂、不崩溃。
7. 同时并行多个需审批工具 → 弹窗逐个出现，不并发乱序。

---

## 6. 风险与取舍

| 风险 | 处理 |
|---|---|
| `ask` 模式把原本"直接拒绝"的白名单误报变成交互弹窗 → 行为变化 | 默认 `legacy`，显式配置才启用；README / CHANGELOG 说明 |
| TUI 等待弹窗期间 agent loop 阻塞 | 这是设计意图（必须等用户决定）；已有 `running` 状态与超时兜底 |
| 并行批次同时来多个询问 | `TuiApprover` 内部 `tokio::sync::Mutex<()>` 串行化 |
| `allow_always` 粒度太粗（按工具名，`run_command` 一放全放） | 见 §7 待拍板；可改为按「工具 + 参数指纹」 |
| MCP / Wasm 工具未知 → 默认 Exec，`ask` 渠道会被问 | `allow_tools` 白名单可放；`legacy` 不受影响 |
| `check_command_security` 的白名单分支要挪 | 拆 `command_whitelist_verdict()`，legacy 路径原样保留，现有单测不改 |

---

## 7. 待拍板

1. **默认值**：`mode = "legacy"`（推荐，零行为变化）还是 TUI 默认 `ask`（更安全、但升级即变）？
2. **渠道是否要做交互审批**（渠道里回 `y` 批准一次），还是 v1 只 deny？—— 推荐 v1 只 deny。
3. **`allow_always` 粒度**：按工具名（对齐 ACP 现状、实现最简）还是按「工具 + 参数指纹」（比如同一条命令）？—— 推荐按工具名，后续可收紧。

---

## 8. 实现记录（2026-12-27，阶段一 + 阶段二）

待拍板三题按推荐值落地：默认 `mode = "legacy"`；渠道 v1 只 deny；`allow_always` 按工具名（会话级）。

### 与设计稿的偏差

| 设计稿 | 实现 | 原因 |
|---|---|---|
| `PolicyApprover`（渠道来源） | **未实现**：渠道不注入 approver，闸门 `Ask` 遇到 `approver = None` → 直接拒绝 | 渠道 v1 只 deny，`PolicyApprover` 恒 Deny 与「无审批通道 → 拒绝」等价，省一个类型 |
| `decide()` 只接 3 个参数 | 同设计稿，无改动 | — |
| 分级表：`bcp_compress`/`bcp_decompress` 归 Write | 实际工具名是 `compress`/`decompress`/`search_context`/`bcp_status`，统一归 **ReadOnly**（只动内存账本、可 decompress 还原，无外部副作用） | 避免 `ask` 模式下上下文折叠也弹窗 |
| `kb_learn` 归 ReadOnly 未提及 | 归 **Write**（会写 SM-2 进度） | — |
| `delegate_task` 子代理继承 approver | 子代理（`run_sub_agent`）目前只做单次模型调用、不执行工具，**不受**闸门影响；`delegate_task` 本身按 Exec 档审批 | 与实现核对后修正 |
| 「拆 `command_whitelist_verdict()`」 | 拆的是 `check_command_hard()`（危险模式/元字符/受保护文件）+ `command_allowed_by_whitelist` 改 `pub(crate)`；`check_command_security` 保留原语义（= hard + 旧白名单分支） | `legacy` 与 ACP 路径零变化 |
| `allow_tools` 与白名单在决策分支内 | 在 `GateInactive` 判定之后、`match decision` 之前统一处理（`allow_tools` 也能盖过 `deny`） | 语义一致、分支更少 |

### 改动文件

| 文件 | 改动 |
|---|---|
| `src/tools/approval.rs`（新，~470 行含测试） | `RiskTier` / `Decision` / `ApprovalDecision` / `ApprovalRequest` / `Approver` / `TuiApprover` / `builtin_tier` / `risk_tier` / `decide` / `summarize_args` / `build_request` + 10 单测 |
| `src/tools/mod.rs` | `pub mod approval;` |
| `src/core/config.rs` | `ApprovalConfig` + `ApprovalMode` + `Config.approval`（`#[serde(default)]`）+ 模板 `[approval]` 段 + 4 单测 |
| `src/core/mod.rs` | 导出 `ApprovalConfig` / `ApprovalMode` |
| `src/core/session_scope.rs` | `SessionScope` 加 `origin` / `approver` / `approval_gate_active`（测试构造连带适配） |
| `src/agent/session.rs` | `SessionConfig.approval`；`AgentSession.approver` + `attach_approver()`；`session_scope()` 填三字段 |
| `src/tools/dispatcher.rs` | `ToolDispatcher.{approval, command_whitelist}` + `with_approval()`；`approval_gate()` 置于 `execute_tool_call` 内；8 闸门单测 |
| `src/tools/builtin.rs` | 拆 `check_command_hard`；`command_allowed_by_whitelist` 改 `pub(crate)`；`run_command` 按 `approval_gate_active` 选 hard / 旧检查 |
| `src/api/mod.rs` | `ApiEvent::ApprovalRequest { tool, tier, summary, respond }` |
| `src/agent/router.rs` | `make_approver()`（仅 tui + ask → `TuiApprover`，其余 None）；两处会话创建注入 |
| `src/agent/session.rs` | 流事件 match 补 `ApprovalRequest` 空臂（穷尽性） |
| `src/tui/mod.rs` | `InputMode::Approval` + `PendingApproval` + `resolve_pending_approval`/`clear_pending_approval` + `handle_key_approval`（y/a/n）+ `render_approval_popup` + `fit_display_width`；Done/Error 时清残留弹窗 |
| `src/lib.rs` / `src/gateway/mod.rs` | dispatcher 构造接 `.with_approval(config.approval, config.agent.command_allowed_prefixes)` |
| `config.example.toml` | 追加 `[approval]` 示例段 |

### 验证

- `cargo test`：**718 passed / 3 ignored（6 suites）** —— 基线 696，新增 22（approval 10 + dispatcher 8 + config 4），原有用例全绿。
- `cargo build --all-targets`：**零警告**。
- 未做：阶段三 ACP 收编（`AcpApprover`）；渠道交互审批；README/FEATURES 行数与统计更新。
- 未做（已知）：`delegate_task` 内部若未来执行工具，需复核作用域继承（当前子代理不执行工具）。

### 启用方式

```toml
[approval]
mode = "ask"           # 全局默认策略

[approval.origins]
tui = "ask"            # TUI 弹窗
telegram = "deny"      # 渠道默认拒绝
wechat = "deny"
wecom = "deny"
qq = "deny"
```

不配置 `[approval]`（或 `mode = "legacy"`）时行为与改造前完全一致。
