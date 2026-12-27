//! Look ahead on the pinned index without adding future lessons to the
//! current writing DAG. Continuation always replays the original sources.
use super::*;

// A rolling window bounds discovery cost, not the number of books.
// Every published volume opens another window.
const LOOKAHEAD: usize = 3;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::code2book::planning) struct Preview {
    volumes: Vec<PlannedVolume>,
    stop: Stop,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PlannedVolume {
    number: usize,
    articles: usize,
    // Preserve admission order. The opening reference belongs to a prior volume.
    symbols: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stop {
    QueueEmpty,
    StoresOnly,
    NoResult,
    Unverified,
    WindowFull,
}

impl Preview {
    pub(in crate::code2book::planning) fn has_next(&self) -> bool {
        !self.volumes.is_empty()
    }

    pub(in crate::code2book::planning) fn describe(&self, out: &mut String) {
        for v in &self.volumes {
            let _ = write!(
                out,
                "\n>\n> 预排第 {} 卷，共 {} 篇（含 1 篇衔接），新增函数为 `{}`。",
                v.number,
                v.articles,
                v.symbols.join("`、`")
            );
        }
        out.push_str(match self.stop {
            Stop::QueueEmpty => "预排后已定位的待展开队列为空。",
            Stop::StoresOnly => "预排后仅余指针写入，无法独立成卷。",
            Stop::NoResult => "剩余候选无法组成有返回结果的完整续卷。",
            Stop::Unverified => "后续源码无法核验，已停止预排。",
            Stop::WindowFull => "仍有待展开函数，续卷时继续预排。",
        });
    }
}

pub(in crate::code2book::planning) fn preview(
    route: &mut Route,
    nodes: &[Node],
    by_name: &BTreeMap<&str, Vec<usize>>,
    sources: &mut index::Sources<'_>,
) -> Option<Preview> {
    if route.skipped_files != 0
        || route.operation.is_empty()
        || route.pending_definitions.iter().all(|p| p.state_only)
    {
        return None;
    }
    let mut next = Route {
        operation: route.operation.clone(),
        deferred_calls: route.deferred_calls.clone(),
        pending_definitions: route.pending_definitions.clone(),
        volume: route.volume.clone(),
        frontier_policy: route.frontier_policy,
        layouts: std::mem::take(&mut route.layouts),
        ancestors: std::mem::take(&mut route.ancestors),
        ..Route::default()
    };
    let mut volumes = Vec::new();
    let stop = loop {
        if next.pending_definitions.is_empty() {
            break Stop::QueueEmpty;
        }
        if next.pending_definitions.iter().all(|p| p.state_only) {
            break Stop::StoresOnly;
        }
        if volumes.len() >= LOOKAHEAD {
            break Stop::WindowFull;
        }
        let number = next.volume.as_ref().map_or(2, |v| v.number + 1);
        // Temporary keys only qualify ancestor references. Never publish
        // synthetic workflow IDs or make preview rows an input to replay.
        roll_volume(&mut next, format!("preview-{number}"), number);
        // A failure in a speculative volume must not invalidate this one.
        if expand(&mut next, nodes, by_name, sources, &mut BTreeSet::new()).is_err() {
            break Stop::Unverified;
        }
        if !next.operation.iter().any(Lesson::has_result) {
            break Stop::NoResult;
        }
        let mut symbols: Vec<_> = next
            .operation
            .iter()
            .skip(1)
            .map(|l| l.source.symbol.clone())
            .collect();
        symbols.dedup();
        volumes.push(PlannedVolume {
            number,
            articles: next.operation.len(),
            symbols,
        });
    };
    Some(Preview { volumes, stop })
}
