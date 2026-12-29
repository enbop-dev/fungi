use crate::execution::{Handle, Outcome};
use wasmtime::Result;

/// Run a root command under the same cancellation and join semantics as child
/// tasks. The caller owns the isolated process and supplies a stop notification.
pub async fn run(
    command: impl Future<Output = Result<()>> + Send + 'static,
    stop: impl Future<Output = ()>,
) -> Result<()> {
    let task = Handle::launch(async move { command.await.map(|()| 0) });
    let outcome = tokio::select! {
        outcome = task.wait() => outcome?,
        () = stop => {
            task.cancel();
            task.wait().await?
        }
    };
    match outcome {
        Outcome::Exited(0) => Ok(()),
        Outcome::Cancelled => {
            eprintln!("WASI service task cancelled");
            Ok(())
        }
        Outcome::Exited(code) => wasmtime::bail!("service task exited with code {code}"),
        Outcome::Failed => wasmtime::bail!("service task failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{pending, ready};

    #[tokio::test]
    async fn root_distinguishes_success_and_failure() {
        run(ready(Ok(())), pending()).await.unwrap();
        assert!(
            run(async { wasmtime::bail!("failed") }, pending())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn cancellation_joins_the_root_and_drops_its_children() -> Result<()> {
        let (started, child) = tokio::sync::oneshot::channel();
        let root = async move {
            let child = Handle::launch(pending());
            assert!(started.send(child.wait()).is_ok());
            pending().await
        };
        let (stop, signal) = tokio::sync::oneshot::channel();
        let supervision = tokio::spawn(run(root, async { signal.await.unwrap() }));
        let status = child.await.unwrap();
        stop.send(()).unwrap();
        supervision.await.unwrap()?;
        assert_eq!(status.await?, Outcome::Cancelled);
        Ok(())
    }
}
