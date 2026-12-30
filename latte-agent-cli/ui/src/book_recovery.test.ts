// @vitest-environment jsdom
import { expect, it, vi } from "vitest";
import { getTransport } from "./transport";
import { recoveryPanel } from "./book_recovery";
it("失败记录绑定原提案，人工稿只提交三个字段，网络错误后保留编辑", async () => {
  const draft = {title:"缓存已空",question:"能取出什么？",goal:"能判断结果"};
  const request = vi.spyOn(getTransport(), "request").mockResolvedValue({
    book:"wf-book_outline-1", key:"lesson-2", attempts:2, original:{...draft,title:"第一次取值"},
    candidate:draft, source:{path:"lib.c",start:20,end:23}, reasons:["<img src=x>"], topic:"原问题", candidate_topic:"新问题",
  });
  try {
    const send = vi.fn().mockRejectedValueOnce(Error("离线")).mockResolvedValue(undefined);
    const panel = recoveryPanel("wf-book_outline-2", send);
    const load = panel.querySelector("button")!;
    load.click();
    await vi.waitFor(() => expect(panel.querySelectorAll("textarea")).toHaveLength(3));
    expect(panel.querySelector("img")).toBeNull();
    expect(panel.textContent).toContain("不合并其他草稿");
    const title = panel.querySelector("textarea")!;
    expect(title.value).toBe(draft.title);
    panel.querySelector("article button")!.dispatchEvent(new Event("click"));
    expect(title.value).toBe("第一次取值");
    title.value = "怎样知道队列是否为空";
    title.dispatchEvent(new Event("input"));
    const submit = [...panel.querySelectorAll("button")].at(-1)!;
    submit.click();
    await vi.waitFor(() => expect(panel.textContent).toContain("离线"));
    expect(title.value).toBe("怎样知道队列是否为空");
    submit.click();
    await vi.waitFor(() => expect(panel.textContent).toContain("已提交独立复审"));
    expect(send).toHaveBeenLastCalledWith('/code2book --review wf-book_outline-1 lesson-2 --apply-copy ' + JSON.stringify({...draft,title:title.value}));
    const other = recoveryPanel("wf-book_outline-2", send, "another");
    other.querySelector("button")!.click();
    await vi.waitFor(() => expect(other.textContent).toContain("不匹配"));
    expect(other.querySelector("textarea")).toBeNull();
  } finally { request.mockRestore(); }
});
