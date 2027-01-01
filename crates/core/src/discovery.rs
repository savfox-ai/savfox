//! Bound both queueing and blocking filesystem work. The worker keeps its permit
//! after a timeout because an OS filesystem operation cannot be interrupted.
use std::io;
use std::path::Path;
use std::time::Duration;

use tokio::sync::Semaphore;

pub(crate) async fn bounded<T: Send + 'static>(
    slots: &'static Semaphore,
    timeout: Duration,
    path: &Path,
    work: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    tokio::time::timeout(timeout, async move {
        let permit = slots.acquire().await.map_err(io::Error::other)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(io::Error::other)
    })
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "Discovery timed out after {timeout:?} at {}",
                path.display()
            ),
        )
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn skill_discovery_timeout_keeps_worker_slots_bounded() {
        static SLOTS: Semaphore = Semaphore::const_new(1);
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let (started, ready) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(bounded(
            &SLOTS,
            Duration::from_millis(150),
            Path::new("slow"),
            move || {
                let _ = started.send(());
                let _ = blocked.recv_timeout(Duration::from_secs(5));
            },
        ));
        ready.await.unwrap();
        assert_eq!(
            worker.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(SLOTS.available_permits(), 0);
        let queued = bounded(&SLOTS, Duration::from_millis(10), Path::new("queued"), || 1).await;
        assert_eq!(queued.unwrap_err().kind(), io::ErrorKind::TimedOut);
        release.send(()).unwrap();
        assert_eq!(
            bounded(&SLOTS, Duration::from_secs(2), Path::new("ok"), || 2)
                .await
                .unwrap(),
            2
        );
    }
}
