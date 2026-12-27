//! Durable, validated units inside a serial step. A unit never publishes a
//! step output. Only a contiguous prefix may feed the next unit on resume.
use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Stream {
    Draft,
    Review,
    Speakers(String),
}

#[derive(Default)]
pub(super) struct Ledger(BTreeMap<Stream, Vec<BatchReceipt>>);

impl Ledger {
    pub(super) fn has_progress(&self) -> bool {
        self.0.values().any(|prefix| !prefix.is_empty())
    }

    pub(super) fn get(&self, stream: &Stream) -> &[BatchReceipt] {
        self.0.get(stream).map_or(&[], Vec::as_slice)
    }

    // A replacement truncates the persisted suffix. The original resume
    // snapshot can still supply the next independent prose edit, but only
    // after its predecessors have been accepted and its current check passes.
    // The final batch must go through the full merge, never a unit receipt.
    pub(super) fn checked_prose<T>(
        &self,
        index: usize,
        count: usize,
        digest: &[u8],
        validate: impl FnOnce(&str) -> Result<T, String>,
    ) -> Option<(&BatchReceipt, T)> {
        if index >= count.saturating_sub(1) {
            return None;
        }
        let saved = self.get(&Stream::Draft).get(index)?;
        if saved.digest != digest {
            return None;
        }
        Some((saved, validate(&saved.response).ok()?))
    }

    pub(super) fn accept(&mut self, stream: Stream, index: usize, receipt: BatchReceipt) {
        let prefix = self.0.entry(stream).or_default();
        if index <= prefix.len() {
            prefix.truncate(index);
            prefix.push(receipt);
        }
    }

    pub(super) fn finish(&mut self, step: &str) {
        self.0.remove(&Stream::Speakers(step.into()));
        if matches!(step, "draft" | "write") {
            self.0.remove(&Stream::Draft);
        }
        if matches!(step, "draft" | "review") {
            self.0.remove(&Stream::Review);
        }
    }

    pub(super) fn records<'a>(
        &'a self,
        id: &'a str,
    ) -> impl Iterator<Item = CheckpointRecord> + 'a {
        self.0.iter().flat_map(move |(stream, units)| {
            units
                .iter()
                .enumerate()
                .map(move |(index, receipt)| stream.record(id, index, receipt.clone()))
        })
    }
}

impl Stream {
    // Preserve the wire format of existing article, outline and review runs.
    pub(super) fn record(&self, id: &str, index: usize, receipt: BatchReceipt) -> CheckpointRecord {
        let wf_id = id.to_owned();
        match self {
            Self::Draft => CheckpointRecord::DraftBatch {
                wf_id,
                index,
                receipt,
            },
            Self::Review => CheckpointRecord::ReviewBatch {
                wf_id,
                index,
                receipt,
            },
            Self::Speakers(step_id) => CheckpointRecord::SpeakerBatch {
                wf_id,
                step_id: step_id.clone(),
                index,
                receipt,
            },
        }
    }
}

impl CheckpointLog {
    pub(super) fn accept_unit(
        &self,
        stream: &Stream,
        index: usize,
        receipt: BatchReceipt,
    ) -> std::io::Result<()> {
        let record = stream.record(&self.wf_id, index, receipt);
        write_checkpoint_line(&self.cwd, &self.wf_id, &record, true)
    }
}

// Save only self-contained model work. Tool results, external writes,
// and file-dependent validation require their own recovery protocols.
pub(super) struct Speakers<'a> {
    stream: Stream,
    saved: &'a [BatchReceipt],
    binding: Vec<u8>,
}

impl<'a> Speakers<'a> {
    pub(super) async fn start(
        ctx: &WorkflowRunContext,
        wf: &WorkflowDef,
        step: &WorkflowStepDef,
        roles: &[String],
        topic: &str,
        feedback: Option<&str>,
        resume: Option<&'a CheckpointState>,
    ) -> Option<Self> {
        if roles.len() < 2
            || !rework::model_branch(step)
            || step.require_plan_tasks
            || step.require_outline_against_plan
            || step.require_learn_book
            || step.require_learn_chapters
            || step.require_symbols_resolvable
            || step.require_citations_observed
            || step.patch_from.is_some()
            || step.outline_draft_from.is_some()
            || matches!(
                wf.name.as_str(),
                "learn_loop" | "book_outline" | crate::code2book::ARTICLE_WORKFLOW
            )
        {
            return None;
        }
        let mut prompts = Vec::new();
        for role in roles {
            let template = ctx.merged.roles.get(role)?;
            if step.max_tool_calls != Some(0) && !template.allowed_tools().is_empty() {
                return None;
            }
            let resolved = template.resolve(&ctx.default_params).await.ok()?;
            prompts.push((template, resolved.system_prompt));
        }
        let bytes = serde_json::to_vec(&(
            "serial-speakers-v1",
            &wf.name,
            topic,
            step,
            roles,
            feedback,
            prompts,
        ))
        .ok()?;
        let binding = ring::digest::digest(&ring::digest::SHA256, &bytes)
            .as_ref()
            .to_vec();
        let stream = Stream::Speakers(step.id.clone());
        let saved = resume.map_or(&[][..], |s| s.units.get(&stream));
        Some(Self {
            stream,
            saved,
            binding,
        })
    }

    pub(super) fn digest(&self, index: usize, prompt: &str, transcript: &str) -> Vec<u8> {
        let mut input = nested_input_digest(prompt, transcript);
        input.extend_from_slice(&self.binding);
        input.extend_from_slice(&(index as u64).to_be_bytes());
        input
    }

    pub(super) fn restore(
        &mut self,
        index: usize,
        digest: &[u8],
        step: &WorkflowStepDef,
    ) -> Option<(String, String)> {
        let accepted = self
            .saved
            .get(index)
            .filter(|item| item.digest == digest)
            .and_then(|item| serde_json::from_str::<(String, String)>(&item.response).ok())
            .filter(|(_, output)| {
                passes_mechanical_gate(step, output, "")
                    && (!step.require_verdict_json || parse_verdict_issues(output).is_ok())
                    && (!step.require_needs_split || check_plan_task_shape(output).is_ok())
            });
        if accepted.is_none() {
            self.saved = &[];
        }
        accepted
    }

    pub(super) fn save(
        &self,
        log: &CheckpointLog,
        index: usize,
        digest: Vec<u8>,
        annotations: &str,
        response: &str,
    ) -> std::io::Result<()> {
        let response = serde_json::to_string(&(annotations, response))?;
        log.accept_unit(&self.stream, index, BatchReceipt { digest, response })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recheck_independent_prose_after_replacing_a_stale_middle_batch() {
        let mut original = Ledger::default();
        let mut restored = Ledger::default();
        for index in 0..4 {
            let receipt = BatchReceipt { digest: vec![index as u8], response: index.to_string() };
            original.accept(Stream::Draft, index, receipt.clone());
            restored.accept(Stream::Draft, index, receipt);
        }
        let check = |text: &str| text.parse::<usize>().map_err(|e| e.to_string());
        assert!(original.checked_prose(1, 4, &[9], check).is_none());
        restored.accept(Stream::Draft, 1, BatchReceipt { digest: vec![9], response: "new".into() });
        assert_eq!(restored.get(&Stream::Draft).len(), 2);
        assert!(original.checked_prose(2, 4, &[2], |_| Err::<(), _>("invalid".into())).is_none());
        let (receipt, rows) = original.checked_prose(2, 4, &[2], check).unwrap();
        assert_eq!(rows, 2);
        restored.accept(Stream::Draft, 2, receipt.clone());
        assert_eq!(restored.get(&Stream::Draft).len(), 3);
        assert!(original.checked_prose(3, 4, &[3], check).is_none());
    }
}
