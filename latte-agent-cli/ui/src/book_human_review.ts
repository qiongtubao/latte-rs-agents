import { semanticTrial } from "./book_semantic";
import { readerTrial } from "./book_trial";
import type { Sample } from "./book_assessment";
import { evaluateCopy } from "./book_quality";
import type { ImportTask } from "./api";
import { readingEntry } from "./book_contents";

type Entry = { chapter: number; task: ImportTask };
type Decision = { accepted: boolean; note: string; draft?: string[] };

function node<K extends keyof HTMLElementTagNameMap>(tag: K, text = "") {
  const el = document.createElement(tag);
  el.textContent = text;
  return el;
}

// This is a local editorial decision, separate from the model's source receipt.
// Keep the original plan immutable. Only a new workflow can publish a revision.
export function humanReview(plan: string, entries: Map<string, Entry>,
  submit: (key: string, focus: string) => void, pendingChanged: (pending: boolean) => void) {
  const view = node("section");
  view.className = "book-branches book-human";
  view.setAttribute("aria-label", "人工审核");
  const heading = node("strong");
  heading.setAttribute("role", "status");
  const storage = node("small");
  const picker = node("select");
  picker.setAttribute("aria-label", "选择人工审核篇目");
  const add = node("button", "加入人工审核");
  add.type = "button";
  const list = node("div");
  const tools = node("div");
  tools.append(picker, add);
  view.append(heading, node("p", "逐篇确认读者看得懂标题、问题没有预设错误结论。确认只对本提案生效，退回后由模型复审。记录保存在本浏览器。"), storage, tools, list);
  const records = new Map<string, Decision>();
  const cards = new Map<string, HTMLElement>();
  const creators = new Map<string, () => void>();
  const samples: Sample[] = [];
  const tails = new Map<string, string>();
  let tab: HTMLButtonElement | undefined;
  function refresh() {
    const count = [...records.values()].filter(r => !r.accepted).length;
    heading.textContent = count ? "还有 " + count + " 篇待确认，处理后可导入" :
      records.size ? "已确认 " + records.size + " 篇，可返回目录检查或导入" : "暂无自动提醒，可手动加入篇目";
    if (tab) tab.textContent = "人工审核（" + count + "）";
    pendingChanged(count > 0);
  }
  function warn() { storage.textContent = "浏览器存储不可用，当前操作可能无法在刷新后恢复。"; }
  for (const [key, { chapter, task }] of entries) {
    const entry = readingEntry(task);
    const [question, ...lines] = entry.text.split("\n");
    const goal = lines.find(line => line.startsWith("学习目标　"));
    const title = task.title.replace(/^\[[^\]]+\] /, "");
    const label = "第 " + chapter + " 章 · " + key + "　" + title;
    picker.add(new Option(label, key));
    const reasons: string[] = [];
    if (entry.question && goal) {
      const sample = { key, title, question, goal: goal.slice("学习目标　".length) };
      samples.push(sample);
      reasons.push(...evaluateCopy(sample).map(i => i.reason));
      const tail = question.split(/[，,]/).pop()!.replace(/[？?\s]/g, "");
      if (tail !== question.replace(/[？?\s]/g, "") && tail.length >= 8) {
        const signature = JSON.stringify([chapter, entry.question, tail]);
        const prior = tails.get(signature);
        if (prior) reasons.push("和 " + prior + " 的结尾追问相同，请核对本篇新增的判断。");
        else tails.set(signature, key);
      }
    }
    const storeKey = "latte:book-human:v1:" + plan + ":" + key;
    const copy = JSON.stringify([title, entry.question, question, goal, reasons]);
    let saved: Decision | undefined;
    try {
      const raw = localStorage.getItem(storeKey);
      if (raw) {
        const r = JSON.parse(raw);
        if (r?.copy === copy && typeof r.accepted === "boolean" && typeof r.note === "string" && r.note.length <= 800)
          saved = { accepted: r.accepted, note: r.note,
            draft: Array.isArray(r.draft) && r.draft.length === 3 && r.draft.every((v:unknown)=>typeof v === "string") ? r.draft : undefined };
      }
    } catch { warn(); }
    const open = (record: Decision, persist: boolean) => {
      records.set(key, record);
      const card = node("article");
      cards.set(key, card);
      const decision = node("button");
      const revise = node("button", "按意见退回本篇");
      decision.type = revise.type = "button";
      const note = node("textarea");
      note.rows = 2;
      note.maxLength = 800;
      note.placeholder = "写下审核意见，例如先讲读者看到的结果，再解释术语";
      note.setAttribute("aria-label", "人工审核意见 " + key);
      note.value = record.note;
      const update = (save: boolean) => {
        if (save) {
          try { localStorage.setItem(storeKey, JSON.stringify({ copy, ...record })); } catch { warn(); }
        }
        decision.textContent = record.accepted ? "已确认 · 撤销" : "确认保留本篇";
        decision.setAttribute("aria-pressed", String(record.accepted));
        decision.disabled = !!record.draft;
        card.querySelectorAll<HTMLFieldSetElement>("fieldset").forEach(f => f.disabled = record.accepted);
        revise.disabled = record.accepted || !record.note.trim();
        note.readOnly = record.accepted;
        refresh();
      };
      note.oninput = () => { record.note = note.value; update(true); };
      decision.onclick = () => { record.accepted = !record.accepted; update(true); };
      revise.onclick = () => submit(key, (goal && entry.question ? "--align-topic --feedback " : "人工审核意见：")
        + record.note.trim().replace(/\s+/g, " "));
      card.append(node("strong", label), node("p", reasons.join(" ") || "手动加入审核"));
      if (entry.question) card.append(node("div", "阅读主题　" + entry.question));
      card.append(node("div", "正文问题　" + question));
      if (goal) card.append(node("div", goal));
      const evidence = node("details");
      evidence.append(node("summary", "查看提案中的实验和依据"), node("div", entry.text));
      card.append(evidence, note, decision, revise);
      if (goal && entry.question) {
        const panel = node("details");
        panel.open = !!record.draft;
        const editor = node("fieldset");
        const values = [title, question, goal.slice("学习目标　".length)];
        const fields = ["标题","正文问题","学习目标"].map((name,i) => {
          const label = node("label",name);
          const input = node("textarea");
          input.setAttribute("aria-label",name+" "+key);
          input.value = record.draft?.[i] ?? values[i];
          input.rows = 2;
          label.append(input);
          editor.append(label);
          return input;
        });
        const status = node("div");
        const apply = node("button","提交修改并独立复审");
        const reset = node("button","放弃本篇修改");
        apply.type = reset.type = "button";
        const read = () => fields.map(f => f.value.trim());
        const assess = () => {
          const [title,question,goal] = read();
          const invalid = read().some((s,i) => !s || /[\r\n]/.test(s) || [...s].length > [36,60,32][i]) ||
            !/^[^?？]+[?？]$/.test(question);
          apply.disabled = !record.draft || invalid;
          reset.disabled = !record.draft;
          status.textContent = invalid ? "请填单行标题、单个问句及目标，分别不超过 36、60、32 字。" :
            evaluateCopy({title,question,goal}).map(x=>x.reason).join(" ") || "复审通过后生成新提案，原稿保留。";
        };
        const change = () => {
          record.draft = read().some((v,i)=>v!==values[i]) ? fields.map(f=>f.value) : undefined;
          assess();
          update(true);
        };
        fields.forEach(f=>f.oninput=change);
        reset.onclick=()=>{ fields.forEach((f,i)=>f.value=values[i]); change(); };
        apply.onclick=()=>{
          const [title,question,goal]=read();
          submit(key,"--apply-copy "+JSON.stringify({title,question,goal}));
        };
        editor.append(status,apply,reset);
        panel.append(node("summary","直接修改本篇文案"),editor);
        card.append(panel);
        assess();
      }
      list.append(card);
      update(persist);
    };
    if (saved || reasons.length) open(saved ?? { accepted: false, note: "" }, false);
    creators.set(key, () => open({ accepted: false, note: "" }, true));
  }
  add.onclick = () => {
    const key = picker.value;
    if (!cards.has(key)) creators.get(key)?.();
    cards.get(key)?.querySelector("textarea")?.focus();
  };
  const refer = (key: string, reason: string) => {
    if (!cards.has(key)) creators.get(key)?.();
    const card = cards.get(key)!;
    const note = card.querySelector("textarea")!;
    // Keep an earlier human decision and its notes intact.
    if (!note.readOnly && !note.value && reason) {
      note.value = reason;
      note.dispatchEvent(new Event("input"));
    }
    tab?.click();
    note.focus();
  };
  const trial = samples.length ? readerTrial(plan, samples, refer) : undefined;
  const book = /^plan-workflow:code2book_plan:(wf-book_outline-[0-9]+)-/.exec(plan)?.[1];
  const semantic = samples.length && book ? semanticTrial(book, samples, refer) : undefined;
  return { view, trial, semantic, attach(button: HTMLButtonElement) {
    tab = button;
    refresh();
    if ([...records.values()].some(r => !r.accepted)) tab.click();
  } };
}
