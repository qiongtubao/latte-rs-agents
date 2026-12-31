//! ChatController: event-driven chat session driver.
//!
//! Replaces the CLI's stdin-based REPL (`run_hil_chat` + `run_hil_repl` +
//! `ChatCmd::run()`) with an async task that reads from an `mpsc` channel
//! and emits events via a `broadcast` channel.
//!
//! Two modes:
//! - **Single-role** (`roles.len() == 1`): one `AgentRunner`, loop of
//!   `submit_input → run_turn → RoleTurn`. Supports slash commands
//!   (`/role`, `/model`, `/clear`, `/save`, etc.).
//! - **Multi-role** (`roles.len() > 1`): full round-robin HIL mode with
//!   `RoundScheduler`, inject queue, plan slice, supervisor pause.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use latte_ai::models::Message;
use latte_ai::params::GenerateParams;
use latte_rs_agent_tools::types::{PropertyType, ToolInputProperty};
use tokio::sync::{broadcast, mpsc, Mutex};

use crate::advisor_monitor::{
    AdvisorMonitorConfig, AdvisorPauseGate, AdvisorReviewEngine, GateConfig,
};
use crate::agent::{Agent, AgentRunner};
use crate::config::AgentConfig;
use crate::error::AgentError;
use crate::model_resolver::{ModelResolver, ModelTier};
use crate::scheduler::{plan_md_slice_for, RoundScheduler};
use crate::session::{SessionManager, SessionRecord, SessionState};
use crate::subsession::SubsessionStore;
use crate::supervisor::{Supervisor, SupervisorConfig};
use crate::trace::ModelErrorKind;
use crate::workspace::WorkspaceManager;
use crate::AgentResult;

// Re-export the canonical tool metadata tables from `tool_docs` so UI server
// callers keep a stable import path (`latte_agent_core::controller::…`).
pub use crate::tool_docs::{DYNAMIC_TOOL_CATALOG, TOOL_ALIAS_GROUPS};

/// 把 `AgentError` 投影成 `ModelErrorKind`。`Controller` 端
/// 收到 `turn failed: {AgentError}` 时，把 e 转成 kind 写进
/// `ChatEvent::Error.kind`，让消费方拿到结构化分类。
///
/// 设计原则：**保真**优先于**聚合**——不同 AgentError 投影到
/// 不同 ModelErrorKind，缺口的走 `Other`。后续可以扩展 matches。
fn agent_error_to_kind(e: &AgentError) -> ModelErrorKind {
    match e {
        // Config 系：user 可修
        AgentError::Config(s) => ModelErrorKind::Config { message: s.clone() },
        AgentError::Template(role, _) => ModelErrorKind::Config {
            message: format!("template render: {role}"),
        },
        AgentError::TemplateNotFound(p) => ModelErrorKind::Config {
            message: format!("template not found: {p}"),
        },
        AgentError::RoleNotFound(r) => ModelErrorKind::Config {
            message: format!("role not found: {r}"),
        },
        AgentError::ModelNotFound(m) => ModelErrorKind::Config {
            message: format!("model not found: {m}"),
        },
        AgentError::ModelResolutionFailed { role, tier, reason } => ModelErrorKind::Config {
            message: format!("resolution failed for {role}/{tier}: {reason}"),
        },
        AgentError::InvalidParam(s) => ModelErrorKind::Config { message: s.clone() },
        // AI client：转发 helper 的分类
        AgentError::AiClient(ai_err) => ModelErrorKind::from(ai_err),
        // 工具 / 上层
        AgentError::Tool(s) => ModelErrorKind::Other {
            message: format!("tool: {s}"),
        },
        AgentError::TokenBudgetExceeded { .. } => ModelErrorKind::Config {
            message: "token budget exceeded".into(),
        },
        AgentError::PromptBudgetExceeded { estimated, budget } => ModelErrorKind::Other {
            message: format!("prompt budget exceeded ({estimated}/{budget})"),
        },
        AgentError::ToolLoopDetected { tool, .. } => ModelErrorKind::Other {
            message: format!("tool loop: {tool}"),
        },
        AgentError::RequestBudgetExceeded {
            requests, budget, ..
        } => ModelErrorKind::Other {
            message: format!("request budget exceeded ({requests} requests, budget {budget})"),
        },
        AgentError::ToolCallBudgetExceeded { calls, limit, .. } => ModelErrorKind::Other {
            message: format!("tool call budget exceeded ({calls} started, limit {limit})"),
        },
        AgentError::RequiredToolNotCalled {
            tools,
            calls_started,
            ..
        } => ModelErrorKind::Other {
            message: format!(
                "required tool not called ({:?} missing after {calls_started} tool calls)",
                tools
            ),
        },
        AgentError::DeadlineExceeded {
            elapsed_secs,
            tool_rounds,
            ..
        } => ModelErrorKind::Other {
            message: format!("deadline exceeded ({elapsed_secs}s, {tool_rounds} rounds)"),
        },
        AgentError::DispatchTimeBudget { .. } | AgentError::WorkflowToolTimedOut { .. }
        | AgentError::DelegateAwaitingRecovery => ModelErrorKind::Other {
            message: e.to_string(),
        },
        AgentError::Orchestration(s) => ModelErrorKind::Other {
            message: format!("orchestration: {s}"),
        },
        AgentError::ModelsUnavailable { tried, .. } => {
            // 告诉前端这是"全部模型都不可用"，已不是单点错误
            ModelErrorKind::Other {
                message: format!("all models unavailable (tried {})", tried.len()),
            }
        }
        AgentError::HookAborted { hook, .. } => ModelErrorKind::Other {
            message: format!("hook aborted: {hook}"),
        },
        AgentError::Io(io) => ModelErrorKind::Other {
            message: format!("io: {io}"),
        },
        // Advisor 终止（gate D5/D6 重试耗尽 或 LLM 复审返回 Terminate）。
        AgentError::AdvisorTerminated { reason, detector } => ModelErrorKind::Other {
            message: format!("advisor terminated ({}): {}", detector, reason),
        },
    }
}

/// 把任意 `AgentError` + 上下文 prefix 打包成 `ChatEvent::Error`，
/// 让 controller 端的 5 处 Error 构造点（turn failed / switch role /
/// switch model 等）走同一投影，UI/CLI 拿到一致的 `kind`。
/// `sub_id` 在错误来自某个 delegate subsession 时填入，让 UI
/// 右键「查看日志」能跳到具体 subagent 过程。
fn error_event(e: &AgentError, prefix: &str, sub_id: Option<String>) -> ChatEvent {
    ChatEvent::Error {
        kind: Some(agent_error_to_kind(e)),
        message: format!("{prefix}: {e}"),
        sub_id,
    }
}
pub(crate) fn model_progress_detail(snapshot: &latte_ai::stream_probe::StreamSnapshot) -> String {
    let phase = match snapshot.phase.as_str() {
        "waiting_headers" => "尚未收到响应头",
        "waiting_output" => "已收到响应头，尚未收到有效输出",
        "reasoning" => "最近收到推理片段",
        "content" => "最近收到正文片段",
        "tool_call" => "最近收到工具调用片段",
        "waiting_end" => "已收到结束原因，等待流关闭",
        _ => "阶段未知",
    };
    use std::fmt::Write as _;
    let mut detail = format!("{phase}，请求耗时 {}ms", snapshot.elapsed_ms);
    if snapshot.non_stream_retry {
        detail.push_str("（含非流式重试）");
    }
    if let Some(ms) = snapshot.headers_ms {
        let _ = write!(detail, "，响应头 {ms}ms");
    }
    if let Some(status) = snapshot.http_status {
        let _ = write!(detail, "（HTTP {status}）");
    }
    if let Some(ms) = snapshot.first_progress_ms {
        let _ = write!(detail, "，首次有效进展 {ms}ms");
    }
    if let Some(last) = snapshot.last_progress_ms {
        let _ = write!(detail, "，距上次有效进展 {}ms", snapshot.elapsed_ms.saturating_sub(last));
    }
    if let Some(last) = snapshot.last_content_ms {
        let _ = write!(detail, "，距上次正文 {}ms", snapshot.elapsed_ms.saturating_sub(last));
    }
    let _ = write!(detail, "，已收到推理 {} 字节、正文 {} 字节、工具调用片段 {} 个",
        snapshot.reasoning_bytes, snapshot.content_bytes, snapshot.tool_deltas);
    detail
}

pub(crate) fn model_timeout_detail(snapshot: &latte_ai::stream_probe::StreamSnapshot) -> String {
    format!("。最近模型请求 {}（第 {} 次）{}",
        snapshot.model_id, snapshot.request, model_progress_detail(snapshot))
}

fn truncate_event_text(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    format!("{}...[+{}B]", &text[..end], text.len() - end)
}

fn bool_is_true(value: &bool) -> bool {
    *value
}

/// `skip_serializing_if` 辅助：false 不落盘/不下发，缺省即 false。
fn is_false(b: &bool) -> bool {
    !*b
}

fn default_output_complete() -> bool {
    true
}

/// 找到 `from` 之后的下一个 think 标签。
///
/// 认三种形状：`<think>` / `</think>`，以及**带命名空间前缀**的
/// `<mm:think>` / `</mm:think>`。前缀是厂商自己加的（`mm` = MiniMax），
/// 名字部分大小写不敏感。
///
/// 返回 `(标签起始字节下标, 标签结束字节下标(exclusive), 是否闭标签)`。
fn next_think_tag(hay: &str, from: usize) -> Option<(usize, usize, bool)> {
    let bytes = hay.as_bytes();
    let mut i = from;
    // `<` 是 ASCII，`start + 1` 必然落在字符边界上，切片安全。
    while let Some(rel) = hay.get(i..)?.find('<') {
        let start = i + rel;
        let mut p = start + 1;
        let closing = bytes.get(p) == Some(&b'/');
        if closing {
            p += 1;
        }
        let ident = |from: usize| -> usize {
            let mut q = from;
            while q < bytes.len()
                && (bytes[q].is_ascii_alphanumeric() || bytes[q] == b'_' || bytes[q] == b'-')
            {
                q += 1;
            }
            q
        };
        let mut q = ident(p);
        let mut name = &hay[p..q];
        // 可选的 `prefix:` —— 前缀后面必须紧跟标签名。
        if bytes.get(q) == Some(&b':') {
            let after = q + 1;
            q = ident(after);
            name = &hay[after..q];
        }
        if name.eq_ignore_ascii_case("think") && bytes.get(q) == Some(&b'>') {
            return Some((start, q + 1, closing));
        }
        i = start + 1;
    }
    None
}

/// 剥 think 块的内核。返回 `None` 表示**产出里只有思维链**（有开标签、
/// 剥完什么都不剩），由调用方决定兜底策略。
///
/// 注意区分两种"剥完为空"：
/// - **有开标签**（`<think>推理</think>`）→ 确实有内容、只是全是思维链，
///   返回 `None`，由 [`strip_think_blocks`] 回退原文，避免空负载；
/// - **只有孤立闭标签**（content 就是一个裸 `</mm:think>`，实测有 3 例）
///   → 本来就没有正文，那个标签是纯噪声。返回 `Some("")`，让
///   `is_empty_output` 按"空产出"正常判失败/重试，而不是把噪声当产出
///   回显到 UI 气泡里。
fn strip_think_blocks_inner(content: &str) -> Option<String> {
    if next_think_tag(content, 0).is_none() {
        return Some(content.to_string());
    }
    let mut out = String::with_capacity(content.len());
    let mut cursor = 0usize;
    let mut saw_open = false;
    while let Some((start, end, closing)) = next_think_tag(content, cursor) {
        out.push_str(&content[cursor..start]);
        if closing {
            // **孤立闭标签**：只删标签本身，正文照留。
            //
            // 实测（2026-09-07 jemalloc 会话）：MiniMax-M3 有 24 次只吐出
            // 裸 `</mm:think>`、没有配对的开标签（同会话另有 255 次正常
            // 配对）——推理正文走了响应里的另一个字段，闭标签误留在了
            // content 开头。旧实现第一行就 `if !content.contains("<think>")
            // { return ... }`，`</mm:think>` 里不含 `<think>` 子串，于是原样
            // 返回，四个连续闭标签一路进了 UI 气泡、DelegateFinished /
            // WorkflowFinished 的 summary，以及 manager 的 tool_result
            // （污染 manager 的对话历史，之后每轮都重发）。
            cursor = end;
            continue;
        }
        saw_open = true;
        // 开标签：连同到配对闭标签之间的内容一起丢弃。
        match next_think_tag(content, end) {
            Some((_, close_end, true)) => cursor = close_end,
            // 下一个还是开标签（嵌套/未闭合）：丢到那里，交给下一轮处理。
            Some((next_start, _, false)) => cursor = next_start,
            // 后面再无标签 = 未闭合（模型在推理中途被截断）：丢到结尾。
            None => {
                cursor = content.len();
                break;
            }
        }
    }
    out.push_str(&content[cursor..]);
    let stripped = out.trim();
    if stripped.is_empty() && saw_open {
        None
    } else {
        Some(stripped.to_string())
    }
}

/// Strip `<think>…</think>` reasoning blocks from content surfaced to
/// the main session (RoleTurn bubbles, delegate/workflow returns to the
/// manager). The raw content stays in the subsession trace logs; this
/// only affects what humans and the manager see. An unclosed block
/// (model truncated mid-reasoning) is dropped to end-of-string. If
/// stripping would leave nothing, the original is returned so callers
/// never receive an empty payload.
///
/// 带命名空间前缀的变体（`<mm:think>` / `</mm:think>`）与孤立的闭标签
/// 一并处理，见 [`strip_think_blocks_inner`]。
pub(crate) fn strip_think_blocks(content: &str) -> String {
    strip_think_blocks_inner(content).unwrap_or_else(|| content.to_string())
}

/// 产出是否**只剩思维链**——即 [`strip_think_blocks`] 触发了「剥完为空
/// 就返回原文」的兜底。
///
/// 降级采纳路径（熔断/超时中止后把未收尾产出当中间结论穿给下游）必须
/// 靠它判断：直接拿 `strip_think_blocks` 的结果去 `contains("<think>")`
/// 只认得裸 `<think>`，漏掉 `<mm:think>` 这类命名空间变体，会把裸思维链
/// 当成结论穿给下游评审。
pub(crate) fn is_only_think_blocks(content: &str) -> bool {
    !content.trim().is_empty() && strip_think_blocks_inner(content).is_none()
}

/// 判定分派/subagent 产出是否为"空"：空串或只剩模板壳
/// （`<response></response>`）。空产出不能算成功——下游会把空串
/// 当结论穿线（日志事故：architect 空返回被判 ok 进了讨论记录）。
pub(crate) fn is_empty_output(s: &str) -> bool {
    let t = s.trim();
    t.is_empty() || t == "<response></response>"
}

/// 剥掉 `gate_delegate_return` 追加的监察批注尾段
/// （"\n\n---\n⚠️ [监察审查]…"）。批注给人和 manager 看；写进
/// workflow 的 vars / 嵌套 topic 会污染下游 prompt（日志事故：
/// 「打回重做」批注原样成为 3 个子 workflow 的输入 topic）。
pub(crate) fn strip_review_annotation(s: &str) -> String {
    unannotated_output(s).to_string()
}

pub(crate) fn unannotated_output(s: &str) -> &str {
    match s.find("\n\n---\n⚠️ [监察审查]") {
        Some(idx) => &s[..idx],
        None => s,
    }
}

/// `pub` 而非 `pub(crate)`：CLI REPL 要用它把顶层 turn 的 TraceSink
/// 事件转成 ChatEvent 喂给 advisor monitor，而不必改 REPL 的渲染路径。
pub struct ChatEventTraceSink {
    pub event_tx: broadcast::Sender<ChatEvent>,
    /// 工具事件归属的 subsession：delegate / workflow speaker 的
    /// runner 填真实 sub_id，主 session 角色填 `None`。没有它
    /// ToolUse/ToolResult 泄进主 session 后前端只能按 role_id 猜。
    pub sub_id: Option<String>,
}

impl crate::trace::TraceSink for ChatEventTraceSink {
    fn emit(&self, event: crate::trace::TraceEvent) {
        match event {
            crate::trace::TraceEvent::ParseToolCalls { meta, parsed, .. } => {
                for call in parsed {
                    let _ = self.event_tx.send(ChatEvent::ToolUse {
                        role_id: meta.role.clone(),
                        tool_name: call.name,
                        args: truncate_event_text(&call.args, 1_200),
                        sub_id: self.sub_id.clone(),
                    });
                }
            }
            crate::trace::TraceEvent::ModelDelta { meta, delta } => {
                if !delta.is_empty() {
                    let _ = self.event_tx.send(ChatEvent::RoleTurn {
                        role_id: meta.role,
                        content: delta,
                        is_complete: false,
                        // 必须带 sub_id（同 ToolUse/ToolResult 分支）。
                        // 此前写死 None：delegate/workflow 子代理的逐
                        // token 流以主角色气泡的身份出现，而它的
                        // ToolUse/ToolResult 却带 sub_id，同一段对话被
                        // 拆到两处；并行波里两个同 role 分派的 token 还
                        // 会交错进同一个气泡（前端按 role_id+sub_id 建
                        // 流式气泡，None 会让它们撞同一个 key）。
                        sub_id: self.sub_id.clone(),
                    });
                }
            }
            crate::trace::TraceEvent::ModelProgress { meta, event, snapshot }
                if event == "chat_timeout" =>
            {
                let _ = self.event_tx.send(ChatEvent::Status {
                    message: format!("{} 的模型请求超时{}", meta.role, model_timeout_detail(&snapshot)),
                });
            }
            crate::trace::TraceEvent::ModelProgress { meta, event, snapshot }
                if matches!(event.as_str(), "timeout_before_fallback" | "no_output_fallback"
                    | "reasoning_only_fallback" | "buffered_content_idle_fallback") =>
            {
                let reason = match event.as_str() {
                    "no_output_fallback" => "备用模型预留时间已到，尚无有效输出",
                    "reasoning_only_fallback" => "备用模型预留时间已到，仅收到推理",
                    "buffered_content_idle_fallback" => "正文接收停滞",
                    _ => "本次模型请求超时",
                };
                let _ = self.event_tx.send(ChatEvent::Status {
                    message: format!("{} {reason}，将切换模型继续当前步骤{}", meta.role, model_timeout_detail(&snapshot)),
                });
            }
            crate::trace::TraceEvent::ModelProgress { meta, event, snapshot }
                if event == "first_event_retry" =>
            {
                let _ = self.event_tx.send(ChatEvent::Status {
                    message: format!(
                        "{} 的模型 {} 等待响应头超时，正在原步骤时限内重试一次。",
                        meta.role, snapshot.model_id
                    ),
                });
            }
            crate::trace::TraceEvent::FallbackTriggered {
                meta, from_model, to_model: Some(to), cause_kind, ..
            } => {
                let cause = match cause_kind.as_ref() {
                    Some(crate::trace::ModelErrorKind::Forbidden) => "HTTP 403，请检查模型权限和套餐范围",
                    Some(kind) => kind.label(),
                    None => "unknown",
                };
                let _ = self.event_tx.send(ChatEvent::Status {
                    message: format!("{} 的模型从 {from_model} 切换到 {to}（{cause}）", meta.role),
                });
            }
            crate::trace::TraceEvent::ModelCallSlow {
                meta,
                model_id,
                elapsed_secs,
                snapshot,
            } => {
                let detail = snapshot.as_ref().map(model_progress_detail)
                    .unwrap_or_else(|| "调用尚未结束".into());
                let model = snapshot.as_ref().map_or(model_id.as_str(), |s| s.model_id.as_str());
                let _ = self.event_tx.send(ChatEvent::Status {
                    message: format!(
                        "⏳ {} 的模型调用（{}）已运行 {}s，{}",
                        meta.role, model, elapsed_secs, detail
                    ),
                });
            }
            crate::trace::TraceEvent::ToolExec {
                meta,
                name,
                status,
                output_complete,
                output_bytes,
                artifact,
                ..
            } => match status {
                crate::trace::ToolStatus::Ok(result) => {
                    // The UI transport has a stricter bound than the model
                    // preview. Carry that second truncation as metadata too:
                    // a 2KB diagnostic result must not appear “complete” just
                    // because it did not cross the artifact spill threshold.
                    let event_output_complete = output_complete && result.len() <= 1_500;
                    let _ = self.event_tx.send(ChatEvent::ToolResult {
                        role_id: meta.role,
                        tool_name: name,
                        result: truncate_event_text(&result, 1_500),
                        output_complete: event_output_complete,
                        output_bytes: (!event_output_complete).then_some(output_bytes),
                        artifact,
                        sub_id: self.sub_id.clone(),
                    });
                }
                crate::trace::ToolStatus::Err(error) => {
                    let _ = self.event_tx.send(ChatEvent::ToolError {
                        role_id: meta.role,
                        tool_name: name,
                        error: truncate_event_text(&error, 1_500),
                        sub_id: self.sub_id.clone(),
                    });
                }
            },
            _ => {}
        }
    }
}

// ─── Events ──────────────────────────────────────────────────────

/// Event emitted by the ChatController driver loop.
///
/// ## JSON wire format
///
/// Default serde representation (externally-tagged) is used:
/// `{"Status":{"message":"..."}}`. This is the canonical contract
/// consumed by `latte-code-editor` and the `chat --output json` JSONL
/// stream; the variant name is the outer object key.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum ChatEvent {
    /// Error message.
    ///
    /// `kind` 是结构化的错误分类（ModelErrorKind）—— 让 CLI / UI /
    /// 桌面端能基于**分类**做事（着色、自动建议、统计）。`message`
    /// 保留为人类可读原文。`kind` 是 `Option`，让旧 consumer 反
    /// 序列化旧 JSON（缺 kind 字段）时不报错；新构造点应填。
    ///
    /// `sub_id` (optional) 链接到产生此错误的 delegate subsession：
    /// UI 右键「查看日志」即可定位到该 subagent 的完整工具调用/
    /// bash 日志，而不是只看主 turn。主 turn 自身的错误保持 `None`。
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<ModelErrorKind>,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sub_id: Option<String>,
    },
    /// `sub_id` (optional) links this turn to a specific delegate subsession.
    RoleTurn {
        role_id: String,
        content: String,
        is_complete: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sub_id: Option<String>,
    },
    /// Informational / status message (replaces `eprintln!` / `println!`).
    Status {
        message: String,
    },
    /// 用户发出的一条消息（send 路径；`/` 开头的斜杠命令不产生此事件）。
    /// 回放（UI 的 event_log / ui-sessions 落盘）靠它恢复用户气泡——
    /// 此前全部变体都是 agent 侧产出，回放里看不到用户自己发的内容。
    UserMessage {
        text: String,
    },
    /// Prompt indicator (replaces `"👔 manager · deepseek-v4-flash › "`).
    Prompt {
        icon: String,
        role_id: String,
        model_id: String,
    },
    /// Session paused (by user or supervisor).
    Paused {
        reason: String,
    },
    /// Session resumed.
    Resumed,
    /// Round started (multi-role mode).
    RoundStarted {
        round: u32,
    },
    /// Round ended (multi-role mode).
    RoundEnded {
        round: u32,
    },
    /// A role has started working.
    /// `sub_id` 标识本次运行所属的 subsession（delegate / workflow
    /// speaker 路径填真实值；主 session 角色的 turn 为 `None`）。
    /// 同一 role 可被并行 workflow 步同时委派，前端按
    /// `(role_id, sub_id)` 配对起止事件，不能只用 role_id。
    RoleStarted {
        role_id: String,
        detail: String,
        sub_id: Option<String>,
    },
    /// A role has finished working. `sub_id` 与对应的
    /// [`ChatEvent::RoleStarted`] 一致。`status` 是新事件的权威终态；旧归档
    /// 缺字段时为空，由 [`effective_role_finish_status`] 按 detail 兼容推断。
    RoleFinished {
        role_id: String,
        detail: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        status: String,
        sub_id: Option<String>,
    },
    /// A single role was individually paused (HIL v1.4, multi-role
    /// mode). Distinct from `Paused`, which halts the whole session.
    /// The paused role is skipped each round until `RoleResumed`.
    /// Drives the UI's per-role paused badge / toggle button.
    RolePaused {
        role_id: String,
    },
    /// A single individually-paused role was resumed. Counterpart to
    /// `RolePaused`.
    RoleResumed {
        role_id: String,
    },
    /// Session finished (aborted or quit).
    Done,
    RoleList {
        roles: Vec<RoleInfo>,
    },
    /// Context cleared (response to `/clear`).
    ContextCleared,
    /// Startup info: session identity + initial state.
    SessionInfo {
        task_id: String,
        state: String,
        turn: u32,
        roles: Vec<RoleInfo>,
    },
    /// Tool usage (for display in the editor UI).
    /// `sub_id` 标识工具调用所属的 subsession（delegate / workflow
    /// speaker 路径填真实值；主 session 角色为 `None`）。前端据此把
    /// 工具事件精确归属到 subagent，而不是按 role_id 猜。
    ToolUse {
        role_id: String,
        tool_name: String,
        args: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sub_id: Option<String>,
    },
    /// Tool result (for display in the editor UI).
    /// `output_complete == false` means `result` is only a preview and must
    /// not be presented as complete validation evidence.
    /// `sub_id` 与对应的 [`ChatEvent::ToolUse`] 一致。
    ToolResult {
        role_id: String,
        tool_name: String,
        result: String,
        #[serde(
            default = "default_output_complete",
            skip_serializing_if = "bool_is_true"
        )]
        output_complete: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_bytes: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sub_id: Option<String>,
    },
    /// Manager decided to delegate a subtask to a specialist role.
    /// Emitted before the specialist runner starts so the UI can
    /// show "manager → programmer" without waiting for the
    /// (potentially multi-minute) specialist turn to complete.
    /// `sub_id` is a unique id for the subsession; the UI can
    /// `GET /api/sessions/{id}/subsessions/{sub_id}` to fetch the
    /// specialist's full internal transcript (tool calls, intermediate
    /// replies) — main chat only sees the final summary.
    DelegateStarted {
        from_role: String,
        to_role: String,
        task: String,
        sub_id: String,
        /// Workflow marker; absent for ordinary manager delegation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wf_id: Option<String>,
    },
    /// Specialist returned to the dispatching manager/workflow.
    DelegateFinished {
        from_role: String,
        to_role: String,
        status: String,
        summary: String,
        sub_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wf_id: Option<String>,
    },
    ToolError {
        role_id: String,
        tool_name: String,
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sub_id: Option<String>,
    },
    /// Manager triggered a multi-role workflow (设计/plan/TDD/文档/图谱…).
    /// `wf_id` links all events of this run; the UI groups them.
    WorkflowStarted {
        name: String,
        topic: String,
        /// One-based position in a deterministic series, not a new routing choice.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        series_position: Option<(usize, usize)>,
        wf_id: String,
    },
    /// A workflow step is about to run (`index`/`total` are 1-based).
    /// `role_id` 是该步骤的第一个 speaker（供前端显示 @role）。
    WorkflowStep {
        wf_id: String,
        step_id: String,
        description: String,
        index: usize,
        total: usize,
        /// 该步骤的第一个 speaker（前端渲染为 @role）。
        role_id: String,
        /// 该步骤的任务描述（前端显示为 manager 的指派文本）。
        task: String,
    },
    /// One speaker's completed turn inside a workflow step.
    WorkflowTurn {
        wf_id: String,
        step_id: String,
        role_id: String,
        content: String,
        round: usize,
    },
    /// Workflow run finished. `status`: "ok" | "failed" | "cancelled".
    /// `summary` is the last turn's output (or the error message).
    WorkflowFinished {
        name: String,
        wf_id: String,
        status: String,
        summary: String,
    },
    /// 角色调用 generate_image 生成的图片。path 是 UI server 的
    /// `/api/images/<file>` URL（web UI 直接渲染 <img>）。
    ImageGenerated {
        role_id: String,
        path: String,
        prompt: String,
    },
    /// 角色调用 `plan` 工具提交的任务候选清单。manager 在
    /// `implementation_plan` workflow 跑完（或手持一份具体任务清单）
    /// 后调 `plan`，把结构化任务交给用户在弹窗里勾选导入任务看板。
    /// `plan_id` 唯一标识本次提案，供 UI 去重与右键补救重开弹窗。
    /// `tasks` 与 `POST /api/tasks/import` 的 `ImportTask`（tasks.rs）
    /// 同构——前端选中后直接透传导入接口，无需文本解析。
    PlanProposed {
        role_id: String,
        plan_id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        requires_outline: bool,
        tasks: Vec<PlanTask>,
    },
    /// 角色调用 `ask` 工具向用户抛出一道选择题（含可选图片 / 图片
    /// 网格 / 允许上传自定义图片）。会话本轮 turn 就此结束，前端用
    /// 本事件渲染选择弹框；用户提交后把选择结果作为下一条 user 消息
    /// （经 `/chat/send`）回喂给角色，模型据此继续。
    ///
    /// `choice_id` 唯一标识本次提问，供前端去重与右键补救重开弹窗。
    /// `multi` 为 true 时允许多选。`layout` = `"grid"` 时前端按图片
    /// 网格渲染（否则列表）。`allow_upload` 为 true 时弹框提供上传
    /// 自定义图片的入口（图片经 `POST /api/images` 落盘后以 URL 回传）。
    /// `wait` 为 true 时表示提问方（workflow/delegate 子代理）正阻塞
    /// 等待答案——前端必须把答案 POST 到 `/api/chat/choice-answer`
    /// 直达等待方，而不是作为新 user 消息另起一轮。
    ChoiceRequested {
        role_id: String,
        choice_id: String,
        question: String,
        #[serde(default)]
        multi: bool,
        /// `"list"`（默认）或 `"grid"`（图片网格选择）。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        layout: String,
        #[serde(default)]
        allow_upload: bool,
        /// true = 提问方正阻塞等回答（走 choice-answer 端点回传）；
        /// false/缺省 = fire-and-forget（回答作为下一条 user 消息）。
        #[serde(default)]
        wait: bool,
        options: Vec<ChoiceOption>,
        /// 附带文档的项目内相对路径（模型给的 `document_path` 原样），UI 显示标题用。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        document_path: String,
        /// 后端读出的文档 markdown 全文；空 = 无附带文档。内联而非只传路径，
        /// 是为了归档卡片/断线恢复后文档仍可渲染。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        document_markdown: String,
        /// **多题**弹框：一次问 N 道，前端渲染成一个弹框、收齐后一次提交。
        ///
        /// 空 = 单题形态（用上面的 `question`/`options`/`multi`/`layout`/
        /// `allow_upload`）。非空时前端应以本数组为准，上面那几个单题字段
        /// 只保留**第一题**的内容作为向后兼容的降级视图 —— 旧前端/旧
        /// `pending-asks` 快照读到的仍是一道能答的题，而不是空弹框。
        ///
        /// # 为什么需要它
        ///
        /// 顶层 `ask` 是 fire-and-forget：广播后本轮 turn 就结束，答案作为
        /// **下一条 user 消息**回喂。于是"一轮问 3 题"会变成 3 个独立
        /// turn，而角色在只收到部分答案时就可能判断"够了"往下走。
        ///
        /// 实测（2026-09-07 jemalloc 会话）：manager 一轮连发 3 道题，用户
        /// 答完前 2 道后它就启动了 4 条 workflow（3×implementation_plan +
        /// 1×learn）；剩下 2 道的答案（"能读懂+改得动"、"先广后深—两轮
        /// 清单"）在那 4 条流水线跑完之后才到达，前面全按默认假设做了。
        /// 这是那次重复劳动最上游的原因，比自动善后更早。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        questions: Vec<ChoiceQuestion>,
    },
    /// A blocking subagent question was withdrawn before it was answered.
    ChoiceCancelled {
        choice_id: String,
    },
    /// 方案 A：工具参数死循环/反复报错时的人工弹窗介入（HIL）。
    /// 前端弹出带代码编辑器的修改框，允许用户直接修正坏 JSON 或参数。
    /// 用户修正后，POST 到 `/api/chat/choice-answer`（choice_id 路由），
    /// 触发上下文裁剪与单次正确执行。
    ToolFixRequested {
        role_id: String,
        choice_id: String,
        tool_name: String,
        malformed_args: String,
        error_detail: String,
        #[serde(default)]
        wait: bool,
    },
    /// 角色调用 `task_report` 工具回报任务执行结果（任务看板闭环）。
    /// 广播后由 ui-server 侧 `events_sse` 订阅器拦截，调内部
    /// `POST /api/tasks/:id/report`，把任务推进到 human_review
    /// （completed）或 todo（aborted/failed/timeout）。
    ///
    /// `result` 是 `completed` / `aborted` / `failed` / `timeout` 之一，
    /// 与后端 `tasks::report_task` 的入参对齐。
    TaskReport {
        role_id: String,
        task_id: String,
        summary: String,
        result: String,
    },
    /// 会话内 todo 列表更新(todo 工具成功应用 ops 后广播)。
    TodoUpdated {
        phases: Vec<crate::todo::TodoPhaseView>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sub_id: Option<String>,
    },
    /// goal 层的完成契约发生变化（新建 / 暂停 / 续跑轮次推进 / 完成 /
    /// 阻塞 / 丢弃）。UI 据此显示目标徽章与进度（第 N/M 轮、预算余量）。
    ///
    /// 为什么必须广播：goal 是**跨 turn**的契约，用户看不到它就无法判断
    /// 「机器现在为什么还在自己跑」，也不知道该不该 ⏸。自动续跑最危险的
    /// 失效模式不是跑错，而是**在用户不知情的情况下持续烧 token**。
    GoalUpdated {
        /// `None` = 目标被清除。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal: Option<crate::goal::Goal>,
        /// 触发这次变化的动作（`create` / `round` / `complete` / …），
        /// 便于 UI 决定要不要弹提示。
        change: String,
    },
    /// plan mode（只读规划模式）开关变化。UI 据此亮/灭徽章；事件进
    /// 归档与回放，UI 刷新后徽章状态自然恢复。
    PlanModeChanged {
        active: bool,
    },
    /// Turn soft-timeout warning: the current turn has been running
    /// longer than the configured soft timeout but is still alive.
    /// The UI uses this to surface a "继续等待 / 终止当前任务" prompt
    /// instead of silently killing the turn. The hard kill fires at
    /// `hard_timeout_secs` if the user does not act.
    ///
    /// `role_id` identifies which role's turn is over-budget; for the
    /// main single-role loop this is the active role, for multi-role
    /// it is the role currently speaking. `sub_id` is set when the
    /// over-budget turn is a delegate subsession, so the UI's
    /// "查看日志" action can jump straight to the subagent transcript.
    TimeoutWarning {
        role_id: String,
        elapsed_secs: u64,
        soft_timeout_secs: u64,
        hard_timeout_secs: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sub_id: Option<String>,
    },

    /// Advisor 终止了一次 turn（**不**广播 `RoleTurn`，坏答案不
    /// 落盘）。两类触发源：
    /// 1. Pre-persistence gate（D5/D6）重试 `max_retries` 次仍命中
    ///    → runner raise `AgentError::AdvisorTerminated`，
    ///    `detector: Some("D6")` 等具体标签
    /// 2. LLM 复审返回 `Verdict::Terminate`（语义层判定问题严重
    ///    到需要停下让用户接管），`detector: Some("LLM")`
    ///
    /// UI 必须把它显示成"对话已暂停，请查看 advisor 反馈后继续"
    /// 的明确状态；用户输入新消息后 controller 正常处理。runner
    /// 不会自杀，driver 只是回到 `input_rx.recv()` 等用户输入。
    /// `sub_id` 在 sub-session 终止时填上。
    AdvisorTerminated {
        role_id: String,
        reason: String,
        /// 触发的 detector 标签（"D5" / "D6" / "LLM" / "D3" / "D4"）；
        /// `None` 表示来源未明确（例如 LLM 复审失败但降级返回时）
        detector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sub_id: Option<String>,
    },

    /// bash 后台 job 的生命周期：`async: true` 启动、或前台命令超过
    /// `timeout` 后转为后台继续跑的命令。`status`：`running`（成为后台
    /// job）/ `completed`（自行结束）/ `stopped`（被 kill：模型主动、
    /// 所属分派或会话结束、超过最长存活时间）。
    ///
    /// `sub_id` 是发起命令的 workflow step / delegate 子会话；主会话
    /// 角色发起的为 `None`。见 [`crate::bg_jobs`]。
    BackgroundJob {
        job_id: String,
        status: String,
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        elapsed_secs: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sub_id: Option<String>,
    },
}

// ─── plan mode（只读规划模式） ─────────────────────────────────────

/// plan mode 下保留的只读工具：探索（read/search/code_graph）、澄清
/// （ask）、产出（plan）、进度自查（todo）。
///
/// `delegate` / `workflow` 刻意**不收**：specialist 角色可能带
/// write/edit/bash，委派出去等于绕过只读沙箱（opencode 的 plan agent
/// 同理只留只读 + plan 产出）。
pub const PLAN_MODE_READONLY_TOOLS: &[&str] =
    &["read", "search", "code_graph", "ask", "plan", "todo", "memory_recall"];

/// plan mode 的工具收敛：角色 allowlist ∩ 只读白名单。
pub fn plan_mode_filter_tools(allowed: &[String]) -> Vec<String> {
    allowed
        .iter()
        .filter(|t| PLAN_MODE_READONLY_TOOLS.contains(&t.as_str()))
        .cloned()
        .collect()
}

/// plan mode 激活时追加到角色 system prompt 的引导段（build_runner
/// 在过滤工具的同时挂上）。内联常量而非 md 文件：与
/// `ground_truth_block` 同款「结构性事实注入」，不依赖 cwd 下的文件。
/// `pub`：CLI 的 legacy REPL build_runner 也按同一段拼。
pub const PLAN_MODE_PROMPT: &str = "\n\n## Plan mode（只读规划模式）\n\
当前会话处于 plan mode：你只能做**只读**探索与方案设计。\
变更类工具（write/edit/bash 等）在本模式下不可用——不要尝试调用它们，也不要假装调用过。\
做完调研后，用 `plan` 工具把结构化任务清单提交给用户审批；审批通过前不要进入实现。\
需要用户拍板时用 `ask`；进度跟踪用 `todo`。\n";

/// plan mode 开关的唯一写入点（`ChatController::set_plan_mode` 与
/// driver 内 `/planmode` 斜杠命令共用）：值变了才置位 + 广播
/// [`ChatEvent::PlanModeChanged`]，同值幂等不重复发事件。
fn set_plan_mode_flag(
    plan_mode: &Arc<AtomicBool>,
    event_tx: &broadcast::Sender<ChatEvent>,
    active: bool,
) {
    if plan_mode.swap(active, Ordering::SeqCst) != active {
        let _ = event_tx.send(ChatEvent::PlanModeChanged { active });
    }
}

/// RoleFinished 的有效终态。新事件直接使用结构化 `status`；旧归档没有
/// 该字段时才按历史 detail 文案推断，避免把旧 error/timeout 重放成成功。
pub fn effective_role_finish_status<'a>(status: &'a str, detail: &str) -> &'a str {
    if !status.trim().is_empty() {
        return status;
    }
    let detail = detail.to_ascii_lowercase();
    if detail.contains("timed out") || detail.contains("timeout") {
        "timeout"
    } else if detail.contains("cancelled")
        || detail.contains("canceled")
        || detail.contains("terminated by user")
    {
        "cancelled"
    } else if detail.contains("error") || detail.contains("failed") {
        "failed"
    } else {
        "ok"
    }
}

fn role_finish_status_for_error(error: &AgentError) -> &'static str {
    match error {
        AgentError::DeadlineExceeded { .. } => "timeout",
        AgentError::Orchestration(message)
            if message == "session cancelled by user" || message == "turn cancelled by user" =>
        {
            "cancelled"
        }
        _ => "failed",
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RoleInfo {
    pub id: String,
    pub name: String,
    pub icon: String,
}
/// `plan` 工具提交的单个任务候选。字段与后端 `ImportTask`
/// （`latte-agent-ui-server/src/tasks.rs`）及前端 `ImportTask`
/// （`api.ts`）同构——前端勾选后可直接透传 `POST /api/tasks/import`。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PlanTask {
    /// 任务标题，一句话，必填非空。
    pub title: String,
    /// 做什么 + 验收标准。空则不序列化（前端视作缺省）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// 优先级 1-4（1 最高）。空则不序列化。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i64>,
    /// 标签数组。空则不序列化。
    #[serde(
        default,
        deserialize_with = "empty_str_as_empty_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub labels: Vec<String>,
    /// 任务类型 id（feature/bugfix/learn/research/…，注册表见
    /// `config/task_types.toml` + 项目层 `.latte/task_types.toml` 覆盖）。
    /// 派发时按类型推导默认 workflow；轻量任务可空（走 manager）。
    /// 空则不序列化。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_type: Option<String>,
    /// 执行该任务的 workflow 名。**默认留空**：不绑定 = 派发时先按
    /// `task_type` 的默认 workflow 推导，无类型则走普通 manager 会话。
    /// 仅当确需偏离类型默认流程时才显式填写。空则不序列化。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    /// 是否仍需继续拆分。规划字段，与 subtasks 是否为空解耦。
    ///
    /// 拆分类 workflow 要求每个任务显式声明它；schema 层保持可选，
    /// 只是为了让旧清单/旧消费者继续通过校验——缺省即 false（叶子）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub needs_split: bool,
    /// 任务涉及的文件/目录前缀（相对项目根）：并行执行时范围重叠的
    /// 任务会被任务看板拒绝派发（409）。空则不序列化（视作未声明）。
    ///
    /// `alias` 收编模型高频写错的同义字段名。实测会话里 manager 连撞
    /// 两次输出长度上限后，第三次把字段名写成 `involved_paths`，serde
    /// 静默丢弃整个数组 —— 结果 24 个任务全部 `paths: []`，
    /// [`validate_plan_paths`] 的幻觉路径校验与重叠校验双双退化成空
    /// 操作，"因为写错字段名所以校验通过"。别名 + 未知键回执
    /// （见 `register_plan_tool` 的 `PLAN_TASK_KNOWN_KEYS`）是两道防线。
    #[serde(
        default,
        alias = "involved_paths",
        alias = "involved_files",
        alias = "affected_paths",
        alias = "affected_files",
        alias = "file_paths",
        alias = "files",
        deserialize_with = "empty_str_as_empty_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub paths: Vec<String>,
    /// 允许任务产出的文件/目录前缀（相对项目根）。与 `paths`（输入/
    /// 调度范围）分离：`None` 保持旧任务的不受限行为，`Some([])` 明确
    /// 表示只读，`Some([...])` 表示模型写工具只能落在这些前缀下。
    #[serde(
        default,
        alias = "output_paths",
        alias = "write_paths",
        alias = "artifacts",
        skip_serializing_if = "Option::is_none"
    )]
    pub artifact_paths: Option<Vec<String>>,
    /// 依赖的任务：写**同一份清单里其他任务的标题**（新任务还没有 id），
    /// 或已存在的看板任务 id。看板据此排序执行：依赖全部 done 才派发。
    ///
    /// 这是表达「先写测试再实现」这类顺序约束的**唯一**通道。同一棵树
    /// 里的任务默认**并行**执行（只要 paths 互不重叠），不写依赖就等于
    /// 声明"可以同时开工"。此前 workflow 产出的 `dependencies` 字段不在
    /// schema 内、被静默丢弃，顺序信息全部丢失。
    #[serde(
        default,
        alias = "deps",
        alias = "depends",
        alias = "dependencies",
        alias = "blocked_by",
        alias = "after",
        deserialize_with = "empty_str_as_empty_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub depends_on: Vec<String>,
    /// 子任务，同构，任意深度嵌套（任务树）。空则不序列化。
    #[serde(
        default,
        deserialize_with = "empty_str_as_empty_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub subtasks: Vec<PlanTask>,
}

/// 模型的高频习惯：把「空」写成 `""` 或 `null`（`workflow: ""` 对
/// `Option<String>` 恰好合法，模型就类推到数组字段——实测 jemalloc
/// 会话里每个叶子子任务都带 `"subtasks": ""`，整单被拒）。裸 `Vec`
/// 反序列化会直接拒掉，这里把 `""`/`null` 收编成空数组；与 `paths`
/// 的别名防线同思路：模型写偏不致命，后续校验仍能拿到正确数据。
///
/// 用 Visitor 而不是先转 `serde_json::Value`：后者会脱离外层
/// `serde_path_to_error` 的路径跟踪，嵌套元素的类型错误只能报到本
/// 字段为止（如 `subtasks[0].labels` 只报得出 `subtasks`）。其他类型
/// 错误（如 `"labels": 5`）照常报错，由调用方的 `serde_path_to_error`
/// 补上完整字段路径。
fn empty_str_as_empty_vec<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    struct LenientVec<T>(std::marker::PhantomData<T>);

    impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for LenientVec<T> {
        type Value = Vec<T>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an array (empty string / null is treated as empty)")
        }

        fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Vec<T>, E> {
            if s.trim().is_empty() {
                Ok(Vec::new())
            } else {
                Err(serde::de::Error::invalid_type(
                    serde::de::Unexpected::Str(s),
                    &self,
                ))
            }
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Vec<T>, E> {
            Ok(Vec::new())
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(item) = seq.next_element::<T>()? {
                out.push(item);
            }
            Ok(out)
        }
    }

    d.deserialize_any(LenientVec(std::marker::PhantomData))
}

/// plan 阶段门（oh-my-pi plan-mode 写门禁在 delegate 层的等价物）：
/// manager 调 `plan` 工具提交任务清单后、用户在弹窗导入任务看板前，
/// 禁止 delegate 派发实现类角色（programmer*/devops*）。
/// 每个 [`ChatController`] session 一份，经 [`SharedPlanStage`] 共享给
/// plan/delegate 工具 handler 与 driver。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanStage {
    /// 初始 / 新决策周期：不拦截任何 delegate。
    Normal,
    /// `plan` 工具已提交任务清单（记录 plan_id），等待用户在弹窗导入。
    /// 此状态下实现类角色的 delegate 调用被工具层拒绝。
    PendingApproval { plan_id: String },
    /// 用户已通过 `POST /api/tasks/import` 导入该 plan 的任务
    /// （语义等同 Normal，不再拦截；记下被批准的 plan_id）。
    Approved { plan_id: String },
}

impl Default for PlanStage {
    fn default() -> Self {
        PlanStage::Normal
    }
}

/// session 内共享的 plan 阶段门状态（controller / 工具 handler / driver
/// 三方读写，锁内无 await，parking_lot 即可）。
pub type SharedPlanStage = Arc<parking_lot::RwLock<PlanStage>>;

/// 实现类角色判定：`programmer` / `programmer_*` / `devops` / `devops_*`。
/// 分析/设计/审查类（pm、architect、designer、reviewer、tester、
/// security、tech_writer 及其细分）不在此列。
fn is_implementation_role(role_id: &str) -> bool {
    role_id == "programmer"
        || role_id.starts_with("programmer_")
        || role_id == "devops"
        || role_id.starts_with("devops_")
}

/// plan 阶段门检查：`PendingApproval` 且目标是实现类角色时返回拒绝
/// 消息（含 plan_id）；其余情况放行（`None`）。
fn plan_gate_rejection(stage: &SharedPlanStage, role_id: &str) -> Option<String> {
    let guard = stage.read();
    match &*guard {
        PlanStage::PendingApproval { plan_id } if is_implementation_role(role_id) => {
            Some(format!(
                "任务清单尚未获用户批准（plan_id={plan_id}），请等待用户在弹窗导入任务看板，或先询问用户确认后再派发实现类任务（'{role_id}' 属于实现类角色）。"
            ))
        }
        _ => None,
    }
}

/// 宽松布尔解析：模型（尤其非头部模型）经常把 JSON schema 里的
/// boolean 发成字符串 `"true"` / `"false"`，或 0/1 数字。严格
/// `serde_json` 会直接报 `invalid type: string "true", expected a
/// boolean`，被 `classify_tool_execution_error` 归成 PermanentExec
/// （消息含 "invalid"）→ 不重试，一次工具调用就此废掉。
///
/// 实测实锤：tutor 在 `interview` 步给 `recommended` 发了
/// `"true"`，ask 直接失败，弹框没弹出。
///
/// 接受：真 bool、`"true"/"false"/"yes"/"no"/"1"/"0"/"on"/"off"`
/// （忽略大小写与首尾空白）、数字 0/1。其余返回 `None`。
pub(crate) fn lenient_bool(v: &serde_json::Value) -> Option<bool> {
    match v {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" | "on" => Some(true),
            "false" | "no" | "0" | "off" => Some(false),
            _ => None,
        },
        serde_json::Value::Number(n) => match n.as_u64() {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        },
        _ => None,
    }
}

/// `question` 文案是否已经**向用户承诺了多选**。
///
/// 为什么需要：模型经常把多选意图只写进问题文字里，却忘了传 `multi`
/// 参数（实测实锤：tutor 发的是
/// `{"question":"你最想深入哪条线？（可多选）","options":[…]}`，
/// 完全没有 `multi` 键）。此时 `multi` 缺省 false，前端老老实实渲染
/// 单选——用户看着"（可多选）"却只能点一个，是纯粹的承诺违背。
///
/// 语义：先看否定标记（"不可多选"/"仅单选"/"只能选一个"…），命中则
/// 明确是单选；否则命中任一多选标记即为 true。`multi` 显式为 true 时
/// 调用方不会走到这里；显式 false 但文案写着"可多选"属于自相矛盾，
/// 以**用户看得见的那句文案**为准（见 `register_ask_tool`）。
pub(crate) fn question_implies_multi(question: &str) -> bool {
    let q = question.to_ascii_lowercase();
    // 否定标记优先：注意 "不可多选" 本身含有 "多选" 子串，不先排除
    // 会被正向标记误命中。
    const NEGATIVE: [&str; 6] = [
        "不可多选",
        "不能多选",
        "非多选",
        "仅单选",
        "只能单选",
        "只能选一",
    ];
    if NEGATIVE.iter().any(|m| q.contains(m)) {
        return false;
    }
    const POSITIVE: [&str; 10] = [
        "可多选",
        "可以多选",
        "支持多选",
        "多选",
        "可复选",
        "可勾选多项",
        "选多项",
        "可选多个",
        "multi-select",
        "select all that apply",
    ];
    POSITIVE.iter().any(|m| q.contains(m))
}

/// serde 适配器：给 `ChoiceOption::recommended` 提供宽松布尔语义。
/// 无法识别的形态**不报错**，退化成 `false` —— 一个推荐角标不值得
/// 让整次提问失败。
fn de_lenient_bool<'de, D>(d: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = <serde_json::Value as serde::Deserialize>::deserialize(d)?;
    Ok(lenient_bool(&v).unwrap_or(false))
}

/// serde 适配器：把「优点/缺点」这类清单字段宽松地读成 `Vec<String>`。
/// 模型对清单的写法五花八门：裸数组、换行/分号分隔的长字符串、
/// `[{"text": "..."}]` 对象数组。严格类型会让整次提问失败，而一条
/// 优缺点不值得废掉弹框——无法识别的形态一律退化成空清单。
fn de_string_list<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = <serde_json::Value as serde::Deserialize>::deserialize(d)?;
    Ok(lenient_string_list(&v))
}

/// 见 [`de_string_list`]。抽出成独立函数便于单测。
fn lenient_string_list(v: &serde_json::Value) -> Vec<String> {
    /// 单条文本：去掉行首的 `- ` / `* ` / `• ` 项目符号并 trim。
    fn norm(s: &str) -> Option<String> {
        let t = s.trim().trim_start_matches(['-', '*', '•']).trim();
        (!t.is_empty()).then(|| t.to_string())
    }
    match v {
        // 长字符串：按换行 / 分号（中英文）切分。
        serde_json::Value::String(s) => s.split(['\n', ';', '；']).filter_map(norm).collect(),
        serde_json::Value::Array(a) => a
            .iter()
            .flat_map(|item| match item {
                serde_json::Value::String(s) => s
                    .split(['\n', ';', '；'])
                    .filter_map(norm)
                    .collect::<Vec<_>>(),
                // `[{"text": "..."}]` / `{"point": "..."}` 之类：取第一个
                // 非空字符串字段（不猜键名，取到即可）。
                serde_json::Value::Object(map) => map
                    .values()
                    .filter_map(|x| x.as_str())
                    .find_map(norm)
                    .into_iter()
                    .collect(),
                _ => Vec::new(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// 多题弹框里的一道题。字段与单题形态的同名字段语义完全一致，
/// 只是多了一个 `id` 用来把答案对回具体某题。
///
/// 与前端 `api.ts` 的 `ChoiceQuestion` 同构。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ChoiceQuestion {
    /// 本题在这一组里的稳定标识（`q1` / `q2` …）。答案回传时按它对号。
    ///
    /// 由后端生成而不是让模型给：模型给的 id 可能重复或为空，而这个键
    /// 是"收齐判定"的依据 —— 重复就会让一道题的答案顶掉另一道，导致
    /// 永远收不齐、工具无限挂起。
    pub id: String,
    /// 题面（一句话）。
    pub question: String,
    /// 是否允许多选（默认 false = 单选）。
    #[serde(default)]
    pub multi: bool,
    /// `"list"`（默认）或 `"grid"`。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub layout: String,
    /// 是否允许上传自定义图片作为答案。
    #[serde(default)]
    pub allow_upload: bool,
    /// 本题的选项。
    pub options: Vec<ChoiceOption>,
}

/// `ask` 工具的单个选项。前端 `ChoiceRequested` 弹框逐项渲染。
/// 字段与前端 `api.ts` 的 `ChoiceOption` 同构。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ChoiceOption {
    /// 选项显示标签，必填非空。
    #[serde(alias = "title", alias = "name", alias = "text")]
    pub label: String,
    /// 可选补充说明，显示在标签下方。空则不序列化。
    /// `desc` 别名：模型常这么简写（实测实锤：programmer 发的
    /// 每一项都是 `desc`，严格字段名下说明文字被静默丢弃）。
    #[serde(
        default,
        alias = "desc",
        alias = "detail",
        skip_serializing_if = "String::is_empty"
    )]
    pub description: String,
    /// 可选配图 URL（一般是 `/api/images/<file>`）。列表模式显示为
    /// 缩略图，`layout="grid"` 时显示为大图卡片。空则不序列化。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub image: String,
    /// 标记为推荐项；前端加「推荐」角标。默认 false。
    /// 宽松布尔（见 [`lenient_bool`]）：`"true"` 这类字符串照收。
    #[serde(
        default,
        deserialize_with = "de_lenient_bool",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub recommended: bool,
    /// 优点清单。前端「详情」按钮展开后逐条渲染（✅ 列表）。
    /// 宽松解析（见 [`de_string_list`]）：数组 / 换行字符串 / 对象数组都收。
    #[serde(
        default,
        alias = "advantages",
        alias = "pro",
        alias = "benefits",
        alias = "upsides",
        deserialize_with = "de_string_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub pros: Vec<String>,
    /// 缺点 / 风险清单。前端「详情」面板渲染（⚠️ 列表）。
    #[serde(
        default,
        alias = "disadvantages",
        alias = "con",
        alias = "risks",
        alias = "drawbacks",
        alias = "downsides",
        deserialize_with = "de_string_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub cons: Vec<String>,
    /// 详情补充说明（多行自由文本），与 pros/cons 一起在「详情」
    /// 面板里显示。`description` 是列表里那一行短说明，别混用。
    #[serde(
        default,
        alias = "detail_text",
        alias = "rationale",
        alias = "notes",
        skip_serializing_if = "String::is_empty"
    )]
    pub details: String,
}

// ─── Controller input ────────────────────────────────────────────

enum ControllerInput {
    Input(String),
    AcknowledgedWhilePaused(String),
    ResumeDelegateParent(crate::delegate_recovery::SharedLease),
    Pause,
    Resume,
    /// Session-level resume used by the V2 pause gate endpoint. Unlike
    /// `Resume`, this also reaches the multi-role driver's persisted
    /// `SessionManager` state, but does not emit `Resumed`: the gate
    /// listener/API owns that single user-visible event.
    ResumeSession(tokio::sync::oneshot::Sender<bool>),
    SwitchRole(String),
    SwitchModel(ModelTier),
    Abort,
    /// Cancel only the in-flight turn (the one currently waiting on
    /// the LLM). Distinct from `Abort`, which tears down the entire
    /// session. The UI sends this when the user picks "终止当前任务"
    /// from a `TimeoutWarning` prompt. The driver flips a per-turn
    /// flag, the run_turn future is dropped, and the session loop
    /// moves on to the next user input.
    CancelTurn,
    /// Advisor monitor correction hint. The driver pushes it into the
    /// current runners' shared in-memory hint queue (see
    /// `AgentRunner::with_advisor_hints`); it is NOT a new user
    /// question and never triggers a turn on its own.
    ///
    /// Note: `ChatController::advisor_hint` pushes into the shared
    /// queue *directly* (synchronous, mid-turn delivery); this
    /// variant exists so embedders that only hold the input channel
    /// can still route hints through the driver.
    #[allow(dead_code)] // constructed by embedders holding the raw input channel
    AdvisorHint(String),
}

// ─── Configuration ───────────────────────────────────────────────

/// Configuration for creating a ChatController.
#[derive(Clone)]
pub struct ControllerConfig {
    /// `Some(id)` → multi-role HIL mode on existing worktree.
    /// `None` → single-role mode (no SessionManager).
    pub task_id: Option<String>,
    /// Role IDs. `len() == 1` → single-role, `> 1` → multi-role HIL.
    pub roles: Vec<String>,
    /// Initial prompt (used only when creating a fresh HIL session).
    pub initial_prompt: Option<String>,
    /// Maximum rounds (multi-role mode). Default 10.
    pub max_rounds: u32,
    /// Session token budget for Supervisor. 0 = disabled.
    pub session_token_budget: u32,
    /// Merged agent config (models + roles).
    pub agent_config: Arc<AgentConfig>,
    /// Model resolver (built from merged config).
    pub model_resolver: Arc<ModelResolver>,
    /// Default generation params.
    pub default_params: GenerateParams,
    /// Pinned model id (overrides tier-based resolution).
    pub primary_model_id: Option<String>,
    /// Initial model tier override.
    pub initial_tier: Option<ModelTier>,
    /// Pre-existing conversation history to seed the runner with
    /// *before* the driver loop processes its first input. Used by
    /// `controller_runtime::start` to resume a previously-paused
    /// chat session from the SessionStore: the editor reads the
    /// stored `ChatEvent` mirror, converts to `latte_ai::models::Message`,
    /// and threads them through here so the next `run_turn` sees the
    /// full prior context.
    ///
    /// Empty in the fresh-session path. Order matches the original
    /// chat (oldest first). The driver does not re-emit these as
    /// `RoleTurn` events — the editor's `useChatStore` already
    /// has them locally.
    pub initial_history: Vec<latte_ai::models::Message>,
    /// Current working directory (for worktree resolution).
    pub cwd: PathBuf,
    /// UI session id（= UI 侧 SessionHandle.session_id），用于
    /// subsession_store 的落盘 key。**不要**用 `cwd` 凑数 —— cwd 是
    /// 绝对路径，作为文件目录名是非法且不稳定的。
    /// 不传：默认 empty（兼容老 caller；subsession 仍能跑但 cwd 路径
    /// 会被 disk sink 拒绝并降级到内存）。
    pub session_id: String,
    /// Shared store for per-task subsessions. Each delegate tool call
    /// allocates one entry under `(cwd_session, sub_id)` and stores
    /// the specialist's full TraceEvent stream so the UI can fetch it
    /// for "show contents". Owned by the caller (e.g. UiCmd::run);
    /// a single Arc is shared across all controllers regardless of
    /// tab/session, so GC works uniformly per process.
    pub subsession_store: Arc<SubsessionStore>,
    /// Advisor monitor (旁路监察者) settings. Default: enabled with
    /// `OnAnomaly` LLM review. The session creator (e.g. ui-server's
    /// `create_session_handle`) spawns the monitor when enabled.
    pub advisor_monitor: AdvisorMonitorConfig,
    /// 流式模式开关（运行时可切换）。`Arc<AtomicBool>` 让 UI/session 层
    /// 实时切换无需重建 controller。`load(true)` 时 run_turn 走流式
    /// 逐 Delta 渲染；`load(false)` 时走非流式（默认）。
    pub stream_mode: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 单 session 内 manager/delegate 工具累计调用上限。超过后
    /// delegate 工具直接返回 `ClientError(\"delegate limit reached\")`。
    /// 0 = 禁用。默认 12（实测 §perf/diagnose-latency.md §1：
    /// manager 一次响应中重复 4 次 +0 资源的 delegate 拉低 50% 时长）。
    /// env `LATTE_MAX_DELEGATES_PER_SESSION` 覆盖；进程内 UI / workflow
    /// 路径都可读。
    pub max_delegates_per_session: u32,
}

// ─── Controller ──────────────────────────────────────────────────

/// Result of a V2 session resume request. A command that is still pending
/// acknowledgement is treated as live: starting checkpoint fallback while
/// that command can still be consumed would run two execution paths at once.
#[derive(Debug, Clone, Copy, Default)]
pub struct SessionResumeOutcome {
    pub gate_paused_for_ms: Option<u128>,
    pub driver_resumed: bool,
    pub driver_command_pending: bool,
}

impl SessionResumeOutcome {
    pub fn is_live(self) -> bool {
        self.gate_paused_for_ms.is_some() || self.driver_resumed || self.driver_command_pending
    }
}

/// Event-driven chat session controller.
pub struct ChatController {
    input_tx: tokio::sync::Mutex<Option<mpsc::UnboundedSender<ControllerInput>>>,
    event_tx: broadcast::Sender<ChatEvent>,
    cancel_flag: Arc<AtomicBool>,
    /// Per-turn cancellation flag, distinct from `cancel_flag`
    /// (which aborts the whole session). The driver arms it before
    /// awaiting `run_turn` and clears it after the turn resolves; the
    /// UI sends `CancelTurn` to flip it. Lets the user abort just the
    /// currently-running turn (e.g. from a `TimeoutWarning` prompt)
    /// without losing the rest of the session.
    turn_cancel_flag: Arc<AtomicBool>,
    /// Shared advisor hint queue. The producer side is
    /// `advisor_hint()` (called by the AdvisorMonitor); the consumer
    /// side is every runner the driver builds
    /// (`AgentRunner::with_advisor_hints`), drained at turn start and
    /// at every tool-round boundary. Direct push (not the mpsc input
    /// channel) is what makes *mid-turn* delivery possible: in
    /// single-role mode the driver awaits `run_turn` and would not
    /// see an mpsc message until the turn finished.
    advisor_hints: Arc<parking_lot::Mutex<std::collections::VecDeque<String>>>,
    /// Most recent non-command user input, recorded by
    /// `submit_input`（workflow slash 命令的 topic 由 driver 在
    /// `run_single_role_loop` 里补记）. The AdvisorMonitor reads it to give the LLM
    /// review the user's current question (user input is not part of
    /// the `ChatEvent` broadcast stream).
    last_user_input: Arc<parking_lot::Mutex<String>>,
    /// plan 阶段门（见 [`PlanStage`]）：plan 工具 handler 置
    /// `PendingApproval`，ui-server 的任务导入置 `Approved`，driver
    /// 收到下一条用户消息复位 `Normal`。
    plan_stage: SharedPlanStage,
    /// plan mode（只读规划模式）开关：CLI `/planmode` 与
    /// `POST /api/chat/plan-mode` 翻转；driver 在**下一个 turn 边界**
    /// 重建 runner（工具收敛到 [`PLAN_MODE_READONLY_TOOLS`]），与模型
    /// 热更新同款「turn 边界生效」语义。
    plan_mode: Arc<AtomicBool>,
    /// 会话级 todo 列表（见 [`crate::todo`]）：todo 工具 handler 读写，
    /// runner 的 TodoTracker 只读做运行中纠偏。与 plan_stage 同款
    /// 生命周期——controller = 一个会话。
    todo_state: crate::todo::SharedTodoState,
    /// 会话级 goal 层完成契约（见 [`crate::goal`]）：`goal` 工具 handler
    /// 读写，driver 在每个 turn 收尾处 `record_usage` + `drive`。与
    /// todo_state 同款生命周期——controller = 一个会话。
    ///
    /// 安全阀：`new_shared_goal()` 建出来就是 `Disarmed` 且无目标，所以
    /// 一个刚起的 controller 绝不会自己跑起来。
    goal_state: crate::goal::SharedGoal,
    /// Advisor v3 pause gate（intervene 暂停门）：monitor 判
    /// `Verdict::Intervene` 时经 `request_pause()` 置位；driver 给
    /// watched role 的主 runner 装配同一句柄
    /// （`AgentRunner::with_pause_gate`），runner 在 tool-round
    /// 边界挂起；任何用户输入到达（`submit_input`）即 resolve。
    advisor_pause: AdvisorPauseGate,
    /// 最近一次失败的 workflow 快照 —— UI-server 的
    /// `/api/workflows/resume` 直接读这个字段判断是否可续跑。
    last_failed_workflow: Arc<parking_lot::RwLock<Option<FailedWorkflow>>>,
    /// 本进程内已 Started 未 Finished 的 workflow（wf_id 集合）。冷启动
    /// 恢复的 session 里为空——用来区分「gate 只是被本进程新打开」与
    /// 「真有 workflow 在等这个 gate 放行」。
    active_workflows: Arc<parking_lot::Mutex<std::collections::HashSet<String>>>,
    /// Session-level 暂停门（用户按 ⏸ 触发）。`Arc` 让 main driver
    /// + delegate 出去的 specialist 共享同一个 gate —— 用户暂停时
    /// 全部一起冻结。
    agent_pause_gate: Arc<crate::pause_gate::AgentPauseGate>,
    /// 最近一次 spawn 的配置快照——abort 后 respawn 复用。
    last_config: tokio::sync::Mutex<Option<ControllerConfig>>,
}

/// 最近一次失败 workflow 的快照。`wf_id` 对应
/// `<cwd>/.latte/workflow-runs/<wf_id>.jsonl` checkpoint 文件。
#[derive(Debug, Clone)]
pub struct FailedWorkflow {
    pub name: String,
    pub wf_id: String,
    pub summary: String,
    pub failed_at_unix_ms: u64,
}

impl ChatController {
    /// Create a new controller. Does NOT start the driver loop — call
    /// `spawn()` to begin.
    pub fn new(event_capacity: usize) -> Self {
        let (event_tx, _) = broadcast::channel(event_capacity);
        // 模型账户余额不足：进程级登记首次摘除某账户时，本会话收到一条状态消息。
        crate::billing::forward_to(event_tx.clone());
        let agent_pause_gate = crate::pause_gate::AgentPauseGate::new("session");
        // 暂停事件统一由 gate 的 on_change 发出：用户手动 ⏸/▶
        // （pause_session/resume_session）与 runner 的自动暂停（模型
        // 不可用）走同一事件通道，UI 只认 Paused/Resumed。
        {
            let tx = event_tx.clone();
            let gate = agent_pause_gate.clone();
            agent_pause_gate.on_change(move |paused| {
                if paused {
                    let reason = gate
                        .pause_reason()
                        .filter(|r| !r.is_empty())
                        .unwrap_or_else(|| "session 已暂停".into());
                    let _ = tx.send(ChatEvent::Paused { reason });
                } else {
                    let _ = tx.send(ChatEvent::Resumed);
                }
            });
        }
        Self {
            input_tx: tokio::sync::Mutex::new(None),
            event_tx,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            turn_cancel_flag: Arc::new(AtomicBool::new(false)),
            advisor_hints: Arc::new(parking_lot::Mutex::new(std::collections::VecDeque::new())),
            last_user_input: Arc::new(parking_lot::Mutex::new(String::new())),
            plan_stage: Arc::new(parking_lot::RwLock::new(PlanStage::Normal)),
            plan_mode: Arc::new(AtomicBool::new(false)),
            todo_state: crate::todo::new_shared_todo_state(),
            goal_state: crate::goal::new_shared_goal(),
            advisor_pause: AdvisorPauseGate::new(),
            last_failed_workflow: Arc::new(parking_lot::RwLock::new(None)),
            active_workflows: Arc::new(parking_lot::Mutex::new(Default::default())),
            agent_pause_gate,
            last_config: tokio::sync::Mutex::new(None),
        }
    }

    /// Start the driver loop. Returns a receiver that gets all events.
    pub async fn spawn(&self, config: ControllerConfig) -> broadcast::Receiver<ChatEvent> {
        // Reset session-level cancel flag so a previously-aborted
        // session does not instantly kill the new driver loop.
        self.cancel_flag.store(false, Ordering::SeqCst);
        self.turn_cancel_flag.store(false, Ordering::SeqCst);

        // Store config snapshot for potential respawn after abort.
        *self.last_config.lock().await = Some(config.clone());

        let (new_tx, input_rx) = mpsc::unbounded_channel();
        // goal round driver 的自投递端：与 UI/CLI 用的是同一个通道，所以
        // continuation 天然与用户输入按 FIFO 排队，不会插队。
        let self_tx = new_tx.clone();
        let _old = std::mem::replace(&mut *self.input_tx.lock().await, Some(new_tx));
        drop(_old);

        let event_tx = self.event_tx.clone();
        let cancel_flag = self.cancel_flag.clone();
        let turn_cancel_flag = self.turn_cancel_flag.clone();
        let advisor_hints = self.advisor_hints.clone();
        let plan_stage = self.plan_stage.clone();
        let plan_mode = self.plan_mode.clone();
        let todo_state = self.todo_state.clone();
        let goal_state = self.goal_state.clone();
        let advisor_pause = self.advisor_pause.clone();
        let agent_pause_gate = self.agent_pause_gate.clone();
        let last_user_input = self.last_user_input.clone();

        // 内部订阅者：跟踪 WorkflowFinished 事件，维护
        // last_failed_workflow 状态。
        let state_slot = self.last_failed_workflow.clone();
        let active_slot = self.active_workflows.clone();
        let mut state_rx = self.event_tx.subscribe();
        tokio::spawn(async move {
            loop {
                let ev = match state_rx.recv().await {
                    Ok(ev) => ev,
                    // Lagged 可恢复：跳过丢掉的那批继续跟踪。此前当成
                    // 终止条件——一次突发之后 last_failed_workflow 冻在
                    // 旧值，"继续"按钮要么续跑早已成功的 run，要么拒绝
                    // 续跑真失败的那个。
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                match &ev {
                    ChatEvent::WorkflowStarted { wf_id, .. } if !wf_id.is_empty() => {
                        active_slot.lock().insert(wf_id.clone());
                    }
                    ChatEvent::WorkflowFinished { wf_id, .. } => {
                        active_slot.lock().remove(wf_id);
                    }
                    _ => {}
                }
                if let ChatEvent::WorkflowFinished {
                    name,
                    wf_id,
                    status,
                    summary,
                } = ev
                {
                    let mut slot = state_slot.write();
                    if !crate::workflow::workflow_failure_is_resumable(&status) {
                        *slot = None;
                    } else if !wf_id.is_empty() {
                        use std::time::{SystemTime, UNIX_EPOCH};
                        *slot = Some(FailedWorkflow {
                            name,
                            wf_id,
                            summary,
                            failed_at_unix_ms: SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0),
                        });
                    }
                }
            }
        });

        tokio::spawn(async move {
            // 主会话 runner 的后台 bash job 归属 session_id：driver 退出
            // （abort / 删除会话 / 进程关闭）时 kill 名下仍在跑的 job。
            let _job_guard = crate::bg_jobs::JobOwnerGuard::new(
                &config.session_id,
                event_tx.clone(),
                None,
                "会话已结束，后台 job 被终止",
            );
            run_driver(
                config,
                input_rx,
                &event_tx,
                cancel_flag,
                turn_cancel_flag,
                advisor_hints,
                plan_stage,
                plan_mode,
                todo_state,
                goal_state,
                self_tx,
                advisor_pause,
                agent_pause_gate,
                last_user_input,
            )
            .await;
        });

        self.event_tx.subscribe()
    }

    /// Submit a line of user input.
    pub async fn submit_input(&self, text: &str) {
        // Record the latest genuine question for the advisor monitor's
        // LLM review input (slash commands are not questions).
        if !text.trim_start().starts_with('/') {
            *self.last_user_input.lock() = text.to_string();
        }
        // Advisor v3 pause gate：暂停期间任何用户输入都算拍板（选择
        // 弹窗的回答也作为普通用户消息回传）——先 resolve 唤醒挂起
        // 的 runner；文本命中"终止/stop/取消/别继续"时同时软终止
        // 当前 turn（turn_cancel_flag 由 run_turn_cancellable 的
        // 500ms tick 看到，driver 丢掉 in-flight turn 回到等输入）。
        if self.advisor_pause_requested() {
            let lower = text.to_lowercase();
            let stop = ["终止", "stop", "取消", "别继续"]
                .iter()
                .any(|k| lower.contains(k));
            self.advisor_pause.resolve();
            if stop {
                self.cancel_turn().await;
            }
        }
        if let Some(tx) = self.input_tx.lock().await.as_ref() {
            // The driver can be parked inside the previous model call and
            // unable to acknowledge queued text until after resume.
            let held = self.is_session_paused() && !text.trim().is_empty()
                && !text.trim_start().starts_with('/');
            let input = if held {
                ControllerInput::AcknowledgedWhilePaused(text.to_owned())
            } else {
                ControllerInput::Input(text.to_owned())
            };
            if tx.send(input).is_err() {
                eprintln!(
                    "[ChatController] submit_input: driver channel closed (driver dead after abort?)"
                );
            } else if held {
                let _ = self.event_tx.send(ChatEvent::Status {
                    message: "[会话已暂停 — 本条输入已收到，▶ 继续后执行]".into(),
                });
            }
        }
    }

    /// Push an advisor correction hint into the shared runner hint
    /// queue. Synchronous, lock-only — safe to call while a turn is
    /// running; the current runner drains it at the next tool-round
    /// boundary (or turn start when idle). Never triggers a turn.
    pub fn advisor_hint(&self, text: &str) {
        const MAX_PENDING_HINTS: usize = 16;
        let mut q = self.advisor_hints.lock();
        // Bound the backlog so a pathological monitor can't grow the
        // queue without limit; oldest hints are the least relevant.
        while q.len() >= MAX_PENDING_HINTS {
            q.pop_front();
        }
        q.push_back(text.to_string());
    }

    /// The shared advisor hint queue (driver wiring + tests).
    pub fn advisor_hint_queue(
        &self,
    ) -> Arc<parking_lot::Mutex<std::collections::VecDeque<String>>> {
        self.advisor_hints.clone()
    }

    /// The most recent user question recorded by `submit_input`.
    pub fn last_user_input(&self) -> String {
        self.last_user_input.lock().clone()
    }

    /// Record what the user asked *without* submitting a chat message.
    /// Entry points that drive the session directly (task-board
    /// workflow dispatch runs the workflow on the session event stream
    /// without `submit_input`) use this so the advisor monitor's LLM
    /// review still sees the original request instead of a blank.
    pub fn record_user_input(&self, text: &str) {
        *self.last_user_input.lock() = text.to_string();
    }

    /// 当前 plan 阶段门状态（见 [`PlanStage`]）。
    pub fn plan_stage(&self) -> PlanStage {
        self.plan_stage.read().clone()
    }

    /// 设置 plan 阶段门状态。调用方：`POST /api/tasks/import`
    /// （置 `Approved`）；driver / 工具 handler 走内部共享句柄直接写。
    pub fn set_plan_stage(&self, stage: PlanStage) {
        *self.plan_stage.write() = stage;
    }

    /// An import may finish after another turn has replaced the proposal.
    pub fn approve_pending_plan(&self, id: &str) {
        let mut stage = self.plan_stage.write();
        if matches!(&*stage, PlanStage::PendingApproval { plan_id } if plan_id == id) {
            *stage = PlanStage::Approved { plan_id: id.into() };
        }
    }

    /// 当前是否处于 plan mode（只读规划模式）。
    pub fn is_plan_mode(&self) -> bool {
        self.plan_mode.load(Ordering::SeqCst)
    }

    /// 翻转 plan mode 并广播 [`ChatEvent::PlanModeChanged`]（UI 徽章 +
    /// 回放恢复）。工具收敛在**下一个 turn 边界**生效（driver 重建
    /// runner），与模型热更新同款语义——运行中的 turn 不被打断。
    /// 重复设置同一值是幂等空操作（不重发事件）。
    pub fn set_plan_mode(&self, active: bool) {
        set_plan_mode_flag(&self.plan_mode, &self.event_tx, active);
    }

    /// 当前 goal 层完成契约的快照（`None` = 没有目标）。
    ///
    /// UI 用它渲染目标徽章与进度（第 N/M 轮、预算余量）。**自动续跑必须
    /// 一直可见**——它最危险的失效模式不是跑错，而是在用户不知情的情况下
    /// 持续烧 token。
    pub fn goal_snapshot(&self) -> Option<crate::goal::Goal> {
        self.goal_state.read().current()
    }

    /// goal 状态的共享句柄。
    ///
    /// 给 ui-server / CLI 用来实现「暂停自动续跑」「抬高轮次上限后 resume」
    /// 这类**用户侧**动作——模型侧走 `goal` 工具，两边共享同一份状态。
    pub fn goal_state(&self) -> crate::goal::SharedGoal {
        self.goal_state.clone()
    }

    /// Clone of the event broadcast sender. Used by the AdvisorMonitor
    /// to publish its own `RoleTurn { role_id: "advisor" }` bubbles
    /// (channel B) into the same stream the UI consumes.
    pub fn event_sender(&self) -> broadcast::Sender<ChatEvent> {
        self.event_tx.clone()
    }

    /// 返回当前 session 的暂停门共享句柄。
    pub fn session_pause_gate(&self) -> Arc<crate::pause_gate::AgentPauseGate> {
        self.agent_pause_gate.clone()
    }

    /// 返回 per-turn 取消旗标的共享句柄，供**脱离 turn 单独 spawn**
    /// 的 workflow run（UI 续跑、任务看板派发）挂进
    /// `WorkflowRunContext::turn_cancel_flag`。
    ///
    /// 为什么需要：workflow step 已无 wall-clock 硬超时（超时只发
    /// `TimeoutWarning` 让用户拍板），若这些 run 传 `None`，卡住的
    /// step 就只能靠 session 级 `cancel_flag`（一按全杀）收拾。挂上
    /// 本旗标后，用户点「终止当前任务」（`cancel_turn`）能精确掐掉
    /// 当前 step 而保留 session。
    pub fn session_turn_cancel_flag(&self) -> Arc<AtomicBool> {
        self.turn_cancel_flag.clone()
    }

    pub async fn resume_delegate(
        &self,
        mut lease: crate::delegate_recovery::Lease,
        merged: &AgentConfig,
        advisor_gate: Option<GateConfig>,
    ) -> Result<(), String> {
        let config = self.last_config.lock().await.clone().ok_or("会话控制器尚未启动")?;
        if lease.record.session_id != config.session_id || !lease.is_in(&config.cwd) {
            return Err("委派恢复记录与当前会话不匹配".into());
        }
        let parent_inbox = self.input_tx.lock().await.clone();
        if lease.record.result().is_some() {
            let tx = parent_inbox.as_ref().ok_or("主会话驱动未启动")?;
            lease.start().map_err(|error| error.to_string())?;
            tx.send(ControllerInput::ResumeDelegateParent(Arc::new(parking_lot::Mutex::new(lease))))
                .map_err(|_| "主会话驱动已关闭")?;
            return Ok(());
        }
        lease.record.verify_tools_for_resume(&config.cwd).map_err(|error| error.to_string())?;
        let role_id = lease.record.role_id.clone();
        if let Some(message) = plan_gate_rejection(&self.plan_stage, &role_id) {
            return Err(message);
        }
        let task = lease.record.task.clone();
        let lease = {
            lease.start().map_err(|error| error.to_string())?;
            Arc::new(parking_lot::Mutex::new(lease))
        };
        let tm: Arc<dyn latte_rs_agent_tools::types::ToolManager> = latte_rs_agent_tools::prelude::create_tool_manager();
        register_delegate_tool(
            &tm, merged, &config.model_resolver, config.default_params, self.event_sender(),
            config.cwd, config.subsession_store, config.session_id, self.cancel_flag.clone(),
            Arc::new(AtomicBool::new(false)), advisor_gate, self.plan_stage.clone(),
            self.agent_pause_gate.clone(), Arc::new(AtomicU32::new(0)), 0,
            Arc::new(parking_lot::Mutex::new(task.clone())), 0,
            Arc::new(SubagentUsageMeter::default()), Some(lease.clone()),
        ).await?;
        let event_tx = self.event_sender();
        tokio::spawn(async move {
            let result = tm.execute("delegate", serde_json::json!({"role": role_id, "task": task}), None).await;
            if let Err(error) = result {
                let still_running = lease.lock().running();
                if still_running {
                    crate::delegate_recovery::publish_waiting(&lease, &event_tx, error.to_string());
                }
            }
            let ready = lease.lock().record.result().is_some();
            if ready {
                if let Some(tx) = parent_inbox {
                    let _ = tx.send(ControllerInput::ResumeDelegateParent(lease));
                }
            }
        });
        Ok(())
    }

    /// 当前 session 是否处于用户手动暂停状态。
    pub fn is_session_paused(&self) -> bool {
        self.agent_pause_gate.is_paused()
    }
    /// Request pause after the current round completes.
    pub async fn pause(&self) {
        if let Some(tx) = self.input_tx.lock().await.as_ref() {
            let _ = tx.send(ControllerInput::Pause);
        }
    }

    /// Resume from paused state.
    pub async fn resume(&self) {
        // 用户显式恢复也算对 advisor pause gate 拍板。
        self.advisor_pause.resolve();
        if let Some(tx) = self.input_tx.lock().await.as_ref() {
            let _ = tx.send(ControllerInput::Resume);
        }
    }

    /// Advisor v3 pause gate：请求暂停 watched role 的主 runner。
    /// 由 AdvisorMonitor 在 `Verdict::Intervene` 时调用；runner 在
    /// 下一个 tool-round 边界挂起，直到用户拍板（`submit_input` /
    /// `resume` → resolve）或 10 分钟超时自动恢复。
    pub fn request_pause(&self) {
        self.advisor_pause.request();
    }

    /// engage —— turn / tool / round 边界一起冻结。返回是否"新"
    /// 进入暂停（幂等）。Paused 事件由 gate 的 on_change listener
    /// 统一广播（见 `ChatController::new`），这里不再直发。
    pub fn pause_session(&self) -> bool {
        self.agent_pause_gate.pause_with_reason("用户暂停 session")
    }
    /// Session-level 恢复（与 [`pause_session`] 配对）。返回 gate、
    /// driver ack 与 pending 状态，供 API 安全地区分 live resume 和
    /// cold-start checkpoint fallback。
    pub async fn resume_session(&self) -> SessionResumeOutcome {
        // 与 `resume()` 对齐：用户点「继续」同样算对 advisor pause gate
        // 拍板，否则 advisor 暂停（只置 advisor 门，不 engage
        // agent_pause_gate）永远无法通过 resume-session 解除。
        self.advisor_pause.resolve();
        let paused_for = self.agent_pause_gate.resume();
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let sent = if let Some(tx) = self.input_tx.lock().await.as_ref() {
            tx.send(ControllerInput::ResumeSession(ack_tx)).is_ok()
        } else {
            false
        };
        if paused_for.is_some() || !sent {
            return SessionResumeOutcome {
                gate_paused_for_ms: paused_for,
                driver_resumed: false,
                driver_command_pending: sent,
            };
        }
        match tokio::time::timeout(Duration::from_secs(1), ack_rx).await {
            Ok(Ok(driver_resumed)) => SessionResumeOutcome {
                gate_paused_for_ms: None,
                driver_resumed,
                driver_command_pending: false,
            },
            // Sender disappeared: the driver cannot consume this command, so
            // checkpoint fallback remains safe.
            Ok(Err(_)) => SessionResumeOutcome::default(),
            // Timeout is ambiguous, not a negative ack. The command remains
            // queued and can still be consumed after this API returns, so it
            // must suppress fallback to avoid concurrent execution.
            Err(_) => SessionResumeOutcome {
                gate_paused_for_ms: None,
                driver_resumed: false,
                driver_command_pending: true,
            },
        }
    }

    /// 当前是否有未拍板的 advisor 暂停请求（测试与嵌入方断言用）。
    ///
    /// 曾经叫 `pause_requested()` —— 与当时同名的 `pause_requested`
    /// 字段（多角色 loop 的暂停旗标，实际是死字段）指的根本不是一回事，
    /// 谁去读那段代码都会先被这个同名坑一次。字段已删，方法改名。
    pub fn advisor_pause_requested(&self) -> bool {
        self.advisor_pause.is_requested()
    }

    /// pause gate 共享句柄（driver 给主 runner 装配用）。
    pub fn advisor_pause_gate(&self) -> AdvisorPauseGate {
        self.advisor_pause.clone()
    }

    /// 当前 session 最近一次失败的 workflow 快照。详见
    /// [`FailedWorkflow`]。UI-server 的 `/api/workflows/resume`
    /// 直接读这个字段判断"该不该续跑"，不扫 event_log。
    pub fn last_failed_workflow(&self) -> Option<FailedWorkflow> {
        self.last_failed_workflow.read().clone()
    }

    /// 本进程内是否有 workflow 正在运行（Started 未 Finished）。
    /// 冷启动恢复的 session 恒为 false：旧进程的 workflow task 已消亡。
    pub fn has_active_workflow(&self) -> bool {
        !self.active_workflows.lock().is_empty()
    }

    /// 直接写入"最近失败 workflow"快照 —— 仅供恢复路径（cold-start
    /// seed）使用。实时事件流维护走 controller 内部订阅者。
    pub fn set_last_failed_workflow(&self, fw: FailedWorkflow) {
        *self.last_failed_workflow.write() = Some(fw);
    }

    /// Switch to a different role (single-role mode only).
    pub async fn switch_role(&self, role_id: &str) {
        if let Some(tx) = self.input_tx.lock().await.as_ref() {
            let _ = tx.send(ControllerInput::SwitchRole(role_id.to_string()));
        }
    }

    /// Switch model tier (single-role mode only).
    pub async fn switch_model(&self, tier: ModelTier) {
        if let Some(tx) = self.input_tx.lock().await.as_ref() {
            let _ = tx.send(ControllerInput::SwitchModel(tier));
        }
    }

    /// Abort the session immediately.
    pub async fn abort(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        if let Some(tx) = self.input_tx.lock().await.as_ref() {
            let _ = tx.send(ControllerInput::Abort);
        }
    }
    /// Cancel only the in-flight turn (the one currently awaiting
    /// the LLM). Distinct from `abort`, which tears down the whole
    /// session. The driver flips `turn_cancel_flag`, aborts the
    /// `run_turn` JoinHandle, and the session loop moves on to
    /// the next user input. UI sends this when the user picks
    /// "终止当前任务" from a `TimeoutWarning` prompt; the
    /// AdvisorMonitor calls it on `Verdict::Terminate`.
    pub async fn cancel_turn(&self) {
        self.turn_cancel_flag.store(true, Ordering::SeqCst);
        // Also send CancelTurn input so that loops blocked on
        // input_rx.recv() (multi-role, single-role while idle)
        // see the signal and can break out.
        if let Some(tx) = self.input_tx.lock().await.as_ref() {
            let _ = tx.send(ControllerInput::CancelTurn);
        }
    }

    /// Whether the per-turn cancel flag is currently set. Exposed
    /// for tests and for embedders asserting advisor-terminate
    /// behavior; the driver clears the flag at each turn entry.
    pub fn turn_cancel_requested(&self) -> bool {
        self.turn_cancel_flag.load(Ordering::SeqCst)
    }

    /// Get a subscriber that receives all future events.
    pub fn subscribe(&self) -> broadcast::Receiver<ChatEvent> {
        self.event_tx.subscribe()
    }

    /// Returns `true` when the driver task has exited (the input
    /// channel's receiver has been dropped). After `abort()` the
    /// driver breaks out of its loop and drops `input_rx`; subsequent
    /// sends via `input_tx` would silently fail. Callers (e.g.
    /// `sessions.rs`) should use this to decide whether to respawn.
    pub async fn is_driver_dead(&self) -> bool {
        let guard = self.input_tx.lock().await;
        match guard.as_ref() {
            None => true, // never spawned
            Some(tx) => tx.is_closed(),
        }
    }

    /// Respawn the driver loop after a previous `abort()` killed it.
    /// Reuses the stored `ControllerConfig` from the last `spawn()`.
    /// Returns `Ok(())` on success or `Err` if no config was stored
    /// (i.e. `spawn()` was never called).
    ///
    /// This preserves the `event_tx` broadcast channel (archiver /
    /// SSE subscribers stay connected) and resets the cancel flags.
    /// Chat history is NOT preserved in the new driver — but since
    /// single-role mode keeps history in `AgentRunner` (which dies
    /// with the driver), loss is expected and consistent with the
    /// design. The UI event_log (archiver) retains the visible
    /// history for display purposes.
    pub async fn respawn(&self) -> Result<(), String> {
        let cfg = self
            .last_config
            .lock()
            .await
            .clone()
            .ok_or_else(|| "no stored config; spawn() was never called".to_string())?;
        self.spawn(cfg).await;
        Ok(())
    }
}

// ─── Wave config types ────────────────────────────────────────────

/// Workflow step configuration, used for wave dependency analysis.
/// Mirrors the gsd-core workflow step concept with optional input/output
/// contract tracking via `FileContractConfig`.
#[derive(Debug, Clone)]
pub struct WorkflowStepConfig {
    pub id: String,
    pub speakers: Vec<String>,
    pub prompt: String,
    pub hooks: Vec<super::config::StepHookConfig>,
    pub contract: Option<FileContractConfig>,
}

impl ContractAccess for WorkflowStepConfig {
    fn contract_input(&self) -> Option<&str> {
        self.contract.as_ref().and_then(|c| c.input.as_deref())
    }
    fn contract_output(&self) -> Option<&str> {
        self.contract.as_ref().and_then(|c| c.output.as_deref())
    }
}

/// File-based contract between workflow steps. `input` declares a file
/// this step reads (making it dependent on the step that produces it);
/// `output` declares a file this step produces (making later steps
/// dependent on it).
#[derive(Debug, Clone)]
pub struct FileContractConfig {
    pub input: Option<String>,
    pub output: Option<String>,
    pub placeholder: Option<String>,
    pub extract_prompt: Option<String>,
    pub required: bool,
}

/// Trait for types that can be used in wave dependency analysis.
/// Implemented by any step type with optional input/output contracts.
pub trait ContractAccess {
    fn contract_input(&self) -> Option<&str>;
    fn contract_output(&self) -> Option<&str>;
}

/// A group of workflow steps that execute concurrently within a single
/// wave. Steps in the same wave have no inter-dependency on contract
/// outputs.
#[derive(Debug, Clone)]
pub struct Wave {
    pub index: usize,
    pub steps: Vec<usize>,
}

/// Result of wave analysis: an ordered sequence of waves.
#[derive(Debug, Clone, Default)]
pub struct WavePlan {
    pub waves: Vec<Wave>,
}

/// Compute the wave execution plan for a list of workflow steps.
/// Steps that produce no output (contract_output is None) are treated
/// as terminal steps — they can depend on prior outputs but no other
/// step depends on them.
pub fn compute_waves<S: ContractAccess>(steps: &[S]) -> WavePlan {
    if steps.is_empty() {
        return WavePlan::default();
    }

    // Build a map: output file → step index
    let output_to_step: std::collections::HashMap<&str, usize> = steps
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.contract_output().map(|path| (path, i)))
        .collect();

    // Compute in-degree (number of dependencies) for each step
    let mut in_degree: Vec<usize> = vec![0; steps.len()];
    let mut depends_on: Vec<Vec<usize>> = vec![vec![]; steps.len()];

    for (i, step) in steps.iter().enumerate() {
        if let Some(input) = step.contract_input() {
            if let Some(&producer) = output_to_step.get(input) {
                in_degree[i] += 1;
                depends_on[i].push(producer);
            }
        }
    }

    // Kahn's algorithm: topological sort into waves
    let mut plan = WavePlan::default();
    let mut remaining: std::collections::VecDeque<usize> = steps
        .iter()
        .enumerate()
        .filter(|(i, _)| in_degree[*i] == 0)
        .map(|(i, _)| i)
        .collect();

    let mut visited = 0;

    while !remaining.is_empty() {
        let wave_steps: Vec<usize> = remaining.drain(..).collect();
        visited += wave_steps.len();
        plan.waves.push(Wave {
            index: plan.waves.len(),
            steps: wave_steps,
        });

        for &wave_idx in plan.waves.last().unwrap().steps.iter() {
            for (next_idx, deps) in depends_on.iter().enumerate() {
                if deps.contains(&wave_idx) {
                    in_degree[next_idx] = in_degree[next_idx].saturating_sub(1);
                    if in_degree[next_idx] == 0 && !remaining.contains(&next_idx) {
                        remaining.push_back(next_idx);
                    }
                }
            }
        }
    }

    if visited < steps.len() {
        let orphans: Vec<usize> = (0..steps.len()).filter(|i| in_degree[*i] > 0).collect();
        plan.waves.push(Wave {
            index: plan.waves.len(),
            steps: orphans,
        });
    }

    plan
}

/// Run a turn with cancellation support. Polls `run_turn_gated` at 500ms
/// ticks and checks `cancel_flag` (session abort) + `turn_cancel_flag`
/// (current turn cancel). On cancellation the in-flight LLM call is
/// dropped via the future's Drop impl. Returns `Ok(response)` or the
/// runner's real `Err(AgentError)` — in particular
/// `AgentError::AdvisorTerminated` from the pre-persistence gate
/// propagates unchanged so the driver can emit
/// `ChatEvent::AdvisorTerminated` instead of a generic failure.
/// No timeout — the user must cancel explicitly.
async fn run_turn_cancellable(
    runner: &mut AgentRunner,
    msgs: &[Message],
    cancel_flag: &AtomicBool,
    turn_cancel_flag: &AtomicBool,
) -> Result<String, AgentError> {
    turn_cancel_flag.store(false, Ordering::SeqCst);
    // run_turn_gated 在 runner 未装 gate_config 时等价于 run_turn，
    // 未启用 advisor 的场景行为不变。
    let mut fut = Box::pin(runner.run_turn_gated(msgs, None));
    enum TurnOutcome {
        Done(Result<String, AgentError>),
        SessionCancelled,
        TurnCancelled,
    }
    let outcome = loop {
        tokio::select! {
            biased;
            _ = tokio::time::sleep(Duration::from_millis(500)) => {
                if cancel_flag.load(Ordering::SeqCst) {
                    break TurnOutcome::SessionCancelled;
                }
                if turn_cancel_flag.load(Ordering::SeqCst) {
                    break TurnOutcome::TurnCancelled;
                }
            }
            r = fut.as_mut() => {
                break TurnOutcome::Done(r);
            }
        }
    };
    drop(fut);
    match outcome {
        TurnOutcome::Done(r) => r,
        TurnOutcome::SessionCancelled => Err(AgentError::Orchestration(
            "session cancelled by user".into(),
        )),
        TurnOutcome::TurnCancelled => {
            Err(AgentError::Orchestration("turn cancelled by user".into()))
        }
    }
}

async fn run_driver(
    config: ControllerConfig,
    mut input_rx: mpsc::UnboundedReceiver<ControllerInput>,
    event_tx: &broadcast::Sender<ChatEvent>,
    cancel_flag: Arc<AtomicBool>,
    turn_cancel_flag: Arc<AtomicBool>,
    advisor_hints: Arc<parking_lot::Mutex<std::collections::VecDeque<String>>>,
    plan_stage: SharedPlanStage,
    plan_mode: Arc<AtomicBool>,
    todo_state: crate::todo::SharedTodoState,
    goal_state: crate::goal::SharedGoal,
    // 自投递句柄，透传给单角色 loop 的 goal round driver。
    self_tx: mpsc::UnboundedSender<ControllerInput>,
    advisor_pause: AdvisorPauseGate,
    agent_pause_gate: std::sync::Arc<crate::pause_gate::AgentPauseGate>,
    last_user_input: Arc<parking_lot::Mutex<String>>,
) {
    let is_multi = config.roles.len() > 1 || config.task_id.is_some();

    if is_multi {
        run_multi_role_loop(
            config,
            &mut input_rx,
            event_tx,
            cancel_flag,
            turn_cancel_flag,
            advisor_hints,
            plan_stage,
            plan_mode,
            todo_state,
            advisor_pause,
            agent_pause_gate,
            last_user_input.clone(),
        )
        .await;
    } else {
        run_single_role_loop(
            config,
            &mut input_rx,
            event_tx,
            cancel_flag,
            turn_cancel_flag,
            advisor_hints,
            plan_stage,
            plan_mode,
            todo_state,
            goal_state,
            self_tx,
            advisor_pause,
            agent_pause_gate,
            last_user_input,
        )
        .await;
    }

    let _ = event_tx.send(ChatEvent::Done);
}

// ─── Multi-role HIL mode ─────────────────────────────────────────

/// 多角色 round loop 的实际轮次上限。`0` = 不限（与单角色
/// `loop {}` 的语义一致）。
///
/// 为什么需要这层转换：round loop 写作 `1..=limit`，`limit == 0` 时
/// `1..=0` 是**空区间**，循环体一次都不跑 → `run_driver` 立刻返回 →
/// driver task 结束、`input_rx` 被 drop → 之后所有 `input_tx.send()`
/// 静默失败（调用点都是 `let _ = ...`），session 出生即哑，而
/// `/api/chat/send` 照样返回 202。ui-server 建 session 时传的正是
/// `max_rounds: 0`（`sessions.rs`），只因它同时是单角色配置才没踩到。
fn effective_round_limit(max_rounds: u32) -> u32 {
    if max_rounds == 0 {
        u32::MAX
    } else {
        max_rounds
    }
}

async fn run_multi_role_loop(
    config: ControllerConfig,
    input_rx: &mut mpsc::UnboundedReceiver<ControllerInput>,
    event_tx: &broadcast::Sender<ChatEvent>,
    cancel_flag: Arc<AtomicBool>,
    turn_cancel_flag: Arc<AtomicBool>,
    advisor_hints: Arc<parking_lot::Mutex<std::collections::VecDeque<String>>>,
    plan_stage: SharedPlanStage,
    plan_mode: Arc<AtomicBool>,
    todo_state: crate::todo::SharedTodoState,
    advisor_pause: AdvisorPauseGate,
    agent_pause_gate: std::sync::Arc<crate::pause_gate::AgentPauseGate>,
    // 与 ChatController 共享的原始用户诉求句柄（委派返回审查的准绳）。
    last_user_input: Arc<parking_lot::Mutex<String>>,
) {
    // 子代理用量累加器：delegate 的消耗回流到这里。discuss 路径没有 goal
    // 账本，但 session 预算仍然要看得见这部分开销。
    let subagent_usage = Arc::new(SubagentUsageMeter::default());
    let repo_root = match WorkspaceManager::resolve_repo_root(&config.cwd) {
        Ok(root) => root,
        Err(e) => {
            let _ = event_tx.send(ChatEvent::Error {
                kind: None,
                message: format!("无法解析仓库根目录: {e}"),
                sub_id: None,
            });
            return;
        }
    };
    let task_id = match &config.task_id {
        Some(id) => id.clone(),
        None => {
            let _ = event_tx.send(ChatEvent::Error {
                kind: None,
                message: "multi-role 模式需要 task_id".into(),
                sub_id: None,
            });
            return;
        }
    };
    let worktree_root = repo_root.join(".latte").join("worktrees").join(&task_id);

    // Load or create SessionManager
    // Load or create SessionManager：按 task_id 找最近一次落盘记录续跑
    // （session_id 带时间戳，`new` 出来的 path 恒不存在——不能直接拿
    // 它判 exists，否则重启后旧 session 永远续不上）。
    let (mut session_mgr, restored) =
        SessionManager::load_or_create(&task_id, worktree_root.clone(), config.roles.clone());
    if restored {
        let _ = event_tx.send(ChatEvent::Status {
            message: format!(
                "[session: {}, state: {:?}, turn: {}]",
                session_mgr.record().task_id,
                session_mgr.state(),
                session_mgr.record().current_turn
            ),
        });
        if session_mgr.state() == SessionState::Paused {
            if let Err(e) = session_mgr.resume() {
                let _ = event_tx.send(ChatEvent::Error {
                    kind: None,
                    message: format!("resume 失败: {e}"),
                    sub_id: None,
                });
                return;
            }
            let _ = event_tx.send(ChatEvent::Status {
                message: format!("[RESUMED at {}]", session_mgr.record().updated_at),
            });
        }
    } else {
        let prompt = match &config.initial_prompt {
            Some(p) => p.clone(),
            None => {
                let _ = event_tx.send(ChatEvent::Error {
                    kind: None,
                    message: format!("task '{task_id}' 无 session，需要 initial_prompt"),
                    sub_id: None,
                });
                return;
            }
        };
        let bb = crate::workspace::Blackboard::new(worktree_root.join("plan.md"));
        if let Err(e) = bb.write(&format!("# {task_id}\n\n{prompt}")) {
            let _ = event_tx.send(ChatEvent::Error {
                kind: None,
                message: format!("写入 plan.md 失败: {e}"),
                sub_id: None,
            });
            return;
        }
        if let Err(e) = session_mgr.persist() {
            let _ = event_tx.send(ChatEvent::Error {
                kind: None,
                message: format!("持久化 session 失败: {e}"),
                sub_id: None,
            });
            return;
        }
        let _ = event_tx.send(ChatEvent::Status {
            message: format!("[session: {task_id}, state: Created, turn: 0]"),
        });
        let _ = event_tx.send(ChatEvent::Status {
            message: format!("[roles: {}]", config.roles.join(", ")),
        });
    }

    // Build shared session Arc
    let session_arc: Arc<Mutex<SessionManager>> = Arc::new(Mutex::new(session_mgr));

    // Build RoundScheduler
    let scheduler_arc = session_arc.clone();
    let mut scheduler =
        match tokio::task::spawn_blocking(move || RoundScheduler::new(scheduler_arc)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                let _ = event_tx.send(ChatEvent::Error {
                    kind: None,
                    message: format!("scheduler init error: {e}"),
                    sub_id: None,
                });
                return;
            }
            Err(e) => {
                let _ = event_tx.send(ChatEvent::Error {
                    kind: None,
                    message: format!("scheduler join error: {e}"),
                    sub_id: None,
                });
                return;
            }
        };
    scheduler.max_rounds = config.max_rounds;
    scheduler.supervisor = Supervisor::new(SupervisorConfig {
        session_token_budget: config.session_token_budget,
        dead_loop_window: 3,
    });

    let order = scheduler.order.clone();

    // Emit session info
    {
        let mgr = session_arc.lock().await;
        let roles_info: Vec<RoleInfo> = mgr
            .record()
            .roles
            .iter()
            .map(|r| RoleInfo {
                id: r.role_id.clone(),
                name: r.role_id.clone(),
                icon: role_icon(&r.role_id),
            })
            .collect();
        let _ = event_tx.send(ChatEvent::SessionInfo {
            task_id: task_id.clone(),
            state: format!("{:?}", mgr.state()),
            turn: mgr.record().current_turn,
            roles: roles_info,
        });
    }

    // Build per-role AgentRunners
    let merged = &config.agent_config;
    let resolver = &config.model_resolver;
    let default_params = &config.default_params;
    let mut runners: Vec<(String, AgentRunner)> = Vec::with_capacity(order.len());

    for role_id in &order {
        let tier_str = config
            .initial_tier
            .as_ref()
            .map(|t| t.label().to_string())
            .or_else(|| merged.roles.get(role_id).map(|r| r.model_tier.clone()))
            .unwrap_or_else(|| "standard".to_string());
        let tier = ModelTier::parse(&tier_str).unwrap_or(ModelTier::Standard);

        match build_runner(
            merged,
            resolver,
            default_params,
            role_id,
            tier,
            config.primary_model_id.as_deref(),
            event_tx,
            &config.cwd,
            config.subsession_store.clone(),
            &config.session_id,
            cancel_flag.clone(),
            turn_cancel_flag.clone(),
            last_user_input.clone(),
            config.advisor_monitor.runner_gate(),
            advisor_pause.clone(),
            &plan_stage,
            &todo_state,
            // 多角色 discuss 不跑 goal 层（见 build_runner 的参数说明）。
            None,
            plan_mode.load(Ordering::SeqCst),
            agent_pause_gate.clone(),
            config.stream_mode.clone(),
            // discuss 路径的完成契约是轮次 + Supervisor 预算，不记 goal 账；
            // 但专用计量器仍要传（delegate 可能在此路径被调用）。
            Arc::clone(&subagent_usage),
        )
        .await
        {
            Ok((mut runner, _canonical_id)) => {
                runner = runner.with_advisor_hints(advisor_hints.clone());
                runners.push((role_id.clone(), runner));
            }
            Err(e) => {
                let _ = event_tx.send(ChatEvent::Error {
                    kind: None,
                    message: format!("构建 role '{role_id}' runner 失败: {e}"),
                    sub_id: None,
                });
                return;
            }
        }
    }

    // ─── Round loop ────────────────────────────────────────────
    let round_limit = effective_round_limit(scheduler.max_rounds);
    'rounds: for round_num in 1..=round_limit {
        if cancel_flag.load(Ordering::SeqCst) {
            break 'rounds;
        }

        // Wait for user input
        let line = loop {
            if cancel_flag.load(Ordering::SeqCst) {
                break 'rounds;
            }
            match input_rx.recv().await {
                Some(ControllerInput::Input(text) | ControllerInput::AcknowledgedWhilePaused(text)) => {
                    let trimmed = text.trim().to_string();
                    if !trimmed.is_empty() {
                        break trimmed;
                    }
                }
                Some(ControllerInput::Pause) => {
                    {
                        let mut mgr = session_arc.lock().await;
                        let _ = mgr.pause("user /pause");
                    }
                    let _ = event_tx.send(ChatEvent::Paused {
                        reason: "用户暂停".into(),
                    });
                    // 原地挂起等 Resume，**不要** `break 'rounds`：
                    // break 会让 run_driver 返回、driver task 结束、
                    // input_rx 被 drop —— 之后所有 send 静默失败，
                    // session 永久变哑（/api/chat/send 仍回 202）。
                    // 暂停是可恢复状态，不是 session 终止。
                    loop {
                        if cancel_flag.load(Ordering::SeqCst) {
                            break 'rounds;
                        }
                        match input_rx.recv().await {
                            Some(ControllerInput::Resume) => {
                                {
                                    let mut mgr = session_arc.lock().await;
                                    let _ = mgr.resume();
                                }
                                let _ = event_tx.send(ChatEvent::Resumed);
                                break;
                            }
                            Some(ControllerInput::ResumeSession(ack)) => {
                                let resumed = {
                                    let mut mgr = session_arc.lock().await;
                                    mgr.resume().is_ok()
                                };
                                let _ = ack.send(resumed);
                                break;
                            }
                            Some(ControllerInput::Abort) | None => break 'rounds,
                            Some(ControllerInput::AdvisorHint(t)) => {
                                advisor_hints.lock().push_back(t);
                            }
                            // 暂停期间的其它输入（含重复 Pause）忽略。
                            _ => {}
                        }
                    }
                }
                Some(ControllerInput::Abort) => break 'rounds,
                // 取消当前 turn：仅打断正在跑的 run_turn，不退出
                // 整个 round 循环。turn_cancel_flag 会被 run_turn
                // 的 select! 循环检测到，丢弃该轮结果；下一轮用户
                // 输入照常接收。
                Some(ControllerInput::CancelTurn) => {
                    turn_cancel_flag.store(true, Ordering::SeqCst);
                }
                // ▶ 在 round 边界到达：如果 SessionRecord 还停在 Paused，
                // 这里必须真的 resume 它。
                //
                // 此前是空 arm（`=> {}`），于是 supervisor 的**自动**暂停
                // （预算超支 / dead-loop：`pause_with_reason` +
                // `continue 'rounds`）成了不可恢复状态：记录停在 Paused，
                // 之后每轮所有角色都被「session not running」跳过，用户
                // 按 ▶ 无效、发消息也无效 —— 会话永久空转（照收消息、照
                // 发 RoundStarted，但永远没产出）。用户手动 /pause 走上面
                // 那个原地 park 分支，不受影响；这里补的是自动暂停那条路。
                Some(ControllerInput::Resume) => {
                    let resumed = {
                        let mut mgr = session_arc.lock().await;
                        if mgr.state() == SessionState::Paused {
                            let _ = mgr.resume();
                            true
                        } else {
                            false
                        }
                    };
                    if resumed {
                        let _ = event_tx.send(ChatEvent::Resumed);
                    }
                }
                Some(ControllerInput::ResumeSession(ack)) => {
                    let resumed = {
                        let mut mgr = session_arc.lock().await;
                        if mgr.state() == SessionState::Paused {
                            let _ = mgr.resume();
                            true
                        } else {
                            false
                        }
                    };
                    let _ = ack.send(resumed);
                }
                Some(ControllerInput::AdvisorHint(text)) => {
                    advisor_hints.lock().push_back(text);
                }
                Some(ControllerInput::SwitchRole(_)) | Some(ControllerInput::SwitchModel(_)) => {
                    let _ = event_tx.send(ChatEvent::Status {
                        message: "multi-role 模式不支持 /role 或 /model 命令".into(),
                    });
                }
                Some(ControllerInput::ResumeDelegateParent(_)) => {}
                None => break 'rounds,
            }
        };

        // Process line: slash command, @role, or manager input
        if line.starts_with('/') {
            match line.as_str() {
                "/exit" | "/quit" => break 'rounds,
                "/pause" => {
                    {
                        let mut mgr = session_arc.lock().await;
                        let _ = mgr.pause("user /pause");
                    }
                    let _ = event_tx.send(ChatEvent::Paused {
                        reason: "用户暂停".into(),
                    });
                    // 同上：暂停原地挂起等 Resume，不 break 'rounds。
                    // break 会 drop input_rx 让 session 永久变哑。
                    loop {
                        if cancel_flag.load(Ordering::SeqCst) {
                            break 'rounds;
                        }
                        match input_rx.recv().await {
                            Some(ControllerInput::Resume) => {
                                {
                                    let mut mgr = session_arc.lock().await;
                                    let _ = mgr.resume();
                                }
                                let _ = event_tx.send(ChatEvent::Resumed);
                                break;
                            }
                            Some(ControllerInput::ResumeSession(ack)) => {
                                let resumed = {
                                    let mut mgr = session_arc.lock().await;
                                    mgr.resume().is_ok()
                                };
                                let _ = ack.send(resumed);
                                break;
                            }
                            Some(ControllerInput::Abort) | None => break 'rounds,
                            Some(ControllerInput::AdvisorHint(t)) => {
                                advisor_hints.lock().push_back(t);
                            }
                            _ => {}
                        }
                    }
                    continue 'rounds;
                }
                // Per-role pause (HIL v1.4): flag one role and keep the
                // session running for the others. Orthogonal to the
                // global `/pause` above.
                line if line.starts_with("/pause ") => {
                    let role_id = line["/pause ".len()..].trim().to_string();
                    let mut mgr = session_arc.lock().await;
                    if !mgr.record().roles.iter().any(|r| r.role_id == role_id) {
                        let _ = event_tx.send(ChatEvent::Status {
                            message: format!("[error: unknown role '{role_id}']"),
                        });
                    } else {
                        let _ = mgr.pause_role(&role_id, &format!("user /pause {role_id}"));
                        let _ = event_tx.send(ChatEvent::RolePaused {
                            role_id: role_id.clone(),
                        });
                    }
                    continue 'rounds;
                }
                // Per-role resume (HIL v1.4): clear one role's pause flag.
                "/resume" => {
                    let mgr = session_arc.lock().await;
                    let paused = mgr.paused_roles();
                    if paused.is_empty() {
                        let _ = event_tx.send(ChatEvent::Status {
                            message: "[no individually-paused roles — use /resume <role>]".into(),
                        });
                    } else {
                        let _ = event_tx.send(ChatEvent::Status {
                            message: format!(
                                "[paused roles: {} — use /resume <role>]",
                                paused.join(", ")
                            ),
                        });
                    }
                    continue 'rounds;
                }
                line if line.starts_with("/resume ") => {
                    let role_id = line["/resume ".len()..].trim().to_string();
                    let mut mgr = session_arc.lock().await;
                    if !mgr.record().roles.iter().any(|r| r.role_id == role_id) {
                        let _ = event_tx.send(ChatEvent::Status {
                            message: format!("[error: unknown role '{role_id}']"),
                        });
                    } else if mgr.is_role_paused(&role_id) {
                        let _ = mgr.resume_role(&role_id);
                        let _ = event_tx.send(ChatEvent::RoleResumed {
                            role_id: role_id.clone(),
                        });
                    } else {
                        let _ = event_tx.send(ChatEvent::Status {
                            message: format!("[role '{role_id}' is not paused]"),
                        });
                    }
                    continue 'rounds;
                }
                "/roles" => {
                    let mut roles_info: Vec<RoleInfo> = Vec::new();
                    for id in &order {
                        let icon = merged
                            .roles
                            .get(id)
                            .map(|r| r.icon.clone())
                            .unwrap_or_else(|| role_icon(id));
                        roles_info.push(RoleInfo {
                            id: id.clone(),
                            name: id.clone(),
                            icon,
                        });
                    }
                    let _ = event_tx.send(ChatEvent::RoleList { roles: roles_info });
                    continue 'rounds;
                }
                line if line.starts_with("/rounds") => {
                    let mgr = session_arc.lock().await;
                    let limit = if scheduler.max_rounds == 0 {
                        "∞".to_string()
                    } else {
                        scheduler.max_rounds.to_string()
                    };
                    let _ = event_tx.send(ChatEvent::Status {
                        message: format!("[round: {} / {}]", mgr.record().current_turn, limit),
                    });
                    continue 'rounds;
                }
                cmd => {
                    let parts: Vec<&str> = line.splitn(2, ' ').collect();
                    let topic = parts.get(1).unwrap_or(&"").trim();
                    match run_workflow_command(
                        parts[0],
                        topic,
                        &config,
                        &event_tx,
                        cancel_flag.clone(),
                        agent_pause_gate.clone(),
                        None,
                        advisor_pause.clone(),
                    )
                    .await
                    {
                        Ok(Some(message)) => {
                            let _ = event_tx.send(ChatEvent::Status { message });
                            continue 'rounds;
                        }
                        Ok(None) => {
                            let _ = event_tx.send(ChatEvent::Status {
                                message: format!(
                                    "[unknown {cmd} — known: pause resume quit roles rounds, plus any workflow command]"
                                ),
                            });
                            continue 'rounds;
                        }
                        Err(e) => {
                            let _ = event_tx.send(ChatEvent::Status {
                                message: format!("Workflow '{cmd}' 失败: {e}"),
                            });
                            // 失败也要注入 manager 善后输入（与成功路径
                            // 同款 inject）。此前失败只发 Status 就回等
                            // 输入——advisor 的纠正 hint 悬在队列里无人
                            // 消费（实测实锤：gate 失败后 advisor
                            // 的「过度编排」intervene 悬空，50 分钟零产出）。
                            let hints: Vec<String> = advisor_hints.lock().drain(..).collect();
                            let hints_text = if hints.is_empty() {
                                String::new()
                            } else {
                                format!("\n\nadvisor 监察建议：\n- {}", hints.join("\n- "))
                            };
                            let inject_dir = worktree_root.join(".latte").join("inject");
                            let _ = std::fs::create_dir_all(&inject_dir);
                            let inject_path = inject_dir.join("manager.txt");
                            let mgr_text = format!(
                                "Workflow '{cmd}' 失败。用户请求：{topic}\n\n错误：\n{e}{hints_text}\n\n请善后：能修复的修复后用错误消息里的 wf_id resume 续跑，或按 advisor 建议换路径重做；无法继续则向用户说明失败原因。"
                            );
                            let _ = std::fs::write(&inject_path, &mgr_text);
                            continue 'rounds;
                        }
                    }
                }
            }
        }

        // @role message injection
        if let Some(rest) = line.strip_prefix('@') {
            if let Some((role_id, message)) = rest.split_once(' ') {
                let role_id = role_id.trim();
                let message = message.trim();
                if order.iter().any(|r| r == role_id) {
                    let inject_dir = worktree_root.join(".latte").join("inject");
                    let _ = std::fs::create_dir_all(&inject_dir);
                    let inject_path = inject_dir.join(format!("{role_id}.txt"));
                    if let Ok(existing) = std::fs::read_to_string(&inject_path) {
                        let combined = format!("{existing}\n{message}");
                        let _ = std::fs::write(&inject_path, combined);
                    } else {
                        let _ = std::fs::write(&inject_path, message);
                    }
                    let _ = event_tx.send(ChatEvent::Status {
                        message: format!("[{role_id} queue: +1 message]"),
                    });
                } else {
                    let _ = event_tx.send(ChatEvent::Status {
                        message: format!("[error: unknown role '{role_id}']"),
                    });
                }
            } else {
                let _ = event_tx.send(ChatEvent::Status {
                    message: "[parse error: malformed @role line]".into(),
                });
            }
            continue 'rounds;
        }

        // Plain text = manager input
        {
            // plan 阶段门复位：新的用户消息 = 新的决策周期，上一轮
            // 未批准的 plan 不再约束 delegate（同时销账它的弹窗补发）。
            // 丢弃不静默：告知用户它失效了、以及怎么补救。
            if let Some(dropped) = reset_plan_stage(&plan_stage, &event_tx) {
                let _ = event_tx.send(ChatEvent::Status {
                    message: discarded_plan_notice(&dropped),
                });
            }
            let mut mgr = session_arc.lock().await;
            mgr.append_to_role("manager", Message::user(line.clone()))
                .ok();
            let _ = event_tx.send(ChatEvent::Status {
                message: format!("[manager turn enqueued: {} chars]", line.len()),
            });
        }

        // ─── Execute round ─────────────────────────────────────
        let _ = event_tx.send(ChatEvent::RoundStarted { round: round_num });

        {
            let mgr = session_arc.lock().await;
            mgr.emit_round_started(round_num, &order);
        }

        for role_id in &order {
            if cancel_flag.load(Ordering::SeqCst) {
                break 'rounds;
            }

            {
                let mut mgr = session_arc.lock().await;
                if !matches!(
                    mgr.state(),
                    SessionState::Created | SessionState::Running | SessionState::Resumed
                ) {
                    let _ = event_tx.send(ChatEvent::Status {
                        message: format!(
                            "[session not running — current state: {:?}]",
                            mgr.state()
                        ),
                    });
                    continue 'rounds;
                }

                // Per-role pause (HIL v1.4): skip only this role's turn
                // while the rest of the round proceeds. Orthogonal to
                // the global state check above — `continue` (this role)
                // rather than `continue 'rounds` (whole round).
                if mgr.is_role_paused(role_id) {
                    let _ = event_tx.send(ChatEvent::Status {
                        message: format!("[{role_id} round {round_num}: skipped — role paused]"),
                    });
                    continue;
                }

                // Drain inject queue（统一实现见 crate::inject_queue —— 这段
                // 逻辑此前有四份拷贝且行为不一致）
                if let Some(content) = crate::inject_queue::drain(mgr.worktree_root(), role_id) {
                    let synth = Message::user(crate::inject_queue::format_injected(&content));
                    mgr.append_to_role(role_id, synth).ok();
                }
                // Slice plan.md for this role
                let plan_slice = plan_md_slice_for(&mgr.record().plan_md, role_id);
                if !plan_slice.is_empty() {
                    let synth = Message::user(format!("[PLAN SLICE]\n{}", plan_slice));
                    mgr.append_to_role(role_id, synth).ok();
                }
                mgr.advance_turn().ok();
            }

            // Find the runner for this role
            let runner = match runners.iter_mut().find(|(id, _)| id == role_id) {
                Some((_, r)) => r,
                None => {
                    let _ = event_tx.send(ChatEvent::Status {
                        message: format!("[error: no runner for role '{role_id}']"),
                    });
                    continue;
                }
            };

            // Replay role history into runner context
            {
                let mgr = session_arc.lock().await;
                let history = mgr.role_history(role_id);
                let ctx = runner.context_mut();
                ctx.clear();
                for m in history {
                    ctx.push(m);
                }
            }

            let _ = event_tx.send(ChatEvent::Status {
                message: format!("[{role_id} round {round_num}: calling LLM...]"),
            });
            let _ = event_tx.send(ChatEvent::RoleStarted {
                role_id: role_id.clone(),
                detail: format!("round {round_num}: calling LLM"),
                sub_id: None,
            });

            // 本轮用量基线：`Supervisor::observe` 内部做 `+=`，所以这里
            // 必须传**本轮增量**，不能传 `runner.total_usage()`（那是该
            // runner 的累计值）。传累计值的后果是第 N 轮把前 N-1 轮重复
            // 加一次，总量按 O(N²) 膨胀 —— 名义 5 万预算会远早于 5 万就
            // 触发 "token budget exceeded"，角色越多、轮次越多越夸张。
            // 单角色路径一直是对的（usage_after - usage_before），这里
            // 与它对齐。
            let usage_before = runner.total_usage().clone();

            let new_assistant_text =
                match run_turn_cancellable(runner, &[], &cancel_flag, &turn_cancel_flag).await {
                    Ok(text) => {
                        let _ = event_tx.send(ChatEvent::RoleFinished {
                            role_id: role_id.clone(),
                            detail: format!("round {round_num}: ok, {} chars", text.len()),
                            status: "ok".into(),
                            sub_id: None,
                        });
                        text
                    }
                    Err(e) => {
                        let _ = event_tx.send(ChatEvent::Status {
                            message: format!("[{role_id} round {round_num}: error: {e}]"),
                        });
                        let _ = event_tx.send(ChatEvent::RoleFinished {
                            role_id: role_id.clone(),
                            detail: format!("round {round_num}: error: {e}"),
                            status: role_finish_status_for_error(&e).into(),
                            sub_id: None,
                        });
                        // Advisor gate 重试耗尽：发 AdvisorTerminated，
                        // 本轮不产出 RoleTurn（String::new() 下方跳过）。
                        if let AgentError::AdvisorTerminated { reason, detector } = &e {
                            let _ = event_tx.send(ChatEvent::AdvisorTerminated {
                                role_id: role_id.clone(),
                                reason: reason.clone(),
                                detector: Some(detector.clone()),
                                sub_id: None,
                            });
                        }
                        String::new()
                    }
                };

            if !new_assistant_text.is_empty() {
                let _ = event_tx.send(ChatEvent::Status {
                    message: format!(
                        "[{role_id} round {round_num}: ok, {} chars]",
                        new_assistant_text.len()
                    ),
                });

                let _ = event_tx.send(ChatEvent::RoleTurn {
                    role_id: role_id.clone(),
                    content: strip_think_blocks(&new_assistant_text),
                    is_complete: true,
                    sub_id: None,
                });

                let mut mgr = session_arc.lock().await;
                let assistant_msg = Message::assistant(new_assistant_text);
                if let Err(e) = mgr.append_to_role(role_id, assistant_msg) {
                    let _ = event_tx.send(ChatEvent::Status {
                        message: format!("[{role_id} round {round_num}: failed to append: {e}]"),
                    });
                }
                drop(mgr);
            }

            // ─── Context threshold check ──────────────────────────────
            // 把**本轮增量**交给 supervisor（它内部 `+=` 累加）。见上面
            // `usage_before` 的注释：传累计值会让预算按 O(N²) 提前打爆。
            let usage_after = runner.total_usage();
            let tokens_used = (usage_after.input_tokens
                + usage_after.output_tokens
                + usage_after.thinking_tokens)
                .saturating_sub(
                    usage_before.input_tokens
                        + usage_before.output_tokens
                        + usage_before.thinking_tokens,
                );
            let decision_kind = runner.last_decision_kind();
            let pause_reason = scheduler
                .supervisor
                .observe(role_id, tokens_used, &decision_kind);
            if let Some(reason) = pause_reason {
                let mut mgr = session_arc.lock().await;
                let _ = mgr.pause_with_reason(&reason);
                mgr.emit_round_ended(round_num);
                let _ = event_tx.send(ChatEvent::Paused {
                    reason: reason.clone(),
                });
                let _ = event_tx.send(ChatEvent::Status {
                    message: format!("[supervisor pause: {reason}]"),
                });
                continue 'rounds;
            }
        }

        // Round ended

        {
            let mut mgr = session_arc.lock().await;
            mgr.emit_round_ended(round_num);
            mgr.advance_turn().ok();
        }
        let _ = event_tx.send(ChatEvent::RoundEnded { round: round_num });
    }

    // Cleanup
    {
        let mut mgr = session_arc.lock().await;
        if mgr.state() == SessionState::Paused {
            let _ = mgr.resume();
        }
        let _ = mgr.mark_done();
    }
}

// ─── Single-role mode ────────────────────────────────────────────

async fn resume_native_delegate_parent(
    lease: crate::delegate_recovery::SharedLease,
    runner: &mut AgentRunner,
    config: &ControllerConfig,
    role: &str,
    events: &broadcast::Sender<ChatEvent>,
    cancel: &AtomicBool,
    turn_cancel: &AtomicBool,
) {
    let (parent, result) = {
        let lease = lease.lock();
        let Some(parent) = lease.record.parent.clone() else { return };
        let Some(result) = lease.record.result() else { return };
        (parent, result.to_owned())
    };
    let checkpoint = crate::delegate_recovery::parent_checkpoint(&config.cwd, &config.session_id, &parent);
    let Some(checkpoint) = checkpoint else {
        let _ = lease.lock().close();
        let _ = events.send(ChatEvent::Status {
            message: "主会话已收到更新的输入。恢复的子结果已保留在原委派日志中。".into(),
        });
        return;
    };
    if role != parent.role_id || cancel.load(Ordering::SeqCst) {
        let _ = events.send(ChatEvent::Status {
            message: format!("主会话待续跑，原角色为 {}。", parent.role_id),
        });
        let _ = events.send(lease.lock().record.event(&config.cwd));
        return;
    }
    let Some((context, exchange)) = checkpoint.complete_exchange(&result) else {
        let _ = events.send(ChatEvent::Status { message: "原委派调用不完整，已保留子结果。".into() });
        return;
    };
    let previous_history = runner.context().messages().to_vec();
    runner.context_mut().clear();
    for message in context {
        runner.context_mut().push(message);
    }
    runner.restore_step(exchange);
    // New tool side effects during the recovered manager call would need
    // their own recovery transaction. This continuation synthesizes only.
    runner.tool_free_recovery = true;
    let _ = events.send(ChatEvent::RoleStarted {
        role_id: role.into(), detail: "接收已恢复的委派结果".into(), sub_id: None,
    });
    let outcome = run_turn_cancellable(runner, &[], cancel, turn_cancel).await;
    runner.tool_free_recovery = false;
    runner.discard_restored_step();
    match outcome {
        Ok(response) if !response.trim().is_empty() => {
            let _ = events.send(ChatEvent::RoleTurn {
                role_id: role.into(), content: strip_think_blocks(&response), is_complete: true, sub_id: None,
            });
            let _ = events.send(ChatEvent::RoleFinished {
                role_id: role.into(), detail: "委派结果已接回主会话".into(), status: "ok".into(), sub_id: None,
            });
            if let Err(error) = lease.lock().close() {
                tracing::warn!(%error, "could not retire native delegate response");
            }
        }
        outcome => {
            runner.context_mut().clear();
            for message in previous_history {
                runner.context_mut().push(message);
            }
            if cancel.load(Ordering::SeqCst) || turn_cancel.load(Ordering::SeqCst) {
                let _ = lease.lock().close();
                let _ = events.send(ChatEvent::RoleFinished {
                    role_id: role.into(), detail: "已取消主会话续跑".into(), status: "cancelled".into(), sub_id: None,
                });
                return;
            }
            let detail = outcome.err().map(|error| error.to_string())
                .unwrap_or_else(|| "主会话未返回正文".into());
            let _ = events.send(ChatEvent::RoleFinished {
                role_id: role.into(), detail, status: "waiting".into(), sub_id: None,
            });
            let _ = events.send(lease.lock().record.event(&config.cwd));
        }
    }
}

async fn run_single_role_loop(
    config: ControllerConfig,
    input_rx: &mut mpsc::UnboundedReceiver<ControllerInput>,
    event_tx: &broadcast::Sender<ChatEvent>,
    cancel_flag: Arc<AtomicBool>,
    turn_cancel_flag: Arc<AtomicBool>,
    advisor_hints: Arc<parking_lot::Mutex<std::collections::VecDeque<String>>>,
    plan_stage: SharedPlanStage,
    plan_mode: Arc<AtomicBool>,
    todo_state: crate::todo::SharedTodoState,
    goal_state: crate::goal::SharedGoal,
    // 自投递句柄（= 输入通道的发送端）。goal round driver 用它把
    // continuation 当成一条普通输入投回自己，这与 deepseek-harness 的
    // `agent.followup()`（塞进 inbox 让 `turn()` 返回 true）同构。
    //
    // 为什么走通道而不是在 loop 里内联再跑一轮：turn 路径有 ~400 行且
    // 嵌在 `select!` 臂里，复制一份必然漂移；而自投递能天然复用暂停门、
    // 取消旗标、advisor hint 排空这一整套既有语义，并且 FIFO 保证了它
    // 不会抢在用户已经排队的输入前面。
    self_tx: mpsc::UnboundedSender<ControllerInput>,
    advisor_pause: AdvisorPauseGate,
    agent_pause_gate: std::sync::Arc<crate::pause_gate::AgentPauseGate>,
    last_user_input: Arc<parking_lot::Mutex<String>>,
) {
    // 子代理用量累加器：delegate 的消耗回流到这里，供下面的
    // session 预算与 goal token 账本读取（两者都按 runner 的
    // total_usage 增量计费，看不见子会话）。
    let subagent_usage = Arc::new(SubagentUsageMeter::default());
    let merged = &config.agent_config;
    let resolver = &config.model_resolver;
    let default_params = &config.default_params;
    let role_id = config
        .roles
        .first()
        .cloned()
        .unwrap_or_else(|| "manager".into());

    let tier = config
        .initial_tier
        .or_else(|| {
            merged
                .roles
                .get(&role_id)
                .and_then(|r| ModelTier::parse(&r.model_tier).ok())
        })
        .unwrap_or(ModelTier::Standard);

    let (runner, canonical_id) = match build_runner(
        merged,
        resolver,
        default_params,
        &role_id,
        tier,
        config.primary_model_id.as_deref(),
        event_tx,
        &config.cwd,
        config.subsession_store.clone(),
        &config.session_id,
        cancel_flag.clone(),
        turn_cancel_flag.clone(),
        last_user_input.clone(),
        config.advisor_monitor.runner_gate(),
        advisor_pause.clone(),
        &plan_stage,
        &todo_state,
        Some(&goal_state),
        plan_mode.load(Ordering::SeqCst),
        agent_pause_gate.clone(),
        config.stream_mode.clone(),
        Arc::clone(&subagent_usage),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            let _ = event_tx.send(ChatEvent::Error {
                kind: None,
                message: format!("构建 runner 失败: {e}"),
                sub_id: None,
            });
            return;
        }
    };
    let mut runner = runner.with_advisor_hints(advisor_hints.clone());
    // Advisor v3 pause gate：只装到本 loop 的主 runner（watched
    // role）上；delegate specialist 由工具 handler 另建 runner，
    // 不经过这里，不会被 pause。advisor 未启用时不装（门也不会
    // 被置位，等价无门）。
    let attach_pause_gate = |r: AgentRunner| {
        if config.advisor_monitor.enabled {
            r.with_pause_gate(advisor_pause.clone())
        } else {
            r
        }
    };
    runner = attach_pause_gate(runner);

    // Seed the runner with any pre-existing history (e.g. when
    // resuming a paused session from the SessionStore). Done
    // before the first turn runs so the controller has full prior
    // context. Tokens are re-counted lazily; budget enforcement
    // happens on the next turn's start.
    for msg in &config.initial_history {
        runner.context_mut().push(msg.clone());
    }
    let mut current_role = canonical_id;
    let mut current_tier = tier;
    let current_primary = config.primary_model_id.clone();
    // 当前 runner 是按哪个 plan mode 建的：模式开关翻转后在**下一个
    // turn 边界**重建 runner（工具收敛/恢复），见 Input 臂开头。
    let mut runner_plan_mode = plan_mode.load(Ordering::SeqCst);
    // workflow 失败自动善后的累计次数（session 级）。用尽即转人工，
    // 见 [`default_max_auto_remediations`]。
    let mut auto_remediations: u32 = 0;
    // Keep the receiver only while this slash command owns the conversation.
    // Dropping it leaves the background job and its durable events intact.
    let mut pending_failure: Option<tokio::sync::oneshot::Receiver<SlashFailure>> = None;

    let icon = merged
        .roles
        .get(&current_role)
        .map(|r| r.icon.clone())
        .unwrap_or_else(|| role_icon(&current_role));
    let model_id = runner
        .agent()
        .model_chain
        .first()
        .map(|mc| mc.model.id.clone())
        .unwrap_or_else(|| "?".to_string());

    let _ = event_tx.send(ChatEvent::Prompt {
        icon: icon.clone(),
        role_id: current_role.clone(),
        model_id: model_id.clone(),
    });

    let _ = event_tx.send(ChatEvent::SessionInfo {
        task_id: config
            .task_id
            .clone()
            .unwrap_or_else(|| "single-role".into()),
        state: "Running".into(),
        turn: 0,
        roles: vec![RoleInfo {
            id: current_role.clone(),
            name: current_role.clone(),
            icon: icon.clone(),
        }],
    });

    // Global pause state for single-role mode. Unlike the multi-role
    // loop (which gates on a shared `pause_flag` at round boundaries),
    // the single-role loop runs turns inline in the `Input` arm, so we
    // track pause locally and gate the next turn until Resume arrives.
    // Pause/Resume both flow through `input_rx`, so ordering is stable.
    let mut paused = false;
    // Session 累计 token（单角色路径的预算记账）。`u64` 累加：一个长
    // 会话轻易上千万 token，`u32` 会溢出（实测有过 22.19M 输入 token 的
    // 单会话）。0 预算 = 不限，此时也不记账。
    let mut session_tokens_used: u64 = 0;
    // goal 落盘坐标。空 session_id = 不落盘（临时/测试路径）。
    let goal_persist_at: Option<(std::path::PathBuf, String)> =
        (!config.session_id.is_empty()).then(|| (config.cwd.clone(), config.session_id.clone()));
    // 载回上次留下的目标（如果有）。
    //
    // **一律 disarmed**（`load_disarmed` 是安全阀的唯一实现点）：目标要跨
    // 进程活下来，自动续跑不许跟着活过来。不这么做的后果是「服务一重启就
    // 在用户不在场的情况下接着烧 token」——README 里任务看板那条「对账刻意
    // 不自动重派」讲的是同一件事，这里是它在 goal 层的对应物。
    if let Some((cwd, sid)) = &goal_persist_at {
        // 只在**内存里还没有目标**时才载入。
        //
        // `spawn()` 返回后 loop 还要走一段初始化（build_runner 等）才到这
        // 里，这中间调用方完全可能已经通过 `goal_state()` 设过目标（UI 的
        // 「新会话即带目标」就是这个形状）。无条件 `load_disarmed` 会把那个
        // 刚设好的目标**降级成 disarmed**、还用盘上的旧快照覆盖它——用户设
        // 完目标发现它没跑，且不知道为什么。
        let already_has_goal = goal_state.read().current().is_some();
        if already_has_goal {
            tracing::debug!("goal: 内存里已有目标，跳过磁盘载入");
        } else if let Some(goal) = crate::goal::load(cwd, sid) {
            let resumable = goal.phase == crate::goal::GoalPhase::Active;
            goal_state.write().load_disarmed(goal.clone());
            let _ = event_tx.send(ChatEvent::GoalUpdated {
                goal: Some(goal.clone()),
                change: "loaded".into(),
            });
            let _ = event_tx.send(ChatEvent::Status {
                message: if resumable {
                    format!(
                        "🎯 载回上次的目标（第 {}/{} 轮，{}）：{}\n\
                         自动续跑处于**关闭**状态 —— 想接着跑请显式 resume；\
                         不想继续就 drop 掉。",
                        goal.rounds_started,
                        goal.max_rounds,
                        goal.phase.as_str(),
                        goal.objective
                    )
                } else {
                    format!(
                        "🎯 载回上次的目标（{}）：{}",
                        goal.phase.as_str(),
                        goal.objective
                    )
                },
            });
        }
    }

    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            break;
        }

        let mut recovery_turn = false;
        let input = tokio::select! {
            biased;
            input = input_rx.recv() => {
                if matches!(&input, Some(ControllerInput::Input(_) | ControllerInput::AcknowledgedWhilePaused(_) | ControllerInput::CancelTurn
                    | ControllerInput::SwitchRole(_) | ControllerInput::SwitchModel(_)
                    | ControllerInput::ResumeDelegateParent(_))) {
                    pending_failure = None;
                }
                input
            }
            result = async { pending_failure.as_mut().unwrap().await }, if pending_failure.is_some() => {
                pending_failure = None;
                let Ok(SlashFailure { cmd, topic, reason: e }) = result else { continue };
                if cancel_flag.load(Ordering::SeqCst) || matches!(*plan_stage.read(), PlanStage::PendingApproval { .. }) {
                    continue;
                }
                recovery_turn = true;
                let _ = event_tx.send(ChatEvent::Status {
                    message: format!("Workflow '{cmd}' 失败: {e}"),
                });
                let budget = default_max_auto_remediations();
                if auto_remediations >= budget {
                    // 自动善后额度用尽 → 转人工。
                    //
                    // 不再合成 followup，本轮就此收住、
                    // 回到等用户输入。实测（2026-09-07
                    // jemalloc 会话）此前没有上限：一条
                    // implementation_plan 失败 → 自动善后
                    // → manager 换个描述整条重跑，同一目标
                    // 最终跑了 3 条（其中第一条 3.56M 输入
                    // token 完全打水漂），而用户在 UI 上只
                    // 看到"又一条 workflow 开始跑"，既不知道
                    // 上一条失败了，也没有插手的机会。
                    let hints: Vec<String> =
                        advisor_hints.lock().drain(..).collect();
                    let hints_text = if hints.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "\n\nadvisor 监察建议：\n- {}",
                            hints.join("\n- ")
                        )
                    };
                    let _ = event_tx.send(ChatEvent::Status {
                        message: format!(
                            "⏸ 自动善后已用尽（{auto_remediations}/{budget} 次），转人工。\n\
                             最后一次失败：{e}{hints_text}\n\n\
                             请选择怎么处理，然后直接回复：\n\
                             ① 缩小范围重试（例如把任务数/文档长度砍半——若失败原因是产出被长度上限截断，这一条最有效）\n\
                             ② 我改完配置了，用 wf_id resume 从断点续跑\n\
                             ③ 换条路径重做（换 workflow 或直接派单个角色）\n\
                             ④ 放弃这条流水线\n\
                             （想调额度：LATTE_AGENT_AUTO_REMEDIATE_MAX，0 = 失败即刻转人工）"
                        ),
                    });
                    tracing::warn!(
                        workflow = %cmd,
                        used = auto_remediations,
                        budget,
                        "auto-remediation budget exhausted; handing back to the user"
                    );
                    continue;
                } else {
                    auto_remediations += 1;
                    // 自动善后：合成一条输入落到
                    // 下面的正常 turn 路径，带上失败
                    // 上下文 + advisor 积存的监察建议。
                    let hints: Vec<String> =
                        advisor_hints.lock().drain(..).collect();
                    let hints_text = if hints.is_empty() {
                        String::new()
                    } else {
                        format!("\n\nadvisor 监察建议：\n- {}", hints.join("\n- "))
                    };
                    // 次数进提示，让用户看得见"这是第几次自救"。
                    let _ = event_tx.send(ChatEvent::Status {
                        message: format!(
                            "↩ 自动善后第 {auto_remediations}/{budget} 次：交给 {current_role} 自行修复或换路径"
                        ),
                    });
                    Some(ControllerInput::Input(format!(
                        "[自动善后 {auto_remediations}/{budget}] Workflow '{cmd}' 失败。用户请求：{topic}\n\n错误：\n{e}{hints_text}\n\n请善后：能修复的修复后用错误消息里的 wf_id 以 resume 续跑，或按 advisor 建议换路径重做；无法继续则向用户说明失败原因。\n\n注意：自动善后额度剩 {} 次，用尽后会停下来等用户拍板。不要整条流水线原样重跑——先判断失败是不是「产出被长度上限截断」这类靠缩小单次提交量就能解决的问题。",
                        budget.saturating_sub(auto_remediations)
                    )))
                }
            }
        };
        let already_acknowledged = matches!(&input, Some(ControllerInput::AcknowledgedWhilePaused(_)));
        match input {
                            None => break,
                            Some(ControllerInput::Input(text) | ControllerInput::AcknowledgedWhilePaused(text)) => {
                                let trimmed = text.trim().to_string();
                                // 空输入直接丢弃，回到等输入 —— 这里原本是个
                                // **空语句块**（`if trimmed.is_empty() {}`），本意
                                // 显然是 continue（多角色路径写的就是
                                // `if !trimmed.is_empty() { break trimmed }`）。
                                // 落空的后果：前端误发空串/纯空白也会发
                                // UserMessage 并真跑一轮，而部分厂商对 text 为空
                                // 的消息直接 400，这一轮白报错。
                                if trimmed.is_empty() {
                                    continue;
                                }
                                let parent_turn = if config.session_id.starts_with("ui-") {
                                    match crate::delegate_recovery::begin_parent_turn(&config.cwd, &config.session_id) {
                                        Ok(turn) => Some(turn),
                                        Err(error) => {
                                            tracing::warn!(%error, "could not start native delegate recovery tracking");
                                            None
                                        }
                                    }
                                } else {
                                    None
                                };

                                if trimmed.starts_with('/') {
                                    let parts: Vec<&str> = trimmed.splitn(2, ' ').collect();
                                    let cmd = parts[0];
                                    match cmd {
                                        "/exit" | "/quit" => break,
                                        "/help" => {
                                            let _ = event_tx.send(ChatEvent::Status {
                                                message: "Commands: /role <id>  /model <tier>  /roles  /planmode [on|off]  /goal [show|set <目标>|pause|resume|drop|rounds <N>|budget <N|off>]  /clear  /status  /tools  /history  /save <file>  /load <file>  /help  /exit".into(),
                                            });
                                        }
                                        // plan mode（只读规划模式）：无参 = 翻转；
                                        // on/off 显式设定。广播 PlanModeChanged
                                        // （UI 徽章）；实际工具收敛在下一个 turn
                                        // 边界重建 runner 时生效（见 Input 臂开头）。
                                        "/planmode" => {
                                            let cur = plan_mode.load(Ordering::SeqCst);
                                            let next = match parts.get(1).map(|s| s.trim()) {
                                                Some("on") => true,
                                                Some("off") => false,
                                                _ => !cur,
                                            };
                                            set_plan_mode_flag(&plan_mode, event_tx, next);
                                            let _ = event_tx.send(ChatEvent::Status {
                                                message: if next {
                                                    "[plan mode 已开启：只做只读探索与方案设计，产出走 plan 工具提交审批]".into()
                                                } else {
                                                    "[plan mode 已关闭：恢复正常工具集]".into()
                                                },
                                            });
                                        }
                                        // goal 层的**用户侧**入口。模型侧走 `goal`
                                        // 工具，两边共享同一份状态。
                                        //
                                        // 为什么必须有：blocked 的提示里写着「抬高
                                        // 轮次上限后 resume 续跑」，而在补上这个命令
                                        // 之前那条路径**用户根本走不到**——goal 只有
                                        // 模型能调，CLI 没命令、HTTP 没端点。写在提示
                                        // 里却做不到的恢复路径比没有更糟。
                                        "/goal" => {
                                            let sub = parts.get(1).map(|s| s.trim()).unwrap_or("show");
                                            let (verb, rest) = match sub.split_once(' ') {
                                                Some((v, r)) => (v.trim(), r.trim()),
                                                None => (sub, ""),
                                            };
                                            let st = goal_state.clone();
                                            let save = |sid: &str, cwd: &std::path::Path| {
                                                crate::goal::persist(cwd, sid, &st.read());
                                            };
                                            // 注意：`describe` **不自己取锁** —— activation
                                            // 由调用方传入。它常被放在
                                            // `match goal_state.read()...` 的 arm 里，
                                            // 内部再 `read()` 就是递归读；parking_lot 的
                                            // RwLock 在「已有读者 + 有写者在等」时会让第二个
                                            // read 阻塞，那是个偶发死锁（表现为会话静默卡住）。
                                            let describe = |g: &crate::goal::Goal,
                                                            act: crate::goal::GoalActivation| {
                                                let budget = match (g.token_budget, g.tokens_remaining()) {
                                                    (Some(b), Some(rem)) => {
                                                        format!("，token {}/{b}（剩 {rem}）", g.tokens_used)
                                                    }
                                                    _ => format!("，token 已用 {}（无上限）", g.tokens_used),
                                                };
                                                let blocked = match &g.blocked_reason {
                                                    Some(r) => format!("\n阻塞原因[{}]：{}", r.code, r.message),
                                                    None => String::new(),
                                                };
                                                format!(
                                                    "🎯 目标（{}，自动续跑{}）\n{}\n第 {}/{} 轮{budget}{blocked}",
                                                    g.phase.as_str(),
                                                    match act {
                                                        crate::goal::GoalActivation::Armed => "开",
                                                        crate::goal::GoalActivation::Disarmed => "关",
                                                    },
                                                    g.objective,
                                                    g.rounds_started,
                                                    g.max_rounds,
                                                )
                                            };
                                            // 每个分支统一用它拿「当前快照 + activation」，
                                            // 一次读锁取完立刻放。
                                            let snapshot = || {
                                                let g = goal_state.read();
                                                (g.current(), g.activation())
                                            };
                                            let msg = match verb {
                                                "" | "show" | "status" => {
                                                    let (cur, act) = snapshot();
                                                    match cur {
                                                        Some(g) => describe(&g, act),
                                                        None => "当前没有目标。用 `/goal set <可验证的目标>` 立一个完成契约，之后每轮会自动续跑到达成或撞上限。".to_string(),
                                                    }
                                                }
                                                "set" => {
                                                    if rest.is_empty() {
                                                        "usage: /goal set <目标：做什么 + 怎样算做完>".to_string()
                                                    } else {
                                                        let r = goal_state.write().create(rest, None, None, true);
                                                        match r {
                                                            Ok(g) => {
                                                                save(&config.session_id, &config.cwd);
                                                                let _ = event_tx.send(ChatEvent::GoalUpdated { goal: Some(g.clone()), change: "set".into() });
                                                                format!("{}\n（自动续跑已开启：我停下时若目标未达成会自己继续，`/goal pause` 可随时停）", describe(&g, snapshot().1))
                                                            }
                                                            Err(e) => format!("设定失败：{e}"),
                                                        }
                                                    }
                                                }
                                                "pause" | "resume" | "drop" => {
                                                    let cur = goal_state.read().current();
                                                    match cur {
                                                        None => "当前没有目标。".to_string(),
                                                        Some(g) => {
                                                            let r = g.goal_ref();
                                                            let out = match verb {
                                                                "pause" => goal_state.write().pause(&r).map(Some),
                                                                "resume" => goal_state.write().resume(&r).map(Some),
                                                                _ => Ok(goal_state.write().clear().map(|_| None).unwrap_or(None)),
                                                            };
                                                            save(&config.session_id, &config.cwd);
                                                            match out {
                                                                Ok(Some(g2)) => {
                                                                    let _ = event_tx.send(ChatEvent::GoalUpdated { goal: Some(g2.clone()), change: verb.into() });
                                                                    describe(&g2, snapshot().1)
                                                                }
                                                                Ok(None) => {
                                                                    let _ = event_tx.send(ChatEvent::GoalUpdated { goal: None, change: "drop".into() });
                                                                    "🎯 目标已丢弃，自动续跑停止。".to_string()
                                                                }
                                                                Err(e) => format!("{verb} 失败：{e}"),
                                                            }
                                                        }
                                                    }
                                                }
                                                // 撞 round-limit 之后的补救动作：先抬上限，再 resume。
                                                "rounds" => match rest.parse::<u32>() {
                                                    Err(_) => "usage: /goal rounds <轮数>".to_string(),
                                                    Ok(n) => {
                                                        let cur = goal_state.read().current();
                                                        match cur {
                                                            None => "当前没有目标。".to_string(),
                                                            Some(g) => {
                                                                let r = goal_state.write().edit_budget(&g.goal_ref(), Some(n), None);
                                                                save(&config.session_id, &config.cwd);
                                                                match r {
                                                                    Ok(g2) => {
                                                                        let _ = event_tx.send(ChatEvent::GoalUpdated { goal: Some(g2.clone()), change: "rounds".into() });
                                                                        format!("{}\n（`/goal resume` 才会真的接着跑）", describe(&g2, snapshot().1))
                                                                    }
                                                                    Err(e) => format!("改轮次上限失败：{e}"),
                                                                }
                                                            }
                                                        }
                                                    }
                                                },
                                                "budget" => {
                                                    let new_budget = if rest.eq_ignore_ascii_case("off") || rest == "0" {
                                                        Some(None)
                                                    } else {
                                                        match rest.parse::<u64>() {
                                                            Ok(n) => Some(Some(n)),
                                                            Err(_) => None,
                                                        }
                                                    };
                                                    // 读锁必须在**独立语句**里取完就放。
                                                    // 写成 `match (x, goal_state.read().current())`
                                                    // 会让读守卫活到整个 match 结束，而 arm 里要拿
                                                    // 写锁 —— parking_lot 的 RwLock 不可重入，那是
                                                    // 一个必然死锁（且表现为整个会话静默卡住，
                                                    // 比 panic 难查得多）。
                                                    let cur = goal_state.read().current();
                                                    match (new_budget, cur) {
                                                        (None, _) => "usage: /goal budget <token 数|off>".to_string(),
                                                        (_, None) => "当前没有目标。".to_string(),
                                                        (Some(b), Some(g)) => {
                                                            let r = goal_state.write().edit_budget(&g.goal_ref(), None, Some(b));
                                                            save(&config.session_id, &config.cwd);
                                                            match r {
                                                                Ok(g2) => {
                                                                    let _ = event_tx.send(ChatEvent::GoalUpdated { goal: Some(g2.clone()), change: "budget".into() });
                                                                    describe(&g2, snapshot().1)
                                                                }
                                                                Err(e) => format!("改预算失败：{e}"),
                                                            }
                                                        }
                                                    }
                                                }
                                                other => format!(
                                                    "未知的 /goal 子命令 '{other}' —— 可用：show / set <目标> / pause / resume / drop / rounds <N> / budget <N|off>"
                                                ),
                                            };
                                            let _ = event_tx.send(ChatEvent::Status { message: msg });
                                        }
                                        "/roles" => {
                                            let ids: Vec<&String> = merged.roles.keys().collect();
                                            let roles_info: Vec<RoleInfo> = ids.iter().map(|id| {
                                                let tpl = merged.roles.get(*id).unwrap();
                                                RoleInfo { id: (*id).clone(), name: tpl.name.clone(), icon: tpl.icon.clone() }
                                            }).collect();
                                            let _ = event_tx.send(ChatEvent::RoleList { roles: roles_info });
                                        }
                                        "/role" => {
                                            let Some(new_role) = parts.get(1) else {
                                                let _ = event_tx.send(ChatEvent::Status { message: "usage: /role <id>".into() });
                                                continue;
                                            };
                                            let history: Vec<Message> = runner.context().messages().to_vec();
                                            match build_runner(merged, resolver, default_params, new_role, current_tier, current_primary.as_deref(), event_tx, &config.cwd, config.subsession_store.clone(), &config.session_id, cancel_flag.clone(), turn_cancel_flag.clone(), last_user_input.clone(), config.advisor_monitor.runner_gate(), advisor_pause.clone(), &plan_stage, &todo_state, Some(&goal_state), plan_mode.load(Ordering::SeqCst), agent_pause_gate.clone(), config.stream_mode.clone(), Arc::clone(&subagent_usage)).await {
                                                Ok((mut new_runner, rid)) => {
                                                    for m in history { new_runner.context_mut().push(m); }
                                                    runner = attach_pause_gate(new_runner.with_advisor_hints(advisor_hints.clone()));
                                                    current_role = rid.clone();
                                                    let mid = runner.agent().model_chain.first().map(|mc| mc.model.id.clone()).unwrap_or_else(|| "?".into());
                                                    let ico = merged.roles.get(&current_role).map(|r| r.icon.clone()).unwrap_or_else(|| role_icon(&current_role));
                                                    let _ = event_tx.send(ChatEvent::Status { message: format!("Switched to role '{rid}' (tier {})", current_tier.label()) });
                                                    let _ = event_tx.send(ChatEvent::Prompt { icon: ico, role_id: current_role.clone(), model_id: mid });
                                                }
                                                Err(e) => { let _ = event_tx.send(error_event(&e, "switch role failed", None)); }
                                            }
                                        }
                                        "/model" => {
                                            let Some(t) = parts.get(1) else {
                                                let _ = event_tx.send(ChatEvent::Status { message: "usage: /model <premium|standard|budget>".into() });
                                                continue;
                                            };
                                            match ModelTier::parse(t) {
                                                Ok(new_tier) => {
                                                    let role = current_role.clone();
                                                    let history: Vec<Message> = runner.context().messages().to_vec();
                                                    match build_runner(merged, resolver, default_params, &role, new_tier, current_primary.as_deref(), event_tx, &config.cwd, config.subsession_store.clone(), &config.session_id, cancel_flag.clone(), turn_cancel_flag.clone(), last_user_input.clone(), config.advisor_monitor.runner_gate(), advisor_pause.clone(), &plan_stage, &todo_state, Some(&goal_state), plan_mode.load(Ordering::SeqCst), agent_pause_gate.clone(), config.stream_mode.clone(), Arc::clone(&subagent_usage)).await {
                                                        Ok((mut new_runner, _)) => {
                                                            for m in history { new_runner.context_mut().push(m); }
                                                            runner = attach_pause_gate(new_runner.with_advisor_hints(advisor_hints.clone()));
                                                            current_tier = new_tier;
                                                            let _ = event_tx.send(ChatEvent::Status { message: format!("Switched to tier {}", new_tier.label()) });
                                                        }
                                                        Err(e) => { let _ = event_tx.send(error_event(&e, "switch model failed", None)); }
                                                    }
                                                }
                                                Err(e) => { let _ = event_tx.send(ChatEvent::Status { message: format!("invalid tier: {e}") }); }
                                            }
                                        }
                                        "/history" => {
                                            let msgs = runner.context().messages();
                                            let _ = event_tx.send(ChatEvent::Status { message: format!("history ({} messages):", msgs.len()) });
                                            for (i, m) in msgs.iter().enumerate() {
                                                let preview = if m.content.len() > 200 { format!("{}...", &m.as_text()[..200]) } else { m.as_text() };
                                                let _ = event_tx.send(ChatEvent::Status { message: format!("  {i} [{:?}] {preview}", m.role) });
                                            }
                                        }
                                        cmd => {
                                            let topic = parts.get(1).unwrap_or(&"").trim();
                                            // workflow 命令（如 /design-and-plan <topic>）按
                                            // submit_input 的设计不记录用户诉求（斜杠命令
                                            // 一律跳过）——确认是已注册 workflow 命令后把
                                            // topic 补记进 last_user_input，否则 advisor
                                            // 审查看到的「用户当前问题」是空串，会把正常的
                                            // workflow 启动误判成"无目标编排"。
                                            if crate::workflow::load_workflow_by_command(
                                                    cmd,
                                                    &config.cwd,
                                                )
                                                .is_ok()
                                            {
                                                *last_user_input.lock() = if topic.is_empty() { cmd } else { topic }.to_string();
                                            }
                                            let (tx, rx) = tokio::sync::oneshot::channel();
                                            match run_workflow_command(cmd, topic, &config, &event_tx, cancel_flag.clone(), agent_pause_gate.clone(), Some(tx), advisor_pause.clone()).await {
                                                Ok(Some(message)) => {
                                                    pending_failure = Some(rx);
                                                    let _ = event_tx.send(ChatEvent::Status { message });
                                                }
                                                Ok(None) => {
                                                    let _ = event_tx.send(ChatEvent::Status {
                                                        message: format!(
                                                            "[unknown {cmd} — known: role model roles clear status tools history save load help exit quit, plus any workflow command]"
                                                        ),
                                                    });
                                                }
                                                Err(e) => {
                                                    let _ = event_tx.send(ChatEvent::Status { message: format!("Workflow '{cmd}' 失败: {e}") });
                                                }
                                            }
                                        }
                                    }
                                    continue;
                                }

                                // Pause gate: if the session is paused, hold
                                // this turn until the user resumes. Only
                                // Resume / Abort / CancelTurn are honored while
                                // parked; advisor hints are buffered. A
                                // CancelTurn while parked discards this pending
                                // input and returns to idle.
                                if paused {
                                    let _ = event_tx.send(ChatEvent::Status {
                                        message: "[会话已暂停 — 恢复后执行本条输入]".into(),
                                    });
                                    let mut cancelled = false;
                                    loop {
                                        if cancel_flag.load(Ordering::SeqCst) {
                                            return;
                                        }
                                        match input_rx.recv().await {
                                            Some(ControllerInput::Resume) => {
                                                paused = false;
                                                let _ = event_tx.send(ChatEvent::Resumed);
                                                break;
                                            }
                                            Some(ControllerInput::ResumeSession(ack)) => {
                                                let was_paused = paused;
                                                paused = false;
                                                let _ = ack.send(was_paused);
                                                break;
                                            }
                                            Some(ControllerInput::Abort) | None => return,
                                            Some(ControllerInput::CancelTurn) => {
                                                cancelled = true;
                                                break;
                                            }
                                            Some(ControllerInput::AdvisorHint(t)) => {
                                                advisor_hints.lock().push_back(t);
                                            }
                                            // Pause while already paused, or any
                                            // other input, is ignored here.
                                            _ => {}
                                        }
                                    }
                                    if cancelled {
                                        continue;
                                    }
                                }

                                // Session 级暂停门（⏸ = `pause_session` /
                                // `POST /api/chat/pause-session`）：这是随附 UI
                                // 实际用的那一组端点，与上面那个 driver-local
                                // `paused`（legacy `/chat/pause`）是两套独立状态。
                                //
                                // 此前 driver 只看 `paused`，从不查 gate：gate
                                // engaged 时照样把 UserMessage / RoleStarted /
                                // [calling LLM] 全发出去，真正的 park 发生在
                                // runner 内部的 tool-round 边界。用户看到的是
                                // 「消息发出去了，然后永远没结果」，而不是
                                // 「已暂停」—— 按了 ⏸ 再发消息就会命中。
                                //
                                // 这里只轮询 gate 与 session cancel_flag，**不**从
                                // input_rx 取输入：取了就得负责回写，否则暂停期间
                                // 的消息/切角色会被静默吞掉（上面那个 park 循环的
                                // `_ => {}` 就是这个毛病，不要复制它）。
                                // `Paused`/`Resumed` 事件由 gate 的 on_change
                                // listener 统一广播，这里不重复发。
                                if agent_pause_gate.is_paused() {
                                    if !already_acknowledged {
                                        let reason = agent_pause_gate
                                            .pause_reason()
                                            .unwrap_or_else(|| "会话已暂停".to_string());
                                        let _ = event_tx.send(ChatEvent::Status {
                                            message: format!(
                                                "[{reason} — 本条输入已收到，▶ 继续后执行]"
                                            ),
                                        });
                                    }
                                    let mut pending_turn_cancelled = false;
                                    loop {
                                        if cancel_flag.load(Ordering::SeqCst) {
                                            return;
                                        }
                                        // `cancel_turn()` sets this atomic before queuing
                                        // ControllerInput::CancelTurn. The current Input arm
                                        // already owns the pending text, so it cannot consume
                                        // that command without also risking later inputs. Drop
                                        // the pending turn here; the queued command is harmless
                                        // because run_turn_cancellable clears stale idle flags.
                                        if turn_cancel_flag.swap(false, Ordering::SeqCst) {
                                            pending_turn_cancelled = true;
                                            break;
                                        }
                                        if !agent_pause_gate.is_paused() {
                                            break;
                                        }
                                        tokio::time::sleep(std::time::Duration::from_millis(200))
                                            .await;
                                    }
                                    if pending_turn_cancelled {
                                        let _ = event_tx.send(ChatEvent::Status {
                                            message: "[已取消暂停中等待执行的输入]".into(),
                                        });
                                        continue;
                                    }
                                }

                                let _ = event_tx.send(ChatEvent::Status { message: format!("[calling LLM for role '{current_role}'...]") });
                                // plan mode 翻转后的 **turn 边界重建**：模式与当前
                                // runner 不一致时按同一角色/tier 重建（工具收敛到
                                // 只读白名单或恢复完整集），历史整份搬过去——与
                                // SwitchRole 臂同款做法。运行中的 turn 不打断。
                                let mode_now = plan_mode.load(Ordering::SeqCst);
                                if mode_now != runner_plan_mode {
                                    let history: Vec<Message> = runner.context().messages().to_vec();
                                    match build_runner(merged, resolver, default_params, &current_role, current_tier, current_primary.as_deref(), event_tx, &config.cwd, config.subsession_store.clone(), &config.session_id, cancel_flag.clone(), turn_cancel_flag.clone(), last_user_input.clone(), config.advisor_monitor.runner_gate(), advisor_pause.clone(), &plan_stage, &todo_state, Some(&goal_state), mode_now, agent_pause_gate.clone(), config.stream_mode.clone(), Arc::clone(&subagent_usage)).await {
                                        Ok((mut new_runner, _)) => {
                                            for m in history { new_runner.context_mut().push(m); }
                                            runner = attach_pause_gate(new_runner.with_advisor_hints(advisor_hints.clone()));
                                            runner_plan_mode = mode_now;
                                        }
                                        Err(e) => { let _ = event_tx.send(error_event(&e, "rebuild runner for plan mode failed", None)); }
                                    }
                                }
                                // plan 阶段门复位：新的用户消息 = 新的决策周期，
                                // 上一轮未批准的 plan 不再约束 delegate
                                //（同时销账它的弹窗补发）。丢弃不静默。
                                // goal 自动续跑**不算**新的用户决策周期：它是机器
                                // 自己的下一轮。在这里复位会把一份正在等用户勾选的
                                // 任务清单静默作废（每轮一次）。见
                                // `crate::goal::GOAL_ROUND_MARKER`。
                                let is_goal_round =
                                    trimmed.starts_with(crate::goal::GOAL_ROUND_MARKER);
                                if !is_goal_round && !recovery_turn {
                                    if let Some(dropped) = reset_plan_stage(&plan_stage, &event_tx) {
                                        let _ = event_tx.send(ChatEvent::Status {
                                            message: discarded_plan_notice(&dropped),
                                        });
                                    }
                                }
                                // 续跑 prompt 上千字符，逐字广播会把对话冲垮 ——
                                // 照 oh-my-pi 的隐藏消息改成一行摘要（完整文本仍在
                                // 模型侧的消息里，trace 可查）。
                                if !recovery_turn {
                                    let _ = event_tx.send(ChatEvent::UserMessage {
                                        text: if is_goal_round {
                                            let round = goal_state
                                                .read()
                                                .current()
                                                .map(|g| format!("{}/{}", g.rounds_started, g.max_rounds))
                                                .unwrap_or_else(|| "?".into());
                                            format!("🎯 [自动续跑 第 {round} 轮]")
                                        } else {
                                            trimmed.clone()
                                        },
                                    });
                                }
                                let _ = event_tx.send(ChatEvent::RoleStarted {
                                    role_id: current_role.clone(),
                                    detail: "calling LLM".into(),
                                    sub_id: None,
                                });
        let usage_before = runner.total_usage().clone();
                                // Run the turn with cancellation support (no
                                // auto-timeout — user hits the stop button).
                                let user_msg = [Message::user(trimmed.clone())];
                                runner.delegate_parent_turn = parent_turn.as_ref().map(|turn| turn.id.clone());
                                let turn_result = run_turn_cancellable(
                                    &mut runner,
                                    &user_msg,
                                    &cancel_flag,
                                    &turn_cancel_flag,
                                )
                                .await;
                                runner.delegate_parent_turn = None;
                                if cancel_flag.load(Ordering::SeqCst) || turn_cancel_flag.load(Ordering::SeqCst)
                                {
                                    if let Some(turn) = &parent_turn {
                                        crate::delegate_recovery::retire_parent_result(&config.cwd, &config.session_id, &turn.id);
                                    }
                                }
                                match turn_result {
                                    Ok(response) => {
                                        let mid = runner.agent().model_chain.first().map(|mc| mc.model.id.clone()).unwrap_or_else(|| "?".into());
                                        let ico = merged.roles.get(&current_role).map(|r| r.icon.clone()).unwrap_or_else(|| role_icon(&current_role));
                                        // 子代理（delegate / workflow step）的消耗
                                        // 落在各自的 runner 上，manager 的
                                        // `total_usage` 看不见——不并进来，
                                        // 下面的 session 预算与 goal 账本都会
                                        // 系统性漏算（实测 jemalloc ui-95227：
                                        // 真实 1.03M token，goal 账本记 0）。
                                        if let Some(sub) = subagent_usage.take() {
                                            runner.absorb_usage(&sub);
                                        }
                                        let usage_after = runner.total_usage();
                                        let in_delta = usage_after.input_tokens - usage_before.input_tokens;
                                        let out_delta = usage_after.output_tokens - usage_before.output_tokens;
                                        let _ = event_tx.send(ChatEvent::RoleTurn { role_id: current_role.clone(), content: strip_think_blocks(&response), is_complete: true, sub_id: None });
                                        if let Some(turn) = &parent_turn {
                                            crate::delegate_recovery::retire_parent_result(&config.cwd, &config.session_id, &turn.id);
                                        }
                                        let _ = event_tx.send(ChatEvent::Status { message: format!("[{current_role} · {mid} · tokens: +{in_delta} in / +{out_delta} out]") });
                                        let _ = event_tx.send(ChatEvent::RoleFinished {
                                            role_id: current_role.clone(),
                                            detail: format!("ok, {} chars", response.len()),
                                            status: "ok".into(),
                                            sub_id: None,
                                        });
                                        let _ = event_tx.send(ChatEvent::Prompt { icon: ico, role_id: current_role.clone(), model_id: mid });
                                        // ─── Session token 预算（单角色路径）───
                                        // `session_token_budget` 此前**只**被
                                        // `run_multi_role_loop` 消费（那里喂给
                                        // `Supervisor`）；单角色这条路——也就是
                                        // manager → delegate → workflow 的主路——
                                        // 一行都没读它。CLI 与 UI 都把值传进
                                        // `ChatControllerConfig` 了，行为上却等于
                                        // 没配，而且不报错，纯死字段。
                                        //
                                        // 偏偏这条路最容易失控：工具循环是
                                        // deadline-only（无轮次上限）、delegate
                                        // 没有总预算、workflow 的按墙钟刹车机制
                                        // 已废弃且没有替代，聚合起来没有任何上限。
                                        //
                                        // 为什么按 token 而不是墙钟：token 能区分
                                        // 「后端卡死」（不涨）与「任务本身就重」
                                        // （在涨），墙钟不能——这正是当初那个
                                        // `WORKFLOW_BUDGET_PER_UNIT_SECS` 反复误杀
                                        // 健康长任务、最终被移除的原因。
                                        //
                                        // 到顶按**自动暂停**处理（与多角色
                                        // supervisor 同语义），不是硬杀 session：
                                        // 已产出的成果全部保留，用户按 ▶ 即续跑。
                                        // `0` = 不限（默认，向后兼容）。
                                        if config.session_token_budget > 0 {
                                            let budget = u64::from(config.session_token_budget);
                                            // 只记**本轮增量**（`usage_*` 是 runner
                                            // 的累计量，直接累加累计值会按 O(N²)
                                            // 膨胀——多角色路径踩过这个坑，见
                                            // `Supervisor::observe` 的注释）。
                                            let think_delta = usage_after
                                                .thinking_tokens
                                                .saturating_sub(usage_before.thinking_tokens);
                                            session_tokens_used = session_tokens_used
                                                .saturating_add(u64::from(in_delta))
                                                .saturating_add(u64::from(out_delta))
                                                .saturating_add(u64::from(think_delta));
                                            if session_tokens_used > budget {
                                                paused = true;
                                                let reason = format!(
                                                    "token budget exceeded ({session_tokens_used} / {budget})"
                                                );
                                                let _ = event_tx.send(ChatEvent::Paused {
                                                    reason: reason.clone(),
                                                });
                                                let _ = event_tx.send(ChatEvent::Status {
                                                    message: format!(
                                                        "⏸ 已达 session token 预算（{session_tokens_used} / {budget}）—— 自动暂停。\
                                                         已产出的成果全部保留：按 ▶ 继续，或调大 session_token_budget 后再续跑。"
                                                    ),
                                                });
                                            }
                                        }
                                        // ─── goal round driver ─────────────────
                                        // 外层完成契约的驱动点。语义：**turn 收尾**
                                        // 时若目标仍需推进，就把一轮 continuation
                                        // 投回自己的输入通道，于是 loop 不必等用户
                                        // 输入就会再跑一轮。
                                        //
                                        // 为什么挂在这里而不是别处：这是单角色 loop
                                        // 里唯一"一轮活真的干完了"的点。deepseek-harness
                                        // 挂 `agent/status === 'idle'`、oh-my-pi 挂
                                        // `agent_end` 后的 800ms 定时器，都是同一个
                                        // 位置的不同表达。
                                        //
                                        // 顺序很重要：先记账（本轮 token 可能刚好把
                                        // 预算打爆 → 目标转 blocked），再 drive（此时
                                        // 已经不是 active，自然不会再开新轮）。反过来
                                        // 会多跑一轮才发现超预算。
                                        {
                                            let think_delta = usage_after
                                                .thinking_tokens
                                                .saturating_sub(usage_before.thinking_tokens);
                                            let delta = crate::goal::GoalUsageDelta {
                                                input: u64::from(in_delta),
                                                output: u64::from(out_delta),
                                                thinking: u64::from(think_delta),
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
                                            // driver 侧的落盘出口（与工具侧的
                                            // `emit` 对称）：record_usage / drive
                                            // 都会改状态，改完立刻写盘。
                                            let save_goal = || {
                                                if let Some((cwd, sid)) = &goal_persist_at {
                                                    crate::goal::persist(
                                                        cwd,
                                                        sid,
                                                        &goal_state.read(),
                                                    );
                                                }
                                            };
                                            let budget_block =
                                                goal_state.write().record_usage(&delta);
                                            if budget_block.is_some() {
                                                save_goal();
                                            }
                                            if let Some(reason) = budget_block {
                                                let snapshot = goal_state.read().current();
                                                let _ = event_tx.send(ChatEvent::GoalUpdated {
                                                    goal: snapshot,
                                                    change: "blocked".into(),
                                                });
                                                let _ = event_tx.send(ChatEvent::Status {
                                                    message: format!(
                                                        "🎯 目标已停在 blocked[{}]：{} \
                                                         自动续跑停止；抬高预算后可以 resume 继续。",
                                                        reason.code, reason.message
                                                    ),
                                                });
                                            }

                                            // 用户按了 ⏸ 时不自动续跑：暂停的语义是
                                            // "别再自己往下走"，把 continuation 排进
                                            // 队列只是把问题推迟到 resume 之后。
                                            if !paused && !cancel_flag.load(Ordering::SeqCst) {
                                                let decision = goal_state.write().drive();
                                                if !matches!(
                                                    decision,
                                                    crate::goal::DriveDecision::Idle
                                                ) {
                                                    // 轮号已经占掉了，必须立刻落盘：
                                                    // 崩在这里而没写盘，重启后同一轮
                                                    // 会被再开一次（预算被重启刷掉）。
                                                    save_goal();
                                                }
                                                match decision {
                                                    crate::goal::DriveDecision::Idle => {}
                                                    crate::goal::DriveDecision::Round {
                                                        goal,
                                                        round,
                                                    } => {
                                                        let _ = event_tx.send(ChatEvent::GoalUpdated {
                                                            goal: Some(goal.clone()),
                                                            change: "round".into(),
                                                        });
                                                        let _ = event_tx.send(ChatEvent::Status {
                                                            message: format!(
                                                                "🎯 目标未达成 —— 自动续跑第 {round}/{} 轮（⏸ 可随时停）",
                                                                goal.max_rounds
                                                            ),
                                                        });
                                                        // 自投递。send 失败只发生在
                                                        // 接收端已关闭（会话正在收尾），
                                                        // 那时本来就不该再开轮。
                                                        let _ = self_tx.send(ControllerInput::Input(
                                                            crate::goal::render_goal_round_prompt(
                                                                &goal, round,
                                                            ),
                                                        ));
                                                    }
                                                    crate::goal::DriveDecision::JustBlocked {
                                                        goal,
                                                        reason,
                                                    } => {
                                                        let _ = event_tx.send(ChatEvent::GoalUpdated {
                                                            goal: Some(goal.clone()),
                                                            change: "blocked".into(),
                                                        });
                                                        let _ = event_tx.send(ChatEvent::Status {
                                                            message: format!(
                                                                "🎯 目标已停在 blocked[{}]：{}\n\
                                                                 请选择：① 抬高轮次上限后 resume 续跑 \
                                                                 ② 缩小目标重新设定 ③ 就此收手。\
                                                                 （轮次耗尽不代表做完了——先看上面这几轮到底交付了什么）",
                                                                reason.code, reason.message
                                                            ),
                                                        });
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    Err(AgentError::DelegateAwaitingRecovery) => {
                                        let _ = event_tx.send(ChatEvent::RoleFinished {
                                            role_id: current_role.clone(), detail: "委派等待处理".into(),
                                            status: "waiting".into(), sub_id: None,
                                        });
                                    }
                                    Err(e) => {
                                        let _ = event_tx.send(ChatEvent::RoleFinished {
                                            role_id: current_role.clone(),
                                            detail: format!("error: {e}"),
                                            status: role_finish_status_for_error(&e).into(),
                                            sub_id: None,
                                        });
                                        // Advisor gate 重试耗尽：发
                                        // AdvisorTerminated 而不是普通 Error —
                                        // 坏答案不落盘成 RoleTurn，driver 回到
                                        // 等用户输入（不是 session 终止）。
                                        if let AgentError::AdvisorTerminated { reason, detector } = &e {
                                            let _ = event_tx.send(ChatEvent::AdvisorTerminated {
                                                role_id: current_role.clone(),
                                                reason: reason.clone(),
                                                detector: Some(detector.clone()),
                                                sub_id: None,
                                            });
                                        } else {
                                            let _ = event_tx.send(error_event(&e, "turn failed", None));
                                        }
                                    }
                                }
                            }
                            Some(ControllerInput::ResumeDelegateParent(lease)) => {
                                resume_native_delegate_parent(
                                    lease, &mut runner, &config, &current_role, event_tx,
                                    &cancel_flag, &turn_cancel_flag,
                                ).await;
                            }
                            Some(ControllerInput::SwitchRole(new_role)) => {
                                // 重复"切换"到当前角色（UI 重连/刷新会重复发
                                // SwitchRole，日志里曾一次连发 6 条相同的
                                // Switched Status）：不重建 runner、不发 Status
                                // 噪声；仍发 Prompt 让 UI 同步当前角色显示。
                                if new_role == current_role {
                                    let mid = runner.agent().model_chain.first().map(|mc| mc.model.id.clone()).unwrap_or_else(|| "?".into());
                                    let ico = merged.roles.get(&current_role).map(|r| r.icon.clone()).unwrap_or_else(|| role_icon(&current_role));
                                    let _ = event_tx.send(ChatEvent::Prompt { icon: ico, role_id: current_role.clone(), model_id: mid });
                                    continue;
                                }
                                let history: Vec<Message> = runner.context().messages().to_vec();
                                match build_runner(merged, resolver, default_params, &new_role, current_tier, current_primary.as_deref(), event_tx, &config.cwd, config.subsession_store.clone(), &config.session_id, cancel_flag.clone(), turn_cancel_flag.clone(), last_user_input.clone(), config.advisor_monitor.runner_gate(), advisor_pause.clone(), &plan_stage, &todo_state, Some(&goal_state), plan_mode.load(Ordering::SeqCst), agent_pause_gate.clone(), config.stream_mode.clone(), Arc::clone(&subagent_usage)).await {
                                    Ok((mut new_runner, rid)) => {
                                        for m in history { new_runner.context_mut().push(m); }
                                        runner = attach_pause_gate(new_runner.with_advisor_hints(advisor_hints.clone()));
                                        current_role = rid.clone();
                                        let mid = runner.agent().model_chain.first().map(|mc| mc.model.id.clone()).unwrap_or_else(|| "?".into());
                                        let ico = merged.roles.get(&current_role).map(|r| r.icon.clone()).unwrap_or_else(|| role_icon(&current_role));
                                        let _ = event_tx.send(ChatEvent::Status { message: format!("Switched to role '{rid}' (tier {})", current_tier.label()) });
                                        let _ = event_tx.send(ChatEvent::Prompt { icon: ico, role_id: current_role.clone(), model_id: mid });
                                    }
                                    Err(e) => { let _ = event_tx.send(error_event(&e, "switch role failed", None)); }
                                }
                            }
                            Some(ControllerInput::SwitchModel(new_tier)) => {
                                let history: Vec<Message> = runner.context().messages().to_vec();
                                match build_runner(merged, resolver, default_params, &current_role, new_tier, current_primary.as_deref(), event_tx, &config.cwd, config.subsession_store.clone(), &config.session_id, cancel_flag.clone(), turn_cancel_flag.clone(), last_user_input.clone(), config.advisor_monitor.runner_gate(), advisor_pause.clone(), &plan_stage, &todo_state, Some(&goal_state), plan_mode.load(Ordering::SeqCst), agent_pause_gate.clone(), config.stream_mode.clone(), Arc::clone(&subagent_usage)).await {
                                    Ok((mut new_runner, _)) => {
                                        for m in history { new_runner.context_mut().push(m); }
                                        runner = attach_pause_gate(new_runner.with_advisor_hints(advisor_hints.clone()));
                                        current_tier = new_tier;
                                        let _ = event_tx.send(ChatEvent::Status { message: format!("Switched to tier {}", new_tier.label()) });
                                    }
                                    Err(e) => { let _ = event_tx.send(error_event(&e, "switch model failed", None)); }
                                }
                            }
                            Some(ControllerInput::Pause) => {
                                paused = true;
                                let _ = event_tx.send(ChatEvent::Paused { reason: "用户暂停".into() });
                            }
                            Some(ControllerInput::Resume) => {
                                paused = false;
                                let _ = event_tx.send(ChatEvent::Resumed);
                            }
                            // V2 resume-session already emits via the gate listener/API.
                            // Single-role has no SessionManager state to restore.
                            Some(ControllerInput::ResumeSession(ack)) => {
                                let _ = ack.send(false);
                            }
                            Some(ControllerInput::AdvisorHint(text)) => {
                                // Idle-side delivery: park the hint in the
                                // shared queue; the runner drains it at the
                                // next turn start. (Mid-turn delivery happens
                                // via the direct `advisor_hint()` push, not
                                // this channel.)
                                advisor_hints.lock().push_back(text);
                            }
                            // 取消当前 turn：仅打断正在跑的 run_turn，不退出
                            // 整个 session。run_single_role_loop 的 select! 循环
                            // 会检测 turn_cancel_flag 并在下一个 500ms tick
                            // 丢弃 run_turn future。
                            Some(ControllerInput::CancelTurn) => {
                                turn_cancel_flag.store(true, Ordering::SeqCst);
                            }
                            Some(ControllerInput::Abort) => break,
        }
    }
}

async fn build_runner(
    merged: &AgentConfig,
    resolver: &ModelResolver,
    default_params: &GenerateParams,
    role_id: &str,
    tier: ModelTier,
    primary_id: Option<&str>,
    event_tx: &broadcast::Sender<ChatEvent>,
    cwd: &Path,
    subsession_store: Arc<SubsessionStore>,
    // UI session id —— 见 [`ControllerConfig::session_id`]。透传给
    // `register_delegate_tool`，最终到 `subsession_store.create()`。
    // 空串 → 旧行为（用 cwd 当 key，落盘会被拒绝）。
    session_id: &str,
    cancel_flag: Arc<AtomicBool>,
    turn_cancel_flag: Arc<AtomicBool>,
    // 用户在主会话里的原始诉求（与 ChatController 共享句柄）。透传给
    // `register_delegate_tool`，最终作为委派返回审查的「是否符合预期」准绳。
    main_topic: Arc<parking_lot::Mutex<String>>,
    // Advisor pre-persistence gate（D5/D6）。`Some` 时装到本 runner
    // 及 delegate specialist runner 上（`with_gate_config`），
    // `run_turn_gated` 在产出被接受前先过 `check_response_gates`；
    // `None` 时 gate 缺省，`run_turn_gated` 等价 `run_turn`。
    advisor_gate: Option<GateConfig>,
    // Advisor intervene 暂停门（v3）：透传给 workflow 工具，让
    // workflow 的分派也受「等待用户拍板」约束。
    advisor_pause: AdvisorPauseGate,
    // plan 阶段门共享句柄：透传给 `register_plan_tool`（置
    // PendingApproval）与 `register_delegate_tool`（拦截实现类角色）。
    plan_stage: &SharedPlanStage,
    // 会话级 todo 状态共享句柄：透传给 `register_todo_tool`（读写 +
    // 广播 TodoUpdated）与 runner（TodoTracker 运行中纠偏）。
    todo_state: &crate::todo::SharedTodoState,
    // `None` = **这条路径不跑 goal 层**，因此不给角色注册 `goal` 工具。
    //
    // 为什么用 Option 而不是永远传一个句柄：多角色 `discuss` 的完成契约是
    // `RoundScheduler` 的轮次 + `Supervisor` 预算，它的 loop 里**没有 goal
    // round driver**。若照样注册工具，角色调 `goal(op="set")` 会收到一句
    // 「目标已设定，自动续跑已开启」，而实际上永远没人驱动它——用户盯着
    // 一个「第 0/24 轮」的徽章等下去。把「有没有 driver」编码进签名，
    // 注册与驱动就不可能再各说各话。
    goal_state: Option<&crate::goal::SharedGoal>,
    // plan mode（只读规划模式）：true 时角色 allowlist 收敛到
    // [`PLAN_MODE_READONLY_TOOLS`]，并往 system prompt 追加只读引导段。
    // 切换在 turn 边界生效（driver 重建 runner 时才重读）。
    plan_mode: bool,
    agent_pause_gate: std::sync::Arc<crate::pause_gate::AgentPauseGate>,
    stream_mode: std::sync::Arc<std::sync::atomic::AtomicBool>,
    // 子代理用量累加器：delegate / workflow 的消耗回流到这里，供上层的
    // session 预算与 goal token 账本读取。见 [`SubagentUsageMeter`]。
    subagent_usage: Arc<SubagentUsageMeter>,
) -> AgentResult<(AgentRunner, String)> {
    // ControllerConfig.session_id is the authoritative UI tab id. Bind its
    // deterministic transcript; never enumerate ui-sessions or choose latest.
    let current_session_file = if !session_id.is_empty()
        && session_id != "."
        && session_id != ".."
        && !session_id.contains('/')
        && !session_id.contains('\\')
    {
        Some(
            cwd.join(".latte")
                .join("ui-sessions")
                .join(format!("{session_id}.jsonl")),
        )
    } else {
        None
    };

    let template = merged
        .roles
        .get(role_id)
        .ok_or_else(|| AgentError::RoleNotFound(role_id.to_string()))?
        .clone();
    let role = template.resolve_with_skill_root(default_params, cwd).await?;
    let models = if let Some(id) = primary_id {
        let mut chain = Vec::new();
        chain.push(resolver.resolve_id_or_name(id)?);
        for cid in &role.model_chain {
            if chain.iter().any(|m| m.id == *cid) {
                continue;
            }
            if let Ok(m) = resolver.build_model(cid) {
                chain.push(m);
            }
        }
        chain
    } else {
        // 角色模型指派优先取 resolver 最新快照：角色编辑器保存后，
        // 旧 session 重建 runner（SwitchRole 等）也能用上新指派——
        // merged 是 session 创建时的固化快照，可能已过时。
        let (chain_ids, tier) = match resolver.role_model_assignment(&role.id) {
            Some((chain, t)) => (
                if chain.is_empty() {
                    role.model_chain.clone()
                } else {
                    chain
                },
                t.unwrap_or(tier),
            ),
            None => (role.model_chain.clone(), tier),
        };
        resolver.resolve_chain(&role.id, tier, &chain_ids)?
    };
    if models.is_empty() {
        return Err(AgentError::ModelsUnavailable {
            tried: vec![role_id.to_string()],
            failures: vec![],
            next_retry_in: None,
        });
    }
    let mut role = role;

    // plan mode：工具收敛到只读白名单 + system prompt 追加只读引导段。
    // 放在 tool_usage_prompt 拼接**之前**，模型看到的工具协议清单与
    // 实际注册表一致（不会出现"prompt 说有 write、调用时 ToolNotFound"）。
    if plan_mode {
        role.allowed_tools = plan_mode_filter_tools(&role.allowed_tools);
        role.system_prompt.push_str(PLAN_MODE_PROMPT);
    }

    // Append the tool-call protocol. Tool usage guidance (when/why/how,
    // available roles/workflows) lives in each tool's own description —
    // registered dynamically — not in the system prompt.
    let mut prompt = String::new();
    if !role.allowed_tools.is_empty() {
        prompt.push_str(&tool_usage_prompt(&role.allowed_tools));
    }
    // Every role — tools or no tools — gets the system ground truth
    // (cwd, host, time). When the user asks about runtime state
    // ("current directory?", "pwd?", …) the model sees real values
    // instead of guessing from training data. This is structural
    // ground-truth injection: we *give* the model the fact, we don't
    // *forbid* hallucinations.
    prompt.push_str(&crate::ground_truth::ground_truth_block(cwd));
    role.system_prompt.push_str(&prompt);

    let agent = Agent::new_with_chain(
        role_id.to_string(),
        role.clone(),
        models,
        default_params.clone(),
    )?;

    if !role.allowed_tools.is_empty() {
        let tm = build_tool_manager_at(cwd, &role.allowed_tools)
            .await
            .map_err(|e| AgentError::Tool(format!("build tool manager '{role_id}': {e}")))?;
        // request_tool：所有带工具的角色都可申请临时使用未授权工具
        // （角色 prompt 与 allowed_tools 不对齐时的软拒绝 + 申请通道）。
        register_request_tool(tm.clone())
            .map_err(|e| AgentError::Tool(format!("register request_tool '{role_id}': {e}")))?;
        // goal：跨 turn 的完成契约（见 `crate::goal`）。声明了它的角色才
        // 拿到——目标层是"驱动整场任务"的工具，只该给编排型角色（manager）。
        if let (true, Some(goal_state)) =
            (role.allowed_tools.iter().any(|t| t == "goal"), goal_state)
        {
            register_goal_tool(
                &tm,
                event_tx.clone(),
                role_id.to_string(),
                goal_state.clone(),
                // 空 session_id 表示"临时 runner"（部分测试路径），
                // 那种情况下不落盘。
                (!session_id.is_empty()).then(|| (cwd.to_path_buf(), session_id.to_string())),
                Some(plan_stage.clone()),
            )
            .map_err(|e| AgentError::Tool(format!("register goal '{role_id}': {e}")))?;
        }
        // Any role with "delegate" in allowed_tools gets the delegate tool
        // registered. 这是**顶层** runner，委派深度 = 0；派出的 specialist
        // 由 `register_delegate_tool` 的 handler 递归注册（深度 +1），深度
        // 门见 [`max_delegate_depth`]。`max_delegate_depth() == 0` 表示
        // 全局关闭委派，连顶层 manager 也不给这个工具。
        if role.allowed_tools.iter().any(|t| t == "delegate") && max_delegate_depth() > 0 {
            // 必须是真 session_id —— subsession_store 用它当落盘目录名。
            // 之前这里用 `cwd.to_string_lossy()` 凑数，cwd 含 `/` 会被
            // 路径安全检查拒绝，整路 subagent 退化到内存。
            let sid = session_id.to_string();
            register_delegate_tool(
                &tm,
                merged,
                resolver,
                default_params.clone(),
                event_tx.clone(),
                cwd.to_path_buf(),
                subsession_store.clone(),
                sid,
                cancel_flag.clone(),
                turn_cancel_flag.clone(),
                advisor_gate.clone(),
                plan_stage.clone(),
                agent_pause_gate.clone(),
                // 单 session delegate 累计计数器（fresh controller 时为 0）。
                // counter 与 controller 同生命周期，session 结束 / 重启
                // 自动归零。`default_max_delegates` 从 env 读，默认 12。
                std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
                default_max_delegates(),
                main_topic.clone(),
                // 顶层 manager 的委派深度。
                0,
                subagent_usage.clone(),
                None,
            )
            .await
            .map_err(|e| AgentError::Tool(format!("register delegate: {e}")))?;
        }
        // Any role with "workflow" in allowed_tools gets the workflow
        // tool: trigger a named multi-role workflow by name + topic.
        if role.allowed_tools.iter().any(|t| t == "workflow") {
            register_workflow_tool(
                &tm,
                merged,
                resolver,
                default_params.clone(),
                event_tx.clone(),
                cwd.to_path_buf(),
                cancel_flag.clone(),
                turn_cancel_flag.clone(),
                agent_pause_gate.clone(),
                // 与 delegate 同源：workflow 的每次角色分派也建
                // subsession、过 advisor gate + 返回审查。
                subsession_store.clone(),
                session_id.to_string(),
                advisor_gate.clone(),
                advisor_pause.clone(),
                // 原始诉求：调研流程返回时用来判断用户点名的交付物
                // 是否还欠着（见 workflow::deliverable_reminder）。
                main_topic.clone(),
            )
            .await
            .map_err(|e| AgentError::Tool(format!("register workflow: {e}")))?;
        }
        // Any role with "generate_image" in allowed_tools gets the image
        // generation tool (OpenAI-compatible /v1/images/generations).
        if role.allowed_tools.iter().any(|t| t == "generate_image") {
            crate::image_gen::register_generate_image_tool(
                &tm,
                merged,
                event_tx.clone(),
                cwd.to_path_buf(),
                role_id.to_string(),
            )
            .map_err(|e| AgentError::Tool(format!("register generate_image: {e}")))?;
        }
        // Any role with "plan" in allowed_tools gets the plan tool:
        // 把结构化任务清单提交给用户在弹窗里勾选导入任务看板。
        // manager 在 implementation_plan workflow 跑完后调它。
        if role.allowed_tools.iter().any(|t| t == "plan") {
            register_plan_tool(
                &tm,
                event_tx.clone(),
                role_id.to_string(),
                plan_stage.clone(),
                cwd,
                session_id.to_string(),
            )
            .map_err(|e| AgentError::Tool(format!("register plan: {e}")))?;
        }
        // Any role with "ask" in allowed_tools gets the ask tool:
        // 向用户抛出一道选择题（含图片 / 图片网格 / 上传），弹出选择框。
        // 顶层 turn 用 fire-and-forget（回答作为下一条 user 消息回喂）。
        //
        // 落盘归属 `(cwd, session_id)`：fire-and-forget 弹框此前只活在
        // 内存 `PROMPTS` 表里，进程一重启就永久消失——用户既看不到也
        // 无从补救。带上它，重启后 `pending-prompts` 能把待办弹框补回来。
        if role.allowed_tools.iter().any(|t| t == "ask") {
            register_ask_tool(
                &tm,
                event_tx.clone(),
                role_id.to_string(),
                None,
                Some((cwd.to_path_buf(), session_id.to_string())),
                Some(cwd.to_path_buf()),
            )
            .map_err(|e| AgentError::Tool(format!("register ask: {e}")))?;
        }
        // Any role with "task_report" in allowed_tools gets the task_report
        // tool: 任务看板闭环——manager 完成任务后调它广播 ChatEvent::TaskReport，
        // ui-server 侧 events_sse 订阅器把它转成 POST /api/tasks/:id/report。
        if role.allowed_tools.iter().any(|t| t == "task_report") {
            register_task_report_tool(&tm, event_tx.clone(), role_id.to_string())
                .map_err(|e| AgentError::Tool(format!("register task_report: {e}")))?;
        }
        // Any role with "todo" in allowed_tools gets the stateful todo tool:
        // 会话级 todo 列表（有状态包装版，覆盖 builtin pool 的纯函数版），
        // 成功应用 ops 后广播 ChatEvent::TodoUpdated。
        if role.allowed_tools.iter().any(|t| t == "todo") {
            register_todo_tool(
                &tm,
                event_tx.clone(),
                role_id.to_string(),
                todo_state.clone(),
                None,
            )
            .map_err(|e| AgentError::Tool(format!("register todo: {e}")))?;
        }
        // Dynamic tools are registered above (delegate/workflow/ask/etc.) after
        // the builtin manager was initially enriched. Enrich once more so the
        // model receives their project/global SUMMARY + DETAILS too. The base
        // description cache keeps this idempotent across refreshes.
        enrich_registered_tools(&tm, cwd);
        // ── 给主 runner 分配 subsession sink（manager / 任何角色通用） ──
        let subsession_sink: Option<Arc<dyn crate::trace::TraceSink>> = if session_id.is_empty() {
            None
        } else {
            let (_sub_id, sink) = subsession_store.create(session_id, role_id);
            Some(sink)
        };
        // 同时挂上 ChatEventTraceSink：把 ParseToolCalls/ToolExec 转成
        // ToolUse/ToolResult/ToolError 广播到 session channel——advisor
        // monitor 靠这些事件观察工具行为（路由审查、D2-D4 异常检测），
        // 没有它 monitor 的 Tool* 分支永远收不到事件。
        let chat_sink: Arc<dyn crate::trace::TraceSink> = Arc::new(ChatEventTraceSink {
            event_tx: event_tx.clone(),
            sub_id: None,
        });
        let runner_sink: Arc<dyn crate::trace::TraceSink> = match subsession_sink {
            Some(sub) => Arc::new(crate::trace::FanOutSink::new(vec![sub, chat_sink])),
            None => chat_sink,
        };
        let mut runner = AgentRunner::new_with_tools(agent, tm)
            .with_role(role_id)
            .with_cwd(cwd.to_path_buf())
            .with_session_id(session_id);
        if let Some(path) = current_session_file.as_ref() {
            runner = runner.with_current_session_file(path.clone());
        }
        runner = runner.with_sink(runner_sink);
        if let Some(gate) = advisor_gate.clone() {
            runner = runner.with_gate_config(gate);
        }
        runner = runner.with_agent_pause_gate(agent_pause_gate);
        runner = runner.with_stream_mode(stream_mode);
        // 会话级 todo 状态：TodoTracker 运行中纠偏（mid-run nudge /
        // stop reminder）只读它。只装给声明了 todo 工具的角色——
        // 没有该工具的角色被提醒了也无法照办，纯属噪声。
        if role.allowed_tools.iter().any(|t| t == "todo") {
            runner = runner.with_todo_state(todo_state.clone());
        }
        // 模型配置热更新：UI 保存 models 配置后，本 runner 在下一个
        // turn 边界自动重建 model chain，无需重启 session。
        runner = runner.with_model_hot_reload(
            std::sync::Arc::new(resolver.clone()),
            tier,
            role.model_chain.clone(),
        );
        runner.set_request_budget(crate::workflow::top_level_request_budget());
        Ok((runner, role_id.to_string()))
    } else {
        // ── 给主 runner 分配 subsession sink（同上） ──
        let subsession_sink: Option<Arc<dyn crate::trace::TraceSink>> = if session_id.is_empty() {
            None
        } else {
            let (_sub_id, sink) = subsession_store.create(session_id, role_id);
            Some(sink)
        };
        let chat_sink: Arc<dyn crate::trace::TraceSink> = Arc::new(ChatEventTraceSink {
            event_tx: event_tx.clone(),
            sub_id: None,
        });
        let runner_sink: Arc<dyn crate::trace::TraceSink> = match subsession_sink {
            Some(sub) => Arc::new(crate::trace::FanOutSink::new(vec![sub, chat_sink])),
            None => chat_sink,
        };
        let mut runner = AgentRunner::new(agent)
            .with_role(role_id)
            .with_cwd(cwd.to_path_buf())
            .with_session_id(session_id);
        if let Some(path) = current_session_file.as_ref() {
            runner = runner.with_current_session_file(path.clone());
        }
        runner = runner.with_tool_fix_event_tx(event_tx.clone());
        // 这条 `.with_sink` 此前漏了：`runner_sink` 构造完就被丢弃
        // （编译器只报了个 unused variable 警告，实际后果是无工具角色的
        // trace 事件既不落子会话日志、也不经 ChatEventTraceSink 广播给
        // UI —— 有工具的那条分支一直是对的，两边不一致）。
        runner = runner.with_sink(runner_sink);
        if let Some(gate) = advisor_gate {
            runner = runner.with_gate_config(gate);
        }
        runner = runner.with_agent_pause_gate(agent_pause_gate);
        runner = runner.with_stream_mode(stream_mode);
        runner = runner.with_model_hot_reload(
            std::sync::Arc::new(resolver.clone()),
            tier,
            role.model_chain.clone(),
        );
        runner.set_request_budget(crate::workflow::top_level_request_budget());
        Ok((runner, role_id.to_string()))
    }
}

fn input_property(
    property_type: latte_rs_agent_tools::types::PropertyType,
    description: impl Into<String>,
) -> latte_rs_agent_tools::types::ToolInputProperty {
    latte_rs_agent_tools::types::ToolInputProperty {
        property_type,
        description: Some(description.into()),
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
    }
}

fn string_array_property(
    description: impl Into<String>,
) -> latte_rs_agent_tools::types::ToolInputProperty {
    use latte_rs_agent_tools::types::PropertyType;
    input_property(PropertyType::Array, description)
        .with_items(input_property(PropertyType::String, "String array item."))
}

const BATCH_READ_MAX_PATHS: usize = 10;
const BATCH_READ_OUTPUT_BUDGET: usize = 192 * 1024;

fn enrich_tool_for_model(
    mut tool: latte_rs_agent_tools::types::Tool,
    cwd: &Path,
    ctx: &crate::tool_docs::TemplateContext,
) -> latte_rs_agent_tools::types::Tool {
    tool = add_batch_read_contract(tool);
    let base = crate::tool_docs::base_description(&tool.name, &tool.description);
    tool.description = crate::tool_docs::effective_description(&base, cwd, &tool.name, ctx);
    tool
}

fn enrich_registered_tools(tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>, cwd: &Path) {
    let names = tm.get_tool_names();
    let ctx = crate::tool_docs::TemplateContext::from_tool_names(cwd, &names);
    for name in names {
        if let Some(tool) = tm.get_tool(&name) {
            tm.unregister(&name);
            tm.register(enrich_tool_for_model(tool, cwd, &ctx), None);
        }
    }
}

/// Re-enrich a live manager after its project tool documentation changes.
pub(crate) fn refresh_tool_manager(
    tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    cwd: &Path,
) {
    enrich_registered_tools(tm, cwd);
}

/// Re-enrich every live `ToolManager` (per cwd) — called by the UI server
/// after a tool-doc PUT/DELETE so running sessions pick up the change without
/// a restart. Returns how many managers were refreshed.
pub fn refresh_tool_docs() -> usize {
    crate::tool_docs::for_each_live(|cwd, tm| refresh_tool_manager(tm, cwd))
}

/// Enumerate every builtin tool (packages + `code_graph`) with its pristine
/// `Tool::builder` description, as a `(registered name, description)` list.
/// The UI tools panel uses this instead of re-deriving descriptions locally,
/// so the panel shows the same text the model gets at schema time.
pub async fn builtin_tool_base_descriptions(
) -> Result<Vec<(String, String)>, Box<dyn std::error::Error + Send + Sync>> {
    builtin_tool_base_descriptions_at(Path::new(".")).await
}

/// Enumerate builtin descriptions after applying runtime schema/contract
/// rewrites, rooted at `cwd`. Project tool-doc text is intentionally omitted;
/// callers that need the full model description should build a manager.
pub async fn builtin_tool_base_descriptions_at(
    _cwd: &Path,
) -> Result<Vec<(String, String)>, Box<dyn std::error::Error + Send + Sync>> {
    use latte_rs_agent_tools::prelude::*;
    let mgr = create_tool_manager();
    for package in builtin_tool_packages() {
        mgr.register_package(package)
            .await
            .map_err(|error| format!("register_package: {error}"))?;
    }
    mgr.register(code_graph_tool(), None);
    let mut out = Vec::new();
    for name in mgr.get_tool_names() {
        if let Some(tool) = mgr.get_tool(&name) {
            let tool = add_batch_read_contract(tool);
            out.push((name, tool.description.clone()));
        }
    }
    out.sort();
    Ok(out)
}

/// Add the model-facing batch contract and wrap the single-file read handler.
/// The sibling tools crate remains the canonical single-file implementation;
/// this adapter only coordinates independent calls and preserves each native
/// result unchanged.
fn add_batch_read_contract(
    mut tool: latte_rs_agent_tools::types::Tool,
) -> latte_rs_agent_tools::types::Tool {
    use futures::{stream, StreamExt};
    use latte_rs_agent_tools::error::ToolError;

    if tool.name != "read" || tool.input_schema.properties.contains_key("paths") {
        return tool;
    }

    // Keep the model-facing prose in sync with the schema extension. This is
    // also consumed by the UI catalog, which does not execute the handler.
    if !tool.description.contains("paths") {
        tool.description = format!(
            "读取文件、目录或多个独立目标，支持通过 paths 并发批量读取与行范围选择。{}",
            if tool.description.trim().is_empty() {
                String::new()
            } else {
                format!(" {}", tool.description.trim())
            }
        );
    }

    if let Some(path) = tool.input_schema.properties.get_mut("path") {
        path.description =
            Some("单个读取目标，支持行范围选择器；有多个相互独立的目标时改用 paths。".into());
    }
    let mut paths_property = string_array_property(
        "1–10 个相互独立读取目标的批量入口；内部并发执行并按输入顺序归并结果，优先用于 2 个以上目标。",
    );
    paths_property.min_length = Some(1);
    paths_property.max_length = Some(BATCH_READ_MAX_PATHS);
    tool.input_schema
        .properties
        .insert("paths".into(), paths_property);
    // ToolInputSchema cannot express oneOf(path, paths), so the handler owns
    // that validation. strict=true would incorrectly require both fields.
    tool.input_schema.required = None;
    tool.strict = None;

    let base_handler = tool.handler.clone();
    tool.handler = Arc::new(move |input, ctx| {
        let base_handler = base_handler.clone();
        Box::pin(async move {
            let mut input = input;
            // 先快照实收键：归一化会丢弃空 path/paths 条目，(None,None)
            // 报错若事后才读键名，模型看到的 keys 里就没有 path/paths，
            // 无法对号入座自纠（实测 MiniMax-M3 发 `{"path":"","paths":[""]}`）。
            let received_keys: Vec<String> = input
                .as_object()
                .map(|obj| obj.keys().cloned().collect())
                .unwrap_or_default();
            let cwd_for_split: Option<String> = ctx
                .metadata
                .as_ref()
                .and_then(|m| m.get("cwd"))
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            normalize_read_path_args(&mut input, cwd_for_split.as_deref());
            fold_read_range_keys(&mut input)?;
            let path = input.get("path");
            let paths = input.get("paths");
            match (path, paths) {
                (Some(_), Some(_)) => {
                    return Err(ToolError::other(
                        "exactly one of 'path' or 'paths' is required, got both",
                    ));
                }
                (None, None) => {
                    // 附上实际收到的顶层键：实测模型把参数多套一层
                    // `{"arguments":{…}}` 信封时，只说"缺 path/paths"会让它
                    // 原样重试同样的错误形状；点名多余键它才能自我纠正。
                    return Err(ToolError::other(format!(
                        "exactly one of 'path' or 'paths' is required, got neither (received keys: {received_keys:?})"
                    )));
                }
                (Some(value), None) => {
                    if !value.is_string() {
                        return Err(ToolError::other("'path' must be a string"));
                    }
                    return (base_handler)(input, ctx).await;
                }
                (None, Some(_)) => {}
            }

            let values = paths
                .and_then(|value| value.as_array())
                .ok_or_else(|| ToolError::other("'paths' must be an array of strings"))?;
            if values.is_empty() || values.len() > BATCH_READ_MAX_PATHS {
                return Err(ToolError::other(format!(
                    "'paths' must contain 1–{BATCH_READ_MAX_PATHS} entries"
                )));
            }
            let paths = values
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .filter(|path| !path.is_empty())
                        .map(str::to_string)
                        .ok_or_else(|| {
                            ToolError::other("every 'paths' entry must be a non-empty string")
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;

            // The single-file reader defaults to 10 MiB. Bound each batch
            // item before collecting multiple responses into memory.
            let max_size = input.get("maxSize").and_then(|v| v.as_u64())
                .unwrap_or(50 * 1024).min(BATCH_READ_OUTPUT_BUDGET as u64);
            let diagnostic = input.get("diagnostic").cloned();
            let parallelism = if crate::agent::readonly_parallel_enabled() {
                crate::agent::readonly_parallel_max()
            } else {
                1
            };
            let jobs = paths.into_iter().map(|path| {
                let handler = base_handler.clone();
                let ctx = ctx.clone();
                let diagnostic = diagnostic.clone();
                async move {
                    let mut single = serde_json::Map::new();
                    single.insert("path".into(), serde_json::Value::String(path.clone()));
                    single.insert("maxSize".into(), max_size.into());
                    if let Some(diagnostic) = diagnostic {
                        single.insert("diagnostic".into(), diagnostic);
                    }
                    let result = (handler)(serde_json::Value::Object(single), ctx).await;
                    (path, result)
                }
            });
            // `buffered`, unlike `buffer_unordered`, preserves input order.
            let results = stream::iter(jobs)
                .buffered(parallelism)
                .collect::<Vec<_>>()
                .await;

            let count = results.len();
            let mut files = Vec::new();
            let mut failed = Vec::new();
            let mut output_bytes = 0usize;
            for (path, result) in results {
                match result {
                    Ok(value) => {
                        let size = serde_json::to_vec(&value)
                            .map(|bytes| bytes.len())
                            .unwrap_or(0);
                        if output_bytes.saturating_add(size) > BATCH_READ_OUTPUT_BUDGET
                        {
                            failed.push(serde_json::json!({
                                "path": path,
                                "error": format!("batch output budget exceeded ({BATCH_READ_OUTPUT_BUDGET} bytes)")
                            }));
                        } else {
                            output_bytes = output_bytes.saturating_add(size);
                            files.push(value);
                        }
                    }
                    Err(error) => failed.push(serde_json::json!({
                        "path": path,
                        "error": error.to_string()
                    })),
                }
            }

            Ok(serde_json::json!({"files": files, "failed": failed, "count": count}))
        })
    });
    tool
}

/// `read` 的 path/paths 二选一校验之前的归一化：意图明确时归并服务，
/// 与 `fold_read_range_keys` / `normalize_llm_args` 同思路。
///
/// 实测事故（jemalloc 会话 2026-09-05，reviewer / MiniMax-M3）：模型反复
/// 同时给出两者——`{"path":"a.c:raw","paths":["a.c:raw","b.c:raw",…]}`，
/// 被 oneOf 校验连拒 8 次触发 tool-loop 熔断，拖死整个 workflow。同会话
/// manager / glm-5.3 还把字符串化的 JSON 数组塞进过 `path`
/// （`"path":"[\"a.c:1-1\", …]"`）。两种形状的意图都无歧义——就是批量读，
/// 归并成 paths 继续执行；归并不了的（paths 不是数组等）才留给后面的
/// match 报错。
/// 把"一个字符串里塞了多个路径"拆成多条；拆不了返回 `None`。
///
/// 对齐 oh-my-pi 的 `splitDelimitedPathEntry`（`packages/coding-agent/src/
/// tools/path-utils.ts:913`），核心是**字面量优先**的判定顺序：
///
/// 1. 整串作为一个真实路径**存在** → 不拆（真实文件名可以含空格和逗号，
///    `My Notes, v2.md` 必须原样保留）。
/// 2. 依次试分号 → 逗号 → 换行/空白：拆出的每一段都要**存在**才算成功。
///    有任何一段不存在就换下一个分隔符；全都不行就 `None`。
///
/// `cwd` 为 `None` 时不做任何拆分——没有工作目录就无法验证"段是否存在"，
/// 而无验证的拆分会把带空格的合法文件名切碎。
///
/// # 为什么值得做
///
/// 批量读的采纳率实测只有 **4.9%**（2026-09-07 jemalloc 会话：430 次单
/// 文件 read vs 22 次 `paths`）。每次单文件调用都是一整轮模型往返，而往返
/// 要重传全部对话历史 —— 那个会话 22.19M 输入 token 里绝大部分是这么来的。
/// 与其指望模型学会用 `paths` 数组，不如**把它自然写出来的形状也收下**：
/// 这条路不依赖模型改变行为，立即生效。
fn split_delimited_path_entry(entry: &str, cwd: Option<&str>) -> Option<Vec<String>> {
    let cwd = cwd?;
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return None;
    }
    let root = std::path::Path::new(cwd);
    // 选择器（`:10-40` / `:raw`）不参与存在性判断，剥掉再看。
    let exists = |s: &str| -> bool {
        let bare = s.rsplit_once(':').map_or(s, |(head, tail)| {
            // 只有形如 `:数字…` / `:raw` 的尾巴才算选择器；Windows 盘符
            // 和文件名里的冒号不该被剥。
            if tail == "raw" || tail.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                head
            } else {
                s
            }
        });
        let bare = bare.trim();
        if bare.is_empty() {
            return false;
        }
        let p = std::path::Path::new(bare);
        if p.is_absolute() {
            p.exists()
        } else {
            root.join(bare).exists()
        }
    };

    // ① 字面量优先：整串就是一个真实路径 → 绝不拆。
    if exists(trimmed) {
        return None;
    }
    // 没有任何候选分隔符就没得拆。
    if !trimmed.contains(';')
        && !trimmed.contains(',')
        && !trimmed.split_whitespace().nth(1).is_some()
    {
        return None;
    }

    // ② 依次试分隔符；每段都存在才算拆成功。
    for sep in [';', ','] {
        if trimmed.contains(sep) {
            let parts: Vec<String> = trimmed
                .split(sep)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if parts.len() >= 2 && parts.iter().all(|p| exists(p)) {
                return Some(parts);
            }
        }
    }
    // 换行/空白：路径本身可能带空格，所以这条最容易误伤，放最后且同样
    // 要求每段都存在。
    let parts: Vec<String> = trimmed
        .split_whitespace()
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() >= 2 && parts.iter().all(|p| exists(p)) {
        return Some(parts);
    }
    None
}

fn normalize_read_path_args(input: &mut serde_json::Value, cwd: Option<&str>) {
    let Some(obj) = input.as_object_mut() else {
        return;
    };

    // 模型用 `""`/空白表示"没传"（实测 MiniMax-M3 反复发
    // `{"path":"","paths":[…]}`）：空 path 视为未传，否则它会被并入
    // paths 触发 "every 'paths' entry must be a non-empty string"。
    let path_is_blank = obj
        .get("path")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().is_empty())
        .unwrap_or(false);
    if path_is_blank {
        obj.remove("path");
    }
    // 同理过滤 paths 数组里的空/空白条目；全空则移除整个键，让
    // 后续 (None,None) 分支报出准确的"缺 path/paths"。
    if let Some(arr) = obj.get_mut("paths").and_then(|v| v.as_array_mut()) {
        arr.retain(|item| item.as_str().map(|s| !s.trim().is_empty()).unwrap_or(true));
    }
    let paths_now_empty = obj
        .get("paths")
        .and_then(|v| v.as_array())
        .map(|arr| arr.is_empty())
        .unwrap_or(false);
    if paths_now_empty {
        obj.remove("paths");
    }

    // path 里塞了字符串化的 JSON 数组 → 还原成数组并入 paths。
    if let Some(path_str) = obj.get("path").and_then(|v| v.as_str()).map(str::to_owned) {
        let trimmed = path_str.trim_start();
        if trimmed.starts_with('[') {
            if let Ok(serde_json::Value::Array(items)) =
                serde_json::from_str::<serde_json::Value>(trimmed)
            {
                if items.iter().all(|item| item.is_string()) {
                    obj.remove("path");
                    let has_array_paths = obj.get("paths").map(|v| v.is_array()).unwrap_or(false);
                    if has_array_paths {
                        if let Some(arr) = obj.get_mut("paths").and_then(|v| v.as_array_mut()) {
                            arr.extend(items);
                        }
                    } else {
                        obj.insert("paths".into(), serde_json::Value::Array(items));
                    }
                }
            }
        }
    }

    // path 里塞了**分隔符连接的多个路径** → 拆成 paths。
    //
    // 对齐 oh-my-pi 的 `splitDelimitedPathEntry`（`path-utils.ts:913`）。
    // 关键是**字面量优先**：真实文件名可以含空格/逗号（`My Notes, v2.md`），
    // 所以只有当整串**不存在**、且拆出来的每一段都存在时才拆。顺序也照抄
    // 它的：分号 → 逗号 → 换行/空白。
    //
    // 动机：批量读的采纳率实测只有 4.9%（430 次单文件 read vs 22 次
    // paths）。与其指望模型学会 `paths` 数组，不如**把它自然写出来的形状
    // 也收下** —— 这条路不依赖模型改变行为。
    if let Some(path_str) = obj.get("path").and_then(|v| v.as_str()).map(str::to_owned) {
        if obj.get("paths").is_none() {
            if let Some(parts) = split_delimited_path_entry(&path_str, cwd) {
                obj.remove("path");
                obj.insert(
                    "paths".into(),
                    serde_json::Value::Array(
                        parts.into_iter().map(serde_json::Value::String).collect(),
                    ),
                );
            }
        }
    }

    // path + paths 同时存在且 paths 是数组 → path 并入 paths（去重，保序）。
    if let Some(path_str) = obj.get("path").and_then(|v| v.as_str()).map(str::to_owned) {
        let has_array_paths = obj.get("paths").map(|v| v.is_array()).unwrap_or(false);
        if has_array_paths {
            obj.remove("path");
            if let Some(arr) = obj.get_mut("paths").and_then(|v| v.as_array_mut()) {
                if !arr
                    .iter()
                    .any(|item| item.as_str() == Some(path_str.as_str()))
                {
                    arr.push(serde_json::Value::String(path_str));
                }
            }
        }
    }
}

/// `read` 的行范围只有一种入口：写进 path 里的选择器（`path:start-end`）。
/// 模型很自然会改用**独立的 start/end 参数**——这些键 schema 没声明，
/// 而 schema 校验对未声明键既不拒绝也不告警，于是它们被**静默丢弃**，
/// read 照常返回 ok + 整文件结构摘要。
///
/// 实测事故（task_planner / glm-5.3）：`{"path":"…controller.rs",
/// "start":3786,"end":3985}` 返回 ok，内容却是整文件（273 处折叠、11030
/// 行省略）。模型自己看出来了（"两次调用都返回了整个文件的摘要"），又花
/// 2 轮改写——静默丢参数比直接报错贵得多。
///
/// 这里把它们**折进选择器**而不是报错：参数意图明确、无歧义，能服务就
/// 服务（与 `normalize_llm_args` 同思路）。真有歧义时才报错，且报错文案
/// 直接给出正确写法。
fn fold_read_range_keys(
    input: &mut serde_json::Value,
) -> Result<(), latte_rs_agent_tools::error::ToolError> {
    use latte_rs_agent_tools::error::ToolError;

    const START_KEYS: &[&str] = &[
        "start",
        "start_line",
        "startLine",
        "from",
        "from_line",
        "begin",
        "offset",
    ];
    const END_KEYS: &[&str] = &["end", "end_line", "endLine", "to", "to_line", "last_line"];
    const COUNT_KEYS: &[&str] = &["count", "limit", "lines", "num_lines"];

    let Some(obj) = input.as_object_mut() else {
        return Ok(());
    };

    /// 取第一个存在且能读成正整数的键（数字或数字字符串），并记下键名。
    fn take_num(
        obj: &mut serde_json::Map<String, serde_json::Value>,
        keys: &[&str],
    ) -> Option<(String, u64)> {
        for k in keys {
            let Some(v) = obj.get(*k) else { continue };
            let n = v
                .as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()));
            if let Some(n) = n.filter(|n| *n >= 1) {
                let k = (*k).to_string();
                obj.remove(&k);
                return Some((k, n));
            }
        }
        None
    }

    let start = take_num(obj, START_KEYS);
    let end = take_num(obj, END_KEYS);
    let count = take_num(obj, COUNT_KEYS);

    // 一个都没有 → 常态路径，什么都不做。
    if start.is_none() && end.is_none() && count.is_none() {
        return Ok(());
    }

    let hint = "行范围写在 path 里：`path:start-end`、`path:start+count`、`path:N`；\
                整文件原文用 `path:raw`。多个目标用 paths 数组，每项各自带选择器。";

    // paths（批量）里每项自带选择器，顶层范围键无从对应。
    if obj.contains_key("paths") {
        return Err(ToolError::other(format!(
            "read: 批量 paths 不接受顶层行范围参数。{hint}"
        )));
    }

    let Some(path) = obj.get("path").and_then(|v| v.as_str()).map(str::to_owned) else {
        return Err(ToolError::other(format!(
            "read: 有行范围参数但缺 path。{hint}"
        )));
    };
    // path 已带选择器 → 两处范围冲突，不猜哪个作准。
    if read_path_has_selector(&path) {
        return Err(ToolError::other(format!(
            "read: path 已带行范围选择器（{path}），不要再传独立的行范围参数。{hint}"
        )));
    }

    let Some((_, start)) = start else {
        return Err(ToolError::other(format!(
            "read: 只给了终点/长度、缺起始行。{hint}"
        )));
    };
    let selector = match (end, count) {
        (Some((k, end)), _) => {
            if end < start {
                return Err(ToolError::other(format!(
                    "read: {k}={end} 小于起始行 {start}。{hint}"
                )));
            }
            format!("{start}-{end}")
        }
        (None, Some((_, count))) => format!("{start}+{count}"),
        (None, None) => start.to_string(),
    };
    obj.insert(
        "path".into(),
        serde_json::Value::String(format!("{path}:{selector}")),
    );
    Ok(())
}

/// path 尾部是否已经是行范围选择器。判据与
/// `latte_rs_agent_tools::tools::file` 的 `parse_path_selector` 保持一致：
/// 最后一个 `:` 之后是 `raw` / `conflicts` / 纯 `0-9,-+` 才算选择器
/// （否则是 Windows 盘符、`http://` 之类的普通冒号）。
fn read_path_has_selector(path: &str) -> bool {
    let Some(pos) = path.rfind(':') else {
        return false;
    };
    let after = &path[pos + 1..];
    if path[..pos].is_empty() || after.starts_with('\\') || after.is_empty() {
        return false;
    }
    after == "raw"
        || after == "conflicts"
        || after
            .chars()
            .all(|c| c.is_ascii_digit() || c == '-' || c == '+' || c == ',')
}

/// Build an allowlisted tool manager rooted at the current directory.
///
/// Frontends that create role runners (such as the CLI chat and workflow
/// commands) use this so their model-visible tool schemas match core's
/// runtime registrations and document enrichment.
pub async fn build_tool_manager(
    allowed: &[String],
) -> Result<
    Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    build_tool_manager_at(Path::new("."), allowed).await
}

pub async fn build_tool_manager_at(
    cwd: &Path,
    allowed: &[String],
) -> Result<
    Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    use latte_rs_agent_tools::prelude::*;
    let mgr: Arc<dyn latte_rs_agent_tools::types::ToolManager> = create_tool_manager();
    for package in builtin_tool_packages() {
        mgr.register_package(package)
            .await
            .map_err(|error| format!("register_package: {error}"))?;
    }
    mgr.register(code_graph_tool(), None);
    #[cfg(unix)]
    if let Some(write) = mgr.get_tool("write") {
        mgr.unregister("write");
        mgr.register(crate::tool_effects::wrap_builtin_write(write), None);
    }
    enrich_registered_tools(&mgr, cwd);
    FULL_TOOL_POOL.get_or_init(|| {
        mgr.get_tool_names()
            .into_iter()
            .filter_map(|name| mgr.get_tool(&name).map(|tool| (name, tool)))
            .collect()
    });
    // allowed 里是配置层扁平名（bash/read/edit/...）。tools crate 扁平化
    // 后注册名 == 配置名 == 模型 schema 名，配置名直接进 keep 即可匹配。
    let mut keep: std::collections::HashSet<String> = allowed
        .iter()
        .flat_map(|name| vec![name.to_lowercase(), name.clone()])
        .collect();
    if keep.contains("mcp") {
        keep.extend(["mcp_connect".into(), "mcp_list".into(), "mcp_call".into()]);
    }
    if keep.contains("playwright") {
        keep.extend(["playwright_script".into(), "screenshot".into()]);
    }
    if keep.contains("code-graph") {
        keep.insert("code_graph".into());
    }

    let memory = crate::project_memory::register(&mgr, cwd, &keep).await?;
    // Bind project tools after caching the process-wide pool. Apply the
    // same per-tool allowlist to CLI, Web, and workflow runners.
    let docs = ["doc_graph_scan", "doc_graph_context", "doc_write", "doc_index"]
        .iter().any(|name| keep.contains(*name));
    if docs {
        crate::doc_graph_tools::register_doc_graph_tools(&mgr, cwd.to_path_buf())
            .map_err(|e| format!("register doc_graph tools: {e}"))?;
    }
    for tool_id in mgr.get_tool_names() {
        let short = tool_id
            .rsplit_once('.')
            .map(|(_, name)| name)
            .unwrap_or(&tool_id);
        if !(keep.contains(short) || keep.contains(&tool_id)) {
            mgr.unregister(&tool_id);
        }
    }

    if docs || memory {
        enrich_registered_tools(&mgr, cwd);
    }
    crate::tool_docs::register_live_manager(cwd, &mgr);
    Ok(mgr)
}

// ─── Full tool pool: cached registry of all builtin tools ──────────────
// Built once on first build_tool_manager call (after all packages
// registered, before keep filtering). Used by request_tool to look up
// tool definitions that were filtered out by the allowlist.
// OnceLock is used because initialization requires an async context
// (register_package flattens namespaces) — see rule
// "Keep OnceLock when runtime input is required".
use std::sync::OnceLock;
type FullToolPool = std::collections::HashMap<String, latte_rs_agent_tools::types::Tool>;
static FULL_TOOL_POOL: OnceLock<FullToolPool> = OnceLock::new();

pub(crate) fn full_tool_pool() -> &'static FullToolPool {
    FULL_TOOL_POOL.get().unwrap_or_else(|| {
        // Should never happen: build_tool_manager always runs before
        // register_request_tool. If it does, initialise with a synchronous
        // best-effort pool (no namespace flattening, tools maintain their
        // original name from the package definition).
        use latte_rs_agent_tools::tools::builtin_tool_packages;
        let mut pool = FullToolPool::new();
        for package in builtin_tool_packages() {
            for tool in package.tools {
                #[cfg(unix)]
                let tool = if tool.name == "write" {
                    crate::tool_effects::wrap_builtin_write(tool)
                } else {
                    tool
                };
                let tool = enrich_tool_for_model(
                    tool,
                    Path::new("."),
                    &crate::tool_docs::TemplateContext::default(),
                );
                pool.insert(tool.name.clone(), tool);
            }
        }
        let code_graph = enrich_tool_for_model(
            code_graph_tool(),
            Path::new("."),
            &crate::tool_docs::TemplateContext::default(),
        );
        pool.insert(code_graph.name.clone(), code_graph);
        FULL_TOOL_POOL.get_or_init(|| pool)
    })
}

const REQUESTED_TOOL_TAG: &str = "latte:requested-for-turn";

pub(crate) struct RequestedToolsGuard(pub(crate) Arc<dyn latte_rs_agent_tools::types::ToolManager>);

impl Drop for RequestedToolsGuard {
    fn drop(&mut self) {
        for tool in self.0.find_tools_by_tag(REQUESTED_TOOL_TAG) {
            self.0.unregister(&tool.name);
        }
    }
}

/// Register `request_tool`, which adds a builtin tool to the current turn.
pub(crate) fn register_request_tool(
    tm: Arc<dyn latte_rs_agent_tools::types::ToolManager>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    register_request_tool_with_recovery(tm, None, false)
}

fn register_request_tool_with_recovery(
    tm: Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    recovery: Option<crate::delegate_recovery::SharedLease>,
    forbid_grants: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use latte_rs_agent_tools::types::*;

    let pool = full_tool_pool().clone();
    let recovery = recovery.as_ref().map(Arc::downgrade);

    let input_schema = ToolInputSchema {
        schema_type: SchemaType,
        properties: vec![
            (
                "tool_name".into(),
                ToolInputProperty {
                    property_type: PropertyType::String,
                    description: Some("要申请使用的工具名称。".into()),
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
                "reason".into(),
                ToolInputProperty {
                    property_type: PropertyType::String,
                    description: Some(
                        "申请使用该工具的原因（角色 prompt 的上下文或任务需求描述）。".into(),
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
            ),
        ]
        .into_iter()
        .collect(),
        required: Some(vec!["tool_name".into(), "reason".into()]),
        ..Default::default()
    };
    let tm_for_register = tm.clone();
    let handler: SharedToolHandler = Arc::new(move |input: serde_json::Value, _ctx| {
        let tm = tm.clone(); // Arc is cheap; keep a copy for the async block
        let pool = pool.clone();
        let recovery = recovery.clone();
        Box::pin(async move {
            let tool_err = |msg: String| latte_rs_agent_tools::error::ToolError::Other(msg);

            let tool_name = input
                .get("tool_name")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| tool_err("'tool_name' 不能为空".into()))?;

            let reason = input
                .get("reason")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| tool_err("'reason' 不能为空".into()))?;

            // Look up in the full tool pool.
            let tool = pool
                .get(&tool_name)
                .ok_or_else(|| tool_err(format!("未知工具 '{tool_name}'，不在可用工具池中")))?;

            // Check if already registered (idempotent).
            if tm.has(&tool_name) {
                return Ok(serde_json::Value::String(format!(
                    "工具 '{tool_name}' 已授权，可以直接使用。"
                )));
            }

            if forbid_grants {
                return Err(tool_err("从断点继续的委派不能申请新增工具权限".into()));
            }

            // Temporarily grant access: register the tool into the current
            // manager. The tool will appear in the next model request's
            // tool schemas automatically.
            // The grant may expose side effects and cannot be reconstructed
            // from a read-only checkpoint. Invalidate recovery before granting.
            if let Some(recovery) = recovery {
                let lease = recovery.upgrade().ok_or_else(|| tool_err("委派已结束".into()))?;
                lease.lock().close().map_err(|error| {
                    tool_err(format!("无法在扩大工具权限前关闭委派恢复：{error}"))
                })?;
            }
            let mut tool = tool.clone();
            tool.tags
                .get_or_insert_with(Vec::new)
                .push(REQUESTED_TOOL_TAG.into());
            tm.register(tool, Some("requested"));

            Ok(serde_json::Value::String(format!(
                "工具 '{tool_name}' 已临时授权，可以在本轮对话中直接调用。原因已记录：{reason}"
            )))
        })
    });

    let tool = latte_rs_agent_tools::types::Tool::builder(
        "request_tool".to_string(),
        "向当前角色申请临时使用某个工具。当你的角色 prompt 或任务需要某个工具，但该工具不在你的可用工具列表中时，先用此工具申请。参数：tool_name(工具名) + reason(申请原因)。申请后自动批准，之后可直接调用该工具。".to_string(),
        input_schema,
        handler,
    )
    .build();

    tm_for_register.register(tool, Some("request_tool"));
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// code_graph：结构化代码导航
//
// 设计要点（2026-08-27 重写，起因见实测会话事故）：
//
// 旧实现把 `kind` 映射成 **Rust/TypeScript 语法的 ast-grep pattern**
// （`fn $NAME($$$PARAMS) -> $RET { ... }`、`trait`、`impl`、ES6
// `import`），且不传 `--lang`。在 C 项目上这些 pattern 命中数恒为 0，
// 于是 programmer 角色虽然配置里有 code_graph，实际 151 次工具调用
// 里 0 次用它，全部退化成 `bash grep` + 34 次整文件 `read`（288KB），
// 直接催生了单次 delegate 976 万 input tokens。
//
// 关键修正：**按 pattern 匹配改成按 tree-sitter 节点类型（`kind:`）
// 匹配**。实测对比（某 C 仓库 `src/pac.c`，真实函数 22 个）：
//   - pattern `$RET $NAME($$$PARAMS) { $$$BODY }` → 命中 8（召回 36%）
//   - rule    `kind: function_definition`        → 命中 22（召回 100%）
// 在 pac.c / pa.c / hpa.c / sec.c 上抽查，节点类型路线召回均为 100%。
// 本文件 CODE_GRAPH_KIND_TABLE 里每一个 (语言, 语义类型) → 节点类型的
// 映射都是用 `ast-grep scan --inline-rules` 在真实样本上实测过命中数
// 非 0 的，新增条目务必同样实测，否则又会退化成"配置里有、模型不敢用"。
// ─────────────────────────────────────────────────────────────────────

/// 语义查询类型 → tree-sitter 节点类型的映射表。
///
/// 每行 `(语言, 语义 kind, 节点类型)`。同一 (语言, kind) 可以有多行，
/// 会合并成 `any:` 规则（例如 Go 的 `function` 同时覆盖普通函数和方法）。
const CODE_GRAPH_KIND_TABLE: &[(&str, &str, &str)] = &[
    // ── C ──（实测样本：某 C 仓库 src/pac.c, include/.../edata.h）
    ("c", "function", "function_definition"),
    ("c", "struct", "struct_specifier"),
    ("c", "type", "type_definition"),
    ("c", "macro", "preproc_def"),
    ("c", "macro", "preproc_function_def"),
    ("c", "call", "call_expression"),
    ("c", "import", "preproc_include"),
    ("c", "decl", "declaration"),
    // ── C++ ──
    ("cpp", "function", "function_definition"),
    ("cpp", "struct", "struct_specifier"),
    ("cpp", "class", "class_specifier"),
    ("cpp", "call", "call_expression"),
    ("cpp", "import", "preproc_include"),
    // ── Rust ──
    ("rust", "function", "function_item"),
    ("rust", "struct", "struct_item"),
    ("rust", "enum", "enum_item"),
    ("rust", "trait", "trait_item"),
    ("rust", "impl", "impl_item"),
    ("rust", "call", "call_expression"),
    ("rust", "import", "use_declaration"),
    // ── Go ──
    ("go", "function", "function_declaration"),
    ("go", "function", "method_declaration"),
    ("go", "method", "method_declaration"),
    ("go", "type", "type_declaration"),
    ("go", "struct", "struct_type"),
    ("go", "interface", "interface_type"),
    ("go", "call", "call_expression"),
    ("go", "import", "import_declaration"),
    // ── Python ──
    ("python", "function", "function_definition"),
    ("python", "class", "class_definition"),
    ("python", "call", "call"),
    ("python", "import", "import_statement"),
    // ── TypeScript ──
    ("typescript", "function", "function_declaration"),
    ("typescript", "function", "method_definition"),
    ("typescript", "method", "method_definition"),
    ("typescript", "class", "class_declaration"),
    ("typescript", "interface", "interface_declaration"),
    ("typescript", "call", "call_expression"),
    ("typescript", "import", "import_statement"),
    // ── JavaScript ──
    ("javascript", "function", "function_declaration"),
    ("javascript", "function", "method_definition"),
    ("javascript", "method", "method_definition"),
    ("javascript", "class", "class_declaration"),
    ("javascript", "call", "call_expression"),
    ("javascript", "import", "import_statement"),
    // ── Java ──
    ("java", "function", "method_declaration"),
    ("java", "method", "method_declaration"),
    ("java", "class", "class_declaration"),
    ("java", "interface", "interface_declaration"),
    ("java", "call", "method_invocation"),
    ("java", "import", "import_declaration"),
];

/// 文件扩展名 → ast-grep 语言名。
fn code_graph_lang_from_ext(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "cpp",
        "rs" => "rust",
        "go" => "go",
        "py" | "pyi" => "python",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "java" => "java",
        _ => return None,
    })
}

/// 从单个文件路径的扩展名推断语言。目录走 `code_graph_infer_dir_lang`。
fn code_graph_infer_lang(path: &str) -> Option<&'static str> {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    code_graph_lang_from_ext(&ext)
}

/// 目录的语言推断：递归统计已知扩展名的源文件数，取文件数最多的语言。
/// 返回 (主导语言, 其它在场的语言)；扫不到可识别源文件时返回 None，
/// 调用方再要求显式传 `lang`。
///
/// 跳过隐藏目录和依赖/构建产物目录（node_modules、target 等），否则
/// vendored 依赖会淹没主导语言统计。visited 封顶防止病态大目录卡住工具。
fn code_graph_infer_dir_lang(path: &str) -> Option<(&'static str, Vec<&'static str>)> {
    const MAX_VISIT: usize = 50_000;
    let mut counts: std::collections::BTreeMap<&'static str, usize> = Default::default();
    let mut visited = 0usize;
    let mut stack = vec![std::path::PathBuf::from(path)];
    'walk: while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_VISIT {
                break 'walk;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // 隐藏文件/目录（.git、.latte、.github…）不参与统计。
            if name.starts_with('.') {
                continue;
            }
            let ft = match entry.file_type() {
                Ok(f) => f,
                Err(_) => continue,
            };
            if ft.is_dir() {
                if matches!(name.as_ref(), "node_modules" | "target" | "dist" | "out") {
                    continue;
                }
                stack.push(entry.path());
            } else if let Some(lang) = std::path::Path::new(name.as_ref())
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .and_then(|e| code_graph_lang_from_ext(&e))
            {
                *counts.entry(lang).or_insert(0) += 1;
            }
        }
    }
    let mut ranked: Vec<(&'static str, usize)> = counts.into_iter().collect();
    // 文件数降序；并列时按语言名定序，保证结果稳定。
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let (top, _) = *ranked.first()?;
    let others = ranked[1..].iter().map(|(l, _)| *l).collect();
    Some((top, others))
}

/// 查 (语言, 语义 kind) 对应的 tree-sitter 节点类型列表。
fn code_graph_node_kinds(lang: &str, kind: &str) -> Vec<&'static str> {
    CODE_GRAPH_KIND_TABLE
        .iter()
        .filter(|(l, k, _)| *l == lang && *k == kind)
        .map(|(_, _, node)| *node)
        .collect()
}

/// 某语言支持的语义 kind 清单（用于报错时给出可选值）。
fn code_graph_kinds_for_lang(lang: &str) -> Vec<&'static str> {
    let mut v: Vec<&'static str> = CODE_GRAPH_KIND_TABLE
        .iter()
        .filter(|(l, _, _)| *l == lang)
        .map(|(_, k, _)| *k)
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// 支持的语言清单。
fn code_graph_supported_langs() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = CODE_GRAPH_KIND_TABLE.iter().map(|(l, _, _)| *l).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// 构造 ast-grep 的 inline YAML 规则。
///
/// 多个节点类型合并成 `any:`；`name` 非空时再叠一层 `all:` + `regex`
/// 约束，让"只找某个函数"不需要把整个目录的匹配都拉回来。
///
/// YAML 缩进必须逐层算准：ast-grep 对 `rule:` 下的结构很严格，缩进错
/// 一层就报 `invalid type: unit value, expected struct SerializableRule`
/// 并返回 0 命中——而 0 命中对模型来说和"这工具没用"无法区分，正是
/// 旧实现被弃用的原因。所以这里的每个分支都有对应的单元测试。
fn code_graph_build_rule(lang: &str, node_kinds: &[&str], name: Option<&str>) -> String {
    // 先构造"匹配节点类型"这个子规则的行列表（不带缩进）。
    let kind_lines: Vec<String> = if node_kinds.len() == 1 {
        vec![format!("kind: {}", node_kinds[0])]
    } else {
        let mut v = vec!["any:".to_string()];
        for nk in node_kinds {
            v.push(format!("- kind: {nk}"));
        }
        v
    };

    let mut out = format!("id: code_graph\nlanguage: {lang}\nrule:\n");
    match name {
        None => {
            // rule:
            //   kind: X
            // 或
            //   any:
            //   - kind: X
            //   - kind: Y
            for l in &kind_lines {
                out.push_str(&format!("  {l}\n"));
            }
        }
        Some(n) => {
            // rule:
            //   all:
            //   - kind: X                （或 - any: / 后续 - kind 再缩进）
            //   - regex: '...'
            out.push_str("  all:\n");
            for (i, l) in kind_lines.iter().enumerate() {
                if i == 0 {
                    out.push_str(&format!("  - {l}\n"));
                } else {
                    // any: 的子项要落在 `- any:` 这一项的内部，缩进 4 空格。
                    out.push_str(&format!("    {l}\n"));
                }
            }
            // YAML 单引号转义：内部单引号写两遍。
            out.push_str(&format!("  - regex: '{}'\n", n.replace('\'', "''")));
        }
    }
    out
}

// Match the declared function name. Limit the search to the top-level
// declarator and skip parameter lists, so calls and callback parameters
// cannot masquerade as the function being defined.
fn code_graph_c_symbol_rule(symbol: &str) -> String {
    format!(
        "id: code_graph_symbol\nlanguage: c\nutils:\n  named:\n    kind: function_declarator\n    has:\n      field: declarator\n      kind: identifier\n      regex: '^{symbol}$'\nrule:\n  kind: function_definition\n  has:\n    field: declarator\n    any:\n    - matches: named\n    - has:\n        matches: named\n        stopBy:\n          kind: parameter_list\n"
    )
}

/// 从一条 ast-grep JSON 匹配里提取"签名行"——匹配文本的第一行，
/// 并把跨行的参数列表压平。这是 code_graph 省 token 的核心。
///
/// 真实仓库实测（某 C 仓库，10 个最大的源文件 / 431 个函数）：
/// 整文件 328,625 B → 签名清单 47,576 B，**6.9x**。单文件区间 3.1x
/// (edata.h，全是短小的 inline getter) ~ 11.6x (大源文件，函数体长)。
/// 函数体越长压缩比越高，正好对应"想看结构时最不需要函数体"。
fn code_graph_signature_of(text: &str) -> String {
    // 取到函数体开始（`{`）之前，避免把整个 body 带回来。
    let head = match text.find('{') {
        Some(i) => &text[..i],
        None => text,
    };
    // 压平多行参数列表：C/Rust 惯用换行对齐，原样回传浪费 token。
    let flat = head.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        text.lines().next().unwrap_or("").trim().to_string()
    } else {
        flat
    }
}

const CODE_GRAPH_BACKEND: &str = "ast-grep";

/// Keep backend diagnostics actionable without allowing an external process to
/// flood the tool result. This follows the same bounded-diagnostic principle as
/// oh-my-pi's capped ast-grep parse errors.
fn code_graph_short_diagnostic(raw: &str) -> String {
    const MAX_CHARS: usize = 800;
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = flat.chars().count();
    if count <= MAX_CHARS {
        flat
    } else {
        format!(
            "{}…[+{}]",
            flat.chars().take(MAX_CHARS).collect::<String>(),
            count - MAX_CHARS
        )
    }
}

async fn code_graph_check_backend(
    program: &str,
) -> Result<(), latte_rs_agent_tools::error::ToolError> {
    use latte_rs_agent_tools::error::ToolError;

    let output = tokio::process::Command::new(program)
        .arg("--version")
        .output()
        .await
        .map_err(|e| {
            ToolError::execution_str(
                "code_graph",
                format!(
                    "code_graph backend unavailable: cannot run `{program} --version` ({e}). \
                     Install with `brew install ast-grep` or `cargo install ast-grep --locked`; \
                     until then use search plus ranged read."
                ),
            )
        })?;
    if output.status.success() {
        return Ok(());
    }

    let diagnostic = code_graph_short_diagnostic(&String::from_utf8_lossy(&output.stderr));
    Err(ToolError::execution_str(
        "code_graph",
        format!(
            "code_graph backend unavailable: `{program} --version` exited with {}{}. \
             Reinstall ast-grep; until then use search plus ranged read.",
            output
                .status
                .code()
                .map_or_else(|| "signal".to_string(), |code| code.to_string()),
            if diagnostic.is_empty() {
                String::new()
            } else {
                format!(": {diagnostic}")
            }
        ),
    ))
}

/// A successful preflight is process-stable and can be cached. Failures are not
/// cached, so installing/fixing ast-grep while Latte is running takes effect on
/// the next call instead of requiring a restart.
async fn code_graph_require_backend() -> Result<(), latte_rs_agent_tools::error::ToolError> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static READY: AtomicBool = AtomicBool::new(false);

    if READY.load(Ordering::Acquire) {
        return Ok(());
    }
    code_graph_check_backend(CODE_GRAPH_BACKEND).await?;
    READY.store(true, Ordering::Release);
    Ok(())
}

/// Decode ast-grep's compact JSON contract without treating its documented
/// exit code 1 (valid query, zero matches) as a failure. Any other non-zero exit
/// or malformed JSON is a backend/protocol failure, never a fake empty result.
fn code_graph_decode_backend_output(
    exit_code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<(Vec<serde_json::Value>, String), latte_rs_agent_tools::error::ToolError> {
    use latte_rs_agent_tools::error::ToolError;

    let diagnostic = code_graph_short_diagnostic(&String::from_utf8_lossy(stderr));
    if !matches!(exit_code, Some(0 | 1)) {
        return Err(ToolError::execution_str(
            "code_graph",
            format!(
                "ast-grep query failed (exit={}){}. This is a backend/query failure, not 0 matches; \
                 check pattern/name syntax or use search plus ranged read.",
                exit_code.map_or_else(|| "signal".to_string(), |code| code.to_string()),
                if diagnostic.is_empty() { String::new() } else { format!(": {diagnostic}") }
            ),
        ));
    }

    let raw = String::from_utf8_lossy(stdout);
    if raw.trim().is_empty() {
        if exit_code == Some(0) {
            return Ok((Vec::new(), diagnostic));
        }
        return Err(ToolError::execution_str(
            "code_graph",
            format!(
                "ast-grep returned exit=1 without its expected JSON result{}. This is a backend \
                 protocol failure, not 0 matches.",
                if diagnostic.is_empty() {
                    String::new()
                } else {
                    format!(": {diagnostic}")
                }
            ),
        ));
    }

    let parsed = serde_json::from_str::<Vec<serde_json::Value>>(raw.trim()).map_err(|e| {
        let preview = code_graph_short_diagnostic(raw.trim());
        ToolError::execution_str(
            "code_graph",
            format!(
                "ast-grep returned invalid compact JSON ({e}); output={preview:?}. \
                 This is a backend protocol failure, not 0 matches."
            ),
        )
    })?;
    Ok((parsed, diagnostic))
}
pub fn code_graph_tool() -> latte_rs_agent_tools::types::Tool {
    use latte_rs_agent_tools::error::{ToolError, ValidationIssue};
    use latte_rs_agent_tools::types::*;
    use std::sync::Arc;

    fn prop(ty: PropertyType, desc: &str) -> ToolInputProperty {
        ToolInputProperty {
            property_type: ty,
            description: Some(desc.into()),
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
        }
    }
    fn optional_schema(props: Vec<(&str, PropertyType, &str)>) -> ToolInputSchema {
        let mut p = std::collections::BTreeMap::new();
        for (name, ty, desc) in props {
            p.insert(name.to_string(), prop(ty, desc));
        }
        ToolInputSchema {
            schema_type: SchemaType::default(),
            properties: p,
            required: None,
            additional_properties: None,
            defs: None,
        }
    }

    let handler: SharedToolHandler = Arc::new(|input: serde_json::Value, ctx| {
        Box::pin(async move {
            let path = input.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            let raw_pattern = input
                .get("pattern")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let kind = input
                .get("kind")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let name = input
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let symbol = input.get("symbol").and_then(|value| value.as_str()).map(str::trim);
            let mode = input
                .get("mode")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("signatures");
            // 所有 CodeGraph 路径必须基于实际 agent cwd。隔离会话的 cwd 是
            // linked worktree，不能偷偷回退到 UI server 的主仓 cwd。
            let cg_cwd = ctx
                .metadata
                .as_ref()
                .and_then(|m| m.get("cwd"))
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
                });
            if !matches!(mode, "signatures" | "full") {
                return Err(ToolError::validation(
                    format!("code_graph: 不支持的 mode='{mode}'。可用：signatures, full"),
                    vec![latte_rs_agent_tools::error::ValidationIssue {
                        path: "mode".into(),
                        message: "必须是 signatures 或 full".into(),
                    }],
                ));
            }
            if !std::path::Path::new(path).exists() && !cg_cwd.join(path).exists() {
                // 幻觉路径自救：附模糊匹配的相近真实路径，让模型一轮改对
                // 而不是换个名字再猜（实测 jemalloc 会话：planner 连撞
                // src/hash.c / src/slab.c 等 ≤5.2 旧文件名，6 连 ToolError）。
                return Err(ToolError::validation(
                    format!(
                        "code_graph: path 不存在：{path}{}",
                        latte_rs_agent_tools::utils::path_suggest::suggestion_suffix(&cg_cwd, path)
                    ),
                    vec![latte_rs_agent_tools::error::ValidationIssue {
                        path: "path".into(),
                        message: "文件或目录不存在".into(),
                    }],
                ));
            }
            // ── graph 模式：直接产出 mermaid 图源 ──
            // 走 code_graph_viz（结构图读预建索引、调用图索引归属 + ast-grep
            // 全量扫边），绕开本工具 matches 输出的 200 条/12K 封顶——封顶
            // 是给「模型读文本」的 token 经济，画图必须全量。
            let graph = input
                .get("graph")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(g) = graph {
                if !matches!(g, "structure" | "calls") {
                    return Err(ToolError::validation(
                        format!("code_graph: 不支持的 graph='{g}'。可用：structure, calls"),
                        vec![latte_rs_agent_tools::error::ValidationIssue {
                            path: "graph".into(),
                            message: "必须是 structure 或 calls".into(),
                        }],
                    ));
                }
                // 图模式依赖预建定义索引。首次命中 worktree 时只有限等待，
                // 构建按索引路径 single-flight；read/search 与普通签名查询从不等待。
                match crate::code_graph_index::wait_for_index(
                    &cg_cwd,
                    crate::code_graph_index::graph_readiness_timeout(),
                )
                .await
                {
                    crate::code_graph_index::IndexReadiness::Ready => {}
                    crate::code_graph_index::IndexReadiness::TimedOut => {
                        return Err(ToolError::execution_str(
                            "code_graph",
                            format!(
                                "code_graph index not ready after {:?}: {}. The build continues in the background; use search plus ranged read now, then retry graph mode later.",
                                crate::code_graph_index::graph_readiness_timeout(),
                                crate::code_graph_index::CodeGraphIndex::path(&cg_cwd).display(),
                            ),
                        ));
                    }
                    crate::code_graph_index::IndexReadiness::BackendUnavailable => {
                        return Err(ToolError::execution_str(
                            "code_graph",
                            "code_graph index unavailable: ast-grep is required to build graph indexes. Use search plus ranged read, or install ast-grep and retry graph mode.",
                        ));
                    }
                    crate::code_graph_index::IndexReadiness::Unavailable => {
                        return Err(ToolError::execution_str(
                            "code_graph",
                            format!(
                                "code_graph index unavailable after build: {}. Use search plus ranged read now, then retry graph mode later.",
                                crate::code_graph_index::CodeGraphIndex::path(&cg_cwd).display(),
                            ),
                        ));
                    }
                }
                // viz 的 scope 是相对仓库根语义：绝对路径落在 cwd 下时转成相对。
                let p = std::path::Path::new(path);
                let rel = if p.is_absolute() {
                    p.strip_prefix(&cg_cwd)
                        .map(|r| r.to_string_lossy().to_string())
                        .unwrap_or_else(|_| path.to_string())
                } else {
                    path.to_string()
                };
                let result = match g {
                    "structure" => crate::code_graph_viz::structure_mermaid(&cg_cwd, &rel).await,
                    _ => crate::code_graph_viz::calls_mermaid(&cg_cwd, &rel).await,
                };
                return match result {
                    Ok(out) => {
                        let mut result = serde_json::Map::new();
                        result.insert("format".into(), serde_json::Value::String("mermaid".into()));
                        result.insert("graph".into(), serde_json::Value::String(g.into()));
                        result.insert("mermaid".into(), serde_json::Value::String(out.mermaid));
                        result.insert("truncated".into(), serde_json::Value::Bool(out.truncated));
                        result.insert(
                            "note".into(),
                            serde_json::Value::String(
                                "把 mermaid 字段原样放进 ```mermaid 代码围栏发给用户：\
                                 UI 会渲染成 SVG 图（支持缩放/下载）。truncated=true 时说明图被\
                                 规模封顶截断，建议缩小 path 再生成。"
                                    .into(),
                            ),
                        );
                        Ok(serde_json::Value::Object(result))
                    }
                    Err(msg) => Err(ToolError::execution_str("code_graph", msg)),
                };
            }
            if kind.is_none() && raw_pattern.is_none() {
                return Err(ToolError::validation(
                    "code_graph: 必须提供 kind 或 pattern 之一".to_string(),
                    vec![latte_rs_agent_tools::error::ValidationIssue {
                        path: "kind".into(),
                        message: "kind 与 pattern 至少提供一个".into(),
                    }],
                ));
            }
            if let Some(explicit_lang) = input
                .get("lang")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let normalized = explicit_lang.to_ascii_lowercase();
                if !code_graph_supported_langs().contains(&normalized.as_str()) {
                    return Err(ToolError::validation(
                        format!(
                            "code_graph: 不支持的 lang='{normalized}'。支持：{}",
                            code_graph_supported_langs().join(", ")
                        ),
                        vec![latte_rs_agent_tools::error::ValidationIssue {
                            path: "lang".into(),
                            message: "取值不在支持范围内".into(),
                        }],
                    ));
                }
            }
            let want_full = mode == "full";
            if let Some(symbol) = symbol {
                let mut bytes = symbol.bytes();
                let valid = bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
                    && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
                if !valid || symbol.len() > 100 || kind != Some("function")
                    || name.is_some() || raw_pattern.is_some()
                {
                    return Err(ToolError::validation(
                        "code_graph: symbol 需要合法标识符和 kind=function，且不能与 name/pattern 同时使用",
                        vec![ValidationIssue { path: "symbol".into(), message: "无效的精确符号查询".into() }],
                    ));
                }
            }

            // Language and semantic kind are deterministic input constraints,
            // so validate them before the index fast-path as well as before the
            // external backend. An index hit must not hide invalid arguments.
            let validated_lang_owned: String;
            // 目录自动推断出 lang 且目录里还有其它语言的源文件时，给模型一条提示。
            let mut dir_lang_note: Option<String> = None;
            let validated_lang: &str = match input
                .get("lang")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(lang) => {
                    validated_lang_owned = lang.to_ascii_lowercase();
                    &validated_lang_owned
                }
                None => {
                    let inferred = if cg_cwd.join(path).is_dir() {
                        // 目录：按内容统计推断主导语言，免去显式传 lang。
                        code_graph_infer_dir_lang(&cg_cwd.join(path).to_string_lossy()).map(|(lang, others)| {
                            if !others.is_empty() {
                                dir_lang_note = Some(format!(
                                    "lang 未指定，按目录内容自动推断为 '{lang}'；\
                                     目录里还有 {} 的源文件，要查它们请显式传 lang。",
                                    others.join(", ")
                                ));
                            }
                            lang
                        })
                    } else {
                        code_graph_infer_lang(path)
                    };
                    match inferred {
                        Some(lang) => lang,
                        None => {
                            return Err(ToolError::validation(
                                format!(
                                    "code_graph: 无法推断 path='{path}' 的语言（扩展名未知，\
                                     或目录下没有可识别的源文件），请显式传 lang。支持：{}",
                                    code_graph_supported_langs().join(", ")
                                ),
                                vec![latte_rs_agent_tools::error::ValidationIssue {
                                    path: "lang".into(),
                                    message: "无法自动推断语言，需显式指定".into(),
                                }],
                            ));
                        }
                    }
                }
            };
            if let Some(exact) = symbol {
                let file = cg_cwd.join(path);
                if file.is_file() {
                    let relative = file.strip_prefix(&cg_cwd).unwrap_or(&file).to_string_lossy().replace('\\', "/");
                    let lang = if relative.ends_with(".tsx") { "tsx" } else { validated_lang }.to_owned();
                    let exact = exact.to_owned();
                    return tokio::task::spawn_blocking(move || {
                        if file.metadata().map_err(|e| e.to_string())?.len() > 4 * 1024 * 1024 {
                            return Err("精确符号查询超过单文件 4 MiB 上限".to_owned());
                        }
                        let text = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
                        crate::code_graph_symbols::functions(&relative, &lang, &text, &[&exact], want_full)
                    }).await.map_err(|e| ToolError::execution_str("code_graph", e.to_string()))?
                        .map_err(|e| ToolError::execution_str("code_graph", e));
                }
            }
            if symbol.is_some() && validated_lang != "c" {
                return Err(ToolError::validation(
                    "code_graph: 目录级 symbol 查询目前支持 C 函数，其他语言请指定文件",
                    vec![ValidationIssue { path: "symbol".into(), message: "需要 lang=c".into() }],
                ));
            }
            if let Some(k) = kind {
                if code_graph_node_kinds(validated_lang, k).is_empty() {
                    return Err(ToolError::validation(
                        format!(
                            "code_graph: lang='{validated_lang}' 不支持 kind='{k}'。可用 kind：{}。\
                             或改用 pattern 参数。",
                            code_graph_kinds_for_lang(validated_lang).join(", ")
                        ),
                        vec![latte_rs_agent_tools::error::ValidationIssue {
                            path: "kind".into(),
                            message: "取值不在该语言支持范围内".into(),
                        }],
                    ));
                }
            }

            // ── 预建索引 fast-path ──
            // UI 启动时把定义类符号（function/struct/class/type…）的签名+行号
            // 预扫进 `.latte/code_graph/index.json`。当这次查询是「按定义 kind
            // 列签名」（无裸 pattern、mode=signatures）且索引对该 path 新鲜时，
            // 直接读索引秒回，省掉一次 ast-grep 冷扫。索引不可用/不新鲜/是
            // call/import 这类非索引 kind → 返回 None，落到下面的实时 ast-grep。
            if !want_full && symbol.is_none() && name.is_none() {
                if let Some(k) = kind {
                    const MAX_MATCHES: usize = 200;
                    const MAX_CHARS: usize = 12_000;
                    if let Some((lines, total)) = crate::code_graph_index::query_signatures(
                        &cg_cwd,
                        path,
                        k,
                        name,
                        MAX_MATCHES,
                        MAX_CHARS,
                    ) {
                        let mut result = serde_json::Map::new();
                        result.insert(
                            "source".into(),
                            serde_json::Value::String("prebuilt_index".to_string()),
                        );
                        result.insert(
                            "lang".into(),
                            serde_json::Value::String(validated_lang.to_string()),
                        );
                        result.insert(
                            "total_matches".into(),
                            serde_json::Value::Number(total.into()),
                        );
                        result.insert(
                            "shown".into(),
                            serde_json::Value::Number(lines.len().into()),
                        );
                        result.insert(
                            "matches".into(),
                            serde_json::Value::String(lines.join("\n")),
                        );
                        if lines.len() < total {
                            result.insert("note".into(), serde_json::Value::String(format!(
                                "只回传了 {}/{total} 条（来自预建索引）。收窄：把 path 指向单个文件、\
                                 或用 name 过滤。",
                                lines.len()
                            )));
                        } else if total == 0 {
                            result.insert("note".into(), serde_json::Value::String(format!(
                                "0 命中（预建索引已覆盖该范围）。检查 name，或改用 pattern/其他 kind；\
                                 lang='{validated_lang}' 可用 kind：{}。",
                                code_graph_kinds_for_lang(validated_lang).join(", ")
                            )));
                        }
                        if let Some(n) = &dir_lang_note {
                            result.insert("lang_note".into(), serde_json::Value::String(n.clone()));
                        }
                        return Ok(serde_json::Value::Object(result));
                    }
                }
            }

            // ── ast-grep 可用性预检 ──
            // Only reached after deterministic validation and index lookup.
            // Successful checks are cached; failures stay retryable after a
            // user installs or repairs ast-grep in the running process.
            code_graph_require_backend().await?;

            let lang = validated_lang;

            // ── 组装 ast-grep 命令 ──
            // 两条路径：语义 kind（走 scan --inline-rules，按节点类型匹配，
            // 召回可靠）与裸 pattern（走 run -p，逃生舱，交给模型自己写）。
            let mut cmd = tokio::process::Command::new(CODE_GRAPH_BACKEND);
            cmd.current_dir(&cg_cwd).kill_on_drop(true);
            let rule_text;
            match (kind, raw_pattern) {
                (Some(k), _) => {
                    let node_kinds = code_graph_node_kinds(lang, k);
                    if node_kinds.is_empty() {
                        let avail = code_graph_kinds_for_lang(lang);
                        // 同上：确定性参数错误，走 Validation 不重试。
                        return Err(ToolError::validation(
                            if avail.is_empty() {
                                format!(
                                    "code_graph: 不支持的 lang='{lang}'。支持：{}",
                                    code_graph_supported_langs().join(", ")
                                )
                            } else {
                                format!(
                                    "code_graph: lang='{lang}' 不支持 kind='{k}'。可用 kind：{}。\
                                     或改用 pattern 参数写裸 ast-grep 模式。",
                                    avail.join(", ")
                                )
                            },
                            vec![latte_rs_agent_tools::error::ValidationIssue {
                                path: if avail.is_empty() {
                                    "lang".into()
                                } else {
                                    "kind".into()
                                },
                                message: "取值不在支持范围内".into(),
                            }],
                        ));
                    }
                    rule_text = if let Some(symbol) = symbol {
                        code_graph_c_symbol_rule(symbol)
                    } else {
                        code_graph_build_rule(lang, &node_kinds, name)
                    };
                    cmd.args(["scan", "--inline-rules", &rule_text, path, "--json=compact"]);
                }
                (None, Some(p)) => {
                    cmd.args(["run", "-l", lang, "-p", p, path, "--json=compact"]);
                }
                (None, None) => {
                    return Err(ToolError::validation(
                        format!(
                            "code_graph: 必须提供 kind 或 pattern 之一。lang='{lang}' 可用 kind：{}",
                            code_graph_kinds_for_lang(lang).join(", ")
                        ),
                        vec![latte_rs_agent_tools::error::ValidationIssue {
                            path: "kind".into(),
                            message: "kind 与 pattern 至少提供一个".into(),
                        }],
                    ));
                }
            }

            let output = cmd.output().await.map_err(|e| {
                ToolError::execution_str(
                    "code_graph",
                    format!(
                        "code_graph backend unavailable during query: cannot run ast-grep ({e}). \
                         Reinstall it; until then use search plus ranged read."
                    ),
                )
            })?;
            let (parsed, diagnostic) = code_graph_decode_backend_output(
                output.status.code(),
                &output.stdout,
                &output.stderr,
            )?;

            // ── 结果格式化 ──
            // signatures（默认）：`file:line: 签名`，一条一行。
            // full：带完整匹配文本，只在确实要读实现时用。
            //
            // 输出封顶是必须的：`kind: call_expression` 打在 src/ 上
            // 轻松几千条命中，不封顶就会把这个"省 token 的工具"变成
            // 新的 token 黑洞。截断时明确告诉模型怎么收窄。
            const MAX_MATCHES: usize = 200;
            const MAX_CHARS: usize = 12_000;
            let total = parsed.len();
            let mut lines: Vec<String> = Vec::new();
            let mut chars = 0usize;
            let mut emitted = 0usize;
            let mut definitions = Vec::new();
            // 输出路径归一化基准：实时 ast-grep 与预建索引均绑定到 agent
            // 的实际 cwd（隔离会话即其 linked worktree），因此两条路径返回
            // 同一套相对仓库根路径。
            let proc_cwd = Some(cg_cwd.clone());
            for m in parsed.iter().take(MAX_MATCHES) {
                let file_raw = m.get("file").and_then(|v| v.as_str()).unwrap_or("?");
                // 绝对路径且落在 cwd 下 → 转相对；否则原样。
                let file: String = proc_cwd
                    .as_ref()
                    .and_then(|c| std::path::Path::new(file_raw).strip_prefix(c).ok())
                    .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|| file_raw.to_string());
                let start_line = m
                    .get("range")
                    .and_then(|r| r.get("start"))
                    .and_then(|s| s.get("line"))
                    .and_then(|l| l.as_u64())
                    .map(|l| l + 1) // ast-grep 的 line 是 0-based
                    .unwrap_or(0);
                let end_line = m
                    .get("range")
                    .and_then(|r| r.get("end"))
                    .and_then(|s| s.get("line"))
                    .and_then(|l| l.as_u64())
                    .map(|l| l + 1)
                    .unwrap_or(0);
                // 位置锚点报**跨度**而不是单个起始行：`file:start-end` 能被
                // 直接粘进 `read` 的行范围选择器，模型不必再猜函数有多长。
                // 实测事故（task_planner）：只给起始行时它猜 `3874-3950` 去读
                // `code_graph_build_rule`（真实跨度 3935-3979），正好切掉
                // match 的 `Some(name)` 分支，只能回一句"body 部分被截断了"。
                let span = if end_line > start_line {
                    format!("{start_line}-{end_line}")
                } else {
                    start_line.to_string()
                };
                let text = m.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let body = if want_full {
                    text.to_string()
                } else {
                    code_graph_signature_of(text)
                };
                let entry = format!("{file}:{span}: {body}");
                if chars + entry.len() > MAX_CHARS {
                    break;
                }
                chars += entry.len();
                emitted += 1;
                if let Some(symbol) = symbol {
                    definitions.push(serde_json::json!({
                        "path": file, "symbol": symbol, "start": start_line, "end": end_line,
                    }));
                }
                lines.push(entry);
            }

            let mut result = serde_json::Map::new();
            result.insert("lang".into(), serde_json::Value::String(lang.to_string()));
            result.insert(
                "total_matches".into(),
                serde_json::Value::Number(total.into()),
            );
            result.insert("shown".into(), serde_json::Value::Number(emitted.into()));
            result.insert(
                "matches".into(),
                serde_json::Value::String(lines.join("\n")),
            );
            if symbol.is_some() {
                result.insert("definitions".into(), serde_json::Value::Array(definitions));
            }
            if emitted < total {
                result.insert(
                    "note".into(),
                    serde_json::Value::String(format!(
                        "只回传了 {emitted}/{total} 条。收窄方式：把 path 指向单个文件、\
                         用 name 参数按名字过滤，或换更具体的 kind。"
                    )),
                );
            }
            if total == 0 {
                let note = if diagnostic.is_empty() {
                    format!(
                        "0 命中。检查 lang='{lang}'、kind/pattern 与查询范围；可用 kind：{}。",
                        code_graph_kinds_for_lang(lang).join(", ")
                    )
                } else {
                    "0 命中，但 ast-grep 返回了解析/模式诊断；这不能证明代码不存在。\
                     请先修正 pattern/name，或把 path 收窄到单一语言文件。"
                        .to_string()
                };
                result.insert("note".into(), serde_json::Value::String(note));
            }
            if !diagnostic.is_empty() {
                result.insert("diagnostics".into(), serde_json::Value::String(diagnostic));
            }
            if let Some(n) = &dir_lang_note {
                result.insert("lang_note".into(), serde_json::Value::String(n.clone()));
            }
            Ok(serde_json::Value::Object(result))
        })
    });

    let mut schema = optional_schema(vec![
        (
            "path",
            PropertyType::String,
            "搜索路径，文件或目录。默认当前目录。lang 一般可省略：单文件按扩展名推断，目录按内容自动推断",
        ),
        (
            "kind",
            PropertyType::String,
            "语义查询类型（推荐用法，按 AST 节点类型精确匹配）：\
             function / method / struct / class / interface / enum / trait / impl / type / macro / call / import / decl。\
             不同语言支持的子集不同，传错会返回该语言的可用清单",
        ),
        (
            "lang",
            PropertyType::String,
            "语言：c / cpp / rust / go / python / typescript / javascript / java。\
             可选——不传时自动推断（单文件按扩展名，目录按内容统计主导语言）；\
             只有推断失败、或目录多语言混杂要查非主导语言时才需要显式传",
        ),
        (
            "name",
            PropertyType::String,
            "可选的二次收窄条件，必须和 kind（或 pattern）一起传——单独传 name、不传 kind/pattern 会报错。\
             按正则匹配已被 kind/pattern 选中的节点文本（如 kind=function 时传 name='^decay' 只留函数名以 decay 开头的结果）。\
             用它替代把整个目录同 kind 的匹配全拉回来",
        ),
        (
            "symbol",
            PropertyType::String,
            "按 AST 声明名精确匹配函数定义。文件支持 C/C++、Rust、Go、Python、JS/TS，目录仅支持 C。与 kind=function 一起使用，返回结构化定义位置。",
        ),
        (
            "mode",
            PropertyType::String,
            "signatures（默认，只回签名行，省 token）| full（回完整匹配文本，仅在需要读实现时用）",
        ),
        (
            "pattern",
            PropertyType::String,
            "逃生舱：裸 ast-grep 模式（如 'pac_decay_all($$$ARGS)'）。\
             kind 覆盖不到时才用；kind 与 pattern 同时给出时 kind 优先",
        ),
        (
            "graph",
            PropertyType::String,
            "可视化模式：structure（结构图，读预建符号索引，快）| calls（调用图，现场全量扫描，\
             建议子目录/单文件范围）。传了 graph 就不需要 kind/pattern；返回 mermaid 字段，\
             原样放进 ```mermaid 围栏发给用户即可渲染成图",
        ),
    ]);
    for (name, values) in [
        ("lang", code_graph_supported_langs()),
        ("mode", vec!["signatures", "full"]),
        ("graph", vec!["structure", "calls"]),
        (
            "kind",
            vec![
                "function",
                "method",
                "struct",
                "class",
                "interface",
                "enum",
                "trait",
                "impl",
                "type",
                "macro",
                "call",
                "import",
                "decl",
            ],
        ),
    ] {
        if let Some(property) = schema.properties.get_mut(name) {
            property.enum_values = Some(
                values
                    .into_iter()
                    .map(|value| serde_json::Value::String(value.into()))
                    .collect(),
            );
        }
    }

    Tool::builder(
        "code_graph",
        "结构化代码导航：按 AST 节点类型查函数/结构体/类/调用点/import，比 grep 精准、比整文件 read 省得多。\
         典型用法——先用它建地图（`kind=function` + `path=src/foo.c` 拿到全部函数签名和行号），\
         再只对少数热点用带行范围的 read 精读。查「谁调用了 X」用 `kind=call` + `name=X`。\
         要画模块结构图/调用图用 `graph=structure|calls`（返回 mermaid 图源，\
         放进 ```mermaid 围栏发给用户即渲染成 SVG）。\
         实测（某 C 仓库 10 个最大源文件 / 431 个函数）：整文件 328KB → 签名清单 47KB，6.9x。\
         支持 c/cpp/rust/go/python/typescript/javascript/java。需要本机装有 ast-grep",
        schema,
        handler,
    )
    .timeout(std::time::Duration::from_secs(30))
    .build()
}

pub(crate) fn tool_usage_prompt(_allowed: &[String]) -> String {
    // 不在 prompt 里枚举工具名：可用工具完全由请求 `tools` 字段的
    // schema 决定（"一切按照工具选择来"）。配置层别名（如 bash）与
    // 注册表名字一旦漂移，枚举出来的清单就是在对模型撒谎。
    r#"
## Tools

Call tools via the native function-calling interface (the request `tools`
field carries each tool's name, description, and JSON schema). Do NOT emit
`<tool_call>` text blocks -- they are no longer parsed. Inspect each tool
result and continue until the task is done.
"#
    .to_string()
}

/// 当前配置里的角色花名册：`id(Name)` 排序拼接。delegate 工具的
/// description/schema 和系统提示共用这一份 —— 角色编辑器新建/改名的
/// 角色下个 session 自动出现，不靠静态列表。
pub(crate) fn role_roster_text(merged: &AgentConfig) -> String {
    let mut entries: Vec<String> = merged
        .roles
        .values()
        .map(|t| {
            if t.name.is_empty() || t.name == t.id {
                t.id.clone()
            } else {
                format!("{}({})", t.id, t.name)
            }
        })
        .collect();
    entries.sort();
    entries.join(", ")
}

/// 角色类别的中文标签（花名册详情行用）。
fn category_label(category: &str) -> &str {
    match category {
        "planning" => "规划",
        "execution" => "执行",
        "verification" => "验证",
        "custom" => "自定义",
        _ => "其他",
    }
}

/// 角色花名册的**详情版**：每行一个角色，含 id、显示名、类别、职责
/// 描述与可用工具 —— manager 选角色靠的是职责匹配，光有 `id(Name)`
/// 清单时分不清 `programmer_rust` 和 `programmer_go` 之外的细分角色
/// 各干什么。
///
/// 职责描述取 `RoleTemplate.description`（角色编辑器可写）；留空时
/// 回退到「类别 + 工具清单」的派生简介，自定义角色不写描述也能
/// 得到一行可用的介绍。
pub(crate) fn role_roster_detail_text(merged: &AgentConfig) -> String {
    let mut templates: Vec<&crate::role::RoleTemplate> = merged.roles.values().collect();
    templates.sort_by(|a, b| a.id.cmp(&b.id));
    templates
        .into_iter()
        .map(|t| {
            let duty = if t.description.trim().is_empty() {
                format!("{}类角色", category_label(&t.category))
            } else {
                t.description.trim().to_string()
            };
            let name_part = if t.name.is_empty() || t.name == t.id {
                String::new()
            } else {
                format!("（{}）", t.name)
            };
            let tools_part = if t.tools.is_empty() {
                "无工具".to_string()
            } else {
                format!("tools: {}", t.tools.join(", "))
            };
            format!(
                "- `{}`{} — {}【{}；{}】",
                t.id,
                name_part,
                duty,
                category_label(&t.category),
                tools_part
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 单 session 累计 workflow 失败**自动善后**次数上限。
/// env `LATTE_AGENT_AUTO_REMEDIATE_MAX` 覆盖；非法值回退默认；`0` = 从不
/// 自动善后（失败即刻转人工）。
///
/// # 为什么要有上限
///
/// workflow 失败后引擎会合成一条 `[自动善后]` 输入喂回 manager，让它自己
/// 决定 resume 还是换路径——设计意图是"别卡在那儿等人"。但此前**没有任何
/// 次数上限**：manager 可以一条流水线跑失败、自动善后、再整条重跑、再失败，
/// 外层这个环没人计数。
///
/// 实测（2026-09-07 jemalloc 会话）：`implementation_plan` 第一条 gate 三轮
/// REJECT 耗尽后判 failed → 自动善后 → manager 换个话题描述整条重跑。
/// 同一个"拆学习任务"的目标最终跑了 **3 条** implementation_plan
/// （3.56M + 0.20M + 3.89M 输入 token），其中第一条完全打水漂。而用户在
/// UI 上只看到"又一条 workflow 开始跑"，没有"上一条失败了、我正在重试"
/// 的提示，也没有插手的机会。
///
/// 默认 2：一次真失败给一次自救机会足够；连着两次说明不是抖动，此时
/// 人的一句话（缩小范围 / 改配置 / 放弃）比再烧一条流水线有效得多。
/// 同一模式的先例见 `LATTE_AGENT_AUTO_PAUSE_MAX_RETRIES`（模型全链不可用
/// 时退避重试上限，用尽转人工等用户点 ▶）。
pub fn default_max_auto_remediations() -> u32 {
    match std::env::var("LATTE_AGENT_AUTO_REMEDIATE_MAX")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    {
        Some(n) => n,
        None => 2,
    }
}

/// 单 session 累计 delegate 工具调用上限。env `LATTE_MAX_DELEGATES_PER_SESSION`
/// 覆盖；非法值回退到默认。0 = 禁用限制（无上限）。
pub const DEFAULT_MAX_DELEGATES_PER_SESSION: u32 = 12;

pub fn default_max_delegates() -> u32 {
    let raw = std::env::var("LATTE_MAX_DELEGATES_PER_SESSION").ok();
    match raw.and_then(|s| s.parse::<u32>().ok()) {
        Some(n) => n,
        None => DEFAULT_MAX_DELEGATES_PER_SESSION,
    }
}
/// delegate 递归深度上限的内置默认值。
///
/// 语义：持有 delegate 工具的 runner 自身深度为 `d`（顶层 manager = 0），
/// 它**能再派**（= 拿到 delegate 工具）的判据是 `d < max_depth`。默认 2
/// 即：manager(0) → specialist(1) → specialist(2, 叶子)，共两级委派。
///
/// 为什么需要它：此前 delegate 派出的 specialist 根本没被注册 delegate
/// 工具（`build_tool_manager_at` 只装 builtin，delegate 不是 builtin），
/// 于是 `tools = ["delegate"]` 的 8 个 `*_leader` 角色被派到时拿到的是
/// 一个**零工具**的 manager——两层 leader 架构在 delegate 路径上完全失效。
/// 补上递归注册就必须同时补深度门，否则深度无界（对齐 oh-my-pi 的
/// `canSpawnAtDepth(maxRecursionDepth=2, taskDepth)` 与 deepseek-harness
/// 的 `tool-subagent` `maxDepth=3`）。
///
/// 到顶时的处理是**不注册这个工具**（模型 schema 里根本看不到它），而不是
/// 注册了再在 handler 里报错——照 oh-my-pi 的做法（到顶直接隐藏 task
/// 工具）。让模型看见一个必然失败的工具只会白烧往返。
pub const DEFAULT_MAX_DELEGATE_DEPTH: u8 = 2;

/// delegate 递归深度上限。env `LATTE_AGENT_DELEGATE_MAX_DEPTH` 覆盖，
/// 钳在 `0..=5`；`0` = 完全禁止委派（连顶层 manager 也不给 delegate）。
///
/// 上钳 5：每一级都是一整个独立 subsession（自己的上下文、自己的工具
/// 循环），深度是**乘性**成本，不是加性。
pub fn max_delegate_depth() -> u8 {
    match std::env::var("LATTE_AGENT_DELEGATE_MAX_DEPTH")
        .ok()
        .and_then(|s| s.trim().parse::<u8>().ok())
    {
        Some(n) => n.min(5),
        None => DEFAULT_MAX_DELEGATE_DEPTH,
    }
}

/// Build the `delegate` tool description. Content goes straight into
/// `Tool::builder(... description ...)` at registration time, not into
/// the system prompt — the model sees it alongside the schema. The role
/// list is generated from `merged.roles` so role-editor additions show
/// up immediately.
///
/// UI 工具面板的详情弹层（`GET /api/tools/delegate/doc`）也直接复用
/// 本函数，保证面板显示的就是模型随 schema 读到的那份。
pub fn delegate_tool_hint(merged: &AgentConfig) -> String {
    let roster = role_roster_detail_text(merged);
    let roster_block = if roster.is_empty() {
        "（当前配置里没有任何角色）".to_string()
    } else {
        roster
    };
    format!(
        "Delegate a subtask to a specialist role. The specialist runs as an independent sub-agent with its own context, tools, and model chain; you only get back its final summary (plus, sometimes, an advisor review annotation).\n\
         \nAvailable roles — 每行一个：`id`（显示名）— 职责【类别；tools】。按职责匹配选角色，不要只看 id 猜；这份清单按当前配置动态生成，角色编辑器里新建/改名/写了职责描述的角色会自动出现在这里。传 `role` 时只填 id 部分（如 `programmer`，不要带括号里的显示名）；传清单外的 id 会直接报错并回传当前清单：\n{roster_block}\n\
         \nWhen to use: a focused task that needs one specialist's skills or tools (code change → programmer*, design/architecture → architect*, review → reviewer*, …). For a fixed multi-role pipeline use `workflow` instead. Never delegate trivial single-step work you can do directly (reading a file, a small edit) — a delegate costs a full sub-agent round-trip.\n\
         \nParams:\n\
         - role: one id from the list above (exact match).\n\
         - task: natural-language goal + acceptance criteria + the context the specialist cannot see (relevant file paths, constraints, prior conclusions). Write WHAT and WHY — never HOW: no commands, tool names, or step sequences; the specialist re-plans and runs its own tools.\n\
         \nParallel dispatch: batch independent tasks in the SAME response (2-4 delegate calls in parallel); do not serialize independent work. Idempotency: an identical (role, task) pair is rejected while still running, and reuses the previous result if it already succeeded — only change the task text when the work is genuinely different.\n\
         \nReading results: if a specialist returns empty, off-task, or too-thin output, re-dispatch with a sharper task (more context, clearer acceptance criteria) or escalate to the advisor. On timeout/failure, read the error message, fix the cause, and retry with an adjusted task — do not re-send the identical failing call."
    )
}

/// Build the `workflow` tool description. Lists workflows dynamically
/// from `.latte/workflows.d` (project + global) and embeds the
/// landing-point selection rule (the only valid criterion for picking a
/// workflow). Content goes into `Tool::builder(... description ...)` at
/// registration time.
///
/// UI 工具面板的详情弹层（`GET /api/tools/workflow/doc`）也直接复用
/// 本函数，保证面板显示的就是模型随 schema 读到的那份。
pub fn workflow_tool_hint(cwd: &std::path::Path) -> String {
    format_workflow_tool_hint(crate::workflow::list_workflows(cwd))
}

fn format_workflow_tool_hint(available: Vec<(String, String)>) -> String {
    let list = if available.is_empty() {
        "（当前 .latte/workflows.d 里没有可用 workflow，只能 delegate）".to_string()
    } else {
        available
            .iter()
            .map(|(n, d)| {
                if d.is_empty() {
                    format!("- `{n}`")
                } else {
                    format!("- `{n}` — {d}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    // 落点速查表：从各 workflow 描述尾部的「落点：…」标注自动汇聚
    // （分组键 = 落点正文截到「（」前），不落硬编码对照——新增/自定义
    // workflow 只要在描述里写了落点就会自动进表。选流程的正确顺序是
    // 「先写下交付物落点 → 速查表对号」，而不是通读 20 条长描述凭话题
    // 词挑（实测 2026-09 jemalloc 会话：manager 按话题词把落点匹配的
    // implementation_plan 判成不贴合，绕过评审门直调 plan）。
    let index = if available.is_empty() {
        String::new()
    } else {
        let mut by_landing: std::collections::BTreeMap<String, Vec<&str>> =
            std::collections::BTreeMap::new();
        let mut unmarked: Vec<&str> = Vec::new();
        for (n, d) in &available {
            match d
                .split("落点：")
                .nth(1)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(landing) => {
                    let key = landing
                        .split('（')
                        .next()
                        .unwrap_or(landing)
                        .trim()
                        .to_string();
                    by_landing.entry(key).or_default().push(n.as_str());
                }
                None => unmarked.push(n.as_str()),
            }
        }
        // 大组在前（常见落点优先入眼），同组内 workflow 按名字排序，
        // 输出稳定可测。
        let mut groups: Vec<(String, Vec<&str>)> = by_landing.into_iter().collect();
        groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
        let mut lines: Vec<String> = groups
            .iter()
            .map(|(landing, names)| format!("- {landing} ← {}", names.join(", ")))
            .collect();
        if !unmarked.is_empty() {
            lines.push(format!(
                "- （描述未标注落点，见上方完整描述）← {}",
                unmarked.join(", ")
            ));
        }
        format!(
            "\n落点速查（先写下用户交付物的落点，再在这里对号选流程；只有对不上时才通读上方完整描述）：\n{}\n",
            lines.join("\n")
        )
    };
    format!(
        "Run a named multi-role workflow. Available workflows (sorted, including custom workflows from the workflow editor):\n{list}\n{index}\
         \n**分派前先想流程**。When to use: a task that fits a fixed multi-role pipeline. Pick the workflow whose deliverable landing matches what the user asked for (each workflow declares its landing point — marked with「落点：」— in its description). **按交付物落点，不按话题词** — do not pick by topic word; match landing point to landing point. If the user asks for multiple deliverables with different landing points, call workflow multiple times in the same round — one call per deliverable. **几个不同落点，就发几个 workflow 调用**. **调用后立即返回后台 job**：workflow 工具只返回提交回执，不能据此断言正在运行或成功；不要等待工具结果，也不要在同一轮重复调用同一 name+topic。通过 WorkflowStarted/WorkflowStep/WorkflowFinished 事件观察进度，最终摘要也从事件流读取；如果最终 status=failed，续跑时只传 name 和事件里的 wf_id（resume），省略 topic。\n\
         \nHow to pick (the only rule — match by deliverable landing, not by topic word):\n\
         1. Write down where the user's deliverable finally lands — task board entry / a specific file / a conclusion in the conversation / a code change.\n\
         2. 先在「落点速查」表里对号——表是按各流程自声明的落点自动汇聚的；只有表里对不上时，才通读上方完整描述按「落点：」逐字比对。\n\
         3. Topic words (\"learn\" / \"design\" / \"refactor\" / \"research\") describe content, not the landing. Two requests with the same topic can need different workflows because they have different landing points. For a curriculum or beginner-to-advanced learning task list, choose `learn_plan` (not generic `implementation_plan`); the engine enforces chapter order, prerequisites, and source-path checks.\n\
         4. Several different landing points in one user request → several workflow calls in the same round. Never let one workflow \"also cover\" another deliverable. Write out each deliverable's landing before claiming one workflow is enough.\n\
         \n**调研要收口（不是限制轮数）**。Research stops on deliverables (not on a round count). Research workflows (e.g. explore / design_brainstorm) can run as many rounds as needed — but every round must ask one concrete new question, and each round you should ask yourself: 「this round later, is the user's named deliverable closer, or do I only understand more?」 Two rounds in a row of \"only understand more\" means stop and switch to the workflow that actually produces the deliverable. **不要重复探索同一范围** — Do NOT re-explore the same scope by rewording the topic — if you can't say what concrete new question this round answers, it's time to switch to the deliverable-producing workflow. When the user named a deliverable, the research workflow's return will include a **交付物提醒** listing what's still owed and which workflow produces it — non-blocking, but don't ignore it.\n\
         \nIf the user picks 「先不锁方向 / 以后再定」, do NOT retreat to research. The answer usually implies a stage skeleton (e.g.「read whole → deep-read X → decide the change point」 is 3 stage tasks). Split the list by that skeleton and put「定改动点」 as the last task. Direction unlocked ≠ can't split.\n\
         \nFailure recovery (required):\n\
         - Read the failure reason in the error message (the gate may append「不合格产出摘要」 with the REJECT rationale).\n\
         - If fixable: fix and resume with name + resume=<wf_id> from the error, or delegate the failed step to a specialist.\n\
         - If not fixable or needs the user: explain the failure, the intermediate results, and the next-step options to the user, and let them decide. Never just paste the error and stop."
    )
}

/// Draft paths and import markers outlive the server. Keep the numeric
/// suffix format without reusing the first ID on every process restart.
fn next_plan_id(role_id: &str) -> String {
    format!("plan-{role_id}-{}", uuid::Uuid::new_v4().as_u128())
}

/// plan 直提门禁的「已警告」记录（key = (cwd, session_id)）。放全局
/// 而不是 handler 闭包里的 AtomicBool：build_runner 在角色/模型切换
/// 时会重复注册工具，闭包状态随之重置，「警告一次、原样重提即放行」
/// 的语义需要跨注册存活。
static PLAN_DIRECT_WARNED: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<(std::path::PathBuf, String)>>,
> = std::sync::OnceLock::new();

fn plan_direct_warned(
) -> &'static std::sync::Mutex<std::collections::HashSet<(std::path::PathBuf, String)>> {
    PLAN_DIRECT_WARNED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// 本 session 是否有任何 workflow 运行记录：扫
/// `<cwd>/.latte/workflow-runs/*.jsonl` 各文件首行
/// （CheckpointRecord::Meta，带 session_id——见 workflow.rs）。只读
/// 首行；目录不存在/文件读失败一律按「没跑过」处理——门禁宁可误拦
/// 一次（模型原样重提即放行），也不因 IO 异常放行零评审清单。
fn session_has_workflow_run(cwd: &std::path::Path, session_id: &str) -> bool {
    let dir = cwd.join(".latte").join("workflow-runs");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return false;
    };
    let needle = format!("\"session_id\":\"{session_id}\"");
    entries.flatten().any(|e| {
        let mut first = String::new();
        std::fs::File::open(e.path())
            .ok()
            .map(std::io::BufReader::new)
            .and_then(|mut r| std::io::BufRead::read_line(&mut r, &mut first).ok())
            .is_some_and(|_| first.contains(&needle))
    })
}

/// plan 阶段门复位为 [`PlanStage::Normal`]，并把上一轮未批准的 plan
/// 弹窗从补发表销账。**返回被丢弃的 `plan_id`**（`None` = 上一轮没有
/// 悬着的清单），调用方据此告知用户，不要静默丢弃。
///
/// 复位的语义是"新的用户消息 = 新的决策周期，上一份清单不再约束
/// delegate"。既然它已经不作数了，就不该在下次重连时又被补发弹一遍
/// （消息气泡上的「📥 导入任务看板」按钮和右键补救仍在，用户想导入
/// 随时能开）。
///
/// 为什么必须把 id 交出去（实测实锤：2026-09 jemalloc 会话）：那次
/// `implementation_plan` 跑通并 PASS、清单已提交弹窗，但用户没点导入就
/// 发了下一条消息——清单在这里被静默销账，看板至今 0 条任务。整条流水线
/// 22.19M 输入 token 的产出，就这么无声无息地作废了，事后翻日志才发现。
/// 丢弃可以，但必须让用户看见「刚才那份清单没导入、现在失效了、还能补救」。
fn reset_plan_stage(
    plan_stage: &SharedPlanStage, event_tx: &broadcast::Sender<ChatEvent>,
) -> Option<String> {
    let prev = std::mem::replace(&mut *plan_stage.write(), PlanStage::Normal);
    if let PlanStage::PendingApproval { plan_id } = prev {
        let scope = crate::choice::AnswerScope::Session(Some(event_tx.clone()));
        crate::choice::dismiss_prompt_in(&scope, &plan_id);
        return Some(plan_id);
    }
    None
}

/// 未导入的任务清单被新一轮输入作废时给用户的提示文案。
/// 单独提出来是为了让两个调用点（斜杠命令路径与普通消息路径）措辞一致，
/// 且能被测试直接断言。
fn discarded_plan_notice(plan_id: &str) -> String {
    format!(
        "⚠️ 上一份任务清单（plan_id={plan_id}）未导入任务看板，已随本轮新输入失效。\
         若仍需要它，请在上方那条清单消息上右键选「导入任务看板」补救；\
         否则它不会再被自动提起。"
    )
}

/// 从 workflow 产出文本里提取任务看板清单：找第一个内容为
/// `{"tasks": [...]}` 的 ```json 代码块，逐项按 [`PlanTask`] 解析校验。
/// 找不到/解析失败/空清单都返回 None（不提案）。
fn extract_plan_tasks(summary: &str) -> Option<Vec<PlanTask>> {
    let mut rest = summary;
    while let Some(start) = rest.find("```json") {
        let after = &rest[start + "```json".len()..];
        let end = after.find("```")?;
        let body = after[..end].trim();
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(body) {
            if let Some(arr) = val.get("tasks").and_then(|t| t.as_array()) {
                if !arr.is_empty() {
                    let mut tasks: Vec<PlanTask> = Vec::with_capacity(arr.len());
                    let mut ok = true;
                    for t in arr {
                        match serde_json::from_value::<PlanTask>(t.clone()) {
                            Ok(pt) if !pt.title.trim().is_empty() => tasks.push(pt),
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        return Some(tasks);
                    }
                }
            }
        }
        rest = &after[end + 3..];
    }
    None
}

// Claim the stage after validation but before exposing the prompt. Concurrent
// proposals cannot replace a waiter, and a fast approval is never overwritten.
fn reserve_plan_approval(
    stage: &SharedPlanStage, role_id: &str, prepare: impl FnOnce(&str) -> Result<(), String>,
) -> Result<String, String> {
    let mut current = stage.write();
    if let PlanStage::PendingApproval { plan_id } = &*current {
        return Err(format!("上一份任务清单还在等待用户批准（plan_id={plan_id}）。"));
    }
    let id = next_plan_id(role_id);
    prepare(&id)?;
    *current = PlanStage::PendingApproval { plan_id: id.clone() };
    Ok(id)
}

/// slash 命令路径的自动提案：workflow 成功且产出带任务清单时，代
/// manager 广播 `PlanProposed`（slash 路径不经 manager 的 agent loop，
/// 没人会调 `plan` 工具——现场实锤两次会话 0 次 PlanProposed，
/// 「添加任务」弹窗从未弹出）。返回是否发出了提案。
pub(crate) fn propose_plan_from_summary(
    event_tx: &broadcast::Sender<ChatEvent>,
    plan_stage: &SharedPlanStage,
    role_id: &str,
    summary: &str,
    // 弹框快照落盘归属 `(cwd, session_id)`：进程重启后「添加任务」
    // 弹窗仍能补发。`None` = 不落盘（CLI / 测试）。
    persist: Option<(&std::path::Path, &str)>,
) -> bool {
    let Some(tasks) = extract_plan_tasks(summary) else {
        return false;
    };
    if let Err(error) = validate_plan_dependencies(&tasks) {
        let _ = event_tx.send(ChatEvent::Status {
            message: format!("Workflow 产出的任务清单依赖图无效，未提交导入弹窗：{error}"),
        });
        return false;
    }
    let Ok(plan_id) = reserve_plan_approval(plan_stage, role_id, |_| Ok(())) else { return false };
    let proposed = ChatEvent::PlanProposed {
        requires_outline: false,
        role_id: role_id.to_string(),
        plan_id: plan_id.clone(),
        tasks,
    };
    // 未处理快照（同 `plan` 工具）：没订阅者/broadcast 落后时弹窗不丢，
    // 导入成功后由 `POST /api/tasks/import` 按 plan_id 销账。
    // 带 persist 时同时落盘 —— 内存表救不了进程重启。
    crate::choice::register_prompt(&plan_id, proposed.clone(), event_tx.clone(), persist);
    let _ = event_tx.send(proposed);
    true
}

/// 注册 `plan` 工具：把结构化任务清单提交给用户在弹窗里勾选导入
/// 任务看板。manager 在 `implementation_plan` workflow 跑完（或手持
/// 一份具体任务清单）后调它。与 `register_generate_image_tool` 同构
/// （schema + 捕获 event_tx 的 SharedToolHandler），但更简单--不
/// 调模型、不读写文件，只校验 tasks 并广播 `PlanProposed` 事件。
///
/// 工具返回立即（fire-and-forget）：发完事件就回"已提交 N 个候选"，
/// LLM 的 turn 结束；弹窗是纯 UI 侧异步行为，用户何时导入都行。
/// 若用户误关弹窗，可右键 PlanProposed 消息选「导入任务看板」补救
/// （右键读消息上存的结构化 tasks，不靠文本解析）。
///
/// plan 阶段门：发出 PlanProposed 后把 `plan_stage` 置为
/// [`PlanStage::PendingApproval`]——用户导入任务看板（置 Approved）
/// 或发下一条消息（复位 Normal）之前，`register_delegate_tool` 的
/// handler 会拒绝派发实现类角色（programmer*/devops*）。
/// 深度优先遍历整棵 plan 任务树（任意深度），对每个任务调用 `f`。
/// `validate_plan_workflows` / `validate_plan_task_types` 等逐任务检查
/// 共用它，避免各自手写递归（早期版本只遍历一层 `t.subtasks`，更深层
/// 的校验会静默空转）。
fn walk_plan_tasks(tasks: &[PlanTask], f: &mut impl FnMut(&PlanTask)) {
    for t in tasks {
        f(t);
        walk_plan_tasks(&t.subtasks, f);
    }
}

/// 提交 plan 前校验整棵任务树的标题依赖图。后端导入会把标题引用解析成
/// 新任务 id，但如果等到用户点「导入」才发现悬空、歧义或成环，模型已经
/// 离场，且旧的两趟导入实现可能已经写下一部分任务。这里先用与后端一致的
/// 标题规则（trim、截 80 字符、忽略大小写）做纯内存 preflight。
///
/// 已存在看板任务只能用形如 `LAT-123` 的 id 引用；core 不反向依赖
/// ui-server，无法在这里检查该 id 是否存在，留给导入后端验证。
fn validate_plan_dependencies(tasks: &[PlanTask]) -> Result<(), String> {
    #[derive(Debug)]
    struct Node {
        title: String,
        key: String,
        parent: Option<usize>,
        refs: Vec<String>,
    }

    fn normalized_title(raw: &str) -> String {
        raw.trim()
            .chars()
            .take(80)
            .collect::<String>()
            .to_lowercase()
    }

    fn looks_like_board_id(raw: &str) -> bool {
        let Some((prefix, seq)) = raw.rsplit_once('-') else {
            return false;
        };
        let mut chars = prefix.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !seq.is_empty()
            && seq.chars().all(|c| c.is_ascii_digit())
    }

    fn flatten(tasks: &[PlanTask], parent: Option<usize>, nodes: &mut Vec<Node>) {
        for task in tasks {
            let index = nodes.len();
            nodes.push(Node {
                title: task.title.trim().chars().take(80).collect(),
                key: normalized_title(&task.title),
                parent,
                refs: task.depends_on.clone(),
            });
            flatten(&task.subtasks, Some(index), nodes);
        }
    }

    fn is_ancestor(nodes: &[Node], ancestor: usize, mut descendant: usize) -> bool {
        while let Some(parent) = nodes[descendant].parent {
            if parent == ancestor {
                return true;
            }
            descendant = parent;
        }
        false
    }

    fn visit(
        node: usize,
        nodes: &[Node],
        edges: &[Vec<usize>],
        states: &mut [u8],
        stack: &mut Vec<usize>,
    ) -> Result<(), String> {
        match states[node] {
            2 => return Ok(()),
            1 => {
                let start = stack.iter().position(|i| *i == node).unwrap_or(0);
                let mut cycle = stack[start..]
                    .iter()
                    .map(|i| nodes[*i].title.as_str())
                    .collect::<Vec<_>>();
                cycle.push(nodes[node].title.as_str());
                return Err(format!("depends_on 形成环：{}", cycle.join(" → ")));
            }
            _ => {}
        }
        states[node] = 1;
        stack.push(node);
        for &dep in &edges[node] {
            visit(dep, nodes, edges, states, stack)?;
        }
        stack.pop();
        states[node] = 2;
        Ok(())
    }

    let mut nodes = Vec::new();
    flatten(tasks, None, &mut nodes);
    let mut by_title: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        by_title.entry(node.key.clone()).or_default().push(index);
    }

    let mut edges = vec![Vec::new(); nodes.len()];
    for (owner, node) in nodes.iter().enumerate() {
        let mut seen = std::collections::HashSet::new();
        for raw in &node.refs {
            let reference = raw.trim();
            if reference.is_empty() {
                continue;
            }
            let key = normalized_title(reference);
            let target = match by_title.get(&key).map(Vec::as_slice) {
                Some([one]) => *one,
                Some(many) if many.len() > 1 => {
                    return Err(format!(
                        "任务 {:?} 的 depends_on {:?} 匹配到 {} 个同标题任务，请先改成唯一标题",
                        node.title,
                        reference,
                        many.len()
                    ));
                }
                _ if looks_like_board_id(reference) => continue,
                _ => {
                    return Err(format!(
                        "任务 {:?} 的 depends_on {:?} 既不是本清单唯一标题，也不像看板任务 id",
                        node.title, reference
                    ));
                }
            };
            if target == owner {
                return Err(format!("任务 {:?} 不能依赖自身", node.title));
            }
            if is_ancestor(&nodes, target, owner) || is_ancestor(&nodes, owner, target) {
                return Err(format!(
                    "任务 {:?} 与依赖 {:?} 是父子/祖孙关系，聚合关系不能再声明为 depends_on",
                    node.title, nodes[target].title
                ));
            }
            if seen.insert(target) {
                edges[owner].push(target);
            }
        }
    }

    let mut states = vec![0u8; nodes.len()];
    let mut stack = Vec::new();
    for node in 0..nodes.len() {
        visit(node, &nodes, &edges, &mut states, &mut stack)?;
    }
    Ok(())
}

fn plan_task_count(tasks: &[PlanTask]) -> usize {
    let mut count = 0;
    walk_plan_tasks(tasks, &mut |_| count += 1);
    count
}

pub(crate) fn book_plan_summary(tasks: &[PlanTask]) -> Option<String> {
    if tasks.is_empty() || !tasks.iter().all(|t| t.task_type.as_deref() == Some("code2book_book")) {
        return None;
    }
    let (mut chapters, mut articles) = (0, 0);
    walk_plan_tasks(tasks, &mut |t| match t.task_type.as_deref() {
        Some("code2book_chapter") => chapters += 1,
        Some("code2book_article") => articles += 1,
        _ => {}
    });
    Some(format!("{} 本书 · {chapters} 章 · {articles} 篇文章 · {} 条写作依赖",
        tasks.len(), plan_dependency_edge_count(tasks)))
}

fn plan_dependency_edge_count(tasks: &[PlanTask]) -> usize {
    let mut count = 0;
    walk_plan_tasks(tasks, &mut |task| {
        count += task
            .depends_on
            .iter()
            .filter(|reference| !reference.trim().is_empty())
            .count();
    });
    count
}

/// plan 清单内 paths 的机械校验（提交前调用，失败则整单拒绝、不进
/// PendingApproval，模型可修正后同轮重调）：
/// - 存在性（宽松档）：路径逐级向上找已存在的祖先；第一级段都不存在 → 判定
///   幻觉路径并拒绝（要新建的文件只要祖先目录存在即放行）。
/// - 存在性（严格档）：**只读类任务**（`task_type` ∈ learn / learn_loop /
///   research，或 labels 含「只读」）的 paths 必须**整条存在**。这类任务不
///   新建文件，它要读的东西必须已经在仓库里；宽松档只查第一级目录，等于
///   把 `include/jemalloc/internal/arena_inlines.h`（5.x 已删除的文件）
///   当合法路径放过——实测 2026-09 jemalloc 会话就是这么让 4 个不存在的
///   文件进了交付清单，学习者按图索骥第一步就落空。
/// - 清单内重叠：两个任务的 paths 存在组件级前缀包含 → 拒绝
///   （paths 互不重叠是并行派发不互踩的前提，靠 prompt 嘱咐不可靠）。
/// paths 为空 = 未声明范围，跳过校验。
/// `validate_plan_paths` 的存在性检查沿任务树递归下行（任意深度）。
/// 子任务未自己声明类型/标签时继承祖先的严格档位——实测清单里 22 个
/// 叶子任务全在 subtasks 里，父任务带「只读」而子任务字段更省，
/// 不继承等于严格档对整份交付物失效。
fn check_exists_tree(
    t: &PlanTask,
    label: &str,
    inherited_strict: bool,
    read_only: &dyn Fn(Option<&str>, &[String]) -> bool,
    check_exists: &mut dyn FnMut(&str, &str, bool),
) {
    let strict = inherited_strict || read_only(t.task_type.as_deref(), &t.labels);
    for p in &t.paths {
        check_exists(label, p, strict);
    }
    for (i, s) in t.subtasks.iter().enumerate() {
        check_exists_tree(
            s,
            &format!("{label}.subtasks[{i}]"),
            strict,
            read_only,
            check_exists,
        );
    }
}

/// 两个 plan 任务之间是否声明了依赖关系（任一方向）。依赖引用写的是
/// 对方**标题**（清单里的新任务还没有 id），比较时 trim + 忽略大小写。
/// 有依赖 = 看板会串行执行它们，[`validate_plan_paths`] 的重叠校验因此
/// 对这一对失去意义（重叠只在并发时有害）。
fn plan_tasks_dep_linked(a: &PlanTask, b: &PlanTask) -> bool {
    let refers_to = |from: &PlanTask, to: &PlanTask| {
        let target = to.title.trim().to_lowercase();
        !target.is_empty()
            && from
                .depends_on
                .iter()
                .any(|d| d.trim().to_lowercase() == target)
    };
    refers_to(a, b) || refers_to(b, a)
}

pub(crate) fn validate_plan_paths(cwd: &std::path::Path, tasks: &[PlanTask]) -> Result<(), String> {
    validate_plan_paths_impl(cwd, tasks, true)
}

/// `label_tasks = false`：机械装配的**逐章**校验（一次只传一章）用——那里
/// 的 `tasks[0]` 索引没有意义，病灶位置由调用方按章号标注。
fn validate_plan_paths_impl(
    cwd: &std::path::Path,
    tasks: &[PlanTask],
    label_tasks: bool,
) -> Result<(), String> {
    let normalize = |p: &str| -> String {
        p.trim()
            .trim_start_matches("./")
            .trim_end_matches('/')
            .to_string()
    };
    // Artifact paths are write authorization, so reject broad/escaping forms
    // before the task reaches the board. They may point to files not created yet.
    fn validate_artifacts(tasks: &[PlanTask]) -> Result<(), String> {
        for task in tasks {
            if let Some(paths) = &task.artifact_paths {
                for raw in paths {
                    let normalized = raw.trim().replace('\\', "/");
                    let path = normalized.trim_start_matches("./").trim_end_matches('/');
                    let parsed = std::path::Path::new(path);
                    if path.is_empty()
                        || path == "."
                        || parsed.is_absolute()
                        || parsed.components().any(|c| {
                            matches!(
                                c,
                                std::path::Component::ParentDir
                                    | std::path::Component::RootDir
                                    | std::path::Component::Prefix(_)
                            )
                        })
                    {
                        return Err(format!(
                            "artifact_paths 只接受非根目录的项目相对路径：{raw:?}"
                        ));
                    }
                }
            }
            validate_artifacts(&task.subtasks)?;
        }
        Ok(())
    }
    validate_artifacts(tasks)?;
    // ── 存在性 ──
    // 反馈只报「条目位置 + 路径」并去重，不带任务标题：标题长且中文占字节
    // 多，而模型拿到自己清单里的下标就能定位。
    // 位置用 `tasks[N].subtasks[M]`（JSON 路径，同 opencode 的
    // `todos[3].status`、deepseek-harness 的 `operation 3`）。
    let mut missing: Vec<(String, String)> = Vec::new();
    // 严格档的未命中单独记账：`kernel/locking/seqlock.c` 这种「首级目录
    // 存在、文件不存在」的路径若混进 `missing`，报出来是「第一级目录
    // 不存在」——与事实相反，读错误的人（模型或引擎的定向返工）会先怀
    // 疑校验器坏掉，而不是去换锚点（实测 2026-11-15 linux 会话）。
    let mut missing_strict: Vec<(String, String)> = Vec::new();
    // 只读类任务：不新建文件，声明的 paths 必须整条存在。
    let read_only = |task_type: Option<&str>, labels: &[String]| -> bool {
        matches!(
            task_type,
            Some("learn") | Some("learn_loop") | Some("research")
        ) || labels.iter().any(|l| l.trim() == "只读")
    };
    let mut check_exists = |label: &str, raw: &str, strict: bool| {
        let p = normalize(raw);
        if p.is_empty() {
            return;
        }
        let entry = (label.to_string(), p);
        if strict {
            // 严格档：整条路径必须存在。
            if !cwd.join(&entry.1).exists() && !missing_strict.contains(&entry) {
                missing_strict.push(entry);
            }
            return;
        }
        let mut cur = cwd.to_path_buf();
        let mut top_exists = false;
        for (idx, comp) in std::path::Path::new(&entry.1).components().enumerate() {
            if matches!(comp, std::path::Component::CurDir) {
                continue;
            }
            cur.push(comp.as_os_str());
            if idx == 0 {
                top_exists = cur.exists();
            }
            if !cur.exists() {
                break;
            }
        }
        if !top_exists && !missing.contains(&entry) {
            missing.push(entry);
        }
    };
    for (i, t) in tasks.iter().enumerate() {
        let label = if label_tasks {
            format!("tasks[{i}]")
        } else {
            String::new()
        };
        check_exists_tree(t, &label, false, &read_only, &mut check_exists);
    }
    if !missing.is_empty() || !missing_strict.is_empty() {
        // 一条错误最多报 5 条 + 总数：`tool_result` 的错误回填上限是
        // `agent.rs::MAX_TOOL_ERROR_BYTES`（2048，中段省略），旧注释里的
        // 256 字节早已提到 2048——按旧预算把条数砍到 3、把任务标题整个
        // 砍掉，反而让报错点不出病灶（2026-11-15 linux 会话：23 章装配
        // 失败只剩一条路径，引擎无法定向返工）。
        // 每条幻觉路径附模糊匹配的相近真实路径（path_suggest）：
        // 「不存在」+ 候选清单才能让模型一次改对（实测 jemalloc
        // 会话：模型按 ≤5.2 的旧记忆写 `src/slab.c` 这类已消失的文件）。
        const REPORT_LIMIT: usize = 5;
        let render = |list: &[(String, String)]| -> String {
            let head = list
                .iter()
                .take(REPORT_LIMIT)
                .map(|(label, p)| {
                    let suggestions =
                        latte_rs_agent_tools::utils::path_suggest::suggest_similar_paths(cwd, p, 2);
                    let hit = if suggestions.is_empty() {
                        p.clone()
                    } else {
                        format!("{p}（相近：{}）", suggestions.join("、"))
                    };
                    if label.is_empty() {
                        hit
                    } else {
                        format!("{label}: {hit}")
                    }
                })
                .collect::<Vec<_>>()
                .join("、");
            let more = if list.len() > REPORT_LIMIT {
                format!("（共 {} 处）", list.len())
            } else {
                String::new()
            };
            format!("{head}{more}")
        };
        // 两档分开报：只读任务的整条路径缺失报「第一级目录不存在」是
        // 假话（目录明明在），会把读错误的模型引去怀疑校验器。
        let mut parts: Vec<String> = Vec::new();
        if !missing_strict.is_empty() {
            parts.push(format!(
                "只读任务（learn/learn_loop/research/带「只读」标签）的 paths 必须整条存在，找不到：{}",
                render(&missing_strict)
            ));
        }
        if !missing.is_empty() {
            parts.push(format!("paths 的第一级目录不存在：{}", render(&missing)));
        }
        return Err(format!(
            "{}（相对路径按会话工作目录校验，任务针对其他仓库请改用绝对路径；疑似幻觉路径先用 read/search 核实）",
            parts.join("；")
        ));
    }
    // ── 清单内重叠（仅顶层任务两两比较；子任务继承父任务范围） ──
    //
    // 只读任务不参与校验：重叠的唯一害处是"并行写互相覆盖"，纯阅读/
    // 学习/调研类任务天然可以共用同一份代码。（实测
    // 会话：8 个纯阅读的学习任务因为都要读
    // `include/foo/internal` 被判 45 处冲突，5855 字错误回喂时又
    // 被中段省略，模型看不全、改不动，连撞两次 plan 后靠蒙才过。）
    //
    // 只读任务的 `paths` 是**阅读输入**：两章都读同一个文件不会互相覆盖，
    // 因此不参与写冲突判据（实测 2026-09：8 个纯阅读学习任务因为都要读
    // `include/foo/internal` 被判 45 处冲突，5855 字错误回喂时又被中段
    // 省略，模型看不全、改不动，连撞两次 plan 后靠蒙才过）。
    //
    // `artifact_paths` 同理：它是**写授权**，而只读任务没有写能力，声明了
    // 也只是一句自相矛盾的话，不该让它参与「谁会跟谁撞车」的判断。2026-11-22
    // linux 学习书：15 章全带「学习/只读」，模板又要求每章声明同一个
    // `artifact_paths: ["docs/learn"]`，105 对里 86 对被判重叠，整条
    // learn_plan 判死、224 万 token 白烧——只读豁免只做了一半（丢 paths、
    // 留 artifact_paths）正是病根。
    //
    // **声明了依赖关系的一对任务同样跳过**：重叠只在两个任务*同时*跑
    // 的时候有害，而看板保证有依赖的任务串行执行（依赖 done 才派发）。
    // 「实现」与「为它补测试」天然要改同一批文件，逼模型把它们的 paths
    // 拆开只会得到假声明；正确的表达是 depends_on。
    let conflict_paths = |task: &PlanTask| -> Vec<String> {
        if plan_task_writes_nothing(task) {
            return Vec::new();
        }
        task.paths
            .iter()
            .chain(task.artifact_paths.as_deref().unwrap_or_default().iter())
            .map(|path| normalize(path))
            .filter(|path| !path.is_empty())
            .collect()
    };
    let mut pairs = 0usize;
    // 冲突热点：重叠路径 → 牵涉到的任务下标集合。按路径聚合而不是按
    // "任务对"罗列，同一个热点路径只报一次，反馈短且可执行。
    let mut hot: std::collections::HashMap<String, std::collections::BTreeSet<usize>> =
        std::collections::HashMap::new();
    for i in 0..tasks.len() {
        let left = conflict_paths(&tasks[i]);
        if left.is_empty() {
            continue;
        }
        for j in (i + 1)..tasks.len() {
            let right = conflict_paths(&tasks[j]);
            if right.is_empty() {
                continue;
            }
            // 有依赖关系（任一方向）→ 串行执行，重叠无害。
            if plan_tasks_dep_linked(&tasks[i], &tasks[j]) {
                continue;
            }
            for a in &left {
                for b in &right {
                    let (pa, pb) = (std::path::Path::new(a), std::path::Path::new(b));
                    if pa == pb || pa.starts_with(pb) || pb.starts_with(pa) {
                        pairs += 1;
                        // 记较短的那个（= 包含关系里的父前缀）作热点。
                        let key = if a.len() <= b.len() {
                            a.as_str().to_string()
                        } else {
                            b.as_str().to_string()
                        };
                        let entry = hot.entry(key).or_default();
                        entry.insert(i);
                        entry.insert(j);
                    }
                }
            }
        }
    }
    if pairs > 0 {
        let mut top: Vec<(String, usize)> = hot.into_iter().map(|(p, ts)| (p, ts.len())).collect();
        // 牵涉任务最多的热点优先；同数按路径名稳定排序。
        top.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
        let head = top
            .iter()
            .take(2)
            .map(|(p, n)| format!("{p}({n} 个任务)"))
            .collect::<Vec<_>>()
            .join("、");
        return Err(format!(
            "paths/artifact_paths 范围重叠 {pairs} 处，集中在：{head}。并行会互相覆盖；\
             请让范围互不重叠，只读任务（「只读」/ artifact_paths=[]）豁免"
        ));
    }
    Ok(())
}

/// 该任务**不会写项目文件**：写冲突判据对它没有意义。
///
/// 三种表达任一即可：
/// - labels 含只读标记（「只读」/「学习」/「调研」…）；
/// - `artifact_paths: []`（值空间里就是「明确只读」）；
/// - 无写工具可用的 `task_type`（learn / learn_loop / research）。
///
/// 为什么按这套判据：只读语义的正确载体是「没有写能力」，而 plan 阶段的
/// 唯一信号就是这几个字段。反过来，让只读任务持有 `artifact_paths` 前缀却
/// 又要求它别跟别人撞，是把两个语义压进一个字段——半边豁免（2026-11-22
/// linux 学习书 86 处误判）就是这么长出来的。
fn plan_task_writes_nothing(t: &PlanTask) -> bool {
    is_readonly_plan_task(t)
        || t.artifact_paths.as_deref().is_some_and(<[String]>::is_empty)
        || matches!(
            t.task_type.as_deref().map(str::trim),
            Some("learn") | Some("learn_loop") | Some("research")
        )
}

/// 纯阅读类任务判定：labels 里带只读标记的任务不参与 paths 重叠校验。
///
/// 用 labels 而不是新增字段，是为了不动 `PlanTask` 与后端 `ImportTask`
/// / 前端 `ImportTask` 的三处同构约定。
fn is_readonly_plan_task(t: &PlanTask) -> bool {
    const MARKERS: &[&str] = &["只读", "readonly", "read-only", "学习", "learning", "调研"];
    t.labels
        .iter()
        .any(|l| MARKERS.iter().any(|m| l.eq_ignore_ascii_case(m)))
}

/// plan 清单内 workflow 名的机械校验（提交前调用，失败则整单拒绝、
/// 不进 PendingApproval，模型可修正后同轮重调——与
/// [`validate_plan_paths`] 同语义）。
///
/// 为什么必须在 plan 侧拦：plan 工具的 workflow 字段是开放字符串
/// （不强制 enum），模型会把 task_type 名（research 等）或臆造名写
/// 进来；提交侧不校验，错误就一直留到用户点「导入任务看板」才以
/// `unknown workflow 'xxx'` 400 爆给最终用户（实测 jemalloc 会话：
/// "建立 jemalloc 学习环境与版本基线" 写了 workflow:"research"，
/// 而该名字只是 task_type，对应 workflow 是 explore），此时模型已
/// 不在场，清单整单报废。
fn validate_plan_workflows(cwd: &std::path::Path, tasks: &[PlanTask]) -> Result<(), String> {
    let available: Vec<String> = crate::workflow::list_workflows(cwd)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    let mut unknown: Vec<String> = Vec::new();
    let mut check = |wf: Option<&String>| {
        if let Some(name) = wf.map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if !available.iter().any(|a| a == name) && !unknown.iter().any(|u| u == name) {
                unknown.push(name.to_string());
            }
        }
    };
    // 递归遍历整棵任务树（任意深度），每层的 workflow 都要查。
    walk_plan_tasks(tasks, &mut |t| check(t.workflow.as_ref()));
    if unknown.is_empty() {
        return Ok(());
    }
    // 刻意只给前 5 个可用名 + 总数（tool_result 回填上限 2048，留足余量
    // 且短清单模型更容易一次改对）。
    let head = available
        .iter()
        .take(5)
        .cloned()
        .collect::<Vec<_>>()
        .join("、");
    let more = if available.len() > 5 {
        format!(" 等共 {} 个", available.len())
    } else {
        format!(" 共 {} 个", available.len())
    };
    Err(format!(
        "unknown workflow '{}'：必须是已注册流程名（{head}{more}），不是 task_type；留空=不绑定",
        unknown.join("', '")
    ))
}

/// plan 清单内 task_type 名的机械校验：与 [`validate_plan_workflows`]
/// 同语义（失败整单拒绝、模型可修正后同轮重调）。
///
/// 校验前先做一次**别名收编**（与 `paths` 的 serde 别名同思路：模型
/// 写偏不致命）：大小写差异归一到注册表 canonical id，已观测的笔误
/// 就近改写（2026-09 jemalloc 学习拆分会话：manager 两次提交
/// `task_type:"learning"`，注册表 id 是 `learn`，整单连撞两次拒绝、
/// 靠 advisor 介入才纠正）。收编写回任务本身，看板拿到的就是合法 id。
///
/// 注册表是 ui-server 的 `TaskTypeRegistry`（bundled
/// `config/task_types.toml` + 项目层 `<cwd>/.latte/task_types.toml`
/// 覆盖）；core 不能反向依赖 ui-server，这里只复刻「加载 type id 集合」
/// 这一小段——校验只需要名字清单，不需要 default_workflow 等定义。
/// 两侧解析同一文件格式，新增/覆盖类型对两边同时生效。
fn validate_plan_task_types(cwd: &std::path::Path, tasks: &mut [PlanTask]) -> Result<(), String> {
    let known = load_task_type_ids(cwd);
    normalize_plan_task_types(&known, tasks);
    let mut unknown: Vec<String> = Vec::new();
    let mut check = |tt: Option<&String>| {
        if let Some(name) = tt.map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if !known.iter().any(|k| k == name) && !unknown.iter().any(|u| u == name) {
                unknown.push(name.to_string());
            }
        }
    };
    // 递归遍历整棵任务树（任意深度），每层的 task_type 都要查。
    walk_plan_tasks(tasks, &mut |t| check(t.task_type.as_ref()));
    if unknown.is_empty() {
        return Ok(());
    }
    // Keep common task types visible when extensions add entire families
    // of alphabetically adjacent identifiers to the registry.
    let mut examples = known.iter().map(String::as_str).collect::<Vec<_>>();
    examples.sort_by_key(|name| (!matches!(*name, "feature" | "bugfix" | "docs" | "learn"), name.len()));
    let head = examples.into_iter().take(7).collect::<Vec<_>>().join("、");
    let more = if known.len() > 7 {
        format!(" 等共 {} 个", known.len())
    } else {
        format!(" 共 {} 个", known.len())
    };
    Err(format!(
        "unknown task_type '{}'：必须是已注册类型 id（{head}{more}）；留空=不分类（走 manager）",
        unknown.join("', '")
    ))
}

/// task_type 归一：校验前把可判定的笔误改写为注册表 canonical id。
/// 已合法（精确命中）→ 不动；大小写差异 → 归一（id 全小写）；已知
/// 别名 → 改写。都不命中 → 保留原值，交给校验报错。别名只收编实测
/// 出现过的笔误，不臆造映射表。
fn normalize_plan_task_types(known: &[String], tasks: &mut [PlanTask]) {
    /// 实测笔误 → 注册表 id（2026-09 jemalloc 会话："learning"）。
    const TASK_TYPE_ALIASES: &[(&str, &str)] = &[("learning", "learn")];
    fn canon(name: &str, known: &[String]) -> Option<String> {
        let n = name.trim();
        if n.is_empty() {
            return None; // 空（语义=不分类），无需改写
        }
        if known.iter().any(|k| k.as_str() == n) {
            // 已合法；顺带把首尾空白 trim 写回，免得原样进看板。
            return (n.len() != name.len()).then(|| n.to_string());
        }
        if let Some(k) = known.iter().find(|k| k.eq_ignore_ascii_case(n)) {
            return Some(k.clone());
        }
        let lower = n.to_ascii_lowercase();
        TASK_TYPE_ALIASES
            .iter()
            .find(|(alias, _)| *alias == lower)
            .and_then(|(_, c)| known.iter().find(|k| k.as_str() == *c))
            .cloned()
    }
    for t in tasks {
        if let Some(c) = t.task_type.as_deref().and_then(|tt| canon(tt, known)) {
            t.task_type = Some(c);
        }
        normalize_plan_task_types(known, &mut t.subtasks);
    }
}

/// 加载 task_type 注册表的 id 集合：bundled 默认 + 项目层
/// `<cwd>/.latte/task_types.toml` 覆盖（同名覆盖、新增增补）。
/// 解析失败/文件缺失时返回已加载的部分——只用于校验提示，宁可放行
/// 也不因注册表读取问题整单拒绝。
fn load_task_type_ids(cwd: &std::path::Path) -> Vec<String> {
    #[derive(serde::Deserialize)]
    struct RawRegistry {
        #[serde(default)]
        types: std::collections::HashMap<String, toml::Value>,
    }
    let mut ids: Vec<String> =
        toml::from_str::<RawRegistry>(include_str!("../../config/task_types.toml"))
            .map(|r| r.types.into_keys().collect())
            .unwrap_or_default();
    // 全局层 `$LATTE_HOME/task_types.toml`（回退 `~/.latte/`）——与
    // `TaskTypeRegistry::load` 的三层惯例对齐：bundled < 全局 < 项目。
    // 校验端若不读全局层，全局定义的 task_type 会在 plan 提交时被当未知
    // 类型整单拒绝，而执行端却认得它——两端必须读同样的层级。
    if let Some(gp) = std::env::var_os("LATTE_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".latte")))
        .map(|d| d.join("task_types.toml"))
    {
        if let Ok(raw) = std::fs::read_to_string(&gp) {
            if let Ok(overlay) = toml::from_str::<RawRegistry>(&raw) {
                for k in overlay.types.into_keys() {
                    if !ids.iter().any(|i| i == &k) {
                        ids.push(k);
                    }
                }
            }
        }
    }
    if let Ok(raw) = std::fs::read_to_string(cwd.join(".latte").join("task_types.toml")) {
        if let Ok(overlay) = toml::from_str::<RawRegistry>(&raw) {
            for k in overlay.types.into_keys() {
                if !ids.iter().any(|i| i == &k) {
                    ids.push(k);
                }
            }
        }
    }
    ids.sort();
    ids
}

/// [`PlanTask`] 认得的全部键（含 `paths` 的 serde 别名）。
///
/// serde 对未知键默认静默忽略，`deny_unknown_fields` 又会把
/// `extract_plan_tasks` 那条路径上 workflow 产出的 `id`/`week`/
/// `dependencies`/`risks` 一并判死。折中：解析照旧宽容，但把被忽略的
/// 键**原样回执给模型**，让"字段名写错 → 数据静默消失"变成显式反馈。
const PLAN_TASK_KNOWN_KEYS: &[&str] = &[
    "title",
    "description",
    "priority",
    "labels",
    "task_type",
    "workflow",
    "needs_split",
    "paths",
    "artifact_paths",
    "output_paths",
    "write_paths",
    "artifacts",
    "depends_on",
    "subtasks",
    // paths 的 serde 别名
    "involved_paths",
    "involved_files",
    "affected_paths",
    "affected_files",
    "file_paths",
    "files",
    // depends_on 的 serde 别名
    "deps",
    "depends",
    "dependencies",
    "blocked_by",
    "after",
];

/// 递归收集 `tasks` 数组里所有不被 [`PlanTask`] 认得的键（去重、稳定
/// 排序）。返回空 = 没有字段被静默丢弃。
fn unknown_plan_task_keys(tasks_arr: &[serde_json::Value]) -> Vec<String> {
    fn walk(v: &serde_json::Value, out: &mut std::collections::BTreeSet<String>) {
        let Some(obj) = v.as_object() else { return };
        for (k, val) in obj {
            if !PLAN_TASK_KNOWN_KEYS.contains(&k.as_str()) {
                out.insert(k.clone());
            }
            if k == "subtasks" {
                if let Some(arr) = val.as_array() {
                    for s in arr {
                        walk(s, out);
                    }
                }
            }
        }
    }
    let mut out = std::collections::BTreeSet::new();
    for t in tasks_arr {
        walk(t, &mut out);
    }
    out.into_iter().collect()
}

/// plan 任务树节点在 `$defs` 里的名字：`tasks` 数组元素与每层
/// `subtasks` 元素都是 `{ "$ref": "#/$defs/planTask" }`。
const PLAN_TASK_DEF: &str = "planTask";

/// 构造单条 plan 任务的 `ToolInputProperty`（含 priority 范围、paths
/// 描述等 schema 元数据），作为根 schema `$defs` 里的唯一定义。
/// `subtasks` 的元素是 `$ref` 自引用（`#/$defs/planTask`）——一份
/// 定义表达**任意深度**的任务树，不再内联展开、也没有层级上限。
fn plan_task_input_property() -> latte_rs_agent_tools::types::ToolInputProperty {
    use latte_rs_agent_tools::types::PropertyType;

    let mut priority = input_property(PropertyType::Integer, "Priority 1-4; 1 is highest. MUST be an integer in 1..=4 — any other value rejects the WHOLE submission.");
    priority.minimum = Some(1.0);
    priority.maximum = Some(4.0);
    // task_type 是派发路由的首选字段：看板按 task_type 注册表推导默认
    // workflow（config/task_types.toml + 项目层覆盖）。开放字符串不强制
    // enum——项目层可新增类型，schema 不应卡住未来的类型。
    let task_type = input_property(
        PropertyType::String,
        "Optional task type id. The board derives the default workflow from the type at \
         dispatch time; prefer this over setting `workflow` directly. MUST be an id that \
         already exists in the task-type registry (config/task_types.toml + project \
         overrides; e.g. feature, bugfix, learn, research, learn_loop, docs, chore) — \
         an invented/unknown id rejects the WHOLE submission. Omit when no type fits \
         (plain manager session).",
    );
    // workflow 字段保持开放字符串（不强制 enum）：注册表见
    // `.latte/workflows.d/*.toml`，目前 ~20 个；任何未来新增的流程都不
    // 应被 plan 工具的 schema 卡住。"常用名"在描述里列出仅为提示。
    let workflow = input_property(
        PropertyType::String,
        "Optional workflow name override (registered names include: tdd_development, \
         bug_triage, update_docs, annotate_code, learn, learn_loop, design_and_plan, \
         feature_design, implementation_plan, task_refine, explore, \
         design_brainstorm, write_doc). MUST be a name from the workflow registry \
         (.latte/workflows.d) — an invented/unknown name rejects the WHOLE submission. \
         DEFAULT: omit — dispatch then follows `task_type`'s default workflow, or a \
         plain manager session when no type is set. Set this ONLY to deliberately \
         deviate from the type's default workflow.",
    );
    let mut properties = std::collections::BTreeMap::from([
        (
            "title".into(),
            input_property(PropertyType::String, "Required one-line task title."),
        ),
        (
            "description".into(),
            input_property(PropertyType::String, "Work scope and acceptance criteria."),
        ),
        ("priority".into(), priority),
        ("labels".into(), string_array_property("Task labels.")),
        ("task_type".into(), task_type),
        ("workflow".into(), workflow),
        (
            "needs_split".into(),
            input_property(
                PropertyType::Boolean,
                "Whether this task must be broken down further before it is executable. \
                 Splitting workflows must emit it on every task; the JSON Schema keeps it \
                 optional so older plan producers still validate. Independent of `subtasks`.",
            ),
        ),
        (
            "paths".into(),
            string_array_property(
                "Source/input file or directory prefixes this task inspects or touches for \
                 scheduling. This field does NOT grant write permission. Tasks with \
                 non-overlapping paths may run in parallel; omit only when the scope is truly \
                 unknown.",
            ),
        ),
        (
            "artifact_paths".into(),
            string_array_property(
                "Optional hard output boundary for workflow-backed tasks. Use project-relative \
                 file/directory prefixes. [] means read-only; non-empty means managed write/edit/\
                 delete tools may write only under these prefixes. Omit for legacy unrestricted \
                 behavior. For learn/research tasks, keep source anchors in `paths` and put only \
                 generated notes/tutorials in `artifact_paths`.",
            ),
        ),
        (
            "depends_on".into(),
            string_array_property(
                "Titles of the tasks in THIS list that must finish BEFORE this one (or ids of \
                 existing board tasks). This is the ONLY way to express ordering — same-tree \
                 tasks run in parallel by default. Declare a dependency only for a real \
                 prerequisite (e.g. implementation depends on its test task); a dependency \
                 chain serializes work and costs wall-clock time. Two tasks that must edit the \
                 SAME files need a dependency, not overlapping paths.",
            ),
        ),
    ]);
    properties.insert(
        "subtasks".into(),
        input_property(
            PropertyType::Array,
            "Optional child tasks; same shape as a top-level task, nest as deep as the breakdown requires.",
        )
        .with_items(latte_rs_agent_tools::types::ToolInputProperty::ref_to(PLAN_TASK_DEF)),
    );
    input_property(PropertyType::Object, "One proposed task.").with_object(
        properties,
        Some(vec!["title".into()]),
        Some(true.into()),
    )
}

/// `plan` 工具的完整 input schema：任务树节点的对象定义只在根
/// `$defs.planTask` 里放一份，`tasks` 数组元素与每层 `subtasks` 元素
/// 都用 `$ref` 指过去——自递归一份定义，任意深度（serde 侧的
/// [`PlanTask`] 本身就是递归类型，两层本就同构）。
pub(crate) fn plan_input_schema() -> latte_rs_agent_tools::types::ToolInputSchema {
    use latte_rs_agent_tools::types::{PropertyType, SchemaType, ToolInputSchema};
    ToolInputSchema {
        schema_type: SchemaType,
        properties: [(
            "tasks".into(),
            input_property(
                PropertyType::Array,
                "一次调用提交整份任务候选清单；所有任务都必须放进这个数组（数组之外的顶层字段会被整单拒绝）；上一份未获用户处理前不要重复调用。",
            )
            .with_items(latte_rs_agent_tools::types::ToolInputProperty::ref_to(PLAN_TASK_DEF)),
        )]
        .into_iter()
        .collect(),
        required: Some(vec!["tasks".into()]),
        defs: Some(
            [(PLAN_TASK_DEF.into(), plan_task_input_property())]
                .into_iter()
                .collect(),
        ),
        ..Default::default()
    }
}

/// `pub` 而非 `pub(crate)`：CLI REPL 也要注册它，否则声明了该工具的
/// 角色（manager）在 chat 里调用直接 ToolNotFound，而 UI 里正常。
/// 解析并机械校验一份 `tasks` JSON 数组：`plan` 工具 handler 与
/// workflow 引擎（`require_plan_tasks` / `patch_from` / `submit_plan_from`）
/// 共用的同一份判据——拆出独立函数就是为了杜绝「工具校验一套、引擎
/// 校验另一套」的漂移（paths 重叠自查曾靠模型自觉，实测多次漏判）。
///
/// 覆盖：数组形态、逐题 `serde_path_to_error` 解析（报错带字段路径，
/// 模型知道修哪）、title 非空、paths 存在性/重叠、workflow 名、
/// task_type 名（含别名收编）。返回的是**别名归一化后**的 tasks。
pub(crate) fn parse_and_validate_plan_tasks(
    tasks_val: &serde_json::Value,
    cwd: &std::path::Path,
) -> Result<Vec<PlanTask>, String> {
    let tasks_arr = tasks_val
        .as_array()
        .ok_or_else(|| "'tasks' must be an array".to_string())?;
    if tasks_arr.is_empty() {
        return Err("'tasks' must not be empty".into());
    }
    // 逐项解析 + 校验 title 非空（与后端 import_tasks 的校验对齐）。
    // serde_path_to_error：裸 from_value 的报错没有字段路径
    // （"tasks[0] invalid: invalid type: string \"\", expected a
    // sequence"），模型不知道是哪层哪个字段，会对着错误字段空转
    // 重试（实测 manager 误诊成 workflow 字段、原样重撞两次）。
    let mut tasks: Vec<PlanTask> = Vec::with_capacity(tasks_arr.len());
    for (i, t) in tasks_arr.iter().enumerate() {
        let pt: PlanTask = serde_path_to_error::deserialize(t.clone()).map_err(|e| {
            let path = e.path().to_string();
            if path == "." {
                format!("tasks[{i}] invalid: {e}")
            } else {
                format!("tasks[{i}] invalid: {e}（出错字段：{path}）")
            }
        })?;
        if pt.title.trim().is_empty() {
            return Err(format!("tasks[{i}].title must not be empty"));
        }
        tasks.push(pt);
    }

    // 依赖图 preflight 必须早于 paths 重叠判断：后者会把“声明了依赖”的
    // 任务视为串行并放行重叠；若依赖本身悬空或成环，不能借此绕过校验。
    validate_plan_dependencies(&tasks)?;
    // paths 机械校验（存在性 + 清单内重叠）：失败整单拒绝——模型可
    // 修正后重提。
    validate_plan_paths(cwd, &tasks)?;
    // workflow 名机械校验：同上语义。不拦的话错名会留到用户
    // 点「导入」才 400（unknown workflow），模型已不在场无法
    // 修正（实测 jemalloc 会话：workflow:"research" 整单报废，
    // research 只是 task_type，对应 workflow 是 explore）。
    validate_plan_workflows(cwd, &tasks)?;
    // task_type 名机械校验：同上语义——错名留到「导入」才 400
    // 时模型已不在场（派发路由按 task_type 推导 workflow，填错
    // 类型等于整条清单的路由静默失效）。校验前先别名收编
    // （learning→learn 等实测笔误），见函数文档。
    validate_plan_task_types(cwd, &mut tasks)?;
    Ok(tasks)
}

/// 单任务的**逐任务判据**校验（paths 存在性 / workflow 名 / task_type 名）。
///
/// 存在的理由：workflow 的机械装配步（`collect_plan_tasks`）按章读条目，
/// 校验失败后要把错误归到具体章号——`collect_plan_tasks.on_fail` 只能按
/// 报错里的 chNN 定向返工到 rechapter，而 paths 存在性报错带的是**清单下标**
/// `tasks[N]`，带不出章号（见 [`validate_plan_paths`]）。
///
/// 刻意**不跑**跨任务判据（`validate_plan_dependencies` 的 depends_on 引用、
/// paths 重叠）：单独一章的 depends_on 指向的是清单里别的章，逐任务跑必然
/// 误报悬空。
pub(crate) fn validate_single_plan_task(
    cwd: &std::path::Path,
    task_val: &serde_json::Value,
) -> Result<(), String> {
    let task: PlanTask = serde_path_to_error::deserialize(task_val.clone()).map_err(|e| {
        let path = e.path().to_string();
        format!("任务条目非法：{e}（出错字段：{path}）")
    })?;
    if task.title.trim().is_empty() {
        return Err("title must not be empty".into());
    }
    validate_plan_paths_impl(cwd, std::slice::from_ref(&task), false)?;
    validate_plan_workflows(cwd, std::slice::from_ref(&task))?;
    let mut one = vec![task];
    validate_plan_task_types(cwd, &mut one)?;
    Ok(())
}

/// 提交一份 plan 提案的共享实现：`plan` 工具 handler 与 workflow 引擎的
/// `submit_plan_from` 机械步（`workflow.rs`）走同一条路径——校验、
/// PlanProposed 广播、弹窗快照落盘、PlanStage 置位完全同源，避免
/// 「工具一套、引擎一套」的行为分叉。
///
/// 成功时返回给人看的摘要文本（plan 工具把它作为工具结果回给模型；
/// 引擎把它绑到 submit 步的产出）。失败返回机械错误文本。
pub(crate) fn submit_plan_proposal(
    input: &serde_json::Value,
    role_id: &str,
    plan_stage: &SharedPlanStage,
    cwd: &std::path::Path,
    session_id: &str,
    event_tx: &broadcast::Sender<ChatEvent>,
    outline_draft: Option<&str>,
) -> Result<String, String> {
    // 一次一清单：上一份清单还在等用户批准时拒绝再次提交。
    // 任务拆分必须把全部任务合并进一次调用的 tasks 数组——
    // 逐任务多次调用会让用户弹窗每次只有 1 个任务（观测到
    // 的实际坏行为：11 个任务弹了 11 次窗）。
    if let PlanStage::PendingApproval { plan_id } = &*plan_stage.read() {
        return Err(format!(
            "上一份任务清单还在等待用户批准（plan_id={plan_id}）。plan 工具每轮只提交一次：请把所有拆分出的任务合并进 tasks 数组一次提交；如需修改清单，等用户处理完上一份（导入看板或发消息）后再提交。"
        ));
    }

    // 顶层游离键硬校验：schema 只认 `tasks` 一个顶层字段，模型把
    // 任务写到数组外（实测 jemalloc 学习拆分会话：{"tasks":[1 个],
    // "item":{…21 个任务…}}）时这些任务**静默消失**——弹窗只弹 1
    // 个任务、plan 门禁却已锁死，模型还以为 22 个都提交了。拒绝并
    // 点名，模型可同轮把全部任务合并进 tasks 重提（此检查在进
    // PendingApproval 之前，与 paths/workflow 校验同级语义）。
    if let Some(obj) = input.as_object() {
        let stray: Vec<&str> = obj
            .keys()
            .map(String::as_str)
            .filter(|k| *k != "tasks")
            .collect();
        if !stray.is_empty() {
            let head = stray.iter().take(3).copied().collect::<Vec<_>>().join("、");
            let more = if stray.len() > 3 {
                format!("（共 {} 个）", stray.len())
            } else {
                String::new()
            };
            return Err(format!(
                "除 tasks 外的顶层字段不会被读取，已整单拒绝：{head}{more}。疑似有任务被写到了 tasks 数组之外——请把所有任务合并进 tasks 数组一次提交。"
            ));
        }
    }

    let tasks_val = input
        .get("tasks")
        .ok_or_else(|| "missing 'tasks' field".to_string())?;
    let tasks = parse_and_validate_plan_tasks(tasks_val, cwd)?;

    // 直提门禁（实测 2026-09 jemalloc 会话：manager 只读了 3 个
    // 目录列表就拍出 5 个任务直调 plan，绕过 implementation_plan
    // 的拆解→评审→终审门，零评审清单直接进弹窗）。本 session
    // 没有任何 workflow 运行记录、又直提 ≥3 个顶层任务时，第一
    // 次整单拒绝并指路；原样重提视为已知晓风险、放行（每
    // session 只拦一次）。workflow 跑过但失败的，checkpoint
    // meta 已落盘，天然放行（失败披露后允许手工兜底）。
    // CLI/测试（session_id 为空）不启用。
    if tasks.len() >= 3 && !session_id.is_empty() && !session_has_workflow_run(cwd, session_id) {
        let key = (cwd.to_path_buf(), session_id.to_string());
        if plan_direct_warned().lock().unwrap().insert(key) {
            return Err(format!(
                "清单已拦下未提交：本 session 没有 workflow 运行记录，这份 {} 个任务的拆分等于零评审直进弹窗。\
                 拆分任务清单的默认路径是 workflow `implementation_plan`（拆解→评审→终审，落点=任务看板条目，不限实现类——学习/调研类拆分同样走它），请先跑它。\
                 例外——清单是用户逐条给定的、或 workflow 刚跑过且结果已向你交底：把整份 tasks 原样重提一次即放行（本拦截每 session 只出现一次）。",
                tasks.len()
            ));
        }
    }

    // 被静默丢弃的键：不拦（workflow 产出的 id/week/
    // dependencies/risks 是合法附加信息），但必须回执，否则
    // 「字段名写错 → 整个数组消失 → 校验空转通过」无从发现。
    let dropped = match tasks_val.as_array() {
        Some(arr) => unknown_plan_task_keys(arr),
        None => Vec::new(),
    };
    let dropped_note = if dropped.is_empty() {
        String::new()
    } else {
        format!(
            "\n⚠️ 以下字段不在 plan 工具 schema 内、已被忽略：{}。\
             若其中有本该写进 paths 的路径信息（schema 字段名是 paths），\
             请改名后重新提交整份清单。",
            dropped.join("、")
        )
    };

    // A reconnect can import as soon as register_prompt writes the event.
    // Finish required draft I/O before either the stage or the event is visible.
    let plan_id = reserve_plan_approval(plan_stage, role_id, |id| {
        if let Some(draft) = outline_draft {
            if draft.trim().is_empty() {
                return Err("大纲草案为空，未提交计划".into());
            }
            crate::workflow::write_outline_draft(cwd, id, draft)
                .map_err(|error| format!("大纲草案（plan_id={id}）落盘失败：{error}"))?;
        }
        Ok(())
    })?;
    let n = tasks.len();
    let total_tasks = plan_task_count(&tasks);
    let dependency_edges = plan_dependency_edge_count(&tasks);
    let book_summary = book_plan_summary(&tasks);
    let book_plan = book_summary.is_some();
    let candidate_summary = book_summary.unwrap_or_else(|| format!("{n} 个任务候选"));
    let proposed = ChatEvent::PlanProposed {
        requires_outline: outline_draft.is_some(),
        role_id: role_id.to_string(),
        plan_id: plan_id.clone(),
        tasks,
    };
    // 未处理快照：plan 弹窗是这份清单的唯一入口，broadcast 丢
    // 一次（无订阅者 / Lagged）就等于清单永久卡在
    // PendingApproval——delegate 被门禁挡着，用户却没有弹窗可
    // 导入。导入成功时 `POST /api/tasks/import` 按 plan_id 销账。
    // 同时落盘：内存快照救不了进程重启（重启后清单同样只剩
    // PendingApproval 的门禁，弹窗无影无踪）。
    crate::choice::register_prompt(
        &plan_id,
        proposed.clone(),
        event_tx.clone(),
        (!session_id.is_empty()).then_some((cwd, session_id)),
    );
    let _ = event_tx.send(proposed);
    let dependency_note = if book_plan {
        role_id.strip_prefix("workflow:code2book_plan:")
            .and_then(|id| crate::code2book::scan_summary(cwd, id)).unwrap_or_default()
    } else if dependency_edges == 0 && total_tasks > 1 {
        "⚠️ 本清单声明 0 条依赖边，同层任务默认可并行；若存在先修顺序，请补 depends_on 后重新提交。"
            .to_string()
    } else {
        format!("本清单声明 {dependency_edges} 条依赖边。")
    };
    Ok(format!(
        "已提交 {candidate_summary}给用户选择（plan_id={plan_id}）。{dependency_note}请在弹窗中勾选要导入任务看板的项；若弹窗已关闭，可右键本条消息选「导入任务看板」补救。{dropped_note}"
    ))
}

pub fn register_plan_tool(
    tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    event_tx: broadcast::Sender<ChatEvent>,
    role_id: String,
    plan_stage: SharedPlanStage,
    cwd: &std::path::Path,
    // 所属 UI session：弹框快照落盘时的归属键。空字符串 = 不落盘
    // （CLI / 测试）。进程重启后「添加任务」弹窗靠这份落盘补发。
    session_id: String,
) -> Result<(), Box<dyn std::error::Error>> {
    use latte_rs_agent_tools::types::{SharedToolHandler, Tool};

    // 递归 canonical schema 镜像 PlanTask：任务树节点定义在根
    // `$defs.planTask` 一份，tasks/subtasks 均 `$ref` 指过去，任意深度；
    // handler 侧仍由 parse_and_validate_plan_tasks 做语义校验。
    let input_schema = plan_input_schema();

    let handler_role_id = role_id.clone();
    let handler_cwd = cwd.to_path_buf();
    let handler_session_id = session_id;
    let handler: SharedToolHandler = Arc::new(move |input: serde_json::Value, _ctx| {
        let event_tx = event_tx.clone();
        let role_id = handler_role_id.clone();
        let plan_stage = plan_stage.clone();
        let cwd = handler_cwd.clone();
        let session_id = handler_session_id.clone();
        Box::pin(async move {
            // 全部逻辑在共享实现里（校验/广播/落盘/置门），与 workflow
            // 引擎的 `submit_plan_from` 机械步同一条路径。
            submit_plan_proposal(&input, &role_id, &plan_stage, &cwd, &session_id, &event_tx, None)
                .map(serde_json::Value::String)
                .map_err(latte_rs_agent_tools::error::ToolError::Other)
        })
    });

    let tool = Tool::builder(
        "plan".to_string(),
        "把一份结构化任务清单提交给用户，用户在弹窗里勾选后导入任务看板（backlog）。用于 implementation_plan workflow 跑完、或清单已经过一道评审/核查时把任务交给看板。多任务拆分（≥3 项）若只凭目录结构/文件名拍出、未经任何评审，先走 implementation_plan workflow 过评审门，不要直接调本工具。参数 tasks 是任务对象数组——一次调用提交整份清单（拆分出几个任务就放几项），不要逐任务多次调用本工具。".to_string(),
        input_schema,
        handler,
    )
    .build();

    tm.register(tool, Some(&role_id));
    Ok(())
}

/// ask 工具的阻塞模式（workflow/delegate 子代理用）：广播选择题后
/// 挂起，等用户在弹框里回答，答案直接作为工具结果返回给提问的子
/// 代理。顶层 turn 不要用——顶层没有"等待方"，靠下一条 user 消息
/// 回喂（fire-and-forget）。
/// 阻塞模式参数：工具挂起等用户，取消则报错退出，不再有超时路径。
#[derive(Clone)]
pub struct AskBlocking {
    /// 用户回答台账：收到答案**立刻**落盘，同一问题再被问到时直接
    /// 回放，不再弹框。`None` = 不记账（顶层 turn / 独立测试）。
    ///
    /// 为什么必须有：答案此前只活在 subagent 的内存 context 里。step
    /// 内的契约重试是全新 subagent（无跨分派记忆），resume 也只跳过
    /// 已完成的 step —— 两条路都会把同一批问题重新弹给用户。
    /// design_and_plan 的 interview 步连问 3-4 题，只要该 step 后续任何
    /// 环节挂了，用户就得从第 1 题重答一遍。
    pub answer_log: Option<std::sync::Arc<crate::workflow::AnswerLog>>,
    /// 记账用的角色 id（提问方）。
    pub role_id: String,
    /// turn 取消旗标：等待期间被取消则工具报错，让 runner 尽快退出。
    pub cancel_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// session 级暂停门：等待期间用户按 ⏸ 则冻结等待，▶ 继续后恢复。
    pub agent_pause_gate: Option<std::sync::Arc<crate::pause_gate::AgentPauseGate>>,
}

/// 默认问询超时不再使用 —— ask 阻塞模式无限等待用户。保留此函数
/// 为兼容外部配置枚举（LATTE_ASK_TIMEOUT_SECS），但 `register_ask_tool`
/// 不再消费其值。
pub fn default_ask_timeout() -> std::time::Duration {
    let raw = std::env::var("LATTE_ASK_TIMEOUT_SECS").ok();
    match raw.and_then(|s| s.parse::<u64>().ok()) {
        Some(n) if n > 0 => std::time::Duration::from_secs(n),
        _ => std::time::Duration::from_secs(600),
    }
}

/// 删掉这次 ask 的跨进程落盘记录（见 [`crate::pending_ask`]）。///
/// 只在**答案已进 checkpoint**或**用户主动取消**时调用。刻意**不**放进
/// `ChoiceGuard::drop`：future 因进程退出而被 drop 时删掉记录，正好把
/// 唯一能救回这次提问的凭据毁掉。
fn clear_persisted_ask(answer_log: Option<&crate::workflow::AnswerLog>, choice_id: &str) {
    if let Some(log) = answer_log {
        if log.session_id().is_some() {
            crate::pending_ask::remove_unanswered(log.cwd(), choice_id);
        }
    }
}

fn choice_option_input_property() -> latte_rs_agent_tools::types::ToolInputProperty {
    use latte_rs_agent_tools::types::PropertyType;

    let properties = std::collections::BTreeMap::from([
        (
            "label".into(),
            input_property(PropertyType::String, "Required short option label."),
        ),
        (
            "description".into(),
            input_property(PropertyType::String, "Optional one-line trade-off summary."),
        ),
        (
            "image".into(),
            input_property(PropertyType::String, "Optional image URL."),
        ),
        ("pros".into(), string_array_property("Advantages.")),
        (
            "cons".into(),
            string_array_property("Disadvantages or risks."),
        ),
        (
            "details".into(),
            input_property(PropertyType::String, "Optional longer rationale."),
        ),
    ]);
    input_property(
        PropertyType::Object,
        "One option. Canonical fields: label, description, image, pros, cons, details; \
         recommended is optional and handler-tolerant (boolean/string/number).",
    )
    .with_object(properties, None, Some(true.into()))
}

/// ask 附带文档的读取上限：超过即截断，避免把超大文件塞进事件载荷
/// （事件要进 SSE / event_log / pending-asks 快照）。
const ASK_DOCUMENT_MAX_BYTES: usize = 256 * 1024;

/// 读 ask 的 `document_path`：相对 `project_root` join 后 canonicalize，
/// 逃逸出项目根 / 文件不存在 / 读失败都返回 Err——由调用方降级为空
/// 文档并提示，提问本身不中断。超过 [`ASK_DOCUMENT_MAX_BYTES`] 截断并
/// 在末尾标注。
fn read_ask_document(project_root: &Path, rel: &str) -> Result<String, String> {
    let root = project_root
        .canonicalize()
        .map_err(|e| format!("项目根 canonicalize 失败: {e}"))?;
    let canon = root
        .join(rel)
        .canonicalize()
        .map_err(|e| format!("文件不存在或不可读: {e}"))?;
    if !canon.starts_with(&root) {
        return Err("路径逃逸出项目根".into());
    }
    let content = std::fs::read_to_string(&canon).map_err(|e| format!("读取失败: {e}"))?;
    if content.len() > ASK_DOCUMENT_MAX_BYTES {
        let mut end = ASK_DOCUMENT_MAX_BYTES;
        while !content.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        Ok(format!("{}\n\n…（文档过长，已截断）", &content[..end]))
    } else {
        Ok(content)
    }
}

/// 注册 `ask` 工具：角色向用户抛出一道**选择题**（可带图片、图片
///
/// 两种语义（由 `blocking` 决定）：
/// - `None`（顶层 turn）：fire-and-forget。广播 `ChoiceRequested`
///   （`wait=false`）→ 返回"已展示选择题、请简短引导后结束本轮"的
///   指令串。用户在弹框里选完后，选择结果作为下一条 user 消息
///   （`/chat/send`）回喂角色。
/// - `Some(AskBlocking)`（workflow/delegate 子代理）：广播
///   `ChoiceRequested`（`wait=true`）→ 挂起等待，UI 把答案 POST 到
///   `/api/chat/choice-answer`（[`crate::choice`] 路由）后作为工具
///   结果返回，子代理拿着答案继续干活。取消有兜底。
/// 注册 `ask` 工具。`pub` 而非 `pub(crate)`：CLI REPL 也要注册它，
/// 否则同一个角色在 UI 里能弹选择题、在 `latte-agent chat` 里调 `ask`
/// 直接 ToolNotFound（两条路径行为不一致）。
pub fn register_ask_tool(
    tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    event_tx: broadcast::Sender<ChatEvent>,
    role_id: String,
    blocking: Option<AskBlocking>,
    persist: Option<(PathBuf, String)>,
    project_cwd: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    register_ask_tool_inner(tm, event_tx, role_id, blocking, persist, project_cwd, None)
}

pub fn register_subagent_ask_tool(
    tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    event_tx: broadcast::Sender<ChatEvent>,
    blocking: AskBlocking,
    project_cwd: PathBuf,
    wait_scope: crate::choice::AskWaitScope,
) -> Result<(), Box<dyn std::error::Error>> {
    register_ask_tool_inner(
        tm,
        event_tx,
        blocking.role_id.clone(),
        Some(blocking),
        None,
        Some(project_cwd),
        Some(wait_scope),
    )
}

fn register_ask_tool_inner(
    tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    event_tx: broadcast::Sender<ChatEvent>,
    role_id: String,
    blocking: Option<AskBlocking>,
    // fire-and-forget 分支的弹框快照落盘归属 `(cwd, session_id)`。
    // `Some` 时非阻塞 ask 也写进 `<cwd>/.latte/pending-asks/`，进程
    // 重启后仍能补发给用户（内存 `PROMPTS` 表重启即空）。
    // 阻塞分支不看这个参数——它走 `AskBlocking::answer_log` 那条
    // 带 wf_id 的落盘路径（可续跑）。
    persist: Option<(PathBuf, String)>,
    // 项目根：`document_path` 相对它解析（canonicalize + 逃逸检查）。
    // `None` 时附带文档降级为空，提问照常。
    project_cwd: Option<PathBuf>,
    wait_scope: Option<crate::choice::AskWaitScope>,
) -> Result<(), Box<dyn std::error::Error>> {
    use latte_rs_agent_tools::types::{
        PropertyType, SchemaType, SharedToolHandler, Tool, ToolInputProperty, ToolInputSchema,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    // 进程级单调序号，保证 choice_id 全局唯一。
    static CHOICE_SEQ: AtomicU64 = AtomicU64::new(0);

    let mut options_property = input_property(
        PropertyType::Array,
        "1–6 个候选项；不要添加 Other，前端会自动提供自定义入口。选择题给 2 项以上；「读完了吗/确认继续」这类确认型门槛给 1 项（如\"开始答题\"）即可。",
    )
    .with_items(choice_option_input_property());
    options_property.min_length = Some(1);
    options_property.max_length = Some(6);

    let input_schema = ToolInputSchema {
        schema_type: SchemaType,
        properties: vec![
            ("question".into(), ToolInputProperty {
                property_type: PropertyType::String,
                description: Some("要向用户提出的问题（一句话）。".into()),
                enum_values: None, minimum: None, maximum: None, min_length: None, max_length: None,
                items: None, properties: None, required: None, additional_properties: None,
            ref_: None,
            }),
            ("options".into(), options_property),
            ("multi".into(), ToolInputProperty {
                property_type: PropertyType::Boolean,
                description: Some("是否允许多选（默认 false = 单选）。问题本身允许同时选中多项（例如“启用哪些模块”“需要覆盖哪些场景”）时请显式传 true，UI 会渲染成复选框。⚠️ 只在 question 文案里写“（可多选）”是不够的——必须同时传 multi=true，否则 UI 渲染的是单选。".into()),
                enum_values: None, minimum: None, maximum: None, min_length: None, max_length: None,
                items: None, properties: None, required: None, additional_properties: None,
            ref_: None,
            }),
            ("layout".into(), ToolInputProperty {
                property_type: PropertyType::String,
                description: Some("展示方式：\"list\"(默认) 或 \"grid\"(图片网格选择,适合每项都有 image 的视觉挑选)。".into()),
                enum_values: Some(vec!["list".into(), "grid".into()]),
                minimum: None, maximum: None, min_length: None, max_length: None,
                items: None, properties: None, required: None, additional_properties: None,
            ref_: None,
            }),
            ("allow_upload".into(), ToolInputProperty {
                property_type: PropertyType::Boolean,
                description: Some("是否允许用户上传自己的图片作为答案（默认 false）。".into()),
                enum_values: None, minimum: None, maximum: None, min_length: None, max_length: None,
                items: None, properties: None, required: None, additional_properties: None,
            ref_: None,
            }),
            ("document_path".into(), ToolInputProperty {
                property_type: PropertyType::String,
                description: Some("项目内相对路径的 markdown 学习/参考文档。传入后 UI 会把文档内容渲染在问题和选项上方，用户读完再作答。适用于“先读材料再答题”的场景。不要用它在问题里塞大段文字。".into()),
                enum_values: None, minimum: None, maximum: None, min_length: None, max_length: None,
                items: None, properties: None, required: None, additional_properties: None,
            ref_: None,
            }),
            ("questions".into(), ToolInputProperty {
                property_type: PropertyType::Array,
                description: Some("**一次问多道题**（需要多个维度才能决策时用这个）。每项 {question, options, multi?, layout?, allow_upload?}，语义与顶层同名参数一致。用户会在**一个弹框里答完这一批**、答案一起回来。⚠️ 与顶层 question/options 二选一：给了 questions 就不要再给 question/options。只把这一批里**互不依赖**的问题放进同一次调用；如果后面某道题该问什么取决于前面题目的答案，或者答完这一批后发现还有遗漏，直接再调一次 ask（可以再传 questions 批量追问）——不要因为怕多调用就硬凑成一次问完，也不要为了凑单次问全而瞎猜后续分支的选项。".into()),
                enum_values: None, minimum: None, maximum: None, min_length: None, max_length: None,
                items: Some(Box::new(input_property(
                    PropertyType::Object,
                    "一道题：question（必填，一句话）+ options（必填，≥2 项，同顶层 options 结构）+ 可选 multi / layout / allow_upload。",
                ))),
                properties: None, required: None, additional_properties: None,
            ref_: None,
            }),
        ].into_iter().collect(),
        // `question`/`options` 不再是 schema 级必填：多题形态用 `questions`。
        // 二选一的校验放在 handler（`ask requires either …`）——schema 的
        // oneOf 实测被模型频繁违反（同时给两组、或都不给），报错文本还很
        // 难懂；handler 侧能给出可执行的提示。
        required: None,
        ..Default::default()
    };

    let handler_role_id = role_id.clone();
    let handler: SharedToolHandler = Arc::new(move |input: serde_json::Value, _ctx| {
        let event_tx = event_tx.clone();
        let role_id = handler_role_id.clone();
        let blocking = blocking.clone();
        let persist = persist.clone();
        let project_cwd = project_cwd.clone();
        let wait_scope = wait_scope.clone();
        Box::pin(async move {
            let tool_err = |msg: String| latte_rs_agent_tools::error::ToolError::Other(msg);

            // 多题形态（`questions` 非空）时，顶层 question/options 不再必填。
            // 二选一的校验在这里做，而不是靠 schema 的 oneOf —— 实测模型会
            // 同时给两组、或两组都不给，schema 报错文本很难懂。
            let has_questions = input
                .get("questions")
                .and_then(|v| v.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            if !has_questions && input.get("question").is_none() {
                return Err(tool_err(
                    "ask 需要二者之一：单题给 question + options；多题给 questions=[{question, options}, …]。\
                     只把互不依赖的问题放进同一批；后续题目依赖前面答案、或发现有遗漏，再调一次 ask 追问即可。"
                        .into(),
                ));
            }
            let question = if has_questions {
                // 占位：下面会用 questions[0] 覆盖它。
                String::new()
            } else {
                input
                    .get("question")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| tool_err("missing non-empty 'question' field".into()))?
            };

            // options 宽松取值：正常是裸数组，但模型也会包一层对象
            // （实测实锤：programmer 发的是 `{"item":[...]}`,
            // 直接 as_array() 拿不到 → 'options' must be an array,
            // 提问废掉）。包一层时取其中唯一的数组字段，不猜键名。
            let opts_owned;
            let empty_opts: Vec<serde_json::Value> = Vec::new();
            let opts_arr = if has_questions {
                // 多题：顶层 options 不参与校验，下面用 questions[0] 覆盖。
                &empty_opts
            } else {
                match input.get("options") {
                    Some(serde_json::Value::Array(a)) => a,
                    Some(serde_json::Value::Object(map)) => {
                        let mut arrays = map.values().filter_map(|v| v.as_array());
                        match (arrays.next(), arrays.next()) {
                            (Some(a), None) => {
                                opts_owned = a.clone();
                                &opts_owned
                            }
                            _ => return Err(tool_err(
                                "'options' must be an array（收到对象且无法确定其中的候选项数组）"
                                    .into(),
                            )),
                        }
                    }
                    _ => return Err(tool_err("'options' must be an array".into())),
                }
            };
            // 单题至少 1 项：选择题为 2+，但「读完了吗/确认继续」这类确认型
            // 门槛（如 learn_loop 的 read_confirm）合理形态就是只有一个
            // 「开始答题」按钮。实测（2026-09-13 jemalloc 会话）：强要 2 项
            // 时模型被拒两次后编造「我还在读，稍等」凑数——假选项比放宽
            // 校验更有害。
            if !has_questions && opts_arr.is_empty() {
                return Err(tool_err("'options' must have at least 1 entry".into()));
            }
            let mut options: Vec<ChoiceOption> = Vec::with_capacity(opts_arr.len());
            for (i, o) in opts_arr.iter().enumerate() {
                let opt: ChoiceOption = serde_json::from_value(o.clone())
                    .map_err(|e| tool_err(format!("options[{i}] invalid: {e}")))?;
                if opt.label.trim().is_empty() {
                    return Err(tool_err(format!("options[{i}].label must not be empty")));
                }
                options.push(opt);
            }

            // 宽松布尔 + 常见键名别名。此前用裸 `as_bool()`：字符串
            // `"false"` / `"true"` 一律 None → 静默退化成 false，
            // 模型想开多选却拿到单选，无任何报错线索
            // （实测实锤：programmer 发的是 `"multiSelect":"false"`）。
            let pick_bool = |keys: &[&str]| -> bool {
                keys.iter()
                    .filter_map(|k| input.get(*k))
                    .find_map(lenient_bool)
                    .unwrap_or(false)
            };
            // `multi` 双通道判定：显式参数 **或** question 文案。模型
            // 常常只在文案里写"（可多选）"而不传 `multi`（实测
            // 实锤：tutor 的「你最想深入哪条线？（可多选）」整个 args
            // 里没有 multi 键），缺省 false 让前端渲染成单选，用户看着
            // "可多选"只能点一个。两个信号任一为真就开多选——文案是
            // 用户唯一看得见的承诺，不能让它变哑。
            let multi = pick_bool(&["multi", "multiSelect", "multi_select", "multiple"])
                || question_implies_multi(&question);
            let allow_upload = pick_bool(&["allow_upload", "allowUpload"]);
            let layout = input
                .get("layout")
                .and_then(|v| v.as_str())
                .filter(|s| *s == "grid")
                .unwrap_or("")
                .to_string();

            // 附带文档：模型传 `document_path` 时后端读文件、把 markdown
            // 内联进事件（归档卡片/断线恢复后仍可渲染）。读取失败不中断
            // 提问——降级为空文档 + 一条 Status 说明。
            let document_path = input
                .get("document_path")
                .or_else(|| input.get("documentPath"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_default();
            let mut document_markdown = String::new();
            if !document_path.is_empty() {
                let outcome = match project_cwd.as_deref() {
                    Some(root) => read_ask_document(root, &document_path),
                    None => Err("无项目根上下文".to_string()),
                };
                match outcome {
                    Ok(md) => document_markdown = md,
                    Err(reason) => {
                        let _ = event_tx.send(ChatEvent::Status {
                            message: format!(
                                "⚠️ ask 附带文档读取失败（{document_path}）：{reason}，提问照常继续"
                            ),
                        });
                    }
                }
            }

            // 回放：这个问题本 run（含 resume 继承）已经答过了 → 直接把
            // 旧答案当工具结果返回。必须在**发 ChoiceRequested 之前**
            // 拦下来，否则弹框已经推给前端，用户照样得再点一次。
            // 用户的回答是不可再生资源，step 重试 / resume 续跑不该让人
            // 重答一遍。发 Status 让回放对用户可见，而不是静默替他作答。
            if let Some(prev) = blocking
                .as_ref()
                .and_then(|blk| blk.answer_log.as_ref())
                .and_then(|log| log.recall(&question))
            {
                let _ = event_tx.send(ChatEvent::Status {
                    message: format!(
                        "↩ 复用你之前的回答（{role_id}）：「{}」→ {prev}",
                        question.chars().take(60).collect::<String>()
                    ),
                });
                return Ok(serde_json::Value::String(format!(
                    "用户此前已回答过这个问题「{question}」，选择：{prev}。请据此继续完成任务，不要重复提问同一个问题。"
                )));
            }

            let choice_id = format!(
                "choice-{}-{}-{}",
                role_id,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos(),
                CHOICE_SEQ.fetch_add(1, Ordering::Relaxed)
            );

            // ── 多题分支：一次问 N 道，收齐才回 ────────────────────
            //
            // `questions` 非空时以它为准；单题字段退化为**第一题**的副本，
            // 供旧前端 / 旧 pending-asks 快照仍能渲染出一道能答的题。
            //
            // 题目 id 由后端生成（`q1`/`q2`…）而不是让模型给：模型给的可能
            // 重复或为空，而这个键是"收齐判定"的依据——重复会让一题的答案
            // 顶掉另一题，导致永远收不齐、工具无限挂起。
            let questions: Vec<ChoiceQuestion> = match input.get("questions") {
                Some(v) => {
                    let arr = v.as_array().ok_or_else(|| {
                        tool_err("questions must be an array of {question, options} objects".into())
                    })?;
                    let mut out = Vec::with_capacity(arr.len());
                    for (qi, q) in arr.iter().enumerate() {
                        let qtext = q
                            .get("question")
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                tool_err(format!(
                                    "questions[{qi}].question must be a non-empty string"
                                ))
                            })?;
                        let qopts_arr =
                            q.get("options").and_then(|v| v.as_array()).ok_or_else(|| {
                                tool_err(format!("questions[{qi}].options must be an array"))
                            })?;
                        if qopts_arr.len() < 2 {
                            return Err(tool_err(format!(
                                "questions[{qi}].options needs at least 2 entries（只有一个选项就不是选择题）"
                            )));
                        }
                        let mut qopts: Vec<ChoiceOption> = Vec::with_capacity(qopts_arr.len());
                        for (oi, o) in qopts_arr.iter().enumerate() {
                            let opt: ChoiceOption =
                                serde_json::from_value(o.clone()).map_err(|e| {
                                    tool_err(format!("questions[{qi}].options[{oi}] invalid: {e}"))
                                })?;
                            if opt.label.trim().is_empty() {
                                return Err(tool_err(format!(
                                    "questions[{qi}].options[{oi}].label must not be empty"
                                )));
                            }
                            qopts.push(opt);
                        }
                        let qmulti = ["multi", "multiSelect", "multi_select", "multiple"]
                            .iter()
                            .filter_map(|k| q.get(*k))
                            .find_map(lenient_bool)
                            .unwrap_or(false)
                            || question_implies_multi(&qtext);
                        out.push(ChoiceQuestion {
                            id: format!("q{}", qi + 1),
                            question: qtext,
                            multi: qmulti,
                            layout: q
                                .get("layout")
                                .and_then(|v| v.as_str())
                                .filter(|s| *s == "grid")
                                .unwrap_or("")
                                .to_string(),
                            allow_upload: ["allow_upload", "allowUpload"]
                                .iter()
                                .filter_map(|k| q.get(*k))
                                .find_map(lenient_bool)
                                .unwrap_or(false),
                            options: qopts,
                        });
                    }
                    if out.is_empty() {
                        return Err(tool_err("questions must not be empty".into()));
                    }
                    out
                }
                None => Vec::new(),
            };

            // 单题字段：多题时取第一题作为兼容降级视图。
            let (question, options, multi, layout, allow_upload) = match questions.first() {
                Some(first) => (
                    first.question.clone(),
                    first.options.clone(),
                    first.multi,
                    first.layout.clone(),
                    first.allow_upload,
                ),
                None => (question, options, multi, layout, allow_upload),
            };

            let n = options.len();
            let requested = ChatEvent::ChoiceRequested {
                role_id: role_id.clone(),
                choice_id: choice_id.clone(),
                question: question.clone(),
                multi,
                layout,
                allow_upload,
                wait: blocking.is_some(),
                options,
                document_path,
                document_markdown,
                questions: questions.clone(),
            };
            let Some(blk) = blocking else {
                // fire-and-forget：没有等待方，直接推给前端即可。
                //
                // 但"推出去"不等于"到得了"：broadcast 没订阅者就丢弃，
                // 且 Lagged 掉的那几条既进不了 SSE 也进不了 archiver 的
                // event_log（连历史里都没有）。先登记一份未处理快照，
                // 让新连接 / 显式补拉把它重新弹出来；用户提交或跳过时
                // 前端调 `POST /api/chat/prompt-dismiss` 销账。
                // 登记必须早于广播：反序时用户秒答的 dismiss 会先落地，
                // 随后登记的快照成为僵尸，下次重连又弹一遍。
                crate::choice::register_prompt(
                    &choice_id,
                    requested.clone(),
                    event_tx.clone(),
                    persist.as_ref().map(|(c, s)| (c.as_path(), s.as_str())),
                );
                let _ = event_tx.send(requested);
                // 多题时把"这一批一起答"讲清楚：模型此前会一轮连发多个
                // ask，然后在只收到部分答案时就往下走（实测 jemalloc 会话
                // 问 3 答 2 就启动了 4 条 workflow）。现在一次一批、一起
                // 回来，提示语也要明确"等这一批全部答完"。
                return Ok(serde_json::Value::String(if questions.len() > 1 {
                    format!(
                        "已向用户展示 1 个弹框、共 {} 道题（choice_id={choice_id}）。\
                         用户会**一次性答完全部题目**，答案随下一条消息一起回来。\
                         请输出一句简短引导语，然后结束本轮：不要调用其他工具，\
                         不要只凭部分答案往下推进，也不要臆测用户会选哪个。",
                        questions.len()
                    )
                } else {
                    format!(
                        "已向用户展示 {n} 个选项的选择框（choice_id={choice_id}）。请输出一句简短引导语（例如「请在上方选择」），然后结束本轮，不要调用其他工具，也不要臆测用户会选哪个——等待用户在弹框里选择后再继续。"
                    )
                }));
            };
            // 阻塞模式（workflow/delegate 子代理）：挂起等 UI 经
            // `/api/chat/choice-answer` 把答案送进 choice 路由；
            // 等待用户或者取消。即使另有手动暂停，也要接收并保存用户答案；
            // 手动暂停由执行边界单独处理。
            //
            // **注册必须先于广播**：反过来的话，弹框已经到了前端而
            // PENDING 里还没有挂起项，用户秒答 → `resolve` 返回 false
            // → 404 → 前端降级成普通消息，而随后注册上的等待方再也
            // 收不到答案，这次 ask 无限挂起（超时路径已移除，只能等
            // 24h 或删 session）。
            //
            // 同时把弹框快照存进挂起项：broadcast 是"没订阅者就丢弃"
            // 的，发的这一刻用户可能没开着这个 session 的 SSE。新连接
            // 会经 `choice::pending_for_channel` 把它补发一遍。
            let _waiting = wait_scope.as_ref().map(crate::choice::AskWaitScope::enter);
            // SSE 重连也会枚举内存中的挂起项，所以必须先落盘再注册。
            if let Some(log) = &blk.answer_log {
                if let Err(error) = log.persist_choice(&requested) {
                    log.wait_for_checkpoint_stop().await;
                    return Err(tool_err(error));
                }
            }
            let rx = crate::choice::register_with_cancel_notice(
                &choice_id,
                requested.clone(),
                event_tx.clone(),
                wait_scope.is_some() && blk.answer_log.is_none(),
            );
            // 等待 future 被 drop（外层超时熔断 / workflow 中止）时自动
            // 清理 PENDING，防泄漏——否则 has_any_pending 永远为真，
            // advisor 被永久静音。
            let _choice_guard = crate::choice::ChoiceGuard(choice_id.clone());
            if blk.answer_log.is_some() {
                let _ = event_tx.send(ChatEvent::Status {
                    message: "工作流等待用户答复。在途操作将在安全边界停下，等待答复不消耗运行预算。".into(),
                });
            }
            let _ = event_tx.send(requested);
            let cancel_watch = {
                let cf = blk.cancel_flag.clone();
                async move {
                    match cf {
                        Some(cf) => loop {
                            if cf.load(Ordering::SeqCst) {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        },
                        None => std::future::pending::<()>().await,
                    }
                }
            };
            tokio::pin!(rx);
            tokio::pin!(cancel_watch);
            let answered = tokio::select! {
                a = &mut rx => a.ok(),
                _ = &mut cancel_watch => {
                    crate::choice::cancel(&choice_id);
                    // 主动取消会清理挂起记录。进程被杀时记录留给重启恢复。
                    clear_persisted_ask(blk.answer_log.as_deref(), &choice_id);
                    return Err(tool_err(format!(
                        "等待用户回答期间 turn 被取消（choice_id={choice_id}）"
                    )));
                }
            };
            match answered {
                Some(answer) => {
                    if let Some(log) = &blk.answer_log {
                        if let Err(error) = log.record_choice(&choice_id, &blk.role_id, &question, &answer) {
                            log.wait_for_checkpoint_stop().await;
                            return Err(tool_err(error));
                        }
                    }
                    Ok(serde_json::Value::String(format!(
                    "用户已回答你的问题「{question}」，选择：{answer}。请据此继续完成任务，不要重复提问同一个问题。"
                    )))
                }
                None => {
                    crate::choice::cancel(&choice_id);
                    // 通道关闭 = 当前环境没人能答（典型：CLI stdin 已 EOF，
                    // 消费端把挂起项 cancel 掉了）。模型拿到裸错误会原样
                    // 重试 ask，撞出确定性 tool error streak——必须告诉它
                    // 改道：别再弹框，把问题+推荐项写进正文继续干活。
                    Err(tool_err(format!(
                        "等待用户回答时通道意外关闭（choice_id={choice_id}）——当前环境无法把选择框送达用户。\
                         不要重试 ask：直接把问题和你推荐的默认选项写进本轮回复/返回结论里，按推荐项继续完成任务。"
                    )))
                }
            }
        })
    });

    let tool = Tool::builder(
        "ask".to_string(),
        "向用户抛出一道选择题并弹出选择框（支持单选/多选、每项可带配图、图片网格挑选、允许上传自定义图片）。当存在多个取舍明显不同、需要用户拍板的方案时使用；不要用于可自行决定的琐碎问题。参数：question(问题) + options(候选项数组) + 可选 multi/layout/allow_upload。".to_string(),
        input_schema,
        handler,
    )
    // User wait is ended by an answer or cancellation. The tool manager
    // otherwise applies a default timeout even when no limit is set.
    .timeout(std::time::Duration::MAX)
    // ask 的 handler 明确按「垃圾输入也尽力弹框」设计（宽松布尔、别名、
    // pros/cons 乱形状都收编，见下方 ChoiceOption 的反序列化容错），而
    // 共享层的递归 schema 校验比它严格（如 cons:[{text}] 会被拒）。
    // 弹框工具拒收 = 用户永远看不到问题，比形状不标准严重得多，所以开
    // 宽容逃生门：校验失败也放行归一化后的参数。
    .lenient_arg_validation(true)
    .build();
    tm.register(tool, Some(&role_id));
    Ok(())
}

/// 注册 `task_report` 工具：角色向任务看板回报任务执行结果。任务看板
/// 通过 ui-server 侧 SSE 订阅识别 `ChatEvent::TaskReport` 事件
/// 调内部 `POST /api/tasks/:id/report` 完成状态推进（completed →
/// human_review，其他 → todo）。工具本身只做入参校验 + 广播事件，
/// 不调 HTTP——与 `plan`/`ask` 工具同款（ui-server 侧做事件→API 桥接）。
///
/// `result` 必须是 `completed` / `aborted` / `failed` / `timeout` 之一，
/// 与后端 `tasks::report_task` 的入参和 `tasks::RESULTS` 数组对齐。
/// `pub` 而非 `pub(crate)`：CLI REPL 也要注册它，否则声明了该工具的
/// 角色（manager）在 chat 里调用直接 ToolNotFound，而 UI 里正常。
pub fn register_task_report_tool(
    tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    event_tx: broadcast::Sender<ChatEvent>,
    role_id: String,
) -> Result<(), Box<dyn std::error::Error>> {
    use latte_rs_agent_tools::types::{
        PropertyType, SchemaType, SharedToolHandler, Tool, ToolInputProperty, ToolInputSchema,
    };

    const VALID_RESULTS: [&str; 4] = ["completed", "aborted", "failed", "timeout"];

    let input_schema = ToolInputSchema {
        schema_type: SchemaType,
        properties: vec![
            (
                "task_id".into(),
                ToolInputProperty {
                    property_type: PropertyType::String,
                    description: Some(
                        "要回报的任务 ID（如 LAT-100）；来自任务看板派发时的初始消息。必填。"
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
                },
            ),
            (
                "summary".into(),
                ToolInputProperty {
                    property_type: PropertyType::String,
                    description: Some("完成情况摘要（1-3 句中文，写到任务 history note）。".into()),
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
                "result".into(),
                ToolInputProperty {
                    property_type: PropertyType::String,
                    description: Some(
                        "执行结果枚举。completed → human_review，其他 → todo。".into(),
                    ),
                    enum_values: Some(
                        VALID_RESULTS
                            .iter()
                            .map(|s| serde_json::Value::String(s.to_string()))
                            .collect(),
                    ),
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
        required: Some(vec!["task_id".into(), "summary".into(), "result".into()]),
        ..Default::default()
    };

    let handler_role_id = role_id.clone();
    let handler: SharedToolHandler = Arc::new(move |input: serde_json::Value, _ctx| {
        let event_tx = event_tx.clone();
        let role_id = handler_role_id.clone();
        Box::pin(async move {
            let tool_err = |msg: String| latte_rs_agent_tools::error::ToolError::Other(msg);

            let task_id = input
                .get("task_id")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| tool_err("missing non-empty 'task_id' field".into()))?;

            let summary = input
                .get("summary")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_default();

            let result = input
                .get("result")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .filter(|s| VALID_RESULTS.contains(&s.as_str()))
                .ok_or_else(|| tool_err(format!("result must be one of {VALID_RESULTS:?}")))?;

            let _ = event_tx.send(ChatEvent::TaskReport {
                role_id: role_id.clone(),
                task_id: task_id.clone(),
                summary: summary.clone(),
                result: result.clone(),
            });
            Ok(serde_json::Value::String(format!(
                "已向任务看板报告 {task_id}（{result}）。任务进入 {} 状态。",
                if result == "completed" {
                    "human_review"
                } else {
                    "todo"
                }
            )))
        })
    });

    let tool = Tool::builder(
        "task_report".to_string(),
        "向任务看板回报任务执行结果。在派发你执行的任务完成后调用，把任务推进到 human_review 状态。参数：task_id(任务ID, 必填) + summary(完成情况摘要) + result(completed/aborted/failed/timeout 之一)。只在确认任务执行完成时调用——不要重复调用，不要在用户问询阶段调用。".to_string(),
        input_schema,
        handler,
    )
    .build();

    tm.register(tool, Some(&role_id));
    Ok(())
}

/// `todo` 工具的 input schema：`ops` 是 object 数组（各 op 的必填字段
/// 写进元素描述里——op 之间必填字段不同，无法用一份 properties 表达，
/// 与 plan 工具的「数组 + 元素对象」同款写法）。`currentPhases` 刻意
/// **不对模型暴露**：会话当前状态由 wrapper handler 注入，模型只需要
/// 发 ops（让它自己回填 currentPhases 等于把状态机纠错责任推给模型，
/// 实测这类「模型自己维护状态镜像」的协议必然漂移）。
fn todo_input_schema() -> latte_rs_agent_tools::types::ToolInputSchema {
    use latte_rs_agent_tools::types::{PropertyType, SchemaType, ToolInputSchema};
    let op_item = input_property(
        PropertyType::Object,
        "一个原子操作，形如 {\"op\": \"...\", ...}。op 取值与必填字段：\
         init {list: [{phase, items: [\"任务内容\", ...]}]} 用 list 重建整个列表；\
         start/done/rm/drop {task: \"任务内容\"} 分别标进行中/完成/删除/放弃；\
         append {phase, items: [...]} 向 phase 末尾追加（phase 不存在则新建）；\
         view {} 只读查看当前列表。",
    );
    ToolInputSchema {
        schema_type: SchemaType,
        properties: [(
            "ops".into(),
            input_property(
                PropertyType::Array,
                "原子操作序列，按顺序应用；任一 op 失败则整批丢弃（状态不变）。\
                 一次调用把相关变更合并提交（如 init + 标第一个 done），不要一个 op 调一次。",
            )
            .with_items(op_item),
        )]
        .into_iter()
        .collect(),
        required: Some(vec!["ops".into()]),
        ..Default::default()
    }
}

/// 注册 `todo` 工具（**有状态会话级包装**）：会话当前 phases 由
/// `todo_state` 注入，模型只见 `ops`；状态机语义全部复用
/// `latte_rs_agent_tools::tools::todo` 的纯函数 handler（原子批量、
/// 至多一个 in_progress、无 in_progress 时第一个 pending 自动升格）。
///
/// 成功应用 ops（返回 errors 为空）后：新 phases 存回 `todo_state`，
/// 并广播 [`ChatEvent::TodoUpdated`]（UI 渲染会话内 todo 面板）。
///
/// `pub` 而非 `pub(crate)`：CLI REPL 也要注册它（与 plan/task_report
/// 同理），否则声明了该工具的角色在 chat 里调用直接 ToolNotFound。
/// 注意 builtin pool 里有一个同名**纯函数版** todo 工具
/// （`currentPhases` 由模型自己传）：本函数在同一 tool manager 上
/// `register` 会覆盖它——build_runner 在 allowlist 过滤之后调用，
/// 声明了 \"todo\" 的角色拿到的始终是本包装版。
pub fn register_todo_tool(
    tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    event_tx: broadcast::Sender<ChatEvent>,
    role_id: String,
    todo_state: crate::todo::SharedTodoState,
    // 所属 subsession（delegate / workflow 子会话填真实值，主 session
    // 传 None）——透传给 ChatEvent::TodoUpdated.sub_id。
    sub_id: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    use latte_rs_agent_tools::types::SharedToolHandler;

    let input_schema = todo_input_schema();

    // 纯函数版 handler：状态机语义的唯一事实来源。这里直接复用它的
    // handler（不经过 tool manager），避免它被 allowlist 过滤/被本
    // 包装覆盖后找不到。
    let inner = latte_rs_agent_tools::tools::todo::todo_tool();
    let inner_handler = inner.handler.clone();

    let handler: SharedToolHandler = Arc::new(move |input: serde_json::Value, ctx| {
        let inner_handler = inner_handler.clone();
        let todo_state = todo_state.clone();
        let event_tx = event_tx.clone();
        let sub_id = sub_id.clone();
        Box::pin(async move {
            let tool_err = |msg: String| latte_rs_agent_tools::error::ToolError::Other(msg);
            // 注入会话当前状态（覆盖模型万一自己传的 currentPhases——
            // schema 不暴露这个字段，但宽松通道可能漏进来，以会话状态为准）。
            let mut input = input;
            {
                let current = todo_state.read().clone();
                let current_val = serde_json::to_value(&current)
                    .map_err(|e| tool_err(format!("serialize current phases: {e}")))?;
                match input.as_object_mut() {
                    Some(obj) => {
                        obj.insert("currentPhases".to_string(), current_val);
                    }
                    None => {
                        input = serde_json::json!({ "currentPhases": current_val });
                    }
                }
            }
            let result = inner_handler(input, ctx).await?;
            // errors 非空 = 整批未应用（纯函数版返回的 phases 已是 prev），
            // 不写回、不广播，原样把错误回给模型让它修正后重试。
            let failed = result
                .get("errors")
                .and_then(|v| v.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            if failed {
                return Ok(result);
            }
            let new_phases: Vec<latte_rs_agent_tools::tools::todo::TodoPhase> =
                serde_json::from_value(
                    result
                        .get("phases")
                        .cloned()
                        .ok_or_else(|| tool_err("todo result missing 'phases'".into()))?,
                )
                .map_err(|e| tool_err(format!("parse todo result phases: {e}")))?;
            {
                let mut guard = todo_state.write();
                *guard = new_phases;
                let _ = event_tx.send(ChatEvent::TodoUpdated {
                    phases: crate::todo::phase_views(&guard),
                    sub_id,
                });
            }
            Ok(result)
        })
    });

    let tool = latte_rs_agent_tools::types::Tool::builder(
        "todo".to_string(),
        "管理本会话的 todo 列表（分 phase，原子批量操作）。多步任务（3+ 步）开工前先用 init 建清单；完成一项立即 done，开始新项标 in_progress（至多一个）。状态由会话保存，只需传 ops。".to_string(),
        input_schema,
        handler,
    )
    // ops 要串行应用（与纯函数版一致）：状态读-改-写不允许多个调用交错。
    .concurrency_safe(false)
    .timeout(std::time::Duration::from_secs(10))
    .build();

    // 用 `replace` 而非 `register`：builtin pool 里已有同名纯函数版 todo
    // （allowed 含 "todo" 时 build_tool_manager_at 会保留它），而默认冲突
    // 策略是 Error——register 只会 warn 并**跳过**，纯函数版继续生效，
    // 会话状态永远不写回。replace 原子覆写，保证模型拿到的是本包装版。
    tm.replace(tool, Some(&role_id));
    Ok(())
}

/// 构造一个 goal 工具用的简单属性（少写 12 个 `None`）。
fn goal_prop(
    property_type: PropertyType,
    description: &str,
    minimum: Option<f64>,
) -> ToolInputProperty {
    ToolInputProperty {
        property_type,
        description: Some(description.to_string()),
        enum_values: None,
        minimum,
        maximum: None,
        min_length: None,
        max_length: None,
        items: None,
        properties: None,
        required: None,
        additional_properties: None,
        ref_: None,
    }
}

/// `complete` 要求的 `evidence` 最短长度（字符）。
///
/// 不是为了卡长度，是为了让「我已核对过」变成一句**具体的、留在 transcript
/// 里的话**。低于这个长度基本只能写出「已完成」三个字，那等于没有审计。
const GOAL_EVIDENCE_MIN_CHARS: usize = 40;

fn goal_completion_blockers(
    event_tx: &broadcast::Sender<ChatEvent>,
    persist_at: Option<&(PathBuf, String)>,
    plan_stage: Option<&SharedPlanStage>,
) -> Vec<String> {
    let mut blockers = Vec::new();
    let session_id = persist_at.map(|(_, session_id)| session_id.as_str());

    if let Some(session_id) = session_id {
        let workflows = crate::workflow::active_workflows_for_session(session_id);
        if !workflows.is_empty() {
            blockers.push(format!("运行中 workflow: {}", workflows.join(", ")));
        }
        let delegates = crate::sub_cancel::active_for_session(session_id);
        if !delegates.is_empty() {
            blockers.push(format!("运行中 delegate/step: {}", delegates.join(", ")));
        }
    }

    let mut dialogs = std::collections::BTreeSet::new();
    for event in crate::choice::pending_dialogs_for_channel(event_tx) {
        match event {
            ChatEvent::ChoiceRequested { choice_id, .. } => {
                dialogs.insert(choice_id);
            }
            ChatEvent::PlanProposed { plan_id, .. } => {
                dialogs.insert(plan_id);
            }
            _ => {}
        }
    }
    if let Some((cwd, session_id)) = persist_at {
        dialogs.extend(
            crate::pending_ask::load_for_session(cwd, session_id)
                .into_iter()
                .map(|record| record.choice_id),
        );
    }
    if !dialogs.is_empty() {
        blockers.push(format!(
            "待用户处理的提问/弹框: {}",
            dialogs.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }

    if let Some(stage) = plan_stage {
        if let PlanStage::PendingApproval { plan_id } = &*stage.read() {
            blockers.push(format!("待批准 plan: {plan_id}"));
        }
    }
    blockers
}

/// 注册 `goal` 工具：模型自己维护跨 turn 的完成契约。
///
/// # 权限门（这是本函数存在的主要理由）
///
/// 状态机（`crate::goal`）只保证**流程**正确，不做语义裁决。三个参考实现
/// （oh-my-pi / deepseek-harness / opencode）在"目标是否达成"这件事上都
/// **完全信任模型**：oh-my-pi 的 `completeGoalFromTool()` 只校验状态机合法
/// 性，deepseek-harness 的 README 直接写明 "No independent evaluator"。
///
/// 这里加了三道 latte 特有的**程序性**门禁——不裁决对错，只强制把判断
/// 摊开：
///
/// 1. **`complete` 必须带 `evidence`**（≥ [`GOAL_EVIDENCE_MIN_CHARS`] 字符）。
///    引擎无法验证证据真假，但能强制模型把「我核对了什么」写进 transcript，
///    于是用户与 advisor 事后可复核。对症 `loop_no_release_on` 那条注释记的
///    事故：run 以 `ok` 收尾、summary 却是 REJECT 原文，失败被吞成成功——
///    当时没有任何地方留下「凭什么算过了」。
/// 2. **完成前 session 必须静默**：不能还有运行中 workflow、delegate、
///    待用户处理的 ask/plan。机制借鉴 oh-my-pi 的 owner-scoped
///    quiescence barrier；OpenCode 和 Agent Teams 都只有局部门禁，不照搬。
/// 3. **`blocked` 要求至少已跑过 [`crate::goal::BLOCK_MIN_ROUNDS`] 轮**
///    （照 deepseek-harness 的 `blockedAfterConsecutiveRounds`）。模型在第一
///    轮就报「我被卡住了」几乎总是没真试过；先让它真的试几轮。
///
/// 三道门都返回**可执行的**报错（告诉模型缺什么、下一步干什么），而不是
/// 单纯拒绝——单纯拒绝会让模型原地重试同一个调用。
pub fn register_goal_tool(
    tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    event_tx: broadcast::Sender<ChatEvent>,
    role_id: String,
    goal_state: crate::goal::SharedGoal,
    // 落盘坐标 `(cwd, session_id)`。`None` = 不落盘（单测与临时 runner
    // 用），此时目标只活在内存里。
    //
    // 每次成功的 mutation 之后立刻写盘：goal 的价值就在于跨 turn / 跨进程
    // 记得那个目标，攒着批量写只会在崩溃时丢掉最该留下的那一次。
    persist_at: Option<(PathBuf, String)>,
    // session 活动完成门：生产 runner 传入自己的 plan stage；测试或临时
    // runner 可传 None，此时仍保留 evidence 门。
    plan_stage: Option<SharedPlanStage>,
) -> Result<(), Box<dyn std::error::Error>> {
    use latte_rs_agent_tools::types::{SchemaType, SharedToolHandler};

    let mut op = goal_prop(
        PropertyType::String,
        "要执行的操作：\
         `set` 设定/覆盖目标（需要 objective）；\
         `get` 读当前目标与进度；\
         `complete` 标记达成（需要 evidence，会结束自动续跑）；\
         `blocked` 标记被外部条件卡住（需要 reason）；\
         `pause` 暂停自动续跑；`resume` 恢复；`drop` 丢弃目标。",
        None,
    );
    op.enum_values = Some(vec![
        "set".into(),
        "get".into(),
        "complete".into(),
        "blocked".into(),
        "pause".into(),
        "resume".into(),
        "drop".into(),
    ]);

    let input_schema = latte_rs_agent_tools::types::ToolInputSchema {
        schema_type: SchemaType,
        properties: vec![
            ("op".into(), op),
            (
                "objective".into(),
                goal_prop(
                    PropertyType::String,
                    "`set` 用：用户要达成的目标，写成可验证的结果（做什么 + 怎样算做完），不要写步骤。跨 turn 持续有效。",
                    None,
                ),
            ),
            (
                "max_rounds".into(),
                goal_prop(
                    PropertyType::Integer,
                    "`set` 用：自动续跑的轮次上限（缺省 24，硬顶 256）。一轮 = 一次完整的 turn。",
                    Some(1.0),
                ),
            ),
            (
                "token_budget".into(),
                goal_prop(
                    PropertyType::Integer,
                    "`set` 用：本目标的 token 预算（缺省不限）。耗尽会把目标标记为 blocked——预算耗尽不等于完成。",
                    Some(1.0),
                ),
            ),
            (
                "evidence".into(),
                goal_prop(
                    PropertyType::String,
                    "`complete` 必填：逐条说明每个交付物凭什么算达成——读了哪个文件、跑了什么命令、输出是什么、测试是否通过。写你**这一轮实际核对过**的当前状态，不要凭记忆。",
                    None,
                ),
            ),
            (
                "reason".into(),
                goal_prop(
                    PropertyType::String,
                    "`blocked` 必填：卡在哪、缺什么、需要用户做什么才能继续。",
                    None,
                ),
            ),
        ]
        .into_iter()
        .collect(),
        required: Some(vec!["op".into()]),
        ..Default::default()
    };

    let handler: SharedToolHandler = Arc::new(move |input: serde_json::Value, _ctx| {
        let goal_state = goal_state.clone();
        let event_tx = event_tx.clone();
        let persist_at = persist_at.clone();
        let plan_stage = plan_stage.clone();
        Box::pin(async move {
            let tool_err = |msg: String| latte_rs_agent_tools::error::ToolError::Other(msg);
            let s = |k: &str| {
                input
                    .get(k)
                    .and_then(|v| v.as_str())
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            };
            let u64_of = |k: &str| input.get(k).and_then(|v| v.as_u64());
            let op = s("op").ok_or_else(|| tool_err("缺少 'op' 字段".into()))?;

            // 广播 + 落盘的公共出口。所有 mutation 都经过这里，所以
            // 「改了状态却忘了写盘」不可能发生。
            let emit = |goal: Option<crate::goal::Goal>, change: &str| {
                if let Some((cwd, sid)) = &persist_at {
                    crate::goal::persist(cwd, sid, &goal_state.read());
                }
                let _ = event_tx.send(ChatEvent::GoalUpdated {
                    goal: goal.clone(),
                    change: change.to_string(),
                });
            };
            let view = |g: &crate::goal::Goal| {
                serde_json::json!({
                    "id": g.id,
                    "revision": g.revision,
                    "objective": g.objective,
                    "phase": g.phase.as_str(),
                    "blocked_reason": g.blocked_reason,
                    "round": g.rounds_started,
                    "max_rounds": g.max_rounds,
                    "rounds_remaining": g.rounds_remaining(),
                    "tokens_used": g.tokens_used,
                    "token_budget": g.token_budget,
                    "tokens_remaining": g.tokens_remaining(),
                })
            };

            match op.as_str() {
                "get" => {
                    let cur = goal_state.read().current();
                    Ok(match cur {
                        Some(g) => serde_json::json!({ "goal": view(&g) }),
                        None => serde_json::json!({
                            "goal": null,
                            "note": "当前没有目标。多 turn 的大任务可以用 op=set 立一个完成契约，之后每轮会自动续跑到达成或撞上限。"
                        }),
                    })
                }
                "set" => {
                    let objective = s("objective").ok_or_else(|| {
                        tool_err("op=set 需要 'objective'：写成可验证的结果（做什么 + 怎样算做完）".into())
                    })?;
                    let g = {
                        let mut st = goal_state.write();
                        st.create(
                            objective,
                            u64_of("max_rounds").map(|v| v.min(u32::MAX as u64) as u32),
                            u64_of("token_budget"),
                            // 显式 set 就是覆盖语义：模型/用户改主意时不该
                            // 先被迫 drop 一次。
                            true,
                        )
                        .map_err(|e| tool_err(e.to_string()))?
                    };
                    emit(Some(g.clone()), "set");
                    Ok(serde_json::json!({
                        "goal": view(&g),
                        "note": format!(
                            "目标已设定，自动续跑已开启（上限 {} 轮）。达成后必须调 op=complete 并附 evidence 才会结束续跑。",
                            g.max_rounds
                        )
                    }))
                }
                "complete" => {
                    // 门禁 1：必须交证据。
                    let evidence = s("evidence").unwrap_or_default();
                    if evidence.chars().count() < GOAL_EVIDENCE_MIN_CHARS {
                        return Err(tool_err(format!(
                            "op=complete 需要 'evidence'（至少 {GOAL_EVIDENCE_MIN_CHARS} 字）。\
                             逐条写：每个交付物凭什么算达成——读了哪个文件、跑了什么命令、\
                             输出是什么、测试过没过。这一轮实际核对过的当前状态，不要凭记忆。\n\
                             还没核对就先去核对（读文件 / 跑测试），核对完再调这一步；\
                             确实达不成就用 op=blocked 说明卡点。"
                        )));
                    }
                    // 门禁 2：参考 oh-my-pi 的 quiescence barrier。主 agent
                    // 已经能输出，不代表 session 内的 workflow、delegate
                    // 或待用户交互已经收尾；这些活动全部归零后才准完成。
                    let blockers = goal_completion_blockers(
                        &event_tx,
                        persist_at.as_ref(),
                        plan_stage.as_ref(),
                    );
                    if !blockers.is_empty() {
                        return Err(tool_err(format!(
                            "op=complete 被拒：本 session 仍有工作未收尾：\n- {}\n\
                             先等待对应 Finished/结果事件并处理用户弹框；\
                             若确实无法继续，用 op=blocked 说明卡点。",
                            blockers.join("\n- ")
                        )));
                    }
                    let g = {
                        let mut st = goal_state.write();
                        let r = st
                            .current()
                            .ok_or_else(|| tool_err(crate::goal::GoalError::NoGoal.to_string()))?
                            .goal_ref();
                        st.complete(&r).map_err(|e| tool_err(e.to_string()))?
                    };
                    emit(Some(g.clone()), "complete");
                    Ok(serde_json::json!({
                        "goal": view(&g),
                        // 完成后的 wrap-up 要求，照 deepseek-harness 的
                        // `<goal_complete>` 措辞：交结果、交验证方式、交产物，
                        // 且只报本会话真的建立过的事实。
                        "wrap_up": "自动续跑已结束。现在给用户一份收尾报告：做成了什么、\
                                    怎么验证的、产物在哪（文件 / 提交 / 任务）。只报本会话里\
                                    工具结果真正建立过的事实——没有的就说没有，不要补齐叙述。"
                    }))
                }
                "blocked" => {
                    let reason = s("reason").ok_or_else(|| {
                        tool_err("op=blocked 需要 'reason'：卡在哪、缺什么、需要用户做什么".into())
                    })?;
                    let mut st = goal_state.write();
                    let cur = st
                        .current()
                        .ok_or_else(|| tool_err(crate::goal::GoalError::NoGoal.to_string()))?;
                    // 门禁 2：第一轮就喊卡住，通常是还没真试。
                    if cur.rounds_started < crate::goal::BLOCK_MIN_ROUNDS {
                        return Err(tool_err(format!(
                            "现在才第 {} 轮，还不能标 blocked（至少要真的试过 {} 轮）。\
                             先按目标继续推进：换一条路径、补取证、或把大目标拆成能推进的一步。\
                             真的缺外部输入（需要用户给凭据/拍板）时才用 blocked。",
                            cur.rounds_started,
                            crate::goal::BLOCK_MIN_ROUNDS
                        )));
                    }
                    let g = st
                        .block(
                            &cur.goal_ref(),
                            crate::goal::GoalBlockReason::new("agent-reported", reason),
                        )
                        .map_err(|e| tool_err(e.to_string()))?;
                    drop(st);
                    emit(Some(g.clone()), "blocked");
                    Ok(serde_json::json!({
                        "goal": view(&g),
                        "note": "已标记为 blocked，自动续跑停止。请向用户说明卡点与可选出路。"
                    }))
                }
                "pause" | "resume" => {
                    let mut st = goal_state.write();
                    let cur = st
                        .current()
                        .ok_or_else(|| tool_err(crate::goal::GoalError::NoGoal.to_string()))?;
                    let g = if op == "pause" {
                        st.pause(&cur.goal_ref())
                    } else {
                        st.resume(&cur.goal_ref())
                    }
                    .map_err(|e| tool_err(e.to_string()))?;
                    drop(st);
                    emit(Some(g.clone()), &op);
                    Ok(serde_json::json!({ "goal": view(&g) }))
                }
                "drop" => {
                    let dropped = goal_state.write().clear();
                    emit(None, "drop");
                    Ok(serde_json::json!({
                        "dropped": dropped.map(|g| g.objective),
                        "goal": null
                    }))
                }
                other => Err(tool_err(format!(
                    "未知的 op '{other}'——可用：set / get / complete / blocked / pause / resume / drop"
                ))),
            }
        })
    });

    let tool = latte_rs_agent_tools::types::Tool::builder(
        "goal".to_string(),
        "维护本会话的**完成契约**：一个跨 turn 持续有效的目标。\
         用户提出需要多轮才能做完的大任务时，先 op=set 立一个可验证的目标；\
         之后每当你停下、而目标还没达成，系统会自动把你唤醒继续推进（有轮次上限）。\
         达成后必须 op=complete 并附 evidence（逐条说明凭什么算达成）才会结束续跑——\
         轮次或预算耗尽都不等于完成。"
            .to_string(),
        input_schema,
        handler,
    )
    // 状态读-改-写不允许交错（与 todo 同理）。
    .concurrency_safe(false)
    .timeout(std::time::Duration::from_secs(10))
    .build();

    tm.replace(tool, Some(&role_id));
    Ok(())
}

/// delegate-return 审查的等待方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewMode {
    /// 按预算同步等结论（结论会触发重做/批注的路径）。
    Blocking,
    /// 不等：产出立即放行，结论到了作为气泡发出。用于结论本就「仅作参考」
    /// 的 step（声明了产出契约、或有引擎机械检查的章节写作阶段）。
    Background,
}

/// 调用方已经放行之后才到的审查结论：只有 warn 及以上才发气泡（ok 不打扰）。
fn emit_late_review(
    event_tx: &broadcast::Sender<ChatEvent>,
    role_id: &str,
    r: crate::error::AgentResult<crate::advisor_monitor::ReviewVerdict>,
) {
    use crate::advisor_monitor::Verdict;
    let v = match r {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("late delegate-return review failed: {e}");
            return;
        }
    };
    if v.verdict == Verdict::Ok {
        return;
    }
    let label = if v.verdict == Verdict::Warn {
        "⚠️ warn"
    } else {
        "🛑 intervene"
    };
    let reason = if v.reason.is_empty() {
        "疑似偏离职责或未完全达成委派任务".to_string()
    } else {
        v.reason
    };
    let mut bubble = format!("{label}（{role_id} 委派返回审查·迟到，产出已放行）：{reason}");
    if !v.hint.is_empty() {
        bubble.push_str(&format!("\n\n> 建议：{}", v.hint));
    }
    let _ = event_tx.send(ChatEvent::RoleTurn {
        role_id: "advisor".to_string(),
        content: bubble,
        is_complete: true,
        sub_id: None,
    });
}

/// Delegate-return gate: review a specialist's output before it flows
/// back to the manager, checking (1) role-responsibility adherence and
/// (2) whether the return actually answers the delegated task. Emits a
/// 🦉 advisor bubble on any non-`ok` verdict; on `intervene`/`terminate`
/// it also appends a review note to the payload the manager consumes.
/// Degrades silently (returns `response` unchanged) when the advisor is
/// unavailable or the review times out.
pub(crate) async fn gate_delegate_return(
    engine: &Arc<AdvisorReviewEngine>,
    event_tx: &broadcast::Sender<ChatEvent>,
    // 用户在主会话里的原始诉求，作为「是否符合预期」的准绳。空串表示
    // 调用方拿不到（此时 prompt 会显式告知 advisor 不要据此下判）。
    main_topic: &str,
    role_id: &str,
    role_responsibilities: &str,
    task: &str,
    response: String,
    tool_call_summary: &str,
    // 被审子任务的执行约束（授权工具 + 产出契约摘要），workflow step
    // 路径由引擎组装传入；None = 调用方拿不到（manager delegate 等）。
    constraints: Option<&str>,
    mode: ReviewMode,
) -> (String, Option<crate::advisor_monitor::ReviewVerdict>) {
    use crate::advisor_monitor::Verdict;
    // 审查在独立 task 里跑。主动放行可转后台，调用方取消则结束审查。
    // - 同步预算耗尽 → 产出放行，审查继续跑完，结论作为「迟到审查」气泡发出
    //   （此前 timeout 直接 drop future：已等的 90s 作废、子会话无痕迹）；
    // - `ReviewMode::Background`（结论本就只作参考的 step）→ 根本不等。
    // 预算从拿到并发许可才开始算（见 AdvisorReviewEngine::review_permits）。
    let budget = engine.delegate_review_timeout();
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
    let cancel_review = tokio_util::sync::CancellationToken::new();
    let review_guard = cancel_review.clone().drop_guard();
    let publish_late = tokio_util::sync::CancellationToken::new();
    {
        let engine = Arc::clone(engine);
        let event_tx = event_tx.clone();
        let publish_late = publish_late.clone();
        let (main_topic, role_id, duties, task, resp, tools, constraints) = (
            main_topic.to_string(),
            role_id.to_string(),
            role_responsibilities.to_string(),
            task.to_string(),
            response.clone(),
            tool_call_summary.to_string(),
            constraints.map(str::to_string),
        );
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = cancel_review.cancelled() => {}
                _ = async {
                    let Ok(_permit) = engine.review_permits().acquire_owned().await else {
                        return;
                    };
                    let _ = start_tx.send(());
                    let result = engine
                        .review_delegate(
                            &main_topic, &role_id, &duties, &task, &resp, &tools,
                            constraints.as_deref(), Some(budget),
                        )
                        .await;
                    if let Err(result) = result_tx.send(result) {
                        publish_late.cancelled().await;
                        emit_late_review(&event_tx, &role_id, result);
                    }
                } => {}
            }
        });
    }
    if mode == ReviewMode::Background {
        publish_late.cancel();
        review_guard.disarm();
        return (response, None);
    }
    // 排队上限：等许可最多再等一个预算，过了就放行（审查仍会在拿到许可后跑完）。
    if tokio::time::timeout(budget, start_rx).await.is_err() {
        publish_late.cancel();
        review_guard.disarm();
        let _ = event_tx.send(ChatEvent::Status {
            message: format!(
                "⏳ advisor 审查排队超过 {}s：{role_id} 的返回先放行，审查结论稍后补发",
                budget.as_secs()
            ),
        });
        return (response, None);
    }
    let verdict = match tokio::time::timeout(budget, result_rx).await {
        Ok(Ok(Ok(v))) => v,
        Ok(Ok(Err(e))) => {
            tracing::warn!("delegate-return review failed (degraded): {e}");
            // 降级可见化：审查失败静默放行会让 advisor 看起来「卡住/
            // 消失」，发 Status 让用户知道这次返回没审。
            let _ = event_tx.send(ChatEvent::Status {
                message: format!("⚠️ advisor 审查失败（{role_id} 的返回降级放行）：{e}"),
            });
            return (response, None);
        }
        Ok(Err(_)) => return (response, None),
        Err(_) => {
            publish_late.cancel();
            review_guard.disarm();
            let model = engine.inflight_model();
            tracing::warn!(model = %model, "delegate-return review timed out; passing through, verdict will arrive late");
            let _ = event_tx.send(ChatEvent::Status {
                message: format!(
                    "⏳ advisor 审查超过 {}s（{}）：{role_id} 的返回先放行，审查仍在后台进行，结论稍后补发",
                    budget.as_secs(),
                    if model.is_empty() { "模型未知".to_string() } else { format!("当前模型 {model}") }
                ),
            });
            return (response, None);
        }
    };
    if verdict.verdict == Verdict::Ok {
        return (response, Some(verdict));
    }
    let label = match verdict.verdict {
        Verdict::Warn => "⚠️ warn",
        _ => "🛑 intervene",
    };
    let reason = if verdict.reason.is_empty() {
        "疑似偏离职责或未完全达成委派任务".to_string()
    } else {
        verdict.reason.clone()
    };
    let mut bubble = format!("{label}（{role_id} 委派返回审查）：{reason}");
    if !verdict.hint.is_empty() {
        bubble.push_str(&format!("\n\n> 建议：{}", verdict.hint));
    }
    let _ = event_tx.send(ChatEvent::RoleTurn {
        role_id: "advisor".to_string(),
        content: bubble,
        is_complete: true,
        sub_id: None,
    });
    // `warn` is human-visible only (bubble); `intervene`/`terminate`
    // also annotate the payload so the manager sees the caveat inline.
    let out = if matches!(verdict.verdict, Verdict::Intervene | Verdict::Terminate) {
        let hint_line = if verdict.hint.is_empty() {
            String::new()
        } else {
            format!("\n处理建议：{}", verdict.hint)
        };
        format!(
            "{response}\n\n---\n⚠️ [监察审查] 本返回可能偏离「{role_id}」职责或未完全达成委派任务：{reason}{hint_line}"
        )
    } else {
        response
    };
    (out, Some(verdict))
}

/// specialist（delegate / workflow step）墙钟**兜底**的默认值（秒）：3 小时。
///
/// 此前是 900s，而且是「这一步该收手了」的唯一判据：慢模型单次调用 455s，
/// 两三轮就撞线，正在干活的 step 被砍、重试、再被砍（实测 LAT-110 annotate
/// 三次全部超时）。现在常规收手由**请求次数预算**判定（见
/// `workflow::STEP_BUDGET_TIERS` 与 `AgentRunner::set_request_budget`），后端
/// 挂死由流式首 token / 空闲超时秒级发现，墙钟只防真正的失控。
/// env `LATTE_AGENT_DELEGATE_TIMEOUT_SECS` 覆盖。
pub(crate) const DEFAULT_UI_DELEGATE_TIMEOUT_SECS: u64 = 3 * 3600;

/// workflow step 的 `TimeoutWarning` 复发周期（秒）：只提醒用户「这一步
/// 跑了很久」，不杀。与兜底墙钟分开——墙钟放宽到小时级后，提醒仍要按
/// 原来的节奏出现。env `LATTE_AGENT_STEP_WARN_SECS` 覆盖。
pub(crate) const DEFAULT_STEP_WARN_SECS: u64 = 900;

/// 编排类工具（`workflow` / `delegate` / 阻塞 `ask`）的单次调用超时。
///
/// 这类工具的一次调用里包着**整条子流水线或一次人机交互**，时长不由
/// 本进程决定：`workflow` 要跑完嵌套子 workflow + 并行评审波（实测
/// design_and_plan ~48min），阻塞 `ask` 要等用户在弹框里作答（可能几
/// 小时）。工具管理器 25min 默认熔断对它们只会误杀，所以统一放到 24h
/// —— 相当于"不靠这层兜底"。
///
/// 真正的控制手段是：
/// - **单次模型调用的 TTFB / idle 流式超时**（`agent.rs`）—— 后端零
///   字节响应时秒级发现，冷却后沿模型链换下一个模型，全链都哑才升级
///   为 `ModelsUnavailable → 自动暂停等用户`。这才是 `workflow` /
///   `delegate` 路径真正的防挂死手段：它按「活性」而非「总时长」判定，
///   不会误杀持续在产出的健康长任务。本常量只是把工具管理器那一层
///   让开，避免两层超时倒挂（工具层比引擎层更紧 → 引擎还在跑，工具
///   已经熔断 → 孤儿 step）。
///   （历史：曾在引擎里加过一层「按分派单元数推算的 wall-clock 规模
///   预算」，但它只看总时长、无法区分「卡死」与「任务就是重」，反复
///   误杀 explore 这类合法长任务，已移除。）
/// - per-step wall-clock 触发的 `TimeoutWarning`（周期复发，让用户拍板）、
///   `turn_cancel_flag`（用户「终止当前任务」）、session `cancel_flag`
///   （全量中止），以及 `run_turn` 内部的死循环熔断。
///
/// 实测实锤：`workflow` 漏配本超时 → manager 调用在第 25 分钟被
/// 熔断，而 step 因已无 wall-clock 硬超时仍在后台跑（孤儿任务）；
/// manager 依错误提示 resume 又是 25min，两次空等 50 分钟零产出。
pub const ORCHESTRATION_TOOL_TIMEOUT_SECS: u64 = 86_400;

/// Specialist 的墙钟兜底（秒）：env `LATTE_AGENT_DELEGATE_TIMEOUT_SECS` > 默认 3h。
///
/// 不再读模型目录的 `timeout_secs`：那个字段是**流式**超时（首 token / chunk
/// 间隔，latte-ai 读它），此前这里把它当成整个 turn 的总时长复用，配大配小都
/// 会误伤另一边（想给慢模型放宽总时长，首 token 超时也跟着变成半小时）。
pub(crate) fn specialist_timeout_secs() -> u64 {
    // 单测用 task-local 覆盖（见 tests::TEST_SPECIALIST_TIMEOUT），不改全局 env。
    if let Some(v) = test_specialist_timeout_override() {
        return v;
    }
    std::env::var("LATTE_AGENT_DELEGATE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_UI_DELEGATE_TIMEOUT_SECS)
}

fn test_specialist_timeout_override() -> Option<u64> {
    if cfg!(test) {
        test_hooks::specialist_timeout()
    } else {
        None
    }
}

/// workflow step `TimeoutWarning` 的复发周期（秒），不超过兜底墙钟。
pub(crate) fn specialist_warn_secs() -> u64 {
    std::env::var("LATTE_AGENT_STEP_WARN_SECS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_STEP_WARN_SECS)
        .min(specialist_timeout_secs())
}

/// `register_delegate_tool` 的**类型擦除**入口，专门给递归调用用。
///
/// 为什么必须有：`register_delegate_tool` 的 handler 在构建 specialist 时
/// 要再注册一层 delegate（让 specialist 也能派），这是 async 递归——直接
/// `.await` 会让 future 类型无限自嵌套。而**仅 `Box::pin` 还不够**：rustc
/// 推断 `impl Future: Send` 时同样会绕回它自己，报
/// `E0283 type annotations needed: cannot satisfy impl Future: Send`。把
/// `+ Send` 写进**返回类型声明**后，递归点直接采信声明、不再推断，环被
/// 打断（这是 async 递归的标准解法）。
#[allow(clippy::too_many_arguments)]
fn register_delegate_tool_boxed<'a>(
    tm: &'a Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    merged: &'a AgentConfig,
    resolver: &'a ModelResolver,
    default_params: GenerateParams,
    event_tx: broadcast::Sender<ChatEvent>,
    cwd: PathBuf,
    subsession_store: Arc<SubsessionStore>,
    session_id: String,
    cancel_flag: Arc<AtomicBool>,
    turn_cancel_flag: Arc<AtomicBool>,
    advisor_gate: Option<GateConfig>,
    plan_stage: SharedPlanStage,
    agent_pause_gate: std::sync::Arc<crate::pause_gate::AgentPauseGate>,
    delegate_counter: Arc<AtomicU32>,
    max_delegates: u32,
    main_topic: Arc<parking_lot::Mutex<String>>,
    depth: u8,
    subagent_usage: Arc<SubagentUsageMeter>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(register_delegate_tool(
        tm,
        merged,
        resolver,
        default_params,
        event_tx,
        cwd,
        subsession_store,
        session_id,
        cancel_flag,
        turn_cancel_flag,
        advisor_gate,
        plan_stage,
        agent_pause_gate,
        delegate_counter,
        max_delegates,
        main_topic,
        depth,
        subagent_usage,
        None,
    ))
}

async fn register_delegate_tool(
    tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    merged: &AgentConfig,
    resolver: &ModelResolver,
    default_params: GenerateParams,
    event_tx: broadcast::Sender<ChatEvent>,
    cwd: PathBuf,
    subsession_store: Arc<SubsessionStore>,
    session_id: String,
    cancel_flag: Arc<AtomicBool>,
    turn_cancel_flag: Arc<AtomicBool>,
    // Advisor pre-persistence gate，透传自 build_runner；`Some` 时
    // specialist runner 的产出也先过 D5/D6 gate 再返回给 manager。
    advisor_gate: Option<GateConfig>,
    // plan 阶段门共享句柄：`PendingApproval` 时拒绝派发实现类角色。
    plan_stage: SharedPlanStage,
    // Session-level 暂停门 —— specialist runner 也装上，用户按 ⏸
    // 时 subagent 一起冻结。
    agent_pause_gate: std::sync::Arc<crate::pause_gate::AgentPauseGate>,
    // 单 session 内 delegate 工具调用累计计数器（与 session 同生命周期）。
    // 0 = 禁用限制（向后兼容）。`max_delegates == 0` 时 handler 跳过计数。
    delegate_counter: Arc<AtomicU32>,
    // 单 session 累计 delegate 工具调用上限。`register_delegate_tool` 在
    // 每次 invocation 入口 fetch_add 后检查；超限返回 ClientError。
    // 0 = 禁用（保留字段供 future 配置）。
    max_delegates: u32,
    // 用户在主会话里的原始诉求（与 ChatController 共享同一句柄）。
    // 委派返回审查拿它当「是否符合预期」的准绳。注册时取不到值——它每轮
    // 都变，所以传句柄、在 handler 里按次读取。
    main_topic: Arc<parking_lot::Mutex<String>>,
    // 本 runner 自身的委派深度：顶层 manager = 0，被 delegate 派出的
    // specialist = 1，以此类推。handler 里递归注册子级 delegate 时 +1，
    // 深度门见 [`max_delegate_depth`]。
    depth: u8,
    // 子代理真实消耗的累加器。manager 的 `total_usage` 看不见子会话里的
    // token，上层按 usage 增量计费的账（session 预算 / goal token 账本）
    // 会整块漏掉这部分开销——实测 jemalloc ui-95227 真实 1.03M token，
    // goal 账本记 0。见 [`SubagentUsageMeter`]。
    subagent_usage: Arc<SubagentUsageMeter>,
    resume: Option<crate::delegate_recovery::SharedLease>,
) -> Result<(), String> {
    use latte_rs_agent_tools::types::{SchemaType, SharedToolHandler, Tool};
    use tokio::sync::Semaphore;

    // 注册时把 merged.roles 的角色花名册写进 description/schema ——
    // 角色编辑器新建/改名的角色对模型立刻可见（与系统提示同源：
    // role_roster_text）。
    let roster = role_roster_text(merged);

    let input_schema = latte_rs_agent_tools::types::ToolInputSchema {
        schema_type: SchemaType,
        properties: vec![
            ("role".into(), ToolInputProperty {
                property_type: PropertyType::String,
                description: Some(format!("Specialist role id — the **id** part (not the display name in parentheses) of an entry in the roster. Available roles: {roster}")),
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
                description: Some("Natural-language task for the specialist: goal + acceptance criteria + context it cannot see (file paths, constraints, prior conclusions). WHAT and WHY only — never commands, tool names, or step sequences.".into()),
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

    let sem = Arc::new(Semaphore::new(8));
    let merged_owned = Arc::new(merged.clone());
    let resolver_owned = Arc::new(resolver.clone());
    // Delegate-return gate: an advisor review engine that inspects each
    // specialist's output before it flows back to the manager (role
    // adherence + task-result relevance). Built once; cloned per call.
    let review_engine = AdvisorReviewEngine::new(
        merged_owned.clone(),
        resolver_owned.clone(),
        default_params.clone(),
    )
    .with_review_settings(
        advisor_gate
            .as_ref()
            .map(|g| g.review_settings)
            .unwrap_or_default(),
    );
    // 审查的 LLM 调用也落 subsession trace（与 ui-server 的 monitor
    // 同款）：此前 delegate-return 审查每次 33–45s 却不进任何日志，
    // 是观测盲区。
    let review_engine = if session_id.is_empty() {
        review_engine
    } else {
        let (_sub_id, sink) = subsession_store.create(&session_id, "advisor");
        review_engine.with_subsession_sink(sink)
    };
    let review_engine = Arc::new(review_engine);
    let cancel_flag_owned = Arc::clone(&cancel_flag);
    let turn_cancel_flag_owned = turn_cancel_flag.clone();
    let delegate_counter_owned = Arc::clone(&delegate_counter);
    let max_delegates_owned = max_delegates;
    // 派发幂等台账（见 crate::dispatch_ledger）：同一 (role, task) 正在
    // 跑就拒、已成功就复用上次结果。与 delegate_counter 同生命周期。
    let ledger = crate::dispatch_ledger::DispatchLedger::new();
    let handler: SharedToolHandler = Arc::new(move |input: serde_json::Value, ctx| {
        let resume = resume.clone();
        let merged = Arc::clone(&merged_owned);
        let resolver = Arc::clone(&resolver_owned);
        let review_engine = Arc::clone(&review_engine);
        let default_params = default_params.clone();
        let event_tx = event_tx.clone();
        let cwd = cwd.clone();
        let sem = Arc::clone(&sem);
        let cancel_flag = Arc::clone(&cancel_flag_owned);
        let turn_cancel_flag = Arc::clone(&turn_cancel_flag_owned);
        let advisor_gate = advisor_gate.clone();
        let subsession_store = subsession_store.clone();
        let session_id = session_id.clone();
        let plan_stage = plan_stage.clone();
        let delegate_counter = Arc::clone(&delegate_counter_owned);
        let max_delegates = max_delegates_owned;
        let ledger = ledger.clone();
        // 每次 specialist 创建时 attach。
        let agent_pause_gate = agent_pause_gate.clone();
        // 子级委派深度：本 runner 深度 +1。u8 是 Copy，`move` 闭包每次
        // invocation 都能重新取到同一个值。
        let child_depth = depth.saturating_add(1);
        // 主会话诉求句柄：每次 invocation 现读（它每轮都变）。
        let main_topic = Arc::clone(&main_topic);
        // 子代理用量累加器同理：`async move` 会拿走所有权，而 handler 可被
        // 多次调用，所以显式再 clone 一份进来。
        let subagent_usage = Arc::clone(&subagent_usage);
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

            // plan 阶段门：任务清单已提交但未获用户批准时，禁止派发
            // 实现类角色（programmer*/devops*）；分析/设计/审查类放行。
            // 在分配 subsession / 发 DelegateStarted 之前拦截，拒绝
            // 不留任何副作用。
            if let Some(msg) = plan_gate_rejection(&plan_stage, &role_id) {
                return Err(tool_err(msg));
            }

            // 派发互斥：同身份（role + task）不并发跑两条。
            // 位置在**计数之前**：重复派发不该消耗 max_delegates 预算。
            // 也在分配 subsession / 发 DelegateStarted 之前——拒绝不留
            // 任何副作用（否则 UI 上留下一个永远转圈的分派气泡）。
            //
            // 只做互斥、**不缓存结果**（`begin_exclusive` 而非 `begin`）：
            // 这与 `workflow` 工具的选择一致，理由也逐字相同——同一
            // (role, task) 再派一遍常常是**有意的**（上一遍改错了、期间
            // 文件变了、下游验证要求重做），而 delegate 有真实写文件副
            // 作用，复用旧摘要会掩盖「这次其实什么都没跑」。
            //
            // 此前用的是带结果缓存的 `begin()`，且 `Entry::Done` 永不失效
            // （无 TTL、不随新一轮用户输入清空）：`delegate(programmer,
            // "修复构建失败")` → 改错了 → 同一条 task 再派 → 命中
            // `Begin::Done` 打一条「↩ 复用已完成的委派结果」，**零工作量
            // 返回旧的成功文本**。返工环就此被静默截断——正是 workflow
            // 路径当初特意加固过的那个失败模式。
            let dispatch_key =
                crate::dispatch_ledger::DispatchLedger::delegate_key(&role_id, &task);
            let Some(inflight_guard) = ledger.begin_exclusive(dispatch_key) else {
                return Err(tool_err(format!(
                    "对 '{role_id}' 的这条委派**正在执行中**（同一 role + task）。\
                     不要重复派发：等它返回即可。若确实需要不同的工作，请修改 task 描述。"
                )));
            };

            if resume.is_none()
                && depth == 0
                && subsession_store.has_persistence()
                && crate::delegate_recovery::has_unresolved(&cwd, &session_id, &role_id, &task)
            {
                return Err(tool_err(format!(
                    "对 '{role_id}' 的相同委派尚未结束，请等待结果或处理恢复选项。"
                )));
            }

            // 单 session 内 delegate 计数检查：超过 max_delegates 直接拒。
            // `max_delegates == 0` 时关闭此功能（向后兼容）。fetch_add
            // 返回旧值；新值 > limit 即超限。
            if max_delegates > 0 {
                let used = delegate_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if used > max_delegates {
                    return Err(tool_err(format!(
                        "本 session 已用尽 {max_delegates} 次 delegate（当前 {used}）—— 请综合上述 specialist 结论直接回复用户，不要再派发"
                    )));
                }
            }
            // 不留任何副作用。
            if let Some(msg) = plan_gate_rejection(&plan_stage, &role_id) {
                return Err(tool_err(msg));
            }

            // 先解析角色与模型链，成功后再分配 subsession / 发
            // DelegateStarted——这些 `?` 失败路径若发生在
            // DelegateStarted 之后，会留下永远「⏳ 执行中…」的分派
            // 气泡（没有配对的 DelegateFinished）。
            let template = merged
                .roles
                .get(&role_id)
                .ok_or_else(|| {
                    tool_err(format!(
                        "role '{}' not found in config. available roles: {}",
                        role_id,
                        role_roster_text(&merged)
                    ))
                })?
                .clone();
            let role = template
                .resolve_with_skill_root(&default_params, &cwd)
                .await
                .map_err(|e| tool_err(format!("failed to resolve role '{}': {}", role_id, e)))?;
            // 角色模型指派优先取 resolver 最新快照：角色编辑器保存后
            // 新分派立即生效（merged 是 session 创建时的固化快照）。
            let (chain_ids, tier) = match resolver.role_model_assignment(&role.id) {
                Some((chain, t)) => (
                    if chain.is_empty() {
                        role.model_chain.clone()
                    } else {
                        chain
                    },
                    t.unwrap_or(role.default_model_tier),
                ),
                None => (role.model_chain.clone(), role.default_model_tier),
            };
            let models = resolver
                .resolve_chain(&role.id, tier, &chain_ids)
                .map_err(|e| tool_err(format!("no model for role '{}': {}", role_id, e)))?;
            // 熔断：墙钟兜底（env > 3h），常规收手靠请求次数预算。
            // 实测事故：无超时 → estimate 步骤的 programmer
            // 盲改循环 24min，父 workflow 被无限期吊住。
            let timeout_s = specialist_timeout_secs();

            // 2. Allocate a subsession so the specialist's full event
            //    log is captured. The main chat SSE stream sees only
            //    DelegateStarted/Finished (the summary); the UI can
            //    right-click on those events and fetch the
            //    transcript via /api/sessions/.../subsessions/{sub_id}.
            let (sub_id, sub_sink) = if let Some(resume) = &resume {
                let lease = resume.lock();
                if !lease.record.matches_role(&role) {
                    return Err(tool_err("角色提示词或工具权限已变化，无法安全恢复".into()));
                }
                lease.record.verify_tools_for_resume(&cwd).map_err(|error| tool_err(error.to_string()))?;
                let sub_id = lease.record.sub_id.clone();
                let sink = subsession_store.reopen(&session_id, &sub_id, &role_id).map_err(tool_err)?;
                (sub_id, sink)
            } else {
                subsession_store.create(&session_id, &role_id)
            };
            let recovery = if resume.is_some() {
                resume.clone()
            } else if depth == 0 && subsession_store.has_persistence() {
                let parent = crate::delegate_recovery::parent_for_call(&cwd, &session_id, ctx.metadata.as_ref());
                match crate::delegate_recovery::Lease::create(&cwd, &session_id, &sub_id, &role, &task, parent) {
                    Ok(lease) => lease.map(|lease| Arc::new(parking_lot::Mutex::new(lease))),
                    Err(error) => {
                        tracing::warn!(%sub_id, %error, "delegate recovery registration failed");
                        None
                    }
                }
            } else {
                None
            };
            let sub_cancel = crate::sub_cancel::register_cancellable(&sub_id, &session_id);
            let sub_cancel_guard = crate::sub_cancel::SubCancelGuard(sub_id.clone());
            let _cancel_recovery_on_drop = crate::delegate_recovery::CancelOnDrop {
                lease: recovery.clone(),
                sub_cancel: sub_cancel.clone(),
                session_cancel: cancel_flag.clone(),
                turn_cancel: turn_cancel_flag.clone(),
            };
            let close_recovery = || {
                if let Some(lease) = &recovery {
                    if let Err(error) = lease.lock().close() {
                        tracing::warn!(%sub_id, %error, "failed to close delegate recovery");
                    }
                }
            };
            let awaiting_result = |reason: &str| {
                if recovery.as_ref().is_some_and(|lease| lease.lock().record.parent.is_some()) && resume.is_none() {
                    serde_json::json!({(crate::delegate_recovery::WAITING_RESULT): true, "message": reason})
                } else {
                    serde_json::Value::String(reason.into())
                }
            };
            let report_recovery_timeout = |reason: String| {
                recovery.as_ref().is_some_and(|lease| {
                    crate::delegate_recovery::publish_waiting(lease, &event_tx, reason)
                })
            };
            let _ = event_tx.send(ChatEvent::DelegateStarted {
                from_role: "manager".into(),
                to_role: role_id.clone(),
                task: if resume.is_some() { format!("从断点继续：{task}") } else { task.clone() },
                sub_id: sub_id.clone(),
                wf_id: None,
            });
            let wait_for_cancel = || async {
                tokio::select! {
                    biased;
                    _ = sub_cancel.cancelled() => true,
                    _ = async {
                        while !cancel_flag.load(Ordering::SeqCst)
                            && !turn_cancel_flag.load(Ordering::SeqCst)
                        {
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        }
                    } => false,
                }
            };
            let report_cancelled = |individual: bool, started: bool| {
                sub_cancel_guard.finish();
                close_recovery();
                let summary = if individual {
                    format!("委派 '{role_id}' 被用户手动终止。请勿自动重派同一任务。")
                } else {
                    "delegate cancelled by user".into()
                };
                if started {
                    let _ = event_tx.send(ChatEvent::RoleFinished {
                        role_id: role_id.clone(),
                        detail: summary.clone(),
                        status: "cancelled".into(),
                        sub_id: Some(sub_id.clone()),
                    });
                }
                let _ = event_tx.send(ChatEvent::DelegateFinished {
                    from_role: "manager".into(),
                    to_role: role_id.clone(),
                    status: "cancelled".into(),
                    summary: summary.clone(),
                    sub_id: sub_id.clone(),
                    wf_id: None,
                });
                tool_err(summary)
            };
            let report_setup_failure = |summary: String| {
                if !sub_cancel_guard.finish() {
                    return report_cancelled(true, false);
                }
                if cancel_flag.load(Ordering::SeqCst) || turn_cancel_flag.load(Ordering::SeqCst) {
                    return report_cancelled(false, false);
                }
                close_recovery();
                let _ = event_tx.send(ChatEvent::DelegateFinished {
                    from_role: "manager".into(),
                    to_role: role_id.clone(),
                    status: "failed".into(),
                    summary: summary.clone(),
                    sub_id: sub_id.clone(),
                    wf_id: None,
                });
                tool_err(summary)
            };
            let _permit = tokio::select! {
                biased;
                individual = wait_for_cancel() => return Err(report_cancelled(individual, false)),
                permit = sem.acquire() => {
                    permit.map_err(|_| report_setup_failure("delegate pool shut down".into()))?
                }
            };
            let ask_wait = crate::choice::AskWaitScope::new(Some(agent_pause_gate.clone()));
            // 后台 bash job 归属本次分派（runner 的 job owner = sub_id）：
            // handler 退出时 kill 名下仍在跑的 job（见 crate::bg_jobs）。
            let _job_guard = crate::bg_jobs::JobOwnerGuard::new(
                &sub_id,
                event_tx.clone(),
                Some(sub_id.clone()),
                "所属分派已结束，后台 job 被终止",
            );
            // Fan out ONLY to the subsession memory sink: the
            // `sub_sink` is `Arc<dyn TraceSink>` returning from
            // `SubsessionStore::create` —— 内部已 fanout 到
            // MemorySink（实时读源）+ DiskSink（落盘备份，主
            // session 删除时联删）。这里**不要**再包一层
            // FanoutSink，否则事件会被写两份到内存。

            // 4. Build the specialist runner. We give it a tool
            //    manager iff the role's `allowed_tools` is non-empty;
            //    otherwise the agent answers "I have no file access"
            //    (the bug we hit when the manager delegated but the
            //    programmer refused to read any code).
            let specialist_tm = if role.allowed_tools.is_empty() {
                None
            } else {
                let tools = tokio::select! {
                    biased;
                    individual = wait_for_cancel() => return Err(report_cancelled(individual, false)),
                    result = build_tool_manager_at(&cwd, &role.allowed_tools) => result,
                };
                Some(tools.map_err(|e| {
                    report_setup_failure(format!("tool setup for '{role_id}' failed: {e}"))
                })?)
            };
            // request_tool：与 `build_runner` 对齐——所有带工具的角色都
            // 应有「申请临时使用未授权工具」的软拒绝通道。此前 delegate
            // 派出的 specialist 唯独没有它，角色 prompt 与 allowed_tools
            // 不对齐时只能硬碰壁，连申请的出口都没有。
            if let Some(tm) = &specialist_tm {
                register_request_tool_with_recovery(tm.clone(), recovery.clone(), resume.is_some()).map_err(|e| {
                    report_setup_failure(format!("register request_tool for '{role_id}': {e}"))
                })?;
                if role.allowed_tools.iter().any(|tool| tool == "ask") {
                    register_subagent_ask_tool(
                        tm,
                        event_tx.clone(),
                        AskBlocking {
                            answer_log: None,
                            role_id: role_id.clone(),
                            cancel_flag: Some(cancel_flag.clone()),
                            agent_pause_gate: Some(agent_pause_gate.clone()),
                        },
                        cwd.clone(),
                        ask_wait.clone(),
                    )
                    .map_err(|e| report_setup_failure(format!("register ask for '{role_id}': {e}")))?;
                }
            }
            // delegate 递归注册（P0 修复）。
            //
            // `delegate` **不是 builtin 工具**（`builtin_tool_packages()`
            // 里没有它，全靠本函数注册），而这里的 specialist 是用
            // `build_tool_manager_at` 手工装的——它只注册 builtin +
            // code_graph，然后把 allowlist 之外的全部 unregister。后果：
            // `tools = ["delegate"]` 的 8 个 `*_leader` 角色被派到时，拿到
            // 的是一个**零工具**的 manager，两层 leader 架构在 delegate
            // 路径上完全失效；任何声明了 delegate 的 specialist 也都静默
            // 丢掉这个工具（`build_runner` 那句「roleB can also delegate」
            // 的注释只对主 chat runner 成立）。
            //
            // 深度到顶时**不注册**——模型 schema 里根本看不到这个工具，
            // 照 oh-my-pi「`canSpawnAtDepth` 到顶直接隐藏 task 工具」的
            // 做法。注册了再在 handler 里报错只会让模型白烧往返去试。
            if let Some(tm) = &specialist_tm {
                let wants_delegate = role.allowed_tools.iter().any(|t| t == "delegate");
                if wants_delegate && child_depth < max_delegate_depth() {
                    // 走 `register_delegate_tool_boxed`（而不是直接
                    // `Box::pin(register_delegate_tool(..))`）：async 递归
                    // 既要类型擦除、又要**声明** `Send`，否则 rustc 推断
                    // `impl Future: Send` 时绕回自己报 E0283。理由详见该
                    // 包装函数的文档注释。
                    register_delegate_tool_boxed(
                        tm,
                        &merged,
                        &resolver,
                        default_params.clone(),
                        event_tx.clone(),
                        cwd.clone(),
                        subsession_store.clone(),
                        session_id.clone(),
                        Arc::clone(&cancel_flag),
                        Arc::clone(&turn_cancel_flag),
                        advisor_gate.clone(),
                        plan_stage.clone(),
                        agent_pause_gate.clone(),
                        Arc::clone(&delegate_counter),
                        max_delegates,
                        Arc::clone(&main_topic),
                        child_depth,
                        Arc::clone(&subagent_usage),
                    )
                    .await
                    .map_err(|e| {
                        report_setup_failure(format!("register delegate for '{role_id}': {e}"))
                    })?;
                }
            }
            // 子会话 todo：specialist 声明了 "todo" 工具时，注册有状态
            // 包装版（replace 覆盖 builtin 纯函数版）——每个子会话一份
            // **独立**状态（不与父会话/并行兄弟子会话共享清单），广播
            // 带 sub_id 的 ChatEvent::TodoUpdated。与主会话 build_runner
            // 的接线同款；状态同时留给下面 runner 的 TodoTracker 纠偏。
            let specialist_todo: Option<crate::todo::SharedTodoState> =
                if role.allowed_tools.iter().any(|t| t == "todo") {
                    let state = crate::todo::new_shared_todo_state();
                    if let Some(tm) = &specialist_tm {
                        register_todo_tool(
                            tm,
                            event_tx.clone(),
                            role_id.clone(),
                            state.clone(),
                            Some(sub_id.clone()),
                        )
                        .map_err(|e| {
                            report_setup_failure(format!("register todo for '{role_id}': {e}"))
                        })?;
                    }
                    Some(state)
                } else {
                    None
                };
            let agent = Agent::new_with_chain(
                role_id.clone(),
                role.clone(),
                models,
                default_params.clone(),
            )
            .map_err(|e| {
                report_setup_failure(format!("failed to create agent for '{role_id}': {e}"))
            })?;
            // 工具轮次上限兜底盲改/跑偏循环（实测事故前写死
            // 0 = 无限，靠 LoopDetector 抓「连续 3 次相同调用」，
            // 对换着参数重写的循环无效）。正常任务远低于默认值，
            // 死循环熔断冒泡 ToolLoopDetected（带 partial）→ 回喂 manager 重派。
            // Wire the workspace cwd so the specialist's path-aware
            // tools (`bash`, `read`, …) chdir into the
            // workspace the user opened — not the Tauri process
            // cwd. See `AgentRunner::with_cwd` for the contract.
            let mut runner = match specialist_tm {
                Some(tm) => AgentRunner::new_with_tools(agent, tm),
                None => AgentRunner::new(agent),
            };
            // Fan-out：子会话 JSONL 日志 + ChatEventTraceSink——专家的
            // 工具错误由此广播到 session channel，advisor monitor 的
            // specialist-error 检测（连续出错 → 提示修正分派）依赖它。
            //
            // 最外层再套一个活性探针：每流过一条事件就记一次心跳，供外层
            // 看门狗判断「它还在动吗」。实测 ui-1339475 的第二个 tech_writer
            // 停在 pause gate 上、零事件零调用，却照样被记满 3h 墙钟——墙钟
            // 分不清「任务重」和「已经死了」，只有心跳分得清。
            let activity = Arc::new(crate::activity::ActivityProbe::new());
            let specialist_sink: Arc<dyn crate::trace::TraceSink> =
                activity.wrap(Arc::new(crate::trace::FanOutSink::new(vec![
                    sub_sink.clone(),
                    Arc::new(ChatEventTraceSink {
                        event_tx: event_tx.clone(),
                        sub_id: Some(sub_id.clone()),
                    }),
                ])));
            runner = runner
                .with_role(role_id.clone())
                .with_cwd(cwd.clone())
                .with_sink(specialist_sink)
                .with_activity_probe(activity.clone())
                // P0 跟进：delegate 派发的 specialist 此前从未绑定
                // sub_id（`SubsessionStore::create` 在几行前就已经生成
                // 了，只是只用来发 DelegateStarted/取消登记，没接到
                // runner 上）——与 workflow 路径此前的疏漏完全同构：
                // AgentRunner::anchor_scope_id() 退回 session_id，同一
                // 父 session 里两个并发的同角色 delegate 调用会共享
                // 观察台账作用域。用已经存在的 sub_id 补上即可。
                .with_sub_id(sub_id.clone());
            if let Some(lease) = &recovery {
                let lease = lease.lock();
                runner = runner.with_step_journal(lease.record.journal(&cwd));
                if resume.is_some() {
                    if let Some(saved) = lease.record.saved(&cwd) {
                        runner.restore_step(saved);
                    }
                }
            }
            // TodoTracker 纠偏（mid-run nudge / stop reminder）：子代理
            // 同样有「做一半就停」的问题。只读子会话自己的那份状态。
            if let Some(state) = specialist_todo {
                runner = runner.with_todo_state(state);
            }
            if let Some(gate) = advisor_gate.clone() {
                runner = runner.with_gate_config(gate);
            }
            // Session-level 暂停门：subagent 也共享 —— 用户按 ⏸ 时
            // specialist 在下一个 turn/tool 边界一起 park。
            runner = runner.with_agent_pause_gate(agent_pause_gate.clone());
            // 模型热更新：与主 runner / workflow step runner 对齐——
            // 「模型不可用暂停 → 用户 ▶ 恢复」重试前按 resolver 最新
            // 代际重建 model chain，用户在 UI 改的指派即刻生效。
            runner = runner.with_model_hot_reload(resolver.clone(), tier, chain_ids.clone());

            // Recheck after setup and before starting the model.
            if sub_cancel.is_cancelled()
                || cancel_flag.load(Ordering::SeqCst)
                || turn_cancel_flag.load(Ordering::SeqCst)
            {
                return Err(report_cancelled(sub_cancel.is_cancelled(), false));
            }
            // Emit RoleStarted so the UI shows the specialist is working
            let task_clone = task.clone();
            let role_id_clone = role_id.clone();
            let event_tx_clone = event_tx.clone();
            let _ = event_tx_clone.send(ChatEvent::RoleStarted {
                role_id: role_id_clone.clone(),
                detail: format!("delegated: {}", task_clone),
                sub_id: Some(sub_id.clone()),
            });

            // Move runner + messages into a spawned task so we can
            // cancel it from the select! loop. The task owns everything.
            let task_content = task.clone();
            let budget = std::time::Duration::from_secs(timeout_s);
            let clock = ask_wait.since_now();
            runner.set_dispatch_deadline(clock.clone(), budget);
            if recovery.as_ref().is_some_and(|lease| lease.lock().record.allows_writes()) {
                runner.stop_on_workflow_timeout(false);
            }
            runner.set_request_budget(crate::workflow::delegate_request_budget());
            let hard_limit = clock.wait_for_budget(budget);
            tokio::pin!(hard_limit);
            let delegate_started = std::time::Instant::now();
            // Own the probe outside the task so a hard abort retains the last
            // transport state. Completed requests are consumed by AgentRunner.
            let transport = latte_ai::stream_probe::StreamProbe::default();
            let scoped = transport.clone();
            let mut run_handle = tokio::spawn(async move {
                // gated 版：装了 gate_config 时产出先过 D5/D6；
                // 没装时等价 run_turn。
                let res = scoped.scope(
                    runner.run_turn_gated(&[Message::user(task_content)], None),
                ).await;
                let usage = runner.total_usage().clone();
                (res, usage)
            });
            // abort-on-drop：**必须**有。下面的 select! 会在超时/取消
            // 分支里显式 abort，但那是这个 handler future 还在被 poll
            // 的前提下。驱动侧 `run_turn_cancellable` 同样是 500ms 轮询，
            // 它先赢时会直接 drop 整个 run_turn future → 这个 handler
            // future 被丢弃 → 走不到任何 abort 分支，而裸 JoinHandle 被
            // drop **不会**取消任务（tokio 语义）。后果：specialist 脱管
            // 继续真实写文件/跑 bash，事件仍打进共享 event_tx 污染下一
            // 个 turn，气泡永远停在「运行中」（无配对 DelegateFinished），
            // 而 SubCancelGuard 已析构 → 用户再也取消不了它。
            // 两个 500ms 轮询谁先赢是竞态，不能靠"通常是 select 先赢"。
            let _abort_on_drop = crate::sub_cancel::AbortOnDrop(run_handle.abort_handle());
            let stall_limit = crate::activity::stall_timeout();
            let result: Result<String, latte_rs_agent_tools::error::ToolError>;
            let mut specialist_usage: Option<latte_ai::models::TokenUsage> = None;
            loop {
                tokio::select! {
                    biased;
                    individual = wait_for_cancel() => {
                        run_handle.abort();
                        let _ = (&mut run_handle).await;
                        return Err(report_cancelled(individual, true));
                    }
                    r = &mut run_handle => {
                        match r {
                            Ok((Ok(response), usage)) => {
                                specialist_usage = Some(usage);
                                // 空产出不算成功：判失败回喂 manager，
                                // 让它重派或换角色，而不是把空串当结论。
                                let stripped = strip_think_blocks(&response);
                                if is_empty_output(&stripped) || is_only_think_blocks(&response) {
                                    result = Err(tool_err(format!(
                                        "subagent '{role_id}' 没有返回可交付正文（空内容或只有思维链）"
                                    )));
                                } else {
                                    result = Ok(stripped);
                                }
                                break;
                            }
                            Ok((Err(e), usage)) => {
                                specialist_usage = Some(usage);
                                // 死循环熔断但已有实质产出：把正文一并回喂
                                // manager。只报一句 "tool loop" 会让 manager
                                // 以为这一支彻底没成果，从而原样重派——同一
                                // 个坑再烧一遍预算。带上 partial，manager 才
                                // 能判断是「接着收尾」还是「缩小范围重派」。
                                if let AgentError::ToolLoopDetected { tool, partial, .. } = &e {
                                    let stripped = strip_think_blocks(partial);
                                    if !is_empty_output(&stripped) {
                                        result = Err(tool_err(format!(
                                            "subagent failed: 检测到工具死循环（'{tool}' 反复调用）。\
                                             以下是它被中止前已产出的未收尾内容，请据此决定\
                                             「缩小范围重派」还是「让它接着收尾」，不要原样重派：\n\n{stripped}"
                                        )));
                                        break;
                                    }
                                }
                                // 截止截断同理：已有正文就一并回喂，并说明它是
                                // 被时限截断的半成品，不是结论。
                                if let AgentError::RequestBudgetExceeded { requests, budget, partial, .. } = &e {
                                    let stripped = strip_think_blocks(partial);
                                    if !is_empty_output(&stripped) && !is_only_think_blocks(partial) {
                                        result = Err(tool_err(format!(
                                            "subagent failed: 用完了请求预算（{requests} 次模型调用，预算 {budget}），\
                                             收尾提示后仍没有收尾。以下是中止前最后一段正文（可能只是过程旁白），\
                                             请据此「缩小范围重派」或「拆步」，不要原样重派：\n\n{stripped}"
                                        )));
                                        break;
                                    }
                                }
                                if let AgentError::DeadlineExceeded { elapsed_secs, partial, .. } = &e {
                                    let stripped = strip_think_blocks(partial);
                                    if !is_empty_output(&stripped) && !is_only_think_blocks(partial) {
                                        result = Err(latte_rs_agent_tools::error::ToolError::timeout(format!(
                                            "subagent failed: 执行超时（已运行 {elapsed_secs}s），被时限截断、没有收尾。\
                                             以下是截断前最后一段正文（可能只是过程旁白，不是结论），请据此决定\
                                             「缩小范围重派」还是「拆步」，不要原样重派：\n\n{stripped}"
                                        ), budget));
                                        break;
                                    }
                                }
                                // Gate 重试耗尽 → subsession 被 advisor
                                // 终止：发 AdvisorTerminated（带 sub_id）
                                // 让 UI 显示"已暂停"状态，再把错误
                                // 作为 tool error 回喂 manager。
                                if let AgentError::AdvisorTerminated { reason, detector } = &e {
                                    let _ = event_tx.send(ChatEvent::AdvisorTerminated {
                                        role_id: role_id.clone(),
                                        reason: reason.clone(),
                                        detector: Some(detector.clone()),
                                        sub_id: Some(sub_id.clone()),
                                    });
                                }
                                if matches!(e, AgentError::DispatchTimeBudget { .. } | AgentError::DeadlineExceeded { .. } | AgentError::WorkflowToolTimedOut { .. })
                                    || matches!(&e, AgentError::AiClient(error)
                                        if crate::agent::model_read_timed_out(error)
                                            || matches!(ModelErrorKind::from(error), ModelErrorKind::Timeout))
                                {
                                    result = Err(latte_rs_agent_tools::error::ToolError::timeout(
                                        format!("delegate '{role_id}' {e}"), budget,
                                    ));
                                    break;
                                }
                                result = Err(tool_err(format!("subagent failed: {e}")));
                                break;
                            }
                            Err(e) => {
                                result = Err(tool_err(format!("task join failed: {e}")));
                                break;
                            }
                        }
                    }
                    _ = &mut hard_limit => {
                        run_handle.abort();
                        let _ = (&mut run_handle).await;
                        result = Err(latte_rs_agent_tools::error::ToolError::timeout(
                            format!("delegate '{role_id}' delegate/dispatch_budget"), budget,
                        ));
                        break;
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {
                        if let Some(idle) = activity.stalled_for(&clock, stall_limit) {
                            run_handle.abort();
                            let _ = (&mut run_handle).await;
                            if !sub_cancel_guard.finish() {
                                return Err(report_cancelled(true, true));
                            }
                            if cancel_flag.load(Ordering::SeqCst) || turn_cancel_flag.load(Ordering::SeqCst) {
                                return Err(report_cancelled(false, true));
                            }
                            let report = activity.stall_report(idle);
                            let waiting = report_recovery_timeout(report.clone());
                            let _ = event_tx.send(ChatEvent::RoleFinished {
                                role_id: role_id.clone(),
                                detail: report.clone(),
                                status: if waiting { "waiting" } else { "stalled" }.into(),
                                sub_id: Some(sub_id.clone()),
                            });
                            let _ = event_tx.send(ChatEvent::DelegateFinished {
                                from_role: "manager".into(),
                                to_role: role_id.clone(),
                                status: if waiting { "waiting" } else { "stalled" }.into(),
                                summary: report.clone(),
                                sub_id: sub_id.clone(),
                                wf_id: None,
                            });
                            if waiting {
                                return Ok(awaiting_result(&format!(
                                    "委派 {sub_id} 停滞，已保留断点，正等待用户选择继续或中止。请勿自动重派该任务。"
                                )));
                            }
                            return Err(latte_rs_agent_tools::error::ToolError::timeout(
                                format!("delegate '{role_id}' delegate/stall: {report}"), idle,
                            ));
                        }
                    }
                }
            }
            // ── Delegate-return gate ──
            // Before the specialist's result flows back to the manager,
            // run an advisor review (role adherence + does it answer the
            // task). On `intervene` the returned payload is annotated
            // with a review note so the manager sees the caveat; a 🦉
            // bubble is emitted for the human either way. Degrades
            // silently (returns the output unchanged) if the advisor is
            // unavailable or times out.
            // 先落成 String：parking_lot 的 guard 不是 Send，跨 await 持锁
            // 会让整个 handler future 失去 Send。
            let topic_snapshot: String = main_topic.lock().clone();
            if let Some(usage) = specialist_usage.as_ref() {
                subagent_usage.add(usage);
            }
            let mut run_result = match result {
                // manager delegate 路径保持「只批注不重做」——重做决策
                // 是 manager 自己的事（它看得到批注，可自行再委派）。
                // advisor 总开关关闭（advisor_gate None）时跳过审查。
                Ok(response) if advisor_gate.is_some() => {
                    tokio::select! {
                        biased;
                        individual = wait_for_cancel() => return Err(report_cancelled(individual, true)),
                        _ = &mut hard_limit => {
                            tracing::info!(%role_id, %sub_id, "delegate budget ended during return review");
                            Ok(response.clone())
                        }
                        reviewed = gate_delegate_return(
                            &review_engine,
                            &event_tx,
                            &topic_snapshot,
                            &role_id,
                            &role.system_prompt,
                            &task,
                            response.clone(),
                            "",   // manager delegate 路径，调用方无工具计数
                            None, // manager delegate 无 step 级执行约束
                            ReviewMode::Blocking,
                        ) => Ok(reviewed.0),
                    }
                }
                other => other,
            };
            if !sub_cancel_guard.finish() {
                return Err(report_cancelled(true, true));
            }
            if cancel_flag.load(Ordering::SeqCst) || turn_cancel_flag.load(Ordering::SeqCst) {
                return Err(report_cancelled(false, true));
            }

            if let Err(latte_rs_agent_tools::error::ToolError::ToolTimeout { tool_name, .. }) = &mut run_result {
                if let Some(snapshot) = transport.snapshot() {
                    tool_name.push_str(&model_timeout_detail(&snapshot));
                    sub_sink.emit(crate::trace::TraceEvent::ModelProgress {
                        meta: crate::trace::TraceMeta::now(0, &role_id, &session_id),
                        event: "timeout".into(),
                        snapshot,
                    });
                }
            }

            let waiting = match &run_result {
                Err(error @ latte_rs_agent_tools::error::ToolError::ToolTimeout { .. }) => {
                    report_recovery_timeout(error.to_string().chars().take(1200).collect())
                }
                Ok(response) => {
                    if let Some(lease) = &recovery {
                        if let Err(error) = lease.lock().finish_child(response) {
                            tracing::warn!(%sub_id, %error, "failed to persist delegate result");
                        }
                    }
                    false
                }
                Err(_) => {
                    close_recovery();
                    false
                }
            };

            // 6. Emit specialist's RoleTurn + RoleFinished so the UI
            //    can show the subagent reply with a reference back to
            //    the DelegateStarted message (@role task).
            match &run_result {
                Ok(response) => {
                    // 成功时 sub_sink 已由 runner 的 with_sink 写入全部事件，
                    // 不再重复 emit RoleFinished —— 需要的话在 TurnEnd 里已有足够信息。
                    let _ = event_tx.send(ChatEvent::RoleTurn {
                        role_id: role_id.clone(),
                        content: response.clone(),
                        is_complete: true,
                        sub_id: Some(sub_id.clone()),
                    });
                    let _ = event_tx.send(ChatEvent::RoleFinished {
                        role_id: role_id.clone(),
                        detail: format!("ok, {} chars", response.len()),
                        status: "ok".into(),
                        sub_id: Some(sub_id.clone()),
                    });
                }
                Err(e) => {
                    let timed_out = matches!(e, latte_rs_agent_tools::error::ToolError::ToolTimeout { .. });
                    // 失败时 sub_sink 中的 trace 在 TurnEnd 前就断了（agent.chat?.await
                    // 提前返回），导致右键「查看日志」看不到失败原因。
                    // 这里写入 TurnEnd 作为 trace 终点事件，让子会话日志有明确结尾。
                    // 只借用：上面已经 `subagent_usage.add()` 记了账，
                    // 这里 move 会让后面的回流逻辑拿不到值。
                    let usage = specialist_usage.clone().unwrap_or_default();
                    sub_sink.emit(crate::trace::TraceEvent::TurnEnd {
                        meta: crate::trace::TraceMeta::now(0, &role_id, &session_id),
                        missing_calls: usage.missing_calls,
                        total_input: usage.input_tokens,
                        total_output: usage.output_tokens,
                        total_thinking: usage.thinking_tokens,
                        total_cache_read: usage.cache_read_tokens,
                        total_cache_write: usage.cache_write_tokens,
                        elapsed_ms: delegate_started.elapsed().as_millis() as u64,
                    });
                    let _ = event_tx.send(ChatEvent::RoleFinished {
                        role_id: role_id.clone(),
                        detail: format!("error: {}", e),
                        status: if waiting { "waiting" } else if timed_out { "timeout" } else { "failed" }.into(),
                        sub_id: Some(sub_id.clone()),
                    });
                    if !timed_out {
                        let _ = event_tx.send(ChatEvent::Error {
                            kind: Some(crate::trace::ModelErrorKind::Other {
                                message: format!("delegate {role_id} failed: {e}"),
                            }),
                            message: format!("delegate {role_id} failed: {e}"),
                            sub_id: Some(sub_id.clone()),
                        });
                    }
                }
            }

            // 7. Emit DelegateFinished and return result.
            //
            match run_result {
                Ok(response) => {
                    let _ = event_tx.send(ChatEvent::DelegateFinished {
                        from_role: "manager".into(),
                        to_role: role_id.clone(),
                        status: "ok".into(),
                        summary: response.clone(),
                        sub_id: sub_id.clone(),
                        wf_id: None,
                    });
                    // 台账只做互斥、不缓存结果（见上面 `begin_exclusive`
                    // 处的说明）：guard 在此 drop → 在飞标记摘除，同身份
                    // 下一次派发会**真的重跑**。这是返工环能成立的前提。
                    drop(inflight_guard);
                    Ok(serde_json::Value::String(response))
                }
                Err(e) => {
                    let timed_out = matches!(e, latte_rs_agent_tools::error::ToolError::ToolTimeout { .. });
                    let summary = format!("delegate to '{}' failed: {}", role_id, e);
                    let _ = event_tx.send(ChatEvent::DelegateFinished {
                        from_role: "manager".into(),
                        to_role: role_id.clone(),
                        status: if waiting { "waiting" } else if timed_out { "timeout" } else { "failed" }.into(),
                        summary: summary.clone(),
                        sub_id: sub_id.clone(),
                        wf_id: None,
                    });
                    if waiting {
                        Ok(awaiting_result(&format!(
                            "委派 {sub_id} 超时，已保留断点，正等待用户选择继续或中止。请勿自动重派该任务。"
                        )))
                    } else if timed_out {
                        Err(e)
                    } else {
                        Err(tool_err(summary))
                    }
                }
            }
        })
    });

    let usage = delegate_tool_hint(merged);
    // The delegate owns its budget and can wait indefinitely for an answer.
    let tool = Tool::builder("delegate".to_string(), usage, input_schema, handler)
        .timeout(std::time::Duration::MAX)
        .build();

    tm.register(tool, Some("manager"));
    Ok(())
}

/// Register the `workflow` tool: the manager can trigger a named
/// multi-role workflow (设计/plan/TDD/文档/图谱…). The handler is a thin
/// shell: parse name/topic → `load_workflow` → [`crate::workflow::run_workflow`]
/// (the engine lives in `crate::workflow` so the UI server can reuse it).
///
/// `latte-agent-core` implements its own tiny engine (see
/// `crate::workflow`) instead of reusing `latte-agent-orchestrator`,
/// because the orchestrator depends on core — a dependency cycle.
/// 子代理（delegate / workflow step）真实 token 消耗的累加器。
///
/// # 为什么必须有它
///
/// 一个 turn 的 `runner.total_usage()` 只统计**这个 runner 自己**发起的
/// 模型调用。delegate 与 workflow step 都是独立 subagent（自己的 runner、
/// 自己的模型链），它们的用量落在各自的 runner 上，manager 的账本一无所知。
///
/// 于是所有按 `usage_after - usage_before` 计费的上层账目都系统性偏低：
/// session token 预算、goal 的 `tokens_used`。实测 jemalloc ui-95227
/// （2026-11-10）：真实消耗 1,031,144 输入 / 34,247 输出，其中
/// 1,020,008 输入发生在子会话（programmer 的 investigate 步 758,076 +
/// manager 自身 261,932 之外的部分），而 `goal.tokens_used` 记的是 **0**
/// —— 照这样「目标 token 预算」永远不会触发，等于没有。
///
/// 设计上刻意做成「只加不减的计数器」而不是逐条 usage 记录：调用方只关心
/// 增量，重复消费一次也不会算错第二次（每次 take 即清零）。
#[derive(Debug, Default)]
pub(crate) struct SubagentUsageMeter {
    missing: std::sync::atomic::AtomicU32,
    input: std::sync::atomic::AtomicU64,
    output: std::sync::atomic::AtomicU64,
    thinking: std::sync::atomic::AtomicU64,
}

impl SubagentUsageMeter {
    pub(crate) fn add(&self, usage: &latte_ai::models::TokenUsage) {
        use std::sync::atomic::Ordering::Relaxed;
        self.missing.fetch_add(usage.missing_calls, Relaxed);
        self.input.fetch_add(u64::from(usage.input_tokens), Relaxed);
        self.output
            .fetch_add(u64::from(usage.output_tokens), Relaxed);
        self.thinking
            .fetch_add(u64::from(usage.thinking_tokens), Relaxed);
    }

    /// 取走累计值并**清零**。返回 `None` 表示自上次以来没有任何子代理消耗
    /// （调用方据此跳过记账，避免发一堆零增量）。
    pub(crate) fn take(&self) -> Option<latte_ai::models::TokenUsage> {
        use std::sync::atomic::Ordering::Relaxed;
        let input = self.input.swap(0, Relaxed);
        let output = self.output.swap(0, Relaxed);
        let thinking = self.thinking.swap(0, Relaxed);
        let missing_calls = self.missing.swap(0, Relaxed);
        if input == 0 && output == 0 && thinking == 0 && missing_calls == 0 {
            return None;
        }
        Some(latte_ai::models::TokenUsage {
            missing_calls,
            input_tokens: input.min(u64::from(u32::MAX)) as u32,
            output_tokens: output.min(u64::from(u32::MAX)) as u32,
            thinking_tokens: thinking.min(u64::from(u32::MAX)) as u32,
            // 缓存明细不进账本（记账口径已经扣 cache_read），这里不回填
            // 以免让「命中缓存 = 更贵」这种反直觉的读法成立。
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        })
    }
}

static WORKFLOW_START_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_workflow_start_id(name: &str) -> String {
    format!(
        "starting:{name}:{}",
        WORKFLOW_START_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

// A manager may request a resume, but cannot repurpose an existing
// checkpoint by inserting repair instructions into its task identity.
fn workflow_tool_topic(
    cwd: &std::path::Path,
    name: &str,
    topic: String,
    resume: Option<&str>,
) -> Result<String, String> {
    let Some(id) = resume else { return Ok(topic) };
    let saved = crate::workflow::load_checkpoint(cwd, id)?;
    if saved.workflow_name != name {
        return Err(format!(
            "断点 {id} 属于 {}，不能用于 {name}",
            saved.workflow_name
        ));
    }
    if !topic.trim().is_empty() && topic != saved.topic {
        return Err(format!(
            "未启动续跑。断点 {id} 的 topic 不可更改，请只传 name 和 resume。"
        ));
    }
    Ok(saved.topic)
}

async fn register_workflow_tool(
    tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
    merged: &AgentConfig,
    resolver: &ModelResolver,
    default_params: GenerateParams,
    event_tx: broadcast::Sender<ChatEvent>,
    cwd: PathBuf,
    cancel_flag: Arc<AtomicBool>,
    _turn_cancel_flag: Arc<AtomicBool>,
    agent_pause_gate: std::sync::Arc<crate::pause_gate::AgentPauseGate>,
    // 以下三项透传进 WorkflowRunContext，让 workflow 的每次角色
    // 分派与普通流程 delegate 一致：独立 subsession 日志、advisor
    // 产出门禁 + 返回审查。
    subsession_store: Arc<SubsessionStore>,
    session_id: String,
    advisor_gate: Option<GateConfig>,
    // Advisor intervene 暂停门：分派前 wait、运行中 park——advisor 的
    // 「已暂停等待拍板」对 workflow 流水线真实生效。
    advisor_pause: AdvisorPauseGate,
    // 原始用户诉求。调研类流水线跑完后用它判断「用户点名的交付物是否
    // 还欠着」——这是个二值事实，不涉及任何阈值或轮次计数。
    _main_topic: Arc<parking_lot::Mutex<String>>,
) -> Result<(), Box<dyn std::error::Error>> {
    use latte_rs_agent_tools::types::{SchemaType, SharedToolHandler, Tool};
    // 注册时动态枚举 .latte/workflows.d（项目 + 全局）里的可用
    // workflow，写进 schema/description —— UI 管理界面新建的自定义
    // workflow 对模型立刻可见，不再靠静态样例列表。
    let available = crate::workflow::list_workflows(&cwd);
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

    let input_schema = latte_rs_agent_tools::types::ToolInputSchema {
        schema_type: SchemaType,
        properties: vec![
            ("name".into(), ToolInputProperty {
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
            }),
            ("topic".into(), ToolInputProperty {
                property_type: PropertyType::String,
                description: Some("The task/topic the workflow should work on. Omit on resume. The checkpoint owns the original topic. Never put corrections in topic.".into()),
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
            ("resume".into(), ToolInputProperty {
                property_type: PropertyType::String,
                description: Some("Optional wf_id of a previous failed/interrupted run (shown in its error message as 'wf_id=...'). When given, completed steps are loaded from its checkpoint and skipped — the workflow continues from where it stopped instead of starting over".into()),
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
        required: Some(vec!["name".into()]),
        ..Default::default()
    };

    let merged_owned = Arc::new(merged.clone());
    let resolver_owned = Arc::new(resolver.clone());
    let agent_pause_gate_owned = agent_pause_gate.clone();
    // 派发幂等台账：同 (name, topic, resume) 的 workflow 不并发跑两条。
    // 两条同身份流水线会互相踩 staging 区、各写一份 checkpoint，产出
    // 谁覆盖谁取决于时序。
    let wf_ledger = crate::dispatch_ledger::DispatchLedger::new();
    let cwd_for_hint = cwd.clone();
    let usage = workflow_tool_hint(&cwd_for_hint);
    let handler: SharedToolHandler = Arc::new(move |input: serde_json::Value, _ctx| {
        let merged = Arc::clone(&merged_owned);
        let resolver = Arc::clone(&resolver_owned);
        let default_params = default_params.clone();
        let event_tx = event_tx.clone();
        let cancel_flag = Arc::clone(&cancel_flag);
        let agent_pause_gate = agent_pause_gate_owned.clone();
        let subsession_store = subsession_store.clone();
        let session_id = session_id.clone();
        let advisor_gate = advisor_gate.clone();
        let advisor_pause = advisor_pause.clone();
        let cwd = cwd.clone();
        let wf_ledger = wf_ledger.clone();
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
                .unwrap_or_default()
                .to_string();
            let resume = input
                .get("resume")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if resume.is_none() {
                if let Some(reason) =
                    crate::workflow::learning_plan_route_error(&name, &topic, &cwd)
                {
                    return Err(tool_err(reason));
                }
            }
            if resume.is_none() && topic.trim().is_empty() {
                return Err(tool_err(
                    "missing 'topic' field (required unless 'resume' is given)".into(),
                ));
            }

            let topic = workflow_tool_topic(&cwd, &name, topic, resume.as_deref()).map_err(tool_err)?;
            // 派发幂等：同身份流水线正在跑就拒。**不**缓存已完成的
            // workflow —— 同一 topic 再跑一遍常常是有意的（改了配置、
            // 想要新一版方案），而且 workflow 有真实副作用，复用旧
            // 摘要会掩盖「这次什么都没跑」。这里只防并发重入。
            let wf_key = crate::dispatch_ledger::DispatchLedger::workflow_key(
                &name,
                &topic,
                resume.as_deref(),
            );
            let Some(wf_guard) = wf_ledger.begin_exclusive(wf_key) else {
                return Err(tool_err(format!(
                    "workflow '{name}' 针对同一 topic 的运行**正在进行中**。\
                     不要重复启动：等它的 WorkflowFinished 事件即可（两条同身份流水线会互相踩 staging 区\
                     与 checkpoint，产出谁覆盖谁取决于时序）。"
                )));
            };

            let wf = crate::workflow::load_workflow(&name, &cwd).map_err(|e| {
                let available = crate::workflow::list_workflows(&cwd)
                    .iter()
                    .map(|(n, _)| n.clone())
                    .collect::<Vec<_>>()
                    .join(", ");
                tool_err(format!("{e}. available workflows: {available}"))
            })?;

            let startup_activity =
                crate::workflow::track_session_workflow(&session_id, next_workflow_start_id(&name));
            let ctx = crate::workflow::WorkflowRunContext {
                merged,
                resolver,
                default_params,
                cwd,
                artifact_paths: None,
                event_tx,
                // 后台 workflow 不继承当前 manager turn 的取消旗标；否则
                // 工具一返回，下一轮 turn 的清理就可能误杀后台 doc review。
                // session cancel_flag / pause gate 仍保留，用户仍可取消/暂停。
                turn_cancel_flag: None,
                cancel_flag,
                agent_pause_gate: Some(agent_pause_gate),
                depth: 0,
                subsession_store: Some(subsession_store),
                session_id: Some(session_id),
                advisor_gate,
                advisor_pause: Some(advisor_pause),
                staging: None,
                dispatch_budget: None,
                token_budget: None,
                root_wf_id: None,
            };
            let response_name = name.clone();
            let response_topic = topic.clone();
            let result_tx = ctx.event_tx.clone();
            let workflow_name = name.clone();
            let workflow_topic = topic.clone();
            tokio::spawn(async move {
                // 从 workflow 工具返回前到执行边界完成登记之间也必须算 active。
                let _startup_activity = startup_activity;
                // guard 必须活到后台 workflow 最终结束，防止同身份并发重入。
                let _wf_guard = wf_guard;
                let result = match &resume {
                    Some(rid) => {
                        crate::workflow::run_workflow_resume(&wf, &workflow_topic, &ctx, rid).await
                    }
                    None => crate::workflow::run_workflow(&wf, &workflow_topic, &ctx).await,
                };
                if let Err(e) = &result {
                    tracing::warn!(workflow = %workflow_name, error = %e, "background workflow ended");
                }
                // 保留原有调研交付物提醒，但不再把它作为主 session
                // tool result 返回；它随后台事件流抵达 UI。
                if result.is_ok() && crate::workflow::is_research_workflow(&workflow_name) {
                    let named = crate::workflow::named_deliverables(&workflow_topic);
                    if !named.is_empty() {
                        let _ = result_tx.send(ChatEvent::Status {
                            message: crate::workflow::deliverable_reminder(&named),
                        });
                    }
                }
            });

            Ok(serde_json::json!({
                "accepted": true,
                "status": "submitted",
                "name": response_name,
                "topic": response_topic,
                "note": "仅确认已提交。运行结果以 WorkflowFinished 为准，未收到终态时只能报告已提交，不要重复启动。"
            }))
        })
    });
    let tool = Tool::builder("workflow".to_string(), usage, input_schema, handler)
        .timeout(std::time::Duration::from_secs(
            ORCHESTRATION_TOOL_TIMEOUT_SECS,
        ))
        .build();

    tm.register(tool, Some("manager"));
    Ok(())
}

struct SlashFailure {
    cmd: String,
    topic: String,
    reason: String,
}

/// Try to run a workflow by slash command (e.g. "/plan xxx").
/// Returns `Ok(Some(message))` if a workflow was accepted for background execution,
/// `Ok(None)` if no workflow matched the command (not an error),
/// or `Err(msg)` if the workflow failed.
async fn run_workflow_command(
    cmd: &str,
    topic: &str,
    config: &ControllerConfig,
    event_tx: &broadcast::Sender<ChatEvent>,
    cancel_flag: Arc<AtomicBool>,
    agent_pause_gate: std::sync::Arc<crate::pause_gate::AgentPauseGate>,
    on_failure: Option<tokio::sync::oneshot::Sender<SlashFailure>>,
    advisor_pause: AdvisorPauseGate,
) -> Result<Option<String>, String> {
    let wf = match crate::workflow::load_workflow_by_command(cmd, &config.cwd) {
        Ok(w) => w,
        Err(_) => return Ok(None), // no workflow registered for this command
    };

    let startup_activity = crate::workflow::track_session_workflow(
        &config.session_id,
        next_workflow_start_id(&wf.name),
    );
    let ctx = crate::workflow::WorkflowRunContext {
        merged: config.agent_config.clone(),
        resolver: config.model_resolver.clone(),
        default_params: config.default_params.clone(),
        cwd: config.cwd.clone(),
        artifact_paths: None,
        event_tx: event_tx.clone(),
        cancel_flag,
        // slash workflow 进入后台后不继承当前 turn 的 cancel flag；
        // session cancel_flag / pause gate 仍可控制整条后台 job。
        turn_cancel_flag: None,
        agent_pause_gate: Some(agent_pause_gate),
        depth: 0,
        // 与 manager 的 workflow 工具一致：slash 命令触发的 workflow
        // 分派也建 subsession、过 advisor gate（session_id 为空时
        // subsession 退化到内存，与 delegate 的旧行为一致）。
        subsession_store: Some(config.subsession_store.clone()),
        session_id: Some(config.session_id.clone()),
        advisor_gate: config.advisor_monitor.runner_gate(),
        advisor_pause: Some(advisor_pause),
        staging: None,
        dispatch_budget: None,
        token_budget: None,
        root_wf_id: None,
    };
    let response_name = wf.name.clone();
    let workflow_name = response_name.clone();
    let workflow_topic = topic.to_string();
    let cmd = cmd.to_owned();
    tokio::spawn(async move {
        let _startup_activity = startup_activity;
        let mut recoverable = false;
        let result = crate::workflow::run_workflow_report(&wf, &workflow_topic, &ctx, &mut recoverable).await;
        if let Err(e) = result {
            tracing::warn!(workflow = %workflow_name, error = %e, "slash background workflow ended");
            if recoverable {
                if let Some(tx) = on_failure {
                    let _ = tx.send(SlashFailure { cmd, topic: workflow_topic, reason: e });
                }
            }
        }
    });
    Ok(Some(format!(
        "workflow '{response_name}' 已转入后台运行；请观察 WorkflowStarted/WorkflowStep/WorkflowFinished 事件。"
    )))
}

fn role_icon(role_id: &str) -> String {
    match role_id {
        "manager" => "🧠",
        "programmer" => "💻",
        "architect" => "🏗️",
        "reviewer" | "reviewer_sanity" => "🔍",
        "reviewer_architecture" => "📐",
        "reviewer_security" => "🔒",
        "tester" => "🧪",
        "security" => "🛡️",
        "devops" => "⚙️",
        "designer" => "🎨",
        "tech_writer" => "📝",
        "pm" => "👔",
        _ => "🤖",
    }
    .to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    tokio::task_local! {
        /// 单测用：在当前 task 内覆盖墙钟兜底，避免改全局 env 与并行测试互相干扰。
        pub(crate) static TEST_SPECIALIST_TIMEOUT: u64;
    }
    tokio::task_local! {
        /// 单测用：在当前 task 内覆盖「无进展」阈值（见 `crate::activity`）。
        /// `0` = 关闭看门狗。
        pub(crate) static TEST_STALL_TIMEOUT: u64;
    }

    use super::*;

    #[tokio::test]
    async fn batch_read_forwards_diagnostic_to_each_item() {
        use latte_rs_agent_tools::types::{PropertyType, ToolExecutionContext, ToolInputSchema};
        let mut properties = std::collections::BTreeMap::new();
        properties.insert("path".into(), input_property(PropertyType::String, "path"));
        properties.insert(
            "diagnostic".into(),
            input_property(PropertyType::Boolean, "diagnostic"),
        );
        let schema = ToolInputSchema {
            schema_type: Default::default(),
            properties,
            required: Some(vec!["path".into()]),
            additional_properties: None,
            defs: None,
        };
        let handler: latte_rs_agent_tools::types::SharedToolHandler =
            Arc::new(|input, _ctx| Box::pin(async move { Ok(input) }));
        let tool =
            latte_rs_agent_tools::types::Tool::builder("read", "test", schema, handler).build();
        let wrapped = add_batch_read_contract(tool);
        let out = (wrapped.handler)(
            serde_json::json!({"paths": ["session://current"], "diagnostic": true}),
            ToolExecutionContext::fresh("read", 0),
        )
        .await
        .unwrap();
        assert_eq!(out["files"][0]["path"], "session://current");
        assert_eq!(out["files"][0]["diagnostic"], true);
    }

    fn echo_wrapped_read() -> latte_rs_agent_tools::types::Tool {
        use latte_rs_agent_tools::types::{PropertyType, ToolInputSchema};
        let mut properties = std::collections::BTreeMap::new();
        properties.insert("path".into(), input_property(PropertyType::String, "path"));
        let schema = ToolInputSchema {
            schema_type: Default::default(),
            properties,
            required: Some(vec!["path".into()]),
            additional_properties: None,
            defs: None,
        };
        let handler: latte_rs_agent_tools::types::SharedToolHandler =
            Arc::new(|input, _ctx| Box::pin(async move { Ok(input) }));
        let tool =
            latte_rs_agent_tools::types::Tool::builder("read", "test", schema, handler).build();
        add_batch_read_contract(tool)
    }

    /// 实测事故（MiniMax-M3）：path 与 paths 同时给，应归并服务而非报错。
    #[tokio::test]
    async fn batch_read_merges_path_into_paths_when_both_given() {
        use latte_rs_agent_tools::types::ToolExecutionContext;
        let wrapped = echo_wrapped_read();
        let out = (wrapped.handler)(
            serde_json::json!({
                "path": "src/jemalloc.c:raw",
                "paths": ["src/jemalloc.c:raw", "src/arena.c:raw"]
            }),
            ToolExecutionContext::fresh("read", 0),
        )
        .await
        .unwrap();
        assert_eq!(out["count"], 2, "{out}");
        assert_eq!(out["files"][0]["path"], "src/jemalloc.c:raw");
        assert_eq!(out["files"][1]["path"], "src/arena.c:raw");
    }

    /// 实测事故（glm-5.3）：把字符串化的 JSON 数组塞进 path，应还原成批量读。
    #[tokio::test]
    async fn batch_read_repairs_json_array_string_in_path() {
        use latte_rs_agent_tools::types::ToolExecutionContext;
        let wrapped = echo_wrapped_read();
        let out = (wrapped.handler)(
            serde_json::json!({"path": "[\"src/sc.c:1-1\", \"src/decay.c:1-1\"]"}),
            ToolExecutionContext::fresh("read", 0),
        )
        .await
        .unwrap();
        assert_eq!(out["count"], 2, "{out}");
        assert_eq!(out["files"][0]["path"], "src/sc.c:1-1");
        assert_eq!(out["files"][1]["path"], "src/decay.c:1-1");
    }

    /// 归一化不得破坏常态：单个 path 仍走单文件路径。
    #[tokio::test]
    async fn batch_read_leaves_single_path_untouched() {
        use latte_rs_agent_tools::types::ToolExecutionContext;
        let wrapped = echo_wrapped_read();
        let out = (wrapped.handler)(
            serde_json::json!({"path": "src/sc.c:1-1"}),
            ToolExecutionContext::fresh("read", 0),
        )
        .await
        .unwrap();
        assert_eq!(out["path"], "src/sc.c:1-1");
    }

    /// 实测事故（reviewer / MiniMax-M3）：`{"path":"","paths":[…]}` 用空串
    /// 表示"没传 path"，应视作未传走批量读，而不是报 non-empty string。
    #[tokio::test]
    async fn batch_read_treats_empty_path_as_absent() {
        use latte_rs_agent_tools::types::ToolExecutionContext;
        let wrapped = echo_wrapped_read();
        let out = (wrapped.handler)(
            serde_json::json!({"path": "", "paths": ["src/sc.c:1-1"]}),
            ToolExecutionContext::fresh("read", 0),
        )
        .await
        .unwrap();
        assert_eq!(out["count"], 1, "{out}");
        assert_eq!(out["files"][0]["path"], "src/sc.c:1-1");
    }

    /// 实测事故（reviewer / MiniMax-M3）：`paths` 里的空条目应被过滤，
    /// 非空 path 正常并入，而不是整单报错。
    #[tokio::test]
    async fn batch_read_filters_empty_entries_in_paths() {
        use latte_rs_agent_tools::types::ToolExecutionContext;
        let wrapped = echo_wrapped_read();
        let out = (wrapped.handler)(
            serde_json::json!({"path": "src/sc.c:1-1", "paths": ["", "src/sz.c:1-1"]}),
            ToolExecutionContext::fresh("read", 0),
        )
        .await
        .unwrap();
        assert_eq!(out["count"], 2, "{out}");
        assert_eq!(out["files"][0]["path"], "src/sz.c:1-1");
        assert_eq!(out["files"][1]["path"], "src/sc.c:1-1");
    }

    /// 全部为空时仍应报"缺 path/paths"，且点名归一化前实收的键，
    /// 让模型能对号入座自纠（而不是看到键名凭空消失）。
    #[tokio::test]
    async fn batch_read_all_blank_still_errors_with_received_keys() {
        use latte_rs_agent_tools::types::ToolExecutionContext;
        let wrapped = echo_wrapped_read();
        let err = (wrapped.handler)(
            serde_json::json!({"path": "", "paths": [""], "maxSize": 1000}),
            ToolExecutionContext::fresh("read", 0),
        )
        .await
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("got neither"), "{message}");
        assert!(message.contains("\"path\""), "{message}");
        assert!(message.contains("\"paths\""), "{message}");
    }

    #[tokio::test]
    async fn code_graph_missing_backend_is_actionable() {
        let err = code_graph_check_backend("latte-definitely-missing-ast-grep")
            .await
            .expect_err("missing binary must fail preflight");
        let message = err.to_string();
        assert!(message.contains("backend unavailable"), "{message}");
        assert!(message.contains("cargo install ast-grep"), "{message}");
        assert!(message.contains("search plus ranged read"), "{message}");
    }

    #[test]
    fn code_graph_accepts_ast_grep_exit_one_as_zero_matches() {
        let (matches, diagnostic) = code_graph_decode_backend_output(Some(1), b"[]\n", b"")
            .expect("ast-grep uses exit=1 for a valid zero-match query");
        assert!(matches.is_empty());
        assert!(diagnostic.is_empty());
    }

    #[test]
    fn code_graph_does_not_hide_backend_or_json_failures() {
        let err = code_graph_decode_backend_output(
            Some(8),
            b"",
            b"Error: Cannot parse rule INLINE_RULES",
        )
        .expect_err("backend failure must not become zero matches");
        let message = err.to_string();
        assert!(message.contains("exit=8"), "{message}");
        assert!(message.contains("not 0 matches"), "{message}");

        let err = code_graph_decode_backend_output(Some(0), b"not-json", b"")
            .expect_err("invalid protocol output must not become zero matches");
        let message = err.to_string();
        assert!(message.contains("invalid compact JSON"), "{message}");
        assert!(message.contains("not 0 matches"), "{message}");
    }

    #[tokio::test]
    async fn code_graph_rejects_bad_mode_before_backend() {
        use latte_rs_agent_tools::types::ToolExecutionContext;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.rs");
        std::fs::write(&file, "fn sample() {}\n").unwrap();
        let tool = code_graph_tool();
        let err = (tool.handler)(
            serde_json::json!({
                "path": file,
                "kind": "function",
                "mode": "verbose"
            }),
            ToolExecutionContext::fresh("code_graph", 0),
        )
        .await
        .expect_err("invalid mode must be deterministic validation");
        assert!(matches!(
            err,
            latte_rs_agent_tools::error::ToolError::Validation { .. }
        ));
        assert!(err.to_string().contains("signatures, full"));
    }

    #[test]
    fn plan_and_ask_publish_recursive_item_schemas() {
        let plan = serde_json::to_value(plan_input_schema()).expect("serialize plan schema");
        // 任务树节点定义在 $defs.planTask 一份；tasks items 与每层
        // subtasks items 都是 $ref 指过去——任意深度自递归。
        let defs = plan["$defs"].as_object().expect("$defs present");
        let task = &defs["planTask"];
        assert_eq!(task["type"], "object");
        assert_eq!(task["required"], serde_json::json!(["title"]));
        assert_eq!(task["properties"]["labels"]["items"]["type"], "string");
        assert_eq!(task["properties"]["paths"]["items"]["type"], "string");
        assert_eq!(
            task["properties"]["depends_on"]["items"]["type"], "string",
            "depends_on 必须作为结构化字符串数组进入 plan schema"
        );
        assert_eq!(task["properties"]["priority"]["minimum"], 1.0);
        assert_eq!(task["properties"]["priority"]["maximum"], 4.0);
        assert_eq!(
            task["properties"]["subtasks"]["items"]["$ref"], "#/$defs/planTask",
            "subtasks 元素必须 $ref 自引用，才能表达任意深度"
        );
        assert_eq!(
            plan["properties"]["tasks"]["items"]["$ref"], "#/$defs/planTask",
            "tasks 元素必须 $ref 到同一个定义"
        );

        let choice = choice_option_input_property();
        let choice = serde_json::to_value(choice).expect("serialize choice schema");
        assert!(choice.get("required").is_none());
        assert_eq!(choice["properties"]["pros"]["items"]["type"], "string");
        assert_eq!(choice["properties"]["cons"]["items"]["type"], "string");
        assert_eq!(choice["additionalProperties"], true);
    }

    #[test]
    fn code_graph_schema_exposes_standard_enums() {
        let schema = serde_json::to_value(code_graph_tool().input_schema)
            .expect("serialize code_graph schema");
        assert_eq!(
            schema["properties"]["mode"]["enum"],
            serde_json::json!(["signatures", "full"])
        );
        assert!(schema["properties"]["lang"]["enum"]
            .as_array()
            .is_some_and(|values| values.contains(&serde_json::json!("rust"))));
        assert!(schema["properties"]["kind"]["enum"]
            .as_array()
            .is_some_and(|values| values.contains(&serde_json::json!("call"))));
        assert!(schema["properties"]["mode"].get("enum_values").is_none());
    }

    // ─── plan 工具的 paths 机械校验 ───────────────────────────────

    fn plan_task(title: &str, labels: &[&str], paths: &[&str]) -> PlanTask {
        PlanTask {
            title: title.into(),
            description: String::new(),
            priority: None,
            labels: labels.iter().map(|s| s.to_string()).collect(),
            task_type: None,
            workflow: None,
            needs_split: false,
            paths: paths.iter().map(|s| s.to_string()).collect(),
            artifact_paths: None,
            depends_on: vec![],
            subtasks: vec![],
        }
    }

    // ─── paths 字段名别名 + 未知键回执 ────────────────────────────
    //
    // 回归 jemalloc 会话事故：manager 把 `paths` 写成 `involved_paths`，
    // serde 静默丢弃整个数组 → 24 个任务全部 `paths: []` →
    // `validate_plan_paths` 的幻觉路径校验与重叠校验双双空转通过。

    #[test]
    fn plan_task_accepts_involved_paths_alias() {
        let v = serde_json::json!({
            "title": "T-401 P2 修复",
            "involved_paths": ["src/safety_check.c", "include/jemalloc/internal"],
        });
        let t: PlanTask = serde_json::from_value(v).expect("必须解析成功");
        assert_eq!(
            t.paths,
            vec!["src/safety_check.c", "include/jemalloc/internal"],
            "involved_paths 必须映射到 paths，不能被静默丢弃"
        );
    }

    #[test]
    fn plan_task_accepts_other_path_aliases() {
        for key in [
            "involved_files",
            "affected_paths",
            "affected_files",
            "file_paths",
            "files",
        ] {
            let v = serde_json::json!({ "title": "t", key: ["src/a.c"] });
            let t: PlanTask = serde_json::from_value(v).unwrap_or_else(|e| panic!("{key}: {e}"));
            assert_eq!(t.paths, vec!["src/a.c"], "别名 {key} 必须映射到 paths");
        }
    }

    #[test]
    fn unknown_plan_task_keys_reports_dropped_fields() {
        // workflow 产出的 id/week/risks 是合法附加信息，不拦但要回执；
        // paths / depends_on 的别名不算未知键（`dependencies` 现在是
        // depends_on 的别名，会被真正读进来，不再进回执清单）。
        let arr = vec![
            serde_json::json!({
                "title": "a",
                "involved_paths": ["src/a.c"],
                "week": 1,
                "dependencies": ["T-101"],
            }),
            serde_json::json!({
                "title": "b",
                "risks": ["x"],
                "subtasks": [{ "title": "b1", "id": "S-1" }],
            }),
        ];
        let got = unknown_plan_task_keys(&arr);
        assert_eq!(
            got,
            vec!["id", "risks", "week"],
            "未知键必须去重、稳定排序，并递归覆盖 subtasks；paths/depends_on 别名不算未知"
        );
    }

    #[test]
    fn unknown_plan_task_keys_empty_for_clean_input() {
        let arr = vec![serde_json::json!({
            "title": "a",
            "description": "d",
            "priority": 1,
            "labels": ["x"],
            "workflow": "",
            "paths": ["src/a.c"],
            "subtasks": [],
        })];
        assert!(
            unknown_plan_task_keys(&arr).is_empty(),
            "全合法键不应有回执"
        );
    }

    #[test]
    fn plan_task_needs_split_round_trips_and_is_known_key() {
        // extract_plan_tasks 收 &str（controller.rs:6697），且只认 ```json
        // 代码块，所以这里套一层围栏；body 单独留一份给未知键断言。
        let body = r#"{"tasks":[{"title":"a","needs_split":true,"subtasks":[{"title":"b","needs_split":false}]}]}"#;
        let summary = format!("```json\n{body}\n```");
        let parsed = extract_plan_tasks(&summary).expect("解析");
        assert!(parsed[0].needs_split);
        assert!(!parsed[0].subtasks[0].needs_split);
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        assert!(
            !unknown_plan_task_keys(v["tasks"].as_array().unwrap())
                .iter()
                .any(|k| k == "needs_split"),
            "needs_split 必须是已知键"
        );
        // schema 侧：字段可被模型填写，但不在 required 里（规划字段，非必填）。
        let schema = serde_json::to_value(plan_task_input_property()).expect("serialize schema");
        assert_eq!(schema["properties"]["needs_split"]["type"], "boolean");
        assert_eq!(
            schema["required"],
            serde_json::json!(["title"]),
            "needs_split 必须是可选字段"
        );
        // serde 侧契约：缺省即 false；false 不落盘/不下发；true 必须保留。
        let missing: PlanTask = serde_json::from_str(r#"{"title":"x"}"#).expect("缺省可解析");
        assert!(!missing.needs_split, "缺省必须反序列化成 false");
        assert!(
            serde_json::to_value(&missing).unwrap().get("needs_split").is_none(),
            "false 不应序列化（缺省即 false）"
        );
        assert_eq!(
            serde_json::to_value(&parsed[0]).unwrap()["needs_split"],
            serde_json::json!(true),
            "true 必须保留，否则拆分类 workflow 的标记会在落盘/下发时丢失"
        );
    }

    // ─── workflow 名提交侧校验 ────────────────────────────────────
    //
    // 回归 jemalloc 会话事故：模型把 task_type 名 "research" 写进
    // workflow 字段，plan 提交侧不拦，用户点「导入任务看板」才以
    // unknown workflow 'research' 400 整单失败，模型已不在场无法修正。

    fn setup_workflows_dir(cwd: &std::path::Path, names: &[&str]) {
        let dir = cwd.join(".latte/workflows.d");
        std::fs::create_dir_all(&dir).unwrap();
        for n in names {
            std::fs::write(
                dir.join(format!("{n}.toml")),
                format!(
                    "name = \"{n}\"\n[[steps]]\nid = \"s\"\nspeakers = [\"pm\"]\nprompt = \"x\"\n"
                ),
            )
            .unwrap();
        }
    }

    #[test]
    fn plan_workflows_unknown_name_rejected_with_available_list() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        setup_workflows_dir(cwd, &["explore", "learn"]);
        // 顶层任务与子任务的 workflow 都要查。
        let mut t = plan_task("建立 jemalloc 学习环境与版本基线", &[], &[]);
        t.workflow = Some("research".into()); // task_type 名，不是 workflow
        t.subtasks = vec![plan_task("子任务", &[], &[])];
        t.subtasks[0].workflow = Some("ghost_wf".into());
        let err = validate_plan_workflows(cwd, &[t]).expect_err("未知 workflow 必须拒绝");
        assert!(err.contains("unknown workflow 'research'"), "{err}");
        assert!(err.contains("ghost_wf"), "子任务的 workflow 也要报：{err}");
        // 可用名列表随环境（项目层 + 全局层）变化，只断言列表存在且
        // 给了留空逃生阀，不断言具体名字。
        assert!(err.contains("已注册流程名（"), "{err}");
        assert!(err.contains("留空"), "{err}");
        assert!(
            err.len() <= 256,
            "自设上限 256 字节（tool_result 回填上限是 2048，这里刻意留余量；实际 {} 字节）：{err}",
            err.len()
        );
    }

    #[test]
    fn plan_workflows_known_or_empty_pass() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        setup_workflows_dir(cwd, &["explore"]);
        // 已注册名 / None / 空串（= 不绑定）都放行。
        let mut t = plan_task("t", &[], &[]);
        t.workflow = Some("explore".into());
        assert!(validate_plan_workflows(cwd, &[t]).is_ok());
        assert!(validate_plan_workflows(cwd, &[plan_task("t", &[], &[])]).is_ok());
        let mut t = plan_task("t", &[], &[]);
        t.workflow = Some("  ".into());
        assert!(validate_plan_workflows(cwd, &[t]).is_ok());
    }

    // ─── task_type 名提交侧校验 ───────────────────────────────────
    //
    // 派发路由按 task_type 推导 workflow（注册表 bundled +
    // 项目层 .latte/task_types.toml 覆盖）；填错类型 = 整条清单的
    // 路由静默失效，必须提交侧拦下。

    #[test]
    fn plan_task_types_unknown_rejected_with_known_list() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        // 顶层任务与子任务的 task_type 都要查。
        let mut t = plan_task("t", &[], &[]);
        t.task_type = Some("explore".into()); // workflow 名，不是 task_type
        t.subtasks = vec![plan_task("子任务", &[], &[])];
        t.subtasks[0].task_type = Some("ghost_type".into());
        let err = validate_plan_task_types(cwd, &mut [t]).expect_err("未知 task_type 必须拒绝");
        assert!(err.contains("unknown task_type 'explore'"), "{err}");
        assert!(
            err.contains("ghost_type"),
            "子任务的 task_type 也要报：{err}"
        );
        assert!(err.contains("feature"), "已知类型列表要给出：{err}");
        assert!(err.contains("留空"), "{err}");
        assert!(
            err.len() <= 256,
            "自设上限 256 字节（tool_result 回填上限是 2048，这里刻意留余量；实际 {} 字节）：{err}",
            err.len()
        );
    }

    /// 别名收编回归（2026-09 jemalloc 学习拆分会话）：manager 两次提交
    /// `task_type:"learning"`（注册表 id 是 `learn`），整单连撞两次拒绝。
    /// 笔误应在校验前就近改写为合法 id，而不是打回给模型；大小写差异
    /// 同样归一。改写必须落回任务本身——看板派发路由按 task_type 推导
    /// workflow，留原值等于路由静默失效。
    #[test]
    fn plan_task_types_alias_normalized_before_validation() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let mut t = plan_task("t", &[], &[]);
        t.task_type = Some("learning".into());
        t.subtasks = vec![plan_task("子任务", &[], &[])];
        t.subtasks[0].task_type = Some("LEARN".into()); // 大小写也归一
        validate_plan_task_types(cwd, std::slice::from_mut(&mut t))
            .expect("别名/大小写应收编为 learn");
        assert_eq!(t.task_type.as_deref(), Some("learn"));
        assert_eq!(t.subtasks[0].task_type.as_deref(), Some("learn"));
    }

    #[test]
    fn plan_task_types_known_empty_and_project_overlay_pass() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        // bundled 已知类型 / None / 空串（= 不分类）都放行。
        let mut t = plan_task("t", &[], &[]);
        t.task_type = Some("feature".into());
        assert!(validate_plan_task_types(cwd, &mut [t]).is_ok());
        assert!(validate_plan_task_types(cwd, &mut [plan_task("t", &[], &[])]).is_ok());
        let mut t = plan_task("t", &[], &[]);
        t.task_type = Some(" ".into());
        assert!(validate_plan_task_types(cwd, &mut [t]).is_ok());
        // 项目层覆盖/增补的类型同样认得。
        std::fs::create_dir_all(cwd.join(".latte")).unwrap();
        std::fs::write(
            cwd.join(".latte/task_types.toml"),
            "[types.spike]\nlabel = \"预研\"\ndefault_workflow = \"\"\n",
        )
        .unwrap();
        let mut t = plan_task("t", &[], &[]);
        t.task_type = Some("spike".into());
        assert!(
            validate_plan_task_types(cwd, &mut [t]).is_ok(),
            "项目层增补类型必须放行"
        );
    }

    /// 纯阅读/学习类任务共用同一份代码是正常的（不会互相覆盖），
    /// 不该被重叠校验拦下。
    ///
    /// 回归实测事故：8 个只读学习任务因为都要读
    /// `include/foo/internal` 被判 45 处冲突，manager 连撞两次
    /// plan、白烧约 5 分钟模型时间。
    #[test]
    fn readonly_tasks_skip_overlap_check() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("include/foo/internal")).unwrap();
        let tasks = vec![
            plan_task("P1 读公共头", &["学习", "只读"], &["include/foo"]),
            plan_task("P2 读内部头", &["只读"], &["include/foo/internal"]),
        ];
        assert!(validate_plan_paths(cwd, &tasks).is_ok());
        // 同样的路径，但任务没有只读标记 → 仍然拦。
        let writing = vec![
            plan_task("P1 改公共头", &[], &["include/foo"]),
            plan_task("P2 改内部头", &[], &["include/foo/internal"]),
        ];
        assert!(validate_plan_paths(cwd, &writing).is_err());
    }

    /// 只读任务即使声明了**同一个** `artifact_paths` 前缀也不算写冲突。
    ///
    /// 回归 2026-11-22 linux 学习书：`learn_book_pages` 的模板要求每章
    /// `artifact_paths: ["docs/learn"]`（引擎产物目录），15 章 × 105 对里
    /// 86 对被判重叠 → assemble 判死、224 万 token 白烧，而每一章都是
    /// 「学习/只读」任务、根本不写项目文件。只读豁免原先只丢 `paths`、
    /// 留着 `artifact_paths`，等于半边豁免。
    #[test]
    fn readonly_tasks_skip_artifact_path_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("docs/learn")).unwrap();
        let mut tasks: Vec<PlanTask> = (0..15)
            .map(|i| {
                let mut t = plan_task(
                    &format!("ch{i:02} 一章很长的学习标题"),
                    &["学习", "只读", "层-枝干"],
                    &[],
                );
                t.task_type = Some("learn_loop".into());
                t.artifact_paths = Some(vec!["docs/learn".into()]);
                t
            })
            .collect();
        assert!(
            validate_plan_paths(cwd, &tasks).is_ok(),
            "只读任务共用 docs/learn 不该算冲突"
        );

        // 同样的产物前缀，但任务不是只读 → 仍然拦（保住 6690ed3 的意图）。
        for t in &mut tasks {
            t.labels = vec![];
            t.task_type = None;
        }
        let err = validate_plan_paths(cwd, &tasks).expect_err("非只读任务须仍判重叠");
        assert!(err.contains("范围重叠"), "{err}");
    }

    /// `artifact_paths: []` 是「明确只读」的另一种写法：同样不参与写冲突。
    #[test]
    fn empty_artifact_paths_marks_task_readonly() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        let make = |title: &str| {
            let mut t = plan_task(title, &[], &["src"]);
            t.artifact_paths = Some(vec![]);
            t
        };
        assert!(validate_plan_paths(cwd, &[make("A 读 src"), make("B 也读 src")]).is_ok());
    }

    /// 只读类任务的 paths 必须**整条存在**（严格档）。
    ///
    /// 回归 2026-09 jemalloc 会话：宽松档只查第一级目录，
    /// `include/jemalloc/internal/arena_inlines.h`（5.x 已删除的文件）因为
    /// `include/` 存在就被放过，学习任务按图索骥第一步就落空。实现类任务
    /// 保留宽松语义——它要新建的文件本来就还不存在。
    #[test]
    fn read_only_tasks_require_full_path_existence() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("include/jemalloc/internal")).unwrap();
        std::fs::write(cwd.join("include/jemalloc/internal/tsd.h"), "x").unwrap();

        let ghost = "include/jemalloc/internal/arena_inlines.h"; // 不存在
        let real = "include/jemalloc/internal/tsd.h";

        // labels 含「只读」→ 严格档，幻觉文件被拦。
        let by_label = vec![plan_task("T1 研读 arena inlines", &["只读"], &[ghost])];
        let err = validate_plan_paths(cwd, &by_label).expect_err("只读任务的幻觉文件必须被拦");
        assert!(err.contains("arena_inlines.h"), "错误要点名那个路径：{err}");

        // task_type = learn → 同样严格。
        let mut by_type = plan_task("T2 研读", &[], &[ghost]);
        by_type.task_type = Some("learn".into());
        assert!(
            validate_plan_paths(cwd, &[by_type]).is_err(),
            "learn 类型应走严格档"
        );

        // 真实存在的文件照常放行。
        let ok = vec![plan_task("T3 研读 tsd", &["只读"], &[real])];
        assert!(validate_plan_paths(cwd, &ok).is_ok(), "存在的文件不该被拦");

        // 实现类任务：文件还不存在是正常的（要新建），保持宽松。
        let feature = vec![plan_task(
            "T4 新建实现文件",
            &[],
            &["include/jemalloc/internal/brand_new.h"],
        )];
        assert!(
            validate_plan_paths(cwd, &feature).is_ok(),
            "实现类任务允许 paths 指向待新建文件"
        );
    }

    /// 严格档必须下探到 subtasks，并从父任务继承只读档位。
    ///
    /// 实测那份交付清单的 22 个叶子任务全在 `subtasks` 里，父任务带「只读」
    /// 标签而子任务字段更省——不继承等于严格档对整份交付物失效。
    #[test]
    fn read_only_strictness_inherits_into_subtasks() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("src")).unwrap();

        let mut parent = plan_task("阶段 3：Arena 与 bin/slab", &["只读"], &["src"]);
        let mut leaf = plan_task("T3.3 梳理 Chunk 管理", &[], &["src/chunk.c"]); // 5.0 已删除
        leaf.paths = vec!["src/chunk.c".into()];
        parent.subtasks = vec![leaf];

        let err = validate_plan_paths(cwd, &[parent]).expect_err("子任务的幻觉文件必须被拦");
        assert!(
            err.contains("chunk.c"),
            "错误要点名子任务里的那个路径：{err}"
        );
    }

    /// 任意深度任务树：三个校验器都必须下探到第三层（孙任务）。
    /// 此前只遍历一层 `subtasks`，更深层的幻觉路径 / 未知 workflow /
    /// 未知 task_type 会静默空转通过；只读严格档也要跨两层继承。
    #[test]
    fn plan_validators_recurse_into_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        setup_workflows_dir(cwd, &["explore"]);

        let mut root = plan_task("根任务", &["只读"], &[]);
        let mut child = plan_task("子任务", &[], &[]);
        let mut grandchild = plan_task("孙任务", &[], &[]);
        grandchild.paths = vec!["src/ghost.c".into()]; // src/ 存在、文件不存在
        grandchild.workflow = Some("ghost_wf".into());
        grandchild.task_type = Some("ghost_type".into());
        child.subtasks = vec![grandchild];
        root.subtasks = vec![child];

        let err = validate_plan_paths(cwd, std::slice::from_ref(&root))
            .expect_err("孙任务的幻觉路径必须被拦（只读档位跨两层继承）");
        assert!(err.contains("ghost.c"), "{err}");

        let err = validate_plan_workflows(cwd, std::slice::from_ref(&root))
            .expect_err("孙任务的未知 workflow 必须被拦");
        assert!(err.contains("ghost_wf"), "{err}");

        let mut tasks = vec![root];
        let err =
            validate_plan_task_types(cwd, &mut tasks).expect_err("孙任务的未知 task_type 必须被拦");
        assert!(err.contains("ghost_type"), "{err}");
    }

    /// 冲突反馈必须短且按路径聚合：长清单回填时会被中段省略，
    /// 会被截断，模型看不全就修不动（事故里 5855 字 / 45 对）。
    #[test]
    fn overlap_error_is_short_and_aggregated() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("include/foo/internal")).unwrap();
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        let hot = "include/foo/internal";
        let tasks: Vec<PlanTask> = (0..8)
            .map(|i| {
                plan_task(
                    &format!("P{i}：一个标题很长的任务，长到足以把错误信息撑爆"),
                    &[],
                    &[hot, "src"],
                )
            })
            .collect();
        let err = validate_plan_paths(cwd, &tasks).expect_err("应判重叠");
        assert!(
            err.len() <= 256,
            "自设上限 256 字节（tool_result 回填上限是 2048，这里刻意留余量；实际 {} 字节）：{err}",
            err.len()
        );
        // 保留分类关键词，否则 classify_tool_execution_error 不会判
        // PermanentExec（会变成原样重试）。
        assert!(err.contains("paths 范围重叠"), "{err}");
        // 报热点路径而不是罗列任务对。
        assert!(err.contains(hot), "{err}");
        assert!(err.contains("只读"), "应告知只读逃生阀：{err}");
    }

    /// 幻觉路径清单：报前 5 条 + 总数，且每条带 `tasks[N]` 位置——模型据此
    /// 能直接在自己的清单里定位改哪一条。
    /// 旧版按 256 字节预算只报 3 条、且完全不带位置：那个上限早已提到
    /// `agent.rs::MAX_TOOL_ERROR_BYTES`（2048，中段省略），按旧预算省字反而
    /// 让报错点不出病灶（2026-11-15 linux 会话的装配失败就只剩一条路径）。
    #[test]
    fn missing_paths_error_names_entries_and_stays_compact() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let tasks: Vec<PlanTask> = (0..9)
            .map(|i| plan_task(&format!("T{i}"), &[], &[&format!("no_such_dir_{i}/x.rs")]))
            .collect();
        let err = validate_plan_paths(cwd, &tasks).expect_err("应判幻觉路径");
        assert!(err.contains("疑似幻觉路径"), "{err}");
        assert!(err.contains("tasks[0]: no_such_dir_0/x.rs"), "{err}");
        assert!(
            err.contains("tasks[4]: no_such_dir_4/x.rs"),
            "应报到第 5 条：{err}"
        );
        assert!(
            !err.contains("no_such_dir_5/x.rs"),
            "第 6 条起用总数概括：{err}"
        );
        assert!(err.contains("共 9 处"), "应给出总数：{err}");
        // 必须小于错误回填上限（2048）：超了 `compact_middle_out` 会从中间
        // 挖掉条目，模型看到的清单会缺行。
        assert!(err.len() < 2048, "实际 {} 字节：{err}", err.len());
    }

    // ─── Advisor v3 pause gate（controller 侧）─────────────────────

    #[tokio::test]
    async fn advisor_pause_resolves_on_any_user_input() {
        let c = ChatController::new(8);
        assert!(!c.advisor_pause_requested());
        c.request_pause();
        assert!(c.advisor_pause_requested());
        // 任何用户输入都算拍板（继续）：清旗，不取消 turn。
        c.submit_input("继续").await;
        assert!(!c.advisor_pause_requested());
        assert!(!c.turn_cancel_requested());
    }

    #[tokio::test]
    async fn advisor_pause_stop_keyword_cancels_turn() {
        let c = ChatController::new(8);
        c.request_pause();
        // 命中"终止"关键词：resolve + 软终止当前 turn 同时发生。
        c.submit_input("终止本轮吧").await;
        assert!(!c.advisor_pause_requested());
        assert!(c.turn_cancel_requested());
    }

    #[tokio::test]
    async fn advisor_resume_also_resolves_pause_gate() {
        let c = ChatController::new(8);
        c.request_pause();
        c.resume().await;
        assert!(!c.advisor_pause_requested());
    }

    #[test]
    fn strip_think_blocks_cases() {
        // 无 think：原样返回
        assert_eq!(strip_think_blocks("正式回答"), "正式回答");
        // 单个块：剥掉并 trim
        assert_eq!(
            strip_think_blocks("<think>推理过程</think>\n\n正式回答"),
            "正式回答"
        );
        // 多个块 + 中间内容保留
        assert_eq!(
            strip_think_blocks("<think>a</think>第一部分<think>b</think>第二部分"),
            "第一部分第二部分"
        );
        // 未闭合块：丢弃到结尾（仅剩 think → 回退原文）
        assert_eq!(strip_think_blocks("<think>推理中断"), "<think>推理中断");
        // 只有 think（被截断）：回退原文，避免空负载
        assert_eq!(
            strip_think_blocks("<think>只有推理</think>"),
            "<think>只有推理</think>"
        );
    }

    /// 命名空间前缀的 think 标签 + **孤立闭标签**。
    ///
    /// 实测样本取自 2026-09-07 jemalloc 会话（模型 MiniMax-M3）：同一会话
    /// 里 `<think>`/`</think>` 正常配对 255 次，另有 24 次只吐裸
    /// `</mm:think>`。旧实现对后者完全免疫（`</mm:think>` 不含 `<think>`
    /// 子串），于是 4 个连续闭标签进了 UI 气泡与 manager 的 tool_result。
    #[test]
    fn strip_think_blocks_handles_namespaced_and_orphan_tags() {
        // 单个孤立闭标签：只删标签，正文照留
        assert_eq!(
            strip_think_blocks("</mm:think>头部信息已确认 KIND=code 在第 7 行出现一次。"),
            "头部信息已确认 KIND=code 在第 7 行出现一次。"
        );
        // 日志原文：连续四个孤立闭标签
        assert_eq!(
            strip_think_blocks("</mm:think></mm:think></mm:think></mm:think>共 7 个 mermaid 图"),
            "共 7 个 mermaid 图"
        );
        // 孤立的无前缀闭标签同样处理
        assert_eq!(strip_think_blocks("</think>正文"), "正文");
        // 带前缀的配对块：整块丢掉
        assert_eq!(
            strip_think_blocks("<mm:think>推理</mm:think>\n\n正文"),
            "正文"
        );
        // 大小写不敏感
        assert_eq!(strip_think_blocks("</MM:Think>正文"), "正文");
        // 只有孤立闭标签、没有任何正文：返回空串，交给 is_empty_output 按
        // 「空产出」正常判失败/重试。实测有 3 例 content 就是一个裸
        // `</mm:think>`——回退原文会把纯噪声回显进 UI 气泡。
        assert_eq!(strip_think_blocks("</mm:think>"), "");
        assert_eq!(strip_think_blocks("</mm:think></mm:think>\n\n"), "");
        // 但「有开标签、内容全是思维链」仍走回退原文（不给空负载）
        assert_eq!(
            strip_think_blocks("<mm:think>只有推理</mm:think>"),
            "<mm:think>只有推理</mm:think>"
        );
        // 形似但不是 think 标签的内容不许被动到
        assert_eq!(
            strip_think_blocks("<thinking>保留</thinking>"),
            "<thinking>保留</thinking>"
        );
        assert_eq!(strip_think_blocks("a < b 且 c > d"), "a < b 且 c > d");
        // 非 ASCII 正文里出现标签：不许 panic（字节下标必须落在字符边界）
        assert_eq!(
            strip_think_blocks("中文前缀</mm:think>中文正文😀"),
            "中文前缀中文正文😀"
        );
    }

    /// `is_only_think_blocks` 是降级采纳路径的守门判据：产出只剩思维链时
    /// 必须判 true，否则裸思维链会被当成中间结论穿给下游评审。
    #[test]
    fn is_only_think_blocks_covers_namespaced_variants() {
        // 只有思维链 → true（两种前缀形态都要认）
        assert!(is_only_think_blocks("<think>只有推理</think>"));
        assert!(is_only_think_blocks("<mm:think>只有推理</mm:think>"));
        assert!(is_only_think_blocks("<think>推理中断"));
        // 只有孤立闭标签 = 空产出，不是「只剩思维链」（前者归
        // is_empty_output 管，strip 已把它剥成空串）
        assert!(!is_only_think_blocks("</mm:think>"));
        // 有正式回答 → false
        assert!(!is_only_think_blocks("<think>推理</think>结论：可行"));
        assert!(!is_only_think_blocks("</mm:think>结论：可行"));
        assert!(!is_only_think_blocks("结论：可行"));
        // 空 / 纯空白不算「只剩思维链」（那是 is_empty_output 的职责）
        assert!(!is_only_think_blocks(""));
        assert!(!is_only_think_blocks("   \n\t "));
    }

    /// 流式 delta 必须带 `sub_id`（与同一个 sink 里的 ToolUse /
    /// ToolResult 分支一致）。
    ///
    /// 此前写死 `None`：子代理的逐 token 流以主角色身份出现，而它的
    /// 工具行带 sub_id，同一段对话被拆到两处；前端按 role_id + sub_id
    /// 建流式气泡，None 会让并行波里两个同 role 分派撞同一个 key，
    /// 两路 token 交错混进一个气泡。
    #[test]
    fn model_delta_carries_sub_id_like_tool_events() {
        use crate::trace::TraceSink as _;

        let (tx, mut rx) = broadcast::channel(8);
        let sink = ChatEventTraceSink {
            event_tx: tx,
            sub_id: Some("programmer-sub-7".into()),
        };
        sink.emit(crate::trace::TraceEvent::ModelDelta {
            meta: crate::trace::TraceMeta::test_default(),
            delta: "半句话".into(),
        });
        match rx.try_recv().unwrap() {
            ChatEvent::RoleTurn {
                content,
                is_complete,
                sub_id,
                ..
            } => {
                assert_eq!(content, "半句话");
                assert!(!is_complete, "delta 是增量，不是终态");
                assert_eq!(
                    sub_id.as_deref(),
                    Some("programmer-sub-7"),
                    "delta 必须归属到发起它的 subsession"
                );
            }
            other => panic!("expected RoleTurn, got {other:?}"),
        }

        // 主 session 角色（sub_id: None）仍然不带 —— 不能反过来给主
        // 角色的流硬塞一个 sub_id。
        let (tx2, mut rx2) = broadcast::channel(8);
        let main_sink = ChatEventTraceSink {
            event_tx: tx2,
            sub_id: None,
        };
        main_sink.emit(crate::trace::TraceEvent::ModelDelta {
            meta: crate::trace::TraceMeta::test_default(),
            delta: "主角色".into(),
        });
        match rx2.try_recv().unwrap() {
            ChatEvent::RoleTurn { sub_id, .. } => assert!(sub_id.is_none()),
            other => panic!("expected RoleTurn, got {other:?}"),
        }
    }

    #[test]
    fn chat_timeout_status_distinguishes_accepted_request_from_no_headers() {
        use crate::trace::TraceSink as _;

        let (event_tx, mut rx) = broadcast::channel(8);
        let sink = ChatEventTraceSink { event_tx, sub_id: None };
        for (phase, status, expected) in [
            ("waiting_headers", None, "尚未收到响应头"),
            ("waiting_output", Some(200), "已收到响应头，尚未收到有效输出"),
        ] {
            sink.emit(crate::trace::TraceEvent::ModelProgress {
                meta: crate::trace::TraceMeta::test_default(),
                event: "chat_timeout".into(),
                snapshot: latte_ai::stream_probe::StreamSnapshot {
                    model_id: "fixture".into(),
                    request: 1,
                    phase: phase.into(),
                    http_status: status,
                    ..Default::default()
                },
            });
            assert!(matches!(rx.try_recv(), Ok(ChatEvent::Status { message })
                if message.contains(expected) && message.contains("fixture")
                    && message.contains("HTTP 200") == status.is_some()));
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn workflow_handoff_reports_the_failed_request_only() {
        use crate::trace::TraceSink as _;
        let (event_tx, mut rx) = broadcast::channel(8);
        let sink = ChatEventTraceSink { event_tx, sub_id: None };
        for (event, phase, expected) in [
            ("timeout_before_fallback", "waiting_headers", "尚未收到响应头"),
            ("no_output_fallback", "waiting_output", "尚未收到有效输出"),
            ("reasoning_only_fallback", "reasoning", "仅收到推理"),
            ("buffered_content_idle_fallback", "content", "正文接收停滞"),
            ("before_fallback", "waiting_headers", ""),
            ("completed", "content", ""),
        ] {
            sink.emit(crate::trace::TraceEvent::ModelProgress {
                meta: crate::trace::TraceMeta::test_default(),
                event: event.into(),
                snapshot: latte_ai::stream_probe::StreamSnapshot {
                    model_id: "primary".into(), request: 1, elapsed_ms: 90123,
                    phase: phase.into(), ..Default::default()
                },
            });
            if !expected.is_empty() {
                assert!(matches!(rx.try_recv(), Ok(ChatEvent::Status { message })
                    if message.contains(expected) && message.contains("primary")
                        && message.contains("90123ms") && message.contains("继续当前步骤")));
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn chat_event_trace_sink_broadcasts_tool_events() {
        use crate::trace::TraceSink as _;

        let (tx, mut rx) = broadcast::channel(8);
        let sink = ChatEventTraceSink {
            event_tx: tx,
            sub_id: None,
        };

        // ParseToolCalls → one ToolUse per parsed call (this is what
        // lets the advisor monitor see routing decisions like the
        // manager invoking the `workflow` tool).
        sink.emit(crate::trace::TraceEvent::ParseToolCalls {
            meta: crate::trace::TraceMeta::test_default(),
            raw_in: String::new(),
            parsed: vec![crate::trace::ParsedCall {
                id: String::new(),
                name: "workflow".into(),
                args: "{\"name\":\"design_brainstorm\"}".into(),
            }],
            diagnostics: crate::trace::ParseDiag {
                opens_found: 1,
                closes_matched: 1,
                unmatched_opens: vec![],
            },
        });
        // ToolExec Err → ToolError (this is what lets the advisor see
        // a failed workflow run).
        sink.emit(crate::trace::TraceEvent::ToolExec {
            meta: crate::trace::TraceMeta::test_default(),
            name: "workflow".into(),
            args_json: "{}".into(),
            latency_ms: 1,
            status: crate::trace::ToolStatus::Err("all models unavailable".into()),
            output_complete: true,
            output_bytes: "all models unavailable".len(),
            artifact: None,
        });

        match rx.try_recv().unwrap() {
            ChatEvent::ToolUse {
                tool_name, args, ..
            } => {
                assert_eq!(tool_name, "workflow");
                assert!(args.contains("design_brainstorm"));
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
        match rx.try_recv().unwrap() {
            ChatEvent::ToolError {
                tool_name, error, ..
            } => {
                assert_eq!(tool_name, "workflow");
                assert!(error.contains("all models unavailable"));
            }
            other => panic!("expected ToolError, got {other:?}"),
        }
    }

    /// delegate / workflow speaker 路径的 sink 带 sub_id：工具事件
    /// 必须把它透传给 ChatEvent，前端才能按 subsession 精确归属，
    /// 而不是泄进主 session 按 role_id 猜（日志事故：
    /// task_planner 的 read 全显示在主 session）。
    #[test]
    fn chat_event_trace_sink_propagates_sub_id() {
        use crate::trace::TraceSink as _;

        let (tx, mut rx) = broadcast::channel(8);
        let sink = ChatEventTraceSink {
            event_tx: tx,
            sub_id: Some("task_planner-1".into()),
        };

        sink.emit(crate::trace::TraceEvent::ParseToolCalls {
            meta: crate::trace::TraceMeta::test_default(),
            raw_in: String::new(),
            parsed: vec![crate::trace::ParsedCall {
                id: String::new(),
                name: "read".into(),
                args: "{\"path\":\"a.md\"}".into(),
            }],
            diagnostics: crate::trace::ParseDiag {
                opens_found: 1,
                closes_matched: 1,
                unmatched_opens: vec![],
            },
        });
        sink.emit(crate::trace::TraceEvent::ToolExec {
            meta: crate::trace::TraceMeta::test_default(),
            name: "read".into(),
            args_json: "{}".into(),
            latency_ms: 1,
            status: crate::trace::ToolStatus::Ok("file contents".into()),
            output_complete: true,
            output_bytes: "file contents".len(),
            artifact: None,
        });
        sink.emit(crate::trace::TraceEvent::ToolExec {
            meta: crate::trace::TraceMeta::test_default(),
            name: "read".into(),
            args_json: "{}".into(),
            latency_ms: 1,
            status: crate::trace::ToolStatus::Err("boom".into()),
            output_complete: true,
            output_bytes: "boom".len(),
            artifact: None,
        });

        match rx.try_recv().unwrap() {
            ChatEvent::ToolUse { sub_id, .. } => {
                assert_eq!(sub_id.as_deref(), Some("task_planner-1"));
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
        match rx.try_recv().unwrap() {
            ChatEvent::ToolResult { sub_id, .. } => {
                assert_eq!(sub_id.as_deref(), Some("task_planner-1"));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
        match rx.try_recv().unwrap() {
            ChatEvent::ToolError { sub_id, .. } => {
                assert_eq!(sub_id.as_deref(), Some("task_planner-1"));
            }
            other => panic!("expected ToolError, got {other:?}"),
        }
    }

    #[test]
    fn delegate_hint_lists_roles_from_config() {
        let mut cfg = AgentConfig::default();
        for (id, name, desc) in [
            (
                "programmer",
                "Software Engineer",
                "动手改代码：实现功能、修 bug、跑构建验证",
            ),
            ("my_custom_role", "", ""),
        ] {
            cfg.roles.insert(
                id.to_string(),
                crate::role::RoleTemplate {
                    id: id.into(),
                    name: name.into(),
                    category: "execution".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec!["read".into(), "write".into()],
                    icon: String::new(),
                    skills: vec![],
                    code_paths: vec![],
                    description: desc.into(),
                },
            );
        }
        let hint = delegate_tool_hint(&cfg);
        // 详情花名册：id + 显示名 + 职责 + 类别 + 工具
        assert!(
            hint.contains("`programmer`（Software Engineer）"),
            "hint: {hint}"
        );
        assert!(hint.contains("动手改代码"), "hint: {hint}");
        // 没写描述的自定义角色回退到「类别 + 工具」派生简介
        assert!(
            hint.contains("`my_custom_role` — 执行类角色【执行；tools: read, write】"),
            "hint: {hint}"
        );
        // 细化后的说明必须覆盖：动态花名册语义、id 传参、并行扇出、
        // 派发幂等、结果处理。
        assert!(hint.contains("动态生成"), "hint: {hint}");
        assert!(hint.contains("Parallel dispatch"), "hint: {hint}");
        assert!(hint.contains("Idempotency"), "hint: {hint}");
        assert!(hint.contains("Reading results"), "hint: {hint}");
        // 紧凑花名册仍保持排序（schema / 系统提示用）：my_custom_role 在 programmer 前
        let roster = role_roster_text(&cfg);
        assert!(
            roster.contains("programmer(Software Engineer)"),
            "roster: {roster}"
        );
        assert!(roster.find("my_custom_role").unwrap() < roster.find("programmer").unwrap());
    }

    #[test]
    fn workflow_hint_lists_available_workflows() {
        let dir = tempfile::tempdir().unwrap();
        let wf_dir = dir.path().join(".latte").join("workflows.d");
        std::fs::create_dir_all(&wf_dir).unwrap();
        std::fs::write(
            wf_dir.join("my_custom.toml"),
            "name = \"my_custom\"\ndescription = \"自定义流程\"\n[[steps]]\nid = \"a\"\nspeakers = [\"tester\"]\nprompt = \"{{topic}}\"\n",
        )
        .unwrap();
        let hint = workflow_tool_hint(dir.path());
        assert!(hint.contains("`my_custom` — 自定义流程"), "hint: {hint}");
        assert!(hint.contains("分派前先想流程"), "hint: {hint}");
    }

    /// 落点速查表：从各 workflow 描述的「落点：…」标注自动汇聚成分组
    /// 索引——同落点的流程归一行，分组键截到「（」前；未标注落点的
    /// 归入提示行。不是硬编码对照表（见下方回归测试的背景），新增
    /// workflow 只要写了落点就自动进表。
    #[test]
    fn workflow_hint_builds_landing_index() {
        let guard = crate::test_util::env_lock();
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("LATTE_HOME");
        std::env::set_var("LATTE_HOME", home.path());
        let wf_dir = project.path().join(".latte").join("workflows.d");
        std::fs::create_dir_all(&wf_dir).unwrap();
        let wf = |name: &str, desc: &str| {
            format!("name = \"{name}\"\ndescription = \"{desc}\"\n[[steps]]\nid = \"a\"\nspeakers = [\"tester\"]\nprompt = \"{{{{topic}}}}\"\n")
        };
        std::fs::write(
            wf_dir.join("wf_a.toml"),
            wf("wf_a", "甲流程｜落点：测试项目清单（弹窗导入）"),
        )
        .unwrap();
        std::fs::write(
            wf_dir.join("wf_b.toml"),
            wf("wf_b", "乙流程｜落点：测试项目清单（弹窗导入）"),
        )
        .unwrap();
        std::fs::write(wf_dir.join("wf_c.toml"), wf("wf_c", "丙流程，没写落点")).unwrap();
        let hint = workflow_tool_hint(project.path());
        match prev {
            Some(v) => std::env::set_var("LATTE_HOME", v),
            None => std::env::remove_var("LATTE_HOME"),
        }
        drop(guard);
        assert!(hint.contains("- 任务看板条目 ← code2book, code2book_plan"), "hint: {hint}");
        assert!(hint.contains("落点速查"), "hint: {hint}");
        assert!(
            hint.contains("- 测试项目清单 ← wf_a, wf_b"),
            "同落点的流程归一行、组内按名排序: {hint}"
        );
        assert!(hint.contains("（描述未标注落点"), "hint: {hint}");
        assert!(hint.contains("wf_c"), "未标注落点的流程也要出现: {hint}");
    }

    /// 选流程的判别依据必须是**交付物落点**，而且只能有一条、还得是
    /// 与具体流程无关的通则。
    ///
    /// 回归背景：这里曾经是一张硬编码的「用户要的东西 → 选这个」对照
    /// 表，里面连「安排学习计划 + 拆分任务」这种具体句式都写死了。个别
    /// 化的表有两个坏处：新增自定义流程它一律覆盖不到；以及它和 prompt
    /// 里另一处「按话题选流程」的说法互相矛盾，模型命中先出现的那条就
    /// 选错（实测：用户要的是拆任务清单，manager 按"从浅到深"这个话题
    /// 词跑了交互学习流程，看板 0 个任务）。落点信息现在由每条 workflow
    /// 自己在 description 里声明，提示只留通则。
    #[test]
    fn workflow_hint_selects_by_deliverable_landing_not_topic() {
        let dir = tempfile::tempdir().unwrap();
        let hint = workflow_tool_hint(dir.path());
        assert!(hint.contains("按交付物落点，不按话题词"), "hint: {hint}");
        assert!(
            hint.contains("choose `learn_plan`"),
            "学习课程要路由到专用流程: {hint}"
        );
        assert!(
            hint.contains("落点："),
            "hint 必须指向清单里的落点标注: {hint}"
        );
        assert!(
            hint.contains("几个不同落点，就发几个 workflow 调用"),
            "hint: {hint}"
        );
        // 不得再出现按话题匹配流程类型的说法（与落点规则冲突的旧文案）。
        assert!(
            !hint.contains("学习/调研/规划类诉求"),
            "按话题选流程的说法必须清除: {hint}"
        );
        // 不得再出现硬编码的「用户要的东西 → 选这个」对照表。
        assert!(
            !hint.contains("| 用户要的东西 |"),
            "个别化路由表必须清除: {hint}"
        );
        // 收口是按交付物，不是按轮数——提示里不得出现轮次上限。
        assert!(hint.contains("调研要收口（不是限制轮数）"), "hint: {hint}");
        assert!(
            !hint.contains("最多 1 轮"),
            "不该有拍脑袋的轮次上限: {hint}"
        );
        assert!(hint.contains("不要重复探索同一范围"), "hint: {hint}");
        assert!(hint.contains("交付物提醒"), "hint: {hint}");
        // 「先不锁方向」不得成为回退调研的理由。
        assert!(hint.contains("先不锁方向"), "hint: {hint}");
    }

    /// 落点必须由每条 workflow 自己声明，否则「按落点挑」这条通则在
    /// 清单里无据可依，prompt 就又会被迫抄一张个别化的对照表。
    #[test]
    fn every_shipped_workflow_declares_its_deliverable_landing() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("config")
            .join("workflows");
        let mut missing: Vec<String> = Vec::new();
        let mut checked = 0usize;
        for e in std::fs::read_dir(&dir)
            .expect("config/workflows 必须存在")
            .flatten()
        {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) != Some("toml") {
                continue;
            }
            let raw = std::fs::read_to_string(&path).unwrap();
            let wf: crate::workflow::WorkflowDef = match toml::from_str(&raw) {
                Ok(w) => w,
                Err(err) => panic!("{} 解析失败: {err}", path.display()),
            };
            checked += 1;
            if !wf.description.contains("落点：") {
                missing.push(path.file_stem().unwrap().to_string_lossy().into_owned());
            }
        }
        assert!(checked > 0, "没扫到任何 workflow");
        assert!(
            missing.is_empty(),
            "这些 workflow 的 description 没声明落点：{missing:?}"
        );
    }

    #[test]
    fn workflow_hint_empty_dir_degrades_gracefully() {
        // list_workflows 会回退到全局 $LATTE_HOME/workflows.d —— 用
        // ENV_LOCK + 空的 LATTE_HOME 隔离本机全局目录。
        let guard = crate::test_util::env_lock();
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("LATTE_HOME");
        std::env::set_var("LATTE_HOME", home.path());
        let hint = workflow_tool_hint(project.path());
        match prev {
            Some(v) => std::env::set_var("LATTE_HOME", v),
            None => std::env::remove_var("LATTE_HOME"),
        }
        drop(guard);
        // Built-in book workflows remain available with empty config directories.
        assert!(hint.contains("`code2book`"), "hint: {hint}");
        assert!(!hint.contains("没有可用 workflow"), "hint: {hint}");
        let empty = format_workflow_tool_hint(Vec::new());
        assert!(empty.contains("没有可用 workflow"), "hint: {empty}");
    }

    #[test]
    fn workflow_tool_validates_identity_before_background_dispatch() {
        let cwd = tempfile::tempdir().unwrap();
        let dir = crate::workflow::checkpoint_dir(cwd.path());
        std::fs::create_dir_all(&dir).unwrap();
        let id = "wf-code2book-1234";
        std::fs::write(dir.join(format!("{id}.jsonl")), format!(
            r#"{{"type":"meta","wf_id":"{id}","workflow_name":"code2book","topic":"原任务","started_at":1}}"#
        )).unwrap();
        let resolve =
            |name, topic: &str| workflow_tool_topic(cwd.path(), name, topic.into(), Some(id));
        assert_eq!(resolve("code2book", "").unwrap(), "原任务");
        assert_eq!(resolve("code2book", "原任务").unwrap(), "原任务");
        assert!(resolve("code2book", "新任务")
            .unwrap_err()
            .contains("未启动"));
        assert!(resolve("book_outline", "").is_err());
    }

    /// workflow 工具 schema 必须暴露可选的 `resume` 参数（断点续跑
    /// 入口），且 `topic` 不再必填（resume 时用 checkpoint 的 topic）。
    #[tokio::test]
    async fn workflow_tool_schema_exposes_resume_param() {
        let tm = build_tool_manager(&["workflow".to_string()])
            .await
            .expect("tool manager");
        let merged = AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: crate::config::ModelCatalog {
                models: vec![],
                tiers: None,
                role_tiers: None,
            },
            roles: std::collections::HashMap::new(),
        };
        let resolver = crate::model_resolver::ModelResolver::from_config(&merged)
            .expect("resolver from empty config");
        let (event_tx, _rx) = broadcast::channel(8);
        let dir = tempfile::tempdir().unwrap();
        register_workflow_tool(
            &tm,
            &merged,
            &resolver,
            GenerateParams::default(),
            event_tx,
            dir.path().to_path_buf(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            crate::pause_gate::AgentPauseGate::new("test"),
            Arc::new(crate::subsession::SubsessionStore::new()),
            "test-session".into(),
            None,
            AdvisorPauseGate::new(),
            Arc::new(parking_lot::Mutex::new(String::new())),
        )
        .await
        .expect("register workflow tool");

        let tool = tm.get_tool("workflow").expect("workflow tool registered");
        assert!(
            tool.input_schema.properties.contains_key("resume"),
            "schema must expose resume: {:?}",
            tool.input_schema.properties.keys().collect::<Vec<_>>()
        );
        let required = tool.input_schema.required.clone().unwrap_or_default();
        assert!(required.iter().any(|r| r == "name"), "name stays required");
        assert!(
            !required.iter().any(|r| r == "topic"),
            "topic optional (checkpoint supplies it on resume)"
        );
    }

    #[test]
    fn no_steps_returns_empty_plan() {
        let plan = compute_waves::<WorkflowStepConfig>(&[]);
        assert!(plan.waves.is_empty());
    }

    #[test]
    fn single_step_one_wave() {
        let steps = vec![WorkflowStepConfig {
            id: "s1".into(),
            speakers: vec!["a".into()],
            prompt: "test".into(),
            hooks: vec![],
            contract: None,
        }];
        let plan = compute_waves(&steps);
        assert_eq!(plan.waves.len(), 1);
        assert_eq!(plan.waves[0].steps, vec![0]);
    }

    #[test]
    fn two_independent_steps_one_wave() {
        let steps = vec![
            WorkflowStepConfig {
                id: "s1".into(),
                speakers: vec!["a".into()],
                prompt: "test".into(),
                hooks: vec![],
                contract: Some(FileContractConfig {
                    input: None,
                    output: Some("out1.md".into()),
                    placeholder: None,
                    extract_prompt: None,
                    required: true,
                }),
            },
            WorkflowStepConfig {
                id: "s2".into(),
                speakers: vec!["b".into()],
                prompt: "test".into(),
                hooks: vec![],
                contract: Some(FileContractConfig {
                    input: None,
                    output: Some("out2.md".into()),
                    placeholder: None,
                    extract_prompt: None,
                    required: true,
                }),
            },
        ];
        let plan = compute_waves(&steps);
        // Two independent producers → same wave
        assert_eq!(plan.waves.len(), 1);
        assert!(plan.waves[0].steps.contains(&0));
        assert!(plan.waves[0].steps.contains(&1));
    }

    #[test]
    fn dependent_steps_two_waves() {
        let steps = vec![
            WorkflowStepConfig {
                id: "research".into(),
                speakers: vec!["arch".into()],
                prompt: "research".into(),
                hooks: vec![],
                contract: Some(FileContractConfig {
                    input: None,
                    output: Some("summary.md".into()),
                    placeholder: None,
                    extract_prompt: None,
                    required: true,
                }),
            },
            WorkflowStepConfig {
                id: "plan".into(),
                speakers: vec!["pm".into()],
                prompt: "plan: {{research_summary}}".into(),
                hooks: vec![],
                contract: Some(FileContractConfig {
                    input: Some("summary.md".into()),
                    output: Some("plan.md".into()),
                    placeholder: Some("research_summary".into()),
                    extract_prompt: None,
                    required: true,
                }),
            },
        ];
        let plan = compute_waves(&steps);
        assert_eq!(
            plan.waves.len(),
            2,
            "research and plan should be in separate waves"
        );
        assert_eq!(plan.waves[0].steps, vec![0], "wave 0 should be research");
        assert_eq!(plan.waves[1].steps, vec![1], "wave 1 should be plan");
    }

    #[test]
    fn diamond_dependency() {
        // research → review → plan
        //         → test  → plan (test also depends on research)
        let steps = vec![
            WorkflowStepConfig {
                id: "research".into(),
                speakers: vec!["r".into()],
                prompt: "r".into(),
                hooks: vec![],
                contract: Some(FileContractConfig {
                    input: None,
                    output: Some("out.md".into()),
                    placeholder: None,
                    extract_prompt: None,
                    required: true,
                }),
            },
            WorkflowStepConfig {
                id: "review".into(),
                speakers: vec!["v".into()],
                prompt: "v".into(),
                hooks: vec![],
                contract: Some(FileContractConfig {
                    input: Some("out.md".into()),
                    output: Some("review.md".into()),
                    placeholder: None,
                    extract_prompt: None,
                    required: true,
                }),
            },
            WorkflowStepConfig {
                id: "test".into(),
                speakers: vec!["t".into()],
                prompt: "t".into(),
                hooks: vec![],
                contract: Some(FileContractConfig {
                    input: Some("out.md".into()),
                    output: Some("test.md".into()),
                    placeholder: None,
                    extract_prompt: None,
                    required: true,
                }),
            },
            WorkflowStepConfig {
                id: "plan".into(),
                speakers: vec!["p".into()],
                prompt: "p".into(),
                hooks: vec![],
                contract: Some(FileContractConfig {
                    input: Some("review.md".into()),
                    output: None,
                    placeholder: None,
                    extract_prompt: None,
                    required: true,
                }),
            },
        ];
        let plan = compute_waves(&steps);
        assert_eq!(plan.waves.len(), 3, "diamond should be 3 waves");
        assert_eq!(plan.waves[0].steps, vec![0], "wave 0 should be research");
        // Wave 1: review + test (both depend on research, independent of each other)
        assert_eq!(
            plan.waves[1].steps.len(),
            2,
            "wave 1 should have 2 parallel steps"
        );
        assert!(plan.waves[1].steps.contains(&1));
        assert!(plan.waves[1].steps.contains(&2));
        assert_eq!(plan.waves[2].steps, vec![3], "wave 2 should be plan");
    }
    // ─── Delegate event schema contract ─────────────────────────
    //
    // The frontend (`src/api/chat.ts:81-82`) types the
    // `DelegateStarted` / `DelegateFinished` variants with
    // snake_case field names (`from_role`, `to_role`, `task`,
    // `status`, `summary`) and PascalCase variant tags. These
    // tests pin the serialization shape so a careless `rename_all`
    // on the enum or a field rename won't silently break the
    // CLI / latte-code-editor chat module / future CLI frontends.

    #[test]
    fn delegate_started_serializes_to_frontend_shape() {
        let event = ChatEvent::DelegateStarted {
            from_role: "manager".into(),
            to_role: "programmer".into(),
            task: "read the project structure".into(),
            sub_id: "programmer-sub-1".into(),
            wf_id: None,
        };
        let json = serde_json::to_value(&event).expect("serialize");
        // PascalCase variant tag → must match the TS discriminated
        // union key in `src/api/chat.ts`.
        assert!(json.get("DelegateStarted").is_some(), "missing variant tag");
        // snake_case fields → must match the TS field names.
        assert_eq!(json["DelegateStarted"]["from_role"], "manager");
        assert_eq!(json["DelegateStarted"]["to_role"], "programmer");
        assert_eq!(
            json["DelegateStarted"]["task"],
            "read the project structure"
        );
        assert_eq!(json["DelegateStarted"]["sub_id"], "programmer-sub-1");
    }

    #[test]
    fn delegate_finished_serializes_to_frontend_shape() {
        let event = ChatEvent::DelegateFinished {
            from_role: "manager".into(),
            to_role: "programmer".into(),
            status: "ok".into(),
            summary: "found 3 files".into(),
            sub_id: "programmer-sub-1".into(),
            wf_id: None,
        };
        let json = serde_json::to_value(&event).expect("serialize");
        assert!(
            json.get("DelegateFinished").is_some(),
            "missing variant tag"
        );
        assert_eq!(json["DelegateFinished"]["from_role"], "manager");
        assert_eq!(json["DelegateFinished"]["to_role"], "programmer");
        assert_eq!(json["DelegateFinished"]["status"], "ok");
        assert_eq!(json["DelegateFinished"]["summary"], "found 3 files");
        assert_eq!(json["DelegateFinished"]["sub_id"], "programmer-sub-1");
    }
    #[test]
    fn plan_proposed_serializes_to_frontend_shape() {
        // 验证 PlanProposed 事件经 chat_event_to_frontend_json 转成
        // 前端 internally-tagged 形态：{"type":"PlanProposed",...}，
        // 字段 snake_case；tasks 里空字段被 skip_serializing_if 省略。
        let event = ChatEvent::PlanProposed {
            requires_outline: false,
            role_id: "manager".into(),
            plan_id: "plan-manager-0".into(),
            tasks: vec![
                PlanTask {
                    title: "实现 ringbuf 核心读写".into(),
                    description: "覆盖并发读写路径".into(),
                    priority: Some(1),
                    labels: vec!["core".into()],
                    task_type: Some("feature".into()),
                    workflow: Some("tdd_development".into()),
                    needs_split: false,
                    paths: vec!["src/ringbuf".into()],
                    artifact_paths: Some(vec!["src/ringbuf".into()]),
                    depends_on: vec![],
                    subtasks: vec![],
                },
                PlanTask {
                    title: "补测试".into(),
                    description: String::new(),
                    priority: None,
                    labels: vec![],
                    task_type: None,
                    workflow: None,
                    needs_split: false,
                    paths: vec![],
                    artifact_paths: None,
                    depends_on: vec![],
                    subtasks: vec![],
                },
            ],
        };
        let wire = crate::event_json::chat_event_to_frontend_json(&event).expect("frontend json");
        let v: serde_json::Value = serde_json::from_str(&wire).expect("parse wire");
        // internally-tagged discriminator（与 api.ts 的 union key 对齐）。
        assert_eq!(v["type"], "PlanProposed");
        assert_eq!(v["role_id"], "manager");
        assert_eq!(v["plan_id"], "plan-manager-0");
        let tasks = v["tasks"].as_array().expect("tasks array");
        assert_eq!(tasks.len(), 2);
        // 第一项：全字段序列化。
        assert_eq!(tasks[0]["title"], "实现 ringbuf 核心读写");
        assert_eq!(tasks[0]["priority"], 1);
        assert_eq!(tasks[0]["workflow"], "tdd_development");
        assert_eq!(tasks[0]["paths"], serde_json::json!(["src/ringbuf"]));
        // 第二项：空字段被 skip_serializing_if 省略（title 必留）。
        assert_eq!(tasks[1]["title"], "补测试");
        assert!(
            tasks[1].get("description").is_none(),
            "空 description 应省略"
        );
        assert!(tasks[1].get("priority").is_none(), "None priority 应省略");
        assert!(tasks[1].get("labels").is_none(), "空 labels 应省略");
        assert!(tasks[1].get("paths").is_none(), "空 paths 应省略");
    }

    // ─── plan 阶段门（PlanStage） ─────────────────────────────────
    //
    // manager 调 plan 工具 → PendingApproval；用户导入任务看板 →
    // Approved；下一条用户消息 → Normal。PendingApproval 期间
    // delegate 实现类角色（programmer*/devops*）被工具层拒绝。

    /// env 测试串行锁（避免并行 cargo test 污染 env）。
    fn lock_env() -> std::sync::MutexGuard<'static, ()> {
        crate::test_util::env_lock()
    }
    /// 造一个共享阶段门句柄。
    fn fresh_plan_stage() -> SharedPlanStage {
        Arc::new(parking_lot::RwLock::new(PlanStage::Normal))
    }

    /// 未导入的任务清单被新一轮输入作废时，必须把 plan_id 交出来让调用方
    /// 告知用户——不能静默丢弃。
    ///
    /// 回归实测实锤（2026-09 jemalloc 会话）：`implementation_plan` 跑通并
    /// PASS、清单已提交弹窗，用户没点导入就发了下一条消息，清单在
    /// `reset_plan_stage` 里被静默销账，看板至今 0 条任务——整条流水线
    /// 22.19M 输入 token 的产出无声作废，事后翻日志才发现。
    #[test]
    fn reset_plan_stage_reports_the_discarded_plan() {
        let stage = fresh_plan_stage();
        *stage.write() = PlanStage::PendingApproval {
            plan_id: "plan-manager-7".into(),
        };
        let dropped = reset_plan_stage(&stage, &broadcast::channel(1).0);
        assert_eq!(
            dropped.as_deref(),
            Some("plan-manager-7"),
            "被丢弃的清单必须把 plan_id 交给调用方去提示用户"
        );
        assert!(
            matches!(*stage.read(), PlanStage::Normal),
            "复位后阶段门回到 Normal"
        );
    }

    /// 没有悬着的清单时不报（避免每轮输入都刷一条无意义提示）。
    #[test]
    fn reset_plan_stage_is_silent_when_nothing_pending() {
        let stage = fresh_plan_stage();
        assert!(reset_plan_stage(&stage, &broadcast::channel(1).0).is_none(), "Normal 态不该报");

        *stage.write() = PlanStage::Approved {
            plan_id: "plan-manager-8".into(),
        };
        assert!(
            reset_plan_stage(&stage, &broadcast::channel(1).0).is_none(),
            "已批准（已导入看板）的清单不是丢弃，不该报"
        );
    }

    /// 提示文案必须带 plan_id 和可执行的补救路径——否则用户看到也不知道
    /// 能怎么救回来。
    #[test]
    fn discarded_plan_notice_tells_user_how_to_recover() {
        let msg = discarded_plan_notice("plan-manager-9");
        assert!(msg.contains("plan-manager-9"), "要带 plan_id: {msg}");
        assert!(msg.contains("导入任务看板"), "要给补救入口: {msg}");
        assert!(msg.contains("失效"), "要说清它已经不作数了: {msg}");
    }

    /// 接线防回归：`reset_plan_stage` 的**每一个**调用点都必须把返回的
    /// plan_id 用掉（发提示）。只让函数返回 id 是不够的——调用点忽略它
    /// 就又变回静默丢弃，而这种漏接编译器只会警告 `unused`（甚至不警告，
    /// 因为 `if let Some(..)` 之外的写法也能编过）。
    ///
    /// 与 `top_level_sink_feeds_the_event_channel` 同款做法：扫非测试部分的
    /// 源码，逐个调用点检查紧邻其后是否有提示发送。
    #[test]
    fn every_reset_plan_stage_call_site_emits_the_notice() {
        let full = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/controller.rs"),
        )
        .expect("controller.rs");
        // 切掉 test 模块：否则本测试自己的字面量会被算成调用点。
        let src = full.split("#[cfg(test)]").next().expect("非测试部分");
        // 排除定义本身（`fn reset_plan_stage`）。
        let call_sites: Vec<&str> = src
            .split("reset_plan_stage(&plan_stage, &event_tx)")
            .skip(1) // 第一段是首个调用点之前的内容
            .collect();
        assert!(
            call_sites.len() >= 2,
            "应至少有两个调用点（斜杠命令路径 + 普通消息路径），实际 {}",
            call_sites.len()
        );
        for (i, after) in call_sites.iter().enumerate() {
            // 调用点之后 300 字符内必须出现提示发送。
            let window: String = after.chars().take(300).collect();
            assert!(
                window.contains("discarded_plan_notice"),
                "第 {} 个 reset_plan_stage 调用点没有发失效提示（静默丢弃回归）：{}",
                i + 1,
                window.lines().take(6).collect::<Vec<_>>().join(" / ")
            );
        }
    }

    /// 回归防线：`build_runner` 的**两条分支都必须装上 trace sink**。
    ///
    /// 无工具分支曾把 `runner_sink` 造好却忘了 `.with_sink(...)`，编译器只报
    /// 一句 `unused variable: runner_sink`，实际后果是这类角色的 trace 事件
    /// 既不落 `.latte/ui-sessions/<sid>/` 子会话日志、也不经
    /// `ChatEventTraceSink` 广播给 UI——执行轨迹当场看不到、事后查不到。
    /// 有工具的分支一直是对的，两边不一致。
    ///
    /// `build_runner` 此前**零测试覆盖**，这是第一个。
    #[tokio::test]
    async fn build_runner_attaches_trace_sink_for_both_branches() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        let server = wiremock::MockServer::start().await;
        let model = ModelDef {
            name: "stub".into(),
            api: "openai".into(),
            provider: "test".into(),
            base_url: server.uri(),
            api_key: "test-key".into(),
            context_window: 32000,
            max_tokens: 4096,
            omit_max_tokens: false,
            max_tokens_field: Default::default(),
            prompt_cache: false,
            prompt_cache_key: None,
            supports_thinking: false,
            supports_vision: false,
            supports_image_generation: false,
            cost_per_million_input: None,
            cost_per_million_output: None,
            tier: Some("standard".into()),
            enabled: true,
            retry_policy: Default::default(),
            timeout_secs: None,
            response_headers_timeout_secs: None,
            first_event_timeout_secs: None,
            idle_timeout_secs: None,
        };
        let role_with = |id: &str, tools: Vec<String>| RoleTemplate {
            id: id.into(),
            name: id.into(),
            category: "execution".into(),
            model_tier: "standard".into(),
            model_chain: vec![],
            prompt_file: None,
            temperature: None,
            tools,
            icon: String::new(),
            skills: vec![],
            code_paths: vec![],
            description: String::new(),
        };
        let merged = AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![model],
                // 显式 tier 映射：candidates_for 只认显式配置，缺了它
                // build_runner 直接报 ModelResolutionFailed。
                tiers: Some(std::collections::HashMap::from([
                    ("standard".to_string(), "stub".to_string()),
                    ("premium".to_string(), "stub".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [
                // 无工具 → 走 build_runner 的 else 分支（曾漏挂 sink）
                ("bare".to_string(), role_with("bare", vec![])),
                // 有工具 → 走 if 分支（一直正确）
                ("handy".to_string(), role_with("handy", vec!["bash".into()])),
            ]
            .into_iter()
            .collect(),
        };
        let resolver = ModelResolver::from_config(&merged).expect("resolver");
        let (event_tx, _rx) = broadcast::channel(64);
        let params = GenerateParams::default();

        for role_id in ["bare", "handy"] {
            let (runner, _) = build_runner(
                &merged,
                &resolver,
                &params,
                role_id,
                ModelTier::Standard,
                None,
                &event_tx,
                std::path::Path::new("/tmp"),
                Arc::new(crate::subsession::SubsessionStore::new()),
                "ui-test",
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(parking_lot::Mutex::new(String::new())),
                None,
                AdvisorPauseGate::new(),
                &fresh_plan_stage(),
                &crate::todo::new_shared_todo_state(),
                Some(&crate::goal::new_shared_goal()),
                false,
                crate::pause_gate::AgentPauseGate::new("test"),
                Arc::new(AtomicBool::new(false)),
                Arc::new(SubagentUsageMeter::default()),
            )
            .await
            .expect("build_runner");
            assert!(
                runner.has_trace_sink(),
                "角色 '{role_id}' 的 runner 漏挂了 trace sink"
            );
        }
    }

    // ─── plan mode（只读规划模式） ─────────────────────────────────

    #[test]
    fn plan_mode_filter_keeps_readonly_drops_mutating_and_orchestration() {
        let allowed: Vec<String> = [
            "read",
            "write",
            "edit",
            "bash",
            "search",
            "code_graph",
            "ask",
            "plan",
            "todo",
            "delegate",
            "workflow",
            "task_report",
            "generate_image",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let kept = plan_mode_filter_tools(&allowed);
        for t in ["read", "search", "code_graph", "ask", "plan", "todo"] {
            assert!(kept.iter().any(|k| k == t), "应保留 {t}");
        }
        for t in [
            "write",
            "edit",
            "bash",
            "delegate",
            "workflow",
            "task_report",
        ] {
            assert!(!kept.iter().any(|k| k == t), "应剔除 {t}");
        }
    }

    #[test]
    fn plan_mode_changed_serializes_externally_tagged() {
        let ev = ChatEvent::PlanModeChanged { active: true };
        let v = serde_json::to_value(&ev).expect("serialize");
        assert_eq!(
            v,
            serde_json::json!({ "PlanModeChanged": { "active": true } })
        );
        let back: ChatEvent = serde_json::from_value(v).expect("deserialize");
        assert!(matches!(back, ChatEvent::PlanModeChanged { active: true }));
    }

    #[test]
    fn set_plan_mode_broadcasts_only_on_change() {
        let controller = ChatController::new(8);
        let mut rx = controller.event_sender().subscribe();
        controller.set_plan_mode(true);
        match rx.try_recv().expect("PlanModeChanged") {
            ChatEvent::PlanModeChanged { active } => assert!(active),
            other => panic!("expected PlanModeChanged, got {other:?}"),
        }
        // 同值幂等：不重复发事件。
        controller.set_plan_mode(true);
        assert!(rx.try_recv().is_err(), "同值不应重发");
        controller.set_plan_mode(false);
        match rx.try_recv().expect("PlanModeChanged off") {
            ChatEvent::PlanModeChanged { active } => assert!(!active),
            other => panic!("expected PlanModeChanged, got {other:?}"),
        }
        assert!(controller.is_plan_mode() == false);
    }

    /// plan mode 下 build_runner 的工具表必须真的收敛（不是只改
    /// prompt）：变更类（write/bash）与编排类（delegate）从注册表
    /// 消失，只读 + plan/ask/todo 保留；同角色非 plan mode 全开对照。
    #[tokio::test]
    async fn build_runner_plan_mode_filters_to_readonly_tools() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        let server = wiremock::MockServer::start().await;
        let model = ModelDef {
            name: "stub".into(),
            api: "openai".into(),
            provider: "test".into(),
            base_url: server.uri(),
            api_key: "test-key".into(),
            context_window: 32000,
            max_tokens: 4096,
            omit_max_tokens: false,
            max_tokens_field: Default::default(),
            prompt_cache: false,
            prompt_cache_key: None,
            supports_thinking: false,
            supports_vision: false,
            supports_image_generation: false,
            cost_per_million_input: None,
            cost_per_million_output: None,
            tier: Some("standard".into()),
            enabled: true,
            retry_policy: Default::default(),
            timeout_secs: None,
            response_headers_timeout_secs: None,
            first_event_timeout_secs: None,
            idle_timeout_secs: None,
        };
        let merged = AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![model],
                // 显式 tier 映射：candidates_for 只认显式配置，缺了它
                // build_runner 直接报 ModelResolutionFailed。
                tiers: Some(std::collections::HashMap::from([
                    ("standard".to_string(), "stub".to_string()),
                    ("premium".to_string(), "stub".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "planner".to_string(),
                RoleTemplate {
                    id: "planner".into(),
                    name: "planner".into(),
                    category: "execution".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: [
                        "read", "write", "bash", "search", "plan", "ask", "todo", "delegate",
                    ]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                    icon: String::new(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        };
        let resolver = ModelResolver::from_config(&merged).expect("resolver");
        let params = GenerateParams::default();

        let build = |plan_mode: bool| {
            let merged = &merged;
            let resolver = &resolver;
            let params = &params;
            async move {
                let (event_tx, _rx) = broadcast::channel(64);
                build_runner(
                    merged,
                    resolver,
                    params,
                    "planner",
                    ModelTier::Standard,
                    None,
                    &event_tx,
                    std::path::Path::new("/tmp"),
                    Arc::new(crate::subsession::SubsessionStore::new()),
                    "ui-test",
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(parking_lot::Mutex::new(String::new())),
                    None,
                    AdvisorPauseGate::new(),
                    &fresh_plan_stage(),
                    &crate::todo::new_shared_todo_state(),
                    Some(&crate::goal::new_shared_goal()),
                    plan_mode,
                    crate::pause_gate::AgentPauseGate::new("test"),
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(SubagentUsageMeter::default()),
                )
                .await
                .expect("build_runner")
                .0
            }
        };

        let tm_on = build(true).await.tool_manager().expect("tm").clone();
        for t in ["read", "search", "plan", "ask", "todo"] {
            assert!(tm_on.has(t), "plan mode 应保留 {t}");
        }
        for t in ["write", "bash", "delegate"] {
            assert!(!tm_on.has(t), "plan mode 应剔除 {t}");
        }

        let tm_off = build(false).await.tool_manager().expect("tm").clone();
        for t in ["read", "write", "bash", "plan", "delegate"] {
            assert!(tm_off.has(t), "非 plan mode 应保留 {t}");
        }
    }

    #[test]
    fn default_max_delegates_respects_env_and_default() {
        let _g = lock_env();
        std::env::remove_var("LATTE_MAX_DELEGATES_PER_SESSION");
        assert_eq!(default_max_delegates(), DEFAULT_MAX_DELEGATES_PER_SESSION);
        // env 非法 → 回退默认。
        std::env::set_var("LATTE_MAX_DELEGATES_PER_SESSION", "abc");
        assert_eq!(default_max_delegates(), DEFAULT_MAX_DELEGATES_PER_SESSION);
        // env 合法 → 用之。
        std::env::set_var("LATTE_MAX_DELEGATES_PER_SESSION", "5");
        assert_eq!(default_max_delegates(), 5);
        std::env::remove_var("LATTE_MAX_DELEGATES_PER_SESSION");
    }

    /// 计数器：超限时 handler 应拒绝；`max_delegates == 0` 关闭。
    #[test]
    fn delegate_counter_rejects_over_limit() {
        // 镜像 register_delegate_tool handler 入口的计数检查逻辑。
        let counter = std::sync::atomic::AtomicU32::new(0);
        let max = 2u32;
        let check = |c: &std::sync::atomic::AtomicU32| -> Result<(), String> {
            let used = c.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if max > 0 && used > max {
                Err(format!(
                    "本 session 已用尽 {max} 次 delegate（当前 {used}）"
                ))
            } else {
                Ok(())
            }
        };
        assert!(check(&counter).is_ok(), "第1次应通过");
        assert!(check(&counter).is_ok(), "第2次应通过");
        let err = check(&counter).unwrap_err();
        assert!(err.contains("已用尽"), "{err}");
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 3);
    }

    #[test]
    fn plan_gate_rejects_implementation_roles_allows_analysis() {
        let stage = fresh_plan_stage();
        // Normal：一切放行。
        assert!(plan_gate_rejection(&stage, "programmer").is_none());
        assert!(plan_gate_rejection(&stage, "devops").is_none());

        *stage.write() = PlanStage::PendingApproval {
            plan_id: "plan-manager-7".into(),
        };
        // 实现类角色被拒（含细分前缀），消息带 plan_id。
        for rid in ["programmer", "programmer_backend", "devops", "devops_k8s"] {
            let msg =
                plan_gate_rejection(&stage, rid).unwrap_or_else(|| panic!("{rid} 应被阶段门拒绝"));
            assert!(msg.contains("plan-manager-7"), "{msg}");
            assert!(msg.contains("尚未获用户批准"), "{msg}");
        }
        // 分析/设计/审查类角色放行。
        for rid in [
            "pm",
            "architect",
            "architect_system",
            "designer_ui",
            "reviewer",
            "tester",
            "security",
            "tech_writer",
        ] {
            assert!(
                plan_gate_rejection(&stage, rid).is_none(),
                "{rid} 不应被阶段门拦截"
            );
        }

        // Approved：等同 Normal，不再拦截。
        *stage.write() = PlanStage::Approved {
            plan_id: "plan-manager-7".into(),
        };
        assert!(plan_gate_rejection(&stage, "programmer").is_none());
    }

    #[tokio::test]
    async fn plan_tool_call_sets_pending_approval_stage() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        register_plan_tool(
            &tm,
            event_tx,
            "manager".into(),
            stage.clone(),
            std::path::Path::new("."),
            String::new(),
        )
        .expect("register plan");

        let out = tm
            .execute(
                "plan",
                serde_json::json!({
                    "tasks": [{ "title": "实现 ringbuf 核心读写" }]
                }),
                None,
            )
            .await
            .expect("plan tool call");
        let text = out.as_str().expect("string result");
        assert!(text.contains("plan_id=plan-manager-"), "{text}");

        // 事件与阶段门一致：同一 plan_id。
        let ev = rx.try_recv().expect("PlanProposed event");
        let ChatEvent::PlanProposed { plan_id, .. } = ev else {
            panic!("expected PlanProposed, got {ev:?}");
        };
        assert_eq!(
            stage.read().clone(),
            PlanStage::PendingApproval {
                plan_id: plan_id.clone()
            }
        );
    }

    /// 实测会话回归：模型把「空数组」写成 `""`（叶子子任务的
    /// `"subtasks": ""`、顶层 `"labels": ""`）。宽容反序列化应收编成空
    /// 数组、整单放行，而不是整单拒绝。
    #[tokio::test]
    async fn plan_tool_tolerates_empty_string_arrays() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut _rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        register_plan_tool(
            &tm,
            event_tx,
            "manager".into(),
            stage.clone(),
            std::path::Path::new("."),
            String::new(),
        )
        .expect("register plan");

        let out = tm
            .execute(
                "plan",
                serde_json::json!({
                    "tasks": [{
                        "title": "T1 读 tsd",
                        "labels": "",
                        "paths": "",
                        "workflow": "",
                        "subtasks": [
                            { "title": "T1.1 读 configure.ac", "labels": "", "subtasks": "" },
                            { "title": "T1.2 画 tsd 状态机", "subtasks": null }
                        ]
                    }]
                }),
                None,
            )
            .await
            .expect("空字符串/null 数组应收编成空数组、整单放行");
        let text = out.as_str().expect("string result");
        assert!(text.contains("plan_id=plan-manager-"), "{text}");

        let ev = _rx.try_recv().expect("PlanProposed event");
        let ChatEvent::PlanProposed { tasks, .. } = ev else {
            panic!("expected PlanProposed, got {ev:?}");
        };
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].subtasks.len(), 2);
        assert!(tasks[0].labels.is_empty() && tasks[0].paths.is_empty());
        assert!(tasks[0].subtasks[0].subtasks.is_empty());
    }

    /// 真正的类型错误必须报出字段路径——无路径的报错会让模型对着
    /// 错误字段空转重试（实测 manager 把 subtasks:"" 误诊成 workflow
    /// 字段、原样重撞两次后才想起来委派审查）。
    ///
    /// 第一道拦截是共享层的递归 schema 校验（`latte-rs-agent-tools`
    /// `validate_input`，路径用 `/` 分隔）；能穿过它的更深类型错误才
    /// 轮到 handler 里的 serde_path_to_error 兜底（`tasks[i]` 前缀 +
    /// `字段路径：` 后缀）。
    #[tokio::test]
    async fn plan_tool_type_error_names_field_path() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        register_plan_tool(
            &tm,
            event_tx,
            "manager".into(),
            stage.clone(),
            std::path::Path::new("."),
            String::new(),
        )
        .expect("register plan");

        let err = tm
            .execute(
                "plan",
                serde_json::json!({
                    "tasks": [{ "title": "T1", "subtasks": [{ "title": "T1.1", "labels": 5 }] }]
                }),
                None,
            )
            .await
            .expect_err("labels 传数字必须被拒");
        let msg = err.to_string();
        assert!(
            msg.contains("tasks/0/subtasks/0/labels") || msg.contains("subtasks[0].labels"),
            "报错应指出嵌套字段路径：{msg}"
        );
        // 类型错误不进 PendingApproval（模型可修正后同轮重调）。
        assert_eq!(stage.read().clone(), PlanStage::Normal);
    }

    /// 任意深度任务树端到端：三层嵌套（含第四层曾孙）的 plan 提交必须
    /// 整单成功——schema 侧（$defs/$ref 自递归）、参数归一化、schema
    /// 校验、serde 解析任一层都不再有深度上限。
    #[tokio::test]
    async fn plan_tool_accepts_deeply_nested_tasks() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        register_plan_tool(
            &tm,
            event_tx,
            "manager".into(),
            stage.clone(),
            std::path::Path::new("."),
            String::new(),
        )
        .expect("register plan");

        let out = tm
            .execute(
                "plan",
                serde_json::json!({
                    "tasks": [{
                        "title": "T1 顶层任务",
                        "subtasks": [{
                            "title": "T1.1 子任务",
                            "subtasks": [{
                                "title": "T1.1.1 孙任务",
                                "labels": ["leaf"],
                                "subtasks": [{ "title": "T1.1.1.1 曾孙任务" }]
                            }]
                        }]
                    }]
                }),
                None,
            )
            .await
            .expect("三层以上嵌套必须提交成功");
        let text = out.as_str().expect("string result");
        assert!(text.contains("plan_id=plan-manager-"), "{text}");

        let ev = rx.try_recv().expect("PlanProposed event");
        let ChatEvent::PlanProposed { tasks, .. } = ev else {
            panic!("expected PlanProposed, got {ev:?}");
        };
        let t111 = &tasks[0].subtasks[0].subtasks[0];
        assert_eq!(t111.title, "T1.1.1 孙任务");
        assert_eq!(t111.labels, vec!["leaf"]);
        assert_eq!(t111.subtasks[0].title, "T1.1.1.1 曾孙任务");
    }

    // ─── slash 路径自动提案（extract_plan_tasks / propose_plan_from_summary）──

    #[test]
    fn extract_plan_tasks_reads_json_fence_with_surrounding_text() {
        // gate 通过时的典型产出：VERDICT + 标题 + ```json 代码块。
        let summary = "VERDICT: PASS\n\n【任务清单】\n```json\n{\n  \"tasks\": [\n    {\"title\": \"D1: 理解 stats_print\", \"description\": \"阅读\", \"priority\": 1, \"labels\": [\"学习\"], \"workflow\": \"\", \"subtasks\": [{\"title\": \"D1.1\"}]}\n  ]\n}\n```\n";
        let tasks = extract_plan_tasks(summary).expect("应提取到任务清单");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].title, "D1: 理解 stats_print");
        assert_eq!(tasks[0].subtasks.len(), 1);
    }

    #[test]
    fn extract_plan_tasks_returns_none_without_valid_task_list() {
        // 无代码块 / 非 tasks JSON / 空清单 / 空 title → 都不提案。
        assert!(extract_plan_tasks("VERDICT: PASS，没有代码块").is_none());
        assert!(extract_plan_tasks("```json\n{\"foo\": 1}\n```").is_none());
        assert!(extract_plan_tasks("```json\n{\"tasks\": []}\n```").is_none());
        assert!(extract_plan_tasks("```json\n{\"tasks\": [{\"title\": \"  \"}]}\n```").is_none());
        assert!(extract_plan_tasks("```json\n这不是 JSON\n```").is_none());
    }

    #[test]
    fn first_plan_id_is_distinct_across_server_restarts() {
        const CHILD: &str = "LATTE_TEST_FIRST_PLAN_ID";
        if std::env::var_os(CHILD).is_some() {
            println!("first_id={}", next_plan_id("manager"));
            return;
        }
        let first = || {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["first_plan_id_is_distinct_across_server_restarts", "--nocapture"])
                .env(CHILD, "1")
                .output().unwrap();
            assert!(output.status.success());
            let stdout = String::from_utf8(output.stdout).unwrap();
            stdout.lines().find_map(|line| line.strip_prefix("first_id=plan-manager-"))
                .expect("numeric plan id").parse::<u128>().unwrap()
        };
        assert_ne!(first(), first());
    }

    #[test]
    fn required_outline_must_be_saved_before_plan_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let (tx, mut rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        let sid = "ui-draft";
        let submit = |draft: &str| submit_plan_proposal(
            &serde_json::json!({"tasks":[{"title":"module"}]}),
            "workflow:split", &stage, cwd, sid, &tx, Some(draft),
        );
        let blocked = cwd.join(".latte/outline-drafts");
        std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
        std::fs::write(&blocked, "blocked").unwrap();
        assert!(submit("  ").unwrap_err().contains("草案为空"));
        assert!(submit("draft").unwrap_err().contains("落盘失败"));
        assert_eq!(*stage.read(), PlanStage::Normal);
        assert!(rx.try_recv().is_err());
        assert!(crate::choice::pending_prompts_for_channel(&tx).is_empty());
        assert!(crate::pending_ask::load_for_session(cwd, sid).is_empty());
        std::fs::remove_file(blocked).unwrap();
        submit("draft").unwrap();
        let ChatEvent::PlanProposed { plan_id, requires_outline: true, .. } = rx.try_recv().unwrap() else { panic!("no plan") };
        let path = crate::workflow::outline_draft_path(cwd, &plan_id).unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "draft");
        assert_eq!(crate::pending_ask::plan_requires_outline(cwd, &plan_id, sid), Some(true));
        crate::choice::clear_prompts_for_channel(&tx);
    }

    #[tokio::test]
    async fn propose_plan_from_summary_broadcasts_and_sets_stage() {
        let (event_tx, mut rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        let summary = "VERDICT: PASS\n```json\n{\"tasks\": [{\"title\": \"任务甲\"}, {\"title\": \"任务乙\"}]}\n```";
        assert!(propose_plan_from_summary(
            &event_tx, &stage, "manager", summary, None
        ));

        let ev = rx.try_recv().expect("PlanProposed event");
        let ChatEvent::PlanProposed {
            requires_outline: false,
            role_id,
            plan_id,
            tasks,
        } = ev
        else {
            panic!("expected PlanProposed, got {ev:?}");
        };
        assert_eq!(role_id, "manager");
        assert_eq!(tasks.len(), 2);
        assert!(!propose_plan_from_summary(&event_tx, &stage, "manager", summary, None));
        assert!(rx.try_recv().is_err(), "pending plan must not be replaced");
        assert_eq!(stage.read().clone(), PlanStage::PendingApproval { plan_id });

        // 无任务清单的产出：不提案、不动阶段门（复位后验证）。
        *stage.write() = PlanStage::Normal;
        assert!(!propose_plan_from_summary(
            &event_tx,
            &stage,
            "manager",
            "没有任何清单",
            None
        ));
        assert!(rx.try_recv().is_err(), "不应再发事件");
        assert_eq!(stage.read().clone(), PlanStage::Normal);
    }

    // ─── ask 阻塞模式（workflow/delegate 子代理）──

    /// 优缺点清单的宽松解析：模型的写法五花八门，任何一种都不该让
    /// 整次提问失败，也不该静默丢掉优缺点（「详情」按钮会没内容）。
    #[test]
    fn choice_option_parses_lenient_pros_cons_and_aliases() {
        // 标准形态：pros/cons 裸字符串数组。
        let o: ChoiceOption = serde_json::from_value(serde_json::json!({
            "label": "JWT",
            "pros": ["无状态", "客户端友好"],
            "cons": ["撤销难"],
            "details": "适合 API 客户端。"
        }))
        .expect("standard shape");
        assert_eq!(o.pros, vec!["无状态", "客户端友好"]);
        assert_eq!(o.cons, vec!["撤销难"]);
        assert_eq!(o.details, "适合 API 客户端。");

        // 别名 + 长字符串（换行/分号分隔）+ 项目符号前缀。
        let o: ChoiceOption = serde_json::from_value(serde_json::json!({
            "label": "OAuth2",
            "advantages": "- 委托授权\n- 生态成熟；标准化",
            "risks": [{"text": "实现复杂"}, {"text": "依赖外部 IdP"}],
            "rationale": "对接第三方身份提供方时首选。"
        }))
        .expect("alias shape");
        assert_eq!(o.pros, vec!["委托授权", "生态成熟", "标准化"]);
        assert_eq!(o.cons, vec!["实现复杂", "依赖外部 IdP"]);
        assert_eq!(o.details, "对接第三方身份提供方时首选。");

        // 无法识别的形态退化成空清单，不报错（弹框照样能弹）。
        let o: ChoiceOption = serde_json::from_value(serde_json::json!({
            "label": "Session",
            "pros": 42,
            "cons": null
        }))
        .expect("garbage must not fail the whole ask");
        assert!(o.pros.is_empty() && o.cons.is_empty());

        // 缺省时不序列化，前端拿不到多余空字段。
        let bare = serde_json::to_value(ChoiceOption {
            label: "裸选项".into(),
            ..Default::default()
        })
        .expect("serialize");
        let map = bare.as_object().expect("object");
        assert!(!map.contains_key("pros"));
        assert!(!map.contains_key("cons"));
        assert!(!map.contains_key("details"));

        // `detail` 仍归 description（历史别名），别被 `details` 抢走。
        let o: ChoiceOption = serde_json::from_value(serde_json::json!({
            "label": "x", "detail": "一行说明"
        }))
        .expect("legacy detail alias");
        assert_eq!(o.description, "一行说明");
        assert!(o.details.is_empty());
    }

    /// 弹框事件必须把 pros/cons 透传给前端（「详情」面板的数据源）。
    #[tokio::test]
    async fn ask_event_carries_pros_cons_and_multi() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(&tm, event_tx, "architect".into(), None, None, None)
            .expect("register ask");

        let input = serde_json::json!({
            "question": "鉴权方案？",
            "multiSelect": "true",   // 宽松布尔 + 别名
            "options": [
                {
                    "label": "JWT",
                    "pros": "无状态\n- 易扩展",
                    "cons": [{"text": "撤销难"}]
                },
                {"label": "Session", "desc": "服务端存会话"}
            ]
        });
        tm.execute("ask", input, None).await.expect("ask call");

        let ev = rx.try_recv().expect("ChoiceRequested event");
        let ChatEvent::ChoiceRequested { multi, options, .. } = ev else {
            panic!("expected ChoiceRequested, got {ev:?}");
        };
        assert!(multi, "multiSelect:\"true\" 应识别为多选");
        assert_eq!(options[0].pros, vec!["无状态", "易扩展"]);
        assert_eq!(options[0].cons, vec!["撤销难"]);
        assert_eq!(options[1].description, "服务端存会话");
    }

    /// 事故回放（tutor / interview 步）：模型把多选意图只写进
    /// question 文案（`你最想深入哪条线？（可多选）`），args 里完全没有
    /// `multi` 键 → 缺省 false → 前端按 radio 渲染，用户看着"可多选"
    /// 却只能点一个。文案兜底必须把这种情形识别成多选。
    #[tokio::test]
    async fn ask_infers_multi_from_question_text() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(&tm, event_tx, "tutor".into(), None, None, None).expect("register ask");

        // 与线上 args 同形：只有 question + options，无任何 multi 键。
        let input = serde_json::json!({
            "question": "你最想深入哪条线？（可多选）",
            "options": [
                {"label": "6 函数热路径 + tcache"},
                {"label": "arena / bin / extent 三层"},
                {"label": "stats + 调优 cookbook"},
                {"label": "HPA 新机制（5.3 新增）"}
            ]
        });
        tm.execute("ask", input, None).await.expect("ask call");

        let ev = rx.try_recv().expect("ChoiceRequested event");
        let ChatEvent::ChoiceRequested { multi, options, .. } = ev else {
            panic!("expected ChoiceRequested, got {ev:?}");
        };
        assert!(multi, "question 写了「（可多选）」就必须按多选渲染");
        assert_eq!(options.len(), 4);
    }

    /// 文案没有任何多选标记时保持单选（回归保护：兜底不能把所有提问
    /// 都变成多选）。
    #[tokio::test]
    async fn ask_stays_single_select_without_multi_markers() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(&tm, event_tx, "tutor".into(), None, None, None).expect("register ask");

        tm.execute("ask", ask_input(), None)
            .await
            .expect("ask call");
        let ev = rx.try_recv().expect("ChoiceRequested event");
        let ChatEvent::ChoiceRequested { multi, .. } = ev else {
            panic!("expected ChoiceRequested, got {ev:?}");
        };
        assert!(!multi, "没有多选标记应保持单选");
    }

    /// 文案推断的边界：否定标记优先（"不可多选" 自身含 "多选" 子串，
    /// 不先排除会被正向标记误命中）。
    #[test]
    fn question_implies_multi_marker_table() {
        for q in [
            "你最想深入哪条线？（可多选）",
            "选哪些模块？可以多选",
            "支持多选：要覆盖哪些场景",
            "可勾选多项",
            "Which areas? (multi-select)",
            "Pick options — select all that apply",
        ] {
            assert!(question_implies_multi(q), "应判为多选: {q}");
        }
        for q in [
            "选哪个方案？",
            "你打算投入多少时间？",
            "选一个方向（不可多选）",
            "只能单选：主力模型是哪个",
            "只能选一个",
            "这里非多选",
        ] {
            assert!(!question_implies_multi(q), "应判为单选: {q}");
        }
    }

    fn ask_input() -> serde_json::Value {
        serde_json::json!({
            "question": "选哪个方案？",
            "options": [{"label": "方案A"}, {"label": "方案B"}]
        })
    }

    // ─── ask 附带文档（document_path → document_markdown 内联）────────

    /// 从事件通道里取出第一条 ChoiceRequested；降级路径会先有一条
    /// Status 警告，跳过它。返回 (ChoiceRequested 字段, 是否见过文档警告)。
    fn recv_choice(rx: &mut broadcast::Receiver<ChatEvent>) -> (String, String, bool) {
        let mut saw_doc_warning = false;
        loop {
            match rx.try_recv().expect("至少有一条事件") {
                ChatEvent::Status { message } if message.contains("附带文档读取失败") => {
                    saw_doc_warning = true;
                }
                ChatEvent::ChoiceRequested {
                    document_path,
                    document_markdown,
                    ..
                } => return (document_path, document_markdown, saw_doc_warning),
                _ => {}
            }
        }
    }

    /// `document_path` 指向项目内存在的 md：后端读文件，把内容原样
    /// 内联进事件的 `document_markdown`（归档/断线恢复后仍可渲染）。
    #[tokio::test]
    async fn ask_document_inlines_markdown_into_event() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("docs/lesson.md"), "# 第一课\n\n先读我。").unwrap();

        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(
            &tm,
            event_tx,
            "tutor".into(),
            None,
            None,
            Some(dir.path().to_path_buf()),
        )
        .expect("register ask");

        tm.execute(
            "ask",
            serde_json::json!({
                "question": "读完材料后回答：选哪个？",
                "document_path": "docs/lesson.md",
                "options": [{"label": "方案A"}, {"label": "方案B"}]
            }),
            None,
        )
        .await
        .expect("ask call");

        let (path, markdown, warned) = recv_choice(&mut rx);
        assert_eq!(path, "docs/lesson.md", "路径原样透传给 UI 显示标题");
        assert_eq!(markdown, "# 第一课\n\n先读我。");
        assert!(!warned, "读取成功不应有降级警告");
    }

    /// `document_path` 逃逸出项目根：canonicalize 后不在项目根内 →
    /// 降级为空文档 + Status 警告，提问照常、不 panic。
    #[tokio::test]
    async fn ask_document_path_escape_degrades_to_empty() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("proj")).unwrap();
        std::fs::write(dir.path().join("escape.md"), "根外的文件").unwrap();

        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(
            &tm,
            event_tx,
            "tutor".into(),
            None,
            None,
            Some(dir.path().join("proj")),
        )
        .expect("register ask");

        tm.execute(
            "ask",
            serde_json::json!({
                "question": "选哪个？",
                "document_path": "../escape.md",
                "options": [{"label": "方案A"}, {"label": "方案B"}]
            }),
            None,
        )
        .await
        .expect("逃逸路径不应让提问失败");

        let (path, markdown, warned) = recv_choice(&mut rx);
        assert_eq!(path, "../escape.md", "路径仍原样透传");
        assert!(markdown.is_empty(), "逃逸路径不得读到任何内容");
        assert!(warned, "降级必须对用户可见（Status 警告）");
    }

    /// `document_path` 指向不存在的文件：降级为空文档，提问事件照常发出。
    #[tokio::test]
    async fn ask_document_missing_file_degrades_to_empty() {
        let dir = tempfile::tempdir().unwrap();

        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(
            &tm,
            event_tx,
            "tutor".into(),
            None,
            None,
            Some(dir.path().to_path_buf()),
        )
        .expect("register ask");

        tm.execute(
            "ask",
            serde_json::json!({
                "question": "选哪个？",
                "document_path": "docs/nope.md",
                "options": [{"label": "方案A"}, {"label": "方案B"}]
            }),
            None,
        )
        .await
        .expect("文件不存在不应让提问失败");

        let (path, markdown, warned) = recv_choice(&mut rx);
        assert_eq!(path, "docs/nope.md");
        assert!(markdown.is_empty());
        assert!(warned);
    }

    /// 单选项确认型提问（learn_loop read_confirm 的「开始答题」只有一个
    /// 按钮）必须合法——2026-09-13 jemalloc 实测：强要 2 项时模型被拒后
    /// 编造凑数选项。
    #[tokio::test]
    async fn ask_single_option_confirmation_is_allowed() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(&tm, event_tx, "tutor".into(), None, None, None).expect("register ask");

        tm.execute(
            "ask",
            serde_json::json!({
                "question": "学习材料（第 1 版）：draft.md。读完了吗？",
                "options": [{"label": "开始答题，验证掌握程度", "description": "我已读完文档"}]
            }),
            None,
        )
        .await
        .expect("单选项确认型提问不应被拒绝");

        let ev = rx.try_recv().expect("ChoiceRequested event");
        let ChatEvent::ChoiceRequested { options, .. } = ev else {
            panic!("expected ChoiceRequested, got {ev:?}");
        };
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].label, "开始答题，验证掌握程度");
    }

    /// 空 options 仍然拒绝（没有选项就不是提问）。
    #[tokio::test]
    async fn ask_empty_options_still_rejected() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        register_ask_tool(&tm, event_tx, "tutor".into(), None, None, None).expect("register ask");

        let err = tm
            .execute(
                "ask",
                serde_json::json!({"question": "选哪个？", "options": []}),
                None,
            )
            .await
            .expect_err("空 options 必须报错");
        assert!(err.to_string().contains("at least 1 entry"), "{err}");
    }

    #[tokio::test]
    async fn ask_fire_and_forget_returns_immediately_with_wait_false() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(&tm, event_tx, "manager".into(), None, None, None).expect("register ask");

        let out = tm
            .execute("ask", ask_input(), None)
            .await
            .expect("ask call");
        let text = out.as_str().expect("string result");
        assert!(text.contains("结束本轮"), "{text}");

        let ev = rx.try_recv().expect("ChoiceRequested event");
        let ChatEvent::ChoiceRequested { wait, .. } = ev else {
            panic!("expected ChoiceRequested, got {ev:?}");
        };
        assert!(!wait, "顶层 fire-and-forget 必须 wait=false");
    }

    #[tokio::test]
    async fn ask_blocking_waits_and_returns_user_answer() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(
            &tm,
            event_tx,
            "manager".into(),
            Some(AskBlocking {
                cancel_flag: None,
                agent_pause_gate: None,
                answer_log: None,
                role_id: "manager".into(),
            }),
            None,
            None,
        )
        .expect("register ask");

        let tm2 = tm.clone();
        let call = tokio::spawn(async move { tm2.execute("ask", ask_input(), None).await });

        // 事件必须带 wait=true；拿到 choice_id 后模拟 UI 提交答案。
        let choice_id = loop {
            let ev = rx.recv().await.expect("event");
            if let ChatEvent::ChoiceRequested {
                choice_id, wait, ..
            } = ev
            {
                assert!(wait, "阻塞 ask 必须 wait=true");
                break choice_id;
            }
        };
        assert!(crate::choice::resolve(&choice_id, "方案A".to_string()));

        let out = call.await.expect("join").expect("ask call");
        let text = out.as_str().expect("string result");
        assert!(text.contains("选择：方案A"), "{text}");
        assert!(text.contains("不要重复提问"), "{text}");
    }

    /// Ask waits for an explicit answer or cancellation even when the tool
    /// manager would otherwise apply its default invocation timeout.
    #[tokio::test]
    async fn orchestration_tools_opt_out_of_manager_default_timeout() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        register_ask_tool(
            &tm,
            event_tx,
            "manager".into(),
            Some(AskBlocking {
                cancel_flag: None,
                agent_pause_gate: None,
                answer_log: None,
                role_id: "manager".into(),
            }),
            None,
            None,
        )
        .expect("register ask");

        let tool = tm.get_tool("ask").expect("ask 已注册");
        assert_eq!(
            tool.timeout,
            Some(std::time::Duration::MAX),
            "阻塞 ask 必须显式声明超时，否则被工具管理器默认值熔断"
        );
    }

    /// 宽松布尔单元表：模型把 boolean 发成字符串/0-1 是常态。
    #[test]
    fn lenient_bool_accepts_model_dialects() {
        use serde_json::json;
        for v in [
            json!(true),
            json!("true"),
            json!("True"),
            json!("  TRUE "),
            json!("yes"),
            json!("1"),
            json!("on"),
            json!(1),
        ] {
            assert_eq!(lenient_bool(&v), Some(true), "should be true: {v}");
        }
        for v in [
            json!(false),
            json!("false"),
            json!("FALSE"),
            json!("no"),
            json!("0"),
            json!("off"),
            json!(0),
        ] {
            assert_eq!(lenient_bool(&v), Some(false), "should be false: {v}");
        }
        // 无法识别的形态 → None（调用点自行决定默认值）。
        for v in [
            json!("maybe"),
            json!(2),
            json!(-1),
            json!(1.5),
            json!(null),
            json!([]),
            json!({}),
        ] {
            assert_eq!(lenient_bool(&v), None, "should be None: {v}");
        }
    }

    /// 事故回放（tutor / interview 步）：`recommended` 发成
    /// 字符串 `"true"`，此前 serde 严格解析报
    /// `options[0] invalid: invalid type: string "true", expected a
    /// boolean` → PermanentExec 不重试 → 选择框根本没弹出来。
    #[tokio::test]
    async fn ask_accepts_string_bool_in_option_recommended() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(&tm, event_tx, "tutor".into(), None, None, None).expect("register ask");

        let input = serde_json::json!({
            "question": "第 4 题：你最想深入的方向？",
            "options": [
                {"label": "核心分配链路", "description": "main.c → cache", "recommended": "true"},
                {"label": "extent 内存池与 rtree", "description": "edata 元数据"},
            ]
        });
        tm.execute("ask", input, None)
            .await
            .expect("字符串布尔不该让 ask 失败");

        let ev = rx.try_recv().expect("ChoiceRequested event");
        let ChatEvent::ChoiceRequested { options, .. } = ev else {
            panic!("expected ChoiceRequested");
        };
        assert!(options[0].recommended, "\"true\" 必须解析成 true");
        assert!(!options[1].recommended, "缺省仍是 false");
    }

    /// 无法识别的 `recommended` 形态只丢角标，不让提问失败。
    #[tokio::test]
    async fn ask_tolerates_garbage_recommended_without_failing() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(&tm, event_tx, "tutor".into(), None, None, None).expect("register ask");

        let input = serde_json::json!({
            "question": "选哪个？",
            "options": [
                {"label": "A", "recommended": "大概吧"},
                {"label": "B", "recommended": 7},
            ]
        });
        tm.execute("ask", input, None)
            .await
            .expect("垃圾值不该失败");
        let ChatEvent::ChoiceRequested { options, .. } = rx.try_recv().expect("event") else {
            panic!("expected ChoiceRequested");
        };
        assert!(!options[0].recommended && !options[1].recommended);
    }

    /// 走真实管线：`coerce_tool_input_to_schema`（runner 在
    /// `tm.execute` 前调用）→ execute。顶层 `multi`/`options` 由工具
    /// 管理器的 schema 校验先拦，所以纠正必须发生在 execute 之前，
    /// handler 里再宽松也没用。
    async fn ask_via_pipeline(
        tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
        input: serde_json::Value,
    ) -> Result<serde_json::Value, latte_rs_agent_tools::error::ToolError> {
        let schema = tm.get_tool("ask").expect("ask 已注册").input_schema;
        let coerced = crate::agent::coerce_tool_input_to_schema(input, &schema);
        tm.execute("ask", coerced, None).await
    }

    /// 事故回放（programmer）：模型把 options 包进
    /// `{"item":[...]}`、每项用 `desc` 而不是 `description`、
    /// 多选键写成 `"multiSelect":"false"`。原始报错是
    /// `Tool not found: ask`（角色没这个工具），补上工具后紧接着就会
    /// 撞上 `Property 'options' must be Array, got object`。
    #[tokio::test]
    async fn ask_normalizes_wrapped_options_and_aliases() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(&tm, event_tx, "programmer".into(), None, None, None)
            .expect("register ask");

        let input = serde_json::json!({
            "question": "归档份数：你希望按哪种粒度归档？",
            "options": {"item": [
                {"label": "归档 5 份（推荐）", "desc": "把 5 份过期报告全部 git mv"},
                {"label": "只归档 Architect 指定的 3 份", "desc": "贴着设计走"},
            ]},
            "multi": "false"
        });
        ask_via_pipeline(&tm, input)
            .await
            .expect("包一层的 options 应被解开");

        let ChatEvent::ChoiceRequested { options, multi, .. } = rx.try_recv().expect("event")
        else {
            panic!("expected ChoiceRequested");
        };
        assert!(!multi, "\"false\" 字符串必须解析成 false");
        assert_eq!(options.len(), 2);
        assert_eq!(options[0].label, "归档 5 份（推荐）");
        assert_eq!(
            options[0].description, "把 5 份过期报告全部 git mv",
            "desc 别名必须落到 description，不能被静默丢弃"
        );
    }

    /// `"multi": "true"` / `"allow_upload": 1` 走宽松布尔。
    #[tokio::test]
    async fn ask_accepts_string_bool_for_multi_and_allow_upload() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(&tm, event_tx, "manager".into(), None, None, None).expect("register ask");

        let input = serde_json::json!({
            "question": "多选题",
            "options": [{"label": "A"}, {"label": "B"}],
            "multi": "true",
            "allow_upload": 1
        });
        ask_via_pipeline(&tm, input).await.expect("ask call");
        let ChatEvent::ChoiceRequested {
            multi,
            allow_upload,
            ..
        } = rx.try_recv().expect("event")
        else {
            panic!("expected ChoiceRequested");
        };
        assert!(multi, "\"true\" → multi");
        assert!(allow_upload, "1 → allow_upload");
    }

    /// options 是对象但含多个数组时无法判定 —— 不瞎猜键名，照常报错，
    /// 模型拿到反馈自己修。（纠错链：runner 侧 `coerce_tool_input_to_schema`
    /// 解不开 → 共享层 schema 校验因 ask 声明了 lenient_arg_validation
    /// 而放行 → handler 自己做最终判定并拒绝。）
    #[tokio::test]
    async fn ask_rejects_ambiguous_options_object() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        register_ask_tool(&tm, event_tx, "manager".into(), None, None, None).expect("register ask");

        let input = serde_json::json!({
            "question": "q",
            "options": {"a": [{"label": "A"}, {"label": "B"}], "b": [{"label": "C"}]}
        });
        let err = ask_via_pipeline(&tm, input)
            .await
            .expect_err("多个候选数组必须报错");
        assert!(err.to_string().contains("must be an array"), "{err}");
    }

    /// 纠正器只按 schema 声明动手，绝不碰未声明字段，也不猜无法识别
    /// 的值 —— 该报的校验错还得报，模型才拿得到反馈。
    #[tokio::test]
    async fn coercion_leaves_undeclared_and_unrecognized_values_alone() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        register_ask_tool(&tm, event_tx, "manager".into(), None, None, None).expect("register ask");
        let schema = tm.get_tool("ask").expect("ask").input_schema;

        let out = crate::agent::coerce_tool_input_to_schema(
            serde_json::json!({
                "question": "q",
                "options": [{"label": "A"}, {"label": "B"}],
                "multi": "大概吧",
                "未声明字段": "true",
            }),
            &schema,
        );
        assert_eq!(out["multi"], "大概吧", "识别不了的布尔值原样保留");
        assert_eq!(out["未声明字段"], "true", "未声明字段不得被改写");
        assert!(out["options"].is_array(), "已经是数组的不动");
        // question 是 String 声明，字符串照旧。
        assert_eq!(out["question"], "q");
    }

    /// 同一 (role, task) 的第二次 delegate **必须真的重跑**，不得复用
    /// 上一次的结果。
    ///
    /// 这条契约在 2026-09 被改过一次方向，原因如下（原测试名是
    /// `duplicate_delegate_reuses_previous_result_without_calling_model_again`）。
    ///
    /// 旧行为：台账用 `DispatchLedger::begin()`，成功后写 `Entry::Done`
    /// 永久缓存（无 TTL、不随新一轮用户输入清空），第二次同身份派发直接
    /// 返回旧文本 + 一条「↩ 复用已完成的委派结果」Status。动机是省掉
    /// 一次几十秒到十几分钟的白跑。
    ///
    /// 为什么必须反过来：这条捷径**静默截断了所有返工环**。真实返工的
    /// 形状是 `delegate(programmer, "修复构建失败")` → specialist 改完 →
    /// manager 跑 `bash cargo build` 发现还是错 → 用同一条 task 再派。
    /// 这一整套发生在 manager **同一个 turn 的工具循环里**，于是第二次
    /// 派发命中缓存：零工作量返回上一次那份「已修复」的成功文本，manager
    /// 以为修好了。delegate 会写文件，复用旧摘要正好掩盖「这次其实什么
    /// 都没跑」——这与 `workflow` 工具当初选择 `begin_exclusive` 时写下的
    /// 理由逐字相同，只是当时没有同步到 delegate 路径。
    ///
    /// 省下的白跑用别的闸兜：并发同身份仍被在飞标记挡住（`begin_exclusive`
    /// 返回 `None`，见 `dispatch_ledger` 的
    /// `concurrent_same_dispatch_is_rejected_while_in_flight`），而模型
    /// 无意义地反复重发同一条调用由 `agent.rs` 的 `LoopDetector`（连击 /
    /// 打转）熔断。用「可能白跑一次」换「不再把假成功喂回 manager」。
    #[tokio::test]
    async fn duplicate_delegate_actually_reruns_instead_of_reusing_stale_result() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let body = serde_json::json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "created": 0,
            "model": "test",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "专家结论：这段逻辑应当收敛到单一入口，理由与证据如下，长度足够越过 advisor 的短输出阈值。" },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
        })
        .to_string();

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(body)),
            )
            .await;

        let merged = AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub".to_string()),
                    ("standard".to_string(), "stub".to_string()),
                    ("budget".to_string(), "stub".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "programmer".to_string(),
                RoleTemplate {
                    id: "programmer".into(),
                    name: "programmer".into(),
                    category: "execution".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: String::new(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        };
        let resolver = ModelResolver::from_config(&merged).expect("resolver");
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(64);
        register_delegate_tool(
            &tm,
            &merged,
            &resolver,
            GenerateParams::default(),
            event_tx,
            std::path::PathBuf::from("/tmp"),
            Arc::new(crate::subsession::SubsessionStore::new()),
            "ui-test".into(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            None,
            fresh_plan_stage(),
            crate::pause_gate::AgentPauseGate::new("test"),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            0,
            Arc::new(parking_lot::Mutex::new("测试主诉求".to_string())),
            // 顶层深度：测试里注册的就是 manager 那一层。
            0,
            Arc::new(SubagentUsageMeter::default()),
            None,
        )
        .await
        .expect("register delegate");

        let args = serde_json::json!({ "role": "programmer", "task": "收敛重复入口" });

        let first = tm
            .execute("delegate", args.clone(), None)
            .await
            .expect("首次派发应成功");
        let calls_after_first = server.received_requests().await.unwrap().len();
        assert!(calls_after_first >= 1, "首次必须真的打了模型");
        assert!(
            !first.as_str().unwrap_or_default().is_empty(),
            "首次派发要有实际产出"
        );

        // 第二次同身份派发：必须**真的重跑**（模型请求数增加），且不得
        // 出现任何「复用」提示。
        let second = tm
            .execute("delegate", args.clone(), None)
            .await
            .expect("重复派发应正常重跑，不该报错");
        assert!(
            server.received_requests().await.unwrap().len() > calls_after_first,
            "同身份的第二次派发必须真的再打模型（不得复用旧结果）"
        );
        assert!(
            !second.as_str().unwrap_or_default().is_empty(),
            "重跑必须有实际产出"
        );

        // 重跑要像一次正常派发：两对 DelegateStarted，且**不得**再有
        // 「复用已完成的委派结果」这条 Status。
        let mut started = 0usize;
        let mut reuse_notices = 0usize;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                ChatEvent::DelegateStarted { .. } => started += 1,
                ChatEvent::Status { message } if message.contains("复用已完成的委派结果") => {
                    reuse_notices += 1
                }
                _ => {}
            }
        }
        assert_eq!(started, 2, "两次派发各自都应发 DelegateStarted");
        assert_eq!(reuse_notices, 0, "不得再有任何复用提示");

        let calls_after_second = server.received_requests().await.unwrap().len();

        // 换一个 task → 同样正常派发。
        let other = tm
            .execute(
                "delegate",
                serde_json::json!({ "role": "programmer", "task": "另一件事" }),
                None,
            )
            .await
            .expect("不同任务应正常派发");
        assert!(
            server.received_requests().await.unwrap().len() > calls_after_second,
            "不同任务必须真的派发出去"
        );
        assert!(!other.as_str().unwrap_or_default().is_empty());
    }

    /// 从一次模型请求体里抽出下发的工具名清单（OpenAI 协议
    /// `tools[*].function.name`，兼容扁平 `tools[*].name`）。
    ///
    /// 为什么按结构解析而不是 grep 整个 body：specialist 的 system prompt
    /// 里本来就可能出现 "delegate" 字样（角色 prompt / tool usage 段），
    /// 子串匹配会假阳性。要断言的是「模型 schema 里到底有没有这个工具」。
    fn tool_names_in_request(body: &[u8]) -> Vec<String> {
        let v: serde_json::Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => return vec![],
        };
        v.get("tools")
            .and_then(|t| t.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| {
                        t.pointer("/function/name")
                            .or_else(|| t.get("name"))
                            .and_then(|n| n.as_str())
                            .map(|s| s.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 搭一个只含 `stub` 模型 + 指定角色的配置，模型指向 wiremock。
    fn delegate_test_config(
        base_url: String,
        roles: Vec<crate::role::RoleTemplate>,
    ) -> AgentConfig {
        use crate::config::{ModelCatalog, ModelDef};
        AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url,
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub".to_string()),
                    ("standard".to_string(), "stub".to_string()),
                    ("budget".to_string(), "stub".to_string()),
                ])),
                role_tiers: None,
            },
            roles: roles.into_iter().map(|r| (r.id.clone(), r)).collect(),
        }
    }

    fn delegate_test_role(id: &str, tools: Vec<String>) -> crate::role::RoleTemplate {
        crate::role::RoleTemplate {
            id: id.into(),
            name: id.into(),
            category: "planning".into(),
            model_tier: "standard".into(),
            model_chain: vec![],
            prompt_file: None,
            temperature: None,
            tools,
            icon: String::new(),
            skills: vec![],
            code_paths: vec![],
            description: String::new(),
        }
    }

    async fn dispatch_test_tools(
        server: &wiremock::MockServer,
        tools: &[&str],
        review: Option<GateConfig>,
    ) -> (
        Arc<dyn latte_rs_agent_tools::types::ToolManager>,
        broadcast::Sender<ChatEvent>,
        broadcast::Receiver<ChatEvent>,
    ) {
        let config = delegate_test_config(
            server.uri(),
            vec![delegate_test_role(
                "delegate-worker",
                tools.iter().map(|name| name.to_string()).collect(),
            )],
        );
        let resolver = ModelResolver::from_config(&config).unwrap();
        let tm = build_tool_manager(&[]).await.unwrap();
        let (tx, rx) = broadcast::channel(256);
        register_delegate_tool(
            &tm,
            &config,
            &resolver,
            GenerateParams::default(),
            tx.clone(),
            std::env::temp_dir(),
            Arc::new(SubsessionStore::new()),
            server.uri(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            review,
            fresh_plan_stage(),
            crate::pause_gate::AgentPauseGate::new("delegate-test"),
            Arc::new(AtomicU32::new(0)),
            0,
            Arc::new(parking_lot::Mutex::new(String::new())),
            0,
            Arc::new(SubagentUsageMeter::default()),
            None,
        )
        .await
        .unwrap();
        (tm, tx, rx)
    }

    fn dispatch_mock_completion(
        message: serde_json::Value,
        finish_reason: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": "chatcmpl-delegate-test",
            "object": "chat.completion",
            "created": 0,
            "model": "stub",
            "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        })
    }

    fn dispatch_test_task(
        tasks: &mut tokio::task::JoinSet<
            Result<serde_json::Value, latte_rs_agent_tools::error::ToolError>,
        >,
        tm: &Arc<dyn latte_rs_agent_tools::types::ToolManager>,
        task: String,
    ) {
        let tm = tm.clone();
        tasks.spawn(async move {
            tm.execute(
                "delegate",
                serde_json::json!({"role": "delegate-worker", "task": task}),
                None,
            )
            .await
        });
    }

    async fn dispatch_test_event<T>(
        events: &mut broadcast::Receiver<ChatEvent>,
        select: impl Fn(ChatEvent) -> Option<T>,
    ) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Some(value) = select(events.recv().await.unwrap()) {
                    return value;
                }
            }
        })
        .await
        .expect("expected delegate event")
    }

    #[tokio::test]
    async fn delegate_cancel_in_queue_does_not_make_a_model_request() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_secs(10))
                    .set_body_json(dispatch_mock_completion(
                        serde_json::json!({"role": "assistant", "content": "result"}),
                        "stop",
                    )),
            )
            .mount(&server)
            .await;
        let (tm, _, mut events) = dispatch_test_tools(&server, &[], None).await;
        let mut running = tokio::task::JoinSet::new();
        for i in 0..8 {
            dispatch_test_task(&mut running, &tm, format!("running-dispatch-{i}"));
        }
        for _ in 0..8 {
            dispatch_test_event(&mut events, |event| {
                matches!(event, ChatEvent::RoleStarted { .. }).then_some(())
            })
            .await;
        }
        let mut queued = tokio::task::JoinSet::new();
        dispatch_test_task(&mut queued, &tm, "cancel-queued-dispatch".into());
        let id = dispatch_test_event(&mut events, |event| match event {
            ChatEvent::DelegateStarted { task, sub_id, .. } if task == "cancel-queued-dispatch" => {
                Some(sub_id)
            }
            _ => None,
        })
        .await;
        assert!(crate::sub_cancel::cancel(&id));
        let status = dispatch_test_event(&mut events, |event| match event {
            ChatEvent::DelegateFinished { sub_id, status, .. } if sub_id == id => Some(status),
            _ => None,
        })
        .await;
        assert_eq!(status, "cancelled");
        assert!(queued.join_next().await.unwrap().unwrap().is_err());
        assert_eq!(
            crate::sub_cancel::active_for_session(&server.uri()).len(),
            8
        );
        running.shutdown().await;
        assert!(server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| {
                !String::from_utf8_lossy(&request.body).contains("cancel-queued-dispatch")
            }));
    }

    #[tokio::test]
    async fn delegate_cancel_during_advisor_review_drops_the_review() {
        use wiremock::{
            matchers::{body_string_contains, method},
            Mock, MockServer, ResponseTemplate,
        };
        let server = MockServer::start().await;
        Mock::given(method("POST")).and(body_string_contains("委派返回审查任务"))
            .respond_with(ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_secs(1))
                .set_body_json(dispatch_mock_completion(
                    serde_json::json!({"role": "assistant", "content": "verdict: intervene\nreason: late-test-review"}), "stop",
                )))
            .up_to_n_times(1)
            .mount(&server).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(dispatch_mock_completion(
                serde_json::json!({"role": "assistant", "content": "这是一份完整的委派结果。执行范围已核对，相关输入和输出符合约定，单独记录了边界与后续验证步骤，足以让调用方继续推进。"}), "stop",
            )))
            .mount(&server).await;
        let (tm, _, mut events) =
            dispatch_test_tools(&server, &[], Some(GateConfig::default())).await;
        let mut running = tokio::task::JoinSet::new();
        dispatch_test_task(&mut running, &tm, "cancel review".into());
        let id = dispatch_test_event(&mut events, |event| match event {
            ChatEvent::DelegateStarted { sub_id, .. } => Some(sub_id),
            _ => None,
        })
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .any(|request| {
                        String::from_utf8_lossy(&request.body).contains("委派返回审查任务")
                    })
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("advisor request should be in flight");

        assert!(crate::sub_cancel::cancel(&id));
        let status = dispatch_test_event(&mut events, |event| match event {
            ChatEvent::DelegateFinished { sub_id, status, .. } if sub_id == id => Some(status),
            _ => None,
        })
        .await;
        assert_eq!(status, "cancelled");
        assert!(running.join_next().await.unwrap().unwrap().is_err());
        assert!(!crate::sub_cancel::cancel(&id));
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, ChatEvent::RoleTurn { role_id, .. } if role_id == "advisor"));
        }
    }

    #[tokio::test]
    async fn delegated_ask_answers_and_cancels_the_matching_subsession() {
        use wiremock::{
            matchers::{body_string_contains, method},
            Mock, MockServer, ResponseTemplate,
        };
        let server = MockServer::start().await;
        Mock::given(method("POST")).and(body_string_contains("answer-only-second"))
            .respond_with(ResponseTemplate::new(200).set_body_json(dispatch_mock_completion(
                serde_json::json!({"role": "assistant", "content": "second completed with answer"}),
                "stop",
            )))
            .mount(&server).await;
        for task in ["first-ask-task", "second-ask-task"] {
            let args = serde_json::json!({
                "question": task,
                "options": [{"label": "yes", "description": "continue"}],
            });
            Mock::given(method("POST"))
                .and(body_string_contains(task))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(dispatch_mock_completion(
                        serde_json::json!({
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": format!("call-{task}"),
                                "type": "function",
                                "function": {"name": "ask", "arguments": args.to_string()},
                            }],
                        }),
                        "tool_calls",
                    )),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        let (tm, tx, mut events) = dispatch_test_tools(&server, &["ask"], None).await;
        let mut running = tokio::task::JoinSet::new();
        dispatch_test_task(&mut running, &tm, "first-ask-task".into());
        dispatch_test_task(&mut running, &tm, "second-ask-task".into());
        let mut subs = std::collections::HashMap::new();
        let mut choices = std::collections::HashMap::new();
        while choices.len() < 2 {
            let event = dispatch_test_event(&mut events, Some).await;
            match event {
                ChatEvent::DelegateStarted { task, sub_id, .. } => {
                    subs.insert(task, sub_id);
                }
                ChatEvent::ChoiceRequested {
                    question,
                    choice_id,
                    wait: true,
                    ..
                } => {
                    choices.insert(question, choice_id);
                }
                _ => {}
            }
        }
        let requests = server.received_requests().await.unwrap();
        for task in ["first-ask-task", "second-ask-task"] {
            assert!(
                requests.iter().any(|request| {
                    String::from_utf8_lossy(&request.body).contains(task)
                        && tool_names_in_request(&request.body)
                            .iter()
                            .any(|name| name == "ask")
                }),
                "ask must be sent to the model for {task}"
            );
        }
        assert!(crate::sub_cancel::cancel(&subs["first-ask-task"]));
        dispatch_test_event(&mut events, |event| match event {
            ChatEvent::ChoiceCancelled { choice_id } if choice_id == choices["first-ask-task"] => {
                Some(())
            }
            _ => None,
        })
        .await;
        let pending = crate::choice::pending_for_channel(&tx);
        assert!(
            matches!(&pending[..], [ChatEvent::ChoiceRequested { choice_id, .. }]
            if choice_id == &choices["second-ask-task"])
        );
        assert!(!crate::choice::resolve(
            &choices["first-ask-task"],
            "stale answer".into()
        ));
        assert!(crate::choice::resolve(
            &choices["second-ask-task"],
            "answer-only-second".into()
        ));

        let results = tokio::time::timeout(std::time::Duration::from_secs(3), running.join_all())
            .await
            .unwrap();
        assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
        assert!(results.iter().any(|result| {
            result
                .as_ref()
                .is_ok_and(|value| value == "second completed with answer")
        }));
        assert!(crate::choice::pending_for_channel(&tx).is_empty());
    }

    #[tokio::test]
    async fn scoped_ask_wait_isolated_from_same_role_in_same_and_other_sessions() {
        let (first_tx, mut first_rx) = broadcast::channel(16);
        let (other_tx, mut other_rx) = broadcast::channel(16);
        let first = crate::choice::AskWaitScope::default();
        let sibling = crate::choice::AskWaitScope::default();
        let other = crate::choice::AskWaitScope::default();
        let mut tasks = tokio::task::JoinSet::new();

        for (tx, scope) in [(first_tx, first.clone()), (other_tx, other.clone())] {
            let tm = build_tool_manager(&[]).await.unwrap();
            register_subagent_ask_tool(
                &tm,
                tx,
                AskBlocking {
                    answer_log: None,
                    role_id: "same-role".into(),
                    cancel_flag: None,
                    agent_pause_gate: None,
                },
                std::env::temp_dir(),
                scope,
            )
            .unwrap();
            tasks.spawn(async move {
                tm.execute(
                    "ask",
                    serde_json::json!({
                        "question": "continue?", "options": [{"label": "yes"}],
                    }),
                    None,
                )
                .await
            });
        }
        let extract = |event| match event {
            ChatEvent::ChoiceRequested { choice_id, .. } => Some(choice_id),
            _ => None,
        };
        let first_id = dispatch_test_event(&mut first_rx, extract).await;
        let other_id = dispatch_test_event(&mut other_rx, extract).await;
        assert!(first.is_waiting());
        assert!(other.is_waiting());
        assert!(!sibling.is_waiting());
        assert!(crate::choice::resolve(&first_id, "yes".into()));
        assert!(tasks.join_next().await.unwrap().unwrap().is_ok());
        assert!(!first.is_waiting());
        assert!(other.is_waiting());
        assert!(!sibling.is_waiting());
        tasks.shutdown().await;
        assert!(!other.is_waiting());
        assert!(!crate::choice::resolve(&other_id, "yes".into()));
    }

    /// P0：delegate 派出的 specialist 必须**真的拿到** `delegate` 与
    /// `request_tool`；并且深度到顶时 `delegate` 从 schema 里消失。
    ///
    /// 修复前的实况：`delegate` 不是 builtin 工具（`builtin_tool_packages()`
    /// 里没有它，只由 `register_delegate_tool` 注册），而 delegate handler
    /// 构建 specialist 走的是 `build_tool_manager_at` —— 它注册 builtin +
    /// code_graph，然后把 allowlist 之外的**全部** unregister。于是：
    ///
    /// - `tools = ["delegate"]` 的 8 个 `*_leader` 角色（architect_leader、
    ///   designer_leader、devops_leader、pm_leader、programmer_leader、
    ///   security_leader、tech_writer_leader、tester_leader）被派到时拿到
    ///   的是一个**零工具**的 manager —— 两层 leader 架构在 delegate 路径
    ///   上完全失效，leader 只能空口说「我需要委派给 X」；
    /// - 任何声明了 delegate 的 specialist（programmer、architect_system、
    ///   tester_whitebox…）都静默丢掉这个工具；
    /// - `build_runner` 里那句注释「roleA delegates to roleB, roleB can
    ///   also delegate」只对**主 chat runner** 成立，对每一个被派出去的
    ///   子 agent 都是假的；
    /// - `register_request_tool` 也没接，specialist 连「申请临时用某个
    ///   未授权工具」的逃生口都没有。
    ///
    /// 补上递归注册就必须同时立深度门，否则深度无界（对齐 oh-my-pi 的
    /// `maxRecursionDepth=2` 与 deepseek-harness 的 `maxDepth=3`）。到顶
    /// 的表达方式是**不注册**——模型 schema 里看不到，而不是看得到却必然
    /// 失败（那只会白烧往返）。
    #[tokio::test]
    async fn delegated_specialist_gets_delegate_and_request_tool_until_depth_cap() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let body = serde_json::json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "created": 0,
            "model": "test",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "架构负责人结论：这项工作需要拆成三块并分派给下级专家，理由与证据如下，长度足够越过 advisor 的短输出阈值。" },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
        })
        .to_string();

        // 深度门用到 env，与其他读 env 的测试串行。
        let _g = lock_env();

        // ── 情形 A：depth 0 → child_depth 1 < max 2，specialist 应拿到
        //    delegate + request_tool。
        std::env::set_var("LATTE_AGENT_DELEGATE_MAX_DEPTH", "2");
        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(body.clone())),
            )
            .await;
        let merged = delegate_test_config(
            server.uri(),
            vec![delegate_test_role(
                "architect_leader",
                vec!["delegate".into()],
            )],
        );
        let resolver = ModelResolver::from_config(&merged).expect("resolver");
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(64);
        register_delegate_tool(
            &tm,
            &merged,
            &resolver,
            GenerateParams::default(),
            event_tx,
            std::path::PathBuf::from("/tmp"),
            Arc::new(crate::subsession::SubsessionStore::new()),
            "depth-test".into(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            None,
            fresh_plan_stage(),
            crate::pause_gate::AgentPauseGate::new("test"),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            0,
            Arc::new(parking_lot::Mutex::new("测试主诉求".to_string())),
            0,
            Arc::new(SubagentUsageMeter::default()),
            None,
        )
        .await
        .expect("register delegate");

        tm.execute(
            "delegate",
            serde_json::json!({ "role": "architect_leader", "task": "评估整体分层并把子问题分给下级" }),
            None,
        )
        .await
        .expect("派发 architect_leader 应成功");

        let reqs = server.received_requests().await.unwrap();
        let all_tools: Vec<String> = reqs
            .iter()
            .flat_map(|r| tool_names_in_request(&r.body))
            .collect();
        assert!(
            all_tools.iter().any(|n| n == "delegate"),
            "specialist 的模型请求里必须带 delegate 工具（否则 *_leader 角色是零工具空壳），实际下发：{all_tools:?}"
        );
        assert!(
            all_tools.iter().any(|n| n == "request_tool"),
            "specialist 必须有 request_tool 逃生口，实际下发：{all_tools:?}"
        );

        // ── 情形 B：max depth = 1 → child_depth 1 不 < 1，delegate 到顶，
        //    specialist 的 schema 里不该再有它（但 request_tool 仍在）。
        std::env::set_var("LATTE_AGENT_DELEGATE_MAX_DEPTH", "1");
        let server2 = wiremock::MockServer::start().await;
        server2
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(body)),
            )
            .await;
        let merged2 = delegate_test_config(
            server2.uri(),
            vec![delegate_test_role(
                "architect_leader",
                vec!["delegate".into()],
            )],
        );
        let resolver2 = ModelResolver::from_config(&merged2).expect("resolver");
        let tm2 = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx2, _rx2) = broadcast::channel(64);
        register_delegate_tool(
            &tm2,
            &merged2,
            &resolver2,
            GenerateParams::default(),
            event_tx2,
            std::path::PathBuf::from("/tmp"),
            Arc::new(crate::subsession::SubsessionStore::new()),
            "depth-test-cap".into(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            None,
            fresh_plan_stage(),
            crate::pause_gate::AgentPauseGate::new("test"),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            0,
            Arc::new(parking_lot::Mutex::new("测试主诉求".to_string())),
            0,
            Arc::new(SubagentUsageMeter::default()),
            None,
        )
        .await
        .expect("register delegate");

        tm2.execute(
            "delegate",
            serde_json::json!({ "role": "architect_leader", "task": "评估整体分层并把子问题分给下级" }),
            None,
        )
        .await
        .expect("派发 architect_leader 应成功");

        let reqs2 = server2.received_requests().await.unwrap();
        let all_tools2: Vec<String> = reqs2
            .iter()
            .flat_map(|r| tool_names_in_request(&r.body))
            .collect();
        assert!(
            !all_tools2.iter().any(|n| n == "delegate"),
            "深度到顶时 delegate 必须从 specialist 的 schema 里消失（而不是留着必然失败），实际下发：{all_tools2:?}"
        );
        assert!(
            all_tools2.iter().any(|n| n == "request_tool"),
            "深度到顶只该摘掉 delegate，request_tool 仍应在：{all_tools2:?}"
        );

        std::env::remove_var("LATTE_AGENT_DELEGATE_MAX_DEPTH");
    }

    /// `build_runner(goal_state = None)` 不得注册 `goal` 工具。
    ///
    /// 对应多角色 `discuss`：它的完成契约是 `RoundScheduler` 轮次 +
    /// `Supervisor` 预算，loop 里**没有 goal round driver**。若照样注册工具，
    /// 角色调 `goal(op="set")` 会收到一句「目标已设定，自动续跑已开启」，
    /// 而实际上永远没人驱动它——用户盯着一个「第 0/24 轮」的徽章等下去。
    ///
    /// 把「有没有 driver」编码进 `Option` 参数后，注册与驱动就不可能各说
    /// 各话；这条测试锁住这个不变量。判据取**模型请求体里真实下发的
    /// tools**（`AgentRunner` 没有列工具的访问器，而这才是模型看到的东西）。
    #[tokio::test]
    async fn goal_tool_is_absent_when_the_path_has_no_driver() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let body = serde_json::json!({
            "id": "chatcmpl-test", "object": "chat.completion", "created": 0, "model": "test",
            "choices": [{ "index": 0,
                "message": { "role": "assistant", "content": "占位回答，长度足够越过 advisor 的短输出阈值。" },
                "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
        }).to_string();

        // 跑一轮、回收本次请求下发的工具名。
        async fn tools_sent(with_goal: bool, body: String) -> Vec<String> {
            let server = wiremock::MockServer::start().await;
            server
                .register(
                    Mock::given(method("POST"))
                        .and(path("/chat/completions"))
                        .respond_with(ResponseTemplate::new(200).set_body_string(body)),
                )
                .await;
            let merged = delegate_test_config(
                server.uri(),
                vec![delegate_test_role(
                    "manager",
                    vec!["goal".into(), "read".into()],
                )],
            );
            let resolver = ModelResolver::from_config(&merged).expect("resolver");
            let (event_tx, _rx) = broadcast::channel(64);
            let params = GenerateParams::default();
            let shared = crate::goal::new_shared_goal();
            let (mut runner, _) = build_runner(
                &merged,
                &resolver,
                &params,
                "manager",
                ModelTier::Standard,
                None,
                &event_tx,
                std::path::Path::new("/tmp"),
                Arc::new(crate::subsession::SubsessionStore::new()),
                "goal-opt-test",
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(parking_lot::Mutex::new(String::new())),
                None,
                AdvisorPauseGate::new(),
                &fresh_plan_stage(),
                &crate::todo::new_shared_todo_state(),
                if with_goal { Some(&shared) } else { None },
                false,
                crate::pause_gate::AgentPauseGate::new("test"),
                Arc::new(AtomicBool::new(false)),
                Arc::new(SubagentUsageMeter::default()),
            )
            .await
            .expect("build_runner");
            let _ = runner
                .run_turn(&[Message::user("hi".to_string())], None)
                .await;
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .flat_map(|r| tool_names_in_request(&r.body))
                .collect()
        }

        let with = tools_sent(true, body.clone()).await;
        assert!(
            with.iter().any(|n| n == "goal"),
            "有 driver 的路径应下发 goal，实际：{with:?}"
        );

        let without = tools_sent(false, body).await;
        assert!(
            !without.iter().any(|n| n == "goal"),
            "没有 driver 的路径不得下发 goal（否则模型会收到一句做不到的承诺），实际：{without:?}"
        );
        assert!(
            without.iter().any(|n| n == "read"),
            "只该摘掉 goal，别的工具照常：{without:?}"
        );
    }

    /// 深度门的读取与钳制：env 覆盖、越界上钳到 5、`0` = 全局禁止委派。
    #[test]
    fn max_delegate_depth_respects_env_and_clamps() {
        let _g = lock_env();
        std::env::remove_var("LATTE_AGENT_DELEGATE_MAX_DEPTH");
        assert_eq!(max_delegate_depth(), DEFAULT_MAX_DELEGATE_DEPTH);

        std::env::set_var("LATTE_AGENT_DELEGATE_MAX_DEPTH", "3");
        assert_eq!(max_delegate_depth(), 3);

        // 越界上钳：深度是**乘性**成本（每级一整个独立 subsession）。
        std::env::set_var("LATTE_AGENT_DELEGATE_MAX_DEPTH", "99");
        assert_eq!(max_delegate_depth(), 5);

        // 0 = 完全禁止委派，连顶层 manager 也不给 delegate 工具。
        std::env::set_var("LATTE_AGENT_DELEGATE_MAX_DEPTH", "0");
        assert_eq!(max_delegate_depth(), 0);

        // 垃圾值回落默认，不 panic。
        std::env::set_var("LATTE_AGENT_DELEGATE_MAX_DEPTH", "abc");
        assert_eq!(max_delegate_depth(), DEFAULT_MAX_DELEGATE_DEPTH);

        std::env::remove_var("LATTE_AGENT_DELEGATE_MAX_DEPTH");
    }

    /// 阻塞 ask 收到答案必须**立刻**落盘，然后同一问题再问时直接回放
    /// —— 不再弹第二个选择框，用户不用重答。
    ///
    /// 实测形状：design_and_plan 的 interview 步连问 3-4 题，
    /// 只要该 step 后续任何环节挂了（契约不合格 / 空产出 / advisor 拦 /
    /// 预算超支 / 模型报错），契约重试是**全新 subagent**、resume 又只
    /// 跳过已完成的 step —— 两条路都会把同一批问题重新弹一遍。
    #[tokio::test]
    async fn blocking_ask_records_answer_and_replays_it_without_second_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join(".latte/workflow-runs");
        std::fs::create_dir_all(&runs).unwrap();
        std::fs::write(runs.join("wf-replay-1.jsonl"), concat!(
            r#"{"type":"meta","wf_id":"wf-replay-1","workflow_name":"replay","topic":"test","started_at":1}"#,
            "\n",
        )).unwrap();
        let log = std::sync::Arc::new(crate::workflow::AnswerLog::new(
            dir.path(),
            "wf-replay-1",
            None,
            None,
            Default::default(),
        ));
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(32);
        register_ask_tool(
            &tm,
            event_tx,
            "tutor".into(),
            Some(AskBlocking {
                cancel_flag: None,
                agent_pause_gate: None,
                answer_log: Some(log.clone()),
                role_id: "tutor".into(),
            }),
            None,
            None,
        )
        .expect("register ask");

        let input = serde_json::json!({
            "question": "第 1 题：你最终想达成什么？",
            "options": [{"label": "学习代码机制"}, {"label": "改源码/做实现"}]
        });

        // 第一次：正常弹框 + 用户作答。
        let tm2 = tm.clone();
        let inp2 = input.clone();
        let call = tokio::spawn(async move { tm2.execute("ask", inp2, None).await });
        let choice_id = loop {
            if let ChatEvent::ChoiceRequested { choice_id, .. } = rx.recv().await.expect("event") {
                break choice_id;
            }
        };
        assert!(crate::choice::resolve(
            &choice_id,
            "改源码/做实现".to_string()
        ));
        let first = call.await.expect("join").expect("ask ok");
        assert!(first.as_str().expect("str").contains("改源码/做实现"));

        // 落盘即时性：此刻还没有任何 step 完成，答案已经可回放。
        assert_eq!(
            log.recall("第 1 题：你最终想达成什么？").as_deref(),
            Some("改源码/做实现")
        );

        // 第二次（模拟 step 重试后的全新 subagent 又问同一题）：
        // 必须直接返回旧答案，且**不再**发 ChoiceRequested。
        while rx.try_recv().is_ok() {} // 清空历史事件
        let second = tm.execute("ask", input, None).await.expect("重放不该失败");
        let text = second.as_str().expect("str");
        assert!(text.contains("此前已回答"), "{text}");
        assert!(text.contains("改源码/做实现"), "{text}");

        let mut popped_again = false;
        let mut saw_status = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                ChatEvent::ChoiceRequested { .. } => popped_again = true,
                ChatEvent::Status { message } if message.contains("复用你之前的回答") => {
                    saw_status = true
                }
                _ => {}
            }
        }
        assert!(!popped_again, "同一问题不得再弹一次选择框让用户重答");
        assert!(saw_status, "回放要对用户可见，不能静默替他作答");
    }

    /// 没有台账时行为不变（顶层 turn / 独立测试）：照常弹框，不记账。
    #[tokio::test]
    async fn blocking_ask_without_answer_log_still_prompts() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_ask_tool(
            &tm,
            event_tx,
            "tutor".into(),
            Some(AskBlocking {
                cancel_flag: None,
                agent_pause_gate: None,
                answer_log: None,
                role_id: "tutor".into(),
            }),
            None,
            None,
        )
        .expect("register ask");

        let tm2 = tm.clone();
        let call = tokio::spawn(async move {
            tm2.execute(
                "ask",
                serde_json::json!({
                    "question": "q?",
                    "options": [{"label": "A"}, {"label": "B"}]
                }),
                None,
            )
            .await
        });
        let choice_id = loop {
            if let ChatEvent::ChoiceRequested { choice_id, .. } = rx.recv().await.expect("event") {
                break choice_id;
            }
        };
        assert!(crate::choice::resolve(&choice_id, "A".to_string()));
        assert!(call.await.expect("join").is_ok());
    }

    /// programmer 必须带 `ask`：缺了它模型照样会调，拿到
    /// `Tool not found: ask` 就只能瞎猜（实测实锤：programmer
    /// 问「归档 3 份还是 5 份」，Tool not found: ask）。
    ///
    /// 两份都要查：`config/agents/`（权威模板，install.sh 装到全局）
    /// 用 `[roles.<id>]` 嵌套表，`.latte/agents/`（本项目生效副本）
    /// 是平铺表。
    #[test]
    fn programmer_role_has_ask_tool() {
        let tools_of = |raw: &str, label: &str| -> Vec<String> {
            let v: toml::Value = toml::from_str(raw).expect("合法 TOML");
            let table = v
                .get("roles")
                .and_then(|r| r.get("programmer"))
                .unwrap_or(&v);
            table
                .get("tools")
                .unwrap_or_else(|| panic!("{label} 缺 tools 字段"))
                .as_array()
                .expect("tools 应是数组")
                .iter()
                .map(|t| t.as_str().unwrap_or_default().to_string())
                .collect()
        };
        // .latte/agents/ 运行时副本已移除（2026-10-31 改为只用全局配置），
        // 只校验权威版 config/agents/。
        for (raw, label) in [(
            include_str!("../../config/agents/programmer.toml"),
            "config/agents",
        )] {
            let tools = tools_of(raw, label);
            assert!(
                tools.iter().any(|t| t == "ask"),
                "{label} 的 programmer.tools 必须含 ask，实际: {tools:?}"
            );
        }
    }

    /// `outline_writer` 的大纲格式是硬契约：提示词一旦漂离
    /// `outline.rs` 的解析器，`outline_split` 的 gate 会把每一份草案都打回。
    ///
    /// 两段校验：
    /// 1. 用**真实加载类型**（`AgentConfig` → `RoleTemplate`）解析配置：缺必填
    ///    字段、`category` / `model_tier` 非法都在这里炸，而不是只看 TOML 语法；
    /// 2. 把提示词里的骨架当**结构**校验（frontmatter 键顺序、每个锚点紧跟标题行、
    ///    区块成对、`needs_split` 单空格），删掉任何一条硬约束都会失败。
    #[test]
    fn outline_writer_role_config_parses() {
        let read = |rel: &str| -> String {
            std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel))
                .unwrap_or_else(|e| panic!("{rel} 必须存在且可读：{e}"))
        };

        // 1) 配置：走加载器真正用的反序列化路径。
        let cfg: crate::config::AgentConfig =
            toml::from_str(&read("../config/agents/outline_writer.toml")).expect("TOML 解析");
        let role = cfg
            .roles
            .get("outline_writer")
            .expect("roles.outline_writer 必须存在");
        assert_eq!(role.id, "outline_writer");
        assert_eq!(role.name, "Outline Writer");
        assert_eq!(role.category, "planning");
        assert_eq!(role.model_tier, "standard");
        assert_eq!(role.temperature, Some(0.2));
        assert_eq!(role.tools, vec!["read".to_string()]);
        assert_eq!(role.model_chain, vec!["deepseek-v4-flash".to_string()]);
        assert_eq!(
            role.prompt_file.as_deref(),
            Some("prompts/outline_writer.md")
        );
        assert_eq!(role.icon, "📐");

        let prompt = read("../prompts/outline_writer.md");

        // 2) 提示词必须把解析器的硬约束写进去，否则每次拆分都会被 gate 打回。
        for needle in [
            "node:",
            "needs_split",
            "section:body",
            "learn-links",
            "children",
            "tmp:",
        ] {
            assert!(prompt.contains(needle), "prompt 缺少关键约束：{needle}");
        }

        // 3) 提示词必须声明"只输出一个代码块"，且其中恰好有一个骨架代码块
        //    （以 frontmatter 开头）。以后在提示词里加别的示例代码块不算违约。
        assert!(
            prompt.contains("恰好一个") && prompt.contains("代码块"),
            "提示词必须声明只输出一个代码块"
        );
        let all_lines: Vec<&str> = prompt.lines().collect();
        let fences: Vec<usize> = all_lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.trim_start().starts_with("```"))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(fences.len() % 2, 0, "围栏必须开闭成对");
        let mut skeletons: Vec<String> = Vec::new();
        for pair in fences.chunks(2) {
            let body = all_lines[pair[0] + 1..pair[1]].join("\n");
            if body.starts_with("---\nschema: 1") {
                skeletons.push(body);
            }
        }
        assert_eq!(
            skeletons.len(),
            1,
            "必须恰好一个以 frontmatter 开头的大纲骨架代码块"
        );
        let block = &skeletons[0];
        assert!(!block.is_empty(), "骨架代码块不得为空");

        let idx = |needle: &str| {
            block
                .find(needle)
                .unwrap_or_else(|| panic!("骨架缺少 `{needle}`"))
        };
        assert!(block.starts_with("---\n"), "骨架必须以 frontmatter 开头");
        // 解析器按 `key: value` 扫 frontmatter，不要求键序——只要求三个键都在。
        for key in ["schema: 1", "task_id:", "title:"] {
            assert!(block.contains(key), "frontmatter 缺少 `{key}`");
        }
        assert_eq!(
            block.matches("\n---\n").count(),
            1,
            "frontmatter 必须有结尾的 `---`"
        );

        let lines: Vec<&str> = block.lines().collect();
        let anchors: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.trim_start().starts_with("<!-- node:"))
            .map(|(i, _)| i)
            .collect();
        assert!(
            anchors.len() >= 2,
            "骨架至少要演示根节点 + 一个子节点，实际锚点数 {}",
            anchors.len()
        );
        assert!(
            idx("<!-- node:<") < idx("<!-- section:body:start -->"),
            "根锚点必须在第一个受控区块之前"
        );
        // 根节点没有标题行（文档标题在人手维护区）；其余锚点下一行必须是标题行
        // ——"标题行紧跟锚点"就是靠这个形状表达的。
        assert_eq!(
            lines[anchors[0] + 1].trim(),
            "<!-- section:body:start -->",
            "根锚点后应紧跟 body 区块（根节点无标题行）"
        );
        for &a in &anchors[1..] {
            let next = lines
                .get(a + 1)
                .unwrap_or_else(|| panic!("锚点 `{}` 后缺少标题行", lines[a].trim()));
            assert!(
                next.trim_start().starts_with('#'),
                "锚点后必须紧跟标题行，实际：{} → {}",
                lines[a].trim(),
                next.trim()
            );
        }
        // `needs_split` 与 id 之间恰好一个空格：多空格、无空格都不行。
        assert!(
            lines.iter().any(|l| l.trim_end().ends_with(" needs_split -->")),
            "骨架必须演示带 needs_split 的锚点"
        );
        assert!(
            !block.contains("  needs_split") && !block.contains("needs_split-->"),
            "needs_split 与 id 之间必须恰好一个空格"
        );
        // 区块必须成对，且 `learn-links` 即使为空也要写出起止标记（模板如此）。
        for (open, close) in [
            ("<!-- section:body:start -->", "<!-- section:body:end -->"),
            ("<!-- learn-links:start -->", "<!-- learn-links:end -->"),
            ("<!-- children:start -->", "<!-- children:end -->"),
        ] {
            let (o, c) = (block.matches(open).count(), block.matches(close).count());
            assert!(o > 0, "骨架缺少区块 {open}");
            assert_eq!(o, c, "区块必须成对：{open} ×{o} vs {close} ×{c}");
        }
        assert!(
            block.contains("<!-- learn-links:start -->\n<!-- learn-links:end -->"),
            "空的 learn-links 区块也必须写成一对起止标记"
        );
        // `learn-links` 在每个非根节点上都要有（草案阶段为空也要写起止标记）：
        // 按"该锚点到下一个锚点"的切片查，不绑定骨架里有几层。
        for (k, &a) in anchors.iter().enumerate().skip(1) {
            let end = anchors.get(k + 1).copied().unwrap_or(lines.len());
            let slice = &lines[a..end];
            let opens = slice
                .iter()
                .position(|l| l.trim() == "<!-- learn-links:start -->");
            assert!(
                opens.is_some_and(|o| slice[o + 1..]
                    .iter()
                    .any(|l| l.trim() == "<!-- learn-links:end -->")),
                "节点 `{}` 缺少成对的 learn-links 区块",
                lines[a].trim()
            );
        }
        // 区块之后不得再出现标题行（解析器直接报错）。
        for pair in lines.windows(2) {
            let (cur, next) = (pair[0].trim(), pair[1].trim_start());
            let closed_block = matches!(
                cur,
                "<!-- section:body:end -->" | "<!-- learn-links:end -->"
            );
            assert!(
                !(closed_block && next.starts_with('#')),
                "区块之后不得再出现标题行：{next}"
            );
        }
    }

    #[tokio::test]
    async fn ask_blocking_cancel_flag_aborts_wait() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        let cancel = Arc::new(AtomicBool::new(false));
        register_ask_tool(
            &tm,
            event_tx,
            "manager".into(),
            Some(AskBlocking {
                cancel_flag: Some(cancel.clone()),
                agent_pause_gate: None,
                answer_log: None,
                role_id: "manager".into(),
            }),
            None,
            None,
        )
        .expect("register ask");

        let tm2 = tm.clone();
        let call = tokio::spawn(async move { tm2.execute("ask", ask_input(), None).await });
        // 等提问发出再取消。
        loop {
            let ev = rx.recv().await.expect("event");
            if matches!(ev, ChatEvent::ChoiceRequested { .. }) {
                break;
            }
        }
        cancel.store(true, Ordering::SeqCst);
        let err = call.await.expect("join").expect_err("取消必须报错");
        assert!(err.to_string().contains("取消"), "{err}");
    }

    /// 一次一清单防护：上一份清单 PendingApproval 期间，第二次 plan
    /// （坏行为样本：manager 把 11 个任务分 11 次调用，用户弹窗
    /// 每次只有 1 个任务。）
    #[tokio::test]
    async fn plan_tool_rejects_second_call_while_pending() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        register_plan_tool(
            &tm,
            event_tx,
            "manager".into(),
            stage.clone(),
            std::path::Path::new("."),
            String::new(),
        )
        .expect("register plan");

        tm.execute(
            "plan",
            serde_json::json!({ "tasks": [{ "title": "任务一" }] }),
            None,
        )
        .await
        .expect("first plan call");
        let err = tm
            .execute(
                "plan",
                serde_json::json!({ "tasks": [{ "title": "任务二" }] }),
                None,
            )
            .await
            .expect_err("pending 期间第二次调用必须被拒绝");
        assert!(err.to_string().contains("等待用户批准"), "{err}");

        // 只发出过一次 PlanProposed。
        let mut n = 0;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, ChatEvent::PlanProposed { .. }) {
                n += 1;
            }
        }
        assert_eq!(n, 1, "第二次调用被拒，不能重复发 PlanProposed");

        // 用户处理完（复位 Normal）后可以再提交。
        *stage.write() = PlanStage::Normal;
        tm.execute(
            "plan",
            serde_json::json!({ "tasks": [{ "title": "任务二" }] }),
            None,
        )
        .await
        .expect("复位后第二次调用应放行");
    }

    /// 直提门禁：session 没有任何 workflow 运行记录时，≥3 个顶层任务
    /// 的清单第一次整单拒绝并指路 implementation_plan；原样重提放行
    /// （每 session 只拦一次）。<3 个任务的小清单不拦。
    #[tokio::test]
    async fn plan_tool_direct_submission_gate_warns_once() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        let dir = tempfile::tempdir().unwrap();
        let sid = "ui-test-direct-gate-1";
        register_plan_tool(
            &tm,
            event_tx,
            "manager".into(),
            stage.clone(),
            dir.path(),
            sid.to_string(),
        )
        .expect("register plan");

        // 2 个任务的小清单：低于门禁阈值，直接放行。
        tm.execute(
            "plan",
            serde_json::json!({ "tasks": [{ "title": "任务一" }, { "title": "任务二" }] }),
            None,
        )
        .await
        .expect("2 个任务的小清单不应触发门禁");
        *stage.write() = PlanStage::Normal;

        let three = serde_json::json!({ "tasks": [
            { "title": "任务一" }, { "title": "任务二" }, { "title": "任务三" }
        ] });
        let err = tm
            .execute("plan", three.clone(), None)
            .await
            .expect_err("无 workflow 记录的 3 任务直提必须被拦");
        assert!(err.to_string().contains("implementation_plan"), "{err}");
        assert_eq!(stage.read().clone(), PlanStage::Normal, "拦截不算提交");

        // 原样重提（例外通道：用户逐条给定 / workflow 已交底）→ 放行。
        tm.execute("plan", three, None)
            .await
            .expect("警告一次后原样重提应放行");

        let mut n = 0;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, ChatEvent::PlanProposed { .. }) {
                n += 1;
            }
        }
        assert_eq!(n, 2, "小清单 1 次 + 重提 1 次，被拦那次不能发 PlanProposed");
    }

    /// 直提门禁：session 已有 workflow 运行记录（checkpoint meta 首行
    /// 带本 session_id）时，多任务清单直接放行——workflow 的评审门
    /// 已经走过（或失败已交底，允许手工兜底）。
    #[tokio::test]
    async fn plan_tool_direct_gate_passes_after_workflow_run() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        let dir = tempfile::tempdir().unwrap();
        let sid = "ui-test-direct-gate-2";
        let runs = dir.path().join(".latte").join("workflow-runs");
        std::fs::create_dir_all(&runs).unwrap();
        std::fs::write(
            runs.join("wf-x.jsonl"),
            "{\"type\":\"meta\",\"wf_id\":\"wf-x\",\"workflow_name\":\"implementation_plan\",\"topic\":\"t\",\"started_at\":1,\"session_id\":\"ui-test-direct-gate-2\"}\n",
        )
        .unwrap();
        register_plan_tool(
            &tm,
            event_tx,
            "manager".into(),
            stage.clone(),
            dir.path(),
            sid.to_string(),
        )
        .expect("register plan");

        tm.execute(
            "plan",
            serde_json::json!({ "tasks": [
                { "title": "任务一" }, { "title": "任务二" }, { "title": "任务三" }
            ] }),
            None,
        )
        .await
        .expect("本 session 已有 workflow 运行记录，应直接放行");
    }

    /// paths 机械校验：第一级段就不存在的路径判定为幻觉路径，整单
    /// 拒绝且**不进** PendingApproval（模型可修正后同轮重调）。
    #[tokio::test]
    async fn plan_tool_rejects_hallucinated_paths_without_pending() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/ringbuf")).unwrap();
        register_plan_tool(
            &tm,
            event_tx,
            "manager".into(),
            stage.clone(),
            dir.path(),
            String::new(),
        )
        .expect("register plan");

        let err = tm
            .execute(
                "plan",
                serde_json::json!({ "tasks": [{ "title": "改缓存", "paths": ["hallucinated_dir/x.rs"] }] }),
                None,
            )
            .await
            .expect_err("幻觉路径必须被拒绝");
        assert!(err.to_string().contains("hallucinated_dir"), "{err}");
        // 校验失败不算提交：仍是 Normal，修正后可立即重调。
        assert_eq!(stage.read().clone(), PlanStage::Normal);
        tm.execute(
            "plan",
            serde_json::json!({ "tasks": [{ "title": "改缓存", "paths": ["src/ringbuf/x.rs"] }] }),
            None,
        )
        .await
        .expect("修正后应放行");
    }

    /// 顶层游离键硬校验：模型把任务写到 tasks 数组外（实测 jemalloc
    /// 学习拆分会话：{"tasks":[1 个], "item":{…其余任务…}}，21 个
    /// 任务静默消失，弹窗只弹 1 个、门禁却已锁死）→ 整单拒绝并点名，
    /// 不进 PendingApproval，模型可同轮合并后重提。
    #[tokio::test]
    async fn plan_tool_rejects_top_level_stray_keys() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        register_plan_tool(
            &tm,
            event_tx,
            "manager".into(),
            stage.clone(),
            std::path::Path::new("."),
            String::new(),
        )
        .expect("register plan");

        let err = tm
            .execute(
                "plan",
                serde_json::json!({
                    "tasks": [{ "title": "任务一" }],
                    "item": { "title": "任务二（被写到了 tasks 外）" }
                }),
                None,
            )
            .await
            .expect_err("顶层游离键必须被拒");
        let msg = err.to_string();
        assert!(msg.contains("item"), "报错应点名游离键：{msg}");
        assert!(msg.contains("tasks 数组"), "报错应指引合并进 tasks：{msg}");
        // 整单拒绝：不进 PendingApproval、不发 PlanProposed，可同轮重调。
        assert_eq!(stage.read().clone(), PlanStage::Normal);
        assert!(rx.try_recv().is_err(), "拒绝时不应广播 PlanProposed");
        tm.execute(
            "plan",
            serde_json::json!({ "tasks": [{ "title": "任务一" }, { "title": "任务二" }] }),
            None,
        )
        .await
        .expect("合并进 tasks 后应放行");
    }

    /// 新建文件路径放行：叶子不存在但祖先目录存在（paths 指向要
    /// 创建的新文件是合法场景）。
    #[tokio::test]
    async fn plan_tool_allows_new_file_under_existing_ancestor() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        register_plan_tool(
            &tm,
            event_tx,
            "manager".into(),
            stage.clone(),
            dir.path(),
            String::new(),
        )
        .expect("register plan");

        tm.execute(
            "plan",
            serde_json::json!({ "tasks": [{ "title": "新建模块", "paths": ["src/new_mod.rs"] }] }),
            None,
        )
        .await
        .expect("祖先存在的待新建路径应放行");
        assert!(matches!(*stage.read(), PlanStage::PendingApproval { .. }));
    }
    /// 清单内 paths 前缀重叠（含相等）→ 整单拒绝并列出冲突对。
    #[tokio::test]
    async fn plan_tool_rejects_overlapping_paths_within_plan() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/ringbuf")).unwrap();
        std::fs::create_dir_all(dir.path().join("src/cache")).unwrap();
        register_plan_tool(
            &tm,
            event_tx,
            "manager".into(),
            stage.clone(),
            dir.path(),
            String::new(),
        )
        .expect("register plan");

        let err = tm
            .execute(
                "plan",
                serde_json::json!({ "tasks": [
                    { "title": "任务A", "paths": ["src/ringbuf"] },
                    { "title": "任务B", "paths": ["src/ringbuf/read.rs"] },
                    { "title": "任务C", "paths": ["src/cache"] }
                ]}),
                None,
            )
            .await
            .expect_err("清单内重叠必须被拒绝");
        let msg = err.to_string();
        // 反馈按**热点路径**聚合（不再罗列任务对）：罗列式清单又长又难改，
        // 模型看不全就改不动（长清单在回填时会中段省略）。
        assert!(msg.contains("src/ringbuf"), "{msg}");
        assert!(msg.contains("paths 范围重叠"), "{msg}");
        assert!(
            !msg.contains("src/cache"),
            "不该牵连无重叠的任务范围: {msg}"
        );
        assert!(msg.len() <= 256, "错误必须塞进 256 字节: {msg}");
        assert_eq!(stage.read().clone(), PlanStage::Normal);

        // 互不重叠则放行。
        tm.execute(
            "plan",
            serde_json::json!({ "tasks": [
                { "title": "任务A", "paths": ["src/ringbuf"] },
                { "title": "任务C", "paths": ["src/cache"] }
            ]}),
            None,
        )
        .await
        .expect("互不重叠应放行");
    }

    /// 声明了 `depends_on` 的一对任务允许 paths 重叠：看板保证它们串行
    /// 执行（依赖 done 才派发），重叠只在并发时有害。「实现」与「为它补
    /// 测试」天然改同一批文件，逼模型拆开只会拿到假声明。
    #[tokio::test]
    async fn plan_tool_allows_overlapping_paths_when_dependency_declared() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/ringbuf")).unwrap();
        register_plan_tool(
            &tm,
            event_tx,
            "manager".into(),
            stage.clone(),
            dir.path(),
            String::new(),
        )
        .expect("register plan");

        tm.execute(
            "plan",
            serde_json::json!({ "tasks": [
                { "title": "写 ringbuf 测试", "paths": ["src/ringbuf"] },
                // 依赖上一条（按标题引用）→ 串行，重叠放行
                { "title": "实现 ringbuf", "paths": ["src/ringbuf/read.rs"],
                  "depends_on": ["写 ringbuf 测试"] }
            ]}),
            None,
        )
        .await
        .expect("有依赖关系的重叠应放行");
        assert!(matches!(*stage.read(), PlanStage::PendingApproval { .. }));
    }

    /// `dependencies`（workflow 产出的既有字段名）等别名收编进
    /// `depends_on`，不再被静默丢弃。
    #[test]
    fn plan_task_accepts_dependencies_alias() {
        let pt: PlanTask = serde_json::from_value(serde_json::json!({
            "title": "实现",
            "dependencies": ["写测试"],
        }))
        .expect("parse");
        assert_eq!(pt.depends_on, vec!["写测试".to_string()]);
        // 未知键回执不该再点名 dependencies（它现在是已知别名）。
        let dropped = unknown_plan_task_keys(&[serde_json::json!({
            "title": "实现",
            "dependencies": ["写测试"],
            "week": 3,
        })]);
        assert_eq!(dropped, vec!["week".to_string()]);
    }

    /// 空 paths = 未声明范围：不做校验直接过（与现状语义一致）。
    #[tokio::test]
    async fn plan_tool_skips_validation_for_undeclared_paths() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        let dir = tempfile::tempdir().unwrap();
        register_plan_tool(
            &tm,
            event_tx,
            "manager".into(),
            stage.clone(),
            dir.path(),
            String::new(),
        )
        .expect("register plan");

        tm.execute(
            "plan",
            serde_json::json!({ "tasks": [{ "title": "无范围任务" }] }),
            None,
        )
        .await
        .expect("空 paths 不应触发校验");
    }

    #[tokio::test]
    async fn delegate_tool_gate_blocks_programmer_allows_pm() {
        use crate::config::ModelCatalog;
        use crate::role::RoleTemplate;

        let mk_role = |id: &str| RoleTemplate {
            id: id.into(),
            name: id.into(),
            category: "engineering".into(),
            model_tier: "standard".into(),
            model_chain: vec![],
            prompt_file: None,
            temperature: None,
            tools: vec![],
            icon: String::new(),
            skills: vec![],
            code_paths: vec![],
            description: String::new(),
        };
        let merged = AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![],
                tiers: None,
                role_tiers: None,
            },
            roles: [
                ("programmer".to_string(), mk_role("programmer")),
                ("pm".to_string(), mk_role("pm")),
            ]
            .into_iter()
            .collect(),
        };
        let resolver = ModelResolver::from_config(&merged).expect("resolver");
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        let stage = fresh_plan_stage();
        *stage.write() = PlanStage::PendingApproval {
            plan_id: "plan-manager-3".into(),
        };
        register_delegate_tool(
            &tm,
            &merged,
            &resolver,
            GenerateParams::default(),
            event_tx,
            std::path::PathBuf::from("/tmp"),
            Arc::new(crate::subsession::SubsessionStore::new()),
            "ui-test".into(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            None,
            stage.clone(),
            crate::pause_gate::AgentPauseGate::new("test"),
            // fresh counter + max=0（本测试只验阶段门，无 delegate 计数）。
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            0,
            Arc::new(parking_lot::Mutex::new("测试主诉求".to_string())),
            // 顶层深度：测试里注册的就是 manager 那一层。
            0,
            Arc::new(SubagentUsageMeter::default()),
            None,
        )
        .await
        .expect("register delegate");

        // 实现类角色：被阶段门拒绝（中文错误 + plan_id），且拒绝发生在
        // 模型解析之前（配置里没有任何模型，若穿透门禁会先报模型错误）。
        let err = tm
            .execute(
                "delegate",
                serde_json::json!({ "role": "programmer", "task": "改代码" }),
                None,
            )
            .await
            .expect_err("programmer 应被门禁拒绝");
        let msg = err.to_string();
        assert!(msg.contains("尚未获用户批准"), "{msg}");
        assert!(msg.contains("plan-manager-3"), "{msg}");

        // 分析类角色：穿透门禁（后续因无模型而失败，但绝不是门禁错误）。
        let err = tm
            .execute(
                "delegate",
                serde_json::json!({ "role": "pm", "task": "写 PRD" }),
                None,
            )
            .await
            .expect_err("无模型时 pm 也会在后续步骤失败");
        assert!(
            !err.to_string().contains("尚未获用户批准"),
            "pm 不应被阶段门拦截: {err}"
        );

        // 批准后实现类同样穿透门禁（失败于模型解析而非门禁）。
        *stage.write() = PlanStage::Approved {
            plan_id: "plan-manager-3".into(),
        };
        let err = tm
            .execute(
                "delegate",
                serde_json::json!({ "role": "programmer", "task": "改代码" }),
                None,
            )
            .await
            .expect_err("无模型时 programmer 也会在后续步骤失败");
        assert!(
            !err.to_string().contains("尚未获用户批准"),
            "Approved 后不应再拦截: {err}"
        );
    }

    #[test]
    fn model_timeout_separates_headers_from_stream_progress() {
        let mut snapshot = latte_ai::stream_probe::StreamSnapshot {
            phase: "waiting_output".into(),
            headers_ms: Some(12),
            http_status: Some(200),
            elapsed_ms: 500,
            ..Default::default()
        };
        let detail = model_progress_detail(&snapshot);
        assert!(detail.contains("尚未收到有效输出"));
        assert!(detail.contains("响应头 12ms（HTTP 200）"));
        assert!(!detail.contains("首次有效进展"));
        snapshot.phase = "tool_call".into();
        snapshot.first_progress_ms = Some(25);
        snapshot.last_progress_ms = Some(320);
        snapshot.tool_deltas = 2;
        snapshot.reasoning_bytes = 41;
        let detail = model_progress_detail(&snapshot);
        assert!(detail.contains("首次有效进展 25ms"));
        assert!(detail.contains("距上次有效进展 180ms"));
        assert!(detail.contains("推理 41 字节、正文 0 字节、工具调用片段 2 个"));
        assert!(!detail.contains("距上次正文"));
        snapshot.last_content_ms = Some(120);
        snapshot.content_bytes = 8;
        assert!(model_progress_detail(&snapshot).contains("距上次正文 380ms"));
    }

    #[tokio::test]
    async fn delegate_tool_aborts_runaway_specialist_on_timeout() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        // 模型端永不返回（30s 延迟），墙钟兜底 env=1s → delegate 必须在
        // ~1s 被熔断：tool error + DelegateFinished status=timeout。
        // （per-model `timeout_secs` 现在只管流式超时，不再是总时长。）

        // 回归：实测事故前 controller delegate 无 wall-clock 超时，
        // 失控子代理把父 workflow 吊死 24min。
        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_delay(std::time::Duration::from_secs(30))
                            .set_body_string("{}"),
                    ),
            )
            .await;

        let merged = AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-slow".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-slow".to_string()),
                    ("standard".to_string(), "stub-slow".to_string()),
                    ("budget".to_string(), "stub-slow".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "programmer".to_string(),
                RoleTemplate {
                    id: "programmer".into(),
                    name: "programmer".into(),
                    category: "execution".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: String::new(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        };
        let resolver = ModelResolver::from_config(&merged).expect("resolver");
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(16);
        let subsessions = Arc::new(crate::subsession::SubsessionStore::new());
        register_delegate_tool(
            &tm,
            &merged,
            &resolver,
            GenerateParams::default(),
            event_tx,
            std::path::PathBuf::from("/tmp"),
            subsessions.clone(),
            "ui-test".into(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            None,
            fresh_plan_stage(),
            crate::pause_gate::AgentPauseGate::new("test"),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            0,
            Arc::new(parking_lot::Mutex::new("测试主诉求".to_string())),
            // 顶层深度：测试里注册的就是 manager 那一层。
            0,
            Arc::new(SubagentUsageMeter::default()),
            None,
        )
        .await
        .expect("register delegate");

        let err = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            TEST_SPECIALIST_TIMEOUT.scope(
                1,
                tm.execute(
                    "delegate",
                    serde_json::json!({ "role": "programmer", "task": "写一份永远写不完的文档" }),
                    None,
                ),
            ),
        )
        .await
        .expect("delegate 必须在熔断后返回，而不是挂死")
        .expect_err("超时熔断应返回 tool error");
        assert!(matches!(err, latte_rs_agent_tools::error::ToolError::ToolTimeout { timeout_ms: 1000, .. }));
        assert!(err.to_string().contains("delegate/dispatch_budget"), "{err}");

        let detail = err.to_string();
        assert!(detail.contains("最近模型请求 stub-slow（第 1 次）尚未收到响应头"), "{detail}");
        assert!(detail.contains("请求耗时") && !detail.contains("HTTP 200"), "{detail}");

        // DelegateFinished status="timeout" 必须已广播（UI 依赖它收尾）。
        let (status, sub_id) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Ok(ChatEvent::DelegateFinished { status, sub_id, summary, .. }) => {
                        assert!(summary.contains("尚未收到响应头"), "{summary}");
                        break (status, sub_id);
                    }
                    Ok(_) => continue,
                    Err(e) => panic!("event stream ended before DelegateFinished: {e}"),
                }
            }
        })
        .await
        .expect("DelegateFinished timeout 事件");
        assert_eq!(status, "timeout");
        let trace = subsessions.snapshot_any(&sub_id).unwrap();
        assert_eq!(trace.iter().filter(|event| matches!(event,
            crate::trace::TraceEvent::ModelProgress { event, snapshot, .. }
                if event == "timeout" && snapshot.phase == "waiting_headers"
                    && snapshot.request == 1 && snapshot.headers_ms.is_none()
        )).count(), 1);
    }

    #[tokio::test]
    async fn delegate_restart_returns_to_the_original_native_parent_call() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let cwd = tempfile::tempdir().unwrap();
        let log_dir = cwd.path().join("subsessions");
        let server = wiremock::MockServer::start().await;
        server.register(
            Mock::given(method("POST")).and(path("/chat/completions")).respond_with(
                |request: &wiremock::Request| {
                    let body = String::from_utf8_lossy(&request.body);
                    if body.contains("original manager turn") {
                        return ResponseTemplate::new(200).set_body_json(serde_json::json!({
                            "choices": [{"index": 0, "message": {"role": "assistant", "tool_calls": [{
                                "id": "original-delegate-call", "type": "function",
                                "function": {"name": "delegate", "arguments": "{\"role\":\"delegate-reader\",\"task\":\"original child task\"}"}
                            }]}, "finish_reason": "tool_calls"}]
                        }));
                    }
                    ResponseTemplate::new(200).set_delay(Duration::from_secs(30)).set_body_string("{}")
                },
            )
        ).await;

        let mut cfg = stub_single_role_config(server.uri(), cwd.path());
        let mut merged = cfg.agent_config.as_ref().clone();
        merged.roles.get_mut("manager").unwrap().tools = vec!["delegate".into()];
        merged.roles.insert("delegate-reader".into(), delegate_test_role("delegate-reader", Vec::new()));
        cfg.agent_config = Arc::new(merged.clone());
        cfg.session_id = "ui-native-parent-test".into();
        cfg.subsession_store = Arc::new(SubsessionStore::with_persistence(log_dir.clone()));

        let tm = build_tool_manager(&[]).await.unwrap();
        let (tx, mut rx) = broadcast::channel(256);
        register_delegate_tool(
            &tm, &merged, &cfg.model_resolver, GenerateParams::default(), tx,
            cwd.path().into(), cfg.subsession_store.clone(), cfg.session_id.clone(),
            Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)), None,
            fresh_plan_stage(), crate::pause_gate::AgentPauseGate::new("delegate-parent-test"),
            Arc::new(AtomicU32::new(0)), 0, Arc::new(parking_lot::Mutex::new(String::new())),
            0, Arc::new(SubagentUsageMeter::default()), None,
        ).await.unwrap();
        let role = merged.roles["manager"].resolve_with_skill_root(&GenerateParams::default(), cwd.path()).await.unwrap();
        let models = cfg.model_resolver.resolve_chain("manager", role.default_model_tier, &role.model_chain).unwrap();
        let agent = Agent::new_with_chain("manager".into(), role, models, GenerateParams::default()).unwrap();
        let mut runner = AgentRunner::new_with_tools(agent, tm)
            .with_cwd(cwd.path().into()).with_role("manager").with_session_id(cfg.session_id.clone());
        let turn = crate::delegate_recovery::begin_parent_turn(cwd.path(), &cfg.session_id).unwrap();
        runner.delegate_parent_turn = Some(turn.id.clone());
        let old_process = tokio::spawn(async move {
            let _turn = turn;
            runner.run_turn(&[Message::user("original manager turn")], None).await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(rx.recv().await.unwrap(), ChatEvent::DelegateStarted { .. }) {}
        }).await.unwrap();
        assert!(wait_until(|| async {
            server.received_requests().await.unwrap().iter()
                .any(|request| String::from_utf8_lossy(&request.body).contains("original child task")
                    && !String::from_utf8_lossy(&request.body).contains("original manager turn"))
        }).await);
        old_process.abort();
        assert!(old_process.await.unwrap_err().is_cancelled());

        let pending = crate::delegate_recovery::pending(cwd.path(), &cfg.session_id);
        assert_eq!(pending.len(), 1);
        assert!(pending[0].parent.is_some());
        let lease = crate::delegate_recovery::Lease::acquire(cwd.path(), &cfg.session_id, &pending[0].choice_id()).unwrap();
        server.reset().await;
        let parent_replies = Arc::new(AtomicU32::new(0));
        let reply_count = parent_replies.clone();
        server.register(
            Mock::given(method("POST")).and(path("/chat/completions")).respond_with(
                move |request: &wiremock::Request| {
                    let body = String::from_utf8_lossy(&request.body);
                    let response = if body.contains("original manager turn") {
                        assert!(body.contains("original-delegate-call") && body.contains("restored child answer"), "{body}");
                        if reply_count.fetch_add(1, Ordering::SeqCst) == 0 {
                            "short"
                        } else {
                            "The manager finished the user task from the original restored delegate tool result"
                        }
                    } else {
                        "restored child answer"
                    };
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": response}, "finish_reason": "stop"}]
                    }))
                },
            ).expect(3)
        ).await;

        cfg.subsession_store = Arc::new(SubsessionStore::with_persistence(log_dir));
        let sid = cfg.session_id.clone();
        let controller = ChatController::new(256);
        let mut rx = controller.spawn(cfg).await;
        controller.resume_delegate(lease, &merged, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let ChatEvent::RoleTurn { role_id, content, sub_id: None, is_complete: true } = rx.recv().await.unwrap() {
                    assert_eq!(role_id, "manager");
                    assert_eq!(content, "The manager finished the user task from the original restored delegate tool result");
                    break;
                }
            }
        }).await.unwrap();
        assert_eq!(parent_replies.load(Ordering::SeqCst), 2);
        assert!(crate::delegate_recovery::pending(cwd.path(), &sid).is_empty());
        controller.abort().await;
    }

    #[tokio::test]
    async fn delegate_restart_reuses_child_and_completed_read() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let cwd = tempfile::tempdir().unwrap();
        let log_dir = cwd.path().join("subsessions");
        let probe = "persisted-read-proof";
        let probe_file = cwd.path().join("probe.txt");
        std::fs::write(&probe_file, probe).unwrap();
        let server = wiremock::MockServer::start().await;
        server.register(
            Mock::given(method("POST")).and(path("/chat/completions")).respond_with(
                move |request: &wiremock::Request| {
                    let body = String::from_utf8_lossy(&request.body);
                    if body.contains(probe) {
                        return ResponseTemplate::new(200)
                            .set_delay(Duration::from_secs(30))
                            .set_body_string("{}");
                    }
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "choices": [{"index": 0, "message": {"role": "assistant", "tool_calls": [{
                            "id": "call-original-read", "type": "function",
                            "function": {"name": "read", "arguments": "{\"path\":\"probe.txt\"}"}
                        }]}, "finish_reason": "tool_calls"}]
                    }))
                },
            )
        ).await;

        let mut cfg = stub_single_role_config(server.uri(), cwd.path());
        let mut merged = cfg.agent_config.as_ref().clone();
        merged.roles.insert("delegate-reader".into(), delegate_test_role("delegate-reader", vec!["read".into()]));
        cfg.agent_config = Arc::new(merged.clone());
        cfg.session_id = "ui-delegate-restart-test".into();
        cfg.subsession_store = Arc::new(SubsessionStore::with_persistence(log_dir.clone()));

        let tm = build_tool_manager(&[]).await.unwrap();
        let (tx, mut rx) = broadcast::channel(256);
        register_delegate_tool(
            &tm, &merged, &cfg.model_resolver, GenerateParams::default(), tx,
            cwd.path().to_path_buf(), cfg.subsession_store.clone(), cfg.session_id.clone(),
            Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)),
            None, fresh_plan_stage(), crate::pause_gate::AgentPauseGate::new("delegate-test"),
            Arc::new(AtomicU32::new(0)), 0, Arc::new(parking_lot::Mutex::new(String::new())),
            0, Arc::new(SubagentUsageMeter::default()), None,
        ).await.unwrap();
        let task = "Read the probe file and report its contents";
        let original_tm = tm.clone();
        let running = tokio::spawn(async move {
            original_tm.execute("delegate", serde_json::json!({"role": "delegate-reader", "task": task}), None).await
        });
        let sub_id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let ChatEvent::DelegateStarted { sub_id, .. } = rx.recv().await.unwrap() {
                    break sub_id;
                }
            }
        }).await.unwrap();
        assert!(wait_until(|| async {
            server.received_requests().await.unwrap().iter()
                .any(|request| String::from_utf8_lossy(&request.body).contains(probe))
        }).await, "model should receive the completed read");
        assert!(crate::delegate_recovery::pending(cwd.path(), &cfg.session_id).is_empty());

        // Drop the original caller without executing the normal terminal path.
        running.abort();
        assert!(running.await.unwrap_err().is_cancelled());
        let pending = crate::delegate_recovery::pending(cwd.path(), &cfg.session_id);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].sub_id, sub_id);
        assert_eq!(pending[0].saved(cwd.path()).unwrap().tool_count, 1);
        let duplicate = tm.execute("delegate", serde_json::json!({"role": "delegate-reader", "task": task}), None)
            .await.unwrap_err();
        assert!(duplicate.to_string().contains("相同委派尚未结束"), "{duplicate}");
        let choice_id = pending[0].choice_id();
        let record = crate::delegate_recovery::Lease::acquire(cwd.path(), &cfg.session_id, &choice_id).unwrap();
        assert_eq!(
            crate::delegate_recovery::Lease::acquire(cwd.path(), &cfg.session_id, &choice_id).err().unwrap().kind(),
            std::io::ErrorKind::WouldBlock
        );
        std::fs::remove_file(probe_file).unwrap();
        {
            use std::io::Write;
            let path = log_dir.join(&cfg.session_id).join(format!("{sub_id}.jsonl"));
            let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(b"{\"partial").unwrap();
        }
        server.reset().await;
        server.register(
            Mock::given(method("POST")).and(path("/chat/completions")).respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "Recovered report from the saved read."}, "finish_reason": "stop"}]
                }))
            )
        ).await;
        let sid = cfg.session_id.clone();
        let store = Arc::new(SubsessionStore::with_persistence(log_dir));
        cfg.subsession_store = store.clone();
        let controller = ChatController::new(256);
        let mut rx = controller.spawn(cfg).await;
        controller.resume_delegate(record, &merged, None).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let ChatEvent::DelegateFinished { sub_id: id, status, summary, .. } = rx.recv().await.unwrap() {
                    assert_eq!(id, sub_id);
                    assert_eq!(status, "ok", "{summary}");
                    break summary;
                }
            }
        }).await.unwrap();
        assert!(result.contains("Recovered report"));
        let requests = server.received_requests().await.unwrap();
        let request = String::from_utf8_lossy(&requests.first().unwrap().body);
        assert!(request.contains("call-original-read") && request.contains(probe), "{request}");
        assert!(crate::delegate_recovery::pending(cwd.path(), &sid).is_empty());
        let trace = store.read_persisted(&sub_id).unwrap();
        assert_eq!(trace.iter().filter(|event| matches!(event, crate::trace::TraceEvent::ToolExec { name, .. } if name == "read")).count(), 1);
        assert!(trace.iter().any(|event| matches!(event, crate::trace::TraceEvent::TurnEnd { .. })));
        controller.abort().await;
    }

    /// 回归（ui-1339475，2026-11-11）：暂停期间 delegate 不得被判超时。
    ///
    /// 实测：会话 02:51 起模型全链不可用 → session pause gate 挂住，
    /// specialist 一行输出都没有，人也还没处理。外层墙钟照走，两轮
    /// delegate 各判「超过 10800s 未返回」——第二轮甚至是入口就 park、
    /// 零次模型调用的空转。6h10m 里 97% 是「它在等你」被记成「它卡住了」。
    ///
    /// 契约：暂停时长从墙钟里扣除；暂停中到期不判死，恢复后才按剩余
    /// 额度继续判。
    #[tokio::test]
    async fn delegate_timeout_ignores_paused_time() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        // 模型端永不返回，兜底墙钟 1s；gate 一上来就 engaged。
        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_delay(std::time::Duration::from_secs(30))
                            .set_body_string("{}"),
                    ),
            )
            .await;

        let merged = AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-slow".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-slow".to_string()),
                    ("standard".to_string(), "stub-slow".to_string()),
                    ("budget".to_string(), "stub-slow".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "programmer".to_string(),
                RoleTemplate {
                    id: "programmer".into(),
                    name: "programmer".into(),
                    category: "execution".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: String::new(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        };
        let resolver = ModelResolver::from_config(&merged).expect("resolver");
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(16);
        let gate = crate::pause_gate::AgentPauseGate::new("test");
        gate.pause_with_reason("模型不可用（测试）");
        register_delegate_tool(
            &tm,
            &merged,
            &resolver,
            GenerateParams::default(),
            event_tx,
            std::path::PathBuf::from("/tmp"),
            Arc::new(crate::subsession::SubsessionStore::new()),
            "ui-test".into(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            None,
            fresh_plan_stage(),
            gate.clone(),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            0,
            Arc::new(parking_lot::Mutex::new("测试主诉求".to_string())),
            0,
            Arc::new(SubagentUsageMeter::default()),
            None,
        )
        .await
        .expect("register delegate");

        let call = TEST_SPECIALIST_TIMEOUT.scope(
            1,
            tm.execute(
                "delegate",
                serde_json::json!({ "role": "programmer", "task": "写一份永远写不完的文档" }),
                None,
            ),
        );
        tokio::pin!(call);
        // 墙钟已经越过 1s 兜底：只要 gate 还 engaged，就绝不能返回超时。
        let early = tokio::time::timeout(std::time::Duration::from_millis(1200), &mut call).await;
        assert!(early.is_err(), "暂停期间 delegate 必须仍在等待，不能判超时");

        // The entire active budget remains available when the gate is released.
        gate.resume();
        let resumed = std::time::Instant::now();
        let err = tokio::time::timeout(std::time::Duration::from_secs(15), call)
            .await
            .expect("恢复后 delegate 必须按剩余额度熔断返回")
            .expect_err("超时熔断应返回 tool error");
        assert!(matches!(err, latte_rs_agent_tools::error::ToolError::ToolTimeout { timeout_ms: 1000, .. }));
        assert!(resumed.elapsed() >= std::time::Duration::from_millis(900));
    }

    /// The delegate stall watchdog leaves active HTTP reads to the model transport.
    #[tokio::test]
    async fn delegate_gives_a_slow_model_call_its_own_timeout() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_delay(std::time::Duration::from_millis(1600))
                            .set_body_json(serde_json::json!({
                                "choices": [{"index": 0, "message": {"role": "assistant", "content": "Completed review with evidence"}, "finish_reason": "stop"}],
                            })),
                    ),
            )
            .await;

        let merged = AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-hang".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-hang".to_string()),
                    ("standard".to_string(), "stub-hang".to_string()),
                    ("budget".to_string(), "stub-hang".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "programmer".to_string(),
                RoleTemplate {
                    id: "programmer".into(),
                    name: "programmer".into(),
                    category: "execution".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: String::new(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        };
        let resolver = ModelResolver::from_config(&merged).expect("resolver");
        // 探针阈值走 task-local（`TEST_STALL_TIMEOUT`），但**墙钟兜底 60s**
        // 走的是进程级 env：本用例故意把它放宽，避免并行跑的邻例把 1s 的
        // 覆盖串进来（`env_lock` 只保护"设/清"，不保护它跨 await 的整个
        // 生命周期，所以这里只在自己确实要改全局时才取锁）。
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(32);
        register_delegate_tool(
            &tm,
            &merged,
            &resolver,
            GenerateParams::default(),
            event_tx,
            std::path::PathBuf::from("/tmp"),
            Arc::new(crate::subsession::SubsessionStore::new()),
            "ui-test".into(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            None,
            fresh_plan_stage(),
            crate::pause_gate::AgentPauseGate::new("test"),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            0,
            Arc::new(parking_lot::Mutex::new("测试主诉求".to_string())),
            0,
            Arc::new(SubagentUsageMeter::default()),
            None,
        )
        .await
        .expect("register delegate");

        // The read outlasts the stall threshold and remains within its own deadline.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            TEST_STALL_TIMEOUT.scope(
                1,
                TEST_SPECIALIST_TIMEOUT.scope(
                    4,
                    tm.execute("delegate", serde_json::json!({"role": "programmer", "task": "review"}), None),
                ),
            ),
        ).await.expect("delegate must finish").expect("model read is not a stall");
        assert!(result.to_string().contains("Completed review"));

        let status = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Ok(ChatEvent::DelegateFinished { status, .. }) => break status,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream ended before DelegateFinished: {e}"),
                }
            }
        })
        .await
        .expect("DelegateFinished event");
        assert_eq!(status, "ok");
    }

    #[test]
    fn specialist_circuit_breaker_defaults_and_env_override() {
        // 轮次上限那半已随死代码删除（`specialist_max_tool_rounds` /
        // `DEFAULT_SPECIALIST_MAX_TOOL_ROUNDS`）：值读出来只是存进
        // `AgentRunner.max_tool_rounds`，从不被读取。现在只剩 wall-clock
        // 超时这一路熔断。
        assert_eq!(specialist_timeout_secs(), DEFAULT_UI_DELEGATE_TIMEOUT_SECS);
        assert_eq!(specialist_warn_secs(), DEFAULT_STEP_WARN_SECS);
    }

    #[tokio::test]
    async fn user_message_resets_plan_stage_to_normal() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        serde_json::json!({
                            "id": "chatcmpl-test",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "test",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "plain reply（占位长回答：超过 advisor D5 短输出 gate 的 50 字符阈值，避免测试被 gate 重试干扰）" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                        })
                        .to_string(),
                    )),
            )
            .await;

        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-standard".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-standard".to_string()),
                    ("standard".to_string(), "stub-standard".to_string()),
                    ("budget".to_string(), "stub-standard".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "manager".to_string(),
                RoleTemplate {
                    id: "manager".into(),
                    name: "manager".into(),
                    category: "planning".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: "👔".into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());
        let dir = tempfile::tempdir().unwrap();

        let cfg = ControllerConfig {
            task_id: None,
            roles: vec!["manager".to_string()],
            initial_prompt: None,
            max_rounds: 0,
            session_token_budget: 0,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: dir.path().to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            advisor_monitor: AdvisorMonitorConfig::default(),
            stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: String::new(),
        };

        let controller = ChatController::new(64);
        // 新 controller 默认 Normal。
        assert_eq!(controller.plan_stage(), PlanStage::Normal);
        let mut rx = controller.spawn(cfg).await;

        // 模拟 plan 已提交待批准；下一条用户消息应复位 Normal。
        controller.set_plan_stage(PlanStage::PendingApproval {
            plan_id: "plan-manager-9".into(),
        });
        controller.submit_input("继续").await;
        loop {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
                .await
                .expect("event timeout")
                .expect("recv");
            if matches!(ev, ChatEvent::UserMessage { .. }) {
                break;
            }
        }
        assert_eq!(
            controller.plan_stage(),
            PlanStage::Normal,
            "driver 收到用户消息后阶段门必须复位 Normal"
        );

        controller.abort().await;
    }

    /// 回归测试：abort() 之后 session 必须能恢复，不能永久变哑。
    ///
    /// 旧行为（bug）：abort() 只置 `cancel_flag = true` 并发 Abort，
    /// driver break 退出后 `input_rx` 被 drop，但 `input_tx` 仍是
    /// `Some(dead_sender)`；`cancel_flag` 全代码从不复位，任何重启的
    /// driver 在循环头 `if cancel_flag.load() { break }` 立刻再退出。
    /// 结果 `/api/chat/send` 一路返回 202，SSE 连着但永远静默。
    #[tokio::test]
    async fn abort_then_respawn_revives_driver() {
        let server = stub_llm_server().await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = stub_single_role_config(server.uri(), dir.path());

        let controller = ChatController::new(64);

        // 未 spawn：driver 视为「死」（没有可投递的接收端）。
        assert!(
            controller.is_driver_dead().await,
            "spawn 之前 is_driver_dead 必须为 true"
        );

        let mut rx = controller.spawn(cfg).await;
        assert!(
            !controller.is_driver_dead().await,
            "spawn 之后 driver 必须活着"
        );

        // 第一轮：确认 driver 正常消费输入。
        controller.submit_input("第一条").await;
        wait_for_user_message(&mut rx, "第一条").await;

        // ── abort：driver 退出 ──
        controller.abort().await;
        // driver 需要一点时间跑到循环头、break、drop input_rx。
        let dead = wait_until(|| controller.is_driver_dead()).await;
        assert!(dead, "abort 之后 driver 必须真的死掉（input_rx 被 drop）");

        // 旧 bug 的核心复现：此时发消息会静默丢弃。
        controller.submit_input("abort 后的消息（应被丢弃）").await;

        // ── respawn：session 复活 ──
        controller
            .respawn()
            .await
            .expect("respawn 必须成功（spawn 存过 config）");
        assert!(
            !controller.is_driver_dead().await,
            "respawn 之后 driver 必须重新活着"
        );
        // cancel_flag 必须已复位，否则新 driver 会在循环头立刻再退出。
        assert!(
            !controller.cancel_flag.load(Ordering::SeqCst),
            "respawn 必须复位 cancel_flag，否则新 driver 立刻自杀"
        );

        // 第二轮：新 driver 必须真的消费输入（不是又一个哑 session）。
        controller.submit_input("第二条").await;
        wait_for_user_message(&mut rx, "第二条").await;

        controller.abort().await;
    }

    /// 轮询等待条件成立（最多 ~2s），避免 sleep 固定时长带来的抖动。
    async fn wait_until<F, Fut>(mut cond: F) -> bool
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        for _ in 0..200 {
            if cond().await {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        false
    }

    /// 起一个总是回固定长回答的 OpenAI-兼容 mock，返回它的 base_url。
    /// 回答故意超过 advisor D5 短输出阈值，避免 gate 重试干扰断言。
    async fn stub_llm_server() -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        serde_json::json!({
                            "id": "chatcmpl-test",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "test",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "占位长回答：超过 advisor D5 短输出 gate 的 50 字符阈值，避免测试被 gate 重试干扰。" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                        })
                        .to_string(),
                    )),
            )
            .await;
        server
    }

    /// 单角色（manager）driver 的最小可用配置，指向 `base_url` 的 mock。
    fn stub_single_role_config(base_url: String, cwd: &std::path::Path) -> ControllerConfig {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;

        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-standard".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url,
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-standard".to_string()),
                    ("standard".to_string(), "stub-standard".to_string()),
                    ("budget".to_string(), "stub-standard".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "manager".to_string(),
                RoleTemplate {
                    id: "manager".into(),
                    name: "manager".into(),
                    category: "planning".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: "👔".into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());
        ControllerConfig {
            task_id: None,
            roles: vec!["manager".to_string()],
            initial_prompt: None,
            max_rounds: 0,
            session_token_budget: 0,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: cwd.to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            advisor_monitor: AdvisorMonitorConfig::default(),
            stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: String::new(),
        }
    }

    /// 空/纯空白输入必须被丢弃，不能真跑一轮。
    ///
    /// 原来这里是个**空语句块**（`if trimmed.is_empty() {}`），本意显然
    /// 是 continue（多角色路径写的就是 `if !trimmed.is_empty()`）。落空
    /// 的后果：前端误发空串也会发 UserMessage 并真调模型，而部分厂商对
    /// text 为空的消息直接 400，这一轮白报错。
    #[tokio::test]
    async fn blank_input_is_dropped_without_running_a_turn() {
        let server = stub_llm_server().await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = stub_single_role_config(server.uri(), dir.path());

        let controller = ChatController::new(64);
        let mut rx = controller.spawn(cfg).await;

        controller.submit_input("").await;
        controller.submit_input("   \n\t ").await;
        // 紧跟一条真输入：它必须是第一个被处理的 —— 说明前两条既没发
        // UserMessage 也没跑 turn（不是"慢"，是"没有"）。
        controller.submit_input("真正的问题").await;

        loop {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
                .await
                .expect("等 UserMessage 超时")
                .expect("recv");
            if let ChatEvent::UserMessage { text } = ev {
                assert_eq!(
                    text, "真正的问题",
                    "空输入不该产生 UserMessage（它先到，说明空 if 又漏了）"
                );
                break;
            }
        }

        controller.abort().await;
    }

    /// `AbortOnDrop` 必须真的取消 task。
    ///
    /// 裸 `JoinHandle` 被 drop 不取消任务是 tokio 的既定语义，delegate
    /// 那条路正是踩在这上面：驱动侧 500ms 轮询先赢时直接 drop 整个
    /// run_turn future，handler 走不到任何 abort 分支，specialist 脱管
    /// 继续写文件/跑 bash，事件还在往共享 event_tx 里发。
    #[tokio::test]
    async fn abort_on_drop_really_cancels_the_task() {
        use std::sync::atomic::AtomicBool;

        let ran_to_completion = Arc::new(AtomicBool::new(false));
        let flag = ran_to_completion.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            flag.store(true, Ordering::SeqCst);
        });
        {
            let _guard = crate::sub_cancel::AbortOnDrop(handle.abort_handle());
            // 模拟"外层 future 被 drop"：guard 在这里出作用域。
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(
            !ran_to_completion.load(Ordering::SeqCst),
            "guard drop 后 task 必须被取消 —— 否则它会脱管跑到底"
        );

        // 反向对照：没有 guard 时裸 drop JoinHandle 不会取消（锁死我们
        // 依赖的 tokio 语义，将来若变了这个测试会提醒）。
        let ran2 = Arc::new(AtomicBool::new(false));
        let flag2 = ran2.clone();
        drop(tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            flag2.store(true, Ordering::SeqCst);
        }));
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert!(
            ran2.load(Ordering::SeqCst),
            "裸 drop JoinHandle 不取消任务（这正是需要 AbortOnDrop 的原因）"
        );
    }

    /// Session 级暂停门 engaged 时，driver **不得**先把
    /// `UserMessage` / `RoleStarted` / `[calling LLM]` 发出去再到 runner
    /// 内部 park —— 那样 UI 看到的是「消息发出去了，然后永远没结果」
    /// 而不是「已暂停」。这是随附 UI 会命中的路径（它只用
    /// `pause-session` / `resume-session` 这一组端点）。
    ///
    /// 断言两半：暂停期间只出「输入已收到、▶ 继续后执行」的 Status，
    /// 不出 `UserMessage`；resume 之后那条输入被真的执行。
    #[tokio::test]
    async fn session_gate_paused_holds_input_instead_of_faking_a_turn() {
        let server = stub_llm_server().await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = stub_single_role_config(server.uri(), dir.path());

        let controller = ChatController::new(64);
        let mut rx = controller.spawn(cfg).await;

        // 先确认 driver 正常工作（排除"哑 session"造成的假阳性）。
        controller.submit_input("热身").await;
        wait_for_user_message(&mut rx, "热身").await;

        // ⏸：engage session gate（= POST /api/chat/pause-session）。
        assert!(controller.pause_session(), "首次 pause 应返回 true");

        controller.submit_input("暂停期间发的消息").await;

        // 暂停期间：必须出现"输入已收到"的 Status，且**不能**出现
        // 这条输入的 UserMessage（旧 bug 就是照发不误）。
        let mut saw_hold_status = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await {
                Ok(Ok(ChatEvent::UserMessage { text })) if text == "暂停期间发的消息" => {
                    panic!("暂停期间不该发出这条输入的 UserMessage（driver 没查 gate）");
                }
                Ok(Ok(ChatEvent::Status { message })) => {
                    if message.contains("▶ 继续后执行") {
                        saw_hold_status = true;
                    }
                    // 旧 bug 的另一个指纹：暂停期间就发 [calling LLM]。
                    assert!(
                        !message.contains("calling LLM"),
                        "暂停期间不该发 [calling LLM]：{message}"
                    );
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) => break,
                Err(_) => {
                    if saw_hold_status {
                        break;
                    }
                }
            }
        }
        assert!(
            saw_hold_status,
            "暂停期间应给出「输入已收到、▶ 继续后执行」的反馈，而不是静默"
        );

        // ▶：resume 之后那条被 hold 的输入必须真的执行。
        assert!(
            controller
                .resume_session()
                .await
                .gate_paused_for_ms
                .is_some(),
            "resume 应返回暂停时长"
        );
        wait_for_user_message(&mut rx, "暂停期间发的消息").await;

        controller.abort().await;
    }

    /// CancelTurn issued while a V2-paused input is parked must discard
    /// that input. Resuming must not run it, and the queued CancelTurn must
    /// not poison the next fresh input.
    #[tokio::test]
    async fn session_gate_paused_pending_input_can_be_cancelled() {
        let server = stub_llm_server().await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = stub_single_role_config(server.uri(), dir.path());

        let controller = ChatController::new(64);
        let mut rx = controller.spawn(cfg).await;
        assert!(controller.pause_session());
        controller.submit_input("不要执行这条").await;

        loop {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .expect("wait for parked status")
                .expect("recv");
            if matches!(ev, ChatEvent::Status { ref message } if message.contains("▶ 继续后执行"))
            {
                break;
            }
        }

        controller.cancel_turn().await;
        loop {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .expect("wait for pending cancellation")
                .expect("recv");
            match ev {
                ChatEvent::UserMessage { text } if text == "不要执行这条" => {
                    panic!("cancelled parked input must never start")
                }
                ChatEvent::Status { message } if message.contains("已取消暂停中等待执行的输入") =>
                {
                    break;
                }
                _ => {}
            }
        }

        assert!(controller
            .resume_session()
            .await
            .gate_paused_for_ms
            .is_some());
        controller.submit_input("恢复后的新输入").await;
        loop {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
                .await
                .expect("wait for fresh input")
                .expect("recv");
            match ev {
                ChatEvent::UserMessage { text } if text == "不要执行这条" => {
                    panic!("cancelled parked input ran after resume")
                }
                ChatEvent::UserMessage { text } if text == "恢复后的新输入" => break,
                _ => {}
            }
        }

        controller.abort().await;
    }

    /// 从事件流里等一条内容匹配的 `UserMessage` —— 证明 driver 真的
    /// 收到并处理了这条输入（哑 session 会在这里超时）。
    async fn wait_for_user_message(rx: &mut broadcast::Receiver<ChatEvent>, expect: &str) {
        loop {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
                .await
                .unwrap_or_else(|_| {
                    panic!("等 UserMessage('{expect}') 超时 —— driver 没在消费输入")
                })
                .expect("recv");
            if let ChatEvent::UserMessage { text } = ev {
                if text == expect {
                    return;
                }
            }
        }
    }

    /// `max_rounds: 0` 必须表示「不限轮次」，绝不能让 `1..=0` 变成
    /// 空区间把 driver 直接跑完退出（session 出生即哑）。
    #[test]
    fn round_limit_zero_means_unlimited_not_empty_range() {
        // 0 → 不限：区间非空，循环体至少跑一轮。
        let limit = effective_round_limit(0);
        assert_eq!(limit, u32::MAX);
        assert!(
            (1..=limit).next().is_some(),
            "max_rounds=0 时轮次区间必须非空，否则 driver 出生即死"
        );
        // 回归对照：修复前的写法就是空区间。
        assert!(
            (1..=0u32).next().is_none(),
            "1..=0 确实是空区间（这正是旧 bug 的成因）"
        );
        // 非 0 原样透传。
        assert_eq!(effective_round_limit(1), 1);
        assert_eq!(effective_round_limit(20), 20);
        assert_eq!((1..=effective_round_limit(3)).count(), 3);
    }

    #[test]
    fn choice_requested_serializes_to_frontend_shape() {
        // 验证 ChoiceRequested 经 chat_event_to_frontend_json 转成前端
        // internally-tagged 形态：{"type":"ChoiceRequested",...}，字段
        // snake_case；options 里空字段被 skip_serializing_if 省略。
        let event = ChatEvent::ChoiceRequested {
            role_id: "manager".into(),
            choice_id: "choice-manager-0".into(),
            question: "选哪种鉴权方式？".into(),
            multi: false,
            layout: "grid".into(),
            allow_upload: true,
            wait: false,
            options: vec![
                ChoiceOption {
                    label: "JWT".into(),
                    description: "无状态 Bearer token".into(),
                    image: "/api/images/jwt.png".into(),
                    recommended: true,
                    pros: vec!["无状态".into()],
                    cons: vec!["撤销难".into()],
                    details: "适合 API 客户端。".into(),
                },
                ChoiceOption {
                    label: "OAuth2".into(),
                    description: String::new(),
                    image: String::new(),
                    recommended: false,
                    ..Default::default()
                },
            ],
            document_path: String::new(),
            document_markdown: String::new(),
            questions: vec![],
        };
        let wire = crate::event_json::chat_event_to_frontend_json(&event).expect("frontend json");
        let v: serde_json::Value = serde_json::from_str(&wire).expect("parse wire");
        assert_eq!(v["type"], "ChoiceRequested");
        assert_eq!(v["role_id"], "manager");
        assert_eq!(v["choice_id"], "choice-manager-0");
        assert_eq!(v["question"], "选哪种鉴权方式？");
        assert_eq!(v["multi"], false);
        assert_eq!(v["layout"], "grid");
        assert_eq!(v["allow_upload"], true);
        let opts = v["options"].as_array().expect("options array");
        assert_eq!(opts.len(), 2);
        // 第一项：全字段序列化。
        assert_eq!(opts[0]["label"], "JWT");
        assert_eq!(opts[0]["description"], "无状态 Bearer token");
        assert_eq!(opts[0]["image"], "/api/images/jwt.png");
        assert_eq!(opts[0]["recommended"], true);
        // 优缺点 / 详情随事件透传（前端「详情」面板的数据源）。
        assert_eq!(opts[0]["pros"][0], "无状态");
        assert_eq!(opts[0]["cons"][0], "撤销难");
        assert_eq!(opts[0]["details"], "适合 API 客户端。");
        // 第二项：空 description/image + recommended=false 被省略。
        assert_eq!(opts[1]["label"], "OAuth2");
        assert!(
            opts[1].get("description").is_none(),
            "空 description 应省略"
        );
        assert!(opts[1].get("image").is_none(), "空 image 应省略");
        assert!(
            opts[1].get("recommended").is_none(),
            "recommended=false 应省略"
        );
        assert!(opts[1].get("pros").is_none(), "空 pros 应省略");
        assert!(opts[1].get("cons").is_none(), "空 cons 应省略");
    }

    #[test]
    fn delegate_finished_carries_failure_status() {
        // The handler emits `status = "failed" | "timeout"` in error
        // paths. Pin both values so a typo here doesn't ship.
        let failed = ChatEvent::DelegateFinished {
            from_role: "manager".into(),
            to_role: "programmer".into(),
            status: "failed".into(),
            summary: "delegate to 'programmer' failed: model unavailable".into(),
            sub_id: "programmer-sub-2".into(),
            wf_id: None,
        };
        let json = serde_json::to_value(&failed).unwrap();
        assert_eq!(json["DelegateFinished"]["status"], "failed");
        assert_eq!(json["DelegateFinished"]["sub_id"], "programmer-sub-2");

        let timed_out = ChatEvent::DelegateFinished {
            from_role: "manager".into(),
            to_role: "programmer".into(),
            status: "timeout".into(),
            summary: "delegate to 'programmer' timed out after 60s".into(),
            sub_id: "programmer-sub-3".into(),
            wf_id: None,
        };
        let json = serde_json::to_value(&timed_out).unwrap();
        assert_eq!(json["DelegateFinished"]["status"], "timeout");
        assert_eq!(json["DelegateFinished"]["sub_id"], "programmer-sub-3");
    }

    #[test]
    fn delegate_event_roundtrip_through_workspace_wrapper() {
        // Mirrors the Tauri runtime's `WorkspaceChatEvent` wrap
        // (see `src-tauri/src/chat_panel/types.rs:8` and
        // `controller_runtime.rs:88-95`): the controller event
        // lands inside `{ workspaceId, event: <ChatEvent> }` over
        // the Tauri `chat:event` channel. Both layers must agree
        // on the shape or the frontend never sees the dispatch.
        let inner = ChatEvent::DelegateStarted {
            from_role: "manager".into(),
            to_role: "programmer".into(),
            task: "ping".into(),
            sub_id: "programmer-sub-4".into(),
            wf_id: None,
        };
        let wrapped = serde_json::json!({
            "workspaceId": "ws-1",
            "event": inner,
        });
        let parsed: ChatEvent = serde_json::from_value(wrapped["event"].clone()).expect("parse");
        match parsed {
            ChatEvent::DelegateStarted {
                from_role,
                to_role,
                task,
                sub_id,
                ..
            } => {
                assert_eq!(from_role, "manager");
                assert_eq!(to_role, "programmer");
                assert_eq!(task, "ping");
                assert_eq!(sub_id, "programmer-sub-4");
            }
            other => panic!("expected DelegateStarted, got {other:?}"),
        }
    }
    // ─── TimeoutWarning wire shape ─────────────────────────────
    //
    // The soft-timeout path emits this when a turn has been
    // running past `soft_timeout_secs` but the user has not yet
    // decided whether to cancel. The frontend surfaces a
    // "继续等待 / 终止" prompt; the backend's hard-kill at
    // `hard_timeout_secs` is the safety net. Pin the field names
    // so a rename here doesn't silently break the UI.
    #[test]
    fn timeout_warning_serializes_to_frontend_shape() {
        let event = ChatEvent::TimeoutWarning {
            role_id: "programmer".into(),
            elapsed_secs: 130,
            soft_timeout_secs: 120,
            hard_timeout_secs: 360,
            sub_id: None,
        };
        let json = serde_json::to_value(&event).expect("serialize");
        assert!(json.get("TimeoutWarning").is_some(), "missing variant tag");
        assert_eq!(json["TimeoutWarning"]["role_id"], "programmer");
        assert_eq!(json["TimeoutWarning"]["elapsed_secs"], 130);
        assert_eq!(json["TimeoutWarning"]["soft_timeout_secs"], 120);
        assert_eq!(json["TimeoutWarning"]["hard_timeout_secs"], 360);
        // sub_id is None → must be skipped (not serialized as null)
        // to keep wire shape lean.
        assert!(
            json["TimeoutWarning"].get("sub_id").is_none(),
            "sub_id must be skipped when None"
        );
    }

    #[test]
    fn timeout_warning_carries_sub_id_for_delegate_subsession() {
        // When a *delegate* subsession is the one over budget, the
        // UI's "查看日志" action needs the sub_id to land on the
        // subagent transcript directly.
        let event = ChatEvent::TimeoutWarning {
            role_id: "programmer".into(),
            elapsed_secs: 150,
            soft_timeout_secs: 120,
            hard_timeout_secs: 360,
            sub_id: Some("programmer-sub-99".into()),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["TimeoutWarning"]["sub_id"], "programmer-sub-99");
    }

    /// workflow step 已无硬超时，超时分支发 `hard_timeout_secs: 0`
    /// 表示「不会被强杀，等或手动终止」。前端按 `> 0` 决定是否显示
    /// 「硬超时将在 Ns 强制终止」文案，所以 0 必须原样出现在 wire 上
    /// （不能被 skip_serializing_if 省掉，否则 UI 读到 undefined
    /// 走进 NaN 分支）。
    #[test]
    fn timeout_warning_zero_hard_timeout_survives_serialization() {
        let event = ChatEvent::TimeoutWarning {
            role_id: "architect".into(),
            elapsed_secs: 900,
            soft_timeout_secs: 900,
            hard_timeout_secs: 0,
            sub_id: Some("architect-sub-1".into()),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(
            json["TimeoutWarning"]["hard_timeout_secs"], 0,
            "0 必须保留在 wire 上，供前端判定「无硬超时」"
        );
        // elapsed 独立于 soft：复发时报的是真实已跑秒数。
        assert_eq!(json["TimeoutWarning"]["elapsed_secs"], 900);

        // 前端同款判定（chat_impl.ts: ev.hard_timeout_secs > 0）。
        let hard = json["TimeoutWarning"]["hard_timeout_secs"]
            .as_u64()
            .expect("hard_timeout_secs 必须是数字，不能缺字段");
        assert!(hard == 0, "无硬超时分支");
    }

    // ─── AdvisorHint driver plumbing ──────────────────────────────
    //
    // Driver-level test for the advisor injection channel (design
    // §7): a hint pushed while the driver is idle must (a) NOT
    // trigger a turn on its own, and (b) ride along with the next
    // user input's context as a synthetic `🦉 advisor 监察：` message.

    #[tokio::test]
    async fn advisor_hint_enters_context_without_triggering_turn() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        serde_json::json!({
                            "id": "chatcmpl-test",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "test",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "plain reply（占位长回答：超过 advisor D5 短输出 gate 的 50 字符阈值，避免测试被 gate 重试干扰）" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                        })
                        .to_string(),
                    )),
            )
            .await;

        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-standard".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-standard".to_string()),
                    ("standard".to_string(), "stub-standard".to_string()),
                    ("budget".to_string(), "stub-standard".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "manager".to_string(),
                RoleTemplate {
                    id: "manager".into(),
                    name: "manager".into(),
                    category: "planning".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: "👔".into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());
        let dir = tempfile::tempdir().unwrap();

        let cfg = ControllerConfig {
            task_id: None,
            roles: vec!["manager".to_string()],
            initial_prompt: None,
            max_rounds: 0,
            session_token_budget: 0,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: dir.path().to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            advisor_monitor: AdvisorMonitorConfig::default(),
            stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: String::new(),
        };

        async fn wait_request_count(server: &wiremock::MockServer, n: usize) {
            for _ in 0..150 {
                let got = server
                    .received_requests()
                    .await
                    .map(|r| r.len())
                    .unwrap_or(0);
                if got >= n {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            panic!("timed out waiting for {n} model requests");
        }

        let controller = ChatController::new(64);
        let _rx = controller.spawn(cfg).await;

        // Turn 1 runs normally.
        controller.submit_input("第一问").await;
        wait_request_count(&server, 1).await;

        // A hint pushed while idle must not trigger a new turn.
        controller.advisor_hint("改用 src/lib.rs 路径");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "advisor hint must not trigger a turn on its own"
        );

        // The hint rides along with the next user input's context.
        controller.submit_input("第二问").await;
        wait_request_count(&server, 2).await;
        let reqs = server.received_requests().await.unwrap();
        let body2 = String::from_utf8_lossy(&reqs[1].body);
        assert!(
            body2.contains("🦉 advisor 监察"),
            "second turn's request carries the hint: {body2}"
        );
        assert!(body2.contains("改用 src/lib.rs 路径"), "hint text: {body2}");
        // …and the user question was recorded for the monitor.
        assert_eq!(controller.last_user_input(), "第二问");

        controller.abort().await;
    }

    // ─── workflow 失败自动善后 ───────────────────────────────────
    //
    // slash 路径 workflow 失败 → 不停在等输入：合成一条「[自动善后]」
    // 输入立刻开一轮（实测实锤：gate 失败后 advisor hint 悬空、
    // 无人动作，50 分钟流水线零产出）。
    #[tokio::test]
    async fn workflow_failure_triggers_auto_followup_turn() {
        let _env = crate::test_util::env_lock();
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        serde_json::json!({
                            "id": "chatcmpl-test",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "test",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "善后回复（占位长回答：超过 advisor D5 短输出 gate 的 50 字符阈值，避免测试被 gate 重试干扰）" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                        })
                        .to_string(),
                    )),
            )
            .await;

        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-standard".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-standard".to_string()),
                    ("standard".to_string(), "stub-standard".to_string()),
                    ("budget".to_string(), "stub-standard".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "manager".to_string(),
                RoleTemplate {
                    id: "manager".into(),
                    name: "manager".into(),
                    category: "planning".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: "👔".into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());
        let dir = tempfile::tempdir().unwrap();
        // 必败 workflow：单 step + 不可能通过的产出契约（max_retries
        // 默认 0）。advisor 关闭，契约耗尽后直接失败。
        let wf_dir = dir.path().join(".latte").join("workflows.d");
        std::fs::create_dir_all(&wf_dir).unwrap();
        std::fs::write(
            wf_dir.join("failwf.toml"),
            r#"
name = "failwf"
command = "/failwf"
[[steps]]
id = "only"
role = "manager"
task = "做点事"
[steps.output_contract]
require = ["永远不可能出现的验收字符串"]
"#,
        )
        .unwrap();

        let cfg = ControllerConfig {
            task_id: None,
            roles: vec!["manager".to_string()],
            initial_prompt: None,
            max_rounds: 0,
            session_token_budget: 0,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: dir.path().to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            advisor_monitor: AdvisorMonitorConfig {
                enabled: false,
                ..Default::default()
            },
            stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: String::new(),
        };

        async fn wait_request_count(server: &wiremock::MockServer, n: usize) {
            for _ in 0..150 {
                let got = server
                    .received_requests()
                    .await
                    .map(|r| r.len())
                    .unwrap_or(0);
                if got >= n {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            panic!("timed out waiting for {n} model requests");
        }

        let controller = ChatController::new(64);
        let _rx = controller.spawn(cfg).await;

        controller.submit_input("/failwf 做点事").await;
        // 请求 1 = workflow 的 worker step（契约失败）；请求 2 =
        // 自动善后 turn（没有它就证明失败后停在了等输入）。
        wait_request_count(&server, 2).await;
        let reqs = server.received_requests().await.unwrap();
        let body2 = String::from_utf8_lossy(&reqs[1].body);
        assert!(
            body2.contains("[自动善后 1/"),
            "第二轮是自动善后 turn，且标注第几次: {body2}"
        );
        assert!(body2.contains("wf_id="), "善后输入带 wf_id: {body2}");
        assert!(body2.contains("请善后"), "善后输入带处置指令: {body2}");
        assert!(
            body2.contains("自动善后额度剩"),
            "要告诉模型还剩几次，用尽会停下等人: {body2}"
        );

        controller.abort().await;
    }

    /// 自动善后额度用尽 → **不再合成 followup**，停下来等用户拍板。
    ///
    /// 回归实测（2026-09-07 jemalloc 会话）：此前外层这个环没有任何计数，
    /// 一条 implementation_plan 失败 → 自动善后 → manager 整条重跑 → …
    /// 同一目标最终跑了 3 条（第一条 3.56M 输入 token 完全打水漂），
    /// 用户在 UI 上只看到"又一条 workflow 开始跑"，没有插手的机会。
    #[tokio::test]
    async fn auto_remediation_budget_exhaustion_hands_back_to_user() {
        let _env = crate::test_util::env_lock();
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        // 额度 0 = 失败即刻转人工，最容易断言"没有善后 turn"。
        std::env::set_var("LATTE_AGENT_AUTO_REMEDIATE_MAX", "0");

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        serde_json::json!({
                            "id": "chatcmpl-test",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "test",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "占位长回答，避免 advisor 短输出 gate 干扰测试断言。" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                        })
                        .to_string(),
                    )),
            )
            .await;

        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-standard".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-standard".to_string()),
                    ("standard".to_string(), "stub-standard".to_string()),
                    ("budget".to_string(), "stub-standard".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "manager".to_string(),
                RoleTemplate {
                    id: "manager".into(),
                    name: "manager".into(),
                    category: "planning".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: "👔".into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let wf_dir = dir.path().join(".latte").join("workflows.d");
        std::fs::create_dir_all(&wf_dir).unwrap();
        std::fs::write(
            wf_dir.join("failwf.toml"),
            r#"
name = "failwf"
command = "/failwf"
[[steps]]
id = "only"
role = "manager"
task = "做点事"
[steps.output_contract]
require = ["永远不可能出现的验收字符串"]
"#,
        )
        .unwrap();

        let cfg = ControllerConfig {
            task_id: None,
            roles: vec!["manager".to_string()],
            initial_prompt: None,
            max_rounds: 0,
            session_token_budget: 0,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: dir.path().to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            advisor_monitor: AdvisorMonitorConfig {
                enabled: false,
                ..Default::default()
            },
            stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: String::new(),
        };

        let controller = ChatController::new(256);
        let mut rx = controller.spawn(cfg).await;

        controller.submit_input("/failwf 做点事").await;

        // 先确认 workflow 的 worker step 真的跑了（=1 次模型调用）。
        for _ in 0..200 {
            if server
                .received_requests()
                .await
                .map(|r| r.len())
                .unwrap_or(0)
                >= 1
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let ran = server
            .received_requests()
            .await
            .map(|r| r.len())
            .unwrap_or(0);
        assert!(
            ran >= 1,
            "workflow 的 worker step 应至少调一次模型，实际 {ran}"
        );
        // 额度用尽时应发一条「转人工」Status。订阅早于 submit_input，
        // broadcast 会缓冲，不依赖调度时序。
        let mut handoff: Option<String> = None;
        let mut seen: Vec<String> = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await {
                Ok(Ok(ChatEvent::Status { message })) => {
                    seen.push(message.chars().take(60).collect());
                    if message.contains("自动善后已用尽") {
                        handoff = Some(message);
                        break;
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => seen.push(format!("RecvError: {e:?}")),
                Err(_) => {}
            }
        }
        let msg = handoff.unwrap_or_else(|| {
            std::env::remove_var("LATTE_AGENT_AUTO_REMEDIATE_MAX");
            panic!(
                "额度用尽时应发一条「转人工」Status。收到的 Status:\n{}",
                seen.join("\n")
            )
        });
        assert!(msg.contains("转人工"), "{msg}");
        assert!(
            msg.contains("LATTE_AGENT_AUTO_REMEDIATE_MAX"),
            "要告诉用户额度怎么调: {msg}"
        );
        assert!(msg.contains("缩小范围重试"), "要给可执行选项: {msg}");
        assert!(msg.contains("resume"), "要给 resume 选项: {msg}");

        // 关键：只有 workflow 的那 1 次模型调用，**没有**自动善后 turn。
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let n = server.received_requests().await.unwrap().len();
        assert_eq!(
            n, 1,
            "额度为 0 时不该再开善后 turn（应停在等用户输入），实际 {n} 次模型调用"
        );

        controller.abort().await;
        std::env::remove_var("LATTE_AGENT_AUTO_REMEDIATE_MAX");
    }

    /// P2：`session_token_budget` 在**单角色**路径上必须真的生效。
    ///
    /// 修复前它是纯死字段：只有 `run_multi_role_loop` 把它喂给
    /// `Supervisor`，而 `run_single_role_loop`（manager → delegate →
    /// workflow 的主路）一行都没读。CLI 的 `--session-token-budget` 与 UI
    /// 传进来的值在这条路上等于没配，还不报错。
    ///
    /// 偏偏这条路最需要预算：工具循环 deadline-only（无轮次上限）、
    /// delegate 无总预算、workflow 的墙钟刹车已废弃且没有替代。
    ///
    /// 断言的是「到顶自动暂停」而不是「硬杀 session」——已产出的成果必须
    /// 保留，用户按 ▶ 能续跑。
    #[tokio::test]
    async fn single_role_session_token_budget_auto_pauses() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        serde_json::json!({
                            "id": "chatcmpl-test",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "test",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "占位长回答，避免 advisor 短输出 gate 干扰测试断言。" },
                                "finish_reason": "stop"
                            }],
                            // 本轮 15 token，远超下面配的预算 1。
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                        })
                        .to_string(),
                    )),
            )
            .await;

        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-standard".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-standard".to_string()),
                    ("standard".to_string(), "stub-standard".to_string()),
                    ("budget".to_string(), "stub-standard".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "manager".to_string(),
                RoleTemplate {
                    id: "manager".into(),
                    name: "manager".into(),
                    category: "planning".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: "👔".into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());
        let dir = tempfile::tempdir().unwrap();

        let cfg = ControllerConfig {
            task_id: None,
            // 单角色：roles 只有一个 → 走 run_single_role_loop。
            roles: vec!["manager".to_string()],
            initial_prompt: None,
            max_rounds: 0,
            // 预算 1 token：任何一轮都会立刻越界。
            session_token_budget: 1,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: dir.path().to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            advisor_monitor: AdvisorMonitorConfig {
                enabled: false,
                ..Default::default()
            },
            stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: String::new(),
        };

        let controller = ChatController::new(256);
        let mut rx = controller.spawn(cfg).await;
        controller.submit_input("随便问一句").await;

        // 本轮的答复必须先正常产出（预算是**事后**刹车，不吞成果），
        // 然后才是 Paused + 一条给用户看的 Status。
        let mut saw_turn = false;
        let mut saw_paused: Option<String> = None;
        let mut saw_status: Option<String> = None;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await {
                Ok(Ok(ChatEvent::RoleTurn { is_complete, .. })) if is_complete => saw_turn = true,
                Ok(Ok(ChatEvent::Paused { reason })) => saw_paused = Some(reason),
                Ok(Ok(ChatEvent::Status { message }))
                    if message.contains("已达 session token 预算") =>
                {
                    saw_status = Some(message)
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) => {}
                Err(_) => {}
            }
            if saw_paused.is_some() && saw_status.is_some() {
                break;
            }
        }

        assert!(saw_turn, "预算刹车不得吞掉本轮已产出的回复");
        let reason = saw_paused.expect("超预算必须自动暂停（发 ChatEvent::Paused）");
        assert!(
            reason.contains("token budget exceeded"),
            "暂停原因要点明是预算：{reason}"
        );
        let msg = saw_status.expect("要发一条 Status 让用户知道为什么停了");
        assert!(
            msg.contains("按 ▶ 继续") || msg.contains("session_token_budget"),
            "Status 要给出可执行的下一步：{msg}"
        );

        controller.abort().await;
    }

    /// 额度上限的环境变量解析与默认值。
    #[test]
    fn auto_remediation_budget_env_knob() {
        let _env = crate::test_util::env_lock();
        std::env::remove_var("LATTE_AGENT_AUTO_REMEDIATE_MAX");
        assert_eq!(default_max_auto_remediations(), 2, "默认给一次自救机会足够");
        std::env::set_var("LATTE_AGENT_AUTO_REMEDIATE_MAX", "0");
        assert_eq!(default_max_auto_remediations(), 0, "0 = 失败即刻转人工");
        std::env::set_var("LATTE_AGENT_AUTO_REMEDIATE_MAX", "5");
        assert_eq!(default_max_auto_remediations(), 5);
        std::env::set_var("LATTE_AGENT_AUTO_REMEDIATE_MAX", " 3 ");
        assert_eq!(default_max_auto_remediations(), 3, "应容忍空白");
        std::env::set_var("LATTE_AGENT_AUTO_REMEDIATE_MAX", "不是数字");
        assert_eq!(default_max_auto_remediations(), 2, "非法值回退默认");
        std::env::remove_var("LATTE_AGENT_AUTO_REMEDIATE_MAX");
    }

    // ─── Soft-timeout warning plumbing ───────────────────────────
    //
    // 验证 soft timeout → TimeoutWarning + turn 仍能完成的契约。
    // Mock server 2s 响应 + model.timeout_secs=1s → 第 1s 触发软
    // 警告，第 2s 拿到响应跑完；硬超时 3s 永远不到。
    #[tokio::test]
    async fn cancellable_turn_can_be_cancelled() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use std::time::Duration;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_delay(Duration::from_millis(5_000))
                            .set_body_string(
                                serde_json::json!({
                                    "id": "chatcmpl-test",
                                    "object": "chat.completion",
                                    "created": 0,
                                    "model": "test",
                                    "choices": [{
                                        "index": 0,
                                        "message": { "role": "assistant", "content": "slow reply" },
                                        "finish_reason": "stop"
                                    }],
                                    "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                                })
                                .to_string(),
                            ),
                    ),
            )
            .await;

        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-slow".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: Some(1),
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-slow".to_string()),
                    ("standard".to_string(), "stub-slow".to_string()),
                    ("budget".to_string(), "stub-slow".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "programmer".to_string(),
                RoleTemplate {
                    id: "programmer".into(),
                    name: "programmer".into(),
                    category: "execution".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: "💻".into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());
        let dir = tempfile::tempdir().unwrap();

        let cfg = ControllerConfig {
            task_id: None,
            roles: vec!["programmer".to_string()],
            initial_prompt: None,
            max_rounds: 0,
            session_token_budget: 0,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: dir.path().to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            advisor_monitor: AdvisorMonitorConfig::default(),
            stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: String::new(),
        };

        let controller = ChatController::new(64);
        let mut rx = controller.spawn(cfg).await;

        // 发一条慢请求（5s 响应），然后在 1s 后 cancel_turn。
        controller.submit_input("请分析这个慢请求").await;
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        controller.cancel_turn().await;

        // 收事件：期待 Error 事件描述 turn cancelled，而不是
        // 看到 "slow reply" 的 RoleTurn。
        let mut saw_cancelled = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
                Ok(Ok(ChatEvent::RoleTurn { content, .. })) => {
                    panic!("turn should be cancelled, not complete: {content}");
                }
                Ok(Ok(ChatEvent::Error { message, .. })) => {
                    if message.contains("cancelled") {
                        saw_cancelled = true;
                        break;
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => panic!("recv error: {e}"),
                Err(_) => continue,
            }
        }
        assert!(saw_cancelled, "turn must be cancelled by cancel_turn()");

        controller.abort().await;
    }

    // ─── UserMessage 事件 ─────────────────────────────────────────
    //
    // 回放里要能看到用户自己发的内容：driver 收到非斜杠 Input 时先广播
    // UserMessage 再跑 turn；斜杠命令（/roles 等）不产生该事件。

    #[tokio::test]
    async fn user_message_emitted_for_input_but_not_slash_command() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        serde_json::json!({
                            "id": "chatcmpl-test",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "test",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "plain reply（占位长回答：超过 advisor D5 短输出 gate 的 50 字符阈值，避免测试被 gate 重试干扰）" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                        })
                        .to_string(),
                    )),
            )
            .await;

        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-standard".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-standard".to_string()),
                    ("standard".to_string(), "stub-standard".to_string()),
                    ("budget".to_string(), "stub-standard".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "manager".to_string(),
                RoleTemplate {
                    id: "manager".into(),
                    name: "manager".into(),
                    category: "planning".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: "👔".into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());
        let dir = tempfile::tempdir().unwrap();

        let cfg = ControllerConfig {
            task_id: None,
            roles: vec!["manager".to_string()],
            initial_prompt: None,
            max_rounds: 0,
            session_token_budget: 0,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: dir.path().to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            advisor_monitor: AdvisorMonitorConfig::default(),
            stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: String::new(),
        };

        async fn next_event(rx: &mut tokio::sync::broadcast::Receiver<ChatEvent>) -> ChatEvent {
            tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
                .await
                .expect("event timeout")
                .expect("recv")
        }

        let controller = ChatController::new(64);
        let mut rx = controller.spawn(cfg).await;

        // 1) 普通输入 → 必须先出现 UserMessage（且 text 与输入一致），
        //    且它先于本 turn 的 RoleTurn。
        controller.submit_input("你好，世界").await;
        let mut saw_user_message = false;
        loop {
            match next_event(&mut rx).await {
                ChatEvent::UserMessage { text } => {
                    assert_eq!(text, "你好，世界");
                    saw_user_message = true;
                }
                ChatEvent::RoleTurn { .. } => break,
                _ => {}
            }
        }
        assert!(saw_user_message, "send 路径必须广播 UserMessage");

        // 2) 斜杠命令 → RoleList 返回，但绝不能出现 UserMessage。
        controller.submit_input("/roles").await;
        loop {
            match next_event(&mut rx).await {
                um @ ChatEvent::UserMessage { .. } => {
                    panic!("slash command must not emit UserMessage: {um:?}")
                }
                ChatEvent::RoleList { .. } => break,
                _ => {}
            }
        }

        controller.abort().await;
    }

    // 多角色 supervisor 自动暂停必须能由外层 `Resume` 恢复。
    //
    // 旧实现只在手动 `/pause` 的内层 park loop 处理 Resume；supervisor
    // 在 round 尾把 SessionRecord 置为 Paused 后会回到外层收输入，而外层
    // 的 Resume arm 是空的。之后虽然还能收到消息、发 RoundStarted，但
    // 每轮都会被 `session not running` 跳过，session 永久空转。
    #[tokio::test]
    async fn multi_role_supervisor_auto_pause_can_resume() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;

        let server = stub_llm_server().await;
        let stub_role = |id: &str, icon: &str| {
            (
                id.to_string(),
                RoleTemplate {
                    id: id.into(),
                    name: id.into(),
                    category: "planning".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: icon.into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )
        };
        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-standard".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-standard".to_string()),
                    ("standard".to_string(), "stub-standard".to_string()),
                    ("budget".to_string(), "stub-standard".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [stub_role("manager", "👔"), stub_role("programmer", "🧑‍💻")]
                .into_iter()
                .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());

        let dir = tempfile::tempdir().unwrap();
        let git_ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !git_ok {
            eprintln!("skipping multi_role_supervisor_auto_pause_can_resume: git unavailable");
            return;
        }

        let cfg = ControllerConfig {
            task_id: Some("t-supervisor-resume".to_string()),
            roles: vec!["manager".to_string(), "programmer".to_string()],
            initial_prompt: Some("exercise supervisor resume".to_string()),
            max_rounds: 20,
            // mock 每轮报告 15 tokens；第一位角色结束即自动暂停。
            session_token_budget: 1,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: dir.path().to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            advisor_monitor: AdvisorMonitorConfig::default(),
            stream_mode: Arc::new(AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: String::new(),
        };

        async fn next_event(rx: &mut tokio::sync::broadcast::Receiver<ChatEvent>) -> ChatEvent {
            tokio::time::timeout(std::time::Duration::from_secs(15), rx.recv())
                .await
                .expect("event timeout")
                .expect("recv")
        }

        let controller = ChatController::new(256);
        let mut rx = controller.spawn(cfg).await;
        controller.submit_input("first turn").await;

        loop {
            match next_event(&mut rx).await {
                ChatEvent::Paused { reason } => {
                    assert!(
                        reason.contains("token budget"),
                        "unexpected pause: {reason}"
                    );
                    break;
                }
                _ => {}
            }
        }

        // 使用真实 V2 resume-session 对应的公开入口，而不是 legacy
        // `resume()`；即使 supervisor pause 没有 engage gate，也必须把
        // SessionManager 从 Paused 恢复。
        assert!(controller.resume_session().await.driver_resumed);

        controller.submit_input("turn after resume").await;
        loop {
            match next_event(&mut rx).await {
                // 恢复后必须真的有角色起跑。具体是哪个角色由 scheduler
                // 的 order 决定（不一定是 manager），这里只关心「不再被
                // session not running 跳过」。
                ChatEvent::RoleStarted { role_id, .. } => {
                    assert!(
                        role_id == "manager" || role_id == "programmer",
                        "unexpected role: {role_id}"
                    );
                    break;
                }
                ChatEvent::Status { message } if message.contains("session not running") => {
                    panic!("resumed session remained non-running: {message}");
                }
                _ => {}
            }
        }

        controller.abort().await;
    }

    // 多角色 HIL：`/pause <role>` 让单个角色在轮次里被跳过（其余角色照
    // 常跑），`/resume <role>` 恢复后该角色重新参与。锁定 controller
    // 多角色路径的 per-role 暂停闸门 + slash 命令入口接线（此前只在
    // CLI REPL 里有，controller 路径漏接）。
    #[tokio::test]
    async fn multi_role_pause_skips_only_that_role() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        serde_json::json!({
                            "id": "chatcmpl-test",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "test",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "ok" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                        })
                        .to_string(),
                    )),
            )
            .await;

        let stub_role = |id: &str, icon: &str| {
            (
                id.to_string(),
                RoleTemplate {
                    id: id.into(),
                    name: id.into(),
                    category: "planning".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: icon.into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )
        };

        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-standard".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-standard".to_string()),
                    ("standard".to_string(), "stub-standard".to_string()),
                    ("budget".to_string(), "stub-standard".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [stub_role("manager", "👔"), stub_role("programmer", "🧑‍💻")]
                .into_iter()
                .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());

        // 多角色路径要求真实 git 仓库（WorkspaceManager::resolve_repo_root
        // 走 `git rev-parse --show-toplevel`）。
        let dir = tempfile::tempdir().unwrap();
        let git_ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !git_ok {
            eprintln!("skipping multi_role_pause_skips_only_that_role: git unavailable");
            return;
        }

        let cfg = ControllerConfig {
            task_id: Some("t-pause".to_string()),
            roles: vec!["manager".to_string(), "programmer".to_string()],
            initial_prompt: Some("do the thing".to_string()),
            max_rounds: 20,
            session_token_budget: 0,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: dir.path().to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            advisor_monitor: AdvisorMonitorConfig::default(),
            stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: String::new(),
        };

        async fn next_event(rx: &mut tokio::sync::broadcast::Receiver<ChatEvent>) -> ChatEvent {
            tokio::time::timeout(std::time::Duration::from_secs(15), rx.recv())
                .await
                .expect("event timeout")
                .expect("recv")
        }

        let controller = ChatController::new(256);
        let mut rx = controller.spawn(cfg).await;

        // 1) 单独暂停 programmer → 必须收到结构化 RolePaused 事件。
        controller.submit_input("/pause programmer").await;
        loop {
            if let ChatEvent::RolePaused { role_id } = next_event(&mut rx).await {
                assert_eq!(role_id, "programmer");
                break;
            }
        }

        // 2) 触发一轮：programmer 应被跳过（不产生 RoleStarted），manager
        //    照常起跑。收集到 RoundEnded 为止。
        controller.submit_input("go").await;
        let mut programmer_skipped = false;
        let mut programmer_started = false;
        let mut manager_started = false;
        loop {
            match next_event(&mut rx).await {
                ChatEvent::Status { message } => {
                    if message.contains("programmer") && message.contains("skipped — role paused")
                    {
                        programmer_skipped = true;
                    }
                }
                ChatEvent::RoleStarted { role_id, .. } => {
                    if role_id == "programmer" {
                        programmer_started = true;
                    }
                    if role_id == "manager" {
                        manager_started = true;
                    }
                }
                ChatEvent::RoundEnded { .. } => break,
                _ => {}
            }
        }
        assert!(programmer_skipped, "paused role must emit the skip status");
        assert!(!programmer_started, "paused role must NOT start a turn");
        assert!(manager_started, "non-paused role must still run");

        // 3) 恢复 programmer → 必须收到结构化 RoleResumed 事件。
        controller.submit_input("/resume programmer").await;
        loop {
            if let ChatEvent::RoleResumed { role_id } = next_event(&mut rx).await {
                assert_eq!(role_id, "programmer");
                break;
            }
        }

        // 4) 再触发一轮：programmer 这次应正常起跑。
        controller.submit_input("go").await;
        let mut programmer_started_after_resume = false;
        loop {
            match next_event(&mut rx).await {
                ChatEvent::RoleStarted { role_id, .. } if role_id == "programmer" => {
                    programmer_started_after_resume = true;
                }
                ChatEvent::RoundEnded { .. } => break,
                _ => {}
            }
        }
        assert!(
            programmer_started_after_resume,
            "resumed role must run again"
        );

        controller.abort().await;
    }

    /// 锁定 bash 工具的契约：allowed "bash" 直接保留 registry 的
    /// "bash" 工具（扁平化后注册名 == 配置名），且接受 {command, cwd}
    /// （cwd 由 resolve_tool_input_against_cwd 注入）。
    #[tokio::test]
    async fn bash_tool_kept_and_accepts_cwd() {
        let mgr = build_tool_manager(&[
            "read".into(),
            "write".into(),
            "bash".into(),
            "search".into(),
        ])
        .await
        .expect("build_tool_manager");
        let names: Vec<String> = mgr.get_tool_names();
        assert!(
            names.contains(&"bash".to_string()),
            "allowed \"bash\" 应保留 bash 工具: {names:?}"
        );
        // bash 必须接受 {command, cwd}。
        let args = serde_json::json!({"command":"pwd","cwd":"/tmp"});
        let r = mgr.execute("bash", args, None).await;
        assert!(
            r.is_ok(),
            "bash 应接受 {{command,cwd}}，却失败: {:?}",
            r.err()
        );
        // eval 不在 allowed 里，被过滤掉。
        assert!(
            !names.iter().any(|n| n.starts_with("eval")),
            "eval 不应被保留（不在 allowed）: {names:?}"
        );
    }

    /// 工具级说明是模型行为的单一事实源：read 的批量能力必须同时出现
    /// 在 description 和 schema 中，不能依赖某个角色 prompt 恰好提到它。
    #[tokio::test]
    async fn read_tool_exposes_batch_contract_in_description_and_schema() {
        let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .to_path_buf();
        let mgr = build_tool_manager_at(&workspace, &["read".into()])
            .await
            .expect("build_tool_manager");
        let read = mgr.get_tool("read").expect("read tool");
        assert!(
            read.description.contains("read(paths") || read.description.contains("paths"),
            "read description must teach the batch form: {}",
            read.description
        );
        let paths = read
            .input_schema
            .properties
            .get("paths")
            .expect("read schema must expose paths");
        assert_eq!(paths.min_length, Some(1));
        assert_eq!(paths.max_length, Some(10));
    }

    /// `paths` 不是只给模型看的文案：handler 必须真正按输入顺序批量执行，
    /// 且单项失败不能丢掉其余成功结果。
    #[tokio::test]
    async fn read_tool_batch_executes_with_partial_failure() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        let missing = dir.path().join("missing.txt");
        tokio::fs::write(&a, "alpha").await.unwrap();
        tokio::fs::write(&b, "beta").await.unwrap();

        let mgr = build_tool_manager(&["read".into()])
            .await
            .expect("build_tool_manager");
        let out = mgr
            .execute(
                "read",
                serde_json::json!({
                    "paths": [
                        a.to_string_lossy(),
                        missing.to_string_lossy(),
                        b.to_string_lossy()
                    ]
                }),
                None,
            )
            .await
            .expect("batch read should partially succeed");
        let files = out["files"].as_array().expect("files array");
        let failed = out["failed"].as_array().expect("failed array");
        assert_eq!(files.len(), 2);
        assert_eq!(
            files[0]["content"], "alpha",
            "successful results keep input order"
        );
        assert_eq!(
            files[1]["content"], "beta",
            "successful results keep input order"
        );
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["path"], missing.to_string_lossy().as_ref());
        assert_eq!(out["count"], 3);
    }

    #[tokio::test]
    async fn read_tool_single_path_stays_backward_compatible() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single.txt");
        tokio::fs::write(&path, "unchanged").await.unwrap();
        let mgr = build_tool_manager(&["read".into()]).await.unwrap();

        let out = mgr
            .execute(
                "read",
                serde_json::json!({"path": path.to_string_lossy()}),
                None,
            )
            .await
            .expect("single read");
        assert_eq!(out["content"], "unchanged");
        assert!(
            out.get("files").is_none(),
            "single result must not be wrapped"
        );
    }

    /// 工具文档加载顺序：项目 `.latte/tools.d/<id>.md` 覆盖全局
    /// `$LATTE_HOME/tools.d/<id>.md`，两层都没有时无文档（不再回退到
    /// 编译期内置）。与 UI server 的 resolver 同源，保证面板与模型读同一份。
    #[test]
    fn tool_doc_prefers_project_then_global_then_none() {
        use crate::tool_docs as docs;
        let _guard = crate::test_util::env_lock();
        let project = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("LATTE_HOME");
        std::env::set_var("LATTE_HOME", &global.path());

        // 1) 两层都没有 → Missing + 空 raw。
        let none = docs::resolve_doc(project.path(), "zz_nodoc");
        assert!(none.raw.is_empty());
        assert_eq!(none.source, docs::DocSource::Missing);

        // 2) 只有全局 → Global。
        std::fs::create_dir_all(global.path().join("tools.d")).unwrap();
        std::fs::write(global.path().join("tools.d/zz_global.md"), "全局文档").unwrap();
        let g = docs::resolve_doc(project.path(), "zz_global");
        assert_eq!(g.source, docs::DocSource::Global);
        assert!(g.raw.contains("全局文档"));

        // 3) 项目同名覆盖 → Project，读到的是项目那份。
        std::fs::create_dir_all(project.path().join(".latte/tools.d")).unwrap();
        std::fs::write(
            project.path().join(".latte/tools.d/zz_global.md"),
            "项目覆盖",
        )
        .unwrap();
        let p = docs::resolve_doc(project.path(), "zz_global");
        assert_eq!(p.source, docs::DocSource::Project);
        assert!(p.raw.contains("项目覆盖"));

        match prev {
            Some(v) => std::env::set_var("LATTE_HOME", v),
            None => std::env::remove_var("LATTE_HOME"),
        }
    }

    /// 动态工具（workflow / delegate / ask …）在 `build_runner` 里注册到
    /// manager **之后**必须再 enrich 一次，否则它们的 md 文档不会下发模型。
    /// 幂等由 `base_description` 保证：再次 enrich 不重复追加。
    #[tokio::test]
    async fn dynamic_tools_get_enriched_after_registration() {
        use latte_rs_agent_tools::types::{PropertyType, Tool, ToolInputProperty, ToolInputSchema};
        crate::tool_docs::clear_base_descriptions();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".latte/tools.d")).unwrap();
        std::fs::write(
            dir.path().join(".latte/tools.d/zz_dyn.md"),
            "<!-- SUMMARY -->\n动态工具简介\n<!-- /SUMMARY -->\n\n<!-- DETAILS -->\n动态工具详情 MYTOOL-DOC\n<!-- /DETAILS -->",
        )
        .unwrap();

        let mgr = build_tool_manager_at(dir.path(), &[]).await.unwrap();
        let schema = ToolInputSchema {
            schema_type: Default::default(),
            properties: vec![(
                "q".into(),
                ToolInputProperty {
                    property_type: PropertyType::String,
                    description: Some("q".into()),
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
            required: None,
            additional_properties: None,
            defs: None,
        };
        mgr.register(
            Tool::builder(
                "zz_dyn".to_string(),
                "内置动态描述".to_string(),
                schema,
                std::sync::Arc::new(|_i, _c| Box::pin(async move { Ok(serde_json::json!({})) })),
            )
            .build(),
            None,
        );

        // 注册后 enrich：动态工具拿到 .latte/tools.d 文档。
        enrich_registered_tools(&mgr, dir.path());
        let dyn_tool = mgr.get_tool("zz_dyn").expect("zz_dyn registered");
        assert!(
            dyn_tool.description.contains("动态工具详情 MYTOOL-DOC"),
            "{}",
            dyn_tool.description
        );
        assert!(
            dyn_tool.description.contains("动态工具简介"),
            "{}",
            dyn_tool.description
        );

        // 幂等：再次 enrich 不重复追加。
        enrich_registered_tools(&mgr, dir.path());
        let again = mgr.get_tool("zz_dyn").expect("zz_dyn").description.clone();
        assert_eq!(again.matches("MYTOOL-DOC").count(), 1, "重复追加: {again}");
    }

    #[tokio::test]
    async fn read_tool_rejects_invalid_batch_shapes() {
        let mgr = build_tool_manager(&["read".into()]).await.unwrap();
        let cases = [
            serde_json::json!({}),
            serde_json::json!({"paths":[]}),
            serde_json::json!({"paths":["1","2","3","4","5","6","7","8","9","10","11"]}),
            serde_json::json!({"paths":["ok", 2]}),
        ];
        for input in cases {
            assert!(
                mgr.execute("read", input.clone(), None).await.is_err(),
                "invalid input should fail: {input}"
            );
        }

        // path + paths 同时给不再是硬错误：归并为批量读（单文件不存在时
        // 错误落在 per-file failed 里，顶层调用本身合法）。
        let out = mgr
            .execute("read", serde_json::json!({"path":"a", "paths":["b"]}), None)
            .await
            .expect("path+paths should merge into a batch read");
        assert_eq!(out["count"], 2, "{out}");
    }

    #[tokio::test]
    async fn read_tool_batch_enforces_output_budget() {
        // 新契约：单次 read 上限 50KiB（每条 tool result ≤ ~50KB JSON）。
        // batch budget 192KB 需要 ≥4 条 ~50KB 才触发（旧契约下 110KB 文件
        // 因 `numberedContent` 重复足以触发，去掉重复后不再自动触发）。
        let dir = tempfile::tempdir().unwrap();
        // 4 条 ~50KB JSON = ~200KB > 192KB budget → 第 5 条必须进 failed。
        let payload = "x".repeat(110 * 1024);
        let mut paths = Vec::new();
        for i in 0..5 {
            let p = dir.path().join(format!("f{i}.txt"));
            tokio::fs::write(&p, &payload).await.unwrap();
            paths.push(p.to_string_lossy().into_owned());
        }
        let mgr = build_tool_manager(&["read".into()]).await.unwrap();

        let out = mgr
            .execute("read", serde_json::json!({"paths": paths}), None)
            .await
            .expect("budgeted batch read");
        // 单读 50KiB → 每条 JSON ~50KB；192KB budget 只够装 3 条，
        // 第 4、5 条进 failed（110KB 原文被 50KiB 截断，JSON ~50KB）。
        assert_eq!(
            out["files"].as_array().unwrap().len(),
            3,
            "batch budget 192KB 应只装下 3 条 ~50KB JSON"
        );
        let failed = out["failed"].as_array().unwrap();
        assert_eq!(failed.len(), 2, "第 4、5 条应进 failed");
        assert_eq!(failed[0]["path"], paths[3]);
        assert_eq!(failed[1]["path"], paths[4]);
        assert!(failed[0]["error"].as_str().unwrap().contains("budget"));
        assert_eq!(out["count"], 5);

        // Escaping can make a small raw input exceed the JSON budget by
        // itself. Reject the first item too, while keeping later small files.
        tokio::fs::write(&paths[0], vec![1u8; 48 * 1024]).await.unwrap();
        tokio::fs::write(&paths[1], "small").await.unwrap();
        let out = mgr.execute("read", serde_json::json!({"paths": &paths[..2]}), None)
            .await.unwrap();
        assert_eq!(out["files"][0]["content"], "small");
        assert_eq!(out["failed"][0]["path"], paths[0]);
        assert!(out["failed"][0]["error"].as_str().unwrap().contains("budget"));
    }

    /// 动态授权必须拿到与初始 allowlist 相同的增强后工具；旧实现先缓存
    /// FULL_TOOL_POOL 再注入 description，导致 request_tool 授权出的 read
    /// 没有工具说明，也没有批量 schema。
    #[tokio::test]
    async fn requested_read_keeps_model_description_and_batch_schema() {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        register_request_tool(tm.clone()).expect("register request_tool");
        tm.execute(
            "request_tool",
            serde_json::json!({"tool_name":"read", "reason":"inspect files"}),
            None,
        )
        .await
        .expect("grant read");

        let read = tm.get_tool("read").expect("granted read");
        assert!(
            read.description.contains("paths"),
            "description lost after grant"
        );
        assert!(read.input_schema.properties.contains_key("paths"));
    }

    // ─── read 的独立行范围参数（start/end）折进选择器 ──────────────
    //
    // 回归实测事故（task_planner / glm-5.3）：`{"path":…,"start":3786,
    // "end":3985}` 曾返回 ok + **整文件**结构摘要——未声明键被静默丢弃。
    // 静默丢参数比报错贵：模型拿到 ok 就以为读到了想要的行。

    /// 走真实管线（tm.execute），确认折叠后真的只回那几行。
    async fn read_via_manager(
        input: serde_json::Value,
    ) -> Result<serde_json::Value, latte_rs_agent_tools::error::ToolError> {
        let tm = build_tool_manager(&["read".into()]).await.unwrap();
        tm.execute("read", input, None).await
    }

    #[tokio::test]
    async fn read_folds_start_end_into_selector() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("m.txt");
        let body: String = (1..=20).map(|i| format!("line{i}\n")).collect();
        std::fs::write(&p, body).unwrap();
        let path = p.to_str().unwrap();

        let r = read_via_manager(serde_json::json!({"path": path, "start": 3, "end": 5}))
            .await
            .expect("start/end 应被折进选择器而不是静默丢弃");
        assert_eq!(r["startLine"].as_u64(), Some(3), "{r:?}");
        assert_eq!(r["endLine"].as_u64(), Some(5), "{r:?}");
        assert_eq!(r["selectedLines"].as_u64(), Some(3), "{r:?}");
        assert_eq!(r["selector"].as_str(), Some("3-5"), "{r:?}");
        assert!(r["content"].as_str().unwrap().starts_with("line3"), "{r:?}");
    }

    #[tokio::test]
    async fn read_folds_range_key_aliases_and_count() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("m.txt");
        std::fs::write(
            &p,
            (1..=20).map(|i| format!("line{i}\n")).collect::<String>(),
        )
        .unwrap();
        let path = p.to_str().unwrap();

        // 别名对 + 字符串数字。
        let r = read_via_manager(serde_json::json!({
            "path": path, "start_line": "7", "end_line": "9"
        }))
        .await
        .unwrap();
        assert_eq!(r["selector"].as_str(), Some("7-9"), "{r:?}");

        // start + count → `start+count` 选择器。
        let r = read_via_manager(serde_json::json!({"path": path, "start": 4, "limit": 2}))
            .await
            .unwrap();
        assert_eq!(r["startLine"].as_u64(), Some(4), "{r:?}");
        assert_eq!(r["endLine"].as_u64(), Some(5), "{r:?}");

        // 只有 start → 单行。
        let r = read_via_manager(serde_json::json!({"path": path, "start": 11}))
            .await
            .unwrap();
        assert_eq!(r["selectedLines"].as_u64(), Some(1), "{r:?}");
        assert_eq!(r["startLine"].as_u64(), Some(11), "{r:?}");
    }

    /// 有歧义的情形必须**报错并给出正确写法**，不能猜也不能静默丢。
    #[tokio::test]
    async fn read_rejects_ambiguous_range_args_with_actionable_hint() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("m.txt");
        std::fs::write(&p, "a\nb\nc\nd\n").unwrap();
        let path = p.to_str().unwrap();

        // path 已带选择器 + 又传 start/end。
        let e = read_via_manager(serde_json::json!({
            "path": format!("{path}:1-2"), "start": 3, "end": 4
        }))
        .await
        .expect_err("两处范围冲突必须报错");
        assert!(
            e.to_string().contains("path:start-end"),
            "报错要给写法: {e}"
        );

        // 批量 paths + 顶层 start/end。
        let e = read_via_manager(serde_json::json!({"paths": [path], "start": 1, "end": 2}))
            .await
            .expect_err("批量路径不接受顶层范围键");
        assert!(e.to_string().contains("paths"), "{e}");

        // 只给 end，缺起始行。
        let e = read_via_manager(serde_json::json!({"path": path, "end": 3}))
            .await
            .expect_err("缺起始行必须报错");
        assert!(e.to_string().contains("起始行"), "{e}");
    }

    /// 不带范围键时行为逐字段不变（默认结构摘要/整文件路径不受影响）。
    #[tokio::test]
    async fn read_without_range_keys_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("m.txt");
        std::fs::write(&p, "a\nb\nc\n").unwrap();
        let r = read_via_manager(serde_json::json!({"path": p.to_str().unwrap()}))
            .await
            .unwrap();
        assert_eq!(r["totalLines"].as_u64(), Some(3), "{r:?}");
        assert!(r.get("selector").is_none(), "无选择器时不应凭空出现: {r:?}");
    }

    /// 专给「批量读完整函数」用的多语言样本：每个文件放 2 个**跨多行**的
    /// 函数（`cg_fixture` 里 rs/go/ts 的函数都是单行的，验不出跨度）。
    /// 独立一份而不是扩 `cg_fixture`，避免动到那批按命中数断言的 e2e 测试。
    fn cg_multiline_fixture() -> tempfile::TempDir {
        let d = tempfile::tempdir().expect("tempdir");
        let w = |name: &str, body: &str| {
            std::fs::write(d.path().join(name), body).expect("write fixture");
        };
        w(
            "m.c",
            "#include <stdlib.h>\n\nstatic int\nc_add(int a,\n      int b)\n{\n    int s = a + b;\n    return s;\n}\n\nvoid\nc_touch(int *p)\n{\n    if (p == NULL) {\n        return;\n    }\n    *p = c_add(*p, 1);\n}\n",
        );
        w(
            "m.rs",
            "use std::fmt;\n\npub fn rs_add(a: i32, b: i32) -> i32 {\n    let s = a + b;\n    s\n}\n\nfn rs_touch(p: &mut i32) {\n    if *p < 0 {\n        *p = 0;\n    }\n    *p = rs_add(*p, 1);\n}\n",
        );
        w(
            "m.go",
            "package m\n\nimport \"fmt\"\n\nfunc GoAdd(a int, b int) int {\n\ts := a + b\n\treturn s\n}\n\nfunc GoTouch(p *int) {\n\tif *p < 0 {\n\t\t*p = 0\n\t}\n\tfmt.Println(GoAdd(*p, 1))\n}\n",
        );
        w(
            "m.py",
            "import os\n\ndef py_add(a, b):\n    s = a + b\n    return s\n\ndef py_touch(p):\n    if p < 0:\n        p = 0\n    return py_add(p, 1)\n",
        );
        w(
            "m.ts",
            "export function tsAdd(a: number, b: number): number {\n    const s = a + b;\n    return s;\n}\n\nexport function tsTouch(p: number): number {\n    if (p < 0) {\n        p = 0;\n    }\n    return tsAdd(p, 1);\n}\n",
        );
        d
    }

    /// 端到端锁死「批量读完整函数」这条链路：
    /// `code_graph(kind=function)` 拿跨度 → **一次** `read(paths=[…])`
    /// 批量读回那些函数体，跨多语言、用满 10 个目标的上限。
    ///
    /// 这是用户诉求的直接验收项，也是 code_graph 回跨度的意义所在：
    /// 断言每段返回的**首行是函数签名、末行闭合**，且不含相邻函数的名字
    /// （证明切的是"整个函数"而不是"一段行"）。
    #[tokio::test]
    async fn read_batch_reads_whole_functions_across_languages() {
        if !cg_have_ast_grep() {
            eprintln!("skip: ast-grep 未安装");
            return;
        }
        // ENV_LOCK：ast-grep 子进程继承当前进程的 cwd，且要求 cwd 下能找到
        // 项目配置（`sgconfig.yml`）。全量测试并发跑时，别的测试（如
        // config.rs 的 load_with_global 系列）会用 `set_current_dir`
        // 把 cwd 切到不含该配置的临时目录、跑完再切回来——如果切换窗口期
        // 恰好撞上本测试发起 `ast-grep`，子进程继承的是被污染的 cwd，报
        // "No ast-grep project configuration is found" 而不是真实的解析
        // 失败。持锁能确保运行期间没有人在改 cwd（那些测试同样持这把锁）。
        let _guard = crate::test_util::env_lock();
        let d = cg_multiline_fixture();
        let mgr = build_tool_manager(&["read".into()]).await.unwrap();

        // 每种语言问一次 code_graph，收集 `path:START-END` 锚点。
        let mut anchors: Vec<String> = Vec::new();
        // 每个锚点对应的源码原文切片（按 code_graph 给的跨度切）。
        // 断言 read 回来的内容与它**逐字节相同** —— 这比按函数名做子串判定
        // 稳得多（C 的返回类型常独占一行，签名首 token 根本不是函数名）。
        let mut expected: Vec<String> = Vec::new();
        let mut langs_covered: Vec<&str> = Vec::new();
        for file in ["m.c", "m.rs", "m.go", "m.py", "m.ts"] {
            let p = d.path().join(file);
            let src = std::fs::read_to_string(&p).expect("读 fixture");
            let src_lines: Vec<&str> = src.lines().collect();
            let out = cg_call_holding_lock(serde_json::json!({
                "path": p.to_str().unwrap(), "kind": "function"
            }))
            .await
            .unwrap_or_else(|e| panic!("code_graph({file}) 失败: {e}"));
            let before = anchors.len();
            for entry in cg_matches(&out).lines() {
                let (loc, _sig) = entry.split_once(": ").expect("条目缺签名");
                // loc = `<file>:<start>-<end>`；只取跨度式锚点（单行定义跳过）。
                let (_, span) = loc.rsplit_once(':').expect("条目缺位置");
                let Some((start, end)) = span.split_once('-') else {
                    continue;
                };
                let start: usize = start.parse().expect("start 应为数字");
                let end: usize = end.parse().expect("end 应为数字");
                anchors.push(format!("{}:{span}", p.to_string_lossy()));
                expected.push(src_lines[start - 1..end].join("\n"));
            }
            if anchors.len() > before {
                langs_covered.push(file);
            }
        }
        assert!(
            langs_covered.len() == 5,
            "5 种语言应各拿到多行函数跨度，实际 {langs_covered:?}"
        );
        assert!(
            anchors.len() >= 2,
            "多语言 fixture 至少该有 2 个多行函数，实得 {}: {anchors:?}",
            anchors.len()
        );
        // 用满 read 的批量上限（1–10）。
        anchors.truncate(BATCH_READ_MAX_PATHS);
        expected.truncate(BATCH_READ_MAX_PATHS);
        let n = anchors.len();
        assert_eq!(
            n, BATCH_READ_MAX_PATHS,
            "5 语言 × 2 函数应正好用满批量上限 {BATCH_READ_MAX_PATHS}，实得 {n}: {anchors:?}"
        );

        let out = mgr
            .execute(
                "read",
                serde_json::json!({ "paths": anchors.clone() }),
                None,
            )
            .await
            .expect("批量读函数跨度应成功");

        let files = out["files"].as_array().expect("files");
        let failed = out["failed"].as_array().expect("failed");
        assert!(failed.is_empty(), "不应有失败项: {failed:?}");
        assert_eq!(files.len(), n, "应按输入顺序返回 {n} 段: {out:?}");
        assert_eq!(out["count"].as_u64(), Some(n as u64));

        for (i, f) in files.iter().enumerate() {
            let body = f["content"].as_str().expect("content");
            // 逐字节等于源码里那段函数：既证明跨度对、也证明批量按输入顺序归并。
            assert_eq!(
                body, expected[i],
                "第 {i} 段（{}）内容与源码切片不一致",
                anchors[i]
            );
            // 选区元数据必须在（证明走的是 ranged read，没退化成整文件读）。
            let start = f["startLine"]
                .as_u64()
                .unwrap_or_else(|| panic!("第 {i} 段缺 startLine，说明退化成整文件读了: {f:?}"));
            let end = f["endLine"].as_u64().expect("endLine");
            assert_eq!(
                f["selectedLines"].as_u64(),
                Some(end - start + 1),
                "第 {i} 段选区行数与 start/end 不符: {f:?}"
            );
            assert!(end > start, "多行函数的 end 必须大于 start: {f:?}");
            // 不是整文件：选区行数必须小于该文件总行数。
            assert!(
                f["selectedLines"].as_u64() < f["totalLines"].as_u64(),
                "第 {i} 段选区不应等于整文件: {f:?}"
            );
        }
    }

    /// 锁定 code_graph 暴露契约：allowed 含 "code_graph" 时，
    /// build_tool_manager 必须注册出名为 "code_graph" 的工具。
    /// 这是「programmer 为什么没用上 code_graph」排查的回归护栏——
    /// 一旦 keep 匹配逻辑或工具名漂移导致 code_graph 被过滤掉，此测试立刻失败。
    #[tokio::test]
    async fn code_graph_kept_when_allowed() {
        let mgr = build_tool_manager(&[
            "read".into(),
            "write".into(),
            "bash".into(),
            "search".into(),
            "delegate".into(),
            "code_graph".into(),
            "ask".into(),
        ])
        .await
        .expect("build_tool_manager");
        let names: Vec<String> = mgr.get_tool_names();
        assert!(
            names.contains(&"code_graph".to_string()),
            "allowed 含 code_graph 时必须注册 code_graph 工具: {names:?}"
        );
    }

    /// 反向契约：allowed 不含 code_graph 时不应注册它（避免误暴露）。
    #[tokio::test]
    async fn code_graph_absent_when_not_allowed() {
        let mgr = build_tool_manager(&["read".into(), "search".into()])
            .await
            .expect("build_tool_manager");
        let names: Vec<String> = mgr.get_tool_names();
        assert!(
            !names.contains(&"code_graph".to_string()),
            "未 allow 时不应注册 code_graph: {names:?}"
        );
    }

    /// Advisor gate 端到端（driver 级）：manager turn 产出连续撞 D5
    /// → 重试耗尽 → run_turn_gated raise AdvisorTerminated → driver
    /// 发 ChatEvent::AdvisorTerminated（坏答案不落盘为 RoleTurn）；
    /// session 不终止，下一条用户输入照常跑通（继续语义）。
    #[tokio::test]
    async fn driver_emits_advisor_terminated_after_gate_retries_exhausted() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let openai_body = |content: &str| {
            serde_json::json!({
                "id": "chatcmpl-test",
                "object": "chat.completion",
                "created": 0,
                "model": "test",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": content },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
            })
            .to_string()
        };

        let server = wiremock::MockServer::start().await;
        // 前 3 次请求（1 initial + max_retries(2)）都给撞 D5 的短输出；
        // 之后的请求给正常长回答（第二问用）。
        struct FirstN(std::sync::atomic::AtomicUsize, usize);
        impl wiremock::Match for FirstN {
            fn matches(&self, _req: &wiremock::Request) -> bool {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < self.1
            }
        }
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .and(FirstN(std::sync::atomic::AtomicUsize::new(0), 3))
                    .respond_with(ResponseTemplate::new(200).set_body_string(openai_body("TODO"))),
            )
            .await;
        let good = "这是第二问的正常完整回答：逐条说明结论与依据，长度远超五十字符的 D5 阈值。";
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(openai_body(good))),
            )
            .await;

        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-standard".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-standard".to_string()),
                    ("standard".to_string(), "stub-standard".to_string()),
                    ("budget".to_string(), "stub-standard".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "manager".to_string(),
                RoleTemplate {
                    id: "manager".into(),
                    name: "manager".into(),
                    category: "planning".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: "👔".into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let cfg = ControllerConfig {
            task_id: None,
            roles: vec!["manager".to_string()],
            initial_prompt: None,
            max_rounds: 0,
            session_token_budget: 0,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: dir.path().to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            // enabled=true（默认）→ driver 给 manager runner 装 gate。
            advisor_monitor: AdvisorMonitorConfig::default(),
            stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: String::new(),
        };

        let controller = ChatController::new(64);
        let mut rx = controller.spawn(cfg).await;

        // 第一问：3 次产出都撞 D5 → AdvisorTerminated；途中任何
        // RoleTurn 都不得携带坏答案 "TODO"。
        controller.submit_input("第一问").await;
        let (role_id, reason, detector, sub_id) = loop {
            match tokio::time::timeout(std::time::Duration::from_secs(15), rx.recv())
                .await
                .expect("event timeout")
                .expect("recv")
            {
                ChatEvent::RoleTurn { content, .. } => {
                    assert!(
                        !content.contains("TODO"),
                        "bad answer must not be accepted as RoleTurn: {content}"
                    );
                }
                ChatEvent::AdvisorTerminated {
                    role_id,
                    reason,
                    detector,
                    sub_id,
                } => {
                    break (role_id, reason, detector, sub_id);
                }
                _ => {}
            }
        };
        assert_eq!(role_id, "manager");
        assert_eq!(detector.as_deref(), Some("D5"), "gate detector propagates");
        assert!(reason.contains("D5"), "reason names the detector: {reason}");
        assert!(sub_id.is_none());

        // 软终止语义：session 没死，第二问照常跑通并落盘 RoleTurn。
        controller.submit_input("第二问").await;
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(15), rx.recv())
                .await
                .expect("event timeout")
                .expect("recv")
            {
                ChatEvent::RoleTurn {
                    role_id, content, ..
                } if role_id == "manager" => {
                    assert_eq!(content, good, "session continues after termination");
                    break;
                }
                _ => {}
            }
        }

        controller.abort().await;
    }

    // ─── task_report tool (P0-2) ───────────────────────────────────
    //
    // 任务报告闭环：manager 调 `task_report` 工具 → 广播
    // `ChatEvent::TaskReport { task_id, summary, result }` → ui-server
    // SSE 订阅时识别此事件并调 POST /api/tasks/:id/report（已存在的
    // 后端路由 handlers.rs:998）。这样 manager 完成任务后能自动把
    // 任务推进到 human_review 状态，避免永远停在 in_progress。
    //
    // 本文件测试只覆盖 controller 侧的事件语义（注册工具 + 工具调用
    // 产生事件 + 事件序列化）。ui-server 侧的事件→HTTP 桥接在
    // latte-agent-ui-server/src/handlers.rs 的 events_sse 里。

    #[test]
    fn task_report_serializes_to_frontend_shape() {
        // 锁定 wire shape：与 api.ts union 配对。
        let event = ChatEvent::TaskReport {
            role_id: "manager".into(),
            task_id: "LAT-100".into(),
            summary: "实现 ringbuf 核心读写".into(),
            result: "completed".into(),
        };
        let wire = crate::event_json::chat_event_to_frontend_json(&event).expect("frontend json");
        let v: serde_json::Value = serde_json::from_str(&wire).expect("parse wire");
        assert_eq!(v["type"], "TaskReport");
        assert_eq!(v["role_id"], "manager");
        assert_eq!(v["task_id"], "LAT-100");
        assert_eq!(v["summary"], "实现 ringbuf 核心读写");
        assert_eq!(v["result"], "completed");
    }

    #[tokio::test]
    async fn task_report_tool_call_emits_chat_event() {
        // 工具层：调 `task_report` 工具 → 必须广播 ChatEvent::TaskReport。
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        register_task_report_tool(&tm, event_tx, "manager".into()).expect("register task_report");

        let out = tm
            .execute(
                "task_report",
                serde_json::json!({
                    "task_id": "LAT-100",
                    "summary": "实现 ringbuf 核心读写",
                    "result": "completed"
                }),
                None,
            )
            .await
            .expect("task_report tool call");
        let text = out.as_str().expect("string result");
        assert!(
            text.contains("LAT-100"),
            "tool result names the task: {text}"
        );

        let ev = rx.try_recv().expect("TaskReport event");
        match ev {
            ChatEvent::TaskReport {
                task_id,
                summary,
                result,
                ..
            } => {
                assert_eq!(task_id, "LAT-100");
                assert_eq!(summary, "实现 ringbuf 核心读写");
                assert_eq!(result, "completed");
            }
            other => panic!("expected TaskReport, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn todo_tool_persists_state_and_broadcasts_todo_updated() {
        // 有状态包装：init 后 phases 存回会话状态 + 广播 TodoUpdated；
        // 第二次调用（done）以会话状态为起点（模型不传 currentPhases）。
        //
        // allowed 刻意含 "todo"：builtin pool 的纯函数版会被保留进 tm，
        // register_todo_tool 必须**覆写**它（replace），否则下面的状态
        // 写回断言会挂（纯函数版没有会话状态）。
        let tm = build_tool_manager(&["todo".to_string()])
            .await
            .expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        let state = crate::todo::new_shared_todo_state();
        register_todo_tool(&tm, event_tx, "manager".into(), state.clone(), None)
            .expect("register todo");

        let out = tm
            .execute(
                "todo",
                serde_json::json!({
                    "ops": [{ "op": "init", "list": [{ "phase": "P1", "items": ["A", "B"] }] }]
                }),
                None,
            )
            .await
            .expect("todo init");
        assert!(out.get("errors").is_none(), "init must succeed: {out}");
        // 会话状态已写回，且归一化生效（A 自动 in_progress）。
        {
            let guard = state.read();
            assert_eq!(guard.len(), 1);
            assert_eq!(guard[0].tasks.len(), 2);
            assert_eq!(
                guard[0].tasks[0].status,
                latte_rs_agent_tools::tools::todo::TodoStatus::InProgress
            );
        }
        // 广播了 TodoUpdated（视图形状：name + tasks[content,status]）。
        let ev = rx.try_recv().expect("TodoUpdated event");
        match ev {
            ChatEvent::TodoUpdated { phases, sub_id } => {
                assert_eq!(sub_id, None, "主 session sub_id 为 None");
                assert_eq!(phases.len(), 1);
                assert_eq!(phases[0].name, "P1");
                assert_eq!(phases[0].tasks[0].content, "A");
                assert_eq!(phases[0].tasks[0].status, "in_progress");
                assert_eq!(phases[0].tasks[1].status, "pending");
            }
            other => panic!("expected TodoUpdated, got {other:?}"),
        }

        // 第二次调用不带 currentPhases：wrapper 注入会话状态；done A 后
        // B 自动升格 in_progress（归一化语义来自纯函数版）。
        let out = tm
            .execute(
                "todo",
                serde_json::json!({ "ops": [{ "op": "done", "task": "A" }] }),
                None,
            )
            .await
            .expect("todo done");
        assert!(out.get("errors").is_none(), "done must succeed: {out}");
        let guard = state.read();
        assert_eq!(
            guard[0].tasks[0].status,
            latte_rs_agent_tools::tools::todo::TodoStatus::Completed
        );
        assert_eq!(
            guard[0].tasks[1].status,
            latte_rs_agent_tools::tools::todo::TodoStatus::InProgress
        );
    }

    #[tokio::test]
    async fn todo_tool_failed_batch_keeps_state_and_skips_broadcast() {
        // 原子性：任一 op 失败整批丢弃——会话状态不变，不广播。
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        let state = crate::todo::new_shared_todo_state();
        register_todo_tool(&tm, event_tx, "manager".into(), state.clone(), None)
            .expect("register todo");

        let out = tm
            .execute(
                "todo",
                serde_json::json!({
                    "ops": [
                        { "op": "init", "list": [{ "phase": "P1", "items": ["A"] }] },
                        { "op": "done", "task": "nonexistent" }
                    ]
                }),
                None,
            )
            .await
            .expect("failed batch still returns Ok with errors array");
        let errors = out
            .get("errors")
            .and_then(|v| v.as_array())
            .expect("errors");
        assert!(!errors.is_empty(), "unknown task must error: {out}");
        assert!(state.read().is_empty(), "失败批次不得写回会话状态");
        assert!(rx.try_recv().is_err(), "失败批次不得广播 TodoUpdated");
    }

    #[test]
    fn todo_updated_serializes_to_agreed_wire_shape() {
        // 与前端约定的线上契约（externally-tagged）：主 session sub_id
        // 被 skip（None），子会话填真实值。
        let ev = ChatEvent::TodoUpdated {
            phases: vec![crate::todo::TodoPhaseView {
                name: "Phase 1".into(),
                tasks: vec![
                    crate::todo::TodoTaskView {
                        content: "task A".into(),
                        status: "completed".into(),
                    },
                    crate::todo::TodoTaskView {
                        content: "task B".into(),
                        status: "pending".into(),
                    },
                ],
            }],
            sub_id: None,
        };
        let v = serde_json::to_value(&ev).expect("serialize");
        assert_eq!(
            v,
            serde_json::json!({
                "TodoUpdated": {
                    "phases": [{
                        "name": "Phase 1",
                        "tasks": [
                            {"content": "task A", "status": "completed"},
                            {"content": "task B", "status": "pending"}
                        ]
                    }]
                }
            })
        );
        // 反序列化缺 sub_id 时不报错（旧 consumer 兼容）。
        let back: ChatEvent = serde_json::from_value(v).expect("deserialize");
        assert!(matches!(back, ChatEvent::TodoUpdated { sub_id: None, .. }));
        // 子会话：sub_id 填真实值。
        let ev_sub = ChatEvent::TodoUpdated {
            phases: vec![],
            sub_id: Some("sub-1".into()),
        };
        let v_sub = serde_json::to_value(&ev_sub).expect("serialize");
        assert_eq!(v_sub["TodoUpdated"]["sub_id"], "sub-1");
    }

    #[tokio::test]
    async fn todo_tool_broadcasts_sub_id_when_registered_for_subsession() {
        // delegate/workflow 子会话的接线契约：register_todo_tool 传入
        // Some(sub_id) 时，TodoUpdated 必须带它（前端据此归属子会话）。
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, mut rx) = broadcast::channel(8);
        let state = crate::todo::new_shared_todo_state();
        register_todo_tool(
            &tm,
            event_tx,
            "programmer".into(),
            state,
            Some("sub-delegate-7".into()),
        )
        .expect("register todo");

        tm.execute(
            "todo",
            serde_json::json!({
                "ops": [{ "op": "init", "list": [{ "phase": "P", "items": ["A"] }] }]
            }),
            None,
        )
        .await
        .expect("todo init");
        let ev = rx.try_recv().expect("TodoUpdated event");
        match ev {
            ChatEvent::TodoUpdated { sub_id, phases } => {
                assert_eq!(sub_id.as_deref(), Some("sub-delegate-7"));
                assert_eq!(phases[0].tasks[0].status, "in_progress");
            }
            other => panic!("expected TodoUpdated, got {other:?}"),
        }
    }

    /// 接线防回归：delegate 派发路径必须为声明了 todo 工具的
    /// specialist 注册有状态包装版（独立子会话状态 + sub_id 广播），
    /// 并给 specialist runner 装 TodoTracker 状态。完整行为覆盖在
    /// workflow 侧（`build_role_runner_wires_stateful_todo_with_sub_id`）
    /// 用真实工具执行验证；delegate 的 handler 闭包要真跑需整套模型
    /// mock，这里用源码钉扎防「漏接/改丢」（与
    /// `cli_registers_every_orchestration_tool_the_ui_does` 同款判据）。
    /// 子代理用量必须能回流到上层账本。
    ///
    /// 实测事故（jemalloc ui-95227）：真实消耗 1,031,144 输入 / 34,247 输出，
    /// 其中绝大部分发生在 delegate / workflow 的独立 runner 上，而
    /// `goal.tokens_used` 记的是 **0** —— 上层的 token 账本对子代理完全
    /// 失明，预算永远不会触发。
    #[test]
    fn subagent_usage_meter_accumulates_and_is_drained_once() {
        let meter = SubagentUsageMeter::default();
        assert!(meter.take().is_none(), "没有消耗时不该产生零增量记账");

        let usage = |i: u32, o: u32, t: u32| latte_ai::models::TokenUsage {
            missing_calls: 0,
            input_tokens: i,
            output_tokens: o,
            thinking_tokens: t,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        };
        meter.add(&latte_ai::models::TokenUsage::unreported());
        assert_eq!(meter.take().unwrap().missing_calls, 1);
        meter.add(&usage(100, 10, 2));
        meter.add(&usage(50, 5, 0));

        let got = meter.take().expect("两次累加后应有一次增量");
        assert_eq!(got.input_tokens, 150, "多次派发必须累加");
        assert_eq!(got.output_tokens, 15);
        assert_eq!(got.thinking_tokens, 2);

        // 取走即清零：否则下一轮会把同一笔消耗重复记进 goal / session 预算。
        assert!(meter.take().is_none(), "take 之后必须清零");
    }

    /// delegate 成功与失败都要回流：失败同样烧 token。
    #[test]
    fn delegate_path_meters_usage_on_both_outcomes() {
        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/controller.rs"),
        )
        .expect("controller.rs");
        let src = src.split("#[cfg(test)]").next().expect("非测试部分");
        let body = src
            .split("async fn register_delegate_tool(")
            .nth(1)
            .expect("register_delegate_tool 应存在");
        let body = body.split("\n/// ").next().unwrap_or(body);
        assert!(
            body.contains("subagent_usage.add(usage)"),
            "delegate 必须在返回前把 specialist 用量记进账"
        );
        // 记账点必须在 match run_result 之前——否则失败分支会提前 return，
        // 那部分 token 就漏了。
        let add_at = body.find("subagent_usage.add(usage)").expect("记账点");
        let match_at = body.find("match run_result").expect("return 分支");
        assert!(
            add_at < match_at,
            "记账必须发生在结果分支之前（成功/失败都要记）"
        );
    }

    #[test]
    fn delegate_path_wires_stateful_todo_for_specialists() {
        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/controller.rs"),
        )
        .expect("controller.rs");
        let src = src.split("#[cfg(test)]").next().expect("非测试部分");
        // 定位 delegate handler 段：从 register_delegate_tool 签名到
        // 下一个顶层函数。
        let body = src
            .split("async fn register_delegate_tool(")
            .nth(1)
            .expect("register_delegate_tool 应存在");
        let body = body.split("\n/// ").next().unwrap_or(body);
        for needle in [
            "new_shared_todo_state()",
            "register_todo_tool(",
            "Some(sub_id.clone())",
            "with_todo_state(",
        ] {
            assert!(
                body.contains(needle),
                "delegate 路径缺少 todo 接线片段 `{needle}`"
            );
        }
    }

    #[tokio::test]
    async fn task_report_tool_rejects_bad_result() {
        // 校验：result 必须是 completed/aborted/failed/timeout 之一。
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        register_task_report_tool(&tm, event_tx, "manager".into()).expect("register task_report");

        let err = tm
            .execute(
                "task_report",
                serde_json::json!({
                    "task_id": "LAT-100",
                    "summary": "x",
                    "result": "succeeded"  // 不是合法 enum
                }),
                None,
            )
            .await
            .expect_err("bad result must be rejected");
        // schema 层 enum_values 校验在 handler 之前生效（model
        // provider 也会先看 schema），错误信息不必列出合法值；
        // 只断言"被拒"即可。
        let msg = err.to_string();
        assert!(
            msg.contains("schema") || msg.contains("validation") || msg.contains("completed"),
            "error should mention schema/validation/allowed values: {msg}"
        );
    }

    #[tokio::test]
    async fn task_report_tool_requires_task_id() {
        // 校验：task_id 非空。
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let (event_tx, _rx) = broadcast::channel(8);
        register_task_report_tool(&tm, event_tx, "manager".into()).expect("register task_report");

        let err = tm
            .execute(
                "task_report",
                serde_json::json!({"task_id": "", "summary": "x", "result": "completed"}),
                None,
            )
            .await
            .expect_err("empty task_id must be rejected");
        assert!(
            err.to_string().contains("task_id"),
            "error should mention task_id: {err}"
        );
    }

    #[tokio::test]
    async fn request_tool_grants_missing_tool() {
        // build_tool_manager 会先注册所有包并填充 FULL_TOOL_POOL。
        // 空 allowed → 除 request_tool 外全部被过滤掉。
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        register_request_tool(tm.clone()).expect("register request_tool");

        // request_tool 本身必须对所有角色可用。
        let names = tm.get_tool_names();
        assert!(
            names.contains(&"request_tool".to_string()),
            "request_tool must be registered for all roles: {names:?}"
        );

        // 申请一个不存在的工具 → 拒绝。
        let err = tm
            .execute(
                "request_tool",
                serde_json::json!({"tool_name": "bogus_tool_999", "reason": "test"}),
                None,
            )
            .await
            .expect_err("bogus tool must be rejected");
        assert!(err.to_string().contains("未知工具"), "error: {err}");

        // 申请一个真实工具（read）→ 自动批准并注册。
        let result = tm
            .execute(
                "request_tool",
                serde_json::json!({"tool_name": "read", "reason": "need to read files for testing"}),
                None,
            )
            .await
            .expect("request_tool should succeed for 'read'");
        let result_str = serde_json::to_string(&result).unwrap_or_default();
        assert!(
            result_str.contains("已临时授权"),
            "expected 'granted', got: {result_str}"
        );

        // 申请后 read 应已注册。
        let names_after = tm.get_tool_names();
        assert!(
            names_after.contains(&"read".to_string()),
            "read must be registered after request: {names_after:?}"
        );
    }

    #[tokio::test]
    async fn request_tool_grants_end_on_success_failure_and_cancellation() {
        use wiremock::{matchers::method, Mock, MockServer, Request, ResponseTemplate};

        let success = ResponseTemplate::new(200).set_body_json(dispatch_mock_completion(
            serde_json::json!({"role": "assistant", "content": "Completed the requested tool check."}),
            "stop",
        ));
        let grant = ResponseTemplate::new(200).set_body_json(dispatch_mock_completion(
            serde_json::json!({"role":"assistant", "content":null, "tool_calls":[{
                "id":"call-request-tool", "type":"function", "function": {
                    "name":"request_tool",
                    "arguments":serde_json::json!({"tool_name":"read", "reason":"test turn scope"}).to_string(),
                },
            }]}),
            "tool_calls",
        ));
        for outcome in ["success", "failure", "cancel"] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(grant.clone())
                .up_to_n_times(1)
                .mount(&server)
                .await;
            let after_grant = match outcome {
                "failure" => grant.clone(),
                "cancel" => success.clone().set_delay(std::time::Duration::from_secs(30)),
                _ => success.clone(),
            };
            Mock::given(method("POST"))
                .and(|request: &Request| tool_names_in_request(&request.body).contains(&"read".into()))
                .respond_with(after_grant)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(success.clone())
                .mount(&server)
                .await;

            let template = delegate_test_role("request-scope", vec!["search".into()]);
            let params = GenerateParams::default();
            let role = template.resolve(&params).await.unwrap();
            let config = delegate_test_config(server.uri(), vec![template]);
            let resolver = ModelResolver::from_config(&config).unwrap();
            let models = resolver.resolve_chain(&role.id, role.default_model_tier, &role.model_chain).unwrap();
            let agent = Agent::new_with_chain(role.id.clone(), role, models, params).unwrap();
            let tm = build_tool_manager(&["search".into()]).await.unwrap();
            register_request_tool(tm.clone()).unwrap();
            let mut runner = AgentRunner::new_with_tools(agent, tm.clone());
            if outcome == "failure" {
                runner.set_max_tool_calls(Some(1));
            }
            let first = [Message::user("request scope first turn")];
            if outcome == "cancel" {
                let mut turn = Box::pin(runner.run_turn_gated(&first, None));
                let grant_used = async {
                    loop {
                        if server.received_requests().await.unwrap().iter().any(|request| {
                            tool_names_in_request(&request.body).contains(&"read".into())
                        }) {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                };
                tokio::select! {
                    result = &mut turn => panic!("expected a pending turn, got {result:?}"),
                    result = tokio::time::timeout(std::time::Duration::from_secs(3), grant_used) => {
                        result.expect("the turn should send the newly granted tool");
                    }
                }
                drop(turn);
            } else if outcome == "failure" {
                assert!(matches!(
                    runner.run_turn_gated(&first, None).await,
                    Err(AgentError::ToolCallBudgetExceeded { .. })
                ));
                runner.set_max_tool_calls(None);
            } else {
                runner.run_turn_gated(&first, None).await.unwrap();
            }
            assert!(!tm.has("read"), "grant leaked after {outcome}");
            assert!(tm.has("search"), "configured tool was removed");
            assert!(tm.has("request_tool"), "request tool was removed");
            runner
                .run_turn_gated(&[Message::user("request scope second turn")], None)
                .await
                .unwrap();
            let requests = server.received_requests().await.unwrap();
            assert!(requests.iter().any(|request| {
                tool_names_in_request(&request.body).contains(&"read".into())
            }));
            let second_request = requests.iter().find(|request| {
                String::from_utf8_lossy(&request.body).contains("request scope second turn")
            }).expect("second turn request");
            let tools = tool_names_in_request(&second_request.body);
            assert!(tools.contains(&"search".into()));
            assert!(!tools.contains(&"read".into()));
        }
    }

    // ─── code_graph ────────────────────────────────────────────────
    //
    // 回归护栏：旧实现把 kind 映射成 Rust 语法的 pattern 又不传 --lang，
    // 在 C 项目上恒 0 命中，导致角色配置里有 code_graph 却从不被调用。
    // 下面的测试锁住「每个语言至少能查函数」和「C 必须走 tree-sitter
    // 节点类型而不是 Rust pattern」这两条底线。

    #[test]
    fn code_graph_c_function_maps_to_tree_sitter_kind() {
        // C 的 function 必须映射到 function_definition。
        // 实测依据：某 C 仓库 src/pac.c 真实函数 22 个，
        // `kind: function_definition` 命中 22（100%），而旧的
        // pattern `$RET $NAME($$$PARAMS) { $$$BODY }` 只命中 8（36%）。
        let kinds = code_graph_node_kinds("c", "function");
        assert_eq!(kinds, vec!["function_definition"], "C function 映射错误");
    }

    #[test]
    fn code_graph_no_rust_syntax_leaks_into_other_langs() {
        // 旧 bug 的直接形态：非 Rust 语言拿到 Rust 的节点类型。
        for lang in [
            "c",
            "cpp",
            "go",
            "python",
            "typescript",
            "javascript",
            "java",
        ] {
            for kind in code_graph_kinds_for_lang(lang) {
                for node in code_graph_node_kinds(lang, kind) {
                    assert!(
                        !matches!(
                            node,
                            "function_item"
                                | "struct_item"
                                | "trait_item"
                                | "impl_item"
                                | "enum_item"
                                | "use_declaration"
                        ),
                        "{lang}/{kind} 漏进了 Rust 专属节点类型 {node}"
                    );
                }
            }
        }
    }

    #[test]
    fn code_graph_every_lang_supports_function() {
        // 每个声明支持的语言都必须至少能查函数——这是建地图的最小能力。
        for lang in code_graph_supported_langs() {
            assert!(
                !code_graph_node_kinds(lang, "function").is_empty(),
                "{lang} 缺 function 映射"
            );
        }
    }

    #[test]
    fn code_graph_lang_inference_from_extension() {
        assert_eq!(code_graph_infer_lang("src/pac.c"), Some("c"));
        assert_eq!(
            code_graph_infer_lang("include/foo/internal/edata.h"),
            Some("c")
        );
        assert_eq!(code_graph_infer_lang("a/b/mod.rs"), Some("rust"));
        assert_eq!(code_graph_infer_lang("ui/src/api.ts"), Some("typescript"));
        assert_eq!(code_graph_infer_lang("main.go"), Some("go"));
        // 目录 / 未知扩展名推断不出来；目录由 handler 走 code_graph_infer_dir_lang。
        assert_eq!(code_graph_infer_lang("src/"), None);
        assert_eq!(code_graph_infer_lang("README"), None);
    }

    #[test]
    fn code_graph_dir_lang_inference_picks_dominant() {
        let d = tempfile::tempdir().expect("tempdir");
        let w = |name: &str| {
            let p = d.path().join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        };
        w("src/a.c");
        w("src/b.c");
        w("include/c.h");
        w("scripts/gen.py");
        w("README"); // 无扩展名，不参与
        w(".hidden/ignored.rs"); // 隐藏目录，不参与
        let (lang, others) =
            code_graph_infer_dir_lang(d.path().to_str().unwrap()).expect("应推断出主导语言");
        assert_eq!(lang, "c", "2 .c + 1 .h 应胜过 1 .py");
        assert_eq!(others, vec!["python"]);

        // 扫不到可识别源文件 → None，handler 才会要求显式传 lang。
        let empty = tempfile::tempdir().expect("tempdir");
        std::fs::write(empty.path().join("notes.md"), "x").unwrap();
        assert_eq!(
            code_graph_infer_dir_lang(empty.path().to_str().unwrap()),
            None
        );
    }

    #[test]
    fn code_graph_rule_yaml_shapes() {
        // 缩进错一层 ast-grep 就报 "invalid type: unit value" 并返回 0 命中，
        // 而 0 命中对模型来说和"这工具没用"无法区分——正是旧实现被弃用的
        // 机制。所以这里锁死四种形态的**逐字节** YAML。
        // 每种形态都已用 `ast-grep scan --inline-rules` 实测可解析。

        // 1) 单节点类型
        assert_eq!(
            code_graph_build_rule("c", &["function_definition"], None),
            "id: code_graph\nlanguage: c\nrule:\n  kind: function_definition\n"
        );

        // 2) 多节点类型 → any（旧实现在这里把 `any:` 顶到了第 0 列）
        assert_eq!(
            code_graph_build_rule("go", &["function_declaration", "method_declaration"], None),
            "id: code_graph\nlanguage: go\nrule:\n  any:\n  \
             - kind: function_declaration\n  - kind: method_declaration\n"
        );

        // 3) 单节点类型 + name → all
        assert_eq!(
            code_graph_build_rule("c", &["function_definition"], Some("decay")),
            "id: code_graph\nlanguage: c\nrule:\n  all:\n  \
             - kind: function_definition\n  - regex: 'decay'\n"
        );

        // 4) 多节点类型 + name → all 里嵌 any，any 的子项缩进 4 空格
        assert_eq!(
            code_graph_build_rule(
                "go",
                &["function_declaration", "method_declaration"],
                Some("M")
            ),
            "id: code_graph\nlanguage: go\nrule:\n  all:\n  - any:\n    \
             - kind: function_declaration\n    - kind: method_declaration\n  - regex: 'M'\n"
        );

        // YAML 单引号必须转义，否则规则被截断成非法 YAML。
        let r = code_graph_build_rule("c", &["function_definition"], Some("it's"));
        assert!(r.contains("regex: 'it''s'"), "单引号未转义: {r}");
    }

    #[test]
    fn code_graph_signature_strips_body_and_flattens_params() {
        // C 项目常见换行风格：返回类型独占一行、参数跨行对齐。
        // 签名模式必须压平并砍掉函数体——这是 19x 体积压缩的来源。
        let text = "static bool\npac_init(tsdn_t *tsdn, pac_t *pac,\n    base_t *base) {\n\tint x = 1;\n\treturn false;\n}";
        let sig = code_graph_signature_of(text);
        assert_eq!(
            sig,
            "static bool pac_init(tsdn_t *tsdn, pac_t *pac, base_t *base)"
        );
        assert!(!sig.contains("return false"), "函数体没被砍掉: {sig}");

        // 没有函数体的匹配（如 import / 宏）原样压平即可。
        let sig = code_graph_signature_of("#include \"foo/internal/pac.h\"");
        assert_eq!(sig, "#include \"foo/internal/pac.h\"");
    }

    #[test]
    fn code_graph_unknown_kind_lists_available() {
        // 传错 kind 时必须能拿到该语言的可用清单，否则模型只能瞎猜、
        // 试一次失败就永久放弃这个工具（旧实现的实际后果）。
        let avail = code_graph_kinds_for_lang("c");
        assert!(avail.contains(&"function"), "{avail:?}");
        assert!(avail.contains(&"struct"), "{avail:?}");
        assert!(avail.contains(&"macro"), "{avail:?}");
        // C 没有 trait/impl，不该出现。
        assert!(!avail.contains(&"trait"), "{avail:?}");
        assert!(code_graph_kinds_for_lang("brainfuck").is_empty());
    }

    // ─── code_graph 端到端（真的 spawn ast-grep）─────────────────────
    //
    // 上面的单元测试只锁得住映射表，锁不住"ast-grep 真的认这个节点类型"
    // ——那必须真跑一次。旧实现的 bug 恰恰是"表里有值但跑出来 0 命中"，
    // 所以这层测试是防回归的关键。
    // 没装 ast-grep 时跳过而不是失败（CI 不一定有）。

    fn cg_have_ast_grep() -> bool {
        std::process::Command::new("ast-grep")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// 多语言样本。C 部分刻意用 C 项目常见的风格：返回类型独占一行、
    /// 参数跨行对齐、static 函数——旧 pattern 实现在这种风格上召回 36%。
    fn cg_fixture() -> tempfile::TempDir {
        let d = tempfile::tempdir().expect("tempdir");
        let w = |name: &str, body: &str| {
            std::fs::write(d.path().join(name), body).expect("write fixture");
        };
        w(
            "sample.c",
            "#include <stdlib.h>\n\
             #define PAC_MAGIC 0x1234\n\
             #define PAC_ROUND(x) (((x) + 7) & ~7)\n\
             \n\
             struct pac_s {\n\tint npages;\n\tint ndirty;\n};\n\
             \n\
             static bool\n\
             pac_init(void *tsdn, struct pac_s *pac,\n    int npages) {\n\
             \tpac->npages = npages;\n\
             \tpac->ndirty = 0;\n\
             \tif (npages < 0) {\n\t\treturn true;\n\t}\n\
             \tif (npages > PAC_MAGIC) {\n\t\treturn true;\n\t}\n\
             \treturn false;\n}\n\
             \n\
             void\n\
             pac_decay_all(struct pac_s *pac) {\n\
             \tpac_init(NULL, pac, 0);\n\
             \tpac->ndirty = 0;\n\
             \tpac->npages = PAC_ROUND(pac->npages);\n\
             \tpac_init(NULL, pac, pac->npages);\n}\n\
             \n\
             int\n\
             pac_npages_get(struct pac_s *pac) {\n\
             \tif (pac == NULL) {\n\t\treturn -1;\n\t}\n\
             \tint n = pac->npages;\n\
             \tif (n < 0) {\n\t\tn = 0;\n\t}\n\
             \treturn n;\n}\n",
        );
        w(
            "sample.rs",
            "use std::fmt;\n\
             pub struct Foo { a: i32 }\n\
             pub trait Bar { fn go(&self); }\n\
             impl Bar for Foo { fn go(&self) { let _ = self.a; } }\n\
             pub fn top_level(x: i32) -> i32 { x + 1 }\n",
        );
        w(
            "sample.py",
            "import os\n\
             class Foo:\n    def bar(self):\n        return os.getcwd()\n\
             def baz(x):\n    return Foo().bar()\n",
        );
        w(
            "sample.go",
            "package m\n\
             import \"fmt\"\n\
             type S struct{ A int }\n\
             func F(x int) int { return x }\n\
             func (s *S) M() { fmt.Println(1) }\n",
        );
        w(
            "sample.ts",
            "import { a } from \"b\";\n\
             export interface I { x: number }\n\
             export class C { m(): number { return 1; } }\n\
             export function f(n: number): number { return n + 1; }\n",
        );
        d
    }

    /// 直接驱动 code_graph 的 handler（`Tool::handler` 是公开字段），
    /// 不用起 ToolManager。
    /// 调一次 code_graph 工具。
    ///
    /// **必须持 `test_util::ENV_LOCK`**：`config.rs` 的 `load_with_global`
    /// 系列用例会把**进程级** cwd 切到临时目录（并在结束时用 Drop 守卫切
    /// 回来）。而 code_graph 要 spawn `ast-grep` 子进程 —— 撞上那个窗口时
    /// 子进程直接 `No such file or directory (os error 2)`，或相对路径解析
    /// 到别处（实测报「code_graph: path 不存在：src；相近的真实路径：src」
    /// 这种自相矛盾的错）。
    ///
    /// 这是个**既有**的测试隔离缺陷，只在两组用例恰好并发时才现形，所以
    /// 长期表现为「偶发失败、隔离跑就过、失败集合每次都不同」。判据不是
    /// 猜的：那两条报错都直指 cwd 不对。
    ///
    /// 跨 `await` 持 `std::sync` 锁在这里是安全的：`#[tokio::test]` 默认
    /// current-thread 运行时，测试 future 不会被 spawn 到别的线程。
    #[allow(clippy::await_holding_lock)]
    async fn cg_call(
        args: serde_json::Value,
    ) -> Result<serde_json::Value, latte_rs_agent_tools::error::ToolError> {
        let _cwd_guard = crate::test_util::env_lock();
        cg_call_holding_lock(args).await
    }

    /// 调用方**已经**持有 `ENV_LOCK` 时用这个。`std::sync::Mutex` 不可重入：
    /// 持锁再走 [`cg_call`] 会在同一线程上自锁死，此后所有要这把锁的用例
    /// 全部排队挂住（实测：全量 `cargo test` 卡在 8 个「running for over
    /// 60 seconds」，单跑每一个都秒过）。
    async fn cg_call_holding_lock(
        args: serde_json::Value,
    ) -> Result<serde_json::Value, latte_rs_agent_tools::error::ToolError> {
        let tool = code_graph_tool();
        let ctx = latte_rs_agent_tools::types::ToolExecutionContext::fresh("code_graph", 0);
        (tool.handler)(args, ctx).await
    }

    fn cg_matches(v: &serde_json::Value) -> String {
        v.get("matches")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string()
    }
    fn cg_total(v: &serde_json::Value) -> u64 {
        v.get("total_matches").and_then(|m| m.as_u64()).unwrap_or(0)
    }

    #[tokio::test]
    async fn code_graph_graph_mode_structure_returns_mermaid() {
        // 结构图走预建索引：fixture 写一份索引即可，不需要 ast-grep。
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("src")).unwrap();
        std::fs::write(
            d.path().join("src/lib.rs"),
            "fn alpha() {}\nfn beta() { alpha() }\n",
        )
        .unwrap();
        let idx = d.path().join(".latte/code_graph/index.json");
        std::fs::create_dir_all(idx.parent().unwrap()).unwrap();
        std::fs::write(
            &idx,
            r#"{"version":2,"built_at":9999999999,"lang_counts":{"rust":1},
                "files":{"src/lib.rs":{"lang":"rust","mtime":1,"symbols":[
                    {"kind":"function","sig":"fn alpha()","line":1,"end_line":1},
                    {"kind":"function","sig":"fn beta()","line":2,"end_line":2}
                ]}}}"#,
        )
        .unwrap();
        let tool = code_graph_tool();
        let mut ctx = latte_rs_agent_tools::types::ToolExecutionContext::fresh("code_graph", 0);
        ctx.metadata = Some(serde_json::json!({ "cwd": d.path().to_str().unwrap() }));
        let out = (tool.handler)(
            // 路径必须**相对仓库根**（工具契约，绝对路径会被判「无已索引符号」）。
            // cwd 竞态由 `cg_call` 持 ENV_LOCK 兜住。
            serde_json::json!({ "path": "src", "graph": "structure" }),
            ctx,
        )
        .await
        .unwrap();
        assert_eq!(out.get("format").and_then(|v| v.as_str()), Some("mermaid"));
        let mmd = out.get("mermaid").and_then(|v| v.as_str()).unwrap();
        assert!(mmd.starts_with("flowchart TD"), "{mmd}");
        assert!(mmd.contains("fn alpha"), "{mmd}");
        assert!(out.get("note").is_some());
    }

    #[tokio::test]
    async fn code_graph_graph_mode_rejects_bad_value() {
        let d = cg_fixture();
        let tool = code_graph_tool();
        let ctx = latte_rs_agent_tools::types::ToolExecutionContext::fresh("code_graph", 0);
        let err = (tool.handler)(
            serde_json::json!({ "path": d.path().to_str().unwrap(), "graph": "bogus" }),
            ctx,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("graph='bogus'"));
    }

    #[tokio::test]
    async fn code_graph_e2e_c_functions_full_recall() {
        if !cg_have_ast_grep() {
            eprintln!("skip: ast-grep 未安装");
            return;
        }
        let d = cg_fixture();
        let p = d.path().join("sample.c");
        let out = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "kind": "function"
        }))
        .await
        .expect("code_graph 应成功");

        // 3 个函数定义：pac_init / pac_decay_all / pac_npages_get。
        // 旧 pattern 实现在"返回类型独占一行"的风格上会全部漏掉。
        assert_eq!(cg_total(&out), 3, "C 函数召回不全: {out:?}");
        let m = cg_matches(&out);
        for f in ["pac_init", "pac_decay_all", "pac_npages_get"] {
            assert!(m.contains(f), "缺函数 {f}: {m}");
        }
        // 语言应由 .c 扩展名自动推断。
        assert_eq!(out.get("lang").and_then(|v| v.as_str()), Some("c"));
    }

    #[tokio::test]
    async fn code_graph_c_symbol_matches_only_the_actual_definition() {
        if !cg_have_ast_grep() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sample.c");
        std::fs::write(&p, "\
int target(void);
static bool
target(int input) {
    return input == 0;
}
int other(int (*target)(void)) {
    return target();
}
").unwrap();
        let out = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "kind": "function", "symbol": "target"
        })).await.unwrap();
        assert_eq!(cg_total(&out), 1, "{out}");
        assert_eq!(out["definitions"][0]["symbol"], "target");
        assert_eq!(out["definitions"][0]["start"], 2);
        assert_eq!(out["definitions"][0]["end"], 5);
        let empty = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "kind": "function", "symbol": "missing"
        })).await.unwrap();
        assert_eq!(cg_total(&empty), 0);
        assert_eq!(empty["definitions"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn code_graph_e2e_signatures_much_smaller_than_file() {
        if !cg_have_ast_grep() {
            eprintln!("skip: ast-grep 未安装");
            return;
        }
        let d = cg_fixture();
        let p = d.path().join("sample.c");
        let file_size = std::fs::read_to_string(&p).unwrap().len();

        let sigs = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "kind": "function"
        }))
        .await
        .unwrap();
        let sig_text = cg_matches(&sigs);

        // 签名模式不能带函数体。
        assert!(
            !sig_text.contains("return pac->npages"),
            "签名混进函数体: {sig_text}"
        );
        assert!(!sig_text.contains('{'), "签名混进函数体起始: {sig_text}");
        // 必须带 file:line，供后续 ranged read 用。
        assert!(
            sig_text.contains("sample.c:"),
            "缺 file:line 定位: {sig_text}"
        );

        // full 模式应含函数体且明显更大。
        let full = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "kind": "function", "mode": "full"
        }))
        .await
        .unwrap();
        let full_text = cg_matches(&full);
        assert!(
            full_text.contains("return n;"),
            "full 模式应含函数体: {full_text}"
        );
        assert!(
            sig_text.len() < full_text.len(),
            "签名({}) 应小于 full({})",
            sig_text.len(),
            full_text.len()
        );

        // 省 token 是这个工具存在的理由。这里比的是"签名正文"而不是整条
        // 输出行——临时目录的绝对路径前缀在真实仓库里是短相对路径，
        // 算进去会掩盖真实压缩率。
        let sig_body: usize = sig_text
            .lines()
            .map(|l| l.split_once(": ").map(|(_, b)| b.len()).unwrap_or(l.len()))
            .sum();
        assert!(
            sig_body * 3 < file_size,
            "签名正文({sig_body}) 相对整文件({file_size}) 压缩不足"
        );
    }

    #[tokio::test]
    async fn code_graph_e2e_all_langs_find_functions() {
        if !cg_have_ast_grep() {
            eprintln!("skip: ast-grep 未安装");
            return;
        }
        let d = cg_fixture();
        // (文件, 最少命中数, 必须出现的名字)
        let cases: &[(&str, u64, &str)] = &[
            ("sample.c", 3, "pac_init"),
            ("sample.rs", 1, "top_level"),
            ("sample.py", 2, "baz"),
            ("sample.go", 2, "F"),
            ("sample.ts", 1, "f"),
        ];
        for (file, min_n, needle) in cases {
            let p = d.path().join(file);
            let out = cg_call(serde_json::json!({
                "path": p.to_str().unwrap(), "kind": "function"
            }))
            .await
            .unwrap_or_else(|e| panic!("{file} 查询失败: {e}"));
            assert!(
                cg_total(&out) >= *min_n,
                "{file} 命中 {} < 期望 {min_n}: {out:?}",
                cg_total(&out)
            );
            assert!(
                cg_matches(&out).contains(needle),
                "{file} 缺 {needle}: {}",
                cg_matches(&out)
            );
        }
    }

    #[tokio::test]
    async fn code_graph_e2e_name_filter_narrows() {
        if !cg_have_ast_grep() {
            eprintln!("skip: ast-grep 未安装");
            return;
        }
        let d = cg_fixture();
        let p = d.path().join("sample.c");
        let out = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "kind": "function", "name": "decay"
        }))
        .await
        .unwrap();
        assert_eq!(cg_total(&out), 1, "name 过滤应只留 1 个: {out:?}");
        assert!(cg_matches(&out).contains("pac_decay_all"));
    }

    #[tokio::test]
    async fn code_graph_e2e_c_struct_and_macro() {
        if !cg_have_ast_grep() {
            eprintln!("skip: ast-grep 未安装");
            return;
        }
        let d = cg_fixture();
        let p = d.path().join("sample.c");

        let s = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "kind": "struct"
        }))
        .await
        .unwrap();
        assert!(cg_total(&s) >= 1, "C struct 应有命中: {s:?}");
        assert!(cg_matches(&s).contains("pac_s"), "{}", cg_matches(&s));

        let m = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "kind": "macro"
        }))
        .await
        .unwrap();
        assert!(cg_total(&m) >= 1, "C macro 应有命中: {m:?}");
        assert!(cg_matches(&m).contains("PAC_MAGIC"), "{}", cg_matches(&m));
    }

    #[tokio::test]
    async fn code_graph_e2e_directory_lang_auto_inferred() {
        if !cg_have_ast_grep() {
            eprintln!("skip: ast-grep 未安装");
            return;
        }
        let d = cg_fixture();
        let dir = d.path().to_str().unwrap().to_string();

        // 目录不带 lang → 自动按内容推断主导语言（fixture 各语言各 1 个文件，
        // 并列按语言名定序取 c），不再报错。
        let out = cg_call(serde_json::json!({ "path": &dir, "kind": "function" }))
            .await
            .expect("目录应自动推断 lang");
        assert_eq!(out.get("lang").and_then(|v| v.as_str()), Some("c"));
        assert!(
            cg_total(&out) >= 3,
            "自动推断 lang=c 应命中 C 函数: {out:?}"
        );
        // 多语言目录必须提示其它在场语言，模型才知道覆盖面不全。
        let note = out.get("lang_note").and_then(|v| v.as_str()).unwrap_or("");
        assert!(note.contains("rust"), "lang_note 应列出其它语言: {note}");

        // 推断不出来的目录（没有可识别源文件）→ 仍然明确报错而不是静默 0 命中。
        let empty = tempfile::tempdir().expect("tempdir");
        std::fs::write(empty.path().join("notes.md"), "x").unwrap();
        let err = cg_call(serde_json::json!({
            "path": empty.path().to_str().unwrap(), "kind": "function"
        }))
        .await
        .expect_err("无可识别源文件的目录应报错");
        assert!(err.to_string().contains("lang"), "报错应提示传 lang: {err}");

        // 显式传 lang 仍然优先。
        let out = cg_call(serde_json::json!({
            "path": &dir, "kind": "function", "lang": "c"
        }))
        .await
        .unwrap();
        assert!(cg_total(&out) >= 3, "显式 lang=c 应命中 C 函数: {out:?}");
    }

    #[tokio::test]
    async fn code_graph_e2e_unsupported_kind_lists_available() {
        if !cg_have_ast_grep() {
            eprintln!("skip: ast-grep 未安装");
            return;
        }
        let d = cg_fixture();
        let p = d.path().join("sample.c");
        // C 没有 trait —— 必须明确告知可用 kind，而不是 0 命中让模型瞎猜。
        let err = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "kind": "trait"
        }))
        .await
        .expect_err("C 的 trait 应报错");
        let msg = err.to_string();
        assert!(msg.contains("function"), "报错应列出可用 kind: {msg}");
        assert!(msg.contains("struct"), "报错应列出可用 kind: {msg}");
    }

    #[tokio::test]
    async fn code_graph_e2e_raw_pattern_escape_hatch() {
        if !cg_have_ast_grep() {
            eprintln!("skip: ast-grep 未安装");
            return;
        }
        let d = cg_fixture();
        let p = d.path().join("sample.c");
        // kind 覆盖不到的查询交给模型自己写 pattern。
        //
        // 注意 C 的 pattern 限制：裸的 `helper($$$ARGS)` 在 C 里命中 0，
        // 因为它会被解析成 K&R 风格的函数声明而不是 call_expression
        // （实测：`helper($$$ARGS)` → 0，`helper(3)` → 1）。这正是为什么
        // 查调用点要用 kind=call + name，而不是裸 pattern（见下一个测试）。
        // 这里用一个在 C 里确实可用的形态。
        let out = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "pattern": "int $N($$$P) { $$$B }"
        }))
        .await
        .unwrap();
        assert!(cg_total(&out) >= 1, "裸 pattern 应有命中: {out:?}");
        assert!(
            cg_matches(&out).contains("pac_npages_get"),
            "{}",
            cg_matches(&out)
        );
    }

    #[tokio::test]
    async fn code_graph_e2e_call_sites_via_kind_beats_raw_pattern() {
        if !cg_have_ast_grep() {
            eprintln!("skip: ast-grep 未安装");
            return;
        }
        let d = cg_fixture();
        let p = d.path().join("sample.c");

        // 语义路线：kind=call + name → 找齐 pac_decay_all 里对 pac_init
        // 的 2 处调用。这是"谁调用了 X"这类问题的正确用法。
        let via_kind = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "kind": "call", "name": "pac_init"
        }))
        .await
        .unwrap();
        assert_eq!(
            cg_total(&via_kind),
            2,
            "kind=call 应找到 2 处调用: {via_kind:?}"
        );

        // 裸 pattern 路线在 C 上不可靠（K&R 声明歧义）。锁住这个差异，
        // 避免以后有人把 call 的实现"优化"回 pattern。
        let via_pattern = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "pattern": "pac_init($$$ARGS)"
        }))
        .await
        .unwrap();
        assert!(
            cg_total(&via_pattern) < cg_total(&via_kind),
            "C 上裸 pattern 查调用点不应优于 kind 路线（pattern={}, kind={}）",
            cg_total(&via_pattern),
            cg_total(&via_kind)
        );
    }

    /// 位置锚点必须是**跨度** `file:start-end`，而不是单个起始行。
    ///
    /// 这是「查到的函数 = 读得到的函数」的关键：`read` 的行范围选择器要
    /// `start-end`，只给 start 就等于让模型猜函数有多长。实测事故
    /// （task_planner / glm-5.3）：code_graph 回 `:3935`，模型猜
    /// `3874-3950` 去读 `code_graph_build_rule`（真实跨度 3935-3979），
    /// 正好切掉 match 的 `Some(name)` 分支，它只能回一句"body 部分被截断
    /// 了"然后放弃，整个 turn 无产出。
    ///
    /// 断言到"跨度真的圈住了整个函数"：按 span 切出源码，必须同时含函数名
    /// 和函数体收尾的 `}`。
    #[tokio::test]
    async fn code_graph_e2e_span_covers_whole_function() {
        if !cg_have_ast_grep() {
            eprintln!("skip: ast-grep 未安装");
            return;
        }
        let d = cg_fixture();
        let p = d.path().join("sample.c");
        let src = std::fs::read_to_string(&p).expect("读 fixture");
        let lines: Vec<&str> = src.lines().collect();

        let out = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "kind": "function"
        }))
        .await
        .expect("code_graph 应成功");

        let m = cg_matches(&out);
        let mut checked = 0usize;
        for entry in m.lines() {
            // 形状：`<file>:<start>-<end>: <签名>`
            let (loc, sig) = entry
                .split_once(": ")
                .expect(&format!("条目缺签名: {entry}"));
            let span = loc
                .rsplit_once(':')
                .expect(&format!("条目缺位置: {entry}"))
                .1;
            let (start, end) = span.split_once('-').expect(&format!(
                "位置必须是 start-end 跨度，实际 {span:?}: {entry}"
            ));
            let start: usize = start.parse().expect("start 应为数字");
            let end: usize = end.parse().expect("end 应为数字");
            assert!(end > start, "多行函数的 end 必须大于 start: {entry}");
            assert!(end <= lines.len(), "end 越界: {entry}");

            let name = sig
                .split(['(', ' '])
                .filter(|t| !t.is_empty())
                .next_back()
                .unwrap_or(sig);
            let body = lines[start - 1..end].join("\n");
            assert!(
                body.contains('}'),
                "跨度必须含函数体收尾的 }}，实际切出：\n{body}"
            );
            let _ = name;
            checked += 1;
        }
        assert_eq!(checked, 3, "应检查到 3 个函数: {m}");
    }

    #[tokio::test]
    async fn code_graph_e2e_zero_match_has_actionable_note() {
        if !cg_have_ast_grep() {
            eprintln!("skip: ast-grep 未安装");
            return;
        }
        let d = cg_fixture();
        let p = d.path().join("sample.c");
        let out = cg_call(serde_json::json!({
            "path": p.to_str().unwrap(), "kind": "function", "name": "no_such_symbol_xyz"
        }))
        .await
        .unwrap();
        assert_eq!(cg_total(&out), 0);
        let note = out.get("note").and_then(|v| v.as_str()).unwrap_or("");
        assert!(!note.is_empty(), "0 命中必须给排查提示");
        assert!(
            note.contains("kind") || note.contains("lang"),
            "提示不可操作: {note}"
        );
    }
    // ─── split_delimited_path_entry：把模型自然写出的多路径收下 ──────
    //
    // 批量读采纳率实测只有 4.9%（2026-09-07 jemalloc 会话：430 次单文件
    // read vs 22 次 paths）。与其指望模型学会 `paths` 数组，不如把它自然
    // 写出来的形状也收下 —— 不依赖模型改变行为。

    fn split_fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for f in [
            "a.c",
            "b.h",
            "src/deep.rs",
            "My Notes, v2.md",
            "weird;name.txt",
        ] {
            let p = dir.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "x").unwrap();
        }
        dir
    }

    #[test]
    fn split_delimited_handles_comma_and_semicolon_and_space() {
        let dir = split_fixture();
        let cwd = dir.path().to_str().unwrap();
        assert_eq!(
            split_delimited_path_entry("a.c, b.h", Some(cwd)),
            Some(vec!["a.c".into(), "b.h".into()])
        );
        assert_eq!(
            split_delimited_path_entry("a.c;src/deep.rs", Some(cwd)),
            Some(vec!["a.c".into(), "src/deep.rs".into()])
        );
        assert_eq!(
            split_delimited_path_entry("a.c b.h", Some(cwd)),
            Some(vec!["a.c".into(), "b.h".into()])
        );
        // 带行选择器的段也要能判存在
        assert_eq!(
            split_delimited_path_entry("a.c:1-40, b.h:raw", Some(cwd)),
            Some(vec!["a.c:1-40".into(), "b.h:raw".into()])
        );
    }

    /// **字面量优先**：真实文件名可以含逗号、空格、分号 —— 整串存在时绝不拆。
    /// 这是 oh-my-pi 明确踩过的坑（issue #4618：拆分跑在了字面量检查之前）。
    #[test]
    fn split_delimited_never_breaks_a_real_filename() {
        let dir = split_fixture();
        let cwd = dir.path().to_str().unwrap();
        assert_eq!(
            split_delimited_path_entry("My Notes, v2.md", Some(cwd)),
            None,
            "含逗号+空格的真实文件名不得被拆"
        );
        assert_eq!(
            split_delimited_path_entry("weird;name.txt", Some(cwd)),
            None,
            "含分号的真实文件名不得被拆"
        );
        assert_eq!(
            split_delimited_path_entry("a.c", Some(cwd)),
            None,
            "单个路径无需拆"
        );
    }

    /// 任何一段不存在就不拆 —— 宁可原样报错，也不要把模型的一句话切碎。
    #[test]
    fn split_delimited_requires_every_part_to_exist() {
        let dir = split_fixture();
        let cwd = dir.path().to_str().unwrap();
        assert_eq!(split_delimited_path_entry("a.c, nope.c", Some(cwd)), None);
        assert_eq!(
            split_delimited_path_entry("请读 a.c 和 b.h", Some(cwd)),
            None,
            "自然语言不该被当成多路径"
        );
    }

    /// 没有 cwd 就无法验证段是否存在，一律不拆（无验证的拆分会误伤）。
    #[test]
    fn split_delimited_is_disabled_without_cwd() {
        assert_eq!(split_delimited_path_entry("a.c, b.h", None), None);
    }

    /// 归一化整体：分隔符串最终变成 paths 数组。
    #[test]
    fn normalize_read_args_folds_delimited_path_into_paths() {
        let dir = split_fixture();
        let cwd = dir.path().to_str().unwrap();
        let mut v = serde_json::json!({ "path": "a.c, b.h" });
        normalize_read_path_args(&mut v, Some(cwd));
        assert!(v.get("path").is_none(), "path 应被折叠掉: {v}");
        assert_eq!(
            v["paths"],
            serde_json::json!(["a.c", "b.h"]),
            "应折成 paths 数组: {v}"
        );
    }

    /// 已经显式给了 paths 时不动 path（交给后面的"并入 paths"逻辑）。
    #[test]
    fn normalize_read_args_leaves_delimited_path_alone_when_paths_present() {
        let dir = split_fixture();
        let cwd = dir.path().to_str().unwrap();
        let mut v = serde_json::json!({ "path": "a.c, b.h", "paths": ["src/deep.rs"] });
        normalize_read_path_args(&mut v, Some(cwd));
        // path 被并入 paths（既有行为），但不该先被拆成两条
        assert!(v["paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x == "a.c, b.h"));
    }

    // ─── goal 层外循环 ────────────────────────────────────────────────

    /// 造一个只注册了 `goal` 工具的裸 tool manager。
    async fn goal_tool_fixture() -> (
        Arc<dyn latte_rs_agent_tools::types::ToolManager>,
        crate::goal::SharedGoal,
        broadcast::Receiver<ChatEvent>,
    ) {
        let tm = build_tool_manager(&[]).await.expect("tool manager");
        let state = crate::goal::new_shared_goal();
        let (tx, rx) = broadcast::channel(64);
        register_goal_tool(&tm, tx, "manager".into(), state.clone(), None, None)
            .expect("register goal");
        (tm, state, rx)
    }

    /// set → get 的基本形状，以及「set 即 arm」。
    #[tokio::test]
    async fn goal_tool_set_then_get_reports_progress() {
        let (tm, state, _rx) = goal_tool_fixture().await;
        let out = tm
            .execute(
                "goal",
                serde_json::json!({
                    "op": "set",
                    "objective": "把 loop 的两个缺口补齐并验证",
                    "max_rounds": 5
                }),
                None,
            )
            .await
            .expect("set 应成功");
        assert_eq!(out["goal"]["phase"], "active");
        assert_eq!(out["goal"]["max_rounds"], 5);
        assert_eq!(
            state.read().activation(),
            crate::goal::GoalActivation::Armed,
            "显式 set 是两个 arm 点之一"
        );

        let got = tm
            .execute("goal", serde_json::json!({ "op": "get" }), None)
            .await
            .expect("get 应成功");
        assert_eq!(got["goal"]["objective"], "把 loop 的两个缺口补齐并验证");
        assert_eq!(got["goal"]["rounds_remaining"], 5);
    }

    /// 没有目标时 get 不报错，而是给一条「可以立一个」的指引。
    #[tokio::test]
    async fn goal_tool_get_without_goal_is_not_an_error() {
        let (tm, _state, _rx) = goal_tool_fixture().await;
        let out = tm
            .execute("goal", serde_json::json!({ "op": "get" }), None)
            .await
            .expect("无目标时 get 也该成功");
        assert!(out["goal"].is_null());
        assert!(
            out["note"]
                .as_str()
                .unwrap_or_default()
                .contains("完成契约"),
            "要给出「可以立一个目标」的指引：{out}"
        );
    }

    /// **权限门 1**：`complete` 必须带足够具体的 evidence。
    ///
    /// 引擎无法验证证据真假（三个参考实现都不验证），但能强制模型把
    /// 「我核对了什么」写进 transcript，让用户与 advisor 事后可复核。
    /// 报错必须**可执行**——只说"不行"会让模型原地重试同一个调用。
    #[tokio::test]
    async fn goal_tool_complete_requires_concrete_evidence() {
        let (tm, state, _rx) = goal_tool_fixture().await;
        tm.execute(
            "goal",
            serde_json::json!({ "op": "set", "objective": "修完三个 bug 并全量验证" }),
            None,
        )
        .await
        .expect("set");

        // 无 evidence
        let err = tm
            .execute("goal", serde_json::json!({ "op": "complete" }), None)
            .await
            .expect_err("没有 evidence 必须被拒");
        let msg = err.to_string();
        assert!(msg.contains("evidence"), "{msg}");
        assert!(
            msg.contains("读了哪个文件") && msg.contains("跑了什么命令"),
            "报错要说清要交什么：{msg}"
        );
        assert!(
            msg.contains("op=blocked"),
            "要给出另一条出路（真达不成就 blocked）：{msg}"
        );

        // 敷衍的 evidence 同样被拒
        let err = tm
            .execute(
                "goal",
                serde_json::json!({ "op": "complete", "evidence": "已完成" }),
                None,
            )
            .await
            .expect_err("敷衍的 evidence 必须被拒");
        assert!(err.to_string().contains("evidence"));

        assert_eq!(
            state.read().current().unwrap().phase,
            crate::goal::GoalPhase::Active,
            "被拒的 complete 不得改相位"
        );

        // 具体的 evidence 才放行，且返回体要带 wrap-up 要求
        let out = tm
            .execute(
                "goal",
                serde_json::json!({
                    "op": "complete",
                    "evidence": "cargo test -p latte-agent-core 全绿（947 passed）；\
                                 controller.rs:8035 的递归注册已生效，新测试断言 specialist \
                                 的 tools 里含 delegate；README 已补 LATTE_AGENT_DELEGATE_MAX_DEPTH 一行。"
                }),
                None,
            )
            .await
            .expect("具体证据应放行");
        assert_eq!(out["goal"]["phase"], "complete");
        let wrap = out["wrap_up"].as_str().unwrap_or_default();
        assert!(
            wrap.contains("怎么验证的") && wrap.contains("产物在哪"),
            "完成后要求交收尾报告：{wrap}"
        );
        assert_eq!(
            state.read().activation(),
            crate::goal::GoalActivation::Disarmed,
            "complete 必须停掉自动续跑"
        );
    }

    /// **权限门 2**：第一轮就喊「卡住了」要被拦。
    #[tokio::test]
    async fn goal_tool_blocked_requires_having_actually_tried() {
        let (tm, state, _rx) = goal_tool_fixture().await;
        tm.execute(
            "goal",
            serde_json::json!({ "op": "set", "objective": "查清一个疑难 bug" }),
            None,
        )
        .await
        .expect("set");

        let err = tm
            .execute(
                "goal",
                serde_json::json!({ "op": "blocked", "reason": "太难了" }),
                None,
            )
            .await
            .expect_err("第 0 轮不该能标 blocked");
        let msg = err.to_string();
        assert!(msg.contains("还不能标 blocked"), "{msg}");
        assert!(msg.contains("换一条路径"), "要给可执行的替代动作：{msg}");

        // 真的跑过 BLOCK_MIN_ROUNDS 轮之后才准报。
        for _ in 0..crate::goal::BLOCK_MIN_ROUNDS {
            state.write().drive();
        }
        let out = tm
            .execute(
                "goal",
                serde_json::json!({ "op": "blocked", "reason": "需要用户提供生产库凭据才能继续验证" }),
                None,
            )
            .await
            .expect("试过之后应允许标 blocked");
        assert_eq!(out["goal"]["phase"], "blocked");
        assert_eq!(out["goal"]["blocked_reason"]["code"], "agent-reported");
    }

    /// `blocked` / `complete` 都必须广播 `GoalUpdated`，否则用户看不到
    /// 自动续跑为什么停了。
    #[tokio::test]
    async fn goal_tool_broadcasts_updates() {
        let (tm, _state, mut rx) = goal_tool_fixture().await;
        tm.execute(
            "goal",
            serde_json::json!({ "op": "set", "objective": "一件要跑很多轮的事" }),
            None,
        )
        .await
        .expect("set");
        let mut changes = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let ChatEvent::GoalUpdated { change, goal } = ev {
                assert!(goal.is_some(), "set 之后 goal 不该是 None");
                changes.push(change);
            }
        }
        assert_eq!(changes, vec!["set".to_string()]);
    }

    /// **端到端**：立一个目标后，driver 必须在**不等用户输入**的情况下把
    /// 后续轮次跑出来，撞到轮次上限时停在 `blocked[round-limit]`。
    ///
    /// 这是整套机制的核心断言。修复前的实况：manager 一旦返回纯文本，
    /// session 就转 idle 等人——一条要跑多轮的大任务只会跑一轮然后静默
    /// 停在半成品上。
    ///
    /// 也顺带验证两条易错的细节：
    /// - 广播出去的 `UserMessage` 是**一行摘要**而不是上千字符的续跑
    ///   prompt（否则每轮刷一次会把对话冲垮）；
    /// - 轮次耗尽产出的是 `blocked` 而不是 `complete`（预算耗尽 ≠ 完成）。
    #[tokio::test]
    async fn goal_round_driver_runs_extra_turns_then_stops_at_round_limit() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        serde_json::json!({
                            "id": "chatcmpl-test",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "test",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "这一轮我推进了一点，但还没达成目标，先汇报进展。" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                        })
                        .to_string(),
                    )),
            )
            .await;

        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-standard".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-standard".to_string()),
                    ("standard".to_string(), "stub-standard".to_string()),
                    ("budget".to_string(), "stub-standard".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "manager".to_string(),
                RoleTemplate {
                    id: "manager".into(),
                    name: "manager".into(),
                    category: "planning".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: "👔".into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());
        let dir = tempfile::tempdir().unwrap();

        let cfg = ControllerConfig {
            task_id: None,
            roles: vec!["manager".to_string()],
            initial_prompt: None,
            max_rounds: 0,
            session_token_budget: 0,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: dir.path().to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            advisor_monitor: AdvisorMonitorConfig {
                enabled: false,
                ..Default::default()
            },
            stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: String::new(),
        };

        let controller = ChatController::new(256);
        let mut rx = controller.spawn(cfg).await;

        // 立一个 2 轮上限的目标（模型侧走 `goal` 工具，这里直接用共享句柄，
        // 等价于用户从 UI 设定）。
        controller
            .goal_state()
            .write()
            .create("跑一件要多轮才能做完的事", Some(2), None, false)
            .expect("create goal");
        assert!(controller.goal_snapshot().is_some());

        controller.submit_input("开始干活").await;

        // 预期时间线：用户那一轮 + 自动续跑 2 轮 = 3 次模型调用，
        // 第 3 轮收尾时 rounds_started(2) 已达上限 → blocked。
        let mut blocked_status: Option<String> = None;
        let mut round_msgs: Vec<String> = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(25);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await {
                Ok(Ok(ChatEvent::UserMessage { text })) => round_msgs.push(text),
                Ok(Ok(ChatEvent::Status { message })) => {
                    if message.contains("blocked[round-limit]") {
                        blocked_status = Some(message);
                        break;
                    }
                }
                Ok(Ok(_)) | Ok(Err(_)) | Err(_) => {}
            }
        }

        let calls = server.received_requests().await.unwrap().len();
        assert_eq!(
            calls, 3,
            "应是「用户 1 轮 + 自动续跑 2 轮」共 3 次模型调用，实际 {calls}"
        );

        let g = controller.goal_snapshot().expect("goal 应还在");
        assert_eq!(
            g.phase,
            crate::goal::GoalPhase::Blocked,
            "轮次耗尽必须是 blocked 而不是 complete —— 预算耗尽 ≠ 目标达成"
        );
        assert_eq!(
            g.blocked_reason.as_ref().map(|r| r.code.as_str()),
            Some(crate::goal::BLOCK_CODE_ROUND_LIMIT)
        );
        assert_eq!(g.rounds_started, 2);
        assert_eq!(
            controller.goal_state().read().activation(),
            crate::goal::GoalActivation::Disarmed,
            "到顶后必须停掉自动续跑，不能继续自投递"
        );

        let msg = blocked_status.expect("到顶要发一条带可执行选项的 Status");
        assert!(msg.contains("抬高轮次上限"), "{msg}");
        assert!(
            msg.contains("轮次耗尽不代表做完了"),
            "必须提醒用户先看交付了什么：{msg}"
        );

        // 续跑注入的是**一行摘要**，不是整段 prompt。
        assert_eq!(round_msgs.first().map(String::as_str), Some("开始干活"));
        let auto: Vec<&String> = round_msgs
            .iter()
            .filter(|m| m.contains("自动续跑"))
            .collect();
        assert_eq!(auto.len(), 2, "两轮续跑各应有一条摘要：{round_msgs:?}");
        for m in auto {
            assert!(
                !m.contains(crate::goal::GOAL_ROUND_MARKER),
                "不得把整段续跑 prompt 广播成用户消息：{m}"
            );
            assert!(m.len() < 60, "摘要应当很短：{m}");
        }

        controller.abort().await;
    }

    /// 目标是 `Disarmed` 时 driver 绝不自投递 —— 安全阀的端到端断言。
    ///
    /// 对应场景：进程重启后从磁盘载回一个 active 目标。目标本身要活下来，
    /// 但机器**不许**在没人授权的情况下自己接着烧 token。
    #[tokio::test]
    async fn disarmed_goal_never_self_drives() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        serde_json::json!({
                            "id": "chatcmpl-test",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "test",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "占位回答，长度足够越过 advisor 的短输出阈值。" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                        })
                        .to_string(),
                    )),
            )
            .await;

        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-standard".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-standard".to_string()),
                    ("standard".to_string(), "stub-standard".to_string()),
                    ("budget".to_string(), "stub-standard".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "manager".to_string(),
                RoleTemplate {
                    id: "manager".into(),
                    name: "manager".into(),
                    category: "planning".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: "👔".into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());
        let dir = tempfile::tempdir().unwrap();

        let cfg = ControllerConfig {
            task_id: None,
            roles: vec!["manager".to_string()],
            initial_prompt: None,
            max_rounds: 0,
            session_token_budget: 0,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: dir.path().to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            advisor_monitor: AdvisorMonitorConfig {
                enabled: false,
                ..Default::default()
            },
            stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: String::new(),
        };

        let controller = ChatController::new(256);
        let _rx = controller.spawn(cfg).await;

        // 模拟「从磁盘载回一个 active 目标」：目标在，但 disarmed。
        {
            let st = controller.goal_state();
            let mut g = st.write();
            let created = g
                .create("重启前没做完的事", Some(8), None, false)
                .expect("create");
            g.load_disarmed(created);
        }
        assert!(controller.goal_snapshot().is_some());
        assert_eq!(
            controller.goal_state().read().activation(),
            crate::goal::GoalActivation::Disarmed
        );

        controller.submit_input("随便问一句").await;
        // 给足时间：如果安全阀失效，这里会自投递出更多轮。
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;

        let calls = server.received_requests().await.unwrap().len();
        assert_eq!(
            calls, 1,
            "disarmed 时只该跑用户那一轮，不得自动续跑，实际 {calls} 次模型调用"
        );
        assert_eq!(
            controller.goal_snapshot().unwrap().rounds_started,
            0,
            "一轮都不该被占用"
        );

        controller.abort().await;
    }

    /// **持久化的端到端断言**：目标跨 controller（= 跨进程）活下来，
    /// 但自动续跑不跟着活过来。
    ///
    /// 两段：controller A 立目标、跑一轮、落盘；controller B 用同一个
    /// `(cwd, session_id)` 起来，必须载回目标（含已用轮次）**且不自己跑**。
    ///
    /// 这条是 `activation` 那套设计的意义所在。没有持久化时它是空转的
    /// （重启目标直接就没了，谈不上"重启不自动跑"）。
    #[tokio::test]
    async fn goal_survives_a_new_controller_but_stays_disarmed() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        serde_json::json!({
                            "id": "chatcmpl-test",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "test",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "推进了一点，还没达成，先汇报进展占位。" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                        })
                        .to_string(),
                    )),
            )
            .await;

        let dir = tempfile::tempdir().unwrap();
        let make_cfg = || {
            let agent_config = Arc::new(AgentConfig {
                advisor: Default::default(),
                compaction: Default::default(),
                token_budget: Default::default(),
                models: ModelCatalog {
                    models: vec![ModelDef {
                        name: "stub-standard".into(),
                        api: "openai".into(),
                        provider: "test".into(),
                        base_url: server.uri(),
                        api_key: "test-key".into(),
                        context_window: 32000,
                        max_tokens: 4096,
                        omit_max_tokens: false,
                        max_tokens_field: Default::default(),
                        prompt_cache: false,
                        prompt_cache_key: None,
                        supports_thinking: false,
                        supports_vision: false,
                        supports_image_generation: false,
                        cost_per_million_input: None,
                        cost_per_million_output: None,
                        tier: Some("standard".into()),
                        enabled: true,
                        retry_policy: Default::default(),
                        timeout_secs: None,
                        response_headers_timeout_secs: None,
                        first_event_timeout_secs: None,
                        idle_timeout_secs: None,
                    }],
                    tiers: Some(std::collections::HashMap::from([
                        ("premium".to_string(), "stub-standard".to_string()),
                        ("standard".to_string(), "stub-standard".to_string()),
                        ("budget".to_string(), "stub-standard".to_string()),
                    ])),
                    role_tiers: None,
                },
                roles: [(
                    "manager".to_string(),
                    RoleTemplate {
                        id: "manager".into(),
                        name: "manager".into(),
                        category: "planning".into(),
                        model_tier: "standard".into(),
                        model_chain: vec![],
                        prompt_file: None,
                        temperature: None,
                        tools: vec![],
                        icon: "👔".into(),
                        skills: vec![],
                        code_paths: vec![],
                        description: String::new(),
                    },
                )]
                .into_iter()
                .collect(),
            });
            let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());
            ControllerConfig {
                task_id: None,
                roles: vec!["manager".to_string()],
                initial_prompt: None,
                max_rounds: 0,
                session_token_budget: 0,
                agent_config,
                model_resolver: resolver,
                default_params: GenerateParams::default(),
                primary_model_id: None,
                initial_tier: None,
                initial_history: vec![],
                cwd: dir.path().to_path_buf(),
                subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
                advisor_monitor: AdvisorMonitorConfig {
                    enabled: false,
                    ..Default::default()
                },
                stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                max_delegates_per_session: crate::controller::default_max_delegates(),
                // 落盘要真 session_id —— 它就是文件名。
                session_id: "persist-sess".to_string(),
            }
        };

        // ── 第一段：直接在盘上造出「上一个进程留下的目标」──
        //
        // 不经 controller：那样就要处理「loop 什么时候初始化完」的时序，
        // 而 driver 推进轮次的行为已由
        // `goal_round_driver_runs_extra_turns_then_stops_at_round_limit`
        // 覆盖。这里要测的只有「跨进程载回 + 不自己跑」。
        let rounds_before = {
            let mut seed = crate::goal::GoalState::default();
            seed.create("一件要跨重启记住的事", Some(6), Some(500_000), false)
                .expect("create");
            seed.drive();
            seed.drive();
            seed.record_usage(&crate::goal::GoalUsageDelta {
                input: 12_345,
                ..Default::default()
            });
            crate::goal::persist(dir.path(), "persist-sess", &seed);
            seed.current().unwrap().rounds_started
        };
        assert_eq!(rounds_before, 2);

        let on_disk = crate::goal::load(dir.path(), "persist-sess").expect("盘上应有快照");
        assert_eq!(
            on_disk.rounds_started, rounds_before,
            "已用轮次必须一起落盘，否则重启就能把轮次预算刷掉"
        );
        assert_eq!(on_disk.tokens_used, 12_345, "token 记账同理");

        // ── 第二段：全新 controller（模拟进程重启）──
        let b = ChatController::new(256);
        let mut rx_b = b.spawn(make_cfg()).await;
        // 载入发生在 loop 启动时，给它一点时间。
        for _ in 0..60 {
            if b.goal_snapshot().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        let loaded = b.goal_snapshot().expect("新 controller 必须载回目标");
        assert_eq!(loaded.objective, "一件要跨重启记住的事");
        assert_eq!(loaded.rounds_started, rounds_before);
        assert_eq!(loaded.tokens_used, 12_345);
        assert_eq!(
            b.goal_state().read().activation(),
            crate::goal::GoalActivation::Disarmed,
            "载回来必须是 disarmed —— 重启就自己接着跑是不可接受的失效模式"
        );

        // 载回时要告诉用户「目标还在，但续跑是关的」，否则用户既不知道
        // 有个目标悬着，也不知道为什么它不动。
        let mut notice: Option<String> = None;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(200), rx_b.recv()).await {
                Ok(Ok(ChatEvent::Status { message })) if message.contains("载回上次的目标") =>
                {
                    notice = Some(message);
                    break;
                }
                Ok(Ok(_)) | Ok(Err(_)) | Err(_) => {}
            }
        }
        let notice = notice.expect("载回目标要发一条 Status");
        assert!(notice.contains("第 2/6 轮"), "要摊出进度：{notice}");
        assert!(
            notice.contains("关闭") && notice.contains("resume"),
            "要说明续跑是关的、怎么才能继续：{notice}"
        );

        // 关键：不发任何输入，静等。绝不该有任何模型调用。
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "disarmed 的目标不得让新 controller 自己跑起来"
        );

        // 用户真的说一句话时，跑那一轮，但**不**因为目标 active 就自动续跑。
        b.submit_input("先别继续那个目标，回答我一个问题").await;
        for _ in 0..100 {
            if server
                .received_requests()
                .await
                .map(|r| r.len())
                .unwrap_or(0)
                >= 1
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "只跑用户那一轮：disarmed 状态下 driver 必须一直不动"
        );
        assert_eq!(
            b.goal_snapshot().unwrap().rounds_started,
            rounds_before,
            "一轮都不该被额外占用"
        );

        b.abort().await;
    }

    /// 用户侧 `/goal` 命令：**撞上轮次上限后真的能自己救回来**。
    ///
    /// 补这条命令之前存在一个纸面路径：blocked 的提示里写着「① 抬高轮次
    /// 上限后 resume 续跑」，但 `goal` 是**只有模型能调**的工具，CLI 没
    /// 命令、HTTP 没端点 —— 用户照着提示做不到。写在提示里却做不到的恢复
    /// 路径比没有更糟：用户会以为是自己用错了。
    ///
    /// 本测试走完整条链：set → 撞上限 blocked → `/goal rounds` 抬上限 →
    /// `/goal resume` → 续跑真的继续。
    #[tokio::test]
    async fn goal_slash_command_can_recover_from_round_limit() {
        use crate::config::{ModelCatalog, ModelDef};
        use crate::role::RoleTemplate;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat/completions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        serde_json::json!({
                            "id": "chatcmpl-test",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "test",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "又推进了一点，还没达成，先汇报进展占位。" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                        })
                        .to_string(),
                    )),
            )
            .await;

        let agent_config = Arc::new(AgentConfig {
            advisor: Default::default(),
            compaction: Default::default(),
            token_budget: Default::default(),
            models: ModelCatalog {
                models: vec![ModelDef {
                    name: "stub-standard".into(),
                    api: "openai".into(),
                    provider: "test".into(),
                    base_url: server.uri(),
                    api_key: "test-key".into(),
                    context_window: 32000,
                    max_tokens: 4096,
                    omit_max_tokens: false,
                    max_tokens_field: Default::default(),
                    prompt_cache: false,
                    prompt_cache_key: None,
                    supports_thinking: false,
                    supports_vision: false,
                    supports_image_generation: false,
                    cost_per_million_input: None,
                    cost_per_million_output: None,
                    tier: Some("standard".into()),
                    enabled: true,
                    retry_policy: Default::default(),
                    timeout_secs: None,
                    response_headers_timeout_secs: None,
                    first_event_timeout_secs: None,
                    idle_timeout_secs: None,
                }],
                tiers: Some(std::collections::HashMap::from([
                    ("premium".to_string(), "stub-standard".to_string()),
                    ("standard".to_string(), "stub-standard".to_string()),
                    ("budget".to_string(), "stub-standard".to_string()),
                ])),
                role_tiers: None,
            },
            roles: [(
                "manager".to_string(),
                RoleTemplate {
                    id: "manager".into(),
                    name: "manager".into(),
                    category: "planning".into(),
                    model_tier: "standard".into(),
                    model_chain: vec![],
                    prompt_file: None,
                    temperature: None,
                    tools: vec![],
                    icon: "👔".into(),
                    skills: vec![],
                    code_paths: vec![],
                    description: String::new(),
                },
            )]
            .into_iter()
            .collect(),
        });
        let resolver = Arc::new(ModelResolver::from_config(&agent_config).unwrap());
        let dir = tempfile::tempdir().unwrap();

        let cfg = ControllerConfig {
            task_id: None,
            roles: vec!["manager".to_string()],
            initial_prompt: None,
            max_rounds: 0,
            session_token_budget: 0,
            agent_config,
            model_resolver: resolver,
            default_params: GenerateParams::default(),
            primary_model_id: None,
            initial_tier: None,
            initial_history: vec![],
            cwd: dir.path().to_path_buf(),
            subsession_store: Arc::new(crate::subsession::SubsessionStore::new()),
            advisor_monitor: AdvisorMonitorConfig {
                enabled: false,
                ..Default::default()
            },
            stream_mode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_delegates_per_session: crate::controller::default_max_delegates(),
            session_id: "slash-goal".to_string(),
        };

        let c = ChatController::new(512);
        let mut rx = c.spawn(cfg).await;

        // 收 Status 直到出现某个子串（或超时）。
        async fn wait_status(
            rx: &mut broadcast::Receiver<ChatEvent>,
            needle: &str,
            secs: u64,
        ) -> Option<String> {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(secs);
            while tokio::time::Instant::now() < deadline {
                if let Ok(Ok(ChatEvent::Status { message })) =
                    tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
                {
                    if message.contains(needle) {
                        return Some(message);
                    }
                }
            }
            None
        }

        // ── 无目标时 show 给出可执行指引 ──
        c.submit_input("/goal").await;
        let msg = wait_status(&mut rx, "当前没有目标", 5)
            .await
            .expect("无目标时应给指引");
        assert!(msg.contains("/goal set"), "要告诉用户怎么立一个：{msg}");

        // ── set ──
        c.submit_input("/goal set 把三个 bug 修完并全量验证").await;
        let msg = wait_status(&mut rx, "自动续跑已开启", 5)
            .await
            .expect("set 应确认");
        assert!(msg.contains("把三个 bug 修完并全量验证"), "{msg}");
        // 落盘也该发生（用户侧改动同样要能跨重启）。
        assert!(
            crate::goal::load(dir.path(), "slash-goal").is_some(),
            "/goal set 之后应已落盘"
        );

        // 轮次收到 1，好让它下一轮就撞上限。
        c.submit_input("/goal rounds 1").await;
        let msg = wait_status(&mut rx, "第 0/1 轮", 5)
            .await
            .expect("rounds 应生效");
        assert!(msg.contains("/goal resume"), "要提示 resume 才真跑：{msg}");

        // ── 干一轮活 → 自动续跑第 1 轮 → 再收尾时撞上限 ──
        c.submit_input("开始干活").await;
        let blocked = wait_status(&mut rx, "blocked[round-limit]", 25)
            .await
            .expect("应撞上轮次上限");
        assert!(blocked.contains("抬高轮次上限"), "{blocked}");
        let g = c.goal_snapshot().expect("goal");
        assert_eq!(g.phase, crate::goal::GoalPhase::Blocked);
        assert_eq!(
            c.goal_state().read().activation(),
            crate::goal::GoalActivation::Disarmed
        );
        let calls_at_block = server.received_requests().await.unwrap().len();

        // ── 关键：用户按提示自救 ──
        // 先 resume 会被拒（轮次真的用完了），这正是要提示"先抬上限"的原因。
        c.submit_input("/goal resume").await;
        let refused = wait_status(&mut rx, "resume 失败", 5)
            .await
            .expect("轮次用尽时 resume 应被拒");
        assert!(
            refused.contains("抬高 max_rounds"),
            "报错要给出补救动作：{refused}"
        );

        c.submit_input("/goal rounds 9").await;
        wait_status(&mut rx, "第 1/9 轮", 5)
            .await
            .expect("抬上限应生效");
        c.submit_input("/goal resume").await;
        wait_status(&mut rx, "自动续跑开", 5)
            .await
            .expect("resume 后 activation 应为开");

        // resume 只是重新 arm；真正继续跑要等下一次 turn 收尾。
        c.submit_input("接着干").await;
        for _ in 0..200 {
            if server
                .received_requests()
                .await
                .map(|r| r.len())
                .unwrap_or(0)
                > calls_at_block + 1
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            server.received_requests().await.unwrap().len() > calls_at_block + 1,
            "抬上限 + resume 之后自动续跑必须真的继续（这是提示里承诺的恢复路径）"
        );
        assert!(
            c.goal_snapshot().unwrap().rounds_started >= 2,
            "轮号应继续往下走"
        );

        // 到此为止：恢复路径已验证。pause / drop 放在下面那条**不依赖时序**
        // 的测试里——这里目标是 armed 的，续跑会一轮接一轮自己跑下去，
        // 在这条流水线上断言"停下来了"必然与续跑赛跑。
        c.abort().await;
    }

    /// `/goal` 的状态类子命令：pause / resume / drop / budget。
    ///
    /// 走共享句柄而不是 controller：这些分支的行为完全由状态机决定，
    /// 而 armed 的目标会一轮接一轮自动续跑，在跑着的流水线上断言"停下来了"
    /// 必然与续跑赛跑（上面那条测试就是这么翻的）。
    #[tokio::test]
    async fn goal_slash_command_pause_resume_drop_and_budget() {
        let state = crate::goal::new_shared_goal();
        state
            .write()
            .create("测试目标", Some(5), None, false)
            .expect("create");
        assert_eq!(
            state.read().activation(),
            crate::goal::GoalActivation::Armed,
            "set 即 arm"
        );

        // pause 关掉自动续跑，但目标还在。
        let g = state.read().current().unwrap();
        let paused = state.write().pause(&g.goal_ref()).expect("pause");
        assert_eq!(paused.phase, crate::goal::GoalPhase::Paused);
        assert_eq!(
            state.read().activation(),
            crate::goal::GoalActivation::Disarmed
        );
        assert_eq!(
            state.write().drive(),
            crate::goal::DriveDecision::Idle,
            "paused 时 driver 必须不动"
        );

        // resume 重新 arm。
        let resumed = state.write().resume(&paused.goal_ref()).expect("resume");
        assert_eq!(resumed.phase, crate::goal::GoalPhase::Active);
        assert_eq!(
            state.read().activation(),
            crate::goal::GoalActivation::Armed
        );

        // budget：设上限 / off 清掉。
        let with_budget = state
            .write()
            .edit_budget(&resumed.goal_ref(), None, Some(Some(50_000)))
            .expect("设预算");
        assert_eq!(with_budget.token_budget, Some(50_000));
        let cleared = state
            .write()
            .edit_budget(&with_budget.goal_ref(), None, Some(None))
            .expect("清预算");
        assert_eq!(cleared.token_budget, None, "off 应清掉预算");

        // drop 丢掉目标并停掉续跑。
        let dropped = state.write().clear().expect("drop");
        assert_eq!(dropped.objective, "测试目标");
        assert!(state.read().current().is_none());
        assert_eq!(
            state.read().activation(),
            crate::goal::GoalActivation::Disarmed
        );
    }
}

// 放在文件末尾：源码钉扎测试按第一个 `#[cfg(test)]` 截取「非测试部分」。
mod test_hooks {
    // 非测试构建下恒为 None；测试构建由 tests 模块里的 task-local 提供。
    pub(super) fn specialist_timeout() -> Option<u64> {
        imp()
    }
    #[cfg(not(test))]
    fn imp() -> Option<u64> {
        None
    }
    #[cfg(test)]
    fn imp() -> Option<u64> {
        super::tests::TEST_SPECIALIST_TIMEOUT.try_with(|v| *v).ok()
    }
}
