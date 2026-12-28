//! Timeout stops admission before the failing branch releases its permit.
//! A sibling whose speaker has already answered gets one poll to return its
//! validated output to the checkpoint writer. Never wait for another reply.
use super::StepFail;
use std::{future::Future, sync::Arc};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

pub(super) async fn run<T>(
    permits: Arc<Semaphore>,
    stop: &CancellationToken,
    drain_ready: bool,
    branch: impl Future<Output = Result<T, StepFail>>,
) -> Result<T, StepFail> {
    let _permit = tokio::select! {
        biased;
        _ = stop.cancelled() => return Err(StepFail::Cancelled),
        permit = permits.acquire_owned() => permit.map_err(|_| StepFail::Cancelled)?,
    };
    if stop.is_cancelled() {
        return Err(StepFail::Cancelled);
    }
    let result = tokio::select! {
        biased;
        // Nested workflows may launch more work when polled. Only drain
        // model branches whose dispatch boundary checks the same token.
        _ = stop.cancelled(), if !drain_ready => return Err(StepFail::Cancelled),
        result = branch => result,
        _ = stop.cancelled() => return Err(StepFail::Cancelled),
    };
    if matches!(result, Err(StepFail::TimedOut(_))) {
        stop.cancel();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::WorkflowTimeout;
    use std::task::Poll;

    #[tokio::test]
    async fn timeout_preserves_ready_replies_and_stops_pending_and_queued_branches() {
        let permits = Arc::new(Semaphore::new(3));
        let stop = CancellationToken::new();
        let (reply, result) = tokio::sync::oneshot::channel();
        let ready = run(permits.clone(), &stop, true, async {
            Ok(result.await.unwrap())
        });
        let pending = run::<()>(permits.clone(), &stop, true, std::future::pending());
        let (trigger, deadline) = tokio::sync::oneshot::channel();
        let slow = run::<()>(permits.clone(), &stop, true, async {
            deadline.await.unwrap();
            Err(StepFail::TimedOut(WorkflowTimeout {
                reason: "deadline".into(),
                can_resume: true,
                write_verification_step: None,
                step_retries: Vec::new(),
            }))
        });
        let queued = run::<()>(permits.clone(), &stop, true, async {
            panic!("queued task started after timeout")
        });
        tokio::pin!(ready, pending, slow, queued);
        assert!(futures::poll!(&mut ready).is_pending());
        assert!(futures::poll!(&mut pending).is_pending());
        assert!(futures::poll!(&mut slow).is_pending());
        assert!(futures::poll!(&mut queued).is_pending());

        // Both replies are ready. Force the deadline to be collected first.
        reply.send("peer saved").unwrap();
        trigger.send(()).unwrap();
        assert!(matches!(
            futures::poll!(&mut slow),
            Poll::Ready(Err(StepFail::TimedOut(_)))
        ));
        assert!(matches!(
            futures::poll!(&mut queued),
            Poll::Ready(Err(StepFail::Cancelled))
        ));
        assert!(matches!(
            futures::poll!(&mut ready),
            Poll::Ready(Ok("peer saved"))
        ));
        assert!(matches!(
            futures::poll!(&mut pending),
            Poll::Ready(Err(StepFail::Cancelled))
        ));
        assert_eq!(permits.available_permits(), 3);
    }
}
