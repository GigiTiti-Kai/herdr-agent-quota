use crate::cache::CacheStore;
use crate::cli::{AgentSelection, LowQuotaAlert};
use crate::herdr::{
    current_focused_pane, find_agent_icon_panes, find_agent_pane, focused_pane_in_snapshot,
    list_agent_panes, list_agent_state, plugin_quota_present, publish_icon_tokens,
    publish_pane_tokens, publish_pane_tokens_with_scrolled_icons, publish_status_icons,
    refresh_pane_topic, AgentPane, AgentStatus, PaneQuotaUpdate, PaneTokens,
};
use crate::model::{
    BillingTarget, CredentialScope, Harness, Provider, ProviderSnapshot, RefreshFailure,
    Resolution, UsageWindow, WindowKind,
};
use crate::omp::OmpEvidence;
use crate::opencode::OpenCodePaths;
use crate::presentation::{AccountFamily, MetadataTokens, RowStyle, SidebarShape};
use crate::providers::statusline::enrich_cache_session;
use crate::providers::{codex, cursor, devin, grok, muse, omp as omp_provider, opencode_go};
use crate::route;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

const MAX_ACTIVE_TURN_WATCH: Duration = Duration::from_secs(60 * 60);
const TURN_WATCH_LOCK: &str = "turn.lock";
const WATCH_HERDR_ENV: &str = "watch-herdr.json";
const WATCH_LOG: &str = "watch.log";

/// A detached watcher outlives the server that supplied its environment.
/// Server-owned entry points record only connection fields, never credentials.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct WatchHerdrEnvironment {
    binary: Option<std::path::PathBuf>,
    socket: Option<std::path::PathBuf>,
}

impl WatchHerdrEnvironment {
    fn current() -> Self {
        Self {
            binary: std::env::var_os("HERDR_BIN_PATH").map(Into::into),
            socket: std::env::var_os("HERDR_SOCKET_PATH").map(Into::into),
        }
    }

    fn save(&self, cache: &CacheStore) -> Result<()> {
        // A direct invocation without Herdr's environment cannot describe
        // the server and must not replace its recorded connection.
        if self.binary.is_none() || self.socket.is_none() {
            return Ok(());
        }
        if Self::load(cache).as_ref() == Some(self) {
            return Ok(());
        }
        cache.ensure()?;
        let temporary = cache
            .root()
            .join(format!(".{WATCH_HERDR_ENV}.{}.tmp", std::process::id()));
        std::fs::write(&temporary, serde_json::to_vec(self)?)?;
        std::fs::rename(temporary, cache.root().join(WATCH_HERDR_ENV))?;
        Ok(())
    }

    fn load(cache: &CacheStore) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(cache.root().join(WATCH_HERDR_ENV)).ok()?).ok()
    }
}

#[derive(Debug, Serialize)]
pub struct ProviderOutcome {
    pub provider: Provider,
    pub available: bool,
    pub from_cache: bool,
    pub error: Option<String>,
}

pub fn run(providers: &[Provider], force: bool, json: bool) -> Result<()> {
    run_internal(providers, force, json, None)
}

/// Restore the Herdr state this plugin owns, then refresh once.
///
/// Forced refresh restores the Agent view: Herdr drops a plugin-owned view
/// on disable, and enable does not run startup. Event/focus/watch must not
/// spend a socket call on every turn. A `default` order owns no view, so
/// nothing is put back.
pub fn startup(providers: &[Provider]) -> Result<()> {
    // Handoff need not emit another idle -> working event. An existing
    // watcher adopts the saved environment; otherwise this starts one.
    run(providers, true, false)?;
    spawn_watch(false)
}

/// Refresh selected providers until their agents leave the working state, or
/// keep going through idle time while a Grok login needs polling
/// ([`polls_grok_while_idle`]).
///
/// This command is normally launched detached by `event` and is deliberately
/// quota-only: it never reads a pane. Claude/Agy statusLine hooks publish
/// observations to the local mailbox, while Codex/Grok use their normal
/// providers' fetchers. One global watcher reads Herdr's agent inventory once
/// per poll and refreshes every selected provider that is working. Each
/// provider has its own non-blocking refresh lease, so slow I/O never stalls a
/// statusLine hook or another provider. The existing provider-level debounce
/// remains the lower bound for network requests, except when a cached window
/// has already expired — that reading is no longer live, so the next pass
/// fetches it even if the pane itself is idle.
pub fn watch(providers: &[Provider], interval_seconds: Option<u64>, defer: bool) -> Result<()> {
    let cache = CacheStore::from_env()?;
    let interval_seconds = interval_seconds
        .map(CacheStore::validate_watch_interval_seconds)
        .transpose()?
        .unwrap_or_else(|| cache.watch_interval_seconds());
    if !cache.root().is_dir() {
        return Ok(());
    }
    let Some(_lock) = (match cache.try_lock_named(TURN_WATCH_LOCK)? {
        Some(lock) => Some(lock),
        // Herdr starts a watcher on every working event, so its losers exit.
        // A watcher started outside Herdr (a systemd unit) is meant to stay:
        // it waits silently and takes over when Herdr's watcher ends.
        None if std::env::var_os("HERDR_PLUGIN_STATE_DIR").is_none() => {
            standby_for_turn_lock(&cache, interval_seconds)?
        }
        None => None,
    }) else {
        return Ok(());
    };

    let started = Instant::now();
    let started_at = SystemTime::now();
    let started_millis = CacheStore::now_millis();
    let interval = Duration::from_secs(interval_seconds);
    if defer {
        wait_for_watch_tick(&cache, interval, started_at, started_millis, providers);
    }
    let mut previous_active = event_json()
        .as_ref()
        .and_then(find_pane_id)
        .map(str::to_string)
        .into_iter()
        .collect::<Vec<_>>();
    let mut settling = BTreeMap::new();
    let mut last_inventory = started;
    let mut last_inventory_error: Option<String> = None;
    loop {
        if !cache.root().is_dir() || cache.turn_watchers_stopped_after(started_millis)? {
            break;
        }
        let server = WatchHerdrEnvironment::load(&cache);
        let server_changed = server
            .as_ref()
            .is_some_and(|server| *server != WatchHerdrEnvironment::current());
        if server_changed || watch_binary_is_newer(started_at, current_exe_modified()) {
            drop(_lock);
            return reexec_watch(server.as_ref(), interval_seconds);
        }
        // A transient Herdr failure should not terminate a live watcher; an
        // hour without a good inventory still ends an orphaned process. The
        // next poll retries the single inventory call.
        let mut state = match list_agent_state() {
            Ok(state) => state,
            Err(error) => {
                // Logged once per distinct failure, not once per tick.
                let message = format!("{error:#}");
                if last_inventory_error.as_deref() != Some(message.as_str()) {
                    eprintln!(
                        "herdr-agent-quota: watch: {} agent list failed: {message}",
                        crate::herdr::executable().to_string_lossy()
                    );
                    last_inventory_error = Some(message);
                }
                if last_inventory.elapsed() >= MAX_ACTIVE_TURN_WATCH {
                    break;
                }
                wait_for_watch_tick(&cache, interval, started_at, started_millis, providers);
                continue;
            }
        };
        if last_inventory_error.take().is_some() {
            eprintln!("herdr-agent-quota: watch: agent list recovered");
        }
        last_inventory = Instant::now();
        let enabled = AgentSelection::from_args_or_env(&[]);
        state.panes.retain(|pane| enabled.contains(&pane.harness));
        let active = state
            .working_pane_ids
            .iter()
            .filter(|id| {
                state
                    .panes
                    .iter()
                    .any(|pane| pane.pane_id == **id && pane_in_watch_scope(pane, providers))
            })
            .cloned()
            .collect::<Vec<_>>();
        let now = CacheStore::now_unix();
        let affected = watch_pass_ids(
            &cache,
            &state.panes,
            providers,
            &active,
            &previous_active,
            &mut settling,
            now,
        );
        // Fold plugin unseen-state into pane.status before any publish so a
        // same-tab idle inventory cannot paint white over a completion the
        // user has not focused yet.
        apply_icon_attention(&mut state.panes, &cache, None, true, false)?;
        let stale_icons = state.panes.iter().any(has_stale_done_icon);
        let idle = active.is_empty()
            && settling.is_empty()
            && !stale_icons
            && cache.icon_attention().unseen.is_empty();
        let polls_grok = polls_grok_while_idle(providers);
        let icon_dirty = state
            .panes
            .iter()
            .filter(|pane| pane.icon_needs_update())
            .map(|pane| pane.pane_id.clone())
            .collect::<Vec<_>>();
        // An idle pass stays on Grok so keeping the watcher alive for it does
        // not add around-the-clock requests to every other provider.
        let paneless_scope = if idle && polls_grok {
            &[Provider::Grok][..]
        } else {
            providers
        };
        let fetched = refresh_paneless(&cache, &state.panes, paneless_scope, &active);
        // A pass a kept-alive watcher has nothing for spends no Herdr calls.
        if !polls_grok || !idle || fetched || !affected.is_empty() || !icon_dirty.is_empty() {
            let _ = refresh_working_panes(&cache, &state.panes, &affected, &icon_dirty);
        }
        if idle && !polls_grok {
            break;
        }
        previous_active = active;
        if !polls_grok
            && started.elapsed() >= MAX_ACTIVE_TURN_WATCH
            && cache.icon_attention().unseen.is_empty()
        {
            break;
        }
        wait_for_watch_tick(&cache, interval, started_at, started_millis, providers);
    }
    Ok(())
}

/// Include a settled pane in one pass after debounce expires, even while a
/// different provider keeps working. Returning the final ids before retiring
/// them is what prevents the completion reading from being dropped.
fn watch_targets(
    active: &[String],
    previous: &[String],
    settling: &mut BTreeMap<String, u64>,
    now: u64,
) -> Vec<String> {
    for id in previous {
        if !active.contains(id) {
            settling.entry(id.clone()).or_insert(now);
        }
    }
    settling.retain(|id, _| !active.contains(id));
    let mut affected = active.to_vec();
    affected.extend(settling.keys().cloned());
    settling.retain(|_, finished| now.saturating_sub(*finished) < 60);
    affected
}

fn pane_in_watch_scope(pane: &AgentPane, providers: &[Provider]) -> bool {
    covers_every_collector(providers)
        || pane
            .harness
            .billing()
            .is_some_and(|provider| providers.contains(&provider))
}

/// Working and settling panes, plus idle panes the cache has left behind.
///
/// An idle pane is only ever republished by a pass it is named in, so a pane
/// that never starts a turn shows whatever it last published. Including those
/// pane ids in an already-running watch pass rewrites the sidebar without
/// waiting for that pane to start a turn, and without starting a second
/// watcher while everything is idle.
fn watch_pass_ids(
    cache: &CacheStore,
    panes: &[AgentPane],
    providers: &[Provider],
    active: &[String],
    previous: &[String],
    settling: &mut BTreeMap<String, u64>,
    now: u64,
) -> Vec<String> {
    let mut affected = watch_targets(active, previous, settling, now);
    // Reading the row style costs the config file, so a pass with no idle
    // candidate at all must not pay for it.
    let mut style = None;
    let mut workspace = None;
    for pane in panes {
        if !pane_in_watch_scope(pane, providers) || affected.contains(&pane.pane_id) {
            continue;
        }
        let row = *style.get_or_insert_with(|| publish_row(cache));
        let workspace = workspace.get_or_insert_with(|| {
            let always_on = always_on_providers(&AgentSelection::from_args_or_env(&[]));
            desired_workspace_summary(cache, &always_on, now, row)
        });
        if pane.harness == Harness::Hermes {
            // Never a cached target; staleness is against its session row and
            // its bridge mailbox.
            if hermes_pane_is_stale(cache, pane, now, row, workspace) {
                affected.push(pane.pane_id.clone());
            }
            continue;
        }
        if agy_title_change(cache, pane).is_some()
            || cached_quota_is_stale(cache, pane, now, row, workspace)
        {
            affected.push(pane.pane_id.clone());
        }
    }
    affected
}

/// True when what this pane is showing is no longer what the cache says.
///
/// Two separate readings are stale, and neither implies the other:
///
/// - the window the pane shows has reset, so the number on it is not a live
///   reading whatever the cache holds; and
/// - the cache has moved on while nothing woke this pane to republish it.
///   Claude's statusLine hook only writes the observation mailbox, so an idle
///   pane whose session gained a fresh window has no other way back in.
///
/// A pane whose expired window was already omitted is the case the second
/// reading misses: the rendered rows agree with an empty cache, and only the
/// first pulls it in for the fetch that replaces them.
///
/// This decides membership only. It loads the one snapshot the pass would read
/// anyway and publishes nothing.
fn cached_quota_is_stale(
    cache: &CacheStore,
    pane: &AgentPane,
    now: u64,
    row: RowStyle,
    workspace: &BTreeMap<String, String>,
) -> bool {
    let Resolution::Subscription(target) = route::resolve(pane) else {
        return false;
    };
    let Some(snapshot) = cache.load_target(&target).ok().flatten() else {
        return false;
    };
    let session_id = pane.session.as_ref().and_then(|session| session.id());
    // 第三者モデルのペインは Claude の窓を表示していない。窓の期限切れで
    // 取り直しに入れると、関係ない Claude usage API を叩き続ける（429 の元）
    if target.billing == Provider::Claude
        && session_id
            .is_some_and(|id| crate::metered::session_backend(cache.root(), id, now).is_some())
    {
        return false;
    }
    if snapshot.displayed_quota_has_expired(session_id, now) {
        return true;
    }
    let mut values =
        MetadataTokens::from_snapshot_for_pane_with_row(&snapshot, now, session_id, row);
    // Compare against what the pane is given, or a stripped row reads as drift.
    if on_workspace(&values, workspace) {
        values.account = None;
    }
    crate::herdr::quota_rows_have_drifted(&pane.tokens, &values, row.shape)
}

/// True when an idle Hermes pane shows something its evidence no longer
/// supports: another model or provider than its session row names, quota bars
/// with no live bridge reading behind them, or bars that differ from that
/// reading.
///
/// Hermes has no hook after `/model`, and Herdr sends no event for it. The
/// bridge plugin nudges this plugin when it sees a change; this check is what
/// catches the same change from a watcher pass when the nudge did not land.
/// It is one read-only row lookup and one small file read, no provider call.
/// `workspace` is this pass's footer map: a row the pane gives up to a badged
/// workspace row is compared as given up, or it would read as drift forever.
fn hermes_pane_is_stale(
    cache: &CacheStore,
    pane: &AgentPane,
    now: u64,
    row: RowStyle,
    workspace: &BTreeMap<String, String>,
) -> bool {
    pane.harness == Harness::Hermes
        && hermes_resolved_is_stale(
            cache,
            pane,
            &route::resolve_with_identity(pane),
            now,
            row,
            workspace,
        )
}

fn hermes_resolved_is_stale(
    cache: &CacheStore,
    pane: &AgentPane,
    resolved: &route::ResolvedPane,
    now: u64,
    row: RowStyle,
    workspace: &BTreeMap<String, String>,
) -> bool {
    if resolved
        .identity
        .as_ref()
        .is_some_and(|identity| identity_has_drifted(pane, identity))
    {
        return true;
    }
    let bridged = resolved
        .hermes
        .as_ref()
        .and_then(|session| hermes_bridge_tokens(cache, pane, session, now, row));
    match bridged {
        Some(mut values) => {
            if on_workspace(&values, workspace) {
                values.account = None;
            }
            crate::herdr::quota_rows_have_drifted(&pane.tokens, &values, row.shape)
        }
        // Without a reading every bar on a Hermes pane is left over: from an
        // earlier credential, an earlier provider, or another harness.
        None => crate::herdr::quota_rows_present(&pane.tokens),
    }
}

/// What the bridge mailbox says the credential serving this pane's session
/// has left, or `None` when any link in that proof is missing.
///
/// When the session's live token names the same ChatGPT account and user as
/// the Codex login the Codex snapshot belongs to, the footer row is marked
/// as that row's (`same_account_as`); the publish pass drops it once the
/// Codex row on the workspace carries the Hermes badge.
fn hermes_bridge_tokens(
    cache: &CacheStore,
    pane: &AgentPane,
    session: &crate::hermes::HermesSession,
    now: u64,
    row: RowStyle,
) -> Option<MetadataTokens> {
    let reading = crate::providers::hermes::load(
        cache.root(),
        &pane.pane_id,
        pane.session.as_ref().and_then(|session| session.id())?,
        session.provider_id.as_deref()?,
        now,
    )?;
    let mut values = tokens_for_provider(Some(&reading.snapshot), now, None, row)?;
    if values.account.is_some() && reading.principal.is_some() {
        let codex = load_usable_snapshot(cache, Provider::Codex).ok().flatten();
        let login = codex
            .as_ref()
            .and_then(|_| codex::current_login_principal());
        mark_same_account(
            &mut values,
            reading.principal.as_deref(),
            codex.as_ref(),
            login.as_ref(),
        );
    }
    Some(values)
}

/// Mark a Hermes pane's footer row as the Codex row's when the session's live
/// token names the same principal as the Codex login the usable Codex
/// snapshot belongs to.
fn mark_same_account(
    values: &mut MetadataTokens,
    session_principal: Option<&str>,
    codex: Option<&ProviderSnapshot>,
    login: Option<&codex::LoginPrincipal>,
) {
    let Some(account) = values.account.as_mut() else {
        return;
    };
    let codex_row = codex.and_then(|codex| codex_row_stamp(codex, login));
    account.same_account_as = session_principal
        .filter(|stamp| codex_row.as_deref() == Some(*stamp))
        .map(|_| AccountFamily::for_provider(Provider::Codex).id);
}

fn identity_has_drifted(pane: &AgentPane, identity: &crate::herdr::PaneIdentity) -> bool {
    let shown = |name: &str| pane.tokens.get(name).map(String::as_str);
    shown("quota_model").unwrap_or_default() != identity.model
        // A narrow sidebar publishes the model alone.
        || shown("quota_provider").is_some_and(|provider| provider != identity.provider)
}

/// Wait for `turn.lock` without calling Herdr, fetching, or writing: the
/// holder is the only publisher, so two watchers never disagree on screen.
/// `None` when the state dir is removed or a stop marker is written.
fn standby_for_turn_lock(
    cache: &CacheStore,
    interval_seconds: u64,
) -> Result<Option<std::fs::File>> {
    let started_at = SystemTime::now();
    let started_millis = CacheStore::now_millis();
    loop {
        thread::sleep(Duration::from_secs(1));
        if !cache.root().is_dir() || cache.turn_watchers_stopped_after(started_millis)? {
            return Ok(None);
        }
        if watch_binary_is_newer(started_at, current_exe_modified()) {
            return reexec_watch(
                WatchHerdrEnvironment::load(cache).as_ref(),
                interval_seconds,
            )
            .map(|()| None);
        }
        if let Some(lock) = cache.try_lock_named(TURN_WATCH_LOCK)? {
            return Ok(Some(lock));
        }
    }
}

fn wait_for_watch_tick(
    cache: &CacheStore,
    interval: Duration,
    started_at: SystemTime,
    started_millis: u64,
    providers: &[Provider],
) {
    let deadline = Instant::now() + interval;
    while Instant::now() < deadline {
        if !cache.root().is_dir()
            || cache
                .turn_watchers_stopped_after(started_millis)
                .unwrap_or(false)
            || watch_binary_is_newer(started_at, current_exe_modified())
            || WatchHerdrEnvironment::load(cache)
                .is_some_and(|server| server != WatchHerdrEnvironment::current())
        {
            break;
        }
        poll_watch_snapshot(cache, providers);
        thread::sleep(
            Duration::from_secs(1).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

/// Herdr 0.9 can change TUI focus without delivering a focus hook. Sample the
/// metadata-only snapshot between quota polls, and repaint only on a change.
fn poll_watch_snapshot(cache: &CacheStore, providers: &[Provider]) {
    let attention = cache.icon_attention();
    if attention.working.is_empty() && attention.unseen.is_empty() {
        return;
    }
    let sequence = CacheStore::now_millis();
    let Ok(snapshot) = crate::herdr::api_snapshot() else {
        return;
    };
    if let Some(pane_id) = snapshot["focused_pane_id"].as_str() {
        if attention.last_focused.as_deref() != Some(pane_id) {
            let _ = paint_focus_icons(cache, Some(pane_id));
        }
    }
    // agy-title can run after the working event. Reuse this snapshot without
    // fetching quota or waking the full publish pass every second.
    if !providers.contains(&Provider::Agy)
        || !AgentSelection::from_args_or_env(&[]).contains(&Harness::Agy)
    {
        return;
    }
    for pane in crate::herdr::active_agy_panes(&snapshot, &attention) {
        if let Some(title) = agy_title_change(cache, &pane) {
            let _ = crate::herdr::report_session_title(&pane.pane_id, title, sequence);
        }
    }
}

fn agy_title_change(cache: &CacheStore, pane: &AgentPane) -> Option<String> {
    if pane.harness != Harness::Agy {
        return None;
    }
    let snapshot = match cache.load(Provider::Agy).ok()? {
        Some(snapshot) if !snapshot.usable_for_account(None, None) => return None,
        Some(snapshot) => snapshot,
        None => cache.unobserved(Provider::Agy),
    };
    let title = pane
        .agy_conversation
        .as_deref()
        .and_then(|id| agy_session_title(cache, &snapshot, id))
        .map(|title| crate::herdr::session_title_token(&title))
        .filter(|title| !title.trim().is_empty());
    (pane.tokens.get("session_title") != title.as_ref()).then(|| title.unwrap_or_default())
}

/// Refresh working, settling, or expired-quota targets, then publish that
/// account reading to its siblings. Local transcript routing does not read
/// terminal output or poll unrelated subscriptions.
fn refresh_working_panes(
    cache: &CacheStore,
    panes: &[AgentPane],
    affected: &[String],
    icon_dirty: &[String],
) -> Result<()> {
    let routes = panes.iter().map(route::resolve).collect::<Vec<_>>();
    let mut targets = Vec::new();
    for (pane, resolution) in panes.iter().zip(&routes) {
        if affected.contains(&pane.pane_id) {
            if let Resolution::Subscription(target) = resolution {
                if !targets.contains(target) {
                    targets.push(*target);
                }
            }
        }
    }
    let mut selected = panes.iter().zip(routes).filter(|(pane, resolution)| {
        affected.contains(&pane.pane_id)
            || icon_dirty.contains(&pane.pane_id)
            || matches!(resolution, Resolution::Subscription(target) if targets.contains(target))
    }).map(|(pane, _)| pane.clone()).collect::<Vec<_>>();
    let mut providers = Vec::new();
    for provider in targets
        .iter()
        .filter_map(|target| target.original_provider())
    {
        if !providers.contains(&provider) {
            providers.push(provider);
        }
    }
    refresh_selected(cache, &providers, false, &selected)?;
    publish_resolved(cache, &mut selected, None, false, true)
}

fn run_internal(
    providers: &[Provider],
    force: bool,
    json: bool,
    topic_pane: Option<&str>,
) -> Result<()> {
    let cache = CacheStore::from_env()?;
    WatchHerdrEnvironment::current().save(&cache)?;
    if force {
        restore_quota_agent_view(&cache);
    }
    // Agent inventory is metadata-only. Reusing it for both the fetch and the
    // publish pass lets local Codex/Grok diagnostics target the exact pane
    // sessions without adding another Herdr call or reading any pane output.
    let enabled = AgentSelection::from_args_or_env(&[]);
    let panes = list_agent_panes().ok().map(|panes| {
        panes
            .into_iter()
            .filter(|pane| enabled.contains(&pane.harness))
            .collect::<Vec<_>>()
    });
    let session_panes = panes.as_deref().unwrap_or_default();
    let enabled_providers = providers.iter().copied().filter(|provider| {
        enabled.iter().any(|harness| harness.billing() == Some(*provider))
            || session_panes.iter().any(|pane| matches!(route::resolve(pane), Resolution::Subscription(target) if target.original_provider() == Some(*provider)))
    }).collect::<Vec<_>>();
    let outcomes = refresh_selected(&cache, &enabled_providers, force, session_panes)?;
    // The all-provider pass (startup and the manual refresh action) is the only
    // one that speaks for every pane, including harnesses with no legacy 1:1
    // collector. A narrower `--provider` selection publishes only its own panes.
    let mut publish_panes = if covers_every_collector(providers) {
        session_panes.to_vec()
    } else {
        panes_for_providers(session_panes, providers)
    };
    publish_resolved(&cache, &mut publish_panes, topic_pane, force, false)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&outcomes)?);
    }
    // The click is the repair for a watcher that died; a live one keeps the
    // lock and this one exits at once.
    if force && covers_every_collector(providers) {
        let _ = spawn_watch(false);
    }
    Ok(())
}

/// Herdr drops this plugin's Agent view (`plugin:<id>`) on disable. Enable
/// does not run startup, so a forced refresh is the repair that also
/// respawns the watcher. Event/focus/watch ticks stay off this path.
fn restore_quota_agent_view(cache: &CacheStore) {
    let order = crate::configure::resolved_agent_order(None, Some(cache));
    if order.is_quota() {
        crate::configure::apply_agent_order(order);
    }
}

pub fn event() -> Result<()> {
    let event = event_json();
    let Some(event) = event.as_ref() else {
        return Ok(());
    };
    let Some(agent) = find_agent(event) else {
        return Ok(());
    };
    let Some(harness) = Harness::from_agent_name(agent) else {
        return Ok(());
    };
    if !AgentSelection::from_args_or_env(&[]).contains(&harness) {
        return Ok(());
    }
    let Some(pane_id) = find_pane_id(event) else {
        return Ok(());
    };

    let cache = CacheStore::from_env()?;
    let Some(mut pane) = named_pane(pane_id, harness)? else {
        return Ok(());
    };

    let status = find_status(event);
    // The event names the transition that just fired. `agent list` can lag a
    // beat behind (still `working` after completion), and trusting the list
    // would republish the yellow icon and miss `done` entirely when no second
    // event follows.
    if let Some(status) = status {
        pane.status = AgentStatus::parse(status);
    }
    // Brand icon colour mirrors the TUI state_icon: working → yellow, unseen
    // completion → teal, later focus event → white. Never call `herdr pane current`
    // here: status hooks set HERDR_PANE_ID to the *event* pane, so pane
    // current returns the finisher and would skip teal for every completion.
    // `handle_named_pane` folds the working set into status before publish.
    // Pi's and omp's exact session files carry the routing evidence, and
    // Muse/Cursor transcripts record the prompt itself; Hermes keeps a session
    // title. Reading their panes would add a visible repaint without improving
    // attribution or the topic.
    let topic_pane = (!matches!(
        harness,
        Harness::Pi | Harness::Omp | Harness::Muse | Harness::Cursor | Harness::Hermes
    ))
    .then_some(pane_id);
    let result = handle_named_pane(
        &cache,
        pane,
        topic_pane,
        status.is_some_and(is_working_status),
    );
    if status.is_some_and(is_working_status) {
        if let Err(error) = spawn_watch(true) {
            if result.is_ok() {
                return Err(error);
            }
        }
    }
    result
}

pub fn focus() -> Result<()> {
    // Focus is icon-only. Pane events name their target directly; workspace
    // and tab events need the focused pane from that location's layout.
    // Only a direct CLI invocation falls back to `pane current`.
    let event = event_json();
    let force_idle = match event.as_ref() {
        Some(event) => {
            if let Some(pane_id) = find_pane_id(event) {
                Some(pane_id.to_owned())
            } else {
                let workspace_id = find_field(event, &["workspace_id", "workspaceId"]);
                let tab_id = find_field(event, &["tab_id", "tabId"]);
                if workspace_id.is_some() || tab_id.is_some() {
                    focused_pane_in_snapshot(workspace_id, tab_id)?
                } else {
                    None
                }
            }
        }
        None => current_focused_pane().ok().flatten().map(|(id, _)| id),
    };
    let cache = CacheStore::from_env()?;
    paint_focus_icons(&cache, force_idle.as_deref())
}

/// Fold plugin working/unseen state into each pane's status so icon colour
/// matches the TUI ring, not server `agent_status`.
///
/// Herdr's CLI list marks same-tab completions `idle` (server seen). The TUI
/// ring stays teal until that pane's surface is acknowledged. We persist the
/// same unseen set across event/watch/focus so a watch pass cannot paint
/// white over a completion the user has not focused.
fn apply_icon_attention(
    panes: &mut [AgentPane],
    cache: &CacheStore,
    force_seen: Option<&str>,
    prune_to_live: bool,
    working_event: bool,
) -> Result<()> {
    let _lock = cache.lock_icon_attention()?;
    let hydrate = !cache.icon_attention_exists();
    let mut attention = cache.icon_attention();
    let previous_focused = attention.last_focused.clone();
    if prune_to_live {
        let live: BTreeSet<String> = panes.iter().map(|pane| pane.pane_id.clone()).collect();
        attention.working.retain(|id| live.contains(id));
        attention.unseen.retain(|id| live.contains(id));
        attention.seen.retain(|id| live.contains(id));
    }
    if hydrate {
        for pane in panes.iter() {
            if !pane.focused && tokens_show_done_icon(&pane.tokens) {
                attention.unseen.insert(pane.pane_id.clone());
            }
        }
    }
    if force_seen.is_none() && attention.last_focused.is_none() {
        attention.last_focused = panes
            .iter()
            .find(|pane| pane.focused)
            .map(|pane| pane.pane_id.clone());
    }
    for pane in panes.iter_mut() {
        if working_event && pane.focused {
            attention.last_focused = Some(pane.pane_id.clone());
        }
        let acknowledge = force_seen.is_some_and(|target| {
            pane.pane_id == target || previous_focused.as_deref() == Some(pane.pane_id.as_str())
        });
        if acknowledge {
            let green_on_screen =
                attention.unseen.contains(&pane.pane_id) || tokens_show_done_icon(&pane.tokens);
            if force_seen == Some(pane.pane_id.as_str()) {
                pane.focused = true;
            }
            // A focus hook acknowledges the colour the user actually saw.
            // Herdr's inventory can still report `working` after the pane
            // completed; letting that stale status win would recreate an
            // unseen completion on the next idle watch pass.
            if green_on_screen {
                attention.unseen.remove(&pane.pane_id);
                attention.seen.insert(pane.pane_id.clone());
                attention.working.remove(&pane.pane_id);
                pane.status = AgentStatus::Idle;
                continue;
            }
            if !pane.status.is_working() {
                attention.unseen.remove(&pane.pane_id);
                attention.seen.insert(pane.pane_id.clone());
            }
        }
        if pane.status.is_working() {
            // Inventory may continue saying `working` after a completed pane
            // was acknowledged. Only a fresh working status event starts a
            // new turn; polling the stale inventory must keep the icon white.
            if attention.seen.contains(&pane.pane_id) && !working_event {
                pane.status = AgentStatus::Idle;
                continue;
            }
            attention.working.insert(pane.pane_id.clone());
            attention.unseen.remove(&pane.pane_id);
            attention.seen.remove(&pane.pane_id);
            continue;
        }
        if !matches!(pane.status, AgentStatus::Idle | AgentStatus::Done) {
            continue;
        }
        let was_working = attention.working.remove(&pane.pane_id)
            || (!attention.seen.contains(&pane.pane_id) && tokens_show_working_icon(&pane.tokens));
        if was_working {
            attention.seen.remove(&pane.pane_id);
            attention.unseen.insert(pane.pane_id.clone());
        } else if pane.status == AgentStatus::Done && !attention.seen.contains(&pane.pane_id) {
            attention.unseen.insert(pane.pane_id.clone());
        }
        if acknowledge {
            attention.unseen.remove(&pane.pane_id);
            attention.seen.insert(pane.pane_id.clone());
        }
        pane.status = if attention.unseen.contains(&pane.pane_id) {
            AgentStatus::Done
        } else {
            AgentStatus::Idle
        };
    }
    if let Some(pane_id) = force_seen {
        attention.last_focused = Some(pane_id.to_owned());
    }
    cache.set_icon_attention(&attention)
}

fn paint_focus_icons(cache: &CacheStore, force_idle_id: Option<&str>) -> Result<()> {
    let Some(pane_id) = force_idle_id else {
        return Ok(());
    };
    let enabled = AgentSelection::from_args_or_env(&[]);
    let previous = cache.icon_attention().last_focused;
    let mut ids = vec![pane_id];
    if let Some(previous) = previous.as_deref() {
        ids.push(previous);
    }
    let mut panes = find_agent_icon_panes(&ids)?;
    panes.retain(|pane| enabled.contains(&pane.harness));
    apply_icon_attention(&mut panes, cache, Some(pane_id), false, false)?;
    publish_icon_tokens(&panes, CacheStore::now_millis())
}

/// Teal left on a focused pane — needs a clear pass.
fn has_stale_done_icon(pane: &AgentPane) -> bool {
    pane.focused && tokens_show_done_icon(&pane.tokens)
}

fn tokens_show_done_icon(tokens: &BTreeMap<String, String>) -> bool {
    tokens.contains_key("quota_icon_done")
        || tokens
            .get("quota_icon")
            .is_some_and(|value| value.contains(crate::icons::DONE_TAG))
}

fn tokens_show_working_icon(tokens: &BTreeMap<String, String>) -> bool {
    tokens.contains_key("quota_icon_working")
        || tokens
            .get("quota_icon")
            .is_some_and(|value| value.contains(crate::icons::WORKING_TAG))
}

/// The single pane an entry point is allowed to act on.
///
/// It must still be in the one inventory read and still be running the harness
/// that named it; a stale or mismatched pane id yields nothing, so the caller
/// fetches nothing and writes no metadata to any sibling pane.
fn named_pane(pane_id: &str, harness: Harness) -> Result<Option<AgentPane>> {
    Ok(find_agent_pane(pane_id)?.filter(|pane| pane.harness == harness))
}

fn handle_named_pane(
    cache: &CacheStore,
    pane: AgentPane,
    topic_pane: Option<&str>,
    working_event: bool,
) -> Result<()> {
    if !AgentSelection::from_args_or_env(&[]).contains(&pane.harness) {
        return Ok(());
    }
    WatchHerdrEnvironment::current().save(cache)?;
    publish_named_pane(cache, pane, topic_pane, working_event)
}

/// Republish the one Hermes pane this process runs in.
///
/// The bridge plugin inside Hermes calls this when the session's credential,
/// provider, model, or quota reading changed, which is how a `/model` switch
/// made while idle reaches the sidebar without waiting for a turn. It reads
/// no pane and fetches nothing. It runs in the pane's environment, not the
/// server's, so it never records a Herdr connection and never starts a
/// watcher.
pub fn hermes_notify() -> Result<()> {
    let Some(pane_id) = std::env::var("HERDR_PANE_ID")
        .ok()
        .filter(|id| !id.is_empty())
    else {
        return Ok(());
    };
    if !AgentSelection::from_args_or_env(&[]).contains(&Harness::Hermes) {
        return Ok(());
    }
    let cache = CacheStore::from_env()?;
    let Some(pane) = named_pane(&pane_id, Harness::Hermes)? else {
        return Ok(());
    };
    publish_named_pane(&cache, pane, None, false)
}

fn publish_named_pane(
    cache: &CacheStore,
    pane: AgentPane,
    topic_pane: Option<&str>,
    working_event: bool,
) -> Result<()> {
    let mut panes = vec![pane];
    apply_icon_attention(&mut panes, cache, None, false, working_event)?;
    if topic_pane == Some(panes[0].pane_id.as_str()) {
        refresh_pane_topic(&mut panes[0]);
    }
    let resolved = route::resolve_with_identity(&panes[0]);
    // A cross-harness route may reuse an original collector only after its
    // credential scope is proved. Pi's account-id match is the first such
    // route; its path-shaped session is deliberately not passed to Codex as a
    // thread id.
    if let Resolution::Subscription(target) = &resolved.resolution {
        if let Some(provider) = target.original_provider() {
            refresh_selected(cache, &[provider], false, &panes)?;
        }
    }
    let row = publish_row(cache);
    let tokens = resolved_pane_tokens(
        cache,
        &mut panes[0],
        resolved,
        CacheStore::now_unix(),
        row,
        false,
    )?
    .unwrap_or(PaneTokens {
        pane_id: panes[0].pane_id.clone(),
        quota: PaneQuotaUpdate::Preserve,
        identity: None,
        context: None,
        cache: None,
        show_account_quota: true,
    });
    let mut tokens = vec![tokens];
    let always_on = always_on_providers(&AgentSelection::from_args_or_env(&[]));
    let workspace = desired_workspace_summary(cache, &always_on, CacheStore::now_unix(), row);
    drop_workspace_accounts(&mut tokens, &workspace);
    // Event and focus see one pane, not the whole inventory, which is exactly
    // what the alert needs: the entry is keyed by provider, and a provider
    // with no pane in the pass keeps whatever state it had. Warning here is
    // what makes the alert land at the end of the turn that spent the quota
    // rather than at the next poll.
    notify_low_quota(cache, &tokens);
    sync_vendor_row_siblings(&mut tokens, &mut panes);
    // Completion colour must land even if this pane is scrolled: the scroll
    // guard exists to protect reading transcript, not to leave a stale glyph.
    publish_status_icons(&panes, &tokens, CacheStore::now_millis(), row, &workspace)
}

/// The layout the user chose and the meter size their sidebar affords,
/// resolved once per refresh: the layout from the state-dir cache the publish
/// hooks can see, the width from Herdr's own config.
fn sidebar_shape(cache: &CacheStore) -> SidebarShape {
    SidebarShape::new(
        cache.sidebar_layout().unwrap_or_default(),
        crate::configure::herdr::sidebar_width(),
    )
}

/// The row style every pane in one pass is rendered with.
fn publish_row(cache: &CacheStore) -> RowStyle {
    RowStyle {
        fields: cache.fields().unwrap_or_default(),
        summary: cache.account_summary().unwrap_or_default(),
        icon_size: cache.icon_size().unwrap_or_default(),
        pacing: cache.sidebar_pacing().unwrap_or_default(),
        ..RowStyle::new(
            cache.percent_style().unwrap_or_default(),
            sidebar_shape(cache),
        )
    }
}

/// Muse last prompt and Cursor/Grok/Hermes generated session titles are the
/// same evidence other harnesses read off the screen, so they are also that
/// pane's topic. Codex keeps a screen topic and stores the thread preview
/// separately.
fn apply_session_summary(pane: &mut AgentPane, summary: &str) {
    pane.session_summary = summary.to_string();
    if matches!(
        pane.harness,
        Harness::Muse | Harness::Cursor | Harness::Grok | Harness::Hermes
    ) {
        pane.topic = summary.to_string();
    }
}

/// Agy's title for `conversation`, read from the hook mailbox: the saved
/// snapshot is debounced, and a mailbox written before titles were stored
/// still has the newest raw payload. That payload alone speaks for its own
/// conversation, an emptied title too; others use the stored titles.
fn agy_session_title(
    cache: &CacheStore,
    snapshot: &ProviderSnapshot,
    conversation: &str,
) -> Option<String> {
    if snapshot.collector_disabled {
        return None;
    }
    let file = agy_title_file(conversation);
    if file.is_some() && snapshot.statusline_off_since.is_none() {
        return file;
    }
    let observation = cache
        .load_statusline_observation(Provider::Agy)
        .ok()
        .flatten();
    // The mailbox's own titles and seen times, judged by this load's collector state.
    let (payload, mut stored) = match observation {
        Some(observation) => (Some(observation.payload), observation.snapshot),
        None => (None, snapshot.clone()),
    };
    stored.collector_disabled = snapshot.collector_disabled;
    stored.statusline_off_since = snapshot.statusline_off_since;
    let newest = payload
        .as_ref()
        .and_then(crate::providers::agy::conversation_title);
    let newest_is_this = newest.is_some_and(|(id, _)| id == conversation);
    if let Some(title) = file {
        // Same `/statusline` off rule as the statusLine titles: the newest
        // payload's conversation is live, others need a later observation.
        return (newest_is_this || !stored.session_title_hidden(conversation)).then_some(title);
    }
    match newest {
        Some((_, title)) if newest_is_this => title.map(str::to_string),
        _ if payload.is_none() => None,
        _ => stored.session_title(conversation).map(str::to_string),
    }
}

/// The title `agy-title` wrote for `conversation`
/// (`$XDG_STATE_HOME/agy-titles/<id>`, one line): Agy 1.5.23 leaves a renamed
/// title out of its statusLine data. Unreadable, empty, or over 60 characters
/// is no title.
fn agy_title_file(conversation: &str) -> Option<String> {
    // The id becomes a file name: same alphabet agy-title accepts.
    if conversation.is_empty()
        || !conversation
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|state| !state.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
        })?;
    let contents = std::fs::read_to_string(base.join("agy-titles").join(conversation)).ok()?;
    let title = contents.lines().next()?.trim();
    (!title.is_empty() && title.chars().count() <= 60).then(|| title.to_string())
}

fn resolved_pane_tokens(
    cache: &CacheStore,
    pane: &mut AgentPane,
    resolved: route::ResolvedPane,
    now: u64,
    row: RowStyle,
    force: bool,
) -> Result<Option<PaneTokens>> {
    let route::ResolvedPane {
        resolution,
        identity,
        context,
        omp,
        hermes,
    } = resolved;
    // An untitled session keeps whatever topic the pane already had.
    if let Some(title) = hermes.as_ref().and_then(|session| session.title.as_deref()) {
        apply_session_summary(pane, title);
    }
    // A Hermes pane never resolves to a subscription of this plugin's. The
    // only quota it can show is the one its own live session handed over.
    let bridged = hermes
        .as_ref()
        .and_then(|session| hermes_bridge_tokens(cache, pane, session, now, row));
    let mut quota = match resolution {
        _ if bridged.is_some() => bridged.map(|values| PaneQuotaUpdate::Replace(Box::new(values))),
        Resolution::Subscription(target)
            if target.credential_scope == CredentialScope::OMP_STORE =>
        {
            omp_quota(cache, &target, omp.as_ref(), now, row, force)
        }
        Resolution::Subscription(target) => {
            if let Some(provider) = target.original_provider() {
                let snapshot = cache.load(provider)?;
                let (account_id, mtime) = current_account_gate(provider);
                let usable = snapshot
                    .as_ref()
                    .filter(|snapshot| snapshot.usable_for_account(account_id.as_deref(), mtime));
                if let Some(snapshot) = usable {
                    if let Some(session_id) = pane.session.as_ref().and_then(|session| session.id())
                    {
                        if let Some(summary) = snapshot.session_summaries.get(session_id) {
                            apply_session_summary(pane, summary);
                        }
                    }
                }
                let session_id = pane.session.as_ref().and_then(|session| session.id());
                // Before Agy's first statusLine report there is no snapshot,
                // but an `agy-titles` file can already name the conversation.
                let unobserved = (provider == Provider::Agy && snapshot.is_none())
                    .then(|| cache.unobserved(provider));
                let session_title = pane
                    .agy_conversation
                    .as_deref()
                    .zip(usable.or(unobserved.as_ref()))
                    .and_then(|(conversation, snapshot)| {
                        agy_session_title(cache, snapshot, conversation)
                    })
                    .unwrap_or_default();
                tokens_for_loaded_snapshot(
                    provider,
                    snapshot.as_ref(),
                    usable,
                    now,
                    session_id,
                    row,
                )
                // No snapshot yet: the title alone, with no quota rows, or
                // its removal once the file or `/statusline` is gone.
                .or_else(|| {
                    let title_changes =
                        !session_title.is_empty() || pane.tokens.contains_key("session_title");
                    (unobserved.is_some() && title_changes).then(|| {
                        let mut values = MetadataTokens::unavailable(provider, "");
                        values.quota_error = None;
                        values
                    })
                })
                .map(|mut values| {
                    apply_metered(
                        cache.root(),
                        crate::metered::billing_dir().as_deref(),
                        provider,
                        session_id,
                        &mut values,
                        now,
                        row,
                    );
                    values.session_title = session_title;
                    PaneQuotaUpdate::Replace(Box::new(values))
                })
            } else {
                // Not one of the original four, so it is never fetched by the
                // provider list: this pane resolved to it, so this pane pays
                // for at most one debounced request.
                refresh_scoped_target(cache, &target, force);
                let snapshot = cache.load(target.billing)?;
                let usable = load_usable_snapshot(cache, target.billing)?;
                tokens_for_loaded_snapshot(
                    target.billing,
                    snapshot.as_ref(),
                    usable.as_ref(),
                    now,
                    pane.session.as_ref().and_then(|session| session.id()),
                    row,
                )
                .map(|values| PaneQuotaUpdate::Replace(Box::new(values)))
            }
        }
        Resolution::NoSubscription if plugin_quota_present(&pane.tokens) || identity.is_some() => {
            Some(PaneQuotaUpdate::Clear)
        }
        Resolution::NoSubscription => None,
        Resolution::Indeterminate if plugin_quota_present(&pane.tokens) || identity.is_some() => {
            Some(PaneQuotaUpdate::Clear)
        }
        Resolution::Indeterminate => None,
    };
    let cache = hermes.and_then(|session| session.cache);
    if quota.is_none() && (identity.is_some() || context.is_some() || cache.is_some()) {
        quota = Some(PaneQuotaUpdate::Preserve);
    }
    Ok(quota.map(|quota| PaneTokens {
        pane_id: pane.pane_id.clone(),
        quota,
        identity,
        context,
        cache,
        show_account_quota: true,
    }))
}

/// The one place a pane is recognised as a Claude Code session running a
/// DeepSeek / OpenRouter model: its session was bound by the statusLine hook
/// (`CLAUDE_BILLING_BACKEND`). Its Claude windows mean nothing there, so the
/// same three slots carry balance and spend instead (`crate::metered`).
fn apply_metered(
    state_root: &std::path::Path,
    billing_dir: Option<&std::path::Path>,
    provider: Provider,
    session_id: Option<&str>,
    values: &mut MetadataTokens,
    now: u64,
    row: RowStyle,
) {
    if provider != Provider::Claude {
        return;
    }
    let Some(session_id) = session_id else {
        return;
    };
    if let Some(backend) = crate::metered::session_backend(state_root, session_id, now) {
        crate::metered::overlay(values, backend, session_id, billing_dir, now, row);
    }
}

/// Quota for an omp pane, from omp's own usage layer.
///
/// One `omp usage --json` per debounce window, for the one provider the pane
/// is actually talking to — never a fan-out over omp's whole credential pool.
/// Without an account to attribute the numbers to, the pane shows unavailable
/// quota rather than retaining numbers from an unconfirmed account.
fn omp_quota(
    cache: &CacheStore,
    target: &BillingTarget,
    evidence: Option<&OmpEvidence>,
    now: u64,
    row: RowStyle,
    force: bool,
) -> Option<PaneQuotaUpdate> {
    let evidence = evidence?;
    omp_quota_with_refresh(cache, target, evidence, now, row, force, refresh_omp_target)
}

fn omp_quota_with_refresh(
    cache: &CacheStore,
    target: &BillingTarget,
    evidence: &OmpEvidence,
    now: u64,
    row: RowStyle,
    force: bool,
    refresh: impl FnOnce(&CacheStore, &BillingTarget, &OmpEvidence, u64) -> OmpUsage,
) -> Option<PaneQuotaUpdate> {
    let pin = evidence.account_pin.as_deref();
    let report = cache.load_omp_usage(target);
    let legacy = cache.load_target(target).ok().flatten();
    let cached = report
        .as_ref()
        .and_then(|usage| omp_provider::select_account(usage, pin))
        .map(|account| omp_provider::snapshot(target, account))
        .or_else(|| {
            if report.is_some() {
                return None;
            }
            legacy
                .as_ref()
                .filter(|snapshot| snapshot.usable_for_account(pin, None))
                .cloned()
        });
    let unavailable = || {
        Some(PaneQuotaUpdate::Replace(Box::new(
            MetadataTokens::unavailable(target.billing, "quota account is not confirmed"),
        )))
    };
    let debounced = cache
        .should_debounce_target(target, now, 60)
        .unwrap_or(false);
    if debounce_reuses_snapshot(force, debounced, cached.as_ref(), pin, None, now) {
        return cached
            .as_ref()
            .and_then(|snapshot| {
                tokens_for_provider(Some(snapshot), now, None, row)
                    .map(|values| PaneQuotaUpdate::Replace(Box::new(values)))
            })
            .or_else(unavailable);
    }
    match refresh(cache, target, evidence, now) {
        OmpUsage::Account(snapshot) => tokens_for_provider(Some(&snapshot), now, None, row)
            .map(|values| PaneQuotaUpdate::Replace(Box::new(values))),
        // omp holds an API key for this provider and no subscription account
        // at all, so any subscription numbers still on the pane belong to a
        // login that is not paying for it.
        OmpUsage::PayAsYouGo => Some(PaneQuotaUpdate::Clear),
        OmpUsage::Unavailable if cached.is_none() => Some(PaneQuotaUpdate::Replace(Box::new(
            MetadataTokens::unavailable(target.billing, "omp reported no quota data"),
        ))),
        OmpUsage::Unavailable | OmpUsage::Unknown => cached
            .as_ref()
            .and_then(|snapshot| {
                tokens_for_provider(Some(snapshot), now, None, row)
                    .map(|values| PaneQuotaUpdate::Replace(Box::new(values)))
            })
            .or_else(unavailable),
    }
}

/// What one `omp usage --json` call established about a pane's provider.
enum OmpUsage {
    Account(Box<ProviderSnapshot>),
    PayAsYouGo,
    Unavailable,
    Unknown,
}

/// Ask omp for one provider's usage, and cache the account this pane pins.
///
/// Process and parse failures remain silent and preserve the last good value.
/// A successful CLI response that explicitly lists this OAuth account under
/// `accountsWithoutUsage` is different: without an older snapshot it publishes
/// `quota_error` and omits window rows so a failed upstream quota fetch is
/// not mistaken for missing support.
fn refresh_omp_target(
    cache: &CacheStore,
    target: &BillingTarget,
    evidence: &OmpEvidence,
    now: u64,
) -> OmpUsage {
    let Ok(Some(_lease)) = cache.try_lock_target_refresh(target) else {
        return OmpUsage::Unknown;
    };
    // Marked before the call so a failing binary cannot be retried on every
    // event; the window applies to attempts, not to successes.
    if cache.mark_refresh_target(target, now).is_err() {
        return OmpUsage::Unknown;
    }
    let Ok(usage) = omp_provider::fetch(&evidence.paths, &evidence.provider_id, now) else {
        return OmpUsage::Unknown;
    };
    if cache.save_omp_usage(target, &usage).is_err() {
        return OmpUsage::Unknown;
    }
    let Some(account) = omp_provider::select_account(&usage, evidence.account_pin.as_deref())
    else {
        if omp_provider::oauth_without_usage_matches(&usage, evidence.account_pin.as_deref()) {
            return OmpUsage::Unavailable;
        }
        // Several accounts and no pin is not a coin flip either: only a
        // provider that has an API key and nothing else is proved to be
        // pay-as-you-go.
        return if usage.accounts.is_empty()
            && usage.oauth_without_usage_pins.is_empty()
            && usage.has_api_key
        {
            OmpUsage::PayAsYouGo
        } else {
            OmpUsage::Unknown
        };
    };
    let snapshot = omp_provider::snapshot(target, account);
    if cache.save_target(target, &snapshot).is_err() {
        return OmpUsage::Unknown;
    }
    OmpUsage::Account(Box::new(snapshot))
}

/// Refresh a billing target that has no 1:1 harness collector.
///
/// Failure is deliberately silent: the pane keeps the last good snapshot for
/// this same target rather than being cleared, and a missing key is a normal
/// state (the user may not have a Go subscription) rather than an error worth
/// surfacing on every event.
fn refresh_scoped_target(cache: &CacheStore, target: &BillingTarget, force: bool) {
    let now = CacheStore::now_unix();
    if should_skip_fetch(cache, target.billing, force, now, PANE_DEBOUNCE_SECONDS).unwrap_or(true) {
        return;
    }
    let Ok(Some(_lease)) = cache.try_lock_target_refresh(target) else {
        return;
    };
    let Some(paths) = OpenCodePaths::from_env() else {
        return;
    };
    let Some(key) = crate::opencode::go_key(&paths) else {
        return;
    };
    // Marked before the request so a failing endpoint cannot be retried on
    // every event; the debounce window applies to attempts, not successes.
    if cache
        .mark_refresh_account(
            target.billing,
            now,
            Some(&crate::providers::credential_id(&key)),
        )
        .is_err()
    {
        return;
    }
    if let Ok(snapshot) = opencode_go::fetch(&key) {
        let _ = cache.save(&snapshot);
    }
}

fn covers_every_collector(providers: &[Provider]) -> bool {
    Provider::ALL
        .iter()
        .all(|provider| providers.contains(provider))
}

fn panes_for_providers(panes: &[AgentPane], providers: &[Provider]) -> Vec<AgentPane> {
    panes
        .iter()
        .filter(|pane| {
            pane.harness
                .billing()
                .is_some_and(|billing| providers.contains(&billing))
        })
        .cloned()
        .collect()
}

#[derive(Debug)]
struct FetchedSnapshot {
    snapshot: ProviderSnapshot,
    preserve_context: bool,
    session_id: Option<String>,
}

impl FetchedSnapshot {
    fn direct(snapshot: ProviderSnapshot) -> Self {
        Self {
            snapshot,
            preserve_context: false,
            session_id: None,
        }
    }
}

fn refresh_selected(
    cache: &CacheStore,
    providers: &[Provider],
    force: bool,
    panes: &[AgentPane],
) -> Result<Vec<ProviderOutcome>> {
    let always_on = always_on_providers(&AgentSelection::from_args_or_env(&[]));
    let backed = pane_backed_providers(panes);
    providers
        .iter()
        .copied()
        .map(|provider| {
            let interval = debounce_seconds(provider, &always_on, &backed);
            refresh_provider(cache, provider, force, panes, interval)
        })
        .collect()
}

/// Providers some pane in the pass is billed to.
fn pane_backed_providers(panes: &[AgentPane]) -> Vec<Provider> {
    let mut backed = Vec::new();
    for pane in panes {
        let provider = match route::resolve(pane) {
            Resolution::Subscription(target) => target.original_provider(),
            _ => pane.harness.billing(),
        };
        if let Some(provider) = provider.filter(|provider| !backed.contains(provider)) {
            backed.push(provider);
        }
    }
    backed
}

/// An enabled always-on provider with no pane in the pass is refreshed only
/// every five minutes; one a pane backs keeps the pane's 60 seconds (R29).
fn debounce_seconds(provider: Provider, always_on: &[Provider], backed: &[Provider]) -> u64 {
    if always_on.contains(&provider) && !backed.contains(&provider) {
        PANELESS_DEBOUNCE_SECONDS
    } else {
        PANE_DEBOUNCE_SECONDS
    }
}

/// Always-on providers no pane backs whose 300 s window is open. Never forced.
fn paneless_due(
    cache: &CacheStore,
    always_on: &[Provider],
    backed: &[Provider],
    now: u64,
    gate: impl Fn(Provider) -> (Option<String>, Option<u64>),
) -> Result<Vec<Provider>> {
    let mut due = Vec::new();
    for provider in always_on.iter().filter(|p| !backed.contains(p)) {
        let (account, mtime) = gate(*provider);
        let skip = should_skip_fetch_within(
            cache,
            *provider,
            false,
            now,
            account.as_deref(),
            mtime,
            PANELESS_DEBOUNCE_SECONDS,
        )?;
        if !skip {
            due.push(*provider);
        }
    }
    Ok(due)
}

/// Providers the paneless pass leaves to their panes. An idle Grok pane does
/// not count: it fetches nothing, while a Grok client outside Herdr keeps
/// spending the same quota.
fn paneless_backed(panes: &[AgentPane], working: &[String]) -> Vec<Provider> {
    let mut backed = pane_backed_providers(panes);
    let working = panes
        .iter()
        .filter(|pane| working.contains(&pane.pane_id))
        .cloned()
        .collect::<Vec<_>>();
    if !pane_backed_providers(&working).contains(&Provider::Grok) {
        backed.retain(|provider| *provider != Provider::Grok);
    }
    backed
}

/// Usage outside Herdr raises no event, so only a poll can show it. A signed-in
/// Grok therefore keeps the watcher alive through idle time; the one-hour limit
/// on a failing Herdr inventory is what still stops an orphaned watcher.
fn polls_grok_while_idle(scope: &[Provider]) -> bool {
    in_watch_scope(
        always_on_providers(&AgentSelection::from_args_or_env(&[])),
        scope,
    )
    .contains(&Provider::Grok)
        && grok::auth_path().is_ok_and(|path| path.exists())
}

/// A watcher scoped to `--provider agy` must not fetch anything else.
fn in_watch_scope(always_on: Vec<Provider>, scope: &[Provider]) -> Vec<Provider> {
    if covers_every_collector(scope) {
        return always_on;
    }
    always_on
        .into_iter()
        .filter(|p| scope.contains(p))
        .collect()
}

/// Refresh the enabled always-on providers that have no pane in this pass, so
/// the workspace rows do not go stale. Reads no pane; a failed fetch still
/// counts as the attempt (marked before the fetch) and keeps the last snapshot.
/// Returns whether anything was due, so a caller knows there is news to publish.
fn refresh_paneless(
    cache: &CacheStore,
    panes: &[AgentPane],
    scope: &[Provider],
    working: &[String],
) -> bool {
    let always_on = in_watch_scope(
        always_on_providers(&AgentSelection::from_args_or_env(&[])),
        scope,
    );
    let backed = paneless_backed(panes, working);
    let now = CacheStore::now_unix();
    let Ok(due) = paneless_due(cache, &always_on, &backed, now, current_account_gate) else {
        return false;
    };
    let _ = refresh_selected(cache, &due, false, panes);
    !due.is_empty()
}

fn refresh_provider(
    cache: &CacheStore,
    provider: Provider,
    force: bool,
    panes: &[AgentPane],
    interval: u64,
) -> Result<ProviderOutcome> {
    let now = CacheStore::now_unix();
    if should_skip_fetch(cache, provider, force, now, interval)? {
        return Ok(ProviderOutcome {
            provider,
            available: load_usable_snapshot(cache, provider)?.is_some(),
            from_cache: true,
            error: None,
        });
    }
    let Some(_lease) = cache.try_lock_provider_refresh(provider)? else {
        return Ok(ProviderOutcome {
            provider,
            available: load_usable_snapshot(cache, provider)?.is_some(),
            from_cache: true,
            error: Some("refresh already in progress".to_string()),
        });
    };

    let session_ids = panes
        .iter()
        .filter(|pane| pane.harness.billing() == Some(provider))
        .filter_map(|pane| {
            pane.session
                .as_ref()
                .and_then(|session| session.id())
                .map(str::to_string)
        })
        .collect::<Vec<_>>();
    let (account_id, _) = current_account_gate(provider);
    cache.mark_refresh_account(provider, now, account_id.as_deref())?;
    let fetched = match provider {
        Provider::Codex => codex::fetch_for_sessions(&session_ids).map(FetchedSnapshot::direct),
        Provider::Grok => {
            let cwds = panes
                .iter()
                .filter(|pane| pane.harness == Harness::Grok)
                .filter_map(|pane| {
                    let session_id = pane.session.as_ref()?.id()?.to_string();
                    (!pane.cwd.is_empty()).then(|| (session_id, pane.cwd.clone()))
                })
                .collect::<Vec<_>>();
            grok::fetch_for_sessions_with_cwds(&session_ids, &cwds).map(FetchedSnapshot::direct)
        }
        Provider::Devin => devin::fetch_for_sessions(&session_ids).map(FetchedSnapshot::direct),
        Provider::Muse => muse::fetch_for_sessions(&session_ids).map(FetchedSnapshot::direct),
        Provider::Cursor => cursor::fetch_for_sessions(&session_ids).map(FetchedSnapshot::direct),
        Provider::Claude => {
            let statusline = load_statusline_snapshot(cache, provider);
            let previous = cache.load(provider).ok().flatten();
            let carried = statusline
                .as_ref()
                .ok()
                .and_then(|fetched| fetched.session_id.as_deref())
                .and_then(|session| {
                    previous
                        .as_ref()
                        .map(|snapshot| snapshot.windows_for_session(Some(session)))
                })
                .map(<[UsageWindow]>::to_vec);
            overlay_claude_windows(
                crate::providers::claude_api::fetch(now),
                statusline,
                carried.as_deref(),
                now,
            )
        }
        Provider::Agy => load_statusline_snapshot(cache, provider),
        // OpenCode Go is fetched for a resolved pane, never through the
        // provider list; see `fetch_opencode_go`.
        Provider::OpenCodeGo | Provider::Omp | Provider::Hermes => Err(anyhow::anyhow!(
            "scoped providers are refreshed per resolved pane, not through --provider"
        )),
    };
    match fetched {
        Ok(fetched) => {
            let FetchedSnapshot {
                mut snapshot,
                preserve_context,
                session_id,
            } = fetched;
            if preserve_context {
                cache.save_preserving_context_for_session(snapshot, session_id.as_deref())?;
            } else if matches!(
                provider,
                Provider::Codex
                    | Provider::Grok
                    | Provider::Devin
                    | Provider::Muse
                    | Provider::Cursor
            ) {
                let (_, mtime) = current_account_gate(provider);
                cache.save_preserving_diagnostics_for_sessions(
                    &mut snapshot,
                    &session_ids,
                    mtime,
                )?;
            } else {
                cache.save(&snapshot)?;
            }
            Ok(ProviderOutcome {
                provider,
                available: true,
                from_cache: false,
                error: None,
            })
        }
        Err(error) => {
            if provider == Provider::Grok {
                mark_refresh_failure(cache, provider, grok::failure_kind(&error))?;
            }
            Ok(ProviderOutcome {
                provider,
                available: load_usable_snapshot(cache, provider)?
                    .is_some_and(|snapshot| !snapshot.windows.is_empty()),
                from_cache: true,
                error: Some(error.to_string()),
            })
        }
    }
}

/// Keep the last reading but stop showing it as current. A reading the current
/// login cannot use (or none at all) gives way to a windowless snapshot of that
/// login, because the row is drawn only from a usable snapshot and a silent
/// failure would drop it. No reading and no auth file means Grok was never
/// signed in here, so no row appears. The next successful fetch replaces it.
fn mark_refresh_failure(
    cache: &CacheStore,
    provider: Provider,
    failure: RefreshFailure,
) -> Result<()> {
    let (account, mtime) = current_account_gate(provider);
    let previous = cache.load(provider)?;
    if previous.is_none() && account.is_none() && mtime.is_none() {
        return Ok(());
    }
    let mut snapshot = previous
        .filter(|snapshot| snapshot.usable_for_account(account.as_deref(), mtime))
        .unwrap_or_else(|| {
            ProviderSnapshot::new(provider, Vec::new(), CacheStore::now_unix())
                .with_account_id(account)
        });
    if snapshot.refresh_failure != Some(failure) {
        snapshot.refresh_failure = Some(failure);
        cache.save(&snapshot)?;
    }
    Ok(())
}

/// Debounce for a provider some pane in the pass is billed to.
const PANE_DEBOUNCE_SECONDS: u64 = 60;
/// Debounce for an enabled always-on provider no pane backs (R29).
const PANELESS_DEBOUNCE_SECONDS: u64 = 300;

fn should_skip_fetch(
    cache: &CacheStore,
    provider: Provider,
    force: bool,
    now_unix: u64,
    interval: u64,
) -> Result<bool> {
    let (account, mtime) = current_account_gate(provider);
    should_skip_fetch_within(
        cache,
        provider,
        force,
        now_unix,
        account.as_deref(),
        mtime,
        interval,
    )
}

#[cfg(test)]
fn should_skip_fetch_for_account(
    cache: &CacheStore,
    provider: Provider,
    force: bool,
    now_unix: u64,
    account: Option<&str>,
    mtime: Option<u64>,
) -> Result<bool> {
    should_skip_fetch_within(
        cache,
        provider,
        force,
        now_unix,
        account,
        mtime,
        PANE_DEBOUNCE_SECONDS,
    )
}

fn should_skip_fetch_within(
    cache: &CacheStore,
    provider: Provider,
    force: bool,
    now_unix: u64,
    account: Option<&str>,
    mtime: Option<u64>,
    interval: u64,
) -> Result<bool> {
    // Agy's fetch only reads the hook's local mailbox; never hold back what
    // the hook wrote since the last attempt (a first title, a new quota).
    if provider == Provider::Agy && cache.statusline_newer_than_refresh(provider) {
        return Ok(false);
    }
    let snapshot = cache.load(provider)?;
    let debounced = cache.should_debounce(provider, now_unix, interval)?;
    // A pane-less provider is held to one attempt per interval even when its
    // old windows have lapsed: a provider that keeps failing keeps its old
    // snapshot, and the expired-window bypass would refetch it every tick.
    // The pane path (60 s) keeps the bypass.
    if !force
        && debounced
        && interval > PANE_DEBOUNCE_SECONDS
        && cache
            .last_refresh_account(provider)
            .is_some_and(|attempted| attempted.as_deref() == account)
    {
        return Ok(true);
    }
    if !debounce_reuses_snapshot(
        force,
        debounced,
        snapshot.as_ref(),
        account,
        mtime,
        now_unix,
    ) {
        return Ok(false);
    }
    if let Some(attempted) = cache.last_refresh_account(provider) {
        return Ok(attempted.as_deref() == account);
    }
    if snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.usable_for_account(account, mtime))
    {
        return Ok(true);
    }
    // No snapshot at all: keep debounce so missing credentials do not hammer
    // the provider. A snapshot for another account must not debounce — fetch
    // the signed-in identity now.
    Ok(snapshot.is_none())
}

/// Debounce may reuse a cached snapshot unless that same account's windows
/// have already reset. Shared by the list collectors and omp so a lapsed 5h
/// or weekly window is one policy, not two.
fn debounce_reuses_snapshot(
    force: bool,
    debounced: bool,
    snapshot: Option<&ProviderSnapshot>,
    account: Option<&str>,
    mtime: Option<u64>,
    now_unix: u64,
) -> bool {
    !force
        && debounced
        && !snapshot.is_some_and(|snapshot| {
            snapshot.usable_for_account(account, mtime) && snapshot.has_expired_quota(now_unix)
        })
}

fn load_usable_snapshot(
    cache: &CacheStore,
    provider: Provider,
) -> Result<Option<ProviderSnapshot>> {
    let Some(snapshot) = cache.load(provider)? else {
        return Ok(None);
    };
    let (account_id, mtime) = current_account_gate(provider);
    Ok(snapshot
        .usable_for_account(account_id.as_deref(), mtime)
        .then_some(snapshot))
}

fn current_account_gate(provider: Provider) -> (Option<String>, Option<u64>) {
    match provider {
        Provider::Grok => {
            let path = grok::auth_path().ok();
            let account_id = path
                .as_ref()
                .and_then(|path| grok::read_credentials(path).ok())
                .map(|credentials| credentials.account_id());
            let mtime = path.as_ref().and_then(|path| grok::auth_mtime_unix(path));
            (account_id, mtime)
        }
        Provider::Codex => (codex::current_account_id(), codex::auth_mtime_unix()),
        Provider::Devin => (devin::current_account_id(), devin::auth_mtime_unix()),
        Provider::Muse => (muse::current_account_id(), muse::auth_mtime_unix()),
        Provider::Cursor => (cursor::current_account_id(), cursor::auth_mtime_unix()),
        Provider::OpenCodeGo => (
            OpenCodePaths::from_env()
                .and_then(|paths| crate::opencode::go_key(&paths))
                .map(|key| crate::providers::credential_id(&key)),
            None,
        ),
        Provider::Claude | Provider::Agy | Provider::Omp | Provider::Hermes => (None, None),
    }
}

fn load_statusline_snapshot(cache: &CacheStore, provider: Provider) -> Result<FetchedSnapshot> {
    let observation = cache
        .load_statusline_observation(provider)?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{} usage is collected by the statusLine hook",
                provider.source()
            )
        })?;
    let mut snapshot = observation.snapshot;
    let value = observation.payload;
    if !snapshot.session_quota_only {
        // Migrate from the original raw observation, not legacy windows
        // merged across a profile. No credential or session reset is needed.
        snapshot = match provider {
            Provider::Claude => {
                crate::providers::claude::parse_statusline(&value, snapshot.fetched_at_unix)?
            }
            Provider::Agy => {
                crate::providers::agy::parse_statusline(&value, snapshot.fetched_at_unix)?
            }
            _ => snapshot,
        };
    } else if provider == Provider::Agy {
        // Reparse new bucket support without borrowing another session's quota or age.
        snapshot.windows =
            crate::providers::agy::parse_statusline(&value, snapshot.fetched_at_unix)?.windows;
    }
    let previous_cache = cache
        .load(provider)
        .ok()
        .flatten()
        .and_then(|snapshot| snapshot.context)
        .and_then(|context| context.cache);
    enrich_cache_session(&mut snapshot, &value, previous_cache.as_ref());
    if provider == Provider::Claude {
        crate::providers::claude::apply_prompt_cache(
            &mut snapshot.context,
            value
                .get("prompt_cache")
                .or_else(|| value.get("promptCache")),
        );
    }
    let session_id = value
        .get("session_id")
        .or_else(|| value.get("sessionId"))
        .or_else(|| value.get("conversation_id"))
        .or_else(|| value.get("conversationId"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    if provider == Provider::Agy {
        if let Some(session_id) = session_id.as_ref() {
            snapshot
                .session_windows
                .insert(session_id.clone(), snapshot.windows.clone());
        }
    }
    Ok(FetchedSnapshot {
        snapshot,
        preserve_context: true,
        session_id,
    })
}

/// Claude quota is pollable without a turn; context, cache, model and topic are
/// per session and only the statusLine has them. Take the windows from the
/// endpoint and keep everything else the session already reported.
///
/// The merged reading stays `session_quota_only`, exactly like the statusLine
/// one it replaces: Claude has no account gate, and a snapshot that claims to
/// be account-wide without an `account_id` is rejected by
/// [`ProviderSnapshot::usable_for_account`]. What the endpoint does add is
/// `account_windows`, which holds the subscription's own allowance rather than
/// one conversation's observation of it. Every Claude pane then renders it,
/// instead of each pane showing whatever its own last turn happened to
/// observe — or nothing at all, which is what a pane that has never taken a
/// turn had to show.
///
/// With no endpoint we degrade to exactly the behaviour that shipped before
/// this collector existed: nothing account-wide is published, `cache.rs` stops
/// carrying the previous reading once one of its windows lapses, and each
/// session falls back to its own last statusLine reading. With no statusLine
/// observation there is no
/// session to attach context, cache or model to, but the windows still stand on
/// their own, so a pane can render quota before the hook has ever run.
///
/// `carried` is what the cache last held for the session the statusLine names.
/// When the endpoint fails (a 429 is the common case) the statusLine reading
/// would otherwise replace that session's windows wholesale and the scoped row
/// would flap off until the next successful fetch. The scoped window only ever
/// comes from the endpoint, so it is carried over; 5h and 7d come from the
/// statusLine, which may well be fresher.
///
/// A carried window must still name a future reset. Without that guard the
/// carry perpetuates itself — `merge_session_windows` writes it back into the
/// session, so the next failure reads the same one out again — and a
/// permanently failing fetch (a revoked token, not a 429) would freeze the row
/// at a stale percentage forever. This is the same rule
/// `merge_omitted_window_list` applies when it restores an omitted 5h or 7d.
fn overlay_claude_windows(
    api: Result<ProviderSnapshot>,
    statusline: Result<FetchedSnapshot>,
    carried: Option<&[UsageWindow]>,
    now_unix: u64,
) -> Result<FetchedSnapshot> {
    match (api, statusline) {
        (Ok(api), Ok(mut fetched)) => {
            fetched.snapshot.windows = api.windows.clone();
            fetched.snapshot.account_windows = api.windows;
            Ok(fetched)
        }
        // No statusLine observation means no session to attach context, cache,
        // model or topic to, but the windows are the account's and every pane
        // can render them. It must still not be a `direct` save: that is a raw
        // overwrite of the Claude cache file, and it would drop every other
        // session's context, model, prompt-cache and window diagnostics.
        (Ok(api), Err(_)) => Ok(FetchedSnapshot {
            snapshot: {
                let windows = api.windows.clone();
                api.session_local().with_account_windows(windows)
            },
            preserve_context: true,
            session_id: None,
        }),
        (Err(_), Ok(mut fetched)) => {
            let scoped = carried
                .into_iter()
                .flatten()
                .filter(|window| window.kind == WindowKind::WeeklyScoped)
                .filter(|window| window.has_future_reset(now_unix))
                .cloned()
                .collect::<Vec<_>>();
            if !fetched
                .snapshot
                .windows
                .iter()
                .any(|window| window.kind == WindowKind::WeeklyScoped)
            {
                fetched.snapshot.windows.extend(scoped);
            }
            Ok(fetched)
        }
        (Err(_), Err(error)) => Err(error),
    }
}

fn publish_resolved(
    cache: &CacheStore,
    panes: &mut [AgentPane],
    topic_pane: Option<&str>,
    force: bool,
    allow_icon_while_scrolled: bool,
) -> Result<()> {
    apply_icon_attention(panes, cache, None, false, false)?;
    if let Some(pane) =
        topic_pane.and_then(|pane_id| panes.iter_mut().find(|pane| pane.pane_id == pane_id))
    {
        refresh_pane_topic(pane);
    }
    let mut tokens = Vec::new();
    let now = CacheStore::now_unix();
    let row = publish_row(cache);
    let mut refreshed_targets = Vec::new();
    for pane in panes.iter_mut() {
        let resolved = route::resolve_with_identity(pane);
        let force_target = if let Resolution::Subscription(target) = &resolved.resolution {
            let first = !refreshed_targets.contains(target);
            refreshed_targets.push(*target);
            force && first
        } else {
            false
        };
        tokens.push(
            resolved_pane_tokens(cache, pane, resolved, now, row, force_target)?.unwrap_or(
                PaneTokens {
                    pane_id: pane.pane_id.clone(),
                    quota: PaneQuotaUpdate::Preserve,
                    identity: None,
                    context: None,
                    cache: None,
                    show_account_quota: true,
                },
            ),
        );
    }
    notify_low_quota(cache, &tokens);
    let always_on = always_on_providers(&AgentSelection::from_args_or_env(&[]));
    // Every always-on family, not only the ones this pass's panes bill to.
    let workspace = desired_workspace_summary(cache, &always_on, now, row);
    drop_workspace_accounts(&mut tokens, &workspace);
    let mut publish_panes = panes.to_vec();
    sync_vendor_row_siblings(&mut tokens, &mut publish_panes);
    let sequence = CacheStore::now_millis();
    if allow_icon_while_scrolled {
        publish_pane_tokens_with_scrolled_icons(&publish_panes, &tokens, sequence, row, &workspace)
    } else {
        publish_pane_tokens(&publish_panes, &tokens, sequence, row, &workspace)
    }
}

/// Overlay this pass's fresher focus/status onto the full agent list so an
/// event that names one pane still sees same-space siblings.
fn panes_for_vendor_rows(live: &[AgentPane]) -> Vec<AgentPane> {
    let Ok(mut inventory) = list_agent_panes() else {
        return live.to_vec();
    };
    if inventory.is_empty() {
        return live.to_vec();
    }
    for pane in live {
        if let Some(existing) = inventory
            .iter_mut()
            .find(|existing| existing.pane_id == pane.pane_id)
        {
            *existing = pane.clone();
        } else {
            inventory.push(pane.clone());
        }
    }
    inventory
}

/// Mark the current pass, then republish same-Space extras whose account
/// windows still disagree with the representative. An event that only names
/// one Grok would otherwise leave a sibling showing duplicate 5h/7d/30d.
fn sync_vendor_row_siblings(tokens: &mut Vec<PaneTokens>, panes: &mut Vec<AgentPane>) {
    let inventory = panes_for_vendor_rows(panes);
    mark_one_quota_row_per_vendor(tokens, &inventory);
    for extra in vendor_row_sync_extras(tokens, &inventory) {
        if let Some(pane) = inventory
            .iter()
            .find(|pane| pane.pane_id == extra.pane_id)
            .cloned()
        {
            panes.push(pane);
            tokens.push(extra);
        }
    }
}

fn vendor_row_sync_extras(tokens: &[PaneTokens], inventory: &[AgentPane]) -> Vec<PaneTokens> {
    let published = tokens
        .iter()
        .map(|token| token.pane_id.as_str())
        .collect::<BTreeSet<_>>();
    let live_groups = tokens
        .iter()
        .filter_map(|token| {
            inventory
                .iter()
                .find(|pane| pane.pane_id == token.pane_id)
                .filter(|pane| crate::herdr::shares_login_quota(pane.harness))
                .map(crate::herdr::nest_group_key)
        })
        .collect::<BTreeSet<_>>();
    inventory
        .iter()
        .filter(|pane| {
            !published.contains(pane.pane_id.as_str())
                && crate::herdr::shares_login_quota(pane.harness)
                && live_groups.contains(&crate::herdr::nest_group_key(pane))
        })
        .filter_map(|pane| {
            let should_show = representative_pane_id(pane, inventory) == pane.pane_id;
            pane_needs_vendor_restyle(pane, inventory, should_show).then(|| PaneTokens {
                pane_id: pane.pane_id.clone(),
                quota: PaneQuotaUpdate::Preserve,
                identity: None,
                context: None,
                cache: None,
                show_account_quota: should_show,
            })
        })
        .collect()
}

/// Herdr's per-workspace token cap (R30).
const MAX_WORKSPACE_TOKENS: usize = 32;

/// Billing providers of the enabled harnesses whose quota needs no pane
/// (R27), in footer order. Their rows live on workspaces, not panes.
fn always_on_providers(enabled: &[Harness]) -> Vec<Provider> {
    AccountFamily::IDS
        .into_iter()
        .filter_map(|id| {
            enabled
                .iter()
                .filter_map(|harness| harness.billing())
                .find(|provider| AccountFamily::for_provider(*provider).id == id)
        })
        .collect()
}

/// Whether this pass's workspace map carries the pane's footer family, or
/// carries the Hermes badge on the row that shows the same billing account.
fn on_workspace(values: &MetadataTokens, workspace: &BTreeMap<String, String>) -> bool {
    values.account.as_ref().is_some_and(|account| {
        workspace.contains_key(&format!("quota_acct_{}_icon", account.family.id))
            || account.same_account_as.is_some_and(|id| {
                // `_hermes` on a one-row format, `_hermes_l<line>` in lines
                // mode; no such token is published without the badge.
                let badge = format!("quota_acct_{id}_hermes");
                workspace.keys().any(|name| name.starts_with(&badge))
            })
    })
}

/// A pane gives up its footer row only once a workspace carries that family,
/// so a family is never invisible and never duplicated. Metered `ds`/`or`,
/// Hermes, OpenCode Go and omp are never on a workspace (R28), and an
/// always-on family without account-level windows (Claude with only a
/// statusLine reading) stays on its panes. A Hermes pane gives up its row
/// when the workspace row of the account its session is proven to bill
/// carries the Hermes badge instead. The name diff clears old copies.
fn drop_workspace_accounts(tokens: &mut [PaneTokens], workspace: &BTreeMap<String, String>) {
    for pane in tokens {
        if let PaneQuotaUpdate::Replace(values) = &mut pane.quota {
            if on_workspace(values, workspace) {
                values.account = None;
            }
        }
    }
}

/// The footer rows every workspace carries, from each always-on provider's
/// usable cached snapshot. Reads no pane and fetches nothing; summary `off`
/// yields an empty map, which clears the workspace rows (R31).
fn desired_workspace_summary(
    cache: &CacheStore,
    always_on: &[Provider],
    now: u64,
    row: RowStyle,
) -> BTreeMap<String, String> {
    if !row.summary.is_on() {
        return BTreeMap::new();
    }
    let snapshots = always_on
        .iter()
        .filter_map(|provider| load_usable_snapshot(cache, *provider).ok().flatten())
        .collect::<Vec<_>>();
    let hermes = hermes_sessions_by_provider(cache, &snapshots, now);
    workspace_summary(&snapshots, now, row, &hermes)
}

/// How many live Hermes sessions are proven to bill each footer row's
/// account (`AccountFamily::HERMES_BADGED`). Codex: the principal stamp a
/// session's own process published equals the stamp of the Codex login the
/// row's snapshot belongs to. Claude: the session's key was seen to be the
/// token in the credentials file the Claude row reads. Grok: the xAI
/// principal stamp of an `xai-oauth` session equals the stamp of the Grok CLI
/// login the row's snapshot belongs to. Nothing is counted while Hermes is
/// not an enabled agent.
fn hermes_sessions_by_provider(
    cache: &CacheStore,
    snapshots: &[ProviderSnapshot],
    now: u64,
) -> Vec<(Provider, usize)> {
    if !AgentSelection::from_args_or_env(&[]).contains(&Harness::Hermes) {
        return Vec::new();
    }
    let mut rows = Vec::new();
    if snapshots
        .iter()
        .any(|snapshot| snapshot.provider == Provider::Codex)
    {
        let login = codex::current_login_principal();
        rows.extend(hermes_sessions_on_rows(snapshots, login.as_ref(), || {
            crate::providers::hermes::live_principals(cache.root(), now)
        }));
    }
    rows.extend(claude_sessions_on_row(
        snapshots,
        claude_row_file_stamp,
        || crate::providers::hermes::live_claude_credentials(cache.root(), now),
    ));
    if snapshots
        .iter()
        .any(|snapshot| snapshot.provider == Provider::Grok)
    {
        rows.extend(grok_sessions_on_row(
            snapshots,
            grok::current_login_principal().as_ref(),
            || crate::providers::hermes::live_xai_principals(cache.root(), now),
        ));
    }
    rows
}

/// The Grok row's Hermes sessions: live `xai-oauth` sessions whose token
/// names the xAI team and principal of the Grok CLI login this row's snapshot
/// belongs to. A snapshot of another login, or a login whose token names no
/// principal, proves nothing.
fn grok_sessions_on_row(
    snapshots: &[ProviderSnapshot],
    login: Option<&grok::LoginPrincipal>,
    live_xai_principals: impl FnOnce() -> Vec<String>,
) -> Option<(Provider, usize)> {
    let login = login?;
    snapshots.iter().find(|snapshot| {
        snapshot.provider == Provider::Grok
            && snapshot.account_id.as_deref() == Some(login.account_id.as_str())
    })?;
    let sessions = live_xai_principals()
        .iter()
        .filter(|stamp| **stamp == login.stamp)
        .count();
    (sessions > 0).then_some((Provider::Grok, sessions))
}

/// The stamp of the credentials file the Claude row's account windows are
/// fetched with (`claude_api::credentials_path`, resolved). `None` when
/// there is no such file.
fn claude_row_file_stamp() -> Option<String> {
    let path = crate::providers::claude_api::credentials_path().ok()?;
    let resolved = std::fs::canonicalize(path).ok()?;
    crate::providers::hermes::claude_credentials_stamp(&resolved)
}

/// The Claude row's Hermes sessions: live Anthropic sessions whose key was
/// seen in the file this row reads. Only a row with account windows (the
/// endpoint reading that file's token returned) is that file's row; the
/// file is resolved and the mailbox scanned only for such a row.
fn claude_sessions_on_row(
    snapshots: &[ProviderSnapshot],
    file_stamp: impl FnOnce() -> Option<String>,
    live_claude_credentials: impl FnOnce() -> Vec<String>,
) -> Option<(Provider, usize)> {
    snapshots
        .iter()
        .find(|snapshot| snapshot.provider == Provider::Claude)
        .filter(|snapshot| !snapshot.account_windows.is_empty())?;
    let file = file_stamp()?;
    let sessions = live_claude_credentials()
        .iter()
        .filter(|stamp| **stamp == file)
        .count();
    (sessions > 0).then_some((Provider::Claude, sessions))
}

/// [`hermes_sessions_by_provider`] once Hermes is known to be enabled. The
/// mailbox is scanned only when a row has a principal to compare with.
fn hermes_sessions_on_rows(
    snapshots: &[ProviderSnapshot],
    login: Option<&codex::LoginPrincipal>,
    live_principals: impl FnOnce() -> Vec<String>,
) -> Vec<(Provider, usize)> {
    let Some(codex) = snapshots
        .iter()
        .find(|snapshot| snapshot.provider == Provider::Codex)
        .and_then(|snapshot| codex_row_stamp(snapshot, login))
    else {
        return Vec::new();
    };
    let sessions = live_principals()
        .iter()
        .filter(|principal| **principal == codex)
        .count();
    if sessions == 0 {
        return Vec::new();
    }
    vec![(Provider::Codex, sessions)]
}

/// The principal stamp of the Codex row: the current Codex login's, but only
/// when the Codex snapshot is stamped with that login's account. An
/// unstamped snapshot, a snapshot of another account, or a login whose token
/// names no principal proves nothing.
fn codex_row_stamp(
    snapshot: &ProviderSnapshot,
    login: Option<&codex::LoginPrincipal>,
) -> Option<String> {
    let login = login?;
    (snapshot.provider == Provider::Codex
        && snapshot.account_id.as_deref() == Some(login.account_id.as_str()))
    .then(|| login.stamp.clone())
}

/// Rendered by the same path a pane used, account-level windows only. Whole
/// families past the 32-key budget are dropped from the end (R30). A row in
/// `hermes` carries the Hermes badge for that many sessions.
fn workspace_summary(
    snapshots: &[ProviderSnapshot],
    now: u64,
    row: RowStyle,
    hermes: &[(Provider, usize)],
) -> BTreeMap<String, String> {
    let mut summary = BTreeMap::new();
    for (index, snapshot) in snapshots.iter().enumerate() {
        let mut values = MetadataTokens::from_snapshot_for_pane_with_row(snapshot, now, None, row);
        let sessions = hermes
            .iter()
            .find(|(provider, _)| *provider == snapshot.provider)
            .map(|(_, sessions)| *sessions);
        if let Some(account) = sessions.and_then(|sessions| {
            crate::presentation::hermes_badged_account(snapshot, now, row, sessions)
        }) {
            values.account = Some(account);
        }
        let family = crate::herdr::desired_summary_tokens(&values);
        let added = family
            .keys()
            .filter(|name| !summary.contains_key(*name))
            .count();
        if summary.len() + added > MAX_WORKSPACE_TOKENS {
            let dropped = snapshots[index..]
                .iter()
                .map(|snapshot| AccountFamily::for_provider(snapshot.provider).id)
                .collect::<Vec<_>>();
            eprintln!(
                "herdr-agent-quota: footer over {MAX_WORKSPACE_TOKENS} workspace tokens; dropped {}",
                dropped.join(", ")
            );
            break;
        }
        summary.extend(family);
    }
    summary
}

/// Keep account quota on one pane per login-scoped vendor *in each Space*.
/// Two Grok tabs in the same project collapse; a Grok in another Space stays.
fn mark_one_quota_row_per_vendor(tokens: &mut [PaneTokens], panes: &[AgentPane]) {
    for token in tokens.iter_mut() {
        let Some(pane) = panes.iter().find(|pane| pane.pane_id == token.pane_id) else {
            continue;
        };
        if !crate::herdr::shares_login_quota(pane.harness) {
            continue;
        }
        let representative = representative_pane_id(pane, panes);
        if token.pane_id != representative {
            token.show_account_quota = false;
        }
    }
}

fn pane_has_account_windows(pane: &AgentPane) -> bool {
    pane.tokens.keys().any(|name| {
        name.starts_with("quota_5h_")
            || name.starts_with("quota_week_")
            || name.starts_with("quota_month_")
            || name.starts_with("quota_share_")
    })
}

fn pane_has_share_windows(pane: &AgentPane) -> bool {
    pane.tokens
        .keys()
        .any(|name| name.starts_with("quota_share_"))
}

fn pane_has_brand_identity(pane: &AgentPane) -> bool {
    pane.tokens.keys().any(|name| {
        matches!(
            name.as_str(),
            "quota_icon"
                | "quota_icon_working"
                | "quota_icon_done"
                | "quota_provider"
                | "quota_provider_model"
        )
    })
}

fn group_is_nested(pane: &AgentPane, inventory: &[AgentPane]) -> bool {
    let key = crate::herdr::nest_group_key(pane);
    inventory
        .iter()
        .filter(|candidate| crate::herdr::nest_group_key(candidate) == key)
        .count()
        >= 2
}

/// True when this unpublished sibling's tokens would render the wrong vendor
/// role. A second Cursor in a Space must restyle the existing Flat
/// representative into a nested head even if it already has 5h/7d/30d.
fn pane_needs_vendor_restyle(pane: &AgentPane, inventory: &[AgentPane], should_show: bool) -> bool {
    let has_windows = pane_has_account_windows(pane);
    if should_show != has_windows {
        return true;
    }
    let nested = group_is_nested(pane, inventory);
    if nested && should_show && !pane_has_share_windows(pane) {
        return true;
    }
    if nested && !should_show && pane_has_brand_identity(pane) {
        return true;
    }
    if !nested && (pane_has_share_windows(pane) || !pane_has_brand_identity(pane)) {
        return plugin_quota_present(&pane.tokens);
    }
    false
}

fn representative_pane_id(current: &AgentPane, panes: &[AgentPane]) -> String {
    let key = crate::herdr::nest_group_key(current);
    panes
        .iter()
        .filter(|pane| crate::herdr::nest_group_key(pane) == key)
        .map(|pane| pane.pane_id.as_str())
        .min()
        .unwrap_or(current.pane_id.as_str())
        .to_string()
}

/// The lowest headroom each provider is showing in this pass.
///
/// Keyed by the provider's display name because that is both what a pane
/// reports and what a notification has to say. Several panes on one provider
/// collapse to one entry, so three Claude panes are one warning.
fn lowest_headroom_by_provider(tokens: &[PaneTokens]) -> BTreeMap<String, u8> {
    let mut lowest = BTreeMap::new();
    for pane in tokens {
        let PaneQuotaUpdate::Replace(values) = &pane.quota else {
            continue;
        };
        let Some(headroom) = values.quota_headroom else {
            continue;
        };
        lowest
            .entry(values.quota_provider.clone())
            .and_modify(|current: &mut u8| *current = (*current).min(headroom))
            .or_insert(headroom);
    }
    lowest
}

/// Warn once per provider that has fallen to the alert threshold.
///
/// A provider stays quiet for as long as it stays low, and is re-armed only by
/// recovering above the threshold — a quota that resets and is spent again
/// warns again. Providers with no pane in this pass keep whatever state they
/// had, so closing and reopening a pane is not a way to be warned twice.
fn notify_low_quota(cache: &CacheStore, tokens: &[PaneTokens]) {
    let alert = cache.low_quota_alert().unwrap_or_default();
    if alert.is_off() {
        return;
    }
    let lowest = lowest_headroom_by_provider(tokens);
    let previous = cache.low_quota_alerted();
    let (warn, alerted) = low_quota_transitions(alert, &lowest, &previous);
    for provider in &warn {
        let headroom = lowest.get(provider).copied().unwrap_or_default();
        let _ = crate::herdr::notify(
            &format!("{provider} quota is low"),
            &format!("{headroom}% left in the window closest to its limit."),
        );
    }
    // Publishing happens on every event path. Rewriting an unchanged set every
    // time would be disk churn for nothing.
    if alerted != previous {
        let _ = cache.set_low_quota_alerted(&alerted);
    }
}

/// Which providers to warn about now, and the state to remember afterwards.
///
/// Split out from the notification itself so the rule can be tested without a
/// cache or a Herdr: a provider is warned about on the way down and not again
/// until it has been seen above the threshold.
fn low_quota_transitions(
    alert: LowQuotaAlert,
    lowest: &BTreeMap<String, u8>,
    previous: &[String],
) -> (Vec<String>, Vec<String>) {
    // A provider with no pane in this pass keeps the state it had. Otherwise
    // closing a pane would re-arm the warning and reopening it would repeat.
    let mut alerted: Vec<String> = previous
        .iter()
        .filter(|provider| !lowest.contains_key(*provider))
        .cloned()
        .collect();
    let mut warn = Vec::new();
    for (provider, headroom) in lowest {
        if !alert.triggers(*headroom) {
            continue;
        }
        alerted.push(provider.clone());
        if !previous.contains(provider) {
            warn.push(provider.clone());
        }
    }
    alerted.sort();
    alerted.dedup();
    (warn, alerted)
}

fn event_json() -> Option<Value> {
    let input = std::env::var("HERDR_PLUGIN_EVENT_JSON").ok()?;
    serde_json::from_str(&input).ok()
}

fn find_status(value: &Value) -> Option<&str> {
    find_field(value, &["agent_status", "agentStatus", "status", "state"])
}

fn is_working_status(status: &str) -> bool {
    status.eq_ignore_ascii_case("working")
}

/// Linux names a running binary that was replaced on disk `<path> (deleted)`.
/// The new build sits at `<path>`; checking the suffixed name finds nothing,
/// so a watcher started before a rebuild would never restart.
fn live_exe_path(path: PathBuf) -> PathBuf {
    match path
        .to_str()
        .and_then(|text| text.strip_suffix(" (deleted)"))
    {
        Some(live) => PathBuf::from(live),
        None => path,
    }
}

fn current_exe_modified() -> Option<SystemTime> {
    std::env::current_exe()
        .ok()
        .map(live_exe_path)
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok())
}

fn watch_binary_is_newer(started: SystemTime, modified: Option<SystemTime>) -> bool {
    modified.is_some_and(|mtime| mtime > started)
}

fn reexec_watch(server: Option<&WatchHerdrEnvironment>, interval_seconds: u64) -> Result<()> {
    let executable = live_exe_path(std::env::current_exe().context("resolve plugin executable")?);
    let mut command = Command::new(executable);
    command.args([
        "watch",
        "--provider",
        "all",
        "--interval-seconds",
        &interval_seconds.to_string(),
    ]);
    if let Some(server) = server {
        for (name, value) in [
            ("HERDR_BIN_PATH", &server.binary),
            ("HERDR_SOCKET_PATH", &server.socket),
        ] {
            if let Some(value) = value {
                command.env(name, value);
            } else {
                command.env_remove(name);
            }
        }
    }
    #[cfg(unix)]
    {
        let error = command.exec();
        anyhow::bail!("re-exec active-turn quota watcher: {error}");
    }
    #[cfg(not(unix))]
    {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("restart active-turn quota watcher")?;
        Ok(())
    }
}

/// A detached watcher has no terminal. Its stderr goes to `watch.log` in the
/// state directory, so a failure such as a missing Herdr CLI is visible
/// instead of silent. The file starts over once it passes 256 KiB.
fn watch_log() -> Stdio {
    // Never create the state dir here: `watch` refuses to run without one.
    let Some(cache) = CacheStore::from_env()
        .ok()
        .filter(|cache| cache.root().is_dir())
    else {
        return Stdio::null();
    };
    let path = cache.root().join(WATCH_LOG);
    let oversized = std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 256 * 1024);
    std::fs::OpenOptions::new()
        .create(true)
        .append(!oversized)
        .write(true)
        .truncate(oversized)
        .open(path)
        .map_or_else(|_| Stdio::null(), Stdio::from)
}

fn spawn_watch(defer: bool) -> Result<()> {
    let executable = std::env::current_exe().context("resolve plugin executable")?;
    let mut command = Command::new(executable);
    command
        .args(["watch", "--provider", "all"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(watch_log());
    if defer {
        command.arg("--defer");
    }
    #[cfg(unix)]
    unsafe {
        // A Herdr event process is short-lived. Put the watcher in its own
        // process group so it survives the hook supervisor cleanly.
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().context("start active-turn quota watcher")?;
    Ok(())
}

// Event payloads are nested and their shape differs per event, so look the
// field up anywhere in the tree rather than at a fixed path.
fn find_field<'a>(value: &'a Value, names: &[&str]) -> Option<&'a str> {
    match value {
        Value::Object(map) => names
            .iter()
            .find_map(|name| map.get(*name).and_then(Value::as_str))
            .or_else(|| map.values().find_map(|child| find_field(child, names))),
        Value::Array(values) => values.iter().find_map(|child| find_field(child, names)),
        _ => None,
    }
}

fn find_agent(value: &Value) -> Option<&str> {
    find_field(value, &["agent"])
}

fn find_pane_id(value: &Value) -> Option<&str> {
    find_field(value, &["pane_id", "paneId"])
}

fn tokens_for_provider(
    snapshot: Option<&crate::model::ProviderSnapshot>,
    now_unix: u64,
    session_id: Option<&str>,
    row: RowStyle,
) -> Option<MetadataTokens> {
    snapshot.map(|snapshot| {
        MetadataTokens::from_snapshot_for_pane_with_row(snapshot, now_unix, session_id, row)
    })
}

fn tokens_for_loaded_snapshot(
    provider: Provider,
    raw: Option<&ProviderSnapshot>,
    usable: Option<&ProviderSnapshot>,
    now_unix: u64,
    session_id: Option<&str>,
    row: RowStyle,
) -> Option<MetadataTokens> {
    let mut overlaid = None;
    let usable = match (provider, usable) {
        (Provider::Cursor, Some(snapshot)) => {
            let mut snapshot = snapshot.clone();
            cursor::overlay_live_context(&mut snapshot, session_id);
            Some(&*overlaid.insert(snapshot))
        }
        (_, usable) => usable,
    };
    match (usable, raw) {
        (Some(snapshot), _) => tokens_for_provider(Some(snapshot), now_unix, session_id, row),
        (None, Some(raw)) => Some(MetadataTokens::unavailable_for_windows(
            provider,
            "signed-in account changed",
            &raw.windows,
        )),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{FieldSet, PercentStyle, SidebarLayout};
    use crate::model::{
        ProviderSnapshot, ResetAt, SessionQuotaObservation, UsageWindow, WindowKind,
    };
    use tempfile::tempdir;

    fn test_pane(id: &str, harness: Harness) -> AgentPane {
        AgentPane {
            pane_id: id.to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::new(),
            status: AgentStatus::Idle,
            focused: false,
        }
    }

    #[test]
    fn muse_cursor_and_grok_session_summaries_replace_the_topic() {
        let mut muse = test_pane("w1:p1", Harness::Muse);
        muse.topic = "old prompt".to_string();
        apply_session_summary(&mut muse, "new prompt");
        assert_eq!(muse.topic, "new prompt");
        assert_eq!(muse.session_summary, "new prompt");

        let mut cursor = test_pane("w1:p3", Harness::Cursor);
        cursor.topic = "old prompt".to_string();
        apply_session_summary(&mut cursor, "hi");
        assert_eq!(cursor.topic, "hi");

        let mut grok = test_pane("w1:p4", Harness::Grok);
        grok.topic = "old prompt".to_string();
        apply_session_summary(&mut grok, "Chat honesty: unsupported answers");
        assert_eq!(grok.topic, "Chat honesty: unsupported answers");

        let mut codex = test_pane("w1:p2", Harness::Codex);
        codex.topic = "screen topic".to_string();
        apply_session_summary(&mut codex, "thread name");
        assert_eq!(codex.topic, "screen topic");
        assert_eq!(codex.session_summary, "thread name");
    }

    fn test_pane_with_session(id: &str, harness: Harness, session: &str) -> AgentPane {
        let mut pane = test_pane(id, harness);
        pane.session = Some(crate::herdr::AgentSession {
            kind: Some("id".to_string()),
            value: session.to_string(),
        });
        pane
    }

    fn window(kind: WindowKind, used: f64, reset: u64) -> UsageWindow {
        UsageWindow::new(kind, used, Some(ResetAt::from_unix_seconds(reset))).unwrap()
    }

    const SUMMARY_NOW: u64 = 1_800_000_000;

    fn summary_row(format: crate::cli::SummaryFormat) -> RowStyle {
        RowStyle {
            summary: format,
            ..RowStyle::new(PercentStyle::default(), SidebarShape::default())
        }
    }

    /// Every publish path spaces the lines footer for the icon size
    /// `configure` saved in the state directory, and for medium without one.
    #[test]
    fn publish_row_reads_the_saved_icon_size() {
        use crate::cli::IconSize;
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        assert_eq!(publish_row(&cache).icon_size, IconSize::Medium);
        for size in IconSize::CHOICES {
            cache.set_icon_size(size).unwrap();
            assert_eq!(publish_row(&cache).icon_size, size);
        }
        cache.clear_icon_size().unwrap();
        assert_eq!(cache.icon_size(), None);
        assert_eq!(publish_row(&cache).icon_size, IconSize::Medium);
    }

    /// Three live windows, so a family costs icon + w1..w3 + reset = 5 keys.
    fn three_window_snapshot(provider: Provider) -> ProviderSnapshot {
        ProviderSnapshot::new(
            provider,
            vec![
                window(WindowKind::FiveHour, 10.0, SUMMARY_NOW + 3_600),
                window(WindowKind::Weekly, 30.0, SUMMARY_NOW + 86_400),
                window(WindowKind::Monthly, 50.0, SUMMARY_NOW + 864_000),
            ],
            SUMMARY_NOW,
        )
    }

    fn family_names(summary: &BTreeMap<String, String>, id: &str) -> Vec<String> {
        let prefix = format!("quota_acct_{id}_");
        summary
            .keys()
            .filter(|name| name.starts_with(&prefix))
            .cloned()
            .collect()
    }

    #[test]
    fn always_on_providers_are_the_enabled_pane_independent_collectors_in_footer_order() {
        let enabled = [
            Harness::Pi,
            Harness::Grok,
            Harness::Omp,
            Harness::OpenCode,
            Harness::Hermes,
            Harness::Codex,
            Harness::Claude,
        ];
        assert_eq!(
            always_on_providers(&enabled),
            vec![Provider::Claude, Provider::Codex, Provider::Grok]
        );
        assert_eq!(
            always_on_providers(&AgentSelection::SUPPORTED),
            vec![
                Provider::Claude,
                Provider::Codex,
                Provider::Grok,
                Provider::Agy,
                Provider::Devin,
                Provider::Muse,
                Provider::Cursor,
            ]
        );
        assert!(always_on_providers(&[Harness::Omp, Harness::Hermes]).is_empty());
    }

    #[test]
    fn workspace_summary_renders_each_family_and_a_lapsed_grok_reads_dashes() {
        let row = summary_row(crate::cli::SummaryFormat::Compact);
        let grok = ProviderSnapshot::new(
            Provider::Grok,
            vec![window(WindowKind::Weekly, 40.0, SUMMARY_NOW - 60)],
            SUMMARY_NOW - 86_400,
        );
        let snapshots = [
            three_window_snapshot(Provider::Claude),
            three_window_snapshot(Provider::Codex),
            grok.clone(),
        ];
        let summary = workspace_summary(&snapshots, SUMMARY_NOW, row, &[]);
        assert_eq!(
            summary.get("quota_acct_title").map(String::as_str),
            Some("quota")
        );
        // Exactly the tokens a pane of that family would have published.
        for snapshot in &snapshots {
            let values =
                MetadataTokens::from_snapshot_for_pane_with_row(snapshot, SUMMARY_NOW, None, row);
            for (name, value) in crate::herdr::desired_summary_tokens(&values) {
                assert_eq!(summary.get(&name), Some(&value), "{name}");
            }
        }
        assert!(!family_names(&summary, "cl").is_empty());
        assert!(!family_names(&summary, "cx").is_empty());
        let grok_line = summary
            .iter()
            .find(|(name, _)| name.starts_with("quota_acct_gk_w1_"))
            .map(|(_, value)| value.clone())
            .unwrap();
        assert!(grok_line.contains("--"), "{grok_line}");
        assert!(!summary.contains_key("quota_acct_gk_reset"));
        assert!(!summary.keys().any(|name| name.contains("error")));
    }

    #[test]
    fn workspace_summary_drops_whole_families_from_the_end_past_32_keys() {
        let row = summary_row(crate::cli::SummaryFormat::Compact);
        let snapshots = always_on_providers(&AgentSelection::SUPPORTED)
            .into_iter()
            .map(three_window_snapshot)
            .collect::<Vec<_>>();
        let summary = workspace_summary(&snapshots, SUMMARY_NOW, row, &[]);
        assert!(summary.len() <= MAX_WORKSPACE_TOKENS, "{}", summary.len());
        for id in ["cl", "cx", "gk", "ag", "dv", "mu"] {
            assert_eq!(family_names(&summary, id).len(), 5, "{id}");
        }
        assert!(family_names(&summary, "cu").is_empty());
    }

    fn pane_summary(
        values: &MetadataTokens,
        workspace: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        let mut tokens = vec![PaneTokens {
            pane_id: "w1:p1".to_string(),
            quota: PaneQuotaUpdate::Replace(Box::new(values.clone())),
            identity: None,
            context: None,
            cache: None,
            show_account_quota: true,
        }];
        drop_workspace_accounts(&mut tokens, workspace);
        match &tokens[0].quota {
            PaneQuotaUpdate::Replace(values) => crate::herdr::desired_summary_tokens(values),
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_pane_drops_its_row_only_once_the_workspace_carries_that_family() {
        let row = summary_row(crate::cli::SummaryFormat::Compact);
        let windows = three_window_snapshot(Provider::Claude).windows;
        // Account windows (usage API): the workspace has `cl`, the pane none.
        let account = ProviderSnapshot::new(Provider::Claude, Vec::new(), SUMMARY_NOW)
            .session_local()
            .with_account_windows(windows.clone());
        let workspace = workspace_summary(std::slice::from_ref(&account), SUMMARY_NOW, row, &[]);
        assert!(!family_names(&workspace, "cl").is_empty());
        let pane =
            MetadataTokens::from_snapshot_for_pane_with_row(&account, SUMMARY_NOW, Some("s1"), row);
        assert!(!crate::herdr::desired_summary_tokens(&pane).is_empty());
        assert!(pane_summary(&pane, &workspace).is_empty());

        // statusLine only: no `cl` on the workspace, so the pane keeps it.
        let mut statusline =
            ProviderSnapshot::new(Provider::Claude, Vec::new(), SUMMARY_NOW).session_local();
        statusline.session_windows.insert("s1".to_string(), windows);
        let workspace = workspace_summary(std::slice::from_ref(&statusline), SUMMARY_NOW, row, &[]);
        assert!(family_names(&workspace, "cl").is_empty());
        let pane = MetadataTokens::from_snapshot_for_pane_with_row(
            &statusline,
            SUMMARY_NOW,
            Some("s1"),
            row,
        );
        let kept = pane_summary(&pane, &workspace);
        assert!(
            kept.keys().any(|name| name.starts_with("quota_acct_cl_")),
            "{kept:?}"
        );
        assert_eq!(kept, crate::herdr::desired_summary_tokens(&pane));

        // A metered row is never on a workspace and stays byte-identical.
        let mut metered = pane.clone();
        if let Some(account) = metered.account.as_mut() {
            account.family = AccountFamily {
                id: "ds",
                icon: "DS",
            };
        }
        let full = workspace_summary(std::slice::from_ref(&account), SUMMARY_NOW, row, &[]);
        assert_eq!(
            pane_summary(&metered, &full),
            crate::herdr::desired_summary_tokens(&metered)
        );
    }

    #[test]
    fn summary_off_wants_no_workspace_rows() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        cache.save(&three_window_snapshot(Provider::Codex)).unwrap();
        let off = summary_row(crate::cli::SummaryFormat::Off);
        assert!(desired_workspace_summary(&cache, &[Provider::Codex], SUMMARY_NOW, off).is_empty());
    }

    /// Codex reports 5h and 7d only.
    fn stamped_codex(account_id: &str) -> ProviderSnapshot {
        let mut codex = ProviderSnapshot::new(
            Provider::Codex,
            vec![
                window(WindowKind::FiveHour, 10.0, SUMMARY_NOW + 3_600),
                window(WindowKind::Weekly, 30.0, SUMMARY_NOW + 86_400),
            ],
            SUMMARY_NOW,
        );
        codex.account_id = Some(account_id.to_string());
        codex
    }

    fn login(account: &str, subject: &str) -> codex::LoginPrincipal {
        codex::LoginPrincipal {
            account_id: account.to_string(),
            stamp: crate::providers::hermes::chatgpt_principal_stamp(account, subject),
        }
    }

    /// Live Hermes sessions count toward a row only by principal stamp, and
    /// only the Codex row has a login to compare. A snapshot of another
    /// account than the login's, an unstamped one, or no login proves
    /// nothing, and the mailbox is not even scanned for them.
    #[test]
    fn hermes_sessions_count_toward_the_codex_row_only_by_principal_stamp() {
        use crate::providers::hermes::chatgpt_principal_stamp;
        let codex = stamped_codex("acc-1");
        let me = login("acc-1", "user-1");
        let mine = chatgpt_principal_stamp("acc-1", "user-1");
        // Another seat of the same workspace, and another account.
        let teammate = chatgpt_principal_stamp("acc-1", "user-2");
        let other = chatgpt_principal_stamp("acc-2", "user-1");
        let live = || vec![mine.clone(), teammate.clone(), other.clone(), mine.clone()];
        assert_eq!(
            hermes_sessions_on_rows(std::slice::from_ref(&codex), Some(&me), live),
            vec![(Provider::Codex, 2)]
        );
        assert!(
            hermes_sessions_on_rows(std::slice::from_ref(&codex), Some(&me), || {
                vec![teammate.clone(), other.clone()]
            })
            .is_empty()
        );
        assert!(
            hermes_sessions_on_rows(std::slice::from_ref(&codex), Some(&me), Vec::new).is_empty()
        );
        // The raw id is never what is compared.
        assert!(
            hermes_sessions_on_rows(std::slice::from_ref(&codex), Some(&me), || {
                vec!["acc-1".to_string()]
            })
            .is_empty()
        );
        let unstamped = three_window_snapshot(Provider::Codex);
        let claude = three_window_snapshot(Provider::Claude);
        let unscanned = || -> Vec<String> { panic!("scanned without a principal") };
        for (rows, login) in [
            (vec![unstamped], Some(&me)),
            (vec![claude], Some(&me)),
            (Vec::new(), Some(&me)),
            (vec![stamped_codex("acc-2")], Some(&me)),
            (vec![codex], None),
        ] {
            assert!(hermes_sessions_on_rows(&rows, login, unscanned).is_empty());
        }
    }

    fn grok_login(account: &str, team: &str, principal: &str) -> grok::LoginPrincipal {
        grok::LoginPrincipal {
            account_id: account.to_string(),
            stamp: crate::providers::hermes::xai_principal_stamp(team, principal),
        }
    }

    fn stamped_grok(account_id: &str) -> ProviderSnapshot {
        let mut grok = three_window_snapshot(Provider::Grok);
        grok.account_id = Some(account_id.to_string());
        grok
    }

    /// Live `xai-oauth` sessions count toward the Grok row only by the xAI
    /// principal stamp of the login the row's snapshot belongs to. A snapshot
    /// of another login, an unstamped one, another family's snapshot, or no
    /// login proves nothing, and the mailbox is not even scanned for them.
    #[test]
    fn hermes_sessions_count_toward_the_grok_row_only_by_xai_principal_stamp() {
        use crate::providers::hermes::xai_principal_stamp;
        let grok = stamped_grok("p-1");
        let me = grok_login("p-1", "team-1", "p-1");
        let mine = xai_principal_stamp("team-1", "p-1");
        // Another team's principal and another principal of the team.
        let other_team = xai_principal_stamp("team-2", "p-1");
        let other = xai_principal_stamp("team-1", "p-2");
        let live = || {
            vec![
                mine.clone(),
                other_team.clone(),
                other.clone(),
                mine.clone(),
            ]
        };
        assert_eq!(
            grok_sessions_on_row(std::slice::from_ref(&grok), Some(&me), live),
            Some((Provider::Grok, 2))
        );
        assert_eq!(
            grok_sessions_on_row(std::slice::from_ref(&grok), Some(&me), || {
                vec![other_team.clone(), other.clone()]
            }),
            None
        );
        assert_eq!(
            grok_sessions_on_row(std::slice::from_ref(&grok), Some(&me), Vec::new),
            None
        );
        // The raw id is never what is compared.
        assert_eq!(
            grok_sessions_on_row(std::slice::from_ref(&grok), Some(&me), || {
                vec!["p-1".to_string()]
            }),
            None
        );
        let unstamped = three_window_snapshot(Provider::Grok);
        let codex = stamped_codex("p-1");
        let unscanned = || -> Vec<String> { panic!("scanned without a login to compare") };
        for (rows, login) in [
            (vec![unstamped], Some(&me)),
            (vec![codex], Some(&me)),
            (Vec::new(), Some(&me)),
            (vec![stamped_grok("p-2")], Some(&me)),
            (vec![grok], None),
        ] {
            assert_eq!(grok_sessions_on_row(&rows, login, unscanned), None);
        }
    }

    /// Where a workspace publishes `id`'s Hermes badge: last on a one-row
    /// format's row, on line 3 of a lines block (one blank line under the
    /// mark at every icon size).
    fn badge_name(format: crate::cli::SummaryFormat, id: &str) -> String {
        if format == crate::cli::SummaryFormat::Lines {
            format!("quota_acct_{id}_hermes_l3")
        } else {
            format!("quota_acct_{id}_hermes")
        }
    }

    /// The badge rides the Codex row only, carries the session count, and
    /// costs one workspace key (a block with a second window draws line 2
    /// itself); without sessions the row is unchanged.
    #[test]
    fn workspace_summary_marks_the_codex_row_with_the_hermes_badge() {
        let hermes_mark = crate::icons::for_harness(Harness::Hermes);
        for format in crate::cli::SummaryFormat::CHOICES
            .into_iter()
            .filter(|format| format.is_on())
        {
            let row = summary_row(format);
            let snapshots = [
                three_window_snapshot(Provider::Claude),
                stamped_codex("acc-1"),
            ];
            let plain = workspace_summary(&snapshots, SUMMARY_NOW, row, &[]);
            assert!(
                !plain.keys().any(|name| name.contains("_hermes")),
                "{format:?}"
            );
            let badged = workspace_summary(&snapshots, SUMMARY_NOW, row, &[(Provider::Codex, 2)]);
            assert_eq!(
                badged.get(&badge_name(format, "cx")),
                Some(&format!("{hermes_mark} 2\u{2800}")),
                "{format:?}"
            );
            assert!(
                !badged
                    .keys()
                    .any(|name| name.starts_with("quota_acct_cl_hermes")),
                "{format:?}"
            );
            assert_eq!(
                family_names(&badged, "cl"),
                family_names(&plain, "cl"),
                "{format:?}"
            );
            assert_eq!(
                family_names(&badged, "cx").len(),
                family_names(&plain, "cx").len() + 1,
                "{format:?}"
            );
        }
    }

    fn hermes_pane_values(row: RowStyle) -> MetadataTokens {
        let reading = ProviderSnapshot::new(
            Provider::Hermes,
            vec![window(WindowKind::Weekly, 2.0, SUMMARY_NOW + 86_400)],
            SUMMARY_NOW,
        );
        MetadataTokens::from_snapshot_for_pane_with_row(&reading, SUMMARY_NOW, None, row)
    }

    /// A Hermes pane's own row is marked as the Codex row's only when its
    /// session's stamp equals the Codex login's and that login is the one
    /// the Codex snapshot was fetched for.
    #[test]
    fn a_hermes_row_is_the_codex_rows_only_on_an_equal_principal() {
        use crate::providers::hermes::chatgpt_principal_stamp;
        let row = summary_row(crate::cli::SummaryFormat::Lines);
        let codex = stamped_codex("acc-1");
        let me = login("acc-1", "user-1");
        let marked = |session: Option<&str>,
                      codex: Option<&ProviderSnapshot>,
                      login: Option<&codex::LoginPrincipal>| {
            let mut values = hermes_pane_values(row);
            mark_same_account(&mut values, session, codex, login);
            values.account.expect("a footer row").same_account_as
        };
        let mine = chatgpt_principal_stamp("acc-1", "user-1");
        let teammate = chatgpt_principal_stamp("acc-1", "user-2");
        assert_eq!(marked(Some(&mine), Some(&codex), Some(&me)), Some("cx"));
        assert_eq!(marked(Some(&teammate), Some(&codex), Some(&me)), None);
        assert_eq!(marked(None, Some(&codex), Some(&me)), None);
        assert_eq!(marked(Some(&mine), None, Some(&me)), None);
        assert_eq!(marked(Some(&mine), Some(&codex), None), None);
        let unstamped = three_window_snapshot(Provider::Codex);
        assert_eq!(marked(Some(&mine), Some(&unstamped), Some(&me)), None);
        let elsewhere = stamped_codex("acc-2");
        assert_eq!(marked(Some(&mine), Some(&elsewhere), Some(&me)), None);
        assert_eq!(marked(Some("acc-1"), Some(&codex), Some(&me)), None);
        // Summary off: there is no footer row to mark.
        let mut off = hermes_pane_values(summary_row(crate::cli::SummaryFormat::Off));
        mark_same_account(&mut off, Some(&mine), Some(&codex), Some(&me));
        assert_eq!(off.account, None);
    }

    /// The Hermes meter row leaves the footer exactly when the Codex row on
    /// the workspace carries the badge for the same account; otherwise it is
    /// the only place that account's quota shows, and it stays.
    #[test]
    fn a_hermes_pane_drops_its_row_only_for_a_badged_row_of_the_same_account() {
        let row = summary_row(crate::cli::SummaryFormat::Lines);
        let snapshots = [stamped_codex("acc-1")];
        let badged = workspace_summary(&snapshots, SUMMARY_NOW, row, &[(Provider::Codex, 1)]);
        let unbadged = workspace_summary(&snapshots, SUMMARY_NOW, row, &[]);
        let mut same = hermes_pane_values(row);
        same.account.as_mut().unwrap().same_account_as = Some("cx");
        let unproven = hermes_pane_values(row);
        assert!(pane_summary(&same, &badged).is_empty());
        let hm = |summary: &BTreeMap<String, String>| {
            summary
                .keys()
                .any(|name| name.starts_with("quota_acct_hm_"))
        };
        assert!(hm(&pane_summary(&same, &unbadged)));
        assert!(hm(&pane_summary(&unproven, &badged)));
        assert!(hm(&pane_summary(&unproven, &unbadged)));
        // A one-window Codex block draws a blank line 2 and the badge on
        // line 3, ahead of its unchanged gap row.
        let mut weekly = stamped_codex("acc-1");
        weekly
            .windows
            .retain(|window| window.kind == WindowKind::Weekly);
        let below = workspace_summary(&[weekly], SUMMARY_NOW, row, &[(Provider::Codex, 1)]);
        assert_eq!(
            below.get("quota_acct_cx_hermes_l2").map(String::as_str),
            Some("\u{2800}"),
            "{below:?}"
        );
        assert!(below.contains_key("quota_acct_cx_hermes_l3"), "{below:?}");
        assert!(!below.contains_key("quota_acct_cx_hermes"), "{below:?}");
        assert!(!below.contains_key("quota_acct_cx_hermes_gap"), "{below:?}");
        assert!(pane_summary(&same, &below).is_empty());
        assert!(hm(&pane_summary(&unproven, &below)));
        // `same_account_as` never leaks into what Herdr is sent.
        assert_eq!(
            crate::herdr::desired_summary_tokens(&same),
            crate::herdr::desired_summary_tokens(&unproven)
        );
    }

    /// A Claude snapshot whose windows came from the usage endpoint, as
    /// `overlay_claude_windows` saves it: the row of the credentials file.
    fn claude_account(windows: Vec<UsageWindow>) -> ProviderSnapshot {
        ProviderSnapshot::new(Provider::Claude, Vec::new(), SUMMARY_NOW)
            .session_local()
            .with_account_windows(windows)
    }

    fn claude_windows() -> Vec<UsageWindow> {
        vec![
            window(WindowKind::FiveHour, 10.0, SUMMARY_NOW + 3_600),
            window(WindowKind::Weekly, 30.0, SUMMARY_NOW + 86_400),
        ]
    }

    /// Live Hermes sessions count toward the Claude row only by the stamp of
    /// the credentials file that row reads, and only a row with account
    /// windows is that file's row. Without such a row the file is not even
    /// resolved and the mailbox not scanned.
    #[test]
    fn hermes_sessions_count_toward_the_claude_row_only_by_its_credentials_file() {
        use crate::providers::hermes::claude_credentials_stamp;
        let stamp = |path: &str| claude_credentials_stamp(std::path::Path::new(path)).unwrap();
        let file = stamp("/home/u/.claude/.credentials.json");
        let other = stamp("/srv/claude/.credentials.json");
        let claude = claude_account(claude_windows());
        let rows = std::slice::from_ref(&claude);
        let mine = || Some(file.clone());
        assert_eq!(
            claude_sessions_on_row(rows, mine, || vec![
                file.clone(),
                other.clone(),
                file.clone()
            ]),
            Some((Provider::Claude, 2))
        );
        assert_eq!(
            claude_sessions_on_row(rows, mine, || vec![other.clone()]),
            None
        );
        assert_eq!(claude_sessions_on_row(rows, mine, Vec::new), None);
        // The raw path is never what is compared.
        assert_eq!(
            claude_sessions_on_row(rows, mine, || vec![
                "/home/u/.claude/.credentials.json".to_string()
            ]),
            None
        );
        // No credentials file for the row: nothing to compare with.
        let unscanned = || -> Vec<String> { panic!("scanned without a file") };
        assert_eq!(claude_sessions_on_row(rows, || None, unscanned), None);
        // A statusLine-only reading is no file's row, and neither is another
        // provider's or no row at all.
        let unresolved = || -> Option<String> { panic!("resolved without a row") };
        let mut statusline =
            ProviderSnapshot::new(Provider::Claude, Vec::new(), SUMMARY_NOW).session_local();
        statusline
            .session_windows
            .insert("s1".to_string(), claude_windows());
        for rows in [
            vec![statusline],
            vec![three_window_snapshot(Provider::Codex)],
            Vec::new(),
        ] {
            assert_eq!(claude_sessions_on_row(&rows, unresolved, unscanned), None);
        }
    }

    /// The badge rides the Claude row for Claude sessions, carries the
    /// session count, and costs one workspace key; the Codex row is left as
    /// it was, and each row counts its own sessions.
    #[test]
    fn workspace_summary_marks_the_claude_row_with_the_hermes_badge() {
        let hermes_mark = crate::icons::for_harness(Harness::Hermes);
        for format in crate::cli::SummaryFormat::CHOICES
            .into_iter()
            .filter(|format| format.is_on())
        {
            let row = summary_row(format);
            let snapshots = [claude_account(claude_windows()), stamped_codex("acc-1")];
            let plain = workspace_summary(&snapshots, SUMMARY_NOW, row, &[]);
            assert!(
                !plain.keys().any(|name| name.contains("_hermes")),
                "{format:?}"
            );
            let badged = workspace_summary(&snapshots, SUMMARY_NOW, row, &[(Provider::Claude, 3)]);
            assert_eq!(
                badged.get(&badge_name(format, "cl")),
                Some(&format!("{hermes_mark} 3\u{2800}")),
                "{format:?}"
            );
            assert!(
                !badged
                    .keys()
                    .any(|name| name.starts_with("quota_acct_cx_hermes")),
                "{format:?}"
            );
            assert_eq!(
                family_names(&badged, "cx"),
                family_names(&plain, "cx"),
                "{format:?}"
            );
            assert_eq!(
                family_names(&badged, "cl").len(),
                family_names(&plain, "cl").len() + 1,
                "{format:?}"
            );
            let both = workspace_summary(
                &snapshots,
                SUMMARY_NOW,
                row,
                &[(Provider::Codex, 1), (Provider::Claude, 2)],
            );
            assert_eq!(
                both.get(&badge_name(format, "cl")),
                Some(&format!("{hermes_mark} 2\u{2800}"))
            );
            // One session: the mark alone, as wide as the provider mark.
            assert_eq!(
                both.get(&badge_name(format, "cx")),
                Some(&crate::icons::sidebar_mark(Harness::Hermes))
            );
        }
    }

    /// Claude's real reading has a third, model-scoped weekly window. In the
    /// lines footer the badge takes that window's line (line 3, one blank
    /// line under the mark) in place of its pad, and the 5h and 7d lines are
    /// drawn exactly as without it.
    #[test]
    fn the_claude_badge_fits_the_lines_footer_with_a_scoped_window() {
        let mut windows = claude_windows();
        windows.push(
            window(WindowKind::WeeklyScoped, 92.0, SUMMARY_NOW + 86_400)
                .with_source_window("Fab".to_string(), None),
        );
        let row = summary_row(crate::cli::SummaryFormat::Lines);
        let badged = workspace_summary(
            &[claude_account(windows)],
            SUMMARY_NOW,
            row,
            &[(Provider::Claude, 1)],
        );
        assert!(badged.contains_key("quota_acct_cl_hermes_l3"), "{badged:?}");
        assert!(
            !badged.contains_key("quota_acct_cl_hermes_l2"),
            "{badged:?}"
        );
        let line = |summary: &BTreeMap<String, String>, slot: usize| {
            summary
                .iter()
                .find(|(name, _)| name.starts_with(&format!("quota_acct_cl_w{slot}_")))
                .map(|(_, value)| value.clone())
        };
        let third = line(&badged, 3).expect("the scoped window's line");
        assert!(third.starts_with("Fab"), "{third:?}");
        let plain = workspace_summary(&[claude_account(claude_windows())], SUMMARY_NOW, row, &[]);
        assert_eq!(line(&badged, 1), line(&plain, 1));
        assert_eq!(line(&badged, 2), line(&plain, 2));
    }

    fn low(pairs: &[(&str, u8)]) -> BTreeMap<String, u8> {
        pairs
            .iter()
            .map(|(provider, headroom)| ((*provider).to_string(), *headroom))
            .collect()
    }

    #[test]
    fn failed_new_login_attempts_are_debounced_without_reusing_old_quota() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        for provider in [
            Provider::Codex,
            Provider::Grok,
            Provider::Devin,
            Provider::Muse,
            Provider::Cursor,
            Provider::OpenCodeGo,
        ] {
            cache
                .save(
                    &ProviderSnapshot::new(provider, vec![], 90)
                        .with_account_id(Some("old".into())),
                )
                .unwrap();
            cache
                .mark_refresh_account(provider, 100, Some("old"))
                .unwrap();
            assert!(!should_skip_fetch_for_account(
                &cache,
                provider,
                false,
                110,
                Some("new"),
                None
            )
            .unwrap());
            cache
                .mark_refresh_account(provider, 110, Some("new"))
                .unwrap();
            assert!(
                should_skip_fetch_for_account(&cache, provider, false, 120, Some("new"), None)
                    .unwrap()
            );
            assert!(!cache
                .load(provider)
                .unwrap()
                .unwrap()
                .usable_for_account(Some("new"), None));
            assert!(!should_skip_fetch_for_account(
                &cache,
                provider,
                false,
                170,
                Some("new"),
                None
            )
            .unwrap());
            assert!(
                !should_skip_fetch_for_account(&cache, provider, true, 120, Some("new"), None)
                    .unwrap()
            );
        }
    }

    #[test]
    fn a_settled_provider_gets_a_pass_after_debounce_while_another_keeps_working() {
        let a = "codex-pane".to_string();
        let b = "omp-pane".to_string();
        let mut settling = BTreeMap::new();
        assert!(watch_targets(
            std::slice::from_ref(&b),
            &[a.clone(), b.clone()],
            &mut settling,
            10
        )
        .contains(&a));
        assert!(watch_targets(
            std::slice::from_ref(&b),
            std::slice::from_ref(&b),
            &mut settling,
            40
        )
        .contains(&a));
        assert!(watch_targets(
            std::slice::from_ref(&b),
            std::slice::from_ref(&b),
            &mut settling,
            70
        )
        .contains(&a));
        assert!(settling.is_empty());
        assert!(!watch_targets(
            std::slice::from_ref(&b),
            std::slice::from_ref(&b),
            &mut settling,
            100
        )
        .contains(&a));
    }

    #[test]
    fn an_idle_pane_with_an_expired_window_joins_a_running_watch_pass() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save(&ProviderSnapshot::new(
                Provider::Codex,
                vec![
                    window(WindowKind::FiveHour, 96.0, 1_000),
                    window(WindowKind::Weekly, 48.0, 10_000),
                ],
                900,
            ))
            .unwrap();
        let panes = [
            test_pane("codex-idle", Harness::Codex),
            test_pane("grok-working", Harness::Grok),
        ];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();
        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(affected.contains(&"codex-idle".to_string()));
        assert!(affected.contains(&grok));
    }

    #[test]
    fn a_live_idle_pane_does_not_join_another_providers_watch_pass() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save(&ProviderSnapshot::new(
                Provider::Codex,
                vec![
                    window(WindowKind::FiveHour, 20.0, 2_000),
                    window(WindowKind::Weekly, 48.0, 10_000),
                ],
                900,
            ))
            .unwrap();
        let panes = [
            test_pane("codex-idle", Harness::Codex),
            test_pane("grok-working", Harness::Grok),
        ];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();
        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(!affected.contains(&"codex-idle".to_string()));
        assert_eq!(affected, vec![grok]);
    }

    #[test]
    fn an_expired_idle_pane_stays_out_of_a_narrower_watch_selection() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save(&ProviderSnapshot::new(
                Provider::Codex,
                vec![window(WindowKind::FiveHour, 96.0, 1_000)],
                900,
            ))
            .unwrap();
        let panes = [
            test_pane("codex-idle", Harness::Codex),
            test_pane("grok-working", Harness::Grok),
        ];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();
        let affected = watch_pass_ids(
            &cache,
            &panes,
            &[Provider::Grok],
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(!affected.contains(&"codex-idle".to_string()));
        assert_eq!(affected, vec![grok]);
    }

    #[test]
    fn an_expired_session_does_not_pull_a_live_sibling_into_the_watch_pass() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let mut snapshot = ProviderSnapshot::new(Provider::Claude, vec![], 900).session_local();
        snapshot.session_windows.insert(
            "live".to_string(),
            vec![window(WindowKind::FiveHour, 20.0, 2_000)],
        );
        snapshot.session_windows.insert(
            "dead".to_string(),
            vec![window(WindowKind::FiveHour, 96.0, 1_000)],
        );
        cache.save(&snapshot).unwrap();
        let panes = [
            test_pane_with_session("claude-live", Harness::Claude, "live"),
            test_pane_with_session("claude-dead", Harness::Claude, "dead"),
            test_pane("grok-working", Harness::Grok),
        ];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();
        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(affected.contains(&"claude-dead".to_string()));
        assert!(!affected.contains(&"claude-live".to_string()));
    }

    #[test]
    fn an_idle_pane_follows_its_sessions_new_windows_without_an_agent_event() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let mut snapshot = ProviderSnapshot::new(Provider::Claude, vec![], 900).session_local();
        snapshot.session_windows.insert(
            "sibling".to_string(),
            vec![window(WindowKind::FiveHour, 20.0, 9_000)],
        );
        cache.save(&snapshot).unwrap();

        // Its own session had no stored window, so the pane omitted 5h
        // but still carries identity tokens from a previous publish.
        let mut idle = test_pane_with_session("claude-idle", Harness::Claude, "s1");
        idle.tokens
            .insert("quota_provider".to_string(), "Claude".to_string());
        let panes = [idle, test_pane("grok-working", Harness::Grok)];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();

        let unchanged = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(!unchanged.contains(&"claude-idle".to_string()));

        snapshot.session_windows.insert(
            "s1".to_string(),
            vec![
                window(WindowKind::FiveHour, 40.0, 9_000),
                window(WindowKind::Weekly, 20.0, 90_000),
            ],
        );
        cache.save(&snapshot).unwrap();

        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(affected.contains(&"claude-idle".to_string()));
    }

    #[test]
    fn a_metered_pane_is_not_pulled_in_by_its_claude_windows() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let mut snapshot = ProviderSnapshot::new(Provider::Claude, vec![], 900).session_local();
        // 5h は 1_000 で切れている。素の Claude ペインなら取り直しの対象
        snapshot.session_windows.insert(
            "s1".to_string(),
            vec![window(WindowKind::FiveHour, 40.0, 1_000)],
        );
        cache.save(&snapshot).unwrap();
        let panes = [test_pane_with_session("claude-ds", Harness::Claude, "s1")];
        let pass = |cache: &CacheStore| {
            watch_pass_ids(
                cache,
                &panes,
                &Provider::ALL,
                &[],
                &[],
                &mut BTreeMap::new(),
                1_001,
            )
        };
        assert!(pass(&cache).contains(&"claude-ds".to_string()));

        crate::metered::record_session(
            cache.root(),
            "s1",
            crate::metered::Backend::DeepSeek,
            1_001,
        )
        .unwrap();
        assert!(!pass(&cache).contains(&"claude-ds".to_string()));
    }

    #[test]
    fn a_replaced_binary_is_found_at_its_path_not_the_deleted_inode() {
        assert_eq!(
            live_exe_path(PathBuf::from(
                "/x/target/release/herdr-agent-quota (deleted)"
            )),
            PathBuf::from("/x/target/release/herdr-agent-quota")
        );
        assert_eq!(live_exe_path(PathBuf::from("/x/q")), PathBuf::from("/x/q"));
    }

    #[test]
    fn an_idle_pane_already_showing_the_cached_windows_stays_out_of_the_pass() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let mut snapshot = ProviderSnapshot::new(Provider::Claude, vec![], 900).session_local();
        snapshot.session_windows.insert(
            "s1".to_string(),
            vec![
                window(WindowKind::FiveHour, 40.0, 9_000),
                window(WindowKind::Weekly, 20.0, 90_000),
            ],
        );
        snapshot.session_quota_observations.insert(
            "s1".to_string(),
            vec![
                SessionQuotaObservation {
                    kind: WindowKind::FiveHour,
                    observed_at_unix: Some(1_000),
                    api_generation: Some("generation-a".to_string()),
                },
                SessionQuotaObservation {
                    kind: WindowKind::Weekly,
                    observed_at_unix: Some(1_000),
                    api_generation: Some("generation-a".to_string()),
                },
            ],
        );
        cache.save(&snapshot).unwrap();

        let row = publish_row(&cache);
        let values = MetadataTokens::from_snapshot_for_pane(
            &snapshot,
            1_001,
            Some("s1"),
            row.percent,
            row.shape,
        );
        assert_eq!(
            values.quota_5h_severity,
            Some(crate::model::Severity::Normal)
        );
        assert_eq!(
            values.quota_week_severity,
            Some(crate::model::Severity::Normal)
        );
        let mut idle = test_pane_with_session("claude-idle", Harness::Claude, "s1");
        idle.tokens
            .insert("quota_5h_normal".to_string(), values.quota_5h.clone());
        idle.tokens
            .insert("quota_week_normal".to_string(), values.quota_week.clone());
        idle.tokens.insert(
            "quota_headroom".to_string(),
            format!("{:03}", values.quota_headroom.unwrap()),
        );
        let panes = [idle, test_pane("grok-working", Harness::Grok)];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();

        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert_eq!(affected, vec![grok]);
    }

    #[test]
    fn new_windows_for_one_session_leave_another_sessions_idle_pane_alone() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let mut snapshot = ProviderSnapshot::new(Provider::Claude, vec![], 900).session_local();
        cache.save(&snapshot).unwrap();

        let mut first = test_pane_with_session("claude-first", Harness::Claude, "s1");
        first
            .tokens
            .insert("quota_provider".to_string(), "Claude".to_string());
        let mut second = test_pane_with_session("claude-second", Harness::Claude, "s2");
        second
            .tokens
            .insert("quota_provider".to_string(), "Claude".to_string());
        let panes = [first, second, test_pane("grok-working", Harness::Grok)];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();

        snapshot.session_windows.insert(
            "s1".to_string(),
            vec![window(WindowKind::FiveHour, 40.0, 9_000)],
        );
        cache.save(&snapshot).unwrap();

        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(affected.contains(&"claude-first".to_string()));
        assert!(!affected.contains(&"claude-second".to_string()));
    }
    #[test]
    fn omp_panes_keep_both_accounts_from_one_debounced_report() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let target = BillingTarget::omp("anthropic");
        let mut usage = omp_provider::ProviderUsage::default();
        for (pin, used) in [("a", 20.0), ("b", 80.0)] {
            usage.accounts.push(omp_provider::AccountUsage {
                pin: Some(pin.to_string()),
                windows: vec![UsageWindow::new(WindowKind::Weekly, used, None).unwrap()],
                fetched_at_unix: 100,
            });
        }
        cache.save_omp_usage(&target, &usage).unwrap();
        cache.mark_refresh_target(&target, 100).unwrap();
        for (pin, expected) in [
            ("a", "7d 80%"),
            ("b", "7d 20%"),
            ("a", "7d 80%"),
            ("unknown", ""),
        ] {
            let evidence = OmpEvidence {
                paths: crate::omp::OmpPaths {
                    agent_dir: dir.path().into(),
                    sessions: dir.path().join("sessions"),
                },
                provider_id: "anthropic".to_string(),
                account_pin: Some(pin.to_string()),
            };
            let update = omp_quota_with_refresh(
                &cache,
                &target,
                &evidence,
                110,
                RowStyle::default(),
                false,
                |_, _, _, _| panic!("must not spawn once per account"),
            );
            assert!(
                matches!(update, Some(PaneQuotaUpdate::Replace(values)) if values.quota_week == expected)
            );
        }
    }

    #[test]
    fn only_a_claude_session_bound_to_a_billing_backend_gets_the_metered_rows() {
        let state = tempdir().unwrap();
        let billing = tempdir().unwrap();
        crate::metered::record_session(state.path(), "ds", crate::metered::Backend::DeepSeek, 100)
            .unwrap();
        let claude_rows = || {
            let mut values = MetadataTokens::unavailable(Provider::Claude, "x");
            values.quota_5h = "5h 10%".to_string();
            values
        };
        let row = RowStyle::default();

        let mut bound = claude_rows();
        apply_metered(
            state.path(),
            Some(billing.path()),
            Provider::Claude,
            Some("ds"),
            &mut bound,
            100,
            row,
        );
        assert_eq!(bound.quota_5h, "bal ?");
        assert_eq!(bound.quota_provider, "DeepSeek");

        let mut unbound = claude_rows();
        apply_metered(
            state.path(),
            Some(billing.path()),
            Provider::Claude,
            Some("other"),
            &mut unbound,
            100,
            row,
        );
        assert_eq!(unbound.quota_5h, "5h 10%");

        let mut codex = claude_rows();
        apply_metered(
            state.path(),
            Some(billing.path()),
            Provider::Codex,
            Some("ds"),
            &mut codex,
            100,
            row,
        );
        assert_eq!(codex.quota_5h, "5h 10%");

        let mut no_session = claude_rows();
        apply_metered(
            state.path(),
            Some(billing.path()),
            Provider::Claude,
            None,
            &mut no_session,
            100,
            row,
        );
        assert_eq!(no_session.quota_5h, "5h 10%");
    }

    #[test]
    fn argon_weekly_upgrade_reparses_only_the_latest_mailbox_session() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let payload = serde_json::json!({"session_id":"current", "model":{"display_name":"Gemini 4 Argon (High)"},
        "quota": {
            "gemini-5h":{"remaining_fraction":0.8,"reset_in_seconds":3600},
            "gemini-weekly":{"remaining_fraction":0.6,"reset_in_seconds":86400},
            "gemini-argon-wtu-weekly":{"remaining_fraction":0.08,"reset_in_seconds":7200}
        }});
        let mut old = crate::providers::agy::parse_statusline(&payload, SUMMARY_NOW).unwrap();
        old.windows.retain(|w| w.kind != WindowKind::WeeklyScoped);
        old.session_windows
            .insert("current".into(), old.windows.clone());
        old.session_windows.insert(
            "sibling".into(),
            vec![window(WindowKind::Weekly, 20.0, SUMMARY_NOW + 86400)],
        );
        old.session_models
            .insert("sibling".into(), "Gemini Flash".into());
        old.session_seen_unix
            .insert("sibling".into(), SUMMARY_NOW - 10);
        cache.save(&old).unwrap();
        std::fs::write(
            dir.path().join("agy-statusline.observation.json"),
            serde_json::to_vec(&crate::cache::StatuslineObservation {
                snapshot: old.clone(),
                payload,
            })
            .unwrap(),
        )
        .unwrap();
        let fetched = load_statusline_snapshot(&cache, Provider::Agy).unwrap();
        let snapshot = &fetched.snapshot;
        assert_eq!(snapshot.fetched_at_unix, SUMMARY_NOW);
        assert_eq!(snapshot.session_models, old.session_models);
        assert_eq!(snapshot.session_seen_unix, old.session_seen_unix);
        assert_eq!(
            snapshot.session_windows["sibling"],
            old.session_windows["sibling"]
        );
        assert_eq!(snapshot.windows_for_session(Some("current")).len(), 3);
        assert_eq!(
            snapshot
                .window(WindowKind::WeeklyScoped)
                .unwrap()
                .display_label(),
            "Arg"
        );
        let row = RowStyle {
            fields: FieldSet::parse("no-30d,provider,model,cache,ttl,5h,7d,week-scoped").unwrap(),
            ..summary_row(crate::cli::SummaryFormat::Lines)
        };
        let summary = workspace_summary(std::slice::from_ref(snapshot), SUMMARY_NOW, row, &[]);
        assert!(
            summary
                .iter()
                .any(|(name, value)| name.starts_with("quota_acct_ag_w3_")
                    && value.contains("Arg")
                    && value.contains("8%")),
            "{summary:?}"
        );
        cache
            .save_preserving_context_for_session(fetched.snapshot, fetched.session_id.as_deref())
            .unwrap();
        let saved = cache.load(Provider::Agy).unwrap().unwrap();
        assert_eq!(saved.windows_for_session(Some("current")).len(), 3);
        assert_eq!(
            saved.session_windows["sibling"],
            old.session_windows["sibling"]
        );
    }

    /// One Agy statusLine payload as the hook stores it: `session_id` is the
    /// pane, `conversation_id` the chat Herdr reports as `agent_session`.
    fn agy_payload(pane: &str, conversation: &str, title: Option<&str>) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "session_id": pane,
            "conversation_id": conversation,
            "model": {"display_name": "Gemini 3.8 Flash (High)"},
            "quota": {"gemini-5h": {"remaining_fraction": 0.8, "reset_in_seconds": 3600}}
        });
        if let Some(title) = title {
            payload["conversation_title"] = serde_json::json!(title);
        }
        payload
    }

    /// What the statusLine hook does with one payload.
    fn agy_hook(cache: &CacheStore, payload: &serde_json::Value) {
        let snapshot = crate::providers::agy::parse_statusline(payload, SUMMARY_NOW).unwrap();
        cache
            .save_statusline_observation(Provider::Agy, snapshot, payload)
            .unwrap();
    }

    /// An undebounced refresh: the mailbox becomes the saved snapshot.
    fn agy_refresh(cache: &CacheStore) {
        let fetched = load_statusline_snapshot(cache, Provider::Agy).unwrap();
        cache
            .save_preserving_context_for_session(fetched.snapshot, fetched.session_id.as_deref())
            .unwrap();
    }

    /// The publish values for a pane whose Herdr `agent_session` is
    /// `conversation`.
    fn agy_published_title(cache: &CacheStore, pane_id: &str, conversation: &str) -> String {
        let mut pane = test_pane_with_session(pane_id, Harness::Agy, pane_id);
        pane.agy_conversation = Some(conversation.to_string());
        agy_published_title_of(cache, pane)
    }

    fn agy_published_title_of(cache: &CacheStore, mut pane: AgentPane) -> String {
        let resolved = route::resolve_with_identity(&pane);
        let tokens = resolved_pane_tokens(
            cache,
            &mut pane,
            resolved,
            SUMMARY_NOW,
            RowStyle::default(),
            false,
        )
        .unwrap()
        .expect("an Agy pane with a snapshot is rewritten");
        match tokens.quota {
            PaneQuotaUpdate::Replace(values) => values.session_title,
            other => panic!("expected replaced values, got {other:?}"),
        }
    }

    #[test]
    fn agy_idle_watch_repairs_title_only_changes_without_a_quota_snapshot() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane_with_session("w1:p1", Harness::Agy, "w1:p1");
        pane.agy_conversation = Some("new-chat".into());
        pane.tokens
            .insert("session_title".into(), "old chat".into());
        let affected = |pane: &AgentPane, provider| {
            watch_pass_ids(
                &cache,
                std::slice::from_ref(pane),
                &[provider],
                &[],
                &[],
                &mut BTreeMap::new(),
                SUMMARY_NOW,
            )
        };
        assert!(affected(&pane, Provider::Codex).is_empty());
        assert_eq!(affected(&pane, Provider::Agy), ["w1:p1"]);
        pane.tokens.clear();
        assert!(affected(&pane, Provider::Agy).is_empty());
    }

    #[test]
    fn agy_pane_publishes_its_conversation_title() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        agy_hook(
            &cache,
            &agy_payload("w1:p1", "conversation-a", Some("Reply Study Command")),
        );
        agy_refresh(&cache);
        assert_eq!(
            agy_published_title(&cache, "w1:p1", "conversation-a"),
            "Reply Study Command"
        );
    }

    #[test]
    fn agy_title_does_not_follow_the_pane_into_an_untitled_conversation() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        agy_hook(&cache, &agy_payload("w1:p1", "conversation-a", Some("A")));
        agy_refresh(&cache);
        assert_eq!(agy_published_title(&cache, "w1:p1", "conversation-a"), "A");
        // Herdr already reports B while the mailbox still describes A.
        assert_eq!(agy_published_title(&cache, "w1:p1", "conversation-b"), "");
        // B's own statusLine carries no title.
        agy_hook(&cache, &agy_payload("w1:p1", "conversation-b", None));
        agy_refresh(&cache);
        assert_eq!(agy_published_title(&cache, "w1:p1", "conversation-b"), "");
    }

    #[test]
    fn an_emptied_agy_title_is_dropped_for_its_own_conversation() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        agy_hook(&cache, &agy_payload("w1:p1", "conversation-a", Some("A")));
        agy_refresh(&cache);
        agy_hook(&cache, &agy_payload("w1:p1", "conversation-a", Some("")));
        // Before the debounced refresh, and after it.
        assert_eq!(agy_published_title(&cache, "w1:p1", "conversation-a"), "");
        agy_refresh(&cache);
        assert_eq!(agy_published_title(&cache, "w1:p1", "conversation-a"), "");
        // Another pane's observation does not bring it back either.
        agy_hook(&cache, &agy_payload("w1:p2", "conversation-c", Some("C")));
        agy_refresh(&cache);
        assert_eq!(agy_published_title(&cache, "w1:p1", "conversation-a"), "");
        assert!(!cache
            .load(Provider::Agy)
            .unwrap()
            .unwrap()
            .session_summaries
            .contains_key("conversation-a"));
    }

    /// The saved snapshot is debounced; a title the hook just wrote is not.
    #[test]
    fn a_new_agy_title_is_published_before_the_debounced_refresh() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        agy_hook(&cache, &agy_payload("w1:p1", "conversation-b", None));
        agy_refresh(&cache);
        assert_eq!(agy_published_title(&cache, "w1:p1", "conversation-b"), "");
        agy_hook(
            &cache,
            &agy_payload("w1:p1", "conversation-b", Some("B title")),
        );
        assert_eq!(
            agy_published_title(&cache, "w1:p1", "conversation-b"),
            "B title"
        );
    }

    /// A mailbox from before titles were stored still has the raw payload.
    #[test]
    fn an_agy_title_in_a_pre_upgrade_mailbox_is_published() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let payload = agy_payload("w1:p1", "conversation-a", Some("Pre-upgrade title"));
        let mut snapshot = crate::providers::agy::parse_statusline(&payload, SUMMARY_NOW).unwrap();
        snapshot.session_summaries.clear();
        std::fs::write(
            dir.path().join("agy-statusline.observation.json"),
            serde_json::to_vec(&crate::cache::StatuslineObservation { snapshot, payload }).unwrap(),
        )
        .unwrap();
        agy_refresh(&cache);
        assert_eq!(
            agy_published_title(&cache, "w1:p1", "conversation-a"),
            "Pre-upgrade title"
        );
    }

    /// A pre-upgrade title lives only in the raw payload, which the next
    /// pane's hook replaces; it must outlive that.
    #[test]
    fn a_pre_upgrade_agy_title_survives_another_panes_hook() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let payload = agy_payload("w1:p1", "conversation-a", Some("Pre-upgrade title"));
        let mut snapshot = crate::providers::agy::parse_statusline(&payload, SUMMARY_NOW).unwrap();
        snapshot.session_summaries.clear();
        std::fs::write(
            dir.path().join("agy-statusline.observation.json"),
            serde_json::to_vec(&crate::cache::StatuslineObservation { snapshot, payload }).unwrap(),
        )
        .unwrap();
        agy_refresh(&cache);
        agy_hook(&cache, &agy_payload("w1:p2", "conversation-c", Some("C")));
        agy_refresh(&cache);
        assert_eq!(
            agy_published_title(&cache, "w1:p1", "conversation-a"),
            "Pre-upgrade title"
        );
        assert_eq!(agy_published_title(&cache, "w1:p2", "conversation-c"), "C");
    }

    /// No saved snapshot yet and the last attempt is inside the debounce:
    /// the hook's first observation is still read by a plain refresh.
    #[test]
    fn a_first_agy_observation_is_read_inside_the_debounce() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let now = CacheStore::now_unix();
        // An earlier refresh found no mailbox and recorded its attempt.
        cache
            .mark_refresh_account(Provider::Agy, now, None)
            .unwrap();
        assert!(
            should_skip_fetch(&cache, Provider::Agy, false, now, PANE_DEBOUNCE_SECONDS).unwrap()
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        agy_hook(
            &cache,
            &agy_payload("w1:p1", "conversation-a", Some("First title")),
        );
        assert!(
            !should_skip_fetch(&cache, Provider::Agy, false, now, PANE_DEBOUNCE_SECONDS).unwrap()
        );
        // Past the clock's tick, so the attempt below is stamped after the
        // hook (an equal stamp would only re-read once more).
        std::thread::sleep(std::time::Duration::from_millis(20));
        refresh_selected(&cache, &[Provider::Agy], false, &[]).unwrap();
        assert_eq!(
            agy_published_title(&cache, "w1:p1", "conversation-a"),
            "First title"
        );
        // Nothing new since that read: the debounce holds again.
        assert!(should_skip_fetch(
            &cache,
            Provider::Agy,
            false,
            CacheStore::now_unix(),
            PANE_DEBOUNCE_SECONDS
        )
        .unwrap());
    }

    /// A coarse clock can stamp the hook's write and the last attempt alike.
    #[test]
    fn a_first_agy_observation_with_the_attempts_mtime_is_read() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let now = CacheStore::now_unix();
        cache
            .mark_refresh_account(Provider::Agy, now, None)
            .unwrap();
        agy_hook(
            &cache,
            &agy_payload("w1:p1", "conversation-a", Some("Equal mtime title")),
        );
        let attempt = std::fs::metadata(dir.path().join("agy-statusline.refresh"))
            .unwrap()
            .modified()
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(dir.path().join("agy-statusline.observation.json"))
            .unwrap()
            .set_modified(attempt)
            .unwrap();
        refresh_selected(&cache, &[Provider::Agy], false, &[]).unwrap();
        assert_eq!(
            agy_published_title(&cache, "w1:p1", "conversation-a"),
            "Equal mtime title"
        );
    }

    /// Two panes' hooks at once: neither may write back what the other
    /// dropped or renamed.
    #[test]
    fn overlapping_agy_hooks_do_not_restore_a_dropped_title() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        for round in 0..40 {
            agy_hook(
                &cache,
                &agy_payload("w1:p1", "conversation-a", Some("A old")),
            );
            let renamed = format!("B {round}");
            std::thread::scope(|scope| {
                scope.spawn(|| agy_hook(&cache, &agy_payload("w1:p1", "conversation-a", Some(""))));
                scope.spawn(|| {
                    agy_hook(
                        &cache,
                        &agy_payload("w1:p2", "conversation-b", Some(renamed.as_str())),
                    )
                });
            });
            let titles = cache
                .load_statusline_observation(Provider::Agy)
                .unwrap()
                .unwrap()
                .snapshot
                .session_summaries;
            assert!(
                !titles.contains_key("conversation-a"),
                "round {round}: {titles:?}"
            );
            assert_eq!(titles["conversation-b"], renamed, "round {round}");
        }
    }

    /// `/statusline` off after A last reported; B's Agy, started earlier,
    /// still reports. B's hook must not bring A's title back.
    #[test]
    fn another_panes_hook_does_not_revive_a_silenced_agy_title() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        agy_hook(
            &cache,
            &agy_payload("w1:p1", "conversation-a", Some("A retained title")),
        );
        agy_hook(&cache, &agy_payload("w1:p2", "conversation-b", Some("B")));
        agy_refresh(&cache);
        let mut snapshot = cache.load(Provider::Agy).unwrap().unwrap();
        let seen_a = snapshot.session_seen_unix["conversation-a"];
        // Toggled in the same whole second as A's last report, and later.
        for off in [seen_a, seen_a + 1] {
            snapshot.statusline_off_since = Some(off);
            assert_eq!(
                agy_session_title(&cache, &snapshot, "conversation-a"),
                None,
                "off at {off}, A seen at {seen_a}"
            );
        }
        // B is the newest observation, so it is still live.
        assert_eq!(
            agy_session_title(&cache, &snapshot, "conversation-b").as_deref(),
            Some("B")
        );
    }

    #[test]
    fn agy_titles_of_two_panes_survive_each_others_observations() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        agy_hook(&cache, &agy_payload("w1:p1", "conversation-a", Some("A")));
        agy_hook(&cache, &agy_payload("w1:p2", "conversation-c", Some("C")));
        agy_hook(&cache, &agy_payload("w1:p1", "conversation-a", Some("A")));
        agy_refresh(&cache);
        assert_eq!(agy_published_title(&cache, "w1:p2", "conversation-c"), "C");
        assert_eq!(agy_published_title(&cache, "w1:p1", "conversation-a"), "A");
    }

    /// `agy-title` writes `agy-titles/<conversation id>`; it wins over the
    /// statusLine title, and only for its own conversation.
    #[test]
    fn agy_title_file_wins_for_its_own_conversation_only() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        agy_hook(
            &cache,
            &agy_payload("w1:p1", "conversation-file-a", Some("Reply Study")),
        );
        agy_refresh(&cache);
        let state = dir.path().join("state");
        let titles = state.join("agy-titles");
        std::fs::create_dir_all(&titles).unwrap();
        crate::prefs::testing::with_env(&[("XDG_STATE_HOME", Some(state.as_os_str()))], || {
            // No file: the statusLine title.
            assert_eq!(
                agy_published_title(&cache, "w1:p1", "conversation-file-a"),
                "Reply Study"
            );
            // Another conversation's file is not this pane's.
            std::fs::write(titles.join("conversation-file-b"), "別の会話\n").unwrap();
            assert_eq!(
                agy_published_title(&cache, "w1:p1", "conversation-file-a"),
                "Reply Study"
            );
            // Its own file wins.
            std::fs::write(titles.join("conversation-file-a"), "返信の練習\n").unwrap();
            assert_eq!(
                agy_published_title(&cache, "w1:p1", "conversation-file-a"),
                "返信の練習"
            );
            // Empty or over 60 characters: back to the statusLine title.
            for ignored in ["\n".to_string(), "あ".repeat(61)] {
                std::fs::write(titles.join("conversation-file-a"), ignored).unwrap();
                assert_eq!(
                    agy_published_title(&cache, "w1:p1", "conversation-file-a"),
                    "Reply Study"
                );
            }
            std::fs::write(titles.join("conversation-file-a"), "あ".repeat(60)).unwrap();
            assert_eq!(
                agy_published_title(&cache, "w1:p1", "conversation-file-a"),
                "あ".repeat(60)
            );
        });
    }

    /// Before Agy's first statusLine report there is no snapshot; the file
    /// still names the conversation, unless `/statusline` is off.
    #[test]
    fn agy_title_file_shows_before_the_first_statusline_report() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let state = dir.path().join("state");
        let titles = state.join("agy-titles");
        std::fs::create_dir_all(&titles).unwrap();
        std::fs::write(titles.join("conversation-file-first"), "最初の会話\n").unwrap();
        let settings = dir.path().join("settings.json");
        crate::prefs::testing::with_env(
            &[
                ("XDG_STATE_HOME", Some(state.as_os_str())),
                ("AGY_SETTINGS_FILE", Some(settings.as_os_str())),
            ],
            || {
                assert_eq!(
                    agy_published_title(&cache, "w1:p1", "conversation-file-first"),
                    "最初の会話"
                );
                std::fs::write(&settings, r#"{"statusLine":{"enabled":false}}"#).unwrap();
                let mut pane = test_pane_with_session("w1:p1", Harness::Agy, "w1:p1");
                pane.agy_conversation = Some("conversation-file-first".to_string());
                let resolved = route::resolve_with_identity(&pane);
                let tokens = resolved_pane_tokens(
                    &cache,
                    &mut pane,
                    resolved,
                    SUMMARY_NOW,
                    RowStyle::default(),
                    false,
                )
                .unwrap();
                assert!(tokens.is_none(), "{tokens:?}");
                // A title already published is taken back.
                pane.tokens
                    .insert("session_title".to_string(), "最初の会話".to_string());
                assert_eq!(agy_published_title_of(&cache, pane), "");
            },
        );
    }

    /// `/statusline` off after A last reported; B still reports. A's file
    /// title stays hidden, as its statusLine title does.
    #[test]
    fn another_panes_hook_does_not_revive_a_silenced_agy_title_file() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        agy_hook(
            &cache,
            &agy_payload("w1:p1", "conversation-file-off-a", Some("A")),
        );
        agy_hook(
            &cache,
            &agy_payload("w1:p2", "conversation-file-off-b", Some("B")),
        );
        agy_refresh(&cache);
        let mut snapshot = cache.load(Provider::Agy).unwrap().unwrap();
        let seen_a = snapshot.session_seen_unix["conversation-file-off-a"];
        snapshot.statusline_off_since = Some(seen_a);
        let state = dir.path().join("state");
        let titles = state.join("agy-titles");
        std::fs::create_dir_all(&titles).unwrap();
        std::fs::write(titles.join("conversation-file-off-a"), "止めた会話\n").unwrap();
        std::fs::write(titles.join("conversation-file-off-b"), "動いている会話\n").unwrap();
        crate::prefs::testing::with_env(&[("XDG_STATE_HOME", Some(state.as_os_str()))], || {
            assert_eq!(
                agy_session_title(&cache, &snapshot, "conversation-file-off-a"),
                None
            );
            // B is the newest observation, so its file still shows.
            assert_eq!(
                agy_session_title(&cache, &snapshot, "conversation-file-off-b").as_deref(),
                Some("動いている会話")
            );
        });
    }

    /// `/statusline` off for A; B and C, untitled in statusLine, still
    /// report. C's report must not hide B's file title.
    #[test]
    fn untitled_agy_conversations_that_still_report_keep_their_file_titles() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        agy_hook(&cache, &agy_payload("w1:p2", "conversation-live-b", None));
        agy_hook(&cache, &agy_payload("w1:p3", "conversation-live-c", None));
        agy_refresh(&cache);
        let mailbox = cache
            .load_statusline_observation(Provider::Agy)
            .unwrap()
            .unwrap()
            .snapshot;
        let seen_b = mailbox.session_seen_unix["conversation-live-b"];
        let mut snapshot = cache.load(Provider::Agy).unwrap().unwrap();
        // Turned off before B and C last reported; A never did since.
        snapshot.statusline_off_since = Some(seen_b - 1);
        let state = dir.path().join("state");
        let titles = state.join("agy-titles");
        std::fs::create_dir_all(&titles).unwrap();
        for (id, title) in [
            ("conversation-live-a", "止めた会話"),
            ("conversation-live-b", "続く会話B"),
            ("conversation-live-c", "続く会話C"),
        ] {
            std::fs::write(titles.join(id), title).unwrap();
        }
        crate::prefs::testing::with_env(&[("XDG_STATE_HOME", Some(state.as_os_str()))], || {
            let title = |id| agy_session_title(&cache, &snapshot, id);
            assert_eq!(title("conversation-live-a"), None);
            assert_eq!(title("conversation-live-b").as_deref(), Some("続く会話B"));
            assert_eq!(title("conversation-live-c").as_deref(), Some("続く会話C"));
        });
    }

    #[test]
    fn untitled_agy_seen_times_are_capped() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        for index in 0..140 {
            agy_hook(
                &cache,
                &agy_payload("w1:p1", &format!("conversation-untitled-{index}"), None),
            );
        }
        let mailbox = cache
            .load_statusline_observation(Provider::Agy)
            .unwrap()
            .unwrap()
            .snapshot;
        let untitled = mailbox
            .session_seen_unix
            .keys()
            .filter(|id| id.starts_with("conversation-untitled-"))
            .count();
        assert_eq!(untitled, 128);
        assert!(mailbox
            .session_seen_unix
            .contains_key("conversation-untitled-139"));
    }

    #[test]
    fn agy_titles_are_capped_by_conversation_recency() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut snapshot = ProviderSnapshot::new(Provider::Agy, Vec::new(), 1).session_local();
        for index in 0..crate::cache::MAX_STATUSLINE_SESSIONS {
            let id = format!("old-{index:03}");
            snapshot.session_summaries.insert(id.clone(), id.clone());
            snapshot.session_seen_unix.insert(id, 10 + index as u64);
        }
        std::fs::write(
            dir.path().join("agy-statusline.observation.json"),
            serde_json::to_vec(&crate::cache::StatuslineObservation {
                snapshot,
                payload: serde_json::json!({}),
            })
            .unwrap(),
        )
        .unwrap();
        // Sorts before every old id, so key order alone would evict it.
        agy_hook(&cache, &agy_payload("w1:p1", "a-new", Some("New")));
        agy_refresh(&cache);
        assert_eq!(agy_published_title(&cache, "w1:p1", "a-new"), "New");
        let saved = cache.load(Provider::Agy).unwrap().unwrap();
        assert_eq!(
            saved.session_summaries.len(),
            crate::cache::MAX_STATUSLINE_SESSIONS
        );
        assert!(!saved.session_summaries.contains_key("old-000"));
        assert!(saved.session_summaries.contains_key("old-001"));
    }

    #[test]
    fn legacy_statusline_mailbox_is_migrated_from_raw_session_evidence() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let legacy = serde_json::json!({
            "snapshot": { "provider":"claude", "source":"claude-statusline", "fetched_at_unix":100,
                "windows": [{"kind":"weekly","used_percent":99.0,"remaining_percent":1.0}],
                "session_windows": {"other":[{"kind":"weekly","used_percent":99.0,"remaining_percent":1.0}]}
            },
            "payload": {"session_id":"current", "rate_limits":{"seven_day":{"used_percentage":20.0}}}
        });
        std::fs::write(
            dir.path().join("claude-statusline.observation.json"),
            legacy.to_string(),
        )
        .unwrap();
        let fetched = load_statusline_snapshot(&cache, Provider::Claude).unwrap();
        assert!(fetched.snapshot.session_quota_only);
        assert_eq!(
            fetched
                .snapshot
                .window(WindowKind::Weekly)
                .unwrap()
                .used_percent,
            20.0
        );
        assert!(fetched.snapshot.session_windows.is_empty());
        assert_eq!(fetched.session_id.as_deref(), Some("current"));
    }

    #[test]
    fn a_provider_below_the_threshold_is_warned_about_once_until_it_recovers() {
        let alert = LowQuotaAlert::parse("10").unwrap();
        let (warn, state) = low_quota_transitions(alert, &low(&[("Claude", 8)]), &[]);
        assert_eq!(warn, vec!["Claude".to_string()]);
        assert_eq!(state, vec!["Claude".to_string()]);

        // Still low: remembered, and silent.
        let (warn, state) = low_quota_transitions(alert, &low(&[("Claude", 3)]), &state);
        assert!(warn.is_empty(), "{warn:?}");
        assert_eq!(state, vec!["Claude".to_string()]);

        // Recovered above the threshold: re-armed.
        let (warn, state) = low_quota_transitions(alert, &low(&[("Claude", 40)]), &state);
        assert!(warn.is_empty(), "{warn:?}");
        assert!(state.is_empty(), "{state:?}");

        let (warn, _) = low_quota_transitions(alert, &low(&[("Claude", 9)]), &state);
        assert_eq!(warn, vec!["Claude".to_string()]);
    }

    /// Closing the last pane of a provider must not re-arm its warning: the
    /// quota did not recover, the window into it just went away.
    #[test]
    fn a_provider_with_no_pane_in_this_pass_keeps_its_state() {
        let alert = LowQuotaAlert::parse("20").unwrap();
        let previous = vec!["Codex".to_string()];
        let (warn, state) = low_quota_transitions(alert, &low(&[("Claude", 90)]), &previous);
        assert!(warn.is_empty(), "{warn:?}");
        assert_eq!(state, previous);
    }

    #[test]
    fn the_threshold_is_inclusive_and_off_never_warns() {
        let alert = LowQuotaAlert::parse("10").unwrap();
        let (warn, _) = low_quota_transitions(alert, &low(&[("Grok", 10)]), &[]);
        assert_eq!(warn, vec!["Grok".to_string()]);
        let (warn, _) = low_quota_transitions(alert, &low(&[("Grok", 11)]), &[]);
        assert!(warn.is_empty(), "{warn:?}");
        let (warn, _) = low_quota_transitions(LowQuotaAlert::OFF, &low(&[("Grok", 0)]), &[]);
        assert!(warn.is_empty(), "{warn:?}");
    }

    /// Several panes on one provider are one quota, so they are one warning,
    /// reported at the lowest headroom any of them saw.
    #[test]
    fn panes_sharing_a_provider_collapse_to_one_entry() {
        let tokens = |provider: &str, headroom: Option<u8>| {
            let mut values = MetadataTokens::unavailable(Provider::Claude, "test");
            values.quota_provider = provider.to_string();
            values.quota_headroom = headroom;
            PaneTokens {
                pane_id: format!("w1:{provider}{headroom:?}"),
                quota: PaneQuotaUpdate::Replace(Box::new(values)),
                identity: None,
                context: None,
                cache: None,
                show_account_quota: true,
            }
        };
        let lowest = lowest_headroom_by_provider(&[
            tokens("Claude", Some(40)),
            tokens("Claude", Some(12)),
            tokens("Codex", None),
        ]);
        assert_eq!(lowest, low(&[("Claude", 12)]));
    }

    fn quota_tokens(pane_id: &str, provider: &str, headroom: Option<u8>) -> PaneTokens {
        let mut values = MetadataTokens::unavailable(Provider::Claude, "test");
        values.quota_provider = provider.to_string();
        values.quota_headroom = headroom;
        if headroom.is_some() {
            values.quota_week = "7d 12%".to_string();
        }
        PaneTokens {
            pane_id: pane_id.to_string(),
            quota: PaneQuotaUpdate::Replace(Box::new(values)),
            identity: None,
            context: None,
            cache: None,
            show_account_quota: true,
        }
    }

    #[test]
    #[ignore = "fork: vendor nesting is off (shares_login_quota)"]
    fn one_vendor_quota_row_stays_on_the_stable_pane() {
        let mut tokens = vec![
            quota_tokens("w1:p1", "Grok", Some(87)),
            quota_tokens("w1:p2", "Grok", Some(87)),
            quota_tokens("w1:p3", "Claude", Some(40)),
        ];
        let mut panes = vec![
            test_pane("w1:p1", Harness::Grok),
            test_pane("w1:p2", Harness::Grok),
            test_pane("w1:p3", Harness::Claude),
        ];
        panes[1].focused = true;
        mark_one_quota_row_per_vendor(&mut tokens, &panes);
        assert!(tokens[0].show_account_quota);
        assert!(!tokens[1].show_account_quota);
        assert!(tokens[2].show_account_quota);
    }

    #[test]
    #[ignore = "fork: vendor nesting is off (shares_login_quota)"]
    fn focusing_another_tab_does_not_move_the_vendor_quota_row() {
        let mut tokens = vec![
            quota_tokens("w1:p1", "Grok", Some(87)),
            quota_tokens("w1:p2", "Grok", Some(87)),
        ];
        let mut panes = vec![
            test_pane("w1:p1", Harness::Grok),
            test_pane("w1:p2", Harness::Grok),
        ];
        panes[1].status = AgentStatus::Working;
        panes[1].focused = true;
        mark_one_quota_row_per_vendor(&mut tokens, &panes);
        assert!(tokens[0].show_account_quota);
        assert!(!tokens[1].show_account_quota);
    }

    #[test]
    fn a_lone_vendor_pane_keeps_its_quota_row() {
        let mut tokens = vec![quota_tokens("w1:p1", "Grok", Some(87))];
        let panes = vec![test_pane("w1:p1", Harness::Grok)];
        mark_one_quota_row_per_vendor(&mut tokens, &panes);
        assert!(tokens[0].show_account_quota);
    }

    #[test]
    fn claude_panes_keep_their_own_quota_rows() {
        let mut tokens = vec![
            quota_tokens("w1:p1", "Claude", Some(40)),
            quota_tokens("w1:p2", "Claude", Some(12)),
        ];
        let panes = vec![
            test_pane("w1:p1", Harness::Claude),
            test_pane("w1:p2", Harness::Claude),
        ];
        mark_one_quota_row_per_vendor(&mut tokens, &panes);
        assert!(tokens[0].show_account_quota);
        assert!(tokens[1].show_account_quota);
    }

    #[test]
    #[ignore = "fork: vendor nesting is off (shares_login_quota)"]
    fn opencode_go_and_opencode_share_one_vendor_row() {
        let mut go = quota_tokens("w1:p1", "OpenCode Go", Some(40));
        go.identity = Some(crate::herdr::PaneIdentity {
            provider: "OpenCode Go".to_string(),
            model: "kimi-k2.5".to_string(),
        });
        let mut tokens = vec![go, quota_tokens("w1:p2", "OpenCode", Some(40))];
        let mut panes = vec![
            test_pane("w1:p1", Harness::OpenCode),
            test_pane("w1:p2", Harness::OpenCode),
        ];
        panes[1].focused = true;
        mark_one_quota_row_per_vendor(&mut tokens, &panes);
        assert!(tokens[0].show_account_quota);
        assert!(!tokens[1].show_account_quota);
    }

    #[test]
    fn each_space_keeps_its_own_vendor_row() {
        let mut other = test_pane("w9:p1", Harness::Grok);
        other.workspace_id = "w9".to_string();
        let mut tokens = vec![
            quota_tokens("w1:p1", "Grok", Some(87)),
            quota_tokens("w9:p1", "Grok", Some(87)),
        ];
        let mut panes = vec![test_pane("w1:p1", Harness::Grok), other];
        panes[0].focused = true;
        mark_one_quota_row_per_vendor(&mut tokens, &panes);
        assert!(tokens[0].show_account_quota);
        assert!(tokens[1].show_account_quota);
    }

    #[test]
    #[ignore = "fork: vendor nesting is off (shares_login_quota)"]
    fn a_stale_same_space_sibling_is_queued_to_drop_windows() {
        let mut focused = test_pane("w5:pA", Harness::Grok);
        focused.focused = true;
        focused.workspace_id = "w5".to_string();
        let mut extra = test_pane("w5:pD", Harness::Grok);
        extra.workspace_id = "w5".to_string();
        extra
            .tokens
            .insert("quota_week_inline_normal".to_string(), "7d 54%".to_string());
        let tokens = vec![quota_tokens("w5:pA", "Grok", Some(54))];
        let extras = vendor_row_sync_extras(&tokens, &[focused, extra]);
        assert_eq!(extras.len(), 1, "{extras:?}");
        assert_eq!(extras[0].pane_id, "w5:pD");
        assert!(!extras[0].show_account_quota);
    }

    #[test]
    #[ignore = "fork: vendor nesting is off (shares_login_quota)"]
    fn a_flat_representative_is_queued_when_a_sibling_joins() {
        let mut head = test_pane("w9:p1", Harness::Cursor);
        head.workspace_id = "w9".to_string();
        head.tokens
            .insert("quota_icon".to_string(), "x".to_string());
        head.tokens.insert(
            "quota_provider_model".to_string(),
            "Cursor/default".to_string(),
        );
        head.tokens
            .insert("quota_week_danger".to_string(), "7d 0%".to_string());
        let mut child = test_pane("w9:p7", Harness::Cursor);
        child.workspace_id = "w9".to_string();
        let tokens = vec![quota_tokens("w9:p7", "Cursor", Some(0))];
        let extras = vendor_row_sync_extras(&tokens, &[head, child]);
        assert_eq!(extras.len(), 1, "{extras:?}");
        assert_eq!(extras[0].pane_id, "w9:p1");
        assert!(extras[0].show_account_quota);
    }

    #[test]
    fn a_nested_head_with_share_windows_is_not_queued_from_a_child_event() {
        let mut head = test_pane("w5:pA", Harness::Grok);
        head.workspace_id = "w5".to_string();
        head.tokens.insert(
            "quota_share_week_inline_normal".to_string(),
            "7d 54%".to_string(),
        );
        let mut child = test_pane("w5:pD", Harness::Grok);
        child.workspace_id = "w5".to_string();
        child.focused = true;
        let tokens = vec![quota_tokens("w5:pD", "Grok", Some(54))];
        let extras = vendor_row_sync_extras(&tokens, &[head, child]);
        assert!(
            extras.iter().all(|extra| extra.pane_id != "w5:pA"),
            "share tokens already count as account windows: {extras:?}"
        );
    }

    #[test]
    #[ignore = "fork: vendor nesting is off (shares_login_quota)"]
    fn vendor_sync_does_not_queue_a_different_vendor() {
        let mut grok = test_pane("w5:pA", Harness::Grok);
        grok.workspace_id = "w5".to_string();
        let mut extra_grok = test_pane("w5:pD", Harness::Grok);
        extra_grok.workspace_id = "w5".to_string();
        extra_grok
            .tokens
            .insert("quota_week_inline_normal".to_string(), "7d 54%".to_string());
        let mut codex = test_pane("w5:pB", Harness::Codex);
        codex.workspace_id = "w5".to_string();
        let tokens = vec![quota_tokens("w5:pA", "Grok", Some(54))];
        let extras = vendor_row_sync_extras(&tokens, &[grok, extra_grok, codex]);
        assert_eq!(extras.len(), 1, "{extras:?}");
        assert_eq!(extras[0].pane_id, "w5:pD");
    }

    #[test]
    fn replaced_watch_binary_is_detected() {
        let started = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        assert!(watch_binary_is_newer(
            started,
            Some(started + Duration::from_secs(1))
        ));
        assert!(!watch_binary_is_newer(
            started,
            Some(started - Duration::from_secs(1))
        ));
        assert!(!watch_binary_is_newer(started, None));
    }

    #[test]
    fn successful_snapshot_is_kept_when_provider_refresh_fails() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let snapshot = ProviderSnapshot::new(
            Provider::Grok,
            vec![UsageWindow::new(WindowKind::Weekly, 42.5, None).unwrap()],
            1,
        );
        cache.save(&snapshot).unwrap();
        assert_eq!(cache.load(Provider::Grok).unwrap(), Some(snapshot));
    }

    /// Both legs of the shape have to be live: the layout comes from the
    /// state-dir cache the publish hooks can see, the meter size from the
    /// width Herdr is actually rendering.
    #[test]
    fn the_sidebar_shape_carries_both_the_chosen_layout_and_the_rendered_width() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path().join("cache"));
        cache.set_sidebar_layout(SidebarLayout::Gauges).unwrap();
        let state = directory.path().join("state");
        let shell = state.join("herdr/client-shell");
        std::fs::create_dir_all(&shell).unwrap();
        let absent_config = directory.path().join("absent.toml");
        for (width, cells) in [(26, 6), (35, 12)] {
            std::fs::write(
                shell.join("local-82d9e482d8820ee2.json"),
                format!("{{\"sidebar_width\": {width}}}"),
            )
            .unwrap();
            crate::prefs::testing::with_env(
                &[
                    ("HERDR_CONFIG_FILE", Some(absent_config.as_os_str())),
                    ("XDG_STATE_HOME", Some(state.as_os_str())),
                    (
                        "HERDR_SOCKET_PATH",
                        Some(std::ffi::OsStr::new("/test/herdr.sock")),
                    ),
                ],
                || {
                    let shape = sidebar_shape(&cache);
                    assert_eq!(shape.layout, SidebarLayout::Gauges);
                    assert_eq!(shape.meter_cells, Some(cells), "width {width}");
                },
            );
        }
    }

    #[test]
    fn missing_snapshot_does_not_overwrite_sidebar_with_unavailable() {
        let values = tokens_for_provider(None, 1, None, RowStyle::default());
        assert!(values.is_none());
    }

    /// The publish path reads the layout from the state dir. A layout on its
    /// own carries no meter, so a cache that has one recorded still publishes
    /// exactly what an empty cache publishes.
    #[test]
    fn a_recorded_sidebar_layout_does_not_change_a_published_token() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Claude,
            vec![crate::model::UsageWindow::new(
                WindowKind::FiveHour,
                58.0,
                Some(crate::model::ResetAt::from_unix_seconds(14_820)),
            )
            .unwrap()],
            0,
        );
        let unset = tokens_for_provider(
            Some(&snapshot),
            0,
            None,
            RowStyle::new(
                PercentStyle::default(),
                cache.sidebar_layout().unwrap_or_default().into(),
            ),
        );
        cache.set_sidebar_layout(SidebarLayout::Stacked).unwrap();
        let stacked = tokens_for_provider(
            Some(&snapshot),
            0,
            None,
            RowStyle::new(
                PercentStyle::default(),
                cache.sidebar_layout().unwrap_or_default().into(),
            ),
        );
        assert_eq!(cache.sidebar_layout(), Some(SidebarLayout::Stacked));
        assert_eq!(unset, stacked);
        assert_eq!(stacked.unwrap().quota_5h, "5h 42% 4h07m");
    }

    #[test]
    fn publish_row_reads_the_persisted_sidebar_pacing_choice() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .set_sidebar_pacing(crate::cli::SidebarPacing::On)
            .unwrap();
        assert_eq!(publish_row(&cache).pacing, crate::cli::SidebarPacing::On);
    }

    #[test]
    fn an_omp_oauth_account_without_usage_is_explicit_on_the_first_fetch() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let target = BillingTarget::omp("anthropic");
        let evidence = crate::omp::OmpEvidence {
            paths: crate::omp::OmpPaths {
                agent_dir: directory.path().join(".omp/agent"),
                sessions: directory.path().join(".omp/agent/sessions"),
            },
            provider_id: "anthropic".to_string(),
            account_pin: Some("account-pin".to_string()),
        };
        let update = omp_quota_with_refresh(
            &cache,
            &target,
            &evidence,
            100,
            RowStyle::default(),
            false,
            |_, _, _, _| OmpUsage::Unavailable,
        )
        .expect("explicit unavailable update");
        let PaneQuotaUpdate::Replace(values) = update else {
            panic!("expected replacement");
        };
        assert_eq!(values.quota_week, "");
        assert_eq!(
            values.quota_error.as_deref(),
            Some("omp reported no quota data")
        );
    }

    #[test]
    fn an_omp_failed_first_fetch_is_debounced_without_a_snapshot() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let target = BillingTarget::omp("anthropic");
        cache.mark_refresh_target(&target, 100).unwrap();
        let evidence = crate::omp::OmpEvidence {
            paths: crate::omp::OmpPaths {
                agent_dir: directory.path().join(".omp/agent"),
                sessions: directory.path().join(".omp/agent/sessions"),
            },
            provider_id: "anthropic".to_string(),
            account_pin: Some("account-pin".to_string()),
        };
        let update = omp_quota_with_refresh(
            &cache,
            &target,
            &evidence,
            120,
            RowStyle::default(),
            false,
            |_, _, _, _| panic!("debounced refresh must not run"),
        );
        assert!(
            matches!(update, Some(PaneQuotaUpdate::Replace(values)) if values.quota_error.is_some())
        );
    }

    #[test]
    fn an_expired_omp_window_bypasses_the_fetch_debounce() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let target = BillingTarget::omp("anthropic");
        cache
            .save_target(
                &target,
                &ProviderSnapshot::new(
                    Provider::Claude,
                    vec![window(WindowKind::FiveHour, 96.0, 1_000)],
                    900,
                )
                .with_account_id(Some("account-pin".to_string())),
            )
            .unwrap();
        cache.mark_refresh_target(&target, 980).unwrap();
        let evidence = crate::omp::OmpEvidence {
            paths: crate::omp::OmpPaths {
                agent_dir: directory.path().join(".omp/agent"),
                sessions: directory.path().join(".omp/agent/sessions"),
            },
            provider_id: "anthropic".to_string(),
            account_pin: Some("account-pin".to_string()),
        };
        let update = omp_quota_with_refresh(
            &cache,
            &target,
            &evidence,
            1_001,
            RowStyle::default(),
            false,
            |_, _, _, _| {
                OmpUsage::Account(Box::new(
                    ProviderSnapshot::new(
                        Provider::Claude,
                        vec![window(WindowKind::FiveHour, 0.0, 2_000)],
                        1_001,
                    )
                    .with_account_id(Some("account-pin".to_string())),
                ))
            },
        )
        .expect("refreshed update");
        let PaneQuotaUpdate::Replace(values) = update else {
            panic!("expected replacement");
        };
        assert!(
            values.quota_5h.starts_with("5h 100%"),
            "{}",
            values.quota_5h
        );
    }

    #[test]
    fn an_omp_usage_failure_keeps_the_same_accounts_last_good_snapshot() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let target = BillingTarget::omp("anthropic");
        let snapshot = ProviderSnapshot::new(
            Provider::Claude,
            vec![UsageWindow::new(WindowKind::Weekly, 42.0, None).unwrap()],
            90,
        )
        .with_account_id(Some("account-pin".to_string()));
        cache.save_target(&target, &snapshot).unwrap();
        let evidence = crate::omp::OmpEvidence {
            paths: crate::omp::OmpPaths {
                agent_dir: directory.path().join(".omp/agent"),
                sessions: directory.path().join(".omp/agent/sessions"),
            },
            provider_id: "anthropic".to_string(),
            account_pin: Some("account-pin".to_string()),
        };
        let update = omp_quota_with_refresh(
            &cache,
            &target,
            &evidence,
            200,
            RowStyle::default(),
            false,
            |_, _, _, _| OmpUsage::Unavailable,
        )
        .expect("last good update");
        let PaneQuotaUpdate::Replace(values) = update else {
            panic!("expected replacement");
        };
        assert_eq!(values.quota_week, "7d 58%");
        assert_eq!(values.quota_error, None);
    }

    #[test]
    fn other_account_snapshot_is_not_shown_as_the_current_quota() {
        let snapshot = ProviderSnapshot::new(
            Provider::Grok,
            vec![UsageWindow::new(WindowKind::Weekly, 100.0, None).unwrap()],
            1,
        )
        .with_account_id(Some("old-account".to_string()));
        let values = tokens_for_loaded_snapshot(
            Provider::Grok,
            Some(&snapshot),
            None,
            1,
            None,
            RowStyle::default(),
        )
        .unwrap();
        assert_eq!(values.quota_week, "");
        assert_eq!(values.quota_week_severity, None);
        assert_eq!(values.quota_month, "");
        assert_eq!(
            values.quota_error.as_deref(),
            Some("signed-in account changed")
        );
        // A failure must not masquerade as a lapsed prompt cache.
        assert_eq!(values.quota_cache_state, "");
    }

    #[test]
    fn a_monthly_snapshot_for_the_wrong_account_omits_window_rows() {
        let snapshot = ProviderSnapshot::new(
            Provider::Cursor,
            vec![UsageWindow::new(WindowKind::Monthly, 7.0, None).unwrap()],
            1,
        )
        .with_account_id(Some("old-account".to_string()));
        let values = tokens_for_loaded_snapshot(
            Provider::Cursor,
            Some(&snapshot),
            None,
            1,
            None,
            RowStyle::default(),
        )
        .unwrap();
        assert_eq!(values.quota_month, "");
        assert_eq!(values.quota_month_severity, None);
        assert_eq!(values.quota_week, "");
        assert_eq!(
            values.quota_error.as_deref(),
            Some("signed-in account changed")
        );
    }

    #[test]
    fn an_expired_cached_window_bypasses_the_fetch_debounce() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        for provider in Provider::ALL
            .into_iter()
            .chain(std::iter::once(Provider::OpenCodeGo))
        {
            cache
                .save(
                    &ProviderSnapshot::new(
                        provider,
                        vec![
                            window(WindowKind::FiveHour, 96.0, 1_000),
                            window(WindowKind::Weekly, 48.0, 10_000),
                        ],
                        900,
                    )
                    .with_account_id(Some("acc".into())),
                )
                .unwrap();
            cache
                .mark_refresh_account(provider, 980, Some("acc"))
                .unwrap();
            assert!(
                !should_skip_fetch_for_account(&cache, provider, false, 1_001, Some("acc"), None)
                    .unwrap(),
                "{}: a window that has already reset must be fetched inside debounce",
                provider.source()
            );
            cache
                .save(
                    &ProviderSnapshot::new(
                        provider,
                        vec![
                            window(WindowKind::FiveHour, 4.0, 2_000),
                            window(WindowKind::Weekly, 48.0, 10_000),
                        ],
                        1_001,
                    )
                    .with_account_id(Some("acc".into())),
                )
                .unwrap();
            cache
                .mark_refresh_account(provider, 1_001, Some("acc"))
                .unwrap();
            assert!(
                should_skip_fetch_for_account(&cache, provider, false, 1_030, Some("acc"), None)
                    .unwrap(),
                "{}: a still-current window must keep the debounce",
                provider.source()
            );
            cache
                .save(
                    &ProviderSnapshot::new(
                        provider,
                        vec![UsageWindow::new(WindowKind::Weekly, 48.0, None).unwrap()],
                        1_001,
                    )
                    .with_account_id(Some("acc".into())),
                )
                .unwrap();
            assert!(
                should_skip_fetch_for_account(&cache, provider, false, 1_030, Some("acc"), None)
                    .unwrap(),
                "{}: a window without a reset time cannot be proved expired",
                provider.source()
            );
        }
    }

    fn grok_gate(_: Provider) -> (Option<String>, Option<u64>) {
        (Some("acc".into()), None)
    }

    fn grok_cache_attempted_at(dir: &std::path::Path, attempt: u64) -> CacheStore {
        let cache = CacheStore::new(dir);
        cache
            .save(
                &ProviderSnapshot::new(
                    Provider::Grok,
                    vec![window(WindowKind::Weekly, 40.0, 1_000_000)],
                    900,
                )
                .with_account_id(Some("acc".into())),
            )
            .unwrap();
        cache
            .mark_refresh_account(Provider::Grok, attempt, Some("acc"))
            .unwrap();
        cache
    }

    #[test]
    fn a_scoped_watcher_refreshes_only_paneless_providers_in_its_scope() {
        let all = vec![Provider::Claude, Provider::Codex, Provider::Agy];
        assert_eq!(
            in_watch_scope(all.clone(), &[Provider::Agy]),
            vec![Provider::Agy]
        );
        assert!(in_watch_scope(all.clone(), &[Provider::Grok]).is_empty());
        assert_eq!(in_watch_scope(all.clone(), &Provider::ALL), all);
    }

    #[test]
    fn a_paneless_always_on_provider_is_due_only_after_five_minutes() {
        let directory = tempdir().unwrap();
        let cache = grok_cache_attempted_at(directory.path(), 1_000);
        let always_on = [Provider::Grok];
        let due = |now| paneless_due(&cache, &always_on, &[], now, grok_gate).unwrap();
        assert!(due(1_100).is_empty(), "inside 300 s the attempt is reused");
        assert!(due(1_299).is_empty());
        assert_eq!(due(1_300), vec![Provider::Grok]);
    }

    #[test]
    fn a_provider_with_a_pane_keeps_the_sixty_second_rule() {
        let directory = tempdir().unwrap();
        let cache = grok_cache_attempted_at(directory.path(), 1_000);
        let always_on = [Provider::Grok];
        let backed = [Provider::Grok];
        assert_eq!(debounce_seconds(Provider::Grok, &always_on, &backed), 60);
        assert_eq!(debounce_seconds(Provider::Grok, &always_on, &[]), 300);
        assert_eq!(debounce_seconds(Provider::Grok, &[], &[]), 60);
        // The pane path is not the paneless selection, and its own window is 60.
        assert!(paneless_due(&cache, &always_on, &backed, 1_100, grok_gate)
            .unwrap()
            .is_empty());
        assert!(!should_skip_fetch_within(
            &cache,
            Provider::Grok,
            false,
            1_100,
            Some("acc"),
            None,
            debounce_seconds(Provider::Grok, &always_on, &backed),
        )
        .unwrap());
    }

    #[test]
    fn a_paneless_provider_with_lapsed_windows_still_waits_out_five_minutes() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save(
                &ProviderSnapshot::new(
                    Provider::Grok,
                    vec![window(WindowKind::Weekly, 40.0, 500)],
                    400,
                )
                .with_account_id(Some("acc".into())),
            )
            .unwrap();
        cache
            .mark_refresh_account(Provider::Grok, 1_000, Some("acc"))
            .unwrap();
        let due = |now| paneless_due(&cache, &[Provider::Grok], &[], now, grok_gate).unwrap();
        assert!(
            due(1_299).is_empty(),
            "lapsed windows must not bypass 300 s"
        );
        assert_eq!(due(1_300), vec![Provider::Grok]);
        // The pane path keeps the bypass.
        assert!(!should_skip_fetch_for_account(
            &cache,
            Provider::Grok,
            false,
            1_030,
            Some("acc"),
            None
        )
        .unwrap());
    }

    #[test]
    fn an_idle_grok_pane_does_not_hide_grok_from_the_paneless_pass() {
        let panes = [test_pane("w1:p1", Harness::Grok)];
        assert!(!paneless_backed(&panes, &[]).contains(&Provider::Grok));
        assert!(paneless_backed(&panes, &["w1:p1".to_string()]).contains(&Provider::Grok));
        // Other providers keep their pane-backed rule.
        let panes = [test_pane("w1:p1", Harness::Codex)];
        assert!(paneless_backed(&panes, &[]).contains(&Provider::Codex));
    }

    #[test]
    fn a_failed_refresh_says_so_in_the_row_and_gives_up_the_headroom() {
        let row = summary_row(crate::cli::SummaryFormat::Lines);
        let mut snapshot = ProviderSnapshot::new(
            Provider::Grok,
            vec![window(WindowKind::Weekly, 40.0, SUMMARY_NOW + 86_400)],
            SUMMARY_NOW - 7_200,
        );
        snapshot.refresh_failure = Some(RefreshFailure::LoginExpired);
        let tokens = workspace_summary(std::slice::from_ref(&snapshot), SUMMARY_NOW, row, &[]);
        assert_eq!(tokens["quota_acct_gk_w1_unknown"], "7d login expired");

        snapshot.refresh_failure = Some(RefreshFailure::Stale);
        let tokens = workspace_summary(std::slice::from_ref(&snapshot), SUMMARY_NOW, row, &[]);
        assert_eq!(tokens["quota_acct_gk_w1_unknown"], "7d stale 2h");

        let pane = MetadataTokens::from_snapshot_for_pane_with_row(
            &snapshot,
            SUMMARY_NOW,
            None,
            RowStyle::new(PercentStyle::default(), SidebarShape::default()),
        );
        assert_eq!(pane.quota_week, "7d stale 2h");
        assert_eq!(
            pane.quota_week_severity,
            Some(crate::model::Severity::Unknown)
        );
        assert_eq!(pane.quota_headroom, None);
    }

    /// Points the Grok auth path at `path` until dropped.
    struct GrokAuthFile(Option<std::ffi::OsString>);
    impl GrokAuthFile {
        fn at(path: &std::path::Path) -> Self {
            let saved = std::env::var_os("GROK_AUTH_FILE");
            std::env::set_var("GROK_AUTH_FILE", path);
            Self(saved)
        }
    }
    impl Drop for GrokAuthFile {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => std::env::set_var("GROK_AUTH_FILE", value),
                None => std::env::remove_var("GROK_AUTH_FILE"),
            }
        }
    }

    fn grok_footer(cache: &CacheStore) -> BTreeMap<String, String> {
        let row = summary_row(crate::cli::SummaryFormat::Lines);
        desired_workspace_summary(cache, &[Provider::Grok], CacheStore::now_unix(), row)
    }

    #[test]
    fn a_machine_that_never_signed_in_to_grok_gets_no_failure_row() {
        let _env = crate::providers::test_support::env_guard();
        let directory = tempdir().unwrap();
        let _auth = GrokAuthFile::at(&directory.path().join("absent.json"));
        let cache = CacheStore::new(directory.path());
        mark_refresh_failure(&cache, Provider::Grok, RefreshFailure::LoginExpired).unwrap();
        assert!(cache.load(Provider::Grok).unwrap().is_none());
        assert!(grok_footer(&cache).is_empty());
    }

    #[test]
    fn a_failure_before_the_first_reading_still_shows_a_row() {
        let _env = crate::providers::test_support::env_guard();
        let directory = tempdir().unwrap();
        let auth = directory.path().join("auth.json");
        std::fs::write(&auth, r#"{"x":{"key":"fake","user_id":"u1"}}"#).unwrap();
        let _auth = GrokAuthFile::at(&auth);
        let cache = CacheStore::new(directory.path());

        mark_refresh_failure(&cache, Provider::Grok, RefreshFailure::Stale).unwrap();
        let snapshot = cache.load(Provider::Grok).unwrap().unwrap();
        assert!(snapshot.windows.is_empty());
        assert_eq!(snapshot.account_id.as_deref(), Some("u1"));
        assert_eq!(
            grok_footer(&cache)["quota_acct_gk_w1_unknown"],
            "quota unavailable"
        );

        mark_refresh_failure(&cache, Provider::Grok, RefreshFailure::LoginExpired).unwrap();
        assert_eq!(
            grok_footer(&cache)["quota_acct_gk_w1_unknown"],
            "login expired"
        );

        // Without the footer, the pane says it instead.
        let snapshot = cache.load(Provider::Grok).unwrap().unwrap();
        let pane = MetadataTokens::from_snapshot_for_pane_with_row(
            &snapshot,
            CacheStore::now_unix(),
            None,
            RowStyle::new(PercentStyle::default(), SidebarShape::default()),
        );
        assert_eq!(pane.quota_error.as_deref(), Some("login expired"));
    }

    #[test]
    fn a_removed_login_shows_login_expired_instead_of_dropping_the_row() {
        let _env = crate::providers::test_support::env_guard();
        let directory = tempdir().unwrap();
        let _auth = GrokAuthFile::at(&directory.path().join("absent.json"));
        let cache = CacheStore::new(directory.path());
        cache
            .save(
                &ProviderSnapshot::new(
                    Provider::Grok,
                    vec![window(WindowKind::Weekly, 40.0, 4_000_000_000)],
                    900,
                )
                .with_account_id(Some("gone".into())),
            )
            .unwrap();
        let outcome = refresh_provider(&cache, Provider::Grok, true, &[], 60).unwrap();
        assert!(outcome.error.is_some());
        assert!(!outcome.available);
        let footer = grok_footer(&cache);
        assert_eq!(footer["quota_acct_gk_w1_unknown"], "login expired");
        assert!(footer.keys().all(|name| !name.contains("danger")));
    }

    #[test]
    fn a_failure_under_a_new_login_never_shows_the_old_logins_windows() {
        let _env = crate::providers::test_support::env_guard();
        let directory = tempdir().unwrap();
        let auth = directory.path().join("auth.json");
        std::fs::write(&auth, r#"{"x":{"key":"fake","user_id":"new"}}"#).unwrap();
        let _auth = GrokAuthFile::at(&auth);
        let cache = CacheStore::new(directory.path());
        cache
            .save(
                &ProviderSnapshot::new(
                    Provider::Grok,
                    vec![window(WindowKind::Weekly, 40.0, 4_000_000_000)],
                    900,
                )
                .with_account_id(Some("old".into())),
            )
            .unwrap();
        mark_refresh_failure(&cache, Provider::Grok, RefreshFailure::Stale).unwrap();
        let snapshot = cache.load(Provider::Grok).unwrap().unwrap();
        assert!(snapshot.windows.is_empty());
        assert_eq!(snapshot.account_id.as_deref(), Some("new"));
    }

    #[test]
    fn a_grok_failure_is_recorded_and_a_new_reading_clears_it() {
        let _env = crate::providers::test_support::env_guard();
        let directory = tempdir().unwrap();
        let auth = directory.path().join("auth.json");
        std::fs::write(&auth, r#"{"x":{"key":"fake","user_id":"acc"}}"#).unwrap();
        let _auth = GrokAuthFile::at(&auth);
        let cache = CacheStore::new(directory.path());

        let reading = ProviderSnapshot::new(
            Provider::Grok,
            vec![window(WindowKind::Weekly, 40.0, 4_000_000_000)],
            900,
        )
        .with_account_id(Some("acc".into()));
        cache.save(&reading).unwrap();
        mark_refresh_failure(&cache, Provider::Grok, RefreshFailure::LoginExpired).unwrap();
        let marked = cache.load(Provider::Grok).unwrap().unwrap();
        assert_eq!(marked.refresh_failure, Some(RefreshFailure::LoginExpired));
        assert_eq!(marked.fetched_at_unix, 900);

        let mut fresh = reading.clone();
        cache
            .save_preserving_diagnostics_for_sessions(&mut fresh, &[], None)
            .unwrap();
        assert_eq!(
            cache.load(Provider::Grok).unwrap().unwrap().refresh_failure,
            None
        );
    }

    #[test]
    fn a_failed_paneless_refresh_records_the_attempt_and_keeps_the_snapshot() {
        // No Grok auth file: the fetch fails locally, before any request.
        let _env = crate::providers::test_support::env_guard();
        let directory = tempdir().unwrap();
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("GROK_AUTH_FILE", value),
                    None => std::env::remove_var("GROK_AUTH_FILE"),
                }
            }
        }
        let _restore = Restore(std::env::var_os("GROK_AUTH_FILE"));
        std::env::set_var("GROK_AUTH_FILE", directory.path().join("missing.json"));
        let cache = grok_cache_attempted_at(directory.path(), 1);
        cache
            .save(
                &ProviderSnapshot::new(
                    Provider::Grok,
                    vec![window(WindowKind::Weekly, 40.0, 4_000_000_000)],
                    900,
                )
                .with_account_id(None),
            )
            .unwrap();
        let outcome = refresh_provider(&cache, Provider::Grok, false, &[], 300).unwrap();
        assert!(outcome.error.is_some(), "the fetch must have failed");
        let marked = std::fs::read_to_string(directory.path().join("grok.refresh")).ok();
        let now = CacheStore::now_unix();
        assert!(
            cache.should_debounce(Provider::Grok, now, 300).unwrap(),
            "the failed attempt must count as an attempt (marker: {marked:?})"
        );
        let kept = cache.load(Provider::Grok).unwrap().unwrap();
        assert_eq!(kept.fetched_at_unix, 900);
        assert_eq!(kept.refresh_failure, Some(RefreshFailure::LoginExpired));
    }

    #[test]
    fn debounce_does_not_keep_another_accounts_grok_snapshot() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let snapshot = ProviderSnapshot::new(
            Provider::Grok,
            vec![UsageWindow::new(WindowKind::Weekly, 100.0, None).unwrap()],
            1,
        )
        .with_account_id(Some("old-account".to_string()));
        cache.save(&snapshot).unwrap();
        cache.mark_refresh(Provider::Grok, 100).unwrap();
        assert!(
            !should_skip_fetch(&cache, Provider::Grok, false, 120, PANE_DEBOUNCE_SECONDS).unwrap(),
            "a snapshot for another Grok login must be fetched even inside the debounce window"
        );
    }

    // Reading a pane repaints it, which visibly scrolls the agent's terminal.
    // An event must name exactly one pane to read, so the other panes of the
    // same provider are left alone.
    #[test]
    fn unknown_and_opencode_events_select_no_collectors() {
        // `event` reads the agent name straight off the payload, so this is
        // the exact chain that decides whether a watch may start.
        fn collector(payload: &str) -> Option<Provider> {
            let value: Value = serde_json::from_str(payload).unwrap();
            let agent = find_agent(&value)?;
            Harness::from_agent_name(agent)?.billing()
        }

        assert_eq!(
            collector(
                r#"{"event":"pane_agent_status_changed",
                    "data":{"pane_id":"w1:p9","agent":"opencode","status":"working"}}"#
            ),
            None
        );
        assert_eq!(
            collector(r#"{"data":{"agent":"OpenCode","status":"working"}}"#),
            None
        );
        assert_eq!(
            collector(r#"{"data":{"agent":"cursor","status":"working"}}"#),
            Some(Provider::Cursor)
        );
        assert_eq!(
            collector(r#"{"data":{"agent":"amp","status":"working"}}"#),
            None
        );
        assert_eq!(
            collector(r#"{"data":{"agent":"claude-code","pane_id":"w1:p1"}}"#),
            Some(Provider::Claude)
        );
    }

    #[test]
    fn event_payload_names_the_single_pane_whose_topic_may_be_read() {
        let value: Value = serde_json::from_str(
            r#"{"event":"pane_agent_status_changed",
                "data":{"pane_id":"w1:p2","agent":"grok","status":"working"}}"#,
        )
        .unwrap();
        assert_eq!(find_pane_id(&value), Some("w1:p2"));
        assert_eq!(find_agent(&value), Some("grok"));
    }

    #[test]
    fn an_event_without_a_pane_reads_no_pane_at_all() {
        let value: Value =
            serde_json::from_str(r#"{"event":"x","data":{"agent":"claude"}}"#).unwrap();
        assert_eq!(find_pane_id(&value), None);
    }

    #[test]
    fn status_events_start_pulses_only_for_working_turns() {
        let working: Value =
            serde_json::from_str(r#"{"data":{"agent":"codex","agent_status":"working"}}"#).unwrap();
        let idle: Value =
            serde_json::from_str(r#"{"data":{"agent":"codex","status":"idle"}}"#).unwrap();
        assert!(find_status(&working).is_some_and(is_working_status));
        assert_eq!(find_status(&idle), Some("idle"));
    }

    #[test]
    fn workspace_focus_events_name_the_space_without_a_pane() {
        let value: Value = serde_json::from_str(
            r#"{"event":"workspace_focused","data":{"type":"workspace_focused","workspace_id":"w9"}}"#,
        )
        .unwrap();
        assert_eq!(find_pane_id(&value), None);
    }

    #[test]
    fn unfocused_idle_after_working_becomes_unseen_teal() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("w1:p2", Harness::Cursor);
        pane.status = AgentStatus::Idle;
        pane.focused = false;
        pane.tokens
            .insert("quota_icon_working".into(), "yellow".into());

        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.status, AgentStatus::Done);
        assert_eq!(pane.icon_status(), AgentStatus::Done);
        assert!(cache.icon_attention().unseen.contains("w1:p2"));
        assert!(!cache.icon_attention().working.contains("w1:p2"));
    }

    #[test]
    fn working_set_survives_lost_working_icon() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut working = test_pane("w1:p2", Harness::Cursor);
        working.status = AgentStatus::Working;
        apply_icon_attention(
            std::slice::from_mut(&mut working),
            &cache,
            None,
            false,
            false,
        )
        .unwrap();
        assert!(cache.icon_attention().working.contains("w1:p2"));

        // Production trap: watch painted idle white and cleared the yellow
        // twin before the completion event ran. The working set must still
        // force teal.
        let mut idle = test_pane("w1:p2", Harness::Cursor);
        idle.status = AgentStatus::Idle;
        idle.focused = false;
        idle.tokens.insert("quota_icon".into(), "white".into());
        apply_icon_attention(std::slice::from_mut(&mut idle), &cache, None, false, false).unwrap();
        assert_eq!(idle.status, AgentStatus::Done);
        assert_eq!(idle.icon_status(), AgentStatus::Done);
        assert!(cache.icon_attention().unseen.contains("w1:p2"));
    }

    #[test]
    fn focused_completion_waits_for_focus_event() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("w1:p1", Harness::Cursor);
        pane.status = AgentStatus::Idle;
        pane.focused = true;
        pane.tokens
            .insert("quota_icon_working".into(), "yellow".into());

        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.status, AgentStatus::Done);
        assert_eq!(pane.icon_status(), AgentStatus::Done);
        assert!(cache.icon_attention().unseen.contains("w1:p1"));
    }

    #[test]
    fn completion_stays_teal_until_a_later_focus_event() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("w1:p1", Harness::Cursor);
        pane.status = AgentStatus::Working;
        pane.focused = true;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Working);

        // A turn can finish in the pane that is already focused. Completion
        // is still unseen until a subsequent pane.focused acknowledgement.
        pane.status = AgentStatus::Idle;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Done);

        // Inventory refreshes must preserve that green state.
        pane.status = AgentStatus::Idle;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, true, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Done);

        apply_icon_attention(
            std::slice::from_mut(&mut pane),
            &cache,
            Some("w1:p1"),
            false,
            false,
        )
        .unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Idle);

        // Herdr may briefly return its old done status after the focus hook.
        pane.status = AgentStatus::Done;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Idle);

        pane.status = AgentStatus::Idle;
        pane.tokens
            .insert("quota_icon_working".into(), "stale yellow".into());
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Idle);

        // A later, explicit working event is a new turn and restores yellow.
        pane.status = AgentStatus::Working;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Idle);
        pane.status = AgentStatus::Working;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, true).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Working);
    }

    #[test]
    fn plain_unfocused_idle_does_not_become_teal() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("w1:p3", Harness::Grok);
        pane.status = AgentStatus::Idle;
        pane.focused = false;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.status, AgentStatus::Idle);
        assert_eq!(pane.icon_status(), AgentStatus::Idle);
        assert!(cache.icon_attention().unseen.is_empty());
    }

    #[test]
    fn single_pane_update_does_not_drop_sibling_unseen() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut other = test_pane("w1:p9", Harness::Grok);
        other.status = AgentStatus::Idle;
        other.focused = false;
        other
            .tokens
            .insert("quota_icon_working".into(), "yellow".into());
        apply_icon_attention(std::slice::from_mut(&mut other), &cache, None, false, false).unwrap();
        assert!(cache.icon_attention().unseen.contains("w1:p9"));

        let mut pane = test_pane("w1:p1", Harness::Cursor);
        pane.status = AgentStatus::Working;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert!(
            cache.icon_attention().unseen.contains("w1:p9"),
            "event for another pane must not drop sibling unseen"
        );
        assert!(cache.icon_attention().working.contains("w1:p1"));
    }

    #[test]
    fn force_seen_clears_unseen_even_when_inventory_is_unfocused() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("w1:p1", Harness::Cursor);
        pane.status = AgentStatus::Idle;
        pane.focused = false;
        pane.tokens.insert("quota_icon_done".into(), "teal".into());
        let mut attention = cache.icon_attention();
        attention.unseen.insert("w1:p1".into());
        cache.set_icon_attention(&attention).unwrap();

        apply_icon_attention(
            std::slice::from_mut(&mut pane),
            &cache,
            Some("w1:p1"),
            false,
            false,
        )
        .unwrap();
        assert!(pane.focused);
        assert_eq!(pane.status, AgentStatus::Idle);
        assert_eq!(pane.icon_status(), AgentStatus::Idle);
        assert!(!cache.icon_attention().unseen.contains("w1:p1"));
    }

    #[test]
    fn focus_change_uses_last_focused_and_keeps_other_green_panes() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut previous = test_pane("w1:p1", Harness::Cursor);
        previous.focused = true;
        previous.status = AgentStatus::Working;
        apply_icon_attention(
            std::slice::from_mut(&mut previous),
            &cache,
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            cache.icon_attention().last_focused.as_deref(),
            Some("w1:p1")
        );
        previous.status = AgentStatus::Idle;
        previous
            .tokens
            .insert("quota_icon_working".into(), "yellow".into());
        apply_icon_attention(
            std::slice::from_mut(&mut previous),
            &cache,
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(previous.status, AgentStatus::Done);

        previous.focused = false;
        previous.tokens.remove("quota_icon_working");
        previous
            .tokens
            .insert("quota_icon_done".into(), "green".into());
        let mut next = test_pane("w2:p2", Harness::Grok);
        next.focused = true;
        let mut unrelated = test_pane("w1:p3", Harness::Codex);
        unrelated.status = AgentStatus::Done;
        unrelated
            .tokens
            .insert("quota_icon_done".into(), "green".into());
        let mut panes = [previous, next, unrelated];
        apply_icon_attention(&mut panes, &cache, Some("w2:p2"), false, false).unwrap();
        assert_eq!(panes[0].status, AgentStatus::Idle);
        assert_eq!(panes[2].status, AgentStatus::Done);
        assert_eq!(
            cache.icon_attention().last_focused.as_deref(),
            Some("w2:p2")
        );
    }

    #[test]
    fn focused_working_event_records_the_pane_before_its_completion() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut attention = cache.icon_attention();
        attention.last_focused = Some("w1:p1".into());
        cache.set_icon_attention(&attention).unwrap();

        let mut pane = test_pane("w1:p2", Harness::Cursor);
        pane.focused = true;
        pane.status = AgentStatus::Working;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, true).unwrap();
        assert_eq!(
            cache.icon_attention().last_focused.as_deref(),
            Some("w1:p2")
        );

        pane.status = AgentStatus::Idle;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.status, AgentStatus::Done);
        assert!(cache.icon_attention().unseen.contains("w1:p2"));
        assert_eq!(
            cache.icon_attention().last_focused.as_deref(),
            Some("w1:p2")
        );
    }

    #[test]
    fn unfocused_done_keeps_teal_icon_status() {
        let mut pane = test_pane("w1:p2", Harness::Grok);
        pane.status = AgentStatus::Done;
        pane.focused = false;
        assert_eq!(
            pane.icon_status(),
            AgentStatus::Done,
            "unfocused completion must stay teal until focused"
        );

        pane.focused = true;
        assert_eq!(
            pane.icon_status(),
            AgentStatus::Done,
            "inventory focus alone does not acknowledge a completion"
        );

        pane.focused = false;
        pane.status = AgentStatus::Idle;
        pane.tokens.insert("quota_icon_done".into(), "teal".into());
        assert_eq!(
            pane.icon_status(),
            AgentStatus::Idle,
            "a leftover done token must not restore teal"
        );
    }

    #[test]
    fn hydrate_done_tokens_only_when_attention_file_is_missing() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("w1:p2", Harness::Cursor);
        pane.status = AgentStatus::Idle;
        pane.focused = false;
        pane.tokens.insert("quota_icon_done".into(), "teal".into());
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.status, AgentStatus::Done);
        assert!(cache.icon_attention().unseen.contains("w1:p2"));

        pane.status = AgentStatus::Idle;
        apply_icon_attention(
            std::slice::from_mut(&mut pane),
            &cache,
            Some("w1:p2"),
            false,
            false,
        )
        .unwrap();
        assert_eq!(pane.status, AgentStatus::Idle);
        assert!(!cache.icon_attention().unseen.contains("w1:p2"));

        pane.focused = false;
        pane.status = AgentStatus::Idle;
        pane.tokens.insert("quota_icon_done".into(), "stale".into());
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(
            pane.status,
            AgentStatus::Idle,
            "after mark-seen, stale done token must not come back"
        );
        assert!(!cache.icon_attention().unseen.contains("w1:p2"));
    }

    #[test]
    fn stale_done_icon_keeps_the_watcher_alive_until_cleared() {
        let mut pane = test_pane("w1:p1", Harness::Cursor);
        pane.status = AgentStatus::Done;
        pane.focused = false;
        pane.tokens.insert("quota_icon_done".into(), "teal".into());
        assert!(
            !has_stale_done_icon(&pane),
            "unfocused done is intentional teal, not stale"
        );

        pane.focused = true;
        assert!(has_stale_done_icon(&pane), "focused done must be cleared");

        pane.focused = false;
        pane.status = AgentStatus::Idle;
        assert!(
            !has_stale_done_icon(&pane),
            "unfocused idle+done_token stays until focus"
        );
    }

    /// The identity half of the idle-switch check compares what the pane
    /// shows with what the session row names, and nothing else.
    #[test]
    fn an_idle_hermes_pane_is_stale_when_its_identity_moved() {
        let identity = crate::herdr::PaneIdentity {
            provider: "Codex".to_string(),
            model: "model-b".to_string(),
        };
        let mut pane = test_pane("w1:p1", Harness::Hermes);
        assert!(identity_has_drifted(&pane, &identity), "never published");
        pane.tokens
            .insert("quota_model".to_string(), "model-a".to_string());
        pane.tokens
            .insert("quota_provider".to_string(), "Codex".to_string());
        assert!(identity_has_drifted(&pane, &identity), "model switched");
        pane.tokens
            .insert("quota_model".to_string(), "model-b".to_string());
        assert!(!identity_has_drifted(&pane, &identity));
        pane.tokens
            .insert("quota_provider".to_string(), "Grok".to_string());
        assert!(identity_has_drifted(&pane, &identity), "provider switched");
        // A narrow sidebar publishes no provider token.
        pane.tokens.remove("quota_provider");
        assert!(!identity_has_drifted(&pane, &identity));
    }

    #[cfg(unix)]
    mod hermes_bridge {
        use super::*;
        use crate::providers::hermes::testing::{record, write};
        use std::path::Path;

        const NOW: u64 = 2_000;

        /// A Hermes pane carrying bars a confirmed provider left behind:
        /// another harness ran in it before, or an earlier credential did.
        fn pane_with_bars() -> AgentPane {
            let mut pane = test_pane_with_session("w1:p1", Harness::Hermes, "s1");
            for (name, value) in [
                ("quota_provider", "Codex"),
                ("quota_model", "model-a"),
                ("quota_5h_normal", "5h 10% 1h"),
                ("quota_week_normal", "7d 20% 3d"),
                ("quota_headroom", "080"),
            ] {
                pane.tokens.insert(name.to_string(), value.to_string());
            }
            pane
        }

        fn hermes_home(provider: &str, model: &str) -> tempfile::TempDir {
            let home = tempdir().unwrap();
            crate::hermes::write_fixture_db(home.path(), &[("s1", model, provider, "", "")]);
            home
        }

        fn resolved(pane: &AgentPane, home: &Path) -> route::ResolvedPane {
            route::resolve_hermes_with_identity(
                pane.session.as_ref().and_then(|session| session.id()),
                Some(home.to_path_buf()),
            )
        }

        fn published(cache: &CacheStore, pane: &mut AgentPane, home: &Path) -> PaneTokens {
            let resolved = resolved(pane, home);
            resolved_pane_tokens(cache, pane, resolved, NOW, RowStyle::default(), true)
                .unwrap()
                .expect("a pane carrying plugin rows is always rewritten")
        }

        fn week_row(tokens: &PaneTokens) -> Option<String> {
            match &tokens.quota {
                PaneQuotaUpdate::Replace(values) => Some(values.quota_week.clone()),
                PaneQuotaUpdate::Clear => None,
                PaneQuotaUpdate::Preserve => panic!("a Hermes pane with rows is never preserved"),
            }
        }

        /// Without a bridge reading no quota is attributable to a Hermes
        /// pane, whatever provider its row names: bars already on the pane
        /// are removed, the model stays, and nothing is fetched or cached.
        #[test]
        fn a_hermes_pane_without_a_bridge_reading_never_keeps_or_gains_bars() {
            for (model, provider, shown) in [
                ("model-a", "openai-codex", "Codex"),
                ("model-c", "anthropic", "Claude"),
                ("model-g", "xai-oauth", "Grok"),
            ] {
                let state = tempdir().unwrap();
                let cache = CacheStore::new(state.path());
                let home = hermes_home(provider, model);
                let mut pane = pane_with_bars();
                let tokens = published(&cache, &mut pane, home.path());
                assert_eq!(week_row(&tokens), None, "{provider}");
                let identity = tokens.identity.expect("identity");
                assert_eq!(
                    (identity.provider.as_str(), identity.model.as_str()),
                    (shown, model)
                );
                assert_eq!(std::fs::read_dir(state.path()).unwrap().count(), 0);
            }
        }

        /// A session that cannot be looked up is not a reason to keep the
        /// last provider's numbers on screen — even with a bridge record.
        #[test]
        fn an_unreadable_hermes_session_drops_the_previous_providers_bars() {
            let state = tempdir().unwrap();
            let cache = CacheStore::new(state.path());
            let _producer = write(state.path(), "s1", &record("w1:p1", "s1", 40.0));
            let home = tempdir().unwrap();
            // No database at all, then a database without this session.
            for write_other_row in [false, true] {
                if write_other_row {
                    crate::hermes::write_fixture_db(
                        home.path(),
                        &[("other", "model-a", "openai-codex", "", "")],
                    );
                }
                let mut pane = pane_with_bars();
                let tokens = published(&cache, &mut pane, home.path());
                assert_eq!(week_row(&tokens), None);
                assert!(tokens.identity.is_none());
            }
            let mut pane = pane_with_bars();
            pane.session = None;
            let tokens = published(&cache, &mut pane, home.path());
            assert_eq!(week_row(&tokens), None);
        }

        /// The bars of a Hermes pane are its own live session's reading, shown
        /// under the provider the session row names, and gone the moment any
        /// link in the proof breaks.
        #[test]
        fn a_live_bridge_reading_is_the_only_quota_a_hermes_pane_shows() {
            let state = tempdir().unwrap();
            let cache = CacheStore::new(state.path());
            let home = hermes_home("openai-codex", "model-a");
            let producer = write(state.path(), "s1", &record("w1:p1", "s1", 40.0));

            let mut pane = pane_with_bars();
            let tokens = published(&cache, &mut pane, home.path());
            let row = week_row(&tokens).expect("the session's own reading");
            assert!(row.starts_with("7d 60%"), "{row}");
            let PaneQuotaUpdate::Replace(values) = &tokens.quota else {
                unreachable!()
            };
            // The stale 5h bar from the previous occupant is not carried over.
            assert!(values.quota_5h.is_empty());
            assert_eq!(values.quota_provider, "Hermes");
            let identity = tokens.identity.as_ref().expect("identity");
            assert_eq!(identity.provider, "Codex");
            // Nothing is copied into this plugin's cache, least of all under Codex.
            assert_eq!(cache.load(Provider::Codex).unwrap(), None);
            assert_eq!(cache.load(Provider::Hermes).unwrap(), None);

            // Another pane showing the same session id (resumed elsewhere).
            let mut elsewhere = pane_with_bars();
            elsewhere.pane_id = "w1:p2".to_string();
            assert_eq!(
                week_row(&published(&cache, &mut elsewhere, home.path())),
                None
            );

            // `/model` moved the session to another provider; the producer has
            // not rewritten its record yet.
            let switched = hermes_home("anthropic", "model-c");
            let mut pane = pane_with_bars();
            let tokens = published(&cache, &mut pane, switched.path());
            assert_eq!(week_row(&tokens), None);
            assert_eq!(tokens.identity.expect("identity").provider, "Claude");

            // The producer rotated its credential: a new epoch, no quota yet.
            let mut rotated = record("w1:p1", "s1", 40.0);
            rotated["route"]["epoch"] = serde_json::json!(4);
            drop(producer);
            let producer = write(state.path(), "s1", &rotated);
            let mut pane = pane_with_bars();
            assert_eq!(week_row(&published(&cache, &mut pane, home.path())), None);
            rotated["quota"] = serde_json::Value::Null;
            drop(producer);
            let producer = write(state.path(), "s1", &rotated);
            let mut pane = pane_with_bars();
            assert_eq!(week_row(&published(&cache, &mut pane, home.path())), None);

            // Hermes exited: the record is still there, its producer is not.
            drop(producer);
            let producer = write(state.path(), "s1", &record("w1:p1", "s1", 40.0));
            let mut pane = pane_with_bars();
            assert!(week_row(&published(&cache, &mut pane, home.path())).is_some());
            drop(producer);
            let mut pane = pane_with_bars();
            assert_eq!(week_row(&published(&cache, &mut pane, home.path())), None);
        }

        /// The cache ratio is the session's own usage row, not the bridge's:
        /// it is published with or without a live reading.
        #[test]
        fn a_hermes_pane_carries_its_session_cache_with_or_without_a_bridge() {
            let state = tempdir().unwrap();
            let cache = CacheStore::new(state.path());
            let home = hermes_home("openai-codex", "model-a");
            crate::hermes::write_usage_fixture(
                home.path(),
                &[("model-a", "openai-codex", "", 10, 290, Some(1_900.0))],
            );
            let read_tokens = |tokens: &PaneTokens| tokens.cache.as_ref().map(|c| c.read_tokens);

            let tokens = published(&cache, &mut pane_with_bars(), home.path());
            assert_eq!(week_row(&tokens), None);
            assert_eq!(read_tokens(&tokens), Some(290));

            let _producer = write(state.path(), "s1", &record("w1:p1", "s1", 40.0));
            let tokens = published(&cache, &mut pane_with_bars(), home.path());
            assert!(week_row(&tokens).is_some());
            assert_eq!(read_tokens(&tokens), Some(290));
        }

        /// The watcher must clear bars nothing vouches for, publish a reading
        /// the pane does not show yet, and leave a pane that already shows
        /// its reading alone — or it would undo what the bridge nudge wrote.
        #[test]
        fn an_idle_hermes_pane_is_stale_exactly_when_it_disagrees_with_its_bridge() {
            let state = tempdir().unwrap();
            let cache = CacheStore::new(state.path());
            let home = hermes_home("openai-codex", "model-a");
            let row = publish_row(&cache);
            let stale = |pane: &AgentPane| {
                hermes_resolved_is_stale(
                    &cache,
                    pane,
                    &resolved(pane, home.path()),
                    NOW,
                    row,
                    &BTreeMap::new(),
                )
            };

            // Bars with no reading behind them.
            assert!(stale(&pane_with_bars()));
            let mut bare = pane_with_bars();
            for name in ["quota_5h_normal", "quota_week_normal", "quota_headroom"] {
                bare.tokens.remove(name);
            }
            assert!(!stale(&bare), "identity only, and nothing to show");

            // A reading arrives: the bare pane must pick it up, and the pane
            // with someone else's bars must be rewritten.
            let producer = write(state.path(), "s1", &record("w1:p1", "s1", 40.0));
            assert!(stale(&bare));
            assert!(stale(&pane_with_bars()));

            // A pane already showing exactly that reading is left alone.
            let session = resolved(&bare, home.path()).hermes.expect("session row");
            let values = hermes_bridge_tokens(&cache, &bare, &session, NOW, row).expect("reading");
            let mut current = bare.clone();
            // With no 5h window and no context row the weekly row stays on
            // the limits row (v1.6.1 `week_style_base`).
            current
                .tokens
                .insert("quota_week_normal".to_string(), values.quota_week.clone());
            current.tokens.insert(
                "quota_headroom".to_string(),
                format!("{:03}", values.quota_headroom.unwrap()),
            );
            assert!(!stale(&current));

            // The reading moves, or its producer goes away.
            drop(producer);
            assert!(stale(&current), "the producer is gone");
            let _producer = write(state.path(), "s1", &record("w1:p1", "s1", 55.0));
            assert!(stale(&current), "the reading changed");

            // Another harness never takes this path, whatever it carries.
            let mut claude = pane_with_bars();
            claude.harness = Harness::Claude;
            assert!(!hermes_pane_is_stale(
                &cache,
                &claude,
                NOW,
                row,
                &BTreeMap::new()
            ));
        }
    }

    /// A real endpoint reading always names its reset, and the carry guard
    /// requires one, so the fixture has to carry one too: with `resets_at:
    /// None` the positive carry tests pass through the "cannot be proven
    /// stale" branch and never exercise the path they claim to.
    fn api_snapshot(used: f64) -> ProviderSnapshot {
        ProviderSnapshot::new(
            Provider::Claude,
            vec![UsageWindow::new(
                WindowKind::Weekly,
                used,
                Some(ResetAt::from_unix_seconds(CacheStore::now_unix() + 3_600)),
            )
            .unwrap()],
            10,
        )
    }

    fn statusline_fetched(used: f64) -> FetchedSnapshot {
        FetchedSnapshot {
            snapshot: ProviderSnapshot::new(
                Provider::Claude,
                vec![UsageWindow::new(WindowKind::Weekly, used, None).unwrap()],
                5,
            )
            .session_local()
            .with_model(Some("Opus 5".to_string())),
            preserve_context: true,
            session_id: Some("session-1".to_string()),
        }
    }

    #[test]
    fn api_windows_replace_statusline_windows_and_keep_session_data() {
        let merged = overlay_claude_windows(
            Ok(api_snapshot(62.0)),
            Ok(statusline_fetched(10.0)),
            None,
            10,
        )
        .unwrap();
        assert_eq!(merged.snapshot.windows[0].used_percent, 62.0);
        // Session-scoped facts survive: only the windows come from the endpoint.
        assert_eq!(merged.snapshot.model.as_deref(), Some("Opus 5"));
        assert_eq!(merged.session_id.as_deref(), Some("session-1"));
        assert!(merged.preserve_context);
        assert!(merged.snapshot.session_quota_only);
    }

    /// The whole path a Claude pane actually walks: overlay, save, reload, and
    /// render. A merged snapshot that is not session-local carries no
    /// `account_id` either, which `usable_for_account` rejects outright, so
    /// every row blanked behind "signed-in account changed" while the unit
    /// tests either side of the seam stayed green.
    #[test]
    fn a_merged_claude_snapshot_still_renders_after_a_cache_round_trip() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let api = ProviderSnapshot::new(
            Provider::Claude,
            vec![
                UsageWindow::new(
                    WindowKind::Weekly,
                    62.0,
                    Some(ResetAt::from_unix_seconds(200_000)),
                )
                .unwrap(),
                UsageWindow::new(
                    WindowKind::WeeklyScoped,
                    92.0,
                    Some(ResetAt::from_unix_seconds(200_000)),
                )
                .unwrap()
                .with_source_window("Fab", None),
            ],
            10,
        );
        let merged =
            overlay_claude_windows(Ok(api), Ok(statusline_fetched(10.0)), None, 10).unwrap();
        cache
            .save_preserving_context_for_session(merged.snapshot, merged.session_id.as_deref())
            .unwrap();

        let snapshot = cache.load(Provider::Claude).unwrap();
        // Claude has no account gate: `current_account_gate` returns `(None, None)`.
        let usable = snapshot
            .as_ref()
            .filter(|snapshot| snapshot.usable_for_account(None, None));
        let tokens = tokens_for_loaded_snapshot(
            Provider::Claude,
            snapshot.as_ref(),
            usable,
            1_000,
            Some("session-1"),
            RowStyle::new(PercentStyle::default(), SidebarLayout::Packed.into()),
        )
        .expect("a cached Claude snapshot must render");
        assert_eq!(tokens.quota_error, None, "{tokens:?}");
        assert!(!tokens.quota_week.is_empty(), "{tokens:?}");
        assert!(tokens.quota_week_scoped.contains("Fab"), "{tokens:?}");
    }

    #[test]
    fn a_failed_api_call_falls_back_to_the_statusline_reading() {
        let merged = overlay_claude_windows(
            Err(anyhow::anyhow!("HTTP 401")),
            Ok(statusline_fetched(10.0)),
            None,
            10,
        )
        .unwrap();
        assert_eq!(merged.snapshot.windows[0].used_percent, 10.0);
        assert!(merged.snapshot.session_quota_only);
    }

    /// A 429 must not knock the scoped row off: the statusLine never carries
    /// it, so the last endpoint reading for the session is carried over.
    #[test]
    fn an_endpoint_failure_keeps_the_carried_scoped_window() {
        let carried = vec![
            UsageWindow::new(WindowKind::FiveHour, 8.0, None).unwrap(),
            UsageWindow::new(
                WindowKind::WeeklyScoped,
                92.0,
                Some(ResetAt::from_unix_seconds(900)),
            )
            .unwrap()
            .with_source_window("Fab", None),
        ];
        let merged = overlay_claude_windows(
            Err(anyhow::anyhow!("HTTP 429")),
            Ok(statusline_fetched(10.0)),
            Some(&carried),
            10,
        )
        .unwrap();
        let kinds: Vec<_> = merged.snapshot.windows.iter().map(|w| w.kind).collect();
        assert!(kinds.contains(&WindowKind::WeeklyScoped), "{kinds:?}");
        // Only the scoped window is carried; 5h/7d stay the statusLine's own.
        assert!(!kinds.contains(&WindowKind::FiveHour), "{kinds:?}");
        assert_eq!(
            kinds.iter().filter(|k| **k == WindowKind::Weekly).count(),
            1
        );
    }

    /// A carry with no future reset must be dropped, not perpetuated. Without
    /// this the row freezes at a stale percentage for as long as the endpoint
    /// keeps failing, which for a revoked token is forever.
    #[test]
    fn an_endpoint_failure_drops_a_stale_carried_scoped_window() {
        let expired = vec![UsageWindow::new(
            WindowKind::WeeklyScoped,
            92.0,
            Some(ResetAt::from_unix_seconds(900)),
        )
        .unwrap()
        .with_source_window("Fab", None)];
        let undated = vec![UsageWindow::new(WindowKind::WeeklyScoped, 92.0, None)
            .unwrap()
            .with_source_window("Fab", None)];
        for carried in [expired, undated] {
            let merged = overlay_claude_windows(
                Err(anyhow::anyhow!("missing credentials")),
                Ok(statusline_fetched(10.0)),
                Some(&carried),
                1_000,
            )
            .unwrap();
            let kinds: Vec<_> = merged.snapshot.windows.iter().map(|w| w.kind).collect();
            assert!(!kinds.contains(&WindowKind::WeeklyScoped), "{kinds:?}");
        }
    }

    /// The endpoint alone names no session, so it carries no context, model or
    /// prompt-cache — only the account's windows, which every pane renders
    /// through `account_windows`. What it must not do is take the cache
    /// down with it: a `direct` snapshot is written with a raw `cache.save`,
    /// which replaces every other session's context, model, prompt-cache and
    /// window diagnostics with an empty map.
    #[test]
    fn the_api_alone_does_not_wipe_the_cached_session_diagnostics() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let seeded = statusline_fetched(10.0);
        cache
            .save_preserving_context_for_session(
                seeded
                    .snapshot
                    .with_context(Some(crate::model::ContextUsage::new(42.0).unwrap())),
                seeded.session_id.as_deref(),
            )
            .unwrap();

        let merged = overlay_claude_windows(
            Ok(api_snapshot(62.0)),
            Err(anyhow::anyhow!("no observation yet")),
            None,
            10,
        )
        .unwrap();
        assert_eq!(merged.snapshot.windows[0].used_percent, 62.0);
        assert!(merged.session_id.is_none());
        // `refresh_provider` only preserves diagnostics for a preserving
        // fetch; Claude is not in its fallback list.
        assert!(merged.preserve_context);
        // And it has to stay session-local. A non-session-local snapshot
        // survives *this* save — the other branch of `merge_session_windows`
        // copies the maps too — but the next statusLine tick then filters it
        // out as `previous` and every session's windows vanish.
        assert!(merged.snapshot.session_quota_only);
        // Session-local storage, account-wide meaning: the pane that seeded the
        // cache renders 62.0, not the 10.0 its own turn last reported.
        assert_eq!(merged.snapshot.account_windows[0].used_percent, 62.0);
        cache
            .save_preserving_context_for_session(merged.snapshot, merged.session_id.as_deref())
            .unwrap();

        let reloaded = cache.load(Provider::Claude).unwrap().expect("snapshot");
        assert!(reloaded.session_contexts.contains_key("session-1"));
        assert!(reloaded.session_models.contains_key("session-1"));
        assert!(reloaded.session_windows.contains_key("session-1"));
        assert_eq!(
            reloaded.windows_for_session(Some("session-1"))[0].used_percent,
            62.0
        );
        assert_eq!(
            reloaded.windows_for_session(Some("a-pane-that-never-ran"))[0].used_percent,
            62.0
        );
    }

    /// The endpoint answered, so the merged snapshot speaks for the whole
    /// subscription — including panes whose statusLine reading is hours old.
    /// When it fails, nothing is published and each pane keeps its own reading.
    #[test]
    fn only_a_successful_endpoint_publishes_account_windows() {
        let merged = overlay_claude_windows(
            Ok(api_snapshot(62.0)),
            Ok(statusline_fetched(10.0)),
            None,
            10,
        )
        .unwrap();
        assert_eq!(
            merged.snapshot.windows_for_session(Some("another-session"))[0].used_percent,
            62.0
        );

        let degraded = overlay_claude_windows(
            Err(anyhow::anyhow!("HTTP 429")),
            Ok(statusline_fetched(10.0)),
            None,
            10,
        )
        .unwrap();
        assert!(degraded.snapshot.account_windows.is_empty());
        assert!(degraded
            .snapshot
            .windows_for_session(Some("another-session"))
            .is_empty());
    }

    /// The statusLine hook saves after every turn and carries no endpoint
    /// reading. Measured against the live cache before this was handled: a poll
    /// wrote the account windows and the next turn dropped them again.
    #[test]
    fn a_statusline_save_keeps_the_account_windows() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let polled = overlay_claude_windows(
            Ok(api_snapshot(62.0)),
            Ok(statusline_fetched(10.0)),
            None,
            10,
        )
        .unwrap();
        cache
            .save_preserving_context_for_session(polled.snapshot, polled.session_id.as_deref())
            .unwrap();

        let turn = statusline_fetched(11.0);
        assert!(turn.snapshot.account_windows.is_empty());
        cache
            .save_preserving_context_for_session(turn.snapshot, turn.session_id.as_deref())
            .unwrap();

        let reloaded = cache.load(Provider::Claude).unwrap().expect("snapshot");
        assert_eq!(
            reloaded.windows_for_session(Some("a-pane-that-never-ran"))[0].used_percent,
            62.0
        );
    }

    /// The carry must not outlive the window it read. A permanently failing
    /// endpoint (a revoked token, not a 429) would otherwise keep re-carrying
    /// the same reading: first frozen at a stale percentage, then -- once the
    /// renderer filters the lapsed window -- blanking every pane, while each
    /// pane's own live statusLine figures sat unreachable behind it.
    #[test]
    fn a_lapsed_account_reading_is_not_carried_into_the_next_turn() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let now = CacheStore::now_unix();
        let mut polled = statusline_fetched(10.0);
        polled.snapshot.account_windows = vec![UsageWindow::new(
            WindowKind::FiveHour,
            62.0,
            Some(ResetAt::from_unix_seconds(now - 60)),
        )
        .unwrap()];
        cache
            .save_preserving_context_for_session(polled.snapshot, polled.session_id.as_deref())
            .unwrap();

        cache
            .save_preserving_context_for_session(
                statusline_fetched(11.0).snapshot,
                Some("session-1"),
            )
            .unwrap();

        let reloaded = cache.load(Provider::Claude).unwrap().expect("snapshot");
        assert!(reloaded.account_windows.is_empty());
        // Back to the pre-endpoint behaviour: the session sees its own reading
        // and a pane that never ran sees nothing, rather than a dead row.
        assert_eq!(
            reloaded.windows_for_session(Some("session-1"))[0].used_percent,
            11.0
        );
        assert!(reloaded
            .windows_for_session(Some("a-pane-that-never-ran"))
            .is_empty());
    }

    /// One lapsed window drops the whole list, because `windows_for_session`
    /// returns it wholesale: a surviving 7d would still suppress the pane's own
    /// fresh 5h and leave the lapsed row drawing nothing.
    #[test]
    fn one_lapsed_window_drops_the_whole_carried_list() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let now = CacheStore::now_unix();
        let mut polled = statusline_fetched(10.0);
        polled.snapshot.account_windows = vec![
            UsageWindow::new(
                WindowKind::Weekly,
                70.0,
                Some(ResetAt::from_unix_seconds(now + 3_600)),
            )
            .unwrap(),
            UsageWindow::new(
                WindowKind::FiveHour,
                62.0,
                Some(ResetAt::from_unix_seconds(now - 60)),
            )
            .unwrap(),
        ];
        cache
            .save_preserving_context_for_session(polled.snapshot, polled.session_id.as_deref())
            .unwrap();

        cache
            .save_preserving_context_for_session(
                statusline_fetched(11.0).snapshot,
                Some("session-1"),
            )
            .unwrap();

        let reloaded = cache.load(Provider::Claude).unwrap().expect("snapshot");
        assert!(reloaded.account_windows.is_empty());
    }

    /// A window with no `resets_at` can never be proven stale, so carrying it
    /// would freeze every pane at a stale percentage for as long as the
    /// endpoint stays down. `claude_api::parse_usage` builds one whenever the
    /// response omits or malforms `resets_at`.
    #[test]
    fn an_account_window_without_a_reset_is_not_carried() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut polled = statusline_fetched(10.0);
        polled.snapshot.account_windows =
            vec![UsageWindow::new(WindowKind::Weekly, 62.0, None).unwrap()];
        cache
            .save_preserving_context_for_session(polled.snapshot, polled.session_id.as_deref())
            .unwrap();

        cache
            .save_preserving_context_for_session(
                statusline_fetched(11.0).snapshot,
                Some("session-1"),
            )
            .unwrap();

        let reloaded = cache.load(Provider::Claude).unwrap().expect("snapshot");
        assert!(reloaded.account_windows.is_empty());
        assert_eq!(
            reloaded.windows_for_session(Some("session-1"))[0].used_percent,
            11.0
        );
    }

    #[test]
    fn both_failing_reports_the_statusline_error() {
        assert!(overlay_claude_windows(
            Err(anyhow::anyhow!("HTTP 401")),
            Err(anyhow::anyhow!("no observation yet")),
            None,
            10,
        )
        .is_err());
    }
}
