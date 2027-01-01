use std::io;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Continue draining even after the retained prefix fills so the child can exit.
fn drain(
    deadline: &OnceLock<Instant>,
    limit: usize,
    mut read_ready: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut chunk = [0; 8192];
    loop {
        if deadline.get().is_some_and(|end| Instant::now() >= *end) {
            bytes.extend_from_slice(b"\n[output truncated: pipe drain timed out]\n");
            return bytes;
        }
        match read_ready(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let keep = n.min(limit - bytes.len());
                bytes.extend_from_slice(&chunk[..keep]);
                truncated |= keep != n;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => break,
            Err(err) => {
                bytes.extend_from_slice(format!("\n[output truncated: {err}]\n").as_bytes());
                return bytes;
            }
        }
    }
    if truncated {
        bytes.extend_from_slice(b"\n[output truncated: capture limit reached]\n");
    }
    bytes
}

#[cfg(windows)]
pub(super) fn spawn(
    mut pipe: std::fs::File,
    deadline: std::sync::Arc<OnceLock<Instant>>,
) -> std::thread::JoinHandle<Vec<u8>> {
    use std::io::Read;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    std::thread::spawn(move || {
        drain(&deadline, 16 * 1024 * 1024, |chunk| {
            let mut available = 0;
            // SAFETY: This worker is the sole owner and reader. Peek without
            // consuming, then read at most the bytes known to be available.
            let ok = unsafe {
                PeekNamedPipe(
                    pipe.as_raw_handle(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut available,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            if available == 0 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let size = chunk.len().min(available as usize);
            pipe.read(&mut chunk[..size])
        })
    })
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn clean_eof_and_overflow_both_drain_all_bytes() {
        for limit in [10, 20_000] {
            let data = vec![b'x'; 20_000];
            let mut input = data.as_slice();
            let result = drain(&OnceLock::new(), limit, |buf| input.read(buf));
            assert!(input.is_empty());
            assert_eq!(&result[..limit], &data[..limit]);
            assert_eq!(result.len() > limit, limit < data.len());
        }
    }

    #[test]
    fn deadline_keeps_the_prefix_and_applies_to_both_pipes() {
        let deadline = OnceLock::new();
        let result = drain(&deadline, 100, |buf| {
            buf[..5].copy_from_slice(b"hello");
            deadline.set(Instant::now()).unwrap();
            Ok(5)
        });
        assert!(result.starts_with(b"hello\n[output truncated"));
        let other = drain(&deadline, 100, |_| panic!("deadline already passed"));
        assert!(other.ends_with(b"timed out]\n"));
    }

    #[cfg(windows)]
    #[test]
    fn open_writer_cannot_hold_the_reader_past_the_deadline() {
        use std::fs::File;
        use std::io::Write;
        use std::os::windows::io::FromRawHandle;
        use std::ptr::null_mut;
        use std::sync::Arc;

        use windows_sys::Win32::System::Pipes::CreatePipe;

        let (mut reader, mut writer) = (null_mut(), null_mut());
        // SAFETY: transfer both freshly created handles to independent File owners.
        let (reader, mut writer) = unsafe {
            assert_ne!(CreatePipe(&mut reader, &mut writer, null_mut(), 0), 0);
            (File::from_raw_handle(reader), File::from_raw_handle(writer))
        };
        writer.write_all(b"prefix").unwrap();
        let deadline = Arc::new(OnceLock::new());
        let worker = super::spawn(reader, deadline.clone());
        deadline
            .set(Instant::now() + Duration::from_secs(1))
            .unwrap();
        let bytes = worker.join().unwrap();
        assert!(bytes.starts_with(b"prefix\n[output truncated"));
        assert!(writer.write_all(b"closed").is_err());
    }
}
