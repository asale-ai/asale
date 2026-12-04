# Antigravity integration

Antigravity is an independent OAuth credential family (`antigravity`). Legacy
Gemini CLI accounts are kept in the Sell page for migration or removal. Connect
Antigravity with the same Google account to authorize an independent credential.

## Sell

Set `ASALE_OAUTH_CLIENT_ID_ANTIGRAVITY` and
`ASALE_OAUTH_CLIENT_SECRET_ANTIGRAVITY` in the private `.env.package` before
building, or in the daemon environment at runtime. The public client ID defaults
to the one used by CLIProxyAPI; the client secret is never committed. Optionally
set `ASALE_ANTIGRAVITY_VERSION` when updating the upstream client version.

Connect **Antigravity** from the Sell page. Login resolves the Google profile,
checks `loadCodeAssist` eligibility, performs `onboardUser` when required, and
fetches `fetchAvailableModels` before saving the account. Apply the sell proxy in
the login dialog before opening the authorization URL. The daemon uses that
route for token exchange, eligibility checks, model discovery, refresh, and
inference. Manual sell proxies accept both `socks5://` and `socks5h://` and
resolve provider hostnames at the proxy. In v1.5.4, enter `socks5h://` to
select proxy-side DNS explicitly. Publication is limited to discovered,
authorized, and priced text models from Google's and Anthropic's catalog entries.
A missing model list publishes no supply. Entitlements refresh in the background
and model aliases retain the upstream's spelling. Transient discovery failures
keep the last catalog; an explicit `UNSUPPORTED_CLIENT` clears it.

Catalog filtering follows CLIProxyAPI:

- Model IDs are trimmed and lowercased. IDs longer than 256 bytes or containing
  characters outside `[a-z0-9._-]` are dropped. Asale also strips a leading
  `models/` prefix; CLIProxyAPI does not.
- If any spelling of an ID is unavailable, every spelling is withheld. Only
  object entries can mark an ID unavailable.
- The whole catalog is rejected as malformed if it has more than 1024 models,
  if `webSearchModelIds` is not an array of at most 1024 strings, or if
  `deprecatedModelIds` is not an object. A rejected catalog keeps the last good
  one.
- Business-only orchestrator IDs (`gemini-pro-orchestrator*`,
  `gemini-flash-worker-agy`) are always excluded because Asale has no business
  auth mode.
- Deprecated IDs (`deprecatedModelIds[*].newModelId`) are followed through
  their reroute chain; a cycle resolves to nothing. A retired ID is sold under
  its own market ID only when the ID is valid and not already served, and the
  final target is served. Requests for it are sent upstream as the target ID.

Inference uses the daily Antigravity endpoint and its project/session envelope.
Responses and SSE are unwrapped into the Gemini wire format before normal
market protocol conversion, usage metering, and settlement.

An `UNSUPPORTED_CLIENT` rejection pauses every model of that account. It does
not retry on a daily timer or recover merely because an access token refreshed.
An explicit resume, or a successful Antigravity login/eligibility check, can
clear that pause.

OAuth matches CLIProxyAPI's wire behavior:

- Requests use the Go `Go-http-client/1.1` user agent and the same refresh form.
- Token responses are capped at 1 MiB, and `expires_in` is capped at 24 hours.
- A rotated refresh token replaces the stored one.
- Login requests the `aicode` scope.
- The PKCE verifier is sent only when it is non-empty.
- Userinfo must report a verified email and a numeric account ID.

A terminal refresh error pauses the whole account with reason `auth` until the
user signs in again. Terminal errors are a 4xx response other than 429 with
`invalid_client`, `unauthorized_client`, `invalid_rapt`, a revoked or expired
refresh token, or `invalid_grant` whose description says the token expired or
was revoked. Any other refresh failure is retried.

When an inference request returns HTTP 403 with Google's explicit account ToS
suspension reason or suspension message, Asale immediately pauses selling all
models on that account. The stored reason is `tos_violation` and applies across
restarts and model catalog changes. After Google restores access, use **Resume
selling** on a model to lift the account suspension. Independent model pauses
still apply.

Both the client and server must be updated for the new provider to be available.
No new database migration is required.

## Buy in Antigravity CLI

Use a CLI version that supports Gemini API-key mode, then enable
**Antigravity CLI** on the Buy page and select models. Asale configures:

- `~/.gemini/antigravity-cli/settings.json`: `modelProvider: "gemini"`.
- A private local key/base URL configuration and shell wrapper for `agy`.
- `GEMINI_API_KEY` and `GOOGLE_GEMINI_BASE_URL` for the CLI process only.
- The first selected model as the CLI's startup `--model`; all selected models
  remain available through the normal buy gate.

Open a new terminal after enabling the switch. POSIX shells are configured via
zsh, Bash, and fish startup files; Windows uses PowerShell profile functions.
The CLI does **not** load `.env` files. Keys are read at invocation, so rotation
is picked up without embedding credentials in shell startup files. Disabling
buying restores the previous provider and removes Asale's wrapper while
preserving unrelated settings and shell edits made since enabling it. Invalid
JSON or a failed configuration write rolls the changes back.

The CLI can run in the Antigravity IDE's integrated terminal. The IDE's built-in
chat does not have a verified equivalent custom endpoint configuration and is
not redirected by this switch.

Gemini model-list requests and `countTokens` preflights are supported. Token
counts are heuristic estimates, consistent with the gateway's existing count
endpoint, and do not trigger inference or settlement.

Protocol reference: `../CLIProxyAPI/internal/auth/antigravity/`,
`../CLIProxyAPI/internal/runtime/executor/antigravity_executor*.go`, and
`../CLIProxyAPI/sdk/cliproxy/antigravity_models.go`.

Official CLI configuration:
<https://antigravity.google/docs/cli/install/>.

## Offline validation and remaining limits

Regression coverage includes OAuth offline consent, onboarding tier selection,
account rejection, model discovery, integer session IDs, API-key shell scoping,
configuration rollback, preservation of user edits, model-path substitution,
and native Gemini tool-call signature/ID replay through streaming and buffered
responses. These are local tests with synthetic credentials, not a successful
Google subscription test.

Antigravity tool schemas are normalized only within function declarations:
local references are resolved, nullable types and missing array items handled,
and unsupported constraints retained as description hints. Claude tool unions
are simplified for the bridge's VALIDATED mode; this is not exact JSON Schema
validation. Recursive or external references are rejected locally. Conversation
arguments are never schema-cleaned. Cross-dialect signed reasoning, account
eligibility, quota behavior, and actual upstream inference still require a real
account integration test. No paid-account or live CLI test has been completed.
