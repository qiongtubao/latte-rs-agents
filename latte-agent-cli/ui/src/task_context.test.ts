// @vitest-environment jsdom
import { describe, it, expect, vi } from "vitest";
import type { TaskView } from "./api";
import { contextRoot, showTaskContext } from "./task_context";
const request = vi.hoisted(() => vi.fn());
vi.mock("./transport", () => ({ getTransport: () => ({request}) }));
function task(id:string, parent_id:string|null):TaskView {
  return {id, parent_id, title:id, state:"todo", task_type:parent_id?"code2book_article":"code2book_book",
    description:parent_id ? "@book-article b/c/"+id : "book"} as TaskView;
}
describe("root context", () => {
  it("resolves ancestors without adopting orphans or cycles", () => {
    const rows=[task("A",null),task("B","A"),task("C","B")];
    expect(contextRoot(rows,rows[2])).toBe(rows[0]);
    expect(contextRoot(rows.slice(1),rows[2])).toBeUndefined();
    rows[0].parent_id="C";
    expect(contextRoot(rows,rows[2])).toBeUndefined();
  });
  it("separates planning history, writing questions and the current task tree", async () => {
    const root=task("R",null), a=task("A","R"), b=task("B","R");
    request.mockResolvedValue({book:"b",revision:"abc", planning:[{stage:"check",verdict:"reject",detail:"规划错误"}],
      articles:[a,b].map(t=>({teaching:{blind_read:{self_check:"下一次呢？",prediction:t.id==="A"?"返回相同":"已失效的旧预测",reason:"常量",
          transfer_check:{status:"unverified_quote"},questions:[{quote:"返回固定值",question:"有无例外？"}]},source:{path:"demo.c",start:1,end:3},
        scope:t.id==="A"?{main:"判断返回值",question:"返回什么？",checks:["何时进入？","如何返回？"],reasons:["含多个可分别作答的问题"]}:undefined,
        points:[{id:t.id+"#claim",field:"recap",test:t.id==="A"?"判断返回值":"判断调用条件",excerpt:t.id==="A"?"整数六十四":"过期证据"}],
        prerequisites:t.id==="A"?[]:[{article:"A",point:"A#claim",reading:true,writing:false}]},knowledge:t===a?{"result.1":{kind:"changed",claim:{before:"总是成功",after:"可能失败"},reason:"范围发生变化",links:{B:{relation:"uses",quote:"必定成功",reason:"后文依赖原结论"}}}}:null,title:t.title,key:t.id,reference:"b/c/"+t.id,question:"教学目标",after:[],suggestions:[{target:null,manual_reason:"非空也会比较",suggestion:"旧建议"}],summary:null})),
      memory:[{key:"A",state:"confirmed",text:"已确认小结",causes:[]},{key:"B",state:"invalid",causes:["A"]}],
      question_audit:{published:2,total:2,current:2,verified:1,assigned:0,unassigned:0,reopened:0,repeated:[]},
      questions:[{id:"Q1",origin:"A",target:"B",question:"如何调用",status:"verified",answer:"通过函数指针调用", evidence:{path:"src/helper.h",guard:10,exit:11,condition:"(ready() && !busy())",statement:"return fn(n);"}}]});
    const open=vi.fn();
    const modal=HTMLDialogElement.prototype;
    modal.showModal=function(){this.open=true;};
    modal.close=function(){this.open=false;this.dispatchEvent(new Event("close"));};
    showTaskContext(root,[root,a,b,task("OTHER",null)],open);
    await vi.waitFor(() => expect(document.querySelector(".ctx-meta")?.textContent).toContain("abc"));
    expect(request).toHaveBeenCalledWith("GET","/api/tasks/R/book-context");
    const list=document.querySelector(".ctx-list")!;
    expect(list.textContent).not.toContain("OTHER");
    const tabs=document.querySelectorAll<HTMLButtonElement>(".ctx-tabs button");
    tabs[8].click();
    expect(list.textContent).toContain("预测 · 返回相同");
    expect(list.textContent).toContain("引文未找到");
    expect(list.textContent).toContain("有无例外？");
    expect(list.textContent).toContain("本篇已有跨篇追问");
    expect(list.textContent).toContain("承接稿待复审");
    expect(list.textContent).not.toContain("已失效的旧预测");
    tabs[7].click();
    expect(list.textContent).toContain("2 篇主目标 · 0 项验证 · 1 条差异审核记录");
    expect(list.textContent).toContain("读完能判断 · 判断返回值");
    expect(list.textContent).toContain("写作前检查 · 1 篇");
    expect(list.textContent).toContain("首次写作计划 · 2 段分别起草");
    expect(list.textContent).toContain("合稿再逐项检查前提与结论");
    expect(list.textContent).toContain("分步核对 2 · 如何返回？");
    expect(list.textContent).toContain("查看原始目录问题");
    expect(list.textContent).toContain("阅读先修");
    expect(list.textContent).not.toContain("过期证据");
    expect(list.textContent).toContain("结论变化");
    expect(list.textContent).toContain("B · 使用该知识点");
    expect(list.textContent).toContain("必定成功");
    tabs[5].click();
    expect(list.textContent).toContain("人工确认");
    tabs[6].click();
    expect(list.textContent).toContain("已失效");
    expect(list.textContent).toContain("相关前文或原因 · A");
    tabs[1].click();
    expect(list.textContent).toContain("规划错误");
    expect(list.textContent).not.toContain("如何调用");
    tabs[4].click();
    expect(list.textContent).toContain("人工核对");
    expect(list.textContent).toContain("核对原因 · 非空也会比较");
    tabs[2].click();
    expect(list.textContent).toContain("全书追问复核");
    expect(list.textContent).toContain("如何调用");
    expect(list.textContent).not.toContain("规划错误");
    const search = document.querySelector<HTMLInputElement>('input[type="search"]')!;
    search.value = "函数指针";
    search.dispatchEvent(new Event("input"));
    expect(list.textContent).toContain("已验证");
    expect(list.querySelector("summary")?.textContent).toContain("第 10–11 行");
    expect(list.querySelector("pre")?.textContent).toContain("return fn(n);");
    list.querySelectorAll("button")[1].click();
    expect(open).toHaveBeenCalledWith("B");
  });
});

it("补测使用当前版本，读取持久化结果后移除按钮",async()=>{
  HTMLDialogElement.prototype.showModal=function(){this.open=true};
  const root=task("R",null),a=task("A","R");
  const article={reference:"b/c/A",key:"A",title:"第一篇",question:"如何调用？",after:[],suggestions:[],summary:{}};
  const book={book:"b",revision:"abc",planning:[]};
  const lesson={points:[],reading_snapshot:"frozen"};
  const result={self_check:"下一次呢？",prediction:"同样结果",reason:"常量",questions:[{quote:"值由函数决定",question:"何时会改变？"}],supplemental:true,model:"reader"};
  request.mockReset().mockResolvedValueOnce({...book,articles:[{...article,teaching:lesson}]})
    .mockResolvedValueOnce(["reader"]).mockResolvedValueOnce(result)
    .mockResolvedValueOnce({...book,articles:[{...article,teaching:{points:[],blind_read:result,route_snapshot:"v2"}}]});
  showTaskContext(root,[root,a],vi.fn());
  const dialog=Array.from(document.querySelectorAll("dialog")).at(-1)!;
  const btn=(label:string)=>Array.from(dialog.querySelectorAll("button")).find(b=>b.textContent?.startsWith(label));
  await vi.waitFor(()=>expect(btn("盲读复核")).toBeTruthy());
  btn("盲读复核")!.click();
  btn("加载盲读模型")!.click();
  await vi.waitFor(()=>expect(btn("补做盲读")?.disabled).toBe(true));
  const select=dialog.querySelector<HTMLSelectElement>('[aria-label="补测模型"]')!;
  select.value="reader";
  select.dispatchEvent(new Event("change"));
  btn("补做盲读")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("发布后补测 · reader"));
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"blind_read",snapshot:"frozen",model:"reader"});
  expect(btn("补做盲读")).toBeUndefined();
  const routing={snapshot:"route",model:"reader",rows:[{action:"later",reason:"后文介绍条件",missing:"调用条件改变",targets:["B"],
    citations:[{id:"E1",article:"A",text:"当前结果固定"}]}]};
  request.mockResolvedValueOnce(routing.rows).mockResolvedValueOnce({...book,articles:[
    {...article,teaching:{points:[],blind_read:result,routing}},
    {...article,key:"B",reference:"b/c/B",title:"后续篇目",summary:null}]});
  btn("分流盲读追问")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("分流建议 · 后文承接"));
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"route_questions",snapshot:"v2",model:"reader"});
  expect(dialog.textContent).toContain("尚需解释 · 调用条件改变");
  expect(dialog.textContent).toContain("后续篇目");
  expect(dialog.textContent).toContain("已有依据 E1 · 第一篇 · 「当前结果固定」");
  expect(btn("分流盲读追问")).toBeUndefined();
  const active={...book,articles:[{...article,teaching:{points:[],blind_read:result}},
    {...article,key:"B",reference:"b/c/B",title:"后续篇目",summary:{recap:"函数体直接返回固定值。"}}]};
  const plan={origin:"A",index:0,can_split:true,snapshot:"assigned",verified:0,complete:false,
    targets:[{key:"B",goal:"返回依据",status:"pending",supplied:true,version:"v3",assessment:{snapshot:"local"}}]};
  request.mockResolvedValueOnce({saved:true}).mockResolvedValueOnce({...active,reader_plans:[plan]});
  btn("加入写作计划")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("承接计划 · 已核验 0 / 1"));
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"assign_question",question:0,snapshot:"route"});
  expect(dialog.textContent).toContain("本版本写作材料已包含该疑问");
  expect(btn("联合评估原问题")).toBeUndefined();
  const split={...plan,designer:"reader",snapshot:"refined",targets:[{...plan.targets[0],
    preflight:{"B#example":{boundaries:["L1 · n >= limit · 两边相等时，此比较为真"],warning:"检查阈值"}},
    checks:{"B#example":{question:"调用返回什么？",criterion:"找出常量和返回语句的关系",basis:"原始目录条件"}}}]};
  request.mockResolvedValueOnce({saved:true}).mockResolvedValueOnce({...active,reader_plans:[split]});
  btn("细化子问题")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("验收标准 · 找出常量和返回语句的关系"));
  expect(dialog.textContent).toContain("原始目录条件");
  expect(dialog.textContent).toContain("源码预检 · L1 · n >= limit");
  expect(dialog.textContent).toContain("需要核对 · 检查阈值");
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"split_question",question:0,snapshot:"assigned",model:"reader"});
  const audit={model:"reader",revision:"abc123",focus:{path:"a.c",start:1,end:1},
    items:{"B#example":{label:"supported",boundaries:["L1 · n >= limit · 两边相等时，此比较为真"],reason:"返回语句给出固定值",quotes:[{line:1,text:"return 64;"}]}}};
  request.mockResolvedValueOnce({}).mockResolvedValueOnce({...active,reader_plans:[{...split,targets:[{...split.targets[0],preflight:undefined,source_audit:audit,can_revise:true}]}]});
  btn("复核本篇源码")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("源码支持 · 返回语句给出固定值"));
  expect(dialog.textContent).toContain("L1  return 64;");
  expect(dialog.textContent).toContain("L1 · n >= limit · 两边相等时，此比较为真");
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"audit_source",question:0,snapshot:"refined",target:"B",model:"reader"});
  btn("局部修订")!.click();
  request.mockResolvedValueOnce({question:"调用后拿到哪个数？",criterion:"从返回语句找出结果。",warning:"核对等号"});
  btn("生成本题建议")!.click();
  await vi.waitFor(()=>expect(dialog.querySelector("textarea")?.value).toBe("调用后拿到哪个数？"));
  expect(dialog.textContent).toContain("建议需要修正 · 核对等号");
  const edited=dialog.querySelector("textarea")!;
  edited.value="实际拿到哪个数？";
  edited.dispatchEvent(new Event("input"));
  expect(dialog.textContent).not.toContain("建议需要修正");
  request.mockRejectedValueOnce(new Error("未通过源码复核"));
  btn("复核并保存本题")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("未通过源码复核"));
  expect(dialog.querySelector("textarea")?.value).toBe("实际拿到哪个数？");
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"revise_check",question:0,snapshot:"refined",target:"B",check:"B#example",model:"reader",
     draft:{question:"实际拿到哪个数？",criterion:"从返回语句找出结果。"}});
  btn("取消修订")!.click();
  const assessed={...split,sufficient:1,joint:{snapshot:"joint"},targets:[{...split.targets[0],
    assessment:{snapshot:"local2",result:{label:"sufficient",model:"reader",reason:"说明了返回依据",gap:"",checks:{"B#example":["E1"]},
      quotes:[{article:1,id:"E1",text:"函数体直接返回固定值。"}]}}}]};
  request.mockResolvedValueOnce({}).mockResolvedValueOnce({...active,reader_plans:[assessed]});
  btn("评估本篇回答")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("本篇评估 · 回答充分"));
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"assess_answer",question:0,snapshot:"local",target:"B",model:"reader"});
  expect(dialog.textContent).toContain("核对原文 · 1 处");
  expect(dialog.textContent).toContain("对应引文 · E1");
  const checked={...assessed,joint:{snapshot:"joint2",result:{label:"partial",model:"reader",
    reason:"仍有未解释的边界",gap:"未说明条件变化",quotes:assessed.targets[0].assessment.result.quotes}}};
  request.mockResolvedValueOnce({}).mockResolvedValueOnce({...active,reader_plans:[checked]});
  btn("联合评估原问题")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("联合评估 · 覆盖不全"));
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"assess_answer",question:0,snapshot:"joint",target:null,model:"reader"});
  expect(dialog.textContent).toContain("待补充 · 未说明条件变化");
  expect(dialog.textContent).toContain("已核验 0 / 1");
  const prompt=vi.spyOn(window,"prompt").mockReturnValue("函数体直接返回固定值。");
  request.mockResolvedValueOnce({saved:true}).mockResolvedValueOnce({...active,reader_plans:[
    {...checked,verified:1,complete:true,targets:[{...plan.targets[0],status:"verified",quote:"函数体直接返回固定值。"}]}]});
  btn("核验本篇回答")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("已核验 1 / 1 · 已完成"));
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"review_answer",question:0,snapshot:"refined",target:"B",version:"v3",quote:"函数体直接返回固定值。"});
  prompt.mockRestore();
  dialog.remove();
});

it("先修试读区分待讲目标和前文解释，绑定当前材料",async()=>{
  HTMLDialogElement.prototype.showModal=function(){this.open=true};
  const root=task("R",null);
  const readiness={snapshot:"input1",prior:[],pending:["A"]};
  const teaching={opening:{question:"缓存没命中怎么办？",scene:"第一次读取"},points:[],prerequisites:[],source:{path:"a.c",start:1,end:3},readiness};
  const article={reference:"b/c/B",key:"B",title:"缓存",question:"如何读取缓存？",after:[],suggestions:[],summary:null,teaching};
  const result={question:"手边没找到，还能再找一次吗？",items:[{term:"缓存",action:"introduce",article:"",reason:"先解释手边存放的内容。"}]};
  const book={book:"b",revision:"abc",planning:[],articles:[article]};
  request.mockReset().mockResolvedValueOnce(book).mockResolvedValueOnce(["reader"]).mockResolvedValueOnce({saved:true})
    .mockResolvedValueOnce({...book,articles:[{...article,teaching:{...teaching,readiness:{...readiness,result,model:"reader"}}}]});
  showTaskContext(root,[root],vi.fn());
  const dialog=Array.from(document.querySelectorAll("dialog")).at(-1)!;
  const btn=(label:string)=>Array.from(dialog.querySelectorAll("button")).find(b=>b.textContent?.startsWith(label));
  await vi.waitFor(()=>expect(btn("知识点依赖")).toBeTruthy());
  btn("知识点依赖")!.click();
  expect(dialog.textContent).toContain("开场规划 · 缓存没命中怎么办？");
  expect(dialog.textContent).toContain("主例条件 · 第一次读取");
  expect(dialog.textContent).toContain("尚无有效讲解 1 篇");
  btn("加载先修试读模型")!.click();
  await vi.waitFor(()=>expect(btn("先修试读")?.disabled).toBe(true));
  const select=dialog.querySelector<HTMLSelectElement>('[aria-label="先修试读模型"]')!;
  select.value="reader";
  select.dispatchEvent(new Event("change"));
  btn("先修试读")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("本篇简释 · 缓存"));
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/B/review",
    {action:"check_readiness",snapshot:"input1",model:"reader"});
});

it("理解验收按角色请求，展示独立作答和局部建议",async()=>{
  HTMLDialogElement.prototype.showModal=function(){this.open=true};
  const root=task("R",null);
  const exam={snapshot:"current",terms:1};
  const article={reference:"b/c/A",key:"A",title:"缓存",question:"如何读取缓存？",after:[],suggestions:[],summary:{},teaching:{points:[],comprehension:exam}};
  const book={book:"b",revision:"abc",planning:[],articles:[article]};
  const result={status:"revise",novice:"reader",teacher:"judge",question:"第一次没找到怎么办？",exercise:"还有机会吗？",
    learner:{retell:"第一次没有取到。",response:"不确定还能不能取。",stuck:"没找到后续判断。"},
    rows:[{id:"T1",goal:{term:"缓存",action:"introduce"},label:"revise",reason:"缺少再次尝试的说明。",fix:"在第一次失败后补充第二步。",quotes:[{field:"explanation",text:"先从手边取一次。",related:["T2"]}]},
      {id:"T2",goal:{term:"备用位置",action:"introduce"},label:"revise",reason:"缺少具体指代。",fix:"交代备用位置的含义。",quotes:[{field:"explanation",text:"先从手边取一次。",related:["T1"]}]}]};
  request.mockReset().mockResolvedValueOnce(book).mockResolvedValueOnce(["reader","judge"]).mockResolvedValueOnce(result)
    .mockResolvedValueOnce({...book,articles:[{...article,teaching:{points:[],comprehension:{...exam,result}}}]});
  showTaskContext(root,[root],vi.fn());
  const dialog=Array.from(document.querySelectorAll("dialog")).at(-1)!;
  const btn=(label:string)=>Array.from(dialog.querySelectorAll("button")).find(b=>b.textContent?.startsWith(label));
  await vi.waitFor(()=>expect(btn("理解验收")).toBeTruthy());
  btn("理解验收")!.click();
  btn("加载验收模型")!.click();
  await vi.waitFor(()=>expect(btn("开始验收")?.disabled).toBe(true));
  for(const [role,m] of [["初学者","reader"],["教师","judge"]]){
    const select=dialog.querySelector<HTMLSelectElement>('[aria-label="'+role+'模型"]')!;
    select.value=m;
    select.dispatchEvent(new Event("change"));
  }
  btn("开始验收")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("读者卡点 · 没找到后续判断。"));
  expect(dialog.textContent).toContain("修改建议 · 在第一次失败后补充第二步。");
  expect(dialog.textContent).toContain("核对原文 · 讲解");
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"check_comprehension",snapshot:"current",model:"reader",teacher:"judge"});
  const edit={replacement:"第一次失败后再查备用位置。",question:"如果备用也没有呢？",answer:"不能从缓存中取到。"};
  const trial={...result,status:"pass",rows:result.rows.map(c=>({...c,label:"pass"}))};
  const repair={item:"T1",related:["T2"],field:"explanation",before:"先从手边取一次。",edit,trials:[trial,trial]};
  request.mockResolvedValueOnce({saved:true}).mockResolvedValueOnce({...book,articles:[{...article,
    teaching:{points:[],comprehension:{...exam,snapshot:"latest",result,repair}}}]});
  expect(dialog.textContent).toContain("一并修订 · 备用位置");
  btn("合并修订本段 2 项")!.click();
  await vi.waitFor(()=>expect(btn("审核技术事实差异")?.disabled).toBe(false));
  expect(dialog.textContent).toContain("同段修订 · 备用位置");
  expect(dialog.textContent).toContain("原题 · 通过　新题 · 通过");
  expect(btn("人工确认并转入修订稿")?.disabled).toBe(true);
  const audit={passed:true,model:"judge",revision:"abc",rows:[{key:"changes",label:"supported",reason:"再次尝试有源码依据",quotes:[{at:"a.c:3",code:"return retry();"}]}]};
  request.mockResolvedValueOnce({saved:true}).mockResolvedValueOnce({...book,articles:[{...article,
    teaching:{points:[],comprehension:{...exam,snapshot:"audited",result,repair:{...repair,audit,field:"introduction",before:"没找到后还会再查吗？",can_rephrase:true}}}}]});
  btn("审核技术事实差异")!.click();
  await vi.waitFor(()=>expect(btn("人工确认并转入修订稿")?.disabled).toBe(false));
  expect(dialog.textContent).toContain("return retry();");
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"repair_comprehension",step:"audit",snapshot:"latest",model:"reader",teacher:"judge"});
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"repair_comprehension",step:"suggest",snapshot:"current",model:"reader",teacher:"judge",item:"T1",field:"explanation"});
  request.mockResolvedValueOnce({saved:false,preview:"第一处没找到，还会去哪里找？",issues:[
    {kind:"payoff",quote:"哪里找",reason:"正文缺少位置。",question:"下一处在哪？"}]});
  expect(btn("用白话改写开场并复测")?.disabled).toBe(false);
  expect(btn("协同修订开场和讲解")?.disabled).toBe(false);
  btn("按目录主问题重写开场")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("下一处在哪？"));
  expect(request.mock.calls.at(-1)![2]).toMatchObject({step:"align_opening",snapshot:"audited",teacher:"judge",model:"reader"});
  const whole={saved:false,preview:"请求怎样返回？",body_before:"旧讲解。",lead:"整段候选讲解。",
    blueprint:{goal:"请求怎样返回？",scene:"一次请求",reader:"基础编程",misconception:"误以为一定成功",
      questions:["请求交给谁？","返回给谁？"],later:"缓存清理",earlier:[{key:"lesson-1",recap:"前文提过一次请求",bridge:{
        transfer:{path:"a.c",line:4,code:"return send(n, &slow);"},
        receive:{path:"b.h",line:6,code:"send(int n, int (*fn)(int))"},
        preceding_attempt:{path:"b.h",line:7,code:"ret = first(n);\nif (ret) return ret;"},
        invoke:{path:"b.h",line:12,code:"return fn(n);"}}}]},issues:[]};
  request.mockResolvedValueOnce(whole);
  btn("按教学设计重写整段")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("教学设计与问题链 · 2 步"));
  expect(dialog.textContent).toContain("前一次尝试 · b.h 第 7 行");
  expect(dialog.textContent).toContain("ret = first(n);\nif (ret) return ret;");
  expect(dialog.textContent).toContain("调用并返回 · b.h 第 12 行");
  expect(dialog.textContent).toContain("return send(n, &slow);");
  expect(dialog.textContent).toContain("前文提过一次请求");
  expect(dialog.textContent).not.toContain("选择关联原句");
  const wholeBox=Array.from(dialog.querySelectorAll("textarea")).find(t=>t.value===whole.lead)!;
  wholeBox.value="编辑修改后的完整讲解。";
  wholeBox.dispatchEvent(new Event("input"));
  request.mockRejectedValueOnce(new Error("整段审核未通过"));
  btn("复测整段试改")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("整段审核未通过"));
  const submission=request.mock.calls.at(-1)![2] as {step:string;draft:unknown};
  expect(submission.step).toBe("rewrite_explanation");
  expect(submission.draft).toEqual({opening:whole.preview,explanation:wholeBox.value});
  expect(Array.from(dialog.querySelectorAll("textarea")).some(t=>t.value===wholeBox.value)).toBe(true);
  request.mockResolvedValueOnce({saved:false,preview:"还会去哪里找？",lead:"先从最近的位置取。",body_before:"入口开始查询。先找原位置。查那里。",
    decisions:{introduction:{arbitration:{model:"judge",rulings:{"还会去哪里找":{level:"answered",reason:"后文已解答。",field:"explanation",evidence:"后面会再查备用位置",retell:"下一次查备用位置"}}}},
      explanation:{arbitration_error:"缺少有效引文"}},clarify:{quote:"查那里",replacement:"查备用位置"},issues:[
    {field:"explanation",kind:"clarity",quote:"最近的位置",reason:"缺少具体对象。",question:"哪一个位置？"}]});
  btn("协同修订开场和讲解")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("讲解试加 · 先从最近的位置取。"));
  expect(request.mock.calls.at(-1)![2]).toMatchObject({step:"pair_opening",snapshot:"audited"});
  expect(dialog.textContent).toContain("讲解 · 术语与动作");
  expect(dialog.textContent).toContain("试改 · 查备用位置");
  expect(dialog.textContent).toContain("正文已解答 · 还会去哪里找");
  expect(dialog.textContent).toContain("读者复述 · 下一次查备用位置");
  expect(dialog.textContent).toContain("讲解复核未完成，保留原意见");
  const picker=Array.from(dialog.querySelectorAll("select")).find(s=>s.value==="查那里")!;
  picker.value="先找原位置。";
  picker.dispatchEvent(new Event("change"));
  const sentence=Array.from(dialog.querySelectorAll("textarea")).find(t=>t.value==="先找原位置。")!;
  sentence.value="先查看当前桶。";
  sentence.dispatchEvent(new Event("input"));
  const other=Array.from(dialog.querySelectorAll("select")).find(s=>s.parentElement?.textContent?.startsWith("选择关联原句"))!;
  other.value="先找原位置。";
  other.dispatchEvent(new Event("change"));
  expect(btn("复测这两段试改")!.disabled).toBe(true);
  expect(dialog.textContent).toContain("两处原句重叠");
  other.value="查那里。";
  other.dispatchEvent(new Event("change"));
  const related=Array.from(dialog.querySelectorAll("textarea")).find(t=>t.value==="查那里。")!;
  related.value="没找到再查备用位置。";
  related.dispatchEvent(new Event("input"));
  expect(btn("复测这两段试改")!.disabled).toBe(false);
  expect(dialog.textContent).toContain("入口开始查询。先查看当前桶。没找到再查备用位置。");
  const leadBox=Array.from(dialog.querySelectorAll("textarea")).find(t=>t.value==="先从最近的位置取。")!;
  leadBox.value="先查当前线程的缓存。";
  leadBox.dispatchEvent(new Event("input"));
  request.mockRejectedValueOnce(new Error("模拟依据不足"));
  btn("复测这两段试改")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("模拟依据不足"));
  expect(request.mock.calls.at(-1)![2]).toMatchObject({step:"pair_opening",draft:{lead:leadBox.value,opening:"还会去哪里找？",clarify:{quote:"先找原位置。",replacement:sentence.value},companion:{quote:"查那里。",replacement:related.value}}});
  expect(Array.from(dialog.querySelectorAll("textarea")).some(t=>t.value===leadBox.value)).toBe(true);
  expect(dialog.querySelector("textarea")!.value).toBe(edit.replacement);
  const pedagogy={model:"reader",answers:[{question:"没找到后还会再查吗？",
    answer:{label:"pass",field:"explanation",quote:"第一次失败后再查备用位置。",reason:"后文说明了如何再次查找。"}}],checks:{
    clarity:{label:"pass",quote:"第一次失败",reason:"取值动作明确。",fix:""},
    additional:[{label:"revise",quote:"备用位置",reason:"没说明去哪里再查。",fix:"备用位置具体在哪里？"}],
    optional_branches:["第一次失败"],
    focus:{label:"pass",quote:"第一次失败",reason:"围绕首次读取展开。",fix:""}}};
  request.mockResolvedValueOnce({saved:true}).mockResolvedValueOnce({...book,articles:[{...article,
    teaching:{points:[],comprehension:{...exam,snapshot:"checked",result,repair:{...repair,audit,pedagogy}}}}]});
  btn("独立试读本段")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("读者疑问 · 备用位置具体在哪里？"));
  expect(dialog.textContent).toContain("开场设问 · 已回答");
  expect(dialog.textContent).toContain("讲解原文 · 第一次失败后再查备用位置。");
  expect(dialog.textContent).toContain("试读认为可后移 · 第一次失败");
  expect(dialog.textContent).toContain("术语与动作 2/2 · 建议修改");
  expect(btn("人工确认并转入修订稿")?.disabled).toBe(true);
  request.mockResolvedValueOnce({saved:false,preview:"另一个候选段落。",issues:[
    {kind:"clarity",quote:"候选段落",reason:"缺少具体位置。",question:"下一次查什么？"}]});
  btn("按试读意见修订并复测一次")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("下一次查什么？"));
  expect(request.mock.calls.at(-1)![2]).toMatchObject({step:"resolve_teaching",snapshot:"checked"});
  expect(dialog.querySelector("textarea")!.value).toBe(edit.replacement);
  Array.from(dialog.querySelectorAll("label")).find(l=>l.textContent?.includes("已核对教学"))!.querySelector("input")!.click();
  expect(btn("人工确认并转入修订稿")?.disabled).toBe(false);
  const area=dialog.querySelector("textarea")!;
  area.value+="再解释。";
  area.dispatchEvent(new Event("input"));
  expect(btn("人工确认并转入修订稿")?.disabled).toBe(true);
  expect(dialog.textContent).toContain("内容已修改，需重新复测");
  expect(btn("按试读意见修订并复测一次")?.disabled).toBe(true);

});

it("源码事实按篇提取，区分旧稿补查和修订引用",async()=>{
  HTMLDialogElement.prototype.showModal=function(){this.open=true};
  const root=task("R",null);
  const audit={revision:"abc",rows:[{key:"changes",reason:"检查返回值",quotes:[{at:"a.c:3"}]}]};
  const article={reference:"b/c/A",key:"A",title:"入口",question:"返回什么？",after:[],suggestions:[],summary:{},teaching:{points:[],comprehension:{repair:{audit}}}};
  request.mockReset().mockResolvedValueOnce({book:"b",revision:"abc",planning:[],articles:[article]})
    .mockResolvedValueOnce({revision:"abc",parsed:true,omitted:0,supplied:false,claim_snapshot:"s1",
      rows:[{id:"f",kind:"返回",at:"a.c:3",code:"return 64;",note:"常量返回",annotation:"结果固定"}]});
  showTaskContext(root,[root],vi.fn());
  const dialog=Array.from(document.querySelectorAll("dialog")).at(-1)!;
  const btn=(label:string)=>Array.from(dialog.querySelectorAll("button")).find(b=>b.textContent?.startsWith(label));
  await vi.waitFor(()=>expect(btn("源码事实清单")).toBeTruthy());
  btn("源码事实清单")!.click();
  expect(request).toHaveBeenCalledTimes(1);
  btn("提取源码事实")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("发布稿行注释 · 结果固定"));
  expect(dialog.textContent).toContain("按当前目录补查");
  expect(dialog.textContent).toContain("修订审核引用 · 新增与改写 · 检查返回值");
  expect(request).toHaveBeenLastCalledWith("POST","/api/books/b/manuscript/c/A/review",{action:"source_inventory",revision:"abc"});
  const claim={model:"reviewer",finding:{label:"wrong",field:"recap",quote:"函数总会返回零。",reason:"源码返回固定的六十四。"}};
  request.mockResolvedValueOnce(["reviewer"]).mockResolvedValueOnce({revision:"abc",parsed:true,claim_snapshot:"s2",
    rows:[{id:"f",priority:{level:"core",reason:"主问题"},kind:"返回",at:"a.c:3",code:"return 64;",note:"常量返回",claim},
      {id:"g",priority:{level:"support",parent:"f",reason:"结合返回讲解"},kind:"调用",at:"a.c:3",code:"helper()",note:"普通调用"},
      {id:"h",priority:{level:"support",reason:"简述"},kind:"调用",at:"a.c:4",code:"other()",note:"争议调用",claim}]});
  btn("加载正文核验模型")!.click();
  await vi.waitFor(()=>expect(btn("核验下一批")?.disabled).toBe(true));
  const select=dialog.querySelector<HTMLSelectElement>('[aria-label="正文核验模型"]')!;
  select.value="reviewer";select.dispatchEvent(new Event("change"));
  btn("核验下一批")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("解释错误 · 返回"));
  expect(dialog.textContent).toContain("小结 · 函数总会返回零。");
  expect(dialog.textContent).toContain("核心已解释 0 / 1");
  expect(dialog.textContent).toContain("合并讲解 · 返回 · a.c:3");
  btn("只看核心与争议")!.click();
  expect(dialog.textContent).not.toContain("普通调用");
  expect(dialog.textContent).toContain("争议调用");
  btn("显示全部事实")!.click();
  expect(dialog.textContent).toContain("普通调用");
  expect(dialog.textContent).toContain("先在理解验收中完成本篇试读");
  expect(request).toHaveBeenLastCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"check_source_claims",revision:"abc",snapshot:"s1",model:"reviewer"});

});

it.each(["fresh","restored","failed"])("更新失效先修后按最新材料决定是否验收 %s", async mode=>{
  HTMLDialogElement.prototype.showModal=function(){this.open=true};
  const root=task("R",null);
  const article={reference:"b/c/A",key:"A",title:"缓存",question:"如何读取缓存？",after:[],suggestions:[],summary:{}};
  const context=(fresh:boolean)=>({book:"b",revision:"abc",planning:[],articles:[{...article,teaching:{
    points:[],readiness:{snapshot:"ready",stale:!fresh,prior:[],pending:[],result:fresh?{items:[]}:undefined},
    comprehension:{snapshot:fresh?"new":"old",terms:1,stale:!fresh,previous_repair:!fresh,
      result:fresh&&mode==="restored"?{status:"pass",learner:{},rows:[]}:undefined}
  }}]});
  request.mockReset().mockResolvedValueOnce(context(false)).mockResolvedValueOnce(["reader"]);
  if(mode==="failed")request.mockRejectedValueOnce(new Error("offline"));
  else request.mockResolvedValueOnce({}).mockResolvedValueOnce(context(true))
    .mockResolvedValueOnce({}).mockResolvedValueOnce(context(true));
  showTaskContext(root,[root],vi.fn());
  const dialog=Array.from(document.querySelectorAll("dialog")).at(-1)!;
  const btn=(name:string)=>Array.from(dialog.querySelectorAll("button")).find(b=>b.textContent?.startsWith(name));
  await vi.waitFor(()=>expect(btn("理解验收")).toBeTruthy());
  btn("理解验收")!.click();
  expect(dialog.textContent).toContain("归档旧记录");
  btn("加载验收模型")!.click();
  await vi.waitFor(()=>expect(btn("更新先修并验收")).toBeTruthy());
  const select=dialog.querySelector<HTMLSelectElement>('[aria-label="初学者模型"]')!;
  select.value="reader";
  select.dispatchEvent(new Event("change"));
  btn("更新先修并验收")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain(
    mode==="failed"?"offline":mode==="restored"?"重新验收":"开始验收"));
  const posts=request.mock.calls.filter(([verb])=>verb==="POST").map(call=>call[2]);
  expect(posts).toEqual([{action:"check_readiness",snapshot:"ready",model:"reader"},
    ...(mode==="fresh"?[{action:"check_comprehension",snapshot:"new",model:"reader",teacher:"reader"}]:[])]);
  dialog.remove();
});

it("使用角色默认模型，改选初学者后避免教师和初学者重复", async()=>{
  HTMLDialogElement.prototype.showModal=function(){this.open=true};
  const root=task("R",null);
  const article={reference:"b/c/A",key:"A",title:"缓存",question:"如何读取缓存？",after:[],suggestions:[],summary:{},
    teaching:{points:[],comprehension:{snapshot:"current",terms:1}}};
  request.mockReset().mockResolvedValueOnce({book:"b",revision:"abc",planning:[],articles:[article]})
    .mockResolvedValueOnce({models:["other","judge","reader"],novice:"reader",teacher:"judge"});
  showTaskContext(root,[root],vi.fn());
  const dialog=Array.from(document.querySelectorAll("dialog")).at(-1)!;
  const btn=(name:string)=>Array.from(dialog.querySelectorAll("button")).find(b=>b.textContent?.startsWith(name));
  await vi.waitFor(()=>expect(btn("理解验收")).toBeTruthy());
  btn("理解验收")!.click();
  btn("加载验收模型")!.click();
  const select=(name:string)=>dialog.querySelector<HTMLSelectElement>('[aria-label="'+name+'模型"]')!;
  await vi.waitFor(()=>expect(select("教师")?.value).toBe("judge"));
  expect(select("初学者").value).toBe("reader");
  const novice=select("初学者");
  novice.value="judge";
  novice.dispatchEvent(new Event("change"));
  expect(select("教师").value).toBe("other");
  expect(Array.from(select("教师").options).map(o=>o.value)).not.toContain("judge");
  dialog.remove();
});

it.each(["local","manual","changed"])("按复测卡点迭代一次 · %s",async mode=>{
  HTMLDialogElement.prototype.showModal=function(){this.open=true};
  const root=task("R",null);
  const learner={retell:"返回固定的值。",response:"返回值不会改变。",stuck:"为什么不会改变？"};
  const result={status:"unsure",learner,rows:[],novice:"reader",teacher:"judge"};
  const edit={replacement:"直接返回常量。",question:"下一次呢？",answer:"仍是同一个常量。"};
  const plan={item:"retell",field:"explanation",before:"返回六十四。",edit,trials:[result,result]};
  const next={...edit,replacement:"直接返回一枚常量，参数不会影响它。"};
  const book=(snapshot:string)=>({revision:"abc",book:"b",planning:[],articles:[{reference:"b/c/A",key:"A",
    title:"返回值",question:"返回多少？",after:[],suggestions:[],summary:{},teaching:{points:[],comprehension:{
      snapshot,terms:0,result,repair:snapshot==="old"?plan:{...plan,edit:next,trials:null}
    }}}]});
  request.mockReset().mockResolvedValueOnce(book("old"))
    .mockResolvedValueOnce({models:["reader","judge"],novice:"reader",teacher:"judge"});
  if(mode==="manual")request.mockResolvedValueOnce({saved:false,advice:{route:"manual",reason:"缺少源码依据",model:"judge"}});
  else request.mockResolvedValueOnce({saved:true,snapshot:"new"}).mockResolvedValueOnce(book(mode==="local"?"new":"other"))
    .mockRejectedValueOnce(new Error("offline"));
  showTaskContext(root,[root],vi.fn());
  const dialog=Array.from(document.querySelectorAll("dialog")).at(-1)!;
  const btn=(name:string)=>Array.from(dialog.querySelectorAll("button")).find(b=>b.textContent?.startsWith(name));
  await vi.waitFor(()=>expect(btn("理解验收")).toBeTruthy());
  btn("理解验收")!.click();
  btn("加载验收模型")!.click();
  await vi.waitFor(()=>expect(btn("按卡点修订")?.disabled).toBe(false));
  const box=dialog.querySelector("textarea")!;
  box.value="已修改";box.dispatchEvent(new Event("input"));
  expect(btn("按卡点修订")!.disabled).toBe(true);
  box.value=edit.replacement;box.dispatchEvent(new Event("input"));
  btn("按卡点修订")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain(
    mode==="manual"?"缺少源码依据":mode==="changed"?"候选稿已变化":"候选段已保存，复测未完成"));
  const posts=request.mock.calls.filter(([verb])=>verb==="POST").map(c=>c[2]);
  expect(posts.map(p=>p.step)).toEqual(mode==="local"?["iterate","retest"]:["iterate"]);
  if(mode==="local")expect(posts[1]).toMatchObject({snapshot:"new",draft:next,model:"reader",teacher:"judge"});
  dialog.remove();
});

it.each(["omissions","answer","unsure"])("仅正文技术冲突可自动复核 · %s", async kind=>{
  HTMLDialogElement.prototype.showModal=function(){this.open=true};
  const root=task("R",null);
  const learner={retell:"返回固定的值。",response:"返回值不会改变。",stuck:""};
  const result={status:"pass",learner,rows:[],novice:"reader",teacher:"judge"};
  const edit={replacement:"只有一个返回条件。",question:"下一次呢？",answer:"仍是同一个常量。"};
  const finding={key:kind==="answer"?"answer":"omissions",label:kind==="unsure"?"unsure":"conflict",
    reason:"缺少另一个分支",quotes:[],basis:kind==="omissions"?{kind:"exclusive",quote:edit.replacement}:null};
  const repair={item:"retell",field:"explanation",before:"返回六十四。",edit,trials:[result,result],
    audit:{model:"judge",revision:"abc",passed:false,rows:[finding]}};
  const book={revision:"abc",book:"b",planning:[],articles:[{reference:"b/c/A",key:"A",title:"返回值",
    question:"返回多少？",after:[],suggestions:[],summary:{},teaching:{points:[],comprehension:{
      snapshot:"old",terms:0,result,repair}}}]};
  request.mockReset().mockResolvedValueOnce(book)
    .mockResolvedValueOnce({models:["reader","judge","reviewer"],novice:"reader",teacher:"judge"})
    .mockRejectedValueOnce(new Error("复测未通过，保留原方案"));
  showTaskContext(root,[root],vi.fn());
  const dialog=Array.from(document.querySelectorAll("dialog")).at(-1)!;
  const btn=(name:string)=>Array.from(dialog.querySelectorAll("button")).find(b=>b.textContent?.startsWith(name));
  await vi.waitFor(()=>expect(btn("理解验收")).toBeTruthy());
  btn("理解验收")!.click();
  btn("加载验收模型")!.click();
  await vi.waitFor(()=>expect(btn("重新审核技术事实差异")).toBeTruthy());
  if(kind==="omissions"){
    expect(dialog.textContent).toContain("穷举表述 · 只有一个返回条件");
    const auditor=dialog.querySelector<HTMLSelectElement>('[aria-label="技术审核模型"]')!;
    auditor.value="reviewer";
    auditor.dispatchEvent(new Event("change"));
    btn("修正技术冲突")!.click();
    await vi.waitFor(()=>expect(dialog.textContent).toContain("复测未通过，保留原方案"));
    expect(request.mock.calls.at(-1)![2]).toMatchObject({step:"resolve_conflict",snapshot:"old",model:"reader",teacher:"judge",auditor:"reviewer"});
    const box=dialog.querySelector("textarea")!;
    expect(box.value).toBe(edit.replacement);
    box.value="自己修改";box.dispatchEvent(new Event("input"));
    expect(btn("修正技术冲突")?.disabled).toBe(true);
  }else expect(btn("修正技术冲突")).toBeUndefined();
  dialog.remove();
});

it("协同修订保留初审意见，证据充分的设问可转人工确认",async()=>{
  HTMLDialogElement.prototype.showModal=function(){this.open=true};
  const root=task("R",null);
  const learner={retell:"入口交回处理结果。",response:"会返回结果。",stuck:""};
  const trial={status:"pass",rows:[],learner,teacher:"judge",novice:"reader",exercise:"返回什么？"};
  const clarity={quote:"把谁的结果交回",label:"revise",reason:"可能需要明确接收者。",fix:"究竟交回谁的结果？"};
  const focus={quote:"入口",label:"pass",reason:"符合主问题。",fix:""};
  const ruling={level:"answered",field:"explanation",reason:"正文已给出答案。",evidence:"入口交回处理结果。",retell:learner.retell};
  const repair={field:"introduction",item:"T1",before:"请求如何传递？",edit:{replacement:"入口把谁的结果交回程序？",question:"哪一步返回？",answer:"最后一步。"},
    trials:[trial,trial],audit:{passed:true,rows:[],model:"judge",revision:"abc"},lead:{before:"讲解。",text:"入口负责转交。",review:{model:"reader"}},
    pedagogy:{model:"reader",checks:{clarity,focus},arbitration:{model:"judge",rulings:{[clarity.quote]:ruling}}}};
  const article={reference:"b/c/A",key:"A",title:"入口",question:"返回什么？",after:[],suggestions:[],summary:{},
    teaching:{points:[],comprehension:{snapshot:"tested",terms:0,result:{...trial,question:"返回什么？"},repair}}};
  request.mockReset().mockResolvedValueOnce({book:"b",revision:"abc",planning:[],articles:[article]});
  showTaskContext(root,[root],vi.fn());
  const dialog=Array.from(document.querySelectorAll("dialog")).at(-1)!;
  const btn=(label:string)=>Array.from(dialog.querySelectorAll("button")).find(b=>b.textContent?.startsWith(label));
  await vi.waitFor(()=>expect(btn("理解验收")).toBeTruthy());
  btn("理解验收")!.click();
  expect(dialog.textContent).toContain("正文已解答 · 把谁的结果交回");
  expect(dialog.textContent).toContain(clarity.reason);
  expect(btn("人工确认并转入修订稿")?.disabled).toBe(false);
});

it("整篇试读只发送独立版本和初学者模型，保留复述结果",async()=>{
  HTMLDialogElement.prototype.showModal=function(){this.open=true};
  const root=task("R",null);
  const exam={snapshot:"current",terms:1,whole:{snapshot:"page1"}};
  const article={reference:"b/c/A",key:"A",title:"缓存",question:"如何读取缓存？",after:[],suggestions:[],summary:{},teaching:{points:[],comprehension:exam}};
  const book={book:"b",revision:"abc",planning:[],articles:[article]};
  const whole={snapshot:"page2",model:"reader",rows:[{title:"图文一致",label:"revise",reason:"箭头指错对象",fix:"改为返回给入口",quotes:[{line:7,text:"a --> b"}]},{title:"重复",target:"example_reason",label:"revise",reason:"重复讲解",fix:"简化",quotes:[{line:8,text:"示例"}]}]};
  request.mockReset().mockResolvedValueOnce(book).mockResolvedValueOnce({models:["reader","teacher"],novice:"reader",teacher:"teacher"})
    .mockResolvedValueOnce({saved:true}).mockResolvedValueOnce({...book,articles:[{...article,teaching:{points:[],comprehension:{...exam,whole}}}]});
  showTaskContext(root,[root],vi.fn());
  const dialog=Array.from(document.querySelectorAll("dialog")).at(-1)!;
  const btn=(label:string)=>Array.from(dialog.querySelectorAll("button")).find(b=>b.textContent?.startsWith(label));
  await vi.waitFor(()=>expect(btn("理解验收")).toBeTruthy());
  btn("理解验收")!.click();
  btn("加载验收模型")!.click();
  await vi.waitFor(()=>expect(btn("整篇试读")?.disabled).toBe(false));
  btn("整篇试读")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("发布稿第 7 行 · a --> b"));
  expect(dialog.textContent).toContain("建议 · 改为返回给入口");
  request.mockResolvedValueOnce({before:"示例",after:"精简",editor:"teacher",saved:false,blind:{model:"reader",function:"ready",before:{status:"match",answer:{scope:"共享",quote:"",reason:"凭经验"}},after:{status:"unknown",answer:{scope:"无法确定",quote:"",reason:"缺少说明"}},repair:{addition:"各线程读同一个变量。",example:"补写的示例",original:{error:"超时"},question:"返回什么？",consistency:{
    reader:"reader",teacher:"teacher",question:"谁的状态？",evidence:"各线程读同一个变量。",answer:"共享。又无法确定。",
    report:{issues:["状态归属存疑"],rows:[{text:"共享。",claims:["共享"]},{text:"又无法确定。",claims:["归属不明"]}]}
  },boundary:{rows:[
    {question:"两次结果一定一样吗？",answer:{verdict:"能推出",reason:"同一个变量",quote:"各线程"},expected:"不能推出",why:"读取时间不同",status:"conflict"},
    {question:"一定为真吗？",answer:{verdict:"不能推出",reason:"可能为假",quote:""},expected:"不能推出",why:"可能为假",status:"unsubstantiated"}
  ]},transfer:{status:"conflict",expected:["假","真"],answer:{returns:["真","真"],quote:"",reason:"误读条件"}}}},concept:{note:"共享变量",revision:"abc",sources:[{path:"state.c",line:4,text:"state_t state = ready;"}]},recall:{model:"reader",answer:{retell:"左侧为假时继续判断"},follow:{focus:"右侧是否执行？",quote:"左侧为假时继续判断",rows:[{question:"假设左侧为假",status:"match",actual:"跳过 / 继续",expected:"跳过 / 继续",reason:"左侧已决定结果"},{question:"第二题",status:"unknown",actual:"真 / 返回",expected:"真 / 返回",reason:"|| 左侧",warning:"核对运算符",diagnosis:{kind:"explanation",title:"解释与字段矛盾",detail:"请先复核作答",steps:[{label:"右侧结果",actual:"真",expected:"跳过"}]}}]},rows:[{title:"判断条件",actual:"a || b",expected:"a && b",status:"conflict",note:"左侧为假时跳过右侧"}]},probe:{model:"reader",reason:"两种可能",rows:[{question:"是否执行？",answer:"跳过",expected:"无法确定",passed:false}]}});
  btn("预览精简示例")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("未写入修订稿"));
  expect(request).toHaveBeenLastCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"preview_whole_edit",snapshot:"page2",field:"example_reason",model:"teacher",novice:"reader"},110_000);
  expect(dialog.textContent).toContain("误读 · 是否执行？ 作答「跳过」 · 源码推导「无法确定」");
  expect(dialog.textContent).toContain("冲突 · 判断条件 · 复述「a || b」 · 源码「a && b」");
  expect(dialog.textContent).toContain("左侧为假时跳过右侧");
  expect(dialog.textContent).toContain("一致 · 追问作答「跳过 / 继续」");
  expect(dialog.textContent).toContain("复述原句 · 左侧为假时继续判断");
  expect(dialog.textContent).toContain("核对运算符");
  expect(dialog.textContent).toContain("原示例 · 共享 · 答对但缺少引文");
  expect(dialog.textContent).toContain("精简示例 · 无法确定");
  expect(dialog.textContent).toContain("首次出现处补写 · 各线程读同一个变量。");
  expect(dialog.textContent).toContain("原题复测未完成 · 超时");
  expect(dialog.textContent).toContain("推理边界 · 选项一致且有引文 0/2");
  expect(dialog.textContent).toContain("开放回答一致性 · 1 项待核对");
  expect(dialog.textContent).toContain("请核对 · 状态归属存疑");
  expect(dialog.textContent).toContain("原句 · 又无法确定。");
  expect(dialog.textContent).toContain("教师标注 · 归属不明");
  expect(dialog.textContent).toContain("选项一致但缺少引文");
  expect(dialog.textContent).toContain("核对依据 · 读取时间不同");
  expect(dialog.textContent).toContain("新题复测 · 与源码冲突 · 作答「真 → 真」 · 预期「假 → 真」");
  expect(dialog.textContent).toContain("以下复述可见概念说明");
  expect(dialog.textContent).toContain("概念说明 · 共享变量");
  expect(dialog.textContent).toContain("state.c · 第 4 行");
  expect(dialog.textContent).toContain("state_t state = ready;");
  expect(dialog.textContent).toContain("右侧结果 · 不一致 · 作答「真」 · 源码「跳过」");
  const detail=Array.from(dialog.querySelectorAll("summary")).find(s=>s.textContent==="逐项核对 · 解释与字段矛盾");
  expect(detail?.closest("details")?.open).toBe(true);
  request.mockResolvedValueOnce({before:"示例",after:"精简",editor:"teacher",saved:false,recall:{model:"reader",answer:{retell:"原复述仍在"},rows:[],follow:{focus:"是否判空",error:"超时"}}});
  btn("预览精简示例")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("追问未完成 · 超时"));
  expect(dialog.textContent).toContain("原复述仍在");
  expect(dialog.textContent).not.toContain("一致 · 追问作答");
  request.mockResolvedValueOnce({before:"示例",after:"精简",editor:"teacher",saved:false,recall:{error:"无响应"},probe:{error:"超时"}});
  btn("预览精简示例")!.click();
  await vi.waitFor(()=>expect(dialog.textContent).toContain("短路对照题未完成 · 超时"));
  expect(dialog.textContent).not.toContain("源码推导「无法确定」");
  expect(dialog.textContent).toContain("开放复述未完成 · 无响应");
  expect(dialog.textContent).not.toContain("冲突 · 判断条件");
  expect(btn("开始验收")).toBeTruthy();
  expect(request).toHaveBeenCalledWith("POST","/api/books/b/manuscript/c/A/review",
    {action:"whole_reading",snapshot:"page1",model:"reader"});
});
