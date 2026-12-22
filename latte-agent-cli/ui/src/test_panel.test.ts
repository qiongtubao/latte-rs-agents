// @vitest-environment jsdom
import { expect, it, vi } from "vitest";
import { testModel, type ModelDef } from "./api";
import { mountTestDialog } from "./test_panel";

vi.mock("./api", () => ({
  getModelCapabilities: vi.fn(async () => ({})),
  testModel: vi.fn(async () => ({ mode: "aiclient", ok: true, status: 200, response: "done" })),
}));

it("tests the selected definition and active tab, even for duplicate model keys", async () => {
  const button = () => document.createElement("button");
  const area = () => document.createElement("textarea");
  const div = () => document.createElement("div");
  const container = {
    overlayEl: div(), closeBtn: button(), modelSelect: document.createElement("select"),
    capabilitiesBtn: button(), capabilityBadgesEl: div(), tabBtns: [], tabPanes: [],
    promptInput: area(), httpPrompt: area(), imagePrompt: area(),
    imageFileInput: document.createElement("input"), imagePreviewEl: div(), imageClearBtn: button(),
    runConnectivityBtn: button(), runAiclientBtn: button(), runHttpBtn: button(), runImageBtn: button(),
    resultStatusEl: div(), resultLatencyEl: div(), resultBodyEl: div(), resultAvailableModelsEl: div(),
  };
  const draft = { provider: "demo", name: "writer", base_url: "draft" } as ModelDef;
  const key = "demo/writer";
  const dialog = mountTestDialog({
    container,
    getModels: () => (["project", "global"] as const).map(source => ({
      ...draft, base_url: source, source, key, file_path: source,
    })),
  });
  dialog.open({ def: draft, key });
  container.runAiclientBtn.click();
  await vi.waitFor(() => expect(container.resultBodyEl.textContent).toBe("done"));
  expect(vi.mocked(testModel).mock.calls[0][0].def).toEqual(draft);
  container.modelSelect.selectedIndex = 2;
  container.modelSelect.dispatchEvent(new Event("change"));
  expect(container.resultBodyEl.textContent).toBe("");
  container.httpPrompt.value = "HTTP prompt";
  container.runHttpBtn.click();
  expect(vi.mocked(testModel).mock.calls[1][0]).toMatchObject({
    mode: "http", prompt: "HTTP prompt", def: { base_url: "global" },
  });
});
