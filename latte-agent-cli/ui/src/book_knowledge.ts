export type KnowledgePoint={
  kind:"changed"|"equivalent"|"unsure";
  claim:{field:string;before:string;after:string;test?:string};
  reason:string;
  links:Record<string,{relation:"uses"|"independent"|"unsure";quote:string;reason:string}>;
};
export type Comparison={retry_reason?:string;diagnostic?:string;points:Record<string,KnowledgePoint>;exempt:string[]};

const kinds={changed:"结论变化",equivalent:"仅改措辞",unsure:"语义待确认"};
const relations={uses:"使用该知识点",independent:"未使用该知识点",unsure:"依赖待确认"};

export function pointDetails(name:string,p:KnowledgePoint, title:(key:string)=>string=k=>k) {
  const box=document.createElement("details");
  function line(text:string,tag="p"){
    const node=document.createElement(tag);
    node.textContent=text;
    box.append(node);
  }
  line(kinds[p.kind]+" · "+name,"summary");
  if(p.claim.test)line(p.claim.test);
  line("原句 · "+p.claim.before);
  line("修订 · "+p.claim.after);
  line(p.reason);
  for(const [key,link] of Object.entries(p.links)){
    line(title(key)+" · "+relations[link.relation],"strong");
    if(link.quote)line("「"+link.quote+"」");
    line(link.reason);
  }
  return box;
}
