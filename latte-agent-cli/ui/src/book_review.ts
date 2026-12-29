import type { ImportTask } from "./api";
import "./book_review.css";
import { bookViews } from "./book_contents";
import { getTransport } from "./transport";

type BranchReport = {
  revision: string;
  articles: {
    key: string;
    title: string;
    path: string;
    report: null | {
      rows: { line: number; test: string; action: string; main: boolean; contrast: boolean }[];
      warnings: string[];
      supplement: string | null;
    };
  }[];
};

// Review selection is independent of import selection. Books still import whole.
export function bookReview(tasks: ImportTask[], plan: string | undefined, submit: (command: string) => Promise<void>) {
  if (!tasks.length || !tasks.every(t => t.task_type === "code2book_book")) return;
  const review = scopedReview(tasks, plan, submit);
  if (review) return review;
  // Older book plans can be previewed even without a reviewable snapshot.
  return {
    add(_task: ImportTask, _row: HTMLElement) {},
    mount(box: HTMLElement) { bookViews(box, tasks, this.add); },
  };
}

function scopedReview(tasks: ImportTask[], plan: string | undefined, submit: (command: string) => Promise<void>) {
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
  function pick(keys: string[], label: string, title: string) {
    const el = button(label);
    el.className = "book-review-pick";
    el.dataset.label = el.textContent ?? "";
    el.setAttribute("aria-label", el.textContent + " " + title);
    el.setAttribute("aria-pressed", "false");
    controls.set(el, keys);
    el.onclick = () => {
      const remove = keys.every(key => selected.has(key));
      for (const key of keys) remove ? selected.delete(key) : selected.add(key);
      refresh();
    };
    return el;
  }
  return {
    add(task: ImportTask, top: HTMLElement) {
      const keys = byTask.get(task);
      if (!keys) return;
      top.append(pick(keys, task.task_type === "code2book_chapter" ? "选本章" : "选本篇", task.title));
    },
    mount(box: HTMLElement, importBtn: HTMLButtonElement, cancelBtn: HTMLButtonElement) {
      box.append(panel);
      const table = document.createElement("section");
      table.className = "book-branches";
      let loaded = false;
      const line = (parent: HTMLElement, text: string) => {
        const div = document.createElement("div");
        div.textContent = text;
        parent.append(div);
      };
      const load = async () => {
        if (loaded) return;
        loaded = true;
        table.textContent = "正在读取固定版本源码…";
        try {
          const data = await getTransport().request<BranchReport>("GET", "/api/books/" + id + "/branches");
          if (data.articles.length !== all.size || data.articles.some(a => !all.has(a.key))) {
            throw Error("篇目已变化，请重新打开提案");
          }
          table.replaceChildren();
          const pending = data.articles.filter(({ report: r }) =>
            r && (r.supplement || r.warnings.length || r.rows.some(row => !row.main && !row.contrast)));
          line(table, data.revision.slice(0, 10) + " · 仅列部分 C 顶层返回、跳转和终止条件。按观测文字匹配名称，含否定句，不代表实测覆盖。");
          if (pending.length) table.append(pick(pending.map(a => a.key), "选待核实篇目（" + pending.length + "）", "有补充实验、缺少提及或前提"));
          for (const { key, title, path, report } of data.articles) {
            const item = document.createElement("article");
            item.append(pick([key], "选本篇", "[" + key + "] " + title), " [" + key + "] " + title);
            table.append(item);
            if (!report) {
              line(item, "无法分析该语言、源码版本或函数");
              continue;
            }
            if (!report.rows.length) line(item, "未识别到支持的出口");
            for (const row of report.rows) {
              const cases = [row.main && "主例", row.contrast && "对照"].filter(Boolean);
              const label = cases.length ? cases.join("、") + "提及" : "待核实 · 未提及";
              line(item, label + " ｜ " + path + ":" + row.line + " " + row.test + " → " + row.action);
            }
            for (const warning of report.warnings) line(item, "待核实 · " + warning);
            if (report.supplement) line(item, "待核实 · " + report.supplement);
          }
          refresh();
        } catch (error) {
          loaded = false;
          table.textContent = "检查失败，再点分支检查表可重试。" + String(error);
        }
      };
      bookViews(box, tasks, this.add, { table, load });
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
