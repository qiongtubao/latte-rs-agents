# Latte Agent 功能清单

## 用户入口

| 功能 | 入口 | 主要用途 |
| --- | --- | --- |
| 单角色对话 | [`latte-agent chat`](../latte-agent-cli/src/commands/chat.rs)、Web 聊天 | 多轮对话、流式输出、工具调用、交互式提问与答复 |
| 单次任务与多角色讨论 | [`run`](../latte-agent-cli/src/commands/run.rs)、[`discuss`](../latte-agent-cli/src/commands/discuss.rs) | 执行无交互任务，或运行多角色讨论及共识轮次 |
| 工作流 | [`workflow`](../latte-agent-cli/src/commands/workflow.rs)、[Web 工作流 API](../latte-agent-ui-server/src/api.rs#L2200)、聊天内 `workflow` 工具 | CLI 子命令按定义选择引擎。核心执行引擎支持嵌套、扇出、关卡及从检查点续跑 |
| 会话控制 | `inject`、`pause`、`resume`、`checkpoint`、[Web 会话 API](../latte-agent-ui-server/src/api.rs#L148) | 注入指令、暂停及继续、查询历史、保存检查点及回滚 |
| Web 面板 | [`ui`](../latte-agent-cli/src/commands/ui.rs)、[前端入口](../latte-agent-cli/ui/src/main.ts) | 管理对话、工作流、角色、模型、工具文档、任务看板及运行记录 |
| 配置与诊断 | `list`、`config`、`debug`、`test` | 查看加载结果、角色及模型配置、运行追踪和测试 |

## 执行能力

| 功能 | 主要实现 | 用法与流程 |
| --- | --- | --- |
| 角色与模型配置 | [role](../latte-agent-core/src/role.rs)、[model resolver](../latte-agent-core/src/model_resolver.rs)、[配置说明](../config/README.md) | 角色配置指定 prompt、模型和工具；模型解析及用量统计由运行时处理 |
| 工具执行 | [agent](../latte-agent-core/src/agent.rs)、[tool docs](../latte-agent-core/src/tool_docs.rs) | 模型按工具 schema 发起调用，运行时执行并回填结果；涵盖文件读写、搜索、命令、MCP、任务计划、人机问答、委派、工作流及文档图谱等 |
| Skill | [role](../latte-agent-core/src/role.rs)、[prompts](../latte-agent-core/src/prompts.rs)、[Skill 说明](skill-system.md) | 角色选用 Markdown 指南，加载到角色 prompt；工具实现及可用性由工具注册与角色能力提供 |
| 父子 Session | [subsession](../latte-agent-core/src/subsession.rs)、[subsession disk](../latte-agent-core/src/subsession_disk.rs)、[session store](../latte-agent-core/src/session_store.rs) | 父会话委派任务时，子会话运行指定角色并向父会话返回结果；会话分支、恢复、持久化和取消各有独立入口 |
| 并发任务与工作区 | [scheduler](../latte-agent-core/src/scheduler.rs)、[dispatch ledger](../latte-agent-core/src/dispatch_ledger.rs)、[task worktree](../latte-agent-core/src/task_worktree.rs) | 调度并行任务、登记派发状态、按任务隔离 Git worktree |
| 工作流与关卡 | [core workflow](../latte-agent-core/src/workflow.rs)、[orchestrator workflow](../latte-agent-orchestrator/src/workflow.rs)、[工作流定义](../config/workflows/) | 以 TOML 定义步骤、角色及参数传递，根据关卡结果推进、重做、暂停或结束 |
| 检查员与重做 | [Advisor 监控](advisor-monitor.md)、[重做定义](../config/workflows/rework.toml)、[代码审查定义](../config/workflows/code_review.toml) | Advisor 可提示、审查委派返回或触发 workflow 子代理修订。工作流关卡可回跳。看板可根据终审裁决打回任务 |
| 任务看板与集成 | [tasks](../latte-agent-ui-server/src/tasks.rs)、[task types](../latte-agent-ui-server/src/task_types.rs)、[Notion 同步](notion-sync.md) | 管理任务、子任务、任务类型、关联工作流及同步 |
| 对话约束与状态 | [goal](../latte-agent-core/src/goal.rs)、[compaction](../latte-agent-core/src/compaction.rs)、[advisor monitor](../latte-agent-core/src/advisor_monitor.rs) | 在支持的入口中追踪目标、压缩上下文、统计资源及监控运行 |
| 文档与学习 | [learn doc](../latte-agent-core/src/learn_doc.rs)、[doc graph](../latte-agent-core/src/doc_graph_tools.rs)、[learn loop](../config/workflows/learn_loop.toml) | 生成学习计划和文档，扫描文档依赖，检查引用并迭代修订 |

## 内置工作流索引

- 需求、设计与计划：`requirements_review`、`design_brainstorm`、`feature_design`、`design_and_plan`、`implementation_plan`、`outline_split`、`task_refine`。
- 开发、检查与返工：`default`、`explore`、`bug_triage`、`tdd_development`、`unit_test`、`build_verify`、`code_review`、`rework`、`merge`、`tech_director_dispatch`。`default.toml` 的定义名为 `standard-software-discussion`。
- 文档、学习与图谱：`annotate_code`、`write_doc`、`doc_review_loop`、`update_docs`、`update_graph`、`learn`、`learn_plan`、`learn_loop`、`learn_book_pages`、`learn_audit`。
- 项目与任务管理：`init_project`、`task_archive`。

## 使用流程

### 工具与 Skill

在角色 TOML 中配置 `tools` 与 `skills`。角色解析会把 Skill 指南追加到 prompt，实际工具由执行入口注册。可用 `latte-agent debug prompt --role <role>` 检查指南是否加载，再从 Chat、普通委派或 workflow 实际入口核对工具能力。项目内的 Skill 文件放在 `prompts/<skill_name>.md`。 [Skill 使用说明](skill-system.md)

### 工作流

用 `latte-agent workflow --workflow <name> --topic "任务"` 运行命名工作流。从仓库配置直接运行时可加 `--discussion-config config/workflows`。带关卡、依赖或扇出的定义由 CLI 路由到核心执行引擎。Web 面板和 manager 的 `workflow` 工具也可以启动核心流程，执行检查点用 `wf_id` 定位。

结构化关卡使用 `loop_verdict_values` 配置允许的值，并读出唯一的 `FIELD: VALUE` 裁决行。看板终审使用 `VERDICT: PASS`、`VERDICT: CONDITIONAL` 或 `VERDICT: REJECT`。Web 编辑器的表单试运行只验证步骤流转，按已保存的 TOML 运行时才使用定义中的关卡。 [TDD 工作流](../config/workflows/tdd_development.toml) · [看板终审](../config/workflows/code_review.toml) · [编辑器试运行](../latte-agent-cli/ui/src/workflows_panel.ts#L518)

### 会话分支与子会话

| 操作 | 会话身份 | 历史与文件 |
| --- | --- | --- |
| 聊天消息菜单「从此处分叉」 | 新会话分配独立 Session ID | 复制到选定消息为止的可见历史，完整的主对话文本用于重建模型上下文。带历史的分支在创建成功前完成落盘；有可用的源工作树时共享该工作树 |
| Chat `delegate` 或核心工作流角色步骤 | 运行归属父会话，单次分派有独立 `sub_id` | 保留独立 trace，父会话接收分派事件；UI 可查日志和请求终止该分派 |

Web Chat 的 `delegate` 可在排队、运行和等待 Advisor 返回审查时按 `sub_id` 取消。角色工具清单包含 `ask` 时，子代理可通过父会话提问并等待回答。回复按问题 ID 投递，取消分派会关闭它的挂起问题。各分派独立判断是否正在等待回答。 [问答 API](api-reference.md#post-apichatchoice-answer)

终端 `latte-agent chat` 的核心工作流已有阻塞问答消费者，终端普通 `delegate` 的 `ask` 支持待补。 [终端委派问题](agent-flow-audit.md#5b-终端普通委派缺少-ask-且等待判断未隔离)

### 检查与返工

| 触发点 | 如何推进 |
| --- | --- |
| 普通 `delegate` 返回审查 | Advisor 为返回加批注，manager 决定是否继续或重派 |
| 核心 workflow 的 Advisor 修订 | `patch` 复用 runner 上下文，`restart` 重建 runner |
| 核心 workflow 的步骤关卡 | 裁决未通过时可按定义回跳，重跑目标步骤及受影响的下游 |
| 任务看板自动审查 | 执行成功进入 `human_review`。有待审查代码变更时可执行 `code_review`，当前 run 的拒绝裁决可将任务打回 `rework` |
| 看板重新派发 | `redo` 优先按任务类型重跑，`rework` 使用定点返工流程并带上近期反馈 |

已修复问题、待处理优先级及验证记录见[问题清单](agent-flow-audit.md)。
