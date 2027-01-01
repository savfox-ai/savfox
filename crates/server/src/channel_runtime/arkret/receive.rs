//! Agent endpoint delivery and independently authorized Commit stream tails.
//!
//! Exact Direct coordinates and authenticated participation hints identify
//! candidate sessions without human-device payloads. Queue pulls verify Welcomes;
//! bounded scans follow only durably installed scopes (`client-sync.md` 5/10).

use super::*;

#[derive(serde::Serialize, serde::Deserialize)]
struct StreamCheckpoint {
    // Freeze the post-consume cut. A busy conversation must not move the
    // Welcome ACK boundary on every retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    welcome_target: Option<arkret::CommitStreamHead>,
    head: arkret::CommitStreamHead,
    baseline_through: u64,
}

/// The first trigger boundary is the accepted Welcome Add, never a later
/// snapshot head: the user's first message can already follow that Add before
/// the runtime has finished joining. Persist before ACK and never rewind.
pub(super) async fn seed_welcome_checkpoint(
    http: &ArkretHttpClient,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    welcome: &arkret::MlsWelcomeDelivery,
    accepted: &arkret::CommittedEventFullView,
) -> anyhow::Result<bool> {
    let stream_ref = arkret::StreamRef::from_scope(&welcome.effective_scope, None)?;
    let scope = garth::CursorScope::CommitStream {
        service_id: account_subscription_service_id(channel, account)?,
        stream_ref: stream_ref.clone(),
    };
    let floor = accepted.commit.stream_position;
    let private_head = if let arkret::StreamRef::Realm { realm_id } = &stream_ref
        && realm_id != http.content_project()?
    {
        let snapshot = http.own_station()?.snapshot_head(&stream_ref).await?;
        garth::own_station_results::consume_bound_snapshot(&snapshot, &stream_ref)?;
        let cut = snapshot.value()?;
        anyhow::ensure!(
            cut.retention_and_history_floor
                .stream_floors
                .iter()
                .any(|f| f.stream_ref == stream_ref && f.oldest_position == floor),
            "Welcome no longer matches the current Sidecar admission"
        );
        let head = cut
            .visible_stream_heads
            .iter()
            .find(|h| h.stream_ref == stream_ref)
            .context("Welcome has no effective Sidecar head")?;
        anyhow::ensure!(
            head.stream_position > floor
                || (head.stream_position == floor && head.commit_id == accepted.commit.commit_id),
            "Sidecar head is below or conflicts with the Welcome Add"
        );
        Some(head.clone())
    } else {
        None
    };
    let (checkpoints, pending) = account_store.scan_checkpoints().await?;
    if let Some(saved) = checkpoints.get(&scope) {
        let Some(head) = &private_head else {
            return Ok(true);
        };
        let previous: StreamCheckpoint = serde_json::from_str(saved)?;
        if resume_welcome_checkpoint(&previous, &stream_ref, floor, &accepted.commit.commit_id)? {
            // The ordinary receive pass persists the tail and its inbox in
            // one write. A cursor advance alone cannot acknowledge decryption.
            return Ok(welcome_caught_up(
                &previous,
                head,
                floor,
                pending.contains(&scope),
            ));
        }
    }
    verify_checkpoint_row(
        http.own_station()?,
        &stream_ref,
        accepted,
        private_head.is_some(),
    )
    .await?;
    let checkpoint = StreamCheckpoint {
        welcome_target: private_head.clone(),
        head: arkret::CommitStreamHead {
            stream_ref,
            stream_position: accepted.commit.stream_position,
            commit_id: accepted.commit.commit_id.clone(),
        },
        baseline_through: accepted.commit.stream_position,
    };
    http.own_station()?.check_session()?;
    if !account_store
        .save_if_cursor(
            scope.clone(),
            checkpoints.get(&scope).cloned(),
            serde_json::to_string(&checkpoint)?,
        )
        .await?
    {
        // Another receiver moved the cut during admission verification.
        return Ok(false);
    }
    let Some(head) = &private_head else {
        return Ok(true);
    };
    Ok(welcome_caught_up(
        &checkpoint,
        head,
        floor,
        account_store.scan_checkpoints().await?.1.contains(&scope),
    ))
}

// Use the same session-bound exact read for the admission floor, original
// and historical signature. A second scan can observe a different cut.
async fn verify_checkpoint_row(
    own: &arkret::http_client::own_station_results::OwnStationStateClient,
    stream_ref: &arkret::StreamRef,
    accepted: &arkret::CommittedEventFullView,
    private: bool,
) -> anyhow::Result<()> {
    let floor = accepted.commit.stream_position;
    let request = arkret::StreamScanRequestBody {
        stream_ref: stream_ref.clone(),
        direction: garth::own_station_results::exact_row_direction(floor)?,
        limit: 1,
    };
    let response = own.scan_commit_stream(&request).await?;
    let page = response.value()?;
    page.validate_for_request(&request)?;
    if private {
        anyhow::ensure!(
            page.readable_floor
                .as_ref()
                .is_some_and(|f| f.oldest_position == floor
                    && f.floor_commit_id == accepted.commit.commit_id),
            "Welcome scan does not start at this admission's Add"
        );
    }
    let [arkret::CommittedEventView::Full(exact)] = page.committed_events.as_slice() else {
        anyhow::bail!("Welcome checkpoint requires its exact visible accepted Commit");
    };
    anyhow::ensure!(
        exact == accepted,
        "Welcome checkpoint read changed the accepted Add"
    );
    exact.validate_shape()?;
    let reference = arkret::CommittedEventRef {
        event_id: exact.event.event_id.clone(),
        commit_id: exact.commit.commit_id.clone(),
        stream_ref: exact.commit.stream_ref.clone(),
        stream_position: exact.commit.stream_position,
    };
    let admitted =
        garth::own_station_results::consume_bound_scan_row(own, &reference, response).await?;
    admitted.value()?;
    accepted.event.verify_producer_proof_self_consistency(
        accepted.event.event_id.digest_suite_code().digest_suite(),
    )?;
    Ok(())
}

/// Only a strictly older admission wholly below this Add can be replaced.
fn resume_welcome_checkpoint(
    previous: &StreamCheckpoint,
    stream: &arkret::StreamRef,
    floor: u64,
    add_id: &arkret::StreamCommitId,
) -> anyhow::Result<bool> {
    anyhow::ensure!(
        &previous.head.stream_ref == stream
            && previous.baseline_through <= previous.head.stream_position,
        "invalid Welcome checkpoint"
    );
    if previous.head.stream_position < floor {
        return Ok(false);
    }
    anyhow::ensure!(
        previous.baseline_through == floor
            && (previous.head.stream_position > floor || &previous.head.commit_id == add_id),
        "Welcome would rewind or fork the stream"
    );
    Ok(true)
}

fn welcome_caught_up(
    checkpoint: &StreamCheckpoint,
    head: &arkret::CommitStreamHead,
    floor: u64,
    pending: bool,
) -> bool {
    let target = checkpoint.welcome_target.as_ref().unwrap_or(head);
    checkpoint.baseline_through == floor
        && target.stream_ref == head.stream_ref
        && checkpoint.head.stream_ref == head.stream_ref
        && target.stream_position >= floor
        && (checkpoint.head == *target || checkpoint.head.stream_position > target.stream_position)
        && (checkpoint.head == *head || checkpoint.head.stream_position < head.stream_position)
        && !pending
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn drive(
    provider: &ArkretAgentSessionProvider,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: garth::FileStore,
    crypto_store: FileArkretCryptoStore,
    gateway_channel: Arc<GatewayChannel>,
    session_store: Arc<SessionStore>,
) -> AccountEngineOutcome {
    let mut receive_tick = tokio::time::interval(Duration::from_secs(1));
    receive_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut presence_tick = tokio::time::interval(ACCOUNT_PRESENCE_REFRESH);
    presence_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_auth_warning = None;
    let mut recovery_due = tokio::time::Instant::now();
    let mut recovery_progress = RecoveryQueue::default();
    let mut inventory_discovery = InventoryDiscovery::new();
    let mut recovery_retries = ScopeMaintenanceRetries::default();
    let mut scan_retries = ScopeMaintenanceRetries::default();
    let mut read_budget = ScopeReadBudget::default();
    loop {
        tokio::select! {
            _ = receive_tick.tick() => {
                let mut catchup = None;
                let result = receive_after_durable(
                    process_durable_account_work(provider, channel, account, &account_store,
                        &crypto_store, &gateway_channel, &session_store, &mut last_auth_warning, None),
                    async {
                    let client = ArkretHttpClient::from_provider(provider, &crypto_store).await?;
                    catchup = run_account_key_lifecycle_maintenance(&client, channel, account,
                        &account_store, &crypto_store, "agent_receive").await;
                    if tokio::time::Instant::now() >= recovery_due {
                    inventory_discovery.poll(&client, account, &crypto_store).await;
                        recover_pending_content(&client, channel, account, &account_store, &crypto_store, &mut recovery_progress, &mut recovery_retries, &mut read_budget).await?;
                        recovery_due = tokio::time::Instant::now() + Duration::from_secs(20);
                    }
                    scan_installed_scopes(&client, channel, account, &account_store, &crypto_store, &mut scan_retries, &mut read_budget).await?;
                    Ok::<_, anyhow::Error>(())
                }).await;
                if let Err(error) = result {
                    return AccountEngineOutcome::Retry { error };
                }
                process_durable_account_work(provider, channel, account, &account_store,
                    &crypto_store, &gateway_channel, &session_store, &mut last_auth_warning, catchup.as_ref()).await;
                match account_store.pending(1).await {
                    Ok(pending) if pending.first().and_then(|item| item.last_error.as_ref()).is_some() => {
                        record_listener_failure(channel, account, "retry_wait",
                            pending[0].last_error.as_deref().unwrap_or_default());
                    }
                    _ => record_listener_phase(channel, account, "subscribing"),
                }
            }
            _ = presence_tick.tick() => {
                refresh_account_presence(provider, channel, account, &crypto_store).await;
            }
        }
    }
}

async fn receive_after_durable(
    durable: impl std::future::Future<Output = ()>,
    receive: impl std::future::Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    durable.await;
    receive.await
}

#[derive(Debug)]
struct ReceiveStorageFailure;

impl std::fmt::Display for ReceiveStorageFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Agent receive durable storage failed")
    }
}

impl std::error::Error for ReceiveStorageFailure {}

fn receive_storage_error(error: impl Into<anyhow::Error>) -> anyhow::Error {
    error.into().context(ReceiveStorageFailure)
}

fn receive_crypto_error(error: anyhow::Error) -> anyhow::Error {
    // These methods also validate scope values. Only a durable storage failure is
    // global; a malformed current entry remains isolated to its exact scope.
    if error.is::<std::io::Error>()
        || error.is::<savfox_keyring_store::CredentialStoreError>()
        || error.is::<savfox_channels::arkret::ArkretCryptoStorageFailure>()
    {
        error.context(ReceiveStorageFailure)
    } else {
        error
    }
}

struct InventoryDiscovery {
    next: Option<tokio::time::Instant>,
    retries: arkret::RetrySchedule,
}

impl InventoryDiscovery {
    fn new() -> Self {
        Self {
            next: Some(tokio::time::Instant::now()),
            retries: arkret::RetrySchedule::arkret_default()
                .with_jitter(arkret::SPEC_JITTER_RATIO, rand::random()),
        }
    }

    async fn poll(
        &mut self,
        client: &ArkretHttpClient,
        account: &ArkretAccountConfig,
        store: &FileArkretCryptoStore,
    ) {
        if self.next.is_none_or(|at| tokio::time::Instant::now() < at) {
            return;
        }
        match client.discover_replacement_inventory(account, store).await {
            Ok(true) => self.next = None,
            Ok(false) => {
                self.next =
                    Some(tokio::time::Instant::now() + self.retries.next_delay_with_hint(None))
            }
            Err(error) => {
                let now = tokio::time::Instant::now();
                self.next = match scope_retry_hint(&error, now) {
                    Ok(hint) => Some(now + self.retries.next_delay_with_hint(hint)),
                    Err(()) => {
                        // Keep the original error for diagnostics, not a pending auto timer.
                        let _ = self.retries.next_delay_with_hint(None);
                        None
                    }
                };
                let stage = error
                    .downcast_ref::<savfox_channels::arkret::InventoryStage>()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "verify recovery material".into());
                let status = match error.downcast_ref::<arkret::http_client::Error>() {
                    Some(arkret::http_client::Error::Api { status, .. }) => Some(*status),
                    _ => None,
                };
                tracing::warn!(%stage, ?status, "arkret: replacement inventory discovery deferred");
            }
        }
    }
}

#[derive(Default)]
struct ScopeMaintenanceRetries {
    held: std::collections::BTreeSet<garth::CursorScope>,
    failures: std::collections::BTreeMap<
        garth::CursorScope,
        (arkret::RetrySchedule, tokio::time::Instant),
    >,
}

impl ScopeMaintenanceRetries {
    async fn run(
        &mut self,
        scope: garth::CursorScope,
        now: tokio::time::Instant,
        work: impl std::future::Future<Output = anyhow::Result<()>>,
    ) -> anyhow::Result<Option<anyhow::Error>> {
        if self.held.contains(&scope)
            || self
                .failures
                .get(&scope)
                .is_some_and(|(_, next)| now < *next)
        {
            return Ok(None);
        }
        match work.await {
            Err(error) if error.is::<ScopeVisibilityPending>() => Ok(None),
            Ok(()) => {
                self.failures.remove(&scope);
                Ok(None)
            }
            Err(error) if error.is::<ReceiveStorageFailure>() => Err(error),
            Err(error) => {
                let now = now.max(tokio::time::Instant::now());
                let hint = scope_retry_hint(&error, now);
                let state = self.failures.entry(scope.clone()).or_insert_with(|| {
                    (
                        arkret::RetrySchedule::arkret_default()
                            .with_jitter(arkret::SPEC_JITTER_RATIO, rand::random()),
                        now,
                    )
                });
                match hint {
                    Ok(hint) => state.1 = now + state.0.next_delay_with_hint(hint),
                    Err(()) => {
                        let _ = state.0.next_delay_with_hint(None);
                        self.held.insert(scope);
                    }
                }
                Ok(Some(error))
            }
        }
    }
}

#[derive(Debug)]
struct ScopeVisibilityPending;

impl std::fmt::Display for ScopeVisibilityPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("installed Agent stream is absent from the authorized current cut")
    }
}

impl std::error::Error for ScopeVisibilityPending {}

#[derive(Debug)]
struct ScopeReadDeferred(tokio::time::Instant);

impl std::fmt::Display for ScopeReadDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Agent endpoint retry budget is exhausted; pending scope retained")
    }
}

impl std::error::Error for ScopeReadDeferred {}

// A valid long hint can defer the next maintenance poll; it never sleeps
// inside the failed call. An unusable explicit header must not fall back to
// a shorter body/local hint and blindly restart the operation.
fn scope_retry_hint(
    error: &anyhow::Error,
    now: tokio::time::Instant,
) -> Result<Option<Duration>, ()> {
    if let Some(deferred) = error.downcast_ref::<ScopeReadDeferred>() {
        return Ok(Some(deferred.0.saturating_duration_since(now)));
    }
    if let Some(error) = error.downcast_ref::<arkret::http_client::Error>() {
        let body = match error {
            arkret::http_client::Error::Api { error, .. } => error.retry_after_ms(),
            arkret::http_client::Error::HeadStatus { retry_after_ms, .. } => *retry_after_ms,
            _ => None,
        };
        return select_scope_retry_hint(error.retry_after_hint().map(|hint| hint.delay_ms()), body);
    }
    if let Some(error) = error.downcast_ref::<garth::Error>() {
        let body = match error {
            garth::Error::Api { error, .. } => error.retry_after_ms(),
            _ => None,
        };
        return select_scope_retry_hint(error.retry_after_hint().map(|hint| hint.delay_ms()), body);
    }
    Ok(None)
}

fn select_scope_retry_hint(
    explicit_header: Option<Option<u64>>,
    body: Option<u64>,
) -> Result<Option<Duration>, ()> {
    const MAX_HINT_MS: u64 = 24 * 60 * 60 * 1_000;
    let millis = match explicit_header {
        Some(Some(valid)) => Some(valid),
        Some(None) => return Err(()),
        None => body,
    };
    match millis {
        Some(value) if value > MAX_HINT_MS => Err(()),
        value => Ok(value.map(Duration::from_millis)),
    }
}

fn scope_service(scope: &garth::CursorScope) -> Option<arkret::DidCoreId> {
    match scope {
        garth::CursorScope::CommitStream { service_id, .. } => service_id.clone(),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ScopeReadOperation {
    SnapshotHead(arkret::RealmId),
    SidecarHead(arkret::StreamRef),
    Checkpoint(arkret::StreamRef),
    ForwardScan(arkret::StreamRef),
    RecoveryAnchor(arkret::StreamRef),
    RecoveryScan(arkret::StreamRef),
}

impl ScopeReadOperation {
    fn endpoint(&self) -> &'static str {
        match self {
            Self::SnapshotHead(_) => {
                ServiceOperationId::SELF_REALM_STATE_SNAPSHOT_HEAD_READ_RESOLVE_V1
            }
            _ => ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1,
        }
    }
}

#[derive(Default)]
struct ScopeReadBudget {
    // One drive is bound to a single authenticated Agent Account. Both scan
    // and recovery share these service/endpoint windows across exact scopes.
    attempts: std::collections::BTreeMap<
        (Option<arkret::DidCoreId>, &'static str),
        std::collections::VecDeque<tokio::time::Instant>,
    >,
    failed_reads: std::collections::BTreeSet<(Option<arkret::DidCoreId>, ScopeReadOperation)>,
}

impl ScopeReadBudget {
    async fn run<T>(
        &mut self,
        service: Option<&arkret::DidCoreId>,
        operation: ScopeReadOperation,
        now: tokio::time::Instant,
        read: impl std::future::Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let key = (service.cloned(), operation);
        // A failed stream scan does not turn successful current observations
        // or other proof reads into retries of that failed request.
        if self.failed_reads.contains(&key) {
            let attempts = self
                .attempts
                .entry((service.cloned(), key.1.endpoint()))
                .or_default();
            while attempts
                .front()
                .is_some_and(|at| now.saturating_duration_since(*at) >= arkret::SPEC_RETRY_WINDOW)
            {
                attempts.pop_front();
            }
            if attempts.len() >= arkret::SPEC_MAX_RETRIES as usize {
                return Err(ScopeReadDeferred(
                    *attempts.front().expect("nonempty retry window") + arkret::SPEC_RETRY_WINDOW,
                )
                .into());
            }
            attempts.push_back(now);
        }
        let result = read.await;
        if result.is_ok() {
            self.failed_reads.remove(&key);
        } else {
            self.failed_reads.insert(key);
        }
        result
    }
}

// Private candidate carriers are retained only in memory. Unrelated history
// pages are released after continuous verification, regardless of prefix length.
const MAX_RECOVERY_BYTES: usize = 8 * 1024 * 1024;

// Keep the full per-group allowance for long prefixes. At most four groups
// can own retained pages, so one account holds at most 32 MiB of encoded data.
const MAX_RECOVERY_GROUPS: usize = 4;
const RECOVERY_PAGES_PER_PASS: usize = 8;

#[derive(Default)]
struct RecoveryQueue {
    active: std::collections::BTreeMap<String, RecoveryProgress>,
    last_started: Option<String>,
}

fn recovery_order<'a>(
    eligible: impl Iterator<Item = &'a String>,
    active: impl Fn(&str) -> bool,
    last_started: &mut Option<String>,
) -> Vec<&'a String> {
    let (mut running, mut waiting): (Vec<_>, Vec<_>) = eligible.partition(|id| active(id));
    if let Some(last) = last_started.as_ref() {
        let pivot = waiting.partition_point(|id| *id <= last);
        waiting.rotate_left(pivot);
    }
    for id in waiting
        .into_iter()
        .take(MAX_RECOVERY_GROUPS.saturating_sub(running.len()))
    {
        *last_started = Some(id.clone());
        running.push(id);
    }
    running
}

struct RecoverySize(usize);

impl std::io::Write for RecoverySize {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .filter(|size| *size <= MAX_RECOVERY_BYTES)
            .ok_or_else(|| {
                std::io::Error::other("recovery candidates exceed bounded in-memory capacity")
            })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct RecoveryProgress {
    session: arkret::http_client::own_station_results::OwnStationSessionSnapshot,
    expected_head: arkret::CommitStreamHead,
    baseline_through: u64,
    after: u64,
    replica: garth::own_station_results::OwnStationReplica,
    pages: Vec<garth::own_station_results::OwnStationScanPage>,
    events: Vec<ClientEvent>,
    retained_bytes: usize,
}

impl RecoveryProgress {
    fn accepts_checkpoint(&self, checkpoint: &StreamCheckpoint) -> bool {
        checkpoint.baseline_through == self.baseline_through
            && checkpoint.head.stream_ref == self.expected_head.stream_ref
            && (checkpoint.head.stream_position > self.expected_head.stream_position
                || checkpoint.head == self.expected_head)
    }

    fn complete(&self) -> bool {
        self.replica
            .head(&self.expected_head.stream_ref)
            .is_some_and(|head| {
                head.stream_position >= self.expected_head.stream_position
                    && self.after >= self.expected_head.stream_position
            })
    }

    fn stage(
        &mut self,
        page: garth::own_station_results::OwnStationScanPage,
        targets: &mut std::collections::BTreeSet<arkret::EventId>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            page.session() == &self.session,
            "recovery scan session changed"
        );
        let rows = page.rows()?;
        let previous_candidates = self.events.len();
        for item in rows {
            if item.commit().stream_position == self.expected_head.stream_position {
                anyhow::ensure!(
                    item.commit().commit_id == self.expected_head.commit_id,
                    "recovery scan forks its retained Commit head"
                );
            }
            if let arkret::CommittedEventView::Full(full) = item
                && full.commit.stream_position <= self.expected_head.stream_position
                && targets.remove(&full.event.event_id)
            {
                self.events.push(ClientEvent::Committed(Box::new(
                    garth::CommittedDelta::from_committed_event_view(
                        &self.expected_head.stream_ref,
                        item.clone(),
                    )?,
                )));
            }
        }
        if let Some(last) = rows.last() {
            self.after = last.commit().stream_position;
        }
        if self.events.len() != previous_candidates {
            // Keep the actual private HTTP carrier for each candidate. Pages
            // without candidates may be released once the closed replica has
            // checked their continuity; total history length is not a limit.
            let mut size = RecoverySize(self.retained_bytes);
            serde_json::to_writer(&mut size, &self.events[previous_candidates..])?;
            serde_json::to_writer(&mut size, rows)?;
            self.retained_bytes = size.0;
            self.pages.push(page);
        }
        Ok(())
    }

    fn check_publish_session(
        &self,
        own: &arkret::http_client::own_station_results::OwnStationStateClient,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(own.session()? == &self.session, "recovery session changed");
        for page in &self.pages {
            page.rows()?;
        }
        own.check_session()?;
        Ok(())
    }

    fn check_publish(
        &self,
        own: &arkret::http_client::own_station_results::OwnStationStateClient,
        checkpoint: &StreamCheckpoint,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.accepts_checkpoint(checkpoint),
            "recovery checkpoint regressed or forked"
        );
        anyhow::ensure!(
            self.complete(),
            "recovery has not reached its retained exact head"
        );
        self.check_publish_session(own)
    }
}

/// Re-read pending ciphertext through a continuous authorized scan all the way
/// to its captured durable head. Stored reconstructed headers are not evidence.
async fn recover_pending_content(
    client: &ArkretHttpClient,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    crypto_store: &FileArkretCryptoStore,
    queue: &mut RecoveryQueue,
    retries: &mut ScopeMaintenanceRetries,
    read_budget: &mut ScopeReadBudget,
) -> anyhow::Result<()> {
    let (checkpoints, pending_scopes) = account_store
        .scan_checkpoints()
        .await
        .map_err(receive_storage_error)?;
    // This runtime produces per-CommitStream batches. An unsupported aggregate
    // cannot be treated as independent private work or bypass its whole-frame ACK.
    let Some(barrier) = RecoveryBarrier::new(&pending_scopes) else {
        return Ok(());
    };
    let state = crypto_store.load().map_err(receive_crypto_error)?;
    if state.unable_to_decrypt.is_empty() {
        *queue = RecoveryQueue::default();
        return Ok(());
    }
    let actor = arkret::ActorId::account(account.actor_account_id.clone());
    let service_id = account_subscription_service_id(channel, account)?;
    let installed = installed_scan_scopes(
        &state,
        checkpoints.keys().cloned().collect(),
        &actor,
        service_id.as_ref(),
        &account_mls_endpoint(account)?,
    )?;
    // Derive the eligible groups from the already authorized stream set,
    // so malformed or stale currents of unrelated groups are never traversed.
    let mut eligible = std::collections::BTreeMap::new();
    for stream_ref in installed {
        let scope_ref = arkret::ScopeRef::Realm {
            realm_id: stream_ref.require_realm_id()?.clone(),
        };
        let group = scope_ref.canonical_mls_group_id()?;
        let Some((group_id, epochs)) = state.mls_station_currents.get_key_value(group.as_str())
        else {
            continue;
        };
        if !epochs
            .values()
            .next_back()
            .is_some_and(|current| current.effective_scope == scope_ref)
        {
            continue;
        }
        let scope = garth::CursorScope::CommitStream {
            service_id: service_id.clone(),
            stream_ref: stream_ref.clone(),
        };
        eligible.insert(
            group_id.as_str(),
            (
                group_id,
                stream_ref,
                scope,
                std::collections::BTreeSet::new(),
            ),
        );
    }
    for item in state.unable_to_decrypt.values() {
        if let Some((_, _, _, targets)) = eligible.get_mut(item.encrypted_content.group_id.as_str())
        {
            targets.insert(item.event_id.clone());
        }
    }
    eligible.retain(|_, (_, _, _, targets)| !targets.is_empty());
    let progress = &mut queue.active;
    progress.retain(|group_id, _| eligible.contains_key(group_id.as_str()));
    eligible.retain(|_, (_, _, scope, _)| barrier.available(scope));
    // A temporary ACK barrier should not discard a long verified prefix.
    // Release suspended slots only when a runnable group needs the capacity.
    let mut spare = MAX_RECOVERY_GROUPS.saturating_sub(eligible.len());
    progress.retain(|id, _| {
        if eligible.contains_key(id.as_str()) {
            return true;
        }
        if spare == 0 {
            return false;
        }
        spare -= 1;
        true
    });
    let groups = recovery_order(
        eligible.values().map(|(id, ..)| *id),
        |id| progress.contains_key(id),
        &mut queue.last_started,
    );
    let waiting = eligible.len() > groups.len();
    let page_budget = RECOVERY_PAGES_PER_PASS / groups.len().max(1);
    for group_id in groups {
        let Some((_, stream_ref, scope, mut targets)) = eligible.remove(group_id.as_str()) else {
            continue;
        };
        let prior = progress.get(group_id).map(|pass| pass.after);
        let error = retries
            .run(scope.clone(), tokio::time::Instant::now(), async {
                let Some(bytes) = checkpoints.get(&scope) else {
                    return Ok(());
                };
                let checkpoint: StreamCheckpoint =
                    serde_json::from_str(bytes).map_err(receive_storage_error)?;
                anyhow::ensure!(
                    checkpoint.head.stream_ref == stream_ref,
                    "recovery checkpoint belongs to another stream"
                );
                let content = client.for_stream(&stream_ref).await?;
                let client = &content;
                let own = client.own_station()?;
                let session = own.session()?.clone();
                // Removal before any fallible work also discards a failed or stale pass.
                let retained = progress.remove(group_id);
                let mut recovery = if let Some(retained) = retained.filter(|retained| {
                    retained.session == session && retained.accepts_checkpoint(&checkpoint)
                }) {
                    retained
                } else {
                    let mut replica = receive_replica(&stream_ref, client.content_project()?)?;
                    let position = checkpoint.baseline_through;
                    anyhow::ensure!(
                        position <= checkpoint.head.stream_position,
                        "recovery baseline exceeds its retained head"
                    );
                    let request = arkret::StreamScanRequestBody {
                        stream_ref: stream_ref.clone(),
                        direction: arkret::StreamScanDirection::Before(Some(
                            position
                                .checked_add(1)
                                .context("recovery position overflow")?,
                        )),
                        limit: 1,
                    };
                    let anchor = read_budget
                        .run(
                            scope_service(&scope).as_ref(),
                            ScopeReadOperation::RecoveryAnchor(stream_ref.clone()),
                            tokio::time::Instant::now(),
                            async { Ok(own.scan_commit_stream(&request).await?) },
                        )
                        .await?;
                    let [row] = anchor.value()?.committed_events.as_slice() else {
                        anyhow::bail!("recovery position has no exact visible anchor");
                    };
                    let commit = row.commit();
                    anyhow::ensure!(
                        commit.stream_position == position,
                        "recovery anchor changed position"
                    );
                    let head = arkret::CommitStreamHead {
                        stream_ref: stream_ref.clone(),
                        stream_position: position,
                        commit_id: commit.commit_id.clone(),
                    };
                    if position == checkpoint.head.stream_position {
                        anyhow::ensure!(
                            head == checkpoint.head,
                            "recovery anchor forks durable head"
                        );
                    }
                    replica.restore_bound_head(own, &head, anchor).await?;
                    RecoveryProgress {
                        session,
                        expected_head: checkpoint.head.clone(),
                        baseline_through: checkpoint.baseline_through,
                        after: position,
                        replica,
                        pages: Vec::new(),
                        events: Vec::new(),
                        retained_bytes: 0,
                    }
                };
                // Share eight pages of at most 200 rows across this account.
                // Finding ciphertext alone is insufficient: its chain must reach the
                // durable head captured when this recovery started.
                for _ in 0..page_budget {
                    if recovery.complete() {
                        break;
                    }
                    let mut request = arkret::StreamScanRequestBody {
                        stream_ref: stream_ref.clone(),
                        direction: arkret::StreamScanDirection::After(Some(recovery.after)),
                        limit: 200,
                    };
                    let cut = receive_cut(
                        own,
                        &stream_ref,
                        scope_service(&scope).as_ref(),
                        read_budget,
                        stream_ref.realm_id() != Some(client.content_project()?),
                    )
                    .await?;
                    cut.install(&mut recovery.replica)?;
                    let (heads, _) = cut.coverage()?;
                    request.limit = own_station_scan_limit(&stream_ref, heads, recovery.after)?
                        .min(
                            recovery
                                .expected_head
                                .stream_position
                                .saturating_sub(recovery.after)
                                .min(200) as u16,
                        );
                    if request.limit == 0 {
                        break;
                    }
                    let response = read_budget
                        .run(
                            scope_service(&scope).as_ref(),
                            ScopeReadOperation::RecoveryScan(stream_ref.clone()),
                            tokio::time::Instant::now(),
                            async { Ok(own.scan_commit_stream(&request).await?) },
                        )
                        .await?;
                    // Refresh the covering current cut after the bounded page read,
                    // under the same own-Station session as the retained head.
                    let after = receive_cut(
                        own,
                        &stream_ref,
                        scope_service(&scope).as_ref(),
                        read_budget,
                        stream_ref.realm_id() != Some(client.content_project()?),
                    )
                    .await?;
                    cut.check_refresh(&after)?;
                    cut.check_page_floor(response.value()?)?;
                    after.check_page_floor(response.value()?)?;
                    after.install(&mut recovery.replica)?;
                    let (heads, generation) = after.coverage()?;
                    let admitted = recovery.replica.apply_bound_scan(own, response).await?;
                    let (first_heads, first_generation) = cut.coverage()?;
                    for item in admitted.rows()? {
                        require_own_station_scan_cut(item, first_heads, first_generation)?;
                        require_own_station_scan_cut(item, heads, generation)?;
                    }
                    let page_len = admitted.rows()?.len();
                    recovery.stage(admitted, &mut targets)?;
                    if recovery.complete() {
                        break;
                    }
                    // Empty or short pages do not prove the captured head. Retain only
                    // bounded, fenced progress and try again on the next maintenance pass.
                    if page_len < 200 {
                        break;
                    }
                }
                if recovery.complete() {
                    let latest = account_store
                        .load(scope.clone())
                        .await
                        .map_err(receive_storage_error)?
                        .context("recovery durable checkpoint disappeared")?;
                    publish_recovery(recovery, own, latest, account_store, scope).await?;
                } else {
                    recovery.check_publish_session(own)?;
                    progress.insert(group_id.clone(), recovery);
                }
                Ok(())
            })
            .await?;
        // Do not let stalled or suspended groups monopolize all slots. A
        // progressing prefix keeps its slot regardless of its total length.
        if waiting && prior.is_some() && progress.get(group_id).map(|pass| pass.after) == prior {
            progress.remove(group_id);
        }
        if let Some(error) = error {
            warn!(
                "arkret: independent stream recovery failed; exact scope retained for retry: {error:#}"
            );
        }
    }
    Ok(())
}

async fn publish_recovery(
    recovery: RecoveryProgress,
    own: &arkret::http_client::own_station_results::OwnStationStateClient,
    expected: String,
    store: &garth::FileStore,
    scope: garth::CursorScope,
) -> anyhow::Result<()> {
    let checkpoint = serde_json::from_str(&expected).map_err(receive_storage_error)?;
    recovery.check_publish(own, &checkpoint)?;
    if !recovery.events.is_empty() {
        // A concurrent advance or new ACK barrier invalidates this attempt.
        // The target remains in durable recovery for the next pass.
        let _ = store
            .commit_if_cursor(scope, expected, None, recovery.events)
            .await
            .map_err(receive_storage_error)?;
    }
    Ok(())
}

struct RecoveryBarrier<'a>(&'a std::collections::BTreeSet<garth::CursorScope>);

impl<'a> RecoveryBarrier<'a> {
    fn new(pending: &'a std::collections::BTreeSet<garth::CursorScope>) -> Option<Self> {
        // Aggregate Account delivery has no independently acknowledged stream cut.
        pending
            .iter()
            .all(|item| matches!(item, garth::CursorScope::CommitStream { .. }))
            .then_some(Self(pending))
    }

    fn available(&self, scope: &garth::CursorScope) -> bool {
        !self.0.contains(scope)
    }
}

fn account_mls_endpoint(
    account: &ArkretAccountConfig,
) -> anyhow::Result<arkret::MlsEndpointIdentity> {
    Ok(arkret::MlsEndpointIdentity::AgentRuntime {
        agent_id: account.actor_account_id.principal_id.clone(),
        verification_method: arkret::DidUrl::new(
            account
                .verification_method
                .clone()
                .context("Agent scan runtime key is unavailable")?,
        )
        .map_err(anyhow::Error::msg)?,
        agent_key_authorize_event_id: arkret::EventId::new(
            account
                .authorized_event_ref
                .clone()
                .context("Agent scan runtime authorization is unavailable")?,
        )?,
    })
}

/// Cap a forward scan at its installed current cut despite concurrent appends.
fn own_station_scan_limit(
    stream: &arkret::StreamRef,
    heads: &[arkret::CommitStreamHead],
    after: u64,
) -> anyhow::Result<u16> {
    let mut matching = heads.iter().filter(|head| &head.stream_ref == stream);
    let head = matching
        .next()
        .context("Agent scan scope has no authorized own-Station head")?;
    anyhow::ensure!(
        matching.next().is_none(),
        "Agent scan scope has duplicate own-Station heads"
    );
    let remaining = head
        .stream_position
        .checked_sub(after)
        .context("Agent scan current cut is behind its durable checkpoint")?;
    Ok(remaining.min(200) as u16)
}

/// The authenticated own Station verifies governance history. Consumers still
/// bind each independent stream and retained producer proof to its current cut.
fn require_own_station_scan_cut(
    item: &arkret::CommittedEventView,
    heads: &[arkret::CommitStreamHead],
    generation: u64,
) -> anyhow::Result<()> {
    let commit = item.commit();
    let mut matching = heads
        .iter()
        .filter(|head| head.stream_ref == commit.stream_ref);
    let head = matching
        .next()
        .context("Agent scan scope has no authorized own-Station head")?;
    anyhow::ensure!(
        matching.next().is_none(),
        "Agent scan scope has duplicate own-Station heads"
    );
    anyhow::ensure!(
        commit.governance_generation <= generation
            && commit.stream_position <= head.stream_position,
        "Agent scan exceeds the authorized own-Station cut"
    );
    if commit.stream_position == head.stream_position {
        anyhow::ensure!(
            commit.commit_id == head.commit_id,
            "Agent scan forks the authorized own-Station head"
        );
    }
    if let arkret::CommittedEventView::Full(full) = item {
        full.event.verify_producer_proof_self_consistency(
            full.event.event_id.digest_suite_code().digest_suite(),
        )?;
    }
    Ok(())
}

fn installed_scan_scopes(
    state: &savfox_channels::arkret::ArkretCryptoStateFile,
    cursors: Vec<garth::CursorScope>,
    actor: &arkret::ActorId,
    service: Option<&arkret::DidCoreId>,
    endpoint: &arkret::MlsEndpointIdentity,
) -> anyhow::Result<std::collections::BTreeSet<arkret::StreamRef>> {
    let mut scopes = std::collections::BTreeSet::new();
    for cursor in cursors {
        let garth::CursorScope::CommitStream {
            service_id,
            stream_ref,
        } = cursor
        else {
            continue;
        };
        if service_id.as_ref() != service {
            continue;
        }
        let scope = match &stream_ref {
            arkret::StreamRef::Realm { realm_id } => arkret::ScopeRef::Realm {
                realm_id: realm_id.clone(),
            },
            _ => anyhow::bail!("unsupported installed Agent stream scope"),
        };
        let group_id = scope.canonical_mls_group_id()?;
        if state
            .mls_group_states
            .get(group_id.as_str())
            .is_some_and(|group| {
                &group.actor_id == actor
                    && &group.endpoint == endpoint
                    && group.group_id == group_id
                    && !state.has_pending_welcome(group_id.as_str(), group.epoch)
            })
        {
            scopes.insert(stream_ref);
        }
    }
    Ok(scopes)
}

#[cfg(test)]
mod installed_scope_tests {
    use super::*;

    #[tokio::test]
    async fn hidden_current_does_not_create_or_reset_failed_scope_retries() {
        let (scope, _) = maintenance_test_scopes();
        let mut retries = ScopeMaintenanceRetries::default();
        let now = tokio::time::Instant::now();
        assert!(
            retries
                .run(scope.clone(), now, async {
                    Err(ScopeVisibilityPending.into())
                })
                .await
                .unwrap()
                .is_none()
        );
        assert!(retries.failures.is_empty());
        retries
            .run(scope.clone(), now, async {
                anyhow::bail!("actual read failed")
            })
            .await
            .unwrap();
        let due = retries.failures[&scope].1;
        assert!(
            retries
                .run(scope.clone(), due, async {
                    Err(ScopeVisibilityPending.into())
                })
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(retries.failures[&scope].1, due);
        retries
            .run(scope.clone(), due, async { Ok(()) })
            .await
            .unwrap();
        assert!(retries.failures.is_empty());
    }

    #[tokio::test]
    async fn hidden_current_observation_does_not_spend_failed_scan_budget() {
        let mut budget = ScopeReadBudget::default();
        let now = tokio::time::Instant::now();
        let service = Some(arkret::DidCoreId::new("ak:did_core:web:station.example").unwrap());
        let (_, scope) = maintenance_test_scopes();
        let garth::CursorScope::CommitStream { stream_ref, .. } = scope else {
            panic!("expected private stream");
        };
        let checkpoint = ScopeReadOperation::Checkpoint(stream_ref.clone());
        assert!(
            budget
                .run::<()>(service.as_ref(), checkpoint.clone(), now, async {
                    anyhow::bail!("stream temporarily not readable")
                },)
                .await
                .is_err()
        );
        for _ in 0..=arkret::SPEC_MAX_RETRIES {
            let current = budget
                .run(
                    service.as_ref(),
                    ScopeReadOperation::SidecarHead(stream_ref.clone()),
                    now,
                    async { Ok(()) },
                )
                .await;
            assert!(
                current.is_ok(),
                "a successful current observation spent a failed scan's retry budget"
            );
        }
        assert!(budget.attempts.is_empty());
        budget
            .run(service.as_ref(), checkpoint, now, async { Ok(()) })
            .await
            .unwrap();
        budget
            .run(
                service.as_ref(),
                ScopeReadOperation::ForwardScan(stream_ref),
                now,
                async { Ok(()) },
            )
            .await
            .unwrap();
        assert!(budget.failed_reads.is_empty());
        assert_eq!(
            budget.attempts[&(
                service,
                ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1
            )]
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn endpoint_retry_budget_is_shared_by_scopes_and_preserves_fresh_private_reads() {
        let mut budget = ScopeReadBudget::default();
        let now = tokio::time::Instant::now();
        let service = Some(arkret::DidCoreId::new("ak:did_core:web:station.example").unwrap());
        let endpoint = ServiceOperationId::SELF_COMMITTED_EVENT_READ_SCAN_V1;
        let calls = std::cell::Cell::new(0);
        let (shared, private) = maintenance_test_scopes();
        let garth::CursorScope::CommitStream {
            stream_ref: shared, ..
        } = shared
        else {
            panic!("expected shared stream");
        };
        let garth::CursorScope::CommitStream {
            stream_ref: private,
            ..
        } = private
        else {
            panic!("expected private stream");
        };
        let operations = [
            ScopeReadOperation::ForwardScan(shared.clone()),
            ScopeReadOperation::ForwardScan(private),
        ];
        for operation in &operations {
            assert!(
                budget
                    .run::<()>(service.as_ref(), operation.clone(), now, async {
                        anyhow::bail!("initial read failed")
                    })
                    .await
                    .is_err()
            );
        }
        for index in 0..arkret::SPEC_MAX_RETRIES {
            assert!(
                budget
                    .run::<()>(
                        service.as_ref(),
                        operations[index as usize % 2].clone(),
                        now,
                        async {
                            calls.set(calls.get() + 1);
                            anyhow::bail!("retry failed")
                        }
                    )
                    .await
                    .is_err()
            );
        }
        let error = budget
            .run::<()>(service.as_ref(), operations[1].clone(), now, async {
                panic!("another failed scope bypassed the endpoint retry window")
            })
            .await
            .unwrap_err();
        assert!(error.is::<ScopeReadDeferred>());
        budget
            .run(
                service.as_ref(),
                ScopeReadOperation::Checkpoint(shared),
                now,
                async {
                    calls.set(calls.get() + 1);
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert_eq!(calls.get(), arkret::SPEC_MAX_RETRIES + 1);
        assert_eq!(budget.attempts[&(service.clone(), endpoint)].len(), 5);
        assert_eq!(budget.failed_reads.len(), 2);
        let error = budget
            .run::<()>(service.as_ref(), operations[0].clone(), now, async {
                panic!("a successful proof read reset the shared retry window")
            })
            .await
            .unwrap_err();
        assert!(error.is::<ScopeReadDeferred>());
        budget
            .run(
                service.as_ref(),
                operations[0].clone(),
                now + arkret::SPEC_RETRY_WINDOW,
                async {
                    calls.set(calls.get() + 1);
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert_eq!(calls.get(), arkret::SPEC_MAX_RETRIES + 2);
        assert_eq!(budget.attempts[&(service.clone(), endpoint)].len(), 1);
        budget
            .run(
                service.as_ref(),
                operations[0].clone(),
                now + arkret::SPEC_RETRY_WINDOW,
                async { Ok(()) },
            )
            .await
            .unwrap();
        assert_eq!(budget.attempts[&(service, endpoint)].len(), 1);
    }

    #[test]
    fn scope_retry_uses_canonical_transport_hint_and_never_shortens_it() {
        assert_eq!(
            select_scope_retry_hint(Some(Some(2_000)), Some(4_000)),
            Ok(Some(Duration::from_secs(2))),
        );
        assert_eq!(
            select_scope_retry_hint(Some(Some(0)), Some(2_000)),
            Ok(Some(Duration::ZERO)),
        );
        assert_eq!(select_scope_retry_hint(Some(None), Some(1_000)), Err(()));
        assert_eq!(
            select_scope_retry_hint(Some(Some(86_400_000)), None),
            Ok(Some(Duration::from_secs(86_400))),
        );
        assert_eq!(
            select_scope_retry_hint(Some(Some(86_400_001)), Some(1_000)),
            Err(()),
        );
        assert_eq!(
            select_scope_retry_hint(None, Some(3_000)),
            Ok(Some(Duration::from_secs(3))),
        );
    }

    #[tokio::test]
    async fn scope_retry_preserves_long_http_hint_and_local_jitter_ladder() {
        let (scope, _) = maintenance_test_scopes();
        let now = tokio::time::Instant::now() + Duration::from_secs(1);
        let mut retries = ScopeMaintenanceRetries::default();
        let error = arkret::http_client::Error::Api {
            status: 503,
            retry_after: None,
            error: Box::new(
                arkret::Problem::new("temporarily_unavailable", 503, "scope is unavailable")
                    .with_retry_after_ms(Some(600_000)),
            ),
        };
        assert!(
            retries
                .run(scope.clone(), now, async { Err(error.into()) })
                .await
                .unwrap()
                .is_some()
        );
        let next = retries.failures[&scope].1;
        assert_eq!(next.duration_since(now), Duration::from_secs(600));
        assert!(
            retries
                .run(scope.clone(), next, async {
                    Err(arkret::http_client::Error::Api {
                        status: 503,
                        retry_after: None,
                        error: Box::new(
                            arkret::Problem::new(
                                "temporarily_unavailable",
                                503,
                                "scope is unavailable",
                            )
                            .with_retry_after_ms(Some(0)),
                        ),
                    }
                    .into())
                })
                .await
                .unwrap()
                .is_some()
        );
        let delay = retries.failures[&scope].1.duration_since(next);
        assert!(delay >= Duration::from_secs(2));
        assert!(delay <= Duration::from_millis(2400));
    }

    #[tokio::test]
    async fn scope_retry_delay_starts_after_failed_work_instead_of_old_request_start() {
        let (scope, _) = maintenance_test_scopes();
        let mut retries = ScopeMaintenanceRetries::default();
        let start = tokio::time::Instant::now() - Duration::from_secs(5);
        let completed = std::cell::Cell::new(tokio::time::Instant::now());
        assert!(
            retries
                .run(scope.clone(), start, async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    completed.set(tokio::time::Instant::now());
                    anyhow::bail!("scope transport timed out");
                })
                .await
                .unwrap()
                .is_some()
        );
        assert!(retries.failures[&scope].1 >= completed.get() + arkret::SPEC_INITIAL_DELAY);
    }

    #[tokio::test]
    async fn non_io_credential_backend_failure_is_global_but_current_validation_is_local() {
        let (scope, _) = maintenance_test_scopes();
        let mut retries = ScopeMaintenanceRetries::default();
        let failure = savfox_keyring_store::CredentialStoreError::new(keyring::Error::NoEntry);
        let error = retries
            .run(scope.clone(), tokio::time::Instant::now(), async {
                Err(receive_crypto_error(failure.into()))
            })
            .await
            .unwrap_err();
        assert!(error.is::<ReceiveStorageFailure>());
        assert!(error.is::<savfox_keyring_store::CredentialStoreError>());
        assert!(retries.failures.is_empty());
        assert!(
            retries
                .run(scope, tokio::time::Instant::now(), async {
                    Err(receive_crypto_error(anyhow::anyhow!(
                        "current value differs from scope selector"
                    )))
                })
                .await
                .unwrap()
                .is_some()
        );
    }

    fn maintenance_test_scopes() -> (garth::CursorScope, garth::CursorScope) {
        let id = |byte| arkret::EventId::from_digest(arkret::DigestSuite::Sha256, [byte; 32]);
        let realm = arkret::RealmId::from_event_id(&id(30));
        (
            garth::CursorScope::CommitStream {
                service_id: None,
                stream_ref: arkret::StreamRef::Realm {
                    realm_id: realm.clone(),
                },
            },
            garth::CursorScope::CommitStream {
                service_id: None,
                stream_ref: arkret::StreamRef::Realm {
                    realm_id: arkret::RealmId::from_event_id(&id(31)),
                },
            },
        )
    }

    #[test]
    fn welcome_replay_cannot_fork_the_add_or_rewind_an_installed_head() {
        let (scope, _) = maintenance_test_scopes();
        let garth::CursorScope::CommitStream { stream_ref, .. } = scope else {
            unreachable!()
        };
        let add_id = arkret::StreamCommitId::from_digest([5; 32]);
        let resume = |baseline, position, id| {
            let previous = StreamCheckpoint {
                welcome_target: None,
                head: arkret::CommitStreamHead {
                    stream_ref: stream_ref.clone(),
                    stream_position: position,
                    commit_id: arkret::StreamCommitId::from_digest([id; 32]),
                },
                baseline_through: baseline,
            };
            resume_welcome_checkpoint(&previous, &stream_ref, 5, &add_id)
        };
        assert!(!resume(2, 4, 4).unwrap());
        assert!(resume(5, 5, 5).unwrap());
        assert!(resume(5, 6, 6).unwrap());
        assert!(resume(5, 5, 9).is_err());
        assert!(resume(5, 4, 4).is_err());
        assert!(resume(2, 5, 5).is_err());
        assert!(resume(6, 6, 6).is_err());
    }

    #[test]
    fn welcome_ack_waits_for_the_exact_processed_tail_and_admission() {
        let (scope, _) = maintenance_test_scopes();
        let garth::CursorScope::CommitStream { stream_ref, .. } = scope else {
            unreachable!()
        };
        let head = arkret::CommitStreamHead {
            stream_ref,
            stream_position: 6,
            commit_id: arkret::StreamCommitId::from_digest([6; 32]),
        };
        let mut checkpoint = StreamCheckpoint {
            welcome_target: None,
            head: head.clone(),
            baseline_through: 5,
        };
        assert!(welcome_caught_up(&checkpoint, &head, 5, false));
        assert!(!welcome_caught_up(&checkpoint, &head, 5, true));
        assert!(!welcome_caught_up(&checkpoint, &head, 6, false));
        let mut live = head.clone();
        live.stream_position += 1;
        live.commit_id = arkret::StreamCommitId::from_digest([7; 32]);
        assert!(!welcome_caught_up(&checkpoint, &live, 5, false));
        checkpoint.welcome_target = Some(head.clone());
        assert!(welcome_caught_up(&checkpoint, &live, 5, false));
        assert!(!welcome_caught_up(&checkpoint, &live, 5, true));
        checkpoint.head = live.clone();
        assert!(!welcome_caught_up(&checkpoint, &head, 5, false));
        assert!(welcome_caught_up(&checkpoint, &live, 5, false));
        checkpoint.head = head.clone();
        checkpoint.head.commit_id = arkret::StreamCommitId::from_digest([5; 32]);
        assert!(!welcome_caught_up(&checkpoint, &live, 5, false));
        assert!(!welcome_caught_up(&checkpoint, &head, 5, false));
        checkpoint.head.stream_position = 5;
        assert!(!welcome_caught_up(&checkpoint, &head, 5, false));
    }

    #[tokio::test]
    async fn durable_private_work_precedes_failing_network_maintenance() {
        let home = tempfile::tempdir().unwrap();
        let store = garth::FileStore::open(home.path().join("receive-order.json")).unwrap();
        let (_, private) = maintenance_test_scopes();
        store
            .commit(
                private.clone(),
                Some("verified-private-cut".into()),
                vec![ClientEvent::AccountUpdates(Default::default())],
            )
            .await
            .unwrap();
        let order = std::cell::RefCell::new(Vec::new());
        let result = receive_after_durable(
            async {
                order.borrow_mut().push("durable");
                let heads = store.ready_inbox_heads(0, &BTreeSet::new(), 1).unwrap();
                assert_eq!(heads[0].scope, private);
                store.ack(heads[0].id).await.unwrap();
            },
            async {
                order.borrow_mut().push("maintenance");
                anyhow::bail!("source watch transport unavailable");
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(*order.borrow(), vec!["durable", "maintenance"]);
        assert!(store.pending(1).await.unwrap().is_empty());
        assert_eq!(
            store.load(private).await.unwrap().as_deref(),
            Some("verified-private-cut")
        );
    }

    #[tokio::test]
    async fn independent_scope_maintenance_retains_bad_shared_and_persists_private() {
        let home = tempfile::tempdir().unwrap();
        let store = garth::FileStore::open(home.path().join("scope-maintenance.json")).unwrap();
        let (shared, private) = maintenance_test_scopes();
        store
            .save(shared.clone(), "verified-shared-cut".into())
            .await
            .unwrap();
        let mut retries = ScopeMaintenanceRetries::default();
        let now = tokio::time::Instant::now();
        let mut calls = Vec::new();
        for scope in [shared.clone(), private.clone()] {
            let error = retries
                .run(scope.clone(), now, async {
                    calls.push(scope.clone());
                    if scope == shared {
                        anyhow::bail!("shared page has no verified current cut");
                    }
                    store
                        .commit(
                            scope.clone(),
                            Some("verified-private-cut".into()),
                            vec![ClientEvent::AccountUpdates(Default::default())],
                        )
                        .await
                        .map_err(receive_storage_error)?;
                    Ok(())
                })
                .await
                .unwrap();
            assert_eq!(error.is_some(), scope == shared);
        }
        assert_eq!(calls, vec![shared.clone(), private.clone()]);
        assert_eq!(
            store.load(shared.clone()).await.unwrap().as_deref(),
            Some("verified-shared-cut")
        );
        let heads = store.ready_inbox_heads(0, &BTreeSet::new(), 32).unwrap();
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].scope, private);
        let mut other_service = shared.clone();
        if let garth::CursorScope::CommitStream { service_id, .. } = &mut other_service {
            *service_id =
                Some(arkret::DidCoreId::new("ak:did_core:web:other-station.example").unwrap());
        }
        let mut other_service_ran = false;
        assert!(
            retries
                .run(other_service, now, async {
                    other_service_ran = true;
                    Ok(())
                })
                .await
                .unwrap()
                .is_none()
        );
        assert!(other_service_ran);
        let blocked = retries
            .run(shared.clone(), now, async {
                panic!("failed shared scope retried before its deadline")
            })
            .await
            .unwrap();
        assert!(blocked.is_none());
        assert!(
            retries
                .run(shared.clone(), now + Duration::from_secs(2), async {
                    Ok(())
                })
                .await
                .unwrap()
                .is_none()
        );
        assert!(retries.failures.is_empty());
        let storage = retries
            .run(shared, now, async {
                Err(receive_storage_error(anyhow::anyhow!(
                    "durable write failed"
                )))
            })
            .await;
        assert!(storage.unwrap_err().is::<ReceiveStorageFailure>());
        assert!(retries.failures.is_empty());
    }

    #[test]
    fn recovery_isolates_exact_stream_pending_but_preserves_account_batch_barrier() {
        let id = |byte| arkret::EventId::from_digest(arkret::DigestSuite::Sha256, [byte; 32]);
        let realm = arkret::RealmId::from_event_id(&id(20));
        let shared = garth::CursorScope::CommitStream {
            service_id: None,
            stream_ref: arkret::StreamRef::Realm {
                realm_id: realm.clone(),
            },
        };
        let private = garth::CursorScope::CommitStream {
            service_id: None,
            stream_ref: arkret::StreamRef::Realm {
                realm_id: arkret::RealmId::from_event_id(&id(21)),
            },
        };
        let pending = std::collections::BTreeSet::from([shared.clone()]);
        let barrier = RecoveryBarrier::new(&pending).unwrap();
        assert!(!barrier.available(&shared));
        assert!(barrier.available(&private));
        let both = std::collections::BTreeSet::from([shared, private.clone()]);
        assert!(!RecoveryBarrier::new(&both).unwrap().available(&private));
        let aggregate = garth::CursorScope::Account {
            service_id: None,
            actor_id: arkret::ActorId::account(arkret::AccountId::new(
                arkret::DidCoreId::new("ak:did_core:web:agent.example").unwrap(),
                arkret::DidCoreId::new("ak:did_core:web:station.example").unwrap(),
            )),
            device_id: arkret::DeviceId::new("ak:device:01964139-0000-7000-8000-000000000001")
                .unwrap(),
        };
        assert!(RecoveryBarrier::new(&std::collections::BTreeSet::from([aggregate])).is_none());
    }

    #[test]
    fn forward_scans_stay_inside_the_snapshot_cut_during_concurrent_writes() {
        let realm = arkret::RealmId::from_event_id(&arkret::EventId::from_digest(
            arkret::DigestSuite::Sha256,
            [1; 32],
        ));
        let stream = arkret::StreamRef::Realm { realm_id: realm };
        let head = arkret::CommitStreamHead {
            stream_ref: stream.clone(),
            stream_position: 28,
            commit_id: arkret::StreamCommitId::from_digest([2; 32]),
        };
        // Later appends cannot enter a request ending at the captured cap.
        assert_eq!(
            own_station_scan_limit(&stream, std::slice::from_ref(&head), 27).unwrap(),
            1
        );
        assert_eq!(
            own_station_scan_limit(&stream, std::slice::from_ref(&head), 28).unwrap(),
            0
        );
        assert!(own_station_scan_limit(&stream, std::slice::from_ref(&head), 29).is_err());
        assert!(own_station_scan_limit(&stream, &[], 27).is_err());
        assert!(own_station_scan_limit(&stream, &[head.clone(), head.clone()], 27).is_err());
        let mut distant = head;
        distant.stream_position = 1000;
        assert_eq!(
            own_station_scan_limit(&stream, &[distant], 27).unwrap(),
            200
        );
    }

    #[test]
    fn recovery_and_live_scans_reject_wrong_stream_generation_and_forked_cuts() {
        let event = arkret::EventId::from_digest(arkret::DigestSuite::Sha256, [1; 32]);
        let realm = arkret::RealmId::from_event_id(&event);
        let stream = arkret::StreamRef::Realm {
            realm_id: realm.clone(),
        };
        let commit_id = arkret::StreamCommitId::from_digest([2; 32]);
        // This fixture tests cut binding of an already authenticated result,
        // not governance signature verification or producer-proof validity.
        let item = arkret::CommittedEventView::Withheld(arkret::CommittedEventWithheldView {
            commit: arkret::StreamCommit {
                commit_id: commit_id.clone(),

                stream_ref: stream.clone(),
                stream_position: 2,
                previous_commit_ref: Some(arkret::StreamCommitId::from_digest([1; 32])),
                event_ref: event.clone(),
                governance_generation: 1,
                authority_ref: arkret::StreamCommitAuthorityRef::GenesisOrChangeEvent(event),
                committed_at: arkret_canonical::Timestamp::now(),
                producer_signer_fact_digest: None,
                signature: arkret::DetachedObjectSignature {
                    verification_method: arkret::DidUrl::new("did:web:station.example#notary")
                        .unwrap(),
                    created_at: arkret_canonical::Timestamp::now(),
                    signature: arkret::Base64UrlString::new("AA").unwrap(),
                },
            },
            event_disclosure: arkret::EventDisclosure {
                status: arkret::EventDisclosureStatus::Withheld,
            },
        });
        let head = arkret::CommitStreamHead {
            stream_ref: stream,
            stream_position: 2,
            commit_id,
        };
        assert!(require_own_station_scan_cut(&item, std::slice::from_ref(&head), 1).is_ok());
        assert!(require_own_station_scan_cut(&item, std::slice::from_ref(&head), 0).is_err());
        assert!(require_own_station_scan_cut(&item, &[], 1).is_err());
        assert!(require_own_station_scan_cut(&item, &[head.clone(), head.clone()], 1).is_err());
        let mut forked = head.clone();
        forked.commit_id = arkret::StreamCommitId::from_digest([3; 32]);
        assert!(require_own_station_scan_cut(&item, &[forked], 1).is_err());
        let mut stale = head.clone();
        stale.stream_position = 1;
        assert!(require_own_station_scan_cut(&item, &[stale], 1).is_err());
        let mut foreign = head;
        foreign.stream_ref = arkret::StreamRef::Realm {
            realm_id: arkret::RealmId::from_event_id(&arkret::EventId::from_digest(
                arkret::DigestSuite::Sha256,
                [4; 32],
            )),
        };
        assert!(require_own_station_scan_cut(&item, &[foreign], 1).is_err());
    }

    #[test]
    fn accepted_welcome_checkpoint_discovers_scope_before_current_cache_and_fences_endpoint() {
        let home = tempfile::tempdir().unwrap();
        let crypto = FileArkretCryptoStore::new(home.path(), "installed-scope-discovery".into());
        let mut state = crypto.load().unwrap();
        let id = |byte| arkret::EventId::from_digest(arkret::DigestSuite::Sha256, [byte; 32]);
        let service = arkret::DidCoreId::new("ak:did_core:web:scope-station.example").unwrap();
        let principal = arkret::DidCoreId::new("ak:did_core:web:scope-agent.example").unwrap();
        let actor =
            arkret::ActorId::account(arkret::AccountId::new(principal.clone(), service.clone()));
        let endpoint = arkret::MlsEndpointIdentity::AgentRuntime {
            agent_id: principal,
            verification_method: arkret::DidUrl::new("did:web:scope-agent.example#runtime")
                .unwrap(),
            agent_key_authorize_event_id: id(9),
        };
        let realm = arkret::RealmId::from_event_id(&id(1));
        let scopes = [
            arkret::ScopeRef::Realm {
                realm_id: realm.clone(),
            },
            arkret::ScopeRef::Realm {
                realm_id: arkret::RealmId::from_event_id(&id(2)),
            },
        ];
        let streams = scopes
            .iter()
            .map(|scope| arkret::StreamRef::from_scope(scope, None).unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        let cursors = streams
            .iter()
            .map(|stream| garth::CursorScope::CommitStream {
                service_id: Some(service.clone()),
                stream_ref: stream.clone(),
            })
            .collect::<Vec<_>>();
        for scope in scopes {
            let group = scope.canonical_mls_group_id().unwrap();
            // This test covers discovery metadata only, not MLS installation.
            state.mls_group_states.insert(
                group.to_string(),
                arkret::MlsGroupStateRecord {
                    group_id: group,
                    actor_id: actor.clone(),
                    endpoint: endpoint.clone(),
                    epoch: 1,
                    serialized_state: Default::default(),
                    updated_at: arkret_canonical::Timestamp::now(),
                },
            );
        }
        assert!(state.mls_station_currents.is_empty());
        assert_eq!(
            installed_scan_scopes(&state, cursors.clone(), &actor, Some(&service), &endpoint)
                .unwrap(),
            streams
        );
        assert!(
            installed_scan_scopes(&state, Vec::new(), &actor, Some(&service), &endpoint)
                .unwrap()
                .is_empty()
        );
        assert!(
            installed_scan_scopes(&state, cursors.clone(), &actor, None, &endpoint)
                .unwrap()
                .is_empty()
        );
        // A re-admission may have installed a new group above an old cursor,
        // but the consume retry (not an ordinary scan) must run first.
        let scope = arkret::ScopeRef::Realm {
            realm_id: realm.clone(),
        };
        let pending = savfox_channels::arkret::ArkretMlsWelcomeConsumeBinding {
            keypackage_ref: "pending-package".into(),
            claim_id: "pending-claim".into(),
            welcome_ref: Some("pending-welcome".into()),
            realm_id: Some(realm.to_string()),
            strand_id: None,
            mls_group_id: scope.canonical_mls_group_id().unwrap().to_string(),
            epoch: 1,
            group_state_ref: Some(id(3).to_string()),
            recipient_durable_receipt: None,
            verified_leaf_bindings: Vec::new(),
        };
        state
            .mls_welcome_consume_bindings
            .insert(pending.cache_key(), pending);
        let ready =
            installed_scan_scopes(&state, cursors.clone(), &actor, Some(&service), &endpoint)
                .unwrap();
        assert_eq!(ready.len(), 1);
        assert!(!ready.contains(&arkret::StreamRef::Realm { realm_id: realm }));

        let other_actor = arkret::ActorId::account(arkret::AccountId::new(
            arkret::DidCoreId::new("ak:did_core:web:other-agent.example").unwrap(),
            service.clone(),
        ));
        assert!(
            installed_scan_scopes(
                &state,
                cursors.clone(),
                &other_actor,
                Some(&service),
                &endpoint
            )
            .unwrap()
            .is_empty()
        );
        let mut replaced = endpoint;
        if let arkret::MlsEndpointIdentity::AgentRuntime {
            agent_key_authorize_event_id,
            ..
        } = &mut replaced
        {
            *agent_key_authorize_event_id = id(10);
        }
        assert!(
            installed_scan_scopes(&state, cursors, &actor, Some(&service), &replaced)
                .unwrap()
                .is_empty()
        );
    }
}

type BoundCurrent = arkret::http_client::own_station_results::BoundOwnStationResponse<
    arkret::StreamRef,
    arkret::RealmStateSnapshot,
>;

enum ReceiveCut {
    Realm(BoundCurrent),
    Sidecar {
        page: arkret::http_client::own_station_results::BoundOwnStationResponse<
            arkret::StreamScanRequestBody,
            arkret::StreamScanResponseBody,
        >,
        head: arkret::CommitStreamHead,
    },
}

impl ReceiveCut {
    fn coverage(&self) -> anyhow::Result<(&[arkret::CommitStreamHead], u64)> {
        match self {
            Self::Realm(response) => {
                let value = response.value()?;
                Ok((&value.visible_stream_heads, value.governance_generation))
            }
            Self::Sidecar { page, head } => {
                page.value()?;
                Ok((std::slice::from_ref(head), 0))
            }
        }
    }

    fn install(
        &self,
        replica: &mut garth::own_station_results::OwnStationReplica,
    ) -> anyhow::Result<()> {
        if let Self::Realm(response) = self {
            replica.install_bound_snapshot(response)?;
        }
        Ok(())
    }

    fn check_refresh(&self, after: &Self) -> anyhow::Result<()> {
        if let (Self::Sidecar { head: first, .. }, Self::Sidecar { head: last, .. }) = (self, after)
        {
            anyhow::ensure!(
                last.stream_ref == first.stream_ref
                    && (last.stream_position > first.stream_position || last == first),
                "Sidecar visible head rolled back or forked during its read"
            );
        }
        Ok(())
    }

    fn check_page_floor(&self, actual: &arkret::StreamScanResponseBody) -> anyhow::Result<()> {
        if let Self::Sidecar { page, .. } = self {
            anyhow::ensure!(
                page.value()?.readable_floor == actual.readable_floor,
                "Sidecar readable floor changed during the same receive pass"
            );
            for row in &actual.committed_events {
                anyhow::ensure!(
                    arkret_wire::detached_signature_service_id(&row.commit().signature)?
                        == page.session().account_id().station_id,
                    "Sidecar Commit belongs to another home Station"
                );
            }
        }
        Ok(())
    }
}

// An installed private stream has a durable Add/Commit checkpoint. Its currently
// readable last row bounds the scan without disclosing other streams or state.
async fn receive_cut(
    own: &arkret::http_client::own_station_results::OwnStationStateClient,
    stream: &arkret::StreamRef,
    service: Option<&arkret::DidCoreId>,
    budget: &mut ScopeReadBudget,
    private: bool,
) -> anyhow::Result<ReceiveCut> {
    if !private {
        let realm = stream.require_realm_id()?;
        let snapshot = budget
            .run(
                service,
                ScopeReadOperation::SnapshotHead(realm.clone()),
                tokio::time::Instant::now(),
                async { Ok(own.snapshot_head(stream).await?) },
            )
            .await?;
        return Ok(ReceiveCut::Realm(snapshot));
    }
    let request = arkret::StreamScanRequestBody {
        stream_ref: stream.clone(),
        direction: arkret::StreamScanDirection::Before(None),
        limit: 1,
    };
    let page = budget
        .run(
            service,
            ScopeReadOperation::SidecarHead(stream.clone()),
            tokio::time::Instant::now(),
            async { Ok(own.scan_commit_stream(&request).await?) },
        )
        .await?;
    let value = page.value()?;
    value.validate_for_request(&request)?;
    let [last] = value.committed_events.as_slice() else {
        return Err(ScopeVisibilityPending.into());
    };
    let commit = last.commit();
    commit.validate_content_address()?;
    anyhow::ensure!(
        value.readable_floor.is_some()
            && commit.governance_generation == 0
            && arkret_wire::detached_signature_service_id(&commit.signature)?
                == own.session()?.account_id().station_id,
        "personal Sidecar head lacks its native readable floor or generation"
    );
    let head = arkret::CommitStreamHead {
        stream_ref: stream.clone(),
        stream_position: commit.stream_position,
        commit_id: commit.commit_id.clone(),
    };
    Ok(ReceiveCut::Sidecar { page, head })
}

fn receive_replica(
    stream: &arkret::StreamRef,
    project: &arkret::RealmId,
) -> anyhow::Result<garth::own_station_results::OwnStationReplica> {
    use garth::own_station_results::OwnStationReplica;
    match stream {
        arkret::StreamRef::Realm { realm_id } if realm_id != project => {
            Ok(OwnStationReplica::for_sidecar(realm_id.clone()))
        }
        _ if stream.realm_id() == Some(project) => {
            Ok(OwnStationReplica::for_stream(stream.clone()))
        }
        _ => anyhow::bail!("unexpected private control stream"),
    }
}

async fn restore_visible_checkpoint(
    own: &arkret::http_client::own_station_results::OwnStationStateClient,
    replica: &mut garth::own_station_results::OwnStationReplica,
    previous: &arkret::CommitStreamHead,
    cut: &ReceiveCut,
    service: Option<&arkret::DidCoreId>,
    read_budget: &mut ScopeReadBudget,
) -> anyhow::Result<u16> {
    cut.install(replica)?;
    let (heads, _) = cut.coverage()?;
    if !heads
        .iter()
        .any(|head| head.stream_ref == previous.stream_ref)
    {
        // A valid current cut may temporarily hide an installed stream during
        // roster convergence. Retain its durable head, without issuing a read
        // that the current cut does not authorize or clearing failed retries.
        return Err(ScopeVisibilityPending.into());
    }
    let limit = own_station_scan_limit(&previous.stream_ref, heads, previous.stream_position)?;
    read_budget
        .run(
            service,
            ScopeReadOperation::Checkpoint(previous.stream_ref.clone()),
            tokio::time::Instant::now(),
            async { Ok(replica.restore_checkpoint_head(own, previous).await?) },
        )
        .await?;
    // Recheck the same current cut against the now re-admitted exact original;
    // a snapshot at the checkpoint position must not substitute another head.
    cut.install(replica)?;
    let (heads, _) = cut.coverage()?;
    anyhow::ensure!(
        heads
            .iter()
            .find(|head| head.stream_ref == previous.stream_ref)
            .is_some_and(|head| head.stream_position != previous.stream_position
                || head.commit_id == previous.commit_id),
        "receive cut forks its re-admitted checkpoint"
    );
    Ok(limit)
}

async fn scan_installed_scopes(
    client: &ArkretHttpClient,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: &garth::FileStore,
    crypto_store: &FileArkretCryptoStore,
    retries: &mut ScopeMaintenanceRetries,
    read_budget: &mut ScopeReadBudget,
) -> anyhow::Result<()> {
    let actor = arkret::ActorId::account(account.actor_account_id.clone());
    let state = crypto_store.load().map_err(receive_crypto_error)?;
    // Welcome installation persists private group state and its accepted Add
    // checkpoint before ACK. Discover those streams before fetching current;
    // the current cache can legitimately be empty at the first receive tick.
    let service_id = account_subscription_service_id(channel, account)?;
    let endpoint = account_mls_endpoint(account)?;
    let (checkpoints, _) = account_store
        .scan_checkpoints()
        .await
        .map_err(receive_storage_error)?;
    let scopes = installed_scan_scopes(
        &state,
        checkpoints.keys().cloned().collect(),
        &actor,
        service_id.as_ref(),
        &endpoint,
    )?;
    for stream_ref in scopes {
        let scope = garth::CursorScope::CommitStream {
            service_id: service_id.clone(),
            stream_ref: stream_ref.clone(),
        };
        let error = retries
            .run(scope.clone(), tokio::time::Instant::now(), async {
                let mut expected = checkpoints
                    .get(&scope)
                    .cloned()
                    .context("installed Agent scope has no durable checkpoint")?;
                let checkpoint: StreamCheckpoint =
                    serde_json::from_str(&expected).map_err(receive_storage_error)?;
                let content = client.for_stream(&stream_ref).await?;
                let client = &content;
                let own = client.own_station()?;
                let mut replica = receive_replica(&stream_ref, client.content_project()?)?;
                let previous = &checkpoint;
                let cut = receive_cut(
                    own,
                    &stream_ref,
                    scope_service(&scope).as_ref(),
                    read_budget,
                    stream_ref.realm_id() != Some(client.content_project()?),
                )
                .await?;
                let limit = restore_visible_checkpoint(
                    own,
                    &mut replica,
                    &previous.head,
                    &cut,
                    scope_service(&scope).as_ref(),
                    read_budget,
                )
                .await?;
                own.check_session()?;
                if let ReceiveCut::Realm(snapshot) = &cut {
                    let realm_id = stream_ref.require_realm_id()?.clone();
                    let store = crypto_store.clone();
                    let actor = actor.clone();
                    let snapshot = snapshot.value()?.clone();
                    tokio::task::spawn_blocking(move || {
                        store.record_verified_realm_snapshot(&realm_id, &actor, &snapshot)
                    })
                    .await?
                    .map_err(receive_crypto_error)?;
                    own.check_session()?;
                }
                let baseline_through = checkpoint.baseline_through;
                if limit == 0 {
                    return Ok(());
                }
                let request = arkret::StreamScanRequestBody {
                    stream_ref: stream_ref.clone(),
                    direction: arkret::StreamScanDirection::After(Some(
                        checkpoint.head.stream_position,
                    )),
                    limit,
                };
                let response = read_budget
                    .run(
                        scope_service(&scope).as_ref(),
                        ScopeReadOperation::ForwardScan(stream_ref.clone()),
                        tokio::time::Instant::now(),
                        async { Ok(own.scan_commit_stream(&request).await?) },
                    )
                    .await?;
                let page = response.value()?.clone();
                // Freeze a current cut after the page read, under the same
                // own-Station session binding as the page and durable head.
                let after = receive_cut(
                    own,
                    &stream_ref,
                    scope_service(&scope).as_ref(),
                    read_budget,
                    stream_ref.realm_id() != Some(client.content_project()?),
                )
                .await?;
                cut.check_refresh(&after)?;
                cut.check_page_floor(&page)?;
                after.check_page_floor(&page)?;
                after.install(&mut replica)?;
                let (heads, generation) = after.coverage()?;
                let admitted = replica.apply_bound_scan(own, response).await?;
                admitted.rows()?;
                if page.committed_events.is_empty() {
                    return Ok(());
                }
                page.validate_for_request(&request)?;
                anyhow::ensure!(
                    previous.head.stream_ref == stream_ref
                        && page.committed_events[0]
                            .commit()
                            .previous_commit_ref
                            .as_ref()
                            == Some(&previous.head.commit_id),
                    "Agent scan does not extend the durable verified Commit head"
                );
                let (first_heads, first_generation) = cut.coverage()?;
                for item in &page.committed_events {
                    require_own_station_scan_cut(item, first_heads, first_generation)?;
                    require_own_station_scan_cut(item, heads, generation)?;
                }
                if let Some(target) = &previous.welcome_target
                    && previous.head.stream_position < target.stream_position
                    && page
                        .committed_events
                        .last()
                        .is_some_and(|row| row.commit().stream_position >= target.stream_position)
                {
                    anyhow::ensure!(
                        target.stream_ref == stream_ref
                            && page.committed_events.iter().any(|row| {
                                let commit = row.commit();
                                commit.stream_position == target.stream_position
                                    && commit.commit_id == target.commit_id
                            }),
                        "Agent scan would cross a conflicting Welcome target"
                    );
                }
                // Validate the whole page before its first write. Split the baseline
                // prefix from live work; each unit and exact head persist atomically.
                let split = page
                    .committed_events
                    .partition_point(|item| item.commit().stream_position <= baseline_through);
                for (rows, baseline) in [
                    (&page.committed_events[..split], true),
                    (&page.committed_events[split..], false),
                ] {
                    let Some(last) = rows.last().map(|item| item.commit()) else {
                        continue;
                    };
                    let mut events = rows
                        .iter()
                        .map(|item| {
                            garth::CommittedDelta::from_committed_event_view(
                                &stream_ref,
                                item.clone(),
                            )
                            .map(Box::new)
                            .map(ClientEvent::Committed)
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    if baseline {
                        // Local delivery metadata only; no account aggregate or human
                        // DeviceId is read or manufactured on the Agent transport.
                        events.insert(
                            0,
                            ClientEvent::AccountUpdates(garth::AccountUpdateContext {
                                initial_catchup: true,
                                ..Default::default()
                            }),
                        );
                    }
                    let new_checkpoint = StreamCheckpoint {
                        welcome_target: previous.welcome_target.clone(),
                        head: arkret::CommitStreamHead {
                            stream_ref: stream_ref.clone(),
                            stream_position: last.stream_position,
                            commit_id: last.commit_id.clone(),
                        },
                        baseline_through,
                    };
                    own.check_session()?;
                    let next = serde_json::to_string(&new_checkpoint)?;
                    if account_store
                        .commit_if_cursor(scope.clone(), expected, Some(next.clone()), events)
                        .await
                        .map_err(receive_storage_error)?
                        .is_none()
                    {
                        // Another handle advanced or reset this scope while the
                        // network was in flight. A fresh pass will re-authorize.
                        return Ok(());
                    }
                    expected = next;
                }
                Ok(())
            })
            .await?;
        if let Some(error) = error {
            warn!(
                "arkret: independent stream scan failed; exact scope retained for retry: {error:#}"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod recovery_tests {
    use std::io::{Read, Write};

    use arkret::http_client::own_station_results::{
        OwnStationSessionSnapshot, OwnStationSessionSource, OwnStationStateClient,
    };

    use super::*;

    #[test]
    fn recovery_slots_keep_an_active_prefix_and_rotate_new_groups() {
        for count in [1_usize, 8, 32] {
            let groups = (0..count)
                .map(|n| format!("group-{n:02}"))
                .collect::<Vec<_>>();
            let mut last = None;
            let mut seen = std::collections::BTreeSet::new();
            // One group has a long prefix. The others finish on their first pass.
            let rounds = (count - 1).div_ceil(MAX_RECOVERY_GROUPS - 1).max(1);
            for _ in 0..rounds {
                let order = recovery_order(groups.iter(), |id| id == groups[0], &mut last);
                assert_eq!(order[0], &groups[0]);
                assert!(order.len() <= MAX_RECOVERY_GROUPS);
                seen.extend(order);
            }
            assert_eq!(seen.len(), count);
        }
    }

    #[test]
    fn recovery_size_counts_encoded_bytes_and_refuses_overflow() {
        let rows = ["quoted \"x\"", "É"];
        let encoded = serde_json::to_vec(&rows).unwrap();
        let mut size = RecoverySize(MAX_RECOVERY_BYTES - encoded.len());
        serde_json::to_writer(&mut size, &rows).unwrap();
        assert_eq!(size.0, MAX_RECOVERY_BYTES);
        assert!(serde_json::to_writer(&mut size, &rows).is_err());
    }

    struct Source(StdMutex<OwnStationSessionSnapshot>);
    impl OwnStationSessionSource for Source {
        fn snapshot(&self) -> arkret::http_client::Result<OwnStationSessionSnapshot> {
            Ok(self.0.lock().unwrap().clone())
        }
    }

    fn fixture_commit(
        event: &arkret::Event,
        position: u64,
        previous: Option<arkret::StreamCommitId>,
    ) -> arkret::StreamCommit {
        let mut commit = arkret::StreamCommit {
            commit_id: arkret::StreamCommitId::from_digest([0; 32]),

            stream_ref: arkret::StreamRef::Realm {
                realm_id: event.require_realm_id().unwrap().clone(),
            },
            stream_position: position,
            previous_commit_ref: previous,
            event_ref: if position == 0 {
                event.event_id.clone()
            } else {
                arkret::EventId::from_digest(
                    arkret::canonical::DigestSuite::Sha256,
                    [position as u8; 32],
                )
            },
            governance_generation: 0,
            authority_ref: arkret::StreamCommitAuthorityRef::GenesisOrChangeEvent(
                event.event_id.clone(),
            ),
            committed_at: "2026-10-05T00:00:01.000Z".parse().unwrap(),
            producer_signer_fact_digest: None,
            signature: arkret::DetachedObjectSignature {
                verification_method: arkret::DidUrl::new("did:web:station.example#key-1").unwrap(),
                created_at: "2026-10-05T00:00:01.000Z".parse().unwrap(),
                signature: arkret::Base64UrlString::new("AA").unwrap(),
            },
        };
        seal_fixture_commit(&mut commit);
        commit
    }

    fn seal_fixture_commit(commit: &mut arkret::StreamCommit) {
        let body =
            arkret::canonical::canonical::unsigned_value(commit, &["commit_id", "signature"])
                .unwrap();
        commit.commit_id = arkret::StreamCommitId::from_digest(arkret::canonical::sha256_bytes(
            arkret::canonical::canonical_json_bytes(&body).unwrap(),
        ));
        commit.signature = arkret::signatures::detached_object::sign_detached_object(
            &arkret::canonical::canonical::unsigned_value(commit, &["signature"]).unwrap(),
            arkret::DetachedSignatureContext::StreamCommit,
            arkret::DidUrl::new("did:web:station.example#key-1").unwrap(),
            commit.committed_at,
            &ed25519_dalek::SigningKey::from_bytes(&[83; 32]),
        )
        .unwrap();
        commit.validate_content_address().unwrap();
    }

    fn historical_device() -> arkret_test_kit::pcr_genesis::HumanPcrOriginalsFixture {
        use arkret_test_kit::pcr_genesis::{HumanPcrFixtureInput, HumanPcrOriginalsFixture};
        HumanPcrOriginalsFixture::webvh(HumanPcrFixtureInput {
            station_id: &DidCoreId::new("ak:did_core:web:station.example").unwrap(),
            endpoint: &"https://station.example/".parse().unwrap(),
            root_seed: [66; 32],
            next_root_seed: [67; 32],
            device_seed: [43; 32],
            device_hpke_private_key: [68; 32],
            device_id: arkret_wire::DeviceId::new("ak:device:0196419b-0000-7000-8000-000000000001")
                .unwrap(),
            genesis_salt: arkret_wire::GenesisSalt::new(
                "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            )
            .unwrap(),
            created_at: "2026-10-04T00:00:00.000Z".parse().unwrap(),
        })
        .unwrap()
    }

    fn target() -> (arkret::Event, ed25519_dalek::SigningKey) {
        let fixture = historical_device();
        let key = fixture.device_signing_key;
        let realm_id =
            arkret::RealmId::new("ak:realm:AfF-hFqRoMbajXkPapH-xaq0xwK-UKt2ph2zTs9JZRAO").unwrap();
        let event = arkret::Event {
            event_id: arkret::EventId::from_digest(arkret::canonical::DigestSuite::Sha256, [0; 32]),
            kind: arkret::EventKind::MessageCreate,
            scope_ref: arkret::ScopeRef::Realm {
                realm_id: realm_id.clone(),
            },

            actor_id: arkret::ActorId::account(fixture.account),
            executed_by: None,
            authorization_ref: None,
            applet_id: None,
            external_ref: None,
            created_at: "2026-10-05T00:00:00.000Z".parse().unwrap(),
            semantic_refs: Vec::new(),
            payload: serde_json::from_value(json!({
                "strand_id": "ak:strand:AXh0mpVGb536xVxbSPfM4Wc_1WuXAxTYgmtXEncKM9T0",
                "track_name": "discussion",
                "content": {"kind": "ak.content.text", "body": "recovery fixture"}
            }))
            .unwrap(),
            producer_proof: None,
        };
        let mut event = arkret::AuthoredEvent::finalize_with_digest_suite(
            event,
            arkret::canonical::DigestSuite::Sha256,
        )
        .unwrap();
        arkret::signatures::sign_event(
            &mut event,
            &arkret::signatures::Ed25519DetachedJwsSigner::new(
                key.clone(),
                fixture.device_verification_method.as_str(),
            ),
            arkret::signatures::SignEventOptions::new()
                .with_created_at("2026-10-05T00:00:00.000Z".parse().unwrap()),
        )
        .unwrap();
        (event.into_event(), key)
    }

    fn http(
        bodies: Vec<Value>,
    ) -> (
        OwnStationStateClient,
        Arc<Source>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let station = DidCoreId::new("ak:did_core:web:station.example").unwrap();
        let binding = arkret::StationConnectionBinding {
            service_id: station.clone(),
            base_url: base.clone(),
            trust_domain: arkret::TrustDomainId::new("ak:trust_domain:station.example").unwrap(),
            authentication_metadata: arkret::AuthenticationMetadata::minimal(),
        };
        let session = OwnStationSessionSnapshot::new(
            binding.clone(),
            arkret::AccountId::new(
                DidCoreId::new("ak:did_core:web:alice.example").unwrap(),
                station.clone(),
            ),
            station.clone(),
            arkret::SessionGrantRef::new(
                station,
                arkret_wire::SessionGrantId::new(
                    "ak:session_grant:01904100-0000-7000-8000-000000000003",
                )
                .unwrap(),
            ),
            0,
            "test-grant".into(),
        )
        .unwrap()
        .with_provider_identity(Default::default());
        let source = Arc::new(Source(StdMutex::new(session)));
        let raw = arkret::http_client::ClientBuilder::new(url::Url::parse(&base).unwrap())
            .allow_insecure_localhost()
            .auth(arkret::http_client::Auth::Bearer("test-grant".into()))
            .build()
            .unwrap();
        let server = std::thread::spawn(move || {
            for body in bodies {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 8192];
                let header_end = loop {
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buffer[..count]);
                    if let Some(index) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                        break index + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
                assert!(headers.contains("authorization: bearer test-grant"));
                let len = headers
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("content-length:")
                            .map(|value| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                while request.len() < header_end + len {
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buffer[..count]);
                }
                let body = if let Some(expected) = body.get("__expected_scan") {
                    assert!(headers.starts_with(
                        "post /_arkret/self/streams/scan?include_authority_signatures=true "
                    ));
                    let wire: Value =
                        serde_json::from_slice(&request[header_end..header_end + len]).unwrap();
                    assert_eq!(&wire, expected);
                    body["response"].clone()
                } else if let Some(key) = body.get("__signer_key") {
                    let request: arkret::SignerKeysQueryRequestBody =
                        serde_json::from_slice(&request[header_end..header_end + len]).unwrap();
                    let entry = historical_device().endpoint_auth_bundle;
                    serde_json::to_value(arkret::SignerKeyQueryResponseBody {
                        endpoint_auth_bundles: vec![entry.clone()],
                        request_id: request.request_id,
                        stream_ref: request.stream_ref,
                        recipient_account_id: request.recipient_account_id,
                        recipient_actor_id: request.recipient_actor_id,
                        resolutions: vec![arkret::SignerKeyResolution::HistoricalResolved {
                            endpoint_bundle_ref: entry.endpoint_bundle_ref,
                            selector: request.queries[0].clone(),
                            key: serde_json::from_value(key.clone()).unwrap(),
                            accepted_at: serde_json::from_value(body["__accepted_at"].clone())
                                .unwrap(),
                        }],
                    })
                    .unwrap()
                } else {
                    body
                };
                let bytes = serde_json::to_vec(&body).unwrap();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", bytes.len()).unwrap();
                stream.write_all(&bytes).unwrap();
            }
        });
        (
            OwnStationStateClient::new(raw, binding, source.clone()).unwrap(),
            source,
            server,
        )
    }

    fn scan_snapshot(realm: &arkret::RealmId, heads: Vec<arkret::CommitStreamHead>) -> Value {
        scan_snapshot_at_floor(realm, heads, 0)
    }

    fn scan_snapshot_at_floor(
        realm: &arkret::RealmId,
        mut heads: Vec<arkret::CommitStreamHead>,
        oldest_position: u64,
    ) -> Value {
        heads.sort_by(|left, right| left.stream_ref.cmp(&right.stream_ref));
        let at = "2026-10-05T00:00:01.000Z".parse().unwrap();
        let signature = arkret::DetachedObjectSignature {
            verification_method: arkret::DidUrl::new("did:web:station.example#key-1").unwrap(),
            created_at: at,
            signature: arkret::Base64UrlString::new("AA").unwrap(),
        };
        let mut snapshot = arkret::RealmStateSnapshot {
            snapshot_id: arkret::RealmSnapshotId::from_digest([1; 32]),
            realm_id: realm.clone(),
            governance_generation: 0,
            retention_and_history_floor: arkret::RetentionAndHistoryFloor {
                history_access: arkret::HistoryAccess::SinceJoin,
                stream_floors: heads
                    .iter()
                    .map(|head| arkret::StreamHistoryFloor {
                        stream_ref: head.stream_ref.clone(),
                        oldest_position,
                    })
                    .collect(),
            },
            visible_stream_heads: heads,
            current_state_entries: vec![],
            created_at: at,
            signature,
        };
        let body =
            arkret::canonical::canonical::unsigned_value(&snapshot, &["snapshot_id", "signature"])
                .unwrap();
        snapshot.snapshot_id =
            arkret::RealmSnapshotId::from_digest(arkret::canonical::sha256_bytes(
                arkret::canonical::canonical_json_bytes(&body).unwrap(),
            ));
        snapshot.signature = arkret::signatures::detached_object::sign_detached_object(
            &arkret::canonical::canonical::unsigned_value(&snapshot, &["signature"]).unwrap(),
            arkret::DetachedSignatureContext::RealmSnapshot,
            arkret::DidUrl::new("did:web:station.example#key-1").unwrap(),
            at,
            &ed25519_dalek::SigningKey::from_bytes(&[83; 32]),
        )
        .unwrap();
        serde_json::json!({
            "manifest": snapshot,
            "page": arkret_wire::SnapshotPage {
                snapshot_id: snapshot.snapshot_id.clone(),
                page_index: 0,
                entries: Vec::new(),
                next_cursor: None,
            }
        })
    }

    #[test]
    fn private_welcome_requires_the_controller_and_its_home_station() {
        let (event, _) = target();
        let owner = event.actor_id.as_account_id().unwrap();
        let mut commit = fixture_commit(&event, 0, None);
        governance::require_sidecar_controller(&event, &commit, owner).unwrap();
        let other = arkret::AccountId::new(
            arkret::DidCoreId::new("ak:did_core:web:other.example").unwrap(),
            owner.station_id.clone(),
        );
        assert!(governance::require_sidecar_controller(&event, &commit, &other).is_err());
        commit.governance_generation = 1;
        assert!(governance::require_sidecar_controller(&event, &commit, owner).is_err());
        commit.governance_generation = 0;
        commit.signature.verification_method =
            arkret::DidUrl::new("did:web:other.example#key").unwrap();
        assert!(governance::require_sidecar_controller(&event, &commit, owner).is_err());
    }

    #[tokio::test]
    async fn installed_personal_sidecar_resumes_above_floor_with_target_scans_only() {
        let (event, _) = target();
        let stream = arkret::StreamRef::Realm {
            realm_id: arkret::RealmId::from_event_id(&event.event_id),
        };
        let mut base = fixture_commit(
            &event,
            7,
            Some(arkret::StreamCommitId::from_digest([6; 32])),
        );
        base.stream_ref = stream.clone();
        seal_fixture_commit(&mut base);
        let mut tail = fixture_commit(&event, 8, Some(base.commit_id.clone()));
        tail.stream_ref = stream.clone();
        seal_fixture_commit(&mut tail);
        let previous = arkret::CommitStreamHead {
            stream_ref: stream.clone(),
            stream_position: 7,
            commit_id: base.commit_id.clone(),
        };
        let page = |row: &arkret::StreamCommit, truncated| {
            json!({
                "committed_events":[{"commit": row, "event_disclosure": {"status":"withheld"}}],
                "readable_floor": {"oldest_position":7, "floor_commit_id":base.commit_id, "floor_reason_code":"membership_join"},
                "truncated":truncated
            })
        };
        let expected = |direction, response| {
            json!({"__expected_scan": arkret::StreamScanRequestBody {
            stream_ref: stream.clone(), direction, limit: 1 }, "response":response})
        };
        let (own, _, server) = http(vec![
            expected(arkret::StreamScanDirection::Before(None), page(&tail, true)),
            expected(
                arkret::StreamScanDirection::Before(Some(8)),
                page(&base, false),
            ),
            expected(
                arkret::StreamScanDirection::After(Some(7)),
                page(&tail, false),
            ),
            expected(arkret::StreamScanDirection::Before(None), page(&tail, true)),
        ]);
        let mut budget = ScopeReadBudget::default();
        let mut replica = receive_replica(&stream, &event.require_realm_id().unwrap()).unwrap();
        let cut = receive_cut(&own, &stream, None, &mut budget, true)
            .await
            .unwrap();
        let limit =
            restore_visible_checkpoint(&own, &mut replica, &previous, &cut, None, &mut budget)
                .await
                .unwrap();
        assert_eq!(limit, 1);
        let request = arkret::StreamScanRequestBody {
            stream_ref: stream.clone(),
            direction: arkret::StreamScanDirection::After(Some(7)),
            limit,
        };
        let response = own.scan_commit_stream(&request).await.unwrap();
        let after = receive_cut(&own, &stream, None, &mut budget, true)
            .await
            .unwrap();
        cut.check_page_floor(response.value().unwrap()).unwrap();
        after.check_page_floor(response.value().unwrap()).unwrap();
        let admitted = replica.apply_bound_scan(&own, response).await.unwrap();
        let (heads, generation) = after.coverage().unwrap();
        require_own_station_scan_cut(&admitted.rows().unwrap()[0], heads, generation).unwrap();
        assert_eq!(replica.head(&stream).unwrap().commit_id, tail.commit_id);
        assert!(replica.snapshot().is_none());
        assert!(
            replica
                .head(&arkret::StreamRef::Realm {
                    realm_id: event.require_realm_id().unwrap()
                })
                .is_none()
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn hidden_installed_stream_waits_for_current_before_exact_checkpoint_read() {
        let (event, _) = target();
        let stream_commit = fixture_commit(&event, 0, None);
        let mut private = stream_commit.clone();
        private.stream_ref = arkret::StreamRef::Realm {
            realm_id: arkret::RealmId::from_event_id(&event.event_id),
        };
        seal_fixture_commit(&mut private);
        let previous = arkret::CommitStreamHead {
            stream_ref: private.stream_ref.clone(),
            stream_position: 0,
            commit_id: private.commit_id.clone(),
        };
        let page = json!({"committed_events":[{"commit":private,"event_disclosure":{"status":"withheld"}}],"readable_floor":{"oldest_position":0,"floor_commit_id":private.commit_id,"floor_reason_code":"stream_start"},"truncated":false});
        let expected = |direction, response| {
            json!({"__expected_scan":arkret::StreamScanRequestBody{
            stream_ref:previous.stream_ref.clone(),direction,limit:1
        },"response":response})
        };
        let (own, _, server) = http(vec![
            expected(
                arkret::StreamScanDirection::Before(None),
                json!({"committed_events":[],"truncated":false}),
            ),
            expected(arkret::StreamScanDirection::Before(None), page.clone()),
            expected(arkret::StreamScanDirection::Before(Some(1)), page),
        ]);
        let mut budget = ScopeReadBudget::default();
        let mut replica =
            garth::own_station_results::OwnStationReplica::for_stream(previous.stream_ref.clone());
        let error = receive_cut(&own, &previous.stream_ref, None, &mut budget, true)
            .await
            .err()
            .unwrap();
        assert!(error.is::<ScopeVisibilityPending>());
        assert!(replica.head(&previous.stream_ref).is_none());
        assert!(budget.attempts.is_empty());
        let visible = receive_cut(&own, &previous.stream_ref, None, &mut budget, true)
            .await
            .unwrap();
        assert_eq!(
            restore_visible_checkpoint(&own, &mut replica, &previous, &visible, None, &mut budget,)
                .await
                .unwrap(),
            0
        );
        assert_eq!(replica.head(&previous.stream_ref), Some(&previous));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn visible_checkpoint_rejects_snapshot_fork_after_exact_read() {
        let (event, _) = target();
        let commit = fixture_commit(&event, 0, None);
        let previous = arkret::CommitStreamHead {
            stream_ref: commit.stream_ref.clone(),
            stream_position: 0,
            commit_id: commit.commit_id.clone(),
        };
        let mut fork = previous.clone();
        fork.commit_id = arkret::StreamCommitId::from_digest([17; 32]);
        let (own, _, server) = http(vec![
            scan_snapshot(&event.require_realm_id().unwrap(), vec![fork]),
            json!({"committed_events":[{"commit":commit,"event_disclosure":{"status":"withheld"}}],"readable_floor":{"oldest_position":0,"floor_commit_id":commit.commit_id,"floor_reason_code":"stream_start"},"truncated":false}),
        ]);
        let snapshot = ReceiveCut::Realm(
            own.snapshot_head(&event.stream_ref().unwrap())
                .await
                .unwrap(),
        );
        let mut replica =
            garth::own_station_results::OwnStationReplica::new(event.require_realm_id().unwrap());
        let error = restore_visible_checkpoint(
            &own,
            &mut replica,
            &previous,
            &snapshot,
            None,
            &mut ScopeReadBudget::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("fork"));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn visible_checkpoint_rejects_late_session_before_read() {
        let (event, _) = target();
        let commit = fixture_commit(&event, 0, None);
        let previous = arkret::CommitStreamHead {
            stream_ref: commit.stream_ref.clone(),
            stream_position: 0,
            commit_id: commit.commit_id,
        };
        let (own, source, server) = http(vec![scan_snapshot(
            &event.require_realm_id().unwrap(),
            vec![previous.clone()],
        )]);
        let snapshot = ReceiveCut::Realm(
            own.snapshot_head(&event.stream_ref().unwrap())
                .await
                .unwrap(),
        );
        let old = source.snapshot().unwrap();
        *source.0.lock().unwrap() = OwnStationSessionSnapshot::new(
            old.binding().clone(),
            old.account_id().clone(),
            old.account_id().station_id.clone(),
            old.grant_ref().clone(),
            old.epoch(),
            "test-grant".into(),
        )
        .unwrap()
        .with_provider_identity(Default::default());
        let mut replica =
            garth::own_station_results::OwnStationReplica::new(event.require_realm_id().unwrap());
        let error = restore_visible_checkpoint(
            &own,
            &mut replica,
            &previous,
            &snapshot,
            None,
            &mut ScopeReadBudget::default(),
        )
        .await
        .unwrap_err();
        assert!(!error.is::<ScopeVisibilityPending>());
        assert!(replica.head(&previous.stream_ref).is_none());
        server.join().unwrap();
    }

    #[tokio::test]
    async fn mls_prefix_page_requires_matching_authorized_nonzero_floor() {
        for snapshot_floor in [1, 2] {
            let (event, _) = target();
            let base = fixture_commit(
                &event,
                1,
                Some(arkret::StreamCommitId::from_digest([19; 32])),
            );
            let next = fixture_commit(&event, 2, Some(base.commit_id.clone()));
            let base_head = arkret::CommitStreamHead {
                stream_ref: base.stream_ref.clone(),
                stream_position: 1,
                commit_id: base.commit_id.clone(),
            };
            let next_head = arkret::CommitStreamHead {
                stream_ref: next.stream_ref.clone(),
                stream_position: 2,
                commit_id: next.commit_id.clone(),
            };
            let floor = json!({"oldest_position":1,"floor_commit_id":base.commit_id,"floor_reason_code":"membership_join"});
            let (own, _, server) = http(vec![
                json!({"committed_events":[{"commit":base,"event_disclosure":{"status":"withheld"}}],"readable_floor":floor,"truncated":false}),
                json!({"committed_events":[{"commit":next,"event_disclosure":{"status":"withheld"}}],"readable_floor":floor,"truncated":false}),
                scan_snapshot_at_floor(
                    &event.require_realm_id().unwrap(),
                    vec![next_head],
                    snapshot_floor,
                ),
            ]);
            let mut replica = garth::own_station_results::OwnStationReplica::new(
                event.require_realm_id().unwrap().clone(),
            );
            replica
                .restore_checkpoint_head(&own, &base_head)
                .await
                .unwrap();
            let response = own
                .scan_commit_stream(&arkret::StreamScanRequestBody {
                    stream_ref: base_head.stream_ref.clone(),
                    direction: arkret::StreamScanDirection::After(Some(1)),
                    limit: 1,
                })
                .await
                .unwrap();
            // The restored checkpoint already admits the previous page's
            // exact floor. The production path must also match the fresh cut.
            let result =
                super::super::governance::admit_mls_prefix_page(&own, &mut replica, response).await;
            if snapshot_floor == 1 {
                assert_eq!(
                    result.unwrap().rows().unwrap()[0].commit().stream_position,
                    2
                );
            } else {
                assert!(
                    result
                        .err()
                        .expect("mismatched snapshot floor was admitted")
                        .to_string()
                        .contains("different history floors")
                );
                assert_eq!(replica.head(&base_head.stream_ref), Some(&base_head));
            }
            server.join().unwrap();
        }
    }

    fn signed_row() -> (arkret::Event, arkret::StreamCommit, Value) {
        let (event, key) = target();
        // Transport fixture inputs describe an independently located original
        // PCR authorization. They do not prove actual PG admission/archival or
        // download PCR history; the real historical query and Event Ed checks
        // remain the client's only producer-key verification path here.
        let authorization_event = arkret::EventId::from_digest(
            arkret::canonical::DigestSuite::Sha256,
            arkret::canonical::sha256_bytes(b"recovery original Device authorization"),
        );
        let pcr_create = arkret::EventId::from_digest(
            arkret::canonical::DigestSuite::Sha256,
            arkret::canonical::sha256_bytes(b"recovery original PCR genesis"),
        );
        let mut pcr_genesis = fixture_commit(&event, 0, None);

        pcr_genesis.stream_ref = arkret::StreamRef::Realm {
            realm_id: arkret::RealmId::from_event_id(&pcr_create),
        };
        pcr_genesis.event_ref = pcr_create.clone();
        pcr_genesis.authority_ref =
            arkret::StreamCommitAuthorityRef::GenesisOrChangeEvent(pcr_create.clone());
        pcr_genesis.committed_at = "2026-10-05T00:00:00.000Z".parse().unwrap();
        seal_fixture_commit(&mut pcr_genesis);
        let mut authorization = fixture_commit(&event, 1, Some(pcr_genesis.commit_id.clone()));
        authorization.event_ref = authorization_event;

        authorization.stream_ref = arkret::StreamRef::Realm {
            realm_id: arkret::RealmId::from_event_id(&pcr_create),
        };
        authorization.authority_ref =
            arkret::StreamCommitAuthorityRef::GenesisOrChangeEvent(pcr_create);
        authorization.committed_at = "2026-10-05T00:00:00.000Z".parse().unwrap();
        seal_fixture_commit(&mut authorization);
        let resolved = arkret::ResolvedSignerKey {
            public_key_base64url: arkret::Base64UrlString::new(
                arkret::canonical::base64url_encode(key.verifying_key().as_bytes()),
            )
            .unwrap(),
            authorization_ref: arkret::CommittedEventRef {
                event_id: authorization.event_ref.clone(),
                commit_id: authorization.commit_id.clone(),
                stream_ref: authorization.stream_ref.clone(),
                stream_position: authorization.stream_position,
            },
            revision_anchor: arkret::CurrentRevision {
                commit_id: authorization.commit_id.clone(),
                stream_position: authorization.stream_position,
            },
            governance_generation: authorization.governance_generation,
        };
        let human = event.account_device_producer().unwrap().unwrap();
        assert_eq!(
            human.account_id.station_id,
            DidCoreId::new("ak:did_core:web:station.example").unwrap()
        );
        assert!(
            authorization.committed_at
                <= "2026-10-05T00:00:01.000Z"
                    .parse::<arkret_canonical::Timestamp>()
                    .unwrap()
        );
        let original_fact =
            arkret_models_kernel::authority_commit::AccountDeviceHistoricalSignerFact {
                endpoint_bundle_ref: historical_device().endpoint_auth_bundle.endpoint_bundle_ref,
                event_id: event.event_id.clone(),
                actor: event.actual_signer().clone(),
                device_id: human.device_id,
                verification_method: event
                    .producer_proof
                    .as_ref()
                    .unwrap()
                    .verification_method
                    .clone(),
                key: resolved.clone(),
                accepted_at: authorization.committed_at,
            };
        original_fact
            .validate_event_binding(&event, arkret::canonical::DigestSuite::Sha256)
            .unwrap();
        let mut first = fixture_commit(&event, 0, None);
        first.producer_signer_fact_digest = Some(original_fact.digest().unwrap());
        seal_fixture_commit(&mut first);
        assert_ne!(resolved.authorization_ref.commit_id, first.commit_id);
        assert_ne!(resolved.authorization_ref.event_id, first.event_ref);
        assert_ne!(resolved.authorization_ref.stream_ref, first.stream_ref);
        assert_ne!(original_fact.accepted_at, first.committed_at);
        (
            event,
            first,
            json!({"__signer_key":resolved,"__accepted_at":original_fact.accepted_at}),
        )
    }

    #[tokio::test]
    async fn after_scan_only_drains_fresh_work_under_the_maintained_session() {
        let home = tempfile::tempdir().unwrap();
        let store = garth::FileStore::open(home.path().join("after-scan.json")).unwrap();
        let (event, _) = target();
        let scope = garth::CursorScope::CommitStream {
            service_id: None,
            stream_ref: event.stream_ref().unwrap(),
        };
        store
            .commit(
                scope.clone(),
                Some("head".into()),
                vec![ClientEvent::AccountUpdates(Default::default())],
            )
            .await
            .unwrap();
        let mut heads = store.ready_inbox_heads(0, &BTreeSet::new(), 2).unwrap();
        let (own, _, server) = http(vec![]);
        server.join().unwrap();
        let (queue, source, server) = http(vec![]);
        server.join().unwrap();
        let mut pending = WelcomeCatchup {
            scope,
            service: own.session().unwrap().clone(),
            queue,
        };
        assert!(pending.can_drain(&own, &heads, false, || true));
        assert!(!pending.can_drain(&own, &heads, true, || true));
        assert!(!pending.can_drain(&own, &heads, false, || false));
        assert!(!pending.can_drain(&pending.queue, &heads, false, || true));
        assert!(!pending.can_drain(&own, &[heads[0].clone(), heads[0].clone()], false, || true));
        heads[0].attempts = 1;
        assert!(!pending.can_drain(&own, &heads, false, || true));
        heads[0].attempts = 0;
        let old = source.snapshot().unwrap();
        *source.0.lock().unwrap() = old.with_provider_identity(Default::default());
        assert!(!pending.can_drain(&own, &heads, false, || true));
        pending.queue = own.clone();
        assert!(pending.can_drain(&own, &heads, false, || true));
        pending.scope = garth::CursorScope::CommitStream {
            service_id: Some(pending.service.account_id().station_id.clone()),
            stream_ref: event.stream_ref().unwrap(),
        };
        assert!(!pending.can_drain(&own, &heads, false, || true));
    }

    #[tokio::test]
    async fn welcome_checkpoint_uses_one_exact_read_and_historical_proof() {
        let (event, mut commit, signer) = signed_row();
        commit.stream_position = 7;
        commit.previous_commit_ref = Some(arkret::StreamCommitId::from_digest([6; 32]));
        seal_fixture_commit(&mut commit);
        let accepted = arkret::CommittedEventFullView { event, commit };
        let stream = &accepted.commit.stream_ref;
        let request = arkret::StreamScanRequestBody {
            stream_ref: stream.clone(),
            direction: arkret::StreamScanDirection::Before(Some(8)),
            limit: 1,
        };
        let page = json!({
            "__expected_scan":request,
            "response":{
                "committed_events":[{"commit":accepted.commit,"event":accepted.event}],
                "readable_floor":{"oldest_position":7,"floor_commit_id":accepted.commit.commit_id,"floor_reason_code":"membership_join"},
                "truncated":false
            }
        });
        let (own, _, server) = http(vec![page.clone(), signer]);
        verify_checkpoint_row(&own, stream, &accepted, true)
            .await
            .unwrap();
        server.join().unwrap();

        let mut withheld = page.clone();
        withheld["response"]["committed_events"] = json!([{
            "commit":accepted.commit, "event_disclosure":{"status":"withheld"}
        }]);
        let (own, _, server) = http(vec![withheld]);
        let error = verify_checkpoint_row(&own, stream, &accepted, true)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exact visible accepted Commit"));
        server.join().unwrap();

        let mut stale = page;
        stale["response"]["readable_floor"] = json!({
            "oldest_position":6,"floor_commit_id":accepted.commit.previous_commit_ref,"floor_reason_code":"membership_join"
        });
        stale["response"]["truncated"] = json!(true);
        let (own, _, server) = http(vec![stale]);
        let error = verify_checkpoint_row(&own, stream, &accepted, true)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("this admission's Add"));
        server.join().unwrap();
    }

    fn setup(
        fork: bool,
    ) -> (
        OwnStationStateClient,
        Arc<Source>,
        std::thread::JoinHandle<()>,
        RecoveryProgress,
        arkret::EventId,
        Vec<arkret::StreamCommit>,
    ) {
        let (event, first, signer) = signed_row();
        let second = fixture_commit(&event, 1, Some(first.commit_id.clone()));
        let third = fixture_commit(
            &event,
            2,
            Some(if fork {
                first.commit_id.clone()
            } else {
                second.commit_id.clone()
            }),
        );
        let floor = json!({
            "oldest_position":0, "floor_commit_id":first.commit_id, "floor_reason_code":"stream_start"
        });
        let bodies = vec![
            json!({"committed_events":[{"commit":first,"event":event}],"readable_floor":floor,"truncated":false}),
            signer,
            json!({"committed_events":[{"commit":second,"event_disclosure":{"status":"withheld"}}],"readable_floor":floor,"truncated":false}),
            json!({"committed_events":[{"commit":third,"event_disclosure":{"status":"withheld"}}],"readable_floor":floor,"truncated":false}),
        ];
        let (own, source, server) = http(bodies);
        let progress = RecoveryProgress {
            session: own.session().unwrap().clone(),
            expected_head: arkret::CommitStreamHead {
                stream_ref: third.stream_ref.clone(),
                stream_position: 2,
                commit_id: third.commit_id.clone(),
            },
            baseline_through: 0,
            after: 0,
            replica: garth::own_station_results::OwnStationReplica::new(
                event.require_realm_id().unwrap().clone(),
            ),
            pages: Vec::new(),
            events: Vec::new(),
            retained_bytes: 0,
        };
        (
            own,
            source,
            server,
            progress,
            event.event_id,
            vec![first, second, third],
        )
    }

    async fn advance(
        recovery: &mut RecoveryProgress,
        own: &OwnStationStateClient,
        after: Option<u64>,
        targets: &mut std::collections::BTreeSet<arkret::EventId>,
    ) -> anyhow::Result<()> {
        let request = arkret::StreamScanRequestBody {
            stream_ref: recovery.expected_head.stream_ref.clone(),
            direction: arkret::StreamScanDirection::After(after),
            limit: 200,
        };
        let admitted = recovery
            .replica
            .apply_bound_scan(own, own.scan_commit_stream(&request).await?)
            .await?;
        recovery.stage(admitted, targets)
    }

    #[tokio::test]
    async fn recovery_actual_prefix_stages_target_until_exact_durable_head() {
        let (own, _, server, mut recovery, target_id, commits) = setup(false);
        let mut targets = std::collections::BTreeSet::from([target_id]);
        let home = tempfile::tempdir().unwrap();
        let store = garth::FileStore::open(home.path().join("inbox.json")).unwrap();
        let checkpoint = StreamCheckpoint {
            welcome_target: None,
            head: recovery.expected_head.clone(),
            baseline_through: 0,
        };
        let scope = garth::CursorScope::CommitStream {
            service_id: None,
            stream_ref: checkpoint.head.stream_ref.clone(),
        };
        advance(&mut recovery, &own, None, &mut targets)
            .await
            .unwrap();
        assert!(
            targets.is_empty(),
            "target is found before its durable head"
        );
        assert_eq!(recovery.events.len(), 1);
        assert!(recovery.check_publish(&own, &checkpoint).is_err());
        assert!(store.pending(10).await.unwrap().is_empty());
        advance(&mut recovery, &own, Some(0), &mut targets)
            .await
            .unwrap();
        assert!(!recovery.complete());
        assert_eq!(
            recovery.pages.len(),
            1,
            "unrelated verified prefix pages are released"
        );
        advance(&mut recovery, &own, Some(1), &mut targets)
            .await
            .unwrap();
        assert!(recovery.complete());
        let mut forked = StreamCheckpoint {
            welcome_target: None,
            head: checkpoint.head.clone(),
            baseline_through: 0,
        };
        forked.head.commit_id = commits[0].commit_id.clone();
        assert!(
            !recovery.accepts_checkpoint(&forked),
            "same-position durable fork is rejected"
        );
        forked.head.stream_position = 1;
        assert!(
            !recovery.accepts_checkpoint(&forked),
            "durable rollback is rejected"
        );
        let mut advanced = checkpoint;
        advanced.head.stream_position += 1;
        advanced.head.commit_id =
            fixture_commit(&target().0, 3, Some(commits[2].commit_id.clone())).commit_id;
        // A concurrently advanced normal cursor is never overwritten by the
        // older, now complete recovery unit.
        let cursor = serde_json::to_string(&advanced).unwrap();
        store.save(scope.clone(), cursor.clone()).await.unwrap();
        publish_recovery(recovery, &own, cursor.clone(), &store, scope.clone())
            .await
            .unwrap();
        assert_eq!(
            store.load(scope).await.unwrap().as_deref(),
            Some(cursor.as_str())
        );
        let inbox = store.pending(10).await.unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].payload.len(), 1);
        assert!(matches!(&inbox[0].payload[0], ClientEvent::Committed(_)));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn recovery_actual_fork_after_target_does_not_enqueue() {
        let (own, _, server, mut recovery, target, _) = setup(true);
        let mut targets = std::collections::BTreeSet::from([target]);
        advance(&mut recovery, &own, None, &mut targets)
            .await
            .unwrap();
        advance(&mut recovery, &own, Some(0), &mut targets)
            .await
            .unwrap();
        let error = advance(&mut recovery, &own, Some(1), &mut targets)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("fork"));
        let home = tempfile::tempdir().unwrap();
        let store = garth::FileStore::open(home.path().join("inbox.json")).unwrap();
        let checkpoint = StreamCheckpoint {
            welcome_target: None,
            head: recovery.expected_head.clone(),
            baseline_through: 0,
        };
        let scope = garth::CursorScope::CommitStream {
            service_id: None,
            stream_ref: checkpoint.head.stream_ref.clone(),
        };
        assert!(
            publish_recovery(
                recovery,
                &own,
                serde_json::to_string(&checkpoint).unwrap(),
                &store,
                scope
            )
            .await
            .is_err()
        );
        assert!(store.pending(10).await.unwrap().is_empty());
        server.join().unwrap();
    }

    #[tokio::test]
    async fn recovery_late_session_aba_discards_completed_candidates() {
        let (own, source, server, mut recovery, target, _) = setup(false);
        let mut targets = std::collections::BTreeSet::from([target]);
        advance(&mut recovery, &own, None, &mut targets)
            .await
            .unwrap();
        advance(&mut recovery, &own, Some(0), &mut targets)
            .await
            .unwrap();
        advance(&mut recovery, &own, Some(1), &mut targets)
            .await
            .unwrap();
        let old = source.snapshot().unwrap();
        *source.0.lock().unwrap() = OwnStationSessionSnapshot::new(
            old.binding().clone(),
            old.account_id().clone(),
            old.account_id().station_id.clone(),
            old.grant_ref().clone(),
            old.epoch(),
            "test-grant".into(),
        )
        .unwrap()
        .with_provider_identity(Default::default());
        assert!(
            recovery.pages[0].rows().is_err(),
            "retained actual HTTP carrier is stale"
        );
        let home = tempfile::tempdir().unwrap();
        let store = garth::FileStore::open(home.path().join("inbox.json")).unwrap();
        let checkpoint = StreamCheckpoint {
            welcome_target: None,
            head: recovery.expected_head.clone(),
            baseline_through: 0,
        };
        let scope = garth::CursorScope::CommitStream {
            service_id: None,
            stream_ref: checkpoint.head.stream_ref.clone(),
        };
        assert!(
            publish_recovery(
                recovery,
                &own,
                serde_json::to_string(&checkpoint).unwrap(),
                &store,
                scope
            )
            .await
            .is_err()
        );
        assert!(store.pending(10).await.unwrap().is_empty());
        server.join().unwrap();
    }
}

/// SAME accepted-source receiver/MLS maintenance as the original account
/// listener. Native factory owns the only inbox. No extra subscribe/ACK engine.
pub(super) async fn drive_native(
    receiver: &super::native_reply::factory::NativeReceiver,
    provider: &ArkretAgentSessionProvider,
    credentials: &savfox_channels::arkret::ArkretNativeCredentialSource,
    channel: &ArkretChannelConfig,
    account: &ArkretAccountConfig,
    account_store: garth::FileStore,
    crypto_store: FileArkretCryptoStore,
) -> anyhow::Result<()> {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut presence = tokio::time::interval(ACCOUNT_PRESENCE_REFRESH);
    presence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut recovery_due = tokio::time::Instant::now();
    let mut progress = RecoveryQueue::default();
    let mut inventory_discovery = InventoryDiscovery::new();
    let mut recovery_retries = ScopeMaintenanceRetries::default();
    let mut scan_retries = ScopeMaintenanceRetries::default();
    let mut budget = ScopeReadBudget::default();
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let client = ArkretHttpClient::from_provider(provider,&crypto_store).await?;
                // Frozen final submissions retry only original Event/MLS bytes.
                drain_pending_account_outbound(provider,&account_store,channel,account,&crypto_store).await;
                receiver.process_inbox(provider,credentials,&client,channel,account,&account_store,&crypto_store).await?;
                let _ = run_account_key_lifecycle_maintenance(&client,channel,account,&account_store,&crypto_store,"native_receive").await;
                if tokio::time::Instant::now() >= recovery_due {
                    inventory_discovery.poll(&client, account, &crypto_store).await;
                    recover_pending_content(&client,channel,account,&account_store,&crypto_store,&mut progress,&mut recovery_retries,&mut budget).await?;
                    recovery_due=tokio::time::Instant::now()+Duration::from_secs(20);
                }
                scan_installed_scopes(&client,channel,account,&account_store,&crypto_store,&mut scan_retries,&mut budget).await?;
                receiver.process_inbox(provider,credentials,&client,channel,account,&account_store,&crypto_store).await?;
            }
            _ = presence.tick() => refresh_account_presence(provider,channel,account,&crypto_store).await,
        }
    }
}

pub(super) fn native_installed_shared_scopes(
    state: &savfox_channels::arkret::ArkretCryptoStateFile,
    cursors: Vec<garth::CursorScope>,
    account: &ArkretAccountConfig,
    service: Option<&arkret::DidCoreId>,
) -> anyhow::Result<std::collections::BTreeSet<arkret::StreamRef>> {
    let actor = arkret::ActorId::account(account.actor_account_id.clone());
    let endpoint = account_mls_endpoint(account)?;
    Ok(
        installed_scan_scopes(state, cursors, &actor, service, &endpoint)?
            .into_iter()
            .filter(|stream| {
                matches!(stream, arkret::StreamRef::Realm { realm_id }
                if state.has_shared_realm_strategy(realm_id))
            })
            .collect(),
    )
}

pub(super) async fn native_actual_onboarding_heads(
    client: &ArkretHttpClient,
    scopes: &std::collections::BTreeSet<arkret::StreamRef>,
) -> anyhow::Result<Vec<arkret::CommittedEventRef>> {
    let own = client.own_station()?;
    let mut result = Vec::new();
    for stream in scopes {
        let snapshot = own.snapshot_head(stream).await?;
        let mut replica = garth::own_station_results::OwnStationReplica::for_stream(stream.clone());
        replica.install_bound_snapshot(&snapshot)?;
        let head = snapshot
            .value()?
            .visible_stream_heads
            .iter()
            .find(|head| &head.stream_ref == stream)
            .context("native onboarding installed stream lacks current accepted head")?
            .clone();
        let request = arkret::StreamScanRequestBody {
            stream_ref: stream.clone(),
            direction: arkret::StreamScanDirection::Before(Some(
                head.stream_position
                    .checked_add(1)
                    .context("native onboarding head overflow")?,
            )),
            limit: 1,
        };
        let row = own.scan_commit_stream(&request).await?;
        let [arkret::CommittedEventView::Full(exact)] = row.value()?.committed_events.as_slice()
        else {
            anyhow::bail!("native onboarding requires full visible accepted head");
        };
        exact.validate_shape()?;
        anyhow::ensure!(
            exact.commit.stream_ref == head.stream_ref
                && exact.commit.stream_position == head.stream_position
                && exact.commit.commit_id == head.commit_id,
            "native onboarding head changed"
        );
        let reference = arkret::CommittedEventRef {
            event_id: exact.event.event_id.clone(),
            commit_id: exact.commit.commit_id.clone(),
            stream_ref: exact.commit.stream_ref.clone(),
            stream_position: exact.commit.stream_position,
        };
        let exact = exact.clone();
        let verified =
            garth::own_station_results::consume_bound_scan_row(own, &reference, row).await?;
        anyhow::ensure!(
            verified.value()?.committed_events
                == vec![arkret::CommittedEventView::Full(exact.clone())],
            "native onboarding verified head changed"
        );
        exact.event.verify_producer_proof_self_consistency(
            exact.event.event_id.digest_suite_code().digest_suite(),
        )?;
        own.check_session()?;
        result.push(reference);
    }
    Ok(result)
}
