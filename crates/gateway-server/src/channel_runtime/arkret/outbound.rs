//! One-shot Arkret replies and durable submission outcomes.

use super::*;

/// One model output chunk. Neither the body nor routing material belongs in
/// the generic channel retry ledger. Pin the account across fresh lookups.
#[derive(Default)]
pub(crate) struct SidecarReplyAttempt {
    binding: Option<ReplyBinding>,
    authoring_started: bool,
}

#[derive(PartialEq)]
struct ReplyBinding {
    channel: String,
    account: String,
    actor: arkret::AccountId,
    owner: arkret::AccountId,
    authorization: Option<String>,
    scope: arkret::ScopeRef,
    strand: arkret::StrandId,
    route: SidecarReplyRoute,
    context: SidecarExchangeContext,
    bound_account: Option<String>,
    verification_method: Option<String>,
}

impl SidecarReplyAttempt {
    fn bind(&mut self, binding: ReplyBinding) -> anyhow::Result<()> {
        anyhow::ensure!(!self.authoring_started, "private reply already started");
        if let Some(original) = &self.binding {
            anyhow::ensure!(original == &binding, "private reply binding changed");
        } else {
            self.binding = Some(binding);
        }
        Ok(())
    }

    pub(crate) fn begin_authoring(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.authoring_started, "private reply already started");
        self.authoring_started = true;
        Ok(())
    }

    pub(crate) fn may_retry(&self) -> bool {
        !self.authoring_started
    }
}

/// Send a `ak.message.create` event as one of the channel's configured
/// outbound accounts.
///
/// `realm_id` selects the outbound Arkret realm. `strand_id` must come from the
/// inbound Arkret context that triggered the reply; it is not configured on the
/// channel.
pub(crate) async fn send_to_arkret_account(
    savfox_home: &std::path::PathBuf,
    realm_id: &str,
    strand_id: Option<&str>,
    body: &str,
    sidecar: Option<(&SidecarExchangeContext, &mut SidecarReplyAttempt)>,
    saved_channel_config_id: Option<&str>,
    expected_account_id: Option<&str>,
    delivery: Option<&crate::arkret_delivery::DeliveryCorrelation>,
) -> anyhow::Result<String> {
    let (sidecar_exchange, mut attempt) = match sidecar {
        Some((context, attempt)) => (Some(context), Some(attempt)),
        None => (None, None),
    };
    let Some((channel, account)) = resolve_arkret_outbound_account_for_binding(
        savfox_home,
        realm_id,
        saved_channel_config_id,
        expected_account_id,
    )
    .await?
    else {
        anyhow::bail!(
            "no Arkret channel configured for realm {realm_id} and routed config {saved_channel_config_id:?}"
        );
    };
    let realm_id_typed = RealmId::new(realm_id.to_owned())?;
    let strand_id = strand_id.map(str::to_owned).ok_or_else(|| {
        anyhow::anyhow!(
            "Arkret account '{}' cannot send without an inbound Arkret strand id",
            account.id
        )
    })?;
    // One-shot send restores the same keyring-backed session grant as the
    // listener and participates in the shared refresh/client rebuild path.
    let private_route = if let Some(context) = sidecar_exchange {
        let store = SidecarExchangeStore::for_account(savfox_home, &channel.id, &account.id);
        Some(
            store
                .response_context(
                    &account.controller_account_id,
                    &strand_id,
                    &context.exchange_handle,
                    &context.request_event_id,
                    &account.principal_id,
                )?
                .context(
                    "Arkret Sidecar exchange no longer accepts a response from this runtime",
                )?,
        )
    } else {
        None
    };
    let scope_ref = private_route
        .as_ref()
        .map(|(scope, ..)| scope.clone())
        .unwrap_or_else(|| arkret::ScopeRef::Realm {
            realm_id: realm_id_typed.clone(),
        });
    anyhow::ensure!(
        private_route.as_ref().map_or_else(
            || scope_ref.realm_id() == Some(&realm_id_typed),
            |(_, track, ..)| track.realm_id == realm_id_typed
                && track.strand_id.as_str() == strand_id
                && scope_ref.realm_id() != Some(&realm_id_typed)
        ),
        "Sidecar reply was routed to another Realm"
    );
    let mut reply_exchange = sidecar_exchange.cloned();
    if let (Some(context), Some((_, _, assignment, _))) = (&mut reply_exchange, &private_route) {
        context.coordinator_assignment_event_id = assignment.clone();
    }
    let sidecar_exchange = reply_exchange.as_ref();
    anyhow::ensure!(
        account.authorized_event_ref.is_some(),
        "Arkret runtime has no locally verified active key authorization"
    );
    if let (Some(attempt), Some(context), Some((_, route, _, private_strand))) =
        (attempt.as_deref_mut(), sidecar_exchange, &private_route)
    {
        attempt.bind(ReplyBinding {
            channel: channel.id.clone(),
            account: account.id.clone(),
            actor: account.actor_account_id.clone(),
            owner: account.controller_account_id.clone(),
            authorization: account.authorized_event_ref.clone(),
            scope: scope_ref.clone(),
            strand: private_strand.clone(),
            route: route.clone(),
            context: context.clone(),
            bound_account: expected_account_id.map(str::to_owned),
            verification_method: account.verification_method.clone(),
        })?;
    }
    let provider = construct_account_provider(savfox_home, &channel, &account).await?;
    let crypto_store = FileArkretCryptoStore::for_account(savfox_home, &channel.id, &account.id);
    let service = ArkretHttpClient::from_provider(&provider, &crypto_store).await?;
    let strand = arkret::StrandId::new(strand_id.clone())?;
    let (client, private) = match (&private_route, sidecar_exchange) {
        (Some((_, route, _, private_strand)), Some(context)) => {
            let (writer, owner, request) = service
                .for_private_reply(&account, context, route, private_strand)
                .await?;
            anyhow::ensure!(
                request.stream_ref.scope_ref() == scope_ref,
                "private reply scope changed"
            );
            (writer, Some((owner, route, request, context)))
        }
        (None, None) => (
            service
                .for_message_route(&scope_ref, &realm_id_typed, &strand)
                .await?,
            None,
        ),
        _ => anyhow::bail!("incomplete private exchange route"),
    };
    check_message_route(
        &client,
        &crypto_store,
        &account,
        &scope_ref,
        &realm_id_typed,
        &strand,
        private.as_ref().map(|(owner, route, ..)| (owner, *route)),
    )
    .await?;
    let outbound_store = open_account_store(
        savfox_home,
        &channel.id,
        &account.id,
        ACCOUNT_EVENT_DEDUPE_MAX,
    )?;
    let conversation = crate::arkret_delivery::RemoteConversationKey {
        private_exchange: private_route.is_some(),
        channel_config_id: channel.id.clone(),
        account_id: account.id.clone(),
        realm_id: realm_id.to_owned(),
        strand_id: strand_id.clone(),
        stream_ref: arkret::StreamRef::from_scope(&scope_ref, None)?,
    };
    let delivery_store = crate::arkret_delivery::ArkretExecutionBindingStore::new(savfox_home);
    let retained = match delivery {
        Some(delivery) => {
            delivery_store
                .checkpoint_submission(delivery.checkpoint_id, &conversation, body)
                .await?
        }
        None => None,
    };
    let verify_private = |event: &arkret::Event| -> anyhow::Result<()> {
        if let Some((_, route, request, context)) = &private {
            client.require_private_reply_binding(&account, context, route, request, event)?;
        }
        Ok(())
    };
    let frozen = if let Some(retained) = retained {
        retained
    } else {
        let request = MessageCreateRequest {
            project_realm: realm_id_typed.clone(),
            scope_ref,
            strand_id: private_route
                .as_ref()
                .map(|route| route.3.to_string())
                .unwrap_or(strand_id),
            track_name: "discussion".to_owned(),
            body: body.to_owned(),
            actor_account_id: account.actor_account_id.clone(),
            thread_root_id: None,
            sidecar_exchange: sidecar_exchange.cloned(),
        };
        let mut event = build_message_create_event(&request)?;
        apply_direct_reply_authority(&crypto_store, realm_id, &mut event)?;
        if private.is_some() {
            verify_private(&event)?;
            crypto_store
                .ensure_sidecar_content_root(&event, &account, client.own_station()?)
                .await?;
            verify_private(&event)?;
        }
        // Encryption can advance the ratchet even if signing or enqueue fails.
        // Never start another authoring attempt past this point.
        if let Some(attempt) = attempt {
            attempt.begin_authoring()?;
        }
        apply_account_outbound_encryption(&crypto_store, &mut event, sidecar_exchange, delivery)?;
        let authored = savfox_channels::arkret::finalize_outbound_event(event)?;
        let key_ref = account
            .key_ref
            .as_ref()
            .context("runtime key is unavailable")?;
        let verification_method = account
            .verification_method
            .as_deref()
            .context("runtime verification method is unavailable")?;
        let frozen =
            garth::MessageAuthoringSession::from_authored_event(authored)?.sign_with(|event| {
                savfox_channels::arkret::sign_outbound_event_with_key(
                    event,
                    key_ref,
                    verification_method,
                )
                .map_err(|error| garth::Error::Protocol(error.to_string()))
            })?;
        match delivery {
            Some(delivery) => {
                delivery_store
                    .retain_checkpoint_submission(
                        delivery.checkpoint_id,
                        &conversation,
                        body,
                        frozen,
                    )
                    .await?
            }
            None => frozen,
        }
    };
    anyhow::ensure!(
        queued_message_matches_runtime(
            &frozen.request().submission.event,
            &account,
            &crypto_store,
        )?,
        "frozen producer submission no longer matches the configured runtime or encryption policy"
    );
    if let Some(context) = sidecar_exchange {
        // A concurrent checkpoint author can win with a different frozen original.
        verify_private(&frozen.request().submission.event)?;
        SidecarExchangeStore::for_account(savfox_home, &channel.id, &account.id)
            .retain_signed_response(
                &account.controller_account_id,
                context,
                &frozen.request().submission.event,
            )?;
    }
    let queued = frozen.into_queued_submission();
    let event_id = queued.event_id.clone();
    let outbound =
        OutboundEngine::new(outbound_store, garth::SystemClock).with_readback_on_uncertainty();
    persist_signed_reply(outbound.store().clone(), queued, sidecar_exchange.is_some()).await?;
    let committed = async {
        let options = arkret::http_client::ClientRequestOptions::default();
        loop {
            let client = service.current().await?;
            refresh_queued_replies(&outbound, &account, &crypto_store, &client).await?;
            let authority = garth::AuthorityClient::new(client.clone());
            let outcome = outbound
                .submit_next(&authority, &options, |request| {
                    check_queued_publication(request, &account, &crypto_store, &client)
                })
                .await?;
            let record = |item: &garth::SendQueueItem| -> anyhow::Result<()> {
                if let Some(context) = sidecar_exchange {
                    SidecarExchangeStore::for_account(savfox_home, &channel.id, &account.id)
                        .record_response_commit(
                            &account.controller_account_id,
                            context,
                            item.submission.primary_event(),
                            item.commit().context("committed response has no Commit")?,
                        )?;
                }
                Ok(())
            };
            if matches!(outcome, OutboundEngineOutcome::Idle) {
                let snapshot = outbound.snapshot().await?;
                let item = snapshot
                    .items
                    .iter()
                    .find(|item| item.event_id() == &event_id)
                    .context("durable queue lost the producer submission")?;
                if item.status == garth::SendQueueStatus::Committed && item.commit().is_some() {
                    record(item)?;
                    return Ok(event_id.to_string());
                }
                anyhow::bail!(
                    "producer submission is not committed; durable state is {:?}; attempts={}; transport_started={:?}",
                    item.status,
                    item.attempts,
                    item.transport_started
                );
            }
            if let Some(id) = submission_result(&event_id, outcome, record)? {
                return Ok(id);
            }
        }
    }
    .await
    .context(QueuedReply)?;
    // Never turn a post-commit cache failure into a second submission.
    if !conversation.private_exchange {
        let remember = async {
            if crypto_store.may_share_conversation_history(realm_id)? {
                delivery_store
                    .hydrate_event(
                        conversation,
                        crate::arkret_delivery::RemoteContextEvent {
                            event_id: committed.clone(),
                            sender_did: account.principal_id.clone(),
                            sender_kind: "agent".to_owned(),
                            received_at: arkret_canonical::Timestamp::now(),
                        },
                    )
                    .await?;
            }
            anyhow::Ok(())
        };
        if let Err(error) = remember.await {
            warn!(%error, "failed to record committed Arkret reply in shared history");
        }
    }
    Ok(committed)
}

async fn persist_signed_reply(
    queue_store: garth::FileStore,
    queued: garth::QueuedSubmission,
    private: bool,
) -> anyhow::Result<()> {
    let persist = async move {
        queue_store
            .mutate_outbound(move |queue| {
                if let Some(retained) = queue.get(&queued.event_id) {
                    if retained.request() != &queued.request {
                        return Err(garth::Error::Protocol(
                            "checkpoint differs from retained signed reply".into(),
                        ));
                    }
                    // Preserve its original outcome, including withdrawn or read-only.
                    Ok(())
                } else {
                    queue.enqueue(queued, arkret_canonical::Timestamp::now())
                }
            })
            .await
    };
    if private {
        // Dropping the deadline waiter must not cancel the local handoff of
        // the already signed bytes. Only the existing queue owns transport.
        tokio::spawn(async move {
            let result = persist.await;
            if result.is_err() {
                warn!("failed to persist signed private reply");
            }
            result
        })
        .await??;
    } else {
        persist.await?;
    }
    Ok(())
}

/// Other queued events can finish first. Only settle the caller's own reply.
fn submission_result(
    event_id: &EventId,
    outcome: OutboundEngineOutcome,
    record: impl FnOnce(&garth::SendQueueItem) -> anyhow::Result<()>,
) -> anyhow::Result<Option<String>> {
    match outcome {
        OutboundEngineOutcome::Committed { item, .. } if item.event_id() == event_id => {
            record(&item)?;
            Ok(Some(event_id.to_string()))
        }
        OutboundEngineOutcome::Rejected { item, reason_code } if item.event_id() == event_id => {
            anyhow::bail!("producer submission rejected: {reason_code}");
        }
        OutboundEngineOutcome::Failed { item, error, .. } if item.event_id() == event_id => {
            anyhow::bail!("producer submission failed: {error}");
        }
        OutboundEngineOutcome::Retry { item, .. }
            if item.event_id() == event_id
                && item.status == garth::SendQueueStatus::AwaitingConfirmation =>
        {
            anyhow::bail!(
                "previous Agent reply has an unknown outcome; awaiting an authenticated read of its original Event"
            );
        }
        OutboundEngineOutcome::Retry { item, delay } if item.event_id() == event_id => {
            anyhow::bail!(
                "producer submission remains durably queued for retry in {} ms",
                delay.as_millis()
            );
        }
        _ => Ok(None),
    }
}

fn apply_direct_reply_authority(
    crypto_store: &FileArkretCryptoStore,
    realm_id: &str,
    event: &mut arkret::Event,
) -> anyhow::Result<()> {
    if event.scope_ref.effective_scope_key()? != realm_id
        || !crypto_store.realm_is_direct_conversation(realm_id)?
    {
        return Ok(());
    }
    anyhow::ensure!(
        event.kind == arkret::EventKind::MessageCreate
            && event.scope_ref.effective_scope_key()? == realm_id
            && matches!(&event.scope_ref, arkret::ScopeRef::Realm { realm_id: scope } if scope.as_str() == realm_id),
        "Arkret direct reply must target its exact Realm message scope"
    );
    let binding = crypto_store
        .direct_conversation_binding_event_ref(realm_id)?
        .context("Arkret Direct Conversation is waiting for its accepted participant binding")?;
    anyhow::ensure!(
        event.authorization_ref.is_none()
            && !event
                .semantic_refs
                .iter()
                .any(|reference| reference.role == "direct_conversation_binding"),
        "Arkret reply already carries a participant authority"
    );
    event.authorization_ref = Some(
        arkret::AuthorizationRef::new(
            arkret_wire::AuthoritySourceId::DIRECT_CONVERSATION_PARTICIPANT_V1,
        )
        .map_err(anyhow::Error::msg)?,
    );
    event.semantic_refs.push(arkret::SemanticRef::new(
        binding.to_string(),
        "direct_conversation_binding",
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{queued_message_fixture, realm_id};
    use super::*;

    #[test]
    fn sidecar_reply_retry_pins_the_original_account_and_exchange() {
        let (account, event) = queued_message_fixture();
        let binding = || ReplyBinding {
            channel: "configured".into(),
            account: account.id.clone(),
            actor: account.actor_account_id.clone(),
            owner: account.controller_account_id.clone(),
            authorization: account.authorized_event_ref.clone(),
            scope: event.scope_ref.clone(),
            strand: message_strand(&event).unwrap(),
            route: SidecarReplyRoute {
                realm_id: realm_id(),
                strand_id: message_strand(&event).unwrap(),
            },
            context: SidecarExchangeContext {
                exchange_handle: "exchange".into(),
                request_event_id: event.event_id.to_string(),
                coordinator_assignment_event_id: None,
            },
            bound_account: Some(account.id.clone()),
            verification_method: account.verification_method.clone(),
        };
        let mut attempt = SidecarReplyAttempt::default();
        attempt.bind(binding()).unwrap();
        attempt.bind(binding()).unwrap();
        let mut changed = binding();
        changed.authorization = None;
        assert!(attempt.bind(changed).is_err());
        let mut changed = binding();
        changed.account.push_str("-changed");
        assert!(attempt.bind(changed).is_err());
        let mut changed = binding();
        changed.context.coordinator_assignment_event_id = Some(event.event_id.to_string());
        assert!(attempt.bind(changed).is_err());
        let mut changed = binding();
        changed.context.request_event_id.push_str("-changed");
        assert!(attempt.bind(changed).is_err());
        let mut changed = binding();
        changed.bound_account = None;
        assert!(attempt.bind(changed).is_err());
        attempt.begin_authoring().unwrap();
        assert!(!attempt.may_retry());
        assert!(attempt.bind(binding()).is_err());
        assert!(attempt.begin_authoring().is_err());
    }

    #[tokio::test]
    async fn sidecar_reply_retry_cancelling_the_waiter_keeps_the_signed_original() {
        use crate::arkret_delivery::tests::{canonical_conversation, frozen_submission};

        let home = tempfile::tempdir().unwrap();
        let store = garth::FileStore::open(home.path().join("account.json")).unwrap();
        let queued = frozen_submission(&canonical_conversation(), "reply", 1_790_000_000)
            .into_queued_submission();
        // Poll once on this current-thread runtime. The spawned file write
        // cannot run until after the deadline waiter has been dropped.
        let mut waiter = Box::pin(persist_signed_reply(store.clone(), queued.clone(), true));
        tokio::select! {
            biased;
            _ = &mut waiter => panic!("the local handoff must run independently"),
            () = std::future::ready(()) => {}
        }
        drop(waiter);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = store.outbound_snapshot().await.unwrap();
                if let Some(item) = snapshot.items.first() {
                    assert_eq!(snapshot.items.len(), 1);
                    assert_eq!(item.submission, queued);
                    assert_eq!(item.attempts, 0);
                    assert!(!item.transport_started);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn only_the_requested_submission_can_complete_the_send() {
        use crate::arkret_delivery::tests::{
            canonical_conversation, frozen_submission, native_test_signed_commit,
        };
        let frozen = frozen_submission(&canonical_conversation(), "reply", 1_790_000_000);
        let commit = Box::new(native_test_signed_commit(&frozen, 4));
        let mut queue = garth::SendQueue::default();
        queue
            .enqueue(
                frozen.into_queued_submission(),
                arkret_canonical::Timestamp::now(),
            )
            .unwrap();
        let item = Box::new(queue.snapshot().items.pop().unwrap());
        let id = item.event_id().clone();
        let other = EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [73; 32]);
        let committed = || OutboundEngineOutcome::Committed {
            item: item.clone(),
            commit: commit.clone(),
        };
        assert_eq!(
            submission_result(&other, committed(), |_| panic!("unrelated commit")).unwrap(),
            None
        );
        let mut recorded = false;
        let result = submission_result(&id, committed(), |sent| {
            recorded = true;
            assert_eq!(sent.event_id(), &id);
            Ok(())
        })
        .unwrap();
        assert!(recorded);
        assert_eq!(result, Some(id.to_string()));
        let failed = OutboundEngineOutcome::Failed {
            item,
            error: "offline".into(),
            problem: None,
            retry_after: None,
        };
        let error = submission_result(&id, failed, |_| panic!("failed send")).unwrap_err();
        assert_eq!(error.to_string(), "producer submission failed: offline");
    }

    #[tokio::test]
    async fn sidecar_reply_fails_closed_before_any_outbound_side_effect() {
        let home = std::env::temp_dir().join(format!(
            "savfox-arkret-sidecar-runtime-gate-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        let context = SidecarExchangeContext {
            exchange_handle: "01904100-0000-7000-8000-0000000000aa".to_owned(),
            request_event_id: "ak:event:01904100-0000-8000-8000-000000000031".to_owned(),
            coordinator_assignment_event_id: None,
        };
        let error = send_to_arkret_account(
            &home,
            realm_id().as_str(),
            Some("ak:strand:01904100-0000-8000-8000-000000000011"),
            "must not be sent",
            Some((&context, &mut SidecarReplyAttempt::default())),
            None,
            None,
            None,
        )
        .await
        .expect_err("Sidecar reply must fail closed for an unresolvable runtime");

        assert!(
            error.to_string().contains("saved_channel_config_id"),
            "unexpected error: {error:#}"
        );
        assert!(
            !home.exists(),
            "the outbound path must resolve and gate before any store side effect"
        );
    }

    #[test]
    fn direct_reply_freezes_exact_participant_binding_before_authoring() {
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::for_account(home.path(), "c1", "agent")
            .with_keyring_store(Arc::new(
                savfox_keyring_store::tests::MockKeyringStore::default(),
            ));
        let realm = realm_id();
        store
            .upsert_realm_policy(ArkretRealmCryptoPolicy {
                realm_id: realm.to_string(),
                content_encryption_floor: ArkretContentEncryptionFloor::E2eeRequired,
                encryption_profile: Some("mls_rfc9420".to_owned()),
                mls_group_id: None,
                source: "accepted_realm_create_direct_conversation".to_owned(),
                updated_at: arkret_canonical::Timestamp::now(),
            })
            .unwrap();
        let (_, mut event) = queued_message_fixture();
        event.producer_proof = None;
        let before = event.clone();
        let mut private = event.clone();
        private.scope_ref = arkret::ScopeRef::Realm {
            realm_id: arkret::RealmId::from_event_id(&EventId::from_digest(
                arkret::canonical::DigestSuite::Sha256,
                [55; 32],
            )),
        };
        let private_before = private.clone();
        apply_direct_reply_authority(&store, realm.as_str(), &mut private).unwrap();
        assert_eq!(private, private_before);
        assert!(apply_direct_reply_authority(&store, realm.as_str(), &mut event).is_err());
        assert_eq!(event, before);
        let reference = EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [19; 32]);
        let mut state = store.load().unwrap();
        state.direct_conversation_welcome_bindings.insert(realm.to_string(), serde_json::from_value(json!({
            "realm_id": realm, "strand_id": "unused-by-this-test", "binding_event_ref": reference,
        })).unwrap());
        store.save(&mut state).unwrap();
        // Welcome admission updates the encryption policy's source, but the
        // accepted binding still identifies this Realm as Direct Conversation.
        store
            .upsert_realm_policy(ArkretRealmCryptoPolicy {
                realm_id: realm.to_string(),
                content_encryption_floor: ArkretContentEncryptionFloor::E2eeRequired,
                encryption_profile: Some("mls_rfc9420".to_owned()),
                mls_group_id: None,
                source: "accepted_mls_welcome".to_owned(),
                updated_at: arkret_canonical::Timestamp::now(),
            })
            .unwrap();
        apply_direct_reply_authority(&store, realm.as_str(), &mut event).unwrap();
        assert_eq!(
            event.authorization_ref.as_ref().unwrap().as_str(),
            arkret_wire::AuthoritySourceId::DIRECT_CONVERSATION_PARTICIPANT_V1
        );
        assert_eq!(
            event.semantic_refs,
            vec![arkret::SemanticRef::new(
                reference.to_string(),
                "direct_conversation_binding"
            )]
        );
        assert!(event.semantic_refs[0].critical);
        assert!(apply_direct_reply_authority(&store, realm.as_str(), &mut event).is_err());
    }

    fn private_response_fixture() -> (SidecarExchangeContext, MessageCreateRequest) {
        let context = SidecarExchangeContext {
            exchange_handle: "01904100-0000-7000-8000-0000000000aa".to_owned(),
            request_event_id: arkret::EventId::from_digest(
                arkret::canonical::DigestSuite::Sha256,
                [0x31; 32],
            )
            .to_string(),
            coordinator_assignment_event_id: None,
        };
        let request = MessageCreateRequest {
            project_realm: realm_id(),
            scope_ref: arkret::ScopeRef::Realm {
                realm_id: arkret::RealmId::from_event_id(&arkret::EventId::from_digest(
                    arkret::canonical::DigestSuite::Sha256,
                    [0x51; 32],
                )),
            },
            strand_id: arkret::StrandId::from_event_id(&arkret::EventId::from_digest(
                arkret::canonical::DigestSuite::Sha256,
                [0x11; 32],
            ))
            .to_string(),
            track_name: "discussion".to_owned(),
            body: "final user-visible reply".to_owned(),
            actor_account_id: arkret::AccountId::new(
                arkret::DidCoreId::new(
                    "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG",
                )
                .unwrap(),
                arkret::DidCoreId::new("ak:did_core:webvh:z6mkfixture:station.example").unwrap(),
            ),
            thread_root_id: None,
            sidecar_exchange: Some(context.clone()),
        };
        (context, request)
    }

    #[test]
    fn sidecar_reply_fails_closed_without_exact_native_group() {
        let home = tempfile::tempdir().unwrap();
        let crypto_store = FileArkretCryptoStore::for_account(home.path(), "c1", "support")
            .with_keyring_store(Arc::new(
                savfox_keyring_store::tests::MockKeyringStore::default(),
            ));
        let (context, request) = private_response_fixture();
        let mut event = build_message_create_event(&request).expect("build");

        // The parent Realm policy cannot downgrade an independent private scope.
        let err =
            apply_account_outbound_encryption(&crypto_store, &mut event, Some(&context), None)
                .expect_err("missing native group must reject Sidecar exchange replies");
        assert!(
            err.to_string().contains("no local MLS group state"),
            "unexpected error: {err:#}"
        );
        assert!(!event.payload.contains_key("encrypted_metadata"));
        assert!(
            !serde_json::to_string(&event.payload)
                .unwrap()
                .contains("sidecar_exchange_binding"),
            "binding must never appear in plaintext payload"
        );
    }
}
