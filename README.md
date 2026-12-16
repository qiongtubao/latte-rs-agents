# latte-agent

多角色 AI Agent 运行时，支持单角色 REPL 聊天（`chat`）、多角色讨论（`discuss`）、
Web UI 界面（`ui`）、以及 AI 自调试（self-loop），兼容多种后端模型
（Anthropic、OpenAI、DeepSeek、Ollama、Google Gemini 等）。

---

## 快速开始

```bash
# 编译
cargo build --release

# 单角色聊天
latte-agent chat -r manager -t standard

# 多角色讨论
latte-agent discuss --topic "设计 REST API" \
    --roles pm,architect,programmer,reviewer

# 运行工作流
latte-agent workflow --discussion-config config/workflows \
    --workflow tdd_development --topic "按 docs/design.md 实现并验证"
```

`workflow` 会根据定义选择讨论引擎或核心执行引擎。带关卡、依赖或扇出的定义由核心引擎执行。

功能入口和执行流程见[功能清单](docs/agent-feature-inventory.md)，修复状态与优先级见[问题清单](docs/agent-flow-audit.md)。

---

## Web UI

```bash
# 生产模式（先构建前端）
cd latte-agent-cli/ui && pnpm build && cd ../..
latte-agent ui

# 开发模式（hot-reload）
latte-agent ui --dev
```

默认地址：`http://localhost:4567`。

### UI 面板

| 面板 | 功能 |
|---|---|
| Chat | 对话界面，支持角色切换、多角色委派、子会话查看 |
| Trace | 调试事件查看器，浏览 `$LATTE_HOME/traces/` 下的 JSONL 日志 |
| Self-Loop | AI 自调试循环：输入任务描述，AI 自动截图、修改、验证 |
| Role Graph | 角色 × 工具代码关系图 |
| Tasks | 任务看板：状态机、任务树、依赖、隔离工作树（见下节） |

### UI 测试

```bash
# 先启动服务
cd ~/Documents/latte/latte-code-editor
LATTE_AGENT_DELEGATE_TIMEOUT_SECS=600 ../latte-rs-agents/target/debug/latte-agent ui

# 另一个终端运行测试
cd latte-rs-agents/latte-agent-cli/ui
pnpm exec playwright test                     # 全部 13 个 e2e 测试
pnpm exec playwright test --grep "TDD"        # 仅 TDD 测试
UI_BASE_URL=http://localhost:5173 pnpm exec playwright test  # vite 开发模式
```

## 配置

三层配置：**CLI 参数** > **项目配置**（`config/agents.toml` + `config/models.toml`） > **全局配置**（`~/.latte/models.yaml`）。

### 模型配置

```toml
# config/models.toml
[models.tiers]
premium  = "claude-opus-4-20250514"
standard = "claude-sonnet-4-20250514"
budget   = "deepseek-chat"

[models.role_tiers.manager]
premium  = "claude-opus-4-20250514"
standard = "deepseek-v4-flash"
budget   = "deepseek-chat"
```

> **启动期自检**：加载配置时会把每个角色按「与分派同一套规则」解析一遍，解析不出来的
> 角色直接打到 stderr（`[config] N 个角色的模型配置在本机解析不出来…`，逐条点名是
> 「模型 id 不存在」还是「缺哪个环境变量」）。只提示、不中止。这类错误此前只在**真的
> 派到那个角色**时才暴露——实测 ui-1339475 的 `quick` 指向已停用的 `deepseek-chat`，
> manager 连撞两次失败才发现，拆分路径被迫改道。
>
> 一个常见坑：角色的 `model_tier = "budget"` 依赖 `[models.tiers].budget`，而本机
> `~/.latte/models.d/` 未必有那个模型。要么改 tier 映射，要么给角色直接写
> `model_chain = [...]`（显式 chain 优先于 tier，且不依赖任何映射）。

#### Google Gemini（OpenAI-compatible）

`latte-ai` 当前没有独立的 Google wire protocol。Gemini 必须通过 Google 官方
OpenAI-compatible endpoint 配置；`api` 表示 wire protocol，因此应写
`api = "openai"`，**不要**写 `api = "google"`：

```toml
# config/models.toml
[[models.models]]
# name 同时是 tier 引用和请求中的 model 字段；按 Google 当前可用模型调整。
name = "gemini-2.5-pro"
api = "openai"
provider = "google"
base_url = "https://generativelanguage.googleapis.com/v1beta/openai"
api_key = "${GEMINI_API_KEY}"
context_window = 1048576  # 按所选模型的实际限制调整
max_tokens = 65536        # 按所选模型的实际限制调整
```

运行时会在该 `base_url` 后请求 `/chat/completions`，最终路径为
`/v1beta/openai/chat/completions`。如需通过 tier 使用它，请把现有
`[models.tiers]` 或 `[models.role_tiers.<role>]` 的值改为同一个 `name`；不要在
同一 TOML 文件里重复声明 `[models.tiers]` 表。

### 角色配置

```toml
# config/agents/manager.toml
[roles.manager]
id = "manager"
name = "Engineering Manager"
category = "planning"
model_tier = "premium"
prompt_file = "prompts/manager.md"
temperature = 0.2
tools = ["delegate"]
icon = "👔"
model_chain = ["deepseek-v4-flash"]
skills = []  # 可添加 screenshot_skill 等
```

`manager` 角色通过 `delegate` 工具派发任务给专业角色——
programmer、architect、reviewer、tester、security、devops、designer、tech_writer、pm。

### 工作流结果提交与纠错

串行、依赖图并行、扇出和嵌套工作流中的模型步骤共用结果通道。每名发言者独立提交，原有的多人汇总格式保持不变。机械步骤直接使用程序结果，人工确认、真实工具调用和写入检查仍由各自的门禁负责。

允许工具调用时，模型可单独调用 `structured_output` 提交结果。普通文本步骤提交 `{"output":"完整正文"}`，也可以直接回复正文。设置 `max_tool_calls = 0` 的步骤只通过正文返回结果。任务清单、审阅问题和任务补丁分别使用 `tasks`、`issues`、`ops` 数组，可用 `before` 和 `after` 保留正式 JSON 代码块前后的说明和裁决标记。原有的正文格式仍可用。

声明了 `output_contract.schema` 时，直接提交符合 Schema 的 JSON 对象，工具参数和正文使用相同的本地校验。仅当整个模型链使用 OpenAI 官方接口且参数符合受支持的简单封闭对象结构时，工具调用还会启用 `strict`。示例配置如下。

```toml
[[steps]]
id = "classify"
role = "reviewer"
task = "给出结论和依据"
output_key = "decision"
max_retries = 2

[steps.output_contract.schema]
type = "object"
required = ["status", "reasons"]
additionalProperties = false

[steps.output_contract.schema.properties.status]
type = "string"
enum = ["pass", "revise"]

[steps.output_contract.schema.properties.reasons]
type = "array"
items = { type = "string" }
minItems = 1
maxItems = 3
```

校验失败且仍有重试额度时，模型会在本轮对话中看到上一份提交和错误信息。一次最多列出 32 项 Schema 错误，反馈正文限制在 4000 字符内。模型可以重新提交，也可以按反馈中的候选版本用正文替换已有字段，例如 `{"$workflow_update":{"revision":1,"replace":{"/reasons/0":"修订后的依据"}}}`。程序在副本上修改，再校验整个结果。任务清单、裁决的 JSON 代码块和大纲局部补丁也支持按字段纠错。未通过校验且能解析的结构化候选会随步骤检查点保存，序列化后超过 64 KiB 的候选仅在内存中保留。续跑只读取工作流、步骤、角色、扇出项、步骤配置和提示词均匹配的记录，重新校验后仍需模型提交。提示中最多展示 8000 字符的候选内容。

纠错沿用步骤的 `max_retries`，未配置时默认为 0。同轮纠错继续消耗原有请求、时间和 token 预算。最终入库前仍检查实际操作和业务条件。模型提交的文本不能代替用户批准或工具执行回执。

续跑时，引擎先把已完成步骤、返工记录、子流程绑定、用户答案和扇出进度写入同目录的临时文件，完整落盘后才发布新的 JSONL 断点。复制中断时仍可用原断点重试。若新运行 ID 已存在，引擎会停止续跑并保留已有文件。

工作流只展开模板中原有的占位符。例如元素 ID 是字面量 `{{topic}}` 时，`{{item_id}}.md` 会解析为 `{{topic}}.md`。提示词、扇出文件、任务装配和返工路径都遵循这一规则。

串行和 DAG 步骤的读写路径权限使用与提示词相同的变量。请把通配符 `*` 和禁读前缀 `!` 直接写在配置里。如果权限模板引用了缺失或空白的变量，或变量值含通配符、上级目录段、换行符或以 `!` 开头，引擎会拒绝派发该任务。

DAG 同一批步骤共享启动前的输入。即使某个步骤已先完成，它的结果和子流程导出值也要等整批结束后才对下游可见。断点续跑和返工遵循同一规则。

DAG 同一批审阅退回同一步骤时，系统按工作流文件中的步骤顺序合并意见。返工重跑目标、驳回它的审阅步骤以及依赖它们的下游步骤。独立分支沿用本轮结果，请用 `depends_on` 声明数据依赖。

带返工的单轮 DAG 可以在禁用工具或只用内置查询工具时续跑。支持 `read`、`find`、`grep`、`search`、`list`、`code_graph` 和别名 `code-graph`。这条恢复路径不涵盖暂存、嵌套流程或机械操作。新断点保存审阅意见和返工次数。若修订稿已经保存，续跑会直接复审。

同一批并行步骤启动前，引擎会先检查所有启用的扇出清单。清单数组不能为空，每个元素都需使用唯一且非空的 ID。清单无效时，整批任务暂不启动。若尚未保存输入指纹且满足续跑条件，修正清单后可从断点续跑。条件未命中的步骤无需提供清单。

装配任务时，`collect_plan_tasks` 会先检查清单 ID，再读取章节文件。用于章节文件的 ID 不能包含路径分隔符，也不能是 `.` 或 `..`。装配会一次列出缺失、损坏或校验失败的文件，按清单 ID 定向返工。子任务描述引用错误归到所属章节。若错误来自骨架覆盖的字段或全书结构，引擎会保留章节文件并跳回 `global_rework`，未配置该步骤或重试次数耗尽时停止。

装配返工会在派发前保存目标、反馈和本批已用次数。中途续跑时，尚未完成的返工会继续，已经完成的返工直接进入后续步骤。续跑会保留本批已用次数。装配已明确报错终止后，手动续跑仍可发起新一批返工。旧断点缺少这些记录时沿用原有恢复逻辑。

审阅门和装配步骤只有在确定定向返工并写入断点后，才会清理被驳回的章节文件。全量返工或重试次数耗尽时保留文件。如果清理中断，续跑会核对文件路径、修改时间和内容摘要，跳过已消失或已变更的文件。清理完成后写入回执，后续续跑不会重复清理。清理或保存回执失败时，流程会报错并停止派发。

串行工作流的审阅门会把本轮定向返工的章节编号和裁决一起保存，即使章节文件尚未生成。续跑后，若下一轮仍因同一章的阻断问题要求定向返工，审阅门会升级为全量返工。旧断点未记录编号时，从下一次定向返工开始追踪。

开启 `loop_carry_history` 后，串行工作流按审阅门分别保留当前连续驳回期间最近四轮的反馈。审阅通过后清空该门的历史。中断续跑时，即使另一个审阅门或装配步骤正在返工，其他尚未通过的审阅门也会恢复各自的反馈。

多级审阅中，若质量审查要求重写，重写后的规格审查已通过，续跑会直接回到质量审查。复用前会核对返工配置、步骤顺序和通过记录。旧稿的通过记录不能用于新稿，缺少有效裁决时会重新审查。

串行步骤、并行分支和扇出元素都在结果写入检查点后才确认完成。检查点丢失或结果写入失败时，工作流停止派发下游任务。已执行的外部操作不会自动回滚，重新运行前应先核对写入结果。

带会话 ID 的工作流在展示阻塞式问答前，先保存待办记录。保存失败时工作流会停止，不会弹出无法恢复的问题。无会话 ID 的工作流仍可在当前进程内提问。

工作流收到阻塞式问答的回答后，先保存到根工作流的检查点，再保存到当前子工作流。全部写入成功后才向模型返回回答。写入失败时工作流会停止，并尝试用已有的 Web 待办记录保留回答。若没有待办记录或备份也写入失败，恢复时可能需要重新回答。

Web 客户端回答提问、关闭弹框或导入计划时应传入原会话的 `session_id`。旧客户端省略该字段时，服务端会查找待办所属会话。同一编号匹配多个会话时返回 HTTP 409，保留待办，且不创建任务或消费导入标记。没有关联待办的手动导入仍可使用，但不会批准任何会话的计划。旧标签页发出的无会话编号通知不会自动关闭其他标签页的弹框，刷新后可同步状态。

导入旧计划时，两个会话若各自保留了同编号的待批准计划，可带上各自的 `session_id` 分别导入，每个会话只能成功一次。旧版导入标记不含会话归属，仍按计划编号全局判重。多个会话共用同一份自动查找的大纲草案时，服务端会拒绝导入，避免把草案关联到错误的任务。

工作流配置 `outline_draft_from` 后，会先保存非空大纲草案，再发布带有 `requires_outline` 标记的计划。导入时若缺少必需的草案，导入会停止。Web 会保留待批准计划，恢复草案后可重试。Web 自动查找草案时使用原会话的工作区，定稿仍发布到项目的 `docs/outlines/`。旧计划没有该标记，找不到草案时仍可只导入任务。

Web 仅在服务端确认当前会话已导入该计划时，才将 HTTP 409（响应正文为 `PLAN_ALREADY_IMPORTED`）视为完成。草案缺失、会话不匹配或导入记录归属不明时，弹窗会保留已编辑的内容，方便排查后重试。

如果看板提交成功后服务意外退出，Web 在恢复待办或重试导入时会核对计划编号和会话编号。两者都与导入记录匹配时，服务端会清理遗留的计划审批，即使原草案已删除也不会再次导入。其他会话的同编号计划和普通问答会保留。

Web 和 CLI 续跑时都按检查点核对待办。问题未答完或超时决定未提交时，切换会话也不能跳过。已提交但尚未恢复的回答或超时决定，需要在原会话中续跑。同一检查点的多条回答会一起转交给后继运行。转交成功后，即使再次中断，也只能从最新检查点恢复。原检查点会单独记录后继运行。新检查点续跑时会核对转交记录、会话和已保存的回答，记录缺失或不一致时停止续跑。已中止的超时检查点不能再次启动。

新产生的超时和审阅暂停会在检查点中保存处置策略及用户决定。续跑前会核对待办记录中的决定、并行条件、写入核实步骤和每个任务的重试预算。记录缺失或不一致时停止续跑。首次创建待办时不会覆盖已有记录，也无需等待其他待办释放锁。多个进程共用同一工作区时，更新已有待办使用文件锁。提交遇到其他进程正在写入时，Web 返回 409，可稍后重试。若提交决定后待办文件未更新，可再次提交相同决定。旧检查点没有这些记录时仍沿用原有校验。

超时或审阅暂停的待办首次写入中断时，检查点会保留原弹框。目录恢复可写后，原会话刷新待办或尝试续跑时会自动补发尚未回答的问题。补发标记丢失时，Web 重连会按运行编号从本会话的工作流事件和提问定位检查点。后续工作流完成不会遮住之前的待办。若相关事件均已丢失，可在原会话指定带弹框快照的检查点续跑以找回弹框。旧检查点若只保留了处置记录，Web 重连还可从原会话历史找回编号匹配的弹框。历史提问也已丢失时无法重建。补发不会自动批准续跑，也不会覆盖已存在的文件。

暂存发布成功时，工作流会一次性标记本次已处理的回答，避免重连后重复续跑。发布冲突时保留回答，解决冲突后可以继续发布。

串行工作流从明确失败的步骤续跑时，会在新断点中记录失败步骤及其后续待重做的步骤。每一步写入新的完成记录后，续跑就不再沿用该步的失败信息。即使中途再次中断，已重做的取证结果也可以复用，尚未重做的审阅仍会执行。

并行工作流按分支保存待处理的失败反馈。续跑再次中断时，各分支仍能收到自己的修正要求。分支完成后，其反馈随完成记录失效，不会传给其他分支或汇总步骤。如果同一批任务同时报错，调度器保留首个触发停止的错误，并收集其他已返回的执行错误。被取消的任务不会凭空增加失败记录。

上述 DAG 的扇出步骤未配置 `skip_fresh` 时，续跑会核对输入清单和顺序，只复用最近一次相关驳回之后完成的元素。比如 A 和 B 一起被退回，改完 A 后中断，续跑只补做 B。若合并结果再次被退回，两项都按新意见重做。续跑只会把最近一次相关驳回之后的失败信息交给对应元素重试，上游依赖需要重做时也会清除下游元素的旧结果和错误。

启用 `tolerate_failures` 后，部分元素失败时下游仍能看到失败原因，全部失败时流程停止。断点单独记录每项的成败。续跑时，模型只收到与当前步骤和元素编号匹配的失败反馈。即使关闭容错，触发流程停止的元素也会记录自己的执行错误。旧断点如果只有整步报错，续跑不会把这条报错发给所有元素。符合上述只读条件的单轮 DAG（含无返工步骤的 DAG）续跑时会补做失败项，重新汇总并更新依赖该结果的步骤。涉及写入的流程仍需通过原有的写入回执检查。

配置 `skip_fresh` 的扇出步骤在续跑时会重新检查磁盘产物，即使断点已保存整步汇总。产物的修改时间不能早于输入清单。只有可读、非空且没有未解决失败记录的文件才会直接计入汇总，`.json` 文件还需能正常解析。若汇总内容变化，引擎会重跑依赖它的步骤。缺失或过期的产物需要补做，无法确认续跑权限时流程会停止。

普通并行流程续跑时，已完成的扇出步骤也会核对断点中保存的输入指纹。若清单内容或顺序变化，流程会停止，避免下游使用旧结果。

引擎合并角色配置和系统自带工具，再按步骤的 `tools` 取交集。留空会继承角色工具，`max_tool_calls = 0` 会禁用工具。续跑前，系统核对每个步骤中每位角色的实际工具权限，包括已完成的独立分支。若主题、步骤配置、返工路线或实际权限变化，或使用工具的步骤缺少权限记录，系统会停止复用旧结果。

串行与 DAG 工作流会在父流程断点里记录每个执行中步骤的子流程 ID。使用 `/wf-resume` 恢复父流程时，即使临时关联文件已被此前的续跑消耗，仍可按 ID 继续对应的子流程。父步骤完成后，该子流程不再作为待续跑任务。新任务和审阅返工从头执行子流程。旧断点仍可使用原有临时关联文件恢复。

普通串行工作流在同一条 JSONL 记录中保存审阅结果、返工目标和已用次数。若记录写入失败，调度器会停止派发。若崩溃导致末行被截断，续跑会忽略这条不完整的记录，从上一个完整状态重新裁决。

若改稿前中断，`/wf-resume` 会把审阅意见交给原目标步骤。若改稿已保存，续跑会复用修订稿并重做尚未完成的检查。续跑前会核对原主题和步骤配置。可以调整软硬超时，修改任务模板、增删步骤或变更返工路线后需恢复原配置或重新启动。旧断点只有返工目标时会核对路线和前置步骤记录，缺少返工目标时仍会重跑裁决步骤。

`learn_loop` 只读取测验和补充请求末行的裁决标记。学员在正文里引用 `QUIZ_PASS` 或 `ALL_DONE` 不会触发放行。答错或要求补充时，返工次数与原反馈一起保存。新版文档需要重新确认阅读，同一版等待确认时中断，续跑保留原轮次。

`book_outline` 的机械检查和模型审阅也会把裁决与计数写进同一条记录。补证单独计数，不消耗改稿额度。补证额度耗尽后，系统会保存待核实的请求，等用户选择继续审阅再分配下一批额度。机械检查驳回后若尚未改稿，续跑会将检查意见发给写作步骤。修订稿保存后，系统按大纲版本和逐篇审阅记录决定复审范围。

父流程还会记录任务输入的 SHA-256 摘要，覆盖父步骤实际传入的任务和子流程收到的完整主题。续跑会保留原有的审阅反馈。若传入任务或子流程主题发生变化，引擎会在调用子流程模型前停止复用。没有摘要的旧断点要求两者文本完全一致。

嵌套步骤完成时，引擎将主结果和 `export` 指定的中间结果写入同一条父流程断点记录。串行和 DAG 流程续跑时都会恢复这些变量。例如 `design_and_plan` 的评审步骤仍能读取 `explore` 导出的源码调查原文。已保存的导出映射与当前配置不一致时，引擎会在派发评审前报错。

即使没有声明 `export`，新断点也会记录嵌套步骤的配置和结果摘要。续跑会根据上游记录重新生成任务文本，核对主结果和导出值。若改换父任务主题，或任务文本、主结果、导出值与记录不一致，引擎会在派发前停止复用。旧断点只能核对当时保存的信息。

工作流任务模板只展开一次。若调查原文中出现 `{{topic}}`，它会作为原文保留，避免二次替换改变源码证据。

旧版父断点若只记录了子流程 ID 和主结果，续跑会校验子流程的任务输入、原会话、产物范围及主结果，再按当前 `export` 映射从子断点取回原文。恢复出的值写入新断点，原文件保持不变。缺少明确的子流程 ID、子断点或必要的导出项时，系统会停止恢复并说明原因。

旧版父断点若缺少关联文件，系统会尝试用父流程失败记录末尾的子流程 ID 查找断点，并核对原会话、任务主题、产物范围、时间和失败详情。无法核实指定的子断点时会报错。缺少原会话或失败记录的旧版内置工作流无法通过此方式找回子流程。自定义工作流意外中断且没有失败记录时，只有一个未完成的断点符合原会话和任务条件才会自动选用。

串行与 DAG 工作流按步骤分别保存连续拒绝次数、累计拒绝次数和上一次收敛指标。通过检查后，下一次拒绝从第 1 次开始计算。跨轮累计达到 10 次拒绝时停止自动返工。续跑继承这些记录，旧检查点缺少累计次数时按已记录的次数恢复。Code2book 请求补证单独计数，不消耗审阅拒绝额度。局部修订后，只有当前版本仍需返工的文章集合是上批待修集合的非空真子集时，才从第 1 次重新计算该范围的连续拒绝次数。累计次数保留，调换文章、重复拒绝和全书重审都不会重置计数。

Code2book 大纲修订只需提交文章 `key` 和要改的字段。`coverage` 按对象字段合并，数组整体替换。追加引文用 `add_sources`，替换整组引文用 `supporting_sources`，两者不能同时提交。审阅后的补丁在写入前会重新检查调用链和实验用例，避免修订引入新的缺口。

所有模型步骤共用超时策略，由 `LATTE_AGENT_STEP_WARN_SECS`（900 秒）和 `LATTE_AGENT_DELEGATE_TIMEOUT_SECS`（10800 秒）控制提醒与总时限。步骤可配置 `soft_timeout_secs`、`hard_timeout_secs`。模型首响应和相邻有效输出间隔另行计时。可安全续跑的步骤按模型等待窗口计算时限，手动重试时可扩额。

同一批并行任务返回多个超时时，工作流会在一次确认中列出各步骤和扇出元素的超时原因。选择继续后，只有符合重试条件的任务才会按各自的时限重试。时限按工作流、步骤、角色和元素编号匹配，同批被取消的任务不会继承其他任务的延长时限。旧版单任务超时记录仍可读取。

### Code2book 任务拆分

书和章是看板容器。每篇文章对应一个写作任务，围绕一个可验证的问题组织。阅读先修 `after` 用于说明本篇承接哪些知识。写作依赖 `write_after` 决定哪些文章必须先完成，两者只能引用前文的文章 key。

例如 `"after":["allocation"],"write_after":[]` 表示读者应先理解分配过程，作者可根据固定源码独立写作。省略 `write_after` 时默认沿用 `after`。导入弹窗中的写作依赖数按实际任务依赖计算，调度仍受并发限制。

兼容旧大纲时，如果文章同时缺少 `write_after` 和 `coverage`，且问题以「验证：」分隔出中文问题与步骤，系统会提取观察目标和验证条件。未检测到「上一篇」「前文」等跨篇引用时，可独立派发。这个判断依赖原文措辞，明确的 `write_after` 始终优先。旧稿不会据此补填未经审阅的阶段标签。恢复待确认弹窗时，仅更新与原生成计划一致的任务树。已导入的看板和已保存的大纲保持原样。

写作依赖已满足、产物范围明确的文章可以并行读取同一份源码。一篇文章的产物路径与另一篇的输入或产物路径重叠时，看板仍会排队。

新大纲的每篇文章都要提供 `coverage`。例如 `{"stages":["entry"],"condition":"关闭线程缓存后申请 64 字节","observe":"读取分配块的可用大小"}`。每篇选择一到两个环节，第一篇包含入口 `entry`，全书还需覆盖分支 `branch`、状态变化 `state` 和结果 `result`。引擎会检查缺项和重复的条件与观察目标组合。审阅仍需核对源码能否支持结论。旧大纲可以继续使用。

审阅时引擎从固定 Git 版本反查最多五层调用方，按符号去重，并限制调用提示的总大小（8 KiB）。同一函数中的其他调用有助于发现缓存命中和提前返回。静态同名调用只能用于定位，无法证明某一次运行走过的路径。

同一审阅检查点中，固定版本和入口符号集合相同时复用调用链。查询出错后下一轮重新搜索。`review_evidence` 的 `$graph` 记录缓存命中、找到调用方的入口数、总入口数、未命中符号、最深层级和截断原因。这些数字衡量静态查询范围，无法代表运行时覆盖率。混合补证请求会跳过已取得的相同行段，`$reused_requests` 记录复用数量。重复请求仍需审阅者给出结论或提出新证据。

### Code2book 增量写作

- `/book-write <大纲 ID>/<章>/<文章>` 加载当前材料，校验通过且输入未变时复用验收稿，并恢复缺失的页面。
- `/book-write --incremental <大纲 ID>` 按大纲顺序检查全书。新文章和输入变化的文章进入写作与审阅。若中途失败，修复后可重复同一命令。此命令直接执行写作，可能调用模型，不会代替看板确认或更改任务状态。
- `/book-write --force <大纲 ID>/<章>/<文章>` 强制重新写作并审阅，实验记录仍按实验配置复用。

复用依据包括固定版本、文章材料、引用片段、实测记录、写作工作流步骤和写作依赖的验收稿摘要。阅读先修仅传入标题。没有输入摘要的旧验收稿首次重跑会重新写作。只需换格式时，使用 `/book-export`。增量写作同样读取大纲固定版本，不会自动切换到工作区最新提交。

### Code2book 可选实测

默认示例标为「教学推演（未运行）」。需要实测时，在保存大纲后、分派写作前运行下方命令。将书、章、文章标识替换为实际值，并让写作使用的 CLI 或 Web 服务在启动时继承同一个仓库外的可信绝对目录。

```sh
export LATTE_BOOK_EXPERIMENT_DIR="$HOME/.latte/book-experiments"
python3 scripts/book-experiment.py wf-book_outline-1797178824263435/ch-first-stop/arena-malloc-small \
  --repo ../jemalloc --probe "$PWD/scripts/probes/jemalloc-size.sh" --input 64 --expect 64
```

脚本在临时目录检出大纲固定的 Git 版本，运行操作者指定的程序。临时目录不提供安全隔离，请只运行可信仓库和可信程序。每次重试会先清除该篇的旧记录。程序默认限时 120 秒，可用 `--timeout` 调整。只有正常退出并且单行输出与预期完全一致时才保存记录。发布时核对文章标识、版本、输入和输出，重新导出时沿用发布记录。

示例程序关闭 tcache，申请 64 字节并读取 `sallocx` 返回的可用大小。实测仅验证这组输入输出，内部调用路径仍需另行验证。

若需要在加载文章时自动运行，请同时设置 `LATTE_BOOK_EXPERIMENT_DIR` 和 `LATTE_BOOK_EXPERIMENT_CONFIG`。后者为仓库外可信 JSON 文件的绝对路径。以下示例需替换本机路径、实际文章标识和固定版本，并用 `sha256sum scripts/probes/jemalloc-size.sh` 核对程序摘要。

```json
{
  "wf-book_outline-1797178824263435/ch-first-stop/arena-malloc-small": {
    "repo": "/absolute/path/to/jemalloc",
    "revision": "bc03bc54a1ba8f58212d4344763f51ef67548dc1",
    "probe": "/absolute/path/to/scripts/probes/jemalloc-size.sh",
    "probe_sha256": "1f9bd91b996762e9101eab805ecc3f419bd3e5d2a7b2ea7a948d382c12045a62",
    "input": "64",
    "expect": "64",
    "timeout": 120
  }
}
```

自动执行使用 Python 3.9 或更新版本。未配置的文章不会启动实验程序。配置的仓库、固定版本或程序摘要不匹配时停止写作。若已有记录匹配版本、文章、程序摘要和输入输出，则直接复用。实验命令由本地操作者配置，模型不参与选择。需要重新测量时可使用上面的手动命令。

### Code2book 离线图片和附件

保存大纲后，用 `scripts/book-asset.py` 将资源绑定到文章。第一个参数为书、章、文章标识。下面的路径和标识按实际项目替换。

```sh
python3 scripts/book-asset.py wf-book_outline-1797178824263435/ch-first-stop/arena-malloc-small \
  ./allocation.png --repo ../jemalloc --label "小块分配流程"
```

可将本地路径换成 HTTPS 地址，并用 `--sha256` 指定从可信来源取得的预期摘要。只有导入脚本会访问该地址。脚本把资源副本和固定版本保存在 `.latte/code2book/<大纲 ID>/assets/<章>/<文章>/`。同一篇使用相同标题重新导入会替换该标题的资源引用。

整书导出会把 PNG、JPEG、GIF、WebP 图片附在文章末尾，为 PDF 和 UTF-8 文本生成下载链接。图片与附件按内容摘要和扩展名存入书内的 `assets/`，相同内容与扩展名只打包一次。单文件上限 8 MiB，每篇最多 64 个引用，每本书合计最多 64 MiB。导出会检查摘要、类型、版本与链接，资源损坏时停止。请只导入可信文件。

### Code2book 重导出与恢复

同一项目的 CLI 和 Web 使用每本书独立的 `.latte/code2book/<大纲 ID>/publication.lock`。操作系统会在进程退出后释放锁，锁文件可以保留。使用旧版服务的进程需要重启才能参与互斥。

文章发布先暂存验收凭据、正文和目录，再写入 `pending-publication.json`，最后逐文件替换。暂存失败时保留原文件。替换途中进程退出后，下次发布同一本书的文章或执行整书导出时，会核对摘要并补齐中断的发布。若核对失败，保留记录并报告错误。

在 Chat 中运行 `/book-export <大纲 ID> md|html|both`。重导出读取已验收稿和固定版本源码，不调用模型。`md` 只生成 Markdown，`html` 和 `both` 延续原有行为，同时生成可编辑的 Markdown 和离线 HTML。书首页位于 `docs/books/<大纲 ID>/README.md` 或 `index.html`。

新发布的文章保存正文和材料的 SHA-256 摘要。重导出发现验收后内容发生变化时会停止，请先复核该篇。没有摘要的旧稿仍执行稿件校验，无法追溯验收时的内容。资源索引覆盖内嵌源码及导入的附件，HTML 样式随页内嵌。导出会核对页面间的相对链接和源码片段，不会下载外部资源。

每种格式的最近一次导出记录位于 `.latte/code2book/<大纲 ID>/exports/<格式>.json`。记录包含固定版本、文章与资源摘要、页面清单及状态。若状态为 `failed`，查看 `error`，修复后执行 `retry` 中的命令。在 Web 看板打开书籍根任务的「整书导出」，可以查看各格式最近的页数、资源数和失败原因，点击「重试导出」即可重新生成。文章任务状态保持不变。

整书导出会先暂存全部产物，再备份目标并逐文件替换。替换失败会自动恢复原文件并撤销本次新增文件。若进程中断，下次获取该书发布锁时会先回滚，再继续操作。若文件已被手动修改，恢复会暂停并保留 `.latte/code2book/<大纲 ID>/export-rollback/`，避免覆盖修改。替换期间读者仍可能短暂看到不同版本的页面。

### Code2book 如何检查大纲

起草前，引擎从固定的 Git 版本读取源码。自动调查最多检查 256 个候选文件，解析总量不超过 8 MiB，向模型提供至多 24 个文件中的 80 个函数定义和每个定义最多 8 个调用点。指定 `paths=` 可将初始调查限定到所列文件。查看调查结果中的 `route.skipped_files`、`route.omitted_definitions` 和各函数的 `omitted_calls`，可以判断哪些层次发生了截断。同名调用只提供静态线索，实际路径仍需结合源码检查。

对于配置了调用链的项目，调查会在 `call_context` 中附带固定版本的调用点和附近几行源码，合计最多 8 KiB。配置中的 `context_calls` 可补充判断执行顺序所需的调用，不增加必写篇目。行号不连续表示中间有省略。

若新草稿的问题明确点名了调用者和被调用函数，主引文指向被调用函数，且调查中两侧定义、调用位置和对应文章都能唯一确定，引擎可在原篇追加调用行作为辅助引文。该规则只适用于已承诺的普通调用边，入口和实验对照仍需作者明确选定。追加后仍要通过源码校验和审阅。

起草时，每章应有唯一的 `key`。模型漏填时，引擎按章节顺序补入未占用的 `chapter-N`，保留已有编号。若文章把 `contrast` 放在 `coverage` 外且内部未填，引擎会将它移入。每篇最多附加 3 处 `supporting_sources`。当原文件中的引文无法核实，且固定版本索引只有一个其他文件的同名定义覆盖原行段时，引擎会核实该文件后纠正路径，保留符号和起止行号。旧检查点因大纲 JSON 格式被驳回时，续跑可对草稿执行同样的修复并重新校验。原检查点和已保存的大纲保持不变。

新大纲的分支实验要在 `coverage.contrast` 中给出另一组触发条件和观察结果。检查和保存时，引擎会对照主题、书名与全书目标，检查调查中能定位的函数引文。识别到 jemalloc 后，还会按 [jemalloc 调用点规则](config/code2book/jemalloc.toml) 检查承诺范围内的入口和分支。规则随程序编译，源码行号在调查时确定。缓存未命中可能引发批量补货，禁用缓存则可能直接进入 arena，两种情况需要分开验证。

指定 `paths=` 时，项目识别还会检查该版本的 Git 文件清单，源码读取仍限定在所选范围内。若主题已明确要求某条路径，调查却缺少对应调用点，引擎会在起草前提示调整范围。

对于配置了 `case_id` 的分支，`coverage` 和 `coverage.contrast` 各选同组的一个不同编号，顺序不限。完整大纲的两侧都包含对应的 `expected.symbol` 和布尔值 `expected.executed`。例如，`warm_cache_hit` 预期执行 `fastpath_success_finish`，`empty_cache_miss` 预期不执行它。校验器按固定版本调查中的规则比对这些字段，错误信息包含文章、字段路径、错误码、期望值和实际值。审阅者根据 `experiment_cases` 检查中文操作和观察描述。预期结果不能证明实验已经运行。无编号的旧检查点继续使用调查中保存的文字规则。

当文章的主引文或辅助引文包含对应的 `compare` 符号，且两个用例都有 `fixed` 时，起草大纲可以简写为 `{"stages":["branch"],"case_id":"warm_cache_hit","contrast":{"case_id":"empty_cache_miss"}}`。引擎在审阅前补齐省略的字段。显式提交的错误预期仍会被拒绝。局部修订和已保存的大纲沿用完整格式。两篇文章可以复用同一组固定对照实验，前提是固定版本的调用索引证明它们引用了该分支不同且互不重叠的调用目标。仅改文章标题、移动引文范围或交换对照顺序不能消除重复。

配置了 `fixed` 的实验由引擎根据 `fixed.startup`、`action` 和 `fixed.observe` 填写条件与观察点。草稿和局部补丁在审阅前完成绑定。旧版结构化调查缺少固定步骤时，只有比较符号、用例编号和预期事件一致才补入对应规则。已保存的草稿不会随之改写，条件或观察点不符时返回 `FIXED_EXPERIMENT_MISMATCH` 并要求修订。当前固定步骤覆盖 jemalloc 的十个用例，包括缓存命中与未命中、补货与绕过、缓存回填与直接释放、释放时开启与禁用立即清理、释放后触发的两种脏页清理路径。

在 Linux 上可使用 [jemalloc 实验脚本](tests/blackbox/code2book_jemalloc_probe.py) 复核版本 `a4787f59` 和 `c9cf8ed4` 的 64 字节分配、释放与脏页处理。先在独立且可信的源码副本中按脚本开头说明构建，随后执行 `python3 tests/blackbox/code2book_jemalloc_probe.py <副本路径>`。脚本使用 Python 3.11+、GCC 和 GDB，从用例配置读取启动参数，验证默认配置、显式开启和关闭线程缓存，以及四组脏页清理条件。脚本还会在新 arena 中绕过线程缓存，连续申请两个 64 字节对象并保留第一个，在两个调用者内部的断点区分新建 slab 和复用已有 slab。探针分别检查补货时的 arena_slab_reg_alloc_batch 和禁用缓存时的 arena_slab_reg_alloc，验证空缓存首次申请跳过两个成功出口，并检查禁用缓存时 free_fastpath 失败后继续调用 free_default。探针通过 mallctl 读回实际参数，并用断点区分释放时触发的立即清理和释放后修改配置触发的清理。要观察 arena_handle_deferred_work 调用 arena_decay_dirty，须在释放前把目标 arena 的 dirty_decay_ms 设为 0。仅刷新 epoch 会更新统计快照。实验使用 `probe_` 前缀，因此配置变量为 `PROBE_MALLOC_CONF`。不同构建或平台可能采用其他清理方式。

若检查报告“链路缺口”，引擎会按当前草稿和固定版本重新计算修订范围。修订请求只携带目录、相关原篇、缺失符号与对应索引。引擎逐篇确定修改权限。只缺实验的文章只能修改 `coverage`，即使同批其他文章需要补引文也一样。缺少源码环节时，可在原篇前后插入引用缺失符号的新篇。若同时缺少入口等阶段，修订请求会列出缺失阶段。分批补篇时可以暂缺这些阶段，但不能丢失已有阶段。首篇补入指定的入口调用点时，必须同时标注 `entry`。若草稿已有该调用点但只缺标签，可局部修订首篇的 `coverage`。补齐最后一处源码引文时，必须覆盖全部四个阶段，且第一篇必须包含入口。引擎在接受补丁前检查引文、依赖顺序和剩余缺口。补篇后重新审阅全书，已保存的旧大纲不会被自动改写。

缺口较多时可以分批修订。每批必须解决所改文章涉及的缺口，且剩余缺口必须是上一轮缺口的严格子集。一个补丁涉及多篇时，引擎会在内存中逐篇模拟撤回。如果撤回某篇后仍能解决同样的缺口，引擎会要求移除那篇的重复或无关修改。通过检查的部分会写入草稿检查点，下一轮只处理剩余问题。默认大纲检查最多允许 3 轮驳回，只有剩余缺口数持续下降时才延长，最多 6 轮。续跑会复用已记录的修订进度。全部缺口关闭后才可进入审阅和保存。

同一批链路修订中，若一篇实验写错，其他独立的有效修改可以保留。引擎先尝试整批合并，失败后把有阅读、写作或先修依赖的变动放在一起，按提交顺序逐组尝试。每次都从原草稿合并候选修改，重新检查整份大纲。若仍有缺口且数量严格减少，下一轮会从新的草稿检查点继续。检查点会附上未通过校验的文章和错误信息，最多 8 KiB。提示只用于下一轮修订，不改变修改权限或缺口计数。越权修改、重复键或无法解析的补丁整体会被拒绝。拆分后的结果只用于保存部分进度，不能绕过整批验收或正式审阅。

插入项设置 `position="before"` 和 `prerequisite=true` 时，原篇会把新篇加入阅读先修 `after`。原有的写作依赖保持不变，包括未显式填写 `write_after` 的旧草稿。仅调整阅读顺序时可以省略 `prerequisite`。

### Code2book 大纲审阅与补证

每份 `BOOK_REVIEW` 检查点的 `ledger` 按文章 key 记录内容摘要、已提交的结论次数和状态。状态有待审（`pending`）、待补证（`needs_evidence`）、待修订（`needs_revision`）和已通过（`approved`）。续跑可复用明确通过且内容未变的文章。旧回执没有逐篇记录时，保留草稿和可复用的证据，重新审阅。

审阅模型在 `approved_articles` 中明确列出本轮通过的文章。例如 `{"status":"need_evidence","approved_articles":["entry"],"requests":[{"article":"release","symbol":"free_fastpath"}],"reason":"核实释放分支"}` 只批准 `entry`。未提及的文章仍需审阅。最终 `pass` 必须列齐本轮所有待审 key。重复、越界或与补证、修订请求冲突的结论会整批退回。旧文本格式可单独写一行 `APPROVED: entry,release`。只有逐篇记录与当前大纲完全匹配且全部通过，才能保存新大纲。

审阅模型提交 `revise` 却漏填 `scope` 时，引擎会要求补全回执。补交时改判 `pass` 会暂停审阅。若 `pass` 的理由明确指出某篇文章“第 510 行应为第 513 行”，且草稿仍引用第 510 行，引擎会要求局部修订。无法确定文章时，审阅模型需要明确修订范围。

局部补丁必须处理被指出的行号。例如，错误在 `coverage.observe` 中时，仅改标题会收到包含字段名和行号的重试提示。可以核实后修正行号、删去无法证实的行号，或在同一字段解释两行各自的作用。引擎只检查明确的行号纠错表达，改写后的事实仍需结合固定版本源码复审。

大纲审阅的 `revise` 回执用 `issues` 逐项指定阻断字段 `target` 和验收要求 `requirement`，例如 `promise` 或 `articles.cache.after`。引擎比较补丁合并后的实际字段，拒绝漏改和回退。复审会收到各项要求和前后值。补证或续跑保留记录。最终 `pass` 还须在 `resolutions` 中按问题编号 `id` 逐项说明验收依据 `evidence`。旧回执没有字段信息时，引擎记录实际改动供复审。

固定实验的 `condition` 和 `observe` 由配置生成，主实验与对照实验分别判定。审阅模型若要求直接改写这些字段，引擎会在派发写作任务前退回回执。补交回执或恢复这类旧断点时，引擎保留同一草稿中其余可写字段的修订要求。旧断点里已经明确通过且版本未变的文章无需重复审阅。自由设计的实验仍可修改条件和观察点。

判断引文是否修改时，引擎比较路径、符号和起止行号。校验器根据固定版本补充的函数定义范围只用于核实引文，不算写作修改，也不会触发下游文章复审。

复审仍需返工时，可以在 `revise` 的 `resolutions` 中说明已解决问题的依据。只有当前阻断字段是上一批的非空严格子集，且本批移除的每个问题都有验收依据，才按字段收敛重计连续拒绝次数。没有提交逐项结论时仍按原有逐篇批准规则判断。累计拒绝上限仍为 10 次，最终通过仍须核对全部历史问题。

全书审阅返回 `scope: "all"` 时，写作模型按文章 key 提交增量补丁。仅改书名或全书目标时可提交 `{"title":"新书名","promise":"新的学习目标","articles":[]}`。修改先修关系时只列受影响文章及变动字段。调整编章顺序时用 `layout` 列出编章信息和文章 key，每个原篇必须恰好出现一次。引擎整批校验引用、依赖和实验。修改书名、全书目标、编章结构或插入文章后重新审阅全书。若阻断字段都指向具体文章（含先修关系），只允许修改点名的原篇，复审变动篇、依赖它们的文章和未明确通过的文章。

局部修订会沿阅读先修关系 `after` 和写作依赖 `write_after` 重新审阅所有直接、间接依赖该篇的文章。即使 `write_after: []` 允许独立写作，阅读先修关系仍参与复审。无关分支保留已有批准。扩大复审范围不会扩大本轮补丁的修改权限。旧检查点中的文章摘要若未包含依赖版本，首次续跑时相关结论会失效。

局部修订后，若主引用未变，或新旧行段可定位到同一版本的同一函数定义，复审会从固定版本重新读取该篇已核实的补证。更换主引用目标时清除该篇原有补证。复用源码片段不会自动通过复审。

补证按文章、文件和符号复用连续行段。引擎优先满足明确请求，再尝试预取同一 C 文件中唯一定义的短函数。若从函数开头连续取得超过 24 行，剩余不超过 48 行，且整个函数不超过 120 行，引擎会尝试补齐尾部。预取的每段最多 24 行，按固定版本验证。相邻函数和函数尾部各最多使用 4 KiB，均计入 32 KiB 补证总额。预算不足时跳过该次预取。补齐证据后仍须逐篇审阅。

“自动补证已用 3/3 轮”表示审阅仍需要证据。选择“继续审阅”会复用当前草稿和源码片段。相同草稿下，若一批补证请求全部重复，引擎会先要求审阅器更正回执，避免重复扣减补证额度。更具体的行号或原文可作为新请求。

若先前误提了符号，审阅器可在 `pass` 或 `need_evidence` 回执中附加 `"withdraw":[{"article":"arena-decay","symbol":"arena_malloc_slow","reason":"误提，当前目标不涉及分配慢路径"}]`。引擎只接受当前审阅范围内、仍在待补证清单中的条目。只在说明中撤销或省略旧项，均不会解除阻断。

### 工作流的超时设置

通常只需在模型配置（例如 `~/.latte/models.d/glm.toml`）的对应 `[[models]]` 条目中设置 `timeout_secs = 300`。这个值控制等待首次有效响应和两次有效输出之间的最长间隔。持续收到正文、推理或工具调用增量会刷新空闲计时。

默认运行 120 秒后会出现慢调用提示。工作流会显示最近一次收到的片段类型、距上次有效输出的时间和累计字节数，长请求约每分钟更新一次。提示不会中断请求。

所有工作流中，设置 `max_tool_calls = 0` 或明确把工具限制在 `read`、`find`、`grep` 范围内的模型步骤共用以下规则。未声明工具列表时会继承角色权限，不能据此认定为只读。其他步骤沿用显式或全局时限，写入和命令的续跑仍受执行记录与核实流程约束。

- 未指定步骤硬上限时，取该角色模型链中最长的显式等待窗口乘以 3，至少 300 秒，再受 `LATTE_AGENT_DELEGATE_TIMEOUT_SECS` 限制。模型没设正数时，参考下表两个流式超时环境变量。均未设置时，步骤默认 300 秒，传输层使用各自默认值。
- 例如，最长等待窗口为 300 秒时，一次分派最多运行 900 秒。120 秒的慢调用提示不会终止请求。即使仍在生成，达到总时限也会停止。
- 允许安全重试的步骤从同一截止时间内为备用模型留出时间。主模型占两份，每个可用备用模型各占一份。例如总时限 900 秒时，两模型按 600、300 秒分配，三模型按 450、225、225 秒分配。到达切换点仍在等响应头、等首个输出或只有推理增量时，才会按此规则切换。正常生成正文不会被该时间点截断。提前切换后，剩余可用模型平分未用时间。工具轮次和内部重试不会重获配额。日志事件为 `no_output_fallback` 或 `reasoning_only_fallback`。传输层超时仍独立生效。
- 对允许安全重试且有可用备用模型的步骤，若主模型或接手的备用模型已收到正文、尚未向用户展示，连续 60 秒无正文或推理进展时，引擎丢弃未完成的输出并切换模型。心跳不计入进展。已展示正文、已收到工具调用增量或结束标记的请求不执行这项切换。可用 `LATTE_AGENT_WORKFLOW_CONTENT_IDLE_SECS` 调整秒数，设为 `0` 仅关闭这项检测。日志事件为 `buffered_content_idle_fallback`，切换沿用原截止时间，原请求可能计费。
- 若等候输出超时或正文停滞后备用模型成功返回，同一次运行中再次执行该步骤时优先使用它，其余模型继续按原顺序备用。此选择按步骤、角色和扇出项隔离，配置更新、分派失败或从断点启动新运行时清除。不会修改全局模型链。
- 若模型在保护阈值前就返回空结果或发生可切换的请求错误，模型链尝试下一个可用模型时，`FallbackTriggered` 会记录来源、目标与错误类别。若有前一次请求的传输快照，可查同一会话中的 `before_fallback`。
- 工作流显式指定的 `hard_timeout_secs` 优先。分派前若发现总时限小于或等于显式等待窗口，界面会提示冲突。旧工作流副本可删除 `soft_timeout_secs` 和 `hard_timeout_secs` 两行以使用自动设置。
- 手动重试总时限超时的步骤时，额度按当前值翻倍，通常最多 1200 秒，自动配置仍受全局上限约束，已有更大的基础额度不会被缩小。续跑中同一步骤、同一角色、同一扇出项的纠错和复审沿用重试额度。重试不会调整网络等待窗口。
- 在会话日志里查看 `RoleStarted.detail` 中的 `hard_timeout_secs`。错误 `model/first_event` 表示首事件等待超时，`model/stream_idle` 表示输出中断过久，`workflow/dispatch_budget` 表示分派总预算不足。
- 中断时输入和输出 token 均为 0 也可能只是缺少用量统计。查看角色日志的 `ModelProgress.snapshot`，用 `phase` 判断请求阶段。`headers_ms`、`first_progress_ms` 和 `last_progress_ms` 分别记录从请求开始到响应头、首次有效增量和最近一次有效增量的毫秒数。`reasoning_bytes` 和 `content_bytes` 是已收到的推理和正文字节数，不能换算成准确的计费 token 数。

### 运行参数（环境变量）

| 变量 | 默认 | 说明 |
|---|---|---|
| `LATTE_AGENT_DELEGATE_TIMEOUT_SECS` | 10800（3h） | specialist（delegate / workflow step）的墙钟**兜底**，只防真正的失控。常规的「这一步该收手了」由下面的**请求次数预算**判定；后端挂死由流式首 token / 空闲超时秒级发现。**暂停期间不计时**（模型全链不可用自动暂停 / 用户 ⏸），暂停中到期顺延到恢复——实测 ui-1339475 两轮委派各被判「10800s 未返回」而实际 97% 的时间是在等人。此前它是 900s 且是唯一判据：慢模型（glm-5.3 单次调用 455s）两三轮就撞线，正在干活的 step 被砍、重试、再被砍（实测 LAT-110 annotate 三次全部超时）。模型目录里的 per-model `timeout_secs` 是**流式超时**，普通 delegate 单独计算总时长，Code2book 自动预算见上节 |
| `LATTE_AGENT_STALL_TIMEOUT_SECS` | 1800（30min） | **无进展**看门狗：specialist（delegate / workflow step）超过该时长没有产生任何 trace 事件（模型调用、工具执行、慢调用提示……）就判 stall 并中止交回 manager，而不是让 3h 墙钟独自兜着一个已经不动了的分派。暂停中、`ask` 弹窗等待中不算停滞（心跳顺延）。`0` = 关闭。实测 ui-1339475：第二轮 tech_writer 在入口就 park、零模型调用，仍被记满 3h |
| `LATTE_AGENT_STEP_WARN_SECS` | 900 | workflow step 的 `TimeoutWarning` 复发周期：只提醒「这一步跑了很久」，不杀，不超过上面的兜底 |
| `LATTE_AGENT_REQUEST_BUDGET_SCALE` | 1.0 | **请求次数预算**的全局缩放（钳 `0..=10`，`0` = 关闭）。workflow step 按档位给软预算：`small` 30 / `default` 80（缺省）/ `large` 200，step 上写 `budget = "small"` 或精确的 `max_requests = N`（`0` = 不设）；delegate 按 `large`。到软预算时引擎注入「立即落盘收尾」，到 1.5 倍仍未收尾就强停并降级采纳已有产出。按次数而不是墙钟（对齐 oh-my-pi 的 `SOFT_REQUEST_BUDGET`）：慢但在干活的不误杀，「一直读、从不写」的原地打转被次数抓住 |
| `LATTE_AGENT_SLOW_CALL_NOTICE_SECS` | 120 | 单次模型调用慢提示阈值（仅提示，不中断） |
| `LATTE_AGENT_FORCE_REQUIRED_TOOL` | 关 | workflow step 声明了 `require_tools` / `require_tools_any`、模型却只回文字收尾时，runner 会在**同一对话里**提醒它补调用（保留刚才的回复 + 已完成的工具往返，最多 2 次），而不是让引擎新开子代理从头重做。本开关在第 2 次提醒时把该请求的 `tool_choice` 强制成缺失的工具（OpenAI 传 function 对象、Anthropic 传 `{"type":"tool"}`）。默认**关**：智谱 GLM 等 OpenAI 兼容端点只认 `tool_choice: "auto"`，下发 function 对象会 400 并触发整条模型链 fallback。确认端点支持后再开 |
| `LATTE_AI_FIRST_EVENT_TIMEOUT_SECS` | 100 | 首 token（TTFB）超时。reasoning 模型思考久，窗口给得宽。模型目录里的 `timeout_secs` **精确覆盖**它（既能放宽也能收紧，用于给已知秒回的模型配快速失败） |
| `LATTE_AI_IDLE_TIMEOUT_SECS` | 120 | 两次有效流式输出之间的最大间隔。单独的保活心跳不刷新 OpenAI 兼容接口的空闲计时，工作流总时限独立生效。同样被 per-model `timeout_secs` 精确覆盖 |
| `LATTE_AGENT_AUTO_PAUSE_MAX_RETRIES` | 5 | 模型全链不可用时自动暂停后的退避重试次数上限，用尽转人工（0 = 不自动重试，立刻等人点 ▶）。全链失败**全是确定性 4xx**（请求被上游拒绝：payload 字段 / 工具 schema / 模型 id 不被接受）时**不退避重试**——原样重发结果不会变，退避只会把真正的原因埋进「模型不可用」；暂停原因会点名每个模型被拒的原始报错。注意 4xx 仍然会给该模型一个冷却，目的是让 fallback 链继续走（下一个模型的校验松紧可能完全不同），不是许可重试 |
| `LATTE_AI_BILLING_RECHECK_SECS` | 1800 | 模型账户**余额不足 / 配额耗尽**（402、`insufficient_quota`、「余额不足」，以及 429 里「用量上限 + 请升级/购买/充值」这类账户级上限——实测 MiniMax `已达到 Token Plan 用量上限：请升级 Token Plan 套餐或购买积分补充用量。`；TPM/RPM 那种每分钟配额不算）后摘除多久再放行一次探测（钳 `60..=86400`）。按账户（provider + base_url + key）进程级登记：同一 key 下的模型一起摘除，所有会话、delegate、workflow step、advisor 审查的模型链都直接跳过、不再发请求，首次摘除时发一条 💳 状态消息。全链只剩这类失败时**不退避重试**，直接暂停并点明哪些账户要充值；用户手动 ▶ 继续（或 `/resume`）时立即放行重测 |
| `LATTE_AGENT_AUTO_REMEDIATE_MAX` | 2 | 单 session 累计 **workflow 失败自动善后**次数上限。workflow 失败后引擎会合成一条 `[自动善后 N/M]` 输入喂回 manager 让它自救（resume 或换路径）；额度用尽后**不再自动重跑**，停下来发一条带可执行选项的提示等用户拍板。`0` = 失败即刻转人工。实测事故：此前这个外层环没有计数，同一个目标反复整条重跑了 3 次（其中一条 3.56M 输入 token 完全打水漂），而 UI 上只显示"又一条 workflow 开始跑" |
| `LATTE_AGENT_CONTEXT_COMPACT` | 1（开） | 工具循环内**主动压缩陈旧工具结果**。工具循环每轮都重传全部历史，第 N 轮要把前 N-1 轮的工具结果原文再发一遍——实测一个子会话 70 次调用、返回内容合计 ≈47K token，那一个 turn 烧了 1.79M 输入 token（38 倍）。设 `0`/`false`/`no`/`off` 退回旧行为（全部逐字重传） |
| `LATTE_AGENT_CONTEXT_KEEP_RECENT` | 6 | 保留**逐字原文**的最近工具结果条数，钳在 `1..=64`。更早的压成头 + 尾 + 标记 |
| `LATTE_AGENT_CONTEXT_STALE_CHARS` | 900 | 陈旧工具结果的压缩预算（字符），钳在 `200..=8000`。低于 `预算 × 4/3` 的结果不动（省不下 1/3 不值得压）。调小省得更多，但模型认不出自己读过什么就会重读，**一次重读 = 一整轮往返**（含重传全部历史），比多留几百字符贵得多 |
| `LATTE_AGENT_AUTO_COMPACT` | 1（开） | **自动上下文压缩**：占用达阈值时把旧历史摘要成一条 checkpoint 并替换掉。与 `LATTE_AGENT_CONTEXT_COMPACT` 分工不同——后者只缩短工具结果**文本**、不减消息条数（实测覆盖约 30% 内容、把 105 倍放大降到 90 倍）；本项真正**减少历史长度**，让长会话能一直续下去而不是撞窗口。设 `0`/`false`/`no`/`off` 关闭 |
| `LATTE_AGENT_COMPACT_THRESHOLD_RATIO` | 0.8 | 触发压缩的上下文占用比例（占 `context_window`），钳在 `0.5..=0.95`。留 20% 余量给"本轮还要产生的输出 + 工具结果"，否则刚压完又撞窗口。目录没配 `context_window` 时**恒不触发**（没有分母就没有压力，宁可不压也不按猜的窗口误压） |
| `LATTE_AGENT_COMPACT_KEEP_RECENT_TURNS` | 2 | 保留**逐字原文**的尾部轮数，钳在 `1..=32`。一轮 = 一条 user 消息起、到下一条 user 前为止。切点会自动避开 `tool_call ↔ tool_result` 配对（切在中间会产生孤儿 tool_result、被 provider 直接拒），前导 System 永不进入压缩区间 |
| `LATTE_AGENT_COMPACT_SUMMARY_MAX_TOKENS` | 2048 | 摘要输出的 token 上限，钳在 `256..=16384`。摘要是结构化清单，给太大反而鼓励模型把原文抄进去、失去压缩意义 |
| `LATTE_AGENT_COMPACT_MAX_PASSES` | 1 | 单次检查内最多连续压几遍，钳在 `1..=3`。防"压不动还一直压"——每次压缩都是一次真实 LLM 调用 |
| `LATTE_AGENT_COMPACT_SECTIONS` | （8 段默认模板） | 自定义摘要模板段落，用 `\|` 分隔（如 `"Goal\|Progress\|Next"`）。默认 8 段取自 deepseek-harness：Primary Request and Intent / Key Technical Concepts / Files and Code / Errors and Fixes / Pending Jobs / Current Work / Next Step / Critical Context |

#### 压缩的两种触发

| 触发 | 判据 | 用途 |
|---|---|---|
| **pressure** | 轮次入口检查 `占用 / context_window >= threshold_ratio` | 常规。依赖模型目录里声明的 `context_window` 是对的 |
| **context-overflow** | 供应商**真的报了**「超出上下文窗口」 | 兜底。**跳过阈值判断**，不看声明值 |

第二种是必需的，因为第一种的判据里 `context_window` 是**配置声明的值**：
声明写大了阈值就永不触发。实测事故——jemalloc 的三个模型全写
`context_window = 1000000`（阈值 0.8 → 800K），7 个会话里 `ContextCompacted`
**一次都没出现**，主动压缩形同不存在。被动触发只认「请求被拒」这个事实，
不依赖配置正确性。

溢出识别覆盖各家 OpenAI 兼容端点的措辞（`context length exceeded` /
`maximum context` / `input too long` / `context_length_exceeded` / 中文
「上下文长度超出」等）。判据故意收紧成「超限动作词 + 上下文名词」的组合：
误判的代价是白烧一次摘要调用还压掉好历史，所以宁可漏判、退回原错误。

被动触发时按 **真压缩 → 兜底瘦身** 两级处理：先把旧历史摘要成 checkpoint
（真正减少消息条数），压不动（历史太短、或摘要调用也失败）时至少把超大
单条消息裁短。被动触发只压一遍就交回重试——真实窗口未知，多压也无从判断
够不够，让重试结果说话。

> **压缩治不了工具循环内的放大**：自动压缩挂在 **turn 入口**（放进工具
> 循环里替换历史容易切断 `tool_call ↔ tool_result` 配对）。而 22.7 倍放大
> 发生在**单个 turn 的工具循环内部**——第 N 次调用要把前 N-1 次的历史再发
> 一遍。对这个问题唯一的杠杆是 **prompt caching**（让重传变便宜），压缩解决
> 的是另一件事：长会话别撞窗口。

#### 压缩参数也可写在配置文件里

上面 6 个环境变量都能改成 `[compaction]` 配置段，写在任意 agents 配置文件
（全局 `~/.latte/agents.d/*.toml`；项目仍带 `.latte/agents.d/` 副本时以项目层为准）：

```toml
[compaction]
enabled = true
threshold_ratio = 0.8       # 占 context_window 的比例，钳 0.5..=0.95
keep_recent_turns = 2       # 保留逐字原文的尾部轮数，钳 1..=32
summary_max_tokens = 2048   # 摘要输出上限，钳 256..=16384
max_passes = 1              # 单次检查最多压几遍，钳 1..=3
sections = ["Goal", "Progress", "Next Step"]   # 自定义摘要模板段落
```

**优先级：环境变量 > 项目配置 > 全局配置 > 内置默认**。环境变量留在最高
优先级，是为了保留「临时压测某个参数不用改文件」的能力。每个字段都是可选的
——只写想改的那几项，其余走下层/默认；越界值一律钳到安全区间，配错不会把
行为推到极端（阈值 0 每轮都压、保留 0 轮丢上下文）。

**动态生效**：配置段随 `ModelResolver` 快照热更新（与角色 model_chain 同款
机制），改完保存后**已加载的会话下一轮即生效**，不必重开 session。

**UI 面板**：Web UI 的 Models 面板里有「🗜️ 自动上下文压缩」折叠块，可直接
改参数并选择「保存到项目 / 保存到全局」，保存后同样是已加载会话下一轮生效。
被环境变量接管的字段会标灰并提示（env 优先级最高，在面板上改不会生效）。
对应端点 `GET/PUT /api/compaction`（见 `docs/api-reference.md` 9c 节）。
| `LATTE_AI_PROMPT_CACHE_KEY` | 1（开） | 是否下发顶层 `prompt_cache_key`（**缓存亲和键**）。与模型目录里的 `prompt_cache` 是**两条独立机制**：后者声明「缓存边界在哪」（Anthropic 式 `cache_control`，塞进 OpenAI body 容易 400，所以默认关）；本项只声明「这些请求属于同一会话」，走供应商的自动前缀缓存。命中自动缓存要求请求落到**持有那份 KV cache 的机器**上，网关的负载均衡不保证这点，这个键就是给它做路由亲和的。键取 session id（整个会话内稳定）。个别对未知顶层字段严格 400 的端点用 `0` 关，或在模型目录里写 `prompt_cache_key = false`。实测事故：jemalloc 会话三个模型全是 `api = "openai"` 且都没开 `prompt_cache`，22.19M 输入 token **零缓存命中** |
| `LATTE_AGENT_ADVISOR_REVIEW_TIMEOUT_SECS` | 90 | advisor 对 delegate/workflow 返回做审查时的**同步等待**预算（秒），钳在 `10..=600`，从拿到并发许可起算（排队不计）。预算在 advisor 模型链上分段：首选模型最多用一半，超时换下一个。预算用完产出先放行，**审查不作废**——继续在后台跑完，结论以「迟到审查」气泡补发；超时与每次尝试都落 advisor 子会话（`finish_reason = "timeout"`）。结论本就只作参考的 step（声明了 `output_contract`、或章节写作阶段）审查一律后台进行、不阻塞；机械验收（契约 / 工具使用约束）没过的产出不送审。也可写 `[advisor] delegate_review_timeout_secs` |
| `LATTE_AGENT_ADVISOR_REVIEW_CONCURRENCY` | 2 | 同时进行的 delegate-return 审查数上限（钳 `1..=16`），其余排队。扇出 step 的 N 个 writer 同时收尾时，审查不再一齐打到同一个后端 |
| `LATTE_AGENT_ADVISOR_RETURN_MAX_REDO` | 1 | workflow speaker 的返回被 advisor 判 intervene/terminate 时的**重做上限**（每次重做都是全新 subagent），钳到硬顶 3。也可写 `[advisor] return_max_redo` |
| `LATTE_MAX_DELEGATES_PER_SESSION` | 0（不限） | 单 session 累计 delegate 调用次数上限 |
| `LATTE_AGENT_DELEGATE_MAX_DEPTH` | 2 | delegate **递归深度**上限，钳在 `0..=5`；`0` = 完全禁止委派（连顶层 manager 也不给 `delegate`）。语义：持有该工具的 runner 自身深度为 `d`（顶层 manager = 0），能再派的判据是 `d < 上限`；默认 2 即 manager → specialist → specialist（叶子）。到顶的表达方式是**从模型 schema 里摘掉这个工具**，而不是留着让它必然失败（后者只会白烧往返）。与次数上限（`LATTE_MAX_DELEGATES_PER_SESSION`）互补：那条管「总共派了几次」，这条管「套了几层」——深度是**乘性**成本，每一级都是一整个独立 subsession（自己的上下文、自己的工具循环）。<br>**实测事故**：`delegate` 不是 builtin 工具（只由 `register_delegate_tool` 注册），而 delegate 派出的 specialist 是用 `build_tool_manager_at` 装的——它只注册 builtin + `code_graph` 再按 allowlist 反向裁剪。于是 `tools = ["delegate"]` 的 8 个 `*_leader` 角色被派到时拿到的是一个**零工具**的 manager，两层 leader 架构在 delegate 路径上完全失效；任何声明了 delegate 的 specialist 也都静默丢掉它。补上递归注册后才需要这条深度门 |
| `LATTE_AGENT_READONLY_PARALLEL` | 1（开） | 同一轮里**连续**的只读工具调用（`read` / `code_graph` / `search` / `find` / `grep` / `fetch`）并发执行（P1a 统一调度器：并行段滚动池 + exclusive 屏障）。设 `0`/`false`/`no`/`off` 退回严格串行。同时也是 `read` 批量读的并发开关 |
| `LATTE_AGENT_READONLY_PARALLEL_MAX` | 8 | 并行段滚动池的 in-flight 上限，钳在 `1..=32`（`code_graph` 走 tree-sitter 解析，是 CPU 密集的）。`read` 批量读复用同一个值 |
| `LATTE_AGENT_PARALLEL_TOOL_CALLS` | 1（开） | 下发 OpenAI 协议的 `parallel_tool_calls`，显式声明"一条响应里可以发多个工具调用"。`0`/`false`/`off` → 下发 `false` 强制单调用；`omit` → 字段完全不下发（个别兼容端点不认它，如 litellm #22637 的 Bedrock Converse + Claude 4.5）。Anthropic 默认就允许并行，该路径不下发 |
| `LATTE_AGENT_DELEGATE_PARALLEL` | 0（关） | 同一轮里的 `delegate` 调用进入并行段（与同批只读调用同池）。默认关：子 agent 会写文件，并发有真实竞态风险；开启后同路径写入由进程级 per-path 写锁互斥（write/edit/delete/ast_edit） |
| `LATTE_AGENT_BLOCKING_CALLS_LAST` | 1（开） | 同一轮里**会停下来等人作答**的调用（`ask`、内部有 `ask` 步的 `workflow`）排到最后执行，同批其他派发调用先跑。设 `0`/`false`/`off` 退回严格按模型给出的下标串行 |

### 任务并行与隔离工作树

任务看板上的任务**默认并行执行**——包括同一次拆分出来的兄弟任务。顺序约束只有一个
表达通道：`depends_on`（依赖的任务全部进终态后才派发）。

并行的前提是不互相覆盖文件，按两档处理：

| 档 | 判据 | 结果 |
|---|---|---|
| **隔离**（`isolated`） | 任务在独立 git worktree 里跑 | 完全无视文件重叠，任意并行 |
| **非隔离** | 双方都声明了 `paths` 且不重叠 | 并行；任一方未声明或重叠 → 串行等待 |

隔离档按任务类型开关（`config/task_types.toml` 的 `isolated`，缺省：只读类型
`research`/`learn`/`learn_loop` 关，其余开），单个任务可在看板的编辑弹窗里覆盖。

隔离任务的生命周期：

```
派发  → $LATTE_HOME/worktrees/<项目>/<任务 id>（分支 latte/task/<id>，从当前 base 派生）
        agent 与 workflow 的工作目录都是这棵树；主仓工作区完全不受影响
预览  → 看板抽屉里显示该树相对 base 的改动（文件 + 增删行 + 提交清单），口径与合并一致
批准  → merging：merge 钩子在**树里**跑验证 + 出提交包（不动 base）
完成  → done：机械合并回 base → 回收工作树 → 归档钩子在主仓总结
冲突  → 主仓 merge --abort 复位，工作树与分支**保留**，冲突详情写进任务 history
取消  → 回收工作树但保留分支（未合并的提交还拿得到）
中止  → 保留整棵树，重新派发时复用（干到一半的活不丢）
```

细节：

- 树建在**仓库外**（`$LATTE_HOME`，缺省 `~/.latte`）。建在仓库内会让主仓的
  `search`/`grep`/代码图索引扫到 N 份完整代码副本。
- 树里的 `.latte` 是指向主仓的**软链**：会话日志、workflow 断点、看板数据、项目层配置
  （`agents.d`/`workflows.d`/`tools.d`）、生成的图片都与主仓共用一份——这些**必须**共用，
  否则配置读不到、图片 URL 打不开、树一回收状态就没了。
  唯一的例外是**代码图索引**：隔离树里的代码是改过的，共用 `index.json` 会让它覆盖主仓
  索引（不报错，只是所有人查到的符号行号都变成别人树里的），所以 linked worktree 用
  `index-<任务>-<哈希>.json` 独立文件（判据：`.git` 是文件而非目录）。
- **被 gitignore 忽略的产物不会随合并带回**：合并只带 git 认得的改动。构建产物
  （`target/`、`node_modules/`）本就该丢，但如果项目把**文档交付物**目录也 gitignore 了
  （如 `.latte-review/`），隔离任务写出的文档会随工作树回收一起消失——这类目录不要
  gitignore。
- 改仓库状态的 git 操作（`worktree add` / `merge` / `remove`）按主仓**串行**——git 的
  `index.lock` 是 O_EXCL 无等待锁，并发会直接失败而不是排队。
- 仓库不是 git 时隔离自动降级为普通派发，原因记在任务 history 里。
- 服务启动时先**对账**（上次进程留下的未结束 run 收尾、任务回 `todo`，工作树保留），
  再回收**孤儿工作树**（磁盘上有树、看板里没有对应任务）；有未合并提交的一律保留。
  对账刻意不自动重派——重启就重跑半成品会在用户不在场时烧掉大量 token。
- 并发上限：`LATTE_DISPATCH_MAX_CONCURRENT`（默认 3，同时 `in_progress` 的任务数）。
  被闸挡下的任务标记「待派发」，闸放开后 scheduler 在 5s 内自动开跑。

### 派发的互斥与返工

`delegate` 与 `workflow` 的派发身份台账（`DispatchLedger`）**只做互斥、不缓存结果**：
同一身份（delegate 的 `(role, task)` / workflow 的 `(name, topic, resume)`）正在跑时
第二条直接被拒，跑完即释放——同一身份再派**会真的重跑**。

delegate 曾经是带结果缓存的（成功后写 `Entry::Done`，第二次同身份派发返回旧文本 +
一条「↩ 复用已完成的委派结果」），动机是省掉一次几十秒到十几分钟的白跑。但这条捷径
**静默截断了所有返工环**：真实返工的形状是 `delegate(programmer, "修复构建失败")` →
specialist 改完 → manager 跑 `cargo build` 发现还是错 → 用同一条 task 再派。这一整套
发生在 manager **同一个 turn 的工具循环里**，于是第二次命中缓存，零工作量返回上一次
那份「已修复」的成功文本，manager 以为修好了。而且 `Entry::Done` 永不失效（无 TTL、
不随新一轮用户输入清空）。delegate 会写文件，复用旧摘要正好掩盖「这次其实什么都没跑」
——这与 workflow 当初选择只互斥不缓存时写下的理由逐字相同，只是当时没同步到 delegate。

省下的白跑改由别的闸兜：并发同身份仍被在飞标记挡住，模型无意义地反复重发同一条调用
由死循环熔断（连击 / 打转）处理。用「可能白跑一次」换「不再把假成功喂回 manager」。

### Goal 层：跨 turn 的完成契约

一个巨大的任务往往需要很多轮才能做完，但 `chat` 的 turn 循环在模型返回纯
文本时就结束了——session 转 idle 等人，**没有任何机制判断「用户要的那件事
到底做完了没有」**。`goal` 就是补这一层的：

```
用户：把 loop 的两个缺口补齐并全量验证
manager → goal(op="set", objective="…", max_rounds=12)
   ↓ 干活、返回进展（turn 结束）
   ↓ driver 发现目标还是 active → 自动注入下一轮，不等用户输入
   ↓ …
manager → goal(op="complete", evidence="cargo test 全绿(972 passed)；…")
   ↓ 自动续跑结束，向用户交收尾报告
```

两条硬不变量：

- **轮次 / 预算耗尽 → `blocked`，绝不是 `complete`。** 到顶时停在
  `blocked[round-limit]` 或 `blocked[token-budget]` 并给出可执行选项（抬高
  上限后 resume / 缩小目标 / 收手），而不是假装做完了。
- **相位与续跑许可正交。** `phase`（active/paused/blocked/complete）是"这个
  目标该不该继续"；`activation`（armed/disarmed）是"本进程此刻可不可以**自动**
  继续"，**从不持久化**。载入一个 active 目标一律 `disarmed`，必须显式
  `resume` 才会自己跑起来——重启就接着烧 token 是不可接受的失效模式。

| 字段 | 默认 | 说明 |
|---|---|---|
| `objective` | 必填 | 写成可验证的结果（做什么 + 怎样算做完），不写步骤。跨 turn 不变 |
| `max_rounds` | 24（硬顶 256） | 自动续跑轮次上限。**唯一始终生效的 runaway 兜底** |
| `token_budget` | 不限 | 本目标的 token 预算。记账口径 `input - cache_read + output + thinking + cache_write` |

记账口径抄 oh-my-pi 的 `goalTokenDelta`，但**多减一次 `cache_read`**：latte 的
`TokenUsage::cache_read_tokens` 是 `input_tokens` 的**子集**，而 oh-my-pi 的
`input` / `cacheRead` 是并列的两个桶。不减就等于把复用前缀当成新消耗，长会话
里这一项会主导整个预算。`cache_write` 必须算进去——轮换缓存能一次写 10 万+
token。

两道**程序性**权限门（引擎不做语义裁决，但强制把判断摊开）：

1. **`complete` 必须带 `evidence`**（≥40 字）：逐条说明每个交付物凭什么算
   达成——读了哪个文件、跑了什么命令、输出是什么。引擎无法验证证据真假，但
   能让「凭什么算过了」留在 transcript 里供事后复核。对症的事故见
   `WorkflowStepDef::loop_no_release_on` 那条注释：run 以 `ok` 收尾、summary
   却是 REJECT 原文，失败被吞成成功，而当时没有任何地方留下判据。
2. **`blocked` 要求至少真跑过 2 轮**（照 deepseek-harness 的
   `blockedAfterConsecutiveRounds`）：第一轮就喊「我被卡住了」几乎总是还没
   真试。

续跑 prompt 里那 6 条完成审计规定取自 oh-my-pi 的 `goal-continuation.md`，
其中三条各自对症一类既有事故：

- 「绝不依赖早前轮次的记忆，重新读」→ `edit` 锚点连续失败那类（模型一直靠
  猜改锚点，从没想到该重读）。
- 「**验证范围 = 断言范围**」→ `require_citations_observed` 记的事故：符号
  门禁放行了产出（名字都真实存在），但 7 个 `#error` 行号里 6 个标错。
- 「**预算耗尽 ≠ 完成**」→ 上面那条不变量的 prompt 侧表达，代码与提示词两
  边都写一遍。

> **为什么引擎不自己判断"目标达成了没有"**：三个参考实现
> （oh-my-pi / deepseek-harness / opencode）一个都不判。oh-my-pi 的
> `completeGoalFromTool()` 只校验状态机合法性，不查 todo、不查 git、不跑
> 测试；deepseek-harness 的 README 直接写明 "No independent evaluator"。
> latte 在这件事上其实比三家都强——step 层已经有一整套机械门禁
> （`require_tools_any` / `require_symbols_resolvable` /
> `require_citations_observed` / `require_plan_submit`）。缺的从来不是校验
> 能力，而是一个把这些门禁挂上去的跨 turn 契约载体。

#### 用户侧入口

模型走 `goal` 工具，用户走斜杠命令，两边共享同一份状态：

```bash
/goal                      # 看当前目标：相位、第 N/M 轮、预算余量、阻塞原因
/goal set <可验证的目标>    # 立一个完成契约（自动续跑随之开启）
/goal pause | resume       # 关/开自动续跑（目标本身留着）
/goal rounds <N>           # 改轮次上限 —— 撞 round-limit 后的补救动作
/goal budget <N|off>       # 改 token 预算
/goal drop                 # 丢弃目标
```

撞上轮次上限后的恢复路径是 `/goal rounds <更大的N>` → `/goal resume`。
顺序不能反：`resume` 会硬校验轮次余量，轮次真用完时直接拒绝并告诉你先抬
上限——否则 resume 完立刻又撞上限，白跑一轮还要再 block 一次。

> 补上这组命令之前存在一个**纸面路径**：blocked 提示里写着「抬高轮次上限后
> resume 续跑」，而 `goal` 是只有模型能调的工具，CLI 没命令、HTTP 没端点
> ——用户照着提示做不到。写在提示里却做不到的恢复路径比没有更糟：用户会
> 以为是自己用错了。

Web UI 侧：写操作走 `POST /api/chat/command`（转发同样的斜杠命令），读用
`GET /api/goal`（见 `docs/api-reference.md` 9b-goal 节）。变更实时经 SSE 的
`GoalUpdated` 事件推送；那是瞬时事件，所以刷新页面后靠 `GET /api/goal` 恢复
徽章。

#### 为什么多角色 `discuss` 不接 goal

goal 层只在**单角色** `chat`（manager 主路）生效。`discuss` 的完成契约是
`RoundScheduler` 的轮次 + `Supervisor` 预算，它的 loop 里**没有 goal round
driver**，两套不叠加：叠上去会变成两层嵌套的轮次计数器（goal 轮 × discuss 轮
× 每轮 N 个角色），而"谁该判定目标达成"没有单一归属——discuss 的语义本来
就是"跑 N 轮多角色讨论"，不是"达成某个目标"。

这个边界写进了**签名**：`build_runner` 的 goal 参数是 `Option`，`None` = 这条
路径没有 driver、因此不给角色注册 `goal` 工具。不这么做的后果是：角色调
`goal(op="set")` 会收到一句「目标已设定，自动续跑已开启」，而实际上永远没人
驱动它，用户盯着一个「第 0/24 轮」的徽章等下去。**注册与驱动必须同源**，
所以把「有没有 driver」编码进类型而不是靠注释约定。

#### 持久化：目标跨进程活，自动续跑不跨进程活

目标快照落在 `<cwd>/.latte/goals/<session_id>.json`（best-effort，写失败只
warn；口径与 `pending-asks` 一致）。落盘的**只有目标**，`activation` 从不
持久化——载回时一律 `disarmed`：

```
进程 A: 目标 active、已跑 2/6 轮、用了 12345 token  ──落盘──┐
进程 B: 载回 → 目标在（轮次/token 都在）、但自动续跑是关的 ←┘
        → 发一条 Status 告诉用户「目标还在，续跑已关，想接着跑请 resume」
        → 用户显式 resume → 轮号接着 3 往下走（不从 1 重来）
```

已用轮次与 token 必须一起落盘，否则**重启就能把预算刷掉**。载入只在内存里
还没有目标时才发生——否则会把调用方在 loop 就绪前刚设好的目标降级成
disarmed，用户设完发现它不跑且不知道为什么。

### token 用量怎么查（排查浪费）

`ModelCall` 事件**逐次**记录 `usage`（输入 / 输出 / 思考 / 缓存读 / 缓存写；`cache_read` 是 `input` 的子集），
落在 `.latte/ui-sessions/<会话>/<子会话>.jsonl`。`latte-agent debug usage <ui会话id>` 把它按步骤 / 角色 /
模型汇总，并给出「浪费信号」：

| 指标 | 含义 |
|---|---|
| 放大（输入 / 输出） | 工具循环每一轮都重传全部历史，这个比值是重传放大的直接度量；实测一次 learn_loop 达 38x |
| 缓存命中 | `cache_read / input`；新付费输入 = `input - cache_read` |
| 白等 | 失败调用（超时 / 限流 / 欠费 / 报错）白白等掉的时延 |
| 单次输入 a → b | 同一子会话里第一次与最后一次调用的输入，看历史涨了多少 |

旧日志没有逐次用量时回退到 `TurnEnd` 合计（报告里带 `*`），只能看总量。

### Workflow 分派单元上限

| 变量 | 默认 | 说明 |
|---|---|---|
| `LATTE_AGENT_GOAL_MAX_ROUNDS` | 24 | 新建 goal 时的默认轮次上限，钳在 `1..=256`。`goal set` 显式传 `max_rounds` 时以显式值为准 |
| `LATTE_AGENT_WORKFLOW_DISPATCH_CAP` | 200 | 一次 workflow run（**含全部嵌套子 run**）能派出的分派单元总数上限，`0` = 不限 |

这是那条被移除的墙钟机制（`LATTE_AGENT_WORKFLOW_BUDGET_PER_UNIT_SECS`）的
替代物。移除它的理由是对的——只看总时长无法区分「后端卡死」与「任务本身
就重」，反复误杀持续在产出的健康长任务——但此前**没有任何东西补位**：嵌套
深度 3 × 每层 `max_iterations` 最多 10 × 每 step 若干 speaker，聚合起来无界。

判据换成**分派单元数**之后两边都对：

- 不惩罚"任务重"：一个 step 花 20 分钟产出巨量报告只算 1 个单元；
- 精确抓"结构性失控"：返工环反复重跑、嵌套树意外展开，都体现为单元数暴涨。

预算按**整棵嵌套树**计（顶层 run 建、嵌套 run 原样继承）。每层各算一份就
等于没有上限。用到 80% 时先发一条提醒，撞上限时 run 失败并给出「先查哪一步
在反复重跑」的指引。

与 token 预算的分工：token 挂在 **goal / session** 层（那里才知道"这场任务
总共值多少钱"），workflow 这层只管"结构别炸"。三个参考实现在这一层用的也都
是计数而非 token——deepseek-harness 的 `AGENT_CAP`（`maxTotalAgents`，默认
1000，按 `agent()` 调用数计）报错原文把定位讲得很清楚：*"a runaway-loop
backstop; raise the applicable maxTotalAgents limit if the scale is
intentional"*，不假装是资源预算，只承认是失控兜底。

### Session token 预算

`session_token_budget`（CLI `--session-token-budget`）在**单角色**与**多角色**两条路上
都生效，`0` = 不限（默认）：

| 路径 | 判据 | 到顶行为 |
|---|---|---|
| 多角色 `discuss` | `Supervisor::observe` 累加每轮增量 | 自动暂停（`[supervisor pause: …]`）|
| 单角色 `chat`（manager → delegate → workflow 主路）| turn 收尾时累加本轮 in/out/thinking 增量 | 自动暂停 + 一条可执行提示 |

单角色那一条此前是**死字段**：只有多角色路径读它，CLI 与 UI 传的值在主路上等于没配、
还不报错。偏偏主路最需要预算——工具循环 deadline-only（无轮次上限）、delegate 没有总
预算、workflow 的按墙钟刹车已废弃且没有替代，聚合起来没有任何上限。

为什么按 token 而不是墙钟：token 能区分「后端卡死」（不涨）与「任务本身就重」（在涨），
墙钟不能——这正是 `LATTE_AGENT_WORKFLOW_BUDGET_PER_UNIT_SECS` 反复误杀健康长任务、最终
被移除的原因。到顶按**自动暂停**处理而不是硬杀 session：已产出的成果全部保留，按 ▶
即续跑，也可以调大预算再来。记账只加**本轮增量**（累加 runner 的累计值会让预算按
O(N²) 提前打爆——多角色路径踩过这个坑）。

### Workflow 的 token 计量：默认只统计，不拦截

workflow 有一份**整棵嵌套树共享**的 token 计量器（同一 run 里所有 step、delegate、
advisor 审查、JSON 修复子调用都记进同一个计数器）。它有两种模式：

| 模式 | 开关 | 行为 |
|---|---|---|
| 只统计（**默认**） | `[token_budget] enforce = false`（或不配） | 请求照发，用量照记；收尾打一条 `🧮 共消耗 N token` 的 Status |
| 拦截 | `enforce = true` | 请求发出前按估算预占；放不进 ceiling 就拒绝，报 `TokenBudgetExceeded` |

```toml
# .latte/agents.d/token_budget.toml（或任意 agents*.toml）
[token_budget]
enforce = false          # 默认；true 才拦
workflow_limit = 1000000 # 只统计时它是报告里的分母
```

| 变量 | 默认 | 说明 |
|---|---|---|
| `LATTE_AGENT_TOKEN_BUDGET_ENFORCE` | 跟随配置（默认关） | 进程级覆盖拦截开关；`0/false/no/off` = 只统计 |
| `LATTE_AGENT_WORKFLOW_TOKEN_BUDGET` | 1000000 | 分母（拦截开启时即硬上限） |
| `LATTE_AGENT_WORKFLOW_REPAIR_RESERVE_RATIO` | 0.2 | 首次分派预留的剩余比例给校验返修，钳 `0.05..=0.5`；只统计模式下无效 |

**为什么默认关**：拦截线唯一能看见的信号是「请求发出前的 prompt 估算」，它系统性偏低
（工具 schema、历史重传、thinking 都不在里面），而拒绝的后果是**就地判死整步**。
实测 `wf-learn-1794286593148353`：`investigate` 步 31 次调用烧掉 764,742 token，
第 32 次准入撞上 **800,000 的首次分派准入线**（= `1,000,000 × (1 − 20% 返修预留)`，
不是 1M 总上限），而 31 次回复**全为空**（模型只在连续调工具取代码），没有 partial
可降级采纳 → 整步失败、62 条工具结果全部作废。结构性的失控本该由
`max_requests` / `max_tool_calls` 这类精确且廉价的计数先抓（它们能直接看出「一直读、
从不写」），用钱当唯一刹车既漏又误杀：健康的深取证步骤会被当成失控。

计量器作为**账本**永远开着——`/usage`、失败 checkpoint 里的 `tokens_used`、收尾 Status
都靠它。所以 `enforce = false` 不是「关掉预算」，而是「不拿预算当刹车」。

### 减少模型往返（read 批量读）

`read` 接受 `paths` 数组，一次调用读多个文件（上限 10 个），内部并发、按输入顺序回传：

```json
{"paths": ["src/a.c:20-80", "include/b.h", "src/c.c:raw"]}
→ {"files": [ …每项与单文件返回逐字段一致… ], "failed": [{"path": …, "error": …}], "count": 3}
```

- **部分失败不整体失败**：一个路径读不到只出现在 `failed` 里，其余文件照常返回。
- **字节预算** 192KB，按输入顺序累加；超出的文件转进 `failed` 并说明是预算而非文件坏了（第一个文件永远收下）。
- 单路径调用（`{"path": "..."}`）的返回形状**逐字段不变**，不包 `files`。

> **为什么批量读比工具并发重要得多**：实测，programmer 那 594s 里
> 185 次工具调用的真实 I/O 合计只有 **18s**，其余全是 186 次模型往返。把 4 个
> 独立取证并成 1 次调用，省的是 3 次**秒级**往返（还包括重传整个对话历史），
> 而不是 3 次**毫秒级** I/O。工具侧并发（`LATTE_AGENT_READONLY_PARALLEL`）
> 的天花板就是那 18s，作用是"批量之后工具侧不要变成新瓶颈"。

> **只读并发的边界**：任何非只读工具（`bash` / `write` / `edit` / `delegate`）都是**屏障**，
> 它前后的只读调用不会被合并进同一个并发段——`bash "echo x > f"` → `read f` 仍严格
> 按模型给出的顺序执行。记账（死循环探测、`tool_result` 回填、`PermanentExec` 连击
> 熔断）一律按原始调用顺序进行，模型看到的消息序列与串行路径逐字节一致；并发只
> 改变「工具什么时候真正执行」。
>
> 注意这个开关的收益**取决于模型是否批量发调用**。实测会话的实测是 186 轮里
> 185 轮只发 1 个工具调用（`parsed` 长度恒为 1），此时并发无从发生、行为与串行完全
> 相同。让模型批量发依靠 `read` 自身随工具 schema 下发的 description 和
> `paths` 字段说明，而不是角色 prompt；这条批量入口也不依赖模型是否愿意发多个
> 并行 tool_calls，是更可靠的一条路。

> **关于 workflow 的「防挂死」**：曾有一个 `LATTE_AGENT_WORKFLOW_BUDGET_PER_UNIT_SECS`
> 按分派单元数推算 workflow 的 wall-clock 时间上限，跑满即中止。它只看**总时长**、
> 无法区分「后端卡死」与「任务本身就重」，反复误杀持续在产出的健康长任务（如
> 大仓库 explore 单步产出巨量报告），已移除。防挂死现在完全交给**单次模型调用的
> TTFB/idle 流式超时**：后端零字节响应时秒级发现，冷却后沿模型链换下一个模型，
> 全链都哑才升级为 `ModelsUnavailable → 自动暂停等用户`。合法长任务只要一直在
> 产出就不受时限约束。

### 工具循环的终止条件

工具调用循环**没有轮次上限**（deadline-only 模式）。终止靠这四条：

1. 模型返回不带 tool_calls 的回复 —— 正常收尾；
2. `deadline` —— 仅 delegate 与 workflow step 会设置（见
   `LATTE_AGENT_DELEGATE_TIMEOUT_SECS`）。**交互式 `chat` 不设**，超时按设计
   交给人工 ⏸ 或 advisor 角色叫停。计时按「墙钟 − 暂停」算，暂停中到期不判死；
   另有一条**无进展**看门狗（`LATTE_AGENT_STALL_TIMEOUT_SECS`，默认 30min 无任何
   trace 事件即中止），专门抓「墙钟还在走、它其实一动不动」的分派——3h 兜底
   分不清「任务重」和「停在入口 park」；
3. **死循环熔断** —— 唯一始终生效的自动刹车，两条规则并行。熔断前先**提醒一次**：同一工具 + 逐字节
   相同的参数连续第 3 次时，提醒（"你在重复，再来 2 次本次任务就会被中止，换个做法"）附在这次调用的
   tool_result 末尾，模型多半只是没意识到自己在原地打转，提醒后能自己跳出来；第 5 次才真正熔断：
   - **连击**：同一工具 + 逐字节相同的参数连续 5 次；
   - **打转**：最近 8 次调用里只有 ≤2 种调用、且每种都重复出现（抓
     `read A → search B → read A → search B …` 这类交替空转——它每次都与
     上一次不同，连击规则抓不到）。

   两条都要求参数逐字节相同，所以「改参数后重试」这种正常进展不会被误杀；
   打转规则还要求每种调用都重复出现，因此「读 → 改 → 读验证」（改的参数
   每次都变）也不会误判。中止时报 `ToolLoopDetected`。
4. 确定性失败熔断 —— 同一工具连续 8 次被输入校验拒绝（参数每次都不同，
   死循环熔断抓不到这种），第 5 次时先追加一条硬指令劝它换路径。

第 3、4 条中止时会把模型**已产出的正文**作为 `partial` 带出来，workflow 与
delegate 据此降级采纳，不会把前面几十轮的成果一起丢掉。

### edit 锚点失败的两级升级

`edit` 的确定性失败（锚点找不到 / 命中多处 / 快照过期）带**失败码**
（`EDIT_ANCHOR_NOT_FOUND` / `EDIT_AMBIGUOUS` / `EDIT_STALE_TAG` /
`EDIT_BAD_ARGS`），据此做三件事：

1. **不重试**。同一份输入第二次不可能成功。此前这些失败没命中错误分类器
   那张中文子串黑名单，被归成「瞬时执行错误」自动重跑一遍——实测一个
   `ToolUse` 对着**两条**完全相同的 `ToolError`，4 次失败白烧 4 次往返。
2. **报文自带补救动作**：不只说哪里错了，还说下一步干什么（「先 `read`
   重读该文件，按当前内容与返回的 tag 重写锚点」）。实测模型连续 4 次
   只收到「找不到匹配」，就一直靠猜改锚点，从没想到该重读。
3. **按文件累计计数**：同一文件连续 3 次锚点类失败后，从软提示升级为
   硬性「换策略」指令（停止重发、给出重读/放弃两条明确出路）。对该文件
   成功 `read`/`edit`/`write` 即清零。

> **为什么现有的死循环熔断抓不到它**：熔断按「工具名 + 逐字节相同的参数」
> 计数（连击 5 次）或「最近 8 次里 ≤2 种调用且各自重复」（打转）。模型猜
> 锚点时**每次 `old_text` 都不一样**，两条规则一条都不触发。所以这里按
> **语义类别**计数，而不是按参数指纹。

另外，`edit` 的 op 语法统一：**定位**（`old_text` 文本定位，或 `start_line` 行号定位；两个都给时以 `old_text`
为准、`start_line` 只当提示，多处命中时选最近的一处）+ **替换内容**（统一叫 `new_text`，`new_content` 是旧名也认）。
只给 `old_text` 不给替换内容 = 删除（`warnings` 里提示）；diff 写法的相邻 `{old_text}` + `{new_text}` 两个 op
并成一次替换。这些都是实测模型会写的形态——同一个"替换内容"在两种模式里叫两个名字，天然会混；与其教模型
"别这么写"，不如让协议认下无歧义的写法。只有替换内容、前面没有可配对的 `old_text` 才报错。

`edit` 的布尔参数（`all` / `delete` / `insert_after` /
`insert_before`）接受字符串写法（`"true"` / `"1"` / `"yes"` / `"on"`）——
实测部分模型就是这么发的，只认 JSON 布尔会静默判 `false`，然后报「请显式
传 `all: true`」，而模型认为自己已经传了，于是原地打转。宽容解析的同时会
往返回体的 `warnings` 里记一条，避免用宽容掩盖模型的类型错误。

## 工具说明（tool docs）

模型在 schema 里读到的工具说明 = **基线描述**（代码里写死）+ **项目/全局 md**
（`.latte/tools.d/<工具名>.md`，本仓库的权威源是 `config/prompts/tools/`）。
md 首行是一句话简介，其后是细则；可以用
`{{#if has_eval}}…{{/if}}` 按当前会话真实可用的工具改写内容。

在 Web UI 的 Tools 面板里直接编辑：保存后**就地刷新所有活跃会话**
（返回体里的 `refreshed_managers` 就是刷新了几个），不必重开 session。
外部 MCP server 的工具连上后会注册成一等工具，同样能写文档、能在面板里管理。

详见 `docs/tool-docs.md`。

## Skill 系统

Skill 是扩展 Agent 能力的指令模块。在角色 TOML 中声明，运行时追加到 system prompt。

```toml
# 在角色配置中启用 skill
[roles.programmer]
skills = ["screenshot_skill"]
```

### 内建角色

```bash
latte-agent chat -r manager          # 工程经理（PM 驱动多角色）
latte-agent chat -r programmer       # 软件工程师
latte-agent chat -r architect        # 系统架构师
latte-agent chat -r reviewer         # 代码审查
latte-agent chat -r tester           # 测试工程师
latte-agent chat -r security         # 安全审计
latte-agent chat -r devops           # DevOps
latte-agent chat -r designer         # UI/UX 设计师
latte-agent chat -r tech_writer      # 技术文档撰写
latte-agent chat -r pm               # 产品经理
latte-agent chat -r mcp_agent        # MCP 协议 Agent
```

---

## API 参考

Web UI 提供完整的 REST + SSE API，详情见 `docs/api-reference.md`。

| 端点 | 方法 | 说明 |
|---|---|---|
| `/health` | GET | 健康检查 |
| `/api/sessions` | GET | 列出活跃会话 |
| `/api/sessions` | POST | 创建新会话 |
| `/api/session` | GET | 获取会话详情 |
| `/api/roles` | GET | 列出角色 |
| `/api/chat/send` | POST | 发送消息 |
| `/api/chat/command` | POST | 斜杠命令 |
| `/api/chat/role` | POST | 切换角色 |
| `/api/events` | GET | SSE 事件流 |
| `/api/traces` | GET | 列出 trace |
| `/api/traces/:id` | GET | 读取 trace |
| `/api/subsessions` | GET | 子会话日志 |
| `/api/self-loop/start` | POST | 启动自调试 |
| `/api/self-loop/events` | GET | 自调试 SSE |
| `/api/self-loop/stop` | POST | 停止自调试 |
| `/api/goal` | GET | goal 层完成契约（目标 + 轮次进度 + 续跑是否开启）|
| `/api/role-graph` | GET | 角色工具关系图 |
| `/api/tools` | GET | 工具目录（内置/动态/别名/外部 MCP + 文档状态） |
| `/api/tools/:id/doc` | GET/PUT/DELETE | 工具的模型侧说明（支持模板，保存即热更新） |

---

## 调试与可观测

```bash
# 启用调试追踪
latte-agent chat --debug
latte-agent chat --debug --debug-format jsonl

# 调试子命令（只读，不调用模型 API）
latte-agent debug sessions                       # 列出所有会话
latte-agent debug parse "<tool_callbash/>"       # 重解析器
latte-agent debug prompt --role manager          # 构建 system prompt
latte-agent debug session <id>                   # 打印所有事件
latte-agent debug trace <id>                     # 时间线 + 时延
latte-agent debug tokens <id>                    # Token 用量汇总（trace 里按 turn 合计）
latte-agent debug usage <ui会话id> [--dir <项目/.latte>]   # UI 会话 token/耗时报告：按步骤/角色/模型，附浪费信号
latte-agent debug replay <id>                    # 重放历史解析
```

### 调试 Hook

```bash
latte-agent chat --debug --debug-hooks redact_pii,enforce_tool_allowlist,require_tool_call
```

| Hook | 作用点 | 行为 |
|---|---|---|
| `redact_pii` | PreCall | 替换出站消息中的手机号、邮箱、API key |
| `enforce_tool_allowlist` | PostParse | 仅允许角色白名单中的工具调用 |
| `require_tool_call` | PostResponse | 如果模型没有实质性输出则中止 |

---

## 架构

```
┌────────────────────────────────────────────────────────┐
│                    latte-agent-cli                       │
│  ┌──────────┐  ┌──────────┐  ┌──────────────────────┐  │
│  │ chat     │  │ discuss  │  │ ui (axum + SSE)      │  │
│  └────┬─────┘  └────┬─────┘  └──────────┬───────────┘  │
│       │              │                   │              │
├───────┴──────────────┴───────────────────┴──────────────┤
│                  latte-agent-core                        │
│  ┌──────────┐  ┌──────────┐  ┌──────────────────────┐  │
│  │ ChatCon  │  │ Agent    │  │ Config (TOML)        │  │
│  │ troller  │  │ Runner   │  │ prompts, models      │  │
│  ├──────────┤  ├──────────┤  ├──────────────────────┤  │
│  │ Session  │  │ Trace    │  │ HookChain            │  │
│  │ Manager  │  │ Sink     │  │ (redact, allowlist)  │  │
│  └──────────┘  └──────────┘  └──────────────────────┘  │
├────────────────────────────────────────────────────────┤
│  latte-agent-orchestrator                               │
│  (多角色调度、RoundScheduler、Supervisor)              │
└────────────────────────────────────────────────────────┘
```

### 运行流程

```
AgentConfig (TOML) ──▶ ModelResolver ──▶ Agent ──▶ AgentRunner
        │                    │                │            │
   roles + models      tier→model       client+tools   run_turn()
                                                     │
                                              TraceSink (Fanout of
                                              [StdoutSink, JsonlSink,
                                               IndexSink])
                                                     │
                                              HookChain (PreCall,
                                              PostResponse, PostParse,
                                              PreTool, PostTool)
```

## 移植（latte-code-editor）

详情见 `docs/porting-guide.md`。`latte-code-editor` 通过 Cargo path 依赖引入 `latte-agent-core`，
用 Tauri IPC 替代 axum SSE，React 替代 vanilla DOM 渲染。

```bash
# latte-code-editor Cargo.toml
latte-agent-core = { path = "../../latte-rs-agents/latte-agent-core" }
```

---

## 工作区结构

```
latte-rs-agents/
├── Cargo.toml                      # workspace root
├── config/
│   ├── agents/                     # 角色 TOML 配置（每个角色一个文件）
│   ├── models.toml                 # 模型层映射
│   └── workflows/                  # 讨论工作流模板
├── prompts/                        # 角色 prompt + skill 文件
├── latte-agent-core/               # 核心运行时
├── latte-agent-orchestrator/       # 多角色调度逻辑
├── latte-agent-cli/                # CLI 二进制 + Web UI 入口
│   └── ui/                         # 前端（Vanilla TS + Vite）
│       ├── src/                    # TypeScript 源码
│       └── __tests__/              # Playwright e2e 测试
├── docs/
│   ├── api-reference.md            # API 文档
│   ├── porting-guide.md            # latte-code-editor 移植指南
│   └── skill-system.md             # Skill 系统文档
└── .latte/                         # 项目级配置（可选）
```

---

## 状态

已完成的里程碑：

- **基础 CLI**：单角色 `chat` + 多角色 `discuss`
- **Web UI**：axum HTTP server + SSE 事件流 + Chat/Trace/Self-Loop/RoleGraph 面板
- **Trace 系统**：`TraceSink`（NullSink / JsonlSink / StdoutSink / IndexSink / FanoutSink）
- **调试子命令**：7 个 `latte-agent debug *` 子命令
- **HookChain**：3 个内建 hook（redact_pii / enforce_tool_allowlist / require_tool_call）
- **HIL Blackboard**：git worktree + plan.md 的多角色 HIL 会话
- **AI Self-Loop**：AI 自动截图 → 修改 → 验证的闭环
- **Skill 系统**：基于 TOML 配置的 skill 加载框架
- **Porting Bridge**：`latte-code-editor` 的 Tauri 集成接口

---

## 构建说明

```bash
# 完整构建
cargo build --release

# 仅核心库（用于 latte-code-editor 等下游）
cargo build -p latte-agent-core

# 前端构建
cd latte-agent-cli/ui
pnpm install
pnpm build

# 运行全部测试
cd latte-agent-cli/ui && pnpm exec playwright test
```
