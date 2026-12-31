# Latte 项目记忆

Latte 通过同级仓库 latte-rs-agent-mem 的 Rust API 读写记忆。Chat、UI 和工作流共用工具管理器。无需另起 MCP 服务。默认不开启，按需调用，不会自动保存整段对话或每轮拼接历史记录。

## 配置归属

| 归属 | 负责内容 |
|---|---|
| latte-rs-agent-mem 的 src/config.rs | memory.toml 查找、解析、启停、后端选择、存储路径、凭据与后端超时 |
| Latte Agent | 当前工作目录、全局配置目录、Git 工作区归属、角色授权和 LATTE_AGENT_MEMORY_WRITE |
| code2book | 书稿命名空间、LATTE_BOOK_MEMORY_AUTO、检索预算、前文核验和同步时机 |

修改后端字段时只需更新记忆库的配置实现。Agent 的写入权限与工作流开关不从项目 memory.toml 读取。

## 查找配置

默认先读当前工作目录下的 `.latte/memory.toml`，找不到、无法读取或 TOML 解析失败时再读全局配置。全局目录使用模型配置同一规则，优先使用 `$LATTE_HOME/memory.toml`，未设置 LATTE_HOME 时使用 `~/.latte/memory.toml`。不向上遍历父目录，也不合并多份配置。Git 仓库根目录仅用于划分记忆空间。

- 没有配置时不启动记忆引擎。空文件、仅含注释、空的 [backend] 或 type = "off" 表示明确关闭，即使有全局配置也不会继续查找。
- 兼容原有 LATTE_AGENT_MEMORY_CONFIG。非空时只读它指定的绝对路径；恢复默认查找时取消该环境变量。
- 选定后端后，如果缺少凭据或服务不可用，不会把同一批内容改发给其他后端。普通 Chat、UI 和书稿流程仍可运行。主动调用记忆工具时会报告不可用或读写错误。
- 启用前请核对项目配置。QMD 能指定本地程序，HTTP 配置能指定远程地址与鉴权环境变量。查看陌生项目时，可将 LATTE_AGENT_MEMORY_CONFIG 指向自己控制的空文件。

## 本机启用

下面的示例创建全局 SQLite 配置，已有配置会保留。项目需要独立配置时，可以在当前目录的 .latte/memory.toml 写入同样的 TOML 格式，数据库路径使用绝对路径。

```sh
memory_dir="${LATTE_HOME:-$HOME/.latte}"
mkdir -p "$memory_dir"
if [ ! -e "$memory_dir/memory.toml" ]; then
    (umask 077
     printf '[backend]\ntype = "sqlite"\npath = "%s"\n' "$memory_dir/agent.sqlite" > "$memory_dir/memory.toml")
fi
export LATTE_AGENT_MEMORY_WRITE=1
latte-agent chat
```

UI 用同一环境启动 latte-agent ui。修改配置或权限后重启对应进程。取消 LATTE_AGENT_MEMORY_WRITE 后通用记忆只读。配置文件中的路径不会自动展开 ~ 或环境变量。

## 验证跨会话读取

在 CLI Chat 输入以下命令。命令直接执行当前角色可用的工具，跳过模型。

```text
/memory status
/memory retain reader-level 读者懂基础 C，尚未学过线程缓存
/memory recall 线程缓存
```

status 显示当前 runner 的工具权限，检索或写入时才会验证后端是否可用。退出后重新打开同一仓库，重复查询即可。CLI 命令按空白分词，适合单行文本。UI 对话可直接要求“请用 memory_recall 查一下读者基础”。也可在工具面板及角色编辑器找到这两个工具。

- 启用配置后 manager 可用 memory_recall。默认取 5 条，最多 8 条。命中仅作参考，需核对事实。
- 写入开关为 1 时 manager 还可用 memory_retain。角色工具说明要求用户明确授权，开启后没有逐次确认弹窗。敏感内容不要写入。规划模式会移除写入工具。
- 其他角色需在各自 tools 列表中显式添加工具名，仍受写入开关限制。工具绑定当前项目，参数中不能覆盖项目或命名空间。
- SQLite 适合小规模本地记忆。QMD 建议查询短关键词。Hindsight 和 Graphiti 会收到查询与写入内容。Graphiti 使用追加事件，queued 只表示已入队。后端配置见同级仓库 latte-rs-agent-mem/README.md。

## 与其他客户端共享

Codex、oh-my-pi、deepseek-harness 启动 latte-memory 时，用与 Latte 相同的配置路径、Git 主工作区根目录和 agent 命名空间。非 Git 项目使用当前工作目录。MCP 客户端写权限由自己的 --write 参数控制。

```sh
latte-memory "$memory_dir/memory.toml" /absolute/project/root agent
```

[code2book 衔接审核](code2book-teaching.md#可选的学习衔接记忆)使用独立的书稿空间，通用对话不会混入书稿证据。显式的 `/book-read <id> index` 是独立的手动索引操作，不受通用 memory_retain 写入开关控制。

## 回归测试

```sh
cargo build --locked -p latte-agent-cli --bin latte-agent
python3 -B tests/blackbox/project_memory_chat.py --ui
cargo test --locked -p latte-agent-core --lib project_memory::
cargo test --locked -p latte-agent-ui-server --lib enumerate_covers_runtime_registered_tools
```

若同级仓库已经构建 MCP 二进制，可在黑盒测试命令后追加 `--mcp ../latte-rs-agent-mem/target/debug/latte-memory`，一并验证双向共享。

## 让 Latte 主会话通过 MCP 查询项目记忆

在用户自己的 `$LATTE_HOME/mcp.d/latte-memory.toml`（默认 `~/.latte/mcp.d/latte-memory.toml`）注册本地服务。示例中的两处路径要替换成实际绝对路径。当前 MCP 启动器按空白拆分参数，路径不能包含空格。

```toml
project = "/home/me/work/jemalloc"
command = "/home/me/.local/bin/latte-memory"
```

可在记忆库源码目录执行 `cargo install --locked --path . --root "$HOME/.local"`。从注册的项目根目录启动 Latte，项目自身的 `.latte/memory.toml` 需要有效且启用。服务命令来自用户配置。项目只提供记忆后端参数，启用前仍须核对程序路径和服务地址。设置非空 LATTE_AGENT_MEMORY_CONFIG 时优先使用原生配置，不自动启动 MCP。

UI 启动时建立连接，Chat 在创建有召回权限的工具管理器时连接。通过 `GET /api/tools` 的 mcp_servers、`mcp_list` 和 `/memory recall 关键词` 核对连接与结果。每个进程只绑定一个项目，修改后重启。MCP 服务只公开 memory_recall，manager 无需额外获得 mcp_connect 或通用 mcp_call 权限。未注册或连接未建立时仍可使用原生 API。写入权限和 code2book 调用沿用原有原生路径。移除用户注册文件并重启即可取消 MCP 接入。

## Code2book 的自动记忆和复审

在 UI 的「工作流」中选中 `book_outline` 或 `code2book_write_article`，进入表单的「Code2book · 书稿记忆」。将项目默认改为「使用记忆」并单独保存记忆设置，效果等同于为本项目设置 `LATTE_BOOK_MEMORY_AUTO=1`。大纲同步、文章召回与同步、人工发布同步、衔接试读检索可分别覆盖。下一次调用生效，已冻结的写作材料仍按原版本校验。

设置保存在用户目录 `$LATTE_HOME/book-memory/<项目路径摘要>.json`。工作流 TOML 顶层可写 `use_memory = false` 强制关闭，父工作流关闭时子工作流也关闭。其余按操作级 UI 设置、工作流 `use_memory`、项目默认、环境变量依次选取首个已设置的值。全部留空时默认关闭。人工发布和独立衔接试读按各自的操作设置与项目默认执行。记忆引擎仍由 `.latte/memory.toml` 配置。关闭自动记忆不删除已有数据，也不禁止显式记忆命令。

在根任务的上下文中打开「书稿记忆」或「待复审」。本地大纲、已验收稿和依赖版本决定状态，未安装记忆引擎也可查看。

| 状态 | 如何判定 | 写下一篇时 |
| --- | --- | --- |
| 计划讲解 | 大纲有篇目，尚无验收稿 | 仅作计划，不能当作已学知识 |
| 已经讲解 | 已验收，正文和依赖仍有效 | 可引用已核验的小结 |
| 人工确认 | 技术复审通过后人工确认发布，验收仍有效 | 可引用已核验的小结 |
| 已失效 | 关联上游变动、正文或验收记录校验失败 | 禁止引用，自动同步开启时写入失效标记 |

外部引擎可能保留历史事件。Code2book 只让引擎参与排序，按本地记录核实返回内容。其他直接查询后端的客户端仍可能看到历史数据。

### 人工修订和整书更新

1. 打开已发布文章的修订界面，修改 Markdown 段落标记之间的正文并保存。请保留标题、源码、行号、图解、标记和固定前缀。保存或标记建议通过都不会改动正式页面。
2. 选择技术复审模型，点「技术复审」。模型收到稿件、固定版本源码和相关前文。退修、证据不足、引用行不匹配或超时都保留草稿，不能发布。
3. 展开变动段落，对照原文、修订、源码引证和后文依赖，再点「确认发布」。修改稿件、依赖或相关审核状态后需重新复审。发布会更新正式文章和目录。
4. 按「待复审」中显示的原因先处理上游，再处理下游。若文字无需修改，也可保存原文后重新复审并确认。系统沿阅读顺序依赖、写作依赖、前文承接、回扣和记录过的记忆引用追踪传递影响。未登记的自由文本引用无法保证识别。
5. 仍有文章待写或待复审时保留上次整书导出。最后一篇人工发布通过后按大纲格式重新导出。整书导出失败会保留已发布的单篇，可按提示执行 `/book-export <大纲 ID> md|html|both` 重试。

### 如何判断是否影响后文

技术复审比较已发布版本和本次保存的最终稿，逐段展示实际差异。仅确认原文、仅修改自测题或自测答案时，若原验收、上游和当前写作输入仍有效，且本篇没有待复审任务，则保留后文使用的依赖版本。新稿仍要通过技术复审并人工确认，历史记录和编辑冲突检测继续使用完整版本。

同时修改正文、小结或其他段落时，会检查这些段落的知识点。自测题和答案按本篇练习处理，跨篇承接的知识应写入正文和小结。

### 知识点依赖与语义差异审核

点击「技术复审」时，若当前稿件有有效验收基线且变动涉及后文，系统使用所选模型并行发出两次独立请求。技术复审核对源码和新稿，语义审核比较变动的知识点及相关后文。语义审核会向所选模型发送范围内的下游结构化正文，即使没有启用自动记忆。模型无工具权限。确认发布前展开「知识点依赖」查看新旧句子、后文引文、关系和理由，尤其要核对拟保留验收的文章。发现误判时请取消发布。

系统优先使用已有的参数、路径选择和返回值知识点，普通正文按段落标识和句序定位。句数变化时合并比较整个段落。标识仅在本次修订快照内有效。除已登记的依赖外，还会搜索后文对旧句的逐字引用，旧句至少要有八个字母、数字或汉字。未登记的改写引用仍可能漏掉。

- 仅改措辞且后文证据齐全，可保留相关后文验收。条件词、数字或代码符号变化时，系统会拦截部分错误的等价判断。
- 改变结论时，明确不使用该知识点的文章可以保留验收。只要有一个变化点仍被使用，或有其他受影响路径，后文就要复审。
- 证据不足、引文不匹配、模型超时或超出预算时，未核实的依赖继续按原规则复审。单次最多比较六个知识点、十二个知识点与后文的组合，后文正文预算为 32000 字节。
- 语义结果不会代替技术复审或人工确认。审核绑定稿件和参与比较的后文版本，重新打开根任务的「知识点依赖」可查看有效稿件发布时的审核快照。旧文章不会自动补齐历史审核记录。

在仓库根目录构建 CLI 后运行 `python3 tests/blackbox/code2book_publication.py`，可用隔离仓库和模拟模型验证三篇稿件的发布、失效、恢复和整书更新。
