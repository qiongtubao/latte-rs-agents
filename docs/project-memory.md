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
