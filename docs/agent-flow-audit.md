# Latte Agent 功能审查与修复方案

审查基于 `ba09f35` 及当前工作树，重点覆盖工具、Skill、CLI 与 Web 工作流、fork、子会话、Advisor 和任务返工。入口和内置流程见[功能清单](agent-feature-inventory.md)。以下按用户可见影响排序，每项给出触发条件、修复方案和回归验收条件。

第 1–3 项已按方案修复。下文保留审查时的故障证据。核心工作流可以用 `loop_verdict_values` 声明关卡允许的值，已有自由文本关卡保留原匹配规则。看板自定义 `code_review` 定义的终审需输出独立的 `VERDICT: PASS`、`VERDICT: CONDITIONAL` 或 `VERDICT: REJECT` 行。 [工作流配置示例](../config/workflows/tdd_development.toml) · [看板终审定义](../config/workflows/code_review.toml)

## P1 · 会误放行、误打回或混淆会话

### 1. CLI 可以加载 TDD 定义，但会跳过审查关卡

`latte-agent workflow` 使用讨论引擎。`tdd_development.toml` 同时包含讨论引擎需要的 `speakers`、`prompt`，以及核心引擎使用的 `loop_until`、`loop_back_to`、`output_contract`。讨论引擎会接受该文件，Serde 会忽略其结构体未声明的字段。因此在 CLI 指向这份配置时，规格审查给出 `FAIL` 仍可执行质量审查，最终也可能打印 `Workflow Complete`。仅有 `role`/`task` 的新版定义则会在加载时失败。README 的工作流示例还使用了 Clap 不支持的位置参数和 `--input`。 [CLI 执行入口](../latte-agent-cli/src/commands/workflow.rs#L102) · [讨论步骤结构](../latte-agent-orchestrator/src/workflow.rs#L44) · [TDD 返工配置](../config/workflows/tdd_development.toml#L55) · [README 示例](../README.md#L22)

对 29 个内置 TOML 的字段扫描还发现 `build_verify`、`implementation_plan`、`unit_test` 三份定义同样满足讨论步骤的必填字段，并使用至少一个核心执行字段。应一起检查它们在 CLI 下的执行差异。

**修复与验收。** 先让讨论入口识别并拒绝含核心关卡、扇出或依赖字段的定义，指出可用入口。随后让 CLI `workflow` 按定义类型路由到核心执行引擎，保留 `discuss` 的讨论语义，并更正 README。用同一 TDD fixture 分别经 CLI 和 Web 验证规格 `FAIL` 会重做 `implement`，质量审查只在规格通过后启动。

### 2. 核心工作流按正文子串判定通过

串行和 DAG 引擎都用 `contains` 匹配 `loop_until`。如果 reviewer 在正文里引用了通过标记，而正式状态行是 `REWORK`，流程会提前通过。TDD 质量审查已约定状态在最后一行，但执行器没有读取该行的约束。规格审查同时缺少 `loop_no_release_on = "VERDICT: FAIL"`，因此迭代耗尽时可以由 Advisor 放行显式失败。 [串行判定](../latte-agent-core/src/workflow.rs#L2645) · [DAG 判定](../latte-agent-core/src/workflow.rs#L17392) · [规格与质量关卡](../config/workflows/tdd_development.toml#L61)

**修复与验收。** 让新关卡解析唯一状态字段和枚举值，缺失、重复、未知值按契约失败处理。为依赖自由文本的已有定义保留兼容匹配，逐个迁移机器关卡。TDD 两个关卡都将显式拒绝标为不可放行。串行与 DAG 共用判定函数，覆盖正文引用 `GATE: PASS` 加正式 `GATE: REWORK`、缺失状态、超限仍拒绝及成功后继续等场景。

### 3. 看板自动审查回写存在竞态，且通过说明里的符号可能触发打回

自动审查启动前核对任务状态和所属 session，模型调用返回后只检查任务当前是否为 `human_review`。如果旧审查尚未结束，任务已重新派发并再次进入 `human_review`，旧结果仍会写入新一轮任务历史，且可能打回新一轮执行。另一个可独立触发的误判是 `verdict_is_reject` 检查前 200 个字符是否含 `❌`，通过裁决后的简短说明也在匹配范围内。 [审查启动](../latte-agent-ui-server/src/tasks.rs#L4375) · [审查回写与裁决](../latte-agent-ui-server/src/tasks.rs#L4428) · [现有裁决测试](../latte-agent-ui-server/src/tasks.rs#L9696)

**修复与验收。** 发起时携带 task run/session 标识，回写时在同一任务写锁内校验当前 run 与状态。不匹配时丢弃迟到结果。让 `code_review` 产出显式 `PASS`、`CONDITIONAL`、`REJECT` 裁决并解析指定字段，格式异常记录为审查未完成。用可控的慢审查模拟两轮派发，验证旧结果无法改变新状态；补测通过说明里出现拒绝符号。

### 4. 同一毫秒内并发 fork 可以生成相同 session ID

并发 ID 冲突已修复。Web 会话的各创建入口共享进程内原子序号。并发回归覆盖 16 个 fork 的独立历史及重启恢复。 [会话 ID 分配器](../latte-agent-ui-server/src/lib.rs)

普通会话创建使用毫秒时间加原子序号，fork 仅用进程号和毫秒时间。两个调用取到同一毫秒值时会使用同一个会话 ID、历史文件及 map 键，最后插入的 handle 覆盖前一个。同一源码还在 fork 历史写入失败时只记录日志，继续返回成功，重启可见历史可能比创建时更短。 [普通 ID 分配](../latte-agent-ui-server/src/api.rs#L186) · [fork ID 与注册](../latte-agent-ui-server/src/api.rs#L285) · [fork 落盘](../latte-agent-ui-server/src/sessions.rs#L963)

**修复与验收。** 让所有创建入口共用 ID 分配器。fork 先完整写入临时文件，完成初始化后原子发布并登记 handle，失败清理临时文件并显式报错。固定时钟并发创建两个 fork，验收 ID、文件和历史均独立，再用写入失败和重启恢复场景验证边界。

## P2 · 能力、停止操作和配置行为与预期不一致

### 5. 普通 `delegate` 子会话不会注册角色声明的 `ask`

安装配置里 `programmer` 声明了 `ask`。主 chat 和核心工作流都显式注册它，后者会阻塞等待用户回答。普通 `delegate` 组装子 runner 时只为这条路径补接 `request_tool`、递归 `delegate` 和 `todo`，没有注册 `ask`。同一个角色在直接聊天或 workflow 中能提问，委派给它时却缺少这个工具。 [角色配置](../config/agents/programmer.toml#L63) · [delegate 工具组装](../latte-agent-core/src/controller.rs#L9912) · [workflow 的阻塞问答](../latte-agent-core/src/workflow.rs#L12342)

**修复与验收。** 共用动态工具注册逻辑，由入口提供各自所需的会话状态。为普通委派接入阻塞 `ask`，将用户答复及取消绑定到该子会话。用 mock 模型验证子角色发起提问、父会话显示弹框、回答回到发起者，取消后对应挂起问题被清理。

### 6. 委派等待并发槽和等待返回审查时，单子会话取消检查缺席

普通 `delegate` 先发送开始事件并登记取消标记，再等待 `sem.acquire()`。它进入运行轮询后才检查单子会话取消标记，因此排队中取消仍可能等到抢到槽位甚至发出调用才被看到。模型返回后，阻塞式 Advisor 审查又位于取消轮询之外，该阶段的单子会话停止也没有在返回前检查。 [开始与取消登记](../latte-agent-core/src/controller.rs#L9883) · [等待并发槽](../latte-agent-core/src/controller.rs#L10098) · [取消与返回审查](../latte-agent-core/src/controller.rs#L10366)

**修复与验收。** 让排队、执行、审查共用可等待的取消信号，准备启动模型前复查取消状态，统一发出一次终态。测试占满并发槽后取消排队项，确认它零模型调用。另测审查进行时取消，只结束选中的子会话且不会晚发成功事件。

### 7. 问答等待按角色名判断，可能延长另一条分派的超时

阻塞问题登记在进程级 `PENDING` 表，数据已经保留广播通道，但 `has_pending_for` 只看 `choice-{role}-` 前缀。两个 session 或两条并行分派使用同一角色时，只要其中一条在等回答，另一条的停滞检测就可能顺延。 [等待登记及匹配](../latte-agent-core/src/choice.rs#L333) · [delegate 心跳](../latte-agent-core/src/controller.rs#L10240) · [workflow 超时](../latte-agent-core/src/workflow.rs#L13503)

**修复与验收。** 用 session 通道与 `sub_id` 或执行实例标识绑定等待状态。保留单角色 UI 展示字段。覆盖同一会话两个同角色子代理及两个不同会话的同角色代理，只有真正等待的分派暂停计时。

### 8. 全局 Skill 覆盖按文档操作后不生效

文档说可用 `$LATTE_HOME/prompts.d/<skill>.md` 覆盖内建 Skill，实际 `RoleTemplate::resolve` 只查项目相对路径、`CARGO_MANIFEST_DIR` 和编译内建。主角色 prompt 已有全局查找逻辑，这条逻辑没有用于 Skill。找不到 Skill 时也会静默跳过。 [覆盖说明](skill-system.md#L257) · [Skill 查找](../latte-agent-core/src/role.rs#L307) · [主 prompt 全局查找](../latte-agent-core/src/role.rs#L924)

**修复与验收。** 用统一解析器实现项目文件、全局 `prompts.d`、内建的优先顺序，保留现有开发路径的兼容回退。为找不到的显式 Skill 输出含角色和名称的诊断。测试同名覆盖顺序、未知 Skill 和未打包的磁盘 Skill，并同步文档。

### 9. `request_tool` 的「本轮临时授权」没有对应回收

注册处理器将工具直接加入当前 tool manager，并告诉模型它只在本轮可用。主会话跨 turn 复用 runner，当前路径没有在轮结束、取消或重试时移除 `requested` 工具。后续 turn 仍可能收到此前申请的 schema。 [授权实现](../latte-agent-core/src/controller.rs#L5296) · [主会话 runner 使用](../latte-agent-core/src/controller.rs#L3750)

**修复与验收。** 将临时工具放到 turn 级覆盖层，在成功、错误、取消退出时统一释放。如果产品实际想提供会话级授权，明确文案并提供相同生命周期的管理语义。用两轮 mock 请求核验授权工具出现在第一轮后续模型请求，第二轮恢复初始清单。

## 流程设计判断

- **区分三种重做。** Advisor 修订是一次分派内的处理，`patch` 复用上下文，`restart` 重建 runner。核心 workflow 回跳是步骤依赖失效后的重算。看板 `rework` 是一轮带反馈的新任务执行。建议在 UI 事件里沿用这三种语义，并显示触发原因、次数、关联的 `sub_id` 或任务 run。对于带输出契约的步骤，现有引擎将 Advisor 意见作为提示；需要阻断的条件应落实在可验证的关卡，尤其要明确重试耗尽能否继续。 [Advisor 处置](../latte-agent-core/src/workflow.rs#L13714) · [看板派发模式](../latte-agent-ui-server/src/tasks.rs#L3744)
- **明确 fork 的工作区生命周期。** 当前 fork 是对话分支，共享源文件工作区。适合继续探索同一改动；需要并行试验不同实现时，应在界面说明共享写入，独立工作区作为明确的创建选项。另有一处清理边界值得覆盖：先删除原会话、再删除最后一个共享普通会话工作树的 fork 时，清理函数收到 fork ID，而工作树所有权校验按原 ID 派生路径，可能留下工作树。应保存工作区 owner，并在最后一个引用释放时按 owner 清理。 [删除时查共享引用](../latte-agent-ui-server/src/api.rs#L455) · [普通工作树所有权校验](../latte-agent-core/src/task_worktree.rs#L960)

## 验证与实施顺序

1. 先修工作流结构化裁决与看板回写归属，给 CLI 增加不兼容定义的前置校验。验收条件是拒绝可以阻断，旧 run 结果无法写进新 run。
2. 统一 Session ID、fork 持久化和子会话取消链路。验收覆盖并发、排队取消、审查期间取消和冷启动恢复。
3. 对齐各入口的动态工具与 Skill 解析，补齐配置诊断并更新使用文档。

### 已运行验证

- Rust 核心库离线测试首次运行 1,362 通过、33 失败、4 忽略。部分 workflow 用例在模型阶段报 401，尚未到达各自要验证的关卡。非鉴权失败包括工具 schema 断言、批量读取输出预算及学习文档模板断言。隔离 `LATTE_HOME` 后，Skill 注入、申请工具 schema、子会话事件、DAG 返工、Advisor 重启 runner、恢复后返工这 6 个定向测试全部通过。隔离后的全量复跑停在运行中，串行复跑也达到限时，未获得第二次全量统计。
- Advisor 的两条旧测试要求在 `WorkflowStarted` 时计交付，当前实现等成功完成才记账，应更新测试并保留失败流程不计交付的覆盖。 [Advisor 记账](../latte-agent-core/src/advisor_monitor.rs#L2198) · [旧断言](../latte-agent-core/src/advisor_monitor.rs#L3358)
- Web 服务库运行及隔离后复跑均为 279 通过、1 失败。失败的是会话持久化测试，其 runner 构建时无法解析 manager 模型。
- 前端定向运行工具 API、工作流面板、问答及消息菜单相关测试。3 个套件的 20 条测试通过，另 1 个套件因本机无法解析 `markdown-it` 未能加载。
- 上述功能缺陷主要由源码路径核对确认。并发及故障注入场景列为修复验收项，尚无新增回归用例。此次交付为功能清单和修复方案，未修改运行时代码。
