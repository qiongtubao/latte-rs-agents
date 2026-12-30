import type { ImportTask } from "./api";

type AddSelection = (task: ImportTask, row: HTMLElement) => void;

function element<K extends keyof HTMLElementTagNameMap>(tag: K, text = "") {
  const node = document.createElement(tag);
  node.textContent = text;
  return node;
}

function description(task: ImportTask) {
  const text = (task.description ?? "").replace(/^@book-(?:index|article) [^\n]*(?:\n|$)/, "").trim();
  // Decode the escaped code in plan text once, keeping it in a text node.
  return text.replaceAll("&lt;", "<").replaceAll("&gt;", ">").replaceAll("&quot;", '"')
    .replaceAll("&#39;", "'").replaceAll("&amp;", "&");
}

// Reader headings accompany the individual tasks in the proposal. Older
// proposals have just the question and experiment, and keep their flat view.
export function readingEntry(article: ImportTask) {
  const text = description(article);
  const lines = text.split("\n");
  const topic = /^(阅读主题|旁读)　(.+)$/.exec(lines[1] ?? "");
  if (!article.description?.startsWith("@book-article ") || !topic) return { text };
  const gap = /^(待补证|已补证)　/.test(lines[2] ?? "") ? lines[2] : "";
  lines.splice(1, gap ? 2 : 1);
  return { text: lines.join("\n"), kind: topic[1], question: topic[2], gap };
}

type AlignArticle = (article: ImportTask) => void;
type RenameTopic = (members: ImportTask[], question: string, refocus?: boolean) => void;

function topicEditor(question: string, members: ImportTask[], rename: RenameTopic) {
  const panel = element("details");
  panel.className = "topic-editor";
  const input = element("input");
  input.setAttribute("aria-label", "新阅读主题");
  input.value = question;
  const submit = element("button", "修改主题并复审");
  submit.type = "button";
  const revise = element("button");
  revise.type = "button";
  revise.className = "refocus-topic";
  const canInfer = members.length === 1 && !readingEntry(members[0]).gap;
  const canRevise = members.length <= 3 && members.every(a =>
    readingEntry(a).text.split("\n").some(line => line.startsWith("学习目标　")));
  const hint = element("p", "仅复审本主题下的篇目及受影响的依赖。保留原提案和待补证问题，不使用下方的选择与审核重点。");
  const check = () => {
    const value = input.value.trim();
    const valid = /^[^?？]+[?？]$/.test(value) && [...value].length <= 36;
    submit.disabled = value === question || !valid;
    revise.textContent = value === question && canInfer ? "从源码重新提炼主题与文案" : "按新主题同步修订文案";
    revise.disabled = value === question ? !canInfer : !valid;
    input.setAttribute("aria-invalid", String(!valid));
    feedback.textContent = valid ? "" : "请用 36 字以内的单个问句，以问号结尾。";
  };
  const feedback = element("p");
  feedback.setAttribute("role", "status");
  input.oninput = check;
  submit.onclick = () => rename(members, input.value.trim());
  panel.append(element("summary", "编辑阅读主题"), hint, input, feedback, submit);
  if (canRevise) {
    revise.onclick = () => rename(members, input.value.trim() === question ? "" : input.value.trim(), true);
    panel.append(revise, element("p", (canInfer ? "不改输入框可从实验和源码重新提炼主题。" : "") +
      "同步修订将逐篇重写标题、正文问题和学习目标，保留实验和引文。"));
  }
  check();
  return panel;
}

function contents(books: ImportTask[], add: AddSelection, rename?: RenameTopic, align?: AlignArticle) {
  const view = element("section");
  view.className = "book-contents";
  view.setAttribute("aria-label", "书目录");
  for (const book of books) {
    const chapters = book.subtasks ?? [];
    const heading = element("header");
    const fold = element("button", "全部折叠");
    fold.type = "button";
    heading.append(element("h2", book.title), fold);
    view.append(heading);
    if (description(book)) view.append(element("p", description(book)));
    const sections: HTMLDetailsElement[] = [];
    const update = () => {
      fold.textContent = sections.some(s => s.open) ? "全部折叠" : "全部展开";
    };
    fold.hidden = !chapters.length;
    fold.onclick = () => {
      const expand = !sections.some(s => s.open);
      for (const section of sections) section.open = expand;
      update();
    };
    chapters.forEach((chapter, i) => {
      const section = element("details");
      section.open = true;
      sections.push(section);
      section.ontoggle = update;
      const title = chapter.title.replace(/^\[章 [^\]]+\]\s*/, "")
        .replace(/^第[一二三四五六七八九十百零〇0-9]+章[：:、\s]+/, "");
      const row = element("div");
      const summary = element("summary");
      summary.append(element("span", "第 " + (i + 1) + " 章"), title);
      section.append(summary);
      row.append(section);
      add(chapter, row);
      if (description(chapter)) section.append(element("p", description(chapter)));
      const editors: { head: HTMLElement; question: string; members: ImportTask[] }[] = [];
      let group: HTMLDetailsElement | undefined;
      let members: ImportTask[] = [];
      let previous = "";
      let number = 0;
      for (const [j, article] of (chapter.subtasks ?? []).entries()) {
        const entry = element("div");
        const label = article.title.replace(/^\[[a-z0-9_-]+\]\s*/, "");
        const { text, kind, question, gap } = readingEntry(article);
        const key = JSON.stringify([kind, question, gap]);
        if (key !== previous) {
          previous = key;
          group = undefined;
          if (question) {
            group = element("details");
            group.className = "reading-topic";
            const head = element("summary");
            head.append(element("span", kind === "旁读" ? kind : (i + 1) + "." + (++number)), question);
            if (gap) {
              const label = element("small", gap);
              if (gap.startsWith("已补证　")) label.className = "answered";
              head.append(label);
            }
            members = [];
            group.append(head);
            editors.push({ head, question, members });
            section.append(group);
          }
        }
        if (group) members.push(article);
        const item = element(text ? "details" : "div");
        const name = element(text ? "summary" : "div");
        name.append(element("span", group ? "任务 " + (j + 1) : (i + 1) + "." + (j + 1)), label);
        item.append(name);
        if (text) item.append(element("p", text));
        if (group && align && text.split("\n").some(line => line.startsWith("学习目标　"))) {
          const action = element("button", "按阅读主题修订本篇");
          action.type = "button";
          action.className = "align-article";
          action.onclick = () => align(article);
          item.append(action, element("small", "仅调整标题、正文问题和学习目标。复审通过后生成新提案。"));
        }
        entry.append(item);
        add(article, entry);
        (group ?? section).append(entry);
      }
      // Decide which actions are available only after collecting the entire group.
      if (rename) for (const editor of editors) {
        editor.head.after(topicEditor(editor.question, editor.members, rename));
      }
      view.append(row);
    });
  }
  return view;
}

// Keep the original inputs mounted. Only the task list owns import state.
export function bookViews(box: HTMLElement, books: ImportTask[], add: AddSelection,
  branches?: { human?: { semantic?: { view: HTMLElement; load: () => void }; trial?: HTMLElement; view: HTMLElement; attach: (button: HTMLButtonElement) => void }; consistency?: HTMLElement; align?: AlignArticle; rename?: RenameTopic; table: HTMLElement; gaps?: HTMLElement; paths: HTMLElement; load: () => void }) {
  const list = box.querySelector<HTMLElement>(".plan-import-list")!;
  const bar = element("div");
  bar.className = "book-views";
  bar.setAttribute("role", "group");
  bar.setAttribute("aria-label", "预览方式");
  list.before(bar);
  const views = new Map<HTMLButtonElement, HTMLElement>();
  const register = (title: string, view: HTMLElement) => {
    const tab = element("button", title);
    tab.type = "button";
    tab.setAttribute("aria-pressed", String(view === list));
    if (view !== list) {
      view.hidden = true;
      list.after(view);
    }
    views.set(tab, view);
    bar.append(tab);
    tab.onclick = () => {
      for (const [button, panel] of views) {
        button.setAttribute("aria-pressed", String(tab === button));
        if (panel === list) panel.style.display = view === list ? "" : "none";
        else panel.hidden = panel !== view;
      }
      if (branches?.human?.semantic?.view === view) branches.human.semantic.load();
      if (branches && (view === branches.table || view === branches.paths || view === branches.gaps || view === branches.consistency)) branches.load();
    };
    return tab;
  };
  register("任务列表", list);
  register("书目录", contents(books, add, branches?.rename, branches?.align));
  if (branches) {
    register("分支检查表", branches.table);
    register("跨章连读", branches.paths);
    if (branches.gaps) register("待补证", branches.gaps);
    if (branches.consistency) register("目录检查", branches.consistency);
    if (branches.human?.trial) register("独立试读", branches.human.trial);
    if (branches.human?.semantic) register("模型试读", branches.human.semantic.view);
    if (branches.human) branches.human.attach(register("人工审核", branches.human.view));
  }
}
