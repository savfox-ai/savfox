//! Thin wrapper around [`arkret::http_client::Client`] for Arkret agent traffic.
//!
//! All HTTP / retry / canonical-bytes / NDJSON line splitting logic lives in
//! the upstream SDK; this type only exists so the gateway runtime never has
//! to think about constructing the underlying client.
//!
//! Agent mode uses `agent_key_proof` to mint a short-lived
//! `ak.session.grant`, then presents that grant with a fresh DPoP proof on
//! every protected self-surface call.

use std::sync::{Arc, Mutex};

use anyhow::Context;
#[cfg(test)]
use arkret::KeyPackagesClaimServiceBinding;
use arkret::http_client::{Auth, Client, ClientBuilder, DpopAuth};
use arkret::sync::AccountSubscribeParameters;
use arkret::{
    AgentSessionGrantRefreshRequestBody, AgentSessionGrantSigningInput, AgentSessionGrantTarget,
    AgentSessionRefreshProof, AgentSessionRefreshProofContext, AuthoredEvent,
    AuthoritySubmitRequestBody, AuthoritySubmitResponseBody, Base64UrlString, DidCoreId, DidUrl,
    EventAdmissionSubmission, EventId, KeyPackagesClaimRequestBody, KeyPackagesClaimResponseBody,
    NonEmptyString, PeerKeyPackageClaimPurpose, PeerKeyPackageRequesterAuthorization, RealmId,
    ServiceDescribe, SessionGrantRefreshRequestBody, StrandId, UnsignedAgentSessionRefreshProof,
};
use ed25519_dalek::{Signer as _, SigningKey};
use garth::session::BoxSessionFuture;
use garth::{
    AuthenticatedTransportFactory, NoopSessionGrantStore, SessionEngine, SessionGrantState,
    SessionGrantTransport, SessionRefreshOptions, SessionTransportProvider,
};
use url::Url;

use super::config::ArkretAccountConfig;
use super::signer::{ArkretKeyRef, load_ed25519_signing_key};
mod history;
mod replacement;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod mls_claim_tests;

#[derive(Debug, Clone, Copy)]
pub enum InventoryStage {
    Preparation,
    Inventory,
    Save,
}

impl std::fmt::Display for InventoryStage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Preparation => "read preparation",
            Self::Inventory => "read inventory",
            Self::Save => "save recovery state",
        })
    }
}

const SESSION_GRANT_PATH: &str = "/_arkret/gate/account/session-grants";

#[derive(Clone)]
#[allow(missing_debug_implementations)]
pub struct ArkretHttpClient {
    sidecar_sources: Arc<std::collections::BTreeMap<RealmId, RealmId>>,
    private_exchanges: Option<super::sidecar::SidecarExchangeStore>,
    pub(super) inner: Client,
    own_station: Option<arkret::http_client::own_station_results::OwnStationStateClient>,
    session_provider: Option<ArkretAgentSessionProvider>,
    station_binding: Option<arkret::StationConnectionBinding>,
}

#[derive(Clone)]
#[allow(missing_debug_implementations)]
pub struct AgentSessionGrantTransport {
    grant_base_url: Url,
    bootstrap: Client,
    dpop_signing_key: Arc<SigningKey>,
    issuer_id: DidCoreId,
    issued: Arc<Mutex<std::collections::BTreeMap<arkret::SessionGrantRef, AcceptedAgentIssue>>>,
}

/// Local provenance of a real public issuance response, never issuer-private metadata.
#[derive(Clone)]
struct AcceptedAgentIssue {
    request: arkret::AgentSessionGrantRequestBody,
    outcome: arkret::SessionGrantResponseBody,
}

impl AgentSessionGrantTransport {
    fn holder_public_key(&self) -> garth::Result<arkret::CanonicalSessionPublicJwk> {
        Ok(arkret::CanonicalSessionPublicJwk::new(
            serde_json::to_string(&arkret::signatures::JsonWebKey::from_ed25519_verifying_key(
                &self.dpop_signing_key.verifying_key(),
            ))?,
        )?)
    }

    fn accept_issue(
        &self,
        request: arkret::AgentSessionGrantRequestBody,
        outcome: arkret::SessionGrantResponseBody,
    ) -> garth::Result<()> {
        request.validate()?;
        outcome.validate_binding(
            &self.issuer_id,
            &request.agent_account_id,
            &request.proof.audience_id,
            &self.holder_public_key()?,
            arkret_canonical::Timestamp::now(),
        )?;
        if outcome.device_id.is_some()
            || outcome.previous_session_grant_id.is_some()
            || !savfox_channel_contract::arkret::session_scope_matches_request(
                &request.requested_scope,
                &outcome.granted_scope,
            )
        {
            return Err(garth::Error::Protocol(
                "Agent issuance changed its signed scope or holder kind".into(),
            ));
        }
        let key = outcome.grant_ref();
        let mut issued = self
            .issued
            .lock()
            .map_err(|_| garth::Error::Protocol("Agent issuance source lock poisoned".into()))?;
        if let Some(old) = issued.get(&key)
            && (old.outcome != outcome
                || arkret::canonical::canonical_json_bytes(&old.request)?
                    != arkret::canonical::canonical_json_bytes(&request)?)
        {
            return Err(garth::Error::Protocol(
                "Agent issuance ref has conflicting authenticated outcomes".into(),
            ));
        }
        issued.insert(key, AcceptedAgentIssue { request, outcome });
        Ok(())
    }

    fn accept_refresh_outcome(
        &self,
        prior: &AcceptedAgentIssue,
        outcome: arkret::SessionGrantResponseBody,
    ) -> garth::Result<()> {
        outcome.validate_refresh_binding(&prior.outcome, arkret_canonical::Timestamp::now())?;
        let key = outcome.grant_ref();
        let predecessor = prior.outcome.grant_ref();
        let request_bytes = arkret::canonical::canonical_json_bytes(&prior.request)?;
        let mut issued = self
            .issued
            .lock()
            .map_err(|_| garth::Error::Protocol("Agent issuance source lock poisoned".into()))?;
        let Some(held_prior) = issued.get(&predecessor) else {
            return Err(garth::Error::Protocol(
                "Late Agent refresh no longer has its retained predecessor source".into(),
            ));
        };
        if held_prior.outcome != prior.outcome
            || arkret::canonical::canonical_json_bytes(&held_prior.request)? != request_bytes
        {
            return Err(garth::Error::Protocol(
                "Agent refresh predecessor source changed during issuer IO".into(),
            ));
        }
        if issued.iter().any(|(reference, source)| {
            source.outcome.issuer_id == prior.outcome.issuer_id
                && source.outcome.previous_session_grant_id.as_ref()
                    == Some(&prior.outcome.session_grant_id)
                && (reference != &key || source.outcome != outcome)
        }) {
            return Err(garth::Error::Protocol(
                "Agent refresh predecessor has conflicting authenticated successors".into(),
            ));
        }
        if let Some(old) = issued.get(&key)
            && old.outcome != outcome
        {
            return Err(garth::Error::Protocol(
                "Agent refresh ref has conflicting authenticated outcomes".into(),
            ));
        }
        // Keep the exact predecessor for replay, plus its current successor.
        // A late result must pass the retained-predecessor guard before pruning.
        let mut remove = Vec::new();
        for (reference, source) in issued.iter() {
            if reference != &predecessor
                && reference != &key
                && arkret::canonical::canonical_json_bytes(&source.request)? == request_bytes
            {
                remove.push(reference.clone());
            }
        }
        for reference in remove {
            issued.remove(&reference);
        }
        issued.insert(
            key,
            AcceptedAgentIssue {
                request: prior.request.clone(),
                outcome,
            },
        );
        Ok(())
    }

    fn accepted_state(&self, state: &SessionGrantState) -> garth::Result<AcceptedAgentIssue> {
        let source = self
            .issued
            .lock()
            .map_err(|_| garth::Error::Protocol("Agent issuance source lock poisoned".into()))?
            .get(&state.grant_ref)
            .cloned()
            .ok_or_else(|| {
                garth::Error::Protocol(
                    "Agent grant has no authenticated public issuance source".into(),
                )
            })?;
        let outcome = &source.outcome;
        if state.account_id != outcome.account_id
            || state.device_id != outcome.device_id
            || state.session_grant != outcome.session_grant
            || state.expires_at != outcome.expires_at
            || state.audience_id != outcome.audience_id
            || state.granted_scope != outcome.granted_scope
            || state.session_public_key != outcome.session_public_key.as_str()
            || state.dpop_jkt != outcome.session_public_key.thumbprint_sha256()?
        {
            return Err(garth::Error::Protocol(
                "Agent state differs from its authenticated public issuance".into(),
            ));
        }
        Ok(source)
    }
}

impl SessionGrantTransport for AgentSessionGrantTransport {
    fn issue_session_grant<'a>(
        &'a self,
        request: arkret::SessionGrantRequestBody,
    ) -> BoxSessionFuture<'a, arkret::SessionGrantResponseBody> {
        Box::pin(async move {
            let arkret::SessionGrantRequestBody::Agent(intent) = &request else {
                return Err(garth::Error::Protocol(
                    "Agent transport requires a signed Agent issue intent".into(),
                ));
            };
            let outcome = self.bootstrap.auth_issue_session_grant(&request).await?;
            self.accept_issue(intent.clone(), outcome.clone())?;
            Ok(outcome)
        })
    }

    fn refresh_session_grant<'a>(
        &'a self,
        request: arkret::SessionGrantRefreshRequestBody,
    ) -> BoxSessionFuture<'a, arkret::SessionGrantResponseBody> {
        Box::pin(async move {
            let SessionGrantRefreshRequestBody::Agent(intent) = &request else {
                return Err(garth::Error::Protocol(
                    "Agent transport requires an Agent refresh proof".into(),
                ));
            };
            // Match the signed digest to exactly one locally accepted predecessor.
            // Its secret travels only in the DPoP-bound Authorization field.
            let prior = {
                let issued = self.issued.lock().map_err(|_| {
                    garth::Error::Protocol("Agent issuance source lock poisoned".into())
                })?;
                let mut matches = issued
                    .values()
                    .filter(|source| intent.validate(&source.outcome.session_grant).is_ok());
                let prior = matches.next().cloned().ok_or_else(|| {
                    garth::Error::Protocol(
                        "Agent refresh has no authenticated predecessor issuance".into(),
                    )
                })?;
                if matches.next().is_some() {
                    return Err(garth::Error::Protocol(
                        "Ambiguous Agent refresh predecessor".into(),
                    ));
                }
                prior
            };
            let client = build_dpop_client(
                self.grant_base_url.clone(),
                Arc::clone(&self.dpop_signing_key),
                prior.outcome.session_grant.as_str().to_owned(),
            )?;
            if intent.agent_account_id != prior.request.agent_account_id
                || intent.agent_key_authorization_ref != prior.request.agent_key_authorization_ref
                || intent.agent_session_refresh_proof.verification_method
                    != prior.request.proof.verification_method
                || intent.agent_session_refresh_proof.audience_id != prior.outcome.audience_id
            {
                return Err(garth::Error::Protocol(
                    "Agent refresh changed its accepted runtime intent".into(),
                ));
            }
            let outcome = client.auth_refresh_session_grant(&request).await?;
            self.accept_refresh_outcome(&prior, outcome.clone())?;
            Ok(outcome)
        })
    }
}

#[derive(Clone)]
#[allow(missing_debug_implementations)]
pub struct AgentAuthenticatedTransportFactory {
    base_url: Url,
    account_id: arkret::AccountId,
    runtime_fence: Arc<dyn Fn() -> bool + Send + Sync>,
    agent_key_authorization_ref: EventId,
    runtime_signing_key: Arc<SigningKey>,
    dpop_signing_key: Arc<SigningKey>,
    dpop_jkt: String,
    verification_method: DidUrl,
    requested_scope: Vec<String>,
    session_transport: AgentSessionGrantTransport,
    content_realm: Option<RealmId>,
    reply_strand: Option<StrandId>,
    content_sessions: Option<Arc<AgentContentSessions>>,
    key_scope: Arc<
        std::sync::OnceLock<arkret_models_collaboration::events_payloads::agent::AgentKeyScope>,
    >,
}

#[derive(Default)]
struct PendingContentSession {
    request: Option<arkret::SessionGrantRequestBody>,
    engine: Option<SessionEngine<AgentSessionGrantTransport>>,
}

#[derive(Default)]
struct AgentContentSessions {
    private_writers:
        Mutex<std::collections::BTreeMap<RealmId, Arc<tokio::sync::Mutex<PendingContentSession>>>>,
    replies: Mutex<
        std::collections::BTreeMap<
            (RealmId, StrandId),
            Arc<tokio::sync::Mutex<PendingContentSession>>,
        >,
    >,
    realms:
        Mutex<std::collections::BTreeMap<RealmId, Arc<tokio::sync::Mutex<PendingContentSession>>>>,
}

fn content_actions_cover(actions: &[String], reply_strand: Option<&StrandId>) -> bool {
    if reply_strand.is_some() {
        actions.iter().any(|v| v == "ak.message.create")
            && actions
                .iter()
                .any(|v| v == arkret::ServiceOperationId::SELF_EVENTS_COMMAND_SUBMIT_V1)
    } else {
        actions.iter().any(|v| v == "ak.event.read")
    }
}

fn history_actions_cover(actions: &[String]) -> bool {
    content_actions_cover(actions, None)
        && actions
            .iter()
            .any(|op| op == arkret::ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1)
}

fn private_submission_actions_cover(actions: &[String]) -> bool {
    content_actions_cover(actions, None)
        && actions
            .iter()
            .any(|a| a == arkret_wire::CapabilityActionId::SIDECAR_WRITE)
        && actions
            .iter()
            .any(|a| a == arkret::ServiceOperationId::SELF_EVENTS_COMMAND_SUBMIT_V1)
}

fn reply_selector<'a>(
    scope: &arkret::ScopeRef,
    realm: &RealmId,
    strand: &'a StrandId,
    realm_actions: &[String],
) -> Option<&'a StrandId> {
    // Strand selectors are only valid on the public project route.
    (scope.realm_id() == Some(realm) && !content_actions_cover(realm_actions, Some(strand)))
        .then_some(strand)
}

fn mint_agent_session_refresh_proof(
    state: &SessionGrantState,
    agent_key_authorization_ref: &EventId,
    verification_method: &DidUrl,
    signing_key: &SigningKey,
) -> garth::Result<AgentSessionRefreshProof> {
    let request_canonical_digest = arkret::agent_session_refresh_request_digest(
        &state.session_grant,
        &state.account_id,
        agent_key_authorization_ref,
        &state.audience_id,
        verification_method,
    )
    .map_err(|error| garth::Error::Protocol(error.to_string()))?;
    let issued_at = arkret_canonical::Timestamp::now();
    let expires_at = issued_at + jiff::SignedDuration::from_secs(60);
    let unsigned = UnsignedAgentSessionRefreshProof {
        context: AgentSessionRefreshProofContext::V1,
        request_canonical_digest,
        audience_id: state.audience_id.clone(),
        issued_at,
        expires_at,
        verification_method: verification_method.clone(),
    };
    let signing_bytes = unsigned
        .canonical_signing_bytes()
        .map_err(|error| garth::Error::Protocol(error.to_string()))?;
    let signature = Base64UrlString::new(arkret::base64url_encode(
        signing_key.sign(&signing_bytes).to_bytes(),
    ))
    .map_err(|error| garth::Error::Protocol(error.to_owned()))?;
    unsigned
        .attach_signature(signature)
        .map_err(|error| garth::Error::Protocol(error.to_string()))
}

fn generate_session_dpop_signing_key() -> SigningKey {
    SigningKey::from_bytes(&rand::random::<[u8; 32]>())
}

fn sign_agent_session_request(
    request: AgentSessionGrantSigningInput,
    signing_key: &SigningKey,
) -> anyhow::Result<arkret::SessionGrantRequestBody> {
    let proof = arkret::AgentSessionGrantProof {
        proof_kind: arkret::AgentSessionGrantProofKind::AgentKeyProof,
        holder_jkt: request.target.holder_jkt.clone(),
        issuer_id: request.target.issuer_id.clone(),
        operation: arkret_wire::ServiceOperationId::GATE_ACCOUNT_SESSION_GRANT_COMMAND_ISSUE_V1
            .to_owned(),
        http_method: "POST".into(),
        canonical_target_uri: request.target.canonical_target_uri.clone(),
        challenge: request.proof.challenge.clone(),
        request_canonical_digest: request.canonical_request_digest()?,
        audience_id: request.proof.audience_id.clone(),
        issued_at: request.proof.issued_at,
        expires_at: request.proof.expires_at,
        verification_method: request.proof.verification_method.clone(),
        signature: String::new(),
    };
    let signing_bytes = proof.canonical_signing_bytes()?;
    let signature = NonEmptyString::new(arkret::base64url_encode(
        signing_key.sign(&signing_bytes).to_bytes(),
    ))
    .map_err(anyhow::Error::msg)?;
    Ok(request.attach_signature(signature)?)
}

impl AgentAuthenticatedTransportFactory {
    /// Exact Agent key used for this holder-bound login, independent of DPoP.
    pub fn runtime_verifying_key(&self) -> [u8; 32] {
        self.runtime_signing_key.verifying_key().to_bytes()
    }

    /// Validate the retained public grant and the already accepted runtime identity.
    pub fn require_runtime_binding(
        &self,
        state: &SessionGrantState,
        account: &arkret::AccountId,
        verification_method: &str,
        authorization_ref: &str,
    ) -> garth::Result<()> {
        self.build(state)?;
        if &self.account_id != account
            || self.verification_method.as_str() != verification_method
            || self.agent_key_authorization_ref.as_str() != authorization_ref
        {
            return Err(garth::Error::Protocol(
                "Agent session differs from the accepted runtime binding".into(),
            ));
        }
        Ok(())
    }

    fn fresh_content_request(
        &self,
        realm: &RealmId,
        strand: Option<&StrandId>,
    ) -> anyhow::Result<arkret::SessionGrantRequestBody> {
        anyhow::ensure!((self.runtime_fence)(), "Agent runtime was replaced");
        let proof = arkret::dpop::build_dpop_proof(
            &arkret::dpop::DpopProofRequest::new(
                "POST",
                joined_htu(&self.session_transport.grant_base_url, SESSION_GRANT_PATH)?,
            ),
            &self.dpop_signing_key,
        )?;
        anyhow::ensure!(proof.jkt == self.dpop_jkt, "Agent content holder changed");
        let issued_at = arkret_canonical::Timestamp::now();
        let unsigned = AgentSessionGrantSigningInput::new(
            self.account_id.clone(),
            self.requested_scope.clone(),
            self.agent_key_authorization_ref.clone(),
            arkret::RequestedAgentSessionGrantScope {
                realm_ids: strand
                    .is_none()
                    .then(|| realm.clone())
                    .into_iter()
                    .collect(),
                strand_ids: strand.cloned().into_iter().collect(),
                track_names: Vec::new(),
            },
            AgentSessionGrantTarget {
                holder_jkt: proof.jkt,
                issuer_id: self.session_transport.issuer_id.clone(),
                canonical_target_uri: joined_htu(
                    &self.session_transport.grant_base_url,
                    SESSION_GRANT_PATH,
                )?,
            },
            arkret::AgentSessionGrantProofInput {
                challenge: arkret::base64url_encode(rand::random::<[u8; 32]>()),
                audience_id: self.account_id.station_id.clone(),
                issued_at,
                expires_at: issued_at + jiff::SignedDuration::from_mins(5),
                verification_method: self.verification_method.clone(),
            },
        )?;
        sign_agent_session_request(unsigned, &self.runtime_signing_key)
    }

    /// Install the immutable scope only from the verified Event bound to this factory.
    pub fn bind_runtime_ceiling(&self, view: &arkret::AgentRuntimeSelfView) -> anyhow::Result<()> {
        use arkret_models_collaboration::events_payloads::agent::AgentKeyAuthorizePayload;
        let event = view
            .current_key_authorization
            .reducer_input()
            .context("withheld runtime authority")?;
        let payload = AgentKeyAuthorizePayload::try_from(event)?;
        anyhow::ensure!(
            view.agent_account_id == self.account_id
                && view.verification_method == self.verification_method
                && event.event_id == self.agent_key_authorization_ref
                && view.authorized_event_ref == event.event_id
                && payload.agent_key_scope.constraints.is_empty()
                && payload
                    .audience
                    .iter()
                    .any(|id| id == self.account_id.station_id.as_str()),
            "Agent authorization does not match this transport or requires unsupported constraints"
        );
        let scope = payload.agent_key_scope;
        anyhow::ensure!(
            self.key_scope.get_or_init(|| scope.clone()) == &scope,
            "Agent key ceiling changed within an authorization"
        );
        Ok(())
    }

    fn require_runtime_resource(
        &self,
        realm: &RealmId,
        strand: Option<&StrandId>,
    ) -> anyhow::Result<()> {
        use arkret_models_collaboration::agent_scope::agent_session_scope_within_key;
        use arkret_models_collaboration::events_payloads::agent::AgentKeyScope;
        let ceiling = self
            .key_scope
            .get()
            .context("No verified runtime scope for content")?;
        let resource = match strand {
            Some(id) => serde_json::json!({"kind":"strand","realm_id":realm,"resource_ref":id}),
            None => serde_json::json!({"kind":"realm","realm_id":realm}),
        };
        let selected: AgentKeyScope = serde_json::from_value(
            serde_json::json!({"actions":self.requested_scope,"resources":[resource]}),
        )?;
        anyhow::ensure!(
            agent_session_scope_within_key(ceiling, &selected),
            "Resource or action exceeds the signed Agent key scope"
        );
        Ok(())
    }

    async fn content_provider(
        &self,
        realm: &RealmId,
        strand: Option<&StrandId>,
    ) -> anyhow::Result<ArkretAgentSessionProvider> {
        self.issue_content(realm, strand, false).await
    }

    async fn issue_content(
        &self,
        realm: &RealmId,
        strand: Option<&StrandId>,
        private: bool,
    ) -> anyhow::Result<ArkretAgentSessionProvider> {
        anyhow::ensure!((self.runtime_fence)(), "Agent runtime was replaced");
        self.require_runtime_resource(realm, strand)?;
        if private {
            anyhow::ensure!(
                strand.is_none()
                    && self
                        .requested_scope
                        .iter()
                        .any(|a| a == arkret_wire::CapabilityActionId::SIDECAR_WRITE),
                "private replies require explicit runtime approval"
            );
        }
        let sessions = self
            .content_sessions
            .as_ref()
            .context("Agent content issuer is unavailable")?;
        let entry = if private {
            let mut writers = sessions
                .private_writers
                .lock()
                .map_err(|_| anyhow::anyhow!("Agent private session lock poisoned"))?;
            Arc::clone(writers.entry(realm.clone()).or_default())
        } else if let Some(strand) = strand {
            let mut replies = sessions
                .replies
                .lock()
                .map_err(|_| anyhow::anyhow!("Agent reply session lock poisoned"))?;
            Arc::clone(replies.entry((realm.clone(), strand.clone())).or_default())
        } else {
            let mut realms = sessions
                .realms
                .lock()
                .map_err(|_| anyhow::anyhow!("Agent content session lock poisoned"))?;
            Arc::clone(realms.entry(realm.clone()).or_default())
        };
        // Independent resources never hold a common lock during issuer IO.
        let mut entry = entry.lock().await;
        let factory = Self {
            content_realm: Some(realm.clone()),
            reply_strand: strand.cloned(),
            ..self.clone()
        };
        let refresh = SessionRefreshOptions {
            request: None,
            expected_dpop_jkt: Some(self.dpop_jkt.clone()),
        };
        if let Some(engine) = &entry.engine {
            if engine.current_state().is_some_and(|state| {
                (state.expires_at > arkret_canonical::Timestamp::now()
                    || state.pending_refresh.is_some())
                    && content_actions_cover(&state.granted_scope, strand)
                    && (!private
                        || state
                            .granted_scope
                            .iter()
                            .any(|a| a == arkret_wire::CapabilityActionId::SIDECAR_WRITE))
            }) {
                return Ok(SessionTransportProvider::new(
                    engine.clone(),
                    factory,
                    refresh,
                ));
            }
            // A narrowed ceiling or expired grant cannot be refreshed into
            // content access. Leave it immutable and issue under current authority.
            entry.engine = None;
            entry.request = None;
        }
        if entry.request.is_none() {
            entry.request = Some(self.fresh_content_request(realm, strand)?);
        }
        let request = entry
            .request
            .as_ref()
            .expect("content intent installed")
            .clone();
        let engine = SessionEngine::new(self.session_transport.clone());
        if let Err(error) = engine.login_request(request, garth::SystemClock).await {
            // Explicit non-acceptance permits a new issue intent after authority
            // changes. Unknown transport/503 outcomes retain the original proof.
            if matches!(&error, garth::Error::Api { status: 403, .. }) {
                entry.request = None;
            }
            return Err(agent_session_exchange_error(error));
        }
        // A completed, narrowed grant stays immutable. A later authority
        // change requires a new issue intent, never refresh of this response.
        entry.request = None;
        let state = engine
            .current_state()
            .context("Agent content issue returned no grant")?;
        factory.build(&state)?;
        let provider = SessionTransportProvider::new(engine.clone(), factory, refresh);
        entry.engine = Some(engine);
        Ok(provider)
    }
}

impl AuthenticatedTransportFactory for AgentAuthenticatedTransportFactory {
    type Transport = Client;

    fn build(&self, state: &SessionGrantState) -> garth::Result<Self::Transport> {
        let source = self.session_transport.accepted_state(state)?;
        if source.request.agent_key_authorization_ref != self.agent_key_authorization_ref
            || source.request.proof.verification_method != self.verification_method
            || state.dpop_jkt != self.dpop_jkt
        {
            return Err(garth::Error::Protocol(
                "Agent observation has another runtime authorization or DPoP key".into(),
            ));
        }
        if !(self.runtime_fence)()
            || state.account_id != self.account_id
            || state.audience_id != self.account_id.station_id
            || state.expires_at <= arkret_canonical::Timestamp::now()
            || !savfox_channel_contract::arkret::session_scope_matches_request(
                &self.requested_scope,
                &state.granted_scope,
            )
        {
            return Err(garth::Error::Protocol(
                "Agent session grant expired, widened scope, or omitted the runtime floor"
                    .to_owned(),
            ));
        }
        if let Some(realm) = &self.content_realm
            && (!source.request.agent_scope_request.track_names.is_empty()
                || !content_actions_cover(&state.granted_scope, self.reply_strand.as_ref())
                || match self.reply_strand.as_ref() {
                    Some(strand) => {
                        !source.request.agent_scope_request.realm_ids.is_empty()
                            || source.request.agent_scope_request.strand_ids.as_slice()
                                != std::slice::from_ref(strand)
                    }
                    None => {
                        !source.request.agent_scope_request.strand_ids.is_empty()
                            || source.request.agent_scope_request.realm_ids.as_slice()
                                != std::slice::from_ref(realm)
                    }
                })
        {
            return Err(garth::Error::Protocol(
                "Agent content grant differs from its original exact resource intent".into(),
            ));
        }
        build_dpop_client(
            self.base_url.clone(),
            Arc::clone(&self.dpop_signing_key),
            state.session_grant.as_str().to_owned(),
        )
    }

    fn refresh_options(
        &self,
        state: &SessionGrantState,
        _fallback: &SessionRefreshOptions,
    ) -> garth::Result<SessionRefreshOptions> {
        let source = self.session_transport.accepted_state(state)?;
        if source.request.agent_key_authorization_ref != self.agent_key_authorization_ref
            || source.request.proof.verification_method != self.verification_method
            || state.dpop_jkt != self.dpop_jkt
        {
            return Err(garth::Error::Protocol(
                "Agent refresh differs from its original runtime binding".into(),
            ));
        }
        if !(self.runtime_fence)()
            || state.account_id != self.account_id
            || state.audience_id != self.account_id.station_id
        {
            return Err(garth::Error::Protocol(
                "Agent refresh principal differs from its runtime".to_owned(),
            ));
        }
        let proof = mint_agent_session_refresh_proof(
            state,
            &self.agent_key_authorization_ref,
            &self.verification_method,
            &self.runtime_signing_key,
        )?;
        Ok(SessionRefreshOptions {
            request: Some(SessionGrantRefreshRequestBody::Agent(
                AgentSessionGrantRefreshRequestBody {
                    agent_account_id: self.account_id.clone(),
                    agent_key_authorization_ref: self.agent_key_authorization_ref.clone(),
                    agent_session_refresh_proof: proof,
                },
            )),
            expected_dpop_jkt: Some(self.dpop_jkt.clone()),
        })
    }
}

pub type ArkretAgentSessionProvider = SessionTransportProvider<
    AgentSessionGrantTransport,
    AgentAuthenticatedTransportFactory,
    NoopSessionGrantStore,
>;

/// Original private authority for a Human admission, or an independently authorized
/// endpoint or purpose (for example, an enrolled Agent runtime).
#[derive(Debug, Clone)]
#[cfg(test)]
enum ArkretMlsClaimEvidence {
    LeafAllocation(Box<arkret_wire::MlsLeafAllocation>),
    Independent,
}

fn validate_mls_claim_request(request: &KeyPackagesClaimRequestBody) -> anyhow::Result<()> {
    request
        .validate_shape()
        .context("Invalid MLS claim request")?;
    anyhow::ensure!(
        request
            .target_account_id
            .as_ref()
            .is_none_or(|account| account.station_id == request.service_binding.destination_id)
            && request
                .requester_account_id
                .as_ref()
                .is_none_or(|account| account.station_id == request.service_binding.source_id),
        "MLS claim Account and Station bindings differ"
    );
    if let PeerKeyPackageRequesterAuthorization::Agent {
        verification_method,
        ..
    } = &request.requester_authorization
    {
        anyhow::ensure!(
            savfox_channel_contract::arkret::agent_verification_method_matches_core_id(
                request
                    .requester_account_id
                    .as_ref()
                    .context("Agent claim lacks its requester Account")?
                    .principal_id
                    .as_str(),
                verification_method.as_str()
            ),
            "MLS claim runtime method differs from the requester Agent"
        );
    }
    if let (Some(target), Some(method)) = (
        &request.target_agent_account_id,
        &request.target_agent_verification_method,
    ) {
        anyhow::ensure!(
            target.station_id == request.service_binding.destination_id
                && savfox_channel_contract::arkret::agent_verification_method_matches_core_id(
                    target.principal_id.as_str(),
                    method.as_str()
                ),
            "MLS claim target Agent differs from its runtime or Station"
        );
    }
    if request.claim_purpose == PeerKeyPackageClaimPurpose::RealmMembership
        && matches!(request.intended_scope, arkret::ScopeRef::Realm { .. })
        && request.target_account_id.is_some()
        && matches!(
            request.requester_authorization,
            PeerKeyPackageRequesterAuthorization::Device { .. }
        )
    {
        anyhow::ensure!(
            request.target_membership_commit_id.is_some(),
            "A Human Realm device claim needs the accepted membership commit"
        );
    }
    Ok(())
}

/// Sign a claim after binding its exact target, current membership generation,
/// private original and Station pair. Independent claims retain their native selectors.
#[cfg(test)]
fn build_mls_key_packages_claim_request(
    fields: arkret::PeerKeyPackagesClaimFields,
    evidence: ArkretMlsClaimEvidence,
    service_binding: KeyPackagesClaimServiceBinding,
    requester_authorization: PeerKeyPackageRequesterAuthorization,
    key_ref: &ArkretKeyRef,
) -> anyhow::Result<KeyPackagesClaimRequestBody> {
    let allocation = match evidence {
        ArkretMlsClaimEvidence::LeafAllocation(value) => Some(value),
        ArkretMlsClaimEvidence::Independent => None,
    };
    let mut request = KeyPackagesClaimRequestBody {
        claim_request_token: fields.claim_request_token,
        target_account_id: fields.target_account_id,
        target_actor_id: fields.target_actor_id,
        requester_account_id: fields.requester_account_id,
        requester_actor_id: fields.requester_actor_id,

        intended_scope: fields.intended_scope,
        mls_group_id: fields.mls_group_id,
        target_membership_commit_id: fields.target_membership_commit_id,
        claim_purpose: fields.claim_purpose,
        required_capabilities: fields.required_capabilities,
        expires_at: fields.expires_at,
        target_device_ids: fields.target_device_ids,
        target_keypackage_ref: fields.target_keypackage_ref,
        target_agent_account_id: fields.target_agent_account_id,
        target_agent_verification_method: fields.target_agent_verification_method,
        target_agent_key_authorize_event_id: fields.target_agent_key_authorize_event_id,
        timeout_ms: fields.timeout_ms,
        strand_id: fields.strand_id,
        pair_key: fields.pair_key,
        last_resort_allowed: fields.last_resort_allowed,
        service_binding,
        requester_authorization,
        sidecar_device_allocation: None,
        leaf_allocation: allocation,
    };
    validate_mls_claim_request(&request)?;
    let input = arkret::keypackage_claim_authorization_signing_bytes(
        &request.unsigned_request(),
        &request.service_binding,
        &request.requester_authorization,
    )?;
    let (method, signature) = match &mut request.requester_authorization {
        PeerKeyPackageRequesterAuthorization::Device {
            verification_method,
            signature,
            ..
        }
        | PeerKeyPackageRequesterAuthorization::RealmDevice {
            verification_method,
            signature,
            ..
        }
        | PeerKeyPackageRequesterAuthorization::Agent {
            verification_method,
            signature,
            ..
        } => (verification_method, signature),
    };
    let key = load_ed25519_signing_key(key_ref)?;
    *signature = arkret_signatures::keypackages::keypackage_signature_from_bytes(
        method.as_str(),
        &key.sign(&input).to_bytes(),
    )?;
    Ok(request)
}

fn claim_original_digest<T: serde::Serialize>(original: &T) -> anyhow::Result<arkret::Hash> {
    arkret::Hash::new(arkret::canonical::canonical_sha256(original)?).map_err(anyhow::Error::msg)
}

/// A transient locator read, not a governance projection or authority cache.
#[derive(Default)]
struct JoinedRealmLocatorPages {
    cut: Option<(String, u64)>,
    next: Option<String>,
    finished: bool,
    pages: std::collections::BTreeMap<String, String>,
    seen_realms: std::collections::BTreeSet<RealmId>,
    joined: std::collections::BTreeSet<RealmId>,
    revisions: std::collections::BTreeMap<RealmId, u64>,
}
impl JoinedRealmLocatorPages {
    fn membership(&mut self, realm: &RealmId, revision: u64, joined: bool) -> anyhow::Result<()> {
        if let Some(previous) = self.revisions.get(realm) {
            if *previous > revision {
                return Ok(());
            }
            if *previous == revision {
                anyhow::ensure!(
                    self.joined.contains(realm) == joined,
                    "conflicting membership at the same revision"
                );
                return Ok(());
            }
        }
        self.revisions.insert(realm.clone(), revision);
        if joined {
            self.joined.insert(realm.clone());
        } else {
            self.joined.remove(realm);
        }
        Ok(())
    }

    fn changes(
        &mut self,
        changes: &arkret_models_collaboration::sync_frames::demand_sync::RealmListChanges,
    ) -> anyhow::Result<()> {
        use arkret_models_collaboration::sync_frames::demand_sync::RealmListMembership;
        changes.validate()?;
        for item in &changes.upserts {
            self.membership(
                &item.realm_id,
                item.revision,
                item.membership == RealmListMembership::Join,
            )?;
        }
        for item in &changes.removals {
            self.membership(&item.realm_id, item.revision, false)?;
        }
        Ok(())
    }

    fn push(
        &mut self,
        after: Option<&str>,
        page: &arkret_models_collaboration::sync_frames::demand_sync::RealmListPage,
    ) -> anyhow::Result<Option<String>> {
        page.validate()?;
        let key = after.unwrap_or_default().to_owned();
        let digest = arkret::canonical::canonical_sha256(page)?;
        if let Some(old) = self.pages.get(&key) {
            anyhow::ensure!(
                old == &digest,
                "the same Realm-list cursor returned different bytes"
            );
            return Ok(self.next.clone());
        }
        anyhow::ensure!(
            !self.finished,
            "a completed Realm-list cut received another page"
        );
        anyhow::ensure!(
            after == self.next.as_deref(),
            "Realm-list continuation is out of order"
        );
        let cut = (page.snapshot_cursor.clone(), page.snapshot_revision);
        if let Some(expected) = &self.cut {
            anyhow::ensure!(
                expected == &cut,
                "Realm-list page belongs to another frozen cut"
            );
        }
        if let Some(next) = &page.next_cursor {
            anyhow::ensure!(
                next != &key && !self.pages.contains_key(next),
                "Realm-list continuation loops to an old cursor"
            );
        }
        anyhow::ensure!(
            page.items
                .iter()
                .all(|item| !self.seen_realms.contains(&item.realm_id)),
            "frozen Realm-list pages repeat a Realm"
        );
        if self.cut.is_none() {
            self.cut = Some(cut);
        }
        for item in &page.items {
            self.seen_realms.insert(item.realm_id.clone());
            self.membership(&item.realm_id, item.revision, item.membership
                == arkret_models_collaboration::sync_frames::demand_sync::RealmListMembership::Join)?;
        }
        self.next = page.next_cursor.clone();
        self.finished = self.next.is_none();
        self.pages.insert(key, digest);
        Ok(self.next.clone())
    }
}

impl ArkretHttpClient {
    #[must_use]
    pub fn inner(&self) -> &Client {
        &self.inner
    }

    #[must_use]
    pub fn from_inner(inner: Client) -> Self {
        Self {
            inner,
            sidecar_sources: Arc::default(),
            private_exchanges: None,
            own_station: None,
            session_provider: None,
            station_binding: None,
        }
    }

    pub fn own_station(
        &self,
    ) -> anyhow::Result<&arkret::http_client::own_station_results::OwnStationStateClient> {
        self.own_station
            .as_ref()
            .context("Agent client has no accepted own-Station session")
    }

    /// Return true once this binding's inventory has been inspected or is inapplicable.
    /// Recording the inventory never asserts decryption or terminal cleanup.
    pub async fn discover_replacement_inventory(
        &self,
        account: &super::ArkretAccountConfig,
        store: &super::FileArkretCryptoStore,
    ) -> anyhow::Result<bool> {
        if !account.has_requested_scope(
            arkret::ServiceOperationId::SELF_MLS_CONTENT_RECOVERY_RESOURCE_GET_V1,
        ) || !account.has_requested_scope(arkret::ServiceOperationId::SELF_BLOB_RESOURCE_GET_V1)
        {
            return Ok(true);
        }
        let source = self.own_station()?;
        let authorization = EventId::new(
            account
                .authorized_event_ref
                .as_deref()
                .context("missing native Agent authorization")?,
        )?;
        let client = source.http_client()?;
        let prep = client
            .self_mls_content_recovery(&authorization)
            .await
            .context(InventoryStage::Preparation)?;
        source.check_session()?;
        prep.validate_for_authorization(&authorization)?;
        let expected_method = account
            .verification_method
            .as_deref()
            .context("missing Agent method")?;
        let key = load_ed25519_signing_key(account.key_ref.as_ref().context("missing Agent key")?)?;
        anyhow::ensure!(
            prep.replacement.actor_id.as_account_id() == Some(&account.actor_account_id)
                && matches!(&prep.replacement.endpoint, arkret::EndpointId::AgentRuntime { verification_method } if verification_method.as_str() == expected_method)
                && prep.replacement.signature_key_base64url
                    == arkret::canonical::base64url_encode(key.verifying_key().as_bytes())
                && prep.pcr_cut.event_id == authorization,
            "replacement preparation differs from this approved runtime"
        );
        if prep.state == arkret_models_crypto::ContentRecoveryPreparationState::Pending {
            return Ok(false);
        }
        let mut state = store.load()?;
        if let Some(inventory) = state
            .replacement_inventory
            .as_ref()
            .filter(|inv| inv.replacement == prep.replacement && inv.pcr_cut == prep.pcr_cut)
        {
            anyhow::ensure!(
                Some(arkret::BlobRef::from_bytes(
                    &arkret::canonical::canonical_json_bytes(inventory)?
                )) == prep.inventory_blob_ref,
                "frozen replacement inventory changed"
            );
        } else {
            let (_, inventory) =
                garth::own_station_results::read_prepared_recovery_inventory(source, &prep)
                    .await
                    .context(InventoryStage::Inventory)?;
            source.check_session()?;
            state.replacement_inventory = Some(inventory);
            state.replacement_ready_submission = None;
            store.save(&mut state).context(InventoryStage::Save)?;
        }
        let inventory = state
            .replacement_inventory
            .as_ref()
            .context("missing prepared inventory")?;
        if inventory.entries.is_empty() {
            self.confirm_empty_replacement(account, store, inventory)
                .await?;
        }
        Ok(true)
    }

    /// A missing optional observation is distinct from an invalid local session.
    pub fn participation_observation(
        &self,
    ) -> anyhow::Result<Option<arkret::AgentParticipationObservation>> {
        self.own_station()?.check_session()?;
        let provider = self
            .session_provider
            .as_ref()
            .context("Agent provider is unavailable")?;
        let state = provider
            .session()
            .current_state()
            .context("Agent session is unavailable")?;
        provider.factory().build(&state)?;
        // Public opaque issuance carries no authenticated selection.
        Ok(None)
    }

    /// Check the accepted issuer outcome and original signed resource intent.
    /// The Station still checks action-time authority on Event submission.
    fn checked_content_grant(
        &self,
        realm: &RealmId,
        account: &ArkretAccountConfig,
        require_realm: bool,
    ) -> anyhow::Result<SessionGrantState> {
        self.own_station()?.check_session()?;
        let provider = self
            .session_provider
            .as_ref()
            .context("Agent provider is unavailable")?;
        let state = provider
            .session()
            .current_state()
            .context("Agent content session is unavailable")?;
        let factory = provider.factory();
        factory.require_runtime_binding(
            &state,
            &account.actor_account_id,
            account
                .verification_method
                .as_deref()
                .context("Agent runtime method is unavailable")?,
            account
                .authorized_event_ref
                .as_deref()
                .context("Agent key authorization is unavailable")?,
        )?;
        anyhow::ensure!(
            factory.content_realm.as_ref() == Some(realm)
                && (!require_realm || factory.reply_strand.is_none()),
            "content grant has another resource"
        );
        Ok(state)
    }

    pub fn require_history_session(
        &self,
        realm: &RealmId,
        account: &ArkretAccountConfig,
    ) -> anyhow::Result<()> {
        let state = self.checked_content_grant(realm, account, true)?;
        anyhow::ensure!(
            history_actions_cover(&state.granted_scope),
            "content grant does not cover history reads"
        );
        Ok(())
    }

    pub fn require_message_session(
        &self,
        realm: &RealmId,
        account: &ArkretAccountConfig,
        private: bool,
    ) -> anyhow::Result<()> {
        let state = self.checked_content_grant(realm, account, private)?;
        anyhow::ensure!(
            state.granted_scope.iter().any(|action| action
                == if private {
                    arkret_wire::CapabilityActionId::SIDECAR_WRITE
                } else {
                    "ak.message.create"
                })
                && state
                    .granted_scope
                    .iter()
                    .any(|op| op == arkret::ServiceOperationId::SELF_EVENTS_COMMAND_SUBMIT_V1),
            "Agent content session does not cover message submission in this Realm"
        );
        Ok(())
    }

    pub async fn from_provider(
        provider: &ArkretAgentSessionProvider,
        store: &super::crypto_state::FileArkretCryptoStore,
    ) -> garth::Result<Self> {
        let (binding, sources) = store
            .station_and_sidecar_sources()
            .map_err(|error| garth::Error::Protocol(error.to_string()))?;
        let inner = garth::TransportProvider::provide(provider).await?;
        let own_station = provider.own_station_result_client(inner.clone(), binding.clone())?;
        Ok(Self {
            inner,
            sidecar_sources: Arc::new(sources),
            private_exchanges: store.private_exchange_store(),
            own_station: Some(own_station),
            session_provider: Some(provider.clone()),
            station_binding: Some(binding),
        })
    }

    /// Issue an independent single-resource grant; never expand the service chain.
    pub async fn for_realm(&self, realm: &RealmId) -> anyhow::Result<Self> {
        self.for_content(realm, None).await
    }

    /// Content grants retain their exact project selector. A private stream
    /// derives it from the admitted creation, never from caller routing hints.
    pub fn content_project(&self) -> anyhow::Result<&RealmId> {
        self.session_provider
            .as_ref()
            .and_then(|provider| provider.factory().content_realm.as_ref())
            .context("missing project grant")
    }

    pub async fn project_for_stream(&self, stream: &arkret::StreamRef) -> anyhow::Result<RealmId> {
        let arkret::StreamRef::Realm { realm_id } = stream else {
            return Ok(stream.require_realm_id()?.clone());
        };
        // A private Realm shares the Realm stream shape. Only joined project
        // locators or verified home-Station genesis evidence can select P.
        if let Ok(project) = self.content_project() {
            if project == realm_id {
                garth::own_station_results::read_collaboration_realm_genesis(
                    self.own_station()?,
                    project,
                )
                .await?;
                return Ok(project.clone());
            }
            let source = self.sidecar_creation(stream).await?.1.source_realm_id;
            anyhow::ensure!(&source == project, "private stream has another project");
            return Ok(source);
        }
        // The persisted genesis selects a candidate only. A fresh session-bound
        // read still has to prove this private stream belongs to that project.
        if let Some(source) = self.sidecar_sources.get(realm_id) {
            let content = self.for_realm(source).await?;
            let (_, creation) = content.sidecar_creation(stream).await?;
            anyhow::ensure!(
                &creation.source_realm_id == source,
                "Sidecar source changed"
            );
            return Ok(creation.source_realm_id);
        }
        let joined = self.joined_realm_locators().await?;
        if joined.contains(realm_id) {
            let content = self.for_realm(realm_id).await?;
            garth::own_station_results::read_collaboration_realm_genesis(
                content.own_station()?,
                realm_id,
            )
            .await?;
            return Ok(realm_id.clone());
        }
        let cached = self.cached_content_realms()?;
        for realm in &cached {
            if self.matches_private_project(stream, realm).await {
                return Ok(realm.clone());
            }
        }
        for realm in joined {
            if !cached.contains(&realm) && self.matches_private_project(stream, &realm).await {
                return Ok(realm);
            }
        }
        anyhow::bail!("no authorized project found for the installed private stream")
    }

    async fn matches_private_project(&self, stream: &arkret::StreamRef, realm: &RealmId) -> bool {
        let Ok(content) = self.for_realm(realm).await else {
            return false;
        };
        content
            .sidecar_creation(stream)
            .await
            .is_ok_and(|(_, creation)| &creation.source_realm_id == realm)
    }

    pub async fn sidecar_creation(
        &self,
        stream: &arkret::StreamRef,
    ) -> anyhow::Result<(
        arkret::AccountId,
        arkret_models_collaboration::sidecar::Sidecar,
    )> {
        let (owner, payload, ..) = self.sidecar_protection(stream, None).await?;
        Ok((owner, payload))
    }

    pub async fn sidecar_roster_origin(
        &self,
        stream: &arkret::StreamRef,
        project: &RealmId,
    ) -> anyhow::Result<arkret::Event> {
        let (_, creation, event) = self.sidecar_protection(stream, None).await?;
        anyhow::ensure!(
            &creation.source_realm_id == project,
            "foreign private genesis"
        );
        Ok(event)
    }

    async fn sidecar_protection(
        &self,
        stream: &arkret::StreamRef,
        request: Option<&arkret::CommittedEventRef>,
    ) -> anyhow::Result<(
        arkret::AccountId,
        arkret_models_collaboration::sidecar::Sidecar,
        arkret::Event,
    )> {
        let own = self.own_station()?;
        let snapshot = own.snapshot_head(stream).await?;
        garth::own_station_results::consume_bound_snapshot(&snapshot, stream)?;
        let (reference, definition) = snapshot.value()?.sidecar_history_definition()?;
        let create =
            garth::own_station_results::read_sidecar_history_create(own, &snapshot, &reference)
                .await?;
        let full = create.full()?;
        let payload: arkret_models_collaboration::sidecar::Sidecar =
            serde_json::from_value(definition.clone())?;
        payload.validate_shape()?;
        create.session()?;
        let owner = full
            .event
            .actor_id
            .as_account_id()
            .context("Sidecar creation must name its owner")?;
        let cut = snapshot.value()?;
        if let Some(reference) = request {
            anyhow::ensure!(
                &reference.stream_ref == stream
                    && cut
                        .retention_and_history_floor
                        .stream_floors
                        .iter()
                        .any(|floor| &floor.stream_ref == stream
                            && floor.oldest_position <= reference.stream_position)
                    && cut
                        .visible_stream_heads
                        .iter()
                        .any(|head| &head.stream_ref == stream
                            && (head.stream_position > reference.stream_position
                                || (head.stream_position == reference.stream_position
                                    && head.commit_id == reference.commit_id))),
                "private request is outside current authorized history"
            );
        }
        let arkret::StreamRef::Realm { realm_id } = stream else {
            anyhow::bail!("Sidecar history requires a Realm stream");
        };
        anyhow::ensure!(
            cut.current_state_entries.iter().any(|row| matches!(row,
                arkret::CurrentState::Value {
                    selector: arkret::CurrentSelector::MlsGroup {
                        scope_ref: arkret::ScopeRef::Realm { realm_id: group_realm },
                    }, ..
                } if group_realm == realm_id
            )),
            "private Realm requires its own MLS group"
        );
        Ok((owner.clone(), payload, full.event.clone()))
    }

    /// Resolve the original addressed exchange before constructing a new Event.
    /// Check the source route and the actual private message Strand separately.
    pub async fn for_private_reply(
        &self,
        account: &ArkretAccountConfig,
        context: &super::sidecar::SidecarExchangeContext,
        route: &super::sidecar::SidecarReplyRoute,
        private_strand: &StrandId,
    ) -> anyhow::Result<(Self, arkret::AccountId, arkret::CommittedEventRef)> {
        let exchanges = self
            .private_exchanges
            .as_ref()
            .context("private exchange evidence unavailable")?;
        let current = || {
            exchanges.open_reply_request(
                &account.controller_account_id,
                &account.principal_id,
                context,
                route,
                private_strand,
            )
        };
        let request = current()?;
        let (writer, owner) = self
            .private_reply_writer(
                route,
                &request,
                &account.controller_account_id.canonical_key()?,
            )
            .await?;
        anyhow::ensure!(current()? == request, "private reply request changed");
        writer.own_station()?.check_session()?;
        Ok((writer, owner, request))
    }

    /// Recheck the local exchange after a deposit or checkpoint wait. Neither a
    /// newly authored Event nor a retained one may switch the verified request.
    pub fn require_private_reply_binding(
        &self,
        account: &ArkretAccountConfig,
        context: &super::sidecar::SidecarExchangeContext,
        route: &super::sidecar::SidecarReplyRoute,
        request: &arkret::CommittedEventRef,
        event: &arkret::Event,
    ) -> anyhow::Result<()> {
        self.require_message_session(&route.realm_id, account, true)?;
        let exchanges = self
            .private_exchanges
            .as_ref()
            .context("private exchange evidence unavailable")?;
        let (current_route, current_request, owner) = exchanges
            .response_source(event)?
            .context("private request is no longer open")?;
        anyhow::ensure!(
            event.kind == "ak.message.create"
                && event.actor_id == arkret::ActorId::account(account.actor_account_id.clone())
                && current_route == *route
                && current_request == *request
                && owner == account.controller_account_id.canonical_key()?
                && std::iter::once(&context.request_event_id)
                    .chain(context.coordinator_assignment_event_id.iter())
                    .all(|parent| event
                        .semantic_refs
                        .iter()
                        .any(|r| r.critical && r.role == "after" && &r.id == parent)),
            "private reply differs from the authorized source"
        );
        use arkret::EventPayloadExt as _;
        let message = event.as_message_create()?;
        anyhow::ensure!(
            exchanges.open_reply_request(
                &account.controller_account_id,
                &account.principal_id,
                context,
                route,
                &message.strand_id,
            )? == *request,
            "private reply request changed"
        );
        Ok(())
    }

    pub async fn for_stream(&self, stream: &arkret::StreamRef) -> anyhow::Result<Self> {
        let project = self.project_for_stream(stream).await?;
        self.for_realm(&project).await
    }

    /// A private reply or a Strand-only grant needs a separate signed intent.
    pub async fn for_message_route(
        &self,
        scope: &arkret::ScopeRef,
        realm: &RealmId,
        strand: &StrandId,
    ) -> anyhow::Result<Self> {
        let reader = self.for_realm(realm).await?;
        anyhow::ensure!(
            &reader
                .project_for_stream(&arkret::StreamRef::from_scope(scope, None)?)
                .await?
                == realm,
            "message scope has a different project"
        );
        let state = reader
            .session_provider
            .as_ref()
            .context("Agent content provider is unavailable")?
            .session()
            .current_state()
            .context("Agent Realm session is unavailable")?;
        if scope.realm_id() != Some(realm) {
            return reader.private_writer(realm).await;
        }
        match reply_selector(scope, realm, strand, &state.granted_scope) {
            Some(target) => self.for_content(realm, Some(target)).await,
            None => Ok(reader),
        }
    }

    async fn private_writer(&self, project: &RealmId) -> anyhow::Result<Self> {
        // Eligibility can first become true after Welcome consumption.
        // The private writer has its own issue ledger, never a reader refresh.
        let provider = self
            .session_provider
            .as_ref()
            .context("missing Agent provider")?
            .factory()
            .issue_content(project, None, true)
            .await?;
        let writer = self.with_content_provider(provider).await?;
        let issued = writer
            .session_provider
            .as_ref()
            .and_then(|p| p.session().current_state())
            .context("private reply issue has no current grant")?;
        anyhow::ensure!(
            private_submission_actions_cover(&issued.granted_scope),
            "private reply is not currently authorized"
        );
        Ok(writer)
    }

    async fn private_reply_writer(
        &self,
        route: &super::sidecar::SidecarReplyRoute,
        request: &arkret::CommittedEventRef,
        controller: &str,
    ) -> anyhow::Result<(Self, arkret::AccountId)> {
        anyhow::ensure!(
            matches!(&request.stream_ref, arkret::StreamRef::Realm { realm_id } if realm_id != &route.realm_id),
            "private request requires a distinct Realm"
        );
        let writer = self.private_writer(&route.realm_id).await?;
        let (owner, creation, _) = writer
            .sidecar_protection(&request.stream_ref, Some(request))
            .await?;
        anyhow::ensure!(
            owner.canonical_key()? == controller && creation.source_realm_id == route.realm_id,
            "private reply authority or protection changed"
        );
        Ok((writer, owner))
    }

    /// Revalidate the original independently at queue dispatch and transport.
    /// The local request selects P only. One request-bound read on the current
    /// writer checks both the creation and the visible history of S.
    pub async fn for_private_submission(
        &self,
        event: &arkret::Event,
    ) -> anyhow::Result<(Self, arkret::AccountId, super::sidecar::SidecarReplyRoute)> {
        let exchanges = self
            .private_exchanges
            .as_ref()
            .context("private exchange evidence unavailable")?;
        let source = exchanges
            .response_source(event)?
            .context("private request is no longer open")?;
        let (route, request, controller) = &source;
        anyhow::ensure!(
            event.kind == "ak.message.create"
                && matches!(&event.scope_ref, arkret::ScopeRef::Realm { realm_id } if realm_id != &route.realm_id)
                && event
                    .semantic_refs
                    .iter()
                    .any(|r| r.critical && r.role == "after" && r.id == request.event_id.as_str())
                && event.payload.contains_key("encrypted_content")
                && event.payload.contains_key("encrypted_metadata")
                && !event.payload.contains_key("content")
                && !event.payload.contains_key("metadata"),
            "private submission must be encrypted and extend the original request"
        );
        anyhow::ensure!(event.stream_ref()? == request.stream_ref);
        let (writer, owner) = self
            .private_reply_writer(route, request, controller)
            .await?;
        anyhow::ensure!(
            exchanges.response_source(event)?.as_ref() == Some(&source),
            "private reply authority or request changed"
        );
        writer.own_station()?.check_session()?;
        Ok((writer, owner, source.0))
    }

    async fn for_content(
        &self,
        realm: &RealmId,
        strand: Option<&StrandId>,
    ) -> anyhow::Result<Self> {
        let provider = self
            .session_provider
            .as_ref()
            .context("Agent content provider is unavailable")?;
        let factory = provider.factory();
        let provider = if factory.content_realm.as_ref() == Some(realm)
            && factory.reply_strand.as_ref() == strand
        {
            provider.clone()
        } else {
            factory.content_provider(realm, strand).await?
        };
        self.with_content_provider(provider).await
    }

    async fn with_content_provider(
        &self,
        provider: ArkretAgentSessionProvider,
    ) -> anyhow::Result<Self> {
        let inner = garth::TransportProvider::provide(&provider).await?;
        let binding = self
            .station_binding
            .clone()
            .context("Agent Station binding is unavailable")?;
        let own_station = provider.own_station_result_client(inner.clone(), binding.clone())?;
        Ok(Self {
            inner,
            sidecar_sources: Arc::clone(&self.sidecar_sources),
            private_exchanges: self.private_exchanges.clone(),
            own_station: Some(own_station),
            session_provider: Some(provider),
            station_binding: Some(binding),
        })
    }

    pub async fn current(&self) -> anyhow::Result<Self> {
        let Some(provider) = &self.session_provider else {
            return Ok(self.clone());
        };
        let inner = garth::TransportProvider::provide(provider).await?;
        let binding = self
            .station_binding
            .clone()
            .context("Agent Station binding is unavailable")?;
        let own_station = provider.own_station_result_client(inner.clone(), binding.clone())?;
        Ok(Self {
            inner,
            sidecar_sources: Arc::clone(&self.sidecar_sources),
            private_exchanges: self.private_exchanges.clone(),
            own_station: Some(own_station),
            session_provider: Some(provider.clone()),
            station_binding: Some(binding),
        })
    }

    /// Previously requested targets are only locators, never an authority cache.
    pub fn cached_content_realms(&self) -> anyhow::Result<Vec<RealmId>> {
        let provider = self
            .session_provider
            .as_ref()
            .context("Agent provider is unavailable")?;
        let Some(sessions) = &provider.factory().content_sessions else {
            return Ok(Vec::new());
        };
        let realms = sessions
            .realms
            .lock()
            .map_err(|_| anyhow::anyhow!("Agent content session lock poisoned"))?;
        Ok(realms.keys().cloned().collect())
    }

    pub fn open_response_route(
        &self,
        event: &arkret::Event,
    ) -> anyhow::Result<Option<super::sidecar::SidecarReplyRoute>> {
        self.private_exchanges
            .as_ref()
            .map(|store| store.open_response_route(event))
            .transpose()
            .map(Option::flatten)
    }

    pub fn private_response_route(
        &self,
        event: &arkret::Event,
    ) -> anyhow::Result<super::sidecar::SidecarReplyRoute> {
        self.private_exchanges
            .as_ref()
            .context("private exchange evidence unavailable")?
            .accepted_response_route(event)
    }

    /// Resolve the final writer before the queue records a possible submission.
    /// A private request must still have the same owner and route as at dispatch.
    pub async fn prepare_queued_message(
        &self,
        event: &arkret::Event,
        private: Option<(&arkret::AccountId, &super::sidecar::SidecarReplyRoute)>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            event.kind == "ak.message.create",
            "expected a queued message"
        );
        if let Some((owner, route)) = private {
            let (writer, current_owner, current_route) = self.for_private_submission(event).await?;
            anyhow::ensure!(
                &current_owner == owner && &current_route == route,
                "private reply binding changed before submission"
            );
            return Ok(writer);
        }
        self.for_event_submission(event).await
    }

    async fn for_event_submission(&self, event: &arkret::Event) -> anyhow::Result<Self> {
        if event.kind == "ak.message.create" && self.open_response_route(event)?.is_some() {
            let (scoped, ..) = self.for_private_submission(event).await?;
            return Ok(scoped);
        }
        let scoped = self.for_stream(&event.stream_ref()?).await?;
        if event.kind == "ak.message.create" {
            use arkret::EventPayloadExt as _;
            let realm = event.require_realm_id()?;
            anyhow::ensure!(
                scoped.content_project()? == &realm,
                "private message requires an open verified request"
            );
            return scoped
                .for_message_route(
                    &event.scope_ref,
                    &realm,
                    &event.as_message_create()?.strand_id,
                )
                .await;
        }
        Ok(scoped)
    }

    /// Read only already-disclosed membership coordinates. Every candidate
    /// still needs its own fresh issue and the service's current content gates.
    async fn joined_realm_locators(&self) -> anyhow::Result<Vec<RealmId>> {
        let own = self.own_station()?;
        let session = own.session()?.clone();
        let mut pages = JoinedRealmLocatorPages::default();
        let mut account_after = None;
        loop {
            own.check_session()?;
            anyhow::ensure!(
                own.session()? == &session,
                "Agent session changed during Realm-list paging"
            );
            let request=AccountSubscribeParameters {
                include_authority_signatures:Some(true),
                after:account_after.clone(),catchup:Some(false),
                filter:Some(arkret_models_collaboration::sync_frames::account_subscribe::AccountFilter {realm_ids:Some(Vec::new()),..Default::default()}),
                realm_list_parameters:Some(arkret_models_collaboration::sync_frames::account_subscribe::RealmListParameters {
                    after:pages.next.as_deref().map(arkret_wire::Cursor::new).transpose()?,limit:Some(100),
                }),replace_filter:None,
            };
            let batch = self.inner.account_subscribe_batch(&request).await?;
            own.check_session()?;
            anyhow::ensure!(
                own.session()? == &session,
                "Agent session changed during Realm-list delivery"
            );
            let mut found = false;
            let requested_after = pages.next.clone();
            for frame in &batch.frames {
                if let Some(page) = &frame.realm_list {
                    let _ = pages.push(requested_after.as_deref(), page)?;
                    found = true;
                }
                if let Some(changes) = &frame.realm_list_changes {
                    pages.changes(changes)?;
                }
            }
            anyhow::ensure!(found, "Realm-list operation omitted its requested page");
            account_after = Some(batch.cursor);
            if pages.finished {
                return Ok(pages.joined.into_iter().collect());
            }
        }
    }

    /// Discover joined membership locators and the exact owner Direct pair.
    /// Each target still requires its own bound resource session; these locators
    /// do not supply a participation selection overlay or grant authority.
    pub async fn content_realm_candidates(
        &self,
        controller_account: &arkret::AccountId,
    ) -> anyhow::Result<Vec<RealmId>> {
        let provider = self
            .session_provider
            .as_ref()
            .context("Agent provider is unavailable")?;
        provider.refresh_for_sensitive_action().await?;
        let current = self.current().await?;
        let state = provider
            .session()
            .current_state()
            .context("Agent discovery session is unavailable")?;
        provider.factory().build(&state)?;
        anyhow::ensure!(
            controller_account.station_id == state.account_id.station_id,
            "Direct owner discovery names another Account Station"
        );
        let request = arkret::DirectConversationResolveRequestBody {
            peer: arkret::ContactPeer::Human {
                account_id: controller_account.clone(),
            },
        };
        // Account-wide discovery and exact-peer resolution are independent
        // operations, checked against the actual grant on each discovery.
        let granted = |operation: &str| state.granted_scope.iter().any(|scope| scope == operation);
        let mut realms = std::collections::BTreeSet::new();
        if granted(arkret::ServiceOperationId::SELF_ACCOUNT_STREAM_SUBSCRIBE_V1) {
            realms.extend(current.joined_realm_locators().await?);
        }
        if granted(arkret::ServiceOperationId::SELF_DIRECT_CONVERSATION_READ_RESOLVE_V1)
            && let Ok(outcome) = current.inner.direct_conversation_resolve(&request).await
            && let Some(coordinates) = outcome.coordinates()
        {
            realms.insert(coordinates.realm_id.clone());
        }
        current.own_station()?.check_session()?;
        Ok(realms.into_iter().collect())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn login_agent_provider_with_native_credentials(
        base_url: &str,
        key_ref: &ArkretKeyRef,
        account_id: arkret::AccountId,
        accepted_binding: &arkret::StationConnectionBinding,
        runtime_fence: Arc<dyn Fn() -> bool + Send + Sync>,
        verification_method: &str,
        agent_key_authorization_ref: &str,
        requested_scope: Vec<String>,
        audience: &str,
        realm_id: Option<&str>,
    ) -> anyhow::Result<(ArkretAgentSessionProvider, ArkretNativeCredentialSource)> {
        savfox_channel_contract::arkret::validate_agent_runtime_scope(&requested_scope)
            .map_err(anyhow::Error::msg)?;
        let principal_did = account_id.principal_id.clone();
        let expected_scope = requested_scope.clone();
        let agent_key_authorization_ref = EventId::new(agent_key_authorization_ref.to_owned())
            .context("invalid accepted Agent key authorization Event id")?;
        validate_agent_key_ref(key_ref)?;
        let audience = DidCoreId::new(audience.to_owned())
            .with_context(|| format!("invalid Arkret service audience DID '{audience}'"))?;
        let verification_method = DidUrl::new(verification_method.to_owned()).map_err(|err| {
            anyhow::anyhow!("invalid Arkret verification method '{verification_method}': {err}")
        })?;
        arkret_signatures::agent::validate_agent_verification_method(
            &principal_did,
            &verification_method,
        )
        .map_err(|error| anyhow::anyhow!("Agent session identity binding: {error}"))?;
        let resource_url =
            Url::parse(base_url).with_context(|| format!("invalid Arkret base_url: {base_url}"))?;
        anyhow::ensure!(
            resource_url.as_str() == accepted_binding.base_url
                && account_id.station_id == accepted_binding.service_id,
            "Agent configured Account and accepted Station differ"
        );
        verify_agent_service_audience(&audience, &accepted_binding.service_id)?;
        let authority = accepted_binding
            .authentication_metadata
            .account_authority
            .as_ref()
            .context("accepted Station omitted Account Authority")?;
        let grant_base_url = account_authority_base_url(
            authority.origin.as_str(),
            &authority.gate_account_base_url,
        )?;
        let runtime_signing_key = Arc::new(load_ed25519_signing_key(key_ref)?);
        // The grant-binding key is an ephemeral session credential.  It MUST
        // not reuse the long-lived Agent runtime key that signs Agent proofs,
        // Events, KeyPackages, or MLS leaves.
        let dpop_signing_key = Arc::new(generate_session_dpop_signing_key());
        let grant_htu = joined_htu(&grant_base_url, SESSION_GRANT_PATH)?;
        let binding_proof = arkret::dpop::build_dpop_proof(
            &arkret::dpop::DpopProofRequest::new("POST", grant_htu.clone()),
            dpop_signing_key.as_ref(),
        )?;
        let dpop_jkt = binding_proof.jkt.clone();
        let bootstrap = agent_client_builder(grant_base_url.clone())?
            .auth(Auth::Dpop(DpopAuth::proof_only({
                let expected_htu = grant_htu.clone();
                let holder_key = Arc::clone(&dpop_signing_key);
                move |request| {
                    if request.method != "POST"
                        || request.htu != expected_htu
                        || request.access_token.is_some()
                    {
                        return Err(arkret::http_client::Error::Protocol(
                            "unexpected DPoP kickoff request shape".to_owned(),
                        ));
                    }
                    arkret::dpop::build_dpop_proof(
                        &arkret::dpop::DpopProofRequest::new("POST", expected_htu.clone()),
                        holder_key.as_ref(),
                    )
                    .map(|proof| proof.header_value)
                    .map_err(|error| arkret::http_client::Error::Protocol(error.to_string()))
                }
            })))
            .build()
            .map_err(|err| anyhow::anyhow!("agent session bootstrap HTTP client: {err}"))?;

        let issued_at = arkret_canonical::Timestamp::now();
        let expires_at = issued_at + jiff::SignedDuration::from_mins(5);
        let challenge = arkret::base64url_encode(rand::random::<[u8; 32]>());
        let agent_scope_request = arkret::RequestedAgentSessionGrantScope {
            realm_ids: realm_id
                .map(|realm_id| {
                    RealmId::new(realm_id.to_owned()).with_context(|| {
                        format!("invalid Arkret agent session Realm id '{realm_id}'")
                    })
                })
                .transpose()?
                .into_iter()
                .collect(),
            strand_ids: Vec::new(),
            track_names: Vec::new(),
        };
        let grant_target = AgentSessionGrantTarget {
            holder_jkt: dpop_jkt.clone(),
            issuer_id: accepted_binding.service_id.clone(),
            canonical_target_uri: grant_htu,
        };
        let unsigned_request = AgentSessionGrantSigningInput::new(
            account_id.clone(),
            requested_scope,
            agent_key_authorization_ref.clone(),
            agent_scope_request,
            grant_target,
            arkret::AgentSessionGrantProofInput {
                challenge,
                audience_id: audience.clone(),
                issued_at,
                expires_at,
                verification_method: verification_method.clone(),
            },
        )
        .map_err(|err| anyhow::anyhow!("author agent_key_proof request: {err}"))?;
        let login_request = sign_agent_session_request(unsigned_request, &runtime_signing_key)?;
        let session_transport = AgentSessionGrantTransport {
            grant_base_url,
            bootstrap,
            dpop_signing_key: Arc::clone(&dpop_signing_key),
            issuer_id: accepted_binding.service_id.clone(),
            issued: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        };
        let factory = AgentAuthenticatedTransportFactory {
            base_url: resource_url,
            account_id: account_id.clone(),
            runtime_fence,
            agent_key_authorization_ref,
            runtime_signing_key,
            dpop_signing_key,
            dpop_jkt: dpop_jkt.clone(),
            verification_method: verification_method.clone(),
            requested_scope: expected_scope,
            session_transport: session_transport.clone(),
            reply_strand: None,
            content_realm: realm_id
                .map(|value| RealmId::new(value.to_owned()))
                .transpose()?,
            key_scope: Default::default(),
            content_sessions: Some(Arc::new(AgentContentSessions::default())),
        };
        let refresh_options = SessionRefreshOptions {
            request: None,
            expected_dpop_jkt: Some(dpop_jkt),
        };
        let session_engine = SessionEngine::new(session_transport);
        session_engine
            .login_request(login_request, garth::SystemClock)
            .await
            .map_err(agent_session_exchange_error)?;
        let state = session_engine
            .current_state()
            .context("agent_key_proof session grant exchange did not yield state")?;
        factory
            .build(&state)
            .map_err(|error| anyhow::anyhow!("issued Agent grant scope: {error}"))?;

        // Agent grants live only in this provider. The runtime key remains in
        // platform custody and a new process must authenticate again.
        let provider =
            SessionTransportProvider::new(session_engine, factory.clone(), refresh_options);
        Ok((
            provider.clone(),
            ArkretNativeCredentialSource { provider, factory },
        ))
    }

    /// `GET /_arkret/describe` — used at startup to verify the target
    /// server and pin the service DID.
    pub async fn server_describe(&self) -> anyhow::Result<ServiceDescribe> {
        self.inner
            .describe_for_role(arkret::ServiceKind::Station)
            .await
            .map_err(|err| anyhow::anyhow!(err.to_string()))
    }

    /// Freeze an exact signed producer Event for current authority admission.
    pub fn prepare_submission(
        &self,
        event: &AuthoredEvent,
        context: &arkret::ProducerVerificationContext,
    ) -> anyhow::Result<arkret::VerifiedSubmission<EventAdmissionSubmission>> {
        let verified = arkret::VerifiedProducerEvent::verify(event.event().clone(), context)?;
        let submission = EventAdmissionSubmission::new(event.event().clone());
        Ok(arkret::VerifiedSubmission::from_verified_events(
            submission,
            &[verified],
        )?)
    }

    /// Submit over the authenticated self surface and require exact Commit
    /// coverage of this Event and its security-scope stream.
    pub async fn submit_submission(
        &self,
        submission: &arkret::VerifiedSubmission<EventAdmissionSubmission>,
    ) -> anyhow::Result<AuthoritySubmitResponseBody> {
        submission.validate()?;
        let content = self.for_event_submission(&submission.event).await?;
        let outcome = content
            .inner
            .submit_event(submission)
            .await
            .map_err(anyhow::Error::from)?;
        outcome.validate_for_request(&AuthoritySubmitRequestBody::Event(
            submission.wire().clone(),
        ))?;
        Ok(outcome)
    }

    pub async fn submit_event(
        &self,
        event: &AuthoredEvent,
        context: &arkret::ProducerVerificationContext,
    ) -> anyhow::Result<AuthoritySubmitResponseBody> {
        let submission = self.prepare_submission(event, context)?;
        self.submit_submission(&submission).await
    }

    /// Submit an already authorized command. Supply the target Station's history
    /// independently of the returned batch, including for a relayed request.
    pub async fn keypackages_claim(
        &self,
        request: &KeyPackagesClaimRequestBody,
        destination_history: &arkret::AuthenticatedServiceResolution,
    ) -> anyhow::Result<KeyPackagesClaimResponseBody> {
        validate_mls_claim_request(request)?;
        anyhow::ensure!(
            destination_history.service_id == request.service_binding.destination_id
                && destination_history.service_kind == "station",
            "MLS claim target differs from its Station history"
        );
        if let Some(provider) = &self.session_provider {
            let PeerKeyPackageRequesterAuthorization::Agent {
                verification_method,
                agent_key_authorize_event_id,
                ..
            } = &request.requester_authorization
            else {
                anyhow::bail!("An Agent session requires its own runtime claim signature");
            };
            let account = request
                .requester_account_id
                .as_ref()
                .context("Agent claim lacks its requester Account")?;
            let state = provider
                .session()
                .current_state()
                .context("Agent claim session is unavailable")?;
            provider.factory().require_runtime_binding(
                &state,
                account,
                verification_method.as_str(),
                agent_key_authorize_event_id.as_str(),
            )?;
            anyhow::ensure!(
                state.granted_scope.iter().any(|operation| operation
                    == arkret::ServiceOperationId::SELF_KEYS_KEYPACKAGES_COMMAND_CLAIM_V1),
                "Agent session lacks the KeyPackage claim operation"
            );
        }
        let outcome = self.inner.keypackages_claim(request).await?;
        if let Some(own) = &self.own_station {
            own.check_session()?;
        }
        let receipt = &outcome.claim_receipt;
        anyhow::ensure!(
            receipt.claim_request_token == request.claim_request_token
                && receipt.source_id == request.service_binding.source_id
                && receipt.destination_id == request.service_binding.destination_id
                && receipt.request_digest == claim_original_digest(request)?,
            "MLS claim receipt differs from the submitted command"
        );
        arkret::verify_keypackage_claim_outcome(&outcome, destination_history)?;
        Ok(outcome)
    }

    /// Read the original batch at the local endpoint's Account Station. Both
    /// its receipt and each individual claim must authenticate at issuance.
    pub async fn verified_own_keypackage_claim(
        &self,
        claim_id: &arkret_wire::KeypackageClaimId,
        local_station: &DidCoreId,
    ) -> anyhow::Result<KeyPackagesClaimResponseBody> {
        let own = self.own_station()?;
        anyhow::ensure!(
            &own.session()?.account_id().station_id == local_station,
            "MLS Welcome recipient Station differs from bound session"
        );
        let response = own
            .keypackages_claim_query(&arkret::KeyPackagesClaimQueryRequestBody {
                claim_id: claim_id.clone(),
            })
            .await?;
        let outcome = response.value()?;
        anyhow::ensure!(
            &outcome.claim_receipt.destination_id == local_station
                && outcome
                    .claims
                    .iter()
                    .any(|claim| claim.claim_id == claim_id.as_str()),
            "MLS Welcome claim batch differs from the requested claim or Station"
        );
        let history = self.inner.open_service_resolution(local_station).await?;
        arkret::verify_keypackage_claim_outcome(outcome, &history)?;
        Ok(response.into_value()?)
    }
}

fn resource_session_error(error: anyhow::Error) -> garth::Error {
    match error.downcast::<AgentSessionExchangeError>() {
        Ok(error) => error.source,
        Err(error) => match error.downcast::<garth::Error>() {
            Ok(error) => error,
            Err(error) => garth::Error::Protocol(error.to_string()),
        },
    }
}

impl garth::AuthorityTransport for ArkretHttpClient {
    async fn submit(
        &self,
        request: &arkret::VerifiedSubmission<AuthoritySubmitRequestBody>,
        options: &arkret::http_client::ClientRequestOptions,
    ) -> garth::Result<AuthoritySubmitResponseBody> {
        let event = match request.wire() {
            AuthoritySubmitRequestBody::Event(value) => &value.event,
            AuthoritySubmitRequestBody::MlsCommit(value) => &value.commit_event,
        };
        let scoped = self
            .for_event_submission(event)
            .await
            .map_err(resource_session_error)?;
        let own = scoped.own_station().map_err(resource_session_error)?;
        garth::AuthorityTransport::submit(own, request, options).await
    }

    async fn submit_self(
        &self,
        request: &arkret::VerifiedSubmission<
            arkret_models_kernel::authority_commit::SelfAuthoritySubmitRequestBody,
        >,
        options: &arkret::http_client::ClientRequestOptions,
    ) -> garth::Result<arkret_models_kernel::authority_commit::SelfAuthoritySubmitResponseBody>
    {
        let event = match request.wire() {
            arkret_models_kernel::authority_commit::SelfAuthoritySubmitRequestBody::Event(
                value,
            ) => Some(&value.event),
            arkret_models_kernel::authority_commit::SelfAuthoritySubmitRequestBody::MlsCommit(
                value,
            ) => Some(&value.commit_event),
            _ => None,
        };
        if let Some(event) = event {
            let scoped = self
                .for_event_submission(event)
                .await
                .map_err(resource_session_error)?;
            return garth::AuthorityTransport::submit_self(
                scoped.own_station().map_err(resource_session_error)?,
                request,
                options,
            )
            .await;
        }
        // Pre-resource atomic bootstrap retains its existing admission contract.
        garth::AuthorityTransport::submit_self(
            self.own_station().map_err(resource_session_error)?,
            request,
            options,
        )
        .await
    }

    async fn scan(
        &self,
        request: &arkret::StreamScanRequestBody,
    ) -> garth::Result<arkret::StreamScanResponseBody> {
        let scoped = self
            .for_stream(&request.stream_ref)
            .await
            .map_err(resource_session_error)?;
        garth::AuthorityTransport::scan(
            scoped.own_station().map_err(resource_session_error)?,
            request,
        )
        .await
    }

    async fn authority_bundle(
        &self,
        _request: &arkret::RealmAuthorityBundleRequestBody,
    ) -> garth::Result<arkret::RealmAuthorityBundle> {
        Err(garth::Error::Protocol(
            "ordinary own-Station consumption does not perform governance discovery".into(),
        ))
    }

    async fn install_handoff(
        &self,
        _request: &arkret::AuthorityRealmAuthorityHandoffRequestBody,
        _options: &arkret::http_client::ClientRequestOptions,
    ) -> garth::Result<arkret::RealmAuthorityHandoff> {
        Err(garth::Error::Protocol(
            "ordinary own-Station consumption cannot install Station handoffs".into(),
        ))
    }

    async fn exact_snapshot(
        &self,
        realm: &RealmId,
        snapshot: &arkret::RealmSnapshotId,
    ) -> garth::Result<arkret::RealmStateSnapshot> {
        let scoped = self
            .for_realm(realm)
            .await
            .map_err(resource_session_error)?;
        garth::AuthorityTransport::exact_snapshot(
            scoped.own_station().map_err(resource_session_error)?,
            realm,
            snapshot,
        )
        .await
    }
}

#[derive(Debug)]
struct AgentSessionExchangeError {
    reason: String,
    action: &'static str,
    source: garth::Error,
}

impl std::fmt::Display for AgentSessionExchangeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "agent_key_proof session grant exchange failed ({}): {}: {}",
            self.reason, self.action, self.source
        )
    }
}

impl std::error::Error for AgentSessionExchangeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Preserve the machine-readable Account Authority reason through `anyhow`
/// context so lifecycle-aware callers (notably explicit unbind) can distinguish
/// an irreversibly dead authorization from a transient authentication failure.
#[must_use]
pub fn agent_session_exchange_reason(error: &anyhow::Error) -> Option<&str> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<AgentSessionExchangeError>())
        .map(|error| error.reason.as_str())
}

/// Whether the authorization can never become valid again. KeyPackages bind
/// to the exact authorization Event, so these outcomes also make its pool
/// permanently unclaimable. A paused Agent is deliberately excluded because
/// resuming can make the same authorization usable again.
#[must_use]
#[cfg(test)]
fn agent_session_reason_is_irreversibly_terminal(reason: &str) -> bool {
    matches!(
        reason,
        "agent_deactivated"
            | "agent_key_authorization_expired"
            | "agent_key_authorization_revoked"
            | "superseded_by_repairing"
    )
}

pub fn transport_service_reason(error: &garth::Error) -> Option<&str> {
    match error {
        garth::Error::Api { error, .. } => error
            .extensions
            .get("reason_code")
            .and_then(serde_json::Value::as_str)
            .or_else(|| reason_code_from_message(&error.detail)),
        _ => None,
    }
}

fn agent_session_exchange_error(error: garth::Error) -> anyhow::Error {
    let reason = transport_service_reason(&error).unwrap_or_else(|| match &error {
        garth::Error::Api { error, .. } => error.code(),
        _ => "unknown",
    });
    let action = match reason {
        "agent_key_authorization_expired" => "the controller must re-authorize this runtime key",
        "agent_paused" => "the controller must resume this agent",
        "agent_deactivated" => "the agent is deactivated and must be provisioned again",
        "superseded_by_repairing" => {
            "this runtime key was replaced; import the new pairing bootstrap"
        }
        "capability_denied" => {
            "the requested runtime permissions are not approved; review the Agent permissions in Inkson before pairing again"
        }
        _ => "verify the pairing, authorization reference, scope, and service audience",
    };
    AgentSessionExchangeError {
        reason: reason.to_owned(),
        action,
        source: error,
    }
    .into()
}

/// Coauth's Arkret session-grant boundary currently carries the specific
/// rejection reason in the Problem `detail` string (`reason_code=...`) while
/// keeping the problem type at the broad `failed_precondition` category.
/// Accept that wire-compatible representation as well as the preferred
/// structured extension so callers never have to parse the rendered `anyhow`
/// chain.
#[must_use]
pub fn reason_code_from_message(message: &str) -> Option<&str> {
    const MARKER: &str = "reason_code=";
    let value = message.split_once(MARKER)?.1;
    let end = value
        .find(|character: char| {
            !character.is_ascii_alphanumeric() && character != '_' && character != '-'
        })
        .unwrap_or(value.len());
    let reason = &value[..end];
    (!reason.is_empty()).then_some(reason)
}

fn validate_agent_key_ref(key_ref: &ArkretKeyRef) -> anyhow::Result<()> {
    if matches!(key_ref, ArkretKeyRef::Keyring { .. }) {
        Ok(())
    } else {
        anyhow::bail!("Arkret Agent session keys must use key_ref kind=keyring")
    }
}

fn build_dpop_client(
    base_url: Url,
    signing_key: Arc<SigningKey>,
    access_token: String,
) -> garth::Result<Client> {
    agent_client_builder(base_url)
        .map_err(|error| garth::Error::Http(error.to_string()))?
        .auth(Auth::Dpop(DpopAuth::with_dpop_token(
            access_token,
            move |request| {
                arkret::dpop::build_dpop_proof(&request, signing_key.as_ref())
                    .map(|proof| proof.header_value)
                    .map_err(arkret::http_client::Error::from)
            },
        )))
        .build()
        .map_err(garth::Error::from)
}

/// Process-only original session proof, never parsed authority or a wire DTO.
pub struct ArkretNativeAgentCredentials {
    pub method: String,
    pub canonical_url: String,
    pub headers: reqwest::header::HeaderMap,
    pub operation: arkret::ServiceOperationId,
}

impl std::fmt::Debug for ArkretNativeAgentCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ArkretNativeAgentCredentials")
            .finish_non_exhaustive()
    }
}

/// Holds the SAME ephemeral session signer and live provider as normal receive.
/// No Clone/serde exposure; Debug omits the signer and credentials.
pub struct ArkretNativeCredentialSource {
    provider: ArkretAgentSessionProvider,
    factory: AgentAuthenticatedTransportFactory,
}

impl std::fmt::Debug for ArkretNativeCredentialSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ArkretNativeCredentialSource")
            .finish_non_exhaustive()
    }
}
impl ArkretNativeCredentialSource {
    pub async fn for_realm(&self, realm: &RealmId) -> anyhow::Result<Self> {
        let provider = if self.factory.content_realm.as_ref() == Some(realm)
            && self.factory.reply_strand.is_none()
        {
            self.provider.clone()
        } else {
            self.factory.content_provider(realm, None).await?
        };
        let factory = provider.factory().clone();
        Ok(Self { provider, factory })
    }

    pub async fn source_request(
        &self,
        event_id: &EventId,
    ) -> anyhow::Result<ArkretNativeAgentCredentials> {
        use arkret::signatures::http_signature::{
            HttpSignatureScenario, SignedRequestParts, sign_http_message_for_scenario,
        };
        use reqwest::header::{HeaderMap, HeaderValue};
        // Refresh/rebuild normal grant before host acquires any local current lock.
        garth::TransportProvider::provide(&self.provider).await?;
        let state = self
            .provider
            .session()
            .current_state()
            .context("native Agent session absent")?;
        self.factory.build(&state)?;
        let method = "GET";
        let path = format!("/_arkret/self/committed-events/{event_id}");
        let canonical_url = joined_htu(&self.factory.base_url, &path)?;
        let operation = arkret::ServiceOperationId::SelfCommittedEventResourceGetV1;
        anyhow::ensure!(
            operation.matches_http_request(method, &path),
            "native source operation mismatch"
        );
        let dpop = arkret::dpop::build_dpop_proof(
            &arkret::dpop::DpopProofRequest::new(method, canonical_url.clone())
                .access_token(state.session_grant.as_str().to_owned()),
            self.factory.dpop_signing_key.as_ref(),
        )?;
        anyhow::ensure!(
            dpop.jkt == self.factory.dpop_jkt,
            "native session holder changed"
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_str(&format!("DPoP {}", state.session_grant.as_str()))?,
        );
        headers.insert("dpop", HeaderValue::from_str(&dpop.header_value)?);
        let url = Url::parse(&canonical_url)?;
        let authority = url[url::Position::BeforeHost..url::Position::AfterPort].to_owned();
        let parts = SignedRequestParts {
            method: method.into(),
            target_uri: canonical_url.clone(),
            authority,
            path,
            headers: headers
                .iter()
                .map(|(k, v)| Ok((k.as_str().to_owned(), v.to_str()?.to_owned())))
                .collect::<anyhow::Result<Vec<_>>>()?,
            body_digest: None,
        };
        let signed = sign_http_message_for_scenario(
            &parts,
            HttpSignatureScenario::ClientSessionPopV1,
            &[],
            "sig1",
            &self.factory.dpop_jkt,
            arkret_canonical::Timestamp::now().as_second(),
            self.factory.dpop_signing_key.as_ref(),
        )?;
        headers.insert(
            "signature-input",
            HeaderValue::from_str(&signed.signature_input_header)?,
        );
        headers.insert(
            "signature",
            HeaderValue::from_str(&signed.signature_header)?,
        );
        Ok(ArkretNativeAgentCredentials {
            method: method.into(),
            canonical_url,
            headers,
            operation,
        })
    }
}

#[cfg(test)]
fn build_dpop_header(
    signing_key: &SigningKey,
    method: impl Into<String>,
    htu: impl Into<String>,
    access_token: Option<&str>,
) -> arkret::Result<String> {
    let mut request = arkret::dpop::DpopProofRequest::new(method, htu);
    if let Some(access_token) = access_token {
        request = request.access_token(access_token.to_owned());
    }
    Ok(arkret::dpop::build_dpop_proof(&request, signing_key).map(|proof| proof.header_value)?)
}

fn joined_htu(base_url: &Url, path: &str) -> anyhow::Result<String> {
    let mut url = base_url
        .join(path.trim_start_matches('/'))
        .with_context(|| format!("invalid Arkret endpoint path: {path}"))?;
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.to_string())
}

fn verify_agent_service_audience(expected: &DidCoreId, observed: &DidCoreId) -> anyhow::Result<()> {
    if expected != observed {
        return Err(AgentSessionExchangeError {
            reason: "station_identity_changed".to_owned(),
            action: "this saved pairing belongs to another Station identity; configure a new pairing for the current Station",
            source: garth::Error::Protocol(format!(
                "configured Station {expected}, discovered Station {observed}"
            )),
        }.into());
    }
    Ok(())
}

fn account_authority_base_url(origin: &str, gate: &str) -> anyhow::Result<Url> {
    let gate_url = Url::parse(gate)?;
    anyhow::ensure!(
        gate_url.origin().ascii_serialization() == origin
            && gate_url.query().is_none()
            && gate_url.fragment().is_none()
            && gate_url.username().is_empty()
            && gate_url.password().is_none(),
        "Account Authority gate changed its accepted origin"
    );
    let deployment = gate
        .strip_suffix('/')
        .unwrap_or(gate)
        .strip_suffix("/_arkret/gate/account")
        .context("Account Authority gate omitted the registered path")?;
    let base = Url::parse(&format!("{deployment}/"))?;
    anyhow::ensure!(
        joined_htu(&base, "/_arkret/gate/account")? == gate.strip_suffix('/').unwrap_or(gate),
        "Account Authority gate changed the deployment mount"
    );
    Ok(base)
}

fn agent_client_builder(base_url: Url) -> anyhow::Result<ClientBuilder> {
    // Agent conformance stacks run the resource and account authority
    // on loopback. The SDK keeps plaintext HTTP rejected for every non-loopback
    // host, including when this opt-in is enabled.
    #[cfg(feature = "arkret-conformance")]
    let discovery = super::conformance_client_scope(&base_url);
    let builder = ClientBuilder::new(base_url).allow_insecure_localhost();
    let builder = match savfox_http_client::custom_ca::configured_root_certificates()
        .context("load Arkret Agent CA certificates")?
    {
        Some(roots) => builder.tls_certs_merge(roots.into_iter().map(Into::into).collect()),
        None => builder,
    };
    #[cfg(feature = "arkret-conformance")]
    if let Some((namespace, port)) = discovery {
        return Ok(builder.loopback_service_discovery(namespace, port)?);
    }
    Ok(builder)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD_NO_PAD;
    use ed25519_dalek::Signature;
    use serde_json::Value;

    use super::*;

    #[test]
    fn reset_station_cannot_reuse_a_saved_agent_pairing_or_be_reported_as_bad_signature() {
        let prior = DidCoreId::new("ak:did_core:web:prior.example").unwrap();
        let current = DidCoreId::new("ak:did_core:web:current.example").unwrap();
        let error = verify_agent_service_audience(&prior, &current).unwrap_err();
        assert_eq!(
            agent_session_exchange_reason(&error),
            Some("station_identity_changed")
        );
        assert!(!agent_session_reason_is_irreversibly_terminal(
            "station_identity_changed"
        ));
        assert!(verify_agent_service_audience(&current, &current).is_ok());
    }

    #[test]
    fn private_submission_rejects_a_narrowed_writer_even_with_public_send() {
        let mut actions = vec![
            "ak.event.read".to_owned(),
            arkret_wire::CapabilityActionId::SIDECAR_WRITE.to_owned(),
            arkret::ServiceOperationId::SELF_EVENTS_COMMAND_SUBMIT_V1.to_owned(),
            "ak.message.create".to_owned(),
        ];
        assert!(private_submission_actions_cover(&actions));
        for index in 0..3 {
            let removed = actions.remove(index);
            assert!(!private_submission_actions_cover(&actions));
            actions.insert(index, removed);
        }
        actions.pop();
        assert!(private_submission_actions_cover(&actions));
    }

    fn signing_key() -> SigningKey {
        SigningKey::from_bytes(&[7_u8; 32])
    }

    pub(super) fn key_ref() -> ArkretKeyRef {
        ArkretKeyRef::InlineSeedBase64 {
            value: STANDARD_NO_PAD.encode([7_u8; 32]),
        }
    }

    fn authorization_event() -> EventId {
        EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [19; 32])
    }

    fn agent_session_state() -> SessionGrantState {
        static STATE: std::sync::OnceLock<SessionGrantState> = std::sync::OnceLock::new();
        STATE
            .get_or_init(|| {
                let public = arkret::base64url_encode(
                    SigningKey::from_bytes(&[44; 32]).verifying_key().to_bytes(),
                );
                let jwk = arkret_models_identity_fixture_jwk(public);
                let mut granted_scope =
                    savfox_channel_contract::arkret::default_agent_runtime_scope().unwrap();
                granted_scope.sort();
                let issuer = DidCoreId::new("ak:did_core:web:station.example").unwrap();
                SessionGrantState {
                    account_id: arkret::AccountId::new(
                        DidCoreId::new(
                            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG",
                        )
                        .unwrap(),
                        issuer.clone(),
                    ),
                    device_id: None,
                    grant_ref: arkret::SessionGrantRef::new(
                        issuer.clone(),
                        arkret::SessionGrantId::new(
                            "ak:session_grant:01904100-0000-7000-8000-000000000001",
                        )
                        .unwrap(),
                    ),
                    session_grant: arkret::SessionGrantSecret::from_bytes([17; 32]),
                    expires_at: arkret::canonical::normalize_timestamp_canonical(
                        arkret_canonical::Timestamp::now() + jiff::SignedDuration::from_mins(5),
                    ),
                    audience_id: issuer,
                    granted_scope,
                    session_public_key: jwk.clone().into_string(),
                    dpop_jkt: jwk.thumbprint_sha256().unwrap(),
                    pending_refresh: None,
                }
            })
            .clone()
    }

    // Authenticated-transport unit fixture only: this exercises the real signed
    // public request and response binding, not a native issuer or private overlay.
    fn record_test_issue(
        transport: &AgentSessionGrantTransport,
        state: &SessionGrantState,
        realms: Vec<RealmId>,
        strands: Vec<StrandId>,
    ) {
        let proof = arkret::dpop::build_dpop_proof(
            &arkret::dpop::DpopProofRequest::new(
                "POST",
                joined_htu(&transport.grant_base_url, SESSION_GRANT_PATH).unwrap(),
            ),
            &transport.dpop_signing_key,
        )
        .unwrap();
        let at = arkret_canonical::Timestamp::now();
        let input = AgentSessionGrantSigningInput::new(
            state.account_id.clone(),
            savfox_channel_contract::arkret::default_agent_runtime_scope().unwrap(),
            authorization_event(),
            arkret::RequestedAgentSessionGrantScope {
                realm_ids: realms,
                strand_ids: strands,
                track_names: Vec::new(),
            },
            AgentSessionGrantTarget {
                holder_jkt: proof.jkt,
                issuer_id: transport.issuer_id.clone(),
                canonical_target_uri: joined_htu(&transport.grant_base_url, SESSION_GRANT_PATH)
                    .unwrap(),
            },
            arkret::AgentSessionGrantProofInput {
                challenge: arkret::base64url_encode([37; 32]),
                audience_id: state.audience_id.clone(),
                issued_at: at,
                expires_at: at + jiff::SignedDuration::from_mins(5),
                verification_method: DidUrl::new(
                    "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1",
                )
                .unwrap(),
            },
        )
        .unwrap();
        let arkret::SessionGrantRequestBody::Agent(request) =
            sign_agent_session_request(input, &signing_key()).unwrap()
        else {
            unreachable!()
        };
        let outcome = arkret::SessionGrantResponseBody {
            account_id: state.account_id.clone(),
            issuer_id: state.grant_ref.issuer_id.clone(),
            device_id: None,
            session_grant: state.session_grant.clone(),
            expires_at: state.expires_at,
            session_grant_id: state.grant_ref.id.clone(),
            session_public_key: arkret::CanonicalSessionPublicJwk::new(
                state.session_public_key.clone(),
            )
            .unwrap(),
            audience_id: state.audience_id.clone(),
            granted_scope: state.granted_scope.clone(),
            previous_session_grant_id: None,
        };
        transport.accept_issue(request, outcome).unwrap();
    }

    fn arkret_models_identity_fixture_jwk(public: String) -> arkret::CanonicalSessionPublicJwk {
        arkret::CanonicalSessionPublicJwk::new(
            serde_json::json!({"kty":"OKP","crv":"Ed25519","x":public}).to_string(),
        )
        .unwrap()
    }

    fn test_session_transport() -> AgentSessionGrantTransport {
        let grant_base_url = Url::parse("https://arkret.example.org").unwrap();
        let transport = AgentSessionGrantTransport {
            bootstrap: agent_client_builder(grant_base_url.clone())
                .unwrap()
                .build()
                .unwrap(),
            grant_base_url,
            dpop_signing_key: Arc::new(SigningKey::from_bytes(&[44; 32])),
            issuer_id: agent_session_state().grant_ref.issuer_id.clone(),
            issued: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        };
        record_test_issue(&transport, &agent_session_state(), Vec::new(), Vec::new());
        transport
    }

    fn content_test_factory() -> AgentAuthenticatedTransportFactory {
        AgentAuthenticatedTransportFactory {
            base_url: Url::parse("https://arkret.example.org").unwrap(),
            account_id: agent_session_state().account_id.clone(),
            runtime_fence: Arc::new(|| true),
            agent_key_authorization_ref: authorization_event(),
            runtime_signing_key: Arc::new(signing_key()),
            dpop_signing_key: Arc::new(SigningKey::from_bytes(&[44; 32])),
            dpop_jkt: agent_session_state().dpop_jkt.clone(),
            verification_method: DidUrl::new(
                "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1",
            )
            .unwrap(),
            requested_scope: agent_session_state().granted_scope.clone(),
            session_transport: test_session_transport(),
            content_realm: None,
            reply_strand: None,
            key_scope: Default::default(),
            content_sessions: None,
        }
    }

    #[test]
    fn agent_scope_transport_factory_checks_every_initial_or_refreshed_grant() {
        let mut requested_scope =
            savfox_channel_contract::arkret::default_agent_runtime_scope().unwrap();
        requested_scope.sort();
        let factory = AgentAuthenticatedTransportFactory {
            base_url: Url::parse("https://arkret.example.org").unwrap(),
            account_id: agent_session_state().account_id.clone(),
            runtime_fence: Arc::new(|| true),
            agent_key_authorization_ref: authorization_event(),
            runtime_signing_key: Arc::new(signing_key()),
            dpop_signing_key: Arc::new(SigningKey::from_bytes(&[44; 32])),
            dpop_jkt: agent_session_state().dpop_jkt.clone(),
            verification_method: DidUrl::new(
                "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1",
            )
            .unwrap(),
            requested_scope: requested_scope.clone(),
            session_transport: test_session_transport(),
            content_realm: None,
            reply_strand: None,
            key_scope: Default::default(),
            content_sessions: None,
        };
        let mut state = agent_session_state();
        state.granted_scope = requested_scope.clone();
        factory
            .build(&state)
            .expect("exact current grant builds a transport");
        let mut other_station = state.clone();
        other_station.account_id.station_id =
            DidCoreId::new("ak:did_core:webvh:z6mkotherstation").unwrap();
        assert!(factory.build(&other_station).is_err());
        assert!(
            factory
                .refresh_options(&other_station, &SessionRefreshOptions::default())
                .is_err()
        );
        let mut other_audience = state.clone();
        other_audience.audience_id = DidCoreId::new("ak:did_core:webvh:z6mkotherstation").unwrap();
        assert!(factory.build(&other_audience).is_err());
        assert!(
            factory
                .refresh_options(&other_audience, &SessionRefreshOptions::default())
                .is_err()
        );
        let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let guarded = AgentAuthenticatedTransportFactory {
            runtime_fence: {
                let active = Arc::clone(&active);
                Arc::new(move || active.load(std::sync::atomic::Ordering::SeqCst))
            },
            ..factory.clone()
        };
        assert!(guarded.build(&state).is_ok());
        active.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(guarded.build(&state).is_err());
        assert!(
            guarded
                .refresh_options(&state, &SessionRefreshOptions::default())
                .is_err()
        );
        for invalid in [
            {
                let mut scope = requested_scope.clone();
                let unrequested = arkret::ServiceOperationId::ALL
                    .iter()
                    .find(|operation| {
                        !requested_scope
                            .iter()
                            .any(|action| action == operation.as_str())
                    })
                    .expect("an unrelated registered operation");
                scope.push(unrequested.as_str().to_owned());
                arkret_schema::agent_runtime_scope::complete_agent_runtime_scope(scope)
                    .expect("structurally complete overgrant")
            },
            {
                let mut scope = requested_scope.clone();
                scope.retain(|action| {
                    action != arkret::ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1
                });
                scope
            },
            vec!["ak.self.events.read.scan".to_owned()],
        ] {
            state.granted_scope = invalid;
            assert!(factory.build(&state).is_err());
        }
        state.granted_scope = requested_scope;
        state.expires_at = arkret_canonical::Timestamp::now() - jiff::SignedDuration::from_secs(1);
        assert!(factory.build(&state).is_err());
    }

    #[tokio::test]
    async fn opaque_public_issue_binds_the_runtime_without_fabricating_a_selection_overlay() {
        let state = agent_session_state();
        let factory = content_test_factory();
        factory.build(&state).unwrap();
        let issued = factory.session_transport.accepted_state(&state).unwrap();
        let signature = Signature::from_slice(
            &arkret::base64url_decode(&issued.request.proof.signature).unwrap(),
        )
        .unwrap();
        signing_key()
            .verifying_key()
            .verify_strict(
                &issued.request.proof.canonical_signing_bytes().unwrap(),
                &signature,
            )
            .unwrap();
        let provider = SessionTransportProvider::new(
            SessionEngine::with_state(factory.session_transport.clone(), state.clone()),
            factory,
            SessionRefreshOptions::default(),
        );
        let directory = tempfile::tempdir().unwrap();
        let store = super::super::crypto_state::FileArkretCryptoStore::new(
            directory.path(),
            "opaque-public-issue".into(),
        );
        store
            .accept_station_binding(&arkret::StationConnectionBinding {
                service_id: state.account_id.station_id.clone(),
                base_url: "https://arkret.example.org/".into(),
                trust_domain: arkret::TrustDomainId::new("ak:trust_domain:example.net").unwrap(),
                authentication_metadata: arkret::AuthenticationMetadata::minimal(),
            })
            .unwrap();
        let client = ArkretHttpClient::from_provider(&provider, &store)
            .await
            .unwrap();
        assert!(client.participation_observation().unwrap().is_none());
        let mut changed = state.clone();
        changed.session_grant = arkret::SessionGrantSecret::from_bytes([18; 32]);
        assert!(provider.factory().build(&changed).is_err());
        changed = state;
        changed.grant_ref.issuer_id = DidCoreId::new("ak:did_core:web:foreign.example").unwrap();
        assert!(provider.factory().build(&changed).is_err());
        let replaced_key = AgentAuthenticatedTransportFactory {
            agent_key_authorization_ref: EventId::from_digest(
                arkret::canonical::DigestSuite::Sha256,
                [20; 32],
            ),
            ..provider.factory().clone()
        };
        assert!(replaced_key.build(&agent_session_state()).is_err());
        let other_method = AgentAuthenticatedTransportFactory {
            verification_method: DidUrl::new(
                "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-2",
            )
            .unwrap(),
            ..provider.factory().clone()
        };
        assert!(other_method.build(&agent_session_state()).is_err());
    }

    #[tokio::test]
    async fn late_transport_refresh_cannot_remove_the_current_public_issuance_source() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        async fn receive(
            listener: &tokio::net::TcpListener,
            predecessor: &arkret::SessionGrantSecret,
        ) -> tokio::net::TcpStream {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                let read = socket.read(&mut chunk).await.unwrap();
                assert!(read > 0 && bytes.len() < 65_536);
                bytes.extend_from_slice(&chunk[..read]);
                if let Some(end) = bytes.windows(4).position(|value| value == b"\r\n\r\n") {
                    break end + 4;
                }
            };
            let headers = std::str::from_utf8(&bytes[..header_end]).unwrap();
            assert!(
                headers.starts_with("POST /_arkret/gate/account/session-grants/refresh HTTP/1.1")
            );
            let mut presentations = headers.lines().filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("authorization")
                    .then_some(value.trim())
            });
            let secret = arkret::SessionGrantSecret::new(
                presentations
                    .next()
                    .unwrap()
                    .strip_prefix("DPoP ")
                    .unwrap()
                    .to_owned(),
            )
            .unwrap();
            assert!(presentations.next().is_none());
            assert!(secret.as_str() == predecessor.as_str());
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            while bytes.len() < header_end + length {
                let read = socket.read(&mut chunk).await.unwrap();
                assert!(read > 0 && bytes.len() < 65_536);
                bytes.extend_from_slice(&chunk[..read]);
            }
            let request: SessionGrantRefreshRequestBody =
                serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap();
            request.validate(&secret).unwrap();
            assert!(
                !std::str::from_utf8(&bytes[header_end..header_end + length])
                    .unwrap()
                    .contains(predecessor.as_str())
            );
            assert!(
                serde_json::to_value(&request)
                    .unwrap()
                    .get("session_grant")
                    .is_none()
            );
            socket
        }
        async fn reply(
            mut socket: tokio::net::TcpStream,
            outcome: &arkret::SessionGrantResponseBody,
        ) {
            let bytes = serde_json::to_vec(outcome).unwrap();
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",bytes.len()).as_bytes()).await.unwrap();
            socket.write_all(&bytes).await.unwrap();
            socket.shutdown().await.unwrap();
        }
        fn state_from(outcome: &arkret::SessionGrantResponseBody) -> SessionGrantState {
            SessionGrantState {
                account_id: outcome.account_id.clone(),
                device_id: outcome.device_id.clone(),
                grant_ref: outcome.grant_ref(),
                session_grant: outcome.session_grant.clone(),
                expires_at: outcome.expires_at,
                audience_id: outcome.audience_id.clone(),
                granted_scope: outcome.granted_scope.clone(),
                session_public_key: outcome.session_public_key.clone().into_string(),
                dpop_jkt: outcome.session_public_key.thumbprint_sha256().unwrap(),
                pending_refresh: None,
            }
        }
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
            let mut factory = content_test_factory();
            factory.session_transport.grant_base_url = base;
            let transport = factory.session_transport.clone();
            let g0 = agent_session_state();
            let original = transport.accepted_state(&g0).unwrap().outcome;
            let mut g1 = original.clone();
            g1.session_grant_id = arkret::SessionGrantId::new(
                "ak:session_grant:01904100-0000-7000-8000-000000000002",
            )
            .unwrap();
            g1.session_grant = arkret::SessionGrantSecret::from_bytes([18; 32]);
            g1.previous_session_grant_id = Some(original.session_grant_id.clone());
            let mut g2 = g1.clone();
            g2.session_grant_id = arkret::SessionGrantId::new(
                "ak:session_grant:01904100-0000-7000-8000-000000000003",
            )
            .unwrap();
            g2.session_grant = arkret::SessionGrantSecret::from_bytes([19; 32]);
            g2.previous_session_grant_id = Some(g1.session_grant_id.clone());
            let request0 = factory
                .refresh_options(&g0, &SessionRefreshOptions::default())
                .unwrap()
                .request
                .unwrap();
            let late_transport = transport.clone();
            let late_request = request0.clone();
            let late =
                tokio::spawn(
                    async move { late_transport.refresh_session_grant(late_request).await },
                );
            // This is an actual pending HTTP response, not a reordered helper call.
            let pending = receive(&listener, &g0.session_grant).await;
            let early_transport = transport.clone();
            let early =
                tokio::spawn(async move { early_transport.refresh_session_grant(request0).await });
            reply(receive(&listener, &g0.session_grant).await, &g1).await;
            assert_eq!(early.await.unwrap().unwrap(), g1);
            let state1 = state_from(&g1);
            let request1 = factory
                .refresh_options(&state1, &SessionRefreshOptions::default())
                .unwrap()
                .request
                .unwrap();
            let next_transport = transport.clone();
            let next =
                tokio::spawn(async move { next_transport.refresh_session_grant(request1).await });
            reply(receive(&listener, &g1.session_grant).await, &g2).await;
            assert_eq!(next.await.unwrap().unwrap(), g2);
            let state2 = state_from(&g2);
            factory.build(&state2).unwrap();
            let before = transport
                .issued
                .lock()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            reply(pending, &g1).await;
            let refused = late.await.unwrap().unwrap_err().to_string();
            assert!(refused.contains("retained predecessor"), "{refused}");
            assert_eq!(
                transport
                    .issued
                    .lock()
                    .unwrap()
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>(),
                before
            );
            factory.build(&state2).unwrap();
        })
        .await
        .expect("bounded controlled refresh exchange");
    }

    #[test]
    fn agent_session_refresh_mints_valid_runtime_key_proof() {
        let state = agent_session_state();
        let authorization_event = authorization_event();
        let verification_method =
            DidUrl::new("did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-key-1")
                .unwrap();
        let first = mint_agent_session_refresh_proof(
            &state,
            &authorization_event,
            &verification_method,
            &signing_key(),
        )
        .expect("first refresh proof");
        assert_eq!(first.context, arkret::AgentSessionRefreshProofContext::V1);
        assert_eq!(first.audience_id, state.audience_id);
        assert_eq!(first.verification_method, verification_method);
        assert_eq!(
            first.request_canonical_digest,
            arkret::agent_session_refresh_request_digest(
                &state.session_grant,
                &state.account_id,
                &authorization_event,
                &state.audience_id,
                &first.verification_method,
            )
            .unwrap()
        );

        let bytes = first.canonical_signing_bytes().unwrap();
        let signature =
            Signature::from_slice(&arkret::base64url_decode(first.signature.as_str()).unwrap())
                .unwrap();
        signing_key()
            .verifying_key()
            .verify_strict(&bytes, &signature)
            .expect("refresh proof must be signed by the authorized runtime key");
    }

    #[test]
    fn agent_issuance_signs_closed_proof_and_authorization_request_digest() {
        let state = agent_session_state();
        let issued_at = arkret_canonical::Timestamp::now();
        let unsigned = AgentSessionGrantSigningInput::new(
            state.account_id.clone(),
            savfox_channel_contract::arkret::default_agent_runtime_scope().unwrap(),
            authorization_event(),
            arkret::RequestedAgentSessionGrantScope {
                realm_ids: Vec::new(),
                strand_ids: Vec::new(),
                track_names: Vec::new(),
            },
            AgentSessionGrantTarget {
                holder_jkt: state.dpop_jkt.clone(),
                issuer_id: state.grant_ref.issuer_id.clone(),
                canonical_target_uri: format!("https://arkret.example.org{SESSION_GRANT_PATH}"),
            },
            arkret::AgentSessionGrantProofInput {
                challenge: arkret::base64url_encode([37; 32]),
                audience_id: state.audience_id.clone(),
                issued_at,
                expires_at: issued_at + jiff::SignedDuration::from_mins(5),
                verification_method: DidUrl::new(
                    "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1",
                )
                .unwrap(),
            },
        )
        .unwrap();
        let expected_digest = unsigned.canonical_request_digest().unwrap();
        let request = sign_agent_session_request(unsigned, &signing_key()).unwrap();
        let arkret::SessionGrantRequestBody::Agent(request) = request else {
            panic!("Agent request expected")
        };
        assert_eq!(request.proof.request_canonical_digest, expected_digest);
        let bytes = request.proof.canonical_signing_bytes().unwrap();
        let signature =
            Signature::from_slice(&arkret::base64url_decode(&request.proof.signature).unwrap())
                .unwrap();
        signing_key()
            .verifying_key()
            .verify_strict(&bytes, &signature)
            .unwrap();
        let wire = serde_json::to_value(&request).unwrap();
        assert!(wire.get("device_id").is_none());
        assert_eq!(request.agent_key_authorization_ref, authorization_event());
        assert!(wire.get("dpop_binding_proof").is_none());
        assert_eq!(request.proof.holder_jkt.as_str(), state.dpop_jkt.as_str());
        let mut tampered = request.proof;
        tampered.request_canonical_digest =
            arkret::Hash::new(arkret::canonical::canonical_sha256(&"changed request").unwrap())
                .unwrap();
        assert!(
            signing_key()
                .verifying_key()
                .verify_strict(&tampered.canonical_signing_bytes().unwrap(), &signature)
                .is_err()
        );
    }

    #[test]
    fn agent_refresh_uses_authorization_event_without_a_device_and_rejects_other_principal() {
        let state = agent_session_state();
        let factory = AgentAuthenticatedTransportFactory {
            base_url: Url::parse("https://arkret.example.org").unwrap(),
            account_id: state.account_id.clone(),
            runtime_fence: Arc::new(|| true),
            agent_key_authorization_ref: authorization_event(),
            runtime_signing_key: Arc::new(signing_key()),
            dpop_signing_key: Arc::new(SigningKey::from_bytes(&[44; 32])),
            dpop_jkt: agent_session_state().dpop_jkt.clone(),
            verification_method: DidUrl::new(
                "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1",
            )
            .unwrap(),
            requested_scope: savfox_channel_contract::arkret::default_agent_runtime_scope()
                .unwrap(),
            session_transport: test_session_transport(),
            content_realm: None,
            reply_strand: None,
            key_scope: Default::default(),
            content_sessions: None,
        };
        let fallback = SessionRefreshOptions {
            request: None,
            expected_dpop_jkt: None,
        };
        let options = factory.refresh_options(&state, &fallback).unwrap();
        let Some(SessionGrantRefreshRequestBody::Agent(request)) = options.request else {
            panic!("Agent refresh expected")
        };
        request.validate(&state.session_grant).unwrap();
        assert!(
            serde_json::to_value(&request)
                .unwrap()
                .get("session_grant")
                .is_none()
        );
        assert_eq!(request.agent_account_id, state.account_id);
        assert_eq!(request.agent_key_authorization_ref, authorization_event());
        let wire = serde_json::to_value(&request).unwrap();
        assert!(wire.get("dpop_binding_proof").is_none());
        assert_eq!(
            request.agent_session_refresh_proof.audience_id,
            state.account_id.station_id
        );
        assert!(
            serde_json::to_value(&request)
                .unwrap()
                .get("device_id")
                .is_none()
        );
        let other_authorization =
            EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [20; 32]);
        assert_ne!(
            request.agent_session_refresh_proof.request_canonical_digest,
            arkret::agent_session_refresh_request_digest(
                &state.session_grant,
                &state.account_id,
                &other_authorization,
                &state.audience_id,
                &factory.verification_method
            )
            .unwrap()
        );
        let mut other = state;
        other.account_id.principal_id = DidCoreId::new("ak:did_core:web:other.example").unwrap();
        assert!(factory.refresh_options(&other, &fallback).is_err());
        assert!(factory.build(&other).is_err());
    }

    #[test]
    fn history_requires_read_and_scan_in_the_actual_grant() {
        let mut granted = vec!["ak.event.read".to_owned()];
        assert!(!history_actions_cover(&granted));
        granted.push(arkret::ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1.to_owned());
        assert!(history_actions_cover(&granted));
        granted.remove(0);
        assert!(!history_actions_cover(&granted));
    }

    #[test]
    fn reply_uses_a_distinct_signed_strand_when_realm_grant_is_narrowed() {
        let factory = content_test_factory();
        let realm = RealmId::new("ak:realm:AY789mrKRCQEVlbVgiTgLdjVO5oCMJiUCrF-D-JlRNxI").unwrap();
        let scope = arkret::ScopeRef::Realm {
            realm_id: realm.clone(),
        };
        let strand =
            StrandId::new("ak:strand:AT_TSQZlyY7Fu85J33nzo3fSau9RjJOeu21RspghP1gC").unwrap();
        let mut actions = vec![
            "ak.event.read".to_owned(),
            arkret::ServiceOperationId::SELF_EVENTS_COMMAND_SUBMIT_V1.to_owned(),
        ];
        let selector = reply_selector(&scope, &realm, &strand, &actions);
        assert_eq!(selector, Some(&strand));
        assert!(!content_actions_cover(&actions, selector));
        let arkret::SessionGrantRequestBody::Agent(request) =
            factory.fresh_content_request(&realm, selector).unwrap()
        else {
            panic!("Agent issue required")
        };
        request.validate().unwrap();
        assert!(request.agent_scope_request.realm_ids.is_empty());
        assert_eq!(
            request.agent_scope_request.strand_ids.as_slice(),
            std::slice::from_ref(&strand)
        );
        actions.push("ak.message.create".to_owned());
        assert_eq!(reply_selector(&scope, &realm, &strand, &actions), None);
        actions.remove(1);
        assert_eq!(
            reply_selector(&scope, &realm, &strand, &actions),
            Some(&strand)
        );
    }

    #[test]
    fn fresh_content_issue_binds_one_resource_and_a_new_signed_intent() {
        let factory = content_test_factory();
        let realm = RealmId::new("ak:realm:AY789mrKRCQEVlbVgiTgLdjVO5oCMJiUCrF-D-JlRNxI").unwrap();
        let before = factory.requested_scope.clone();
        let first = factory.fresh_content_request(&realm, None).unwrap();
        let second = factory.fresh_content_request(&realm, None).unwrap();
        assert_ne!(
            serde_json::to_value(&first).unwrap(),
            serde_json::to_value(&second).unwrap()
        );
        for request in [first, second] {
            let arkret::SessionGrantRequestBody::Agent(request) = request else {
                panic!("Agent issue required")
            };
            request.validate().unwrap();
            assert_eq!(
                request.agent_scope_request.realm_ids.as_slice(),
                std::slice::from_ref(&realm)
            );
            assert!(request.agent_scope_request.strand_ids.is_empty());
            assert_eq!(request.requested_scope, before);
            assert_eq!(
                request.agent_key_authorization_ref,
                factory.agent_key_authorization_ref
            );
            assert_eq!(
                request.proof.verification_method,
                factory.verification_method
            );
            let signature =
                Signature::from_slice(&arkret::base64url_decode(&request.proof.signature).unwrap())
                    .unwrap();
            factory
                .runtime_signing_key
                .verifying_key()
                .verify_strict(
                    &request.proof.canonical_signing_bytes().unwrap(),
                    &signature,
                )
                .unwrap();
        }
        assert_eq!(factory.requested_scope, before);
        let stopped = AgentAuthenticatedTransportFactory {
            runtime_fence: Arc::new(|| false),
            ..factory
        };
        assert!(stopped.fresh_content_request(&realm, None).is_err());
    }

    #[tokio::test]
    async fn content_session_reissues_unusable_grants_and_preserves_unknown_intent() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_rustls::{TlsAcceptor, rustls};
        let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.der().clone()], key.into())
        .unwrap();
        let tls = TlsAcceptor::from(Arc::new(config));
        let root = identity.cert.der().clone();
        for state_kind in [
            "fresh",
            "strand_reply",
            "narrowed",
            "invalidated",
            "expired",
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = Url::parse(&format!("https://{}/", listener.local_addr().unwrap())).unwrap();
            let issued = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let observed_issue = Arc::clone(&issued);
            let acceptor = tls.clone();
            let expected_htu = joined_htu(&base, SESSION_GRANT_PATH).unwrap();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = acceptor.accept(socket).await.unwrap();
                observed_issue.store(true, std::sync::atomic::Ordering::SeqCst);
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 4096];
                let header_end = loop {
                    let read = socket.read(&mut chunk).await.unwrap();
                    assert!(read > 0 && bytes.len() < 65_536);
                    bytes.extend_from_slice(&chunk[..read]);
                    if let Some(end) = bytes.windows(4).position(|value| value == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let headers = std::str::from_utf8(&bytes[..header_end]).unwrap();
                assert!(headers.starts_with("POST /_arkret/gate/account/session-grants HTTP/1.1"));
                let proof_jwt = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("dpop"))
                    .expect("issuer requires the holder proof")
                    .1
                    .trim();
                let proof =
                    arkret::dpop::verify_dpop_proof(&arkret::dpop::DpopVerificationRequest {
                        proof_jwt,
                        method: "POST",
                        htu: &expected_htu,
                        access_token: None,
                        expected_nonce: None,
                        now: arkret_canonical::Timestamp::now(),
                        max_age: jiff::SignedDuration::from_secs(300),
                        max_future_skew: jiff::SignedDuration::from_secs(30),
                    })
                    .unwrap();
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                while bytes.len() < header_end + length {
                    let read = socket.read(&mut chunk).await.unwrap();
                    assert!(read > 0 && bytes.len() < 65_536);
                    bytes.extend_from_slice(&chunk[..read]);
                }
                let request: arkret::SessionGrantRequestBody =
                    serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap();
                let arkret::SessionGrantRequestBody::Agent(agent) = &request else {
                    panic!("expected an Agent grant");
                };
                assert_eq!(agent.proof.holder_jkt, proof.jkt);
                assert_eq!(agent.proof.canonical_target_uri, expected_htu);
                // An unusable transient response establishes no issuance outcome.
                socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                socket.shutdown().await.unwrap();
                request
            });
            let mut factory = content_test_factory();
            factory.session_transport = AgentSessionGrantTransport {
                grant_base_url: base.clone(),
                bootstrap: ClientBuilder::new(base.clone())
                    // Only this test uses the isolated HTTPS loopback fixture.
                    .loopback_service_discovery("127.0.0.1", base.port_or_known_default().unwrap())
                    .unwrap()
                    .tls_certs_only(vec![root.clone()])
                    .auth(Auth::Dpop(DpopAuth::proof_only({
                        let expected_htu = joined_htu(&base, SESSION_GRANT_PATH).unwrap();
                        let holder_key = Arc::clone(&factory.dpop_signing_key);
                        move |request| {
                            if request.method != "POST"
                                || request.htu != expected_htu
                                || request.access_token.is_some()
                            {
                                return Err(arkret::http_client::Error::Protocol(
                                    "unexpected DPoP kickoff request shape".to_owned(),
                                ));
                            }
                            arkret::dpop::build_dpop_proof(
                                &arkret::dpop::DpopProofRequest::new("POST", expected_htu.clone()),
                                holder_key.as_ref(),
                            )
                            .map(|proof| proof.header_value)
                            .map_err(|error| {
                                arkret::http_client::Error::Protocol(error.to_string())
                            })
                        }
                    })))
                    .retry(arkret::http_client::RetryConfig::disabled())
                    .build()
                    .unwrap(),
                dpop_signing_key: Arc::clone(&factory.dpop_signing_key),
                issuer_id: factory.account_id.station_id.clone(),
                issued: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
            };
            let sessions = Arc::new(AgentContentSessions::default());
            factory.content_sessions = Some(Arc::clone(&sessions));
            let realm =
                RealmId::new("ak:realm:AY789mrKRCQEVlbVgiTgLdjVO5oCMJiUCrF-D-JlRNxI").unwrap();
            assert!(factory.require_runtime_resource(&realm, None).is_err());
            factory.key_scope.set(serde_json::from_value(serde_json::json!({"actions":factory.requested_scope,"resources":[{"kind":"realm","realm_id":realm}]})).unwrap()).unwrap();
            let outside =
                RealmId::new("ak:realm:ASOv-EoZPg5yuM1Pv__u1K8vD3Q9342GxwoWmkKwjqOn").unwrap();
            assert!(factory.require_runtime_resource(&outside, None).is_err());
            factory.require_runtime_resource(&realm, None).unwrap();
            let mut state = agent_session_state();
            if matches!(state_kind, "narrowed" | "invalidated") {
                state
                    .granted_scope
                    .retain(|action| action != "ak.event.read");
            } else if state_kind == "expired" {
                state.expires_at = arkret::canonical::normalize_timestamp_canonical(
                    arkret_canonical::Timestamp::now() - jiff::SignedDuration::from_secs(1),
                );
            }
            if state_kind != "expired" {
                record_test_issue(
                    &factory.session_transport,
                    &state,
                    vec![realm.clone()],
                    Vec::new(),
                );
            }
            assert_eq!(factory.build(&state).is_ok(), state_kind != "expired");
            let engine = if state_kind != "invalidated" {
                SessionEngine::with_state(factory.session_transport.clone(), state)
            } else {
                SessionEngine::new(factory.session_transport.clone())
            };
            let entry = Arc::new(tokio::sync::Mutex::new(PendingContentSession {
                request: None,
                engine: Some(engine),
            }));
            sessions
                .realms
                .lock()
                .unwrap()
                .insert(realm.clone(), Arc::clone(&entry));
            let strand = (state_kind == "strand_reply")
                .then(|| StrandId::from_event_id(&authorization_event()));
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                factory.content_provider(&realm, strand.as_ref()),
            )
            .await
            .expect("actual fresh issue has a bounded transport");
            if state_kind == "fresh" {
                assert!(result.is_ok());
                assert!(!issued.load(std::sync::atomic::Ordering::SeqCst));
                let entry = entry.lock().await;
                assert!(entry.engine.is_some());
                assert!(entry.request.is_none());
                server.abort();
                assert!(server.await.unwrap_err().is_cancelled());
                continue;
            }
            assert!(
                result.is_err(),
                "the old cached ceiling cannot serve content"
            );
            let observed = tokio::time::timeout(std::time::Duration::from_secs(5), server)
                .await
                .expect("a new issue must actually reach the issuer")
                .unwrap();
            let entry = if let Some(strand) = &strand {
                assert!(
                    entry.lock().await.engine.is_some(),
                    "independent Realm reader retained"
                );
                sessions
                    .replies
                    .lock()
                    .unwrap()
                    .get(&(realm.clone(), strand.clone()))
                    .unwrap()
                    .clone()
            } else {
                entry
            };
            let entry = entry.lock().await;
            assert!(entry.engine.is_none());
            assert_eq!(
                serde_json::to_value(entry.request.as_ref().unwrap()).unwrap(),
                serde_json::to_value(&observed).unwrap()
            );
            let arkret::SessionGrantRequestBody::Agent(request) = observed else {
                panic!("Agent issue required")
            };
            request.validate().unwrap();
            if let Some(strand) = strand {
                assert!(request.agent_scope_request.realm_ids.is_empty());
                assert_eq!(request.agent_scope_request.strand_ids, [strand]);
            } else {
                assert_eq!(request.agent_scope_request.realm_ids, [realm]);
                assert!(request.agent_scope_request.strand_ids.is_empty());
            }
            assert_eq!(
                request.agent_key_authorization_ref,
                factory.agent_key_authorization_ref
            );
            assert_eq!(request.requested_scope, factory.requested_scope);
        }
    }

    #[test]
    fn content_factory_rejects_missing_cross_resource_and_widened_refresh_ceilings() {
        let realm = RealmId::new("ak:realm:AY789mrKRCQEVlbVgiTgLdjVO5oCMJiUCrF-D-JlRNxI").unwrap();
        let other = RealmId::new("ak:realm:ASOv-EoZPg5yuM1Pv__u1K8vD3Q9342GxwoWmkKwjqOn").unwrap();
        let factory = AgentAuthenticatedTransportFactory {
            content_realm: Some(realm.clone()),
            ..content_test_factory()
        };
        let state = agent_session_state();
        assert!(factory.build(&state).is_err());
        let with_resources = |realms: Vec<RealmId>, strands: Vec<StrandId>| {
            let transport = test_session_transport();
            transport.issued.lock().unwrap().clear();
            record_test_issue(&transport, &state, realms, strands);
            AgentAuthenticatedTransportFactory {
                session_transport: transport,
                ..factory.clone()
            }
        };
        let exact = with_resources(vec![realm.clone()], Vec::new());
        assert!(exact.build(&state).is_ok());
        let options = exact
            .refresh_options(&state, &SessionRefreshOptions::default())
            .unwrap();
        let wire = serde_json::to_value(options.request.unwrap()).unwrap();
        assert!(wire.get("agent_scope_request").is_none());
        assert!(
            with_resources(vec![other.clone()], Vec::new())
                .build(&state)
                .is_err()
        );
        assert!(
            with_resources(vec![realm.clone(), other], Vec::new())
                .build(&state)
                .is_err()
        );
        assert!(
            with_resources(
                vec![realm],
                vec![
                    StrandId::new("ak:strand:AT_TSQZlyY7Fu85J33nzo3fSau9RjJOeu21RspghP1gC")
                        .unwrap()
                ]
            )
            .build(&state)
            .is_err()
        );
    }

    fn locator_page(
        cut: &str,
        revision: u64,
        ids: &[u8],
        next: Option<&str>,
    ) -> arkret_models_collaboration::sync_frames::demand_sync::RealmListPage {
        use arkret_models_collaboration::sync_frames::demand_sync::{
            AccountRealmView, RealmListMembership, RealmListPage,
        };
        RealmListPage {
            snapshot_cursor: format!("ak:cursor:{cut}"),
            snapshot_revision: revision,
            items: ids
                .iter()
                .map(|id| AccountRealmView {
                    realm_id: RealmId::from_event_id(&EventId::from_digest(
                        arkret::DigestSuite::Sha256,
                        [*id; 32],
                    )),
                    revision: 1,
                    activity_position: 1,
                    membership: RealmListMembership::Join,
                    title: None,
                    default_strand_id: None,
                })
                .collect(),
            has_more: next.is_some(),
            next_cursor: next.map(|value| format!("ak:cursor:{value}")),
        }
    }

    #[tokio::test]
    async fn joined_realm_locators_use_the_registered_account_list_over_real_http() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            for index in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let (end, length) = loop {
                    let mut block = [0u8; 4096];
                    let n = socket.read(&mut block).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&block[..n]);
                    if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..end]);
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        break (end + 4, length);
                    }
                };
                while bytes.len() < end + length {
                    let mut block = [0u8; 4096];
                    let n = socket.read(&mut block).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&block[..n]);
                }
                let headers = String::from_utf8_lossy(&bytes[..end]);
                let line = headers.lines().next().unwrap();
                let parts = line.split_whitespace().collect::<Vec<_>>();
                let request: AccountSubscribeParameters = if parts[0] == "GET" {
                    let url = Url::parse(&format!("http://station{}", parts[1])).unwrap();
                    let query = url
                        .query_pairs()
                        .collect::<std::collections::BTreeMap<_, _>>();
                    AccountSubscribeParameters {
                        include_authority_signatures: Some(true),
                        after: query.get("after").map(|value| value.to_string()),
                        catchup: Some(false),
                        filter: Some(serde_json::from_str(query.get("filter").unwrap()).unwrap()),
                        realm_list_parameters: Some(
                            serde_json::from_str(query.get("realm_list_parameters").unwrap())
                                .unwrap(),
                        ),
                        replace_filter: None,
                    }
                } else {
                    serde_json::from_slice(&bytes[end..end + length]).unwrap()
                };
                assert_eq!(request.filter.unwrap().realm_ids, Some(Vec::new()));
                let list = request.realm_list_parameters.unwrap();
                assert_eq!(list.limit, Some(100));
                assert_eq!(
                    list.after.as_ref().map(|value| value.as_str()),
                    if index == 0 {
                        None
                    } else {
                        Some("ak:cursor:AAAAAAAAAAAAAAAAAAAAAA")
                    }
                );
                assert!(
                    headers
                        .to_ascii_lowercase()
                        .contains("authorization: dpop ")
                );
                let page = if index == 0 {
                    locator_page("native-cut", 7, &[1], Some("AAAAAAAAAAAAAAAAAAAAAA"))
                } else {
                    locator_page("native-cut", 7, &[2], None)
                };
                let frame = serde_json::json!({"kind":"delta","cursor":format!("ak:cursor:account{index}"),"realm_list":page});
                let body = format!("{}\n", serde_json::to_string(&frame).unwrap());
                socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",body.len()).as_bytes()).await.unwrap();
                socket.write_all(body.as_bytes()).await.unwrap();
            }
        });
        let factory = AgentAuthenticatedTransportFactory {
            base_url: base.clone(),
            ..content_test_factory()
        };
        let state = agent_session_state();
        let inner = factory.build(&state).unwrap();
        let provider = SessionTransportProvider::new(
            SessionEngine::with_state(factory.session_transport.clone(), state.clone()),
            factory,
            SessionRefreshOptions::default(),
        );
        let binding = arkret::StationConnectionBinding {
            service_id: state.audience_id.clone(),
            base_url: base.to_string(),
            trust_domain: arkret::TrustDomainId::new("ak:trust_domain:station.example").unwrap(),
            authentication_metadata: arkret::AuthenticationMetadata::minimal(),
        };
        let own = provider
            .own_station_result_client(inner.clone(), binding.clone())
            .unwrap();
        let client = ArkretHttpClient {
            inner,
            sidecar_sources: Arc::default(),
            private_exchanges: None,
            own_station: Some(own),
            session_provider: Some(provider),
            station_binding: Some(binding),
        };
        let realms = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.joined_realm_locators(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(realms.len(), 2);
        server.await.unwrap();
    }

    #[test]
    fn joined_locators_keep_one_cut_and_duplicate_pages_cannot_restart_it() {
        use arkret_models_collaboration::sync_frames::demand_sync::RealmListMembership;
        let mut pages = JoinedRealmLocatorPages::default();
        let mut first = locator_page("cut", 7, &[1, 2], Some("page1"));
        first.items[1].membership = RealmListMembership::Knock;
        assert_eq!(
            pages.push(None, &first).unwrap(),
            Some("ak:cursor:page1".into())
        );
        assert_eq!(
            pages.push(None, &first).unwrap(),
            Some("ak:cursor:page1".into())
        );
        // Account/live-head progress is not a Realm-list cut replacement.
        let second = locator_page("cut", 7, &[3], None);
        assert!(
            pages
                .push(Some("ak:cursor:page1"), &second)
                .unwrap()
                .is_none()
        );
        assert!(pages.finished);
        assert_eq!(pages.joined.len(), 2);
        assert!(
            pages.push(None, &first).unwrap().is_none(),
            "late exact duplicate preserves completed progress"
        );
        assert_eq!(pages.joined.len(), 2);
    }

    #[test]
    fn joined_locator_withdrawal_during_paging_wins_over_frozen_join() {
        use arkret_models_collaboration::sync_frames::demand_sync::{
            RealmListChanges, RealmListRemoval,
        };
        let mut pages = JoinedRealmLocatorPages::default();
        let first = locator_page("cut", 7, &[1], Some("page1"));
        let second = locator_page("cut", 7, &[2], None);
        pages.push(None, &first).unwrap();
        pages
            .changes(&RealmListChanges {
                upserts: vec![],
                removals: first
                    .items
                    .iter()
                    .chain(&second.items)
                    .map(|item| RealmListRemoval {
                        realm_id: item.realm_id.clone(),
                        revision: item.revision + 1,
                    })
                    .collect(),
            })
            .unwrap();
        pages.push(Some("ak:cursor:page1"), &second).unwrap();
        assert!(pages.joined.is_empty());
    }

    #[test]
    fn joined_locator_pages_reject_mixed_cuts_wrong_frontiers_and_equivocation() {
        let first = locator_page("cut", 7, &[1], Some("page1"));
        for bad in [
            locator_page("other", 7, &[2], None),
            locator_page("cut", 8, &[2], None),
            locator_page("cut", 7, &[1], None),
            locator_page("cut", 7, &[2], Some("page1")),
        ] {
            let mut pages = JoinedRealmLocatorPages::default();
            let _ = pages.push(None, &first).unwrap();
            assert!(pages.push(Some("ak:cursor:page1"), &bad).is_err());
            assert_eq!(pages.joined.len(), 1);
            assert!(!pages.finished);
        }
        let mut pages = JoinedRealmLocatorPages::default();
        let _ = pages.push(None, &first).unwrap();
        assert!(
            pages
                .push(None, &locator_page("cut", 7, &[9], Some("page1")))
                .is_err()
        );
        assert!(
            pages
                .push(
                    Some("ak:cursor:unknown"),
                    &locator_page("cut", 7, &[2], None)
                )
                .is_err()
        );
        assert!(
            pages
                .push(
                    Some("ak:cursor:page1"),
                    &locator_page("cut", 7, &[], Some("page2"))
                )
                .is_err()
        );
    }

    #[test]
    fn session_dpop_key_is_distinct_from_agent_runtime_key() {
        let runtime_key = signing_key();
        let dpop_key = generate_session_dpop_signing_key();

        assert_ne!(runtime_key.to_bytes(), dpop_key.to_bytes());
        let dpop_proof = arkret::dpop::build_dpop_proof(
            &arkret::dpop::DpopProofRequest::new(
                "POST",
                "https://arkret.example/_arkret/gate/account/session-grants",
            ),
            &dpop_key,
        )
        .expect("DPoP proof");
        let runtime_proof = arkret::dpop::build_dpop_proof(
            &arkret::dpop::DpopProofRequest::new(
                "POST",
                "https://arkret.example/_arkret/gate/account/session-grants",
            ),
            &runtime_key,
        )
        .expect("runtime-key proof");
        assert_ne!(dpop_proof.jkt, runtime_proof.jkt);
    }

    #[test]
    fn dpop_header_binds_access_token_ath() {
        let header = build_dpop_header(
            &signing_key(),
            "GET",
            "https://arkret.example/_arkret/self/events",
            Some("session-grant-token"),
        )
        .expect("dpop header");
        let parts: Vec<&str> = header.split('.').collect();
        assert_eq!(parts.len(), 3);

        let protected: Value =
            serde_json::from_slice(&arkret::base64url_decode(parts[0]).unwrap()).unwrap();
        let payload: Value =
            serde_json::from_slice(&arkret::base64url_decode(parts[1]).unwrap()).unwrap();

        assert_eq!(protected["typ"], "dpop+jwt");
        // Assert against the SDK constant: the DPoP proof algorithm name is
        // generated from the spec registry, so hard-coding it here silently
        // rots when the registry moves (it did: `EdDSA` -> `Ed25519`).
        assert_eq!(protected["alg"], arkret::dpop::DPOP_PROOF_ALG);
        assert_eq!(payload["htm"], "GET");
        assert_eq!(payload["htu"], "https://arkret.example/_arkret/self/events");
        assert_eq!(
            payload["ath"],
            arkret::dpop::dpop_access_token_hash("session-grant-token")
        );
        assert_ne!(
            payload["ath"],
            arkret::dpop::dpop_access_token_hash("other-token")
        );
    }

    #[test]
    fn agent_provider_requires_platform_keyring_reference() {
        let inline = key_ref();
        assert!(validate_agent_key_ref(&inline).is_err());
        assert!(
            validate_agent_key_ref(&ArkretKeyRef::Keyring {
                service: "savfox-arkret".to_owned(),
                account: "agent-1".to_owned(),
            })
            .is_ok()
        );
    }

    #[test]
    fn agent_client_allows_only_insecure_loopback() {
        for url in ["http://127.0.0.1:8787", "http://localhost:8787"] {
            agent_client_builder(Url::parse(url).unwrap())
                .expect("Arkret Agent HTTP transport should build")
                .build()
                .expect("loopback HTTP should be available for local conformance stacks");
        }

        assert!(
            agent_client_builder(Url::parse("http://accounts.example:8787").unwrap())
                .expect("Arkret Agent HTTP transport should build")
                .build()
                .is_err(),
            "non-loopback HTTP must remain rejected"
        );
    }

    #[test]
    fn agent_session_errors_preserve_actionable_reason_codes() {
        for (reason, expected) in [
            (
                "agent_key_authorization_expired",
                "controller must re-authorize",
            ),
            ("agent_paused", "controller must resume"),
            ("agent_deactivated", "must be provisioned again"),
            ("superseded_by_repairing", "new pairing bootstrap"),
        ] {
            let envelope = arkret::Problem::from_code("failed_precondition", "rejected")
                .with_extension("reason_code", serde_json::json!(reason));
            let error = agent_session_exchange_error(garth::Error::Api {
                status: 412,
                retry_after: None,
                error: Box::new(envelope),
            });
            assert_eq!(agent_session_exchange_reason(&error), Some(reason));
            let rendered = error.to_string();
            assert!(rendered.contains(reason), "{rendered}");
            assert!(rendered.contains(expected), "{rendered}");
        }
    }

    #[test]
    fn agent_scope_structured_service_reasons_keep_recovery_layers() {
        for (reason, recovery) in [
            (
                "agent_key_scope_reauthorization_required",
                "controller_sign_new_explicit_key_authorization_same_agent",
            ),
            (
                "agent_session_scope_refresh_required",
                "fresh_issue_within_current_key_ceiling_refresh_only_narrows_predecessor",
            ),
        ] {
            let envelope = arkret::Problem::from_code("failed_precondition", "rejected")
                .with_extension("reason_code", serde_json::json!(reason));
            let error = agent_session_exchange_error(garth::Error::Api {
                status: 412,
                retry_after: None,
                error: Box::new(envelope),
            });
            let actual = agent_session_exchange_reason(&error).unwrap();
            assert_eq!(actual, reason);
            assert_eq!(
                savfox_channel_contract::arkret::agent_scope_recovery(actual),
                Some(recovery)
            );
        }
    }

    #[test]
    fn agent_session_errors_preserve_message_encoded_reason_codes() {
        let envelope = arkret::Problem::from_code(
            "failed_precondition",
            "reason_code=agent_deactivated; failed_precondition",
        );
        let error = agent_session_exchange_error(garth::Error::Api {
            status: 403,
            retry_after: None,
            error: Box::new(envelope),
        });

        assert_eq!(
            agent_session_exchange_reason(&error),
            Some("agent_deactivated")
        );
        assert!(agent_session_reason_is_irreversibly_terminal(
            agent_session_exchange_reason(&error).unwrap()
        ));
    }

    #[test]
    fn only_irreversible_agent_session_failures_allow_terminal_cleanup() {
        for reason in [
            "agent_deactivated",
            "agent_key_authorization_expired",
            "agent_key_authorization_revoked",
            "superseded_by_repairing",
        ] {
            assert!(agent_session_reason_is_irreversibly_terminal(reason));
        }
        for reason in ["agent_paused", "proof_invalid", "unknown"] {
            assert!(!agent_session_reason_is_irreversibly_terminal(reason));
        }
    }

    #[test]
    fn account_authority_keeps_the_exact_deployment_mount() {
        for suffix in ["", "/"] {
            let gate = format!("https://issuer.example/path/_arkret/gate/account{suffix}");
            let base = account_authority_base_url("https://issuer.example", &gate).unwrap();
            assert_eq!(base.as_str(), "https://issuer.example/path/");
            assert!(account_authority_base_url("https://other.example", &gate).is_err());
        }
    }
}
