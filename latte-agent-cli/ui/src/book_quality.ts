// Fixed, writer-independent checks. Do not consume model verdicts or private reasoning.
export type Copy = { title: string; question: string; goal: string };
export function evaluateCopy({ title, question, goal }: Copy) {
  const issues: { code: string; reason: string }[] = [];
  const flag = (code: string, reason: string) => issues.push({ code, reason });
  const term = /\b[a-zA-Z]\w*[-_][a-zA-Z][\w-]*\b/.exec(title)?.[0];
  if (term) flag("term", "标题含「" + term + "」，初学者是否已经学过这个术语？");
  if (/(?:指针低位|低水位|空标记|位掩码)/.test(title)) flag("jargon", "标题直接使用底层术语，能否先讲读者看到的现象？");
  const code = /(?:\*[a-zA-Z]\w*|\b[a-zA-Z]\w*_[a-zA-Z]\w*\b)/.exec(question)?.[0];
  if (code) flag("code", "正文问题出现「" + code + "」，是否应先说明它的用途？");
  if (/不(?:相等|等于|一致|匹配)[^，。？]{0,6}不成立/.test(question))
    flag("negation", "正文问题含双重否定，能否直接说清判断条件？");
  if (/(?:缓存|队列|容器|栈)(?:里|中)?(?:已经?|为)?(?:空|无剩余位置|没有可用元素)时[，,][^，。？]{0,9}(?:这次|本次)(?:取走|取出|拿到)的/.test(question))
    flag("premise", "正文问题假定这次已取到值，与容器为空的前提冲突。");
  // Count interrogative clauses, not the number of interrogative words.
  // A single comparison ("哪个缓存和哪个分配区") is still one task.
  const asks = question.split(/[，,；;]/).filter(c => /什么|哪些|哪一|哪个|多少|如何|怎样|谁|为何|为什么|怎么/.test(c));
  if (asks.length > 1 && !/还是|或者/.test(question))
    flag("compound", "正文问题分几步追问，请核对本篇最重要的判断，其他问题可留给后文。");
  const normalize = (s: string) => s.replace(/[，,？?。\s]/g, "");
  if (title && normalize(title) === normalize(question)) flag("repeat", "正文问题重复标题，缺少具体情境。");
  if (/^(?:能)?(?:了解|理解|熟悉|掌握)(?:相关)?(?:知识|内容|概念|原理|流程)[。.]?$/.test(goal))
    flag("goal", "目标缺少可验证的动作，读完能判断什么？");
  return issues;
}
