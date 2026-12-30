import { recoveryPanel } from "./book_recovery";
import { humanReview } from "./book_human_review";
import { showConsistency, type ConsistencyScan } from "./book_consistency";
import { readingGaps, renderGaps, type Supplement, type Trace } from "./book_gaps";
import type { ImportTask } from "./api";
import "./book_review.css";
import { bookViews } from "./book_contents";
import { getTransport } from "./transport";

type BranchReport = {
  revision: string;
  consistency?: ConsistencyScan;
  paths?: { from: string; to: string; path: string; jump: number; label: number; guard?: string | null }[];
  articles: {
    key: string;
    title: string;
    path: string;
    trace?: Trace | null;
    supplements?: Supplement[];
    report: null | {
      rows: { line: number; test: string; action: string; main: boolean; contrast: boolean }[];
      short_circuit?: { left: number; right: number; operator: "&&" | "||" }[];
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
  const entries = new Map<string, { chapter: number; task: ImportTask }>();
  for (const [index, chapter] of (book.subtasks ?? []).entries()) {
    const keys: string[] = [];
    for (const article of chapter.subtasks ?? []) {
      const key = /^\[([a-z0-9_-]+)\] /.exec(article.title)?.[1];
      if (!key || all.has(key) || article.task_type !== "code2book_article") return;
      byTask.set(article, [key]);
      entries.set(key, { chapter: index + 1, task: article });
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
      const paths = document.createElement("section");
      paths.className = "book-branches book-reading-paths";
      paths.setAttribute("aria-label", "跨章连读");
      const consistency = document.createElement("section");
      consistency.className = "book-branches book-consistency";
      consistency.setAttribute("aria-label", "目录检查");
      const groups = readingGaps(entries);
      const gaps = groups.length ? document.createElement("section") : undefined;
      if (gaps) {
        gaps.className = "book-branches book-gaps";
        gaps.setAttribute("aria-label", "待补证");
      }
      const focusGap = (keys: string[], gap: string) => {
        const el = button("选本主题并填入审核重点");
        el.onclick = () => {
          if (busy) return;
          const text = "请根据当前引文核对基础问题「" + gap + "」。指出能回答的部分及依据，证据不足时保留问题，不推测。";
          if (!note.value.includes(text)) {
            const next = [note.value, text].filter(Boolean).join("\n");
            if (next.length > note.maxLength) {
              status.textContent = "审核重点过长，请先精简后再添加。";
              return;
            }
            note.value = next;
          }
          for (const key of keys) selected.add(key);
          status.textContent = "已加入本主题，请确认审核重点和选中篇目，再提交局部审核。";
          refresh();
        };
        return el;
      };
      let loaded = false;
      const line = (parent: HTMLElement, text: string) => {
        const div = document.createElement("div");
        div.textContent = text;
        parent.append(div);
      };
      const load = async () => {
        if (loaded) return;
        loaded = true;
        consistency.textContent = paths.textContent = table.textContent = "正在读取固定版本源码…";
        if (gaps) gaps.textContent = paths.textContent;
        try {
          const data = await getTransport().request<BranchReport>("GET", "/api/books/" + id + "/branches");
          if (data.articles.length !== all.size || new Set(data.articles.map(a => a.key)).size !== all.size || data.articles.some(a => !all.has(a.key))) {
            throw Error("篇目已变化，请重新打开提案");
          }
          const pairs = new Map<string, { from: string; to: string; refs: Map<string, string | null> }>();
          for (const { from, to, path, jump, label, guard } of data.paths ?? []) {
            if (!entries.has(from) || !entries.has(to) || entries.get(from)!.chapter === entries.get(to)!.chapter
              || !Number.isSafeInteger(jump) || jump < 1 || !Number.isSafeInteger(label) || label < 1) {
              throw Error("连读篇目或源码行号无效");
            }
            const id = from + "/" + to;
            const pair = pairs.get(id) ?? { from, to, refs: new Map<string, string | null>() };
            pair.refs.set(path + " · 第 " + jump + " 行 → 第 " + label + " 行", guard ?? null);
            pairs.set(id, pair);
          }
          showConsistency(consistency, data.consistency, entries, pick, key => start(key, "--align-topic"));
          if (gaps) renderGaps(gaps, groups, data, pick, focusGap, (keys, command) => start(keys.join(","), command));
          paths.replaceChildren();
          line(paths, pairs.size
            ? "先看分支，再看处理结果。篇名概括整篇，展开源码可核对具体条件。下列 " + pairs.size + " 组均为函数内直接跳转，连读不改变写作依赖。"
            : "未找到能从固定版本源码确认的跨章跳转。当前仅检查 C 函数内有明确返回语句的直接跳转。");
          for (const { from, to, refs } of pairs.values()) {
            const item = document.createElement("article");
            const titles: string[] = [];
            for (const key of [from, to]) {
              const { chapter, task } = entries.get(key)!;
              const title = task.title.replace(/^\[[^\]]+\] /, "");
              titles.push(title);
              const row = document.createElement("details");
              const head = document.createElement("summary");
              head.textContent = (key === from ? "分支所在篇" : "处理结果") + " · 第 " + chapter + " 章　" + title;
              row.append(head);
              const question = task.description?.split("\n")[1];
              if (question) line(row, question);
              row.append(pick([key], "选本篇", title));
              item.append(row);
            }
            for (const [ref, guard] of refs) {
              if (!guard) { line(item, ref); continue; }
              const source = document.createElement("details");
              const head = document.createElement("summary");
              head.textContent = ref;
              const code = document.createElement("code");
              code.textContent = guard;
              source.append(head, code);
              item.append(source);
            }
            item.append(pick([from, to], "选这两篇", titles.join(" → ")));
            paths.append(item);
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
            for (const { left, right, operator } of report.short_circuit ?? []) {
              if (!["&&", "||"].includes(operator) || !Number.isSafeInteger(left)
                || !Number.isSafeInteger(right) || left < 1 || right <= left) continue;
              const demo = document.createElement("section");
              demo.className = "book-short-circuit";
              const heading = document.createElement("strong");
              heading.textContent = "短路求值 · " + (operator === "||" ? "逻辑或 ||" : "逻辑与 &&");
              const yes = button("左侧为真");
              const no = button("左侧为假");
              const result = document.createElement("div");
              result.setAttribute("aria-live", "polite");
              const show = (truth: boolean) => {
                yes.setAttribute("aria-pressed", String(truth));
                no.setAttribute("aria-pressed", String(!truth));
                const evaluate = operator === "&&" ? truth : !truth;
                result.textContent = "假设第 " + left + " 行为" + (truth ? "真" : "假") + "，"
                  + (evaluate ? "继续求值第 " + right + " 行，结果取决于右侧。"
                    : "跳过第 " + right + " 行，表达式已确定为" + (truth ? "真" : "假") + "。");
              };
              yes.onclick = () => show(true);
              no.onclick = () => show(false);
              show(false);
              demo.append(heading, yes, no, result);
              item.append(demo);
            }
            for (const warning of report.warnings) line(item, "待核实 · " + warning);
            if (report.supplement) line(item, "待核实 · " + report.supplement);
          }
          refresh();
        } catch (error) {
          loaded = false;
          consistency.textContent = paths.textContent = table.textContent = "检查失败，重新点击当前标签可重试。" + String(error);
          if (gaps) gaps.textContent = paths.textContent;
        }
      };
      let pending = false;
      const start = async (scope: string, command?: string) => {
        if (busy || (importBtn.disabled && !pending) || !scope) return;
        busy = importBtn.disabled = cancelBtn.disabled = true;
        status.textContent = "正在提交复审…";
        refresh();
        try {
          const focus = command ?? note.value.trim().replace(/\s+/g, " ");
          await submit(["/code2book", "--review", id, scope, focus].join(" ").trim());
        } catch (error) {
          status.textContent = "提交失败，请重试。" + String(error);
          busy = cancelBtn.disabled = false;
          importBtn.disabled = pending;
          refresh();
        }
      };
      const human = humanReview(plan!, entries, start, blocked => {
        if (!busy && !pending && importBtn.disabled) return; // Import already in flight.
        pending = blocked;
        importBtn.disabled = busy || blocked;
        importBtn.title = blocked ? "请先处理人工审核中的待确认篇目" : "";
      });
      const recovery = document.createElement("details");
      const summary = document.createElement("summary");
      summary.textContent = "从失败记录恢复文案";
      recovery.append(summary, recoveryPanel("", async command => {
        if (busy || (importBtn.disabled && !pending)) throw Error("正在提交，请稍候");
        busy = importBtn.disabled = cancelBtn.disabled = true;
        refresh();
        try { await submit(command); }
        catch (error) {
          busy = cancelBtn.disabled = false;
          importBtn.disabled = pending;
          refresh();
          throw error;
        }
      }, id));
      human.view.append(recovery);
      bookViews(box, tasks, this.add, {
        table, paths, gaps, consistency, load, human,
        align: article => {
          const key = byTask.get(article)?.[0];
          if (key) void start(key, "--align-topic");
        },
        rename: (members, question, refocus) => {
          const keys = members.flatMap(task => byTask.get(task) ?? []);
          const command = refocus ? "--refocus" : "--topic";
          if (keys.length === members.length) void start(keys.join(","), [command, question].join(" ").trim());
        },
      });
      local.onclick = () => start([...selected].join(","));
      global.onclick = () => start("*");
    },
  };
}
