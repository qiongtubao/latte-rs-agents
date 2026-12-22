// 模型测试弹层（用户需求：5 种模式 / 图片输入 / 图片生成能力探测）。
//
// 设计：单例 modal 浮在主界面之上。HTML 框架在 index.html 里，
// 这里只接管 DOM 行为 + 调用后端 test.rs。
//
// 后端端点（见 `api.ts`）：
//   - `testModel({def, mode, prompt?, images?})` → 三种模式共一个 POST
//   - `getModelCapabilities(key)` → 能力探测
//
// Tab 说明（与后端 mode 一一对应）：
//   1. 连通测试：仅 GET <base_url>/v1/models，不发 chat。
//   2. AiClient 模式：走 latte_ai::client::AiClient::chat（实际生产代码）。
//   3. raw HTTP 模式：reqwest 直 POST，绕过 AiClient 中间处理。
//   4. 图片输入：multipart + base64 列表塞进 user content。
//   5. 图片生成：能力探测展示（不支持时给说明）。
import {
  testModel,
  getModelCapabilities,
  type ModelDef,
  type ModelWithSource,
  type TestMode,
  type TestModelResponse,
  type ModelCapabilities,
} from "./api";

interface UIBinding {
  /** 整个 modal overlay（包含 .modal 与 .modal-body）。 */
  overlayEl: HTMLElement;
  /** 「×」关闭按钮。 */
  closeBtn: HTMLButtonElement;
  /** 按选项位置绑定当前表单和各来源的已保存模型。 */
  modelSelect: HTMLSelectElement;
  /** 「查看能力」按钮 —— 调 `getModelCapabilities`。 */
  capabilitiesBtn: HTMLButtonElement;
  /** 能力徽章区：显示 supports_image_input / supports_image_generation。 */
  capabilityBadgesEl: HTMLElement;
  /** 5 个 tab 按钮。 */
  tabBtns: NodeListOf<HTMLButtonElement> | HTMLButtonElement[];
  /** 5 个 tab pane。 */
  tabPanes: NodeListOf<HTMLElement> | HTMLElement[];
  /** 每个测试页签使用自己的输入。 */
  promptInput: HTMLTextAreaElement;
  httpPrompt: HTMLTextAreaElement;
  imagePrompt: HTMLTextAreaElement;
  /** 图片输入 tab：file input + 缩略图容器 + 清空按钮。 */
  imageFileInput: HTMLInputElement;
  imagePreviewEl: HTMLElement;
  imageClearBtn: HTMLButtonElement;
  /** 5 个「运行 XXX 测试」按钮。 */
  runConnectivityBtn: HTMLButtonElement;
  runAiclientBtn: HTMLButtonElement;
  runHttpBtn: HTMLButtonElement;
  runImageBtn: HTMLButtonElement;
  /** 结果面板。 */
  resultStatusEl: HTMLElement;
  resultLatencyEl: HTMLElement;
  resultBodyEl: HTMLElement;
  resultAvailableModelsEl: HTMLElement;
}

export interface TestDialog {
  /** 打开弹层。`def` 来自 models_panel 当前编辑的 form（可能是新建未保存的）。 */
  open(opts: { def: ModelDef; key: string | null }): void;
  close(): void;
  isOpen(): boolean;
}

export function mountTestDialog(opts: {
  container: UIBinding;
  getModels: () => ModelWithSource[];
}): TestDialog {
  const { container, getModels } = opts;
  let isOpen = false;
  let currentDef: ModelDef | null = null;
  let choices: Array<{ key: string | null; def: ModelDef }> = [];
  let generation = 0;
  let images: string[] = [];
  let running = false;

  // 关闭（× / Esc / overlay 点击）
  container.closeBtn.addEventListener("click", () => close());
  container.overlayEl.addEventListener("click", (e) => {
    if (e.target === container.overlayEl) close();
  });
  document.addEventListener("keydown", (e) => {
    if (isOpen && e.key === "Escape") close();
  });

  // tab 切换
  const tabBtns = Array.from(container.tabBtns);
  const tabPanes = Array.from(container.tabPanes);
  tabBtns.forEach((btn) => {
    btn.addEventListener("click", () => {
      const target = btn.dataset.tab;
      if (!target) return;
      tabBtns.forEach((b) => b.classList.toggle("active", b === btn));
      tabPanes.forEach((p) => {
        p.classList.toggle("active", p.dataset.pane === target);
      });
    });
  });

  // Keep the unsaved form and each saved definition distinct, even
  // when the project and global catalogs use the same provider/name.
  function selectTarget(): void {
    generation++;
    const choice = choices[container.modelSelect.selectedIndex];
    currentDef = choice?.def ?? null;
    setResult(null);
    renderCapabilityBadges(null);
    setStatus("就绪");
    if (choice?.key) void refreshCapabilities(choice.key);
  }

  container.modelSelect.addEventListener("change", selectTarget);
  container.capabilitiesBtn.addEventListener("click", () => {
    const key = choices[container.modelSelect.selectedIndex]?.key;
    if (key) void refreshCapabilities(key);
    else setStatus("保存模型后可查询能力", true);
  });

  // 图片上传
  container.imageFileInput.addEventListener("change", () => {
    const file = container.imageFileInput.files?.[0];
    if (!file) return;
    if (!file.type.startsWith("image/")) {
      setStatus("请选图片文件（image/*）", true);
      return;
    }
    const reader = new FileReader();
    reader.onload = () => {
      const result = reader.result;
      if (typeof result !== "string") {
        setStatus("FileReader 返回非字符串", true);
        return;
      }
      images = [result];
      renderImagePreview();
    };
    reader.onerror = () => setStatus(`读取失败: ${reader.error?.message ?? "?"}`, true);
    reader.readAsDataURL(file);
  });
  container.imageClearBtn.addEventListener("click", () => {
    images = [];
    container.imageFileInput.value = "";
    renderImagePreview();
  });

  // 4 个运行按钮（图片生成 tab 单独处理）
  container.runConnectivityBtn.addEventListener("click", () => void run("connectivity"));
  container.runAiclientBtn.addEventListener("click", () => void run("aiclient"));
  container.runHttpBtn.addEventListener("click", () => void run("http"));
  container.runImageBtn.addEventListener("click", () => void run("image"));

  function close(): void {
    container.overlayEl.classList.add("hidden");
    isOpen = false;
    generation++;
  }

  function setStatus(msg: string, error = false): void {
    container.resultStatusEl.textContent = msg;
    container.resultStatusEl.classList.toggle("error", error);
  }

  function open(opts: { def: ModelDef; key: string | null }): void {
    const select = container.modelSelect;
    choices = [opts];
    const label = `${opts.def.provider}/${opts.def.name}`;
    select.replaceChildren(new Option(`${label}（当前表单）`, label));
    for (const { key, source, file_path, ...def } of getModels()) {
      choices.push({ key, def });
      select.add(new Option(`${key}（${source} · ${file_path}）`, `saved-${choices.length - 1}`));
    }
    select.selectedIndex = 0;
    container.promptInput.value = "你好，请用一句话介绍自己。";
    container.httpPrompt.value = "";
    container.imagePrompt.value = "";
    images = [];
    container.imageFileInput.value = "";
    renderImagePreview();
    container.overlayEl.classList.remove("hidden");
    isOpen = true;
    selectTarget();
  }

  async function refreshCapabilities(key: string): Promise<void> {
    const target = generation;
    try {
      const caps = await getModelCapabilities(key);
      if (target !== generation) return;
      renderCapabilityBadges(caps);
    } catch (e) {
      if (target === generation) {
        container.capabilityBadgesEl.textContent = `查询能力失败: ${(e as Error).message}`;
      }
    }
  }

  function renderCapabilityBadges(caps: ModelCapabilities | null): void {
    container.capabilityBadgesEl.replaceChildren();
    if (!caps) {
      const note = document.createElement("span");
      note.className = "capability-note";
      note.textContent = "未查询";
      container.capabilityBadgesEl.appendChild(note);
      return;
    }
    const imgIn = document.createElement("span");
    imgIn.className = `cap-badge ${caps.supports_image_input ? "on" : "off"}`;
    imgIn.textContent = `图片输入: ${caps.supports_image_input ? "✓" : "✗"}`;
    container.capabilityBadgesEl.appendChild(imgIn);
    const imgGen = document.createElement("span");
    imgGen.className = `cap-badge ${caps.supports_image_generation ? "on" : "off"}`;
    imgGen.textContent = `图片生成: ${caps.supports_image_generation ? "✓" : "✗"}`;
    container.capabilityBadgesEl.appendChild(imgGen);
  }

  function renderImagePreview(): void {
    container.imagePreviewEl.replaceChildren();
    if (images.length === 0) {
      const note = document.createElement("span");
      note.className = "image-preview-empty";
      note.textContent = "未选图片";
      container.imagePreviewEl.appendChild(note);
      return;
    }
    for (const dataUrl of images) {
      const img = document.createElement("img");
      img.src = dataUrl;
      img.className = "image-preview-img";
      container.imagePreviewEl.appendChild(img);
    }
  }

  function setResult(r: TestModelResponse | null): void {
    if (!r) {
      container.resultStatusEl.textContent = "";
      container.resultLatencyEl.textContent = "";
      container.resultBodyEl.textContent = "";
      container.resultAvailableModelsEl.textContent = "";
      return;
    }
    const connectivity = r.mode === "connectivity";
    const success = connectivity ? "接口可达，尚未验证模型调用权限" : "调用成功";
    container.resultStatusEl.textContent = r.ok
      ? `✓ ${success} (${r.status ?? "—"})`
      : `✗ ${r.error ?? "失败"}`;
    container.resultStatusEl.classList.toggle("error", !r.ok);
    container.resultStatusEl.classList.toggle("ok", r.ok);
    // 把实际下发的输出上限显示出来。只看「通了」判断不了上限配得对不对
    // —— 这个面板以前写死 1024，配置里那个值从来没被测到过。
    const cap = connectivity ? "" :
      r.max_tokens_sent === undefined
        ? " · max_tokens 未下发（用厂商默认）"
        : ` · max_tokens=${r.max_tokens_sent}`;
    container.resultLatencyEl.textContent = `${r.latency_ms}ms · mode=${r.mode}${cap}`;
    container.resultBodyEl.textContent = r.response ?? r.error ?? "";
    if (r.available_models && r.available_models.length > 0) {
      container.resultAvailableModelsEl.textContent =
        `provider 列出的 model: ${r.available_models.join(", ")}`;
    } else {
      container.resultAvailableModelsEl.textContent = "";
    }
  }

  async function run(mode: TestMode | "image"): Promise<void> {
    if (running) return;
    if (!currentDef) {
      setStatus("没有 model 定义可测", true);
      return;
    }
    // image 模式复用 http 模式 + images 字段
    const actualMode: TestMode = mode === "image" ? "http" : mode;
    const target = generation;
    const input = mode === "http" ? container.httpPrompt
      : mode === "image" ? container.imagePrompt : container.promptInput;
    const prompt = input.value.trim();
    const useImages = mode === "image" ? images : [];

    if (actualMode !== "connectivity" && !prompt) {
      setStatus("prompt 不能为空（连通测试除外）", true);
      return;
    }
    if (mode === "image" && useImages.length === 0) {
      setStatus("图片输入模式需要至少 1 张图片", true);
      return;
    }
    running = true;
    setResult(null);
    setStatus(`运行 ${mode} 测试中…`);
    container.modelSelect.disabled = true;
    try {
      const resp = await testModel({
        def: currentDef,
        mode: actualMode,
        prompt,
        images: useImages.length > 0 ? useImages : undefined,
      });
      if (target === generation) setResult(resp);
    } catch (e) {
      if (target !== generation) return;
      setResult({
        ok: false,
        mode: actualMode,
        latency_ms: 0,
        error: (e as Error).message,
      });
      setStatus(`✗ ${mode} 测试失败: ${(e as Error).message}`, true);
    } finally {
      running = false;
      container.modelSelect.disabled = false;
    }
  }

  return {
    open,
    close,
    isOpen: () => isOpen,
  };
}
