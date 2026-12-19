//! Typed producer authoring for Arkret message submissions.
//!
//! The governing Station assigns acceptance and order. Producer Events carry
//! neither an actor sequence nor a local authority/history checkpoint.

use anyhow::Context;
use arkret::signatures::{EventSigner, SignEventOptions, sign_event};
use arkret::{
    AccountId, ActorId, AuthoredEvent, ContentBlock, Did, Event, MessageCreatePayload, MessageId,
    ScopeRef, StrandId, TypedEventDraft, event_spec, project_did_to_core_id,
};

use super::sidecar::{SidecarExchangeContext, build_user_facing_response_metadata};

#[derive(Debug, Clone)]
pub struct MessageCreateRequest {
    pub scope_ref: ScopeRef,
    pub project_realm: arkret::RealmId,
    pub strand_id: String,
    pub track_name: String,
    pub body: String,
    pub actor_account_id: AccountId,
    pub thread_root_id: Option<MessageId>,
    /// Private exchange identity, validated here and mounted only in encrypted
    /// metadata by the encryption pipeline. It is never an outer Event ref.
    pub sidecar_exchange: Option<SidecarExchangeContext>,
}

/// Build current SDK producer content before encryption and final signing.
pub fn build_message_create_event(req: &MessageCreateRequest) -> anyhow::Result<Event> {
    anyhow::ensure!(
        matches!(req.scope_ref, ScopeRef::Realm { .. }),
        "message requires a live scope"
    );
    anyhow::ensure!(
        !req.body.trim().is_empty(),
        "MessageCreateRequest has empty body"
    );
    req.actor_account_id
        .validate()
        .context("invalid author AccountId")?;
    if let Some(exchange) = &req.sidecar_exchange {
        anyhow::ensure!(
            req.scope_ref.realm_id() != Some(&req.project_realm),
            "Sidecar exchange reply requires its exact Sidecar scope"
        );
        build_user_facing_response_metadata(exchange)?;
    }
    let strand = StrandId::new(req.strand_id.clone()).context("invalid message Strand id")?;
    let mut payload = MessageCreatePayload::with_content(
        strand,
        req.track_name.clone(),
        ContentBlock::text(req.body.clone()),
    );
    anyhow::ensure!(
        (req.scope_ref.realm_id() != Some(&req.project_realm)) == req.sidecar_exchange.is_some(),
        "private replies require a bound exchange"
    );
    if let Some(reply_to) = &req.thread_root_id {
        payload = payload.with_reply_to_id(reply_to.to_string());
    }
    let mut authored = TypedEventDraft::<event_spec::MessageCreate>::new(
        req.scope_ref.clone(),
        ActorId::account(req.actor_account_id.clone()),
        payload,
    )?
    .author_with_digest_suite(
        arkret_canonical::Timestamp::now(),
        match &req.scope_ref {
            ScopeRef::Realm { realm_id } => realm_id.digest_suite_code().digest_suite(),
            _ => anyhow::bail!("Message requires a live scope"),
        },
    )?
    .into_event();
    if let Some(exchange) = &req.sidecar_exchange {
        let mut parents = std::collections::BTreeSet::from([exchange.request_event_id.clone()]);
        parents.extend(exchange.coordinator_assignment_event_id.iter().cloned());
        for parent in parents {
            authored
                .semantic_refs
                .push(arkret::SemanticRef::new(parent, "after"));
        }
    }
    Ok(finalize_outbound_event(authored)?.into_event())
}

/// Finalize the content-bound identity after every payload mutation, including
/// encryption and the private exchange binding.
pub fn finalize_outbound_event(event: Event) -> anyhow::Result<AuthoredEvent> {
    let digest_suite = event.event_id.digest_suite_code().digest_suite();
    AuthoredEvent::finalize_with_digest_suite(event, digest_suite).map_err(anyhow::Error::from)
}

/// Attach the SDK producer proof only after checking the signer identity.
pub fn sign_outbound_event<S: EventSigner + ?Sized>(
    event: &mut AuthoredEvent,
    signer: &S,
) -> anyhow::Result<()> {
    let controller = signer
        .verification_method()
        .split_once('#')
        .filter(|(_, fragment)| !fragment.is_empty())
        .and_then(|(did, _)| Did::new(did.to_owned()).ok())
        .and_then(|did| project_did_to_core_id(&did).ok());
    anyhow::ensure!(
        event.actual_signer().signing_principal_id().is_some()
            && controller.as_ref() == event.actual_signer().signing_principal_id(),
        "outbound producer proof signer does not match the Event actor"
    );
    sign_event(event, signer, SignEventOptions::new()).map_err(anyhow::Error::from)?;
    event.verify_producer_proof_self_consistency(event.digest_suite())?;
    Ok(())
}

/// Load the configured key without synthesizing a DID from a stable core id.
pub fn sign_outbound_event_with_key(
    event: &mut AuthoredEvent,
    key_ref: &super::signer::ArkretKeyRef,
    verification_method: &str,
) -> anyhow::Result<()> {
    let signer = arkret::signatures::Ed25519DetachedJwsSigner::new(
        super::signer::load_ed25519_signing_key(key_ref)?,
        verification_method,
    );
    sign_outbound_event(event, &signer)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use arkret::signatures::Ed25519DetachedJwsSigner;
    use arkret::{DidCoreId, EventId, RealmId};
    use ed25519_dalek::SigningKey;

    use super::*;

    fn event_id(seed: u8) -> EventId {
        EventId::from_digest(super::super::DIGEST_SUITE, [seed; 32])
    }

    fn valid_request() -> MessageCreateRequest {
        MessageCreateRequest {
            project_realm: RealmId::from_event_id(&event_id(17)),
            scope_ref: ScopeRef::Realm {
                realm_id: RealmId::from_event_id(&event_id(17)),
            },
            strand_id: StrandId::from_event_id(&event_id(34)).to_string(),
            track_name: "discussion".to_owned(),
            body: "hello world".to_owned(),
            actor_account_id: AccountId::new(
                DidCoreId::new("ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG")
                    .unwrap(),
                DidCoreId::new("ak:did_core:web:station.example").unwrap(),
            ),
            thread_root_id: None,
            sidecar_exchange: None,
        }
    }

    fn exchange() -> SidecarExchangeContext {
        SidecarExchangeContext {
            exchange_id: "controller.private_exchange~001==".to_owned(),
            request_event_id: event_id(68).to_string(),
            coordinator_assignment_event_id: None,
        }
    }

    #[test]
    fn builds_typed_message_for_the_requested_strand() {
        let request = valid_request();
        let event = build_message_create_event(&request).unwrap();
        assert_eq!(event.kind, "ak.message.create");
        assert_eq!(event.scope_ref, request.scope_ref);
        assert_eq!(
            event.actor_id.as_account_id(),
            Some(&request.actor_account_id)
        );
        assert_eq!(event.payload["content"]["body"], "hello world");
        assert_eq!(event.payload["track_name"], "discussion");
        assert_eq!(event.payload["strand_id"], request.strand_id);
    }

    #[test]
    fn rejects_genesis_scope_or_invalid_strand_or_empty_body() {
        let mut request = valid_request();
        request.scope_ref = ScopeRef::RealmGenesis;
        assert!(build_message_create_event(&request).is_err());
        request = valid_request();
        request.strand_id.clear();
        assert!(build_message_create_event(&request).is_err());
        request = valid_request();
        request.body = "   ".to_owned();
        assert!(build_message_create_event(&request).is_err());
    }

    #[test]
    fn sidecar_exchange_requires_exact_private_scope() {
        let mut request = valid_request();
        request.sidecar_exchange = Some(exchange());
        let error = build_message_create_event(&request).unwrap_err();
        assert!(error.to_string().contains("exact Sidecar scope"));
        request.scope_ref = ScopeRef::Realm {
            realm_id: RealmId::from_event_id(&event_id(85)),
        };
        let event = build_message_create_event(&request).unwrap();
        assert_eq!(event.scope_ref, request.scope_ref);
        assert_eq!(
            event.semantic_refs,
            vec![arkret::SemanticRef::new(
                exchange().request_event_id,
                "after"
            )]
        );
        let wire = serde_json::to_string(&event).unwrap();
        assert!(!wire.contains("sidecar_exchange_binding"));
        assert!(!wire.contains(&exchange().exchange_id));
    }

    #[test]
    fn message_reply_uses_sdk_message_identity() {
        let mut request = valid_request();
        let reply = MessageId::from_event_id(&event_id(102));
        request.thread_root_id = Some(reply.clone());
        let event = build_message_create_event(&request).unwrap();
        assert_eq!(event.payload["reply_to_id"], reply.to_string());
        assert!(!event.payload.contains_key("thread_root_id"));
    }

    #[test]
    fn final_producer_proof_covers_mutated_payload_and_final_identity() {
        let mut event = build_message_create_event(&valid_request()).unwrap();
        event.payload.get_mut("content").unwrap()["body"] = serde_json::json!("final body");
        let mut authored = finalize_outbound_event(event).unwrap();
        let signer = Ed25519DetachedJwsSigner::new(
            SigningKey::from_bytes(&[41; 32]),
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1",
        );
        sign_outbound_event(&mut authored, &signer).unwrap();
        authored.verify_identity().unwrap();
        let public_key = arkret::signatures::PublicKeyMaterial::Ed25519Raw {
            bytes: signer.verifying_key().to_bytes().to_vec(),
        };
        let verify = |event: &Event| {
            let bytes =
                arkret::canonical::canonical_json_bytes(&event.digest_payload().unwrap()).unwrap();
            arkret::signatures::verify_ed25519_detached_jws_proof_with_digest_suite(
                event.producer_proof.as_ref().unwrap(),
                &bytes,
                event.actual_signer(),
                &public_key,
                event.event_id.digest_suite_code().digest_suite(),
            )
        };
        let mut changed = authored.into_event();
        verify(&changed).unwrap();
        changed.payload.get_mut("content").unwrap()["body"] = serde_json::json!("tampered body");
        assert!(verify(&changed).is_err());
    }

    #[test]
    fn wrong_signer_is_rejected_before_attaching_a_proof() {
        let event = build_message_create_event(&valid_request()).unwrap();
        let mut authored = finalize_outbound_event(event).unwrap();
        let signer = Ed25519DetachedJwsSigner::new(
            SigningKey::from_bytes(&[42; 32]),
            "did:web:another-agent.example#runtime-1",
        );
        assert!(sign_outbound_event(&mut authored, &signer).is_err());
        assert!(authored.producer_proof.is_none());
    }

    #[test]
    fn admission_wrapper_rejects_unsigned_and_preserves_exact_signed_event() {
        let inner = arkret::http_client::ClientBuilder::new(
            url::Url::parse("https://station.example").unwrap(),
        )
        .build()
        .unwrap();
        let client = super::super::client::ArkretHttpClient::from_inner(inner);
        let event = build_message_create_event(&valid_request()).unwrap();
        let mut authored = finalize_outbound_event(event).unwrap();
        let context = arkret::ProducerVerificationContext {
            actor: arkret::ActorId::account(valid_request().actor_account_id),
            verification_method: arkret::DidUrl::new(
                "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1".to_owned(),
            )
            .unwrap(),
            public_key: arkret::signatures::PublicKeyMaterial::Ed25519Raw {
                bytes: SigningKey::from_bytes(&[43; 32])
                    .verifying_key()
                    .to_bytes()
                    .to_vec(),
            },
            digest_suite: arkret::DigestSuite::Sha256,
        };
        assert!(client.prepare_submission(&authored, &context).is_err());
        let signer = Ed25519DetachedJwsSigner::new(
            SigningKey::from_bytes(&[43; 32]),
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1",
        );
        sign_outbound_event(&mut authored, &signer).unwrap();
        let submission = client.prepare_submission(&authored, &context).unwrap();
        assert_eq!(&submission.event, authored.event());
        assert!(submission.approval_signatures.is_none());
        let wire = serde_json::to_value(submission).unwrap();
        assert_eq!(wire.as_object().unwrap().len(), 1);
        assert!(wire.get("event").is_some());
    }
}
