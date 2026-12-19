//! Arkret v1 channel adapter.
//!
//! Supports two modes:
//! * **agent** — Agent runtime configuration seeded from an Inkson bootstrap. Runtime keys use
//!   `agent_key_proof` to mint short-lived DPoP-bound `ak.session.grant` credentials for protected
//!   self endpoints.
//! * **applet** — register this node as an Arkret Applet Service with managed Bot Devices and
//!   Ed25519 event signing (see the [`applet`] and [`signer`] submodules).
//!
//! Principal provisioning is performed by Inkson/Arkret; this adapter consumes the resulting
//! bootstrap and runtime-key authorization. Agent MLS identities reuse that authorized
//! runtime key so KeyPackage claims bind to the same accepted `ak.agent.key.authorize` chain.
//!
//! Layered like the other channel modules:
//!
//! * [`config`] — typed wrapper for the saved `ChannelConfig` JSON, plus
//!   `load_arkret_channel_configs` + `resolve_arkret_outbound_account_for_config`.
//! * [`inbound_adapter`] — adapt Arkret SDK-decoded inbound Events into a savfox
//!   `ArkretInboundEvent` ready for the agent pipeline. Frame parsing itself lives in the Arkret
//!   SDK (`AccountSubscribeFrame::from_ndjson_line`).
//! * [`client`] — thin wrapper around [`arkret::http_client::Client`]. Agent mode must use a
//!   DPoP-bound client.
//! * [`outbound`] — build a `ak.message.create` Event from `(realm_id, strand_id, body, actor)`.
//!   When the account/applet has an `ed25519` `key_ref`, the event is signed via [`signer`].
//! * [`signer`] — load an Ed25519 signing key and attach detached-JWS proofs to outbound events.

mod account_store;
pub mod applet;
mod client;
mod config;
mod content_material;
pub use content_material::ArkretEventContent;
mod crypto_state;
mod endpoint_auth;
pub use endpoint_auth::{
    advance_runtime_owner_pins, reconfirm_offline_runtime, runtime_owner_pins,
};
mod grant;
mod inbound_adapter;
mod key_store;
mod mls_leaf_authority;
mod outbound;
mod session;
mod sidecar;
mod signer;

pub use account_store::{delete_account_store, device_messages_scope, open_account_store};
pub use applet::{
    AppletNamespaces, AppletNamespacesExt, ArkretAppletConfig, NamespacePattern,
    NamespacePatternExt, load_arkret_applet_configs, namespace_pattern_matches,
};
pub use crypto_state::UnableToDecryptReason;

pub(crate) const DIGEST_SUITE: arkret::canonical::DigestSuite =
    arkret::canonical::DigestSuite::Sha256;
pub use arkret_signatures::endpoint_auth::candidate::EndpointAgentCandidate;
pub use client::{
    ArkretAccountFrameStream, ArkretAgentSessionProvider, ArkretHttpClient, ArkretMlsClaimEvidence,
    ArkretNativeAgentCredentials, ArkretNativeCredentialSource, agent_session_exchange_reason,
    agent_session_reason_is_irreversibly_terminal, build_mls_key_packages_claim_request,
};
pub use config::{
    ArkretAccountConfig, ArkretAccountMode, ArkretChannelConfig, VerifiedArkretRuntimeScope,
    build_arkret_recoverable_runtime_key_claim, build_arkret_runtime_key_claim,
    default_agent_runtime_scope, delete_verified_runtime_scope, derive_arkret_device_id,
    duplicate_requested_scope_actions, load_arkret_channel_configs, load_verified_runtime_scope,
    missing_required_scope_actions, missing_required_service_operations,
    resolve_arkret_outbound_account_for_binding, resolve_arkret_outbound_account_for_config,
    save_verified_runtime_scope, sign_arkret_runtime_candidate, unknown_requested_scope_actions,
};
pub use crypto_state::{
    ArkretBootstrapRecord, ArkretContentEncryptionFloor, ArkretCryptoStateFile,
    ArkretCryptoStorageFailure, ArkretDecryptDetailedOutcome, ArkretDecryptOutcome,
    ArkretEncryptOutcome, ArkretKeyBackupState, ArkretMlsIdentityStateRecord,
    ArkretMlsRosterMaterial, ArkretMlsWelcomeConsumeBinding, ArkretRealmCryptoPolicy,
    FileArkretCryptoStore, account_scope_id, applet_scope_id,
    extract_encrypted_metadata_payload_from_message_content,
    extract_encrypted_payload_from_message_content, message_content_has_encrypted_carrier,
    mls_key_package_record_from_claim,
};
pub use grant::{ArkretGrant, load_and_verify_grant};
pub use inbound_adapter::{
    ArkretInboundEvent, ArkretInboundEventOutcome, ArkretInboundParseResult,
    ArkretInboundSkipReason, ArkretInboundSkippedEvent, account_allows_event_read,
    classify_message_event, extract_message_event, parse_delta_frame_for_account,
    parse_event_values_for_account, should_dispatch_event, structured_mention_account_ids,
};
pub use mls_leaf_authority::{VerifiedMlsLeafAuthority, verified_welcome_leaf_authority};
pub use outbound::{
    MessageCreateRequest, build_message_create_event, finalize_outbound_event, sign_outbound_event,
    sign_outbound_event_with_key,
};
pub use session::ArkretSession;
pub use sidecar::{
    SidecarExchangeAdmission, SidecarExchangeContext, SidecarExchangeStore, SidecarReplyRoute,
    SidecarRequestGate, SidecarTerminalAdmission, build_user_facing_response_metadata,
    encode_sidecar_reply_target, gate_inbound_exchange_control, gate_inbound_request_binding,
    sidecar_binding_from_metadata_plaintext, split_sidecar_reply_target,
};
pub use signer::{
    ArkretKeyRef, delete_ed25519_key_ref_from_keyring, ed25519_runtime_public_key,
    ed25519_runtime_public_key_digest, generate_ed25519_key_ref_in_keyring,
    get_or_generate_ed25519_key_ref_in_keyring, load_ed25519_seed_hex, load_ed25519_signer,
    runtime_verifying_key_bytes, verify_keypackages_consume_request,
};

#[cfg(test)]
mod crypto_fixture;

/// Restrict native conformance discovery to the exact test Station and port.
#[cfg(feature = "arkret-conformance")]
pub fn conformance_station_port(base: &url::Url) -> Option<u16> {
    let selected = url::Url::parse(&std::env::var("COTEST_SAVFOX_STATION_URL").ok()?).ok()?;
    let ca = std::env::var_os("SSL_CERT_FILE")?;
    if base != &selected
        || selected.scheme() != "https"
        || selected.host_str() != Some("127.0.0.1")
        || ca.is_empty()
    {
        return None;
    }
    selected.port()
}
