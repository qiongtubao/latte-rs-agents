import type { ImportTask } from "./api";
import { readingEntry } from "./book_contents";

export type Supplement = { symbol: string; path: string; code: string };

export type Trace = {
  symbol: string;
  excerpt: string | null;
  calls: { symbol: string; line: number }[];
};

export function readingGaps(entries: Map<string, { chapter: number; task: ImportTask }>) {
  const groups: { chapter: number; question: string; gap: string; answer: string; keys: string[] }[] = [];
  let previous = "";
  for (const [key, { chapter, task }] of entries) {
    const { gap, question, kind } = readingEntry(task);
    const id = JSON.stringify([chapter, kind, question, gap]);
    if (gap && question) {
      if (id !== previous) {
        const text = gap.slice("待补证　".length);
        const split = gap.startsWith("已补证　") ? text.lastIndexOf("　") : -1;
        groups.push({ chapter, question, gap: split < 0 ? text : text.slice(0, split),
          answer: split < 0 ? "" : text.slice(split + 1), keys: [] });
      }
      groups[groups.length - 1].keys.push(key);
    }
    previous = id;
  }
  return groups;
}

export function renderGaps(view: HTMLElement, groups: ReturnType<typeof readingGaps>,
  data: { revision: string; articles: { key: string; path: string; title: string; trace?: Trace | null; supplements?: Supplement[] }[] },
  pick: (keys: string[], label: string, title: string) => HTMLButtonElement,
  focus: (keys: string[], gap: string) => HTMLButtonElement,
  update: (keys: string[], command: string) => void) {
  const byKey = new Map(data.articles.map(a => [a.key, a]));
  const answered = groups.filter(g => g.answer).length;
  view.textContent = "待补证 " + (groups.length - answered) + " · 已补证 " + answered + " · " + data.revision.slice(0, 10)
    + " · 仅按 C 引文中的同名调用查找线索，不能证明实际调用或问题已解决。主引文最多显示 48 行、4096 字符。补充引文来自已保存的审核记录，仍需判断是否足够。";
  for (const { chapter, question, gap, answer, keys } of groups) {
    const item = document.createElement("article");
    const title = document.createElement("strong");
    title.textContent = gap;
    const topic = document.createElement("div");
    topic.textContent = "第 " + chapter + " 章 · " + question;
    item.append(title, topic);
    const action = document.createElement("button");
    action.type = "button";
    if (answer) {
      const result = document.createElement("p");
      result.className = "answered";
      result.textContent = "已补证　" + answer;
      action.textContent = "重新打开并复审";
      action.onclick = () => update(keys, "--reopen-gap");
      item.append(result, action);
    } else {
      const editor = document.createElement("details");
      editor.className = "gap-answer";
      const head = document.createElement("summary");
      head.textContent = "提交答案核销";
      const hint = document.createElement("p");
      hint.textContent = "仅复审本主题及受影响的依赖。审核须引用本篇源码，证据不足时原问题保留。";
      const input = document.createElement("input");
      input.setAttribute("aria-label", "补证答案 " + gap);
      input.placeholder = "用 6 至 160 字回答，不能只重复问题";
      action.textContent = "提交答案并复审";
      action.disabled = true;
      input.oninput = () => {
        const text = input.value.trim();
        action.disabled = [...text].length < 6 || [...text].length > 160
          || /[?？　<>`]/.test(text) || !/[一-鿿]/.test(text);
      };
      action.onclick = () => update(keys, "--resolve-gap " + input.value.trim());
      editor.append(head, hint, input, action);
      const auto = document.createElement("button");
      auto.type = "button";
      auto.className = "gap-auto";
      auto.textContent = "自动补证并复审";
      auto.onclick = () => update(keys, "--auto-gap");
      const help = document.createElement("div");
      help.textContent = "从本篇引文出发，在固定版本中查找相关的 C 函数实现。独立复审通过后生成新提案，依据不足时保留原问题。";
      item.append(focus(keys, gap), auto, help, editor);
    }
    for (const key of keys) {
      const a = byKey.get(key)!;
      const details = document.createElement("details");
      const summary = document.createElement("summary");
      summary.textContent = "[" + key + "] " + a.title + " · " + a.path;
      const code = document.createElement("code");
      code.textContent = a.trace?.excerpt || "当前引文无法提取，请核对原始材料。";
      details.append(summary, code);
      item.append(details);
      for (const extra of a.supplements ?? []) {
        const panel = document.createElement("details");
        panel.className = "gap-supplement";
        const heading = document.createElement("summary");
        heading.textContent = "补充引文 · " + extra.symbol + " · " + extra.path;
        const snippet = document.createElement("code");
        snippet.textContent = extra.code;
        panel.append(heading, snippet);
        item.append(panel);
      }
      if (!a.trace) continue;
      for (const other of data.articles) {
        if (!other.trace || keys.includes(other.key)) continue;
        const out = a.trace.calls.find(c => c.symbol === other.trace!.symbol);
        const incoming = other.trace.calls.find(c => c.symbol === a.trace!.symbol);
        const call = out ?? incoming;
        if (!call || !Number.isSafeInteger(call.line) || call.line < 1) continue;
        const row = document.createElement("div");
        row.textContent = (out ? key : other.key) + " 第 " + call.line + " 行出现 " + call.symbol
          + "(…) → [" + (out ? other.key : key) + "]　" + other.title;
        row.append(pick([other.key], "选关联篇", other.title));
        item.append(row);
      }
    }
    view.append(item);
  }
}
