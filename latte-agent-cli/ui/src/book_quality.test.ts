import { expect, it } from "vitest";
import { evaluateCopy, type Copy } from "./book_quality";

// Labels are maintained separately from prompts. A positive means "requires
// human inspection", not "factually wrong". Never feed these to the writer.
const clean: Copy = { title: "从缓存申请内存", question: "第一次没拿到指针，就能断定缓存空了吗？", goal: "能区分尝试失败和缓存为空" };
const cases: [string, Partial<Copy>, string[]][] = [
  ["无感受主体", { question: "线程退出时，会感到困惑吗？" }, ["actor"]],
  ["明确读者", { question: "线程退出时，用户会感到困惑吗？" }, []],
  ["状态变化", { question: "函数会感知到数据变化吗？" }, []],
  ["参数改名", { question: "函数收到编号和队列后，这些参数传给谁？", goal: "能判断拿到地址与长度后，参数传给谁" }, ["arguments"]],
  ["缩写换序", { question: "函数收到编号和队列后，这些参数传给谁？", goal: "能判断拿到队列与用户编号后，参数传给谁" }, []],
  ["同一参数", { question: "函数收到编号后，参数传给谁？", goal: "能判断收到用户编号后，参数传给谁" }, []],
  ["历史标题", { title: "第一次取缓存值，先比指针位置与 low-water 标记" }, ["term"]],
  ["历史分支", { title: "低水位检查没提前返回后，怎么分出成败？" }, ["jargon"]],
  ["历史返工", { question: "不相等比较不成立时，*success 和返回值由哪里交回？" }, ["code", "negation"]],
  ["历史空值", { question: "缓存已无剩余位置时，能不能把这次取走的值交给调用方继续使用？" }, ["premise"]],
  ["变量名", { question: "这里的 cache_bin 怎么用？" }, ["code"]],
  ["空队列", { question: "队列为空时，本次取出的元素在哪里？" }, ["premise"]],
  ["学习目标", { goal: "能理解流程" }, ["goal"]],
  ["同义标点", { question: "从缓存申请内存？" }, ["repeat"]],
  ["混问", { question: "错误发生时，谁负责清理，随后会返回什么？" }, ["compound"]],
  ["同一组对象", { question: "会使用哪个缓存和哪个分配区？" }, []],
  ["对照", { question: "看哪一个标记，还是看哪一个返回值？" }, []],
  ["问法复述", { title: "保存文件时，什么情况下会覆盖", question: "保存文件时，系统遇到什么情况会覆盖原件？" }, ["restatement"]],
  ["具体例子", { title: "保存文件时，什么情况下会覆盖", question: "保存文件时，如果同名文件只读，什么情况会覆盖原件？" }, []],
  ["条件模糊", { title: "流量超过某个值后怎么办" }, ["threshold"]],
  ["给出含义", { title: "流量超过某个值后怎么办", question: "如果超过每月限额，还能继续下载吗？" }, []],
  ["揭晓答案", { title: "为什么会跳过空行", question: "输入空白行时，会不会跳过空行？" }, ["leak"]],
  ["不同结果", { title: "为什么会跳过空行", question: "读到最后一行，会不会关闭文件？" }, []],
  ["中性问句", {}, []],
  ["不同尝试", { question: "缓存已空时，上次取走的值还能用吗？" }, []],
  ["尚未取值", { question: "队列为空时，能否取出一个元素？" }, []],
  ["单位", { title: "申请 64 字节会怎样" }, []],
  ["正常否定", { question: "两者不相等时会成功吗？" }, []],
  ["区分判断", { question: "若第一次判断不成立，还会比较什么？" }, []],
  ["具体目标", { goal: "能判断返回空指针的条件" }, []],
  ["常见接口", { title: "调用 malloc 以后" }, []],
];
it("逐项比对人工检查标签并分别统计漏报与误报", () => {
  const miss: string[] = [], extra: string[] = [];
  for (const [label, patch, expected] of cases) {
    const actual = evaluateCopy({ ...clean, ...patch }).map(i => i.code);
    for (const code of expected) if (!actual.includes(code)) miss.push(label + "/" + code);
    for (const code of actual) if (!expected.includes(code)) extra.push(label + "/" + code);
  }
  console.info("目录独立评测", { cases: cases.length, miss, extra });
  expect({ miss, extra }).toEqual({ miss: [], extra: [] });
});

// Frozen proposal, independently labeled for beginner review. The labels
// are never sent to code2book. Compare detection coverage, not model scores.
import jemalloc from "./book_quality.jemalloc.json";
it("整本书逐篇对照固定标注，报告漏报、误报和可复核的篇号", () => {
  const miss: number[] = [], extra: number[] = [], hit: number[] = [];
  for (const { id, title, question, goal, review } of jemalloc) {
    const flagged = evaluateCopy({ title, question, goal }).length > 0;
    if (flagged && review) hit.push(id);
    else if (flagged) extra.push(id);
    else if (review) miss.push(id);
  }
  console.info("jemalloc 24", JSON.stringify({ hit, miss, extra }));
  expect(jemalloc).toHaveLength(24);
  expect(extra).toEqual([]);
  expect(miss).toEqual([]);
});
