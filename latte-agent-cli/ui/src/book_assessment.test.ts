import { readFileSync } from "node:fs";
import { expect, it } from "vitest";
import { assess, readTrial, type Judgment } from "./book_assessment";
import chat from "./book_quality.chat.json";
import jemalloc from "./book_quality.jemalloc.json";

function run(raw: unknown) {
  const rows = readTrial(raw);
  const { result, ...metrics } = assess(rows);
  console.info("试读评测", JSON.stringify({ ...metrics, missed: result.filter(r => r.kind === "miss").map(r => r.key),
    falseAlarms: result.filter(r => r.kind === "extra").map(r => r.key) }));
  return metrics;
}

it("旧版聊天导读跨项目检验，不用标注填补缺失的目标", () => {
  expect(run(chat).hit).toBeGreaterThanOrEqual(3);
});

it("整本书与单篇试读使用同一口径", () => {
  const rows = jemalloc.map(({id, review, ...copy}) => ({...copy, key: "lesson-" + id, label: review ? "revise" : "clear", reason: review}));
  const scores = run({ version: 1, rows });
  expect(scores.extra).toBe(0);
  expect(scores.hit).toBeGreaterThanOrEqual(9);
});

if (process.env.CODE2BOOK_TRIAL) {
  it("评估外部保留集，不读取写作提示或历史审核结论", () => {
    run(JSON.parse(readFileSync(process.env.CODE2BOOK_TRIAL!, "utf8")));
  });
}

it("未确定不算通过；零分母不产生分数；拒绝重复篇号和预填的模型判定", () => {
  const item: Judgment = { key: "a", title:"low-water", question:"何时返回？", goal:"", label:"unsure", reason:"" };
  expect(assess([item])).toMatchObject({ unsure:1, clear:0, extra:0, precision:null, recall:null });
  expect(assess([{...item, label:"clear"}])).toMatchObject({ extra:1, precision:0, recall:null });
  expect(() => assess([item,item])).toThrow();
  for (const bad of [{...item, label:"revise"}, {...item, label:"pass"}, {...item, issues:[]}, {...item, title:42}])
    expect(() => readTrial({version:1,rows:[bad]})).toThrow();
});
