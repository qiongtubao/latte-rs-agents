// @vitest-environment jsdom
import {it,expect,vi} from "vitest";
import {bookMemorySettings} from "./book_memory";
import {getTransport} from "./transport";

it("项目开关和各阶段可独立保存，写作关闭覆盖项目开启",async()=>{
  const policy={default:true,workflows:{code2book_write_article:false}};
  const request=vi.spyOn(getTransport(),"request")
    .mockResolvedValueOnce({environment:false,configured:false,policy:{default:null,workflows:{}}})
    .mockResolvedValueOnce({environment:false,configured:false,policy});
  try {
    const box=bookMemorySettings();
    await vi.waitFor(()=>expect(box.textContent).toContain("未配置记忆引擎"));
    const selects=box.querySelectorAll("select");
    selects[0].value="on";selects[2].value="off";
    box.querySelector("button")!.click();
    await vi.waitFor(()=>expect(box.textContent).toContain("已保存"));
    expect(request).toHaveBeenLastCalledWith("POST","/api/books/memory-policy",policy);
    expect(box.querySelectorAll("select")[2].value).toBe("off");
  }finally{request.mockRestore();}
});
