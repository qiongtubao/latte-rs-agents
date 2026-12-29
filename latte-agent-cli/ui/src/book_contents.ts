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

function contents(books: ImportTask[], add: AddSelection) {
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
      const title = chapter.title.replace(/^\[章 [^\]]+\]\s*/, "");
      const row = element("div");
      const summary = element("summary");
      summary.append(element("span", "第 " + (i + 1) + " 章"), title);
      section.append(summary);
      row.append(section);
      add(chapter, row);
      if (description(chapter)) section.append(element("p", description(chapter)));
      for (const [j, article] of (chapter.subtasks ?? []).entries()) {
        const entry = element("div");
        const label = article.title.replace(/^\[[a-z0-9_-]+\]\s*/, "");
        const text = description(article);
        const item = element(text ? "details" : "div");
        const name = element(text ? "summary" : "div");
        name.append(element("span", (i + 1) + "." + (j + 1)), label);
        item.append(name);
        if (text) item.append(element("p", text));
        entry.append(item);
        add(article, entry);
        section.append(entry);
      }
      view.append(row);
    });
  }
  return view;
}

// Keep the original inputs mounted. Only the task list owns import state.
export function bookViews(box: HTMLElement, books: ImportTask[], add: AddSelection,
  branches?: { table: HTMLElement; load: () => void }) {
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
      if (branches && view === branches.table) branches.load();
    };
  };
  register("任务列表", list);
  register("书目录", contents(books, add));
  if (branches) register("分支检查表", branches.table);
}
