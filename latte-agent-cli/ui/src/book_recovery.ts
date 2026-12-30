import { getTransport } from "./transport";
import { evaluateCopy, type Copy } from "./book_quality";

type Report = {
  book: string; key: string; attempts: number; original: Copy; candidate: Copy;
  topic: string; candidate_topic: string; reasons: string[]; group: boolean;
  source: { path: string; start: number; end: number };
};

function node<K extends keyof HTMLElementTagNameMap>(tag: K, text = "") {
  const el = document.createElement(tag);
  el.textContent = text;
  return el;
}

export function recoveryPanel(run: string, send: (command: string) => Promise<void>, book?: string) {
  const panel = node("section");
  panel.className = "book-recovery";
  const input = node("input");
  input.placeholder = "失败的 wf-book_outline-… 运行 ID";
  input.setAttribute("aria-label", "退回稿运行 ID");
  input.value = run;
  const load = node("button", "人工处理退回稿");
  load.type = "button";
  const body = node("div");
  if (!run) panel.append(input);
  panel.append(load, body);
  load.onclick = async () => {
    const id = input.value.trim();
    if (!/^wf-book_outline-[a-z0-9_-]+$/.test(id)) {
      body.textContent = "请填写 book_outline 的运行 ID";
      return;
    }
    load.disabled = input.disabled = true;
    body.textContent = "正在核对退回记录…";
    try {
      const r = await getTransport().request<Report>("GET", "/api/books/" + id + "/rejected-copy");
      if ((book && r.book !== book) || !/^[a-z0-9_-]+$/.test(r.book) || !/^[a-z0-9_-]+$/.test(r.key))
        throw Error("记录与原提案不匹配");
      body.replaceChildren(node("strong", r.key + " · 已退回 " + r.attempts + " 次"),
        node("p", "原主题　" + r.topic), node("p", r.source.path + " · 第 " + r.source.start + "–" + r.source.end + " 行"));
      if (r.group || r.topic !== r.candidate_topic)
        body.append(node("p", "将从原提案单独修订本篇，不合并其他草稿或新主题。退回时的主题为「" + r.candidate_topic + "」。"));
      const comparison = node("div");
      comparison.className = "book-compare";
      const fields = ["title", "question", "goal"] as const;
      const names = { title: "标题", question: "正文问题", goal: "学习目标" };
      const edits = fields.map(field => {
        const el = node("textarea");
        el.rows = 2;
        el.setAttribute("aria-label", "人工稿" + names[field]);
        return el;
      });
      const check = node("div");
      check.setAttribute("role", "status");
      const submit = node("button", "提交人工稿并独立复审");
      submit.type = "button";
      const value = () => ({ title: edits[0].value.trim(), question: edits[1].value.trim(), goal: edits[2].value.trim() });
      const assess = () => {
        const copy = value();
        const problems = evaluateCopy(copy);
        check.textContent = problems.length ? problems.map(i => i.reason).join(" ") : "试读规则未发现问题，仍须审核源码依据。";
        submit.disabled = edits.some((el, i) => !el.value.trim() || /[\r\n]/.test(el.value.trim()) ||
          [...el.value.trim()].length > [36, 60, 32][i]) || !/^[^?？]+[?？]$/.test(copy.question);
        if (submit.disabled) check.textContent += " 请填单行标题、单个问句及目标，分别不超过 36、60、32 字。";
      };
      const use = (copy: Copy) => { fields.forEach((f, i) => edits[i].value = copy[f]); assess(); };
      for (const [label, copy] of [["原稿", r.original], ["退回稿", r.candidate]] as const) {
        const card = node("article");
        const choose = node("button", "用" + label + "编辑");
        choose.type = "button";
        choose.onclick = () => use(copy);
        card.append(node("strong", label), ...fields.map(f => node("p", names[f] + "　" + copy[f])), choose);
        comparison.append(card);
      }
      body.append(comparison, node("strong", "退回理由"), ...r.reasons.map(text => node("p", text)));
      fields.forEach((f, i) => {
        const label = node("label", names[f]);
        label.append(edits[i]);
        edits[i].oninput = assess;
        body.append(label);
      });
      body.append(check, submit);
      use(r.candidate);
      submit.onclick = async () => {
        load.disabled = input.disabled = true;
        body.inert = true;
        submit.disabled = true;
        check.textContent = "正在提交…";
        try {
          await send("/code2book --review " + r.book + " " + r.key + " --apply-copy " + JSON.stringify(value()));
          check.textContent = "已提交独立复审，原提案保留。";
        } catch (e) {
          submit.disabled = body.inert = load.disabled = input.disabled = false;
          check.textContent = "提交失败，可重试。" + String(e);
        }
      };
    } catch (e) { body.textContent = "无法恢复文案。" + String(e); }
    finally { input.disabled = load.disabled = false; }
  };
  return panel;
}
