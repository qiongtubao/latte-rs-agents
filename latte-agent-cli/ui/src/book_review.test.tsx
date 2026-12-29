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
    const [local, , , toggle] = box.querySelectorAll<HTMLButtonElement>(".book-review button");
    expect(request).not.toHaveBeenCalled();
    toggle.click();
    await vi.waitFor(() => expect(box.textContent).toContain("检查失败"));
    toggle.click();
    toggle.click();
    await vi.waitFor(() => expect(box.textContent).toContain("return plain"));
    expect(request).toHaveBeenLastCalledWith("GET", "/api/books/book1/branches");
    box.querySelector<HTMLButtonElement>(".book-branches > button")!.click();
    toggle.click();
    expect(list.style.display).toBe("");
    expect(list.firstElementChild?.getAttribute("aria-pressed")).toBe("true");
    local.click();
    expect(submit).toHaveBeenCalledWith("/code2book --review book1 b");
  } finally {
    request.mockRestore();
  }
});
