# Latte Agent 问题清单与验证记录

本清单覆盖工具、Skill、CLI 与 Web 工作流、fork、子会话、Advisor 和任务返工。初审基线为 `ba09f35`，修复状态按当前实现记录。使用入口和执行流程见[功能清单](agent-feature-inventory.md)。

当前 **8 项已修复、5 项功能问题待处理，另有 1 组回归测试待维护**。第 4 项拆为 4a「ID 冲突」和 4b「历史写入失败」，第 5 项按 Web Chat 与终端 Chat 分为 5a、5b。4b、5a、6、7 的修复已通过定向验证。

## 待处理

| 顺序 | 编号 | 优先级 | 问题 | 用户影响 |
| --- | --- | --- | --- | --- |
| 1 | [11](#11-终止分派未校验父会话归属) | P1 | 终止分派未校验父会话归属 | 会话与分派 ID 错配时，可能终止另一会话的运行 |
| 2 | [9](#9-request_tool-临时授权跨轮保留) | P1 | `request_tool` 临时授权跨轮保留 | 后续轮次可能继续收到上一轮临时申请的工具 |
| 3 | [10](#10-共享会话工作树可能残留) | P2 | 共享会话工作树可能残留 | 先删源会话、再删最后一个 fork 时，普通会话工作树可能留在磁盘 |
| 4 | [5b](#5b-终端普通委派缺少-ask-且等待判断未隔离) | P2 | 终端普通委派缺少 `ask`，且等待判断未隔离 | 角色无法在普通委派中澄清需求，同角色的其他问答可能延后停滞检测 |
| 5 | [8](#8-全局-skill-覆盖路径尚未接入) | P2 | 全局 Skill 覆盖路径尚未接入 | 全局同名文件无法覆盖内建 Skill，缺失 Skill 会被静默跳过 |

### 11. 终止分派未校验父会话归属

Web 接口用 `session_id` 解析会话，随后只用 `sub_id` 查询并修改进程内取消登记。登记已保存父会话 ID，取消入口尚未用它匹配。现有接口测试覆盖同批分派和已结束分派，跨会话错配待补。 [接口实现](../latte-agent-ui-server/src/api.rs#L1702) · [取消登记](../latte-agent-core/src/sub_cancel.rs#L75) · [现有测试](../latte-agent-ui-server/src/api.rs#L5643)

**修复方案。** 在取消登记的同一把锁内校验分派归属并设置取消信号。归属错配使用现有的 `404` 响应。

**验收。** 创建两个会话，各登记一个分派。请求中的会话与分派错配时，两个分派都继续运行。正确匹配后只有目标分派收到取消信号。

### 9. request_tool 临时授权跨轮保留

申请处理器将工具直接注册到当前 tool manager，并告知模型本轮可用。Web Chat 跨轮复用 runner，注册的工具可能继续出现在下一轮模型请求。 [工具申请](../latte-agent-core/src/controller.rs#L5319) · [主会话 runner 复用](../latte-agent-core/src/controller.rs#L3807)

**修复方案。** 将临时授权放在单轮作用域，并统一处理成功、错误、取消退出时的回收。原有角色工具继续按配置加载。

**验收。** 两轮 mock 请求中，工具在申请轮次的后续模型请求可见，新轮次恢复角色原始清单。追加取消和失败两条回收用例。

### 10. 共享会话工作树可能残留

fork 会继承源会话的工作树。删除源会话时，只要 fork 仍使用该目录，普通会话的清理就会跳过。之后删除最后一个共享分支，清理调用传入 fork ID，而工作树路径按源会话 ID 派生，所有权校验可能跳过清理。本项已做源码复核，回归用例待补。 [继承工作树](../latte-agent-ui-server/src/api.rs#L274) · [删除时检查共享引用](../latte-agent-ui-server/src/api.rs#L447) · [工作树所有权校验](../latte-agent-core/src/task_worktree.rs#L968)

**修复方案。** 持久化共享工作树的实际 owner ID，在最后一个引用释放时按 owner 清理。

**验收。** 交换源会话与 fork 的删除顺序，验证剩余会话始终能访问工作树，最后一个引用释放后触发清理，并保留原有未合并改动处理规则。

### 5b. 终端普通委派缺少 ask 且等待判断未隔离

`latte-agent chat` 的普通委派单独组装子 runner，尚未注册角色声明的 `ask`。终端已有工作流问答消费者，但普通委派仍按角色名判断等待，同一角色的其他问答会影响停滞检测。外层固定墙钟超时也会计入暂停时间。 [终端问答消费者](../latte-agent-cli/src/commands/chat.rs#L1925) · [子 runner 工具注册](../latte-agent-cli/src/commands/chat.rs#L3063) · [等待与超时](../latte-agent-cli/src/commands/chat.rs#L3125)

**修复方案。** 复用阻塞 `ask` 注册和执行实例的等待状态，将问题接入终端会话消费者，并明确暂停、等答期间各项超时的计时规则。

**验收。** 用终端 mock 回答器验证同角色分派各自接收回答，只有实际等答的分派暂停停滞检测。覆盖终端暂停后恢复，以及取消后释放问题。

### 8. 全局 Skill 覆盖路径尚未接入

Skill 解析查找项目 `prompts/`、运行时 `CARGO_MANIFEST_DIR` 指定位置及内建内容。主角色 prompt 的全局 `prompts.d` 查找当前只用于主 prompt。 [Skill 解析](../latte-agent-core/src/role.rs#L310) · [Skill 使用说明](skill-system.md#项目内-skill-覆盖)

**修复方案。** 设定项目文件、全局 `prompts.d`、内建的查找优先级，保留现有开发路径的兼容回退。为找不到的显式 Skill 输出含角色和名称的诊断。

**验收。** 覆盖同名冲突的优先顺序、未知 Skill 的诊断，以及只在磁盘上存在的自定义 Skill。

## 已修复

| 编号 | 原优先级 | 原问题与现状 | 修复记录 |
| --- | --- | --- | --- |
| 1 | P1 | CLI 曾以讨论引擎加载 TDD 等定义，忽略核心关卡。CLI 现在按配置选择引擎，拒绝可以触发返工并在耗尽时以失败退出。 [CLI 路由](../latte-agent-cli/src/commands/workflow.rs#L106) · [端到端用例](../latte-agent-cli/tests/workflow_gates_e2e.rs#L7) | `856468a` |
| 2 | P1 | 正文引用通过标记曾触发误放行。串行和 DAG 共用结构化裁决解析，已迁移 10 个内置关卡。TDD 的规格与质量关卡在显式拒绝耗尽后均会失败。 [裁决解析](../latte-agent-core/src/workflow.rs#L2623) · [TDD 配置](../config/workflows/tdd_development.toml#L55) | `856468a` |
| 3 | P1 | 旧审查可以写入新一轮任务，说明中的拒绝符号也可能触发打回。回写现在在任务写锁内校验当前执行和状态，只对明确的 `VERDICT: REJECT` 自动打回。 [回写逻辑](../latte-agent-ui-server/src/tasks.rs#L4424) · [终审定义](../config/workflows/code_review.toml#L73) | `856468a` |
| 4a | P1 | 同一毫秒内 fork 可能重复使用 Session ID。默认、普通、独立工作区会话与 fork 现在共用进程内原子序号。 [ID 分配器](../latte-agent-ui-server/src/lib.rs#L641) · [并发回归](../latte-agent-ui-server/src/api.rs#L2672) | `648349f` |
| 4b | P1 | fork 历史写入失败曾返回成功，重启后可能只恢复部分历史。带历史的 fork 现在完整暂存并同步历史，启动 controller 后原子发布，再登记会话。写入或发布失败会清理暂存并返回错误。 [历史暂存与发布](../latte-agent-ui-server/src/sessions.rs#L163) · [故障回归](../latte-agent-ui-server/src/api.rs#L2723) | 当前修复 |
| 6 | P2 | Web Chat 的 `delegate` 排队、执行或等待 Advisor 返回审查时均可取消。排队期间取消会跳过模型调用，已启动的分派只发出一次终态。 [排队取消回归](../latte-agent-core/src/controller.rs#L14407) · [Advisor 取消回归](../latte-agent-core/src/controller.rs#L14469) | 当前修复 |
| 7 | P2 | Web Chat 委派与核心工作流的停滞检测和超时提醒按执行实例识别阻塞问答。并行同角色分派各自判断是否等待。 [等待状态](../latte-agent-core/src/choice.rs#L40) · [隔离回归](../latte-agent-core/src/controller.rs#L14639) | 当前修复 |
| 5a | P2 | Web Chat 中声明 `ask` 的委派角色可阻塞提问。回答送回对应子会话，取消分派时会移除该问题并通知界面。 [工具注册](../latte-agent-core/src/controller.rs#L8094) · [问答回归](../latte-agent-core/src/controller.rs#L14532) | 当前修复 |

自定义工作流可用 `loop_verdict_values` 启用结构化关卡。旧自由文本关卡沿用原匹配规则。看板自定义 `code_review` 的终审须提供独立的 `VERDICT: PASS`、`VERDICT: CONDITIONAL` 或 `VERDICT: REJECT` 行。 [工作流配置示例](../config/workflows/tdd_development.toml) · [终审配置示例](../config/workflows/code_review.toml)

## 验证记录

| 范围 | 已记录结果 |
| --- | --- |
| #1–3 定向回归 | 26 项通过。覆盖工作流注册、CLI 端到端、串行与 DAG 的返工和超限阻断、看板迟到结果及裁决正文含反例。 |
| #4a 并发 fork | 修复前复现重复 ID，修复后 3 项相关测试通过。新用例并发创建 16 个 fork，逐一核对内存历史和新后端实例恢复的历史。 |
| #4b 历史落盘 | 修复前复现暂存失败仍返回成功，修复后 21 项相关测试通过。覆盖暂存路径故障、中途写入失败、发布失败、目标文件冲突、后续追加及重启恢复。 |
| #6、#7、#5a 委派与问答 | Rust 定向测试 47 项、Web 问答测试 20 项通过。覆盖排队取消零模型请求、审查取消后无迟到结果、同角色问答隔离、精确投递和关闭对应弹窗。Rust 编译检查和前端类型检查通过。 |
| 初审核心库基线 | 1,362 通过、33 失败、4 忽略。部分失败在模型阶段报 401，其余包括工具 schema、批量读取预算及学习文档模板断言。隔离配置后 6 项定向测试通过，隔离后的两次全量尝试没有完成。 |
| 初审 Web 与前端基线 | Web 服务库两次均为 279 通过、1 失败，失败用例在构建 runner 时无法解析 manager 模型。前端定向测试 20 项通过，另一个套件因本机无法解析 `markdown-it` 未加载。 |

## 待维护的回归测试

**P3 · Advisor 交付记账。** 本轮重跑 Advisor monitor 测试，92 项通过、2 项失败。失败用例仍在 `WorkflowStarted` 时断言 `learn` 已交付。当前实现收到成功的 `WorkflowFinished` 再记交付，失败流程继续保留缺口的用例通过。待更新的断言应覆盖启动时保留缺口、成功后只关闭本次产出的缺口。 [记账实现](../latte-agent-core/src/advisor_monitor.rs#L2207) · [失败用例一](../latte-agent-core/src/advisor_monitor.rs#L3268) · [失败用例二](../latte-agent-core/src/advisor_monitor.rs#L3359) · [通过用例](../latte-agent-core/src/advisor_monitor.rs#L3284)
