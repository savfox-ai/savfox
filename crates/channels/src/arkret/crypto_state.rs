//! Local Arkret crypto state for Savfox channel adapters.
//!
//! The SDK owns protocol records and `ArkretMlsGroup`. This module gives
//! Savfox a file-backed wrapper
//! so account-mode and applet-mode can persist decryption failures, MLS group
//! snapshots, recovery plans and realm encryption policy under `SAVFOX_HOME`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Context;
use arkret::mls::{ArkretMlsGroup, ArkretMlsIdentity, ArkretMlsSigner};
use arkret::{
    AccountId, ActorId, CommittedEventRef, ContentBlock, CurrentState, DeviceId, DidCoreId,
    DirectConversationBoundPayload, EncryptedPayload, EncryptedPayloadScheme,
    EventContentPreEncryptionHeader, EventContentRoutingContext, EventId, MessageMetadata,
    MlsCommitPayload, MlsEncryptedPayload, MlsEndpointIdentity, MlsKeyPackageRecord,
    MlsKeyPackageState, MlsPayloadType, MlsWelcomeDelivery, PresencePlaintext, PresenceState,
    RealmId, ScopeRef, SignalSequenceDomain, SignalSequenceEndpoint, seal_signal_plaintext,
};
use arkret_canonical::Timestamp;
use arkret_models_crypto::MlsGroupStateRecord as CurrentMlsGroupStateRecord;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use parking_lot::ReentrantMutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::signer::{ArkretKeyRef, load_ed25519_signing_key};

mod creator_bootstrap;
mod history;
mod sidecar_root;
use history::HistorySecret;

/// A local encrypted-state read or write failed.
/// The original cause is retained in the anyhow error chain.
#[derive(Debug)]
pub struct ArkretCryptoStorageFailure;

impl std::fmt::Display for ArkretCryptoStorageFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Arkret encrypted state storage failed")
    }
}

impl std::error::Error for ArkretCryptoStorageFailure {}

const STATE_VERSION: &str = "savfox.arkret.crypto_state.v1";
const WRAPPED_STATE_VERSION: &str = "savfox.arkret.crypto_state.wrapped.v1";
const RECOVERY_KEY_SERVICE: &str = "savfox-arkret-recovery-recipient";
#[cfg(not(test))]
const WRAPPING_KEY_SERVICE: &str = "savfox-arkret-crypto-state";

/// Classification retained by Savfox for encrypted Events that cannot yet be
/// opened. Arkret no longer owns this client-local rendering queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnableToDecryptReason {
    NoSession,
    UnknownSender,
    UnknownDevice,
    MissingMessageKey,
    BadCiphertext,
    Withheld,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnableToDecryptRecord {
    pub event_id: EventId,
    pub realm_id: RealmId,
    pub sender: DidCoreId,
    pub reason: UnableToDecryptReason,
    pub encrypted_content: super::ArkretEventContent,
    pub first_seen_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MlsRecoveryAction {
    UseLocalState,
    ConsumeWelcome,
    RequestEpochRecovery { missing_from_epoch: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArkretContentEncryptionFloor {
    AllowPlaintext,
    E2eeRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArkretRealmCryptoPolicy {
    pub realm_id: String,
    pub content_encryption_floor: ArkretContentEncryptionFloor,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encryption_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mls_group_id: Option<String>,
    pub source: String,
    pub updated_at: Timestamp,
}

impl ArkretRealmCryptoPolicy {
    #[must_use]
    pub fn requires_e2ee(&self) -> bool {
        self.content_encryption_floor == ArkretContentEncryptionFloor::E2eeRequired
    }

    pub fn group_id_for_realm(&self) -> anyhow::Result<String> {
        let scope = ScopeRef::Realm {
            realm_id: RealmId::new(self.realm_id.clone())?,
        };
        let canonical = scope.canonical_mls_group_id()?.to_string();
        anyhow::ensure!(
            self.mls_group_id
                .as_deref()
                .is_none_or(|declared| declared == canonical.as_str()),
            "Realm policy MLS group id differs from its canonical security scope"
        );
        Ok(canonical)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArkretBootstrapRecord {
    pub group_id: String,
    pub required_epoch: u64,
    pub local_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_state_ref: Option<String>,
    pub action: MlsRecoveryAction,
    pub updated_at: Timestamp,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArkretKeyBackupState {
    pub restore_needed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_needed_for_group_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_needed_at: Option<Timestamp>,
    #[serde(default)]
    pub restored_secret_count: usize,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArkretMlsIdentityStateRecord {
    pub actor_id: ActorId,
    pub endpoint: MlsEndpointIdentity,
    pub private_state: zeroize::Zeroizing<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keypackage_id: Option<String>,
    pub updated_at: Timestamp,
}

impl std::fmt::Debug for ArkretMlsIdentityStateRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArkretMlsIdentityStateRecord")
            .field("actor_id", &self.actor_id)
            .field("endpoint", &self.endpoint)
            .field(
                "private_state",
                &format_args!("<redacted {} bytes>", self.private_state.len()),
            )
            .field("keypackage_id", &self.keypackage_id)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArkretMlsWelcomeConsumeBinding {
    pub keypackage_ref: String,
    pub claim_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub welcome_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realm_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strand_id: Option<String>,
    pub mls_group_id: String,
    pub epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_state_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_durable_receipt: Option<arkret::RecipientMlsDurableReceipt>,
    /// Complete member attribution for the epoch this Welcome joins, as
    /// derived once by the single verified admission path.
    ///
    /// The SDK refuses to export a group state record until every occupied
    /// leaf is bound ("MLS member attribution is unavailable until accepted
    /// transition bindings are installed"), and a staged Welcome replayed
    /// later (by the Commit recovery path or by the first inbound ciphertext)
    /// has no other way to recover that authority. Re-installing these
    /// re-validates each entry against the actual RFC 9420 leaf, so the
    /// record is a cache of an authority decision, never a substitute for one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_leaf_bindings: Vec<arkret::mls::MlsVerifiedLeafBinding>,
}

/// Protected continuation of a previously verified continuous prefix. It is
/// pinned to the actual installed base and one unacknowledged target delivery.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArkretMlsReplayContinuation {
    pub installed_base_ref: EventId,
    pub installed_epoch: u64,
    pub target_ref: EventId,
    pub target_digest: arkret::Hash,
    pub target_commit_ref: arkret::StreamCommitId,
    pub target_position: u64,
    pub head: arkret::StreamCommit,
}

/// Historical roster material fetched through the authenticated own Station.
#[derive(Debug, Clone)]
pub struct ArkretMlsRosterMaterial {
    pub sidecar_origin: Option<arkret::Event>,
    pub request: arkret::MlsMemberRosterAuthorityReadRequestBody,
    pub pages: Vec<arkret::MlsSelfRosterAuthorityReadResponseBody>,
    pub genesis_material: arkret::MlsGroupStateMaterialResponseBody,
    pub recovery_material:
        std::collections::BTreeMap<arkret::EventId, arkret::MlsGroupStateMaterialResponseBody>,
}

impl PartialEq for ArkretMlsWelcomeConsumeBinding {
    fn eq(&self, other: &Self) -> bool {
        self.keypackage_ref == other.keypackage_ref
            && self.claim_id == other.claim_id
            && self.welcome_ref == other.welcome_ref
            && self.realm_id == other.realm_id
            && self.strand_id == other.strand_id
            && self.mls_group_id == other.mls_group_id
            && self.epoch == other.epoch
            && self.group_state_ref == other.group_state_ref
    }
}

impl ArkretMlsWelcomeConsumeBinding {
    #[must_use]
    pub fn cache_key(&self) -> String {
        format!(
            "{}#{}#{}#{}",
            self.mls_group_id, self.epoch, self.keypackage_ref, self.claim_id
        )
    }
}

/// Coordinates endorsed by an accepted `ak.direct_conversation.bound`.
///
/// The payload names no Welcome Event and no permanent MLS group — the binding
/// is written once for the pair and participant authority reads the *current*
/// active generation — so the Realm is what a pending Welcome consume is
/// matched on. A record written by an older build carries `welcome_ref` /
/// `mls_group_id`; those keys are simply dropped on read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArkretDirectConversationWelcomeBinding {
    pub realm_id: String,
    pub strand_id: String,
    /// Accepted `ak.direct_conversation.bound` Event that authorizes messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_event_ref: Option<String>,
    /// `generation 1` activation Event: the first exact-pair MLS generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_exact_pair_generation_ref: Option<String>,
}

/// A verified delivery's plaintext and authenticated material, saved atomically.
/// This host-local record never replaces Commit verification or action authority.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArkretAcceptedDecryptionRecord {
    pub accepted_ref: CommittedEventRef,
    pub content: Value,
    pub decrypted_epoch: u64,
    pub saved_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authenticated_material: Option<arkret_models_crypto::EventContentMaterial>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArkretCryptoStateFile {
    pub version: String,
    pub scope_id: String,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    history_secrets: BTreeMap<String, HistorySecret>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    roster_conflicts: BTreeMap<String, u64>,
    /// The native replacement's authenticated private census. It records discovery only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement_inventory: Option<arkret_models_crypto::ContentRecoveryInventory>,
    /// Exact runtime-signed submission retained across ambiguous delivery and restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement_ready_submission: Option<arkret::Event>,
    /// Authenticated raw records permit lossless quarantine of damaged units.
    #[serde(default)]
    pub creator_bootstrap_records: BTreeMap<String, Value>,
    #[serde(default)]
    pub creator_bootstrap_queue: BTreeMap<EventId, Vec<u8>>,
    #[serde(default)]
    pub creator_bootstrap_ready: BTreeMap<
        String,
        arkret_models_collaboration::mls_creator_bootstrap::MlsCreatorBootstrapReadyReceipt,
    >,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_station: Option<arkret::StationConnectionBinding>,
    pub unable_to_decrypt: BTreeMap<EventId, UnableToDecryptRecord>,
    /// Exact accepted Commit plus full encrypted payload keys; wrapped at rest.
    #[serde(default)]
    pub accepted_decryptions: BTreeMap<String, ArkretAcceptedDecryptionRecord>,
    /// Provider-opaque group snapshots installed from accepted Commit or
    /// recipient Welcome delivery. Keys are canonical MLS group ids.
    #[serde(default)]
    pub mls_group_states: BTreeMap<String, CurrentMlsGroupStateRecord>,
    /// Account Station current results retained at their exact MLS epochs.
    #[serde(default)]
    pub mls_station_currents: BTreeMap<String, BTreeMap<u64, arkret::MlsGroupValue>>,
    /// Immutable root strategy from the verified Realm Genesis original.
    #[serde(default)]
    realm_content_strategies: BTreeMap<RealmId, arkret_wire::EncryptionBackupStrategy>,
    #[serde(default)]
    sidecar_content_strategies: BTreeMap<
        arkret::RealmId,
        (
            arkret::AccountId,
            arkret_wire::EncryptionBackupStrategy,
            EventId,
        ),
    >,
    /// Latest owner coverage confirmed by the Station for this exact private root.
    #[serde(default)]
    sidecar_root_backups: BTreeMap<arkret::Hash, arkret::BackupId>,
    /// Candidate accepted base bytes, atomically saved with the actual MLS
    /// checkpoint. Re-admitted through the current bound own-Station session before replay.
    #[serde(default)]
    pub mls_accepted_bases: BTreeMap<String, arkret::CommittedEventFullView>,
    #[serde(default)]
    pub mls_replay_continuations: BTreeMap<String, ArkretMlsReplayContinuation>,
    #[serde(default)]
    pub mls_identities: BTreeMap<String, ArkretMlsIdentityStateRecord>,
    #[serde(default)]
    pub mls_key_packages: BTreeMap<String, MlsKeyPackageRecord>,
    /// Generated private state whose exact public package still needs upload.
    #[serde(default)]
    pub pending_key_package_uploads: BTreeSet<String>,
    #[serde(default)]
    pub mls_welcome_consume_bindings: BTreeMap<String, ArkretMlsWelcomeConsumeBinding>,
    #[serde(default)]
    pub direct_conversation_welcome_bindings:
        BTreeMap<String, ArkretDirectConversationWelcomeBinding>,
    #[serde(default)]
    pub realm_policies: BTreeMap<String, ArkretRealmCryptoPolicy>,
    /// Last authority decision set observed on an accepted Event for each
    /// Realm. This lets ordinary authoring proceed from verified local state.
    #[serde(default)]
    pub realm_authority_refs: BTreeMap<String, Vec<EventId>>,
    #[serde(default)]
    pub bootstrap: BTreeMap<String, ArkretBootstrapRecord>,
    /// Next verified sender-endpoint sequence per Signal scope. The value is
    /// advanced and persisted before each submit so a failed HTTP request can
    /// skip but never reuse a sequence or the MLS Signal nonce consumed with it.
    #[serde(default)]
    pub signal_sequences: BTreeMap<String, u64>,
    #[serde(default)]
    pub key_backup: ArkretKeyBackupState,
    #[serde(default)]
    pub content_backup_manifests: BTreeMap<arkret::BackupId, arkret_models_crypto::KeyBackup>,
    #[serde(default)]
    pub pending_sidecar_roots: BTreeMap<String, arkret_models_crypto::KeyBackup>,
    #[serde(default)]
    pub content_salt_intents: BTreeMap<String, (arkret::Hash, String)>,
}

impl ArkretCryptoStateFile {
    pub fn has_shared_realm_strategy(&self, realm: &RealmId) -> bool {
        self.realm_content_strategies.contains_key(realm)
            && !self.sidecar_content_strategies.contains_key(realm)
    }

    fn new(scope_id: String) -> anyhow::Result<Self> {
        Ok(Self {
            version: STATE_VERSION.to_owned(),
            scope_id,
            generation: 0,
            history_secrets: BTreeMap::new(),
            roster_conflicts: BTreeMap::new(),
            replacement_inventory: None,
            replacement_ready_submission: None,
            creator_bootstrap_records: BTreeMap::new(),
            creator_bootstrap_queue: BTreeMap::new(),
            creator_bootstrap_ready: BTreeMap::new(),
            accepted_station: None,
            unable_to_decrypt: BTreeMap::new(),
            accepted_decryptions: BTreeMap::new(),
            mls_group_states: BTreeMap::new(),
            mls_station_currents: BTreeMap::new(),
            realm_content_strategies: BTreeMap::new(),
            sidecar_content_strategies: BTreeMap::new(),
            sidecar_root_backups: BTreeMap::new(),
            mls_accepted_bases: BTreeMap::new(),
            mls_replay_continuations: BTreeMap::new(),
            mls_identities: BTreeMap::new(),
            mls_key_packages: BTreeMap::new(),
            pending_key_package_uploads: BTreeSet::new(),
            mls_welcome_consume_bindings: BTreeMap::new(),
            direct_conversation_welcome_bindings: BTreeMap::new(),
            realm_policies: BTreeMap::new(),
            realm_authority_refs: BTreeMap::new(),
            bootstrap: BTreeMap::new(),
            signal_sequences: BTreeMap::new(),
            key_backup: ArkretKeyBackupState::default(),
            content_backup_manifests: BTreeMap::new(),
            pending_sidecar_roots: BTreeMap::new(),
            content_salt_intents: BTreeMap::new(),
        })
    }
}

impl arkret::MlsGroupStateSink for ArkretCryptoStateFile {
    fn put_mls_group_state(
        &mut self,
        record: CurrentMlsGroupStateRecord,
    ) -> Result<(), arkret::WireError> {
        let key = record.group_id.as_str().to_owned();
        if let Some(previous) = self.mls_group_states.get(&key)
            && (record.epoch < previous.epoch
                || record.actor_id != previous.actor_id
                || record.endpoint != previous.endpoint)
        {
            return Err(arkret::WireError::Protocol(
                "MLS group snapshot rolls back or changes its local endpoint".to_owned(),
            ));
        }
        self.mls_group_states.insert(key, record);
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct FileArkretCryptoStore {
    home: PathBuf,
    runtime_endpoint: Option<arkret_wire::EndpointAuthBundleEntry>,
    path: PathBuf,
    scope_id: String,
    mutation_lock: Arc<ReentrantMutex<()>>,
    credential_store: Arc<dyn savfox_keyring_store::KeyringStore>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WrappedCryptoStateFile {
    version: String,
    nonce: String,
    ciphertext: String,
}

fn crypto_scope_lock(scope_id: &str) -> Arc<ReentrantMutex<()>> {
    static LOCKS: OnceLock<Mutex<BTreeMap<String, Arc<ReentrantMutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut locks = locks.lock().expect("Arkret crypto scope lock registry");
    locks
        .entry(scope_id.to_owned())
        .or_insert_with(|| Arc::new(ReentrantMutex::new(())))
        .clone()
}

// Stable separate inode: encrypted state is atomically renamed. Both the UI
// sender and native listener take this outer guard across the WHOLE RMW.
// Nested original load/save calls reuse the same thread's OS lock while the
// existing ReentrantMutex excludes other threads in this process.
thread_local! {
    static CRYPTO_OS_LOCKS: std::cell::RefCell<BTreeMap<PathBuf, (std::fs::File, usize)>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}
struct CryptoMutationGuard<'a> {
    _process: parking_lot::ReentrantMutexGuard<'a, ()>,
    path: PathBuf,
}
impl Drop for CryptoMutationGuard<'_> {
    fn drop(&mut self) {
        CRYPTO_OS_LOCKS.with(|locks| {
            let mut locks = locks.borrow_mut();
            let entry = locks
                .get_mut(&self.path)
                .expect("crypto lock guard ownership");
            entry.1 -= 1;
            if entry.1 == 0 {
                locks.remove(&self.path);
            }
        });
        // File close releases OS lock before the outer process guard drops.
    }
}

impl FileArkretCryptoStore {
    // Separate lifecycle inode: holding this lease never holds the MLS RMW
    // lock. It records no protocol state and is released by process/task Drop.
    fn native_owner_file(&self) -> anyhow::Result<std::fs::File> {
        let parent = self.path.parent().context("crypto state parent missing")?;
        std::fs::create_dir_all(parent)?;
        let path = parent.canonicalize()?.join(
            self.path
                .with_extension("native-owner.lock")
                .file_name()
                .context("native owner lock name missing")?,
        );
        if let Ok(metadata) = std::fs::symlink_metadata(&path) {
            anyhow::ensure!(
                metadata.is_file() && !metadata.file_type().is_symlink(),
                "native owner lock is not a regular file"
            );
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        Ok(options.open(path)?)
    }

    /// One account inbox/MLS listener owns this lease for its entire task.
    /// A competing owner fails closed rather than blocking an async worker.
    pub fn try_acquire_native_owner(&self) -> anyhow::Result<std::fs::File> {
        let file = self.native_owner_file()?;
        file.try_lock()
            .map_err(|_| anyhow::anyhow!("native account owner is active or unavailable"))?;
        Ok(file)
    }

    /// After a durable disabled config, wait on a blocking worker until the
    /// previous account task has dropped. Keep this lease through original erase.
    pub fn acquire_native_owner_for_unbind(&self) -> anyhow::Result<std::fs::File> {
        let file = self.native_owner_file()?;
        file.lock()?;
        Ok(file)
    }
    fn acquire_mutation(&self) -> anyhow::Result<CryptoMutationGuard<'_>> {
        let process = self.mutation_lock.lock();
        let parent = self.path.parent().context("crypto state parent missing")?;
        std::fs::create_dir_all(parent)?;
        // Resolve the actual existing directory so relative/symlink aliases
        // cannot split the lock for the same state file.
        let path = parent.canonicalize()?.join(
            self.path
                .with_extension("lock")
                .file_name()
                .context("crypto lock name missing")?,
        );
        CRYPTO_OS_LOCKS.with(|locks| -> anyhow::Result<()> {
            let mut locks = locks.borrow_mut();
            if let Some((_, depth)) = locks.get_mut(&path) {
                *depth = depth.checked_add(1).context("crypto lock depth overflow")?;
                return Ok(());
            }
            if let Ok(metadata) = std::fs::symlink_metadata(&path) {
                anyhow::ensure!(
                    metadata.is_file() && !metadata.file_type().is_symlink(),
                    "crypto lock is not a regular file"
                );
            }
            let mut options = std::fs::OpenOptions::new();
            options.create(true).truncate(false).read(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let file = options.open(&path)?;
            file.lock()?;
            locks.insert(path.clone(), (file, 1));
            Ok(())
        })?;
        Ok(CryptoMutationGuard {
            _process: process,
            path,
        })
    }

    #[must_use]
    pub fn for_account(savfox_home: &Path, channel_id: &str, account_id: &str) -> Self {
        let scope_id = account_scope_id(channel_id, account_id);
        Self::new(savfox_home, scope_id)
    }

    #[must_use]
    pub fn new(savfox_home: &Path, scope_id: String) -> Self {
        let path = savfox_home
            .join("gateway")
            .join("arkret-crypto")
            .join(format!("{}.json", safe_file_stem(&scope_id)));
        let mutation_lock = crypto_scope_lock(&scope_id);
        Self {
            home: savfox_home.to_owned(),
            runtime_endpoint: None,
            path,
            scope_id,
            mutation_lock,
            credential_store: Arc::new(super::key_store::ArkretKeyringStore),
        }
    }

    /// Supply an explicit protected credential backend. The default remains
    /// the platform vault; integration fixtures can isolate their own secrets.
    #[must_use]
    pub fn with_keyring_store(
        mut self,
        store: Arc<dyn savfox_keyring_store::KeyringStore>,
    ) -> Self {
        self.credential_store = store;
        self
    }

    #[must_use]
    pub(super) fn private_exchange_store(&self) -> Option<super::sidecar::SidecarExchangeStore> {
        Some(super::sidecar::SidecarExchangeStore::for_scope(
            self.path.parent()?.parent()?,
            &self.scope_id,
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Persist the explicitly configured Station before any credential reuse.
    pub fn accept_station_binding(
        &self,
        candidate: &arkret::StationConnectionBinding,
    ) -> anyhow::Result<arkret::StationConnectionBinding> {
        let _guard = self.acquire_mutation()?;
        let mut state = self.load_unlocked()?;
        if let Some(accepted) = state.accepted_station {
            accepted.require_same(candidate)?;
            return Ok(accepted);
        }
        state.accepted_station = Some(candidate.clone());
        self.save(&mut state)?;
        Ok(candidate.clone())
    }

    pub fn accepted_station_binding(&self) -> anyhow::Result<arkret::StationConnectionBinding> {
        self.load()?
            .accepted_station
            .context("Agent Station connection has not been accepted")
    }

    pub fn load(&self) -> anyhow::Result<ArkretCryptoStateFile> {
        let _guard = self.acquire_mutation()?;
        self.load_unlocked()
            .map_err(|error| error.context(ArkretCryptoStorageFailure))
    }

    fn load_unlocked(&self) -> anyhow::Result<ArkretCryptoStateFile> {
        match std::fs::read(&self.path) {
            Ok(bytes) if bytes.is_empty() => {
                anyhow::bail!("refusing to replace an empty existing Arkret crypto state")
            }
            Ok(bytes) => {
                let wrapped: WrappedCryptoStateFile = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse {}", self.path.display()))?;
                let mut plaintext = self.decrypt_wrapped_state(&wrapped)?;
                let decoded = serde_json::from_slice(&plaintext)
                    .with_context(|| format!("decrypt {}", self.path.display()));
                use zeroize::Zeroize as _;
                plaintext.zeroize();
                let state: ArkretCryptoStateFile = decoded?;
                if state.version != STATE_VERSION {
                    anyhow::bail!(
                        "unsupported Arkret crypto state version '{}' in {}",
                        state.version,
                        self.path.display()
                    );
                }
                if state.scope_id != self.scope_id {
                    anyhow::bail!(
                        "Arkret crypto state scope mismatch: expected '{}', got '{}'",
                        self.scope_id,
                        state.scope_id
                    );
                }
                Ok(state)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                ArkretCryptoStateFile::new(self.scope_id.clone())
            }
            Err(err) => Err(err).with_context(|| format!("read {}", self.path.display())),
        }
    }

    /// Keep the first failed authenticated target across restarts and manifest changes.
    pub fn record_roster_conflict(
        &self,
        request: &arkret::MlsMemberRosterAuthorityReadRequestBody,
    ) -> anyhow::Result<()> {
        let key = request
            .effective_scope
            .canonical_mls_group_id()?
            .to_string();
        let mut state = self.load()?;
        state
            .roster_conflicts
            .entry(key)
            .and_modify(|epoch| *epoch = (*epoch).min(request.target_epoch))
            .or_insert(request.target_epoch);
        self.save(&mut state)
    }

    pub fn require_roster_available(
        &self,
        request: &arkret::MlsMemberRosterAuthorityReadRequestBody,
    ) -> anyhow::Result<()> {
        let key = request
            .effective_scope
            .canonical_mls_group_id()?
            .to_string();
        anyhow::ensure!(
            self.load()?
                .roster_conflicts
                .get(&key)
                .is_none_or(|epoch| request.target_epoch < *epoch),
            "MLS roster requires independent repair before full verification"
        );
        Ok(())
    }

    pub fn save(&self, state: &mut ArkretCryptoStateFile) -> anyhow::Result<()> {
        self.save_state(state)
            .map_err(|error| error.context(ArkretCryptoStorageFailure))
    }

    fn save_state(&self, state: &mut ArkretCryptoStateFile) -> anyhow::Result<()> {
        let _guard = self.acquire_mutation()?;
        if state.scope_id != self.scope_id {
            anyhow::bail!(
                "refusing to save Arkret crypto state for scope '{}' into '{}'",
                state.scope_id,
                self.scope_id
            );
        }
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        let current_generation = self.load_unlocked()?.generation;
        anyhow::ensure!(
            current_generation == state.generation,
            "Arkret crypto state generation conflict for scope '{}': disk={}, caller={}",
            self.scope_id,
            current_generation,
            state.generation
        );
        let next_generation = state.generation.saturating_add(1);
        let mut next_state = state.clone();
        next_state.generation = next_generation;
        let mut plaintext = serde_json::to_vec(&next_state)?;
        let wrapped = self.encrypt_wrapped_state(&plaintext)?;
        use zeroize::Zeroize as _;
        plaintext.zeroize();
        let bytes = serde_json::to_vec_pretty(&wrapped)?;
        savfox_utils::fs::write_atomically(&self.path, &bytes, Some(0o600))
            .with_context(|| format!("persist {}", self.path.display()))?;
        #[cfg(unix)]
        if let Some(parent) = self.path.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
        state.generation = next_generation;
        Ok(())
    }

    #[cfg(not(test))]
    fn wrapping_key_account(&self) -> String {
        use sha2::Digest as _;
        format!(
            "scope-{}",
            hex::encode(sha2::Sha256::digest(self.scope_id.as_bytes()))
        )
    }

    pub fn recovery_key_store(home: &Path, key_ref: &super::ArkretKeyRef) -> anyhow::Result<Self> {
        Ok(Self::new(home, Self::recovery_credential_scope(key_ref)?))
    }

    fn recovery_credential_scope(key_ref: &super::ArkretKeyRef) -> anyhow::Result<String> {
        use sha2::Digest as _;
        let super::ArkretKeyRef::Keyring { service, account } = key_ref else {
            anyhow::bail!("Agent recovery requires the managed runtime key reference");
        };
        let name = serde_json::to_vec(&(service, account))?;
        Ok(format!(
            "agent-recovery-{}",
            hex::encode(sha2::Sha256::digest(name))
        ))
    }

    /// The credential belongs to the same local slot as the signing key. It
    /// holds that public key followed by the independent X25519 private key.
    pub(super) fn recovery_recipient(&self, signing_public: &[u8; 32]) -> anyhow::Result<String> {
        use zeroize::Zeroizing;

        let _guard = self.acquire_mutation()?;
        if let Some(encoded) = self
            .credential_store
            .load(RECOVERY_KEY_SERVICE, &self.scope_id)?
        {
            let encoded = Zeroizing::new(encoded);
            let keys = Zeroizing::new(URL_SAFE_NO_PAD.decode(encoded.as_bytes())?);
            anyhow::ensure!(keys.len() == 64, "invalid local Agent recovery credential");
            if &keys[..32] == signing_public {
                let public = arkret_crypto::hpke::x25519_public_key(&keys[32..])?;
                return Ok(URL_SAFE_NO_PAD.encode(public));
            }
        }
        let recipient = arkret_crypto::hpke::generate_x25519_keypair()?;
        let mut keys = Zeroizing::new([0u8; 64]);
        keys[..32].copy_from_slice(signing_public);
        keys[32..].copy_from_slice(recipient.private_key());
        let encoded = Zeroizing::new(URL_SAFE_NO_PAD.encode(keys.as_slice()));
        self.credential_store
            .save(RECOVERY_KEY_SERVICE, &self.scope_id, encoded.as_str())?;
        Ok(URL_SAFE_NO_PAD.encode(recipient.public_key()))
    }

    pub fn delete_recovery_recipient(&self) -> anyhow::Result<()> {
        let _guard = self.acquire_mutation()?;
        self.credential_store
            .delete(RECOVERY_KEY_SERVICE, &self.scope_id)?;
        Ok(())
    }

    fn wrapping_key(&self) -> anyhow::Result<[u8; 32]> {
        #[cfg(test)]
        {
            use sha2::Digest as _;
            let mut digest = sha2::Sha256::new();
            digest.update(b"savfox-arkret-unit-test-wrapping-key");
            digest.update(self.scope_id.as_bytes());
            Ok(digest.finalize().into())
        }
        #[cfg(not(test))]
        {
            let account = self.wrapping_key_account();
            let store = self.credential_store.as_ref();
            if let Some(encoded) = store
                .load(WRAPPING_KEY_SERVICE, &account)
                .context("load Arkret crypto-state wrapping key from platform credential vault")?
            {
                let decoded = URL_SAFE_NO_PAD
                    .decode(encoded)
                    .context("decode Arkret crypto-state wrapping key")?;
                return decoded.try_into().map_err(|value: Vec<u8>| {
                    anyhow::anyhow!(
                        "Arkret crypto-state wrapping key has invalid length {}",
                        value.len()
                    )
                });
            }
            let key = rand::random::<[u8; 32]>();
            store
                .save(WRAPPING_KEY_SERVICE, &account, &URL_SAFE_NO_PAD.encode(key))
                .context("save Arkret crypto-state wrapping key in platform credential vault")?;
            Ok(key)
        }
    }

    fn wrapping_aad(&self) -> Vec<u8> {
        format!("{WRAPPED_STATE_VERSION}\0{}", self.scope_id).into_bytes()
    }

    fn encrypt_wrapped_state(&self, plaintext: &[u8]) -> anyhow::Result<WrappedCryptoStateFile> {
        let mut key = self.wrapping_key()?;
        let nonce_bytes = rand::random::<[u8; 24]>();
        let nonce = XNonce::from(nonce_bytes);
        let cipher = XChaCha20Poly1305::new_from_slice(&key)
            .map_err(|_| anyhow::anyhow!("initialize Arkret crypto-state wrapper"))?;
        let ciphertext = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext,
                    aad: &self.wrapping_aad(),
                },
            )
            .map_err(|_| anyhow::anyhow!("wrap Arkret crypto state"))?;
        use zeroize::Zeroize as _;
        key.zeroize();
        Ok(WrappedCryptoStateFile {
            version: WRAPPED_STATE_VERSION.to_owned(),
            nonce: URL_SAFE_NO_PAD.encode(nonce_bytes),
            ciphertext: URL_SAFE_NO_PAD.encode(ciphertext),
        })
    }

    fn decrypt_wrapped_state(&self, wrapped: &WrappedCryptoStateFile) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(
            wrapped.version == WRAPPED_STATE_VERSION,
            "unsupported wrapped Arkret crypto state version '{}'",
            wrapped.version
        );
        let nonce = URL_SAFE_NO_PAD
            .decode(&wrapped.nonce)
            .context("decode Arkret crypto-state nonce")?;
        let nonce = XNonce::try_from(nonce.as_slice())
            .map_err(|_| anyhow::anyhow!("invalid Arkret crypto-state nonce"))?;
        let ciphertext = URL_SAFE_NO_PAD
            .decode(&wrapped.ciphertext)
            .context("decode Arkret crypto-state ciphertext")?;
        let mut key = self.wrapping_key()?;
        let cipher = XChaCha20Poly1305::new_from_slice(&key)
            .map_err(|_| anyhow::anyhow!("initialize Arkret crypto-state wrapper"))?;
        let plaintext = cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: &ciphertext,
                    aad: &self.wrapping_aad(),
                },
            )
            .map_err(|_| anyhow::anyhow!("unwrap Arkret crypto state"));
        use zeroize::Zeroize as _;
        key.zeroize();
        plaintext
    }

    pub fn ensure_created(&self) -> anyhow::Result<()> {
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        self.save(&mut state)
    }

    pub fn upsert_realm_policy(&self, policy: ArkretRealmCryptoPolicy) -> anyhow::Result<()> {
        policy.group_id_for_realm()?;
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        state.realm_policies.insert(policy.realm_id.clone(), policy);
        self.save(&mut state)
    }

    pub fn realm_requires_e2ee(&self, realm_id: &str) -> anyhow::Result<bool> {
        Ok(self
            .load()?
            .realm_policies
            .get(realm_id)
            .is_some_and(ArkretRealmCryptoPolicy::requires_e2ee))
    }

    pub fn realm_authority_refs(&self, realm_id: &str) -> anyhow::Result<Option<Vec<EventId>>> {
        Ok(self.load()?.realm_authority_refs.get(realm_id).cloned())
    }

    /// Realm ids for which the account has both an E2EE policy and mutable MLS
    /// state accepted at a known group-state reference. Only these scopes can
    /// safely advertise encrypted v1 presence.
    pub fn presence_ready_realm_ids(&self) -> anyhow::Result<Vec<String>> {
        let state = self.load()?;
        let mut realms = Vec::new();
        for policy in state
            .realm_policies
            .values()
            .filter(|policy| policy.requires_e2ee())
        {
            let group_id = policy.group_id_for_realm()?;
            let Some(record) = state.mls_group_states.get(&group_id) else {
                continue;
            };
            if group_state_ref_for_epoch(&state, &group_id, record.epoch).is_some() {
                realms.push(policy.realm_id.clone());
            }
        }
        realms.sort();
        realms.dedup();
        Ok(realms)
    }

    /// Encrypt and sign one Realm-scoped `ak.presence` Signal.
    ///
    /// The post-seal MLS state and strictly increasing payload sequence are
    /// persisted before the caller performs HTTP submit. This intentionally
    /// burns both values on an uncertain request and prevents replay/nonce
    /// reuse after a crash.
    #[allow(clippy::too_many_arguments)]
    pub fn seal_online_presence_signal(
        &self,
        realm_id: &str,
        actor_account_id: &arkret::AccountId,
        verification_method: &str,
        authorization_ref: &EventId,
        key_ref: &ArkretKeyRef,
        authority_head: &arkret::CommitStreamHead,
        sent_at: Timestamp,
    ) -> anyhow::Result<arkret_wire::SignalEnvelope> {
        let realm_id = RealmId::new(realm_id.to_owned())?;
        let scope_ref = ScopeRef::Realm {
            realm_id: realm_id.clone(),
        };
        anyhow::ensure!(
            authority_head.stream_ref
                == arkret::StreamRef::Realm {
                    realm_id: realm_id.clone()
                },
            "presence authority head belongs to another independent stream"
        );
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let policy = state
            .realm_policies
            .get(realm_id.as_str())
            .filter(|policy| policy.requires_e2ee())
            .cloned()
            .with_context(|| format!("Realm '{realm_id}' has no E2EE Signal policy"))?;
        let group_id = policy.group_id_for_realm()?;
        let record = state
            .mls_group_states
            .get(&group_id)
            .cloned()
            .with_context(|| format!("Realm '{realm_id}' has no accepted MLS group state"))?;
        let group_state_ref = group_state_ref_for_epoch(&state, &group_id, record.epoch)
            .with_context(|| {
                format!(
                    "Realm '{realm_id}' MLS epoch {} has no accepted group-state reference",
                    record.epoch
                )
            })?;
        // `ArkretMlsGroup` admits exactly the protocol ciphersuite exported by
        // the SDK. Use that negotiated wire id directly; a global registry
        // scan would become wrong as soon as a second suite is activated.
        let aead_profile = arkret::mls::ARKRET_MLS_CIPHERSUITE_CANONICAL_ID;
        actor_account_id.validate()?;
        let actor_id = ActorId::account(actor_account_id.clone());
        let mut group = ArkretMlsGroup::restore_from_state_record(&record)
            .map_err(|error| anyhow::anyhow!("restore Arkret MLS group: {error}"))?;
        let endpoint = group.local_content_endpoint()?;
        anyhow::ensure!(
            endpoint.actor_id == actor_id
                && &endpoint.authorization_event_ref == authorization_ref
                && matches!(&endpoint.endpoint,
                    arkret::EndpointId::AgentRuntime { verification_method: method }
                    if method.as_str() == verification_method),
            "presence runtime authority differs from the accepted Agent MLS endpoint"
        );
        let expires_at = sent_at + jiff::SignedDuration::from_secs(30);
        let signing_key = load_ed25519_signing_key(key_ref)?;
        let public_key_digest = arkret_signatures::PublicKeyMaterial::Ed25519Raw {
            bytes: signing_key.verifying_key().to_bytes().to_vec(),
        }
        .raw_ed25519_digest()?;
        let sequence_key = SignalSequenceDomain {
            sender_actor_id: actor_id.clone(),
            endpoint: SignalSequenceEndpoint::AgentKey { public_key_digest },
            scope_ref: scope_ref.clone(),
        }
        .canonical_key()?;
        let payload_sequence = match state.signal_sequences.get(&sequence_key).copied() {
            Some(sequence) => sequence,
            // Epoch rotation changes the encryption domain, not the business
            // sequence domain. Retain the saved prior-epoch allocation too.
            None if group.signal_nonce_counter() == 0 => 0,
            None => anyhow::bail!(
                "Agent Signal allocator continuity is missing; new-key replacement is required"
            ),
        };
        let plaintext = PresencePlaintext::new(
            payload_sequence,
            actor_id.clone(),
            PresenceState::Online,
            30_000,
        )?;
        let plaintext = seal_signal_plaintext(&plaintext)?;
        let signal_key_ref = arkret_wire::SignalKeyRef {
            group_state_ref: group_state_ref.clone(),
        };
        let binding = arkret_wire::SignalAeadBinding {
            scope_ref: &scope_ref,
            sender_actor_id: &actor_id,
            sender_device_id: None,
            authority_commit_id: &authority_head.commit_id,
            signal_class: arkret_wire::SignalClass::Session,
            sent_at,
            expires_at,
            scheme: arkret_wire::signal::SIGNAL_AEAD_SCHEME,
            key_ref: &signal_key_ref,
            purpose: arkret_wire::signal::SIGNAL_AEAD_PURPOSE,
            aead_profile,
            epoch: record.epoch,
        };
        let sealed = group
            .encrypt_signal_payload(&binding, &plaintext)
            .map_err(|error| anyhow::anyhow!("seal Arkret presence Signal: {error}"))?;

        group
            .persist_state(&mut state)
            .map_err(|error| anyhow::anyhow!("persist post-Signal MLS group: {error}"))?;
        let next_sequence = payload_sequence
            .checked_add(1)
            .context("Arkret presence payload sequence exhausted")?;
        state.signal_sequences.insert(sequence_key, next_sequence);
        state.bootstrap.insert(
            group.group_id().to_string(),
            ArkretBootstrapRecord {
                group_id: group.group_id().to_string(),
                required_epoch: group.epoch(),
                local_epoch: Some(group.epoch()),
                group_state_ref: Some(group_state_ref),
                action: MlsRecoveryAction::UseLocalState,
                updated_at: sent_at,
            },
        );
        self.save(&mut state)?;

        let verification_method = arkret::DidUrl::new(verification_method.to_owned())
            .map_err(|error| anyhow::anyhow!("invalid Arkret verification method: {error}"))?;
        let mut envelope = arkret_wire::SignalEnvelope {
            scope_ref,
            sender_actor_id: actor_id,
            sender_device_id: None,
            authority_commit_id: authority_head.commit_id.clone(),
            signal_class: arkret_wire::SignalClass::Session,
            sent_at,
            expires_at,
            encrypted_payload: sealed.encrypted_payload,
            proof: arkret_wire::SignalProof {
                verification_method,
                domain: None,
                audience: None,
                signature: None,
                jws: None,
            },
        };
        let proof_bytes = envelope.proof_binding_bytes()?;
        use ed25519_dalek::Signer as _;
        envelope.proof.signature = Some(arkret::base64url_encode(
            signing_key.sign(&proof_bytes).to_bytes(),
        ));
        envelope.validate_structural()?;
        Ok(envelope)
    }

    pub fn update_realm_policies_from_sync(&self, realms_value: &Value) -> anyhow::Result<usize> {
        let Some(realms) = realms_value.as_object() else {
            return Ok(0);
        };
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let mut updated = 0usize;
        for (realm_id, realm_value) in realms {
            if let Some(policy) = extract_realm_crypto_policy(realm_id, realm_value) {
                policy.group_id_for_realm()?;
                state.realm_policies.insert(policy.realm_id.clone(), policy);
                updated += 1;
            }
        }
        if updated > 0 {
            self.save(&mut state)?;
        }
        Ok(updated)
    }

    /// Author one ordinary (single-use) KeyPackage. The Arkret SDK no longer
    /// authors last-resort KeyPackages, so this endpoint has no variant for
    /// them; `MlsKeyPackageRecord::last_resort` still carries the wire flag of
    /// packages received from a peer.
    pub fn ensure_mls_key_package(
        &self,
        account_id: &AccountId,
        device_id: &str,
        signing_key: &ed25519_dalek::SigningKey,
    ) -> anyhow::Result<MlsKeyPackageRecord> {
        account_id.validate()?;
        self.runtime_endpoint()?;
        let endpoint = MlsEndpointIdentity::human_device(
            account_id.principal_id.clone(),
            DeviceId::new(device_id.to_owned())?,
        );
        self.ensure_mls_key_package_inner(
            ActorId::account(account_id.clone()),
            endpoint,
            Some(signing_key.to_bytes()),
        )
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn with_runtime_endpoint(&self, entry: arkret_wire::EndpointAuthBundleEntry) -> Self {
        let mut bound = self.clone();
        bound.runtime_endpoint = Some(entry);
        bound
    }

    pub fn runtime_endpoint(&self) -> anyhow::Result<&arkret_wire::EndpointAuthBundleEntry> {
        self.runtime_endpoint
            .as_ref()
            .context("Missing verified MLS endpoint authority")
    }

    pub fn ensure_agent_mls_key_package(
        &self,
        account_id: &AccountId,
        key_ref: &super::signer::ArkretKeyRef,
        verification_method: &str,
        authorized_event_ref: &str,
    ) -> anyhow::Result<MlsKeyPackageRecord> {
        account_id.validate()?;
        let signing_seed = super::signer::load_seed_array(key_ref)?;
        let endpoint = agent_mls_endpoint(
            account_id.principal_id.as_str(),
            verification_method,
            authorized_event_ref,
        )?;
        self.ensure_mls_key_package_inner(
            ActorId::account(account_id.clone()),
            endpoint,
            Some(signing_seed),
        )
    }

    /// Create fresh ordinary Agent KeyPackages without replacing any
    /// previously generated private init-key material.
    ///
    /// The caller supplies its client-private inventory deficit. Remote claims
    /// that this endpoint has not observed cannot justify speculative uploads.
    pub fn create_fresh_agent_mls_key_packages(
        &self,
        account_id: &AccountId,
        count: usize,
        key_ref: &super::signer::ArkretKeyRef,
        verification_method: &str,
        authorized_event_ref: &str,
    ) -> anyhow::Result<Vec<MlsKeyPackageRecord>> {
        use zeroize::Zeroize as _;

        if count == 0 {
            return Ok(Vec::new());
        }
        let mut signing_seed = super::signer::load_seed_array(key_ref)?;
        let expected_signature_key = ed25519_dalek::SigningKey::from_bytes(&signing_seed)
            .verifying_key()
            .to_bytes();
        signing_seed.zeroize();

        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        account_id.validate()?;
        let actor_id = ActorId::account(account_id.clone());
        let expected_endpoint = agent_mls_endpoint(
            account_id.principal_id.as_str(),
            verification_method,
            authorized_event_ref,
        )?;
        let identity_key = mls_identity_key(&actor_id, &expected_endpoint)?;
        let identity_record = state.mls_identities.get(&identity_key).ok_or_else(|| {
            anyhow::anyhow!("Agent MLS identity must be initialized before pool replenishment")
        })?;
        let identity = restore_mls_identity(identity_record)?;
        anyhow::ensure!(
            identity.endpoint_auth_bundle() == Some(self.runtime_endpoint()?),
            "MLS inventory requires a verified leaf replacement"
        );
        anyhow::ensure!(
            mls_identity_signature_public_key(&identity)? == expected_signature_key,
            "Agent MLS identity does not match the currently authorized runtime key"
        );
        anyhow::ensure!(
            identity.endpoint_identity() == expected_endpoint,
            "Agent MLS identity does not match the currently authorized runtime endpoint"
        );

        let mut records = Vec::with_capacity(count);
        for _ in 0..count {
            let record = identity
                .key_package_record()
                .map_err(|err| anyhow::anyhow!("create Agent MLS KeyPackage: {err}"))?;
            let cache_key = mls_fresh_key_package_cache_key(&identity_key, &record.keypackage_id);
            state
                .pending_key_package_uploads
                .insert(record.keypackage_ref.to_string());
            state.mls_key_packages.insert(cache_key, record.clone());
            records.push(record);
        }
        let private_state = identity
            .export_private_state()
            .map_err(|err| anyhow::anyhow!("export Arkret MLS identity state: {err}"))?;
        state.mls_identities.insert(
            identity_key,
            ArkretMlsIdentityStateRecord {
                actor_id,
                endpoint: expected_endpoint,
                private_state,
                keypackage_id: records.last().map(|record| record.keypackage_id.clone()),
                updated_at: arkret_canonical::Timestamp::now(),
            },
        );
        self.save(&mut state)?;
        Ok(records)
    }

    fn ensure_mls_key_package_inner(
        &self,
        actor_id: ActorId,
        endpoint: MlsEndpointIdentity,
        mut signing_seed: Option<[u8; 32]>,
    ) -> anyhow::Result<MlsKeyPackageRecord> {
        use zeroize::Zeroize as _;

        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        actor_id.validate()?;
        endpoint.validate()?;
        anyhow::ensure!(
            actor_id.signing_principal_id() == Some(endpoint.principal_id()),
            "MLS ActorId differs from its endpoint principal"
        );
        let identity_key = mls_identity_key(&actor_id, &endpoint)?;
        let cache_key = format!("{identity_key}#single_use");

        let expected_signature_key = signing_seed.as_ref().map(|seed| {
            ed25519_dalek::SigningKey::from_bytes(seed)
                .verifying_key()
                .to_bytes()
        });
        let restored = state
            .mls_identities
            .get(&identity_key)
            .map(restore_mls_identity)
            .transpose()?;
        if let Some(entry) = &self.runtime_endpoint
            && let Some(identity) = &restored
        {
            anyhow::ensure!(
                identity.endpoint_auth_bundle() == Some(entry),
                "MLS authority changed; replace the old leaf before republishing"
            );
        }
        let restored_matches_authorization = restored.as_ref().is_some_and(|identity| {
            identity.endpoint_identity() == endpoint
                && expected_signature_key.as_ref().is_none_or(|expected| {
                    mls_identity_signature_public_key(identity)
                        .is_ok_and(|actual| actual.as_slice() == expected.as_slice())
                })
        });

        if restored_matches_authorization
            && let Some(record) = state.mls_key_packages.get(&cache_key).cloned()
            && local_key_package_can_be_published(&record, arkret_canonical::Timestamp::now())
        {
            if let Some(seed) = signing_seed.as_mut() {
                seed.zeroize();
            }
            return Ok(record);
        }

        let identity = if let Some(identity) = restored.filter(|identity| {
            identity.endpoint_identity() == endpoint
                && expected_signature_key.as_ref().is_none_or(|expected| {
                    mls_identity_signature_public_key(identity)
                        .is_ok_and(|actual| actual.as_slice() == expected.as_slice())
                })
        }) {
            if let Some(seed) = signing_seed.as_mut() {
                seed.zeroize();
            }
            identity
        } else {
            new_mls_identity(actor_id.clone(), endpoint.clone(), signing_seed.take())
                .map_err(|err| anyhow::anyhow!("create Arkret MLS identity: {err}"))?
        };
        let identity = if let Some(entry) = self.runtime_endpoint.clone() {
            identity.with_endpoint_auth_bundle(entry)?
        } else {
            identity
        };
        let record = identity
            .key_package_record()
            .map_err(|err| anyhow::anyhow!("create Arkret MLS KeyPackage: {err}"))?;
        let private_state = identity
            .export_private_state()
            .map_err(|err| anyhow::anyhow!("export Arkret MLS identity state: {err}"))?;

        state
            .pending_key_package_uploads
            .insert(record.keypackage_ref.to_string());
        if let Some(previous) = state.mls_key_packages.remove(&cache_key) {
            state.mls_key_packages.insert(
                mls_fresh_key_package_cache_key(&identity_key, &previous.keypackage_id),
                previous,
            );
        }
        state.mls_key_packages.insert(cache_key, record.clone());
        state.mls_identities.insert(
            identity_key,
            ArkretMlsIdentityStateRecord {
                actor_id,
                endpoint,
                private_state,
                keypackage_id: Some(record.keypackage_id.clone()),
                updated_at: arkret_canonical::Timestamp::now(),
            },
        );
        self.save(&mut state)?;
        Ok(record)
    }

    /// Account for an allocation on the authenticated recipient queue before
    /// claim read/admission. An expired claim must not leave its private
    /// KeyPackage counted as available, and no receipt is inferred here.
    pub fn reserve_welcome_key_package(
        &self,
        delivery: &MlsWelcomeDelivery,
        accepted: &arkret::CommittedEventFullView,
        endpoint: &MlsEndpointIdentity,
    ) -> anyhow::Result<()> {
        delivery.validate_shape()?;
        accepted.validate_shape()?;
        anyhow::ensure!(
            delivery.commit_event_ref == accepted.event.event_id
                && accepted.commit.stream_ref == accepted.event.stream_ref()?
                && delivery.effective_scope == accepted.event.scope_ref,
            "Welcome allocation does not bind its accepted Commit"
        );
        let payload: MlsCommitPayload =
            serde_json::from_value(serde_json::to_value(&accepted.event.payload)?)?;
        let commit_bytes = arkret::base64url_decode(payload.commit_base64url())?;
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let mut changed = false;
        for record in state.mls_key_packages.values_mut() {
            if &record.endpoint != endpoint
                || record.actor_id != delivery.recipient_actor_id
                || record.state != MlsKeyPackageState::Published
                || record.last_resort
            {
                continue;
            }
            let bytes = arkret::base64url_decode(&record.keypackage)?;
            if !bytes.is_empty()
                && commit_bytes
                    .windows(bytes.len())
                    .any(|window| window == bytes.as_slice())
                && arkret::mls::welcome_addresses_key_package(delivery, record)?
            {
                record.state = MlsKeyPackageState::Claimed;
                record.claim_id = Some(delivery.keypackage_claim_ref.to_string());
                state
                    .pending_key_package_uploads
                    .remove(record.keypackage_ref.as_str());
                changed = true;
            }
        }
        if changed {
            self.save(&mut state)?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn mark_mls_key_package_claimed(
        &self,
        keypackage_ref_or_id: &str,
        claim_id: &str,
    ) -> anyhow::Result<Option<MlsKeyPackageRecord>> {
        if claim_id.trim().is_empty() {
            anyhow::bail!("Arkret MLS KeyPackage claim id must not be empty");
        }
        self.update_cached_mls_key_package(keypackage_ref_or_id, |record| {
            if matches!(
                record.state,
                MlsKeyPackageState::Consumed | MlsKeyPackageState::Revoked
            ) {
                anyhow::bail!(
                    "refusing to claim Arkret MLS KeyPackage '{}' in state {:?}",
                    record.keypackage_id,
                    record.state
                );
            }
            record.state = MlsKeyPackageState::Claimed;
            record.claim_id = Some(claim_id.to_owned());
            Ok(())
        })
    }

    /// Only the exact claimed package can be retired by a consume acknowledgement.
    /// A delayed response must not change another claim or restore a revoked leaf.
    pub fn mark_mls_key_package_consumed(
        &self,
        binding: &ArkretMlsWelcomeConsumeBinding,
    ) -> anyhow::Result<()> {
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let stored = state
            .mls_welcome_consume_bindings
            .get(&binding.cache_key())
            .context("missing durable Welcome binding for consume acknowledgement")?;
        let frozen = binding
            .recipient_durable_receipt
            .as_ref()
            .context("consume acknowledgement requires a signed Welcome receipt")?;
        anyhow::ensure!(
            stored.welcome_ref == binding.welcome_ref
                && stored.group_state_ref == binding.group_state_ref
                && stored.welcome_ref.as_deref() == Some(frozen.welcome_ref.as_str())
                && frozen.claim_id.as_str() == binding.claim_id
                && frozen.keypackage_ref.as_str() == binding.keypackage_ref
                && frozen.mls_epoch == binding.epoch
                && frozen.effective_scope.canonical_mls_group_id()?.as_str()
                    == binding.mls_group_id
                && arkret_canonical::canonical_json_bytes(&stored.recipient_durable_receipt)?
                    == arkret_canonical::canonical_json_bytes(&binding.recipient_durable_receipt)?,
            "consume acknowledgement differs from the pending signed Welcome"
        );
        let key = find_mls_key_package_cache_key(&state.mls_key_packages, &binding.keypackage_ref)
            .context("missing local MLS KeyPackage for consume acknowledgement")?;
        let record = state
            .mls_key_packages
            .get_mut(&key)
            .context("local MLS KeyPackage disappeared")?;
        anyhow::ensure!(
            record.keypackage_ref.as_str() == binding.keypackage_ref
                && record.claim_id.as_deref() == Some(binding.claim_id.as_str())
                && matches!(
                    record.state,
                    MlsKeyPackageState::Claimed | MlsKeyPackageState::Consumed
                ),
            "MLS consume acknowledgement does not match the local claim"
        );
        if !record.last_resort && record.state != MlsKeyPackageState::Consumed {
            record.state = MlsKeyPackageState::Consumed;
            self.save(&mut state)?;
        }
        Ok(())
    }

    /// Estimate the refill needed from Savfox's client-private inventory.
    /// Upload responses intentionally no longer expose server inventory.
    pub fn mls_key_package_maintenance_deficit(
        &self,
        endpoint: &MlsEndpointIdentity,
        low_water: usize,
    ) -> anyhow::Result<usize> {
        let state = self.load()?;
        let now = arkret_canonical::Timestamp::now();
        let usable = state
            .mls_key_packages
            .values()
            .filter(|record| {
                &record.endpoint == endpoint && local_key_package_can_be_published(record, now)
            })
            .count();
        Ok(low_water.saturating_sub(usable))
    }

    pub fn pending_key_package_uploads(
        &self,
        endpoint: &MlsEndpointIdentity,
    ) -> anyhow::Result<Vec<MlsKeyPackageRecord>> {
        let state = self.load()?;
        let now = arkret_canonical::Timestamp::now();
        Ok(state
            .mls_key_packages
            .values()
            .filter(|record| {
                &record.endpoint == endpoint
                    && local_key_package_can_be_published(record, now)
                    && state
                        .pending_key_package_uploads
                        .contains(record.keypackage_ref.as_str())
            })
            .cloned()
            .collect())
    }

    /// A lost response leaves these exact public bytes pending for retry.
    pub fn confirm_key_package_uploads(
        &self,
        records: &[MlsKeyPackageRecord],
        outcome: &arkret::KeyPackagesUploadResponseBody,
    ) -> anyhow::Result<()> {
        let accepted_refs = garth::mls::key_package::accepted_key_package_refs(records, outcome)?;
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        for reference in &accepted_refs {
            state.pending_key_package_uploads.remove(reference);
        }
        self.save(&mut state)
    }

    /// Purge this account's local MLS identity and private KeyPackage material
    /// on unbind. Removing a missing file succeeds.
    pub fn delete_persisted(&self) -> std::io::Result<()> {
        let _guard = self.acquire_mutation().map_err(std::io::Error::other)?;
        match std::fs::remove_file(self.path()) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Retain the Account Station's typed MLS current values at their exact
    /// epochs. A later accepted Commit may use only the entry for its base
    /// epoch; a newer current result is never substituted for that base.
    pub fn record_station_mls_currents(
        &self,
        current: &arkret::AccountStateView,
    ) -> anyhow::Result<usize> {
        current.validate()?;
        self.record_verified_mls_current_entries(
            &current.realm_id,
            Some(&current.realm_id),
            &current.entries,
        )
    }

    /// Current rows inherit their stream from the signed parent snapshot.
    pub fn record_verified_realm_snapshot(
        &self,
        realm_id: &RealmId,
        actor: &ActorId,
        snapshot: &arkret::RealmStateSnapshot,
    ) -> anyhow::Result<()> {
        let entries = &snapshot.current_state_entries;
        self.record_verified_mls_current_entries(realm_id, Some(&snapshot.realm_id), entries)?;
        self.record_verified_direct_conversation_current_entries(realm_id, actor, entries)?;
        Ok(())
    }

    fn record_verified_mls_current_entries(
        &self,
        realm_id: &RealmId,
        parent_realm: Option<&RealmId>,
        entries: &[CurrentState],
    ) -> anyhow::Result<usize> {
        anyhow::ensure!(
            parent_realm == Some(realm_id),
            "Current state parent belongs to another Realm"
        );
        let mut accepted = Vec::new();
        let mut direct = false;
        for entry in entries {
            if let CurrentState::Value {
                selector: arkret::CurrentSelector::RealmGenesis,
                value,
                ..
            } = entry
            {
                let genesis: arkret::RealmGenesis = serde_json::from_value(value.clone())?;
                genesis.validate()?;
                anyhow::ensure!(
                    genesis.purpose != arkret::RealmPurpose::Sidecar,
                    "private Realm requires its own verified audience and MLS binding"
                );
                direct = genesis.purpose == arkret::RealmPurpose::DirectConversation;
            }
            let CurrentState::Value {
                selector: arkret::CurrentSelector::MlsGroup { scope_ref },
                value,
                ..
            } = entry
            else {
                continue;
            };
            anyhow::ensure!(
                scope_ref.realm_id() == Some(realm_id),
                "Station MLS current result has a mismatched Realm"
            );
            let group: arkret::MlsGroupValue = serde_json::from_value(value.clone())?;
            anyhow::ensure!(
                group.effective_scope == *scope_ref,
                "Station MLS current value differs from its selector"
            );
            let group_id = scope_ref.canonical_mls_group_id()?;
            accepted.push((group_id.as_str().to_owned(), group));
        }
        if accepted.is_empty() && !direct {
            return Ok(0);
        }
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        if direct {
            state.realm_policies.insert(
                realm_id.to_string(),
                ArkretRealmCryptoPolicy {
                    realm_id: realm_id.to_string(),
                    content_encryption_floor: ArkretContentEncryptionFloor::E2eeRequired,
                    encryption_profile: Some("mls_rfc9420".to_owned()),
                    mls_group_id: None,
                    source: "accepted_realm_create_direct_conversation".to_owned(),
                    updated_at: arkret_canonical::Timestamp::now(),
                },
            );
        }
        for (group_id, group) in &accepted {
            state
                .mls_station_currents
                .entry(group_id.clone())
                .or_default()
                .insert(group.epoch, group.clone());
        }
        self.save(&mut state)?;
        Ok(accepted.len())
    }

    pub fn has_sidecar_strategy(&self, scope: &ScopeRef) -> anyhow::Result<bool> {
        let state = self.load()?;
        Ok(scope
            .realm_id()
            .is_some_and(|id| state.sidecar_content_strategies.contains_key(id)))
    }

    pub fn has_content_strategy(&self, realm: &RealmId) -> anyhow::Result<bool> {
        Ok(self.load()?.realm_content_strategies.contains_key(realm))
    }

    pub fn record_verified_content_strategy(
        &self,
        genesis: &arkret::http_client::own_station_results::BoundOwnStationResponse<
            EventId,
            arkret::CommittedEventView,
        >,
    ) -> anyhow::Result<()> {
        use arkret::EventPayloadExt as _;

        let arkret::CommittedEventView::Full(full) = genesis.value()? else {
            anyhow::bail!("Realm content strategy original is withheld");
        };
        let event = &full.event;
        anyhow::ensure!(
            &event.require_realm_id()?.event_id() == genesis.request()
                && event.event_id == *genesis.request()
                && event.scope_ref == ScopeRef::RealmGenesis,
            "Realm content strategy is outside its original Genesis"
        );
        let object = event.as_realm_create()?.object;
        object.validate()?;
        anyhow::ensure!(
            object.purpose != arkret::RealmPurpose::Sidecar,
            "private Realm needs verified Sidecar strategy"
        );
        let strategy = object.initial_encryption_backup_strategy;
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        if let Some(previous) = state
            .realm_content_strategies
            .get(&event.require_realm_id()?)
        {
            anyhow::ensure!(
                *previous == strategy,
                "accepted Realm root strategy changed"
            );
            return Ok(());
        }
        state
            .realm_content_strategies
            .insert(event.require_realm_id()?, strategy);
        self.save(&mut state)
    }

    pub fn station_mls_current_for_scope_epoch(
        &self,
        scope: &ScopeRef,
        epoch: u64,
    ) -> anyhow::Result<Option<arkret::MlsGroupValue>> {
        let group_id = scope.canonical_mls_group_id()?;
        Ok(self
            .load()?
            .mls_station_currents
            .get(group_id.as_str())
            .and_then(|epochs| epochs.get(&epoch))
            .cloned())
    }

    /// Install a Commit only from its full accepted view on the scope's own
    /// stream. `station_base` is the pinned current result for the installed
    /// base epoch. The complete own-Station roster independently proves every
    /// occupied leaf, including newly added endpoints, at this exact target cut.
    pub fn install_accepted_mls_commit(
        &self,
        accepted: &arkret::CommittedEventFullView,
        station_base: &arkret::MlsGroupValue,
        roster: &ArkretMlsRosterMaterial,
    ) -> anyhow::Result<bool> {
        self.install_accepted_mls_commit_authorized(accepted, station_base, roster)
    }

    /// Install an existing member's accepted transition with the authenticated
    /// own-Station roster, including checked authority for every added leaf.
    pub fn install_accepted_mls_commit_with_roster(
        &self,
        accepted: &arkret::CommittedEventFullView,
        station_base: &arkret::MlsGroupValue,
        roster: &ArkretMlsRosterMaterial,
    ) -> anyhow::Result<bool> {
        anyhow::ensure!(
            accepted.commit.stream_ref == accepted.event.stream_ref()?
                && roster.request.effective_scope == accepted.event.scope_ref
                && roster.request.target_commit_event_ref == accepted.event.event_id,
            "MLS roster differs from the accepted transition"
        );
        self.install_accepted_mls_commit(accepted, station_base, roster)
    }

    /// Return the actual durable group's accepted base, independently of the
    /// latest Station projection (which may already be several epochs ahead).
    pub fn installed_mls_base(&self, scope: &arkret::ScopeRef) -> anyhow::Result<(u64, EventId)> {
        let group_id = scope.canonical_mls_group_id()?;
        let state = self.load()?;
        let record = state
            .mls_group_states
            .get(group_id.as_str())
            .context("MLS accepted transition has no local checkpoint")?;
        let group = ArkretMlsGroup::restore_from_state_record(record)?;
        anyhow::ensure!(
            group.scope() == scope && group.epoch() == record.epoch,
            "MLS checkpoint scope/epoch mismatch"
        );
        let base = group_state_ref_for_epoch(&state, group_id.as_str(), record.epoch)
            .context("MLS checkpoint has no persisted accepted base reference")?;
        Ok((record.epoch, EventId::new(base)?))
    }

    pub fn installed_mls_base_candidate(
        &self,
        scope: &ScopeRef,
    ) -> anyhow::Result<Option<arkret::CommittedEventFullView>> {
        let (_, reference) = self.installed_mls_base(scope)?;
        let state = self.load()?;
        let group_id = scope.canonical_mls_group_id()?;
        let Some(base) = state.mls_accepted_bases.get(group_id.as_str()) else {
            return Ok(None);
        };
        anyhow::ensure!(
            base.event.event_id == reference && &base.event.scope_ref == scope,
            "durable MLS accepted base cache differs from checkpoint"
        );
        Ok(Some(base.clone()))
    }

    pub fn mls_replay_continuation(
        &self,
        scope: &ScopeRef,
        target: &arkret::CommittedEventFullView,
    ) -> anyhow::Result<Option<arkret::StreamCommit>> {
        let (epoch, base) = self.installed_mls_base(scope)?;
        let digest = arkret::Hash::new(arkret::canonical::canonical_sha256(target)?)?;
        let group_id = scope.canonical_mls_group_id()?;
        let state = self.load()?;
        Ok(state
            .mls_replay_continuations
            .get(group_id.as_str())
            .filter(|entry| {
                entry.installed_base_ref == base
                    && entry.installed_epoch == epoch
                    && entry.target_digest == digest
                    && entry.target_ref == target.event.event_id
                    && entry.target_commit_ref == target.commit.commit_id
                    && entry.target_position == target.commit.stream_position
            })
            .map(|entry| entry.head.clone()))
    }

    pub fn verify_installed_mls_base(
        &self,
        accepted: &arkret::CommittedEventFullView,
    ) -> anyhow::Result<()> {
        let group_id = accepted.event.scope_ref.canonical_mls_group_id()?;
        let state = self.load()?;
        let record = state
            .mls_group_states
            .get(group_id.as_str())
            .context("installed MLS base missing")?;
        let reference = group_state_ref_for_epoch(&state, group_id.as_str(), record.epoch)
            .context("installed MLS accepted reference missing")?;
        let group = ArkretMlsGroup::restore_from_state_record(record)?;
        group.verify_installed_historical_base(accepted, &EventId::new(reference)?)?;
        Ok(())
    }

    /// Persist only a caller-verified prefix head, after all its MLS transitions
    /// crossed their own checkpoint barriers. It is never current authority.
    pub fn save_mls_replay_continuation(
        &self,
        scope: &ScopeRef,
        target: &arkret::CommittedEventFullView,
        installed_base: &EventId,
        head: Option<arkret::StreamCommit>,
    ) -> anyhow::Result<()> {
        let group_id = scope.canonical_mls_group_id()?;
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let record = state
            .mls_group_states
            .get(group_id.as_str())
            .context("replay checkpoint missing")?;
        anyhow::ensure!(
            group_state_ref_for_epoch(&state, group_id.as_str(), record.epoch).as_deref()
                == Some(installed_base.as_str()),
            "MLS replay continuation base changed"
        );
        if let Some(head) = head {
            anyhow::ensure!(
                head.stream_ref == arkret::StreamRef::from_scope(scope, None)?
                    && target.event.scope_ref == *scope
                    && head.stream_position < target.commit.stream_position,
                "MLS replay continuation scope/target mismatch"
            );
            state.mls_replay_continuations.insert(
                group_id.as_str().to_owned(),
                ArkretMlsReplayContinuation {
                    installed_base_ref: installed_base.clone(),
                    installed_epoch: record.epoch,
                    target_ref: target.event.event_id.clone(),
                    target_digest: arkret::Hash::new(arkret::canonical::canonical_sha256(target)?)?,
                    target_commit_ref: target.commit.commit_id.clone(),
                    target_position: target.commit.stream_position,
                    head,
                },
            );
        } else {
            state.mls_replay_continuations.remove(group_id.as_str());
        }
        self.save(&mut state)
    }

    /// Install a transition from an independently verified continuous accepted
    /// prefix, pinning its full predecessor to the actual local GroupContext.
    /// Roster verification and persistence share the same atomic barrier.
    pub fn install_historical_mls_commit_with_roster(
        &self,
        accepted: &arkret::CommittedEventFullView,
        predecessor: &arkret::CommittedEventFullView,
        roster: &ArkretMlsRosterMaterial,
    ) -> anyhow::Result<bool> {
        accepted.validate_shape()?;
        anyhow::ensure!(
            accepted.event.kind == arkret::EventKind::MlsCommit,
            "historical MLS transition is not a Commit"
        );
        anyhow::ensure!(
            accepted.commit.stream_ref == accepted.event.stream_ref()?
                && roster.request.effective_scope == accepted.event.scope_ref
                && roster.request.target_commit_event_ref == accepted.event.event_id,
            "historical MLS roster target mismatch"
        );
        let payload: MlsCommitPayload = serde_json::from_value(serde_json::Value::Object(
            accepted.event.payload.clone().into_iter().collect(),
        ))?;
        payload.validate()?;
        let group_id = payload.mls_group_id()?;
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let record = state
            .mls_group_states
            .get(group_id.as_str())
            .context("historical MLS transition has no local checkpoint")?;
        let base = group_state_ref_for_epoch(&state, group_id.as_str(), record.epoch)
            .context("historical MLS checkpoint has no accepted base")?;
        let base = EventId::new(base)?;
        let mut group = ArkretMlsGroup::restore_from_state_record(record)?;
        anyhow::ensure!(
            group.scope() == &accepted.event.scope_ref && group.epoch() == record.epoch,
            "historical MLS checkpoint scope/epoch mismatch"
        );
        if record.epoch == payload.next_epoch() {
            anyhow::ensure!(
                base == accepted.event.event_id,
                "same-epoch MLS transition is not the installed accepted Event"
            );
            group.verify_installed_historical_base(accepted, &base)?;
            return Ok(false);
        }
        anyhow::ensure!(
            record.epoch == payload.base_epoch(),
            "historical MLS transition is not next to the installed epoch"
        );
        group.verify_installed_historical_base(predecessor, &base)?;
        let epoch = if group.has_pending_commit() {
            group.install_recovered_own_commit(accepted, &base)?
        } else {
            group.install_recovered_remote_commit(accepted, &base)?
        };
        anyhow::ensure!(
            epoch == payload.next_epoch(),
            "historical MLS transition epoch mismatch"
        );
        arkret::install_verified_mls_self_roster_bindings_with_recovery(
            &mut group,
            &roster.pages,
            &roster.request,
            &roster.genesis_material,
            &roster.recovery_material,
        )
        .map_err(anyhow::Error::msg)?;
        retain_verified_sidecar_epoch(&mut state, &group, roster, accepted)?;
        group.persist_state(&mut state)?;
        state.bootstrap.insert(
            group_id.as_str().to_owned(),
            ArkretBootstrapRecord {
                group_id: group_id.as_str().to_owned(),
                required_epoch: group.epoch(),
                local_epoch: Some(group.epoch()),
                group_state_ref: Some(accepted.event.event_id.to_string()),
                action: MlsRecoveryAction::UseLocalState,
                updated_at: arkret_canonical::Timestamp::now(),
            },
        );
        state.mls_replay_continuations.remove(group_id.as_str());
        state
            .mls_accepted_bases
            .insert(group_id.as_str().to_owned(), accepted.clone());
        self.save(&mut state)?;
        Ok(true)
    }

    fn install_accepted_mls_commit_authorized(
        &self,
        accepted: &arkret::CommittedEventFullView,
        station_base: &arkret::MlsGroupValue,
        roster: &ArkretMlsRosterMaterial,
    ) -> anyhow::Result<bool> {
        accepted.validate_shape()?;
        anyhow::ensure!(
            accepted.event.kind == arkret::EventKind::MlsCommit,
            "accepted MLS transition is not a Commit"
        );
        let payload: MlsCommitPayload = serde_json::from_value(serde_json::Value::Object(
            accepted.event.payload.clone().into_iter().collect(),
        ))?;
        payload.validate()?;
        let group_id = payload.mls_group_id()?;
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let record = state
            .mls_group_states
            .get(group_id.as_str())
            .with_context(|| {
                format!("accepted MLS Commit for group '{group_id}' has no local base state")
            })?;
        if record.epoch >= payload.next_epoch() {
            return Ok(false);
        }
        anyhow::ensure!(
            record.epoch == payload.base_epoch() && record.epoch == station_base.epoch,
            "accepted MLS Commit base epoch differs from local and Station state"
        );
        let mut group = ArkretMlsGroup::restore_from_state_record(record)?;
        anyhow::ensure!(
            accepted.commit.stream_ref == accepted.event.stream_ref()?
                && roster.request.effective_scope == accepted.event.scope_ref
                && roster.request.effective_scope.canonical_mls_group_id()? == group_id
                && roster.request.target_commit_event_ref == accepted.event.event_id
                && roster.request.target_epoch == payload.next_epoch(),
            "MLS roster differs from the exact accepted Commit target"
        );
        let applied_epoch = group.install_accepted_commit(accepted, station_base)?;
        anyhow::ensure!(
            applied_epoch == payload.next_epoch(),
            "accepted MLS Commit produced an unexpected epoch"
        );
        arkret::install_verified_mls_self_roster_bindings_with_recovery(
            &mut group,
            &roster.pages,
            &roster.request,
            &roster.genesis_material,
            &roster.recovery_material,
        )
        .map_err(anyhow::Error::msg)?;

        retain_verified_sidecar_epoch(&mut state, &group, roster, accepted)?;
        group.persist_state(&mut state)?;
        state.bootstrap.insert(
            group.group_id().to_string(),
            ArkretBootstrapRecord {
                group_id: group.group_id().to_string(),
                required_epoch: group.epoch(),
                local_epoch: Some(group.epoch()),
                group_state_ref: Some(accepted.event.event_id.to_string()),
                action: MlsRecoveryAction::UseLocalState,
                updated_at: arkret_canonical::Timestamp::now(),
            },
        );
        state.mls_replay_continuations.remove(group_id.as_str());
        state
            .mls_accepted_bases
            .insert(group_id.as_str().to_owned(), accepted.clone());
        self.save(&mut state)?;
        Ok(true)
    }

    /// Join from a recipient delivery whose producer proof was verified by
    /// the governance Station at enqueue, after the host independently
    /// verified the own-Station claim outcome and the portable claim signature.
    /// It checks the claim against the
    /// exact accepted Commit before decrypting the Welcome, then persists the
    /// joined group and complete roster,
    /// then signs the recipient receipt only across that durable barrier.
    #[allow(clippy::too_many_arguments)]
    pub fn install_accepted_mls_welcome(
        &self,
        delivery: &MlsWelcomeDelivery,
        accepted_commit: &arkret::CommittedEventFullView,
        claim_outcome: &arkret::KeyPackagesClaimResponseBody,
        local_station: &DidCoreId,
        endpoint_authorization: &EventId,
        recipient: arkret::RecipientMlsDurableSigner,
        roster: &ArkretMlsRosterMaterial,
    ) -> anyhow::Result<bool> {
        claim_outcome.validate_shape()?;
        let claim = claim_outcome
            .claims
            .iter()
            .find(|claim| claim.claim_id == delivery.keypackage_claim_ref.as_str())
            .context("MLS Welcome has no own-Station KeyPackage claim")?;
        let claimed_record =
            arkret::mls_key_package_record_for_accepted_add(claim, accepted_commit)?;
        let recipient_matches = match (&claimed_record.endpoint, &recipient) {
            (
                MlsEndpointIdentity::HumanDevice {
                    principal_id,
                    device_id,
                },
                arkret::RecipientMlsDurableSigner::Device {
                    recipient_account_id,
                    recipient_device_id,
                    ..
                },
            ) => {
                &recipient_account_id.principal_id == principal_id
                    && &recipient_account_id.station_id == local_station
                    && recipient_device_id == device_id
            }
            (
                MlsEndpointIdentity::AgentRuntime {
                    agent_id,
                    verification_method,
                    agent_key_authorize_event_id,
                },
                arkret::RecipientMlsDurableSigner::Agent {
                    recipient_agent_id,
                    recipient_agent_verification_method,
                    agent_key_authorize_event_id: receipt_authorization,
                },
            ) => {
                recipient_agent_id == agent_id
                    && recipient_agent_verification_method == verification_method
                    && receipt_authorization == agent_key_authorize_event_id
            }
            _ => false,
        };
        anyhow::ensure!(
            recipient_matches,
            "MLS Welcome durable signer differs from the claimed local endpoint"
        );
        super::mls_leaf_authority::verified_welcome_leaf_authority(
            delivery,
            accepted_commit,
            &claimed_record.endpoint,
            claim_outcome,
            local_station,
            endpoint_authorization,
        )?;
        let payload: MlsCommitPayload = serde_json::from_value(serde_json::Value::Object(
            accepted_commit.event.payload.clone().into_iter().collect(),
        ))?;
        payload.validate()?;
        let group_id = payload.mls_group_id()?;
        let identity_key = mls_identity_key(&claimed_record.actor_id, &claimed_record.endpoint)?;
        let binding_key = format!(
            "{}#{}#{}#{}",
            group_id,
            payload.next_epoch(),
            claim.keypackage_ref,
            delivery.keypackage_claim_ref
        );

        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let identity_record = state
            .mls_identities
            .get(&identity_key)
            .context("MLS Welcome recipient private identity is unavailable")?;
        let identity = restore_mls_identity(identity_record)?;
        // Public cache loss never recreates private material. Repair only
        // from the independently verified claim when its exact private
        // bundle is still held by this endpoint's OpenMLS provider.
        if find_mls_key_package_cache_key(&state.mls_key_packages, &claim.keypackage_ref).is_none()
            && identity
                .holds_private_key_package_for_accepted_add(&claimed_record, accepted_commit)?
        {
            state.mls_key_packages.insert(
                mls_fresh_key_package_cache_key(&identity_key, &claimed_record.keypackage_id),
                claimed_record.clone(),
            );
        }
        let local_package_key =
            find_mls_key_package_cache_key(&state.mls_key_packages, &claim.keypackage_ref)
                .context("MLS Welcome claimed KeyPackage is not held locally")?;
        let local_package = &state.mls_key_packages[&local_package_key];
        anyhow::ensure!(
            local_package.keypackage == claimed_record.keypackage
                && local_package.actor_id == claimed_record.actor_id
                && local_package.endpoint == claimed_record.endpoint,
            "MLS Welcome claim differs from the locally held KeyPackage"
        );
        if let Some(binding) = state.mls_welcome_consume_bindings.get(&binding_key)
            && let Some(receipt) = &binding.recipient_durable_receipt
        {
            // Even after consume, a reused id is not sufficient to ACK a
            // redelivery. Verify the entire frozen original and local signer.
            anyhow::ensure!(
                binding.welcome_ref.as_deref() == Some(delivery.welcome_id.as_str())
                    && binding.group_state_ref.as_deref()
                        == Some(accepted_commit.event.event_id.as_str())
                    && receipt.welcome_ref == delivery.welcome_id
                    && receipt.welcome_digest == delivery.durable_receipt_digest()?
                    && receipt.effective_scope == delivery.effective_scope
                    && receipt.mls_epoch == payload.next_epoch()
                    && &receipt.recipient_id == local_station
                    && receipt.keypackage_ref.as_str() == claim.keypackage_ref
                    && receipt.claim_request_token == claim_outcome.claim_request_token,
                "MLS Welcome replay differs from its signed durable original"
            );
            identity.signed_key_packages_consume_request(
                delivery.keypackage_claim_ref.clone(),
                receipt.clone(),
            )?;
            return Ok(false);
        }
        anyhow::ensure!(
            local_package.state != MlsKeyPackageState::Consumed,
            "consumed MLS KeyPackage is missing the original signed Welcome receipt"
        );
        let local_epoch = state
            .mls_group_states
            .get(group_id.as_str())
            .map(|record| record.epoch);
        let has_binding = state
            .mls_welcome_consume_bindings
            .contains_key(&binding_key);
        anyhow::ensure!(
            local_epoch.is_none_or(|epoch| epoch <= payload.next_epoch()) || has_binding,
            "older MLS Welcome cannot replace a newer group without its durable receipt"
        );
        let already_joined =
            local_epoch.is_some_and(|epoch| epoch >= payload.next_epoch()) && has_binding;
        if !already_joined {
            // An independently verified fresh Welcome may re-admit this
            // endpoint after its old leaf was replaced in the same group.
            // Installation advances the epoch; older Welcomes only replay
            // their existing durable receipt and cannot replace newer state.
            let mut group = ArkretMlsGroup::join_from_verified_welcome_delivery(
                identity,
                delivery,
                accepted_commit,
            )?;
            arkret::install_verified_mls_self_roster_bindings_with_recovery(
                &mut group,
                &roster.pages,
                &roster.request,
                &roster.genesis_material,
                &roster.recovery_material,
            )
            .map_err(anyhow::Error::msg)?;
            retain_verified_sidecar_epoch(&mut state, &group, roster, accepted_commit)?;
            group.persist_state(&mut state)?;
            let mut binding = ArkretMlsWelcomeConsumeBinding {
                keypackage_ref: claim.keypackage_ref.clone(),
                claim_id: delivery.keypackage_claim_ref.to_string(),
                welcome_ref: Some(delivery.welcome_id.to_string()),
                realm_id: delivery.effective_scope.realm_id().map(ToString::to_string),
                strand_id: None,
                mls_group_id: group.group_id().to_string(),
                epoch: group.epoch(),
                group_state_ref: Some(accepted_commit.event.event_id.to_string()),
                recipient_durable_receipt: None,
                verified_leaf_bindings: group.verified_leaf_bindings()?,
            };
            enrich_mls_welcome_consume_binding(
                &mut binding,
                &state.direct_conversation_welcome_bindings,
            );
            state
                .mls_welcome_consume_bindings
                .insert(binding_key.clone(), binding);
            let local_package = state
                .mls_key_packages
                .get_mut(&local_package_key)
                .expect("local MLS KeyPackage checked above");
            if !matches!(
                local_package.state,
                MlsKeyPackageState::Consumed | MlsKeyPackageState::Revoked
            ) {
                local_package.state = MlsKeyPackageState::Claimed;
                local_package.claim_id = Some(delivery.keypackage_claim_ref.to_string());
            }
            state.bootstrap.insert(
                group.group_id().to_string(),
                ArkretBootstrapRecord {
                    group_id: group.group_id().to_string(),
                    required_epoch: group.epoch(),
                    local_epoch: Some(group.epoch()),
                    group_state_ref: Some(accepted_commit.event.event_id.to_string()),
                    action: MlsRecoveryAction::ConsumeWelcome,
                    updated_at: arkret_canonical::Timestamp::now(),
                },
            );
            state
                .mls_accepted_bases
                .insert(group.group_id().to_string(), accepted_commit.clone());
            self.save(&mut state)?;
        }

        // A previous attempt may have crossed the group-state barrier and
        // failed while saving its receipt. Replaying the same delivery repairs
        // that pending receipt without joining the group a second time.
        let mut durable = self.load()?;
        let binding = durable
            .mls_welcome_consume_bindings
            .get(&binding_key)
            .context("MLS Welcome has no durable consume binding")?;
        anyhow::ensure!(
            binding.welcome_ref.as_deref() == Some(delivery.welcome_id.as_str())
                && binding.group_state_ref.as_deref()
                    == Some(accepted_commit.event.event_id.as_str()),
            "MLS Welcome durable binding names another delivery or Commit"
        );
        anyhow::ensure!(
            durable
                .mls_group_states
                .get(group_id.as_str())
                .is_some_and(|record| record.epoch >= payload.next_epoch()),
            "MLS Welcome group state is not durable"
        );
        let identity = restore_mls_identity(
            durable
                .mls_identities
                .get(&identity_key)
                .context("durable MLS Welcome recipient identity is unavailable")?,
        )?;
        let verification_method = match &recipient {
            arkret::RecipientMlsDurableSigner::RealmDevice { .. } => {
                anyhow::bail!("Realm Device durable receipts require Realm custody, not an Account MLS identity");
            }
            arkret::RecipientMlsDurableSigner::Agent {
                recipient_agent_verification_method,
                ..
            } => recipient_agent_verification_method,
            arkret::RecipientMlsDurableSigner::Device {
                device_verification_method,
                ..
            } => device_verification_method,
        }
        .clone();
        let receipt = arkret::RecipientMlsDurableReceipt {
            claim_id: delivery.keypackage_claim_ref.clone(),
            domain: arkret::NonEmptyString::new("ak.mls.recipient_durable_receipt.v1")
                .map_err(anyhow::Error::msg)?,
            claim_request_token: claim_outcome.claim_request_token.clone(),
            keypackage_ref: arkret::NonEmptyString::new(&claim.keypackage_ref)
                .map_err(anyhow::Error::msg)?,
            recipient,
            recipient_id: local_station.clone(),
            effective_scope: delivery.effective_scope.clone(),
            mls_epoch: payload.next_epoch(),
            welcome_ref: delivery.welcome_id.clone(),
            welcome_digest: delivery.durable_receipt_digest()?,
            durable_at: arkret_canonical::Timestamp::now(),
            signature: arkret::KeyOperationSignature {
                kid: arkret::NonEmptyString::new(verification_method.as_str())
                    .map_err(anyhow::Error::msg)?,
                signature_algorithm: None,
                signature: arkret::Base64UrlString::new("AA").map_err(anyhow::Error::msg)?,
            },
        };
        let receipt = identity.sign_recipient_mls_durable_receipt(receipt)?;
        durable
            .mls_welcome_consume_bindings
            .get_mut(&binding_key)
            .expect("durable MLS Welcome binding checked above")
            .recipient_durable_receipt = Some(receipt);
        self.save(&mut durable)?;
        Ok(!already_joined)
    }

    /// Consume the outer Event of a Garth-verified committed delivery. Nested
    /// user content cannot inherit the enclosing Event's admission authority.
    pub fn record_committed_direct_conversation_binding(
        &self,
        delta: &garth::CommittedDelta,
    ) -> anyhow::Result<usize> {
        let Some(event) = delta.event() else {
            return Ok(0);
        };
        if event.kind != arkret::EventKind::DirectConversationBound {
            return Ok(0);
        }
        delta.view.validate_shape()?;
        let payload: DirectConversationBoundPayload =
            serde_json::from_value(serde_json::to_value(&event.payload)?)?;
        payload.validate_shape()?;
        let ScopeRef::Realm { realm_id } = &event.scope_ref else {
            anyhow::bail!("Direct binding requires a Realm-scoped Event")
        };
        anyhow::ensure!(
            delta.stream_ref().realm_id() == Some(realm_id)
                && delta.commit().event_ref == event.event_id
                && payload.unordered_participant_ids.contains(&event.actor_id),
            "Direct binding differs from its accepted outer Event or covering Commit"
        );
        self.record_direct_conversation_bindings(
            realm_id,
            &[(payload, Some(event.event_id.to_string()))],
        )
    }

    /// Restore participant authority from an independently verified Snapshot
    /// cut. A replacement runtime starts scanning after its Welcome Add, so
    /// the lifetime binding Event can precede its receive checkpoint.
    fn record_verified_direct_conversation_current_entries(
        &self,
        realm_id: &RealmId,
        actor: &ActorId,
        entries: &[CurrentState],
    ) -> anyhow::Result<usize> {
        let mut payloads = Vec::new();
        for entry in entries {
            let CurrentState::Value {
                selector: arkret::CurrentSelector::DirectConversationBinding { pair_key },
                value,
                ..
            } = entry
            else {
                continue;
            };
            let binding: arkret::DirectConversationBindingCurrentValue =
                serde_json::from_value(value.clone())?;
            binding.validate_shape()?;
            anyhow::ensure!(
                binding.binding.pair_key == *pair_key
                    && binding.binding.unordered_participant_ids.contains(actor),
                "Direct binding current does not authorize this Realm participant"
            );
            payloads.push((binding.binding, Some(binding.binding_event_ref.to_string())));
        }
        self.record_direct_conversation_bindings(realm_id, &payloads)
    }

    fn record_direct_conversation_bindings(
        &self,
        realm_id: &RealmId,
        payloads: &[(DirectConversationBoundPayload, Option<String>)],
    ) -> anyhow::Result<usize> {
        if payloads.is_empty() {
            return Ok(0);
        }
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let mut changed = false;
        for (payload, binding_event_ref) in payloads {
            let binding = ArkretDirectConversationWelcomeBinding {
                realm_id: realm_id.to_string(),
                strand_id: payload.main_strand_id.to_string(),
                binding_event_ref: binding_event_ref.clone(),
                initial_exact_pair_generation_ref: Some(
                    payload.initial_exact_pair_group_state_ref.to_string(),
                ),
            };
            // Binding and initial MLS Events each commit to one Realm in
            // their outer scope. Never rehome either via a later snapshot.
            for previous in state.direct_conversation_welcome_bindings.values() {
                if previous.realm_id == binding.realm_id {
                    continue;
                }
                anyhow::ensure!(
                    !(binding.binding_event_ref.is_some()
                        && previous.binding_event_ref == binding.binding_event_ref)
                        && previous.initial_exact_pair_generation_ref
                            != binding.initial_exact_pair_generation_ref,
                    "Direct founding Event already belongs to a different Realm"
                );
            }
            if let Some(previous) = state
                .direct_conversation_welcome_bindings
                .get(&binding.realm_id)
            {
                anyhow::ensure!(
                    previous.strand_id == binding.strand_id
                        && previous.initial_exact_pair_generation_ref
                            == binding.initial_exact_pair_generation_ref
                        && (previous.binding_event_ref.is_none()
                            || binding.binding_event_ref.is_none()
                            || previous.binding_event_ref == binding.binding_event_ref),
                    "Direct binding cannot replace its original Event or founding coordinates"
                );
                if previous.binding_event_ref.is_some() || binding.binding_event_ref.is_none() {
                    continue;
                }
            }
            changed = true;
            state
                .direct_conversation_welcome_bindings
                .insert(binding.realm_id.clone(), binding);
        }
        if !changed {
            return Ok(payloads.len());
        }
        for consume_binding in state.mls_welcome_consume_bindings.values_mut() {
            enrich_mls_welcome_consume_binding(
                consume_binding,
                &state.direct_conversation_welcome_bindings,
            );
        }
        self.save(&mut state)?;
        Ok(payloads.len())
    }

    pub fn direct_conversation_binding_event_ref(
        &self,
        realm_id: &str,
    ) -> anyhow::Result<Option<EventId>> {
        self.load()?
            .direct_conversation_welcome_bindings
            .get(realm_id)
            .and_then(|binding| binding.binding_event_ref.as_deref())
            .map(|reference| {
                EventId::new(reference.to_owned()).map_err(|error| {
                    anyhow::anyhow!("stored Direct Conversation binding is invalid: {error}")
                })
            })
            .transpose()
    }

    pub fn realm_is_direct_conversation(&self, realm_id: &str) -> anyhow::Result<bool> {
        let state = self.load()?;
        Ok(state
            .direct_conversation_welcome_bindings
            .get(realm_id)
            .is_some_and(|binding| binding.binding_event_ref.is_some())
            || state.realm_policies.get(realm_id).is_some_and(|policy| {
                matches!(
                    policy.source.as_str(),
                    "account_subscribe_direct_conversation"
                        | "accepted_realm_create_direct_conversation"
                )
            }))
    }

    pub fn pending_mls_welcome_consume_bindings(
        &self,
    ) -> anyhow::Result<Vec<ArkretMlsWelcomeConsumeBinding>> {
        let state = self.load()?;
        Ok(state
            .mls_welcome_consume_bindings
            .values()
            .filter(|binding| {
                !state.mls_key_packages.values().any(|record| {
                    record.keypackage_ref.as_str() == binding.keypackage_ref
                        && record.claim_id.as_deref() == Some(binding.claim_id.as_str())
                        && record.state == MlsKeyPackageState::Consumed
                })
            })
            .cloned()
            .collect())
    }

    pub fn plan_bootstrap_for_payload(
        &self,
        principal_id: &str,
        device_id: &str,
        payload: &EncryptedPayload,
    ) -> anyhow::Result<ArkretBootstrapRecord> {
        self.plan_content_bootstrap(principal_id, device_id, &payload.group_id, payload.epoch)
    }

    pub fn plan_bootstrap_for_event_content(
        &self,
        principal_id: &str,
        device_id: &str,
        payload: &super::ArkretEventContent,
    ) -> anyhow::Result<ArkretBootstrapRecord> {
        self.plan_content_bootstrap(principal_id, device_id, &payload.group_id, payload.epoch)
    }

    fn plan_content_bootstrap(
        &self,
        principal_id: &str,
        device_id: &str,
        group_id: &arkret::MlsGroupId,
        required_epoch: u64,
    ) -> anyhow::Result<ArkretBootstrapRecord> {
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let _principal = DidCoreId::new(principal_id.to_owned())
            .with_context(|| format!("invalid Arkret principal DID '{principal_id}'"))?;
        let _device = DeviceId::new(device_id.to_owned())
            .with_context(|| format!("invalid Arkret device id '{device_id}'"))?;
        let local_epoch = state
            .mls_group_states
            .get(group_id.as_str())
            .map(|record| record.epoch);
        let action = match local_epoch {
            Some(epoch) if epoch >= required_epoch => MlsRecoveryAction::UseLocalState,
            Some(epoch) => MlsRecoveryAction::RequestEpochRecovery {
                missing_from_epoch: epoch.saturating_add(1),
            },
            None => MlsRecoveryAction::RequestEpochRecovery {
                missing_from_epoch: required_epoch,
            },
        };
        let group_state_ref = group_state_ref_for_epoch(&state, group_id.as_str(), required_epoch);
        let record = ArkretBootstrapRecord {
            group_id: group_id.to_string(),
            required_epoch,
            local_epoch,
            group_state_ref,
            action,
            updated_at: arkret_canonical::Timestamp::now(),
        };
        if matches!(
            record.action,
            MlsRecoveryAction::RequestEpochRecovery { .. }
        ) {
            state.key_backup.restore_needed = true;
            state.key_backup.last_needed_for_group_id = Some(record.group_id.clone());
            state.key_backup.last_needed_at = Some(record.updated_at);
        }
        state
            .bootstrap
            .insert(record.group_id.clone(), record.clone());
        self.save(&mut state)?;
        Ok(record)
    }

    pub fn record_unable_to_decrypt(
        &self,
        event_id: &str,
        realm_id: &str,
        sender: &str,
        encrypted_content: super::ArkretEventContent,
        reason: UnableToDecryptReason,
    ) -> anyhow::Result<()> {
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let record = UnableToDecryptRecord {
            event_id: EventId::new(event_id.to_owned())
                .with_context(|| format!("invalid Arkret event id '{event_id}'"))?,
            realm_id: RealmId::new(realm_id.to_owned())
                .with_context(|| format!("invalid Arkret realm id '{realm_id}'"))?,
            sender: DidCoreId::new(sender.to_owned())
                .with_context(|| format!("invalid Arkret sender DID '{sender}'"))?,
            reason,
            encrypted_content,
            first_seen_at: arkret_canonical::Timestamp::now(),
        };
        state
            .unable_to_decrypt
            .insert(record.event_id.clone(), record);
        self.save(&mut state)
    }

    pub fn clear_unable_to_decrypt(&self, event_id: &str) -> anyhow::Result<()> {
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        if state
            .unable_to_decrypt
            .remove(&EventId::new(event_id.to_owned())?)
            .is_some()
        {
            self.save(&mut state)?;
        }
        Ok(())
    }

    pub fn try_decrypt_content_block_detailed(
        &self,
        payload: &EncryptedPayload,
    ) -> anyhow::Result<ArkretDecryptDetailedOutcome> {
        self.decrypt_content_block_detailed(payload, None)
    }

    /// Retry only the exact native Sidecar delivery already verified by Garth.
    /// A different original or cut must be independently verified by Garth.
    /// Epoch-content opening is idempotent and supplies no read authority.
    pub fn try_decrypt_accepted_content_block_detailed(
        &self,
        accepted_ref: &CommittedEventRef,
        payload: &EncryptedPayload,
    ) -> anyhow::Result<ArkretDecryptDetailedOutcome> {
        anyhow::ensure!(
            self.has_sidecar_strategy(&payload.pre_encryption_header.effective_scope)?
                && accepted_ref.stream_ref
                    == arkret::StreamRef::from_scope(
                        &payload.pre_encryption_header.effective_scope,
                        None
                    )?,
            "accepted decryption requires the exact native Sidecar stream"
        );
        payload.verify_payload_digest()?;
        self.decrypt_content_block_detailed(payload, Some(accepted_ref))
    }

    /// Exact original Garth-verified shared delivery; cache uses existing sealed
    /// crypto state atomically; native original qualification remains required.
    pub fn try_decrypt_native_shared_reply(
        &self,
        accepted_ref: &CommittedEventRef,
        payload: &EncryptedPayload,
    ) -> anyhow::Result<ArkretDecryptDetailedOutcome> {
        anyhow::ensure!(
            matches!(
                payload.pre_encryption_header.effective_scope,
                ScopeRef::Realm { .. }
            ) && accepted_ref.stream_ref
                == arkret::StreamRef::from_scope(
                    &payload.pre_encryption_header.effective_scope,
                    None
                )?,
            "native shared decryption requires exact accepted stream"
        );
        payload.verify_payload_digest()?;
        self.decrypt_content_block_detailed(payload, Some(accepted_ref))
    }

    fn decrypt_content_block_detailed(
        &self,
        payload: &EncryptedPayload,
        accepted_ref: Option<&CommittedEventRef>,
    ) -> anyhow::Result<ArkretDecryptDetailedOutcome> {
        use sha2::Digest as _;
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let cache_key = accepted_ref
            .map(|reference| {
                serde_json::to_vec(&(reference, payload))
                    .map(|bytes| hex::encode(sha2::Sha256::digest(bytes)))
            })
            .transpose()?;
        if let Some(cached) = cache_key
            .as_ref()
            .and_then(|key| state.accepted_decryptions.get(key))
        {
            return Ok(ArkretDecryptDetailedOutcome::Decrypted {
                content: cached.content.clone(),
                consume_bindings: state
                    .mls_welcome_consume_bindings
                    .values()
                    .filter(|binding| {
                        binding.mls_group_id == payload.group_id.as_str()
                            && binding.epoch <= cached.decrypted_epoch
                    })
                    .cloned()
                    .collect(),
            });
        }
        let Some(record) = state
            .mls_group_states
            .get(payload.group_id.as_str())
            .cloned()
        else {
            return Ok(ArkretDecryptDetailedOutcome::MissingGroupState);
        };
        let mut group = ArkretMlsGroup::restore_from_state_record(&record)
            .map_err(|err| anyhow::anyhow!("restore Arkret MLS group: {err}"))?;
        let plaintext = group
            .decrypt_payload(payload)
            .map_err(|err| anyhow::anyhow!("decrypt Arkret MLS payload: {err}"))?;
        let content: Value = serde_json::from_slice(&plaintext)
            .with_context(|| "decrypted Arkret content block is not JSON")?;
        group
            .persist_state(&mut state)
            .map_err(|err| anyhow::anyhow!("persist Arkret MLS group: {err}"))?;
        let group_state_ref =
            group_state_ref_for_epoch(&state, payload.group_id.as_str(), group.epoch());
        state.bootstrap.insert(
            group.group_id().to_string(),
            ArkretBootstrapRecord {
                group_id: group.group_id().to_string(),
                required_epoch: group.epoch(),
                local_epoch: Some(group.epoch()),
                group_state_ref,
                action: MlsRecoveryAction::UseLocalState,
                updated_at: arkret_canonical::Timestamp::now(),
            },
        );
        let consume_bindings = state
            .mls_welcome_consume_bindings
            .values()
            .filter(|binding| {
                binding.mls_group_id == payload.group_id.as_str() && binding.epoch <= group.epoch()
            })
            .cloned()
            .collect::<Vec<_>>();
        if let (Some(key), Some(reference)) = (cache_key, accepted_ref) {
            state.accepted_decryptions.insert(
                key,
                ArkretAcceptedDecryptionRecord {
                    accepted_ref: reference.clone(),
                    content: content.clone(),
                    decrypted_epoch: group.epoch(),
                    saved_generation: state.generation,
                    authenticated_material: Some(payload.pre_encryption_header.material.clone()),
                },
            );
            // Eviction loses only retry convenience, never RFC replay protection.
            while state.accepted_decryptions.len() > 512 {
                let oldest = state
                    .accepted_decryptions
                    .iter()
                    .min_by_key(|(_, record)| record.saved_generation)
                    .map(|(key, _)| key.clone())
                    .expect("nonempty bounded cache");
                state.accepted_decryptions.remove(&oldest);
            }
        }
        self.save(&mut state)?;
        Ok(ArkretDecryptDetailedOutcome::Decrypted {
            content,
            consume_bindings,
        })
    }

    /// The caller verifies native acceptance, subject custody and the current
    /// sufficient recipient before retaining these immutable public manifests.
    /// A local write never stands in for a successful remote PUT.
    pub fn retain_content_backup_manifests(
        &self,
        subject: &ActorId,
        backups: &[arkret_models_crypto::KeyBackup],
    ) -> anyhow::Result<()> {
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        for backup in backups {
            backup.validate()?;
            anyhow::ensure!(
                &backup.actor_id == subject
                    && !backup.contents.is_empty()
                    && backup
                        .contents
                        .iter()
                        .all(|item| item.root_context.is_some() && item.root_ref.is_some()),
                "content backup manifest differs from its native root subject"
            );
            if let Some(previous) = state.content_backup_manifests.get(&backup.backup_id) {
                anyhow::ensure!(
                    previous == backup,
                    "immutable content backup manifest changed"
                );
            }
            state
                .content_backup_manifests
                .insert(backup.backup_id.clone(), backup.clone());
        }
        self.save(&mut state)
    }

    pub fn resolve_event_content(
        &self,
        input: &super::ArkretEventContent,
    ) -> anyhow::Result<EncryptedPayload> {
        let state = self.load()?;
        if let Some(material) = self.retained_history_material(input)? {
            return input.resolve(material);
        }
        let record = state
            .mls_group_states
            .get(input.group_id.as_str())
            .context("content is waiting for its verified historical group")?;
        let group = ArkretMlsGroup::restore_from_state_record(record)?;
        let arkret_models_crypto::EncryptedEnvelopeEncryptionContext::EpochContent {
            root_ref,
            group_state_ref,
            ..
        } = &input.envelope.encryption_context;
        let context = accepted_content_root_context(
            &state,
            &group,
            &input.original,
            group_state_ref,
            input.epoch,
        )?;
        let root = group.export_content_root(&context)?;
        anyhow::ensure!(
            arkret::crypto::content_history::content_root_ref(&root, &context)? == *root_ref,
            "content root does not match its accepted original"
        );
        let producer = group.original_content_endpoint(&input.original)?;
        let material = arkret_models_crypto::EventContentMaterial::from_original(
            &input.original,
            &input.envelope,
            context,
            producer,
        )?;
        input.resolve(material)
    }

    pub fn try_decrypt_event_content_detailed(
        &self,
        input: &super::ArkretEventContent,
    ) -> anyhow::Result<ArkretDecryptDetailedOutcome> {
        self.try_decrypt_content_block_detailed(&self.resolve_event_content(input)?)
    }

    pub fn try_decrypt_accepted_event_content_detailed(
        &self,
        reference: &CommittedEventRef,
        input: &super::ArkretEventContent,
    ) -> anyhow::Result<ArkretDecryptDetailedOutcome> {
        anyhow::ensure!(
            reference.event_id == input.original.event_id,
            "content differs from its accepted original"
        );
        self.try_decrypt_accepted_content_block_detailed(
            reference,
            &self.resolve_event_content(input)?,
        )
    }

    pub fn try_decrypt_native_shared_event_content(
        &self,
        reference: &CommittedEventRef,
        input: &super::ArkretEventContent,
    ) -> anyhow::Result<ArkretDecryptDetailedOutcome> {
        anyhow::ensure!(
            reference.event_id == input.original.event_id,
            "content differs from its accepted original"
        );
        if let Some(content) = self.decrypt_retained_history(reference, input)? {
            return Ok(ArkretDecryptDetailedOutcome::Decrypted {
                content,
                consume_bindings: Vec::new(),
            });
        }
        self.try_decrypt_native_shared_reply(reference, &self.resolve_event_content(input)?)
    }

    pub fn encrypt_content_block_for_realm(
        &self,
        realm_id: &str,
        content: &Value,
        original: &arkret::Event,
    ) -> anyhow::Result<ArkretEncryptOutcome<ContentBlock>> {
        let content: ContentBlock = serde_json::from_value(content.clone())
            .with_context(|| "Arkret message content is not a ContentBlock")?;
        self.encrypt_typed_payload_for_scope(
            &ScopeRef::Realm {
                realm_id: RealmId::new(realm_id.to_owned())?,
            },
            &content,
            original,
            "/payload/encrypted_content",
        )
    }

    pub fn encrypt_content_block_for_scope(
        &self,
        scope: &ScopeRef,
        content: &Value,
        original: &arkret::Event,
    ) -> anyhow::Result<ArkretEncryptOutcome<ContentBlock>> {
        let content: ContentBlock = serde_json::from_value(content.clone())?;
        self.encrypt_typed_payload_for_scope(
            scope,
            &content,
            original,
            "/payload/encrypted_content",
        )
    }

    pub fn encrypt_message_metadata_for_scope(
        &self,
        scope: &ScopeRef,
        metadata: &MessageMetadata,
        original: &arkret::Event,
    ) -> anyhow::Result<ArkretEncryptOutcome<MessageMetadata>> {
        self.encrypt_typed_payload_for_scope(
            scope,
            metadata,
            original,
            "/payload/encrypted_metadata",
        )
    }

    fn encrypt_typed_payload_for_scope<T>(
        &self,
        scope: &ScopeRef,
        plaintext_value: &T,
        original: &arkret::Event,
        content_path: &str,
    ) -> anyhow::Result<ArkretEncryptOutcome<T>>
    where
        T: MlsPayloadType + Serialize,
    {
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let realm_id = scope.effective_scope_key()?;
        self.require_creator_ready(scope)?;
        match scope {
            ScopeRef::Realm { realm_id: id }
                if state.sidecar_content_strategies.contains_key(id) => {}
            ScopeRef::Realm { .. } => {
                let Some(policy) = state.realm_policies.get(realm_id) else {
                    return Ok(ArkretEncryptOutcome::PlaintextAllowed);
                };
                if !policy.requires_e2ee() {
                    return Ok(ArkretEncryptOutcome::PlaintextAllowed);
                }
                policy.group_id_for_realm()?;
            }
            _ => {
                anyhow::bail!("Arkret reply encryption requires its native Realm or Sidecar scope")
            }
        }
        let group_id = scope.canonical_mls_group_id()?.to_string();
        let Some(record) = state.mls_group_states.get(&group_id).cloned() else {
            return Ok(ArkretEncryptOutcome::MissingRequiredGroupState {
                group_id,
                realm_id: realm_id.to_owned(),
            });
        };
        let mut group = ArkretMlsGroup::restore_from_state_record(&record)
            .map_err(|err| anyhow::anyhow!("restore Arkret MLS group: {err}"))?;
        anyhow::ensure!(
            group.scope() == scope,
            "Arkret encryption checkpoint belongs to another scope"
        );
        let group_state_ref = group_state_ref_for_epoch(&state, &group_id, record.epoch)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Arkret MLS group '{group_id}' epoch {} has no verified group_state_ref",
                    record.epoch
                )
            })?;
        let group_state_ref = EventId::new(group_state_ref).map_err(|error| {
            anyhow::anyhow!("invalid Arkret MLS group_state_ref for encryption: {error}")
        })?;
        anyhow::ensure!(
            &original.scope_ref == scope && original.actual_signer() == group.local_actor_id(),
            "content original differs from the active native sender or scope"
        );
        let (root_context, root_ref, backup_refs) =
            content_root_basis(&state, &group, original, &group_state_ref, group.epoch())?;
        let producer = group.local_content_endpoint()?;
        let protection = arkret_models_crypto::ContentProtection {
            root_refs: vec![root_ref.clone()],
            backup_refs,
            blob_refs: original
                .payload
                .get("blob_refs")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default(),
        };
        let plaintext = serde_json::to_vec(plaintext_value)?;
        let binding = super::content_material::salt_binding(
            original,
            content_path,
            T::MLS_CONTENT_TYPE,
            &plaintext,
            &root_context,
            &root_ref,
            &producer,
            &protection,
        )?;
        let intent_key = arkret::canonical::canonical_sha256(&(
            arkret_models_crypto::EventContentMaterial::outer_event_for(original)?,
            content_path,
        ))?;
        let salt = match state.content_salt_intents.get(&intent_key) {
            Some((existing, salt)) if existing == &binding => salt.clone(),
            _ => {
                let salt = arkret::crypto::content_history::fresh_content_key_salt()?;
                state
                    .content_salt_intents
                    .insert(intent_key, (binding, salt.clone()));
                self.save(&mut state)?;
                salt
            }
        };
        let context = arkret_models_crypto::ContentKdfContext {
            root_ref,
            purpose: arkret_models_crypto::ContentPurpose::EventBody,
            encryption_scheme: EncryptedPayloadScheme::EpochContentAead,
            encryption_algorithm: arkret_models_crypto::ContentEncryptionAlgorithm::Aes128Gcm,
            producer,
            content_key_salt: salt,
        }
        .resolve(root_context)?;
        let root = group.export_content_root(&context.root_context)?;
        let key = arkret::crypto::content_history::derive_content_key(&root, &context)?;
        let material = arkret_models_crypto::EventContentMaterial {
            key_commitment: arkret::crypto::content_history::content_key_commitment(
                &context, &key,
            )?,
            content_context: context,
            outer_event: arkret_models_crypto::EventContentMaterial::outer_event_for(original)?,
            protection,
        };
        let sender_domain = group
            .local_content_sender_domain()
            .map_err(|err| anyhow::anyhow!("resolve Arkret MLS sender domain: {err}"))?;
        let header = EventContentPreEncryptionHeader::reconstruct(
            "1.0",
            T::MLS_CONTENT_TYPE,
            EncryptedPayloadScheme::EpochContentAead,
            scope.clone(),
            original.kind.as_str(),
            record.epoch,
            group_state_ref.clone(),
            sender_domain,
            EventContentRoutingContext::None,
            material,
        )
        .map_err(|err| anyhow::anyhow!("build Arkret pre-encryption header: {err}"))?;
        let payload = group
            .encrypt_payload(header, &plaintext)
            .map_err(|err| anyhow::anyhow!("encrypt Arkret MLS payload: {err}"))?;
        let envelope = arkret::mls::encrypted_envelope_from_payload(&payload)
            .map_err(|err| anyhow::anyhow!("build Arkret encrypted envelope: {err}"))?;
        let envelope = MlsEncryptedPayload::<T>::new(envelope)
            .map_err(|err| anyhow::anyhow!("type Arkret MLS payload: {err}"))?;
        group
            .persist_state(&mut state)
            .map_err(|err| anyhow::anyhow!("persist Arkret MLS group: {err}"))?;
        state.bootstrap.insert(
            group.group_id().to_string(),
            ArkretBootstrapRecord {
                group_id: group.group_id().to_string(),
                required_epoch: group.epoch(),
                local_epoch: Some(group.epoch()),
                group_state_ref: Some(group_state_ref.to_string()),
                action: MlsRecoveryAction::UseLocalState,
                updated_at: arkret_canonical::Timestamp::now(),
            },
        );
        self.save(&mut state)?;
        Ok(ArkretEncryptOutcome::Encrypted(envelope))
    }

    fn update_cached_mls_key_package(
        &self,
        keypackage_ref_or_id: &str,
        update: impl FnOnce(&mut MlsKeyPackageRecord) -> anyhow::Result<()>,
    ) -> anyhow::Result<Option<MlsKeyPackageRecord>> {
        let _guard = self.acquire_mutation()?;
        let mut state = self.load()?;
        let Some(cache_key) =
            find_mls_key_package_cache_key(&state.mls_key_packages, keypackage_ref_or_id)
        else {
            return Ok(None);
        };
        let record = state
            .mls_key_packages
            .get_mut(&cache_key)
            .ok_or_else(|| anyhow::anyhow!("Arkret MLS KeyPackage cache key disappeared"))?;
        update(record)?;
        let updated = record.clone();
        self.save(&mut state)?;
        Ok(Some(updated))
    }
}

fn group_state_ref_for_epoch(
    state: &ArkretCryptoStateFile,
    group_id: &str,
    epoch: u64,
) -> Option<String> {
    state
        .bootstrap
        .get(group_id)
        .filter(|bootstrap| bootstrap.local_epoch == Some(epoch))
        .and_then(|bootstrap| bootstrap.group_state_ref.clone())
        .or_else(|| {
            state
                .mls_welcome_consume_bindings
                .values()
                .find(|binding| {
                    binding.mls_group_id == group_id
                        && binding.epoch == epoch
                        && binding.group_state_ref.is_some()
                })
                .and_then(|binding| binding.group_state_ref.clone())
        })
}

#[derive(Debug, Clone, PartialEq)]
pub enum ArkretDecryptOutcome {
    Decrypted(Value),
    MissingGroupState,
    UnsupportedScheme(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ArkretDecryptDetailedOutcome {
    Decrypted {
        content: Value,
        consume_bindings: Vec<ArkretMlsWelcomeConsumeBinding>,
    },
    MissingGroupState,
    UnsupportedScheme(String),
}

#[derive(Debug, PartialEq)]
pub enum ArkretEncryptOutcome<T: MlsPayloadType> {
    PlaintextAllowed,
    Encrypted(MlsEncryptedPayload<T>),
    MissingRequiredGroupState { realm_id: String, group_id: String },
}

fn agent_mls_endpoint(
    principal_id: &str,
    verification_method: &str,
    authorized_event_ref: &str,
) -> anyhow::Result<MlsEndpointIdentity> {
    MlsEndpointIdentity::agent_runtime(
        DidCoreId::new(principal_id.to_owned())
            .with_context(|| format!("invalid Arkret Agent DID '{principal_id}'"))?,
        arkret::DidUrl::new(verification_method.to_owned()).map_err(|error| {
            anyhow::anyhow!(
                "invalid Arkret Agent verification method '{verification_method}': {error}"
            )
        })?,
        EventId::new(authorized_event_ref.to_owned()).with_context(|| {
            format!("invalid Arkret Agent authorize Event id '{authorized_event_ref}'")
        })?,
    )
    .map_err(anyhow::Error::from)
}

fn new_mls_identity(
    actor_id: ActorId,
    endpoint: MlsEndpointIdentity,
    signing_seed: Option<[u8; 32]>,
) -> anyhow::Result<ArkretMlsIdentity> {
    use zeroize::Zeroize as _;

    let mut signing_seed =
        signing_seed.context("MLS requires the certified endpoint signing key")?;
    let signer = ArkretMlsSigner::from_ed25519_signing_key(ed25519_dalek::SigningKey::from_bytes(
        &signing_seed,
    ));
    signing_seed.zeroize();

    actor_id.validate()?;
    endpoint.validate()?;
    anyhow::ensure!(
        actor_id.signing_principal_id() == Some(endpoint.principal_id()),
        "MLS ActorId differs from its endpoint principal"
    );
    match endpoint {
        MlsEndpointIdentity::HumanDevice { device_id, .. } => {
            ArkretMlsIdentity::new_human_device(actor_id, device_id, signer)
        }
        MlsEndpointIdentity::AgentRuntime {
            verification_method,
            agent_key_authorize_event_id,
            ..
        } => ArkretMlsIdentity::new_agent(
            actor_id,
            verification_method,
            agent_key_authorize_event_id,
            signer,
        ),
    }
    .map_err(anyhow::Error::from)
}

#[cfg(test)]
fn codec_mls_identity(
    actor: ActorId,
    endpoint: MlsEndpointIdentity,
    seed: Option<[u8; 32]>,
) -> anyhow::Result<ArkretMlsIdentity> {
    match endpoint {
        MlsEndpointIdentity::AgentRuntime {
            verification_method,
            agent_key_authorize_event_id,
            ..
        } => Ok(ArkretMlsIdentity::new_test_agent(
            actor,
            verification_method,
            agent_key_authorize_event_id,
            ArkretMlsSigner::from_ed25519_signing_key(ed25519_dalek::SigningKey::from_bytes(
                &seed.unwrap_or_else(rand::random),
            )),
        )?),
        MlsEndpointIdentity::HumanDevice { device_id, .. } => {
            Ok(ArkretMlsIdentity::new_test_human_device(actor, device_id)?)
        }
    }
}

#[cfg(test)]
impl FileArkretCryptoStore {
    fn codec_endpoint(
        &self,
        account: &AccountId,
        key: &super::ArkretKeyRef,
        method: &str,
        authorization: &str,
    ) -> anyhow::Result<Self> {
        let id = codec_mls_identity(
            ActorId::account(account.clone()),
            agent_mls_endpoint(account.principal_id.as_str(), method, authorization)?,
            Some(super::signer::load_seed_array(key)?),
        )?;
        Ok(self.with_runtime_endpoint(
            id.endpoint_auth_bundle()
                .context("fixture omits user chain")?
                .clone(),
        ))
    }
    fn ensure_codec_package(
        &self,
        account: &AccountId,
        key: &super::ArkretKeyRef,
        method: &str,
        authorization: &str,
    ) -> anyhow::Result<MlsKeyPackageRecord> {
        self.codec_endpoint(account, key, method, authorization)?
            .ensure_agent_mls_key_package(account, key, method, authorization)
    }
    fn fresh_codec_packages(
        &self,
        account: &AccountId,
        count: usize,
        key: &super::ArkretKeyRef,
        method: &str,
        authorization: &str,
    ) -> anyhow::Result<Vec<MlsKeyPackageRecord>> {
        self.codec_endpoint(account, key, method, authorization)?
            .create_fresh_agent_mls_key_packages(account, count, key, method, authorization)
    }
}

#[cfg(test)]
fn test_account(principal_id: &str) -> AccountId {
    AccountId::new(
        DidCoreId::new(principal_id.to_owned()).expect("valid fixture principal"),
        DidCoreId::new("ak:did_core:web:station.example").expect("valid fixture station"),
    )
}

#[cfg(test)]
fn new_human_mls_identity(
    principal_id: DidCoreId,
    device_id: DeviceId,
) -> anyhow::Result<ArkretMlsIdentity> {
    codec_mls_identity(
        ActorId::account(test_account(principal_id.as_str())),
        MlsEndpointIdentity::human_device(principal_id, device_id),
        None,
    )
}

pub fn mls_key_package_record_from_claim(
    claim: &arkret::KeyPackageClaimRecord,
) -> anyhow::Result<MlsKeyPackageRecord> {
    arkret::mls_key_package_record_from_claim(claim).map_err(anyhow::Error::from)
}

#[must_use]
pub fn account_scope_id(channel_id: &str, account_id: &str) -> String {
    format!("account:{channel_id}:{account_id}")
}

#[must_use]
pub fn applet_scope_id(config_id: &str) -> String {
    format!("applet:{config_id}")
}

#[must_use]
pub fn extract_encrypted_payload_from_message_content(
    event: &arkret::Event,
) -> Option<super::ArkretEventContent> {
    let envelope = serde_json::from_value(event.payload.get("encrypted_content")?.clone()).ok()?;
    encrypted_payload_for_event(event, &envelope)
}

/// Extract the `encrypted_metadata` carrier of a message payload, if any.
///
/// The envelope shape is identical to `encrypted_content`
/// (`encrypted-envelope.schema.json`); only the payload plaintext differs —
/// `message_metadata` JSON instead of a content block. Decryption goes
/// through the same MLS group as the content carrier.
#[must_use]
pub fn extract_encrypted_metadata_payload_from_message_content(
    event: &arkret::Event,
) -> Option<super::ArkretEventContent> {
    let envelope = serde_json::from_value(event.payload.get("encrypted_metadata")?.clone()).ok()?;
    encrypted_payload_for_event(event, &envelope)
}

pub(crate) fn encrypted_payload_for_event(
    event: &arkret::Event,
    envelope: &arkret::EncryptedEnvelope,
) -> Option<super::ArkretEventContent> {
    event.producer_proof.as_ref()?;
    super::ArkretEventContent::from_original(event, envelope).ok()
}

fn retain_verified_sidecar_epoch(
    state: &mut ArkretCryptoStateFile,
    group: &ArkretMlsGroup,
    roster: &ArkretMlsRosterMaterial,
    accepted: &arkret::CommittedEventFullView,
) -> anyhow::Result<()> {
    use arkret::EventPayloadExt as _;
    let Some(origin) = roster.sidecar_origin.as_ref() else {
        anyhow::ensure!(
            !group
                .scope()
                .realm_id()
                .is_some_and(|id| state.sidecar_content_strategies.contains_key(id)),
            "private activation needs the admitted Sidecar creation"
        );
        return Ok(());
    };
    let context = arkret::verified_sidecar_root_context(
        &roster.pages,
        &roster.request,
        group.group_ciphersuite_canonical_id()?,
        origin,
    )?;
    anyhow::ensure!(
        context.effective_scope == *group.scope()
            && context.epoch == group.epoch()
            && context.group_state_ref == accepted.event.event_id
            && accepted.event.scope_ref == *group.scope()
    );
    let commit = accepted.event.as_mls_commit()?;
    let revision = commit.governance_binding().key_access_revision();
    let current = arkret::MlsGroupValue {
        effective_scope: context.effective_scope.clone(),
        genesis_event_ref: context.genesis_event_ref,
        cipher_suite: arkret::NonEmptyString::new(context.cipher_suite)
            .map_err(anyhow::Error::msg)?,
        current_mls_commit_event_ref: context.group_state_ref,
        epoch: context.epoch,
        current_key_access_revision: revision,
        covered_key_access_revision: revision,
        public_tree_ref: commit.ratchet_tree_ref().clone(),
    };
    let sidecar = group
        .scope()
        .realm_id()
        .context("verified group lacks Sidecar scope")?
        .clone();
    let strategy = (
        origin
            .actor_id
            .as_account_id()
            .context("Sidecar genesis lacks its owner")?
            .clone(),
        context.encryption_backup_strategy,
        context.backup_strategy_ref,
    );
    if let Some(prior) = state
        .sidecar_content_strategies
        .insert(sidecar, strategy.clone())
    {
        anyhow::ensure!(prior == strategy, "Sidecar activation strategy changed");
    }
    state
        .mls_station_currents
        .entry(group.group_id().to_string())
        .or_default()
        .insert(group.epoch(), current);
    Ok(())
}

fn content_strategy(
    state: &ArkretCryptoStateFile,
    scope: &ScopeRef,
) -> anyhow::Result<(arkret_wire::EncryptionBackupStrategy, EventId)> {
    match scope {
        ScopeRef::Realm { realm_id } => {
            let private = state.sidecar_content_strategies.get(realm_id);
            let shared = state.realm_content_strategies.get(realm_id);
            match (private, shared) {
                (Some((_, strategy, reference)), None) => Ok((*strategy, reference.clone())),
                (None, Some(strategy)) => Ok((*strategy, realm_id.event_id())),
                _ => anyhow::bail!("content requires one verified Realm protection choice"),
            }
        }
        _ => anyhow::bail!("content strategy needs an effective MLS scope"),
    }
}

fn accepted_content_root_context(
    state: &ArkretCryptoStateFile,
    group: &ArkretMlsGroup,
    original: &arkret::Event,
    reference: &EventId,
    epoch: u64,
) -> anyhow::Result<arkret_models_crypto::ContentRootContext> {
    let id = original.scope_ref.canonical_mls_group_id()?;
    let current = state
        .mls_station_currents
        .get(id.as_str())
        .and_then(|epochs| epochs.get(&epoch))
        .context("content is waiting for its accepted epoch coordinates")?;
    let (strategy, backup_strategy_ref) = content_strategy(state, &original.scope_ref)?;
    anyhow::ensure!(
        group.scope() == &original.scope_ref
            && current.effective_scope == original.scope_ref
            && current.epoch == epoch
            && current.current_mls_commit_event_ref == *reference,
        "content differs from its installed accepted epoch"
    );
    let context = arkret_models_crypto::ContentRootContext {
        effective_scope: original.scope_ref.clone(),
        genesis_event_ref: current.genesis_event_ref.clone(),
        epoch,
        group_state_ref: reference.clone(),
        cipher_suite: current.cipher_suite.as_str().to_owned(),
        encryption_backup_strategy: strategy,
        backup_strategy_ref,
    };
    context.validate()?;
    Ok(context)
}

fn content_root_basis(
    state: &ArkretCryptoStateFile,
    group: &ArkretMlsGroup,
    original: &arkret::Event,
    reference: &EventId,
    epoch: u64,
) -> anyhow::Result<(
    arkret_models_crypto::ContentRootContext,
    arkret::Hash,
    Vec<arkret::BackupId>,
)> {
    let id = original.scope_ref.canonical_mls_group_id()?;
    let current = state
        .mls_station_currents
        .get(id.as_str())
        .and_then(|epochs| epochs.get(&epoch))
        .context("content is waiting for its accepted epoch coordinates")?;
    anyhow::ensure!(
        group.scope() == &original.scope_ref && current.current_mls_commit_event_ref == *reference,
        "content differs from its installed accepted epoch"
    );
    // An owned Agent has no independent cold backup repository. In a shared
    // or direct Realm it commits its own epoch root without owner backup IDs.
    if original
        .scope_ref
        .realm_id()
        .is_some_and(|id| !state.sidecar_content_strategies.contains_key(id))
        && matches!(
            group.local_content_endpoint()?.endpoint,
            arkret_wire::EndpointId::AgentRuntime { .. }
        )
    {
        let context = accepted_content_root_context(state, group, original, reference, epoch)?;
        let root = group.export_content_root(&context)?;
        let root_ref = arkret::crypto::content_history::content_root_ref(&root, &context)?;
        return Ok((context, root_ref, vec![]));
    }
    if original
        .scope_ref
        .realm_id()
        .is_some_and(|id| state.sidecar_content_strategies.contains_key(id))
    {
        let context = accepted_content_root_context(state, group, original, reference, epoch)?;
        let root = group.export_content_root(&context)?;
        let root_ref = arkret::crypto::content_history::content_root_ref(&root, &context)?;
        let backup = state
            .sidecar_root_backups
            .get(&root_ref)
            .context("private epoch lacks current owner backup coverage")?;
        return Ok((context, root_ref, vec![backup.clone()]));
    }
    let mut selected = None;
    let mut backups = BTreeSet::new();
    for backup in state
        .content_backup_manifests
        .values()
        .filter(|b| b.actor_id == original.actor_id)
    {
        for item in &backup.contents {
            let (Some(context), Some(root_ref)) = (&item.root_context, &item.root_ref) else {
                continue;
            };
            if context.effective_scope != original.scope_ref
                || context.epoch != epoch
                || context.group_state_ref != *reference
                || context.genesis_event_ref != current.genesis_event_ref
            {
                continue;
            }
            let root = group.export_content_root(context)?;
            anyhow::ensure!(
                arkret::crypto::content_history::content_root_ref(&root, context)? == *root_ref,
                "native backup index differs from the actual epoch root"
            );
            if let Some((previous, previous_ref)) = &selected {
                anyhow::ensure!(
                    previous == context && previous_ref == root_ref,
                    "conflicting epoch root manifests"
                );
            }
            selected = Some((context.clone(), root_ref.clone()));
            backups.insert(backup.backup_id.clone());
        }
    }
    if let Some((context, root_ref)) = selected {
        return Ok((context, root_ref.into(), backups.into_iter().collect()));
    }
    // A private reply can reuse the exact authenticated backup references
    // of an admitted request at this epoch. The Station rechecks coverage.
    let context = accepted_content_root_context(state, group, original, reference, epoch)?;
    let root = group.export_content_root(&context)?;
    let root_ref = arkret::crypto::content_history::content_root_ref(&root, &context)?;
    for cached in state.accepted_decryptions.values() {
        let Some(material) = cached.authenticated_material.as_ref() else {
            continue;
        };
        if material.content_context.root_context != context
            || material.content_context.root_ref != root_ref
            || material.protection.root_refs != [root_ref.clone()]
            || material.protection.backup_refs.is_empty()
            || !material.protection.blob_refs.is_empty()
            || cached.accepted_ref.stream_ref
                != arkret::StreamRef::from_scope(&original.scope_ref, None)?
        {
            continue;
        }
        return Ok((context, root_ref, material.protection.backup_refs.clone()));
    }
    Err(sidecar_root::MissingRootBackup.into())
}

#[must_use]
pub fn message_content_has_encrypted_carrier(content: &BTreeMap<String, Value>) -> bool {
    content.get("encrypted_content").is_some()
}

fn enrich_mls_welcome_consume_binding(
    binding: &mut ArkretMlsWelcomeConsumeBinding,
    direct_bindings: &BTreeMap<String, ArkretDirectConversationWelcomeBinding>,
) {
    let Some(direct) = binding.realm_id.as_deref().and_then(|realm_id| {
        direct_bindings
            .values()
            .find(|candidate| candidate.realm_id == realm_id)
    }) else {
        return;
    };
    binding.realm_id = Some(direct.realm_id.clone());
    binding.strand_id = Some(direct.strand_id.clone());
}

fn restore_mls_identity(
    record: &ArkretMlsIdentityStateRecord,
) -> anyhow::Result<ArkretMlsIdentity> {
    ArkretMlsIdentity::restore_from_private_state(
        record.actor_id.clone(),
        record.endpoint.clone(),
        &record.private_state,
    )
    .map_err(|err| anyhow::anyhow!("restore Arkret MLS identity state: {err}"))
}

fn mls_identity_signature_public_key(identity: &ArkretMlsIdentity) -> anyhow::Result<Vec<u8>> {
    let snapshot = identity
        .export_private_state()
        .map_err(|err| anyhow::anyhow!("export Arkret MLS identity state: {err}"))?;
    let snapshot: Value =
        serde_json::from_slice(&snapshot).context("decode Arkret MLS identity state snapshot")?;
    let encoded = snapshot
        .get("signer_public_key")
        .and_then(Value::as_str)
        .context("Arkret MLS identity state is missing signer_public_key")?;
    URL_SAFE_NO_PAD
        .decode(encoded)
        .context("decode Arkret MLS signer public key")
}

fn mls_identity_key(actor_id: &ActorId, endpoint: &MlsEndpointIdentity) -> anyhow::Result<String> {
    Ok(arkret::canonical::canonical_json_string(&(
        actor_id, endpoint,
    ))?)
}

fn mls_fresh_key_package_cache_key(identity_key: &str, keypackage_id: &str) -> String {
    format!("{identity_key}#single_use#{keypackage_id}")
}

fn local_key_package_can_be_published(
    record: &MlsKeyPackageRecord,
    now: arkret_canonical::Timestamp,
) -> bool {
    !record.last_resort
        && record.state == MlsKeyPackageState::Published
        && record.expires_at.is_some_and(|expires_at| expires_at > now)
}

fn find_mls_key_package_cache_key(
    records: &BTreeMap<String, MlsKeyPackageRecord>,
    keypackage_ref_or_id: &str,
) -> Option<String> {
    records
        .iter()
        .find(|(_, record)| {
            record.keypackage_id == keypackage_ref_or_id
                || record.keypackage_ref.as_str() == keypackage_ref_or_id
        })
        .map(|(key, _)| key.clone())
}

fn extract_realm_crypto_policy(
    realm_id: &str,
    realm_value: &Value,
) -> Option<ArkretRealmCryptoPolicy> {
    if realm_value
        .pointer("/state_at_window_start/realm_metadata/purpose")
        .and_then(Value::as_str)
        .is_some_and(|purpose| purpose.eq_ignore_ascii_case("direct_conversation"))
    {
        return Some(ArkretRealmCryptoPolicy {
            realm_id: realm_id.to_owned(),
            content_encryption_floor: ArkretContentEncryptionFloor::E2eeRequired,
            encryption_profile: Some("mls_rfc9420".to_owned()),
            // The only valid group id is the SDK derivation of this Realm
            // scope; the projection does not need to restate it.
            mls_group_id: None,
            source: "account_subscribe_direct_conversation".to_owned(),
            updated_at: arkret_canonical::Timestamp::now(),
        });
    }
    let candidate = first_policy_candidate(realm_value)?;
    let floor = candidate
        .get("content_encryption_floor")
        .or_else(|| candidate.get("contentEncryptionFloor"))
        .and_then(Value::as_str)
        .and_then(parse_content_encryption_floor)?;
    let encryption_profile = candidate
        .get("encryption_profile")
        .or_else(|| candidate.get("encryptionProfile"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mls_group_id = candidate
        .get("mls_group_id")
        .or_else(|| candidate.get("mlsGroupId"))
        .or_else(|| candidate.get("group_id"))
        .or_else(|| candidate.get("groupId"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(ArkretRealmCryptoPolicy {
        realm_id: realm_id.to_owned(),
        content_encryption_floor: floor,
        encryption_profile,
        mls_group_id,
        source: "account_subscribe".to_owned(),
        updated_at: arkret_canonical::Timestamp::now(),
    })
}

fn first_policy_candidate(value: &Value) -> Option<&serde_json::Map<String, Value>> {
    let object = value.as_object()?;
    if object.contains_key("content_encryption_floor")
        || object.contains_key("contentEncryptionFloor")
    {
        return Some(object);
    }
    for path in [
        ["realm"].as_slice(),
        ["state", "realm"].as_slice(),
        ["summary", "realm"].as_slice(),
        ["timeline", "realm"].as_slice(),
    ] {
        let mut current = value;
        let mut path_exists = true;
        for segment in path {
            if let Some(next) = current.get(*segment) {
                current = next;
            } else {
                path_exists = false;
                break;
            }
        }
        if !path_exists {
            continue;
        }
        if let Some(object) = current.as_object()
            && (object.contains_key("content_encryption_floor")
                || object.contains_key("contentEncryptionFloor"))
        {
            return Some(object);
        }
    }
    None
}

fn parse_content_encryption_floor(value: &str) -> Option<ArkretContentEncryptionFloor> {
    match value.trim().to_ascii_lowercase().as_str() {
        "allow_plaintext" | "allow-plaintext" | "none" | "plaintext" => {
            Some(ArkretContentEncryptionFloor::AllowPlaintext)
        }
        "e2ee_required" | "e2ee-required" | "required" | "mls_required" | "mls-required" => {
            Some(ArkretContentEncryptionFloor::E2eeRequired)
        }
        _ => None,
    }
}

fn safe_file_stem(scope_id: &str) -> String {
    let mut out = String::with_capacity(scope_id.len());
    for ch in scope_id.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "default".to_owned()
    } else {
        out
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::LazyLock;

    use arkret::{EncryptedPayloadScheme, Hash, KeyPackageClaimRecord};
    use serde_json::json;

    use super::*;

    #[test]
    fn pairing_retries_reuse_only_their_own_recovery_recipient() {
        let home = tempfile::tempdir().unwrap();
        let vault = Arc::new(savfox_keyring_store::tests::MockKeyringStore::default());
        let recipient = |identity: &str, signer: u8| {
            FileArkretCryptoStore::new(home.path(), identity.to_owned())
                .with_keyring_store(vault.clone())
                .recovery_recipient(&[signer; 32])
                .unwrap()
        };
        let initial = recipient("first", 1);
        assert_eq!(recipient("first", 1), initial);
        assert_ne!(recipient("replacement", 2), initial);
        assert_ne!(recipient("first", 2), initial);
        let store = FileArkretCryptoStore::new(home.path(), "first".into())
            .with_keyring_store(vault.clone());
        store.delete_recovery_recipient().unwrap();
        assert_ne!(recipient("first", 1), initial);
    }

    fn fixture_event_id(seed: u8) -> EventId {
        EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [seed; 32])
    }

    static FIXTURE_REALM: LazyLock<RealmId> =
        LazyLock::new(|| RealmId::from_event_id(&fixture_event_id(0x01)));
    static FIXTURE_REALM_B: LazyLock<RealmId> =
        LazyLock::new(|| RealmId::from_event_id(&fixture_event_id(0x02)));
    static FIXTURE_CLAIM_REALM: LazyLock<RealmId> =
        LazyLock::new(|| RealmId::from_event_id(&fixture_event_id(0x03)));
    static FIXTURE_STRAND: LazyLock<arkret::StrandId> =
        LazyLock::new(|| arkret::StrandId::from_event_id(&fixture_event_id(0x04)));
    static FIXTURE_EVENT_1: LazyLock<EventId> = LazyLock::new(|| fixture_event_id(0x51));
    static FIXTURE_EVENT_2: LazyLock<EventId> = LazyLock::new(|| fixture_event_id(0x52));
    static FIXTURE_EVENT_6: LazyLock<EventId> = LazyLock::new(|| fixture_event_id(0x56));
    static FIXTURE_EVENT_9: LazyLock<EventId> = LazyLock::new(|| fixture_event_id(0x59));
    static FIXTURE_EVENT_13: LazyLock<EventId> = LazyLock::new(|| fixture_event_id(0x5d));
    static FIXTURE_EVENT_14: LazyLock<EventId> = LazyLock::new(|| fixture_event_id(0x5e));

    #[test]
    fn wrapping_cipher_retains_key_zeroization_on_drop() {
        fn assert_zeroizes_on_drop<T: zeroize::ZeroizeOnDrop>() {}
        assert_zeroizes_on_drop::<XChaCha20Poly1305>();
    }

    #[test]
    fn authenticated_roster_conflicts_survive_reopening_and_manifest_changes() {
        let home = tempfile::tempdir().unwrap();
        let open = || FileArkretCryptoStore::for_account(home.path(), "roster-conflict", "agent");
        let store = open();
        store.ensure_created().unwrap();
        let mut request = arkret::MlsMemberRosterAuthorityReadRequestBody {
            effective_scope: ScopeRef::Realm {
                realm_id: arkret::RealmId::from_event_id(&FIXTURE_EVENT_1),
            },
            target_commit_event_ref: FIXTURE_EVENT_13.clone(),
            target_epoch: 4,
            caller_actor_id: ActorId::account(test_account("ak:did_core:web:actor.example")),
            cursor: None,
        };
        store.require_roster_available(&request).unwrap();
        store.record_roster_conflict(&request).unwrap();
        request.target_commit_event_ref = FIXTURE_EVENT_14.clone();
        assert!(open().require_roster_available(&request).is_err());
        request.target_epoch = 3;
        open().require_roster_available(&request).unwrap();
    }

    #[test]
    fn crypto_state_is_wrapped_at_rest_and_rejects_stale_generation() {
        let home = tempfile::tempdir().expect("tempdir");
        let store = FileArkretCryptoStore::for_account(home.path(), "wrapped", "agent");
        store.ensure_created().expect("create wrapped state");

        let raw = std::fs::read_to_string(store.path()).expect("read wrapped file");
        assert!(raw.contains(WRAPPED_STATE_VERSION));
        assert!(!raw.contains("mls_store_json"));
        assert!(!raw.contains("private_state"));

        let mut stale = store.load().expect("load stale snapshot");
        let mut current = store.load().expect("load current snapshot");
        current.key_backup.restore_needed = true;
        store.save(&mut current).expect("advance generation");
        stale.key_backup.restore_needed = false;
        let error = store
            .save(&mut stale)
            .expect_err("stale generation must fail closed");
        assert!(error.is::<ArkretCryptoStorageFailure>());
        assert!(format!("{error:#}").contains("generation conflict"));
    }

    #[test]
    fn crypto_storage_marker_separates_corrupt_state_from_invalid_current_values() {
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::for_account(home.path(), "storage-errors", "agent");
        store.ensure_created().unwrap();
        let plaintext = serde_json::to_vec(&store.load().unwrap()).unwrap();
        for invalid in [b"invalid encrypted state JSON".to_vec(), plaintext] {
            std::fs::write(store.path(), &invalid).unwrap();
            let error = store.load().unwrap_err();
            assert!(error.is::<ArkretCryptoStorageFailure>());
            assert!(error.is::<serde_json::Error>());
            assert_eq!(std::fs::read(store.path()).unwrap(), invalid);
        }
        std::fs::remove_file(store.path()).unwrap();
        store.ensure_created().unwrap();
        let entry = CurrentState::Value {
            selector: arkret::CurrentSelector::RealmGenesis,
            revision: arkret::CurrentRevision {
                commit_id: arkret::StreamCommitId::from_digest([70; 32]),
                stream_position: 0,
            },
            value: serde_json::json!({}),
        };
        let error = store
            .record_verified_mls_current_entries(&FIXTURE_REALM, Some(&FIXTURE_REALM_B), &[entry])
            .unwrap_err();
        assert!(!error.is::<ArkretCryptoStorageFailure>());
    }

    #[test]
    fn accepted_station_pin_reopens_and_rejects_changed_identity_or_auth_without_overwrite() {
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::for_account(home.path(), "station-pin", "agent");
        let mut description = arkret::ServiceDescribe::development(
            arkret::Did::new("did:webvh:z6mkfixture:station.example").unwrap(),
            arkret::TrustDomainId::new("ak:trust_domain:station.example").unwrap(),
            arkret::ServiceKind::Station,
            vec![],
            vec![arkret::TransportBinding::HttpJson {
                base_url: "https://station.example/".into(),
                extension_profile_required: (),
            }],
        );
        description.authentication_metadata.account_authority = Some(arkret::AccountAuthority {
            origin: arkret::WebOrigin::new("https://auth.example").unwrap(),
            gate_account_base_url: "https://auth.example/_arkret/gate/account".into(),
            extra: Default::default(),
        });
        let pin = arkret::StationConnectionBinding::from_description(
            &url::Url::parse("https://station.example/").unwrap(),
            &description,
            false,
        )
        .unwrap();
        assert!(store.accepted_station_binding().is_err());
        store.accept_station_binding(&pin).unwrap();
        let reopen = FileArkretCryptoStore::for_account(home.path(), "station-pin", "agent");
        assert_eq!(reopen.accepted_station_binding().unwrap(), pin);
        let before = std::fs::read(reopen.path()).unwrap();
        for changed in [
            {
                let mut changed = pin.clone();
                changed.service_id = DidCoreId::new("ak:did_core:webvh:z6mkother").unwrap();
                changed
            },
            {
                let mut changed = pin.clone();
                changed.base_url = "https://other.example/".into();
                changed
            },
            {
                let mut changed = pin.clone();
                changed.trust_domain =
                    arkret::TrustDomainId::new("ak:trust_domain:other.example").unwrap();
                changed
            },
            {
                let mut changed = pin.clone();
                changed
                    .authentication_metadata
                    .account_authority
                    .as_mut()
                    .unwrap()
                    .origin = arkret::WebOrigin::new("https://other-auth.example").unwrap();
                changed
            },
        ] {
            assert!(reopen.accept_station_binding(&changed).is_err());
            assert_eq!(std::fs::read(reopen.path()).unwrap(), before);
            assert_eq!(reopen.accepted_station_binding().unwrap(), pin);
        }
        assert!(
            !String::from_utf8(before)
                .unwrap()
                .contains("station.example")
        );
        reopen.accept_station_binding(&pin).unwrap();
    }

    fn temp_home(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "savfox-arkret-crypto-{}-{}-{}",
            label,
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ))
    }

    fn direct_conversation_bound_payload(strand_id: &str) -> Value {
        json!({
            "pair_key": format!("sha256:{}", "aa".repeat(32)),
            "unordered_participant_ids": [
                {"kind": "account", "account_id": {
                    "principal_id": "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG",
                    "station_id": "ak:did_core:webvh:z6mkfixturestation"
                }},
                {"kind": "account", "account_id": {
                    "principal_id": "ak:did_core:webvh:z6mkfixturealice",
                    "station_id": "ak:did_core:webvh:z6mkfixturestation"
                }}
            ],
            "main_strand_id": strand_id,
            "founding_unit_digest": format!("sha256:{}", "bb".repeat(32)),
            "authorization_basis": {
                "kind": "accepted_contact",
                "event_refs": [
                    FIXTURE_EVENT_1.as_str(),
                    FIXTURE_EVENT_2.as_str()
                ]
            },
            "initial_exact_pair_group_state_event_id": FIXTURE_EVENT_6.as_str()
        })
    }

    // Host-projection fixture only: Garth owns signature/admission verification.
    // These tests exercise which outer object the host consumes, not that verifier.
    fn direct_projection_fixture(
        kind: arkret::EventKind,
        realm: &RealmId,
        payload: Value,
    ) -> garth::CommittedDelta {
        let at =
            arkret::canonical::normalize_timestamp_canonical(arkret_canonical::Timestamp::now());
        let actor = serde_json::from_value(
            direct_conversation_bound_payload(FIXTURE_STRAND.as_str())["unordered_participant_ids"]
                [0]
            .clone(),
        )
        .unwrap();
        let event = arkret_wire::test_support::raw_event_for_actor_at(
            kind.as_str(),
            ScopeRef::Realm {
                realm_id: realm.clone(),
            },
            actor,
            payload,
            at,
        )
        .unwrap();
        let commit = arkret::StreamCommit {
            commit_id: arkret::StreamCommitId::from_digest([3; 32]),

            stream_ref: arkret::StreamRef::Realm {
                realm_id: realm.clone(),
            },
            stream_position: 15,
            previous_commit_ref: Some(arkret::StreamCommitId::from_digest([2; 32])),
            event_ref: event.event_id.clone(),
            governance_generation: 0,
            authority_ref: arkret::StreamCommitAuthorityRef::GenesisOrChangeEvent(realm.event_id()),
            committed_at: at,
            producer_signer_fact_digest: None,
            signature: arkret::DetachedObjectSignature {
                verification_method: arkret::DidUrl::new("did:web:station.example#authority")
                    .unwrap(),
                created_at: at,
                signature: arkret::Base64UrlString::new(arkret::base64url_encode([0_u8; 64]))
                    .unwrap(),
            },
        };
        garth::CommittedDelta {
            view: arkret::CommittedEventView::Full(arkret::CommittedEventFullView {
                event,
                commit,
            }),
        }
    }

    #[test]
    fn nested_message_content_cannot_install_or_replace_a_direct_binding() {
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::for_account(home.path(), "nested-bound", "agent");
        store.ensure_created().unwrap();
        let bound = direct_projection_fixture(
            arkret::EventKind::DirectConversationBound,
            &FIXTURE_REALM_B,
            direct_conversation_bound_payload(FIXTURE_STRAND.as_str()),
        );
        for installed in [false, true] {
            if installed {
                assert_eq!(
                    store
                        .record_committed_direct_conversation_binding(&bound)
                        .unwrap(),
                    1
                );
            }
            let before = std::fs::read(store.path()).unwrap();
            for target in [&*FIXTURE_REALM_B, &*FIXTURE_REALM] {
                let payload = direct_conversation_bound_payload(FIXTURE_STRAND.as_str());
                for nested in [
                    payload.clone(),
                    json!({
                        "kind":"ak.direct_conversation.bound", "event_id":FIXTURE_EVENT_13.as_str(), "payload":payload,
                    }),
                ] {
                    let message = direct_projection_fixture(
                        arkret::EventKind::MessageCreate,
                        target,
                        json!({
                            "strand_id":FIXTURE_STRAND.as_str(),"track_name":"discussion",
                            "content":{"kind":"ak.content.text","body":"untrusted extra","extra_binding":nested},
                        }),
                    );
                    assert_eq!(
                        store
                            .record_committed_direct_conversation_binding(&message)
                            .unwrap(),
                        0
                    );
                    assert_eq!(std::fs::read(store.path()).unwrap(), before);
                }
            }
        }
        let reopened = FileArkretCryptoStore::for_account(home.path(), "nested-bound", "agent");
        assert_eq!(
            reopened
                .direct_conversation_binding_event_ref(FIXTURE_REALM_B.as_str())
                .unwrap(),
            Some(bound.commit().event_ref.clone())
        );
        let mut wrong_commit = bound;
        match &mut wrong_commit.view {
            arkret::CommittedEventView::Full(full) => {
                full.commit.event_ref = FIXTURE_EVENT_13.clone()
            }
            _ => unreachable!(),
        }
        let before = std::fs::read(store.path()).unwrap();
        assert!(
            store
                .record_committed_direct_conversation_binding(&wrong_commit)
                .is_err()
        );
        assert_eq!(std::fs::read(store.path()).unwrap(), before);
    }

    #[test]
    fn direct_binding_event_must_match_its_realm_scope() {
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::for_account(home.path(), "carrier", "agent");
        store.ensure_created().unwrap();
        let original = std::fs::read(store.path()).unwrap();
        let bound = direct_projection_fixture(
            arkret::EventKind::DirectConversationBound,
            &FIXTURE_REALM_B,
            direct_conversation_bound_payload(FIXTURE_STRAND.as_str()),
        );
        for wrong_scope in [false, true] {
            let mut delta = bound.clone();
            let arkret::CommittedEventView::Full(full) = &mut delta.view else {
                unreachable!();
            };
            if wrong_scope {
                full.event.scope_ref = ScopeRef::Realm {
                    realm_id: FIXTURE_REALM.clone(),
                };
            } else {
                full.commit.stream_ref = arkret::StreamRef::Realm {
                    realm_id: FIXTURE_REALM.clone(),
                };
            }
            assert!(
                store
                    .record_committed_direct_conversation_binding(&delta)
                    .is_err()
            );
            assert_eq!(std::fs::read(store.path()).unwrap(), original);
        }
    }

    #[test]
    fn replacement_runtime_restores_old_direct_binding_from_verified_current_cut() {
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::for_account(home.path(), "current", "new-runtime");
        let payload: DirectConversationBoundPayload =
            serde_json::from_value(direct_conversation_bound_payload(FIXTURE_STRAND.as_str()))
                .unwrap();
        let actor = payload.unordered_participant_ids[1].clone();
        let bound = direct_projection_fixture(
            arkret::EventKind::DirectConversationBound,
            &FIXTURE_REALM_B,
            serde_json::to_value(&payload).unwrap(),
        );
        let binding_ref = bound.commit().event_ref.clone();
        let current = arkret::DirectConversationBindingCurrentValue {
            binding_event_ref: binding_ref.clone(),
            binding: payload.clone(),
        };
        let entry = CurrentState::Value {
            selector: arkret::CurrentSelector::DirectConversationBinding {
                pair_key: payload.pair_key,
            },
            revision: arkret::CurrentRevision {
                commit_id: arkret::StreamCommitId::from_digest([3; 32]),
                stream_position: 15,
            },
            value: serde_json::to_value(current).unwrap(),
        };
        assert_eq!(
            store
                .record_verified_direct_conversation_current_entries(
                    &FIXTURE_REALM_B,
                    &actor,
                    std::slice::from_ref(&entry)
                )
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .direct_conversation_binding_event_ref(FIXTURE_REALM_B.as_str())
                .unwrap(),
            Some(binding_ref.clone())
        );
        let generation = store.load().unwrap().generation;
        let mut conflicting = entry.clone();
        let CurrentState::Value { value, .. } = &mut conflicting;
        value["binding_event_id"] = json!(FIXTURE_EVENT_1.as_str());
        assert!(
            store
                .record_verified_direct_conversation_current_entries(
                    &FIXTURE_REALM_B,
                    &actor,
                    &[conflicting],
                )
                .is_err(),
            "a second Event cannot replace the immutable binding reference"
        );
        assert_eq!(store.load().unwrap().generation, generation);
        store
            .record_verified_direct_conversation_current_entries(
                &FIXTURE_REALM_B,
                &actor,
                std::slice::from_ref(&entry),
            )
            .unwrap();
        assert_eq!(store.load().unwrap().generation, generation);
        for replace_event in [true, false] {
            let mut changed = entry.clone();
            let CurrentState::Value { value, .. } = &mut changed;
            if replace_event {
                value["binding_event_id"] = serde_json::json!(FIXTURE_EVENT_13.as_str());
            } else {
                value["binding"]["initial_exact_pair_group_state_event_id"] =
                    serde_json::json!(FIXTURE_EVENT_13.as_str());
            }
            assert!(
                store
                    .record_verified_direct_conversation_current_entries(
                        &FIXTURE_REALM_B,
                        &actor,
                        &[changed],
                    )
                    .is_err()
            );
            assert_eq!(store.load().unwrap().generation, generation);
        }
        assert_eq!(
            store
                .record_committed_direct_conversation_binding(&bound)
                .unwrap(),
            1
        );
        let reopened = FileArkretCryptoStore::for_account(home.path(), "current", "new-runtime");
        assert_eq!(reopened.load().unwrap().generation, generation);
        assert_eq!(
            reopened
                .direct_conversation_binding_event_ref(FIXTURE_REALM_B.as_str())
                .unwrap(),
            Some(binding_ref.clone()),
        );
        assert!(
            store
                .record_verified_direct_conversation_current_entries(
                    &FIXTURE_REALM,
                    &actor,
                    std::slice::from_ref(&entry)
                )
                .is_err()
        );
        let outsider = ActorId::account(test_account("ak:did_core:web:other.example"));
        assert!(
            store
                .record_verified_direct_conversation_current_entries(
                    &FIXTURE_REALM_B,
                    &outsider,
                    std::slice::from_ref(&entry)
                )
                .is_err()
        );
        let mut replacement = entry.clone();
        let CurrentState::Value { value, .. } = &mut replacement;
        value["binding_event_id"] = serde_json::to_value(FIXTURE_EVENT_13.clone()).unwrap();
        assert!(
            store
                .record_verified_direct_conversation_current_entries(
                    &FIXTURE_REALM_B,
                    &actor,
                    &[replacement]
                )
                .is_err()
        );
        let reopened = FileArkretCryptoStore::for_account(home.path(), "current", "new-runtime");
        assert_eq!(
            reopened
                .direct_conversation_binding_event_ref(FIXTURE_REALM_B.as_str())
                .unwrap(),
            Some(binding_ref)
        );
        assert_eq!(reopened.load().unwrap().generation, generation);
        let mut wrong_pair = entry;
        let CurrentState::Value { selector, .. } = &mut wrong_pair;
        *selector = arkret::CurrentSelector::DirectConversationBinding {
            pair_key: Hash::new(format!("sha256:{}", "cc".repeat(32))).unwrap(),
        };
        assert!(
            store
                .record_verified_direct_conversation_current_entries(
                    &FIXTURE_REALM_B,
                    &actor,
                    &[wrong_pair]
                )
                .is_err()
        );
        assert_eq!(store.load().unwrap().generation, generation);
    }

    #[test]
    fn direct_conversation_binding_enriches_pending_welcome_consume_in_either_order() {
        let home = temp_home("direct-welcome-binding-order");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "agent");
        let realm_id = FIXTURE_REALM_B.as_str();
        let strand_id = FIXTURE_STRAND.as_str();
        let group_id = "AZZBmwAAAACAAAAAAAAAAQ";
        let welcome_ref = FIXTURE_EVENT_13.as_str();
        let pending = ArkretMlsWelcomeConsumeBinding {
            keypackage_ref: "ak:mls:keypackage:pending".to_owned(),
            claim_id: "ak:keypackage_claim:01904100-0000-7000-8000-000000000001".to_owned(),
            welcome_ref: Some(welcome_ref.to_owned()),
            realm_id: Some(realm_id.to_owned()),
            strand_id: None,
            mls_group_id: group_id.to_owned(),
            epoch: 1,
            group_state_ref: None,
            recipient_durable_receipt: None,
            verified_leaf_bindings: Vec::new(),
        };
        let mut state = store.load().expect("state should load");
        state
            .mls_welcome_consume_bindings
            .insert(pending.cache_key(), pending.clone());
        store
            .save(&mut state)
            .expect("pending binding should persist");

        let bound = direct_conversation_bound_payload(strand_id);
        let committed = direct_projection_fixture(
            arkret::EventKind::DirectConversationBound,
            &FIXTURE_REALM_B,
            bound,
        );
        let binding_event_ref = committed.commit().event_ref.as_str();
        assert_eq!(
            store
                .record_committed_direct_conversation_binding(&committed)
                .expect("typed Direct Conversation binding should persist"),
            1
        );
        assert_eq!(
            store
                .direct_conversation_binding_event_ref(realm_id)
                .expect("binding lookup should succeed")
                .as_ref()
                .map(EventId::as_str),
            Some(binding_event_ref)
        );
        let state = store.load().expect("enriched state should load");
        let enriched = state
            .mls_welcome_consume_bindings
            .get(&pending.cache_key())
            .expect("pending consume should remain queued");
        assert_eq!(enriched.strand_id.as_deref(), Some(strand_id));

        let mut later = ArkretMlsWelcomeConsumeBinding {
            keypackage_ref: "ak:mls:keypackage:later".to_owned(),
            claim_id: "ak:keypackage_claim:01904100-0000-7000-8000-000000000002".to_owned(),
            welcome_ref: None,
            realm_id: Some(realm_id.to_owned()),
            strand_id: None,
            mls_group_id: group_id.to_owned(),
            epoch: 1,
            group_state_ref: None,
            recipient_durable_receipt: None,
            verified_leaf_bindings: Vec::new(),
        };
        enrich_mls_welcome_consume_binding(&mut later, &state.direct_conversation_welcome_bindings);
        assert_eq!(later.realm_id.as_deref(), Some(realm_id));
        assert_eq!(later.strand_id.as_deref(), Some(strand_id));
        // The binding endorses coordinates only, so it can no longer name the
        // Welcome Event a consume is still missing.
        assert_eq!(later.welcome_ref, None);

        // A missing Realm never borrows an unrelated stored binding.
        let mut orphan = ArkretMlsWelcomeConsumeBinding {
            keypackage_ref: "ak:mls:keypackage:orphan".to_owned(),
            claim_id: "ak:keypackage_claim:01904100-0000-7000-8000-000000000003".to_owned(),
            welcome_ref: None,
            realm_id: None,
            strand_id: None,
            mls_group_id: group_id.to_owned(),
            epoch: 1,
            group_state_ref: None,
            recipient_durable_receipt: None,
            verified_leaf_bindings: Vec::new(),
        };
        enrich_mls_welcome_consume_binding(
            &mut orphan,
            &state.direct_conversation_welcome_bindings,
        );
        assert_eq!(orphan.realm_id, None);
        assert_eq!(orphan.strand_id, None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn agent_mls_cache_binds_station_and_authorization_and_restore_rejects_tampering() {
        let home = temp_home("agent-mls-full-actor");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "agent");
        let account =
            test_account("ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG");
        let other_station = AccountId::new(
            account.principal_id.clone(),
            DidCoreId::new("ak:did_core:web:other-station.example").unwrap(),
        );
        let key_ref = ArkretKeyRef::InlineSeedBase64 {
            value: base64::engine::general_purpose::STANDARD_NO_PAD.encode([42; 32]),
        };
        let method = "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1";
        let authorization = EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [73; 32]);
        let later_authorization =
            EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [74; 32]);
        let first = store
            .ensure_codec_package(&account, &key_ref, method, authorization.as_str())
            .unwrap();
        let other = store
            .ensure_codec_package(&other_station, &key_ref, method, authorization.as_str())
            .unwrap();
        let later = store
            .ensure_codec_package(&account, &key_ref, method, later_authorization.as_str())
            .unwrap();
        assert_eq!(first.actor_id, ActorId::account(account.clone()));
        assert_eq!(other.actor_id, ActorId::account(other_station.clone()));
        assert_ne!(first.keypackage_ref, other.keypackage_ref);
        assert_ne!(first.keypackage_ref, later.keypackage_ref);
        let state = store.load().unwrap();
        assert_eq!(state.mls_identities.len(), 3);
        let first_endpoint = agent_mls_endpoint(
            account.principal_id.as_str(),
            method,
            authorization.as_str(),
        )
        .unwrap();
        let record = state
            .mls_identities
            .get(&mls_identity_key(&first.actor_id, &first_endpoint).unwrap())
            .unwrap();
        let identity = restore_mls_identity(record).unwrap();
        let group = identity
            .create_group(&ScopeRef::Realm {
                realm_id: RealmId::from_event_id(&authorization),
            })
            .unwrap();
        let leaves = group.active_author_leaves();
        let arkret::AuthorLeafCredential::Basic { identity } = &leaves[0].credential else {
            panic!("BasicCredential required")
        };
        assert_eq!(
            identity,
            &arkret::canonical::canonical_json_bytes(&first.actor_id).unwrap()
        );
        let mut tampered = record.clone();
        tampered.actor_id = ActorId::account(other_station);
        assert!(restore_mls_identity(&tampered).is_err());
        tampered = record.clone();
        tampered.endpoint = agent_mls_endpoint(
            account.principal_id.as_str(),
            method,
            later_authorization.as_str(),
        )
        .unwrap();
        assert!(restore_mls_identity(&tampered).is_err());
        let wire = serde_json::to_value(record).unwrap();
        assert!(wire.get("device_id").is_none());
        assert!(wire.get("principal_id").is_none());
        assert!(wire.get("last_resort_key_package").is_none());
    }

    #[test]
    fn agent_mls_identity_reuses_authorized_runtime_key() {
        let home = temp_home("agent-runtime-mls-key");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "agent");
        let seed = [9_u8; 32];
        let key_ref = crate::arkret::ArkretKeyRef::InlineSeedBase64 {
            value: base64::engine::general_purpose::STANDARD_NO_PAD.encode(seed),
        };
        let principal = "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG";
        let verification_method =
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1";
        let authorized_event_ref = "ak:event:ARELvWOpF6BRrks3DlbQy-9XIE6aAQQumDQp7fA4ApeM";
        let first = store
            .ensure_codec_package(
                &test_account(principal),
                &key_ref,
                verification_method,
                authorized_event_ref,
            )
            .unwrap();
        let expected_endpoint =
            agent_mls_endpoint(principal, verification_method, authorized_event_ref).unwrap();
        assert_eq!(first.endpoint, expected_endpoint);
        assert_eq!(
            store
                .mls_key_package_maintenance_deficit(&first.endpoint, 8)
                .unwrap(),
            7
        );

        let rotated_seed = [10_u8; 32];
        let rotated_key_ref = crate::arkret::ArkretKeyRef::InlineSeedBase64 {
            value: base64::engine::general_purpose::STANDARD_NO_PAD.encode(rotated_seed),
        };
        let changed = store
            .ensure_codec_package(
                &test_account(principal),
                &rotated_key_ref,
                verification_method,
                authorized_event_ref,
            )
            .unwrap_err();
        assert!(changed.to_string().contains("MLS authority changed"));

        let state = store.load().unwrap();
        let identity = restore_mls_identity(state.mls_identities.values().next().unwrap()).unwrap();
        assert_eq!(identity.endpoint_identity(), expected_endpoint);
        let expected = ed25519_dalek::SigningKey::from_bytes(&seed)
            .verifying_key()
            .to_bytes();
        assert_eq!(
            mls_identity_signature_public_key(&identity).unwrap(),
            expected
        );

        drop(store);
        let reopened = FileArkretCryptoStore::for_account(&home, "c1", "agent");
        let after_restart = reopened
            .ensure_codec_package(
                &test_account(principal),
                &key_ref,
                verification_method,
                authorized_event_ref,
            )
            .unwrap();
        assert_eq!(after_restart.keypackage_ref, first.keypackage_ref);
        assert_eq!(after_restart.endpoint, expected_endpoint);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn agent_keypackage_rejects_mismatched_authorization_binding() {
        let home = temp_home("agent-runtime-authorization-binding");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "agent");
        let seed = [12_u8; 32];
        let key_ref = crate::arkret::ArkretKeyRef::InlineSeedBase64 {
            value: base64::engine::general_purpose::STANDARD_NO_PAD.encode(seed),
        };
        let principal = "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG";
        let verification_method =
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1";
        let authorized_event_ref = "ak:event:ARELvWOpF6BRrks3DlbQy-9XIE6aAQQumDQp7fA4ApeM";
        store
            .ensure_codec_package(
                &test_account(principal),
                &key_ref,
                verification_method,
                authorized_event_ref,
            )
            .unwrap();

        let wrong_method = "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-2";
        let method_error = store
            .fresh_codec_packages(
                &test_account(principal),
                1,
                &key_ref,
                wrong_method,
                authorized_event_ref,
            )
            .unwrap_err();
        assert!(
            method_error
                .to_string()
                .contains("identity must be initialized before pool replenishment")
        );

        let wrong_authorization = store
            .fresh_codec_packages(
                &test_account(principal),
                1,
                &key_ref,
                verification_method,
                "ak:event:AZL87nwhLc8pnnvIhrfEQSfNkZvdPzaV3rFGVoJCQWW6",
            )
            .unwrap_err();
        assert!(
            wrong_authorization
                .to_string()
                .contains("identity must be initialized before pool replenishment")
        );

        let wrong_principal = "ak:did_core:web:other-agent.example";
        let wrong_principal_method = "did:web:other-agent.example#runtime-1";
        let principal_error = store
            .fresh_codec_packages(
                &test_account(wrong_principal),
                1,
                &key_ref,
                wrong_principal_method,
                authorized_event_ref,
            )
            .unwrap_err();
        assert!(
            principal_error
                .to_string()
                .contains("must be initialized before pool replenishment")
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn reopen_retains_expired_private_keys_but_never_republishes_them() {
        let home = temp_home("expired-keypackage-pool");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "agent");
        let seed = [11_u8; 32];
        let key_ref = crate::arkret::ArkretKeyRef::InlineSeedBase64 {
            value: base64::engine::general_purpose::STANDARD_NO_PAD.encode(seed),
        };
        let principal = "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG";
        let verification_method =
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1";
        let authorized_event_ref = "ak:event:ARELvWOpF6BRrks3DlbQy-9XIE6aAQQumDQp7fA4ApeM";
        let initial = store
            .ensure_codec_package(
                &test_account(principal),
                &key_ref,
                verification_method,
                authorized_event_ref,
            )
            .unwrap();
        let mut state = store.load().unwrap();
        let old = state.mls_key_packages.values_mut().next().unwrap();
        old.expires_at = Some(arkret_canonical::Timestamp::now());
        store.save(&mut state).unwrap();
        let reopened = FileArkretCryptoStore::for_account(&home, "c1", "agent");
        assert_eq!(
            reopened
                .mls_key_package_maintenance_deficit(&initial.endpoint, 1)
                .unwrap(),
            1
        );
        assert!(
            reopened
                .pending_key_package_uploads(&initial.endpoint)
                .unwrap()
                .is_empty()
        );
        let replacement = reopened
            .ensure_codec_package(
                &test_account(principal),
                &key_ref,
                verification_method,
                authorized_event_ref,
            )
            .unwrap();
        assert_ne!(replacement.keypackage_ref, initial.keypackage_ref);
        let pending = reopened
            .pending_key_package_uploads(&initial.endpoint)
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].keypackage_ref, replacement.keypackage_ref);
        assert_eq!(reopened.load().unwrap().mls_key_packages.len(), 2);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn agent_keypackage_replenishment_keeps_distinct_private_material() {
        let home = temp_home("agent-keypackage-pool");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "agent");
        let seed = [11_u8; 32];
        let key_ref = crate::arkret::ArkretKeyRef::InlineSeedBase64 {
            value: base64::engine::general_purpose::STANDARD_NO_PAD.encode(seed),
        };
        let principal = "ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG";
        let verification_method =
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1";
        let authorized_event_ref = "ak:event:ARELvWOpF6BRrks3DlbQy-9XIE6aAQQumDQp7fA4ApeM";
        let initial = store
            .ensure_codec_package(
                &test_account(principal),
                &key_ref,
                verification_method,
                authorized_event_ref,
            )
            .unwrap();
        let fresh = store
            .fresh_codec_packages(
                &test_account(principal),
                8,
                &key_ref,
                verification_method,
                authorized_event_ref,
            )
            .unwrap();

        assert_eq!(fresh.len(), 8);
        assert!(fresh.iter().all(|record| {
            !record.last_resort && record.state == MlsKeyPackageState::Published
        }));
        let mut refs = fresh
            .iter()
            .map(|record| record.keypackage_ref.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        refs.insert(initial.keypackage_ref.as_str());
        assert_eq!(refs.len(), 9);

        // Losing the upload response must retry the same bytes after restart.
        let pending = store
            .pending_key_package_uploads(&initial.endpoint)
            .unwrap();
        assert_eq!(pending.len(), 9);
        let accepted = pending
            .iter()
            .map(|record| record.keypackage_ref.to_string())
            .collect::<Vec<_>>();
        let reopened = FileArkretCryptoStore::for_account(&home, "c1", "agent");
        assert_eq!(
            reopened
                .pending_key_package_uploads(&initial.endpoint)
                .unwrap()
                .len(),
            9
        );
        let partial = arkret::KeyPackagesUploadResponseBody {
            accepted_count: 8,
            keypackage_refs: accepted[..8].to_vec(),
            rejections: Default::default(),
        };
        // A response from another batch must leave even the matching prefix pending.
        assert!(
            reopened
                .confirm_key_package_uploads(&pending[1..], &partial)
                .is_err()
        );
        assert_eq!(
            store
                .pending_key_package_uploads(&initial.endpoint)
                .unwrap()
                .len(),
            9
        );
        reopened
            .confirm_key_package_uploads(&pending, &partial)
            .unwrap();
        assert_eq!(
            reopened
                .pending_key_package_uploads(&initial.endpoint)
                .unwrap()
                .len(),
            1
        );
        reopened
            .confirm_key_package_uploads(
                &pending[8..],
                &arkret::KeyPackagesUploadResponseBody {
                    accepted_count: 1,
                    keypackage_refs: Vec::new(),
                    rejections: Default::default(),
                },
            )
            .unwrap();
        assert!(
            store
                .pending_key_package_uploads(&initial.endpoint)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .mls_key_package_maintenance_deficit(&initial.endpoint, 8)
                .unwrap(),
            0
        );

        let state = store.load().unwrap();
        assert_eq!(state.mls_key_packages.len(), 9);
        let identity = restore_mls_identity(state.mls_identities.values().next().unwrap()).unwrap();
        let expected = ed25519_dalek::SigningKey::from_bytes(&seed)
            .verifying_key()
            .to_bytes();
        assert_eq!(
            mls_identity_signature_public_key(&identity).unwrap(),
            expected
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    fn encrypted_payload() -> EncryptedPayload {
        let actor = ActorId::account(test_account("ak:did_core:web:alice.example"));
        let endpoint = MlsEndpointIdentity::HumanDevice {
            principal_id: actor.as_account_id().unwrap().principal_id.clone(),
            device_id: DeviceId::new("ak:device:01904100-0000-7000-8000-000000000003").unwrap(),
        };
        let mut group = codec_mls_identity(actor.clone(), endpoint, Some([13; 32]))
            .unwrap()
            .create_group(&ScopeRef::Realm {
                realm_id: FIXTURE_REALM.clone(),
            })
            .unwrap();
        group
            .install_local_creator_binding(actor, Some(FIXTURE_EVENT_1.clone()))
            .unwrap();
        let material = crate::arkret::crypto_fixture::local_material(
            &group,
            "ak.message.create",
            &FIXTURE_EVENT_2,
        )
        .unwrap();
        let header = EventContentPreEncryptionHeader::reconstruct(
            "1.0",
            "application/vnd.arkret.content+json",
            EncryptedPayloadScheme::EpochContentAead,
            group.scope().clone(),
            "ak.message.create",
            group.epoch(),
            FIXTURE_EVENT_2.clone(),
            group.local_content_sender_domain().unwrap(),
            EventContentRoutingContext::None,
            material,
        )
        .unwrap();
        group
            .encrypt_payload(header, br#"{"kind":"ak.content.text","body":"carrier"}"#)
            .unwrap()
    }

    #[test]
    fn state_file_persists_unable_to_decrypt() {
        let home = temp_home("utd");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "a1");
        store.ensure_created().expect("create");
        store
            .record_unable_to_decrypt(
                FIXTURE_EVENT_1.as_str(),
                FIXTURE_REALM.as_str(),
                "ak:did_core:webvh:z6mkfixturealice",
                crate::arkret::crypto_fixture::candidate(&encrypted_payload()),
                UnableToDecryptReason::NoSession,
            )
            .expect("record");
        let state = store.load().expect("load");
        assert_eq!(state.unable_to_decrypt.len(), 1);
        let wire = serde_json::to_value(&state).unwrap();
        assert!(wire.get("binding").is_none());
        let reopened = FileArkretCryptoStore::for_account(&home, "c1", "a1");
        let retained = reopened.load().unwrap();
        assert_eq!(retained.unable_to_decrypt, state.unable_to_decrypt);
        let mut obsolete = wire;
        obsolete["binding"] = serde_json::json!({"device_keys": {}});
        assert!(serde_json::from_value::<ArkretCryptoStateFile>(obsolete).is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn extracts_encrypted_payload_carriers() {
        let payload = encrypted_payload();
        let envelope = arkret::mls::encrypted_envelope_from_payload(&payload).expect("envelope");
        let content = BTreeMap::from([(
            "encrypted_content".to_owned(),
            serde_json::to_value(&envelope).expect("envelope should serialize"),
        )]);
        assert!(message_content_has_encrypted_carrier(&content));
        let parsed = arkret::mls::encrypted_envelope_to_payload_with_verified_header(
            &envelope,
            payload.pre_encryption_header.clone(),
        )
        .expect("payload");
        assert_eq!(parsed.group_id, payload.group_id);
    }

    #[test]
    fn signed_original_requires_explicit_root_and_binds_delegation_and_station() {
        let device = DeviceId::new("ak:device:01904100-0000-7000-8000-000000000006").unwrap();
        let station = DidCoreId::new("ak:did_core:web:station.example").unwrap();
        let owner = human_originals(&station, device.clone());
        let actor = ActorId::account(owner.account.clone());
        let identity = ArkretMlsIdentity::new_human_device(
            actor.clone(),
            device,
            ArkretMlsSigner::from_ed25519_signing_key(owner.device_signing_key.clone()),
        )
        .unwrap()
        .with_endpoint_auth_bundle(owner.endpoint_auth_bundle.clone())
        .unwrap();
        let mut group = identity
            .create_group(&ScopeRef::Realm {
                realm_id: FIXTURE_REALM.clone(),
            })
            .unwrap();
        group
            .install_local_creator_binding(actor.clone(), Some(FIXTURE_EVENT_1.clone()))
            .unwrap();
        let material = crate::arkret::crypto_fixture::local_material(
            &group,
            "ak.message.create",
            &FIXTURE_EVENT_1,
        )
        .unwrap();
        let mut original = crate::arkret::crypto_fixture::original(group.scope(), &actor);
        let header = EventContentPreEncryptionHeader::reconstruct(
            "1.0",
            ContentBlock::MLS_CONTENT_TYPE,
            EncryptedPayloadScheme::EpochContentAead,
            group.scope().clone(),
            "ak.message.create",
            group.epoch(),
            FIXTURE_EVENT_1.clone(),
            group.local_content_sender_domain().unwrap(),
            EventContentRoutingContext::None,
            material.clone(),
        )
        .unwrap();
        let encrypted = group
            .encrypt_payload(
                header.clone(),
                br#"{"kind":"ak.content.text","body":"hello"}"#,
            )
            .unwrap();
        original.payload.insert(
            "encrypted_content".into(),
            serde_json::to_value(encrypted.to_envelope().unwrap()).unwrap(),
        );
        let mut authored = arkret::AuthoredEvent::finalize_with_digest_suite(
            original,
            arkret::canonical::DigestSuite::Sha256,
        )
        .unwrap();
        let (did, _) = owner
            .device_verification_method
            .as_str()
            .split_once('#')
            .unwrap();
        let signer = arkret::Ed25519PayloadSigner::from_did_key_seed(
            owner.device_signing_key.to_bytes(),
            arkret::Did::new(did.to_owned()).unwrap(),
            owner.device_verification_method,
        );
        arkret_signatures::sign_event(&mut authored, &signer, Default::default()).unwrap();
        let parsed = extract_encrypted_payload_from_message_content(authored.event()).unwrap();
        let rebuilt = parsed.resolve(material.clone()).unwrap();
        assert_eq!(rebuilt.pre_encryption_header, header);
        assert!(group.decrypt_payload(&rebuilt).is_ok());
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::for_account(home.path(), "content", "reader");
        let mut state = store.load().unwrap();
        group.persist_state(&mut state).unwrap();
        let context = &material.content_context.root_context;
        let current = arkret::MlsGroupValue {
            effective_scope: context.effective_scope.clone(),
            genesis_event_ref: context.genesis_event_ref.clone(),
            cipher_suite: arkret::NonEmptyString::new(context.cipher_suite.clone()).unwrap(),
            current_mls_commit_event_ref: context.group_state_ref.clone(),
            epoch: context.epoch,
            current_key_access_revision: 0,
            covered_key_access_revision: 0,
            public_tree_ref: arkret::BlobRef::from_bytes(b"public tree"),
        };
        state
            .mls_station_currents
            .entry(group.group_id().to_string())
            .or_default()
            .insert(current.epoch, current);
        state
            .realm_content_strategies
            .insert(FIXTURE_REALM.clone(), context.encryption_backup_strategy);
        assert!(state.content_backup_manifests.is_empty());
        store.save(&mut state).unwrap();
        assert_eq!(
            store
                .resolve_event_content(&parsed)
                .unwrap()
                .pre_encryption_header,
            header
        );
        let reference = CommittedEventRef {
            event_id: authored.event().event_id.clone(),
            commit_id: arkret::StreamCommitId::from_digest([97; 32]),
            stream_ref: arkret::StreamRef::from_scope(group.scope(), None).unwrap(),
            stream_position: 1,
        };
        // Structural Commit coordinates are fixture inputs, not a Station
        // acceptance claim. Exercise the real AEAD and sealed cache boundary.
        store
            .try_decrypt_native_shared_reply(&reference, &rebuilt)
            .unwrap();
        let reopened = FileArkretCryptoStore::for_account(home.path(), "content", "reader");
        let state = reopened.load().unwrap();
        assert!(state.content_backup_manifests.is_empty());
        let (root_context, root_ref, backups) = content_root_basis(
            &state,
            &group,
            authored.event(),
            &FIXTURE_EVENT_1,
            group.epoch(),
        )
        .unwrap();
        assert_eq!(root_context, material.content_context.root_context);
        assert_eq!(root_ref, material.content_context.root_ref);
        assert_eq!(backups, material.protection.backup_refs);
        let mut missing = state.clone();
        missing.accepted_decryptions.clear();
        assert!(
            content_root_basis(
                &missing,
                &group,
                authored.event(),
                &FIXTURE_EVENT_1,
                group.epoch()
            )
            .is_err()
        );
        let mut wrong_root = state.clone();
        for cached in wrong_root.accepted_decryptions.values_mut() {
            cached
                .authenticated_material
                .as_mut()
                .unwrap()
                .content_context
                .root_context
                .epoch += 1;
        }
        assert!(
            content_root_basis(
                &wrong_root,
                &group,
                authored.event(),
                &FIXTURE_EVENT_1,
                group.epoch()
            )
            .is_err()
        );
        let mut attachment = state.clone();
        for cached in attachment.accepted_decryptions.values_mut() {
            cached
                .authenticated_material
                .as_mut()
                .unwrap()
                .protection
                .blob_refs
                .push(arkret::BlobRef::from_bytes(b"different attachment"));
        }
        assert!(
            content_root_basis(
                &attachment,
                &group,
                authored.event(),
                &FIXTURE_EVENT_1,
                group.epoch()
            )
            .is_err()
        );
        let mut delegated = authored.event().clone();
        delegated.executed_by = Some(delegated.actor_id.clone());
        delegated.actor_id = ActorId::account(test_account("ak:did_core:web:controller.example"));
        assert!(
            extract_encrypted_payload_from_message_content(&delegated)
                .unwrap()
                .resolve(material.clone())
                .is_err()
        );
        let mut wrong_station = authored.into_event();
        wrong_station.actor_id = ActorId::account(arkret::AccountId::new(
            actor.as_account_id().unwrap().principal_id.clone(),
            DidCoreId::new("ak:did_core:web:other.example").unwrap(),
        ));
        assert!(
            extract_encrypted_payload_from_message_content(&wrong_station)
                .unwrap()
                .resolve(material)
                .is_err()
        );
    }

    fn signed_test_claim(
        package: &MlsKeyPackageRecord,
        requester: &ActorId,
        scope: &ScopeRef,
        authorization: &EventId,
        seed: &[u8; 32],
        method: &str,
    ) -> arkret_wire::KeyPackageClaimAttestation {
        let now =
            arkret::canonical::normalize_timestamp_canonical(arkret_canonical::Timestamp::now());
        let expires = now + jiff::SignedDuration::from_mins(10);
        let request_id = arkret::base64url_encode(rand::random::<[u8; 16]>());
        let mut request = json!({
            "claim_request_token":request_id, "requester_account_id":requester.as_account_id(),
            "intended_scope":scope,
            "mls_group_id":scope.canonical_mls_group_id().unwrap(), "claim_kind":"realm_membership",
            "required_capabilities":[arkret_models_crypto::ARKRET_CONTENT_V1],
            "expires_at":arkret::canonical::format_timestamp_canonical(expires),
        });
        let endpoint = match &package.endpoint {
            MlsEndpointIdentity::HumanDevice { device_id, .. } => {
                request["target_account_id"] = json!(package.actor_id.as_account_id().unwrap());
                request["target_device_ids"] = json!([device_id]);
                arkret::EndpointId::Device {
                    device_id: device_id.clone(),
                }
            }
            MlsEndpointIdentity::AgentRuntime {
                agent_id,
                verification_method,
                agent_key_authorize_event_id,
            } => {
                assert_eq!(authorization, agent_key_authorize_event_id);
                request["target_agent_id"] = json!(agent_id);
                request["target_agent_verification_method"] = json!(verification_method);
                request["target_agent_key_authorize_event_id"] = json!(authorization);
                arkret::EndpointId::AgentRuntime {
                    verification_method: verification_method.clone(),
                }
            }
        };
        let request: arkret_models_crypto::PeerKeyPackagesClaimFields =
            serde_json::from_value(request).unwrap();
        request.validate_shape().unwrap();
        let mut proposal = vec![0, 1];
        proposal.extend(arkret::base64url_decode(&package.keypackage).unwrap());
        let leaf = arkret::mls::verify_add_proposal_leaf_at(&proposal, now).unwrap();
        let mut proof = arkret_wire::KeyPackageClaimAttestation {
            endpoint_bundle_id: arkret::mls::endpoint_bundle_id_from_key_package_bytes(
                &proposal[2..],
            )
            .unwrap(),
            issuer_station_id: package.actor_id.as_account_id().unwrap().station_id.clone(),
            source_station_id: requester.as_account_id().unwrap().station_id.clone(),
            claim_request_token: request.claim_request_token.clone(),
            request_digest: Hash::new(arkret::canonical::canonical_sha256(&request).unwrap())
                .unwrap(),
            claim_id: arkret_wire::KeypackageClaimId::new(package.claim_id.as_deref().unwrap())
                .unwrap(),

            intended_scope: request.intended_scope,
            mls_group_id: request.mls_group_id,
            target_membership_commit_id: None,
            requester_actor_id: requester.clone(),
            actor_id: package.actor_id.clone(),
            endpoint,
            authorization_event_ref: authorization.clone(),
            keypackage_ref: arkret::NonEmptyString::new(package.keypackage_ref.as_str()).unwrap(),
            leaf_signature_key_base64url: leaf.leaf_signature_key,
            claim_authority_ref: None,
            claimed_at: now,
            expires_at: expires,
            leaf_allocation_digest: None,
            signature: serde_json::from_value(
                json!({"verification_method":method,"signature":"AQ"}),
            )
            .unwrap(),
        };
        proof.validate_shape().unwrap();
        proof.signature = arkret_signatures::keypackages::sign_keypackage_signing_input(
            seed,
            method,
            &proof.signing_bytes().unwrap(),
        )
        .unwrap();
        proof
    }

    fn signed_test_roster_pages(
        bundles: &[&arkret_wire::EndpointAuthBundleEntry],
        records: &[arkret_models_kernel::mls_roster_authority::MlsRosterRecord],
        manifest: &arkret_models_kernel::mls_roster_authority::MlsRosterAuthorityManifest,
        request: &arkret::MlsMemberRosterAuthorityReadRequestBody,
        resolution: &arkret::AuthenticatedServiceResolution,
        seed: &[u8; 32],
        method: &str,
    ) -> Vec<arkret::MlsSelfRosterAuthorityReadResponseBody> {
        let mut manifest = manifest.clone();
        manifest.issued_at =
            arkret::canonical::normalize_timestamp_canonical(arkret_canonical::Timestamp::now());
        manifest.total_record_count = records.len() as u64;
        manifest.page_count = records.len() as u64;
        manifest.records_digest =
            Hash::new(arkret::canonical::canonical_sha256(&records).unwrap()).unwrap();
        manifest.signature = arkret_signatures::keypackages::sign_keypackage_signing_input(
            seed,
            method,
            &manifest.signing_bytes().unwrap(),
        )
        .unwrap();
        let peer_request = request.with_accepted_genesis(manifest.genesis_event_ref.clone());
        records
            .iter()
            .enumerate()
            .map(|(index, record)| {
                let page = arkret::MlsRosterAuthorityReadResponseBody {
                    endpoint_auth_bundles: vec![(*bundles[index]).clone()],
                    manifest: manifest.clone(),
                    page_index: index as u64,
                    records: vec![record.clone()],
                    has_more: index + 1 < records.len(),
                    next_cursor: (index + 1 < records.len()).then(|| {
                        format!(
                            "ak:cursor:{}",
                            arkret::base64url_encode((index + 1).to_be_bytes())
                        )
                    }),
                };
                arkret::project_mls_self_roster_authority_page(
                    page,
                    &peer_request,
                    &manifest.governance_station_id,
                    &manifest.authority_head_commit_event_ref,
                    resolution,
                )
                .unwrap()
            })
            .collect()
    }

    #[test]
    fn accepted_add_roster_installs_new_leaf_and_failed_proofs_preserve_checkpoint() {
        accepted_add_roster_fixture(false);
    }

    #[test]
    fn historical_self_updates_three_then_add_four_without_station_base_cache_reopen_and_decrypt() {
        accepted_add_roster_fixture(true);
    }

    fn test_sidecar_origin(owner: &AccountId) -> arkret::Event {
        let genesis = arkret::RealmGenesis::sidecar(
            arkret::GenesisSalt::generate().unwrap(),
            arkret::TrustDomainId::new("ak:trust_domain:station.example").unwrap(),
            arkret::SecurityClass::Standard,
            owner,
            FIXTURE_REALM_B.clone(),
            arkret::SidecarEncryptionMode::MlsRequired,
        )
        .unwrap();
        arkret::Event {
            event_id: FIXTURE_EVENT_1.clone(),
            kind: arkret::EventKind::RealmCreate,
            scope_ref: ScopeRef::Realm {
                realm_id: RealmId::from_event_id(&FIXTURE_EVENT_1),
            },
            actor_id: ActorId::account(owner.clone()),
            executed_by: None,
            authorization_ref: None,
            applet_id: None,
            external_ref: None,
            created_at: arkret_canonical::Timestamp::now(),
            semantic_refs: Vec::new(),
            payload: serde_json::from_value(json!({"object":genesis})).unwrap(),
            producer_proof: None,
        }
    }

    fn human_originals(
        station: &DidCoreId,
        device_id: DeviceId,
    ) -> arkret_test_kit::pcr_genesis::HumanPcrOriginalsFixture {
        use arkret_test_kit::pcr_genesis::{HumanPcrFixtureInput, HumanPcrOriginalsFixture};
        HumanPcrOriginalsFixture::webvh(HumanPcrFixtureInput {
            station_id: station,
            endpoint: &"https://station.example/".parse().unwrap(),
            root_seed: [66; 32],
            next_root_seed: [67; 32],
            device_seed: [31; 32],
            device_hpke_private_key: [68; 32],
            device_id,
            genesis_salt: arkret_wire::GenesisSalt::new(arkret::base64url_encode([7; 32])).unwrap(),
            created_at: arkret::canonical::normalize_timestamp_canonical(
                arkret_canonical::Timestamp::now() - jiff::SignedDuration::from_mins(1),
            ),
        })
        .unwrap()
    }

    fn certified_agent(
        owner: &arkret_test_kit::pcr_genesis::HumanPcrOriginalsFixture,
        seed: [u8; 32],
        authorization: EventId,
    ) -> (AccountId, arkret_wire::DidUrl, ArkretMlsIdentity) {
        use arkret_signatures::endpoint_auth::{
            capability_candidate_pop_input, countersign_endpoint_capability, sign_endpoint_input,
        };
        let key = ed25519_dalek::SigningKey::from_bytes(&seed);
        let mb =
            arkret::canonical::ed25519_pubkey_to_did_key_multibase(key.verifying_key().as_bytes());
        let did = arkret::Did::new(format!("did:key:{mb}")).unwrap();
        let account = AccountId::new(
            arkret::project_did_to_core_id(&did).unwrap(),
            owner.account.station_id.clone(),
        );
        let method = arkret_wire::DidUrl::new(format!("did:key:{mb}#runtime")).unwrap();
        let mut entry = owner.endpoint_auth_bundle.clone();
        let anchor = &entry.bundle.generation_entries[0].certificate;
        let placeholder =
            arkret_wire::Base64UrlString::new(arkret::base64url_encode([0; 64])).unwrap();
        let mut cert = arkret_wire::EndpointCapabilityCert {
            account_id: owner.account.clone(),
            device_generation: anchor.device_generation,
            delegation_depth: 1,
            issuer_device_id: owner.device_id.clone(),
            endpoint_subject: arkret_wire::EndpointSubject::OwnedAgentRuntime {
                agent_id: account.principal_id.clone(),
                key_id: arkret_wire::AgentKeyId::new("runtime").unwrap(),
                verification_method: method.clone(),
                signing_key: arkret_wire::Base64UrlString::new(arkret::base64url_encode(
                    key.verifying_key().to_bytes(),
                ))
                .unwrap(),
                agent_key_scope_digest: Hash::new(
                    arkret::canonical::canonical_sha256(
                        &savfox_gateway_shared::arkret::default_agent_runtime_scope().unwrap(),
                    )
                    .unwrap(),
                )
                .unwrap(),
            },
            candidate_issued_at: anchor.issued_at,
            not_before: anchor.issued_at,
            expires_at: anchor.issued_at + jiff::SignedDuration::from_hours((7) * 24),
            candidate_pop_signature: placeholder.clone(),
            issuer_signature: placeholder,
        };
        cert.candidate_pop_signature =
            sign_endpoint_input(&capability_candidate_pop_input(&cert).unwrap(), &seed).unwrap();
        countersign_endpoint_capability(&mut cert, &owner.device_signing_key.to_bytes()).unwrap();
        entry.bundle.capability_certificates.push(cert);
        entry.endpoint_bundle_id = entry.bundle.content_id().unwrap();
        let identity = ArkretMlsIdentity::new_agent(
            ActorId::account(account.clone()),
            method.clone(),
            authorization,
            ArkretMlsSigner::from_ed25519_signing_key(key),
        )
        .unwrap()
        .with_endpoint_auth_bundle(entry)
        .unwrap();
        (account, method, identity)
    }

    fn accepted_add_roster_fixture(historical: bool) {
        use arkret::{
            Base64UrlString, CommittedEventFullView, DetachedObjectSignature, DidUrl, EndpointId,
            Event, EventKind, MlsGovernanceBindingPayload, StreamCommit, StreamCommitAuthorityRef,
            StreamCommitId, StreamRef,
        };
        use arkret_wire::{KeypackageClaimId, MlsWelcomeDeliveryId};
        // A real two-member RFC fixture. Structural Commit signatures here are
        // not evidence of Station admission; the host port owns that verification.
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::for_account(home.path(), "accepted-roster", "alice");
        store.ensure_created().unwrap();
        let scope = ScopeRef::Realm {
            realm_id: arkret::RealmId::from_event_id(&FIXTURE_EVENT_1),
        };
        let seed = [41u8; 32];
        let fixture = arkret_test_kit::service_identity::ServiceIdentityFixture::station(41);
        let station = fixture.service_id;
        let method = fixture.verification_method.to_string();
        let resolution = fixture.resolution;
        let alice_device = DeviceId::new("ak:device:01904100-0000-7000-8000-000000000001").unwrap();
        let owner = human_originals(&station, alice_device.clone());
        let alice_account = owner.account.clone();
        let alice_actor = ActorId::account(alice_account.clone());
        let alice = ArkretMlsIdentity::new_human_device(
            alice_actor.clone(),
            alice_device.clone(),
            ArkretMlsSigner::from_ed25519_signing_key(owner.device_signing_key.clone()),
        )
        .unwrap()
        .with_endpoint_auth_bundle(owner.endpoint_auth_bundle.clone())
        .unwrap();
        let (bob_account, bob_method, bob) =
            certified_agent(&owner, [32; 32], FIXTURE_EVENT_9.clone());
        let bob_actor = ActorId::account(bob_account.clone());
        let alice_bundle = alice.endpoint_auth_bundle().unwrap().clone();
        let bob_bundle = bob.endpoint_auth_bundle().unwrap().clone();
        let mut alice_group = alice.create_group(&scope).unwrap();
        alice_group
            .install_local_creator_binding(alice_actor.clone(), Some(FIXTURE_EVENT_9.clone()))
            .unwrap();
        let (group_info, tree) = alice_group.public_group_state_bytes().unwrap();
        let tree_ref = arkret::BlobRef::new(format!(
            "ak:blob:{}",
            arkret::canonical::sha256_digest(&tree)
        ))
        .unwrap();
        let info_ref = arkret::BlobRef::new(format!(
            "ak:blob:{}",
            arkret::canonical::sha256_digest(&group_info)
        ))
        .unwrap();
        let base = arkret::MlsGroupValue {
            effective_scope: scope.clone(),
            genesis_event_ref: FIXTURE_EVENT_1.clone(),
            cipher_suite: arkret::NonEmptyString::new(
                alice_group.group_ciphersuite_canonical_id().unwrap(),
            )
            .unwrap(),
            current_mls_commit_event_ref: FIXTURE_EVENT_1.clone(),
            epoch: 0,
            current_key_access_revision: 0,
            covered_key_access_revision: 0,
            public_tree_ref: tree_ref.clone(),
        };
        let creator_leaf = arkret::mls::validate_public_group_state(
            &group_info,
            &tree,
            alice_group.group_id().as_str(),
            0,
        )
        .unwrap()
        .remove(0);

        let mut package = bob.key_package_record().unwrap();
        package.state = MlsKeyPackageState::Claimed;
        package.claim_id = Some(
            KeypackageClaimId::new("ak:keypackage_claim:01904100-0000-7000-8000-000000000003")
                .unwrap()
                .to_string(),
        );
        let ScopeRef::Realm {
            realm_id: sidecar_id,
        } = &scope
        else {
            unreachable!()
        };
        let binding = MlsGovernanceBindingPayload::sidecar(
            sidecar_id.clone(),
            Some(FIXTURE_EVENT_1.clone()),
            0,
            1,
            0,
            arkret::sidecar_participant_authority_digest(
                &arkret_wire::RealmId::from_event_id(&sidecar_id.event_id()),
                &FIXTURE_REALM,
                &alice_account,
                &FIXTURE_EVENT_1,
                &[arkret::SidecarParticipantAuthorityAgent {
                    agent_account_id: bob_account.clone(),
                    admission_generation: 1,
                    agent_join_event_ref: FIXTURE_EVENT_1.clone(),
                }],
            )
            .unwrap(),
        )
        .unwrap();
        let attestation = signed_test_claim(
            &package,
            &alice_actor,
            &scope,
            &FIXTURE_EVENT_9,
            &seed,
            &method,
        );
        let add = alice_group
            .add_member_with_governance_binding(&package, &binding)
            .unwrap();
        // The author must durably stage its exact pending Commit before
        // processing the accepted own acknowledgement after reopening.
        let mut state = store.load().unwrap();
        alice_group.persist_state(&mut state).unwrap();
        store.save(&mut state).unwrap();
        let checkpoint =
            store.load().unwrap().mls_group_states[alice_group.group_id().as_str()].clone();
        let payload = crate::arkret::crypto_fixture::commit_payload(
            &alice_group,
            FIXTURE_EVENT_1.clone(),
            0,
            &add.commit,
            binding,
        )
        .unwrap();
        let Value::Object(payload) = serde_json::to_value(payload).unwrap() else {
            unreachable!()
        };
        let signature = || DetachedObjectSignature {
            verification_method: DidUrl::new("did:web:station.example#authority").unwrap(),
            created_at: arkret_canonical::Timestamp::now(),
            signature: Base64UrlString::new("c2lnbmF0dXJl").unwrap(),
        };
        let accepted = CommittedEventFullView {
            event: Event {
                event_id: FIXTURE_EVENT_2.clone(),
                kind: EventKind::MlsCommit,

                scope_ref: scope.clone(),
                actor_id: alice_actor.clone(),
                executed_by: None,
                authorization_ref: None,
                applet_id: None,
                external_ref: None,
                created_at: arkret_canonical::Timestamp::now(),
                semantic_refs: Vec::new(),
                payload: payload.into_iter().collect(),
                producer_proof: None,
            },
            commit: StreamCommit {
                commit_id: StreamCommitId::from_digest([61; 32]),

                stream_ref: StreamRef::from_scope(&scope, None).unwrap(),
                stream_position: 2,
                previous_commit_ref: Some(StreamCommitId::from_digest([60; 32])),
                event_ref: FIXTURE_EVENT_2.clone(),
                governance_generation: 0,
                authority_ref: StreamCommitAuthorityRef::GenesisOrChangeEvent(
                    FIXTURE_EVENT_1.clone(),
                ),
                committed_at: arkret_canonical::Timestamp::now(),
                producer_signer_fact_digest: None,
                signature: signature(),
            },
        };

        // Production accepted items arrive through the canonical wire decoder.
        // Normalize this locally constructed fixture once before any clones:
        // StreamCommit/signature timestamps serialize at millisecond precision.
        let accepted: CommittedEventFullView =
            serde_json::from_value(serde_json::to_value(&accepted).unwrap()).unwrap();

        use arkret_models_kernel::mls_roster_authority::{
            MlsRosterAuthorityManifest, MlsRosterRecord,
        };
        let mut tracker = arkret::mls::MlsPublicGroupTracker::from_external(
            &group_info,
            &tree,
            alice_group.group_id().as_str(),
            0,
        )
        .unwrap();
        let arkret::mls::MlsPublicHandshakeTransition::Commit {
            consumed_proposals, ..
        } = tracker
            .process_public_handshake(
                &arkret::base64url_decode(add.commit.commit.as_str()).unwrap(),
            )
            .unwrap()
        else {
            panic!("real Add Commit");
        };
        let proposal = consumed_proposals
            .iter()
            .find(|p| p.proposal_type == 1)
            .unwrap();
        let leaf = proposal.target_after.as_ref().unwrap();
        let round_trip: arkret::AuthenticatedServiceResolution =
            serde_json::from_value(serde_json::to_value(&resolution).unwrap()).unwrap();
        assert_eq!(round_trip.service_id, station);
        let placeholder = json!({"verification_method":method,"signature":"AQ"});
        let at = arkret_canonical::Timestamp::now();
        assert_eq!(leaf.signature_key, attestation.leaf_signature_key_base64url);
        let records = vec![
            MlsRosterRecord::Genesis {
                committed_at: accepted.commit.committed_at,
                genesis_event_ref: FIXTURE_EVENT_1.clone(),
                actor_id: alice_actor.clone(),
                leaf_signature_key_base64url: creator_leaf.signature_key,
                endpoint: EndpointId::Device {
                    device_id: alice_device,
                },
                authorization_event_ref: FIXTURE_EVENT_9.clone(),
            },
            MlsRosterRecord::Add {
                committed_at: accepted.commit.committed_at,
                commit_event_ref: accepted.event.event_id.clone(),
                consumed_proposal_ordinal: proposal.ordinal,
                sender_actor_id: alice_actor.clone(),
                proposal_wire_base64url: Base64UrlString::new(arkret::base64url_encode(
                    &proposal.proposal_wire,
                ))
                .unwrap(),
                claim_attestation: attestation,
                epoch: 1,
                commit_stream_position: accepted.commit.stream_position,
                claim_issuer_resolution: resolution.clone(),
            },
        ];
        let request = arkret::MlsMemberRosterAuthorityReadRequestBody {
            effective_scope: scope.clone(),
            target_commit_event_ref: accepted.event.event_id.clone(),
            target_epoch: 1,
            caller_actor_id: alice_actor.clone(),
            cursor: None,
        };
        let manifest: MlsRosterAuthorityManifest = serde_json::from_value(json!({
            "governance_station_id":station,"effective_scope":scope,"genesis_event_id":*FIXTURE_EVENT_1,"group_info_ref":info_ref,"ratchet_tree_ref":tree_ref,"target_commit_event_id":accepted.event.event_id,"target_epoch":"1","authority_head_commit_event_id":accepted.event.event_id,"caller_actor_id":alice_actor,"total_record_count":2,"page_count":1,"records_digest":arkret::canonical::canonical_sha256(&records).unwrap(),"issued_at":arkret::canonical::format_timestamp_canonical(at),"signature":placeholder
        })).unwrap();
        let pages = signed_test_roster_pages(
            &[&alice_bundle, &bob_bundle],
            &records,
            &manifest,
            &request,
            &resolution,
            &seed,
            &method,
        );
        let material:arkret::MlsGroupStateMaterialResponseBody=serde_json::from_value(json!({"effective_scope":scope,"epoch":"0","group_state_event_id":*FIXTURE_EVENT_1,"group_info_ref":info_ref,"group_info_base64url":arkret::base64url_encode(group_info),"ratchet_tree_ref":tree_ref,"ratchet_tree_base64url":arkret::base64url_encode(tree)})).unwrap();
        let sidecar_origin = test_sidecar_origin(accepted.event.actor_id.as_account_id().unwrap());
        let roster = ArkretMlsRosterMaterial {
            sidecar_origin: Some(sidecar_origin.clone()),
            request: request.clone(),
            pages: pages.clone(),
            recovery_material: Default::default(),
            genesis_material: material.clone(),
        };
        assert!(
            store
                .install_accepted_mls_commit(
                    &accepted,
                    &base,
                    &ArkretMlsRosterMaterial {
                        sidecar_origin: Some(sidecar_origin.clone()),
                        request: roster.request.clone(),
                        pages: Vec::new(),
                        recovery_material: Default::default(),
                        genesis_material: roster.genesis_material.clone(),
                    }
                )
                .is_err()
        );
        for change in 0..5 {
            let mut invalid = ArkretMlsRosterMaterial {
                sidecar_origin: Some(sidecar_origin.clone()),
                request: request.clone(),
                pages: pages.clone(),
                recovery_material: Default::default(),
                genesis_material: material.clone(),
            };
            match change {
                0 => {
                    invalid.request.effective_scope = ScopeRef::Realm {
                        realm_id: FIXTURE_REALM.clone(),
                    }
                }
                1 => invalid.request.target_epoch = 2,
                2 => invalid.pages.clear(),
                3 => {
                    invalid.pages[0].manifest_signing_key.public_key_base64url =
                        Base64UrlString::new(arkret::base64url_encode([9; 32])).unwrap()
                }
                _ => {
                    invalid.pages[1].add_signing_keys[0]
                        .claim_attestation_signing_key
                        .public_key_base64url =
                        Base64UrlString::new(arkret::base64url_encode([7; 32])).unwrap();
                }
            }
            assert!(
                store
                    .install_accepted_mls_commit_with_roster(&accepted, &base, &invalid)
                    .is_err()
            );
            assert_eq!(
                store.load().unwrap().mls_group_states[alice_group.group_id().as_str()],
                checkpoint
            );
        }
        assert!(
            store
                .install_accepted_mls_commit_with_roster(&accepted, &base, &roster)
                .unwrap()
        );
        let record =
            store.load().unwrap().mls_group_states[alice_group.group_id().as_str()].clone();
        assert_eq!(record.epoch, 1);
        let restored = ArkretMlsGroup::restore_from_state_record(&record).unwrap();
        assert_eq!(restored.verified_leaf_bindings().unwrap().len(), 2);
        assert!(
            !store
                .install_accepted_mls_commit_with_roster(&accepted, &base, &roster)
                .unwrap()
        );
        let delivery = MlsWelcomeDelivery {
            welcome_id: MlsWelcomeDeliveryId::new(
                "ak:mls_welcome_delivery:01904100-0000-7000-8000-000000000004",
            )
            .unwrap(),

            effective_scope: scope.clone(),
            commit_event_ref: FIXTURE_EVENT_2.clone(),
            recipient_actor_id: bob_actor,
            recipient_endpoint: EndpointId::AgentRuntime {
                verification_method: bob_method,
            },
            keypackage_claim_ref: add.welcome.keypackage_claim_ref.clone(),
            ciphertext_base64url: add.welcome.ciphertext_base64url,
            producer_proof: signature(),
        };
        let mut bob_group =
            ArkretMlsGroup::join_from_verified_welcome_delivery(bob, &delivery, &accepted).unwrap();
        arkret::install_verified_mls_self_roster_bindings_with_recovery(
            &mut bob_group,
            &roster.pages,
            &roster.request,
            &roster.genesis_material,
            &roster.recovery_material,
        )
        .unwrap();
        let header = EventContentPreEncryptionHeader::reconstruct(
            "1.0",
            ContentBlock::MLS_CONTENT_TYPE,
            EncryptedPayloadScheme::EpochContentAead,
            scope.clone(),
            "ak.message.create",
            1,
            accepted.event.event_id.clone(),
            bob_group.local_content_sender_domain().unwrap(),
            EventContentRoutingContext::None,
            crate::arkret::crypto_fixture::local_material(
                &bob_group,
                "ak.message.create",
                &(accepted.event.event_id.clone()),
            )
            .unwrap(),
        )
        .unwrap();
        let content = serde_json::to_value(ContentBlock::text("fixture private request")).unwrap();
        let encrypted = bob_group
            .encrypt_payload(header, &serde_json::to_vec(&content).unwrap())
            .unwrap();
        let reference = CommittedEventRef {
            event_id: FIXTURE_EVENT_9.clone(),
            commit_id: StreamCommitId::from_digest([62; 32]),
            stream_ref: StreamRef::from_scope(&scope, None).unwrap(),
            stream_position: 3,
        };
        let reopened = FileArkretCryptoStore::for_account(home.path(), "accepted-roster", "alice");
        let ArkretDecryptDetailedOutcome::Decrypted {
            content: decrypted, ..
        } = reopened
            .try_decrypt_accepted_content_block_detailed(&reference, &encrypted)
            .unwrap()
        else {
            panic!("Add recipient decrypt");
        };
        assert_eq!(decrypted, content);
        // Alice is now an existing observer. Bob authors another real Add;
        // Alice has no own pending Commit for it and must obtain the new
        // Charlie authority from the signed roster rather than local claims.
        let mut historical_predecessor = accepted.clone();
        if historical {
            // Real RFC SelfUpdates advance 1 -> 2 -> 3 with the same roster.
            // Each predecessor is pinned to the installed actual GroupContext.
            for (epoch, event_number) in [(2u64, 10u64), (3, 11)] {
                let event_id = fixture_event_id(event_number as u8 + 80);
                let self_binding = MlsGovernanceBindingPayload::sidecar(
                    sidecar_id.clone(),
                    Some(historical_predecessor.event.event_id.clone()),
                    epoch - 1,
                    epoch,
                    0,
                    arkret::sidecar_participant_authority_digest(
                        &arkret_wire::RealmId::from_event_id(&sidecar_id.event_id()),
                        &FIXTURE_REALM,
                        &alice_account,
                        &FIXTURE_EVENT_1,
                        &[arkret::SidecarParticipantAuthorityAgent {
                            agent_account_id: bob_account.clone(),
                            admission_generation: 1,
                            agent_join_event_ref: FIXTURE_EVENT_1.clone(),
                        }],
                    )
                    .unwrap(),
                )
                .unwrap();
                let commit = bob_group
                    .self_update_commit_with_governance_binding(&self_binding)
                    .unwrap();
                let mut transition = historical_predecessor.clone();
                transition.event.event_id = event_id;
                transition.event.actor_id = bob_group.local_actor_id().clone();
                transition.event.payload = serde_json::from_value(
                    serde_json::to_value(
                        crate::arkret::crypto_fixture::commit_payload(
                            &bob_group,
                            historical_predecessor.event.event_id.clone(),
                            epoch - 1,
                            &commit,
                            self_binding,
                        )
                        .unwrap(),
                    )
                    .unwrap(),
                )
                .unwrap();
                transition.commit.event_ref = transition.event.event_id.clone();
                transition.commit.previous_commit_ref =
                    Some(historical_predecessor.commit.commit_id.clone());
                transition.commit.commit_id = StreamCommitId::from_digest([epoch as u8 + 70; 32]);
                transition.commit.stream_position =
                    historical_predecessor.commit.stream_position + 1;
                let mut self_roster = roster.clone();
                self_roster.request.target_epoch = epoch;
                self_roster.request.target_commit_event_ref = transition.event.event_id.clone();
                let mut pinned = manifest.clone();
                pinned.target_epoch = epoch;
                pinned.target_commit_event_ref = transition.event.event_id.clone();
                pinned.authority_head_commit_event_ref = transition.event.event_id.clone();
                self_roster.pages = signed_test_roster_pages(
                    &[&alice_bundle, &bob_bundle],
                    &records,
                    &pinned,
                    &self_roster.request,
                    &resolution,
                    &seed,
                    &method,
                );
                reopened
                    .install_historical_mls_commit_with_roster(
                        &transition,
                        &historical_predecessor,
                        &self_roster,
                    )
                    .unwrap();
                bob_group
                    .install_recovered_own_commit(
                        &transition,
                        &historical_predecessor.event.event_id,
                    )
                    .unwrap();
                arkret::install_verified_mls_self_roster_bindings_with_recovery(
                    &mut bob_group,
                    &self_roster.pages,
                    &self_roster.request,
                    &self_roster.genesis_material,
                    &self_roster.recovery_material,
                )
                .unwrap();
                historical_predecessor = transition;
            }
            assert_eq!(
                reopened.installed_mls_base(&scope).unwrap(),
                (3, historical_predecessor.event.event_id.clone())
            );
            // A client restored without the predecessor's Station read cache
            // must still be able to process the next contiguous historical Add.
            let mut state = reopened.load().unwrap();
            let prior = state
                .mls_station_currents
                .get_mut(alice_group.group_id().as_str())
                .unwrap()
                .remove(&3)
                .unwrap();
            assert_eq!(
                prior.current_mls_commit_event_ref,
                historical_predecessor.event.event_id
            );
            reopened.save(&mut state).unwrap();
            assert!(
                reopened
                    .station_mls_current_for_scope_epoch(&scope, 3)
                    .unwrap()
                    .is_none()
            );
        }
        let base_epoch = if historical { 3 } else { 1 };
        let next_epoch = base_epoch + 1;
        let (charlie_account, _charlie_method, charlie) =
            certified_agent(&owner, [33; 32], FIXTURE_EVENT_13.clone());
        let charlie_bundle = charlie.endpoint_auth_bundle().unwrap().clone();
        let mut charlie_package = charlie.key_package_record().unwrap();
        charlie_package.state = MlsKeyPackageState::Claimed;
        charlie_package.claim_id =
            Some("ak:keypackage_claim:01904100-0000-7000-8000-000000000013".to_owned());
        let observer = ArkretMlsGroup::restore_from_state_record(
            &reopened.load().unwrap().mls_group_states[alice_group.group_id().as_str()],
        )
        .unwrap();
        let (next_info, next_tree) = bob_group.public_group_state_bytes().unwrap();
        let next_base = arkret::MlsGroupValue {
            effective_scope: scope.clone(),
            genesis_event_ref: FIXTURE_EVENT_1.clone(),
            cipher_suite: base.cipher_suite,
            current_mls_commit_event_ref: historical_predecessor.event.event_id.clone(),
            epoch: base_epoch,
            current_key_access_revision: 0,
            covered_key_access_revision: 0,
            public_tree_ref: arkret::BlobRef::new(format!(
                "ak:blob:{}",
                arkret::canonical::sha256_digest(&next_tree)
            ))
            .unwrap(),
        };
        let next_binding = MlsGovernanceBindingPayload::sidecar(
            sidecar_id.clone(),
            Some(historical_predecessor.event.event_id.clone()),
            base_epoch,
            next_epoch,
            0,
            arkret::sidecar_participant_authority_digest(
                &arkret_wire::RealmId::from_event_id(&sidecar_id.event_id()),
                &FIXTURE_REALM,
                &alice_account,
                &FIXTURE_EVENT_1,
                &[
                    arkret::SidecarParticipantAuthorityAgent {
                        agent_account_id: bob_account.clone(),
                        admission_generation: 1,
                        agent_join_event_ref: FIXTURE_EVENT_1.clone(),
                    },
                    arkret::SidecarParticipantAuthorityAgent {
                        agent_account_id: charlie_account.clone(),
                        admission_generation: 1,
                        agent_join_event_ref: FIXTURE_EVENT_2.clone(),
                    },
                ],
            )
            .unwrap(),
        )
        .unwrap();
        let next_attestation = signed_test_claim(
            &charlie_package,
            bob_group.local_actor_id(),
            &scope,
            &FIXTURE_EVENT_13,
            &seed,
            &method,
        );
        let next_add = bob_group
            .add_member_with_governance_binding(&charlie_package, &next_binding)
            .unwrap();
        let mut next_accepted = accepted;
        next_accepted.event.event_id = FIXTURE_EVENT_14.clone();
        next_accepted.event.actor_id = ActorId::account(arkret::AccountId::new(
            bob_account.principal_id.clone(),
            station,
        ));
        next_accepted.event.payload = serde_json::from_value(
            serde_json::to_value(
                crate::arkret::crypto_fixture::commit_payload(
                    &bob_group,
                    historical_predecessor.event.event_id.clone(),
                    base_epoch,
                    &next_add.commit,
                    next_binding,
                )
                .unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        let committed_at =
            arkret::canonical::normalize_timestamp_canonical(arkret_canonical::Timestamp::now());
        next_accepted.event.created_at = committed_at;
        next_accepted.commit.committed_at = committed_at;
        next_accepted.commit.signature.created_at = committed_at;
        next_accepted.commit.event_ref = next_accepted.event.event_id.clone();
        next_accepted.commit.commit_id = StreamCommitId::from_digest([63; 32]);
        next_accepted.commit.previous_commit_ref =
            Some(historical_predecessor.commit.commit_id.clone());
        next_accepted.commit.stream_position = historical_predecessor.commit.stream_position + 1;
        let mut next_tracker = arkret::mls::MlsPublicGroupTracker::from_external(
            &next_info,
            &next_tree,
            observer.group_id().as_str(),
            base_epoch,
        )
        .unwrap();
        let arkret::mls::MlsPublicHandshakeTransition::Commit {
            consumed_proposals: next_proposals,
            ..
        } = next_tracker
            .process_public_handshake(&arkret::base64url_decode(&next_add.commit.commit).unwrap())
            .unwrap()
        else {
            panic!("second Add");
        };
        let next_proposal = next_proposals
            .iter()
            .find(|p| p.proposal_type == 1)
            .unwrap();
        let mut next_records = records.clone();
        next_records.push(MlsRosterRecord::Add {
            committed_at: next_accepted.commit.committed_at,
            commit_event_ref: next_accepted.event.event_id.clone(),
            consumed_proposal_ordinal: next_proposal.ordinal,
            sender_actor_id: next_accepted.event.actor_id.clone(),
            proposal_wire_base64url: Base64UrlString::new(arkret::base64url_encode(
                &next_proposal.proposal_wire,
            ))
            .unwrap(),
            epoch: next_epoch,
            commit_stream_position: next_accepted.commit.stream_position,
            claim_attestation: next_attestation,
            claim_issuer_resolution: resolution.clone(),
        });
        let mut next_manifest = manifest;
        next_manifest.target_epoch = next_epoch;
        next_manifest.target_commit_event_ref = next_accepted.event.event_id.clone();
        next_manifest.authority_head_commit_event_ref = next_accepted.event.event_id.clone();
        let mut next_request = roster.request.clone();
        next_request.target_epoch = next_epoch;
        next_request.target_commit_event_ref = next_accepted.event.event_id.clone();
        let next_roster = ArkretMlsRosterMaterial {
            sidecar_origin: Some(sidecar_origin.clone()),
            pages: signed_test_roster_pages(
                &[&alice_bundle, &bob_bundle, &charlie_bundle],
                &next_records,
                &next_manifest,
                &next_request,
                &resolution,
                &seed,
                &method,
            ),
            request: next_request.clone(),
            recovery_material: Default::default(),
            genesis_material: roster.genesis_material.clone(),
        };
        let observer_checkpoint =
            reopened.load().unwrap().mls_group_states[observer.group_id().as_str()].clone();
        // Each Add is correctly signed, but a winning claim can authorize only one leaf.
        let mut reused_claim = next_records.clone();
        let MlsRosterRecord::Add {
            claim_attestation: first,
            ..
        } = &reused_claim[1]
        else {
            unreachable!()
        };
        let first_id = first.claim_id.clone();
        let MlsRosterRecord::Add {
            claim_attestation: repeated,
            ..
        } = &mut reused_claim[2]
        else {
            unreachable!()
        };
        repeated.claim_id = first_id;
        repeated.signature = arkret_signatures::keypackages::sign_keypackage_signing_input(
            &seed,
            &method,
            &repeated.signing_bytes().unwrap(),
        )
        .unwrap();
        let duplicate = signed_test_roster_pages(
            &[&alice_bundle, &bob_bundle, &charlie_bundle],
            &reused_claim,
            &next_manifest,
            &next_request,
            &resolution,
            &seed,
            &method,
        );
        let mut reordered = next_roster.pages.clone();
        reordered.swap(1, 2);
        let mut missing = next_roster.pages.clone();
        missing.pop();
        for bad_pages in [duplicate, reordered, missing] {
            let mut invalid = next_roster.clone();
            invalid.pages = bad_pages;
            assert!(
                reopened
                    .install_accepted_mls_commit_with_roster(&next_accepted, &next_base, &invalid)
                    .is_err()
            );
            assert_eq!(
                reopened.load().unwrap().mls_group_states[observer.group_id().as_str()],
                observer_checkpoint
            );
        }
        assert!(
            reopened
                .install_accepted_mls_commit(
                    &next_accepted,
                    &next_base,
                    &ArkretMlsRosterMaterial {
                        sidecar_origin: Some(sidecar_origin.clone()),
                        request: next_roster.request.clone(),
                        pages: Vec::new(),
                        recovery_material: Default::default(),
                        genesis_material: next_roster.genesis_material.clone(),
                    }
                )
                .is_err()
        );
        assert_eq!(
            reopened.load().unwrap().mls_group_states[observer.group_id().as_str()],
            observer_checkpoint
        );
        if historical {
            let mut latest = next_base.clone();
            latest.epoch = next_epoch;
            latest.current_mls_commit_event_ref = next_accepted.event.event_id.clone();
            let mut state = reopened.load().unwrap();
            state
                .mls_station_currents
                .entry(observer.group_id().as_str().to_owned())
                .or_default()
                .insert(next_epoch, latest);
            reopened.save(&mut state).unwrap();
            assert!(
                reopened
                    .station_mls_current_for_scope_epoch(&scope, base_epoch)
                    .unwrap()
                    .is_none()
            );
            for bad in 0..4 {
                let mut predecessor = historical_predecessor.clone();
                match bad {
                    0 => predecessor.event.event_id = FIXTURE_EVENT_13.clone(),
                    1 => {
                        predecessor.event.scope_ref = ScopeRef::Realm {
                            realm_id: FIXTURE_REALM.clone(),
                        }
                    }
                    2 => predecessor.event.payload.clear(),
                    _ => {
                        let payload: MlsCommitPayload = serde_json::from_value(
                            serde_json::to_value(&predecessor.event.payload).unwrap(),
                        )
                        .unwrap();
                        let mut value = serde_json::to_value(&payload).unwrap();
                        value["governance_binding"]["key_access_revision"] = serde_json::json!("1");
                        value["covered_key_access_revision"] = serde_json::json!("1");
                        let payload: MlsCommitPayload = serde_json::from_value(value).unwrap();
                        payload.validate().unwrap();
                        predecessor.event.payload =
                            serde_json::from_value(serde_json::to_value(payload).unwrap()).unwrap();
                    }
                }
                assert!(
                    reopened
                        .install_historical_mls_commit_with_roster(
                            &next_accepted,
                            &predecessor,
                            &next_roster
                        )
                        .is_err()
                );
                assert!(
                    reopened.load().unwrap().mls_group_states[observer.group_id().as_str()]
                        == observer_checkpoint,
                    "historical rejection changed checkpoint"
                );
            }
            let untouched = serde_json::to_value(reopened.load().unwrap()).unwrap();
            let mut invalid_roster = next_roster.clone();
            invalid_roster.pages.clear();
            assert!(
                reopened
                    .install_historical_mls_commit_with_roster(
                        &next_accepted,
                        &historical_predecessor,
                        &invalid_roster
                    )
                    .is_err()
            );
            assert!(
                serde_json::to_value(reopened.load().unwrap()).unwrap() == untouched,
                "invalid historical roster changed durable crypto state"
            );
            // Exercise the actual protected continuation barrier over restart
            // using structural head bytes. Garth separately owns signatures
            // and proof that the preceding ordinary interval contains no MLS.
            let mut continued_target = next_accepted.clone();
            continued_target.commit.stream_position += 2;
            let mut ordinary_head = historical_predecessor.commit.clone();
            ordinary_head.stream_position += 1;
            reopened
                .save_mls_replay_continuation(
                    &scope,
                    &continued_target,
                    &historical_predecessor.event.event_id,
                    Some(ordinary_head.clone()),
                )
                .unwrap();
            let progress =
                FileArkretCryptoStore::for_account(home.path(), "accepted-roster", "alice");
            assert!(
                progress
                    .mls_replay_continuation(&scope, &continued_target)
                    .unwrap()
                    == Some(ordinary_head)
            );
            let mut other_target = continued_target.clone();
            other_target.commit.commit_id = StreamCommitId::from_digest([95; 32]);
            assert!(
                progress
                    .mls_replay_continuation(&scope, &other_target)
                    .unwrap()
                    .is_none()
            );
            other_target = continued_target.clone();
            other_target.event.created_at += jiff::SignedDuration::from_millis(1);
            assert!(
                progress
                    .mls_replay_continuation(&scope, &other_target)
                    .unwrap()
                    .is_none()
            );
            assert!(
                progress
                    .save_mls_replay_continuation(
                        &scope,
                        &continued_target,
                        &FIXTURE_EVENT_13,
                        None
                    )
                    .is_err()
            );
            let durable =
                FileArkretCryptoStore::for_account(home.path(), "accepted-roster", "alice");
            assert!(
                durable
                    .install_historical_mls_commit_with_roster(
                        &next_accepted,
                        &historical_predecessor,
                        &next_roster
                    )
                    .unwrap()
            );
            assert!(
                !durable
                    .install_historical_mls_commit_with_roster(
                        &next_accepted,
                        &historical_predecessor,
                        &next_roster
                    )
                    .unwrap()
            );
            let installed_state = serde_json::to_value(durable.load().unwrap()).unwrap();
            let mut wrong_gce = next_accepted.clone();
            let mut payload = serde_json::to_value(&wrong_gce.event.payload).unwrap();
            payload["governance_binding"]["key_access_revision"] = serde_json::json!("1");
            payload["covered_key_access_revision"] = serde_json::json!("1");
            // Keep this a valid wire payload so rejection exercises the
            // authenticated GroupContext rather than decimal-string parsing.
            let payload: MlsCommitPayload = serde_json::from_value(payload).unwrap();
            payload.validate().unwrap();
            wrong_gce.event.payload =
                serde_json::from_value(serde_json::to_value(payload).unwrap()).unwrap();
            assert!(
                durable
                    .install_historical_mls_commit_with_roster(
                        &wrong_gce,
                        &historical_predecessor,
                        &next_roster
                    )
                    .is_err()
            );
            assert!(
                serde_json::to_value(durable.load().unwrap()).unwrap() == installed_state,
                "same-epoch wrong GroupContext changed durable crypto state"
            );
            assert!(
                durable.installed_mls_base_candidate(&scope).unwrap()
                    == Some(next_accepted.clone())
            );
            assert!(
                durable
                    .mls_replay_continuation(&scope, &continued_target)
                    .unwrap()
                    .is_none()
            );
            let mut fork = next_accepted.clone();
            fork.event.event_id = FIXTURE_EVENT_13.clone();
            fork.commit.event_ref = fork.event.event_id.clone();
            let mut fork_roster = next_roster.clone();
            fork_roster.request.target_commit_event_ref = fork.event.event_id.clone();
            assert!(
                durable
                    .install_historical_mls_commit_with_roster(
                        &fork,
                        &historical_predecessor,
                        &fork_roster
                    )
                    .is_err()
            );
        } else {
            assert!(
                reopened
                    .install_accepted_mls_commit_with_roster(
                        &next_accepted,
                        &next_base,
                        &next_roster
                    )
                    .unwrap()
            );
        }
        let observer_after =
            reopened.load().unwrap().mls_group_states[observer.group_id().as_str()].clone();
        assert_eq!(observer_after.epoch, next_epoch);
        assert_eq!(
            ArkretMlsGroup::restore_from_state_record(&observer_after)
                .unwrap()
                .verified_leaf_bindings()
                .unwrap()
                .len(),
            3
        );
        assert!(
            !reopened
                .install_accepted_mls_commit_with_roster(&next_accepted, &next_base, &next_roster)
                .unwrap()
        );
        bob_group
            .install_recovered_own_commit(&next_accepted, &historical_predecessor.event.event_id)
            .unwrap();
        arkret::install_verified_mls_self_roster_bindings_with_recovery(
            &mut bob_group,
            &next_roster.pages,
            &next_roster.request,
            &next_roster.genesis_material,
            &next_roster.recovery_material,
        )
        .unwrap();
        let next_header = EventContentPreEncryptionHeader::reconstruct(
            "1.0",
            ContentBlock::MLS_CONTENT_TYPE,
            EncryptedPayloadScheme::EpochContentAead,
            scope.clone(),
            "ak.message.create",
            next_epoch,
            next_accepted.event.event_id.clone(),
            bob_group.local_content_sender_domain().unwrap(),
            EventContentRoutingContext::None,
            crate::arkret::crypto_fixture::local_material(
                &bob_group,
                "ak.message.create",
                &(next_accepted.event.event_id.clone()),
            )
            .unwrap(),
        )
        .unwrap();
        let next_encrypted = bob_group
            .encrypt_payload(next_header, &serde_json::to_vec(&content).unwrap())
            .unwrap();
        let next_reference = CommittedEventRef {
            event_id: FIXTURE_EVENT_13.clone(),
            commit_id: StreamCommitId::from_digest([64; 32]),
            stream_ref: next_accepted.commit.stream_ref.clone(),
            stream_position: 4,
        };
        let observer_reopened =
            FileArkretCryptoStore::for_account(home.path(), "accepted-roster", "alice");
        let ArkretDecryptDetailedOutcome::Decrypted {
            content: next_decrypted,
            ..
        } = observer_reopened
            .try_decrypt_accepted_content_block_detailed(&next_reference, &next_encrypted)
            .unwrap()
        else {
            panic!("existing observer decrypt");
        };
        assert_eq!(next_decrypted, content);
    }

    #[test]
    fn accepted_native_content_retries_after_reopen_preserve_authenticated_cache() {
        use arkret::{
            Base64UrlString, CommittedEventFullView, DetachedObjectSignature, DidUrl, EndpointId,
            Event, EventKind, MlsGovernanceBindingPayload, StreamCommit, StreamCommitAuthorityRef,
            StreamCommitId, StreamRef,
        };
        use arkret_wire::{KeypackageClaimId, MlsWelcomeDeliveryId};
        // A real two-member RFC fixture. Structural Commit signatures here are
        // not evidence of Station admission; the host port owns that verification.
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::for_account(home.path(), "retry", "bob");
        store.ensure_created().unwrap();
        let scope = ScopeRef::Realm {
            realm_id: arkret::RealmId::from_event_id(&FIXTURE_EVENT_1),
        };
        let alice_actor = ActorId::account(test_account("ak:did_core:web:alice.example"));
        let bob_actor = ActorId::account(test_account("ak:did_core:web:bob.example"));
        let alice_device = DeviceId::new("ak:device:01904100-0000-7000-8000-000000000001").unwrap();
        let bob_method = DidUrl::new("did:web:bob.example#runtime").unwrap();
        let alice =
            ArkretMlsIdentity::new_test_human_device(alice_actor.clone(), alice_device).unwrap();
        let bob = codec_mls_identity(
            bob_actor.clone(),
            agent_mls_endpoint(
                "ak:did_core:web:bob.example",
                bob_method.as_str(),
                FIXTURE_EVENT_9.as_str(),
            )
            .unwrap(),
            Some([32; 32]),
        )
        .unwrap();
        let endpoints = vec![alice.endpoint_identity(), bob.endpoint_identity()];
        let mut alice_group = alice.create_group(&scope).unwrap();
        let mut package = bob.key_package_record().unwrap();
        package.state = MlsKeyPackageState::Claimed;
        package.claim_id = Some(
            KeypackageClaimId::new("ak:keypackage_claim:01904100-0000-7000-8000-000000000003")
                .unwrap()
                .to_string(),
        );
        let ScopeRef::Realm {
            realm_id: sidecar_id,
        } = &scope
        else {
            unreachable!()
        };
        let binding = MlsGovernanceBindingPayload::sidecar(
            sidecar_id.clone(),
            Some(FIXTURE_EVENT_1.clone()),
            0,
            1,
            0,
            arkret::sidecar_participant_authority_digest(
                &arkret_wire::RealmId::from_event_id(&sidecar_id.event_id()),
                &FIXTURE_REALM,
                &test_account("ak:did_core:web:alice.example"),
                &FIXTURE_EVENT_1,
                &[arkret::SidecarParticipantAuthorityAgent {
                    agent_account_id: test_account("ak:did_core:web:bob.example"),
                    admission_generation: 1,
                    agent_join_event_ref: FIXTURE_EVENT_1.clone(),
                }],
            )
            .unwrap(),
        )
        .unwrap();
        let add = alice_group
            .add_member_with_governance_binding(&package, &binding)
            .unwrap();
        let payload = crate::arkret::crypto_fixture::commit_payload(
            &alice_group,
            FIXTURE_EVENT_1.clone(),
            0,
            &add.commit,
            binding,
        )
        .unwrap();
        let Value::Object(payload) = serde_json::to_value(payload).unwrap() else {
            unreachable!()
        };
        let signature = || DetachedObjectSignature {
            verification_method: DidUrl::new("did:web:station.example#authority").unwrap(),
            created_at: arkret_canonical::Timestamp::now(),
            signature: Base64UrlString::new("c2lnbmF0dXJl").unwrap(),
        };
        let accepted = CommittedEventFullView {
            event: Event {
                event_id: FIXTURE_EVENT_2.clone(),
                kind: EventKind::MlsCommit,

                scope_ref: scope.clone(),
                actor_id: alice_actor,
                executed_by: None,
                authorization_ref: None,
                applet_id: None,
                external_ref: None,
                created_at: arkret_canonical::Timestamp::now(),
                semantic_refs: Vec::new(),
                payload: payload.into_iter().collect(),
                producer_proof: None,
            },
            commit: StreamCommit {
                commit_id: StreamCommitId::from_digest([61; 32]),

                stream_ref: StreamRef::from_scope(&scope, None).unwrap(),
                stream_position: 2,
                previous_commit_ref: Some(StreamCommitId::from_digest([60; 32])),
                event_ref: FIXTURE_EVENT_2.clone(),
                governance_generation: 0,
                authority_ref: StreamCommitAuthorityRef::GenesisOrChangeEvent(
                    FIXTURE_EVENT_1.clone(),
                ),
                committed_at: arkret_canonical::Timestamp::now(),
                producer_signer_fact_digest: None,
                signature: signature(),
            },
        };
        let delivery = MlsWelcomeDelivery {
            welcome_id: MlsWelcomeDeliveryId::new(
                "ak:mls_welcome_delivery:01904100-0000-7000-8000-000000000004",
            )
            .unwrap(),

            effective_scope: scope.clone(),
            commit_event_ref: FIXTURE_EVENT_2.clone(),
            recipient_actor_id: bob_actor,
            recipient_endpoint: EndpointId::AgentRuntime {
                verification_method: bob_method,
            },
            keypackage_claim_ref: add.welcome.keypackage_claim_ref.clone(),
            ciphertext_base64url: add.welcome.ciphertext_base64url,
            producer_proof: signature(),
        };
        let mut bob_group =
            ArkretMlsGroup::join_from_verified_welcome_delivery(bob, &delivery, &accepted).unwrap();
        alice_group
            .install_recovered_own_commit(&accepted, &FIXTURE_EVENT_1)
            .unwrap();
        alice_group
            .install_test_leaf_bindings(endpoints.clone())
            .unwrap();
        bob_group.install_test_leaf_bindings(endpoints).unwrap();
        let mut state = store.load().unwrap();
        bob_group.persist_state(&mut state).unwrap();
        state.sidecar_content_strategies.insert(
            scope.require_realm_id().unwrap().clone(),
            (
                test_account("ak:did_core:web:alice.example"),
                arkret::EncryptionBackupStrategy::EpochContentRoots,
                FIXTURE_EVENT_1.clone(),
            ),
        );
        store.save(&mut state).unwrap();
        let header = |content_type| {
            EventContentPreEncryptionHeader::reconstruct(
                "1.0",
                content_type,
                EncryptedPayloadScheme::EpochContentAead,
                scope.clone(),
                "ak.message.create",
                1,
                FIXTURE_EVENT_2.clone(),
                alice_group.local_content_sender_domain().unwrap(),
                EventContentRoutingContext::None,
                crate::arkret::crypto_fixture::local_material(
                    &alice_group,
                    "ak.message.create",
                    &(FIXTURE_EVENT_2.clone()),
                )
                .unwrap(),
            )
            .unwrap()
        };
        let content_header = header(ContentBlock::MLS_CONTENT_TYPE);
        let metadata_header = header(MessageMetadata::MLS_CONTENT_TYPE);
        let content = serde_json::to_value(ContentBlock::text("durable private request")).unwrap();
        let metadata = json!({"private": "distinct metadata"});
        let ciphertext = alice_group
            .encrypt_payload(content_header, &serde_json::to_vec(&content).unwrap())
            .unwrap();
        let metadata_ciphertext = alice_group
            .encrypt_payload(metadata_header, &serde_json::to_vec(&metadata).unwrap())
            .unwrap();
        let reference = CommittedEventRef {
            event_id: FIXTURE_EVENT_9.clone(),
            commit_id: StreamCommitId::from_digest([62; 32]),
            stream_ref: StreamRef::from_scope(&scope, None).unwrap(),
            stream_position: 3,
        };
        let read = |store: &FileArkretCryptoStore, payload: &EncryptedPayload| {
            let ArkretDecryptDetailedOutcome::Decrypted { content, .. } = store
                .try_decrypt_accepted_content_block_detailed(&reference, payload)
                .unwrap()
            else {
                panic!("decrypted")
            };
            content
        };
        assert_eq!(read(&store, &ciphertext), content);
        // Simulate failure in the next business step, then a fresh process.
        let reopened = FileArkretCryptoStore::for_account(home.path(), "retry", "bob");
        let generation = reopened.load().unwrap().generation;
        assert_eq!(read(&reopened, &ciphertext), content);
        assert_eq!(reopened.load().unwrap().generation, generation);
        assert_eq!(read(&reopened, &metadata_ciphertext), metadata);
        assert_eq!(read(&reopened, &ciphertext), content);
        assert_eq!(read(&reopened, &metadata_ciphertext), metadata);
        // Epoch Content AEAD reads are idempotent; no RFC PrivateMessage
        // sender secret is consumed. Garth verifies the original Commit before
        // this crypto boundary receives its accepted reference.
        assert!(
            matches!(reopened.try_decrypt_content_block_detailed(&ciphertext).unwrap(),
            ArkretDecryptDetailedOutcome::Decrypted { content: opened, .. } if opened == content)
        );
        let stable = std::fs::read(store.path()).unwrap();
        assert!(!String::from_utf8_lossy(&stable).contains("durable private request"));
        let other_stream = CommittedEventRef {
            stream_ref: StreamRef::Realm {
                realm_id: FIXTURE_REALM.clone(),
            },
            ..reference.clone()
        };
        assert!(
            reopened
                .try_decrypt_accepted_content_block_detailed(&other_stream, &ciphertext)
                .is_err()
        );
        let mut altered = ciphertext;
        altered.pre_encryption_header.content_type = MessageMetadata::MLS_CONTENT_TYPE.to_owned();
        altered.content_type = MessageMetadata::MLS_CONTENT_TYPE.to_owned();
        altered.payload_digest = EncryptedPayload::payload_digest_for_header(
            &altered.pre_encryption_header,
            altered.ciphertext.clone(),
        )
        .unwrap();
        assert!(
            reopened
                .try_decrypt_accepted_content_block_detailed(&reference, &altered)
                .is_err()
        );
        assert_eq!(
            std::fs::read(store.path()).unwrap(),
            stable,
            "failed replays must not mutate durable state"
        );

        // A subsequent real Add must not advance the durable recipient group
        // until the exact target's complete signed roster can be installed.
        let third_actor = ActorId::account(test_account("ak:did_core:web:third.example"));
        let third = ArkretMlsIdentity::new_test_human_device(
            third_actor,
            DeviceId::new("ak:device:01904100-0000-7000-8000-000000000009").unwrap(),
        )
        .unwrap();
        let mut package = third.key_package_record().unwrap();
        package.state = MlsKeyPackageState::Claimed;
        package.claim_id = Some(
            KeypackageClaimId::new("ak:keypackage_claim:01904100-0000-7000-8000-000000000010")
                .unwrap()
                .to_string(),
        );
        let next_binding = MlsGovernanceBindingPayload::sidecar(
            sidecar_id.clone(),
            Some(FIXTURE_EVENT_2.clone()),
            1,
            2,
            0,
            arkret::sidecar_participant_authority_digest(
                &arkret_wire::RealmId::from_event_id(&sidecar_id.event_id()),
                &FIXTURE_REALM,
                &test_account("ak:did_core:web:alice.example"),
                &FIXTURE_EVENT_1,
                &[arkret::SidecarParticipantAuthorityAgent {
                    agent_account_id: test_account("ak:did_core:web:bob.example"),
                    admission_generation: 1,
                    agent_join_event_ref: FIXTURE_EVENT_1.clone(),
                }],
            )
            .unwrap(),
        )
        .unwrap();
        let next = alice_group
            .add_member_with_governance_binding(&package, &next_binding)
            .unwrap();
        let next_payload = crate::arkret::crypto_fixture::commit_payload(
            &alice_group,
            FIXTURE_EVENT_2.clone(),
            1,
            &next.commit,
            next_binding,
        )
        .unwrap();
        let mut accepted_next = accepted.clone();
        accepted_next.event.event_id = FIXTURE_EVENT_6.clone();
        accepted_next.event.payload =
            serde_json::from_value(serde_json::to_value(next_payload).unwrap()).unwrap();
        accepted_next.commit.event_ref = FIXTURE_EVENT_6.clone();
        accepted_next.commit.commit_id = StreamCommitId::from_digest([64; 32]);
        accepted_next.commit.previous_commit_ref = Some(accepted.commit.commit_id.clone());
        accepted_next.commit.stream_position = 4;
        let base = arkret::MlsGroupValue {
            effective_scope: scope.clone(),
            genesis_event_ref: FIXTURE_EVENT_1.clone(),
            cipher_suite: arkret::NonEmptyString::new(
                "MLS_128_DHKEMX25519_AES128GCM_SHA256_Ed25519",
            )
            .unwrap(),
            current_mls_commit_event_ref: FIXTURE_EVENT_2.clone(),
            epoch: 1,
            current_key_access_revision: 0,
            covered_key_access_revision: 0,
            public_tree_ref: arkret::BlobRef::from_bytes(b"unused public tree"),
        };
        let sidecar_origin = test_sidecar_origin(accepted.event.actor_id.as_account_id().unwrap());
        let roster = ArkretMlsRosterMaterial {
            sidecar_origin: Some(sidecar_origin.clone()),
            request: arkret::MlsMemberRosterAuthorityReadRequestBody {
                effective_scope: scope.clone(),
                target_commit_event_ref: FIXTURE_EVENT_6.clone(),
                target_epoch: 2,
                caller_actor_id: delivery.recipient_actor_id,
                cursor: None,
            },
            pages: Vec::new(),
            recovery_material: Default::default(),
            genesis_material: arkret::MlsGroupStateMaterialResponseBody {
                effective_scope: scope.clone(),
                epoch: Default::default(),
                group_state_event_id: FIXTURE_EVENT_1.clone(),
                group_info_ref: arkret::BlobRef::from_bytes(b"missing"),
                group_info_base64url: Base64UrlString::new("bWlzc2luZw").unwrap(),
                ratchet_tree_ref: arkret::BlobRef::from_bytes(b"missing"),
                ratchet_tree_base64url: Base64UrlString::new("bWlzc2luZw").unwrap(),
            },
        };
        let error = reopened
            .install_accepted_mls_commit(&accepted_next, &base, &roster)
            .unwrap_err();
        assert!(
            error.to_string().contains("self MLS roster has no pages"),
            "{error:#}"
        );
        assert_eq!(std::fs::read(store.path()).unwrap(), stable);
        let restarted = FileArkretCryptoStore::for_account(home.path(), "retry", "bob");
        assert_eq!(
            restarted.load().unwrap().mls_group_states[alice_group.group_id().as_str()].epoch,
            1
        );
        let mut wrong_target = roster;
        wrong_target.request.target_commit_event_ref = FIXTURE_EVENT_2.clone();
        let error = restarted
            .install_accepted_mls_commit(&accepted_next, &base, &wrong_target)
            .unwrap_err();
        assert!(error.to_string().contains("exact accepted Commit target"));
        assert_eq!(std::fs::read(store.path()).unwrap(), stable);
    }

    #[test]
    fn native_sidecar_reply_encrypts_content_and_metadata_without_realm_policy() {
        // Real epoch-content sealing and checkpoint isolation; local root
        // selectors do not certify Station custody or Welcome acceptance.
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::for_account(home.path(), "c1", "agent");
        store.ensure_created().unwrap();
        let account =
            test_account("ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG");
        let endpoint = agent_mls_endpoint(
            account.principal_id.as_str(),
            "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1",
            FIXTURE_EVENT_9.as_str(),
        )
        .unwrap();
        let scope = ScopeRef::Realm {
            realm_id: arkret::RealmId::from_event_id(&FIXTURE_EVENT_1),
        };
        let actor = ActorId::account(account);
        let identity = codec_mls_identity(actor.clone(), endpoint, Some([27; 32])).unwrap();
        let mut group = identity.create_group(&scope).unwrap();
        group
            .install_local_creator_binding(actor.clone(), None)
            .unwrap();
        let group_id = group.group_id().to_string();
        let mut state = store.load().unwrap();
        group.persist_state(&mut state).unwrap();
        state.bootstrap.insert(
            group_id.clone(),
            ArkretBootstrapRecord {
                group_id: group_id.clone(),
                required_epoch: 0,
                local_epoch: Some(0),
                group_state_ref: Some(FIXTURE_EVENT_1.to_string()),
                action: MlsRecoveryAction::UseLocalState,
                updated_at: arkret_canonical::Timestamp::now(),
            },
        );
        let material = crate::arkret::crypto_fixture::local_material(
            &group,
            "ak.message.create",
            &FIXTURE_EVENT_1,
        )
        .unwrap();
        // Model owner recovery coverage for this private root. Ordinary Agent
        // messages have no personal backup and cannot provide this selector.
        let mut material = material;
        let backup = arkret::BackupId::new(arkret::new_prefixed_uuid7("ak:backup:")).unwrap();
        material.protection.backup_refs = vec![backup.clone()];
        let context = &material.content_context.root_context;
        state
            .sidecar_root_backups
            .insert(material.content_context.root_ref.clone(), backup);
        state.sidecar_content_strategies.insert(
            arkret::RealmId::from_event_id(&FIXTURE_EVENT_1),
            (
                test_account("ak:did_core:web:alice.example"),
                context.encryption_backup_strategy,
                context.backup_strategy_ref.clone(),
            ),
        );
        state
            .mls_station_currents
            .entry(group_id.clone())
            .or_default()
            .insert(
                0,
                arkret::MlsGroupValue {
                    effective_scope: scope.clone(),
                    genesis_event_ref: context.genesis_event_ref.clone(),
                    cipher_suite: arkret::NonEmptyString::new(context.cipher_suite.clone())
                        .unwrap(),
                    current_mls_commit_event_ref: FIXTURE_EVENT_1.clone(),
                    epoch: 0,
                    current_key_access_revision: 0,
                    covered_key_access_revision: 0,
                    public_tree_ref: arkret::BlobRef::from_bytes(b"fixture public tree"),
                },
            );
        state
            .realm_content_strategies
            .insert(FIXTURE_REALM.clone(), context.encryption_backup_strategy);
        let other_private = arkret::RealmId::from_event_id(&FIXTURE_EVENT_2);
        state.sidecar_content_strategies.insert(
            other_private.clone(),
            (
                test_account("ak:did_core:web:alice.example"),
                context.encryption_backup_strategy,
                other_private.event_id(),
            ),
        );
        store.save(&mut state).unwrap();
        let request = group
            .encrypt_payload(
                EventContentPreEncryptionHeader::reconstruct(
                    "1.0",
                    ContentBlock::MLS_CONTENT_TYPE,
                    EncryptedPayloadScheme::EpochContentAead,
                    scope.clone(),
                    "ak.message.create",
                    0,
                    FIXTURE_EVENT_1.clone(),
                    group.local_content_sender_domain().unwrap(),
                    EventContentRoutingContext::None,
                    material,
                )
                .unwrap(),
                br#"{"kind":"ak.content.text","body":"request"}"#,
            )
            .unwrap();
        store
            .try_decrypt_accepted_content_block_detailed(
                &CommittedEventRef {
                    event_id: FIXTURE_EVENT_2.clone(),
                    commit_id: arkret::StreamCommitId::from_digest([99; 32]),
                    stream_ref: arkret::StreamRef::from_scope(&scope, None).unwrap(),
                    stream_position: 1,
                },
                &request,
            )
            .unwrap();
        assert!(store.load().unwrap().realm_policies.is_empty());
        let content = serde_json::to_value(ContentBlock::text("private reply")).unwrap();
        let ArkretEncryptOutcome::Encrypted(encrypted_content) = store
            .encrypt_content_block_for_scope(
                &scope,
                &content,
                &crate::arkret::crypto_fixture::original(&scope, &actor),
            )
            .unwrap()
        else {
            panic!("native Sidecar content must always be encrypted");
        };
        let context = super::super::sidecar::SidecarExchangeContext {
            exchange_id: "controller.private_exchange~001==".to_owned(),
            request_event_id: FIXTURE_EVENT_2.to_string(),
            coordinator_assignment_event_id: Some(FIXTURE_EVENT_2.to_string()),
        };
        let metadata =
            super::super::sidecar::build_user_facing_response_metadata(&context).unwrap();
        let ArkretEncryptOutcome::Encrypted(encrypted_metadata) = store
            .encrypt_message_metadata_for_scope(
                &scope,
                &metadata,
                &crate::arkret::crypto_fixture::original(&scope, &actor),
            )
            .unwrap()
        else {
            panic!("native Sidecar metadata must always be encrypted");
        };
        for envelope in [
            encrypted_content.into_envelope(),
            encrypted_metadata.into_envelope(),
        ] {
            assert_eq!(
                envelope.encryption_context.group_state_ref(),
                &*FIXTURE_EVENT_1
            );
            let sender = group.local_content_sender_domain().unwrap();
            let header = envelope
                .reconstruct_pre_encryption_header(
                    EncryptedPayloadScheme::EpochContentAead,
                    scope.clone(),
                    "ak.message.create",
                    sender,
                    None,
                    arkret_models_crypto::EventContentMaterial::from_original(
                        &crate::arkret::crypto_fixture::original(&scope, &actor),
                        &envelope,
                        crate::arkret::crypto_fixture::local_material(
                            &group,
                            "ak.message.create",
                            &FIXTURE_EVENT_1,
                        )
                        .unwrap()
                        .content_context
                        .root_context,
                        group.local_content_endpoint().unwrap(),
                    )
                    .unwrap(),
                )
                .unwrap();
            assert_eq!(header.mls_group_id.as_str(), group_id);
            let payload =
                arkret::mls::encrypted_envelope_to_payload_with_verified_header(&envelope, header)
                    .unwrap();
            payload.verify_payload_digest().unwrap();
            assert!(
                !serde_json::to_string(&envelope)
                    .unwrap()
                    .contains(context.exchange_id.as_str())
            );
        }
        let other_scope = ScopeRef::Realm {
            realm_id: arkret::RealmId::from_event_id(&FIXTURE_EVENT_2),
        };
        assert!(matches!(
            store
                .encrypt_content_block_for_scope(
                    &other_scope,
                    &content,
                    &crate::arkret::crypto_fixture::original(&other_scope, &actor)
                )
                .unwrap(),
            ArkretEncryptOutcome::MissingRequiredGroupState { .. }
        ));
        assert!(matches!(
            store
                .encrypt_content_block_for_realm(
                    FIXTURE_REALM.as_str(),
                    &content,
                    &crate::arkret::crypto_fixture::original(
                        &ScopeRef::Realm {
                            realm_id: FIXTURE_REALM.clone()
                        },
                        &actor
                    )
                )
                .unwrap(),
            ArkretEncryptOutcome::PlaintextAllowed
        ));
    }

    #[test]
    fn sync_realm_policy_is_persisted() {
        let home = temp_home("policy");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "a1");
        let canonical_group_id = ScopeRef::Realm {
            realm_id: FIXTURE_REALM.clone(),
        }
        .canonical_mls_group_id()
        .unwrap()
        .to_string();
        let realms = json!({
            FIXTURE_REALM.as_str(): {
                "state": {
                    "realm": {
                        "content_encryption_floor": "e2ee_required",
                        "encryption_profile": "mls",
                        "mls_group_id": canonical_group_id
                    }
                }
            }
        });
        assert_eq!(
            store
                .update_realm_policies_from_sync(&realms)
                .expect("policy sync should persist"),
            1
        );
        let state = store.load().expect("state should load");
        let policy = state
            .realm_policies
            .get(FIXTURE_REALM.as_str())
            .expect("policy should be present");
        assert!(policy.requires_e2ee());
        assert_eq!(policy.group_id_for_realm().unwrap(), canonical_group_id);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn direct_conversation_sync_projection_persists_required_e2ee_policy() {
        let home = temp_home("direct-conversation-policy");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "a1");
        let realm_id = FIXTURE_REALM.as_str();
        let realms = json!({
            realm_id: {
                "state_at_window_start": {
                    "actor_profiles": {},
                    "realm_metadata": {
                        "title": "Direct conversation",
                        "purpose": "direct_conversation"
                    },
                    "e2ee_epoch": null
                }
            }
        });

        assert_eq!(
            store
                .update_realm_policies_from_sync(&realms)
                .expect("direct-conversation policy should persist"),
            1
        );
        let state = store.load().expect("state should load");
        let policy = state
            .realm_policies
            .get(realm_id)
            .expect("direct-conversation policy should be present");
        assert!(policy.requires_e2ee());
        assert_eq!(
            policy.group_id_for_realm().unwrap(),
            ScopeRef::Realm {
                realm_id: FIXTURE_REALM.clone()
            }
            .canonical_mls_group_id()
            .unwrap()
            .to_string()
        );
        assert_eq!(policy.encryption_profile.as_deref(), Some("mls_rfc9420"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn direct_conversation_policy_derives_canonical_group_id() {
        let realm_id = FIXTURE_REALM.as_str();
        let policy = ArkretRealmCryptoPolicy {
            realm_id: realm_id.to_owned(),
            content_encryption_floor: ArkretContentEncryptionFloor::E2eeRequired,
            encryption_profile: Some("mls_rfc9420".to_owned()),
            mls_group_id: None,
            source: "account_subscribe_direct_conversation".to_owned(),
            updated_at: arkret_canonical::Timestamp::now(),
        };
        assert_eq!(
            policy.group_id_for_realm().unwrap(),
            ScopeRef::Realm {
                realm_id: FIXTURE_REALM.clone()
            }
            .canonical_mls_group_id()
            .unwrap()
            .to_string()
        );
    }

    #[test]
    fn private_genesis_cannot_seed_ordinary_mls_current() {
        let home = temp_home("private-current-purpose");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "agent");
        let genesis = arkret::RealmGenesis::sidecar(
            arkret::GenesisSalt::generate().unwrap(),
            arkret::TrustDomainId::new("ak:trust_domain:station.example").unwrap(),
            arkret::SecurityClass::Standard,
            &arkret::AccountId::new(
                DidCoreId::new("ak:did_core:web:alice.example").unwrap(),
                DidCoreId::new("ak:did_core:web:station.example").unwrap(),
            ),
            FIXTURE_REALM_B.clone(),
            arkret::SidecarEncryptionMode::MlsRequired,
        )
        .unwrap();
        let entry = CurrentState::Value {
            selector: arkret::CurrentSelector::RealmGenesis,
            revision: arkret::CurrentRevision {
                commit_id: arkret::StreamCommitId::from_digest([3; 32]),
                stream_position: 0,
            },
            value: serde_json::to_value(genesis).unwrap(),
        };
        assert!(
            store
                .record_verified_mls_current_entries(&FIXTURE_REALM, Some(&FIXTURE_REALM), &[entry])
                .is_err()
        );
    }

    #[test]
    fn verified_direct_genesis_classifies_agent_chat_without_prejoin_history() {
        let home = temp_home("direct-current-purpose");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "agent");
        let genesis = arkret::RealmGenesis::new(
            arkret::RealmPurpose::DirectConversation,
            arkret::GenesisSalt::generate().unwrap(),
            arkret::TrustDomainId::new("ak:trust_domain:station.example").unwrap(),
            arkret::SecurityClass::Standard,
            DidCoreId::new("ak:did_core:web:station.example").unwrap(),
            arkret::JoinRule::Closed,
            arkret::HistoryAccess::SinceJoin,
            arkret::Discoverability::InviteOnly,
            None,
            None,
        )
        .unwrap();
        let entry = CurrentState::Value {
            selector: arkret::CurrentSelector::RealmGenesis,
            revision: arkret::CurrentRevision {
                commit_id: arkret::StreamCommitId::from_digest([3; 32]),
                stream_position: 0,
            },
            value: serde_json::to_value(genesis).unwrap(),
        };
        assert!(
            store
                .record_verified_mls_current_entries(
                    &FIXTURE_REALM,
                    Some(&FIXTURE_REALM_B),
                    std::slice::from_ref(&entry)
                )
                .is_err()
        );
        assert!(
            !store
                .realm_is_direct_conversation(FIXTURE_REALM.as_str())
                .unwrap()
        );
        store
            .record_verified_mls_current_entries(&FIXTURE_REALM, Some(&FIXTURE_REALM), &[entry])
            .unwrap();
        let reopened = FileArkretCryptoStore::for_account(&home, "c1", "agent");
        assert!(
            reopened
                .realm_is_direct_conversation(FIXTURE_REALM.as_str())
                .unwrap()
        );
        assert!(reopened.load().unwrap().realm_policies[FIXTURE_REALM.as_str()].requires_e2ee());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn realm_policy_rejects_noncanonical_group_id() {
        let home = temp_home("noncanonical-group-id");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "a1");
        let policy = ArkretRealmCryptoPolicy {
            realm_id: FIXTURE_REALM.as_str().to_owned(),
            content_encryption_floor: ArkretContentEncryptionFloor::E2eeRequired,
            encryption_profile: Some("mls_rfc9420".to_owned()),
            mls_group_id: Some("group1".to_owned()),
            source: "test".to_owned(),
            updated_at: arkret_canonical::Timestamp::now(),
        };
        assert!(policy.group_id_for_realm().is_err());
        assert!(store.upsert_realm_policy(policy).is_err());
        assert!(
            !store
                .load()
                .unwrap()
                .realm_policies
                .contains_key(FIXTURE_REALM.as_str())
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn missing_required_group_state_blocks_encryption() {
        let home = temp_home("encrypt-missing");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "a1");
        store
            .upsert_realm_policy(ArkretRealmCryptoPolicy {
                realm_id: FIXTURE_REALM.as_str().to_owned(),
                content_encryption_floor: ArkretContentEncryptionFloor::E2eeRequired,
                encryption_profile: Some("mls".to_owned()),
                mls_group_id: None,
                source: "test".to_owned(),
                updated_at: arkret_canonical::Timestamp::now(),
            })
            .expect("policy should persist");
        let outcome = store
            .encrypt_content_block_for_realm(
                FIXTURE_REALM.as_str(),
                &json!({"kind":"ak.content.text","body":"secret"}),
                &crate::arkret::crypto_fixture::original(
                    &ScopeRef::Realm {
                        realm_id: FIXTURE_REALM.clone(),
                    },
                    &ActorId::account(test_account("ak:did_core:web:alice.example")),
                ),
            )
            .expect("encryption decision should complete");
        assert_eq!(
            outcome,
            ArkretEncryptOutcome::MissingRequiredGroupState {
                realm_id: FIXTURE_REALM.as_str().to_owned(),
                group_id: ScopeRef::Realm {
                    realm_id: FIXTURE_REALM.clone()
                }
                .canonical_mls_group_id()
                .unwrap()
                .to_string()
            }
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn presence_rejects_another_stream_before_mutating_crypto_state() {
        let home = temp_home("presence-wrong-stream");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "agent");
        let event = EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [61; 32]);
        let realm_id = RealmId::from_event_id(&event);
        let other_realm = RealmId::from_event_id(&EventId::from_digest(
            arkret::canonical::DigestSuite::Sha256,
            [62; 32],
        ));
        let account = AccountId::new(
            DidCoreId::new("ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG")
                .unwrap(),
            DidCoreId::new("ak:did_core:web:station.example").unwrap(),
        );
        let key_ref = ArkretKeyRef::InlineSeedBase64 {
            value: base64::engine::general_purpose::STANDARD_NO_PAD.encode([42; 32]),
        };
        for stream_ref in [
            arkret::StreamRef::Realm {
                realm_id: other_realm,
            },
            arkret::StreamRef::RealmControl {
                realm_id: realm_id.clone(),
            },
        ] {
            let head = arkret::CommitStreamHead {
                stream_ref,
                stream_position: 3,
                commit_id: arkret::StreamCommitId::from_digest([45; 32]),
            };
            let error = store
                .seal_online_presence_signal(
                    realm_id.as_str(),
                    &account,
                    "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1",
                    &FIXTURE_EVENT_9,
                    &key_ref,
                    &head,
                    arkret_canonical::Timestamp::now(),
                )
                .unwrap_err();
            assert!(error.to_string().contains("another independent stream"));
            assert!(
                !store.path().exists(),
                "invalid head must not create or mutate persisted state"
            );
        }
    }

    #[test]
    fn presence_nonce_and_sequence_survive_reopen_and_reject_wrong_runtime() {
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::for_account(home.path(), "signal", "agent");
        store.ensure_created().unwrap();
        let account =
            test_account("ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG");
        let actor = ActorId::account(account.clone());
        let method = "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-1";
        let endpoint = agent_mls_endpoint(
            account.principal_id.as_str(),
            method,
            FIXTURE_EVENT_9.as_str(),
        )
        .unwrap();
        let scope = ScopeRef::Realm {
            realm_id: FIXTURE_REALM.clone(),
        };
        let identity = codec_mls_identity(actor.clone(), endpoint, Some([27; 32])).unwrap();
        let mut group = identity.create_group(&scope).unwrap();
        group.install_local_creator_binding(actor, None).unwrap();
        let mut state = store.load().unwrap();
        group.persist_state(&mut state).unwrap();
        state.realm_policies.insert(
            FIXTURE_REALM.to_string(),
            ArkretRealmCryptoPolicy {
                realm_id: FIXTURE_REALM.to_string(),
                content_encryption_floor: ArkretContentEncryptionFloor::E2eeRequired,
                encryption_profile: Some("mls_rfc9420".into()),
                mls_group_id: Some(group.group_id().to_string()),
                source: "accepted-native-fixture".into(),
                updated_at: arkret_canonical::Timestamp::now(),
            },
        );
        state.bootstrap.insert(
            group.group_id().to_string(),
            ArkretBootstrapRecord {
                group_id: group.group_id().to_string(),
                required_epoch: 0,
                local_epoch: Some(0),
                group_state_ref: Some(FIXTURE_EVENT_1.to_string()),
                action: MlsRecoveryAction::UseLocalState,
                updated_at: arkret_canonical::Timestamp::now(),
            },
        );
        store.save(&mut state).unwrap();
        let key_ref = ArkretKeyRef::InlineSeedBase64 {
            value: base64::engine::general_purpose::STANDARD_NO_PAD.encode([27; 32]),
        };
        let head = arkret::CommitStreamHead {
            stream_ref: arkret::StreamRef::Realm {
                realm_id: FIXTURE_REALM.clone(),
            },
            stream_position: 1,
            commit_id: arkret::StreamCommitId::from_digest([27; 32]),
        };
        let first = store
            .seal_online_presence_signal(
                FIXTURE_REALM.as_str(),
                &account,
                method,
                &FIXTURE_EVENT_9,
                &key_ref,
                &head,
                arkret_canonical::Timestamp::now(),
            )
            .unwrap();
        let reopened = FileArkretCryptoStore::for_account(home.path(), "signal", "agent");
        let second = reopened
            .seal_online_presence_signal(
                FIXTURE_REALM.as_str(),
                &account,
                method,
                &FIXTURE_EVENT_9,
                &key_ref,
                &head,
                arkret_canonical::Timestamp::now(),
            )
            .unwrap();
        assert_ne!(
            first.encrypted_payload.nonce,
            second.encrypted_payload.nonce
        );
        let authority = arkret_wire::StationSigningKey {
            actor: first.sender_actor_id.clone(),
            verification_method: first.proof.verification_method.clone(),
            authorization_ref: FIXTURE_EVENT_9.clone(),
            public_key_base64url: arkret_wire::Base64UrlString::new(arkret::base64url_encode(
                ed25519_dalek::SigningKey::from_bytes(&[27; 32])
                    .verifying_key()
                    .to_bytes(),
            ))
            .unwrap(),
        };
        let mut replay = arkret::AeadNonceReplayTracker::default();
        for (signal, expected) in [(&first, 0), (&second, 1)] {
            let plaintext = group
                .open_signal_envelope_with_station_key(
                    signal,
                    &authority,
                    FIXTURE_EVENT_1.as_str(),
                    &head.commit_id,
                    &mut replay,
                )
                .unwrap();
            let payload =
                arkret_models_collaboration::signal_plaintext::open_signal_plaintext(&plaintext)
                    .unwrap();
            assert_eq!(payload.signal_sequence().get(), expected);
        }
        let unchanged = std::fs::read(store.path()).unwrap();
        for (method, authorization) in [
            (
                "did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime-2",
                &*FIXTURE_EVENT_9,
            ),
            (method, &*FIXTURE_EVENT_2),
        ] {
            assert!(
                reopened
                    .seal_online_presence_signal(
                        FIXTURE_REALM.as_str(),
                        &account,
                        method,
                        authorization,
                        &key_ref,
                        &head,
                        arkret_canonical::Timestamp::now()
                    )
                    .is_err()
            );
            assert_eq!(std::fs::read(store.path()).unwrap(), unchanged);
        }
        let mut broken = reopened.load().unwrap();
        broken.signal_sequences.clear();
        reopened.save(&mut broken).unwrap();
        assert!(
            reopened
                .seal_online_presence_signal(
                    FIXTURE_REALM.as_str(),
                    &account,
                    method,
                    &FIXTURE_EVENT_9,
                    &key_ref,
                    &head,
                    arkret_canonical::Timestamp::now()
                )
                .is_err()
        );
    }

    #[test]
    fn bootstrap_plan_marks_key_backup_restore_needed() {
        let home = temp_home("bootstrap");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "a1");
        let record = store
            .plan_bootstrap_for_payload(
                "ak:did_core:webvh:z6mkfixturealice",
                "ak:device:01904100-0000-7000-8000-000000000001",
                &encrypted_payload(),
            )
            .expect("bootstrap plan should persist");
        assert!(matches!(
            record.action,
            MlsRecoveryAction::RequestEpochRecovery { .. }
        ));
        let state = store.load().expect("state should load");
        assert!(state.key_backup.restore_needed);
        assert_eq!(
            state.key_backup.last_needed_for_group_id,
            Some(encrypted_payload().group_id.to_string())
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn single_use_key_package_claim_rotates_local_cache() {
        let home = temp_home("kp-single-use");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "bob");
        let device = "ak:device:01904100-0000-7000-8000-00000000000e";
        let owner = human_originals(
            &DidCoreId::new("ak:did_core:web:station.example").unwrap(),
            DeviceId::new(device).unwrap(),
        );
        let store = store.with_runtime_endpoint(owner.endpoint_auth_bundle.clone());
        let first = store
            .ensure_mls_key_package(&owner.account, device, &owner.device_signing_key)
            .expect("single-use KeyPackage should be created");

        let claim_id = "ak:keypackage_claim:01904100-0000-7000-8000-000000000019";
        let claimed = store
            .mark_mls_key_package_claimed(first.keypackage_ref.as_str(), claim_id)
            .expect("claim marker should persist")
            .expect("KeyPackage should be found");
        assert_eq!(claimed.state, MlsKeyPackageState::Claimed);
        assert_eq!(claimed.claim_id.as_deref(), Some(claim_id));

        let rotated = store
            .ensure_mls_key_package(&owner.account, device, &owner.device_signing_key)
            .expect("claimed single-use KeyPackage should rotate");
        assert_ne!(rotated.keypackage_id, first.keypackage_id);
        assert_eq!(rotated.state, MlsKeyPackageState::Published);
        assert!(!rotated.last_resort);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn claimed_key_package_record_can_feed_group_add_member() {
        let home = temp_home("kp-claim-record");
        let bob_store = FileArkretCryptoStore::for_account(&home, "c1", "bob");
        let bob_device = "ak:device:01904100-0000-7000-8000-00000000000e";
        let issuer_seed = [49; 32];
        let issuer_key = ed25519_dalek::SigningKey::from_bytes(&issuer_seed);
        let mb = arkret::canonical::ed25519_pubkey_to_did_key_multibase(
            issuer_key.verifying_key().as_bytes(),
        );
        let did = arkret::Did::new(format!("did:key:{mb}")).unwrap();
        let method = format!("{did}#{mb}");
        let owner = human_originals(
            &arkret::project_did_to_core_id(&did).unwrap(),
            DeviceId::new(bob_device).unwrap(),
        );
        let account = owner.account.clone();
        let bob_store = bob_store.with_runtime_endpoint(owner.endpoint_auth_bundle.clone());
        let mut bob_key_package = bob_store
            .ensure_mls_key_package(&account, bob_device, &owner.device_signing_key)
            .unwrap();
        let claim_id = "ak:keypackage_claim:01904100-0000-7000-8000-000000000019";
        bob_key_package.claim_id = Some(claim_id.to_owned());
        let scope = ScopeRef::Realm {
            realm_id: FIXTURE_REALM.clone(),
        };
        let claim = KeyPackageClaimRecord {
            claim_attestation: signed_test_claim(
                &bob_key_package,
                &bob_key_package.actor_id,
                &scope,
                &FIXTURE_EVENT_9,
                &issuer_seed,
                &method,
            ),
            claim_id: claim_id.to_owned(),
            keypackage_ref: bob_key_package.keypackage_ref.to_string(),
            actor_id: bob_key_package.actor_id.clone(),
            principal_id: account.principal_id.clone(),
            device_id: Some(DeviceId::new(bob_device.to_owned()).unwrap()),
            agent_id: None,
            agent_verification_method: None,
            keypackage: bob_key_package.keypackage.clone(),
            capabilities: bob_key_package.capabilities.clone(),
            device_authorize_event_id: Some(
                EventId::new(FIXTURE_EVENT_9.as_str().to_owned()).unwrap(),
            ),
            agent_key_authorize_event_id: None,
            expires_at: arkret_canonical::Timestamp::now()
                + jiff::SignedDuration::from_hours((1) * 24),
            revocation_status: Some("active".to_owned()),
            last_resort: Some(false),
        };

        let claimed = mls_key_package_record_from_claim(&claim)
            .expect("claim record should project to local MLS record");
        assert_eq!(claimed.state, MlsKeyPackageState::Claimed);
        assert_eq!(claimed.claim_id.as_deref(), Some(claim.claim_id.as_str()));
        assert_eq!(claimed.keypackage_ref, bob_key_package.keypackage_ref);
        assert_eq!(claimed.cipher_suites, bob_key_package.cipher_suites);
        assert_eq!(claimed.actor_id, claim.actor_id);
        let mut wrong_principal = claim.clone();
        wrong_principal.principal_id = DidCoreId::new("ak:did_core:web:other.example").unwrap();
        assert!(mls_key_package_record_from_claim(&wrong_principal).is_err());
        let mut invalid_keypackage = claim;
        invalid_keypackage.keypackage = "AQ".to_owned();
        assert!(mls_key_package_record_from_claim(&invalid_keypackage).is_err());

        let alice = new_human_mls_identity(
            DidCoreId::new("ak:did_core:webvh:z6mkfixturealice".to_owned()).unwrap(),
            DeviceId::new("ak:device:01904100-0000-7000-8000-000000000006".to_owned()).unwrap(),
        )
        .unwrap();
        let mut alice_group = alice
            .create_group(&ScopeRef::Realm {
                realm_id: FIXTURE_CLAIM_REALM.clone(),
            })
            .unwrap();
        let binding = arkret::MlsGovernanceBindingPayload::new(
            ScopeRef::Realm {
                realm_id: FIXTURE_CLAIM_REALM.clone(),
            },
            Some(FIXTURE_EVENT_1.clone()),
            0,
            1,
            0,
        )
        .unwrap();
        let add = alice_group
            .add_member_with_governance_binding(&claimed, &binding)
            .expect("claimed KeyPackage should add to MLS group");
        assert!(matches!(
            &add.welcome.recipient,
            MlsEndpointIdentity::HumanDevice { principal_id, device_id, .. }
                if principal_id.as_str() == account.principal_id.as_str() && device_id.as_str() == bob_device
        ));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn completed_welcome_retains_replay_identity_and_replenishment_keeps_old_package() {
        let home = temp_home("welcome-replay-inventory");
        let store = FileArkretCryptoStore::for_account(&home, "c1", "bob");
        let device = "ak:device:01904100-0000-7000-8000-00000000000e";
        let owner = human_originals(
            &DidCoreId::new("ak:did_core:web:station.example").unwrap(),
            DeviceId::new(device).unwrap(),
        );
        let account = owner.account.clone();
        let store = store.with_runtime_endpoint(owner.endpoint_auth_bundle.clone());
        let package = store
            .ensure_mls_key_package(&account, device, &owner.device_signing_key)
            .unwrap();
        let claim = "ak:keypackage_claim:01904100-0000-7000-8000-000000000019";
        store
            .mark_mls_key_package_claimed(package.keypackage_ref.as_str(), claim)
            .unwrap();
        let scope = arkret::ScopeRef::Realm {
            realm_id: RealmId::from_event_id(&EventId::from_digest(
                arkret::canonical::DigestSuite::Sha256,
                [33; 32],
            )),
        };
        let identity = ArkretMlsIdentity::new_human_device(
            ActorId::account(account.clone()),
            owner.device_id.clone(),
            ArkretMlsSigner::from_ed25519_signing_key(owner.device_signing_key.clone()),
        )
        .unwrap();
        let receipt = identity
            .sign_recipient_mls_durable_receipt(arkret::RecipientMlsDurableReceipt {
                claim_id: arkret::identifiers::KeypackageClaimId::new(claim).unwrap(),
                domain: arkret::NonEmptyString::new("ak.mls.recipient_durable_receipt.v1").unwrap(),
                claim_request_token: arkret::Base64UrlString::new("Y2xhaW0tcmVxdWVzdC1pZC0x")
                    .unwrap(),
                keypackage_ref: arkret::NonEmptyString::new(package.keypackage_ref.as_str())
                    .unwrap(),
                recipient: arkret::RecipientMlsDurableSigner::Device {
                    recipient_account_id: account.clone(),
                    recipient_device_id: owner.device_id.clone(),
                    device_verification_method: owner.device_verification_method.clone(),
                },
                recipient_id: account.station_id.clone(),
                effective_scope: scope.clone(),
                mls_epoch: 1,
                welcome_ref: arkret::identifiers::MlsWelcomeDeliveryId::new(
                    "ak:mls_welcome_delivery:01904100-0000-7000-8000-000000000007",
                )
                .unwrap(),
                welcome_digest: arkret::Hash::new(format!("sha256:{}", "11".repeat(32))).unwrap(),
                durable_at: arkret_canonical::Timestamp::now(),
                signature: arkret::KeyOperationSignature {
                    kid: arkret::NonEmptyString::new(owner.device_verification_method.as_str())
                        .unwrap(),
                    signature_algorithm: None,
                    signature: arkret::Base64UrlString::new("AA").unwrap(),
                },
            })
            .unwrap();
        let binding = ArkretMlsWelcomeConsumeBinding {
            keypackage_ref: package.keypackage_ref.to_string(),
            claim_id: claim.to_owned(),
            welcome_ref: Some(receipt.welcome_ref.to_string()),
            realm_id: None,
            strand_id: None,
            mls_group_id: scope.canonical_mls_group_id().unwrap().to_string(),
            epoch: 1,
            group_state_ref: None,
            recipient_durable_receipt: Some(receipt),
            verified_leaf_bindings: Vec::new(),
        };
        let mut state = store.load().unwrap();
        state
            .mls_welcome_consume_bindings
            .insert(binding.cache_key(), binding.clone());
        store.save(&mut state).unwrap();
        assert_eq!(
            store.pending_mls_welcome_consume_bindings().unwrap().len(),
            1
        );
        let mut unrelated = binding.clone();
        unrelated
            .recipient_durable_receipt
            .as_mut()
            .unwrap()
            .welcome_digest = arkret::Hash::new(format!("sha256:{}", "33".repeat(32))).unwrap();
        assert!(store.mark_mls_key_package_consumed(&unrelated).is_err());
        let mut unrelated = binding.clone();
        unrelated.claim_id = "ak:keypackage_claim:01904100-0000-7000-8000-000000000020".to_owned();
        assert!(store.mark_mls_key_package_consumed(&unrelated).is_err());
        assert_eq!(
            store.pending_mls_welcome_consume_bindings().unwrap().len(),
            1
        );
        store.mark_mls_key_package_consumed(&binding).unwrap();
        store.mark_mls_key_package_consumed(&binding).unwrap();
        let next = store
            .ensure_mls_key_package(&account, device, &owner.device_signing_key)
            .unwrap();
        assert_ne!(next.keypackage_ref, package.keypackage_ref);
        let reopened = FileArkretCryptoStore::for_account(&home, "c1", "bob");
        assert!(
            reopened
                .pending_mls_welcome_consume_bindings()
                .unwrap()
                .is_empty()
        );
        let state = reopened.load().unwrap();
        assert!(
            state
                .mls_welcome_consume_bindings
                .contains_key(&binding.cache_key())
        );
        assert!(
            state
                .mls_key_packages
                .values()
                .any(|record| record.keypackage_ref == package.keypackage_ref
                    && record.state == MlsKeyPackageState::Consumed)
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod native_crypto_process_tests {
    use super::*;
    const CHILD: &str =
        "arkret::crypto_state::native_crypto_process_tests::native_crypto_process_writer";
    #[test]
    fn native_crypto_process_writer() {
        let Ok(home) = std::env::var("SAVFOX_CRYPTO_PROCESS_TEST_HOME") else {
            return;
        };
        let label = std::env::var("SAVFOX_CRYPTO_PROCESS_TEST_LABEL").unwrap();
        let store =
            FileArkretCryptoStore::new(Path::new(&home), "account:process:shared".to_owned());
        let guard = store.acquire_mutation().unwrap();
        let mut state = store.load().unwrap();
        // Both children must retain their RMW lock while they deliberately
        // overlap. Losing one update is observable in the cold parent reader.
        std::thread::sleep(std::time::Duration::from_millis(100));
        state.realm_authority_refs.insert(label, Vec::new());
        store.save(&mut state).unwrap();
        drop(guard);
    }
    #[test]
    fn native_crypto_two_process_rmw_and_cold_read_preserve_both_updates() {
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::new(home.path(), "account:process:shared".to_owned());
        store.ensure_created().unwrap();
        let exe = std::env::current_exe().unwrap();
        let spawn = |label| {
            std::process::Command::new(&exe)
                .args(["--exact", CHILD])
                .env("SAVFOX_CRYPTO_PROCESS_TEST_HOME", home.path())
                .env("SAVFOX_CRYPTO_PROCESS_TEST_LABEL", label)
                .spawn()
                .unwrap()
        };
        let mut a = spawn("first");
        let mut b = spawn("second");
        assert!(a.wait().unwrap().success());
        assert!(b.wait().unwrap().success());
        drop(store);
        let cold = FileArkretCryptoStore::new(home.path(), "account:process:shared".to_owned());
        let state = cold.load().unwrap();
        assert!(state.realm_authority_refs.contains_key("first"));
        assert!(state.realm_authority_refs.contains_key("second"));
        assert_eq!(state.generation, 3);
    }
    #[test]
    fn native_crypto_nested_guard_keeps_outer_os_lock() {
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::new(home.path(), "account:process:nested".to_owned());
        let outer = store.acquire_mutation().unwrap();
        let mut state = store.load().unwrap();
        store.save(&mut state).unwrap();
        let contender = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(store.path().with_extension("lock"))
            .unwrap();
        assert!(contender.try_lock().is_err());
        drop(outer);
        contender.try_lock().unwrap();
        assert_eq!(state.generation, 1);
    }
    #[test]
    fn native_owner_lease_blocks_erase_but_not_crypto_rmw() {
        let home = tempfile::tempdir().unwrap();
        let store = FileArkretCryptoStore::new(home.path(), "account:process:owner".into());
        let owner = store.try_acquire_native_owner().unwrap();
        assert!(store.try_acquire_native_owner().is_err());
        // Independent short RMW is available to the UI sender while native
        // listens; a lifecycle lease must not monopolize the ratchet lock.
        store.ensure_created().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let erase_store = store.clone();
        let erase = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let lease = erase_store.acquire_native_owner_for_unbind().unwrap();
            acquired_tx.send(()).unwrap();
            erase_store.delete_persisted().unwrap();
            drop(lease);
        });
        started_rx.recv().unwrap();
        assert!(acquired_rx.try_recv().is_err());
        assert!(store.path().exists());
        drop(owner);
        acquired_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        erase.join().unwrap();
        assert!(!store.path().exists());
        let reopened = store.try_acquire_native_owner().unwrap();
        drop(reopened);
    }
}
