import { pointDetails, type Comparison } from "./book_knowledge";
import { getTransport } from "./transport";
import { renderMarkdown, docDirname } from "./markdown";
import { enhanceRenderedMarkdown } from "./codeblock";

type Revision = { base:string; version:number; markdown:string; note:string; status:string };
type Saved = { original:string; revision:Revision };
function element<K extends keyof HTMLElementTagNameMap>(tag: K, text = "") {
  const el=document.createElement(tag);
  el.textContent=text;
  return el;
}
function action(text:string) {
  const btn=element("button",text);
  btn.type="button";
  btn.className="code-block-btn";
  return btn;
}

export function attachManuscript(view: HTMLElement, path: string, original: string) {
  const match=/^docs\/books\/([a-z0-9_-]+)\/chapters\/([a-z0-9_-]+)\/([a-z0-9_-]+)(?:\.article)?\.md$/.exec(path);
  if (!match) return;
  const [,book,chapter,key]=match;
  const url="/api/books/"+book+"/manuscript/"+chapter+"/"+key;
  const body=view.querySelector<HTMLElement>(".doc-viewer-body")!;
  const open=action("人工审改");
  view.querySelector('[data-act="close"]')!.before(open);
  const panel=element("section");
  panel.style.cssText="min-height:0;flex:1;overflow:auto;padding:14px";
  panel.hidden=true;
  body.after(panel);
  const status=element("div");
  status.setAttribute("role","status");
  const area=element("textarea");
  area.setAttribute("aria-label","修订 Markdown");
  area.style.cssText="width:100%;height:43vh;box-sizing:border-box;font:14px/1.6 monospace";
  const note=element("textarea");
  note.setAttribute("aria-label","正文审核意见");
  note.placeholder="审核意见，要求修改时必填";
  note.maxLength=2000;
  note.style.cssText="width:100%;box-sizing:border-box";
  const decision=element("select");
  decision.setAttribute("aria-label","正文审核状态");
  for (const [k,v] of Object.entries({draft:"修订中",revise:"要求修改",accepted:"建议通过（未发布）"})) decision.add(new Option(v,k));
  const preview=action("预览修订稿"), save=action("保存修订稿"), download=action("下载 Markdown");
  const rendered=element("div");
  rendered.hidden=true;
  rendered.className="markdown-body";
  const source=element("details");
  const pre=element("pre",original);
  pre.style.whiteSpace="pre-wrap";
  source.append(element("summary","对照原文"),pre);
  let current:Revision|undefined;
  const review=action("技术复审"), publish=action("确认发布");
  const reviewer=element("select");
  reviewer.setAttribute("aria-label","技术复审模型");
  reviewer.add(new Option("选择技术复审模型",""));
  const verdict=element("div");
  verdict.style.whiteSpace="pre-wrap";
  type Change = {field:string;before:string;after:string};
  const names:Record<string,string>={
    introduction:"开篇", explanation:"正文", recap:"小结", self_check:"自测问题",
    answer:"自测答案", example_input:"示例输入", example_result:"示例结果", example_reason:"示例推演"
  };
  let local=false;
  let spared:string[]=[];
  let token="";
  let busy=false;
  const clear=()=>{token="";publish.disabled=true;verdict.textContent="";};
  reviewer.onchange=clear;
  clear();
  function lock(value:boolean){
    busy=value;
    for(const control of [area,note,decision,save,reviewer,review])control.disabled=value;
    publish.disabled=value||!token;
  }
  review.onclick=async()=>{
    if(!current?.version || area.value!==current.markdown || note.value!==current.note || decision.value!==current.status){
      status.textContent="请先保存当前修订稿。";return;
    }
    if(!reviewer.value){status.textContent="请选择技术复审模型。";return;}
    clear();lock(true);status.textContent="正在核对源码、语义变化和后文引用…";
    try{
      const data=await getTransport().request<{token:string|null;verdict:{label:string;reason:string;quote:string;line:string};impact:Record<string,string[]>;changes:Change[];local:boolean;comparison?:Comparison|null}>("POST",url+"/review",
        {action:"review",base:current.base,version:current.version,model:reviewer.value});
      const v=data.verdict;
      token=data.token||"";
      status.textContent=token?"复审通过，请核对后确认发布。":v.label==="unsure"?"证据不足，请补充后复审。":"技术复审退回，请修改。";
      local=data.local;
      const scope=local?"本篇确认或自测修改，后文验收保持有效。":"发布后待复审 · "+(Object.keys(data.impact).join("、")||"无");
      verdict.textContent=[v.reason,v.quote?v.line+" · "+v.quote:"",scope].filter(Boolean).join("\n");
      spared=(data.comparison?.exempt??[]).filter(key=>!(key in data.impact));
      if(data.comparison){
        verdict.append(element("h4","知识点依赖"));
        if(data.comparison.retry_reason) verdict.append(element("p","首次"+data.comparison.retry_reason+"，已自动重试一次。"));
        if(data.comparison.diagnostic) verdict.append(element("p",data.comparison.diagnostic+"，后文保留复审。"));
        if(spared.length) verdict.append(element("p","以下后文拟保留验收，请核对引文 · "+spared.join("、")));
        for(const [name,point] of Object.entries(data.comparison.points)){
          const details=pointDetails(name,point);
          details.open=true;
          verdict.append(details);
        }
      } else if(!local && Object.keys(data.impact).length){
        verdict.append(element("p","未取得可用的知识点比较，按原依赖范围复审。"));
      }
      for(const change of data.changes){
        const diff=element("details");
        diff.open=data.changes.length===1;
        diff.append(element("summary",names[change.field]||"术语解释"),
          element("p","原文 · "+change.before),element("p","修订 · "+change.after));
        verdict.append(diff);
      }
      for(const [key,causes] of Object.entries(data.impact)){
        verdict.append(element("div",key+" 依赖 "+causes.join("、")));
      }
    }catch(e){status.textContent="复审失败，原文未变。"+String(e);}
    finally{lock(false);}
  };
  publish.onclick=async()=>{
    if(!token || !current || !confirm(spared.length?"确认发布并按知识点审核保留这些后文的验收？"+spared.join("、"):local?"本篇通过技术复审，确认发布并保留后文验收？":"将替换正式文章，更新整书目录，并标记受影响的后文。确认发布？"))return;
    lock(true);status.textContent="正在发布…";
    try{
      const data=await getTransport().request<{pending:Record<string,string[]>;memory:string;edition:string}>("POST",url+"/review",
        {action:"publish",base:current.base,version:current.version,token});
      token="";busy=false;
      status.textContent="发布完成，已更新目录。待复审 "+Object.keys(data.pending).length+" 篇。"+data.edition+data.memory+"请关闭并重新打开文章。";
      open.disabled=true;
    }catch(e){clear();lock(false);status.textContent="未确认发布结果，请刷新核对。"+String(e);}
  };
  const pending=()=>{ clear(); status.textContent="有未保存的修改，关闭前请保存或下载。"; };
  area.oninput=()=>{ decision.value="draft"; pending(); };
  note.oninput=decision.onchange=pending;
  preview.onclick=()=>{
    area.hidden=!area.hidden;
    rendered.hidden=!area.hidden;
    preview.textContent=area.hidden?"继续编辑":"预览修订稿";
    if (area.hidden) {
      rendered.innerHTML=renderMarkdown(area.value,{baseDir:docDirname(path)});
      enhanceRenderedMarkdown(rendered);
    }
  };
  download.onclick=()=>{
    const link=element("a");
    link.href=URL.createObjectURL(new Blob([area.value],{type:"text/markdown;charset=utf-8"}));
    link.download=key+".manual.md";
    link.click();
    setTimeout(()=>URL.revokeObjectURL(link.href),1000);
  };
  save.onclick=async()=>{
    if (!current) return;
    if (!area.value.trim() || (decision.value==="revise" && !note.value.trim())) {
      status.textContent="请填写正文，要求修改时还需填写审核意见。"; return;
    }
    const edit={...current,markdown:area.value,note:note.value,status:decision.value};
    clear();lock(true);
    try {
      const result=await getTransport().request<Saved>("POST",url,edit);
      current=result.revision;
      status.textContent="修订稿已保存 · 版本 "+current.version+"，已发布原文保持不变。";
    } catch(e) { status.textContent="保存失败，编辑内容已保留。"+String(e); }
    finally {lock(false);}
  };
  open.onclick=async()=>{
    panel.hidden=!panel.hidden;
    body.style.display=panel.hidden?"":"none";
    open.textContent=panel.hidden?"人工审改":"查看原文";
    if (panel.hidden || current) return;
    open.disabled=true;
    panel.replaceChildren(status);
    status.textContent="读取修订稿…";
    try {
      const result=await getTransport().request<Saved>("GET",url);
      if (result.original!==original) throw Error("原文已更新，请重新打开。");
      current=result.revision;
      area.value=current.markdown;
      note.value=current.note;
      decision.value=current.status;
      status.textContent=current.version?"已恢复版本 "+current.version:"从已发布原文开始修订。";
      void getTransport().request<string[]>("GET","/api/books/reader-models").then(models=>{
        for(const name of models)reviewer.add(new Option(name,name));
        if(!models.length)status.textContent="未配置复审模型，可先保存草稿。";
      }).catch(()=>{status.textContent="模型列表不可用，仍可保存修订。";});
      panel.append(element("p","只改 latte:block 和 latte:end 之间的正文，保留标记和段首标签。先保存，再选择模型核对正文与源码。确认发布后才能用于整书。"),
        source,area,rendered,note,decision,save,preview,download,element("hr"),reviewer,review,publish,verdict,status);
    } catch(e) {status.textContent="读取失败。"+String(e);}
    finally { open.disabled=false; }
  };
  view.addEventListener("beforeclose",e=>{
    if(busy){e.preventDefault();return;}
    if (current && (area.value!==current.markdown || note.value!==current.note || decision.value!==current.status)
      && !confirm("有未保存的修订，确定放弃并关闭？")) e.preventDefault();
  });
}
