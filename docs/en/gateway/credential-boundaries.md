# Gateway credential boundaries

## Remote model discovery

`models.list` and `models.test` may discover models at a caller-supplied
`base_url`. A custom destination receives only the `api_key` explicitly supplied
in that request. It does not receive saved OpenAI API keys, ChatGPT OAuth tokens,
or the ChatGPT account ID from the gateway.

If remote discovery returns an HTTP error, both methods include the provider's
request ID in the diagnostic when available. A Cloudflare ray ID serves as a fallback.

`models.import`, `models.deleteAccount` and `models.aliases.set` require
`operator_admin`. Ordinary write authority cannot change a saved credential's
destination by importing over an existing account or changing the selected
model. `models.list` requires read authority and `models.test` requires write
authority.

Saved OpenAI credentials are used implicitly only for HTTPS requests to
`api.openai.com` on port 443, with the root or `/v1` path. URL credentials,
queries, fragments, alternate ports, and other paths disable this fallback.
For ChatGPT authentication, this trusted OpenAI discovery request is translated
to the administrator-configured ChatGPT Codex endpoint. Existing SSRF policy
and DNS pinning still apply to the resulting destination.

## Model accounts

`models.import` replaces one account's entire model list. Send the same
`provider_id` and `name` with the complete nonempty list to add, rename or
remove models. The account keeps its disabled list and saved credentials
unless a new `api_key` is supplied. Mark one model with `is_default` or
the first entry becomes the global default. Use `config.patch` to change
only `model.provider` and `model.slug`. `models.deleteAccount` removes
the account and its credentials.

The gateway no longer accepts `models.add`, `models.update`, `models.delete`
or `models.setdefault`. Import and deletion leave unreadable or corrupt
account files untouched. If import saves the account but cannot update
`config.toml`, the error names the saved account. Repair the configuration
and retry the same import.

## WebChat session bootstrap

`POST /webchat/session` requires a valid gateway bearer token with `chat` scope
(the coarse `operator` role also includes it). Missing or invalid credentials
return `401`; a valid token without chat authority returns `403`.

The returned session token delegates agent execution for that WebChat session.
The `/webchat/send` and `/webchat/poll/{session_id}` endpoints continue to accept
that session token. Session creation does not grant a separate restricted public
agent: the agent still follows the gateway's configured execution policy.

An embedding application must authorize its own users and create sessions in a
trusted backend. Never publish a gateway bearer token in browser configuration.
Pass only the authorized user's session capability to the widget before loading
`/webchat/widget.js`:

```javascript
window._WEBCHAT_Config = {
  sessionId: session.session_id,
  sessionToken: session.token
};
```

Without a pre-created session, the widget displays a sign-in message and disables
input. Anonymous bootstrap is no longer available. A session token remains a
capability for the lifetime of the in-memory session; revoking the bootstrap
gateway token does not independently revoke already issued session capabilities.

## Provider account files

Gateway provider-file operations accept account IDs containing only ASCII
letters, digits, hyphens, and underscores, excluding Windows reserved device
names. All provider-file loads, saves, deletes, and import destinations use the
same validation. Paths, drive prefixes, UNC paths, dots, and alternate data
streams are rejected before file access. Custom account IDs outside this format
must be renamed before use through the gateway.

This protects remote account parameters. The administrator must still control
the local provider directory and its links; it is not a sandbox against a local
user who can replace files or directory links concurrently.
