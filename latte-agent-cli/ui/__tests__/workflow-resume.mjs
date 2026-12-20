// Run with node after building latte-agent-cli. Both hosts use the real
// workflow engine. Only the model is local, so we can fail exactly speaker B.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { setTimeout as sleep } from "node:timers/promises";
import { chromium } from "playwright";

const bin = process.env.LATTE_BIN || fileURLToPath(new URL("../../../target/debug/latte-agent", import.meta.url));
const dist = fileURLToPath(new URL("../dist", import.meta.url));
const root = mkdtempSync(join(tmpdir(), "latte-resume-"));
const calls = [];
const model = createServer(async (req, res) => {
  let body = "";
  req.setEncoding("utf8");
  for await (const chunk of req) body += chunk;
  calls.push(JSON.parse(body).messages);
  const text = ["ACCEPT verified first opinion", "invalid second opinion", "ACCEPT verified second opinion"][calls.length - 1] || "unexpected";
  res.writeHead(200, { "Content-Type": "text/event-stream" });
  for (const [delta, finish_reason] of [[{role:"assistant", content:text}, null], [{}, "stop"]]) {
    const choices = [{index:0, delta, finish_reason}];
    res.write("data: " + JSON.stringify({id:"chatcmpl-demo", object:"chat.completion.chunk", created:0, model:"fixture", choices}) + "\n\n");
  }
  res.end("data: [DONE]\n\n");
});

async function run(host) {
  calls.length = 0;
  const cwd = join(root, host);
  const home = join(root, host + "-home");
  const runs = join(cwd, ".latte/workflow-runs");
  mkdirSync(join(home, "workflows.d"), { recursive: true });
  mkdirSync(cwd);
  writeFileSync(join(home, "workflows.d/atomic_demo.toml"), `name="atomic_demo"
command="/atomic_demo"
[[steps]]
id="discussion"
speakers=["alpha","beta"]
max_retries=0
max_tool_calls=0
task="Compare {{topic}}"
output_key="opinions"
[steps.output_contract]
require=["ACCEPT"]
`);
  writeFileSync(join(cwd, "models.toml"), `[[models.models]]
name="fixture"
provider="fixture"
api="openai"
base_url="http://127.0.0.1:${model.address().port}"
api_key="fixture"
context_window=64000
max_tokens=4096
[models.tiers]
premium="fixture"
standard="fixture"
budget="fixture"
`);
  writeFileSync(join(cwd, "agents.toml"), ["manager", "alpha", "beta"].map(id=>`
[roles.${id}]
id="${id}"
name="${id}"
category="planning"
model_tier="standard"
model_chain=["fixture"]
tools=["read"]
`).join("") + "[advisor]\nenabled=false\n");
  const start = args => {
    const child = spawn(bin, [...args,"--agents-config",join(cwd,"agents.toml"),"--models-config",join(cwd,"models.toml")],
      {cwd, env:{...process.env,LATTE_HOME:home},timeout:60000});
    child.log = "";
    for (const stream of [child.stdout,child.stderr]) stream.on("data", data=>{child.log+=data});
    return child;
  };
  const checkpoints = () => readdirSync(runs).filter(f=>f.endsWith(".jsonl")).sort()
    .map(f=>readFileSync(join(runs,f),"utf8").trim().split("\n").map(line=>JSON.parse(line)));
  if (host === "chat") {
    const chat = async cmd => {
      const cli = start(["chat","--no-session-index"]);
      cli.stdin.end(cmd+"\n/quit\n");
      await once(cli,"close");
      if (!calls.length) throw Error(cli.log.slice(-1000));
      return cli.log;
    };
    await chat("/wf atomic_demo sample");
    const id = checkpoints()[0][0].wf_id;
    const log = await chat("/wf-resume "+id);
    assert.ok(log.includes("已恢复步骤 discussion"),log.slice(-900));
  } else {
    const ui = start(["ui","--port","0","--static-dir",dist]);
    let browser;
    try {
      for(let n=0;n<100 && !ui.log.includes("listening on");n++) await sleep(100);
      const url = ui.log.match(/listening on (http:\/\/localhost:\d+)/)?.[1];
      assert.ok(url,ui.log.slice(-1000));
      browser = await chromium.launch();
      const page = await browser.newPage();
      page.on("dialog", dialog=>dialog.accept());
      await page.goto(url);
      await page.getByText(/ready .+ session=/).first().waitFor({timeout:10000});
      await page.locator("#chat-input").fill("/atomic_demo sample");
      await page.locator("#chat-send").click();
      await page.locator(".wf-resume-btn").last().click({timeout:15000});
      await page.getByText("工作流「atomic_demo」完成",{exact:false}).last().waitFor({timeout:15000});
    } finally {
      if (browser) await browser.close();
      ui.kill();
    }
  }
  const [failed, resumed] = checkpoints();
  assert.equal(failed.at(-1).type,"failure");
  assert.equal(failed.filter(x=>x.type==="speaker_batch").length,1);
  assert.equal(calls.length,3);
  assert.ok(JSON.stringify(calls[2]).includes("verified first opinion"));
  const steps = resumed.filter(x=>x.type==="step");
  assert.equal(steps.length,1);
  assert.match(steps[0].output,/first opinion.*second opinion/s);
  assert.ok(!steps[0].output.includes("invalid"));
  return resumed.filter(x=>["speaker_batch","step"].includes(x.type)).map(({wf_id,finished_at,...unit})=>unit);
}

try {
  model.listen(0,"127.0.0.1");
  await once(model,"listening");
  assert.deepEqual(await run("chat"), await run("web"));
  console.log("Chat and Web resumed from the same validated prefix and produced identical outputs.");
} finally {
  model.close();
  rmSync(root,{recursive:true,force:true});
}
