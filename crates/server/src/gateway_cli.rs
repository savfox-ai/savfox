#![allow(clippy::print_stderr)]

use savfox_server_manager::commands::{
    build_client, get_json, print_json, run_install, run_logs, run_restart, run_start, run_status,
    run_stop, run_uninstall,
};
use serde_json::Value;

use crate::config::{ApprovalsAction, DevicesAction, GatewaySubcommand};

/// Execute a gateway CLI subcommand by querying a running gateway.
pub async fn run_subcommand(subcommand: GatewaySubcommand) -> std::io::Result<()> {
    match subcommand {
        GatewaySubcommand::Status { url } => run_status(&url).await,
        GatewaySubcommand::Logs { url, lines, follow } => run_logs(&url, lines, follow).await,
        GatewaySubcommand::Models { url } => run_models(&url).await,
        GatewaySubcommand::Approvals { url, action } => run_approvals(&url, action).await,
        GatewaySubcommand::Devices { url, action } => run_devices(&url, action).await,
        GatewaySubcommand::Channels { url } => run_channels(&url).await,
        GatewaySubcommand::Nodes { url } => run_nodes(&url).await,
        GatewaySubcommand::Start {
            port,
            host,
            pid_file,
        } => run_start(host, port, pid_file).await,
        GatewaySubcommand::Stop { pid_file } => run_stop(pid_file).await,
        GatewaySubcommand::Restart {
            port,
            host,
            pid_file,
        } => run_restart(host, port, pid_file).await,
        GatewaySubcommand::Install { name, runtime } => run_install(&name, Some(runtime.as_str())),
        GatewaySubcommand::Uninstall { name, runtime } => {
            run_uninstall(&name, Some(runtime.as_str()))
        }
    }
}

async fn post_json(url: &str, body: &Value) -> Result<Value, String> {
    let client = build_client();
    let response = client
        .post(url)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.bytes().await.unwrap_or_default();
        return Err(format!("HTTP {status}: {}", String::from_utf8_lossy(&body)));
    }

    response
        .json::<Value>()
        .await
        .map_err(|e| format!("invalid JSON: {e}"))
}

async fn run_models(url: &str) -> std::io::Result<()> {
    let config_url = format!("{url}/api/config");

    eprintln!("Listing models from gateway at {url}...\n");

    match get_json(&config_url).await {
        Ok(config) => {
            print_json(&config);
        }
        Err(err) => {
            eprintln!("Failed to list models: {err}");
        }
    }

    Ok(())
}

async fn run_approvals(url: &str, action: Option<ApprovalsAction>) -> std::io::Result<()> {
    match action {
        None | Some(ApprovalsAction::List) => {
            let approvals_url = format!("{url}/api/exec/approvals");
            eprintln!("Listing pending approvals from {url}...\n");

            match get_json(&approvals_url).await {
                Ok(data) => print_json(&data),
                Err(err) => eprintln!("Failed: {err}"),
            }
        }
        Some(ApprovalsAction::Approve { id }) => {
            let resolve_url = format!("{url}/api/exec/approval/resolve");
            let body = serde_json::json!({
                "id": id,
                "approved": true,
                "resolved_by": "cli:operator",
            });

            eprintln!("Approving request {id}...");
            match post_json(&resolve_url, &body).await {
                Ok(data) => print_json(&data),
                Err(err) => eprintln!("Failed: {err}"),
            }
        }
        Some(ApprovalsAction::Deny { id, reason }) => {
            let resolve_url = format!("{url}/api/exec/approval/resolve");
            let body = serde_json::json!({
                "id": id,
                "approved": false,
                "resolved_by": "cli:operator",
                "reason": reason,
            });

            eprintln!("Denying request {id}...");
            match post_json(&resolve_url, &body).await {
                Ok(data) => print_json(&data),
                Err(err) => eprintln!("Failed: {err}"),
            }
        }
    }

    Ok(())
}

async fn run_devices(url: &str, action: Option<DevicesAction>) -> std::io::Result<()> {
    match action {
        None | Some(DevicesAction::List) => {
            let devices_url = format!("{url}/api/devices");
            eprintln!("Listing paired devices from {url}...\n");

            match get_json(&devices_url).await {
                Ok(data) => print_json(&data),
                Err(err) => eprintln!("Failed: {err}"),
            }
        }
        Some(DevicesAction::Pair { name }) => {
            let pair_url = format!("{url}/api/devices/pair");
            let body = serde_json::json!({
                "name": name.unwrap_or_else(|| "unnamed-device".to_owned()),
            });
            eprintln!("Creating pairing request...");
            match post_json(&pair_url, &body).await {
                Ok(data) => print_json(&data),
                Err(err) => eprintln!("Failed: {err}"),
            }
        }
        Some(DevicesAction::Revoke { id }) => {
            let revoke_url = format!("{url}/api/devices/{id}/revoke");
            eprintln!("Revoking device {id}...");
            match post_json(&revoke_url, &serde_json::json!({})).await {
                Ok(data) => print_json(&data),
                Err(err) => eprintln!("Failed: {err}"),
            }
        }
    }

    Ok(())
}

async fn run_channels(url: &str) -> std::io::Result<()> {
    let channels_url = format!("{url}/api/channels");
    eprintln!("Listing channels from {url}...\n");

    match get_json(&channels_url).await {
        Ok(config) => print_json(&config),
        Err(err) => eprintln!("Failed: {err}"),
    }

    Ok(())
}

async fn run_nodes(url: &str) -> std::io::Result<()> {
    let nodes_url = format!("{url}/api/nodes");
    eprintln!("Listing connected nodes from {url}...\n");

    match get_json(&nodes_url).await {
        Ok(data) => print_json(&data),
        Err(err) => eprintln!("Failed: {err}"),
    }

    Ok(())
}
