# Agent guide

Notes for agents working on `herdr-agent-usage`. Read this before touching
anything that talks to Herdr.

## Working method

1. Establish the exact requested scope and inspect the current diff before
   editing. Treat unrelated worktree changes as user-owned.
2. Separate observed facts, inferences, and unknowns. When evidence is missing,
   name the cheapest useful verification instead of guessing.
3. Prefer the smallest surgical change that creates a checkable behavior. Add
   abstractions only when two real callers or adapters need the same seam.
4. Give every implementation step a verification condition and run the
   checks [Verifying](#verifying) asks for before calling it complete.
5. For multi-goal work, keep the decision record and dispatch prompts under
   the ignored `.agents/` directory. Public documentation must describe shipped
   behavior, not private execution state.

Before changing dependencies, inspect `Cargo.toml`, `Cargo.lock`, and
`rust-toolchain.toml`. Use the pinned Rust toolchain and repository-local Cargo
artifacts; do not install project tooling globally.

## The rule that matters most: reading or writing a pane is not free

Read pane output only with `--source visible` or `detection`; `recent` and
`recent-unwrapped` rebuild scrollback and visibly repaint the agent TUI.
Metadata writes also carry repaint risk, so avoid no-op writes. Extract the topic
from the event pane while visible; if extraction fails, preserve its existing topic.

For scrolling reports or changes to pane-read behavior, read
[pane repaint diagnosis](docs/pane-repaint-diagnosis.md) before probing.
Scroll offsets and before/after content hashes cannot detect the transient repaint;
use the documented human observation rather than polling live panes.

Concretely, this means:

1. **Never read every pane of a provider.** An event names one pane; read only
   that one. Fanning out across panes multiplies the repaints by the number of
   panes the user has open for that agent.
2. **Publish once per invocation.** Two `publish` passes in a row means each
   pane can take two metadata writes for one user action.
3. **Keep `metadata_matches` honest** (`src/herdr.rs`). It is the only thing
   stopping a no-op refresh from repainting every pane. If you add a token,
   add it to `METADATA_TOKEN_NAMES` too, or the comparison silently stops
   covering it and every refresh becomes a write.
4. **Preserve, don't clear.** When a topic read fails or finds nothing, keep
   the previously published topic. Clearing it churns the token and triggers
   a write on the next refresh, which triggers a repaint.

## Event paths, and what each is allowed to do

| Entry point | Fired by | Allowed to read panes? |
|---|---|---|
| `startup` | Herdr's `[[startup]]` hook | No |
| `refresh` | manual action, `startup` | No |
| `event` | `pane.agent_detected`, `pane.agent_status_changed` | Only the pane named in `HERDR_PLUGIN_EVENT_JSON`, and never a Pi, omp, Muse, Cursor, or Hermes pane — their transcripts or session rows carry the evidence |
| `focus` | `pane.focused`, `workspace.focused`, `tab.focused` | No |
| `watch` | detached from a working status event; `startup`; `refresh --provider all --force` | No (agent metadata only) |

`startup` exists because Herdr drops plugin-owned Agent views when the server
exits, and startup hooks run again after a restart or a live handoff. It
restores plugin-owned views, forces one quota refresh, and restores the watcher.
Plugin enable alone does not run startup; the configure action runs it after
repair. Server-owned event/refresh paths also record the current Herdr binary
and socket so an older watcher can adopt the new connection.

`pane.agent_status_changed` fires **twice per turn** (idle→working on submit,
working→idle on completion). Anything `event` does, the user pays for twice
every time they press Enter. Budget accordingly.

The working event starts one global `watch` pulse. It calls `herdr agent list`
once per configured interval for every supported harness, including Pi, OMP,
OpenCode, Muse, Cursor, and Hermes. Event-spawned watchers defer their first poll. They resolve local
billing targets, refresh active/settling targets, and publish to siblings with
the same target without reading terminal output. A finishing target stays in
the pass until the 60-second debounce has elapsed. The interval defaults to
60 seconds and is bounded to 30 seconds–1 hour. While a pane is working or
has an unseen completion, the watcher also checks the metadata-only Herdr
snapshot once per second. Herdr 0.9 can miss TUI focus hooks; the snapshot
reconciles those changes without reading pane output or writing unchanged
metadata. The watcher stays alive for unseen completions until they are seen.
Local stop/connection checks interrupt sleeps. Uninstall writes a stop marker.

An enabled always-on provider with no pane in the pass is refreshed by the
`startup`, `refresh` and `watch` passes on a 300-second debounce (a provider
with a pane keeps 60). Never forced; a failed attempt still counts, and the
last usable snapshot survives it, even when its windows have lapsed. These rows
refresh during watch, refresh and startup passes only (a watcher scoped with `--provider`
refreshes only providers in that scope; `--provider all` covers every one); `event` does not do this: it stays on the
named pane's budget.

Grok is the one provider that keeps the watcher alive through idle time, while
it is enabled, in the watcher's scope, and `auth.json` exists. Usage outside
Herdr (the Windows Grok Bot) raises no event, so only a poll can show it. A pass
with nothing to do then asks Grok alone, on the same 300 seconds, so the longer
life adds no around-the-clock requests to other providers (Claude's endpoint
returns 429 when pushed), and it skips the publish pass unless that fetch ran or
a pane needs it: one `herdr agent list` per interval is the idle cost. An idle
Grok pane counts as no pane for this pass. `refresh --provider all --force`
restarts a watcher that died. The
one-hour limit runs from the last good `herdr agent list`, so a dead server
still ends the watcher.

## Grok's token belongs to the grok CLI

`auth.json`'s access token lasts six hours, and only the CLI refreshes it. Its
`refresh_token` rotates on every refresh (measured), so a refresh by this plugin
would kill the CLI's copy and force a new login. `src/providers/grok.rs` never
reads `refresh_token` and never calls the identity provider. When the token has
expired, or billing answers 401, it runs `<grok home>/bin/grok models` once and
re-reads the file. Four rules hold that together:

1. **Never kill that process.** Killed between the provider's reply and the file
   write, the rotated token is lost. Past its budget it is abandoned, in its own
   session. Do not use `process::run_shell_with_deadline`, which kills.
2. **Judge it by the file, not its output.** A successful refresh printed "You
   are not authenticated." and exited 0.
3. **Never point it at a copy.** With `GROK_HOME` on a copy of `auth.json` the
   real file's refresh token dies. For the same reason `GROK_AUTH_FILE`, which
   the CLI does not know, skips the CLI.
4. **One refresh per fetch.** A login that a refresh cannot save is an error,
   not a loop.

A failed fetch stays in the snapshot as `refresh_failure` (Grok only). The window
then reads `7d login expired` (401 after the refresh, or no credentials) or
`7d stale 2h` (anything else, aged from the last reading) with no severity colour
and no `quota_headroom`, so a fired low-quota alert stays fired. A successful
fetch saves a new snapshot, which clears it.

The row is drawn only from a usable snapshot, so a failure with no usable reading
(the first fetch, a removed `auth.json`, a new login) writes a windowless snapshot
of the current login. Its row reads `login expired` or `quota unavailable`, and
`quota_error` says the same when summary mode is off. No reading and no auth file
means Grok was never signed in here, and no row appears.

## omp's quota does not come from a provider endpoint

Every other collector either reads a local credential and calls the provider
(`codex`, `grok`, `opencode_go`, `devin`, `muse`, `cursor`) or waits for a
statusLine hook (`claude`, `agy`). omp is the exception: it keeps its own credential store and
ships its own usage layer, so `src/providers/omp.rs` shells out to
`omp usage --json --provider <id>` and reads the answer.

Three properties hold that together, and each one is load bearing:

1. **One provider, never the pool.** The call always names the provider the
   pane's transcript is talking to. Asking for everything would poll every
   subscription the user has in omp, on a pane event.
2. **Two caches, deliberately.** omp answers from its own five-minute usage
   cache in `agent.db`; on top of that this plugin debounces to 60 seconds per
   target and stores the sanitized report for all accounts returned by that one provider. Neither layer may be removed on
   the theory that the other covers it — omp's cache is what stops a provider
   request, ours is what stops a process spawn.
3. **`agent.db` is never opened.** It holds live OAuth tokens. Everything
   needed — the account identity and the quota — is in the CLI's output.
   `models.db` is opened read-only, because the context window is the one thing
   the CLI cannot give cheaply.

An omp pane is billed in `CredentialScope::OMP_STORE`, not the canonical scope.
An omp Claude pane and a Claude Code pane can be two different subscriptions,
so they must never share a cache file; `BillingTarget::cache_identity` is what
keeps them apart, and it is the reason that function appends a scope.

Attribution is by omp's `credential_pin`: the transcript records
`sha256(provider\0accountId\0email\0orgId\0projectId)` of the serving
account, and `providers::omp::account_pin` recomputes it from the usage
report's identity. That digest is omp's persisted contract — if it changes
upstream, every pin is orphaned and multi-account panes silently fall back to
"no quota". The pinned-digest test exists to make that a test failure rather
than a wrong number.

## Quota attribution and cache upgrades

- Direct API snapshots carry an account ID or credential hash. Unstamped old
  caches cannot prove a current login. A failed attempt is debounced by the
  attempted identity; a different login can refresh immediately.
- Codex rollouts provide diagnostics only. Fresh API windows replace old
  windows, including ones an older plugin borrowed from a rollout.
- Claude/Agy StatusLine has no reliable serving-account ID. New observations
  carry `session_quota_only`; they never share windows by profile directory.
  Rebuild old mailboxes from their raw payload, not merged profile windows.
- Agy must identify the active pool or receive only one possible pool. Do not
  combine Gemini and third-party quotas for an unknown model.
- Agy's statusLine `conversation_title` is published as `session_title`
  (Herdr shows it instead of the terminal title). It is stored by
  `conversation_id` in `session_summaries` and matched exactly against the
  pane's Herdr `agent_session` (`AgentPane::agy_conversation`), never the pane
  id or the sole-conversation bridge, so a pane that moves to an untitled
  conversation shows none. Publish reads it from the hook mailbox, not the
  debounced snapshot, and the newest raw payload alone speaks for its own
  conversation (an emptied title clears it; a pre-upgrade mailbox still
  shows it, and the next observation carries it into the stored titles). An
  Agy refresh is never debounced while the mailbox is newer than the last
  attempt: it is a local read. Hidden while `/statusline` is off, per
  conversation: another Agy that still reports does not revive a title whose
  conversation was last observed before the toggle or in its second. Capped at
  128 by conversation recency. A title `agy-title` wrote to
  `${XDG_STATE_HOME:-~/.local/state}/agy-titles/<conversation_id>` (one line)
  wins over the statusLine one, because Agy 1.5.23 leaves a renamed title out
  of its statusLine data; an unreadable, empty, or over-60-character file is
  ignored. The file shows before Agy's first statusLine report too, and
  follows the same `/statusline` off rule; for that, an untitled Agy
  conversation keeps its `session_seen_unix` too, capped at 128 on its own.
- OMP stores all accounts in one sanitized provider report so a second pin
  does not lose its quota during debounce. Select by pin; keep a failed
  account's old reading only while the report still identifies that account.
- Per-session maps are capped at 128. Eviction drops the least recently seen
  session (`session_seen_unix`, absent = 0, ties by key), never a current one unless more than 128 are current.
- Cursor stamps `sha256("cursor\0" || access token)`. Included is
  `planUsage.totalPercentUsed` when present — the CLI usage panel's Included
  row — and only then `includedSpend / limit`. The IDE `state.vscdb` mtime is
  not a credential gate. On macOS without `$CURSOR_HOME` / `$CURSOR_AUTH_FILE`
  / `$CURSOR_STATE_DB`, `auth_mtime_unix` is none — a `stat` of
  `~/.cursor/auth.json` is enough for Ghostty TCC, and the Keychain approval
  marker is not a login generation (`cursor-agent login` overwrites
  `cursor-access-token` in place). Re-read that Keychain item; do not keep the
  previous token in the watch process. On macOS, `cursor-agent login` stores
  the token in Keychain, not `auth.json`; do not fall back to the IDE token
  while the CLI still has `cli-config.json` `authInfo`.

## Devin's per-session model is local SQLite, not the quota API

`~/.local/share/devin/cli/sessions.db` is CLI session state. Open it
read-only and select only `id, model` — the same discipline as omp
`models.db`, not `agent.db`. A missing, locked, or unexpected schema skips
per-session attribution. `config.json` `agent.model` stays on
`snapshot.model` as the fallback and is never copied into `session_models`.

## Muse panes are matched through Muse's session lock

Herdr has no Muse session integration, so a Muse pane arrives without an
`agent_session`. `herdr::list_agent_state` fills it in from evidence Muse
writes itself: the `muse-bin` process inherits its pane's `HERDR_PANE_ID`, and
`sessions/<yyyy>/<mm>/<dd>/<id>/.session.lock` holds that process's
`pid=<n>`. Read only `comm` and the `HERDR_PANE_ID` entry of a process
environment, never anything else from it. A session Herdr does report always
wins. No `/proc` (macOS) means no session, never a guessed one.

The quota call (`muse-code/key`) also returns the account's API key and
identity. Only `subs_usage` is read. A `storage: "keychain"` login keeps the
OAuth token out of `auth.json`; the collector then reads that one item through
`security find-generic-password` (service `ai.meta.dev.credentials`, account
`meta`). Background processes never prompt: without a recorded approval marker
the keychain branch is skipped outright, and the user approves once via
`refresh --provider muse --keychain-approve` (click **Always Allow**, not
Allow). The marker lives beside the Muse config dir so every process — herdr
hook, daemon, or plain terminal — resolves the same path. A successful token
is kept in the watch process until the auth file's identity changes or
`muse-code/key` returns 401/403; a failed lookup is not cached and does not
clear the marker, so a transient failure retries on the next refresh. Only
`access_token` is taken from the payload; file-storage logins are unchanged.
No stored account
login (an API-key login) or an inactive subscription yields a snapshot without
windows, but only while a Muse session is refreshed, so its local fields still
publish. A rejected token or failed request stays an error, which keeps the
cached quota. Session-local fields come from the
bounded tail of `session.jsonl`: the last `model_completed` usage against the
`model-catalog` context limit, and the last prompt as topic: a main-surface
chat `runtime.user_intent.accepted`, with `user_prompt_display` accepted too
because Muse writes it only for some submits.
Muse publishes no prompt-cache lifetime, so there is no TTL estimate.

## Cursor's quota is DashboardService, not a browser cookie

Cursor Agent CLI is a separate install from the desktop app. Herdr's kind and
PATH command are `cursor` (alias `cursor-agent`). Never call a bare `agent` —
that name is Grok's on machines that have both. Herdr has a session
integration (`herdr integration install cursor`). Event does not read the
pane: the generated session title (`meta.json` `title`, else `store.db`
`name`) is the topic. Placeholder `New Agent` falls back to the last
`<user_query>` in the session jsonl.

Credentials, in order: `accessToken` in the CLI auth file (`$CURSOR_AUTH_FILE`,
else `~/.cursor/auth.json` on macOS, else `$XDG_CONFIG_HOME/cursor/auth.json`);
on macOS, Keychain item `cursor-access-token` / `cursor-user` (what
`cursor-agent login` writes when `AGENT_CLI_CREDENTIAL_STORE` is default);
then `cursorAuth/accessToken` in the desktop `state.vscdb` only when the CLI
has no login of its own **and** `$CURSOR_STATE_DB` is set. On macOS, do not
open `~/.cursor` or the default `~/Library/Application Support/Cursor/…/state.vscdb`
from event/watch/refresh/hook: those trees are Cursor-provenance, this binary
is ad-hoc, and TCC prompts Ghostty "would like to access data from other
apps" on every process. File reads resume only with `$CURSOR_HOME` /
`$CURSOR_AUTH_FILE` / `$CURSOR_STATE_DB`. Model/cache/context come from the
hook mailbox; the Keychain approval marker lives in plugin state. Do not
treat that marker as `auth_mtime_unix`, and do not process-cache the Keychain
secret against it: a `stat` of `~/.cursor/auth.json` is Ghostty TCC, and a
cached token keeps the previous account's quota while that token remains
valid. Never copy the IDE database, never use its mtime as a gate, never read
`refreshToken`, never send a `WorkosCursorSessionToken` cookie. Background
processes never prompt for Keychain: without a recorded approval marker the
keychain branch is skipped, and the user approves once via
`refresh --provider cursor --keychain-approve` (click **Always Allow**, not
Allow). The collector does not write, refresh, or exchange tokens; a 401
re-reads the current files and Keychain once.

Quota is `POST https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage`
with `Connect-Protocol-Version: 1`, the same call the CLI makes. Included is
`planUsage.totalPercentUsed` when present — the CLI usage panel's "Included"
row — and only then `includedSpend / limit`. The three bars map onto at
(`autoPercentUsed`, 5h), api (`apiPercentUsed`, 7d), and 30d (Included).
`billingCycleEnd` is Unix milliseconds. Model is
`cli-config.json` `model.displayName` — the CLI footer after a model switch.
store.db meta `lastUsedModel` overrides that only when it names a specific
model; `default` / `auto` keep the catalog, because Cursor does not rewrite
the store field when you change models in an existing session (never the
encrypted blobs). Turn token counts are not in the
jsonl. Cache and context come from the interactive CLI's `afterAgentResponse`,
`stop`, and `preCompact` hooks: token counts map the same way the CLI
statusLine `current_usage` does (`fresh = input - cache_read - cache_write`);
Context percent is `store.db` `token_details.used_tokens / max_tokens`, the
same numbers the CLI footer prints (`Auto · 8.1%`). Only that protobuf field
is read. Cache still comes from the hooks; `context_usage_percent` wins when
present, otherwise last `input_tokens` against `context_window_size`,
Composer 2.x's documented 200k window, or Auto/`default`'s 256k window.
`configure` writes `herdr-agent-usage-hooks.sh` under plugin state — not
next to `hooks.json`. `bash ~/.cursor/…` is a Ghostty-attributed open of
Cursor-provenance files and prompts twice per turn (`afterAgentResponse`
then `stop`). It never replaces Herdr's `sessionStart`. Cursor CLI loads user
hooks at session start, so an already-running pane must be restarted. Do not
install a Cursor `statusLine` — that setting replaces the native CLI footer. Cursor publishes no prompt-cache lifetime, so there is
no TTL. Cache identity is `sha256("cursor\0" || token)`.

## Hermes quota comes from inside the Hermes process, or not at all

Hermes Agent runs any provider, and `/model` changes it mid-session. The
identity evidence is the session's row in `<hermes home>/state.db`
(`HERMES_HOME`, else `~/.hermes`): open it read-only and select only `model`,
`billing_provider`, `model_config`, `title`. Never read `messages`, and never
open `auth.json`. `billing_mode` is not a key — one provider carries several.

The cache row reads the same database's `session_model_usage`, and only the
numeric `input_tokens`, `cache_read_tokens`, `cache_write_tokens`, and
`last_seen` of the newest main-loop row (`task = ''`) for the session's
current model and provider. Auxiliary tasks (compression, titles, approval)
are other rows. The ratio is that route's cumulative total, so it barely moves
per turn; per-request counts live only in `messages`. `ttl≈` is Codex's
30-minute estimate from `last_seen`, for `openai-codex` only, and none when
`last_seen` is in the future. It is session evidence, not account quota: it
shows with or without a bridge reading, and a Hermes without the table shows
no cache. There is no context row.

That row names a provider, not an account. Hermes keeps the serving credential
in memory and can rotate between pooled credentials mid-session; nothing on
disk identifies it, and `hermes usage` reports the credential a *new* session
would pick. So this plugin has no Hermes collector. `route` returns
`Indeterminate` for every Hermes pane, and the only quota a Hermes pane can
show is the one its own process published:

- **The bridge** (`assets/hermes/herdr-agent-quota/`, installed by
  `src/configure/hermes.rs` into the default profile's `plugins/`). It is a
  Hermes plugin. Inside the Hermes process it reads the live agent's provider,
  endpoint, and key together, asks Hermes's own `fetch_account_usage` about
  exactly that key, and writes `hermes-bridge/<session id>.json` in this
  plugin's state directory. No token, email, credential label, or provider
  payload is written: the account is an HMAC under a key that never leaves the
  process.
- **`openai-codex` over `https://chatgpt.com/backend-api` only.** Every other
  route is written as unsupported with no quota. Do not widen this by asking
  another credential: Hermes's Anthropic fetcher ignores the key it is handed.
- **Epochs.** Any change of provider, endpoint, pool entry, or key bumps the
  epoch and drops the quota before anything is fetched. An answer that arrives
  for an older epoch is discarded. `src/providers/hermes.rs` shows a quota
  only when schema, session, pane, profile, provider, epoch, and identity all
  match, the timestamps are not in the future, and the producer still holds
  `<session id>.lock`. A dead Hermes process therefore shows nothing. A live
  one whose poller died is caught by the route check instead: every look at
  the live agent re-stamps `route.observed_at` at most every 30 seconds,
  without a sidebar nudge, and the reader drops a route older than 120
  seconds. The fetch age is separate and does not expire the quota.
- **Never fill a Hermes pane from the Codex, Claude, Grok, or Agy collectors**
  because the provider or model name looks alike. Bars that match no valid
  mailbox record are stale; `event`, a full refresh, and the watcher's
  `hermes_pane_is_stale` remove them.
- **Idle `/model`.** No Hermes hook fires for it. The bridge's two-second
  poller sees the route change and runs `herdr-agent-quota hermes-notify`,
  which republishes that one pane. It does not read the pane, start a watcher,
  or save the Herdr connection. `hermes_pane_is_stale` is the fallback while a
  watcher is alive.
- **`_live_agents` is the only private Hermes surface.** The plugin manager's
  `_cli_ref.agent` and `tui_gateway.server._sessions`. If either moves
  upstream the bridge finds no agent and writes no quota.
- **Enabling is not passive.** Hermes plugins are opt-in. `configure` runs
  `hermes plugins enable herdr-agent-quota` once (the `.enabled` marker), and
  that command also asks running Hermes processes to load the plugin. Both
  `enable` and `disable` submit the new selection to Hermes's package manager
  (`sync_venv` under its install lock) before saving it.
  Uninstall runs `hermes plugins disable` and then deletes only the files it
  installed. Never `hermes plugins remove`: that deletes the whole plugin
  directory, including what the user put beside our files. Hermes's
  `config.yaml` then keeps the name under `plugins.disabled`; this plugin
  does not edit that file.

Do not run a Hermes interpreter on the host to test the bridge. Its bootstrap
syncs dependencies and rewrites the real launchers when it can write.
`tests/hermes_plugin/real_hermes_sandbox.sh` mounts Hermes read-only without a
network; `tests/hermes_plugin/test_real_hermes.py` refuses to start anywhere
else. That test is `#[ignore]`d in `tests/hermes_plugin.rs` because it needs a
local Hermes install and bubblewrap.

## The WezTerm icon size file

`configure --apply` exports the `icon-size` preference to
`/mnt/c/Users/hadas/.config/wezterm/herdr-icon-size.local.json`
(`src/configure/wezterm.rs`) as `{"icon_size":"<name>"}`, UTF-8 without a BOM.
WezTerm's own `herdr_icon_size.lua` owns the name → scale mapping; never add a
number for it here. Rules:

1. **Only that one file.** Never edit `wezterm.lua` or anything else in the
   folder, and never create the folder: a host without it is unsupported.
2. **Ours means bytes we wrote** (sha256 in `owned-wezterm-icon-size` in the
   plugin state dir). The marker is published first — owning old and new —
   then the file is swapped, then the marker narrows; a marker that cannot be
   written stops the export before the file changes. A symlink, a hand edit,
   extra keys, or a file over 4096 bytes is refused and reported, never
   overwritten; uninstall removes only our file, and WezTerm reads the missing
   file as `medium`.
3. **The rename is not atomic.** `/mnt/c` is 9P, which has no
   rename-over-existing, so a reader can briefly see no file. The reader's
   fallback to `medium` is what makes that safe; do not describe the write as
   atomic. Identical bytes are not rewritten.
4. **Tests never use the real path.** Any test that runs `configure --apply`
   sets `HERDR_AGENT_QUOTA_WEZTERM_ICON_SIZE_FILE` into its fixture; without
   it the binary exports to the developer's real WezTerm folder.
5. **A failed export is not a failed configure.** The preference is still
   saved, the next apply retries, and the `Icon size … not exported` line must
   reach the user: the settings pane shows it instead of `Applied.`.

## Herdr state this plugin owns outside a pane

Three things reach past the pane metadata, and all are global to the Herdr
session rather than scoped to a pane. Low-quota notifications stay off until
the user sets a threshold. The Agent view is on by default (`--agent-order
quota`): Space grouping plus least-headroom ranking inside each space.

**Workspace footer rows.** In summary mode, enabled providers with a
pane-independent collector (Claude, Codex, Grok, Agy, Devin, Muse, Cursor)
publish their `quota_acct_*` rows to every workspace under source
`herdr-agent-quota-summary`, rendered from the usable cached snapshot, so a
row stays without a running agent. A pane drops such a family only when
this pass's workspace map carries it (Claude with only a statusLine reading
has no account windows, so its panes keep the row); metered
`ds`/`or`, Hermes, OpenCode Go and omp stay per pane. Every pane publish pass
makes one `workspace list` and reports only to a workspace whose summary
names differ (≤ 16 names per report, `--seq` + chunk index, ≤ 32 keys with
whole families dropped from the end). `off` clears them. A failure there is
logged and never fails the pane pass.

**The Agent view** (`agent.view.set`, `src/herdr.rs`). Herdr keeps exactly
one, and setting it replaces the user's own `ui.agent_panel_sort`. Rules:

1. **Always scope a clear to `plugin:herdr-agent-usage`.** An unscoped
   `agent.view.clear` would drop a view another plugin owns. `startup` goes
   further and does not call clear at all when the order is `default` — there
   is nothing of ours to restore, and silence is the only way to be sure a
   foreign view survives.
2. **Re-apply it from `startup` and a forced refresh, never from event.**
   Herdr drops a plugin-owned view on disable; enable does not run startup.
   The refresh action (`--force`) is the same repair that respawns the
   watcher. Event/focus/watch stay off this path so a turn does not spend a
   socket call.
3. It is the only thing in the plugin that speaks the raw socket protocol
   (`HERDR_SOCKET_PATH`), because `agent.view.*` has no CLI subcommand in
   Herdr 0.8. One request, one reply, one connection — nothing subscribes, so
   the `events.subscribe` replay and focus-storm problems do not apply.
4. **Quota order keeps Spaces contiguous.** The sort is
   `workspace_order` ascending, then `quota_headroom` ascending — never a
   flat headroom list that scatters one project's panes across the panel.
   `$quota_group` names the Space on the tightest pane in that workspace
   (bold, ink-white, directly above that pane's icon row);
   `$quota_group_gap` goes on every other pane and `$quota_group_tail` on
   the last pane in the same order, filling the final row of every managed
   layout so one blank row ends each Space. Sibling sync keeps all three in
   step. With Herdr's default `row_gap = 1` that is two blank rows between
   Spaces; `row_gap` stays the user's choice (`0` gives one). Known limits of
   head selection: a client sorted by `priority` draws an order the plugin
   cannot see, and agents the plugin does not track are not in the inventory,
   so the tail (like the head) can land above an untracked agent that sorts
   last in its Space;
   `$quota_icon` is the vendor mark on every identity row (bundled icon font;
   Muse uses a text glyph). Working/done colour is an invisible suffix matched
   by sidebar `rules`, not a later twin token — a later `$quota_icon_done`
   hang-indents one cell under the Space name. Colour replaces Herdr's `state_icon`
   ring: yellow while working, teal for an unseen completion, white after
   focusing that pane or moving focus away from it. An Agy pane's icon also
   carries a quota tag (`icons::quota_tag`, the worst band of the windows that
   decide its headroom); its rules follow the status rules, and Herdr takes the
   first match, so status still wins. Icon-only passes keep the published tag.
   Do not trust CLI `agent_status` for the teal
   step — same-tab siblings finish as server `idle` while the TUI ring is
   still teal. Persist working/unseen pane ids in plugin state
   (`icon-attention.json`) and never call `herdr pane current` from
   `event`: status hooks set `HERDR_PANE_ID` to the finisher. Focus hooks
   mark only the previous and newly focused panes seen. A workspace or Tab
   switch may not emit `pane.focused`; resolve its pane from that location's
   layout in `herdr api snapshot`. Ignore a delayed event whose workspace or
   Tab is no longer focused.

**`quota_headroom`** is the token that view sorts on: the remaining percent of
the tightest of the pane's 5h, 7d, and 30d windows, zero-padded to three digits
so Herdr's ordering of the text is its numeric ordering. Two properties are
load bearing:

- It is published **unconditionally**, not only when the order is enabled. No
  sidebar row renders it, so it costs no screen space; publishing it always is
  what makes toggling the order a Herdr-side change instead of a metadata write
  to every pane, and it adds no writes, because it only moves when a quota
  token beside it moves anyway.
- It is scoped to the windows the sidebar actually **shows**. A window without
  a token never decides the sort or an alert. Agy's `api` row (the
  third-party pool on a Gemini session) is shown but is another pool, so it
  never decides either; an Agy pane's windows follow the model of its own
  observation (`agy::windows_for_model`), the account footer keeps them all.

**Low quota notifications** fire from both publish paths (`publish_resolved`
and `handle_named_pane`) so a warning lands at the end of the turn that spent
the quota. The state is a set of provider names, not a timestamp: a provider
stays quiet while it stays low and is re-armed only by recovering above the
threshold. A provider with **no pane in the pass keeps its entry** — dropping
it would make closing and reopening a pane a way to be warned twice.

## A plugin action cannot see the caller's environment

Herdr runs `[[actions]]` with a fixed command line **in the server's own
environment**. A variable exported around `herdr plugin action invoke` does not
reach the action. Measured with a temporary `printenv` action: of 61 variables,
the only Herdr-related ones present were `HERDR_PLUGIN_STATE_DIR` and
`HERDR_PLUGIN_CONFIG_DIR`, both injected by Herdr; neither the probe marker nor
`HERDR_AGENT_QUOTA_AGENTS` survived.

So `src/prefs.rs` — small files under `HERDR_PLUGIN_CONFIG_DIR` — is the only
channel an installer has for passing a choice to `configure`. Environment
variables still work for a **direct CLI run** and are read first, but anything
that must survive `install.sh` / `uninstall.sh` has to be written as a
preference. This bit once: `./uninstall.sh --agent grok` passed the selection
through `env`, it never arrived, and the default selection is *every* agent, so
a partial uninstall removed everything.

To re-check this on a new Herdr version, append a throwaway action running
`printenv > /tmp/probe.txt`, reload with `herdr plugin disable && herdr plugin
enable`, invoke it with a marker variable set, and read the file.

## Event payload shapes

`HERDR_PLUGIN_EVENT_JSON` is nested and not uniform across events. `pane.focused`
carries no `agent`: `focus` uses its pane ID and resolves the harness from one
agent inventory read. Only a direct `focus` invocation without event JSON uses
`herdr pane current`. Workspace and Tab focus events carry no pane ID, so
`focus` resolves the matching layout from `herdr api snapshot`. This keeps
delayed events from redirecting a refresh to another pane:

```json
{"event":"pane_focused","data":{"type":"pane_focused","pane_id":"w1:p9","workspace_id":"w1"}}
```

`find_agent` and `find_pane_id` in `src/refresh.rs` walk the tree rather than
assuming a fixed path. Keep them tolerant — the shapes differ per event and are
not part of a stable contract.

## Adding a harness

Append to `AgentSelection::SUPPORTED`. Never insert. A saved complete agent
list is a proper prefix of that array, and `parse_list` still reads an unmarked
prefix of length ≥ 6 as every agent. That is what #81 was: Muse grew
`SUPPORTED`, a settings-saved
`claude,codex,grok,agy,opencode,pi,omp,devin` became "partial", `ensure_omp`
took the hard-failure path, and `configure` aborted on a machine without omp.
The first six entries are the first complete list the settings pane wrote; do
not reorder them.

You do not add a historical snapshot by hand when you append — the prefix
rule covers the new tail. Settings and `install.sh --agent` write `all` or
`only,<names>` so a later "everything except the newest one" is not mistaken
for a legacy full list.

Wiring the new name is not enough. Also:

1. `Harness`, `from_agent_name`, `AgentSelection` (the enum, `parse`,
   `harness`, `harness_name`), clap `--agent` help, `install.sh` comments,
   both READMEs, and the plugin description.
2. A `PROVIDER_STYLES` row in `src/configure/herdr.rs`, in `SUPPORTED` order.
3. Settings popup `height` in `herdr-plugin.toml` — one more row. The
   `rows().len()` check fails if this is skipped.
4. If it has a subscription collector: `Provider`, `Provider::ALL`,
   `ProviderSelection`, the fetch path, and a cache identity. If Herdr has
   no integration for it, `integration_id` returns `None` (Agy, Muse).
5. If its own transcript is the evidence, `event` must not read the pane
   (Pi, omp, Muse, Cursor, Hermes).
6. Tests that name agents must walk `SUPPORTED`, not a copied list. A copied
   list is how Muse missed the watcher-alive check and the "installs
   everything" sidebar assertions.

Adding a **sidebar field** is the same shape as #76: a saved "everything on"
list will not name the new field. `FieldSet::parse` has to keep reading that
exact legacy list as `all()`, and `as_list` needs a marker for the one new
selection that would collide with it.

## Code Review Rules

For pull-request review, prioritize semantic correctness over whether the happy-path
tests pass. Treat the following as repository-specific invariants and call out
violations explicitly:

1. **Current means current.** Model, context, quota, cache, topic, and session
   fields presented as live/current must come from the newest applicable
   observation. Do not substitute a rollout/file head, an old cache entry, or a
   historical session value just because it is easier to read.
2. **Attribution must be provable.** Never merge or reuse quota, cache, model, or
   session data across accounts, credential scopes, providers, or sessions
   unless the code has evidence that they are the same billing/serving target.
   On ambiguity, prefer missing data over confidently wrong data.
3. **Bounded reads must preserve the requested semantics.** Prefix reads are fine
   for immutable metadata written at the start of a file; latest/current fields
   require a bounded tail or reverse scan, an equivalent seekable snapshot, or
   no value. A performance bound must not silently change "latest" into "first".
4. **Multiple files can be one logical record.** When upstream storage has plain,
   compressed, migrated, temporary, or otherwise alternate representations of
   the same logical object, follow upstream's canonical precedence and make
   transition behavior deterministic. Do not let directory iteration order or
   mtime ties decide correctness.
5. **Pane reads and metadata writes are side effects.** Reject changes that add
   broad pane scans, duplicate publish passes, or no-op metadata writes to
   event/watch/focus paths unless the behavior is explicitly required and
   measured. Preserve the one-pane/event and publish-once invariants above.
6. **Credential stores stay least-privilege.** New code must not broaden secret
   reads, copy credential databases, prompt from background processes, or use a
   less-specific credential scope just to make attribution easier.
7. **Compatibility lists are append-only contracts.** Changes to harnesses,
   providers, sidebar fields, token names, or persisted selection formats must
   preserve ordering/backward-compatibility rules documented in this file and
   include regression coverage for old saved state.
8. **Test representation transitions and stale-data traps.** For storage/cache
   changes, cover both representations when applicable, ambiguous/equal
   timestamps, corrupt or partial data, reused sessions/worktrees, and cases
   where an older value exists but must not be reported as current.

A review should distinguish blocking correctness/attribution/privacy regressions
from non-blocking cleanup or performance suggestions. Green CI is evidence, not
a substitute for checking these invariants.

## Verifying

The full check is the pull request's CI (`.github/workflows/ci.yml`): fmt,
clippy, every test and a release build on `ubuntu-latest` and `macos-latest`,
plus `dependency audit` and `plugin manifest`. The work board waits for those
jobs before it merges (`merge.checks: github`), so locally you run only what
your change reaches. Pull requests go into `dev`.

Pick the first case that applies:

1. **Nothing to build.** A change that touches no Rust source, test, `Cargo.*`,
   `.cargo/`, asset, script, or `herdr-plugin.toml` runs no cargo command.
2. **CI not proven.** CI counts only once its four jobs actually ran and passed
   on a pull request into `dev`: your own if it is open, otherwise the newest
   merged one. `no checks reported` is not proven.

   ```
   n=$(gh pr view --json number,state -q 'select(.state=="OPEN").number' 2>/dev/null)
   gh pr checks "${n:-$(gh pr list --base dev --state merged --limit 1 --json number -q '.[0].number')}"
   ```

   Until then, run the full check from
   [CONTRIBUTING.md](CONTRIBUTING.md#development) locally, through the lock
   below.
3. **CI proven.** Run `cargo fmt --all` and only the tests your change reaches,
   named by target and filter (`cargo test --test <file> <filter>`,
   `cargo test --lib <module>::`). Leave clippy and the whole suite to CI.

Every `cargo` build, test, or clippy is a heavy job: one at a time across every
repo and worktree on the machine, so never build in two worktrees at once. When
`command -v heavy-run` finds the shared fleet lock, run each such command
through it. It starts the job in your home directory with a bare `PATH`, so
pass both:

```
heavy-run -- env -C "$PWD" PATH="$PATH" cargo test --test <file> <filter>
```

Reloading the plugin after a rebuild. Herdr runs `bin/herdr-agent-usage`
through `scripts/run.sh` once `install.sh` has made that copy, so copy the new
build there first:

```
sh scripts/install-binary.sh
herdr plugin disable herdr-agent-usage && herdr plugin enable herdr-agent-usage
```
