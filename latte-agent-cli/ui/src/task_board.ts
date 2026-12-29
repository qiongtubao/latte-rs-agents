// 任务看板面板：把 task-board.html 静态 mockup 移植成真实前端。
//
// 数据来自后端 task tracker（/api/tasks，见 api.ts 的 Task* 类型）；
// 无 WebSocket，进面板拉一次后每 5s 轮询，任何写操作后立即刷新。
//
// 状态机（与 mockup 一致）：
//   列顺序  backlog / todo / in_progress / human_review / rework / merging / done
//   cancelled 不上看板列。
// 每个状态声明自己的「下一步动作」（STATE_ACTIONS），卡片上只放主
// 动作，其余进右侧详情抽屉。
import {
  listTasks, createTask, updateTask, dispatchTask, abortTask, resumeTask, deleteTask,
  dispatchReady, listWorkflows, listTaskTypes, createTaskType, putTaskType, deleteTaskType, refineTask, setRefineParent,
  getTaskWorktreeDiff, listTaskWorkflowRuns, getTaskWorkflowRun,
} from "./api";
import type { TaskView, TaskState, WorkflowSummary, TaskTypeEntry, DispatchReadyResponse, WorktreeDiff, TaskWorkflowRunSummary, TaskWorkflowRunDetail } from "./api";
import { exportOutlineHtml } from "./markdown";
import { contextRoot, showTaskContext } from "./task_context";
import { bookExports } from "./book_exports";

// ─── 看板任务快照（供看板外的展示层联动消费）─────────────────────
// refresh() 每次轮询成功后发布一份快照；chat_impl 的 todo dock 据此
// 给「已派发」的 todo 项点亮标记。不新增轮询 —— 快照只是看板现有
// 轮询结果的镜像；看板没打开过快照为空（不点亮，保守方向）。
let boardTasksSnapshot: TaskView[] = [];
const boardTasksListeners = new Set<() => void>();

/** 发布看板任务快照并通知订阅者（refresh 与测试共用入口）。 */
export function publishBoardTasks(tasks: TaskView[]): void {
  boardTasksSnapshot = tasks;
  for (const fn of boardTasksListeners) fn();
}

/** 最近一份看板轮询快照；从未加载过时为空数组。 */
export function getBoardTasksSnapshot(): TaskView[] {
  return boardTasksSnapshot;
}

/** 订阅快照更新；返回退订函数。 */
export function onBoardTasksUpdated(fn: () => void): () => void {
  boardTasksListeners.add(fn);
  return () => boardTasksListeners.delete(fn);
}

// ─── 状态机定义（纯数据/纯函数，单独可测） ─────────────────────────

export interface StateMeta {
  name: string;
  color: string;
  bg: string;
  hint: string;
}

export const STATES: Record<TaskState, StateMeta> = {
  backlog:      { name: "Backlog",      color: "#94a3b8", bg: "#f1f5f9", hint: "暂存区，不会被调度" },
  todo:         { name: "Todo",         color: "#3b82f6", bg: "#dbeafe", hint: "可立即执行，或指定时间执行" },
  in_progress:  { name: "In Progress",  color: "#22c55e", bg: "#dcfce7", hint: "已交给 manager 执行中" },
  human_review: { name: "Human Review", color: "#f59e0b", bg: "#fef3c7", hint: "执行完毕，等待人工确认" },
  rework:       { name: "Rework",       color: "#ef4444", bg: "#fee2e2", hint: "被打回，需重新派发" },
  merging:      { name: "Merging",      color: "#8b5cf6", bg: "#ede9fe", hint: "评审通过，合并收尾中" },
  done:         { name: "Done",         color: "#10b981", bg: "#d1fae5", hint: "已完成" },
  cancelled:    { name: "Cancelled",    color: "#64748b", bg: "#e2e8f0", hint: "已取消" },
};

export const COLUMN_ORDER: TaskState[] = [
  "backlog", "todo", "in_progress", "human_review", "rework", "merging", "done",
];

export type ActionKind = "primary" | "ghost" | "danger";

export interface TaskAction {
  key: string;
  label: string;
  kind: ActionKind;
}

/** 每个状态的「下一步」动作（状态机核心：状态 → 动作列表）。
 * todo_scheduled 是 todo + 已排期的变体。 */
export const STATE_ACTIONS: Record<string, TaskAction[]> = {
  backlog: [
    { key: "to_todo", label: "→ 移到 Todo", kind: "primary" },
    { key: "edit", label: "编辑", kind: "ghost" },
    { key: "cancel", label: "取消任务", kind: "danger" },
    { key: "delete", label: "删除任务", kind: "danger" },
  ],
  todo: [
    { key: "run_now", label: "▶ 立即执行", kind: "primary" },
    { key: "refine", label: "✂ 拆分子任务", kind: "ghost" },
    { key: "schedule", label: "🕐 指定时间执行", kind: "ghost" },
    { key: "to_backlog", label: "移回 Backlog", kind: "ghost" },
    { key: "delete", label: "删除任务", kind: "danger" },
  ],
  todo_scheduled: [
    { key: "run_now", label: "▶ 立即执行", kind: "primary" },
    { key: "refine", label: "✂ 拆分子任务", kind: "ghost" },
    { key: "schedule", label: "修改时间", kind: "ghost" },
    { key: "unschedule", label: "取消排期", kind: "ghost" },
    { key: "delete", label: "删除任务", kind: "danger" },
  ],
  in_progress: [
    { key: "open_session", label: "💬 查看对话", kind: "primary" },
    { key: "resume", label: "↺ 重试", kind: "primary" },
    { key: "abort", label: "中止执行", kind: "danger" },
    { key: "delete", label: "删除任务", kind: "danger" },
  ],
  human_review: [
    { key: "open_session", label: "💬 查看对话", kind: "primary" },
    { key: "approve", label: "✓ 确认通过", kind: "primary" },
    { key: "reject", label: "↩ 打回重做", kind: "danger" },
    { key: "delete", label: "删除任务", kind: "danger" },
  ],
  rework: [
    { key: "run_now", label: "▶ 按类型重做", kind: "primary" },
    { key: "run_rework", label: "↩ 返工（带反馈修复）", kind: "ghost" },
    { key: "edit", label: "编辑补充要求", kind: "ghost" },
    { key: "delete", label: "删除任务", kind: "danger" },
  ],
  merging: [
    { key: "open_session", label: "💬 查看对话", kind: "ghost" },
    { key: "mark_done", label: "✓ 标记完成", kind: "primary" },
    { key: "delete", label: "删除任务", kind: "danger" },
  ],
  done: [
    { key: "reopen", label: "重新打开", kind: "ghost" },
    { key: "delete", label: "删除任务", kind: "danger" },
  ],
  cancelled: [
    { key: "reopen", label: "重新打开", kind: "ghost" },
    { key: "delete", label: "删除任务", kind: "danger" },
  ],
};
/** todo + 已排期时动作列表切换到 todo_scheduled 变体。 */
export function effectiveActions(
  task: Pick<TaskView, "state" | "scheduled_at">,
): TaskAction[] {
  if (task.state === "todo" && task.scheduled_at != null) {
    return STATE_ACTIONS.todo_scheduled;
  }
  return STATE_ACTIONS[task.state] ?? [];
}

/** 动作按钮文案：始终显示任务动作本身（立即执行/重新派发），workflow 只作为芯片/提示展示，避免“运行 update_docs”被误读为任务名。 */
export function actionLabel(
  _task: { workflow?: string | null; effective_workflow?: string | null; task_type?: string | null },
  a: TaskAction,
): string {
  return a.label;
}

/** 会真的去派发任务的动作 key（依赖未满足时这些必须禁用）。
 * `run_now`/`run_rework` → dispatchTask；`to_todo` 只是改状态，不派发。 */
export function isDispatchAction(key: string): boolean {
  return key === "run_now" || key === "run_rework";
}

/** 「查看对话」用的 session：runs 最后一个元素；没有则 null（按钮禁用）。 */
export function lastSessionId(task: Pick<TaskView, "runs">): string | null {
  const last = task.runs[task.runs.length - 1];
  return last ? last.session_id : null;
}

/** 动作 key → 后端调用。schedule / edit / open_session / refine 在前端
 * 处理，不走这里（返回 null 表示需要 UI 介入）。 */
export function actionRequest(
  key: string,
  taskId: string,
): Promise<unknown> | null {
  switch (key) {
    case "to_todo":
      return updateTask(taskId, { state: "todo" });
    case "to_backlog":
      return updateTask(taskId, { state: "backlog", scheduled_at: null });
    case "run_now":
      return dispatchTask(taskId, "redo");
    case "run_rework":
      return dispatchTask(taskId, "rework");
    case "unschedule":
      return updateTask(taskId, { scheduled_at: null });
    case "abort":
      return abortTask(taskId);
    case "resume":
      return resumeTask(taskId);
    case "approve":
      return updateTask(taskId, { state: "merging" });
    case "reject":
      return updateTask(taskId, { state: "rework" });
    case "mark_done":
      return updateTask(taskId, { state: "done" });
    case "reopen":
      return updateTask(taskId, { state: "todo" });
    case "cancel":
      return updateTask(taskId, { state: "cancelled", scheduled_at: null });
    case "delete":
      return deleteTask(taskId);
    default:
      return null;
  }
}

/** 动作成功后的 toast 文案。 */
export function actionToast(key: string, taskId: string): string {
  switch (key) {
    case "to_todo": return `${taskId} 已移到 Todo，可立即或定时执行`;
    case "to_backlog": return `${taskId} 已移回 Backlog`;
    case "run_now": return `${taskId} 已按类型重做，新 session 已创建`;
    case "run_rework": return `${taskId} 已进入返工流程，新 session 已创建`;
    case "unschedule": return `${taskId} 已取消排期`;
    case "abort": return `${taskId} 已中止，回到 Todo`;
    case "resume": return `${taskId} 已请求断点续跑`;
    case "approve": return `${taskId} 评审通过，进入 Merging`;
    case "reject": return `${taskId} 已打回重做`;
    case "mark_done": return `${taskId} 已完成 🎉`;
    case "reopen": return `${taskId} 已重新打开`;
    case "cancel": return `${taskId} 已取消`;
    case "delete": return `${taskId} 已删除并归档`;
    default: return `${taskId} 已更新`;
  }
}

/** 「派发全部」结果提示：派了 N 个、跳过 M 个（附前几条原因）。 */
export function dispatchReadyToast(resp: DispatchReadyResponse): string {
  const n = resp.dispatched.length;
  const m = resp.skipped.length;
  let msg = `已派发 ${n} 个任务`;
  if (m > 0) {
    const reasons = resp.skipped
      .slice(0, 3)
      .map(([id, reason]) => `${id}: ${reason}`)
      .join("；");
    msg += `，跳过 ${m} 个（${reasons}${m > 3 ? "；…" : ""}）`;
  }
  return msg;
}

// ─── 任务树（任意深度父子，纯函数，单独可测） ─────────────────────

/** 某任务的直接子任务，按 sub_order/created_at 排序。
 * 明细由全量列表按 parent_id 推导（后端只给全部后代的聚合计数）。 */
export function childTasksOf(tasks: TaskView[], parentId: string): TaskView[] {
  return tasks
    .filter((t) => t.parent_id === parentId)
    .sort((a, b) => a.sub_order - b.sub_order || a.created_at - b.created_at);
}

/** 某任务的全部后代 id（按 parent_id 链逐层展开）。
 * 父任务下拉用它排除「自身及全部后代」，防止挂到自己的子树下成环。 */
export function descendantIds(tasks: TaskView[], rootId: string): Set<string> {
  const out = new Set<string>();
  let frontier = [rootId];
  while (frontier.length > 0) {
    const next: string[] = [];
    for (const t of tasks) {
      if (t.parent_id && frontier.includes(t.parent_id) && !out.has(t.id)) {
        out.add(t.id);
        next.push(t.id);
      }
    }
    frontier = next;
  }
  return out;
}

export interface ParentOption {
  task: TaskView;
  /** 距根的深度（根 = 0），下拉项用它缩进表达层级。 */
  depth: number;
}

/** 父任务下拉候选：全部任务按树形（DFS）序排出并带深度缩进信息；
 * excludeId 时排除该任务自身及其全部后代（防环）。 */
export function parentOptions(tasks: TaskView[], excludeId?: string): ParentOption[] {
  const excluded = excludeId ? descendantIds(tasks, excludeId) : new Set<string>();
  if (excludeId) excluded.add(excludeId);
  const byId = new Map(tasks.map((t) => [t.id, t]));
  const out: ParentOption[] = [];
  const walk = (t: TaskView, depth: number): void => {
    if (!excluded.has(t.id)) out.push({ task: t, depth });
    for (const c of childTasksOf(tasks, t.id)) walk(c, depth + 1);
  };
  // 根 = 无 parent，或 parent 已不在列表中（父被删的孤儿按根处理）。
  for (const t of tasks) {
    if (!t.parent_id || !byId.has(t.parent_id)) walk(t, 0);
  }
  return out;
}

/** 改动预览的一行统计 + 截断提示（纯函数，便于测边界）。
 *
 * `null` = 没有工作树；`file_count === 0` = 有树但没改动（批准也只是空合并，
 * 这句提示要说清楚，否则用户以为预览挂了）。
 * `rest > 0` = 服务端截了列表，得告诉用户还有多少没显示。
 */
export function worktreeDiffStat(
  d: Pick<WorktreeDiff, "files" | "file_count" | "total_added" | "total_removed"> | null,
): { line: string; rest: number } {
  if (!d) return { line: "（没有隔离工作树）", rest: 0 };
  if (d.file_count === 0) return { line: "尚无改动（批准也只是空合并）", rest: 0 };
  return {
    line: `${d.file_count} 个文件 · +${d.total_added} −${d.total_removed}`,
    rest: Math.max(0, d.file_count - d.files.length),
  };
}

/** 依赖候选：可以作为 `taskId` 的 `depends_on` 目标的任务，按看板顺序。
 *
 * 排除自身、全部后代、以及整条祖先链——父子是**聚合**关系不是依赖关系
 * （父任务作为容器本来就等子任务完成），声明成依赖会死锁，后端也会 400。
 * 与后端 `TaskStore::normalize_depends_on` 的判据一致，前端先不给选而不是
 * 等提交报错。
 *
 * `taskId` 为空（新建任务）时全部可选：新任务还没有 id，不可能成环。
 */
export function dependencyCandidates(tasks: TaskView[], taskId?: string): TaskView[] {
  if (!taskId) return tasks;
  const excluded = descendantIds(tasks, taskId);
  excluded.add(taskId);
  const byId = new Map(tasks.map((t) => [t.id, t]));
  let cur = byId.get(taskId)?.parent_id ?? null;
  const seen = new Set<string>();
  while (cur && !seen.has(cur)) {
    seen.add(cur);
    excluded.add(cur);
    cur = byId.get(cur)?.parent_id ?? null;
  }
  return tasks.filter((t) => !excluded.has(t.id));
}

/** 隔离开关的三态 ↔ 下拉值互转。
 *
 * `null`/`undefined`（跟随默认）与 `false`（显式关闭）是**不同**语义，绝不能
 * 用 falsy 判断合并——合并的后果是"跟随类型默认"被保存成"显式关闭"，用户
 * 改了类型默认值之后该任务不再跟随。
 */
export function isolationToSelectValue(v: boolean | null | undefined): "" | "true" | "false" {
  return v === true ? "true" : v === false ? "false" : "";
}

/** 下拉值 → 隔离三态：`""` → `null`（跟随默认）。 */
export function isolationFromSelectValue(v: string): boolean | null {
  return v === "" ? null : v === "true";
}

// ─── 工具函数 ────────────────────────────────────────────────────

function fmtTime(ts: number): string {
  const d = new Date(ts);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function toLocalInput(d: Date): string {
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function el(tag: string, className?: string, text?: string): HTMLElement {
  const e = document.createElement(tag);
  if (className) e.className = className;
  if (text !== undefined) e.textContent = text;
  return e;
}

const POLL_INTERVAL_MS = 5000;

// ─── 面板挂载 ────────────────────────────────────────────────────

export interface TaskBoardContainer {
  panelEl: HTMLElement;
  openBtn: HTMLButtonElement;
  closeBtn: HTMLButtonElement;
  newBtn: HTMLButtonElement;
  dispatchAllBtn: HTMLButtonElement;
  manageTypesBtn: HTMLButtonElement;
  statRunningEl: HTMLElement;
  statScheduledEl: HTMLElement;
  statReviewEl: HTMLElement;
  statusEl: HTMLElement;
  boardEl: HTMLElement;
}

export interface TaskBoardController {
  isOpen(): boolean;
  open(): void;
  close(): void;
}

export function mountTaskBoard(opts: {
  container: TaskBoardContainer;
  /** 「查看对话」：切到执行该任务的 session（main.ts 的 activateSession）。 */
  onOpenSession: (sessionId: string) => void;
  /** 派发/中止/删除会新建或影响 session：通知宿主刷新会话下拉。 */
  onSessionsChanged?: () => void;
}): TaskBoardController {
  const { container, onOpenSession, onSessionsChanged } = opts;
  let tasks: TaskView[] = [];
  let isLoading = false;
  let loadedOnce = false;
  let pollTimer: number | null = null;
  let drawerTaskId: string | null = null;
  // 看板树上被折叠的任务 id（默认全部展开）。
  const collapsedIds = new Set<string>();

  // ── toast ──
  const toastEl = el("div", "tb-toast");
  document.body.appendChild(toastEl);
  let toastTimer: number | undefined;
  function toast(msg: string): void {
    toastEl.textContent = msg;
    toastEl.classList.add("show");
    window.clearTimeout(toastTimer);
    toastTimer = window.setTimeout(() => toastEl.classList.remove("show"), 2400);
  }

  const setStatus = (msg: string, error = false) => {
    container.statusEl.textContent = msg;
    container.statusEl.classList.toggle("error", error);
  };

  // ── 详情抽屉（动态创建，fixed 定位） ──
  const drawerMask = el("div", "tb-drawer-mask");
  const drawer = el("div", "tb-drawer");
  document.body.append(drawerMask, drawer);
  drawerMask.addEventListener("click", closeDrawer);

  function contextButton(root: TaskView): HTMLButtonElement {
    const btn = el("button", "tb-btn tb-btn-ghost tb-btn-sm tb-ctx", "查看上下文") as HTMLButtonElement;
    btn.type = "button";
    btn.title = "查看根任务 " + root.id + " 的上下文";
    btn.onclick = event => {
      event.stopPropagation();
      showTaskContext(root, tasks, openDrawer);
    };
    return btn;
  }

  function openDrawer(id: string): void {
    drawerTaskId = id;
    renderDrawer();
    drawer.classList.add("open");
    drawerMask.classList.add("open");
  }
  function closeDrawer(): void {
    drawerTaskId = null;
    drawer.classList.remove("open");
    drawerMask.classList.remove("open");
  }

  function renderDrawer(): void {
    if (!drawerTaskId) return;
    const task = tasks.find(t => t.id === drawerTaskId);
    if (!task) { closeDrawer(); return; }
    const st = STATES[task.state] ?? STATES.backlog;
    drawer.replaceChildren();

    // header
    const header = el("div", "tb-drawer-header");
    header.appendChild(el("span", "tb-task-id", task.id));
    header.appendChild(el("h3", undefined, task.title));
    const closeBtn = el("button", "tb-drawer-close", "✕") as HTMLButtonElement;
    closeBtn.addEventListener("click", closeDrawer);
    header.appendChild(closeBtn);
    drawer.appendChild(header);

    const body = el("div", "tb-drawer-body");

    // 状态徽章
    const stateSec = el("div", "tb-drawer-section");
    const badge = el("span", "tb-state-badge");
    badge.style.background = st.bg;
    badge.style.color = st.color;
    const dot = el("span");
    dot.style.cssText = `width:8px;height:8px;border-radius:50%;background:${st.color}`;
    badge.append(dot, document.createTextNode(st.name));
    stateSec.appendChild(badge);
    const root = contextRoot(tasks, task);
    if (root) stateSec.append(contextButton(root));
    body.appendChild(stateSec);

    // 下一步动作区
    const actSec = el("div", "tb-drawer-section");
    actSec.appendChild(el("div", "tb-label", "下一步动作 · 当前状态可执行"));
    const box = el("div", "tb-next-step-box");
    box.appendChild(el("div", "tb-next-title", `⚡ ${st.name} 状态下可用`));
    const actions = el("div", "tb-actions");
    for (const a of effectiveActions(task)) {
      actions.appendChild(actionButton(task, a, false));
    }
    box.appendChild(actions);
    actSec.appendChild(box);
    body.appendChild(actSec);

    // 描述
    const descSec = el("div", "tb-drawer-section");
    descSec.appendChild(el("div", "tb-label", "任务描述"));
    descSec.appendChild(el("div", "tb-desc-box", task.description || "（无描述）"));
    body.appendChild(descSec);

    // 属性
    const propSec = el("div", "tb-drawer-section");
    propSec.appendChild(el("div", "tb-label", "属性"));
    propSec.appendChild(kv("优先级", `P${task.priority}`));
    // 任务类型直改（看板内一键改类型）
    {
      const row = el("div", "tb-kv");
      row.appendChild(el("span", "tb-k", "任务类型"));
      const v = el("span", "tb-v");
      const sel = document.createElement("select") as HTMLSelectElement;
      sel.style.minWidth = "160px";
      const none = document.createElement("option");
      none.value = "";
      none.textContent = "不指定（走 manager）";
      sel.appendChild(none);
      for (const tt of taskTypes) {
        const o = document.createElement("option");
        o.value = tt.id;
        o.textContent = `${tt.icon} ${tt.label}（${tt.id}）`;
        sel.appendChild(o);
      }
      if (task.task_type && !taskTypes.some(x => x.id === task.task_type)) {
        const o = document.createElement("option");
        o.value = task.task_type;
        o.textContent = `${task.task_type}（已不存在）`;
        sel.appendChild(o);
      }
      sel.value = task.task_type ?? "";
      sel.addEventListener("change", async () => {
        const nv = sel.value || null;
        if ((task.task_type ?? null) === nv) return;
        sel.disabled = true;
        try {
          await updateTask(task.id, { task_type: nv });
          toast(`${task.id} 类型已改为 ${nv ?? "未指定"}`);
          await refresh({ silent: true });
        } catch (e) {
          toast(`修改失败: ${(e as Error).message}`);
          sel.value = task.task_type ?? "";
        } finally {
          sel.disabled = false;
        }
      });
      v.appendChild(sel);
      // 辅助：展示该类型绑定的 workflow
      const tt = taskTypes.find(x => x.id === (sel.value || ""));
      if (tt?.default_workflow) {
        const hint = el("span");
        hint.style.marginLeft = "8px";
        hint.style.fontSize = "12px";
        hint.style.color = "#64748b";
        hint.textContent = `↳ ${tt.default_workflow}`;
        v.appendChild(hint);
      }
      row.appendChild(v);
      propSec.appendChild(row);
    }
    if (task.workflow) {
      propSec.appendChild(kv("Workflow", `🔀 ${task.workflow}（派发时直接运行该 workflow）`));
    }
    propSec.appendChild(kv("创建时间", fmtTime(task.created_at)));
    if (task.scheduled_at != null && task.state === "todo") {
      propSec.appendChild(kv("排期时间", `🕐 ${fmtTime(task.scheduled_at)}（到点自动交给 manager）`));
    }
    const sessionId = lastSessionId(task);
    if (sessionId) {
      const row = el("div", "tb-kv");
      row.appendChild(el("span", "tb-k", "执行会话"));
      const v = el("span", "tb-v");
      const link = el("a", undefined, `${sessionId} ↗`) as HTMLAnchorElement;
      link.href = "#";
      link.addEventListener("click", (e) => {
        e.preventDefault();
        onOpenSession(sessionId);
      });
      v.appendChild(link);
      row.appendChild(v);
      propSec.appendChild(row);
    }
    if (task.parent_id) {
      const row = el("div", "tb-kv");
      row.appendChild(el("span", "tb-k", "父任务"));
      const v = el("span", "tb-v");
      const link = el("a", undefined, `${task.parent_id} ↗`) as HTMLAnchorElement;
      link.href = "#";
      link.addEventListener("click", (e) => {
        e.preventDefault();
        openDrawer(task.parent_id!);
      });
      v.appendChild(link);
      row.appendChild(v);
      propSec.appendChild(row);
    }
    if (task.labels.length > 0) {
      propSec.appendChild(kv("标签", task.labels.join(", ")));
    }
    if (task.doc_path) {
      const row = el("div", "tb-kv");
      row.appendChild(el("span", "tb-k", "任务文档"));
      const value = el("span", "tb-v");
      const link = el("a", "doc-link", "打开文档 ↗") as HTMLAnchorElement;
      link.href = "#";
      link.dataset.docPath = task.doc_path;
      value.appendChild(link);
      row.appendChild(value);
      propSec.appendChild(row);
    }
    if (task.effective_outline_path) {
      const row = el("div", "tb-kv");
      row.appendChild(el("span", "tb-k", "任务大纲"));
      const v = el("span", "tb-v");
      const link = el("a", "doc-link", "打开大纲 ↗") as HTMLAnchorElement;
      link.dataset.docPath = task.effective_outline_path;
      v.appendChild(link);
      const exp = el("button", "tb-btn tb-btn-ghost tb-btn-sm", "导出 HTML") as HTMLButtonElement;
      exp.addEventListener("click", async (e) => {
        e.stopPropagation();
        try {
          await exportOutlineHtml(task.effective_outline_path!);
        } catch (err) {
          toast(`导出大纲失败: ${(err as Error).message}`);
        }
      });
      v.appendChild(exp);
      row.appendChild(v);
      propSec.appendChild(row);
    }
    propSec.appendChild(kv("需再拆", task.needs_split ? "是" : "否（叶子）"));
    body.appendChild(propSec);
    if (task.task_type === "code2book_book" && task.outline_path) {
      body.appendChild(bookExports(task.id, toast));
    }

    // 隔离工作树的改动预览：批准 = 合并回 base，批之前得先看得见改的是什么。
    // 异步拉取（git diff 是阻塞调用，不能挡住抽屉渲染），拉到再就地替换。
    if (task.worktree) {
      const wtSec = el("div", "tb-drawer-section");
      wtSec.appendChild(el("div", "tb-label", "隔离工作树的改动"));
      const box = el("div", "tb-desc-box", "读取中…");
      wtSec.appendChild(box);
      body.appendChild(wtSec);
      const forTask = task.id;
      void getTaskWorktreeDiff(task.id)
        .then((d) => {
          // 抽屉可能已经切到别的任务/关掉了，别改到无关内容。
          if (drawerTaskId !== forTask) return;
          box.replaceChildren(...renderWorktreeDiff(d));
        })
        .catch((e) => {
          if (drawerTaskId !== forTask) return;
          box.textContent = `读取失败：${(e as Error).message}`;
        });
    }

    // 执行流水：任务关联的 workflow run（learn_loop / code_review / merge /
    // task_archive 等 lifecycle hook 都算）。异步拉取——只有跑过 workflow
    // 的任务才有数据，空列表就不渲染该区。
    const wfrunSec = el("div", "tb-drawer-section");
    wfrunSec.appendChild(el("div", "tb-label", "执行流水"));
    const wfrunBox = el("div", "tb-desc-box", "读取中…");
    wfrunSec.appendChild(wfrunBox);
    body.appendChild(wfrunSec);
    const forWfTask = task.id;
    void listTaskWorkflowRuns(task.id)
      .then((runs) => {
        if (drawerTaskId !== forWfTask) return;
        if (runs.length === 0) {
          wfrunSec.remove();
          return;
        }
        wfrunBox.replaceChildren(...renderWorkflowRuns(forWfTask, runs));
      })
      .catch((e) => {
        if (drawerTaskId !== forWfTask) return;
        wfrunBox.textContent = `读取失败：${(e as Error).message}`;
      });


    // 子任务区（任意层级都可查看/再拆；sub_total/sub_done 是全部后代聚合）
    body.appendChild(renderChildrenSection(task));

    // 状态历史
    const histSec = el("div", "tb-drawer-section");
    histSec.appendChild(el("div", "tb-label", "状态历史"));
    const timeline = el("div", "tb-timeline");
    const hist = [...task.history].reverse();
    if (hist.length === 0) {
      timeline.appendChild(el("div", "tb-hint", "（暂无历史）"));
    }
    hist.forEach((h, i) => {
      const item = el("div", "tb-tl-item" + (i === 0 ? " hl" : ""));
      const fromName = h.from ? (STATES[h.from as TaskState]?.name ?? h.from) : "创建";
      const toName = STATES[h.to as TaskState]?.name ?? h.to;
      let text = h.from ? `${fromName} → ${toName}` : `任务创建于 ${toName}`;
      if (h.note) text += `：${h.note}`;
      if (h.actor && h.actor !== "user") text += `（${h.actor}）`;
      item.appendChild(el("div", "tb-tl-text", text));
      item.appendChild(el("div", "tb-tl-time", fmtTime(h.at)));
      timeline.appendChild(item);
    });
    histSec.appendChild(timeline);
    body.appendChild(histSec);

    drawer.appendChild(body);
  }

  /** 改动预览的 DOM。`null`/空 → 一句话说明，不留空白块。 */
  function renderWorktreeDiff(d: WorktreeDiff | null): HTMLElement[] {
    const stat = worktreeDiffStat(d);
    if (!d) return [el("div", "tb-hint", stat.line)];
    const out: HTMLElement[] = [];
    const head = el("div", "tb-wt-head");
    head.append(
      el("span", "tb-chip tb-chip-worktree", `🌿 ${d.branch}`),
      el("span", "tb-hint", `相对 ${d.base}`),
    );
    out.push(head);
    if (d.file_count === 0) {
      out.push(el("div", "tb-hint", stat.line));
      return out;
    }
    out.push(el("div", "tb-wt-stat", stat.line));
    const list = el("div", "tb-wt-files");
    for (const f of d.files) {
      const row = el("div", "tb-wt-file");
      row.append(
        el("span", "tb-wt-path", f.path),
        el("span", "tb-wt-num add", f.binary ? "bin" : `+${f.added}`),
        el("span", "tb-wt-num del", f.binary ? "" : `−${f.removed}`),
      );
      list.appendChild(row);
    }
    if (stat.rest > 0) {
      list.appendChild(el("div", "tb-hint", `……还有 ${stat.rest} 个文件`));
    }
    out.push(list);
    if (d.commits.length > 0) {
      out.push(el("div", "tb-label", `提交（${d.commits.length}）`));
      const cl = el("div", "tb-wt-files");
      for (const c of d.commits) {
        const row = el("div", "tb-wt-file");
        row.append(el("span", "tb-wt-sha", c.sha), el("span", "tb-wt-path", c.subject));
        cl.appendChild(row);
      }
      out.push(cl);
    }
    return out;
  }

  /** 「执行流水」run 卡片列表 + 每条 run 的详情 modal。 */
  function renderWorkflowRuns(
    taskId: string,
    runs: TaskWorkflowRunSummary[],
  ): HTMLElement[] {
    return runs.map((r) => {
      const card = el("div", "tb-wfrun-card");
      const head = el("div", "tb-wfrun-head");
      head.appendChild(el("span", "tb-wfrun-name", r.workflow_name));
      head.appendChild(
        el("span", "tb-wfrun-time", fmtTime(r.started_at * 1000)),
      );
      card.appendChild(head);
      const meta = el("div", "tb-wfrun-meta");
      const bits: string[] = [`${r.step_count} 步`];
      if (r.last_step_id) bits.push(`末步 ${r.last_step_id}`);
      if (r.last_finished_at) {
        bits.push(`最后活动 ${fmtTime(r.last_finished_at * 1000)}`);
      }
      meta.textContent = bits.join(" · ");
      card.appendChild(meta);
      const actions = el("div", "tb-wfrun-actions");
      const viewBtn = el(
        "button",
        "tb-btn tb-btn-ghost tb-btn-sm",
        "查看详情",
      ) as HTMLButtonElement;
      viewBtn.type = "button";
      viewBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        openWorkflowRunModal(taskId, r.wf_id);
      });
      actions.appendChild(viewBtn);
      if (r.session_id) {
        const jumpBtn = el(
          "button",
          "tb-btn tb-btn-ghost tb-btn-sm",
          "打开会话 ↗",
        ) as HTMLButtonElement;
        jumpBtn.type = "button";
        jumpBtn.addEventListener("click", (e) => {
          e.stopPropagation();
          onOpenSession(r.session_id!);
        });
        actions.appendChild(jumpBtn);
      }
      card.appendChild(actions);
      return card;
    });
  }

  // ── 单条 workflow run 详情 modal ──
  const wfrunMask = el("div", "tb-modal-mask");
  const wfrunModal = el("div", "tb-modal tb-modal-wfrun");
  wfrunMask.appendChild(wfrunModal);
  document.body.appendChild(wfrunMask);
  wfrunMask.addEventListener("click", (e) => {
    if (e.target === wfrunMask) wfrunMask.classList.remove("open");
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && wfrunMask.classList.contains("open")) {
      wfrunMask.classList.remove("open");
    }
  });

  function openWorkflowRunModal(taskId: string, wfId: string): void {
    wfrunModal.replaceChildren();
    wfrunModal.appendChild(el("h4", undefined, `workflow run ${wfId}`));
    const body = el("div", "tb-wfrun-detail", "读取中…");
    wfrunModal.appendChild(body);
    wfrunMask.classList.add("open");
    void getTaskWorkflowRun(taskId, wfId)
      .then((d) => {
        body.replaceChildren(...renderWorkflowRunDetail(d));
      })
      .catch((e) => {
        body.textContent = `读取失败：${(e as Error).message}`;
      });
  }

  function renderWorkflowRunDetail(d: TaskWorkflowRunDetail): HTMLElement[] {
    const out: HTMLElement[] = [];
    // 概要条
    const head = el("div", "tb-wfrun-detail-head");
    head.appendChild(el("span", "tb-wfrun-name", d.workflow_name));
    head.appendChild(
      el(
        "span",
        "tb-wfrun-time",
        `启动 ${fmtTime(d.started_at * 1000)}${d.last_finished_at ? ` · 最后活动 ${fmtTime(d.last_finished_at * 1000)}` : ""}`,
      ),
    );
    out.push(head);
    // topic（折行预览，全量塞 title 太长）
    const topic = el("div", "tb-wfrun-topic", d.topic);
    out.push(topic);
    // 每 step 一张卡
    for (const s of d.steps) {
      const card = el("div", "tb-wfrun-step");
      const sh = el("div", "tb-wfrun-step-head");
      sh.appendChild(el("span", "tb-wfrun-step-id", s.step_id));
      if (s.output_key) {
        sh.appendChild(el("span", "tb-wfrun-step-key", `→ ${s.output_key}`));
      }
      sh.appendChild(
        el("span", "tb-wfrun-time", fmtTime(s.finished_at * 1000)),
      );
      card.appendChild(sh);
      const out_ = el("details", "tb-wfrun-output");
      const sum = el("summary", undefined, `产出 ${s.output.length} 字符`);
      out_.appendChild(sum);
      const pre = el("pre", "tb-wfrun-output-pre", s.output);
      out_.appendChild(pre);
      card.appendChild(out_);
      out.push(card);
    }
    // ask 回答（learn_loop 之类）
    if (d.answers.length > 0) {
      out.push(el("div", "tb-label", `问答（${d.answers.length}）`));
      for (const a of d.answers) {
        const card = el("div", "tb-wfrun-answer");
        card.appendChild(el("div", "tb-wfrun-answer-q", `Q[${a.role}] ${a.question}`));
        card.appendChild(el("div", "tb-wfrun-answer-a", `A ${a.answer}`));
        out.push(card);
      }
    }
    return out;
  }


  function kv(k: string, v: string): HTMLElement {
    const row = el("div", "tb-kv");
    row.appendChild(el("span", "tb-k", k));
    row.appendChild(el("span", "tb-v", v));
    return row;
  }

  function renderChildrenSection(task: TaskView): HTMLElement {
    const sec = el("div", "tb-drawer-section");
    const head = el("div", "tb-children-head");
    head.appendChild(el("div", "tb-label", `子任务 ${task.sub_done}/${task.sub_total}`));
    const addBtn = el("button", "tb-btn tb-btn-ghost tb-btn-sm", "＋ 拆分子任务") as HTMLButtonElement;
    addBtn.addEventListener("click", () => openTaskModal({ parentId: task.id }));
    head.appendChild(addBtn);
    sec.appendChild(head);

    // 子任务明细由全量列表按 parent_id 推导（后端只给聚合计数）；
    // 任意深度递归渲染，marginLeft 缩进表达层级。
    const children = childTasksOf(tasks, task.id);
    if (children.length > 0) {
      const list = el("div", "tb-child-list");
      const appendItems = (parentId: string, depth: number): void => {
        for (const c of childTasksOf(tasks, parentId)) {
          const cst = STATES[c.state] ?? STATES.backlog;
          const item = el("div", "tb-child-item");
          if (depth > 0) item.style.marginLeft = `${depth * 16}px`;
          const cdot = el("span", "tb-state-dot");
          cdot.style.background = cst.color;
          item.appendChild(cdot);
          item.appendChild(el("span", "tb-child-id", c.id));
          item.appendChild(el("span", "tb-child-title", c.title));
          // 自己也是父任务时带上后代进度，提示它下面还有一层。
          if (c.sub_total > 0) {
            item.appendChild(el("span", "tb-child-state", `子 ${c.sub_done}/${c.sub_total}`));
          }
          item.appendChild(el("span", "tb-child-state", cst.name));
          item.addEventListener("click", () => openDrawer(c.id));
          list.appendChild(item);
          appendItems(c.id, depth + 1);
        }
      };
      appendItems(task.id, 0);
      sec.appendChild(list);
    } else {
      sec.appendChild(el("div", "tb-hint", "还没有子任务。拆分子任务后由父任务跟踪进度。"));
    }
    return sec;
  }

  // ── 动作按钮 ──
  function actionButton(task: TaskView, a: TaskAction, small: boolean): HTMLButtonElement {
    const cls = a.kind === "primary" ? "tb-btn-primary" : a.kind === "danger" ? "tb-btn-danger" : "tb-btn-ghost";
    const btn = el("button", `tb-btn ${cls}${small ? " tb-btn-sm" : ""}`, actionLabel(task, a)) as HTMLButtonElement;
    // 「查看对话」没有 run 时禁用。
    if (a.key === "open_session" && !lastSessionId(task)) {
      btn.disabled = true;
      btn.title = "还没有执行记录（无 session）";
    }
    // 依赖未满足时派发必然 409：前端直接置灰并说明等谁，省一次往返。
    if (isDispatchAction(a.key) && task.blocked_by.length > 0) {
      btn.disabled = true;
      btn.title = `等待依赖完成：${task.blocked_by.join("、")}`;
    }
    btn.addEventListener("click", (e) => {
      e.stopPropagation();
      void doAction(task, a.key);
    });
    return btn;
  }

  async function doAction(task: TaskView, key: string): Promise<void> {
    if (key === "schedule") { openSchedule(task); return; }
    if (key === "edit") { openTaskModal({ edit: task }); return; }
    if (key === "open_session") {
      const sid = lastSessionId(task);
      if (sid) onOpenSession(sid);
      return;
    }
    if (key === "refine") {
      // 任意层级都可再拆；in_progress/merging 等状态后端仍会拒绝。
      try {
        const resp = await refineTask(task.id);
        setRefineParent(resp.session_id, task.id);
        toast(`${task.id} 已创建拆分会话，等待子任务清单`);
        onOpenSession(resp.session_id);
      } catch (e) {
        toast(`拆分失败: ${(e as Error).message}`);
      }
      return;
    }
    if (key === "delete" && !window.confirm(
      `确认删除 ${task.id}？删除后将移入 archive，不能在看板中继续使用。`,
    )) return;
    const req = actionRequest(key, task.id);
    if (!req) return;
    try {
      await req;
      toast(actionToast(key, task.id));
      onSessionsChanged?.();
      if (key === "delete") closeDrawer();
    } catch (e) {
      toast(`操作失败: ${(e as Error).message}`);
    }
    await refresh({ silent: true });
  }

  // ── 定时弹窗 ──
  const scheduleMask = el("div", "tb-modal-mask");
  const scheduleModal = el("div", "tb-modal");
  scheduleMask.appendChild(scheduleModal);
  document.body.appendChild(scheduleMask);
  let scheduleTaskId: string | null = null;

  scheduleModal.appendChild(el("h4", undefined, "指定时间执行"));
  const scheduleSub = el("div", "tb-modal-sub");
  scheduleModal.appendChild(scheduleSub);
  const scheduleInput = document.createElement("input");
  scheduleInput.type = "datetime-local";
  scheduleModal.appendChild(scheduleInput);
  const quickTimes = el("div", "tb-quick-times");
  const quickBtn = (label: string, fn: () => Date): HTMLButtonElement => {
    const b = el("button", "tb-btn tb-btn-ghost tb-btn-sm", label) as HTMLButtonElement;
    b.type = "button";
    b.addEventListener("click", () => { scheduleInput.value = toLocalInput(fn()); });
    return b;
  };
  quickTimes.append(
    quickBtn("10 分钟后", () => new Date(Date.now() + 10 * 60000)),
    quickBtn("1 小时后", () => new Date(Date.now() + 60 * 60000)),
    quickBtn("今晚 20:00", () => { const d = new Date(); d.setHours(20, 0, 0, 0); return d; }),
    quickBtn("明早 9:00", () => { const d = new Date(Date.now() + 86400_000); d.setHours(9, 0, 0, 0); return d; }),
  );
  scheduleModal.appendChild(quickTimes);
  const scheduleActions = el("div", "tb-modal-actions");
  const scheduleCancel = el("button", "tb-btn tb-btn-ghost", "取消") as HTMLButtonElement;
  scheduleCancel.type = "button";
  scheduleCancel.addEventListener("click", closeSchedule);
  const scheduleOk = el("button", "tb-btn tb-btn-primary", "确认排期") as HTMLButtonElement;
  scheduleOk.type = "button";
  scheduleOk.addEventListener("click", () => void confirmSchedule());
  scheduleActions.append(scheduleCancel, scheduleOk);
  scheduleModal.appendChild(scheduleActions);
  scheduleMask.addEventListener("click", (e) => {
    if (e.target === scheduleMask) closeSchedule();
  });

  function openSchedule(task: TaskView): void {
    scheduleTaskId = task.id;
    scheduleSub.textContent = `${task.id} · ${task.title}`;
    const base = task.scheduled_at != null ? new Date(task.scheduled_at) : new Date(Date.now() + 3600_000);
    scheduleInput.value = toLocalInput(base);
    scheduleMask.classList.add("open");
  }
  function closeSchedule(): void {
    scheduleTaskId = null;
    scheduleMask.classList.remove("open");
  }
  async function confirmSchedule(): Promise<void> {
    const v = scheduleInput.value;
    if (!v) { toast("请先选择时间"); return; }
    const id = scheduleTaskId;
    if (!id) return;
    const ts = new Date(v).getTime();
    try {
      await updateTask(id, { scheduled_at: ts });
      closeSchedule();
      toast(`${id} 已排期 ${fmtTime(ts)}，到点自动执行`);
    } catch (e) {
      toast(`排期失败: ${(e as Error).message}`);
    }
    await refresh({ silent: true });
  }

  // ── 任务类型管理弹窗（UI 可配 task_type ↔ workflow，支持新增/绑定/删除） ──
  const typeMgrMask = el("div", "tb-modal-mask");
  const typeMgrModal = el("div", "tb-modal");
  // 放大一点以容纳表格
  typeMgrModal.style.maxWidth = "640px";
  typeMgrModal.style.width = "90vw";
  typeMgrMask.appendChild(typeMgrModal);
  document.body.appendChild(typeMgrMask);
  let typeMgrEditingId: string | null = null;
  function closeTypeManager(): void { typeMgrMask.classList.remove("open"); }
  typeMgrMask.addEventListener("click", (e) => { if (e.target === typeMgrMask) closeTypeManager(); });
  // Esc 关闭
  document.addEventListener("keydown", (e) => { if (e.key === "Escape" && typeMgrMask.classList.contains("open")) closeTypeManager(); });

  function renderTypeManager(): void {
    typeMgrModal.replaceChildren();
    typeMgrModal.appendChild(el("h4", undefined, "任务类型管理"));
    typeMgrModal.appendChild(el("div", "tb-modal-sub", "可视化配置 任务类型 ↔ Workflow。类型是可配注册表：内置类型可改默认 Workflow，自建类型可删。未指定类型/workflow 的任务走普通 manager。"));

    // 列表
    const listBox = el("div");
    listBox.style.display = "flex";
    listBox.style.flexDirection = "column";
    listBox.style.gap = "8px";
    listBox.style.margin = "12px 0";
    listBox.style.maxHeight = "38vh";
    listBox.style.overflowY = "auto";
    for (const tt of taskTypes) {
      const row = el("div");
      row.style.display = "flex";
      row.style.alignItems = "center";
      row.style.gap = "8px";
      row.style.padding = "8px 10px";
      row.style.border = "1px solid #e2e8f0";
      row.style.borderRadius = "10px";
      row.style.background = "#f8fafc";
      const icon = el("span", undefined, tt.icon || "🏷");
      icon.style.fontSize = "16px";
      const main = el("div");
      main.style.flex = "1";
      main.style.minWidth = "0";
      const title = el("div");
      title.style.fontWeight = "600";
      title.style.fontSize = "13px";
      title.textContent = `${tt.label}（${tt.id}）`;
      const desc = el("div");
      desc.style.fontSize = "12px";
      desc.style.color = "#64748b";
      const wfText = tt.default_workflow ? `↳ ${tt.default_workflow}` : "↳ 不绑定（走 manager）";
      const isoText = tt.isolated === undefined
        ? ""
        : tt.isolated ? " · 🌿 隔离执行" : " · 在项目工作区内执行";
      desc.textContent = `${tt.description ? tt.description + " · " : ""}${wfText}${isoText}`;
      main.append(title, desc);
      const editBtn = el("button", "tb-btn tb-btn-ghost tb-btn-sm", "编辑") as HTMLButtonElement;
      editBtn.type = "button";
      editBtn.addEventListener("click", () => openTypeForm(tt.id));
      const delBtn = el("button", "tb-btn tb-btn-danger tb-btn-sm", "删除") as HTMLButtonElement;
      delBtn.type = "button";
      delBtn.addEventListener("click", async () => {
        if (!confirm(`删除类型 ${tt.id}（${tt.label}）？已有任务不会自动改类型，但派发时不再按此类型推导。`)) return;
        delBtn.disabled = true;
        try { await deleteTaskType(tt.id); await refreshTaskTypes(); renderTypeManager(); await refresh({ silent: true }); toast(`已删除 ${tt.id}`); }
        catch (e) { toast(`删除失败: ${(e as Error).message}`); delBtn.disabled = false; }
      });
      row.append(icon, main, editBtn, delBtn);
      listBox.appendChild(row);
    }
    if (taskTypes.length === 0) {
      listBox.appendChild(el("div", "tb-hint", "（暂无类型）"));
    }
    typeMgrModal.appendChild(listBox);

    // 新增/编辑表单
    const formTitle = el("div", undefined, typeMgrEditingId ? `编辑 ${typeMgrEditingId}` : "新增任务类型");
    formTitle.style.fontWeight = "600";
    formTitle.style.marginTop = "8px";
    typeMgrModal.appendChild(formTitle);
    const form = document.createElement("form");
    form.style.display = "flex";
    form.style.flexDirection = "column";
    form.style.gap = "8px";
    form.style.marginTop = "8px";
    const idInput = document.createElement("input");
    idInput.type = "text";
    idInput.placeholder = "id（如 feature_bugfix2），小写字母开头，仅 a-z 0-9 _ -";
    idInput.style.padding = "6px 8px";
    idInput.style.border = "1px solid #e2e8f0";
    idInput.style.borderRadius = "8px";
    const labelInput = document.createElement("input");
    labelInput.type = "text";
    labelInput.placeholder = "展示名（如 缺陷修复）";
    labelInput.style.padding = "6px 8px";
    labelInput.style.border = "1px solid #e2e8f0";
    labelInput.style.borderRadius = "8px";
    const iconInput = document.createElement("input");
    iconInput.type = "text";
    iconInput.placeholder = "图标 emoji（如 🐛）";
    iconInput.style.padding = "6px 8px";
    iconInput.style.border = "1px solid #e2e8f0";
    iconInput.style.borderRadius = "8px";
    const descInput = document.createElement("input");
    descInput.type = "text";
    descInput.placeholder = "说明（可选）";
    descInput.style.padding = "6px 8px";
    descInput.style.border = "1px solid #e2e8f0";
    descInput.style.borderRadius = "8px";
    const colorInput = document.createElement("input");
    colorInput.type = "text";
    colorInput.placeholder = "颜色 #RRGGBB（可选，如 #ef4444）";
    colorInput.style.padding = "6px 8px";
    colorInput.style.border = "1px solid #e2e8f0";
    colorInput.style.borderRadius = "8px";
    const wfSel = document.createElement("select") as HTMLSelectElement;
    wfSel.style.padding = "6px 8px";
    wfSel.style.border = "1px solid #e2e8f0";
    wfSel.style.borderRadius = "8px";
    const wfNone = document.createElement("option");
    wfNone.value = "";
    wfNone.textContent = "不绑定 workflow（走普通 manager）";
    wfSel.appendChild(wfNone);
    for (const w of workflowsCache) {
      const o = document.createElement("option");
      o.value = w.name;
      o.textContent = w.description ? `${w.name}（${w.description}）` : w.name;
      wfSel.appendChild(o);
    }
    // 若编辑对象的工作流已不存在，保留占位
    if (typeMgrEditingId) {
      const cur = taskTypes.find(x => x.id === typeMgrEditingId);
      if (cur && cur.default_workflow && !workflowsCache.some(w => w.name === cur.default_workflow)) {
        const o = document.createElement("option");
        o.value = cur.default_workflow;
        o.textContent = `${cur.default_workflow}（已不存在）`;
        wfSel.appendChild(o);
      }
    }
    // 隔离执行三态。**必须回填并回传**：漏掉它的话，用户只是来改个图标，
    // 保存时 isolated 就被抹掉（PUT 是整体替换），任务类型的隔离设置静默
    // 变回内建默认——用户改过的行为悄悄失效。
    const isoSel = document.createElement("select") as HTMLSelectElement;
    isoSel.style.padding = "6px 8px";
    isoSel.style.border = "1px solid #e2e8f0";
    isoSel.style.borderRadius = "8px";
    for (const [v, text] of [
      ["", "内建判断（只读类型关，其余开）"],
      ["true", "开（独立 git worktree）"],
      ["false", "关（在项目工作区内）"],
    ]) {
      const o = document.createElement("option");
      o.value = v;
      o.textContent = text;
      isoSel.appendChild(o);
    }
    // 回填编辑值
    if (typeMgrEditingId) {
      const cur = taskTypes.find(x => x.id === typeMgrEditingId);
      if (cur) {
        idInput.value = cur.id;
        idInput.disabled = true;
        labelInput.value = cur.label;
        iconInput.value = cur.icon || "";
        descInput.value = cur.description || "";
        colorInput.value = cur.color || "";
        wfSel.value = cur.default_workflow || "";
        isoSel.value = isolationToSelectValue(cur.isolated);
      }
    } else {
      idInput.disabled = false;
    }
    const row1 = el("div"); row1.style.display = "flex"; row1.style.gap = "8px"; row1.append(idInput, labelInput, iconInput);
    const row2 = el("div"); row2.style.display = "flex"; row2.style.gap = "8px"; row2.append(descInput, colorInput);
    const wfRow = el("div"); wfRow.style.display = "flex"; wfRow.style.gap = "8px"; wfRow.style.alignItems = "center";
    wfRow.append(el("span", undefined, "默认 Workflow"), wfSel);
    const isoRow = el("div"); isoRow.style.display = "flex"; isoRow.style.gap = "8px"; isoRow.style.alignItems = "center";
    isoRow.append(el("span", undefined, "隔离执行"), isoSel);
    form.append(row1, row2, wfRow, isoRow);
    const actions = el("div", "tb-modal-actions");
    const cancelBtn = el("button", "tb-btn tb-btn-ghost", "取消") as HTMLButtonElement;
    cancelBtn.type = "button";
    cancelBtn.addEventListener("click", () => { typeMgrEditingId = null; renderTypeManager(); });
    const saveBtn = el("button", "tb-btn tb-btn-primary", typeMgrEditingId ? "保存" : "创建") as HTMLButtonElement;
    saveBtn.type = "submit";
    const resetBtn = el("button", "tb-btn tb-btn-ghost tb-btn-sm", "清空表单") as HTMLButtonElement;
    resetBtn.type = "button";
    resetBtn.addEventListener("click", () => { typeMgrEditingId = null; renderTypeManager(); });
    actions.append(resetBtn, cancelBtn, saveBtn);
    form.appendChild(actions);
    form.addEventListener("submit", async (e) => {
      e.preventDefault();
      const id = idInput.value.trim();
      const label = labelInput.value.trim();
      if (!id || !label) { toast("id 与展示名必填"); return; }
      const entry = {
        id,
        label,
        icon: iconInput.value.trim() || "🏷",
        description: descInput.value.trim(),
        color: colorInput.value.trim() || "#64748b",
        default_workflow: wfSel.value.trim(),
        // "" = 不声明（省略字段，落回内建判断）；否则显式 true/false。
        ...(isolationFromSelectValue(isoSel.value) === null
          ? {}
          : { isolated: isolationFromSelectValue(isoSel.value) as boolean }),
      } as TaskTypeEntry;
      saveBtn.disabled = true;
      try {
        if (typeMgrEditingId) {
          await putTaskType(typeMgrEditingId, entry);
          toast(`已更新 ${id}`);
        } else {
          await createTaskType(entry);
          toast(`已创建 ${id}`);
        }
        typeMgrEditingId = null;
        await refreshTaskTypes();
        renderTypeManager();
        await refresh({ silent: true });
      } catch (err) {
        toast(`保存失败: ${(err as Error).message}`);
        saveBtn.disabled = false;
      }
    });
    typeMgrModal.appendChild(form);

    const foot = el("div", "tb-modal-actions");
    const closeBtn = el("button", "tb-btn tb-btn-ghost", "关闭") as HTMLButtonElement;
    closeBtn.type = "button";
    closeBtn.addEventListener("click", closeTypeManager);
    foot.appendChild(closeBtn);
    typeMgrModal.appendChild(foot);
  }
  function openTypeForm(id?: string): void { typeMgrEditingId = id ?? null; renderTypeManager(); }
  async function openTypeManager(): Promise<void> {
    await Promise.all([refreshTaskTypes(), refreshWorkflows()]);
    typeMgrEditingId = null;
    renderTypeManager();
    typeMgrMask.classList.add("open");
  }

  // 任务类型注册表缓存（可配置：config/task_types.toml）
  let taskTypes: TaskTypeEntry[] = [];
  let workflowsCache: WorkflowSummary[] = [];
  async function refreshTaskTypes(): Promise<void> {
    try { taskTypes = await listTaskTypes(); } catch { /* keep old */ }
  }
  async function refreshWorkflows(): Promise<void> {
    try { workflowsCache = await listWorkflows(); } catch { workflowsCache = []; }
  }
  void refreshTaskTypes();
  void refreshWorkflows();

  // ── 新建 / 编辑任务弹窗 ──
  const taskMask = el("div", "tb-modal-mask");
  const taskModal = el("div", "tb-modal");
  taskMask.appendChild(taskModal);
  document.body.appendChild(taskMask);
  let editingTaskId: string | null = null;

  const taskModalTitle = el("h4", undefined, "新建任务");
  taskModal.appendChild(taskModalTitle);
  const taskForm = document.createElement("form");
  taskForm.className = "tb-form";

  const titleLabel = el("label", "tb-field", "标题");
  const titleInput = document.createElement("input");
  titleInput.type = "text";
  titleInput.required = true;
  titleInput.placeholder = "任务标题（必填）";
  titleLabel.appendChild(titleInput);

  const descLabel = el("label", "tb-field", "描述");
  const descInput = document.createElement("textarea");
  descInput.rows = 4;
  descInput.placeholder = "任务描述：背景、验收标准、交给 manager 的说明…";
  descLabel.appendChild(descInput);

  const pathsLabel = el("label", "tb-field", "输入/涉及路径（每行一个）");
  const pathsInput = document.createElement("textarea");
  pathsInput.rows = 2;
  pathsInput.placeholder = "例如 src/cache/；用于上下文与并发冲突判断，不授予写权限";
  pathsLabel.appendChild(pathsInput);

  const artifactLabel = el("label", "tb-field", "产物写入边界（每行一个）");
  const artifactEnabled = document.createElement("input");
  artifactEnabled.type = "checkbox";
  const artifactToggle = el("span", undefined, " 启用硬边界（勾选且留空 = 只读）");
  artifactLabel.append(artifactEnabled, artifactToggle);
  const artifactInput = document.createElement("textarea");
  artifactInput.rows = 2;
  artifactInput.placeholder = "例如 docs/learn/；未勾选 = 兼容旧任务，不限制写入";
  artifactLabel.appendChild(artifactInput);

  const row = el("div", "tb-form-row");
  const prioLabel = el("label", "tb-field", "优先级");
  const prioSelect = document.createElement("select");
  for (const p of [1, 2, 3, 4]) {
    const opt = document.createElement("option");
    opt.value = String(p);
    opt.textContent = `P${p}`;
    if (p === 3) opt.selected = true;
    prioSelect.appendChild(opt);
  }
  prioLabel.appendChild(prioSelect);

  const parentLabel = el("label", "tb-field", "父任务（可选）");
  const parentSelect = document.createElement("select");
  parentLabel.appendChild(parentSelect);

  const typeLabel = el("label", "tb-field", "任务类型（可选）");
  const typeSelect = document.createElement("select");
  typeLabel.appendChild(typeSelect);
  // 选项由 taskTypes 填充（见 populateTypeSelect）

  const wfLabel = el("label", "tb-field", "Workflow（可选）");
  const wfSelect = document.createElement("select");
  wfLabel.appendChild(wfSelect);
  // 隔离执行：三态（跟随类型默认 / 强制开 / 强制关）。开 = 在独立 git
  // worktree 里跑，与同族任务并行时不会互相覆盖文件。
  const isoLabel = el("label", "tb-field", "隔离执行");
  const isoSelect = document.createElement("select");
  for (const [v, text] of [["", "跟随任务类型默认"], ["true", "开（独立 worktree）"], ["false", "关（在项目工作区内）"]]) {
    const opt = document.createElement("option");
    opt.value = v;
    opt.textContent = text;
    isoSelect.appendChild(opt);
  }
  isoLabel.appendChild(isoSelect);
  row.append(prioLabel, typeLabel, parentLabel, wfLabel, isoLabel);

  // 依赖：多选（依赖全部 done 后本任务才可派发）。同族任务默认并行，
  // 顺序**只能**由这里表达——写在描述里的「本任务依赖 X」派发逻辑读不到。
  const depsLabel = el("label", "tb-field", "依赖（全部完成后才可派发）");
  const depsSelect = document.createElement("select");
  depsSelect.multiple = true;
  depsSelect.size = 5;
  depsLabel.appendChild(depsSelect);

  const formActions = el("div", "tb-modal-actions");
  const formCancel = el("button", "tb-btn tb-btn-ghost", "取消") as HTMLButtonElement;
  formCancel.type = "button";
  formCancel.addEventListener("click", closeTaskModal);
  const formOk = el("button", "tb-btn tb-btn-primary", "创建") as HTMLButtonElement;
  formOk.type = "submit";
  formActions.append(formCancel, formOk);

  taskForm.append(titleLabel, descLabel, pathsLabel, artifactLabel, row, depsLabel, formActions);
  taskModal.appendChild(taskForm);
  taskMask.addEventListener("click", (e) => {
    if (e.target === taskMask) closeTaskModal();
  });
  taskForm.addEventListener("submit", (e) => {
    e.preventDefault();
    void submitTaskForm();
  });

  function populateTypeSelect(selected: string): void {
    typeSelect.replaceChildren();
    const none = document.createElement("option");
    none.value = "";
    none.textContent = "不指定类型（走普通 manager）";
    typeSelect.appendChild(none);
    for (const tt of taskTypes) {
      const opt = document.createElement("option");
      opt.value = tt.id;
      opt.textContent = `${tt.icon} ${tt.label}（${tt.id}）`;
      opt.title = tt.description;
      typeSelect.appendChild(opt);
    }
    if (selected && !taskTypes.some(v => v.id === selected)) {
      const opt = document.createElement("option");
      opt.value = selected;
      opt.textContent = `${selected}（已不存在）`;
      typeSelect.appendChild(opt);
    }
    typeSelect.value = selected;
  }

  /** 用当前可选 workflow 列表填充下拉框；首项是「不绑定」。 */
  function populateWorkflowSelect(wfs: WorkflowSummary[], selected: string): void {
    wfSelect.replaceChildren();
    const none = document.createElement("option");
    none.value = "";
    none.textContent = "不绑定 workflow";
    wfSelect.appendChild(none);
    for (const w of wfs) {
      const opt = document.createElement("option");
      opt.value = w.name;
      opt.textContent = w.description ? `${w.name}（${w.description}）` : w.name;
      wfSelect.appendChild(opt);
    }
    // 绑定的 workflow 可能已被删除：保留一个占位项让当前值可见。
    if (selected && !wfs.some((w) => w.name === selected)) {
      const opt = document.createElement("option");
      opt.value = selected;
      opt.textContent = `${selected}（已不存在）`;
      wfSelect.appendChild(opt);
    }
    wfSelect.value = selected;
  }

  function openTaskModal(opts2: { parentId?: string; edit?: TaskView } = {}): void {
    editingTaskId = opts2.edit?.id ?? null;
    taskModalTitle.textContent = opts2.edit ? `编辑任务 ${opts2.edit.id}` : "新建任务";
    formOk.textContent = opts2.edit ? "保存" : "创建";
    titleInput.value = opts2.edit?.title ?? "";
    descInput.value = opts2.edit?.description ?? "";
    pathsInput.value = (opts2.edit?.paths ?? []).join("\n");
    artifactEnabled.checked = opts2.edit?.artifact_paths != null;
    artifactInput.value = (opts2.edit?.artifact_paths ?? []).join("\n");
    artifactInput.disabled = !artifactEnabled.checked;
    artifactEnabled.onchange = () => {
      artifactInput.disabled = !artifactEnabled.checked;
    };
    prioSelect.value = String(opts2.edit?.priority ?? 3);

    // 父任务候选：列全部任务（按树形缩进帮助辨识层级）；编辑时排除
    // 自身及全部后代，防止把任务挂到自己的子树下成环。
    parentSelect.replaceChildren();
    const none = document.createElement("option");
    none.value = "";
    none.textContent = "（无 — 作为根任务）";
    parentSelect.appendChild(none);
    for (const { task: t, depth } of parentOptions(tasks, opts2.edit?.id)) {
      const opt = document.createElement("option");
      opt.value = t.id;
      opt.textContent = `${"　".repeat(depth)}${t.id} · ${t.title}`;
      parentSelect.appendChild(opt);
    }
    parentSelect.value = opts2.parentId ?? opts2.edit?.parent_id ?? "";
    // 拆分子任务入口进来时父任务固定，不允许改。
    parentSelect.disabled = !!opts2.parentId;

    // 任务类型下拉
    const typeSelected = opts2.edit?.task_type ?? "";
    populateTypeSelect(typeSelected);
    // 类型变化时提示默认 workflow（显式 workflow 为空时有效）
    typeSelect.onchange = () => {
      if (wfSelect.value) return;
      const tt = taskTypes.find(v => v.id === typeSelect.value);
      if (tt?.default_workflow) {
        wfSelect.title = `类型 ${tt.id} 的默认 workflow：${tt.default_workflow}（留空即按此推导）`;
      } else {
        wfSelect.title = "";
      }
    };
    // workflow 下拉：先按编辑值/空值放好占位，再异步拉最新列表填充。
    const wfSelected = opts2.edit?.workflow ?? "";
    populateWorkflowSelect([], wfSelected);
    void listWorkflows()
      .catch(() => [] as WorkflowSummary[])
      .then((wfs) => {
        // 弹窗仍开着才回填（避免关掉后改到无关状态）。
        if (taskMask.classList.contains("open")) {
          populateWorkflowSelect(wfs, wfSelect.value || wfSelected);
        }
      });

    // 隔离开关（三态）
    isoSelect.value = isolationToSelectValue(opts2.edit?.isolated);
    const isoHintOf = (typeId: string): string => {
      const tt = taskTypes.find(v => v.id === typeId);
      return tt ? `类型 ${tt.id} 的默认：${tt.isolated ?? "（内建判断：只读类型关，其余开）"}` : "";
    };
    isoSelect.title = isoHintOf(typeSelect.value);

    // 依赖候选：全部任务，排除自身与自己的后代/祖先（父子是聚合关系，
    // 声明成依赖会死锁——后端也会 400，这里先不给选）。
    depsSelect.replaceChildren();
    const current = new Set(opts2.edit?.depends_on ?? []);
    for (const t of dependencyCandidates(tasks, opts2.edit?.id)) {
      const opt = document.createElement("option");
      opt.value = t.id;
      const st = STATES[t.state]?.name ?? t.state;
      opt.textContent = `${t.id} · ${t.title}（${st}）`;
      opt.selected = current.has(t.id);
      depsSelect.appendChild(opt);
    }

    taskMask.classList.add("open");
    titleInput.focus();
  }
  function closeTaskModal(): void {
    editingTaskId = null;
    taskMask.classList.remove("open");
  }
  async function submitTaskForm(): Promise<void> {
    const title = titleInput.value.trim();
    if (!title) { toast("请填写标题"); return; }
    const description = descInput.value.trim();
    const parsePaths = (value: string): string[] => value
      .split(/\r?\n|,/)
      .map((path) => path.trim())
      .filter(Boolean);
    const paths = parsePaths(pathsInput.value);
    const artifact_paths = artifactEnabled.checked ? parsePaths(artifactInput.value) : null;
    const priority = Number(prioSelect.value);
    const workflow = wfSelect.value;
    const task_type = (typeSelect as HTMLSelectElement).value;
    // 隔离三态：""=跟随类型（PATCH 用 null 表示），"true"/"false"=显式。
    const isolated = isolationFromSelectValue(isoSelect.value);
    const depends_on = Array.from(depsSelect.selectedOptions).map(o => o.value);
    try {
      if (editingTaskId) {
        await updateTask(editingTaskId, {
          title, description, priority,
          task_type: task_type || null,
          workflow: workflow || null,
          isolated,
          paths,
          artifact_paths,
          depends_on,
        });
        toast(`${editingTaskId} 已保存`);
      } else {
        const parentId = parentSelect.value || undefined;
        const created = await createTask({
          title,
          description: description || undefined,
          priority,
          parent_id: parentId,
          task_type: task_type || undefined,
          workflow: workflow || undefined,
          isolated: isolated ?? undefined,
          paths: paths.length > 0 ? paths : undefined,
          artifact_paths: artifactEnabled.checked ? artifact_paths ?? [] : undefined,
          depends_on: depends_on.length > 0 ? depends_on : undefined,
        });
        toast(`${created.id} 已创建${parentId ? `（${parentId} 的子任务）` : ""}`);
      }
      closeTaskModal();
    } catch (e) {
      toast(`保存失败: ${(e as Error).message}`);
      return;
    }
    await refresh({ silent: true });
  }

  // ── 渲染看板 ──
  function render(): void {
    container.boardEl.replaceChildren();
    // 每列放该状态的根任务；子任务递归嵌在父卡片下方（缩进 + 展开/折叠），
    // 不按子任务自身状态散到其它列 —— 嵌套卡片带状态芯片标明真实状态。
    // 父已不在列表中的孤儿任务按根处理，避免整棵子树从看板消失。
    const byId = new Map(tasks.map(t => [t.id, t]));
    const roots = tasks.filter(t => !t.parent_id || !byId.has(t.parent_id));
    for (const key of COLUMN_ORDER) {
      const st = STATES[key];
      const list = roots.filter(t => t.state === key);
      const col = el("div", "tb-column");
      const head = el("div", "tb-column-header");
      const dot2 = el("span", "tb-state-dot");
      dot2.style.background = st.color;
      head.append(dot2,
        el("span", "tb-state-name", st.name),
        el("span", "tb-count", String(list.length)),
        el("span", "tb-hint", st.hint));
      col.appendChild(head);
      const bodyEl = el("div", "tb-column-body");
      for (const task of list) bodyEl.appendChild(renderTaskNode(task, 0));
      col.appendChild(bodyEl);
      container.boardEl.appendChild(col);
    }
    // 顶栏统计（统计所有任务，含子任务）
    container.statRunningEl.textContent = String(tasks.filter(t => t.state === "in_progress").length);
    container.statScheduledEl.textContent = String(tasks.filter(t => t.state === "todo" && t.scheduled_at != null).length);
    container.statReviewEl.textContent = String(tasks.filter(t => t.state === "human_review").length);
  }

  /** 递归渲染任务节点：卡片 +（未折叠时）缩进的子任务树。 */
  function renderTaskNode(task: TaskView, depth: number): HTMLElement {
    const node = el("div", "tb-tree-node");
    node.appendChild(renderCard(task, depth));
    const kids = childTasksOf(tasks, task.id);
    if (kids.length > 0 && !collapsedIds.has(task.id)) {
      const box = el("div", "tb-tree-children");
      for (const k of kids) box.appendChild(renderTaskNode(k, depth + 1));
      node.appendChild(box);
    }
    return node;
  }

  function renderCard(task: TaskView, depth = 0): HTMLElement {
    const card = el("div", "tb-card");
    card.addEventListener("click", () => openDrawer(task.id));

    const top = el("div", "tb-card-top");
    // 有子任务的卡片带展开/折叠开关（作用于直接子任务那一层）。
    const kids = childTasksOf(tasks, task.id);
    if (kids.length > 0) {
      const collapsed = collapsedIds.has(task.id);
      const toggle = el("button", "tb-tree-toggle", `${collapsed ? "▸" : "▾"} ${kids.length}`) as HTMLButtonElement;
      toggle.type = "button";
      toggle.title = collapsed ? "展开子任务" : "折叠子任务";
      toggle.addEventListener("click", (e) => {
        e.stopPropagation();
        if (collapsed) collapsedIds.delete(task.id); else collapsedIds.add(task.id);
        render();
      });
      top.appendChild(toggle);
    }
    top.appendChild(el("span", "tb-task-id", task.id));
    if (!task.parent_id) top.append(contextButton(task));
    // 嵌套卡片不再能从列位置看出状态，补一个状态芯片。
    if (depth > 0) {
      const st = STATES[task.state] ?? STATES.backlog;
      const chip = el("span", "tb-chip", st.name);
      chip.style.background = st.bg;
      chip.style.color = st.color;
      top.appendChild(chip);
    }
    top.appendChild(el("span", `tb-prio p${task.priority}`, `P${task.priority}`));
    card.appendChild(top);
    card.appendChild(el("div", "tb-title", task.title));

    const meta = el("div", "tb-meta");
    if (task.task_type) {
      const tt = taskTypes.find(v => v.id === task.task_type);
      const label = tt ? `${tt.icon} ${tt.label}` : task.task_type;
      meta.appendChild(el("span", "tb-chip tb-chip-type", label));
    }
    if (task.workflow) {
      meta.appendChild(el("span", "tb-chip tb-chip-workflow", `🔀 ${task.workflow}`));
    } else if (task.task_type) {
      const tt = taskTypes.find(v => v.id === task.task_type);
      if (tt?.default_workflow) {
        meta.appendChild(el("span", "tb-chip tb-chip-workflow hint", `↳ ${tt.default_workflow}`));
      }
    }
    if (task.needs_split) {
      meta.appendChild(el("span", "tb-chip tb-chip-split", "🪓 待拆"));
    }
    if (task.scheduled_at != null && task.state === "todo") {
      const due = task.scheduled_at <= Date.now();
      meta.appendChild(el("span", `tb-chip tb-chip-sched${due ? " due" : ""}`,
        `🕐 ${due ? "到点待派发" : fmtTime(task.scheduled_at) + " 执行"}`));
    }
    const sessionId = lastSessionId(task);
    if (sessionId) {
      const chip = el("span", "tb-chip tb-chip-session", "💬 session");
      chip.title = sessionId;
      chip.addEventListener("click", (e) => {
        e.stopPropagation();
        onOpenSession(sessionId);
      });
      meta.appendChild(chip);
    }
    if (task.state === "in_progress" && task.runs.length > 0) {
      meta.appendChild(el("span", "tb-chip tb-chip-rounds", `run #${task.runs.length}`));
    }
    if (task.sub_total > 0) {
      meta.appendChild(el("span", "tb-chip tb-chip-rounds", `子任务 ${task.sub_done}/${task.sub_total}`));
    }
    // 隔离工作树：在跑/待合并时显示分支，否则只提示"会隔离执行"。
    if (task.worktree) {
      const chip = el("span", "tb-chip tb-chip-worktree", `🌿 ${task.worktree.branch}`);
      chip.title = `隔离工作树：${task.worktree.root}\n从 ${task.worktree.base_branch} 派生`;
      meta.appendChild(chip);
    } else if (task.isolated_effective) {
      const chip = el("span", "tb-chip hint", "🌿 隔离执行");
      chip.title = task.isolated === null
        ? "按任务类型默认在独立 git worktree 里执行"
        : "本任务显式声明在独立 git worktree 里执行";
      meta.appendChild(chip);
    }
    // 依赖：未满足的显式标出（挡住派发），全部满足但声明过的低调提示。
    if (task.blocked_by.length > 0) {
      const queued = task.dispatch_pending ? "，已排队自动开跑" : "";
      const chip = el("span", "tb-chip tb-chip-blocked",
        `${task.dispatch_pending ? "⏳" : "⛔"} 等待 ${task.blocked_by.join("、")}`);
      chip.title = `依赖未完成${queued}：${task.blocked_by.join("、")}`;
      meta.appendChild(chip);
    } else if (task.dispatch_pending) {
      // 依赖满足但仍 pending = 被文件范围冲突挡着，等在跑任务结束。
      const chip = el("span", "tb-chip tb-chip-blocked", "⏳ 排队中（文件范围冲突）");
      chip.title = "已排队：与在跑任务的文件范围重叠，对方完成后自动开跑";
      meta.appendChild(chip);
    } else if (task.depends_on.length > 0) {
      const chip = el("span", "tb-chip hint", `⛓ 依赖 ${task.depends_on.length} 项已完成`);
      chip.title = `依赖：${task.depends_on.join("、")}`;
      meta.appendChild(chip);
    }
    card.appendChild(meta);

    // 卡片快捷动作（只放主动作，其余进抽屉）
    const primary = effectiveActions(task).find(a => a.kind === "primary");
    if (primary) {
      const quick = el("div", "tb-quick-actions");
      quick.appendChild(actionButton(task, primary, true));
      card.appendChild(quick);
    }
    return card;
  }

  // ── 数据 ──
  async function refresh(opts2: { silent?: boolean } = {}): Promise<void> {
    if (isLoading) return;
    isLoading = true;
    if (!opts2.silent) setStatus("加载中…");
    try {
      tasks = await listTasks();
      loadedOnce = true;
      publishBoardTasks(tasks);
      setStatus(`已加载 ${tasks.length} 个任务 · 每 ${POLL_INTERVAL_MS / 1000}s 自动刷新`);
      render();
      if (drawerTaskId) renderDrawer();
    } catch (e) {
      setStatus(`加载失败: ${(e as Error).message}`, true);
      if (loadedOnce) toast(`刷新失败: ${(e as Error).message}`);
    } finally {
      isLoading = false;
    }
  }

  function startPolling(): void {
    stopPolling();
    pollTimer = window.setInterval(() => void refresh({ silent: true }), POLL_INTERVAL_MS);
  }
  function stopPolling(): void {
    if (pollTimer !== null) {
      window.clearInterval(pollTimer);
      pollTimer = null;
    }
  }

  // ── 开关 ──
  function open(): void {
    container.panelEl.classList.remove("hidden");
    void refresh();
    startPolling();
  }
  function close(): void {
    container.panelEl.classList.add("hidden");
    stopPolling();
    closeDrawer();
    closeSchedule();
    closeTaskModal();
  }

  container.openBtn.addEventListener("click", open);
  container.closeBtn.addEventListener("click", close);
  container.newBtn.addEventListener("click", () => openTaskModal());
  container.dispatchAllBtn.addEventListener("click", () => void dispatchAll());
  container.manageTypesBtn.addEventListener("click", () => void openTypeManager());

  /** 「派发全部」：后端按优先级批量派发 todo，冲突/超限的留 todo 等位。 */
  async function dispatchAll(): Promise<void> {
    container.dispatchAllBtn.disabled = true;
    try {
      const resp = await dispatchReady();
      toast(dispatchReadyToast(resp));
    } catch (e) {
      toast(`派发失败: ${(e as Error).message}`);
    } finally {
      container.dispatchAllBtn.disabled = false;
    }
    await refresh({ silent: true });
  }

  return {
    isOpen: () => !container.panelEl.classList.contains("hidden"),
    open,
    close,
  };
}
