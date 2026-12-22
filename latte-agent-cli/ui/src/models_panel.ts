// 模型管理面板：下拉菜单选中一个 model → 表单展示所有字段（含 api_key）
// → 点保存写回项目目录 `<cwd>/.latte/models.d/<provider>__<id>.toml`。
//
// 历史：早期版本是 `<table>` 列出所有 model，但 model 字段很多（11 个 +
// 4 个可空数字），单行 table 信息密度太低、key 显示省略号、编辑要走
// "edit" 弹窗 → UX 不友好。改成 dropdown + form 一对一编辑。
//
// 数据契约：见 `api.ts` 的 `ModelsListResponse` / `ModelWithSource`。
// `file_path` 字段是后端独立扫盘拿到的真实绝对路径，UI 直接展示给用户。
import { listModels, updateModel, deleteModel, getModelToml, putModelToml, getAdvisor, putAdvisor, getCompaction, putCompaction } from "./api";
import type { AdvisorState, CompactionSection, CompactionState, ModelDef, ModelWithSource } from "./api";
interface UIBinding {
  panelEl: HTMLElement;
  openBtn: HTMLButtonElement;
  closeBtn: HTMLButtonElement;
  refreshBtn: HTMLButtonElement;
  newBtn: HTMLButtonElement;
  bodyEl: HTMLElement;
  statusEl: HTMLElement;
  pathsEl: HTMLElement;
  /** model 选择下拉框（脚本挂载时由调用者提供，避免硬编码 ID）。 */
  selectEl: HTMLSelectElement;
  /**
   * 「测试」按钮的回调：传当前表单的 def（可能是新建未保存的）与
   * 对应 key（已存在的 model 才有，null 表示新建）。main.ts 注入一个
   * 直接打开测试弹层的闭包。
   */
  onTestClick: (opts: { def: ModelDef; key: string | null }) => void;
}
export interface ModelsPanelController {
  getModels(): ModelWithSource[];
  isOpen(): boolean;
  open(): void;
  /** 打开面板并选中指定 model。接受 `provider/name` 全键或裸 name
   * （角色 model_chain 里的写法，按 name 匹配）。 */
  selectModel(key: string): void;
}

/** 字段渲染顺序：表单 label 列表，按"基本 → 网络 → 计费 → 行为"分组。 */
type FieldKind = "text" | "longtext" | "number" | "checkbox" | "select";

interface FieldSpec {
  key: keyof ModelDef;
  label: string;
  kind: FieldKind;
  placeholder?: string;
  options?: readonly string[];
}

const FIELDS: ReadonlyArray<FieldSpec> = [
  // 基本
  { key: "name", label: "id", kind: "text", placeholder: "deepseek-v4-pro" },
  { key: "provider", label: "provider", kind: "text", placeholder: "deepseek" },
  { key: "api", label: "api 协议", kind: "select", options: ["openai", "anthropic", "google"] },
  // 网络
  { key: "base_url", label: "base_url", kind: "longtext", placeholder: "https://api.deepseek.com" },
  { key: "api_key", label: "api_key（支持 ${ENV} 引用环境变量）", kind: "longtext", placeholder: "${DEEPSEEK_API_KEY}" },
  // 容量
  { key: "context_window", label: "context_window（tokens）", kind: "number" },
  { key: "max_tokens", label: "max_tokens（tokens）", kind: "number" },
  { key: "timeout_secs", label: "默认超时（秒）", kind: "number" },
  { key: "response_headers_timeout_secs", label: "等待响应头后切换或安全重试（秒）", kind: "number", placeholder: "留空继承默认值" },
  { key: "first_event_timeout_secs", label: "等待首个有效事件（秒）", kind: "number", placeholder: "留空继承默认值" },
  { key: "idle_timeout_secs", label: "流式输出空闲（秒）", kind: "number", placeholder: "留空继承默认值" },
  // 能力开关
  { key: "supports_thinking", label: "supports_thinking", kind: "checkbox" },
  { key: "supports_vision", label: "supports_vision", kind: "checkbox" },
  { key: "supports_image_generation", label: "supports_image_generation", kind: "checkbox" },
  // 计费
  { key: "cost_per_million_input", label: "cost / 1M input (USD)", kind: "number" },
  { key: "cost_per_million_output", label: "cost / 1M output (USD)", kind: "number" },
  { key: "tier", label: "tier", kind: "select", options: ["premium", "standard", "budget"] },
];

/** `<select>` 的 `valueAsNumber` / `checked` / `value` 三种访问方式
 * 收敛到一个函数，避免散落在渲染 + 收集两处分别断言。
 */
type FormInput = HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement;

function readInput(inp: FormInput, kind: FieldKind): string | number | boolean {
  if (kind === "checkbox") {
    return (inp as HTMLInputElement).checked;
  }
  const raw = inp.value.trim();
  if (kind === "number") {
    if (raw === "") return "";
    const n = Number(raw);
    return Number.isFinite(n) ? n : "";
  }
  return raw;
}

export function mountModelsPanel(opts: { container: UIBinding }): ModelsPanelController {
  const { container } = opts;
  let items: ModelWithSource[] = [];
  let currentKey: string | null = null;
  /** 当前选中条目在 `items[]` 里的索引。同一 key 可能有多条磁盘记录
   * （项目层 + 全局层各一个文件），`currentKey` 只能定位到 key，
   * 区分同名多条必须靠条目身份（key + source + file_path）。 */
  let currentEntryIdx = -1;
  let isLoading = false;
  let isSaving = false;

  // TOML 源文件编辑元素
  const tabBarEl = document.getElementById("models-tab-bar")!;
  const tabBtns = tabBarEl?.querySelectorAll<HTMLButtonElement>(".role-editor-tab") ?? [];
  const tomlPane = document.getElementById("models-toml-pane")!;
  const tomlEditor = document.getElementById("models-toml-editor") as HTMLTextAreaElement | null;
  const tomlSaveBtn = document.getElementById("models-toml-save") as HTMLButtonElement | null;
  const tomlReloadBtn = document.getElementById("models-toml-reload") as HTMLButtonElement | null;
  const tomlStatusEl = document.getElementById("models-toml-status") as HTMLElement | null;

  // ── advisor 全局开关（面板顶部的独立设置行） ──
  const advisorCheckbox = document.getElementById("advisor-enabled") as HTMLInputElement | null;
  const advisorStatusEl = document.getElementById("advisor-setting-status") as HTMLElement | null;

  function renderAdvisorState(s: AdvisorState): void {
    if (advisorCheckbox) advisorCheckbox.checked = s.enabled;
    if (advisorStatusEl) {
      advisorStatusEl.textContent =
        s.project_override !== null
          ? `⚠️ 本项目配置覆盖全局：advisor=${s.project_override ? "开" : "关"}（全局设置暂不生效）`
          : s.enabled
            ? "已开启（新 session 生效）"
            : "已关闭（新 session 生效）";
    }
  }

  async function refreshAdvisor(): Promise<void> {
    if (!advisorCheckbox) return;
    try {
      renderAdvisorState(await getAdvisor());
    } catch (err) {
      if (advisorStatusEl) advisorStatusEl.textContent = `读取失败：${err}`;
    }
  }

  advisorCheckbox?.addEventListener("change", async () => {
    if (!advisorCheckbox) return;
    const want = advisorCheckbox.checked;
    advisorCheckbox.disabled = true;
    try {
      renderAdvisorState(await putAdvisor(want));
    } catch (err) {
      advisorCheckbox.checked = !want;
      if (advisorStatusEl) advisorStatusEl.textContent = `保存失败：${err}`;
    } finally {
      advisorCheckbox.disabled = false;
    }
  });

  // ── 自动上下文压缩设置 ──
  //
  // 输入框显示的是**生效值**（后端算完 env > project > global > 默认）。
  // 被环境变量接管的字段标灰并提示——env 优先级最高，在面板上改了不会
  // 生效，不说清楚用户会以为面板坏了。
  const cpEnabled = document.getElementById("compaction-enabled") as HTMLInputElement | null;
  const cpThreshold = document.getElementById("compaction-threshold") as HTMLInputElement | null;
  const cpKeepTurns = document.getElementById("compaction-keep-turns") as HTMLInputElement | null;
  const cpSummaryMax = document.getElementById("compaction-summary-max") as HTMLInputElement | null;
  const cpMaxPasses = document.getElementById("compaction-max-passes") as HTMLInputElement | null;
  const cpSections = document.getElementById("compaction-sections") as HTMLInputElement | null;
  const cpStatus = document.getElementById("compaction-status") as HTMLElement | null;
  const cpBadge = document.getElementById("compaction-effective-badge") as HTMLElement | null;
  const cpPaths = document.getElementById("compaction-paths") as HTMLElement | null;
  const cpSaveProject = document.getElementById("compaction-save-project") as HTMLButtonElement | null;
  const cpSaveGlobal = document.getElementById("compaction-save-global") as HTMLButtonElement | null;

  /** env 接管的字段：标灰 + 加 title，避免"改了不生效"的困惑。 */
  function markEnvOverride(el: HTMLInputElement | null, field: string, overrides: string[]): void {
    if (!el) return;
    const taken = overrides.includes(field);
    el.disabled = taken;
    el.title = taken
      ? `该字段被环境变量接管（优先级最高），在此修改不会生效`
      : "";
  }

  function renderCompaction(s: CompactionState): void {
    const e = s.effective;
    if (cpEnabled) cpEnabled.checked = e.enabled;
    if (cpThreshold) cpThreshold.value = String(e.threshold_ratio);
    if (cpKeepTurns) cpKeepTurns.value = String(e.keep_recent_turns);
    if (cpSummaryMax) cpSummaryMax.value = String(e.summary_max_tokens);
    if (cpMaxPasses) cpMaxPasses.value = String(e.max_passes);
    if (cpSections) cpSections.value = e.sections.join("|");

    markEnvOverride(cpEnabled, "enabled", s.env_overrides);
    markEnvOverride(cpThreshold, "threshold_ratio", s.env_overrides);
    markEnvOverride(cpKeepTurns, "keep_recent_turns", s.env_overrides);
    markEnvOverride(cpSummaryMax, "summary_max_tokens", s.env_overrides);
    markEnvOverride(cpMaxPasses, "max_passes", s.env_overrides);
    markEnvOverride(cpSections, "sections", s.env_overrides);

    if (cpBadge) {
      cpBadge.textContent = e.enabled
        ? `（阈值 ${Math.round(e.threshold_ratio * 100)}% · 保留 ${e.keep_recent_turns} 轮）`
        : "（已关闭）";
    }
    if (cpPaths) {
      const envNote = s.env_overrides.length
        ? `　环境变量接管：${s.env_overrides.join(", ")}`
        : "";
      cpPaths.textContent = `项目：${s.project_file}　全局：${s.global_file}${envNote}`;
    }
  }

  async function refreshCompaction(): Promise<void> {
    if (!cpThreshold) return;
    try {
      renderCompaction(await getCompaction());
    } catch (err) {
      if (cpStatus) cpStatus.textContent = `读取失败：${err}`;
    }
  }

  /** 从输入框收集 patch：空值 = 不配置（交给下层/默认）。 */
  function collectCompactionPatch(): CompactionSection {
    const num = (el: HTMLInputElement | null): number | undefined => {
      const v = el?.value?.trim();
      if (!v) return undefined;
      const n = Number(v);
      return Number.isFinite(n) ? n : undefined;
    };
    const secs = cpSections?.value
      ?.split("|")
      .map((s) => s.trim())
      .filter((s) => s.length > 0);
    return {
      enabled: cpEnabled ? cpEnabled.checked : undefined,
      threshold_ratio: num(cpThreshold),
      keep_recent_turns: num(cpKeepTurns),
      summary_max_tokens: num(cpSummaryMax),
      max_passes: num(cpMaxPasses),
      sections: secs && secs.length ? secs : undefined,
    };
  }

  async function saveCompaction(target: "project" | "global"): Promise<void> {
    const btns = [cpSaveProject, cpSaveGlobal];
    btns.forEach((b) => b && (b.disabled = true));
    if (cpStatus) cpStatus.textContent = "保存中…";
    try {
      renderCompaction(await putCompaction(collectCompactionPatch(), target));
      if (cpStatus) {
        cpStatus.textContent = `已保存到${target === "global" ? "全局" : "项目"}，已加载会话下一轮生效`;
      }
    } catch (err) {
      if (cpStatus) cpStatus.textContent = `保存失败：${err}`;
    } finally {
      btns.forEach((b) => b && (b.disabled = false));
    }
  }

  cpSaveProject?.addEventListener("click", () => void saveCompaction("project"));
  cpSaveGlobal?.addEventListener("click", () => void saveCompaction("global"));

  // mount 时就拉一次：面板未展开也让输入框有值，避免"打开瞬间空白"，
  // 也让 e2e 不必依赖面板开关时序。
  void refreshCompaction();


  /** 按条目身份（key + source + file_path）在 `items[]` 里定位索引。 */
  function itemIndex(m: ModelWithSource | null): number {    if (!m) return -1;
    return items.findIndex(
      x => x.key === m.key && x.source === m.source && x.file_path === m.file_path,
    );
  }

  /** 选中一条记录：更新 currentKey + 条目索引 + 下拉框位置。 */
  function selectEntry(m: ModelWithSource | null): void {
    const idx = m ? itemIndex(m) : -1;
    if (idx >= 0) {
      currentEntryIdx = idx;
      currentKey = items[idx].key;
      container.selectEl.selectedIndex = idx + 1; // +1 跳过 placeholder
    } else {
      currentEntryIdx = -1;
      currentKey = null;
      container.selectEl.selectedIndex = 0;
    }
  }

  container.openBtn.addEventListener("click", () => {
    container.panelEl.classList.remove("hidden");
    showTab("form");
    void refresh();
    void refreshAdvisor();
    void refreshCompaction();
  });
  container.closeBtn.addEventListener("click", () => container.panelEl.classList.add("hidden"));
  container.refreshBtn.addEventListener("click", () => {
    showTab("form");
    void refresh();
  });
  container.newBtn.addEventListener("click", () => {
    showTab("form");
    selectNewBlank();
  });

  container.selectEl.addEventListener("change", () => {
    // 下拉框 option 的 value 是 key（可能有重复 value），不能靠
    // `selectEl.value` 区分同名条目 —— 用 selectedIndex 反查 items。
    const idx = container.selectEl.selectedIndex - 1; // 0 是 placeholder
    if (idx >= 0 && idx < items.length) {
      currentEntryIdx = idx;
      currentKey = items[idx].key;
    } else {
      currentEntryIdx = -1;
      currentKey = null;
    }
    const activeTab = tabBarEl?.querySelector(".role-editor-tab.active")?.getAttribute("data-tab");
    renderForm();
    if (activeTab === "toml" && currentKey) {
      void loadToml(currentKey);
    }
  });

  function setStatus(msg: string, error = false): void {
    container.statusEl.textContent = msg;
    container.statusEl.classList.toggle("error", error);
  }

  function setTomlStatus(msg: string, error = false): void {
    if (tomlStatusEl) {
      tomlStatusEl.textContent = msg;
      tomlStatusEl.classList.toggle("error", error);
    }
  }

  function showTab(tab: "form" | "toml"): void {
    tabBtns.forEach((b) => b.classList.toggle("active", b.dataset.tab === tab));
    container.bodyEl.classList.toggle("hidden", tab !== "form");
    if (tomlPane) tomlPane.classList.toggle("hidden", tab !== "toml");
  }

  // ── tab 切换 ──
  Array.from(tabBtns).forEach((btn) => {
    btn.addEventListener("click", () => {
      const target = btn.dataset.tab;
      if (!target) return;
      showTab(target as "form" | "toml");
      if (target === "toml" && currentKey) {
        void loadToml(currentKey);
      }
    });
  });

  // ── TOML 编辑事件 ──
  tomlSaveBtn?.addEventListener("click", () => void saveToml());
  tomlReloadBtn?.addEventListener("click", () => {
    if (currentKey) void loadToml(currentKey);
  });

  /** 加载当前 model 的 TOML 源文件到编辑器。 */
  async function loadToml(key: string): Promise<void> {
    if (!tomlEditor || !tomlStatusEl) return;
    setTomlStatus("加载中…");
    tomlEditor.disabled = true;
    try {
      const raw = await getModelToml(key);
      tomlEditor.value = raw;
      tomlEditor.disabled = false;
      setTomlStatus(`已加载 ${key}`);
    } catch (e) {
      setTomlStatus(`加载失败: ${(e as Error).message}`, true);
    }
  }

  /** 保存 TOML 源文件。 */
  async function saveToml(): Promise<void> {
    if (isSaving || !currentKey || !tomlEditor) return;
    isSaving = true;
    setTomlStatus("保存中…");
    try {
      await putModelToml(currentKey, tomlEditor.value);
      setTomlStatus("✅ 已保存");
      await refresh();
    } catch (e) {
      setTomlStatus(`保存失败: ${(e as Error).message}`, true);
    } finally {
      isSaving = false;
    }
  }

  async function refresh(): Promise<void> {
    if (isLoading) return;
    isLoading = true;
    setStatus("加载中…");
    try {
      const resp = await listModels();
      items = resp.models;
      container.pathsEl.textContent =
        `项目: ${resp.project_models_dir} · 全局: ${resp.global_models_dir}`;
      // 保存当前选中条目的身份（key + source + file_path），刷新后
      // 按身份找回 —— 同名多条记录时 key 不够，必须精确到条目。
      const prev = currentEntryIdx >= 0 && currentEntryIdx < items.length
        ? items[currentEntryIdx]
        : null;
      const prevIdentity = prev
        ? { key: prev.key, source: prev.source, file_path: prev.file_path }
        : null;
      populateSelect();
      const next = prevIdentity
        ? items.find(
            m => m.key === prevIdentity.key
              && m.source === prevIdentity.source
              && m.file_path === prevIdentity.file_path,
          ) ?? null
        : null;
      if (next) {
        selectEntry(next);
      } else if (items.length > 0) {
        selectEntry(items[0]);
      } else {
        selectEntry(null);
      }
      setStatus(`已加载 ${items.length} 个 model`);
      renderForm();
    } catch (e) {
      setStatus(`加载失败: ${(e as Error).message}`, true);
    } finally {
      isLoading = false;
    }
  }

  function selectNewBlank(): void {
    currentEntryIdx = -1;
    currentKey = null;
    container.selectEl.selectedIndex = 0;
    renderForm();
  }


  function populateSelect(): void {
    container.selectEl.replaceChildren();
    const placeholder = document.createElement("option");
    placeholder.value = "";
    placeholder.textContent = items.length === 0
      ? "（暂无 model，点击 + 新建）"
      : "（选择一个 model，或点 + 新建）";
    container.selectEl.appendChild(placeholder);
    // 同一 key 可能对应多条磁盘记录（项目层 + 全局层各一个文件，
    // 见 `list_models` 的 entries 语义）。option value 仍是 key ——
    // 重复 value 的 option 浏览器仍可分别选中（`selectEl.value` 取
    // 第一个匹配，但表单用 `currentKey` 索引，不受影响）；文本里
    // 追加来源标签，用户能区分编辑的是哪一份。
    for (const m of items) {
      const opt = document.createElement("option");
      opt.value = m.key;
      const sameKey = items.filter(x => x.key === m.key);
      opt.textContent = sameKey.length > 1
        ? `${m.key}  [${m.source}]${m.file_path ? `  ${m.file_path}` : ""}`
        : `${m.key}${m.name !== m.key ? `  —  ${m.name}` : ""}`;
      const globalOff = sameKey.some(x => x.source === "global" && x.enabled === false);
      if (globalOff) opt.textContent = "⏸ 全局停用 · " + opt.textContent;
      else if (m.enabled === false) opt.textContent = "⏸ 项目停用 · " + opt.textContent;
      container.selectEl.appendChild(opt);
    }
  }

  function availability(entry: ModelWithSource): HTMLElement {
    const row = document.createElement("label");
    row.className = "models-availability";
    const toggle = document.createElement("input");
    toggle.type = "checkbox";
    toggle.checked = entry.enabled !== false;
    const global = entry.source === "global";
    const scope = global ? "全局" : "项目";
    toggle.setAttribute("aria-label", scope + "启用模型");
    const text = document.createElement("strong");
    const hint = document.createElement("span");
    hint.className = "hint";
    const paint = () => {
      text.textContent = scope + (toggle.checked ? "已启用" : "已停用");
      hint.textContent = global
        ? "切换即保存，所有项目从下一次请求生效。已发出的请求会继续。"
        : "切换即保存，仅影响本项目。全局停用优先。";
    };
    paint();
    toggle.addEventListener("change", async () => {
      const previous = entry.enabled !== false;
      if (isSaving) { toggle.checked = previous; return; }
      const requested = toggle.checked;
      isSaving = true;
      toggle.disabled = true;
      setStatus("正在保存模型开关…");
      try {
        const updated = await updateModel(entry.key, { enabled: requested }, global ? "global" : "project");
        if (updated.enabled !== requested) throw new Error("服务器未确认模型状态");
        entry.enabled = requested;
        const selected = items[currentEntryIdx];
        populateSelect();
        selectEntry(selected ?? null);
        setStatus(entry.key + " 已" + scope + (requested ? "启用" : "停用"));
      } catch (error) {
        toggle.checked = previous;
        setStatus("开关保存失败：" + String(error), true);
      } finally {
        paint();
        isSaving = false;
        toggle.disabled = false;
      }
    });
    row.append(toggle, text, hint);
    return row;
  }

  function renderForm(): { inputs: Map<keyof ModelDef, FormInput> } {
    container.bodyEl.replaceChildren();
    // 用条目索引定位当前选中的记录（同名多条时 key 不够用）。
    const current = currentEntryIdx >= 0 && currentEntryIdx < items.length
      ? items[currentEntryIdx]
      : null;

    if (current) {
      const meta = document.createElement("div");
      meta.className = "models-meta";
      const sourceBadge = document.createElement("span");
      sourceBadge.className = `models-source-${current.source}`;
      sourceBadge.textContent = current.source;
      meta.appendChild(document.createTextNode("文件位置: "));
      meta.appendChild(sourceBadge);
      meta.appendChild(document.createTextNode(" "));
      const pathCode = document.createElement("code");
      pathCode.className = "models-path-code";
      pathCode.textContent = current.file_path || "（仅内存，未落盘）";
      pathCode.title = current.file_path;
      meta.appendChild(pathCode);
      container.bodyEl.appendChild(meta);
      const global = items.find(m => m.key === current.key && m.source === "global");
      if (global) container.bodyEl.appendChild(availability(global));
      if (current.source === "project") container.bodyEl.appendChild(availability(current));
    }

    const form = document.createElement("form");
    form.className = "models-form";

    const inputs = new Map<keyof ModelDef, FormInput>();
    for (const f of FIELDS) {
      const wrap = document.createElement("label");
      wrap.className = `models-form-row models-form-${f.kind}`;
      const lab = document.createElement("span");
      lab.className = "models-form-label";
      lab.textContent = f.label;
      wrap.appendChild(lab);

      let input: FormInput;
      if (f.kind === "select") {
        const sel = document.createElement("select");
        for (const opt of f.options ?? []) {
          const o = document.createElement("option");
          o.value = opt;
          o.textContent = opt;
          sel.appendChild(o);
        }
        input = sel;
      } else if (f.kind === "checkbox") {
        const cb = document.createElement("input");
        cb.type = "checkbox";
        input = cb;
      } else if (f.kind === "number") {
        const num = document.createElement("input");
        num.type = "number";
        num.step = f.key.endsWith("timeout_secs") ? "1" : "any";
        if (f.key.endsWith("timeout_secs")) num.min = "0";
        if (f.placeholder) num.placeholder = f.placeholder;
        input = num;
      } else if (f.kind === "longtext") {
        const ta = document.createElement("textarea");
        ta.rows = 2;
        if (f.placeholder) ta.placeholder = f.placeholder;
        input = ta;
      } else {
        const t = document.createElement("input");
        t.type = "text";
        if (f.placeholder) t.placeholder = f.placeholder;
        input = t;
      }

      const v = current ? current[f.key] : undefined;
      input.value = "";
      if (f.kind === "checkbox") {
        (input as HTMLInputElement).checked = Boolean(v);
      } else if (f.kind === "number") {
        if (typeof v === "number" && Number.isFinite(v)) {
          (input as HTMLInputElement).value = String(v);
        }
      } else if (typeof v === "string") {
        input.value = v;
      }

      wrap.appendChild(input);
      form.appendChild(wrap);
      inputs.set(f.key, input);
    }

    const actions = document.createElement("div");
    actions.className = "models-form-actions";
    const saveProject = document.createElement("button");
    saveProject.type = "button";
    saveProject.className = "primary";
    saveProject.dataset.target = "project";
    saveProject.textContent = current ? "保存到项目" : "创建到项目";
    if (isSaving) saveProject.disabled = true;
    actions.appendChild(saveProject);
    if (current) {
      const saveGlobal = document.createElement("button");
      saveGlobal.type = "button";
      saveGlobal.dataset.target = "global";
      saveGlobal.textContent = "保存到全局";
      if (isSaving) saveGlobal.disabled = true;
      actions.appendChild(saveGlobal);
      const testBtn = document.createElement("button");
      testBtn.type = "button";
      testBtn.className = "models-test-btn";
      testBtn.textContent = "测试";
      actions.appendChild(testBtn);
      testBtn.addEventListener("click", () => {
        const def = collectDef(inputs);
        if (!def) {
          setStatus("测试失败：必填字段缺失（id / provider / api）", true);
          return;
        }
        container.onTestClick({ def, key: currentKey });
      });
      const deleteBtn = document.createElement("button");
      deleteBtn.type = "button";
      deleteBtn.className = "danger";
      deleteBtn.textContent = "删除";
      actions.appendChild(deleteBtn);
      deleteBtn.addEventListener("click", () => {
        void onDelete(currentKey!);
      });
    }
    if (current && current.source === "global") {
      const note = document.createElement("span");
      note.className = "models-form-note";
      note.textContent = "保存到项目：相当于把全局 model 复制到项目层";
      actions.appendChild(note);
    }
    form.appendChild(actions);

    const submitSave = (target: "project" | "global"): void => {
      void onSave(inputs, target);
    };
    saveProject.addEventListener("click", () => submitSave("project"));
    if (current) {
      const saveGlobalBtn = actions.querySelector<HTMLButtonElement>(
        'button[data-target="global"]',
      );
      saveGlobalBtn?.addEventListener("click", () => submitSave("global"));
    }

    container.bodyEl.appendChild(form);
    return { inputs };
  }

  async function onDelete(key: string): Promise<void> {
    if (isSaving) return;
    // 当前选中的条目（同名多条时必须是这一条，不能只靠 key）。
    const removed = currentEntryIdx >= 0 && currentEntryIdx < items.length
      ? items[currentEntryIdx]
      : null;
    const def = removed ?? items.find(m => m.key === key) ?? null;
    const label = def ? `${def.provider}/${def.name}` : key;
    if (!confirm(`确定删除 model "${label}"（${removed?.source ?? "?"}）？此操作不可撤销。`)) return;
    isSaving = true;
    setStatus("删除中…");
    try {
      // 精确删当前条目的层：同名多条时只删这一份，另一层保留。
      await deleteModel(key, removed?.source === "global" ? "global" : "project");
      setStatus(`已删除 ${label}`);
      if (removed) {
        items = items.filter(m =>
          !(m.key === removed.key && m.source === removed.source && m.file_path === removed.file_path)
        );
      }
      currentEntryIdx = -1;
      currentKey = null;
      populateSelect();
      if (currentKey === null && items.length > 0) {
        selectEntry(items[0]);
      }
      renderForm();
    } catch (err) {
      setStatus(`删除失败: ${(err as Error).message}`, true);
    } finally {
      isSaving = false;
    }
  }
  async function onSave(
    inputs: Map<keyof ModelDef, FormInput>,
    target: "project" | "global",
  ): Promise<void> {
    if (isSaving) return;
    isSaving = true;
    setStatus(target === "global" ? "保存到全局…" : "保存到项目…");
    try {
      const def = collectDef(inputs);
      if (!def) {
        setStatus("保存失败：必填字段缺失（id / provider / api）", true);
        return;
      }
      const isNew = currentKey === null;
      const targetKey = isNew ? `${def.provider}/${def.name}` : currentKey!;
      // PATCH null preserves existing settings. Clear an edited phase with zero.
      const existing = items[currentEntryIdx];
      for (const field of ["response_headers_timeout_secs", "first_event_timeout_secs", "idle_timeout_secs"] as const) {
        if (def[field] == null && existing?.[field] != null) def[field] = 0;
      }
      const updated = await updateModel(targetKey, def, target);
      await refresh();
      setStatus(`✅ 已保存 ${updated.key}（${updated.source}）`);
      // refresh 后按 (key, source, file_path) 身份重新选中刚保存的这条
      // —— 同名多条记录时 key 定位不到具体条目。
      const saved = items.find(
        m => m.key === updated.key
          && m.source === updated.source
          && m.file_path === updated.file_path,
      ) ?? null;
      selectEntry(saved ?? items[0] ?? null);
      renderForm();
    } catch (err) {
      setStatus(`保存失败: ${(err as Error).message}`, true);
    } finally {
      isSaving = false;
      const save = container.bodyEl.querySelector("button.primary") as HTMLButtonElement | null;
      if (save) save.disabled = false;
    }
  }

  function trySelect(key: string): void {
    let found = items.find(m => m.key === key);
    if (!found) {
      const byName = items.filter(m => m.name === key);
      found = byName.find(m => m.source !== "catalog") ?? byName[0];
    }
    if (found) {
      selectEntry(found);
      renderForm();
    } else {
      setStatus(`未找到 model「${key}」`, true);
    }
  }

  return {
    getModels: () => items.slice(),
    isOpen: () => !container.panelEl.classList.contains("hidden"),
    open: () => {
      container.panelEl.classList.remove("hidden");
      showTab("form");
      void refresh();
    },
    selectModel: (key: string) => {
      container.panelEl.classList.remove("hidden");
      showTab("form");
      if (items.length === 0) {
        void (async () => {
          await refresh();
          trySelect(key);
        })();
      } else {
        trySelect(key);
      }
    },
  };
}
/** 从表单 inputs 收集成 ModelDef。空数字字段留 null（保留 Rust 侧
 * 的 Option<...> 语义）。必填字段缺失 → 返回 null。
 */
function collectDef(inputs: Map<keyof ModelDef, FormInput>): ModelDef | null {
  const text = (k: keyof ModelDef): string => {
    const inp = inputs.get(k);
    return inp ? inp.value.trim() : "";
  };
  const num = (k: keyof ModelDef): number | null => {
    const v = readInput(inputs.get(k)!, "number");
    if (v === "") return null;
    return v as number;
  };
  const bool = (k: keyof ModelDef): boolean => {
    const inp = inputs.get(k);
    return inp ? (inp as HTMLInputElement).checked : false;
  };

  const name = text("name");
  const provider = text("provider");
  const api = text("api") || "openai";
  if (!name || !provider || !api) {
    return null;
  }
  return {
    name: name,
    provider,
    api,
    base_url: text("base_url") || "",
    api_key: text("api_key") || "",
    context_window: num("context_window") ?? 0,
    max_tokens: num("max_tokens") ?? 0,
    supports_thinking: bool("supports_thinking"),
    supports_vision: bool("supports_vision"),
    supports_image_generation: bool("supports_image_generation"),
    cost_per_million_input: num("cost_per_million_input"),
    cost_per_million_output: num("cost_per_million_output"),
    tier: text("tier") || null,
    timeout_secs: num("timeout_secs"),
    response_headers_timeout_secs: num("response_headers_timeout_secs"),
    first_event_timeout_secs: num("first_event_timeout_secs"),
    idle_timeout_secs: num("idle_timeout_secs"),

  };
}