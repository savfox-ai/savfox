//! History request/key custody uses the same encrypted, cross-process atomic file.
use std::future::Future;
use std::pin::Pin;

use arkret::EventPayloadExt as _;
use garth::mls::content_history::{
    HistoryExchangeVault, PendingHistoryRequest, RetainedHistoryContentKey,
    RetainedHistoryKeyContext,
};
use garth::{SecureKeyStore, SecureKeyStoreBackendInfo, SecureKeyStoreError, SecureKeyStoreResult};

use super::*;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct HistorySecret(Vec<u8>);
impl std::fmt::Debug for HistorySecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}
impl Drop for HistorySecret {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.0.zeroize();
    }
}
type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = SecureKeyStoreResult<T>> + Send + 'a>>;
fn storage(error: anyhow::Error) -> SecureKeyStoreError {
    SecureKeyStoreError::Backend(error.to_string())
}

impl SecureKeyStore for FileArkretCryptoStore {
    fn store_secret_bytes(&self, key: &str, value: &[u8]) -> SecureKeyStoreResult<()> {
        let _guard = self.acquire_mutation().map_err(storage)?;
        let mut state = self.load().map_err(storage)?;
        state
            .history_secrets
            .insert(key.into(), HistorySecret(value.to_vec()));
        self.save(&mut state).map_err(storage)
    }
    fn get_secret_bytes(&self, key: &str) -> SecureKeyStoreResult<Option<arkret::KeyBytes>> {
        Ok(self
            .load()
            .map_err(storage)?
            .history_secrets
            .get(key)
            .map(|v| arkret::KeyBytes::new(v.0.clone())))
    }
    fn read_secret_bytes_durable<'a>(
        &'a self,
        key: &'a str,
    ) -> StoreFuture<'a, Option<arkret::KeyBytes>> {
        let result = self.get_secret_bytes(key);
        Box::pin(async move { result })
    }
    fn store_secret_bytes_durable<'a>(
        &'a self,
        key: &'a str,
        value: &'a [u8],
    ) -> StoreFuture<'a, ()> {
        let result = self.store_secret_bytes(key, value);
        Box::pin(async move { result })
    }
    fn compare_exchange_secret_bytes_durable<'a>(
        &'a self,
        key: &'a str,
        expected: Option<&'a [u8]>,
        replacement: &'a [u8],
    ) -> StoreFuture<'a, bool> {
        let result = (|| {
            let _guard = self.acquire_mutation().map_err(storage)?;
            let mut state = self.load().map_err(storage)?;
            if state.history_secrets.get(key).map(|v| v.0.as_slice()) != expected {
                return Ok(false);
            }
            state
                .history_secrets
                .insert(key.into(), HistorySecret(replacement.to_vec()));
            self.save(&mut state).map_err(storage)?;
            Ok(true)
        })();
        Box::pin(async move { result })
    }
    fn delete_secret(&self, key: &str) -> SecureKeyStoreResult<()> {
        let _guard = self.acquire_mutation().map_err(storage)?;
        let mut state = self.load().map_err(storage)?;
        state.history_secrets.remove(key);
        self.save(&mut state).map_err(storage)
    }
    fn list_secret_keys(&self, prefix: Option<&str>) -> SecureKeyStoreResult<Vec<String>> {
        Ok(self
            .load()
            .map_err(storage)?
            .history_secrets
            .keys()
            .filter(|k| prefix.is_none_or(|p| k.starts_with(p)))
            .cloned()
            .collect())
    }
    fn backend_info(&self) -> SecureKeyStoreBackendInfo {
        SecureKeyStoreBackendInfo {
            name: "savfox-encrypted-crypto-state",
            hardware_backed: false,
            exportable: true,
        }
    }
}

impl FileArkretCryptoStore {
    /// Expiry removes private request custody even when a conversation stays
    /// hot and no new history request is needed. CAS preserves a concurrent
    /// replacement request and retains the original public metadata.
    pub async fn expire_history_requests(&self, now: Timestamp) -> anyhow::Result<()> {
        for key in self.list_secret_keys(Some("history-request/v1/"))? {
            let Some(bytes) = self.read_secret_bytes_durable(&key).await? else {
                continue;
            };
            let pending: PendingHistoryRequest = serde_json::from_slice(bytes.as_slice())?;
            if !pending.has_private_key() {
                continue;
            }
            let request = pending.event().as_mls_history_request()?;
            if request.expires_at > now {
                continue;
            }
            let vault = HistoryExchangeVault::new(
                self,
                &request.recipient.actor_id,
                &request.recipient.endpoint,
            );
            vault
                .consume_request(&pending.event().scope_ref, &pending.event().event_id)
                .await?;
        }
        Ok(())
    }

    pub fn history_root_context(
        &self,
        scope: &ScopeRef,
        epoch: u64,
        group_state: &EventId,
    ) -> anyhow::Result<(
        arkret::MlsGroupValue,
        arkret_models_crypto::ContentRootContext,
    )> {
        anyhow::ensure!(
            matches!(scope, ScopeRef::Realm { .. }),
            "ordinary history requires Realm scope"
        );
        let state = self.load()?;
        let current = state
            .mls_station_currents
            .get(scope.canonical_mls_group_id()?.as_str())
            .and_then(|epochs| epochs.last_key_value())
            .map(|(_, v)| v.clone())
            .context("history current group missing")?;
        anyhow::ensure!(current.epoch >= epoch, "history epoch exceeds current");
        let (strategy, backup_strategy_ref) = super::content_strategy(&state, scope)?;
        let context = arkret_models_crypto::ContentRootContext {
            effective_scope: scope.clone(),
            genesis_event_ref: current.genesis_event_ref.clone(),
            epoch,
            group_state_ref: group_state.clone(),
            cipher_suite: current.cipher_suite.as_str().into(),
            encryption_backup_strategy: strategy,
            backup_strategy_ref,
        };
        context.validate()?;
        Ok((current, context))
    }

    pub(super) fn retained_history_material(
        &self,
        input: &super::super::ArkretEventContent,
    ) -> anyhow::Result<Option<arkret_models_crypto::EventContentMaterial>> {
        Ok(self
            .retained_history_key(input)?
            .and_then(|key| match &key.context {
                RetainedHistoryKeyContext::Body { material } => Some(material.clone()),
                _ => None,
            }))
    }

    pub(crate) fn retained_history_key(
        &self,
        input: &super::super::ArkretEventContent,
    ) -> anyhow::Result<Option<RetainedHistoryContentKey>> {
        use arkret::EventContentEnvelopesExt as _;
        let state = self.load()?;
        let Some(group) = state.mls_group_states.get(input.group_id.as_str()) else {
            return Ok(None);
        };
        let endpoint = match &group.endpoint {
            arkret::MlsEndpointIdentity::AgentRuntime {
                verification_method,
                ..
            } => arkret::EndpointId::AgentRuntime {
                verification_method: verification_method.clone(),
            },
            _ => return Ok(None),
        };
        let vault = HistoryExchangeVault::new(self, &group.actor_id, &endpoint);
        for slot in input.original.event_content_envelopes()? {
            if slot.envelope != input.envelope {
                continue;
            }
            if let Some(key) = vault.cached_key(&input.original.event_id, &slot.content_path)? {
                let RetainedHistoryKeyContext::Body { material } = &key.context else {
                    continue;
                };
                anyhow::ensure!(
                    material.outer_event
                        == arkret_models_crypto::EventContentMaterial::outer_event_for(
                            &input.original
                        )?,
                    "history material differs from signed original"
                );
                return Ok(Some(key));
            }
        }
        Ok(None)
    }

    pub fn verify_history_decryption(
        &self,
        reference: &CommittedEventRef,
        input: &super::super::ArkretEventContent,
        material: arkret_models_crypto::EventContentMaterial,
        key: &[u8],
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            reference.event_id == input.original.event_id,
            "history source differs"
        );
        let payload = input.resolve(material.clone())?;
        let key: &[u8; 16] = key.try_into()?;
        let bytes = zeroize::Zeroizing::new(
            arkret::crypto::content_history::open_content_from_granted_key(
                key,
                &payload.pre_encryption_header,
                &payload.ciphertext,
            )?,
        );
        let _: Value = serde_json::from_slice(&bytes)?;
        Ok(())
    }

    /// Only reuse an authenticated decryption of this exact accepted original.
    /// Do not mutate the live group or depend on the delivery ledger for text.
    pub(crate) fn open_verified_history(
        &self,
        reference: &CommittedEventRef,
        input: &super::super::ArkretEventContent,
    ) -> anyhow::Result<Option<Value>> {
        use sha2::Digest as _;
        anyhow::ensure!(
            reference.event_id == input.original.event_id
                && reference.stream_ref == input.original.stream_ref()?,
            "history reference mismatch"
        );
        let state = self.load()?;
        for (digest, cached) in &state.accepted_decryptions {
            if &cached.accepted_ref != reference {
                continue;
            }
            let Some(material) = &cached.authenticated_material else {
                continue;
            };
            let payload = input.resolve(material.clone())?;
            let key = hex::encode(sha2::Sha256::digest(serde_json::to_vec(&(
                reference, &payload,
            ))?));
            if &key == digest {
                return Ok(Some(cached.content.clone()));
            }
        }
        if let Some(body) = self.decrypt_retained_history(reference, input)? {
            return Ok(Some(body));
        }
        // Epoch AEAD is independently readable for a verified current group.
        // Open on a disposable copy, including our own confirmed replies.
        let Some(record) = state.mls_group_states.get(input.group_id.as_str()) else {
            return Ok(None);
        };
        let mut group = ArkretMlsGroup::restore_from_state_record(record)?;
        if input.epoch != group.epoch() {
            return Ok(None);
        }
        let payload = self.resolve_event_content(input)?;
        let plaintext = zeroize::Zeroizing::new(group.decrypt_payload(&payload)?);
        Ok(Some(serde_json::from_slice(&plaintext)?))
    }

    pub(crate) fn decrypt_retained_history(
        &self,
        reference: &CommittedEventRef,
        input: &super::super::ArkretEventContent,
    ) -> anyhow::Result<Option<Value>> {
        let Some(key) = self.retained_history_key(input)? else {
            return Ok(None);
        };
        anyhow::ensure!(
            key.source == *reference,
            "history custody differs from the native original Commit"
        );
        let RetainedHistoryKeyContext::Body { material } = &key.context else {
            return Ok(None);
        };
        let payload = input.resolve(material.clone())?;
        let secret = key.key()?;
        let bytes = zeroize::Zeroizing::new(
            arkret::crypto::content_history::open_content_from_granted_key(
                secret.as_slice().try_into()?,
                &payload.pre_encryption_header,
                &payload.ciphertext,
            )?,
        );
        Ok(Some(serde_json::from_slice(&bytes)?))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn expired_history_private_keys_are_removed_on_reopen_without_consuming_live_requests() {
        let home = tempfile::tempdir().unwrap();
        let keyring = Arc::new(savfox_keyring_store::tests::MockKeyringStore::default());
        let open = || {
            FileArkretCryptoStore::new(home.path(), "history-expiry".into())
                .with_keyring_store(keyring.clone())
        };
        let store = open();
        let id = |seed| EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [seed; 32]);
        let scope = ScopeRef::realm(RealmId::from_event_id(&id(17)));
        let actor = ActorId::account(arkret::AccountId::new(
            DidCoreId::new("ak:did_core:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG")
                .unwrap(),
            DidCoreId::new("ak:did_core:web:station.example").unwrap(),
        ));
        let method =
            arkret::DidUrl::new("did:key:z6MksUjeM2FVUnipsFW6Q4p9TZe6eXooex5LBzAWe988QSPG#runtime")
                .unwrap();
        let endpoint = arkret::EndpointId::AgentRuntime {
            verification_method: method.clone(),
        };
        let signing = ed25519_dalek::SigningKey::from_bytes(&[81; 32]);
        let hpke = arkret_crypto::hpke::generate_x25519_keypair().unwrap();
        let at: Timestamp = "2026-12-05T00:00:00Z".parse().unwrap();
        let request = arkret_models_crypto::HistoryRequest {
            recipient: arkret_models_crypto::ContentEndpoint {
                actor_id: actor.clone(),
                endpoint: endpoint.clone(),
                authorization_event_ref: id(45),
                signature_key_base64url: arkret::canonical::base64url_encode(
                    signing.verifying_key().as_bytes(),
                ),
            },
            recipient_hpke_key_base64url: arkret::canonical::base64url_encode(hpke.public_key()),
            history_cut: CommittedEventRef {
                event_id: id(12),
                commit_id: arkret::StreamCommitId::from_digest([7; 32]),
                stream_ref: arkret::StreamRef::from_scope(&scope, None).unwrap(),
                stream_position: 0,
            },
            expires_at: at + jiff::SignedDuration::from_secs(600),
            current_list_space_ids: None,
        };
        let mut authored = arkret::TypedEventDraft::<arkret::event_spec::MlsHistoryRequest>::new(
            scope.clone(),
            actor.clone(),
            request,
        )
        .unwrap()
        .author_with_digest_suite(at, arkret::canonical::DigestSuite::Sha256)
        .unwrap();
        let signer = arkret::signatures::Ed25519DetachedJwsSigner::new(signing, method.as_str());
        crate::arkret::outbound::sign_outbound_event(&mut authored, &signer).unwrap();
        let original = authored.into_event();
        HistoryExchangeVault::new(&store, &actor, &endpoint)
            .freeze_request(
                PendingHistoryRequest::new(original.clone(), hpke.private_key()).unwrap(),
                at,
            )
            .await
            .unwrap();
        store
            .expire_history_requests(at + jiff::SignedDuration::from_secs(599))
            .await
            .unwrap();
        assert!(
            HistoryExchangeVault::new(&open(), &actor, &endpoint)
                .request(&scope)
                .await
                .unwrap()
                .unwrap()
                .has_private_key()
        );
        open()
            .expire_history_requests(at + jiff::SignedDuration::from_secs(600))
            .await
            .unwrap();
        let reopened = open();
        let expired = HistoryExchangeVault::new(&reopened, &actor, &endpoint)
            .request(&scope)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(expired.event(), &original);
        assert!(!expired.has_private_key());
    }

    #[tokio::test]
    async fn local_history_vault_survives_reopen_and_competing_writers() {
        let home = tempfile::tempdir().unwrap();
        let keyring = Arc::new(savfox_keyring_store::tests::MockKeyringStore::default());
        let open = || {
            FileArkretCryptoStore::new(home.path(), "history-test".into())
                .with_keyring_store(keyring.clone())
        };
        let first = open();
        assert!(
            first
                .compare_exchange_secret_bytes_durable("history-request/v1/test", None, b"original")
                .await
                .unwrap()
        );
        let second = open();
        assert_eq!(
            second
                .read_secret_bytes_durable("history-request/v1/test")
                .await
                .unwrap()
                .unwrap()
                .as_slice(),
            b"original"
        );
        assert!(
            !second
                .compare_exchange_secret_bytes_durable("history-request/v1/test", None, b"wrong")
                .await
                .unwrap()
        );
        let (a, b) = (first.clone(), second.clone());
        let runtime = tokio::runtime::Handle::current();
        let tasks = [(a, b"winner-a".as_slice()), (b, b"winner-b".as_slice())]
            .into_iter()
            .map(|(store, value)| {
                let runtime = runtime.clone();
                std::thread::spawn(move || {
                    runtime
                        .block_on(store.compare_exchange_secret_bytes_durable(
                            "history-request/v1/test",
                            Some(b"original"),
                            value,
                        ))
                        .unwrap()
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(
            tasks
                .into_iter()
                .map(|t| usize::from(t.join().unwrap()))
                .sum::<usize>(),
            1
        );
        let saved = open()
            .get_secret_bytes("history-request/v1/test")
            .unwrap()
            .unwrap();
        assert!([b"winner-a".as_slice(), b"winner-b".as_slice()].contains(&saved.as_slice()));
        let raw = std::fs::read_to_string(&first.path).unwrap();
        assert!(!raw.contains("winner"));
        assert!(!format!("{:?}", first.load().unwrap()).contains("winner"));
    }
}
