use arkret_canonical::Timestamp;
use arkret_wire::{
    EndpointId, KeyOperationSignature, MlsJoinAdmissionReceipt, MlsJoinCommitment,
    MlsJoinReservation, MlsJoinSigner, MlsLeafAllocation, StreamCommitId,
};

use super::*;

struct ClaimFixture {
    fields: arkret::PeerKeyPackagesClaimFields,
    binding: KeyPackagesClaimServiceBinding,
    target: MlsJoinSigner,
    committer: MlsJoinSigner,
    generation: StreamCommitId,
    now: Timestamp,
}

fn signature(signer: &str, seed: u8, bytes: &[u8]) -> KeyOperationSignature {
    arkret_signatures::keypackages::sign_keypackage_signing_input(&[seed; 32], signer, bytes)
        .unwrap()
}

fn fixture() -> ClaimFixture {
    let realm = RealmId::new("ak:realm:AY789mrKRCQEVlbVgiTgLdjVO5oCMJiUCrF-D-JlRNxI").unwrap();
    let scope = arkret::ScopeRef::realm(realm.clone());
    let binding = KeyPackagesClaimServiceBinding {
        source_id: DidCoreId::new("ak:did_core:web:source.example").unwrap(),
        destination_id: DidCoreId::new("ak:did_core:web:destination.example").unwrap(),
    };
    let device = |holder: &str, station: &DidCoreId, device: &str, key: u8| MlsJoinSigner {
        actor_id: arkret::ActorId::account(arkret::AccountId::new(
            DidCoreId::new(format!("ak:did_core:web:{holder}.example")).unwrap(),
            station.clone(),
        )),
        endpoint: EndpointId::Device {
            device_id: arkret::DeviceId::new(device).unwrap(),
        },
        authorization_event_ref: EventId::from_digest(crate::arkret::DIGEST_SUITE, [key; 32]),
        verification_method: DidUrl::new(format!("did:web:{holder}.example#{device}")).unwrap(),
    };
    let target = device(
        "bob",
        &binding.destination_id,
        "ak:device:01904100-0000-7000-8000-00000000000e",
        8,
    );
    let committer = device(
        "alice",
        &binding.source_id,
        "ak:device:01904100-0000-7000-8000-00000000000f",
        7,
    );
    let generation = StreamCommitId::from_digest([15; 32]);
    let now = arkret::canonical::normalize_timestamp_canonical(arkret_canonical::Timestamp::now());
    let EndpointId::Device { device_id } = &target.endpoint else {
        unreachable!()
    };
    let fields = serde_json::from_value(serde_json::json!({
        "claim_request_token": arkret::base64url_encode([1; 16]),
        "claim_kind": "realm_membership",
        "requester_account_id": committer.actor_id.as_account_id().unwrap(),
        "target_account_id": target.actor_id.as_account_id().unwrap(),
        "target_device_ids": [device_id],
        "target_membership_commit_id": generation,
        "intended_scope": scope,
        "mls_group_id": scope.canonical_mls_group_id().unwrap(),
        "required_capabilities": ["ak.content.v1", "mimi.content.v1"],
        "expires_at": arkret::canonical::format_timestamp_canonical(now + jiff::SignedDuration::from_mins(5)),
    })).unwrap();
    ClaimFixture {
        fields,
        binding,
        target,
        committer,
        generation,
        now,
    }
}

impl ClaimFixture {
    fn authorize(
        &self,
        evidence: ArkretMlsClaimEvidence,
    ) -> anyhow::Result<KeyPackagesClaimRequestBody> {
        let EndpointId::Device { device_id } = self.committer.endpoint.clone() else {
            unreachable!()
        };
        let auth = PeerKeyPackageRequesterAuthorization::Device {
            verification_method: self.committer.verification_method.clone(),
            requester_device_id: device_id,
            device_authorize_event_id: self.committer.authorization_event_ref.clone(),
            signed_at: self.now,
            signature: signature(self.committer.verification_method.as_str(), 7, b""),
        };
        build_mls_key_packages_claim_request(
            self.fields.clone(),
            evidence,
            self.binding.clone(),
            auth,
            &tests::key_ref(),
        )
    }
}

fn verify_request(
    request: &KeyPackagesClaimRequestBody,
    fields: &arkret::PeerKeyPackagesClaimFields,
) -> anyhow::Result<()> {
    let input = arkret::keypackage_claim_authorization_signing_bytes(
        fields,
        &request.service_binding,
        &request.requester_authorization,
    )?;
    let (method, sig) = match &request.requester_authorization {
        PeerKeyPackageRequesterAuthorization::Agent {
            verification_method,
            signature,
            ..
        }
        | PeerKeyPackageRequesterAuthorization::Device {
            verification_method,
            signature,
            ..
        } => (verification_method, signature),
        _ => unreachable!(),
    };
    Ok(
        arkret_signatures::keypackages::verify_keypackage_signing_input(
            &SigningKey::from_bytes(&[7; 32]).verifying_key().to_bytes(),
            method.as_str(),
            &input,
            sig,
        )?,
    )
}

#[test]
fn authorized_agent_requester_signs_its_native_identity_and_target_generation() {
    let mut f = fixture();
    f.fields.requester_account_id = None;
    let method = "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime";
    let authorization = PeerKeyPackageRequesterAuthorization::Agent {
        verification_method: DidUrl::new(method).unwrap(),
        requester_agent_id: DidCoreId::new(
            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG",
        )
        .unwrap(),
        agent_key_authorize_event_id: f.committer.authorization_event_ref.clone(),
        signed_at: f.now,
        signature: signature(method, 7, b""),
    };
    let request = build_mls_key_packages_claim_request(
        f.fields.clone(),
        ArkretMlsClaimEvidence::Independent,
        f.binding.clone(),
        authorization.clone(),
        &tests::key_ref(),
    )
    .unwrap();
    assert_eq!(request.unsigned_request(), f.fields);
    verify_request(&request, &f.fields).unwrap();
    let mut other = f.fields.clone();
    other.target_membership_commit_id = Some(StreamCommitId::from_digest([22; 32]));
    assert!(verify_request(&request, &other).is_err());
    let mut wrong = authorization;
    if let PeerKeyPackageRequesterAuthorization::Agent {
        requester_agent_id, ..
    } = &mut wrong
    {
        *requester_agent_id = DidCoreId::new("ak:did_core:web:other.example").unwrap();
    }
    assert!(
        build_mls_key_packages_claim_request(
            f.fields,
            ArkretMlsClaimEvidence::Independent,
            f.binding,
            wrong,
            &tests::key_ref(),
        )
        .is_err()
    );
}

#[test]
fn ordinary_device_claim_signs_the_winning_receipt_and_generation() {
    let f = fixture();
    assert!(f.authorize(ArkretMlsClaimEvidence::Independent).is_err());
    let station_method = "did:web:source.example#station";
    let mut reservation = MlsJoinReservation {
        admission_id: "018efe18-6042-7000-8000-000000000002".to_owned(),
        join_event_ref: EventId::from_digest(crate::arkret::DIGEST_SUITE, [13; 32]),
        join_event_envelope_digest: claim_original_digest(&"join").unwrap(),
        realm_id: f.fields.intended_scope.require_realm_id().unwrap().clone(),
        effective_scope: f.fields.intended_scope.clone(),
        governance_generation: 1,
        base_group_state_ref: EventId::from_digest(crate::arkret::DIGEST_SUITE, [12; 32]),
        previous_epoch: 1,
        key_access_revision: 1,
        cipher_suite: NonEmptyString::new("MLS_128_DHKEMX25519_AES128GCM_SHA256_Ed25519").unwrap(),
        target: f.target.clone(),
        committer: f.committer.clone(),
        successor: f.committer.clone(),
        issuer_station_id: f.binding.source_id.clone(),
        issued_at: f.now,
        expires_at: f.fields.expires_at,
        signature: signature(f.target.verification_method.as_str(), 8, b""),
        post_join_claim_max_count: Some(1),
        timeout_authorization: Some(
            arkret_wire::MlsTimeoutAuthorization::LeaveIfNoAdmittedAddAndNoActiveLeaf,
        ),
    };
    let signing_input = reservation.signing_bytes().unwrap();
    let signing_json = signing_input
        .strip_prefix(b"ak.mls_join_reservation.v1\n")
        .unwrap();
    let transcript: serde_json::Value = serde_json::from_slice(signing_json).unwrap();
    assert_eq!(transcript["post_join_claim_max_count"], 1);
    assert_eq!(
        transcript["timeout_authorization"],
        "leave_if_no_admitted_add_and_no_active_leaf"
    );
    reservation.signature = signature(f.target.verification_method.as_str(), 8, &signing_input);
    let mut commitment = MlsJoinCommitment {
        reservation_digest: claim_original_digest(&reservation).unwrap(),
        claim_attestation: None,
        signature: signature(f.committer.verification_method.as_str(), 7, b""),
    };
    commitment.signature = signature(
        f.committer.verification_method.as_str(),
        7,
        &commitment.signing_bytes().unwrap(),
    );
    let mut receipt = arkret_wire::MlsJoinSignedReceipt {
        commitment_digest: claim_original_digest(&commitment).unwrap(),
        issued_at: f.now,
        signature: signature(station_method, 9, b""),
    };
    receipt.signature = signature(station_method, 9, &receipt.signing_bytes().unwrap());
    let receipt = MlsJoinAdmissionReceipt {
        reservation,
        commitment,
        receipt,
    };
    let request = f
        .authorize(ArkretMlsClaimEvidence::JoinReceipt(Box::new(
            receipt.clone(),
        )))
        .unwrap();
    assert_eq!(
        request.mls_join_admission_receipt.as_deref(),
        Some(&receipt)
    );
    receipt
        .commitment
        .validate_for(&receipt.reservation)
        .unwrap();
    assert_eq!(
        receipt.receipt.commitment_digest,
        claim_original_digest(&receipt.commitment).unwrap()
    );
    assert_eq!(request.target_membership_commit_id, Some(f.generation));
    verify_request(&request, &request.unsigned_request()).unwrap();
    let mut wrong = request.unsigned_request();
    wrong.target_membership_commit_id = Some(StreamCommitId::from_digest([23; 32]));
    assert!(verify_request(&request, &wrong).is_err());
}

#[test]
fn leaf_claim_signs_only_the_authorized_device_and_generation() {
    let mut f = fixture();
    let mut allocation = MlsLeafAllocation {
        nonce: Base64UrlString::new(arkret::base64url_encode([13; 32])).unwrap(),
        genesis_event_ref: EventId::from_digest(crate::arkret::DIGEST_SUITE, [14; 32]),
        target_membership_commit_id: f.generation.clone(),
        effective_scope: f.fields.intended_scope.clone(),
        target: f.target.clone(),
        committer: f.committer.clone(),
        issued_at: f.now,
        expires_at: f.fields.expires_at,
        replaced_leaf: None,
        maintenance_authority_event_ref: None,
        signature: None,
    };
    allocation.signature = Some(signature(
        f.target.verification_method.as_str(),
        8,
        &allocation.signing_bytes().unwrap(),
    ));
    let evidence = ArkretMlsClaimEvidence::LeafAllocation(Box::new(allocation.clone()));
    let request = f.authorize(evidence.clone()).unwrap();
    assert_eq!(
        request
            .leaf_allocation
            .as_ref()
            .unwrap()
            .signing_bytes()
            .unwrap(),
        allocation.signing_bytes().unwrap()
    );
    assert_eq!(request.leaf_allocation.as_deref(), Some(&allocation));
    verify_request(&request, &request.unsigned_request()).unwrap();
    f.fields.target_membership_commit_id = Some(StreamCommitId::from_digest([23; 32]));
    assert!(f.authorize(evidence).is_err());
}
