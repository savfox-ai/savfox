# Arkret Agent channel

Resetting the Station database creates a new Station identity when its identity
state is removed. This differs from logging in again against the same Station.
Savfox's local channel directory survives that reset: an old saved pairing does
not authorize the new Station, even at the same URL. Runtime discovery checks
the saved Station audience before loading a runtime key or submitting an Agent
proof and reports `station_identity_changed` on mismatch. Configure a fresh
pairing for the current Station; this diagnostic does not revoke or erase the
previous pairing's key material.

New channels default to `interactive_chat`; explicit `task_delivery` settings
retain checkpoint delivery. A fresh owned-Agent Direct Conversation waits for
the accepted participant binding before enabling ordinary chat. The first accepted MLS Commit covering both
participants establishes the binding automatically. The runtime independently
installs its Welcome and submits the durable receipt as soon as it joins. Validate fresh pairing and
the first send on isolated empty databases, without changing the delivery mode
in the test or repairing the conversation manually.

New encrypted-listener candidates explicitly request `ak.object.read` as well as
`ak.event.read`: current conversation snapshots need metadata permission. This
is a global ceiling, not a resource grant. A current key without that action needs a new explicit controller-signed
authorization for the same Agent; the runtime never adds it to an
accepted scope or recovers it through refresh.

The service session does not authorize every content resource. The runtime uses
already bound resource sessions, the registered Account Realm list at one
frozen pagination cut, and exact controller Direct resolution to locate
candidate Realms, then requests an independent session for one
Realm with a new signed intent. The issuer and resource server still check its
current authority. Refresh cannot add resources or restore removed content
actions. An uncertain issue retries the original request. Recipient queue reads
use one delivery at a time so a scoped session cannot skip a blocked queue head
or acknowledge an unprocessed delivery.
A narrowed or invalidated cached content session needs a new issue intent; the
old grant is never expanded.

The session credential is opaque. The runtime validates the public issuance
response against its signed request, exact issuer, Account, holder key and
scope; it does not decode the credential into private issuer metadata. A scoped owner Direct reply can be submitted without a private issuer overlay. The runtime verifies the Direct participants and original Chat. The governing Station checks current participation at admission. Public third-party model input requires a separate current check at physical handoff.

Agent replies use a durable local outbox. After an uncertain write, the runtime reads the original EventId from its Station and verifies the accepted original and Commit. A withheld or unavailable read keeps the outcome unknown without issuing another write. Authorized Realm history includes public/private mode changes. The controller's private Chat participation preferences have no corresponding entry in the Agent's replay stream.



On Windows, Arkret runtime seeds and crypto-state wrapping keys use the shared
SDK's CurrentUser DPAPI-protected encrypted vault. They do not consume Windows
Credential Manager entries. The `keyring` key reference remains an opaque
platform-protected location; the key never enters channel JSON. Earlier Windows
Credential Manager entries are not imported: pair again to authorize a fresh
runtime key. macOS and Linux continue to use their native keyrings.

## Enroll an Agent runtime

In Inkson, choose the Agent permissions and export its runtime target. Import that target on the matching Station in Savfox. The target pins the Agent key identifier, controller device generation and proposed scope. Sign the enrollment package once with the local runtime key. The package contains both the runtime claim and a separate endpoint possession proof. Return it to Inkson for review and authorization. Import the approved connection and verify the runtime against the Station. A changed target or scope requires a new package.

For a private Sidecar request, the owner approves the displayed audience and sends the draft in one action. The Station can accept encrypted messages after the current Agent key has joined the MLS group and its Welcome is durably queued. The runtime must install the Welcome and complete consumption before reading or replying.

Savfox's Arkret Agent runtime handles authorized message subscription, replies,
and encrypted presence heartbeats. Agent Signals omit the device id. The digest
of the current runtime's raw Ed25519 key identifies the sequence endpoint, and
that runtime key also signs the Signal proof. Each Realm's MLS nonce and payload
sequence are persisted before HTTP submit, so an uncertain request may skip a
value but cannot reuse a nonce or roll the sequence back.

The enrollment target carries the Agent's stable identity in
`agent_account_id.principal_id`. Savfox verifies the identity and key fragment
in the approved connection against this target before accepting the authorized Event.

After approval, the Agent MLS endpoint is exactly the tuple
`(agent_id, verificationMethod, authorizedEventRef)`. Session grants and every
KeyPackage, claim, Welcome, receipt, and consume operation must retain that
binding. A different Agent subject, runtime key, or authorization Event is
rejected instead of falling back to a human-device identity.

New pairings request `ak.self.signal.command.send.v1`. The Station still verifies
Agent classification, lifecycle, its sole controller, the current runtime and
session authorization, and the exact MLS leaf. Recipients accept and project
presence only under the verified current raw-key digest. No synthetic device id
is created for an Agent key.

New pairing-request candidates use the shared Arkret SDK operation registry and
its capability-floor completion, including standard committed-event stream subscription, scanning, and secure messaging.
Service scopes use exact versioned operation IDs, for example
`ak.self.committed_event.read.scan.v1`; content actions such as `ak.event.read` stay unchanged.
Online chat does not request delayed-publication leases by default.

Editing delivery settings preserves the saved pairing, including redacted comparison codes and runtime-key references restored by the server. Use `interactive_chat` for chat replies and `task_delivery` for task delivery. Editing a saved pairing preserves its exact scope array. Missing, old unversioned
or `query` aliases are rejected, not upgraded. A new candidate is only a request:
the Station must still check the birth identity, current key ceiling and exact session grant.
The actual session grant must retain every configured service operation and remain
within the requested scope. The authority may remove content actions when no resource
grant applies; accepted native Sidecar consumption checks the refreshed committed-event
read operation together with the exact Agent AccountId and audience. Resource grants
and action policy still independently authorize writes and replies. Missing service
operations and widened grants are rejected.
The cached last successful session scope is diagnostic history, not current key or
birth identity authority, and never authorizes adding permissions to a saved Agent.

A saved delivery-mode change applies to subsequent inbound messages in existing
conversations. Each mode uses a separate local execution session, sharing only
verified remote conversation history. Switching to chat does not publish or resume
the private task rollout; switching back resumes the original task session.

Use the service-reported recovery. An invalid birth commitment requires restoring
the verified original identity. A deficient key scope requires a new explicit
controller-signed key authorization for the same Agent; that authorization may
exceed the birth request without widening any older key. A deficient session needs
a fresh issue within the current key ceiling. Refresh only narrows the predecessor
grant and cannot restore removed permissions. These scope checks do not migrate
the Agent identity or its governing authority.
An invalid saved binding cannot be reported as successfully disconnected. If its
old identity or scope prevents safe revocation, Savfox retains local state and
requires controller-side recovery. Only a confirmed unbind clears the saved scope
and allows the same empty channel slot to form a new pairing candidate.

Retiring a previous pairing's KeyPackage pool reads only its inventory and verifies
the owning Agent. Obsolete message IDs in that file do not prevent the new runtime
from starting. Remote revocation must be acknowledged before the local retirement
marker is written; unrelated state and other Agents' keys are preserved.

Owned-Agent direct conversations require a verified accepted MLS Welcome before
the runtime can decrypt messages or publish encrypted presence. Savfox verifies
the governance closure and the controller/Agent leaf attribution, persists and
reads back the joined state, then signs the recipient durable receipt and submits KeyPackage consume. The first accepted pair Commit establishes Direct Conversation binding independently of this acknowledgement. The
accepted governance binding selects the content encryption scheme; exporter AEAD
replies reserve and persist their counter before submission, including across
runtime restarts.

The creator’s authorized device submits encrypted collaboration Realm genesis. Agent runtimes participate through accepted membership and installed MLS private state. A Sidecar starts with a single MLS leaf. The owner approves the audience before adding the Agent. Its encrypted messages use the same five-field MLS binding.

Standard MLS content authenticates the complete sender ActorId credential, including its Station, rather than a device/runtime verification-method selector. Signed RealmGenesis purpose identifies a Direct Conversation, so ordinary messages trigger without a mention. Decryption and unbound Direct Conversation triggers stay in the durable inbox; only a verified accepted stream read can recover previously deferred content. Replies carry the exact accepted participant binding before encryption and signing. A fresh verified Welcome advances the same group after endpoint replacement without resetting its epoch or reviving an expired claim.

A pending recipient delivery does not block processing later deliveries. Each ACK selects only verified, durably processed deliveries by their original zero-based indices on that page. A later page cannot acknowledge earlier deliveries. Welcome allocation removes the matching single-use KeyPackage from available private inventory before claim admission, so expired allocations still trigger replenishment. Replacing the initial pool entry preserves prior records; repairing a missing public record requires a verified claim and its exact private bundle already held locally.

## Native Public replies on the governing Station

For the native Public reply deployment, set `COLAND_ARKRET_RUNTIME_HOME` on the
governing Coland process and `SAVFOX_ARKRET_NATIVE_OWNER_HOME` on the Savfox UI
gateway to the same existing Savfox home. The governing process owns that
account's Arkret inbox and MLS listener; the UI gateway still handles pairing,
configuration, and outbound requests. Use this explicit deployment mode on both
processes together. Ordinary gateway deployments retain their existing listener.

After approving the real pairing, use **Save Changes** in **Configure Arkret**.
This first save records the approved Agent/controller binding without enabling a
model lane. After joining the shared Realm and granting the required narrow
content permissions, save the configuration again to initialize its actual
accepted shared streams. A restart requires the existing record; a missing or
corrupt record cannot silently create a new bootstrap or reset prior stream
positions. Disconnecting an account disables its consumer and waits for it to
stop before erasing local key and MLS state.

A shared MessageCreate must mention the complete Agent AccountId and pass the
Station's current Public, participation, session, controller, and content checks.
The Public branch produces one text reply with no tools or private session
context. An uncertain provider attempt remains suppressed for that source;
recovery never invokes the model again. A retained signed reply is retried only
with its original exact payload. Private and Direct inputs retain the original
Arkret dispatcher, including its platform approval messages.

## Reply modes, acknowledgment, and recovery

`interactive_chat` sends the model's reply body to the original remote conversation.
`task_delivery` retains complete execution output in a private local session and
publishes public checkpoints through the task-delivery path. Missing ordinary reply
text does not establish that task execution failed. This is a Savfox product setting,
not an Arkret permission, MLS state, or additional protocol profile. Switching modes
does not widen authority or replay already acknowledged historical messages.

An ordinary message crosses authenticated independent-stream delivery, the durable
inbox, trusted route preflight, coordinator admission, model execution, and reply
submission. Preflight requires the saved config, account, Realm, Strand, SDK
`stream_ref`, original request Event ID, and sender. Display names or the parent
Realm cannot supply private-stream coordinates. Missing metadata or an unreadable
binding store must reject coordinator admission while the inbox can still retry;
the worker uses the same validation. In-memory coordinator admission is neither
model completion nor a second durable execution queue. This path does not promise
exactly-once model execution or replies after a process crash. Inspect the model
session and accepted outbound reply instead of treating inbound/dispatched counts
as proof that the complete chain succeeded.

The local inbox checkpoint records local processing. The Arkret to-device ACK
uses a page token and strictly increasing indices under v1 `client-sync` section 10.1.
After restart, match durable identities on the new page and recompute indices.
An incomplete Welcome or DeviceMessage stays pending.

The gateway WebSocket first completes typed `connectChallenge`/`connect`
authentication, then accepts bare requests with a root `jsonrpc` discriminator.
No `type` wrapper is needed. Field order cannot change routing even when `parameters`
is large or contains non-ASCII text and `jsonrpc` is last. A nested key or quoted
text cannot select the RPC route. The 1 MiB frame limit, typed parameter validation,
and authorization checks remain in effect.

| Symptom | Diagnosis and recovery |
| --- | --- |
| Re-paired channel shows an old session failure or an old connection | Runtime health belongs to the exact account in the saved pairing. Retired accounts cannot make the current channel healthy or unhealthy. A successful connection test only checks reachability; verify the current listener and accepted reply separately. |
| Inkson says Encryption state moved while sending | A concurrent MLS transition can refuse the old encryption context. Once verified current state is ready, send the restored plaintext draft as a freshly authored message; do not replay its refused ciphertext or reset the group. An unknown submission outcome instead remains pending for exact-byte recovery. |
| Route error `missing field streamRef`, before model execution | Preserve the unreadable file and diagnostics. Do not invent missing coordinates. An operator may archive explicitly retired development data and let new authenticated inbound events establish routes. Do not clear dedupe to replay old instructions. |
| Missing keyring entry at startup; the channel is not listening | Check the process's Windows user, protected-store namespace, and exact `keyRef`. An approval record does not contain the private key; restarting or resaving config cannot regenerate it. |
| The original runtime private key is actually lost | Use Replace runtime for the same Agent in Inkson, generate a raw key never used for that Agent, and complete controller approval. Preserve the scope ceiling, identity, and lifecycle. A newly provisioned namesake is not the original Agent. |
| Reply sent, but the receiver stays at Verifying sender identity | Inspect exact committed Agent signer resolution and MLS leaf authorization. One reply must initiate resolution and revalidate its pending row without a later account frame or reload. Never show unverified plaintext first. |
| Public Agent runs the model, but reply submission returns `capability_denied` for `ak.message.create` | Public mode, global Reply as agent, and participation are separate gates; none creates a Realm Capability Grant. In that Realm's Inkson Settings → Security & MLS → Manage permissions, an authorized issuer must explicitly grant `ak.message.create` to the exact Agent account. Preserve other permission ceilings. After a definitive refusal, use a new request to verify the reply; do not replay the refused ciphertext. |

Public group replies use validated SDK mention nodes with the complete
`subject_account_id`, including its Station. Select the Agent in Inkson's mention
picker; a literal `@me/aa` or local Savfox alias does not address it. Encrypted
messages retain these targets after MLS decryption and use the same mention
trigger as plaintext. Current public mode and existing participation/authority
checks still apply, and replies stay in the request's shared discussion.
An exact present mode row in the authorized Realm snapshot supplies the mode
without adding the separate exact-current service operation to an accepted
runtime scope. Its selector, complete account, Realm stream, revision and head
must agree. A missing snapshot row cannot establish the never-written default.
Temporary failures reading the exact mode leave the inbound event pending;
they must not acknowledge it as an intentionally ignored request. A later mode
change does not replay already acknowledged messages.

An equivalent replacement retains the original Direct group and binding and uses
ordinary Remove/Add/Welcome to converge the runtime endpoint. It does not replace
other human devices, recover lost private keys or MLS private state, or guarantee
recovery of data protected by a lost wrapping key. Preserve identity, history,
wrapped crypto, and recovery material. Clearing storage, resetting epochs, or
repeating Genesis cannot repair pending state. Use unbind cleanup only after the
controller explicitly authorizes unbinding and the remote operation is confirmed.

### Applet management and execution identity

For an additional governance Station, map its verified Service ID to its trust domain in `trusted_station_domains`, for example `{"ak:did_core:web:station.example":"ak:trust_domain:partner.example"}`. Preserve the public Host when proxying the Applet. Same-domain requests omit both domain headers. Cross-domain requests sign both.

A Service-only installation requires an HTTPS `baseUrl` bound by the accepted
registration epoch. The URL supplies discovery, authoring and signed completion
management APIs. It never subscribes to group Events or Signals. The management
transaction receiver verifies RFC9421 Station signatures and no longer requires
an Applet bearer session. Outbound management requests carry SDK Service HTTP
signatures; their native Event producer proofs remain independent.

An installation grants Service management only. Configure the exact accepted
`bot_actor_id` for execution, for example
`{"kind":"realm","realm_actor_id":{"realm_id":"<realm>","bot_id":"<bot>"}}`.
The Realm and Bot identifiers form one identity. The Service cannot sign as a
human or personal Agent. Replies to a personal Agent stay bound to its Account.

Configure the matching `service_did`, `serviceId`, `trust_domain`,
`verification_method` and private `keyRef`. The shared host verifies the
governing Station on `/_arkret/edge/applets/transactions` and checks signed
completion against the frozen authoring request. Only the Service publishes
WebVH history here. Each Bot uses a Realm Device with its own keys, current
membership and accepted permissions for the requested action and scope.

Set `managed_actor_authoring.key_encryption_key_hex` to a separate 32-byte
hexadecimal key for the encrypted custody journal. For automatic Device
bootstrap supply nonempty `device.actions` and positive `device.lifetime_seconds`
inside `managed_actor_authoring`. Enable `device.mls` for Welcome processing
and set `device.key_package_inventory_target` from 1 to 1000. Device identity
comes from the accepted journal entry. A configured Ghost gateway in
`gateway_actors` still requires a live channel grant.

Disabling, replacing or deleting a channel stops its local workers and cancels
pending HTTP handling. Resolve unknown remote outcomes using the journaled
originals. Local cancellation cannot undo a transaction accepted remotely.

Applet startup also requires `service_resolution_path`, a local JSON file containing the SDK `AuthenticatedServiceResolution` for this Applet Service, including its complete native WebVH history. The shared host verifies the history, role, current assertion method and configured signing key before registration. Expose the canonical `/_arkret/describe`, `/_arkret/open/services/{service_id}/resolution`, Applet management paths, and the native document/log/witness URLs derived from `service_did`. The gateway forwards original request bytes to the shared host, including configuration execution; it does not implement a separate signature or approval path.

With `device.mls` explicitly enabled, the Applet host runs native Welcome, MLS and content workers. A complete `bot_actor_id` selects the managed Bot that handles direct mentions of its exact identity. Self echoes and empty input are ignored. Input exceeding 32 KiB after JSON string encoding is skipped without blocking later stream items. The fixed Responses text request does not invoke tools, read attachment bytes or act as the sender. Source access, Device incarnation and host lifetime are rechecked; replies use the Bot's own current authorization and encrypted Device publication.

Encrypted custody binds each source to its processing intent and model configuration. The provider handoff is durable before IO; an unknown result is not called again. Completed output is retained before publication, and recovery after publication but before source ACK does not call the model or publish twice. Removing, disabling or replacing the channel retires old consumers and late network results immediately.

If the MLS epoch changes during model processing, retained output waits in a separate publication queue. Input acknowledgement does not wait for successful publication, allowing the worker to verify and install the new MLS state before retrying with current permissions. Restart reuses the retained output. Managed Device recipient queues carry Welcome only; channel content uses the native Event stream.
