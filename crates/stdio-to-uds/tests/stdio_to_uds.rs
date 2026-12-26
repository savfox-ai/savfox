use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::Context;
use assert_cmd::Command;
use pretty_assertions::assert_eq;
#[cfg(windows)]
use uds_windows::UnixListener;

#[test]
fn pipes_stdin_and_stdout_through_socket() -> anyhow::Result<()> {
    let dir = tempfile::TempDir::new().context("failed to create temp dir")?;
    let socket_path = dir.path().join("socket");
    let listener = match UnixListener::bind(&socket_path) {
        Ok(listener) => listener,
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            eprintln!("skipping test: failed to bind unix socket: {err}");
            return Ok(());
        }
        Err(err) => {
            return Err(err).context("failed to bind test unix socket");
        }
    };

    let (tx, rx) = mpsc::channel();
    let server_session = thread::spawn(move || -> anyhow::Result<()> {
        let (mut connection, _) = listener
            .accept()
            .context("failed to accept test connection")?;
        let mut received = Vec::new();
        connection
            .read_to_end(&mut received)
            .context("failed to read data from client")?;
        tx.send(received)
            .map_err(|_| anyhow::anyhow!("failed to send received bytes to test session"))?;
        connection
            .write_all(b"response")
            .context("failed to write response to client")?;
        Ok(())
    });

    Command::new(savfox_utils::cargo_bin::cargo_bin("savfox-stdio-to-uds")?)
        .arg(&socket_path)
        .write_stdin("request")
        .assert()
        .success()
        .stdout("response");

    let received = rx
        .recv_timeout(Duration::from_secs(1))
        .context("server did not receive data in time")?;
    assert_eq!(received, b"request");

    let server_result = server_session
        .join()
        .map_err(|_| anyhow::anyhow!("server session panicked"))?;
    server_result.context("server failed")?;

    Ok(())
}

#[test]
fn peer_disconnect_drains_output_even_when_stdin_stays_open() -> anyhow::Result<()> {
    use std::process::Stdio;
    use std::time::Instant;

    let dir = tempfile::TempDir::new()?;
    let socket_path = dir.path().join("socket");
    let listener = UnixListener::bind(&socket_path)?;
    let mut child =
        std::process::Command::new(savfox_utils::cargo_bin::cargo_bin("savfox-stdio-to-uds")?)
            .arg(&socket_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
    let _keep_open = child.stdin.take().context("stdin pipe")?;
    let (mut socket, _) = listener.accept()?;
    socket.write_all(b"last reply")?;
    drop(socket);

    let deadline = Instant::now() + Duration::from_secs(3);
    while child.try_wait()?.is_none() {
        if Instant::now() > deadline {
            child.kill()?;
            child.wait()?;
            anyhow::bail!("adapter waited for stdin after peer disconnect");
        }
        thread::sleep(Duration::from_millis(10));
    }
    let result = child.wait_with_output()?;
    assert!(result.status.success());
    assert_eq!(result.stdout, b"last reply");
    Ok(())
}
