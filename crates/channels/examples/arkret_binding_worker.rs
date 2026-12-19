//! Owned conformance worker for real platform keys and channel persistence.
//! No private runtime seed crosses this process boundary.

use std::path::PathBuf;

use anyhow::{Context as _, Result, ensure};
use savfox_channels::arkret::{
    ArkretChannelConfig, ArkretKeyRef, FileArkretCryptoStore, build_arkret_runtime_key_claim,
    default_agent_runtime_scope, delete_ed25519_key_ref_from_keyring,
    get_or_generate_ed25519_key_ref_in_keyring,
};
use savfox_core::config::channel_store::{
    ChannelConfig, ChannelInstanceId, delete_channel_config, get_channel_config,
    save_channel_config,
};
use serde_json::json;

pub(crate) fn main() -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    if args.len() == 2 && args[1] == "--print-runtime-scope" {
        println!(
            "{}",
            serde_json::to_string(&default_agent_runtime_scope().map_err(anyhow::Error::msg)?)?
        );
        return Ok(());
    }
    ensure!(
        args.len() == 6,
        "expected operation/home/bootstrap/output/owned-vault-service"
    );
    let operation = &args[1];
    let home = PathBuf::from(&args[2]);
    let input: serde_json::Value = serde_json::from_slice(&std::fs::read(&args[3])?)?;
    let base_url = input["base_url"]
        .as_str()
        .context("target base_url missing")?
        .to_owned();
    let auth_base_url = input["auth_base_url"]
        .as_str()
        .context("target auth_base_url missing")?;
    let service_id: arkret::DidCoreId = serde_json::from_value(input["service_id"].clone())?;
    let agent_id: arkret::DidCoreId = serde_json::from_value(input["agent_id"].clone())?;
    let controller: arkret::AccountId = serde_json::from_value(input["controller"].clone())?;
    let principal_control_realm_id: arkret::RealmId =
        serde_json::from_value(input["principal_control_realm_id"].clone())?;
    let verification_method = input
        .get("verification_method")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let output = PathBuf::from(&args[4]);
    let service = &args[5];
    ensure!(
        service.starts_with("cotest-agent-binding-"),
        "worker requires its owned vault namespace"
    );
    let channel_id = "arkret-binding-worker";
    let id = ChannelInstanceId::parse(channel_id)?;
    let account = format!("{}-{}", agent_id.as_str(), service_id.as_str());
    let existing = get_channel_config(&home, channel_id).await?;
    if operation == "cleanup" {
        delete_ed25519_key_ref_from_keyring(&ArkretKeyRef::Keyring {
            service: service.clone(),
            account,
        })?;
        delete_channel_config(&home, &id).await?;
        std::fs::write(output, b"{\"cleaned\":true}")?;
        return Ok(());
    }
    if operation == "mls-observe" {
        let config = existing.context("owned channel missing")?;
        let channel = ArkretChannelConfig::from_strict_agent_config(&config)?;
        let runtime = channel.accounts.first().context("owned runtime missing")?;
        let store = FileArkretCryptoStore::for_account(&home, &channel.id, &runtime.id);
        let scope: arkret::ScopeRef = serde_json::from_value(input["scope"].clone())?;
        let mut checkpoint = None;
        let mut packages = Vec::new();
        if store.path().is_file() {
            let state = store.load()?;
            for record in state.mls_key_packages.values() {
                if !record.last_resort
                    && !state
                        .pending_key_package_uploads
                        .contains(record.keypackage_ref.as_str())
                {
                    packages.push(json!({"keypackage_ref":record.keypackage_ref,"state":record.state,"claim_id":record.claim_id}));
                }
            }
            if let Some(record) = state
                .mls_group_states
                .get(scope.canonical_mls_group_id()?.as_str())
            {
                let (epoch, event) = store.installed_mls_base(&scope)?;
                let group = arkret::ArkretMlsGroup::restore_from_state_record(record)?;
                checkpoint = Some(
                    json!({"epoch":epoch,"event":event,"leaves":group.verified_leaf_bindings()?}),
                );
            }
        }
        std::fs::write(
            output,
            serde_json::to_vec(&json!({"packages":packages,"checkpoint":checkpoint}))?,
        )?;
        return Ok(());
    }
    let config = match operation.as_str() {
        "create" | "recreate" => {
            if operation == "recreate" {
                ensure!(existing.is_some(), "recreate requires a saved channel");
                ensure!(
                    delete_channel_config(&home, &id).await?,
                    "actual channel deletion failed"
                );
                ensure!(
                    get_channel_config(&home, channel_id).await?.is_none(),
                    "deleted channel remained visible"
                );
            } else {
                ensure!(existing.is_none(), "create cannot replace a saved channel");
            }
            let key = get_or_generate_ed25519_key_ref_in_keyring(service.clone(), account)?;
            let mut channel_json = json!({
                "mode": "agent",
                "baseUrl": base_url,
                "authBaseUrl": auth_base_url,
                "serviceId": service_id,
                "agentId": agent_id,
                "principalControlRealmId": principal_control_realm_id,
                "keyRef": key,
                "controllerAccountId": controller,
                "requestedScope": default_agent_runtime_scope().map_err(anyhow::Error::msg)?
            });
            if let Some(method) = verification_method {
                channel_json["verificationMethod"] = json!(method);
            }
            let config = ChannelConfig {
                id: channel_id.into(),
                kind: "arkret".into(),
                slug: "binding-worker".into(),
                name: "Binding worker".into(),
                enabled: true,
                config: channel_json,
                router: None,
                dm_policy: None,
                group_policy: None,
                created_at: None,
                updated_at: None,
            };
            save_channel_config(&home, &config).await?;
            get_channel_config(&home, channel_id)
                .await?
                .context("saved channel missing")?
        }
        "load" | "lose_key" | "endpoint-candidate" => existing.context("worker channel missing")?,
        _ => anyhow::bail!("unknown owned binding worker operation"),
    };
    let parsed = ArkretChannelConfig::from_strict_agent_pairing_config(&config)?;
    let runtime = parsed.accounts.first().context("runtime account missing")?;
    if operation == "endpoint-candidate" {
        let exchange: savfox_channels::arkret::EndpointAgentCandidate =
            serde_json::from_slice(&std::fs::read(home.join("endpoint-proposal.json"))?)?;
        let generation = exchange.candidate.device_generation;
        let proof = savfox_channels::arkret::sign_arkret_runtime_candidate(
            runtime,
            exchange,
            generation,
            arkret_canonical::Timestamp::now(),
        )?;
        std::fs::write(output, arkret::canonical::canonical_json_bytes(&proof)?)?;
        return Ok(());
    }
    if operation == "lose_key" {
        let key = runtime
            .key_ref
            .as_ref()
            .context("saved key reference missing")?;
        ensure!(
            delete_ed25519_key_ref_from_keyring(key)?,
            "owned key was not deleted"
        );
        ensure!(
            build_arkret_runtime_key_claim(runtime, arkret_canonical::Timestamp::now()).is_err(),
            "runtime generated a replacement while the bound key was absent"
        );
        std::fs::write(output, b"{\"bound_key_missing_stopped_request\":true}")?;
        return Ok(());
    }
    let claim = build_arkret_runtime_key_claim(runtime, arkret_canonical::Timestamp::now())?;
    std::fs::write(output, arkret::canonical::canonical_json_bytes(&claim)?)?;
    Ok(())
}
