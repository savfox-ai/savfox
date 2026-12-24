//! Bind a recipient Welcome to its checked KeyPackage claim and accepted Commit.

use arkret::{
    ActorId, CommittedEventFullView, DidCoreId, EventId, KeyPackageClaimRecord,
    KeyPackagesClaimResponseBody, MlsEndpointIdentity, MlsWelcomeDelivery,
};

use super::crypto_state::mls_key_package_record_from_claim;

#[derive(Clone, Debug)]
pub struct VerifiedMlsLeafAuthority {
    pub actor_id: ActorId,
    pub endpoint: MlsEndpointIdentity,
    pub device_authorize_event_id: Option<EventId>,
}

impl VerifiedMlsLeafAuthority {
    /// Call only after the claim outcome and its Station receipt are verified.
    pub fn from_verified_claim(claim: &KeyPackageClaimRecord) -> anyhow::Result<Self> {
        let record = mls_key_package_record_from_claim(claim)?;
        Ok(Self::from_checked_endpoint(claim, record.endpoint))
    }

    fn from_checked_endpoint(claim: &KeyPackageClaimRecord, endpoint: MlsEndpointIdentity) -> Self {
        Self {
            actor_id: claim.actor_id.clone(),
            endpoint,
            device_authorize_event_id: claim.device_authorize_event_id.clone(),
        }
    }
}

/// Derive this endpoint's Add authority only after the caller has verified the
/// claim outcome's Station signature and the delivery's producer proof. The
/// accepted full Commit view, rather than a bare Event, supplies the stream
/// coordinate that the MLS join will subsequently check.
pub fn verified_welcome_leaf_authority(
    delivery: &MlsWelcomeDelivery,
    accepted_commit: &CommittedEventFullView,
    local_endpoint: &MlsEndpointIdentity,
    claim_outcome: &KeyPackagesClaimResponseBody,
    local_station: &DidCoreId,
    endpoint_authorization: &EventId,
) -> anyhow::Result<VerifiedMlsLeafAuthority> {
    accepted_commit.validate_shape()?;
    anyhow::ensure!(
        delivery.effective_scope == accepted_commit.event.scope_ref
            && accepted_commit.commit.stream_ref == accepted_commit.event.stream_ref()?,
        "MLS Welcome and accepted Commit belong to different scopes"
    );
    anyhow::ensure!(
        local_endpoint.matches_actor(&delivery.recipient_actor_id),
        "MLS Welcome recipient differs from the local endpoint principal"
    );
    let endpoint = match local_endpoint {
        MlsEndpointIdentity::HumanDevice { device_id, .. }
        | MlsEndpointIdentity::RealmDevice { device_id, .. } => garth::LocalMlsEndpoint::device(
            delivery.effective_scope.clone(),
            delivery.recipient_actor_id.clone(),
            device_id.clone(),
        ),
        MlsEndpointIdentity::AgentRuntime {
            verification_method,
            agent_key_authorize_event_id,
            ..
        } => {
            anyhow::ensure!(
                agent_key_authorize_event_id == endpoint_authorization,
                "MLS Welcome Agent endpoint authorization differs from the current binding"
            );
            garth::LocalMlsEndpoint::agent_runtime(
                delivery.effective_scope.clone(),
                delivery.recipient_actor_id.clone(),
                verification_method.clone(),
            )
        }
    };
    let claim = garth::mls::verify_welcome_claim(
        delivery,
        &endpoint,
        accepted_commit,
        claim_outcome,
        local_station,
        endpoint_authorization,
    )?;
    let record = arkret::mls_key_package_record_for_accepted_add(&claim, accepted_commit)?;
    Ok(VerifiedMlsLeafAuthority::from_checked_endpoint(
        &claim,
        record.endpoint,
    ))
}
