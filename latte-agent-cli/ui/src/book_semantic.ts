import { getRolesConfig } from "./api";
import type { Sample, Label } from "./book_assessment";
import { evaluateCopy, type Copy } from "./book_quality";
import { getTransport } from "./transport";

const checks = {
  general: "综合试读",
  actor: "主语与动作 · 只读正文问题",
  terms: "术语门槛 · 只读标题",
  scope: "单篇目标 · 读正文问题和目标",
  spoiler: "标题剧透 · 读标题和正文问题",
  analogy: "比喻对应 · 读标题、正文问题和目标",
};
type Focus = keyof typeof checks;
const evidence: Record<Focus, (keyof Copy)[]> = {
  general: ["title", "question", "goal"], actor: ["question"], terms: ["title"],
  scope: ["question", "goal"], spoiler: ["title", "question"], analogy: ["title", "question", "goal"],
};
type Report = {
  focus?: Focus;
  book: string; key: string; provider: string; model: string; card: Copy;
  verdict: { label: Label; reading: string; field: keyof Copy; quote: string; reason: string };
};
const labels = { clear: "能读懂", revise: "建议修改", unsure: "无法判断" };
const fields = { title: "标题", question: "正文问题", goal: "学习目标" };

function node<K extends keyof HTMLElementTagNameMap>(tag: K, text = "") {
  const el = document.createElement(tag);
  el.textContent = text;
  return el;
}
function button(text: string) {
  const el = node("button", text);
  el.type = "button";
  return el;
}
function matches(r: Report, book: string, a: Sample, model: string, focus: Focus) {
  const v = r?.verdict;
  return r?.key === a.key && r.book === book && r.model === model && !!v &&
    (r.focus ?? "general") === focus && evidence[focus].includes(v.field) &&
    Object.hasOwn(labels, v.label) && Object.hasOwn(fields, v.field) &&
    typeof v.quote === "string" && !!v.quote.trim() && a[v.field].includes(v.quote) &&
    typeof v.reading === "string" && typeof v.reason === "string" &&
    r.card?.title === a.title && r.card.question === a.question && r.card.goal === a.goal;
}

export function semanticTrial(book: string, samples: Sample[], refer: (key: string, reason: string) => void) {
  const view = node("section");
  view.className = "book-branches book-trial book-semantic";
  view.setAttribute("aria-label", "模型试读");
  const model = node("select");
  model.setAttribute("aria-label", "选择试读模型");
  model.add(new Option("请选择模型，建议与写作模型分开", ""));
  const check = node("select");
  check.setAttribute("aria-label", "选择审核项");
  for (const [id, name] of Object.entries(checks)) check.add(new Option(name, id));
  const focus = () => check.value as Focus;
  const picker = node("select");
  picker.setAttribute("aria-label", "选择试读篇目");
  for (const a of samples) picker.add(new Option(a.key + "　" + a.title, a.key));
  const one = button("试读本篇");
  const batch = button("试读剩余篇目");
  const stop = button("本篇结束后停止");
  const status = node("div");
  status.setAttribute("role", "status");
  const summary = node("strong");
  const results = node("div");
  const warning = node("small");
  view.append(node("p", "每篇只调用一次模型，按所选审核项发送对应字段。单项通过仅代表该项未发现问题。不会改稿或自动导入。"),
    model, check, picker, one, batch, stop, status, warning, summary, results);
  // Retain one conflicting judgment across reruns. Never let a later clear
  // silently erase the evidence behind an earlier request for review.
  const conflicts = new Map<string, Report>();
  const reports = new Map<string, Report>();
  function record(r: Report) {
    const prior = reports.get(r.key);
    if (prior && prior.verdict.label !== r.verdict.label) conflicts.set(r.key, prior);
    reports.delete(r.key);
    reports.set(r.key, r);
  }
  const download = button("导出模型试读");
  summary.after(download);
  download.onclick = () => {
    const link = node("a");
    const data = { version: 2, book, focus: focus(), model: model.value, total: samples.length,
      reports: [...reports.values()], conflicts: [...conflicts.values()] };
    link.href = URL.createObjectURL(new Blob([JSON.stringify(data, null, 2)], { type: "application/json" }));
    link.download = "code2book-model-trial-" + focus() + ".json";
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 1000);
  };
  let busy = false, stopping = false, loading = false;
  function storage() {
    return focus() === "general" ? "latte:semantic:v1:" + book + ":" + model.value
      : "latte:semantic:v2:" + book + ":" + focus() + ":" + model.value;
  }
  function update() {
    const remaining = samples.length - reports.size;
    model.disabled = check.disabled = picker.disabled = busy;
    one.disabled = busy || !model.value;
    batch.disabled = one.disabled || !remaining;
    batch.textContent = "试读剩余 " + remaining + " 篇";
    stop.hidden = !busy;
    stop.disabled = stopping;
    const values = [...reports.values()];
    const names = focus() === "general" ? labels : { ...labels, clear: "本项未发现问题" };
    const prefix = focus() === "general" ? "" : "【" + checks[focus()].split(" · ")[0] + "】";
    summary.textContent = "已试读 " + values.length + " / " + samples.length + " 篇　" +
      (Object.keys(labels) as Label[]).map(k => names[k] + " " + values.filter(r => r.verdict.label === k).length).join(" · ");
    summary.textContent += " · 其中结论有分歧 " + conflicts.size;
    download.disabled = busy || !reports.size;
    results.replaceChildren();
    for (const r of values.reverse()) {
      const item = node("article");
      const v = r.verdict;
      const hints = evaluateCopy(r.card);
      item.append(node("strong", prefix + names[v.label] + " · " + r.key + "　" + r.card.title),
        node("div", r.provider + " / " + r.model), node("p", "读者理解　" + v.reading),
        node("div", fields[v.field] + "原文　「" + v.quote + "」"), node("p", v.reason),
        node("div", "单篇规则　" + (hints.map(i => i.reason).join(" ") || "无提醒")));
      const prior = conflicts.get(r.key)?.verdict;
      if (prior) item.append(node("strong", "同一模型结论有分歧，建议人工核对"),
        node("p", "此前判断　" + names[prior.label] + " · " + fields[prior.field] + "「" + prior.quote + "」" + prior.reason));
      const handoff = button("转到人工审核");
      const concern = v.label === "clear" ? prior : v;
      handoff.onclick = () => refer(r.key, concern ? prefix + (prior ? "试读结论有分歧。" : "") +
        fields[concern.field] + "「" + concern.quote + "」" + concern.reason : "");
      item.append(handoff);
      results.append(item);
    }
  }
  check.onchange = model.onchange = () => {
    reports.clear();
    conflicts.clear();
    status.textContent = "";
    try {
      const saved = JSON.parse(localStorage.getItem(storage()) ?? "[]");
      for (const r of saved) {
        const a = samples.find(s => s.key === r?.key);
        if (a && matches(r, book, a, model.value, focus())) record(r);
      }
    } catch { warning.textContent = "无法恢复试读结果。"; }
    update();
  };
  async function run(rows: Sample[]) {
    if (busy || !model.value) return;
    busy = true;
    stopping = false;
    update();
    try {
      for (const a of rows) {
        status.textContent = "正在试读 " + a.key + "…";
        const r = await getTransport().request<Report>("POST", "/api/books/" + book + "/semantic-trial",
          { key: a.key, model: model.value, focus: focus() });
        if (!matches(r, book, a, model.value, focus())) throw Error("审核项、篇目、引文或模型不匹配，请重新打开提案。");
        record(r);
        try { localStorage.setItem(storage(), JSON.stringify([...conflicts.values(), ...reports.values()])); }
        catch { warning.textContent = "浏览器无法保存结果。"; }
        update();
        if (stopping || !view.isConnected) break;
      }
      status.textContent = stopping ? "已停止，已完成的篇目可继续查看。" : "本轮试读完成。";
    } catch (e) { status.textContent = "本轮已停止，未用失败结果替换原记录。" + String(e); }
    finally { busy = false; update(); }
  }
  one.onclick = () => run([samples[picker.selectedIndex]]);
  batch.onclick = () => run(samples.filter(a => !reports.has(a.key)));
  stop.onclick = () => { stopping = true; stop.disabled = true; };
  update();
  return { view, async load() {
    if (loading || model.options.length > 1) return;
    loading = true;
    try {
      const [cfg, names] = await Promise.all([
        getRolesConfig(), getTransport().request<string[]>("GET", "/api/books/reader-models"),
      ]);
      for (const name of names) model.add(new Option(name, name));
      const writer = cfg.roles.find(r => r.id === "tech_writer")?.model_chain?.[0];
      status.textContent = !names.length ? "没有可选模型。" : writer ? "当前写作首选模型　" + writer : "";
    } catch (e) { status.textContent = "读取模型列表失败，点击标签重试。" + String(e); }
    finally { loading = false; }
  } };
}
