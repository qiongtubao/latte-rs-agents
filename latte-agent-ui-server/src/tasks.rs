//! 任务看板（Task Board）：任务是一等实体，有多状态生命周期；`todo`
//! 可带 `scheduled_at` 排期，由 scheduler 到点自动派发给 manager
//! （新建一个 ui-session 执行）。设计文档：`docs/task-board-design.md`。
//!
//! 存储：`<cwd>/.latte/tasks/`（ui-server 的 cwd 即项目根，天然按项目
//! 隔离）——`board.json` 元信息 + 每任务 `<id>.json`，写入一律
//! `tmp + rename` 原子替换（同 `ui-sessions/` 约定）；delete 移入
//! `archive/` 子目录。
//!
//! 协议无关：`UiBackend` 上挂 `Arc<RwLock<TaskStore>>`，HTTP 薄壳在
//! `crate::handlers`，本文件的 `*_task` 函数返回 `Result<_, ApiError>`，
//! 与 `crate::api` 的函数同级复用。

mod import_journal;
use import_journal::Journal;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use latte_agent_core::outline::{
    insert_child, parse_outline, rebind_tmp_ids, render_outline, validate_unique_ids, OutlineNode,
};
use latte_agent_core::workflow::{
    load_workflow, parse_verdict_field, run_workflow, WorkflowRunContext,
};
use latte_ai::params::GenerateParams;
use serde::{Deserialize, Serialize};

use crate::api::{self, ApiError};
use crate::UiBackend;

// ─── 状态机常量 ───────────────────────────────────────────────────

/// 全部已知状态（§2 状态机，8 态）。
pub const STATES: [&str; 8] = [
    "backlog",
    "todo",
    "in_progress",
    "human_review",
    "rework",
    "merging",
    "done",
    "cancelled",
];
/// 可派发/进行中的状态。
pub const ACTIVE_STATES: [&str; 4] = ["todo", "in_progress", "rework", "merging"];
/// 终态。
pub const TERMINAL_STATES: [&str; 2] = ["done", "cancelled"];

const SCHEMA: i64 = 1;
const DEFAULT_ID_PREFIX: &str = "LAT";
/// 任务 id 起始序号（`{id_prefix}-{seq}`）。
const FIRST_SEQ: i64 = 100;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ─── 数据模型 ─────────────────────────────────────────────────────

/// 一次执行记录：每次派发（含 rework 重跑）新建 ui-session 并追加一条；
/// `runs.last().session_id` 即"查看执行详情"的跳转目标。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TaskRun {
    pub session_id: String,
    pub started_at: i64,
    #[serde(default)]
    pub ended_at: Option<i64>,
    /// `completed` / `aborted` / `failed` / `timeout`。
    #[serde(default)]
    pub result: Option<String>,
}

/// 状态变迁历史。`actor` ∈ `user` / `scheduler` / `manager`。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HistoryEntry {
    pub at: i64,
    #[serde(default)]
    pub from: Option<String>,
    pub to: String,
    pub actor: String,
    #[serde(default)]
    pub note: Option<String>,
}

/// 单个任务（每任务一个 `<id>.json`）。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Task {
    pub schema: i64,
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// 1（最高）– 4（最低）。
    #[serde(default = "default_priority")]
    pub priority: i64,
    pub state: String,
    #[serde(default)]
    pub labels: Vec<String>,
    /// 业务类型：feature/bugfix/learn/research/docs/chore 等，
    /// 可配置于 `config/task_types.toml` / `.latte/task_types.toml`。
    /// 旧文件缺省 → None（兼容），未填时派发走普通 manager 会话。
    #[serde(default)]
    pub task_type: Option<String>,
    /// 任意深度任务树：`parent_id` 指向上级任务；校验只要求 parent
    /// 存在且无环（新 parent 不能是本任务自身或其后代）。
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub sub_order: i64,
    /// 排期只是 `todo` 上的属性，不单独设 `scheduled` 状态。
    #[serde(default)]
    pub scheduled_at: Option<i64>,
    /// 绑定的 workflow 名：派发时直接跑该 workflow（不走 manager 派发）。
    /// 旧落盘文件无此字段 → `None`。为空/空白视为未绑定。
    /// 若未显式绑定但 `task_type` 有默认 workflow，则按类型推导。
    #[serde(default)]
    pub workflow: Option<String>,
    /// 规划判定：是否仍需继续拆分。与"实际有无子任务"解耦——删掉子任务不丢规划意图。
    #[serde(default)]
    pub needs_split: bool,
    /// 大纲文档路径（项目相对），仅在根任务写入；子孙通过祖先链解析。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outline_path: Option<String>,
    /// 学习任务发布后的文档路径（项目相对），如 docs/learn/<slug>.md。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_path: Option<String>,
    /// 任务声明涉及的文件/目录前缀（相对项目根），用于派发时的文件
    /// 范围互斥（见 [`path_running_conflict`] / [`family_running_conflict`]）。
    /// 空 = 未声明，无法证明不冲突 —— 同族任务此时退回整棵树串行。
    /// **想让同族任务并行，就必须两边都声明且不重叠。**
    /// 旧落盘文件无此字段 → 空。
    #[serde(default)]
    pub paths: Vec<String>,
    /// 任务产物允许写入的项目相对前缀。三态用于兼容旧任务：
    /// `None` = 未启用硬边界；`Some([])` = 明确只读；非空 = 只允许
    /// 写入这些前缀。不能复用 `paths`，后者经常是只读源码输入。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_paths: Option<Vec<String>>,
    /// 依赖的任务 id：全部进入终态（done/cancelled）后本任务才可派发。
    /// 空 = 无依赖 → 与同族兄弟**并行**（v2 语义；此前同族一律串行）。
    ///
    /// 顺序约束一律靠这个字段显式表达，不再靠"同一棵树"隐式推断——
    /// 「先写测试再实现」这种真依赖必须写出来，拆分 workflow 的产出
    /// 里 `dependencies` 字段过去被静默丢弃，现在收编进这里。
    ///
    /// `cancelled` 依赖视作已满足（不会再产出），否则一个取消的上游
    /// 会把整条下游永久锁死、只能手改 JSON 落盘文件才能解开。
    #[serde(
        default,
        alias = "deps",
        alias = "depends",
        alias = "dependencies",
        alias = "blocked_by",
        alias = "after"
    )]
    pub depends_on: Vec<String>,
    /// **待派发**：用户/scheduler 派过它，但被依赖闸或文件冲突挡下了
    /// （409）。scheduler 每 5s 重试这些任务，一旦闸放开就自动开跑。
    ///
    /// 为什么需要这个标记而不是"扫所有 todo 自动派发"：导入即进 todo，
    /// 但**是否执行由用户拍板**（看板的既有约定）。没有它，「派发全部」
    /// 之后被依赖挡下的下游任务会永远躺在 todo 里等用户再点一次——
    /// 依赖功能就等于半残。有了它，语义是"用户已经表达过要跑这个任务，
    /// 只是当时还不能跑"。
    #[serde(default)]
    pub dispatch_pending: bool,
    /// 是否在**独立 git worktree** 里执行（Phase 2 隔离）。
    /// `None` = 跟随 `task_type` 的默认（见 `TaskTypeRegistry::isolated_default`）。
    ///
    /// 隔离任务的会话 cwd 是它自己的工作树，因此**无论 paths 是否重叠都能
    /// 并行**——它们物理上写的是不同的文件。代价是完成后要合并回 base，
    /// 冲突要人处置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolated: Option<bool>,
    /// 已建好的隔离工作树信息（派发时写入，合并/清理后清空）。
    /// `None` = 该任务当前没有工作树（非隔离，或已归档）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<latte_agent_core::task_worktree::TaskWorktreeInfo>,
    #[serde(default)]
    pub runs: Vec<TaskRun>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub history: Vec<HistoryEntry>,
}

fn default_priority() -> i64 {
    3
}

impl Task {
    /// 状态合法性校验：只校验是否已知状态；手动改状态不做严格流转白
    /// 名单（放宽），但任何 state 变化必须记 history（见 [`Task::set_state`]）。
    pub fn is_known_state(state: &str) -> bool {
        STATES.contains(&state)
    }

    /// 切状态并记 history（from=旧状态）。状态未变化时什么都不做。
    pub fn set_state(&mut self, to: &str, actor: &str, note: Option<String>, now: i64) {
        if self.state == to {
            return;
        }
        let from = std::mem::replace(&mut self.state, to.to_string());
        self.history.push(HistoryEntry {
            at: now,
            from: Some(from),
            to: to.to_string(),
            actor: actor.to_string(),
            note,
        });
        self.updated_at = now;
    }

    /// 记一条不改变状态的 history（如排期变更、派发失败备注）。
    pub fn push_note(&mut self, actor: &str, note: String, now: i64) {
        self.history.push(HistoryEntry {
            at: now,
            from: None,
            to: self.state.clone(),
            actor: actor.to_string(),
            note: Some(note),
        });
        self.updated_at = now;
    }

    /// 当前状态可用的"下一步动作"（§2.1），给 UI 渲染动作区用。
    pub fn effective_actions(&self) -> Vec<&'static str> {
        match self.state.as_str() {
            "backlog" => vec!["to_todo", "edit", "cancel"],
            "todo" if self.scheduled_at.is_some() => {
                vec!["dispatch", "reschedule", "unschedule", "to_backlog"]
            }
            "todo" => vec!["dispatch", "schedule", "to_backlog"],
            "in_progress" => vec!["view_session", "resume", "abort"],
            "human_review" => vec!["view_session", "approve", "rework"],
            "rework" => vec!["dispatch", "edit"],
            "merging" => vec!["view_session", "mark_done"],
            "done" | "cancelled" => vec!["reopen"],
            _ => vec![],
        }
    }
}

/// 看板元信息（`board.json`）。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BoardMeta {
    pub schema: i64,
    pub project: String,
    pub id_prefix: String,
    pub next_seq: i64,
    pub states: Vec<String>,
    pub active_states: Vec<String>,
    pub terminal_states: Vec<String>,
}

impl BoardMeta {
    /// 默认值（§3.1）：id_prefix "LAT"，project 取 cwd 目录名。
    fn default_for(project: String) -> Self {
        Self {
            schema: SCHEMA,
            project,
            id_prefix: DEFAULT_ID_PREFIX.to_string(),
            next_seq: FIRST_SEQ,
            states: STATES.iter().map(|s| s.to_string()).collect(),
            active_states: ACTIVE_STATES.iter().map(|s| s.to_string()).collect(),
            terminal_states: TERMINAL_STATES.iter().map(|s| s.to_string()).collect(),
        }
    }
}

/// 列表/详情返回视图：Task + 子任务聚合 + 当前可用动作。
#[derive(Serialize, Clone, Debug)]
pub struct TaskView {
    #[serde(flatten)]
    pub task: Task,
    /// 派发时实际生效的 workflow（显式 workflow 优先，否则按 task_type 默认推导；None=走 manager）。
    pub effective_workflow: Option<String>,
    /// 生效的大纲路径：自身 outline_path 优先，否则沿 parent_id 祖先链向上找。
    ///
    /// 拆分只给根任务记大纲，子孙全是 None；读模型在此一次性解析好，
    /// 前端/API 便不必各自实现（且容易漏掉多层嵌套的）祖先查找。
    pub effective_outline_path: Option<String>,
    /// 后代任务总数（整棵子树递归统计，非仅直接子任务；无后代恒 0）。
    pub sub_total: usize,
    /// 后代中已终态（done/cancelled）的数量。
    pub sub_done: usize,
    /// 后代各状态计数（后代聚合）。
    pub sub_state_counts: BTreeMap<String, usize>,
    /// 未满足的依赖 id（按声明顺序）。非空 = 现在派发必然 409，前端
    /// 据此把「派发」按钮置灰并显示"等待 X"。
    pub blocked_by: Vec<String>,
    /// **生效**的隔离设置（任务声明优先，否则按 task_type 默认）。
    /// 前端用它显示 🌿 徽标，用户不必去翻类型注册表才知道会不会开树。
    pub isolated_effective: bool,
    pub actions: Vec<&'static str>,
}

// ─── TaskStore ────────────────────────────────────────────────────

/// 目录扫描 + 内存索引 + 原子写 + `next_seq` 分配（跨进程互斥）。
/// 所有写操作：先改内存，再原子写文件（`<file>.tmp` 后 rename）。
pub struct TaskStore {
    dir: PathBuf,
    meta: BoardMeta,
    tasks: HashMap<String, Task>,
    /// 进行中的 workflow run 的取消旗标（纯内存态，不落盘）：dispatch
    /// 绑定 workflow 的任务时登记，run 结束或 abort 时清除。abort_task
    /// 置位后 `run_workflow` 在下一个 step/speaker 边界退出。
    workflow_cancels: HashMap<String, Arc<AtomicBool>>,
    /// Notion 同步的 dirty 集合：每次 persist 末尾 mark 任务 id（写内存
    /// + 落盘标记 `.latte/.tasks-dirty/<id>`），notion_sync 后台定时任务
    /// 取走并 PUT，成功删盘标记。重启/离线由盘标记兜底恢复，不漏推。
    /// 详见 `crate::notion_sync`。
    notion_dirty: crate::notion_sync::DirtySet,
    /// 本次导入事务已发布的大纲文档 + 撤销信息（纯内存态，不落盘）。
    ///
    /// 为什么需要：`docs/outlines/<slug>.md` 是导入唯一落在任务文件之外、
    /// 事务边界管不到的产物。大纲在 `import_tasks_into_inner` 里就发布了，
    /// 而后续（todo 状态落盘、plan marker）仍可能失败回滚任务——不记下这份
    /// 文档，回滚后就会留下没有任何任务指向的孤儿大纲。成功提交时清空，
    /// 否则下一次失败的导入会拿旧记录去删上一份文档。
    import_published_outline: Option<PublishedOutline>,
    import_journal: Option<Journal>,
    /// 本次导入改写过的**已存在**任务的 `(id, 导入前 outline_path)`。
    ///
    /// 为什么单独记：拆分时大纲挂在"被拆的那个大任务"上，它比本次导入更早
    /// 存在，不在 `rollback_import` 的 seq 区间里——只靠 seq 回滚，它的
    /// `<id>.json` 会一直指向一份已被删掉的文档（重启后板上是个打不开的
    /// 大纲链接）。必须在改动任何任务之前记下来，回滚时原地还原。
    import_outline_owners: Vec<(String, Option<String>)>,
    /// 本次导入**重写**过的既有大纲文档（往父节点下插入子任务锚点）。
    ///
    /// 与 [`PublishedOutline`] 分开记：那份是"这次导入新发布的文档"（回滚 =
    /// 删掉/还原上一轮内容），这份是"本来就在的文档、这次往里插了锚点"（回滚 =
    /// 把原文逐字节写回）。两者可能指向**同一个文件**（拆分时父任务的大纲恰好
    /// 就是本轮定稿发布的那份），所以回滚顺序必须是"先撤插入、再撤发布"，
    /// 见 `rollback_import`。
    import_modified_outline: Option<ModifiedOutline>,
}

/// 导入期发布的大纲文档的撤销信息。
struct PublishedOutline {
    path: PathBuf,
    /// 发布前同名文档的原文；`None` = 发布前不存在（回滚时删掉即可）。
    previous: Option<String>,
}

/// 导入期重写过的既有大纲文档的撤销信息。
struct ModifiedOutline {
    path: PathBuf,
    /// 改写前的全文（原样字节，回滚直接写回）。
    previous: String,
}

/// 导入事务开始前的内存快照。导入只会新增任务并推进 `next_seq`，但保存
/// 任一任务、board 元数据或 plan marker 失败时，仍需把三者一起恢复。
struct ImportSnapshot {
    meta: BoardMeta,
    tasks: HashMap<String, Task>,
    notion_dirty: crate::notion_sync::DirtySet,
}

/// Empty sessions denote a global import, as does the legacy "imported"
/// file. Only independently verified proposals can share a role-local ID.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct PlanImportMarker {
    plan_id: String,
    sessions: Vec<String>,
}

impl PlanImportMarker {
    fn global(plan_id: &str) -> Self {
        Self { plan_id: plan_id.into(), sessions: Vec::new() }
    }
}

struct AllocationGuard(std::fs::File);

impl Drop for AllocationGuard {
    fn drop(&mut self) {
        // A forked child may still hold a duplicate file descriptor.
        if let Err(error) = self.0.unlock() {
            eprintln!("[tasks] could not unlock task allocator: {error}");
        }
    }
}

impl TaskStore {
    // Keep the lock file in place: unlinking it while held would allow a
    // second process to lock a different inode. Drop releases the OS lock.
    fn lock_allocator(cwd: &Path) -> std::io::Result<AllocationGuard> {
        let dir = cwd.join(".latte/tasks");
        std::fs::create_dir_all(&dir)?;
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true)
            .open(dir.join(".allocator.lock"))?;
        file.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => std::io::Error::new(
                std::io::ErrorKind::WouldBlock, "其他进程正在创建或导入任务，请稍后重试",
            ),
            std::fs::TryLockError::Error(error) => error,
        })?;
        let guard = AllocationGuard(file);
        import_journal::recover(cwd).map_err(|e| std::io::Error::other(format!("恢复中断的任务导入失败：{e}")))?;
        Ok(guard)
    }

    // Refresh before taking the rollback snapshot. Otherwise a failed import
    // could delete IDs committed by a CLI since this server loaded the board.
    fn begin_allocation(&mut self) -> Result<AllocationGuard, String> {
        let lock = Self::lock_allocator(self.project_root()).map_err(|e| e.to_string())?;
        self.import_journal = None;
        let raw = std::fs::read(self.dir.join("board.json")).map_err(|e| format!("读取 board.json 失败：{e}"))?;
        let disk: BoardMeta = serde_json::from_slice(&raw).map_err(|e| format!("解析 board.json 失败：{e}"))?;
        if disk.id_prefix != self.meta.id_prefix || disk.next_seq < self.meta.next_seq {
            return Err("磁盘上的看板编号已更改，请重新载入看板".into());
        }
        if disk.next_seq > self.meta.next_seq {
            let fresh = Self::load_locked(self.project_root()).map_err(|e| e.to_string())?;
            self.meta = fresh.meta;
            for id in fresh.notion_dirty.snapshot() {
                self.notion_dirty.restore_id(id);
            }
            // Keep active workflows and in-memory edits on existing cards.
            for (id, task) in fresh.tasks {
                self.tasks.entry(id).or_insert(task);
            }
        }
        Ok(lock)
    }

    /// 加载 `<cwd>/.latte/tasks/`：目录不存在则创建；`board.json`
    /// 缺失时按默认值新建（project 取 cwd 目录名）。
    pub fn load(cwd: &Path) -> std::io::Result<Self> {
        let _lock = Self::lock_allocator(cwd)?;
        Self::load_locked(cwd)
    }

    fn load_locked(cwd: &Path) -> std::io::Result<Self> {
        let dir = cwd.join(".latte").join("tasks");
        std::fs::create_dir_all(&dir)?;

        let meta_path = dir.join("board.json");
        let meta = match std::fs::read_to_string(&meta_path) {
            Ok(raw) => serde_json::from_str::<BoardMeta>(&raw)
                .unwrap_or_else(|_| BoardMeta::default_for(project_name(cwd))),
            Err(_) => {
                let m = BoardMeta::default_for(project_name(cwd));
                // 落一份默认 board.json（失败不阻塞启动）。
                let _ = write_atomic_json(&meta_path, &m);
                m
            }
        };

        let mut tasks = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                let path = e.path();
                if path.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                if path.file_name().and_then(|s| s.to_str()) == Some("board.json") {
                    continue;
                }
                if let Ok(raw) = std::fs::read_to_string(&path) {
                    match serde_json::from_str::<Task>(&raw) {
                        Ok(t) => {
                            tasks.insert(t.id.clone(), t);
                        }
                        // 解析失败原来是静默 `continue`：手写或外部工具
                        // 生成的任务文件少一个必填字段（`note` /
                        // `created_at` / `updated_at` 都没有 serde
                        // default），就毫无提示地**不出现在看板里**。
                        // 实测踩过：造的两个任务文件一直不显示，查到
                        // 这里才发现被吞了。
                        Err(e) => {
                            eprintln!("[tasks] 跳过无法解析的任务文件 {}: {e}", path.display());
                        }
                    }
                }
            }
        }
        // next_seq 对账：board.json 丢失/损坏回默认，或上次 save_meta 失败，
        // next_seq 都可能小于已存在任务的最大 seq——不纠正的话下一个 create
        // 会分配出已有 id，`save_task` 直接覆盖旧任务文件（静默丢任务）。
        // 这里取所有 `{id_prefix}-{seq}` 任务 id 的最大 seq，强制
        // next_seq ≥ max+1。
        let prefix_dash = format!("{}-", meta.id_prefix);
        let max_seq = tasks
            .keys()
            .filter_map(|id| {
                id.strip_prefix(&prefix_dash)
                    .and_then(|rest| rest.parse::<i64>().ok())
            })
            .max();
        let mut meta = meta;
        if let Some(max_seq) = max_seq {
            let floor = max_seq + 1;
            if meta.next_seq < floor {
                eprintln!(
                    "[tasks] next_seq {} < 已用最大 seq+1={floor}，对账修正",
                    meta.next_seq
                );
                meta.next_seq = floor;
            }
        }
        // 兜底：board.json 损坏/缺失时把修正后的 meta 回写（原子写），
        // 避免每次启动都靠内存对账兜同一份坏盘。
        if meta_path.exists() {
            // 文件在但 next_seq 被对账抬过 → 盘上是坏的，回写修正值。
            if meta.next_seq
                > serde_json::from_str::<BoardMeta>(
                    &std::fs::read_to_string(&meta_path).unwrap_or_default(),
                )
                .map(|m| m.next_seq)
                .unwrap_or(0)
            {
                let _ = write_atomic_json(&meta_path, &meta);
            }
        } else {
            let _ = write_atomic_json(&meta_path, &meta);
        }
        Ok(Self {
            dir,
            meta,
            tasks,
            workflow_cancels: HashMap::new(),
            notion_dirty: {
                // 重启/离线后从 `.latte/.tasks-dirty/` 重建内存 dirty 集合：
                // 上次进程没推出去的标记落盘还在，恢复后继续推 Notion。
                let mut s = crate::notion_sync::DirtySet::default();
                for id in crate::notion_sync::load_dirty_from_disk(cwd) {
                    s.restore_id(id);
                }
                s
            },
            import_published_outline: None,
            import_journal: None,
            import_outline_owners: Vec::new(),
            import_modified_outline: None,
        })
    }

    /// 项目根（dirty 标记目录 `.latte/.tasks-dirty/` 所在）：
    /// 每个计划编号保存一份导入记录。旧版标记和无归属的导入按编号全局判重。
    pub(crate) fn imported_plans_dir(&self) -> std::path::PathBuf {
        self.dir.join("imported-plans")
    }

    fn imported_plan_marker(&self, plan_id: &str) -> Result<PathBuf, String> {
        let mut components = Path::new(plan_id).components();
        match (components.next(), components.next()) {
            (Some(std::path::Component::Normal(name)), None) if name.to_str() == Some(plan_id) => {
                Ok(self.imported_plans_dir().join(name))
            }
            _ => Err(format!("plan_id {plan_id:?} 不是安全的文件名")),
        }
    }

    /// 至少一个会话已导入该编号（落盘标记存在）。跨重启稳定——服务
    /// 进程死了 marker 也仍在，下次重启起来仍然判重。非法 plan_id
    /// 不参与路径拼接，后续提交阶段会返回明确的 400。
    pub fn plan_already_imported(&self, plan_id: &str) -> bool {
        self.imported_plan_marker(plan_id)
            .is_ok_and(|path| path.is_file())
    }

    fn read_import_marker(&self, id: &str) -> Result<Option<PlanImportMarker>, ApiError> {
        let path = self.imported_plan_marker(id).map_err(ApiError::bad_request)?;
        match std::fs::read(path) {
            // Unattributed records still prevent duplicate imports, but cannot
            // prove that any specific session's proposal was approved.
            Ok(raw) => Ok(Some(serde_json::from_slice::<PlanImportMarker>(&raw).ok()
                .filter(|m| m.plan_id == id)
                .unwrap_or_else(|| PlanImportMarker::global(id)))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(ApiError::internal(format!("读取计划导入标记失败：{e}"))),
        }
    }

    // Called under the board write lock, before any task or outline changes.
    fn next_import_marker(
        &self,
        id: &str,
        requested: Option<&str>,
        verified: Option<&str>,
    ) -> Result<PlanImportMarker, ApiError> {
        let mut marker = match self.read_import_marker(id)? {
            None => PlanImportMarker::global(id),
            Some(m) if requested.is_some_and(|sid| m.sessions.iter().any(|s| s == sid)) => {
                return Err(already_imported());
            }
            Some(m) if !m.sessions.is_empty() && verified.is_some() => m,
            Some(_) => return Err(ApiError {
                status: 409,
                message: format!("plan {id:?} 已导入或无法区分原会话（重复导入防护）"),
            }),
        };
        if let Some(sid) = verified {
            marker.sessions.push(sid.into());
        }
        Ok(marker)
    }

    fn mark_plan_imported(&self, record: &PlanImportMarker) -> Result<(), String> {
        let marker = self.imported_plan_marker(&record.plan_id)?;
        let dir = self.imported_plans_dir();
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(&dir)?;
            // Persist the imported-plans directory itself before publication.
            import_journal::sync_dir(&self.dir)?;
            // A deterministic .tmp extension could itself be another plan ID.
            let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
            serde_json::to_writer(tmp.as_file_mut(), record)?;
            tmp.as_file().sync_all()?;
            tmp.persist(&marker).map_err(|e| e.error)?;
            Ok(())
        };
        write().map_err(|e| format!("write plan-import marker {}: {e}", marker.display()))
    }

    fn import_snapshot(&self) -> ImportSnapshot {
        ImportSnapshot {
            meta: self.meta.clone(),
            tasks: self.tasks.clone(),
            notion_dirty: self.notion_dirty.clone(),
        }
    }

    /// 撤销一次失败导入产生的任务文件、next_seq 与 Notion dirty 标记。
    /// 所有清理项都会尝试；单项失败会汇总返回，避免第一个错误掩盖后续
    /// 残留。workflow cancel 不在快照内，因为导入路径不会修改它。
    fn rollback_import(&mut self, snapshot: ImportSnapshot) -> Result<(), String> {
        let start = snapshot.meta.next_seq;
        let end = self.meta.next_seq.max(start);
        let prefix = snapshot.meta.id_prefix.clone();
        let mut errors = Vec::new();

        for seq in start..end {
            let id = format!("{prefix}-{seq}");
            let path = self.dir.join(format!("{id}.json"));
            if let Some(previous) = snapshot.tasks.get(&id) {
                if let Err(error) = self.write_board_file(&path, previous) {
                    errors.push(format!("restore {}: {error}", path.display()));
                }
            } else if let Err(error) = std::fs::remove_file(&path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    errors.push(format!("remove {}: {error}", path.display()));
                }
            }

            let tmp = path.with_extension("json.tmp");
            if tmp.is_file() {
                if let Err(error) = std::fs::remove_file(&tmp) {
                    errors.push(format!("remove {}: {error}", tmp.display()));
                }
            }
            if !snapshot.notion_dirty.contains_after_take(&id) {
                crate::notion_sync::clear_dirty_on_disk(self.project_root(), &id);
            }
        }

        if let Err(error) = self.write_board_file(&self.dir.join("board.json"), &snapshot.meta) {
            errors.push(format!("restore board.json: {error}"));
        }
        // 顺序不能反：插入子任务锚点发生在"发布"之后，撤销必须逆序——先按插入
        // 前的原文写回，再撤发布（删掉 / 还原上一轮内容）。反过来时那次写回会
        // 把已发布的内容留在一个本该被删掉的路径上，回滚就成了假动作。
        if let Some(modified) = self.import_modified_outline.take() {
            if let Err(error) = import_journal::atomic(&modified.path, modified.previous.as_bytes()) {
                errors.push(format!(
                    "restore outline {}: {error}",
                    modified.path.display()
                ));
            }
        }
        // 大纲文档是导入唯一落在任务文件之外的产物：回滚时必须一起撤掉，
        // 否则板上一条任务都没有、`docs/outlines/` 里却躺着一份指向不存在
        // 任务的终稿。发布前就有同名文档时按原文还原（那是上一轮的成果，
        // 不能被这次失败的导入连坐删除）。
        if let Some(published) = self.import_published_outline.take() {
            let result = match &published.previous {
                Some(previous) => import_journal::atomic(&published.path, previous.as_bytes()),
                None => match std::fs::remove_file(&published.path) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                    _ => Ok(()),
                },
            };
            if let Err(error) = result {
                errors.push(format!(
                    "restore outline {}: {error}",
                    published.path.display()
                ));
            }
        }
        self.meta = snapshot.meta;
        self.tasks = snapshot.tasks;
        self.notion_dirty = snapshot.notion_dirty;

        // 已存在的挂载任务（拆分前就有的大任务）不在上面的 seq 区间里：它的
        // `outline_path` 被本次导入改写并向盘落过，必须按快照值原地还原**并
        // 重写盘**，否则重启后板上留着一个指向已删除文档的悬空链接。放在恢复
        // `self.tasks` 之后：本次新建的任务此刻已不在索引里，自然跳过（它们的
        // 文件上面已删掉）。
        for (id, previous) in std::mem::take(&mut self.import_outline_owners) {
            let Some(task) = self.tasks.get_mut(&id) else {
                continue;
            };
            task.outline_path = previous;
            if !self.notion_dirty.contains_after_take(&id) {
                crate::notion_sync::clear_dirty_on_disk(self.project_root(), &id);
            }
            let restored = self.tasks.get(&id).cloned().expect("上面刚改");
            // 用 `save_task` 而不是 `persist`：回滚是把状态退回导入前，不需要
            // 向 Notion 推一遍（推了等于把"没发生过的变更"发出去）。
            if let Err(error) = self.save_task(&restored) {
                errors.push(format!("restore {id} outline_path: {error}"));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("；"))
        }
    }

    pub(crate) fn project_root(&self) -> &Path {
        self.dir
            .parent()
            .and_then(|p| p.parent())
            .unwrap_or(std::path::Path::new("."))
    }

    pub fn meta(&self) -> &BoardMeta {
        &self.meta
    }

    pub fn get(&self, id: &str) -> Option<&Task> {
        self.tasks.get(id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Task> {
        self.tasks.get_mut(id)
    }
    /// 测试用：直接塞一个 task 进内存索引（不走 create 的 next_seq/落盘）。
    /// 给反查类/取消旗标类测试造状态用。
    #[cfg(test)]
    pub(crate) fn insert_task_for_test(&mut self, task: Task) {
        self.tasks.insert(task.id.clone(), task);
    }

    /// 全量列表（按 created_at 再按 id 排序，稳定输出）。
    pub fn list(&self) -> Vec<Task> {
        let mut out: Vec<Task> = self.tasks.values().cloned().collect();
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        out
    }

    /// 某任务的子任务（按 sub_order 排序）。
    pub fn children_of(&self, id: &str) -> Vec<Task> {
        let mut out: Vec<Task> = self
            .tasks
            .values()
            .filter(|t| t.parent_id.as_deref() == Some(id))
            .cloned()
            .collect();
        out.sort_by(|a, b| a.sub_order.cmp(&b.sub_order).then(a.id.cmp(&b.id)));
        out
    }

    /// 沿 parent 链爬到根任务 id（无 parent 即自身）。visited 集合
    /// 兜底：既有数据异常成环时返回环入口，不死循环。
    pub fn root_of(&self, id: &str) -> String {
        let mut cur = id.to_string();
        let mut visited = std::collections::HashSet::new();
        visited.insert(cur.clone());
        while let Some(pid) = self.tasks.get(&cur).and_then(|t| t.parent_id.clone()) {
            if !visited.insert(pid.clone()) {
                break;
            }
            cur = pid;
        }
        cur
    }

    /// 全部后代 id（BFS：按层级再按 sub_order 展开，结果稳定）。
    /// visited 集合兜底防环。
    pub fn descendants_of(&self, id: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut visited = std::collections::HashSet::new();
        visited.insert(id.to_string());
        let mut queue: std::collections::VecDeque<String> =
            std::collections::VecDeque::from([id.to_string()]);
        while let Some(cur) = queue.pop_front() {
            for c in self.children_of(&cur) {
                if visited.insert(c.id.clone()) {
                    out.push(c.id.clone());
                    queue.push_back(c.id);
                }
            }
        }
        out
    }

    /// 无环校验：把 `child_id` 挂到 `parent_id` 下是否会成环——沿
    /// parent 链上爬，命中 `child_id` 即成环（新 parent 是本任务自身
    /// 或其后代）。visited 集合兜底：既有数据异常成环时终止上爬而不
    /// 死循环（此时放行，新边本身不加剧异常）。
    fn check_no_cycle(&self, child_id: &str, parent_id: &str) -> Result<(), String> {
        let mut visited = std::collections::HashSet::new();
        let mut cur = Some(parent_id.to_string());
        while let Some(pid) = cur {
            if pid == child_id {
                return Err(format!(
                    "parent_id {pid:?} 会形成环（是本任务自身或其后代）"
                ));
            }
            if !visited.insert(pid.clone()) {
                break;
            }
            cur = self.tasks.get(&pid).and_then(|t| t.parent_id.clone());
        }
        Ok(())
    }

    /// 到期排期任务：`state == "todo" && scheduled_at <= now`。
    pub fn due_task_ids(&self, now: i64) -> Vec<String> {
        let mut out: Vec<String> = self
            .tasks
            .values()
            .filter(|t| t.state == "todo" && t.scheduled_at.is_some_and(|s| s <= now))
            .map(|t| t.id.clone())
            .collect();
        out.sort();
        out
    }

    /// 新建任务：分配 id = `{id_prefix}-{next_seq}`（board.json 同样
    /// 原子写），记创建 history（actor 由调用方给：user / import /
    /// scheduler），原子写任务文件。
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        &mut self,
        title: &str,
        description: &str,
        priority: i64,
        labels: Vec<String>,
        task_type: Option<String>,
        parent_id: Option<String>,
        scheduled_at: Option<i64>,
        workflow: Option<String>,
        actor: &str,
    ) -> Result<Task, String> {
        let _lock = self.begin_allocation()?;
        self.create_locked(title, description, priority, labels, task_type, parent_id, scheduled_at, workflow, actor)
    }

    #[allow(clippy::too_many_arguments)]
    fn create_locked(
        &mut self,
        title: &str,
        description: &str,
        priority: i64,
        labels: Vec<String>,
        task_type: Option<String>,
        parent_id: Option<String>,
        scheduled_at: Option<i64>,
        workflow: Option<String>,
        actor: &str,
    ) -> Result<Task, String> {
        if title.trim().is_empty() {
            return Err("title 不能为空".into());
        }
        if !(1..=4).contains(&priority) {
            return Err(format!("priority 必须在 1-4 之间，收到 {priority}"));
        }
        // task_type 校验：为 Some 时必须在注册表已知（旧落盘 None 兼容）。
        let task_type = match task_type.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(tt) => {
                let cwd = self
                    .dir
                    .parent()
                    .and_then(|p| p.parent())
                    .unwrap_or(std::path::Path::new("."));
                let reg = crate::task_types::TaskTypeRegistry::load(cwd);
                if !reg.types.is_empty() && !reg.is_known(tt) {
                    return Err(format!("unknown task_type '{tt}'"));
                }
                Some(tt.to_string())
            }
        };
        // 父子规则（§3.3，任意深度任务树）：parent 必须存在且无环
        // （新 parent 链上爬不得回到新任务自身；新任务尚无后代，环
        // 只会来自异常数据，visited 集合兜底防死循环）。
        let id = format!("{}-{}", self.meta.id_prefix, self.meta.next_seq);
        let path = self.dir.join(format!("{id}.json"));
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("检查任务文件 {} 失败：{e}", path.display())),
            Ok(_) => return Err(format!("任务文件 {} 已存在，拒绝覆盖", path.display())),
        }
        if let Some(pid) = &parent_id {
            if !self.tasks.contains_key(pid) {
                return Err(format!("parent_id {pid:?} 不存在"));
            }
            self.check_no_cycle(&id, pid)?;
        }
        let now = now_ms();
        let sub_order = parent_id
            .as_ref()
            .map(|pid| {
                self.children_of(pid)
                    .iter()
                    .map(|t| t.sub_order)
                    .max()
                    .unwrap_or(-1)
                    + 1
            })
            .unwrap_or(0);
        let task = Task {
            schema: SCHEMA,
            id: id.clone(),
            title: title.trim().to_string(),
            description: description.to_string(),
            priority,
            state: "backlog".to_string(),
            labels,
            task_type,
            parent_id,
            sub_order,
            scheduled_at,
            workflow,
            needs_split: false,
            outline_path: None,
            doc_path: None,
            paths: vec![],
            artifact_paths: None,
            depends_on: vec![],
            dispatch_pending: false,
            isolated: None,
            worktree: None,
            runs: vec![],
            created_at: now,
            updated_at: now,
            history: vec![HistoryEntry {
                at: now,
                from: None,
                to: "backlog".to_string(),
                actor: actor.to_string(),
                note: Some("任务创建".to_string()),
            }],
        };
        // Don't expose the new ID in memory if either write fails. A failed
        // standalone create must not leave the allocator ahead of board.json.
        self.save_task(&task)?;
        self.meta.next_seq += 1;
        if let Err(error) = self.save_meta() {
            self.meta.next_seq -= 1;
            if let Err(cleanup) = std::fs::remove_file(&path) {
                return Err(format!("{error}；清理任务 {} 失败：{cleanup}", path.display()));
            }
            return Err(error);
        }
        self.tasks.insert(id.clone(), task.clone());
        let cwd = self.project_root().to_path_buf();
        self.notion_dirty.mark(&cwd, &id);
        Ok(task)
    }

    /// 把内存中的任务原子写回 `<id>.json`。
    ///
    /// **盘上的 `doc_path` 优先于内存**：`doc_path` 是 latte-agent-core 发布
    /// 学习文档时**不持 store 锁**直接写进同一个 JSON 的归属指针
    /// （`learn_doc::write_task_doc_path`）。内存里的 `Task` 是外部写之前建的，
    /// 字段仍是 `None`；照它序列化就会把盘上那个值抹掉，之后每个子任务的
    /// `parent_doc` 全部指空。所以"盘上有值、内存没有"时以盘为准，并把这个值
    /// 收进内存——否则下一次 persist 还要再靠盘救一遍。
    ///
    /// 只认这一个字段：其它字段仍以内存/调用方为准，外部改动不因为这一条
    /// 变成权威。
    pub fn save_task(&mut self, task: &Task) -> Result<(), String> {
        let path = self.dir.join(format!("{}.json", task.id));
        let mut adopted = None;
        if task.doc_path.is_none() {
            if let Some(on_disk) = external_doc_path(&path) {
                if let Some(cached) = self.tasks.get_mut(&task.id) {
                    cached.doc_path = Some(on_disk.clone());
                }
                let mut owned = task.clone();
                owned.doc_path = Some(on_disk);
                adopted = Some(owned);
            }
        }
        self.write_board_file(&path, adopted.as_ref().unwrap_or(task))
    }

    /// 回滚用：按快照把任务文件写回原文。
    ///
    /// 盘上内容**已经等于**快照时不写。为什么：那次失败的写盘根本可能没碰到
    /// 文件（`write_atomic_json` 是先写 `.tmp` 再 rename），硬写只会因为同一个
    /// 原因再失败一次，把"已整单回滚"报成"回滚失败"，真正的原因反而被埋掉。
    fn restore_task_file(&self, task: &Task) -> Result<(), String> {
        let path = self.dir.join(format!("{}.json", task.id));
        let target = serde_json::to_value(task).map_err(|e| format!("serialize {}: {e}", task.id))?;
        let unchanged = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .is_some_and(|on_disk| on_disk == target);
        if unchanged {
            return Ok(());
        }
        write_atomic_json(&path, task)
    }

    /// 内存里的 `id` 当前值落盘（配合 `get_mut` 原地改后用）。
    /// 同时把任务 id 推入 Notion 同步的 dirty 集合（内存 + 落盘标记
    /// 双写，重启/离线不漏推）。
    pub fn persist(&mut self, id: &str) -> Result<(), String> {
        // 先克隆再落盘：`save_task` 现在要 `&mut self`（它可能把盘上的
        // `doc_path` 收进内存），不能同时借出 `self.tasks` 里的那一份。
        let t = self
            .tasks
            .get(id)
            .cloned()
            .ok_or_else(|| format!("task {id:?} 不存在"))?;
        self.save_task(&t)?;
        let cwd = self.project_root().to_path_buf();
        self.notion_dirty.mark(&cwd, id);
        Ok(())
    }

    /// 手动把任务 id 标记为待同步（`create` / `delete` 路径不走
    /// `persist`，需要调用方显式标 dirty）。`delete` 路径在
    /// `crate::api::delete_task` 处统一调。
    pub fn mark_notion_dirty(&mut self, id: &str) {
        let cwd = self.project_root().to_path_buf();
        self.notion_dirty.mark(&cwd, id);
    }

    /// 取出当前 dirty 集合（清空），返回 id 列表。
    pub fn take_notion_dirty(&mut self) -> Vec<String> {
        self.notion_dirty.take_dirty()
    }

    /// 当前 dirty 数量（用于监控/测试）。
    pub fn notion_dirty_count(&self) -> usize {
        self.notion_dirty.dirty_count()
    }
    /// sync_once 期间的 take → 用户 mark → 清盘这一 race 防护：take
    /// 后某 id 是否仍在内存 dirty 集合里（被重新 mark 过）。sync 据此
    /// 决定是否跳过 `clear_dirty_on_disk`，避免把新 mark 静默吃掉。
    pub fn notion_dirty_contains(&self, id: &str) -> bool {
        self.notion_dirty.contains_after_take(id)
    }

    fn write_board_file<T: Serialize>(&self, path: &Path, value: &T) -> Result<(), String> {
        if self.import_journal.is_none() {
            return write_atomic_json(path, value);
        }
        let data = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
        import_journal::atomic(path, &data).map_err(|e| format!("write {}: {e}", path.display()))
    }

    fn save_meta(&self) -> Result<(), String> {
        self.write_board_file(&self.dir.join("board.json"), &self.meta)
    }

    /// 删除：文件移入 `archive/` 子目录并从内存移除。
    pub fn delete(&mut self, id: &str) -> Result<(), String> {
        if self.tasks.remove(id).is_none() {
            return Err(format!("task {id:?} 不存在"));
        }
        let src = self.dir.join(format!("{id}.json"));
        if src.exists() {
            let archive = self.dir.join("archive");
            std::fs::create_dir_all(&archive)
                .map_err(|e| format!("create {}: {e}", archive.display()))?;
            let dst = archive.join(format!("{id}.json"));
            std::fs::rename(&src, &dst).map_err(|e| format!("archive {}: {e}", src.display()))?;
        }
        Ok(())
    }

    /// 登记一个进行中 workflow run 的取消旗标（dispatch 绑定
    /// workflow 的任务时调用）。
    pub fn register_workflow_cancel(&mut self, id: &str, flag: Arc<AtomicBool>) {
        self.workflow_cancels.insert(id.to_string(), flag);
    }

    /// 取出并移除某任务的 workflow 取消旗标（abort / run 结束清理）。
    /// `None` = 该任务当前没有进行中的 workflow run。
    pub fn take_workflow_cancel(&mut self, id: &str) -> Option<Arc<AtomicBool>> {
        self.workflow_cancels.remove(id)
    }
    /// 翻转某任务 workflow 取消旗标（**不**移除）——给 chat_abort 等
    /// 「连带取消」场景用：多个取消路径可能并发触发（abort_task 也可能
    /// 在另一线程走 take 路径），把旗标从 map 里拿走会让另一边误判
    /// 已取消。旗标本身是 `Arc<AtomicBool>`，原地翻 + 留着即可。
    pub fn flip_workflow_cancel(&mut self, id: &str) -> bool {
        if let Some(flag) = self.workflow_cancels.get(id) {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            true
        } else {
            false
        }
    }
    /// 反查 session_id → 当前持有它的任务 id（仅看 in_progress 且最新
    /// run 未结束的）。chat_abort / delete_session 用：连带取消该任务
    /// 的 workflow 取消旗标。多个任务可能在历史里用过同一 session
    /// （轮转 token + 重派），但只有当下还在跑的那条算。
    pub fn task_owning_active_session(&self, session_id: &str) -> Option<String> {
        for t in self.tasks.values() {
            if t.state != "in_progress" {
                continue;
            }
            if let Some(last) = t.runs.last() {
                if last.session_id == session_id && last.ended_at.is_none() {
                    return Some(t.id.clone());
                }
            }
        }
        None
    }

    /// 给已有任务设置 parent 时的校验（v1 的 update 不改 parent，仅
    /// 备后续用）：parent 必须存在，且无环（新 parent 不能是本任务
    /// 自身或其后代）。任意深度任务树允许带着子树整体移动。
    pub fn validate_reparent(&self, id: &str, parent_id: &str) -> Result<(), String> {
        if !self.tasks.contains_key(parent_id) {
            return Err(format!("parent_id {parent_id:?} 不存在"));
        }
        self.check_no_cycle(id, parent_id)
    }

    /// 依赖声明的归一化 + 校验（不落库，供 [`Self::set_depends_on`] 与
    /// 导入路径共用）。返回去重后的依赖 id 列表（保持首次出现顺序）。
    ///
    /// 拒绝四类声明，全部会导致永久卡死或语义混乱，宁可在入口报错：
    /// 1. 依赖自身；
    /// 2. 依赖不存在的任务（写错 id 会静默变成"无依赖"，正是 `paths`
    ///    踩过的坑——静默丢弃比报错难查得多）；
    /// 3. 依赖自己的祖先或后代：父子是**聚合**关系不是依赖关系，父任务
    ///    作为容器本来就要等子任务全完成，再加一条反向依赖就是死锁；
    /// 4. 成环（沿依赖边上溯回到自身）。
    pub fn normalize_depends_on(&self, id: &str, deps: Vec<String>) -> Result<Vec<String>, String> {
        let mut out: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for raw in deps {
            let dep = raw.trim().to_string();
            if dep.is_empty() {
                continue;
            }
            if dep == id {
                return Err(format!("任务 {id} 不能依赖自身"));
            }
            if !self.tasks.contains_key(&dep) {
                return Err(format!("依赖的任务 {dep:?} 不存在"));
            }
            if is_ancestor_of(self, &dep, id) || is_ancestor_of(self, id, &dep) {
                return Err(format!(
                    "{dep} 与 {id} 是父子/祖孙关系，不能声明为依赖（父任务作为容器本就等子任务完成）"
                ));
            }
            if self.dep_reaches(&dep, id) {
                return Err(format!("依赖 {dep} 会形成环（{dep} 直接或间接依赖 {id}）"));
            }
            if seen.insert(dep.clone()) {
                out.push(dep);
            }
        }
        Ok(out)
    }

    /// 沿依赖边（`depends_on`）从 `from` 出发能否到达 `target`。
    /// visited 集合兜底：既有数据异常成环时终止而不死循环。
    fn dep_reaches(&self, from: &str, target: &str) -> bool {
        let mut visited = std::collections::HashSet::new();
        let mut stack = vec![from.to_string()];
        while let Some(cur) = stack.pop() {
            if cur == target {
                return true;
            }
            if !visited.insert(cur.clone()) {
                continue;
            }
            if let Some(t) = self.tasks.get(&cur) {
                stack.extend(t.depends_on.iter().cloned());
            }
        }
        false
    }

    /// 校验 + 落库一份依赖声明（**整体替换**语义，空数组 = 清空）。
    pub fn set_depends_on(&mut self, id: &str, deps: Vec<String>) -> Result<(), String> {
        if !self.tasks.contains_key(id) {
            return Err(format!("task {id:?} 不存在"));
        }
        let deps = self.normalize_depends_on(id, deps)?;
        self.tasks.get_mut(id).expect("刚校验过存在").depends_on = deps;
        self.persist(id)
    }

    /// 未满足的依赖：返回 `(dep_id, dep_state)`，按声明顺序。空 = 就绪。
    ///
    /// 满足判据 = 依赖进入**终态**（`done` / `cancelled`）。用 `done`
    /// 而不是 `human_review` 是为了与 Phase 3 的 worktree 合并语义一致：
    /// 下游要在自己的树里看到上游的改动，上游就必须已经合回 base。
    /// 依赖任务已被删除 → 视作满足（不把下游永久锁死）。
    pub fn unsatisfied_deps(&self, id: &str) -> Vec<(String, String)> {
        let Some(t) = self.tasks.get(id) else {
            return Vec::new();
        };
        t.depends_on
            .iter()
            .filter_map(|dep| {
                let d = self.tasks.get(dep)?;
                if TERMINAL_STATES.contains(&d.state.as_str()) {
                    None
                } else {
                    Some((d.id.clone(), d.state.clone()))
                }
            })
            .collect()
    }

    /// 沿 parent_id 祖先链找最近的 outline_path。
    /// 防环：最多走 tasks.len() 跳——数据损坏成环时返回 None 而不是死循环。
    fn effective_outline_path(&self, task: &Task) -> Option<String> {
        let mut cur = task;
        let mut hops = 0usize;
        loop {
            if let Some(p) = &cur.outline_path {
                return Some(p.clone());
            }
            let parent = cur.parent_id.as_ref()?;
            if hops >= self.tasks.len() {
                return None;
            }
            cur = self.tasks.get(parent)?;
            hops += 1;
        }
    }

    /// 组装 TaskView（含后代聚合：sub_* 递归统计整棵子树的全部后代，
    /// 不只直接子任务）。
    pub fn view(&self, task: &Task) -> TaskView {
        let descendants = self.descendants_of(&task.id);
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut done = 0;
        for did in &descendants {
            let Some(c) = self.tasks.get(did) else {
                continue;
            };
            *counts.entry(c.state.clone()).or_insert(0) += 1;
            if TERMINAL_STATES.contains(&c.state.as_str()) {
                done += 1;
            }
        }
        // effective workflow 供前端直接展示（类型优先，与 redo 默认模式一致）
        let cwd = self
            .dir
            .parent()
            .and_then(|p| p.parent())
            .unwrap_or(std::path::Path::new("."));
        let reg = crate::task_types::TaskTypeRegistry::load(cwd);
        let effective = crate::task_types::effective_workflow_type_first(
            task.task_type.as_deref(),
            task.workflow.as_deref(),
            &reg,
        );
        TaskView {
            effective_workflow: effective,
            effective_outline_path: self.effective_outline_path(task),
            actions: task.effective_actions(),
            blocked_by: self
                .unsatisfied_deps(&task.id)
                .into_iter()
                .map(|(d, _)| d)
                .collect(),
            isolated_effective: task
                .isolated
                .unwrap_or_else(|| reg.isolated_default(task.task_type.as_deref())),
            task: task.clone(),
            sub_total: descendants.len(),
            sub_done: done,
            sub_state_counts: counts,
        }
    }
}

fn project_name(cwd: &Path) -> String {
    cwd.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("project")
        .to_string()
}

/// 盘上已存在、而 store 从没经手过的 `doc_path`（外部写者留下的归属指针）。
///
/// 只读这一个字段：文件不存在 / 不是合法 JSON / 值为空串都当没有——遇到
/// 坏文件时宁可照常写内存那份，也不能让一次落盘整个失败。
fn external_doc_path(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
    json.get("doc_path")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 原子写 JSON：先写 `<file>.tmp` 再 rename（同 ui-sessions 约定）。
fn write_atomic_json<T: Serialize>(path: &Path, v: &T) -> Result<(), String> {
    let data = serde_json::to_vec_pretty(v).map_err(|e| format!("serialize: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &data).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))?;
    Ok(())
}

// ─── 请求体 ───────────────────────────────────────────────────────

/// `POST /api/tasks` 请求体。
#[derive(Deserialize)]
pub struct CreateTaskRequest {
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// 缺省 3（普通）。
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub scheduled_at: Option<i64>,
    /// 业务类型：feature/bugfix/learn/research/docs/chore 等，须在
    /// `config/task_types.toml` 注册；未知类型 400（旧任务 None 兼容）。
    #[serde(default)]
    pub task_type: Option<String>,
    /// 绑定的 workflow 名（必须存在于 `.latte/workflows.d`，否则 400）。
    /// 为空时按 `task_type` 的默认 workflow 推导；两者都为空 → 走 manager。
    #[serde(default)]
    pub workflow: Option<String>,
    /// 任务涉及的文件/目录前缀（相对项目根）：与在跑任务重叠会被拒绝
    /// 派发。**同族任务想并行必须声明它**（见 [`family_running_conflict`]）。
    #[serde(
        default,
        alias = "involved_paths",
        alias = "involved_files",
        alias = "affected_paths",
        alias = "affected_files",
        alias = "file_paths",
        alias = "files"
    )]
    pub paths: Vec<String>,
    /// 任务产物写入边界。缺字段 = 兼容旧任务、不启用；空数组 = 明确只读；
    /// 非空数组 = 只允许写入这些项目相对前缀。
    #[serde(
        default,
        alias = "output_paths",
        alias = "write_paths",
        alias = "artifacts"
    )]
    pub artifact_paths: Option<Vec<String>>,
    /// 依赖的任务 id：全部 done 后才可派发。未知 id / 自依赖 / 父子
    /// 关系 / 成环一律 400（不静默丢弃）。
    #[serde(
        default,
        alias = "deps",
        alias = "depends",
        alias = "dependencies",
        alias = "blocked_by",
        alias = "after"
    )]
    pub depends_on: Vec<String>,
    /// 是否在独立 git worktree 里执行；缺省跟随 `task_type` 的默认。
    #[serde(default)]
    pub isolated: Option<bool>,
    /// 规划判定：是否仍需继续拆分。缺省 false（普通可执行任务）。
    /// 手工建的大任务必须能自己打这个标记，否则「拆分子任务」入口
    /// 只对 workflow 导入出来的任务可见。
    #[serde(default)]
    pub needs_split: bool,
}

/// `PATCH /api/tasks/:id` 请求体：全 Option，缺省字段不变。
#[derive(Deserialize)]
pub struct TaskPatch {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub state: Option<String>,
    /// 双层 Option：缺省 = 不变；`null` = 清除排期；数值 = 设定排期。
    #[serde(default)]
    pub scheduled_at: Option<Option<i64>>,
    #[serde(default)]
    pub labels: Option<Vec<String>>,
    /// 是否仍需继续拆分：缺省 = 不变；true/false = 直接设置。
    #[serde(default)]
    pub needs_split: Option<bool>,
    /// 业务类型：三态（缺省不变 / null 清空 / 字符串设置），未知类型 400。
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub task_type: Option<Option<String>>,
    /// 双层 Option：缺省 = 不变；`null` = 解绑 workflow；字符串 = 绑定。
    /// （plain `#[serde(default)]` 会把显式 `null` 折叠成"缺省"，
    /// 必须自定义 deserialize_with 才能区分三者。）
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub workflow: Option<Option<String>>,
    /// 任务涉及的文件/目录前缀：缺省 = 不变；数组 = 整体替换（空数组
    /// = 清空声明）。
    ///
    /// 原先 `paths` 只能在 create/import 时写入、事后无法修正——一旦
    /// 导入时字段名写错（实测：`involved_paths` 被 serde 静默丢弃），
    /// 26 个任务的范围声明就永久是空的，只能手改 JSON 落盘文件。
    #[serde(
        default,
        alias = "involved_paths",
        alias = "involved_files",
        alias = "affected_paths",
        alias = "affected_files",
        alias = "file_paths",
        alias = "files"
    )]
    pub paths: Option<Vec<String>>,
    /// 产物写入边界：缺省 = 不变；null = 关闭边界（兼容模式）；空数组 =
    /// 明确只读；非空数组 = 只允许这些项目相对前缀。
    #[serde(
        default,
        alias = "output_paths",
        alias = "write_paths",
        alias = "artifacts",
        deserialize_with = "deserialize_nullable"
    )]
    pub artifact_paths: Option<Option<Vec<String>>>,
    /// 依赖的任务 id：缺省 = 不变；数组 = 整体替换（空数组 = 清空）。
    /// 校验同 create（未知 id / 自依赖 / 父子关系 / 成环 → 400）。
    #[serde(
        default,
        alias = "deps",
        alias = "depends",
        alias = "dependencies",
        alias = "blocked_by",
        alias = "after"
    )]
    pub depends_on: Option<Vec<String>>,
    /// 隔离开关：缺省 = 不变；`null` = 跟随类型默认；`true`/`false` = 显式。
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub isolated: Option<Option<bool>>,
}

/// 双层 Option 字段的反序列化：键存在即 `Some(值或null)`，缺失时由
/// `#[serde(default)]` 给 `None`。
fn deserialize_nullable<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// `POST /api/tasks/import` 请求体。
#[derive(Deserialize, Clone)]
pub struct ImportTasksRequest {
    pub tasks: Vec<ImportTask>,
    /// 来源 plan 提案 id（PlanProposed 事件携带）。`Some` 时导入成功
    /// 即视为用户批准该任务清单：对应 session 的 plan 阶段门从
    /// `PendingApproval` 置为 `Approved`，解除实现类 delegate 拦截。
    #[serde(default)]
    pub plan_id: Option<String>,
    /// 父任务指定：拆分导入时全部任务作为该父任务的子任务创建（任意
    /// 深度任务树：父任务本身也可以是子任务，item 的 subtasks 也可
    /// 继续嵌套）。三态：非空串 = 显式指定；空串 = 显式「无父任务」
    /// （覆盖 session_id 解析，防止误挂）；缺省 = 按 session_id 查
    /// 拆分会话映射（refine 登记）。
    #[serde(default)]
    pub parent_id: Option<String>,
    /// 导入发起方 session：parent_id 缺省时用它查 `refine_parents`
    /// （看板「拆分子任务」创建的 session → 父任务）。
    #[serde(default)]
    pub session_id: Option<String>,
    /// 大纲草案路径（相对项目根）。缺省时若 `plan_id` 命中
    /// `.latte/outline-drafts/<plan_id>.md` 则自动取用——那是 workflow 提交
    /// plan 时落下的草案，导入时才有真实 id 可回填。
    #[serde(default)]
    pub outline_draft_path: Option<String>,
}

/// 导入的单个任务：除 `title` 外全部可选；`subtasks` 可任意深度嵌套。
#[derive(Deserialize, Clone)]
pub struct ImportTask {
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub task_type: Option<String>,
    #[serde(default)]
    pub workflow: Option<String>,
    /// 规划判定：是否仍需继续拆分（拆分 workflow 产出必填；手工导入缺省 false）。
    #[serde(default)]
    pub needs_split: bool,
    /// 大纲文档路径（仅根任务携带）。
    #[serde(default)]
    pub outline_path: Option<String>,
    /// 任务涉及的文件/目录前缀（相对项目根）：派发时与在跑任务范围
    /// 重叠会被拒绝（409）。空 = 未声明。
    ///
    /// `alias` 与 [`latte_agent_core::controller::PlanTask`] 保持一致：
    /// 模型写成 `involved_paths` 等同义名时不再静默丢整个数组。
    #[serde(
        default,
        alias = "involved_paths",
        alias = "involved_files",
        alias = "affected_paths",
        alias = "affected_files",
        alias = "file_paths",
        alias = "files"
    )]
    pub paths: Vec<String>,
    /// 任务产物写入边界。缺字段 = 旧式不受限；空数组 = 明确只读；
    /// 非空数组 = 只允许写入这些项目相对前缀。
    #[serde(
        default,
        alias = "output_paths",
        alias = "write_paths",
        alias = "artifacts"
    )]
    pub artifact_paths: Option<Vec<String>>,
    /// 依赖的任务：可写**已存在的任务 id**，也可写同一份清单里其他任务
    /// 的**标题**（拆分场景下新任务还没有 id）。解析在全部任务创建完成
    /// 后统一做（两趟），所以前向引用（依赖后面才出现的任务）同样有效。
    ///
    /// 解析不到 / 标题歧义 → 整单报错，绝不静默丢弃（`paths` 曾因静默
    /// 丢弃导致 26 个任务的范围声明永久为空）。
    #[serde(
        default,
        alias = "deps",
        alias = "depends",
        alias = "dependencies",
        alias = "blocked_by",
        alias = "after"
    )]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub subtasks: Vec<ImportTask>,
}

/// `POST /api/tasks/import` 响应：按创建顺序（父先于子）的任务 id。
/// 导入只进 todo，是否派发由用户在任务看板手动操作（不自动调度）。
#[derive(Serialize, Debug)]
pub struct ImportTasksResponse {
    pub created: Vec<String>,
}

/// `POST /api/tasks/:id/report` 请求体（manager 回报）。
#[derive(Deserialize)]
pub struct ReportTaskRequest {
    #[serde(default)]
    pub summary: String,
    /// `completed` / `aborted` / `failed` / `timeout`。
    pub result: String,
}

// ─── 协议无关 API（与 crate::api 同级） ───────────────────────────

fn map_store_err(e: String) -> ApiError {
    // store 错误统一当 400（参数/规则类）；持久化 IO 失败信息含
    // "write"/"rename"/"create" 等，归 500 更准，但为简单起见统一
    // 走 bad_request 之外的判断成本高于收益——IO 失败信息原样透出。
    if e.contains("不存在") {
        ApiError::not_found(e)
    } else {
        ApiError::bad_request(e)
    }
}

/// `GET /api/tasks` — 全量列表（含子任务聚合进度）。
pub fn list_tasks(b: &UiBackend) -> Vec<TaskView> {
    let store = b.tasks.read();
    store.list().iter().map(|t| store.view(t)).collect()
}

pub fn get_task(b: &UiBackend, id: &str) -> Result<TaskView, ApiError> {
    let store = b.tasks.read();
    let t = store
        .get(id)
        .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?;
    Ok(store.view(t))
}

pub fn create_task(b: &UiBackend, req: CreateTaskRequest) -> Result<TaskView, ApiError> {
    validate_task_type(&b.cwd, req.task_type.as_deref())?;
    validate_workflow_name(&b.cwd, req.workflow.as_deref())?;
    let artifact_paths = req
        .artifact_paths
        .clone()
        .map(normalize_artifact_paths)
        .transpose()
        .map_err(ApiError::bad_request)?;
    let mut store = b.tasks.write();
    let t = store
        .create(
            &req.title,
            &req.description,
            req.priority.unwrap_or(3),
            req.labels,
            req.task_type,
            req.parent_id,
            req.scheduled_at,
            req.workflow,
            "user",
        )
        .map_err(map_store_err)?;
    // paths / depends_on 在 create 之后单独落（create 的参数列表已经
    // too_many_arguments）。依赖非法时把刚建的任务删掉再报错，避免留
    // 下一个"用户以为没建成、实际躺在 backlog"的孤儿。
    let id = t.id.clone();
    let paths = normalize_paths(req.paths);
    if !paths.is_empty() {
        store.get_mut(&id).expect("刚创建").paths = paths;
        store.persist(&id).map_err(ApiError::internal)?;
    }
    if let Some(paths) = artifact_paths {
        store.get_mut(&id).expect("刚创建").artifact_paths = Some(paths);
        store.persist(&id).map_err(ApiError::internal)?;
    }
    if !req.depends_on.is_empty() {
        if let Err(e) = store.set_depends_on(&id, req.depends_on) {
            let _ = store.delete(&id);
            return Err(ApiError::bad_request(e));
        }
    }
    if req.isolated.is_some() {
        store.get_mut(&id).expect("刚创建").isolated = req.isolated;
        store.persist(&id).map_err(ApiError::internal)?;
    }
    // 与 import_one 同款：create 的参数列表已经 too_many_arguments，规划
    // 标记在创建后单独落。缺省 false 就不必多写一次盘。
    if req.needs_split {
        store.get_mut(&id).expect("刚创建").needs_split = true;
        store.persist(&id).map_err(ApiError::internal)?;
    }
    let t = store.get(&id).expect("刚创建").clone();
    Ok(store.view(&t))
}

/// paths 归一化：去空白、丢空串、去重（保持首次出现顺序）。派发时的
/// 范围互斥按前缀比较，空串会匹配一切，必须挡在入口。
fn normalize_paths(paths: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty() && seen.insert(p.clone()))
        .collect()
}

/// 产物范围比调度 `paths` 更严格：只接受项目相对前缀，拒绝根目录、
/// 绝对路径与 `..`。目标可以尚不存在，因为它描述的是待创建产物。
fn normalize_artifact_paths(paths: Vec<String>) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in paths {
        let normalized_separators = raw.trim().replace('\\', "/");
        let path = normalized_separators
            .trim_start_matches("./")
            .trim_end_matches('/');
        if path.is_empty() || path == "." {
            return Err("artifact_paths 不能包含空路径或项目根目录".into());
        }
        let parsed = std::path::Path::new(path);
        if parsed.is_absolute()
            || parsed.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            return Err(format!(
                "artifact_paths 只接受项目相对路径且不能包含 `..`：{raw:?}"
            ));
        }
        let normalized = path.replace('\\', "/");
        if seen.insert(normalized.clone()) {
            out.push(normalized);
        }
    }
    Ok(out)
}

/// 校验 workflow 名：`Some(name)` 时必须能在项目/全局
/// `workflows.d` 里找到，否则 400。
fn validate_task_type(cwd: &Path, tt: Option<&str>) -> Result<(), ApiError> {
    if let Some(name) = tt.map(str::trim).filter(|s| !s.is_empty()) {
        let reg = crate::task_types::TaskTypeRegistry::load(cwd);
        if !reg.is_known(name) {
            return Err(ApiError::bad_request(format!("unknown task_type '{name}'")));
        }
    }
    Ok(())
}

fn validate_workflow_name(cwd: &Path, name: Option<&str>) -> Result<(), ApiError> {
    if let Some(n) = name {
        if !crate::workflows::exists(cwd, n) {
            return Err(ApiError::bad_request(format!("unknown workflow '{n}'")));
        }
    }
    Ok(())
}

/// import item 的公共校验 + 字段解析（`import_one` 递归每层复用）：
/// title 去空白（空 → 报错）并截断到 80 字符；priority 必须在 1-4；
/// task_type / workflow 非空时必须已知。返回
/// (title, priority, task_type, workflow)。
///
/// workflow 引用必须存在：静默降级会让任务丢掉绑定的流程而无人
/// 察觉——拒绝并报错，让提交方（manager/用户）修正后重试。
/// 空串/空白 = 不绑定：plan 工具约定「没有贴合的必须留空」，产出
/// 就是 workflow: ""，不能当成 workflow 名去校验（实测现场：
/// 6 个任务全部 workflow:"" 导入被 400 整单拒绝）。
fn prepare_import_fields(
    cwd: &Path,
    item: &ImportTask,
) -> Result<(String, i64, Option<String>, Option<String>), String> {
    let title = item.title.trim();
    if title.is_empty() {
        return Err("title 不能为空".to_string());
    }
    // 标题上限 80 字符（截断而非报错）。
    let title: String = title.chars().take(80).collect();
    if let Some(p) = item.priority {
        if !(1..=4).contains(&p) {
            return Err(format!("priority 必须在 1-4 之间，收到 {p}"));
        }
    }
    let workflow = match item.workflow.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(wf) if !crate::workflows::exists(cwd, wf) => {
            return Err(format!("unknown workflow '{wf}'"));
        }
        Some(wf) => Some(wf.to_string()),
    };
    let task_type = match item.task_type.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(tt) => {
            let reg = crate::task_types::TaskTypeRegistry::load(cwd);
            if !reg.is_known(tt) {
                return Err(format!("unknown task_type '{tt}'"));
            }
            Some(tt.to_string())
        }
    };
    Ok((title, item.priority.unwrap_or(3), task_type, workflow))
}

/// 批量导入的纯内存 preflight。旧实现先创建全部任务、再解析标题依赖；
/// 悬空、歧义或环要到第二趟才报错，此时任务文件已经部分落盘。这里在
/// 分配 id 和写文件前，先按最终标题验证整批依赖图，使所有逻辑错误都
/// 保持零副作用；后续意外 IO 错误由导入事务统一回滚。
fn preflight_import_dependencies(
    store: &TaskStore,
    cwd: &Path,
    req: &ImportTasksRequest,
) -> Result<usize, String> {
    #[derive(Debug)]
    struct Candidate {
        title: String,
        parent: Option<usize>,
        refs: Vec<String>,
    }

    fn collect(
        cwd: &Path,
        items: &[ImportTask],
        parent: Option<usize>,
        out: &mut Vec<Candidate>,
    ) -> Result<(), String> {
        for item in items {
            let (title, _, _, _) = prepare_import_fields(cwd, item)
                .map_err(|e| format!("导入任务 {:?} 失败：{e}", item.title.trim()))?;
            let index = out.len();
            out.push(Candidate {
                title,
                parent,
                refs: item.depends_on.clone(),
            });
            collect(cwd, &item.subtasks, Some(index), out)?;
        }
        Ok(())
    }

    fn is_ancestor(nodes: &[Candidate], ancestor: usize, mut descendant: usize) -> bool {
        while let Some(parent) = nodes[descendant].parent {
            if parent == ancestor {
                return true;
            }
            descendant = parent;
        }
        false
    }

    fn visit(
        node: usize,
        nodes: &[Candidate],
        edges: &[Vec<usize>],
        states: &mut [u8],
        stack: &mut Vec<usize>,
    ) -> Result<(), String> {
        match states[node] {
            2 => return Ok(()),
            1 => {
                let start = stack.iter().position(|i| *i == node).unwrap_or(0);
                let mut cycle = stack[start..]
                    .iter()
                    .map(|i| nodes[*i].title.as_str())
                    .collect::<Vec<_>>();
                cycle.push(nodes[node].title.as_str());
                return Err(format!("depends_on 形成环：{}", cycle.join(" → ")));
            }
            _ => {}
        }
        states[node] = 1;
        stack.push(node);
        for &dep in &edges[node] {
            visit(dep, nodes, edges, states, stack)?;
        }
        stack.pop();
        states[node] = 2;
        Ok(())
    }

    if let Some(pid) = req.parent_id.as_deref() {
        if store.get(pid).is_none() {
            return Err(format!("父任务 {pid:?} 不存在"));
        }
    }

    let mut nodes = Vec::new();
    collect(cwd, &req.tasks, None, &mut nodes)?;
    let mut by_title: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        by_title
            .entry(node.title.to_lowercase())
            .or_default()
            .push(index);
    }

    let mut edges = vec![Vec::new(); nodes.len()];
    for (owner, node) in nodes.iter().enumerate() {
        let mut seen = std::collections::HashSet::new();
        for raw in &node.refs {
            let reference = raw.trim();
            if reference.is_empty() {
                continue;
            }
            // 与真实导入解析顺序一致：现有任务 id 优先，其次同批标题。
            if store.get(reference).is_some() {
                if let Some(parent_id) = req.parent_id.as_deref() {
                    if reference == parent_id || is_ancestor_of(store, reference, parent_id) {
                        return Err(format!(
                            "任务 {:?} 不能依赖自己的父任务/祖先 {reference}",
                            node.title
                        ));
                    }
                }
                continue;
            }
            let target = match by_title.get(&reference.to_lowercase()).map(Vec::as_slice) {
                Some([one]) => *one,
                Some(many) if many.len() > 1 => {
                    return Err(format!(
                        "任务 {:?} 的 depends_on {:?} 匹配到多个同标题任务（{}），请改成唯一标题",
                        node.title,
                        reference,
                        many.len()
                    ));
                }
                _ => {
                    return Err(format!(
                        "任务 {:?} 的 depends_on {:?} 既不是已存在任务 id，也不是本批唯一标题",
                        node.title, reference
                    ));
                }
            };
            if target == owner {
                return Err(format!("任务 {:?} 不能依赖自身", node.title));
            }
            if is_ancestor(&nodes, target, owner) || is_ancestor(&nodes, owner, target) {
                return Err(format!(
                    "任务 {:?} 与依赖 {:?} 是父子/祖孙关系，不能声明为 depends_on",
                    node.title, nodes[target].title
                ));
            }
            if seen.insert(target) {
                edges[owner].push(target);
            }
        }
    }

    let mut states = vec![0u8; nodes.len()];
    let mut stack = Vec::new();
    for node in 0..nodes.len() {
        visit(node, &nodes, &edges, &mut states, &mut stack)?;
    }
    Ok(nodes.len())
}

/// 导入单个任务（`subtasks` 可任意深度嵌套）的校验 + 落库：递归
/// 创建，返回新建 id（父先于子，深度优先）。`parent_id` 非空时任务
/// 作为该父任务的子任务创建（拆分导入）。
fn import_one(
    store: &mut TaskStore,
    cwd: &Path,
    item: &ImportTask,
    parent_id: Option<&str>,
    created: &mut Vec<String>,
    dep_refs: &mut Vec<(String, Vec<String>)>,
    by_title: &mut HashMap<String, Vec<String>>,
) -> Result<(), String> {
    let (title, priority, task_type, workflow) = prepare_import_fields(cwd, item)?;
    let task = store.create_locked(
        &title,
        &item.description,
        priority,
        item.labels.clone(),
        task_type,
        parent_id.map(str::to_string),
        None,
        workflow,
        "import",
    )?;
    if item.needs_split || item.outline_path.is_some() {
        let t = store.get_mut(&task.id).expect("刚创建");
        t.needs_split = item.needs_split;
        if let Some(p) = &item.outline_path {
            t.outline_path = Some(p.clone());
        }
        store.persist(&task.id)?;
    }
    if is_book_container(&task) {
        if let Some(path) = item
            .description
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("@book-index "))
        {
            let rel = Path::new(path);
            if !path.starts_with("docs/books/")
                || rel
                    .components()
                    .any(|component| !matches!(component, std::path::Component::Normal(_)))
                || !cwd.join(rel).is_file()
            {
                return Err(format!("找不到有效的书籍索引 {path}"));
            }
            let entry = store.get_mut(&task.id).expect("刚创建");
            entry.doc_path = Some(path.to_string());
            if task.task_type.as_deref() == Some("code2book_book") {
                entry.outline_path = book_outline_path(item);
            }
            store.persist(&task.id)?;
        }
    }
    if !item.paths.is_empty() {
        store.get_mut(&task.id).expect("刚创建").paths = normalize_paths(item.paths.clone());
        store.persist(&task.id)?;
    }
    if let Some(paths) = &item.artifact_paths {
        let paths = normalize_artifact_paths(paths.clone())?;
        store.get_mut(&task.id).expect("刚创建").artifact_paths = Some(paths);
        store.persist(&task.id)?;
    }
    // 依赖引用留到第二趟解析（前向引用 + 标题引用都要等全部任务建完）。
    if !item.depends_on.is_empty() {
        dep_refs.push((task.id.clone(), item.depends_on.clone()));
    }
    by_title
        .entry(title.to_lowercase())
        .or_default()
        .push(task.id.clone());
    created.push(task.id.clone());
    for sub in &item.subtasks {
        import_one(store, cwd, sub, Some(&task.id), created, dep_refs, by_title)?;
    }
    Ok(())
}

fn book_outline_path(item: &ImportTask) -> Option<String> {
    let path = item.description.lines().next()?.strip_prefix("@book-index ")?;
    let directory = path.strip_suffix("/README.md")?;
    Some(format!("{directory}/OUTLINE.md"))
}

fn validate_book_import(store: &TaskStore, cwd: &Path, req: &ImportTasksRequest) -> Result<(), String> {
    fn matches_tree(actual: &ImportTask, expected: &ImportTask) -> bool {
        actual.task_type == expected.task_type
            && actual.needs_split == expected.needs_split
            && actual.outline_path == expected.outline_path
            && actual.title == expected.title
            && actual.description.lines().next() == expected.description.lines().next()
            && actual.workflow == expected.workflow
            && actual.paths == expected.paths
            && actual.artifact_paths == expected.artifact_paths
            && actual.depends_on == expected.depends_on
            && actual.subtasks.len() == expected.subtasks.len()
            && actual.subtasks.iter().zip(&expected.subtasks)
                .all(|(item, reference)| matches_tree(item, reference))
    }
    fn contains_book_node(item: &ImportTask) -> bool {
        matches!(item.task_type.as_deref().map(str::trim),
            Some("code2book_book" | "code2book_chapter" | "code2book_article"))
            || item.subtasks.iter().any(contains_book_node)
    }
    let mut books = std::collections::HashSet::new();
    for item in &req.tasks {
        if item.task_type.as_deref() != Some("code2book_book") {
            if contains_book_node(item) {
                return Err("导入需要完整书籍任务树，书籍必须是清单顶层任务".into());
            }
            continue;
        }
        let path = book_outline_path(item).ok_or("书籍任务需要已确认的大纲路径")?;
        if !books.insert(path.clone()) || store.tasks.values().any(|task| {
            task.task_type.as_deref() == Some("code2book_book")
                && task.outline_path.as_deref() == Some(path.as_str())
        }) {
            return Err(format!("大纲 {path} 已经导入"));
        }
        let plan = latte_agent_core::code2book::import_tree(cwd, &path)?;
        let expected: ImportTask =
            serde_json::from_value(plan["tasks"][0].clone()).map_err(|e| e.to_string())?;
        if !matches_tree(item, &expected) {
            return Err("导入需要完整书籍任务树，且文章边界和依赖需与已确认大纲一致".into());
        }
    }
    Ok(())
}

/// 批量导入的内部两趟实现。调用方必须通过 [`run_import_transaction`]
/// 包裹，不能直接暴露部分写入。
fn import_tasks_into_inner(
    store: &mut TaskStore,
    cwd: &Path,
    req: &ImportTasksRequest,
) -> Result<Vec<String>, String> {
    let draft = resolve_outline_draft(cwd, req)?;
    import_tasks_with_draft(store, cwd, req, draft.as_deref(), None)
}

fn import_tasks_with_draft(
    store: &mut TaskStore,
    cwd: &Path,
    req: &ImportTasksRequest,
    draft: Option<&Path>,
    marker: Option<&PlanImportMarker>,
) -> Result<Vec<String>, String> {
    // 在分配 id / 写任务文件前完成整批字段与依赖图 preflight。
    // 悬空、歧义、自依赖、父子依赖和环都必须保持零副作用。
    if req.tasks.is_empty() {
        return Err("导入清单不能为空".into());
    }
    validate_book_import(store, cwd, req)?;
    let count = preflight_import_dependencies(store, cwd, req)?;
    Journal::begin(store, count, marker).map_err(|e| format!("记录导入前状态失败：{e}"))?;
    let mut created: Vec<String> = Vec::new();
    // 第一趟：建全部任务（含任意深度 subtasks），记录 id → 声明的依赖
    // 引用，以及标题 → id 的索引（同名标题记多个，解析时判歧义）。
    let mut dep_refs: Vec<(String, Vec<String>)> = Vec::new();
    let mut by_title: HashMap<String, Vec<String>> = HashMap::new();
    for item in &req.tasks {
        if let Err(e) = import_one(
            store,
            cwd,
            item,
            req.parent_id.as_deref(),
            &mut created,
            &mut dep_refs,
            &mut by_title,
        ) {
            return Err(format!(
                "导入任务 {:?} 失败：{e}（已创建：{created:?}）",
                item.title.trim()
            ));
        }
    }
    // 第二趟：解析依赖引用（id 或同批标题）并落库。前向引用在这里才
    // 解析，所以「A 依赖后面声明的 B」也成立。
    for (id, refs) in &dep_refs {
        let resolved = resolve_dep_refs(store, id, refs, &by_title)
            .map_err(|e| format!("任务 {id} 的 depends_on 无法解析：{e}（已创建：{created:?}）"))?;
        store
            .set_depends_on(id, resolved.clone())
            .map_err(|e| format!("任务 {id} 的 depends_on 非法：{e}（已创建：{created:?}）"))?;
        let actual = &store.get(id).expect("依赖写入后任务必须仍存在").depends_on;
        let mut expected = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for dep in resolved {
            if seen.insert(dep.clone()) {
                expected.push(dep);
            }
        }
        if actual != &expected {
            return Err(format!(
                "任务 {id} 的 depends_on 导入后不一致：期望 {expected:?}，实际 {actual:?}"
            ));
        }
    }
    // 第三趟：把 workflow 落下的大纲草案定稿（必须在 `created` / `by_title`
    // 都齐了之后——草案的锚点是 `tmp:<标题>`，真实 id 此刻才存在）。
    if let Some(path) = draft {
        finalize_outline_from_draft(store, cwd, req, &created, path)?;
    }
    // 第四趟：子任务拆分时，把本次导入的直接子任务挂到父任务大纲的父节点下。
    // 必须排在定稿之后：两者可能落在同一份文档上（草案先发布、再往里插锚点），
    // 这个顺序也正好让回滚能简单逆序撤销。
    insert_child_outline_anchors(store, cwd, req, &created)?;
    Ok(created)
}

/// 大纲草案里"还没有真实 id 的根"的哨兵（见 `prompts/outline_writer.md`）。
const OUTLINE_ROOT_SENTINEL: &str = "LAT-ROOT";

/// 导入收尾：把 workflow 提交 plan 时落下的大纲草案定稿。
///
/// 为什么必须在这里：草案里的锚点是 `tmp:<标题>`，真实 task id 只有在整批
/// 任务建完（`created` 齐备）之后才存在。为什么必须在事务内：发布一份锚点
/// 错乱的大纲、或者留下半个看板，都比整单失败难收拾。
fn finalize_outline_from_draft(
    store: &mut TaskStore,
    cwd: &Path,
    req: &ImportTasksRequest,
    created: &[String],
    draft_path: &Path,
) -> Result<(), String> {
    let raw = std::fs::read_to_string(draft_path)
        .map_err(|e| format!("读取大纲草案 {} 失败：{e}", draft_path.display()))?;
    let mut doc = parse_outline(&raw).map_err(|e| {
        // 解析错误必须带上路径和行号：用户手改过大纲时，只有这两样能定位。
        format!("大纲草案 {} 解析失败：{e}", draft_path.display())
    })?;

    // 标题按**逐字**比较，键取任务落库后的真实标题（`Task.title`），不能用
    // `by_title`——那张表是 `import_one` 用小写折叠过的（依赖解析要用），
    // 拿它建表会让 `tmp:api layer` 悄悄绑到 "API Layer"，把本该被拒的错锚
    // 放进来。大纲门（`require_outline_against_plan`）要求锚点标题与任务
    // 标题逐字相同，所以大小写不同就是真实的不匹配，必须报错让用户改。
    //
    // 同名任务先拒：一个锚点绑到"第一个同名任务"并不会产生重复 id，下面的
    // `validate_unique_ids` 抓不到，结果是用户勾了三个「模块一」却只有第一个
    // 拿到大纲节点——静默绑错的典型形态。清单里的重名本该在 plan 机械校验
    // 阶段被拒，能走到这里也要响亮失败而不是猜。
    let mut title_counts: HashMap<&str, usize> = HashMap::new();
    for id in created {
        if let Some(task) = store.get(id) {
            *title_counts.entry(task.title.as_str()).or_default() += 1;
        }
    }
    if let Some((title, count)) = title_counts.iter().find(|(_, n)| **n > 1) {
        return Err(format!(
            "本次导入有 {count} 个同名任务「{title}」，大纲锚点无法唯一绑定——请先改成唯一标题"
        ));
    }
    let mut title_to_id: HashMap<String, String> = HashMap::new();
    for id in created {
        if let Some(task) = store.get(id) {
            title_to_id.insert(task.title.clone(), id.clone());
        }
    }
    let unbound = rebind_tmp_ids(&mut doc, &title_to_id);
    if !unbound.is_empty() {
        // 绑不上就整单失败：带着 `tmp:` 发布出去，下游同步/学习链接会把
        // 锚点认成不存在的任务，而"半个看板"比没有更糟。
        return Err(format!(
            "大纲里的临时锚没有对应任务：{}（锚点标题与任务标题需逐字匹配，注意大小写/空格）",
            unbound
                .iter()
                .map(|t| format!("tmp:{t}"))
                .collect::<Vec<_>>()
                .join("、")
        ));
    }
    // 契约：rebind 之后必查唯一性（两个临时标题可能绑到同一个真实 id）。
    validate_unique_ids(&doc).map_err(|e| {
        format!(
            "大纲草案 {} 绑定真实 id 后不唯一：{e}",
            draft_path.display()
        )
    })?;

    let rel = format!("docs/outlines/{}.md", outline_slug(&doc.title)?);
    // 谁挂 `outline_path`：大纲的根就是"被拆的那个大任务"。
    // - 根锚是已有任务 id（拆分前就存在的那个任务）→ **只挂它**：它的子孙
    //   全部靠 `effective_outline_path` 的祖先链解析，多挂反而让"这份大纲
    //   属于谁"变含糊；
    // - 根锚是 `LAT-ROOT`，或是一个本项目里根本不存在的 id（拆分从一条
    //   描述起步，没有可挂的根）→ 没有单一根，必须给**每个顶层新任务**都
    //   挂上，否则各子树沿祖先链都走不到这份大纲。
    let root_anchor = doc.task_id.trim();
    let existing_root = if root_anchor == OUTLINE_ROOT_SENTINEL {
        None
    } else {
        store.get(root_anchor).map(|_| root_anchor.to_string())
    };
    let owners: Vec<String> = match existing_root {
        Some(id) => vec![id],
        None => {
            let mut owners: Vec<String> = created
                .iter()
                .filter(|id| store.get(id).is_some_and(|t| t.parent_id.is_none()))
                .cloned()
                .collect();
            if owners.is_empty() {
                // 拆分导入（`req.parent_id` 已指定）时新任务全是那个父任务的
                // 子任务，"顶层新任务"为空；这时挂父任务才对——整棵子树靠
                // 祖先链解析，否则刚发布的大纲没有任何任务指向它。
                let parent = req
                    .parent_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty());
                if let Some(parent) = parent {
                    if store.get(parent).is_some() {
                        owners.push(parent.to_string());
                    }
                }
            }
            owners
        }
    };

    // 发布顺序：**先**把文档 rename 到位，**再**让任务指向它。
    // - 文档在、没有任务指向 = 只是多一份会被下次导入覆盖的文件，可恢复；
    // - 反过来（任务先指向、rename 失败）就是悬空链接，板上永远打不开大纲。
    // 写盘本身走 tmp+rename（同 `TaskStore::persist` 的约定），中途失败不会
    // 留下半篇文档。
    let final_path = cwd.join(&rel);
    let dir = final_path
        .parent()
        .ok_or_else(|| format!("大纲发布路径 {} 没有父目录", final_path.display()))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    // 发布前就有的同名文档（上一轮的成果）要能原样还原：回滚不能连坐删掉
    // 它，也不该把这次失败的内容留在盘上。
    let previous = match std::fs::read_to_string(&final_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("读取原大纲 {} 失败：{e}", final_path.display())),
    };
    // 记下挂载任务导入前的 `outline_path`（包含"原本指向另一份大纲"的情况），
    // 必须在改动任何任务**之前**记：已存在的挂载任务（拆分前就有的大任务）
    // 不在回滚的 seq 区间里，只有这份快照能让它退回原值。
    store.import_outline_owners = owners
        .iter()
        .filter_map(|id| store.get(id).map(|t| (id.clone(), t.outline_path.clone())))
        .collect();
    let rendered = render_outline(&doc);
    Journal::outline(store, &rel, previous.as_deref(), &rendered).map_err(|e| e.to_string())?;
    import_journal::atomic(&final_path, rendered.as_bytes())
        .map_err(|e| format!("write {}: {e}", final_path.display()))?;
    // 登记撤销信息放在 rename 之后、persist 之前：从这一刻起"文档已发布"，
    // 后续任何失败都必须由 `rollback_import` 把它删掉/还原。
    store.import_published_outline = Some(PublishedOutline {
        path: final_path,
        previous,
    });
    for id in &owners {
        // 草案是最新的权威：已有 `outline_path`（上一轮拆分留下的）也要覆盖，
        // 否则任务会一直指向那份旧文档。
        if let Some(task) = store.get_mut(id) {
            task.outline_path = Some(rel.clone());
        }
        if let Err(e) = store.persist(id) {
            return Err(format!("任务 {id} 的 outline_path 落盘失败：{e}"));
        }
    }
    Ok(())
}

/// 子任务拆分收尾：把本次导入的**直接子任务**挂到父任务大纲的父节点下。
///
/// 为什么必须由引擎机械完成：拆分出的子任务除了看板条目，还必须在大纲里留下
/// 锚点，否则反向同步（`apply_board_fields`）会认为文档里多出"看板没有"的
/// 节点、用户也看不到这层结构；而这份文档的层级与受控区块格式不允许模型随手
/// 拼字符串。
///
/// 只处理 `req.parent_id` 的**直接**子任务：孙子任务的锚点属于子任务自己那一层
/// （它自己的大纲/后续拆分），一起塞进父任务文档会把层级拍平。
///
/// 任何错误（父节点锚点不存在、文档解析失败、插入后 id 不再唯一）都中止整单
/// 导入：看板多了子任务、大纲里却没有对应锚点，两边就永久分叉了，比整单失败
/// 难收拾得多。
fn insert_child_outline_anchors(
    store: &mut TaskStore,
    cwd: &Path,
    req: &ImportTasksRequest,
    created: &[String],
) -> Result<(), String> {
    let Some(parent_id) = req
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    else {
        return Ok(());
    };
    // 父任务（或它的祖先）没有大纲 = 这次拆分本来就不维护大纲：不是错误。
    let Some(rel) = store
        .get(parent_id)
        .and_then(|task| store.effective_outline_path(task))
    else {
        return Ok(());
    };
    let path = resolve_project_relative(cwd, &rel)?;
    let previous =
        std::fs::read_to_string(&path).map_err(|e| format!("读取父任务大纲 {rel} 失败：{e}"))?;
    let mut doc =
        parse_outline(&previous).map_err(|e| format!("父任务大纲 {rel} 解析失败：{e}"))?;

    let mut planned = 0usize;
    for id in created {
        let Some(task) = store.get(id) else {
            continue;
        };
        if task.parent_id.as_deref() != Some(parent_id) {
            continue;
        }
        insert_child(
            &mut doc,
            parent_id,
            id,
            &task.title,
            task.needs_split,
            &task.description,
        )
        .map_err(|e| format!("子任务 {id} 挂到父任务大纲 {rel} 失败：{e}"))?;
        planned += 1;
    }
    if planned == 0 {
        return Ok(());
    }
    // 插入后 id 仍须唯一：同一批子任务重导入时这里是更新（幂等），但文档里若
    // 已经在别的父节点下藏着同 id 的锚点，就会造出一份自相矛盾的大纲。
    validate_unique_ids(&doc).map_err(|e| format!("{rel} 插入子任务锚点后 id 不唯一：{e}"))?;
    let rendered = render_outline(&doc);
    if rendered == previous {
        // 内容没变（同批子任务重放）就不写盘：白改 mtime，还让回滚去"恢复"
        // 一个从没动过的文件。
        return Ok(());
    }
    // 写盘约定同 `finalize_outline_from_draft`：tmp + rename，不留半篇文档。
    Journal::outline(store, &rel, Some(&previous), &rendered).map_err(|e| e.to_string())?;
    import_journal::atomic(&path, rendered.as_bytes())
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    // 登记撤销信息放在 rename 之后：从这一刻起文件已被改写，后续任何失败都必须
    // 由 `rollback_import` 把原文逐字节写回。
    store.import_modified_outline = Some(ModifiedOutline { path, previous });
    Ok(())
}

/// 本次导入要定稿的大纲草案；`None` = 这次导入没有大纲（正常路径）。
fn resolve_outline_draft(cwd: &Path, req: &ImportTasksRequest) -> Result<Option<PathBuf>, String> {
    if let Some(rel) = req
        .outline_draft_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        let path = resolve_project_relative(cwd, rel)?;
        if !path.is_file() {
            // 显式点名了文件却读不到：静默跳过等于把"大纲丢了"藏起来。
            return Err(format!(
                "大纲草案路径 {rel:?} 不存在（解析为 {}）",
                path.display()
            ));
        }
        return Ok(Some(path));
    }
    let Some(plan_id) = req
        .plan_id
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    else {
        return Ok(None);
    };
    // 路径构造复用 core 的落盘契约（workflow 提交 plan 时用同一份布局）。
    // plan_id 不安全（`..`、`a/b`、隐藏文件）时必须报错而不是当成"没有大纲"：
    // workflow 在**写**草案时对同一个 id 是响亮拒绝的，读的一端静默跳过会让
    // 用户拿到"任务进板了、大纲凭空消失"的谎——两个端点对同一个 id 必须同一
    // 个态度。
    let path = latte_agent_core::workflow::outline_draft_path(cwd, plan_id)
        .map_err(|e| format!("plan_id 不能安全地作为文件名：{e}"))?;
    Ok(path.is_file().then_some(path))
}

/// 项目相对路径 → 绝对路径。绝对路径、`..`、根前缀一律拒绝：草案内容会被
/// 原样发布成项目文档，路径不受限等于任意文件读取 + 任意位置写入。
fn resolve_project_relative(cwd: &Path, rel: &str) -> Result<PathBuf, String> {
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(format!(
            "大纲草案路径 {rel:?} 必须是项目根下的相对路径（不允许绝对路径）"
        ));
    }
    for comp in path.components() {
        match comp {
            std::path::Component::Normal(_) | std::path::Component::CurDir => {}
            _ => {
                return Err(format!(
                    "大纲草案路径 {rel:?} 不允许 `..`（必须留在项目根内）"
                ))
            }
        }
    }
    Ok(cwd.join(path))
}

/// 由大纲 title 派生 `docs/outlines/<slug>.md` 的文件名。
///
/// 只折**危险/难用**的字符：路径分隔符与空白 → `-`。中文标题必须原样保留，
/// 所以不能照搬"非字母数字 → -"那种 slug 规则（整条中文标题会被抹成 `-`）。
/// 其余情况（空串、`.`、`..`、结果还带分隔符）一律拒绝——title 是模型写的，
/// 原样拼进路径就能把 `docs/outlines/` 变成可穿越的前缀。
fn outline_slug(title: &str) -> Result<String, String> {
    let mut slug = String::with_capacity(title.len());
    for ch in title.trim().chars() {
        if ch == '/' || ch == '\\' || ch.is_whitespace() {
            // 连续空白/多个分隔符折叠成一个 `-`，免得出现 `a---b.md`。
            if !slug.ends_with('-') {
                slug.push('-');
            }
        } else if ch.is_control() {
            // 控制字符在文件名里不可见，NUL 还会让写盘直接失败。
            continue;
        } else {
            slug.push(ch);
        }
    }
    let mut slug = slug.trim_matches('-');
    // 前导 `.`/`-` 全部剥掉：剥完还以 `.` 开头就是隐藏文件（或 `..`），
    // 而 `docs/outlines/` 里的文档是给人看的，不该藏起来。
    while let Some(rest) = slug.strip_prefix(|c| c == '.' || c == '-') {
        slug = rest;
    }
    if slug.is_empty() || slug == "." || slug == ".." || slug.contains('/') || slug.contains('\\') {
        // 把算出来的 slug 也带上：光看 title 有时看不出为什么被拒
        // （例如 title 全是分隔符/空白，slug 直接空了）。
        return Err(format!(
            "大纲 title {title:?} 无法生成安全的文件名：算出的 slug {slug:?} 为空、是 `.`/`..` 或含路径分隔符"
        ));
    }
    Ok(slug.to_string())
}

fn run_import_transaction<T>(
    store: &mut TaskStore,
    operation: impl FnOnce(&mut TaskStore) -> Result<T, String>,
) -> Result<T, String> {
    let snapshot = store.import_snapshot();
    let result = operation(store).and_then(|value| {
        Journal::finish(store, true)?;
        Ok(value)
    });
    match result {
        Ok(value) => {
            // 提交成功：已发布的大纲就是最终产物，清掉撤销信息——否则下一次
            // 失败的导入会拿这条旧记录去删上一份好好的文档 / 把这条记录的
            // outline_path 退回旧值。
            store.import_published_outline = None;
            store.import_outline_owners.clear();
            store.import_modified_outline = None;
            Ok(value)
        }
        // 没有任何落盘副作用（next_seq 未推进、也没发布/改写过大纲、没改过
        // 挂载任务）时不必回滚。
        Err(error)
            if store.meta.next_seq == snapshot.meta.next_seq
                && store.import_published_outline.is_none()
                && store.import_outline_owners.is_empty()
                && store.import_modified_outline.is_none() =>
        {
            Journal::finish(store, false)?;
            Err(error)
        }
        Err(error) => match store.rollback_import(snapshot).and_then(|()| Journal::finish(store, false)) {
            Ok(()) => Err(format!("{error}（本次导入已回滚）")),
            Err(rollback_error) => Err(format!("{error}；导入回滚未完全成功：{rollback_error}")),
        },
    }
}

/// 批量导入的事务入口：任一任务或依赖写入失败时，恢复任务内存索引、
/// 任务文件、board next_seq 与 Notion dirty 状态。成功时保持 backlog，
/// 供底层测试和其他调用方复用。
pub fn import_tasks_into(
    store: &mut TaskStore,
    cwd: &Path,
    req: &ImportTasksRequest,
) -> Result<Vec<String>, String> {
    let _lock = store.begin_allocation()?;
    run_import_transaction(store, |store| import_tasks_into_inner(store, cwd, req))
}

/// UI/CLI 的完整导入事务：创建和依赖解析后统一进入 todo；UI 传入
/// plan_id 时，幂等 marker 也必须成功落盘才提交。任何一步失败都回滚。
fn import_tasks_as_todo_into(
    store: &mut TaskStore,
    cwd: &Path,
    req: &ImportTasksRequest,
    marker: Option<&PlanImportMarker>,
) -> Result<Vec<String>, String> {
    let draft = resolve_outline_draft(cwd, req)?;
    import_todo_with_draft(store, cwd, req, marker, draft.as_deref())
}

fn persist_import_todo(store: &mut TaskStore, created: &[String]) -> Result<(), String> {
    let now = now_ms();
    for id in created {
        if let Some(task) = store.get_mut(id) {
            task.set_state("todo", "import", Some("已导入，待派发".into()), now);
        }
        store
            .persist(id)
            .map_err(|error| format!("导入任务 {id} 的 todo 状态落盘失败：{error}"))?;
    }
    Ok(())
}

fn import_todo_with_draft(
    store: &mut TaskStore,
    cwd: &Path,
    req: &ImportTasksRequest,
    marker: Option<&PlanImportMarker>,
    draft: Option<&Path>,
) -> Result<Vec<String>, String> {
    run_import_transaction(store, |store| {
        let created = import_tasks_with_draft(store, cwd, req, draft, marker)?;
        persist_import_todo(store, &created)?;
        Ok(created)
    })
}

/// 把一条依赖引用解析成任务 id：已存在的任务 id 直接用；否则按同批
/// 导入的标题匹配（trim + 忽略大小写）。歧义或找不到 → Err。
fn resolve_dep_refs(
    store: &TaskStore,
    owner: &str,
    refs: &[String],
    by_title: &HashMap<String, Vec<String>>,
) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for raw in refs {
        let r = raw.trim();
        if r.is_empty() {
            continue;
        }
        if store.get(r).is_some() {
            out.push(r.to_string());
            continue;
        }
        match by_title.get(&r.to_lowercase()).map(|v| v.as_slice()) {
            Some([one]) => out.push(one.clone()),
            Some(many) if many.len() > 1 => {
                return Err(format!(
                    "{r:?} 匹配到多个同标题任务（{}），请改用任务 id",
                    many.join("、")
                ))
            }
            _ => {
                return Err(format!(
                    "{r:?} 既不是已存在的任务 id，也不是本批任务的标题（依赖方 {owner}）"
                ))
            }
        }
    }
    Ok(out)
}

/// 无 `UiBackend` 的导入入口（CLI 的 PlanProposed 导入闭环用）：
/// 现 load 看板，在同一导入事务内创建任务、解析依赖并全部落 `todo`。
/// 与 [`import_tasks`] 的差别只是没有 refine 父任务解析、plan 阶段门
/// 批准与弹窗销账——那些要 session 句柄，CLI 调用方自己处理（销账走
/// `latte_agent_core::choice::dismiss_prompt`）。
///
/// CLI 与 Web 共用编号锁和计划导入记录。CLI 无已核验的会话归属，
/// 按计划编号全局判重。锁从读取看板持有到整个导入提交或回滚结束。
pub fn import_tasks_standalone(
    cwd: &Path,
    req: &ImportTasksRequest,
) -> Result<Vec<String>, String> {
    let plan = validated_import_plan(cwd, req)?;
    let _lock = TaskStore::lock_allocator(cwd).map_err(|e| e.to_string())?;
    let mut store = TaskStore::load_locked(cwd).map_err(|e| format!("load task board: {e}"))?;
    let marker = plan.as_deref().map(|id| store.next_import_marker(id, None, None))
        .transpose().map_err(|e| e.message)?;
    import_tasks_as_todo_into(&mut store, cwd, req, marker.as_ref())
}

struct PlanSource {
    root: PathBuf,
    requires_outline: bool,
    book_indexes: Option<Vec<String>>,
}

// Users may select whole books from a proposal. A regular task or another
// book must never consume the approval for the proposed book.
fn proposed_books<'a>(tasks: impl Iterator<Item = (Option<&'a str>, &'a str)>) -> Option<Vec<String>> {
    let mut indexes = Vec::new();
    for (kind, description) in tasks {
        if kind.map(str::trim) != Some("code2book_book") {
            return None;
        }
        indexes.push(description.lines().next().unwrap_or_default().to_owned());
    }
    (!indexes.is_empty()).then_some(indexes)
}

// A workflow saves its draft next to the proposal. A restored session may
// have no controller yet, and older versions also saved prompts in the project.
fn pending_plan_source(b: &UiBackend, sid: &str, plan_id: &str) -> Option<PlanSource> {
    use latte_agent_core::{controller::{ChatEvent, PlanStage}, pending_ask};
    let handle = b.sessions.read().get(sid).cloned()?;
    let cwd = handle.agent_cwd();
    let persisted = |root: &Path| {
        let event = pending_ask::session_plan_event(root, plan_id, sid)?;
        let tasks = event["tasks"].as_array().into_iter().flatten();
        Some(PlanSource {
            root: root.to_path_buf(),
            requires_outline: event["requires_outline"] == true,
            book_indexes: proposed_books(tasks.map(|t| (
                t["task_type"].as_str(), t["description"].as_str().unwrap_or_default()
            ))),
        })
    };
    if let Some(source) = persisted(&cwd).or_else(|| {
        if cwd == b.cwd { None } else { persisted(&b.cwd) }
    }) {
        return Some(source);
    }
    // A live workflow has its own stage and may lack a persisted snapshot.
    let controller = handle.try_controller()?;
    for event in latte_agent_core::choice::pending_prompts_for_channel(&controller.event_sender()) {
        if let ChatEvent::PlanProposed { plan_id: id, requires_outline, tasks, .. } = event {
            if id == plan_id {
                let book_indexes = proposed_books(tasks.iter().map(|t| (t.task_type.as_deref(), t.description.as_str())));
                return Some(PlanSource { root: cwd, requires_outline, book_indexes });
            }
        }
    }
    matches!(controller.plan_stage(), PlanStage::PendingApproval { plan_id: id } if id == plan_id)
        .then_some(PlanSource { root: b.cwd.clone(), requires_outline: false, book_indexes: None })
}

fn session_outline_draft(
    b: &UiBackend, plan: &str, sid: &str, req: &ImportTasksRequest,
) -> Result<Option<PathBuf>, ApiError> {
    let source = pending_plan_source(b, sid, plan)
        .ok_or_else(|| ApiError { status: 409, message: "该待办不是可导入的计划".into() })?;
    if let Some(indexes) = &source.book_indexes {
        if req.tasks.is_empty() || req.tasks.iter().any(|t| {
            t.task_type.as_deref() != Some("code2book_book")
                || !indexes.iter().any(|index| Some(index.as_str()) == t.description.lines().next())
        }) {
            return Err(ApiError::bad_request("只能导入当前提案中的完整书籍任务树"));
        }
    }
    // Explicit client paths remain project-relative. Never accept a workspace
    // path from a request as a substitute for the session's stored directory.
    if req.outline_draft_path.as_deref().is_some_and(|p| !p.trim().is_empty()) {
        return resolve_outline_draft(&b.cwd, req).map_err(ApiError::bad_request);
    }
    let Some(path) = resolve_outline_draft(&source.root, req).map_err(ApiError::bad_request)? else {
        if source.requires_outline {
            return Err(ApiError { status: 409, message: "计划所需的大纲草案缺失，请恢复草案后重试".into() });
        }
        return Ok(None);
    };
    // Two worktrees can link to the same .latte. Compare resolved paths
    // before accepting a reused legacy ID.
    let actual = path.canonicalize().map_err(|e| ApiError::internal(e.to_string()))?;
    let sessions: Vec<_> = b.sessions.read().keys().cloned().collect();
    for other in sessions {
        if other == sid { continue; }
        let Some(peer) = pending_plan_source(b, &other, plan) else { continue };
        let other_path = latte_agent_core::workflow::outline_draft_path(&peer.root, plan)
            .map_err(ApiError::bad_request)?;
        match other_path.canonicalize() {
            Ok(p) if p == actual => return Err(ApiError {
                status: 409, message: "同编号计划共用大纲草案，无法判断草案归属".into(),
            }),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(ApiError::internal(e.to_string())),
        }
    }
    Ok(Some(path))
}

fn already_imported() -> ApiError {
    ApiError { status: 409, message: "PLAN_ALREADY_IMPORTED".into() }
}

fn finish_plan_import(b: &UiBackend, sid: &str, plan: &str) {
    use latte_agent_core::{choice, pending_ask};
    let Some(session) = b.sessions.read().get(sid).cloned() else { return };
    if let Some(controller) = session.try_controller() {
        controller.approve_pending_plan(plan);
        choice::dismiss_plan_in(&choice::AnswerScope::Session(Some(controller.event_sender())), plan);
    }
    let cwd = session.agent_cwd();
    pending_ask::remove_session_plan(&cwd, plan, sid);
    if cwd != b.cwd {
        pending_ask::remove_session_plan(&b.cwd, plan, sid);
    }
}

/// A process can exit after committing the board but before dismissing the
/// prompt. Only a durable marker for this exact session closes that gap.
pub(crate) fn recover_plan_import(b: &UiBackend, sid: &str, plan: &str) -> bool {
    let confirmed = b.tasks.read().read_import_marker(plan).ok().flatten()
        .is_some_and(|m| m.sessions.iter().any(|s| s == sid));
    if confirmed {
        finish_plan_import(b, sid, plan);
    }
    confirmed
}

fn validated_import_plan(cwd: &Path, req: &ImportTasksRequest) -> Result<Option<String>, String> {
    let plan_id_owned = req.plan_id.clone().filter(|p| !p.is_empty());
    if let Some(id) = plan_id_owned.as_deref() {
        if id.trim() != id {
            return Err("plan_id 首尾不能包含空白".into());
        }
        latte_agent_core::workflow::outline_draft_path(cwd, id)?;
    }
    Ok(plan_id_owned)
}

pub async fn import_tasks(
    b: &UiBackend,
    req: ImportTasksRequest,
) -> Result<ImportTasksResponse, ApiError> {
    let mut req = req;
    let plan_id_owned = validated_import_plan(&b.cwd, &req).map_err(ApiError::bad_request)?;
    // A committed retry no longer needs a draft or an active prompt.
    // The write-locked check below still protects concurrent first imports.
    if let (Some(id), Some(sid)) = (plan_id_owned.as_deref(), req.session_id.as_deref()) {
        if recover_plan_import(b, sid, id) {
            return Err(already_imported());
        }
    }
    let owner = match plan_id_owned.as_deref() {
        Some(plan) => api::prompt_owner(b, plan, req.session_id.as_deref())?,
        None => None,
    };
    let draft = match (plan_id_owned.as_deref(), owner.as_deref()) {
        (Some(plan), Some(sid)) => session_outline_draft(b, plan, sid, &req)?,
        _ => resolve_outline_draft(&b.cwd, &req).map_err(ApiError::bad_request)?,
    };
    // An inferred owner must not turn a retry into another session's import.
    let scoped_owner = owner.as_deref().filter(|_| req.session_id.is_some());
    // 父任务三态解析：显式 parent_id（含 ""=显式根任务）优先；
    // 缺省时按 session_id 查拆分会话映射（refine 登记，页面刷新不丢）。
    match req.parent_id.as_deref().map(str::trim) {
        Some("") => req.parent_id = None, // 用户在弹窗显式选了「无父任务」
        Some(_) => {}                     // 显式指定，原样校验使用
        None => {
            if let Some(sid) = req.session_id.as_deref() {
                if let Some(pid) = b.refine_parents.read().get(sid) {
                    req.parent_id = Some(pid.clone());
                }
            }
        }
    }
    // 写锁作用域收口在块内：guard 不 Send，不能活过下面的 .await。
    let created = {
        let mut store = b.tasks.write();
        let _lock = store.begin_allocation().map_err(|message| ApiError { status: 409, message })?;
        let marker = plan_id_owned.as_deref()
            .map(|id| store.next_import_marker(id, req.session_id.as_deref(), scoped_owner))
            .transpose()?;
        import_todo_with_draft(&mut store, &b.cwd, &req, marker.as_ref(), draft.as_deref())
            .map_err(ApiError::bad_request)?
    };
    if let (Some(plan_id), Some(sid)) = (plan_id_owned.as_deref(), owner.as_deref()) {
        finish_plan_import(b, sid, plan_id);
    }
    Ok(ImportTasksResponse { created })
}

// ─── 大纲 → 看板：结构同步 ────────────────────────────────────────

/// 一次结构同步的结果。
///
/// 为什么把三类 id 分开报：`changed` 只是"动过谁"的并集，调用方真正要区分的
/// 是"这个任务是**脱离**了我原来那棵树（reparented）"还是"它连同子树被**删掉**了
/// （deleted）"——只看并集的话，剪枝和搬家长得一模一样。
///
/// `changed` = `reparented ∪ 其它结构改动 ∪ deleted`（保留旧调用方的语义：
/// 被 prune 掉的 id 也算"动过"）。`reparented` 不含被删的 id。
#[derive(Serialize, Debug, Default)]
pub struct OutlineSyncReport {
    /// 结构被改动的全部 id（文档顺序在前，被删的在后）。
    pub changed: Vec<String>,
    /// 父链变了的 id（排除被删的）。
    pub reparented: Vec<String>,
    /// 被 prune 删掉的 id（缺项那个节点 + 它不在文档中的后代）。
    pub deleted: Vec<String>,
}

/// 大纲节点拍平后的一行：`id` + 文档给出的父 id。
///
/// 为什么先拍平：校验要看全树、落地要按文档顺序走，递归两遍不如一次收齐。
/// 根节点的 `parent_id` 是 `None`——大纲**不表达**「根挂在哪」（它可能就是某个
/// 子树的大纲，根的父任务在那份文档之外），所以根的父链一律不动。
struct OutlineSyncNode {
    id: String,
    title: String,
    needs_split: bool,
    parent_id: Option<String>,
}

fn flatten_outline_node(node: &OutlineNode, parent: Option<&str>, out: &mut Vec<OutlineSyncNode>) {
    out.push(OutlineSyncNode {
        id: node.id.clone(),
        title: node.title.clone(),
        needs_split: node.needs_split,
        parent_id: parent.map(str::to_string),
    });
    for child in &node.children {
        flatten_outline_node(child, Some(&node.id), out);
    }
}

/// 任务 → 它生效的大纲文件绝对路径。
///
/// 404：任务不存在；409：自身与祖先链上都没有 `outline_path`——这个任务不属于
/// 任何大纲，没有可同步的东西（409 而不是 404：任务本身在，是它当前的状态不
/// 支持这个操作）。
pub fn outline_abs_path_for_task(store: &TaskStore, task_id: &str) -> Result<PathBuf, ApiError> {
    let task = store
        .get(task_id)
        .ok_or_else(|| ApiError::not_found(format!("task {task_id:?} 不存在")))?;
    let rel = store.effective_outline_path(task).ok_or_else(|| ApiError {
        status: 409,
        message: format!(
            "任务 {task_id} 没有大纲（自身与祖先链上都没有 outline_path）：先为它定稿一份大纲，再同步结构"
        ),
    })?;
    Ok(store.project_root().join(rel))
}

/// 大纲 → 看板的结构同步。只动 title / needs_split / parent_id；
/// 执行状态、依赖、路径、调度一律不碰——那些是看板的权威。
///
/// 为什么默认不删：大纲里少一行锚点不该等于「删掉整棵子树」。
/// 设计稿写「删除胜」，但那是给碰撞仲裁的理想规则；落到一个可以手改的
/// Markdown 文件上，误删的代价远大于多确认一次的代价，所以缺项一律先报，
/// 要删得显式传 prune=true。
///
/// # 规矩（全是"宁可整单失败，也不留半套状态"）
///
/// - **先校验、后落地**：未知 id、成环、缺项全部收齐再报，只要有一条错就
///   一个字节都不写。手改大纲是中段操作（改一半被打断很常见），半个应用的
///   结构比没应用更难收拾。
/// - **临时锚点整单拒绝**：`tmp:<标题>` 说明这份文档从未定稿，里面的 id 既不
///   是看板 id 也不该被当成"未知 id"逐条去猜。
/// - **根节点的父链不动**：见上面 `OutlineSyncNode::parent_id` 的说明。
/// - **占位根 `LAT-ROOT` 跳过**：草案从一条描述起步时没有可挂的根，发布后那份
///   文档的根锚仍是 `LAT-ROOT`。它是占位符不是任务，绝不能被报成"未知 id"；
///   它下面那一层的父链也保持看板原样（这类大纲有多个顶层任务共享一份文档）。
/// - **标题为空就不动**：根节点常常没有标题行（`title == ""`），那是"大纲对
///   标题没有话说"，不是"把任务标题清空"。
/// - **不写 history**：history 是执行状态变迁的审计线，手改大纲不是一次状态
///   变迁（看板的 `updated_at` 会动，`history` 不会）。
/// - **prune 只删"整棵子树里不在本文档中的部分"**：文档里还留着的节点会被改挂
///   到新的父节点上，不能跟着一起埋掉。
/// - **落地失败整单回滚**：落盘/删除任一步失败，改过的标题、改过的父链、已经
///   prune 掉的子树全部退回同步前（见 [`restore_sync_snapshot`]）。
///
/// 返回 [`OutlineSyncReport`]：`changed`（并集）/ `reparented` / `deleted`。
pub fn sync_outline_structure(
    store: &mut TaskStore,
    outline_path: &Path,
    prune: bool,
) -> Result<OutlineSyncReport, String> {
    let project_root = store.project_root().to_path_buf();
    let abs = if outline_path.is_absolute() {
        outline_path.to_path_buf()
    } else {
        project_root.join(outline_path)
    };
    // 看板上「属于这份大纲」的判定标准是 `effective_outline_path` 的**原始
    // 字符串**（项目相对），所以先把绝对路径还原成同一个形状，否则比较永远不等。
    let rel = abs
        .strip_prefix(&project_root)
        .unwrap_or(&abs)
        .to_string_lossy()
        .replace('\\', "/");

    let raw = std::fs::read_to_string(&abs).map_err(|e| format!("读取大纲 {rel} 失败：{e}"))?;
    let doc = parse_outline(&raw).map_err(|e| format!("大纲 {rel} 解析失败：{e}"))?;

    let mut nodes: Vec<OutlineSyncNode> = Vec::new();
    flatten_outline_node(&doc.root, None, &mut nodes);

    // 占位根：草案从一条描述起步时没有可挂的根，大纲的根锚是
    // `LAT-ROOT`（见 [`OUTLINE_ROOT_SENTINEL`]），发布后它会原样留在文档里。
    // 它不是任务——跳过它本身，并且它下面那一层的父链保持看板原样（"挂在根下"
    // 在这里没有对应的看板实体，而这类大纲本来就有多个顶层任务共享一份文档）。
    // 只对**恰好是占位符**的根这么做：别的不存在 id 一律照常报"未知 id"。
    if nodes
        .first()
        .is_some_and(|n| n.id.trim() == OUTLINE_ROOT_SENTINEL && store.get(&n.id).is_none())
    {
        let placeholder = nodes.remove(0).id;
        for node in nodes.iter_mut() {
            if node.parent_id.as_deref() == Some(placeholder.as_str()) {
                node.parent_id = None;
            }
        }
    }

    // 临时锚点：文档从未定稿。直接整单拒绝——不逐条报"未知 id"，那些 id 本来
    // 就不该被解读成任务 id，逐条报只会把真正的原因埋掉。
    let drafts: Vec<&OutlineSyncNode> = nodes
        .iter()
        .filter(|n| n.id.trim_start().starts_with("tmp:"))
        .collect();
    if !drafts.is_empty() {
        let list = drafts
            .iter()
            .map(|n| format!("`{}`（「{}」）", n.id, n.title))
            .collect::<Vec<_>>()
            .join("、");
        return Err(format!(
            "大纲 {rel} 里还有临时锚点 {list}：这份文档从未定稿（草案里的 `tmp:<标题>` 要在导入时换成真实任务 id），先跑一次导入把锚点定稿，再来同步结构"
        ));
    }
    // 同名 id 出现两次时"该改哪个任务"没有答案，先于任何改动拒绝。
    validate_unique_ids(&doc).map_err(|e| format!("大纲 {rel} 的节点 id 不唯一：{e}"))?;

    let mut errors: Vec<String> = Vec::new();
    let mut plans: Vec<OutlineSyncNode> = Vec::new();
    for node in nodes {
        if store.get(&node.id).is_none() {
            errors.push(format!(
                "大纲 {rel} 里的节点 {}（「{}」）在看板上不存在：请恢复该任务，或删掉这行锚点后重建（同步不会凭空建任务，因为那样建出来的只是空壳）",
                node.id, node.title
            ));
            continue;
        }
        if let Some(parent) = &node.parent_id {
            // 成环检查必须对着**当前**看板跑：校验发生在任何改动之前，所以这里
            // 看到的还是同步前的父链。文档自己是一棵树（id 唯一），环只可能由
            // "文档的新父链 + 看板的旧父链"拼出来。
            if let Err(e) = store.validate_reparent(&node.id, parent) {
                errors.push(format!(
                    "大纲 {rel} 里的节点 {} 不能挂到 {} 下：{e}。这次同步没有应用任何改动",
                    node.id, parent
                ));
                continue;
            }
        }
        plans.push(node);
    }

    // 板上有、文档里没有 = 缺项。默认只报；prune 才删，且只删"不在本文档中"
    // 的那些后代（文档里还留着的节点会被改挂，不能陪葬）。
    let doc_ids: std::collections::HashSet<&str> = plans.iter().map(|n| n.id.as_str()).collect();
    let mut prune_ids: Vec<String> = Vec::new();
    for task in store.list() {
        if store.effective_outline_path(&task).as_deref() != Some(rel.as_str()) {
            continue;
        }
        if doc_ids.contains(task.id.as_str()) || prune_ids.iter().any(|id| id == &task.id) {
            continue;
        }
        if !prune {
            let below = store.descendants_of(&task.id).len();
            errors.push(format!(
                "看板任务 {}（「{}」）在大纲 {rel} 里没有对应锚点：同步只改结构不删任务；确认要删就带 ?prune=true（会连同它下面 {below} 个任务一起删）",
                task.id, task.title
            ));
            continue;
        }
        prune_ids.push(task.id.clone());
        for descendant in store.descendants_of(&task.id) {
            if doc_ids.contains(descendant.as_str()) || prune_ids.iter().any(|id| id == &descendant) {
                continue;
            }
            prune_ids.push(descendant);
        }
    }

    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }

    // ── 落地计划：只留"真的会变"的节点 ──────────────────────────
    // 快照与响应都建立在这份计划上，所以先算清楚，再动看板。
    let mut edits: Vec<OutlineSyncEdit> = Vec::new();
    for node in plans {
        let Some(task) = store.get(&node.id) else {
            continue;
        };
        // 空标题 = 大纲对标题没话说（根节点通常没有标题行），不是"清空标题"。
        let title_changed = !node.title.trim().is_empty() && task.title != node.title;
        let split_changed = task.needs_split != node.needs_split;
        let reparented = node
            .parent_id
            .as_deref()
            .is_some_and(|parent| task.parent_id.as_deref() != Some(parent));
        if title_changed || split_changed || reparented {
            edits.push(OutlineSyncEdit { node, reparented });
        }
    }

    // 回滚快照：只克隆这次会被动到的任务。校验已经全过，但落盘仍可能失败
    // （磁盘满、文件被占、目录被换成文件），那时必须退回同步前的样子——
    // 一半任务改了标题、父链还停在旧形状，比整单没做更难查。
    let mut pre_images: Vec<Task> = edits
        .iter()
        .filter_map(|e| store.get(&e.node.id).cloned())
        .collect();
    pre_images.extend(prune_ids.iter().filter_map(|id| store.get(id).cloned()));

    let mut report = OutlineSyncReport::default();
    // 同步前的 Notion dirty 集合：回滚只撤"本次新增"的标记。进到这里时整个
    // 同步都握着 TaskStore 的写锁，所以这份快照在本次调用期间不会过期。
    let dirty_before = store.notion_dirty.snapshot();
    // 所有失败项都要报出来（不停在第一个）：反正整单要回滚，多攒几条能让
    // 用户一次看清到底是哪几个文件写不进去。
    let mut failed: Vec<String> = Vec::new();
    let now = now_ms();
    for edit in &edits {
        let node = &edit.node;
        {
            let Some(task) = store.get_mut(&node.id) else {
                continue;
            };
            if !node.title.trim().is_empty() {
                task.title = node.title.clone();
            }
            task.needs_split = node.needs_split;
            if let Some(parent) = &node.parent_id {
                task.parent_id = Some(parent.clone());
            }
            task.updated_at = now;
        }
        // 落盘走 persist 而不是 save_task：persist 顺手把 id 标进 Notion dirty
        // 集合，只 save_task 的话看板改了、Notion 那份永远还是旧的。
        if let Err(e) = store.persist(&node.id) {
            failed.push(format!("{}（{e}）", node.id));
            continue;
        }
        if edit.reparented {
            report.reparented.push(node.id.clone());
        }
        report.changed.push(node.id.clone());
    }
    let mut deleted: Vec<String> = Vec::new();
    for id in &prune_ids {
        match store.delete(id) {
            Ok(()) => {
                store.mark_notion_dirty(id);
                deleted.push(id.clone());
                report.changed.push(id.clone());
            }
            Err(e) => failed.push(format!("{id}（{e}）")),
        }
    }
    if !failed.is_empty() {
        // 失败即全撤：改过的标题、改过的父链、已经 prune 掉的子树一起回退。
        let mut message = format!(
            "结构同步落盘失败，已整单回滚（看板回到同步前）：{}",
            failed.join("；")
        );
        if let Err(e) = restore_sync_snapshot(store, pre_images, &deleted, &dirty_before) {
            message.push_str(&format!("；回滚未完全成功：{e}"));
        }
        return Err(message);
    }
    report.deleted = deleted;
    Ok(report)
}

/// 一次同步里"真的会变"的节点。
struct OutlineSyncEdit {
    node: OutlineSyncNode,
    /// 父链变了没有（响应要把 `reparented` 和普通结构改写分开报）。
    reparented: bool,
}

/// 把一次失败的同步按快照撤回：内存索引 + 任务文件，被 prune 掉的还要从
/// `archive/` 挪回来；顺带撤掉本次新产生的 Notion dirty 标记、清掉残留的
/// `<id>.json.tmp`。所有条目都会尝试恢复，单项失败汇总返回（同
/// [`TaskStore::rollback_import`] 的口径：别让第一个错误掩盖后续残留）。
///
/// 为什么要管 dirty 标记：`persist` / `mark_notion_dirty` 是内存 + 落盘双写，
/// 只把任务文件退回去、标记留着，下一轮 `sync_once` 就会把"已经退回同步前"
/// 的内容推给 Notion——回滚就成了假动作。`dirty_before` 里已有的任务保留标记：
/// 那是别人的待推送，不能连坐。
fn restore_sync_snapshot(
    store: &mut TaskStore,
    pre_images: Vec<Task>,
    deleted: &[String],
    dirty_before: &std::collections::HashSet<String>,
) -> Result<(), String> {
    let mut errors = Vec::new();
    for task in pre_images {
        if deleted.iter().any(|id| id == &task.id) {
            // delete 是"移进 archive/"：挪回去最接近原状（inode/mtime 都不变）。
            let archived = store.dir.join("archive").join(format!("{}.json", task.id));
            let live = store.dir.join(format!("{}.json", task.id));
            if let Err(move_error) = std::fs::rename(&archived, &live) {
                // archive 里没有（或挪不动）就按快照写回，内容一样，只是新文件；
                // 顺手清掉 archive 里那份，免得盘上留下一份"已删除"的副本。
                if let Err(write_error) = store.restore_task_file(&task) {
                    errors.push(format!(
                        "恢复任务 {} 失败：{write_error}（archive 回挪失败：{move_error}）",
                        task.id
                    ));
                } else {
                    let _ = std::fs::remove_file(&archived);
                }
            }
        } else if let Err(e) = store.restore_task_file(&task) {
            errors.push(format!("恢复任务 {} 失败：{e}", task.id));
        }
        // 写盘是"先写 `<id>.json.tmp` 再 rename"：rename 失败（或更早就挂了）
        // 会把 tmp 留在盘上。`load` 不认它，但它会一直占位置，还可能让下一次
        // 写盘撞上同一个残留，所以一并清掉（同 `rollback_import` 的收尾）。
        // 用 `is_file` 判：撞名的是目录时不能删（那是外部占位，不是我们留下的）。
        let tmp = store.dir.join(format!("{}.json.tmp", task.id));
        if tmp.is_file() {
            if let Err(e) = std::fs::remove_file(&tmp) {
                errors.push(format!("清理 {} 失败：{e}", tmp.display()));
            }
        }
        // 内存索引无论如何都要退回同步前：它是本进程的权威，盘上那份由上面
        // 尽力还原（写不进去的那一条本来就没改到文件）。
        store.tasks.insert(task.id.clone(), task);
    }

    // 本次 persist / mark 出来的 dirty 标记全部撤掉（内存 + 盘标记一起），
    // 否则回滚后的"旧内容"会被当成待推送，下一轮同步把假动作做实。
    let cwd = store.project_root().to_path_buf();
    let marked_during_sync: Vec<String> = store
        .notion_dirty
        .snapshot()
        .into_iter()
        .filter(|id| !dirty_before.contains(id))
        .collect();
    for id in marked_during_sync {
        store.notion_dirty.unmark(&cwd, &id);
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}

pub fn update_task(b: &UiBackend, id: &str, patch: TaskPatch) -> Result<TaskView, ApiError> {
    let artifact_paths = match patch.artifact_paths.clone() {
        None => None,
        Some(None) => Some(None),
        Some(Some(paths)) => Some(Some(
            normalize_artifact_paths(paths).map_err(ApiError::bad_request)?,
        )),
    };
    let mut hook: Option<&str> = None;
    let mut hook_topic: Option<String> = None;
    let mut wt_action: Option<WorktreeAction> = None;
    let mut store = b.tasks.write();
    let now = now_ms();
    {
        let t = store
            .get_mut(id)
            .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?;
        if let Some(title) = patch.title {
            if title.trim().is_empty() {
                return Err(ApiError::bad_request("title 不能为空"));
            }
            t.title = title.trim().to_string();
        }
        if let Some(desc) = patch.description {
            t.description = desc;
        }
        if let Some(p) = patch.priority {
            if !(1..=4).contains(&p) {
                return Err(ApiError::bad_request(format!(
                    "priority 必须在 1-4 之间，收到 {p}"
                )));
            }
            t.priority = p;
        }
        if let Some(labels) = patch.labels {
            t.labels = labels;
        }
        if let Some(needs_split) = patch.needs_split {
            // 规划字段（与 title / labels 同级，不走状态机、不记 history）：
            // 手工建的任务得能事后补打/撤掉「还需继续拆」，否则拆分入口
            // 只对导入任务可见。
            t.needs_split = needs_split;
        }
        if let Some(paths) = patch.paths {
            // 归一化：去空白、丢空串、去重（保持首次出现顺序）。派发时
            // 的范围互斥按前缀比较，空串会匹配一切，必须挡在入口。
            t.paths = normalize_paths(paths);
        }
        if let Some(paths) = artifact_paths {
            t.artifact_paths = paths;
        }
        if let Some(sched) = patch.scheduled_at {
            t.scheduled_at = sched;
        }
        if let Some(iso) = patch.isolated {
            t.isolated = iso;
        }
        if let Some(tt) = patch.task_type {
            match tt.as_deref().map(str::trim) {
                None => t.task_type = None,
                Some("") => t.task_type = None,
                Some(name) => {
                    let reg = crate::task_types::TaskTypeRegistry::load(&b.cwd);
                    if !reg.is_known(name) {
                        return Err(ApiError::bad_request(format!("unknown task_type '{name}'")));
                    }
                    t.task_type = Some(name.to_string());
                }
            }
        }
        if let Some(wf) = patch.workflow {
            if let Some(name) = &wf {
                if !crate::workflows::exists(&b.cwd, name) {
                    return Err(ApiError::bad_request(format!("unknown workflow '{name}'")));
                }
            }
            t.workflow = wf;
        }
        if let Some(state) = patch.state {
            if !Task::is_known_state(&state) {
                return Err(ApiError::bad_request(format!("未知状态 {state:?}")));
            }
            // 手动改状态放宽（不做严格流转白名单），但必须记 history。
            let prev = t.state.clone();
            t.set_state(&state, "user", None, now);
            // 改 state 为非 todo 时清排期。
            if t.state != "todo" {
                t.scheduled_at = None;
            }
            // 用户手动把任务移出就绪列（backlog/cancelled/…）→ 撤销
            // 「待派发」，否则 scheduler 会把用户刚收回的任务又派出去。
            if t.state != "todo" && t.state != "rework" {
                t.dispatch_pending = false;
            }
            // 生命周期钩子：进入 merging/done 时自动执行对应 workflow。
            if state != prev {
                match state.as_str() {
                    "merging" => hook = Some("merge"),
                    "done" => hook = Some("task_archive"),
                    _ => {}
                }
                // 隔离工作树的收尾（Phase 2）。**合并挂在 `done` 而不是
                // `merging`**：
                // - `merging` = 合并准备（`merge` 钩子在**树里**跑验证、出提交
                //   包），不动 base——状态名就是这个意思；
                // - `done` = 真正合并回 base + 回收工作树；
                // - `cancelled` → 只回收，**保留分支**（取消一个还有未合并提交
                //   的任务不该静默销毁那些提交）。
                //
                // 为什么不在 `merging` 就合并：那样机械合并会排在 LLM 验证流之后
                // ——模型不可用、或流程停在等人拍板时，合并被无限期拖住，而用户
                // 点批准的意思就是"把它合进去"。拆开之后合并只由「标记完成」这个
                // 用户动作触发，永远不受模型状态影响。
                if t.worktree.is_some() {
                    match state.as_str() {
                        "done" => wt_action = Some(WorktreeAction::Merge),
                        "cancelled" => {
                            wt_action = Some(WorktreeAction::Cleanup { keep_branch: true })
                        }
                        _ => {}
                    }
                }
            }
        }
        t.updated_at = now;
        if hook.is_some() {
            hook_topic = Some(build_hook_topic(t));
        }
    }
    // depends_on 要跨任务校验（存在性 / 父子 / 成环），拿不到 &mut Task
    // 的作用域里做不了——放到上面的块外，用 store 级方法整体替换。
    if let Some(deps) = patch.depends_on {
        store
            .set_depends_on(id, deps)
            .map_err(ApiError::bad_request)?;
    }
    store.persist(id).map_err(ApiError::internal)?;
    // 父子联动：本次变更若使子任务全部 done，父任务自动完成。
    {
        let snap = store.get(id).expect("刚 persist 的任务必然存在").clone();
        maybe_complete_parent(&mut store, &snap, now);
    }
    let t = store.get(id).expect("刚 persist 的任务必然存在");
    let view = store.view(t);
    drop(store);
    // 生命周期钩子 + 工作树收尾的编排。两条路，分别对应两个状态：
    //
    // - `merging`（钩子 `merge`，无工作树动作）：钩子跑在**工作树里**——它要跑
    //   测试套件，跑主仓等于验证一份还没合并的工作区。
    // - `done`（工作树动作 `Merge` + 钩子 `task_archive`）：**先合并再归档**。
    //   合并完树就回收了，归档只能跑在主仓——而此时改动已经在主仓里，归档
    //   看到的正是最终状态。
    let worktree_root = view
        .task
        .worktree
        .as_ref()
        .map(|w| w.root.clone())
        .filter(|r| r.is_dir());
    match (hook, hook_topic, wt_action) {
        // done：合并 → 回收 → 归档（顺序不能反，归档要看合并后的主仓）
        (hook, topic, Some(action @ WorktreeAction::Merge)) => {
            spawn_worktree_action_then_hook(b, id, action, hook, topic);
        }
        // 有钩子、无合并动作（merging / 其它）：钩子跑在树里（有树的话）
        (Some(wf_name), Some(topic), action) => {
            let run_cwd = worktree_root.unwrap_or_else(|| b.cwd.clone());
            spawn_lifecycle_hook(b, id, wf_name, topic, run_cwd, action);
        }
        // 只有工作树动作（cancelled）
        (_, _, Some(action)) => spawn_worktree_action(b, id, action),
        _ => {}
    }
    Ok(view)
}

/// 先做工作树动作（合并 + 回收），**再**跑生命周期钩子。
///
/// 用于 `done`：归档要总结的是"最终进了 base 的东西"，而合并完树就没了，
/// 所以钩子只能在主仓跑、且必须排在合并之后。
fn spawn_worktree_action_then_hook(
    b: &UiBackend,
    id: &str,
    action: WorktreeAction,
    hook: Option<&str>,
    topic: Option<String>,
) {
    let b2 = b.clone();
    let id2 = id.to_string();
    let hook = hook.map(str::to_string);
    tokio::spawn(async move {
        run_worktree_action(&b2, &id2, action).await;
        if let (Some(wf_name), Some(topic)) = (hook, topic) {
            // 合并后工作树已回收 → 钩子跑主仓（改动此时就在主仓里）。
            let cwd = b2.cwd.clone();
            spawn_lifecycle_hook(&b2, &id2, &wf_name, topic, cwd, None);
        }
    });
}

/// 隔离工作树的收尾动作（状态迁移触发，后台执行）。
#[derive(Debug, Clone, Copy)]
enum WorktreeAction {
    /// 合并回 base 分支，成功后回收工作树。
    Merge,
    /// 直接回收。`keep_branch` = 保留任务分支（未合并的提交还拿得到）。
    Cleanup { keep_branch: bool },
}

/// 后台执行工作树收尾：git 操作是秒级阻塞调用，不能挡住 HTTP 处理。
///
/// 结果一律写进任务 history（看板可见）：合并成功记提交 SHA，冲突记冲突详情
/// 与"工作树/分支保留在哪"。冲突时**不改状态**——任务停在 `merging` 等人处置，
/// 这是唯一诚实的处理方式（自动硬解冲突会丢改动）。
fn spawn_worktree_action(b: &UiBackend, id: &str, action: WorktreeAction) {
    let b = b.clone();
    let id = id.to_string();
    tokio::spawn(async move { run_worktree_action(&b, &id, action).await });
}

/// [`spawn_worktree_action`] 的同体实现（可 await），供生命周期钩子跑完后
/// **串联**调用——两者并发会出两种错：钩子在主仓验证一份还没合并的改动，
/// 以及清理把钩子脚下的工作树删掉（cwd 消失，工具全报错）。
async fn run_worktree_action(b: &UiBackend, id: &str, action: WorktreeAction) {
    {
        match action {
            WorktreeAction::Merge => match merge_task_worktree(b, id).await {
                Ok(None) => {}
                Ok(Some(sha)) => {
                    {
                        let mut store = b.tasks.write();
                        if let Some(t) = store.get_mut(id) {
                            let short: String = sha.chars().take(10).collect();
                            t.push_note(
                                "worktree",
                                format!("隔离工作树已合并回 base（提交 {short}）"),
                                now_ms(),
                            );
                        }
                        let _ = store.persist(id);
                    }
                    // 合并成功 → 树没用了，回收（分支也删：提交已在 base 里）。
                    cleanup_task_worktree(b, id, false).await;
                }
                Err(e) => {
                    let info = b.tasks.read().get(id).and_then(|t| t.worktree.clone());
                    let mut store = b.tasks.write();
                    if let Some(t) = store.get_mut(id) {
                        let where_ = info
                            .map(|i| {
                                format!("工作树保留在 {}，分支 {}", i.root.display(), i.branch)
                            })
                            .unwrap_or_default();
                        t.push_note(
                            "worktree",
                            format!("⚠️ 合并回 base 失败（需人工处置）：{e}。{where_}"),
                            now_ms(),
                        );
                    }
                    let _ = store.persist(id);
                }
            },
            WorktreeAction::Cleanup { keep_branch } => {
                cleanup_task_worktree(b, id, keep_branch).await;
            }
        }
    }
}

/// 钩子工作流的 topic：任务本体 + 最近的审查/回报记录（取末尾控制长度）。
fn build_hook_topic(t: &Task) -> String {
    let mut topic = format!("[任务 {}] {}\n描述：{}\n", t.id, t.title, t.description);
    let notes: Vec<String> = t
        .history
        .iter()
        .rev()
        .filter_map(|h| h.note.clone())
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if !notes.is_empty() {
        topic.push_str(&format!("\n【执行与审查记录】\n{}", notes.join("\n---\n")));
    }
    tail_chars(&topic, 4000)
}

/// 进入 merging/done 时后台执行对应 workflow（merge / task_archive）。
/// 结果记入任务历史（actor=workflow 名），**不改变状态**——merging→done
/// 的推进与 commit 动作仍由人完成。task_archive 额外把产出写入
/// `.latte/tasks/archive/<id>.md`。
fn spawn_lifecycle_hook(
    b: &UiBackend,
    id: &str,
    wf_name: &str,
    topic: String,
    // 钩子 workflow 的工作目录：隔离任务传它的 worktree 根。`merge` 钩子会跑
    // 测试套件，必须跑在**改动所在的树**里——跑主仓等于验证一份还没合并的
    // 工作区，`task_archive` 也一样（要总结的是这次的改动）。
    run_cwd: PathBuf,
    // 钩子跑完后串联执行的工作树动作。刻意**串联**而不是并发：合并要在验证
    // 之后，清理要在钩子用完那棵树之后（并发清理会把钩子的 cwd 删掉）。
    then: Option<WorktreeAction>,
) {
    let b = b.clone();
    let id = id.to_string();
    let wf_name = wf_name.to_string();
    tokio::spawn(async move {
        let wf = match load_workflow(&wf_name, &b.cwd) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("[tasks] lifecycle hook load {wf_name}: {e}");
                return;
            }
        };
        // 事件通道：复用最后一次 run 的 session（对话里连续可见），
        // 没有则新建一个观察 session。
        let last_session = {
            let store = b.tasks.read();
            store
                .get(&id)
                .and_then(|t| t.runs.last().map(|r| r.session_id.clone()))
        };
        let (event_tx, session_id) = match &last_session {
            Some(sid) => match api::session_event_sender(&b, sid).await {
                Ok(tx) => (tx, sid.clone()),
                Err(e) => {
                    eprintln!("[tasks] hook session sender {sid}: {}", e.message);
                    return;
                }
            },
            None => {
                let info = match api::create_session(&b).await {
                    Ok(i) => i,
                    Err(e) => {
                        eprintln!("[tasks] hook create session: {}", e.message);
                        return;
                    }
                };
                let _ = api::set_session_label(&b, &info.session_id, &format!("[{id}] {wf_name}"));
                match api::session_event_sender(&b, &info.session_id).await {
                    Ok(tx) => (tx, info.session_id.clone()),
                    Err(e) => {
                        eprintln!("[tasks] hook new session sender: {}", e.message);
                        return;
                    }
                }
            }
        };
        // 复用该 session 的暂停门：用户 ⏸ 时看板派的 workflow 也一起停。
        let agent_pause_gate = api::session_pause_gate(&b, &session_id).await.ok();
        // advisor intervene 暂停门同理：判「等待用户拍板」时流水线 park。
        let advisor_pause = api::session_advisor_pause_gate(&b, &session_id).await.ok();
        // per-turn 取消旗标：生命周期钩子的 workflow 也留终止逃生口。
        let turn_cancel = api::session_turn_cancel_flag(&b, &session_id).await.ok();
        // 配置与 advisor 闸门在**同一次读锁**里取齐（见 workflow_cfg_snapshot）。
        let (merged_cfg, advisor_gate) = b.workflow_cfg_snapshot();
        let ctx = WorkflowRunContext {
            merged: merged_cfg,
            resolver: b.resolver.clone(),
            default_params: GenerateParams::default(),
            cwd: run_cwd,
            artifact_paths: None,
            event_tx,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            turn_cancel_flag: turn_cancel,
            depth: 0,
            // 顶层 run：自己就是嵌套链的根。
            root_wf_id: None,
            agent_pause_gate,
            // 跑在真实 session 事件流上：分派建 subsession、过
            // advisor gate，与 manager 的 delegate 一致。
            subsession_store: Some(b.subsession_store.clone()),
            session_id: Some(session_id.clone()),
            advisor_gate,
            advisor_pause,
            staging: None,
            // 顶层 run 自己建（见 run_workflow_inner），宿主传 None。
            dispatch_budget: None,
            token_budget: None,
        };
        let result = run_workflow(&wf, &topic, &ctx).await;
        // 写锁必须在**内层块**里用完就还：`parking_lot` 的 guard 不是 Send，
        // 跨下面那个 await 持有它会让整个 async block 不 Send、tokio::spawn
        // 直接编译不过（显式 drop 也不行——生成器状态机仍认为它活着）。
        {
            let mut store = b.tasks.write();
            if let Some(t) = store.get_mut(&id) {
                let note = match &result {
                    Ok(s) => format!("{wf_name}：{}", tail_chars(s, 500)),
                    Err(e) => format!("{wf_name} 未完成：{}", tail_chars(e, 300)),
                };
                let now = now_ms();
                t.history.push(HistoryEntry {
                    at: now,
                    from: None,
                    to: t.state.clone(),
                    actor: wf_name.clone(),
                    note: Some(note),
                });
                t.updated_at = now;
            }
            if wf_name == "task_archive" {
                if let Ok(record) = &result {
                    let adir = store.dir.join("archive");
                    if let Err(e) = std::fs::create_dir_all(&adir)
                        .and_then(|_| std::fs::write(adir.join(format!("{id}.md")), record))
                    {
                        eprintln!("[tasks] write archive {id}.md: {e}");
                    }
                }
            }
            if let Err(e) = store.persist(&id) {
                eprintln!("[tasks] persist {id} after hook {wf_name}: {e}");
            }
        }
        // 钩子跑完才动工作树：合并要在验证之后，清理要在钩子用完那棵树之后。
        if let Some(action) = then {
            run_worktree_action(&b, &id, action).await;
        }
    });
}

// ─── 任务隔离工作树（Phase 2） ─────────────────────────────────────

/// 任务是否隔离执行：任务自身声明优先，否则按 `task_type` 的默认。
fn task_is_isolated(cwd: &Path, t: &Task) -> bool {
    if let Some(v) = t.isolated {
        return v;
    }
    crate::task_types::TaskTypeRegistry::load(cwd).isolated_default(t.task_type.as_deref())
}

/// 派发前准备隔离工作树，返回 agent 该用的工作目录。
///
/// `Ok(None)` = 不隔离（类型不需要 / 不是 git 仓库），照旧在项目 cwd 里跑。
/// 建树失败**不阻断派发**：降级成非隔离并在任务 history 记一条——否则一台
/// 没装 git 的机器上整个看板都不能派发了。
async fn prepare_isolation(b: &UiBackend, id: &str) -> Option<PathBuf> {
    use latte_agent_core::task_worktree::TaskWorktree;

    let (want, existing) = {
        let store = b.tasks.read();
        let t = store.get(id)?;
        (task_is_isolated(&b.cwd, t), t.worktree.clone())
    };
    if !want {
        return None;
    }
    // 已有工作树且目录还在 → 直接复用（rework / 续跑同一个任务）。
    if let Some(info) = existing {
        if info.root.is_dir() {
            return Some(info.root);
        }
    }
    let cwd = b.cwd.clone();
    let task_id = id.to_string();
    // git 是秒级阻塞操作，别在 async 执行器线程上跑。
    let created = tokio::task::spawn_blocking(move || {
        let repo_root = TaskWorktree::resolve_repo_root(&cwd)?;
        TaskWorktree::open_or_create(&repo_root, &task_id, None).map(|wt| wt.info().clone())
    })
    .await;
    let info = match created {
        Ok(Ok(info)) => info,
        Ok(Err(e)) => {
            // 非 git 仓库是**正常场景**（用 latte 管非 git 项目），不该刷屏
            // 报错，只在 history 记一次降级原因。
            let mut store = b.tasks.write();
            if let Some(t) = store.get_mut(id) {
                t.push_note(
                    "scheduler",
                    format!("未启用隔离工作树（{e}），本次在项目工作区内执行"),
                    now_ms(),
                );
            }
            let _ = store.persist(id);
            return None;
        }
        Err(e) => {
            eprintln!("[tasks] worktree 任务 panic: {e}");
            return None;
        }
    };
    let root = info.root.clone();
    let branch = info.branch.clone();
    {
        let mut store = b.tasks.write();
        if let Some(t) = store.get_mut(id) {
            t.worktree = Some(info);
            t.push_note(
                "scheduler",
                format!("隔离工作树：{}（分支 {branch}）", root.display()),
                now_ms(),
            );
        }
        let _ = store.persist(id);
    }
    Some(root)
}

/// 把任务的工作树合并回 base 分支。
///
/// `Ok(Some(sha))` = 合并成功（或无改动的空操作）；`Ok(None)` = 该任务没有
/// 工作树（非隔离）；`Err(msg)` = 冲突或 git 失败，**工作树与分支都保留**
/// 给人工处置。
async fn merge_task_worktree(b: &UiBackend, id: &str) -> Result<Option<String>, String> {
    use latte_agent_core::task_worktree::TaskWorktree;
    use latte_agent_core::workspace::MergeMode;

    let Some(info) = b.tasks.read().get(id).and_then(|t| t.worktree.clone()) else {
        return Ok(None);
    };
    let cwd = b.cwd.clone();
    let task_id = id.to_string();
    let res = tokio::task::spawn_blocking(move || {
        let repo_root =
            TaskWorktree::resolve_repo_root(&cwd).map_err(|e| format!("解析仓库根失败：{e}"))?;
        let wt = TaskWorktree::from_info(&repo_root, &task_id, info);
        wt.merge_back(MergeMode::NoFf).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("合并任务 panic：{e}"))?;
    res.map(Some)
}

/// 清理任务的工作树。`keep_branch` = 冲突后保留分支（唯一还能拿到那些提交
/// 的地方）。清理后清空 `Task.worktree`，避免下次派发复用一棵已删的树。
async fn cleanup_task_worktree(b: &UiBackend, id: &str, keep_branch: bool) {
    let Some(info) = b.tasks.read().get(id).and_then(|t| t.worktree.clone()) else {
        return;
    };
    match cleanup_worktree_info(&b.cwd, id, info, keep_branch).await {
        Ok(()) => {
            let mut store = b.tasks.write();
            if let Some(t) = store.get_mut(id) {
                t.worktree = None;
            }
            let _ = store.persist(id);
        }
        Err(e) => eprintln!("[tasks] cleanup worktree {id}: {e}"),
    }
}

/// 按**显式给定的** info 清理（不读 store）。删除任务时任务记录已经没了，
/// 只能靠删除前捕获的信息回收，否则工作树与分支永久残留。
async fn cleanup_worktree_info(
    cwd: &Path,
    task_id: &str,
    info: latte_agent_core::task_worktree::TaskWorktreeInfo,
    keep_branch: bool,
) -> Result<(), String> {
    use latte_agent_core::task_worktree::TaskWorktree;
    let cwd = cwd.to_path_buf();
    let task_id = task_id.to_string();
    tokio::task::spawn_blocking(move || {
        let repo_root = TaskWorktree::resolve_repo_root(&cwd).map_err(|e| e.to_string())?;
        TaskWorktree::from_info(&repo_root, &task_id, info)
            .cleanup(keep_branch)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("cleanup panic: {e}"))?
}

impl TaskStore {
    pub(crate) fn task_owning_worktree(&self, root: &Path) -> Option<String> {
        self.tasks
            .values()
            .find(|task| task.worktree.as_ref().is_some_and(|tree| tree.root == root))
            .map(|task| task.id.clone())
    }
}

/// session 删除时回收它独占的任务工作树。`agent_cwd` = 被删 session 的
/// agent 工作目录；等于项目 cwd（非隔离）、找不到持有它的任务、或仍有其它
/// 存活 session 在用同一棵树（rework 复用）时都不动——误删活树比残留更糟。
/// 树与分支一并删除（`keep_branch = false`），下次派发从当前 HEAD 拉全新树。
pub(crate) async fn reclaim_session_worktree(b: &UiBackend, agent_cwd: &Path) {
    if agent_cwd == b.cwd {
        return;
    }
    if b.sessions
        .read()
        .values()
        .any(|h| h.agent_cwd() == agent_cwd)
    {
        return;
    }
    let owner = b.tasks.read().task_owning_worktree(agent_cwd);
    if let Some(id) = owner {
        cleanup_task_worktree(b, &id, false).await;
    }
}

/// 登记「待派发」：闸挡下来的任务留在 todo，但标记用户已表达过要跑它，/// 由 scheduler 在闸放开后自动续跑。原因同时写进 history（看板可见），
/// 但**同一条原因不重复记**——scheduler 每 5s 重试一次，逐次记 note 会
/// 把 history 刷成几百条同文。
fn mark_dispatch_pending(b: &UiBackend, id: &str, reason: &str) {
    let mut store = b.tasks.write();
    let Some(t) = store.get_mut(id) else { return };
    let already = t.dispatch_pending
        && t.history
            .iter()
            .rev()
            .find_map(|h| h.note.clone())
            .is_some_and(|n| n.contains(reason));
    t.dispatch_pending = true;
    if !already {
        t.push_note("scheduler", format!("等待派发：{reason}"), now_ms());
    }
    if let Err(e) = store.persist(id) {
        eprintln!("[tasks] persist {id} after defer: {e}");
    }
}

/// 派发消息模板（中文；文档 §5 以本函数为准）。
fn build_dispatch_message(
    id: &str,
    title: &str,
    priority: i64,
    description: &str,
    paths: &[String],
    artifact_paths: Option<&[String]>,
    children: &[Task],
) -> String {
    let mut msg = format!("[任务 {id}] {title}\n优先级：P{priority}\n描述：{description}\n");
    if !paths.is_empty() {
        msg.push_str("【输入/涉及范围 task.paths（不代表写权限）】\n");
        for path in paths {
            msg.push_str(&format!("  - {path}\n"));
        }
    }
    if let Some(paths) = artifact_paths {
        msg.push_str("【产物写入边界 task.artifact_paths（引擎强制）】\n");
        if paths.is_empty() {
            msg.push_str("  - 只读：不允许模型写入项目文件\n");
        } else {
            for path in paths {
                msg.push_str(&format!("  - {path}\n"));
            }
        }
    }
    if !children.is_empty() {
        msg.push_str("子任务：\n");
        for (i, c) in children.iter().enumerate() {
            msg.push_str(&format!(
                "  {}. [{}] {}（{}）\n",
                i + 1,
                c.id,
                c.title,
                c.state
            ));
        }
    }
    msg.push_str("请组织团队完成该任务，完成后给出结果摘要。");
    msg
}

/// 任务族上下文：拆分子任务（refine）/派发时注入的**确定性**背景——
/// 祖先链（层级语境：编号体系、粒度参照）+ 兄弟任务边界（paths/
/// depends_on/state）。拆分时 planner 必须看到兄弟的 paths 才能避开
/// 重叠、看到祖先链才能沿用编号体系；这些此前都没给（实测：refine
/// 只带 title+description，「不要自造编号体系」的约束无信息可依）。
///
/// 故意**不带**兄弟任务的 description：注入面只要边界，内容会让
/// planner 被兄弟细节带偏（且控长）。被拆任务本体由调用方自行附上。
///
/// 纯函数数据装配，零 LLM——与 submit_plan_from/require_plan_tasks
/// 同向：确定性工作归引擎，不烧成模型调用。
fn build_family_context(store: &TaskStore, id: &str) -> String {
    let mut out = String::new();
    // 祖先链：沿 parent_id 从根爬到直接父（不含本体）。visited 兜底
    // 异常成环数据，与 check_no_cycle 同款。
    let mut chain: Vec<&Task> = Vec::new();
    {
        let mut visited = std::collections::HashSet::new();
        visited.insert(id.to_string());
        let mut cur = store.get(id).and_then(|t| t.parent_id.clone());
        while let Some(pid) = cur {
            if !visited.insert(pid.clone()) {
                break;
            }
            match store.get(&pid) {
                Some(t) => {
                    chain.push(t);
                    cur = t.parent_id.clone();
                }
                None => break,
            }
        }
        chain.reverse();
    }
    if !chain.is_empty() {
        out.push_str("【父任务链（根 → 直接父，含各层编号语境）】\n");
        for t in &chain {
            out.push_str(&format!("  [{}] {}\n", t.id, t.title));
        }
    }
    // 兄弟任务：同一 parent 下的其他子任务（含已完成的——paths 边界
    // 依然有效）。按 sub_order 排，与看板展示一致。
    let mut siblings: Vec<Task> = store
        .get(id)
        .and_then(|t| t.parent_id.as_ref())
        .map(|pid| {
            store
                .children_of(pid)
                .into_iter()
                .filter(|t| t.id != id)
                .collect()
        })
        .unwrap_or_default();
    siblings.sort_by_key(|t| t.sub_order);
    if !siblings.is_empty() {
        out.push_str(
            "【兄弟任务（paths 边界：拆出的子任务 paths 不得与它们重叠；依赖看 depends_on）】\n",
        );
        for t in &siblings {
            let paths = if t.paths.is_empty() {
                "未声明".to_string()
            } else {
                t.paths.join(", ")
            };
            let artifacts = match &t.artifact_paths {
                None => "未启用".to_string(),
                Some(paths) if paths.is_empty() => "只读".to_string(),
                Some(paths) => paths.join(", "),
            };
            let deps = if t.depends_on.is_empty() {
                String::new()
            } else {
                format!(" depends_on={}", t.depends_on.join(","))
            };
            out.push_str(&format!(
                "  [{}] {}（{}）paths={paths} artifact_paths={artifacts}{deps}\n",
                t.id, t.title, t.state
            ));
        }
    }
    out
}

/// `POST /api/tasks/:id/dispatch` — 立即执行（或 rework 重新派发）：
/// 新建 ui-session → 打 label → 发首条消息给 manager →
/// state → in_progress，runs 追加一条。`actor` ∈ `user` / `scheduler`。
///
/// `mode`：
/// - `redo`（默认）：按任务自身的 workflow 绑定重跑——显式 workflow 优先，
///   否则按 task_type 默认推导；rework 状态重派时保留原 workflow，旧审查
///   反馈仅作为 topic 参考（不强制 rework 定点修复）。适合"改了类型/方向
///   要按新要求重跑"的场景。
/// - `rework`：强制走 `rework` 返工流（理解反馈→定点修复→验证→终审），
///   带审查反馈。适合小修小补、反馈指向明确修复点的场景。
///
/// 绑定了 workflow 的任务（effective ≠ None）不发 manager 消息：
/// 直接在该 session 上跑 `run_workflow`（事件进 session 的 broadcast，
/// SSE/归档照常可见），后台跑完后按 report 语义自动迁移状态
/// （actor=workflow，见 [`apply_workflow_finish`]）。
pub async fn dispatch_task(
    b: &UiBackend,
    id: &str,
    actor: &str,
    mode: &str,
) -> Result<TaskView, ApiError> {
    // 0. 容器分流：**带未完成子任务的父任务不自己跑 workflow**。
    //    否则父任务会把子任务清单当成一段文本塞进 topic、整体跑一遍
    //    自己的 workflow 就收尾（human_review），子任务从未被真正执行
    //    ——这正是「拆分本质没执行成」的根因。这里改为把父任务当作
    //    聚合容器：派发它的 todo 子任务，父任务标记 in_progress 等子任务
    //    全部完成后由 maybe_complete_parent 自动收尾。
    {
        let is_container = {
            let store = b.tasks.read();
            let t = store
                .get(id)
                .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?;
            if t.state != "todo" && t.state != "rework" {
                return Err(ApiError::bad_request(format!(
                    "state {:?} 不可派发（仅 todo/rework 可派发）",
                    t.state
                )));
            }
            is_container_with_pending_children(&store, id)
        };
        if is_container {
            return dispatch_container(b, id, actor).await;
        }
    }

    // 1. 读锁内校验 + 收集消息素材（不持锁跨 await）。
    //    `deferred` 收 409 类拒绝：这类"现在不能跑、稍后能跑"的原因不
    //    直接 return，而是先出读锁、标记 dispatch_pending 再返回错误，
    //    让 scheduler 在闸放开后自动续跑（见 [`scan_and_dispatch`]）。
    let deferred: Option<String> = {
        let store = b.tasks.read();
        // 状态在 step 0 已校验过；这里再确认一次是防两把锁之间被并发改
        // 掉——此时不标 pending，让下面的 400 分支去报"状态不可派发"。
        let dispatchable = store
            .get(id)
            .map(|t| t.state == "todo" || t.state == "rework")
            .unwrap_or(false);
        let unsat = store.unsatisfied_deps(id);
        // 隔离任务**免文件冲突闸**：各写各的 worktree，物理上不可能互相
        // 覆盖，重叠与否都无所谓。依赖闸照旧——先后关系与隔离无关。
        let isolated = store.get(id).is_some_and(|t| task_is_isolated(&b.cwd, t));
        if !dispatchable {
            None
        } else if !unsat.is_empty() {
            let head = unsat
                .iter()
                .take(3)
                .map(|(d, s)| format!("{d}（{s}）"))
                .collect::<Vec<_>>()
                .join("、");
            let more = if unsat.len() > 3 {
                format!("（共 {} 个）", unsat.len())
            } else {
                String::new()
            };
            Some(format!("依赖未完成：{head}{more}，等它们 done 后自动派发"))
        } else if isolated {
            None
        } else if let Some((running_id, why)) = family_running_conflict(&store, id) {
            // 同族文件冲突兜底：同树任务默认并行，只有无法证明不碰同一批
            // 文件时才互斥（双方都声明 paths 且不重叠 → 放行）。
            Some(format!(
                "同族任务 {running_id} 正在执行中且{why}，等它完成后自动派发（或给两边都声明互不重叠的 paths）"
            ))
        } else if let Some((running_id, (mine, theirs))) = path_running_conflict(&store, id) {
            // 跨族文件范围互斥：本任务声明的 paths 与在跑任务重叠时拒绝，
            // 防止两个无亲缘任务并行改同一批文件互相覆盖。
            Some(format!(
                "任务 {running_id} 正在执行中且文件范围重叠（本任务 {mine:?} 与对方 {theirs:?}），等它完成后自动派发"
            ))
        } else {
            None
        }
    };
    if let Some(message) = deferred {
        mark_dispatch_pending(b, id, &message);
        return Err(ApiError {
            status: 409,
            message,
        });
    }
    let (
        title,
        priority,
        description,
        children,
        task_type,
        workflow,
        task_paths,
        task_artifact_paths,
        prev_state,
        recent_notes,
        family_ctx,
    ) = {
        let store = b.tasks.read();
        let t = store
            .get(id)
            .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?;
        if t.state != "todo" && t.state != "rework" {
            return Err(ApiError::bad_request(format!(
                "state {:?} 不可派发（仅 todo/rework 可派发）",
                t.state
            )));
        }
        // 最近的反馈记录（code_review 终审 / workflow 回报），rework 时喂给返工流。
        let notes: Vec<String> = t
            .history
            .iter()
            .rev()
            .filter_map(|h| h.note.clone())
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        (
            t.title.clone(),
            t.priority,
            t.description.clone(),
            store.children_of(id),
            t.task_type.clone(),
            t.workflow.clone(),
            t.paths.clone(),
            t.artifact_paths.clone(),
            t.state.clone(),
            notes,
            build_family_context(&store, id),
        )
    };

    // 2. 隔离工作树（Phase 2）：隔离类任务先备好自己的 worktree，
    //    agent 的工具工作目录指向它，主仓工作区完全不受影响。
    //    `None` = 非隔离 / 非 git 仓库 → 照旧在项目 cwd 里跑。
    let agent_cwd = prepare_isolation(b, id).await;

    // 3. 建 session + label。任何一步失败都不改任务状态。
    let info = api::create_session_in(b, agent_cwd.as_deref()).await?;
    let label = format!("[{id}] {}", title.chars().take(20).collect::<String>());
    api::set_session_label(b, &info.session_id, &label)?;
    // 派发出去的 session 已有工作负载（label + 待跑的派发消息），立即
    // 落盘 meta：否则服务器在「首个可归档事件落盘前」重启，tmp 壳被
    // clean_tmp 清掉，runs[] 里的 session_id 变成 404——「查看对话」
    // 写入失败时保留原任务状态，回收尚未派发的会话。
    if let Err(error) = api::materialize_session(b, &info.session_id).await {
        let _ = api::delete_session(b, &info.session_id).await;
        return Err(error);
    }
    let base_msg = build_dispatch_message(
        id,
        &title,
        priority,
        &description,
        &task_paths,
        task_artifact_paths.as_deref(),
        &children,
    );
    // 任务族上下文（祖先链 + 兄弟 paths 边界）随本体一起下发：子任务
    // 执行时要知道自己在任务树里的位置，paths 声明的避让边界也在此。
    let base_msg = format!("{base_msg}{family_ctx}");

    // 4. workflow 绑定分支：`mode` 决定重做方式。
    //    - "redo"（默认）：**优先按 task_type 默认 workflow 推导**，显式 workflow
    //      仅作兜底（task_type 无默认时才用）。用户改类型=希望跑该类型的流程。
    //    - "rework"：强制走 rework 返工流（带审查反馈），适合小修小补的返工场景。
    let reg = crate::task_types::TaskTypeRegistry::load(&b.cwd);
    let effective = if mode == "redo" {
        // redo：优先 task_type 默认，显式 workflow 仅作兜底
        crate::task_types::effective_workflow_type_first(
            task_type.as_deref(),
            workflow.as_deref(),
            &reg,
        )
    } else {
        crate::task_types::effective_workflow(task_type.as_deref(), workflow.as_deref(), &reg)
    };
    let (wf_name, msg) = if task_type.as_deref() == Some("code2book_article") {
        (
            latte_agent_core::code2book::ARTICLE_WORKFLOW.to_string(),
            base_msg,
        )
    } else if mode == "rework" {
        // 强制返工流：即使 task_type=learn 也走 rework.toml，带审查反馈
        let feedback = if recent_notes.is_empty() {
            String::new()
        } else {
            format!(
                "\n\n【审查反馈与执行历史】\n{}",
                recent_notes.join("\n---\n")
            )
        };
        ("rework".to_string(), format!("{base_msg}{feedback}"))
    } else if let Some(bound) = effective {
        // 按类型重跑（redo）：走 effective workflow，rework 状态时附加反馈参考
        let feedback = if prev_state == "rework" && !recent_notes.is_empty() {
            format!(
                "\n\n【历史审查反馈（仅供参考，按新要求重做）】\n{}",
                recent_notes.join("\n---\n")
            )
        } else {
            String::new()
        };
        (bound.clone(), format!("{base_msg}{feedback}"))
    } else {
        // Ordinary manager sessions and recursive delegates do not yet share
        // the workflow tool boundary. Refuse an explicit hard scope rather
        // than advertise a guarantee that this execution path cannot enforce.
        if task_artifact_paths.is_some() {
            let _ = api::delete_session(b, &info.session_id).await;
            return Err(ApiError::bad_request(
                "artifact_paths requires a task_type/workflow-backed task; ordinary manager dispatch cannot enforce it",
            ));
        }
        // 无绑定 → 走普通 manager 会话
        let feedback = if prev_state == "rework" && !recent_notes.is_empty() {
            format!(
                "\n\n【历史审查反馈（仅供参考，按新要求重做）】\n{}",
                recent_notes.join("\n---\n")
            )
        } else {
            String::new()
        };
        let msg = format!("{base_msg}{feedback}");
        if let Err(e) = api::chat_send(b, Some(&info.session_id), &msg).await {
            // 状态迁移之前失败：session 已 materialize 但任务还是 todo、
            // 没 push run——回收孤儿 session，否则看板「立即执行」仍可点、
            // 重启后依旧（见 workflow 分支同款处理）。
            let _ = api::delete_session(b, &info.session_id).await;
            return Err(e);
        }
        // 无绑定路径：直接跳到状态更新（wf_run = None）
        // 写锁内复查 state：step-0 的校验已释放→await 到这里之间，
        // 另一并发请求可能已把同一任务派成 in_progress 并 push 了 run。
        // 不复查则双派发：双 session、双 token、隔离任务同一 worktree 覆盖。
        let now = now_ms();
        let mut store = b.tasks.write();
        {
            let t = store
                .get_mut(id)
                .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?;
            if t.state != "todo" && t.state != "rework" {
                // 已被并发派发：拒绝；本请求建的 session 留作孤儿无害
                // （重启后 reconcile 也不会动它——只 dispatch 状态回退）。
                return Err(ApiError {
                    status: 409,
                    message: format!("state {:?} 不可派发（已并发被另一请求派发）", t.state),
                });
            }
            t.set_state("in_progress", actor, None, now);
            t.scheduled_at = None;
            // 真派出去了 → 清「待派发」，否则 scheduler 会一直重试它。
            t.dispatch_pending = false;
            t.runs.push(TaskRun {
                session_id: info.session_id.clone(),
                started_at: now,
                ended_at: None,
                result: None,
            });
            t.updated_at = now;
        }
        store.persist(id).map_err(ApiError::internal)?;
        let view = store.view(store.get(id).expect("刚 persist 的任务必然存在"));
        return Ok(view);
    };
    let wf = match load_workflow(&wf_name, &b.cwd) {
        Ok(w) => w,
        Err(e) => {
            // 已建并落盘的 session 没人引用了：回收，免得下拉里堆孤儿。
            let _ = api::delete_session(b, &info.session_id).await;
            return Err(ApiError::bad_request(format!(
                "workflow '{wf_name}' 加载失败：{e}"
            )));
        }
    };
    let event_tx = match api::session_event_sender(b, &info.session_id).await {
        Ok(tx) => tx,
        Err(e) => {
            // 失败在状态迁移之前：session 已建并 materialize，但任务还是
            // todo、runs[] 也没 push。不回收就留下：盘上一个孤儿 session +
            // 任务停在 todo（看板「立即执行」仍可点、重启后依旧）——这正是
            // 「点了立即执行却没记录、重启后又能点」的根因。与上面
            // load_workflow 失败分支同样处理。
            let _ = api::delete_session(b, &info.session_id).await;
            return Err(e);
        }
    };
    // workflow 绑定分支不走 chat_send/submit_input，这里把派发消息
    // 显式记为 session 的用户诉求，否则 advisor 审查拿到空问题。
    if let Err(e) = api::session_record_user_input(b, &info.session_id, &msg).await {
        let _ = api::delete_session(b, &info.session_id).await;
        return Err(e);
    }
    let wf_run = Some((wf, event_tx, Arc::new(AtomicBool::new(false)), msg));

    // 写锁内复查 state：step-0 读锁校验已释放，await 期间另一并发请求
    // 可能已把同一任务派成 in_progress 并 push 了 run。不复查则双派发：
    // 双 session、双 token、隔离任务同一 worktree 覆盖。
    let now = now_ms();
    let (bad_state, gone) = {
        let store = b.tasks.read();
        match store.get(id) {
            Some(t) => (
                (t.state != "todo" && t.state != "rework").then(|| t.state.clone()),
                false,
            ),
            None => (None, true),
        }
    };
    if gone {
        let _ = api::delete_session(b, &info.session_id).await;
        return Err(ApiError::not_found(format!("task {id:?} 不存在")));
    }
    if let Some(state) = bad_state {
        let _ = api::delete_session(b, &info.session_id).await;
        return Err(ApiError {
            status: 409,
            message: format!("state {state:?} 不可派发（已并发被另一请求派发）"),
        });
    }
    // 上面读锁已释放；写锁内再确认一次（两把锁之间无 await，但保持原语义）。
    let mut store = b.tasks.write();
    if store
        .get(id)
        .is_none_or(|t| t.state != "todo" && t.state != "rework")
    {
        return Err(ApiError {
            status: 409,
            message: "state 不可派发（已并发被另一请求派发）".into(),
        });
    }
    {
        let t = store.get_mut(id).expect("刚校验过存在");
        t.set_state("in_progress", actor, None, now);
        t.scheduled_at = None;
        t.dispatch_pending = false;
        t.runs.push(TaskRun {
            session_id: info.session_id.clone(),
            started_at: now,
            ended_at: None,
            result: None,
        });
        t.updated_at = now;
    }
    // 取消旗标与状态迁移同一把写锁登记：abort 永远不会先于登记看到
    // in_progress。
    if let Some((_, _, cancel, _)) = &wf_run {
        store.register_workflow_cancel(id, cancel.clone());
    }
    store.persist(id).map_err(ApiError::internal)?;
    let view = store.view(store.get(id).expect("刚 persist 的任务必然存在"));
    drop(store);

    // 5. 后台跑 workflow（不阻塞 HTTP 响应），跑完自动回报。
    if let Some((wf, event_tx, cancel, msg)) = wf_run {
        let b2 = b.clone();
        let task_id = id.to_string();
        let msg2 = msg.clone();
        // 隔离任务的 workflow 也必须跑在它自己的工作树里，否则 speaker 的
        // 工具写回主仓——隔离只做了一半（会话隔离了、流水线没隔离）。
        let run_cwd = agent_cwd.clone().unwrap_or_else(|| b.cwd.clone());
        let session_guard = api::hold_session_workflow(b, &info.session_id, cancel.clone()).ok();
        tokio::spawn(async move {
            let _session_guard = session_guard;
            // 复用该 session 的暂停门：用户 ⏸ 时这个看板 workflow 也一起停。
            let agent_pause_gate = api::session_pause_gate(&b2, &info.session_id).await.ok();
            let session_id = info.session_id.clone();
            // advisor intervene 暂停门：判「等待用户拍板」时流水线 park。
            let advisor_pause = api::session_advisor_pause_gate(&b2, &session_id).await.ok();
            // per-turn 取消旗标：step 无硬超时，用户点「终止当前任务」
            // 靠它掐掉卡住的 step（否则只能 session 级全杀）。
            let turn_cancel = api::session_turn_cancel_flag(&b2, &session_id).await.ok();
            // 配置与 advisor 闸门在**同一次读锁**里取齐（见 workflow_cfg_snapshot）。
            let (merged_cfg, advisor_gate) = b2.workflow_cfg_snapshot();
            let ctx = WorkflowRunContext {
                merged: merged_cfg,
                resolver: b2.resolver.clone(),
                default_params: GenerateParams::default(),
                cwd: run_cwd.clone(),
                artifact_paths: task_artifact_paths.clone(),
                event_tx: event_tx.clone(),
                cancel_flag: cancel.clone(),
                turn_cancel_flag: turn_cancel.clone(),
                depth: 0,
                // 顶层 run：自己就是嵌套链的根。
                root_wf_id: None,
                agent_pause_gate: agent_pause_gate.clone(),
                // 跑在真实 session 事件流上：分派建 subsession、过
                // advisor gate，与 manager 的 delegate 一致。
                subsession_store: Some(b2.subsession_store.clone()),
                session_id: Some(session_id.clone()),
                advisor_gate,
                advisor_pause: advisor_pause.clone(),
                staging: None,
                // 顶层 run 自己建（见 run_workflow_inner），宿主传 None。
                dispatch_budget: None,
                token_budget: None,
            };
            let result = run_workflow(&wf, &msg2, &ctx).await;
            // 开发流跑完（非 code_review 本身）→ 链式自动审查。
            //
            // 但**没有代码改动就不审**：`explore` / `learn` 这类纯探索流
            // 产出的是文档结论，`git diff` 是空的，套上 4 步 code_review
            // 只会让 programmer/reviewer/tester 围着一份文档空转，并把
            // 行号错位当成 blocking（实测实录：explore 之后
            // 自动链了 code_review，首步 programmer 就说「该任务是探索
            // 任务…git diff 是空的，没有源码改动」）。
            // 判据必须落在**执行所在的工作树**：隔离任务的改动都在 worktree
            // 里，拿主仓去看 `git status` 永远是干净的 → 自动代码审查会被
            // 静默跳过（隔离任务从此再没有审查环节）。
            let changed = workspace_has_reviewable_changes(&run_cwd);
            let chain_review = result.is_ok()
                && wf.name != "code_review"
                && wf.name != latte_agent_core::code2book::ARTICLE_WORKFLOW
                && changed != Some(false);
            let dev_summary = result.as_ref().ok().cloned().unwrap_or_default();
            finish_workflow_run(&b2, &task_id, result, &cancel, &session_id);
            if chain_review {
                chain_code_review(
                    &b2,
                    &task_id,
                    msg2,
                    dev_summary,
                    event_tx,
                    agent_pause_gate.clone(),
                    session_id,
                    run_cwd.clone(),
                )
                .await;
            } else if changed == Some(false) {
                // 让「为什么没有自动审查」在看板上可见，而不是静默跳过。
                let mut store = b2.tasks.write();
                if let Some(t) = store.get_mut(&task_id) {
                    t.push_note(
                        "workflow",
                        format!(
                            "跳过自动代码审查：workflow '{}' 未产生代码改动（工作区无\
                             待审查变更），本任务产出为文档/结论类。",
                            wf.name
                        ),
                        now_ms(),
                    );
                    if let Err(e) = store.persist(&task_id) {
                        eprintln!("[tasks] persist {task_id} after skip review: {e}");
                    }
                }
            }
        });
    }
    Ok(view)
}

/// 容器父任务派发：父任务本身**不跑 workflow**，只作为“子任务全部完成
/// 即完成”的聚合节点。
///
/// 动作：
/// 1. 把父任务迁到 `in_progress`（容器标记，附说明），使 scheduler 不再
///    把它当叶子重复挑起；子任务完成后 [`maybe_complete_parent`] 会把它
///    自动收尾到 `done`。
/// 2. 逐个派发它处于 `todo` 的子任务（按 sub_order）。子任务各自带 workflow
///    绑定，走正常的 workflow / manager 派发路径，是真正干活的执行单元。
///    受并发上限与依赖/文件范围约束——被 429/409 挡下的子任务留在 `todo`，
///    由 scheduler 后续补派。
///
/// 幂等：父任务已 `in_progress` 时只补派 `todo` 子任务，不重复迁移状态。
async fn dispatch_container(b: &UiBackend, id: &str, actor: &str) -> Result<TaskView, ApiError> {
    {
        let mut store = b.tasks.write();
        if store.get(id).is_some_and(is_book_container) {
            let now = now_ms();
            let mut ids = vec![id.to_string()];
            ids.extend(store.descendants_of(id));
            for id in ids {
                let Some(task) = store.get_mut(&id) else {
                    continue;
                };
                if matches!(task.state.as_str(), "todo" | "rework") {
                    if is_book_container(task) {
                        task.set_state("in_progress", actor, Some("等待文章通过验收".into()), now);
                    } else if is_book_article(task) {
                        task.dispatch_pending = true;
                    }
                    store.persist(&id).map_err(ApiError::internal)?;
                }
            }
            return Ok(store.view(store.get(id).expect("book task exists")));
        }
    }
    // 1. 父任务迁 in_progress（容器标记）。仅当当前是 todo/rework 时迁移。
    let now = now_ms();
    let child_ids: Vec<String> = {
        let mut store = b.tasks.write();
        let t = store
            .get_mut(id)
            .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?;
        if t.state == "todo" || t.state == "rework" {
            t.set_state(
                "in_progress",
                actor,
                Some("容器任务：派发子任务，等子任务全部完成后自动收尾".into()),
                now,
            );
            t.scheduled_at = None;
            t.updated_at = now;
            store.persist(id).map_err(ApiError::internal)?;
        }
        store
            .children_of(id)
            .into_iter()
            .filter(|c| c.state == "todo")
            .map(|c| c.id)
            .collect()
    };

    // 2. 逐个派发 todo 子任务。子任务派发失败（并发上限 / 依赖未满足 /
    //    范围冲突）不
    //    影响父任务容器状态——留在 todo，scheduler 后续补派。
    for cid in child_ids {
        match Box::pin(dispatch_task(b, &cid, actor, "redo")).await {
            Ok(_) => {}
            Err(e) => {
                eprintln!(
                    "[tasks] container {id}: dispatch child {cid} skipped ({}): {}",
                    e.status, e.message
                );
                // 也记到子任务的 history 上：容器派发的跳过原因（依赖未
                // 满足 / 范围冲突）此前只进 stderr，看板上表现为"子任务
                // 莫名没开跑"，用户无从判断是等依赖还是出错了。
                let mut store = b.tasks.write();
                if let Some(c) = store.get_mut(&cid) {
                    c.push_note("scheduler", format!("未派发：{}", e.message), now_ms());
                }
                if let Err(e) = store.persist(&cid) {
                    eprintln!("[tasks] persist {cid} after skip: {e}");
                }
            }
        }
    }

    let store = b.tasks.read();
    let t = store
        .get(id)
        .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?;
    Ok(store.view(t))
}

/// `POST /api/tasks/:id/refine` 响应：拆分会话的 session id。
#[derive(Serialize, Clone, Debug)]
pub struct RefineTaskResponse {
    pub session_id: String,
}

/// 能否对该任务继续拆分。needs_split=false = 叶子，拆下去只会得到一堆碎活。
#[derive(Debug, PartialEq)]
pub enum RefineError {
    Leaf,
}

pub fn check_refine_allowed(task: &Task) -> Result<(), RefineError> {
    if task.needs_split {
        Ok(())
    } else {
        Err(RefineError::Leaf)
    }
}

/// `POST /api/tasks/:id/refine` — 拆分子任务：新建 ui-session 跑
/// `task_refine` workflow（manager 分析任务后用 plan 工具提交子任务
/// 清单），用户在该 session 的弹窗里勾选导入。**不改变任务状态、不
/// 记 run**——拆分是规划动作不是执行，任务留在原状态等子任务导入。
///
/// 任意层级的任务都可再拆（任务树深度不限），但 `needs_split=false` 的叶子
/// 任务不可拆（[`check_refine_allowed`]）：它已经被判到可直接执行的粒度，
/// 再拆只会得到一堆碎活。执行中（in_progress/merging）的任务不可拆。
pub async fn refine_task(b: &UiBackend, id: &str) -> Result<RefineTaskResponse, ApiError> {
    // 读锁内校验 + 收集消息素材（含任务族上下文：祖先链 + 兄弟边界）。
    let (title, description, family_ctx) = {
        let store = b.tasks.read();
        let t = store
            .get(id)
            .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?;
        // 叶子检查放在最前面（早于建 session 与改历史）：拒掉就不要留下任何
        // 痕迹。409 而不是 400——请求本身没问题，是这个任务当前的状态不允许。
        check_refine_allowed(t).map_err(|RefineError::Leaf| ApiError {
            status: 409,
            message: "叶子任务不可再拆（needs_split=false）；如需继续拆分，先在看板把该任务的 needs_split 置为 true".to_string(),
        })?;
        if t.state == "in_progress" || t.state == "merging" {
            return Err(ApiError::bad_request(format!(
                "state {:?} 不可拆分（执行中的任务请先中止）",
                t.state
            )));
        }
        let family_ctx = build_family_context(&store, id);
        (t.title.clone(), t.description.clone(), family_ctx)
    };

    // 2. workflow 必须在建 session 之前加载成功（失败不改任何状态）。
    let wf = load_workflow("task_refine", &b.cwd)
        .map_err(|e| ApiError::bad_request(format!("workflow 'task_refine' 加载失败：{e}")))?;

    // 3. 建 session + label + 记录用户诉求（advisor 审查要非空问题）。
    let info = api::create_session(b).await?;
    let label = format!("[{id}] 拆分 {}", title.chars().take(20).collect::<String>());
    api::set_session_label(b, &info.session_id, &label)?;
    let msg = format!(
        "[任务拆分 {id}] {title}\n描述：{description}\n{family_ctx}\n请把该任务拆分为可独立执行、可独立验收的子任务，并用 plan 工具一次性提交完整清单（导入后它们将作为 {id} 的子任务出现在任务看板）。"
    );
    let event_tx = api::session_event_sender(b, &info.session_id).await?;

    // 4. 登记 拆分会话 → 父任务 映射（server 侧，页面刷新不丢）+ 任务
    //    历史记一笔（不改状态），方便追溯拆分会话。
    b.refine_parents
        .write()
        .insert(info.session_id.clone(), id.to_string());
    {
        let mut store = b.tasks.write();
        if let Some(t) = store.get_mut(id) {
            // 拆分请求原文（含注入的父链+兄弟摘要）进 history：
            // ① 看板可见 planner 拿到的完整上下文，不再是黑盒；
            // ② 测试可断言族上下文确实注进了拆分请求。
            t.push_note(
                "user",
                format!("已发起拆分（session {}）", info.session_id),
                now_ms(),
            );
            t.push_note("refine", msg.clone(), now_ms());
            if let Err(e) = store.persist(id) {
                eprintln!("[tasks] persist {id} after refine: {e}");
            }
        }
    }

    // 5. 后台跑 workflow（不阻塞 HTTP 响应）；plan 工具会在该 session
    //    广播 PlanProposed，弹窗导入时前端带上 parent_id=id。
    let b2 = b.clone();
    let session_id = info.session_id.clone();
    let task_id = id.to_string();
    tokio::spawn(async move {
        let agent_pause_gate = api::session_pause_gate(&b2, &session_id).await.ok();
        let advisor_pause = api::session_advisor_pause_gate(&b2, &session_id).await.ok();
        // per-turn 取消旗标：任务细化也走多 step 流水线，留终止逃生口。
        let turn_cancel = api::session_turn_cancel_flag(&b2, &session_id).await.ok();
        // 配置与 advisor 闸门在**同一次读锁**里取齐（见 workflow_cfg_snapshot）。
        let (merged_cfg, advisor_gate) = b2.workflow_cfg_snapshot();
        let ctx = WorkflowRunContext {
            merged: merged_cfg,
            resolver: b2.resolver.clone(),
            default_params: GenerateParams::default(),
            cwd: b2.cwd.clone(),
            artifact_paths: None,
            event_tx: event_tx.clone(),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            turn_cancel_flag: turn_cancel,
            depth: 0,
            // 顶层 run：自己就是嵌套链的根。
            root_wf_id: None,
            agent_pause_gate: agent_pause_gate.clone(),
            subsession_store: Some(b2.subsession_store.clone()),
            session_id: Some(session_id.clone()),
            advisor_gate,
            advisor_pause: advisor_pause.clone(),
            staging: None,
            // 顶层 run 自己建（见 run_workflow_inner），宿主传 None。
            dispatch_budget: None,
            token_budget: None,
        };
        let result = run_workflow(&wf, &msg, &ctx).await;
        if let Err(e) = &result {
            eprintln!("[tasks] refine workflow for {task_id} failed: {e}");
        }
        record_refine_outcome(&b2, &task_id, &session_id, result);
    });
    Ok(RefineTaskResponse {
        session_id: info.session_id,
    })
}

/// `POST /api/tasks/dispatch-ready` 响应。
#[derive(Serialize, Clone, Debug)]
pub struct DispatchReadyResponse {
    /// 成功派发：(task_id, session_id)。
    pub dispatched: Vec<(String, String)>,
    /// 跳过（任务留原状态等位）：(task_id, 原因)。
    pub skipped: Vec<(String, String)>,
}

/// 批量派发的默认并发上限（同时 in_progress 的任务数），可用
/// `LATTE_DISPATCH_MAX_CONCURRENT` 环境变量覆盖。
pub const DEFAULT_DISPATCH_MAX_CONCURRENT: usize = 3;

fn dispatch_max_concurrent_from_env() -> usize {
    std::env::var("LATTE_DISPATCH_MAX_CONCURRENT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_DISPATCH_MAX_CONCURRENT)
}

/// `POST /api/tasks/dispatch-ready` — 一键/自动批量派发：全部 todo 任务
/// 按 priority 升序（1 最高，同级按 id 保证确定性）逐个调 [`dispatch_task`]：
///
/// - 当前 in_progress 数已达 `max_concurrent`（None = 读
///   `LATTE_DISPATCH_MAX_CONCURRENT`，缺省 3）→ 该任务及剩余任务全部
///   跳过（reason=并发上限），留 todo 等下一轮；
/// - `dispatch_task` 返回 409（依赖未满足 / 文件范围冲突）→ 跳过记原因，任务留
///   todo 等在跑任务完成；
/// - 其他错误 → 记原因继续。
///
/// 每成功派发一个任务即置 in_progress，因此下一轮迭代的并发计数与
/// paths/同族冲突判断读的都是最新 store，自然生效。`actor` ∈
/// `user`（一键派发）/ `scheduler`。
pub async fn dispatch_ready(
    b: &UiBackend,
    actor: &str,
    max_concurrent: Option<usize>,
) -> DispatchReadyResponse {
    let max = max_concurrent.unwrap_or_else(dispatch_max_concurrent_from_env);
    // 候选快照：todo 任务按 (priority, id) 升序。快照后状态被并发改掉
    // 的任务由 dispatch_task 内部的状态校验兜底（400 → 记原因跳过）。
    let ready: Vec<String> = {
        let store = b.tasks.read();
        let mut v: Vec<(i64, String)> = store
            .list()
            .into_iter()
            .filter(|t| t.state == "todo")
            .map(|t| (t.priority, t.id.clone()))
            .collect();
        v.sort();
        v.into_iter().map(|(_, id)| id).collect()
    };
    let mut resp = DispatchReadyResponse {
        dispatched: Vec::new(),
        skipped: Vec::new(),
    };
    for id in ready {
        let running = b
            .tasks
            .read()
            .list()
            .iter()
            .filter(|t| t.state == "in_progress" && !is_book_container(t))
            .count();
        if running >= max {
            resp.skipped.push((
                id,
                format!("并发上限：已有 {running} 个任务在跑（上限 {max}），等位"),
            ));
            continue;
        }
        match dispatch_task(b, &id, actor, "redo").await {
            Ok(view) => {
                let session_id = view
                    .task
                    .runs
                    .last()
                    .map(|r| r.session_id.clone())
                    .unwrap_or_default();
                resp.dispatched.push((id, session_id));
            }
            Err(e) => {
                resp.skipped.push((id, e.message));
            }
        }
    }
    resp
}

/// agent 自身的簿记目录：它们的增删不构成「代码改动」，不该触发代码审查。
const BOOKKEEPING_PREFIXES: [&str; 4] = [".latte/", ".omc/", ".omp/", ".git/"];

/// 从 `git status --porcelain` 输出判断是否存在**值得审查**的改动。
///
/// 与落盘/进程分离的纯函数，便于单测。规则：逐行取路径，滤掉 agent
/// 簿记目录（`.latte/` 等——每次 run 都会写 trace/task json，若算进去
/// 则「有改动」永真，判据失效）；剩下任何一条即认为有待审查变更。
fn porcelain_has_reviewable_changes(porcelain: &str) -> bool {
    porcelain.lines().any(|line| {
        // porcelain v1 行格式：`XY <path>`，重命名为 `R  old -> new`。
        let path = line.get(3..).unwrap_or("").trim();
        let path = path.rsplit(" -> ").next().unwrap_or(path);
        let path = path.trim_matches('"');
        !path.is_empty() && !BOOKKEEPING_PREFIXES.iter().any(|p| path.starts_with(p))
    })
}

/// 工作区是否存在值得代码审查的改动。
///
/// - `Some(true)`  有待审查变更 → 该链式审查；
/// - `Some(false)` 明确没有（干净工作区）→ 跳过审查；
/// - `None`        无法判定（非 git 仓库 / git 不可用）→ 调用方保守处理
///   （维持链式审查的历史行为，不因探测失败而少审）。
fn workspace_has_reviewable_changes(cwd: &Path) -> Option<bool> {
    let out = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None; // 不是 git 仓库，或 git 报错 → 不做判断
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Some(porcelain_has_reviewable_changes(&text))
}

/// 开发 workflow 跑完（→ human_review）后，在同一 session 自动执行
/// code_review 审查流：机器审查在人工把关之前给出终审意见。
/// 终审拒绝会打回当前 run；其余结论记录在任务历史，保留人工审批。
#[allow(clippy::too_many_arguments)]
async fn chain_code_review(
    b: &UiBackend,
    id: &str,
    dispatch_msg: String,
    dev_summary: String,
    event_tx: tokio::sync::broadcast::Sender<latte_agent_core::controller::ChatEvent>,
    agent_pause_gate: Option<Arc<latte_agent_core::pause_gate::AgentPauseGate>>,
    session_id: String,
    // run_cwd = 执行所在的工作树（隔离任务 = 它的 worktree 根）。审查要看的
    // diff 在那里；用主仓跑审查等于让 reviewer 对着一份没有改动的工作区空转。
    run_cwd: PathBuf,
) {
    let in_review = {
        let store = b.tasks.read();
        store
            .get(id)
            .is_some_and(|t| is_reviewing_run(t, &session_id))
    };
    if !in_review {
        return;
    }
    let wf = match load_workflow("code_review", &b.cwd) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("[tasks] chain code_review load: {e}");
            return;
        }
    };
    let topic = format!(
        "{dispatch_msg}\n\n【执行摘要】\n{}",
        tail_chars(&dev_summary, 1500)
    );
    let advisor_pause = api::session_advisor_pause_gate(b, &session_id).await.ok();
    // per-turn 取消旗标：链式审查也可能卡在某个 step，给用户留逃生口。
    let turn_cancel = api::session_turn_cancel_flag(b, &session_id).await.ok();
    // 配置与 advisor 闸门在**同一次读锁**里取齐（见 workflow_cfg_snapshot）。
    let (merged_cfg, advisor_gate) = b.workflow_cfg_snapshot();
    let ctx = WorkflowRunContext {
        merged: merged_cfg,
        resolver: b.resolver.clone(),
        default_params: GenerateParams::default(),
        cwd: run_cwd,
        artifact_paths: None,
        event_tx,
        cancel_flag: Arc::new(AtomicBool::new(false)),
        turn_cancel_flag: turn_cancel,
        depth: 0,
        // 顶层 run：自己就是嵌套链的根。
        root_wf_id: None,
        agent_pause_gate,
        // 与派发 run 同源：分派建 subsession、过 advisor gate。
        subsession_store: Some(b.subsession_store.clone()),
        session_id: Some(session_id.clone()),
        advisor_gate,
        advisor_pause,
        staging: None,
        // 顶层 run 自己建（见 run_workflow_inner），宿主传 None。
        dispatch_budget: None,
        token_budget: None,
    };
    let result = run_workflow(&wf, &topic, &ctx).await;
    let mut store = b.tasks.write();
    if store
        .get_mut(id)
        .is_some_and(|t| apply_code_review_result(t, &session_id, &result, now_ms()))
    {
        if let Err(e) = store.persist(id) {
            eprintln!("[tasks] persist {id} after code_review: {e}");
        }
    }
}

fn is_reviewing_run(task: &Task, session_id: &str) -> bool {
    task.state == "human_review" && task.runs.last().is_some_and(|r| r.session_id == session_id)
}

fn apply_code_review_result(
    task: &mut Task,
    session_id: &str,
    result: &Result<String, String>,
    now: i64,
) -> bool {
    if !is_reviewing_run(task, session_id) {
        return false;
    }
    let (reject, note) = match result {
        Ok(output) => {
            match parse_verdict_field(output, "VERDICT", &["PASS", "CONDITIONAL", "REJECT"]) {
                Ok(value) => (
                    value == "REJECT",
                    format!("code_review 终审（{value}）：{}", tail_chars(output, 500)),
                ),
                Err(error) => (false, format!("code_review 未完成：{error}")),
            }
        }
        Err(error) => (
            false,
            format!("code_review 未完成：{}", tail_chars(error, 300)),
        ),
    };
    if reject {
        task.set_state("rework", "code_review", Some(note), now);
    } else {
        task.history.push(HistoryEntry {
            at: now,
            from: None,
            to: task.state.clone(),
            actor: "code_review".into(),
            note: Some(note),
        });
    }
    task.updated_at = now;
    true
}

/// 状态变更后的家族联动：直接子任务全部 done → 父任务自动 done
/// （actor=workflow，附说明），然后继续向上冒泡——祖父的直接子任务
/// （含刚收尾的父）若也全部 done，祖父同样收尾，递归直到根。任一层
/// 有子任务 cancelled 或仍非 done → 停在该层，由人决定。
fn maybe_complete_parent(store: &mut TaskStore, child: &Task, now: i64) {
    let mut cur = child.parent_id.clone();
    let mut visited = std::collections::HashSet::new();
    while let Some(parent_id) = cur {
        if !visited.insert(parent_id.clone()) {
            break; // 数据异常成环兜底
        }
        let children = store.children_of(&parent_id);
        if children.is_empty() || !children.iter().all(|c| c.state == "done") {
            return;
        }
        let (changed, next) = {
            let Some(p) = store.get_mut(&parent_id) else {
                return;
            };
            let changed = p.state != "done";
            if changed {
                p.set_state("done", "workflow", Some("全部子任务已完成".into()), now);
            }
            (changed, p.parent_id.clone())
        };
        if changed {
            if let Err(e) = store.persist(&parent_id) {
                eprintln!("[tasks] persist parent {parent_id}: {e}");
            }
        }
        cur = next;
    }
}

/// `ancestor` 是否为 `id` 的祖先（沿 parent 链上爬，visited 防环兜底）。
fn is_ancestor_of(store: &TaskStore, ancestor: &str, id: &str) -> bool {
    let mut visited = std::collections::HashSet::new();
    let mut cur = store.get(id).and_then(|t| t.parent_id.clone());
    while let Some(pid) = cur {
        if pid == ancestor {
            return true;
        }
        if !visited.insert(pid.clone()) {
            break;
        }
        cur = store.get(&pid).and_then(|t| t.parent_id.clone());
    }
    false
}

/// 同家族**文件冲突**检查（v2）：同树拆出的任务默认**可以并行**，
/// 只有在无法证明它们不碰同一批文件时才互斥。家族 = 同一根任务
/// （[`TaskStore::root_of`]）下的整棵任务树（任意深度）。
/// 返回 `(在跑任务 id, 冲突原因)`，无冲突 → None。
///
/// 判据（对家族内每个在跑任务逐个判）：
/// - 有一方**不写项目文件**（见 [`task_writes_nothing`]）→ **放行**；
/// - 双方都声明了 `paths` 且不重叠 → **放行**（各写各的文件）；
/// - 否则（任一方未声明、或声明了但重叠）→ 冲突。
///
/// 为什么保留兜底而不是彻底放开：未声明范围时无法证明两个任务不会写
/// 同一个文件，而共用一棵工作树下的并发写就是静默互相覆盖（v1 因此
/// 一律串行）。真正解决这件事要靠 per-task worktree（Phase 2），在那
/// 之前"声明了范围才允许并行"是可证明的最大放开幅度。
///
/// **顺序约束不再由这里承担**：先后关系一律写 `depends_on`
/// （见 [`TaskStore::unsatisfied_deps`]），本函数只管写冲突。
///
/// 例外：**容器祖先**（被派发任务的祖先节点，作为"子任务全完成即
/// 完成"的聚合节点）处于 in_progress 时，**不阻塞其后代**派发——
/// 否则子任务永远无法开跑（见 [`dispatch_task`] 的容器分流）。
/// 同树其他分支、以及后代在跑反过来阻塞祖先被当叶子派发，仍然有效。
///
/// 只读任务若也参与判据，一本 15 章的学习书会被排成严格串行：每章带
/// 「只读」却因模板共享同一个 `docs/learn` 产物前缀（2026-11-22 linux）。
fn task_conflict_paths(task: &Task) -> Vec<String> {
    if task_writes_nothing(task) {
        return Vec::new();
    }
    let mut paths = task.paths.clone();
    if let Some(artifacts) = &task.artifact_paths {
        for path in artifacts {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
    }
    paths
}

/// 该任务**不会写项目文件**：写冲突判据对它没有意义。
///
/// 与 `latte-agent-core` 的 `plan_task_writes_nothing` 同一套判据（core 不能
/// 反向依赖 ui-server，两处各写一份，注释互相指认）：只读 label、
/// `artifact_paths: []`、或只读 task_type。只读语义的正确载体是「没有写
/// 能力」，而不是「声明了写边界却要求它别撞车」。
fn is_book_container(task: &Task) -> bool {
    matches!(
        task.task_type.as_deref(),
        Some("code2book_book" | "code2book_chapter")
    )
}

fn is_book_article(task: &Task) -> bool {
    task.task_type.as_deref() == Some("code2book_article")
}

// Both dispatch checks must agree. Only a read/read overlap is harmless.
// An article may never write another article's input or output.
fn independent_book_articles(a: &Task, b: &Task) -> bool {
    if !is_book_article(a) || !is_book_article(b) {
        return false;
    }
    let (Some(left), Some(right)) = (&a.artifact_paths, &b.artifact_paths) else {
        return false;
    };
    !left.is_empty()
        && !right.is_empty()
        && first_path_overlap(left, right).is_none()
        && first_path_overlap(left, &b.paths).is_none()
        && first_path_overlap(right, &a.paths).is_none()
}

fn task_writes_nothing(task: &Task) -> bool {
    const MARKERS: &[&str] = &["只读", "readonly", "read-only", "学习", "learning", "调研"];
    task.labels
        .iter()
        .any(|l| MARKERS.iter().any(|m| l.trim().eq_ignore_ascii_case(m)))
        || task
            .artifact_paths
            .as_deref()
            .is_some_and(<[String]>::is_empty)
        || matches!(
            task.task_type.as_deref().map(str::trim),
            Some("learn") | Some("learn_loop") | Some("research")
        )
}

fn family_running_conflict(store: &TaskStore, id: &str) -> Option<(String, String)> {
    let me = store.get(id)?;
    // 自己不写项目文件 → 与谁都能并行（只读任务之间天然共存）。
    if task_writes_nothing(me) {
        return None;
    }
    let root = store.root_of(id);
    std::iter::once(root.clone())
        .chain(store.descendants_of(&root))
        .filter(|oid| oid != id)
        .find_map(|oid| {
            let o = store.get(&oid)?;
            if o.state != "in_progress" || is_book_container(o) {
                return None;
            }
            // 容器祖先在跑只是聚合标记，不阻塞后代派发。
            if is_ancestor_of(store, &oid, id) {
                return None;
            }
            // 对方不写项目文件 → 同样无可覆盖。
            if task_writes_nothing(o) {
                return None;
            }
            if independent_book_articles(me, o) {
                return None;
            }
            let mine_paths = task_conflict_paths(me);
            let other_paths = task_conflict_paths(o);
            match (mine_paths.is_empty(), other_paths.is_empty()) {
                // 双方都声明了范围：只有输入/产物范围真重叠才算冲突。
                (false, false) => {
                    first_path_overlap(&mine_paths, &other_paths).map(|(mine, theirs)| {
                        (
                            o.id.clone(),
                            format!("文件或产物范围重叠（本任务 {mine:?} 与对方 {theirs:?}）"),
                        )
                    })
                }
                // 有一方没声明范围 → 无法证明不冲突，保守串行。
                _ => Some((
                    o.id.clone(),
                    "同族任务未声明 paths/artifact_paths，无法证明不会写同一批文件".to_string(),
                )),
            }
        })
}

/// 任务是否为“容器”：有子任务，且至少一个子任务尚未进入终态
/// （done/cancelled）。容器任务不自己跑 workflow，而是派发子任务、
/// 等子任务全部完成后由 [`maybe_complete_parent`] 自动收尾。
fn is_container_with_pending_children(store: &TaskStore, id: &str) -> bool {
    let children = store.children_of(id);
    !children.is_empty()
        && children
            .iter()
            .any(|c| c.state != "done" && c.state != "cancelled")
}

/// 规范化声明的路径范围：去 `./` 前缀、去尾部 `/`，压掉中间重复的
/// `/`（按路径段重组）。规范化后为空串（如 `"./"`、`"/"`）表示声明
/// 无效，参与判定时被跳过。
fn normalize_declared_path(p: &str) -> String {
    let mut s = p.trim();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.split('/')
        .filter(|seg| !seg.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// a 是否覆盖 b：按**路径段**比较，a == b 或 a 是 b 的祖先目录。
/// `src/foo` 与 `src/foobar` 段不同，不算覆盖（字符串前缀判断会误判）。
fn path_covers(a: &str, b: &str) -> bool {
    let a_segs: Vec<&str> = a.split('/').filter(|s| !s.is_empty()).collect();
    let b_segs: Vec<&str> = b.split('/').filter(|s| !s.is_empty()).collect();
    a_segs.len() <= b_segs.len() && a_segs.iter().zip(&b_segs).all(|(x, y)| x == y)
}

/// 两个范围列表是否重叠：存在一对 (a, b) 满足 a 覆盖 b 或 b 覆盖 a。
/// 任一方为空 → 不冲突（未声明范围，无法证明会互相覆盖）。
#[cfg(test)]
fn paths_overlap(a: &[String], b: &[String]) -> bool {
    first_path_overlap(a, b).is_some()
}

/// 返回第一对重叠路径（双方规范化后的 (a, b)）；无重叠 → None。
fn first_path_overlap(a: &[String], b: &[String]) -> Option<(String, String)> {
    for x in a {
        let x = normalize_declared_path(x);
        if x.is_empty() {
            continue;
        }
        for y in b {
            let y = normalize_declared_path(y);
            if y.is_empty() {
                continue;
            }
            if path_covers(&x, &y) || path_covers(&y, &x) {
                return Some((x, y));
            }
        }
    }
    None
}

/// 跨族文件范围互斥：本任务声明的 paths 与任何 in_progress 任务的
/// paths 重叠时，返回 (冲突任务 id, (本任务路径, 对方路径))。
/// 与同族互斥互补：无亲缘关系的任务并行改同一批文件同样会互相
/// 覆盖，靠显式声明的 paths 拦住。
fn path_running_conflict(store: &TaskStore, id: &str) -> Option<(String, (String, String))> {
    let t = store.get(id)?;
    let mine = task_conflict_paths(t);
    if mine.is_empty() {
        return None;
    }
    store.list().into_iter().find_map(|other| {
        let theirs = task_conflict_paths(&other);
        if other.id == id || other.state != "in_progress" || theirs.is_empty() {
            return None;
        }
        if independent_book_articles(t, &other) {
            return None;
        }
        first_path_overlap(&mine, &theirs).map(|pair| (other.id.clone(), pair))
    })
}

/// 截取尾部至多 n 个字符（workflow 摘要取末尾：结论通常在最后）。
fn tail_chars(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    let start = chars.len().saturating_sub(n);
    chars[start..].iter().collect()
}

/// workflow run 结束时的任务状态迁移（actor=workflow）：
/// Ok → completed → human_review（摘要取末尾 500 字符）；Err →
/// failed → todo；观察到 cancel → aborted → todo。
///
/// `session_id` 是**本次** run 的 session。只有「最后一条 run 未结束
/// 且正是本次 run」才迁移，其余情况一律 no-op（返回 Ok 让调用方照常
/// 清理取消旗标）：
/// - run 已被 [`abort_task`] 收尾 → 不覆盖用户的回退；
/// - 最后一条 run 是**另一次**派发 → 尤其是「中止 → 立刻重新执行」：
///   `run_workflow` 要到下个 step 边界才退出，此时新 run 已经登记，
///   不按 session 匹配就会把刚起来的新 run 标成 aborted、状态打回
///   `todo`，表现为「重新执行秒失败」。
fn apply_workflow_finish(
    store: &mut TaskStore,
    id: &str,
    result: Result<String, String>,
    cancelled: bool,
    now: i64,
    session_id: &str,
) -> Result<(), String> {
    let t = store
        .get_mut(id)
        .ok_or_else(|| format!("task {id:?} 不存在"))?;
    if t.runs
        .last()
        .filter(|r| r.ended_at.is_none() && r.session_id == session_id)
        .is_none()
    {
        return Ok(());
    }
    let (res, summary) = match (result, cancelled) {
        (Ok(s), false) => ("completed", tail_chars(&s, 500)),
        (Ok(_), true) => ("aborted", String::new()),
        (Err(e), false) => ("failed", tail_chars(&e, 500)),
        (Err(e), true) => ("aborted", tail_chars(&e, 500)),
    };
    {
        let run = t.runs.last_mut().expect("刚校验过有未结束 run");
        run.ended_at = Some(now);
        run.result = Some(res.to_string());
    }
    let next = if res == "completed" {
        "human_review"
    } else {
        "todo"
    };
    let note = if summary.trim().is_empty() {
        None
    } else {
        Some(summary)
    };
    t.set_state(next, "workflow", note, now);
    t.updated_at = now;
    Ok(())
}

/// 把「拆分（refine）」workflow 的最终结果回写任务看板。
///
/// 为什么必需：`refine_task` 此前只把失败打到 stderr，看板永远停在
/// 「已发起拆分（session …）」这一条 note 上。于是 workflow 挂掉时用户
/// 在界面上看不到任何异常，只会困惑「怎么不弹窗添加子任务」——
/// 实测实录：`task_refine` 的 gate 撞 `max_iterations=2`
/// 判 Failed，`submit` 步没执行、`plan` 没被调用、弹窗没出现，而看板
/// 上零痕迹。成功也记一笔：若成功却没弹窗，说明本次没产出可提交清单，
/// 这同样需要让用户看见。
///
/// 只记 note、**不动状态**：拆分不改变任务本身的生命周期状态。
fn record_refine_outcome(
    b: &UiBackend,
    task_id: &str,
    session_id: &str,
    result: Result<String, String>,
) {
    let note = refine_outcome_note(session_id, &result);
    let mut store = b.tasks.write();
    if let Some(t) = store.get_mut(task_id) {
        t.push_note("workflow", note, now_ms());
        if let Err(e) = store.persist(task_id) {
            eprintln!("[tasks] persist {task_id} after refine outcome: {e}");
        }
    }
}

/// 拆分结果的看板文案（与落盘分离，便于单测）。
fn refine_outcome_note(session_id: &str, result: &Result<String, String>) -> String {
    match result {
        // 截断：workflow 的错误摘要可能很长（含最后一次产出摘要），
        // 看板只留可读的开头，完整内容在 session / workflow-runs 日志里。
        Err(e) => {
            let reason: String = e.chars().take(300).collect();
            format!("拆分失败（session {session_id}）：{reason}")
        }
        Ok(_) => format!(
            "拆分流程已完成（session {session_id}）。若未出现导入弹窗，说明本次未产出\
             可提交的子任务清单，可重新发起拆分。"
        ),
    }
}

/// 后台 workflow 跑完后的收尾：迁移状态 + 落盘 + 清取消旗标。
/// 任务已被删 / persist 失败只记日志（都是正常竞态或锦上添花）。
fn finish_workflow_run(
    b: &UiBackend,
    id: &str,
    result: Result<String, String>,
    cancel: &Arc<AtomicBool>,
    session_id: &str,
) {
    let cancelled = cancel.load(Ordering::SeqCst);
    let mut store = b.tasks.write();
    // 只清理**自己**的取消旗标。「中止 → 立刻重新执行」时表里已是新 run
    // 的旗标，无条件 remove 会让新 run 从此中止不掉（abort 走到
    // take_workflow_cancel → None → 误对 workflow session 调 chat_abort）。
    if let Some(flag) = store.take_workflow_cancel(id) {
        if !Arc::ptr_eq(&flag, cancel) {
            store.register_workflow_cancel(id, flag);
        }
    }
    let mut result = result;
    let mut book_path = None;
    if let Some(task) = store.get(id).filter(|task| is_book_article(task)) {
        if !cancelled
            && task
                .runs
                .last()
                .is_some_and(|run| run.ended_at.is_none() && run.session_id == session_id)
        {
            if let Ok(output) = &result {
                let path = latte_agent_core::code2book::article_output_path(&task.description);
                book_path = path.filter(|path| {
                    output
                        .lines()
                        .any(|line| line.strip_prefix("BOOK_ARTICLE: ") == Some(path.as_str()))
                        && b.cwd.join(path).is_file()
                });
                if book_path.is_none() {
                    result = Err("文章未通过发布文件校验".into());
                }
            }
        }
    }
    if let Err(e) = apply_workflow_finish(&mut store, id, result, cancelled, now_ms(), session_id) {
        eprintln!("[tasks] workflow finish {id}: {e}");
        return;
    }
    let done_article = book_path.and_then(|path| {
        let task = store.get_mut(id)?;
        task.doc_path = Some(path);
        task.set_state(
            "done",
            "workflow",
            Some("文章经过机械检查和初学者审读，已发布".into()),
            now_ms(),
        );
        Some(task.clone())
    });
    if let Err(e) = store.persist(id) {
        eprintln!("[tasks] persist {id} after workflow finish: {e}");
    }
    if let Some(article) = done_article {
        maybe_complete_parent(&mut store, &article, now_ms());
    }
}

/// `POST /api/tasks/:id/abort` — 中止执行：对当前 run 的 session 调
/// 现有 `chat_abort`，run 补 ended_at/result=aborted，state → todo。
///
/// **没有进行中 run 的 in_progress 任务同样可以中止**，此前这里直接报
/// 400「没有进行中的 run」，制造了两类中止不掉的死状态：
/// 1. **容器父任务**：[`dispatch_container`] 只把父任务迁 `in_progress`
///    作聚合标记、**不 push run**（干活的是子任务）。于是父任务永远
///    400，只能等子任务全部 done 才由 [`maybe_complete_parent`] 收尾
///    ——中途想停下来无路可走（实测实录）。这里改为：
///    容器的「中止」= 递归中止它在跑的子任务，自己回 `todo`。
/// 2. **服务重启后遗留的 `in_progress`**：进程没了，run 的 ended_at
///    还是 None、内存里也没有取消旗标；此时中止只是状态回退，无 run
///    可收尾也应当成功。
pub async fn abort_task(b: &UiBackend, id: &str) -> Result<TaskView, ApiError> {
    // 1. 读锁内取材：本任务的在跑 run（可能没有）+ 在跑的子任务。
    let (session_id, running_children) = {
        let store = b.tasks.read();
        let t = store
            .get(id)
            .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?;
        if t.state != "in_progress" {
            return Err(ApiError::bad_request(format!(
                "state {:?} 不可中止（仅 in_progress）",
                t.state
            )));
        }
        let sid = t
            .runs
            .last()
            .filter(|r| r.ended_at.is_none())
            .map(|r| r.session_id.clone());
        let kids: Vec<String> = store
            .children_of(id)
            .into_iter()
            .filter(|c| c.state == "in_progress")
            .map(|c| c.id)
            .collect();
        (sid, kids)
    };

    // 2. 容器父任务：中止 = 逐个中止在跑的子任务（它们才是真正的执行
    //    单元）。子任务中止失败不阻塞父任务回退——否则父任务又卡住了。
    //    任务树任意深度：abort_task 自身递归处理在跑子任务的子树。
    for cid in &running_children {
        if let Err(e) = Box::pin(abort_task(b, cid)).await {
            eprintln!(
                "[tasks] abort {id}: 子任务 {cid} 中止失败（{}）：{}",
                e.status, e.message
            );
        }
    }

    // 3. 有 run 才需要掐执行体。workflow run：置取消旗标（run_workflow 在
    //    下一个 step/speaker 边界退出，随后 finish_workflow_run 认出 run
    //    已被下方收尾便不再重复迁移）。workflow 不占 chat turn，chat_abort
    //    只会误杀托管 session 的 controller，故跳过。经典 run 维持原语义：
    //    session 可能已被用户删掉，中止失败不阻塞任务状态回退。
    if let Some(session_id) = &session_id {
        let wf_cancel = b.tasks.write().take_workflow_cancel(id);
        if let Some(flag) = wf_cancel {
            flag.store(true, Ordering::SeqCst);
            // 旗标只在 step 边界生效；正在跑的 LLM step 靠 per-turn 取消掐掉，
            // 否则状态已回 todo、旧 step 仍在烧 token 并写同一棵工作树。
            let _ = api::chat_cancel_turn(b, Some(session_id)).await;
        } else {
            let _ = api::chat_abort(b, Some(session_id)).await;
        }
    }

    let now = now_ms();
    let mut store = b.tasks.write();
    apply_abort_finish(&mut store, id, running_children.len(), now)
        .map_err(|e| ApiError::not_found(e))?;
    store.persist(id).map_err(ApiError::internal)?;
    let t = store.get(id).expect("刚 persist 的任务必然存在");
    Ok(store.view(t))
}

/// abort 的落盘部分：收尾未结束的 run（如果有）、state → todo。
/// 与网络/取消旗标解耦，便于单测容器与「无 run」两条路径。
fn apply_abort_finish(
    store: &mut TaskStore,
    id: &str,
    aborted_children: usize,
    now: i64,
) -> Result<(), String> {
    let t = store
        .get_mut(id)
        .ok_or_else(|| format!("task {id:?} 不存在"))?;
    let had_run = match t.runs.last_mut().filter(|r| r.ended_at.is_none()) {
        Some(run) => {
            run.ended_at = Some(now);
            run.result = Some("aborted".to_string());
            true
        }
        None => false,
    };
    let note = if aborted_children > 0 {
        format!("中止执行（容器任务：已中止 {aborted_children} 个在跑子任务）")
    } else if had_run {
        "中止执行".to_string()
    } else {
        "中止执行（无进行中的 run，仅回退状态）".to_string()
    };
    t.set_state("todo", "user", Some(note), now);
    // 用户主动中止 = 收回"要跑这个任务"的意思：清掉待派发，否则 scheduler
    // 5s 后又把它派出去，表现为"点了中止还在跑"。
    t.dispatch_pending = false;
    t.updated_at = now;
    // 隔离工作树**刻意保留**：中止后任务回 todo，重新派发会复用同一棵树，
    // 中止前干到一半的活还在。真要丢弃就取消任务（cleanup 留分支）。
    Ok(())
}

/// `POST /api/tasks/:id/resume` — 重试执行：让任务绑定的执行 session 从断点
/// 续跑。**任务状态不变**（仍是 `in_progress`，run 的 `ended_at` 保持 None）——
/// 重试是让同一个 run 的执行体重新跑起来，不是新开一个 run。
///
/// 适用场景：服务重启/网络/模型故障导致执行中断，session 文件还在盘上
/// （dispatch 时已 materialize）。workflow 任务从 checkpoint 跳过已完成
/// step 续跑；经典 chat 任务恢复其 controller/gate。底层走
/// [`api::chat_resume_session`]——它与「重启后点继续」是同一条路径，已处理
/// `last_failed_workflow` seed、checkpoint 校验、at-most-one guard。
///
/// 与 [`abort_task`] 正交：重试是「续上这次执行」，中止是「放弃这次执行回
/// todo 重派」。
pub async fn resume_task(b: &UiBackend, id: &str) -> Result<TaskView, ApiError> {
    // 1. 读锁校验 + 取绑定的 session。
    let session_id = {
        let store = b.tasks.read();
        let t = store
            .get(id)
            .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?;
        if t.state != "in_progress" {
            return Err(ApiError::bad_request(format!(
                "state {:?} 不可重试（仅 in_progress）",
                t.state
            )));
        }
        t.runs
            .last()
            .filter(|r| r.ended_at.is_none())
            .map(|r| r.session_id.clone())
            .ok_or_else(|| {
                ApiError::bad_request(
                    "没有进行中的 run 可重试（session 可能已被中止/删除，请改用中止回 todo）"
                        .to_string(),
                )
            })?
    };

    // 2. 让绑定的 session 从断点续跑。session 已被删 → 404，提示用户改走
    //    中止（语义：执行体没了，只能放弃这次 run）。
    api::chat_resume_session(b, Some(&session_id))
        .await
        .map_err(|e| {
            if e.status == 404 {
                ApiError::bad_request(format!(
                "绑定的执行 session {session_id} 已不存在，无法续跑——请「中止」回 todo 后重新派发"
            ))
            } else {
                e
            }
        })?;

    // 3. 记 history（状态不变）。actor=user：重试是人触发的恢复动作。
    let now = now_ms();
    let mut store = b.tasks.write();
    {
        let t = store
            .get_mut(id)
            .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?;
        t.push_note(
            "user",
            format!("重试执行：断点续跑 session {session_id}"),
            now,
        );
        t.updated_at = now;
    }
    store.persist(id).map_err(ApiError::internal)?;
    let t = store.get(id).expect("刚 persist 的任务必然存在");
    Ok(store.view(t))
}

/// `GET /api/tasks/:id/worktree-diff` — 隔离任务的改动预览。
///
/// 存在的理由：隔离任务的改动全在它自己的工作树里，用户在看板上点「批准」
/// （= 触发合并回 base）之前**看不到自己在批什么**——只能看 workflow 的文字
/// 摘要，而文字摘要恰恰最容易与实际改动不符。
///
/// 没有工作树（非隔离任务 / 已合并回收）→ `Ok(None)`，前端不渲染该区块。
pub async fn task_worktree_diff(
    b: &UiBackend,
    id: &str,
) -> Result<Option<latte_agent_core::task_worktree::WorktreeDiff>, ApiError> {
    use latte_agent_core::task_worktree::TaskWorktree;

    let Some(info) = b
        .tasks
        .read()
        .get(id)
        .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?
        .worktree
        .clone()
    else {
        return Ok(None);
    };
    let cwd = b.cwd.clone();
    let task_id = id.to_string();
    // git 是阻塞调用；diff 在大改动上能到几十毫秒，别占着 async 线程。
    tokio::task::spawn_blocking(move || {
        let repo_root = TaskWorktree::resolve_repo_root(&cwd)
            .map_err(|e| ApiError::internal(format!("解析仓库根失败：{e}")))?;
        TaskWorktree::from_info(&repo_root, &task_id, info)
            .diff_summary(WORKTREE_DIFF_MAX_FILES)
            .map(Some)
            .map_err(|e| ApiError::internal(format!("读取工作树改动失败：{e}")))
    })
    .await
    .map_err(|e| ApiError::internal(format!("diff 任务 panic：{e}")))?
}

/// 改动预览最多列多少个文件。总数照实回报（`file_count`），前端显示「还有 N 个」。
/// 上限存在的理由：一次大重构能改上千个文件，全塞进 HTTP 响应只会拖慢抽屉。
const WORKTREE_DIFF_MAX_FILES: usize = 40;

// ─── Workflow 执行流水（任务级） ─────────────────────────────────

/// 单条 step 的 checkpoint 记录（与 `latte_agent_core::workflow::CheckpointRecord`
/// 同形，但只取 UI 需要的字段；时间戳单位是**秒**）。
#[derive(Debug, Clone, Serialize)]
pub struct TaskWorkflowRunStep {
    pub step_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_key: Option<String>,
    /// step 产出全文（详情接口才填，列表接口为节省流量置空）。
    pub output: String,
    /// unix 秒。
    pub finished_at: u64,
}

/// 一条 workflow run 的列表视图（`GET /api/tasks/:id/workflow-runs` 返回数组元素）。
#[derive(Debug, Clone, Serialize)]
pub struct TaskWorkflowRunSummary {
    pub wf_id: String,
    pub workflow_name: String,
    /// 首行 meta 的 topic 截断预览（≤200 字符）。
    pub topic_preview: String,
    /// unix 秒。
    pub started_at: u64,
    /// run 所属的 UI session（merge 等 lifecycle hook 复用任务最后一个 run 的 session）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// 已完成的 step 数。
    pub step_count: usize,
    /// 最后一个完成的 step_id（运行中/失败时可用来定位卡点）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_step_id: Option<String>,
    /// 最后一次 step 完成时间（unix 秒）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_finished_at: Option<u64>,
}

/// 一条 workflow run 的完整详情（`GET /api/tasks/:id/workflow-runs/:wf_id`）。
#[derive(Debug, Clone, Serialize)]
pub struct TaskWorkflowRunDetail {
    #[serde(flatten)]
    pub summary: TaskWorkflowRunSummary,
    /// 完整 topic（不截断）。
    pub topic: String,
    /// 按完成顺序的全部 step（含 output 全文）。
    pub steps: Vec<TaskWorkflowRunStep>,
    /// run 里记录的用户回答（learn_loop 之类有交互问答的 workflow）。
    pub answers: Vec<TaskWorkflowRunAnswer>,
}

/// workflow run 中用户在 ask 弹框里给出的回答（`CheckpointRecord::Answer`）。
#[derive(Debug, Clone, Serialize)]
pub struct TaskWorkflowRunAnswer {
    pub role: String,
    pub question: String,
    pub answer: String,
    /// unix 秒。
    pub answered_at: u64,
}

/// 读 `<cwd>/.latte/workflow-runs/<wf_id>.jsonl`，解析成 (summary, detail_parts)。
/// 文件不存在/首行不是 meta → Err(None-ish)；中途坏行跳过。
fn read_workflow_run_jsonl(
    path: &Path,
) -> Result<
    (
        TaskWorkflowRunSummary,
        String,
        Vec<TaskWorkflowRunStep>,
        Vec<TaskWorkflowRunAnswer>,
    ),
    String,
> {
    let raw =
        std::fs::read_to_string(path).map_err(|e| format!("读 {} 失败：{e}", path.display()))?;
    let mut meta: Option<serde_json::Value> = None;
    let mut steps: Vec<TaskWorkflowRunStep> = Vec::new();
    let mut answers: Vec<TaskWorkflowRunAnswer> = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let ty = v.get("type").and_then(|s| s.as_str()).unwrap_or("");
        match ty {
            "meta" => meta = Some(v),
            "step" => {
                let step_id = v
                    .get("step_id")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                let output_key = v
                    .get("output_key")
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string());
                let output = v
                    .get("output")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                let finished_at = v.get("finished_at").and_then(|n| n.as_u64()).unwrap_or(0);
                steps.push(TaskWorkflowRunStep {
                    step_id,
                    output_key,
                    output,
                    finished_at,
                });
            }
            "answer" => {
                answers.push(TaskWorkflowRunAnswer {
                    role: v
                        .get("role")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string(),
                    question: v
                        .get("question")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string(),
                    answer: v
                        .get("answer")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string(),
                    answered_at: v.get("answered_at").and_then(|n| n.as_u64()).unwrap_or(0),
                });
            }
            _ => {}
        }
    }
    let meta = meta.ok_or_else(|| format!("{} 缺 meta 首行", path.display()))?;
    let wf_id = meta
        .get("wf_id")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let workflow_name = meta
        .get("workflow_name")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let topic = meta
        .get("topic")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let started_at = meta.get("started_at").and_then(|n| n.as_u64()).unwrap_or(0);
    let session_id = meta
        .get("session_id")
        .and_then(|s| s.as_str())
        .map(|s| s.to_string());
    let last_step = steps.last();
    let summary = TaskWorkflowRunSummary {
        wf_id,
        workflow_name,
        topic_preview: topic.chars().take(200).collect(),
        started_at,
        session_id,
        step_count: steps.len(),
        last_step_id: last_step.map(|s| s.step_id.clone()),
        last_finished_at: last_step.map(|s| s.finished_at),
    };
    Ok((summary, topic, steps, answers))
}

/// 列出某任务关联的所有 workflow run（按 started_at 升序）。
///
/// 关联口径：run 首行 `meta.session_id` ∈ `task.runs[].session_id`。
/// merge 等 lifecycle hook 刻意复用任务最后一个 run 的 session（见
/// `spawn_lifecycle_hook`），所以同一 session 可能挂多条 run——
/// `learn_loop`/`code_review`/`merge` 会同时出现在一个任务下。
pub fn task_workflow_runs(
    b: &UiBackend,
    id: &str,
) -> Result<Vec<TaskWorkflowRunSummary>, ApiError> {
    let session_ids: std::collections::HashSet<String> = {
        let store = b.tasks.read();
        let t = store
            .get(id)
            .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?;
        t.runs.iter().map(|r| r.session_id.clone()).collect()
    };
    if session_ids.is_empty() {
        return Ok(Vec::new());
    }
    let dir = b.cwd.join(".latte").join("workflow-runs");
    let mut out: Vec<TaskWorkflowRunSummary> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok((summary, _, _, _)) = read_workflow_run_jsonl(&path) else {
                continue;
            };
            let Some(sid) = &summary.session_id else {
                continue;
            };
            if session_ids.contains(sid) {
                out.push(summary);
            }
        }
    }
    out.sort_by_key(|s| s.started_at);
    Ok(out)
}

/// 取某任务下一条 workflow run 的完整详情（含全部 step output 全文）。
/// `wf_id` 必须在任务关联的 run 集合里（先 list 过滤，避免任意 id 读盘）。
pub fn task_workflow_run_detail(
    b: &UiBackend,
    id: &str,
    wf_id: &str,
) -> Result<TaskWorkflowRunDetail, ApiError> {
    // 先 list 过滤：wf_id 必须属于该任务（防止任意路径遍历）。
    let list = task_workflow_runs(b, id)?;
    if !list.iter().any(|s| s.wf_id == wf_id) {
        return Err(ApiError::not_found(format!(
            "task {id:?} 下没有 workflow run {wf_id:?}"
        )));
    }
    let path = b
        .cwd
        .join(".latte")
        .join("workflow-runs")
        .join(format!("{wf_id}.jsonl"));
    let (summary, topic, steps, answers) =
        read_workflow_run_jsonl(&path).map_err(ApiError::internal)?;
    Ok(TaskWorkflowRunDetail {
        summary,
        topic,
        steps,
        answers,
    })
}

/// `POST /api/tasks/:id/report` — manager 回报：run 补 ended_at/result；
/// completed → human_review，其他 → todo。history actor=manager。
pub fn report_task(
    b: &UiBackend,
    id: &str,
    summary: &str,
    result: &str,
) -> Result<TaskView, ApiError> {
    const RESULTS: [&str; 4] = ["completed", "aborted", "failed", "timeout"];
    if !RESULTS.contains(&result) {
        return Err(ApiError::bad_request(format!(
            "result 必须是 {RESULTS:?} 之一，收到 {result:?}"
        )));
    }
    let now = now_ms();
    let mut store = b.tasks.write();
    {
        let t = store
            .get_mut(id)
            .ok_or_else(|| ApiError::not_found(format!("task {id:?} 不存在")))?;
        let run = t
            .runs
            .last_mut()
            .filter(|r| r.ended_at.is_none())
            .ok_or_else(|| ApiError::bad_request("没有进行中的 run 可回报"))?;
        run.ended_at = Some(now);
        run.result = Some(result.to_string());
        let next = if result == "completed" {
            "human_review"
        } else {
            "todo"
        };
        let note = if summary.trim().is_empty() {
            None
        } else {
            Some(summary.chars().take(200).collect::<String>())
        };
        t.set_state(next, "manager", note, now);
        t.updated_at = now;
    }
    store.persist(id).map_err(ApiError::internal)?;
    let t = store.get(id).expect("刚 persist 的任务必然存在");
    Ok(store.view(t))
}

/// `DELETE /api/tasks/:id` — 文件移入 `archive/` 并从内存移除。
/// 删除本身不再走 persist 路径，这里显式 mark notion dirty，让
/// 下轮 sync 检测到「本应在 Notion 删除」（由 sync 端实现）。
/// 简化：当前只把 id 推 dirty，sync 端判断本地已无该任务则发 DELETE
/// — 见 notion_sync 的 hook（v1 暂只做 upsert；DELETE 留待 v2）。
pub async fn delete_task(b: &UiBackend, id: &str) -> Result<(), ApiError> {
    // 先掐掉在跑的执行体：否则任务记录没了，workflow 仍在后台烧 token，
    // 收尾时才报「task 不存在」。
    let active_session = {
        let store = b.tasks.read();
        store
            .get(id)
            .filter(|t| t.state == "in_progress")
            .and_then(|t| t.runs.last().filter(|r| r.ended_at.is_none()))
            .map(|r| r.session_id.clone())
    };
    if let Some(sid) = active_session {
        let flag = b.tasks.write().take_workflow_cancel(id);
        match flag {
            Some(f) => {
                f.store(true, Ordering::SeqCst);
                let _ = api::chat_cancel_turn(b, Some(&sid)).await;
            }
            None => {
                let _ = api::chat_abort(b, Some(&sid)).await;
            }
        }
    }
    let mut store = b.tasks.write();
    // 删除前把工作树信息取出来：任务记录一删就再也查不到它，工作树和分支
    // 会永久残留在 `$LATTE_HOME/worktrees/` 下。
    let wt = store.get(id).and_then(|t| t.worktree.clone());
    store.delete(id).map_err(map_store_err)?;
    store.mark_notion_dirty(id);
    drop(store);
    if let Some(info) = wt {
        // 分支保留：删任务不该顺手销毁里面还没合并的提交（分支是唯一入口）。
        let cwd = b.cwd.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            if let Err(e) = cleanup_worktree_info(&cwd, &id, info, true).await {
                eprintln!("[tasks] delete {id}: 回收工作树失败 {e}");
            }
        });
    }
    Ok(())
}

// ─── Scheduler ────────────────────────────────────────────────────

/// 启动时回收**孤儿隔离工作树**：磁盘上有树，但看板里已经没有对应任务
/// （或那个任务已经不再持有工作树）。
///
/// 来源：进程在「建树」与「落盘 Task.worktree」之间被 kill、任务 JSON 被外部
/// 删掉、或 cleanup 失败留下的残骸。每棵树都是一份完整检出（几百 MB 级），
/// 不回收就会一直堆着。
///
/// **有未合并提交的树一律保留**（`reclaim_orphan` 内判定）：宁可占磁盘，
/// 也不能静默销毁没合并的工作成果。
pub async fn reclaim_orphan_worktrees(b: &UiBackend) {
    use latte_agent_core::task_worktree::TaskWorktree;

    let mut live: std::collections::HashSet<String> = b
        .tasks
        .read()
        .list()
        .into_iter()
        .filter(|t| t.worktree.is_some())
        .map(|t| t.id)
        .collect();
    let session_roots: Vec<_> = b.sessions.read().values()
        .map(|session| (session.session_id.clone(), session.agent_cwd()))
        .collect();
    let cwd = b.cwd.clone();
    let report = tokio::task::spawn_blocking(move || {
        let Ok(repo_root) = TaskWorktree::resolve_repo_root(&cwd) else {
            return Vec::new(); // 非 git 仓库：没有任务树可回收
        };
        for (session_id, root) in session_roots {
            if root != TaskWorktree::derive_root(&repo_root, &session_id) {
                continue;
            }
            // Pending workflow decisions and their checkpoints live in the
            // session worktree. Keep it until the decision is fully recovered.
            let has_recovery = latte_agent_core::pending_ask::load_for_session(&root, &session_id)
                .into_iter()
                .chain(latte_agent_core::pending_ask::answered_for_session(&root, &session_id))
                .any(|record| record.timeout.is_some());
            if has_recovery {
                live.insert(session_id);
            }
        }
        let mut out: Vec<(String, Result<bool, String>)> = Vec::new();
        for task_id in TaskWorktree::list_task_ids(&repo_root) {
            if live.contains(&task_id) {
                continue;
            }
            let r = TaskWorktree::reclaim_orphan(&repo_root, &task_id).map_err(|e| e.to_string());
            out.push((task_id, r));
        }
        out
    })
    .await
    .unwrap_or_default();
    for (task_id, r) in report {
        match r {
            Ok(true) => eprintln!("[task-worktree] 回收孤儿工作树 {task_id}"),
            Ok(false) => eprintln!(
                "[task-worktree] 孤儿工作树 {task_id} 有未合并提交，保留（分支 latte/task/{task_id}）"
            ),
            Err(e) => eprintln!("[task-worktree] 回收 {task_id} 失败：{e}"),
        }
    }
}

/// 启动对账：标记**上次进程留下的未结束 run**（不迁状态、不标 aborted）。
///
/// 服务重启/崩溃时，正在跑的 workflow 与 controller 直接消亡，永远等不到
/// `WorkflowFinished`。但任务与它的执行 session 是绑定关系——session 文件在
/// 盘上还在（dispatch 时已 materialize），run 的 `ended_at` 保持 None 如实
/// 反映「绑定着一个已死、但可断点续跑的 session」。
///
/// 处理：**不回退状态、不自动重派**。只写一条 history 让「上次跑过」可见；
/// 任务留在 `in_progress`（绑定的 session 还指着它，只是执行体死了），由用户
/// 在看板点「↺ 重试」（`resume_task` → 该 session 断点续跑）或「中止」
/// （`abort_task` 收尾回 todo）。刻意不自动续跑/重派：重启就自动烧 token
/// 跑半成品，该由人看过 history 再决定。
///
/// **隔离工作树一律保留**：里面是上次干到一半的活，重试/重派会复用同一棵树。
pub fn reconcile_interrupted_runs(b: &UiBackend) -> Vec<String> {
    let now = now_ms();
    let stuck: Vec<String> = b
        .tasks
        .read()
        .list()
        .into_iter()
        .filter(|t| t.state == "in_progress")
        .filter(|t| t.runs.last().is_some_and(|r| r.ended_at.is_none()))
        .map(|t| t.id)
        .collect();
    if stuck.is_empty() {
        return stuck;
    }
    let mut store = b.tasks.write();
    for id in &stuck {
        let Some(t) = store.get_mut(id) else { continue };
        // 中断 ≠ 待派发：清掉否则 scheduler 会把「等用户重试」的任务又派出去。
        t.dispatch_pending = false;
        let kept = if t.worktree.is_some() {
            "，隔离工作树已保留"
        } else {
            ""
        };
        t.push_note(
            "scheduler",
            format!("上次执行随服务重启中断{kept}；点「重试」断点续跑，或「中止」回 todo 重新派发"),
            now,
        );
        t.updated_at = now;
        if let Err(e) = store.persist(id) {
            eprintln!("[tasks] reconcile {id}: {e}");
        }
    }
    eprintln!(
        "[tasks] 启动对账：{} 个中断任务已标记（待重试）（{stuck:?}）",
        stuck.len()
    );
    stuck
}

/// 看板 scheduler（§4）：启动时先立即扫一遍（补发关机期间错过的排
/// 期），之后每 5s 扫一次，到期任务逐个派发（history actor=scheduler）。
pub async fn scheduler_loop(b: std::sync::Arc<UiBackend>) {
    // 启动对账要在回收孤儿之前：它可能把任务回退 todo，但**保留**工作树，
    // 而回收判据看的是"任务还持有工作树吗"——顺序反了会把上次干到一半的
    // 树当孤儿删掉。
    reconcile_interrupted_runs(&b);
    // 启动即回收孤儿工作树（只做一次；正常路径的回收挂在状态迁移上）。
    reclaim_orphan_worktrees(&b).await;
    scan_and_dispatch(&b).await;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        scan_and_dispatch(&b).await;
    }
}

async fn scan_and_dispatch(b: &std::sync::Arc<UiBackend>) {
    let now = now_ms();
    // ① 到期排期任务。
    let due: Vec<String> = b.tasks.read().due_task_ids(now);
    for id in due {
        // 派发前重读内存再校验一次（symphony dispatch_issue 的
        // re-fetch 防 stale）。
        let still_due = b
            .tasks
            .read()
            .get(&id)
            .map(|t| t.state == "todo" && t.scheduled_at.is_some_and(|s| s <= now))
            .unwrap_or(false);
        if !still_due {
            continue;
        }
        if let Err(e) = dispatch_task(b, &id, "scheduler", "redo").await {
            eprintln!(
                "[task-scheduler] dispatch {id} failed ({}): {}",
                e.status, e.message
            );
            // 409 = 依赖未满足 / 文件冲突：**保留排期**，下一 tick 再试。
            // dispatch_task 已标了 dispatch_pending 并记过一次原因；这里
            // 清排期反而会让下游任务永久失去自动派发（实测语义陷阱：
            // 「等依赖」被当成「派发失败」处理，排期被抹掉）。
            if e.status == 409 {
                continue;
            }
            // 其他失败防刷屏：清掉排期，否则每 5s 重试一次且每次新建 session。
            // 用户看到 history 备注后可重新排期或手动执行。
            let mut store = b.tasks.write();
            if let Some(t) = store.get_mut(&id) {
                t.scheduled_at = None;
                t.dispatch_pending = false;
                t.push_note(
                    "scheduler",
                    format!("自动派发失败（{}），已取消排期", e.message),
                    now_ms(),
                );
                if let Err(pe) = store.persist(&id) {
                    eprintln!("[task-scheduler] persist {id} failed: {pe}");
                }
            }
        }
    }
    // ② 待派发任务（被依赖/冲突闸挡下过的）：闸放开就自动续跑。
    //    这是「同族并行 + 依赖排序」真正闭环的地方——上游 done 之后
    //    5s 内下游自动开跑，用户不用回看板再点一次「派发全部」。
    //    只挑依赖已满足的，避免对着还在等的任务反复走一遍派发流程。
    let pending: Vec<String> = {
        let store = b.tasks.read();
        let mut v: Vec<(i64, String)> = store
            .list()
            .into_iter()
            .filter(|t| t.dispatch_pending && (t.state == "todo" || t.state == "rework"))
            .filter(|t| store.unsatisfied_deps(&t.id).is_empty())
            .map(|t| (t.priority, t.id))
            .collect();
        v.sort();
        v.into_iter().map(|(_, id)| id).collect()
    };
    for id in pending {
        // 并发上限与手动批量派发同源，避免 scheduler 绕过限流。
        let running = b
            .tasks
            .read()
            .list()
            .iter()
            .filter(|t| t.state == "in_progress" && !is_book_container(t))
            .count();
        if running >= dispatch_max_concurrent_from_env() {
            break;
        }
        if let Err(e) = dispatch_task(b, &id, "scheduler", "redo").await {
            // 409 → 继续等（dispatch_task 已保持 pending 标记）。
            if e.status != 409 {
                eprintln!(
                    "[task-scheduler] pending dispatch {id} failed ({}): {}",
                    e.status, e.message
                );
                let mut store = b.tasks.write();
                if let Some(t) = store.get_mut(&id) {
                    t.dispatch_pending = false;
                    t.push_note(
                        "scheduler",
                        format!("自动续跑失败（{}），已取消待派发", e.message),
                        now_ms(),
                    );
                }
                if let Err(pe) = store.persist(&id) {
                    eprintln!("[task-scheduler] persist {id} failed: {pe}");
                }
            }
        }
    }
}

// ─── Tests ────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store() -> (tempfile::TempDir, TaskStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = TaskStore::load(dir.path()).expect("load");
        (dir, store)
    }

    fn make_task(store: &mut TaskStore, title: &str) -> Task {
        store
            .create(title, "desc", 2, vec![], None, None, None, None, "user")
            .expect("create")
    }

    /// board.json 坏/丢 → next_seq 回绕 → 新任务覆盖旧任务文件（静默丢）。
    /// load 对账必须强制 next_seq ≥ 已用最大 seq+1，且回写修正值。
    #[test]
    fn load_reconciles_next_seq_after_board_loss() {
        let (dir, mut store) = tmp_store();
        let t1 = make_task(&mut store, "旧任务"); // LAT-100
        assert_eq!(t1.id, "LAT-100");
        // 模拟 board.json 损坏/回绕：写一份 next_seq 倒退的版本。
        let meta_path = dir.path().join(".latte/tasks/board.json");
        let mut bad: BoardMeta =
            serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
        bad.next_seq = 100; // 回绕到起点
        std::fs::write(&meta_path, serde_json::to_string(&bad).unwrap()).unwrap();
        drop(store);

        // 重启加载：对账把 next_seq 抬到 max(seq)+1 = 101。
        let mut store2 = TaskStore::load(dir.path()).expect("reload");
        assert!(
            store2.meta().next_seq >= 101,
            "next_seq 应对账到 ≥101，实际 {}",
            store2.meta().next_seq
        );
        // 新任务拿到全新 id，不覆盖 LAT-100。
        let t2 = make_task(&mut store2, "新任务");
        assert_ne!(t2.id, "LAT-100", "新任务不得复用已用 id");
        assert!(store2.get("LAT-100").is_some(), "旧任务不能被覆盖丢");
        // 盘上的 board.json 也应被回写修正（下次启动不再回绕）。
        let fixed: BoardMeta =
            serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
        assert!(fixed.next_seq >= 101, "board.json 应回写修正后的 next_seq");
    }

    #[test]
    fn task_new_fields_default_for_old_json() {
        // 旧任务 JSON 没有新字段 → 必须按缺省解析，不能报错。
        let old = serde_json::json!({
            "schema": 1, "id": "LAT-1", "title": "t", "state": "todo",
            "created_at": 1i64, "updated_at": 1i64
        });
        let t: Task = serde_json::from_value(old).expect("old task must parse");
        assert!(!t.needs_split, "缺省 false");
        assert_eq!(t.outline_path, None);
        assert_eq!(t.doc_path, None);
    }

    #[test]
    fn import_one_propagates_needs_split_recursively() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [{
                "title": "parent", "needs_split": true,
                "subtasks": [{ "title": "child", "needs_split": false }]
            }]
        }))
        .unwrap();
        run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect("import ok");
        let all = store.list();
        let parent = all.iter().find(|t| t.title == "parent").expect("parent");
        let child = all.iter().find(|t| t.title == "child").expect("child");
        assert!(parent.needs_split);
        assert!(!child.needs_split);
    }

    /// `outline_path` 只在携带它的那条导入项上落值：既不能丢（大纲
    /// 是后续拆分/学习流程的输入），也不能串到同批其他任务上（子孙
    /// 靠祖先链解析，串值会让整棵树指向错的大纲）。任务以磁盘 JSON
    /// 为权威，所以重载后必须还在。
    #[test]
    fn import_one_propagates_outline_path() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [
                { "title": "root", "outline_path": "docs/outlines/root.md" },
                { "title": "plain" }
            ]
        }))
        .unwrap();
        run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect("import ok");
        let all = store.list();
        let root = all.iter().find(|t| t.title == "root").expect("root");
        let plain = all.iter().find(|t| t.title == "plain").expect("plain");
        assert_eq!(root.outline_path.as_deref(), Some("docs/outlines/root.md"));
        assert_eq!(plain.outline_path, None, "未声明大纲的任务不得共享该路径");
        let root_id = root.id.clone();
        let plain_id = plain.id.clone();
        drop(store);
        // 落盘往返：磁盘 JSON 才是权威来源，重载后值必须原样还原。
        let reloaded = TaskStore::load(cwd).expect("reload");
        assert_eq!(
            reloaded
                .get(&root_id)
                .expect("root 必须落盘")
                .outline_path
                .as_deref(),
            Some("docs/outlines/root.md"),
            "outline_path 必须随任务 JSON 存活"
        );
        assert_eq!(
            reloaded
                .get(&plain_id)
                .expect("plain 必须落盘")
                .outline_path,
            None,
            "重载后也不得凭空出现大纲路径"
        );
    }

    /// 写一份 `.latte/outline-drafts/<plan_id>.md`（workflow 提交 plan 时落盘的
    /// 位置），返回它的路径。
    fn write_draft(cwd: &Path, plan_id: &str, body: &str) -> PathBuf {
        let path = cwd
            .join(".latte/outline-drafts")
            .join(format!("{plan_id}.md"));
        std::fs::create_dir_all(path.parent().expect("父目录")).expect("create draft dir");
        std::fs::write(&path, body).expect("write draft");
        path
    }

    fn import_req(v: serde_json::Value) -> ImportTasksRequest {
        serde_json::from_value(v).expect("请求体可解析")
    }

    /// 大纲草案必须**在导入时定稿**：`tmp:<标题>` 锚换成真实 id、发布到
    /// `docs/outlines/<slug>.md`、并把挂载任务的 `outline_path` 指过去。
    /// 缺了这一步，用户勾选导入后拿到的是「有任务树、没有大纲」——草案随
    /// session 一起烂在 `.latte/outline-drafts/` 里。
    #[test]
    fn import_finalizes_outline_from_plan_draft() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        write_draft(
            cwd,
            "p1",
            "---\nschema: 1\ntask_id: LAT-ROOT\ntitle: outline demo\n---\n\
             # outline demo\n\n\
             <!-- node:LAT-ROOT -->\n\
             <!-- section:body:start -->\n## 概述\n总纲\n<!-- section:body:end -->\n\n\
             <!-- children:start -->\n\
             <!-- node:tmp:模块一 needs_split -->\n\
             ### 模块一\n\
             <!-- section:body:start -->\n模块一的说明\n<!-- section:body:end -->\n\
             <!-- children:end -->\n",
        );
        let req = import_req(serde_json::json!({
            "plan_id": "p1",
            "tasks": [{ "title": "模块一", "needs_split": true }]
        }));
        let created = run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect("导入成功");
        assert_eq!(created.len(), 1);
        let id = created[0].clone();
        assert!(id.starts_with("LAT-"), "真实 id 形状：{id}");

        // slug 由草案 frontmatter 的 title 派生。
        let published = cwd.join("docs/outlines/outline-demo.md");
        let text = std::fs::read_to_string(&published).expect("大纲必须发布到 docs/outlines/");
        assert!(!text.contains("tmp:"), "终稿里不许留临时锚：\n{text}");
        assert!(text.contains(&id), "锚点必须换成真实 id：\n{text}");
        assert_eq!(
            store.get(&id).expect("任务存在").outline_path.as_deref(),
            Some("docs/outlines/outline-demo.md"),
            "LAT-ROOT 草案 → 每个顶层新任务都挂上 outline_path"
        );
    }

    /// 有锚点绑不上就是**整单拒绝**：发布一份还带 `tmp:` 的大纲等于把失效
    /// 锚点交给下游（同步、学习链接都会认错节点），而半个看板比没有更糟。
    #[test]
    fn import_rejects_unbound_tmp_anchor() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        write_draft(
            cwd,
            "p2",
            "---\nschema: 1\ntask_id: LAT-ROOT\ntitle: 未绑定\n---\n\
             <!-- node:LAT-ROOT -->\n\
             <!-- children:start -->\n\
             <!-- node:tmp:模块二 -->\n### 模块二\n\
             <!-- children:end -->\n",
        );
        let req = import_req(serde_json::json!({
            "plan_id": "p2",
            "tasks": [{ "title": "模块一" }]
        }));
        let err = run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect_err("未绑定锚必须整单失败");
        assert!(err.contains("tmp:模块二"), "报错要点名未绑定的锚：{err}");
        assert!(store.list().is_empty(), "回滚后看板必须为空：{:?}", store.list());
        assert!(
            !cwd.join("docs/outlines").exists(),
            "失败路径不得碰 docs/outlines/"
        );
    }

    /// 没有草案（手工导入 / 旧版 workflow）是正常路径：照常建任务，只是没有大纲。
    #[test]
    fn import_without_draft_leaves_no_outline() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let req = import_req(serde_json::json!({
            "plan_id": "no-such-plan",
            "tasks": [{ "title": "plain" }]
        }));
        run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect("缺草案不该让导入失败");
        let all = store.list();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].outline_path, None, "没有草案就不该有 outline_path");
        assert!(
            !cwd.join("docs/outlines").exists(),
            "没有草案就不该创建 docs/outlines/"
        );
    }

    /// 显式 `outline_draft_path`：项目相对路径可用，绝对路径 / `..` 一律拒绝
    /// （草案内容会被原样发布成项目文档，路径不受限等于任意文件读取）。
    #[test]
    fn import_outline_explicit_draft_path_is_confined_to_project() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("scratch")).expect("dir");
        std::fs::write(
            cwd.join("scratch/draft.md"),
            "---\nschema: 1\ntask_id: LAT-ROOT\ntitle: explicit\n---\n\
             <!-- node:LAT-ROOT -->\n\
             <!-- children:start -->\n\
             <!-- node:tmp:子项 -->\n### 子项\n\
             <!-- children:end -->\n",
        )
        .expect("write");
        let req = import_req(serde_json::json!({
            "outline_draft_path": "scratch/draft.md",
            "tasks": [{ "title": "子项" }]
        }));
        let created = run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect("显式路径导入成功");
        assert_eq!(
            store
                .get(&created[0])
                .expect("任务存在")
                .outline_path
                .as_deref(),
            Some("docs/outlines/explicit.md")
        );

        // 绝对路径与 `..` 穿越都必须在读文件之前被拒。
        let (dir2, mut store2) = tmp_store();
        let cwd2 = dir2.path();
        for bad in ["/etc/passwd", "../outside.md", "scratch/../../outside.md"] {
            let req = import_req(serde_json::json!({
                "outline_draft_path": bad,
                "tasks": [{ "title": "x" }]
            }));
            let err = run_import_transaction(&mut store2, |s| {
                import_tasks_into_inner(s, cwd2, &req)
            })
            .expect_err("越界路径必须被拒");
            assert!(err.contains("大纲草案路径"), "报错要说明是草案路径问题：{err}");
        }
        assert!(store2.list().is_empty(), "越界路径不得留下任何任务");
    }

    /// slug 只能是一个普通文件名：草案的 title 是模型写的，`../..` 之类
    /// 一旦原样拼进路径，发布就变成了往项目外写文件。
    #[test]
    fn outline_draft_slug_is_path_safe() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        write_draft(
            cwd,
            "p3",
            "---\nschema: 1\ntask_id: LAT-ROOT\ntitle: ../../etc/x\n---\n\
             <!-- node:LAT-ROOT -->\n\
             <!-- children:start -->\n\
             <!-- node:tmp:项的 -->\n### 项的\n\
             <!-- children:end -->\n",
        );
        let req = import_req(serde_json::json!({
            "plan_id": "p3",
            "tasks": [{ "title": "项的" }]
        }));
        run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect("导入成功");

        let out_dir = cwd.join("docs/outlines");
        let written: Vec<PathBuf> = std::fs::read_dir(&out_dir)
            .expect("docs/outlines/ 必须存在")
            .map(|e| e.expect("entry").path())
            .collect();
        assert_eq!(written.len(), 1, "只该发布一份大纲：{written:?}");
        let canonical_dir = out_dir.canonicalize().expect("canonical");
        let canonical_file = written[0].canonicalize().expect("canonical");
        assert_eq!(
            canonical_file.parent(),
            Some(canonical_dir.as_path()),
            "发布路径不得逃出 docs/outlines/：{}",
            canonical_file.display()
        );
        assert!(
            !cwd.join("../etc/x.md").exists(),
            "不得在项目外写出文件"
        );
    }

    /// 锚点标题与任务标题**逐字**比较（大纲门的契约）：大小写写得对就必须绑上。
    /// 回归：曾用导入内部的"小写折叠"标题索引建表，`tmp:API Layer` 永远绑不上，
    /// 整单被拒，而任务其实就在清单里。
    #[test]
    fn import_binds_mixed_case_anchor_when_titles_match_exactly() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        write_draft(
            cwd,
            "p4",
            "---\nschema: 1\ntask_id: LAT-ROOT\ntitle: api demo\n---\n\
             <!-- node:LAT-ROOT -->\n\
             <!-- children:start -->\n\
             <!-- node:tmp:API Layer -->\n### API Layer\n\
             <!-- children:end -->\n",
        );
        let req = import_req(serde_json::json!({
            "plan_id": "p4",
            "tasks": [{ "title": "API Layer" }]
        }));
        let created = run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect("标题逐字相同就必须绑上");
        let text =
            std::fs::read_to_string(cwd.join("docs/outlines/api-demo.md")).expect("必须发布大纲");
        assert!(!text.contains("tmp:"), "终稿不许留临时锚：\n{text}");
        assert!(text.contains(&created[0]), "锚点必须是真实 id：\n{text}");
    }

    /// 只差大小写是**真实的不匹配**：大纲门要求锚点标题与任务标题逐字相同，
    /// 所以导入必须点名报错，不能按小写折叠悄悄绑上——那样一处错锚会被静默
    /// 接受，后续同步/学习链接认错节点。
    #[test]
    fn import_reports_case_only_title_mismatch() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        write_draft(
            cwd,
            "p6",
            "---\nschema: 1\ntask_id: LAT-ROOT\ntitle: case demo\n---\n\
             <!-- node:LAT-ROOT -->\n\
             <!-- children:start -->\n\
             <!-- node:tmp:api layer -->\n### api layer\n\
             <!-- children:end -->\n",
        );
        let req = import_req(serde_json::json!({
            "plan_id": "p6",
            "tasks": [{ "title": "API Layer" }]
        }));
        let err = run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect_err("大小写不同必须报错");
        assert!(err.contains("tmp:api layer"), "报错要点名这个锚：{err}");
        assert!(store.list().is_empty(), "回滚后看板必须为空");
        assert!(
            !cwd.join("docs/outlines").exists(),
            "未绑定的锚不得发布任何文档"
        );
    }

    /// 大纲发布**发生在** planner marker 之前，而 marker 之后仍可能失败：
    /// 回滚必须把已发布的 `docs/outlines/` 文档一起撤掉，否则板上一条任务都
    /// 没有、盘上却躺着一份指向不存在 id 的终稿（孤儿文档没有任何任务能认领，
    /// 下次同步还会把它当成看板的镜像）。
    #[test]
    fn import_rollback_removes_published_outline() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        write_draft(
            cwd,
            "p5",
            "---\nschema: 1\ntask_id: LAT-ROOT\ntitle: rollback demo\n---\n\
             <!-- node:LAT-ROOT -->\n\
             <!-- children:start -->\n\
             <!-- node:tmp:模块一 -->\n### 模块一\n\
             <!-- children:end -->\n",
        );
        // 让 plan marker 写不进去：marker 路径上先放一个**目录**，
        // `mark_plan_imported` 的 rename 必然失败 → 事务在大纲发布之后回滚。
        std::fs::create_dir_all(store.imported_plans_dir().join("p5")).expect("blocker dir");
        let req = import_req(serde_json::json!({
            "plan_id": "p5",
            "tasks": [{ "title": "模块一" }]
        }));
        let err = import_tasks_as_todo_into(&mut store, cwd, &req, Some(&PlanImportMarker::global("p5")))
            .expect_err("marker 写不进去 → 整单失败");
        assert!(err.contains("marker"), "报错要点明 marker 落盘失败：{err}");
        assert!(store.list().is_empty(), "回滚后看板必须为空：{:?}", store.list());
        let leftovers: Vec<PathBuf> = std::fs::read_dir(cwd.join("docs/outlines"))
            .map(|it| it.filter_map(|e| e.ok()).map(|e| e.path()).collect())
            .unwrap_or_default();
        assert!(
            leftovers.is_empty(),
            "回滚必须删掉已发布的大纲，实际残留：{leftovers:?}"
        );
    }

    /// 大纲挂在**已存在**的任务上（拆分前就有的大任务）时，回滚必须把这个
    /// 任务的 `outline_path` 原地还原**并落盘**：它不在导入的 seq 区间里，
    /// 原来的回滚逻辑管不到，重启后板上会留一个指向已删除文档的悬空链接。
    /// 两个场景：原本没有大纲（还原成 None）、原本指向另一份大纲（还原成
    /// 那一份，不是清空）。
    #[test]
    fn import_rollback_restores_existing_owner_outline_path() {
        fn run_case(before: Option<&str>) {
            let (dir, mut store) = tmp_store();
            let cwd = dir.path();
            let root = make_task(&mut store, "大任务");
            if let Some(before) = before {
                store.get_mut(&root.id).expect("刚建").outline_path = Some(before.to_string());
                store.persist(&root.id).expect("落盘");
            }
            write_draft(
                cwd,
                "p7",
                &format!(
                    "---\nschema: 1\ntask_id: {}\ntitle: rollback owner\n---\n\
                     <!-- node:{} -->\n\
                     <!-- children:start -->\n\
                     <!-- node:tmp:模块一 -->\n### 模块一\n\
                     <!-- children:end -->\n",
                    root.id, root.id
                ),
            );
            // marker 路径上是目录 → `mark_plan_imported` 必然失败，事务在
            // 大纲发布并挂到 root 之后回滚。
            std::fs::create_dir_all(store.imported_plans_dir().join("p7")).expect("blocker dir");
            let req = import_req(serde_json::json!({
                "plan_id": "p7",
                "tasks": [{ "title": "模块一" }]
            }));
            let err = import_tasks_as_todo_into(&mut store, cwd, &req, Some(&PlanImportMarker::global("p7")))
                .expect_err("marker 写不进去 → 整单失败");
            assert!(err.contains("marker"), "报错要点明 marker 落盘失败：{err}");
            assert_eq!(store.list().len(), 1, "新建任务必须回滚，只剩原来那个大任务");
            let leftovers: Vec<PathBuf> = std::fs::read_dir(cwd.join("docs/outlines"))
                .map(|it| it.filter_map(|e| e.ok()).map(|e| e.path()).collect())
                .unwrap_or_default();
            assert!(leftovers.is_empty(), "已发布的大纲必须删掉：{leftovers:?}");
            assert_eq!(
                store.get(&root.id).expect("root").outline_path.as_deref(),
                before,
                "内存里的 outline_path 要还原"
            );
            let id = root.id.clone();
            drop(store);
            // 盘上才是真相：重启后读到的不能是悬空链接。
            let reloaded = TaskStore::load(cwd).expect("reload");
            assert_eq!(
                reloaded.get(&id).expect("root 必须落盘").outline_path.as_deref(),
                before,
                "重载后 outline_path 也必须是导入前的值"
            );
        }
        run_case(None);
        run_case(Some("docs/outlines/old.md"));
    }

    /// 给已存在的任务挂一份大纲文档（父节点带正文，正好可以验证"插入只碰
    /// children 区块"），返回文档的项目相对路径。
    fn attach_parent_outline(cwd: &Path, store: &mut TaskStore, parent: &Task) -> String {
        let rel = "docs/outlines/big.md".to_string();
        let path = cwd.join(&rel);
        std::fs::create_dir_all(path.parent().expect("父目录")).expect("mkdir outlines");
        std::fs::write(
            &path,
            format!(
                "---\nschema: 1\ntask_id: {id}\ntitle: big\n---\n\
                 # big\n\n\
                 <!-- node:{id} needs_split -->\n\
                 ### 大任务\n\
                 <!-- section:body:start -->\n## 概述\n父任务正文\n<!-- section:body:end -->\n",
                id = parent.id
            ),
        )
        .expect("write outline");
        store.get_mut(&parent.id).expect("刚建").outline_path = Some(rel.clone());
        store.persist(&parent.id).expect("persist");
        rel
    }

    /// 子任务拆分：本次导入的直接子任务必须在大纲里长出锚点、挂在父节点下
    /// （层级 = 父 + 1），而父节点自己的正文一个字都不能动——插入只碰
    /// children 区块，手写内容不归机器管。
    #[test]
    fn import_inserts_child_anchors_under_parent_outline() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let parent = make_task(&mut store, "大任务");
        let rel = attach_parent_outline(cwd, &mut store, &parent);
        let before = parse_outline(&std::fs::read_to_string(cwd.join(&rel)).expect("read"))
            .expect("父任务大纲可解析");

        let req = import_req(serde_json::json!({
            "parent_id": parent.id,
            "tasks": [
                { "title": "子甲", "description": "子甲要做的事", "needs_split": true },
                { "title": "子乙", "description": "子乙要做的事" }
            ]
        }));
        let created = run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect("导入成功");
        assert_eq!(created.len(), 2);

        let text = std::fs::read_to_string(cwd.join(&rel)).expect("大纲必须还在原处");
        let doc = parse_outline(&text).expect("插入后仍可解析");
        let child_ids: Vec<&str> = doc.root.children.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            child_ids,
            vec![created[0].as_str(), created[1].as_str()],
            "两个子任务必须作为父节点的子锚点出现（真实 id）：\n{text}"
        );
        let first = &doc.root.children[0];
        assert_eq!(first.body, "子甲要做的事\n", "子任务描述成为普通段落");
        assert!(first.needs_split, "needs_split 必须写进锚点");
        assert_eq!(
            first.heading_level(),
            before.root.heading_level() + 1,
            "子锚点层级 = 父 + 1"
        );
        assert_eq!(doc.root.body, before.root.body, "父节点正文不许被改");
        assert_eq!(doc.root.title, before.root.title);
    }

    /// 锚点插入之后仍可能失败（plan marker、todo 落盘……）：回滚必须把大纲
    /// 恢复成导入前的**字节**，否则看板退回原样、大纲里却多出两条指向不存在
    /// 任务的锚点——下次同步会把它们当成看板缺节点而整份报错。
    #[test]
    fn import_child_insertion_rolls_back_on_failure() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let parent = make_task(&mut store, "大任务");
        let rel = attach_parent_outline(cwd, &mut store, &parent);
        let before = std::fs::read(cwd.join(&rel)).expect("read before");
        // marker 路径上是目录 → `mark_plan_imported` 必然失败，事务在锚点插入
        // （大纲已被改写）之后回滚。
        std::fs::create_dir_all(store.imported_plans_dir().join("pc1")).expect("blocker dir");
        let req = import_req(serde_json::json!({
            "plan_id": "pc1",
            "parent_id": parent.id,
            "tasks": [{ "title": "子甲", "description": "子甲要做的事" }]
        }));
        let err = import_tasks_as_todo_into(&mut store, cwd, &req, Some(&PlanImportMarker::global("pc1")))
            .expect_err("marker 写不进去 → 整单失败");
        assert!(err.contains("marker"), "报错要点明 marker 落盘失败：{err}");
        assert_eq!(store.list().len(), 1, "子任务必须回滚，只剩原来的父任务");
        assert_eq!(
            std::fs::read(cwd.join(&rel)).expect("read after"),
            before,
            "大纲必须逐字节还原"
        );
    }

    /// 同一个导入**既发布草案、又往父任务大纲插锚点**（两条写入路径撞在同一份
    /// 文档上）。这是最容易出错的一档：发布时把 `tmp:` 绑成真实 id，插入时又
    /// 看见同一个 id，必须走幂等更新——多插一份就是同一任务在大纲里出现两次;
    /// 回滚时也必须先撤插入、再撤发布，否则会留下一份"该被删掉的"文档。
    #[test]
    fn import_draft_and_parent_id_share_one_outline() {
        fn draft_body(parent_id: &str) -> String {
            format!(
                "---\nschema: 1\ntask_id: {parent_id}\ntitle: shared demo\n---\n\
                 <!-- node:{parent_id} needs_split -->\n\
                 ### 大任务\n\
                 <!-- section:body:start -->\n## 概述\n父任务正文\n<!-- section:body:end -->\n\
                 <!-- children:start -->\n\
                 <!-- node:tmp:甲 -->\n### 甲\n\
                 <!-- children:end -->\n"
            )
        }

        // ── 正常路径：草案发布 = 父任务大纲，子锚点落在同一份文档里 ──
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let parent = make_task(&mut store, "大任务");
        write_draft(cwd, "pc2", &draft_body(&parent.id));
        let req = import_req(serde_json::json!({
            "plan_id": "pc2",
            "parent_id": parent.id,
            "tasks": [{ "title": "甲", "description": "甲要做的事" }]
        }));
        let created = run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect("草案与父任务大纲都要落地");
        assert_eq!(created.len(), 1);
        let child_id = created[0].clone();

        let rel = "docs/outlines/shared-demo.md";
        let text = std::fs::read_to_string(cwd.join(rel)).expect("草案必须发布成大纲");
        assert!(!text.contains("tmp:"), "终稿不许留临时锚：\n{text}");
        assert_eq!(
            text.matches(&format!("node:{child_id}")).count(),
            1,
            "子任务必须恰好出现一次（发布绑 id 之后插入走幂等更新，不能再插一份）：\n{text}"
        );
        assert_eq!(text.matches("### 甲").count(), 1, "标题也不许有两份：\n{text}");
        assert!(
            text.contains("甲要做的事"),
            "插入路径确实跑过：空正文由任务描述补全：\n{text}"
        );
        assert_eq!(
            store
                .get(&parent.id)
                .expect("父任务在")
                .outline_path
                .as_deref(),
            Some(rel),
            "父任务必须指向这份大纲"
        );
        let doc = parse_outline(&text).expect("终稿可解析");
        assert_eq!(doc.root.body, "## 概述\n父任务正文\n", "父节点正文不许被改");
        assert_eq!(doc.root.children.len(), 1, "父节点下只有一个子节点");

        // ── 回滚路径：同一请求 + marker 阻断 → 文档与 outline_path 一起撤销 ──
        let (dir2, mut store2) = tmp_store();
        let cwd2 = dir2.path();
        let parent2 = make_task(&mut store2, "大任务");
        write_draft(cwd2, "pc3", &draft_body(&parent2.id));
        std::fs::create_dir_all(store2.imported_plans_dir().join("pc3")).expect("blocker dir");
        let req2 = import_req(serde_json::json!({
            "plan_id": "pc3",
            "parent_id": parent2.id,
            "tasks": [{ "title": "甲", "description": "甲要做的事" }]
        }));
        let err = import_tasks_as_todo_into(&mut store2, cwd2, &req2, Some(&PlanImportMarker::global("pc3")))
            .expect_err("marker 写不进去 → 整单失败");
        assert!(err.contains("marker"), "报错要点明 marker 落盘失败：{err}");

        let leftovers: Vec<PathBuf> = std::fs::read_dir(cwd2.join("docs/outlines"))
            .map(|it| it.filter_map(|e| e.ok()).map(|e| e.path()).collect())
            .unwrap_or_default();
        assert!(
            leftovers.is_empty(),
            "发布与插入都在同一份文档上，回滚必须把它清空：{leftovers:?}"
        );
        let parent2_id = parent2.id.clone();
        drop(store2);
        let reloaded = TaskStore::load(cwd2).expect("reload");
        assert_eq!(
            reloaded
                .get(&parent2_id)
                .expect("父任务仍在")
                .outline_path
                .as_deref(),
            None,
            "回滚后父任务不许留下指向已删文档的 outline_path"
        );
    }

    /// 父任务（祖先链上也没有）没有大纲 = 这次拆分本来就不维护大纲：照常建
    /// 子任务，一条文件都不写、也不报错。
    #[test]
    fn import_without_parent_outline_is_noop() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let parent = make_task(&mut store, "无大纲大任务");
        let req = import_req(serde_json::json!({
            "parent_id": parent.id,
            "tasks": [{ "title": "子甲" }, { "title": "子乙" }]
        }));
        let created = run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect("没有大纲不是错误");
        assert_eq!(created.len(), 2);
        for id in &created {
            assert_eq!(
                store.get(id).expect("子任务存在").parent_id.as_deref(),
                Some(parent.id.as_str())
            );
        }
        assert!(
            !cwd.join("docs/outlines").exists(),
            "没有大纲就不该创建任何文档"
        );
    }

    /// 同名任务无法唯一绑定锚点（一个锚点绑到"第一个同名任务"并不会产生重复
    /// id，`validate_unique_ids` 抓不到）：必须硬失败，而不是让后两个同任务
    /// 静默拿不到大纲。
    #[test]
    fn import_rejects_duplicate_titles_when_finalising_outline() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        write_draft(
            cwd,
            "p9",
            "---\nschema: 1\ntask_id: LAT-ROOT\ntitle: dup demo\n---\n\
             <!-- node:LAT-ROOT -->\n\
             <!-- children:start -->\n\
             <!-- node:tmp:模块一 -->\n### 模块一\n\
             <!-- children:end -->\n",
        );
        let req = import_req(serde_json::json!({
            "plan_id": "p9",
            "tasks": [{ "title": "模块一" }, { "title": "模块一" }]
        }));
        let err = run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect_err("同名任务必须整单拒绝");
        assert!(
            err.contains("同名任务") && err.contains("模块一"),
            "报错要点名重复的标题：{err}"
        );
        assert!(store.list().is_empty(), "回滚后看板必须为空");
        assert!(
            !cwd.join("docs/outlines").exists(),
            "失败路径不得发布任何文档"
        );
    }

    /// `plan_id` 不能安全当文件名时**不能**当成"没有大纲"静默放过：workflow
    /// 写草案时对同一个 id 是响亮拒绝的，读的一端静默跳过会让用户拿到
    /// "任务进板了、大纲凭空消失"的结果。
    #[test]
    fn import_rejects_unsafe_plan_id_when_outline_expected() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let req = import_req(serde_json::json!({
            "plan_id": "../x",
            "tasks": [{ "title": "模块一" }]
        }));
        let err = run_import_transaction(&mut store, |s| import_tasks_into_inner(s, cwd, &req))
            .expect_err("不安全的 plan_id 必须报错");
        assert!(
            err.contains("plan_id 不能安全地作为文件名"),
            "报错要说明是 plan_id 的问题：{err}"
        );
        assert!(store.list().is_empty(), "失败后不得留下任务");
    }

    /// 只有拆分的根任务携带 `outline_path`；读模型必须替前端走完祖先链，
    /// 否则每个调用方都得自己爬 parent_id（还会漏掉多层嵌套）。
    #[test]
    fn effective_outline_path_resolves_from_ancestor() {
        let (dir, mut store) = tmp_store();
        let _cwd = dir.path();
        let mut root = store
            .create("r", "", 3, vec![], None, None, None, None, "test")
            .unwrap();
        root.outline_path = Some("docs/outlines/root.md".into());
        store.insert_task_for_test(root.clone());
        let child = store
            .create(
                "c",
                "",
                3,
                vec![],
                None,
                Some(root.id.clone()),
                None,
                None,
                "test",
            )
            .unwrap();
        store.insert_task_for_test(child.clone());
        let view = store.view(&child);
        assert_eq!(
            view.effective_outline_path.as_deref(),
            Some("docs/outlines/root.md")
        );
    }

    /// 孙辈同样要解析（递归向上，不是只看直接父级）；完全没有祖先携带
    /// 大纲的独立任务必须给 None，而不是凭空编一个路径。
    #[test]
    fn effective_outline_path_walks_two_levels_and_defaults_none() {
        let (_dir, mut store) = tmp_store();
        let mut root = store
            .create("r", "", 3, vec![], None, None, None, None, "test")
            .unwrap();
        root.outline_path = Some("docs/outlines/root.md".into());
        store.insert_task_for_test(root.clone());
        let child = store
            .create(
                "c",
                "",
                3,
                vec![],
                None,
                Some(root.id.clone()),
                None,
                None,
                "test",
            )
            .unwrap();
        let grandchild = store
            .create(
                "g",
                "",
                3,
                vec![],
                None,
                Some(child.id.clone()),
                None,
                None,
                "test",
            )
            .unwrap();
        assert_eq!(
            store.view(&grandchild).effective_outline_path.as_deref(),
            Some("docs/outlines/root.md")
        );

        let lone = store
            .create("lone", "", 3, vec![], None, None, None, None, "test")
            .unwrap();
        assert_eq!(store.view(&lone).effective_outline_path, None);
    }

    /// 自身大纲优先于祖先，且孙辈必须停**最近**那个祖先——否则拆到
    /// 第二层会整体回退到根大纲，子树的拆分依据就错了。
    #[test]
    fn effective_outline_path_prefers_own_over_ancestor() {
        let (_dir, mut store) = tmp_store();
        let mut root = store
            .create("r", "", 3, vec![], None, None, None, None, "test")
            .unwrap();
        root.outline_path = Some("docs/outlines/root.md".into());
        store.insert_task_for_test(root.clone());
        let mut child = store
            .create(
                "c",
                "",
                3,
                vec![],
                None,
                Some(root.id.clone()),
                None,
                None,
                "test",
            )
            .unwrap();
        child.outline_path = Some("docs/outlines/child.md".into());
        store.insert_task_for_test(child.clone());
        assert_eq!(
            store.view(&child).effective_outline_path.as_deref(),
            Some("docs/outlines/child.md"),
            "自身 outline_path 必须压过祖先"
        );

        let grandchild = store
            .create(
                "g",
                "",
                3,
                vec![],
                None,
                Some(child.id.clone()),
                None,
                None,
                "test",
            )
            .unwrap();
        assert_eq!(
            store.view(&grandchild).effective_outline_path.as_deref(),
            Some("docs/outlines/child.md"),
            "孙辈应停在最近携带大纲的祖先，而不是根"
        );
    }

    // ─── ImportTask.paths 字段名别名 ─────────────────────────────────
    //
    // 回归 jemalloc 会话事故：plan 清单把 `paths` 写成 `involved_paths`，
    // serde 静默丢弃整个数组 → 导入后 24 个任务全是 `paths: []` →
    // 派发时的跨族文件范围互斥（`path_running_conflict`）失去依据。
    // 与 `latte_agent_core::controller::PlanTask` 的别名集合保持同步。

    #[test]
    fn import_task_accepts_involved_paths_alias() {
        let t: ImportTask = serde_json::from_value(serde_json::json!({
            "title": "T-401 P2 修复",
            "involved_paths": ["src/safety_check.c"],
        }))
        .expect("必须解析成功");
        assert_eq!(
            t.paths,
            vec!["src/safety_check.c"],
            "involved_paths 必须映射到 paths，不能被静默丢弃"
        );
    }

    #[test]
    fn import_task_accepts_all_path_aliases() {
        for key in [
            "involved_files",
            "affected_paths",
            "affected_files",
            "file_paths",
            "files",
        ] {
            let t: ImportTask =
                serde_json::from_value(serde_json::json!({ "title": "t", key: ["src/a.c"] }))
                    .unwrap_or_else(|e| panic!("{key}: {e}"));
            assert_eq!(t.paths, vec!["src/a.c"], "别名 {key} 必须映射到 paths");
        }
    }

    #[test]
    fn import_task_canonical_paths_still_works() {
        let t: ImportTask =
            serde_json::from_value(serde_json::json!({ "title": "t", "paths": ["src/b.c"] }))
                .expect("解析");
        assert_eq!(t.paths, vec!["src/b.c"], "规范字段名不能被别名破坏");
    }

    // ─── TaskPatch.paths：导入后可修正范围声明 ────────────────────────

    #[test]
    fn task_patch_paths_updates_and_normalizes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let id = {
            let mut store = b.tasks.write();
            store
                .create("T-405", "desc", 1, vec![], None, None, None, None, "user")
                .expect("create")
                .id
        };
        // 起点是空 paths（= 导入时字段名写错后的实际状态）。
        let got = update_task(
            &b,
            &id,
            serde_json::from_value(serde_json::json!({
                "involved_paths": [
                    "  include/jemalloc/internal/tcache_inlines.h  ",
                    "",
                    "src/tcache.c",
                    "src/tcache.c"
                ]
            }))
            .expect("patch 解析"),
        )
        .expect("update");
        assert_eq!(
            got.task.paths,
            vec!["include/jemalloc/internal/tcache_inlines.h", "src/tcache.c"],
            "别名生效 + trim + 去空串 + 去重"
        );
    }

    #[test]
    fn task_patch_without_paths_keeps_existing() {
        let p: TaskPatch =
            serde_json::from_value(serde_json::json!({ "priority": 2 })).expect("解析");
        assert!(p.paths.is_none(), "缺省 paths 必须是 None（= 不变）");
        let p2: TaskPatch =
            serde_json::from_value(serde_json::json!({ "paths": [] })).expect("解析");
        assert_eq!(p2.paths, Some(vec![]), "显式空数组 = 清空声明，与缺省区分");
    }

    // ─── needs_split：手工建/改任务也能打「还需继续拆」标记 ──────────

    /// create 必须接受请求里的 `needs_split`（原先硬编码 false，手工建的
    /// 大任务永远进不了拆分入口）。落盘后再 `TaskStore::load` 校验持久化。
    #[test]
    fn create_task_persists_needs_split() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let req: CreateTaskRequest = serde_json::from_value(serde_json::json!({
            "title": "手工大任务",
            "needs_split": true,
        }))
        .expect("请求解析");
        let view = create_task(&b, req).expect("create");
        assert!(view.task.needs_split, "POST 必须回显请求里的 needs_split");
        let id = view.task.id.clone();
        let reloaded = TaskStore::load(dir.path()).expect("reload");
        assert!(
            reloaded.get(&id).expect("重载后任务仍在").needs_split,
            "needs_split 必须落盘，重启后仍是 true"
        );

        // 不带该字段 = 普通可执行任务（false）。
        let req: CreateTaskRequest = serde_json::from_value(serde_json::json!({
            "title": "普通任务",
        }))
        .expect("请求解析");
        let plain = create_task(&b, req).expect("create");
        assert!(!plain.task.needs_split, "缺省必须是 false");
    }

    /// patch 三态：true → 置位；省略 → 不变；false → 撤销。
    #[test]
    fn patch_task_sets_and_clears_needs_split() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let req: CreateTaskRequest =
            serde_json::from_value(serde_json::json!({ "title": "待补标记" })).expect("请求解析");
        let id = create_task(&b, req).expect("create").task.id;

        let patched = update_task(
            &b,
            &id,
            serde_json::from_value(serde_json::json!({ "needs_split": true })).expect("patch 解析"),
        )
        .expect("patch true");
        assert!(patched.task.needs_split, "PATCH true → true");
        let reloaded = TaskStore::load(dir.path()).expect("reload");
        assert!(
            reloaded.get(&id).expect("重载后任务仍在").needs_split,
            "置位必须落盘"
        );

        // 省略字段：只改 priority，needs_split 不能被顺手清掉。
        let kept = update_task(
            &b,
            &id,
            serde_json::from_value(serde_json::json!({ "priority": 2 })).expect("patch 解析"),
        )
        .expect("patch 省略");
        assert!(kept.task.needs_split, "省略 needs_split = 不变");

        let cleared = update_task(
            &b,
            &id,
            serde_json::from_value(serde_json::json!({ "needs_split": false })).expect("patch 解析"),
        )
        .expect("patch false");
        assert!(!cleared.task.needs_split, "PATCH false → false");
        let reloaded = TaskStore::load(dir.path()).expect("reload");
        assert!(
            !reloaded.get(&id).expect("重载后任务仍在").needs_split,
            "撤销也必须落盘"
        );
    }

    /// plan 阶段门：import 带 plan_id 时，持有对应 PendingApproval 的
    /// session 的 controller 被置 Approved；不带 plan_id 不动 stage。
    #[tokio::test]
    async fn import_with_plan_id_approves_plan_stage() {
        use latte_agent_core::controller::PlanStage;

        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = latte_agent_core::AgentConfig::default();
        let resolver = latte_agent_core::ModelResolver::from_config(&cfg).expect("resolver");
        let b = UiBackend::new(crate::UiBackendConfig {
            agent_config: cfg,
            model_resolver: resolver,
            role: None,
            tier: None,
            model_id: None,
            cwd: Some(dir.path().to_path_buf()),
            agents_config: ".latte/agents.d".into(),
        })
        .expect("backend");

        // 两个 session：s1 持有 plan-manager-1 的 PendingApproval；
        // s2 等的是另一个 plan（不应被动）。
        let mut controllers = Vec::new();
        for sid in ["ui-s1", "ui-s2"] {
            let h = crate::sessions::create_session_handle(
                sid.into(),
                "manager",
                &b.merged,
                &b.resolver,
                &b.cwd,
                None, // agent_cwd：测试会话不隔离
                None,
                None,
                &b.subsession_store,
            )
            .await
            .expect("session handle");
            let c = h.try_controller().expect("spawned controller");
            b.sessions.write().insert(sid.to_string(), Arc::new(h));
            controllers.push(c);
        }
        controllers[0].set_plan_stage(PlanStage::PendingApproval {
            plan_id: "plan-manager-1".into(),
        });
        controllers[1].set_plan_stage(PlanStage::PendingApproval {
            plan_id: "plan-manager-2".into(),
        });

        // 带 plan_id 导入 → 仅 s1 被批准。
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "plan_id": "plan-manager-1",
            "tasks": [{ "title": "实现 ringbuf" }]
        }))
        .expect("parse req");
        let resp = import_tasks(&b, req).await.expect("import");
        assert_eq!(resp.created.len(), 1);
        assert_eq!(
            controllers[0].plan_stage(),
            PlanStage::Approved {
                plan_id: "plan-manager-1".into()
            }
        );
        assert_eq!(
            controllers[1].plan_stage(),
            PlanStage::PendingApproval {
                plan_id: "plan-manager-2".into()
            },
            "别的 plan 的 session 不应被批准"
        );

        for controller in &controllers {
            controller.set_plan_stage(PlanStage::PendingApproval { plan_id: "same-plan".into() });
        }
        let before = b.tasks.read().list().len();
        for sid in [None, Some("ui-other")] {
            let req = serde_json::from_value(serde_json::json!({
                "plan_id":"same-plan", "session_id":sid, "tasks":[{"title":"ambiguous"}]
            })).unwrap();
            let result = import_tasks(&b, req).await;
            assert!(matches!(result, Err(ApiError { status: 409, .. })));
            assert_eq!(b.tasks.read().list().len(), before);
            assert!(!b.tasks.read().plan_already_imported("same-plan"));
            for controller in &controllers {
                assert_eq!(controller.plan_stage(), PlanStage::PendingApproval { plan_id:"same-plan".into() });
            }
        }
        let req = serde_json::from_value(serde_json::json!({
            "plan_id": "same-plan", "session_id":"ui-s1", "tasks":[{"title":"scoped"}]
        })).unwrap();
        import_tasks(&b, req).await.unwrap();
        assert_eq!(controllers[0].plan_stage(), PlanStage::Approved { plan_id: "same-plan".into() });
        assert_eq!(controllers[1].plan_stage(), PlanStage::PendingApproval { plan_id: "same-plan".into() });

        // A retry without identity must not consume the other session's plan.
        for sid in [None, Some("ui-s1"), Some("ui-other")] {
            let retry = import_req(serde_json::json!({
                "plan_id":"same-plan", "session_id":sid, "tasks":[{"title":"duplicate"}]
            }));
            assert_eq!(import_tasks(&b, retry).await.unwrap_err().status, 409);
        }
        let second = import_req(serde_json::json!({
            "plan_id":"same-plan", "session_id":"ui-s2", "tasks":[{"title":"second"}]
        }));
        import_tasks(&b, second.clone()).await.expect("distinct pending plan");
        assert_eq!(controllers[1].plan_stage(), PlanStage::Approved { plan_id:"same-plan".into() });
        assert_eq!(import_tasks(&b, second).await.unwrap_err().status, 409);
        assert_eq!(b.tasks.read().list().len(), before + 2);

        // 不带 plan_id 导入 → stage 不动。
        controllers[1].set_plan_stage(PlanStage::Normal);
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [{ "title": "无 plan 来源的手动导入" }]
        }))
        .expect("parse req");
        import_tasks(&b, req).await.expect("import");
        assert_eq!(controllers[1].plan_stage(), PlanStage::Normal);
    }

    #[test]
    fn create_persists_and_reloads() {
        let (dir, mut store) = tmp_store();
        let t = make_task(&mut store, "实现 ringbuf");
        assert_eq!(t.id, "LAT-100");
        assert_eq!(t.state, "backlog");
        assert_eq!(t.priority, 2);
        // 落盘文件存在且内容可解析。
        let file = dir.path().join(".latte/tasks/LAT-100.json");
        let raw = std::fs::read_to_string(&file).expect("task file");
        let parsed: Task = serde_json::from_str(&raw).expect("parse task file");
        assert_eq!(parsed.title, "实现 ringbuf");
        // board.json 落盘。
        let board = std::fs::read_to_string(dir.path().join(".latte/tasks/board.json"))
            .expect("board.json");
        let meta: BoardMeta = serde_json::from_str(&board).expect("parse board");
        assert_eq!(meta.id_prefix, "LAT");
        // 重新加载 → 任务在内存里。
        let store2 = TaskStore::load(dir.path()).expect("reload");
        assert_eq!(
            store2.get("LAT-100").map(|t| t.title.as_str()),
            Some("实现 ringbuf")
        );
        assert_eq!(store2.meta().next_seq, 101);
    }

    /// 回归：core 发布学习文档时不持 store 的锁，直接把 `doc_path` 写进任务
    /// JSON；store 内存里那份 `Task` 仍是 `None`。之后任何一次 `persist`
    /// （例如工作流跑完的 report）都不许用旧缓存把这个归属指针抹掉——每个
    /// 子任务的 `parent_doc` 都指着它。
    #[test]
    fn persist_preserves_externally_written_doc_path() {
        let (dir, mut store) = tmp_store();
        let t = make_task(&mut store, "slab 分配");
        let path = dir.path().join(format!(".latte/tasks/{}.json", t.id));
        // 模拟 core：绕开 store 直接改同一个任务文件。
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        json["doc_path"] = serde_json::Value::String("docs/learn/slab.md".into());
        std::fs::write(&path, serde_json::to_string(&json).unwrap()).unwrap();

        store.persist(&t.id).expect("persist");

        assert_eq!(
            store.get(&t.id).and_then(|t| t.doc_path.as_deref()),
            Some("docs/learn/slab.md"),
            "persist 之后内存里的 Task 也要认这个外部写的值"
        );
        let on_disk: Task =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            on_disk.doc_path.as_deref(),
            Some("docs/learn/slab.md"),
            "盘上的归属指针不能被内存里的 None 覆盖"
        );

        let reloaded = TaskStore::load(dir.path()).expect("reload");
        assert_eq!(
            reloaded.get(&t.id).and_then(|t| t.doc_path.as_deref()),
            Some("docs/learn/slab.md"),
            "重启加载后仍然保留"
        );
    }

    /// P1-编排回归（实测实录）：纯探索流（explore/learn）
    /// 产出文档、`git diff` 为空，此前仍被无条件链式套上 4 步 code_review，
    /// 导致 programmer/reviewer/tester 围着一份文档空转，还把行号错位
    /// 当 blocking。判据：工作区没有值得审查的改动就不链式审查。
    #[test]
    fn clean_worktree_has_no_reviewable_changes() {
        assert!(
            !porcelain_has_reviewable_changes(""),
            "干净工作区 = 无待审查改动"
        );
    }

    /// agent 自身的簿记目录不算代码改动——每次 run 都会写 trace/task json，
    /// 若算进去则「有改动」永真、判据失效。
    #[test]
    fn bookkeeping_dirs_are_not_reviewable() {
        let porcelain = "?? .latte/\n?? .omc/\n?? .omp/skills/\n";
        assert!(
            !porcelain_has_reviewable_changes(porcelain),
            "仅 agent 簿记目录变动不应触发代码审查"
        );
    }

    /// 真实源码改动要触发审查（已跟踪的修改、新增未跟踪源文件都算）。
    #[test]
    fn real_source_changes_are_reviewable() {
        assert!(
            porcelain_has_reviewable_changes(" M src/arena.c\n"),
            "已跟踪修改"
        );
        assert!(
            porcelain_has_reviewable_changes("?? src/newfile.c\n"),
            "新增未跟踪源文件"
        );
        assert!(
            porcelain_has_reviewable_changes("A  include/x.h\n"),
            "已暂存新增"
        );
        assert!(
            porcelain_has_reviewable_changes("?? .latte/x\n M src/arena.c\n"),
            "簿记 + 真实改动混合时应判有改动"
        );
    }

    /// 重命名行 `R  old -> new` 取目标路径判定。
    #[test]
    fn rename_entries_use_destination_path() {
        assert!(
            porcelain_has_reviewable_changes("R  src/a.c -> src/b.c\n"),
            "源码重命名算改动"
        );
        assert!(
            !porcelain_has_reviewable_changes("R  .latte/a.json -> .latte/b.json\n"),
            "簿记目录内重命名不算"
        );
    }

    /// 端到端：真实 git 仓库上验证探测结果（干净 → Some(false)，
    /// 改了源码 → Some(true)，只动簿记目录 → 仍 Some(false)）。
    #[test]
    fn workspace_detection_on_real_git_repo() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(p)
                .output()
                .expect("git 可用")
        };
        if !git(&["init", "-q"]).status.success() {
            eprintln!("git init 失败，跳过该用例");
            return;
        }
        let _ = git(&["config", "user.email", "t@t"]);
        let _ = git(&["config", "user.name", "t"]);
        std::fs::write(p.join("main.c"), "int main(){}\n").unwrap();
        let _ = git(&["add", "."]);
        let _ = git(&["commit", "-qm", "init"]);

        // 干净工作区 → 明确「无待审查改动」。
        assert_eq!(
            workspace_has_reviewable_changes(p),
            Some(false),
            "干净仓库应明确判定无改动（此前会白跑一轮 code_review）"
        );

        // 只写 agent 簿记目录（模拟 explore 流只落 trace/task json）。
        std::fs::create_dir_all(p.join(".latte/tasks")).unwrap();
        std::fs::write(p.join(".latte/tasks/LAT-100.json"), "{}").unwrap();
        assert_eq!(
            workspace_has_reviewable_changes(p),
            Some(false),
            "只动 .latte/ 仍应判无代码改动"
        );

        // 真改源码 → 应判有改动。
        std::fs::write(p.join("main.c"), "int main(){return 1;}\n").unwrap();
        assert_eq!(workspace_has_reviewable_changes(p), Some(true));
    }

    /// 非 git 目录 → None（无法判定），调用方保守维持链式审查。
    #[test]
    fn non_git_dir_yields_unknown() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            workspace_has_reviewable_changes(dir.path()),
            None,
            "非 git 仓库应返回 None，让调用方保守处理（不因探测失败而少审）"
        );
    }

    #[test]
    fn next_seq_increments() {
        let (_dir, mut store) = tmp_store();
        let a = make_task(&mut store, "a");
        let b = make_task(&mut store, "b");
        assert_eq!(a.id, "LAT-100");
        assert_eq!(b.id, "LAT-101");
        assert_eq!(store.meta().next_seq, 102);
    }

    #[test]
    fn import_sync_failure_before_publish_rolls_back() {
        for plan in [Some("planned"), None] {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path();
            let req = import_req(serde_json::json!({
                "plan_id": plan, "tasks": [{"title":"first"}]
            }));
            import_journal::FAIL_SYNC.with(|slot| {
                slot.replace(Some(cwd.join(".latte/.tasks-dirty")));
            });
            let err = import_tasks_standalone(cwd, &req).unwrap_err();
            assert!(err.contains("injected directory sync failure"), "{err}");
            let store = TaskStore::load(cwd).unwrap();
            assert!(store.list().is_empty());
            assert!(!store.plan_already_imported("planned"));
            assert!(!store.notion_dirty_contains("LAT-100"));
            assert_eq!(import_tasks_standalone(cwd, &req).unwrap(), ["LAT-100"]);
        }
    }

    #[test]
    fn import_sync_failure_after_publish_retains_journal_until_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let journal = cwd.join(".latte/tasks/.import-undo");
        let req = import_req(serde_json::json!({
            "plan_id": "published", "tasks": [{"title":"committed"}]
        }));
        let fail = || import_journal::FAIL_SYNC.with(|slot| {
            slot.replace(Some(cwd.join(".latte/tasks/imported-plans")));
        });
        fail();
        assert_eq!(import_tasks_standalone(cwd, &req).unwrap(), ["LAT-100"]);
        assert!(journal.exists());
        fail();
        assert!(TaskStore::load(cwd).is_err());
        assert!(journal.exists());
        let store = TaskStore::load(cwd).unwrap();
        assert!(!journal.exists());
        assert!(store.plan_already_imported("published"));
        assert_eq!(store.get("LAT-100").unwrap().title, "committed");
        assert!(import_tasks_standalone(cwd, &req).is_err());
        assert_eq!(TaskStore::load(cwd).unwrap().list().len(), 1);
    }

    #[test]
    fn import_sync_failure_during_rollback_replays_before_allocating() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let req = import_req(serde_json::json!({"tasks":[{"title":"rolled back"}]}));
        let journal = cwd.join(".latte/tasks/.import-undo");
        let err = run_import_transaction(&mut store, |s| -> Result<(), String> {
            import_tasks_into_inner(s, cwd, &req)?;
            import_journal::FAIL_SYNC.with(|slot| {
                slot.replace(Some(cwd.join(".latte/tasks")));
            });
            Err("cancel".to_owned())
        }).unwrap_err();
        assert!(err.contains("injected directory sync failure"), "{err}");
        assert!(journal.exists());
        assert_eq!(make_task(&mut store, "new task").id, "LAT-100");
        assert!(!journal.exists());
        assert_eq!(TaskStore::load(cwd).unwrap().get("LAT-100").unwrap().title, "new task");
    }

    #[test]
    fn import_crash_worker() {
        let Some(root) = std::env::var_os("LATTE_TEST_IMPORT_CRASH_ROOT") else { return };
        let cwd = Path::new(&root);
        let mut store = TaskStore::load(cwd).unwrap();
        let _guard = store.begin_allocation().unwrap();
        let req = import_req(serde_json::json!({
            "plan_id":"crash", "parent_id":"LAT-100",
            "tasks":[{"title":"child","subtasks":[{"title":"leaf"}]}]
        }));
        let marker = PlanImportMarker::global("crash");
        let draft = resolve_outline_draft(cwd, &req).unwrap();
        run_import_transaction(&mut store, |store| -> Result<(), String> {
            let marker = (!cwd.join("unmarked").exists()).then_some(&marker);
            let created = import_tasks_with_draft(store, cwd, &req, draft.as_deref(), marker)?;
            persist_import_todo(store, &created)?;
            if cwd.join("commit").exists() {
                store.import_journal.as_ref().unwrap().publish(store)?;
            }
            std::fs::write(cwd.join("ready"), "").unwrap();
            std::thread::sleep(std::time::Duration::from_secs(30));
            panic!("parent failed to stop worker");
        }).unwrap();
    }

    #[test]
    fn import_crash_recovery_respects_commit_boundary() {
        for mode in ["before-marker", "commit", "unmarked", "manual-edit"] {
            let committed = mode == "commit";
            let (dir, mut store) = tmp_store();
            let cwd = dir.path();
            let parent = make_task(&mut store, "parent");
            let old = attach_parent_outline(cwd, &mut store, &parent);
            let target = cwd.join("docs/outlines/replacement.md");
            if mode != "unmarked" {
                std::fs::write(&target, "original text").unwrap();
            }
            write_draft(cwd, "crash", "---\nschema: 1\ntask_id: LAT-100\ntitle: replacement\n---\n\
                <!-- node:LAT-100 -->\n<!-- children:start -->\n\
                <!-- node:tmp:child -->\n### child\n<!-- children:end -->\n");
            std::fs::write(cwd.join(mode), "").unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tasks::tests::import_crash_worker"])
                .env("LATTE_TEST_IMPORT_CRASH_ROOT", cwd)
                .spawn().unwrap();
            let start = std::time::Instant::now();
            while !cwd.join("ready").exists() && start.elapsed().as_secs() < 10 {
                assert!(child.try_wait().unwrap().is_none(), "import worker exited early");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(cwd.join("ready").exists());
            assert!(cwd.join(".latte/tasks/LAT-102.json").exists());
            let published = std::fs::read_to_string(&target).unwrap();
            assert!(published.contains("LAT-101"));
            if mode == "manual-edit" {
                std::fs::write(&target, "manual edit").unwrap();
                assert!(TaskStore::load(cwd).err().unwrap().to_string().contains("已被外部修改"));
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "manual edit");
                assert!(cwd.join(".latte/tasks/LAT-102.json").exists());
                std::fs::write(&target, published).unwrap();
            }
            for _ in 0..2 {
                let restored = TaskStore::load(cwd).unwrap();
                assert!(!cwd.join(".latte/tasks/.import-undo").exists());
                assert_eq!(restored.list().len(), if committed { 3 } else { 1 });
                assert_eq!(restored.meta().next_seq, if committed { 103 } else { 101 });
                assert_eq!(restored.plan_already_imported("crash"), committed);
                assert_eq!(restored.notion_dirty_contains("LAT-102"), committed);
                let path = restored.get(&parent.id).unwrap().outline_path.as_deref();
                if committed {
                    assert_eq!(restored.get("LAT-102").unwrap().state, "todo");
                    assert_eq!(path, Some("docs/outlines/replacement.md"));
                    assert!(std::fs::read_to_string(&target).unwrap().contains("LAT-101"));
                } else {
                    assert_eq!(path, Some(old.as_str()));
                    if mode == "unmarked" {
                        assert!(!target.exists());
                    } else {
                        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original text");
                    }
                }
            }
        }
    }

    #[test]
    fn failed_create_can_retry_without_reloading_board() {
        for name in ["board.json.tmp", "LAT-100.json.tmp"] {
            let (dir, mut store) = tmp_store();
            let root = dir.path().join(".latte/tasks");
            std::fs::create_dir(root.join(name)).unwrap();
            assert!(store.create("first", "", 2, vec![], None, None, None, None, "user").is_err());
            assert!(store.list().is_empty());
            assert!(!root.join("LAT-100.json").exists());
            assert_eq!(store.meta().next_seq, 100);
            std::fs::remove_dir(root.join(name)).unwrap();
            assert_eq!(make_task(&mut store, "retry").id, "LAT-100");
        }
    }

    #[tokio::test]
    async fn standalone_import_lock_contention_leaves_both_boards_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let b = test_backend(&dir);
        let req = import_req(serde_json::json!({
            "plan_id": "busy", "tasks": [{"title":"task"}]
        }));
        let guard = TaskStore::lock_allocator(cwd).unwrap();
        assert!(import_tasks_standalone(cwd, &req).unwrap_err().contains("请稍后重试"));
        assert_eq!(import_tasks(&b, req.clone()).await.unwrap_err().status, 409);
        assert!(b.tasks.read().list().is_empty());
        assert!(!b.tasks.read().plan_already_imported("busy"));
        drop(guard);
        assert_eq!(import_tasks_standalone(cwd, &req).unwrap(), ["LAT-100"]);
    }

    #[tokio::test]
    async fn standalone_import_survives_web_rollback_and_unreadable_task_collision() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let b = test_backend(&dir);
        let req = import_req(serde_json::json!({"tasks":[{"title":"CLI"}]}));
        import_tasks_standalone(cwd, &req).unwrap();
        let collision = cwd.join(".latte/tasks/LAT-102.json");
        std::fs::write(&collision, "unreadable task").unwrap();
        let web = import_req(serde_json::json!({
            "plan_id":"rollback", "tasks":[{"title":"first"},{"title":"second"}]
        }));
        let error = import_tasks(&b, web).await.unwrap_err();
        assert!(error.message.contains("拒绝覆盖"), "{error:?}");
        assert_eq!(std::fs::read_to_string(collision).unwrap(), "unreadable task");
        let store = TaskStore::load(cwd).unwrap();
        assert!(!store.plan_already_imported("rollback"));
        assert_eq!(store.get("LAT-100").unwrap().title, "CLI");
        assert_eq!(store.meta().next_seq, 101);
        assert!(!cwd.join(".latte/tasks/LAT-101.json").exists());
    }

    #[tokio::test]
    async fn standalone_import_shares_plan_markers_with_web() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let b = test_backend(&dir);
        let req = import_req(serde_json::json!({
            "plan_id": "cli-plan", "tasks": [{"title":"from CLI"}]
        }));
        import_tasks_standalone(cwd, &req).unwrap();
        assert!(import_tasks_standalone(cwd, &req).is_err());
        assert_eq!(import_tasks(&b, req).await.unwrap_err().status, 409);
        let web = import_req(serde_json::json!({
            "plan_id": "web-plan", "tasks": [{"title":"from Web"}]
        }));
        import_tasks(&b, web.clone()).await.unwrap();
        assert!(import_tasks_standalone(cwd, &web).is_err());
        assert_eq!(TaskStore::load(cwd).unwrap().list().len(), 2);
    }

    #[tokio::test]
    async fn standalone_import_cannot_be_overwritten_by_stale_web_board() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let b = test_backend(&dir);
        let req = import_req(serde_json::json!({"tasks":[{"title":"CLI"}]}));
        let cli = import_tasks_standalone(cwd, &req).unwrap();
        let web = import_tasks(&b, import_req(serde_json::json!({"tasks":[{"title":"Web"}]})))
            .await.unwrap().created;
        assert_ne!(cli, web);
        assert_eq!(b.tasks.read().get(&cli[0]).unwrap().title, "CLI");
        let next = import_tasks_standalone(cwd, &req).unwrap();
        let manual = make_task(&mut b.tasks.write(), "manual");
        assert_ne!(manual.id, next[0]);
        let store = TaskStore::load(cwd).unwrap();
        assert_eq!(store.list().len(), 4);
        assert_eq!(store.get(&cli[0]).unwrap().title, "CLI");
        assert_eq!(store.get(&web[0]).unwrap().title, "Web");
        assert_eq!(store.meta().next_seq, 104);
    }

    /// CLI 导入闭环的写读往返：`import_tasks_standalone`（无 UiBackend
    /// 入口）写出的 board.json + 任务文件，TaskStore 重新 load 回来
    /// 必须逐项一致——id 从 LAT-100 起、初始状态 todo（含 backlog→
    /// todo 两条 history）、子任务树随根创建、next_seq 推进。
    #[test]
    fn import_tasks_standalone_round_trips_through_task_store() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [
                { "title": "实现 ringbuf 读写", "priority": 2, "labels": ["core"],
                  "paths": ["src/"],
                  "subtasks": [{ "title": "补单测" }] },
                { "title": "写 README" }
            ]
        }))
        .expect("parse req");
        let created = import_tasks_standalone(cwd, &req).expect("import");
        assert_eq!(
            created,
            vec!["LAT-100", "LAT-101", "LAT-102"],
            "父先于子、深度优先"
        );

        // 重新 load（模拟另一个进程/重启后读同一份文件）。
        let store = TaskStore::load(cwd).expect("reload");
        assert_eq!(store.meta().next_seq, 103);
        let t0 = store.get("LAT-100").expect("LAT-100");
        assert_eq!(t0.state, "todo", "导入即进 todo");
        assert_eq!(t0.priority, 2);
        assert_eq!(t0.paths, vec!["src/".to_string()]);
        // history：创建（backlog）+ 导入落 todo 两条。
        assert_eq!(t0.history.len(), 2, "history: {:?}", t0.history);
        assert_eq!(t0.history[0].to, "backlog");
        assert_eq!(t0.history[1].from.as_deref(), Some("backlog"));
        assert_eq!(t0.history[1].to, "todo");
        // 子任务挂在根任务下。
        let t1 = store.get("LAT-101").expect("LAT-101");
        assert_eq!(t1.parent_id.as_deref(), Some("LAT-100"));
        assert_eq!(t1.title, "补单测");
        assert!(store.get("LAT-102").expect("LAT-102").parent_id.is_none());
    }

    /// P1 回归（实测实录）：拆分 workflow 失败必须回写看板。
    /// 此前失败只打 stderr，看板永远停在「已发起拆分」，用户只看到
    /// 「不弹窗」却查不到原因。
    #[test]
    fn refine_failure_note_is_actionable() {
        let err: Result<String, String> = Err(
            "step 'gate' 循环条件「VERDICT: ACCEPT」在 2 次迭代后仍未满足\
             （已达 max_iterations=2）"
                .into(),
        );
        let note = refine_outcome_note("ui-1-2", &err);
        assert!(note.contains("拆分失败"), "必须明说失败: {note}");
        assert!(note.contains("ui-1-2"), "必须带 session 便于追溯: {note}");
        assert!(note.contains("max_iterations"), "必须保留失败原因: {note}");
    }

    /// 过长的 workflow 错误摘要要截断，避免把整份产出灌进看板。
    #[test]
    fn refine_failure_note_is_truncated() {
        let long: Result<String, String> = Err("x".repeat(5000));
        let note = refine_outcome_note("s", &long);
        assert!(
            note.chars().count() < 400,
            "应截断: {} 字符",
            note.chars().count()
        );
    }

    /// 成功也要留痕：成功却没弹窗 = 本次没产出可提交清单，用户需要知道。
    #[test]
    fn refine_success_note_explains_missing_popup() {
        let ok: Result<String, String> = Ok("done".into());
        let note = refine_outcome_note("ui-9", &ok);
        assert!(note.contains("已完成"), "{note}");
        assert!(note.contains("弹窗"), "应解释没弹窗的含义: {note}");
        assert!(!note.contains("失败"), "成功路径不应出现失败字样: {note}");
    }

    /// 回写只记 note、不改任务状态（拆分不影响任务生命周期）。
    #[test]
    fn refine_outcome_records_note_without_state_change() {
        let (_dir, mut store) = tmp_store();
        let t = make_task(&mut store, "待拆分");
        let before_state = t.state.clone();
        let before_len = t.history.len();

        let task = store.get_mut(&t.id).expect("task");
        task.push_note(
            "workflow",
            refine_outcome_note("ui-x", &Err("gate 撞上限".into())),
            now_ms(),
        );

        let after = store.get(&t.id).expect("task");
        assert_eq!(after.state, before_state, "拆分回写不得改状态");
        assert_eq!(after.history.len(), before_len + 1, "应新增一条 history");
        let last = after.history.last().expect("history");
        assert_eq!(last.actor, "workflow");
        assert_eq!(last.from, None, "note 不带状态迁移");
        assert!(
            last.note.as_deref().unwrap_or("").contains("拆分失败"),
            "{:?}",
            last.note
        );
    }

    #[test]
    fn atomic_write_leaves_no_tmp_files() {
        let (dir, mut store) = tmp_store();
        make_task(&mut store, "x");
        let tasks_dir = dir.path().join(".latte/tasks");
        let tmps: Vec<_> = std::fs::read_dir(&tasks_dir)
            .expect("read_dir")
            .flatten()
            .filter(|e| e.path().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(tmps.is_empty(), "原子写不应留下 .tmp 文件: {tmps:?}");
    }

    #[test]
    fn parent_child_rules_enforced() {
        let (_dir, mut store) = tmp_store();
        let parent = make_task(&mut store, "父");
        let child = store
            .create(
                "子",
                "",
                3,
                vec![],
                None,
                Some(parent.id.clone()),
                None,
                None,
                "user",
            )
            .expect("create child");
        assert_eq!(child.parent_id.as_deref(), Some(parent.id.as_str()));
        assert_eq!(child.sub_order, 0);
        // parent 必须存在。
        let err = store
            .create(
                "孤儿",
                "",
                3,
                vec![],
                None,
                Some("LAT-999".into()),
                None,
                None,
                "user",
            )
            .unwrap_err();
        assert!(err.contains("不存在"), "{err}");
        // 任意深度任务树：三层（父→子→孙）可以建。
        let grandchild = store
            .create(
                "孙",
                "",
                3,
                vec![],
                None,
                Some(child.id.clone()),
                None,
                None,
                "user",
            )
            .expect("第三层（孙）应可创建");
        assert_eq!(grandchild.parent_id.as_deref(), Some(child.id.as_str()));
        assert_eq!(store.root_of(&grandchild.id), parent.id);
        assert_eq!(
            store.descendants_of(&parent.id),
            vec![child.id.clone(), grandchild.id.clone()],
            "后代 BFS：子先于孙"
        );
        // sub_order 递增。
        let child2 = store
            .create(
                "子2",
                "",
                3,
                vec![],
                None,
                Some(parent.id.clone()),
                None,
                None,
                "user",
            )
            .expect("child2");
        assert_eq!(child2.sub_order, 1);
        // 后代聚合（递归统计整棵子树：子×2 + 孙×1）。
        let view = store.view(store.get(&parent.id).unwrap());
        assert_eq!(view.sub_total, 3);
        assert_eq!(view.sub_state_counts.get("backlog"), Some(&3));
        assert_eq!(view.sub_done, 0);
    }

    /// 环检测两路：validate_reparent 拒绝挂到自身/后代下；
    /// create 在既有数据异常成环时靠 visited 兜底不死循环。
    #[test]
    fn reparent_cycle_rejected_and_create_survives_corrupt_cycle() {
        let (_dir, mut store) = tmp_store();
        let a = make_task(&mut store, "A");
        let b = store
            .create(
                "B",
                "",
                3,
                vec![],
                None,
                Some(a.id.clone()),
                None,
                None,
                "user",
            )
            .expect("B");
        let c = store
            .create(
                "C",
                "",
                3,
                vec![],
                None,
                Some(b.id.clone()),
                None,
                None,
                "user",
            )
            .expect("C");
        // 挂到自身或后代之下 → 成环，拒绝。
        let err = store.validate_reparent(&a.id, &a.id).unwrap_err();
        assert!(err.contains("环"), "{err}");
        let err = store.validate_reparent(&a.id, &c.id).unwrap_err();
        assert!(err.contains("环"), "{err}");
        // 反向（后代挂到祖先下）合法；带子树移动也合法（B 有子任务 C）。
        assert!(store.validate_reparent(&c.id, &a.id).is_ok());
        assert!(store.validate_reparent(&b.id, &a.id).is_ok());
        // 新任务 id 不会出现在任何已有链上，create 天然无环。
        let d = store
            .create(
                "D",
                "",
                3,
                vec![],
                None,
                Some(c.id.clone()),
                None,
                None,
                "user",
            )
            .expect("深层创建");
        assert_eq!(store.root_of(&d.id), a.id);
        // 数据异常兜底：人为造成环（A↔B）后 create / root_of 不死循环。
        store.get_mut(&a.id).unwrap().parent_id = Some(b.id.clone());
        let e = store
            .create(
                "E",
                "",
                3,
                vec![],
                None,
                Some(a.id.clone()),
                None,
                None,
                "user",
            )
            .expect("环数据下 create 应靠 visited 兜底正常返回");
        assert_eq!(e.parent_id.as_deref(), Some(a.id.as_str()));
        let _ = store.root_of(&a.id);
    }

    #[test]
    fn state_change_records_history() {
        let (_dir, mut store) = tmp_store();
        let t = make_task(&mut store, "h");
        let now = now_ms();
        store
            .get_mut(&t.id)
            .unwrap()
            .set_state("todo", "user", None, now);
        store.persist(&t.id).unwrap();
        let t = store.get(&t.id).unwrap().clone();
        assert_eq!(t.state, "todo");
        assert_eq!(t.history.len(), 2, "创建 1 条 + 变迁 1 条");
        let h = &t.history[1];
        assert_eq!(h.from.as_deref(), Some("backlog"));
        assert_eq!(h.to, "todo");
        assert_eq!(h.actor, "user");
        // 同值 set_state 不再记 history。
        let len_before = t.history.len();
        store
            .get_mut(&t.id)
            .unwrap()
            .set_state("todo", "user", None, now);
        assert_eq!(store.get(&t.id).unwrap().history.len(), len_before);
    }

    #[test]
    fn due_tasks_selects_only_due_todo() {
        let (_dir, mut store) = tmp_store();
        let now = now_ms();
        // 到期 todo
        let due = store
            .create(
                "到期",
                "",
                3,
                vec![],
                None,
                None,
                Some(now - 1000),
                None,
                "user",
            )
            .unwrap();
        store
            .get_mut(&due.id)
            .unwrap()
            .set_state("todo", "user", None, now);
        // 未到期 todo
        let future = store
            .create(
                "未到期",
                "",
                3,
                vec![],
                None,
                None,
                Some(now + 60_000),
                None,
                "user",
            )
            .unwrap();
        store
            .get_mut(&future.id)
            .unwrap()
            .set_state("todo", "user", None, now);
        // backlog 且已到期（不应选出：只派 todo）
        store
            .create(
                "backlog到期",
                "",
                3,
                vec![],
                None,
                None,
                Some(now - 1000),
                None,
                "user",
            )
            .unwrap();
        store.persist(&due.id).unwrap();
        store.persist(&future.id).unwrap();
        let ids = store.due_task_ids(now);
        assert_eq!(ids, vec![due.id.clone()]);
    }

    #[test]
    fn delete_moves_file_to_archive() {
        let (dir, mut store) = tmp_store();
        let t = make_task(&mut store, "删我");
        let file = dir
            .path()
            .join(".latte/tasks")
            .join(format!("{}.json", t.id));
        assert!(file.exists());
        store.delete(&t.id).expect("delete");
        assert!(store.get(&t.id).is_none(), "内存中应移除");
        assert!(!file.exists(), "原位置文件应移走");
        let archived = dir
            .path()
            .join(".latte/tasks/archive")
            .join(format!("{}.json", t.id));
        assert!(archived.exists(), "文件应在 archive/ 下");
        // 删不存在的任务 → 错误。
        assert!(store.delete("LAT-999").is_err());
        // 重新加载不应恢复已归档任务。
        let store2 = TaskStore::load(dir.path()).expect("reload");
        assert!(store2.get(&t.id).is_none());
    }

    // ─── workflow 绑定 + 导入 ──────────────────────────────────────

    /// 旧落盘文件（无 `workflow` 字段）必须能反序列化 → None。
    #[test]
    fn task_without_workflow_field_deserializes() {
        let raw = r#"{
            "schema": 1,
            "id": "LAT-100",
            "title": "旧任务",
            "priority": 3,
            "state": "backlog",
            "created_at": 1,
            "updated_at": 1
        }"#;
        let t: Task = serde_json::from_str(raw).expect("parse old task json");
        assert_eq!(t.workflow, None);
        assert_eq!(t.description, "");
        assert!(t.labels.is_empty());
    }

    /// TaskPatch.workflow 双层 Option：缺省 = 不变，null = 解绑，字符串 = 绑定。
    #[test]
    fn patch_workflow_double_option_semantics() {
        let p: TaskPatch = serde_json::from_str("{}").expect("empty patch");
        assert!(p.workflow.is_none(), "缺省 = 不变");
        let p: TaskPatch = serde_json::from_str(r#"{"workflow": null}"#).expect("null patch");
        assert_eq!(p.workflow, Some(None), "null = 解绑");
        let p: TaskPatch =
            serde_json::from_str(r#"{"workflow": "tdd_development"}"#).expect("set patch");
        assert_eq!(
            p.workflow,
            Some(Some("tdd_development".to_string())),
            "字符串 = 绑定"
        );
    }

    /// 项目 `.latte/workflows.d/<name>.toml` fixture（名字必须满足
    /// workflow 命名规则，内容是合法 WorkflowDef）。
    fn write_workflow_fixture(cwd: &Path, name: &str) {
        let dir = cwd.join(".latte/workflows.d");
        std::fs::create_dir_all(&dir).expect("mkdir workflows.d");
        std::fs::write(
            dir.join(format!("{name}.toml")),
            format!(
                "name = \"{name}\"\ndescription = \"test\"\n[[steps]]\nid = \"s\"\nspeakers = [\"pm\"]\nprompt = \"do {{{{topic}}}}\"\n"
            ),
        )
        .expect("write workflow fixture");
    }

    #[test]
    fn import_creates_parents_and_children() {
        let (dir, mut store) = tmp_store();
        write_workflow_fixture(dir.path(), "tdd_development");
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [
                {
                    "title": "父任务",
                    "description": "d",
                    "priority": 1,
                    "labels": ["a", "b"],
                    "workflow": "tdd_development",
                    "subtasks": [
                        { "title": "子一" },
                        { "title": "子二", "priority": 4 }
                    ]
                },
                { "title": "独立任务" }
            ]
        }))
        .expect("parse import request");
        let created =
            import_tasks_into(&mut store, dir.path(), &req).expect("import should succeed");
        assert_eq!(created, vec!["LAT-100", "LAT-101", "LAT-102", "LAT-103"]);
        let parent = store.get("LAT-100").expect("parent");
        assert_eq!(parent.state, "backlog");
        assert_eq!(parent.priority, 1);
        assert_eq!(parent.labels, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(parent.workflow.as_deref(), Some("tdd_development"));
        assert_eq!(parent.history[0].actor, "import");
        let c1 = store.get("LAT-101").expect("child1");
        let c2 = store.get("LAT-102").expect("child2");
        assert_eq!(c1.parent_id.as_deref(), Some("LAT-100"));
        assert_eq!(c1.sub_order, 0);
        assert_eq!(c2.parent_id.as_deref(), Some("LAT-100"));
        assert_eq!(c2.sub_order, 1);
        assert_eq!(c2.priority, 4);
        assert_eq!(c1.state, "backlog");
        // 缺省字段：priority 3、无 workflow、无 labels。
        let solo = store.get("LAT-103").expect("solo");
        assert_eq!(solo.priority, 3);
        assert_eq!(solo.workflow, None);
    }

    #[test]
    fn import_rejects_empty_title() {
        let (dir, mut store) = tmp_store();
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [{ "title": "  " }]
        }))
        .expect("parse");
        let err = import_tasks_into(&mut store, dir.path(), &req).unwrap_err();
        assert!(err.contains("title 不能为空"), "{err}");
        assert!(store.list().is_empty(), "失败不应留下任务");
    }

    #[test]
    fn import_rejects_bad_priority() {
        let (dir, mut store) = tmp_store();
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [{ "title": "ok" }, { "title": "坏优先级", "priority": 9 }]
        }))
        .expect("parse");
        let err = import_tasks_into(&mut store, dir.path(), &req).unwrap_err();
        assert!(err.contains("坏优先级"), "{err}");
        assert!(err.contains("priority"), "{err}");
        assert!(
            store.list().is_empty(),
            "preflight 失败必须保持零副作用，不能留下前面已创建的任务"
        );
        assert!(store.get("LAT-100").is_none());
    }

    #[test]
    fn import_accepts_deep_nesting() {
        let (dir, mut store) = tmp_store();
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [{
                "title": "父",
                "subtasks": [{ "title": "子", "subtasks": [{ "title": "孙" }] }]
            }]
        }))
        .expect("parse");
        let created =
            import_tasks_into(&mut store, dir.path(), &req).expect("任意深度嵌套应导入成功");
        assert_eq!(
            created,
            vec!["LAT-100", "LAT-101", "LAT-102"],
            "父先于子，深度优先"
        );
        let child = store.get("LAT-101").expect("child");
        let grandchild = store.get("LAT-102").expect("grandchild");
        assert_eq!(child.parent_id.as_deref(), Some("LAT-100"));
        assert_eq!(grandchild.parent_id.as_deref(), Some("LAT-101"));
        assert_eq!(store.root_of("LAT-102"), "LAT-100");
    }

    #[test]
    fn import_rejects_unknown_workflow() {
        let (dir, mut store) = tmp_store();
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [{ "title": "x", "workflow": "no_such_wf_xyz" }]
        }))
        .expect("parse");
        let err = import_tasks_into(&mut store, dir.path(), &req).unwrap_err();
        assert!(err.contains("unknown workflow 'no_such_wf_xyz'"), "{err}");
    }

    /// 回归：plan 工具约定「没有贴合的 workflow 必须留空」，产出就是
    /// `workflow: ""`——空串/空白必须视为「不绑定」，整单 400 是 bug
    /// （实测现场：6 个任务全部 workflow:"" 被 unknown workflow ''
    /// 拒绝）。子任务同理。
    #[test]
    fn import_treats_empty_workflow_as_unbound() {
        let (dir, mut store) = tmp_store();
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [{
                "title": "父",
                "workflow": "",
                "subtasks": [{ "title": "子", "workflow": "  " }]
            }]
        }))
        .expect("parse");
        let created =
            import_tasks_into(&mut store, dir.path(), &req).expect("空 workflow 不应报错");
        assert_eq!(created.len(), 2);
        let parent = store.get(&created[0]).expect("parent");
        assert_eq!(parent.workflow, None, "空串应归一化为不绑定");
        let child = store.get(&created[1]).expect("child");
        assert_eq!(child.workflow, None);
        assert_eq!(child.parent_id.as_deref(), Some(parent.id.as_str()));
    }

    /// 标题超过 80 字符截断而非报错。
    #[test]
    fn import_truncates_long_title() {
        let (dir, mut store) = tmp_store();
        let long = "题".repeat(100);
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [{ "title": long }]
        }))
        .expect("parse");
        let created = import_tasks_into(&mut store, dir.path(), &req).expect("import");
        let t = store.get(&created[0]).expect("task");
        assert_eq!(t.title.chars().count(), 80);
    }

    // ─── workflow 跑完后的自动状态迁移（apply_workflow_finish） ──────

    /// 造一个 in_progress、带一条未结束 run 的任务。
    fn make_running_task(store: &mut TaskStore, title: &str) -> Task {
        let t = make_task(store, title);
        let now = now_ms();
        {
            let t = store.get_mut(&t.id).unwrap();
            t.set_state("in_progress", "user", None, now);
            t.runs.push(TaskRun {
                session_id: "ui-test".into(),
                started_at: now,
                ended_at: None,
                result: None,
            });
        }
        store.persist(&t.id).unwrap();
        store.get(&t.id).unwrap().clone()
    }

    #[test]
    fn workflow_finish_ok_moves_to_human_review() {
        let (_dir, mut store) = tmp_store();
        let t = make_running_task(&mut store, "wf 成功");
        let summary = format!("{}结论", "x".repeat(600));
        apply_workflow_finish(&mut store, &t.id, Ok(summary), false, now_ms(), "ui-test")
            .expect("finish");
        let t = store.get(&t.id).unwrap();
        assert_eq!(t.state, "human_review");
        let run = t.runs.last().unwrap();
        assert!(run.ended_at.is_some());
        assert_eq!(run.result.as_deref(), Some("completed"));
        // 摘要取末尾 500 字符，history actor = workflow。
        let h = t.history.last().unwrap();
        assert_eq!(h.actor, "workflow");
        assert_eq!(h.to, "human_review");
        let note = h.note.as_deref().expect("note");
        assert_eq!(note.chars().count(), 500);
        assert!(note.ends_with("结论"));
    }

    #[test]
    fn workflow_finish_err_moves_back_to_todo() {
        let (_dir, mut store) = tmp_store();
        let t = make_running_task(&mut store, "wf 失败");
        apply_workflow_finish(
            &mut store,
            &t.id,
            Err("boom".into()),
            false,
            now_ms(),
            "ui-test",
        )
        .expect("finish");
        let t = store.get(&t.id).unwrap();
        assert_eq!(t.state, "todo");
        let run = t.runs.last().unwrap();
        assert!(run.ended_at.is_some());
        assert_eq!(run.result.as_deref(), Some("failed"));
        let h = t.history.last().unwrap();
        assert_eq!(h.actor, "workflow");
        assert_eq!(h.note.as_deref(), Some("boom"));
    }

    #[test]
    fn workflow_finish_cancelled_marks_aborted() {
        let (_dir, mut store) = tmp_store();
        let t = make_running_task(&mut store, "wf 取消");
        apply_workflow_finish(
            &mut store,
            &t.id,
            Err("cancelled".into()),
            true,
            now_ms(),
            "ui-test",
        )
        .expect("finish");
        let t = store.get(&t.id).unwrap();
        assert_eq!(t.state, "todo");
        assert_eq!(t.runs.last().unwrap().result.as_deref(), Some("aborted"));
    }

    /// abort_task 已先收尾（run 已 ended、state 已回 todo）时，
    /// finish 不得再次迁移状态。
    // ─── 父子联动 + 家族互斥 ─────────────────────────────────────

    fn make_child(store: &mut TaskStore, parent: &Task, title: &str) -> Task {
        store
            .create(
                title,
                "desc",
                2,
                vec![],
                None,
                Some(parent.id.clone()),
                None,
                None,
                "user",
            )
            .expect("create child")
    }

    #[test]
    fn parent_completes_when_all_children_done() {
        let (_dir, mut store) = tmp_store();
        let p = make_task(&mut store, "父任务");
        let c1 = make_child(&mut store, &p, "子1");
        let c2 = make_child(&mut store, &p, "子2");
        let now = now_ms();
        for c in [&c1, &c2] {
            store
                .get_mut(&c.id)
                .unwrap()
                .set_state("done", "user", None, now);
            let snap = store.get(&c.id).unwrap().clone();
            maybe_complete_parent(&mut store, &snap, now);
        }
        let p = store.get(&p.id).unwrap();
        assert_eq!(p.state, "done", "全部子任务 done 后父任务应自动完成");
        assert_eq!(p.history.last().unwrap().actor, "workflow");
    }

    #[test]
    fn parent_stays_when_child_cancelled_or_pending() {
        let (_dir, mut store) = tmp_store();
        let p = make_task(&mut store, "父任务");
        let c1 = make_child(&mut store, &p, "子1");
        let c2 = make_child(&mut store, &p, "子2");
        let now = now_ms();
        store
            .get_mut(&c1.id)
            .unwrap()
            .set_state("done", "user", None, now);
        store
            .get_mut(&c2.id)
            .unwrap()
            .set_state("cancelled", "user", None, now);
        let snap = store.get(&c2.id).unwrap().clone();
        maybe_complete_parent(&mut store, &snap, now);
        assert_eq!(
            store.get(&p.id).unwrap().state,
            "backlog",
            "有 cancelled 子任务不得自动完成"
        );
    }

    /// v2 语义：**未声明 paths** 时同族仍然串行（无法证明不冲突）。
    #[test]
    fn family_conflict_detects_running_sibling_and_parent() {
        let (_dir, mut store) = tmp_store();
        let p = make_task(&mut store, "父任务");
        let c1 = make_child(&mut store, &p, "子1");
        let c2 = make_child(&mut store, &p, "子2");
        let conflict_id =
            |s: &TaskStore, id: &str| family_running_conflict(s, id).map(|(cid, _)| cid);
        // 兄弟 in_progress + 双方都没声明 paths → c2 冲突
        store
            .get_mut(&c1.id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        assert_eq!(conflict_id(&store, &c2.id).as_deref(), Some(c1.id.as_str()));
        // 兄弟空闲 → 无冲突
        store
            .get_mut(&c1.id)
            .unwrap()
            .set_state("todo", "user", None, now_ms());
        assert!(conflict_id(&store, &c2.id).is_none());
        // 容器父任务 in_progress **不再**阻塞它自己的子任务（否则子任务
        // 永远开不了跑）——父作为聚合容器在跑时，子任务照常派发。
        store
            .get_mut(&p.id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        assert!(
            conflict_id(&store, &c2.id).is_none(),
            "容器父任务在跑不应阻塞子任务派发"
        );
        store
            .get_mut(&p.id)
            .unwrap()
            .set_state("todo", "user", None, now_ms());
        // 但子任务在跑 → 父任务被当叶子派发仍算冲突（父不该重复挑起）。
        store
            .get_mut(&c1.id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        assert_eq!(conflict_id(&store, &p.id).as_deref(), Some(c1.id.as_str()));
    }

    /// v2 核心放开：同族兄弟**两边都声明了互不重叠的 paths** → 可并行。
    /// 这条是「同树下的任务能并行跑」的回归防线（v1 一律串行）。
    #[test]
    fn family_siblings_with_disjoint_paths_run_in_parallel() {
        let (_dir, mut store) = tmp_store();
        let p = make_task(&mut store, "父任务");
        let c1 = make_child(&mut store, &p, "子1");
        let c2 = make_child(&mut store, &p, "子2");
        store.get_mut(&c1.id).unwrap().paths = vec!["src/a".into()];
        store.get_mut(&c2.id).unwrap().paths = vec!["src/b".into()];
        store
            .get_mut(&c1.id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        assert!(
            family_running_conflict(&store, &c2.id).is_none(),
            "同族但范围不重叠的兄弟应可并行"
        );
        // 范围重叠 → 仍然互斥，原因里带上重叠的那对路径。
        store.get_mut(&c2.id).unwrap().paths = vec!["src/a/inner.rs".into()];
        let (cid, why) = family_running_conflict(&store, &c2.id).expect("重叠应冲突");
        assert_eq!(cid, c1.id);
        assert!(why.contains("src/a"), "原因应点名重叠路径：{why}");
        // 只有一边声明 → 无法证明不冲突，保守串行。
        store.get_mut(&c2.id).unwrap().paths = vec![];
        assert!(
            family_running_conflict(&store, &c2.id).is_some(),
            "一方未声明 paths 时必须保守串行"
        );
    }

    /// 只读任务不参与写冲突：一本学习书每章都带「只读」+ 同一个产物前缀
    /// （`docs/learn`），不该被排成串行。
    ///
    /// 回归 2026-11-22 linux 学习书：前置的 plan 校验已修好只读豁免，但看板
    /// 侧 `task_conflict_paths` 仍无条件拼 `paths + artifact_paths`，15 章会
    /// 互相 409、被 scheduler 排成严格串行。
    #[test]
    fn readonly_siblings_run_in_parallel() {
        let (_dir, mut store) = tmp_store();
        let p = make_task(&mut store, "学习书");
        let c1 = make_child(&mut store, &p, "ch01");
        let c2 = make_child(&mut store, &p, "ch02");
        for c in [&c1, &c2] {
            let t = store.get_mut(&c.id).unwrap();
            t.labels = vec!["学习".into(), "只读".into()];
            t.artifact_paths = Some(vec!["docs/learn".into()]);
        }
        store
            .get_mut(&c1.id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        assert!(
            family_running_conflict(&store, &c2.id).is_none(),
            "只读任务共用 docs/learn 不该互斥"
        );

        // 去掉只读标记 → 同一产物前缀必须重新互斥。
        store.get_mut(&c1.id).unwrap().labels = vec![];
        store.get_mut(&c2.id).unwrap().labels = vec![];
        let (cid, _why) = family_running_conflict(&store, &c2.id).expect("非只读须仍互斥");
        assert_eq!(cid, c1.id);
    }

    /// 跨层（根与孙）冲突：家族 = 同一 root 的整棵任务树。
    #[test]
    fn family_conflict_spans_whole_tree() {
        let (_dir, mut store) = tmp_store();
        let root = make_task(&mut store, "根");
        let a = make_child(&mut store, &root, "A");
        let b = make_child(&mut store, &root, "B");
        let g = make_child(&mut store, &a, "孙G");
        let conflict_id =
            |s: &TaskStore, id: &str| family_running_conflict(s, id).map(|(cid, _)| cid);
        // 孙在跑 → 根不能当叶子重复派发（跨层冲突）。
        store
            .get_mut(&g.id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        assert_eq!(
            conflict_id(&store, &root.id).as_deref(),
            Some(g.id.as_str()),
            "孙在跑应阻塞根被当叶子派发"
        );
        // 同树跨分支：叔伯 B 在跑 → 阻塞孙 G。
        store
            .get_mut(&g.id)
            .unwrap()
            .set_state("todo", "user", None, now_ms());
        store
            .get_mut(&b.id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        assert_eq!(
            conflict_id(&store, &g.id).as_deref(),
            Some(b.id.as_str()),
            "同树跨分支在跑应算冲突"
        );
        // 但容器祖先（根/A）在跑只是聚合标记，不阻塞后代派发。
        store
            .get_mut(&b.id)
            .unwrap()
            .set_state("todo", "user", None, now_ms());
        store
            .get_mut(&root.id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        store
            .get_mut(&a.id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        assert!(
            conflict_id(&store, &g.id).is_none(),
            "容器祖先在跑不应阻塞后代"
        );
    }

    /// maybe_complete_parent 多层冒泡：叶全 done → 中层 done → 根 done。
    #[test]
    fn maybe_complete_parent_bubbles_up_to_root() {
        let (_dir, mut store) = tmp_store();
        let root = make_task(&mut store, "根");
        let mid = make_child(&mut store, &root, "中");
        let leaf1 = make_child(&mut store, &mid, "叶1");
        let leaf2 = make_child(&mut store, &mid, "叶2");
        let now = now_ms();
        for l in [&leaf1, &leaf2] {
            store
                .get_mut(&l.id)
                .unwrap()
                .set_state("done", "user", None, now);
            let snap = store.get(&l.id).unwrap().clone();
            maybe_complete_parent(&mut store, &snap, now);
        }
        assert_eq!(
            store.get(&mid.id).unwrap().state,
            "done",
            "叶全 done → 中层收尾"
        );
        assert_eq!(store.get(&root.id).unwrap().state, "done", "应冒泡到根");
    }

    /// 冒泡停在未完成的层：根的另一支未完 → 中层收尾、根不动。
    #[test]
    fn maybe_complete_parent_stops_at_unfinished_level() {
        let (_dir, mut store) = tmp_store();
        let root = make_task(&mut store, "根");
        let mid = make_child(&mut store, &root, "中");
        let _other = make_child(&mut store, &root, "另一支");
        let leaf = make_child(&mut store, &mid, "叶");
        let now = now_ms();
        store
            .get_mut(&leaf.id)
            .unwrap()
            .set_state("done", "user", None, now);
        let snap = store.get(&leaf.id).unwrap().clone();
        maybe_complete_parent(&mut store, &snap, now);
        assert_eq!(store.get(&mid.id).unwrap().state, "done");
        assert_eq!(
            store.get(&root.id).unwrap().state,
            "backlog",
            "另一支未完，根不得收尾"
        );
    }

    /// view 递归聚合：sub_* 统计整棵子树的全部后代。
    #[test]
    fn view_aggregates_all_descendants() {
        let (_dir, mut store) = tmp_store();
        let root = make_task(&mut store, "根");
        let a = make_child(&mut store, &root, "A");
        let g1 = make_child(&mut store, &a, "孙1");
        let _g2 = make_child(&mut store, &a, "孙2");
        let now = now_ms();
        store
            .get_mut(&g1.id)
            .unwrap()
            .set_state("done", "user", None, now);
        store
            .get_mut(&a.id)
            .unwrap()
            .set_state("todo", "user", None, now);
        let view = store.view(store.get(&root.id).unwrap());
        assert_eq!(view.sub_total, 3, "根的后代 = A + 孙×2");
        assert_eq!(view.sub_done, 1);
        assert_eq!(view.sub_state_counts.get("done"), Some(&1));
        assert_eq!(view.sub_state_counts.get("todo"), Some(&1));
        assert_eq!(view.sub_state_counts.get("backlog"), Some(&1));
        // 中间层只聚合自己的子树。
        let view_a = store.view(store.get(&a.id).unwrap());
        assert_eq!(view_a.sub_total, 2);
        assert_eq!(view_a.sub_done, 1);
    }

    #[test]
    fn container_detection_ignores_terminal_children() {
        let (_dir, mut store) = tmp_store();
        let p = make_task(&mut store, "容器父");
        let c1 = make_child(&mut store, &p, "子1");
        let c2 = make_child(&mut store, &p, "子2");
        let now = now_ms();
        // 有未完成子任务 → 是容器
        assert!(is_container_with_pending_children(&store, &p.id));
        // 无子任务的叶子 → 不是容器
        assert!(!is_container_with_pending_children(&store, &c1.id));
        // 子任务全进终态（done/cancelled）→ 不再是容器（可自行收尾）
        store
            .get_mut(&c1.id)
            .unwrap()
            .set_state("done", "user", None, now);
        store
            .get_mut(&c2.id)
            .unwrap()
            .set_state("cancelled", "user", None, now);
        assert!(!is_container_with_pending_children(&store, &p.id));
    }

    // ─── 跨族文件范围互斥（paths） ───────────────────────────────

    #[test]
    fn paths_overlap_prefix_and_segment_boundary() {
        let a = || vec!["src/foo".to_string()];
        // 目录覆盖文件 / 文件在目录内 / 完全相同 → 重叠
        assert!(paths_overlap(&a(), &["src/foo/bar.rs".into()]));
        assert!(paths_overlap(&["src/foo/bar.rs".into()], &a()));
        assert!(paths_overlap(&a(), &a()));
        // 路径段边界：src/foo 与 src/foobar 只是字符串前缀，不算重叠
        assert!(!paths_overlap(&a(), &["src/foobar".into()]));
        assert!(!paths_overlap(&a(), &["src/foobar/x.rs".into()]));
        // 互不相关的路径
        assert!(!paths_overlap(&a(), &["src/baz".into()]));
        // 对称性：祖先/后代方向反过来同样算重叠。
        assert!(paths_overlap(&a(), &["src".into()]));
        assert!(paths_overlap(&["src".into()], &a()));
    }

    #[test]
    fn paths_overlap_empty_never_conflicts() {
        let a = vec!["src/foo".to_string()];
        assert!(!paths_overlap(&[], &a));
        assert!(!paths_overlap(&a, &[]));
        assert!(!paths_overlap(&[], &[]));
        // 规范化后为空的声明（"./"、"/"）视作未声明
        assert!(!paths_overlap(&["./".into()], &a));
        assert!(!paths_overlap(&a, &["/".into()]));
    }

    #[test]
    fn paths_overlap_normalizes_dot_and_trailing_slash() {
        let a = vec!["./src/foo/".to_string()];
        assert!(paths_overlap(&a, &["src/foo".into()]));
        assert!(paths_overlap(&a, &["src/foo/bar.rs".into()]));
        assert_eq!(normalize_declared_path("./src//foo/"), "src/foo");
    }

    #[test]
    fn book_articles_share_inputs_but_never_writes_in_either_conflict_check() {
        let (_dir, mut store) = tmp_store();
        let parent = make_task(&mut store, "章");
        let a = make_child(&mut store, &parent, "分配");
        let b = make_child(&mut store, &parent, "释放");
        for (task, page) in [(&a, "alloc"), (&b, "free")] {
            let item = store.get_mut(&task.id).unwrap();
            item.task_type = Some("code2book_article".into());
            item.paths = vec!["src/arena.c".into()];
            item.artifact_paths = Some(vec![format!("docs/{page}.md"), format!("docs/{page}.html")]);
        }
        store.get_mut(&a.id).unwrap().set_state("in_progress", "user", None, now_ms());
        let check = |store: &TaskStore, conflict: bool| {
            assert_eq!(family_running_conflict(store, &b.id).is_some(), conflict);
            assert_eq!(path_running_conflict(store, &b.id).is_some(), conflict);
        };
        check(&store, false);
        for path in ["docs/alloc.html", "docs", "src/arena.c"] {
            store.get_mut(&b.id).unwrap().artifact_paths = Some(vec![path.into()]);
            check(&store, true);
        }
        store.get_mut(&b.id).unwrap().artifact_paths = None;
        check(&store, true);
        store.get_mut(&b.id).unwrap().artifact_paths = Some(vec!["docs/free.md".into()]);
        store.get_mut(&b.id).unwrap().task_type = Some("feature".into());
        check(&store, true);
    }

    #[test]
    fn path_conflict_cross_family() {
        let (_dir, mut store) = tmp_store();
        // 无亲缘关系的两个任务：a 在跑且声明了范围。
        let a = make_task(&mut store, "改 ringbuf");
        store.get_mut(&a.id).unwrap().paths = vec!["src/ringbuf".into()];
        store
            .get_mut(&a.id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        let b = make_task(&mut store, "改 ringbuf 测试");
        store.get_mut(&b.id).unwrap().paths = vec!["src/ringbuf/tests".into()];
        // 范围重叠 → 冲突，返回在跑任务 id 与重叠路径对。
        let (cid, (mine, theirs)) = path_running_conflict(&store, &b.id).expect("重叠应冲突");
        assert_eq!(cid, a.id);
        assert_eq!(mine, "src/ringbuf/tests");
        assert_eq!(theirs, "src/ringbuf");
        // 反向（b 在跑，dispatch a）同样冲突。
        store
            .get_mut(&a.id)
            .unwrap()
            .set_state("todo", "user", None, now_ms());
        store
            .get_mut(&b.id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        assert_eq!(
            path_running_conflict(&store, &a.id).map(|(cid, _)| cid),
            Some(b.id.clone())
        );
        // 不重叠 → 放行。
        store.get_mut(&a.id).unwrap().paths = vec!["src/other".into()];
        assert!(path_running_conflict(&store, &a.id).is_none());
        // 在跑任务完成（非 in_progress）→ 不再拦截。
        store.get_mut(&a.id).unwrap().paths = vec!["src/ringbuf".into()];
        store
            .get_mut(&b.id)
            .unwrap()
            .set_state("done", "user", None, now_ms());
        assert!(path_running_conflict(&store, &a.id).is_none());
        // 本任务未声明 paths → 永不冲突。
        store
            .get_mut(&b.id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        let c = make_task(&mut store, "未声明范围");
        assert!(path_running_conflict(&store, &c.id).is_none());
    }

    /// dispatch 层级：跨族 paths 重叠 → 409（在创建 session 之前被拦下）。
    #[tokio::test]
    async fn dispatch_rejects_cross_family_path_overlap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = latte_agent_core::AgentConfig::default();
        let resolver = latte_agent_core::ModelResolver::from_config(&cfg).expect("resolver");
        let b = UiBackend::new(crate::UiBackendConfig {
            agent_config: cfg,
            model_resolver: resolver,
            role: None,
            tier: None,
            model_id: None,
            cwd: Some(dir.path().to_path_buf()),
            agents_config: ".latte/agents.d".into(),
        })
        .expect("backend");

        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [
                { "title": "改 ringbuf", "paths": ["src/ringbuf"] },
                { "title": "改 ringbuf 测试", "paths": ["src/ringbuf/tests"] }
            ]
        }))
        .expect("parse req");
        let resp = import_tasks(&b, req).await.expect("import");
        let [a, c] = &resp.created[..] else {
            panic!("应创建 2 个任务");
        };
        {
            let mut store = b.tasks.write();
            let now = now_ms();
            store
                .get_mut(a)
                .unwrap()
                .set_state("in_progress", "user", None, now);
            store
                .get_mut(c)
                .unwrap()
                .set_state("todo", "user", None, now);
        }
        let err = dispatch_task(&b, c, "user", "redo")
            .await
            .expect_err("重叠应 409");
        assert_eq!(err.status, 409);
        assert!(
            err.message.contains(a),
            "消息应列出冲突任务 id：{}",
            err.message
        );
        assert!(
            err.message.contains("src/ringbuf"),
            "消息应列出重叠路径：{}",
            err.message
        );
        // 被拒后任务状态不变。
        assert_eq!(b.tasks.read().get(c).unwrap().state, "todo");
    }

    // ─── 批量派发（dispatch_ready） ──────────────────────────────

    /// 造一个带 tempdir 的 UiBackend。dispatch 成功路径会真建 session：
    /// 未绑 workflow 的任务发消息给 manager——默认配置无可用模型，turn
    /// 在后台失败但不回写任务状态，任务稳定停在 in_progress。
    fn test_backend(dir: &tempfile::TempDir) -> UiBackend {
        let cfg = latte_agent_core::AgentConfig::default();
        let resolver = latte_agent_core::ModelResolver::from_config(&cfg).expect("resolver");
        UiBackend::new(crate::UiBackendConfig {
            agent_config: cfg,
            model_resolver: resolver,
            role: None,
            tier: None,
            model_id: None,
            cwd: Some(dir.path().to_path_buf()),
            agents_config: ".latte/agents.d".into(),
        })
        .expect("backend")
    }

    /// 导入一批任务并全部置 todo（无 plan_id，不触发自动调度），返回 id。
    async fn import_as_todo(b: &UiBackend, req: serde_json::Value) -> Vec<String> {
        let req: ImportTasksRequest = serde_json::from_value(req).expect("parse req");
        let resp = import_tasks(b, req).await.expect("import");
        let now = now_ms();
        let mut store = b.tasks.write();
        for id in &resp.created {
            store
                .get_mut(id)
                .unwrap()
                .set_state("todo", "user", None, now);
        }
        resp.created
    }

    /// 批量派发：3 个 todo（不同 paths）全部派出、状态 in_progress，
    /// 且按 priority 升序（1 最高）的顺序派发。
    #[tokio::test]
    async fn dispatch_ready_dispatches_all_todo_in_priority_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [
                { "title": "低优先", "priority": 3, "paths": ["src/a"] },
                { "title": "高优先", "priority": 1, "paths": ["src/b"] },
                { "title": "中优先", "priority": 2, "paths": ["src/c"] }
            ]}),
        )
        .await;

        let resp = dispatch_ready(&b, "user", Some(3)).await;
        assert!(resp.skipped.is_empty(), "不应有跳过：{:?}", resp.skipped);
        assert_eq!(
            resp.dispatched
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec![ids[1].as_str(), ids[2].as_str(), ids[0].as_str()],
            "派发顺序应按 priority 升序（1 → 2 → 3）"
        );
        // 每个任务各拿到一个互不相同的 session。
        let mut sids: Vec<&str> = resp.dispatched.iter().map(|(_, s)| s.as_str()).collect();
        sids.sort();
        sids.dedup();
        assert_eq!(sids.len(), 3, "session id 不得重复");
        let store = b.tasks.read();
        for id in &ids {
            assert_eq!(store.get(id).unwrap().state, "in_progress");
        }
    }

    /// 并发上限：max=2 时 3 个任务派出 2 个，第 3 个 skipped 留 todo。
    #[tokio::test]
    async fn dispatch_ready_respects_concurrency_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [
                { "title": "甲", "paths": ["src/a"] },
                { "title": "乙", "paths": ["src/b"] },
                { "title": "丙", "paths": ["src/c"] }
            ]}),
        )
        .await;

        let resp = dispatch_ready(&b, "user", Some(2)).await;
        assert_eq!(resp.dispatched.len(), 2);
        assert_eq!(resp.skipped.len(), 1);
        assert_eq!(resp.skipped[0].0, ids[2]);
        assert!(
            resp.skipped[0].1.contains("并发上限"),
            "{}",
            resp.skipped[0].1
        );
        let store = b.tasks.read();
        assert_eq!(
            store.get(&ids[2]).unwrap().state,
            "todo",
            "被限流的任务留 todo 等位"
        );
        assert_eq!(store.get(&ids[0]).unwrap().state, "in_progress");
        assert_eq!(store.get(&ids[1]).unwrap().state, "in_progress");
    }

    /// paths 冲突：A 在跑，B 与 A 范围重叠 → B skipped 留 todo；
    /// C 不冲突 → 派出。
    #[tokio::test]
    async fn dispatch_ready_skips_path_conflicts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [
                { "title": "改 ringbuf", "paths": ["src/ringbuf"] },
                { "title": "改 ringbuf 测试", "paths": ["src/ringbuf/tests"] },
                { "title": "改无关模块", "paths": ["src/other"] }
            ]}),
        )
        .await;
        // A 已在跑（不占用 dispatch_ready 的派发名额之外的上限：上限给 3）。
        b.tasks
            .write()
            .get_mut(&ids[0])
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());

        let resp = dispatch_ready(&b, "user", Some(3)).await;
        assert_eq!(
            resp.dispatched
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec![ids[2].as_str()],
            "只有不冲突的 C 应被派出"
        );
        assert_eq!(resp.skipped.len(), 1);
        assert_eq!(resp.skipped[0].0, ids[1]);
        assert!(
            resp.skipped[0].1.contains(&ids[0]),
            "原因应指出冲突对象：{}",
            resp.skipped[0].1
        );
        assert_eq!(
            b.tasks.read().get(&ids[1]).unwrap().state,
            "todo",
            "冲突任务留 todo 等 A 完成"
        );
    }

    // ─── 依赖（depends_on） ─────────────────────────────────────

    /// 依赖满足判据：依赖进终态（done/cancelled）才放行。
    #[test]
    fn unsatisfied_deps_tracks_dependency_states() {
        let (_dir, mut store) = tmp_store();
        let up = make_task(&mut store, "先写测试");
        let down = make_task(&mut store, "再实现");
        store
            .set_depends_on(&down.id, vec![up.id.clone()])
            .expect("set deps");
        // 上游 backlog → 未满足
        assert_eq!(
            store.unsatisfied_deps(&down.id),
            vec![(up.id.clone(), "backlog".to_string())]
        );
        // 上游 human_review（活干完但没批准）→ 仍未满足：下游要的是已
        // 合回 base 的改动，判据统一用终态。
        store
            .get_mut(&up.id)
            .unwrap()
            .set_state("human_review", "user", None, now_ms());
        assert_eq!(store.unsatisfied_deps(&down.id).len(), 1);
        // done → 满足
        store
            .get_mut(&up.id)
            .unwrap()
            .set_state("done", "user", None, now_ms());
        assert!(store.unsatisfied_deps(&down.id).is_empty());
        // cancelled 也算满足：取消的上游不会再产出，否则下游永久锁死。
        store
            .get_mut(&up.id)
            .unwrap()
            .set_state("cancelled", "user", None, now_ms());
        assert!(store.unsatisfied_deps(&down.id).is_empty());
    }

    /// 依赖被删除 → 视作满足（不把下游永久锁死）。
    #[test]
    fn unsatisfied_deps_ignores_deleted_dependency() {
        let (_dir, mut store) = tmp_store();
        let up = make_task(&mut store, "上游");
        let down = make_task(&mut store, "下游");
        store
            .set_depends_on(&down.id, vec![up.id.clone()])
            .expect("set deps");
        store.delete(&up.id).expect("delete");
        assert!(store.unsatisfied_deps(&down.id).is_empty());
    }

    /// 非法依赖声明一律报错，不静默丢弃。
    #[test]
    fn set_depends_on_rejects_illegal_declarations() {
        let (_dir, mut store) = tmp_store();
        let a = make_task(&mut store, "A");
        let b = make_task(&mut store, "B");
        let child = make_child(&mut store, &a, "A 的子任务");
        // 自依赖
        assert!(store
            .set_depends_on(&a.id, vec![a.id.clone()])
            .unwrap_err()
            .contains("不能依赖自身"));
        // 未知 id（写错 id 必须报错，不能静默变成"无依赖"）
        assert!(store
            .set_depends_on(&a.id, vec!["LAT-999".into()])
            .unwrap_err()
            .contains("不存在"));
        // 父子/祖孙：聚合关系不是依赖关系（反向依赖 = 死锁）
        assert!(store
            .set_depends_on(&child.id, vec![a.id.clone()])
            .unwrap_err()
            .contains("父子"));
        assert!(store
            .set_depends_on(&a.id, vec![child.id.clone()])
            .unwrap_err()
            .contains("父子"));
        // 成环（直接 + 间接）
        store
            .set_depends_on(&b.id, vec![a.id.clone()])
            .expect("b 依赖 a");
        assert!(store
            .set_depends_on(&a.id, vec![b.id.clone()])
            .unwrap_err()
            .contains("环"));
        let c = make_task(&mut store, "C");
        store
            .set_depends_on(&c.id, vec![b.id.clone()])
            .expect("c 依赖 b");
        assert!(
            store
                .set_depends_on(&a.id, vec![c.id.clone()])
                .unwrap_err()
                .contains("环"),
            "a→c→b→a 的间接环也要拦住"
        );
        // 合法声明去重并落盘（用一个新任务，避免与上面建立的 b→a 撞环）
        let d = make_task(&mut store, "D");
        store
            .set_depends_on(&d.id, vec![" ".into(), b.id.clone(), b.id.clone()])
            .expect("合法");
        assert_eq!(store.get(&d.id).unwrap().depends_on, vec![b.id.clone()]);
        // 整体替换语义：空数组清空。
        store.set_depends_on(&d.id, vec![]).expect("清空");
        assert!(store.get(&d.id).unwrap().depends_on.is_empty());
    }

    /// 导入：依赖可写同批任务的**标题**，且支持前向引用（依赖后面才
    /// 出现的任务）。两趟解析的回归防线。
    #[tokio::test]
    async fn import_resolves_dep_refs_by_title_including_forward_refs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [
                // 前向引用：第 1 个任务依赖第 2 个（此时后者还没建）
                { "title": "实现 ringbuf", "paths": ["src/ringbuf.c"], "depends_on": ["写 ringbuf 测试"] },
                { "title": "写 ringbuf 测试", "paths": ["tests/ringbuf"] }
            ]}),
        )
        .await;
        let store = b.tasks.read();
        assert_eq!(
            store.get(&ids[0]).unwrap().depends_on,
            vec![ids[1].clone()],
            "标题引用应解析成任务 id"
        );
        // 视图里带 blocked_by，前端据此置灰派发按钮。
        let view = store.view(store.get(&ids[0]).unwrap());
        assert_eq!(view.blocked_by, vec![ids[1].clone()]);
        assert!(store
            .view(store.get(&ids[1]).unwrap())
            .blocked_by
            .is_empty());
    }

    /// 解析不到的依赖引用 → 整单报错（绝不静默丢弃）。
    #[tokio::test]
    async fn import_rejects_unresolvable_dep_ref() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [{ "title": "甲", "depends_on": ["不存在的任务"] }]
        }))
        .expect("parse req");
        let err = import_tasks(&b, req).await.expect_err("应整单拒绝");
        assert!(err.message.contains("depends_on"), "{}", err.message);
        assert!(err.message.contains("不存在的任务"), "{}", err.message);
        assert!(
            b.tasks.read().list().is_empty(),
            "依赖 preflight 失败必须保持零副作用"
        );
    }

    /// 模型把依赖写成 `dependencies`（workflow 产出的既有字段名）时
    /// 同样收编——此前这个键被静默丢弃。
    #[test]
    fn import_task_accepts_dependencies_alias() {
        let it: ImportTask = serde_json::from_value(serde_json::json!({
            "title": "甲",
            "dependencies": ["LAT-100"]
        }))
        .expect("parse");
        assert_eq!(it.depends_on, vec!["LAT-100".to_string()]);
    }

    /// dispatch 层：依赖未满足 → 409 且原因点名依赖；依赖 done 后放行。
    #[tokio::test]
    async fn dispatch_blocks_until_dependency_done() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [
                { "title": "写测试", "paths": ["tests/x"] },
                { "title": "实现", "paths": ["src/x.c"], "depends_on": ["写测试"] }
            ]}),
        )
        .await;
        let err = dispatch_task(&b, &ids[1], "user", "redo")
            .await
            .expect_err("依赖未完成应 409");
        assert_eq!(err.status, 409);
        assert!(err.message.contains(&ids[0]), "{}", err.message);
        assert!(err.message.contains("依赖未完成"), "{}", err.message);
        assert_eq!(b.tasks.read().get(&ids[1]).unwrap().state, "todo");
        // 依赖 done → 放行
        b.tasks
            .write()
            .get_mut(&ids[0])
            .unwrap()
            .set_state("done", "user", None, now_ms());
        dispatch_task(&b, &ids[1], "user", "redo")
            .await
            .expect("依赖满足应放行");
        assert_eq!(b.tasks.read().get(&ids[1]).unwrap().state, "in_progress");
    }

    /// 一键批量派发：同族兄弟范围不重叠 → **全部并行派出**（v1 只会
    /// 派出 1 个，其余 409 留 todo）；被依赖挡住的仍留 todo。
    #[tokio::test]
    async fn dispatch_ready_runs_disjoint_siblings_in_parallel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [{
                "title": "父任务",
                "subtasks": [
                    { "title": "子甲", "paths": ["src/a"] },
                    { "title": "子乙", "paths": ["src/b"] },
                    { "title": "子丙", "paths": ["src/c"], "depends_on": ["子甲"] }
                ]
            }]}),
        )
        .await;
        // ids[0]=父，1..3=子甲/子乙/子丙。父任务是容器 → dispatch_ready
        // 派发它时走容器分流，逐个派子任务（返回体只记父任务一条）。
        let resp = dispatch_ready(&b, "user", Some(5)).await;
        assert_eq!(
            resp.dispatched
                .iter()
                .map(|(i, _)| i.as_str())
                .collect::<Vec<_>>(),
            vec![ids[0].as_str()],
            "容器父任务派发一次即代表整批子任务"
        );
        let store = b.tasks.read();
        assert_eq!(
            store.get(&ids[1]).unwrap().state,
            "in_progress",
            "子甲应在跑"
        );
        assert_eq!(
            store.get(&ids[2]).unwrap().state,
            "in_progress",
            "子乙与子甲范围不重叠，应同时在跑（v1 会被同族互斥挡成 todo）"
        );
        assert_eq!(
            store.get(&ids[3]).unwrap().state,
            "todo",
            "依赖子甲的子丙必须等着"
        );
        // 跳过原因落在子任务 history 上（看板可见），并点名依赖。
        let note = store
            .get(&ids[3])
            .unwrap()
            .history
            .iter()
            .rev()
            .find_map(|h| h.note.clone())
            .expect("子丙应有未派发原因");
        assert!(note.contains(&ids[1]), "原因应点名依赖：{note}");
    }

    /// 闸挡下来的任务会被标记 `dispatch_pending`，依赖满足后
    /// `scan_and_dispatch` 自动续跑——这是「同族并行 + 依赖排序」闭环的
    /// 最后一环：用户点一次「派发全部」，上游 done 后下游 5s 内自动开跑，
    /// 不需要回看板再点第二次。
    #[tokio::test]
    async fn pending_task_auto_dispatches_once_dependency_is_done() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = std::sync::Arc::new(test_backend(&dir));
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [
                { "title": "写测试", "paths": ["tests/x"] },
                { "title": "实现", "paths": ["src/x.c"], "depends_on": ["写测试"] }
            ]}),
        )
        .await;

        // 用户点「派发全部」：上游派出，下游被依赖挡下但登记 pending。
        let resp = dispatch_ready(&b, "user", Some(5)).await;
        assert_eq!(resp.dispatched.len(), 1);
        {
            let store = b.tasks.read();
            let down = store.get(&ids[1]).unwrap();
            assert_eq!(down.state, "todo");
            assert!(down.dispatch_pending, "被依赖挡下的任务应登记待派发");
            let note = down
                .history
                .iter()
                .rev()
                .find_map(|h| h.note.clone())
                .unwrap();
            assert!(note.contains("等待派发"), "{note}");
        }

        // 依赖还没 done → 续跑扫描不动它。
        scan_and_dispatch(&b).await;
        assert_eq!(b.tasks.read().get(&ids[1]).unwrap().state, "todo");

        // 上游 done → 下一次扫描自动派出下游，pending 标记清掉。
        b.tasks
            .write()
            .get_mut(&ids[0])
            .unwrap()
            .set_state("done", "user", None, now_ms());
        scan_and_dispatch(&b).await;
        let store = b.tasks.read();
        let down = store.get(&ids[1]).unwrap();
        assert_eq!(down.state, "in_progress", "依赖满足后应自动开跑");
        assert!(!down.dispatch_pending, "派出后必须清掉待派发标记");
    }

    /// 用户把待派发任务收回 backlog → 撤销 pending，scheduler 不再自动
    /// 把它派出去（否则用户刚收回就又被派走）。
    #[tokio::test]
    async fn moving_pending_task_out_of_todo_cancels_auto_dispatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = std::sync::Arc::new(test_backend(&dir));
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [
                { "title": "上游", "paths": ["a"] },
                { "title": "下游", "paths": ["b"], "depends_on": ["上游"] }
            ]}),
        )
        .await;
        let _ = dispatch_task(&b, &ids[1], "user", "redo").await;
        assert!(b.tasks.read().get(&ids[1]).unwrap().dispatch_pending);

        update_task(
            &b,
            &ids[1],
            serde_json::from_value(serde_json::json!({ "state": "backlog" })).unwrap(),
        )
        .expect("patch state");
        assert!(!b.tasks.read().get(&ids[1]).unwrap().dispatch_pending);

        b.tasks
            .write()
            .get_mut(&ids[0])
            .unwrap()
            .set_state("done", "user", None, now_ms());
        scan_and_dispatch(&b).await;
        assert_eq!(
            b.tasks.read().get(&ids[1]).unwrap().state,
            "backlog",
            "收回 backlog 的任务不该被自动派发"
        );
    }

    // ─── 隔离工作树（Phase 2） ──────────────────────────────────────

    /// 整个测试二进制**共享**的 `LATTE_HOME`（任务工作树落这儿，不污染
    /// `~/.latte`）。
    ///
    /// 为什么不每个测试一个：`LATTE_HOME` 是进程级环境变量，而测试在同一
    /// 进程里并行跑——各设各的会互相覆盖，断言"工作树在我的 home 下"就会
    /// 间歇性失败。共享一份 + 每个测试自己的仓库 tempdir（project slug 不同）
    /// 已经足够隔离。目录刻意 leak（不随某个测试结束被删）。
    fn test_latte_home() -> &'static Path {
        static HOME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        HOME.get_or_init(|| {
            let p = tempfile::tempdir().expect("home").keep();
            std::env::set_var("LATTE_HOME", &p);
            p
        })
    }

    /// 在 tempdir 里建一个真 git 仓库当项目根（工作树落 [`test_latte_home`]）。
    fn git_backend(dir: &tempfile::TempDir) -> UiBackend {
        let _ = test_latte_home();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@local"]);
        run(&["config", "user.name", "T"]);
        std::fs::write(dir.path().join("seed.txt"), "seed\n").unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-qm", "init"]);
        test_backend(dir)
    }

    /// 生效的隔离设置：任务显式声明 > 类型默认 > 无类型即不隔离。
    #[test]
    fn isolation_resolution_prefers_task_then_type() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let plain = make_task(&mut store, "无类型");
        assert!(!task_is_isolated(cwd, &plain), "没有类型的任务不开树");

        let mut feat = plain.clone();
        feat.task_type = Some("feature".into());
        assert!(task_is_isolated(cwd, &feat), "feature 默认隔离");

        let mut research = plain.clone();
        research.task_type = Some("research".into());
        assert!(!task_is_isolated(cwd, &research), "只读类型默认不隔离");

        // 任务显式声明覆盖类型默认（两个方向都要能覆盖）。
        feat.isolated = Some(false);
        assert!(!task_is_isolated(cwd, &feat));
        research.isolated = Some(true);
        assert!(task_is_isolated(cwd, &research));
    }

    /// 派发隔离任务：建出工作树、会话的 agent cwd 指向它、主仓工作区不受影响。
    #[tokio::test]
    async fn dispatching_isolated_task_runs_in_its_own_worktree() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = git_backend(&dir);
        // 显式 isolated（不设 task_type，避免走 workflow 路径需要流程文件）。
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [{ "title": "改 ringbuf" }]}),
        )
        .await;
        b.tasks.write().get_mut(&ids[0]).unwrap().isolated = Some(true);

        dispatch_task(&b, &ids[0], "user", "redo")
            .await
            .expect("派发");

        let (root, branch) = {
            let store = b.tasks.read();
            let t = store.get(&ids[0]).unwrap();
            assert_eq!(t.state, "in_progress");
            let wt = t.worktree.clone().expect("隔离任务必须记下工作树");
            (wt.root, wt.branch)
        };
        assert_eq!(branch, format!("latte/task/{}", ids[0]));
        assert!(root.is_dir(), "工作树目录应存在：{}", root.display());
        assert!(root.join("seed.txt").exists(), "工作树应是仓库的完整检出");
        assert!(!root.starts_with(dir.path()), "工作树必须在仓库外");
        assert!(
            root.starts_with(test_latte_home()),
            "工作树应落在 LATTE_HOME 下"
        );
        // `.latte` 软链回主仓：项目配置与运行时状态共用一份。
        assert!(root
            .join(".latte")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());

        // 会话的 agent cwd = 工作树；会话日志仍落在主仓。
        let sid = b
            .tasks
            .read()
            .get(&ids[0])
            .unwrap()
            .runs
            .last()
            .unwrap()
            .session_id
            .clone();
        let handle = b.sessions.read().get(&sid).cloned().expect("session");
        assert_eq!(handle.agent_cwd_for_test(), root, "agent 必须跑在工作树里");
    }

    #[tokio::test]
    async fn dispatch_requires_recoverable_session_before_recording_run() {
        let dir = tempfile::tempdir().unwrap();
        let b = git_backend(&dir);
        let ids = import_as_todo(&b, serde_json::json!({"tasks":[{"title":"retry"}]})).await;
        let sessions = b.cwd.join(".latte/ui-sessions");
        if sessions.is_dir() { std::fs::remove_dir(&sessions).unwrap(); }
        std::fs::write(&sessions, "blocked").unwrap();
        let before = b.sessions.read().len();
        let err = dispatch_task(&b, &ids[0], "user", "redo").await.err().expect("dispatch must stop");
        assert_eq!(err.status, 500);
        assert!(err.message.contains("会话"));
        assert_eq!(b.sessions.read().len(), before);
        let task = b.tasks.read().get(&ids[0]).unwrap().clone();
        assert_eq!(task.state, "todo");
        assert!(task.runs.is_empty());
        std::fs::remove_file(sessions).unwrap();
        dispatch_task(&b, &ids[0], "user", "redo").await.unwrap();
        assert_eq!(b.tasks.read().get(&ids[0]).unwrap().runs.len(), 1);
    }

    /// 「立即执行」后、首个可归档事件落盘前服务器重启：派发出的
    /// session 必须能从 ui-sessions/ 恢复回来。此前 session 要等首个
    /// ChatEvent 才从 tmp/ promote，重启时 tmp 壳被 clean_tmp 清掉，
    /// runs[] 里的 session_id 变成 404——「查看对话」点开报错、要
    /// 重新点立即执行。`materialize_session` 在派发时就把 meta+label
    /// 写进 ui-sessions/，堵住这个窗口。
    #[tokio::test]
    async fn dispatched_session_survives_restart_before_first_event() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = git_backend(&dir);
        // 非隔离 + 无 task_type → 走 manager chat_send 路径，派发消息
        // 立即进事件流；但即便 workflow 路径这里也成立：materialize 在
        // session_event_sender 之前就落了盘。
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [{ "title": "重启后还要能看会话" }]}),
        )
        .await;
        dispatch_task(&b, &ids[0], "user", "redo")
            .await
            .expect("派发");
        let sid = b
            .tasks
            .read()
            .get(&ids[0])
            .unwrap()
            .runs
            .last()
            .unwrap()
            .session_id
            .clone();

        // 派发路径上 session 文件已落盘到 ui-sessions/（不依赖事件归档）。
        let persisted = dir
            .path()
            .join(".latte/ui-sessions")
            .join(format!("{sid}.jsonl"));
        assert!(
            persisted.is_file(),
            "派发必须把 session meta 落盘，{} 不存在",
            persisted.display()
        );
        // meta 行里带着 [task-id] label（恢复后列表不显示成空白）。
        let raw = std::fs::read_to_string(&persisted).unwrap();
        let meta = raw.lines().next().expect("meta line");
        assert!(meta.contains(&ids[0]), "meta label 应含任务 id：{meta}");

        // 模拟重启：丢弃旧 backend，UiBackend::new 重新扫盘恢复。
        drop(b);
        let b2 = test_backend(&dir);
        let restored = b2
            .sessions
            .read()
            .get(&sid)
            .cloned()
            .expect("重启后 runs[] 指向的 session 必须恢复得回来");
        assert!(restored.restored, "应从落盘恢复（restored 标记）");
        // 与生产启动一致：server 起来后对账中断的 run（保持 in_progress + 标记）。
        reconcile_interrupted_runs(&b2);
        let expected_label = format!("[{}] {}", ids[0], "重启后还要能看会话");
        assert_eq!(
            restored.label.lock().as_deref(),
            Some(expected_label.as_str()),
            "label 应随 meta 恢复",
        );
        // 任务本体也恢复且保持对账语义（run 中断 → 保持 in_progress，用户点重试/中止）。
        let t = b2.tasks.read().get(&ids[0]).unwrap().clone();
        assert_eq!(t.state, "in_progress", "中断的任务保持 in_progress");
        assert_eq!(t.runs.last().unwrap().session_id, sid, "runs 关联仍在");
        assert!(
            t.runs.last().unwrap().ended_at.is_none(),
            "run 未收尾，留给续跑"
        );
    }
    /// 同一任务并发派发两次（双击/两 tab 同时点）：写锁内复查 state
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_dispatch_on_same_task_only_one_succeeds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = std::sync::Arc::new(git_backend(&dir));
        let ids = import_as_todo(&b, serde_json::json!({"tasks": [{ "title": "竞态派发" }]})).await;
        let id = ids[0].clone();

        // 两个 dispatch 并发触发。join 收集结果。
        let b1 = b.clone();
        let id1 = id.clone();
        let h1 = tokio::spawn(async move { dispatch_task(&b1, &id1, "user", "redo").await });
        let b2 = b.clone();
        let id2 = id.clone();
        let h2 = tokio::spawn(async move { dispatch_task(&b2, &id2, "user", "redo").await });
        let r1 = h1.await.unwrap();
        let r2 = h2.await.unwrap();

        let oks = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
        let conflicts = [&r1, &r2]
            .iter()
            .filter(|r| matches!(r, Err(e) if e.status == 409))
            .count();
        assert_eq!(oks, 1, "只有第一个该派成功：{:?} / {:?}", r1, r2);
        assert_eq!(conflicts, 1, "另一个必须收到 409：{:?} / {:?}", r1, r2);

        // 任务状态 in_progress，runs 只有一条（无双 session）。
        let t = b.tasks.read().get(&id).unwrap().clone();
        assert_eq!(t.state, "in_progress");
        assert_eq!(t.runs.len(), 1, "并发双派只 push 一条 run");
    }

    /// 隔离任务**免文件冲突闸**：两个 paths 完全重叠的隔离任务可以同时跑
    /// （各写各的树，物理上不可能互相覆盖）。这是 Phase 2 的核心收益。
    #[tokio::test]
    async fn isolated_tasks_ignore_path_conflicts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = git_backend(&dir);
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [
                { "title": "甲", "paths": ["src/same.c"] },
                { "title": "乙", "paths": ["src/same.c"] }
            ]}),
        )
        .await;
        {
            let mut store = b.tasks.write();
            for id in &ids {
                store.get_mut(id).unwrap().isolated = Some(true);
            }
        }
        dispatch_task(&b, &ids[0], "user", "redo")
            .await
            .expect("甲");
        // 非隔离时这里必然 409（paths 重叠）。
        dispatch_task(&b, &ids[1], "user", "redo")
            .await
            .expect("乙也应放行");
        let store = b.tasks.read();
        assert_eq!(store.get(&ids[0]).unwrap().state, "in_progress");
        assert_eq!(store.get(&ids[1]).unwrap().state, "in_progress");
        assert_ne!(
            store.get(&ids[0]).unwrap().worktree.as_ref().unwrap().root,
            store.get(&ids[1]).unwrap().worktree.as_ref().unwrap().root,
            "两个任务必须拿到不同的工作树"
        );
    }

    /// 状态迁移触发的收尾动作：`done` 才合并，`merging` 只跑验证钩子，
    /// `cancelled` 回收但留分支。
    ///
    /// 钉住的是一个设计取舍：合并**不能**挂在 `merging`——那样机械合并会排在
    /// LLM 验证流之后，模型不可用或流程等人拍板时合并被无限期拖住，而用户点
    /// 批准的意思就是"合进去"。
    #[test]
    fn merge_is_triggered_by_done_not_by_merging() {
        let src = std::fs::read_to_string("src/tasks.rs").expect("读自身源码");
        // 判据直接读代码里的动作表（这段逻辑在 update_task 的写锁作用域内，
        // 单测拿不到 spawn 的可观测点，只能钉住映射本身）。
        let table = src
            .split("if t.worktree.is_some() {")
            .nth(1)
            .expect("找到工作树动作表")
            .split("_ => {}")
            .next()
            .expect("动作表主体");
        assert!(
            table.contains(r#""done" => wt_action = Some(WorktreeAction::Merge)"#),
            "合并必须由 done 触发：{table}"
        );
        assert!(
            !table.contains(r#""merging" => wt_action = Some(WorktreeAction::Merge)"#),
            "合并绝不能挂在 merging（会被 LLM 验证流拖住）：{table}"
        );
        assert!(
            table.contains(r#""cancelled" => {"#) && table.contains("keep_branch: true"),
            "取消要回收但保留分支：{table}"
        );
    }

    /// 合并回 base：工作树里的改动进主仓，随后工作树被回收。
    #[tokio::test]
    async fn merge_then_cleanup_lands_changes_and_reclaims_the_tree() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = git_backend(&dir);
        let ids = import_as_todo(&b, serde_json::json!({"tasks": [{ "title": "加个文件" }]})).await;
        b.tasks.write().get_mut(&ids[0]).unwrap().isolated = Some(true);
        dispatch_task(&b, &ids[0], "user", "redo")
            .await
            .expect("派发");
        let root = b
            .tasks
            .read()
            .get(&ids[0])
            .unwrap()
            .worktree
            .clone()
            .unwrap()
            .root;

        // 模拟 agent 在工作树里干活。
        std::fs::write(root.join("added.txt"), "work\n").unwrap();
        assert!(
            !dir.path().join("added.txt").exists(),
            "合并前主仓不该看到改动"
        );

        let sha = merge_task_worktree(&b, &ids[0])
            .await
            .expect("合并")
            .expect("有工作树");
        assert!(!sha.is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("added.txt")).unwrap(),
            "work\n",
            "合并后改动应落到主仓工作区"
        );

        cleanup_task_worktree(&b, &ids[0], false).await;
        assert!(!root.exists(), "回收后工作树目录应消失");
        assert!(
            b.tasks.read().get(&ids[0]).unwrap().worktree.is_none(),
            "回收后必须清空 Task.worktree，否则下次派发会复用一棵已删的树"
        );
        // 主仓的看板数据没被软链牵连删除。
        assert!(
            dir.path().join(".latte/tasks").is_dir(),
            "主仓 .latte 必须完好"
        );
    }

    /// 合并冲突：报错、任务停在原状态、工作树与分支都保留给人工处置。
    #[tokio::test]
    async fn merge_conflict_keeps_the_tree_for_manual_handling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = git_backend(&dir);
        let ids = import_as_todo(&b, serde_json::json!({"tasks": [{ "title": "改 seed" }]})).await;
        b.tasks.write().get_mut(&ids[0]).unwrap().isolated = Some(true);
        dispatch_task(&b, &ids[0], "user", "redo")
            .await
            .expect("派发");
        let root = b
            .tasks
            .read()
            .get(&ids[0])
            .unwrap()
            .worktree
            .clone()
            .unwrap()
            .root;

        std::fs::write(root.join("seed.txt"), "task side\n").unwrap();
        std::fs::write(dir.path().join("seed.txt"), "main side\n").unwrap();
        let out = std::process::Command::new("git")
            .args(["commit", "-aqm", "main edit"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(out.status.success());

        let err = merge_task_worktree(&b, &ids[0]).await.expect_err("应冲突");
        assert!(err.contains("seed.txt"), "错误要点名冲突文件：{err}");
        assert!(root.exists(), "冲突时必须保留工作树");
        assert!(
            b.tasks.read().get(&ids[0]).unwrap().worktree.is_some(),
            "冲突时不清空 worktree 记录（用户还要按它找现场）"
        );
    }

    /// 非 git 目录：隔离降级为普通派发，并在 history 说明原因（而不是报错）。
    #[tokio::test]
    async fn isolation_degrades_gracefully_outside_git() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _ = test_latte_home();
        let b = test_backend(&dir); // 没有 git init
        let ids = import_as_todo(&b, serde_json::json!({"tasks": [{ "title": "杂事" }]})).await;
        b.tasks.write().get_mut(&ids[0]).unwrap().isolated = Some(true);

        dispatch_task(&b, &ids[0], "user", "redo")
            .await
            .expect("非 git 也要能派发");
        let store = b.tasks.read();
        let t = store.get(&ids[0]).unwrap();
        assert_eq!(t.state, "in_progress");
        assert!(t.worktree.is_none(), "非 git 仓库不该有工作树");
        let note = t.history.iter().rev().find_map(|h| h.note.clone()).unwrap();
        assert!(
            note.contains("未启用隔离工作树"),
            "降级原因要写进 history：{note}"
        );
    }

    /// 孤儿工作树回收：看板里没有对应任务的树被删，**有未合并提交的保留**。
    #[tokio::test]
    async fn orphan_worktrees_are_reclaimed_unless_they_hold_unmerged_work() {
        use latte_agent_core::task_worktree::TaskWorktree;
        let dir = tempfile::tempdir().expect("tempdir");
        let b = git_backend(&dir);
        let repo_root = TaskWorktree::resolve_repo_root(&b.cwd).expect("repo");

        // 三棵树：① 干净的孤儿；② 有未合并提交的孤儿；③ 活任务持有的。
        let clean = TaskWorktree::open_or_create(&repo_root, "ORPHAN-1", None).unwrap();
        let dirty = TaskWorktree::open_or_create(&repo_root, "ORPHAN-2", None).unwrap();
        std::fs::write(dirty.root().join("wip.txt"), "unmerged\n").unwrap();
        let ids = import_as_todo(&b, serde_json::json!({"tasks": [{ "title": "活任务" }]})).await;
        b.tasks.write().get_mut(&ids[0]).unwrap().isolated = Some(true);
        dispatch_task(&b, &ids[0], "user", "redo")
            .await
            .expect("派发");
        let live_root = b
            .tasks
            .read()
            .get(&ids[0])
            .unwrap()
            .worktree
            .clone()
            .unwrap()
            .root;

        reclaim_orphan_worktrees(&b).await;

        assert!(!clean.root().exists(), "干净的孤儿树应被回收");
        assert!(
            dirty.root().exists(),
            "有未合并提交的孤儿树必须保留——宁可占磁盘也不能静默销毁工作成果"
        );
        assert!(live_root.is_dir(), "活任务持有的树不能被回收");
    }

    /// 启动对账：上次进程留下的未结束 run **保持 in_progress**（不迁状态、
    /// 不标 aborted），只记 history 标记中断，工作树保留。任务与 session
    /// 绑定，由用户「重试」断点续跑或「中止」回 todo。
    #[tokio::test]
    async fn startup_marks_interrupted_runs_but_keeps_state_and_worktree() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = git_backend(&dir);
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [{ "title": "被打断的" }, { "title": "正常 todo" }]}),
        )
        .await;
        b.tasks.write().get_mut(&ids[0]).unwrap().isolated = Some(true);
        dispatch_task(&b, &ids[0], "user", "redo")
            .await
            .expect("派发");
        let root = b
            .tasks
            .read()
            .get(&ids[0])
            .unwrap()
            .worktree
            .clone()
            .unwrap()
            .root;
        std::fs::write(root.join("half-done.txt"), "wip\n").unwrap();

        // 模拟"上次进程死了"：run 还挂着未结束，状态仍是 in_progress。
        let reconciled = reconcile_interrupted_runs(&b);
        assert_eq!(
            reconciled,
            vec![ids[0].clone()],
            "只该标记有未结束 run 的任务"
        );

        let store = b.tasks.read();
        let t = store.get(&ids[0]).unwrap();
        assert_eq!(
            t.state, "in_progress",
            "中断任务保持 in_progress（绑定着可续跑的 session），由用户决定重试/中止"
        );
        // run 不被收尾：ended_at 仍 None、result 仍 None——续跑的是同一个 run。
        let run = t.runs.last().unwrap();
        assert!(run.ended_at.is_none(), "不标 aborted，run 留给续跑");
        assert!(run.result.is_none());
        assert!(
            !t.dispatch_pending,
            "不自动重派——重启就重跑会在用户不在场时烧 token"
        );
        assert!(t.worktree.is_some(), "工作树记录必须保留");
        assert!(
            root.join("half-done.txt").exists(),
            "上次干到一半的活不能丢"
        );
        let note = t.history.iter().rev().find_map(|h| h.note.clone()).unwrap();
        assert!(note.contains("中断"), "{note}");
        // 没有 run 的 todo 任务不受影响。
        assert_eq!(store.get(&ids[1]).unwrap().state, "todo");
        assert!(store
            .get(&ids[1])
            .unwrap()
            .history
            .iter()
            .all(|h| h.actor != "scheduler"));
    }

    /// 重试执行：`in_progress` + 绑定的死 session → 断点续跑（状态不变、
    /// run 不收尾）；非 in_progress / 无进行中 run → 400。
    #[tokio::test]
    async fn resume_task_retries_bound_session_without_touching_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let ids = import_as_todo(&b, serde_json::json!({"tasks": [{ "title": "断点续跑" }]})).await;
        // 派发出去建一个真实 session（非隔离 + 无 workflow → 走 chat_send
        // manager 路径），run 记上 session_id。
        dispatch_task(&b, &ids[0], "user", "redo")
            .await
            .expect("派发");

        // todo → 400（造第二个 todo 任务校验状态守卫）。
        let todo_id = import_as_todo(&b, serde_json::json!({"tasks": [{ "title": "别的" }]})).await;
        let err = resume_task(&b, &todo_id[0])
            .await
            .expect_err("todo 不可重试");
        assert_eq!(err.status, 400);

        // in_progress → 走 chat_resume_session 续跑（session 在盘上，无
        // workflow → 无 resumable_wf_id，controller_or_spawn 后正常返回）。
        resume_task(&b, &ids[0])
            .await
            .expect("in_progress 应能重试");
        let t = b.tasks.read().get(&ids[0]).unwrap().clone();
        assert_eq!(t.state, "in_progress", "重试不改任务状态");
        assert!(t.runs.last().unwrap().ended_at.is_none(), "run 不收尾");
        let note = t.history.iter().rev().find_map(|h| h.note.clone()).unwrap();
        assert!(note.contains("重试执行"), "{note}");
    }

    /// 绑定的 session 已被删 → resume_task 提示改走中止（不再 404 裸抛）。
    #[tokio::test]
    async fn resume_task_surfaces_deleted_session_as_abort_hint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [{ "title": "死 session" }]}),
        )
        .await;
        dispatch_task(&b, &ids[0], "user", "redo")
            .await
            .expect("派发");
        let sid = b
            .tasks
            .read()
            .get(&ids[0])
            .unwrap()
            .runs
            .last()
            .unwrap()
            .session_id
            .clone();
        crate::api::delete_session(&b, &sid)
            .await
            .expect("删 session");

        let err = resume_task(&b, &ids[0])
            .await
            .expect_err("session 没了不能续跑");
        assert!(
            err.message.contains("中止") || err.message.contains("重新派发"),
            "要提示改走中止：{}",
            err.message
        );
    }

    /// 对账保留的工作树**不能**被随后的孤儿回收当垃圾删掉（顺序回归）。
    #[tokio::test]
    async fn reconciled_worktree_survives_orphan_reclaim() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = git_backend(&dir);
        let ids = import_as_todo(&b, serde_json::json!({"tasks": [{ "title": "被打断的" }]})).await;
        b.tasks.write().get_mut(&ids[0]).unwrap().isolated = Some(true);
        dispatch_task(&b, &ids[0], "user", "redo")
            .await
            .expect("派发");
        let root = b
            .tasks
            .read()
            .get(&ids[0])
            .unwrap()
            .worktree
            .clone()
            .unwrap()
            .root;
        std::fs::write(root.join("wip.txt"), "wip\n").unwrap();

        reconcile_interrupted_runs(&b);
        reclaim_orphan_worktrees(&b).await;

        assert!(root.is_dir(), "任务仍持有的工作树不该被当孤儿回收");
        assert!(root.join("wip.txt").exists());
    }

    /// 改动预览：口径必须与合并一致（含未提交/未跟踪），合并后归零；
    /// 非隔离任务返回 None（前端不渲染该区块）。
    #[tokio::test]
    async fn worktree_diff_preview_matches_what_merge_would_take() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = git_backend(&dir);
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [{ "title": "隔离的" }, { "title": "普通的" }]}),
        )
        .await;
        b.tasks.write().get_mut(&ids[0]).unwrap().isolated = Some(true);
        b.tasks.write().get_mut(&ids[1]).unwrap().isolated = Some(false);
        dispatch_task(&b, &ids[0], "user", "redo")
            .await
            .expect("派发隔离");
        dispatch_task(&b, &ids[1], "user", "redo")
            .await
            .expect("派发普通");

        // 非隔离任务没有工作树 → None。
        assert!(
            task_worktree_diff(&b, &ids[1])
                .await
                .expect("查普通任务")
                .is_none(),
            "非隔离任务不该有改动预览"
        );

        let root = b
            .tasks
            .read()
            .get(&ids[0])
            .unwrap()
            .worktree
            .clone()
            .unwrap()
            .root;
        // 未提交改动 + 未跟踪新文件：两者 merge_back 都会收下，预览必须都算。
        std::fs::write(root.join("seed.txt"), "seed\nmore\n").unwrap();
        std::fs::write(root.join("brand-new.txt"), "n\n").unwrap();

        let d = task_worktree_diff(&b, &ids[0])
            .await
            .expect("查隔离任务")
            .expect("有工作树");
        assert_eq!(d.branch, format!("latte/task/{}", ids[0]));
        assert_eq!(d.file_count, 2, "未提交 + 未跟踪都要算：{:?}", d.files);
        assert!(d.files.iter().any(|f| f.path == "brand-new.txt"));
        assert_eq!(d.total_added, 1);

        // 合并之后预览归零（与 has_changes 同口径，不能出现「合并完还说有改动」）。
        merge_task_worktree(&b, &ids[0]).await.expect("合并");
        let after = task_worktree_diff(&b, &ids[0])
            .await
            .expect("再查")
            .expect("树还在");
        assert_eq!(after.file_count, 0);
        assert!(after.commits.is_empty());
    }

    /// 从**隔离任务的会话** fork 出来的会话必须继承那棵工作树。
    ///
    /// 回归的是一种"看起来正常、其实全错"的状态：分叉会话继承了对话历史
    /// （历史里说"我改了 seed.txt"），但 agent 跑在主仓——那些改动在 worktree
    /// 里，分叉会话看不到，于是基于错误的文件状态继续干活。
    #[tokio::test]
    async fn forking_an_isolated_session_inherits_its_worktree() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = git_backend(&dir);
        let ids = import_as_todo(&b, serde_json::json!({"tasks": [{ "title": "隔离的" }]})).await;
        b.tasks.write().get_mut(&ids[0]).unwrap().isolated = Some(true);
        dispatch_task(&b, &ids[0], "user", "redo")
            .await
            .expect("派发");
        let (sid, root) = {
            let store = b.tasks.read();
            let t = store.get(&ids[0]).unwrap();
            (
                t.runs.last().unwrap().session_id.clone(),
                t.worktree.clone().unwrap().root,
            )
        };

        let forked = api::fork_session(&b, &sid, vec![]).await.expect("fork");
        let handle = b
            .sessions
            .read()
            .get(&forked.session_id)
            .cloned()
            .expect("forked handle");
        assert_eq!(
            handle.agent_cwd_for_test(),
            root,
            "隔离会话的 fork 必须跑在同一棵工作树里"
        );

        // 普通会话的 fork 仍然是项目 cwd（没有工作树可继承）。
        let plain = api::create_session(&b).await.expect("plain session");
        let forked_plain = api::fork_session(&b, &plain.session_id, vec![])
            .await
            .expect("fork");
        let h2 = b
            .sessions
            .read()
            .get(&forked_plain.session_id)
            .cloned()
            .expect("handle");
        assert_eq!(h2.agent_cwd_for_test(), b.cwd);
    }

    /// dispatch_ready 优先级顺序：上限 1 时只有 priority 1 被派出，priority 3 等位。
    #[tokio::test]
    async fn dispatch_ready_priority_wins_under_tight_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let ids = import_as_todo(
            &b,
            serde_json::json!({"tasks": [
                { "title": "后建但急", "priority": 3, "paths": ["src/a"] },
                { "title": "最高优先", "priority": 1, "paths": ["src/b"] }
            ]}),
        )
        .await;

        let resp = dispatch_ready(&b, "user", Some(1)).await;
        assert_eq!(resp.dispatched.len(), 1);
        assert_eq!(resp.dispatched[0].0, ids[1], "priority 1 应先于 3 被派出");
        assert_eq!(resp.skipped.len(), 1);
        assert_eq!(resp.skipped[0].0, ids[0]);
        assert!(
            resp.skipped[0].1.contains("并发上限"),
            "{}",
            resp.skipped[0].1
        );
        let store = b.tasks.read();
        assert_eq!(store.get(&ids[1]).unwrap().state, "in_progress");
        assert_eq!(store.get(&ids[0]).unwrap().state, "todo");
    }

    /// import 带 plan_id（= 用户批准计划）：新建任务直接置 todo，
    /// 但不自动派发——执行由用户在任务看板手动操作。
    #[tokio::test]
    async fn import_with_plan_id_lands_in_todo_without_dispatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "plan_id": "plan-auto-1",
            "tasks": [
                { "title": "开工甲", "paths": ["src/a"] },
                { "title": "开工乙", "paths": ["src/b"] }
            ]
        }))
        .expect("parse req");
        let resp = import_tasks(&b, req).await.expect("import");
        assert_eq!(resp.created.len(), 2);
        let store = b.tasks.read();
        for id in &resp.created {
            let t = store.get(id).unwrap();
            assert_eq!(t.state, "todo", "导入即进 todo，等用户手动派发");
            assert!(t.runs.is_empty(), "不得自动派发（无 run）");
        }
    }

    /// 不带 plan_id 的导入同样直接进 todo（导入 = 待派发，不进 backlog）。
    #[tokio::test]
    async fn import_without_plan_id_also_lands_in_todo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [{ "title": "手动导入" }]
        }))
        .expect("parse req");
        let resp = import_tasks(&b, req).await.expect("import");
        assert_eq!(b.tasks.read().get(&resp.created[0]).unwrap().state, "todo");
    }

    /// 两 tab 同 origin 各自 import 同 plan_id（双击 / 跨 tab 同步导入）：
    /// 第二个应被 409 拒绝，落盘 marker 锁住同 plan_id 后续所有 import。
    /// 修前 import_tasks 无 plan_id 幂等保护，双 tab 各自走完流程会造
    /// 两份完全相同的任务。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn import_same_plan_id_concurrently_only_one_succeeds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = std::sync::Arc::new(test_backend(&dir));
        let make_req = || {
            serde_json::from_value::<ImportTasksRequest>(serde_json::json!({
                "plan_id": "plan-manager-dup",
                "tasks": [{ "title": "重复导入候选" }, { "title": "再来一份" }]
            }))
            .expect("parse req")
        };
        let h1 = {
            let b = b.clone();
            tokio::spawn(async move { import_tasks(&b, make_req()).await })
        };
        let h2 = {
            let b = b.clone();
            tokio::spawn(async move { import_tasks(&b, make_req()).await })
        };
        let r1 = h1.await.unwrap();
        let r2 = h2.await.unwrap();
        let oks = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
        let conflicts = [&r1, &r2]
            .iter()
            .filter(|r| matches!(r, Err(e) if e.status == 409))
            .count();
        assert_eq!(oks, 1, "并发导入只该成功一个：{:?} / {:?}", r1, r2);
        assert_eq!(conflicts, 1, "另一个必须 409：{:?} / {:?}", r1, r2);
        // 只造出 2 条任务（不是 4）。
        let store = b.tasks.read();
        let n = store.list().iter().filter(|t| t.state == "todo").count();
        assert_eq!(n, 2, "重复防护后任务数应是一次导入的 2 条，不是 4 条");
        // marker 落盘存在。
        assert!(b.tasks.read().plan_already_imported("plan-manager-dup"));
    }

    #[tokio::test]
    async fn live_workflow_plan_can_import_without_a_disk_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let b = test_backend(&dir);
        let sid = api::create_session(&b).await.unwrap().session_id;
        let tx = api::session_event_sender(&b, &sid).await.unwrap();
        let id = "live-workflow-import";
        let event = latte_agent_core::controller::ChatEvent::PlanProposed {
            requires_outline: false,
            role_id: "workflow".into(), plan_id: id.into(), tasks: vec![],
        };
        latte_agent_core::choice::register_prompt(id, event.clone(), tx.clone(), None);
        let req = import_req(serde_json::json!({
            "plan_id":id, "session_id":sid, "tasks":[{"title":"live"}]
        }));
        import_tasks(&b, req.clone()).await.unwrap();
        assert!(latte_agent_core::choice::pending_prompts_for_channel(&tx).is_empty());
        latte_agent_core::choice::register_prompt(id, event, tx.clone(), None);
        assert!(api::pending_dialog_events_json(&b, &sid).await.unwrap().is_empty());
        assert!(latte_agent_core::choice::pending_prompts_for_channel(&tx).is_empty());
        assert_eq!(import_tasks(&b, req).await.unwrap_err().status, 409);
    }

    #[tokio::test]
    async fn empty_or_substituted_book_import_keeps_approval_pending() {
        use latte_agent_core::pending_ask::{has_session_plan, persist_prompt};
        let dir = tempfile::tempdir().unwrap();
        let b = test_backend(&dir);
        let sid = api::create_session(&b).await.unwrap().session_id;
        let id = "book-approval";
        let event = serde_json::json!({"type":"PlanProposed","plan_id":id,"tasks":[{
            "title":"Book", "task_type":"code2book_book", "description":"@book-index docs/books/one/README.md"
        }]});
        persist_prompt(dir.path(), id, &sid, &event.to_string());
        for tasks in [
            serde_json::json!([]),
            serde_json::json!([{"title":"replacement"}]),
            serde_json::json!([{"title":"Book","task_type":"code2book_book","description":"@book-index docs/books/two/README.md"}]),
        ] {
            let req = import_req(serde_json::json!({"plan_id":id,"session_id":sid,"tasks":tasks}));
            let err = import_tasks(&b, req).await.unwrap_err();
            assert!(err.message.contains("当前提案"), "{err:?}");
            assert!(has_session_plan(dir.path(), id, &sid));
            assert!(!b.tasks.read().plan_already_imported(id));
        }
        assert!(b.tasks.read().list().is_empty());
    }

    #[test]
    fn standalone_rejects_empty_and_detached_book_nodes() {
        let dir = tempfile::tempdir().unwrap();
        for tasks in [
            serde_json::json!([]),
            serde_json::json!([{"title":"chapter","task_type":"code2book_chapter"}]),
            serde_json::json!([{"title":"wrapper","subtasks":[{"title":"article","task_type":" code2book_article "}]}]),
            serde_json::json!([{"title":"wrapper","subtasks":[{"title":"book","task_type":"code2book_book"}]}]),
        ] {
            let req = import_req(serde_json::json!({"plan_id":"p","tasks":tasks}));
            assert!(import_tasks_standalone(dir.path(), &req).is_err());
            let store = TaskStore::load(dir.path()).unwrap();
            assert!(!store.plan_already_imported("p"));
            assert!(store.list().is_empty());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copied_session_cannot_consume_the_original_projects_plan() {
        use latte_agent_core::pending_ask::{has_session_plan, persist_prompt};
        let original = tempfile::tempdir().unwrap();
        let copy = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let b = test_backend(&original);
        std::os::unix::fs::symlink(original.path().join(".latte"), workspace.path().join(".latte")).unwrap();
        let sid = api::create_session_in(&b, Some(workspace.path())).await.unwrap().session_id;
        api::materialize_session(&b, &sid).await.unwrap();
        drop(b);
        let id = "shared-id";
        let event = serde_json::json!({"type":"PlanProposed","plan_id":id}).to_string();
        persist_prompt(original.path(), id, &sid, &event);
        persist_prompt(copy.path(), id, &sid, &event);
        let rel = format!(".latte/ui-sessions/{sid}.jsonl");
        std::fs::create_dir_all(copy.path().join(".latte/ui-sessions")).unwrap();
        std::fs::copy(original.path().join(&rel), copy.path().join(&rel)).unwrap();
        let b = test_backend(&copy);
        assert_eq!(b.sessions.read()[&sid].agent_cwd(), copy.path());
        drop(b);
        // Repeat without project metadata, as in older versions.
        let log = copy.path().join(&rel);
        let lines = std::fs::read_to_string(&log).unwrap().lines().map(|line| {
            let mut v: serde_json::Value = serde_json::from_str(line).unwrap();
            v.as_object_mut().unwrap().remove("project_state_dir");
            v.to_string()
        }).collect::<Vec<_>>();
        std::fs::write(&log, lines.join("
")).unwrap();
        let b = test_backend(&copy);
        assert_eq!(b.sessions.read()[&sid].agent_cwd(), copy.path());
        import_tasks(&b, import_req(serde_json::json!({
            "plan_id":id, "session_id":sid, "tasks":[{"title":"copy"}]
        }))).await.unwrap();
        assert!(has_session_plan(original.path(), id, &sid));
        assert!(!has_session_plan(copy.path(), id, &sid));
        let original_backend = test_backend(&original);
        assert_eq!(original_backend.sessions.read()[&sid].agent_cwd(), workspace.path());
    }

    #[tokio::test]
    async fn isolated_plan_import_uses_the_owners_draft_and_publishes_to_the_board() {
        let project = tempfile::tempdir().unwrap();
        let workspaces = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let b = test_backend(&project);
        let id = "plan-workflow:split-0";
        let mut sessions = Vec::new();
        for (i, ws) in workspaces.iter().enumerate() {
            let sid = api::create_session_in(&b, Some(ws.path())).await.unwrap().session_id;
            api::materialize_session(&b, &sid).await.unwrap();
            let proposal = serde_json::json!({"type":"PlanProposed","plan_id":id,"requires_outline":true}).to_string();
            latte_agent_core::pending_ask::persist_prompt(ws.path(), id, &sid, &proposal);
            sessions.push(sid);
            write_draft(ws.path(), id, &format!(
                "---\nschema: 1\ntask_id: LAT-ROOT\ntitle: session {i}\n---\n\
                 <!-- node:LAT-ROOT -->\n<!-- children:start -->\n\
                 <!-- node:tmp:module -->\n### module\n<!-- children:end -->\n"
            ));
        }
        drop(b);
        let b = test_backend(&project);
        for (i, sid) in sessions.iter().enumerate() {
            let req = import_req(serde_json::json!({
                "plan_id":id, "session_id":sid, "tasks":[{"title":"module"}]
            }));
            let draft = latte_agent_core::workflow::outline_draft_path(workspaces[i].path(), id).unwrap();
            let saved = std::fs::read(&draft).unwrap();
            std::fs::remove_file(&draft).unwrap();
            assert_eq!(import_tasks(&b, req.clone()).await.unwrap_err().status, 409);
            assert_eq!(b.tasks.read().list().len(), i);
            assert!(latte_agent_core::pending_ask::has_session_plan(workspaces[i].path(), id, sid));
            std::fs::write(&draft, saved).unwrap();
            let imported = import_tasks(&b, req.clone()).await.unwrap();
            let rel = format!("docs/outlines/session-{i}.md");
            let task = b.tasks.read().get(&imported.created[0]).unwrap().clone();
            assert_eq!(task.outline_path.as_deref(), Some(rel.as_str()));
            let text = std::fs::read_to_string(project.path().join(&rel)).unwrap();
            assert!(text.contains(&imported.created[0]));
            assert!(!workspaces[i].path().join(&rel).exists());
            let retry = import_tasks(&b, req).await.unwrap_err();
            assert_eq!(retry.status, 409);
            // The marker proves this retry even while another session owns the same ID.
            assert_eq!(retry.message, "PLAN_ALREADY_IMPORTED");
        }
    }

    #[tokio::test]
    async fn committed_plan_recovery_only_removes_matching_proposals() {
        use latte_agent_core::pending_ask::{has_session_plan, persist_prompt};
        let project = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let b = test_backend(&project);
        let sid = api::create_session_in(&b, Some(workspace.path())).await.unwrap().session_id;
        let peer = api::create_session(&b).await.unwrap().session_id;
        for session in [&sid, &peer] {
            api::materialize_session(&b, session).await.unwrap();
        }
        let id = "plan-recover";
        let req = import_req(serde_json::json!({
            "plan_id": id, "session_id": sid, "tasks": [{"title":"module"}]
        }));
        let proposal = serde_json::json!({"type":"PlanProposed","plan_id":id});
        persist_prompt(workspace.path(), id, &sid, &proposal.to_string());
        import_tasks(&b, req.clone()).await.unwrap();
        drop(b);

        // A crash left snapshots in both roots. The original draft is gone.
        let stale = serde_json::json!({"type":"PlanProposed","plan_id":id,"requires_outline":true});
        for root in [workspace.path(), project.path()] {
            persist_prompt(root, id, &sid, &stale.to_string());
        }
        persist_prompt(project.path(), id, &peer, &proposal.to_string());
        let b = test_backend(&project);
        assert!(api::pending_dialog_events_json(&b, &sid).await.unwrap().is_empty());
        for root in [workspace.path(), project.path()] {
            assert!(!has_session_plan(root, id, &sid));
        }
        assert_eq!(api::pending_dialog_events_json(&b, &peer).await.unwrap(), vec![proposal]);
        // Direct retries can arrive before the first pending-prompts request.
        persist_prompt(workspace.path(), id, &sid, &stale.to_string());
        let retry = import_tasks(&b, req).await.unwrap_err();
        assert_eq!(retry.message, "PLAN_ALREADY_IMPORTED");
        assert!(!has_session_plan(workspace.path(), id, &sid));
        let choice = serde_json::json!({"type":"ChoiceRequested","choice_id":id});
        persist_prompt(project.path(), id, &sid, &choice.to_string());
        persist_prompt(workspace.path(), id, &sid, &stale.to_string());
        assert_eq!(api::pending_dialog_events_json(&b, &sid).await.unwrap(), vec![choice]);
        assert!(has_session_plan(project.path(), id, &peer));
        assert_eq!(b.tasks.read().list().len(), 1);
    }

    #[tokio::test]
    async fn plan_import_sessions_survive_restart_and_legacy_markers_stay_global() {
        use latte_agent_core::pending_ask::{has_session_plan, persist_prompt};
        let dir = tempfile::tempdir().unwrap();
        let b = test_backend(&dir);
        let mut sessions = Vec::new();
        let id = "plan-manager-0";
        let proposal = serde_json::json!({"type":"PlanProposed","plan_id":id}).to_string();
        for _ in 0..2 {
            let sid = api::create_session(&b).await.unwrap().session_id;
            api::materialize_session(&b, &sid).await.unwrap();
            persist_prompt(dir.path(), id, &sid, &proposal);
            sessions.push(sid);
        }
        let request = |sid: &str| import_req(serde_json::json!({
            "plan_id":id, "session_id":sid, "tasks":[{"title":sid}]
        }));
        // One implicit draft cannot be attributed to either pending plan.
        let draft = write_draft(dir.path(), id, "shared");
        assert_eq!(import_tasks(&b, request(&sessions[0])).await.unwrap_err().status, 409);
        assert!(b.tasks.read().list().is_empty());
        std::fs::remove_file(draft).unwrap();
        import_tasks(&b, request(&sessions[0])).await.unwrap();
        drop(b);

        let b = test_backend(&dir);
        assert!(has_session_plan(dir.path(), id, &sessions[1]));
        let marker = b.tasks.read().imported_plan_marker(id).unwrap();
        let original = std::fs::read(&marker).unwrap();
        for raw in [b"imported".as_slice(), b"{"] {
            std::fs::write(&marker, raw).unwrap();
            let pending = api::pending_dialog_events_json(&b, &sessions[1]).await.unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0]["plan_id"], id);
            let conflict = import_tasks(&b, request(&sessions[1])).await.unwrap_err();
            assert_eq!(conflict.status, 409);
            assert_ne!(conflict.message, "PLAN_ALREADY_IMPORTED");
            assert_eq!(std::fs::read(&marker).unwrap(), raw);
            assert!(has_session_plan(dir.path(), id, &sessions[1]));
        }
        std::fs::write(&marker, original).unwrap();
        persist_prompt(dir.path(), id, &sessions[1], r#"{"type":"ChoiceRequested"}"#);
        assert_eq!(import_tasks(&b, request(&sessions[1])).await.unwrap_err().status, 409);
        persist_prompt(dir.path(), id, &sessions[1], &proposal);
        import_tasks(&b, request(&sessions[1])).await.unwrap();
        assert!(!has_session_plan(dir.path(), id, &sessions[1]));
        // Simulate stale pending files after a crash between commit and dismissal.
        for sid in &sessions {
            persist_prompt(dir.path(), id, sid, &proposal);
            let retry = import_tasks(&b, request(sid)).await.unwrap_err();
            assert_eq!(retry.status, 409);
            assert_eq!(retry.message, "PLAN_ALREADY_IMPORTED");
        }
        assert_eq!(b.tasks.read().list().len(), 2);
    }

    #[tokio::test]
    async fn importing_dotted_plan_never_overwrites_another_marker() {
        let dir = tempfile::tempdir().unwrap();
        let b = test_backend(&dir);
        for id in ["plan.tmp", "plan.other"] {
            let req = import_req(serde_json::json!({"plan_id":id, "tasks":[{"title":id}]}));
            import_tasks(&b, req).await.unwrap();
        }
        assert!(b.tasks.read().plan_already_imported("plan.tmp"));
        assert!(b.tasks.read().plan_already_imported("plan.other"));
    }

    /// 同 plan_id 串行二次导入：第二次必须 409，**不**重新造任务。
    #[tokio::test]
    async fn import_same_plan_id_sequentially_second_call_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "plan_id": "plan-manager-seq",
            "tasks": [{ "title": "甲" }]
        }))
        .expect("parse req");
        let r1 = import_tasks(&b, req.clone()).await.expect("first ok");
        assert_eq!(r1.created.len(), 1);
        let r2 = import_tasks(&b, req).await.expect_err("second need 409");
        assert_eq!(r2.status, 409);
        // 不带 plan_id 的导入不受 marker 影响。
        let req3: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [{ "title": "无 plan 来源" }]
        }))
        .expect("parse req");
        let r3 = import_tasks(&b, req3).await.expect("no-plan ok");
        assert_eq!(r3.created.len(), 1);
    }

    /// 拆分导入：带 parent_id 的导入全部挂为该父任务的子任务。
    #[tokio::test]
    async fn import_with_parent_id_creates_children() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let parent = create_task(
            &b,
            serde_json::from_value(serde_json::json!({"title": "父任务"})).expect("parse"),
        )
        .expect("create parent");
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "parent_id": parent.task.id,
            "tasks": [{ "title": "子甲" }, { "title": "子乙" }]
        }))
        .expect("parse req");
        let resp = import_tasks(&b, req).await.expect("import");
        assert_eq!(resp.created.len(), 2);
        let store = b.tasks.read();
        for id in &resp.created {
            let t = store.get(id).unwrap();
            assert_eq!(t.parent_id.as_deref(), Some(parent.task.id.as_str()));
            assert_eq!(t.state, "todo");
        }
    }

    /// 拆分会话映射：import 只带 session_id（parent_id 缺省）时，从
    /// refine 登记的 server 侧映射解析出父任务——页面刷新后前端内存
    /// 映射丢失也能正确挂父。
    #[tokio::test]
    async fn import_resolves_parent_from_refine_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let parent = create_task(
            &b,
            serde_json::from_value(serde_json::json!({"title": "父任务"})).expect("parse"),
        )
        .expect("create parent");
        // 模拟 refine_task 登记。
        b.refine_parents
            .write()
            .insert("sess-refine-1".to_string(), parent.task.id.clone());
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "session_id": "sess-refine-1",
            "tasks": [{ "title": "子甲" }]
        }))
        .expect("parse req");
        let resp = import_tasks(&b, req).await.expect("import");
        let t = b.tasks.read().get(&resp.created[0]).unwrap().clone();
        assert_eq!(t.parent_id.as_deref(), Some(parent.task.id.as_str()));
    }

    /// 显式空串 parent_id = 用户人工选了「无父任务」，覆盖 session
    /// 映射（防止误挂）。
    #[tokio::test]
    async fn import_explicit_empty_parent_overrides_session_mapping() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let parent = create_task(
            &b,
            serde_json::from_value(serde_json::json!({"title": "父任务"})).expect("parse"),
        )
        .expect("create parent");
        b.refine_parents
            .write()
            .insert("sess-refine-1".to_string(), parent.task.id.clone());
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "session_id": "sess-refine-1",
            "parent_id": "",
            "tasks": [{ "title": "根任务甲" }]
        }))
        .expect("parse req");
        let resp = import_tasks(&b, req).await.expect("import");
        let t = b.tasks.read().get(&resp.created[0]).unwrap().clone();
        assert_eq!(t.parent_id, None, "显式空串 = 根任务，不得挂父");
    }

    /// 拆分导入校验：父任务必须存在；任意深度任务树下 item 可再嵌套
    /// subtasks、父任务本身也可以是子任务。
    #[tokio::test]
    async fn import_with_parent_id_validates_parent_and_nesting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        // 父任务不存在 → 400
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "parent_id": "T-999",
            "tasks": [{ "title": "子甲" }]
        }))
        .expect("parse req");
        let err = import_tasks(&b, req).await.expect_err("未知父任务应 400");
        assert_eq!(err.status, 400);
        assert!(err.message.contains("不存在"), "{}", err.message);

        let parent = create_task(
            &b,
            serde_json::from_value(serde_json::json!({"title": "父任务"})).expect("parse"),
        )
        .expect("create parent");
        // item 再嵌套 subtasks：任意深度任务树下合法。
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "parent_id": parent.task.id,
            "tasks": [{ "title": "子甲", "subtasks": [{ "title": "孙任务" }] }]
        }))
        .expect("parse req");
        let resp = import_tasks(&b, req).await.expect("嵌套 subtasks 应可导入");
        assert_eq!(resp.created.len(), 2);
        let child_id = resp.created[0].clone();
        {
            let store = b.tasks.read();
            assert_eq!(
                store.get(&child_id).unwrap().parent_id.as_deref(),
                Some(parent.task.id.as_str())
            );
            assert_eq!(
                store.get(&resp.created[1]).unwrap().parent_id.as_deref(),
                Some(child_id.as_str())
            );
        }
        // 父任务本身也可以是子任务：拿刚导入的子任务当父继续导入。
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "parent_id": child_id,
            "tasks": [{ "title": "曾孙任务" }]
        }))
        .expect("parse req");
        let resp = import_tasks(&b, req).await.expect("子任务也可作为父任务");
        let store = b.tasks.read();
        assert_eq!(
            store.get(&resp.created[0]).unwrap().parent_id.as_deref(),
            Some(child_id.as_str())
        );
    }

    /// 拆分入口的固定装置：写一份最小 `task_refine` workflow，并建一个
    /// `needs_split` 由调用方指定的任务。拆分只接受 `needs_split=true`，
    /// 所以需要被拆的任务必须显式置位（默认值 false = 叶子）。
    fn refine_fixture(
        dir: &tempfile::TempDir,
        title: &str,
        needs_split: bool,
    ) -> (UiBackend, String) {
        // refine 依赖 task_refine workflow：写进项目 workflows.d。
        let wf_dir = dir.path().join(".latte").join("workflows.d");
        std::fs::create_dir_all(&wf_dir).expect("mkdir workflows.d");
        std::fs::write(
            wf_dir.join("task_refine.toml"),
            "name = \"task_refine\"\nmax_rounds = 1\n[[steps]]\nid = \"refine\"\nspeakers = [\"manager\"]\nprompt = \"拆分\"\n",
        )
        .expect("write workflow");
        let b = test_backend(dir);
        let mut store = b.tasks.write();
        let task = store
            .create(title, "desc", 2, vec![], None, None, None, None, "user")
            .expect("create");
        store.get_mut(&task.id).expect("刚建").needs_split = needs_split;
        store.persist(&task.id).expect("persist");
        drop(store);
        (b, task.id)
    }

    /// 叶子任务（needs_split=false）不允许再拆：必须在建 session **之前**就
    /// 拒掉（409），否则用户拿到的是一堆碎活，还白白烧掉一轮拆分会话。
    /// 两个分支都要覆盖：叶子被拒、置 true 后同一个任务立刻可拆。
    #[tokio::test]
    async fn refine_rejects_leaf_task() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (b, leaf_id) = refine_fixture(&dir, "叶子", false);
        let history_before = b
            .tasks
            .read()
            .get(&leaf_id)
            .expect("任务在")
            .history
            .len();

        let err = refine_task(&b, &leaf_id).await.expect_err("叶子任务不可再拆");

        assert_eq!(err.status, 409, "叶子任务 → 409 CONFLICT：{}", err.message);
        assert!(
            err.message.contains("needs_split"),
            "报错要告诉用户怎么解：{}",
            err.message
        );
        assert!(b.sessions.read().is_empty(), "被拒时不得建 session");
        assert!(b.refine_parents.read().is_empty(), "被拒时不得登记拆分会话");
        let store = b.tasks.read();
        let leaf = store.get(&leaf_id).expect("任务还在");
        assert!(leaf.runs.is_empty(), "被拒时不得记 run");
        assert_eq!(leaf.history.len(), history_before, "被拒时不得往历史里记东西");
        drop(store);

        // 拒的是状态而不是这个任务：置为 true 后立刻可拆。
        b.tasks.write().get_mut(&leaf_id).expect("在").needs_split = true;
        let resp = refine_task(&b, &leaf_id).await.expect("needs_split=true 可拆");
        assert!(!resp.session_id.is_empty());
    }

    /// 拆分子任务入口：建 session 跑 task_refine workflow，任务状态不变、
    /// 不记 run，历史里留拆分会话备注。
    #[tokio::test]
    async fn refine_task_creates_session_without_state_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (b, id) = refine_fixture(&dir, "大任务", true);
        b.tasks
            .write()
            .get_mut(&id)
            .unwrap()
            .set_state("todo", "user", None, now_ms());

        let resp = refine_task(&b, &id).await.expect("refine");
        assert!(!resp.session_id.is_empty());
        let store = b.tasks.read();
        let t = store.get(&id).unwrap();
        assert_eq!(t.state, "todo", "拆分不改变任务状态");
        assert!(t.runs.is_empty(), "拆分不记 run");
        assert!(
            t.history.iter().any(|h| h
                .note
                .as_deref()
                .is_some_and(|n| n.contains(&resp.session_id))),
            "历史应记录拆分会话"
        );
    }

    /// 拆分入口校验：任意层级任务都可再拆（子任务也能拆，任务树
    /// 深度不限）；执行中（in_progress/merging）的任务不可拆。
    #[tokio::test]
    async fn refine_task_allows_subtask_rejects_running() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (b, parent_id) = refine_fixture(&dir, "父", true);
        let child = create_task(
            &b,
            serde_json::from_value(serde_json::json!({"title": "子", "parent_id": parent_id}))
                .expect("parse"),
        )
        .expect("create");
        // 子任务自己也要 needs_split=true 才可拆（叶子规则对任意层级一致）。
        b.tasks
            .write()
            .get_mut(&child.task.id)
            .unwrap()
            .needs_split = true;
        // 子任务也可以再拆（任意深度任务树）。
        let resp = refine_task(&b, &child.task.id)
            .await
            .expect("子任务应可再拆");
        assert!(!resp.session_id.is_empty());
        // 执行中的任务不可拆。
        b.tasks
            .write()
            .get_mut(&parent_id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        let err = refine_task(&b, &parent_id)
            .await
            .expect_err("执行中的任务不可拆");
        assert_eq!(err.status, 400);
    }

    #[test]
    fn import_persists_paths() {
        let (dir, mut store) = tmp_store();
        let req: ImportTasksRequest = serde_json::from_value(serde_json::json!({
            "tasks": [{
                "title": "改 ringbuf",
                "paths": ["src/ringbuf", "tests/ringbuf.rs"],
                "subtasks": [{ "title": "补压测", "paths": ["benches"] }]
            }]
        }))
        .expect("parse req");
        let created = import_tasks_into(&mut store, dir.path(), &req).expect("import");
        assert_eq!(created.len(), 2);
        assert_eq!(
            store.get(&created[0]).unwrap().paths,
            vec!["src/ringbuf".to_string(), "tests/ringbuf.rs".to_string()]
        );
        assert_eq!(
            store.get(&created[1]).unwrap().paths,
            vec!["benches".to_string()]
        );
        // 重新加载（落盘 → 读回）paths 仍在；旧数据无 paths 字段 → 空。
        let store2 = TaskStore::load(dir.path()).expect("reload");
        assert_eq!(
            store2.get(&created[0]).unwrap().paths,
            vec!["src/ringbuf".to_string(), "tests/ringbuf.rs".to_string()]
        );
    }

    #[test]
    fn task_json_without_paths_defaults_empty() {
        // 旧落盘文件无 paths 字段 → serde default 给空 vec（向后兼容）。
        let t: Task = serde_json::from_value(serde_json::json!({
            "schema": 1, "id": "LAT-1", "title": "旧任务", "state": "backlog",
            "created_at": 0, "updated_at": 0
        }))
        .expect("parse old task");
        assert!(t.paths.is_empty());
    }

    #[test]
    fn code_review_uses_structured_verdict_for_current_run() {
        let (_dir, mut store) = tmp_store();
        let t = make_running_task(&mut store, "待终审");
        let t = store.get_mut(&t.id).unwrap();
        t.set_state("human_review", "workflow", None, 10);
        for (verdict, expected_note) in [
            ("VERDICT: PASS\n此前曾标记 ❌，现已修复。", "终审（PASS）"),
            (
                "VERDICT: CONDITIONAL\n补测试后可合入。",
                "终审（CONDITIONAL）",
            ),
            ("❌ 不通过", "未完成"),
            ("VERDICT: PASS\nVERDICT: REJECT", "未完成"),
        ] {
            assert!(apply_code_review_result(
                t,
                "ui-test",
                &Ok(verdict.into()),
                11
            ));
            assert_eq!(t.state, "human_review");
            assert!(t
                .history
                .last()
                .unwrap()
                .note
                .as_deref()
                .unwrap()
                .contains(expected_note));
        }
        assert!(apply_code_review_result(
            t,
            "ui-test",
            &Ok("VERDICT: REJECT\n缺少验证".into()),
            12
        ));
        assert_eq!(t.state, "rework");
    }

    #[test]
    fn code_review_ignores_late_results_after_redispatch_or_approval() {
        let (_dir, mut store) = tmp_store();
        let t = make_running_task(&mut store, "迟到的审查");
        let t = store.get_mut(&t.id).unwrap();
        let reject = Ok("VERDICT: REJECT".into());
        t.runs.push(TaskRun {
            session_id: "new-run".into(),
            started_at: 20,
            ended_at: Some(21),
            result: Some("completed".into()),
        });
        t.set_state("human_review", "workflow", None, 21);
        let history_len = t.history.len();
        let updated_at = t.updated_at;
        assert!(!apply_code_review_result(t, "ui-test", &reject, 22));
        assert_eq!(t.state, "human_review");
        assert_eq!(t.history.len(), history_len);
        assert_eq!(t.updated_at, updated_at);

        t.set_state("done", "user", None, 23);
        let history_len = t.history.len();
        assert!(!apply_code_review_result(t, "new-run", &reject, 24));
        assert_eq!(t.state, "done");
        assert_eq!(t.history.len(), history_len);
    }

    #[test]
    fn workflow_finish_after_abort_is_noop() {
        let (_dir, mut store) = tmp_store();
        let t = make_running_task(&mut store, "wf 竞态");
        let now = now_ms();
        {
            let t = store.get_mut(&t.id).unwrap();
            let run = t.runs.last_mut().unwrap();
            run.ended_at = Some(now);
            run.result = Some("aborted".into());
            t.set_state("todo", "user", Some("中止执行".into()), now);
        }
        let history_len = store.get(&t.id).unwrap().history.len();
        apply_workflow_finish(
            &mut store,
            &t.id,
            Ok("late success".into()),
            false,
            now_ms(),
            "ui-test",
        )
        .expect("finish");
        let t = store.get(&t.id).unwrap();
        assert_eq!(t.state, "todo", "不得覆盖 abort 的回退");
        assert_eq!(t.runs.last().unwrap().result.as_deref(), Some("aborted"));
        assert_eq!(t.history.len(), history_len, "不得追加 history");
    }

    /// 「中止 → 立刻重新执行」：旧 workflow 到 step 边界才退出，那时
    /// 最后一条 run 已经是新派发的 run。旧 run 的收尾必须按 session
    /// 匹配、认出不是自己就 no-op，否则新 run 被标 aborted、状态打回
    /// todo，用户看到的就是「重新执行秒失败」。
    #[test]
    fn workflow_finish_does_not_clobber_a_newer_run() {
        let (_dir, mut store) = tmp_store();
        let t = make_running_task(&mut store, "中止后重新执行");
        let now = now_ms();
        {
            let t = store.get_mut(&t.id).unwrap();
            // 旧 run（session ui-test）被 abort 收尾
            let run = t.runs.last_mut().unwrap();
            run.ended_at = Some(now);
            run.result = Some("aborted".into());
            t.set_state("todo", "user", Some("中止执行".into()), now);
            // 重新派发：新 run + in_progress
            t.set_state("in_progress", "user", None, now);
            t.runs.push(TaskRun {
                session_id: "ui-new".into(),
                started_at: now,
                ended_at: None,
                result: None,
            });
        }
        // 旧 run 的后台任务这时才收尾（cancelled=true）
        apply_workflow_finish(
            &mut store,
            &t.id,
            Err("cancelled".into()),
            true,
            now_ms(),
            "ui-test",
        )
        .expect("finish");
        let t = store.get(&t.id).unwrap().clone();
        assert_eq!(t.state, "in_progress", "新 run 必须继续跑");
        let run = t.runs.last().unwrap();
        assert_eq!(run.session_id, "ui-new");
        assert!(run.ended_at.is_none(), "新 run 不得被旧 run 收尾");
        // 本次 run 自己的收尾照常生效
        apply_workflow_finish(
            &mut store,
            &t.id,
            Ok("done".into()),
            false,
            now_ms(),
            "ui-new",
        )
        .expect("finish");
        assert_eq!(store.get(&t.id).unwrap().state, "human_review");
    }

    // ─── 中止（abort）的落盘部分 ─────────────────────────────────

    #[test]
    fn abort_closes_open_run_and_returns_to_todo() {
        let (_dir, mut store) = tmp_store();
        let t = make_running_task(&mut store, "叶子任务");
        apply_abort_finish(&mut store, &t.id, 0, now_ms()).expect("abort");
        let t = store.get(&t.id).unwrap();
        assert_eq!(t.state, "todo");
        let run = t.runs.last().unwrap();
        assert!(run.ended_at.is_some());
        assert_eq!(run.result.as_deref(), Some("aborted"));
        assert_eq!(t.history.last().unwrap().note.as_deref(), Some("中止执行"));
    }

    /// 容器父任务没有 run（dispatch_container 只迁状态），中止必须成功
    /// 而不是报「没有进行中的 run」（实测卡死实录）。
    #[test]
    fn abort_container_without_run_succeeds() {
        let (_dir, mut store) = tmp_store();
        let p = make_task(&mut store, "容器父");
        let _c = make_child(&mut store, &p, "子1");
        let now = now_ms();
        store
            .get_mut(&p.id)
            .unwrap()
            .set_state("in_progress", "user", None, now);
        assert!(p.runs.is_empty());
        apply_abort_finish(&mut store, &p.id, 1, now_ms()).expect("abort");
        let p = store.get(&p.id).unwrap();
        assert_eq!(p.state, "todo");
        let note = p
            .history
            .last()
            .unwrap()
            .note
            .as_deref()
            .unwrap_or_default();
        assert!(note.contains("容器任务"), "{note}");
        assert!(note.contains('1'), "{note}");
    }

    /// 服务重启后遗留的 in_progress：run 的 ended_at 还是 None 但进程
    /// 已经没了；中止只是状态回退，也必须成功。
    #[test]
    fn abort_stale_in_progress_without_run_succeeds() {
        let (_dir, mut store) = tmp_store();
        let t = make_task(&mut store, "重启遗留");
        store
            .get_mut(&t.id)
            .unwrap()
            .set_state("in_progress", "user", None, now_ms());
        apply_abort_finish(&mut store, &t.id, 0, now_ms()).expect("abort");
        let t = store.get(&t.id).unwrap();
        assert_eq!(t.state, "todo");
        let note = t
            .history
            .last()
            .unwrap()
            .note
            .as_deref()
            .unwrap_or_default();
        assert!(note.contains("无进行中的 run"), "{note}");
    }

    // ─── build_family_context：拆分/派发注入的祖先链 + 兄弟边界 ──────
    //
    // 契约：被拆任务的 planner 必须能看到父链（编号体系参照）和兄弟
    // 任务的 paths/depends_on（paths 避让边界），不含兄弟 description。

    #[test]
    fn family_context_root_task_empty() {
        let (_dir, mut store) = tmp_store();
        let t = make_task(&mut store, "根任务");
        assert!(
            build_family_context(&store, &t.id).is_empty(),
            "根任务无父无兄弟 → 无上下文"
        );
    }

    #[test]
    fn family_context_ancestor_chain_root_to_parent() {
        let (_dir, mut store) = tmp_store();
        let root = make_task(&mut store, "L1：学透仓库");
        let mid = store
            .create(
                "L2：内存管理",
                "desc",
                2,
                vec![],
                None,
                Some(root.id.clone()),
                None,
                None,
                "user",
            )
            .expect("create");
        let leaf = store
            .create(
                "L3：extent 层",
                "desc",
                2,
                vec![],
                None,
                Some(mid.id.clone()),
                None,
                None,
                "user",
            )
            .expect("create");
        let ctx = build_family_context(&store, &leaf.id);
        assert!(ctx.contains("父任务链"), "{ctx}");
        let i_root = ctx.find("L1：学透仓库").expect("根在链中");
        let i_mid = ctx.find("L2：内存管理").expect("中间层在链中");
        assert!(i_root < i_mid, "链序必须是 根 → 直接父");
        assert!(
            !ctx.contains(&leaf.title),
            "被拆任务本体不进父链（由调用方另附）"
        );
    }

    #[test]
    fn family_context_siblings_carry_paths_and_deps_not_description() {
        let (_dir, mut store) = tmp_store();
        let parent = make_task(&mut store, "L2：精读主线");
        let older = store
            .create(
                "L2.1：fastpath",
                "机密描述甲",
                2,
                vec![],
                None,
                Some(parent.id.clone()),
                None,
                None,
                "user",
            )
            .expect("create");
        let me = store
            .create(
                "L2.2：slowpath",
                "desc",
                2,
                vec![],
                None,
                Some(parent.id.clone()),
                None,
                None,
                "user",
            )
            .expect("create");
        let younger = store
            .create(
                "L2.3：底层原理",
                "desc",
                2,
                vec![],
                None,
                Some(parent.id.clone()),
                None,
                None,
                "user",
            )
            .expect("create");
        // 兄任务声明 paths + depends_on；弟任务留空。
        {
            let t = store.get_mut(&older.id).unwrap();
            t.paths = vec!["src/arena.c".into(), "src/extent.c".into()];
        }
        store
            .set_depends_on(&younger.id, vec![me.id.clone()])
            .expect("set deps");
        let ctx = build_family_context(&store, &me.id);
        assert!(ctx.contains("兄弟任务"), "{ctx}");
        assert!(ctx.contains("L2.1：fastpath"), "{ctx}");
        assert!(ctx.contains("src/arena.c"), "兄弟 paths 必须可见：{ctx}");
        assert!(ctx.contains(&format!("depends_on={}", me.id)), "{ctx}");
        assert!(ctx.contains("L2.3：底层原理"), "{ctx}");
        assert!(
            !ctx.contains("机密描述甲"),
            "兄弟 description 不注入（只给边界）"
        );
        assert!(!ctx.contains(&format!("[{}] L2.2", me.id)), "自身不算兄弟");
    }

    #[test]
    fn family_context_undeclared_paths_marked() {
        let (_dir, mut store) = tmp_store();
        let parent = make_task(&mut store, "父");
        store
            .create(
                "兄",
                "desc",
                2,
                vec![],
                None,
                Some(parent.id.clone()),
                None,
                None,
                "user",
            )
            .expect("create");
        let me = store
            .create(
                "我",
                "desc",
                2,
                vec![],
                None,
                Some(parent.id.clone()),
                None,
                None,
                "user",
            )
            .expect("create");
        let ctx = build_family_context(&store, &me.id);
        assert!(ctx.contains("paths=未声明"), "空 paths 要显式标注：{ctx}");
    }

    /// 无限深度拆分：任意层数祖先链都按 根→父 全量给出。
    #[test]
    fn family_context_unbounded_depth() {
        let (_dir, mut store) = tmp_store();
        let mut parent: Option<String> = None;
        let mut leaf = String::new();
        for depth in 1..=6 {
            let t = store
                .create(
                    &format!("L{depth}"),
                    "desc",
                    2,
                    vec![],
                    None,
                    parent.clone(),
                    None,
                    None,
                    "user",
                )
                .expect("create");
            leaf = t.id.clone();
            parent = Some(t.id);
        }
        let ctx = build_family_context(&store, &leaf);
        let pos: Vec<usize> = (1..=5)
            .map(|d| {
                ctx.find(&format!("] L{d}"))
                    .unwrap_or_else(|| panic!("L{d} 应在父链: {ctx}"))
            })
            .collect();
        assert!(
            pos.windows(2).all(|w| w[0] < w[1]),
            "深度不限的父链必须按 根→父 排序: {ctx}"
        );
    }
    /// 拆分请求注入族上下文：深拆（L2 再拆 L3）时 planner 必须看到
    /// 祖先链（L1 → L2 编号语境）与兄弟任务的 paths 边界。
    #[tokio::test]
    async fn refine_request_carries_family_context() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wf_dir = dir.path().join(".latte").join("workflows.d");
        std::fs::create_dir_all(&wf_dir).expect("mkdir workflows.d");
        std::fs::write(
            wf_dir.join("task_refine.toml"),
            "name = \"task_refine\"\nmax_rounds = 1\n[[steps]]\nid = \"refine\"\nspeakers = [\"manager\"]\nprompt = \"拆分\"\n",
        )
        .expect("write workflow");
        let b = test_backend(&dir);
        // 三层树：L1 根 → L2（带兄弟 L2a）→ 被拆的 L3 候选父。
        let l1 = create_task(
            &b,
            serde_json::from_value(serde_json::json!({"title": "L1：学透仓库"})).unwrap(),
        )
        .expect("l1");
        let l2 = create_task(
            &b,
            serde_json::from_value(serde_json::json!({
            "title": "L2：内存管理", "parent_id": l1.task.id }))
            .unwrap(),
        )
        .expect("l2");
        let l2a = create_task(
            &b,
            serde_json::from_value(serde_json::json!({
            "title": "L2a：并发模型", "parent_id": l1.task.id, "paths": ["src/threads.c"] }))
            .unwrap(),
        )
        .expect("l2a");
        // 被拆任务 = L2 的子任务（深拆），兄弟 = L2a？不——兄弟同 parent。
        // L2 下建两个子任务：被拆的 + 一个带 paths 的兄弟。
        let target = create_task(
            &b,
            serde_json::from_value(serde_json::json!({
            "title": "L2.1：extent 层精读", "parent_id": l2.task.id }))
            .unwrap(),
        )
        .expect("target");
        let sib = create_task(
            &b,
            serde_json::from_value(serde_json::json!({
            "title": "L2.2：tcache 精读", "parent_id": l2.task.id, "paths": ["src/tcache.c"] }))
            .unwrap(),
        )
        .expect("sib");
        b.tasks.write().get_mut(&sib.task.id).unwrap().paths = vec!["src/tcache.c".into()];

        let _ = l2a; // L2a 是叔辈（parent 的兄弟），不应出现在本任务的兄弟段
        // 拆分只接受 needs_split=true 的任务（叶子不可拆），先把被拆任务置位。
        b.tasks
            .write()
            .get_mut(&target.task.id)
            .unwrap()
            .needs_split = true;
        let resp = refine_task(&b, &target.task.id).await.expect("refine");
        assert!(!resp.session_id.is_empty());

        let store = b.tasks.read();
        let t = store.get(&target.task.id).unwrap();
        // history 里应有一条 refine 原文，含父链与兄弟摘要。
        let req = t
            .history
            .iter()
            .rev()
            .filter_map(|h| h.note.as_deref())
            .find(|n| n.contains("任务拆分"))
            .expect("refine 请求原文应入 history");
        assert!(req.contains("父任务链"), "缺父链：{req}");
        assert!(req.contains("L1：学透仓库"), "{req}");
        assert!(req.contains("L2：内存管理"), "{req}");
        assert!(req.contains("兄弟任务"), "缺兄弟段：{req}");
        assert!(req.contains("L2.2：tcache 精读"), "{req}");
        assert!(req.contains("src/tcache.c"), "兄弟 paths 要可见：{req}");
        assert!(
            !req.contains("L2a：并发模型"),
            "叔辈不是兄弟，不该进兄弟段：{req}"
        );
    }

    // ─── TaskWorkflowRun*：任务级 workflow run 流水 ────────────────────

    /// 按 session_id 把 `.latte/workflow-runs/*.jsonl` 反查回任务：
    /// merge / code_review / task_archive 等 lifecycle hook 复用任务最后
    /// 一个 run 的 session（见 spawn_lifecycle_hook），所以同一 session
    /// 可能挂多条 run——这里验证关联正确、且 step 顺序保留。
    #[test]
    fn task_workflow_runs_links_via_session_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let task = {
            let mut store = b.tasks.write();
            let t = store
                .create("T", "d", 2, vec![], None, None, None, None, "user")
                .expect("create");
            // 塞两条 run：主派发 session 是 sess-1（learn_loop/code_review
            // 都挂在它下面），第二次派发 sess-2。merge 会复用 sess-2。
            let mut t = t;
            t.runs.push(TaskRun {
                session_id: "sess-1".into(),
                started_at: 1000,
                ended_at: Some(2000),
                result: Some("completed".into()),
            });
            t.runs.push(TaskRun {
                session_id: "sess-2".into(),
                started_at: 3000,
                ended_at: None,
                result: None,
            });
            *store.get_mut(&t.id).unwrap() = t.clone();
            store.persist(&t.id).unwrap();
            t
        };

        // 造两条 workflow run：learn_loop 挂 sess-1，merge 挂 sess-2。
        // 再加一条无关 run（sess-other）验证不误关联。
        let runs_dir = dir.path().join(".latte").join("workflow-runs");
        std::fs::create_dir_all(&runs_dir).unwrap();
        std::fs::write(
            runs_dir.join("wf-learn_loop-1.jsonl"),
            concat!(
                r#"{"type":"meta","wf_id":"wf-learn_loop-1","workflow_name":"learn_loop","topic":"T desc","started_at":1500,"session_id":"sess-1"}"#,
                "\n",
                r#"{"type":"step","wf_id":"wf-learn_loop-1","workflow_name":"learn_loop","topic":"T desc","step_id":"plan","output_key":"plan_out","output":"plan output","finished_at":1600}"#,
                "\n",
                r#"{"type":"step","wf_id":"wf-learn_loop-1","workflow_name":"learn_loop","topic":"T desc","step_id":"tutor","output_key":null,"output":"tutor output","finished_at":1700}"#,
                "\n",
            ),
        )
        .unwrap();
        std::fs::write(
            runs_dir.join("wf-merge-1.jsonl"),
            concat!(
                r#"{"type":"meta","wf_id":"wf-merge-1","workflow_name":"merge","topic":"T merge","started_at":4000,"session_id":"sess-2"}"#,
                "\n",
                r#"{"type":"step","wf_id":"wf-merge-1","workflow_name":"merge","topic":"T merge","step_id":"final_check","output_key":"check","output":"check out","finished_at":4100}"#,
                "\n",
            ),
        )
        .unwrap();
        std::fs::write(
            runs_dir.join("wf-other-1.jsonl"),
            r#"{"type":"meta","wf_id":"wf-other-1","workflow_name":"merge","topic":"X","started_at":4500,"session_id":"sess-other"}"#,
        )
        .unwrap();

        let runs = task_workflow_runs(&b, &task.id).expect("list");
        assert_eq!(runs.len(), 2, "只应关联 sess-1/sess-2 的 run：{runs:?}");
        assert_eq!(runs[0].wf_id, "wf-learn_loop-1", "按 started_at 升序");
        assert_eq!(runs[1].wf_id, "wf-merge-1");
        assert_eq!(runs[0].step_count, 2);
        assert_eq!(runs[0].last_step_id.as_deref(), Some("tutor"));
        assert_eq!(runs[1].last_step_id.as_deref(), Some("final_check"));

        // detail：拿到完整 step output + 不属于本任务的 wf_id 应 404。
        let detail = task_workflow_run_detail(&b, &task.id, "wf-learn_loop-1").expect("detail");
        assert_eq!(detail.steps.len(), 2);
        assert_eq!(detail.steps[0].step_id, "plan");
        assert_eq!(detail.steps[0].output, "plan output");
        let err = task_workflow_run_detail(&b, &task.id, "wf-other-1").unwrap_err();
        assert_eq!(err.status, 404, "外任务 run 应 404：{err:?}");
    }

    /// 任务还没派发过 → `runs` 空 → 流水必然空（lifecycle hook 还没挂上来）。
    #[test]
    fn task_workflow_runs_empty_when_never_dispatched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let b = test_backend(&dir);
        let task = {
            let mut store = b.tasks.write();
            store
                .create("T", "d", 2, vec![], None, None, None, None, "user")
                .expect("create")
        };
        let runs = task_workflow_runs(&b, &task.id).expect("list");
        assert!(runs.is_empty(), "未派发任务不该有流水：{runs:?}");
    }

    // ─── 大纲 → 看板：结构同步 ────────────────────────────────────

    /// 写一份大纲到 `<cwd>/docs/outlines/<slug>.md`，返回绝对路径。
    fn write_outline_doc(cwd: &Path, slug: &str, body: &str) -> PathBuf {
        let path = cwd.join("docs/outlines").join(format!("{slug}.md"));
        std::fs::create_dir_all(path.parent().expect("父目录")).expect("create outline dir");
        std::fs::write(&path, body).expect("write outline");
        path
    }

    /// 挂上大纲的任务（`outline_path` 只在所有者上落值，子孙靠祖先链解析）。
    fn make_outline_root(store: &mut TaskStore, title: &str, rel: &str) -> Task {
        let root = make_task(store, title);
        store.get_mut(&root.id).expect("刚建").outline_path = Some(rel.to_string());
        store.persist(&root.id).expect("落盘");
        store.get(&root.id).expect("读回").clone()
    }

    /// 同步只动结构三件套：标题 / needs_split / 父链。执行状态、runs、history、
    /// 依赖、paths 属于看板的权威，一条都不许被大纲改写。
    #[test]
    fn outline_sync_updates_structure_only() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let root = make_outline_root(&mut store, "父任务", "docs/outlines/sync.md");
        let child = make_child(&mut store, &root, "旧标题");
        let dep = make_task(&mut store, "依赖任务");
        store
            .set_depends_on(&child.id, vec![dep.id.clone()])
            .expect("依赖");
        // 造一份"有执行痕迹"的任务：状态、run、依赖、paths 都要在同步后原样还在。
        let (state_before, runs_before, history_before, deps_before, paths_before) = {
            let t = store.get_mut(&child.id).expect("child");
            t.set_state("in_progress", "user", Some("开跑".into()), now_ms());
            t.runs.push(TaskRun {
                session_id: "s-1".into(),
                started_at: 1,
                ended_at: None,
                result: None,
            });
            t.paths = vec!["src/outline".into()];
            (
                t.state.clone(),
                t.runs.len(),
                t.history.len(),
                t.depends_on.clone(),
                t.paths.clone(),
            )
        };
        store.persist(&child.id).expect("落盘");

        let path = write_outline_doc(
            cwd,
            "sync",
            &format!(
                "---\nschema: 1\ntask_id: {0}\ntitle: 同步样例\n---\n\
                 # 同步样例\n\n前言。\n\n\
                 <!-- node:{0} -->\n\
                 <!-- section:body:start -->\n## 概述\n<!-- section:body:end -->\n\
                 <!-- children:start -->\n\
                 <!-- node:{1} needs_split -->\n### 文档里的新标题\n\
                 <!-- section:body:start -->\n说明\n<!-- section:body:end -->\n\
                 <!-- children:end -->\n",
                root.id, child.id
            ),
        );
        let report = sync_outline_structure(&mut store, &path, false).expect("同步成功");
        assert_eq!(report.changed, vec![child.id.clone()], "只有子任务真的变了");
        assert!(report.reparented.is_empty(), "父链没动");
        assert!(report.deleted.is_empty(), "没删任何任务");

        let t = store.get(&child.id).expect("child");
        assert_eq!(t.title, "文档里的新标题");
        assert!(t.needs_split, "文档里带 needs_split → 看板同步为 true");
        assert_eq!(t.parent_id.as_deref(), Some(root.id.as_str()));
        // 结构之外一律原样。
        assert_eq!(t.state, state_before, "state 归看板独占");
        assert_eq!(t.runs.len(), runs_before);
        assert_eq!(
            t.history.len(),
            history_before,
            "手改大纲不是一次状态变迁，不许写 history"
        );
        assert_eq!(t.depends_on, deps_before);
        assert_eq!(t.paths, paths_before);
        assert_eq!(
            store.get(&root.id).expect("root").title,
            "父任务",
            "根节点没有标题行 → 大纲对标题没话说，不许把标题清空"
        );
        // 落盘往返：磁盘 JSON 才是权威，重启后同步结果必须还在。
        drop(store);
        let reloaded = TaskStore::load(cwd).expect("reload");
        let t = reloaded.get(&child.id).expect("child 必须落盘");
        assert_eq!(t.title, "文档里的新标题");
        assert!(t.needs_split);
    }

    /// 文档里的父子关系是结构的唯一来源：改位置就改 `parent_id`。但**成环**必须
    /// 整单拒绝——校验发生在任何改动之前，所以连同一份文档里本来合法的那半边
    /// 也不许落地。
    #[test]
    fn outline_sync_reparents_within_outline() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let root = make_outline_root(&mut store, "根", "docs/outlines/rep.md");
        let a = make_child(&mut store, &root, "A");
        let b = make_child(&mut store, &root, "B");

        // 第一次：B 挪到 A 下面（合法移动）。
        let path = write_outline_doc(
            cwd,
            "rep",
            &format!(
                "---\nschema: 1\ntask_id: {0}\ntitle: 移动\n---\n\
                 <!-- node:{0} -->\n\
                 <!-- children:start -->\n\
                 <!-- node:{1} -->\n### A\n\
                 <!-- children:start -->\n\
                 <!-- node:{2} -->\n### B\n\
                 <!-- children:end -->\n\
                 <!-- children:end -->\n",
                root.id, a.id, b.id
            ),
        );
        let report = sync_outline_structure(&mut store, &path, false).expect("合法移动");
        assert_eq!(report.changed, vec![b.id.clone()]);
        assert_eq!(report.reparented, vec![b.id.clone()], "父链变了要单独报");
        assert!(report.deleted.is_empty(), "没删任何任务");
        assert_eq!(
            store.get(&b.id).expect("B").parent_id.as_deref(),
            Some(a.id.as_str()),
            "文档说 B 在 A 下面 → 看板同步"
        );

        // 第二次：把两层对调 → A 要挂到它自己的后代 B 下 = 成环。
        let path = write_outline_doc(
            cwd,
            "rep",
            &format!(
                "---\nschema: 1\ntask_id: {0}\ntitle: 移动\n---\n\
                 <!-- node:{0} -->\n\
                 <!-- children:start -->\n\
                 <!-- node:{2} -->\n### B\n\
                 <!-- children:start -->\n\
                 <!-- node:{1} -->\n### A\n\
                 <!-- children:end -->\n\
                 <!-- children:end -->\n",
                root.id, a.id, b.id
            ),
        );
        let err = sync_outline_structure(&mut store, &path, false).expect_err("成环必须拒绝");
        assert!(
            err.contains(&a.id) && err.contains(&b.id),
            "报错要点名两个 id：{err}"
        );
        assert_eq!(
            store.get(&a.id).expect("A").parent_id.as_deref(),
            Some(root.id.as_str()),
            "A 一条都没动"
        );
        assert_eq!(
            store.get(&b.id).expect("B").parent_id.as_deref(),
            Some(a.id.as_str()),
            "B 那条本来合法的改动也不许落地（没有部分应用）"
        );
    }

    /// 草案从一条描述起步时大纲没有可挂的根，根锚是占位符 `LAT-ROOT`：它不该被
    /// 当成"未知 id"，它下面那一层的父链也保持看板原样（这类大纲本来就有多个
    /// 顶层任务共享同一份文档，根在板上根本不存在）。
    #[test]
    fn outline_sync_accepts_placeholder_root() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let a = make_outline_root(&mut store, "A", "docs/outlines/sentinel.md");
        let b = make_task(&mut store, "B 旧标题");
        store.get_mut(&b.id).expect("刚建").outline_path =
            Some("docs/outlines/sentinel.md".to_string());
        store.persist(&b.id).expect("落盘");

        let path = write_outline_doc(
            cwd,
            "sentinel",
            &format!(
                "---\nschema: 1\ntask_id: LAT-ROOT\ntitle: 占位根\n---\n\
                 <!-- node:LAT-ROOT -->\n\
                 <!-- children:start -->\n\
                 <!-- node:{0} -->\n### A\n\
                 <!-- node:{1} needs_split -->\n### 文档里的 B\n\
                 <!-- children:end -->\n",
                a.id, b.id
            ),
        );
        let report =
            sync_outline_structure(&mut store, &path, false).expect("占位根不该被当成未知 id");
        assert_eq!(report.changed, vec![b.id.clone()], "A 的标题与 needs_split 都没变");
        assert!(report.reparented.is_empty(), "根下面那一层不动父链");
        let t = store.get(&b.id).expect("B");
        assert_eq!(t.title, "文档里的 B");
        assert!(t.needs_split);
        assert_eq!(t.parent_id, None, "根下面那一层的父链由看板决定");
    }

    /// 板上多出来的任务默认**只报不删**：大纲里少一行锚点不等于「删掉整棵子树」，
    /// 误删的代价远大于多确认一次。
    #[test]
    fn outline_sync_reports_missing_board_tasks_without_deleting() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let root = make_outline_root(&mut store, "根", "docs/outlines/miss.md");
        let kept = make_child(&mut store, &root, "旧标题");
        let extra = make_child(&mut store, &root, "大纲里没有的");

        let path = write_outline_doc(
            cwd,
            "miss",
            &format!(
                "---\nschema: 1\ntask_id: {0}\ntitle: 缺项\n---\n\
                 <!-- node:{0} -->\n\
                 <!-- children:start -->\n\
                 <!-- node:{1} -->\n### 新标题\n\
                 <!-- children:end -->\n",
                root.id, kept.id
            ),
        );
        let err = sync_outline_structure(&mut store, &path, false).expect_err("缺项必须报");
        assert!(err.contains(&extra.id), "报错要点名缺项 id：{err}");
        assert!(
            err.contains("prune=true"),
            "报错要给出可执行的下一步：{err}"
        );
        assert!(store.get(&extra.id).is_some(), "默认不许删任务");
        assert_eq!(
            store.get(&kept.id).expect("kept").title,
            "旧标题",
            "有错就整单不落地：合格的那条也不许先改"
        );
    }

    /// prune=true 才删，删的是**整棵子树**：只删缺项那一行、把它的后代留成孤儿，
    /// 比不删更难收拾。
    #[test]
    fn outline_sync_prune_deletes_when_explicit() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let root = make_outline_root(&mut store, "根", "docs/outlines/prune.md");
        let extra = make_child(&mut store, &root, "多余");
        let orphan = make_child(&mut store, &extra, "多余的后代");

        let path = write_outline_doc(
            cwd,
            "prune",
            &format!(
                "---\nschema: 1\ntask_id: {0}\ntitle: 剪枝\n---\n<!-- node:{0} -->\n",
                root.id
            ),
        );
        let report = sync_outline_structure(&mut store, &path, true).expect("显式 prune");
        let mut deleted = report.deleted.clone();
        deleted.sort();
        assert_eq!(deleted, vec![extra.id.clone(), orphan.id.clone()], "deleted 要列出被 prune 的整棵子树");
        assert!(
            report.changed.contains(&extra.id) && report.changed.contains(&orphan.id),
            "changed 是被动过的 id 的并集：{:?}",
            report.changed
        );
        assert!(report.reparented.is_empty(), "被删的不算 reparented");
        assert!(store.get(&extra.id).is_none(), "缺项整棵子树都要删");
        assert!(store.get(&orphan.id).is_none(), "后代不许留成孤儿");
        assert!(store.get(&root.id).is_some(), "文档里还在的任务不许动");
        // `delete` 是「移入 archive/」而不是真删：误 prune 还能从盘上捞回来。
        let archived = cwd.join(".latte/tasks/archive");
        for id in [&extra.id, &orphan.id] {
            assert!(
                archived.join(format!("{id}.json")).exists(),
                "{id} 应移入 archive/"
            );
        }
    }

    /// prune 只对"不在本文档中"的部分生效：文档里还留着的后代要被改挂到新父节点
    /// 上，不能跟着缺项的父一起埋掉——否则剪掉一行锚点会连累另一棵还活着的子树。
    #[test]
    fn outline_sync_prune_keeps_doc_listed_descendant() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let root = make_outline_root(&mut store, "根", "docs/outlines/prune2.md");
        let extra = make_child(&mut store, &root, "多余");
        let survivor = make_child(&mut store, &extra, "还要留");

        let path = write_outline_doc(
            cwd,
            "prune2",
            &format!(
                "---\nschema: 1\ntask_id: {0}\ntitle: 剪枝二\n---\n\
                 <!-- node:{0} -->\n\
                 <!-- children:start -->\n\
                 <!-- node:{1} -->\n### 还要留\n\
                 <!-- children:end -->\n",
                root.id, survivor.id
            ),
        );
        let report = sync_outline_structure(&mut store, &path, true).expect("prune");
        let mut got = report.changed.clone();
        got.sort();
        let mut want = vec![extra.id.clone(), survivor.id.clone()];
        want.sort();
        assert_eq!(got, want, "改挂的 + 被删的都要出现在 changed 里");
        assert_eq!(report.deleted, vec![extra.id.clone()], "只删缺项");
        assert_eq!(
            report.reparented,
            vec![survivor.id.clone()],
            "文档里还留着的那个是改挂，不是删除"
        );
        assert!(store.get(&extra.id).is_none(), "缺项要删");
        let t = store.get(&survivor.id).expect("文档里还留着的节点不许删");
        assert_eq!(
            t.parent_id.as_deref(),
            Some(root.id.as_str()),
            "它按文档改挂到根下"
        );
    }

    /// 文档里的 id 在看板上不存在：报错并指向"恢复或重建"，绝不凭空建任务
    /// （空壳任务只会让人以为大纲说了算）。
    #[test]
    fn outline_sync_reports_unknown_ids() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let root = make_outline_root(&mut store, "根", "docs/outlines/ghost.md");
        let real = make_child(&mut store, &root, "旧标题");

        let path = write_outline_doc(
            cwd,
            "ghost",
            &format!(
                "---\nschema: 1\ntask_id: {0}\ntitle: 幽灵\n---\n\
                 <!-- node:{0} -->\n\
                 <!-- children:start -->\n\
                 <!-- node:{1} -->\n### 新标题\n\
                 <!-- node:LAT-999 -->\n### 幽灵节点\n\
                 <!-- children:end -->\n",
                root.id, real.id
            ),
        );
        let err = sync_outline_structure(&mut store, &path, false).expect_err("未知 id 必须报");
        assert!(err.contains("LAT-999"), "报错要点名未知 id：{err}");
        assert!(
            err.contains("恢复") && err.contains("重建"),
            "报错要给出恢复或重建两条路：{err}"
        );
        assert_eq!(
            store.get(&real.id).expect("real").title,
            "旧标题",
            "未知 id 一出现就整单不落地"
        );
        assert!(store.get("LAT-999").is_none(), "同步不许凭空建任务");
    }

    /// 还带 `tmp:` 锚点的文档 = 草案从未定稿：里面的 id 一个都不能当真，直接
    /// 整单拒绝并说清"先跑导入定稿"。
    #[test]
    fn outline_sync_rejects_tmp_anchors() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let root = make_outline_root(&mut store, "根", "docs/outlines/draft.md");

        let path = write_outline_doc(
            cwd,
            "draft",
            &format!(
                "---\nschema: 1\ntask_id: {0}\ntitle: 草案\n---\n\
                 <!-- node:{0} -->\n\
                 <!-- children:start -->\n\
                 <!-- node:tmp:某标题 -->\n### 某标题\n\
                 <!-- children:end -->\n",
                root.id
            ),
        );
        let err = sync_outline_structure(&mut store, &path, false).expect_err("草案必须拒绝");
        assert!(err.contains("tmp:某标题"), "报错要点名临时锚：{err}");
        assert!(err.contains("定稿"), "报错要指向下一步（先定稿）：{err}");
        assert!(store.get(&root.id).is_some(), "什么都没改");
    }

    /// 任务（含祖先链）没有 `outline_path` → 没有可同步的文档：409 而不是
    /// 404（任务在，只是它的状态不支持这个操作）。
    #[test]
    fn outline_sync_requires_outline() {
        let (_dir, mut store) = tmp_store();
        let plain = make_task(&mut store, "没有大纲");
        let err = outline_abs_path_for_task(&store, &plain.id).expect_err("无大纲必须拒绝");
        assert_eq!(err.status, 409, "无大纲是状态冲突不是 404：{err:?}");
        assert!(err.message.contains(&plain.id), "报错要点名任务：{err:?}");
        // 任务本身不存在 → 404（Handler 层同样靠这两个码区分）。
        let err = outline_abs_path_for_task(&store, "LAT-404").expect_err("不存在");
        assert_eq!(err.status, 404);
        // 祖先链上有大纲 → 子孙一样能解析出同一份文档的绝对路径。
        let root = make_outline_root(&mut store, "根", "docs/outlines/chain.md");
        let child = make_child(&mut store, &root, "子");
        let abs = outline_abs_path_for_task(&store, &child.id).expect("靠祖先链解析");
        assert!(abs.ends_with("docs/outlines/chain.md"), "{abs:?}");
    }

    /// 落盘失败必须**整单回滚**：改了一半的标题、已经 prune 掉的子树都不许留在
    /// 板上（内存与磁盘两边都是）。
    ///
    /// 失败要确定性：把 `<id>.json.tmp` 占成目录——`write_atomic_json` 是先写
    /// tmp 再 rename，所以第一步就必然失败，而真正的任务文件一个字节都没被动过
    /// （这正好是"写盘失败"最真实的样子：文件本身可能还是好的，只是写不进去）。
    #[test]
    fn outline_sync_rolls_back_on_write_failure() {
        let (dir, mut store) = tmp_store();
        let cwd = dir.path();
        let root = make_outline_root(&mut store, "根", "docs/outlines/rollback.md");
        let editable = make_child(&mut store, &root, "旧标题一");
        let blocked = make_child(&mut store, &root, "旧标题二");
        let extra = make_child(&mut store, &root, "缺项");
        // 让 blocked 的落盘必失败：它的 tmp 路径被一个目录占住。
        let blocker = cwd.join(format!(".latte/tasks/{}.json.tmp", blocked.id));
        std::fs::create_dir_all(&blocker).expect("blocker dir");
        // 同步前的 dirty 状态人为摆好：所有任务（含 create 时自动 mark 的）先
        // 清零，只留 root 一个"本来就 dirty"的——回滚不许连坐清掉它。
        let _ = std::fs::remove_dir_all(cwd.join(".latte/.tasks-dirty"));
        let _ = store.take_notion_dirty();
        store.mark_notion_dirty(&root.id);
        // 盘上一份残留的 tmp（上一次写盘 rename 失败留下的）：回滚的收尾要清掉它。
        let stray = cwd.join(format!(".latte/tasks/{}.json.tmp", extra.id));
        std::fs::write(&stray, b"{}").expect("stray tmp");

        let path = write_outline_doc(
            cwd,
            "rollback",
            &format!(
                "---\nschema: 1\ntask_id: {0}\ntitle: 回滚\n---\n\
                 <!-- node:{0} -->\n\
                 <!-- children:start -->\n\
                 <!-- node:{1} -->\n### 新标题一\n\
                 <!-- node:{2} -->\n### 新标题二\n\
                 <!-- children:end -->\n",
                root.id, editable.id, blocked.id
            ),
        );
        // prune=true：extra 会在同一轮里被删掉，回滚也必须把它捞回来。
        let err = sync_outline_structure(&mut store, &path, true).expect_err("落盘失败必须报错");
        assert!(err.contains(&blocked.id), "报错要点名写不进去的那个 id：{err}");
        assert!(err.contains("回滚"), "报错要说清看板已整单回滚：{err}");

        // 内存索引：一条都没变（包括被回滚的那次删除）。
        assert_eq!(store.get(&editable.id).expect("一").title, "旧标题一");
        assert_eq!(store.get(&blocked.id).expect("二").title, "旧标题二");
        assert!(
            store.get(&extra.id).is_some(),
            "prune 目标不许停在已删状态"
        );
        // Notion dirty：本次同步新产生的标记必须撤掉（否则下一轮 sync_once
        // 会把"已经退回同步前"的内容推出去——回滚就成了假动作），而同步前
        // 就已经 dirty 的任务保留标记（那是别人的待推送，不能连坐）。
        assert!(
            !store.notion_dirty_contains(&editable.id),
            "persist 出来的 dirty 标记要撤掉"
        );
        assert!(
            !store.notion_dirty_contains(&extra.id),
            "删除时 mark 出来的标记同样要撤"
        );
        assert!(
            store.notion_dirty_contains(&root.id),
            "同步前就 dirty 的任务必须保留标记"
        );

        // 磁盘：重载后同样一条都没变——内存回了、盘上没回也是半个看板。
        drop(store);
        let reloaded = TaskStore::load(cwd).expect("reload");
        for (id, title) in [
            (&editable.id, "旧标题一"),
            (&blocked.id, "旧标题二"),
            (&extra.id, "缺项"),
        ] {
            let t = reloaded.get(id).unwrap_or_else(|| panic!("{id} 必须还在"));
            assert_eq!(&t.title, title, "{id} 的标题不许被改");
            assert_eq!(
                t.parent_id.as_deref(),
                Some(root.id.as_str()),
                "{id} 的父链不许被改"
            );
        }
        assert!(reloaded.get(&root.id).is_some(), "大纲所有者本身没动");
        // 被删又被捞回来的那条：archive/ 里不许留下副本（否则同一任务两份文件）。
        assert!(
            !cwd.join(format!(".latte/tasks/archive/{}.json", extra.id))
                .exists(),
            "回滚后的任务不该还留在 archive/"
        );
        // 盘上的 dirty 标记也要同步：删掉的不能留给下一次重启复活，保留的
        // 要连盘标记一起保留（`load` 就是扫它重建内存集的）。
        assert!(
            !cwd.join(".latte/.tasks-dirty").join(&editable.id).exists(),
            "撤掉的内存标记必须连盘一起删"
        );
        assert!(
            cwd.join(".latte/.tasks-dirty").join(&root.id).exists(),
            "同步前就有的盘标记不许被顺手清掉"
        );
        assert!(!stray.exists(), "回滚要清掉残留的 <id>.json.tmp");
    }
}
