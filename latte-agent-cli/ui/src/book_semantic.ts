import { getRolesConfig } from "./api";
import type { Sample, Label } from "./book_assessment";
import { evaluateCopy, type Copy } from "./book_quality";
import { getTransport } from "./transport";

const checks = {
  general: "综合试读",
  facts: "源码事实 · 对照固定提交的源码片段",
  bridge: "学习衔接 · 对照章目标、上篇和学习前置",
  actor: "主语与动作 · 只读正文问题",
  terms: "术语门槛 · 只读标题",
  scope: "单篇目标 · 读正文问题和目标",
  spoiler: "标题剧透 · 读标题和正文问题",
  analogy: "比喻对应 · 读标题、正文问题和目标",
};
type Focus = keyof typeof checks;
const evidence: Record<Focus, (keyof Copy)[]> = {
  facts: ["title", "question", "goal"], bridge: ["title", "question", "goal"],
  general: ["title", "question", "goal"], actor: ["question"], terms: ["title"],
  scope: ["question", "goal"], spoiler: ["title", "question"], analogy: ["title", "question", "goal"],
};
const roles = { book_reader: "初学者", book_technical: "技术审稿人", book_editor: "责任编辑" };
type Role = keyof typeof roles;
const reviewer = (focus: Focus): Role => focus === "facts" ? "book_technical" : focus === "bridge" ? "book_editor" : "book_reader";
const refNames: Record<string,string> = { chapter: "本章目标", previous: "目录上篇", prerequisite: "学习前置" };
type Job = { sample: Sample; focus: Focus; reason: string };
type Plan = { book: string; role: string; calls: number; rows: {
  key: string; card: Copy; checks: { focus: Focus; role: Role; reason: string }[];
}[] };
const jobId = (key: string, focus: Focus) => focus + ":" + key;
const short = (focus: Focus) => checks[focus].split(" · ")[0];

function parsePlan(plan: Plan, book: string, samples: Sample[]) {
  const jobs: Job[] = [];
  const fail = () => { throw Error("分配计划与当前提案不一致，请重新打开提案。"); };
  if (plan.book !== book || plan.role !== "mixed" || plan.rows.length !== samples.length) fail();
  const byKey = new Map(plan.rows.map(r => [r.key, r]));
  for (const sample of samples) {
    const row = byKey.get(sample.key);
    if (!row || row.card.title !== sample.title || row.card.question !== sample.question ||
        row.card.goal !== sample.goal || !Array.isArray(row.checks)) return fail();
    const seen = new Set<Focus>();
    for (const {focus, reason, role} of row.checks) {
      if (!Object.hasOwn(checks, focus) || focus === "general" || role !== reviewer(focus) || seen.has(focus) ||
          typeof reason !== "string" || !reason.trim()) fail();
      seen.add(focus);
      jobs.push({sample, focus, reason});
    }
  }
  if (plan.calls !== jobs.length) fail();
  return jobs;
}

type Report = {
  memory?: {status: "ok" | "fallback" | "local"; provider?: string; hits?: number} | null;
  focus?: Focus; role?: Role; origin?: string; recall?: Record<string,string>;
  book: string; key: string; provider: string; model: string; card: Copy;
  verdict: { label: Label; reading: string; field: keyof Copy; quote: string; reason: string; reference?: string; citation?: string };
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
  if ((r?.role ?? "book_reader") !== reviewer(focus)) return false;
  if (reviewer(focus) !== "book_reader") {
    if (!r?.origin || !v?.reference || typeof v.citation !== "string" || v.citation.trim().length < 2) return false;
    if (focus === "facts" ? !/^S[1-9]\d*L[1-9]\d*$/.test(v.reference) : !(Object.hasOwn(refNames, v.reference) || (v.reference.startsWith("earlier-") && r.recall?.[v.reference]?.includes(v.citation)))) return false;
  } else if (v?.reference || v?.citation) return false;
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
  for (const [id, name] of Object.entries(checks)) {
    check.add(new Option(roles[reviewer(id as Focus)] + " · " + name, id));
  }
  check.add(new Option("自动分配 · 先预览，再按需试读", "auto"));
  const auto = () => check.value === "auto";
  const preview = node("details");
  const allocation = node("div");
  const breakdown = node("div");
  let planned: Job[] | undefined;
  let jobs: Job[] = [];
  let planning = false;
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
  view.append(node("p", "每项调用一次所选模型。技术审稿会发送固定版本的源码片段，编辑会看到上篇和前置目标。结果仅供核对，不自动导入。"),
    model, check, breakdown, picker, allocation, one, batch, stop, status, warning, preview, summary, results);
  // Retain one conflicting judgment across reruns. Never let a later clear
  // silently erase the evidence behind an earlier request for review.
  const conflicts = new Map<string, Report>();
  const reports = new Map<string, Report>();
  function record(r: Report) {
    const id = jobId(r.key, r.focus ?? "general");
    const prior = reports.get(id);
    if (prior && prior.verdict.label !== r.verdict.label) conflicts.set(id, prior);
    reports.delete(id);
    reports.set(id, r);
  }
  const download = button("导出模型试读");
  summary.after(download);
  download.onclick = () => {
    const link = node("a");
    const ids = new Set(jobs.map(j => jobId(j.sample.key, j.focus)));
    const included = (r: Report) => ids.has(jobId(r.key, r.focus ?? "general"));
    const data = { version: 4, book, focus: check.value, model: model.value, total: samples.length,
      assignments: jobs.map(j => ({ key: j.sample.key, focus: j.focus, role: reviewer(j.focus), reason: j.reason })),
      reports: [...reports.values()].filter(included), conflicts: [...conflicts.values()].filter(included) };
    link.href = URL.createObjectURL(new Blob([JSON.stringify(data, null, 2)], { type: "application/json" }));
    link.download = "code2book-model-trial-" + check.value + ".json";
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 1000);
  };
  let busy = false, stopping = false, loading = false;
  function storage(focus: Focus) {
    if (focus === "bridge") return "latte:semantic:v3:" + book + ":bridge:" + model.value;
    return focus === "general" ? "latte:semantic:v1:" + book + ":" + model.value
      : "latte:semantic:v2:" + book + ":" + focus + ":" + model.value;
  }
  const done = (j: Job) => reports.has(jobId(j.sample.key, j.focus));
  const selected = () => jobs.filter(j => j.sample.key === picker.value);
  function update() {
    const remaining = jobs.filter(j => !done(j)).length;
    const current = selected();
    preview.hidden = allocation.hidden = breakdown.hidden = !auto();
    breakdown.textContent = (Object.keys(roles) as Role[]).map(role => {
      const tasks = jobs.filter(j => reviewer(j.focus) === role);
      return roles[role] + " " + tasks.filter(done).length + "/" + tasks.length;
    }).join("　·　");
    if (auto()) {
      const covered = new Set(jobs.map(j => j.sample.key)).size;
      preview.replaceChildren(node("summary", !planned ? "自动分配计划" :
        "审核计划 · " + covered + " 篇共 " + jobs.length + " 项，" + (samples.length - covered) + " 篇未安排（不代表通过）"));
      const list = node("div");
      list.className = "book-reading-plan";
      for (const j of jobs) {
        const link = button(j.sample.key + " · " + roles[reviewer(j.focus)] + " · " + short(j.focus) + (done(j) ? "（已完成）" : "") + "　" + j.sample.title);
        link.disabled = busy;
        link.onclick = () => {
          picker.value = j.sample.key;
          preview.open = false;
          update();
          picker.focus();
        };
        list.append(link, node("div", j.reason));
      }
      preview.append(list);
      allocation.textContent = !planned ? "" : current.map(j => roles[reviewer(j.focus)] + " · " + short(j.focus) + "　" + j.reason).join(" / ") ||
        "本篇没有触发专项，仍可手动选择试读。";
    }
    model.disabled = check.disabled = picker.disabled = busy || planning;
    one.disabled = busy || planning || !model.value || !current.length;
    batch.disabled = busy || planning || !model.value || !remaining;
    one.textContent = auto() && current.length
      ? (current.some(done) ? "重新试读本篇全部 " : "试读本篇 ") + current.length + " 项" : "试读本篇";
    batch.textContent = "试读剩余 " + remaining + (auto() ? " 项" : " 篇");
    stop.textContent = auto() ? "本项结束后停止" : "本篇结束后停止";
    stop.hidden = !busy;
    stop.disabled = stopping;
    const ids = new Set(jobs.map(j => jobId(j.sample.key, j.focus)));
    const values = [...reports].filter(([id]) => ids.has(id)).map(([,r]) => r);
    const names = check.value === "general" ? labels : { ...labels, clear: "本项未发现问题" };
    summary.textContent = "已试读 " + values.length + " / " + jobs.length + (auto() ? " 项　" : " 篇　") +
      (Object.keys(labels) as Label[]).map(k => names[k] + " " + values.filter(r => r.verdict.label === k).length).join(" · ");
    summary.textContent += " · 其中结论有分歧 " + [...conflicts.keys()].filter(id => ids.has(id)).length;
    download.disabled = busy || !values.length;
    results.replaceChildren();
    for (const r of values.reverse()) {
      const item = node("article");
      const itemFocus = r.focus ?? "general";
      const prefix = itemFocus === "general" ? "" : "【" + short(itemFocus) + "】";
      const v = r.verdict;
      const hints = evaluateCopy(r.card);
      item.append(node("strong", prefix + names[v.label] + " · " + r.key + "　" + r.card.title),
        node("div", roles[reviewer(itemFocus)] + " · " + r.provider + " / " + r.model), node("p", "本篇理解　" + v.reading),
        node("div", fields[v.field] + "原文　「" + v.quote + "」"), node("p", v.reason),
        node("div", "单篇规则　" + (hints.map(i => i.reason).join(" ") || "无提醒")));
      const source = (v: Report["verdict"]) => v.reference
        ? (refNames[v.reference] ?? v.reference) + "「" + v.citation + "」" : "";
      if (v.reference) {
        const cite = node("div", "核对依据　" + r.origin + " · " + source(v));
        cite.style.overflowWrap = "anywhere";
        item.append(cite);
      }
      if (itemFocus === "bridge" && r.memory) {
        const {status, provider, hits} = r.memory;
        const summary = status === "ok"
          ? `书稿记忆 · ${provider} 命中 ${hits ?? 0} 条，仅用于排序`
          : status === "fallback" ? "书稿记忆不可用，已改用本地前文" : "仅检索本地前文";
        item.append(node("div", summary + ` · 选入 ${Object.keys(r.recall ?? {}).length} 条前文`));
      }
      if (itemFocus === "bridge" && r.recall && Object.keys(r.recall).length) {
        const memory = node("details");
        memory.append(node("summary","查看本书较早篇目 · " + Object.keys(r.recall).length + " 条"));
        for (const [id,text] of Object.entries(r.recall)) memory.append(node("p",id.replace(/^earlier-/,"") + "　" + text));
        item.append(memory);
      }
      const prior = conflicts.get(jobId(r.key, itemFocus))?.verdict;
      if (prior) item.append(node("strong", "同一模型结论有分歧，建议人工核对"),
        node("p", "此前判断　" + names[prior.label] + " · " + fields[prior.field] + "「" + prior.quote + "」" + prior.reason + source(prior)));
      const handoff = button("转到人工审核");
      const concern = v.label === "clear" ? prior : v;
      handoff.onclick = () => refer(r.key, concern ? prefix + (prior ? "试读结论有分歧。" : "") +
        fields[concern.field] + "「" + concern.quote + "」" + concern.reason + source(concern) : "");
      item.append(handoff);
      results.append(item);
    }
  }
  picker.onchange = update;
  check.onchange = model.onchange = async () => {
    reports.clear();
    conflicts.clear();
    status.textContent = "";
    if (auto() && !planned) {
      jobs = [];
      planning = true;
      status.textContent = "正在读取分配计划，不调用模型…";
      update();
      try {
        const plan = await getTransport().request<Plan>("GET", "/api/books/" + book + "/reading-plan");
        planned = parsePlan(plan, book, samples);
        status.textContent = "";
      } catch (e) { status.textContent = String(e) + " 切换审核项后可重试。"; }
      finally { planning = false; }
    }
    jobs = auto() ? planned ?? [] : samples.map(sample => ({ sample, focus: check.value as Focus, reason: "" }));
    for (const focus of new Set(jobs.map(j => j.focus))) {
      try {
        const saved = JSON.parse(localStorage.getItem(storage(focus)) ?? "[]");
        for (const r of saved) {
          const a = samples.find(s => s.key === r?.key);
          if (a && matches(r, book, a, model.value, focus)) record(r);
        }
      } catch { warning.textContent = "无法恢复试读结果。"; }
    }
    update();
  };
  async function run(rows: Job[]) {
    if (busy || !model.value) return;
    busy = true;
    stopping = false;
    update();
    try {
      for (const {sample: a, focus} of rows) {
        status.textContent = "正在试读 " + a.key + " · " + short(focus) + "…";
        const r = await getTransport().request<Report>("POST", "/api/books/" + book + "/semantic-trial",
          { key: a.key, model: model.value, focus });
        if (!matches(r, book, a, model.value, focus)) throw Error("审核项、篇目、引文或模型不匹配，请重新打开提案。");
        record(r);
        try {
          const saved = [...conflicts.values(), ...reports.values()].filter(r => (r.focus ?? "general") === focus);
          localStorage.setItem(storage(focus), JSON.stringify(saved));
        }
        catch { warning.textContent = "浏览器无法保存结果。"; }
        update();
        if (stopping || !view.isConnected) break;
      }
      status.textContent = stopping ? "已停止，已完成的篇目可继续查看。" : "本轮试读完成。";
    } catch (e) { status.textContent = "本轮已停止，未用失败结果替换原记录。" + String(e); }
    finally { busy = false; update(); }
  }
  one.onclick = () => run(selected());
  batch.onclick = () => run(jobs.filter(j => !done(j)));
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
