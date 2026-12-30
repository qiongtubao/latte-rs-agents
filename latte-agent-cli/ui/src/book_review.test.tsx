import { expect, it, vi } from "vitest";
import { getTransport } from "./transport";
import { bookReview } from "./book_review";

it("旧提案按需检查，失败可重试，待核实选择同步到任务列表", async () => {
  const request = vi.spyOn(getTransport(), "request").mockRejectedValueOnce(Error("忙"))
    .mockResolvedValueOnce({ revision: "abc", articles: [
      { key: "a", report: null },
      { key: "b", report: { warnings: [], rows: [{ line: 42, action: "return plain(…)" }] } },
    ] });
  try {
    const articles = ["a", "b"].map(key => ({ title: "[" + key + "] x", task_type: "code2book_article" }));
    const submit = vi.fn().mockResolvedValue(undefined);
    const review = bookReview([{ title: "book", task_type: "code2book_book",
      description: "@book-index docs/books/book1/README.md",
      subtasks: [{ title: "chapter", subtasks: articles }] }],
      "plan-workflow:code2book_plan:book1-1", submit)!;
    const box = document.createElement("div");
    box.innerHTML = '<div class="plan-import-list"></div>';
    const list = box.firstElementChild as HTMLElement;
    review.add(articles[1], list);
    review.mount(box, document.createElement("button"), document.createElement("button"));
    const [local] = box.querySelectorAll<HTMLButtonElement>(".book-review button");
    const [tasks, , toggle] = box.querySelectorAll<HTMLButtonElement>(".book-views button");
    expect(request).not.toHaveBeenCalled();
    toggle.click();
    await vi.waitFor(() => expect(box.textContent).toContain("检查失败"));
    tasks.click();
    toggle.click();
    await vi.waitFor(() => expect(box.textContent).toContain("return plain"));
    expect(request).toHaveBeenLastCalledWith("GET", "/api/books/book1/branches");
    box.querySelector<HTMLButtonElement>(".book-branches > button")!.click();
    tasks.click();
    expect(list.style.display).toBe("");
    expect(list.firstElementChild?.getAttribute("aria-pressed")).toBe("true");
    local.click();
    expect(submit).toHaveBeenCalledWith("/code2book --review book1 b");
  } finally {
    request.mockRestore();
  }
});

it("目录保留原顺序和折叠状态，与任务列表共享复审选择和输入", () => {
  const article = { title: "[lesson-9] 溢出处理", task_type: "code2book_article",
    description: "@book-article book1/ch-1/lesson-9\n何时返回？\n检查 &lt;size&gt;。" };
  const chapter = { title: "[章 ch-1] 分配", task_type: "code2book_chapter", subtasks: [article] };
  const review = bookReview([{ title: "读源码", task_type: "code2book_book",
    description: "@book-index docs/books/book1/README.md\n阅读目标", subtasks: [chapter] }],
    "plan-workflow:code2book_plan:book1-1", vi.fn())!;
  const box = document.createElement("div");
  box.innerHTML = '<div class="plan-import-list"><input type="checkbox"></div>';
  const list = box.firstElementChild as HTMLElement;
  review.add(article, list);
  review.mount(box, document.createElement("button"), document.createElement("button"));
  const [tasks, contents] = box.querySelectorAll<HTMLButtonElement>(".book-views button");
  const toc = box.querySelector<HTMLElement>(".book-contents")!;
  expect(toc.hidden).toBe(true);
  contents.click();
  expect(toc.hidden).toBe(false);
  expect(toc.textContent).toContain("阅读目标");
  expect(toc.textContent).toContain("检查 <size>");
  expect(toc.textContent).not.toMatch(/@book|lesson-9|ch-1/);
  expect(toc.querySelector("details details span")?.textContent).toBe("1.1");
  toc.querySelector<HTMLButtonElement>(".book-review-pick")!.click();
  box.querySelector("textarea")!.value = "核对";
  const fold = toc.querySelector("button")!;
  fold.click();
  tasks.click();
  expect(list.querySelector("button")?.getAttribute("aria-pressed")).toBe("true");
  expect(list.querySelector("input")!.checked).toBe(false);
  contents.click();
  expect(toc.querySelector("details")!.open).toBe(false);
  expect(box.querySelector("textarea")!.value).toBe("核对");
  fold.click();
  expect(toc.querySelector("details")!.open).toBe(true);
});

it("阅读主题合并相邻任务，旁读和待补证保持可见，复审仍定位到原篇", () => {
  const articles = ["阅读主题　怎样取内存？\n待补证　为什么可以复用？",
    "阅读主题　怎样取内存？\n待补证　为什么可以复用？", "旁读　谁在记账？"]
    .map((heading, i) => ({ title: "[p" + i + "] 申请" + i, task_type: "code2book_article",
      description: "@book-article book1/ch-1/p" + i + "\n具体问题？\n" + heading + "\n核验输入。" }));
  const submit = vi.fn().mockResolvedValue(undefined);
  const review = bookReview([{ title: "读源码", task_type: "code2book_book",
    description: "@book-index docs/books/book1/README.md",
    subtasks: [{ title: "[章 ch-1] 第一章：分配", task_type: "code2book_chapter", subtasks: articles }] }],
    "plan-workflow:code2book_plan:book1-1", submit)!;
  const box = document.createElement("div");
  box.innerHTML = '<div class="plan-import-list"></div>';
  review.mount(box, document.createElement("button"), document.createElement("button"));
  box.querySelectorAll<HTMLButtonElement>(".book-views button")[1].click();
  const topics = box.querySelectorAll<HTMLDetailsElement>(".reading-topic");
  expect(topics).toHaveLength(2);
  expect(topics[0].open).toBe(false);
  expect(topics[0].querySelector("summary")?.textContent).toContain("待补证　为什么可以复用？");
  expect(topics[0].querySelectorAll("small")).toHaveLength(1);
  expect(topics[1].querySelector("summary")?.textContent).toContain("旁读");
  expect(box.querySelector(".book-contents")?.textContent).not.toContain("第一章：");
  topics[0].open = true;
  topics[0].querySelectorAll<HTMLButtonElement>(".book-review-pick")[1].click();
  box.querySelector<HTMLButtonElement>(".book-review button")!.click();
  expect(submit).toHaveBeenCalledWith("/code2book --review book1 p1");
});

it("跨章连读合并相同篇目，保留各跳转行并只复审对应两篇", async () => {
  const request = vi.spyOn(getTransport(), "request").mockResolvedValue({
    revision: "abc", articles: ["a", "b", "c"].map(key => ({ key, report: null })),
    paths: [4, 6].map(jump => ({ from: "a", to: "c", path: "x.c", jump, label: 10, guard: "if (i < n)" })),
  });
  try {
    const articles = ["a", "b", "c"].map(key => ({ title: "[" + key + "] x", task_type: "code2book_article" }));
    const submit = vi.fn().mockResolvedValue(undefined);
    const review = bookReview([{ title: "book", task_type: "code2book_book",
      description: "@book-index docs/books/book1/README.md",
      subtasks: articles.map(a => ({ title: "chapter", subtasks: [a] })) }],
      "plan-workflow:code2book_plan:book1-1", submit)!;
    const box = document.createElement("div");
    box.innerHTML = '<div class="plan-import-list"></div>';
    review.mount(box, document.createElement("button"), document.createElement("button"));
    const [, toc, branches, paths] = box.querySelectorAll<HTMLButtonElement>(".book-views button");
    paths.click();
    await vi.waitFor(() => expect(box.querySelectorAll(".book-reading-paths article")).toHaveLength(1));
    expect(box.querySelectorAll(".book-reading-paths code")).toHaveLength(2);
    expect(box.querySelector(".book-reading-paths code")!.textContent).toBe("if (i < n)");
    box.querySelector<HTMLButtonElement>(".book-reading-paths article > button")!.click();
    branches.click();
    toc.click();
    expect(request).toHaveBeenCalledTimes(1);
    expect(box.querySelectorAll('.book-contents .book-review-pick[aria-pressed=true]')).toHaveLength(4);
    box.querySelector<HTMLButtonElement>(".book-review button")!.click();
    expect(submit).toHaveBeenCalledWith("/code2book --review book1 a,c");
  } finally { request.mockRestore(); }
});

it("短路演示区分逻辑与和逻辑或，不影响审核选择", async () => {
  const request = vi.spyOn(getTransport(), "request").mockResolvedValue({
    revision: "abc", articles: [{ key: "a", report: { rows: [], warnings: [], short_circuit: [
      { left: 3, right: 4, operator: "||" }, { left: 5, right: 6, operator: "&&" },
      { left: 7, right: 8, operator: "|" },
    ] } }],
  });
  try {
    const review = bookReview([{ title: "book", task_type: "code2book_book",
      description: "@book-index docs/books/book1/README.md",
      subtasks: [{ title: "章", subtasks: [{ title: "[a] 判断", task_type: "code2book_article" }] }] }],
      "plan-workflow:code2book_plan:book1-1", vi.fn())!;
    const box = document.createElement("div");
    box.innerHTML = '<div class="plan-import-list"></div>';
    review.mount(box, document.createElement("button"), document.createElement("button"));
    box.querySelectorAll<HTMLButtonElement>(".book-views button")[2].click();
    await vi.waitFor(() => expect(box.querySelectorAll(".book-short-circuit")).toHaveLength(2));
    const [or, and] = box.querySelectorAll(".book-short-circuit");
    expect(or.textContent).toContain("继续求值第 4 行");
    expect(and.textContent).toContain("跳过第 6 行");
    for (const demo of [or, and]) demo.querySelector("button")!.click();
    expect(or.textContent).toContain("跳过第 4 行");
    expect(and.textContent).toContain("继续求值第 6 行");
    expect(box.querySelector(".book-review-pick")!.getAttribute("aria-pressed")).toBe("false");
  } finally { request.mockRestore(); }
});

it("待补证按相邻主题归组，保留用户意见和关联篇选择边界", async () => {
  const request = vi.spyOn(getTransport(), "request").mockResolvedValue({
    revision: "abc", articles: ["a", "b", "c"].map(key => ({
      key, title: key, path: "demo.c", report: null,
      supplements: key === "a" ? [{ symbol: "first", path: "demo.h", code: "8  return x < 3;" }] : [],
      trace: { symbol: key, excerpt: "<img>", calls: key === "c" ? [{ symbol: "a", line: 42 }] : [] },
    })),
  });
  try {
    const articles = ["a", "b", "c"].map(key => ({
      title: "[" + key + "] x", task_type: "code2book_article",
      description: "@book-article x\n问题？\n阅读主题　怎样申请？" + (key === "c" ? "" : "\n待补证　需要几个参数？"),
    }));
    const submit = vi.fn().mockResolvedValue(undefined);
    const review = bookReview([{ title: "book", task_type: "code2book_book",
      description: "@book-index docs/books/book1/README.md",
      subtasks: [{ title: "chapter", subtasks: articles }] }],
      "plan-workflow:code2book_plan:book1-1", submit)!;
    const box = document.createElement("div");
    box.innerHTML = '<div class="plan-import-list"></div>';
    review.mount(box, document.createElement("button"), document.createElement("button"));
    const note = box.querySelector("textarea")!;
    note.value = "核对返回值";
    box.querySelectorAll<HTMLButtonElement>(".book-views button")[4].click();
    await vi.waitFor(() => expect(box.querySelectorAll(".book-gaps article")).toHaveLength(1));
    expect(box.querySelector(".book-gaps")!.textContent).toContain("c 第 42 行");
    expect(box.querySelector(".gap-supplement code")?.textContent).toBe("8  return x < 3;");
    expect(box.querySelector(".book-gaps img")).toBeNull();
    const focus = box.querySelector<HTMLButtonElement>(".book-gaps article > button")!;
    focus.click();
    focus.click();
    expect(note.value.match(/需要几个参数/g)).toHaveLength(1);
    expect(submit).not.toHaveBeenCalled();
    box.querySelector<HTMLButtonElement>(".book-review button")!.click();
    expect(submit).toHaveBeenCalledWith(expect.stringMatching(/^\/code2book --review book1 a,b 核对返回值 .*需要几个参数/));
  } finally { request.mockRestore(); }
});

it("阅读主题单独提交整组，不带入其他复审选择和意见", () => {
  const articles = ["a", "b", "c"].map(key => ({
    title: "[" + key + "] x", task_type: "code2book_article",
    description: "@book-article x\n问题？\n阅读主题　" + (key === "c" ? "如何返回？" : "如何申请？"),
  }));
  const submit = vi.fn().mockResolvedValue(undefined);
  const review = bookReview([{ title: "book", task_type: "code2book_book",
    description: "@book-index docs/books/book1/README.md",
    subtasks: [{ title: "chapter", subtasks: articles }] }],
    "plan-workflow:code2book_plan:book1-1", submit)!;
  const box = document.createElement("div");
  box.innerHTML = '<div class="plan-import-list"></div>';
  review.mount(box, document.createElement("button"), document.createElement("button"));
  box.querySelector<HTMLTextAreaElement>("textarea")!.value = "核对其他篇";
  box.querySelectorAll<HTMLButtonElement>(".reading-topic .book-review-pick")[2].click();
  const panel = box.querySelector(".topic-editor")!;
  const input = panel.querySelector("input")!;
  const submitTopic = panel.querySelector("button")!;
  expect(input.value).toBe("如何申请？");
  expect(submitTopic.disabled).toBe(true);
  input.value = "问什么？还有呢？";
  input.dispatchEvent(new Event("input"));
  expect(submitTopic.disabled).toBe(true);
  input.value = "申请 100 字节，为什么要查两次表？";
  input.dispatchEvent(new Event("input"));
  submitTopic.click();
  expect(submit).toHaveBeenCalledWith("/code2book --review book1 a,b --topic 申请 100 字节，为什么要查两次表？");
});

it("补证和重新打开均只提交当前主题，问题与答案可回看", async () => {
  const request = vi.spyOn(getTransport(), "request").mockResolvedValue({
    revision: "abc", articles: ["a", "b"].map(key => ({ key, path: "demo.c", title: key, report: null })),
  });
  const answer = "按编号查表得到实际字节数。";
  try {
    for (const mode of ["manual", "auto", "reopen"]) {
      const resolved = mode === "reopen";
      const articles = ["a","b"].map(key => ({ title: "[" + key + "] x", task_type: "code2book_article",
        description: "@book-article x\n问题？\n阅读主题　如何计算大小？\n"
          + (resolved ? "已补证　如何换算？　" + answer : "待补证　如何换算？") }));
      const submit = vi.fn().mockResolvedValue(undefined);
      const review = bookReview([{ title: "book", task_type: "code2book_book",
        description: "@book-index docs/books/book1/README.md",
        subtasks: [{ title: "chapter", subtasks: articles }] }],
        "plan-workflow:code2book_plan:book1-1", submit)!;
      const box = document.createElement("div");
      box.innerHTML = '<div class="plan-import-list"></div>';
      review.mount(box, document.createElement("button"), document.createElement("button"));
      box.querySelectorAll<HTMLButtonElement>(".book-views button")[4].click();
      await vi.waitFor(() => expect(box.querySelectorAll(".book-gaps article")).toHaveLength(1));
      expect(box.querySelector(".book-gaps strong")?.textContent).toBe("如何换算？");
      if (resolved) {
        expect(box.querySelector(".reading-topic .answered")?.textContent).toContain(answer);
        box.querySelector<HTMLButtonElement>(".book-gaps article > button")!.click();
        expect(submit).toHaveBeenCalledWith("/code2book --review book1 a,b --reopen-gap");
      } else if (mode === "auto") {
        expect(box.textContent).toContain("在固定版本中查找");
        box.querySelector<HTMLTextAreaElement>("textarea")!.value = "不要带入这段文字";
        box.querySelector<HTMLButtonElement>(".gap-auto")!.click();
        expect(submit).toHaveBeenCalledWith("/code2book --review book1 a,b --auto-gap");
      } else {
        const input = box.querySelector<HTMLInputElement>(".gap-answer input")!;
        const button = box.querySelector<HTMLButtonElement>(".gap-answer button")!;
        expect(button.disabled).toBe(true);
        input.value = answer;
        input.dispatchEvent(new Event("input"));
        button.click();
        expect(submit).toHaveBeenCalledWith("/code2book --review book1 a,b --resolve-gap " + answer);
      }
    }
  } finally { request.mockRestore(); }
});

it("同主题只修订指定篇目的文案，旧提案没有学习目标时不提供入口", () => {
  const articles = ["a", "b"].map(key => ({
    title: "[" + key + "] 标题", task_type: "code2book_article",
    description: "@book-article x\n问题？\n阅读主题　如何申请？" + (key === "b" ? "\n学习目标　能判断结果" : ""),
  }));
  const submit = vi.fn().mockResolvedValue(undefined);
  const review = bookReview([{ title: "book", task_type: "code2book_book",
    description: "@book-index docs/books/book1/README.md",
    subtasks: [{ title: "chapter", subtasks: articles }] }],
    "plan-workflow:code2book_plan:book1-1", submit)!;
  const box = document.createElement("div");
  box.innerHTML = '<div class="plan-import-list"></div>';
  review.mount(box, document.createElement("button"), document.createElement("button"));
  box.querySelector<HTMLTextAreaElement>("textarea")!.value = "不要带入";
  box.querySelector<HTMLButtonElement>(".reading-topic .book-review-pick")!.click();
  const actions = box.querySelectorAll<HTMLButtonElement>(".align-article");
  expect(actions).toHaveLength(1);
  actions[0].click();
  expect(submit).toHaveBeenCalledWith("/code2book --review book1 b --align-topic");
});

it("目录检查只按当前提案的编号修订，不混入批量复审选择", async () => {
  const request = vi.spyOn(getTransport(), "request").mockResolvedValue({
    revision: "abc", articles: ["a","b"].map(key => ({ key, report: null })),
    consistency: { checked: 1, skipped: 1, findings: [{ key: "b", topic: "为什么查两次表？",
      question: "算出了多少字节？", goal: "能计算大小", focus: ["正文问题承诺具体数值"], wording: [] }] },
  });
  try {
    const submit = vi.fn().mockResolvedValue(undefined);
    const articles = ["a","b"].map(key => ({title: "[" + key + "] 标题", task_type: "code2book_article"}));
    const review = bookReview([{ title: "book", task_type: "code2book_book",
      description: "@book-index docs/books/book1/README.md",
      subtasks: [{ title: "chapter", subtasks: articles }] }],
      "plan-workflow:code2book_plan:book1-1", submit)!;
    const box = document.createElement("div");
    box.innerHTML = '<div class="plan-import-list"></div>';
    review.mount(box, document.createElement("button"), document.createElement("button"));
    const tab = Array.from(box.querySelectorAll<HTMLButtonElement>(".book-views button")).find(b => b.textContent === "目录检查")!;
    tab.click();
    await vi.waitFor(() => expect(box.textContent).toContain("正文问题承诺具体数值"));
    expect(box.textContent).toContain("1 篇缺少");
    box.querySelector<HTMLButtonElement>(".book-consistency > button")!.click();
    expect(box.textContent).toContain("局部审核优化（1 篇）");
    tab.click();
    expect(request).toHaveBeenCalledTimes(1);
    expect(submit).not.toHaveBeenCalled();
    box.querySelector<HTMLButtonElement>(".book-consistency .align-article")!.click();
    expect(submit).toHaveBeenCalledWith("/code2book --review book1 b --align-topic");
  } finally { request.mockRestore(); }
});

it("批量修订限制三篇，取消后能换选，按目录顺序提交", async () => {
  const request = vi.spyOn(getTransport(), "request").mockResolvedValue({
    revision: "abc", articles: ["a","b","c","d"].map(key => ({ key, report: null })),
    consistency: { checked: 4, skipped: 0, findings: ["a","b","c","d"].map(key => ({ key, topic: "为什么查两次表？",
      question: "算出了多少字节？", goal: "能计算大小", focus: ["正文问题承诺具体数值"], wording: [] })) },
  });
  try {
    const submit = vi.fn().mockResolvedValue(undefined);
    const articles = ["a","b","c","d"].map(key => ({title: "[" + key + "] 标题", task_type: "code2book_article"}));
    const review = bookReview([{ title: "book", task_type: "code2book_book",
      description: "@book-index docs/books/book1/README.md",
      subtasks: [{ title: "chapter", subtasks: articles }] }],
      "plan-workflow:code2book_plan:book1-1", submit)!;
    const box = document.createElement("div");
    box.innerHTML = '<div class="plan-import-list"></div>';
    review.mount(box, document.createElement("button"), document.createElement("button"));
    const tab = Array.from(box.querySelectorAll<HTMLButtonElement>(".book-views button")).find(b => b.textContent === "目录检查")!;
    tab.click();
    await vi.waitFor(() => expect(box.textContent).toContain("正文问题承诺具体数值"));
    const boxes = box.querySelectorAll<HTMLInputElement>(".book-consistency article input");
    const batch = box.querySelector<HTMLButtonElement>(".align-batch")!;
    expect(batch.disabled).toBe(true);
    for (const i of [3, 2, 1]) boxes[i].click();
    expect(boxes[0].disabled).toBe(true);
    boxes[2].click();
    boxes[0].click();
    batch.click();
    expect(submit).toHaveBeenCalledWith("/code2book --review book1 a,b,d --align-topic");
  } finally { request.mockRestore(); }
});

it("重新提炼只对完整的单篇开放，指定新主题可同步修订整组", () => {
  for (const keys of [["a"], ["a", "b"]]) {
    const articles = keys.map(key => ({ title: "[" + key + "] 标题", task_type: "code2book_article",
      description: "@book-article x\n问题？\n阅读主题　如何申请？\n学习目标　能判断结果" }));
    const submit = vi.fn().mockResolvedValue(undefined);
    const review = bookReview([{ title: "book", task_type: "code2book_book",
      description: "@book-index docs/books/book1/README.md",
      subtasks: [{ title: "chapter", subtasks: articles }] }],
      "plan-workflow:code2book_plan:book1-1", submit)!;
    const box = document.createElement("div");
    box.innerHTML = '<div class="plan-import-list"></div>';
    review.mount(box, document.createElement("button"), document.createElement("button"));
    const action = box.querySelector<HTMLButtonElement>(".refocus-topic")!;
    expect(action.disabled).toBe(keys.length > 1);
    if (keys.length > 1) {
      const input = box.querySelector<HTMLInputElement>(".topic-editor input")!;
      input.value = "结果从哪来？";
      input.dispatchEvent(new Event("input"));
    }
    action.click();
    expect(submit).toHaveBeenCalledWith(keys.length === 1 ? "/code2book --review book1 a --refocus"
      : "/code2book --review book1 a,b --refocus 结果从哪来？");
  }
});

it("人工审核按提案和文案恢复，退回失败仍阻止导入，允许单篇限定复审", async () => {
  const submit = vi.fn().mockRejectedValue(Error("暂时离线"));
  const mount = (version: string, title = "low-water 的含义") => {
    const article = { title: "[lesson-2] " + title, task_type: "code2book_article",
      description: "@book-article x/ch/lesson-2\n结果呢？\n阅读主题　怎样判断？\n学习目标　能判断" };
    const review = bookReview([{ title: "book", task_type: "code2book_book",
      description: "@book-index docs/books/demo/README.md",
      subtasks: [{ title: "chapter", subtasks: [article] }] }],
      "plan-workflow:code2book_plan:demo-" + version, submit)!;
    const box = document.createElement("div");
    box.innerHTML = '<div class="plan-import-list"></div>';
    const go = document.createElement("button");
    review.mount(box, go, document.createElement("button"));
    const view = box.querySelector<HTMLElement>(".book-human")!;
    const actions = view.querySelectorAll<HTMLButtonElement>("article button");
    return { go, box, view, note: view.querySelector("textarea")!, confirm: actions[0], revise: actions[1] };
  };
  const a = mount("1");
  expect(a.view.hidden).toBe(false);
  expect(a.go.disabled).toBe(true);
  expect(a.revise.disabled).toBe(true);
  a.note.value = "--topic 换成中文\n别复述源码";
  a.note.dispatchEvent(new Event("input"));
  a.confirm.click();
  expect(a.go.disabled).toBe(false);
  expect(mount("2").go.disabled).toBe(true);
  expect(mount("1", "新的 low-water 标题").go.disabled).toBe(true);
  const reopened = mount("1");
  expect(reopened.go.disabled).toBe(false);
  expect(reopened.note.value).toBe(a.note.value);
  reopened.confirm.click();
  reopened.revise.click();
  expect(submit).toHaveBeenCalledWith("/code2book --review demo lesson-2 --align-topic --feedback --topic 换成中文 别复述源码");
  await vi.waitFor(() => expect(reopened.box.textContent).toContain("暂时离线"));
  expect(reopened.go.disabled).toBe(true);
  reopened.confirm.click();
  expect(reopened.go.disabled).toBe(false);
  const clean = mount("3", "先看结果");
  expect(clean.go.disabled).toBe(false);
  clean.view.querySelector("button")!.click();
  expect(clean.go.disabled).toBe(true);
  expect(mount("3", "先看结果").view.hidden).toBe(false);
  for (const v of ["1", "3"]) localStorage.removeItem("latte:book-human:v1:plan-workflow:code2book_plan:demo-" + v + ":lesson-2");
});

it("标题已改但问题仍有源码写法或双重否定时继续人工审核", () => {
  const articles = ["不相等比较不成立时，*success 和返回值由哪里交回？", "这时还能再试吗？"].map((q, i) => ({
    title: "[lesson-" + i + "] 第一次没拿到指针，缓存就空了吗？", task_type: "code2book_article",
    description: "@book-article x/ch/lesson-" + i + "\n" + q + "\n阅读主题　怎样判断？\n学习目标　能判断" }));
  const review = bookReview([{ title: "book", task_type: "code2book_book",
    description: "@book-index docs/books/demo/README.md", subtasks: [{ title: "chapter", subtasks: articles }] }],
    "plan-workflow:code2book_plan:demo-question", vi.fn())!;
  const box = document.createElement("div");
  box.innerHTML = '<div class="plan-import-list"></div>';
  const go = document.createElement("button");
  review.mount(box, go, document.createElement("button"));
  expect(go.disabled).toBe(true);
  expect(box.querySelectorAll(".book-human article")).toHaveLength(1);
  expect(box.querySelector(".book-human article p")?.textContent).toContain("双重否定");
  expect(box.querySelector(".book-human article p")?.textContent).toContain("*success");
});

it("人工直接改稿可恢复、复审失败不覆盖原提案", async () => {
  const submit=vi.fn().mockRejectedValue(Error("未提交"));
  const plan="plan-workflow:code2book_plan:demo-copy";
  function mount() {
    const article={ title:"[lesson-2] 入口", task_type:"code2book_article",
      description:"@book-article x/ch/lesson-2\n结果呢？\n阅读主题　怎样判断？\n学习目标　能判断" };
    const review=bookReview([{title:"book",task_type:"code2book_book",
      description:"@book-index docs/books/demo/README.md",subtasks:[{title:"chapter",subtasks:[article]}]}],plan,submit)!;
    const box=document.createElement("div");
    box.innerHTML='<div class="plan-import-list"></div>';
    const go=document.createElement("button");
    review.mount(box,go,document.createElement("button"));
    box.querySelector<HTMLButtonElement>(".book-human button")!.click();
    const card=box.querySelector<HTMLElement>(".book-human article")!;
    return {go,card,article,title:card.querySelector<HTMLTextAreaElement>("fieldset textarea")!};
  }
  try {
    const a=mount();
    a.title.value="返回值从哪里来";
    a.title.dispatchEvent(new Event("input"));
    const b=mount();
    expect(b.title.value).toBe(a.title.value);
    expect(b.go.disabled).toBe(true);
    b.card.querySelector<HTMLButtonElement>("fieldset button")!.click();
    expect(submit).toHaveBeenCalledWith('/code2book --review demo lesson-2 --apply-copy '+JSON.stringify(
      {title:"返回值从哪里来",question:"结果呢？",goal:"能判断"}));
    await vi.waitFor(()=>expect(b.title.value).toBe(a.title.value));
    expect(b.article.title).toBe("[lesson-2] 入口");
  } finally {localStorage.removeItem("latte:book-human:v1:"+plan+":lesson-2");}
});
