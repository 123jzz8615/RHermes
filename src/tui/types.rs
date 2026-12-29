//! TUI 基础类型：通道命令（`AppCommand`）、消息角色（`Role`）、
//! 消息结构（`Message`）与实时统计（`Stats`）。
//!
//! 自 mod.rs 机械拆出，逻辑零改动。

use crate::api::Usage;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// 通道命令
// ---------------------------------------------------------------------------

/// TUI → API 后台任务
pub enum AppCommand {
    SendMessage(String),
    SetModel(String),
    /// 进入知识库学习模式（库名, 主题提示）
    EnterLearnMode(String, String),
    /// 进入学习模式并以文件内容建库（库名, 文件路径, 额外提示）
    EnterLearnModeFile(String, String, String),
    /// 退出学习模式（带总结）
    StopLearnMode,
    /// 学习模式中途阶段总结（不退出）
    LearnSummary,
}

// ---------------------------------------------------------------------------
// 角色枚举
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Role {
    User,
    Assistant,
    System,
}

// ---------------------------------------------------------------------------
// 消息结构
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    /// 仅工具结果消息使用：完整工具输出快照，供 transcript 完整查看
    #[serde(default)]
    pub tool_output: Option<String>,
}

impl Message {
    pub fn new(role: Role, content: impl Into<String>) -> Self {
            Self {
                role,
                content: content.into(),
                tool_output: None,
            }
        }

    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new(Role::Assistant, content)
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self::new(Role::System, content)
    }
}

// ---------------------------------------------------------------------------
// 实时统计
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Stats {
    /// 本轮成本（人民币元）
    pub round_cost_cny: f64,
    /// 累计成本（人民币元）
    pub total_cost_cny: f64,
    /// 余额（人民币元）
    pub balance_cny: f64,
    /// 缓存命中率
    pub cache_hit_rate: f64,
    pub model: String,
    pub mode: String,
    /// 本轮 input tokens
    pub input_tokens: u32,
    /// 本轮 output tokens
    pub output_tokens: u32,
    /// 缓存命中的 input tokens
    pub cache_hit_tokens: u32,
    /// 缓存未命中的 input tokens
    pub cache_miss_tokens: u32,
    /// OMNIRoute 实际路由到的后端模型（如 glm-4.7-flash）
    pub routed_model: String,
    /// 最近一次后端延迟（毫秒）
    pub last_latency_ms: u64,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            round_cost_cny: 0.0,
            total_cost_cny: 0.0,
            balance_cny: 0.0,
            cache_hit_rate: 0.0,
            model: "deepseek-v4-flash".into(),
            mode: "portable".into(),
            input_tokens: 0,
            output_tokens: 0,
            cache_hit_tokens: 0,
            cache_miss_tokens: 0,
            routed_model: String::new(),
            last_latency_ms: 0,
        }
    }
}

impl Stats {
    /// 开新会话（/new）时清零会话级计数。
    ///
    /// 保留与会话无关的运行态字段：`model`（标题栏与 `[pricing.models]` 计价查表依赖）、
    /// `mode`（部署模式）、`balance_cny`（账户余额）。直接 `Stats::default()` 会把
    /// 三者一起打回硬编码默认值（issue #2）。
    pub(super) fn reset_session(&mut self) {
        self.round_cost_cny = 0.0;
        self.total_cost_cny = 0.0;
        self.cache_hit_rate = 0.0;
        self.input_tokens = 0;
        self.output_tokens = 0;
        self.cache_hit_tokens = 0;
        self.cache_miss_tokens = 0;
        self.routed_model.clear();
        self.last_latency_ms = 0;
    }

    /// 根据 Token 用量估算成本（人民币；界面显示为估算值）
    ///
    /// 单价优先取 `[pricing.models.<当前模型>]` 配置，未配置回落到内置默认价
    /// （`core::ModelPrice::default`）。缓存命中的输入 token 按缓存价计，
    /// 未命中按输入价；provider 未上报缓存拆分（hit+miss 均为 0）时，
    /// 全部输入 token 按输入价计。
    pub(super) fn update_from_usage(&mut self, usage: &Usage, pricing: Option<&crate::core::PricingConfig>) {
        self.input_tokens = usage.prompt_tokens;
        self.output_tokens = usage.completion_tokens;
        self.cache_hit_tokens = usage.prompt_cache_hit_tokens;
        self.cache_miss_tokens = usage.prompt_cache_miss_tokens;

        let price = pricing
            .and_then(|p| p.price_for(&self.model))
            .unwrap_or_default();
        let hit = usage.prompt_cache_hit_tokens as f64;
        let miss = usage.prompt_cache_miss_tokens as f64;
        let input_cost = if hit + miss > 0.0 {
            (miss * price.input + hit * price.cache_hit) / 1_000_000.0
        } else {
            usage.prompt_tokens as f64 * price.input / 1_000_000.0
        };
        let output_cost = usage.completion_tokens as f64 * price.output / 1_000_000.0;
        self.round_cost_cny = input_cost + output_cost;
        self.total_cost_cny += self.round_cost_cny;

        // 缓存命中率
        let cache_total = usage.prompt_cache_hit_tokens + usage.prompt_cache_miss_tokens;
        if cache_total > 0 {
            self.cache_hit_rate = usage.prompt_cache_hit_tokens as f64 / cache_total as f64 * 100.0;
        }
    }
}
