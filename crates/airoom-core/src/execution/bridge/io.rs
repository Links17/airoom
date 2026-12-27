use crate::execution::Failure;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

pub(super) struct Output {
    pub bytes: Vec<u8>,
    pub completed: bool,
}

pub(super) async fn exchange(
    binary: &Path,
    phase: &str,
    trace: &str,
    bytes: &[u8],
    limit: Duration,
    cancel: &CancellationToken,
) -> Result<Output, Failure> {
    const MAX: usize = 1024 * 1024;
    if !binary.is_absolute() {
        return Err(Failure::Unauthorized);
    }
    let dir = tempfile::tempdir().map_err(|_| Failure::Transient)?;
    let mut cmd = Command::new(binary);
    cmd.arg(phase)
        .arg(trace)
        .env_clear()
        .current_dir(dir.path())
        .stderr(Stdio::null())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);

    if cancel.is_cancelled() {
        return Err(Failure::Cancelled);
    }
    let mut child = cmd.spawn().map_err(|_| Failure::Transient)?;
    let fut = async {
        let mut stdin = child.stdin.take().ok_or(Failure::InvalidResponse)?;
        let stdout = child.stdout.take().ok_or(Failure::InvalidResponse)?;

        let write = async move {
            // An adapter may decline before it consumes the entire request.
            // Drain the bounded reply so we retain its typed terminal error.
            let written = stdin.write_all(bytes).await.is_ok();
            drop(stdin);
            Ok::<bool, Failure>(written)
        };
        let read = async {
            let mut out = Vec::new();
            let mut bounded = stdout.take((MAX + 1) as u64);
            bounded
                .read_to_end(&mut out)
                .await
                .map_err(|_| Failure::Transient)?;
            if out.len() > MAX {
                return Err(Failure::InvalidResponse);
            }
            Ok::<Vec<u8>, Failure>(out)
        };

        let (written, out) = tokio::try_join!(write, read)?;
        let status = child.wait().await.map_err(|_| Failure::Transient)?;
        Ok(Output {
            bytes: out,
            completed: written && status.success(),
        })
    };

    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Failure::Cancelled),
        result = timeout(limit, fut) => match result {
            Ok(r) => r,
            Err(_) => Err(Failure::Transient),
        },
    };
    if result.is_err() {
        // On timeout, reap before allowing a bounded probe retry. Dropping
        // the outer future still has kill_on_drop as a cancellation backstop.
        let _ = timeout(Duration::from_secs(1), child.kill()).await;
    }
    result
}
