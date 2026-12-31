import { getTransport } from "./transport";

type TextEdit = {condition?:string|null; explanation:string};
export type SectionReview = {
  snapshot:string; workflow:string; session?:string|null; submitted:boolean;
  item:{reason:string; source:string; passages:TextEdit & {example_input?:string; example_reason?:string; example_result?:string};
    checks:{question:string; evidence:TextEdit & {step:number;line:number;quote:string}}[]};
  edit?:TextEdit|null; history:{edit:TextEdit;reason:string}[];
};

export function sectionEditor(reference:string, initial:SectionReview, saved:(next:SectionReview)=>void) {
  let record=initial;
  const panel=document.createElement("div");
  const add=(parent:HTMLElement,tag:string,text:string)=>{
    const node=document.createElement(tag);node.textContent=text;parent.append(node);return node;
  };
  const {item}=record;
  const original=item.passages;
  const single=typeof original.condition==="string";
  add(panel,"strong",single?"退回分段":"退回合稿");
  add(panel,"p",item.reason);
  for(const {question,evidence} of item.checks){
    add(panel,"p","第 "+evidence.step+" 步 · "+question);
    add(panel,"code",item.source+":"+evidence.line+"  "+evidence.quote);
    if(!single)add(panel,"p",evidence.condition+" "+evidence.explanation);
  }
  if(!single)add(panel,"p",[original.example_input,original.example_reason,original.example_result].filter(Boolean).join(" "));
  const history=document.createElement("details");
  add(history,"summary","查看退回原文与修改历史");
  add(history,"p",[original.condition,original.explanation].filter(Boolean).join(" "));
  const edits=document.createElement("div");
  history.append(edits);
  function renderHistory(){
    edits.replaceChildren();
    for(const h of record.history){
      add(edits,"small",h.reason);
      add(edits,"p",[h.edit.condition,h.edit.explanation].filter(Boolean).join(" "));
    }
  }
  renderHistory();
  panel.append(history);
  function field(name:string,value:string,rows:number){
    const label=add(panel,"label",name);
    const box=document.createElement("textarea");
    box.value=value;box.rows=rows;box.maxLength=single?320:4000;
    box.readOnly=record.submitted;
    label.append(box);return box;
  }
  const condition=single?field("执行前提",record.edit?.condition??original.condition!,2):null;
  const explanation=field("修订讲解",record.edit?.explanation??original.explanation,single?4:8);
  const status=add(panel,"p",record.submitted?"已提交复审，刷新查看最新进度。":record.edit?"已保存，等待续跑。":"仅修改当前文字。续跑会重新审核，通过后将继续写作及发布流程。");
  status.setAttribute("role","status");
  if(record.submitted)return panel;
  const save=add(panel,"button","保存修订") as HTMLButtonElement;
  const resume=add(panel,"button","保存并续跑") as HTMLButtonElement;
  if(!record.session||record.session.startsWith("cli-"))resume.remove();
  save.type=resume.type="button";
  add(panel,"p","也可保存后在原项目 Chat 输入");
  add(panel,"code","/wf-resume "+record.workflow);
  let busy=false;
  async function submit(run:boolean){
    if(busy)return;
    busy=true;
    save.disabled=resume.disabled=explanation.disabled=true;
    if(condition)condition.disabled=true;
    let persisted=false;
    try{
      const changed=record.edit?.explanation!==explanation.value || (record.edit?.condition??null)!==(condition?.value??null);
      if(changed){
        const path=reference.split("/").map(encodeURIComponent);
        status.textContent="正在保存…";
        record=await getTransport().request<SectionReview>("POST","/api/books/"+path[0]+"/manuscript/"+path[1]+"/"+path[2]+"/review",
          {action:"save_section_edit",snapshot:record.snapshot,condition:condition?.value??null,explanation:explanation.value});
        renderHistory();
        saved(record);
      }
      persisted=true;
      status.textContent="已保存，等待续跑。";
      if(run&&record.session){
        await getTransport().request("POST","/api/workflows/resume",{session_id:record.session,wf_id:record.workflow});
        status.textContent="已发起续跑，请在原会话查看审核结果。";
        return;
      }
    }catch(e){status.textContent=(persisted?"修订已保存，续跑失败。":"未保存。")+String(e)}
    busy=false;
    save.disabled=resume.disabled=explanation.disabled=false;
    if(condition)condition.disabled=false;
  }
  save.onclick=()=>void submit(false);
  resume.onclick=()=>void submit(true);
  return panel;
}
