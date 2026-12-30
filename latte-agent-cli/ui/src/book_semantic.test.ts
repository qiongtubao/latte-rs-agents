// @vitest-environment jsdom
import { expect, it, vi } from "vitest";
import { getTransport } from "./transport";
import { semanticTrial } from "./book_semantic";

it("试读按篇停止，按模型恢复，拒绝错引且不覆盖旧结论", async () => {
  const book = "wf-book_outline-1";
  const card = { title: "从缓存取数据", question: "能取出什么？", goal: "能判断结果" };
  const rows = ["a","b"].map(key => ({ key, ...card }));
  const verdict = { label: "unsure", field: "question", quote: "取出", reading: "我要知道能取出什么", reason: "缺少缓存的状态" };
  const report = { book, card, key: "a", provider: "test", model: "reader", verdict };
  const request = vi.spyOn(getTransport(), "request").mockResolvedValueOnce({ roles: [] })
    .mockResolvedValueOnce(["reader", "other"]).mockResolvedValueOnce(report)
    .mockResolvedValueOnce({ ...report, verdict: { ...verdict, quote: card.title } })
    .mockResolvedValueOnce({ ...report, verdict: { ...verdict, label: "clear", reason: "读者可以判断" } });
  const refer = vi.fn();
  const { view, load } = semanticTrial(book, rows, refer);
  document.body.append(view);
  try {
    await load();
    const model = view.querySelector("select")!;
    function choose(name: string) { model.value = name; model.dispatchEvent(new Event("change")); }
    const [one, batch, stop] = view.querySelectorAll("button");
    expect(one.disabled).toBe(true);
    choose("reader");
    expect(request).toHaveBeenCalledTimes(2);
    batch.click();
    stop.click();
    await vi.waitFor(() => expect(view.textContent).toContain("已停止"));
    expect(request).toHaveBeenCalledTimes(3);
    expect(request).toHaveBeenLastCalledWith("POST", "/api/books/" + book + "/semantic-trial", {key:"a",model:"reader"});
    choose("other");
    expect(view.querySelector("article")).toBeNull();
    choose("reader");
    one.click();
    await vi.waitFor(() => expect(view.textContent).toContain("不匹配"));
    expect(view.textContent).toContain("无法判断 1");
    view.querySelector<HTMLButtonElement>("article button")!.click();
    expect(refer).toHaveBeenCalledWith("a", "正文问题「取出」缺少缓存的状态");
    one.click();
    await vi.waitFor(() => expect(view.textContent).toContain("结论有分歧 1"));
    choose("other");
    choose("reader");
    expect(view.querySelectorAll("article")).toHaveLength(1);
    expect(view.textContent).toContain("此前判断　无法判断");
    view.querySelector<HTMLButtonElement>("article button")!.click();
    expect(refer).toHaveBeenLastCalledWith("a", "试读结论有分歧。正文问题「取出」缺少缓存的状态");
  } finally { request.mockRestore(); view.remove(); localStorage.clear(); }
});
