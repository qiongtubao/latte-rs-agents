import { examHistory } from "./exam_history";
import { sectionEditor, type SectionReview } from "./section_review";
import { pointDetails, type KnowledgePoint } from "./book_knowledge";
import type { TaskView } from "./api";
import { getTransport } from "./transport";
import "./task_context.css";

const claimLabels={explained:"已解释",missing:"遗漏",wrong:"解释错误",unsupported:"超出证据",deferred:"留到后文",unsure:"待判断"};
type Claim={model:string;disagreement?:string;finding:{label:keyof typeof claimLabels;field:string;quote:string;reason:string}};
const focusLabels={core:"核心",support:"辅助",later:"后续展开",incidental:"可略过"};
type FactFocus={level:keyof typeof focusLabels;reason:string;target?:string;parent?:string};
type SourceInventory={claim_snapshot?:string;revision:string;parsed:boolean;omitted:number;supplied?:boolean;stale?:boolean;
  rows:{priority?:FactFocus;claim?:Claim;id:string;kind:string;at:string;code:string;note:string;annotation?:string;mentions?:Record<string,string[]>}[]};
type UnderstandingLabel="pass"|"misread"|"revise"|"unsure";
type Clarification={quote:string;replacement:string};
function combineExplanation(before:string,first?:Clarification,second?:Clarification){
  const spans=[first,second].filter((c):c is Clarification=>!!c)
    .map(c=>({...c,start:before.indexOf(c.quote)})).sort((a,b)=>a.start-b.start);
  let body="",cursor=0;
  for(const {start,quote,replacement} of spans){
    if(start<cursor||!quote||before.indexOf(quote,start+quote.length)!==-1)return null;
    body+=before.slice(cursor,start)+replacement;
    cursor=start+quote.length;
  }
  return body+before.slice(cursor);
}
type SourceSite={path:string;line:number;code:string};
type Blueprint={goal:string;scene:string;reader:string;misconception:string;questions:string[];later:string;earlier?:{key:string;recap:string;bridge?:{transfer:SourceSite;receive:SourceSite;preceding_attempt?:SourceSite;invoke:SourceSite}}[]};
type LessonEdit={replacement:string;question:string;answer:string};
type Iteration={quote?:string;replacement?:string;proof?:{quote:string};reviewer?:string;basis?:string;previous?:{question:string;answer:{quote:string}}[];route:"aligned"|"plain"|"technical"|"teaching"|"local"|"bridge"|"reread"|"manual";reason:string;model:string;target:string;title?:string};
type Ruling={level:"answered"|"wording"|"block"|"unsure";reason:string;field:string;evidence:string;retell:string};
type Decision={arbitration?:{model:string;rulings:Record<string,Ruling>};arbitration_error?:string};
type PassageFinding={label:"pass"|"revise"|"unsure";quote:string;reason:string;fix:string};
type Comprehension={
  whole?:{snapshot?:string;error?:string;model?:string;rows?:{target?:"example_reason"|"explanation";title:string;label:"pass"|"revise"|"unsure";reason:string;fix:string;quotes:{line:number;text:string}[]}[]};
  repair?:{lead?:{blueprint?:Blueprint;text:string;before:string;clarify?:Clarification;companion?:Clarification;review?:Decision&{model:string}};can_rephrase?:boolean;opening_late?:boolean;iteration?:Iteration;related?:string[];origin?:{at:string;code:string;claim:Claim};warning?:string;item:string;field:string;before:string;edit:LessonEdit;existing:boolean;staged:boolean;
    pedagogy?:Decision&{model:string;answers?:{question:string;answer:Omit<PassageFinding,"fix">&{field:string}}[];checks:{clarity:PassageFinding;focus:PassageFinding;additional?:PassageFinding[];optional_branches?:string[]}};
    audit?:{passed:boolean;error?:string;model:string;revision:string;
      rows:{basis?:{kind:"removed"|"exclusive"|"premise";quote:string};key:string;label:"supported"|"conflict"|"unsure";reason:string;quotes:{at:string;code:string}[]}[]};
    trials:NonNullable<Comprehension["result"]>[]|null};
  snapshot?:string;unavailable?:string;terms:number;stale?:boolean;previous_repair?:boolean;
  result?:{status:UnderstandingLabel;novice:string;teacher:string;question:string;exercise:string;
    learner:{retell:string;response:string;stuck:string};
    rows:{id:string;warning?:string;dispute?:string;goal:string|{term:string;action:string};label:UnderstandingLabel;
      reason:string;fix:string;quotes:{field:string;text:string;related?:string[]}[]}[]};
};
type Article = {
  section_review?:SectionReview;
  knowledge?:Record<string,KnowledgePoint>|null;
  teaching?:{
    opening?:{question:string;scene?:string};
    scope?:{main:string;question:string;checks:string[];reasons:string[]};
    points:{id:string;field:string;test:string;excerpt?:string;check?:string}[];
    prerequisites:{article:string;point:string;reading:boolean;writing:boolean}[];
    supplied?:Record<string,{point:string}>;
    readiness?:{snapshot:string;supplied?:boolean;prior:string[];pending:string[];stale?:boolean;model?:string;
      result?:{question:string;items:{term:string;action:"recall"|"introduce"|"defer"|"unsure";article:string;reason:string}[]}};
    comprehension?:Comprehension;
    reading_snapshot?:string;
    route_snapshot?:string;
    routing?:{snapshot:string;model:string;rows:{
      action:"local"|"later"|"manual"|"check";reason:string;missing:string;
      targets:string[];citations:{id:string;article:string;text:string}[];
    }[]};
    blind_read?:{
      supplemental?:boolean;model?:string;
      self_check:string;prediction:string;reason:string;diagram_status?:string;
      questions:{quote:string;question:string}[];
      transfer_check?:{status:string;task?:{question:string};case?:string;reasoning?:string;observation?:string;quote?:string};
    }|null;
    source:{path:string;start:number;end:number};
  };
  key: string; reference: string; title: string; question: string; after: string[];
  summary: null | { recap: string; input: string; result: string; terms: Record<string, string> };
  suggestions: { target: string | null; suggestion: string; manual_reason?: string }[];
};
type Assessment = {snapshot:string;result?:{
  model:string;label:"sufficient"|"partial"|"unsure";reason:string;gap:string;
  checks?:Record<string,string[]>;
  quotes:{id:string;article:number;text:string}[];
}};
type SourceAudit = {
  model:string;revision:string;focus:{path:string;start:number;end:number};
  items:Record<string,{boundaries?:string[];label:"supported"|"conflict"|"unsure";reason:string;quotes:{line:number;text:string}[]}>;
};
type ReaderPlan = {
  sufficient?:number; joint?:Assessment; can_split?:boolean;designer?:string;stale_checks?:boolean;
  origin:string; index:number; snapshot:string; verified:number; complete:boolean;
  targets:{preflight?:Record<string,{boundaries:string[];warning:string|null}>;can_revise?:boolean;source_audit?:SourceAudit;source_blocked?:boolean;assessment?:Assessment;checks?:Record<string,{question:string;criterion:string;basis?:string}>;key:string;goal:string;status:"planned"|"invalid"|"pending"|"verified"|"reopened";supplied?:boolean;version?:string;quote?:string}[];
};
type BookContext = {
  reader_plans?:ReaderPlan[];
  memory?: {key:string;state:"planned"|"explained"|"confirmed"|"invalid";causes:string[];text:string}[];
  question_audit?: {
    published: number; total: number; current: number; verified: number;
    assigned: number; unassigned: number; reopened: number; repeated: string[];
  };
  revision: string; book: string; articles: Article[];
  planning: {stage: string; verdict: string; detail: string}[];
  questions: null | {id: string; origin: string; target: string | null; question: string; status: string; answer?: string;
    evidence?: {path: string; guard: number; exit: number; condition: string; statement: string}}[];
};

export function contextRoot(tasks: TaskView[], task: TaskView): TaskView | undefined {
  const visited = new Set<string>();
  while (task.parent_id) {
    if (visited.has(task.id)) return;
    visited.add(task.id);
    const parent = tasks.find(t => t.id === task.parent_id);
    if (!parent) return;
    task = parent;
  }
  return task;
}

function element<K extends keyof HTMLElementTagNameMap>(tag: K, text = "", cls = "") {
  const node = document.createElement(tag);
  node.className = cls;
  node.textContent = text;
  return node;
}
function button(label: string, run: () => void) {
  const b = element("button", label);
  b.type = "button";
  b.onclick = run;
  return b;
}

const states = { backlog: "暂存", todo: "待办", in_progress: "进行中", human_review: "待审核",
  rework: "返工", merging: "合并中", done: "完成", cancelled: "已取消" };
const statuses: Record<string, string> = {pending: "待判断", assigned: "已分配", partial: "部分回答",
  answered: "待验证", verified: "已验证", unassigned: "未分配", dismissed: "已归档", reopened: "重新打开"};

export function showTaskContext(root: TaskView, tasks: TaskView[], openTask: (id: string) => void) {
  const family: { task: TaskView; depth: number }[] = [];
  const seen = new Set<string>();
  function visit(task: TaskView, depth: number) {
    if (seen.has(task.id)) return;
    seen.add(task.id);
    family.push({ task, depth });
    tasks.filter(t => t.parent_id === task.id)
      .sort((a,b) => a.sub_order - b.sub_order || a.created_at - b.created_at)
      .forEach(t => visit(t, depth + 1));
  }
  visit(root, 0);
  const isBook = root.task_type === "code2book_book";
  const dialog = element("dialog", "", "task-ctx");
  dialog.setAttribute("aria-label", "任务上下文");
  const head = element("div", "", "ctx-head");
  head.append(element("strong", "上下文 · " + root.id), button("关闭", () => dialog.close()));
  const meta = element("div", "", "ctx-meta");
  const tabs = element("div", "", "ctx-tabs");
  const query = element("input");
  query.type = "search";
  query.placeholder = "搜索当前列表";
  query.setAttribute("aria-label", query.placeholder);
  const list = element("div", "", "ctx-list");
  dialog.append(head, element("h2", root.title), meta, tabs, query, list);
  dialog.onclose = () => dialog.remove();
  document.body.append(dialog);
  dialog.showModal();
  let active = "任务列表";
  let book: BookContext | undefined;
  let error = "";
  const articles = family.filter(x => x.task.task_type === "code2book_article");
  const progress = isBook ? articles : family;
  const refs = new Map(articles.map(({task}) => [task.description.match(/^@book-article (\S+)/)?.[1], task]));
  const navigate = (t: TaskView) => { dialog.close(); openTask(t.id); };
  function link(a: Article) {
    const t = refs.get(a.reference);
    return t ? button(t.id + " · " + a.title, () => navigate(t)) : element("strong", a.title);
  }
  type CheckDraft={question:string;criterion:string;warning?:string};
  const drafts=new Map<string,CheckDraft>();
  const editors=new Map<string,HTMLElement>();
  let teacher="",auditor="";
  let reading="", readingError="", selected="", models:string[]|undefined;
  const focusOnly=new Set<string>();
  const inventories=new Map<string,SourceInventory>();
  let claimModel="";
  async function sourceFacts(a:Article,check?:{snapshot:string;fact?:string}){
    if(reading||!book)return;
    const revision=book.revision;
    reading=a.key;readingError="";draw();
    try{
      const [id,ch,key]=a.reference.split("/").map(encodeURIComponent);
      const data=await getTransport().request<SourceInventory>("POST",`/api/books/${id}/manuscript/${ch}/${key}/review`,
        check?{action:"check_source_claims",revision,model:claimModel,...check}:{action:"source_inventory",revision});
      if(book.revision===data.revision)inventories.set(a.reference,data);
      else readingError="目录版本变化，请重新打开。";
    }catch(e){readingError=String(e)}
    finally{reading="";if(dialog.open)draw()}
  }
  let preferredTeacher="";
  function chooseNovice(model:string) {
    selected=model;
    if(!teacher || teacher===selected){
      teacher=[preferredTeacher,...(models??[])].find(m=>m && m!==selected)??"";
    }
  }
  async function askReader(a:Article,route=false,readiness=false) {
    if(reading)return;
    reading=a.key;
    readingError="";
    draw();
    try {
      if(!models?.length){
        const catalog=await getTransport().request<string[]|{models:string[];novice?:string;teacher?:string}>(
          "GET","/api/books/reader-models?roles=true");
        models=Array.isArray(catalog)?catalog:catalog.models;
        if(!Array.isArray(catalog)){
          preferredTeacher=catalog.teacher||"";
          chooseNovice(catalog.novice||"");
        }
        if(!models.length)readingError="暂无可用的盲读模型";
      } else {
        const [id,ch,key]=a.reference.split("/").map(encodeURIComponent);
        await getTransport().request("POST",`/api/books/${id}/manuscript/${ch}/${key}/review`,
          readiness?{action:"check_readiness",snapshot:a.teaching!.readiness!.snapshot,model:selected}:
          {action:route?"route_questions":"blind_read",
            snapshot:route?a.teaching!.route_snapshot:a.teaching!.reading_snapshot,model:selected});
        if(dialog.open)await load();
      }
    } catch(e){readingError=String(e)}
    finally{reading="";if(dialog.open)draw()}
  }
  let refreshing = "";
  async function refreshExam(a: Article) {
    const readiness = a.teaching?.readiness;
    if (reading || !selected || !readiness?.stale || !book) return;
    const revision = book.revision;
    const model = selected;
    const judge = teacher || model;
    const [id,ch,key] = a.reference.split("/").map(encodeURIComponent);
    const url = `/api/books/${id}/manuscript/${ch}/${key}/review`;
    reading = refreshing = a.key;
    readingError = "";
    draw();
    try {
      await getTransport().request("POST", url, {
        action:"check_readiness", snapshot:readiness.snapshot, model
      });
      if (!dialog.open) return;
      await load();
      if (!dialog.open || error) return;
      const current = book.articles.find(row => row.reference === a.reference)?.teaching;
      const exam = current?.comprehension;
      if (book.revision !== revision || !current?.readiness?.result || !exam?.snapshot)
        throw new Error("材料已变化或不可用，请刷新后核对。");
      // Restoring the rubric can make the original report valid again.
      if (exam.result) return;
      refreshing = "";
      draw();
      await getTransport().request("POST", url, {
        action:"check_comprehension", snapshot:exam.snapshot, model, teacher:judge
      });
      if (dialog.open) await load();
    } catch (e) {
      readingError = (refreshing ? "先修试读未完成。" : "先修已更新，验收未完成。") + String(e);
    } finally {
      reading = refreshing = "";
      if (dialog.open) draw();
    }
  }
  const edits=new Map<string,LessonEdit>();
  const iterationAdvice=new Map<string,Iteration>();
  async function iterate(a:Article){
    const exam=a.teaching?.comprehension;
    if(reading||!selected||!exam?.snapshot)return;
    const [id,ch,key]=a.reference.split("/").map(encodeURIComponent);
    const url=`/api/books/${id}/manuscript/${ch}/${key}/review`;
    const roles={action:"repair_comprehension",model:selected,teacher:teacher||selected};
    reading=a.key;
    readingError="";
    iterationAdvice.delete(exam.snapshot);
    draw();
    let saved=false;
    try{
      const result=await getTransport().request<{saved:boolean;snapshot?:string;advice?:Iteration}>(
        "POST",url,{...roles,step:"iterate",snapshot:exam.snapshot});
      if(!result.saved){
        if(result.advice)iterationAdvice.set(exam.snapshot,result.advice);
        return;
      }
      saved=true;
      if(!dialog.open)return;
      await load();
      if(!dialog.open||error)return;
      const next=book?.articles.find(row=>row.reference===a.reference)?.teaching?.comprehension;
      if(!result.snapshot||result.snapshot!==next?.snapshot||!next.repair||next.repair.trials||next.repair.existing)
        throw new Error("候选稿已变化，请刷新后核对。");
      await getTransport().request("POST",url,{...roles,step:"retest",snapshot:result.snapshot,draft:next.repair.edit});
      if(dialog.open)await load();
    }catch(e){readingError=(saved?"候选段已保存，复测未完成。":"分流失败，未替换候选。")+String(e)}
    finally{reading="";if(dialog.open)draw()}
  }
  type PairDraft={opening:string;lead:string;clarify?:Clarification;companion?:Clarification};
  type TeachingPreview={blueprint?:Blueprint;body_before?:string;decisions?:Record<string,Decision>;edited?:PairDraft;saved:false;preview:string;lead?:string;clarify?:Clarification;companion?:Clarification;issues:{field?:string;kind:string;quote:string;reason:string;question:string}[]};
  const teachingPreviews=new Map<string,TeachingPreview>();
  const technicalErrors=new Map<string,string>();
  type FollowDiagnosis={kind:string;title:string;detail:string;steps:{label:string;actual:string;expected:string}[]};
  type FollowUp={focus:string;quote?:string|null;error?:string;rows?:{question:string;actual:string;expected:string;reason:string;diagnosis?:FollowDiagnosis;warning?:string|null;status:"match"|"conflict"|"unknown"}[]};
  type ShortEdit={before:string;after:string;editor:string;saved:false;
    blind?:{model:string;function:string;before:BlindResult;after:BlindResult;repair?:ScopeRepair}|null;
    concept?:{note:string;revision:string;sources:{path:string;line:number;text:string}[]}|null;
    recall?:{error:string}|{model:string;answer:{retell:string};follow?:FollowUp;rows:{title:string;actual:string;expected:string;status:"match"|"conflict"|"unknown";note:string}[]};
    probe?:{error:string}|{model:string;reason:string;rows:{question:string;expected:string;answer:string;passed:boolean}[]}};
  type BlindResult={error:string}|{status:"match"|"unknown"|"conflict";answer:{scope:string;quote:string;reason:string}};
  type BoundaryRow={question:string;answer:{verdict:string;reason:string;quote:string};expected:string;why:string;
    status:"match"|"unknown"|"conflict"|"unsubstantiated"};
  type ScopeRepair={error:string}|{example:string;addition:string;original:BlindResult;question:string;
    consistency?:{reader:string;teacher:string;question:string;evidence:string;answer?:string;error?:string;
      report?:{rows:{text:string;claims:string[]}[];issues:string[]}};
    boundary?:{error:string}|{rows:BoundaryRow[]};
    transfer:{error:string}|{status:"match"|"unknown"|"conflict";expected:string[];answer:{returns:string[];quote:string;reason:string}}};
  const shortEdits=new Map<string,ShortEdit>();
  async function previewEdit(a:Article,snapshot:string,field:string){
    if(reading||!teacher)return;
    reading=a.key;
    readingError="";
    draw();
    try{
      const [id,ch,key]=a.reference.split("/").map(encodeURIComponent);
      // The follow-up shares the original 100-second preview budget.
      const edit=await getTransport().request<ShortEdit>("POST",`/api/books/${id}/manuscript/${ch}/${key}/review`,
        {action:"preview_whole_edit",snapshot,model:teacher,field,novice:selected},110_000);
      shortEdits.set(snapshot+field,edit);
    }catch(e){readingError=String(e)}
    finally{reading="";if(dialog.open)draw()}
  }
  async function readWhole(a:Article,snapshot:string){
    if(reading||!selected)return;
    reading=a.key;
    readingError="";
    draw();
    try{
      const [id,ch,key]=a.reference.split("/").map(encodeURIComponent);
      await getTransport().request("POST",`/api/books/${id}/manuscript/${ch}/${key}/review`,
        {action:"whole_reading",snapshot,model:selected});
      if(dialog.open)await load();
    }catch(e){readingError=String(e)}
    finally{
      reading="";
      if(dialog.open)draw();
    }
  }
  async function testUnderstanding(a:Article,regrade=false,repair?:{step:string;auditor?:string;claim_snapshot?:string;item?:string;field?:string;draft?:LessonEdit|PairDraft|{opening:string;explanation:string}|{acknowledge_pedagogy:true}}){
    const exam=a.teaching!.comprehension!;
    if(reading)return;
    if(!models?.length&&repair?.step!=="confirm"){await askReader(a);return}
    if(exam.repair&&(!repair||repair.step==="suggest"||repair.step==="source")&&!window.confirm("此操作会替换当前局部方案和复测记录。继续吗？"))return;
    if(repair?.step==="confirm"&&!window.confirm("已核对原段、修订、两道题和作答，确认转入人工修订稿？仍需技术复审和发布确认。"))return;
    technicalErrors.delete(exam.snapshot!);
    if(!repair?.draft||!["pair_opening","rewrite_explanation"].includes(repair.step))teachingPreviews.delete(exam.snapshot!);
    reading=a.key;
    readingError="";
    draw();
    try{
      const [id,ch,key]=a.reference.split("/").map(encodeURIComponent);
      const result=await getTransport().request<TeachingPreview|{saved:true}>("POST",`/api/books/${id}/manuscript/${ch}/${key}/review`,
        {action:repair?"repair_comprehension":"check_comprehension",snapshot:exam.snapshot,model:selected,teacher:repair?.step==="source"?claimModel:repair?.step==="audit"?auditor||teacher||selected:teacher||selected,...repair,...(regrade?{regrade:true}:{})});
      if((repair?.step==="resolve_teaching"||repair?.step==="rephrase_opening"||repair?.step==="align_opening"||repair?.step==="pair_opening"||repair?.step==="rewrite_explanation")&&result?.saved===false){
        teachingPreviews.set(exam.snapshot!,result);
        return;
      }
      if(repair?.step==="source"){
        active="理解验收";query.value="";selected=selected||claimModel;
      }
      if(dialog.open)await load();
    }catch(e){
      if(repair?.step==="resolve_conflict"||(repair?.step==="resolve_teaching"||repair?.step==="rephrase_opening"||repair?.step==="align_opening"||repair?.step==="pair_opening"||repair?.step==="rewrite_explanation"))technicalErrors.set(exam.snapshot!,String(e));
      else readingError=String(e);
    }
    finally{
      reading="";
      if(dialog.open){
        draw();
        if(repair?.step==="source"&&active==="理解验收")list.querySelector<HTMLElement>('[data-repair="'+a.key+'"]')?.scrollIntoView?.({block:"start"});
      }
    }
  }
  async function editPlan(a:Article,index:number,snapshot:string,action:string,extra={},preview?:(v:CheckDraft)=>void){
    if(reading)return;
    reading=a.key;
    readingError="";
    draw();
    try{
      const [id,ch,key]=a.reference.split("/").map(encodeURIComponent);
      const result=await getTransport().request<CheckDraft>("POST",`/api/books/${id}/manuscript/${ch}/${key}/review`,
        {action,snapshot,question:index,...extra});
      if(preview)preview(result);
      else if(dialog.open)await load();
    }catch(e){readingError=String(e)}
    finally{reading="";if(dialog.open)draw()}
  }
  function draw() {
    const y = list.scrollTop;
    const summary = book?.articles.filter(a => a.summary) ?? [];
    const advice = book?.articles.flatMap(a => a.suggestions.map(s => ({a, s}))) ?? [];
    meta.textContent = (isBook ? family.filter(x => x.task.task_type === "code2book_chapter").length + " 章 · 看板任务完成 " : "")
      + progress.filter(x => x.task.state === "done").length + " / " + progress.length + (isBook ? "" : " 项已完成")
      + (book ? " · 已发布 " + summary.length + " 篇 · " + book.revision.slice(0, 8) : "");
    const views: [string,number | undefined][] = [["任务列表", family.length]];
    if (isBook) views.push(["拆分审核", book?.planning.filter(r => r.verdict === "reject").length],
      ["写作追问", book?.questions?.length], ["已发布", book && summary.length], ["审读建议", book && advice.length]);
    if (book?.memory) views.push(["书稿记忆",book.memory.length],["待复审",book.memory.filter(r=>r.state==="invalid").length]);
    const points=book?.articles.flatMap(a=>Object.entries(a.knowledge??{}).map(([name,point])=>({a,name,point})))??[];
    const lessons=book?.articles.filter(a=>a.teaching)??[];
    if(book) views.push(["知识点依赖",lessons.length||points.length]);
    const reads=lessons.filter(a=>a.teaching?.blind_read &&
      !book?.memory?.some(m=>m.key===a.key&&m.state==="invalid"));
    if(book) views.push(["盲读复核",reads.length]);
    const exams=lessons.filter(a=>a.teaching?.comprehension);
    if(book)views.push(["理解验收",exams.filter(a=>a.teaching?.comprehension?.result).length]);
    if(book)views.push(["源码事实清单",lessons.length]);
    const paused=book?.articles.filter(a=>a.section_review)??[];
    if(book)views.push(["写作复核",paused.filter(a=>!a.section_review?.submitted).length]);
    tabs.replaceChildren();
    for (const [name,count] of views) {
      const tab = button(name + (count == null ? "" : " " + count), () => {
        active = name; query.value = ""; list.scrollTop = 0; draw();
        tabs.querySelector<HTMLButtonElement>('[aria-pressed=true]')?.focus();
      });
      tab.setAttribute("aria-pressed", String(active === name));
      tabs.append(tab);
    }
    list.replaceChildren();
    const row = (...nodes: HTMLElement[]) => {
      const card = element("section");
      card.append(...nodes);
      if (card.textContent?.toLowerCase().includes(query.value.trim().toLowerCase())) list.append(card);
      return card;
    };
    const text = (s: string) => element("p", s);
    let empty = "暂无记录";
    if (active === "任务列表") {
      for (const {task,depth} of family) {
        const name = button(task.id + " · " + task.title, () => navigate(task));
        const first = element("div", "", "ctx-task");
        first.append(name, element("small", states[task.state]));
        const info = element("details");
        info.append(element("summary", "任务说明与依赖"), text(task.description.replace(/^@book-\S+ [^\n]*\n?/, "")));
        const a = book?.articles.find(a => refs.get(a.reference)?.id === task.id);
        if (a) info.append(text("教学问题 · " + a.question), text("阅读先修 · " + (a.after.join("、") || "无")));
        if (task.depends_on?.length) info.append(text("执行依赖 · " + task.depends_on.join("、")));
        if (task.paths?.length) info.append(text(task.paths.join("、")));
        row(first, info).style.marginLeft = Math.min(depth, 4) * 12 + "px";
      }
    } else if (!book) {
      list.append(text(error || "正在读取书籍上下文…"));
      if (error) list.append(button("重试", load));
    } else if(active==="写作复核"){
      empty="目前没有退回的分段或合稿";
      for(const a of paused){
        const item=a.section_review!;
        let panel=editors.get(a.reference);
        if(!panel){
          panel=sectionEditor(a.reference,item,next=>{a.section_review=next});
          editors.set(a.reference,panel);
        }
        row(link(a),panel);
      }
    } else if(active==="源码事实清单"){
      list.append(text("按篇读取目录锁定的源码。语句只说明执行到这里会发生什么。注释和修订引用可供核对，不能证明整篇正确。"));
      if(readingError)list.append(text(readingError));
      if(models?.length){
        const select=element("select");
        select.setAttribute("aria-label","正文核验模型");
        select.add(new Option("选择正文核验模型",""));
        for(const m of models)select.add(new Option(m,m));
        select.value=claimModel;select.disabled=!!reading;
        select.onchange=()=>{claimModel=select.value;draw()};
        list.append(select,text("每批最多核验三项。只看正文、术语和已登记的后续问题，未覆盖的细节可标为待判断。"));
      }
      const names:Record<string,string>={changes:"新增与改写",omissions:"遗漏条件",premise:"新题前提",answer:"参考答案"};
      for(const a of lessons){
        const data=inventories.get(a.reference);
        const load=button(reading===a.key?"提取中…":data?"重新提取":"提取源码事实",()=>void sourceFacts(a));
        load.disabled=!!reading;
        const nodes=[link(a),element("span","　"),load];
        if(data){
          const state=data.stale?"原稿已失效，不展示旧注释":data.supplied?"写作材料已记录本清单":data.supplied===false?"按当前目录补查，原稿未记录此清单":"写作前预览";
          nodes.push(text(data.revision.slice(0,12)+" · "+data.rows.length+" 项 · "+state));
          if(!data.parsed||!data.rows.length)nodes.push(text("只展示能定位的事实，未识别的语句需人工核对。"));
          if(data.omitted)nodes.push(text("另有 "+data.omitted+" 项超出清单长度限制。"));
          const snapshot=data.claim_snapshot;
          const core=data.rows.filter(f=>f.priority?.level==="core");
          const issue=(f:SourceInventory["rows"][number])=>f.claim && (f.claim.disagreement||
            ["wrong","unsupported","missing","unsure"].includes(f.claim.finding.label)||
            (f.priority?.level==="core"&&f.claim.finding.label!=="explained"));
          const focused=focusOnly.has(a.reference);
          if(data.rows.some(f=>f.priority)){
            nodes.push(text(Object.entries(focusLabels).map(([k,v])=>v+" "+data.rows.filter(f=>f.priority?.level===k).length).join(" · ")));
            nodes.push(button(focused?"显示全部事实":"只看核心与争议",()=>{
              if(focused)focusOnly.delete(a.reference);else focusOnly.add(a.reference);
              draw();
            }));
            if(snapshot)nodes.push(text("核心已解释 "+core.filter(f=>f.claim?.finding.label==="explained"&&!f.claim.disagreement).length+" / "+core.length));
          }
          if(snapshot&&data.rows.length){
            const checked=data.rows.filter(f=>f.claim);
            const issues=checked.filter(issue);
            nodes.push(text("正文核验 "+checked.length+" / "+data.rows.length+" · 需核对 "+issues.length+" 项"));
            if(!models?.length){
              const loadModels=button("加载正文核验模型",()=>void askReader(a));
              loadModels.disabled=!!reading;nodes.push(loadModels);
            }else if(checked.length<data.rows.length){
              const next=button("核验下一批",()=>void sourceFacts(a,{snapshot}));
              next.disabled=!!reading||!claimModel;nodes.push(next);
            }
          }
          const audit=a.teaching?.comprehension?.repair?.audit;
          const fields:Record<string,string>={introduction:"开场",example_input:"示例输入",example_reason:"推演",example_result:"结果",explanation:"讲解",recap:"小结",self_check:"练习",answer:"答案"};
          for(const fact of data.rows){
            if(focused&&fact.priority&&fact.priority.level!=="core"&&!issue(fact))continue;
            const detail=element("details");
            const matches=audit?.revision===data.revision?audit.rows.filter(r=>r.quotes.some(q=>q.at===fact.at)):[];
            const claim=fact.claim;
            const finding=claim?.finding;
            const focus=fact.priority;
            detail.append(element("summary",(focus?focusLabels[focus.level]+" · ":"")+(finding?(claim?.disagreement?"有分歧 · ":"")+claimLabels[finding.label]+" · ":"")+fact.kind+" · "+fact.at),element("code",fact.code),text(fact.note));
            if(focus){
              detail.append(text("编辑建议 · "+focus.reason));
              const parent=data.rows.find(r=>r.id===focus.parent);
              if(parent)detail.append(text("合并讲解 · "+parent.kind+" · "+parent.at),element("code",parent.code));
              const target=lessons.find(x=>x.key===focus.target);
              if(target)detail.append(text("建议承接篇目 · 尚需核对是否已登记"),link(target));
            }
            if(claim&&finding){
              detail.open=!!claim.disagreement||!["explained","deferred"].includes(finding.label);
              if(finding.quote){
                const target=finding.label==="deferred"?lessons.find(x=>x.key===finding.field.split("#")[0]):undefined;
                if(target)detail.append(text("后续承接"),link(target));
                detail.append(text((target?"承接问题":fields[finding.field]||"术语解释")+" · "+finding.quote));
              }
              detail.append(text(claim.model+" · "+finding.reason));
              if(claim.disagreement)detail.append(text("此前判断 · "+claim.disagreement));
              const actionable=["wrong","unsupported"].includes(finding.label)
                ||(finding.label==="missing"&&focus?.level==="core")||(finding.label==="explained"&&claim.disagreement);
              if(snapshot&&actionable){
                if(!a.teaching?.comprehension?.result)detail.append(text("先在理解验收中完成本篇试读，才能生成修订和复测题。"));
                else {
                  const fix=button("依据此项生成局部修订",()=>void testUnderstanding(a,false,{step:"source",item:fact.id,claim_snapshot:snapshot}));
                  fix.disabled=!!reading||!claimModel;
                  detail.append(fix);
                }
              }
            }
            if(snapshot&&models?.length){
              const one=button(claim?"仅重评此项":"只核验此项",()=>void sourceFacts(a,{snapshot,fact:fact.id}));
              one.disabled=!!reading||!claimModel;detail.append(one);
            }
            if(fact.annotation)detail.append(text("发布稿行注释 · "+fact.annotation));
            for(const [field,words] of Object.entries(fact.mentions??{}))detail.append(text("同名标识符 · "+fields[field]+" · "+words.join("、")));
            for(const r of matches)detail.append(text("修订审核引用 · "+names[r.key]+" · "+r.reason));
            nodes.push(detail);
          }
        }
        row(...nodes);
      }
    } else if(active==="理解验收"){
      const labels={pass:"通过",misread:"读者误读",revise:"正文需修订",unsure:"待判断"};
      const fields:Record<string,string>={introduction:"开场",explanation:"讲解",example_input:"示例输入",example_reason:"示例推演",example_result:"示例结果",recap:"小结"};
      list.append(text("初学者只看正文选段和问题，独立复述并做练习。教师另看参考答案和先修要求，逐项核对。结果不会改动正文或代替人工核验。"));
      if(!exams.length)list.append(text("暂无已发布的文章。"));
      if(models?.length){
        for(const name of ["初学者","教师","技术审核"]){
          const select=element("select");
          select.setAttribute("aria-label",name+"模型");
          select.add(new Option(name==="初学者"?"请选择":name==="教师"?(models.length>1?"自动选择不同模型":"仅一个模型，沿用初学者"):"沿用教师模型",""));
          for(const m of models)if(name!=="教师"||m!==selected)select.add(new Option(m,m));
          select.value=name==="初学者"?selected:name==="教师"?teacher:auditor;
          select.disabled=!!reading;
          select.onchange=()=>{if(name==="初学者")chooseNovice(select.value);else if(name==="教师"){teacher=select.value;chooseNovice(selected);}else auditor=select.value;draw()};
          const label=element("label",name+" ");
          label.append(select);
          list.append(label);
        }
      }
      if(error||readingError)list.append(text(readingError||error));
      for(const a of exams){
        const exam=a.teaching!.comprehension!;
        const r=exam.result;
        const nodes=[link(a),element("strong"," · "+(r?labels[r.status]:exam.stale?"版本变化，需重新验收":exam.unavailable?"暂不可用":"未验收"))];
        if(exam.unavailable){row(...nodes,text(exam.unavailable));continue}
        const whole=exam.whole;
        if(whole?.error)nodes.push(text("整篇试读暂不可用 · "+whole.error));
        if(whole?.snapshot&&models?.length){
          const read=button(whole.rows?"重新整篇试读":"整篇试读",()=>void readWhole(a,whole.snapshot!));
          read.disabled=!!reading||!selected;
          nodes.push(read,text("初学者模型按发布稿顺序读完整篇，含练习答案和图表文字。结果单独保存，不影响理解验收。"));
        }
        if(whole?.rows){
          const rows=whole.rows;
          const panel=element("details");
          panel.open=!!models?.length;
          panel.append(element("summary",`整篇试读报告 · ${whole.model} · ${rows.filter(v=>v.label==="revise").length} 项建议修改 · ${rows.filter(v=>v.label==="unsure").length} 项待核对`));
          for(const row of rows){
            const item=element("details");
            item.open=row.label!=="pass";
            item.append(element("summary",({pass:"通过",revise:"建议修改",unsure:"待核对"}[row.label])+" · "+row.title),text(row.reason));
            if(row.fix)item.append(text("建议 · "+row.fix));
            for(const q of row.quotes)item.append(text("发布稿第 "+q.line+" 行 · "+q.text));
            if(row.target&&whole.snapshot&&models?.length){
              const field=row.target,snapshot=whole.snapshot;
              const preview=button(field==="explanation"?"预览删除末句":"预览精简示例",()=>void previewEdit(a,snapshot,field));
              preview.disabled=!!reading||!teacher;
              item.append(preview);
              const edit=shortEdits.get(snapshot+field);
              if(edit)item.append(text(`修改前 · ${edit.before.length} 字 · ${edit.before}`),
                text(`修改后 · ${edit.after.length} 字 · ${edit.after}`),
                text(`${edit.editor} · 仅预览，未经技术复审，未写入修订稿。`));
              if(edit?.blind){
                const b=edit.blind;
                item.append(text("无提示盲读 · "+b.model+" · "+b.function+" 检查的是谁的状态？"),
                  text("每次只读输入和一版示例。请核对引文是否足以支持判断。"));
                for(const key of ["before","after"] as const){
                  const trial=b[key], label=key==="before"?"原示例":"精简示例";
                  if("error" in trial){item.append(text(label+" · 未完成 · "+trial.error));continue;}
                  const a=trial.answer;
                  const verdict=trial.status==="conflict"?"与源码冲突":trial.status==="unknown"?"待核对":
                    a.quote?"答案一致，依据待核对":"答对但缺少引文";
                  item.append(text(label+" · "+a.scope+" · "+verdict),text("理由 · "+a.reason));
                  if(a.quote)item.append(text("示例引文 · "+a.quote));
                }
                const repair=b.repair;
                if(repair && "error" in repair)item.append(text("补写未完成 · "+repair.error));
                else if(repair){
                  item.append(text("首次出现处补写 · "+repair.addition));
                  const full=element("details");
                  full.append(element("summary","查看补写后示例 · 仅预览"),text(repair.example));
                  item.append(full);
                  const renderTrial=(label:string,result:BlindResult|Exclude<ScopeRepair,{error:string}>["transfer"])=>{
                    if("error" in result){item.append(text(label+"未完成 · "+result.error));return;}
                    const a=result.answer;
                    const answer="scope" in a?a.scope:a.returns.join(" → ");
                    const expected="expected" in result?result.expected.join(" → "):"共享";
                    const grade=result.status==="unknown"?"待核对":result.status==="conflict"?"与源码冲突":"答案一致";
                    item.append(text(label+" · "+grade+" · 作答「"+answer+"」 · 预期「"+expected+"」"),
                      text("作答理由 · "+a.reason),text(a.quote?"复测引文 · "+a.quote:"缺少引文，请人工核对"));
                  };
                  renderTrial("原题复测",repair.original);
                  item.append(text("新题 · "+repair.question));
                  renderTrial("新题复测",repair.transfer);
                  const boundary=repair.boundary;
                  if(boundary && "error" in boundary)item.append(text("推理边界未完成 · "+boundary.error));
                  else if(boundary){
                    const details=element("details");
                    const count=boundary.rows.filter(r=>r.status==="match").length;
                    details.open=count!==boundary.rows.length;
                    details.append(element("summary", "推理边界 · 选项一致且有引文 "+count+"/"+boundary.rows.length));
                    for(const row of boundary.rows){
                      const label={match:"选项一致",unknown:"没读懂",conflict:"选项冲突",unsubstantiated:"选项一致但缺少引文"}[row.status];
                      details.append(text(row.question),text(label+" · 作答「"+row.answer.verdict+"」 · 预期「"+row.expected+"」"),
                        text("读者理由 · "+row.answer.reason),text("核对依据 · "+row.why));
                      if(row.answer.quote)details.append(text("读者引文 · "+row.answer.quote));
                    }
                    item.append(details);
                  }
                  const open=repair.consistency;
                  if(open){
                    const details=element("details");
                    const issues=open.report?.issues;
                    const label=!issues?"未完成":issues.length?issues.length+" 项待核对":"未发现已标注主张冲突";
                    details.open=!issues||issues.length>0;
                    details.append(element("summary","开放回答一致性 · "+label),
                      text("初学者 "+open.reader+" · 逐句标注 "+open.teacher),text(open.question));
                    if(open.answer)details.append(text("独立回答 · "+open.answer));
                    if(open.error)details.append(text("核对未完成 · "+open.error));
                    for(const issue of issues??[])details.append(text("请核对 · "+issue));
                    for(const row of open.report?.rows??[]){
                      details.append(text("原句 · "+row.text),text("教师标注 · "+(row.claims.join("、")||"未提取主张")));
                    }
                    details.append(text("补写依据 · "+open.evidence),text("这里只检查状态归属和返回值。请对照下方源码，核对教师标注是否符合原意。"));
                    item.append(details);
                  }
                  item.append(text("请人工核对理由和引文能否支持结论。补写未写入修订稿。"));
                }
              }
              if(edit?.concept){
                item.append(text("概念说明 · "+edit.concept.note));
                const refs=element("details");
                refs.append(element("summary","查看概念依据 · "+edit.concept.revision.slice(0,12)));
                for(const src of edit.concept.sources)refs.append(text(src.path+" · 第 "+src.line+" 行"),element("pre",src.text));
                item.append(refs);
              }else if(edit?.concept===null&&field==="example_reason"&&edit.recall){
                item.append(text("状态归属待核对 · 缺少可唯一确认的函数、声明或定义。"));
              }
              const recall=edit?.recall;
              if(recall){
                if("error" in recall)item.append(text("开放复述未完成 · "+recall.error));
                else{
                  if(edit.concept)item.append(text("以下复述可见概念说明，单独评分。"));
                  item.append(text("开放复述 · "+recall.model),text(recall.answer.retell),
                    text("以下只核对复述者还原的源码事实，文字解释仍需人工阅读。"));
                  for(const fact of recall.rows){
                    const verdict=({match:"一致",conflict:"冲突",unknown:"待核对"})[fact.status];
                    item.append(text(`${verdict} · ${fact.title} · 复述「${fact.actual||"未作答"}」 · 源码「${fact.expected}」`));
                    if(fact.note)item.append(text(fact.note));
                  }
                  const follow=recall.follow;
                  if(follow){
                    item.append(text("反例追问 · "+follow.focus));
                    if(follow.quote)item.append(text("复述原句 · "+follow.quote));
                    if(follow.error)item.append(text("追问未完成 · "+follow.error));
                    if(follow.rows){
                      item.append(text("先核对作答，再判断是否需要修改文章。追问保留原复述评分。"));
                      for(const row of follow.rows){
                        const verdict=({match:"一致",conflict:"冲突",unknown:"待核对"})[row.status];
                        item.append(text(row.question),text(`${verdict} · 追问作答「${row.actual}」 · 源码推导「${row.expected}」`),text("初学者解释 · "+row.reason));
                        if(row.warning)item.append(text(row.warning));
                        if(row.diagnosis){
                          const diagnosis=element("details");
                          diagnosis.open=row.status!=="match";
                          diagnosis.append(element("summary","逐项核对 · "+row.diagnosis.title));
                          if(row.diagnosis.detail)diagnosis.append(text(row.diagnosis.detail));
                          for(const step of row.diagnosis.steps){
                            const note=step.actual==="无法确定"?"待核对":step.actual===step.expected?"一致":"不一致";
                            diagnosis.append(text(`${step.label} · ${note} · 作答「${step.actual}」 · 源码「${step.expected}」`));
                          }
                          item.append(diagnosis);
                        }
                      }
                    }
                  }
                }
              }
              const probe=edit?.probe;
              if(probe){
                if("error" in probe)item.append(text("短路对照题未完成 · "+probe.error));
                else{
                  item.append(text(`短路对照题 · ${probe.model} · 答对 ${probe.rows.filter(r=>r.passed).length}/${probe.rows.length}`));
                  for(const q of probe.rows)item.append(text(`${q.passed?"答对":"误读"} · ${q.question} 作答「${q.answer}」 · 源码推导「${q.expected}」`));
                  item.append(text(probe.reason));
                }
              }
            }
            panel.append(item);
          }
          nodes.push(panel);
        }
        const stale = a.teaching?.readiness?.stale;
        const label = refreshing===a.key?"更新先修中…":reading===a.key?"验收中…":!models?.length?"加载验收模型":
          stale?"更新先修并验收":r?"重新验收":"开始验收";
        const run=button(label,()=>void (stale && models?.length ? refreshExam(a) : testUnderstanding(a)));
        run.disabled=!!reading||!!models?.length&&!selected;
        if(exam.previous_repair)nodes.push(text("旧验收含局部修订方案，重新验收成功后将归档旧记录。"));
        if(stale){
          nodes.push(text("先修试读已失效。将先更新术语要求，再补做缺失的验收。已有有效结果会保留。"),run);
          row(...nodes);
          continue;
        }
        nodes.push(text("主问题复述 · 独立练习 · "+(exam.terms?exam.terms+" 项术语要求":"无有效先修试读，仅检查复述和练习")),run);
        if(r){
          if(exam.snapshot)nodes.push(examHistory(a.reference,exam.snapshot,r.learner,labels));
          if(r.novice===r.teacher)nodes.push(text("这份报告的初学者与教师使用同一模型。可换一位教师复核原作答。"));
          if(models?.length){
            const retry=button("仅教师重评",()=>void testUnderstanding(a,true));
            retry.disabled=!!reading||!(teacher||selected)||(models.length>1 && (teacher||selected)===r.novice);
            if((teacher||selected)===r.novice)retry.title="请选用与原作答不同的教师模型";
            nodes.push(retry);
          }
          nodes.push(text("初学者 · "+r.novice+"　教师 · "+r.teacher),text("主问题 · "+r.question),
            text("复述 · "+r.learner.retell),text("练习 · "+r.exercise),text("作答 · "+r.learner.response));
          if(r.learner.stuck)nodes.push(text("读者卡点 · "+r.learner.stuck));
          const goalName=(id:string)=>{
            const goal=r.rows.find(c=>c.id===id)?.goal;
            return typeof goal==="object"?goal.term:id==="exercise"?"练习应用":id==="retell"?"复述理解":id;
          };
          for(const check of r.rows){
            const detail=element("details");
            detail.open=check.label!=="pass"||!!check.warning||!!check.dispute;
            const title=typeof check.goal==="string"?(check.id==="exercise"?"练习应用":"复述理解"):check.goal.term;
            const flagged=check.warning||check.dispute;
            detail.append(element("summary",(flagged?"需核对":labels[check.label])+" · "+title));
            if(check.warning)detail.append(text("反例检查 · "+check.warning));
            if(check.dispute)detail.append(text(check.dispute));
            detail.append(text("教师判断 · "+labels[check.label]+" · "+check.reason));
            if(check.fix)detail.append(text((check.label==="misread"?"重读提示 · ":check.label==="unsure"?"核对建议 · ":"修改建议 · ")+check.fix));
            for(const q of check.quotes){
              const quote=element("details");
              quote.append(element("summary","核对原文 · "+(fields[q.field]||"术语解释")),text(q.text));
              if((flagged||check.label!=="pass")&&models?.length){
                if(q.related?.length)quote.append(text("一并修订 · "+q.related.map(goalName).join("、")));
                const suggest=button(q.related?.length?"合并修订本段 "+(1+q.related.length)+" 项并生成新题":"生成本段修订与新题",()=>void testUnderstanding(a,false,{step:"suggest",item:check.id,field:q.field}));
                suggest.disabled=!!reading||!selected;
                quote.append(suggest);
              }
              detail.append(quote);
            }
            nodes.push(detail);
          }
          const plan=exam.repair;
          if(plan){
            const draft=edits.get(exam.snapshot!)||{...plan.edit};
            const passed=plan.trials?.length===2&&plan.trials.every(t=>t.status==="pass");
            const blockers=plan.trials?.flatMap((t,i)=>{
              if(t.status==="pass")return [];
              const issues=t.rows.filter(c=>c.label!=="pass"||c.warning||c.dispute).map(c=>goalName(c.id));
              const cause=t.learner.stuck.trim()?"读者卡点 · "+t.learner.stuck:issues.join("、");
              return [(i?"新题":"原题")+"复测未通过 · "+(cause||labels[t.status])];
            });
            const audit=plan.audit;
            const review=button(audit?"重新审核技术事实差异":"审核技术事实差异",()=>void testUnderstanding(a,false,{step:"audit"}));
            const rejected=audit?.rows?.filter(row=>row.label!=="supported")||[];
            const canResolve=passed&&!plan.existing&&!audit?.error&&!audit?.passed&&rejected.length>0&&
              rejected.every(row=>row.label==="conflict"&&["changes","omissions"].includes(row.key));
            const resolve=button(reading===a.key?"正在复核…":"修正技术冲突并复测一次",
              ()=>void testUnderstanding(a,false,{step:"resolve_conflict",auditor:auditor||teacher||selected}));
            const report=plan.pedagogy;
            const terms=report?[report.checks.clarity,...(report.checks.additional??[])]:[];
            const findings=report?[...terms,report.checks.focus]:[];
            const advisory=(f:PassageFinding,index:number)=>{
              const level=report?.arbitration?.rulings[f.quote]?.level;
              return index<terms.length&&f.label==="revise"&&(level==="answered"||level==="wording");
            };
            const showDecision=(section:string,d?:Decision)=>{
              if(d?.arbitration_error)nodes.push(text(section+"复核未完成，保留原意见 · "+d.arbitration_error));
              if(!d?.arbitration)return;
              const verdicts={answered:"正文已解答",wording:"可选润色",block:"需要修改",unsure:"依据不足"};
              nodes.push(element("strong",section+"争议复核 · "+d.arbitration.model));
              for(const [quote,r] of Object.entries(d.arbitration.rulings)){
                const detail=element("details");
                detail.append(element("summary",verdicts[r.level]+" · "+quote),text(r.reason));
                if(r.evidence)detail.append(text((fields[r.field]||r.field)+"原文 · "+r.evidence));
                if(r.retell)detail.append(text("读者复述 · "+r.retell));
                nodes.push(detail);
              }
            };
            const localFlag=findings.some((f,i)=>f.label!=="pass"&&!advisory(f,i));
            const flagged=localFlag||!!report?.answers?.some(c=>c.answer.label!=="pass");
            const showBlueprint=(plan:Blueprint)=>{
              const box=element("details");
              const questions=element("ol");
              for(const question of plan.questions)questions.append(element("li",question));
              box.append(element("summary","教学设计与问题链 · "+plan.questions.length+" 步"),
                text("主问题 · "+plan.goal),text("示例起点 · "+plan.scene),text(plan.reader),
                text("容易误解 · "+plan.misconception),questions,text("后续再讲 · "+plan.later));
              if(!plan.earlier?.length)box.append(text("本次没有引用前文小结。"));
              for(const item of plan.earlier??[]){
                box.append(text("前文 · "+item.key+" · "+item.recap));
                if(item.bridge){
                  const {transfer,receive,preceding_attempt,invoke}=item.bridge;
                  for(const [label,site] of [["传入地址",transfer],["接收参数",receive],["前一次尝试",preceding_attempt],["调用并返回",invoke]] as const){
                    if(!site)continue;
                    box.append(text(label+" · "+site.path+" 第 "+site.line+" 行"),element(site===preceding_attempt?"pre":"code",site.code));
                  }
                }
              }
              nodes.push(box);
            };
            const whole=button(reading===a.key?"正在复核…":"按教学设计重写整段",
              ()=>void testUnderstanding(a,false,{step:"rewrite_explanation",auditor:auditor||teacher||selected}));
            const pair=button(reading===a.key?"正在复核…":"协同修订开场和讲解",
              ()=>void testUnderstanding(a,false,{step:"pair_opening",auditor:auditor||teacher||selected}));
            const align=button(reading===a.key?"正在复核…":"按目录主问题重写开场",
              ()=>void testUnderstanding(a,false,{step:"align_opening",auditor:auditor||teacher||selected}));
            const plain=button(reading===a.key?"正在复核…":"用白话改写开场并复测",
              ()=>void testUnderstanding(a,false,{step:"rephrase_opening",auditor:auditor||teacher||selected}));
            const teach=button(reading===a.key?"正在复核…":plan.opening_late?"精简开场并复测一次":"按试读意见修订并复测一次",
              ()=>void testUnderstanding(a,false,{step:"resolve_teaching",auditor:auditor||teacher||selected}));
            const acknowledge=document.createElement("input");
            acknowledge.type="checkbox";
            acknowledge.onchange=()=>update();
            const check=button(report?"重新独立试读本段":"独立试读本段",()=>void testUnderstanding(a,false,{step:"pedagogy"}));
            const confirm=button("人工确认并转入修订稿",()=>void testUnderstanding(a,false,
              flagged?{step:"confirm",draft:{acknowledge_pedagogy:true}}:{step:"confirm"}));
            const hint=text("");
            const improve=button("按卡点修订并复测一次",()=>void iterate(a));
            let retryPair:HTMLButtonElement|undefined;
            let invalidPair=false;
            function update(){
              const dirty=JSON.stringify(draft)!==JSON.stringify(plan!.edit);
              if(retryPair)retryPair.disabled=invalidPair||!!reading||dirty||!selected||!!plan!.warning;
              resolve.disabled=!!reading||dirty||!selected||!canResolve;
              improve.disabled=!!reading||dirty||!selected||plan!.existing;
              review.disabled=!!reading||dirty||!passed||!!plan!.warning||!(auditor||teacher||selected);
              check.disabled=!!reading||dirty||!selected;
              whole.disabled=pair.disabled=align.disabled=plain.disabled=teach.disabled=!!reading||dirty||!selected||!!plan!.warning;
              confirm.disabled=!!(flagged&&!acknowledge.checked)||!!reading||dirty||!passed||!!plan!.warning||plan!.existing||!audit?.passed;
              hint.textContent=plan!.staged?"已转入人工修订稿，请在修订页技术复审后确认发布。":plan!.existing?"已有人工稿，请手动合并。":dirty?"内容已修改，需重新复测。":plan!.warning?plan!.warning:!passed?(blockers?.join("　")||"原题和新题均通过后方可确认。"):!audit?"两题已通过，请加载模型并审核技术事实差异。":!audit.passed?"技术事实存在冲突或证据不足，请核对源码。":flagged&&!acknowledge.checked?"教学试读有待核对项，请修改后复测或人工核对意见。":"两题和技术审核通过，请核对源码、新题与作答后确认。";
            }
            const heading=element("strong","局部修订 · "+(plan.origin?.at||plan.item)+" · "+(fields[plan.field]||plan.field));
            heading.dataset.repair=a.key;nodes.push(heading);
            const decision=iterationAdvice.get(exam.snapshot!)||plan.iteration;
            if(decision){
              const actions={aligned:"主问题开场已通过正文核对、技术复审、两题复测和独立试读",plain:"白话开场已通过原意核对、技术复审、两题复测和独立试读",teaching:"教学修订已通过技术复审、两题复测和独立试读",technical:"技术修订已通过复审与两题复测",local:"本篇补充",bridge:"后文承接",reread:"建议重读，保留原稿",manual:"请人工核对，保留原稿"};
              nodes.push(text(actions[decision.route]+" · "+decision.model+" · "+decision.reason));
              if(decision.route==="aligned"){
                nodes.push(text("目录主问题 · "+decision.basis),text("正文依据 · "+decision.proof?.quote));
                for(const check of decision.previous??[])nodes.push(text("原开场 · "+check.question),text("正文仍有回答 · "+check.answer.quote));
              }
              if(decision.route==="plain"&&decision.proof)nodes.push(text("原意核对 · "+decision.reviewer+" · 正文依据 · "+decision.proof.quote));
              if(decision.route==="aligned"||decision.route==="plain"||decision.route==="technical"||decision.route==="teaching"){
                nodes.push(text("修改前 · "+decision.quote),text("修改后 · "+decision.replacement));
              }
              const target=decision.target&&book?.articles.find(row=>row.key===decision.target);
              if(target)nodes.push(link(target));
            }
            if(plan.related?.length){
              for(const id of [plan.item,...plan.related]){
                const check=r.rows.find(c=>c.id===id);
                nodes.push(text("同段修订 · "+goalName(id)+" · "+(check?.fix||check?.reason||"")));
                if(plan.trials){
                  nodes.push(text(plan.trials.map((t,i)=>{
                    const row=t.rows.find(c=>c.id===id);
                    return (i?"新题":"原题")+" · "+(!row||row.warning||row.dispute?"需核对":labels[row.label]);
                  }).join("　")));
                }
              }
            }
            if(plan.origin){
              const {code,claim}=plan.origin;
              nodes.push(element("code",code),text("核验依据 · "+claim.finding.reason));
              if(claim.disagreement)nodes.push(text("此前判断 · "+claim.disagreement));
            }
            if(plan.lead){
              if(plan.lead.blueprint){
                showBlueprint(plan.lead.blueprint);
                nodes.push(text("原讲解 · "+plan.lead.before),text("整段重写 · "+plan.lead.text),
                  text("开场和讲解一起转入人工稿，转入后可继续编辑。"));
              }else{
              const {text:lead,before,clarify,companion}=plan.lead;
              const body=combineExplanation(before,clarify,companion);
              nodes.push(element("strong","协同修订 · 开场和讲解"),text("讲解新增 · "+lead));
              for(const change of [clarify,companion])if(change)nodes.push(text("原句 · "+change.quote),text("改为 · "+change.replacement));
              nodes.push(
                text(body===null?"讲解原句无法定位，请重新加载":"完整讲解 · "+lead+body),text("讲解试读 · "+plan.lead.review?.model+" · 已通过"),
                text("两段一起转入人工稿，转入后可继续编辑。"));
            }
            }
            nodes.push(text("原段 · "+plan.before));
            for(const [key,name] of [["replacement","修订后"],["question","迁移新题"],["answer","新题参考答案"]] as const){
              const label=element("label",name);
              const box=element("textarea");
              box.rows=key==="replacement"?6:3;
              box.value=draft[key];
              box.disabled=!!reading||plan.staged||!!plan.lead;
              box.oninput=()=>{draft[key]=box.value;edits.set(exam.snapshot!,draft);update()};
              label.append(box);nodes.push(label);
            }
            if(!plan.lead&&!plan.staged&&models?.length){
              const retest=button("复测原题与新题",()=>void testUnderstanding(a,false,{step:"retest",draft}));
              retest.disabled=!!reading||!selected;
              nodes.push(retest);
              if(plan.trials&&!passed&&!plan.existing){
                nodes.push(improve,text("只改当前段，保留两道题和答案。若建议重读或人工判断，将停止并保留原方案。"));
              }
            }
            plan.trials?.forEach((t,i)=>{
              const detail=element("details");
              detail.open=true;
              detail.append(element("summary",(i?"新题":"原题")+"复测 · "+labels[t.status]+" · "+t.novice+" / "+t.teacher),
                text(t.exercise),text("复述 · "+t.learner.retell),text("作答 · "+t.learner.response));
              if(t.learner.stuck)detail.append(text("卡点 · "+t.learner.stuck));
              for(const c of t.rows)detail.append(text(c.id+" · "+labels[c.label]+" · "+[c.reason,c.fix,c.warning].filter(Boolean).join(" ")));
              nodes.push(detail);
            });
            if(!plan.lead&&!plan.existing&&models?.length)nodes.push(check,text("可选。术语与主线分别试读本段。开场有设问时，另查讲解、示例和小结，不看练习答案或已有评分。"));
            if(report){
              showDecision("开场",report);
              showDecision("讲解",plan.lead?.review);
              nodes.push(element("strong","教学试读 · "+report.model));
              for(const [index,f] of findings.entries()){
                const title=index===terms.length?"主线与旁支":terms.length===1?"术语与动作":"术语与动作 "+(index+1)+"/"+terms.length;
                nodes.push(text(title+" · "+(advisory(f,index)?"初审有疑问，复核不阻塞":({pass:"通过",revise:"建议修改",unsure:"待核对"})[f.label])),
                  text("原句 · "+f.quote),text(f.reason));
                if(index===terms.length)for(const branch of report.checks.optional_branches??[]){
                  nodes.push(text("试读认为可后移 · "+branch));
                }
                if(f.fix)nodes.push(text((/[?？]$/.test(f.fix.trim())?"读者疑问 · ":"建议 · ")+f.fix));
              }
              for(const {question,answer} of report.answers??[]){
                nodes.push(element("strong","开场设问 · "+({pass:"已回答",revise:"未回答",unsure:"待核对"})[answer.label]),text(question));
                if(answer.quote)nodes.push(text((fields[answer.field]||answer.field)+"原文 · "+answer.quote));
                nodes.push(text(answer.reason));
              }
              if((flagged||plan.opening_late)&&!plan.existing){
                if(plan.opening_late)nodes.push(text("原问题在段尾。精简时保留原问句，用简短场景引入，必要时在名称旁标注角色。"));
                if(flagged&&!localFlag)nodes.push(text("请核对讲解、示例或小结中的解答，保留开场设问。"));
                if((localFlag||plan.opening_late)&&models?.length&&passed&&audit?.passed){
                  nodes.push(teach,text("只改本段一处。技术复审、两题复测和独立试读全部通过后才替换候选。"));
                }
                const label=document.createElement("label");
                label.append(acknowledge,"已核对教学试读意见，保留这版文字");
                if(flagged)nodes.push(label);
              }
            }
            if(plan.can_rephrase&&!plan.existing&&models?.length&&passed&&audit?.passed){
              nodes.push(whole,text("重新组织开场和整段讲解。保留示例、练习和小结，通过技术复审、两题复测与试读后才替换候选。"));
              nodes.push(pair,text("按目录主问题重写开场，在讲解前补充角色说明，必要时一起澄清原讲解中最多两处关联歧义。两段共同复审、复测，分别试读，全部通过才替换候选。"));
              nodes.push(align,text("开场偏题时，改问目录主问题。另行核对正文能否回答原开场，保留原题和新题。"));
              nodes.push(plain,text("保留原开场的意思，用动作替代代码名。核对原意和正文依据，再做技术复审、两题复测和独立试读。全部通过才替换候选，仍需人工确认。"));
            }
            const preview=teachingPreviews.get(exam.snapshot!);
            if(preview){
              nodes.push(element("strong","试读仍有疑问，未替换候选"),text("本次试改 · "+preview.preview));
              showDecision("开场",preview.decisions?.introduction);
              showDecision("讲解",preview.decisions?.explanation);
              if(preview.blueprint){
                showBlueprint(preview.blueprint);
                nodes.push(text("原讲解 · "+preview.body_before),text("整段试改 · "+preview.lead));
              }else if(preview.lead)nodes.push(text("讲解试加 · "+preview.lead));
              for(const change of [preview.clarify,preview.companion]){
                if(change)nodes.push(text("原句 · "+change.quote),text("试改 · "+change.replacement));
              }
              for(const issue of preview.issues){
                nodes.push(text((issue.field==="explanation"?"讲解 · ":"")+(issue.kind==="payoff"?"开场设问":issue.kind==="focus"?"主线与旁支":"术语与动作")+" · "+issue.quote),text(issue.reason),text(issue.question));
              }
              if(preview.lead&&plan.can_rephrase&&!plan.existing&&models?.length){
                const edited=preview.edited??={opening:preview.preview,lead:preview.lead,
                  clarify:preview.clarify?{...preview.clarify}:undefined,
                  companion:preview.companion?{...preview.companion}:undefined};
                const input=(title:string,value:string,set:(next:string)=>void)=>{
                  const label=element("label",title),box=element("textarea");
                  box.rows=3;box.value=value;box.disabled=!!reading;
                  box.oninput=()=>set(box.value);
                  label.append(box);nodes.push(label);
                };
                nodes.push(text("以下是临时试改，刷新会丢失。修改后重新审核两段，原候选仍在上方。"));
                const combined=element("p","");
                const refreshPair=()=>{
                  if(!preview.body_before)return;
                  const body=combineExplanation(preview.body_before,edited.clarify,edited.companion);
                  invalidPair=body===null;
                  combined.textContent=body===null?"两处原句重叠或无法唯一定位，请重新选择。":"试改后完整讲解 · "+edited.lead+body;
                  update();
                };
                input("试改开场",edited.opening,v=>edited.opening=v);
                if(preview.blueprint){
                  input("试改完整讲解",edited.lead,v=>edited.lead=v);
                  retryPair=button("复测整段试改",()=>void testUnderstanding(a,false,{
                    step:"rewrite_explanation",draft:{opening:edited.opening,explanation:edited.lead},auditor:auditor||teacher||selected}));
                  nodes.push(retryPair);
                }else{
                input("试改讲解引入",edited.lead,v=>{edited.lead=v;refreshPair()});
                nodes.push(text("可同时澄清两处。请从同一段原文选择不重叠的短语或句子，保留其余内容。"));
                for(const key of ["clarify","companion"] as const){
                  const title=key==="clarify"?"试改替换句":"关联替换句";
                  if(preview.body_before){
                    const original=preview.body_before;
                    const label=element("label",key==="clarify"?"选择讲解原句（可选）":"选择关联原句（可选）");
                    const select=element("select");
                    select.disabled=!!reading;
                    const choices=new Set<string>();
                    if(edited[key])choices.add(edited[key].quote);
                    for(const q of [...preview.issues.filter(i=>i.field==="explanation").map(i=>i.quote),
                      ...original.split(/(?<=。)/u),...original.split(/[；：。]/u)]){
                      const quote=q.trim();
                      if(quote.length>=3&&quote.length<=120&&quote!==original&&original.split(quote).length===2
                        &&!/[。！？\n]/u.test(quote.replace(/。$/u,"")))choices.add(quote);
                    }
                    select.add(new Option("此处不修改",""));
                    for(const q of choices)select.add(new Option(q,q));
                    select.value=edited[key]?.quote??"";
                    const replacement=element("textarea");
                    const editLabel=element("label",title);
                    replacement.rows=4;
                    replacement.disabled=!!reading;
                    replacement.value=edited[key]?.replacement??"";
                    editLabel.hidden=!edited[key];
                    replacement.oninput=()=>{const current=edited[key];if(current)current.replacement=replacement.value;refreshPair()};
                    select.onchange=()=>{
                      const quote=select.value;
                      edited[key]=quote?{quote,replacement:quote}:undefined;
                      replacement.value=quote;
                      editLabel.hidden=!quote;refreshPair();
                    };
                    label.append(select);editLabel.append(replacement);nodes.push(label,editLabel);
                  }else if(edited[key]){
                    const change=edited[key];
                    input(title,change.replacement,v=>change.replacement=v);
                  }
                }
                retryPair=button("复测这两段试改",()=>void testUnderstanding(a,false,
                  {step:"pair_opening",draft:edited,auditor:auditor||teacher||selected}));
                nodes.push(combined,retryPair);refreshPair();
                }
              }
            }
            if(!plan.lead&&passed&&!plan.existing&&models?.length)nodes.push(review);
            if(audit?.error)nodes.push(text(audit.error));
            else if(audit){
              nodes.push(element("strong","技术事实差异 · "+audit.model+" · "+audit.revision.slice(0,12)));
              const titles:Record<string,string>={changes:"新增与改写",omissions:"遗漏条件",premise:"新题前提",answer:"参考答案"};
              for(const f of audit.rows){
                const detail=element("details");
                detail.open=f.label!=="supported";
                detail.append(element("summary",titles[f.key]+" · "+({supported:"有依据",conflict:"冲突",unsure:"证据不足"})[f.label]),text(f.reason));
                if(f.basis)detail.append(text(({removed:"被删原文",exclusive:"穷举表述",premise:"缺少前提的断言"})[f.basis.kind]+" · "+f.basis.quote));
                for(const q of f.quotes)detail.append(text(q.at),element("code",q.code));
                nodes.push(detail);
              }
            }
            if(!plan.lead&&canResolve&&models?.length){
              nodes.push(resolve,text("只修改一处原文。技术复审和两题复测都通过后才替换候选，仍需人工确认。"));
            }
            const failure=technicalErrors.get(exam.snapshot!);
            if(failure)nodes.push(text(failure));
            update();nodes.push(hint);
            if(!plan.existing)nodes.push(confirm);
          }
        }
        row(...nodes);
      }
    } else if (active === "盲读复核") {
      empty="暂无可补测的已发布稿件或当前版本的盲读记录。";
      const available=lessons.filter(a=>a.teaching?.reading_snapshot &&
        !book?.memory?.some(m=>m.key===a.key&&m.state==="invalid"));
      const needsRoute=(a:Article)=>a.teaching?.route_snapshot && a.teaching.blind_read?.questions.some(
        (_,i)=>!book?.reader_plans?.some(p=>p.origin===a.key&&p.index===i));
      const pendingRoutes=reads.filter(needsRoute);
      const assessable=book.reader_plans?.some(p=>p.targets.some(t=>t.assessment));
      const splittable=book.reader_plans?.some(p=>p.can_split);
      const auditable=book.reader_plans?.some(p=>p.targets.some(t=>t.checks));
      if(available.length||pendingRoutes.length||assessable||splittable||auditable){
        if(auditable)list.append(text("源码复核会向所选模型发送本篇子问题、目录条件及锁定版本的源码片段。不会发送正文或代替人工核验。"));
        if(splittable)list.append(text("细化时只发送原问题和目录中的教学目标、主例与对照要求。保存新标准后需重新评估受影响的回答。"));
        if(assessable)list.append(text("回答评估会发送原问题、目标和已发布正文选段。模型结论与人工核验分开记录。"));
        if(available.length)list.append(text("补测只向所选模型发送已发布正文片段、图和问题。不改动原稿，也不补签首次验收。"));
        if(pendingRoutes.length)list.append(text("分流会向所选模型发送疑问、目录目标、已发布小结及已核验答案。建议不会自动关闭追问。"));
        if(models?.length){
          const select=element("select");
          select.setAttribute("aria-label","补测模型");
          select.add(new Option("选择盲读模型",""));
          for(const name of models) select.add(new Option(name,name));
          select.value=selected;
          select.disabled=!!reading;
          select.onchange=()=>{chooseNovice(select.value);draw()};
          list.append(select);
        }
        for(const a of available){
          const start=button(reading===a.key?"请求中…":models?.length?"补做盲读":"加载盲读模型",()=>void askReader(a));
          start.disabled=!!reading||!!models?.length&&!selected;
          row(link(a),text(a.question),start);
        }
      }
      if(readingError||error)list.append(text(readingError||error));
      const flags:Record<string,string>={review_needed:"开放题，需判断推理",consistent:"选项与引文匹配",
        mismatch:"推理或路径需核对",unverified_quote:"引文未找到",incomplete:"记录不完整",matched:"图中路径覆盖完整"};
      for(const a of reads){
        const r=a.teaching!.blind_read!;
        const t=r.transfer_check;
        const nodes=[link(a),text("学习目标 · "+(a.teaching!.points[0]?.test||a.question)),
          element("strong",(r.supplemental?"发布后补测 · "+r.model:"首次写作盲读")+" · 未提供答案与源码"),text(r.self_check),text("预测 · "+r.prediction),text("理由 · "+r.reason)];
        if(t){
          nodes.push(element("strong","换个情境 · "+(flags[t.status]||"待核对")));
          if(t.task?.question)nodes.push(text(t.task.question));
          if(t.case)nodes.push(text("情境 · "+t.case));
          if(t.reasoning)nodes.push(text("推理 · "+t.reasoning));
          if(t.observation)nodes.push(text("还需观察 · "+t.observation));
          if(t.quote)nodes.push(text("文中依据 · 「"+t.quote+"」"));
        }
        if(r.diagram_status)nodes.push(text("读图 · "+(flags[r.diagram_status]||"待核对")));
        const route=a.teaching!.routing;
        const labels={local:"本篇补充",later:"后文承接",check:"核验已有答案",manual:"人工判断"};
        for(const [i,q] of r.questions.entries()){
          nodes.push(text("「"+q.quote+"」 · "+q.question));
          const plan=book.reader_plans?.find(p=>p.origin===a.key&&p.index===i);
          if(plan){
            const assess=(item:Assessment,key?:string)=>{
              const verdict=item.result;
              const scope=key?"本篇":"联合";
              if(verdict){
                const result={sufficient:"回答充分",partial:"覆盖不全",unsure:"无法判断"};
                const detail=element("details");
                detail.open=true;
                detail.append(element("summary",scope+"评估 · "+result[verdict.label]+" · "+verdict.model),text(verdict.reason));
                if(verdict.gap)detail.append(text("待补充 · "+verdict.gap));
                const citations=element("details");
                citations.append(element("summary",`核对原文 · ${verdict.quotes.length} 处`));
                for(const q of verdict.quotes){
                  const article=key??plan.targets[q.article-1]?.key;
                  const title=book?.articles.find(t=>t.key===article)?.title;
                  citations.append(text(q.id+" · "+(title??article)+" · 「"+q.text+"」"));
                }
                if(verdict.quotes.length)detail.append(citations);
                nodes.push(detail);
              }
              const label=key?"评估本篇回答":"联合评估原问题";
              const run=button(reading===a.key?"请求中…":!models?.length?"加载评估模型":(verdict?"重新":"")+label,()=>{
                if(!models?.length)void askReader(a);
                else void editPlan(a,i,item.snapshot,"assess_answer",{model:selected,target:key??null});
              });
              run.disabled=!!reading||!!models?.length&&!selected;
              nodes.push(run,element("br"));
            };
            const progress={planned:"待写作",pending:"已发布，待核验",invalid:"稿件待复审",verified:"已人工核验",reopened:"稿件已更新，重新核验"};
            nodes.push(element("strong",`承接计划 · 已核验 ${plan.verified} / ${plan.targets.length}${plan.complete?" · 已完成":""}`));
            if(plan.stale_checks)nodes.push(text("目录依据已变化或缺失，请重新细化后再核验。"));
            if(plan.designer)nodes.push(text("写作前验收标准 · "+plan.designer));
            if(plan.can_split){
              const split=button(reading===a.key?"请求中…":!models?.length?"加载细化模型":plan.designer?"重新细化子问题":"细化子问题",()=>{
                if(!models?.length){void askReader(a);return}
                if(plan.stale_checks&&!window.confirm("目录条件已变化。重新细化将清除这条计划中已失效的人工核验记录，是否继续？"))return;
                if(plan.designer&&!window.confirm("替换当前子问题及验收标准？变化的标准需要重新评估。"))return;
                void editPlan(a,i,plan.snapshot,"split_question",{model:selected});
              });
              split.disabled=!!reading||!!models?.length&&!selected;
              nodes.push(element("br"),split);
            }
            for(const step of plan.targets){
              const target=book.articles.find(x=>x.key===step.key);
              if(!target)continue;
              nodes.push(text(progress[step.status]),link(target),text("本篇范围 · "+step.goal));
              const audit=step.source_audit;
              if(step.checks){
                const run=button(reading===a.key?"请求中…":!models?.length?"加载源码复核模型":audit?"重新复核源码":"复核本篇源码",()=>{
                  if(!models?.length){void askReader(a);return}
                  void editPlan(a,i,plan.snapshot,"audit_source",{target:step.key,model:selected});
                });
                run.disabled=!!reading||!!models?.length&&!selected;
                nodes.push(element("br"),run);
                if(audit)nodes.push(text(audit.model+" · "+audit.revision.slice(0,10)+" · "+audit.focus.path+" L"+audit.focus.start+"–"+audit.focus.end));
                if(step.source_blocked)nodes.push(text("源码依据有争议或已失效。暂停本篇自动评估，写作只沿用原问题和目标。请核对目录条件后重新复核。"));
              }
              const checks=Object.entries(step.checks??{}).sort(([a],[b])=>Number(a.endsWith("#contrast"))-Number(b.endsWith("#contrast")));
              for(const [id,check] of checks){
                const box=element("details");
                box.open=true;
                const label=id.endsWith("#example")?"主例":id.endsWith("#contrast")?"对照":"子问题";
                box.append(element("summary",label+" · "+check.question),text("验收标准 · "+check.criterion));
                if(check.basis){
                  const source=element("details");
                  source.append(element("summary","核对目录条件"),text(check.basis));
                  box.append(source);
                }
                const preflight=step.preflight?.[id];
                if(preflight){
                  for(const note of preflight.boundaries)box.append(text("源码预检 · "+note));
                  if(preflight.warning)box.append(text("需要核对 · "+preflight.warning));
                }
                const finding=audit?.items[id];
                if(finding){
                  const status={supported:"源码支持",conflict:"与源码冲突",unsure:"依据不足"};
                  box.append(text(status[finding.label]+" · "+finding.reason));
                  for(const note of finding.boundaries??[])box.append(text("相等时核对 · "+note));
                  if(finding.quotes.length){
                    const code=element("details");
                    code.append(element("summary","查看源码 · "+finding.quotes.length+" 行"),
                      element("pre",finding.quotes.map(q=>"L"+q.line+"  "+q.text).join("\n")));
                    box.append(code);
                  }
                }
                if(step.can_revise){
                  const draftKey=JSON.stringify([plan.snapshot,id]);
                  const draft=drafts.get(draftKey);
                  if(!draft){
                    const start=button("局部修订",()=>{
                      drafts.set(draftKey,{question:check.question,criterion:check.criterion});
                      readingError="";
                      draw();
                    });
                    start.disabled=!!reading;
                    box.append(start);
                  }else{
                    const form=element("fieldset");
                    form.append(element("legend","仅修订本题 · 原目录条件保持不变"));
                    const warning=draft.warning?text("建议需要修正 · "+draft.warning):undefined;
                    for(const field of ["question","criterion"] as const){
                      const label=element("label",field==="question"?"修订问题":"修订验收标准");
                      const input=element("textarea");
                      input.rows=field==="question"?2:4;
                      input.style.width="100%";
                      input.value=draft[field];
                      input.disabled=!!reading;
                      input.oninput=()=>{draft[field]=input.value;delete draft.warning;warning?.remove()};
                      label.append(input);
                      form.append(label);
                    }
                    if(warning)form.append(warning);
                    const params={target:step.key,check:id,model:selected};
                    const suggest=button(!models?.length?"加载修订模型":"生成本题建议",()=>{
                      if(!models?.length){void askReader(a);return}
                      if((draft.question!==check.question||draft.criterion!==check.criterion)&&!window.confirm("用新建议替换输入框中的草稿？"))return;
                      void editPlan(a,i,plan.snapshot,"revise_check",params,v=>drafts.set(draftKey,v));
                    });
                    const save=button("复核并保存本题",()=>{
                      void editPlan(a,i,plan.snapshot,"revise_check",{...params,draft:{question:draft.question,criterion:draft.criterion}});
                    });
                    const cancel=button("取消修订",()=>{drafts.delete(draftKey);readingError="";draw()});
                    suggest.disabled=!!reading||!!models?.length&&!selected;
                    save.disabled=!!reading||!selected;
                    cancel.disabled=!!reading;
                    form.append(text("建议只填入草稿。保存前会重新复核本篇源码，已发布正文保持不变。"),suggest,save,cancel);
                    if(readingError)form.append(text(readingError));
                    box.append(form);
                  }
                }
                const refs=step.assessment?.result?.checks?.[id];
                if(refs)box.append(text(refs.length?"对应引文 · "+refs.join("、"):"未找到充分依据"));
                nodes.push(box);
              }
              if(step.supplied)nodes.push(text("本版本写作材料已包含该疑问。"));
              if(step.assessment)assess(step.assessment,step.key);
              if(step.quote)nodes.push(text("已核验原文 · 「"+step.quote+"」"));
              if(step.version&&!plan.stale_checks){
                const done=step.status==="verified";
                const answer=button(done?"撤回本篇核验":"核验本篇回答",()=>{
                  const quote=done?"":window.prompt("确认该篇已回答分配范围内的问题。请粘贴讲解、示例推演或小结中的连续原文（6 至 480 字）。",target.summary?.recap??"")?.trim();
                  if(quote===undefined||(!done&&!quote))return;
                  void editPlan(a,i,plan.snapshot,"review_answer",{target:step.key,version:step.version,quote});
                });
                answer.disabled=!!reading;
                nodes.push(answer);
              }
            }
            if(plan.joint){
              nodes.push(element("hr"),element("strong","联合检查原问题"));
              assess(plan.joint);
              if(plan.complete&&plan.joint.result&&plan.joint.result.label!=="sufficient")
                nodes.push(text("人工核验已完成，联合评估仍有疑问，请核对上述缺口。"));
            }
            else if(plan.sufficient!==undefined)nodes.push(text(`单篇评估充分 ${plan.sufficient} / ${plan.targets.length}。全部充分后可联合检查原问题。`));
            const cancel=button("撤销承接计划",()=>{
              if(window.confirm("撤销该问题的承接安排和人工核验记录？已发布文章保持不变。"))
                void editPlan(a,i,plan.snapshot,"cancel_question");
            });
            cancel.disabled=!!reading;
            nodes.push(element("hr"),cancel);
            continue;
          }
          const item=route?.rows[i];
          if(item && route){
            nodes.push(element("strong","分流建议 · "+labels[item.action]+" · "+route.model),text(item.reason));
            for(const c of item.citations){
              const evidence=book.articles.find(x=>x.key===c.article);
              nodes.push(text("已有依据 "+c.id+" · "+(evidence?.title??c.article)+" · 「"+c.text+"」"));
            }
            if(item.missing)nodes.push(text("尚需解释 · "+item.missing));
            for(const key of item.targets){
              const target=book.articles.find(x=>x.key===key);
              if(target)nodes.push(element("p",target.summary?"建议核对已发布篇目":"建议后续写作承接"),link(target));
            }
            if(item.action==="later"){
              const assign=button("加入写作计划",()=>void editPlan(a,i,route.snapshot,"assign_question"));
              assign.disabled=!!reading;
              nodes.push(text("加入后，后文写作将收到这条疑问。每篇发布后分别核验。"),assign);
            }
          }
        }
        if(needsRoute(a)){
          const routeBtn=button(reading===a.key?"请求中…":models?.length?"分流盲读追问":"加载分流模型",()=>void askReader(a,true));
          routeBtn.disabled=!!reading||!!models?.length&&!selected;
          nodes.push(routeBtn);
        }
        if(r.questions.length){
          const related=(book.questions??[]).filter(q=>[a.key,a.reference].includes(q.origin)
            && q.target && ![a.key,a.reference].includes(q.target));
          if(related.length)nodes.push(element("hr"),element("strong","本篇已有跨篇追问 · 请核对是否涵盖上述疑问"));
          for(const q of related){
            const target=book.articles.find(x=>x.key===q.target||x.reference===q.target);
            const stale=target&&book.memory?.some(m=>m.key===target.key&&m.state==="invalid");
            nodes.push(text(q.question),element("small",(stale?"承接稿待复审":statuses[q.status]??q.status)+" · "),
              target?link(target):element("span",q.target!));
          }
        }
        nodes.push(text("盲读记录仅供复核，不能证明读者已经掌握。"));
        row(...nodes);
      }
    } else if (active === "知识点依赖") {
      empty="尚无知识点计划";
      if(lessons.some(a=>a.teaching?.readiness)){
        list.append(text("先修试读只发送本篇标题和主问题、有效阅读先修的术语与小结、尚未讲解的先修标题和后文目录。建议供后续写作参考，不改动已发布文章。"));
        if(models?.length){
          const select=element("select");
          select.setAttribute("aria-label","先修试读模型");
          select.add(new Option("选择先修试读模型",""));
          for(const name of models)select.add(new Option(name,name));
          select.value=selected;
          select.disabled=!!reading;
          select.onchange=()=>{chooseNovice(select.value);draw()};
          list.append(select);
        }
        if(readingError)list.append(text(readingError));
      }
      if(lessons.length && !query.value.trim()){
        const checks=lessons.reduce((n,a)=>n+a.teaching!.points.filter(p=>p.field!=="recap").length,0);
        list.append(text(lessons.length+" 篇主目标 · "+checks+" 项验证 · "+points.length+" 条差异审核记录"));
      }
      const flagged=lessons.filter(a=>a.teaching?.scope);
      if(flagged.length){
        list.append(text("写作前检查 · "+flagged.length+" 篇建议梳理主问题。分步用于同一篇的写作，不改变看板依赖。"));
        for(const a of flagged){
          const scope=a.teaching!.scope!;
          const detail=element("details");
          detail.append(element("summary",a.title+" · "+scope.reasons.join(" · ")),link(a),
            text("写作主线 · "+scope.main));
          if(scope.checks.length>=2&&scope.checks.length<=4){
            detail.append(text("首次写作计划 · "+scope.checks.length+" 段分别起草，逐段核对源码引文和解释。合稿再逐项检查前提与结论。语义审核退回时限修一次，证据不足或修后仍未通过则停止，需人工复核。"));
          }else if(scope.checks.length>4){
            detail.append(text("核对项超过 4 个，本篇按整篇起草。建议先复核目录范围。"));
          }
          for(const [index,check] of scope.checks.entries()){
            if(check!==scope.main||scope.checks.length>1)detail.append(text("分步核对 "+(index+1)+" · "+check));
          }
          const original=element("details");
          original.append(element("summary","查看原始目录问题"),text(a.question));
          detail.append(original);
          list.append(detail);
        }
      }
      for(const a of lessons){
        const plan=a.teaching!;
        const state=book.memory?.find(m=>m.key===a.key)?.state;
        const invalid=state==="invalid";
        const status=invalid?"待复审":!a.summary?"计划讲解":plan.supplied?"已发布":"旧稿 · 未记录首次写作证据";
        const nodes=[link(a),element("strong"," · "+status)];
        if(plan.opening){
          const opening=element("details");
          const readerQuestion=plan.readiness?.result?.question;
          opening.append(element("summary","开场规划 · "+(readerQuestion||plan.opening.question)));
          if(readerQuestion)opening.append(text("写作目标 · "+plan.opening.question));
          if(plan.opening.scene)opening.append(text("主例条件 · "+plan.opening.scene));
          opening.append(text("第一句提出读者能观察的问题，主例演示，讲解说明原因，小结回答。"));
          nodes.push(opening);
        }
        const readiness=plan.readiness;
        if(readiness){
          const run=button(reading===a.key?"试读中…":!models?.length?"加载先修试读模型":readiness.result?"重新试读先修知识":"先修试读",()=>void askReader(a,false,true));
          run.disabled=!!reading||!!models?.length&&!selected;
          nodes.push(text(`阅读先修 · 有效材料 ${readiness.prior.length} 篇 · 尚无有效讲解 ${readiness.pending.length} 篇`),run);
          if(readiness.pending.length){
            const missing=element("details");
            missing.append(element("summary","哪些先修篇目还不能引用？"));
            for(const k of readiness.pending){
              const prev=lessons.find(r=>r.key===k);
              if(prev)missing.append(element("br"),link(prev));
            }
            nodes.push(missing);
          }
          if(readiness.stale)nodes.push(text("试读材料已变化，旧建议已停用。"));
          if(readiness.result){
            if(a.summary)nodes.push(text(readiness.supplied?"本版写作材料已包含这些术语提示。":"本版没有使用这组提示的记录。"));
            nodes.push(text("初学者追问 · "+readiness.result.question+" · "+readiness.model));
            const labels={recall:"前文回顾",introduce:"本篇简释",defer:"留给后文",unsure:"待判断"};
            for(const item of readiness.result.items){
              nodes.push(text(labels[item.action]+" · "+item.term+" · "+item.reason));
              const ref=lessons.find(r=>r.key===item.article);
              if(ref){
                nodes.push(link(ref));
                if(item.action==="recall")nodes.push(text("前文释义 · "+ref.summary?.terms[item.term]));
                if(item.action==="defer")nodes.push(text("后文目标 · "+ref.question));
              }
            }
          }
        }
        for(const p of plan.points){
          const main=p.field==="recap";
          const goal=p.test.replace(/^本篇问答[：:]\s*/,"").replace("核对「核对","核对「");
          const line=text((main?(goal.endsWith("？")?"主问题 · ":"读完能判断 · "):"验证 · ")+goal);
          line.title=p.id;
          nodes.push(line);
          if(!invalid && p.excerpt)nodes.push(text((main?"小结 · ":"正文摘录 · ")+p.excerpt));
          if(!invalid && p.check)nodes.push(text("专项审核 · "+({supported:"有依据",conflict:"有冲突",uncertain:"证据不足"}[p.check]||"未核验")));
        }
        for(const ref of plan.prerequisites){
          const prior=book.articles.find(x=>x.key===ref.article);
          const relation=ref.reading&&ref.writing?"阅读与写作先修":ref.reading?"阅读先修":"写作先修";
          const handed=!invalid && plan.supplied?.[ref.article]?.point===ref.point;
          nodes.push(element("span",relation+" · "),prior?link(prior):element("strong",ref.article));
          nodes.push(text((handed?"写作时已提供小结 · ":"前置目标 · ")+(prior?.teaching?.points[0]?.test??prior?.question??ref.point)));
        }
        if(!plan.prerequisites.length)nodes.push(text("从基础编程开始"));
        nodes.push(element("small",plan.source.path+" · "+plan.source.start+"–"+plan.source.end+" 行"));
        row(...nodes);
      }
      for(const {a,name,point} of points){
        const detail=pointDetails(name,point,key=>book?.articles.find(x=>x.key===key)?.title||key);
        detail.open=true;
        row(link(a),text("发布时的审核记录"),detail);
      }
    } else if (active === "书稿记忆" || active === "待复审") {
      const labels={planned:"计划讲解",explained:"已经讲解",confirmed:"人工确认",invalid:"已失效"};
      for(const r of book.memory||[]){
        if(active==="待复审" && r.state!=="invalid")continue;
        const article=book.articles.find(a=>a.key===r.key);
        if(!article)continue;
        const causes=r.causes.map(k=>book?.articles.find(a=>a.key===k)?.title||k);
        row(element("strong",labels[r.state]+" · "),link(article),text(causes.length?"需复审，相关前文或原因 · "+causes.join("、"):r.text));
      }
      empty="没有待复审的文章";
    } else if (active === "拆分审核") {
      empty = "当前大纲没有拆分审核记录";
      book.planning.forEach((r, i) => row(element("strong", (i+1) + " · " +
        (r.stage === "review" ? "目录审读" : "拆分校验") + (r.verdict === "pass" ? " · 通过" : " · 退回")),
        text(r.detail.replace(/^> ?/gm,""))));
      list.prepend(element("small", "仅显示本次大纲的审核历史，标签计数为退回次数，含后来已修订的记录。"));
      if (!book.planning.length) list.append(text(empty));
      else if (list.childElementCount === 1) list.append(text("没有匹配的记录"));
    } else if (active === "写作追问") {
      empty = book.questions === null ? "这本书还没有写作追问记录。拆分审核和文章教学问题单独展示。" : "暂无写作追问";
      const audit = book.question_audit;
      if (audit) {
        const heading = audit.published === audit.total ? "全书追问复核" : "写作进度";
        list.append(element("strong", heading + " · 已发布 " + audit.published + " / " + audit.total),
          text("已验证 " + audit.verified + " · 待后文回答 " + audit.assigned
            + " · 未分配 " + audit.unassigned + " · 重新打开 " + audit.reopened));
        if (audit.current < audit.published) {
          list.append(text("有 " + (audit.published - audit.current) + " 篇发布记录需要重新验收。"));
        }
        if (audit.repeated.length) list.append(text("同题多次出现，请核对承接安排 · " + audit.repeated.length + " 题"));
        list.append(element("small", "统计仅含文章验收记录，补充清单不计入。"));
      }
      const start = list.childElementCount;
      for (const q of book.questions ?? []) {
        const nodes = [element("strong", statuses[q.status] ?? q.status), text(q.question)];
        if (audit?.repeated.includes(q.question)) nodes.push(element("small", "同题多次出现"));
        const local = q.origin === q.target;
        for (const [label,key] of (local ? [["本篇回答",q.origin]] : [["来源",q.origin],["承接",q.target]])) {
          const a = book.articles.find(x => x.key === key || x.reference === key);
          nodes.push(element("small", label + " · "), a ? link(a) : element("span", key || "待分配"), element("br"));
        }
        if (q.answer) nodes.push(text(q.answer));
        if (q.status === "verified" && q.evidence) {
          const e = q.evidence;
          const source = element("details");
          source.append(element("summary", "核对源码 · 第 " + e.guard + "–" + e.exit + " 行"),
            element("small", e.path), element("pre", "if " + e.condition + "\n    " + e.statement));
          nodes.push(source);
        }
        row(...nodes, element("small", q.id));
      }
      if (start && list.childElementCount === start) list.append(text(query.value ? "没有匹配的记录" : empty));
    } else if (active === "已发布") {
      for (const a of summary) {
        const d = a.summary!;
        const terms = element("details");
        terms.append(element("summary", "术语 · " + Object.keys(d.terms).length));
        for (const [k,v] of Object.entries(d.terms)) terms.append(text(k + " · " + v));
        row(link(a), text(d.recap), text("输入 · " + d.input), text("结果 · " + d.result), terms);
      }
    } else {
      for (const {a,s} of advice) {
        const reason = !s.target && s.manual_reason ? [text("核对原因 · " + s.manual_reason)] : [];
        row(link(a), element("small", s.target ?? "人工核对"), ...reason, text(s.suggestion));
      }
    }
    if (!list.childElementCount) list.append(text(query.value ? "没有匹配的记录" : empty));
    list.scrollTop = y;
  }
  async function load() {
    error = "";
    draw();
    try {
      inventories.clear();
      editors.clear();
      book = await getTransport().request<BookContext>("GET", "/api/tasks/" + encodeURIComponent(root.id) + "/book-context");
    } catch (e) { error = "书籍上下文读取失败 · " + String(e); }
    if (dialog.open) draw();
  }
  query.oninput = () => { list.scrollTop = 0; draw(); };
  if (isBook) void load(); else draw();
}
