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
  // Flag a missing human experiencer only within the same sentence.
  for (const sentence of question.split(/[。！？!?]/)) {
    const feeling = /(?:程序|线程|函数|逻辑|进程|算法|分配器|缓存)[^；;]{0,28}?(感到|觉得|害怕|担心|后悔|困惑)/.exec(sentence);
    if (feeling && !/人|读者|用户|开发者|调用者|作者|你|我|他|她|提示语|错误消息|[“「"]/.test(sentence)) {
      flag("actor", "「" + feeling[1] + "」是谁的感受？如果说的是程序，请写出实际发生的动作。");
      break;
    }
  }
  // Compare explicit argument lists only. Do not infer word meanings from a
  // vocabulary of metaphors, and allow changes of order and abbreviated names.
  const args = (s: string) => {
    const list = /(?:收到|拿到|接收|传入)([^，,。？；;]{3,48}?)(?:之?后|时)[，,]/.exec(s)?.[1];
    return list?.split(/、|以及|和|与/).map(x => x.trim()).filter(x => x.length >= 2) ?? [];
  };
  if (question.includes("参数") && goal.includes("参数")) {
    const q = args(question), g = args(goal);
    if (q.length >= 2 && g.length >= 2 && !q.some(a => g.some(b => a.includes(b) || b.includes(a))))
      flag("arguments", "正文列出「" + q.join("、") + "」，目标却写「" + g.join("、") + "」。请统一参数名称，或说明比喻对应哪个参数。");
  }
  // Count interrogative clauses, not the number of interrogative words.
  // A single comparison ("哪个缓存和哪个分配区") is still one task.
  const asks = question.split(/[，,；;]/).filter(c => /什么|哪些|哪一|哪个|多少|如何|怎样|谁|为何|为什么|怎么/.test(c));
  if (asks.length > 1 && !/还是|或者/.test(question))
    flag("compound", "正文问题分几步追问，请核对本篇最重要的判断，其他问题可留给后文。");
  if (/(?:达到|超过|低于|高于|大于|小于|等于|越过)某(?:一)?个?(?:数值?|值|大小|数量)(?:时|后|[，,？?]|$)/.test(title + "，" + question)
      && !/(?:阈值|上限|下限|限额|警戒线|最大值|最小值)/.test(question))
    flag("threshold", "触发条件只写了某个数，请说明这条界限控制什么。");
  // A why-heading states the outcome. A yes/no exercise may already have
  // its answer when both name the same outcome, even with degree modifiers.
  const claim = title.split(/为什么|为何/)[1];
  const choice = question.split(/会不会|是否|能否/)[1];
  if (claim && choice) {
    const action = (s: string) => s.replace(/一(?=[块条张份次个])/g, "").replace(/仍然|还是|也会|会|仍|更|的|[，,？?。\s]/g, "");
    const answer = action(choice);
    const stated = action(claim);
    // Chinese headings often omit an object already named in the subject.
    const shared = stated.includes(answer) || [2, 3].some(n =>
      answer.length >= n + 4 && stated.endsWith(answer.slice(0, -n)) && stated.includes(answer.slice(-n)));
    if (answer.length >= 4 && !/[没不]/.test(answer + stated) && shared)
      flag("leak", "标题解释了一个结果，正文却在问它是否发生。请把结论留给读者判断。");
  }
  const normalize = (s: string) => s.replace(/[，,？?。\s]/g, "");
  if (title && normalize(title) === normalize(question)) flag("repeat", "正文问题重复标题，缺少具体情境。");
  else {
    const condition = /^(.{3,}时)[，,]什么情况下会(.{2,})[？?]?$/.exec(title.replace(/[？?]$/, ""));
    if (condition && question.startsWith(condition[1]) && question.includes("什么情况") &&
        question.includes(condition[2]) && !/例如|假设|如果|[0-9]/.test(question))
      flag("restatement", "标题和正文都在问同一情境下何时发生同一动作。可给具体输入，让读者判断一次。");
  }
  if (/^(?:能)?(?:了解|理解|熟悉|掌握)(?:相关)?(?:知识|内容|概念|原理|流程)[。.]?$/.test(goal))
    flag("goal", "目标缺少可验证的动作，读完能判断什么？");
  return issues;
}
