//! Runtime global model exclusions. Keep no credentials in the cache.
//! Recheck file identities at admission so an already constructed client
//! and a separate CLI process also observe a Web save.
use crate::global_config::GlobalConfig;
use std::{collections::BTreeSet, path::PathBuf, sync::LazyLock, time::SystemTime};

#[derive(Default)]
struct Switches {
    files: Vec<(PathBuf, SystemTime, u64)>,
    disabled: BTreeSet<String>,
    known: BTreeSet<String>,
    generation: u64,
}

impl Switches {
    fn refresh(&mut self, files: Vec<PathBuf>) -> crate::error::AgentResult<()> {
        let mut stamp = Vec::with_capacity(files.len());
        for path in files {
            let metadata = path.metadata()?;
            stamp.push((path, metadata.modified()?, metadata.len()));
        }
        if self.files == stamp {
            return Ok(());
        }
        let mut disabled = BTreeSet::new();
        let mut known = BTreeSet::new();
        for (path, _, _) in &stamp {
            for model in GlobalConfig::load_file(path)?.models {
                known.insert(format!("{}/{}", model.provider, model.name));
                if !model.enabled {
                    disabled.insert(format!("{}/{}", model.provider, model.name));
                }
            }
        }
        if self.disabled != disabled {
            self.generation = self.generation.wrapping_add(1);
            self.disabled = disabled;
        }
        self.known = known;
        self.files = stamp;
        Ok(())
    }
}

fn current<T>(read: impl FnOnce(&Switches) -> T) -> T {
    static CACHE: LazyLock<parking_lot::Mutex<Switches>> = LazyLock::new(Default::default);
    let mut state = CACHE.lock();
    // A partially edited file must not erase the last valid exclusions.
    if let Err(e) = GlobalConfig::model_files().and_then(|files| state.refresh(files)) {
        tracing::warn!("刷新全局模型开关失败，保留上次状态：{e}");
    }
    read(&state)
}

pub(crate) fn disabled(provider: &str, name: &str) -> bool {
    current(|s| s.disabled.contains(&format!("{provider}/{name}")))
}

pub(crate) fn generation() -> u64 {
    current(|s| s.generation)
}

pub(crate) fn enabled_for(def: &crate::config::ModelDef, global_only: bool) -> bool {
    let key = format!("{}/{}", def.provider, def.name);
    current(|s| !s.disabled.contains(&key) && (def.enabled || (global_only && s.known.contains(&key))))
}
