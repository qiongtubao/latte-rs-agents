// REST + SSE client for latte-agent-ui. All chat endpoints now require a
// per-tab `session_id`; this module owns a module-level `currentSessionId`
// and attaches it to every request automatically. The session itself is
// persisted in localStorage so a tab refresh reattaches to the same
// chat history without a server roundtrip.
//
// All backend access goes through the active ChatTransport (contract C1,
// see transport.ts) — this module is the only facade UI code calls.

import { getHost } from "./host";
import { getTransport, HttpSseTransport, HttpError } from "./transport";
import { stageStore } from "./stages/stageStore";

/** Realm-agnostic HttpError check: the editor's TauriIpcTransport runs in
 * the host page's JS realm, so errors it throws are never `instanceof`
 * this module's HttpError class. Accept the duck-typed shape
 * (`name === "HttpError"` + numeric `status`) that transport throws for
 * HTTP-style failures (e.g. session not found → 404). Behavior in plain
 * browser/CLI mode is unchanged. */
function isHttpError(e: unknown): e is HttpError {
  return (
    e instanceof HttpError ||
    (typeof e === "object" &&
      e !== null &&
      (e as { name?: unknown }).name === "HttpError" &&
      typeof (e as { status?: unknown }).status === "number")
  );
}

export interface RoleInfo {
  id: string;
  name: string;
  icon: string;
}

export interface SessionInfo {
  session_id: string;
  role: string;
  model: string | null;
  tier: string;
  available_sessions: SessionSummary[];
  available_roles: RoleInfo[];
  /** true when the user pressed ⏸ and the session is frozen. */
  is_paused: boolean;
  /** true when this process still has a workflow running on the session. */
  workflow_active?: boolean;
}


export interface SessionSummary {
  session_id: string;
  /** First user message, truncated; "(no user message yet)" before first send. */
  preview: string;
  /** User-assigned display name; falls back to preview when absent. */
  label?: string | null;
  initial_role: string;
  created_at_unix_ms: number;
  last_activity_unix_ms: number;
  restored?: boolean;
  /** true when the user pressed ⏸ and the session is frozen. */
  is_paused: boolean;
}
export interface TraceSummary {
  session_id: string;
  path: string;
  size_bytes: number;
  modified_unix: number;
}

// ─── Role editor（角色编辑器） ──────────────────────────────────────

/** `GET /api/roles/config` 返回的单个角色条目。 */
export interface RoleConfigEntry {
  id: string;
  name: string;
  category: string;
  icon: string;
  model_tier: string;
  model_chain: string[];
  temperature: number | null;
  tools: string[];
  skills: string[];
  code_paths: string[];
  prompt_file: string | null;
  prompt_path: string | null;
  config_path: string;
  prompt: string;
}

export interface RolesConfig {
  roles: RoleConfigEntry[];
  available_tools: string[];
  /** 角色编辑器的「模型链」下拉框数据源。详见后端 `AvailableModel`。 */
  available_models: AvailableModel[];
  tiers: string[];
  workspace_path: string;
  agents_config_path: string;
  sessions_path: string;
}

/** 角色编辑器「模型链」下拉框的单个选项。
 * 后端与 `GET /api/models` 同源（磁盘 entries，不去重），只取下拉框
 * 需要的字段。`source` 是 "project" / "global" / "catalog" 之一。
 * `key`（provider/name）用于区分同名多条 —— 项目层与全局层各有一份
 * 文件时，两条 `name` 相同但 `key + source` 不同。 */
export interface AvailableModel {
  /** 模型 id —— 选中后写入 `model_chain` 的字符串。 */
  name: string;
  /** 厂商标识。UI 用 `provider/name` 显示，比单 name 更易区分同名
   * 模型在不同厂商下的实例。 */
  provider: string;
  source: string;
  /** 复合键 `provider/name`。 */
  key: string;
}

/** `POST /api/roles/config` 请求体。 */
export interface RoleConfigSave {
  id: string;
  name: string;
  icon: string;
  model_tier: string;
  model_chain: string[];
  temperature: number | null;
  tools: string[];
  code_paths: string[];
  prompt: string;
}


export async function getRolesConfig(): Promise<RolesConfig> {
  return getTransport().request("GET", "/api/roles/config");
}

export async function saveRoleConfig(
  body: RoleConfigSave,
): Promise<RoleConfigEntry> {
  return getTransport().request("POST", "/api/roles/config", body);
}

/** POST /api/roles — 创建新角色。返回新建的 RoleConfigEntry。 */
export async function createRole(
  body: { id: string; name: string },
): Promise<RoleConfigEntry> {
  return getTransport().request("POST", "/api/roles", body);
}

/** DELETE /api/roles/:id — 删除角色。 */
export async function deleteRole(id: string): Promise<void> {
  await getTransport().request("DELETE", `/api/roles/${encodeURIComponent(id)}`);
}

// ─── TodoUpdated（todo 工具进度）──
// 后端完成 todo 工具调用后广播的全量清单（整表替换语义，无 diff）。
// sub_id：主会话为 null/缺省；delegate/workflow 子会话为字符串。
export type TodoTaskStatus = "pending" | "in_progress" | "completed" | "abandoned";
export interface TodoTask {
  content: string;
  status: TodoTaskStatus;
}
export interface TodoPhase {
  name: string;
  tasks: TodoTask[];
}

export type RoleFinishStatus = "ok" | "failed" | "timeout" | "cancelled" | "waiting";

/** New events carry status explicitly. Archived events predate that field, so
 * only those fall back to the legacy detail text. */
export function effectiveRoleFinishStatus(event: {
  status?: RoleFinishStatus | string;
  detail: string;
}): RoleFinishStatus {
  if (event.status === "ok" || event.status === "failed" || event.status === "timeout" || event.status === "cancelled" || event.status === "waiting") {
    return event.status;
  }
  const detail = event.detail.toLowerCase();
  if (detail.includes("timed out") || detail.includes("timeout")) return "timeout";
  if (detail.includes("cancelled") || detail.includes("canceled") || detail.includes("terminated by user")) return "cancelled";
  if (detail.includes("error") || detail.includes("failed")) return "failed";
  return "ok";
}

// ChatEvent —— Rust enum ChatEvent 的 JSON 表示（discriminated union）。
// 字段命名沿用 Rust（snake_case）。
export type ChatEvent =
  | { type: "RoleTurn"; role_id: string; content: string; is_complete: boolean; sub_id?: string }
  | { type: "Status"; message: string }
  | { type: "Prompt"; icon: string; role_id: string; model_id: string }
  | { type: "Paused"; reason: string }
  | { type: "Resumed" }
  | { type: "RoundStarted"; round: number }
  | { type: "RoundEnded"; round: number }
  // sub_id 标识本次运行所属的 subsession（delegate / workflow
  // speaker）；同一 role 可被并行 workflow 步同时委派，起止事件
  // 按 (role_id, sub_id) 配对。主 session 角色的 turn 不带 sub_id。
  | { type: "RoleStarted"; role_id: string; detail: string; sub_id?: string | null }
  | { type: "RoleFinished"; role_id: string; detail: string; status?: RoleFinishStatus; sub_id?: string | null }
  // 单角色被单独暂停/恢复（多角色 HIL）。区别于 Paused/Resumed
  // （整会话）。UI 据此渲染角色的「已暂停」标记与暂停/恢复切换。
  | { type: "RolePaused"; role_id: string }
  | { type: "RoleResumed"; role_id: string }
  | { type: "Done" }
  | { type: "Error"; kind?: unknown; message: string; sub_id?: string }
  | { type: "RoleList"; roles: RoleInfo[] }
  | { type: "ContextCleared" }
  | { type: "SessionInfo"; task_id: string; state: string; turn: number; roles: RoleInfo[] }
  | { type: "UserMessage"; text: string }
  // 工具事件的 sub_id 标识调用所属的 subsession（delegate /
  // workflow speaker 路径后端填真实值；主 session 角色不带）。
  // 前端按 sub_id 精确归属到 subagent 的 executing 行，不再只按
  // role_id 猜；旧归档/直连接口缺省时退回 role 归属。
  | { type: "ToolUse"; role_id: string; tool_name: string; args: string; sub_id?: string | null }
  | { type: "ToolError"; role_id: string; tool_name: string; error: string; sub_id?: string | null }
  /** `output_complete:false` means result is a bounded preview, not complete validation evidence. */
  | { type: "ToolResult"; role_id: string; tool_name: string; result: string; output_complete?: boolean; output_bytes?: number; artifact?: string; sub_id?: string | null }
  | { type: "ImageGenerated"; role_id: string; path: string; prompt: string }
  // plan 工具提交的任务候选：manager 调 plan 后广播，UI 弹窗勾选导入
  // 看板。tasks 与 POST /api/tasks/import 的 ImportTask 同构。
  | { type: "PlanProposed"; role_id: string; plan_id: string; requires_outline?: boolean; tasks: ImportTask[] }
  // ask 工具抛出的选择题：manager/角色调 ask 后广播，UI 弹出选择框。
  // wait=false（顶层 turn）：用户提交后把选择结果作为下一条 user 消息
  // （sendMessage）回喂角色；wait=true（workflow/delegate 子代理阻塞
  // 等待）：答案 POST 到 /api/chat/choice-answer 直达等待方。
  | {
      type: "ChoiceRequested";
      role_id: string;
      choice_id: string;
      question: string;
      multi?: boolean;
      layout?: string; // "grid" | "" (list)
      allow_upload?: boolean;
      wait?: boolean;
      /** ask 附带的学习文档：项目内相对路径（卡片文档块标题用）。 */
      document_path?: string;
      /** 学习文档的 markdown 全文（卡片内渲染用；前端经 renderMarkdown
       *  渲染，markdown-it `html: false` 转义原始 HTML，与聊天正文同一
       *  安全口径）。空/缺失 = 不渲染文档块。 */
      document_markdown?: string;
      options: ChoiceOption[];
      /** **多题弹框**：一次问 N 道，渲染成一个弹框、收齐后一次提交。
       *  空/缺省 = 单题形态（用上面的 question/options/multi/…）。
       *  非空时以本数组为准；上面那几个单题字段只是**第一题**的兼容
       *  降级视图（旧前端读到的仍是一道能答的题）。 */
      questions?: ChoiceQuestion[];
    }
  | { type: "ChoiceCancelled"; choice_id: string }
  | { type: "DelegateStarted"; from_role: string; to_role: string; task: string; sub_id: string; wf_id?: string | null }
  | { type: "DelegateFinished"; from_role: string; to_role: string; status: string; summary: string; sub_id: string; wf_id?: string | null }
  | { type: "WorkflowStarted"; name: string; topic: string; wf_id: string; series_position?: [number, number] }
  | { type: "WorkflowStep"; wf_id: string; step_id: string; description: string; index: number; total: number; role_id: string; task: string }
  | { type: "WorkflowTurn"; wf_id: string; step_id: string; role_id: string; content: string; round: number }
  | { type: "WorkflowFinished"; name: string; wf_id: string; status: string; summary: string }
  // Turn soft-timeout warning. The driver emits this when a turn
  // has been running past its `soft_timeout_secs` but is still
  // alive — the UI shows a "继续等待 / 终止当前任务" prompt and
  // flips `turn_cancel_flag` server-side on the second choice. The
  // hard kill fires at `hard_timeout_secs` as a safety net.
  | {
      type: "TimeoutWarning";
      role_id: string;
      elapsed_secs: number;
      soft_timeout_secs: number;
      hard_timeout_secs: number;
      sub_id?: string;
    }
  | {
      type: "SelfLoopEvent";
      kind: string;
      iteration: number;
      message: string;
      screenshot?: string;
      data?: unknown;
    }
  | {
      /** **工具参数死循环/反复报错**时的人工介入弹窗（latte-agent-core
       * `tool_fix` 模块，Scheme A 触发的 HIL）。`malformed_args` 是模型
       * 最近一次送出的坏 JSON（已经本地启发式 / subsession 修复都救不
       * 回来），用户在前端改完后通过 `sendChoiceAnswer(choice_id, …)`
       * 直达挂起方——后端 `prune_failed_rounds` 会把前 N 轮纠错历史
       * 裁掉、注一条「工具参数已由人工修正」进 messages，单步正确执行。
       *
       * 与 `ChoiceRequested` 的关系：复用同一条 choice 路由（`POST
       * /api/chat/choice-answer` + `prompt-dismiss`），所以前端不必新
       * 增任何网络层。`wait=false` 是 fire-and-forget 形态（不挂起、
       * 仅通知），按 status pill 展示，不弹模态框——与 `ChoiceRequested.wait`
       * 语义一致。
       *
       * `role_id` / `tool_name` 是给人看的；`choice_id` 是路由键（不要
       * 自己拼，**完全沿用后端生成的稳定 id**，否则取消/作答都会落到
       * 错的挂起项上、模型侧表现为没收到答案）。 */
      type: "ToolFixRequested";
      role_id: string;
      choice_id: string;
      tool_name: string;
      malformed_args: string;
      error_detail: string;
      wait?: boolean;
    }
  // todo 工具调用完成后广播的全量 todo 清单（整表替换；空 phases =
  // 列表被清空）。不变量：至多一个 in_progress。主会话 sub_id 为空；
  // delegate/workflow 子会话带 sub_id（各自独立清单，UI 分行展示）。
  | { type: "TodoUpdated"; phases: TodoPhase[]; sub_id?: string | null }
  // plan mode（只读规划模式）开关：active=true 时模型侧工具收敛为只读
  // （read/search/ask/plan/todo 等），产出是 plan 提案走 PlanProposed
  // 审批流。回放历史里也有此事件，取最后一条恢复状态。
  | { type: "PlanModeChanged"; active: boolean }
  /** bash 后台 job 起止（async 启动或前台超时转后台的命令）。
   *  status: running / completed / stopped。 */
  | {
      type: "BackgroundJob";
      job_id: string;
      status: string;
      command: string;
      cwd?: string;
      exit_code?: number;
      elapsed_secs: number;
      detail?: string;
      role_id?: string;
      sub_id?: string;
    };
export interface SelfLoopEvent {
  kind: "started" | "iteration" | "log" | "screenshot" | "done" | "error";
  iteration: number;
  message: string;
  screenshot?: string;
  data?: unknown;
  timestamp_unix_ms: number;
}

// ─── Session-id plumbing ───────────────────────────────────────────────
//
// 多 tab 共享：同 origin 两 tab 共享同一个 localStorage key（**不是**不同
// entries——前述注释有误，已修），共享 LS 下的当前 session_id。两 tab
// 冷启动都调 `ensureSession()` 会在各自模块态走一遍 createSession，
// 服务端建两份独立 session、LS 被后写者覆盖、其中一会话变成服务端
// 孤儿。三层防护：
//
//   1. `ensureSession` 自己：**in-flight Promise 缓存**——同一 tab 重复
//      调复用同一 promise；同 origin 跨 tab 用 BroadcastChannel（不可用
//      时回退 storage 事件）互相告知"已有 X"。
//   2. `persistSessionId` / `createSession` / `forkSession` / `deleteSession`
//      调后 `announceSession(action, id)` 让其他 tab 跟上。
//   3. 收到跨 tab 的「activated」若 id 不同 → 同步切换；「deleted」若删的
//      是当前 → 清态并触发 ensureSession 重建。
//
// 单 tab 行为不变；BroadcastChannel 在不支持的环境（SSR / jsdom 老版 /
// 不安全上下文）下被吞，无功能退化。
const DEFAULT_SESSION_STORAGE_KEY = "latte-agent-ui-session-id";
function sessionStorageKey(): string {
  return getHost()?.sessionKey ?? DEFAULT_SESSION_STORAGE_KEY;
}
let currentSessionId: string | null = null;

/** 跨 tab 同步总线（`activated`/`created`/`deleted`）。
 *  不可用环境（SSR / 老 jsdom / 不安全上下文）降级为本地模块态 no-op。 */
type SessionAction = "activated" | "created" | "deleted";
let _sessionBus: BroadcastChannel | null = null;
const _sessionBusListeners = new Set<(a: SessionAction, id: string) => void>();
function getSessionBus(): BroadcastChannel | null {
  if (typeof window === "undefined" || typeof BroadcastChannel === "undefined") {
    return null;
  }
  if (_sessionBus) return _sessionBus;
  try {
    _sessionBus = new BroadcastChannel("latte-agent-session-bus");
  } catch {
    return null;
  }
  _sessionBus.onmessage = (e) => {
    const data = (e as MessageEvent).data as
      | { action?: unknown; sessionId?: unknown }
      | null;
    if (
      !data ||
      typeof data.action !== "string" ||
      typeof data.sessionId !== "string"
    ) {
      return;
    }
    for (const fn of _sessionBusListeners) {
      fn(data.action as SessionAction, data.sessionId);
    }
  };
  return _sessionBus;
}
/** 给其他 tab 广播（best-effort）。 */
export function announceSession(action: SessionAction, sessionId: string): void {
  getSessionBus()?.postMessage({ action, sessionId });
}
/** 订阅跨 tab 事件，返回退订函数。 */
export function onSessionEvent(
  fn: (a: SessionAction, id: string) => void,
): () => void {
  _sessionBusListeners.add(fn);
  return () => {
    _sessionBusListeners.delete(fn);
  };
}

export function getCurrentSessionId(): string | null {
  return currentSessionId;
}

export async function listSessions(): Promise<SessionSummary[]> {
  return getTransport().request("GET", "/api/sessions");
}

export async function createSession(): Promise<string> {
  const info = await getTransport().request<SessionInfo>("POST", "/api/sessions", {});
  persistSessionId(info.session_id);
  announceSession("created", info.session_id);
  return info.session_id;
}

export function switchSession(sessionId: string): void {
  currentSessionId = sessionId;
}

/** Fork a new session from a prefix of `sourceSessionId`'s visible
 * history. `events` is the ordered ChatEvent stream up to and including
 * the message the user right-clicked. The server clones this prefix as
 * the new session's visible history and reconstructs the agent context
 * from it. Returns the new session id (also persisted to localStorage). */
export async function forkSession(
  sourceSessionId: string,
  events: ChatEvent[],
): Promise<string> {
  const info = await getTransport().request<SessionInfo>(
    "POST",
    "/api/sessions/fork",
    { source_session_id: sourceSessionId, events },
  );
  persistSessionId(info.session_id);
  announceSession("created", info.session_id);
  return info.session_id;
}

/** Rename a session (empty label clears the custom name). */
export async function renameSession(
  sessionId: string,
  label: string,
): Promise<void> {
  await getTransport().request("POST", "/api/session/label", {
    session_id: sessionId,
    label,
  });
}
export async function deleteSession(sessionId: string): Promise<void> {
  await getTransport().request(
    "DELETE",
    `/api/sessions?id=${encodeURIComponent(sessionId)}`,
  );
  // 让其它 tab 跟上：当前指向被删 session 的 tab 清态 + 重建。
  announceSession("deleted", sessionId);
}

// ─── Prompt-dismissal bus ───────────────────────────────────────────
//
// 两 tab 都看到了同一个 prompt card（A 弹 B 也弹）；A 答完 dismiss，
// B 的卡必须同 tab 删除——单靠 server 端 PROMPTS/pending-asks 删除
// 不够，因为 B 的 DOM 卡是本地状态、不会自己消失。`dismissPrompt` /
// `importTasks(plan_id)` 在 server 落盘清理后向本 bus 广播 "dismissed"，
// 监听器调 `chat.removePrompt(id)` 摘掉本地卡 + 关闭 plan/choice 弹窗。
// 跨 tab BroadcastChannel 不可用时降级 no-op（单 tab 用不到）。
const PROMPT_DISMISS_CHANNEL = "latte-agent-prompt-dismiss";
let _promptDismissBus: BroadcastChannel | null = null;
const _promptDismissListeners = new Set<(promptId: string) => void>();
function getPromptDismissBus(): BroadcastChannel | null {
  if (typeof window === "undefined" || typeof BroadcastChannel === "undefined") {
    return null;
  }
  if (_promptDismissBus) return _promptDismissBus;
  try {
    _promptDismissBus = new BroadcastChannel(PROMPT_DISMISS_CHANNEL);
  } catch {
    return null;
  }
  _promptDismissBus.onmessage = (e) => {
    // A legacy bare ID can refer to a different session. Leave that card
    // for the next server replay instead of hiding it in every tab.
    const msg: unknown = e.data;
    if (!msg || typeof msg !== "object" || !("promptId" in msg)) return;
    if (!currentSessionId || !("sessionId" in msg) || msg.sessionId !== currentSessionId) return;
    const id = msg.promptId;
    if (typeof id !== "string") return;
    for (const fn of _promptDismissListeners) fn(id);
  };
  return _promptDismissBus;
}
/** 通知其他 tab：「promptId」这条弹框刚被 dismiss/import 了，请摘卡。 */
export function announcePromptDismissed(promptId: string, sessionId = currentSessionId): void {
  if (sessionId) getPromptDismissBus()?.postMessage({ promptId, sessionId });
}
/** 订阅跨 tab prompt-dismissed 事件，返回退订函数。 */
export function onPromptDismissed(fn: (promptId: string) => void): () => void {
  getPromptDismissBus();
  _promptDismissListeners.add(fn);
  return () => {
    _promptDismissListeners.delete(fn);
  };
}

/** Persist the active session id both in module state and localStorage
 * so a reload reattaches to the same session. */
export function persistSessionId(sessionId: string): void {
  currentSessionId = sessionId;
  if (typeof window !== "undefined") {
    window.localStorage.setItem(sessionStorageKey(), sessionId);
  }
}

/**
 * First-mount hook: reuse a previously persisted session id if the
 * server still knows it; otherwise mint a new one and persist it.
 * Idempotent — safe to call on every reload.
 */
// ensureSession in-flight Promise 缓存：同一 tab 重复调复用同一 promise
// （并发 mount 也只跑一次 createSession）。跨 tab 由 BroadcastChannel
// `announceSession("created", id)` 让其他 tab 跟上 + 后续 persistSessionId
// 写入 LS。
let _ensureSessionInflight: Promise<string> | null = null;
export async function ensureSession(): Promise<string> {
  if (_ensureSessionInflight) return _ensureSessionInflight;
  _ensureSessionInflight = _ensureSessionImpl();
  try {
    return await _ensureSessionInflight;
  } finally {
    // resolve 后清缓存，让后续 ensureSession 走「读 LS → 复用」的快路径。
    // create 完成 + persistSessionId 已写过 LS，下次调用直接命中。
    _ensureSessionInflight = null;
  }
}
async function _ensureSessionImpl(): Promise<string> {
  const ls = typeof window !== "undefined" ? window.localStorage : null;
  const persisted = ls?.getItem(sessionStorageKey()) ?? null;
  if (persisted) {
    try {
      await getTransport().request(
        "GET",
        `/api/session?id=${encodeURIComponent(persisted)}`,
      );
      currentSessionId = persisted;
      return persisted;
    } catch (e) {
      // Only an HTTP error means "server forgot the session"; network
      // failures propagate like before (main shows fatal).
      if (!isHttpError(e)) throw e;
      ls?.removeItem(sessionStorageKey());
    }
  }
  const id = await createSession();
  persistSessionId(id);
  return id;
}

// 跨 tab 事件：其他 tab 创建 / 切换 / 删除 session 时跟上。
onSessionEvent((action, id) => {
  // 当前 tab 没有激活的 session（或本地指向被删的那个）：无主，跨 tab
  // 通知不起作用——保持 ensureSession 自然恢复路径。
  if (!currentSessionId) return;
  if (action === "deleted") {
    if (currentSessionId === id) {
      // 被删的恰好是我们指向的：清态 + LS + 触发重建。
      currentSessionId = null;
      if (typeof window !== "undefined") {
        window.localStorage.removeItem(sessionStorageKey());
      }
      // 重建不阻塞当前调用栈——主线程外异步触发，确保 UI 不卡。
      void ensureSession().catch(() => {
        // 重建失败下次再试；这里只 swallow 让调用栈继续。
      });
    }
    return;
  }
  if (action === "created" || action === "activated") {
    // 其他 tab 切到一个 session：跟随，避免每个 tab 各持一份 LS 漂移。
    if (currentSessionId !== id) {
      currentSessionId = id;
      if (typeof window !== "undefined") {
        window.localStorage.setItem(sessionStorageKey(), id);
      }
    }
  }
});

/** Forget the current session id locally — used when the user clicks
 * "New Session". Server-side sessions persist until reload. */
export function clearLocalSessionId(): void {
  currentSessionId = null;
  if (typeof window !== "undefined") {
    window.localStorage.removeItem(sessionStorageKey());
  }
}

// ─── REST helpers ──────────────────────────────────────────────────────

function chatBody(extra: Record<string, unknown>): Record<string, unknown> {
  // Always stamp session_id; backend uses it to route to the right
  // ChatController. If somehow null the backend falls back to a 400
  // and the caller (the chat panel) surfaces it.
  return currentSessionId
    ? { session_id: currentSessionId, ...extra }
    : extra;
}

export async function getSession(): Promise<SessionInfo> {
  if (!currentSessionId) throw new Error("no session id; call ensureSession() first");
  return getTransport().request(
    "GET",
    `/api/session?id=${encodeURIComponent(currentSessionId)}`,
  );
}

/** Fetch the archived ChatEvent log for a session — used to restore
 * the chat panel contents after switching sessions. */
export async function getSessionHistory(sessionId: string): Promise<ChatEvent[]> {
  return getTransport().request(
    "GET",
    `/api/session/history?id=${encodeURIComponent(sessionId)}`,
  );
}

export async function getRoles(): Promise<RoleInfo[]> {
  return getTransport().request("GET", "/api/roles");
}

// ─── advisor 全局开关 ────────────────────────────────────────────

export interface AdvisorState {
  /** 生效值（project 层显式声明优先于全局层文件）。 */
  enabled: boolean;
  /** project 层显式声明值；非 null 时全局开关被项目覆盖。 */
  project_override: boolean | null;
  /** 全局开关的持久化文件路径。 */
  file: string;
}

/** GET /api/advisor — advisor 全局开关状态。 */
export async function getAdvisor(): Promise<AdvisorState> {
  return getTransport().request("GET", "/api/advisor");
}

/** PUT /api/advisor — 设置 advisor 全局开关（写全局层 agents.d/advisor.toml）。 */
export async function putAdvisor(enabled: boolean): Promise<AdvisorState> {
  return getTransport().request("PUT", "/api/advisor", { enabled });
}

// ─── 自动上下文压缩设置 ──────────────────────────────────────────

/** `[compaction]` 一层的原始声明；每个字段可缺省（= 未配置，交给下层）。 */
export interface CompactionSection {
  enabled?: boolean | null;
  threshold_ratio?: number | null;
  keep_recent_turns?: number | null;
  summary_max_tokens?: number | null;
  max_passes?: number | null;
  sections?: string[] | null;
}

/** 生效参数（后端已算完 env > project > global > 默认的优先级与钳位）。 */
export interface CompactionEffective {
  enabled: boolean;
  threshold_ratio: number;
  keep_recent_turns: number;
  summary_max_tokens: number;
  max_passes: number;
  sections: string[];
}

export interface CompactionState {
  effective: CompactionEffective;
  project: CompactionSection;
  global: CompactionSection;
  /** 被环境变量接管的字段名——面板上要标灰，改了不生效。 */
  env_overrides: string[];
  project_file: string;
  global_file: string;
}

/** GET /api/compaction — 生效的压缩参数与各层声明。 */
export async function getCompaction(): Promise<CompactionState> {
  return getTransport().request("GET", "/api/compaction");
}

/**
 * PUT /api/compaction — 写指定层并**立刻热生效**。
 * `target` 省略即写项目层；字段缺省 = 不配置（交给下层/默认）。
 */
export async function putCompaction(
  patch: CompactionSection,
  target: "project" | "global" = "project",
): Promise<CompactionState> {
  return getTransport().request("PUT", "/api/compaction", { target, ...patch });
}

export async function sendMessage(message: string): Promise<void> {
  await getTransport().request("POST", "/api/chat/send", chatBody({ message }));
}

/** 阻塞中的 ask（`ChoiceRequested.wait=true`，workflow/delegate 子代理
 * 正挂起等回答）的答案直达通道：经后端 choice 路由直接交给等待方，
 * 而不是另起一轮 user 消息。返回 false = 无匹配挂起项（已答/超时/
 * 服务重启），调用方应降级为 `sendMessage` 回喂。 */
export async function sendChoiceAnswer(
  choiceId: string,
  answer: string,
  questionId?: string,
): Promise<boolean> {
  try {
    await getTransport().request(
      "POST",
      "/api/chat/choice-answer",
      chatBody(
        questionId
          ? { choice_id: choiceId, answer, question_id: questionId }
          : { choice_id: choiceId, answer },
      ),
    );
    return true;
  } catch (err) {
    if (err instanceof HttpError && err.status === 404) return false;
    throw err;
  }
}

export function sendWorkflowTimeoutDecision(
  choiceId: string,
  action: "advisor" | "continue" | "abort" | "verify_write" | "confirm_command",
): Promise<{ analysis?: string; verified_writes?: number; command_confirmed?: boolean } | undefined> {
  return getTransport().request(
    "POST",
    "/api/chat/choice-answer",
    chatBody({ choice_id: choiceId, answer: action }),
  );
}

/** GET /api/chat/pending-prompts —— 本 session 仍未被用户处理的弹框
 *  事件（阻塞 ask + 非阻塞 ask/plan），以普通 ChatEvent 形式返回。
 *
 *  为什么 history 不够：SSE 只在**新建连接**时补发挂起弹框，而
 *  `clear() + replayEvents(history)` 会把弹框卡片连未提交状态一起抹
 *  掉；broadcast lag（连接没断）与被 MAX_LOG 挤出去的早期事件更是
 *  history 里都没有。所以每次重放之后都要显式补这一份。 */
export async function getPendingPrompts(sessionId: string): Promise<ChatEvent[]> {
  return getTransport().request(
    "GET",
    `/api/chat/pending-prompts?id=${encodeURIComponent(sessionId)}`,
  );
}

/** POST /api/chat/prompt-dismiss —— 用户已处理某个非阻塞弹框（提交
 *  选择 / 跳过 / 导入清单），销账后重连不再补发僵尸框。幂等。 */
export async function dismissPrompt(promptId: string): Promise<void> {
  const sessionId = currentSessionId;
  await getTransport().requestText("POST", "/api/chat/prompt-dismiss", chatBody({ prompt_id: promptId }));
  // 跨 tab 通知：另一 tab 也看到了同一张卡，本地状态不会自己消失。
  announcePromptDismissed(promptId, sessionId);
}

export async function sendCommand(command: string): Promise<void> {
  await getTransport().request("POST", "/api/chat/command", chatBody({ command }));
}

/** Cancel only the in-flight turn (the one currently waiting on the
 *  LLM). Distinct from deleting the session: cancel preserves the
 *  session and history, just drops the current run_turn future and
 *  lets the user type a new message. Wired to the
 *  `TimeoutWarning` prompt's "终止当前任务" button. */
export async function cancelTurn(): Promise<void> {
  await getTransport().request("POST", "/api/chat/cancel-turn", chatBody({}));
}

/** Terminate a *single* dispatch (subsession) without touching its
 *  siblings. Wired to the subsession context menu's「终止此分派」.
 *
 *  Why this exists separately from `cancelTurn`: a DAG parallel wave
 *  runs several dispatches at once (e.g. design_and_plan's
 *  req_review ‖ code_review). Cancelling the whole turn to stop one
 *  stuck dispatch also throws away the sibling that may have been
 *  running for 10+ minutes.
 *
 *  Resolves `false` when the backend reports 404 — the dispatch had
 *  already finished (benign race: it completed between right-click
 *  and confirm). Callers should tell the user rather than treating
 *  it as an error. */
export async function cancelSubagent(subId: string): Promise<boolean> {
  try {
    await getTransport().request(
      "POST",
      "/api/chat/cancel-turn",
      chatBody({ sub_id: subId }),
    );
    return true;
  } catch {
    return false;
  }
}

/** Abort the entire session immediately (all in-flight turns, all
 *  subagents, all workflows). The session is torn down and cannot
 *  be resumed. Equivalent to clicking "delete session" but without
 *  removing the archived logs. Kept as a programmatic API; the chat
 *  toolbar no longer surfaces a dedicated 终止 button (pause/resume
 *  only). Still used by the delete-session flow server-side. */
export async function abortSession(): Promise<void> {
  await getTransport().request("POST", "/api/chat/abort", chatBody({}));
}

/** Pause the session. The current session + history are preserved; the
 *  next turn is held until `resumeSession()` is called. Wired to the
 *  "⏸ 暂停" button. The backend echoes a `Paused` ChatEvent. */
export async function pauseSession(): Promise<void> {
  await getTransport().request("POST", "/api/chat/pause", chatBody({}));
}

/** Resume a paused session. The backend echoes a `Resumed` ChatEvent. */
export async function resumeSession(): Promise<void> {
  await getTransport().request("POST", "/api/chat/resume", chatBody({}));
}

/** Session-level 暂停（用户按 ⏸）：打开 session gate。非流式模型请求会在继续后重试同一轮；已产生输出的流式调用、工具和后续 turn 在安全边界暂停。 */
export async function pauseSessionV2(): Promise<void> {
  await getTransport().request("POST", "/api/chat/pause-session", chatBody({}));
}

/** Session-level 恢复，与 `pauseSessionV2` 配对。广播 `Resumed`。 */
export async function resumeSessionV2(): Promise<void> {
  await getTransport().request("POST", "/api/chat/resume-session", chatBody({}));
}

/** Pause a single role (multi-role HIL). Orthogonal to `pauseSession()`:
 *  the paused role is skipped each round while the others keep running.
 *  The backend echoes a `RolePaused` ChatEvent. */
export async function pauseRole(role_id: string): Promise<void> {
  await getTransport().request("POST", "/api/chat/pause-role", chatBody({ role_id }));
}

/** Resume a single individually-paused role. Counterpart to `pauseRole()`.
 *  The backend echoes a `RoleResumed` ChatEvent. */
export async function resumeRole(role_id: string): Promise<void> {
  await getTransport().request("POST", "/api/chat/resume-role", chatBody({ role_id }));
}

export async function switchRole(role_id: string): Promise<void> {
  await getTransport().request("POST", "/api/chat/role", chatBody({ role_id }));
}

/** 切换 stream/non-stream 模式。`stream=true` 时模型逐 token 推送
 *  RoleTurn{is_complete:false} 增量事件；`false` 时走非流式（整段返回）。
 *  运行时切换，对当前 session 立即生效。 */
export async function setStreamMode(stream: boolean): Promise<void> {
  await getTransport().request("POST", "/api/chat/stream-mode", chatBody({ stream }));
}

/** 切换 plan mode（只读规划模式）：`active=true` 时模型侧工具收敛为
 *  只读（read/search/ask/plan/todo 等），产出是 plan 提案走
 *  PlanProposed 审批流。成功 202；后端广播 `PlanModeChanged` 事件
 *  驱动 UI 态（回放历史同样有此事件）。 */
export async function setPlanMode(sessionId: string, active: boolean): Promise<void> {
  await getTransport().request("POST", "/api/chat/plan-mode", { session_id: sessionId, active });
}

export async function listTraces(): Promise<TraceSummary[]> {
  return getTransport().request("GET", "/api/traces");
}

export async function readTrace(session_id: string): Promise<{ session_id: string; events: unknown[] }> {
  return getTransport().request("GET", `/api/traces/${encodeURIComponent(session_id)}`);
}

// ─── Logs ────────────────────────────────────────────────────────────────
export interface LogFile {
  file: string;
  size: number;
  modified: number;
  lines: string[];
}

/** GET /api/logs — 列出 cwd/.latte/ui-sessions/ 下所有日志文件。 */
export async function listLogs(): Promise<LogFile[]> {
  return getTransport().request("GET", "/api/logs");
}
// (读取指定日志文件直接调用 getTransport().request，无需单独包装：避免 1 行 wrapper)

// ─── SSE ────────────────────────────────────────────────────────────────

export function subscribeEvents(
  onEvent: (e: ChatEvent) => void,
  onConnectionStatus: (status: "connected" | "disconnected") => void,
  onResync?: () => void,
): { disconnect: () => void; reconnect: () => void } {
  let unsubscribe: (() => void) | null = null;
  let subscribed = false;

  const connect = (): void => {
    if (!currentSessionId) {
      // Caller forgot to ensureSession() — surface as "disconnected" so
      // the UI pill asks the user to reload. Better than silently
      // subscribing to the wrong tab's events.
      onConnectionStatus("disconnected");
      return;
    }
    const t = getTransport();
    if (t instanceof HttpSseTransport) {
      // Keep the status pill semantics of the old inline EventSource
      // code: "connected" on open, "disconnected" on error.
      t.onConnectionStatus = (s) => {
        if (s === "disconnected") subscribed = false;
        onConnectionStatus(s);
      };
    } else {
      // Contract C1 has no status channel; once a custom transport
      // accepted the subscription we consider it connected.
      onConnectionStatus("connected");
    }
    // conversation-stage-logs: fan the same ChatEvent stream into the
    // Stage store so <StageList/> can render the stage tree, WITHOUT
    // disturbing the existing consumer (chat.handleEvent). Guarded so a
    // reducer error can never break the legacy chat handler.
    const routedOnEvent = (ev: ChatEvent): void => {
      try {
        stageStore.getState().applyEvent(ev);
      } catch (err) {
        console.error("[stageStore] applyEvent failed", err);
      }
      onEvent(ev);
    };
    unsubscribe = t.subscribeEvents(currentSessionId, routedOnEvent, onResync);
    subscribed = true;
  };

  connect();

  return {
    disconnect: () => {
      if (unsubscribe) {
        unsubscribe();
        unsubscribe = null;
      }
      subscribed = false;
    },
    reconnect: () => {
      if (subscribed) return;
      connect();
    },
  };
}

export function subscribeSelfLoop(onEvent: (e: SelfLoopEvent) => void): () => void {
  return getTransport().subscribeSelfLoop(onEvent);
}

export async function startSelfLoop(task: string, max_iterations: number): Promise<void> {
  await getTransport().request("POST", "/api/self-loop/start", { task, max_iterations });
}

/** Fetch the subsession event log for a delegate call.
 *  @param limit 最多返回 N 条事件（默认 100）；0 表示全部（慎用，可能超大）。
 */
export async function fetchSubsession(subId: string, limit = 100): Promise<unknown[]> {
  const q = `?id=${encodeURIComponent(subId)}&limit=${limit}`;
  return getTransport().request("GET", `/api/subsessions${q}`);
}


export async function stopSelfLoop(): Promise<void> {
  await getTransport().request("POST", "/api/self-loop/stop");
}

// ─── Tools ───────────────────────────────────────────────────────────
//
// 工具目录的唯一事实来源在后端 `latte_agent_core::tool_docs`；这里的类型与
// `latte-agent-ui-server/src/tools.rs::ToolEntry` 一一对应。
export interface ToolEntry {
  /** 注册名，也是 `.latte/tools.d/<id>.md` 的文件名。 */
  id: string;
  /** UI 展示用短标签（`code_graph` → `Code Graph`）。 */
  label?: string;
  /** 分组：builtin | dynamic | package_alias | mcp。 */
  kind: string;
  enabled: boolean;
  /** 完整描述（模型随 schema 读到的那份）。 */
  description?: string;
  /** 一句话简介（description 的首行/首句）。 */
  brief?: string;
  /** 磁盘上是否已有 md 文档。 */
  has_doc?: boolean;
  /** 文档来源：project | global | none。 */
  doc_source?: string;
  /** 注册点：dynamic 为函数名，mcp 为 server 命令。 */
  registered_by?: string;
}

/** GET /api/tools 返回 `{tools, disabled, mcp_servers}`（旧 schema 的裸数组也兼容）。 */
export interface ToolsListResponse {
  tools: ToolEntry[];
  disabled?: string[];
  /** 已连接的外部 MCP server 命令列表。 */
  mcp_servers?: string[];
}

/** GET /api/tools：列出所有可用工具 + enabled 状态。 */
export async function listTools(): Promise<ToolEntry[]> {
  const resp = await getTransport().request<ToolEntry[] | ToolsListResponse>(
    "GET",
    "/api/tools",
  );
  // 兼容两种返回形态
  return Array.isArray(resp) ? resp : resp.tools;
}

/** GET /api/tools：同时要 mcp_servers 时用这个（裸数组形态下为空列表）。 */
export async function listToolsWithMeta(): Promise<ToolsListResponse> {
  const resp = await getTransport().request<ToolEntry[] | ToolsListResponse>(
    "GET",
    "/api/tools",
  );
  return Array.isArray(resp) ? { tools: resp, mcp_servers: [] } : resp;
}

/**
 * POST /api/tools/:id/toggle：切换工具启用状态（写 `.latte/tools.yaml`）。
 *
 * 注意方法与路径：后端只注册了 `POST /api/tools/:id/toggle`（见
 * `latte-agent-ui-server/src/lib.rs` 的路由表）。这里曾误写成
 * `PATCH /api/tools/:id`，导致面板上的启用/禁用开关与批量操作全部
 * 405/404 静默失败。
 */
export async function setToolEnabled(id: string, enabled: boolean): Promise<void> {
  await getTransport().request(
    "POST",
    `/api/tools/${encodeURIComponent(id)}/toggle`,
    { enabled },
  );
}

/**
 * `GET /api/tools/:id/doc` 的返回：工具的模型侧说明。
 *
 * 模型运行时看到的完整说明 = 注册描述（`description`，随 schema 下发）
 * + 可选的项目/全局 md（`.latte/tools.d/<id>.md`，由 core 追加）。
 * 后端按「首行/首句是简介，其余是详情」把它拆成 `brief` + `builtin_detail`
 * （注册描述侧）与 `summary` + `content`（磁盘 md 侧，编辑缓冲）。
 */
export interface ToolDocResponse {
  id: string;
  /** UI 展示用短标签。 */
  label?: string;
  /** 一句话简介：md 写过 `<!-- SUMMARY -->` 用它，否则取注册描述的首行/首句。 */
  brief: string;
  /** 注册描述里简介之后的部分。模型总能看到，但不可在面板里编辑。 */
  builtin_detail: string;
  /** 磁盘 md 的 SUMMARY 段原文，可能为空。**编辑缓冲用**，别直接当简介展示。 */
  summary: string;
  /** 磁盘 md 的正文原文（Markdown + 模板，未渲染）。**编辑缓冲用**。 */
  content: string;
  /** 模板按当前上下文渲染后的详情；非模板时与 `content` 相同。 */
  rendered_content?: string;
  /** `content` 里是否用到了 `{{…}}` 模板语法。 */
  is_template?: boolean;
  /** 模板可用变量名（`{{CWD}}` 之类）。 */
  template_vars?: string[];
  /** 模板可用布尔开关名（`{{#if has_eval}}` 之类）。 */
  template_flags?: string[];
  /** 是否可编辑保存；当前所有工具均支持项目覆盖。 */
  editable: boolean;
  /** 文档来源：project（项目）| global（全局）| none（无文档）。 */
  source: "project" | "global" | "none" | string;
  /** 实际文件路径；无文件时为项目写入提示路径。 */
  path: string;
  /** 实际命中的文档 id：走别名回退时与 `id` 不同（`mcp_call` → `mcp`）。 */
  matched_id?: string;
  /** 完整注册描述（`brief` + `builtin_detail` 的原始形态）。 */
  description: string;
  /** 工具分组：builtin / dynamic / package_alias / mcp。 */
  kind: string;
  /** 项目层 / 全局层各自的文档落点（项目层在前），与 models 面板同一套分层语义。 */
  layers?: ToolDocLayerInfo[];
}

/** 单层文档状态。`exists=false` 时 `path` 是将要写入的路径。 */
export interface ToolDocLayerInfo {
  layer: "project" | "global" | string;
  exists: boolean;
  path: string;
  /** 命中的文档 id（别名回退时与工具 id 不同）。 */
  matched_id: string;
  /** 是否是当前生效的那一层。 */
  active: boolean;
}

/** 写入目标层，与 models 的 `target` 同名同义。 */
export type ToolDocTarget = "project" | "global";

/** PUT / DELETE /api/tools/:id/doc 的返回。 */
export interface PutToolDocResponse {
  /** 实际写入（或删除）的文件路径。 */
  path: string;
  /** 实际落到哪一层。 */
  source?: ToolDocTarget | string;
  /** 就地刷新了几个活跃会话的工具描述（>0 表示不用新建 session 就已生效）。 */
  refreshed_managers: number;
}

/** GET /api/tools/:id/doc —— 读取工具的模型侧 Markdown 文档 + 可编辑标志。 */
export async function getToolDoc(id: string): Promise<ToolDocResponse> {
  return getTransport().request(
    "GET",
    `/api/tools/${encodeURIComponent(id)}/doc`,
  );
}

/**
 * PUT /api/tools/:id/doc —— 写入工具的模型侧 Markdown 文档。
 *
 * body 为 JSON `{ summary: string, content: string }`。写入项目
 * `<cwd>/.latte/tools.d/<id>.md`，并就地刷新活跃会话的工具描述
 * （返回 `refreshed_managers` 即刷新了几个会话）。所有工具均可编辑。
 */
export async function putToolDoc(
  id: string,
  summary: string,
  content: string,
  target: ToolDocTarget = "project",
): Promise<PutToolDocResponse> {
  const resp = await getTransport().request<PutToolDocResponse | null>(
    "PUT",
    `/api/tools/${encodeURIComponent(id)}/doc`,
    { summary, content, target },
  );
  // 老后端返回空 body（204/200 无内容），按「没有热更新」处理。
  return resp ?? { path: "", refreshed_managers: 0 };
}

/**
 * DELETE /api/tools/:id/doc?target=… —— 删掉指定层的文档。
 *
 * 删项目层后若全局层还有文档，运行时自动回落到全局层。幂等：文件本来就没有
 * 也返回成功。
 */
export async function deleteToolDoc(
  id: string,
  target: ToolDocTarget = "project",
): Promise<PutToolDocResponse> {
  const resp = await getTransport().request<PutToolDocResponse | null>(
    "DELETE",
    `/api/tools/${encodeURIComponent(id)}/doc?target=${target}`,
  );
  return resp ?? { path: "", refreshed_managers: 0 };
}

// ─── Models ──────────────────────────────────────────────────────────
//
// `ModelDef` 字段跟后端 `latte-agent-core::config::ModelDef` 一一对应（snake_case）。
// `model_name` 字段已被 core 移除（合并进 `id`）；面板渲染和编辑表单用 `id` 即可。

export interface ModelDef {
  enabled?: boolean;
  name: string;
  api: string;
  provider: string;
  base_url: string;
  api_key: string;
  context_window: number;
  max_tokens: number;
  supports_thinking?: boolean;
  supports_vision?: boolean;
  supports_image_generation?: boolean;
  cost_per_million_input?: number | null;
  cost_per_million_output?: number | null;
  tier?: string | null;
  timeout_secs?: number | null;
  response_headers_timeout_secs?: number | null;
  first_event_timeout_secs?: number | null;
  idle_timeout_secs?: number | null;

}

/** `ModelWithSource` = `ModelDef` + 主键 + 来源标识 + 文件位置。
 * `source` 是 `"project"`（项目 `.latte/models.d/`）、`"global"`（全局
 * `~/.latte/models.d/`）或 `"catalog"`（只在内存，未落盘）。
 * `file_path` 是 disk 扫描拿到的实际绝对路径；空串表示 model 只在
 * 内存 catalog 里（创建后未保存）。
 */
export interface ModelWithSource extends ModelDef {
  key: string;
  source: "project" | "global" | "catalog";
  file_path: string;
}

export interface ModelsListResponse {
  models: ModelWithSource[];
  tiers: Record<string, string>;
  project_models_dir: string;
  global_models_dir: string;
}

/** GET /api/models：列出所有 model。 */
export async function listModels(): Promise<ModelsListResponse> {
  return getTransport().request("GET", "/api/models");
}
export async function createModel(def: ModelDef): Promise<ModelWithSource> {
  return getTransport().request("POST", "/api/models", def);
}

export async function updateModel(
  key: string,
  def: Partial<ModelDef>,
  target: "project" | "global" = "project",
): Promise<ModelWithSource> {
  return getTransport().request(
    "PATCH",
    `/api/models/${encodeURIComponent(key)}`,
    { target, ...def },
  );
}
/** DELETE /api/models/:key?source=…：删除指定层的 model 文件。
 * 同一 key 可能项目/全局各一份（同名多条），`source` 精确指定删哪层，
 * 只删当前条目这份，另一层保留。 */
export async function deleteModel(
  key: string,
  source: "project" | "global" = "project",
): Promise<void> {
  await getTransport().request(
    "DELETE",
    `/api/models/${encodeURIComponent(key)}?source=${source}`,
  );
}

/** GET /api/models/:key/toml：读取模型 TOML 源文件原始内容。 */
export async function getModelToml(key: string): Promise<string> {
  return getTransport().requestText("GET", `/api/models/${encodeURIComponent(key)}/toml`);
}

/** PUT /api/models/:key/toml：直接写入模型 TOML 源文件原始内容。 */
export async function putModelToml(key: string, raw: string): Promise<void> {
  await getTransport().request("PUT", `/api/models/${encodeURIComponent(key)}/toml`, raw);
}

// ─── Model test (后端 test.rs) ─────────────────────────────────────
//
// 详见后端 `latte-agent-ui-server/src/test.rs`。前端只发请求 + 渲染
// 结果，逻辑全部在 Rust 侧。返回的 `TestModelResponse` 字段全可选
// —— connectivity / aiclient / http 三种模式返回的字段子集不一样
// （只有 connectivity 才有 `available_models`），所以前端按需读取。

export type TestMode = "connectivity" | "aiclient" | "http";

export interface TestModelRequest {
  def: ModelDef;
  mode: TestMode;
  prompt?: string;
  /** base64 data URL 列表（"data:image/png;base64,..."），仅图片输入模式用。 */
  images?: string[];
  probe_path?: string;
}

export interface TestModelResponse {
  ok: boolean;
  mode: string;
  latency_ms: number;
  response?: string;
  error?: string;
  status?: number;
  available_models?: string[];
  /** 本次实际下发的输出上限；缺省 = 该字段未下发，由厂商默认值决定。 */
  max_tokens_sent?: number;
}

export interface ModelCapabilities {
  supports_image_input: boolean;
  supports_image_generation: boolean;
  latency_ms: number;
}

/** POST /api/models/test —— 跑一次连通 / chat 测试。 */
export async function testModel(
  req: TestModelRequest,
): Promise<TestModelResponse> {
  return getTransport().request("POST", "/api/models/test", req);
}

/** GET /api/models/:key/capabilities —— image input / image generation 探测。 */
export async function getModelCapabilities(
  key: string,
): Promise<ModelCapabilities> {
  return getTransport().request(
    "GET",
    `/api/models/${encodeURIComponent(key)}/capabilities`,
  );
}

// ─── Tasks（任务看板） ───────────────────────────────────────────
//
// 对应后端 task tracker（/api/tasks）。字段 snake_case，时间戳为
// epoch ms（number | null）。状态机见 ui/src/task_board.ts。

// ─── Workflows ───────────────────────────────────────────────────────
//
// `WorkflowForm` / `StepForm` 与后端 `latte-agent-ui-server` 的 workflow
// 管理接口一一对应（snake_case）。`source` 只有 project / global 两种：
// 全局 workflow 只读，「保存」等价于复制一份到项目层（POST create）。

export interface WorkflowSummary {
  name: string;
  description: string;
  steps_count: number;
  source: "project" | "global";
  file_path: string;
  command?: string | null;
}

export interface StepForm {
  id: string;
  description: string;
  speakers: string[];
  prompt: string;
  output_key: string | null;
  /** **只读**门禁摘要（契约 / 返工环 / 取证要求）。后端 `step_gate_summary`
   *  生成，表单不可编辑——要改这些字段请切到「TOML」Tab。
   *
   *  为什么必须显示：它们决定「产出合格与否、要不要返工」，看不见就会像
   *  2026-09-07 jemalloc 会话那样——`learn.toml` 的 verify 步把
   *  `require = ["KIND","PASS","FAIL"]` 写成了 AND 语义（任务书写的却是
   *  "输出 PASS **或** FAIL"），这条契约 100% 不可能满足、每次都靠 advisor
   *  兜底放行，而 UI 上完全看不出有这么一道门。 */
  gates?: string[];
}

export interface WorkflowForm {
  use_memory?: boolean | null;
  name: string;
  description: string;
  command?: string | null;
  max_rounds: number | null;
  steps: StepForm[];
}

export interface WorkflowDetail {
  use_memory?: boolean | null;
  name: string;
  description: string;
  max_rounds: number | null;
  steps: StepForm[];
  source: "project" | "global";
  file_path: string;
  raw_toml: string;
  command?: string | null;
}

export interface ValidateResponse {
  ok: boolean;
  errors: string[];
  warnings: string[];
}

export interface WorkflowRunRequest {
  name?: string;
  workflow?: WorkflowForm;
  topic: string;
  vars?: Record<string, string>;
}

/** GET /api/workflows：列出所有 workflow（项目 + 全局）。 */
export async function listWorkflows(): Promise<WorkflowSummary[]> {
  return getTransport().request("GET", "/api/workflows");
}

/** GET /api/workflows/:name：取单个 workflow 详情（含 raw_toml）。 */
export async function getWorkflow(name: string): Promise<WorkflowDetail> {
  return getTransport().request(
    "GET",
    `/api/workflows/${encodeURIComponent(name)}`,
  );
}

/** POST /api/workflows：新建 workflow（409 = 同名已存在）。 */
export async function createWorkflow(form: WorkflowForm): Promise<WorkflowDetail> {
  return getTransport().request("POST", "/api/workflows", form);
}

/** PUT /api/workflows/:name：更新 workflow；form.name 可与路径名不同（重命名）。 */
export async function updateWorkflow(
  name: string,
  form: WorkflowForm,
): Promise<WorkflowDetail> {
  return getTransport().request(
    "PUT",
    `/api/workflows/${encodeURIComponent(name)}`,
    form,
  );
}

/** DELETE /api/workflows/:name：删除项目层 workflow（全局不可删）。 */
export async function deleteWorkflow(name: string): Promise<void> {
  await getTransport().request(
    "DELETE",
    `/api/workflows/${encodeURIComponent(name)}`,
  );
}

/** POST /api/workflows/validate：校验表单，不落盘。 */
export async function validateWorkflow(form: WorkflowForm): Promise<ValidateResponse> {
  return getTransport().request("POST", "/api/workflows/validate", form);
}

/** POST /api/workflows/run：启动一次试运行（409 = 已有运行中的 run）。 */
export async function runWorkflow(
  req: WorkflowRunRequest,
): Promise<{ run_id: string; started: true }> {
  return getTransport().request("POST", "/api/workflows/run", req);
}

/** POST /api/workflows/run/stop：停止当前运行中的 workflow。 */
export async function stopWorkflowRun(): Promise<void> {
  await getTransport().request("POST", "/api/workflows/run/stop");
}

/** `POST /api/workflows/resume` —— 从断点续跑一个失败的 workflow。
 *  body: `{ session_id, wf_id? }`。
 *  `wf_id` 缺省 → 后端反向扫该 session 的 event_log 找最后一条失败的
 *  `WorkflowFinished`（最常见的"点击继续"场景，前端不用关心 wf_id）。
 *  显式 `wf_id` → 续跑指定的那一次（高级用例）。
 *  立即返回 `{ started, wf_id, name }`；续跑产生的 WorkflowStarted /
 *  Step / Turn / Finished 事件经该 session 的 SSE 流回，前端无需额外
 *  订阅。 */
export async function resumeWorkflow(
  sessionId: string,
  wfId?: string,
): Promise<{ started: true; wf_id: string; name: string }> {
  return getTransport().request("POST", "/api/workflows/resume", {
    session_id: sessionId,
    ...(wfId ? { wf_id: wfId } : {}),
  });
}

export type TaskState =
  | "backlog"
  | "todo"
  | "in_progress"
  | "human_review"
  | "rework"
  | "merging"
  | "done"
  | "cancelled";

export interface TaskRun {
  session_id: string;
  started_at: number;
  ended_at: number | null;
  result: string | null;
}

export interface TaskHistoryEntry {
  at: number;
  from: string | null;
  to: string;
  actor: string;
  note: string | null;
}

export interface TaskView {
  schema: string;
  id: string;
  title: string;
  description: string;
  priority: 1 | 2 | 3 | 4;
  state: TaskState;
  labels: string[];
  /** 业务类型：feature/bugfix/learn/research/docs/chore 等，可配置于 config/task_types.toml */
  task_type: string | null;
  parent_id: string | null;
  sub_order: number;
  scheduled_at: number | null;
  runs: TaskRun[];
  created_at: number;
  updated_at: number;
  history: TaskHistoryEntry[];
  /** 任务声明涉及的文件/目录前缀；用于输入上下文和并发冲突判断，不代表写权限。 */
  paths: string[];
  /** 任务产物写入边界；null = 旧式不受限，[] = 明确只读，非空 = 允许的项目相对前缀。 */
  artifact_paths?: string[] | null;
  /** 依赖的任务 id：全部 done 后本任务才可派发（同族任务默认并行，顺序靠它表达）。 */
  depends_on: string[];
  /** 未满足的依赖 id（服务端算好）；非空 = 现在派发必然 409。 */
  blocked_by: string[];
  /** 已派过但被依赖/冲突闸挡下：留在 todo，闸放开后由 scheduler 自动续跑。 */
  dispatch_pending: boolean;
  /** 是否在独立 git worktree 里执行；null = 跟随 task_type 默认。 */
  isolated: boolean | null;
  /** 生效的隔离设置（服务端按 任务 > 类型 解析好）。 */
  isolated_effective: boolean;
  /** 已建好的隔离工作树；null = 当前没有（非隔离，或已合并回收）。 */
  worktree: { root: string; branch: string; base_branch: string; base_sha: string } | null;
  /** 绑定的 workflow 名；null = 未绑定 */
  workflow: string | null;
  /** 派发时实际生效的 workflow（显式 workflow 优先，否则按 task_type 默认推导；null=走 manager） */
  effective_workflow: string | null;
  /** 规划判定：是否仍需继续拆分（false=叶子，禁止再拆）。 */
  needs_split: boolean;
  /** 大纲文档路径（仅根任务，项目相对）。服务端带 `skip_serializing_if`，
   *  非根任务上该字段**不出现**（undefined），不是 null。 */
  outline_path?: string | null;
  /** 学习任务发布后的文档路径。同样的 optional 语义（未发布时不出现）。 */
  doc_path?: string | null;
  /** 生效的大纲路径（服务端沿祖先链解析；无大纲时是 null）。 */
  effective_outline_path: string | null;
  /** 子任务聚合（父任务用）：总数 / 终态数 / 各状态计数。 */
  sub_total: number;
  sub_done: number;
  sub_state_counts: Record<string, number>;
}

export interface TaskCreateBody {
  title: string;
  description?: string;
  priority?: number;
  parent_id?: string;
  labels?: string[];
  scheduled_at?: number | null;
  /** 业务类型：feature/bugfix/learn/research/docs/chore 等 */
  task_type?: string;
  /** 可选：创建时绑定 workflow（派发时直接运行该 workflow）。 */
  workflow?: string;
  /** 任务涉及的输入文件/目录前缀（相对项目根）。 */
  paths?: string[];
  /** 产物写入边界；[] 表示明确只读。缺省表示兼容旧式不受限。 */
  artifact_paths?: string[];
  /** 依赖的任务 id：全部 done 后才可派发。 */
  depends_on?: string[];
  /** 是否在独立 git worktree 里执行；缺省跟随 task_type 默认。 */
  isolated?: boolean;
}

export interface TaskPatchBody {
  title?: string;
  description?: string;
  priority?: number;
  state?: TaskState;
  scheduled_at?: number | null;
  labels?: string[];
  task_type?: string | null;
  /** 可选：缺省 = 不变；null = 清除绑定；字符串 = 绑定该 workflow。 */
  workflow?: string | null;
  /** 缺省 = 不变；数组 = 整体替换（空数组 = 清空声明）。 */
  paths?: string[];
  /** 缺省 = 不变；null = 关闭边界；[] = 明确只读；非空 = 允许写入前缀。 */
  artifact_paths?: string[] | null;
  /** 缺省 = 不变；数组 = 整体替换（空数组 = 清空依赖）。未知 id/自依赖/成环 → 400。 */
  depends_on?: string[];
  /** 缺省 = 不变；null = 跟随类型默认；true/false = 显式开关隔离工作树。 */
  isolated?: boolean | null;
}

/** POST /api/tasks/import 的单个任务项（支持嵌套 subtasks）。 */
export interface ImportTask {
  title: string;
  description?: string;
  priority?: number;
  labels?: string[];
  task_type?: string;
  needs_split?: boolean;
  outline_path?: string;
  workflow?: string;
  /** 任务涉及的输入文件/目录前缀（相对项目根）；用于上下文和调度冲突。 */
  paths?: string[];
  /** 产物写入边界；[] = 明确只读，缺省 = 兼容旧任务。 */
  artifact_paths?: string[];
  /** 依赖：同批任务的标题，或已存在的任务 id。解析不到 → 整单 400（不静默丢弃）。 */
  depends_on?: string[];
  subtasks?: ImportTask[];
}

/** 多题弹框里的一道题（与后端 `ChoiceQuestion` 同构）。 */
export interface ChoiceQuestion {
  /** 这一组里的稳定题号（`q1`/`q2`…），答案回传时按它对号。 */
  id: string;
  question: string;
  multi?: boolean;
  layout?: string;
  allow_upload?: boolean;
  options: ChoiceOption[];
}

/** ChoiceRequested 事件里的单个选项（与后端 ChoiceOption 同构）。 */
export interface ChoiceOption {
  label: string;
  description?: string;
  /** 配图 URL，一般是 /api/images/<file>。 */
  image?: string;
  recommended?: boolean;
  /** 该方案的优点清单；「详情」按钮展开后渲染。 */
  pros?: string[];
  /** 该方案的缺点/风险清单；「详情」按钮展开后渲染。 */
  cons?: string[];
  /** 详情补充说明（长文本），与 pros/cons 同在「详情」面板里。 */
  details?: string;
}

/** POST /api/images?ext=<ext>：上传原始图片字节，返回可访问的 URL。
 * 用于选择框「上传自己的图片」——拿到 path 后既能预览也能回喂模型。
 *
 * 走裸 `fetch`（不经共享 transport）：body 是原始二进制，而 transport
 * 的 request 会对非字符串 body 做 JSON.stringify，会破坏字节流。图片
 * 上传是 web UI 专属能力，同源 fetch 足够。 */
export async function uploadImage(file: File): Promise<{ path: string }> {
  const dot = file.name.lastIndexOf(".");
  const ext = (dot >= 0 ? file.name.slice(dot + 1) : "png").toLowerCase();
  const buf = await file.arrayBuffer();
  const r = await fetch(`/api/images?ext=${encodeURIComponent(ext)}`, {
    method: "POST",
    headers: { "Content-Type": "application/octet-stream" },
    body: buf,
  });
  if (!r.ok) {
    throw new Error(`upload image failed: ${r.status} ${await r.text().catch(() => "")}`);
  }
  return r.json();
}

/** GET /api/tasks：列出全部任务。 */
export async function listTasks(): Promise<TaskView[]> {
  return getTransport().request("GET", "/api/tasks");
}

/** POST /api/tasks：新建任务（可带 parent_id 拆分子任务）。 */
export async function createTask(body: TaskCreateBody): Promise<TaskView> {
  return getTransport().request("POST", "/api/tasks", body);
}

/** GET /api/tasks/:id。 */
export async function getTask(id: string): Promise<TaskView> {
  return getTransport().request("GET", `/api/tasks/${encodeURIComponent(id)}`);
}

/** PATCH /api/tasks/:id：全可选字段更新。 */
export async function updateTask(
  id: string,
  body: TaskPatchBody,
): Promise<TaskView> {
  return getTransport().request(
    "PATCH",
    `/api/tasks/${encodeURIComponent(id)}`,
    body,
  );
}

/** POST /api/tasks/:id/dispatch：立即执行（建 manager session 并发送任务）。
 * mode="redo"（默认）：按 task_type/workflow 重跑，旧反馈仅作参考。
 * mode="rework"：强制走返工流（定点修复），带审查反馈。 */
export async function dispatchTask(id: string, mode?: string): Promise<TaskView> {
  return getTransport().request(
    "POST",
    `/api/tasks/${encodeURIComponent(id)}/dispatch`,
    { mode: mode || "redo" },
  );
}

/** POST /api/tasks/dispatch-ready 的响应：批量派发结果。 */
export interface DispatchReadyResponse {
  /** 成功派发：[task_id, session_id]。 */
  dispatched: [string, string][];
  /** 跳过（任务留 todo 等位）：[task_id, 原因]。 */
  skipped: [string, string][];
}

export interface TaskTypeEntry {
  id: string;
  label: string;
  description: string;
  default_workflow: string;
  color: string;
  icon: string;
  /** 该类型默认是否在独立 git worktree 里执行；缺省 = 内建判断（只读类型关，其余开）。 */
  isolated?: boolean;
}

/** 隔离工作树的改动预览（`GET /api/tasks/:id/worktree-diff`）。 */
export interface WorktreeDiff {
  branch: string;
  root: string;
  /** 比较基准（base 分支名，或分支已不在时的派生点 SHA）。 */
  base: string;
  /** 改动文件（服务端按上限截断，总数看 `file_count`）。 */
  files: { path: string; added: number; removed: number; binary: boolean }[];
  /** 改动文件总数（未截断的真实数量）。 */
  file_count: number;
  total_added: number;
  total_removed: number;
  /** 任务分支上尚未进 base 的提交（新到旧）。 */
  commits: { sha: string; subject: string }[];
}

/** GET /api/tasks/:id/worktree-diff：隔离任务的改动预览（批准前看一眼）。
 *  非隔离任务 / 已合并回收 → null。 */
export async function getTaskWorktreeDiff(id: string): Promise<WorktreeDiff | null> {
  return getTransport().request("GET", `/api/tasks/${encodeURIComponent(id)}/worktree-diff`);
}

// ─── Task workflow runs（任务级执行流水） ──────────────────────

/** `GET /api/tasks/:id/workflow-runs` 返回的单条 run 列表项。 */
export interface TaskWorkflowRunSummary {
  wf_id: string;
  workflow_name: string;
  /** meta.topic 截断预览（≤200 字符）。 */
  topic_preview: string;
  /** unix 秒（注意：后端写秒，不是毫秒）。 */
  started_at: number;
  /** run 挂在哪个 UI session 的事件流上（lifecycle hook 复用任务最后 run 的 session）。 */
  session_id?: string;
  step_count: number;
  last_step_id?: string;
  last_finished_at?: number;
}

/** `GET /api/tasks/:id/workflow-runs/:wf_id` 返回的单条 step。 */
export interface TaskWorkflowRunStep {
  step_id: string;
  output_key?: string;
  /** step 产出全文（详情接口才有；列表接口空）。 */
  output: string;
  finished_at: number;
}

/** `CheckpointRecord::Answer`：workflow run 里用户在 ask 弹框的回答。 */
export interface TaskWorkflowRunAnswer {
  role: string;
  question: string;
  answer: string;
  answered_at: number;
}

/** `GET /api/tasks/:id/workflow-runs/:wf_id` 完整详情。 */
export interface TaskWorkflowRunDetail extends TaskWorkflowRunSummary {
  /** 完整 topic（不截断）。 */
  topic: string;
  steps: TaskWorkflowRunStep[];
  answers: TaskWorkflowRunAnswer[];
}

/** GET /api/tasks/:id/workflow-runs：该任务关联的所有 workflow run。
 *  按 session_id 关联——lifecycle hook（merge/task_archive）复用任务
 *  最后一个 run 的 session，所以同一 session 下可能有多条 run。 */
export async function listTaskWorkflowRuns(id: string): Promise<TaskWorkflowRunSummary[]> {
  return getTransport().request(
    "GET",
    `/api/tasks/${encodeURIComponent(id)}/workflow-runs`,
  );
}

/** GET /api/tasks/:id/workflow-runs/:wf_id：单条 run 完整详情。 */
export async function getTaskWorkflowRun(
  id: string,
  wfId: string,
): Promise<TaskWorkflowRunDetail> {
  return getTransport().request(
    "GET",
    `/api/tasks/${encodeURIComponent(id)}/workflow-runs/${encodeURIComponent(wfId)}`,
  );
}

/** GET /api/task-types：列出任务类型注册表（可配置）。 */
export async function listTaskTypes(): Promise<TaskTypeEntry[]> {
  return getTransport().request("GET", "/api/task-types");
}

export async function getTaskType(id: string): Promise<TaskTypeEntry> {
  return getTransport().request("GET", `/api/task-types/${encodeURIComponent(id)}`);
}

export async function createTaskType(entry: TaskTypeEntry): Promise<TaskTypeEntry> {
  return getTransport().request("POST", "/api/task-types", entry);
}

export async function putTaskType(id: string, entry: TaskTypeEntry): Promise<TaskTypeEntry> {
  return getTransport().request("PUT", `/api/task-types/${encodeURIComponent(id)}`, entry);
}

export async function deleteTaskType(id: string): Promise<void> {
  await getTransport().request("DELETE", `/api/task-types/${encodeURIComponent(id)}`);
}

/** POST /api/tasks/dispatch-ready：按优先级批量派发全部 todo 任务
 *  （后端遵守并发上限、依赖与 paths 冲突，被挡下的任务留 todo 等位）。 */
export async function dispatchReady(): Promise<DispatchReadyResponse> {
  return getTransport().request("POST", "/api/tasks/dispatch-ready");
}

/** POST /api/tasks/:id/abort：中止执行，任务回到 todo。 */
export async function abortTask(id: string): Promise<TaskView> {
  return getTransport().request(
    "POST",
    `/api/tasks/${encodeURIComponent(id)}/abort`,
  );
}

/** POST /api/tasks/:id/resume：重试执行——断点续跑绑定的 session。
 *  任务状态不变（仍 in_progress），run 不收尾；workflow 从 checkpoint
 *  跳过已完成 step。session 已被删 → 400 提示改走中止。 */
export async function resumeTask(id: string): Promise<TaskView> {
  return getTransport().request(
    "POST",
    `/api/tasks/${encodeURIComponent(id)}/resume`,
  );
}

/** DELETE /api/tasks/:id → 204。 */
export async function deleteTask(id: string): Promise<void> {
  await getTransport().request(
    "DELETE",
    `/api/tasks/${encodeURIComponent(id)}`,
  );
}

/** POST /api/tasks/:id/refine：拆分子任务——新建 session 跑 task_refine
 *  workflow，manager 用 plan 工具提交子任务清单，用户在弹窗勾选导入。
 *  返回新 session id（前端随后 activateSession 跳过去）。 */
export async function refineTask(id: string): Promise<{ session_id: string }> {
  return getTransport().request(
    "POST",
    `/api/tasks/${encodeURIComponent(id)}/refine`,
  );
}

/** 拆分会话 → 父任务 id 的映射：「拆分子任务」创建 session 时登记，
 * 该 session 的 plan 导入弹窗据此把任务作为父任务的子任务导入。
 * 内存缓存用于当前页面，localStorage 用于刷新后恢复；键沿用当前
 * workspace 的 session storage key，避免不同项目互相串联。 */
const REFINE_PARENTS_STORAGE_SUFFIX = ":refine-parents";
const refineParents = new Map<string, string>();

function refineParentsStorageKey(): string {
  return `${sessionStorageKey()}${REFINE_PARENTS_STORAGE_SUFFIX}`;
}

function loadRefineParents(): Record<string, string> {
  if (typeof window === "undefined") return {};
  const raw = window.localStorage.getItem(refineParentsStorageKey());
  if (!raw) return {};
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    return Object.fromEntries(
      Object.entries(parsed).filter(([sessionId, taskId]) =>
        sessionId.length > 0 && typeof taskId === "string" && taskId.length > 0,
      ),
    );
  } catch {
    return {};
  }
}

// 同 origin 两 tab 共用 LS key。两 tab 同时 refine 两个不同 task 会
// 各自 load→mutate→write 覆盖彼此。加一个 in-flight Promise 串行化所有
// 写：load 时把上一次的结果接住（而不是只读「上次写入瞬间的值」），
// 写时覆盖的是上一次落地后的快照，丢字段的事就堵住了。
let _refineWriteLock: Promise<void> = Promise.resolve();

// 写流程：拿最新快照 → 合并 → 写回 → 把最新快照留给下一位。
function saveRefineParent(sessionId: string, taskId: string): void {
  if (typeof window === "undefined") return;
  const run = async () => {
    const mappings = loadRefineParents();
    mappings[sessionId] = taskId;
    window.localStorage.setItem(
      refineParentsStorageKey(),
      JSON.stringify(mappings),
    );
  };
  // 串行：把下一笔操作挂在前一笔的 settled 之后；错误也不互相打断。
  _refineWriteLock = _refineWriteLock.then(run, run);
}


export function setRefineParent(sessionId: string, taskId: string): void {
  refineParents.set(sessionId, taskId);
  saveRefineParent(sessionId, taskId);
}

export function refineParentFor(sessionId: string): string | undefined {
  const cached = refineParents.get(sessionId);
  if (cached) return cached;
  const persisted = loadRefineParents()[sessionId];
  if (persisted) refineParents.set(sessionId, persisted);
  return persisted;
}

/** POST /api/tasks/import：批量导入任务（进 todo，由用户在看板手动派发），
 *  返回新建任务 id 列表。校验失败时后端返回 400 + 纯文本错误信息。
 *  planId 来自 PlanProposed 事件：带上即视为用户批准该任务清单，
 *  后端会把对应 session 的 plan 阶段门置为 Approved（解除实现类
 *  delegate 拦截）。
 *  parentId 三态：任务 id = 显式指定父任务；"" = 显式「无父任务」
 * （覆盖拆分会话映射）；undefined = 由后端按 sessionId 查拆分会话
 *  映射（refine 登记，页面刷新不丢）。 */
export async function importTasks(
  tasks: ImportTask[],
  planId?: string,
  parentId?: string,
  sessionId?: string,
): Promise<{ created: string[] }> {
  const resp = await getTransport().request<{ created: string[] }>("POST", "/api/tasks/import", { tasks, plan_id: planId, parent_id: parentId, session_id: sessionId });
  // 跨 tab 通知：导入完成 → 另一 tab 的 plan 弹窗也要关闭。
  if (planId && sessionId) announcePromptDismissed(planId, sessionId);
  return resp;
}



// ─── Tool test ─────────────────────────────────────────────────────

export interface TestToolRequest {
  tool_id: string;
  args: Record<string, unknown>;
}

export interface TestToolResponse {
  ok: boolean;
  tool_id: string;
  latency_ms: number;
  response?: string;
  error?: string;
}

/** POST /api/tools/test —— 测试工具是否能正常执行。 */
export async function testTool(req: TestToolRequest): Promise<TestToolResponse> {
  return getTransport().request("POST", "/api/tools/test", req);
}

// ─── Code graph 可视化 ─────────────────────────────────────────────

export interface CodeGraphMermaidResponse {
  mermaid: string;
  truncated: boolean;
}

/** GET /api/code-graph/mermaid —— 结构图/调用图的 mermaid 图源。 */
export async function codeGraphMermaid(
  path: string,
  graph: "structure" | "calls",
): Promise<CodeGraphMermaidResponse> {
  return getTransport().request(
    "GET",
    `/api/code-graph/mermaid?path=${encodeURIComponent(path)}&graph=${graph}`,
  );
}

// ─── Role test ─────────────────────────────────────────────────────

export interface TestRoleRequest {
  role_id: string;
  config: RoleConfigSave;
}

export interface TestRoleResponse {
  ok: boolean;
  role_id: string;
  latency_ms: number;
  response?: string;
  error?: string;
}

/** POST /api/roles/test —— 测试角色配置是否能正常与模型对话。 */
export async function testRole(req: TestRoleRequest): Promise<TestRoleResponse> {
  return getTransport().request("POST", "/api/roles/test", req);
}

/** GET /api/roles/:id/toml —— 读取角色 TOML 源文件原始内容。 */
export async function getRoleToml(roleId: string): Promise<string> {
  return getTransport().requestText("GET", `/api/roles/${encodeURIComponent(roleId)}/toml`);
}

/** PUT /api/roles/:id/toml —— 直接写入角色 TOML 源文件原始内容。 */
export async function putRoleToml(roleId: string, raw: string): Promise<void> {
  await getTransport().request("PUT", `/api/roles/${encodeURIComponent(roleId)}/toml`, raw);
}

/** GET /api/workflows/:name/toml —— 读取 workflow TOML 源文件原始内容。 */
export async function getWorkflowToml(name: string): Promise<string> {
  return getTransport().requestText("GET", `/api/workflows/${encodeURIComponent(name)}/toml`);
}

/** PUT /api/workflows/:name/toml —— 直接写入 workflow TOML 源文件原始内容。 */
export async function putWorkflowToml(name: string, raw: string): Promise<void> {
  await getTransport().request("PUT", `/api/workflows/${encodeURIComponent(name)}/toml`, raw);
}
