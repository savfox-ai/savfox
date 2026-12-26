//! Keep process cleanup and Ctrl-C responsive when a stdout pipe stops draining.
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};

pub(crate) struct OutputWriter {
    queue: mpsc::Sender<String>,
    dropped: AtomicBool,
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
        Ok(Self {
            queue,
            done,
            dropped: AtomicBool::new(false),
        })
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
                _ = stop.wait_for(|stop| *stop) => {
                    self.dropped.store(true,Ordering::Relaxed);
                    Ok(())
                },
                result = self.queue.send(batch) => result.map_err(|_| io::ErrorKind::BrokenPipe.into()),
            },
        }
    }

    /// Reserve the final batch outside the normal queue. A transiently slow pipe
    /// still gets one terminal record even if cancellation arrived at capacity.
    pub(crate) async fn finish(
        self,
        last: String,
        stop: &mut watch::Receiver<bool>,
    ) -> io::Result<()> {
        let drain = async move {
            if !last.is_empty() {
                self.queue
                    .send(last)
                    .await
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
            }
            drop(self.queue);
            self.done.await.map_err(io::Error::other)??;
            if self.dropped.into_inner() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "stdout queue full, some events were dropped during interruption",
                ));
            }
            Ok(())
        };
        tokio::pin!(drain);
        tokio::select! {
            result = &mut drain => result,
            _ = stop.wait_for(|stop| *stop) => {
                tokio::time::timeout(Duration::from_millis(250), drain).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "stdout drain timed out after 250 ms, final output may be incomplete"))?
            }
        }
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
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            writer.finish("terminal\n".into(), &mut stop),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        drop(release);
    }

    #[tokio::test]
    async fn interrupted_drop_is_reported_even_when_final_drain_succeeds() {
        let (queue, mut rx) = mpsc::channel(1);
        let (tx, done) = oneshot::channel();
        let writer = OutputWriter {
            queue,
            done,
            dropped: AtomicBool::new(false),
        };
        let (_cancel, mut stop) = watch::channel(true);
        writer.send("first".into(), &mut stop).await.unwrap();
        writer.send("skipped".into(), &mut stop).await.unwrap();
        let (result, ()) = tokio::join!(writer.finish("last".into(), &mut stop), async {
            assert_eq!(rx.recv().await.as_deref(), Some("first"));
            assert_eq!(rx.recv().await.as_deref(), Some("last"));
            tx.send(Ok(())).unwrap();
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[tokio::test]
    async fn full_pipe_drains_long_jsonl_and_one_interrupt_terminal() {
        use savfox_core::protocol::{
            AgentMessageEvent, Event, EventMsg, TurnAbortReason, TurnAbortedEvent,
        };

        use crate::event_processor::EventProcessor;
        use crate::event_processor_with_jsonl_output::EventProcessorWithJsonOutput;
        struct Slow {
            gate: Option<std::sync::mpsc::Receiver<()>>,
            output: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        }
        impl Write for Slow {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if let Some(gate) = self.gate.take() {
                    gate.recv().unwrap();
                }
                self.output.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (release, gate) = std::sync::mpsc::channel();
        let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = OutputWriter::start(Slow {
            gate: Some(gate),
            output: output.clone(),
        })
        .unwrap();
        let (cancel, mut stop) = watch::channel(false);
        let mut processor = EventProcessorWithJsonOutput::new(None);
        let message = "多行\n".repeat(8192);
        for _ in 0..9 {
            processor.process_event(Event {
                id: "turn".into(),
                msg: EventMsg::AgentMessage(AgentMessageEvent {
                    message: message.clone(),
                }),
            });
            writer
                .send(processor.take_stdout(), &mut stop)
                .await
                .unwrap();
        }
        assert_eq!(writer.queue.capacity(), 0);
        cancel.send_replace(true);
        processor.process_event(Event {
            id: "turn".into(),
            msg: EventMsg::TurnAborted(TurnAbortedEvent {
                reason: TurnAbortReason::Interrupted,
            }),
        });
        let finish = writer.finish(processor.take_stdout(), &mut stop);
        let (result, ()) = tokio::join!(finish, async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            release.send(()).unwrap();
        });
        result.unwrap();
        let bytes = output.lock().unwrap();
        let lines: Vec<serde_json::Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 10);
        for item in &lines[..9] {
            assert_eq!(item["item"]["text"], message);
        }
        assert_eq!(lines[9]["type"], "turn.failed");
    }
}
