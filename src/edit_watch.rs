//! Debounced local edit watcher. Local copies are deliberately kept for recovery.
use crate::sftp::Cancellation;
use std::{
    future::Future,
    path::Path,
    time::{Duration, Instant, SystemTime},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    size: u64,
    modified: Option<SystemTime>,
}

pub async fn fingerprint(path: &Path) -> std::io::Result<Fingerprint> {
    let metadata = tokio::fs::metadata(path).await?;
    Ok(Fingerprint {
        size: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

pub async fn watch<F, Fut, E>(
    path: &Path,
    baseline: Fingerprint,
    cancel: &Cancellation,
    interval: Duration,
    debounce: Duration,
    mut upload: F,
    mut report: impl FnMut(E),
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), E>>,
{
    let mut last_uploaded = baseline;
    let mut last_failed = None;
    let mut pending: Option<(Fingerprint, Instant)> = None;
    loop {
        if cancel.run(tokio::time::sleep(interval)).await.is_err() {
            break;
        }
        let current = match cancel.run(fingerprint(path)).await {
            Ok(Ok(current)) => current,
            Ok(Err(_)) => {
                pending = None;
                continue;
            }
            Err(_) => break,
        };
        if current == last_uploaded {
            pending = None;
            last_failed = None;
            continue;
        }
        // A save can temporarily remove the path. Compare with the last upload
        // so the same changed version is reconsidered when it reappears.
        if pending.is_none_or(|(fingerprint, _)| fingerprint != current) {
            pending = Some((current, Instant::now()));
        }
        if last_failed != Some(current)
            && pending.is_some_and(|(_, when)| when.elapsed() >= debounce)
        {
            pending = None;
            // The upload observes this token itself and must finish staging cleanup.
            match upload().await {
                Ok(()) => {
                    last_uploaded = current;
                    last_failed = None;
                }
                Err(error) if !cancel.is_cancelled() => {
                    last_failed = Some(current);
                    report(error);
                }
                Err(_) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[tokio::test]
    async fn a_saved_version_is_uploaded_after_the_editor_temporarily_moves_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edit.txt");
        let swap = dir.path().join("swap.txt");
        tokio::fs::write(&path, "initial").await.unwrap();
        let baseline = fingerprint(&path).await.unwrap();
        let cancel = Cancellation::default();
        let (uploads, mut saved) = tokio::sync::mpsc::unbounded_channel();
        let watcher = tokio::spawn({
            let path = path.clone();
            let cancel = cancel.clone();
            async move {
                watch(
                    &path,
                    baseline,
                    &cancel,
                    Duration::from_millis(10),
                    Duration::from_millis(300),
                    || async {
                        uploads.send(()).unwrap();
                        Ok::<_, ()>(())
                    },
                    |_| {},
                )
                .await;
            }
        });
        tokio::fs::write(&path, "saved version").await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        tokio::fs::rename(&path, &swap).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        tokio::fs::rename(&swap, &path).await.unwrap();
        let upload = tokio::time::timeout(Duration::from_secs(2), saved.recv()).await;
        cancel.cancel();
        watcher.await.unwrap();
        assert_eq!(upload.unwrap(), Some(()));
    }

    #[tokio::test]
    async fn coalesces_saves_retries_only_after_changes_and_stops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edit.txt");
        tokio::fs::write(&path, "initial").await.unwrap();
        let initial = fingerprint(&path).await.unwrap();
        let cancel = Cancellation::default();
        let uploads = Arc::new(AtomicUsize::new(0));
        let errors = Arc::new(AtomicUsize::new(0));
        let watcher = tokio::spawn({
            let (path, cancel, uploads, errors) = (
                path.clone(),
                cancel.clone(),
                uploads.clone(),
                errors.clone(),
            );
            async move {
                watch(
                    &path,
                    initial,
                    &cancel,
                    Duration::from_millis(10),
                    Duration::from_millis(70),
                    || {
                        let uploads = uploads.clone();
                        async move {
                            uploads.fetch_add(1, Ordering::SeqCst);
                            Err(())
                        }
                    },
                    |_| {
                        errors.fetch_add(1, Ordering::SeqCst);
                    },
                )
                .await
            }
        });
        tokio::fs::write(&path, "first save").await.unwrap();
        tokio::time::sleep(Duration::from_millis(35)).await;
        tokio::fs::write(&path, "second save!").await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(uploads.load(Ordering::SeqCst), 1);
        assert_eq!(errors.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(uploads.load(Ordering::SeqCst), 1);
        tokio::fs::write(&path, "third save!!").await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(uploads.load(Ordering::SeqCst), 2);
        cancel.cancel();
        watcher.await.unwrap();
    }
}
