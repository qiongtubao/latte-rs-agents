import type { ImportTask } from "./api";
import { readingEntry } from "./book_contents";

export type Trace = {
  symbol: string;
  excerpt: string | null;
  calls: { symbol: string; line: number }[];
};

export function readingGaps(entries: Map<string, { chapter: number; task: ImportTask }>) {
  const groups: { chapter: number; question: string; gap: string; keys: string[] }[] = [];
  let previous = "";
  for (const [key, { chapter, task }] of entries) {
    const { gap, question, kind } = readingEntry(task);
    const id = JSON.stringify([chapter, kind, question, gap]);
    if (gap && question) {
      if (id !== previous) groups.push({ chapter, question, gap: gap.slice("待补证　".length), keys: [] });
      groups[groups.length - 1].keys.push(key);
    }
    previous = id;
  }
  return groups;
}

export function renderGaps(view: HTMLElement, groups: ReturnType<typeof readingGaps>,
  data: { revision: string; articles: { key: string; path: string; title: string; trace?: Trace | null }[] },
  pick: (keys: string[], label: string, title: string) => HTMLButtonElement,
  focus: (keys: string[], gap: string) => HTMLButtonElement) {
  const byKey = new Map(data.articles.map(a => [a.key, a]));
  view.textContent = groups.length + " 个基础问题 · " + data.revision.slice(0, 10)
    + " · 仅按 C 引文中的同名调用查找线索，不能证明实际调用或问题已解决。源码最多显示 48 行、4096 字符。";
  for (const { chapter, question, gap, keys } of groups) {
    const item = document.createElement("article");
    const title = document.createElement("strong");
    title.textContent = gap;
    const topic = document.createElement("div");
    topic.textContent = "第 " + chapter + " 章 · " + question;
    item.append(title, topic, focus(keys, gap));
    for (const key of keys) {
      const a = byKey.get(key)!;
      const details = document.createElement("details");
      const summary = document.createElement("summary");
      summary.textContent = "[" + key + "] " + a.title + " · " + a.path;
      const code = document.createElement("code");
      code.textContent = a.trace?.excerpt || "当前引文无法提取，请核对原始材料。";
      details.append(summary, code);
      item.append(details);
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
