import { getTransport } from "./transport";

type Attempt = {retell:string; response:string; stuck:string};
type Entry = {
  at:number; same:boolean; same_answer:boolean; novice:string; teacher:string;
  learner:Attempt; repair:boolean;
  retest?:{field:string;trials:{status:string;stuck:string}[]}|null;
  checks:{id:string; term?:string; label:string; reason:string; dispute?:string; next?:string}[];
};

export function examHistory(reference:string, snapshot:string, current:Attempt, labels:Record<string,string>) {
  const panel=document.createElement("details");
  function add(parent:HTMLElement, tag:string, text:string) {
    const node=document.createElement(tag);
    node.textContent=text;
    parent.append(node);
    return node;
  }
  add(panel,"summary","对比历史验收");
  const content=add(panel,"div","");
  let loaded=false;
  panel.ontoggle=async()=>{
    if(!panel.open || loaded)return;
    loaded=true;
    content.textContent="正在读取…";
    try {
      const [id,ch,key]=reference.split("/").map(encodeURIComponent);
      const rows=await getTransport().request<Entry[]>("POST",`/api/books/${id}/manuscript/${ch}/${key}/review`,
        {action:"comprehension_history",snapshot});
      content.textContent=rows.length?"按归档时间展示最近十份不同的报告。":"暂无历史报告。";
      for(const [i,row] of rows.entries()){
        const detail=document.createElement("details");
        detail.open=i===0;
        add(detail,"summary",new Date(row.at*1000).toLocaleString()+" · "+row.novice+" → "+row.teacher);
        add(detail,"strong",!row.same?"材料或验收要求已变化，不能按编号比较得分。":
          row.same_answer?"相同材料、相同作答，可核对教师判断。":"相同材料、不同作答，需区分读者表现和教师判断。");
        if(row.repair)add(detail,"p","该报告含局部修订方案。");
        row.retest?.trials.forEach((trial,index)=>{
          add(detail,"p",(index?"新题":"原题")+"复测 · "+labels[trial.status]+
            (trial.stuck?" · 读者卡点 · "+trial.stuck:""));
        });
        for(const [k,name] of [["retell","复述"],["response","作答"],["stuck","卡点"]] as const){
          if(!row.learner[k]&&!current[k])continue;
          add(detail,"p","旧"+name+" · "+(row.learner[k]||"无"));
          add(detail,"p","本次"+name+" · "+(current[k]||"无"));
        }
        for(const c of row.checks){
          const title=c.id==="retell"?"复述":c.id==="exercise"?"练习":c.term||"旧术语 "+c.id+"（未记录词名）";
          const change=row.same&&c.next?" → "+labels[c.next]:"";
          add(detail,"p",title+" · "+labels[c.label]+change+" · "+c.reason);
          if(c.dispute)add(detail,"p","当时的争议 · "+c.dispute);
        }
        content.append(detail);
      }
    }catch(e){
      loaded=false;
      content.textContent="历史读取失败，重新展开可重试。"+String(e);
    }
  };
  return panel;
}
