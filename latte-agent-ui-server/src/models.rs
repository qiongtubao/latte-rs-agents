//! Model catalog 管理：项目/全局双层 CRUD。
//! 持久化（任一格式都接受，详见 [`ModelsState::load_dir`]）：
//!   - 项目：`.latte/models.d/*.toml` / `*.yaml`（按厂商拆分或多 model 集中写均可）
//!   - 全局：`~/.latte/models.d/*.toml` / `*.yaml`（推荐按厂商拆分）
//!
//! 项目优先于全局：与现有 `config_layer::load` 的"项目优先"语义一致。
//! 写入策略：先写项目目录；若项目路径不可用则写全局。
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use latte_agent_core::config::{AgentConfig, ModelDef};
use latte_agent_core::model_resolver::ModelTier;
use serde::{Deserialize, Serialize};
/// `composite_key` 路径安全转换：`openai/gpt-4o` → `openai__gpt-4o.toml`。
pub fn key_to_filename(key: &str) -> String {
    let safe = key.replace(['/', '\\', ':'], "__");
    // 检查是否以 .toml 结尾（有些 key 如 "glm-5.2" 自带的 `.2` 不是扩展名）
    if safe.ends_with(".toml") {
        safe
    } else {
        format!("{safe}.toml")
    }
}

/// 原子写文件：先写同目录的 `<path>.tmp`，再 `rename` 到目标路径。
/// `rename` 在同一文件系统上是原子的，避免并发/崩溃时读到半截文件
/// —— 语义对齐 oh-my-pi `writeMCPConfigFile`（write tmp → rename）。
fn atomic_write(path: &Path, content: &str) -> Result<()> {
    // tmp 必须与目标同目录，rename 才是同一文件系统内的原子操作。
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp = PathBuf::from(tmp_os);
    std::fs::write(&tmp, content).map_err(|e| anyhow!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        // rename 失败时尽量清掉临时文件，别在目录里留垃圾。
        let _ = std::fs::remove_file(&tmp);
        anyhow!("rename {} -> {}: {e}", tmp.display(), path.display())
    })?;
    Ok(())
}

/// `openai__gpt-4o.toml` → `openai/gpt-4o`。
pub fn filename_to_key(filename: &str) -> Option<String> {
    let stem = std::path::Path::new(filename).file_stem()?.to_str()?;
    if !stem.contains("__") {
        return None;
    }
    let (provider, model) = stem.split_once("__")?;
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    Some(format!("{provider}/{model}"))
}

/// 合并后的 models catalog 状态。
///
/// 同一 `provider/name` 复合键在项目层与全局层都可能各有一份配置
/// （例如 `.latte/models.d/glm__glm-5.2.toml` 与 `~/.latte/models.d/glm__glm-5.2.toml`
/// 是**两个不同文件**，参数可以不同）。`merged` 按"项目覆盖全局"语义
/// 去重后只保留生效的那一份；`entries` 保留**全部**扫描到的文件记录
/// （含被覆盖的全局副本），供 UI 展示「磁盘上真实存在的每个 model 文件」。
#[derive(Default)]
pub struct ModelsState {
    /// `composite_key -> ModelDef`（合并后生效值）。项目优先：项目文件覆盖全局。
    pub merged: BTreeMap<String, ModelDef>,
    /// 全部扫描记录，**不去重**：`composite_key -> Vec<(source, file_path, def)>`。
    /// 同 key 多条 = 项目层与全局层各有一个文件（或被覆盖的副本）。
    /// `def` 是扫描时解析好的配置（多 model 文件里每条 model 对应
    /// 各自的 def，不能按文件重读 —— 那会取到同文件第一条）。
    pub entries: BTreeMap<String, Vec<(ModelSource, PathBuf, ModelDef)>>,
    /// 记录每个 key 来自哪个文件（项目 / 全局），用于 UI 提示。
    /// 仅保留合并后生效的那一条（与 `merged` 对齐）。
    pub sources: BTreeMap<String, ModelSource>,
    /// 记录每个 key 实际所在的文件绝对路径（disk 扫描结果）。
    /// UI 用它显示「文件位置」和定位保存目标。与 `merged` 对齐，
    /// 只含生效值；完整文件清单见 [`Self::entries`]。
    pub paths: BTreeMap<String, PathBuf>,
    /// 全局 tier 映射：`tier -> composite_key`。
    /// Per-role tier 覆盖：`role_id -> (tier -> composite_key)`。
    pub role_tiers: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSource {
    Project,
    Global,
}

impl ModelsState {
    /// 从项目目录 + 全局目录加载并合并。`load_with_global` 风格的
    /// "项目优先" 语义。
    pub fn load(project_models_dir: &Path, global_models_dir: &Path) -> Result<Self> {
        let mut state = Self::default();
        // 先加载全局（低优先级）
        if global_models_dir.is_dir() {
            Self::load_dir(global_models_dir, ModelSource::Global, &mut state)?;
        }
        // 再加载项目（高优先级，覆盖同名 key）
        if project_models_dir.is_dir() {
            Self::load_dir(project_models_dir, ModelSource::Project, &mut state)?;
        }
        Ok(state)
    }

    fn load_dir(dir: &Path, source: ModelSource, state: &mut Self) -> Result<()> {
        for entry in std::fs::read_dir(dir)
            .map_err(|e| anyhow!("read_dir {}: {e}", dir.display()))?
            .flatten()
        {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let ext = match p.extension().and_then(|s| s.to_str()) {
                Some(e) if matches!(e, "toml" | "yaml" | "yml") => e,
                _ => continue,
            };
            let content = match std::fs::read_to_string(&p) {
                Ok(c) => c,
                Err(_) => continue,
            };
            // 先尝试批量，再尝试单条；单文件可能只声明 1 个 model。
            for def in parse_models_in_file(&content, ext) {
                let key = format!("{}/{}", def.provider, def.name);
                if key.is_empty() || !key.contains('/') {
                    // composite_key 非法（provider 或 model_name 空）→ 跳过这条，
                    // 避免污染 catalog。其它同文件 model 仍会入库。
                    continue;
                }
                // 完整文件清单（不去重）：同一 key 在项目层 + 全局层
                // 各有一份文件时都保留，UI「模型管理」据此展示多条记录。
                // def 直接带上 —— 多 model 文件（`[[models]]` 数组）里
                // 每条 model 的配置不同，重读文件只会取到第一条。
                let abs = p.canonicalize().unwrap_or_else(|_| p.clone());
                state.entries.entry(key.clone()).or_default().push((
                    source,
                    abs.clone(),
                    def.clone(),
                ));
                // 合并后生效值：项目覆盖全局（与 `config_layer::load`
                // 的"项目优先"语义一致）。
                state.merged.insert(key.clone(), def);
                state.sources.insert(key.clone(), source);
                // 记录文件绝对路径，UI「文件位置」展示用。`read_dir` 返回的
                // path 在不同平台可能是相对路径，canonicalize 兜底拿绝对路径；
                // 失败时退回原值（仍可显示，只是路径可能是相对的）。
                state.paths.insert(key, abs);
            }
        }
        Ok(())
    }

    /// 列出所有 model（按 composite_key 排序）。
    pub fn list(&self) -> Vec<ModelDef> {
        self.merged.values().cloned().collect()
    }

    /// 写一个 ModelDef 到项目目录（覆盖同名文件，原子写）。
    pub fn write_project(project_models_dir: &Path, key: &str, def: &ModelDef) -> Result<PathBuf> {
        std::fs::create_dir_all(project_models_dir)
            .map_err(|e| anyhow!("mkdir {}: {e}", project_models_dir.display()))?;
        let path = project_models_dir.join(key_to_filename(key));
        let content = toml::to_string_pretty(def).map_err(|e| anyhow!("serialize {key}: {e}"))?;
        atomic_write(&path, &content)?;
        Ok(path)
    }

    /// 从项目目录删除一个 model 文件。
    pub fn delete_project(project_models_dir: &Path, key: &str) -> Result<bool> {
        let path = project_models_dir.join(key_to_filename(key));
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| anyhow!("remove {}: {e}", path.display()))?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 把 ModelDef 写回它在该层目录里**实际所在的文件**。
    ///
    /// 写入策略（修复「保存时新建 `<provider>__<id>.toml` 而不更新源文件」）：
    /// 1. 扫描 `dir`，找到包含 `key` 的文件，原地更新：
    ///    - `[[models]]` 厂商拆分文件（如 `glm.toml` 含多条 model）只替换
    ///      对应条目，**保留同文件其它 model**；
    ///    - `[models]` + `[[models.models]]` 项目 schema 文件替换
    ///      `models.models` 里的条目，tiers 等其余字段随整体序列化保留；
    ///    - flat 单 ModelDef 文件直接覆盖。
    /// 2. 该层没有任何文件包含 `key` 时，才新建 `<provider>__<id>.toml`
    ///    （flat 单条格式，与旧行为一致）。
    ///
    /// 注意：原地更新按 serde 整体重新序列化，原文件里的注释/排版会丢失，
    /// 但所有配置项（含同文件其它 model）都会保留。
    pub fn write_to_layer(dir: &Path, key: &str, def: &ModelDef) -> Result<PathBuf> {
        std::fs::create_dir_all(dir).map_err(|e| anyhow!("mkdir {}: {e}", dir.display()))?;
        if let Some(path) = Self::find_file_containing(dir, key) {
            Self::update_entry_in_file(&path, key, def)?;
            return Ok(path);
        }
        let path = dir.join(key_to_filename(key));
        let content = toml::to_string_pretty(def).map_err(|e| anyhow!("serialize {key}: {e}"))?;
        atomic_write(&path, &content)?;
        Ok(path)
    }

    /// 在 `dir` 下找到包含 `key`（`provider/name`）的 model 文件。
    /// Modify only the selected entry. A global toggle must never copy the
    /// active project's credentials or overwrite unsaved editor fields.
    pub fn set_enabled(dir: &Path, key: &str, enabled: bool) -> Result<(PathBuf, ModelDef)> {
        let path = Self::find_file_containing(dir, key)
            .ok_or_else(|| anyhow!("当前配置层未找到模型 {key}"))?;
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("toml");
        let text = std::fs::read_to_string(&path)?;
        let entries = parse_models_in_file(&text, ext);
        let mut matches = entries.iter().enumerate()
            .filter(|(_, def)| format!("{}/{}", def.provider, def.name) == key);
        let (index, original) = matches.next().ok_or_else(|| anyhow!("未找到模型 {key}"))?;
        if matches.next().is_some() {
            return Err(anyhow!("模型 {key} 重复，无法唯一定位"));
        }
        let output = if ext == "toml" {
            let mut doc = text.parse::<toml_edit::DocumentMut>()?;
            let entry = if let Some(models) = doc.get_mut("models") {
                let models = if models.is_table() {
                    models.get_mut("models").ok_or_else(|| anyhow!("缺少 models.models"))?
                } else { models };
                models.get_mut(index).and_then(toml_edit::Item::as_table_like_mut)
                    .ok_or_else(|| anyhow!("无法定位模型配置"))?
            } else {
                doc.as_table_mut() as &mut dyn toml_edit::TableLike
            };
            if let Some(toml_edit::Item::Value(toml_edit::Value::Boolean(old))) = entry.get_mut("enabled") {
                let mut value = toml_edit::Formatted::new(enabled);
                *value.decor_mut() = old.decor().clone();
                *old = value;
            } else {
                entry.insert("enabled", toml_edit::value(enabled));
            }
            doc.to_string()
        } else {
            let mut doc: serde_yaml::Value = serde_yaml::from_str(&text)?;
            let entry = if doc["models"].is_sequence() { &mut doc["models"][index] }
                else if doc["models"]["models"].is_sequence() { &mut doc["models"]["models"][index] }
                else { &mut doc };
            entry["enabled"] = serde_yaml::Value::Bool(enabled);
            serde_yaml::to_string(&doc)?
        };
        let mut def = original.clone();
        def.enabled = enabled;
        let written = parse_models_in_file(&output, ext);
        if !written.get(index).is_some_and(|m| m.provider == def.provider && m.name == def.name && m.enabled == enabled) {
            return Err(anyhow!("开关写入校验失败"));
        }
        atomic_write(&path, &output)?;
        Ok((path, def))
    }

    fn find_file_containing(dir: &Path, key: &str) -> Option<PathBuf> {
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let ext = match p.extension().and_then(|s| s.to_str()) {
                Some(e) if matches!(e, "toml" | "yaml" | "yml") => e,
                _ => continue,
            };
            let content = match std::fs::read_to_string(&p) {
                Ok(c) => c,
                Err(_) => continue,
            };
            let hit = parse_models_in_file(&content, ext)
                .iter()
                .any(|m| format!("{}/{}", m.provider, m.name) == key);
            if hit {
                return Some(p);
            }
        }
        None
    }

    /// 原地更新文件里 `key` 对应的条目，保留文件内其它内容对应的配置。
    /// 三种 schema 分别处理（与 [`parse_models_in_file`] 的解析顺序对称）。
    fn update_entry_in_file(path: &Path, key: &str, def: &ModelDef) -> Result<()> {
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("toml");
        let content =
            std::fs::read_to_string(path).map_err(|e| anyhow!("read {}: {e}", path.display()))?;
        let matches_key = |m: &ModelDef| format!("{}/{}", m.provider, m.name) == key;
        let out = match ext {
            "yaml" | "yml" => {
                if let Ok(mut doc) = serde_yaml::from_str::<ModelsFile>(&content) {
                    if !doc.models.is_empty() {
                        for m in doc.models.iter_mut().filter(|m| matches_key(m)) {
                            *m = def.clone();
                        }
                        serde_yaml::to_string(&doc)
                            .map_err(|e| anyhow!("serialize {}: {e}", path.display()))?
                    } else {
                        Self::update_entry_in_file_agent_config_yaml(&content, def, matches_key)?
                    }
                } else {
                    Self::update_entry_in_file_agent_config_yaml(&content, def, matches_key)?
                }
            }
            _ => {
                if let Ok(mut doc) = toml::from_str::<ModelsFile>(&content) {
                    if !doc.models.is_empty() {
                        for m in doc.models.iter_mut().filter(|m| matches_key(m)) {
                            *m = def.clone();
                        }
                        toml::to_string_pretty(&doc)
                            .map_err(|e| anyhow!("serialize {}: {e}", path.display()))?
                    } else {
                        Self::update_entry_in_file_agent_config_toml(&content, def, matches_key)?
                    }
                } else {
                    Self::update_entry_in_file_agent_config_toml(&content, def, matches_key)?
                }
            }
        };
        atomic_write(path, &out)
    }

    /// TOML 的 `[models]` + `[[models.models]]`（AgentConfig schema）或
    /// flat 单条格式的原地更新。
    fn update_entry_in_file_agent_config_toml(
        content: &str,
        def: &ModelDef,
        matches_key: impl Fn(&ModelDef) -> bool,
    ) -> Result<String> {
        if let Ok(mut cfg) = toml::from_str::<AgentConfig>(content) {
            if !cfg.models.models.is_empty() {
                for m in cfg.models.models.iter_mut().filter(|m| matches_key(m)) {
                    *m = def.clone();
                }
                return toml::to_string_pretty(&cfg)
                    .map_err(|e| anyhow!("serialize AgentConfig: {e}"));
            }
        }
        // flat 单 ModelDef：直接覆盖为单条。
        toml::to_string_pretty(def).map_err(|e| anyhow!("serialize ModelDef: {e}"))
    }

    /// YAML 版 [`Self::update_entry_in_file_agent_config_toml`]。
    fn update_entry_in_file_agent_config_yaml(
        content: &str,
        def: &ModelDef,
        matches_key: impl Fn(&ModelDef) -> bool,
    ) -> Result<String> {
        if let Ok(mut cfg) = serde_yaml::from_str::<AgentConfig>(content) {
            if !cfg.models.models.is_empty() {
                for m in cfg.models.models.iter_mut().filter(|m| matches_key(m)) {
                    *m = def.clone();
                }
                return serde_yaml::to_string(&cfg)
                    .map_err(|e| anyhow!("serialize AgentConfig: {e}"));
            }
        }
        serde_yaml::to_string(def).map_err(|e| anyhow!("serialize ModelDef: {e}"))
    }

    /// 写一个 ModelDef 到全局目录 `~/.latte/models.d/<provider>__<id>.toml`。
    /// 用于「保存到全局」按钮 —— 把当前 model 配置提升到全局层，
    /// 与 `GlobalConfig::load_default` 后续加载行为一致。
    pub fn write_global(global_models_dir: &Path, key: &str, def: &ModelDef) -> Result<PathBuf> {
        std::fs::create_dir_all(global_models_dir)
            .map_err(|e| anyhow!("mkdir {}: {e}", global_models_dir.display()))?;
        let path = global_models_dir.join(key_to_filename(key));
        let content =
            toml::to_string_pretty(def).map_err(|e| anyhow!("serialize {}: {}", key, e))?;
        atomic_write(&path, &content)?;
        Ok(path)
    }

    /// 全局目录路径解析（`~/.latte/models.d/`），与 `GlobalConfig::global_dir`
    /// 同源，但放在这里避免 ui-server 直接依赖 core 的 internal state。
    pub fn global_models_dir() -> PathBuf {
        latte_agent_core::config::ConfigLayer::Global
            .root_dir()
            .map(|d| d.join("models.d"))
            .unwrap_or_else(|| {
                std::env::var("HOME")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_default()
                    .join(".latte/models.d")
            })
    }
}
/// 顶层 `[[models]]` 数组的 schema。`toml::from_str::<Vec<ModelDef>>`
/// 不能直接吃这种语法（serde 报错 "expected a sequence"），必须有一个
/// 字段名 = `models` 的父 struct 来接住 `[[models]]` 这层命名。
/// 这是 `GlobalConfig::RouterStyleDoc` 的最小复刻 —— 那个 struct 是
/// private，所以这里本地定义一份（YAML 同理）。
#[derive(Debug, Default, Serialize, Deserialize)]
struct ModelsFile {
    #[serde(default)]
    models: Vec<ModelDef>,
}

/// 解析单个 model 文件内容为 model 列表（可能 0/1/N 条）。
/// 严格按 dual-schema 策略：先尝试 `ModelsFile`（`[[models]]` / 顶层
/// `models: [...]`），再回退到 `AgentConfig`（`[models]` + `[[models.models]]`），
/// 再回退到单条 `ModelDef`（legacy flat 格式 —— `write_project` 写出风格）。
/// 返回 *去重前* 的原始列表，由调用方按 `composite_key()` 入库。
pub(crate) fn parse_models_in_file(content: &str, ext: &str) -> Vec<ModelDef> {
    match ext {
        "toml" => {
            // 1. TOML `[[models]]` 数组（global vendor-split 风格）
            if let Ok(doc) = toml::from_str::<ModelsFile>(content) {
                if !doc.models.is_empty() {
                    return doc.models;
                }
            }
            // 2. TOML `[models]` + `[[models.models]]` 项目 schema
            if let Ok(cfg) = toml::from_str::<AgentConfig>(content) {
                if !cfg.models.models.is_empty() {
                    return cfg.models.models;
                }
            }
            // 3. flat 单 ModelDef（legacy write_project 格式）
            if let Ok(def) = toml::from_str::<ModelDef>(content) {
                return vec![def];
            }
            Vec::new()
        }
        "yaml" | "yml" => {
            // 1. YAML 顶层 `models: [...]`（router-style 裸 list）
            if let Ok(doc) = serde_yaml::from_str::<ModelsFile>(content) {
                if !doc.models.is_empty() {
                    return doc.models;
                }
            }
            // 2. YAML `models:` 嵌套在 AgentConfig schema 下
            if let Ok(cfg) = serde_yaml::from_str::<AgentConfig>(content) {
                if !cfg.models.models.is_empty() {
                    return cfg.models.models;
                }
            }
            // 3. flat 单 ModelDef
            if let Ok(def) = serde_yaml::from_str::<ModelDef>(content) {
                return vec![def];
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

/// 校验 ModelDef：必要字段不能为空。
pub fn validate(def: &ModelDef) -> Result<()> {
    if def.provider.is_empty() {
        return Err(anyhow!("provider is required"));
    }
    if def.name.is_empty() {
        return Err(anyhow!("id is required"));
    }
    if def.api.is_empty() {
        return Err(anyhow!("api is required (openai/anthropic)"));
    }
    if def.base_url.is_empty() {
        return Err(anyhow!("base_url is required"));
    }
    if def.context_window == 0 {
        return Err(anyhow!("context_window must be > 0"));
    }
    if def.max_tokens == 0 {
        return Err(anyhow!("max_tokens must be > 0"));
    }
    if let Some(tier) = &def.tier {
        if ModelTier::parse(tier).is_err() {
            return Err(anyhow!("invalid tier {:?} (premium/standard/budget)", tier));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_filename_round_trip() {
        assert_eq!(key_to_filename("openai/gpt-4o"), "openai__gpt-4o.toml");
        assert_eq!(
            filename_to_key("openai__gpt-4o.toml").as_deref(),
            Some("openai/gpt-4o")
        );
        // 边界
        assert_eq!(filename_to_key("plain.toml"), None);
        assert_eq!(filename_to_key("foo__.toml"), None);
        assert_eq!(filename_to_key("__bar.toml"), None);
    }

    #[test]
    fn validate_rejects_empty_provider() {
        let mut def = sample_def();
        def.provider = String::new();
        assert!(validate(&def).is_err());
    }

    #[test]
    fn validate_rejects_invalid_tier() {
        let mut def = sample_def();
        def.tier = Some("nonsense".into());
        assert!(validate(&def).is_err());
    }

    #[test]
    fn validate_accepts_valid_def() {
        assert!(validate(&sample_def()).is_ok());
    }

    #[test]
    fn write_project_round_trips_and_leaves_no_tmp() {
        let tmp = std::env::temp_dir().join(format!("latte-models-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();

        let def = sample_def();
        let path = ModelsState::write_project(&tmp, "openai/gpt-4o", &def).unwrap();
        assert_eq!(path.file_name().unwrap(), "openai__gpt-4o.toml");
        assert!(path.exists(), "final file must exist");

        // 原子写不能在目录里留下 `.tmp` 残留。
        let tmp_leftover = tmp.join("openai__gpt-4o.toml.tmp");
        assert!(!tmp_leftover.exists(), "temp file must be renamed away");

        // 内容可回读为同一个 ModelDef。
        let back = ModelsState::load(&tmp, &tmp.join("nonexistent")).unwrap();
        assert_eq!(
            back.merged.get("openai/gpt-4o").unwrap().api_key,
            def.api_key
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_merges_project_over_global() {
        let tmp = std::env::temp_dir().join(format!("latte-models-test-{}", std::process::id()));
        let proj = tmp.join("project");
        let glob = tmp.join("global");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&glob).unwrap();

        let global_def = sample_def();
        let global_path = glob.join("openai__gpt-4o.toml");
        std::fs::write(&global_path, toml::to_string_pretty(&global_def).unwrap()).unwrap();

        // 项目覆盖 api_key
        let mut project_def = sample_def();
        project_def.api_key = "project-key".into();
        let project_path = proj.join("openai__gpt-4o.toml");
        std::fs::write(&project_path, toml::to_string_pretty(&project_def).unwrap()).unwrap();

        let state = ModelsState::load(&proj, &glob).unwrap();
        let def = state.merged.get("openai/gpt-4o").unwrap();
        assert_eq!(def.api_key, "project-key");
        assert_eq!(state.sources["openai/gpt-4o"], ModelSource::Project);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 回归：用户在 ~/.latte/models.d/*.toml 下写的 `[[models]]` 数组格式
    /// （按厂商拆分，单文件多 model）必须被 UI server 识别 —— 之前
    /// `load_dir` 要求文件名带 `__` 且把每个文件当单 ModelDef 解析，
    /// 全部全局 model 在 UI 里消失（"暂无 model"）。
    #[test]
    fn load_reads_global_array_of_tables() {
        let tmp =
            std::env::temp_dir().join(format!("latte-models-global-aot-{}", std::process::id()));
        let proj = tmp.join("project");
        let glob = tmp.join("global");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&glob).unwrap();

        // 文件名不带 `__`，内容是 `[[models]]` 数组 —— 真实环境里
        // ~/.latte/models.d/deepseek.toml 就是这种格式。
        std::fs::write(
            glob.join("deepseek.toml"),
            "\
[[models]]\n\
name = \"deepseek-v4-flash\"\n\
api = \"openai\"\n\
provider = \"deepseek\"\n\
base_url = \"https://api.deepseek.com\"\n\
api_key = \"sk-global\"\n\
context_window = 1000000\n\
max_tokens = 384000\n\
\n\
[[models]]\n\
name = \"deepseek-chat\"\n\
api = \"openai\"\n\
provider = \"deepseek\"\n\
base_url = \"https://api.deepseek.com\"\n\
api_key = \"sk-global-chat\"\n\
context_window = 65536\n\
max_tokens = 8192\n\
",
        )
        .unwrap();

        let state = ModelsState::load(&proj, &glob).unwrap();

        // 两条 model 都应被发现
        let v4 = state
            .merged
            .get("deepseek/deepseek-v4-flash")
            .expect("deepseek-v4-flash must be loaded from global array-of-tables");
        assert_eq!(v4.api_key, "sk-global");
        assert_eq!(
            state.sources["deepseek/deepseek-v4-flash"],
            ModelSource::Global
        );

        let chat = state
            .merged
            .get("deepseek/deepseek-chat")
            .expect("deepseek-chat must be loaded from same file");
        assert_eq!(chat.api_key, "sk-global-chat");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 项目侧 `[[models.models]]` 嵌套在 `[models]` 下的格式（与项目根
    /// `.latte/models.toml` 一致）也要被识别 —— 之前的 scanner 不会
    /// 处理这种 schema。
    #[test]
    fn load_reads_project_models_models_array() {
        let tmp = std::env::temp_dir().join(format!("latte-models-proj-ms-{}", std::process::id()));
        let proj = tmp.join("project");
        let glob = tmp.join("global");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&glob).unwrap();

        std::fs::write(
            proj.join("shared.toml"),
            "\
[models.tiers]\n\
premium = \"anthropic/claude-opus-4-20250514\"\n\
\n\
[[models.models]]\n\
name = \"claude-opus-4-20250514\"\n\
api = \"anthropic\"\n\
provider = \"anthropic\"\n\
base_url = \"https://api.anthropic.com\"\n\
api_key = \"sk-proj\"\n\
context_window = 200000\n\
max_tokens = 8192\n\
",
        )
        .unwrap();

        let state = ModelsState::load(&proj, &glob).unwrap();
        let opus = state
            .merged
            .get("anthropic/claude-opus-4-20250514")
            .expect("opus must be loaded from project [[models.models]]");
        assert_eq!(opus.api_key, "sk-proj");
        assert_eq!(
            state.sources["anthropic/claude-opus-4-20250514"],
            ModelSource::Project
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 回归：model 来自全局 `~/.latte/models.d/glm.toml`（厂商拆分、
    /// 单文件多 model）时，「保存到全局」必须**原地更新 glm.toml 里
    /// 对应的条目**，而不是新建 `glm__glm-5.2.toml`（旧行为会把配置
    /// 写成一个新 flat 文件，源文件里的旧值继续生效，且多 model 文件
    /// 被绕过）。
    #[test]
    fn enabled_patch_round_trips_without_rewriting_siblings_or_vendor_fields() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("vendor.toml");
        let body = r#"# vendor settings
[[models]]
name = "other"
provider = "local"
api = "openai"
api_key = "fixture"
base_url = "http://localhost"
context_window = 10000
max_tokens = 123

[[models]]
model_name = "primary"
provider = "local"
api = "openai"
api_key = "fixture"
base_url = "http://localhost"
context_window = 10000
max_tokens = 123
vendor_setting = 42 # untouched
"#;
        std::fs::write(&file, body).unwrap();
        for enabled in [false, true] {
            let (_, def) = ModelsState::set_enabled(temp.path(), "local/primary", enabled).unwrap();
            assert_eq!(def.enabled, enabled);
            let text = std::fs::read_to_string(&file).unwrap();
            assert_eq!(text, format!("{body}enabled = {enabled}\n"));
            let catalog = latte_agent_core::global_config::GlobalConfig::load_file(&file).unwrap();
            assert!(catalog.models[0].enabled);
            assert_eq!(catalog.models[1].enabled, enabled);
        }
    }

    #[test]
    fn enabled_patch_handles_nested_catalog_and_flat_model() {
        for prefix in ["", "[[models.models]]\n"] {
            let temp = tempfile::tempdir().unwrap();
            let file = temp.path().join("test.toml");
            let body = toml::to_string(&sample_def()).unwrap();
            std::fs::write(&file, format!("{prefix}{body}")).unwrap();
            ModelsState::set_enabled(temp.path(), "openai/gpt-4o", false).unwrap();
            let text = std::fs::read_to_string(file).unwrap();
            assert!(!parse_models_in_file(&text, "toml")[0].enabled);
        }
    }

    #[test]
    fn write_to_layer_updates_entry_in_vendor_split_file() {
        let tmp = std::env::temp_dir().join(format!("latte-models-inplace-{}", std::process::id()));
        let glob = tmp.join("global");
        std::fs::create_dir_all(&glob).unwrap();

        std::fs::write(
            glob.join("glm.toml"),
            "\
[[models]]\n\
name = \"glm-5.2\"\n\
api = \"openai\"\n\
provider = \"glm\"\n\
base_url = \"https://open.bigmodel.cn/api/paas/v4\"\n\
api_key = \"sk-old\"\n\
context_window = 200000\n\
max_tokens = 8192\n\
\n\
[[models]]\n\
name = \"glm-4.5\"\n\
api = \"openai\"\n\
provider = \"glm\"\n\
base_url = \"https://open.bigmodel.cn/api/paas/v4\"\n\
api_key = \"sk-keep\"\n\
context_window = 131072\n\
max_tokens = 4096\n\
",
        )
        .unwrap();

        let mut def = sample_def();
        def.provider = "glm".into();
        def.name = "glm-5.2".into();
        def.api_key = "sk-new".into();

        let path = ModelsState::write_to_layer(&glob, "glm/glm-5.2", &def).unwrap();
        // 写回原文件，而不是新建 key 命名的文件。
        assert_eq!(path.file_name().unwrap(), "glm.toml");
        assert!(!glob.join("glm__glm-5.2.toml").exists());

        let state = ModelsState::load(&tmp.join("proj-none"), &glob).unwrap();
        assert_eq!(state.merged["glm/glm-5.2"].api_key, "sk-new");
        // 同文件其它 model 必须原样保留。
        assert_eq!(state.merged["glm/glm-4.5"].api_key, "sk-keep");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// `[models]` + `[[models.models]]`（AgentConfig schema）文件原地更新时，
    /// tiers 等其余配置必须随整体序列化保留。
    #[test]
    fn write_to_layer_preserves_tiers_in_agent_config_file() {
        let tmp =
            std::env::temp_dir().join(format!("latte-models-inplace-cfg-{}", std::process::id()));
        let proj = tmp.join("project");
        std::fs::create_dir_all(&proj).unwrap();

        std::fs::write(
            proj.join("shared.toml"),
            "\
[models.tiers]\n\
premium = \"openai/gpt-4o\"\n\
\n\
[[models.models]]\n\
name = \"gpt-4o\"\n\
api = \"openai\"\n\
provider = \"openai\"\n\
base_url = \"https://api.openai.com\"\n\
api_key = \"sk-old\"\n\
context_window = 128000\n\
max_tokens = 4096\n\
",
        )
        .unwrap();

        let mut def = sample_def();
        def.api_key = "sk-new".into();
        let path = ModelsState::write_to_layer(&proj, "openai/gpt-4o", &def).unwrap();
        assert_eq!(path.file_name().unwrap(), "shared.toml");

        // tiers 映射不能丢。
        let content = std::fs::read_to_string(&path).unwrap();
        let cfg: AgentConfig = toml::from_str(&content).unwrap();
        assert_eq!(
            cfg.models.tiers.as_ref().unwrap()["premium"],
            "openai/gpt-4o"
        );
        assert_eq!(cfg.models.models[0].api_key, "sk-new");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 目标层没有任何文件包含该 key 时，退回旧行为：新建
    /// `<provider>__<id>.toml` flat 单条文件。
    #[test]
    fn write_to_layer_creates_flat_file_when_key_absent() {
        let tmp =
            std::env::temp_dir().join(format!("latte-models-inplace-new-{}", std::process::id()));
        let dir = tmp.join("layer");
        let def = sample_def();
        let path = ModelsState::write_to_layer(&dir, "openai/gpt-4o", &def).unwrap();
        assert_eq!(path.file_name().unwrap(), "openai__gpt-4o.toml");
        assert!(path.exists());

        let state = ModelsState::load(&dir, &tmp.join("none")).unwrap();
        assert_eq!(state.merged["openai/gpt-4o"].api_key, "sk-test");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn sample_def() -> ModelDef {
        ModelDef {
            name: "gpt-4o".into(),
            api: "openai".into(),
            provider: "openai".into(),
            base_url: "https://api.openai.com".into(),
            api_key: "sk-test".into(),
            context_window: 128000,
            max_tokens: 4096,
            omit_max_tokens: false,
            max_tokens_field: Default::default(),
            prompt_cache: false,
            prompt_cache_key: None,
            supports_thinking: false,
            supports_vision: true,
            supports_image_generation: false,
            cost_per_million_input: Some(2.5),
            cost_per_million_output: Some(10.0),
            tier: Some("premium".into()),
            enabled: true,
            retry_policy: Default::default(),
            timeout_secs: None,
            response_headers_timeout_secs: None,
            first_event_timeout_secs: None,
            idle_timeout_secs: None,
        }
    }
}
