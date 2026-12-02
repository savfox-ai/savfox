//! Keep process cleanup and Ctrl-C responsive when a stdout pipe stops draining.
use std::io::{self, Write};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};

pub(crate) struct OutputWriter {
    queue: mpsc::Sender<String>,
    done: oneshot::Receiver<io::Result<()>>,
}

impl OutputWriter {
    pub(crate) fn start(mut output: impl Write + Send + 'static) -> io::Result<Self> {
        let (queue, mut receiver) = mpsc::channel::<String>(8);
        let (done_tx, done) = oneshot::channel();
        std::thread::Builder::new()
            .name("exec-stdout".into())
            .spawn(move || {
                let result = (|| {
                    while let Some(batch) = receiver.blocking_recv() {
                        output.write_all(batch.as_bytes())?;
                        output.flush()?;
                    }
                    Ok(())
                })();
                let _ = done_tx.send(result);
            })?;
        Ok(Self { queue, done })
    }

    pub(crate) async fn send(
        &self,
        batch: String,
        stop: &mut watch::Receiver<bool>,
    ) -> io::Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        // Preserve cancellation events when the reader is healthy. If the queue is full, the
        // cleanup path must be able to continue even if the writer never returns.
        match self.queue.try_send(batch) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(io::ErrorKind::BrokenPipe.into()),
            Err(mpsc::error::TrySendError::Full(batch)) => tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => Ok(()),
                result = self.queue.send(batch) => result.map_err(|_| io::ErrorKind::BrokenPipe.into()),
            },
        }
    }

    pub(crate) async fn finish(self, stop: &mut watch::Receiver<bool>) -> io::Result<()> {
        drop(self.queue);
        let mut done = self.done;
        let result = tokio::select! {
            result = &mut done => result,
            _ = stop.wait_for(|stop| *stop) => {
                match tokio::time::timeout(Duration::from_millis(250), done).await {
                    Ok(result) => result,
                    Err(_) => return Ok(()),
                }
            }
        };
        result.map_err(io::Error::other)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stalled_sink_does_not_hold_cancellation_or_final_cleanup() {
        struct Stalled(std::sync::mpsc::Receiver<()>);
        impl Write for Stalled {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let _ = self.0.recv();
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (release, gate) = std::sync::mpsc::channel();
        let writer = OutputWriter::start(Stalled(gate)).unwrap();
        let (cancel, mut stop) = watch::channel(false);
        {
            let flood = async {
                for _ in 0..20 {
                    writer.send("event\n".into(), &mut stop).await.unwrap();
                }
            };
            tokio::pin!(flood);
            assert!(
                tokio::time::timeout(Duration::from_millis(20), &mut flood)
                    .await
                    .is_err()
            );
            cancel.send_replace(true);
            flood.await;
        }
        let mut stop = cancel.subscribe();
        tokio::time::timeout(Duration::from_secs(2), writer.finish(&mut stop))
            .await
            .unwrap()
            .unwrap();
        drop(release);
    }
}
