//! Prebuilt code-graph symbol index.
//!
//! UI 启动和隔离 worktree 创建时预建签名索引。精确符号查询独立读取源码。
//!
//! 设计要点：
//! - **只索引定义类符号**：call/import/decl 数量爆炸且不是「地图」需要的，
//!   排除在外（工具仍可现场 ast-grep 查这些）。
//! - 扫描前记录遵循忽略规则的源码清单、文件长度和高精度修改时间。
//!   无变化时跳过重建，新增、删除或修改时使对应范围失效。
//! - **失败即降级**：没装 ast-grep 或扫描出错 → 不写索引、不报致命错，
//!   工具照常走实时 ast-grep 路径。
//!
//! 索引**不是**工具正确性的前提，只是一个加速缓存；删掉 index.json 不影
//! 响任何功能。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

/// 索引里收录的「定义类」语义 kind —— 构成一张代码地图的骨架。
/// 刻意排除 call/import/decl（数量大、非地图语义）。
const INDEXED_KINDS: &[&str] = &[
    "function",
    "method",
    "struct",
    "class",
    "type",
    "enum",
    "trait",
    "interface",
];

/// 扩展名 → ast-grep 语言名。与 `controller::code_graph_lang_from_ext`
/// 保持一致；这里复制一份是为了模块自洽、不跨模块暴露私有函数。
fn lang_from_ext(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "cpp",
        "rs" => "rust",
        "go" => "go",
        "py" | "pyi" => "python",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "java" => "java",
        _ => return None,
    })
}

/// (语言, 语义 kind) → tree-sitter 节点类型。与 controller 的
/// CODE_GRAPH_KIND_TABLE 的定义类子集保持一致。
fn node_kinds(lang: &str, kind: &str) -> &'static [&'static str] {
    match (lang, kind) {
        ("c", "function") => &["function_definition"],
        ("c", "struct") => &["struct_specifier"],
        ("c", "type") => &["type_definition"],
        ("cpp", "function") => &["function_definition"],
        ("cpp", "struct") => &["struct_specifier"],
        ("cpp", "class") => &["class_specifier"],
        ("rust", "function") => &["function_item"],
        ("rust", "struct") => &["struct_item"],
        ("rust", "enum") => &["enum_item"],
        ("rust", "trait") => &["trait_item"],
        ("go", "function") => &["function_declaration", "method_declaration"],
        ("go", "method") => &["method_declaration"],
        ("go", "type") => &["type_declaration"],
        ("go", "struct") => &["struct_type"],
        ("go", "interface") => &["interface_type"],
        ("python", "function") => &["function_definition"],
        ("python", "class") => &["class_definition"],
        ("typescript", "function") => &["function_declaration", "method_definition"],
        ("typescript", "method") => &["method_definition"],
        ("typescript", "class") => &["class_declaration"],
        ("typescript", "interface") => &["interface_declaration"],
        ("javascript", "function") => &["function_declaration", "method_definition"],
        ("javascript", "method") => &["method_definition"],
        ("javascript", "class") => &["class_declaration"],
        ("java", "function") => &["method_declaration"],
        ("java", "method") => &["method_declaration"],
        ("java", "class") => &["class_declaration"],
        ("java", "interface") => &["interface_declaration"],
        _ => &[],
    }
}

/// 一条已索引的符号。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Symbol {
    pub kind: String,
    /// 单行签名（去掉函数体、参数压平）。
    pub sig: String,
    /// 1-based 起始行号。
    pub line: u64,
    /// 1-based 结束行号（定义体的最后一行，含）。
    ///
    /// 有它才能把「查到的函数」直接变成「读得到的函数」：`read` 的行范围
    /// 选择器要的是 `start-end`，只给 start 等于让模型自己猜函数有多长。
    /// 实测事故（task_planner）：code_graph 只回 `:3935`，模型猜了
    /// `3874-3950` 去读 `code_graph_build_rule`，正好把 match 的
    /// `Some(name)` 分支切掉，它只能回一句"body 部分被截断了"然后放弃。
    ///
    /// `default` 让旧索引（v1，无此字段）还能读；为 0 时视为未知，
    /// 回退成只报起始行。索引 version 已随之升到 2，正常会自动重建。
    #[serde(default)]
    pub end_line: u64,
}

impl Symbol {
    /// 模型侧的位置锚点：知道跨度时给 `start-end`（可直接粘进 `read`），
    /// 否则退回单个起始行。
    pub fn span(&self) -> String {
        if self.end_line > self.line {
            format!("{}-{}", self.line, self.end_line)
        } else {
            self.line.to_string()
        }
    }
}

/// 单文件的索引条目。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FileEntry {
    /// 该文件的语言。
    pub lang: String,
    /// 文件 mtime（unix 秒），用于增量判断。
    pub mtime: u64,
    pub symbols: Vec<Symbol>,
}

/// 落盘的索引结构。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CodeGraphIndex {
    pub version: u32,
    /// All visible source files, including those with no definitions yet.
    #[serde(default)]
    pub manifest: Option<BTreeMap<String, (u64, u64)>>,
    /// 构建完成时间（unix 秒）。
    pub built_at: u64,
    /// 出现过的语言 → 文件数，供快速概览。
    pub lang_counts: BTreeMap<String, usize>,
    /// 相对路径 → 文件条目。
    pub files: BTreeMap<String, FileEntry>,
}

/// linked git worktree 的索引文件后缀；主仓（`.git` 是目录）返回 `None`。
///
/// 后缀取「目录名 + 规范化绝对路径的 8 位哈希」：目录名让文件一眼能对上是
/// 哪个任务，哈希保证不同路径的同名目录不撞（`worktrees/a/LAT-1` 与
/// `worktrees/b/LAT-1`）。
fn worktree_index_suffix(cwd: &Path) -> Option<String> {
    // `.git` 是文件 = linked worktree（git worktree add 写的是含 `gitdir:` 的
    // 文件）；是目录 = 主仓；都不是 = 非 git 目录，按主仓处理。
    if !cwd.join(".git").is_file() {
        return None;
    }
    let name = cwd
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("worktree")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(32)
        .collect::<String>();
    let abs = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut h: u64 = 0xcbf29ce484222325;
    for b in abs.to_string_lossy().as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    Some(format!("{name}-{:08x}", (h & 0xffff_ffff) as u32))
}

impl CodeGraphIndex {
    /// v3 includes a high-resolution source manifest.
    pub const CURRENT_VERSION: u32 = 3;

    /// 索引文件路径：`<cwd>/.latte/code_graph/index.json`。
    ///
    /// **linked worktree 例外**：任务隔离工作树里的 `.latte` 是指向主仓的软链
    /// （见 `task_worktree::TaskWorktree::link_state_dir`），会话日志/断点/配置
    /// 共用一份是**对的**，但代码图索引不能共用——隔离树里的代码是改过的，
    /// 一构建就把主仓的索引覆盖成自己树的内容，主仓与其他并行任务查到的
    /// 符号位置全是别人树里的（最后写的赢）。索引 key 是相对路径、结构上
    /// 兼容，所以这种污染不会报错，只会静默给出错的行号。
    ///
    /// 因此 linked worktree 用带后缀的独立文件（仍落在共享目录里，便于一起
    /// 清理）。判据是 `<cwd>/.git` 为**文件**——`git worktree add` 写的是一个
    /// 含 `gitdir:` 的文件，主仓那里是目录。
    pub fn path(cwd: &Path) -> PathBuf {
        let dir = cwd.join(".latte").join("code_graph");
        match worktree_index_suffix(cwd) {
            Some(sfx) => dir.join(format!("index-{sfx}.json")),
            None => dir.join("index.json"),
        }
    }

    /// 总符号数。
    pub fn symbol_count(&self) -> usize {
        self.files.values().map(|f| f.symbols.len()).sum()
    }
}

/// 把工具传入的 query `path` 归一化成「索引 key（相对仓库根）」的可比形式。
///
/// 索引里的文件 key 都是**相对仓库根**的路径（ast-grep 以 `current_dir(cwd)`
/// 运行，回传相对路径）。但模型经常传**绝对路径**（如
/// `/Users/.../repo/src/main.c`），旧实现只 `trim_start_matches("./")`，
/// 绝对路径原样带进 scope，永远匹配不上相对 key → 静默返回 0 命中，且因为
/// 「空清单也算命中」而**不会回退**到实时 ast-grep，等于 code_graph 对所有
/// 绝对路径查询完全失效。
///
/// 归一化规则：
/// - 先解析出仓库根：`cwd` 能 canonicalize 就用其绝对形态，否则用进程 cwd。
/// - `path` 若是绝对路径且落在仓库根下 → strip 掉根前缀，得到相对路径。
/// - 若绝对但不在仓库根下 → 返回 None（该 path 不属于本仓库，索引必然无它，
///   交给调用方回退实时扫描而不是谎报 0 命中）。
/// - 相对路径 → 去掉前导 `./` 与首尾 `/`。
/// - 空串或 `.` → `"."`（全仓范围）。
fn normalize_scope(cwd: &Path, path: &str) -> Option<String> {
    let p = Path::new(path);
    let rel_str = if p.is_absolute() {
        // 仓库根：优先 canonicalize（吃掉 `.`、软链、`..`），失败则退回原样。
        let root = std::fs::canonicalize(cwd)
            .or_else(|_| std::env::current_dir())
            .unwrap_or_else(|_| cwd.to_path_buf());
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        // 同样 canonicalize query path（文件可能不存在时 canonicalize 会失败，
        // 退回按字符串前缀 strip）。
        let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        match abs.strip_prefix(&root) {
            Ok(rel) => rel.to_string_lossy().to_string(),
            Err(_) => return None, // 不在仓库根下 → 让调用方回退实时扫描
        }
    } else {
        path.trim_start_matches("./").to_string()
    };
    let cleaned = rel_str.trim_start_matches("./").trim_matches('/');
    if cleaned.is_empty() {
        Some(".".to_string())
    } else {
        Some(cleaned.to_string())
    }
}

fn stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = path.metadata().ok()?;
    let time = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some((time.as_nanos().try_into().ok()?, meta.len()))
}

fn manifest(cwd: &Path, scope: &str) -> Option<BTreeMap<String, (u64, u64)>> {
    let mut files = BTreeMap::new();
    for item in ignore::Walk::new(cwd.join(scope)) {
        let item = item.ok()?;
        if !item.file_type()?.is_file() {
            continue;
        }
        let path = item.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if lang_from_ext(&ext.to_ascii_lowercase()).is_none() {
            continue;
        }
        let rel = path.strip_prefix(cwd).ok()?.to_str()?.replace('\\', "/");
        files.insert(rel, stamp(path)?);
    }
    Some(files)
}

pub(crate) fn index_is_fresh_for(cwd: &Path, idx: &CodeGraphIndex, scope: &str) -> bool {
    if idx.version != CodeGraphIndex::CURRENT_VERSION {
        return false;
    }
    let Some(known) = &idx.manifest else {
        return false;
    };
    if cwd.join(scope).is_file() {
        return idx.files.contains_key(scope)
            && known
                .get(scope)
                .is_some_and(|s| Some(*s) == stamp(&cwd.join(scope)));
    }
    let Some(current) = manifest(cwd, scope) else {
        return false;
    };
    let prefix = format!("{scope}/");
    known
        .iter()
        .filter(|(p, _)| scope == "." || scope.is_empty() || p.starts_with(&prefix))
        .eq(current.iter())
}

/// 工具 fast-path：从预建索引里查某个定义 kind 的签名清单。
///
/// 命中条件（由调用方保证）：kind 是定义类、无裸 pattern、mode=signatures。
/// 返回 `Some((lines, total))` 表示命中索引；`None` 表示索引不可用/不新鲜/
/// 该 path 无 lang 信息，调用方应回退到实时 ast-grep。
///
/// - `cwd`：进程工作目录（索引与源码相对它）。
/// - `path`：查询路径（文件或目录，`.` 表示全仓）。
/// - `kind`：定义类语义 kind。
/// - `name`：可选，按符号名子串（大小写不敏感）过滤。
/// - `max_matches` / `max_chars`：输出封顶，与工具保持一致。
pub fn query_signatures(
    cwd: &Path,
    path: &str,
    kind: &str,
    name: Option<&str>,
    max_matches: usize,
    max_chars: usize,
) -> Option<(Vec<String>, usize)> {
    // 只服务定义类 kind；call/import/decl 不进索引。
    if !INDEXED_KINDS.contains(&kind) {
        return None;
    }
    // 把 query path 归一化成索引 key（相对仓库根）的可比形式。绝对路径、
    // `./` 前缀、末尾 `/` 都在此吃掉；不在本仓库下的绝对路径返回 None，
    // 让调用方回退实时扫描而不是谎报 0 命中。
    let scope = normalize_scope(cwd, path)?;
    let idx_path = CodeGraphIndex::path(cwd);
    let idx: CodeGraphIndex =
        serde_json::from_str(&std::fs::read_to_string(idx_path).ok()?).ok()?;
    if !index_is_fresh_for(cwd, &idx, &scope) {
        return None;
    }
    let name_lc = name.map(|n| n.to_ascii_lowercase());

    // 收集命中：遍历范围内文件的目标 kind 符号。
    // 元组第 2 项是排序键（起始行），第 3 项是模型侧锚点（`start-end` 跨度）。
    let mut hits: Vec<(String, u64, String, String)> = Vec::new(); // (file, line, span, sig)
    for (rel, entry) in &idx.files {
        // 路径范围过滤：scope 是文件时精确匹配，是目录时前缀匹配。
        if scope != "."
            && !scope.is_empty()
            && !(rel == &scope || rel.starts_with(&format!("{scope}/")))
        {
            continue;
        }
        for s in &entry.symbols {
            if s.kind != kind {
                continue;
            }
            if let Some(ref nlc) = name_lc {
                if !s.sig.to_ascii_lowercase().contains(nlc.as_str()) {
                    continue;
                }
            }
            hits.push((rel.clone(), s.line, s.span(), s.sig.clone()));
        }
    }
    // 索引里该范围/kind 一个都没有：可能是索引确实没有（也可能范围不含源码）。
    // 返回空清单也算命中（避免无谓回退再冷扫一遍得到同样的空结果）。
    hits.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));

    let total = hits.len();
    let mut lines = Vec::new();
    let mut chars = 0usize;
    for (file, _line, span, sig) in hits.into_iter().take(max_matches) {
        let entry = format!("{file}:{span}: {sig}");
        if chars + entry.len() > max_chars {
            break;
        }
        chars += entry.len();
        lines.push(entry);
    }
    Some((lines, total))
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn mtime_unix(p: &Path) -> u64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// ast-grep 是否可用。
async fn ast_grep_available() -> bool {
    tokio::process::Command::new("ast-grep")
        .arg("--version")
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// 单行签名：取匹配文本的第一「行」，砍掉函数体（`{` 起）与多余空白。
/// 与工具里 `code_graph_signature_of` 的意图一致（这里做保守实现）。
fn signature_of(text: &str) -> String {
    // 有定义体（`{`）时签名到 `{` 为止（可能跨多行的参数列表）；
    // 没有 `{`（如 C 结构体前置声明、type alias）时到第一个换行为止。
    let cut = match text.find('{') {
        Some(b) => b,
        None => text.find('\n').unwrap_or(text.len()),
    };
    let head = &text[..cut];
    // 参数里的换行压平成单空格。
    let flat: String = head.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = flat.trim_end_matches([';', ':']).trim();
    trimmed.to_string()
}

/// 从签名里粗略抽符号名（用于 `name` 过滤/展示）。抽不出就返回空串。
fn name_of(sig: &str) -> String {
    // 找第一个 `(` 之前的最后一个标识符（函数/方法）；否则取最后一个词。
    let before_paren = sig.split('(').next().unwrap_or(sig);
    let ident = before_paren
        .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
        .find(|s| !s.is_empty())
        .unwrap_or("");
    ident.to_string()
}

/// ast-grep 一条 JSON 匹配里我们关心的字段。
#[derive(Deserialize)]
struct AgMatch {
    file: String,
    text: String,
    range: AgRange,
}
#[derive(Deserialize)]
struct AgRange {
    start: AgPos,
    end: AgPos,
}
#[derive(Deserialize)]
struct AgPos {
    line: u64,
}

/// 对某语言的某个 kind 跑一次 ast-grep scan，返回匹配列表。
async fn scan_kind(cwd: &Path, lang: &str, kind: &str) -> Vec<AgMatch> {
    let kinds = node_kinds(lang, kind);
    if kinds.is_empty() {
        return Vec::new();
    }
    // inline YAML 规则：单/多节点类型。
    let rule = if kinds.len() == 1 {
        format!(
            "id: cg_idx\nlanguage: {lang}\nrule:\n  kind: {}\n",
            kinds[0]
        )
    } else {
        let mut any = String::from("  any:\n");
        for k in kinds {
            any.push_str(&format!("  - kind: {k}\n"));
        }
        format!("id: cg_idx\nlanguage: {lang}\nrule:\n{any}")
    };
    let out = tokio::process::Command::new("ast-grep")
        .args(["scan", "--inline-rules", &rule, ".", "--json=compact"])
        .current_dir(cwd)
        .output()
        .await;
    let out = match out {
        Ok(o) if o.status.success() || !o.stdout.is_empty() => o,
        _ => return Vec::new(),
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    if stdout.trim().is_empty() {
        return Vec::new();
    }
    serde_json::from_str::<Vec<AgMatch>>(stdout.trim()).unwrap_or_default()
}

/// 结果：构建做了什么。
#[derive(Debug, Clone, PartialEq)]
pub enum BuildOutcome {
    /// ast-grep 不可用，跳过。
    AstGrepMissing,
    /// 仓库自上次构建后无改动，跳过重建。
    UpToDate,
    /// 完成一次（重）构建。
    Built { files: usize, symbols: usize },
}

/// 图模式对索引的有限等待结果。
///
/// `code_graph(kind=...)` 的签名查询本身可回退为实时 ast-grep，因此不应
/// 调用本 API；只有 `graph=structure|calls` 需要预建定义索引时才等待。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexReadiness {
    Ready,
    TimedOut,
    BackendUnavailable,
    Unavailable,
}

type BuildWatch = watch::Receiver<Option<BuildOutcome>>;

/// 正在构建的索引，按最终索引文件路径去重。linked worktree 的路径带后缀，
/// 所以它们天然独立；同一棵树的 UI 预热与首个图请求则共享一次扫描。
static IN_FLIGHT_BUILDS: OnceLock<Mutex<BTreeMap<PathBuf, BuildWatch>>> = OnceLock::new();

fn in_flight_builds() -> &'static Mutex<BTreeMap<PathBuf, BuildWatch>> {
    IN_FLIGHT_BUILDS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn index_is_usable(cwd: &Path) -> bool {
    std::fs::read_to_string(CodeGraphIndex::path(cwd))
        .ok()
        .and_then(|raw| serde_json::from_str::<CodeGraphIndex>(&raw).ok())
        .is_some_and(|idx| index_is_fresh_for(cwd, &idx, "."))
}

/// 启动或加入一项后台构建。此函数从不等待，适合 UI 创建 worktree 后预热。
fn start_or_join_build(cwd: &Path) -> BuildWatch {
    let index_path = CodeGraphIndex::path(cwd);
    let mut builds = in_flight_builds()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = builds.get(&index_path) {
        return existing.clone();
    }

    let (tx, rx) = watch::channel(None);
    builds.insert(index_path.clone(), rx.clone());
    drop(builds);

    let build_cwd = cwd.to_path_buf();
    tokio::spawn(async move {
        let outcome = build_or_update(&build_cwd).await;
        let _ = tx.send(Some(outcome));
        let mut builds = in_flight_builds()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        builds.remove(&index_path);
    });
    rx
}

/// 等待同一 cwd 的构建完成。UI 启动和周期刷新走此入口，确保首个图请求
/// 不会与 UI 预建对同一个索引重复扫描。
pub async fn build_or_join(cwd: &Path) -> BuildOutcome {
    let mut rx = start_or_join_build(cwd);
    if let Some(outcome) = rx.borrow().clone() {
        return outcome;
    }
    match rx.changed().await {
        Ok(()) => rx.borrow().clone().unwrap_or(BuildOutcome::AstGrepMissing),
        Err(_) => BuildOutcome::AstGrepMissing,
    }
}

/// 为一个工作目录预热索引，不阻塞会话创建和任何直接文件读取。
pub fn start_background_build(cwd: &Path) {
    if !index_is_usable(cwd) {
        let _ = start_or_join_build(cwd);
    }
}

/// 等待预建索引最多 `timeout`。仅图模式调用；超时后构建仍在后台继续。
pub async fn wait_for_index(cwd: &Path, timeout: Duration) -> IndexReadiness {
    if index_is_usable(cwd) {
        return IndexReadiness::Ready;
    }

    let mut rx = start_or_join_build(cwd);
    if let Some(outcome) = rx.borrow().clone() {
        return readiness_after_build(cwd, outcome);
    }

    match tokio::time::timeout(timeout, rx.changed()).await {
        Ok(Ok(())) => match rx.borrow().clone() {
            Some(outcome) => readiness_after_build(cwd, outcome),
            None => IndexReadiness::Unavailable,
        },
        Ok(Err(_)) => IndexReadiness::Unavailable,
        Err(_) => IndexReadiness::TimedOut,
    }
}

fn readiness_after_build(cwd: &Path, outcome: BuildOutcome) -> IndexReadiness {
    match outcome {
        BuildOutcome::AstGrepMissing => IndexReadiness::BackendUnavailable,
        BuildOutcome::Built { .. } | BuildOutcome::UpToDate if index_is_usable(cwd) => {
            IndexReadiness::Ready
        }
        BuildOutcome::Built { .. } | BuildOutcome::UpToDate => IndexReadiness::Unavailable,
    }
}

/// 图模式首次按需等待上限。保持可配置，避免大型仓库把 workflow 卡死。
pub fn graph_readiness_timeout() -> Duration {
    let millis = std::env::var("LATTE_CODE_GRAPH_READY_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .unwrap_or(5_000);
    Duration::from_millis(millis)
}

/// 构建或增量更新索引。非致命：任何异常都返回 Ok 的降级 outcome / 保底不 panic。
pub async fn build_or_update(cwd: &Path) -> BuildOutcome {
    if !ast_grep_available().await {
        return BuildOutcome::AstGrepMissing;
    }
    let index_path = CodeGraphIndex::path(cwd);
    let existing: Option<CodeGraphIndex> = std::fs::read_to_string(&index_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    // Take the manifest before scanning. Edits during the scan invalidate
    // this snapshot instead of being silently attributed to the old symbols.
    let manifest = manifest(cwd, ".");
    if manifest.is_some()
        && existing
            .as_ref()
            .is_some_and(|i| i.version == CodeGraphIndex::CURRENT_VERSION && i.manifest == manifest)
    {
        return BuildOutcome::UpToDate;
    }

    let mut files: BTreeMap<String, FileEntry> = BTreeMap::new();
    let mut lang_counts: BTreeMap<String, usize> = BTreeMap::new();

    for lang in [
        "c",
        "cpp",
        "rust",
        "go",
        "python",
        "typescript",
        "javascript",
        "java",
    ] {
        for kind in INDEXED_KINDS {
            // 该语言不支持这个 kind 时 node_kinds 为空，scan_kind 直接返回空。
            for m in scan_kind(cwd, lang, kind).await {
                // 只收该语言扩展名的文件（ast-grep 按扩展名推断语言，这里再兜一层）。
                let ext = Path::new(&m.file)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                if lang_from_ext(&ext) != Some(lang) {
                    continue;
                }
                let sig = signature_of(&m.text);
                if sig.is_empty() {
                    continue;
                }
                let entry = files.entry(m.file.clone()).or_insert_with(|| FileEntry {
                    lang: lang.to_string(),
                    mtime: mtime_unix(&cwd.join(&m.file)),
                    symbols: Vec::new(),
                });
                let _ = name_of; // 名字由 sig 现算，无需存储（保留函数供将来 name 过滤用）
                entry.symbols.push(Symbol {
                    kind: (*kind).to_string(),
                    sig,
                    line: m.range.start.line + 1, // ast-grep 0-based → 1-based
                    end_line: m.range.end.line + 1,
                });
            }
        }
    }

    // 每文件符号去重 + 按行排序（多个 kind 扫描可能重复命中同一节点）。
    for entry in files.values_mut() {
        entry
            .symbols
            .sort_by(|a, b| a.line.cmp(&b.line).then(a.sig.cmp(&b.sig)));
        entry
            .symbols
            .dedup_by(|a, b| a.line == b.line && a.sig == b.sig);
        *lang_counts.entry(entry.lang.clone()).or_insert(0) += 1;
    }

    let index = CodeGraphIndex {
        version: CodeGraphIndex::CURRENT_VERSION,
        built_at: now_unix(),
        manifest,
        lang_counts,
        files,
    };
    let n_files = index.files.len();
    let n_syms = index.symbol_count();

    // 原子落盘：按需构建后会有并发图查询；先写同目录临时文件再 rename，
    // 读者只能看到上一版完整索引或新的一版完整索引，绝不会读到半截 JSON。
    if let Some(dir) = index_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(json) = serde_json::to_string(&index) {
        let tmp_path =
            index_path.with_extension(format!("json.tmp-{}-{}", std::process::id(), now_unix()));
        if std::fs::write(&tmp_path, json).is_ok() {
            let _ = std::fs::rename(&tmp_path, &index_path);
        }
    }

    BuildOutcome::Built {
        files: n_files,
        symbols: n_syms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_strips_body_and_flattens() {
        assert_eq!(
            signature_of("int add(int a,\n        int b) {\n return a+b; }"),
            "int add(int a, int b)"
        );
        assert_eq!(signature_of("struct foo {"), "struct foo");
    }

    #[test]
    fn name_of_extracts_ident() {
        assert_eq!(name_of("int add(int a, int b)"), "add");
        assert_eq!(name_of("pub fn scan_kind"), "scan_kind");
        assert_eq!(name_of("struct foo"), "foo");
    }

    #[test]
    fn index_path_is_under_dot_latte() {
        let p = CodeGraphIndex::path(Path::new("/tmp/proj"));
        assert!(p.ends_with(".latte/code_graph/index.json"));
    }

    /// linked worktree（`.git` 是文件）必须用**独立**索引文件。
    ///
    /// 回归的是一个静默污染：任务隔离工作树的 `.latte` 软链回主仓，共用
    /// `index.json` 会让隔离树里改过的代码覆盖主仓索引——不报错，只是所有人
    /// 查到的符号行号都变成别人树里的。
    #[test]
    fn linked_worktree_gets_its_own_index_file() {
        let repo = tempfile::tempdir().unwrap();
        // 主仓：.git 是目录 → index.json
        std::fs::create_dir_all(repo.path().join(".git")).unwrap();
        let main_idx = CodeGraphIndex::path(repo.path());
        assert!(main_idx.ends_with("index.json"), "{}", main_idx.display());

        // linked worktree：.git 是文件（含 gitdir:）→ 带后缀的独立文件
        let wt = tempfile::tempdir().unwrap();
        let tree_a = wt.path().join("LAT-100");
        let tree_b = wt.path().join("LAT-101");
        for t in [&tree_a, &tree_b] {
            std::fs::create_dir_all(t).unwrap();
            std::fs::write(t.join(".git"), "gitdir: /repo/.git/worktrees/x\n").unwrap();
        }
        let a = CodeGraphIndex::path(&tree_a);
        let b = CodeGraphIndex::path(&tree_b);
        assert_ne!(a, main_idx, "隔离树不能与主仓共用索引文件");
        assert_ne!(a, b, "两棵隔离树之间也不能共用（否则并行任务互相覆盖）");
        assert!(
            a.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("index-LAT-100-"),
            "文件名应带任务目录名便于排查：{}",
            a.display()
        );
        // 同一棵树反复取路径必须稳定（否则每次都重建索引）。
        assert_eq!(a, CodeGraphIndex::path(&tree_a));
        // 仍落在共享的 code_graph 目录下，便于一起清理。
        assert!(a.parent().unwrap().ends_with(".latte/code_graph"));
    }

    /// 非 git 目录（`.git` 既不是文件也不是目录）按主仓处理。
    #[test]
    fn non_git_dir_uses_plain_index_name() {
        let dir = tempfile::tempdir().unwrap();
        assert!(CodeGraphIndex::path(dir.path()).ends_with("index.json"));
    }

    #[test]
    fn lang_from_ext_maps_c_family() {
        assert_eq!(lang_from_ext("h"), Some("c"));
        assert_eq!(lang_from_ext("rs"), Some("rust"));
        assert_eq!(lang_from_ext("md"), None);
    }

    #[test]
    fn normalize_scope_handles_relative_and_dot() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(normalize_scope(&cwd, "."), Some(".".to_string()));
        assert_eq!(normalize_scope(&cwd, ""), Some(".".to_string()));
        assert_eq!(
            normalize_scope(&cwd, "./src/lib.c"),
            Some("src/lib.c".to_string())
        );
        assert_eq!(
            normalize_scope(&cwd, "src/lib.c"),
            Some("src/lib.c".to_string())
        );
        assert_eq!(normalize_scope(&cwd, "src/"), Some("src".to_string()));
    }

    #[test]
    fn normalize_scope_strips_absolute_repo_prefix() {
        // 绝对路径落在仓库根下 → strip 成相对 key。用真实临时目录，
        // 因为 normalize_scope 会 canonicalize（需要目录真实存在）。
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.c"), "int x;\n").unwrap();
        let abs = dir.path().join("src/lib.c");
        assert_eq!(
            normalize_scope(dir.path(), abs.to_str().unwrap()),
            Some("src/lib.c".to_string()),
            "absolute path under repo root must normalize to relative key"
        );
    }

    #[test]
    fn normalize_scope_rejects_path_outside_repo() {
        // 绝对路径不在仓库根下 → None（调用方回退实时扫描，不谎报 0 命中）。
        let repo = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join("foo.c"), "int y;\n").unwrap();
        let outside = other.path().join("foo.c");
        assert_eq!(
            normalize_scope(repo.path(), outside.to_str().unwrap()),
            None,
            "absolute path outside repo root must return None"
        );
    }

    #[tokio::test]
    async fn query_signatures_matches_absolute_path() {
        // 回归测试：模型传绝对路径时也应命中预建索引（旧实现会谎报 0）。
        if !ast_grep_available().await {
            eprintln!("ast-grep not installed; skipping absolute-path query test");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/lib.c"),
            "void *do_alloc(size_t size) { return 0; }\nvoid do_free(void *p) { (void)p; }\n",
        )
        .unwrap();
        let built = build_or_update(dir.path()).await;
        assert!(matches!(built, BuildOutcome::Built { .. }), "got {built:?}");

        // 相对路径命中（基线）。
        let (rel_lines, rel_total) =
            query_signatures(dir.path(), "src/lib.c", "function", None, 200, 12_000).unwrap();
        assert_eq!(rel_total, 2, "relative path baseline: {rel_lines:?}");

        // 绝对路径必须命中同样的结果（旧实现在这里返回 total=0）。
        let abs = dir.path().join("src/lib.c");
        let (abs_lines, abs_total) = query_signatures(
            dir.path(),
            abs.to_str().unwrap(),
            "function",
            None,
            200,
            12_000,
        )
        .unwrap();
        assert_eq!(
            abs_total, 2,
            "absolute path must match same 2 functions: {abs_lines:?}"
        );
        assert!(abs_lines.iter().any(|l| l.contains("do_alloc")));
        assert!(abs_lines.iter().any(|l| l.contains("do_free")));

        // 仓库外的绝对路径 → None（回退实时扫描）。
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("z.c"), "int z(void){return 0;}\n").unwrap();
        let zabs = outside.path().join("z.c");
        assert!(
            query_signatures(
                dir.path(),
                zabs.to_str().unwrap(),
                "function",
                None,
                200,
                12_000
            )
            .is_none(),
            "path outside repo must return None so caller falls back to live scan"
        );
    }

    #[tokio::test]
    async fn build_on_tiny_c_repo_produces_index() {
        // 需要本机有 ast-grep；没有则跳过断言（CI 环境可能没装）。
        if !ast_grep_available().await {
            eprintln!("ast-grep not installed; skipping e2e index test");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.c"),
            "int add(int a, int b) { return a+b; }\nstruct point { int x; int y; };\n",
        )
        .unwrap();

        let outcome = build_or_update(dir.path()).await;
        match outcome {
            BuildOutcome::Built { files, symbols } => {
                assert!(files >= 1, "expected >=1 file, got {files}");
                assert!(
                    symbols >= 2,
                    "expected >=2 symbols (add + point), got {symbols}"
                );
            }
            other => panic!("expected Built, got {other:?}"),
        }

        // 索引落盘 + 可读回。
        let idx: CodeGraphIndex = serde_json::from_str(
            &std::fs::read_to_string(CodeGraphIndex::path(dir.path())).unwrap(),
        )
        .unwrap();
        assert_eq!(idx.version, CodeGraphIndex::CURRENT_VERSION);
        let syms: Vec<&Symbol> = idx.files.values().flat_map(|f| &f.symbols).collect();
        assert!(
            syms.iter().any(|s| s.sig.contains("add")),
            "index should contain add()"
        );

        // 第二次立即再建：无改动 → UpToDate。
        let again = build_or_update(dir.path()).await;
        assert_eq!(again, BuildOutcome::UpToDate);
    }

    /// 索引路径同样必须回**跨度**。多行函数用 `start-end`，单行定义退化成
    /// 单个行号（`start-start` 对 read 没意义，也白占 token）。
    ///
    /// 回归 task_planner 实测事故，见 [`Symbol::end_line`] 的文档。
    #[tokio::test]
    async fn query_signatures_emits_span_for_multiline_definitions() {
        if !ast_grep_available().await {
            eprintln!("ast-grep not installed; skipping span test");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // one_liner 单行；spread 跨 4 行（2-5）。
        std::fs::write(
            dir.path().join("m.c"),
            "int one_liner(void) { return 1; }\nint spread(int a,\n           int b)\n{\n    return a + b;\n}\n",
        )
        .unwrap();
        assert!(matches!(
            build_or_update(dir.path()).await,
            BuildOutcome::Built { .. }
        ));

        let (lines, total) =
            query_signatures(dir.path(), ".", "function", None, 200, 12_000).unwrap();
        assert_eq!(total, 2, "expected 2 functions: {lines:?}");

        let spread = lines
            .iter()
            .find(|l| l.contains("spread"))
            .expect(&format!("缺 spread: {lines:?}"));
        assert!(
            spread.starts_with("m.c:2-6:"),
            "跨行函数必须回 start-end 跨度，实际 {spread:?}"
        );

        let one = lines
            .iter()
            .find(|l| l.contains("one_liner"))
            .expect(&format!("缺 one_liner: {lines:?}"));
        assert!(
            one.starts_with("m.c:1:"),
            "单行定义应退化成单行号（跨度无意义），实际 {one:?}"
        );
    }

    /// 旧索引（v1，Symbol 无 `end_line`）反序列化不得报错，且退化成单行号
    /// 而不是伪造一个 `start-0` 之类的坏跨度。
    #[test]
    fn v1_symbol_without_end_line_degrades_to_start_only() {
        let s: Symbol =
            serde_json::from_str(r#"{"kind":"function","sig":"int f(void)","line":42}"#)
                .expect("v1 Symbol 必须仍能反序列化");
        assert_eq!(s.end_line, 0, "缺字段应为 0（未知）");
        assert_eq!(s.span(), "42", "跨度未知时只报起始行");

        let s2 = Symbol {
            end_line: 50,
            ..s.clone()
        };
        assert_eq!(s2.span(), "42-50");
        // end == start（单行定义）同样退化，避免 `42-42` 这种冗余。
        let s3 = Symbol { end_line: 42, ..s };
        assert_eq!(s3.span(), "42");
    }

    #[tokio::test]
    async fn query_signatures_serves_from_prebuilt_index() {
        if !ast_grep_available().await {
            eprintln!("ast-grep not installed; skipping query fast-path test");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("m.c"),
            "int add(int a, int b) { return a+b; }\nint mul(int a, int b) { return a*b; }\nstruct pt { int x; };\n",
        )
        .unwrap();
        let built = build_or_update(dir.path()).await;
        assert!(matches!(built, BuildOutcome::Built { .. }));

        // 查所有函数：应命中 add + mul。
        let (lines, total) =
            query_signatures(dir.path(), ".", "function", None, 200, 12_000).unwrap();
        assert_eq!(total, 2, "expected 2 functions, got {total}: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("add")));
        assert!(lines.iter().any(|l| l.contains("mul")));
        // 行号格式 `file:line: sig`。
        assert!(lines.iter().all(|l| l.contains("m.c:")));

        // name 过滤：只要 add。
        let (lines, total) =
            query_signatures(dir.path(), ".", "function", Some("add"), 200, 12_000).unwrap();
        assert_eq!(total, 1, "name filter should narrow to add: {lines:?}");

        // 非索引 kind（call）→ 不命中索引，返回 None（工具会回退实时扫描）。
        assert!(query_signatures(dir.path(), ".", "call", None, 200, 12_000).is_none());

        let new_file = dir.path().join("new.c");
        std::fs::write(&new_file, "int fresh(void){return 1;}").unwrap();
        assert!(query_signatures(dir.path(), ".", "function", None, 200, 12000).is_none());
        assert!(query_signatures(dir.path(), "new.c", "function", None, 200, 12000).is_none());
        std::fs::remove_file(new_file).unwrap();
        // No sleep: same-second changes must invalidate the cache too.
        std::fs::write(
            dir.path().join("m.c"),
            "int add(int a, int b) { return a+b; }\nint sub(int a, int b){return a-b;}\n",
        )
        .unwrap();
        assert!(
            query_signatures(dir.path(), ".", "function", None, 200, 12_000).is_none(),
            "stale index (file mtime > built_at) must return None"
        );
    }

    #[tokio::test]
    async fn rebuild_picks_up_code_modifications() {
        // 场景：代码被改动后再次 build_or_update，索引应反映新符号。
        if !ast_grep_available().await {
            eprintln!("ast-grep not installed; skipping modify-code test");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.c");
        std::fs::write(&file, "int one(void) { return 1; }\n").unwrap();

        // 首建：只有 one()。
        assert!(matches!(
            build_or_update(dir.path()).await,
            BuildOutcome::Built { .. }
        ));
        let (_l, total) = query_signatures(dir.path(), ".", "function", None, 200, 12_000).unwrap();
        assert_eq!(total, 1);

        // 无改动再建 → UpToDate。
        assert_eq!(build_or_update(dir.path()).await, BuildOutcome::UpToDate);

        // 修改代码：新增一个函数。等 >1s 让 mtime 明确超过 built_at。
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(
            &file,
            "int one(void){return 1;}\nint two(void){return 2;}\n",
        )
        .unwrap();

        // 改动被检测 → 重建。
        let outcome = build_or_update(dir.path()).await;
        assert!(
            matches!(outcome, BuildOutcome::Built { .. }),
            "modified file must trigger rebuild, got {outcome:?}"
        );

        // 索引反映新符号：two() 现在也在。
        let (lines, total) =
            query_signatures(dir.path(), ".", "function", None, 200, 12_000).unwrap();
        assert_eq!(
            total, 2,
            "rebuild should include the new function: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.contains("two")),
            "new symbol two() must be indexed"
        );
    }
}
