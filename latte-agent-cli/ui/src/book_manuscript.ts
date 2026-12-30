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
  for (const [k,v] of Object.entries({draft:"修订中",revise:"要求修改",accepted:"人工确认"})) decision.add(new Option(v,k));
  const preview=action("预览修订稿"), save=action("保存修订稿"), download=action("下载 Markdown");
  const rendered=element("div");
  rendered.hidden=true;
  rendered.className="markdown-body";
  const source=element("details");
  const pre=element("pre",original);
  pre.style.whiteSpace="pre-wrap";
  source.append(element("summary","对照原文"),pre);
  let current:Revision|undefined;
  const pending=()=>{ status.textContent="有未保存的修改，关闭前请保存或下载。"; };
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
    save.disabled=area.disabled=note.disabled=decision.disabled=true;
    try {
      const result=await getTransport().request<Saved>("POST",url,edit);
      current=result.revision;
      status.textContent="修订稿已保存 · 版本 "+current.version+"，已发布原文保持不变。";
    } catch(e) { status.textContent="保存失败，编辑内容已保留。"+String(e); }
    finally { save.disabled=area.disabled=note.disabled=decision.disabled=false; }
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
      panel.append(element("p","保存到本项目的独立修订稿。人工确认不会替换原文，也不会进入整书导出。"),
        source,area,rendered,note,decision,save,preview,download);
    } catch(e) {status.textContent="读取失败。"+String(e);}
    finally { open.disabled=false; }
  };
  view.addEventListener("beforeclose",e=>{
    if (current && (area.value!==current.markdown || note.value!==current.note || decision.value!==current.status)
      && !confirm("有未保存的修订，确定放弃并关闭？")) e.preventDefault();
  });
}
