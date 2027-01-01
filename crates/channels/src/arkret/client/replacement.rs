//! A new runtime can close an unused endpoint only after verifying both
//! private canonical documents. A nonempty inventory needs per-scope evidence.
use arkret::EventPayloadExt as _;
use arkret_models_crypto::{
    ContentCleanupInventory, ContentRecoveryCheckpoint, ContentRecoveryInventory,
    ContentRecoveryState, HistoryRecoveryProgress,
};

use super::*;
use crate::arkret::crypto_state::FileArkretCryptoStore;

fn empty_cleanup(inventory: &ContentRecoveryInventory) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(
        inventory.entries.is_empty(),
        "recovery still requires scope results"
    );
    let cleanup = ContentCleanupInventory {
        inventory_digest: arkret_crypto::content_history::recovery_inventory_digest(inventory)?,
        scope_cleanups: Vec::new(),
    };
    cleanup.validate_for_inventory(inventory, &cleanup.inventory_digest)?;
    Ok(arkret::canonical::canonical_json_bytes(&cleanup)?)
}

fn ready_checkpoint(
    inventory: &ContentRecoveryInventory,
    bytes: &[u8],
) -> anyhow::Result<ContentRecoveryCheckpoint> {
    anyhow::ensure!(
        bytes == empty_cleanup(inventory)?,
        "cleanup differs from the verified inventory"
    );
    Ok(ContentRecoveryCheckpoint {
        state: ContentRecoveryState::Ready,
        pcr_cut: inventory.pcr_cut.clone(),
        restored_event_count: 0,
        inventory_blob_ref: arkret::BlobRef::from_bytes(&arkret::canonical::canonical_json_bytes(
            inventory,
        )?),
        cleanup_blob_ref: Some(arkret::BlobRef::from_bytes(bytes)),
        replacement: inventory.replacement.clone(),
    })
}

fn ready_event(
    checkpoint: ContentRecoveryCheckpoint,
    key: &ArkretKeyRef,
    frozen: Option<&arkret::Event>,
) -> anyhow::Result<AuthoredEvent> {
    let realm = checkpoint.pcr_cut.stream_ref.require_realm_id()?.clone();
    let suite = realm.digest_suite_code().digest_suite();
    let actor = checkpoint.replacement.actor_id.clone();
    let scope = arkret::ScopeRef::realm(realm);
    let arkret::EndpointId::AgentRuntime {
        verification_method,
    } = &checkpoint.replacement.endpoint
    else {
        anyhow::bail!("expected the authorized Agent endpoint")
    };
    if let Some(event) = frozen {
        anyhow::ensure!(
            event.actor_id == actor
                && event.scope_ref == scope
                && event.executed_by.is_none()
                && event.authorization_ref.is_none()
                && event.as_mls_history_recovery()? == checkpoint,
            "frozen checkpoint differs from the active episode"
        );
        return Ok(AuthoredEvent::from_verified_with_digest_suite(
            event.clone(),
            suite,
        )?);
    }
    let method = verification_method.clone();
    let mut authored = arkret::TypedEventDraft::<arkret::event_spec::MlsHistoryRecovery>::new(
        scope,
        actor,
        HistoryRecoveryProgress::Endpoint(checkpoint),
    )?
    .author_with_digest_suite(
        arkret::canonical::normalize_timestamp_canonical(arkret_canonical::Timestamp::now()),
        suite,
    )?;
    crate::arkret::outbound::sign_outbound_event_with_key(&mut authored, key, method.as_str())?;
    Ok(authored)
}

impl ArkretHttpClient {
    pub(super) async fn confirm_empty_replacement(
        &self,
        account: &ArkretAccountConfig,
        store: &FileArkretCryptoStore,
        inventory: &ContentRecoveryInventory,
    ) -> anyhow::Result<()> {
        let source = self.own_station()?;
        let client = source.http_client()?;
        let reference = arkret::BlobRef::from_bytes(&empty_cleanup(inventory)?);
        let bytes = client
            .blob_download(&reference, None)
            .await
            .context("read cleanup")?;
        source.check_session()?;
        let checkpoint = ready_checkpoint(inventory, &bytes)?;
        let key_ref = account
            .key_ref
            .as_ref()
            .context("missing Agent runtime key")?;
        let mut state = store.load()?;
        anyhow::ensure!(
            state.replacement_inventory.as_ref() == Some(inventory)
                && account.authority_commit_id.as_ref() == Some(&inventory.pcr_cut.commit_id)
                && inventory.replacement.actor_id.as_account_id()
                    == Some(&account.actor_account_id),
            "recovery cut differs from the current runtime authorization"
        );
        let ready = ready_event(
            checkpoint,
            key_ref,
            state.replacement_ready_submission.as_ref(),
        )?;
        let context = arkret::ProducerVerificationContext {
            actor: inventory.replacement.actor_id.clone(),
            verification_method: DidUrl::new(
                account
                    .verification_method
                    .clone()
                    .context("missing Agent method")?,
            )
            .map_err(anyhow::Error::msg)?,
            public_key: arkret::signatures::PublicKeyMaterial::Ed25519Raw {
                bytes: load_ed25519_signing_key(key_ref)?
                    .verifying_key()
                    .as_bytes()
                    .to_vec(),
            },
            digest_suite: ready.digest_suite(),
        };
        let submission = self.prepare_submission(&ready, &context)?;
        if state.replacement_ready_submission.is_none() {
            state.replacement_ready_submission = Some(ready.into_event());
            store.save(&mut state).context(InventoryStage::Save)?;
        }
        // Agent PCR progress belongs to the own-Station session, not to a
        // project or a private discussion grant.
        source.check_session()?;
        let outcome = client
            .submit_event(&submission)
            .await
            .context("submit recovery checkpoint")?;
        source.check_session()?;
        outcome.validate_for_request(&AuthoritySubmitRequestBody::Event(
            submission.wire().clone(),
        ))?;
        if let AuthoritySubmitResponseBody::Rejected { reason_code, .. } = outcome {
            anyhow::bail!("runtime recovery rejected: {reason_code}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inventory() -> ContentRecoveryInventory {
        let actor = arkret::ActorId::account(arkret::AccountId::new(
            DidCoreId::new("ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG")
                .expect("actor DID"),
            DidCoreId::new("ak:did_core:web:station.example").expect("station DID"),
        ));
        let event_id = EventId::from_digest(arkret::DigestSuite::Sha256, [19; 32]);
        let replacement = arkret_models_crypto::ContentEndpoint {
            actor_id: actor,
            endpoint: arkret::EndpointId::AgentRuntime {
                verification_method: DidUrl::new(
                    "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1",
                )
                .expect("verification method"),
            },
            signature_key_base64url: arkret::base64url_encode(
                SigningKey::from_bytes(&[7; 32]).verifying_key().to_bytes(),
            ),
            authorization_event_ref: event_id.clone(),
        };
        ContentRecoveryInventory {
            replacement,
            pcr_cut: arkret::CommittedEventRef {
                event_id,
                commit_id: arkret::StreamCommitId::from_digest([22; 32]),
                stream_ref: arkret::StreamRef::Realm {
                    realm_id: RealmId::from_event_id(&EventId::from_digest(
                        arkret::DigestSuite::Sha256,
                        [17; 32],
                    )),
                },
                stream_position: 5,
            },
            entries: Vec::new(),
        }
    }

    #[test]
    fn agent_empty_recovery_ready_is_signed_once_and_binds_the_exact_episode() {
        let inv = inventory();
        let cleanup = empty_cleanup(&inv).expect("initial cleanup");
        let checkpoint = ready_checkpoint(&inv, &cleanup).expect("ready checkpoint");
        let key = super::super::tests::key_ref();
        let event = ready_event(checkpoint.clone(), &key, None)
            .expect("create ready event")
            .into_event();
        assert!(event.producer_proof.is_some());
        assert_eq!(
            event
                .as_mls_history_recovery()
                .expect("recovery checkpoint"),
            checkpoint
        );
        let restored = serde_json::from_slice(
            &arkret::canonical::canonical_json_bytes(&event).expect("encode event"),
        )
        .expect("restore event");
        assert_eq!(
            ready_event(checkpoint, &key, Some(&restored))
                .expect("rebuild event")
                .into_event(),
            event
        );
        let mut other = inv;
        other.pcr_cut.stream_position += 1;
        assert!(ready_checkpoint(&other, &cleanup).is_err());
        let alternate =
            ready_checkpoint(&other, &empty_cleanup(&other).expect("alternate cleanup"))
                .expect("alternate checkpoint");
        assert!(ready_event(alternate, &key, Some(&restored)).is_err());
    }

    #[test]
    fn agent_empty_recovery_refuses_noncanonical_cleanup_and_nonempty_census() {
        let mut inv = inventory();
        let mut bytes = empty_cleanup(&inv).expect("initial cleanup");
        bytes.push(b' ');
        assert!(ready_checkpoint(&inv, &bytes).is_err());
        inv.entries
            .push(arkret_models_crypto::ContentRecoveryInventoryEntry {
                effective_scope: arkret::ScopeRef::realm(RealmId::from_event_id(
                    &EventId::from_digest(arkret::DigestSuite::Sha256, [18; 32]),
                )),
                genesis_event_ref: EventId::from_digest(arkret::DigestSuite::Sha256, [21; 32]),
            });
        assert!(empty_cleanup(&inv).is_err());
    }
}
