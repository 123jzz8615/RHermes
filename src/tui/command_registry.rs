//! TUI 命令注册表（P1 Codex 化改造：统一命令注册表）
//!
//! 单一事实来源：合并旧的 `ALL_COMMANDS`（命令补全与 /help 的命令清单）与
//! router 白名单 `is_router_routed_command`（仅 /model /learn /stop /summary /总结
//! 在 router 模式下转发 SessionRouter）。
//!
//! 消费方：
//! - `App::handle_submit`（tui/mod.rs）：Router 命令在 router 模式下转发
//!   SessionRouter；未知斜杠命令给出相近命令建议
//! - `App::update_suggestions`：命令补全候选
//! - 建议弹窗与 `/help`：命令说明与按 Local/Router 分组的清单
//!
//! 注意：`lookup` 只做名称层面的分类；部分本地命令要求「命令 + 空格 + 参数」
//! 形态（如 /note、/回忆），而 /quit /clear 等仅接受精确匹配——实际是否按
//! 本地命令处理由 `App::dispatch_local_command` 的臂守卫决定，两处条件需
//! 同步维护（见 [`LOCAL_ARGS_COMMANDS`]）。

// ---------------------------------------------------------------------------
// 类型定义
// ---------------------------------------------------------------------------

/// 命令归属：TUI 本地处理，或 router 模式下转发 SessionRouter
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandSource {
    /// TUI 本地处理（Enter 提交臂内直接处理，不外发）
    Local,
    /// router 模式下转发 SessionRouter（与 Telegram 等外部通道行为一致）
    Router,
}

/// 单条命令注册项
#[derive(Debug, Clone, Copy)]
pub struct CommandEntry {
    /// 命令名（含前导 `/`）
    pub name: &'static str,
    /// 别名（同样含前导 `/`；如 /help 的 /?）
    pub aliases: &'static [&'static str],
    /// 一句话说明（补全弹窗与 /help 共用）
    pub description: &'static str,
    /// 归属：本地处理 / Router 转发
    pub source: CommandSource,
}

/// [`lookup`] 的结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookupResult {
    /// 命中本地命令名（是否真的本地处理还取决于参数形态，见模块注释）
    Local,
    /// 命中 Router 转发命令（精确匹配，或「命令名 + 空白 + 参数」形态，
    /// 如 "/model set x"、"/learn list"；"/modelxyz" 这类粘连拼写不归此类）
    Router,
    /// 未命中任何命令；附带相近命令建议（普通文本输入时为空）
    UnknownWithSuggestions(Vec<&'static str>),
}

// ---------------------------------------------------------------------------
// 注册表本体
// ---------------------------------------------------------------------------

/// 全部命令（单一事实来源；顺序即 /help 展示顺序）
static REGISTRY: &[CommandEntry] = &[
    // ---- 本地命令（TUI Enter 臂直接处理） ----
    CommandEntry {
        name: "/help",
        aliases: &["/?"],
        description: "显示此帮助",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/version",
        aliases: &[],
        description: "显示版本信息",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/tools",
        aliases: &[],
        description: "查看工具下发规则（常驻工具与关键词分组）",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/init",
        aliases: &[],
        description: "运行初始化向导",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/config",
        aliases: &[],
        description: "查看和修改配置（/config set <key> <value>）",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/theme",
        aliases: &[],
        description: "切换 TUI 主题（list/set/new/reload/path/syntax）",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/compress",
        aliases: &[],
        description: "手动触发上下文压缩",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/note",
        aliases: &[],
        description: "记录关键笔记到 MEMORY.md",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/笔记",
        aliases: &[],
        description: "记录关键笔记到 MEMORY.md",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/clear",
        aliases: &[],
        description: "清空对话",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/new",
        aliases: &[],
        description: "开始新会话（清空模型上下文、折叠账本与学习模式）",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/thinking",
        aliases: &[],
        description: "切换思考流展示（默认开启）",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/bcp",
        aliases: &[],
        description: "查看 Context 折叠账本状态",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/quit",
        aliases: &[],
        description: "退出程序",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/exit",
        aliases: &[],
        description: "退出程序",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/skill",
        aliases: &["/skills"],
        description: "管理技能（list/create/search/delete）",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/回忆",
        aliases: &[],
        description: "搜索跨会话记忆",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/recall",
        aliases: &[],
        description: "搜索跨会话记忆",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/remember",
        aliases: &[],
        description: "搜索跨会话记忆",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/归档",
        aliases: &[],
        description: "归档当前对话到长期记忆",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/archive",
        aliases: &[],
        description: "归档当前对话到长期记忆",
        source: CommandSource::Local,
    },
    CommandEntry {
        name: "/plan",
        aliases: &[],
        description: "先输出结构化计划，确认后再执行（/plan <任务描述>）",
        source: CommandSource::Local,
    },
    // ---- Router 命令（router 模式下转发 SessionRouter，与外部通道一致） ----
    CommandEntry {
        name: "/model",
        aliases: &[],
        description: "查看当前模型（/model set <名称> 切换模型）",
        source: CommandSource::Router,
    },
    CommandEntry {
        name: "/learn",
        aliases: &[],
        description: "进入/继续知识库学习模式",
        source: CommandSource::Router,
    },
    CommandEntry {
        name: "/stop",
        aliases: &[],
        description: "退出学习模式（自动总结）",
        source: CommandSource::Router,
    },
    CommandEntry {
        name: "/summary",
        aliases: &[],
        description: "学习模式阶段总结（不退出）",
        source: CommandSource::Router,
    },
    CommandEntry {
        name: "/总结",
        aliases: &[],
        description: "学习模式阶段总结（不退出）",
        source: CommandSource::Router,
    },
    CommandEntry {
        name: "/side",
        aliases: &[],
        description: "旁路提问：带当前上下文问一个支线问题（不写入主对话）",
        source: CommandSource::Router,
    },
    CommandEntry {
        name: "/incognito",
        aliases: &[],
        description: "隐身模式：本会话不召回、不写入记忆（开/关）",
        source: CommandSource::Router,
    },
    CommandEntry {
        name: "/memory",
        aliases: &[],
        description: "记忆管理（/memory forget 清空本会话作用域的记忆）",
        source: CommandSource::Router,
    },
];

// ---------------------------------------------------------------------------
// 查询接口
// ---------------------------------------------------------------------------

/// 全部命令（注册表只读视图）
pub fn commands() -> &'static [CommandEntry] {
    REGISTRY
}

/// 支持带参数调用的本地命令（与 App::dispatch_local_command 中
/// 「命令 + 空格 + 参数」的臂条件一一对应；注意 /quit /clear /help 等
/// 仅接受精确匹配，不在此列）
const LOCAL_ARGS_COMMANDS: &[&str] = &[
    "/note", "/笔记", "/skill", "/skills", "/config", "/theme", "/回忆", "/recall", "/remember",
    "/plan",
];

/// 解析输入的命令类别：
/// ① 精确匹配（命令名/别名）优先 → ② Router 命令「命令 + 空白 + 参数」形态
/// → ③ 本地命令 + 参数形态 → ④ 未命中给相近命令建议（前缀/包含/编辑距离）
pub fn lookup(input: &str) -> LookupResult {
    let input = input.trim();

    // 1) 精确匹配（命令名或别名）优先
    if let Some(entry) = REGISTRY
        .iter()
        .find(|e| e.name == input || e.aliases.contains(&input))
    {
        return match entry.source {
            CommandSource::Local => LookupResult::Local,
            CommandSource::Router => LookupResult::Router,
        };
    }

    // 2) Router 命令的「命令 + 空白 + 参数」形态。
    //    issue #3：原实现是裸 starts_with，"/learnern"、"/modelxyz" 这类拼写错误
    //    粘连命令名后会被当成 Router 命令直接外发给模型；现在要求命令名后必须是
    //    空白（ASCII 空格或全角空格），与本地命令的 is_command_with_args 对齐。
    if REGISTRY
        .iter()
        .any(|e| e.source == CommandSource::Router && is_command_with_args(input, e.name))
    {
        return LookupResult::Router;
    }

    // 3) 本地命令 + 参数形态（如 "/note xxx"、"/config set k v"、"/回忆　xxx"）
    if LOCAL_ARGS_COMMANDS
        .iter()
        .any(|c| is_command_with_args(input, c))
    {
        return LookupResult::Local;
    }

    // 4) 未命中：给相近命令建议（普通文本输入无建议）
    LookupResult::UnknownWithSuggestions(suggest_for(input))
}

/// 是否为「命令名 + 参数」形态（参数与命令间用 ASCII 空格或全角空格分隔）
fn is_command_with_args(input: &str, name: &str) -> bool {
    input.len() > name.len()
        && input.starts_with(name)
        && input[name.len()..].starts_with([' ', '\u{3000}'])
}

/// 为未命中的输入找相近命令：
/// ① 输入是命令名/别名的前缀（打字中途）→ 前缀匹配；
/// ② 命令名是输入的前缀（疑似多打字，如 /notebook → /note）或包含关键词
///    （对齐旧补全的 contains 回退）；
/// ③ 编辑距离兜底（手误容错：/lern → /learn、/hlep → /help、/sumary → /summary）。
/// 非 `/` 开头的普通文本返回空（不拦截普通消息）。
fn suggest_for(input: &str) -> Vec<&'static str> {
    if !input.starts_with('/') {
        return Vec::new();
    }
    let lower = input.to_lowercase();
    let mut out: Vec<&'static str> = Vec::new();

    // ① 前缀匹配（仅命令名；别名不进建议列表，保证 "/" 时建议数 == 注册表条数）
    for entry in REGISTRY {
        if entry.name.starts_with(&lower) && !out.contains(&entry.name) {
            out.push(entry.name);
        }
    }
    if !out.is_empty() {
        return out;
    }

    // ② 命令名是输入前缀 / contains 回退（仅命令名，不含别名）
    let search = lower.trim_start_matches('/');
    for entry in REGISTRY {
        let hit = input.starts_with(entry.name)
            || entry.name.contains(&lower)
            || entry.name.contains(search);
        if hit && !out.contains(&entry.name) {
            out.push(entry.name);
        }
    }
    if !out.is_empty() {
        return out;
    }

    // ③ 编辑距离兜底：只看首个词（忽略可能的参数尾巴），按去 '/' 的命令名比较。
    //    长度门槛：输入与候选命令名都至少 3 个字符，避免短输入误伤
    //    （"/xyz" 这类完全无关的输入不会给出建议，保持旧兜底外发语义）。
    let token = lower.split_whitespace().next().unwrap_or("");
    let typed = token.trim_start_matches('/');
    if typed.chars().count() < 3 {
        return out;
    }
    const MAX_EDIT_DIST: usize = 2;
    let mut scored: Vec<(usize, &'static str)> = REGISTRY
        .iter()
        .filter_map(|e| {
            let cand = e.name.trim_start_matches('/');
            if cand.chars().count() < 3 {
                return None;
            }
            let d = edit_distance(typed, cand);
            (d <= MAX_EDIT_DIST).then_some((d, e.name))
        })
        .collect();
    // 距离近的在前；同距离按命令名排序，保证建议顺序稳定
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    out.extend(scored.into_iter().map(|(_, name)| name));
    out
}

/// Damerau-Levenshtein 编辑距离（插入/删除/替换/相邻换位均计 1），按字符比较。
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (n, m) = (a.len(), b.len());
    let mut d = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            // 相邻换位（如 hlep → help）
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = best;
        }
    }
    d[n][m]
}

/// 按前缀过滤命令（精确匹配优先，其余按前缀匹配；含别名命中）。
/// 空前缀返回全部命令。用于补全候选与测试。
pub fn filter(prefix: &str) -> Vec<&'static CommandEntry> {
    let p = prefix.trim().to_lowercase();
    if p.is_empty() {
        return REGISTRY.iter().collect();
    }
    let mut exact: Vec<&'static CommandEntry> = Vec::new();
    let mut prefixed: Vec<&'static CommandEntry> = Vec::new();
    for entry in REGISTRY {
        let is_exact = entry.name == p || entry.aliases.contains(&p.as_str());
        let is_prefix =
            entry.name.starts_with(&p) || entry.aliases.iter().any(|a| a.starts_with(&p));
        if is_exact {
            exact.push(entry);
        } else if is_prefix {
            prefixed.push(entry);
        }
    }
    exact.extend(prefixed);
    exact
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_registry_shape() {
        let cmds = commands();
        // Local 22 + Router 8 = 30 项（/skills 是 /skill 别名，/bcp 查折叠状态，
        // /tools 查工具下发规则，/new 开新会话，/side 旁路提问，/incognito 隐身，/memory 记忆管理）
        assert_eq!(cmds.len(), 30);
        let local = cmds
            .iter()
            .filter(|e| e.source == CommandSource::Local)
            .count();
        let router = cmds
            .iter()
            .filter(|e| e.source == CommandSource::Router)
            .count();
        assert_eq!(local, 22);
        assert_eq!(router, 8);
        for e in cmds {
            assert!(e.name.starts_with('/'), "命令名应带 / 前缀: {}", e.name);
            assert!(!e.description.is_empty(), "{} 缺少描述", e.name);
        }
        // 名称唯一
        let mut names: Vec<_> = cmds.iter().map(|e| e.name).collect();
        names.sort_unstable();
        let n = names.len();
        names.dedup();
        assert_eq!(names.len(), n, "命令名存在重复");
    }

    #[test]
    fn test_lookup_exact_takes_priority() {
        // 精确优先
        assert_eq!(lookup("/help"), LookupResult::Local);
        assert_eq!(lookup("/quit"), LookupResult::Local);
        assert_eq!(lookup("/clear"), LookupResult::Local);
        assert_eq!(lookup("/model"), LookupResult::Router);
        assert_eq!(lookup("/summary"), LookupResult::Router);
        assert_eq!(lookup("/总结"), LookupResult::Router);
        // 别名
        assert_eq!(lookup("/?"), LookupResult::Local);
    }

    #[test]
    fn test_lookup_router_prefix_requires_space_boundary() {
        assert_eq!(lookup("/model set glm-4.7"), LookupResult::Router);
        assert_eq!(lookup("/learn list"), LookupResult::Router);
        assert_eq!(lookup("/learn 知识库名 主题"), LookupResult::Router);
        // issue #3：命令名后无空白边界 → 不再按 Router 放行，落回未知命令（带建议）
        assert!(matches!(
            lookup("/stopx"),
            LookupResult::UnknownWithSuggestions(s) if s.contains(&"/stop")
        ));
        assert!(matches!(
            lookup("/learnern"),
            LookupResult::UnknownWithSuggestions(s) if s.contains(&"/learn")
        ));
        assert!(matches!(
            lookup("/modelxyz"),
            LookupResult::UnknownWithSuggestions(s) if s.contains(&"/model")
        ));
        assert!(matches!(
            lookup("/总结！"),
            LookupResult::UnknownWithSuggestions(_)
        ));
        // 全角空格分隔仍按 Router 参数形态处理
        assert_eq!(lookup("/model　set glm-4.7"), LookupResult::Router);
    }

    #[test]
    fn test_lookup_typo_commands_get_edit_distance_suggestions() {
        // issue #3：常见手误由编辑距离兜底拦下（不再直接外发给模型）
        for (input, expect) in [
            ("/lern", "/learn"),
            ("/hlep", "/help"),
            ("/sumary", "/summary"),
            ("/quitt", "/quit"),
            ("/confg", "/config"),
        ] {
            match lookup(input) {
                LookupResult::UnknownWithSuggestions(s) => {
                    assert!(s.contains(&expect), "{input} 应建议 {expect}，实际 {s:?}")
                }
                other => panic!("{input} 期望未知命令+建议，实际 {other:?}"),
            }
        }
    }

    #[test]
    fn test_edit_distance_damerau() {
        assert_eq!(edit_distance("learn", "learn"), 0);
        assert_eq!(edit_distance("lern", "learn"), 1);
        assert_eq!(edit_distance("hlep", "help"), 1); // 相邻换位计 1
        assert_eq!(edit_distance("sumary", "summary"), 1);
        assert_eq!(edit_distance("xyz", "learn"), 5);
        assert_eq!(edit_distance("", "abc"), 3);
    }

    #[test]
    fn test_lookup_local_with_args() {
        assert_eq!(lookup("/note 记录一下"), LookupResult::Local);
        assert_eq!(lookup("/笔记 记录一下"), LookupResult::Local);
        assert_eq!(lookup("/recall 关键词"), LookupResult::Local);
        assert_eq!(lookup("/remember 关键词"), LookupResult::Local);
        assert_eq!(lookup("/回忆 缓存策略"), LookupResult::Local);
        // 全角空格分隔（原臂支持）
        assert_eq!(lookup("/回忆　缓存策略"), LookupResult::Local);
        assert_eq!(lookup("/config set api.model x"), LookupResult::Local);
        assert_eq!(lookup("/skill create demo"), LookupResult::Local);
        assert_eq!(lookup("/skills search 缓存"), LookupResult::Local);
        assert_eq!(lookup("/plan 写个爬虫"), LookupResult::Local);
    }

    #[test]
    fn test_lookup_exact_only_commands_reject_args() {
        // 仅精确匹配的命令带参数时不再视为命令（与旧 match 臂一致，走兜底）
        assert!(matches!(
            lookup("/quit now"),
            LookupResult::UnknownWithSuggestions(_)
        ));
        assert!(matches!(
            lookup("/clear x"),
            LookupResult::UnknownWithSuggestions(_)
        ));
        assert!(matches!(
            lookup("/help me"),
            LookupResult::UnknownWithSuggestions(_)
        ));
    }

    #[test]
    fn test_lookup_unknown_gives_suggestions() {
        match lookup("/conf") {
            LookupResult::UnknownWithSuggestions(s) => assert!(s.contains(&"/config")),
            other => panic!("期望建议，实际 {other:?}"),
        }
        match lookup("/sk") {
            LookupResult::UnknownWithSuggestions(s) => {
                assert!(s.contains(&"/skill"));
            }
            other => panic!("期望建议，实际 {other:?}"),
        }
        // 疑似多打字：/notebook → /note
        match lookup("/notebook") {
            LookupResult::UnknownWithSuggestions(s) => assert!(s.contains(&"/note")),
            other => panic!("期望建议，实际 {other:?}"),
        }
        // 普通文本：未知且无建议
        assert_eq!(
            lookup("你好"),
            LookupResult::UnknownWithSuggestions(Vec::new())
        );
        // 完全无关的斜杠命令：建议为空（保持旧兜底外发语义）
        assert_eq!(
            lookup("/xyz"),
            LookupResult::UnknownWithSuggestions(Vec::new())
        );
    }

    #[test]
    fn test_filter_exact_first_and_prefix() {
        // 空前缀 → 全部
        assert_eq!(filter("").len(), REGISTRY.len());
        // 精确匹配置顶
        let hit = filter("/skill");
        assert_eq!(hit[0].name, "/skill");
        // 前缀匹配（/总结 不以 /s 开头，不出现）
        let names: Vec<_> = filter("/s").iter().map(|e| e.name).collect();
        assert_eq!(names, vec!["/skill", "/stop", "/summary", "/side"]);
        // /skills 已降级为 alias，仍能精确命中主命令
        let alias_hit = filter("/skills");
        assert_eq!(alias_hit[0].name, "/skill");
        // 别名精确命中
        let alias_hit = filter("/?");
        assert_eq!(alias_hit[0].name, "/help");
        // 无匹配
        assert!(filter("/zzz").is_empty());
    }

    #[test]
    fn test_suggestions_cover_all_commands_on_slash() {
        // "/" 打字中途 → 建议涵盖全部命令名（对齐旧 update_suggestions 的 "/" 分支）
        match lookup("/") {
            LookupResult::UnknownWithSuggestions(s) => {
                assert_eq!(s.len(), REGISTRY.len());
            }
            other => panic!("期望建议，实际 {other:?}"),
        }
    }
}
