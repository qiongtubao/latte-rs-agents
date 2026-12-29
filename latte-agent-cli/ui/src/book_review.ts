import type { ImportTask } from "./api";
import "./book_review.css";

// Review selection is independent of import selection. Books still import whole.
export function bookReview(tasks: ImportTask[], plan: string | undefined, submit: (command: string) => Promise<void>) {
  const book = tasks[0];
  if (tasks.length !== 1 || book.task_type !== "code2book_book") return;
  const id = /^@book-index docs\/books\/([a-z0-9_-]+)\/README\.md(?:\n|$)/.exec(book.description ?? "")?.[1];
  if (!id || !plan?.startsWith("plan-workflow:code2book_plan:" + id + "-")) return;
  const byTask = new Map<ImportTask, string[]>();
  const all = new Set<string>();
  for (const chapter of book.subtasks ?? []) {
    const keys: string[] = [];
    for (const article of chapter.subtasks ?? []) {
      const key = /^\[([a-z0-9_-]+)\] /.exec(article.title)?.[1];
      if (!key || all.has(key) || article.task_type !== "code2book_article") return;
      byTask.set(article, [key]);
      keys.push(key);
      all.add(key);
    }
    if (keys.length) byTask.set(chapter, keys);
  }
  if (!all.size) return;

  const selected = new Set<string>();
  const controls = new Map<HTMLButtonElement, string[]>();
  const panel = document.createElement("section");
  panel.className = "book-review";
  const note = document.createElement("textarea");
  note.className = "plan-import-desc";
  note.rows = 2;
  note.maxLength = 1000;
  note.setAttribute("aria-label", "审核重点");
  note.placeholder = "审核重点（可选），例如核实实验入口、遗漏分支和依赖顺序";
  const help = document.createElement("div");
  help.textContent = "选择章节或文章后可局部复审，受影响的依赖也会复核。通过后生成新提案，原提案保留，不自动导入。";
  const actions = document.createElement("div");
  const button = (text: string) => {
    const el = document.createElement("button");
    el.type = "button";
    el.textContent = text;
    return el;
  };
  const local = button("局部审核优化");
  const global = button("继续全局审核");
  const clear = button("清空选择");
  const status = document.createElement("div");
  status.setAttribute("role", "status");
  actions.append(local, global, clear);
  panel.append(help, note, actions, status);
  let busy = false;
  function refresh() {
    local.textContent = "局部审核优化（" + selected.size + " 篇）";
    local.disabled = clear.disabled = busy || !selected.size;
    global.disabled = note.disabled = busy;
    for (const [el, keys] of controls) {
      el.disabled = busy;
      const count = keys.filter(k => selected.has(k)).length;
      el.textContent = count === keys.length ? "已选 ✓" : el.dataset.label!;
      el.setAttribute("aria-pressed", count === 0 ? "false" : count === keys.length ? "true" : "mixed");
    }
  }
  clear.onclick = () => { selected.clear(); refresh(); };
  refresh();
  return {
    add(task: ImportTask, top: HTMLElement) {
      const keys = byTask.get(task);
      if (!keys) return;
      const el = button(task.task_type === "code2book_chapter" ? "选本章" : "选本篇");
      el.className = "book-review-pick";
      el.dataset.label = el.textContent ?? "";
      el.setAttribute("aria-label", el.textContent + " " + task.title);
      el.setAttribute("aria-pressed", "false");
      controls.set(el, keys);
      el.onclick = () => {
        const remove = keys.every(key => selected.has(key));
        for (const key of keys) remove ? selected.delete(key) : selected.add(key);
        refresh();
      };
      top.append(el);
    },
    mount(box: HTMLElement, importBtn: HTMLButtonElement, cancelBtn: HTMLButtonElement) {
      box.append(panel);
      const start = async (scope: string) => {
        if (busy || importBtn.disabled || !scope) return;
        busy = importBtn.disabled = cancelBtn.disabled = true;
        status.textContent = "正在提交复审…";
        refresh();
        try {
          const focus = note.value.trim().replace(/\s+/g, " ");
          await submit(["/code2book", "--review", id, scope, focus].join(" ").trim());
        } catch (error) {
          status.textContent = "提交失败，请重试。" + String(error);
          busy = importBtn.disabled = cancelBtn.disabled = false;
          refresh();
        }
      };
      local.onclick = () => start([...selected].join(","));
      global.onclick = () => start("*");
    },
  };
}
