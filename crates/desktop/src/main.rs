#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod server;
mod updates;

use std::path::PathBuf;
use std::process::Command;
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
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("SAVFOX_DESKTOP_TEST_DIR") {
        return PathBuf::from(path);
    }
    dirs::data_local_dir()
        .expect("local application data directory")
        .join("Savfox Desktop")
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
    if mode == "--background" {
        return server::background();
    }
    #[cfg(windows)]
    if mode == "--windows-service" {
        return server::dispatch();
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
    let mut profile = wry::WebContext::new(Some(data_dir().join("webview")));
    let (commands, screens) = server::controller();
    let mut view = Some(build_view(
        &window,
        &mut profile,
        proxy.clone(),
        None,
        "null",
        rollback,
    )?);
    let resume = receipt.is_some() && std::env::var_os("SAVFOX_RESUME_BACKGROUND").is_some();
    commands.send(server::Action::Launch {
        update: receipt.is_some(),
        resume,
    })?;
    let mut trusted = false;
    let mut panel = false;
    let mut last = String::new();
    let mut save_failed = false;
    let mut closing = false;
    let mut tick = Instant::now();
    let mut run = move |event: Event<'_, String>, flow: &mut ControlFlow| {
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                closing = true;
                window.set_visible(false);
                let _ = commands.send(server::Action::Close);
            }
            Event::UserEvent(message) if message == "Manage" || message == r#""Manage""# => {
                let _ = commands.send(server::Action::Refresh);
            }
            Event::UserEvent(message) if panel && message.starts_with("server:") => {
                if let Ok(action) = serde_json::from_str::<server::Action>(&message[7..]) {
                    let _ = commands.send(action);
                }
            }
            Event::UserEvent(message) if trusted && message == "Connected" => {
                if let Some(id) = receipt.take().and_then(|s| s.into_string().ok()) {
                    let _ = install::acknowledge(&id, rollback);
                }
            }
            Event::UserEvent(message) if trusted || panel => {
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
            if pending.commit().is_err() {
                let _ = Command::new(std::env::current_exe().expect("desktop executable")).spawn();
            }
            *flow = ControlFlow::Exit;
            return;
        }
        if Instant::now() >= tick {
            let next = snapshot(&updates, save_failed);
            match screens.try_recv() {
                Ok(screen) if !closing => {
                    trusted = matches!(&screen, server::Screen::Workspace(_, Some(_)));
                    panel = matches!(&screen, server::Screen::Panel(_));
                    if !trusted
                        && (!resume || !panel || rollback)
                        && let Some(id) = receipt.take().and_then(|s| s.into_string().ok())
                    {
                        let _ = install::acknowledge(&id, rollback);
                    }
                    drop(view.take());
                    view = Some(
                        build_view(
                            &window,
                            &mut profile,
                            proxy.clone(),
                            Some(screen),
                            &next,
                            rollback,
                        )
                        .expect("Cannot open Desktop view"),
                    );
                    last.clear();
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    *flow = ControlFlow::Exit;
                    return;
                }
                _ => {}
            }
            if let Some(web) = view.as_ref()
                && (trusted || panel)
                && next != last
            {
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
            tick = Instant::now() + Duration::from_millis(200);
        }
        *flow = ControlFlow::WaitUntil(tick);
    };
    events.run(move |event, _, flow| run(event, flow));
}

fn build_view(
    window: &tao::window::Window,
    profile: &mut wry::WebContext,
    proxy: tao::event_loop::EventLoopProxy<String>,
    screen: Option<server::Screen>,
    initial: &str,
    rollback: bool,
) -> Result<wry::WebView> {
    let key = Uuid::new_v4().to_string();
    let mut builder = WebViewBuilder::new_with_web_context(profile);
    match screen {
        None => builder = builder.with_html(include_str!("startup.html")),
        Some(server::Screen::Panel(state)) => {
            let state = state.replace('<', "\\u003c");
            builder = builder
                .with_html(
                    include_str!("server.html")
                        .replace("__KEY__", &key)
                        .replace("__UPDATE__", initial)
                        .replace("__STATE__", &state),
                )
                .with_navigation_handler(|url| {
                    url == "about:blank" || url.starts_with("data:text/html")
                });
        }
        Some(server::Screen::Workspace(origin, token)) => {
            let prefix = format!("{origin}/");
            let init = if let Some(token) = token {
                format!(
                    r#"if(window===top && location.origin==='{origin}'){{
                    window.savfoxDesktop=message=>window.ipc.postMessage('{key}'+message);
                    window.savfoxUpdateFailed={rollback};
                    window.savfoxDesktopToken='{token}';
                    window.savfoxUpdate=JSON.stringify({initial});
                    window.addEventListener('DOMContentLoaded',()=>window.savfoxDesktop('Status'));
                }}"#
                )
            } else {
                r#"if(window===top) addEventListener('DOMContentLoaded',()=>{
                    const b=document.createElement('button');
                    b.textContent='Savfox Desktop · Server';
                    b.style='position:fixed;right:14px;bottom:10px;z-index:2147483647';
                    b.onclick=()=>window.ipc.postMessage('Manage');
                    document.body.appendChild(b);
                })"#
                .to_owned()
            };
            builder = builder
                .with_url(&prefix)
                .with_initialization_script(init)
                .with_initialization_script(
                    r#"addEventListener('keydown',e=>{
                    if ((e.ctrlKey||e.metaKey) && e.key===','){
                        e.preventDefault();
                        window.ipc.postMessage('Manage')
                    }
                })"#,
                )
                .with_navigation_handler(move |url| url.starts_with(&prefix));
        }
    }
    let builder = builder
        .with_new_window_req_handler(|url, _| {
            if url.starts_with("https://") || url.starts_with("http://") {
                let _ = opener::open_browser(url);
            }
            wry::NewWindowResponse::Deny
        })
        .with_ipc_handler(move |request| {
            if request.body() == "Manage" {
                let _ = proxy.send_event("Manage".into());
            } else if request.body().len() < 2048
                && let Some(payload) = request.body().strip_prefix(&key)
            {
                let _ = proxy.send_event(payload.to_owned());
            }
        });
    #[cfg(target_os = "linux")]
    {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        Ok(builder.build_gtk(window.default_vbox().context("Missing GTK container")?)?)
    }
    #[cfg(not(target_os = "linux"))]
    Ok(builder.build(window)?)
}
