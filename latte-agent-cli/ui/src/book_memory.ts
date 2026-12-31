import { getTransport } from "./transport";

type Policy = {default:boolean|null;workflows:Record<string,boolean>};
type Settings = {environment:boolean;configured:boolean;policy:Policy};
const endpoint="/api/books/memory-policy";
const operations:Record<string,string>={
  book_outline:"大纲发布后同步计划",
  code2book_write_article:"文章写作前召回、发布后同步",
  manual_publish:"人工发布后同步",
  semantic_bridge:"衔接试读时检索",
};

export function bookMemorySettings(workflow?:boolean|null) {
  const box=document.createElement("fieldset");
  box.style.cssText="min-width:0;display:grid;gap:8px;padding:12px;border:1px solid var(--border);border-radius:8px";
  const title=document.createElement("legend");
  title.textContent="Code2book · 书稿记忆";
  const status=document.createElement("div");
  status.setAttribute("role","status");
  status.textContent="正在读取项目设置…";
  box.append(title,status);
  function render(data:Settings){
    box.replaceChildren(title);
    const selects=new Map<string,HTMLSelectElement>();
    function add(name:string,label:string,value:boolean|null|undefined,inherit:string){
      const row=document.createElement("label");
      row.style.cssText="display:flex;justify-content:space-between;align-items:center;gap:8px;flex-wrap:wrap";
      const field=document.createElement("select");
      field.setAttribute("aria-label",label);
      field.add(new Option(inherit,""));
      field.add(new Option("使用记忆","on"));
      field.add(new Option("关闭","off"));
      field.value=value==null?"":value?"on":"off";
      selects.set(name,field);
      row.append(label,field);
      box.append(row);
    }
    add("default","项目默认",data.policy.default,"跟随环境变量（"+(data.environment?"开":"关")+"）");
    for(const [name,label] of Object.entries(operations))
      add(name,label,data.policy.workflows[name],"跟随项目");
    const save=document.createElement("button");
    save.type="button"; save.textContent="保存记忆设置";
    const hint=document.createElement("small");
    hint.textContent="项目默认对应 LATTE_BOOK_MEMORY_AUTO。各流程可单独覆盖。开启后可能向配置的后端发送大纲、查询和小结。关闭后仍保留本地审核记录。";
    if(workflow!=null)hint.append(" 当前工作流 TOML 的 use_memory = "+workflow+"。false 时强制关闭。");
    status.textContent=data.configured?"已检测到记忆配置":"未配置记忆引擎，工作流仍可运行。";
    box.append(hint,save,status);
    save.onclick=async()=>{
      const next:Policy={default:null,workflows:{}};
      for(const [key,field] of selects){
        if(!field.value) continue;
        if(key==="default") next.default=field.value==="on";
        else next.workflows[key]=field.value==="on";
      }
      box.disabled=true;
      try{
        render(await getTransport().request<Settings>("POST",endpoint,next));
        status.textContent="已保存。"+status.textContent;
      }catch(e){status.textContent="保存失败。"+String(e);}
      finally{box.disabled=false;}
    };
  }
  void getTransport().request<Settings>("GET",endpoint).then(render).catch(e=>{status.textContent="读取失败。"+String(e);});
  return box;
}
