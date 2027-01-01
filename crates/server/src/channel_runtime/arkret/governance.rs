use anyhow::Context;
const MLS_WELCOME_COMMIT_SCAN_PAGE: u16 = 200;
const MLS_HISTORY_MAX_PAGES: usize = 64;
const MLS_HISTORY_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Resolve the exact accepted Commit a recipient delivery names on its own
/// independent scope stream. A matching Event that is withheld is not enough
/// to open a Welcome: the MLS layer needs the full accepted Event and commit.
pub(crate) async fn accepted_commit_for_welcome(
    http: &savfox_channels::arkret::ArkretHttpClient,
    delivery: &arkret::MlsWelcomeDelivery,
) -> anyhow::Result<arkret::CommittedEventFullView> {
    delivery.validate_shape()?;
    // The first Welcome authorizes this exact handshake original. Reading
    // application history still requires a durable consume at this endpoint.
    let own = http.own_station()?;
    let response = own
        .committed_event_get(&delivery.commit_event_ref)
        .await
        .context("read exact Welcome Commit")?;
    let bound = garth::own_station_results::consume_welcome_original(own, delivery, response)
        .await
        .context("verify exact Welcome Commit")?;
    let arkret::CommittedEventView::Full(full) = bound.into_value()? else {
        anyhow::bail!("Welcome original is withheld");
    };
    Ok(full)
}

pub(crate) async fn accepted_commit_for_event(
    http: &savfox_channels::arkret::ArkretHttpClient,
    scope: &arkret::ScopeRef,
    event_ref: &arkret::EventId,
) -> anyhow::Result<arkret::CommittedEventFullView> {
    let stream_ref = arkret::StreamRef::from_scope(scope, None)?;
    let own = http.own_station()?;
    let mut after = None;
    let mut bytes = 0usize;
    for _ in 0..MLS_HISTORY_MAX_PAGES {
        let request = arkret::StreamScanRequestBody {
            stream_ref: stream_ref.clone(),
            direction: arkret::StreamScanDirection::After(after),
            limit: MLS_WELCOME_COMMIT_SCAN_PAGE,
        };
        let response = own.scan_commit_stream(&request).await?;
        let page = response.value()?;
        bytes = bytes.saturating_add(serde_json::to_vec(page)?.len());
        anyhow::ensure!(
            bytes <= MLS_HISTORY_MAX_BYTES,
            "Welcome original lookup exceeded byte budget"
        );
        if let Some(row) = page
            .committed_events
            .iter()
            .find(|row| row.commit().event_ref == *event_ref)
        {
            let arkret::CommittedEventView::Full(full) = row else {
                anyhow::bail!("Welcome original is withheld")
            };
            anyhow::ensure!(
                full.commit.stream_ref == stream_ref && full.event.scope_ref == *scope,
                "Welcome original differs from exact delivery scope"
            );
            return exact_scanned_original(own, &full.commit, Some(full)).await;
        }
        let next = page
            .committed_events
            .last()
            .map(|row| row.commit().stream_position);
        anyhow::ensure!(
            page.truncated && next.is_some() && next != after,
            "Welcome original is absent from its readable stream"
        );
        after = next;
    }
    anyhow::bail!("Welcome original lookup exceeded bounded recovery window")
}

/// Recover the accepted prefix after a durable MLS base. The target is from
/// Garth's verified account delivery; HTTP lookup supplies only candidate bytes.
/// Each original Event and Commit crosses the own-Station session, exact
/// content-address, historical producer and continuous-stream checks.
pub(super) async fn verified_mls_prefix(
    http: &savfox_channels::arkret::ArkretHttpClient,
    target: &arkret::CommittedEventFullView,
    installed_base: &arkret::EventId,
    base_candidate: Option<arkret::CommittedEventFullView>,
    continuation: Option<arkret::StreamCommit>,
) -> anyhow::Result<(
    arkret::CommittedEventFullView,
    Vec<arkret::CommittedEventFullView>,
    Option<arkret::StreamCommit>,
)> {
    target.validate_shape()?;
    let scope = &target.event.scope_ref;
    let stream = arkret::StreamRef::from_scope(scope, None)?;
    let own = http.own_station()?;
    let base = if let Some(saved) = base_candidate.as_ref() {
        exact_scanned_original(own, &saved.commit, Some(saved)).await?
    } else {
        accepted_commit_for_event(http, scope, installed_base).await?
    };
    anyhow::ensure!(
        base.event.event_id == *installed_base
            && base.event.scope_ref == *scope
            && base.commit.stream_ref == stream
            && target.commit.stream_ref == stream,
        "historical MLS anchor scope/stream mismatch"
    );
    let mut replica = garth::own_station_results::OwnStationReplica::for_stream(stream.clone());
    replica
        .restore_checkpoint_head(own, &stream_head(&base.commit))
        .await?;
    if let Some(head) = continuation.as_ref() {
        anyhow::ensure!(
            head.stream_ref == stream
                && head.stream_position >= base.commit.stream_position
                && head.stream_position < target.commit.stream_position,
            "MLS replay continuation differs from accepted base/target"
        );
        exact_scanned_original(own, head, None).await?;
        replica
            .restore_checkpoint_head(own, &stream_head(head))
            .await?;
    }
    anyhow::ensure!(
        base.commit.stream_position < target.commit.stream_position,
        "historical MLS target does not follow installed base"
    );
    let mut position = continuation
        .as_ref()
        .map_or(base.commit.stream_position, |head| head.stream_position);
    let mut last_head = continuation;
    let mut commits = Vec::new();
    let mut prefix_bytes = 0usize;
    for _ in 0..MLS_HISTORY_MAX_PAGES {
        let scan_request = arkret::StreamScanRequestBody {
            stream_ref: stream.clone(),
            direction: arkret::StreamScanDirection::After(Some(position)),
            limit: MLS_WELCOME_COMMIT_SCAN_PAGE,
        };
        let response = own.scan_commit_stream(&scan_request).await?;
        let truncated = response.value()?.truncated;
        let verified = admit_mls_prefix_page(own, &mut replica, response).await?;
        anyhow::ensure!(
            !verified.rows()?.is_empty(),
            "historical MLS prefix did not advance"
        );
        for item in verified.rows()? {
            let arkret::CommittedEventView::Full(full) = item else {
                anyhow::bail!("historical MLS prefix contains an undisclosed Event")
            };
            let bytes = serde_json::to_vec(full)?.len();
            if prefix_bytes.saturating_add(bytes) > MLS_HISTORY_MAX_BYTES {
                anyhow::ensure!(
                    last_head.is_some(),
                    "one MLS prefix Event exceeds byte budget"
                );
                return Ok((base, commits, last_head));
            }
            prefix_bytes += bytes;
            position = full.commit.stream_position;
            last_head = Some(full.commit.clone());
            if full.event.kind == arkret::EventKind::MlsCommit {
                commits.push(full.clone());
            }
            if full.commit.event_ref == target.commit.event_ref {
                anyhow::ensure!(
                    full == target,
                    "historical MLS target differs from verified account delivery"
                );
                return Ok((base, commits, None));
            }
            anyhow::ensure!(
                position < target.commit.stream_position,
                "historical MLS prefix crossed target without its exact Event"
            );
        }
        anyhow::ensure!(
            truncated,
            "historical MLS target is absent from verified prefix"
        );
    }
    // Persist any verified MLS progress before the original durable target is
    // retried. The next cycle resumes from that newly installed accepted base.
    Ok((base, commits, last_head))
}

pub(super) async fn admit_mls_prefix_page(
    own: &arkret::http_client::own_station_results::OwnStationStateClient,
    replica: &mut garth::own_station_results::OwnStationReplica,
    response: arkret::http_client::own_station_results::BoundOwnStationResponse<
        arkret::StreamScanRequestBody,
        arkret::StreamScanResponseBody,
    >,
) -> anyhow::Result<garth::own_station_results::OwnStationScanPage> {
    // An installed MLS base is not a history-floor basis. Freeze a covering
    // authenticated current cut after the candidate page, before admitting
    // any original or advancing MLS state. Garth binds its floor and heads.
    let current = own.snapshot_head(&response.request().stream_ref).await?;
    replica.install_bound_snapshot(&current)?;
    Ok(replica.apply_bound_scan(own, response).await?)
}

/// The original signatures were checked by Garth. For a private Add also
/// bind the producer and the committing Station to the complete controller.
pub(super) fn require_sidecar_controller(
    event: &arkret::Event,
    commit: &arkret::StreamCommit,
    owner: &arkret::AccountId,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        event.actor_id.as_account_id() == Some(owner)
            && event.executed_by.is_none()
            && event.applet_id.is_none()
            && commit.governance_generation == 0
            && arkret_wire::detached_signature_service_id(&commit.signature)? == owner.station_id,
        "private Welcome Add differs from its controller or home Station"
    );
    Ok(())
}

/// Consume one Station-queued Agent Welcome. The governance Station verified
/// the delivery's producer proof when it atomically accepted the Commit and
/// enqueued the delivery; the recipient independently checks the exact claim and MLS recipient
/// material before opening its local KeyPackage private state.
pub(crate) async fn admit_owned_agent_welcome_delivery(
    http: &savfox_channels::arkret::ArkretHttpClient,
    store: &savfox_channels::arkret::FileArkretCryptoStore,
    delivery: &arkret::MlsWelcomeDelivery,
    account: &savfox_channels::arkret::ArkretAccountConfig,
) -> anyhow::Result<(bool, arkret::CommittedEventFullView)> {
    anyhow::ensure!(
        http.own_station()?.session()?.account_id() == &account.actor_account_id,
        "MLS Welcome host Account differs from current bound session"
    );
    anyhow::ensure!(
        delivery.recipient_actor_id == arkret::ActorId::account(account.actor_account_id.clone()),
        "MLS Welcome is addressed to another Agent account"
    );
    let verification_method = arkret::DidUrl::new(
        account
            .verification_method
            .as_ref()
            .context("Agent MLS verification method is unavailable")?
            .clone(),
    )
    .map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        delivery.recipient_endpoint
            == arkret::EndpointId::AgentRuntime {
                verification_method: verification_method.clone(),
            },
        "MLS Welcome is addressed to another Agent runtime key"
    );
    let authorization_ref = arkret::EventId::new(
        account
            .authorized_event_ref
            .as_ref()
            .context("Agent MLS key authorization is unavailable")?
            .clone(),
    )?;
    let accepted = accepted_commit_for_welcome(http, delivery).await?;
    if let arkret::StreamRef::Realm { realm_id } = &accepted.commit.stream_ref
        && realm_id != http.content_project()?
    {
        anyhow::ensure!(
            accepted.event.actor_id.as_account_id() == Some(&account.controller_account_id)
                && accepted.event.executed_by.is_none()
                && accepted.event.account_device_producer()?.is_some()
                && accepted.commit.governance_generation == 0
                && arkret_wire::detached_signature_service_id(&accepted.commit.signature)?
                    == account.controller_account_id.station_id,
            "private Welcome Add does not belong to the controller and home Station"
        );
    }
    http.own_station()?.check_session()?;
    if let arkret::StreamRef::Realm { realm_id } = &accepted.commit.stream_ref
        && realm_id != http.content_project()?
    {
        require_sidecar_controller(
            &accepted.event,
            &accepted.commit,
            &account.controller_account_id,
        )?;
    }
    if signed_welcome_status(store, account, delivery, &accepted)?.is_some() {
        // A lost consume response may already have closed the pending grant.
        // Resume with the saved receipt, without a second install or claim read.
        return Ok((false, accepted));
    }
    store.reserve_welcome_key_package(
        delivery,
        &accepted,
        &arkret::MlsEndpointIdentity::AgentRuntime {
            agent_id: account.actor_account_id.principal_id.clone(),
            verification_method: verification_method.clone(),
            agent_key_authorize_event_id: authorization_ref.clone(),
        },
    )?;
    let claim = http
        .verified_own_keypackage_claim(
            &delivery.keypackage_claim_ref,
            &account.actor_account_id.station_id,
        )
        .await?;
    let roster = welcome_roster(http, store, delivery, &accepted, account)
        .await
        .context("verify Welcome roster and genesis")?;
    http.own_station()?.check_session()?;
    let admitted = store.install_accepted_mls_welcome(
        delivery,
        &accepted,
        &claim,
        &account.actor_account_id,
        &authorization_ref,
        &verification_method,
        &roster,
    )?;
    Ok((admitted, accepted))
}

/// None until signed locally, then whether H has confirmed this exact receipt.
pub(super) fn signed_welcome_status(
    store: &savfox_channels::arkret::FileArkretCryptoStore,
    account: &savfox_channels::arkret::ArkretAccountConfig,
    delivery: &arkret::MlsWelcomeDelivery,
    accepted: &arkret::CommittedEventFullView,
) -> anyhow::Result<Option<bool>> {
    let state = store.load()?;
    let Some(binding) = state.mls_welcome_consume_bindings.values().find(|b| {
        b.welcome_ref.as_deref() == Some(delivery.welcome_id.as_str())
            || b.claim_id == delivery.keypackage_claim_ref.as_str()
    }) else {
        return Ok(None);
    };
    let Some(receipt) = &binding.recipient_durable_receipt else {
        return Ok(None);
    };
    let payload: arkret::MlsCommitPayload =
        serde_json::from_value(serde_json::to_value(&accepted.event.payload)?)?;
    payload.validate()?;
    anyhow::ensure!(
        super::current_agent_receipt(account, receipt)
            && receipt.effective_scope == delivery.effective_scope
            && receipt.welcome_digest == delivery.durable_receipt_digest()?
            && receipt.welcome_ref == delivery.welcome_id
            && receipt.claim_id == delivery.keypackage_claim_ref
            && binding.claim_id == receipt.claim_id.as_str()
            && binding.welcome_ref.as_deref() == Some(receipt.welcome_ref.as_str())
            && binding.keypackage_ref == receipt.keypackage_ref.as_str()
            && binding.group_state_ref.as_deref() == Some(accepted.event.event_id.as_str())
            && binding.mls_group_id == payload.mls_group_id()?.as_str()
            && binding.epoch == payload.next_epoch()
            && receipt.mls_epoch == binding.epoch,
        "Welcome differs from the original durable installation"
    );
    super::verify_keypackages_consume_request(
        account
            .key_ref
            .as_ref()
            .context("missing runtime signing key")?,
        account
            .verification_method
            .as_deref()
            .context("missing runtime method")?,
        receipt,
    )?;
    let record = state
        .mls_key_packages
        .values()
        .find(|record| {
            record.keypackage_ref.as_str() == binding.keypackage_ref
                && record.claim_id.as_deref() == Some(binding.claim_id.as_str())
        })
        .context("Welcome lost its local allocation")?;
    anyhow::ensure!(
        matches!(
            record.state,
            arkret::MlsKeyPackageState::Claimed | arkret::MlsKeyPackageState::Consumed
        ),
        "Welcome allocation is no longer valid"
    );
    Ok(Some(record.state == arkret::MlsKeyPackageState::Consumed))
}

/// Consume scope current from the authenticated own Account Station, retaining
/// exact Realm and generation bindings without native DID replay or public
/// authority discovery on a member Station.
pub(super) async fn verified_scope_snapshot(
    http: &savfox_channels::arkret::ArkretHttpClient,
    realm_id: &arkret::RealmId,
) -> anyhow::Result<(arkret::RealmStateSnapshot, arkret::DidCoreId)> {
    let response = http
        .own_station()?
        .snapshot_head(&arkret::StreamRef::Realm {
            realm_id: realm_id.clone(),
        })
        .await?;
    let mut replica = garth::own_station_results::OwnStationReplica::new(realm_id.clone());
    replica.install_bound_snapshot(&response)?;
    let snapshot = response.into_value()?;
    anyhow::ensure!(
        &snapshot.realm_id == realm_id,
        "own-Station snapshot differs from requested Realm"
    );
    let (controller, _) = snapshot
        .signature
        .verification_method
        .as_str()
        .split_once('#')
        .context("own-Station snapshot signer has no method fragment")?;
    let did = arkret::Did::new(controller).map_err(anyhow::Error::msg)?;
    let governance = arkret::project_did_to_core_id(&did)?;
    Ok((snapshot, governance))
}

async fn welcome_roster(
    http: &savfox_channels::arkret::ArkretHttpClient,
    store: &savfox_channels::arkret::FileArkretCryptoStore,
    delivery: &arkret::MlsWelcomeDelivery,
    accepted: &arkret::CommittedEventFullView,
    account: &savfox_channels::arkret::ArkretAccountConfig,
) -> anyhow::Result<savfox_channels::arkret::ArkretMlsRosterMaterial> {
    anyhow::ensure!(
        accepted.event.scope_ref == delivery.effective_scope
            && accepted.event.stream_ref()? == accepted.commit.stream_ref,
        "MLS roster target differs from accepted Realm"
    );
    read_commit_roster(http, store, accepted, account, Some(delivery)).await
}

/// Obtain the exact accepted transition's complete Add provenance through the
/// authenticated own-Station reader, including the original recipient signatures.
pub(super) async fn accepted_commit_roster(
    http: &savfox_channels::arkret::ArkretHttpClient,
    store: &savfox_channels::arkret::FileArkretCryptoStore,
    accepted: &arkret::CommittedEventFullView,
    account: &savfox_channels::arkret::ArkretAccountConfig,
) -> anyhow::Result<savfox_channels::arkret::ArkretMlsRosterMaterial> {
    read_commit_roster(http, store, accepted, account, None).await
}

async fn read_commit_roster(
    http: &savfox_channels::arkret::ArkretHttpClient,
    store: &savfox_channels::arkret::FileArkretCryptoStore,
    accepted: &arkret::CommittedEventFullView,
    account: &savfox_channels::arkret::ArkretAccountConfig,
    welcome: Option<&arkret::MlsWelcomeDelivery>,
) -> anyhow::Result<savfox_channels::arkret::ArkretMlsRosterMaterial> {
    accepted.validate_shape()?;
    anyhow::ensure!(
        accepted.event.kind == arkret::EventKind::MlsCommit,
        "MLS roster target is not an accepted Commit"
    );
    let payload: arkret::MlsCommitPayload =
        serde_json::from_value(serde_json::to_value(&accepted.event.payload)?)?;
    payload.validate()?;
    anyhow::ensure!(
        payload.governance_binding().effective_scope() == &accepted.event.scope_ref,
        "MLS roster target payload differs from its accepted scope"
    );
    let mut request = arkret::MlsMemberRosterAuthorityReadRequestBody {
        effective_scope: accepted.event.scope_ref.clone(),
        target_commit_event_ref: accepted.event.event_id.clone(),
        target_epoch: payload.next_epoch(),
        caller_actor_id: arkret::ActorId::account(account.actor_account_id.clone()),
        cursor: None,
    };
    store.require_roster_available(&request)?;
    let first_request = request.clone();
    let mut pages = Vec::new();
    let mut seen_cursors = std::collections::BTreeSet::new();
    loop {
        let page = http
            .own_station()?
            .self_mls_roster_authority(&request)
            .await?
            .into_value()?;
        anyhow::ensure!(
            page.roster.page_index == pages.len() as u64
                && page.roster.page_index < page.roster.manifest.page_count,
            "MLS roster page is reordered or exceeds its signed count"
        );
        request.cursor = page.roster.next_cursor.clone();
        if let Some(cursor) = &request.cursor {
            anyhow::ensure!(
                seen_cursors.insert(cursor.clone()),
                "MLS roster cursor repeats"
            );
        }
        pages.push(page);
        if request.cursor.is_none() {
            break;
        }
    }
    let peer = match arkret::verify_mls_member_roster_authority_pages(&pages, &first_request) {
        Ok(peer) => peer,
        Err(error) => {
            http.own_station()?.check_session()?;
            store.record_roster_conflict(&first_request)?;
            return Err(error.into());
        }
    };
    let material_request =
        arkret::mls_roster_genesis_material_request(&peer, &pages[0].roster.manifest);
    let material = http
        .own_station()?
        .self_mls_group_state_material(&material_request)
        .await?
        .into_value()?;
    let stream = accepted.event.stream_ref()?;
    // The receiving grant identifies the source project, not the private Realm.
    // No private snapshot or history exists for this endpoint until consume.
    let sidecar_origin = if let Some(delivery) = welcome
        && let arkret::StreamRef::Realm { realm_id } = &stream
        && realm_id != http.content_project()?
    {
        let origin = garth::own_station_results::read_sidecar_welcome_genesis(
            http.own_station()?,
            delivery,
            &account.controller_account_id,
            http.content_project()?,
        )
        .await?;
        Some(origin.full()?.event.clone())
    } else {
        let project = super::project_for_genesis_read(http, &stream).await?;
        if stream.realm_id() != Some(&project) {
            Some(http.sidecar_roster_origin(&stream, &project).await?)
        } else {
            None
        }
    };
    let mut recovery_material = std::collections::BTreeMap::new();
    for record in pages.iter().flat_map(|page| &page.roster.records) {
        if let arkret::MlsRosterRecord::Recovery { commit_event, .. } = record {
            let request = arkret::mls_roster_recovery_material_request(record, &peer)?;
            let original = http
                .own_station()?
                .self_mls_group_state_material(&request)
                .await?
                .into_value()?;
            anyhow::ensure!(
                recovery_material
                    .insert(commit_event.event_id.clone(), original)
                    .is_none(),
                "duplicate MLS recovery target"
            );
        }
    }
    Ok(savfox_channels::arkret::ArkretMlsRosterMaterial {
        recovery_material,
        sidecar_origin,
        request: first_request,
        pages,
        genesis_material: material,
    })
}

fn commit_reference(commit: &arkret::StreamCommit) -> arkret::CommittedEventRef {
    arkret::CommittedEventRef {
        event_id: commit.event_ref.clone(),
        commit_id: commit.commit_id.clone(),
        stream_ref: commit.stream_ref.clone(),
        stream_position: commit.stream_position,
    }
}

fn stream_head(commit: &arkret::StreamCommit) -> arkret::CommitStreamHead {
    arkret::CommitStreamHead {
        stream_ref: commit.stream_ref.clone(),
        stream_position: commit.stream_position,
        commit_id: commit.commit_id.clone(),
    }
}

async fn exact_scanned_original(
    client: &arkret::http_client::own_station_results::OwnStationStateClient,
    commit: &arkret::StreamCommit,
    expected: Option<&arkret::CommittedEventFullView>,
) -> anyhow::Result<arkret::CommittedEventFullView> {
    let request = arkret::StreamScanRequestBody {
        stream_ref: commit.stream_ref.clone(),
        direction: garth::own_station_results::exact_row_direction(commit.stream_position)?,
        limit: 1,
    };
    let response = client.scan_commit_stream(&request).await?;
    let admitted = garth::own_station_results::consume_bound_scan_row(
        client,
        &commit_reference(commit),
        response,
    )
    .await?;
    let page = admitted.into_value()?;
    let [arkret::CommittedEventView::Full(full)] = page.committed_events.as_slice() else {
        anyhow::bail!("MLS exact stream row is withheld or absent");
    };
    anyhow::ensure!(
        &full.commit == commit && expected.is_none_or(|saved| saved == full),
        "MLS historical original differs from its exact retained reference"
    );
    Ok(full.clone())
}
