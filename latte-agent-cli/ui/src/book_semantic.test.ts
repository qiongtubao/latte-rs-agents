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
    expect(request).toHaveBeenLastCalledWith("POST", "/api/books/" + book + "/semantic-trial", {key:"a",model:"reader",focus:"general"});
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
    const check = view.querySelector<HTMLSelectElement>('[aria-label="选择审核项"]')!;
    function switchCheck(name: string) { check.value = name; check.dispatchEvent(new Event("change")); }
    switchCheck("terms");
    expect(view.querySelector("article")).toBeNull();
    request.mockResolvedValueOnce({ ...report, focus: "terms" });
    one.click();
    await vi.waitFor(() => expect(view.textContent).toContain("不匹配"));
    request.mockResolvedValueOnce({ ...report, focus: "actor" });
    switchCheck("actor");
    one.click();
    expect(check.disabled).toBe(true);
    await vi.waitFor(() => expect(view.textContent).toContain("【主语与动作】"));
    view.querySelector<HTMLButtonElement>("article button")!.click();
    expect(refer).toHaveBeenLastCalledWith("a", "【主语与动作】正文问题「取出」缺少缓存的状态");
    switchCheck("general");
    expect(view.textContent).toContain("结论有分歧 1");
    switchCheck("actor");
    expect(view.textContent).toContain("结论有分歧 0");
  } finally { request.mockRestore(); view.remove(); localStorage.clear(); }
});

it("自动分配按篇和审核项续跑，未安排的篇目不调模型，重复项拒绝执行", async () => {
  const book = "wf-book_outline-2";
  const card = { title: "缓存为什么会变空", question: "谁取走数据，返回什么？", goal: "判断结果" };
  const rows = ["a","b"].map(key => ({ key, ...card }));
  const items = [{focus:"actor", role:"book_reader", reason:"核对主语"}, {focus:"scope", role:"book_reader", reason:"核对追问"}];
  const plan = { book, role:"mixed", calls:2, rows: [
    {key:"a", card, checks:items}, {key:"b",card,checks:[]} ] };
  const verdict = { label:"clear", field:"question", quote:"取走", reading:"我要知道取走什么", reason:"能看出动作" };
  const report = { book, card, key:"a", provider:"test", model:"reader", verdict };
  const request = vi.spyOn(getTransport(),"request").mockResolvedValueOnce({roles:[]})
    .mockResolvedValueOnce(["reader"])
    .mockResolvedValueOnce({...plan,rows:[{key:"a",card,checks:[items[0],items[0]]},plan.rows[1]]})
    .mockResolvedValueOnce(plan)
    .mockResolvedValueOnce({...report,focus:"actor"}).mockResolvedValueOnce({...report,focus:"scope"});
  const {view,load} = semanticTrial(book,rows,vi.fn());
  document.body.append(view);
  try {
    await load();
    const [model, check, picker] = view.querySelectorAll("select");
    const [one,batch,stop] = view.querySelectorAll("button");
    const select = (el:HTMLSelectElement,value:string) => { el.value=value; el.dispatchEvent(new Event("change")); };
    select(model,"reader");
    select(check,"auto");
    await vi.waitFor(() => expect(view.textContent).toContain("计划与当前提案不一致"));
    expect(batch.disabled).toBe(true);
    select(check,"general");
    select(check,"auto");
    await vi.waitFor(() => expect(view.textContent).toContain("1 篇共 2 项"));
    expect(request).toHaveBeenCalledTimes(4);
    select(picker,"b");
    expect(one.disabled).toBe(true);
    batch.click();
    stop.click();
    await vi.waitFor(() => expect(view.textContent).toContain("已停止"));
    select(check,"actor");
    expect(view.querySelectorAll("article")).toHaveLength(1);
    select(check,"auto");
    expect(batch.textContent).toContain("剩余 1 项");
    batch.click();
    await vi.waitFor(() => expect(view.querySelectorAll("article")).toHaveLength(2));
    expect(request.mock.calls.slice(4).map(c=>c[2])).toEqual(items.map(({focus})=>({key:"a",model:"reader",focus})));
    expect(batch.disabled).toBe(true);
  } finally { request.mockRestore(); view.remove(); localStorage.clear(); }
});

it("技术和编辑审核只接受本角色的证据，转交意见保留证据", async () => {
  const book = "wf-book_outline-3";
  const card = {title:"调用入口",question:"返回什么？",goal:"判断结果"};
  const verdict = {label:"unsure",field:"question",quote:"返回",reading:"判断返回内容",reason:"缺少具体实现",reference:"S1L8",citation:"return run();"};
  const report = {book,card,key:"a",provider:"test",model:"review",focus:"facts",role:"book_technical",origin:"src/a.c",verdict};
  const request = vi.spyOn(getTransport(),"request").mockResolvedValueOnce({roles:[]})
    .mockResolvedValueOnce(["review"]).mockResolvedValueOnce({...report,role:"book_reader"})
    .mockResolvedValueOnce(report).mockResolvedValueOnce({...report,role:"book_editor",focus:"bridge"})
    .mockResolvedValueOnce({...report,role:"book_editor",focus:"bridge",origin:"第一章",memory:{status:"ok",provider:"sqlite",hits:3},
      verdict:{...verdict,reference:"previous",citation:"能辨认入口"}});
  const refer=vi.fn();
  const {view,load}=semanticTrial(book,[{key:"a",...card}],refer);
  document.body.append(view);
  try {
    await load();
    const [model,check]=view.querySelectorAll("select");
    const run=view.querySelector("button")!;
    model.value="review";
    for (const [focus, expected] of [["facts","S1L8「return run();」"],["bridge","目录上篇「能辨认入口」"]]) {
      check.value=focus;
      check.dispatchEvent(new Event("change"));
      run.click();
      await vi.waitFor(()=>expect(view.textContent).toContain("不匹配"));
      expect(view.querySelector("article")).toBeNull();
      run.click();
      await vi.waitFor(()=>expect(view.querySelector("article")?.textContent).toContain(expected));
      if (focus === "bridge") expect(view.textContent).toContain("sqlite 命中 3 条，仅用于排序 · 选入 0 条前文");
      view.querySelector<HTMLButtonElement>("article button")!.click();
      expect(refer).toHaveBeenLastCalledWith("a",expect.stringContaining(expected));
    }
  } finally {request.mockRestore();view.remove();localStorage.clear();}
});
