import type { ImportTask } from "./api";

export type ConsistencyScan = {
  checked: number;
  skipped: number;
  findings: {
    key: string;
    topic: string;
    question: string;
    goal: string;
    focus: string[];
    wording: string[];
  }[];
};

export function showConsistency(view: HTMLElement, scan: ConsistencyScan | undefined,
  entries: Map<string, { chapter: number; task: ImportTask }>,
  pick: (keys: string[], label: string, title: string) => HTMLButtonElement,
  align: (scope: string) => void) {
  view.replaceChildren();
  if (!scan) {
    view.textContent = "当前服务未提供目录检查结果。";
    return;
  }
  const { checked, skipped, findings } = scan;
  if (![checked, skipped].every(n => Number.isSafeInteger(n) && n >= 0)
      || checked + skipped !== entries.size || findings.length > checked
      || new Set(findings.map(f => f.key)).size !== findings.length
      || findings.some(f => !entries.has(f.key))) {
    view.textContent = "检查结果与提案不一致，请重新打开提案。";
    return;
  }
  const line = (parent: HTMLElement, text: string) => {
    const row = document.createElement("div");
    row.textContent = text;
    parent.append(row);
  };
  const focus = findings.filter(f => f.focus.length);
  const title = document.createElement("strong");
  title.textContent = "已检查 " + checked + " 篇 · " + focus.length + " 篇需核对主题 · "
    + (findings.length - focus.length) + " 篇仅有措辞建议";
  view.append(title);
  if (skipped) line(view, skipped + " 篇缺少阅读主题或学习目标，已跳过。");
  line(view, "按文案规则筛查，不代表源码审核结论。勾选最多 3 篇，按目录顺序逐篇起草，合并复审。缺少依据时整批保留原提案。");
  if (focus.length) view.append(pick(focus.map(f => f.key), "选需核对主题的篇目", "主题与文章表述可能不一致"));
  const choices = new Map<string, HTMLInputElement>();
  const batch = document.createElement("button");
  batch.type = "button";
  batch.className = "align-batch";
  const selected = () => [...choices].filter(([, box]) => box.checked).map(([key]) => key);
  const refresh = () => {
    const n = selected().length;
    batch.disabled = !n;
    batch.textContent = "修订选中文案（" + n + "/3）";
    for (const box of choices.values()) box.disabled = !box.checked && n >= 3;
  };
  batch.onclick = () => align(selected().join(","));
  for (const f of findings) {
    const { chapter, task } = entries.get(f.key)!;
    const card = document.createElement("article");
    const head = document.createElement("strong");
    head.textContent = "第 " + chapter + " 章 · " + task.title;
    if (findings.length > 1) {
      const label = document.createElement("label");
      const box = document.createElement("input");
      box.type = "checkbox";
      box.onclick = refresh;
      choices.set(f.key, box);
      label.append(box, head);
      card.append(label);
    } else card.append(head);
    line(card, "阅读主题　" + f.topic);
    line(card, "正文问题　" + f.question);
    line(card, "学习目标　" + f.goal);
    for (const [label, reasons] of [["核对主题", f.focus], ["措辞建议", f.wording]] as const) {
      if (!reasons.length) continue;
      const section = document.createElement("p");
      section.textContent = label;
      for (const reason of reasons) {
        const row = document.createElement("span");
        row.textContent = reason;
        section.append(row);
      }
      card.append(section);
    }
    const action = document.createElement("button");
    action.type = "button";
    action.className = "align-article";
    action.textContent = "按阅读主题修订本篇";
    action.onclick = () => align(f.key);
    card.append(action, pick([f.key], "选本篇", task.title));
    view.append(card);
  }
  if (choices.size) {
    refresh();
    view.append(batch);
  }
}
