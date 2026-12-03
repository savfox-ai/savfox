//! Read the Windows clipboard through WSL interop. The child writes PNG bytes
//! into a file owned by the caller, so no Windows temp path needs translating.
use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PROGRAMS: &[&str] = &[
    "powershell.exe",
    "pwsh.exe",
    "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe",
    "/mnt/c/Program Files/PowerShell/7/pwsh.exe",
    "pwsh",
    "powershell",
];

const READ_IMAGE: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
$image = [System.Windows.Forms.Clipboard]::GetImage()
if ($null -eq $image) { exit 3 }
$buffer = [System.IO.MemoryStream]::new()
try {
    $image.Save($buffer, [System.Drawing.Imaging.ImageFormat]::Png)
    $buffer.Position = 0
    $buffer.CopyTo([Console]::OpenStandardOutput())
} finally {
    $buffer.Dispose()
    $image.Dispose()
}
"#;

pub(super) fn capture_png(path: &Path) -> bool {
    let commands = PROGRAMS.iter().map(|program| {
        let mut cmd = Command::new(program);
        cmd.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            READ_IMAGE,
        ]);
        cmd
    });
    capture(commands, path, Duration::from_secs(3))
}

fn capture(commands: impl IntoIterator<Item = Command>, path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    for mut cmd in commands {
        if Instant::now() >= deadline {
            return false;
        }
        let Ok(file) = File::create(path) else {
            return false;
        };
        let Ok(mut child) = cmd
            .stdin(Stdio::null())
            .stdout(file)
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return true,
                Ok(Some(status)) if status.code() == Some(3) => return false,
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(
                        deadline
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(15)),
                    );
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[test]
    fn tries_available_programs_and_keeps_only_successful_output() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let commands = [
            Command::new("/nonexistent/savfox-powershell"),
            shell("printf partial; exit 1"),
            shell("printf png"),
        ];
        assert!(capture(commands, file.path(), Duration::from_secs(2)));
        assert_eq!(std::fs::read(file.path()).unwrap(), b"png");
    }

    #[test]
    fn empty_clipboard_and_timeout_stop_fallback() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for (first, timeout) in [
            (shell("exit 3"), Duration::from_secs(2)),
            (shell("exec sleep 5"), Duration::from_millis(100)),
        ] {
            let start = Instant::now();
            assert!(!capture(
                [first, shell("echo unexpected")],
                file.path(),
                timeout
            ));
            assert!(start.elapsed() < Duration::from_secs(2));
            assert!(std::fs::read(file.path()).unwrap().is_empty());
        }
    }
}
