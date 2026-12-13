import { getTransport } from "./transport";

const formats = { md: "Markdown", html: "HTML", both: "Markdown + HTML" };
type Format = keyof typeof formats;
interface Report {
  format: Format;
  status: "running" | "interrupted" | "completed" | "failed";
  error: string | null;
  pages: number;
  assets: number;
}

// A board refresh may replace the drawer while a request is still in flight.
const pending = new Set<string>();

export function bookExports(taskId: string, notify: (message: string) => void): HTMLElement {
  const url = `/api/tasks/${encodeURIComponent(taskId)}/book-exports`;
  const section = document.createElement("section");
  section.className = "tb-drawer-section";
  const title = document.createElement("div");
  title.className = "tb-label";
  title.textContent = "整书导出";
  const body = document.createElement("div");
  section.append(title, body);
  body.textContent = "读取导出记录…";

  async function refresh() {
    try {
      const reports = await getTransport().request<Report[]>("GET", url);
      const busy = pending.has(taskId) || reports.some(r => r.status === "running");
      body.replaceChildren();
      for (const format of Object.keys(formats) as Format[]) {
        const report = reports.find(r => r.format === format);
        const row = document.createElement("div");
        row.className = "tb-kv";
        const status = document.createElement("span");
        status.className = "tb-v";
        const button = document.createElement("button");
        button.className = "tb-btn tb-btn-ghost tb-btn-sm";
        button.type = "button";
        button.disabled = busy;
        const retry = report?.status === "interrupted" || report?.status === "failed";
        button.textContent = retry ? "重试导出" : report ? "重新导出" : "导出";
        button.setAttribute("aria-label", `${button.textContent} ${formats[format]}`);
        const detail = !report ? "未导出"
          : report.status === "completed" ? `已完成 · ${report.pages} 页 · ${report.assets} 个资源`
          : report.status === "running" ? "导出中…"
          : report.status === "interrupted" ? "上次导出中断"
          : `失败 · ${report.error || "未能完成导出"}`;
        status.textContent = `${formats[format]} · ${detail}`;
        button.addEventListener("click", async () => {
          if (pending.has(taskId)) return;
          pending.add(taskId);
          body.querySelectorAll("button").forEach(el => { el.disabled = true; });
          status.textContent = `${formats[format]} · 导出中…`;
          try {
            const result = await getTransport().request<{ message: string }>("POST", url, { format });
            notify(result.message);
          } catch (error) {
            notify(`整书导出失败 · ${(error as Error).message}`);
          } finally {
            pending.delete(taskId);
            await refresh();
          }
        });
        row.append(status, button);
        body.append(row);
      }
    } catch (error) {
      body.textContent = `读取导出记录失败 · ${(error as Error).message}`;
    }
  }
  void refresh();
  return section;
}
