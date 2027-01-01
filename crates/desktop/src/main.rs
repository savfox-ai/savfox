#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod updates;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use updates::{Updates, install};
use uuid::Uuid;
use wry::WebViewBuilder;

fn data_dir() -> PathBuf {
    dirs::data_local_dir()
        .expect("local application data directory")
        .join("Savfox Desktop")
}

struct Gateway(Child, std::sync::mpsc::Receiver<()>);

impl Drop for Gateway {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        for _ in 0..40 {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn launch(port: u16, token: &str) -> Result<Gateway> {
    let binary = std::env::current_exe()?
        .with_file_name(format!("savfox-gateway{}", std::env::consts::EXE_SUFFIX));
    let mut cmd = Command::new(binary);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd
        .args([
            "gateway",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
        ])
        .env("SAVFOX_GATEWAY_TOKEN", token)
        .env("SAVFOX_DESKTOP_PORT", port.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("Cannot start the bundled savfox-gateway")?;
    let stdout = child.stdout.take().context("Gateway readiness pipe")?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        let ready = format!("savfox-ready {port}");
        for line in BufReader::new(stdout)
            .lines()
            .map_while(std::result::Result::ok)
        {
            if line == ready {
                let _ = tx.send(());
            }
        }
    });
    Ok(Gateway(child, rx))
}

fn snapshot(updates: &Updates, save_failed: bool) -> String {
    let status = updates.status.borrow();
    let package = status.package.as_ref();
    json!({
        "version":env!("CARGO_PKG_VERSION"), "phase":status.phase, "checked": status.checked,
        "tag":package.map(|p| &p.tag), "size":package.map(|p| p.size),
        "bytes": *updates.bytes.borrow(), "preferences":*updates.prefs.borrow(),
        "setup":package.is_some_and(|p|p.name.ends_with("-setup.exe")),
        "save_failed":save_failed
    })
    .to_string()
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next().unwrap_or_default();
    if mode == "--apply-update" {
        let tag = args.next().context("Missing release tag")?;
        return install::apply(
            tag.to_str().context("Invalid release tag")?,
            args.next().map(PathBuf::from),
            args.next().and_then(|s| s.into_string().ok()),
        );
    }
    if mode == "--check-version" {
        anyhow::ensure!(
            args.next().as_deref()
                == Some(std::ffi::OsStr::new(concat!(
                    "v",
                    env!("CARGO_PKG_VERSION")
                )))
        );
        return Ok(());
    }
    let rollback = mode == "--rolled-back";
    let mut receipt = if rollback || mode == "--updated" {
        args.next()
    } else {
        None
    };
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let runtime = tokio::runtime::Runtime::new()?;
    let _guard = runtime.enter();
    std::fs::create_dir_all(data_dir())?;
    // Reuse the origin so WebView storage (theme, language, drafts) survives restarts.
    let port_file = data_dir().join("port");
    let preferred = std::fs::read_to_string(&port_file)
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|p| *p >= 1024)
        .unwrap_or(0);
    let port = std::net::TcpListener::bind(("127.0.0.1", preferred))
        .or_else(|_| std::net::TcpListener::bind(("127.0.0.1", 0)))?
        .local_addr()?
        .port();
    std::fs::write(port_file, port.to_string())?;
    let origin = format!("http://127.0.0.1:{port}");
    let token = Uuid::new_v4().simple().to_string();
    let key = Uuid::new_v4();
    let events = EventLoopBuilder::<String>::with_user_event().build();
    let logo = image::load_from_memory(include_bytes!("../../../assets/savfox.png"))?
        .thumbnail(64, 64)
        .to_rgba8();
    let (width, height) = logo.dimensions();
    let icon = tao::window::Icon::from_rgba(logo.into_raw(), width, height)?;
    let window = WindowBuilder::new()
        .with_window_icon(Some(icon))
        .with_title("Savfox Desktop")
        .with_inner_size(tao::dpi::LogicalSize::new(1280., 840.))
        .with_min_inner_size(tao::dpi::LogicalSize::new(780., 540.))
        .build(&events)?;
    let proxy = events.create_proxy();
    let updates = Updates::start();
    let initial = snapshot(&updates, false);
    // Only the bundled top-level client receives the per-launch IPC capability.
    let init = format!(
        r#"
        if (window === top && location.origin === '{origin}') {{
            window.savfoxDesktop = message => window.ipc.postMessage('{key}' + message);
            window.savfoxUpdateFailed = {rollback};
            window.savfoxDesktopToken = '{token}';
            window.savfoxUpdate = JSON.stringify({initial});
            window.addEventListener('DOMContentLoaded', () => window.savfoxDesktop('Status'));
        }}"#
    );
    let prefix = format!("{origin}/");
    let mut profile = wry::WebContext::new(Some(data_dir().join("webview")));
    let builder = WebViewBuilder::new_with_web_context(&mut profile)
        .with_html(include_str!("startup.html"))
        .with_initialization_script(init)
        .with_navigation_handler(move |url| {
            url.starts_with(&prefix) || url == "about:blank" || url.starts_with("data:text/html")
        })
        .with_new_window_req_handler(|url, _| {
            if url.starts_with("https://") || url.starts_with("http://") {
                let _ = opener::open_browser(url);
            }
            wry::NewWindowResponse::Deny
        })
        .with_ipc_handler(move |request| {
            if request.body().len() < 512
                && let Some(payload) = request.body().strip_prefix(&key.to_string())
            {
                let _ = proxy.send_event(payload.to_owned());
            }
        });
    #[cfg(target_os = "linux")]
    let web = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().context("Missing GTK container")?)?
    };
    #[cfg(not(target_os = "linux"))]
    let web = builder.build(&window)?;
    let mut view = Some(web);
    let mut gateway = launch(port, &token).ok();
    let started = Instant::now();
    let mut loaded = false;
    let mut failed = false;
    let mut last = String::new();
    let mut save_failed = false;
    let mut tick = Instant::now();
    let failure = include_str!("startup.html").replace(
        "Starting your workspace…",
        "Gateway unavailable. Check the bundled savfox-gateway and your Savfox configuration, then restart.",
    );
    events.run(move |event, _, flow| {
        let _keep_alive = (&window, &profile);
        match event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                drop(view.take());
                drop(gateway.take());
                *flow = ControlFlow::Exit;
                return;
            }
            Event::UserEvent(message) if message == "Connected" => {
                if let Some(id) = receipt.take().and_then(|s| s.into_string().ok()) {
                    let _ = install::acknowledge(&id,rollback);
                }
            }
            Event::UserEvent(message) => {
                if let Ok(cmd) = serde_json::from_str::<updates::Command>(&message) {
                    let _ = updates.commands.try_send(cmd);
                } else if let Ok(prefs) = serde_json::from_str(&message) {
                    save_failed = updates.save(prefs).is_err();
                }
                last.clear();
                tick = Instant::now();
            }
            _ => {}
        }
        if let Ok(pending) = updates.restart.try_recv() {
            drop(view.take());
            drop(gateway.take());
            if pending.commit().is_err() {
                let _ = Command::new(std::env::current_exe().expect("desktop executable")).spawn();
            }
            *flow = ControlFlow::Exit;
            return;
        }
        if let Some(web) = view.as_ref() && Instant::now() >= tick && !failed {
            if !matches!(gateway.as_mut().map(|g|g.0.try_wait()), Some(Ok(None))) ||
                (!loaded && started.elapsed() > Duration::from_secs(90)) {
                failed = true;
                let _ = web.load_html(&failure);
                window.set_title("Savfox Desktop — Gateway unavailable");
            } else if !loaded {
                if gateway.as_ref().is_some_and(|g| g.1.try_recv().is_ok()) {
                    loaded = web.load_url(&format!("{origin}/")).is_ok();
                }
            } else {
                let next = snapshot(&updates,save_failed);
                if next != last {
                    let script = format!(
                        "window.savfoxUpdate=JSON.stringify({next});window.dispatchEvent(new Event('savfox:update'))"
                    );
                    let _ = web.evaluate_script(&script);
                    window.set_title(match updates.status.borrow().phase {
                        updates::Phase::Available => "Savfox Desktop — Update available",
                        updates::Phase::Ready => "Savfox Desktop — Update ready",
                        _ => "Savfox Desktop",
                    });
                    last = next;
                }
            }
            tick = Instant::now() + Duration::from_millis(if loaded { 300 } else { 120 });
        }
        *flow = if failed { ControlFlow::Wait } else { ControlFlow::WaitUntil(tick) };
    });
}
