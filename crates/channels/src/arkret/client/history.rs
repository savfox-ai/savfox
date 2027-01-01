//! Native, original-bound history exchange at model handoff.
use arkret::{
    ActorId, CommittedEventRef, EventContentEnvelopesExt as _, EventPayloadExt as _, ScopeRef,
};
use arkret_models_crypto::{HistoryKeySelector, HistoryRequest};
use garth::mls::content_history::{
    HistoryExchangeVault, PendingHistoryRequest, RetainedHistoryContentKey,
    RetainedHistoryKeyContext,
};

use super::*;
use crate::arkret::crypto_state::FileArkretCryptoStore;

fn reference(full: &arkret::CommittedEventFullView) -> CommittedEventRef {
    CommittedEventRef {
        event_id: full.event.event_id.clone(),
        commit_id: full.commit.commit_id.clone(),
        stream_ref: full.commit.stream_ref.clone(),
        stream_position: full.commit.stream_position,
    }
}

fn select_history(
    cut: &CommittedEventRef,
    strand: &str,
    rows: &[arkret::Event],
) -> anyhow::Result<Vec<arkret::Event>> {
    let Some(end) = rows.iter().position(|event| event.event_id == cut.event_id) else {
        anyhow::bail!("history trigger is missing");
    };
    anyhow::ensure!(
        rows[end].stream_ref()? == cut.stream_ref
            && rows[end].as_message_create()?.strand_id.as_str() == strand,
        "history cut is not the selected discussion"
    );
    let mut changed = std::collections::BTreeSet::new();
    for event in rows {
        match event.kind {
            arkret::EventKind::MessageRevise => {
                changed.insert(event.as_message_revise()?.message_id);
            }
            arkret::EventKind::MessageRedact => {
                changed.insert(event.as_message_redact()?.message_id);
            }
            _ => {}
        }
    }
    let mut selected = Vec::new();
    for event in rows[..end].iter().rev() {
        if event.kind != arkret::EventKind::MessageCreate
            || event.stream_ref()? != cut.stream_ref
            || changed.contains(&arkret_wire::MessageId::from_event_id(&event.event_id))
        {
            continue;
        }
        let message = event.as_message_create()?;
        if message.strand_id.as_str() == strand {
            selected.push(event.clone());
            if selected.len() == 128 {
                break;
            }
        }
    }
    selected.reverse();
    Ok(selected)
}

impl ArkretHttpClient {
    /// Open granted bodies for this conversation without replaying old MLS
    /// messages through the live ratchet or recording delivery acknowledgments.
    pub async fn granted_conversation_history(
        &self,
        store: &FileArkretCryptoStore,
        account: &super::ArkretAccountConfig,
        cut: &CommittedEventRef,
        strand: &str,
        rows: &[arkret::Event],
    ) -> anyhow::Result<Vec<(EventId, serde_json::Value)>> {
        let realm = cut.stream_ref.require_realm_id()?;
        self.require_history_session(realm, account)?;
        let selected = select_history(cut, strand, rows)?;
        if selected.is_empty() {
            return Ok(Vec::new());
        }
        self.recover_ordinary_history(store, account, cut, &selected)
            .await?;
        let source = self.own_station()?;
        let mut opened = Vec::new();
        for event in selected {
            let original = garth::own_station_results::read_window_dependency_by_event_id(
                source,
                &event.event_id,
            )
            .await?;
            let full = original.full()?;
            anyhow::ensure!(
                full.event == event
                    && full.commit.stream_ref == cut.stream_ref
                    && full.commit.stream_position < cut.stream_position,
                "granted history differs from the accepted conversation prefix"
            );
            let message = full.event.as_message_create()?;
            let body = if let Some(envelope) = message.encrypted_content {
                let input =
                    crate::arkret::ArkretEventContent::from_original(&full.event, &envelope)?;
                let store = store.clone();
                let accepted = reference(full);
                tokio::task::spawn_blocking(move || store.open_verified_history(&accepted, &input))
                    .await??
            } else {
                message.content.map(serde_json::to_value).transpose()?
            };
            if let Some(body) = body {
                opened.push((event.event_id, body));
            }
            original.session()?;
        }
        source.check_session()?;
        self.require_history_session(realm, account)?;
        Ok(opened)
    }

    /// Scan rows are hints only. Each grant and selected original is admitted
    /// again through the live native read boundary before any key is retained.
    pub async fn recover_ordinary_history(
        &self,
        store: &FileArkretCryptoStore,
        account: &ArkretAccountConfig,
        cut: &CommittedEventRef,
        rows: &[arkret::Event],
    ) -> anyhow::Result<()> {
        let scope = ScopeRef::realm(cut.stream_ref.require_realm_id()?.clone());
        let mut missing = std::collections::BTreeSet::new();
        let state = store.load()?;
        let Some(current) = state
            .mls_station_currents
            .get(scope.canonical_mls_group_id()?.as_str())
            .and_then(|epochs| epochs.last_key_value())
            .map(|(_, v)| v.clone())
        else {
            return Ok(());
        };
        let method = DidUrl::new(
            account
                .verification_method
                .clone()
                .context("history runtime method missing")?,
        )
        .map_err(anyhow::Error::msg)?;
        let actor = ActorId::account(account.actor_account_id.clone());
        let endpoint = arkret::EndpointId::AgentRuntime {
            verification_method: method.clone(),
        };
        let vault = HistoryExchangeVault::new(store, &actor, &endpoint);
        for event in rows {
            for slot in event.event_content_envelopes()? {
                if slot.envelope.encryption_context.epoch() < current.epoch
                    && vault
                        .cached_key(&event.event_id, &slot.content_path)?
                        .is_none()
                    && store
                        .resolve_event_content(&crate::arkret::ArkretEventContent::from_original(
                            event,
                            &slot.envelope,
                        )?)
                        .is_err()
                {
                    missing.insert((event.event_id.clone(), slot.content_path));
                }
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        let source = self.own_station()?;
        let (_, context) = store.history_root_context(
            &scope,
            current.epoch,
            &current.current_mls_commit_event_ref,
        )?;
        let roster =
            garth::own_station_results::read_public_content_epoch(source, &current, &context)
                .await?;
        let recipient = roster
            .content_endpoint_for_runtime(&actor, &method)
            .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            Some(recipient.authorization_event_ref.as_str())
                == account.authorized_event_ref.as_deref(),
            "history runtime authorization differs"
        );
        let key_ref = account
            .key_ref
            .as_ref()
            .context("history runtime key missing")?;
        let key = load_ed25519_signing_key(key_ref)?;
        // Native admission independently checks the original current runtime.
        let hpke = arkret_crypto::hpke::generate_x25519_keypair()?;
        let at =
            arkret::canonical::normalize_timestamp_canonical(arkret_canonical::Timestamp::now());
        let mut authored = arkret::TypedEventDraft::<arkret::event_spec::MlsHistoryRequest>::new(
            scope.clone(),
            actor.clone(),
            HistoryRequest {
                recipient,
                recipient_hpke_key_base64url: arkret::canonical::base64url_encode(
                    hpke.public_key(),
                ),
                history_cut: cut.clone(),
                expires_at: at + jiff::SignedDuration::from_secs(600),
                current_list_space_ids: None,
            },
        )?
        .author_with_digest_suite(
            at,
            scope.require_realm_id()?.digest_suite_code().digest_suite(),
        )?;
        crate::arkret::outbound::sign_outbound_event_with_key(
            &mut authored,
            key_ref,
            method.as_str(),
        )?;
        let pending = vault
            .freeze_request(
                PendingHistoryRequest::new(authored.into_event(), hpke.private_key())?,
                at,
            )
            .await?;
        let request_cut = pending.event().as_mls_history_request()?.history_cut;
        let authored = AuthoredEvent::from_verified_with_digest_suite(
            pending.event().clone(),
            scope.require_realm_id()?.digest_suite_code().digest_suite(),
        )?;
        let verification = arkret::ProducerVerificationContext {
            actor: actor.clone(),
            verification_method: method,
            public_key: arkret::signatures::PublicKeyMaterial::Ed25519Raw {
                bytes: key.verifying_key().as_bytes().to_vec(),
            },
            digest_suite: scope.require_realm_id()?.digest_suite_code().digest_suite(),
        };
        let outcome = self.submit_event(&authored, &verification).await?;
        if let AuthoritySubmitResponseBody::Rejected { reason_code, .. } = outcome {
            anyhow::bail!("history request rejected: {reason_code}");
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(45);
        let mut after = Some(request_cut.stream_position);
        loop {
            let page = self
                .inner()
                .scan_commit_stream_tail(cut.stream_ref.clone(), after, 200)
                .await?;
            for row in page.committed_events {
                after = Some(after.unwrap_or(0).max(row.commit().stream_position));
                let arkret::CommittedEventView::Full(candidate) = row else {
                    continue;
                };
                if candidate.event.kind != arkret::EventKind::MlsHistoryGrant {
                    continue;
                }
                let grant = candidate.event.as_mls_history_grant()?;
                if grant.recipient_key_event_ref != pending.event().event_id {
                    continue;
                }
                let admitted = garth::own_station_results::read_window_dependency_by_event_id(
                    source,
                    &candidate.event.event_id,
                )
                .await?;
                anyhow::ensure!(
                    admitted.full()?.event == candidate.event,
                    "history grant differs from accepted original"
                );
                for entry in &grant.entries {
                    let HistoryKeySelector::ContentKey {
                        source_event_ref,
                        content_path,
                    } = &entry.selector
                    else {
                        continue;
                    };
                    if !missing.contains(&(source_event_ref.clone(), content_path.clone())) {
                        continue;
                    }
                    let original = garth::own_station_results::read_window_dependency_by_event_id(
                        source,
                        source_event_ref,
                    )
                    .await?;
                    let full = original.full()?;
                    anyhow::ensure!(
                        full.commit.stream_ref == request_cut.stream_ref
                            && full.commit.stream_position <= request_cut.stream_position,
                        "history original exceeds signed cut"
                    );
                    let slot = full
                        .event
                        .event_content_envelopes()?
                        .into_iter()
                        .find(|slot| slot.content_path == *content_path)
                        .context("history grant selector is not an original envelope")?;
                    let arkret_models_crypto::EncryptedEnvelopeEncryptionContext::EpochContent {
                        group_state_ref,
                        ..
                    } = &slot.envelope.encryption_context;
                    let (current, context) = store.history_root_context(
                        &scope,
                        slot.envelope.encryption_context.epoch(),
                        group_state_ref,
                    )?;
                    let historical = garth::own_station_results::read_public_content_epoch(
                        source, &current, &context,
                    )
                    .await?;
                    let material = historical
                        .content_material_for_verified_original(&full.event, &slot.envelope)
                        .map_err(anyhow::Error::msg)?;
                    let secret =
                        pending.open_entry(&grant, entry, arkret_canonical::Timestamp::now())?;
                    let content = crate::arkret::ArkretEventContent::from_original(
                        &full.event,
                        &slot.envelope,
                    )?;
                    let reference = reference(full);
                    // Verify key commitment and AEAD before durable custody.
                    store.verify_history_decryption(
                        &reference,
                        &content,
                        material.clone(),
                        &secret,
                    )?;
                    vault
                        .retain_key(&RetainedHistoryContentKey::new(
                            reference,
                            content_path.clone(),
                            RetainedHistoryKeyContext::Body {
                                material: material.clone(),
                            },
                            material.key_commitment.clone(),
                            &secret,
                        )?)
                        .await?;
                    missing.remove(&(source_event_ref.clone(), content_path.clone()));
                    original.session()?;
                }
                admitted.session()?;
            }
            source.check_session()?;
            if missing.is_empty() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!(
                    "history keys remain pending for {} original slots",
                    missing.len()
                );
            }
            if !page.truncated {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arkret::{MessageCreateRequest, build_message_create_event};

    #[test]
    fn quotes_stop_at_trigger_but_later_redaction_still_removes_text() {
        let id = |n| EventId::from_digest(arkret::DigestSuite::Sha256, [n; 32]);
        let request = MessageCreateRequest {
            project_realm: RealmId::from_event_id(&id(17)),
            scope_ref: ScopeRef::realm(RealmId::from_event_id(&id(17))),
            strand_id: StrandId::from_event_id(&id(34)).to_string(),
            track_name: "discussion".into(),
            body: "prior".into(),
            actor_account_id: arkret::AccountId::new(
                arkret::DidCoreId::new(
                    "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG",
                )
                .expect("actor DID"),
                arkret::DidCoreId::new("ak:did_core:web:station.example").expect("station DID"),
            ),
            thread_root_id: None,
            sidecar_exchange: None,
        };
        let prior = build_message_create_event(&request).expect("build prior event");
        let mut trigger = prior.clone();
        trigger.event_id = id(41);
        let mut later = prior.clone();
        later.event_id = id(42);
        let cut = CommittedEventRef {
            event_id: trigger.event_id.clone(),
            stream_ref: trigger.stream_ref().expect("trigger stream"),
            stream_position: 1,
            commit_id: arkret::StreamCommitId::from_digest([1; 32]),
        };
        let rows = [prior.clone(), trigger.clone(), later.clone()];
        assert_eq!(
            select_history(&cut, &request.strand_id, &rows).expect("select history"),
            vec![prior.clone()]
        );
        assert!(select_history(&cut, "another", &rows).is_err());
        assert!(select_history(&cut, &request.strand_id, &rows[..1]).is_err());
        later.kind = arkret::EventKind::MessageRedact;
        later.payload = std::collections::BTreeMap::from([(
            "message_id".into(),
            serde_json::json!(arkret_wire::MessageId::from_event_id(&prior.event_id)),
        )]);
        assert!(
            select_history(&cut, &request.strand_id, &[prior, trigger, later])
                .expect("apply history cut")
                .is_empty()
        );
    }
}
