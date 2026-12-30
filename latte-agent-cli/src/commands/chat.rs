//! `latte-agent chat` — single-role REPL.
//!
//! Runs an interactive chat session with one agent (selected by role id
//! or falling back to "manager"). Built-in slash commands switch roles,
//! switch model tier, clear context, and save/load sessions.

use std::io::{self, BufRead, BufWriter, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use latte_agent_core::session::SessionManager;
use tokio::sync::Semaphore;

/// Max concurrent `delegate` tool calls per manager session.
const DEFAULT_DELEGATE_CONCURRENCY: usize = 4;
/// Per-specialist wall-clock **backstop** in seconds（3h，与 UI 的
/// `DEFAULT_UI_DELEGATE_TIMEOUT_SECS` 对齐）。
///
/// 常规的「该收手了」由请求次数预算判定（`workflow::delegate_request_budget`），
/// 墙钟只防真正的失控。此前 300s → 900s 都在慢速厂商模型下误杀正常任务：
/// 实测 glm-5.3 单次模型调用 167–455s，两三轮往返就撞线。
const DEFAULT_DELEGATE_TIMEOUT_SECS: u64 = 3 * 3600;

use clap::Args;
use latte_agent_core::agent::{Agent, AgentRunner};
use latte_agent_core::config::AgentConfig;
use latte_agent_core::model_resolver::{ModelResolver, ModelTier};
use latte_agent_core::scheduler::{plan_md_slice_for, RoundScheduler};
use latte_agent_core::supervisor::{Supervisor, SupervisorConfig};
use latte_ai::models::{Message, Role as MsgRole};
use latte_ai::params::GenerateParams;

use super::config_layer::{self, CliOverrides};
use super::style;
type AnyResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// "用户主动中止本轮"的哨兵错误串。REPL 主循环据此跳过 auto-save 与
/// 退出，只是回到提示符——Ctrl-C 停一轮不该终结整个会话。
const TURN_CANCELLED: &str = "__latte_turn_cancelled__";

/// `println!` 的分离模式替代品。参数与 `println!` 完全一致，便于原地替换。
macro_rules! ui_println {
    () => { ui_out("") };
    ($($arg:tt)*) => { ui_out(&format!($($arg)*)) };
}

/// Start an interactive REPL chat session with a single agent.
#[derive(Args, Debug)]
pub struct ChatCmd {
    #[arg(short, long)]
    pub role: Option<String>,

    /// Initial model tier: premium | standard | budget. Short form: `-t`.
    /// When omitted, the role's `model_tier` from its TOML config is
    /// used. This lets reviewer roles (sanity/architecture/security)
    /// ship with their own tier defaults instead of forcing every
    /// role through `standard`.
    #[arg(short = 't', long)]
    pub tier: Option<String>,

    /// Pin the chat to a specific model id (overrides the tier-based
    /// resolution). The model must exist in the merged catalog
    /// (project + global `~/.latte/models.yaml`); useful when you want
    /// to force a known-working model without editing the project
    /// config. Short form: `-m`.
    ///
    /// Example: `latte-agent chat -m deepseek-v4-flash`
    #[arg(short = 'm', long = "model-id", value_name = "ID")]
    pub model_id: Option<String>,

    /// Resume from a previously saved session file (written by
    /// /save <path> or by the auto-save on turn failure).
    #[arg(long, value_name = "PATH")]
    pub resume: Option<String>,

    /// Path to agents config (file or directory).
    #[arg(long, default_value = ".latte/agents.d")]
    pub agents_config: String,

    /// Path to models config.
    #[arg(long, default_value = ".latte/models.d")]
    pub models_config: String,

    /// Override the api_key for a model. With `--model`, only that model is
    /// touched; otherwise every model that has an empty api_key is filled.
    #[arg(long, value_name = "KEY")]
    pub api_key: Option<String>,

    /// Restrict `--api-key` to a single model id.
    #[arg(long, value_name = "ID", requires = "api_key")]
    pub model: Option<String>,

    /// Per-model field override, repeatable: `id.field=value`. Examples:
    /// `--model-override claude-sonnet-4-20250514.api_key=sk-...`
    /// `--model-override deepseek-chat.base_url=http://localhost:11434`
    #[arg(long = "model-override", value_name = "ID.FIELD=VALUE")]
    pub model_overrides: Vec<String>,

    /// Enable full-chain observability (TraceSink + HookChain).
    /// Emits TraceEvents to stdout AND writes a complete trace to
    /// `~/.latte/traces/<session-id>.jsonl`. Default is enabled so
    /// the full request/response pipeline is visible during chat;
    /// pass `--debug false` to suppress per-turn event logs and keep
    /// only the always-on `~/.latte/sessions/<id>.idx` metadata index.
    #[arg(long, default_value_t = true)]
    pub debug: bool,

    /// Format for the on-stdout debug stream when `--debug` is set.
    /// `auto` (default) picks pretty on a tty and jsonl when piped.
    #[arg(long, value_enum, default_value_t = super::debug::DebugFormat::Auto)]
    pub debug_format: super::debug::DebugFormat,

    /// Comma-separated list of built-in hook names to register for
    /// this session. Available: `redact_pii`, `enforce_tool_allowlist`,
    /// `require_tool_call`.
    #[arg(long, value_delimiter = ',')]
    pub debug_hooks: Vec<String>,

    /// Filter the on-stdout `--debug` stream to a comma-separated list
    /// of `TraceEvent` variant names (e.g. `ToolExec,HookFired,ModelCall`).
    /// Default is `all` (no filter — every event lands on stdout).
    /// The JSONL trace and session index stay unfiltered regardless.
    #[arg(long, value_name = "NAMES|all", default_value = "all")]
    pub debug_events: String,

    /// Opt out of the always-on metadata index. Useful on shared
    /// machines where the file's contents are sensitive.
    #[arg(long)]
    pub no_session_index: bool,

    /// Task ID for the HIL blackboard session. When set, the chat
    /// runs in worktree mode and the REPL supports `/pause` + `@<role>`.
    /// When absent, the legacy single-role REPL is used.
    #[arg(long, value_name = "ID")]
    pub task_id: Option<String>,

    /// Comma-separated list of role ids participating in the
    /// HIL session. Defaults to "manager" (i.e. only the manager).
    /// Used together with `--task-id` and `--initial-prompt`.
    #[arg(long, value_delimiter = ',', default_value = "manager")]
    pub roles: Vec<String>,

    /// Initial prompt written to plan.md and used as the manager's
    /// first user message. Required when `--task-id` is given and no
    /// existing session JSON is found; ignored otherwise.
    #[arg(long)]
    pub initial_prompt: Option<String>,

    /// Maximum round-robin rounds (default 10). 0 = manager-dispatch
    /// only (v1 compat).
    #[arg(long, default_value_t = 10)]
    pub max_rounds: u32,

    /// Session-level token budget for the Supervisor. 0 disables
    /// the token trigger (dead-loop still active).
    #[arg(long, default_value_t = 50_000)]
    pub session_token_budget: u32,

    /// Disable registration of the `ask_human` tool for non-manager
    /// roles. Escape hatch for users who don't want pauses.
    #[arg(long)]
    pub no_ask_human: bool,

    /// Output format: cli (ANSI colors, default) or json (JSON Lines).
    /// JSON format matches the TS ChatProtocolMessage interface.
    #[arg(long, value_enum, default_value_t = super::debug::OutputFormat::Cli)]
    pub output: super::debug::OutputFormat,
}
impl ChatCmd {
    pub async fn run(&self) -> AnyResult {
        // HIL blackboard mode: when --task-id is given, drive the
        // session from the SessionManager JSON instead of the
        // legacy single-role REPL.
        if let Some(task_id) = &self.task_id {
            return run_hil_chat(
                self,
                task_id.clone(),
                self.roles.clone(),
                self.initial_prompt.clone(),
                self.max_rounds,
                self.session_token_budget,
                self.no_ask_human,
                self.output.renderer().as_ref(),
            )
            .await;
        }
        // Per-session log file (also echoed to stderr). Always on —
        // the whole point of `-m` + the resolver work is to debug
        // "why did this fall through to that model", and a single
        // tail-friendly file beats a heap of `tracing::debug!` lines
        // the user has to set RUST_LOG=trace to see.
        let log = super::chatlog::ChatLog::open();
        if let Some(p) = log.path() {
            eprintln!("[chatlog] writing session events to {}", p.display());
        }
        // Derive the canonical session_id from the ChatLog file stem
        // (`chat-YYYYMMDD-HHMMSS-<pid>` without the `.log` suffix).
        // This is what spec §9 calls the "log ↔ idx ↔ jsonl correlate"
        // anchor — every TraceMeta emitted by the runner carries this
        // id, the per-session index sits at `~/.latte/sessions/<id>.idx`,
        // the trace JSONL sits at `~/.latte/traces/<id>.jsonl`, and the
        // chat log sits at `~/.latte/logs/<id>.log`. Fall back to a
        // PID-based id if the log couldn't be opened (e.g. the logs
        // directory is read-only) so the trace files are still useful.
        let session_id: String = log
            .path()
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_else(|| format!("chat-{}", std::process::id()));
        log.info(
            "session start",
            &[
                (
                    "role",
                    self.role.clone().unwrap_or_else(|| "manager".into()),
                ),
                ("tier", self.tier.clone().unwrap_or_else(|| "auto".into())),
                ("model_id", self.model_id.clone().unwrap_or_default()),
                ("session_id", session_id.clone()),
            ],
        );

        let cli = build_cli_overrides(self)?;
        let resolved =
            config_layer::load(Some(&self.agents_config), Some(&self.models_config), cli).map_err(
                |e| {
                    log.error("config load failed", &[("error", e.to_string())]);
                    format!("failed to load configuration: {}", e)
                },
            )?;
        // Emit the "config loaded" block BEFORE moving the fields
        // out of `resolved`. The block lists every file the loader
        // touched, then the per-role / per-model reverse map so the
        // operator can see "this role came from this file" without
        // digging through the agent TOML.
        emit_config_loaded(&log, &resolved.sources);
        let merged = resolved.config;
        let resolver = resolved.resolver;
        // 余额不足提示要点名受影响角色：注册模型目录与角色查询。
        latte_agent_core::billing::register_host(
            Arc::new(resolver.clone()),
            merged
                .models
                .models
                .iter()
                .map(|m| m.name.clone())
                .collect::<Vec<_>>(),
        );
        let default_params = GenerateParams::default();
        let initial_role = self.role.clone().unwrap_or_else(|| "manager".into());
        // Advisor 监察：旁路订阅会话事件流，异常时经 hint 注入纠偏
        // （通道 A）+ 广播 🦉 气泡（通道 B）。此前只有 UI 会拉起它，
        // chat 的顶层 turn 完全没有监察。
        // 状态行的耗时刷新（每秒）。分离模式下显示「在干什么 · 干了多久」。
        spawn_ui_status_ticker();
        ensure_cli_advisor_monitor(
            &merged,
            &resolver,
            default_params.clone(),
            &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            &initial_role,
        );
        // Tier resolution: explicit --tier flag wins, otherwise the
        // role's `model_tier` from its TOML config. This is the
        // fix for "reviewer_sanity stays at standard instead of
        // budget" — without this, every role defaulted to standard
        // regardless of what the role said.
        let initial_tier = if let Some(t) = &self.tier {
            parse_tier(t)?
        } else {
            let template = merged
                .roles
                .get(&initial_role)
                .ok_or_else(|| format!("role '{}' not found in config", initial_role))?;
            parse_tier(&template.model_tier)?
        };
        let initial_primary = self.model_id.as_deref();
        let debug_flags = super::DebugFlags {
            debug: self.debug,
            debug_format: self.debug_format,
            debug_hooks: self.debug_hooks.clone(),
            no_session_index: self.no_session_index,
            debug_events: if self.debug_events.eq_ignore_ascii_case("all") {
                None
            } else {
                Some(self.debug_events.clone())
            },
            session_id: session_id.clone(),
        };

        // Build the initial runner. Legacy single-role chat owns a goal
        // round driver, so the runner and the driver must share this exact
        // state handle. Multi-role HIL passes `None` below because it has no
        // outer goal driver (its completion contract is the round scheduler).
        let goal_state = cli_goal_state();
        let (runner, role_id) = match build_runner(
            &merged,
            &resolver,
            &default_params,
            &initial_role,
            initial_tier,
            initial_primary,
            &debug_flags,
            // Legacy single-role REPL — no HIL session.
            None,
            &std::env::current_dir()?,
            Some(goal_state.clone()),
            false,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                log.error(
                    "build_runner failed",
                    &[
                        ("role", initial_role.clone()),
                        ("tier", initial_tier.label().to_string()),
                        ("model_id", initial_primary.unwrap_or("").to_string()),
                        ("error", e.to_string()),
                    ],
                );
                return Err(e);
            }
        };
        log.info(
            "runner built",
            &[
                ("role", role_id.clone()),
                ("tier", initial_tier.label().to_string()),
                ("model_id", initial_primary.unwrap_or("").to_string()),
                ("session_id", session_id.clone()),
            ],
        );
        // Emit SessionStart trace event now that the runner is
        // fully built. The sink + session_id were wired via
        // build_runner earlier. `tier` is the initial_tier label
        // (premium | standard | budget) so the trace carries the
        // same model-tier metadata the chat log records.
        runner.emit_session_start(&initial_tier.label());
        let mut session = ChatSession {
            merged,
            resolver,
            default_params: default_params.clone(),
            runner,
            role_id,
            tier: initial_tier,
            primary_id: self.model_id.clone(),
            log: Some(log),
            last_response: None,
            turn_count: 0,
            debug_flags: debug_flags.clone(),
            plan_mode: false,
            goal_state,
            goal_cwd: std::env::current_dir()?,
            goal_session_id: cli_session_id(),
            renderer: self.output.renderer(),
        };
        // If --resume was passed, load the saved history into the
        // session context before the user starts chatting.
        if let Some(path) = &self.resume {
            let history = load_session(path)
                .map_err(|e| format!("failed to load resume file '{}': {}", path, e))?;
            session.load_history(history);
            session
                .renderer
                .on_status(&format!(
                    "[resume] loaded {} messages from {}",
                    session.runner.context().messages().len(),
                    path
                ))
                .await;
        }
        if !io::stdout().is_terminal() {
            // Non-interactive: read one message from stdin and reply once.
            let mut input = String::new();
            io::stdin().read_line(&mut input)?;
            let input = input.trim_end_matches(['\n', '\r']);
            let command = input.split_whitespace().next().unwrap_or_default();
            // Exit commands must not consume a model turn when stdin is piped.
            if matches!(command, "/quit" | "/exit" | "/wf" | "/wf-resume" | "/book-read" | "/memory")
                || book_workflow_command(command).is_some()
            {
                session.handle_command(input).await?;
                return Ok(());
            }
            if !input.is_empty() {
                // 与交互式 REPL 一致：先把用户输入记进 advisor 宿主的
                // last_input——审查 prompt 的「主诉求」基准。此前这里漏记，
                // 管道/e2e 场景下 manager 的分派决策审查拿到的主诉求恒为
                // 空，advisor 只能按「缺少用户锚点」告警。
                *cli_advisor_host().last_input.lock() = input.to_string();
                // 同时发到事件总线：monitor 的 MonitorState.last_user_text
                // 靠订阅 UserMessage 事件（D9 零工具轮、session_facts 交付物
                // 缺口都以它为主诉求锚点）。host.last_input 只喂 review
                // prompt，两者是不同消费者，都要喂。
                let _ = cli_session_event_tx().send(
                    latte_agent_core::controller::ChatEvent::UserMessage {
                        text: input.to_string(),
                    },
                );
                session.turn_with_goal_driver(input).await?;
                if let Some(resp) = &session.last_response {
                    println!("{}", resp);
                }
            }
            return Ok(());
        }

        let _term_width = style::terminal_width();
        // 输入/显示分离：TTY 下历史推进 scrollback、状态行与输入行固定
        // 在底部；非 TTY（管道 / 重定向 / e2e）`enter()` 返回 None，
        // 全部调用点退回纯文本路径，输出逐字节不变。
        *split_ui().lock() = super::split_screen::SplitScreen::enter("› ");
        // 守卫必须是局部变量：static 永不 drop，靠 `Drop for SplitScreen`
        // 恢复终端是不成立的（实机抓到 `?2004l` 从未下发）。
        let _ui_guard = UiGuard;
        // 只有在 split-screen 真正启用时，才拉起按键线程（避免与纯文本 read_line 双读 stdin）。
        if split_ui().lock().is_some() {
            spawn_input_thread();
        }
        loop {
            let model_id = session.primary_model_id();
            let role_icon = session.role_icon();
            // Prompt: `👔 manager · deepseek-v4-flash › ` (colorized when TTY).
            let prompt = style::render_prompt(role_icon, &session.role_id, model_id);
            let Some(line) = read_user_line(&prompt).await? else {
                break;
            };

            if line.trim().is_empty() {
                continue;
            }
            if line.starts_with('/') {
                if session.handle_command(&line).await? {
                    break;
                }
                continue;
            }
            let usage_before = session.runner.total_usage().clone();
            // advisor 宿主接入：① 记录本轮用户输入（审查 prompt 的
            // 「主诉求」基准）；② 取走上一轮 monitor 注入的纠正提示，
            // 拼进本轮输入——与 controller 的 hint 队列（通道 A）等价。
            let host = cli_advisor_host();
            *host.last_input.lock() = line.trim().to_string();
            // 同上：喂 monitor 的 last_user_text（D9 / session_facts 用）。
            let _ =
                cli_session_event_tx().send(latte_agent_core::controller::ChatEvent::UserMessage {
                    text: line.trim().to_string(),
                });
            let line = {
                let hints: Vec<String> = std::mem::take(&mut *host.hints.lock());
                if hints.is_empty() {
                    line.clone()
                } else {
                    for h in &hints {
                        ui_emit(&format!("🦉 advisor: {h}"));
                    }
                    format!("{line}\n\n【advisor 纠正提示】\n{}", hints.join("\n"))
                }
            };
            if let Err(e) = session.turn_with_goal_driver(&line).await {
                // 用户 Ctrl-C 中止：回到提示符，不 auto-save、不退出。
                if e.to_string().contains(TURN_CANCELLED) {
                    continue;
                }
                // Auto-save on turn failure so the user can resume
                // with `latte-agent chat --resume <path>` after the
                let saved = session.save_to_default();
                eprintln!("\n[auto-save] turn failed: {}", e);
                match saved {
                    Ok(path) => eprintln!(
                        "[auto-save] session saved to {}\n[auto-save] resume later: latte-agent chat --resume {}",
                        path.display(), path.display()
                    ),
                    Err(save_err) => eprintln!(
                        "[auto-save] could not save session: {}",
                        save_err
                    ),
                }
                return Err(e.into());
            }
            // Render the response after a successful turn. The
            // non-tty path above already does this; the tty REPL
            // was missing it, so the synthesis was stored in
            // `last_response` but never displayed. The user would
            // only see log entries (truncated to 400 chars for
            // preview) and the next prompt.
            if let Some(resp) = &session.last_response {
                if std::io::stdout().is_terminal() {
                    let body = style::render_response_box(
                        &session.role_icon(),
                        &session.role_id,
                        resp,
                        style::terminal_width(),
                    );
                    // 必须走 ui_emit：分离模式下直接 print! 会覆盖在
                    // 底部的状态行/输入行上。非 TTY 时 ui_emit 退回
                    // eprintln，但 TTY 判断已经保证走不到那条分支。
                    ui_emit(body.trim_end_matches('\n'));
                } else {
                    // 非 TTY：保持原样 println 到 stdout（e2e 断言它）。
                    println!("{}", resp);
                    io::stdout().flush()?;
                }
            }
            let usage_after = session.runner.total_usage();
            let _in_delta = usage_after.input_tokens - usage_before.input_tokens;
            let _out_delta = usage_after.output_tokens - usage_before.output_tokens;
        }
        Ok(())
    }
}

struct ChatSession {
    merged: AgentConfig,
    resolver: ModelResolver,
    default_params: GenerateParams,
    runner: AgentRunner,
    role_id: String,
    tier: ModelTier,
    /// Pinned model id from `-m` / `--model-id`. When `Some`, it is
    /// used as the chain head on every rebuild (e.g. after `/role`
    /// or `/model` switches), overriding tier-based resolution.
    primary_id: Option<String>,
    /// Per-session event log. Held as `Option` so the type is
    /// still constructible in unit tests that don't write a file.
    log: Option<super::chatlog::ChatLog>,
    /// Number of `run_turn` invocations. Fed to `SessionEnd`
    /// so the trace carries the total turn count.
    turn_count: u32,
    last_response: Option<String>,
    debug_flags: super::DebugFlags,
    /// plan mode（只读规划模式）：`/planmode` 翻转；翻转后**立即**
    /// 用过滤后的工具集重建 runner（CLI 是逐命令同步循环，没有
    /// 「turn 边界」可等——重建点即下一次 run_turn 之前）。
    plan_mode: bool,
    /// 与 runner 中 `goal` handler 共用的会话级状态。只有 legacy
    /// 单角色 REPL 有外层 driver；HIL 多角色路径不会构造 ChatSession。
    goal_state: latte_agent_core::goal::SharedGoal,
    /// goal 快照的落盘坐标，与 `register_goal_tool` 使用的坐标一致。
    goal_cwd: PathBuf,
    goal_session_id: String,
    /// 渲染器：把事件转成 CLI 文本或 JSON Lines 输出。
    /// 调用方决定使用哪个具体实现。
    renderer: Box<dyn latte_agent_core::renderer::ChatRenderer>,
}

impl ChatSession {
    /// Look up the role's display icon (emoji) from the merged config.
    /// Falls back to a generic 🤖 if the role is not configured.
    fn role_icon(&self) -> &'static str {
        self.merged
            .roles
            .get(&self.role_id)
            .map(|t| {
                // Icon is owned by the template, but we only need a
                // short-lived display — leak a &'static str. In practice
                // icons are 1-4 bytes of UTF-8 + emoji so the leak is tiny.
                Box::leak(t.icon.clone().into_boxed_str()) as &'static str
            })
            .unwrap_or("🤖")
    }

    /// Return the chain's primary model id (head) or "?" if empty.
    fn primary_model_id(&self) -> &str {
        self.runner
            .agent()
            .model_chain
            .first()
            .map(|mc| mc.model.id.as_str())
            .unwrap_or("?")
    }

    /// Inject previously-saved conversation history into the agent's
    /// context (does NOT re-emit the system prompt; the agent re-derives
    /// that per turn). Used by --resume to restore a session that was
    /// saved by  or by the auto-save on turn failure.
    fn load_history(&mut self, msgs: Vec<Message>) {
        self.runner.context_mut().extend(msgs);
    }

    /// Auto-save the current conversation history to a timestamped
    /// file under ~/.latte/chat-saves/. Called by the REPL when a
    /// turn fails so the user can resume with --resume.
    fn save_to_default(&self) -> Result<std::path::PathBuf, String> {
        let dir = default_save_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {}", dir.display(), e))?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let path = dir.join(format!("chat-{}-{}.jsonl", self.role_id, stamp));
        let msgs: Vec<Message> = self.runner.context().messages().to_vec();
        save_session(path.to_str().unwrap(), &msgs)
            .map_err(|e| format!("write {}: {}", path.display(), e))?;
        Ok(path)
    }

    async fn turn(&mut self, user_input: &str) -> AnyResult {
        self.turn_count += 1;
        let chain_ids: Vec<String> = self
            .runner
            .agent()
            .model_chain
            .iter()
            .map(|mc| mc.model.id.clone())
            .collect();
        if let Some(log) = &self.log {
            log.info(
                "turn request",
                &[
                    ("role", self.role_id.clone()),
                    ("tier", self.tier.label().to_string()),
                    ("chain", chain_ids.join(" → ")),
                    ("input", truncate(user_input, 400)),
                ],
            );
        }
        let msgs = vec![Message {
            role: MsgRole::User,
            content: vec![latte_ai::models::ContentPart::text(user_input)],
            tool_call_id: None,
            tool_calls: None,
        }];
        // 生成期间显示进度。两条路：
        //
        // - **分离模式**：走状态行（我们自己重绘、位置固定）。独立
        //   spinner 在这里是**有害**的——它往 stderr 写 `\r\x1b[K`，
        //   会把光标拉回行首并清行，正好擦掉底部的输入行。原注释说的
        //   "用 `\r` 所以不会打架"只对旧的交错式输出成立。
        // - **非分离模式**（管道 / 非 TTY）：保持原来的 braille spinner。
        let split = split_ui().lock().is_some();
        let spinner = if split {
            ui_set_activity(Some("thinking…"));
            None
        } else {
            Some(style::Spinner::start("thinking…"))
        };
        // 可取消地跑：Ctrl-C（turn 进行中）置 `turn_cancel_flag`，这里
        // 轮询到就 abort 掉 join handle。与 UI 的 driver 同一模式
        // （`controller.rs` 里也是 spawn + 轮询 + `run_handle.abort()`），
        // 因为 `AgentRunner` 本身没有取消入口，只能靠丢弃 future 中止。
        //
        // 分离模式才启用：非 TTY（管道 / e2e）没有 Ctrl-C 来源，直接
        // await 保持原路径逐字节不变。
        let result = match run_cancellable(self.runner.run_turn(&msgs, None)).await {
            Some(r) => r,
            None => {
                ui_emit("⛔ 本轮已中止（Ctrl-C）");
                ui_set_activity(None);
                // 用哨兵串标识"用户主动中止"，与真正的 turn 失败区分。
                // 不区分的话：REPL 主循环拿到 Err 会 auto-save +
                // 打印 `turn failed` + **退出整个会话**——而用户
                // 按 Ctrl-C 只想停这一轮（实测复现）。
                return Err(TURN_CANCELLED.into());
            }
        };
        match spinner {
            Some(sp) => sp.stop(),
            None => ui_set_activity(None),
        }
        match result {
            Ok(response) => {
                if let Some(log) = &self.log {
                    log.info(
                        "turn response",
                        &[
                            ("role", self.role_id.clone()),
                            ("tier", self.tier.label().to_string()),
                            ("len", response.len().to_string()),
                            ("preview", truncate(&response, 400)),
                        ],
                    );
                }
                // 空答复兜底提示：模型侧偶发整轮空响应（流式空 completion
                // 已在 runner 内重试 2 次仍空），此前用户只能看到一个空气
                // 泡/空行，完全不知道发生了什么。明确告知 + 给补救路径。
                // 实测现场：manager 拿到 delegate 结果后第三轮合成调用
                // glm-5.3 连续返回空，turn 结束 len=0。
                if response.trim().is_empty() {
                    self.renderer
                        .on_status(
                            "⚠️ 模型返回了空回复（已自动重试仍为空，通常是模型侧抖动）。请把刚才的请求再发一次，或 /model 切换模型后重试。",
                        )
                        .await;
                }
                // 把本轮收尾产出发到会话事件总线，供 advisor monitor 的
                // 收尾类检测器（D1 掉调用 / D9 零工具轮 / D10 连续空转）
                // 消费。此前 CLI 只发 delegate 事件、从不发 manager 的
                // RoleTurn，于是这些检测器在 CLI 下拿不到任何信号——只在
                // UI 路径生效。这里补齐，与 controller.rs 的 UI 路径对齐。
                let _ = cli_session_event_tx().send(
                    latte_agent_core::controller::ChatEvent::RoleTurn {
                        role_id: self.role_id.clone(),
                        content: response.clone(),
                        is_complete: true,
                        sub_id: None,
                    },
                );
                self.last_response = Some(response);
                Ok(())
            }
            Err(e) => {
                let msg = e.to_string();
                if let Some(log) = &self.log {
                    log.error(
                        "turn failed",
                        &[
                            ("role", self.role_id.clone()),
                            ("tier", self.tier.label().to_string()),
                            ("chain", chain_ids.join(" → ")),
                            ("error", msg.clone()),
                        ],
                    );
                }
                Err(e.into())
            }
        }
    }

    /// 跑一轮用户输入，并在目标仍 active + armed 时自动续跑。
    ///
    /// 注册 `goal` 工具却没有这个 driver 会产生最危险的假成功：工具返回
    /// “自动续跑已开启”，但 REPL 随即回到提示符，永远没有下一轮。
    async fn turn_with_goal_driver(&mut self, user_input: &str) -> AnyResult {
        let mut next_input = user_input.to_string();
        loop {
            let usage_before = self.runner.total_usage().clone();
            self.turn(&next_input).await?;
            let usage_after = self.runner.total_usage().clone();

            let delta = latte_agent_core::goal::GoalUsageDelta {
                input: u64::from(
                    usage_after
                        .input_tokens
                        .saturating_sub(usage_before.input_tokens),
                ),
                output: u64::from(
                    usage_after
                        .output_tokens
                        .saturating_sub(usage_before.output_tokens),
                ),
                thinking: u64::from(
                    usage_after
                        .thinking_tokens
                        .saturating_sub(usage_before.thinking_tokens),
                ),
                cache_read: u64::from(
                    usage_after
                        .cache_read_tokens
                        .saturating_sub(usage_before.cache_read_tokens),
                ),
                cache_write: u64::from(
                    usage_after
                        .cache_write_tokens
                        .saturating_sub(usage_before.cache_write_tokens),
                ),
            };

            let budget_block = self.goal_state.write().record_usage(&delta);
            if budget_block.is_some() {
                latte_agent_core::goal::persist(
                    &self.goal_cwd,
                    &self.goal_session_id,
                    &self.goal_state.read(),
                );
            }
            if let Some(reason) = budget_block {
                let goal = self.goal_state.read().current();
                let _ = cli_session_event_tx().send(
                    latte_agent_core::controller::ChatEvent::GoalUpdated {
                        goal,
                        change: "blocked".into(),
                    },
                );
                let _ =
                    cli_session_event_tx().send(latte_agent_core::controller::ChatEvent::Status {
                        message: format!(
                        "🎯 目标已停在 blocked[{}]：{} 自动续跑停止；抬高预算后可以 resume 继续。",
                        reason.code, reason.message
                    ),
                    });
                return Ok(());
            }

            // `/pause` 的含义是当前轮收尾后别再自行开下一轮。
            if cli_pause_gate().is_paused() {
                return Ok(());
            }

            match self.begin_next_goal_round() {
                Some(prompt) => {
                    // 下一轮开始前把上一轮正文留在终端历史区；最终一轮仍由
                    // 原调用点统一渲染，避免单轮普通聊天重复输出。
                    if let Some(response) = &self.last_response {
                        ui_emit(response);
                    }
                    next_input = prompt;
                }
                None => return Ok(()),
            }
        }
    }

    /// 原子地占用下一轮并生成 continuation；`None` 表示目标已结束、暂停、
    /// 阻塞或根本不存在。既供 turn 收尾调用，也供 `/resume` 唤醒调用。
    fn begin_next_goal_round(&self) -> Option<String> {
        let decision = self.goal_state.write().drive();
        if !matches!(decision, latte_agent_core::goal::DriveDecision::Idle) {
            latte_agent_core::goal::persist(
                &self.goal_cwd,
                &self.goal_session_id,
                &self.goal_state.read(),
            );
        }
        match decision {
            latte_agent_core::goal::DriveDecision::Idle => None,
            latte_agent_core::goal::DriveDecision::Round { goal, round } => {
                let _ = cli_session_event_tx().send(
                    latte_agent_core::controller::ChatEvent::GoalUpdated {
                        goal: Some(goal.clone()),
                        change: "round".into(),
                    },
                );
                let _ =
                    cli_session_event_tx().send(latte_agent_core::controller::ChatEvent::Status {
                        message: format!(
                            "🎯 目标未达成 —— 自动续跑第 {round}/{} 轮（/pause 可随时停）",
                            goal.max_rounds
                        ),
                    });
                Some(latte_agent_core::goal::render_goal_round_prompt(
                    &goal, round,
                ))
            }
            latte_agent_core::goal::DriveDecision::JustBlocked { goal, reason } => {
                let _ = cli_session_event_tx().send(
                    latte_agent_core::controller::ChatEvent::GoalUpdated {
                        goal: Some(goal),
                        change: "blocked".into(),
                    },
                );
                let _ =
                    cli_session_event_tx().send(latte_agent_core::controller::ChatEvent::Status {
                        message: format!(
                        "🎯 目标已停在 blocked[{}]：{} 请选择抬高轮次后 resume、缩小目标，或停止。",
                        reason.code, reason.message
                    ),
                    });
                None
            }
        }
    }

    async fn resume_goal_driver(&mut self) -> AnyResult<()> {
        if cli_pause_gate().is_paused() {
            return Ok(());
        }
        if let Some(prompt) = self.begin_next_goal_round() {
            self.turn_with_goal_driver(&prompt).await?;
        }
        Ok(())
    }

    /// 按当前 role/tier/plan_mode 重建 runner（历史整份搬过去）。
    /// `/planmode` 翻转后调用；与 `/role`、`/model` 的重建同款做法。
    async fn rebuild_runner(&mut self) -> AnyResult<()> {
        let history: Vec<Message> = self.runner.context().messages().to_vec();
        let (mut runner, rid) = build_runner(
            &self.merged,
            &self.resolver,
            &self.default_params,
            &self.role_id,
            self.tier,
            self.primary_id.as_deref(),
            &self.debug_flags,
            None,
            &std::env::current_dir()?,
            Some(self.goal_state.clone()),
            self.plan_mode,
        )
        .await?;
        for m in history {
            runner.context_mut().push(m);
        }
        self.runner = runner;
        self.role_id = rid;
        Ok(())
    }

    async fn handle_command(&mut self, line: &str) -> AnyResult<bool> {
        // Returns `Ok(true)` when the REPL should exit.
        let mut parts = line.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        let rest: Vec<&str> = parts.collect();

        match cmd {
            "/exit" | "/quit" => return Ok(true),
            "/memory" => {
                let result = self.runner.memory_command(&rest).await.map_err(anyhow::Error::msg)?;
                ui_println!("{}", result);
            }
            "/book-read" => {
                let memory = match rest.as_slice() {
                    [book, "sync"] => Some(latte_agent_core::code2book::sync_memory(&self.goal_cwd, book, false).await),
                    [book, "index"] => Some(latte_agent_core::code2book::index_memory(&self.goal_cwd, book).await),
                    [book, "recall", key] => Some(latte_agent_core::code2book::preview_memory(&self.goal_cwd, book, key).await),
                    _ => None,
                };
                if let Some(result) = memory {
                    ui_println!("{}", result.map_err(anyhow::Error::msg)?);
                    return Ok(false);
                }
                if let [book, "plan"] = rest.as_slice() {
                    let plan = latte_agent_core::code2book::reading_plan(&self.goal_cwd, book)
                        .map_err(anyhow::Error::msg)?;
                    ui_println!("{}", serde_json::to_string(&plan)?);
                    return Ok(false);
                }
                let [book, key, model, focus @ ..] = rest.as_slice() else {
                    return Err("用法：/book-read <大纲ID> <篇目key> <试读模型ID> [试读项]".into());
                };
                let focus = match focus {
                    [] => "general",
                    [name] => *name,
                    _ => return Err("一次只能选一个试读项".into()),
                };
                if focus == "auto" {
                    let plan = latte_agent_core::code2book::reading_plan(&self.goal_cwd, book)
                        .map_err(anyhow::Error::msg)?;
                    let row = plan.rows.iter().find(|r| r.key == *key)
                        .ok_or_else(|| anyhow::anyhow!("原提案没有该篇目"))?;
                    ui_println!("{}", serde_json::to_string(row)?);
                    if row.checks.is_empty() {
                        ui_println!("未安排专项，未调用模型，不代表通过。");
                    }
                    for check in &row.checks {
                        let result = latte_agent_core::code2book::focused_trial(
                            &self.goal_cwd, &self.resolver, book, key, model, check.focus,
                        ).await.map_err(anyhow::Error::msg)?;
                        ui_println!("{}", result);
                    }
                    return Ok(false);
                }
                let result = latte_agent_core::code2book::focused_trial(
                    &self.goal_cwd, &self.resolver, book, key, model, focus,
                ).await.map_err(anyhow::Error::msg)?;
                ui_println!("{}", result);
            }
            "/help" => {
                print_help();
            }
            // plan mode（只读规划模式）：无参 = 翻转；on/off 显式设定。
            // 翻转后立即重建 runner（工具收敛到只读白名单 +
            // prompt 引导段）；plan 工具提交提案后模式保持不变，
            // 等用户批准后手动 `/planmode off` 退出（与 UI 的
            // POST /api/chat/plan-mode 同语义）。
            "/planmode" => {
                let next = match rest.first().map(|s| s.trim()) {
                    Some("on") => true,
                    Some("off") => false,
                    _ => !self.plan_mode,
                };
                if next != self.plan_mode {
                    self.plan_mode = next;
                    match self.rebuild_runner().await {
                        Ok(()) => ui_println!(
                            "{}",
                            if next {
                                "[plan mode 已开启：只读探索 + plan 提交审批；/planmode off 退出]"
                            } else {
                                "[plan mode 已关闭：恢复正常工具集]"
                            }
                        ),
                        Err(e) => {
                            self.plan_mode = !next; // 回滚：状态与 runner 保持一致
                            ui_println!("plan mode 切换失败（runner 重建）：{e}");
                        }
                    }
                } else {
                    ui_println!("plan mode 当前{}", if next { "已开启" } else { "已关闭" });
                }
            }
            // 任务看板（对齐 UI 的 GET /api/tasks）。
            //
            // 只做**只读列出**：manager 的 `plan` 工具往看板提交候选、
            // `task_report` 回报结果，两者我都已接进 CLI，但用户此前
            // 完全看不到看板内容。写操作（import / dispatch / abort）
            // 牵扯派发调度，先不做——CLI 侧的价值主要是"看得见"。
            "/tasks" => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                match latte_agent_ui_server::tasks::TaskStore::load(&cwd) {
                    Ok(store) => {
                        let mut tasks = store.list();
                        if tasks.is_empty() {
                            ui_out("任务看板为空（.latte/tasks/board.json）");
                        } else {
                            // 按状态分组更好读：待办的在前。
                            tasks.sort_by(|a, b| {
                                a.state.cmp(&b.state).then(b.priority.cmp(&a.priority))
                            });
                            let mut buf = format!("任务看板（{} 项）：", tasks.len());
                            for t in tasks.iter().take(40) {
                                buf.push_str(&format!(
                                    "\n  [{}] {} — {}",
                                    t.state,
                                    t.id,
                                    first_line_brief(&t.title, 60)
                                ));
                            }
                            if tasks.len() > 40 {
                                buf.push_str(&format!("\n  …还有 {} 项", tasks.len() - 40));
                            }
                            ui_out(&buf);
                        }
                    }
                    Err(e) => ui_out(&format!("读不到任务看板：{e}")),
                }
            }
            // 会话分叉（对齐 UI 的 /api/sessions/fork）。终端里没有"多标签"
            // 概念，所以落成"导出可继续的快照"：写一个 JSONL，之后用
            // `latte-agent chat --resume <file>` 另起一个会话接着聊，
            // 当前会话不受影响。
            "/fork" => {
                let path = rest.first().map(|s| s.to_string()).unwrap_or_else(|| {
                    format!(
                        "fork-{}.jsonl",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0)
                    )
                });
                let msgs = self.runner.context().messages().to_vec();
                let n = msgs.len();
                match save_session(&path, &msgs) {
                    Ok(()) => ui_out(&format!(
                        "🍴 已分叉 {n} 条消息 → {path}\n用 `latte-agent chat --resume {path}` 继续；当前会话不受影响"
                    )),
                    Err(e) => ui_out(&format!("分叉失败：{e}")),
                }
            }
            // ── 暂停门（对齐 UI 的 ⏸/▶ 与 /api/chat/pause|resume）──
            //
            // 与 Ctrl-C 的分工：Ctrl-C 是**中止**（丢弃 future，本轮作废），
            // /pause 是**暂停**（在工具轮边界停住，不打断在飞的 HTTP，
            // /resume 后原地继续）。想停一下去改配置时用后者。
            // 分离模式下这几条已被输入线程带外拦截，走不到这里；
            // 非 TTY（管道 / e2e）没有输入线程，仍需这条兜底路径。
            "/pause" | "/resume" | "/cancel" => {
                handle_out_of_band(cmd);
                // 非 TTY 路径没有输入线程替我们投递内部唤醒事件。
                if cmd == "/resume" && split_ui().lock().is_none() {
                    self.resume_goal_driver().await?;
                }
            }
            // TTY 的 `/resume` 在输入线程里带外生效；这条内部事件只负责
            // 回到 async REPL 上下文里唤醒 goal driver，不对用户公开。
            "/__goal_resume" => {
                self.resume_goal_driver().await?;
            }
            "/stream" => {
                // 非 TTY 兜底（分离模式下已被带外拦截）。整行透传，
                // 让带外那边做统一的参数校验。
                handle_out_of_band(line.trim());
            }
            // 落盘的待办弹框（对齐 UI 的 /api/chat/pending-prompts）。
            // `.latte/pending-asks/` 一直在写（我接 ask 工具时带上了
            // 落盘归属），但 CLI 没有读回入口——进程重启后那些没答完的
            // 提问就永远看不见了。
            "/pending" => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let items =
                    latte_agent_core::pending_ask::load_for_session(&cwd, &cli_session_id());
                if items.is_empty() {
                    ui_out("没有待办弹框");
                } else {
                    let mut buf = format!("待办弹框（{} 个）：", items.len());
                    for it in &items {
                        buf.push_str(&format!(
                            "\n  {} (wf_id={})",
                            it.choice_id,
                            if it.wf_id.is_empty() { "-" } else { &it.wf_id }
                        ));
                    }
                    buf.push_str(
                        "\n注：CLI 暂不支持直接回答历史弹框，可用 /wf-resume <wf_id> 续跑触发重问",
                    );
                    ui_out(&buf);
                }
            }
            // ── workflow 操作面（对齐 UI 的 /api/workflows/*）──
            command if command == "/wf" || book_workflow_command(command).is_some() => {
                let (name, topic) = match workflow_invocation(line) {
                    Ok(args) => args,
                    Err(message) => {
                        workflow_error(message)?;
                        return Ok(false);
                    }
                };
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                cmd_run_workflow(
                    &self.merged,
                    &self.resolver,
                    &self.default_params,
                    &cwd,
                    name,
                    topic,
                )
                .await?;
            }
            "/wf-runs" => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                cmd_list_workflow_runs(&cwd);
            }
            "/wf-resume" => {
                let Some(wf_id) = rest.first() else {
                    workflow_error(format!("usage: /wf-resume <wf_id>（用 /wf-runs 列出）"))?;
                    return Ok(false);
                };
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                cmd_resume_workflow(
                    &self.merged,
                    &self.resolver,
                    &self.default_params,
                    &cwd,
                    wf_id,
                )
                .await?;
            }
            "/roles" => {
                let mut ids: Vec<&String> = self.merged.roles.keys().collect();
                ids.sort();
                // 攒成一段再输出：分离模式下每次输出都要清+重画整个
                // viewport，逐行发 51 个角色就是 51 次重绘（实测
                // `/roles` 制造了 900+ 个重绘段）。攒批后只有 1 次。
                let mut buf = format!("Available roles ({}):", ids.len());
                for id in ids {
                    if let Some(tpl) = self.merged.roles.get(id) {
                        buf.push_str(&format!(
                            "\n  {} \u{2014} {} [{}]",
                            id, tpl.name, tpl.model_tier
                        ));
                    }
                }
                ui_out(&buf);
            }
            "/role" => {
                let Some(id) = rest.first() else {
                    ui_println!("usage: /role <id>");
                    return Ok(false);
                };
                let history: Vec<Message> = self.runner.context().messages().to_vec();
                let new_tier = self.tier;
                match build_runner(
                    &self.merged,
                    &self.resolver,
                    &self.default_params,
                    id,
                    new_tier,
                    self.primary_id.as_deref(),
                    &self.debug_flags,
                    // Legacy /role switch — no HIL session.
                    None,
                    &std::env::current_dir()?,
                    Some(self.goal_state.clone()),
                    // 切角色保留 plan mode：模式是会话级状态，不随角色走。
                    self.plan_mode,
                )
                .await
                {
                    Ok((mut runner, rid)) => {
                        for m in history {
                            runner.context_mut().push(m);
                        }
                        let chain_ids: Vec<String> = runner
                            .agent()
                            .model_chain
                            .iter()
                            .map(|mc| mc.model.id.clone())
                            .collect();
                        self.runner = runner;
                        self.role_id = rid.clone();
                        ui_println!("Switched to role '{}' (tier {})", rid, self.tier.label());
                        if let Some(log) = &self.log {
                            log.info(
                                "switch role",
                                &[
                                    ("role", rid.clone()),
                                    ("tier", self.tier.label().to_string()),
                                    ("chain", chain_ids.join(" → ")),
                                ],
                            );
                        }
                    }
                    Err(e) => {
                        if let Some(log) = &self.log {
                            log.error("switch role failed", &[("error", e.to_string())]);
                        }
                        ui_println!("error: {}", e)
                    }
                }
            }
            "/model" => {
                let Some(t) = rest.first() else {
                    ui_println!("usage: /model <premium|standard|budget>");
                    return Ok(false);
                };
                match parse_tier(t) {
                    Ok(new_tier) => {
                        let role_id = self.role_id.clone();
                        let history: Vec<Message> = self.runner.context().messages().to_vec();
                        match build_runner(
                            &self.merged,
                            &self.resolver,
                            &self.default_params,
                            &role_id,
                            new_tier,
                            self.primary_id.as_deref(),
                            &self.debug_flags,
                            // Legacy /model switch — no HIL session.
                            None,
                            &std::env::current_dir()?,
                            Some(self.goal_state.clone()),
                            self.plan_mode,
                        )
                        .await
                        {
                            Ok((mut runner, _)) => {
                                for m in history {
                                    runner.context_mut().push(m);
                                }
                                let chain_ids: Vec<String> = runner
                                    .agent()
                                    .model_chain
                                    .iter()
                                    .map(|mc| mc.model.id.clone())
                                    .collect();
                                self.runner = runner;
                                self.tier = new_tier;
                                ui_println!("Switched to tier {}", self.tier.label());
                                if let Some(log) = &self.log {
                                    log.info(
                                        "switch tier",
                                        &[
                                            ("role", self.role_id.clone()),
                                            ("tier", new_tier.label().to_string()),
                                            ("chain", chain_ids.join(" → ")),
                                        ],
                                    );
                                }
                            }
                            Err(e) => {
                                if let Some(log) = &self.log {
                                    log.error("switch tier failed", &[("error", e.to_string())]);
                                }
                                ui_println!("error: {}", e)
                            }
                        }
                    }
                    Err(e) => {
                        if let Some(log) = &self.log {
                            log.warn("invalid tier", &[("input", t.to_string())]);
                            log.error("invalid tier", &[("error", e.to_string())]);
                        }
                        ui_println!("error: {}", e);
                    }
                }
            }
            "/clear" => {
                self.runner.context_mut().clear();
                self.last_response = None;
                // advisor 宿主状态也要清：`last_user_input` 是审查 prompt
                // 的「主诉求」基准，残留会让清空后的第一次审查拿**上一个
                // 话题**当准绳；未消费的 hint 会串到新话题上。
                {
                    let host = cli_advisor_host();
                    host.last_input.lock().clear();
                    host.hints.lock().clear();
                }
                ui_println!("Context cleared.");
            }
            "/save" => {
                let Some(path) = rest.first() else {
                    ui_println!("usage: /save <file>");
                    return Ok(false);
                };
                let n = self.runner.context().messages().len();
                save_session(path, self.runner.context().messages())?;
                ui_println!("Saved {} messages to {}", n, path);
            }
            "/load" => {
                let Some(path) = rest.first() else {
                    ui_println!("usage: /load <file>");
                    return Ok(false);
                };
                let msgs = load_session(path)?;
                self.runner.context_mut().clear();
                for m in msgs {
                    self.runner.context_mut().push(m);
                }
                ui_println!(
                    "Loaded {} messages from {}",
                    self.runner.context().messages().len(),
                    path
                );
            }
            "/history" => {
                let msgs = self.runner.context().messages();
                if msgs.is_empty() {
                    ui_println!("(no messages)");
                } else {
                    // 同上：长会话里 /history 会有几十行。
                    let mut buf = String::new();
                    for (i, m) in msgs.iter().enumerate() {
                        let preview: String = m.as_text().chars().take(80).collect();
                        if !buf.is_empty() {
                            buf.push('\n');
                        }
                        buf.push_str(&format!("{:>3} [{:?}] {}", i, m.role, preview));
                    }
                    ui_out(&buf);
                }
            }
            "/status" => {
                let chain: Vec<String> = self
                    .runner
                    .agent()
                    .model_chain
                    .iter()
                    .map(|mc| mc.model.id.clone())
                    .collect();
                let primary = chain.first().map(String::as_str).unwrap_or("?");
                let usage = self.runner.total_usage();
                let ctx_msgs = self.runner.context().messages().len();
                ui_println!(
                    "role    : {}\n\
                     tier    : {}\n\
                     model   : {}\n\
                     chain   : {}\n\
                     tokens  : {} (session)\n\
                     context : {} messages",
                    self.role_id,
                    self.tier.label(),
                    primary,
                    if chain.is_empty() {
                        "(empty)".to_string()
                    } else {
                        chain.join(" → ")
                    },
                    usage.summary(),
                    ctx_msgs,
                );
            }
            "/tools" => {
                let role = self.merged.roles.get(&self.role_id);
                let tools: Vec<String> = role.map(|r| r.tools.clone()).unwrap_or_default();
                if tools.is_empty() {
                    ui_println!("role '{}' has no tools configured", self.role_id);
                } else {
                    // 同 /roles：攒批，避免逐行重绘。
                    let mut buf = format!("role '{}' tools ({}):", self.role_id, tools.len());
                    for t in &tools {
                        buf.push_str(&format!("\n  - {t}"));
                    }
                    ui_out(&buf);
                    ui_println!(
                        "\nFormat: <tool_call>{} {{\"arg\": \"value\"}}</tool_call>",
                        tools.first().map(String::as_str).unwrap_or("name")
                    );
                }
            }
            other => {
                ui_println!("unknown command: {} (try /help)", other);
            }
        }
        Ok(false)
    }
}

/// Build a fresh `AgentRunner` for the named role at the given tier.
/// If `primary_id` is `Some`, the named model becomes the head of the
/// chain (skipping tier resolution) — used by the `-m` / `--model-id`
/// CLI flag. Returns the runner and the canonical role id.
async fn build_runner(
    merged: &AgentConfig,
    resolver: &ModelResolver,
    default_params: &GenerateParams,
    role_id: &str,
    tier: ModelTier,
    primary_id: Option<&str>,
    debug_flags: &super::DebugFlags,
    // Optional session arc forwarded from `run_hil_chat` so the
    // per-specialist `ask_human` tool can pause the shared
    // SessionManager when a specialist needs human input. The
    // legacy single-role REPL paths pass `None` — `ask_human` is
    // a HIL-only feature (manager doesn't need it; it delegates
    // instead).
    session: Option<Arc<tokio::sync::Mutex<latte_agent_core::session::SessionManager>>>,
    // Working directory the runner should treat as ground truth for
    // system-prompt env injection (matches the process's actual cwd).
    cwd: &std::path::Path,
    // `Some` 表示宿主具备 goal round driver；`None` 时即使角色 allowlist
    // 声明了 `goal` 也不能注册，否则工具会承诺一个不存在的自动续跑器。
    goal_state: Option<latte_agent_core::goal::SharedGoal>,
    // plan mode（只读规划模式）：true 时角色 allowlist 收敛到只读
    // 白名单（`plan_mode_filter_tools`），并往 system prompt 追加
    // 只读引导段。与 controller 的 build_runner 同款语义。
    plan_mode: bool,
) -> AnyResult<(AgentRunner, String)> {
    let template = merged
        .roles
        .get(role_id)
        .ok_or_else(|| format!("role '{}' not found", role_id))?
        .clone();
    let mut role = template.resolve(default_params).await?;
    if plan_mode {
        role.allowed_tools =
            latte_agent_core::controller::plan_mode_filter_tools(&role.allowed_tools);
        role.system_prompt
            .push_str(latte_agent_core::controller::PLAN_MODE_PROMPT);
    }
    let models = if let Some(id) = primary_id {
        // `-m` flag: pin the head of the chain to a specific model
        // (matched by `id` first, then by `name` case-insensitive, so
        // `-m DeepSeek-v4-flash` and `-m deepseek-v4-flash` both
        // work). If the model is unknown or has no `api_key`, surface
        // the error here — never fall through to a different model
        // silently, since the operator asked for this one explicitly.
        let mut chain = Vec::with_capacity(1 + role.model_chain.len());
        chain.push(
            resolver
                .resolve_id_or_name(id)
                .map_err(|e| format!("{}", e))?,
        );
        // Append the role's declared fallback chain (which already
        // includes any global-only models injected by
        // `config_layer::load`).
        for cid in &role.model_chain {
            if chain.iter().any(|m| m.name == *cid) {
                continue;
            }
            if let Ok(m) = resolver.build_model(cid) {
                chain.push(m);
            }
        }
        chain
    } else {
        resolver.resolve_chain(&role.id, tier, &role.model_chain)?
    };
    if models.is_empty() {
        return Err(format!(
            "no usable model for role '{}' (tier {})",
            role_id,
            tier.label()
        )
        .into());
    }
    if !role.allowed_tools.is_empty() {
        // Append a tool-usage section to the system prompt so the
        // model knows it can call tools and how. The model emits
        // `<tool_call>name {"arg": ...}</tool_call>` and `AgentRunner`
        // parses that to drive `tool_manager.execute`.
        let mut prompt = tool_usage_prompt(&role.allowed_tools);
        // If the role can dispatch subtasks to specialist agents,
        // describe the delegate tool so the model knows to use it.
        if role_id == "manager" {
            prompt.push_str(&DELEGATE_TOOL_HINT);
        }
        prompt.push_str(&latte_agent_core::ground_truth::ground_truth_block(cwd));
        role.system_prompt.push_str(&prompt);
    } else {
        // No tools but still inject the env so the model sees real cwd
        // / host and doesn't hallucinate paths on direct-answer turns.
        role.system_prompt
            .push_str(&latte_agent_core::ground_truth::ground_truth_block(cwd));
    }
    let agent = Agent::new_with_chain(
        role_id.to_string(),
        role.clone(),
        models,
        default_params.clone(),
    )?;
    // Use the canonical session_id (from the ChatLog file stem in chat,
    // synthesized for discuss) — NOT the role_id. The role_id is what
    // each runner does, but the session_id is what groups every
    // TraceMeta emitted in this session so chat log / trace JSONL /
    // session idx all share the same stem per spec §9.
    let sink = super::build_debug_sink(&debug_flags.session_id, debug_flags);
    let hooks = super::build_debug_hooks(debug_flags);
    // with_session_id flows into every TraceMeta the runner emits —
    // without this the emitted events default to `session_id = ""`
    // and the JsonlSink / IndexSink records can't be cross-referenced
    // back to the chat log or session directory.
    let with_session = |r: AgentRunner| r.with_session_id(debug_flags.session_id.clone());
    let runner = if !role.allowed_tools.is_empty() {
        let tm = latte_agent_core::controller::build_tool_manager_at(cwd, &role.allowed_tools)
            .await
            .map_err(|e| format!("tool setup failed: {}", e))?;
        // Register the delegate tool so the manager can dispatch
        // subtasks to specialist agents.
        //
        // 门槛对齐 UI：controller 只给 `allowed_tools` 里声明了
        // `delegate` 的角色注册。CLI 此前是**无条件**注册——任何角色
        // （programmer / reviewer …）都能派活给别人，绕过了角色配置里
        // 刻意收紧的权限边界，而同一个角色在 UI 里根本没有这个工具。
        if role.allowed_tools.iter().any(|t| t == "delegate") {
            register_delegate_tool(
                &tm,
                Arc::new(merged.clone()),
                Arc::new(resolver.clone()),
                default_params.clone(),
                Arc::new(Semaphore::new(
                    std::env::var("LATTE_AGENT_DELEGATE_CONCURRENCY")
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(DEFAULT_DELEGATE_CONCURRENCY),
                )),
                // Per-model timeout is resolved inside the closure after
                // the specialist's model chain is known (model.timeout_secs
                // > env > DEFAULT_DELEGATE_TIMEOUT_SECS). The env value
                // is captured once here since the env doesn't change at
                // runtime.
                std::env::var("LATTE_AGENT_DELEGATE_TIMEOUT_SECS")
                    .ok()
                    .and_then(|s| s.parse().ok()),
                // Pass the manager's real sink through — without this every
                // specialist's HookFired / ToolExec / TurnEnd event was
                // emitted to NullSink and never reached stdout / jsonl /
                // the session index. The ScopedSink inside the delegate
                // handler wraps this so specialist events get the right
                // `role` field for the trace consumer.
                Arc::clone(&sink),
                cli_session_event_tx().clone(),
            )
            .await
            .map_err(|e| format!("delegate tool setup failed: {}", e))?;
        }
        // Register the `workflow` tool for roles that declare it
        // (manager). The controller/UI path already did this; the REPL
        // path was missing it, so a REPL manager could never run named
        // workflows even though its prompt told it to.
        if role.allowed_tools.iter().any(|t| t == "workflow") {
            register_workflow_tool(
                &tm,
                Arc::new(merged.clone()),
                Arc::new(resolver.clone()),
                default_params.clone(),
                cwd,
                role_id,
            )
            .await
            .map_err(|e| format!("workflow tool setup failed: {}", e))?;
        }
        // 顶层 `ask`（选择题）对齐 UI：controller 路径给每个声明了
        // `ask` 的角色注册 core 版 ask 工具，REPL 路径此前完全没有
        // ——同一个角色（tutor / manager）在 UI 里能弹选择题，在 chat
        // 里调 `ask` 直接 ToolNotFound。
        //
        // 用 fire-and-forget（`blocking = None`），与 controller 顶层
        // turn 的语义一致：结束本轮、答案作为下一条 user 消息回喂。
        // 阻塞版只属于 workflow / delegate 的子代理（它们等得起）。
        // 落盘归属 `(cwd, session_id)` 同样对齐：进程重启后
        // `.latte/pending-asks/` 能把待办弹框补回来。
        if role.allowed_tools.iter().any(|t| t == "ask") {
            latte_agent_core::controller::register_ask_tool(
                &tm,
                cli_session_event_tx().clone(),
                role_id.to_string(),
                None,
                Some((cwd.to_path_buf(), cli_session_id())),
                Some(cwd.to_path_buf()),
            )
            .map_err(|e| format!("ask tool setup failed: {}", e))?;
        }
        // `plan` / `task_report` 对齐 UI：controller 给声明了它们的角色
        // （manager 两个都声明了）注册，REPL 路径此前完全没有——manager
        // 的 prompt 教它用 `plan` 提交任务候选、用 `task_report` 回报看板
        // 结果，在 chat 里调用却是 ToolNotFound。
        if role.allowed_tools.iter().any(|t| t == "plan") {
            latte_agent_core::controller::register_plan_tool(
                &tm,
                cli_session_event_tx().clone(),
                role_id.to_string(),
                Arc::new(parking_lot::RwLock::new(
                    latte_agent_core::controller::PlanStage::Normal,
                )),
                cwd,
                cli_session_id(),
            )
            .map_err(|e| format!("plan tool setup failed: {}", e))?;
        }
        if role.allowed_tools.iter().any(|t| t == "task_report") {
            latte_agent_core::controller::register_task_report_tool(
                &tm,
                cli_session_event_tx().clone(),
                role_id.to_string(),
            )
            .map_err(|e| format!("task_report tool setup failed: {}", e))?;
        }
        // `todo` 对齐 UI：controller 给声明了它的角色注册**有状态会话级**
        // 包装版（覆盖 builtin pool 的纯函数版），REPL 路径此前完全没有。
        if role.allowed_tools.iter().any(|t| t == "todo") {
            latte_agent_core::controller::register_todo_tool(
                &tm,
                cli_session_event_tx().clone(),
                role_id.to_string(),
                cli_todo_state(),
                None,
            )
            .map_err(|e| format!("todo tool setup failed: {}", e))?;
        }
        // `goal` 对齐 UI：这是跨 turn 的完成契约，状态按 CLI 会话共享，
        // 并在每次 mutation 后落盘到 `.latte/goals/<session>.json`。
        // 只给角色 allowlist 明确声明了该工具的 runner 注册，避免把
        // manager-only 能力泄露给其它角色。
        if let (true, Some(goal_state)) =
            (role.allowed_tools.iter().any(|t| t == "goal"), goal_state)
        {
            latte_agent_core::controller::register_goal_tool(
                &tm,
                cli_session_event_tx().clone(),
                role_id.to_string(),
                goal_state,
                Some((cwd.to_path_buf(), cli_session_id())),
                None,
            )
            .map_err(|e| format!("goal tool setup failed: {}", e))?;
        }
        // `generate_image` 对齐 UI（已是 pub，无需改可见性）。
        if role.allowed_tools.iter().any(|t| t == "generate_image") {
            latte_agent_core::image_gen::register_generate_image_tool(
                &tm,
                merged,
                cli_session_event_tx().clone(),
                cwd.to_path_buf(),
                role_id.to_string(),
            )
            .map_err(|e| format!("generate_image tool setup failed: {}", e))?;
        }
        // HIL v1.1 phase 6: wire the `ask_human` tool for every
        // non-manager role. The tool pauses the shared session
        // when a specialist needs clarification, surfacing the
        // question to the human via the REPL. The manager doesn't
        // need `ask_human` (it delegates to specialists instead),
        // and legacy single-role REPL paths pass `session = None`
        // so this block is a no-op outside HIL.
        if role_id != "manager" {
            if let Some(session_arc) = session.clone() {
                register_ask_human_tool(&tm, session_arc, role_id.to_string());
            }
        }
        let mut runner = AgentRunner::new_with_tools(agent, tm)
            .with_sink(cli_top_level_sink(&sink))
            .with_hooks(Arc::clone(&hooks))
            // 顶层 turn 也过暂停门，否则 /pause 只能停 workflow 里的
            // 子代理，停不了 manager 自己的工具轮。
            .with_agent_pause_gate(cli_pause_gate())
            // 流式开关（/stream）：共享 AtomicBool，运行中改也生效。
            .with_stream_mode(cli_stream_mode())
            .with_role(role_id);
        // 会话级 todo 状态：TodoTracker 运行中纠偏（对齐 controller
        // build_runner——只装给声明了 todo 工具的角色）。
        if role.allowed_tools.iter().any(|t| t == "todo") {
            runner = runner.with_todo_state(cli_todo_state());
        }
        with_session(runner)
    } else {
        with_session(
            AgentRunner::new(agent)
                .with_sink(cli_top_level_sink(&sink))
                .with_hooks(Arc::clone(&hooks))
                .with_agent_pause_gate(cli_pause_gate())
                .with_stream_mode(cli_stream_mode())
                .with_role(role_id),
        )
    };
    let mut runner = if primary_id.is_none() {
        runner.with_model_hot_reload(Arc::new(resolver.clone()), tier, role.model_chain.clone())
    } else {
        runner
    };
    runner.set_request_budget(latte_agent_core::workflow::top_level_request_budget());
    Ok((runner, role_id.to_string()))
}

/// Build a tool manager that exposes only the names in `allowed`.
/// Must run inside an async context (we are called from
/// `build_runner`, which is invoked from `#[tokio::main]`).
/// `ToolManager::register_package` is async, so we `await` directly
/// rather than spinning up a second runtime.
pub async fn build_tool_manager(
    allowed: &[String],
) -> Result<Arc<dyn latte_rs_agent_tools::types::ToolManager>, Box<dyn std::error::Error>> {
    // 委托给 core，不要在这里另建一份。
    //
    // 这里原来是一份「create_tool_manager + register_package + allowlist 过滤」
    // 的复制品，漏掉了 core 版里的三件事：
    //   1. `enrich_tool_for_model` —— `read` 的 `paths` 批量入口、以及
    //      `prompts/tools/*.md`（read/bash/code_graph/… 的模型侧说明）
    //      全靠它拼进 tool description；
    //   2. `code_graph_tool()` 的注册 —— CLI 里这个工具压根不存在；
    //   3. `FULL_TOOL_POOL` 的初始化 —— `request_tool` 靠它查被 allowlist
    //      过滤掉的工具定义。
    // 实测（chat -r programmer 读 3 个头文件）：走这份复制品时模型发出 3 个
    // 单目标 `{"path":…}`，因为它看到的 schema 里根本没有 `paths`。
    latte_agent_core::controller::build_tool_manager(allowed)
        .await
        .map_err(|e| -> Box<dyn std::error::Error> { e.to_string().into() })
}

/// 拉起 CLI 的 advisor 监察（幂等，进程内只跑一份）。
///
/// 与 UI（`sessions.rs`）同构：`AdvisorReviewEngine` + watchdog 笔记 +
/// review 设置 + 给 advisor 自己分配一个 subsession sink（每次 review
/// 的模型往返落 `<cli-sessions>/<sid>/advisor-<micros>.jsonl`）。
/// 配置关掉 advisor 时直接不拉。
fn ensure_cli_advisor_monitor(
    merged: &AgentConfig,
    resolver: &ModelResolver,
    default_params: GenerateParams,
    cwd: &Path,
    watched_role: &str,
) -> bool {
    use latte_agent_core::advisor_monitor::{
        AdvisorMonitor, AdvisorMonitorConfig, AdvisorReviewEngine,
    };
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    let cfg = AdvisorMonitorConfig {
        enabled: merged.advisor.enabled(),
        review_settings: merged.advisor.review_settings(),
        ..AdvisorMonitorConfig::default()
    };
    if !cfg.enabled || STARTED.set(()).is_err() {
        return false;
    }
    let engine = AdvisorReviewEngine::new(
        Arc::new(merged.clone()),
        Arc::new(resolver.clone()),
        default_params,
    )
    .with_watchdog_notes(cwd.to_path_buf(), cfg.watchdog_notes)
    .with_review_settings(cfg.review_settings);
    let (_sub_id, sink) = cli_subsession_store().create(&cli_session_id(), "advisor");
    let engine = engine.with_subsession_sink(sink);
    AdvisorMonitor::spawn_on_host(cli_advisor_host(), cfg, engine, watched_role.to_string());
    true
}

/// 顶层 runner 的 sink：既有的 trace sink（CliRenderer / jsonl / index）
/// **并上** `ChatEventTraceSink`。
///
/// 后者把 TraceSink 事件转成 `ChatEvent` 送进会话级通道，供 advisor
/// monitor 消费。这样接的好处是渲染路径完全不动——`CliRenderer` 照旧
/// 从 TraceSink 拿事件，monitor 从 broadcast 拿，谁也不用改。
fn cli_top_level_sink(
    base: &Arc<dyn latte_agent_core::trace::TraceSink>,
) -> Arc<dyn latte_agent_core::trace::TraceSink> {
    Arc::new(latte_agent_core::trace::FanOutSink::new(vec![
        Arc::clone(base),
        Arc::new(latte_agent_core::controller::ChatEventTraceSink {
            event_tx: cli_session_event_tx().clone(),
            // 顶层角色不属于任何 subsession。
            sub_id: None,
        }),
    ]))
}

/// CLI REPL 作为 advisor 监察的宿主。
///
/// 修的是：`AdvisorMonitor` 原来只由 `ChatController::spawn` 拉起，而
/// chat 不走 controller，于是顶层 turn 完全没有 advisor 监察——
/// intervene/warn 气泡、派单路由审查、以及全部确定性检测器（D3 文件
/// 不存在连击、D8 串行 delegate…）在 chat 里一个都不跑，同一个会话
/// 在 UI 里跑就有。
///
/// 事件来源不需要改 REPL 的渲染路径：`ChatEventTraceSink` 挂在顶层
/// runner 的 sink fanout 上，把 TraceSink 事件转成 ChatEvent 送进会话
/// 级通道，`CliRenderer` 照旧从 TraceSink 渲染，两者互不干扰。
struct CliAdvisorHost {
    /// monitor 注入的纠正提示。REPL 主循环在下一轮取走，拼进用户输入前。
    hints: Arc<parking_lot::Mutex<Vec<String>>>,
    /// 最近一条用户输入，作为「主诉求」喂给审查 prompt。
    last_input: Arc<parking_lot::Mutex<String>>,
    /// terminate 裁决时置位；REPL 在轮次边界检查。
    cancel: Arc<std::sync::atomic::AtomicBool>,
}

impl latte_agent_core::advisor_monitor::AdvisorHost for CliAdvisorHost {
    fn subscribe(
        &self,
    ) -> tokio::sync::broadcast::Receiver<latte_agent_core::controller::ChatEvent> {
        cli_session_event_tx().subscribe()
    }
    fn event_sender(
        &self,
    ) -> tokio::sync::broadcast::Sender<latte_agent_core::controller::ChatEvent> {
        cli_session_event_tx().clone()
    }
    fn advisor_hint(&self, text: &str) {
        self.hints.lock().push(text.to_string());
    }
    fn last_user_input(&self) -> String {
        self.last_input.lock().clone()
    }
    fn request_cancel_turn(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        // CLI 没有 controller 的 input 通道要唤醒：置标志即可，
        // REPL 在轮次边界读它。
        self.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async {})
    }
}

/// 进程级单例：REPL 主循环与 monitor 共享同一份 hint / 输入 / 取消状态。
fn cli_advisor_host() -> Arc<CliAdvisorHost> {
    static HOST: std::sync::OnceLock<Arc<CliAdvisorHost>> = std::sync::OnceLock::new();
    HOST.get_or_init(|| {
        Arc::new(CliAdvisorHost {
            hints: Arc::new(parking_lot::Mutex::new(Vec::new())),
            last_input: Arc::new(parking_lot::Mutex::new(String::new())),
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    })
    .clone()
}

/// 进程级共享的分离式屏幕。
///
/// 必须共享：REPL 用它读输入，事件消费者用它把历史行推进 scrollback，
/// ask 选择器两样都用。如果消费者绕过它直接 `eprintln!`，输出会覆盖在
/// 输入行上——"分离"就白做了。
///
/// `None` = 非 TTY（管道 / 重定向 / e2e），全部调用点退回纯文本路径。
fn split_ui() -> &'static parking_lot::Mutex<Option<super::split_screen::SplitScreen>> {
    static UI: std::sync::OnceLock<parking_lot::Mutex<Option<super::split_screen::SplitScreen>>> =
        std::sync::OnceLock::new();
    UI.get_or_init(|| parking_lot::Mutex::new(None))
}

/// 当前活动的简报 + 起始时刻，供状态行显示"在干什么 · 干了多久"。
///
/// 分开存而不是把耗时直接写进 `ui_status`：耗时要每秒变，但事件只在
/// step/delegate 边界到达。所以事件只更新"在干什么"，另有一个定时任务
/// 负责把秒数刷上去。
fn ui_activity() -> &'static parking_lot::Mutex<Option<(String, std::time::Instant)>> {
    static A: std::sync::OnceLock<parking_lot::Mutex<Option<(String, std::time::Instant)>>> =
        std::sync::OnceLock::new();
    A.get_or_init(|| parking_lot::Mutex::new(None))
}

/// 设置当前活动（`None` = 空闲，清空状态行）。
fn ui_set_activity(label: Option<&str>) {
    let mut g = ui_activity().lock();
    match label {
        Some(l) => *g = Some((l.to_string(), std::time::Instant::now())),
        None => {
            *g = None;
            drop(g);
            ui_status("");
        }
    }
}

/// 起一个每秒刷状态行的任务（幂等，进程内只跑一份）。
///
/// 只在分离模式下有意义：非 TTY 时 `ui_status` 是空操作，任务空转但
/// 无副作用（每秒一次，可忽略）。
fn spawn_ui_status_ticker() {
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let snapshot = ui_activity().lock().clone();
            if let Some((label, started)) = snapshot {
                let secs = started.elapsed().as_secs();
                ui_status(&format!("⚙ {label} · {secs}s"));
            }
        }
    });
}

/// 退出分离模式并恢复终端（幂等）。
///
/// **必须显式调用**：`SplitScreen` 存在 `static` 里，而 Rust 的 static
/// 永不 drop——靠 `Drop for SplitScreen` 恢复终端是不成立的。不调它的
/// 后果是 `latte-agent chat` 退出后用户的终端留在 raw mode（无回显，
/// 只能盲敲 `reset`）+ bracketed paste 未关。实机在伪终端里抓到过：
/// `?2004h` 有、`?2004l` 没有。
fn ui_leave() {
    if let Some(mut ui) = split_ui().lock().take() {
        ui.leave();
    }
}

/// 作用域守卫：REPL 无论正常退出、`?` 早退还是 panic，都恢复终端。
///
/// 是**局部变量**而非 static，所以 Drop 一定会跑——这正是 `static` 做
/// 不到的那一点。
struct UiGuard;

impl Drop for UiGuard {
    fn drop(&mut self) {
        ui_leave();
    }
}

/// 当前是否有 turn 在跑。输入线程据此决定 Ctrl-C 的语义：
/// 跑着 → 中止本轮；空闲 → 只清输入行。
fn turn_in_flight() -> &'static std::sync::atomic::AtomicBool {
    static F: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    &F
}

/// 本轮取消请求。Ctrl-C（turn 进行中）置位，`turn()` 轮询到即 abort。
fn turn_cancel_flag() -> &'static std::sync::atomic::AtomicBool {
    static F: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    &F
}

/// 交互输出（斜杠命令的回显、响应正文）：分离模式走历史区，非 TTY
/// 退回 **stdout** 的 `println!`。
///
/// 与 [`ui_emit`] 的区别只在降级目标：后台事件原本是 `eprintln!`（stderr），
/// 命令输出原本是 `println!`（stdout），而 CLI 侧 e2e 断言的是 stdout。
/// 混用会让 `/roles`、`/history` 这类输出跑到 stderr 上，测试看不见。
fn ui_out(text: &str) {
    let mut g = split_ui().lock();
    match g.as_mut() {
        Some(ui) => ui.emit(text),
        None => println!("{text}"),
    }
}

/// 把一行输出交给分离式屏幕；非 TTY 时退回 `eprintln!`。
///
/// 所有后台事件的输出都必须走这里，不要直接 `eprintln!`。
fn ui_emit(text: &str) {
    let mut g = split_ui().lock();
    match g.as_mut() {
        Some(ui) => ui.emit(text),
        None => eprintln!("{text}"),
    }
}

/// 更新状态行（仅分离模式有效；非 TTY 时静默丢弃——它是易失信息，
/// 塞进被 grep 的 stdout 只会污染 e2e 断言）。
fn ui_status(text: &str) {
    if let Some(ui) = split_ui().lock().as_mut() {
        ui.set_status(text);
    }
}

/// 取首行并按**字符**（非字节）截断，用于事件行的简报。
/// 按字节切会把多字节字符切一半 panic —— 任务描述基本都是中文。
fn first_line_brief(s: &str, max_chars: usize) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    if line.chars().count() <= max_chars {
        return line.to_string();
    }
    let head: String = line.chars().take(max_chars).collect();
    format!("{head}…")
}

/// CLI REPL 的**会话级**事件通道，对齐 UI 的"每 session 一个 broadcast"。
///
/// `latte-agent chat` 一个进程就是一个会话，所以进程级单例与 UI 的
/// per-session 通道语义等价。首次取用时顺带把终端事件消费者拉起来
/// （渲染进度 + 让阻塞式 `ask` 可回答）。
///
/// 为什么不再每次 workflow 建一个通道：`choice::register` /
/// `register_prompt` 会把 sender 克隆存进挂起表，未回答的挂起项让通道
/// 永不关闭。此前 per-run 通道要靠"有界等待 + abort"兜底才不死锁；
/// 会话级通道活到进程结束，根本不需要收尾，那类死锁不可能发生。
fn cli_session_event_tx(
) -> &'static tokio::sync::broadcast::Sender<latte_agent_core::controller::ChatEvent> {
    static TX: std::sync::OnceLock<
        tokio::sync::broadcast::Sender<latte_agent_core::controller::ChatEvent>,
    > = std::sync::OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = tokio::sync::broadcast::channel(256);
        // 消费者随进程存活；REPL 退出即进程退出，无需回收。
        spawn_cli_workflow_event_consumer_with(rx, terminal_ask_answerer());
        latte_agent_core::billing::forward_to(tx.clone());
        // 自动暂停（模型全链不可用）必须让 chat 用户看见：此前 CLI 的 pause gate
        // 没挂 on_change，runner 自动暂停后终端一片安静（实测 LAT-110：静默挂起
        // 45 分钟，用户以为卡死）。对齐 UI 的 `ChatController::new`。
        {
            let tx2 = tx.clone();
            let gate = cli_pause_gate();
            let gate2 = gate.clone();
            // /pause、/resume 由带外处理自己打印；这里只转发引擎发起的暂停与其恢复。
            let auto = Arc::new(std::sync::atomic::AtomicBool::new(false));
            gate.on_change(move |paused| {
                use std::sync::atomic::Ordering;
                let ev = if paused {
                    let reason = gate2
                        .pause_reason()
                        .filter(|r| !r.is_empty())
                        .unwrap_or_else(|| "session 已暂停".into());
                    if reason.starts_with("用户手动暂停") {
                        return;
                    }
                    auto.store(true, Ordering::SeqCst);
                    latte_agent_core::controller::ChatEvent::Paused { reason }
                } else {
                    if !auto.swap(false, Ordering::SeqCst) {
                        return;
                    }
                    latte_agent_core::controller::ChatEvent::Resumed
                };
                let _ = tx2.send(ev);
            });
        }
        tx
    })
}

/// CLI 会话 id：`ask` 的落盘补发（`.latte/pending-asks/`）按
/// `(cwd, session_id)` 归属，UI 侧用真实 session id，CLI 用进程 id
/// 保证同一次运行内稳定、跨运行不串。
fn cli_session_id() -> String {
    format!("cli-{}", std::process::id())
}

/// CLI 会话级 todo 状态（对齐 UI 侧 `ChatController::todo_state`）：
/// todo 工具 handler 读写，runner 的 TodoTracker 只读做运行中纠偏。
/// 进程级 OnceLock = 一次 REPL 运行一份。
fn cli_todo_state() -> latte_agent_core::todo::SharedTodoState {
    static STATE: std::sync::OnceLock<latte_agent_core::todo::SharedTodoState> =
        std::sync::OnceLock::new();
    STATE
        .get_or_init(latte_agent_core::todo::new_shared_todo_state)
        .clone()
}

/// CLI 会话级 goal 状态。与 todo 一样，角色切换或重建 runner 时仍须
/// 看到同一个完成契约；具体状态落盘由 `register_goal_tool` 负责。
fn cli_goal_state() -> latte_agent_core::goal::SharedGoal {
    static STATE: std::sync::OnceLock<latte_agent_core::goal::SharedGoal> =
        std::sync::OnceLock::new();
    STATE
        .get_or_init(latte_agent_core::goal::new_shared_goal)
        .clone()
}

/// CLI REPL 的子会话存储，对齐 UI 的 `b.subsession_store`。
///
/// UI 落 `<cwd>/.latte/ui-sessions/`；CLI 落 `<cwd>/.latte/cli-sessions/`
/// ——刻意分开：`ui-sessions` 是 UI 的 session 索引根，混进 CLI 的记录
/// 会让 UI 侧列出不存在的会话。两边都能被 `latte-agent debug` 系列读到。
///
/// 没有这个的后果（原状）：CLI 跑 workflow 时每个 specialist 的完整
/// 子会话日志（prompt / 模型往返 / 工具调用）**一条都不落盘**，
/// `latte-agent debug session|trace|tokens` 对 CLI 的 workflow 全瞎，
/// 而同一个 workflow 在 UI 里跑就有完整记录。
fn cli_subsession_store() -> Arc<latte_agent_core::subsession::SubsessionStore> {
    static STORE: std::sync::OnceLock<Arc<latte_agent_core::subsession::SubsessionStore>> =
        std::sync::OnceLock::new();
    STORE
        .get_or_init(|| {
            let base = std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(".latte")
                .join("cli-sessions");
            Arc::new(latte_agent_core::subsession::SubsessionStore::with_persistence(base))
        })
        .clone()
}

/// 建 CLI REPL 用的 [`WorkflowRunContext`]，挂在会话级事件通道上。
pub(super) fn cli_workflow_ctx(
    merged: Arc<AgentConfig>,
    resolver: Arc<ModelResolver>,
    default_params: GenerateParams,
    cwd: PathBuf,
) -> latte_agent_core::workflow::WorkflowRunContext {
    cli_workflow_ctx_on(
        merged,
        resolver,
        default_params,
        cwd,
        cli_session_event_tx().clone(),
    )
}

fn cli_workflow_ctx_on(
    merged: Arc<AgentConfig>,
    resolver: Arc<ModelResolver>,
    default_params: GenerateParams,
    cwd: PathBuf,
    event_tx: tokio::sync::broadcast::Sender<latte_agent_core::controller::ChatEvent>,
) -> latte_agent_core::workflow::WorkflowRunContext {
    let merged_for_advisor = merged.clone();
    latte_agent_core::workflow::WorkflowRunContext {
        merged,
        resolver,
        default_params,
        cwd,
        artifact_paths: None,
        event_tx,
        cancel_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        turn_cancel_flag: None,
        // 会话级暂停门（/pause /resume）。原来是 None——chat 里完全没有
        // 暂停能力，跑一半的 workflow 只能 Ctrl-C 整个中止。
        agent_pause_gate: Some(cli_pause_gate()),
        depth: 0,
        // 顶层 run：自己就是嵌套链的根。
        root_wf_id: None,
        // 对齐 UI（tasks.rs 的 workflow ctx）：分派建 subsession、过
        // advisor gate。原状是两个都 None，导致同一个 workflow 在 chat
        // 里跑**没有子会话日志、也不过 advisor 的返回审查**——UI 里
        // 会被 intervene 打回重做的产出，chat 里直接放行。
        subsession_store: Some(cli_subsession_store()),
        session_id: Some(cli_session_id()),
        advisor_gate: latte_agent_core::advisor_monitor::AdvisorMonitorConfig {
            enabled: merged_for_advisor.advisor.enabled(),
            review_settings: merged_for_advisor.advisor.review_settings(),
            ..latte_agent_core::advisor_monitor::AdvisorMonitorConfig::default()
        }
        .runner_gate(),
        // intervene 暂停门（v4 起休眠，UI 侧也常为 None）：CLI 无
        // session 级门，保持 None 与 UI 的休眠语义一致。
        advisor_pause: None,
        staging: None,
        // 顶层 run 自己建（见 run_workflow_inner），宿主传 None。
        dispatch_budget: None,
        token_budget: None,
    }
}

/// 一道待回答的选择题交给"回答器"的入参。抽出来是为了让事件消费循环
/// 可测——终端实现读 stdin，测试注入预设答案。
struct AskRequest {
    role_id: String,
    question: String,
    multi: bool,
    /// 模型请求了"允许上传"。终端无此通道，只能提示用户改用文字。
    allow_upload: bool,
    /// `"grid"` = 图片网格。终端画不了，降级成列表并说明。
    layout: String,
    /// 附带文档的项目内相对路径（空 = 无）。
    document_path: String,
    /// 后端读出的文档 markdown 全文；非空时打印在问题上方。
    document_markdown: String,
    options: Vec<latte_agent_core::controller::ChoiceOption>,
}

/// 回答器：拿到一道题给出答案，`None` = 无法作答（stdin EOF 等）。
type AskAnswerer = Arc<
    dyn Fn(
            AskRequest,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>
        + Send
        + Sync,
>;

/// 终端回答器：渲染编号选项并读 stdin。
fn terminal_ask_answerer() -> AskAnswerer {
    Arc::new(|req: AskRequest| {
        Box::pin(async move {
            prompt_choice_on_terminal(
                &req.role_id,
                &req.question,
                req.multi,
                req.allow_upload,
                &req.layout,
                &req.document_path,
                &req.document_markdown,
                &req.options,
            )
            .await
        })
    })
}

async fn answer_while_pending(
    answerer: &AskAnswerer,
    choice_id: &str,
    request: AskRequest,
) -> Result<Option<String>, ()> {
    tokio::select! {
        biased;
        _ = latte_agent_core::choice::wait_until_closed(choice_id) => Err(()),
        answer = answerer(request) => Ok(answer),
    }
}

/// 订阅 workflow 的事件通道，把阻塞式 `ask` 变成**终端里可回答**的选择器。
///
/// 修的 bug：`register_workflow_tool` 此前把 receiver 绑到 `_rx` 就不管了
/// （"REPL 无 UI 消费者，事件丢弃"）。但 workflow step 注册的 `ask` 是
/// **阻塞版**（`workflow.rs` 里的 `AskBlocking`），而 controller 侧写明
/// 「无限等待用户」——超时路径已移除。两件事凑在一起的后果：
///
/// - `ChoiceRequested` 广播进空通道，用户在终端**什么都看不到**；
/// - 工具调用挂在 oneshot 上永不返回，而唯一能 `choice::resolve` 的入口
///   是 ui-server 的 HTTP 端点，终端里根本不存在；
/// - 于是 `latte-agent chat -r manager` 一旦跑到带 `ask` 的 step
///   （`design_and_plan` 第一步的 tutor 就是），整个会话静默永久挂死，
///   只能 Ctrl-C，本轮进度全丢。
///
/// 现在：订阅同一个通道，阻塞式 ask 在终端渲染编号选项并读 stdin，
/// 答完调 `choice::resolve` 把答案交回挂起的工具调用。
///
/// 读 stdin 是安全的：REPL 主循环此刻正 `await` 在 `session.turn()` 上，
/// 只有 turn 结束后才会回去读下一行输入，不存在两处争抢 stdin。
///
/// 任务在所有 sender 被 drop（workflow 跑完）后自行退出。入口只有
/// [`cli_workflow_ctx`]——不要在别处裸建 workflow 通道。
fn spawn_cli_workflow_event_consumer_with(
    mut rx: tokio::sync::broadcast::Receiver<latte_agent_core::controller::ChatEvent>,
    answerer: AskAnswerer,
) -> tokio::task::JoinHandle<()> {
    use latte_agent_core::controller::ChatEvent;
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ChatEvent::ChoiceRequested {
                    role_id,
                    choice_id,
                    question,
                    multi,
                    wait,
                    options,
                    allow_upload,
                    layout,
                    document_path,
                    document_markdown,
                    questions,
                    ..
                }) => {
                    // 多题形态（learn_loop 的 quiz 一次出 N 题）：逐题提问、逐题
                    // `resolve_one`，收齐才唤醒等待方——与 UI 多题弹框同一协议。
                    // 此前这里只看顶层 question/options：多题时顶层 options 为空、
                    // question 是内部 answer_key，终端看到一道没有选项的怪题，
                    // 答一行就被整体 resolve，判分按行对题，全部错位。
                    if wait && !questions.is_empty() {
                        let total = questions.len();
                        for (qi, q) in questions.into_iter().enumerate() {
                            let req = AskRequest {
                                role_id: role_id.clone(),
                                question: format!("（第 {}/{total} 题）{}", qi + 1, q.question),
                                multi: q.multi,
                                allow_upload: q.allow_upload,
                                layout: q.layout,
                                document_path: if qi == 0 {
                                    document_path.clone()
                                } else {
                                    String::new()
                                },
                                document_markdown: if qi == 0 {
                                    document_markdown.clone()
                                } else {
                                    String::new()
                                },
                                options: q.options,
                            };
                            let answer =
                                match answer_while_pending(&answerer, &choice_id, req).await {
                                    Ok(Some(answer)) => answer,
                                    Ok(None) => {
                                        ui_emit("[ask] stdin 不可用，取消本次提问");
                                        latte_agent_core::choice::cancel(&choice_id);
                                        break;
                                    }
                                    Err(()) => break,
                                };
                            if latte_agent_core::choice::resolve_one(&choice_id, &q.id, answer)
                                .is_err()
                            {
                                ui_emit(&format!(
                                    "[ask] 答案未送达（choice_id={choice_id} 已被取消或已回答）"
                                ));
                                break;
                            }
                        }
                        continue;
                    }
                    if !wait {
                        // fire-and-forget：提问方没在等，回答会作为下一条
                        // user 消息回喂。终端只提示，不阻塞。
                        ui_emit(&format!(
                            "❓ [{role_id}] {question}（{} 个选项，非阻塞：可在下一轮直接回答）",
                            options.len()
                        ));
                        continue;
                    }
                    let req = AskRequest {
                        role_id,
                        question,
                        multi,
                        allow_upload,
                        layout,
                        document_path,
                        document_markdown,
                        options,
                    };
                    let answer = match answer_while_pending(&answerer, &choice_id, req).await {
                        Ok(Some(a)) => a,
                        Ok(None) => {
                            // stdin EOF / 读失败：不能静默——挂起的工具
                            // 会永远等下去。取消这次 ask，让工具报错退出，
                            // 至少把控制权还给用户。
                            ui_emit("[ask] stdin 不可用，取消本次提问");
                            latte_agent_core::choice::cancel(&choice_id);
                            continue;
                        }
                        Err(()) => continue,
                    };
                    if !latte_agent_core::choice::resolve(&choice_id, answer) {
                        ui_emit(&format!(
                            "[ask] 答案未送达（choice_id={choice_id} 已被取消或已回答）"
                        ));
                    }
                }
                Ok(ChatEvent::ToolFixRequested {
                    role_id,
                    choice_id,
                    tool_name,
                    malformed_args,
                    error_detail,
                    wait,
                }) => {
                    if !wait {
                        ui_emit(&format!(
                            "⚠️ [{role_id}] 工具 `{tool_name}` 参数损坏: {error_detail}"
                        ));
                        continue;
                    }
                    let mut prompt_text = format!(
                        "\n⚠️ [{role_id}] 工具 `{tool_name}` 反复报错，需要人工介入修正参数：\n\
                         报错信息: {error_detail}\n\
                         损坏参数:\n{malformed_args}\n\n\
                         请输入修正后的 JSON/参数（按 Enter 提交，Ctrl-C 放弃本轮）：\n"
                    );
                    ui_emit(prompt_text.trim_end_matches('\n'));
                    let answer = match read_user_line("fixed args › ").await.ok().flatten() {
                        Some(a) if !a.trim().is_empty() => a.trim().to_string(),
                        _ => {
                            ui_emit("[tool_fix] 取消本次人工修正");
                            latte_agent_core::choice::cancel(&choice_id);
                            continue;
                        }
                    };
                    if !latte_agent_core::choice::resolve(&choice_id, answer) {
                        ui_emit(&format!(
                            "[tool_fix] 修正未送达（choice_id={choice_id} 已失效）"
                        ));
                    } else {
                        ui_emit("✅ 已提交人工修正参数，已剪除冗余纠错历史，继续执行...");
                    }
                }
                // 进度可见性：没有这几行，用户无法区分「在等我回答」和
                // 「还在干活」——这正是原来那个静默挂死难查的一半原因。
                Ok(ChatEvent::WorkflowStep {
                    step_id,
                    index,
                    total,
                    role_id,
                    ..
                }) => {
                    // step 进度同时进历史与状态行：历史留痕，状态行给
                    // "现在在哪一步"的常驻可见性（分离模式的主要收益）。
                    ui_emit(&format!("  [step {index}/{total}] {step_id} → {role_id}"));
                    ui_set_activity(Some(&format!(
                        "step {index}/{total} · {step_id} · {role_id}"
                    )));
                }
                Ok(ChatEvent::WorkflowFinished { name, status, .. }) => {
                    ui_emit(&format!("  [workflow {name}] {status}"));
                    ui_set_activity(None);
                }
                // advisor 的裁决气泡（monitor 的通道 B）。UI 里是一个
                // 🦉 卡片，chat 里进历史区——原来这条事件在 CLI 完全
                // 不可见，用户看不到 advisor 判了什么。
                Ok(ChatEvent::RoleTurn {
                    role_id, content, ..
                }) if role_id == "advisor" => {
                    ui_emit(&format!("🦉 {}", content.trim()));
                }
                Ok(ChatEvent::DelegateStarted { to_role, task, .. }) => {
                    ui_emit(&format!(
                        "  → delegate {to_role}: {}",
                        first_line_brief(&task, 90)
                    ));
                    ui_set_activity(Some(&format!("delegate → {to_role}")));
                }
                Ok(ChatEvent::DelegateFinished {
                    to_role,
                    status,
                    summary,
                    ..
                }) => {
                    ui_emit(&format!(
                        "  ← delegate {to_role} {status} ({} chars)",
                        summary.chars().count()
                    ));
                    ui_set_activity(None);
                }
                // ── 以下几条原来 CLI 一条都不处理，事件广播进空气 ──
                //
                // `Paused` 最严重：模型全链哑掉（如 glm-5.3 报 400 +
                // MiniMax 流式空闲超时 + deepseek 余额不足）时后端自动
                // 暂停等人，而 chat 里用户**看不到任何提示**，只觉得
                // 卡死了。UI 侧这条会弹暂停条 + ▶ 按钮。
                Ok(ChatEvent::Paused { reason }) => {
                    ui_emit(&format!("⏸ 已自动暂停：{}", reason.trim()));
                    ui_set_activity(Some("已暂停，等待恢复"));
                }
                Ok(ChatEvent::Resumed) => {
                    ui_emit("▶ 已恢复");
                    ui_set_activity(None);
                }
                // 模型/后端错误。原来只在 trace 里能看到，正文无提示。
                Ok(ChatEvent::Error { message, .. }) => {
                    ui_emit(&format!("⚠️ {}", first_line_brief(&message, 160)));
                }
                // 工具失败：D3 这类检测器靠它，用户也该看见。
                Ok(ChatEvent::ToolError {
                    role_id,
                    tool_name,
                    error,
                    ..
                }) => {
                    ui_emit(&format!(
                        "  ✗ [{role_id}] {tool_name}: {}",
                        first_line_brief(&error, 140)
                    ));
                }
                // advisor 判 terminate 时中止本轮——不提示的话用户只看到
                // 一个突然结束的轮次。
                Ok(ChatEvent::AdvisorTerminated {
                    role_id,
                    reason,
                    detector,
                    ..
                }) => {
                    let det = detector.unwrap_or_else(|| "?".into());
                    ui_emit(&format!(
                        "🛑 advisor 中止 [{role_id} · {det}]: {}",
                        reason.trim()
                    ));
                    ui_set_activity(None);
                }
                // 软超时：轮次还活着，但预算已超——UI 会转成"继续/取消"提示。
                Ok(ChatEvent::TimeoutWarning {
                    role_id,
                    elapsed_secs,
                    soft_timeout_secs,
                    hard_timeout_secs,
                    ..
                }) => {
                    ui_emit(&format!(
                        "⏳ [{role_id}] 已跑 {elapsed_secs}s（软超时 {soft_timeout_secs}s，硬中止 {hard_timeout_secs}s）"
                    ));
                }
                // `plan` 工具提交的任务候选。CLI 没有勾选弹窗——打印
                // 编号清单并询问导入哪些（全导入/编号选择/跳过），选中
                // 的直接写进 <cwd>/.latte/tasks/（与 ui-server 同一份
                // board.json，见 task_import 闭环）。
                Ok(ChatEvent::PlanProposed {
                    requires_outline,
                    role_id,
                    plan_id,
                    tasks,
                }) => {
                    cli_plan_proposed_import(&role_id, &plan_id, &tasks, requires_outline).await;
                }
                // `task_report` 工具的回报（同上，CLI 侧新接的工具）。
                Ok(ChatEvent::TaskReport {
                    task_id,
                    result,
                    summary,
                    ..
                }) => {
                    ui_emit(&format!(
                        "📊 task_report {task_id} {result}: {}",
                        first_line_brief(&summary, 120)
                    ));
                }
                // `todo` 工具应用 ops 后的列表快照：紧凑一行（进度 + 当前项）。
                Ok(ChatEvent::TodoUpdated { phases, .. }) => {
                    let mut done = 0usize;
                    let mut total = 0usize;
                    let mut current: Option<&str> = None;
                    for p in &phases {
                        for t in &p.tasks {
                            if t.status == "abandoned" {
                                continue;
                            }
                            total += 1;
                            match t.status.as_str() {
                                "completed" => done += 1,
                                "in_progress" if current.is_none() => current = Some(&t.content),
                                _ => {}
                            }
                        }
                    }
                    match current {
                        Some(c) => ui_emit(&format!(
                            "📝 todo {done}/{total} · 当前: {}",
                            first_line_brief(c, 80)
                        )),
                        None => ui_emit(&format!("📝 todo {done}/{total}")),
                    }
                }
                Ok(ChatEvent::GoalUpdated { goal, .. }) => match goal {
                    Some(goal) => ui_emit(&format!(
                        "🎯 目标 {} · 第 {}/{} 轮 — {}",
                        goal.phase.as_str(),
                        goal.rounds_started,
                        goal.max_rounds,
                        first_line_brief(&goal.objective, 100)
                    )),
                    None => ui_emit("🎯 目标已丢弃"),
                },
                Ok(ChatEvent::Status { message }) => {
                    ui_emit(&message);
                }
                Ok(_) => {}
                // Lagged：事件产出快于消费，丢了几条无所谓——ask 是
                // 阻塞的，不会因为丢事件而漏掉（丢了也还挂着）。但要
                // 提示，否则用户不知道自己漏看了进度。
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    ui_emit(&format!("  [事件流跳过 {n} 条]"));
                }
                // Closed：所有 sender 都 drop 了 = workflow 结束。
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

/// 在终端渲染一道选择题并读取回答。返回 `None` 表示 stdin 不可用。
///
/// 输入约定（对齐 oh-my-pi `ask` 的可用性，不追求它的富渲染）：
/// - 输入序号选择；`multi` 时可用逗号/空格分隔多个序号；
/// - 输入任意非序号文本 = 自由作答（等价于 oh-my-pi 的
///   `Other (type your own)`）；
/// - 空行重问——不做「超时自动选推荐项」，因为 latte 的 `ChoiceOption`
///   没有 `recommended` 字段，无从判断默认项。
async fn prompt_choice_on_terminal(
    role_id: &str,
    question: &str,
    multi: bool,
    allow_upload: bool,
    layout: &str,
    document_path: &str,
    document_markdown: &str,
    options: &[latte_agent_core::controller::ChoiceOption],
) -> Option<String> {
    let mut rendered = String::new();
    // 附带文档（"先读材料再答题"）：打印在问题上方。终端可滚动，
    // 直接全量打印；上限已由后端截断（256 KB）。
    if !document_markdown.is_empty() {
        rendered.push_str(&format!(
            "\n📄 文档：{document_path}（{} 字），请先阅读：\n{}\n",
            document_markdown.chars().count(),
            document_markdown
        ));
    }
    rendered.push_str(&format!("\n❓ [{role_id}] {question}\n"));
    // 终端没有上传通道，也画不了图片网格。模型以为用户能上传/看网格时
    // 必须显式说明，否则用户被问一个答不了的问题（`allow_upload` 与
    // `layout=grid` 在 CLI 侧原来是被静默忽略的）。
    if allow_upload {
        rendered.push_str("  （注：终端不支持上传文件，请用文字描述）\n");
    }
    if layout == "grid" {
        rendered.push_str("  （注：终端不支持图片网格，下面按列表显示）\n");
    }
    for (i, opt) in options.iter().enumerate() {
        rendered.push_str(&format!("  {}) {}\n", i + 1, opt.label));
        if !opt.description.is_empty() {
            rendered.push_str(&format!("     {}\n", opt.description));
        }
    }
    let hint = if multi {
        "多选，逗号或空格分隔序号"
    } else {
        "输入序号"
    };
    // 必须提示 Ctrl-C：ask 挂起时输入行归它所有，斜杠命令会被当成
    // **答案**吞掉（实测：用户打 `/quit` 想退出，结果成了答案文本）。
    // 唯一的逃生口是 Ctrl-C——它中止整个 turn，连带丢掉这次 ask。
    rendered.push_str(&format!(
        "  （{hint}；也可直接输入自己的答案；Ctrl-C 放弃本轮）\n"
    ));

    let labels: Vec<String> = options.iter().map(|o| o.label.clone()).collect();
    loop {
        // 题面进历史区（scrollback），回答走底部输入行——分离模式下
        // 二者不会互相覆盖。非 TTY 时 ui_emit / read_user_line 各自
        // 退回 stderr + read_line，行为与改造前一致。
        ui_emit(rendered.trim_end_matches('\n'));
        let line = read_user_line("answer › ").await.ok().flatten()?;

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // 拒收"看起来是斜杠命令"的行。
        //
        // 队列不区分"给 REPL 的命令"和"给 ask 的答案"——ask 在等答案时
        // 任何排队行都归它。实测事故：turn 期间输入的
        // `/wf ask_probe 第二个` 被当成答案投递，模型收到的是
        // 「选择：/wf ask_probe 第二个」。用户以为发了个命令，实际喂了
        // 一句垃圾给模型，而那个 workflow 从未启动。
        //
        // 不能直接"当命令执行"——ask 的答案完全可能以 `/` 开头（路径）。
        // 所以拒收 + 说明，把决定权交回用户：真想作答就换个写法，真想
        // 发命令就先 Ctrl-C。
        if is_known_command(trimmed) {
            ui_emit(&format!(
                "⚠️ `{trimmed}` 看起来是命令而不是答案，已忽略。\n                 若要回答请直接输入序号或文字；若要执行命令请先 Ctrl-C 放弃本次提问。"
            ));
            continue;
        }
        // 先试解析成序号；解析不出来就当自由作答原样回传。
        let picked = parse_choice_indices(trimmed, labels.len(), multi);
        return Some(match picked {
            Some(idx) => idx
                .into_iter()
                .map(|i| labels[i].clone())
                .collect::<Vec<_>>()
                .join(", "),
            None => trimmed.to_string(),
        });
    }
}

/// 把 `"2"` / `"1,3"` / `"1 3"` 解析成 0-based 下标。
///
/// 返回 `None` = 不是合法的序号表达式（调用方按自由作答处理）。单选时
/// 给多个序号也返回 `None`——那是用户意图不明，按自由文本原样交给模型
/// 比悄悄取第一个更诚实。
fn parse_choice_indices(input: &str, n: usize, multi: bool) -> Option<Vec<usize>> {
    if n == 0 {
        return None;
    }
    let parts: Vec<&str> = input
        .split([',', '，', ' ', '\t'])
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() || (!multi && parts.len() > 1) {
        return None;
    }
    let mut out = Vec::with_capacity(parts.len());
    for p in parts {
        let k: usize = p.parse().ok()?;
        if k == 0 || k > n {
            return None;
        }
        let idx = k - 1;
        if !out.contains(&idx) {
            out.push(idx);
        }
    }
    Some(out)
}

/// CLI 的 PlanProposed 导入闭环：打印编号清单，询问导入哪些（`a` 全
/// 导入 / 编号如 `1,3` / `s` 或空行跳过），选中的写进
/// `<cwd>/.latte/tasks/`（复用 ui-server 的 `import_tasks_standalone`，
/// 与 UI 弹窗导入写同一份 board.json，schema/id 规则/history 一致）。
///
/// 非交互场景（管道喂输入、--output json、无 TTY）：只打印清单 +
/// 提示，**不读 stdin**（否则会把管道里给 REPL 的下一行偷来当答案）。
///
/// 编号选中的是**根任务**；其子任务树随根一起导入（与 UI 勾选语义
/// 一致：UI 弹窗勾选根任务同样带上整棵子树）。
async fn cli_plan_proposed_import(
    role_id: &str,
    plan_id: &str,
    tasks: &[latte_agent_core::controller::PlanTask],
    requires_outline: bool,
) {
    let mut rendered = format!(
        "\n📋 [{role_id}] 提交 {} 个任务候选（{plan_id}）：\n",
        tasks.len()
    );
    for (i, t) in tasks.iter().enumerate() {
        rendered.push_str(&format!("  {}) {}\n", i + 1, t.title));
        for sub in &t.subtasks {
            rendered.push_str(&format!("     - {}\n", sub.title));
        }
    }
    // 非交互：stdin 不是终端且分离 UI 未起（管道 / --output json）——
    // 打印提示就返回，绝不 read（read 会偷走管道里给 REPL 的下一行）。
    if !io::stdin().is_terminal() && split_ui().lock().is_none() {
        rendered
            .push_str("  （非交互终端：未导入。稍后可在 UI 看板弹窗勾选，或交互式 chat 里重跑）");
        ui_emit(&rendered);
        return;
    }
    rendered.push_str("  导入哪些？a=全导入，或编号（如 1,3），s/空行=跳过\n");
    ui_emit(&rendered);

    let line = match read_user_line("import › ").await {
        Ok(Some(l)) => l,
        // EOF / 读不到：按跳过处理（不阻塞）。
        _ => {
            ui_emit(
                "  （读不到输入，已跳过导入；任务仍在 .latte/tasks 之外的提案里，可在 UI 导入）",
            );
            return;
        }
    };
    let trimmed = line.trim();
    let lower = trimmed.to_lowercase();
    let picked: Option<Vec<usize>> = match lower.as_str() {
        "" | "s" | "skip" | "跳过" | "n" | "no" => None,
        "a" | "all" | "全" | "全部" => Some((0..tasks.len()).collect()),
        _ if is_known_command(trimmed) => {
            // 与 ask 同款防护：等待导入回答时斜杠命令会被当成答案吞掉。
            ui_emit(&format!(
                "⚠️ `{trimmed}` 看起来是命令而不是导入选择，已跳过本次导入（清单可从 UI 弹窗导入）。"
            ));
            return;
        }
        _ => match parse_choice_indices(trimmed, tasks.len(), true) {
            Some(idx) => Some(idx),
            None => {
                ui_emit("  （无法识别的输入，已跳过导入；输入 a 全导入、编号选择、或 s 跳过）");
                return;
            }
        },
    };
    let Some(indices) = picked else {
        ui_emit("  已跳过导入。");
        return;
    };

    // PlanTask → ImportTask 走 serde 往返：两边字段名/别名一致
    // （ImportTask 除 title 外全有 default），避免第二份结构定义漂移。
    let mut items = Vec::with_capacity(indices.len());
    for i in indices {
        let v = serde_json::to_value(&tasks[i]).expect("PlanTask serialize");
        match serde_json::from_value::<latte_agent_ui_server::tasks::ImportTask>(v) {
            Ok(it) => items.push(it),
            Err(e) => {
                ui_emit(&format!(
                    "  ✗ 任务 {:?} 转换失败：{e}（整批未导入）",
                    tasks[i].title
                ));
                return;
            }
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let outline_draft_path = if requires_outline {
        match latte_agent_core::workflow::outline_draft_path(std::path::Path::new(""), plan_id) {
            Ok(path) => Some(path.to_string_lossy().into_owned()),
            Err(error) => {
                ui_emit(&format!("  ✗ 无法定位大纲草案：{error}"));
                return;
            }
        }
    } else {
        None
    };
    let req = latte_agent_ui_server::tasks::ImportTasksRequest {
        tasks: items,
        plan_id: Some(plan_id.to_string()),
        parent_id: None,
        session_id: None,
        outline_draft_path,
    };
    match latte_agent_ui_server::tasks::import_tasks_standalone(&cwd, &req) {
        Ok(created) => {
            // 清单已导入 = 弹窗已处理：从补发表销账（与 ui-server 的
            // import_tasks 同款收尾），否则重连又弹一遍。
            latte_agent_core::choice::dismiss_prompt(plan_id);
            ui_emit(&format!(
                "  ✅ 已导入 {} 个任务进看板（{}），状态 todo 待派发；`/tasks` 查看",
                created.len(),
                created.join(", ")
            ));
        }
        Err(e) => {
            ui_emit(&format!("  ✗ 导入失败：{e}（任务未写入看板）"));
        }
    }
}

/// Register the `workflow` tool so roles that declare it (manager) can
/// run named multi-role workflows from the REPL. Mirrors the controller
/// path (`latte_agent_core::controller::register_workflow_tool`), but
/// the REPL has no UI event consumer, so the ChatEvents emitted during
/// the run are dropped — the workflow summary comes back as the tool
/// result.
async fn register_workflow_tool(
    tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    merged: Arc<AgentConfig>,
    resolver: Arc<ModelResolver>,
    default_params: GenerateParams,
    cwd: &Path,
    role_id: &str,
) -> AnyResult {
    use latte_rs_agent_tools::types::{PropertyType, Tool, ToolInputProperty, ToolInputSchema};

    let available = latte_agent_core::workflow::list_workflows(cwd);
    let available_text = if available.is_empty() {
        "none found in .latte/workflows.d".to_string()
    } else {
        available
            .iter()
            .map(|(n, d)| {
                if d.is_empty() {
                    n.clone()
                } else {
                    format!("{n} — {d}")
                }
            })
            .collect::<Vec<_>>()
            .join("; ")
    };

    let input_schema = ToolInputSchema {
        schema_type: latte_rs_agent_tools::types::SchemaType,
        properties: vec![
            (
                "name".into(),
                ToolInputProperty {
                    property_type: PropertyType::String,
                    description: Some(format!("Workflow name. Available: {available_text}")),
                    enum_values: None,
                    minimum: None,
                    maximum: None,
                    min_length: None,
                    max_length: None,
                    items: None,
                    properties: None,
                    required: None,
                    additional_properties: None,
                    ref_: None,
                },
            ),
            (
                "topic".into(),
                ToolInputProperty {
                    property_type: PropertyType::String,
                    description: Some("The task/topic the workflow should work on".into()),
                    enum_values: None,
                    minimum: None,
                    maximum: None,
                    min_length: None,
                    max_length: None,
                    items: None,
                    properties: None,
                    required: None,
                    additional_properties: None,
                    ref_: None,
                },
            ),
        ]
        .into_iter()
        .collect(),
        required: Some(vec!["name".into(), "topic".into()]),
        ..Default::default()
    };

    let cwd_owned = cwd.to_path_buf();
    let handler: latte_rs_agent_tools::types::SharedToolHandler =
        std::sync::Arc::new(move |input: serde_json::Value, _ctx| {
            let merged = Arc::clone(&merged);
            let resolver = Arc::clone(&resolver);
            let default_params = default_params.clone();
            let cwd = cwd_owned.clone();
            Box::pin(async move {
                let tool_err = |msg: String| latte_rs_agent_tools::error::ToolError::Other(msg);
                let name = input
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| tool_err("missing 'name' field".into()))?
                    .to_string();
                let topic = input
                    .get("topic")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| tool_err("missing 'topic' field".into()))?
                    .to_string();
                if let Some(reason) =
                    latte_agent_core::workflow::learning_plan_route_error(&name, &topic, &cwd)
                {
                    return Err(tool_err(reason));
                }
                let wf = latte_agent_core::workflow::load_workflow(&name, &cwd).map_err(|e| {
                    let available = latte_agent_core::workflow::list_workflows(&cwd)
                        .iter()
                        .map(|(n, _)| n.clone())
                        .collect::<Vec<_>>()
                        .join(", ");
                    tool_err(format!("{e}. available workflows: {available}"))
                })?;
                // ctx 挂在会话级事件通道上：阻塞式 `ask` 在终端可回答，
                // 否则 workflow 跑到带 ask 的 step 就静默永久挂死
                // （见 `cli_session_event_tx`）。通道活到进程结束，
                // 这里不需要任何收尾。
                let ctx = cli_workflow_ctx(merged, resolver, default_params, cwd);
                latte_agent_core::workflow::run_workflow(&wf, &topic, &ctx)
                    .await
                    .map(serde_json::Value::String)
                    .map_err(|e| {
                        // 与 controller 的 workflow 工具一致：失败附善后
                        // 指令，防止 agent 拿到裸错误后静默结束。
                        tool_err(format!(
                            "{e}\n\n请善后：能修复的修复后用上面的 wf_id 以 resume 参数续跑，\
                             或换路径重做；处理完向用户汇报结果，不要静默结束。"
                        ))
                    })
            })
        });

    let tool = Tool::builder(
        "workflow".to_string(),
        format!("Run a named multi-role workflow. Available workflows: {available_text}"),
        input_schema,
        handler,
    )
    // 见 ORCHESTRATION_TOOL_TIMEOUT_SECS：这里此前漏配 `.timeout()`，
    // 于是吃工具管理器 1500s(25min) 默认熔断 —— 比子流水线真实时长紧
    // 得多，正是「超时倒挂」：引擎还在跑，工具层已经熔断，step 变孤儿
    // 任务。防挂死改由单次模型调用的 idle/TTFB 流式超时按「活性」兜底
    // （见 agent.rs），不再靠工具层这道墙钟。
    .timeout(std::time::Duration::from_secs(
        latte_agent_core::controller::ORCHESTRATION_TOOL_TIMEOUT_SECS,
    ))
    .build();

    tm.register(tool, Some(role_id));
    Ok(())
}

/// Register a `delegate` tool on the tool manager. The tool lets the
/// manager agent dispatch subtasks to specialist roles (programmer,
/// architect, reviewer, etc.) and receive their responses.
///
/// `env_timeout_secs` is the `LATTE_AGENT_DELEGATE_TIMEOUT_SECS` value
/// resolved once at the call site (env doesn't change at runtime);
/// the per-call backstop is `env_timeout_secs > DEFAULT_DELEGATE_TIMEOUT_SECS`
/// (3h); the model catalog's `timeout_secs` is a streaming timeout and is
/// not reused here.
// =====================================================================
// HIL v1 Phase 6 — checkpoint wire-up verification marker
//
// The HIL v1 spec §4.8 asserts that specialist writes issued from the
// delegate closure land in the same WorktreeSpec::worktree_root shared
// by WorkspaceManager::create (run.rs) and CheckpointEngine::new
// (run.rs). Both paths resolve through WorktreeSpec::derive_paths, so
// a single source of truth binds them. The manager tm passed into
// register_delegate_tool below is built by build_tool_manager (line
// ~899) as a vanilla create_tool_manager() carrying builtin packages
// filtered by role.allowed_tools — it is NOT wrapped by
// WorkspaceManager. The fresh specialist_tm built inside the closure
// is also not wrapped. v1 therefore relies on the convention that
// latte-agent chat --task-id X is launched from the repo root, so
// writes land in the worktree's branch directory by way of
// git-worktree-link semantics. Checkpoints are explicit-only in v1
// (no ToolManager::execute hook wraps record_write); they are
// produced by latte-agent run at init and latte-agent checkpoint
// create on demand. Auto-checkpoint-on-write is deferred.
// =====================================================================
enum DelegateWatchdogError {
    Stalled(String),
    TimedOut,
}

async fn watch_delegate_turn<T>(
    turn: impl std::future::Future<Output = T>,
    clock: &latte_agent_core::choice::AskWaitScope,
    activity: &latte_agent_core::activity::ActivityProbe,
    budget: Duration,
    stall_timeout: Option<Duration>,
) -> Result<T, DelegateWatchdogError> {
    tokio::pin!(turn);
    let hard_limit = clock.wait_for_budget(budget);
    tokio::pin!(hard_limit);
    loop {
        tokio::select! {
            result = &mut turn => return Ok(result),
            _ = &mut hard_limit => return Err(DelegateWatchdogError::TimedOut),
            _ = tokio::time::sleep(Duration::from_millis(500)) => {
                if let Some(idle) = activity.stalled_for(clock, stall_timeout) {
                    return Err(DelegateWatchdogError::Stalled(activity.stall_report(idle)));
                }
            }
        }
    }
}

async fn register_delegate_tool(
    tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    merged: Arc<AgentConfig>,
    resolver: Arc<ModelResolver>,
    default_params: GenerateParams,
    delegate_sem: Arc<Semaphore>,
    env_timeout_secs: Option<u64>,
    delegate_sink: Arc<dyn latte_agent_core::trace::TraceSink>,
    event_tx: tokio::sync::broadcast::Sender<latte_agent_core::controller::ChatEvent>,
) -> AnyResult {
    use latte_rs_agent_tools::types::{PropertyType, Tool, ToolInputProperty, ToolInputSchema};

    let input_schema = ToolInputSchema {
        schema_type: latte_rs_agent_tools::types::SchemaType,
        properties: vec![
            ("role".into(), ToolInputProperty {
                property_type: PropertyType::String,
                description: Some(
                    "Specialist role id: programmer, architect, reviewer, tester, security, devops, designer, tech_writer, pm"
                        .into(),
                ),
                enum_values: None,
                minimum: None,
                maximum: None,
                min_length: None,
                max_length: None,
                items: None,
                properties: None,
                required: None,
                additional_properties: None,
                ref_: None,
            }),
            ("task".into(), ToolInputProperty {
                property_type: PropertyType::String,
                description: Some(
                    "Natural-language task for the specialist to perform".into(),
                ),
                enum_values: None,
                minimum: None,
                maximum: None,
                min_length: None,
                max_length: None,
                items: None,
                properties: None,
                required: None,
                additional_properties: None,
                ref_: None,
            }),
        ]
        .into_iter()
        .collect(),
        required: Some(vec!["role".into(), "task".into()]),
        ..Default::default()
    };
    let handler: latte_rs_agent_tools::types::SharedToolHandler =
        std::sync::Arc::new(move |input: serde_json::Value, _ctx| {
            let merged = Arc::clone(&merged);
            let resolver = Arc::clone(&resolver);
            let default_params = default_params.clone();
            let sem = Arc::clone(&delegate_sem);
            let env_timeout = env_timeout_secs;
            let sink = Arc::clone(&delegate_sink);
            let event_tx = event_tx.clone();
            Box::pin(async move {
                let tool_err = |msg: String| latte_rs_agent_tools::error::ToolError::Other(msg);
                let role_id = input
                    .get("role")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| tool_err("missing 'role' field".into()))?
                    .to_string();
                let task = input
                    .get("task")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| tool_err("missing 'task' field".into()))?
                    .to_string();
                // Surface the dispatch to the user. The chat log
                // records these as structured events, but the user
                // running interactively needs to see *something*
                // happen during the spinner — a 60s specialist
                // run otherwise feels like a hang. Use eprintln
                // so we don't fight the spinner on stdout.
                // We print the dispatch *after* resolving the
                // specialist's model chain so the header line
                // carries the model id + tier the user is about
                // to wait on.
                let dispatch_start = std::time::Instant::now();

                // Resolve the role and build a temporary AgentRunner.
                let template = merged
                    .roles
                    .get(&role_id)
                    .ok_or_else(|| tool_err(format!("role '{}' not found in config", role_id)))?
                    .clone();
                let role = template.resolve(&default_params).await.map_err(|e| {
                    tool_err(format!("failed to resolve role '{}': {}", role_id, e))
                })?;
                let tier = role.default_model_tier;
                let models = resolver
                    .resolve_chain(&role.id, tier, &role.model_chain)
                    .map_err(|e| tool_err(format!("no model for role '{}': {}", role_id, e)))?;
                // 墙钟兜底：env > 3h。模型目录的 `timeout_secs` 是流式超时
                // （首 token / chunk 间隔），不复用成整个 turn 的总时长。
                let timeout_s = env_timeout.unwrap_or(DEFAULT_DELEGATE_TIMEOUT_SECS);
                // Print the dispatch header now that we know which
                // model the specialist will use. Multi-line task
                // is shown verbatim so the user can see what was
                // actually sent to the specialist.
                eprintln!(
                    "  → delegating to {} (model={}, tier={})",
                    role_id,
                    models[0].id,
                    tier.label(),
                );
                eprintln!("    task:");
                for line in task.lines() {
                    eprintln!("      | {}", line);
                }
                let agent = Agent::new_with_chain(
                    role_id.clone(),
                    role.clone(),
                    models,
                    default_params.clone(),
                )
                .map_err(|e| {
                    tool_err(format!("failed to create agent for '{}': {}", role_id, e))
                })?;
                // (e.g. programmer has read/write/bash/search). Without
                // this the specialist answers "I have no file access" —
                // the bug we hit in late June 2026 where the manager
                // delegated but the programmer refused to read any code.
                let specialist_tm = if role.allowed_tools.is_empty() {
                    None
                } else {
                    match build_tool_manager(&role.allowed_tools).await {
                        Ok(tm) => Some(tm),
                        Err(e) => {
                            return Err(tool_err(format!(
                                "tool setup for '{}' failed: {}",
                                role_id, e
                            )));
                        }
                    }
                };
                // 子会话 + 事件对齐 UI（controller.rs 的 delegate 路径）：
                // 此前 CLI 的 delegate 是个纯黑盒——不发任何 ChatEvent、
                // 不建 subsession，于是 `latte-agent debug session|trace`
                // 读不到专家的往返，终端上也看不到"派了谁、派了什么"。
                // workflow 路径已经有这两样（子会话日志会落盘），
                // delegate 路径是最后一处遗漏。
                let (sub_id, sub_sink) = cli_subsession_store().create(&cli_session_id(), &role_id);
                let _ = event_tx.send(latte_agent_core::controller::ChatEvent::DelegateStarted {
                    from_role: "manager".into(),
                    to_role: role_id.clone(),
                    task: task.clone(),
                    sub_id: sub_id.clone(),
                    wf_id: None,
                });
                // sub_sink 内部已 fanout 到 MemorySink + DiskSink，
                // 不要再包一层 FanoutSink（会把事件写两份进内存）。
                // 这里与既有的 scoped_sink 并列：前者给子会话日志，
                // 后者给 REPL 的 stdout/jsonl 追踪。
                let scoped_sink = Arc::new(latte_agent_core::trace::ScopedSink::new(
                    Arc::clone(&sink),
                    role_id.clone(),
                ));
                let specialist_sink_inner: Arc<dyn latte_agent_core::trace::TraceSink> =
                    Arc::new(latte_agent_core::trace::FanOutSink::new(vec![
                        scoped_sink.clone(),
                        sub_sink,
                    ]));
                // Track trace activity independently for each specialist.
                let activity = Arc::new(latte_agent_core::activity::ActivityProbe::new());
                let specialist_sink: Arc<dyn latte_agent_core::trace::TraceSink> =
                    activity.wrap(specialist_sink_inner);
                // 子会话 todo 对齐 UI（controller 的 delegate 路径）：
                // specialist 声明了 todo 工具时注册有状态包装版——独立
                // 子会话状态，广播带 sub_id 的 TodoUpdated；同时留给
                // runner 的 TodoTracker 纠偏。
                let specialist_todo = if role.allowed_tools.iter().any(|t| t == "todo") {
                    let state = latte_agent_core::todo::new_shared_todo_state();
                    if let Some(tm) = &specialist_tm {
                        latte_agent_core::controller::register_todo_tool(
                            tm,
                            event_tx.clone(),
                            role_id.clone(),
                            state.clone(),
                            Some(sub_id.clone()),
                        )
                        .map_err(|e| tool_err(format!("register todo for '{}': {}", role_id, e)))?;
                    }
                    Some(state)
                } else {
                    None
                };
                let _permit = sem
                    .acquire()
                    .await
                    .map_err(|_| tool_err("delegate pool shut down".into()))?;
                let pause_gate = cli_pause_gate();
                let clock = latte_agent_core::choice::AskWaitScope::new(Some(pause_gate.clone()));
                if let Some(tm) = &specialist_tm {
                    if role.allowed_tools.iter().any(|tool| tool == "ask") {
                        latte_agent_core::controller::register_subagent_ask_tool(
                            tm,
                            event_tx.clone(),
                            latte_agent_core::controller::AskBlocking {
                                answer_log: None,
                                role_id: role_id.clone(),
                                cancel_flag: None,
                                agent_pause_gate: Some(pause_gate.clone()),
                            },
                            std::env::current_dir().map_err(|e| tool_err(e.to_string()))?,
                            clock.clone(),
                        )
                        .map_err(|e| tool_err(format!("register ask for '{role_id}': {e}")))?;
                    }
                }
                let mut runner = match specialist_tm {
                    // unlimited tool rounds — model decides when it's done.
                    // LoopDetector in agent.rs trips on actual stuck patterns.
                    Some(tm) => AgentRunner::new_with_tools(agent, tm)
                        .with_sink(specialist_sink.clone())
                        .with_role(role_id.clone()),
                    None => AgentRunner::new(agent)
                        .with_sink(specialist_sink.clone())
                        .with_role(role_id.clone()),
                };
                if let Some(state) = specialist_todo {
                    runner = runner.with_todo_state(state);
                }
                runner = runner.with_agent_pause_gate(pause_gate.clone())
                    .with_activity_probe(activity.clone());
                let clock = clock.since_now();
                let budget = Duration::from_secs(timeout_s);
                runner.set_dispatch_deadline(clock.clone(), budget);
                runner.set_request_budget(latte_agent_core::workflow::delegate_request_budget());
                let msgs = vec![Message {
                    role: MsgRole::User,
                    content: vec![latte_ai::models::ContentPart::text(task)],
                    tool_call_id: None,
                    tool_calls: None,
                }];
                activity.touch();
                let response = match watch_delegate_turn(
                    runner.run_turn(&msgs, None),
                    &clock,
                    &activity,
                    budget,
                    latte_agent_core::activity::stall_timeout(),
                )
                .await
                {
                    Ok(Ok(response)) => response,
                    Err(DelegateWatchdogError::Stalled(report)) => {
                        eprintln!("  ← {} stalled（{}）", role_id, report);
                        let _ = event_tx.send(
                            latte_agent_core::controller::ChatEvent::DelegateFinished {
                                from_role: "manager".into(),
                                to_role: role_id.clone(),
                                status: "stalled".into(),
                                summary: report.clone(),
                                sub_id: sub_id.clone(),
                                wf_id: None,
                            },
                        );
                        return Err(latte_rs_agent_tools::error::ToolError::timeout(
                            format!("delegate '{role_id}' delegate/stall: {report}"), activity.idle(),
                        ));
                    }
                    Ok(Err(e)) => {
                        let timed_out = matches!(e, latte_agent_core::error::AgentError::DispatchTimeBudget { .. }
                            | latte_agent_core::error::AgentError::DeadlineExceeded { .. });
                        eprintln!("  ← {} failed: {}", role_id, e);
                        // 失败路径也要补 DelegateFinished——否则消费端的
                        // 分派记录永远停在「执行中」（UI 侧同样约定）。
                        let _ = event_tx.send(
                            latte_agent_core::controller::ChatEvent::DelegateFinished {
                                from_role: "manager".into(),
                                to_role: role_id.clone(),
                                status: if timed_out { "timeout" } else { "failed" }.into(),
                                summary: e.to_string(),
                                sub_id: sub_id.clone(),
                                wf_id: None,
                            },
                        );
                        if timed_out {
                            return Err(latte_rs_agent_tools::error::ToolError::timeout(
                                format!("delegate '{role_id}' {e}"), budget,
                            ));
                        }
                        return Err(tool_err(format!("delegate to '{}' failed: {}", role_id, e)));
                    }
                    Err(DelegateWatchdogError::TimedOut) => {
                        let idle = activity.idle();
                        let report = activity.stall_report(idle);
                        eprintln!(
                            "  ← {} timed out after {}s（{}）",
                            role_id, timeout_s, report
                        );
                        let _ = event_tx.send(
                            latte_agent_core::controller::ChatEvent::DelegateFinished {
                                from_role: "manager".into(),
                                to_role: role_id.clone(),
                                status: "timeout".into(),
                                summary: format!("{timeout_s}s active-work timeout（{report}）"),
                                sub_id: sub_id.clone(),
                                wf_id: None,
                            },
                        );
                        return Err(latte_rs_agent_tools::error::ToolError::timeout(
                            format!("delegate '{role_id}' delegate/dispatch_budget"), budget,
                        ));
                    }
                };
                drop(_permit);
                let elapsed = dispatch_start.elapsed();
                eprintln!(
                    "  ← {} returned ({} chars in {:.1}s)",
                    role_id,
                    response.len(),
                    elapsed.as_secs_f64(),
                );
                let _ = event_tx.send(latte_agent_core::controller::ChatEvent::DelegateFinished {
                    from_role: "manager".into(),
                    to_role: role_id.clone(),
                    status: "ok".into(),
                    summary: response.clone(),
                    sub_id: sub_id.clone(),
                    wf_id: None,
                });
                Ok(serde_json::json!({
                    "role": role_id,
                    "response": response,
                }))
            })
        });

    let tool = Tool::builder(
        "delegate".to_string(),
        "Delegate a subtask to a specialist agent. The specialist will analyze and respond, then return results to you for synthesis.".to_string(),
        input_schema,
        handler,
    )
    .timeout(Duration::MAX)
    .build();

    tm.register(tool, Some("manager"));
    Ok(())
}

/// Build the [`CliOverrides`] from a [`ChatCmd`]. Parses each
/// `--model-override id.field=value` into the flat tuple form the loader
/// expects; a malformed entry is an error.
fn build_cli_overrides(cmd: &ChatCmd) -> Result<CliOverrides, String> {
    let mut out = CliOverrides {
        api_key: cmd.api_key.clone(),
        api_key_target: cmd.model.clone(),
        field_overrides: Vec::with_capacity(cmd.model_overrides.len()),
    };
    for raw in &cmd.model_overrides {
        let (id, field, value) = parse_model_override(raw)
            .map_err(|e| format!("invalid --model-override '{}': {}", raw, e))?;
        out.field_overrides.push((id, field, value));
    }
    Ok(out)
}

pub(crate) fn parse_model_override(s: &str) -> Result<(String, String, String), String> {
    let (id_field, value) = s
        .split_once('=')
        .ok_or_else(|| format!("expected ID.FIELD=VALUE, got '{}'", s))?;
    let (id, field) = id_field
        .split_once('.')
        .ok_or_else(|| format!("expected ID.FIELD, got '{}'", id_field))?;
    if id.is_empty() || field.is_empty() {
        return Err(format!("empty id or field in '{}'", s));
    }
    Ok((id.to_string(), field.to_string(), value.to_string()))
}
pub(crate) fn tool_usage_prompt(_allowed: &[String]) -> String {
    // 不在 prompt 里枚举工具名，也不再教 `<tool_call>` 文本协议：
    // 可用工具完全由请求 `tools` 字段的 schema 决定，文本协议已被
    // 原生 function-calling 取代（见 latte-agent-core agent.rs）。
    r#"

## Tools

Call tools via the native function-calling interface (the request `tools`
field carries each tool's name, description, and JSON schema). Do NOT emit
`<tool_call>` text blocks -- they are no longer parsed. Inspect each tool
result and continue until the task is done.
"#
    .to_string()
}

/// System-prompt hint describing the `delegate` tool, appended for
/// the manager role so it knows it can dispatch subtasks to
/// specialist agents.
const DELEGATE_TOOL_HINT: &str = r#"

### Delegating to specialists

For substantive tasks you SHOULD fan out to specialists and
synthesize. Available specialist roles:
- `programmer` — code analysis, reading code, understanding
- `architect` — module structure, dependency graph, design overview
- `reviewer_sanity` — fast fact-check: file references, syntax,
  internal consistency. Uses read + list only.
- `reviewer_architecture` — design check: module deps, interfaces,
  circular imports. Uses read + search + list.
- `reviewer_security` — deep audit: security, perf, edge cases.
  Uses read + search + list.
(Plus the older roles: `reviewer`, `tester`, `security`, `devops`,
`designer`, `tech_writer`, `pm` — for the discuss workflow.)

### Layered review protocol

After you receive a specialist's report, run a layered review
before finalizing your synthesis. This is the defense against
hallucinations and the "stuck model" failure mode:

1. **ALWAYS dispatch to `reviewer_sanity` first.** It's cheap
   (budget model, read-only). It catches file-reference
   hallucinations, syntax errors, and internal contradictions.
   A 5400-char report from a single specialist is NOT trustworthy
   without a sanity pass.

2. **If `reviewer_sanity` returns VERDICT: FAIL:**
   - DO NOT synthesize the report as-is.
   - Dispatch to `programmer` with the specific issues found,
     ask for a fix.
   - After programmer returns, re-run `reviewer_sanity`.
   - Only proceed to step 4 if sanity now passes.

3. **If `reviewer_sanity` returns VERDICT: WARN:**
   - You may either fix minor issues yourself (you have no tools,
     so just mention them in your final answer) or dispatch to
     `programmer` for a fix.
   - If the warnings are about the report's claims (not just style),
     dispatch to programmer.

4. **If `reviewer_sanity` returns VERDICT: PASS but you suspect a
   design issue** (e.g., the report contradicts the project's
   known architecture, mentions a new module, changes a public
   interface, or touches multiple files in ways that suggest a
   layer violation):
   - Dispatch to `reviewer_architecture` for a deeper check.
   - Only proceed if architecture also returns PASS or WARN.

5. **If the task touches auth, user data, network, file I/O on
   user-controlled paths, or process execution:**
   - Dispatch to `reviewer_security` after `reviewer_architecture`
     passes (or directly after sanity if you skipped architecture).
   - This is the deep audit. It's expensive on purpose.

6. **ONLY after all relevant review layers pass, synthesize your
   final answer.** Cite each reviewer ("per reviewer_sanity: ...,
   per reviewer_architecture: ..., per reviewer_security: ...").

#### When you answer directly without delegating

You are allowed to answer directly (without using `delegate`) when the
task is small enough that a specialist dispatch would be overkill —
e.g. a one-line explanation, a quick definition, a small code snippet,
a single-file edit. Use your judgement.

BUT: when you choose to answer directly, your response MUST start with
a `## Why no delegation` section that briefly explains why the task
doesn't warrant a specialist dispatch. Format:

    ## Why no delegation
    <one or two sentences: what kind of task this is, and why a
    specialist round-trip would be unnecessary overhead>

    <then your actual answer>

This gives the user visibility into your routing decision. If the
reasoning is wrong, the user can correct you and re-prompt. Do NOT
skip this section — a direct answer with no justification will be
treated as a routing error.
"#;
fn print_help() {
    // 走 ui_out：分离模式下裸 println 会盖住底部的状态行/输入行。
    ui_out(
        "Commands:\n\
         /role <id>           Switch to a different role (preserves history)\n\
         /model <tier>        Switch model tier: premium | standard | budget\n\
         /roles               List available roles\n\
         /status              Show current model, chain, tokens, context\n\
         /tools               List available tools for this role\n\
         /clear               Clear conversation history\n\
         /history             Show recent messages\n\
         /save <file>         Save conversation to a JSONL file\n\
         /load <file>         Load conversation from a JSONL file\n\
         /pause               Pause at the next tool-round boundary\n\
         /resume              Resume from a pause\n\
         /cancel              Abort the running task (same as Ctrl-C)\n\
         /pending             List persisted pending ask dialogs\n\
         /stream [on|off]     Toggle streaming output\n\
         /fork [file]         Export a resumable snapshot (forks the session)\n\
         /tasks               List the task board\n\
         /planmode [on|off]   Toggle plan mode (read-only planning; output via plan approval)\n\
         /code2book [topic]    Generate a reviewed outline and propose book tasks (default: whole project)\n\
         /book-outline <topic> Produce a reviewed code-to-book outline\n\
         /book-outline --migrate <id> Recheck a prior outline at HEAD as a new edition\n\
         /memory status | recall <query> | retain <id> <text>    Project memory without a model turn\n\
         /book-read <id> sync    Send only changed summaries to project memory\n\
         /book-read <id> index   Send lesson summaries to the configured memory backend\n\
         /book-read <id> recall <key>   Preview bridge evidence without model calls\n\
         /book-read <id> plan    Preview automatic checks without model calls\n\
         /book-read <id> <key> <model> [auto|general|actor|terms|scope|spoiler|analogy|facts|bridge]\n\
         /book-plan <id>       Propose board tasks for a reviewed outline\n\
         /learn-plan outline:<id> Reuse a reviewed outline in learning planning\n\
         /book-write [--force] <id>/<chapter>/<article> Write or reuse one article\n\
         /book-write --polish <suggestion-id> <id>/<chapter>/<article> Revise one selected field\n\
         /book-write --history <id>/<chapter>/<article> List archived editions\n\
         /book-write --show <version> <id>/<chapter>/<article> Preview an archived edition\n\
         /book-write --restore <version> <id>/<chapter>/<article> Restore a validated edition\n\
         /book-write --impact <id> Compare pinned sources with HEAD without writing\n\
         /book-write --incremental <id> Recheck articles in book order\n\
         /book-export <id>/<chapter>/<article> html  Preview one reviewed article\n\
         /book-export <id> <md|html|both> Export reviewed articles\n\
         /wf <name> [topic]   Run a named workflow (topic required except for code2book)\n\
         /wf-runs             List resumable workflow checkpoints\n\
         /wf-resume <wf_id>   Resume a failed workflow from its checkpoint\n\
         /help                Show this help\n\
         /exit | /quit        Exit the chat",
    );
}

/// Truncate a string for log display, keeping the head and adding an
/// ellipsis when trimmed. Used so we don't dump multi-kilobyte model
/// responses into a log file.
fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    let mut out = String::with_capacity(end + 8);
    out.push_str(&s[..end]);
    out.push_str(" …[+");
    out.push_str(&(s.len() - end).to_string());
    out.push_str("B]");
    out
}

/// Emit the "config loaded" block to the chat log. The block has:
///
/// - a one-line header with summary counts (so `grep`/`rg` on the
///   log file can land on the right event without parsing the body)
/// - the project + global file paths that the loader actually
///   consulted, with `(none)` markers when a layer is empty
/// - the per-role reverse map (`role_id <- file`)
/// - the per-model reverse map (`model_id <- file`)
///
/// Duplicate entries (project overrides global) are kept in load
/// order — the **first** entry per id is the effective source.
/// This matches `config_layer::ResolvedSources` semantics, so
/// "what would the loader actually use" can be derived by taking
/// the head of each list.
fn emit_config_loaded(log: &super::chatlog::ChatLog, sources: &config_layer::ResolvedSources) {
    let mut body: Vec<String> = Vec::new();

    body.push(format!(
        "project_agents = {}",
        sources.project_agents.as_deref().unwrap_or("(none)")
    ));
    body.push(format!(
        "project_models = {}",
        sources.project_models.as_deref().unwrap_or("(none)")
    ));
    body.push(format!("global[{}]", sources.global.len()));
    if sources.global.is_empty() {
        body.push(
            "  (none found; checked ~/.latte/models.{yaml,yml,toml} and ~/.latte/models.d/)".into(),
        );
    } else {
        for src in &sources.global {
            body.push(format!("  {src}"));
        }
    }

    if !sources.cli_overrides.is_empty() {
        body.push(format!("cli_overrides[{}]", sources.cli_overrides.len()));
        for ov in &sources.cli_overrides {
            body.push(format!("  {ov}"));
        }
    }

    body.push(format!("roles[{}] -> file", sources.role_files.len()));
    if sources.role_files.is_empty() {
        body.push("  (no role declared in any scanned file; using built-in defaults)".into());
    } else {
        for (id, files) in &sources.role_files {
            body.push(format!("  {id} <- {}", files.join(", ")));
        }
    }

    body.push(format!("models[{}] -> file", sources.model_files.len()));
    if sources.model_files.is_empty() {
        body.push(
            "  (no model id extracted from any scanned file; YAML global models listed above)"
                .into(),
        );
    } else {
        for (id, files) in &sources.model_files {
            body.push(format!("  {id} <- {}", files.join(", ")));
        }
    }

    let header = [
        ("roles", sources.role_files.len().to_string()),
        ("models", sources.model_files.len().to_string()),
        ("global", sources.global.len().to_string()),
    ];
    log.block("info", "config loaded", &header, &body);
}
fn parse_tier(s: &str) -> AnyResult<ModelTier> {
    ModelTier::parse(s).map_err(|e| -> Box<dyn std::error::Error> { e.into() })
}

fn save_session(path: &str, msgs: &[Message]) -> AnyResult {
    let file = std::fs::File::create(path)?;
    let mut writer = BufWriter::new(file);
    for m in msgs {
        let line = serde_json::to_string(m)?;
        writeln!(writer, "{}", line)?;
    }
    Ok(())
}

fn load_session(path: &str) -> AnyResult<Vec<Message>> {
    let content = std::fs::read_to_string(path)?;
    let mut msgs = Vec::new();
    for (lineno, line) in content.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let m: Message = match serde_json::from_str(line) {
            Ok(m) => m,
            Err(e) => {
                // 旧格式存档：content 是裸 string（latte-ai 把 Message.content
                // 改成 Vec<ContentPart> 之前 save_session 写出的文件）。
                // 包一层 Text part 兼容载入，否则老存档永远 resume 不了。
                #[derive(serde::Deserialize)]
                struct LegacyMessage {
                    role: MsgRole,
                    content: String,
                }
                let legacy: LegacyMessage = serde_json::from_str(line)
                    .map_err(|_| format!("{} line {}: {e}", path, lineno + 1))?;
                Message {
                    role: legacy.role,
                    content: vec![latte_ai::models::ContentPart::text(&legacy.content)],
                    tool_call_id: None,
                    tool_calls: None,
                }
            }
        };
        msgs.push(m);
    }
    Ok(msgs)
}

/// 常驻输入任务提交上来的一条输入。
enum InputEvent {
    Line(String),
    /// Ctrl-D（空行）或终端关闭。
    Eof,
}

/// 输入队列：常驻按键线程 → 消费方（REPL 主循环 / ask 选择器）。
///
/// 为什么要队列：`read_user_line` 原来只在两个 turn **之间**被调用，
/// turn 期间没有任何东西在读 stdin——用户在等待的几十分钟里看不到自己
/// 打的字，也没法预先排下一条消息。实测实锤：turn 中打的字在日志里的
/// 位置晚于 `TurnEnd`，说明回显发生在 turn 结束之后。
///
/// 改成常驻读取后：输入行始终活着，turn 期间提交的行排队、turn 结束后
/// 依次消费——与 UI 的「发送框始终可用」语义一致。
///
/// receiver 用 `tokio::sync::Mutex` 包住：同一时刻只允许一个消费方等行。
/// REPL 只在 turn 之间等行，而 `ask` 只在 turn 之内出现，两者不重叠；
/// 加锁是把这个前提显式化，避免将来有人在 idle 期发 ask 时静默抢走
/// 用户本要发给 REPL 的那一行。
#[allow(clippy::type_complexity)]
fn input_queue() -> &'static (
    tokio::sync::mpsc::UnboundedSender<InputEvent>,
    tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<InputEvent>>,
) {
    static Q: std::sync::OnceLock<(
        tokio::sync::mpsc::UnboundedSender<InputEvent>,
        tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<InputEvent>>,
    )> = std::sync::OnceLock::new();
    Q.get_or_init(|| {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (tx, tokio::sync::Mutex::new(rx))
    })
}

/// 起常驻按键线程（幂等）。只在分离模式下有意义。
///
/// 用**专用 OS 线程**而不是 tokio 任务：终端读取是阻塞 IO，放在
/// 线程里可以直接同步持锁（`parking_lot`），不必在 await 上跨锁；
/// 也不会占用执行器的 worker。
fn spawn_input_thread() {
    use super::split_screen::{apply_key, KeyOutcome};
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let tx = input_queue().0.clone();
    std::thread::Builder::new()
        .name("latte-input".into())
        .spawn(move || {
            loop {
                // 读事件（阻塞）。终端关闭时 read 报错 → 报 EOF 收尾。
                let ev = match crossterm::event::read() {
                    Ok(ev) => ev,
                    Err(_) => {
                        let _ = tx.send(InputEvent::Eof);
                        return;
                    }
                };
                let key = match ev {
                    crossterm::event::Event::Key(k)
                        if k.kind == crossterm::event::KeyEventKind::Press =>
                    {
                        k
                    }
                    // 粘贴：整段一次插入，换行折成空格。
                    crossterm::event::Event::Paste(text) => {
                        let cleaned = super::split_screen::normalize_pasted(&text);
                        if !cleaned.is_empty() {
                            if let Some(ui) = split_ui().lock().as_mut() {
                                ui.buf.insert_str(&cleaned);
                                ui.redraw();
                            }
                        }
                        continue;
                    }
                    // 尺寸变化：重画 viewport（历史已在 scrollback，由终端重排）。
                    crossterm::event::Event::Resize(_, _) => {
                        if let Some(ui) = split_ui().lock().as_mut() {
                            ui.redraw();
                        }
                        continue;
                    }
                    _ => continue,
                };
                // 持锁只在这一小段内，且不跨越任何 await。
                let mut g = split_ui().lock();
                let Some(ui) = g.as_mut() else {
                    // 分离模式已退出（/quit 后）：线程收尾。
                    return;
                };
                match apply_key(&mut ui.buf, key) {
                    KeyOutcome::Submit(line) => {
                        ui.history.push(&line);
                        let prompt = ui.prompt_text().to_string();
                        ui.redraw();
                        drop(g);
                        // 提交的行也进历史区，否则回车后它就消失了。
                        ui_emit(&format!("{prompt}{line}"));
                        // 控制命令走带外：队列的消费方在 turn 期间正忙，
                        // 排队会让 /pause 等到 turn 结束才生效（实测失效）。
                        if handle_out_of_band(&line) {
                            continue;
                        }
                        // turn 进行中提交的行会排队，turn 结束后才消费。
                        // 不提示的话用户以为"没反应"——尤其是又发了一个
                        // `/wf` 却看不到任何输出的时候。
                        //
                        // 例外：ask 挂起时输入行归 ask 所有，那条会被立刻
                        // 取走作答，不算排队。
                        if turn_in_flight().load(std::sync::atomic::Ordering::SeqCst)
                            && !latte_agent_core::choice::has_any_pending()
                        {
                            ui_emit("  ⏳ 当前有任务在跑，本条已排队（Ctrl-C 可中止当前任务）");
                        }
                        if tx.send(InputEvent::Line(line)).is_err() {
                            return;
                        }
                    }
                    KeyOutcome::Eof => {
                        drop(g);
                        let _ = tx.send(InputEvent::Eof);
                        return;
                    }
                    // Ctrl-C 分两级，对齐终端习惯（curl / 多数 REPL）：
                    // turn 进行中 → 中止本轮（相当于 UI 的
                    // `/chat/cancel-turn`）；空闲 → 只清输入行。
                    //
                    // 只清行不中止是反直觉的：用户在一个跑了十几分钟的
                    // turn 里按 Ctrl-C，期望的是"停下来"。
                    KeyOutcome::Interrupt => {
                        ui.redraw();
                        drop(g);
                        if turn_in_flight().load(std::sync::atomic::Ordering::SeqCst) {
                            turn_cancel_flag().store(true, std::sync::atomic::Ordering::SeqCst);
                            ui_emit("^C 正在中止本轮…");
                        } else {
                            ui_emit("^C");
                        }
                    }
                    KeyOutcome::Redraw => ui.redraw(),
                    KeyOutcome::HistoryPrev => {
                        let cur = ui.buf.text();
                        if let Some(prev) = ui.history.prev(&cur) {
                            ui.buf.set(&prev);
                            ui.redraw();
                        }
                    }
                    KeyOutcome::HistoryNext => {
                        if let Some(next) = ui.history.next() {
                            ui.buf.set(&next);
                            ui.redraw();
                        }
                    }
                    KeyOutcome::Ignored => {}
                }
            }
        })
        .ok();
}

/// 会话级流式开关，对齐 UI 的 `POST /api/chat/stream-mode`。
///
/// 共享 `AtomicBool`：`AgentRunner` 每次调用前读它，所以运行中改也生效。
fn cli_stream_mode() -> Arc<std::sync::atomic::AtomicBool> {
    static M: std::sync::OnceLock<Arc<std::sync::atomic::AtomicBool>> = std::sync::OnceLock::new();
    M.get_or_init(|| Arc::new(std::sync::atomic::AtomicBool::new(true)))
        .clone()
}

// Resolve aliases before validating the topic. Preserve whitespace inside
// the topic, including paths and literal examples supplied by the user.
fn workflow_invocation(line: &str) -> Result<(&str, &str), String> {
    fn split(input: &str) -> (&str, &str) {
        let input = input.trim();
        input.split_once(char::is_whitespace)
            .map_or((input, ""), |(head, tail)| (head, tail.trim_start()))
    }
    let (cmd, args) = split(line);
    let (name, topic) = if cmd == "/wf" {
        split(args)
    } else {
        (book_workflow_command(cmd).ok_or_else(|| format!("未知工作流命令 {cmd}"))?, args)
    };
    if name.is_empty() {
        return Err("usage: /wf <name> [topic…]".into());
    }
    if topic.is_empty() && name != "code2book" {
        return Err(if cmd == "/wf" {
            format!("usage: /wf {name} <topic…>（topic 不能为空）")
        } else {
            format!("{cmd} 需要目标或已审核的大纲引用")
        });
    }
    Ok((name, topic))
}

fn book_workflow_command(command: &str) -> Option<&'static str> {
    match command {
        "/code2book" => Some("code2book"),
        "/book-outline" => Some("book_outline"),
        "/book-plan" => Some("code2book_plan"),
        "/book-write" => Some("code2book_write_article"),
        "/book-export" => Some("code2book_export"),
        "/learn-plan" => Some("learn_plan"),
        _ => None,
    }
}

/// 这一行是不是本 REPL 认得的斜杠命令（含带参数的形式）。
///
/// 用于 ask 拒收误输入：只认**已知命令**，避免把以 `/` 开头的合法答案
/// （比如 `/usr/local/lib` 这样的路径）也拒掉。
fn is_known_command(line: &str) -> bool {
    const CMDS: &[&str] = &[
        "/exit",
        "/quit",
        "/help",
        "/roles",
        "/role",
        "/model",
        "/status",
        "/tools",
        "/clear",
        "/history",
        "/save",
        "/load",
        "/pause",
        "/resume",
        "/cancel",
        "/pending",
        "/stream",
        "/fork",
        "/tasks",
        "/code2book",
        "/book-outline",
        "/book-plan",
        "/memory",
        "/book-read",
        "/book-write",
        "/book-export",
        "/learn-plan",
        "/wf",
        "/wf-runs",
        "/wf-resume",
        "/planmode",
    ];
    let head = line.split_whitespace().next().unwrap_or("");
    CMDS.contains(&head)
}

/// 控制命令的**带外**处理：在输入线程里立即执行，不进行列队。
///
/// 返回 `true` = 已处理，该行不该再进队列。
///
/// 为什么必须带外：普通输入走 `mpsc` 队列，而队列的消费方（REPL 主循环）
/// 在 turn 期间正忙——排队的行要等 turn 结束才执行。对 `/pause` 来说这
/// 等于**完全失效**：实测 `/pause` 在 turn 里输入后，`⏸ 已暂停` 出现在
/// `TurnEnd` 之后（12144 → 13431），而想暂停的恰恰是那个正在跑的 turn。
///
/// 这里只放"改标志位"这类瞬时、同步、无 IO 的命令。任何需要 await 或
/// 产生长输出的命令都不该进来——输入线程一卡，按键就没人读了。
fn handle_out_of_band(line: &str) -> bool {
    use std::sync::atomic::Ordering;
    match line.trim() {
        "/pause" => {
            if cli_pause_gate().pause_with_reason("用户手动暂停（/pause）") {
                ui_emit("⏸ 已暂停；用 /resume 继续（在工具轮边界生效）");
                ui_set_activity(Some("已暂停"));
            } else {
                ui_emit("已经是暂停状态");
            }
            true
        }
        "/resume" => {
            match cli_pause_gate().resume() {
                Some(ms) => {
                    ui_emit(&format!("▶ 已恢复（暂停了 {:.1}s）", ms as f64 / 1000.0));
                    ui_set_activity(None);
                    // 输入线程不能 await；把唤醒交回 REPL 主循环。
                    if split_ui().lock().is_some() {
                        let _ = input_queue()
                            .0
                            .send(InputEvent::Line("/__goal_resume".into()));
                    }
                }
                None => ui_emit("当前没有暂停"),
            }
            true
        }
        // 流式开关：只是一个标志位，适合带外（运行中也能切）。
        //
        // 参数必须显式校验：第一版只匹配 `"/stream on"|"/stream off"|
        // "/stream"` 三个精确串，于是 `/stream maybe` 一个都不中，当普通
        // 输入进了队列，又被 handle_command 的 `"/stream"` 分支（只看
        // 首词）当合法吞掉——用户打错参数**完全没有反馈**（实测复现）。
        s if s.trim_start().starts_with("/stream") => {
            let arg = s.trim().strip_prefix("/stream").unwrap_or("").trim();
            let cur = cli_stream_mode().load(Ordering::SeqCst);
            let next = match arg {
                "on" => Some(true),
                "off" => Some(false),
                "" => Some(!cur), // 裸 /stream = 切换
                _ => None,
            };
            match next {
                Some(v) => {
                    cli_stream_mode().store(v, Ordering::SeqCst);
                    ui_emit(&format!("流式输出：{}", if v { "开" } else { "关" }));
                }
                None => ui_emit(&format!(
                    "未知参数 '{arg}'；用法：/stream [on|off]（省略参数则切换）"
                )),
            }
            true
        }
        // `/cancel` 是 Ctrl-C 的显式写法——有些终端把 Ctrl-C 交给了
        // 外层（tmux/ssh 转发配置），留一条文字入口。
        "/cancel" => {
            if turn_in_flight().load(Ordering::SeqCst) {
                turn_cancel_flag().store(true, Ordering::SeqCst);
                ui_emit("⛔ 正在中止当前任务…");
            } else {
                ui_emit("当前没有正在跑的任务");
            }
            true
        }
        _ => false,
    }
}

/// CLI 的会话级暂停门，对齐 UI 的 ⏸/▶。
///
/// 原来 CLI 的 workflow ctx 传的是 `agent_pause_gate: None`，所以 chat 里
/// **完全没有暂停能力**：一个跑到一半的 workflow 想让它停一下（比如
/// 先去改个配置、或让位给别的活）做不到，只能 Ctrl-C 整个中止。
///
/// 暂停是在**工具轮边界**生效的（`AgentRunner` 在每轮工具调用前查门），
/// 所以不会打断正在飞的 HTTP 请求，比中止温和。
fn cli_pause_gate() -> Arc<latte_agent_core::pause_gate::AgentPauseGate> {
    static G: std::sync::OnceLock<Arc<latte_agent_core::pause_gate::AgentPauseGate>> =
        std::sync::OnceLock::new();
    G.get_or_init(|| latte_agent_core::pause_gate::AgentPauseGate::new("cli-session"))
        .clone()
}

/// 把一个长任务跑成"可被 Ctrl-C 中止"的。
///
/// 返回 `None` = 用户中止（future 被丢弃，在途 HTTP 与工具循环一起停）。
///
/// 为什么要抽出来：`turn_in_flight` 原来只在 `ChatSession::turn()` 里
/// 置位，于是 `/wf`、`/wf-resume` 这类**斜杠命令里跑的 workflow** 不在
/// 保护范围内——按 Ctrl-C 走的是"空闲"分支（只清输入行），一个跑了几
/// 十分钟的 workflow 根本停不下来（实测复现）。
///
/// 只在分离模式下启用取消：非 TTY 没有 Ctrl-C 来源，直接 await 保持
/// 原路径不变。
async fn run_cancellable<F, T>(fut: F) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    use std::sync::atomic::Ordering;
    if split_ui().lock().is_none() {
        return Some(fut.await);
    }
    turn_cancel_flag().store(false, Ordering::SeqCst);
    turn_in_flight().store(true, Ordering::SeqCst);
    let cancel_watch = async {
        loop {
            if turn_cancel_flag().load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    };
    let out = tokio::select! {
        r = fut => Some(r),
        _ = cancel_watch => None,
    };
    turn_in_flight().store(false, Ordering::SeqCst);
    out
}

// A failed local command keeps the REPL alive, but a piped invocation
// must report failure even when no manager turn ran.
fn workflow_error(message: String) -> AnyResult {
    if io::stdout().is_terminal() {
        ui_out(&message);
        Ok(())
    } else {
        Err(message.into())
    }
}

// A piped /quit can end the runtime before the local renderer sees
// WorkflowFinished. Wait for queued events after dropping the run context.
// A pending choice can retain a sender, so never wait for it indefinitely.
async fn finish_local_renderer(mut renderer: tokio::task::JoinHandle<()>) {
    if tokio::time::timeout(std::time::Duration::from_secs(1), &mut renderer).await.is_err() {
        renderer.abort();
    }
}

/// 直接跑一个命名 workflow（`/wf <name> <topic>`）。
///
/// 对齐 UI 的 `POST /api/workflows/run`。原来 chat 里只能靠 manager
/// 自己决定调 `workflow` 工具——想指定跑哪个都做不到。
async fn cmd_run_workflow(
    merged: &AgentConfig,
    resolver: &ModelResolver,
    default_params: &GenerateParams,
    cwd: &Path,
    name: &str,
    topic: &str,
) -> AnyResult {
    let wf = match latte_agent_core::workflow::load_workflow(name, cwd) {
        Ok(wf) => wf,
        Err(e) => {
            let avail = latte_agent_core::workflow::list_workflows(cwd)
                .iter()
                .map(|(n, _)| n.clone())
                .collect::<Vec<_>>()
                .join(", ");
            return workflow_error(format!("{e}\n可用 workflow: {avail}"));
        }
    };
    // A user-selected local plan/export has no manager dispatch to review.
    // Keep terminal events (including choices), without sending the command
    // to the session's routing advisor. Custom model steps retain that review.
    let local_article = name == latte_agent_core::code2book::ARTICLE_WORKFLOW
        && wf.steps.iter().all(|step| step.book_action.is_some()
            || (step.no_advisor && step.max_tool_calls == Some(0)));
    let (events, local_renderer) = if local_article || (matches!(name, "code2book_plan" | "code2book_export")
        && wf.steps.iter().all(|step| step.book_action.is_some() || step.submit_plan_from.is_some()))
    {
        let (tx, rx) = tokio::sync::broadcast::channel(256);
        let renderer = spawn_cli_workflow_event_consumer_with(rx, terminal_ask_answerer());
        (tx, Some(renderer))
    } else {
        (cli_session_event_tx().clone(), None)
    };
    let ctx = cli_workflow_ctx_on(
        Arc::new(merged.clone()),
        Arc::new(resolver.clone()),
        default_params.clone(),
        cwd.to_path_buf(),
        events,
    );
    ui_out(&format!("▶ 运行 workflow '{name}'…（Ctrl-C 可中止）"));
    let outcome = run_cancellable(latte_agent_core::workflow::run_workflow(&wf, topic, &ctx)).await;
    drop(ctx);
    if let Some(renderer) = local_renderer {
        finish_local_renderer(renderer).await;
    }
    match outcome {
        Some(Ok(out)) => { ui_out(&out); Ok(()) },
        Some(Err(e)) => workflow_error(format!("workflow '{name}' 失败：{e}")),
        None => {
            ui_set_activity(None);
            workflow_error("⛔ workflow 已中止（Ctrl-C）；用 /wf-runs 查看可续跑的 checkpoint".into())
        }
    }
}

/// 从 checkpoint 续跑一个失败的 workflow（`/wf-resume <wf_id>`）。
///
/// 对齐 UI 的 `POST /api/workflows/resume`。这是**功能缺口里最实际的
/// 一个**：checkpoint 已经写在 `.latte/workflow-runs/` 里，但 CLI 没有
/// 读回的入口——一个跑了 40 分钟失败的 workflow 在 chat 里只能从头再来，
/// 而 workflow 工具返回的错误提示里恰恰写着"用上面的 wf_id 以 resume
/// 参数续跑"。
///
/// workflow 名与 topic 都从 checkpoint 里取，不需要用户重新输入。
async fn cmd_resume_workflow(
    merged: &AgentConfig,
    resolver: &ModelResolver,
    default_params: &GenerateParams,
    cwd: &Path,
    wf_id: &str,
) -> AnyResult {
    let ckpt = match latte_agent_core::workflow::load_checkpoint(cwd, wf_id) {
        Ok(c) => c,
        Err(e) => {
            return workflow_error(format!("读不到 checkpoint '{wf_id}'：{e}"));
        }
    };
    let wf = match latte_agent_core::workflow::load_workflow(&ckpt.workflow_name, cwd) {
        Ok(wf) => wf,
        Err(e) => {
            return workflow_error(format!(
                "checkpoint 指向的 workflow '{}' 加载失败：{e}",
                ckpt.workflow_name
            ));
        }
    };
    let ctx = cli_workflow_ctx(
        Arc::new(merged.clone()),
        Arc::new(resolver.clone()),
        default_params.clone(),
        cwd.to_path_buf(),
    );
    ui_out(&format!(
        "▶ 续跑 '{}'（wf_id={wf_id}）；已完成的 step 会被跳过",
        ckpt.workflow_name
    ));
    let topic = ckpt.topic.clone();
    match run_cancellable(latte_agent_core::workflow::run_workflow_resume(
        &wf, &topic, &ctx, wf_id,
    ))
    .await
    {
        Some(Ok(out)) => { ui_out(&out); Ok(()) },
        Some(Err(e)) => workflow_error(format!("续跑失败：{e}")),
        None => {
            ui_set_activity(None);
            workflow_error("⛔ 续跑已中止（Ctrl-C）；checkpoint 仍在，可再次 /wf-resume".into())
        }
    }
}

/// 列出可续跑的 workflow（`.latte/workflow-runs/` 下的 checkpoint）。
fn cmd_list_workflow_runs(cwd: &Path) {
    let dir = cwd.join(".latte").join("workflow-runs");
    let mut rows: Vec<(String, String)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            // checkpoint 落盘名形如 `wf-<workflow>-<micros>.jsonl`。
            let Some(id) = name.strip_suffix(".jsonl") else {
                continue;
            };
            let when = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .map(|t| {
                    let secs = t
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    format!("{secs}")
                })
                .unwrap_or_default();
            rows.push((id.to_string(), when));
        }
    }
    if rows.is_empty() {
        ui_out(&format!("没有可续跑的 workflow（{}）", dir.display()));
        return;
    }
    rows.sort_by(|a, b| b.1.cmp(&a.1)); // 新的在前
    let mut buf = format!("可续跑的 workflow（{} 个）：", rows.len());
    for (id, _) in rows.iter().take(20) {
        buf.push_str(&format!("\n  {id}"));
    }
    buf.push_str("\n用 `/wf-resume <wf_id>` 续跑");
    ui_out(&buf);
}

/// 读一行用户输入。
///
/// 分离模式（TTY）走 `SplitScreen` 的按键循环；非 TTY 走原来的
/// `print! + read_line`，**逐字节不变**——CLI 侧 e2e 全都 grep stdout。
///
/// 返回 `None` = EOF（Ctrl-D 或管道读完），调用方退出 REPL。
async fn read_user_line(prompt: &str) -> io::Result<Option<String>> {
    // 非分离模式：原路径，逐字节不变（CLI 侧 e2e 全都 grep stdout）。
    if split_ui().lock().is_none() {
        let mut out = io::stdout();
        print!("{prompt}");
        out.flush()?;
        let mut line = String::new();
        let n = io::stdin().lock().read_line(&mut line)?;
        if n == 0 {
            println!();
            return Ok(None);
        }
        return Ok(Some(line));
    }
    // 分离模式：提示符交给常驻按键线程渲染，这里只等队列里的行。
    // 输入行因此在 turn 期间也是活的——用户能看到自己打的字、能预先
    // 排下一条消息（改造前这段时间输入行是死的）。
    if let Some(ui) = split_ui().lock().as_mut() {
        ui.set_prompt(prompt.to_string());
    }
    spawn_input_thread();
    let mut rx = input_queue().1.lock().await;
    match rx.recv().await {
        Some(InputEvent::Line(line)) => Ok(Some(line)),
        Some(InputEvent::Eof) | None => Ok(None),
    }
}

/// Default directory for auto-saved sessions (used when a turn fails
/// and the user didn't specify a path). Created on demand.
fn default_save_dir() -> std::path::PathBuf {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    home.join(".latte").join("chat-saves")
}

#[cfg(test)]
mod tests {
    use super::*;
    use latte_ai::models::Role as MsgRole;

    fn msg(role: MsgRole, content: &str) -> Message {
        match role {
            MsgRole::System => Message::system(content),
            MsgRole::User => Message::user(content),
            MsgRole::Assistant => Message::assistant(content),
            MsgRole::Tool => Message::tool_result("call_test", content),
        }
    }

    // ─── CLI 阻塞式 ask（修复静默挂死）────────────────────────────

    fn opt(label: &str, desc: &str) -> latte_agent_core::controller::ChoiceOption {
        let mut o = latte_agent_core::controller::ChoiceOption::default();
        o.label = label.into();
        o.description = desc.into();
        o
    }

    fn choice_event(
        choice_id: &str,
        wait: bool,
        multi: bool,
    ) -> latte_agent_core::controller::ChatEvent {
        latte_agent_core::controller::ChatEvent::ChoiceRequested {
            role_id: "tutor".into(),
            choice_id: choice_id.into(),
            question: "你的目标是什么？".into(),
            // 多题弹框协议（pi-dev 引入 ChoiceQuestion 时漏更新了这个
            // CLI 测试 helper，导致 --tests 编译一直是坏的）：单题形态
            // 走 question/options，questions 留空。
            questions: vec![],
            document_path: String::new(),
            document_markdown: String::new(),
            multi,
            layout: String::new(),
            allow_upload: false,
            wait,
            options: vec![opt("搞懂代码机制", "读源码"), opt("做调优", "调参数")],
        }
    }

    /// 预设答案的回答器（替代读 stdin）。
    fn canned_answerer(answer: Option<&'static str>) -> AskAnswerer {
        Arc::new(move |_req: AskRequest| Box::pin(async move { answer.map(|s| s.to_string()) }))
    }

    /// PlanTask → ImportTask 的 serde 往返转换（CLI 导入闭环用）：
    /// 字段名/别名两边一致，子任务树与 paths 必须保真。
    #[test]
    fn plan_task_converts_to_import_task_losslessly() {
        let pt = latte_agent_core::controller::PlanTask {
            title: "实现 ringbuf 读写".into(),
            description: "核心结构 + 边界条件".into(),
            priority: Some(1),
            labels: vec!["core".into()],
            task_type: Some("feature".into()),
            workflow: None,
            needs_split: true,
            paths: vec!["src/".into()],
            artifact_paths: Some(vec!["src/".into()]),
            // 依赖引用写的是同批任务的标题（新任务还没有 id）。
            depends_on: vec!["补单测".into()],
            subtasks: vec![latte_agent_core::controller::PlanTask {
                title: "补单测".into(),
                description: String::new(),
                priority: None,
                labels: vec![],
                task_type: None,
                workflow: None,
                needs_split: false,
                paths: vec![],
                artifact_paths: Some(vec![]),
                depends_on: vec![],
                subtasks: vec![],
            }],
        };
        let v = serde_json::to_value(&pt).expect("serialize PlanTask");
        let it: latte_agent_ui_server::tasks::ImportTask =
            serde_json::from_value(v).expect("deserialize ImportTask");
        assert_eq!(it.title, "实现 ringbuf 读写");
        assert_eq!(it.priority, Some(1));
        assert_eq!(it.labels, vec!["core".to_string()]);
        assert_eq!(it.paths, vec!["src/".to_string()]);
        assert_eq!(it.artifact_paths, Some(vec!["src/".to_string()]));
        assert_eq!(
            it.depends_on,
            vec!["补单测".to_string()],
            "depends_on 必须无损透传到 ImportTask，否则拆分产出的顺序约束在导入时全丢"
        );
        assert!(
            it.needs_split,
            "needs_split 必须无损透传到 ImportTask，否则拆分类 workflow 的标记在导入时丢失"
        );
        assert!(!it.subtasks[0].needs_split, "子任务的 false 缺省");
        assert_eq!(it.subtasks.len(), 1);
        assert_eq!(it.subtasks[0].title, "补单测");
        assert_eq!(it.subtasks[0].priority, None);
    }

    /// 核心回归：阻塞式 ask 必须被终端消费者回答，工具调用得以继续。
    ///
    /// 修复前这里会永久挂起——事件广播进无人订阅的通道，而唯一能
    /// `choice::resolve` 的入口在 ui-server 的 HTTP 端点里。
    #[tokio::test]
    async fn blocking_ask_gets_answered_from_cli_consumer() {
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let task = spawn_cli_workflow_event_consumer_with(rx, canned_answerer(Some("做调优")));

        let id = "choice-cli-test-1";
        let ev = choice_event(id, true, false);
        // 顺序同真实 ask 工具：先 register 再广播。
        let waiter = latte_agent_core::choice::register(id, ev.clone(), tx.clone());
        tx.send(ev).unwrap();

        // 修复前这个 await 永不返回，靠 timeout 把「挂死」变成断言失败。
        let answer = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("阻塞 ask 必须在 5s 内拿到答案（挂死回归）")
            .expect("通道不该被关闭");
        assert_eq!(answer, "做调优");

        drop(tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    #[tokio::test]
    async fn cli_delegate_ask_reaches_the_model_and_returns_the_terminal_answer() {
        use wiremock::{matchers::method, Mock, MockServer, Request, ResponseTemplate};

        let server = MockServer::start().await;
        let reply = |message, finish_reason| {
            serde_json::json!({
                "id":"cli-delegate-test", "object":"chat.completion", "created":0, "model":"stub",
                "choices":[{"index":0,"message":message,"finish_reason":finish_reason}],
                "usage":{"prompt_tokens":10,"completion_tokens":10,"total_tokens":20}
            })
        };
        Mock::given(method("POST"))
            .and(|request: &Request| {
                let request: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                request["tools"].as_array().is_some_and(|tools| {
                    tools.iter().any(|tool| tool["function"]["name"] == "ask" || tool["name"] == "ask")
                })
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(reply(
                serde_json::json!({"role":"assistant","content":null,"tool_calls":[{
                    "id":"ask-terminal","type":"function","function":{"name":"ask","arguments":serde_json::json!({
                        "question":"Which terminal option?","options":[{"label":"continue","description":"Go ahead"}]
                    }).to_string()}
                }]}), "tool_calls",
            )))
            .up_to_n_times(1)
            .mount(&server).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(reply(
                serde_json::json!({"role":"assistant","content":"The terminal specialist finished successfully."}), "stop",
            )))
            .mount(&server).await;
        let mut cfg = AgentConfig::default();
        cfg.models.models = vec![serde_json::from_value(serde_json::json!({
            "name":"stub", "api":"openai", "provider":"test", "base_url":server.uri(),
            "api_key":"test-key", "context_window":32000, "max_tokens":256, "tier":"standard"
        }))
        .unwrap()];
        let role = serde_json::from_value(serde_json::json!({
            "id":"terminal-ask-worker", "name":"Terminal worker", "category":"execution",
            "model_tier":"standard", "model_chain":["stub"], "tools":["ask"]
        }))
        .unwrap();
        cfg.roles.insert("terminal-ask-worker".into(), role);
        let resolver = Arc::new(ModelResolver::from_config(&cfg).unwrap());
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let consumer = spawn_cli_workflow_event_consumer_with(
            rx,
            canned_answerer(Some("unique terminal answer")),
        );
        let tm = build_tool_manager(&[]).await.unwrap();
        register_delegate_tool(
            &tm,
            Arc::new(cfg),
            resolver,
            GenerateParams::default(),
            Arc::new(Semaphore::new(2)),
            Some(15),
            Arc::new(latte_agent_core::trace::NullSink),
            tx,
        )
        .await
        .unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            tm.execute(
                "delegate",
                serde_json::json!({
                    "role":"terminal-ask-worker", "task":"clarify this terminal task"
                }),
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(result["response"].as_str().unwrap().contains("finished successfully"));
        assert!(server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|request| {
                String::from_utf8_lossy(&request.body).contains("unique terminal answer")
            }));
        consumer.abort();
    }

    #[tokio::test]
    async fn cancelling_a_terminal_question_releases_input_for_the_next_dispatch() {
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let (opened, mut prompts) = tokio::sync::mpsc::unbounded_channel();
        let answerer: AskAnswerer = Arc::new(move |req| {
            let opened = opened.clone();
            Box::pin(async move {
                opened.send(req.question.clone()).unwrap();
                if req.question == "first dispatch" {
                    std::future::pending().await
                } else {
                    Some("answer for second dispatch".into())
                }
            })
        });
        let task = spawn_cli_workflow_event_consumer_with(rx, answerer);
        let request = |id, question: &str| {
            let mut event = choice_event(id, true, false);
            if let latte_agent_core::controller::ChatEvent::ChoiceRequested {
                question: text, ..
            } = &mut event
            {
                *text = question.into();
            }
            let answer = latte_agent_core::choice::register(id, event.clone(), tx.clone());
            tx.send(event).unwrap();
            answer
        };
        let first = request("choice-cli-first-dispatch", "first dispatch");
        let second = request("choice-cli-second-dispatch", "second dispatch");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), prompts.recv())
                .await
                .unwrap()
                .as_deref(),
            Some("first dispatch")
        );
        latte_agent_core::choice::cancel("choice-cli-first-dispatch");
        assert!(first.await.is_err());
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), second)
                .await
                .unwrap()
                .unwrap(),
            "answer for second dispatch"
        );
        assert_eq!(prompts.recv().await.as_deref(), Some("second dispatch"));
        drop(tx);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn terminal_delegate_watchdog_excludes_session_pause() {
        let gate = latte_agent_core::pause_gate::AgentPauseGate::new("terminal-test");
        gate.pause();
        let clock = latte_agent_core::choice::AskWaitScope::new(Some(gate.clone()));
        let probe = latte_agent_core::activity::ActivityProbe::new();
        let watchdog = watch_delegate_turn(
            std::future::pending::<()>(),
            &clock,
            &probe,
            Duration::from_millis(100),
            Some(Duration::from_millis(1000)),
        );
        tokio::pin!(watchdog);
        assert!(
            tokio::time::timeout(Duration::from_millis(650), watchdog.as_mut())
                .await
                .is_err()
        );
        gate.resume();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), watchdog)
                .await
                .unwrap(),
            Err(DelegateWatchdogError::TimedOut)
        ));
    }

    /// 多题 ask（learn_loop quiz）：逐题作答，收齐后等待方拿到 `1. a\n2. b`。
    #[tokio::test]
    async fn multi_question_ask_is_answered_per_question() {
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen2 = seen.clone();
        let answerer: AskAnswerer = Arc::new(move |req: AskRequest| {
            let seen = seen2.clone();
            Box::pin(async move {
                let ans = req.options.first().map(|o| o.label.clone());
                seen.lock().unwrap().push(req.question);
                ans
            })
        });
        let task = spawn_cli_workflow_event_consumer_with(rx, answerer);
        let id = "choice-cli-multi-q";
        let mut ev = choice_event(id, true, false);
        if let latte_agent_core::controller::ChatEvent::ChoiceRequested {
            questions, options, ..
        } = &mut ev
        {
            options.clear();
            for (qid, label) in [("k1", "甲"), ("k2", "乙")] {
                questions.push(latte_agent_core::controller::ChoiceQuestion {
                    id: qid.into(),
                    question: format!("{qid} 题"),
                    options: vec![opt(label, "")],
                    ..Default::default()
                });
            }
        }
        let waiter = latte_agent_core::choice::register(id, ev.clone(), tx.clone());
        tx.send(ev).unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("多题 ask 收齐后必须唤醒")
            .unwrap();
        assert_eq!(answer, "1. 甲\n2. 乙");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen, vec!["（第 1/2 题）k1 题", "（第 2/2 题）k2 题"]);
        drop(tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    /// stdin 不可用（EOF）→ 必须 `cancel` 让等待方立刻拿到 RecvError
    /// 退出，而不是继续挂着。挂死的另一半：修复得别引入新的挂死。
    #[tokio::test]
    async fn unanswerable_ask_is_cancelled_not_hung() {
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let task = spawn_cli_workflow_event_consumer_with(rx, canned_answerer(None));

        let id = "choice-cli-test-2";
        let ev = choice_event(id, true, false);
        let waiter = latte_agent_core::choice::register(id, ev.clone(), tx.clone());
        tx.send(ev).unwrap();

        let outcome = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("cancel 后等待方必须立刻返回，不能挂着");
        assert!(outcome.is_err(), "cancel 应让 oneshot 关闭而非投递答案");

        drop(tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    /// 验证 CLI 终端事件循环支持 ToolFixRequested 人工介入事件并能完成 resolve
    #[tokio::test]
    async fn tool_fix_requested_can_be_resolved_in_cli_channel() {
        let (tx, _rx) = tokio::sync::broadcast::channel(16);
        let choice_id = "toolfix-cli-test-1";
        let ev = latte_agent_core::controller::ChatEvent::ToolFixRequested {
            role_id: "manager".into(),
            choice_id: choice_id.into(),
            tool_name: "plan".into(),
            malformed_args: "{\"broken\": true,".into(),
            error_detail: "unexpected trailing comma".into(),
            wait: true,
        };

        let waiter = latte_agent_core::choice::register(choice_id, ev.clone(), tx.clone());
        // 模拟用户在 CLI 中提交修正参数
        let resolved = latte_agent_core::choice::resolve(choice_id, "{\"fixed\": true}".into());
        assert!(resolved, "resolve 必须成功送达");

        let answer = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("必须在 2s 内收到答案")
            .expect("通道不该异常关闭");
        assert_eq!(answer, "{\"fixed\": true}");
    }

    /// fire-and-forget（`wait=false`）不该被消费者回答——它的答案走
    /// 「下一条 user 消息」那条路，抢答会让挂起表状态错乱。
    #[tokio::test]
    async fn non_blocking_ask_is_not_resolved_by_consumer() {
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let task = spawn_cli_workflow_event_consumer_with(rx, canned_answerer(Some("不该用到")));

        let id = "choice-cli-test-3";
        let ev = choice_event(id, false, false);
        let waiter = latte_agent_core::choice::register(id, ev.clone(), tx.clone());
        tx.send(ev).unwrap();

        // 给消费者足够时间处理完事件，再确认没人动过这个挂起项。
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !waiter.is_terminated(),
            "wait=false 的 ask 不该被终端消费者回答"
        );
        latte_agent_core::choice::cancel(id);

        drop(tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    #[tokio::test]
    async fn local_renderer_drains_queued_work_before_returning() {
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        let (ack, mut done) = tokio::sync::oneshot::channel();
        let renderer = tokio::spawn(async move {
            let last = rx.recv().await.unwrap();
            assert!(rx.recv().await.is_err());
            ack.send(last).unwrap();
        });
        tx.send("published").unwrap();
        drop(tx);
        finish_local_renderer(renderer).await;
        assert_eq!(done.try_recv().unwrap(), "published");
    }

    /// 通道关闭（workflow 跑完，sender 全 drop）→ 消费任务必须退出，
    /// 否则每跑一次 workflow 泄漏一个常驻 task。
    #[tokio::test]
    async fn consumer_exits_when_channel_closes() {
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let task = spawn_cli_workflow_event_consumer_with(rx, canned_answerer(Some("x")));
        drop(tx);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("sender drop 后消费任务必须退出")
            .expect("任务不该 panic");
    }

    /// 覆盖**接线本身**：`cli_workflow_ctx_on` 造出来的 ctx，它的
    /// `event_tx` 必须真的有消费者在听。上面几条测试直接调
    /// `spawn_..._with`，所以即使构造入口把 receiver 丢了也照样绿——
    /// 这条堵的就是那个缺口（原 bug 恰恰只错在构造入口）。
    #[tokio::test]
    async fn cli_workflow_ctx_wires_the_ask_consumer() {
        let cfg = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: latte_agent_core::config::ModelCatalog {
                models: vec![latte_agent_core::config::ModelDef {
                    name: "Test".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: "http://127.0.0.1:1".into(),
                    api_key: "k".into(),
                    context_window: 8192,
                    max_tokens: 1024,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("premium".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: None,
                role_tiers: None,
            },
            roles: Default::default(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&cfg).unwrap());
        // 用测试自建的通道 + 预设答案回答器，避免碰进程级单例
        // （单例的消费者会去读真实 stdin）。
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let consumer =
            spawn_cli_workflow_event_consumer_with(rx, canned_answerer(Some("搞懂代码机制")));
        let ctx = cli_workflow_ctx_on(
            cfg,
            resolver,
            GenerateParams::default(),
            std::env::temp_dir(),
            tx,
        );
        // session_id 必须带上：`ask` 的落盘补发按 (cwd, session_id) 归属，
        // UI 侧一直有，CLI 侧此前是 None。
        assert!(
            ctx.session_id.is_some(),
            "CLI workflow ctx 必须带 session_id"
        );

        let id = "choice-cli-ctx-1";
        let ev = choice_event(id, true, false);
        let waiter = latte_agent_core::choice::register(id, ev.clone(), ctx.event_tx.clone());
        ctx.event_tx.send(ev).unwrap();

        let answer = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("ctx 的事件通道必须有消费者在听（接线回归）")
            .expect("通道不该被关闭");
        assert_eq!(answer, "搞懂代码机制");

        drop(ctx);
        consumer.abort();
    }

    /// 防回归：CLI 必须为 UI(controller) 支持的**每一个**编排工具都
    /// 提供注册路径。此前 CLI 只接了 `workflow`/`delegate`，`ask`/`plan`/
    /// `task_report`/`generate_image` 全缺——manager 声明了前三个，在 UI
    /// 里能用、在 chat 里调用直接 ToolNotFound。
    ///
    /// 这条测试用源码扫描而非运行时探测：注册发生在 `build_runner` 深处，
    /// 需要真实模型配置才能构造，而"少接一个工具"是纯静态的漏接。
    #[test]
    fn cli_registers_every_orchestration_tool_the_ui_does() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let controller = std::fs::read_to_string(root.join("latte-agent-core/src/controller.rs"))
            .expect("controller.rs");
        let chat = std::fs::read_to_string(root.join("latte-agent-cli/src/commands/chat.rs"))
            .expect("chat.rs");

        // UI 侧的真源：controller 里所有 `allowed_tools ... t == "X"` 分支。
        let mut ui_tools: Vec<String> = Vec::new();
        for line in controller.lines() {
            if !line.contains("allowed_tools") || !line.contains("t == \"") {
                continue;
            }
            if let Some(rest) = line.split("t == \"").nth(1) {
                if let Some(name) = rest.split('"').next() {
                    if !ui_tools.iter().any(|t| t == name) {
                        ui_tools.push(name.to_string());
                    }
                }
            }
        }
        assert!(
            ui_tools.len() >= 6,
            "应扫到 UI 的全部编排工具，实际: {ui_tools:?}"
        );

        for tool in &ui_tools {
            let guard = format!("t == \"{tool}\"");
            assert!(
                chat.contains(&guard),
                "CLI chat 缺少 `{tool}` 的注册分支（UI 有）。\
                 UI 支持的编排工具: {ui_tools:?}"
            );
        }
    }

    /// `goal` 只有在宿主真的接了 round driver 时才能注册；同时 driver
    /// 必须在 turn 收尾记账、占轮号并生成 continuation prompt。
    #[test]
    fn cli_goal_registration_and_driver_are_coherent() {
        let chat = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/chat.rs"),
        )
        .expect("chat.rs");
        let src = chat.split("#[cfg(test)]").next().expect("非测试部分");

        let build = src
            .split("async fn build_runner")
            .nth(1)
            .expect("build_runner 应存在");
        assert!(
            build.contains("Some(goal_state)"),
            "goal 注册必须受 driver 状态 Option 门控"
        );

        let driver = src
            .split("async fn turn_with_goal_driver")
            .nth(1)
            .expect("CLI 单角色路径必须有 goal round driver");
        let driver = driver
            .split("async fn rebuild_runner")
            .next()
            .expect("driver 边界");
        for required in [
            "record_usage(&delta)",
            ".drive()",
            "render_goal_round_prompt",
            "GoalUpdated",
            "resume_goal_driver",
        ] {
            assert!(
                driver.contains(required),
                "goal driver 缺少 `{required}`，会出现注册了但不续跑/不记账的假支持"
            );
        }
        assert!(
            src.contains("InputEvent::Line(\"/__goal_resume\".into())"),
            "TTY 的 /resume 必须把 goal 唤醒投回 async REPL 主循环"
        );
    }

    /// 防回归：CLI 的 workflow ctx 必须带上 subsession_store 与
    /// advisor_gate。原状两个都是 None——同一个 workflow 在 chat 里跑
    /// 没有子会话日志、也不过 advisor 的返回审查（UI 里会被 intervene
    /// 打回重做的产出，chat 里直接放行）。
    #[tokio::test]
    async fn cli_workflow_ctx_matches_ui_observability_wiring() {
        let cfg = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: latte_agent_core::config::ModelCatalog {
                models: vec![latte_agent_core::config::ModelDef {
                    name: "Test".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: "http://127.0.0.1:1".into(),
                    api_key: "k".into(),
                    context_window: 8192,
                    max_tokens: 1024,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("premium".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: None,
                role_tiers: None,
            },
            roles: Default::default(),
        });
        let advisor_on = cfg.advisor.enabled();
        let resolver = Arc::new(ModelResolver::from_config(&cfg).unwrap());
        let (tx, _rx) = tokio::sync::broadcast::channel(4);
        let ctx = cli_workflow_ctx_on(
            cfg,
            resolver,
            GenerateParams::default(),
            std::env::temp_dir(),
            tx,
        );
        assert!(
            ctx.subsession_store.is_some(),
            "CLI workflow ctx 必须带 subsession_store（对齐 UI 的 debug 可观测）"
        );
        assert!(
            ctx.session_id.is_some(),
            "必须带 session_id（ask 落盘归属）"
        );
        // advisor_gate 跟随配置开关，与 UI 的 `advisor.enabled()` 同源。
        assert_eq!(
            ctx.advisor_gate.is_some(),
            advisor_on,
            "advisor_gate 必须与配置里的 advisor.enabled() 一致"
        );
    }

    /// 防回归：CLI 的 delegate 必须建 subsession + 发
    /// DelegateStarted/Finished。原状是纯黑盒（0 处 ChatEvent、
    /// 0 处 subsession），`latte-agent debug session|trace` 读不到
    /// 专家的往返，终端上也看不到派了谁——而 UI 侧两样都有。
    ///
    /// 同样用源码扫描：注册在闭包深处，运行时探测要真实模型。
    #[test]
    fn cli_delegate_is_observable_like_the_ui() {
        let chat = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/chat.rs"),
        )
        .expect("chat.rs");
        let body = chat
            .split("async fn register_delegate_tool")
            .nth(1)
            .expect("register_delegate_tool 应存在");
        // 边界收到本函数结尾的 `tm.register(...)` 为止——否则会把测试
        // 自身的源码也算进匹配（实测：DelegateFinished 数出 4 而非 3）。
        let body = body
            .split("tm.register(tool, Some(\"manager\"))")
            .next()
            .expect("delegate 函数应以 tm.register 收尾");

        assert!(
            body.contains("cli_subsession_store()"),
            "delegate 必须给 specialist 建 subsession（对齐 UI）"
        );
        assert!(
            body.contains("ChatEvent::DelegateStarted"),
            "delegate 必须发 DelegateStarted"
        );
        // 四条出口（ok / failed / stalled / timeout）都要销账，否则消费端
        // 的分派记录永远停在「执行中」。`stalled` 是「多久没有产出」的心跳
        // 判据，与墙钟 `timeout` 分开报——两者对用户的含义完全不同。
        assert_eq!(
            body.matches("ChatEvent::DelegateFinished").count(),
            4,
            "ok / failed / stalled / timeout 四条出口都必须发 DelegateFinished"
        );
        for status in ["\"ok\"", "\"failed\"", "\"stalled\"", "\"timeout\""] {
            assert!(
                body.contains(status),
                "DelegateFinished 缺少 status={status} 的出口"
            );
        }
        // 与 UI 的 delegate 路径对齐：CLI 的 specialist 也要装 session 暂停门
        // （否则 `/pause` 冻不住它，`set_deadline` 也拿不到暂停基线——暂停
        // 期间照算超时，正是 ui-1339475 那 6 小时的同类问题），并且时间预算
        // 到期时能把「多久没有产出」讲清楚。
        assert!(
            body.contains("with_agent_pause_gate(pause_gate.clone())")
                && body.contains("let pause_gate = cli_pause_gate()"),
            "CLI specialist 必须共享 session 暂停门"
        );
        assert!(
            body.contains("stall_report"),
            "CLI delegate 超时文案必须带上心跳报告（多久没产出）"
        );
    }

    #[test]
    fn brief_truncation_is_char_safe_for_cjk() {
        // 按字节切会把多字节字符切一半 panic——任务描述基本都是中文。
        let cjk = "为当前仓库编排从浅到深的学习路径与任务清单";
        let out = first_line_brief(cjk, 5);
        assert_eq!(out, "为当前仓库…");
        // 多行只取首行。
        assert_eq!(first_line_brief("第一行\n第二行", 90), "第一行");
        // 不足上限时原样返回、不加省略号。
        assert_eq!(first_line_brief("短", 90), "短");
        // 空输入不 panic。
        assert_eq!(first_line_brief("", 10), "");
        // 边界：恰好等于上限不截断。
        assert_eq!(first_line_brief("一二三", 3), "一二三");
    }

    /// 防回归：CLI 的 advisor 宿主必须真的能驱动 monitor。
    ///
    /// 这条不是源码扫描——它真跑 `spawn_on_host`，喂一条 ToolError 事件
    /// （D3 检测器的输入），断言 monitor 把纠正提示注入了宿主的 hint
    /// 队列。原状是 monitor 只由 `ChatController::spawn` 拉起，chat 的
    /// 顶层 turn 一条检测器都不跑。
    #[tokio::test]
    async fn cli_advisor_host_drives_the_monitor() {
        use latte_agent_core::advisor_monitor::AdvisorHost;
        let host = cli_advisor_host();
        host.hints.lock().clear();
        // trait 方法必须接到会话级通道上——接错了 monitor 收不到事件。
        let mut rx = AdvisorHost::subscribe(&*host);
        AdvisorHost::event_sender(&*host)
            .send(latte_agent_core::controller::ChatEvent::Status {
                message: "probe".into(),
            })
            .expect("宿主的 event_sender 必须与 subscribe 同一个通道");
        let got = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("应收到自己发的事件")
            .expect("通道不该关闭");
        assert!(
            matches!(got, latte_agent_core::controller::ChatEvent::Status { .. }),
            "subscribe/event_sender 必须成对指向同一通道"
        );

        // hint 注入 → REPL 会在下一轮取走。
        AdvisorHost::advisor_hint(&*host, "换个路径");
        assert_eq!(host.hints.lock().as_slice(), ["换个路径"]);

        // last_user_input 是审查 prompt 的「主诉求」基准。
        *host.last_input.lock() = "原始诉求".into();
        assert_eq!(AdvisorHost::last_user_input(&*host), "原始诉求");

        // terminate 裁决置取消标志（CLI 无 controller 的 input 通道要唤醒）。
        host.cancel
            .store(false, std::sync::atomic::Ordering::SeqCst);
        AdvisorHost::request_cancel_turn(&*host).await;
        assert!(
            host.cancel.load(std::sync::atomic::Ordering::SeqCst),
            "request_cancel_turn 必须置位取消标志"
        );
        host.hints.lock().clear();
    }

    /// 防回归：顶层 runner 的 sink 必须并上 `ChatEventTraceSink`，
    /// 否则 monitor 收不到顶层 turn 的任何事件（检测器全瞎），
    /// 而 REPL 看起来一切正常——是最难发现的那类漏接。
    #[test]
    fn top_level_sink_feeds_the_event_channel() {
        let full = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/chat.rs"),
        )
        .expect("chat.rs");
        // 先切掉 test 模块再扫：否则本测试自己的字面量会被算进匹配
        // （任何搜索串都出现在这段源码里，实测恒定多数出 1）。
        let chat = full.split("#[cfg(test)]").next().expect("非测试部分");
        let body = chat
            .split("fn cli_top_level_sink(")
            .nth(1)
            .expect("cli_top_level_sink 应存在");
        let body = body.split("\n}").next().unwrap_or(body);
        assert!(
            body.contains("ChatEventTraceSink"),
            "顶层 sink 必须并上 ChatEventTraceSink（advisor monitor 的事件源）"
        );
        // 两个分支都必须用它，不能只改一个。
        assert_eq!(
            // 匹配含 `.with_sink(` 的完整调用：只数真实接线，
            // 不会把本测试源码里的裸名算进去（实测数出 3 而非 2）。
            chat.matches(".with_sink(cli_top_level_sink(&sink))")
                .count(),
            2,
            "带工具/无工具两个 runner 分支都要用 cli_top_level_sink"
        );
    }

    /// 防回归：`ensure_cli_advisor_monitor` 必须真的拉起 monitor。
    ///
    /// 其他并发测试会创建 delegate 子会话，不能用全局子会话总数判断。
    #[tokio::test]
    async fn ensure_cli_advisor_monitor_actually_spawns() {
        let cfg = AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: latte_agent_core::config::ModelCatalog {
                models: vec![latte_agent_core::config::ModelDef {
                    name: "Test".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: "http://127.0.0.1:1".into(),
                    api_key: "k".into(),
                    context_window: 8192,
                    max_tokens: 1024,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("premium".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: None,
                role_tiers: None,
            },
            roles: Default::default(),
        };
        // 默认配置下 advisor 是开的——这本身就是要锁住的前提：
        // 关掉它等于 chat 又回到"没有监察"。
        assert!(
            cfg.advisor.enabled(),
            "advisor 默认应开启（enabled() 缺省 true）"
        );
        let resolver = ModelResolver::from_config(&cfg).unwrap();
        let start = || ensure_cli_advisor_monitor(
            &cfg, &resolver, GenerateParams::default(), &std::env::temp_dir(), "manager",
        );
        assert!(start(), "monitor 应已拉起");
        assert!(!start(), "重复调用必须幂等");
    }

    /// 防回归：REPL 必须用**局部**守卫恢复终端，不能依赖
    /// `Drop for SplitScreen`。
    ///
    /// `SplitScreen` 存在 `static` 里，而 Rust 的 static 永不 drop——
    /// 少了这个守卫，`latte-agent chat` 退出后用户终端留在 raw mode
    /// （无回显，只能盲敲 `reset`）。实机在伪终端里抓到过：`?2004h`
    /// 下发了、`?2004l` 从来没有。
    #[test]
    fn repl_installs_a_local_guard_to_restore_the_terminal() {
        let full = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/chat.rs"),
        )
        .expect("chat.rs");
        // 扫描前切掉 test 模块，否则本测试的字面量会被算进匹配。
        let src = full.split("#[cfg(test)]").next().expect("非测试部分");
        assert!(
            src.contains("let _ui_guard = UiGuard;"),
            "REPL 必须安装 UiGuard；static 里的 SplitScreen 不会被 drop"
        );
        // 守卫本身要真的做恢复动作。
        let guard_impl = src
            .split("impl Drop for UiGuard")
            .nth(1)
            .expect("UiGuard 应实现 Drop");
        let guard_impl = guard_impl.split("\n}").next().unwrap_or(guard_impl);
        assert!(
            guard_impl.contains("ui_leave()"),
            "UiGuard::drop 必须调 ui_leave() 恢复终端"
        );
    }

    /// 防回归：对用户**可见性关键**的事件，CLI 消费者必须都有分支。
    ///
    /// 原状是 CLI 只处理 6 个事件，其余广播进空气。最严重的是 `Paused`：
    /// 模型全链哑掉（glm-5.3 报 400 + MiniMax 流式空闲超时 + deepseek
    /// 余额不足）时后端自动暂停等人，而 chat 里用户看不到任何提示，
    /// 只觉得卡死了——UI 侧这条会弹暂停条 + ▶ 按钮。
    ///
    /// 这里不要求"全部 39 个变体都处理"（RoundStarted 之类是多角色模式
    /// 专用，CLI 单角色路径用不到），只钉住这份清单。
    #[test]
    fn cli_consumer_handles_user_visible_events() {
        let full = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/chat.rs"),
        )
        .expect("chat.rs");
        // 扫描前切掉 test 模块，否则本测试的字面量会被算进匹配。
        let src = full.split("#[cfg(test)]").next().expect("非测试部分");
        let body = src
            .split("fn spawn_cli_workflow_event_consumer_with")
            .nth(1)
            .expect("消费者函数应存在");
        // 边界收到函数结尾（`})` + `}` 收尾的 spawn 块）之前的下一个顶层 fn。
        let body = body.split("\nfn ").next().unwrap_or(body);

        for ev in [
            // 会话状态：不提示就等于"卡死了"。
            "Paused",
            "Resumed",
            // 失败可见性。
            "Error",
            "ToolError",
            "AdvisorTerminated",
            "TimeoutWarning",
            // 我们刚接进 CLI 的两个工具，产出必须让用户知道。
            "PlanProposed",
            "TaskReport",
            // todo 列表快照（进度 + 当前项）。
            "TodoUpdated",
            // goal 轮次与 driver 状态同样必须可见。
            "GoalUpdated",
            "Status",
            // 既有的。
            "ChoiceRequested",
            "WorkflowStep",
            "WorkflowFinished",
            "DelegateStarted",
            "DelegateFinished",
            "RoleTurn",
        ] {
            assert!(
                body.contains(&format!("ChatEvent::{ev}")),
                "CLI 事件消费者缺少 `{ev}` 分支（UI 侧对用户可见）"
            );
        }
    }

    /// `Paused` 必须落到状态行上（而不仅是历史里一行）。
    ///
    /// 用状态而非输出做判据：`ui_emit` 在非 TTY 下写 stderr，测试里不好
    /// 捕获；`ui_activity()` 是进程内可读的，能确定性断言。
    ///
    /// 为什么这条重要：模型全链哑掉时后端自动暂停等人，用户若看不到
    /// "已暂停"就只会以为卡死了。实机没法稳定复现（要让所有 provider
    /// 同时失败），所以用合成事件锁住。
    #[tokio::test]
    async fn paused_event_surfaces_in_the_status_line() {
        let (tx, rx) = tokio::sync::broadcast::channel(8);
        let task = spawn_cli_workflow_event_consumer_with(rx, canned_answerer(None));
        ui_set_activity(None);

        tx.send(latte_agent_core::controller::ChatEvent::Paused {
            reason: "模型不可用（glm-5.3: 400; MiniMax-M3: 流式空闲超时）".into(),
        })
        .unwrap();
        // 等消费者处理（事件是异步的）。
        let mut label = None;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if let Some((l, _)) = ui_activity().lock().clone() {
                label = Some(l);
                break;
            }
        }
        assert_eq!(
            label.as_deref(),
            Some("已暂停，等待恢复"),
            "Paused 必须反映到状态行，否则用户只觉得卡死了"
        );

        tx.send(latte_agent_core::controller::ChatEvent::Resumed)
            .unwrap();
        let mut cleared = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if ui_activity().lock().is_none() {
                cleared = true;
                break;
            }
        }
        assert!(cleared, "Resumed 必须清掉暂停状态");

        drop(tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    /// `/clear` 必须连 advisor 宿主状态一起清。
    ///
    /// `last_user_input` 是审查 prompt 的「主诉求」基准，残留会让清空后
    /// 的第一次审查拿**上一个话题**当准绳；未消费的 hint 会串到新话题上。
    #[test]
    fn clear_command_also_resets_advisor_host_state() {
        let full = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/chat.rs"),
        )
        .expect("chat.rs");
        let src = full.split("#[cfg(test)]").next().expect("非测试部分");
        let body = src
            .split("\"/clear\" => {")
            .nth(1)
            .expect("/clear 分支应存在");
        let body = body.split("\n            \"").next().unwrap_or(body);
        assert!(
            body.contains("last_input.lock().clear()"),
            "/clear 必须清 advisor 的 last_user_input（审查基准）"
        );
        assert!(
            body.contains("hints.lock().clear()"),
            "/clear 必须清未消费的 advisor hint，否则会串到新话题"
        );
    }

    /// CLI 无法支持的 ask 能力必须**显式降级**，不能静默忽略。
    ///
    /// `allow_upload`（上传文件）与 `layout="grid"`（图片网格）在终端里
    /// 都不存在。原来这两个字段在 CLI 侧被静默丢弃——模型以为用户能上传
    /// 图片或从网格里挑，用户却被问一个答不了的问题。
    #[test]
    fn unsupported_ask_capabilities_are_disclosed_not_ignored() {
        let full = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/chat.rs"),
        )
        .expect("chat.rs");
        let src = full.split("#[cfg(test)]").next().expect("非测试部分");
        let body = src
            .split("async fn prompt_choice_on_terminal")
            .nth(1)
            .expect("选择器应存在");
        let body = body.split("\nasync fn ").next().unwrap_or(body);
        assert!(
            body.contains("allow_upload") && body.contains("不支持上传"),
            "allow_upload 必须提示用户改用文字，不能静默忽略"
        );
        assert!(
            body.contains("grid") && body.contains("不支持图片网格"),
            "layout=grid 必须说明降级成列表"
        );
    }

    /// 防回归：所有长任务都必须走 `run_cancellable`，否则 Ctrl-C 停不下来。
    ///
    /// `turn_in_flight` 原来只在 `ChatSession::turn()` 里置位，于是 `/wf`、
    /// `/wf-resume` 里跑的 workflow 不在保护范围内——按 Ctrl-C 走的是
    /// "空闲"分支（只清输入行），一个跑几十分钟的 workflow 根本停不下来。
    /// 实测复现过，抽成 helper 后修掉。
    #[test]
    fn every_long_running_path_is_cancellable() {
        let full = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/chat.rs"),
        )
        .expect("chat.rs");
        let src = full.split("#[cfg(test)]").next().expect("非测试部分");
        // 三处长任务：顶层 turn、/wf、/wf-resume。
        for (what, needle) in [
            ("顶层 turn", "run_cancellable(self.runner.run_turn"),
            (
                "/wf",
                "run_cancellable(latte_agent_core::workflow::run_workflow(",
            ),
            (
                "/wf-resume",
                "run_cancellable(latte_agent_core::workflow::run_workflow_resume(",
            ),
        ] {
            assert!(
                src.contains(needle),
                "{what} 必须走 run_cancellable，否则 Ctrl-C 停不下来"
            );
        }
        // 反向：不该再有裸 await 的 run_workflow（绕过取消保护）。
        assert!(
            !src.contains("workflow::run_workflow(&wf, topic, &ctx).await"),
            "/wf 不该直接 await run_workflow（绕过取消保护）"
        );
    }

    /// 防回归：`/help` 列出的命令必须都真的有实现，反之新命令也要登记。
    ///
    /// 这一批新增了 10 个命令（`/pause` `/resume` `/cancel` `/pending`
    /// `/stream` `/fork` `/tasks` `/wf` `/wf-runs` `/wf-resume`）。加命令
    /// 时忘记更新 help 是最常见的疏漏——用户看不到就等于没做。
    #[test]
    fn help_and_implementation_stay_in_sync() {
        let full = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/chat.rs"),
        )
        .expect("chat.rs");
        let src = full.split("#[cfg(test)]").next().expect("非测试部分");

        // help 文本里登记的命令。
        let help_body = src
            .split("fn print_help()")
            .nth(1)
            .expect("print_help 应存在");
        let help_body = help_body.split("\n}").next().unwrap_or(help_body);

        for cmd in [
            "/pause",
            "/resume",
            "/cancel",
            "/pending",
            "/stream",
            "/fork",
            "/tasks",
            "/wf",
            "/wf-runs",
            "/wf-resume",
            "/planmode",
        ] {
            assert!(
                help_body.contains(cmd),
                "`{cmd}` 没有登记在 /help 里——用户看不到就等于没做"
            );
            // 实现侧：要么是 handle_command 的 match 分支，要么走带外。
            let as_arm = format!("\"{cmd}\"");
            assert!(
                src.matches(&as_arm).count() >= 1,
                "`{cmd}` 在 /help 里登记了但找不到实现分支"
            );
        }
    }

    #[test]
    fn workflow_alias_and_named_invocation_share_topic_rules() {
        for line in ["/code2book", " /wf  code2book  ", "/wf\tcode2book"] {
            assert_eq!(workflow_invocation(line).unwrap(), ("code2book", ""));
        }
        for line in ["/wf", "/wf other", "/book-write", "/wf code2book_write_article", "/book-outline"] {
            assert!(workflow_invocation(line).is_err(), "{line}");
        }
        for line in ["/book-outline  a  b", "/wf book_outline a  b  "] {
            assert_eq!(workflow_invocation(line).unwrap(), ("book_outline", "a  b"));
        }
        assert_eq!(workflow_invocation("/wf custom topic").unwrap(), ("custom", "topic"));
    }

    /// ask 拒收误输入的判据：只认**已知命令**。
    ///
    /// 队列不区分"给 REPL 的命令"和"给 ask 的答案"——ask 在等答案时任何
    /// 排队行都归它。实测事故：turn 期间输入的 `/wf ask_probe 第二个`
    /// 被当成答案投递，模型收到「选择：/wf ask_probe 第二个」，而那个
    /// workflow 从未启动。
    ///
    /// 判据不能是"以 `/` 开头"——ask 的答案完全可能是路径。第一版我写成
    /// `starts_with('/') && !contains(' ') || is_known_command(..)`，`&&`
    /// 优先级让它把 `/usr/local/lib` 也拒了，正好违反本意。
    #[test]
    fn known_command_detection_does_not_reject_paths() {
        // 已知命令（含带参数形式）→ 拒收。
        assert!(is_known_command("/quit"));
        assert!(is_known_command("/wf ask_probe 第二个"));
        assert!(is_known_command("/wf-resume wf-x-1"));
        assert!(is_known_command("  /pause  "));
        // 合法答案 → 放行。
        assert!(!is_known_command("/usr/local/lib"));
        assert!(!is_known_command("/etc/hosts"));
        assert!(!is_known_command("src/main.rs"));
        assert!(!is_known_command("1,3"));
        assert!(!is_known_command("先看架构"));
        // 形似但非已知命令 → 放行（宁可放过，不要拦掉真答案）。
        assert!(!is_known_command("/wfx"));
        assert!(!is_known_command("/unknown"));
    }

    #[test]
    fn choice_index_parsing() {
        // 单选：合法序号。
        assert_eq!(parse_choice_indices("2", 3, false), Some(vec![1]));
        // 多选：逗号 / 空格 / 中文逗号都认，去重。
        assert_eq!(parse_choice_indices("1,3", 3, true), Some(vec![0, 2]));
        assert_eq!(parse_choice_indices("1 3", 3, true), Some(vec![0, 2]));
        assert_eq!(parse_choice_indices("1，3", 3, true), Some(vec![0, 2]));
        assert_eq!(parse_choice_indices("2,2", 3, true), Some(vec![1]));
        // 越界 / 0 / 非数字 → None（按自由作答处理，原样交给模型）。
        assert_eq!(parse_choice_indices("4", 3, false), None);
        assert_eq!(parse_choice_indices("0", 3, false), None);
        assert_eq!(parse_choice_indices("我想先看代码", 3, false), None);
        // 单选给多个序号 → None：意图不明，不偷偷取第一个。
        assert_eq!(parse_choice_indices("1,2", 3, false), None);
        // 零选项的 ask（模型发歪了）不该 panic。
        assert_eq!(parse_choice_indices("1", 0, false), None);
    }

    #[test]
    fn session_round_trip() {
        let path = std::env::temp_dir().join("latte_chat_session_test.jsonl");
        let _ = std::fs::remove_file(&path);

        let original = vec![
            msg(MsgRole::System, "you are helpful"),
            msg(MsgRole::User, "hi"),
            msg(MsgRole::Assistant, "hello"),
        ];
        save_session(path.to_str().unwrap(), &original).unwrap();
        let restored = load_session(path.to_str().unwrap()).unwrap();
        assert_eq!(restored.len(), 3);
        assert_eq!(restored[0].as_text(), "you are helpful");
        assert_eq!(restored[2].as_text(), "hello");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_session_skips_blank_lines() {
        let path = std::env::temp_dir().join("latte_chat_session_blank.jsonl");
        let _ = std::fs::remove_file(&path);

        let body = "{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"a\"}]}\n\n{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"b\"}]}\n";
        std::fs::write(&path, body).unwrap();
        let msgs = load_session(path.to_str().unwrap()).unwrap();
        assert_eq!(msgs.len(), 2);

        let _ = std::fs::remove_file(&path);
    }
}

/// Drop is the canonical place to emit the trailing `SessionEnd`
/// trace event: it covers EOF in the REPL, the non-tty stdin
/// flush path, and any early error return without requiring the
/// caller to remember a teardown call. `emit_session_end` takes
/// `&self`, so a `&mut self` Drop impl is fine — we just read
/// the accumulated turn count and the runner's `total_usage`.
impl Drop for ChatSession {
    fn drop(&mut self) {
        self.runner.emit_session_end(self.turn_count);
    }
}

// =========================================================================
// HIL blackboard chat (Task 3.2): drive a multi-role session via
// SessionManager JSON when --task-id is given. The plain `chat` flow above
// is untouched for users who don't pass --task-id.
// =========================================================================

async fn run_hil_chat(
    cmd: &ChatCmd,
    task_id: String,
    roles: Vec<String>,
    initial_prompt: Option<String>,
    max_rounds: u32,
    session_token_budget: u32,
    no_ask_human: bool,
    renderer: &dyn latte_agent_core::renderer::ChatRenderer,
) -> AnyResult {
    use latte_agent_core::session::SessionManager;

    // 1. Resolve worktree root
    let cwd = std::env::current_dir()?;
    let repo_root = latte_agent_core::workspace::WorkspaceManager::resolve_repo_root(&cwd)
        .map_err(|e| format!("{}", e))?;
    let worktree_root = repo_root.join(".latte").join("worktrees").join(&task_id);
    if !worktree_root.exists() {
        return Err(format!(
            "worktree for task '{}' not found at {}. Run `latte-agent run --task-id {}` first.",
            task_id,
            worktree_root.display(),
            task_id
        )
        .into());
    }

    // 2. Open or create the SessionManager
    // 按 task_id 找最近一次落盘记录续跑（session_id 带时间戳，`new`
    // 出来的 path 恒不存在——拿它判 exists 永远 false，重启后续不上）。
    let (mut mgr, restored) = latte_agent_core::session::SessionManager::load_or_create(
        &task_id,
        worktree_root.clone(),
        roles.clone(),
    );
    if restored {
        renderer
            .on_session_info(
                &mgr.record().task_id,
                &format!("{:?}", mgr.state()),
                mgr.record().current_turn,
            )
            .await;
        if mgr.state() == latte_agent_core::session::SessionState::Paused {
            mgr.resume()?;
            renderer.on_resumed().await;
            renderer
                .on_status(&format!("session timestamp: {}", mgr.record().updated_at))
                .await;
        }
    } else {
        // Fresh session: require --initial-prompt
        let prompt = match initial_prompt {
            Some(p) => p,
            None => {
                return Err(format!(
                    "no session for task '{}' — pass --initial-prompt to start one",
                    task_id
                )
                .into())
            }
        };
        let bb = latte_agent_core::workspace::Blackboard::new(worktree_root.join("plan.md"));
        bb.write(&format!(
            "# Task: {}\n\n## Initial prompt\n\n{}\n",
            task_id, prompt
        ))?;
        mgr.persist()?;
        renderer.on_session_info(&task_id, "Created", 0).await;
        renderer
            .on_status(&format!("roles: {}", roles.join(", ")))
            .await;
    }
    // 3. Build the shared `Arc<Mutex<SessionManager>>` (HIL v1.1 phase 6).
    // The `ask_human` tool handler needs a shared reference to the
    // session so it can pause + emit + return an error. The REPL
    // also needs the same manager, so both the REPL and (eventually,
    // in phase 7) the per-role build_runner calls share the same arc.
    let session_arc: Arc<tokio::sync::Mutex<latte_agent_core::session::SessionManager>> =
        Arc::new(tokio::sync::Mutex::new(mgr));

    // Attach a JsonlSink + IndexSink fanout so the SessionManager's
    // emit_round_started / emit_round_ended / emit_ask_human_event
    // methods actually land in the trace JSONL (HIL v1.2 bug fix).
    let latte_home: PathBuf = std::env::var_os("LATTE_HOME")
        .map(PathBuf::from)
        // v1: non-empty
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
            let cwd = std::env::current_dir().ok()?;
            let cand = cwd.join(".latte");
            if cand.exists() {
                Some(cand)
            } else {
                None
            }
        })
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".latte")))
        .unwrap_or_else(|| PathBuf::from(".latte"));
    let trace_path = latte_home
        .join("traces")
        .join(format!("hil-{}.jsonl", task_id));
    let index_path = latte_home.join("sessions").join(format!("{}.idx", task_id));
    let jsonl_sink: Arc<dyn latte_agent_core::trace::TraceSink> =
        Arc::new(latte_agent_core::trace::JsonlSink::new(trace_path));
    let index_sink: Arc<dyn latte_agent_core::trace::TraceSink> =
        Arc::new(latte_agent_core::trace::IndexSink::new(index_path));
    let fanout: Arc<dyn latte_agent_core::trace::TraceSink> =
        Arc::new(latte_agent_core::trace::FanoutSink::new(vec![
            jsonl_sink, index_sink,
        ]));
    let sink_arc = session_arc.clone();
    tokio::task::spawn_blocking(move || {
        sink_arc.blocking_lock().with_sink(fanout);
    })
    .await
    .map_err(|e| format!("with_sink join error: {}", e))?;

    // Transition Created → Running (idempotent for Resumed/Running).
    // Must run on a blocking thread because tokio::sync::Mutex's
    // `blocking_lock` panics from within the runtime (same pattern
    // as RoundScheduler::new below).
    let start_arc = session_arc.clone();
    tokio::task::spawn_blocking(move || {
        start_arc.blocking_lock().start().ok();
    })
    .await
    .map_err(|e| format!("start join error: {}", e))?;

    // 4. Build the round-robin scheduler (HIL v1.1 phase 7).
    // `RoundScheduler::new` uses `blocking_lock` internally to read the
    // role order from the manager, so we must run it on a blocking
    // thread to avoid `Cannot block the current thread from within a
    // runtime` panics. The scheduler is then reconfigured for the
    // user-supplied `max_rounds` and `session_token_budget`.
    let scheduler_arc = session_arc.clone();
    let mut scheduler = tokio::task::spawn_blocking(move || RoundScheduler::new(scheduler_arc))
        .await
        .map_err(|e| format!("scheduler join error: {}", e))??;
    scheduler.max_rounds = max_rounds;
    scheduler.supervisor = Supervisor::new(SupervisorConfig {
        session_token_budget,
        dead_loop_window: 3,
    });

    // Load agent + model config so we can build a per-role
    // `AgentRunner` for each role in `scheduler.order`. The runners
    // are reused across rounds (v1.2 keeps them alive instead of
    // rebuilding per round) and the REPL drives each role's
    // `run_turn` directly. v1.1's `no_ask_human` flag suppresses
    // the per-specialist `ask_human` tool registration when set.
    let cli = build_cli_overrides(cmd)?;
    let resolved = config_layer::load(Some(&cmd.agents_config), Some(&cmd.models_config), cli)
        .map_err(|e| format!("failed to load configuration: {}", e))?;
    let merged = resolved.config;
    let resolver = resolved.resolver;
    let default_params = GenerateParams::default();
    let session_id = format!("hil-{}", task_id);
    let debug_flags = super::DebugFlags {
        debug: cmd.debug,
        debug_format: cmd.debug_format,
        debug_hooks: cmd.debug_hooks.clone(),
        no_session_index: cmd.no_session_index,
        debug_events: if cmd.debug_events.eq_ignore_ascii_case("all") {
            None
        } else {
            Some(cmd.debug_events.clone())
        },
        session_id: session_id.clone(),
    };
    // Build one `AgentRunner` per role, in the scheduler's order.
    // `no_ask_human` is a global kill switch that also passes
    // `None` for non-manager roles (so the `ask_human` tool is
    // not registered). Manager always uses `None` (it delegates
    // instead of asking).
    let mut runners: Vec<(String, AgentRunner)> = Vec::with_capacity(scheduler.order.len());
    for role_id in scheduler.order.clone() {
        let tier_str = if let Some(t) = &cmd.tier {
            t.clone()
        } else {
            merged
                .roles
                .get(&role_id)
                .map(|r| r.model_tier.clone())
                .unwrap_or_else(|| "standard".to_string())
        };
        let tier = parse_tier(&tier_str)?;
        let session_arg = if no_ask_human || role_id == "manager" {
            None
        } else {
            Some(session_arc.clone())
        };
        let (mut runner, _canonical_id) = build_runner(
            &merged,
            &resolver,
            &default_params,
            &role_id,
            tier,
            cmd.model_id.as_deref(),
            &debug_flags,
            session_arg,
            &std::env::current_dir()?,
            // 多角色 HIL 没有 goal 外层 driver，不能下发 goal 工具。
            None,
            // HIL 多角色 chat 不接 plan mode（会话级开关在 controller /
            // 单角色 REPL；多角色轮值模式没有对应 UX）。
            false,
        )
        .await?;
        // Wire the per-role inject queue drain path. With
        // `with_inject_worktree_root` set, `AgentRunner::run_turn`
        // will internally prepend queued `[INJECTED]` messages to
        // its in-memory context. The REPL also still writes the
        // inject to `role_history.messages` so the next round's
        // replay sees it.
        runners.push((role_id, runner));
    }

    run_hil_repl(session_arc, runners, scheduler, no_ask_human, renderer).await
}

async fn run_hil_repl(
    session_arc: std::sync::Arc<tokio::sync::Mutex<latte_agent_core::session::SessionManager>>,
    mut runners: Vec<(String, AgentRunner)>,
    mut scheduler: RoundScheduler,
    _no_ask_human: bool,
    renderer: &dyn latte_agent_core::renderer::ChatRenderer,
) -> AnyResult {
    use crate::commands::repl::{parse_repl_line, ReplInput};
    use latte_agent_core::session::SessionState;
    use latte_ai::models::{Message, Role as MsgRole};

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    print!("> ");
    use std::io::Write;
    stdout.flush()?;

    // Drive a stub round-robin loop (HIL v1.1 phase 7). Each round:
    //   1. read one line of user input (slash command or role inject or manager input)
    //   2. emit RoundStarted
    //   3. iterate roles in scheduler.order:
    //        - drain `.latte/inject/<role>.txt` into the role's history
    //        - slice plan.md for the role and append as a synthetic user message
    //        - advance_turn
    //        - emit the stub line (actual LLM call deferred to a later phase)
    //        - feed the Supervisor; pause the session if it triggers
    //   4. emit RoundEnded and advance_turn again
    'rounds: for round_num in 1..=scheduler.max_rounds {
        // === v1.3a full: ask_human resume ===
        // If the session was paused by ask_human (the previous round's
        // tool call triggered pause_with_reason), the human's reply
        // resumes the session. Read the human's input from stdin, then
        // call resume_with_message(role_id, reply) which appends a
        // synthetic user message to the role's history and transitions
        // Paused -> Resumed. Then call start() to transition
        // Resumed -> Running so the rest of this round's role loop
        // (and the inner `state() != Running` check) proceeds normally.
        {
            let mgr = session_arc.lock().await;
            if mgr.state() == SessionState::Paused {
                if let Some(role_id) = parse_ask_human_role(&mgr) {
                    // Pause_reason format: "ask_human: <role> asked: <question>"
                    let question = parse_ask_human_question(&mgr);
                    renderer
                        .on_status(&format!("[ask_human] {} asked: {}", role_id, question))
                        .await;
                    renderer
                        .on_status(
                            "[ask_human] Type your reply and press Enter to resume the session:",
                        )
                        .await;
                    print!("> ");
                    use std::io::Write;
                    let _ = std::io::stdout().flush();
                    drop(mgr); // release lock before blocking on stdin

                    let mut reply_line = String::new();
                    let n = stdin.lock().read_line(&mut reply_line)?;
                    if n == 0 {
                        break 'rounds; // EOF
                    }
                    let reply = reply_line.trim().to_string();
                    let reply = if reply.is_empty() {
                        // Empty reply: still resume but with a placeholder
                        // so the round can continue.
                        "(no reply)".to_string()
                    } else {
                        reply
                    };

                    let mut mgr = session_arc.lock().await;
                    mgr.resume_with_message(&role_id, &reply)?;
                    // Resumed -> Running so the per-role `state() != Running`
                    // check below lets the round proceed.
                    let _ = mgr.start();
                    renderer
                        .on_status(&format!(
                            "[ask_human] session resumed with reply: {} chars",
                            reply.len()
                        ))
                        .await;
                    // Fall through: the for round_num loop continues. The
                    // session is now Running, and on the next iteration
                    // mgr.state() != Paused, so the rest of the loop runs.
                } else {
                    // Paused but not from ask_human (e.g. /pause or supervisor).
                    // Treat as a manual-pause; the operator must /quit or
                    renderer.on_status("[session is Paused — type /quit to exit, or any input to continue from the manager turn]").await;
                    print!("> ");
                    use std::io::Write;
                    let _ = std::io::stdout().flush();
                    drop(mgr);

                    let mut reply_line = String::new();
                    let n = stdin.lock().read_line(&mut reply_line)?;
                    if n == 0 {
                        break 'rounds;
                    }
                    let trimmed = reply_line.trim();
                    if trimmed == "/quit" || trimmed == "q" {
                        let mut mgr = session_arc.lock().await;
                        let _ = mgr.resume();
                        mgr.mark_done()?;
                        break 'rounds;
                    }
                    // Any other input: just resume (the input is discarded
                    // for this v1.3a; future versions may route it).
                    let mut mgr = session_arc.lock().await;
                    let _ = mgr.resume();
                }
            }
        }

        // Read one line of user input per round.
        let mut line = String::new();
        let n = stdin.lock().read_line(&mut line)?;
        if n == 0 {
            break 'rounds; // EOF
        }
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            match parse_repl_line(trimmed) {
                Ok(ReplInput::Empty) => {}
                Ok(ReplInput::Cmd { name, arg }) if name == "pause" => {
                    let mut mgr = session_arc.lock().await;
                    match arg {
                        Some(role_id) => {
                            // Per-role pause (HIL v1.4): flag one role and
                            // keep the session running for the others.
                            if !mgr.record().roles.iter().any(|r| r.role_id == role_id) {
                                renderer
                                    .on_error(&format!("[error: unknown role '{}']", role_id))
                                    .await;
                            } else {
                                mgr.pause_role(&role_id, &format!("user /pause {}", role_id))?;
                                renderer
                                    .on_status(&format!("[role paused: {}]", role_id))
                                    .await;
                            }
                        }
                        None => {
                            // Global pause — halts the whole session.
                            mgr.pause("user /pause")?;
                            renderer.on_status("[session paused]").await;
                            break 'rounds;
                        }
                    }
                }
                Ok(ReplInput::Cmd { name, arg }) if name == "resume" => {
                    let mut mgr = session_arc.lock().await;
                    match arg {
                        Some(role_id) => {
                            // Per-role resume (HIL v1.4).
                            if !mgr.record().roles.iter().any(|r| r.role_id == role_id) {
                                renderer
                                    .on_error(&format!("[error: unknown role '{}']", role_id))
                                    .await;
                            } else if mgr.is_role_paused(&role_id) {
                                mgr.resume_role(&role_id)?;
                                renderer
                                    .on_status(&format!("[role resumed: {}]", role_id))
                                    .await;
                            } else {
                                renderer
                                    .on_status(&format!("[role '{}' is not paused]", role_id))
                                    .await;
                            }
                        }
                        None => {
                            let paused = mgr.paused_roles();
                            if paused.is_empty() {
                                renderer
                                    .on_status(
                                        "[no individually-paused roles — use /resume <role>]",
                                    )
                                    .await;
                            } else {
                                renderer
                                    .on_status(&format!(
                                        "[paused roles: {} — use /resume <role>]",
                                        paused.join(", ")
                                    ))
                                    .await;
                            }
                        }
                    }
                }
                Ok(ReplInput::Cmd { name, arg: _ }) if name == "quit" => {
                    let mut mgr = session_arc.lock().await;
                    // If the session was paused (e.g. by the supervisor
                    // mid-round), resume first so the Paused -> Done
                    // transition is legal. The state machine forbids
                    // Paused -> Done directly.
                    if mgr.state() == SessionState::Paused {
                        let _ = mgr.resume();
                    }
                    mgr.mark_done()?;
                    break 'rounds;
                }
                Ok(ReplInput::Cmd { name, arg: _ }) if name == "roles" => {
                    let mgr = session_arc.lock().await;
                    let paused = mgr.paused_roles();
                    if paused.is_empty() {
                        renderer
                            .on_status(&format!("[roles: {}]", scheduler.order.join(", ")))
                            .await;
                    } else {
                        renderer
                            .on_status(&format!(
                                "[roles: {} | paused: {}]",
                                scheduler.order.join(", "),
                                paused.join(", ")
                            ))
                            .await;
                    }
                }
                Ok(ReplInput::Cmd { name, arg: _ }) if name == "rounds" => {
                    let mgr = session_arc.lock().await;
                    renderer
                        .on_status(&format!(
                            "[round: {} / {}]",
                            mgr.record().current_turn,
                            scheduler.max_rounds
                        ))
                        .await;
                }
                Ok(ReplInput::Cmd { name, arg: _ }) => {
                    renderer.on_status(&format!("[unknown /{} — known: pause [role], resume [role], quit, roles, rounds]", name)).await;
                }
                Ok(ReplInput::RoleInject { role_id, message }) => {
                    let mgr = session_arc.lock().await;
                    if !mgr.record().roles.iter().any(|r| r.role_id == role_id) {
                        renderer
                            .on_error(&format!("[error: unknown role '{}']", role_id))
                            .await;
                    } else {
                        queue_inject(mgr.worktree_root(), &role_id, &message)?;
                        renderer
                            .on_status(&format!("[{} queue: +1 message]", role_id))
                            .await;
                    }
                }
                Ok(ReplInput::ManagerInput { message }) => {
                    let mut mgr = session_arc.lock().await;
                    mgr.append_to_role("manager", Message::user(message.clone()))?;
                    renderer
                        .on_status(&format!("[manager turn enqueued: {} chars]", message.len()))
                        .await;
                }
                Err(e) => renderer.on_error(&format!("[parse error: {:?}]", e)).await,
            }
        }

        // Round started
        {
            let mgr = session_arc.lock().await;
            mgr.emit_round_started(round_num, &scheduler.order);
        }

        for role_id in scheduler.order.clone() {
            // Drain inject queue + append plan slice for the role. The
            // actual LLM call per role is intentionally deferred —
            // see plan Phase 7 step 4.
            {
                let mut mgr = session_arc.lock().await;
                // The session is "active" only when Running. Created
                // and Resumed are auto-transitioned to Running by
                // `SessionManager::start()` at session creation
                // time (HIL v1.3). Any other state (Paused / Done /
                // Failed) skips the round.
                if mgr.state() != SessionState::Running {
                    renderer
                        .on_status(&format!(
                            "[session not running — current state: {:?}]",
                            mgr.state()
                        ))
                        .await;
                    // RoundStarted 已在本轮开头发出：被暂停/终止打断的
                    // 轮次也要补 RoundEnded，保持 trace 里两者成对
                    // （v1.1 契约：每轮结束一次 + 每次中途暂停一次——
                    // ask_human 在 turn 内 pause 会话后走的就是这条路，
                    // 此前漏发导致 hil_v11_trace_events_e2e 失败）。
                    mgr.emit_round_ended(round_num);
                    continue 'rounds;
                }
                // Per-role pause (HIL v1.4): skip only this role's turn
                // while the rest of the round proceeds. Orthogonal to
                // the global state check above — `continue` (this role)
                // rather than `continue 'rounds` (whole round).
                if mgr.is_role_paused(&role_id) {
                    renderer
                        .on_status(&format!(
                            "[{} round {}: skipped — role paused]",
                            role_id, round_num
                        ))
                        .await;
                    continue;
                }
                // 统一实现见 latte_agent_core::inject_queue。旧的内联版本**不检查
                // 空内容**，空队列文件会注入一条只有 [INJECTED] 头、没有正文的
                // 消息（controller 那份内联版检查了，两边行为不一致）。
                if let Some(content) =
                    latte_agent_core::inject_queue::drain(mgr.worktree_root(), &role_id)
                {
                    let synth = Message {
                        role: MsgRole::User,
                        content: vec![latte_ai::models::ContentPart::text(
                            latte_agent_core::inject_queue::format_injected(&content),
                        )],
                        tool_call_id: None,
                        tool_calls: None,
                    };
                    mgr.append_to_role(&role_id, synth).ok();
                }
                // Slice plan.md for this role (H2-tagged section + initial-prompt).
                let plan_slice = plan_md_slice_for(&mgr.record().plan_md, &role_id);
                if !plan_slice.is_empty() {
                    let synth = Message {
                        role: MsgRole::User,
                        content: vec![latte_ai::models::ContentPart::text(format!(
                            "[PLAN SLICE]\n{}",
                            plan_slice
                        ))],
                        tool_call_id: None,
                        tool_calls: None,
                    };
                    mgr.append_to_role(&role_id, synth).ok();
                }
                mgr.advance_turn().ok();
            }

            // Find the runner for this role. The Vec is built once
            // in `run_hil_chat` and lives for the whole REPL
            // session, so a missing entry is a programming error.
            let runner = runners
                .iter_mut()
                .find(|(id, _)| id == &role_id)
                .map(|(_, r)| r)
                .expect("runner for role should exist");

            // Replay the role's persistent history into the
            // runner's `ConversationContext`. The runner was built
            // empty in `run_hil_chat`; on every round we clear and
            // copy the latest `role_history(role_id)` into the
            // context so the model sees all prior turns (including
            // any specialist output from earlier in the same round
            // that the manager needs to read). The synthetic
            // `[INJECTED]` and `[PLAN SLICE]` messages added above
            // are already in `role_history`, so they replay along
            // with everything else.
            {
                let mgr = session_arc.lock().await;
                let history = mgr.role_history(&role_id);
                let ctx = runner.context_mut();
                ctx.clear();
                for m in history {
                    ctx.push(m);
                }
            }

            // Drive the LLM. We pass no new messages — everything
            // the model needs is in the replayed context.
            renderer
                .on_status(&format!(
                    "[{} round {}: calling LLM...]",
                    role_id, round_num
                ))
                .await;
            let turn_result = runner.run_turn(&[], None).await;
            let new_assistant_text = match turn_result {
                Ok(text) => {
                    renderer
                        .on_status(&format!(
                            "[{} round {}: ok, {} chars]",
                            role_id,
                            round_num,
                            text.len()
                        ))
                        .await;
                    text
                }
                Err(e) => {
                    // Don't pause on a transient LLM error — the
                    // supervisor's dead-loop window will catch
                    // repeated failures via the decision_kind
                    // signal below. We emit the error so the
                    // operator sees what happened, and leave the
                    // assistant message empty so the role history
                    // doesn't grow on a hard failure.
                    renderer
                        .on_error(&format!("[{} round {}: error: {}]", role_id, round_num, e))
                        .await;
                    String::new()
                }
            };

            // Persist the assistant turn back to the
            // SessionManager so the next round's replay sees it.
            // Seed the supervisor with `runner.last_decision_kind()`
            // (text vs tool_call vs delegate vs ask_human) instead
            // of the v1.1 stub's raw text dump.
            {
                let mut mgr = session_arc.lock().await;
                if !new_assistant_text.is_empty() {
                    let assistant_msg = Message {
                        role: MsgRole::Assistant,
                        content: vec![latte_ai::models::ContentPart::text(new_assistant_text)],
                        tool_call_id: None,
                        tool_calls: None,
                    };
                    if let Err(e) = mgr.append_to_role(&role_id, assistant_msg) {
                        renderer
                            .on_error(&format!(
                                "[{} round {}: failed to append assistant turn: {}]",
                                role_id, round_num, e
                            ))
                            .await;
                    }
                }
            }
            let decision_kind = runner.last_decision_kind();
            let pause_reason = scheduler.supervisor.observe(&role_id, 100, &decision_kind);
            if let Some(reason) = pause_reason {
                {
                    let mut mgr = session_arc.lock().await;
                    let _ = mgr.pause_with_reason(&reason);
                }
                let mgr = session_arc.lock().await;
                mgr.emit_round_ended(round_num);
                renderer
                    .on_status(&format!("[supervisor pause: {}]", reason))
                    .await;
                continue 'rounds;
            }
        }

        // Round ended
        {
            let mut mgr = session_arc.lock().await;
            mgr.emit_round_ended(round_num);
            mgr.advance_turn().ok();
        }
        print!("> ");
        stdout.flush()?;
    }

    Ok(())
}

fn queue_inject(worktree_root: &Path, role_id: &str, message: &str) -> std::io::Result<()> {
    let dir = worktree_root.join(".latte").join("inject");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.txt", role_id));
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(f, "{}", message)?;
    Ok(())
}

// =====================================================================
// ask_human tool registration (HIL v1.1 phase 6)
// =====================================================================
//
// `ask_human` is registered as a per-specialist tool (NOT for manager).
// The tool does not return a value at the call site; instead, the
// session auto-transitions to `Paused` with `pause_reason = "ask_human:
// <role> asked: <question>"`, emits a `TraceEvent::AskHuman` (if a sink
// is attached — no-op otherwise), and the REPL driver surfaces the
// question to the human. The human's reply resumes the session and the
// next round (or the current round's remaining roles) re-invokes the
// target role's `run_turn` with the human's reply in its history.
pub fn register_ask_human_tool(
    tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    session: std::sync::Arc<tokio::sync::Mutex<latte_agent_core::session::SessionManager>>,
    role_id: String,
) {
    use latte_rs_agent_tools::error::ToolError;
    use latte_rs_agent_tools::types::{
        PropertyType, SharedToolHandler, Tool, ToolExecutionContext, ToolInputProperty,
        ToolInputSchema,
    };

    let input_schema = ToolInputSchema {
        schema_type: latte_rs_agent_tools::types::SchemaType,
        properties: vec![(
            "question".into(),
            ToolInputProperty {
                property_type: PropertyType::String,
                description: Some(
                    "Free-form question to surface to the human. The session pauses with this question; the human's reply resumes the session and is appended to the calling role's history.".into(),
                ),
                enum_values: None,
                minimum: None,
                maximum: None,
                min_length: None,
                max_length: None,
                items: None,
                properties: None,
                required: None,
                additional_properties: None,
                ref_: None,
            },
        )]
        .into_iter()
        .collect(),
        required: Some(vec!["question".into()]),
        ..Default::default()
    };

    // The handler is async (BoxFuture). We use `tokio::sync::Mutex::blocking_lock`
    // inside the future because tool handlers run on the agent's blocking
    // dispatch thread (see `register_delegate_tool` for the same pattern with
    // `Arc<Semaphore>` — synchronous locks inside a BoxFuture are fine here
    // since the future itself is invoked from a `spawn_blocking` context by
    // `ToolManager::execute`).
    let role_for_handler = role_id.clone();
    let session_for_handler = session.clone();
    let handler: SharedToolHandler = std::sync::Arc::new(
        move |input: serde_json::Value, _ctx: ToolExecutionContext| {
            let role_for_closure = role_for_handler.clone();
            let session_for_closure = session_for_handler.clone();
            Box::pin(async move {
                let question = input
                    .get("question")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let reason = format!("ask_human: {} asked: {}", role_for_closure, question);
                let mut mgr = session_for_closure.lock().await;
                if let Err(e) = mgr.pause_with_reason(&reason) {
                    eprintln!("[ask_human] pause_with_reason failed: {}", e);
                }
                mgr.emit_ask_human_event(&role_for_closure, &question);
                Err(ToolError::Other(format!(
                    "session paused: ask_human from {}",
                    role_for_closure
                )))
            })
        },
    );

    let tool = Tool::builder(
        "ask_human".to_string(),
        "Ask the human a question and pause the session. The session transitions to Paused with reason `ask_human: <role> asked: <question>`, a TraceEvent::AskHuman is emitted, and the human's reply resumes the session and is appended to the calling role's history.".to_string(),
        input_schema,
        handler,
    )
    .build();

    // Register the tool on the manager's tool registry. The second argument
    // is an optional package namespace — we pass `Some("specialist")` to
    // mirror how `register_delegate_tool` tags the manager-only tool with
    // `Some("manager")`, so trace consumers can filter by namespace.
    tm.register(tool, Some("specialist"));
}

/// Parse the role_id out of a pause_reason of the form
/// "ask_human: <role_id> asked: <question>". Returns None if the
/// pause_reason does not match this format.
fn parse_ask_human_role(mgr: &SessionManager) -> Option<String> {
    let reason = mgr.record().pause_reason.as_deref()?;
    let after = reason.strip_prefix("ask_human: ")?;
    let role_end = after.find(" asked: ")?;
    Some(after[..role_end].to_string())
}

/// Parse the question out of a pause_reason of the form
/// "ask_human: <role_id> asked: <question>". Returns "" if the
/// pause_reason does not match.
fn parse_ask_human_question(mgr: &SessionManager) -> String {
    let Some(reason) = mgr.record().pause_reason.as_deref() else {
        return String::new();
    };
    let Some(after) = reason.strip_prefix("ask_human: ") else {
        return String::new();
    };
    match after.find(" asked: ") {
        Some(idx) => after[idx + " asked: ".len()..].to_string(),
        None => String::new(),
    }
}
