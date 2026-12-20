use crate::code2book::records::Draft;
use parking_lot::Mutex;
use std::path::Path;
use std::sync::Arc;

pub(super) type Active = Arc<Mutex<Draft>>;

// Live submissions and saved receipts must pass exactly the same checks.
// A complete legacy outline has no plan and follows the original gate.
pub(super) async fn advance(
    state: &mut Option<Active>,
    response: &str,
    survey: &str,
    cwd: &Path,
) -> Result<Option<String>, String> {
    if let Some(current) = state {
        let mut draft = current.lock();
        if draft.apply(response)? || draft.advance_fixed()? {
            return Ok(None);
        }
        return Ok(Some(draft.prompt(cwd)));
    }
    let Some(mut draft) = Draft::start(cwd, response, survey).map_err(|failure| failure.message)?
    else {
        return Ok(None);
    };
    if draft.advance_fixed()? {
        *state = Some(Arc::new(Mutex::new(draft)));
        return Ok(None);
    }
    draft.prepare_paths(cwd).await;
    let prompt = draft.prompt(cwd);
    *state = Some(Arc::new(Mutex::new(draft)));
    Ok(Some(prompt))
}
