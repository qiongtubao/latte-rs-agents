import { assess, validVote, type Label, type Sample, type Vote } from "./book_assessment";

function node<K extends keyof HTMLElementTagNameMap>(tag: K, text = "") {
  const el = document.createElement(tag);
  el.textContent = text;
  return el;
}
function button(text: string, run: () => void) {
  const el = node("button", text);
  el.type = "button";
  el.onclick = run;
  return el;
}
const names = { hit: "命中", miss: "漏报", extra: "误报", clear: "一致通过", unsure: "无法判断" };
const percent = (ratio: number | null) => ratio === null ? "无样本" : (100 * ratio).toFixed(1) + "%";

export function readerTrial(plan: string, samples: Sample[], refer: (key: string, note: string) => void) {
  const view = node("section");
  view.className = "book-branches book-trial";
  view.setAttribute("aria-label", "独立试读");
  const storage = "latte:trial:v1:" + plan;
  const snapshot = JSON.stringify(samples);
  const warning = node("small");
  const warn = () => { warning.textContent = "无法恢复或保存试读记录，请在本页完成。"; };
  const votes = new Map<string, Vote>();
  let finished = false;
  try {
    const saved = JSON.parse(localStorage.getItem(storage) ?? "null");
    if (saved?.snapshot === snapshot) {
      for (const { key } of samples) if (validVote(saved.votes?.[key])) votes.set(key, saved.votes[key]);
      finished = saved.finished === true && votes.size === samples.length;
    }
  } catch { warn(); }
  function save() {
    try { localStorage.setItem(storage, JSON.stringify({ snapshot, votes: Object.fromEntries(votes), finished })); }
    catch { warn(); }
  }
  function report() {
    const rows = samples.map(s => {
      const { label, reason } = votes.get(s.key)!;
      return { ...s, label, reason };
    });
    const data = assess(rows);
    view.replaceChildren(warning, node("strong", "试读与单篇规则对照"),
      node("p", "召回率 " + percent(data.recall) + "　精确率 " + percent(data.precision)),
      node("p", "命中 " + data.hit + " · 漏报 " + data.miss + " · 误报 " + data.extra +
        " · 一致通过 " + data.clear + " · 无法判断 " + data.unsure),
      node("p", "以本次试读为参考。无法判断的篇目单列，不参与比率。跨篇重复和源码正确性不在本次统计内。"),
      button("导出试读标注", () => {
        const link = node("a");
        link.href = URL.createObjectURL(new Blob([JSON.stringify({ version: 1, rows }, null, 2)], { type: "application/json" }));
        link.download = "code2book-trial.json";
        link.click();
        setTimeout(() => URL.revokeObjectURL(link.href), 1000);
      }));
    const reset = node("details");
    const discard = button("确认清除本次判断并重新试读", () => {
      finished = false;
      votes.clear();
      index = 0;
      save();
      show();
    });
    reset.append(node("summary", "重新试读"), node("p", "未导出的判断将丢失。已转交的人工审核意见会保留。"), discard);
    view.append(reset);
    for (const kind of ["miss", "extra", "unsure", "hit", "clear"] as const) {
      for (const row of data.result.filter(r => r.kind === kind)) {
        const item = node("article");
        item.append(node("strong", names[kind] + " · " + row.key + "　" + row.title),
          node("div", row.question), node("div", "试读意见　" + (row.reason || "未填写")),
          node("div", "规则提醒　" + (row.issues.map(i => i.reason).join(" ") || "无")));
        if (kind !== "clear") item.append(button("转到人工审核", () => refer(row.key, row.reason)));
        view.append(item);
      }
    }
    view.scrollTop = 0;
  }
  let index = Math.max(0, samples.findIndex(s => !votes.has(s.key)));
  function show() {
    const sample = samples[index];
    const reason = node("textarea");
    reason.maxLength = 500;
    reason.rows = 3;
    reason.placeholder = "哪个词或前提让你停下来？建议修改时必填。";
    reason.setAttribute("aria-label", "试读意见");
    reason.value = votes.get(sample.key)?.reason ?? "";
    const status = node("div");
    status.setAttribute("role", "status");
    view.replaceChildren(warning, node("strong", "第 " + (index + 1) + " / " + samples.length + " 篇 · 已判断 " + votes.size + " 篇"),
      node("p", "假设你只懂基础编程。能复述这篇要解决的问题吗？标题有没有提前给出答案？提交全部判断后才对照规则。"),
      node("h3", sample.title), node("p", sample.question), node("p", "学习目标　" + sample.goal), reason, status);
    function vote(label: Label) {
      const next = { label, reason: reason.value.trim() };
      if (!validVote(next)) { status.textContent = "请先写下需要修改的具体原因。"; return; }
      votes.set(sample.key, next);
      save();
      if (index < samples.length - 1) index++;
      show();
    }
    const labels: [Label, string][] = [["clear","能读懂"],["revise","建议修改"],["unsure","无法判断"]];
    for (const [label, text] of labels) {
      const action = button(text, () => vote(label));
      action.setAttribute("aria-pressed", String(votes.get(sample.key)?.label === label));
      view.append(action);
    }
    if (index) view.append(button("上一篇", () => { index--; show(); }));
    if (votes.size === samples.length) {
      const finish = button("完成试读并对照规则", () => { finished = true; save(); report(); });
      reason.oninput = () => { finish.disabled = reason.value.trim() !== votes.get(sample.key)?.reason; };
      view.append(finish);
    }
    view.scrollTop = 0;
  }
  if (finished) report(); else show();
  return view;
}
