# Latte Agent 功能清单

## 用户入口

| 功能 | 入口 | 主要用途 |
| --- | --- | --- |
| 单角色对话 | [`latte-agent chat`](../latte-agent-cli/src/commands/chat.rs)、Web 聊天 | 多轮对话、流式输出、工具调用、交互式提问与答复 |
| 单次任务与多角色讨论 | [`run`](../latte-agent-cli/src/commands/run.rs)、[`discuss`](../latte-agent-cli/src/commands/discuss.rs) | 执行无交互任务，或运行多角色讨论及共识轮次 |
| 工作流 | [`workflow`](../latte-agent-cli/src/commands/workflow.rs)、[Web 工作流 API](../latte-agent-ui-server/src/workflows.rs)、聊天内 `workflow` 工具 | CLI 子命令按定义选择引擎。Web 和聊天工具走核心执行引擎，支持嵌套、扇出、关卡及从检查点续跑 |
| 会话控制 | `inject`、`pause`、`resume`、`checkpoint`、[Web 会话 API](../latte-agent-ui-server/src/sessions.rs) | 注入指令、暂停及继续、查询历史、保存检查点及回滚 |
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

## 典型使用流程

1. **工具与 Skill**。在角色 TOML 中配置 `tools` 和 `skills`。角色解析时拼接 Skill 指南，进入 Chat 或工作流时构建实际 tool manager。可先用 `latte-agent debug prompt --role <role>` 核对最终 prompt，再从对应执行入口确认工具注册结果。
2. **选工作流入口**。用 `latte-agent workflow --workflow <name> --topic "任务"` 启动命名工作流，CLI 会为带关卡、依赖或扇出的定义选择核心执行引擎。Web 面板和 manager 的 `workflow` 工具也支持启动核心工作流。已有工作流检查点由 `wf_id` 定位。
3. **Fork 对话**。Web 聊天消息菜单提供「从此处分叉」。新会话接收选定消息前的可见历史，并从其中完整的主对话文本恢复模型上下文。有可用的源工作树时，fork 继续使用这棵工作树。
4. **启动子会话**。Chat `delegate` 或核心工作流的角色步骤触发子会话。实现生成 `sub_id`，写独立 trace，向父会话发送开始、进度及完成事件。支持在 UI 查看日志和终止单次分派。
5. **定点修订**。普通 `delegate` 的返回审查给 manager 加批注，由 manager 决定下一步。核心工作流可依 advisor 返回的 `remedy` 复用 runner 修补或创建新 runner，也可由步骤关卡回跳到上游重做。
6. **看板重做**。执行成功进入 `human_review`。有待审查代码变更时可链式运行 `code_review`，终审拒绝会尝试把任务置为 `rework`。再次派发时，`redo` 优先按任务类型重跑，`rework` 使用定点返工流程并带上近期审查反馈。

具体缺陷、修复方案及测试结果见[功能审查报告](agent-flow-audit.md)。
