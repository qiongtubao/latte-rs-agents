import type { SessionInfo, ChatEvent } from "./api";
import {
  ensureSession, listSessions, createSession,
  switchSession, getSession, subscribeEvents, fetchSubsession,
  persistSessionId, getSessionHistory, getCurrentSessionId, forkSession,
  getPendingPrompts,
  renameSession, deleteSession,
  getRolesConfig, onSessionEvent, announceSession, onPromptDismissed, setStreamMode,
} from "./api";
import "highlight.js/styles/github.css";
import "katex/dist/katex.min.css";
import { mountChat } from "./chat_impl";
import type { ChatController } from "./chat_impl";
import { installDocLinkHandler } from "./doc_viewer";
import { installImageModalHandler } from "./image_modal";
import { mountTrace } from "./trace";
import { mountSelfLoop } from "./self-loop";
import { mountRoleGraph } from "./role_graph";
import { mountRoleEditor } from "./role_editor";
import { mountToolsPanel } from "./tools_panel";
import { mountModelsPanel } from "./models_panel";
import { mountWorkflowsPanel } from "./workflows_panel";
import { mountTestDialog } from "./test_panel";
import { mountLogPanel } from "./log";
import { mountTaskBoard } from "./task_board";
import type { LatteUiApi } from "./host";
import { waitForHost, setUiApi, installUiCallListener } from "./host";
import { initTransport } from "./transport";
import { extractCodeRefs, makeRefChips } from "./linkify";
import { pendingAfterHistory } from "./history_merge";

function $(id: string): HTMLElement {
  const el = document.getElementById(id);
  if (!el) throw new Error(`#${id} not found`);
  return el;
}

function truncateLabel(text: string, max = 40): string {
  return text.length > max ? `${text.slice(0, max)}…` : text;
}

async function refreshSessionSelect(
  select: HTMLSelectElement,
  currentId: string,
): Promise<void> {
  const sessions = await listSessions();
  select.innerHTML = "";
  for (const s of sessions) {
    const opt = document.createElement("option");
    opt.value = s.session_id;
    const custom = s.label?.trim();
    const label = custom
      ? truncateLabel(custom)
      : s.preview && s.preview !== "(new)" && s.preview !== "(no user message yet)"
        ? `${truncateLabel(s.preview)} (${s.initial_role})`
        : `(${s.initial_role}, ${s.session_id.slice(0, 12)}…)`;
    opt.textContent = label;
    // 暂停状态徽章：⏸ 前缀。option 里没有独立 badge DOM，直接用
    // 文本标记，下拉框当前选中时也能看到。
    if (s.is_paused) opt.textContent = `⏸ ${label}`;
    opt.title = s.session_id;
    if (s.session_id === currentId) opt.selected = true;
    select.appendChild(opt);
  }
}

async function main(): Promise<void> {
  // Host handshake (design doc §5): resolves instantly when the editor
  // already injected __LATTE_HOST__, otherwise waits ≤250ms and falls
  // back to plain browser/CLI mode. Everything host-side is
  // feature-detected, so behavior is unchanged without a host.
  const host = await waitForHost();
  // Phase 2: the editor may inject an IPC transport (contract C1) —
  // only possible via same-origin __LATTE_HOST__. Without one the
  // transport lazily defaults to HttpSseTransport (web mode 无感).
  if (host?.transport) initTransport(host.transport);
  let currentId: string;
  try {
    currentId = await ensureSession();
  } catch (e) {
    showFatal(`failed to create/load session: ${String(e)}`);
    return;
  }
  let session: SessionInfo;
  try {
    session = await getSession();
  } catch (e) {
    showFatal(`failed to load session: ${String(e)}`);
    return;
  }
  console.log(`[ui] session_id=${currentId}, role=${session.role}`);

  async function showPanelEvents(
    label: string,
    load: () => Promise<Record<string, unknown>[]>,
    render: (event: Record<string, unknown>) => HTMLElement = renderSubsessionEvent,
  ): Promise<void> {
    $("subsession-label").textContent = label;
    const body = $("subsession-body");
    body.textContent = "fetching…";
    $("subsession-panel").classList.remove("hidden");
    try {
      const events = await load();
      body.innerHTML = "";
      if (events.length === 0) {
        body.textContent = "(没有捕获到事件)";
        return;
      }
      for (const event of events) {
        if (!(event as Record<string, unknown>).__truncated__) {
          body.appendChild(render(event));
        }
      }
    } catch (e) {
      body.textContent = `error: ${String(e)}`;
    }
  }

  let sseDisconnector: () => void = () => {};
  let sseConnector: () => void = () => {};

  installDocLinkHandler();
  installImageModalHandler();
  const chat: ChatController = mountChat({
    container: {
      messagesEl: $("messages"),
      formEl: $("chat-form") as HTMLFormElement,
      inputEl: $("chat-input") as HTMLTextAreaElement,
      sendBtn: $("chat-send") as HTMLButtonElement,
      clearBtn: $("chat-clear") as HTMLButtonElement,
      quitBtn: $("chat-quit") as HTMLButtonElement,
      pauseBtn: $("chat-pause") as HTMLButtonElement,
      resumeBtn: $("chat-resume") as HTMLButtonElement,
      statusPill: $("status-pill"),
      roleSelect: $("role-select") as HTMLSelectElement,
      rolePauseToggle: $("role-pause-toggle") as HTMLButtonElement,
      rolePill: $("role-pill"),
      modelPill: $("model-pill"),
      footerMsg: $("footer-msg"),
    },
    initialRole: session.role,
    initialModel: session.model ?? undefined,
    onRoleSwitch: async (roleId) => { chat.setRoleSelected(roleId); },
    onReconnect: () => sseConnector(),
    onEditRole: (roleId) => { roleEditor.open(roleId); },
    onShowSubsession: (subId, label) => {
      void showPanelEvents(
        label,
        async () => (await fetchSubsession(subId)) as Record<string, unknown>[],
      );
    },
    onShowSessionLog: () => {
      void showPanelEvents(
        "本次执行日志",
        async () => (await getSessionHistory(getCurrentSessionId() || currentId)) as Record<string, unknown>[],
        renderChatHistoryEvent,
      );
    },
    onFork: async (events) => {
      const sourceId = getCurrentSessionId() || currentId;
      if (!sourceId) return;
      try {
        const newId = await forkSession(sourceId, events);
        await activateSession(newId, { created: true });
        chat.setFooter(`🍴 已分叉 ${events.length} 个事件 → ${newId}`);
      } catch (e) {
        chat.setFooter(`fork failed: ${String(e)}`);
      }
    },
  });
  // 跨 tab prompt-dismissed：另一 tab dismiss/import 同 id 弹框 → 本
  // tab 摘卡 + 关弹窗。服务端 PROMPTS/pending-asks 已清，bus 仅补本地
  // 状态缺口。
  onPromptDismissed((promptId) => {
    chat.removePrompt(promptId);
  });

  // 加载角色配置文件路径，用于聊天气泡第一行显示文件名
  getRolesConfig().then(config => {
    const paths: Record<string, string> = {};
    for (const role of config.roles) {
      paths[role.id] = role.config_path;
    }
    chat.setRoleFilePaths(paths);
  }).catch(() => {
    // 非关键功能，加载失败忽略
  });
  chat.refreshRoles(session.available_roles, session.role);
  $("subsession-close").addEventListener("click", () => {
    $("subsession-panel").classList.add("hidden");
  });

  const trace = mountTrace({
    container: {
      panelEl: $("trace-panel"), listEl: $("trace-list"),
      sessionSelectEl: $("trace-session-select") as HTMLSelectElement,
      refreshBtn: $("trace-refresh") as HTMLButtonElement,
      toggleBtn: $("trace-toggle") as HTMLButtonElement,
      closeBtn: $("trace-close") as HTMLButtonElement,
    },
  });
  await trace.refresh();

  const selfLoop = mountSelfLoop({
    container: {
      panelEl: $("self-loop-panel"), openBtn: $("self-loop-btn") as HTMLButtonElement,
      closeBtn: $("self-loop-close") as HTMLButtonElement,
      formEl: $("self-loop-form") as HTMLFormElement,
      taskInputEl: $("self-loop-task") as HTMLInputElement,
      maxInputEl: $("self-loop-max") as HTMLInputElement,
      progressEl: $("self-loop-progress"),
      screenshotsEl: $("self-loop-screenshots"),
    },
  });

  const roleGraph = mountRoleGraph({
    container: {
      panelEl: $("role-graph-panel"), openBtn: $("role-graph-btn") as HTMLButtonElement,
      closeBtn: $("role-graph-close") as HTMLButtonElement,
      refreshBtn: $("role-graph-refresh") as HTMLButtonElement,
      statsEl: $("role-graph-stats"), bodyEl: $("role-graph-body"),
    },
  });

  const roleEditor = mountRoleEditor({
    container: {
      panelEl: $("role-editor-panel"),
      roleSelect: $("role-editor-role-select") as HTMLSelectElement,
      closeBtn: $("role-editor-close") as HTMLButtonElement,
      refreshBtn: $("role-editor-refresh") as HTMLButtonElement,
      newBtn: $("role-editor-new") as HTMLButtonElement,
      deleteBtn: $("role-editor-delete") as HTMLButtonElement,
      formEl: $("role-editor-form") as HTMLFormElement,
      nameInput: $("role-editor-name") as HTMLInputElement,
      iconInput: $("role-editor-icon") as HTMLInputElement,
      tierSelect: $("role-editor-tier") as HTMLSelectElement,
      chainEl: $("role-editor-chain"),
      chainBrowseBtn: $("role-editor-chain-browse") as HTMLButtonElement,
      temperatureInput: $("role-editor-temperature") as HTMLInputElement,
      toolsEl: $("role-editor-tools"),
      codePathsInput: $("role-editor-code-paths") as HTMLTextAreaElement,
      promptInput: $("role-editor-prompt") as HTMLTextAreaElement,
      statusEl: $("role-editor-status"),
      testRoleBtn: $("role-editor-test-role") as HTMLButtonElement,
      pathsEl: $("role-editor-paths"),
      // TOML 源文件编辑
      tabBarEl: $("role-editor-tab-bar"),
      tabBtns: document.querySelector("#role-editor-tab-bar")!.querySelectorAll<HTMLButtonElement>(".role-editor-tab"),
      formPane: $("role-editor-form"),
      tomlPane: $("role-editor-toml-pane"),
      tomlEditor: $("role-editor-toml-editor") as HTMLTextAreaElement,
      tomlSaveBtn: $("role-editor-toml-save") as HTMLButtonElement,
      tomlReloadBtn: $("role-editor-toml-reload") as HTMLButtonElement,
      tomlStatusEl: $("role-editor-toml-status"),
    },
  });
  $("role-editor-btn").addEventListener("click", () => roleEditor.open());

  // 工具管理面板：列出所有工具 + 切换启用状态
  // 工具管理页面：全功能管理（搜索 / 过滤 / 批量操作 / 自动刷新）
  const toolsPage = mountToolsPanel({
    container: {
      panelEl: $("tools-panel"),
      openBtn: $("tools-btn") as HTMLButtonElement,
      closeBtn: $("tools-close") as HTMLButtonElement,
      refreshBtn: $("tools-refresh") as HTMLButtonElement,
      bodyEl: $("tools-body"),
      statusEl: $("tools-status"),
      filterEl: $("tools-filter") as HTMLInputElement,
    },
  });
  // 模型管理面板：下拉菜单 + 表单编辑器
  const modelsPanel = mountModelsPanel({
    container: {
      panelEl: $("models-panel"),
      openBtn: $("models-btn") as HTMLButtonElement,
      closeBtn: $("models-close") as HTMLButtonElement,
      refreshBtn: $("models-refresh") as HTMLButtonElement,
      newBtn: $("models-new") as HTMLButtonElement,
      bodyEl: $("models-body"),
      statusEl: $("models-status"),
      pathsEl: $("models-paths"),
      selectEl: $("model-select") as HTMLSelectElement,
      onTestClick: (opts) => testDialog.open(opts),
    },
  });

  // 模型链浏览 → 联动模型管理面板
  // 点击「浏览模型」按钮 → 打开面板
  $("role-editor-chain-browse").addEventListener("click", () => {
    modelsPanel.open();
  });
  // 点击每行模型旁的 🔍 按钮 → 打开面板并选中该模型
  $("role-editor-chain-browse").addEventListener("select-model", ((e: CustomEvent) => {
    modelsPanel.selectModel(e.detail.modelId);
  }) as EventListener);
  // 点击工具旁的 🔍 按钮 → 打开工具管理页面并定位该工具
  $("role-editor-tools").addEventListener("select-tool", ((e: CustomEvent) => {
    toolsPage.selectTool(e.detail.toolId);
  }) as EventListener);
  // 测试弹层（singleton，由 models 面板的「测试」按钮触发）。
  const testDialog = mountTestDialog({
    container: {
      overlayEl: $("test-modal"),
      closeBtn: $("test-close-btn") as HTMLButtonElement,
      modelSelect: $("test-model-select") as HTMLSelectElement,
      capabilitiesBtn: $("test-capabilities-btn") as HTMLButtonElement,
      capabilityBadgesEl: $("test-capability-badges"),
      tabBtns: document.querySelectorAll<HTMLButtonElement>(".test-tab"),
      tabPanes: document.querySelectorAll<HTMLElement>(".test-pane"),
      promptInput: $("test-prompt") as HTMLTextAreaElement,
      httpPrompt: $("test-prompt-http") as HTMLTextAreaElement,
      imagePrompt: $("test-prompt-image") as HTMLTextAreaElement,
      imageFileInput: $("test-image-input") as HTMLInputElement,
      imagePreviewEl: $("test-image-preview"),
      imageClearBtn: $("test-image-clear") as HTMLButtonElement,
      runConnectivityBtn: $("test-run-connectivity") as HTMLButtonElement,
      runAiclientBtn: $("test-run-aiclient") as HTMLButtonElement,
      runHttpBtn: $("test-run-http") as HTMLButtonElement,
      runImageBtn: $("test-run-image") as HTMLButtonElement,
      resultStatusEl: $("test-result-status"),
      resultLatencyEl: $("test-result-latency"),
      resultBodyEl: $("test-result-body"),
      resultAvailableModelsEl: $("test-result-available"),
    },
    getModels: modelsPanel.getModels,
  });

  // 挂载日志面板：方便排查页面无响应等问题
  mountLogPanel({
    container: {
      panelEl: $("log-panel"),
      openBtn: $("log-btn") as HTMLButtonElement,
      closeBtn: $("log-close") as HTMLButtonElement,
      refreshBtn: $("log-refresh") as HTMLButtonElement,
      logListEl: $("log-file-list"),
      logContentEl: $("log-content"),
      statusEl: $("log-status"),
    },
  });

  // 任务看板面板：任务状态机可视化管理（/api/tasks）。
  // 「查看对话」复用下方的 activateSession 切到执行该任务的 session；
  // 即使该 session 不在当前会话列表（server 重启后恢复的）也照常尝试切换。
  const taskBoard = mountTaskBoard({
    container: {
      panelEl: $("task-board-panel"),
      openBtn: $("task-board-btn") as HTMLButtonElement,
      closeBtn: $("task-board-close") as HTMLButtonElement,
      newBtn: $("task-board-new") as HTMLButtonElement,
      dispatchAllBtn: $("task-board-dispatch-all") as HTMLButtonElement,
      manageTypesBtn: $("task-board-manage-types") as HTMLButtonElement,
      statRunningEl: $("tb-stat-running"),
      statScheduledEl: $("tb-stat-scheduled"),
      statReviewEl: $("tb-stat-review"),
      statusEl: $("task-board-status"),
      boardEl: $("tb-board"),
    },
    onSessionsChanged: () => {
      const cur = getCurrentSessionId();
      if (cur) refreshSessionSelect(sessionSelect, cur).catch(() => undefined);
    },
    onOpenSession: (sessionId) => {
      taskBoard.close();
      activateSession(sessionId).catch((e) => {
        chat.setFooter(`switch session failed: ${String(e)}`);
      });
    },
  });

  // Workflow 管理面板：下拉菜单 + 表单编辑器 + 试运行弹层
  mountWorkflowsPanel({
    container: {
      panelEl: $("workflows-panel"),
      openBtn: $("workflows-btn") as HTMLButtonElement,
      closeBtn: $("workflows-close-btn") as HTMLButtonElement,
      refreshBtn: $("workflows-refresh-btn") as HTMLButtonElement,
      newBtn: $("workflows-new-btn") as HTMLButtonElement,
      bodyEl: $("workflows-body"),
      statusEl: $("workflows-status"),
      pathsEl: $("workflows-paths"),
      selectEl: $("workflows-select") as HTMLSelectElement,
      runOverlayEl: $("workflow-run-modal"),
      runCloseBtn: $("workflow-run-close") as HTMLButtonElement,
      runTopicInput: $("workflow-run-topic") as HTMLTextAreaElement,
      runVarsInput: $("workflow-run-vars") as HTMLTextAreaElement,
      runStartBtn: $("workflow-run-start") as HTMLButtonElement,
      runStopBtn: $("workflow-run-stop") as HTMLButtonElement,
      runStatusEl: $("workflow-run-status"),
      runTranscriptEl: $("workflow-run-transcript"),
      // TOML 源文件编辑
      tabBarEl: $("workflows-tab-bar"),
      tabBtns: document.querySelector("#workflows-tab-bar")!.querySelectorAll<HTMLButtonElement>(".role-editor-tab"),
      tomlPane: $("workflows-toml-pane"),
      tomlEditor: $("workflows-toml-editor") as HTMLTextAreaElement,
      tomlSaveBtn: $("workflows-toml-save") as HTMLButtonElement,
      tomlReloadBtn: $("workflows-toml-reload") as HTMLButtonElement,
      tomlStatusEl: $("workflows-toml-status") as HTMLElement,
    },
  });

  await trace.refresh();

  const sessionSelect = $("session-select") as HTMLSelectElement;
  const newSessionBtn = $("session-new-btn") as HTMLButtonElement;
  const renameSessionBtn = $("session-rename-btn") as HTMLButtonElement;
  const delSessionBtn = $("session-del-btn") as HTMLButtonElement;

  // ── Stream 模式开关 ──
  // 运行时切换 stream/non-stream：按钮点击 → setStreamMode API →
  // SessionHandle.stream_mode → AgentRunner，对当前 session 立即生效。
  const streamToggleBtn = $("stream-toggle") as HTMLButtonElement;
  let streamOn = false;
  streamToggleBtn.classList.add("off");
  streamToggleBtn.addEventListener("click", async () => {
    streamOn = !streamOn;
    streamToggleBtn.classList.toggle("off", !streamOn);
    streamToggleBtn.classList.toggle("on", streamOn);
    try {
      await setStreamMode(streamOn);
    } catch {
      // 切换失败时回滚按钮态，避免 UI 与后端不一致
      streamOn = !streamOn;
      streamToggleBtn.classList.toggle("off", !streamOn);
      streamToggleBtn.classList.toggle("on", streamOn);
    }
  });

  // ── live 事件的汇聚点 ──
  // 正常直接进 chat；处于「历史对齐窗口」（正在拉 /api/session/history）
  // 时先缓冲，对齐完成后去重补放。见 replayHistoryAligned。
  let liveBuffer: ChatEvent[] | null = null;
  function onLiveEvent(ev: ChatEvent): void {
    if (liveBuffer) liveBuffer.push(ev);
    else chat.handleEvent(ev);
  }

  function openSse(): void {
    sseDisconnector();
    const { disconnect, reconnect } = subscribeEvents(
      (ev) => onLiveEvent(ev),
      (status) => chat.setStatus(status),
      () => { void resyncHistory(); },
    );
    sseDisconnector = disconnect;
    sseConnector = reconnect;
  }

  /** 拉服务端权威历史 → 清屏 → 回放 → 把对齐窗口里缓冲的 live 事件
   *  去重补放。
   *
   *  为什么要缓冲（实测实录）：拉历史是异步的，这段时间里
   *  到达的 live 事件如果直接渲染，会被紧随其后的 `chat.clear()` 抹掉，
   *  而它们并不在刚拿到的快照里 —— 等于永久丢失。缓冲 + 按 key 去重
   *  （history_merge.pendingAfterHistory）既不丢也不重。
   *
   *  @returns 回放的历史条数；`null` 表示拉历史失败（不清屏，保留现状）。 */
  async function replayHistoryAligned(id: string): Promise<number | null> {
    const buffered: ChatEvent[] = [];
    liveBuffer = buffered;
    let history: ChatEvent[];
    try {
      history = await getSessionHistory(id);
    } catch (e) {
      // 静默 catch 会让聊天区无声空白（此前就是 `.catch(() => [])`）。
      // 保留已渲染内容 + 明确报错，并把缓冲事件照常放出来。
      liveBuffer = null;
      for (const ev of buffered) chat.handleEvent(ev);
      console.error("[main] load history failed", e);
      chat.setFooter(`⚠️ 历史加载失败（实时事件仍在接收）：${String(e)}`);
      return null;
    }
    chat.clear();
    const sessionInfo = await getSession().catch(() => null);
    chat.replayEvents(history, { workflowActive: sessionInfo?.workflow_active === true });
    const pending = pendingAfterHistory(history, buffered);
    liveBuffer = null;
    for (const ev of pending) chat.handleEvent(ev);
    return history.length;
  }

  /** SSE 断流/广播滞后后的补齐：拉服务端权威历史整体重放（等价于
   * 刷新页面的恢复路径）。先清再播，不会重复渲染。并发触发去重。 */
  let resyncing = false;
  async function resyncHistory(): Promise<void> {
    if (resyncing) return;
    resyncing = true;
    try {
      const id = getCurrentSessionId();
      if (!id) return;
      const replayed = await replayHistoryAligned(id);
      if (replayed === null) return;
      await replayPendingPrompts(id);
    } finally {
      resyncing = false;
    }
  }

  /** 历史重放之后把「仍未被用户处理的弹框」补回来。
   *
   * history 重放不足以恢复弹框：
   * - `clear()` 会把弹框卡片连未提交状态一起抹掉，重放出来的是存档态；
   * - broadcast lag 掉的那几条压根没进 archiver 的 event_log，history
   *   里就没有；
   * - 长会话里被 MAX_LOG 挤出去的早期弹框同理。
   * SSE 只在**新建连接**时补发挂起弹框，而 lag 补齐时连接还活着 ——
   * 所以每次重放后都要显式拉一次 pending-prompts。这些是 live 事件
   * （非 replay），会替换掉存档卡片、恢复可交互。 */
  async function replayPendingPrompts(id: string): Promise<void> {
    const pending = await getPendingPrompts(id).catch(() => null);
    if (!pending) return;
    for (const ev of pending) chat.handleEvent(ev);
  }
  // activateSession in-flight 缓存：双击 sessionSelect / 挂载时与用户
  // 切换并发 → 各自再起 clear+replay 会「闪一下空屏」+ 清屏交错导致
  // 看到不完整状态。同 id 复用同一 promise；不同 id 排队串行——上一次
  // 跑完才进下一次（避免两个 clear 互相抹）。
  //
  // 注：必须先声明 `let _activating / _activatingId`，再首次调用
  // `activateSession(...)`——`function activateSession` 被 hoisted，
  // 首次调用时它体里读 `_activatingId`，如果两个 let 还没执行到声明
  // 行就处于 TDZ，会抛 `Cannot access '...' before initialization`。
  let _activating: Promise<void> = Promise.resolve();
  let _activatingId: string | null = null;
  // 首次激活 = 完整走一遍 activateSession：拉历史回放（live 与落盘
  // 恢复的 session 都覆盖）+ 订阅 SSE + 刷新会话列表。没有这一步，
  // 启动后聊天区永远空白（此前只靠切 session 才回放）。
  await activateSession(currentId);
  function activateSession(id: string, opts?: { created?: boolean }): Promise<void> {
    // 同 tab 当前已经激活到目标 id → 直接返回（双击同一下拉项）。
    if (_activatingId === id) return _activating;
    // 排队：等上一次跑完再跑。
    const next = _activating.then(async () => {
      _activatingId = id;
      await activateSessionImpl(id, opts);
      _activatingId = null;
    });
    _activating = next.catch(() => undefined);
    return next;
  }
  async function activateSessionImpl(
    id: string,
    opts?: { created?: boolean },
  ): Promise<void> {
    sseDisconnector();
    switchSession(id);
    persistSessionId(id);
    // 切 session 立即清屏：旧 session 的内容不能与新 session 的 live
    // 事件混排。（拉历史成功后 replayHistoryAligned 还会再清一次，
    // 幂等。）
    chat.clear();
    openSse();
    const replayed = await replayHistoryAligned(id);
    const info = await getSession();
    chat.refreshRoles(info.available_roles, info.role);
    chat.setRoleSelected(info.role);
    // 挂起弹框补齐：openSse 建连时服务端会补发一遍，这里再显式拉一次
    // 兜底（建连是异步的、且 Tauri 等别的 transport 未必有 replay 前缀）。
    // 重复的按 choice_id/plan_id 收敛，不会渲染两张卡。
    await replayPendingPrompts(id);
    await refreshSessionSelect(sessionSelect, id);
    if (opts?.created) {
      chat.setFooter(`new session ${id} · ${info.role}`);
    } else if (replayed !== null) {
      const restored = replayed > 0 ? ` · restored ${replayed} events` : "";
      chat.setFooter(`switched · ${info.role} · ${id}${restored}`);
    }
  }

  sessionSelect.addEventListener("change", async () => {
    const id = sessionSelect.value;
    if (!id || id === getCurrentSessionId()) return;
    try {
      await activateSession(id);
    } catch (e) {
      chat.setFooter(`switch session failed: ${String(e)}`);
    }
  });

  newSessionBtn.addEventListener("click", async () => {
    try {
      const id = await createSession();
      await activateSession(id, { created: true });
    } catch (e) { chat.setFooter(`new session failed: ${String(e)}`); }
  });

  renameSessionBtn.addEventListener("click", async () => {
    const id = getCurrentSessionId();
    if (!id) return;
    const currentLabel =
      sessionSelect.selectedOptions[0]?.textContent?.trim() ?? "";
    const name = prompt("重命名 session（留空恢复默认预览）:", currentLabel);
    if (name === null) return;
    try {
      await renameSession(id, name.trim());
      await refreshSessionSelect(sessionSelect, id);
    } catch (e) { chat.setFooter(`rename failed: ${String(e)}`); }
  });

  delSessionBtn.addEventListener("click", async () => {
    const id = getCurrentSessionId();
    if (!id) return;
    const label = sessionSelect.selectedOptions[0]?.textContent?.trim() ?? id;
    if (!confirm(`删除 session「${label}」？历史将一并清除。`)) return;
    try {
      await deleteSession(id);
      // Activate whatever remains; create a fresh session if none.
      const rest = await listSessions().catch(() => []);
      const nextId = rest[0]?.session_id ?? (await createSession());
      await activateSession(nextId, { created: rest.length === 0 });
    } catch (e) { chat.setFooter(`delete failed: ${String(e)}`); }
  });

  chat.setFooter(`ready · role=${session.role} · session=${currentId}`);
  // Mount complete — expose the UI api to the host (editor) page, both
  // same-origin (`__LATTE_UI__`) and cross-origin (postMessage channel).
  const uiApi: LatteUiApi = {
    focus: () => chat.focus(),
    insertContext: (ref) => chat.insertContext(ref),
  };
  setUiApi(uiApi);
  installUiCallListener(uiApi);
  console.log(`[ui] mounted; self-loop panel`, selfLoop.isOpen() ? "open" : "closed");
}

function truncateText(s: string, max: number): string {
  return s.length <= max ? s : s.slice(0, max) + "…";
}

/** Render one TraceEvent (externally-tagged JSON: `{"Variant": {...}}`)
 * into a readable subsession-panel entry — tool calls show name/args/
 * result instead of a raw JSON dump. */
function renderSubsessionEvent(ev: Record<string, unknown>): HTMLElement {
  const d = document.createElement("div");
  const keys = Object.keys(ev);
  const variant = keys.length === 1 ? keys[0] : "?";
  const payload = (variant !== "?" ? ev[variant] : ev) as Record<string, unknown>;
  const meta = (payload?.meta ?? undefined) as Record<string, unknown> | undefined;

  d.className = `sub-event sub-${variant}`;
  const head = document.createElement("div");
  head.className = "ev-meta";
  head.textContent =
    variant +
    (meta?.role ? ` · ${meta.role}` : "") +
    (meta?.ts ? ` · ${meta.ts}` : "");
  d.appendChild(head);

  const body = document.createElement("div");
  body.className = "ev-data";
  switch (variant) {
    case "ToolExec": {
      const name = String(payload.name ?? "?");
      const argsJson = String(payload.args_json ?? "");
      const args = truncateText(argsJson, 200);
      const status = payload.status as Record<string, unknown> | undefined;
      let statusText = "";
      let resultText = "";
      if (status) {
        if ("Ok" in status) { resultText = String(status.Ok); statusText = `✅ ${truncateText(resultText, 400)}`; }
        else if ("Err" in status) { resultText = String(status.Err); statusText = `❌ ${truncateText(resultText, 400)}`; }
      }
      const latency = payload.latency_ms ? ` · ${payload.latency_ms}ms` : "";
      body.textContent = `🔧 ${name}(${args})${latency}${statusText ? "\n" + statusText : ""}`;
      // Linkify: subagent 读代码的路径渲染为可点击 chip（§5.2）。
      const chips = makeRefChips(extractCodeRefs(name, argsJson, resultText));
      if (chips) body.appendChild(chips);
      break;
    }
    case "ParseToolCalls": {
      const parsed = payload.parsed as Array<Record<string, unknown>> | undefined;
      body.textContent =
        parsed && parsed.length > 0
          ? parsed.map((c) => `→ ${c.name}(${truncateText(String(c.args), 150)})`).join("\n")
          : "(no tool calls parsed)";
      if (parsed && parsed.length > 0) {
        const refs = parsed.flatMap((c) =>
          extractCodeRefs(String(c.name ?? ""), String(c.args ?? "")));
        const chips = makeRefChips(refs);
        if (chips) body.appendChild(chips);
      }
      break;
    }
    case "PromptBuilt":
      body.textContent = `user: ${truncateText(String(payload.user_input ?? ""), 300)}`;
      break;
    case "ModelCall": {
      const attempt = payload.attempt_latency_ms;
      const elapsed = typeof attempt === "number"
        ? `本次请求 ${attempt}ms · 总计 ${payload.latency_ms ?? "?"}ms`
        : `总计 ${payload.latency_ms ?? "?"}ms`;
      body.textContent = `model=${payload.model_id ?? "?"} · ${elapsed} · ${payload.finish_reason ?? ""}`;
      break;
    }
    case "ModelRawOut":
      body.textContent = truncateText(String(payload.raw_content ?? ""), 400);
      break;
    case "TurnEnd": {
      const missing = Number(payload.missing_calls ?? 0);
      const counts = missing > 0 && !payload.total_input && !payload.total_output
        ? "用量未知"
        : `tokens in=${payload.total_input ?? "?"} out=${payload.total_output ?? "?"}`;
      const note = missing > 0 ? ` · ${missing} 次调用用量不完整` : "";
      body.textContent = `${counts}${note} · ${payload.elapsed_ms ?? "?"}ms`;
      break;
    }
    case "SessionStart":
      body.textContent = `tier=${payload.tier ?? "?"}`;
      break;
    default:
      body.textContent = safeJSON(payload ?? ev);
  }
  d.appendChild(body);
  return d;
}

function renderChatHistoryEvent(ev: Record<string, unknown>): HTMLElement {
  const d = document.createElement("div");
  d.className = "sub-event chat-history-event";
  const type = String(ev.type ?? "event");
  const head = document.createElement("div");
  head.className = "ev-meta";
  head.textContent = type;
  d.appendChild(head);
  const body = document.createElement("div");
  body.className = "ev-data";
  switch (type) {
    case "RoleTurn":
    case "WorkflowTurn":
      body.textContent = `${String(ev.role_id ?? "")}：${String(ev.content ?? "")}`;
      break;
    case "Status":
      body.textContent = String(ev.message ?? "");
      break;
    case "DelegateStarted":
      body.textContent = `${String(ev.from_role ?? "manager")} → ${String(ev.to_role ?? "")}: ${String(ev.task ?? "")}`;
      break;
    case "DelegateFinished":
      body.textContent = `${String(ev.to_role ?? "")} 返回（${String(ev.status ?? "")}）：${String(ev.summary ?? "")}`;
      break;
    case "ToolUse":
      body.textContent = `🔧 ${String(ev.tool_name ?? "")} ${String(ev.args ?? "")}`;
      break;
    case "ToolResult":
      body.textContent = `✅ ${String(ev.tool_name ?? "")} → ${String(ev.result ?? "")}`;
      break;
    default:
      body.textContent = safeJSON(ev);
  }
  d.appendChild(body);
  return d;
}

function safeJSON(obj: Record<string, unknown>): string {
  try {
    const seen = new Set<unknown>();
    const txt = JSON.stringify(obj, (_k, v) => {
      if (typeof v === "object" && v !== null) { if (seen.has(v)) return; seen.add(v); }
      return v;
    }, 2);
    if (!txt) return String(obj);
    return txt.length > 5000 ? txt.slice(0, 5000) + "…" : txt;
  } catch { return String(obj); }
}

function showFatal(msg: string): void {
  const el = document.createElement("div");
  el.style.cssText = "position:fixed;inset:0;display:flex;align-items:center;justify-content:center;background:#eaeef3;color:#dc2626;font-family:system-ui,-apple-system,Segoe UI,Roboto,Helvetica Neue,sans-serif;padding:2rem;text-align:center;";
  el.innerHTML = `<pre style="white-space:pre-wrap;background:#ffffff;padding:2rem;border-radius:20px;box-shadow:0 12px 40px rgba(0,0,0,0.12);color:#0f172a;">${msg}</pre>`;
  document.body.appendChild(el);
}

main().catch((e) => { console.error("[fatal]", e); showFatal(String(e)); });
