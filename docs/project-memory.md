# Latte 项目记忆

Latte 通过同级仓库 latte-rs-agent-mem 的 Rust API 读写记忆。Chat、UI 和工作流共用工具管理器。无需另起 MCP 服务。默认不开启，按需调用，不会自动保存整段对话或每轮拼接历史记录。

## 本机启用

第一次使用时在受信任的个人配置目录新建 memory.toml。以下命令使用 SQLite，不覆盖已有配置。

```sh
export LATTE_AGENT_MEMORY_CONFIG="$HOME/.config/latte/memory.toml"
mkdir -p "$HOME/.config/latte"
if [ ! -e "$LATTE_AGENT_MEMORY_CONFIG" ]; then
    (umask 077
     printf '[backend]\ntype = "sqlite"\npath = "%s"\n' "$HOME/.config/latte/agent.sqlite" > "$LATTE_AGENT_MEMORY_CONFIG")
fi
export LATTE_AGENT_MEMORY_WRITE=1
latte-agent chat
```

UI 用同一环境启动 latte-agent ui。修改配置或权限后重启对应进程。取消 LATTE_AGENT_MEMORY_WRITE 后通用记忆只读。取消 LATTE_AGENT_MEMORY_CONFIG 或把后端设为 off 可关闭集成。路径必须为绝对路径。不要加载陌生项目提供的配置，QMD 配置能指定本地程序，HTTP 配置能指定远程地址与鉴权环境变量。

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
latte-memory "$LATTE_AGENT_MEMORY_CONFIG" /absolute/project/root agent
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
