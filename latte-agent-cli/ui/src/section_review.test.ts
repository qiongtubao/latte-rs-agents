// @vitest-environment jsdom
import { expect, it, vi } from "vitest";
import { sectionEditor, type SectionReview } from "./section_review";

const request = vi.hoisted(() => vi.fn());
vi.mock("./transport", () => ({ getTransport: () => ({ request }) }));

function pause(): SectionReview {
  return {
    snapshot: "v1", workflow: "wf-a", session: "ui-1", submitted: false,
    history: [], item: {
      reason: "核对返回值", source: "a.c", passages: {explanation:"原文不全"},
      checks: [{question:"返回多少？", evidence:{
        step:1, line:2, quote:"return 64;", condition:"调用成功", explanation:"返回六十四"
      }}]
    }
  };
}

it("saves before resuming and retries only resume after a transport failure", async () => {
  const record = pause();
  const saved = vi.fn();
  const view = sectionEditor("book/ch/one", record, saved);
  expect(view.textContent).toContain("a.c:2  return 64;");
  const edit = {condition:null, explanation:"返回六十四"};
  view.querySelector("textarea")!.value = edit.explanation;
  request.mockResolvedValueOnce({...record, snapshot:"v2", edit})
    .mockRejectedValueOnce(new Error("offline")).mockResolvedValueOnce({});
  const resume = view.querySelectorAll("button")[1];
  resume.click();
  await vi.waitFor(() => expect(view.textContent).toContain("修订已保存，续跑失败"));
  expect(request).toHaveBeenNthCalledWith(1,"POST","/api/books/book/manuscript/ch/one/review",
    {action:"save_section_edit",snapshot:"v1",...edit});
  resume.click();
  await vi.waitFor(() => expect(view.textContent).toContain("已发起续跑"));
  expect(saved).toHaveBeenCalledTimes(1);
  expect(request).toHaveBeenCalledTimes(3);
  expect(request).toHaveBeenLastCalledWith("POST","/api/workflows/resume",{session_id:"ui-1",wf_id:"wf-a"});
});

it("shows CLI recovery and locks a submitted section", () => {
  const record = pause();
  record.session = "cli-1";
  record.item.passages.condition = "第一次调用";
  const editor = () => sectionEditor("book/ch/one",record,vi.fn());
  const view = editor();
  expect(view.querySelectorAll("textarea")).toHaveLength(2);
  expect(view.textContent).not.toContain("保存并续跑");
  expect(view.textContent).toContain("/wf-resume wf-a");
  record.submitted = true;
  expect(editor().querySelector("button")).toBeNull();
  expect(editor().querySelector("textarea")!.readOnly).toBe(true);
});
