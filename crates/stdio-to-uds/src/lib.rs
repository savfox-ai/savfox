#![deny(clippy::print_stdout)]

use std::io::Write;
use std::net::Shutdown;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::{io, thread};

use anyhow::{Context, anyhow};
#[cfg(windows)]
use uds_windows::UnixStream;

/// Connects to the Unix Domain Socket at `socket_path` and relays data between
/// standard input/output and the socket.
pub fn run(socket_path: &Path) -> anyhow::Result<()> {
    let mut stream = UnixStream::connect(socket_path)
        .with_context(|| format!("failed to connect to socket at {}", socket_path.display()))?;

    let mut reader = stream
        .try_clone()
        .context("failed to clone socket for reading")?;

    let stdout_session = thread::spawn(move || -> io::Result<()> {
        let stdout = io::stdout();
        let mut handle = stdout.lock();
        let result = io::copy(&mut reader, &mut handle).and_then(|_| handle.flush());
        if result.is_err() {
            let _ = reader.shutdown(Shutdown::Both);
        }
        result
    });

    let input = forward_input(&mut stream, &stdout_session);
    if input.is_err() {
        // Wake the reader even if the peer is waiting for more input.
        let _ = stream.shutdown(Shutdown::Both);
    }
    let stdout_result = stdout_session
        .join()
        .map_err(|_| anyhow!("session panicked while copying socket data to stdout"))?;
    stdout_result.context("failed to copy data from socket to stdout")?;

    input.context("failed to copy data from stdin to socket")
}

#[cfg(unix)]
fn forward_input(
    stream: &mut UnixStream,
    output: &thread::JoinHandle<io::Result<()>>,
) -> io::Result<()> {
    use std::os::fd::AsFd;

    use nix::errno::Errno;
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

    let stdin = io::stdin();
    let mut buffer = [0; 8192];
    loop {
        if output.is_finished() {
            // A peer can close just its write half and keep consuming input.
            // On macOS POLLHUP requires polling for POLLOUT on the socket.
            let mut peer = [PollFd::new(stream.as_fd(), PollFlags::POLLOUT)];
            poll(&mut peer, PollTimeout::ZERO)?;
            if peer[0]
                .revents()
                .unwrap_or_else(PollFlags::empty)
                .intersects(PollFlags::POLLHUP | PollFlags::POLLERR)
            {
                return Ok(());
            }
        }
        let mut input = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
        match poll(&mut input, 100u16) {
            Ok(0) | Err(Errno::EINTR) => continue,
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        // Read just the available bytes. A buffered reader may prefetch
        // data which would then be invisible to the next poll.
        match nix::unistd::read(&stdin, &mut buffer) {
            Ok(0) => return shutdown_write(stream),
            Ok(count) => stream.write_all(&buffer[..count])?,
            Err(Errno::EINTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(windows)]
fn forward_input(
    stream: &mut UnixStream,
    output: &thread::JoinHandle<io::Result<()>>,
) -> io::Result<()> {
    use std::io::Read;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    // Windows stdin cannot be polled with a socket. The single-use adapter
    // can exit on output EOF even if its stdin pipe remains open. The reader
    // owns no socket and exits on the next read or at process exit.
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            let mut buffer = [0; 8192];
            let result = input.read(&mut buffer);
            let done = !matches!(result, Ok(n) if n > 0);
            if tx.send((result, buffer)).is_err() || done {
                return;
            }
        }
    });
    while !output.is_finished() {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok((Ok(0), _)) => return shutdown_write(stream),
            Ok((Ok(count), buffer)) => stream.write_all(&buffer[..count])?,
            Ok((Err(error), _)) => return Err(error),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("stdin reader stopped"));
            }
        }
    }
    Ok(())
}

fn shutdown_write(stream: &UnixStream) -> io::Result<()> {
    match stream.shutdown(Shutdown::Write) {
        Err(err) if err.kind() == io::ErrorKind::NotConnected => Ok(()),
        result => result,
    }
}
