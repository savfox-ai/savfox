//! Device-local controls. These never go through gateway RPC or server configuration.
use glory::prelude::*;
use serde_json::{Value, json};

use super::common::*;
use crate::ui::{self, AppContext};

#[cfg(target_arch = "wasm32")]
fn snapshot() -> Option<Value> {
    let raw = js_sys::Reflect::get(&web_sys::window()?.into(), &"savfoxUpdate".into())
        .ok()?
        .as_string()?;
    let mut status: Value = serde_json::from_str(&raw).ok()?;
    status["previous_failure"] = json!(
        js_sys::Reflect::get(&web_sys::window()?.into(), &"savfoxUpdateFailed".into())
            .ok()?
            .as_bool()
    );
    Some(status)
}

pub(crate) fn available() -> bool {
    #[cfg(target_arch = "wasm32")]
    return snapshot().is_some();
    #[cfg(not(target_arch = "wasm32"))]
    false
}

pub(crate) fn watch_connection(ctx: &AppContext) {
    #[cfg(target_arch = "wasm32")]
    if available() {
        let connected = ctx.connected;
        ctx.scope.effect(move || {
            if connected.get() {
                send(json!("Connected"));
            }
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = ctx;
}

pub(crate) fn manage() {
    send(json!("Manage"));
}

fn send(value: Value) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        if let Some(window) = web_sys::window()
            && let Ok(callback) = js_sys::Reflect::get(&window, &"savfoxDesktop".into())
            && let Some(callback) = callback.dyn_ref::<js_sys::Function>()
        {
            let payload = if value == "Connected" {
                "Connected".to_owned()
            } else {
                value.to_string()
            };
            let _ = callback.call1(&window, &payload.into());
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = value;
}

fn observe(ctx: &AppContext) -> Cage<Value> {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::{JsCast, closure::Closure};
        let state = ctx.scope.cage(snapshot().unwrap_or_default());
        if let Some(window) = web_sys::window() {
            let listener = Closure::wrap(Box::new(move || {
                if let Some(next) = snapshot() {
                    ui::set(state, next);
                }
            }) as Box<dyn FnMut()>);
            let _ = window.add_event_listener_with_callback(
                "savfox:update",
                listener.as_ref().unchecked_ref(),
            );
            let _ = ctx.scope.on_cleanup(move || {
                let _ = window.remove_event_listener_with_callback(
                    "savfox:update",
                    listener.as_ref().unchecked_ref(),
                );
            });
        }
        state
    }
    #[cfg(not(target_arch = "wasm32"))]
    ctx.scope.cage(Value::Null)
}

pub(super) fn render(ctx: &AppContext) -> Box<dyn Widget> {
    let zh = ctx.locale.get_untracked() == crate::i18n::Locale::ZhCn;
    let tr = move |en: &'static str, cn: &'static str| if zh { cn } else { en };
    let state = observe(ctx);
    let initial = state.get_untracked();
    let prefs = &initial["preferences"];
    let hours = ctx.scope.cage(prefs["hours"].to_string());
    let parallel = ctx.scope.cage(prefs["parallel"].to_string());
    let automatic = ctx.scope.cage(prefs["automatic_download"] == true);
    let mut saved = prefs.clone();
    ctx.scope.effect(move || {
        let next = json!({"hours":hours.get().parse::<u16>().unwrap_or(24),
            "parallel":parallel.get().parse::<u8>().unwrap_or(5),"automatic_download":automatic.get()});
        if saved != next {
            send(next.clone());
            saved = next;
        }
    });
    let phase = state.map(|s| s["phase"].as_str().unwrap_or("").to_owned());
    let label = ctx.scope.bond(move || {
        let p = phase.get();
        match p.as_str() {
            "Checking" => tr("Checking for updates…", "正在检查更新…"),
            "Current" => tr("You’re up to date", "已是最新版本"),
            "Unpublished" => tr("No stable release published yet", "暂未发布稳定版"),
            "Available" => tr("New version available", "发现新版本"),
            "Downloading" => tr("Downloading and verifying…", "正在下载并校验…"),
            "Ready" if state.with(|s|s["setup"]==true) => tr(
                "Update verified. Save your work. Windows may ask for administrator approval during restart.",
                "更新包已通过校验。请保存工作，重启时 Windows 可能要求管理员确认。",
            ),
            "Ready" => tr(
                "Update verified. Save your work before restarting.",
                "更新包已通过校验。重启前请保存工作。",
            ),
            "Installing" => tr("Preparing update…", "正在校验并准备重启…"),
            "CheckFailed" => tr(
                "Could not check GitHub Releases. Check your connection and platform package.",
                "检查失败，请确认网络连接及 GitHub 是否已发布此平台的桌面包。",
            ),
            "DownloadFailed" => tr(
                "Download or verification failed. Please retry.",
                "下载或校验失败，请重试。",
            ),
            "InstallFailed" => tr(
                "Update preparation failed. Check free space and permissions, then retry.",
                "更新准备失败，请检查磁盘空间和安装目录权限后重试。",
            ),
            _ => tr("Stable channel", "稳定版频道"),
        }
        .to_owned()
    });
    let detail = state.map(move |s| {
        let mut info = format!(
            "Savfox Desktop  v{}",
            s["version"].as_str().unwrap_or_default()
        );
        if let Some(tag) = s["tag"].as_str() {
            let mib = s["size"].as_u64().unwrap_or_default() as f64 / 1048576.;
            info.push_str(&format!("   ·   {tag}  ({mib:.1} MiB)"));
        }
        if let Some(time) = s["checked"].as_str().filter(|s| !s.is_empty()) {
            info.push_str(&format!("   ·   {} {time}", tr("Last checked", "上次检查")));
        }
        info
    });
    let percent = state.map(|s| match s["phase"].as_str() {
        Some("Ready" | "Installing" | "InstallFailed") => 100.,
        Some("Downloading") => {
            100. * s["bytes"].as_f64().unwrap_or_default()
                / s["size"].as_f64().unwrap_or(1.).max(1.)
        }
        _ => 0.,
    });
    let check = sapid::button()
        .class("btn btn-secondary")
        .unstyled()
        .label(tr("Check now", "立即检查"))
        .enabled(ctx.scope.bond(move || {
            !matches!(
                phase.get().as_str(),
                "Checking" | "Downloading" | "Installing"
            )
        }))
        .on_press(|| send(json!("Check")));
    let action = sapid::button()
        .class("btn btn-primary")
        .unstyled()
        .label(ctx.scope.bond(move || {
            let p = phase.get();
            match p.as_str() {
                "Ready" | "InstallFailed" => tr("Restart to update", "重启更新"),
                "Installing" => tr("Restarting…", "正在重启…"),
                "Downloading" => tr("Cancel download", "取消下载"),
                "DownloadFailed" => tr("Retry download", "重新下载"),
                _ => tr("Download update", "下载更新"),
            }
            .to_owned()
        }))
        .enabled(ctx.scope.bond(move || {
            let p = phase.get();
            matches!(
                p.as_str(),
                "Available" | "Ready" | "Downloading" | "DownloadFailed" | "InstallFailed"
            )
        }))
        .on_press(move || {
            send(json!(match phase.get_untracked().as_str() {
                "Ready" | "InstallFailed" => "Restart",
                "Downloading" => "Cancel",
                _ => "Download",
            }))
        });
    let progress_text = state.map(|s| {
        let received = s["bytes"].as_f64().unwrap_or_default();
        let total = s["size"].as_f64().unwrap_or(1.).max(1.);
        format!(
            "{:.1} MiB / {:.1} MiB  ·  {:.1}%",
            received / 1048576.,
            total / 1048576.,
            100. * received / total
        )
    });
    let progress = when(state.map(|s| s["phase"] == "Downloading"), move || {
        col().fill((
            sapid::progress(percent)
                .range(0., 100.)
                .name(tr("Download progress", "下载进度")),
            text().content(progress_text),
        ))
    });
    let release_card = card(
        tr("Desktop updates", "桌面应用更新"),
        vec![
            paragraph(detail),
            paragraph(state.map(move |s| {
                if s["previous_failure"] == true {
                    tr(
                        "The last update was cancelled or failed. Check again to retry.",
                        "上次更新已取消或失败，请重新检查并重试。",
                    )
                    .to_owned()
                } else {
                    String::new()
                }
            })),
            Box::new(row().role(Role::Status).fill(text().content(label))),
            Box::new(progress),
            form_row(vec![Box::new(check), Box::new(action)]),
        ],
    );
    let frequency = select(
        tr("Check frequency", "检查频率"),
        hours,
        [
            ("0", tr("Manual", "仅手动")),
            ("6", tr("Every 6 hours", "每 6 小时")),
            ("24", tr("Daily", "每天")),
            ("168", tr("Weekly", "每周")),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect(),
    );
    let connections = select(
        tr("Parallel connections", "并行下载连接数"),
        parallel,
        (1..=20).map(|i| (i.to_string(), i.to_string())).collect(),
    );
    let settings = card(
        tr("Update preferences", "更新偏好"),
        vec![
            form_row(vec![frequency, connections]),
            toggle(
                tr(
                    "Download new versions automatically",
                    "发现新版本时自动下载",
                ),
                automatic,
            ),
            paragraph(tr(
                "Saved on this device. Use 1 for a single connection. Only restart when you are ready.",
                "更改自动保存在本机。选择 1 使用单连接。下载后由你决定何时重启更新。",
            )),
            paragraph(state.map(move |s| {
                if s["save_failed"] == true {
                    tr("Could not save preferences", "设置保存失败").to_owned()
                } else {
                    String::new()
                }
            })),
        ],
    );
    let credit = text().class("form-help").content(concat!(
        "Updates adapted from Inkson · Copyright 2025-2026 The Arkret Project Authors · ",
        "This product includes software developed by the Arkret Project (https://arkret.dev)."
    ));
    Box::new(col().class("gateway-page management-page").fill((
        form_row(vec![nav(
            ctx,
            tr("System configuration", "系统配置"),
            "/config",
        )]),
        release_card,
        settings,
        credit,
    )))
}
