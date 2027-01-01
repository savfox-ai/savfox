use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::os::windows::process::CommandExt;
use windows_service::{
    define_windows_service,
    service::{
        ServiceAccess, ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState,
        ServiceStatus, ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult},
    service_dispatcher,
    service_manager::{ServiceManager, ServiceManagerAccess},
};

const NAME: &str = "SavfoxGateway";
define_windows_service!(entry, run);

pub(crate) fn dispatch() -> Result<()> {
    service_dispatcher::start(NAME, entry)?;
    Ok(())
}

fn run(_: Vec<std::ffi::OsString>) {
    let (tx, rx) = mpsc::channel();
    let Ok(handle) = service_control_handler::register(NAME, move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = tx.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    }) else {
        return;
    };
    let report = |state, error| {
        let pending = matches!(
            state,
            ServiceState::StartPending | ServiceState::StopPending
        );
        handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running {
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
            } else {
                ServiceControlAccept::empty()
            },
            exit_code: ServiceExitCode::Win32(error),
            checkpoint: u32::from(pending),
            wait_hint: if pending {
                Duration::from_secs(70)
            } else {
                Duration::ZERO
            },
            process_id: None,
        })
    };
    let _ = report(ServiceState::StartPending, 0);
    let dir = machine_dir();
    let result = supervise(
        &dir,
        true,
        || {
            if rx.try_recv().is_ok() {
                let _ = report(ServiceState::StopPending, 0);
                return true;
            }
            false
        },
        || {
            report(ServiceState::Running, 0)?;
            Ok(())
        },
    );
    let _ = report(ServiceState::Stopped, if result.is_ok() { 0 } else { 1067 });
}

pub(super) fn status() -> Result<Machine> {
    let executable = std::env::current_exe()?;
    let exe = dunce::simplified(&executable);
    let root = exe.parent().context("No installation folder")?;
    let eligible = root.join("savfox-all-users").is_file()
        && root.join("service.ps1").is_file()
        && root
            == PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or_default())
                .join("Savfox Desktop");
    let empty = Machine {
        eligible,
        ..Default::default()
    };
    if !eligible {
        return Ok(empty);
    }
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let svc = match manager.open_service(
        NAME,
        ServiceAccess::QUERY_CONFIG | ServiceAccess::QUERY_STATUS,
    ) {
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => {
            return Ok(empty);
        }
        result => result?,
    };
    let config = svc.query_config()?;
    ensure!(
        config
            .executable_path
            .to_string_lossy()
            .eq_ignore_ascii_case(&format!("\"{}\" --windows-service", exe.display())),
        "Another installation owns SavfoxGateway"
    );
    Ok(Machine {
        installed: true,
        running: svc.query_status()?.current_state != ServiceState::Stopped,
        eligible,
    })
}

fn system(name: &str) -> Command {
    let mut cmd = Command::new(
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_default())
            .join("System32")
            .join(name),
    );
    cmd.creation_flags(0x08000000);
    cmd
}

pub(super) fn login(enable: bool) -> Result<()> {
    let executable = std::env::current_exe()?;
    let exe = dunce::simplified(&executable);
    let mut reg = system("reg.exe");
    reg.args([
        if enable { "add" } else { "delete" },
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
        "/v",
        "SavfoxGateway",
        "/f",
    ]);
    if enable {
        reg.args([
            "/t",
            "REG_SZ",
            "/d",
            &format!("\"{}\" --background", exe.display()),
        ]);
    }
    ensure!(reg.status()?.success(), "Cannot change login startup");
    Ok(())
}

pub(super) fn manage(action: &str, p: &Preferences) -> Result<()> {
    ensure!(matches!(action, "Install" | "Remove" | "Start" | "Stop") && status()?.eligible);
    // Pass only fixed verbs, numeric settings and the original user's SID across UAC.
    let script = format!(
        r#"
$ErrorActionPreference='Stop'
$sid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$command="& (Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'Savfox Desktop\service.ps1') {action} {} {} {} $sid"
$payload=[Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($command))
$proc=Start-Process -FilePath "$PSHOME\powershell.exe" -Verb RunAs -WindowStyle Hidden -ArgumentList "-NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand $payload" -Wait -PassThru
exit $proc.ExitCode
"#,
        p.port,
        u8::from(p.lan),
        u8::from(p.recover)
    );
    let encoded = STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    let result = system(r"WindowsPowerShell\v1.0\powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
        .status()?;
    ensure!(
        result.success(),
        "Windows service operation failed or was cancelled. Check server.log and Event Viewer."
    );
    Ok(())
}
