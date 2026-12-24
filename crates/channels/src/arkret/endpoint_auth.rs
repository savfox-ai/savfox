//! Owner-specific user authority is shared by all local Agent installations.
use std::path::Path;

use anyhow::{Context, Result, ensure};
use arkret_wire::{AccountId, EndpointAuthPins};
use sha2::Digest;

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerState {
    pins: EndpointAuthPins,
    active: std::collections::BTreeMap<String, arkret::AgentRuntimeSelfView>,
}

fn with_owner_pins<T>(
    home: &Path,
    owner: &AccountId,
    persist: bool,
    verify: impl FnOnce(&mut OwnerState) -> Result<T>,
) -> Result<T> {
    let dir = home
        .join(savfox_utils::home_dir::GATEWAY_SUBDIR)
        .join("arkret-authority")
        .join("owners");
    std::fs::create_dir_all(&dir)?;
    let name = hex::encode(sha2::Sha256::digest(
        arkret::canonical::canonical_json_bytes(owner)?,
    ));
    let path = dir.join(format!("{name}.json"));
    // A stable sibling lock spans read, validation and atomic replacement.
    // Never lock the replaced inode, or concurrent processes could lose a newer fence.
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!("{name}.lock")))?;
    lock.lock()?;
    let mut pins = match std::fs::read(&path) {
        Ok(data) => serde_json::from_slice(&data).context("invalid Agent owner authority state")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => OwnerState::default(),
        Err(error) => return Err(error.into()),
    };
    let result = verify(&mut pins)?;
    if persist {
        savfox_utils::fs::write_atomically(&path, &serde_json::to_vec(&pins)?, Some(0o600))?;
    }
    Ok(result)
}

pub async fn runtime_owner_pins(home: &Path, owner: &AccountId) -> Result<EndpointAuthPins> {
    let home = home.to_owned();
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || {
        with_owner_pins(&home, &owner, false, |state| Ok(state.pins.clone()))
    })
    .await?
}

/// Install a verified live result only if no newer decision raced its verification.
pub async fn advance_runtime_owner_pins(
    home: &Path,
    owner: &AccountId,
    prior: EndpointAuthPins,
    view: arkret::AgentRuntimeSelfView,
) -> Result<()> {
    let home = home.to_owned();
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || {
        with_owner_pins(&home, &owner, true, |state| {
            let entry=&view.endpoint_auth_bundles[0];
            ensure!(
                state.pins == prior,
                "Agent owner authority changed during verification"
            );
            ensure!(
                entry.bundle.account_id == owner,
                "Agent owner changed during verification"
            );
            let key=hex::encode(sha2::Sha256::digest(arkret::canonical::canonical_json_bytes(&(&view.agent_account_id,&view.principal_control_realm_id,&view.verification_method))?));
            if let Some(old)=state.active.get(&key) {
                let before=old.current_key_authorization.commit();
                let after=view.current_key_authorization.commit();
                ensure!(after.stream_ref==before.stream_ref && after.stream_position>=before.stream_position
                    && (after.stream_position!=before.stream_position || after.commit_id==before.commit_id),
                    "Agent authorization rollback or conflicting commit");
                if old.authorized_event_ref != view.authorized_event_ref {
                    let event=view.current_key_authorization.reducer_input().context("Withheld Agent authorization")?;
                    let payload=arkret_models_collaboration::events_payloads::agent::AgentKeyAuthorizePayload::try_from(event)?;
                    // H admits against the latest control revision, which may
                    // include other keys. Pin the same key and require forward progress.
                    let prior=old.current_key_authorization.reducer_input().context("Withheld previous Agent authorization")?;
                    let prior=arkret_models_collaboration::events_payloads::agent::AgentKeyAuthorizePayload::try_from(prior)?;
                    ensure!(after.stream_position > before.stream_position
                        && payload.agent_id == prior.agent_id
                        && payload.verification_method == prior.verification_method
                        && payload.key_id == prior.key_id
                        && payload.expected_control_commit_id != after.commit_id,
                        "Agent authorization changed identity or failed to advance control");
                }
            }
            state.pins.advance(entry)?;
            state.active.insert(key,view);
            Ok(())
        })
    })
    .await?
}

/// Attempt the restricted holder exchange after the old grant is refused.
/// Only the key and scope from the last independently verified installation are eligible.
pub async fn reconfirm_offline_runtime(
    home: &Path,
    station: &arkret::StationConnectionBinding,
    account: &super::ArkretAccountConfig,
) -> Result<()> {
    use arkret_signatures::endpoint_auth::verify_endpoint_auth_bundle;
    use arkret_signatures::reconfirmation::sign_exchange;
    use arkret_wire::{EndpointAuthBundleEntry, EndpointSubject};
    let (target, approved) = account.runtime_deliveries(&station.base_url)?;
    let owner = &target.controller_account_id;
    ensure!(
        station.service_id == owner.station_id
            && station.service_id == target.agent_account_id.station_id,
        "Unexpected survivor Station"
    );
    let (pins, prior) = {
        let owner = owner.clone();
        let home = home.to_owned();
        tokio::task::spawn_blocking(move || {
            with_owner_pins(&home, &owner, false, |state| {
                let old = state
                    .active
                    .values()
                    .find(|v| {
                        v.agent_account_id == approved.agent_account_id
                            && v.principal_control_realm_id == approved.principal_control_realm_id
                            && v.verification_method == approved.verification_method
                            && v.authorized_event_ref == approved.authorized_event_ref
                            && v.current_key_authorization.commit().commit_id
                                == approved.authority_commit_id
                    })
                    .context("No verified prior authorization for this Agent")?;
                Ok((state.pins.clone(), old.clone()))
            })
        })
        .await??
    };
    let previous = prior.endpoint_auth_bundles[0]
        .bundle
        .capability_certificates
        .last()
        .context("Missing prior endpoint")?;
    let subject = previous.endpoint_subject.clone();
    let key = super::signer::load_ed25519_signing_key(
        account.key_ref.as_ref().context("Missing runtime key")?,
    )?;
    let sign = |proof| {
        sign_exchange(
            owner.clone(),
            subject.clone(),
            arkret_canonical::Timestamp::now(),
            arkret::base64url_encode(rand::random::<[u8; 32]>()),
            proof,
            &key.to_bytes(),
        )
    };
    let client = arkret::http_client::Client::new(station.base_url.parse()?)?;
    let pending = client
        .exchange_endpoint_reconfirmation(&sign(None)?)
        .await?;
    arkret_signatures::reconfirmation::verify_response_binding(
        &pending,
        arkret_canonical::Timestamp::now(),
    )?;
    let bundle = pending.current_endpoint_auth_bundle;
    let entry = EndpointAuthBundleEntry {
        endpoint_bundle_id: bundle.content_id()?,
        bundle,
    };
    let now = arkret_canonical::Timestamp::now();
    let anchor = &entry
        .bundle
        .generation_entries
        .last()
        .context("Missing current anchor")?
        .certificate;
    ensure!(
        anchor.device_generation > pins.current_generation()
            && anchor.device_generation == previous.device_generation + 1,
        "Reconfirmation requires a fresh consecutive generation"
    );
    let expected = EndpointSubject::HumanDevice {
        device_id: anchor.anchor_device_id.clone(),
        signing_key: anchor.anchor_signing_key.clone(),
        hpke_key: anchor.anchor_hpke_key.clone(),
        algorithms: anchor.anchor_algorithms.clone(),
    };
    let verifier = arkret::identity::WebvhEndpointVerifier::new(&entry, owner, now, &pins)?;
    verify_endpoint_auth_bundle(&entry, owner, &expected, now, &verifier)?;
    let mut advanced = pins.clone();
    advanced.advance(&entry)?;
    let payload =
        arkret_models_collaboration::events_payloads::agent::AgentKeyAuthorizePayload::try_from(
            prior
                .current_key_authorization
                .reducer_input()
                .context("Missing prior authorization event")?,
        )?;
    let EndpointSubject::OwnedAgentRuntime {
        agent_id,
        verification_method,
        signing_key,
        agent_key_scope_digest,
        key_id,
        ..
    } = &subject
    else {
        anyhow::bail!("Expected a verified runtime endpoint");
    };
    ensure!(
        &pending.candidate.account_id == owner
            && pending.candidate.endpoint_subject == subject
            && pending.candidate.device_generation == anchor.device_generation
            && agent_id == &account.actor_account_id.principal_id
            && verification_method
                .as_str()
                .split_once('#')
                .map(|(_, id)| id)
                == Some(key_id.as_str())
            && account
                .verification_method
                .as_deref()
                .is_none_or(|id| id == verification_method.as_str())
            && signing_key.as_str() == arkret::base64url_encode(key.verifying_key().to_bytes())
            && agent_key_scope_digest.as_str()
                == arkret_canonical::canonical_sha256(&payload.agent_key_scope)?
            && payload
                .agent_key_scope
                .actions
                .iter()
                .all(|action| account.has_requested_scope(action)),
        "Reconfirmation differs from the verified runtime or local scope"
    );
    ensure!(
        runtime_owner_pins(home, owner).await? == pins,
        "Concurrent owner authority update"
    );
    let pop = arkret_signatures::endpoint_auth::sign_endpoint_input(
        &arkret_signatures::reconfirmation::candidate_pop_signing_input(&pending.candidate)?,
        &key.to_bytes(),
    )?;
    if let Some(existing) = pending.candidate_pop_signature {
        ensure!(
            existing == pop,
            "Stored proof differs from the runtime holder signature"
        );
    } else {
        let returned = client
            .exchange_endpoint_reconfirmation(&sign(Some((
                pending.candidate_digest.clone(),
                pop.clone(),
            )))?)
            .await?;
        arkret_signatures::reconfirmation::verify_response_binding(
            &returned,
            arkret_canonical::Timestamp::now(),
        )?;
        ensure!(
            returned.current_endpoint_auth_bundle == entry.bundle
                && returned.candidate == pending.candidate
                && returned.candidate_digest == pending.candidate_digest
                && returned.candidate_pop_signature.as_ref() == Some(&pop),
            "Station changed the reconfirmation binding"
        );
    }
    let home = home.to_owned();
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || {
        with_owner_pins(&home, &owner, true, |state| {
            ensure!(
                state.pins == pins,
                "Owner authority changed during reconfirmation"
            );
            state.pins = advanced;
            Ok(())
        })
    })
    .await?
}

#[cfg(test)]
mod tests {
    use arkret_wire::{DeviceId, DidCoreId};

    use super::*;

    fn owner(station: &str) -> Result<AccountId> {
        Ok(AccountId::new(
            DidCoreId::new("ak:did_core:web:alice.example")?,
            DidCoreId::new(format!("ak:did_core:web:{station}"))?,
        ))
    }

    #[test]
    fn pins_survive_reopen_and_do_not_cross_stations() -> Result<()> {
        let home = tempfile::tempdir()?;
        let first = owner("one.example")?;
        let second = owner("two.example")?;
        let device = DeviceId::new("ak:device:01904100-0000-7000-8000-000000000001")?;
        for persist in [false, true] {
            with_owner_pins(home.path(), &first, persist, |pins| {
                ensure!(!pins.pins.is_revoked(&device));
                pins.pins
                    .record_device_revocation(device.clone(), arkret_canonical::Timestamp::now());
                Ok(())
            })?;
        }
        ensure!(with_owner_pins(home.path(), &first, false, |p| Ok(p
            .pins
            .is_revoked(&device)))?);
        ensure!(!with_owner_pins(home.path(), &second, false, |p| Ok(p
            .pins
            .is_revoked(&device)))?);
        Ok(())
    }

    #[test]
    fn concurrent_writers_merge_and_corruption_fails_closed() -> Result<()> {
        let home = tempfile::tempdir()?;
        let account = owner("one.example")?;
        let devices: Vec<_> = (1..=4)
            .map(|n| DeviceId::new(format!("ak:device:01904100-0000-7000-8000-{n:012}")))
            .collect::<Result<_, _>>()?;
        std::thread::scope(|scope| {
            for device in &devices {
                let account = &account;
                let dir = home.path();
                scope.spawn(move || {
                    with_owner_pins(dir, account, true, |pins| {
                        pins.pins.record_device_revocation(
                            device.clone(),
                            arkret_canonical::Timestamp::now(),
                        );
                        Ok(())
                    })
                    .expect("concurrent owner update")
                });
            }
        });
        with_owner_pins(home.path(), &account, false, |pins| {
            ensure!(devices.iter().all(|d| pins.pins.is_revoked(d)));
            Ok(())
        })?;
        let dir = home
            .path()
            .join(savfox_utils::home_dir::GATEWAY_SUBDIR)
            .join("arkret-authority")
            .join("owners");
        let file = std::fs::read_dir(dir)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "json"))
            .context("missing owner state")?;
        std::fs::write(&file, b"{")?;
        ensure!(with_owner_pins(home.path(), &account, true, |_| Ok(())).is_err());
        ensure!(std::fs::read(file)? == b"{");
        Ok(())
    }
}
