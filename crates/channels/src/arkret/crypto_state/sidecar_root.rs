//! First use of a Sidecar epoch and exact retry across cold runtime restarts.

use arkret_models_crypto::{
    ContentEndpoint, ContentRootBackupEntry, ContentRootItemKind, KeyBackup,
};
use ed25519_dalek::Signer as _;

use super::*;

#[derive(Debug)]
pub(super) struct MissingRootBackup;

impl std::fmt::Display for MissingRootBackup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("content is waiting for a qualified durable root backup")
    }
}

impl std::error::Error for MissingRootBackup {}

impl FileArkretCryptoStore {
    fn current_sidecar_root(
        &self,
        original: &arkret::Event,
    ) -> anyhow::Result<(ContentRootBackupEntry, ContentEndpoint)> {
        let state = self.load()?;
        let group_id = original.scope_ref.canonical_mls_group_id()?;
        let record = state
            .mls_group_states
            .get(group_id.as_str())
            .context("no installed Sidecar epoch")?;
        let group = ArkretMlsGroup::restore_from_state_record(record)?;
        let reference = group_state_ref_for_epoch(&state, group_id.as_str(), group.epoch())
            .context("no accepted Sidecar group-state reference")?
            .parse::<EventId>()?;
        anyhow::ensure!(
            original.actual_signer() == group.local_actor_id(),
            "Sidecar author differs from the installed runtime"
        );
        let context =
            accepted_content_root_context(&state, &group, original, &reference, group.epoch())?;
        let root = group.export_content_root(&context)?;
        let root_ref = arkret::crypto::content_history::content_root_ref(&root, &context)?;
        let entry = ContentRootBackupEntry {
            item_kind: ContentRootItemKind::ContentEpochRoot,
            secret_id: format!("root_{}", root_ref.as_str().trim_start_matches("sha256:")),
            root_context: context,
            root_ref,
            root_base64url: root,
        };
        Ok((entry, group.local_content_endpoint()?))
    }

    fn freeze_sidecar_root(
        &self,
        root: &ContentRootBackupEntry,
        producer: &ContentEndpoint,
        account: &crate::arkret::ArkretAccountConfig,
        prepared: &arkret_models_crypto::SidecarBackupSeriesContextResponseBody,
    ) -> anyhow::Result<Option<KeyBackup>> {
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let key = root.root_ref.as_str();
        prepared.validate().map_err(anyhow::Error::msg)?;
        let (owner, ..) = state
            .sidecar_content_strategies
            .get(&prepared.realm_id)
            .context("missing admitted Sidecar creation")?;
        anyhow::ensure!(
            owner == &account.controller_account_id,
            "runtime controller differs from the Sidecar owner"
        );
        anyhow::ensure!(
            prepared.root_context == root.root_context,
            "Sidecar epoch changed during preparation"
        );
        let arkret::EndpointId::AgentRuntime {
            verification_method,
        } = &producer.endpoint
        else {
            anyhow::bail!("installed Sidecar leaf is not the Agent runtime");
        };
        anyhow::ensure!(
            producer.actor_id.as_account_id() == Some(&account.actor_account_id)
                && account.verification_method.as_deref() == Some(verification_method.as_str())
                && account.authorized_event_ref.as_deref()
                    == Some(producer.authorization_event_ref.as_str()),
            "configured runtime differs from installed Sidecar leaf"
        );
        if let Some(covered) = prepared
            .current_epoch_covered_backup
            .as_ref()
            .filter(|covered| covered.root_ref == root.root_ref)
        {
            state.pending_sidecar_roots.remove(key);
            state
                .sidecar_root_backups
                .insert(root.root_ref.clone(), covered.backup_id.clone());
            self.save(&mut state)?;
            return Ok(None);
        }
        if let Some(packet) = state.pending_sidecar_roots.get(key).filter(|packet| {
            packet.series_id == prepared.series_id
                && packet.series_sequence == prepared.series_sequence
                && packet.recovery_policy_ref.as_ref() == Some(&prepared.recovery_policy_ref)
                && packet.encryption.recipient_key_ref.as_deref()
                    == Some(prepared.backup_hpke.key_agreement_ref.as_str())
        }) {
            anyhow::ensure!(
                packet.actor_id.as_account_id() == Some(owner)
                    && packet.custodian_actor_id.is_none()
                    && packet.custody_authorization_ref.is_none()
                    && packet
                        .signature_proof
                        .agent_authorization_event_ref
                        .as_ref()
                        == Some(&producer.authorization_event_ref)
                    && packet.signature_proof.verification_method == *verification_method,
                "frozen Sidecar backup belongs to a different authorization"
            );
            return Ok(Some(packet.clone()));
        }
        let signer = crate::arkret::signer::load_ed25519_signing_key(
            account
                .key_ref
                .as_ref()
                .context("runtime key unavailable")?,
        )?;
        let packet = garth::mls::content_roots::sidecar_publication::seal_sidecar_root(
            prepared,
            root,
            producer,
            &account.controller_account_id,
            chrono::Utc::now(),
            |bytes| Ok(signer.sign(bytes).to_bytes().to_vec()),
        )?;
        state
            .pending_sidecar_roots
            .insert(key.to_owned(), packet.clone());
        self.save(&mut state)?;
        Ok(Some(packet))
    }

    pub async fn ensure_sidecar_content_root(
        &self,
        original: &arkret::Event,
        account: &crate::arkret::ArkretAccountConfig,
        own: &arkret::http_client::own_station_results::OwnStationStateClient,
    ) -> anyhow::Result<()> {
        let realm_id = original.require_realm_id()?;
        anyhow::ensure!(self.has_sidecar_strategy(&original.scope_ref)?, "missing verified private Realm origin");
        let (root, producer) = self.current_sidecar_root(original)?;
        anyhow::ensure!(
            own.session()?.account_id() == &account.actor_account_id,
            "Sidecar publisher session changed"
        );
        let query = arkret_models_crypto::SidecarBackupPrepareQuery {
            realm_id,
        };
        let mut refreshed = false;
        let (packet, receipt) = loop {
            let prepared = own.prepare_sidecar_backup(&query).await?;
            let Some(packet) =
                self.freeze_sidecar_root(&root, &producer, account, prepared.value()?)?
            else {
                return Ok(());
            };
            match own.put_own_key_backup(&packet).await {
                Ok(receipt) => break (packet, receipt),
                Err(error @ arkret::http_client::Error::Api { status: 409, .. }) => {
                    // The Station definitively refused this predecessor. Network errors
                    // and lost receipts retain the exact signed packet.
                    let _guard = self.acquire_mutation()?;
                    let mut state = self.load()?;
                    if state.pending_sidecar_roots.get(root.root_ref.as_str()) == Some(&packet) {
                        state.pending_sidecar_roots.remove(root.root_ref.as_str());
                        self.save(&mut state)?;
                    }
                    if refreshed {
                        return Err(error.into());
                    }
                    refreshed = true;
                }
                Err(error) => return Err(error.into()),
            }
        };
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        receipt.value()?;
        if let Some(pending) = state.pending_sidecar_roots.get(root.root_ref.as_str()) {
            anyhow::ensure!(
                pending == &packet,
                "Sidecar acknowledgement differs from frozen request"
            );
        }
        state.pending_sidecar_roots.remove(root.root_ref.as_str());
        state
            .sidecar_root_backups
            .insert(root.root_ref.clone(), packet.backup_id.clone());
        state
            .content_backup_manifests
            .insert(packet.backup_id.clone(), packet);
        self.save(&mut state)
    }
}
