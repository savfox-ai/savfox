//! Product scope candidates for new Arkret Agent pairings.
//!
//! Completion belongs only to authoring a new candidate. Accepted provision,
//! key and session scopes must retain their exact commitments and are never
//! upgraded by this module.

use arkret_wire::{Did, DidCoreId, DidUrl, ServiceOperationId, project_did_to_core_id};

/// Check that a complete verification-method DID URL projects to the stable
/// Agent identity core carried by pairing and runtime records.
///
/// This is validation only: callers must obtain the complete DID URL from the
/// Agent/controller identity flow and must not manufacture it from a core id.
#[must_use]
pub fn agent_verification_method_matches_core_id(
    agent_id: &str,
    verification_method: &str,
) -> bool {
    let Ok(agent_id) = DidCoreId::new(agent_id.to_owned()) else {
        return false;
    };
    let Ok(verification_method) = DidUrl::new(verification_method.to_owned()) else {
        return false;
    };
    let Some((controller, _)) = verification_method.as_str().rsplit_once('#') else {
        return false;
    };
    let Ok(controller) = Did::new(controller.to_owned()) else {
        return false;
    };
    project_did_to_core_id(&controller).is_ok_and(|projected| projected == agent_id)
}

/// Return only a recovery selected by a service-supplied registered reason.
#[must_use]
pub fn agent_scope_recovery(reason: &str) -> Option<&'static str> {
    use arkret_schema::agent_runtime_scope::AgentRuntimeScopeLayer;
    use arkret_wire::error_codes::ReasonCode;

    let layer = match ReasonCode::from_wire(reason) {
        ReasonCode::AgentKeyScopeReauthorizationRequired => {
            AgentRuntimeScopeLayer::KeyAuthorization
        }
        ReasonCode::AgentSessionScopeRefreshRequired => AgentRuntimeScopeLayer::Session,
        _ => return None,
    };
    Some(arkret_schema::agent_runtime_scope_layer_descriptor(layer).recovery)
}

/// Build the interactive Agent candidate with encrypted presence.
pub fn default_agent_runtime_scope() -> Result<Vec<String>, String> {
    arkret_schema::agent_runtime_scope::complete_agent_runtime_scope([
        ServiceOperationId::SELF_DIRECT_CONVERSATION_READ_RESOLVE_V1,
        ServiceOperationId::SELF_ACCOUNT_STREAM_SUBSCRIBE_V1,
        ServiceOperationId::SELF_COMMITTED_EVENT_STREAM_SUBSCRIBE_V1,
        ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1,
        ServiceOperationId::SELF_COMMITTED_EVENT_RESOURCE_GET_V1,
        ServiceOperationId::SELF_SIGNER_KEYS_READ_RESOLVE_V1,
        ServiceOperationId::SELF_AGENT_RESOURCE_GET_V1,
        ServiceOperationId::SELF_EVENTS_COMMAND_SUBMIT_V1,
        ServiceOperationId::SELF_KEYS_BACKUP_READ_LIST_V1,
        ServiceOperationId::SELF_KEYS_BACKUP_RESOURCE_REPLACE_V1,
        ServiceOperationId::SELF_MLS_CONTENT_RECOVERY_RESOURCE_GET_V1,
        ServiceOperationId::SELF_BLOB_RESOURCE_GET_V1,
        ServiceOperationId::SELF_KEYS_KEYPACKAGES_COMMAND_UPLOAD_V1,
        ServiceOperationId::SELF_KEYS_KEYPACKAGES_COMMAND_REVOKE_V1,
        ServiceOperationId::SELF_KEYS_KEYPACKAGES_COMMAND_CONSUME_V1,
        ServiceOperationId::SELF_KEYS_KEYPACKAGE_CLAIM_READ_RESOLVE_V1,
        ServiceOperationId::SELF_KEYS_KEYPACKAGE_DISPOSAL_READ_RESOLVE_V1,
        ServiceOperationId::SELF_MLS_GROUP_STATE_MATERIAL_READ_RESOLVE_V1,
        ServiceOperationId::SELF_MLS_ROSTER_AUTHORITY_READ_RESOLVE_V1,
        ServiceOperationId::SELF_REALM_STATE_SNAPSHOT_HEAD_READ_RESOLVE_V1,
        ServiceOperationId::SELF_DEVICE_MESSAGES_READ_LIST_V1,
        ServiceOperationId::SELF_DEVICE_MESSAGES_COMMAND_ACK_V1,
        ServiceOperationId::SELF_SIGNAL_COMMAND_SEND_V1,
        "ak.event.read",
        "ak.object.read",
        "ak.message.create",
        // Inkson's Reply as agent preset pairs posting and reacting. Both
        // must be requested before the runtime can sign that exact proposal.
        arkret_wire::CapabilityActionId::REACTION_ADD,
    ])
    .map_err(|error| error.to_string())
}

/// Validate a supplied scope without rewriting or completing its tokens.
pub fn validate_agent_runtime_scope(actions: &[String]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for action in actions {
        if action.trim() != action
            || (arkret_schema::capability_action(action).is_none()
                && ServiceOperationId::from_wire(action).is_none())
        {
            return Err(format!("Unknown canonical Arkret scope action: {action}"));
        }
        if !seen.insert(action) {
            return Err(format!("Duplicate Arkret scope action: {action}"));
        }
    }
    // This checks the supplied candidate's completeness, not authority. The
    // Station independently verifies immutable birth identity and the exact
    // accepted key ceiling. A new controller-signed key selects its own scope.
    if let Some(deficiency) =
        arkret_schema::agent_runtime_scope::assess_agent_runtime_provision_scope(actions)
            .map_err(|error| error.to_string())?
    {
        return Err(format!(
            "Arkret runtime capability is incomplete; missing operations: {}. Review an explicit controller-signed key authorization on the same Agent. Existing keys and sessions retain their exact scopes.",
            deficiency.missing_operations.join(", ")
        ));
    }
    Ok(())
}

/// Accept the authority's canonical narrowing of this local request.
///
/// Every granted action must have been requested, while the schema-owned
/// runtime floor must remain complete. Content capabilities can legitimately
/// be removed when no Realm capability/policy evidence grants them.
#[must_use]
pub fn session_scope_matches_request(requested: &[String], granted: &[String]) -> bool {
    validate_agent_runtime_scope(requested).is_ok()
        && validate_agent_runtime_scope(granted).is_ok()
        && granted.iter().all(|action| requested.contains(action))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_scope_candidate_is_registered_complete_and_minimal() {
        let actions = default_agent_runtime_scope().expect("complete default scope");
        validate_agent_runtime_scope(&actions).expect("valid default scope");
        for required in [
            arkret_wire::CapabilityActionId::MESSAGE_CREATE,
            arkret_wire::CapabilityActionId::REACTION_ADD,
            ServiceOperationId::SELF_KEYS_KEYPACKAGE_DISPOSAL_READ_RESOLVE_V1,
        ] {
            assert!(actions.iter().any(|action| action == required));
        }
        assert!(
            actions
                .iter()
                .any(|action| action == ServiceOperationId::SELF_ACCOUNT_STREAM_SUBSCRIBE_V1)
        );
        assert!(
            actions
                .iter()
                .any(|action| { action == ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1 })
        );
        assert!(
            actions
                .iter()
                .any(|action| action == ServiceOperationId::SELF_SIGNAL_COMMAND_SEND_V1)
        );
        assert!(
            actions
                .iter()
                .any(|action| action == ServiceOperationId::SELF_COMMITTED_EVENT_RESOURCE_GET_V1)
        );
        assert!(
            ServiceOperationId::ALL
                .iter()
                .any(|operation| !actions.iter().any(|action| action == operation.as_str()))
        );
    }

    #[test]
    fn agent_verification_method_uses_a_complete_did_and_projects_to_the_core_id() {
        assert!(agent_verification_method_matches_core_id(
            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG",
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1",
        ));
        assert!(!agent_verification_method_matches_core_id(
            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG",
            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1",
        ));
        assert!(!agent_verification_method_matches_core_id(
            "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG",
            "did:web:other.example#runtime-1",
        ));
    }

    #[test]
    fn agent_scope_validation_never_upgrades_existing_commitments() {
        for invalid in [
            "ak.self.events.read.scan",
            "ak.self.events.query.scan",
            "ak.self.events.query.scan.v1",
            "ak.self.events.stream.subscribe.v1",
            "ak.self.events.read.frontier.v1",
            "ak.self.seals.read.frontier.v1",
            "ak.self.not_registered.v1",
        ] {
            let actions = vec![invalid.to_owned()];
            assert!(validate_agent_runtime_scope(&actions).is_err());
            assert_eq!(actions, [invalid]);
        }
        let mut incomplete = default_agent_runtime_scope().expect("complete default scope");
        incomplete.retain(|action| action != ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1);
        let original = incomplete.clone();
        let error = validate_agent_runtime_scope(&incomplete).expect_err("incomplete scope");
        assert!(error.contains(ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1));
        assert_eq!(incomplete, original);
    }

    #[test]
    fn agent_scope_recovery_keeps_service_reported_layers_distinct() {
        assert_eq!(
            agent_scope_recovery("agent_provision_scope_migration_required"),
            None
        );
        assert_eq!(
            agent_scope_recovery("agent_key_scope_reauthorization_required"),
            Some("controller_sign_new_explicit_key_authorization_same_agent")
        );
        assert_eq!(
            agent_scope_recovery("agent_session_scope_refresh_required"),
            Some("fresh_issue_within_current_key_ceiling_refresh_only_narrows_predecessor")
        );
        assert_eq!(agent_scope_recovery("unregistered_reason"), None);
    }

    #[test]
    fn agent_scope_session_accepts_authoritative_narrowing_but_rejects_overgrant_and_missing_floor()
    {
        let requested = default_agent_runtime_scope().expect("complete default scope");
        assert!(session_scope_matches_request(&requested, &requested));
        let mut extra = requested.clone();
        let unrequested = ServiceOperationId::ALL
            .iter()
            .find(|operation| !requested.iter().any(|action| action == operation.as_str()))
            .expect("default scope must leave unrelated operations unrequested");
        extra.push(unrequested.as_str().to_owned());
        let extra = arkret_schema::agent_runtime_scope::complete_agent_runtime_scope(extra)
            .expect("registered overgrant with a complete runtime floor");
        validate_agent_runtime_scope(&extra).expect("overgrant is structurally valid");
        assert!(!session_scope_matches_request(&requested, &extra));
        let mut reduced = requested.clone();
        reduced.retain(|action| action != ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1);
        assert!(!session_scope_matches_request(&requested, &reduced));
        let mut previous = requested.clone();
        previous.retain(|action| action != arkret_wire::CapabilityActionId::REACTION_ADD);
        assert!(session_scope_matches_request(&previous, &previous));
        assert!(!session_scope_matches_request(&previous, &requested));
        let mut content_narrowed = requested.clone();
        content_narrowed.retain(|action| action != "ak.message.create");
        assert!(session_scope_matches_request(&requested, &content_narrowed));
        let mut old = requested;
        old.push("ak.self.events.read.scan".to_owned());
        assert!(!session_scope_matches_request(&old, &old));
    }
}
