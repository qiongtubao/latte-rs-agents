// @vitest-environment jsdom
import { expect, it, vi } from "vitest";
import { bookExports } from "./book_exports";

const request = vi.hoisted(() => vi.fn());
vi.mock("./transport", () => ({ getTransport: () => ({ request }) }));

it("retries the failed format once, shows progress and refreshes the report", async () => {
  const notify = vi.fn();
  request.mockResolvedValueOnce([{ format: "html", status: "failed", error: "<missing>" }])
    .mockResolvedValueOnce({ message: "已导出" })
    .mockResolvedValueOnce([{ format: "html", status: "completed", pages: 9, assets: 2 }]);
  const view = bookExports("B/1", notify);
  await vi.waitFor(() => expect(view.textContent).toContain("失败 · <missing>"));
  const button = view.querySelector<HTMLButtonElement>('[aria-label="重试导出 HTML"]')!;
  button.click();
  button.click();
  expect(button.disabled).toBe(true);
  expect(view.textContent).toContain("导出中");
  await vi.waitFor(() => expect(view.textContent).toContain("已完成 · 9 页 · 2 个资源"));
  expect(request).toHaveBeenNthCalledWith(2, "POST", "/api/tasks/B%2F1/book-exports", { format: "html" });
  expect(request).toHaveBeenCalledTimes(3);
  expect(notify).toHaveBeenCalledWith("已导出");
});
