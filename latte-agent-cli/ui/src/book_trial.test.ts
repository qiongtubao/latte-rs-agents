// @vitest-environment jsdom
import { expect, it, vi } from "vitest";
import { readerTrial } from "./book_trial";

it("逐篇判断后才显示规则、统计和转交；刷新不丢票且文案改变后失效", () => {
  const refer = vi.fn();
  const samples = ["甲","乙","丙","low-water"].map(title => ({key:title, title, question:"第一次申请会怎样？", goal:"能判断结果"}));
  const open = () => readerTrial("test", samples, refer);
  let page = open();
  const click = (text: string) => [...page.querySelectorAll("button")].find(b => b.textContent === text)!.click();
  click("建议修改");
  expect(page.textContent).toContain("具体原因");
  const input = page.querySelector("textarea")!;
  input.value = "问题范围太大";
  click("建议修改");
  page = open();
  expect(page.querySelector("h3")!.textContent).toBe("乙");
  click("无法判断");
  click("能读懂");
  click("能读懂");
  expect(page.textContent).not.toContain("规则提醒");
  click("完成试读并对照规则");
  page = open();
  expect(page.textContent).toContain("命中 0 · 漏报 1 · 误报 1 · 一致通过 1 · 无法判断 1");
  click("转到人工审核");
  expect(refer).toHaveBeenCalledWith("甲","问题范围太大");
  samples[0].title = "其他文案";
  expect(open().textContent).toContain("已判断 0 篇");
  click("确认清除本次判断并重新试读");
  samples[0].title = "甲";
  expect(open().textContent).toContain("已判断 0 篇");
  localStorage.clear();
});
