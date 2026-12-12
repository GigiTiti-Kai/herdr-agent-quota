use crate::cache::CacheStore;
use crate::identity::{self, PLUGIN_ID};
use crate::model::{CacheUsage, ContextUsage, Harness, Provider};
use crate::presentation::{MetadataTokens, RowStyle, SidebarShape};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

const METADATA_TTL_MS: &str = "86400000";
const MAX_METADATA_TOKENS: usize = 16;
/// Footer rows ride their own source so they get their own 16-name report
/// budget. Herdr keeps one token map per pane, so comparisons scope by name.
const SUMMARY_SOURCE: &str = "herdr-agent-quota-summary";
/// Every name [`desired_summary_tokens`] produces starts with this. It is the
/// comparison and clear set for the summary source (AGENTS.md rule 3).
const SUMMARY_TOKEN_PREFIX: &str = "quota_acct_";
const SUMMARY_TITLE_TOKEN: &str = "quota_acct_title";
/// Herdr trims values; the footer's own indent supplies the leading blank.
const SUMMARY_TITLE: &str = "quota";
/// Every name [`desired_tokens`] can produce, and nothing else.
///
/// This list is the comparison set for [`metadata_matches`] and the report set
/// for [`metadata_report_names`]. A name that is listed but never produced is
/// not free: it is compared on every refresh and it competes for Herdr's
/// 16-token report budget. Add a name here only together with the field that
/// fills it.
const METADATA_TOKEN_NAMES: [&str; 59] = [
    "quota_group",
    "quota_group_gap",
    "quota_group_tail",
    "quota_pad",
    "quota_icon",
    "quota_icon_working",
    "quota_icon_done",
    "quota_provider",
    "quota_model",
    "quota_provider_model",
    "quota_context",
    "quota_context_normal",
    "quota_context_warning",
    "quota_context_danger",
    "quota_cache",
    "quota_cache_ttl",
    "quota_cache_state",
    "quota_5h_normal",
    "quota_5h_warning",
    "quota_5h_danger",
    "quota_5h_unknown",
    "quota_week_normal",
    "quota_week_warning",
    "quota_week_danger",
    "quota_week_unknown",
    "quota_week_inline_normal",
    "quota_week_inline_warning",
    "quota_week_inline_danger",
    "quota_week_inline_unknown",
    "quota_week_scoped_normal",
    "quota_week_scoped_warning",
    "quota_week_scoped_danger",
    "quota_week_scoped_unknown",
    "quota_month_normal",
    "quota_month_warning",
    "quota_month_danger",
    "quota_month_unknown",
    "quota_share_5h_normal",
    "quota_share_5h_warning",
    "quota_share_5h_danger",
    "quota_share_5h_unknown",
    "quota_share_week_normal",
    "quota_share_week_warning",
    "quota_share_week_danger",
    "quota_share_week_unknown",
    "quota_share_week_inline_normal",
    "quota_share_week_inline_warning",
    "quota_share_week_inline_danger",
    "quota_share_week_inline_unknown",
    "quota_share_month_normal",
    "quota_share_month_warning",
    "quota_share_month_danger",
    "quota_share_month_unknown",
    "quota_topic",
    "quota_error",
    // Agy's conversation title; Herdr shows it instead of the terminal title.
    SESSION_TITLE_TOKEN,
    HEADROOM_TOKEN,
    STACK_TOKEN,
    NEST_GAP_TOKEN,
];
/// Sort key for Herdr's Agent view: remaining quota as a zero-padded percent
/// (`007`), so Herdr's ordering of the token values is also their numeric
/// ordering.
///
/// Published for every pane whose quota is known, whether or not the user
/// chose `--agent-order quota`, because it never renders: no sidebar row
/// references it. Publishing it unconditionally is what makes changing the
/// order a Herdr-side toggle instead of a metadata write to every pane, and it
/// costs no extra writes — the value only moves when a quota token beside it
/// moves anyway.
pub(crate) const HEADROOM_TOKEN: &str = "quota_headroom";
/// Herdr's fixed name for a pane-reported session title. Agy panes only.
const SESSION_TITLE_TOKEN: &str = "session_title";
/// Agent-view sort key that keeps same-Space same-vendor panes adjacent:
/// `{group_headroom:03}{harness:02}{role}{own:03}`. Not rendered.
pub(crate) const STACK_TOKEN: &str = "quota_stack";
/// Trailing blank after a pane when the user wants separated agents.
/// Nested vendor children omit it so they stay flush; Herdr `row_gap` is 0.
pub(crate) const NEST_GAP_TOKEN: &str = "quota_nest_gap";
/// Must survive Herdr's token trim: NBSP is whitespace and the row vanishes.
const NEST_GAP_VALUE: &str = "\u{200b}\u{2800}";
/// Visible account-quota window names that repeat for every pane of the same
/// login in one Space. Identity, topic, context, and `$quota_headroom` stay:
/// extra tabs remain in the Agent panel, they just omit the duplicate 5h/7d/30d.
const ACCOUNT_QUOTA_TOKEN_NAMES: [&str; 16] = [
    "quota_5h_normal",
    "quota_5h_warning",
    "quota_5h_danger",
    "quota_5h_unknown",
    "quota_week_normal",
    "quota_week_warning",
    "quota_week_danger",
    "quota_week_unknown",
    "quota_week_inline_normal",
    "quota_week_inline_warning",
    "quota_week_inline_danger",
    "quota_week_inline_unknown",
    "quota_month_normal",
    "quota_month_warning",
    "quota_month_danger",
    "quota_month_unknown",
];
/// The subset of [`METADATA_TOKEN_NAMES`] whose value comes from the cached
/// quota windows and nothing else. [`quota_rows_have_drifted`] compares these,
/// so a name added here must be one a snapshot alone can render.
const QUOTA_WINDOW_TOKEN_NAMES: [&str; 21] = [
    "quota_5h_normal",
    "quota_5h_warning",
    "quota_5h_danger",
    "quota_5h_unknown",
    "quota_week_normal",
    "quota_week_warning",
    "quota_week_danger",
    "quota_week_unknown",
    "quota_week_inline_normal",
    "quota_week_inline_warning",
    "quota_week_inline_danger",
    "quota_week_inline_unknown",
    "quota_week_scoped_normal",
    "quota_week_scoped_warning",
    "quota_week_scoped_danger",
    "quota_week_scoped_unknown",
    "quota_month_normal",
    "quota_month_warning",
    "quota_month_danger",
    "quota_month_unknown",
    HEADROOM_TOKEN,
];
/// Names a pane may still carry from an older build of this plugin. They are
/// never produced again, so a report clears them until the pane is clean.
const OBSOLETE_METADATA_TOKEN_NAMES: [&str; 14] = [
    "quota_state",
    "quota_status",
    "quota_summary",
    "quota_5h",
    "quota_5h_label",
    "quota_5h_percent",
    "quota_5h_eta",
    "quota_5h_caution",
    "quota_week",
    "quota_week_label",
    "quota_week_percent",
    "quota_week_eta",
    "quota_week_caution",
    "quota_week_inline_caution",
];
const LEGACY_METADATA_TOKEN_NAMES: [&str; 4] = [
    "quota_badge",
    "quota_session",
    "quota_week_inline_label",
    "quota_week_inline_eta",
];
/// The names the context row can be published into, in the order a report
/// clears them. Herdr fixes a token's colour by name, so the only way to
/// colour the context row is to publish it into a name whose row template
/// already carries that colour — which is why `gauges` needs the three
/// severity variants and `packed`/`stacked` keep the plain one.
///
/// Exactly one is ever filled. Publishing a second would draw two context
/// rows in the same pane.
const CONTEXT_TOKEN_NAMES: [&str; 4] = [
    "quota_context",
    "quota_context_normal",
    "quota_context_warning",
    "quota_context_danger",
];
/// Values that must reach the pane in the *same* report that changed them,
/// even when the budget is tight: the identity, the live diagnostics, and the
/// inline week variants, whose styling flips as soon as a 5h window appears.
const ROWS_THAT_MUST_NOT_LAG: [&str; 21] = [
    "quota_group",
    "quota_group_gap",
    "quota_group_tail",
    "quota_icon",
    "quota_provider",
    "quota_model",
    "quota_provider_model",
    "quota_topic",
    "quota_context",
    "quota_context_normal",
    "quota_context_warning",
    "quota_context_danger",
    "quota_cache",
    "quota_cache_ttl",
    "quota_cache_state",
    "quota_week_inline_normal",
    "quota_week_inline_warning",
    "quota_week_inline_danger",
    "quota_week_inline_unknown",
    STACK_TOKEN,
    NEST_GAP_TOKEN,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSession {
    pub kind: Option<String>,
    pub value: String,
}

impl AgentSession {
    /// Existing Herdr integrations historically omitted `kind`; keep treating
    /// those values as opaque ids. A path is never exposed through this seam.
    pub fn id(&self) -> Option<&str> {
        self.kind
            .as_deref()
            .is_none_or(|kind| kind == "id")
            .then_some(self.value.as_str())
    }

    pub fn path(&self) -> Option<&str> {
        self.kind
            .as_deref()
            .is_some_and(|kind| kind == "path")
            .then_some(self.value.as_str())
    }
}

/// Herdr's effective pane status from `agent_status`.
///
/// The CLI list maps idle+unseen to `done`, but same-tab completions are
/// often already `idle` on the server while the TUI ring is still teal.
/// Brand-icon colour therefore uses this enum after `refresh` has applied
/// the plugin's own unseen set — never a second `state_icon` ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentStatus {
    #[default]
    Idle,
    Working,
    Done,
    Blocked,
    Unknown,
}

impl AgentStatus {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "working" => Self::Working,
            "done" => Self::Done,
            "blocked" => Self::Blocked,
            "unknown" => Self::Unknown,
            _ => Self::Idle,
        }
    }

    pub fn is_working(self) -> bool {
        matches!(self, Self::Working)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPane {
    pub pane_id: String,
    pub workspace_id: String,
    pub cwd: String,
    pub title: String,
    pub harness: Harness,
    pub session: Option<AgentSession>,
    pub session_summary: String,
    /// Herdr's own `agent_session` id of an Agy pane: the conversation it runs.
    /// Kept because `session` is rebound to the pane id for quota lookup.
    pub agy_conversation: Option<String>,
    pub topic: String,
    pub tokens: BTreeMap<String, String>,
    /// From Herdr `agent_status`. Drives brand-icon colour and the watch pulse.
    pub status: AgentStatus,
    /// Herdr `focused` describes the current pane, not whether a completion
    /// was acknowledged by a later focus event.
    pub focused: bool,
}

impl AgentPane {
    pub fn working(&self) -> bool {
        self.status.is_working()
    }

    /// Status the brand icon should mirror.
    ///
    /// Working is yellow, unseen completion is teal, blocked is red, acknowledged is white.
    /// Callers fold the plugin unseen-set into `status` before publish. Do
    /// not treat a leftover `$quota_icon_done` token as unseen: a concurrent
    /// inventory read after mark-seen still carries that token and would
    /// paint teal back on.
    pub fn icon_status(&self) -> AgentStatus {
        if self.status.is_working() {
            return AgentStatus::Working;
        }
        if self.status == AgentStatus::Done {
            return AgentStatus::Done;
        }
        self.status
    }

    pub fn icon_needs_update(&self) -> bool {
        // Old installs published colour twins; a leftover name must be
        // cleared even after the layout moved colour onto `$quota_icon`.
        if self.tokens.contains_key("quota_icon_working")
            || self.tokens.contains_key("quota_icon_done")
        {
            return true;
        }
        let value = self
            .tokens
            .get("quota_icon")
            .map(String::as_str)
            .unwrap_or("");
        let working = value.contains(crate::icons::WORKING_TAG);
        let done = value.contains(crate::icons::DONE_TAG);
        let blocked = value.contains(crate::icons::BLOCKED_TAG);
        match self.icon_status() {
            AgentStatus::Working => !working || done || blocked,
            AgentStatus::Done => !done || working || blocked,
            AgentStatus::Blocked => !blocked || working || done,
            _ => working || done || blocked || value.is_empty(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AgentState {
    pub panes: Vec<AgentPane>,
    pub working_providers: Vec<Provider>,
    pub working_pane_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PaneIdentity {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone)]
pub enum PaneQuotaUpdate {
    Replace(Box<MetadataTokens>),
    Clear,
    Preserve,
}

#[derive(Debug, Clone)]
pub struct PaneTokens {
    pub pane_id: String,
    pub quota: PaneQuotaUpdate,
    pub identity: Option<PaneIdentity>,
    pub context: Option<ContextUsage>,
    /// Cache evidence with no context percentage behind it (Hermes). A pane
    /// with `context` carries its cache there instead.
    pub cache: Option<CacheUsage>,
    /// Account-level 5h/7d/30d is shared across panes of one vendor in a Space.
    /// Only one pane in that group publishes those window rows; the others keep
    /// identity, topic, and context and stay visible in the Agent panel.
    pub show_account_quota: bool,
}

/// The Herdr CLI every call in this plugin runs.
///
/// `HERDR_BIN_PATH` wins even when it names a missing file. Without it, a
/// `herdr` on `PATH`, then `~/.local/bin/herdr`: a Herdr startup hook or a
/// detached watcher can run with neither `HERDR_BIN_PATH` nor a usable
/// `PATH`, and a bare `herdr` then fails with "No such file or directory".
pub fn executable() -> std::ffi::OsString {
    resolve_executable(
        std::env::var_os("HERDR_BIN_PATH"),
        std::env::var_os("PATH"),
        std::env::var_os("HOME"),
    )
}

fn resolve_executable(
    configured: Option<std::ffi::OsString>,
    path: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> std::ffi::OsString {
    if let Some(configured) = configured.filter(|value| !value.is_empty()) {
        return configured;
    }
    let on_path = path
        .iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join("herdr"));
    let in_home = home.map(|home| std::path::Path::new(&home).join(".local/bin/herdr"));
    on_path
        .chain(in_home)
        .find(|candidate| is_executable_file(candidate))
        .map(Into::into)
        .unwrap_or_else(|| "herdr".into())
}

/// Skip a non-executable `herdr` the way a shell's PATH search does, so it
/// cannot hide a working one later in the list.
fn is_executable_file(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        // access(2) judges this process's own uid/gid, which mode bits cannot.
        use std::os::unix::ffi::OsStrExt;
        let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        path.is_file() && unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } == 0
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Show one Herdr notification.
///
/// Failure is reported to the caller but is never worth aborting a publish
/// for: a missed toast costs the user nothing that the sidebar does not
/// already show.
pub fn notify(title: &str, body: &str) -> Result<()> {
    let executable = crate::herdr::executable();
    let output = Command::new(&executable)
        .args(["notification", "show", title, "--body", body])
        .args(["--sound", "request"])
        .output()
        .context("show Herdr notification")?;
    if !output.status.success() {
        anyhow::bail!("Herdr notification failed with {}", output.status);
    }
    Ok(())
}

/// A socket request must not outlive the event hook that sent it. Herdr
/// answers these in microseconds; anything near this is a hung server, and a
/// sidebar sort is never worth blocking a turn for.
const SOCKET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Ask Herdr to order its Agent panel by space, then least quota left.
///
/// Herdr keeps one Agent view and this replaces it. The default agent order
/// is `quota`, so configure and startup both call this unless the user
/// chose `default`. The view does not survive a server restart, which is
/// why the startup hook re-applies it.
///
/// `workspace_order` keeps each Space contiguous — the same grouping Herdr's
/// own spaces sort uses — so quota ranking never scatters one project's
/// agents across the panel. Inside a space, `quota_headroom` ranks tightest
/// first.
pub fn set_quota_agent_view() -> Result<()> {
    socket_request(&serde_json::json!({
        "id": "agent-quota:view-set",
        "method": "agent.view.set",
        "params": {
            "source": identity::agent_view_source(),
            "label": crate::cli::AgentOrder::LABEL,
            "sort": [
                {"field": "workspace_order", "order": "asc"},
                {"field": {"token": STACK_TOKEN}, "order": "asc"},
                {"field": {"token": HEADROOM_TOKEN}, "order": "asc"},
            ],
        },
    }))
    .map(|_| ())
}

/// Give the Agent panel back to Herdr's own ordering.
///
/// Scoped to this plugin's source: a view someone else owns must survive.
pub fn clear_quota_agent_view() -> Result<()> {
    socket_request(&serde_json::json!({
        "id": "agent-quota:view-clear",
        "method": "agent.view.clear",
        "params": {"source": identity::agent_view_source()},
    }))
    .map(|_| ())
}

/// One request, one reply, one connection.
///
/// `agent.view.*` has no CLI subcommand in Herdr 0.8, so this is the only
/// place the plugin speaks the raw socket protocol. Nothing here subscribes,
/// so no stream is ever held open — the replay and focus-storm problems that
/// come with `events.subscribe` do not apply.
///
/// Outside Herdr there is no socket and this is a no-op, exactly like
/// [`crate::prefs::write`], so a direct CLI run still works.
fn socket_request(payload: &Value) -> Result<Option<Value>> {
    use std::io::{BufRead, BufReader, Write};

    let Some(path) = std::env::var_os("HERDR_SOCKET_PATH") else {
        return Ok(None);
    };
    let stream = std::os::unix::net::UnixStream::connect(&path)
        .with_context(|| format!("connect to Herdr at {}", path.to_string_lossy()))?;
    stream.set_read_timeout(Some(SOCKET_TIMEOUT))?;
    stream.set_write_timeout(Some(SOCKET_TIMEOUT))?;
    let mut writer = &stream;
    writeln!(writer, "{payload}").context("send Herdr socket request")?;
    writer.flush().context("flush Herdr socket request")?;
    let mut line = String::new();
    BufReader::new(&stream)
        .read_line(&mut line)
        .context("read Herdr socket reply")?;
    let reply: Value = serde_json::from_str(&line).context("parse Herdr socket reply")?;
    if let Some(error) = reply.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Herdr rejected the request");
        anyhow::bail!("{message}");
    }
    Ok(Some(reply))
}

pub fn list_agent_panes() -> Result<Vec<AgentPane>> {
    Ok(list_agent_state()?.panes)
}

/// Read Herdr's agent inventory once and derive both panes and working
/// providers from that same response. The active-turn watcher uses this
/// combined view so one poll does not fan out into one `agent list` call per
/// provider.
pub fn list_agent_state() -> Result<AgentState> {
    Ok(agent_state_from(
        &list_agent_value()?,
        attach_missing_sessions,
    ))
}

/// Every inventory consumer (watch, focus, sibling publish) sees the same
/// recovered sessions. A pane left without one renders the account-level
/// model, which belongs to whichever rollout Codex wrote last.
fn agent_state_from(value: &Value, attach: impl FnOnce(&mut [AgentPane])) -> AgentState {
    let mut panes = Vec::new();
    collect_agent_panes(value, &mut panes);
    // Preserve Herdr's inventory order: under the default grouped view this is
    // the Agent panel's draw order. Lexical pane ids are not layout order
    // (for example, p10 sorts before p7).
    let mut seen = BTreeSet::new();
    panes.retain(|pane| seen.insert(pane.pane_id.clone()));
    attach(&mut panes);
    let mut working_pane_ids = Vec::new();
    collect_working_providers(value, &mut Vec::new(), &mut working_pane_ids);
    working_pane_ids.sort();
    working_pane_ids.dedup();
    AgentState {
        panes,
        working_providers: working_providers_from(value),
        working_pane_ids,
    }
}

/// One pane from a single inventory read, for the event and focus paths.
/// Only that pane's Muse session is resolved, so an event on another agent
/// never walks Muse's process and session state.
pub fn find_agent_pane(pane_id: &str) -> Result<Option<AgentPane>> {
    let value = list_agent_value()?;
    let mut panes = Vec::new();
    collect_agent_panes(&value, &mut panes);
    let Some(pane) = panes.into_iter().find(|pane| pane.pane_id == pane_id) else {
        return Ok(None);
    };
    let mut panes = [pane];
    attach_missing_sessions(&mut panes);
    let [pane] = panes;
    Ok(Some(pane))
}

/// Return only the named agents from one inventory read. A focus change must
/// never acknowledge an unrelated green pane in the same tab.
pub fn find_agent_icon_panes(pane_ids: &[&str]) -> Result<Vec<AgentPane>> {
    let value = list_agent_value()?;
    let mut panes = Vec::new();
    collect_agent_panes(&value, &mut panes);
    panes.retain(|pane| pane_ids.contains(&pane.pane_id.as_str()));
    panes.sort_by(|left, right| left.pane_id.cmp(&right.pane_id));
    panes.dedup_by(|left, right| left.pane_id == right.pane_id);
    Ok(panes)
}

fn attach_missing_sessions(panes: &mut [AgentPane]) {
    attach_muse_sessions(panes);
    attach_codex_sessions(panes);
}

/// Herdr has no Muse session integration, so a Muse pane arrives without a
/// session. Resolve it from Muse's own session lock; a session Herdr does
/// report is always kept as-is.
fn attach_muse_sessions(panes: &mut [AgentPane]) {
    attach_muse_sessions_with(panes, crate::providers::muse::session_ids_for_panes);
}

/// Codex hooks normally report a session id. A wrapper can disable those
/// hooks while leaving Herdr's foreground cwd intact, so use the rollout's
/// exact session_meta cwd only when one missing pane and one rollout agree.
fn attach_codex_sessions(panes: &mut [AgentPane]) {
    if !crate::cli::AgentSelection::from_args_or_env(&[]).contains(&Harness::Codex) {
        return;
    }
    let mut started = BTreeMap::new();
    for pane in panes
        .iter_mut()
        .filter(|pane| pane.harness == Harness::Codex && pane.session.is_none())
    {
        let Some(process) = codex_foreground_process(&pane.pane_id) else {
            continue;
        };
        if let Some(session_id) = codex_resume_session_id(&process) {
            pane.session = Some(AgentSession {
                kind: Some("id".to_string()),
                value: session_id,
            });
        } else if let Some(time) = codex_process_started_at(&process) {
            started.insert(pane.pane_id.clone(), time);
        }
    }
    attach_codex_sessions_with(
        panes,
        |pane_id| started.get(pane_id).copied(),
        crate::providers::codex::session_ids_for_panes,
    );
}

fn codex_foreground_process(pane_id: &str) -> Option<Value> {
    let executable = crate::herdr::executable();
    let output = Command::new(executable)
        .args(["pane", "process-info", "--pane", pane_id])
        .output()
        .ok()?;
    let value: Value = serde_json::from_slice(&output.stdout).ok()?;
    value
        .pointer("/result/process_info/foreground_processes")?
        .as_array()?
        .iter()
        .find(|process| {
            process
                .get("argv")
                .and_then(Value::as_array)
                .and_then(|argv| argv.first())
                .and_then(Value::as_str)
                .is_some_and(|argv0| argv0 == "codex" || argv0.ends_with("/codex"))
        })
        .cloned()
}

/// A restored pane exposes its exact session in `codex resume <id>` even when
/// Herdr's session hook has not reported it after a reboot.
fn codex_resume_session_id(process: &Value) -> Option<String> {
    let argv = process.get("argv")?.as_array()?;
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next().and_then(Value::as_str) {
        match arg {
            "resume" => {
                while let Some(candidate) = args.next().and_then(Value::as_str) {
                    if codex_session_uuid(candidate) {
                        return Some(candidate.to_string());
                    }
                    match candidate {
                        "--last" | "--all" | "--include-non-interactive" => {}
                        flag if codex_cli_option_takes_value(flag) => {
                            args.next()?.as_str()?;
                        }
                        flag if codex_cli_inline_value(flag) => {}
                        // Unknown post-resume flags fail closed. Treating a
                        // following UUID as the session could bind a pane to a
                        // future option's value instead of the resume target.
                        flag if flag.starts_with('-') => return None,
                        _ => return None,
                    }
                }
                return None;
            }
            flag if codex_cli_option_takes_value(flag) => {
                args.next()?.as_str()?;
            }
            flag if codex_cli_inline_value(flag) || flag.starts_with('-') => {}
            _ => return None,
        }
    }
    None
}

fn codex_session_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn codex_cli_option_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "-m" | "--model"
            | "-c"
            | "--config"
            | "-p"
            | "--profile"
            | "-s"
            | "--sandbox"
            | "-a"
            | "--ask-for-approval"
            | "-C"
            | "--cd"
            | "-i"
            | "--image"
            | "--add-dir"
            | "--enable"
            | "--disable"
            | "--remote"
            | "--remote-auth-token-env"
            | "--local-provider"
    )
}

fn codex_cli_inline_value(flag: &str) -> bool {
    flag.split_once('=')
        .is_some_and(|(name, _)| codex_cli_option_takes_value(name))
}

fn attach_codex_sessions_with(
    panes: &mut [AgentPane],
    started_at: impl Fn(&str) -> Option<u64>,
    resolve: impl FnOnce(&[(String, String, u64)]) -> BTreeMap<String, String>,
) {
    let missing = panes
        .iter()
        .filter(|pane| pane.harness == Harness::Codex && pane.session.is_none())
        .collect::<Vec<_>>();
    // Callers drop unselected harnesses after the inventory read; a partial
    // install must not inspect the processes of an agent it does not track.
    if missing.is_empty()
        || !crate::cli::AgentSelection::from_args_or_env(&[]).contains(&Harness::Codex)
    {
        return;
    }
    let candidates = missing
        .into_iter()
        .filter_map(|pane| {
            started_at(&pane.pane_id)
                .map(|started_at| (pane.pane_id.clone(), pane.cwd.clone(), started_at))
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return;
    }
    let resolved = resolve(&candidates);
    for pane in panes {
        if pane.harness != Harness::Codex || pane.session.is_some() {
            continue;
        }
        if let Some(session_id) = resolved.get(&pane.pane_id) {
            pane.session = Some(AgentSession {
                kind: Some("id".to_string()),
                value: session_id.clone(),
            });
        }
    }
}

fn codex_process_started_at(process: &Value) -> Option<u64> {
    let pid = process.get("pid")?.as_u64()?.to_string();
    let elapsed = Command::new("ps")
        .args(["-p", &pid, "-o", "etime="])
        .output()
        .ok()?;
    let seconds = parse_ps_elapsed(&String::from_utf8_lossy(&elapsed.stdout))?;
    Some(CacheStore::now_unix().saturating_sub(seconds))
}

fn parse_ps_elapsed(value: &str) -> Option<u64> {
    let value = value.trim();
    let (days, clock) = if let Some((days, clock)) = value.split_once('-') {
        (days.parse::<u64>().ok()?, clock)
    } else {
        (0, value)
    };
    let mut seconds = 0_u64;
    for part in clock.split(':') {
        seconds = seconds
            .checked_mul(60)?
            .checked_add(part.parse::<u64>().ok()?)?;
    }
    (clock.split(':').count() >= 2).then_some(days * 86_400 + seconds)
}

fn attach_muse_sessions_with(
    panes: &mut [AgentPane],
    resolve: impl FnOnce(&[String]) -> BTreeMap<String, String>,
) {
    let missing = panes
        .iter()
        .filter(|pane| pane.harness == Harness::Muse && pane.session.is_none())
        .map(|pane| pane.pane_id.clone())
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return;
    }
    let resolved = resolve(&missing);
    for pane in panes {
        if pane.harness != Harness::Muse || pane.session.is_some() {
            continue;
        }
        if let Some(session_id) = resolved.get(&pane.pane_id) {
            pane.session = Some(AgentSession {
                kind: Some("id".to_string()),
                value: session_id.clone(),
            });
        }
    }
}

fn list_agent_value() -> Result<Value> {
    let executable = crate::herdr::executable();
    let output = Command::new(&executable)
        .args(["agent", "list"])
        .output()
        .context("list Herdr agents")?;
    if !output.status.success() {
        anyhow::bail!("Herdr agent list failed with {}", output.status);
    }
    serde_json::from_slice(&output.stdout).context("parse Herdr agent list")
}

/// Pane id and harness of the focused pane.
///
/// `pane.focused` carries no agent in its payload, so this is the only way to
/// learn which pane the user moved to. Herdr answers with the pane id, which
/// is what keeps `focus` scoped to exactly one pane.
pub fn current_focused_pane() -> Result<Option<(String, Harness)>> {
    let executable = crate::herdr::executable();
    let output = Command::new(executable)
        .args(["pane", "current"])
        .output()
        .context("read focused Herdr pane")?;
    if !output.status.success() {
        anyhow::bail!("Herdr pane current failed with {}", output.status);
    }
    let value: Value =
        serde_json::from_slice(&output.stdout).context("parse focused Herdr pane")?;
    let pane = value.pointer("/result/pane").unwrap_or(&value);
    let Some(pane_id) = pane.get("pane_id").and_then(Value::as_str) else {
        return Ok(None);
    };
    Ok(pane
        .get("agent")
        .and_then(Value::as_str)
        .and_then(Harness::from_agent_name)
        .map(|harness| (pane_id.to_string(), harness)))
}

pub(crate) fn api_snapshot() -> Result<Value> {
    let executable = crate::herdr::executable();
    let output = Command::new(executable)
        .args(["api", "snapshot"])
        .output()
        .context("read Herdr focus snapshot")?;
    if !output.status.success() {
        anyhow::bail!("Herdr api snapshot failed with {}", output.status);
    }
    let mut value: Value =
        serde_json::from_slice(&output.stdout).context("parse Herdr focus snapshot")?;
    Ok(match value.pointer_mut("/result/snapshot") {
        Some(snapshot) => snapshot.take(),
        None => value,
    })
}

/// Resolve a workspace/tab focus event to that tab's focused pane. Ignore a
/// delayed event once the session has focused somewhere else.
pub fn focused_pane_in_snapshot(
    workspace_id: Option<&str>,
    tab_id: Option<&str>,
) -> Result<Option<String>> {
    let snapshot = api_snapshot()?;
    if workspace_id
        .is_some_and(|id| snapshot.get("focused_workspace_id").and_then(Value::as_str) != Some(id))
        || tab_id
            .is_some_and(|id| snapshot.get("focused_tab_id").and_then(Value::as_str) != Some(id))
    {
        return Ok(None);
    }
    if workspace_id.is_none() && tab_id.is_none() {
        return Ok(snapshot
            .get("focused_pane_id")
            .and_then(Value::as_str)
            .map(str::to_owned));
    }
    let tab_id = tab_id.or_else(|| {
        snapshot
            .get("workspaces")?
            .as_array()?
            .iter()
            .find(|workspace| {
                workspace.get("workspace_id").and_then(Value::as_str) == workspace_id
            })?
            .get("active_tab_id")?
            .as_str()
    });
    let Some(tab_id) = tab_id else {
        return Ok(None);
    };
    Ok(snapshot
        .get("layouts")
        .and_then(Value::as_array)
        .and_then(|layouts| {
            layouts
                .iter()
                .find(|layout| layout.get("tab_id").and_then(Value::as_str) == Some(tab_id))
        })
        .and_then(|layout| layout.get("focused_pane_id"))
        .and_then(Value::as_str)
        .map(str::to_owned))
}

// Reading a pane makes Herdr repaint it, which visibly scrolls the agent's
// terminal. Only the pane that fired the event is worth that cost; every other
// pane keeps the topic it last published.
pub fn refresh_pane_topic(pane: &mut AgentPane) {
    let executable = crate::herdr::executable();
    if let Some(topic) = read_pane_topic(&executable, pane) {
        pane.topic = topic;
    }
}

pub(crate) fn collect_agent_panes(value: &Value, panes: &mut Vec<AgentPane>) {
    match value {
        Value::Object(map) => {
            let pane_id = map
                .get("pane_id")
                .or_else(|| map.get("paneId"))
                .and_then(Value::as_str);
            let kind = map
                .get("agent")
                .and_then(Value::as_str)
                .or_else(|| map.get("kind").and_then(Value::as_str))
                .or_else(|| {
                    map.get("agent_session")
                        .and_then(Value::as_object)
                        .and_then(|session| session.get("agent"))
                        .and_then(Value::as_str)
                });
            if let (Some(pane_id), Some(kind)) = (pane_id, kind) {
                if let Some(harness) = Harness::from_agent_name(kind) {
                    let tokens: BTreeMap<String, String> = map
                        .get("tokens")
                        .and_then(Value::as_object)
                        .into_iter()
                        .flat_map(|tokens| tokens.iter())
                        .filter_map(|(name, value)| {
                            value
                                .as_str()
                                .map(|value| (name.clone(), value.to_string()))
                        })
                        .collect();
                    let topic = tokens.get("quota_topic").cloned().unwrap_or_default();
                    let session_summary = tokens.get("quota_session").cloned().unwrap_or_default();
                    let session =
                        map.get("agent_session")
                            .and_then(Value::as_object)
                            .and_then(|session| {
                                session.get("value").and_then(Value::as_str).map(|value| {
                                    AgentSession {
                                        kind: session
                                            .get("kind")
                                            .and_then(Value::as_str)
                                            .map(str::to_string),
                                        value: value.to_string(),
                                    }
                                })
                            });
                    let workspace_id = map
                        .get("workspace_id")
                        .or_else(|| map.get("workspaceId"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| workspace_id_from_pane_id(pane_id))
                        .unwrap_or_default();
                    let status = map
                        .get("agent_status")
                        .or_else(|| map.get("agentStatus"))
                        .or_else(|| map.get("status"))
                        .or_else(|| map.get("state"))
                        .and_then(Value::as_str)
                        .map(AgentStatus::parse)
                        .unwrap_or_default();
                    let focused = map.get("focused").and_then(Value::as_bool).unwrap_or(false);
                    // Codex rollouts record the native foreground process's
                    // cwd. Other collectors keep the pane cwd contract they
                    // already use.
                    let cwd = (harness == Harness::Codex)
                        .then(|| map.get("foreground_cwd"))
                        .flatten()
                        .or_else(|| map.get("cwd"))
                        .or_else(|| map.get("foreground_cwd"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let title = map
                        .get("terminal_title_stripped")
                        .or_else(|| map.get("terminal_title"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    panes.push(AgentPane {
                        pane_id: pane_id.to_string(),
                        workspace_id,
                        cwd,
                        title,
                        harness,
                        session,
                        session_summary,
                        agy_conversation: None,
                        // Preserve the last published topic during quota-only
                        // refreshes. Agent events refresh it from pane output.
                        topic,
                        tokens,
                        status,
                        focused,
                    });
                }
            }
            for child in map.values() {
                collect_agent_panes(child, panes);
            }
        }
        Value::Array(values) => {
            for child in values {
                collect_agent_panes(child, panes);
            }
        }
        _ => {}
    }
}

fn working_providers_from(value: &Value) -> Vec<Provider> {
    let mut providers = Vec::new();
    collect_working_providers(value, &mut providers, &mut Vec::new());
    providers.sort_by_key(|provider| {
        Provider::ALL
            .iter()
            .position(|candidate| candidate == provider)
    });
    providers.dedup();
    providers
}

fn collect_working_providers(
    value: &Value,
    providers: &mut Vec<Provider>,
    pane_ids: &mut Vec<String>,
) {
    match value {
        Value::Object(map) => {
            let kind = map
                .get("agent")
                .and_then(Value::as_str)
                .or_else(|| map.get("kind").and_then(Value::as_str))
                .or_else(|| {
                    map.get("agent_session")
                        .and_then(Value::as_object)
                        .and_then(|session| session.get("agent"))
                        .and_then(Value::as_str)
                });
            let status = map
                .get("agent_status")
                .or_else(|| map.get("agentStatus"))
                .or_else(|| map.get("status"))
                .or_else(|| map.get("state"))
                .and_then(Value::as_str);
            if let (Some(kind), Some(status)) = (kind, status) {
                if status.eq_ignore_ascii_case("working") {
                    if Harness::from_agent_name(kind).is_some() {
                        if let Some(pane_id) = map
                            .get("pane_id")
                            .or_else(|| map.get("paneId"))
                            .and_then(Value::as_str)
                        {
                            pane_ids.push(pane_id.to_string());
                        }
                    }
                    if let Some(provider) = Harness::billing_for_agent(kind) {
                        providers.push(provider);
                    }
                }
            }
            for child in map.values() {
                collect_working_providers(child, providers, pane_ids);
            }
        }
        Value::Array(values) => {
            for child in values {
                collect_working_providers(child, providers, pane_ids);
            }
        }
        _ => {}
    }
}

pub fn publish_pane_tokens(
    panes: &[AgentPane],
    tokens: &[PaneTokens],
    sequence: u64,
    row: RowStyle,
    workspace_summary: &BTreeMap<String, String>,
) -> Result<()> {
    publish_pane_tokens_inner(panes, tokens, sequence, row, false, workspace_summary)
}

/// Watcher refreshes may need to clear a stale icon while its pane is scrolled.
/// The inner publisher still sends only the icon twins in that case; quota and
/// topic writes remain deferred until the pane is visible.
pub fn publish_pane_tokens_with_scrolled_icons(
    panes: &[AgentPane],
    tokens: &[PaneTokens],
    sequence: u64,
    row: RowStyle,
    workspace_summary: &BTreeMap<String, String>,
) -> Result<()> {
    publish_pane_tokens_inner(panes, tokens, sequence, row, true, workspace_summary)
}

/// Sidebar icon colour must update on focus even if the terminal is scrolled —
/// the scroll guard exists to protect reading scrollback during quota refreshes,
/// not to leave a stale teal glyph after mark-seen.
pub fn publish_status_icons(
    panes: &[AgentPane],
    tokens: &[PaneTokens],
    sequence: u64,
    row: RowStyle,
    workspace_summary: &BTreeMap<String, String>,
) -> Result<()> {
    publish_pane_tokens_inner(panes, tokens, sequence, row, true, workspace_summary)
}

/// Focus and watcher reconciliation change only the three icon colour tokens.
/// They must not turn an icon acknowledgement into a quota or group refresh.
pub fn publish_icon_tokens(panes: &[AgentPane], sequence: u64) -> Result<()> {
    if panes.is_empty() {
        return Ok(());
    }
    let executable = crate::herdr::executable();
    // `report_icon_metadata` writes only `ICON_TOKEN_NAMES`, so head election
    // here would be dead work (one `agent list` per focus event). Pass no
    // heads; the group tokens it changes in `desired` are never reported.
    let group_heads = BTreeMap::new();
    let mut reported = 0;
    let mut failed = Vec::new();
    for pane in panes {
        let mut desired = pane.tokens.clone();
        // Fork: vendor nesting is off (`shares_login_quota`), so every pane is
        // `Flat` and its own status colours its icon.
        apply_group_and_icon(
            &mut desired,
            pane,
            &group_heads,
            &group_heads,
            &BTreeMap::new(),
            VendorRow::Flat,
            None,
        );
        if icon_tokens_match(&pane.tokens, &desired) {
            continue;
        }
        reported += 1;
        if !report_icon_metadata(&executable, pane, &desired, sequence)? {
            failed.push(pane.pane_id.clone());
        }
    }
    if reported > 0 && failed.len() == reported {
        anyhow::bail!(
            "Herdr icon report failed for every pane: {}",
            failed.join(", ")
        );
    }
    Ok(())
}

fn publish_pane_tokens_inner(
    panes: &[AgentPane],
    tokens: &[PaneTokens],
    sequence: u64,
    row: RowStyle,
    allow_while_scrolled: bool,
    workspace_summary: &BTreeMap<String, String>,
) -> Result<()> {
    let executable = crate::herdr::executable();
    // One `workspace list` per pass serves both the Space labels and the
    // workspace-scope footer comparison.
    let workspaces = list_workspaces();
    let workspace_labels = workspaces
        .as_ref()
        .map(|workspaces| {
            workspaces
                .iter()
                .filter_map(|workspace| Some((workspace.id.clone(), workspace.label.clone()?)))
                .collect()
        })
        .unwrap_or_default();
    // Event/focus publish one pane. Head selection and sibling clears need the
    // full Space membership — otherwise a lone pane preserves a stale
    // `$quota_group` and the Space name prints twice (radar writes `group:null`
    // on every non-head every frame).
    let inventory = match list_agent_panes() {
        Ok(all) if !all.is_empty() => all,
        _ => panes.to_vec(),
    };
    let rank_by_headroom = group_head_ranks_by_headroom();
    let group_heads = group_head_pane_ids(&inventory, panes, tokens, rank_by_headroom);
    let group_tails = group_tail_pane_ids(&inventory, panes, tokens, rank_by_headroom);
    let nesting = vendor_nesting(&inventory, panes, tokens);
    let wide = !identity_is_narrow(row.shape.content_width);
    let mut reported = 0usize;
    let mut failed = Vec::new();
    for pane in panes {
        let Some(pane_tokens) = tokens.iter().find(|tokens| tokens.pane_id == pane.pane_id) else {
            continue;
        };
        let topic = display_topic(pane);
        let mut desired = match &pane_tokens.quota {
            PaneQuotaUpdate::Replace(values) => desired_replaced(values, &topic, row.shape),
            PaneQuotaUpdate::Clear => desired_cleared_quota(pane),
            PaneQuotaUpdate::Preserve => pane.tokens.clone(),
        };
        // A pane that stopped running Agy must not keep naming its old chat.
        if pane.harness != Harness::Agy {
            desired.remove(SESSION_TITLE_TOKEN);
        }
        let role = vendor_row_for(wide, &nesting, &pane.pane_id);
        // A Codex helper is a separately steerable seat even when it shares
        // account quota with the workspace head. Keep its own identity line.
        let codex_child = role == VendorRow::Child && pane.harness == Harness::Codex;
        if let Some(identity) = &pane_tokens.identity {
            apply_identity(
                &mut desired,
                identity,
                row.shape.content_width,
                if codex_child { VendorRow::Head } else { role },
            );
        } else if codex_child {
            unindent_token(&mut desired, "quota_model");
            desired.insert("quota_provider".to_string(), "Codex".to_string());
            apply_nested_head_from_tokens(&mut desired);
        } else if role == VendorRow::Child {
            apply_nested_child_from_tokens(&mut desired);
        } else if role == VendorRow::Head {
            apply_nested_head_from_tokens(&mut desired);
        }
        if let Some(context) = &pane_tokens.context {
            apply_context(&mut desired, context, sequence / 1_000, row);
        }
        // Only when present: other panes' cache rows come from `desired_tokens`.
        if let Some(cache) = &pane_tokens.cache {
            apply_cache(&mut desired, Some(cache), sequence / 1_000);
        }
        fold_cache_row(&mut desired, row);
        match role {
            VendorRow::Head => {
                // Share-window rows exist only in Gauges. Packed/Stacked would
                // promote 5h/7d/30d onto names those layouts never render.
                if row.shape.layout == crate::cli::SidebarLayout::Gauges {
                    promote_shared_quota(&mut desired);
                }
                strip_vendor_head_session(&mut desired);
            }
            VendorRow::Child => {
                strip_account_quota_tokens(&mut desired);
                strip_vendor_child_extras(&mut desired);
            }
            VendorRow::Flat => {
                if !pane_tokens.show_account_quota {
                    strip_account_quota_tokens(&mut desired);
                }
            }
        }
        strip_flat_gauge_model_if_unused(&mut desired, row, role);
        apply_group_and_icon(
            &mut desired,
            pane,
            &group_heads,
            &group_tails,
            &workspace_labels,
            if codex_child { VendorRow::Flat } else { role },
            Some(vendor_icon_status(&nesting, pane, role)),
        );
        apply_pack_gap(
            &mut desired,
            role,
            &nesting,
            &pane.pane_id,
            pack_gap_enabled(),
        );
        if let Some(key) = nesting.stack.get(&pane.pane_id) {
            desired.insert(STACK_TOKEN.to_string(), key.clone());
        }
        // Summary rows: their own source and comparison. Preserve leaves them.
        let desired_summary = match &pane_tokens.quota {
            PaneQuotaUpdate::Replace(values) => Some(desired_summary_tokens(values)),
            PaneQuotaUpdate::Clear => Some(BTreeMap::new()),
            PaneQuotaUpdate::Preserve => None,
        };
        let rows_match = metadata_matches(&pane.tokens, &desired);
        let summary_match = desired_summary
            .as_ref()
            .is_none_or(|summary| summary_tokens_match(&pane.tokens, summary));
        if rows_match && summary_match {
            continue;
        }
        // Herdr versions that repaint metadata can snap a terminal viewport
        // back to the bottom. Never mutate pane metadata while the user is
        // reading scrollback; the next refresh after they return catches up.
        // Icon-only sync may proceed while scrolled — see publish_status_icons.
        if pane_is_scrolled(&executable, &pane.pane_id) {
            if !allow_while_scrolled || icon_tokens_match(&pane.tokens, &desired) {
                continue;
            }
            reported += 1;
            if !report_icon_metadata(&executable, pane, &desired, sequence)? {
                failed.push(pane.pane_id.clone());
            }
            continue;
        }
        if !rows_match {
            reported += 1;
            let names = metadata_report_names(pane, &desired);
            if !report_metadata(
                &executable,
                "pane",
                &pane.pane_id,
                PLUGIN_ID,
                names,
                &desired,
                sequence,
            )? {
                failed.push(pane.pane_id.clone());
            }
        }
        if let Some(summary) = desired_summary.filter(|_| !summary_match) {
            reported += 1;
            let names = summary_report_names(&pane.tokens, &summary);
            if !report_metadata(
                &executable,
                "pane",
                &pane.pane_id,
                SUMMARY_SOURCE,
                names,
                &summary,
                sequence,
            )? {
                failed.push(pane.pane_id.clone());
            }
        }
    }
    reported += sync_sibling_group_headers(
        &executable,
        &inventory,
        panes,
        &group_heads,
        &group_tails,
        &workspace_labels,
        sequence,
        &mut failed,
    )?;
    // Workspace rows never fail the pass: the panes above are already out.
    match &workspaces {
        Ok(workspaces) => {
            publish_workspace_summary(&executable, workspaces, workspace_summary, sequence)
        }
        Err(error) => eprintln!("herdr-agent-quota: workspace summary skipped: {error:#}"),
    }
    // A pane can exit between `agent list` and this report, and the exit event
    // itself triggers a publish. One stale pane id must not stop the panes
    // that are still alive from being updated.
    if reported > 0 && failed.len() == reported {
        anyhow::bail!(
            "Herdr metadata report failed for every pane: {}",
            failed.join(", ")
        );
    }
    Ok(())
}

fn icon_tokens_match(
    current: &BTreeMap<String, String>,
    desired: &BTreeMap<String, String>,
) -> bool {
    ICON_TOKEN_NAMES
        .into_iter()
        .all(|name| current.get(name) == desired.get(name))
}

pub(crate) fn session_title_token(title: &str) -> String {
    truncate_topic(&strip_control_chars(title))
}

pub(crate) fn report_session_title(pane_id: &str, title: String, sequence: u64) -> Result<()> {
    let executable = executable();
    if pane_is_scrolled(&executable, pane_id) {
        return Ok(());
    }
    let mut desired = BTreeMap::new();
    insert_optional_token(&mut desired, SESSION_TITLE_TOKEN, &title);
    if !report_metadata(
        &executable,
        "pane",
        pane_id,
        PLUGIN_ID,
        [SESSION_TITLE_TOKEN],
        &desired,
        sequence,
    )? {
        anyhow::bail!("Herdr title report failed for {pane_id}");
    }
    Ok(())
}

fn report_icon_metadata(
    executable: &std::ffi::OsStr,
    pane: &AgentPane,
    desired: &BTreeMap<String, String>,
    sequence: u64,
) -> Result<bool> {
    let mut command = Command::new(executable);
    command
        .args([
            "pane",
            "report-metadata",
            &pane.pane_id,
            "--source",
            PLUGIN_ID,
        ])
        .args(["--seq", &sequence.to_string(), "--ttl-ms", METADATA_TTL_MS]);
    for name in ICON_TOKEN_NAMES {
        if let Some(value) = desired.get(name) {
            command.args(["--token", &format!("{name}={value}")]);
        } else {
            command.args(["--clear-token", name]);
        }
    }
    let output = command.output().context("report icon metadata to Herdr")?;
    Ok(output.status.success())
}

/// `scope` is `pane` or `workspace`; both take the same report arguments.
fn report_metadata<S: AsRef<str>>(
    executable: &std::ffi::OsStr,
    scope: &str,
    id: &str,
    source: &str,
    names: impl IntoIterator<Item = S>,
    desired: &BTreeMap<String, String>,
    sequence: u64,
) -> Result<bool> {
    let mut command = Command::new(executable);
    command
        .args([scope, "report-metadata", id, "--source", source])
        .args(["--seq", &sequence.to_string()])
        .args(["--ttl-ms", METADATA_TTL_MS]);
    for name in names {
        let name = name.as_ref();
        if let Some(value) = desired.get(name) {
            command.args(["--token", &format!("{name}={value}")]);
        } else {
            command.args(["--clear-token", name]);
        }
    }
    let output = command.output().context("report quota metadata to Herdr")?;
    Ok(output.status.success())
}

/// Clear or set the group tokens on siblings in the same Space that this pass
/// did not otherwise touch. Without this, a one-pane event leaves the old
/// head's header (or the old tail's blank row) in place after headroom or a
/// closed pane moves it to another pane.
#[allow(clippy::too_many_arguments)]
fn sync_sibling_group_headers(
    executable: &std::ffi::OsStr,
    inventory: &[AgentPane],
    published: &[AgentPane],
    group_heads: &BTreeMap<String, String>,
    group_tails: &BTreeMap<String, String>,
    workspace_labels: &BTreeMap<String, String>,
    sequence: u64,
    failed: &mut Vec<String>,
) -> Result<usize> {
    let mut reported = 0usize;
    for (sibling, want) in sibling_group_updates(
        inventory,
        published,
        group_heads,
        group_tails,
        workspace_labels,
    ) {
        if pane_is_scrolled(executable, &sibling.pane_id) {
            continue;
        }
        reported += 1;
        let mut command = Command::new(executable);
        command
            .args([
                "pane",
                "report-metadata",
                &sibling.pane_id,
                "--source",
                PLUGIN_ID,
            ])
            .args(["--seq", &sequence.to_string()])
            .args(["--ttl-ms", METADATA_TTL_MS]);
        for (name, value) in want {
            if let Some(value) = value {
                command.args(["--token", &format!("{name}={value}")]);
            } else {
                command.args(["--clear-token", name]);
            }
        }
        let output = command.output().context("report group header to Herdr")?;
        if !output.status.success() {
            failed.push(sibling.pane_id.clone());
        }
    }
    Ok(reported)
}

/// Siblings in a Space this pass touched, not published themselves, whose
/// group tokens differ from what the current head and tail call for.
fn sibling_group_updates<'a>(
    inventory: &'a [AgentPane],
    published: &[AgentPane],
    group_heads: &BTreeMap<String, String>,
    group_tails: &BTreeMap<String, String>,
    workspace_labels: &BTreeMap<String, String>,
) -> Vec<(&'a AgentPane, GroupTokens)> {
    let published_ids = published
        .iter()
        .map(|pane| pane.pane_id.as_str())
        .collect::<BTreeSet<_>>();
    let touched = published
        .iter()
        .map(|pane| pane.workspace_id.as_str())
        .filter(|workspace| !workspace.is_empty())
        .collect::<BTreeSet<_>>();
    inventory
        .iter()
        .filter(|sibling| !published_ids.contains(sibling.pane_id.as_str()))
        .filter(|sibling| touched.contains(sibling.workspace_id.as_str()))
        .filter_map(|sibling| {
            let want = group_tokens(sibling, group_heads, group_tails, workspace_labels);
            let unchanged = want.iter().all(|(name, value)| {
                sibling.tokens.get(*name).filter(|value| !value.is_empty()) == value.as_ref()
            });
            (!unchanged).then_some((sibling, want))
        })
        .collect()
}

fn pane_is_scrolled(executable: &std::ffi::OsStr, pane_id: &str) -> bool {
    let Ok(output) = Command::new(executable)
        .args(["pane", "get", pane_id])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    serde_json::from_slice::<Value>(&output.stdout)
        .ok()
        .and_then(|value| {
            value
                .pointer("/result/pane/scroll/offset_from_bottom")
                .and_then(Value::as_u64)
        })
        .is_some_and(|offset| offset > 0)
}

/// `w1:p9` → `w1`. Used when an older inventory omits `workspace_id`.
fn workspace_id_from_pane_id(pane_id: &str) -> Option<String> {
    let (workspace, _) = pane_id.split_once(':')?;
    (!workspace.is_empty()).then(|| workspace.to_string())
}

/// One entry of `herdr workspace list`. `tokens` is omitted by Herdr when
/// empty, so absent reads as empty.
#[derive(Debug, PartialEq, Eq)]
struct WorkspaceEntry {
    id: String,
    label: Option<String>,
    tokens: BTreeMap<String, String>,
}

fn list_workspaces() -> Result<Vec<WorkspaceEntry>> {
    let executable = crate::herdr::executable();
    let output = Command::new(&executable)
        .args(["workspace", "list"])
        .output()
        .context("list Herdr workspaces")?;
    if !output.status.success() {
        anyhow::bail!("Herdr workspace list failed with {}", output.status);
    }
    let value: Value = serde_json::from_slice(&output.stdout).context("parse workspace list")?;
    let mut workspaces = Vec::new();
    collect_workspaces(&value, &mut workspaces);
    Ok(workspaces)
}

fn collect_workspaces(value: &Value, workspaces: &mut Vec<WorkspaceEntry>) {
    match value {
        Value::Object(map) => {
            let id = map
                .get("workspace_id")
                .or_else(|| map.get("workspaceId"))
                .and_then(Value::as_str);
            if let Some(id) = id.filter(|_| map.contains_key("label")) {
                workspaces.push(WorkspaceEntry {
                    id: id.to_string(),
                    label: map.get("label").and_then(Value::as_str).map(str::to_string),
                    tokens: map
                        .get("tokens")
                        .and_then(Value::as_object)
                        .into_iter()
                        .flatten()
                        .filter_map(|(name, value)| {
                            Some((name.clone(), value.as_str()?.to_string()))
                        })
                        .collect(),
                });
            }
            for child in map.values() {
                collect_workspaces(child, workspaces);
            }
        }
        Value::Array(values) => {
            for child in values {
                collect_workspaces(child, workspaces);
            }
        }
        _ => {}
    }
}

/// Always-on footer rows live on every workspace (R27). A workspace already
/// carrying exactly `desired` is not written; a closed one fails its report
/// and is skipped.
fn publish_workspace_summary(
    executable: &std::ffi::OsStr,
    workspaces: &[WorkspaceEntry],
    desired: &BTreeMap<String, String>,
    sequence: u64,
) {
    let mut failed = Vec::new();
    for workspace in workspaces {
        if summary_tokens_match(&workspace.tokens, desired) {
            continue;
        }
        // Herdr accepts a source's report only with a strictly newer `seq`.
        for (offset, chunk) in (0u64..).zip(workspace_report_chunks(&workspace.tokens, desired)) {
            let sent = report_metadata(
                executable,
                "workspace",
                &workspace.id,
                SUMMARY_SOURCE,
                &chunk,
                desired,
                sequence + offset,
            );
            if !matches!(sent, Ok(true)) {
                failed.push(workspace.id.as_str());
                break;
            }
        }
    }
    if !failed.is_empty() {
        eprintln!(
            "herdr-agent-quota: workspace summary report failed for {}",
            failed.join(", ")
        );
    }
}

/// Every desired summary name plus the clears, in reports of at most 16, when
/// anything differs: Herdr renews a token's TTL only when it is re-sent, so an
/// unchanged name must ride along. Clears go first so a workspace never passes
/// Herdr's per-resource cap mid-update (re-sent names add no keys).
fn workspace_report_chunks(
    current: &BTreeMap<String, String>,
    desired: &BTreeMap<String, String>,
) -> Vec<Vec<String>> {
    if summary_tokens_match(current, desired) {
        return Vec::new();
    }
    let mut names = summary_report_names(current, desired);
    names.sort_by_key(|name| desired.contains_key(name));
    names
        .chunks(MAX_METADATA_TOKENS)
        .map(<[String]>::to_vec)
        .collect()
}

/// Which pane carries the group header for each workspace.
///
/// The header must sit on whichever pane Herdr draws first in the Space.
/// `inventory` is Herdr's `agent list`, which walks workspaces → tabs → layout
/// in the same order the Agent panel draws under Herdr's default `grouped`
/// sort, so with `rank_by_headroom` off the head is simply the first pane
/// listed. A client toggled to `priority` draws another order the plugin
/// cannot observe (no API exposes `agent_panel_sort`), and panes whose agent
/// maps to no known harness are drawn by Herdr but absent here; both put the
/// header one row down and are accepted.
/// Under the plugin's quota view Herdr sorts each Space by headroom (stable,
/// so ties keep layout order), and the head is the tightest pane with the
/// same tie-break. `publishing` / `tokens` overlay headroom for panes this
/// pass is about to write so a forced refresh that moves the title does not
/// leave the old head labelled.
fn group_head_pane_ids(
    inventory: &[AgentPane],
    publishing: &[AgentPane],
    tokens: &[PaneTokens],
    rank_by_headroom: bool,
) -> BTreeMap<String, String> {
    group_edge_pane_ids(inventory, publishing, tokens, rank_by_headroom, false)
}

/// Which pane carries `$quota_group_tail`: the last pane of each Space in the
/// same order [`group_head_pane_ids`] takes the first from, so the same known
/// limits apply: an untracked agent that Herdr draws last puts the tail one
/// pane early. A one-pane Space has its head and tail on one pane.
fn group_tail_pane_ids(
    inventory: &[AgentPane],
    publishing: &[AgentPane],
    tokens: &[PaneTokens],
    rank_by_headroom: bool,
) -> BTreeMap<String, String> {
    group_edge_pane_ids(inventory, publishing, tokens, rank_by_headroom, true)
}

fn group_edge_pane_ids(
    inventory: &[AgentPane],
    publishing: &[AgentPane],
    tokens: &[PaneTokens],
    rank_by_headroom: bool,
    last: bool,
) -> BTreeMap<String, String> {
    let publishing_ids = publishing
        .iter()
        .map(|pane| pane.pane_id.as_str())
        .collect::<BTreeSet<_>>();
    let mut heads: BTreeMap<String, (u8, usize, &str)> = BTreeMap::new();
    for (index, pane) in inventory.iter().enumerate() {
        if pane.workspace_id.is_empty() {
            continue;
        }
        let headroom = if !rank_by_headroom {
            0
        } else if publishing_ids.contains(pane.pane_id.as_str()) {
            published_headroom(pane, tokens)
        } else {
            pane.tokens
                .get(HEADROOM_TOKEN)
                .and_then(|value| value.parse().ok())
                .unwrap_or(u8::MAX)
        };
        let candidate = (headroom, index, pane.pane_id.as_str());
        match heads.get(&pane.workspace_id) {
            Some(current) if (*current <= candidate) != last => {}
            _ => {
                heads.insert(pane.workspace_id.clone(), candidate);
            }
        }
    }
    // A pane present only in this pass (inventory read failed) still needs a
    // head entry so its Space is not left without a label.
    let listed = heads.keys().cloned().collect::<BTreeSet<_>>();
    for (index, pane) in publishing.iter().enumerate() {
        if pane.workspace_id.is_empty() || listed.contains(&pane.workspace_id) {
            continue;
        }
        let headroom = if rank_by_headroom {
            published_headroom(pane, tokens)
        } else {
            0
        };
        let candidate = (headroom, inventory.len() + index, pane.pane_id.as_str());
        match heads.get(&pane.workspace_id) {
            Some(current) if (*current <= candidate) != last => {}
            _ => {
                heads.insert(pane.workspace_id.clone(), candidate);
            }
        }
    }
    heads
        .into_iter()
        .map(|(workspace, (_, _, pane_id))| (workspace, pane_id.to_string()))
        .collect()
}

/// Whether Herdr's Agent panel is under this plugin's headroom-ranked view.
///
/// Off (`agent-order default`) Herdr draws layout order, so the group header
/// must follow that order, not the tightest pane. This reads the plugin's own
/// preference, not the server: the two diverge after `configure` runs outside
/// Herdr (no socket, view left in place) or until the startup hook re-applies
/// the view after a server restart. The cost is a header one row off.
fn group_head_ranks_by_headroom() -> bool {
    let cache = crate::cache::CacheStore::from_env().ok();
    crate::configure::resolved_agent_order(None, cache.as_ref()).is_quota()
}

fn published_headroom(pane: &AgentPane, tokens: &[PaneTokens]) -> u8 {
    tokens
        .iter()
        .find(|tokens| tokens.pane_id == pane.pane_id)
        .and_then(|tokens| match &tokens.quota {
            PaneQuotaUpdate::Replace(values) => values.quota_headroom,
            _ => None,
        })
        .or_else(|| {
            pane.tokens
                .get(HEADROOM_TOKEN)
                .and_then(|value| value.parse().ok())
        })
        .unwrap_or(u8::MAX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VendorRow {
    Flat,
    Head,
    Child,
}

struct VendorNesting {
    heads: BTreeSet<String>,
    children: BTreeSet<String>,
    last_children: BTreeSet<String>,
    stack: BTreeMap<String, String>,
    header_icon: BTreeMap<String, AgentStatus>,
}

fn vendor_row_for(wide: bool, nesting: &VendorNesting, pane_id: &str) -> VendorRow {
    if !wide {
        VendorRow::Flat
    } else if nesting.children.contains(pane_id) {
        VendorRow::Child
    } else if nesting.heads.contains(pane_id) {
        VendorRow::Head
    } else {
        VendorRow::Flat
    }
}

fn vendor_icon_status(nesting: &VendorNesting, pane: &AgentPane, role: VendorRow) -> AgentStatus {
    if role == VendorRow::Head {
        nesting
            .header_icon
            .get(&pane.pane_id)
            .copied()
            .unwrap_or(AgentStatus::Idle)
    } else {
        pane.icon_status()
    }
}

fn vendor_nesting(
    inventory: &[AgentPane],
    overlay: &[AgentPane],
    tokens: &[PaneTokens],
) -> VendorNesting {
    let overlay_ids = overlay
        .iter()
        .map(|pane| pane.pane_id.as_str())
        .collect::<BTreeSet<_>>();
    let panes: Vec<&AgentPane> = overlay
        .iter()
        .chain(
            inventory
                .iter()
                .filter(|pane| !overlay_ids.contains(pane.pane_id.as_str())),
        )
        .collect();
    let mut groups: BTreeMap<(String, u8), Vec<&AgentPane>> = BTreeMap::new();
    for pane in &panes {
        if pane.workspace_id.is_empty() || !shares_login_quota(pane.harness) {
            continue;
        }
        groups.entry(nest_group_key(pane)).or_default().push(*pane);
    }
    let mut heads = BTreeSet::new();
    let mut children = BTreeSet::new();
    let mut last_children = BTreeSet::new();
    let mut stack = BTreeMap::new();
    let mut header_icon = BTreeMap::new();
    for ((_, index), members) in &groups {
        let min_head = members
            .iter()
            .map(|pane| published_headroom(pane, tokens))
            .min()
            .unwrap_or(u8::MAX);
        let nested = members.len() >= 2;
        let head_id = vendor_group_head(members);
        if nested {
            heads.insert(head_id.clone());
            header_icon.insert(
                head_id.clone(),
                if members.iter().any(|pane| pane.working()) {
                    AgentStatus::Working
                } else {
                    AgentStatus::Idle
                },
            );
        }
        for pane in members {
            let own = published_headroom(pane, tokens);
            let role = if nested && pane.pane_id != head_id {
                children.insert(pane.pane_id.clone());
                '1'
            } else {
                '0'
            };
            stack.insert(
                pane.pane_id.clone(),
                format!("{min_head:03}{index:02}{role}{own:03}"),
            );
        }
        if nested {
            if let Some(last) = members
                .iter()
                .filter(|pane| pane.pane_id != head_id)
                .max_by_key(|pane| {
                    (
                        stack.get(&pane.pane_id).cloned().unwrap_or_default(),
                        pane.pane_id.as_str(),
                    )
                })
            {
                last_children.insert(last.pane_id.clone());
            }
        }
    }
    for pane in panes {
        stack.entry(pane.pane_id.clone()).or_insert_with(|| {
            let own = published_headroom(pane, tokens);
            format!("{own:03}990{own:03}")
        });
    }
    VendorNesting {
        heads,
        children,
        last_children,
        stack,
        header_icon,
    }
}

/// Fork: off (`fork/README.md`, Upstream policy). Upstream folds a second
/// same-vendor pane in a Space into a nested child that loses cache, TTL and
/// its own 5h/7d/30d rows. `false` empties `vendor_nesting`, so every pane is
/// `VendorRow::Flat` and `mark_one_quota_row_per_vendor` returns early.
pub(crate) fn shares_login_quota(harness: Harness) -> bool {
    FORK_VENDOR_NESTING
        && matches!(
            harness,
            Harness::Grok | Harness::Codex | Harness::Devin | Harness::OpenCode | Harness::Cursor
        )
}

const FORK_VENDOR_NESTING: bool = false;

/// Same-Space same-vendor group. Grok is one login-scoped vendor: the
/// collector reads one `auth.json`, so two Grok tabs in a Space share 5h/7d.
pub(crate) fn nest_group_key(pane: &AgentPane) -> (String, u8) {
    (pane.workspace_id.clone(), harness_stack_index(pane.harness))
}

fn vendor_group_head(members: &[&AgentPane]) -> String {
    members
        .iter()
        .map(|pane| pane.pane_id.as_str())
        .min()
        .unwrap_or_default()
        .to_string()
}

fn harness_stack_index(harness: Harness) -> u8 {
    crate::cli::AgentSelection::SUPPORTED
        .iter()
        .position(|item| *item == harness)
        .unwrap_or(99) as u8
}

fn group_label_for(
    pane: &AgentPane,
    group_heads: &BTreeMap<String, String>,
    workspace_labels: &BTreeMap<String, String>,
) -> Option<String> {
    if pane.workspace_id.is_empty() {
        return None;
    }
    if group_heads
        .get(&pane.workspace_id)
        .is_none_or(|head| head != &pane.pane_id)
    {
        return None;
    }
    workspace_labels
        .get(&pane.workspace_id)
        .cloned()
        .filter(|label| !label.is_empty())
        .or_else(|| {
            let id = pane.workspace_id.clone();
            (!id.is_empty()).then_some(id)
        })
}

/// Always reported together so a lagging inventory cannot leave a stale
/// colour twin on screen after working→done or done→idle.
const ICON_TOKEN_NAMES: [&str; 3] = ["quota_icon", "quota_icon_working", "quota_icon_done"];

/// Flat Gauges normally render the packed `$quota_provider_model` identity,
/// so the standalone model token is redundant and can stay out of the report
/// budget. When the provider field is hidden, configure deliberately degrades
/// that identity row to `$quota_model`; keep it only for that exact shape.
fn strip_flat_gauge_model_if_unused(
    desired: &mut BTreeMap<String, String>,
    row: RowStyle,
    role: VendorRow,
) {
    if row.shape.layout != crate::cli::SidebarLayout::Gauges || role != VendorRow::Flat {
        return;
    }
    let model_only_identity = row.fields.contains(crate::cli::SidebarField::Model)
        && !row.fields.contains(crate::cli::SidebarField::Provider);
    if !model_only_identity {
        desired.remove("quota_model");
    }
}

/// Vendor mark always; group header only on the Space head pane.
///
/// `$quota_icon` always carries the glyph so it stays the first identity
/// token. Working/done/blocked colour is an invisible suffix matched by Herdr
/// `rules`; publishing a later twin on a Space head hang-indents the mark
/// one cell to the right. Stale `$quota_pad` from older builds is cleared,
/// as are leftover `_working` / `_done` twins.
///
/// Fork: no member indent. Upstream prefixes a Space member's logo (and a
/// nested child's `quota_model`) with `GROUP_MEMBER_INDENT`. Here every
/// member carries `$quota_group_gap`, so its icon row is already a
/// continuation row like the head's, and the prefix drew a two-column step
/// (`fork/README.md`, Upstream policy).
fn apply_group_and_icon(
    desired: &mut BTreeMap<String, String>,
    pane: &AgentPane,
    group_heads: &BTreeMap<String, String>,
    group_tails: &BTreeMap<String, String>,
    workspace_labels: &BTreeMap<String, String>,
    role: VendorRow,
    icon_status: Option<AgentStatus>,
) {
    if role == VendorRow::Child {
        for token in ICON_TOKEN_NAMES {
            desired.remove(token);
        }
        desired.remove("quota_provider");
        desired.remove("quota_provider_model");
        desired.remove(NEST_GAP_TOKEN);
    } else {
        let tag = match icon_status.unwrap_or_else(|| pane.icon_status()) {
            AgentStatus::Working => crate::icons::WORKING_TAG,
            AgentStatus::Done => crate::icons::DONE_TAG,
            AgentStatus::Blocked => crate::icons::BLOCKED_TAG,
            _ => "",
        };
        // An Agy pane's quota tag rides through: the full pass seeds it from
        // the snapshot, icon-only and preserve passes keep the published one.
        let quota = match desired.get("quota_icon") {
            Some(value) if pane.harness == Harness::Agy => crate::icons::quota_tag_in(value),
            _ => "",
        };
        let glyph = crate::icons::for_harness(pane.harness);
        let reserve = crate::icons::SIDEBAR_RESERVE;
        desired.insert(
            "quota_icon".to_string(),
            format!("{glyph}{tag}{quota}{reserve}"),
        );
        desired.remove("quota_icon_working");
        desired.remove("quota_icon_done");
        desired.remove(NEST_GAP_TOKEN);
    }
    desired.remove("quota_pad");
    // Never preserve a previous header or tail: panes that are not the head
    // or tail must omit the token so the report clears it. Blind preserve is
    // what left `ifs` on two panes.
    for (name, value) in group_tokens(pane, group_heads, group_tails, workspace_labels) {
        if let Some(value) = value {
            desired.insert(name.to_string(), value);
        } else {
            desired.remove(name);
        }
    }
}

/// `quota_group`, `quota_group_gap`, `quota_group_tail`, each set or absent.
type GroupTokens = [(&'static str, Option<String>); 3];

/// Header on the head, gap on every other pane (see [`GROUP_GAP_TOKEN`]),
/// tail on the last pane.
fn group_tokens(
    pane: &AgentPane,
    group_heads: &BTreeMap<String, String>,
    group_tails: &BTreeMap<String, String>,
    workspace_labels: &BTreeMap<String, String>,
) -> GroupTokens {
    let label = group_label_for(pane, group_heads, workspace_labels);
    let gap = label.is_none().then(|| GROUP_GAP.to_string());
    let is_tail =
        !pane.workspace_id.is_empty() && group_tails.get(&pane.workspace_id) == Some(&pane.pane_id);
    [
        ("quota_group", label),
        (GROUP_GAP_TOKEN, gap),
        (GROUP_TAIL_TOKEN, is_tail.then(|| GROUP_TAIL.to_string())),
    ]
}

/// The blank row above a member's icon, which the enlarged mark draws up into.
///
/// Every pane except the Space head carries it. Herdr drops empty rows first
/// and then indents row 0 by one column and every later row by three; a member
/// without the gap would have its icon on row 0, two columns left of the
/// head's. On the head the Space name is row 0, so the icon row follows it
/// directly. A whitespace value is dropped by Herdr, so the row holds one
/// U+2800 (see [`crate::icons::SIDEBAR_RESERVE`]).
const GROUP_GAP_TOKEN: &str = "quota_group_gap";
const GROUP_GAP: &str = "\u{2800}";
/// The blank row after a Space's last pane, which sets the next Space name
/// apart from it. Configure puts its row last in every managed layout.
const GROUP_TAIL_TOKEN: &str = "quota_group_tail";
const GROUP_TAIL: &str = "\u{2800}";

/// [`desired_tokens`] plus an Agy pane's quota tag, seeded alone in
/// `quota_icon`: [`apply_group_and_icon`] builds the icon around it.
fn desired_replaced(
    values: &MetadataTokens,
    topic: &str,
    shape: SidebarShape,
) -> BTreeMap<String, String> {
    let mut desired = desired_tokens(values, topic, shape);
    let quota = crate::icons::quota_tag(values.quota_icon_severity);
    if !quota.is_empty() {
        desired.insert("quota_icon".to_string(), quota.to_string());
    }
    desired
}

fn desired_tokens(
    values: &MetadataTokens,
    topic: &str,
    shape: SidebarShape,
) -> BTreeMap<String, String> {
    let mut tokens = BTreeMap::new();
    insert_optional_token(&mut tokens, "quota_provider", &values.quota_provider);
    tokens.insert(
        "quota_provider_model".to_string(),
        values.quota_provider_model.clone(),
    );
    insert_optional_token(&mut tokens, "quota_model", &values.quota_model);
    insert_context_token(
        &mut tokens,
        &values.quota_context,
        values.quota_context_severity,
        shape,
    );
    insert_optional_token(&mut tokens, "quota_cache", &values.quota_cache);
    insert_optional_token(&mut tokens, "quota_cache_ttl", &values.quota_cache_ttl);
    insert_optional_token(&mut tokens, "quota_cache_state", &values.quota_cache_state);
    let week_base = week_style_base(&values.quota_5h, &values.quota_context);
    insert_severity_token(
        &mut tokens,
        "quota_5h",
        &values.quota_5h,
        values.quota_5h_severity,
    );
    insert_severity_token(
        &mut tokens,
        week_base,
        &values.quota_week,
        values.quota_week_severity,
    );
    insert_severity_token(
        &mut tokens,
        "quota_week_scoped",
        &values.quota_week_scoped,
        values.quota_week_scoped_severity,
    );
    insert_severity_token(
        &mut tokens,
        "quota_month",
        &values.quota_month,
        values.quota_month_severity,
    );
    insert_optional_token(&mut tokens, "quota_topic", topic);
    insert_optional_token(
        &mut tokens,
        SESSION_TITLE_TOKEN,
        &session_title_token(&values.session_title),
    );
    if let Some(error) = &values.quota_error {
        tokens.insert("quota_error".to_string(), error.clone());
    }
    if let Some(headroom) = values.quota_headroom {
        tokens.insert(HEADROOM_TOKEN.to_string(), format!("{headroom:03}"));
    }
    tokens
}

/// The footer row this pane supplies, or nothing (summary off, or no window).
pub(crate) fn desired_summary_tokens(values: &MetadataTokens) -> BTreeMap<String, String> {
    let mut tokens = BTreeMap::new();
    let Some(account) = values
        .account
        .as_ref()
        .filter(|account| !account.segments.is_empty())
    else {
        return tokens;
    };
    let id = account.family.id;
    tokens.insert(SUMMARY_TITLE_TOKEN.to_string(), SUMMARY_TITLE.to_string());
    tokens.insert(
        format!("quota_acct_{id}_icon"),
        if account.roomy_icon && !account.gap && account.hermes_badge.is_some() {
            // The Hermes badge follows the mark on a wide row; one blank cell
            // less than the full reserve, still enough for the mark to overflow.
            format!("{} \u{2800}", account.family.icon)
        } else if account.gap || account.roomy_icon {
            crate::presentation::lines_icon(account.family.icon)
        } else {
            // The mark draws wider than one cell and would touch the next
            // text; U+2800 survives Herdr's trim and takes the overflow.
            format!("{}\u{2800}", account.family.icon)
        },
    );
    for (slot, segment) in account.segments.iter().take(3).enumerate() {
        insert_severity_token(
            &mut tokens,
            &format!("quota_acct_{id}_w{}", slot + 1),
            &segment.text,
            segment.severity,
        );
    }
    insert_optional_token(
        &mut tokens,
        &format!("quota_acct_{id}_reset"),
        &account.reset,
    );
    tokens.extend(crate::presentation::hermes_badge_tokens(account));
    if account.gap {
        tokens.insert(format!("quota_acct_{id}_gap"), "\u{2800}".to_string());
    }
    tokens
}

fn is_summary_token(name: &str) -> bool {
    name.starts_with(SUMMARY_TOKEN_PREFIX)
}

fn summary_tokens_match(
    current: &BTreeMap<String, String>,
    desired: &BTreeMap<String, String>,
) -> bool {
    current
        .iter()
        .filter(|(name, _)| is_summary_token(name))
        .eq(desired.iter())
}

/// Desired names plus every summary name the pane still carries, so a moved
/// severity variant or another family's leftovers are cleared in one report.
fn summary_report_names(
    current: &BTreeMap<String, String>,
    desired: &BTreeMap<String, String>,
) -> Vec<String> {
    current
        .keys()
        .filter(|name| is_summary_token(name))
        .chain(desired.keys())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn display_topic(pane: &AgentPane) -> String {
    let topic = pane.topic.trim();
    if topic.is_empty() || is_status_line(topic) || is_help_command_row(topic) {
        return truncate_topic(&pane.session_summary);
    }
    truncate_topic(topic)
}

/// Quota window rows only: bars and the headroom they sort by, not identity.
pub(crate) fn quota_rows_present(tokens: &BTreeMap<String, String>) -> bool {
    QUOTA_WINDOW_TOKEN_NAMES
        .into_iter()
        .any(|name| tokens.contains_key(name))
        || tokens.keys().any(|name| is_summary_token(name))
}

pub(crate) fn plugin_quota_present(tokens: &BTreeMap<String, String>) -> bool {
    METADATA_TOKEN_NAMES
        .into_iter()
        .chain(OBSOLETE_METADATA_TOKEN_NAMES)
        .chain(LEGACY_METADATA_TOKEN_NAMES)
        .filter(|name| *name != "quota_topic")
        .any(|name| tokens.contains_key(name))
        || tokens.keys().any(|name| is_summary_token(name))
}

fn desired_cleared_quota(pane: &AgentPane) -> BTreeMap<String, String> {
    let mut tokens = BTreeMap::new();
    let topic = display_topic(pane);
    if !topic.is_empty() {
        tokens.insert("quota_topic".to_string(), topic);
    }
    tokens
}

fn identity_is_narrow(content_width: usize) -> bool {
    content_width > 0 && content_width < 22
}

fn apply_identity(
    tokens: &mut BTreeMap<String, String>,
    identity: &PaneIdentity,
    content_width: usize,
    role: VendorRow,
) {
    let narrow = identity_is_narrow(content_width);
    if !narrow && role == VendorRow::Head {
        apply_nested_head_identity(tokens, identity);
        return;
    }
    if !narrow && role == VendorRow::Child {
        apply_nested_child_identity(tokens, identity);
        return;
    }
    if identity.model.is_empty() {
        tokens.remove("quota_model");
        tokens.insert("quota_provider".to_string(), identity.provider.clone());
        tokens.insert(
            "quota_provider_model".to_string(),
            identity.provider.clone(),
        );
        return;
    }
    tokens.insert("quota_model".to_string(), identity.model.clone());
    if narrow {
        // Logo already says who; keep the model only and collapse a stacked
        // provider row so it does not re-introduce the prefix.
        tokens.remove("quota_provider");
        tokens.insert("quota_provider_model".to_string(), identity.model.clone());
    } else {
        tokens.insert("quota_provider".to_string(), identity.provider.clone());
        tokens.insert(
            "quota_provider_model".to_string(),
            format!("{}/{}", identity.provider, identity.model),
        );
    }
}

fn apply_nested_head_identity(tokens: &mut BTreeMap<String, String>, identity: &PaneIdentity) {
    if identity.model.is_empty() {
        tokens.remove("quota_model");
    } else {
        tokens.insert("quota_model".to_string(), identity.model.clone());
    }
    tokens.insert("quota_provider".to_string(), identity.provider.clone());
    tokens.insert(
        "quota_provider_model".to_string(),
        identity.provider.clone(),
    );
}

fn apply_nested_head_from_tokens(tokens: &mut BTreeMap<String, String>) {
    let provider = tokens
        .get("quota_provider")
        .cloned()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            tokens.get("quota_provider_model").and_then(|label| {
                label
                    .split_once('/')
                    .map(|(provider, _)| provider.to_string())
            })
        })
        .unwrap_or_default();
    let model = tokens
        .get("quota_model")
        .cloned()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            tokens.get("quota_provider_model").and_then(|label| {
                label
                    .split_once('/')
                    .map(|(_, model)| model.to_string())
                    .filter(|model| !model.is_empty())
            })
        });
    if let Some(model) = model {
        tokens.insert("quota_model".to_string(), model);
    }
    if provider.is_empty() {
        return;
    }
    tokens.insert("quota_provider".to_string(), provider.clone());
    tokens.insert("quota_provider_model".to_string(), provider);
}

fn pack_gap_enabled() -> bool {
    crate::cache::CacheStore::from_env()
        .ok()
        .and_then(|cache| cache.row_gap())
        .unwrap_or_default()
        == crate::cli::SidebarRowGap::SEPARATED
}

fn apply_pack_gap(
    desired: &mut BTreeMap<String, String>,
    role: VendorRow,
    nesting: &VendorNesting,
    pane_id: &str,
    separated: bool,
) {
    if separated && pane_takes_pack_gap(role, nesting, pane_id) {
        desired.insert(NEST_GAP_TOKEN.to_string(), NEST_GAP_VALUE.to_string());
    } else {
        desired.remove(NEST_GAP_TOKEN);
    }
}

fn pane_takes_pack_gap(role: VendorRow, nesting: &VendorNesting, pane_id: &str) -> bool {
    match role {
        VendorRow::Head => false,
        VendorRow::Child => nesting.last_children.contains(pane_id),
        VendorRow::Flat => true,
    }
}

fn strip_vendor_head_session(tokens: &mut BTreeMap<String, String>) {
    tokens.remove("quota_cache");
    tokens.remove("quota_cache_ttl");
    tokens.remove("quota_cache_state");
    for name in ACCOUNT_QUOTA_TOKEN_NAMES {
        unindent_token(tokens, name);
    }
    unindent_token(tokens, "quota_model");
}

fn strip_vendor_child_extras(tokens: &mut BTreeMap<String, String>) {
    tokens.remove("quota_cache");
    tokens.remove("quota_cache_ttl");
    tokens.remove("quota_cache_state");
    unindent_token(tokens, "quota_topic");
    for name in CONTEXT_TOKEN_NAMES {
        unindent_token(tokens, name);
    }
}

fn unindent_token(tokens: &mut BTreeMap<String, String>, name: &str) {
    let Some(value) = tokens.get(name) else {
        return;
    };
    if !value.starts_with('\u{200b}') {
        return;
    }
    let cleaned = value.trim_start_matches(['\u{200b}', ' ']).to_string();
    if cleaned.is_empty() {
        tokens.remove(name);
    } else {
        tokens.insert(name.to_string(), cleaned);
    }
}

fn apply_nested_child_identity(tokens: &mut BTreeMap<String, String>, identity: &PaneIdentity) {
    tokens.remove("quota_provider");
    tokens.remove("quota_provider_model");
    if identity.model.is_empty() {
        tokens.remove("quota_model");
        return;
    }
    tokens.insert("quota_model".to_string(), identity.model.clone());
}

fn apply_nested_child_from_tokens(tokens: &mut BTreeMap<String, String>) {
    let model = tokens
        .get("quota_model")
        .cloned()
        .filter(|model| !model.is_empty())
        .or_else(|| {
            let label = tokens.get("quota_provider_model")?;
            if let Some((_, model)) = label.split_once('/') {
                let model = model.trim();
                (!model.is_empty()).then(|| model.to_string())
            } else {
                let label = label.trim();
                (!label.is_empty()).then(|| label.to_string())
            }
        });
    tokens.remove("quota_provider");
    tokens.remove("quota_provider_model");
    if let Some(model) = model {
        tokens.insert("quota_model".to_string(), model);
    } else {
        tokens.remove("quota_model");
    }
}

fn apply_context(
    tokens: &mut BTreeMap<String, String>,
    context: &ContextUsage,
    now_unix: u64,
    row: RowStyle,
) {
    insert_context_token(
        tokens,
        &crate::presentation::sidebar_context(Some(context), row.percent, row.shape),
        Some(crate::presentation::context_severity(context, row.percent)),
        row.shape,
    );
    apply_cache(tokens, context.cache.as_ref(), now_unix);
}

fn apply_cache(tokens: &mut BTreeMap<String, String>, cache: Option<&CacheUsage>, now_unix: u64) {
    for (name, value) in [
        ("quota_cache", crate::presentation::sidebar_cache(cache)),
        (
            "quota_cache_ttl",
            crate::presentation::sidebar_cache_ttl(cache, now_unix),
        ),
        (
            "quota_cache_state",
            crate::presentation::sidebar_cache_state(cache, now_unix),
        ),
    ] {
        if value.is_empty() {
            tokens.remove(name);
        } else {
            tokens.insert(name.to_string(), value);
        }
    }
}

/// Keep the configured rows fixed. An empty TTL token collapses its row when
/// both visible fields fit inside the cache token; the next refresh can split
/// them again from the session evidence without rewriting Herdr's config.
///
/// `no cached` is not folded here: it keeps `$quota_cache_state` so the amber
/// warning colour survives. Gauges puts that token on the cache row.
pub(crate) fn strip_account_quota_tokens(tokens: &mut BTreeMap<String, String>) {
    for name in ACCOUNT_QUOTA_TOKEN_NAMES {
        tokens.remove(name);
    }
    tokens.retain(|name, _| !name.starts_with("quota_share_"));
}

fn share_token_name(name: &str) -> String {
    format!(
        "quota_share_{}",
        name.strip_prefix("quota_").unwrap_or(name)
    )
}

fn current_quota_window<'a>(
    tokens: &'a BTreeMap<String, String>,
    name: &'static str,
) -> Option<&'a String> {
    tokens
        .get(name)
        .or_else(|| tokens.get(&share_token_name(name)))
}

fn promote_shared_quota(tokens: &mut BTreeMap<String, String>) {
    for name in ACCOUNT_QUOTA_TOKEN_NAMES {
        if let Some(value) = tokens.remove(name) {
            tokens.insert(share_token_name(name), value);
        }
    }
}

fn fold_cache_row(tokens: &mut BTreeMap<String, String>, row: RowStyle) {
    use crate::cli::{SidebarField, SidebarLayout};
    if row.shape.layout != SidebarLayout::Gauges
        || !row.fields.contains(SidebarField::Cache)
        || !row.fields.contains(SidebarField::Ttl)
    {
        return;
    }
    let (Some(cache), Some(ttl)) = (tokens.get("quota_cache"), tokens.get("quota_cache_ttl"))
    else {
        return;
    };
    let joined = format!("{cache} · {ttl}");
    // These are plugin-generated numeric labels; · and ≈ each occupy one cell.
    if joined.chars().count() <= row.shape.content_width {
        tokens.insert("quota_cache".to_string(), joined);
        tokens.remove("quota_cache_ttl");
    }
}

/// True when the quota rows this pane is carrying are not the ones `values`
/// would render.
///
/// Only the window rows are comparable against a snapshot alone: publishing
/// rewrites provider, model, context and cache rows from pane-local evidence
/// this caller does not have, so including them would report drift that no
/// republish can settle.
///
/// A pane that has never been published to is not drift: waking those would
/// pull every quota-less pane into every pass. A pane that already carries
/// plugin tokens but no window row is drift once the snapshot has windows —
/// Claude/Agy statusLine only writes the mailbox, so an idle pane has no
/// other way to pick up a session that just reported quota.
pub(crate) fn quota_rows_have_drifted(
    current: &BTreeMap<String, String>,
    values: &MetadataTokens,
    shape: SidebarShape,
) -> bool {
    let desired = desired_tokens(values, "", shape);
    let current_has_window = QUOTA_WINDOW_TOKEN_NAMES
        .into_iter()
        .any(|name| current.contains_key(name))
        || current.keys().any(|name| name.starts_with("quota_share_"));
    let desired_has_window = QUOTA_WINDOW_TOKEN_NAMES
        .into_iter()
        .any(|name| desired.contains_key(name));
    // Summary mode leaves an Agy pane no window row: its icon tag is then the
    // only quota on the pane.
    let icon_drifted = current.get("quota_icon").is_some_and(|icon| {
        crate::icons::quota_tag_in(icon) != crate::icons::quota_tag(values.quota_icon_severity)
    });
    let summary_drifted = icon_drifted
        || plugin_quota_present(current)
            && !summary_tokens_match(current, &desired_summary_tokens(values));
    if !current_has_window {
        return summary_drifted || (desired_has_window && plugin_quota_present(current));
    }
    summary_drifted
        || QUOTA_WINDOW_TOKEN_NAMES
            .into_iter()
            .any(|name| current_quota_window(current, name) != desired.get(name))
}

fn metadata_matches(
    current: &BTreeMap<String, String>,
    desired: &BTreeMap<String, String>,
) -> bool {
    METADATA_TOKEN_NAMES
        .into_iter()
        .all(|name| current.get(name) == desired.get(name))
        && OBSOLETE_METADATA_TOKEN_NAMES
            .into_iter()
            .all(|name| !current.contains_key(name))
        && LEGACY_METADATA_TOKEN_NAMES
            .into_iter()
            .all(|name| !current.contains_key(name))
}

fn metadata_report_names(
    pane: &AgentPane,
    desired: &BTreeMap<String, String>,
) -> Vec<&'static str> {
    let mut names = METADATA_TOKEN_NAMES
        .into_iter()
        .filter(|name| desired.contains_key(*name) || pane.tokens.contains_key(*name))
        .collect::<Vec<_>>();
    // Icon twins must always be named so an inactive colour is cleared even
    // when `agent list` omitted the stale token from `pane.tokens`.
    for name in ICON_TOKEN_NAMES {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let cleanup_names = OBSOLETE_METADATA_TOKEN_NAMES
        .into_iter()
        .filter(|name| pane.tokens.contains_key(*name))
        .chain(
            LEGACY_METADATA_TOKEN_NAMES
                .into_iter()
                .filter(|name| pane.tokens.contains_key(*name)),
        )
        .collect::<Vec<_>>();
    if names.len() + cleanup_names.len() <= MAX_METADATA_TOKENS {
        names.extend(cleanup_names);
        return names;
    }

    // Herdr accepts at most sixteen token arguments. Reserve room for stale
    // names first so an upgraded pane can actually clear them; an unchanged
    // value is re-sent on the next bounded report instead.
    let active_capacity = MAX_METADATA_TOKENS.saturating_sub(cleanup_names.len());
    let droppable = |name: &&str| {
        // Dropping a name the pane still carries but no longer wants would
        // leave that row on screen forever, so those are never given up.
        // Icon twins are never dropped either — a stale colour is worse
        // than a briefly lagged quota digit.
        let must_clear = pane.tokens.contains_key(*name) && !desired.contains_key(*name);
        let is_icon = ICON_TOKEN_NAMES.contains(name);
        // Nested-head 5h/7d/30d live on quota_share_*; dropping them to
        // squeeze the 16-token budget hides the only visible windows.
        !must_clear
            && !is_icon
            && !ROWS_THAT_MUST_NOT_LAG.contains(name)
            && !name.starts_with("quota_share_")
    };
    // Unchanged values go first: dropping a changed one by position would
    // never deliver it, so the pane would never match and every pass would
    // write again.
    let unchanged = |name: &&str| pane.tokens.get(*name) == desired.get(*name);
    while names.len() > active_capacity {
        let Some(index) = names
            .iter()
            .position(|name| droppable(name) && unchanged(name))
            .or_else(|| names.iter().position(droppable))
        else {
            break;
        };
        names.remove(index);
    }
    names.truncate(active_capacity);
    names.extend(cleanup_names);
    names
}

fn week_style_base(quota_5h: &str, quota_context: &str) -> &'static str {
    // Empty 5h publishes week beside context (`context · 7d`) when that row
    // exists. Without context the inline token has nothing to hang on, so week
    // stays on the limits row.
    if quota_5h.trim().is_empty() && !quota_context.trim().is_empty() {
        "quota_week_inline"
    } else {
        "quota_week"
    }
}

/// Publish the context row into the one name its layout and severity choose,
/// and clear the other three.
///
/// The clear is the point: a severity change or a layout switch moves the
/// value to a different name, and a pane that kept the old one would show two
/// context rows at once.
fn insert_context_token(
    tokens: &mut BTreeMap<String, String>,
    value: &str,
    severity: Option<crate::model::Severity>,
    shape: SidebarShape,
) {
    for name in CONTEXT_TOKEN_NAMES {
        tokens.remove(name);
    }
    if value.trim().is_empty() {
        return;
    }
    tokens.insert(
        context_token_name(shape, severity).to_string(),
        value.to_string(),
    );
}

fn context_token_name(
    shape: SidebarShape,
    severity: Option<crate::model::Severity>,
) -> &'static str {
    if shape.layout != crate::cli::SidebarLayout::Gauges {
        return "quota_context";
    }
    // `Severity::for_context_remaining` never returns `Unknown`, and a caller
    // with no severity has no coloured band to claim, so both read as normal.
    match severity {
        Some(crate::model::Severity::Warning) => "quota_context_warning",
        Some(crate::model::Severity::Danger) => "quota_context_danger",
        _ => "quota_context_normal",
    }
}

fn insert_severity_token(
    tokens: &mut BTreeMap<String, String>,
    base: &str,
    value: &str,
    severity: Option<crate::model::Severity>,
) {
    if value.trim().is_empty() {
        return;
    }
    let variant = severity_variant(severity);
    tokens.insert(format!("{base}_{variant}"), value.to_string());
}

fn severity_variant(severity: Option<crate::model::Severity>) -> &'static str {
    match severity.unwrap_or(crate::model::Severity::Unknown) {
        crate::model::Severity::Normal => "normal",
        crate::model::Severity::Warning => "warning",
        crate::model::Severity::Danger => "danger",
        crate::model::Severity::Unknown => "unknown",
    }
}

fn insert_optional_token(tokens: &mut BTreeMap<String, String>, name: &str, value: &str) {
    if !value.trim().is_empty() {
        tokens.insert(name.to_string(), value.to_string());
    }
}

// `recent` rebuilds the pane's wrapped scrollback, which takes seconds and
// repaints the pane: the agent's terminal visibly scrolls, once per read.
// `visible` is the current screen only, costs microseconds, and repaints
// nothing. The prompt is on screen at the moment idle->working fires, which is
// exactly when the topic changes; later in the turn it may have scrolled off,
// and then the caller keeps the topic it already published.
fn topic_read_args(pane_id: &str) -> [&str; 7] {
    [
        "pane", "read", pane_id, "--source", "visible", "--format", "text",
    ]
}

fn read_pane_topic(executable: &std::ffi::OsStr, pane: &AgentPane) -> Option<String> {
    let output = Command::new(executable)
        .args(topic_read_args(&pane.pane_id))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    extract_topic(&text, pane.harness)
}

fn extract_topic(text: &str, harness: Harness) -> Option<String> {
    text.lines().rev().find_map(|line| {
        let cleaned_line = strip_control_chars(line);
        let line = cleaned_line.trim();
        let candidate = prompt_candidate(line, harness)?;
        if candidate.is_empty() || is_status_line(candidate) || is_help_command_row(candidate) {
            return None;
        }
        Some(truncate_topic(candidate))
    })
}

fn prompt_candidate(line: &str, harness: Harness) -> Option<&str> {
    let marker = match harness {
        Harness::Claude if line.starts_with('❯') => '❯',
        Harness::Codex if line.starts_with('›') => '›',
        Harness::Grok if line.starts_with('❯') => '❯',
        Harness::Grok | Harness::Agy if line.starts_with('>') => '>',
        _ => return None,
    };
    Some(line.trim_start_matches(marker).trim())
}

fn truncate_topic(value: &str) -> String {
    let characters: Vec<char> = value.chars().collect();
    if characters.len() <= 80 {
        return value.to_string();
    }
    let mut topic: String = characters.into_iter().take(77).collect();
    topic.push('…');
    topic
}

fn strip_control_chars(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control() || *character == '\t')
        .collect()
}

fn is_status_line(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.starts_with("accept-edits mode:")
        || lower.starts_with("context ")
        || lower.starts_with("session ")
        || lower.starts_with("auto mode")
        || lower.starts_with("shift+tab")
        || lower == "ask codex to do anything"
        || matches!(
            lower.as_str(),
            "/clear"
                | "/compact"
                | "/help"
                | "/status"
                | "/usage"
                | "/model"
                | "/config"
                | "/login"
        )
}

/// Grok Build help rows look like `/login     Log in or re-authenticate…`.
/// A real prompt after a slash command has a single space then the text
/// (`/goal 你在 ti…`).
fn is_help_command_row(value: &str) -> bool {
    let trimmed = value.trim();
    if !trimmed.starts_with('/') {
        return false;
    }
    let rest = trimmed.trim_start_matches(|character: char| !character.is_whitespace());
    rest.is_empty() || rest.starts_with("  ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{FieldSet, PercentStyle, SidebarField, SidebarLayout, SummaryFormat};
    use crate::model::{
        CacheUsage, ContextUsage, ProviderSnapshot, ResetAt, UsageWindow, WindowKind,
    };
    use serde_json::json;

    #[test]
    fn herdr_executable_does_not_depend_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let home_bin = dir.path().join("home/.local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&home_bin).unwrap();
        let write_herdr = |path: std::path::PathBuf, mode: u32| {
            std::fs::write(&path, "").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        write_herdr(home_bin.join("herdr"), 0o755);
        let home = Some(dir.path().join("home").into_os_string());
        let resolve = |configured: Option<&str>, path: Option<&std::path::Path>| {
            resolve_executable(
                configured.map(Into::into),
                path.map(|path| path.as_os_str().to_owned()),
                home.clone(),
            )
        };
        // An explicit setting is authoritative, even for a missing file.
        assert_eq!(resolve(Some("/absent/herdr"), Some(&bin)), "/absent/herdr");
        // No PATH, or a PATH without herdr: the user-local install.
        assert_eq!(resolve(None, None), home_bin.join("herdr"));
        assert_eq!(resolve(Some(""), Some(&bin)), home_bin.join("herdr"));
        // A non-executable herdr on PATH is skipped, not chosen.
        #[cfg(unix)]
        {
            let bad = dir.path().join("bad");
            std::fs::create_dir_all(&bad).unwrap();
            write_herdr(bad.join("herdr"), 0o644);
            write_herdr(bin.join("herdr"), 0o755);
            let path = std::env::join_paths([&bad, &bin]).unwrap();
            assert_eq!(
                resolve(None, Some(std::path::Path::new(&path))),
                bin.join("herdr")
            );
            // Executable by others only: still not runnable by its owner.
            write_herdr(bad.join("herdr"), 0o641);
            assert_eq!(
                resolve(None, Some(std::path::Path::new(&path))),
                bin.join("herdr")
            );
            std::fs::remove_file(bin.join("herdr")).unwrap();
            assert_eq!(resolve(None, Some(&bad)), home_bin.join("herdr"));
        }
        // PATH comes first, so a test's fake herdr is never bypassed.
        write_herdr(bin.join("herdr"), 0o755);
        assert_eq!(resolve(None, Some(&bin)), bin.join("herdr"));
        // Nothing anywhere: a bare name, so the spawn error names it.
        assert_eq!(
            resolve_executable(None, None, Some(dir.path().join("x").into())),
            "herdr"
        );
    }

    /// Fork: two same-vendor panes in one Space stay two flat panes, each
    /// with its own cache, TTL and 5h/7d/30d (`fork/README.md`).
    #[test]
    fn argon_weekly_matches_fable_visibility_headroom_stack_and_noop_comparison() {
        for (provider, model, label) in [
            (Provider::Agy, "Gemini 3.8 Flash (High)", "Arg"),
            (Provider::Agy, "Gemini 4 Argon (High)", "Arg"),
            (Provider::Claude, "Opus 5.5", "Fab"),
            (Provider::Claude, "Fable 5.1", "Fab"),
        ] {
            let snapshot = if provider == Provider::Agy {
                crate::providers::agy::parse_statusline(&json!({"model":{"display_name":model}, "quota": {
                    "gemini-5h":{"remaining_fraction":0.8,"reset_in_seconds":3600},
                    "gemini-weekly":{"remaining_fraction":0.6,"reset_in_seconds":86400},
                    "gemini-argon-wtu-weekly":{"remaining_fraction":0.08,"reset_in_seconds":7200}
                }}), 1000).unwrap()
            } else {
                crate::providers::claude_api::parse_usage(&json!({"limits":[
                    {"kind":"session","percent":20,"resets_at":"2030-01-01T00:00:00Z"}, {"kind":"weekly_all","percent":40,"resets_at":"2030-01-01T00:00:00Z"},
                    {"kind":"weekly_scoped","percent":92,"scope":{"model":{"display_name":"Fable"}},"resets_at":"2030-01-01T00:00:00Z"}
                ]}), 1000).unwrap().with_model(Some(model.into()))
            };
            for (fields, remaining) in [
                (FieldSet::all(), "008"),
                (FieldSet::parse("5h,7d").unwrap(), "060"),
            ] {
                let values = MetadataTokens::from_snapshot_for_pane_with_row(
                    &snapshot,
                    1000,
                    None,
                    RowStyle {
                        fields,
                        ..RowStyle::default()
                    },
                );
                let desired = desired_tokens(&values, "", SidebarShape::default());
                assert_eq!(
                    desired.get(HEADROOM_TOKEN).map(String::as_str),
                    Some(remaining)
                );
                assert!(values.quota_week_scoped.starts_with(label));
                assert_eq!(
                    values.quota_week_scoped_severity,
                    Some(crate::model::Severity::Danger)
                );
                assert!(metadata_matches(&desired, &desired));
                let mut changed = desired.clone();
                changed.insert("quota_week_scoped_danger".into(), "changed".into());
                assert!(!metadata_matches(&changed, &desired));
                let pane = AgentPane {
                    pane_id: "w1:p1".into(),
                    workspace_id: "w1".into(),
                    cwd: String::new(),
                    title: String::new(),
                    harness: if provider == Provider::Agy {
                        Harness::Agy
                    } else {
                        Harness::Claude
                    },
                    session: None,
                    session_summary: String::new(),
                    agy_conversation: None,
                    topic: String::new(),
                    tokens: desired,
                    status: AgentStatus::Idle,
                    focused: false,
                };
                let panes = [pane];
                let nesting = vendor_nesting(&panes, &panes, &[]);
                assert_eq!(nesting.stack["w1:p1"], format!("{remaining}990{remaining}"));
            }
            let expired = MetadataTokens::from_snapshot(&snapshot, 1_893_456_001);
            assert!(expired.quota_week_scoped.contains("--"));
            assert_eq!(expired.quota_week_scoped_severity, None);
            assert_eq!(expired.quota_headroom, None);
        }
    }

    #[test]
    fn fork_never_nests_a_vendor() {
        for harness in crate::cli::AgentSelection::SUPPORTED {
            assert!(!shares_login_quota(harness), "{harness:?}");
        }
    }

    fn lines_claude() -> MetadataTokens {
        let snapshot = ProviderSnapshot::new(
            Provider::Claude,
            [
                WindowKind::FiveHour,
                WindowKind::Weekly,
                WindowKind::WeeklyScoped,
            ]
            .into_iter()
            .map(|kind| {
                UsageWindow::new(kind, 24.0, Some(ResetAt::from_unix_seconds(180_000)))
                    .unwrap()
                    .with_source_window("Fab", None)
            })
            .collect(),
            0,
        );
        MetadataTokens::from_snapshot_for_pane_with_row(
            &snapshot,
            0,
            None,
            RowStyle {
                percent: PercentStyle::Used,
                fields: FieldSet::all(),
                summary: SummaryFormat::Lines,
                ..RowStyle::default()
            },
        )
    }

    fn claude_summary(used_5h: f64) -> MetadataTokens {
        let snapshot = ProviderSnapshot::new(
            Provider::Claude,
            vec![
                UsageWindow::new(
                    WindowKind::FiveHour,
                    used_5h,
                    Some(ResetAt::from_unix_seconds(3_600)),
                )
                .unwrap(),
                UsageWindow::new(
                    WindowKind::Weekly,
                    24.0,
                    Some(ResetAt::from_unix_seconds(180_000)),
                )
                .unwrap(),
            ],
            0,
        );
        MetadataTokens::from_snapshot_for_pane_with_row(
            &snapshot,
            0,
            None,
            RowStyle {
                percent: PercentStyle::Used,
                fields: FieldSet::all(),
                summary: SummaryFormat::Compact,
                ..RowStyle::default()
            },
        )
    }

    /// `wide` publishes the icon with the full blank reserve (so WezTerm can
    /// draw the mark full size) but no lines-style gap token.
    #[test]
    fn a_wide_row_publishes_the_reserved_icon_and_no_gap() {
        let wide = |summary| {
            let mut values = claude_summary(0.0);
            let account = values.account.as_mut().unwrap();
            account.roomy_icon = summary == SummaryFormat::Wide;
            desired_summary_tokens(&values)
        };
        let icon = crate::icons::for_harness(Harness::Claude);
        let desired = wide(SummaryFormat::Wide);
        assert_eq!(
            desired.get("quota_acct_cl_icon"),
            Some(&format!("{icon}{}", crate::icons::SIDEBAR_RESERVE))
        );
        assert!(!desired.contains_key("quota_acct_cl_gap"));
        assert_eq!(
            wide(SummaryFormat::Compact).get("quota_acct_cl_icon"),
            Some(&format!("{icon}\u{2800}"))
        );
    }

    /// With a Hermes badge after it, a `wide` mark keeps one blank cell instead
    /// of two; without a badge, and in `lines`, the full reserve stays.
    #[test]
    fn a_wide_row_with_a_hermes_badge_tightens_the_icon_reserve_by_one_cell() {
        let icon = crate::icons::for_harness(Harness::Claude);
        let icon_value = |roomy: bool, gap: bool, badge: Option<&str>| {
            let mut values = claude_summary(0.0);
            let account = values.account.as_mut().unwrap();
            account.roomy_icon = roomy;
            account.gap = gap;
            account.hermes_badge = badge.map(str::to_string);
            desired_summary_tokens(&values)["quota_acct_cl_icon"].clone()
        };
        let reserve = crate::icons::SIDEBAR_RESERVE;
        assert_eq!(
            icon_value(true, false, Some("Ⓗ 3")),
            format!("{icon} \u{2800}")
        );
        assert_eq!(icon_value(true, false, None), format!("{icon}{reserve}"));
        assert_eq!(
            icon_value(false, true, Some("Ⓗ 3")),
            format!("{icon}{reserve}")
        );
    }

    /// R6 names, one severity variant per window, every key and value inside
    /// Herdr's limits; the agent-row report keeps headroom but no window.
    #[test]
    fn summary_tokens_carry_the_family_row_under_their_own_names() {
        let desired = desired_summary_tokens(&claude_summary(0.0));
        let mark = format!("{}\u{2800}", crate::icons::for_harness(Harness::Claude));
        let expected = [
            ("quota_acct_cl_icon", mark.as_str()),
            ("quota_acct_cl_reset", "2d2h"),
            ("quota_acct_cl_w1_normal", "5h▱▱▱  0%"),
            ("quota_acct_cl_w2_normal", "7d▰▱▱ 24%"),
            ("quota_acct_title", "quota"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()));
        assert_eq!(desired, BTreeMap::from(expected));
        for (name, value) in &desired {
            assert!(
                name.starts_with(SUMMARY_TOKEN_PREFIX) && name.len() <= 32,
                "{name}"
            );
            assert!(value.chars().count() <= 80, "{name}={value}");
        }
        let rows = desired_tokens(&claude_summary(0.0), "", SidebarShape::default());
        assert!(
            rows.keys()
                .all(|name| !["quota_5h", "quota_week", "quota_month"]
                    .iter()
                    .any(|base| name.starts_with(base))),
            "{rows:?}"
        );
        assert_eq!(rows.get(HEADROOM_TOKEN).map(String::as_str), Some("076"));
    }

    /// No-op guard: equal summaries are not rewritten, main-source names do not
    /// count, a moved variant clears the old one, and off clears leftovers.
    #[test]
    fn the_summary_report_is_sent_only_when_its_own_names_differ() {
        let mut current = desired_summary_tokens(&claude_summary(0.0));
        current.insert("quota_provider".to_string(), "Claude".to_string());
        assert!(summary_tokens_match(
            &current,
            &desired_summary_tokens(&claude_summary(0.0))
        ));

        let spent = desired_summary_tokens(&claude_summary(90.0));
        assert!(!summary_tokens_match(&current, &spent));
        let names = summary_report_names(&current, &spent);
        assert!(
            names.contains(&"quota_acct_cl_w1_normal".to_string()),
            "{names:?}"
        );
        assert!(
            names.contains(&"quota_acct_cl_w1_danger".to_string()),
            "{names:?}"
        );
        assert!(!names.contains(&"quota_provider".to_string()), "{names:?}");

        let off = desired_summary_tokens(&MetadataTokens::unavailable(Provider::Claude, "x"));
        assert!(off.is_empty());
        assert!(!summary_tokens_match(&current, &off));
        current.remove("quota_provider");
        assert!(quota_rows_present(&current) && plugin_quota_present(&current));
    }

    /// Summary mode keeps both reports inside Herdr's caps: the agent-row
    /// report only loses names, the summary report holds at most one family
    /// plus whatever another family left behind, and the pane stays under 32.
    #[test]
    fn summary_mode_stays_within_herdrs_report_and_pane_caps() {
        for provider in [
            Provider::Codex,
            Provider::Grok,
            Provider::Claude,
            Provider::Agy,
            Provider::OpenCodeGo,
            Provider::Cursor,
        ] {
            for format in [SummaryFormat::Compact, SummaryFormat::Lines] {
                let snapshot = ProviderSnapshot::new(
                    provider,
                    vec![
                        UsageWindow::new(
                            WindowKind::FiveHour,
                            85.0,
                            Some(ResetAt::from_unix_seconds(9_000)),
                        )
                        .unwrap(),
                        UsageWindow::new(
                            WindowKind::Weekly,
                            42.0,
                            Some(ResetAt::from_unix_seconds(600_000)),
                        )
                        .unwrap(),
                        UsageWindow::new(
                            WindowKind::Monthly,
                            10.0,
                            Some(ResetAt::from_unix_seconds(2_000_000)),
                        )
                        .unwrap(),
                    ],
                    0,
                )
                .with_model(Some("A Very Long Model Name".to_string()));
                let row = |summary| RowStyle {
                    fields: FieldSet::all(),
                    summary,
                    ..RowStyle::default()
                };
                let render = |summary| {
                    MetadataTokens::from_snapshot_for_pane_with_row(
                        &snapshot,
                        0,
                        None,
                        row(summary),
                    )
                };
                let off = desired_tokens(
                    &render(SummaryFormat::Off),
                    "topic",
                    SidebarShape::default(),
                );
                let on_values = render(format);
                let on = desired_tokens(&on_values, "topic", SidebarShape::default());
                assert!(
                    on.keys().all(|name| off.contains_key(name)),
                    "{provider:?} {format:?}: {on:?}"
                );
                let summary = desired_summary_tokens(&on_values);
                let leftover = desired_summary_tokens(&claude_summary(90.0));
                assert!(
                    summary_report_names(&leftover, &summary).len() <= MAX_METADATA_TOKENS,
                    "{provider:?}"
                );
                // + group, gap, icon from `apply_group_and_icon`; 2 keys left for the user's own hooks.
                assert!(on.len() + 3 + summary.len() <= 30, "{provider:?}");
            }
        }
    }

    #[test]
    fn lines_mode_publishes_a_gap_and_no_reset_and_compact_publishes_no_gap() {
        let lines = lines_claude();
        let tokens = desired_summary_tokens(&lines);
        let names: Vec<&str> = tokens.keys().map(String::as_str).collect();
        assert_eq!(tokens["quota_acct_cl_gap"], "\u{2800}");
        assert!(!names.contains(&"quota_acct_cl_reset"), "{names:?}");
        assert!(names.contains(&SUMMARY_TITLE_TOKEN));
        assert!(names.contains(&"quota_acct_cl_icon"));
        for slot in 1..=3 {
            let prefix = format!("quota_acct_cl_w{slot}_");
            assert_eq!(
                names.iter().filter(|n| n.starts_with(&prefix)).count(),
                1,
                "{names:?}"
            );
        }
        assert!(!desired_summary_tokens(&claude_summary(0.0)).contains_key("quota_acct_cl_gap"));
    }

    /// A lines block publishes the Hermes badge in the icon column under the
    /// mark, one blank line below it at every icon size today: on line 3
    /// (`_hermes_l3`), with a U+2800 on line 2 (`_hermes_l2`) when the block
    /// has no second window to draw that line. Every other value, the gap
    /// row included, is the unbadged one. A one-row format ends its row with
    /// `_hermes`. One session is the bare mark.
    #[test]
    fn the_hermes_badge_is_published_under_the_mark_in_lines_mode() {
        let hermes = crate::icons::for_harness(Harness::Hermes);
        let style = |summary| RowStyle {
            percent: PercentStyle::Used,
            fields: FieldSet::all(),
            summary,
            ..RowStyle::default()
        };
        let weekly = UsageWindow::new(
            WindowKind::Weekly,
            8.0,
            Some(ResetAt::from_unix_seconds(500_000)),
        )
        .unwrap();
        let five = UsageWindow::new(
            WindowKind::FiveHour,
            4.0,
            Some(ResetAt::from_unix_seconds(60)),
        )
        .unwrap();
        let tokens = |windows: Vec<UsageWindow>, summary, sessions| {
            let snapshot = ProviderSnapshot::new(Provider::Codex, windows, 0);
            let plain = desired_summary_tokens(&MetadataTokens::from_snapshot_for_pane_with_row(
                &snapshot,
                0,
                None,
                style(summary),
            ));
            let account =
                crate::presentation::hermes_badged_account(&snapshot, 0, style(summary), sessions);
            let badged = desired_summary_tokens(&MetadataTokens {
                account,
                ..MetadataTokens::from_snapshot(&snapshot, 0)
            });
            (plain, badged)
        };

        let without_badge = |badged: &BTreeMap<String, String>| -> BTreeMap<String, String> {
            badged
                .iter()
                .filter(|(name, _)| !name.contains("_hermes"))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        };
        let (plain, badged) = tokens(vec![five.clone(), weekly.clone()], SummaryFormat::Lines, 1);
        assert_eq!(
            badged["quota_acct_cx_hermes_l3"],
            format!("{hermes}  \u{2800}")
        );
        let hermes_names: Vec<&String> = badged
            .keys()
            .filter(|name| name.contains("_hermes"))
            .collect();
        assert_eq!(hermes_names, ["quota_acct_cx_hermes_l3"]);
        assert_eq!(without_badge(&badged), plain);
        assert_eq!(badged["quota_acct_cx_gap"], "\u{2800}");

        let (plain, badged) = tokens(vec![weekly.clone()], SummaryFormat::Lines, 3);
        assert_eq!(badged["quota_acct_cx_hermes_l2"], "\u{2800}");
        assert_eq!(
            badged["quota_acct_cx_hermes_l3"],
            format!("{hermes} 3\u{2800}")
        );
        assert!(!badged.contains_key("quota_acct_cx_hermes"));
        assert!(!badged.contains_key("quota_acct_cx_hermes_gap"));
        assert_eq!(badged["quota_acct_cx_gap"], "\u{2800}");
        assert_eq!(without_badge(&badged), plain);

        let (plain, badged) = tokens(vec![five, weekly], SummaryFormat::Compact, 12);
        assert_eq!(badged["quota_acct_cx_hermes"], format!("{hermes} 9+"));
        assert_eq!(
            badged
                .keys()
                .filter(|name| name.contains("_hermes"))
                .count(),
            1
        );
        assert_eq!(
            badged["quota_acct_cx_w2_normal"],
            plain["quota_acct_cx_w2_normal"]
        );
    }

    #[test]
    fn lines_mode_icon_carries_the_blank_reserve_and_one_row_formats_end_in_one_blank() {
        let mark = crate::icons::for_harness(Harness::Claude);
        let lines = desired_summary_tokens(&lines_claude());
        assert_eq!(lines["quota_acct_cl_icon"], format!("{mark}  \u{2800}"));
        assert_eq!(
            lines["quota_acct_cl_icon"],
            crate::icons::sidebar_mark(Harness::Claude)
        );
        let compact = desired_summary_tokens(&claude_summary(90.0));
        assert_eq!(compact["quota_acct_cl_icon"], format!("{mark}\u{2800}"));
    }

    #[test]
    fn lines_mode_with_one_window_publishes_one_line_and_a_gap_that_clears_on_switch() {
        let snapshot = ProviderSnapshot::new(
            Provider::Codex,
            vec![UsageWindow::new(
                WindowKind::Weekly,
                24.0,
                Some(ResetAt::from_unix_seconds(180_000)),
            )
            .unwrap()],
            0,
        );
        let render = |summary| {
            MetadataTokens::from_snapshot_for_pane_with_row(
                &snapshot,
                0,
                None,
                RowStyle {
                    percent: PercentStyle::Used,
                    fields: FieldSet::all(),
                    summary,
                    ..RowStyle::default()
                },
            )
        };
        let lines = desired_summary_tokens(&render(SummaryFormat::Lines));
        let names: Vec<&str> = lines.keys().map(String::as_str).collect();
        assert_eq!(names.len(), 4, "{names:?}");
        assert!(names.contains(&SUMMARY_TITLE_TOKEN), "{names:?}");
        assert!(names.contains(&"quota_acct_cx_icon"), "{names:?}");
        assert!(names.contains(&"quota_acct_cx_gap"), "{names:?}");
        assert_eq!(
            names
                .iter()
                .filter(|n| n.starts_with("quota_acct_cx_w1_"))
                .count(),
            1,
            "{names:?}"
        );

        let claude_lines = desired_summary_tokens(&lines_claude());
        let compact = desired_summary_tokens(&claude_summary(90.0));
        assert!(compact.keys().all(|name| !name.ends_with("_gap")));
        assert!(summary_report_names(&claude_lines, &compact)
            .iter()
            .any(|name| name == "quota_acct_cl_gap"));
    }

    #[test]
    fn lines_mode_stays_within_the_report_and_pane_caps_when_switching() {
        let lines = desired_summary_tokens(&lines_claude());
        let compact = desired_summary_tokens(&claude_summary(90.0));
        for (from, to) in [(&compact, &lines), (&lines, &compact), (&lines, &lines)] {
            assert!(summary_report_names(from, to).len() <= MAX_METADATA_TOKENS);
        }
        let main = desired_tokens(&lines_claude(), "topic", SidebarShape::default());
        assert!(main.len() + 3 + lines.len() <= 30);
        assert!(lines.len() <= 6);
    }

    #[test]
    fn workspace_list_reads_tokens_and_treats_an_absent_map_as_empty() {
        let value = serde_json::json!({"result":{"workspaces":[
            {"workspace_id":"w1","label":"api","focused":true,
             "tokens":{"quota_acct_title":"quota","other":"x"}},
            {"workspace_id":"w2","label":"web","focused":false}
        ]}});
        let mut workspaces = Vec::new();
        collect_workspaces(&value, &mut workspaces);
        assert_eq!(workspaces.len(), 2);
        assert_eq!(workspaces[0].id, "w1");
        assert_eq!(workspaces[0].label.as_deref(), Some("api"));
        assert_eq!(workspaces[0].tokens.len(), 2);
        assert!(workspaces[1].tokens.is_empty());
    }

    #[test]
    fn workspace_reports_clear_first_resend_every_name_and_fit_sixteen_names() {
        let desired = (0..30)
            .map(|index| (format!("quota_acct_x{index:02}"), "v".to_string()))
            .collect::<BTreeMap<_, _>>();
        let mut current = desired.clone();
        current.insert("quota_acct_x00".into(), "old".into());
        current.insert("quota_acct_gone".into(), "old".into());
        current.insert("unrelated".into(), "kept".into());
        assert!(!summary_tokens_match(&current, &desired));
        let chunks = workspace_report_chunks(&current, &desired);
        assert_eq!(
            chunks,
            vec![
                std::iter::once("quota_acct_gone".to_string())
                    .chain((0..15).map(|index| format!("quota_acct_x{index:02}")))
                    .collect::<Vec<_>>(),
                (15..30)
                    .map(|index| format!("quota_acct_x{index:02}"))
                    .collect::<Vec<_>>(),
            ]
        );
        // The clear leads, and every desired name is re-sent, changed or not.
        let names = chunks.concat();
        assert_eq!(names.len(), 31);
        assert!(desired.keys().all(|name| names.contains(name)));

        let empty = BTreeMap::new();
        let chunks = workspace_report_chunks(&empty, &desired);
        assert_eq!(chunks.len(), 2);
        assert!(chunks
            .iter()
            .all(|chunk| chunk.len() <= MAX_METADATA_TOKENS));

        // `off`: every summary name is cleared, nothing else is touched.
        let chunks = workspace_report_chunks(&current, &empty);
        let names = chunks.concat();
        assert_eq!(names.len(), 31);
        assert!(names
            .iter()
            .all(|name| is_summary_token(name) && !empty.contains_key(name)));
        assert!(chunks
            .iter()
            .all(|chunk| chunk.len() <= MAX_METADATA_TOKENS));

        let matching = desired.clone();
        assert!(summary_tokens_match(&matching, &desired));
        assert!(workspace_report_chunks(&matching, &desired).is_empty());
    }

    /// An idle sibling wakes when only its footer row is stale, and a pane
    /// never published to still does not count as drift.
    #[test]
    fn a_summary_only_change_counts_as_drift() {
        let published = claude_summary(0.0);
        let mut current = desired_tokens(&published, "", SidebarShape::default());
        current.extend(desired_summary_tokens(&published));
        assert!(!quota_rows_have_drifted(
            &current,
            &published,
            SidebarShape::default()
        ));
        let moved = claude_summary(10.0); // 7d stays the tightest: same headroom
        assert_eq!(
            desired_tokens(&moved, "", SidebarShape::default()).get(HEADROOM_TOKEN),
            current.get(HEADROOM_TOKEN)
        );
        assert!(quota_rows_have_drifted(
            &current,
            &moved,
            SidebarShape::default()
        ));
        assert!(!quota_rows_have_drifted(
            &BTreeMap::new(),
            &moved,
            SidebarShape::default()
        ));
    }

    #[test]
    fn codex_resume_session_id_accepts_exact_uuid_with_supported_flags() {
        let id = "019f6908-3bc1-7c83-98df-d8ea91694d2c";
        for argv in [
            vec!["codex", "resume", id],
            vec![
                "/opt/homebrew/bin/codex",
                "--model",
                "gpt-5.6-codex",
                "resume",
                "--all",
                id,
            ],
            vec!["codex", "resume", "--include-non-interactive", id],
            vec!["codex", "resume", "--model", "gpt-5.6-codex", id],
            vec!["codex", "--model=gpt-5.6-codex", "resume", id],
        ] {
            assert_eq!(
                codex_resume_session_id(&json!({"argv": argv})).as_deref(),
                Some(id)
            );
        }
    }

    #[test]
    fn codex_resume_session_id_fails_closed_without_an_exact_uuid_target() {
        let id = "019f6908-3bc1-7c83-98df-d8ea91694d2c";
        for argv in [
            vec!["codex", "resume", "--last"],
            vec!["codex", "resume", "named-session"],
            vec!["codex", "resume", "not-a-uuid"],
            vec!["codex", "resume", "--future-option", id],
        ] {
            assert_eq!(codex_resume_session_id(&json!({"argv": argv})), None);
        }
    }

    #[test]
    fn muse_sessions_fill_only_session_less_muse_panes() {
        let pane = |id: &str, harness: Harness, session: Option<&str>| AgentPane {
            pane_id: id.to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness,
            session: session.map(|value| AgentSession {
                kind: Some("id".to_string()),
                value: value.to_string(),
            }),
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::new(),
            status: AgentStatus::Idle,
            focused: false,
        };
        let mut panes = vec![
            pane("w1:p1", Harness::Muse, None),
            pane("w1:p2", Harness::Muse, Some("herdr-session")),
            pane("w1:p3", Harness::Claude, None),
        ];
        let mut asked = Vec::new();
        attach_muse_sessions_with(&mut panes, |pane_ids| {
            asked = pane_ids.to_vec();
            ["w1:p1", "w1:p2", "w1:p3"]
                .into_iter()
                .map(|id| (id.to_string(), format!("lock-{id}")))
                .collect()
        });
        assert_eq!(asked, vec!["w1:p1".to_string()]);
        assert_eq!(
            panes[0].session.as_ref().and_then(AgentSession::id),
            Some("lock-w1:p1")
        );
        assert_eq!(
            panes[1].session.as_ref().and_then(AgentSession::id),
            Some("herdr-session")
        );
        assert_eq!(panes[2].session, None);

        let mut without_muse = vec![pane("w1:p3", Harness::Claude, None)];
        attach_muse_sessions_with(&mut without_muse, |_| {
            panic!("a pane list without a session-less Muse pane never resolves")
        });
    }

    /// Herdr orders an Agent view by the token's own value, so the padding is
    /// the whole contract: `007` must sort before `042`, and `100` last.
    #[test]
    fn the_headroom_token_is_padded_so_its_text_order_is_its_numeric_order() {
        let token = |headroom: Option<u8>| {
            let mut values = MetadataTokens::unavailable(Provider::Claude, "test");
            values.quota_headroom = headroom;
            desired_tokens(&values, "", SidebarShape::default())
                .get(HEADROOM_TOKEN)
                .cloned()
        };
        assert_eq!(token(Some(7)).as_deref(), Some("007"));
        assert_eq!(token(Some(42)).as_deref(), Some("042"));
        assert_eq!(token(Some(100)).as_deref(), Some("100"));
        assert_eq!(token(None), None);

        let mut sorted = ["100", "007", "042", "000"];
        sorted.sort_unstable();
        assert_eq!(sorted, ["000", "007", "042", "100"]);
    }

    /// The comparison set and the report set are the same list, so a token
    /// that is published but not listed silently stops being compared and
    /// every refresh becomes a write.
    #[test]
    fn the_headroom_token_is_listed_among_the_names_that_are_compared() {
        assert!(METADATA_TOKEN_NAMES.contains(&HEADROOM_TOKEN));
        assert!(!OBSOLETE_METADATA_TOKEN_NAMES.contains(&HEADROOM_TOKEN));
        assert!(METADATA_TOKEN_NAMES.contains(&STACK_TOKEN));
        assert!(METADATA_TOKEN_NAMES.contains(&NEST_GAP_TOKEN));
        assert!(ROWS_THAT_MUST_NOT_LAG.contains(&STACK_TOKEN));
        assert!(ROWS_THAT_MUST_NOT_LAG.contains(&NEST_GAP_TOKEN));
        assert!(
            !NEST_GAP_VALUE.trim().is_empty(),
            "Herdr trims whitespace-only tokens; NBSP would collapse the blank row"
        );
    }

    #[test]
    fn a_nested_head_does_not_insert_a_blank_after_quota() {
        let pane = AgentPane {
            pane_id: "w5:pA".to_string(),
            workspace_id: "w5".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Grok,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::new(),
            status: AgentStatus::Idle,
            focused: false,
        };
        let mut desired = BTreeMap::new();
        apply_group_and_icon(
            &mut desired,
            &pane,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            VendorRow::Head,
            None,
        );
        assert!(!desired.contains_key(NEST_GAP_TOKEN));
    }

    #[test]
    #[ignore = "fork: vendor nesting is off (shares_login_quota)"]
    fn same_space_vendor_children_stack_after_the_head() {
        let focused = AgentPane {
            pane_id: "w5:pA".to_string(),
            workspace_id: "w5".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Grok,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::from([(HEADROOM_TOKEN.to_string(), "046".to_string())]),
            status: AgentStatus::Idle,
            focused: true,
        };
        let mut extra = AgentPane {
            pane_id: "w5:pD".to_string(),
            workspace_id: "w5".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Grok,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::from([(HEADROOM_TOKEN.to_string(), "046".to_string())]),
            status: AgentStatus::Idle,
            focused: false,
        };
        extra.focused = true;
        extra.status = AgentStatus::Working;
        let inventory = vec![focused.clone(), extra.clone()];
        let nesting = vendor_nesting(&inventory, &inventory, &[]);
        assert!(nesting.children.contains("w5:pD"));
        assert!(nesting.heads.contains("w5:pA"));
        assert!(
            !nesting.heads.contains("w5:pD"),
            "focus must not steal the shared vendor header"
        );
        assert!(!nesting.children.contains("w5:pA"));
        let head = nesting.stack.get("w5:pA").expect("head");
        let child = nesting.stack.get("w5:pD").expect("child");
        assert!(head < child, "{head} should sort before {child}");
        assert_eq!(&head[..5], &child[..5], "same vendor group prefix");
        assert_eq!(
            nesting.header_icon.get("w5:pA").copied(),
            Some(AgentStatus::Working)
        );
        assert_eq!(
            nesting.last_children.iter().collect::<Vec<_>>(),
            vec!["w5:pD"]
        );
        let mut head_tokens = BTreeMap::new();
        apply_pack_gap(&mut head_tokens, VendorRow::Head, &nesting, "w5:pA", true);
        assert!(!head_tokens.contains_key(NEST_GAP_TOKEN));
        let mut child_tokens = BTreeMap::new();
        apply_pack_gap(&mut child_tokens, VendorRow::Child, &nesting, "w5:pD", true);
        assert_eq!(
            child_tokens.get(NEST_GAP_TOKEN).map(String::as_str),
            Some(NEST_GAP_VALUE)
        );
        let mut flushed = BTreeMap::new();
        apply_pack_gap(&mut flushed, VendorRow::Child, &nesting, "w5:pD", false);
        assert!(!flushed.contains_key(NEST_GAP_TOKEN));
    }

    #[test]
    fn claude_panes_in_one_space_do_not_nest() {
        let panes = vec![
            AgentPane {
                pane_id: "w1:p1".to_string(),
                workspace_id: "w1".to_string(),
                cwd: String::new(),
                title: String::new(),
                harness: Harness::Claude,
                session: None,
                session_summary: String::new(),
                agy_conversation: None,
                topic: String::new(),
                tokens: BTreeMap::new(),
                status: AgentStatus::Idle,
                focused: false,
            },
            AgentPane {
                pane_id: "w1:p2".to_string(),
                workspace_id: "w1".to_string(),
                cwd: String::new(),
                title: String::new(),
                harness: Harness::Claude,
                session: None,
                session_summary: String::new(),
                agy_conversation: None,
                topic: String::new(),
                tokens: BTreeMap::new(),
                status: AgentStatus::Idle,
                focused: false,
            },
        ];
        let nesting = vendor_nesting(&panes, &panes, &[]);
        assert!(nesting.heads.is_empty(), "{:?}", nesting.heads);
        assert!(nesting.children.is_empty(), "{:?}", nesting.children);
    }

    #[test]
    #[ignore = "fork: vendor nesting is off (shares_login_quota)"]
    fn a_shared_vendor_header_stays_idle_when_a_session_completes() {
        let head = AgentPane {
            pane_id: "w5:pA".to_string(),
            workspace_id: "w5".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Grok,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::new(),
            status: AgentStatus::Done,
            focused: false,
        };
        let extra = AgentPane {
            pane_id: "w5:pD".to_string(),
            workspace_id: "w5".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Grok,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::new(),
            status: AgentStatus::Idle,
            focused: false,
        };
        let inventory = vec![head.clone(), extra];
        let nesting = vendor_nesting(&inventory, &inventory, &[]);
        assert_eq!(
            nesting.header_icon.get("w5:pA").copied(),
            Some(AgentStatus::Idle)
        );
    }

    #[test]
    fn codex_vendor_child_keeps_its_identity_and_context_without_account_quota() {
        let pane = AgentPane {
            pane_id: "w5:pD".to_string(),
            workspace_id: "w5".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Codex,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::new(),
            status: AgentStatus::Idle,
            focused: false,
        };
        let mut desired = BTreeMap::from([
            ("quota_provider".to_string(), "Codex".to_string()),
            (
                "quota_provider_model".to_string(),
                "Codex/gpt-5.6-codex".to_string(),
            ),
            ("quota_model".to_string(), "gpt-5.6-codex".to_string()),
            ("quota_topic".to_string(), "child work".to_string()),
            ("quota_context_normal".to_string(), "cx 42%".to_string()),
            ("quota_5h_normal".to_string(), "5h 80%".to_string()),
            ("quota_week_normal".to_string(), "7d 70%".to_string()),
            ("quota_month_normal".to_string(), "30d 60%".to_string()),
        ]);

        // This mirrors the Codex-child remap in publish_pane_tokens_inner:
        // head semantics for identity, child semantics for account quota, and
        // flat semantics for the icon.
        apply_identity(
            &mut desired,
            &PaneIdentity {
                provider: "Codex".to_string(),
                model: "gpt-5.6-codex".to_string(),
            },
            30,
            VendorRow::Head,
        );
        strip_account_quota_tokens(&mut desired);
        strip_vendor_child_extras(&mut desired);
        let heads = BTreeMap::from([("w5".to_string(), "w5:p1".to_string())]);
        apply_group_and_icon(
            &mut desired,
            &pane,
            &heads,
            &BTreeMap::new(),
            &BTreeMap::new(),
            VendorRow::Flat,
            None,
        );

        assert!(desired.contains_key("quota_icon"), "{desired:?}");
        assert_eq!(
            desired.get("quota_provider").map(String::as_str),
            Some("Codex")
        );
        assert_eq!(
            desired.get("quota_provider_model").map(String::as_str),
            Some("Codex")
        );
        assert_eq!(
            desired.get("quota_model").map(String::as_str),
            Some("gpt-5.6-codex")
        );
        assert_eq!(
            desired.get("quota_context_normal").map(String::as_str),
            Some("cx 42%")
        );
        assert_eq!(
            desired.get("quota_topic").map(String::as_str),
            Some("child work")
        );
        for name in ACCOUNT_QUOTA_TOKEN_NAMES {
            assert!(!desired.contains_key(name), "{name}: {desired:?}");
        }
        assert!(
            desired.keys().all(|name| !name.starts_with("quota_share_")),
            "{desired:?}"
        );
    }

    #[test]
    fn flat_gauges_keep_model_when_provider_field_is_hidden() {
        let model = ("quota_model".to_string(), "Opus 5.5".to_string());
        let row = RowStyle {
            percent: PercentStyle::Remaining,
            shape: SidebarShape::new(SidebarLayout::Gauges, 36),
            fields: FieldSet::all().toggled(SidebarField::Provider),
            ..RowStyle::default()
        };
        let mut desired = BTreeMap::from([model.clone()]);
        strip_flat_gauge_model_if_unused(&mut desired, row, VendorRow::Flat);
        assert_eq!(
            desired.get("quota_model").map(String::as_str),
            Some("Opus 5.5")
        );

        let mut default_fields = BTreeMap::from([model]);
        strip_flat_gauge_model_if_unused(
            &mut default_fields,
            RowStyle {
                fields: FieldSet::all(),
                ..row
            },
            VendorRow::Flat,
        );
        assert!(
            !default_fields.contains_key("quota_model"),
            "packed provider/model identity should still omit the redundant token"
        );
    }

    #[test]
    fn wide_vendor_child_omits_provider_and_indents_model() {
        let mut tokens = BTreeMap::new();
        apply_identity(
            &mut tokens,
            &PaneIdentity {
                provider: "Grok".to_string(),
                model: "grok-4.6".to_string(),
            },
            30,
            VendorRow::Child,
        );
        assert!(!tokens.contains_key("quota_provider"));
        assert!(!tokens.contains_key("quota_provider_model"));
        assert_eq!(
            tokens.get("quota_model").map(String::as_str),
            Some("grok-4.6")
        );
        let pane = AgentPane {
            pane_id: "w5:pD".to_string(),
            workspace_id: "w5".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Grok,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::new(),
            status: AgentStatus::Idle,
            focused: false,
        };
        let heads = BTreeMap::from([("w5".to_string(), "w5:p1".to_string())]);
        let mut desired = tokens.clone();
        apply_group_and_icon(
            &mut desired,
            &pane,
            &heads,
            &BTreeMap::new(),
            &BTreeMap::new(),
            VendorRow::Child,
            None,
        );
        assert!(
            !desired.contains_key("quota_icon")
                && !desired.contains_key("quota_icon_working")
                && !desired.contains_key("quota_icon_done"),
            "child rows have no brand icon: {desired:?}"
        );
        assert_eq!(
            desired.get("quota_model").map(String::as_str),
            Some("grok-4.6"),
            "fork: no member indent on a child model: {desired:?}"
        );
        assert!(!desired.contains_key("quota_provider_model"));
    }

    #[test]
    fn wide_vendor_head_keeps_provider_and_quota_only() {
        let mut tokens = BTreeMap::from([
            ("quota_provider".to_string(), "Grok".to_string()),
            (
                "quota_provider_model".to_string(),
                "Grok/grok-4.6".to_string(),
            ),
            ("quota_model".to_string(), "grok-4.6".to_string()),
            ("quota_topic".to_string(), "hello".to_string()),
            ("quota_context_normal".to_string(), "cx 10%".to_string()),
            ("quota_week_normal".to_string(), "7d 46%".to_string()),
        ]);
        apply_identity(
            &mut tokens,
            &PaneIdentity {
                provider: "Grok".to_string(),
                model: "grok-4.6".to_string(),
            },
            30,
            VendorRow::Head,
        );
        strip_vendor_head_session(&mut tokens);
        assert_eq!(
            tokens.get("quota_provider_model").map(String::as_str),
            Some("Grok")
        );
        assert_eq!(
            tokens.get("quota_model").map(String::as_str),
            Some("grok-4.6")
        );
        assert_eq!(tokens.get("quota_topic").map(String::as_str), Some("hello"));
        assert_eq!(
            tokens.get("quota_context_normal").map(String::as_str),
            Some("cx 10%")
        );
        assert_eq!(
            tokens.get("quota_week_normal").map(String::as_str),
            Some("7d 46%")
        );
    }

    #[test]
    fn narrow_vendor_child_does_not_add_a_second_indent() {
        let pane = AgentPane {
            pane_id: "w5:pD".to_string(),
            workspace_id: "w5".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Grok,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::new(),
            status: AgentStatus::Idle,
            focused: false,
        };
        let heads = BTreeMap::from([("w5".to_string(), "w5:p1".to_string())]);
        let mut desired = BTreeMap::new();
        apply_group_and_icon(
            &mut desired,
            &pane,
            &heads,
            &BTreeMap::new(),
            &BTreeMap::new(),
            VendorRow::Flat,
            None,
        );
        // Fork: no member indent at all; `$quota_group_gap` keeps the row aligned.
        assert_eq!(
            desired.get("quota_icon").map(String::as_str),
            Some(crate::icons::sidebar_mark(pane.harness).as_str()),
            "{desired:?}"
        );
    }

    /// A one-pane publish still knows the Space head from inventory, and the
    /// non-head drops `$quota_group` instead of preserving a stale label.
    #[test]
    fn group_header_lands_on_the_tightest_pane_and_clears_siblings() {
        let head = AgentPane {
            pane_id: "w1:p1".to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Codex,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::from([
                (HEADROOM_TOKEN.to_string(), "000".to_string()),
                ("quota_group".to_string(), "ifs".to_string()),
            ]),
            status: AgentStatus::Idle,
            focused: false,
        };
        let sibling = AgentPane {
            pane_id: "w1:p2".to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Grok,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::from([
                (HEADROOM_TOKEN.to_string(), "016".to_string()),
                ("quota_group".to_string(), "ifs".to_string()),
            ]),
            status: AgentStatus::Idle,
            focused: false,
        };
        let inventory = vec![head.clone(), sibling.clone()];
        let heads = group_head_pane_ids(&inventory, std::slice::from_ref(&sibling), &[], true);
        assert_eq!(heads.get("w1").map(String::as_str), Some("w1:p1"));

        let labels = BTreeMap::from([("w1".to_string(), "ifs".to_string())]);
        let tails = BTreeMap::new();
        let mut head_desired = BTreeMap::new();
        apply_group_and_icon(
            &mut head_desired,
            &head,
            &heads,
            &tails,
            &labels,
            VendorRow::Flat,
            None,
        );
        assert_eq!(
            head_desired.get("quota_group").map(String::as_str),
            Some("ifs")
        );
        assert!(
            !head_desired.contains_key(GROUP_GAP_TOKEN),
            "no blank row between the Space name and its first agent"
        );

        let mut sibling_desired = sibling.tokens.clone();
        apply_group_and_icon(
            &mut sibling_desired,
            &sibling,
            &heads,
            &tails,
            &labels,
            VendorRow::Flat,
            None,
        );
        assert!(!sibling_desired.contains_key("quota_group"));
        assert_eq!(
            sibling_desired.get(GROUP_GAP_TOKEN).map(String::as_str),
            Some(GROUP_GAP),
            "a member keeps the gap: Herdr indents by row index after \
             dropping empty rows, so without it a member's icon row is row 0"
        );
        assert_eq!(
            sibling_desired.get("quota_icon").map(String::as_str),
            Some(crate::icons::sidebar_mark(sibling.harness).as_str()),
            "no member indent baked into the mark"
        );
        assert!(
            !sibling_desired.contains_key("quota_pad"),
            "stand-alone pad draws a leading · separator"
        );
        assert_eq!(
            group_label_for(&sibling, &heads, &labels),
            None,
            "stale sibling header must clear"
        );

        // Under Herdr's own order the first listed pane is drawn first, so the
        // header must land there even when a later sibling is tighter.
        let inventory = vec![sibling.clone(), head.clone()];
        let heads = group_head_pane_ids(&inventory, &[], &[], false);
        assert_eq!(heads.get("w1").map(String::as_str), Some("w1:p2"));
        let heads = group_head_pane_ids(&inventory, &[], &[], true);
        assert_eq!(heads.get("w1").map(String::as_str), Some("w1:p1"));

        // Equal headroom keeps Herdr's stable order, not `pane_id` text order.
        let mut late = head.clone();
        late.pane_id = "w1:p10".to_string();
        late.tokens
            .insert(HEADROOM_TOKEN.to_string(), "016".to_string());
        let inventory = vec![sibling.clone(), late];
        let heads = group_head_pane_ids(&inventory, &[], &[], true);
        assert_eq!(heads.get("w1").map(String::as_str), Some("w1:p2"));
        assert_eq!(
            head_desired.get("quota_icon").map(String::as_str),
            Some(crate::icons::sidebar_mark(head.harness).as_str()),
            "no head indent baked into the mark; Herdr hang-indents the row"
        );

        // Brand icon colour follows agent_status on `$quota_icon` so a Space
        // head does not hang-indent a later twin one cell to the right.
        let mut working = sibling.clone();
        working.status = AgentStatus::Working;
        let mut working_desired = BTreeMap::from([
            ("quota_icon".to_string(), "stale".to_string()),
            ("quota_icon_done".to_string(), "stale".to_string()),
        ]);
        apply_group_and_icon(
            &mut working_desired,
            &working,
            &heads,
            &tails,
            &labels,
            VendorRow::Flat,
            None,
        );
        assert!(
            working_desired.get("quota_icon").is_some_and(|icon| {
                icon.starts_with(crate::icons::for_harness(working.harness))
                    && icon.contains(crate::icons::WORKING_TAG)
            }),
            "working panes tag the brand icon: {:?}",
            working_desired.get("quota_icon")
        );
        assert!(!working_desired.contains_key("quota_icon_working"));
        assert!(!working_desired.contains_key("quota_icon_done"));

        let mut done = sibling.clone();
        done.status = AgentStatus::Done;
        let mut done_desired = BTreeMap::new();
        apply_group_and_icon(
            &mut done_desired,
            &done,
            &heads,
            &tails,
            &labels,
            VendorRow::Flat,
            None,
        );
        assert!(
            done_desired
                .get("quota_icon")
                .is_some_and(|icon| icon.contains(crate::icons::DONE_TAG)),
            "done panes tag the brand icon: {:?}",
            done_desired.get("quota_icon")
        );
        assert!(!done_desired.contains_key("quota_icon_done"));
        assert!(!done_desired.contains_key("quota_icon_working"));

        let mut blocked = sibling.clone();
        blocked.status = AgentStatus::Blocked;
        assert!(
            blocked.icon_needs_update(),
            "a bare brand icon must be republished when the pane becomes blocked"
        );
        let mut blocked_desired = BTreeMap::new();
        apply_group_and_icon(
            &mut blocked_desired,
            &blocked,
            &heads,
            &tails,
            &labels,
            VendorRow::Flat,
            None,
        );
        assert!(
            blocked_desired
                .get("quota_icon")
                .is_some_and(|icon| icon.contains(crate::icons::BLOCKED_TAG)),
            "blocked panes tag the brand icon: {:?}",
            blocked_desired.get("quota_icon")
        );
        blocked.tokens = blocked_desired.clone();
        assert!(
            !blocked.icon_needs_update(),
            "a correctly tagged blocked icon must not churn metadata"
        );

        let mut head_done = head.clone();
        head_done.status = AgentStatus::Done;
        let mut head_done_desired = BTreeMap::new();
        apply_group_and_icon(
            &mut head_done_desired,
            &head_done,
            &heads,
            &tails,
            &labels,
            VendorRow::Flat,
            None,
        );
        let want_head_done = format!(
            "{}{}{}",
            crate::icons::for_harness(Harness::Codex),
            crate::icons::DONE_TAG,
            crate::icons::SIDEBAR_RESERVE
        );
        assert_eq!(
            head_done_desired.get("quota_icon").map(String::as_str),
            Some(want_head_done.as_str()),
            "Space-head done icon stays on the first identity token"
        );

        // Merely being focused when a turn finishes does not acknowledge it.
        let mut seen = done.clone();
        seen.focused = true;
        let mut seen_desired = BTreeMap::new();
        apply_group_and_icon(
            &mut seen_desired,
            &seen,
            &heads,
            &tails,
            &labels,
            VendorRow::Flat,
            None,
        );
        assert!(
            seen_desired
                .get("quota_icon")
                .is_some_and(|icon| icon.contains(crate::icons::DONE_TAG)),
            "focused completion stays teal until the focus hook acknowledges it"
        );

        // Unfocused sibling finishing must keep teal — not follow the focused
        // pane's yellow→white shortcut.
        let mut other = sibling.clone();
        other.pane_id = "w1:p3".into();
        other.status = AgentStatus::Done;
        other.focused = false;
        let mut other_desired = BTreeMap::new();
        apply_group_and_icon(
            &mut other_desired,
            &other,
            &heads,
            &tails,
            &labels,
            VendorRow::Flat,
            None,
        );
        assert!(
            other_desired
                .get("quota_icon")
                .is_some_and(|icon| icon.contains(crate::icons::DONE_TAG)),
            "unfocused completion keeps teal until that pane is focused"
        );

        // Same-tab: refresh folds unseen into status=Done before publish.
        // A leftover done token on idle must not paint teal by itself —
        // that is how a stale agent-list read restored teal after focus.
        let mut stale_token = other.clone();
        stale_token.status = AgentStatus::Idle;
        stale_token
            .tokens
            .insert("quota_icon_done".to_string(), "teal".to_string());
        let mut stale_desired = BTreeMap::new();
        apply_group_and_icon(
            &mut stale_desired,
            &stale_token,
            &heads,
            &tails,
            &labels,
            VendorRow::Flat,
            None,
        );
        assert!(
            stale_desired.get("quota_icon").is_some_and(|icon| {
                !icon.contains(crate::icons::DONE_TAG)
                    && !icon.contains(crate::icons::WORKING_TAG)
                    && !icon.contains(crate::icons::BLOCKED_TAG)
            }),
            "idle + leftover done token must not restore teal"
        );
        assert!(!stale_desired.contains_key("quota_icon_done"));
    }

    /// Every icon state, focused or not, head or member, publishes the mark
    /// with its reserved cells and the gap row; what Herdr hands back compares
    /// equal, and a pane an older build published is rewritten once.
    #[test]
    fn the_reserved_icon_and_gap_compare_as_published() {
        let pane = |id: &str, status: AgentStatus, focused: bool| AgentPane {
            pane_id: id.to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Hermes,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::new(),
            status,
            focused,
        };
        let heads = BTreeMap::from([("w1".to_string(), "w1:p1".to_string())]);
        let tails = BTreeMap::from([("w1".to_string(), "w1:p2".to_string())]);
        let labels = BTreeMap::from([("w1".to_string(), "ifs".to_string())]);
        for id in ["w1:p1", "w1:p2"] {
            for status in [AgentStatus::Idle, AgentStatus::Working, AgentStatus::Done] {
                let tag = match status {
                    AgentStatus::Working => crate::icons::WORKING_TAG,
                    AgentStatus::Done => crate::icons::DONE_TAG,
                    _ => "",
                };
                let mark = format!(
                    "{}{tag}{}",
                    crate::icons::for_harness(Harness::Hermes),
                    crate::icons::SIDEBAR_RESERVE
                );
                for focused in [false, true] {
                    let mut current = pane(id, status, focused);
                    let mut desired = BTreeMap::new();
                    apply_group_and_icon(
                        &mut desired,
                        &current,
                        &heads,
                        &tails,
                        &labels,
                        VendorRow::Flat,
                        None,
                    );
                    let icons = ICON_TOKEN_NAMES
                        .into_iter()
                        .filter_map(|name| desired.get(name))
                        .collect::<Vec<_>>();
                    assert_eq!(icons, [&mark], "{id} {status:?} focused={focused}");
                    assert_eq!(
                        desired.get(GROUP_GAP_TOKEN).map(String::as_str),
                        (id != "w1:p1").then_some(GROUP_GAP)
                    );
                    assert_eq!(desired.contains_key("quota_group"), id == "w1:p1");
                    assert_eq!(
                        desired.get(GROUP_TAIL_TOKEN).map(String::as_str),
                        (id == "w1:p2").then_some(GROUP_TAIL)
                    );

                    // Herdr returns the values unchanged (U+2800 survives its
                    // trim), so the next pass writes nothing.
                    current.tokens = desired.clone();
                    let mut again = current.tokens.clone();
                    apply_group_and_icon(
                        &mut again,
                        &current,
                        &heads,
                        &tails,
                        &labels,
                        VendorRow::Flat,
                        None,
                    );
                    assert!(metadata_matches(&current.tokens, &again));
                    assert!(icon_tokens_match(&current.tokens, &again));
                }
            }
        }

        // A pane published by an older build: bare mark, no gap.
        let mut old = pane("w1:p2", AgentStatus::Idle, false);
        old.tokens = BTreeMap::from([(
            "quota_icon".to_string(),
            crate::icons::for_harness(Harness::Hermes).to_string(),
        )]);
        let mut desired = old.tokens.clone();
        apply_group_and_icon(
            &mut desired,
            &old,
            &heads,
            &tails,
            &labels,
            VendorRow::Flat,
            None,
        );
        assert!(!metadata_matches(&old.tokens, &desired));
        assert!(!icon_tokens_match(&old.tokens, &desired));
        let names = metadata_report_names(&old, &desired);
        assert!(names.contains(&GROUP_GAP_TOKEN) && names.contains(&"quota_icon"));
        assert!(METADATA_TOKEN_NAMES.contains(&GROUP_GAP_TOKEN));
        assert!(ROWS_THAT_MUST_NOT_LAG.contains(&GROUP_GAP_TOKEN));
        assert!(METADATA_TOKEN_NAMES.contains(&GROUP_TAIL_TOKEN));
        assert!(ROWS_THAT_MUST_NOT_LAG.contains(&GROUP_TAIL_TOKEN));
    }

    fn group_pane(id: &str, headroom: &str) -> AgentPane {
        AgentPane {
            pane_id: id.to_string(),
            workspace_id: workspace_id_from_pane_id(id).unwrap(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Codex,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::from([(HEADROOM_TOKEN.to_string(), headroom.to_string())]),
            status: AgentStatus::Idle,
            focused: false,
        }
    }

    fn agy_icon(pane: &AgentPane, desired: &mut BTreeMap<String, String>) -> String {
        let none = BTreeMap::new();
        apply_group_and_icon(desired, pane, &none, &none, &none, VendorRow::Flat, None);
        desired.get("quota_icon").cloned().unwrap_or_default()
    }

    #[test]
    fn session_title_is_reported_and_cleared_when_the_conversation_has_none() {
        let shape = SidebarShape::default();
        let mut values = MetadataTokens::unavailable(Provider::Agy, "x");
        values.session_title = "A".to_string();
        let titled = desired_tokens(&values, "", shape);
        assert_eq!(titled.get("session_title").map(String::as_str), Some("A"));

        let mut pane = group_pane("w1:p1", "001");
        pane.harness = Harness::Agy;
        pane.tokens = titled;
        values.session_title.clear();
        let untitled = desired_tokens(&values, "", shape);
        assert!(!untitled.contains_key("session_title"));
        assert!(!metadata_matches(&pane.tokens, &untitled));
        assert!(metadata_report_names(&pane, &untitled).contains(&"session_title"));
    }

    /// The fullest Agy pane is over Herdr's 16-name budget; a new title still
    /// goes out, because unchanged window rows are given up first.
    #[test]
    fn a_new_session_title_survives_the_report_budget() {
        let mut pane = group_pane("w1:p1", "001");
        pane.harness = Harness::Agy;
        pane.tokens = [
            "quota_group",
            "quota_group_tail",
            "quota_icon",
            "quota_provider",
            "quota_model",
            "quota_provider_model",
            "quota_topic",
            "quota_context",
            "quota_cache",
            "quota_cache_ttl",
            "quota_cache_state",
            "quota_5h_normal",
            "quota_week_normal",
            "quota_week_scoped_normal",
            "quota_month_normal",
            HEADROOM_TOKEN,
            STACK_TOKEN,
            NEST_GAP_TOKEN,
        ]
        .into_iter()
        .map(|name| (name.to_string(), "x".to_string()))
        .collect();
        let mut desired = pane.tokens.clone();
        desired.insert(
            SESSION_TITLE_TOKEN.to_string(),
            "Reply Study Command".to_string(),
        );
        // A window that moved in the same pass is the one that lags instead.
        desired.insert("quota_5h_normal".to_string(), "y".to_string());
        let names = metadata_report_names(&pane, &desired);
        assert_eq!(names.len(), MAX_METADATA_TOKENS);
        assert!(names.contains(&SESSION_TITLE_TOKEN), "{names:?}");
    }

    /// An Agy pane's icon carries its own pool's band; status still wins in
    /// config order, and an icon-only pass keeps the tag without a write.
    #[test]
    fn agy_icon_carries_its_quota_band_through_every_pass() {
        use crate::icons::{QUOTA_DANGER_TAG, QUOTA_WARNING_TAG, WORKING_TAG};
        let mut agy = group_pane("w1:p1", "001");
        agy.harness = Harness::Agy;
        let mut low = MetadataTokens::unavailable(Provider::Agy, "x");
        low.quota_icon_severity = Some(crate::model::Severity::Danger);
        low.quota_headroom = Some(1);
        let mut full = low.clone();
        full.quota_icon_severity = Some(crate::model::Severity::Normal);

        let shape = SidebarShape::default();
        let low_icon = agy_icon(&agy, &mut desired_replaced(&low, "", shape));
        let full_icon = agy_icon(&agy, &mut desired_replaced(&full, "", shape));
        assert!(low_icon.contains(QUOTA_DANGER_TAG), "{low_icon:?}");
        assert_eq!(full_icon, crate::icons::sidebar_mark(Harness::Agy));
        assert_ne!(low_icon, full_icon);

        // Icon-only and preserve passes start from the published tokens.
        agy.tokens
            .insert("quota_icon".to_string(), low_icon.clone());
        let mut again = agy.tokens.clone();
        assert_eq!(agy_icon(&agy, &mut again), low_icon);
        assert!(icon_tokens_match(&agy.tokens, &again));

        // Working keeps both tags; the generated rules put status first.
        let mut working = agy.clone();
        working.status = AgentStatus::Working;
        let icon = agy_icon(&working, &mut working.tokens.clone());
        assert!(icon.contains(WORKING_TAG) && icon.contains(QUOTA_DANGER_TAG));

        // A cleared quota drops the colour.
        let icon = agy_icon(&agy, &mut desired_cleared_quota(&agy));
        assert!(!icon.contains(QUOTA_DANGER_TAG) && !icon.contains(QUOTA_WARNING_TAG));

        // Only Agy: another harness never carries a quota tag.
        let mut claude = agy.clone();
        claude.harness = Harness::Claude;
        let icon = agy_icon(&claude, &mut desired_replaced(&low, "", shape));
        assert_eq!(icon, crate::icons::sidebar_mark(Harness::Claude));

        // An idle summary-mode pane has no window row; the tag is its drift.
        assert!(quota_rows_have_drifted(&agy.tokens, &full, shape));
        assert!(!quota_rows_have_drifted(&agy.tokens, &low, shape));
    }

    /// The tail is the last pane in the order the head is the first of; a
    /// one-pane Space has header and tail on the same pane. When the tail
    /// moves, the old pane's tail is cleared by name.
    #[test]
    fn group_tail_lands_on_the_last_pane_and_moves_off_the_old_one() {
        let inventory = vec![
            group_pane("w1:p3", "050"),
            group_pane("w1:p1", "000"),
            group_pane("w1:p2", "016"),
            group_pane("w2:p1", "040"),
        ];
        let tails = group_tail_pane_ids(&inventory, &[], &[], true);
        assert_eq!(tails.get("w1").map(String::as_str), Some("w1:p3"));
        assert_eq!(tails.get("w2").map(String::as_str), Some("w2:p1"));
        let tails_by_layout = group_tail_pane_ids(&inventory, &[], &[], false);
        assert_eq!(tails_by_layout.get("w1").map(String::as_str), Some("w1:p2"));

        let heads = group_head_pane_ids(&inventory, &[], &[], true);
        let labels = BTreeMap::new();
        let desired = |pane: &AgentPane, tails: &BTreeMap<String, String>| {
            let mut desired = pane.tokens.clone();
            apply_group_and_icon(
                &mut desired,
                pane,
                &heads,
                tails,
                &labels,
                VendorRow::Flat,
                None,
            );
            desired
        };
        let only = desired(&inventory[3], &tails);
        assert_eq!(only.get("quota_group").map(String::as_str), Some("w2"));
        assert_eq!(
            only.get(GROUP_TAIL_TOKEN).map(String::as_str),
            Some("\u{2800}")
        );
        assert!(!only.contains_key(GROUP_GAP_TOKEN));
        let head = desired(&inventory[1], &tails);
        assert!(head.contains_key("quota_group") && !head.contains_key(GROUP_TAIL_TOKEN));
        let middle = desired(&inventory[2], &tails);
        assert!(!middle.contains_key("quota_group") && !middle.contains_key(GROUP_TAIL_TOKEN));
        assert_eq!(
            middle.get(GROUP_GAP_TOKEN).map(String::as_str),
            Some(GROUP_GAP)
        );

        // p3 carries the tail; p2's headroom rises past it, so p2 is last now.
        let mut old_tail = inventory[0].clone();
        old_tail.tokens = desired(&old_tail, &tails);
        let mut moved = inventory.clone();
        moved[0] = old_tail.clone();
        moved[2]
            .tokens
            .insert(HEADROOM_TOKEN.to_string(), "090".to_string());
        let new_tails = group_tail_pane_ids(&moved, &[], &[], true);
        assert_eq!(new_tails.get("w1").map(String::as_str), Some("w1:p2"));
        let cleared = desired(&old_tail, &new_tails);
        assert!(!cleared.contains_key(GROUP_TAIL_TOKEN));
        assert!(!metadata_matches(&old_tail.tokens, &cleared));
        assert!(metadata_report_names(&old_tail, &cleared).contains(&GROUP_TAIL_TOKEN));
        // A pass that published only p1 still moves the tail on its siblings.
        let updates = sibling_group_updates(&moved, &moved[1..2], &heads, &new_tails, &labels);
        let ids = updates
            .iter()
            .map(|(pane, _)| pane.pane_id.as_str())
            .collect::<Vec<_>>();
        assert!(ids.contains(&"w1:p3") && ids.contains(&"w1:p2"), "{ids:?}");
    }

    /// Unchanged groups write nothing: neither the published pane nor the
    /// siblings this pass did not otherwise touch.
    #[test]
    fn unchanged_groups_produce_no_write() {
        let mut inventory = vec![
            group_pane("w1:p1", "000"),
            group_pane("w1:p2", "016"),
            group_pane("w1:p3", "050"),
        ];
        let heads = group_head_pane_ids(&inventory, &[], &[], true);
        let tails = group_tail_pane_ids(&inventory, &[], &[], true);
        let labels = BTreeMap::from([("w1".to_string(), "ifs".to_string())]);
        for pane in &mut inventory {
            let mut desired = pane.tokens.clone();
            apply_group_and_icon(
                &mut desired,
                pane,
                &heads,
                &tails,
                &labels,
                VendorRow::Flat,
                None,
            );
            pane.tokens = desired;
        }
        for pane in &inventory {
            let mut again = pane.tokens.clone();
            apply_group_and_icon(
                &mut again,
                pane,
                &heads,
                &tails,
                &labels,
                VendorRow::Flat,
                None,
            );
            assert!(metadata_matches(&pane.tokens, &again), "{}", pane.pane_id);
        }
        assert!(
            sibling_group_updates(&inventory, &inventory[..1], &heads, &tails, &labels).is_empty()
        );
    }

    /// Worst case for Herdr's 16-name report: a head-and-tail pane with every
    /// optional token set, upgrading from a build that put the gap on it.
    #[test]
    fn a_head_and_tail_pane_report_stays_within_the_name_budget() {
        let mut pane = group_pane("w1:p1", "000");
        pane.tokens
            .insert(GROUP_GAP_TOKEN.to_string(), GROUP_GAP.to_string());
        pane.tokens
            .insert("quota_context".to_string(), "old".to_string());
        // One name per row: each severity/variant family fills exactly one.
        let mut desired = [
            "quota_provider",
            "quota_model",
            "quota_provider_model",
            "quota_context_warning",
            "quota_cache",
            "quota_cache_ttl",
            "quota_cache_state",
            "quota_5h_normal",
            "quota_week_normal",
            "quota_week_scoped_normal",
            "quota_month_normal",
            "quota_topic",
            "quota_error",
            HEADROOM_TOKEN,
        ]
        .into_iter()
        .map(|name| (name.to_string(), "x".to_string()))
        .collect::<BTreeMap<_, _>>();
        let heads = BTreeMap::from([("w1".to_string(), "w1:p1".to_string())]);
        apply_group_and_icon(
            &mut desired,
            &pane,
            &heads,
            &heads,
            &BTreeMap::new(),
            VendorRow::Flat,
            None,
        );
        // Everything else already applied; only the 5h window moved.
        for (name, value) in &desired {
            pane.tokens.insert(name.clone(), value.clone());
        }
        pane.tokens
            .insert("quota_5h_normal".to_string(), "old".to_string());
        let names = metadata_report_names(&pane, &desired);
        assert!(names.len() <= MAX_METADATA_TOKENS, "{names:?}");
        for name in [
            "quota_group",
            GROUP_TAIL_TOKEN,
            GROUP_GAP_TOKEN,
            "quota_context",
            "quota_5h_normal",
        ] {
            assert!(names.contains(&name), "{name} lagged: {names:?}");
        }
        assert_eq!(apply_report(&pane, &names, &desired), desired);
    }

    /// What Herdr holds after `names` was reported from `desired`.
    fn apply_report(
        pane: &AgentPane,
        names: &[&str],
        desired: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        let mut tokens = pane.tokens.clone();
        for name in names {
            match desired.get(*name) {
                Some(value) => tokens.insert(name.to_string(), value.clone()),
                None => tokens.remove(*name),
            };
        }
        tokens
    }

    /// Packed with provider, model, cache, TTL, 5h, 7d and scoped weekly on,
    /// plus context and topic: a Space's tail pane names 17 tokens. A changed
    /// window value must still reach Herdr, or the pane never matches and
    /// every pass writes again.
    #[test]
    fn an_over_budget_report_drops_unchanged_values_before_a_changed_one() {
        let mut pane = group_pane("w1:p2", "042");
        let heads = BTreeMap::from([("w1".to_string(), "w1:p1".to_string())]);
        let tails = BTreeMap::from([("w1".to_string(), "w1:p2".to_string())]);
        let mut desired = [
            "quota_provider",
            "quota_model",
            "quota_provider_model",
            "quota_context",
            "quota_cache",
            "quota_cache_ttl",
            "quota_cache_state",
            "quota_5h_normal",
            "quota_week_normal",
            "quota_week_scoped_normal",
            "quota_topic",
            HEADROOM_TOKEN,
        ]
        .into_iter()
        .map(|name| (name.to_string(), "x".to_string()))
        .collect::<BTreeMap<_, _>>();
        apply_group_and_icon(
            &mut desired,
            &pane,
            &heads,
            &tails,
            &BTreeMap::new(),
            VendorRow::Flat,
            None,
        );
        pane.tokens = desired.clone();
        pane.tokens
            .insert("quota_5h_normal".to_string(), "5h 41%".to_string());
        desired.insert("quota_5h_normal".to_string(), "5h 40%".to_string());
        assert!(!metadata_matches(&pane.tokens, &desired));

        let names = metadata_report_names(&pane, &desired);
        assert!(names.len() <= MAX_METADATA_TOKENS, "{names:?}");
        assert!(names.contains(&"quota_5h_normal"), "{names:?}");
        for name in ROWS_THAT_MUST_NOT_LAG
            .into_iter()
            .chain(ICON_TOKEN_NAMES)
            .filter(|name| desired.contains_key(*name))
        {
            assert!(names.contains(&name), "{name} lagged: {names:?}");
        }

        // Second pass: Herdr now holds every value, so nothing is written.
        pane.tokens = apply_report(&pane, &names, &desired);
        assert!(metadata_matches(&pane.tokens, &desired));
    }

    #[test]
    fn discovers_canonical_agent_panes_from_nested_json() {
        let value = json!({"result": {"agents": [
            {"pane_id": "w1:p1", "tab_id": "w1:t1", "agent": "codex"},
            {"pane_id": "w1:p2", "tab_id": "w1:t2", "agent_session": {"agent": "claude"}},
            {"pane_id": "w1:p3", "agent": "unknown"},
            {"pane_id": "w1:p4", "agent": "opencode"}
        ], "tabs": [
            {"tab_id": "w1:t1", "label": "Owner"},
            {"tab_id": "w1:t2", "label": "Executor"}
        ]}});
        let mut panes = Vec::new();
        collect_agent_panes(&value, &mut panes);
        panes.sort_by(|left, right| left.pane_id.cmp(&right.pane_id));
        assert_eq!(
            panes,
            vec![
                AgentPane {
                    pane_id: "w1:p1".to_string(),
                    workspace_id: "w1".to_string(),
                    cwd: String::new(),
                    title: String::new(),
                    harness: Harness::Codex,
                    session: None,
                    session_summary: String::new(),
                    agy_conversation: None,
                    topic: String::new(),
                    tokens: BTreeMap::new(),
                    status: AgentStatus::Idle,
                    focused: false,
                },
                AgentPane {
                    pane_id: "w1:p2".to_string(),
                    workspace_id: "w1".to_string(),
                    cwd: String::new(),
                    title: String::new(),
                    harness: Harness::Claude,
                    session: None,
                    session_summary: String::new(),
                    agy_conversation: None,
                    topic: String::new(),
                    tokens: BTreeMap::new(),
                    status: AgentStatus::Idle,
                    focused: false,
                },
                AgentPane {
                    pane_id: "w1:p4".to_string(),
                    workspace_id: "w1".to_string(),
                    cwd: String::new(),
                    title: String::new(),
                    harness: Harness::OpenCode,
                    session: None,
                    session_summary: String::new(),
                    agy_conversation: None,
                    topic: String::new(),
                    tokens: BTreeMap::new(),
                    status: AgentStatus::Idle,
                    focused: false,
                },
            ]
        );
    }

    /// The watcher republishes working panes from `list_agent_state`. Two
    /// Firstmate Codex workers (hooks disabled, so Herdr reports no session)
    /// kept the account-level model — the rollout Codex wrote last — because
    /// only the refresh pass recovered their sessions. The inventory itself
    /// must carry the recovered session so every publisher agrees.
    #[test]
    fn the_watch_inventory_renders_each_wrapped_codex_pane_with_its_own_model() {
        let value = json!({"result": {"agents": [
            {"pane_id": "w28:p2", "agent": "codex", "agent_status": "working",
             "cwd": "/firstmate/projects/ralph-hermes",
             "foreground_cwd": "/treehouse/ralph-hermes-86f4b1/1/ralph-hermes"},
            {"pane_id": "w29:p2", "agent": "codex", "agent_status": "working",
             "cwd": "/firstmate/projects/eaves-and-ember",
             "foreground_cwd": "/treehouse/eaves-and-ember-717502/1/eaves-and-ember"},
            {"pane_id": "w1:p1", "agent": "codex", "agent_status": "idle",
             "cwd": "/project", "agent_session": {"kind": "id", "value": "hooked"}}
        ]}});
        let mut asked = Vec::new();
        let state = agent_state_from(&value, |panes| {
            attach_codex_sessions_with(
                panes,
                |pane_id| match pane_id {
                    "w28:p2" => Some(1_790_098_615),
                    "w29:p2" => Some(1_790_098_627),
                    _ => panic!("a pane Herdr already identified is never inspected"),
                },
                |candidates| {
                    asked = candidates.to_vec();
                    BTreeMap::from([
                        ("w28:p2".to_string(), "hermes-live".to_string()),
                        ("w29:p2".to_string(), "ember-live".to_string()),
                    ])
                },
            )
        });
        assert_eq!(
            asked,
            vec![
                (
                    "w28:p2".to_string(),
                    "/treehouse/ralph-hermes-86f4b1/1/ralph-hermes".to_string(),
                    1_790_098_615
                ),
                (
                    "w29:p2".to_string(),
                    "/treehouse/eaves-and-ember-717502/1/eaves-and-ember".to_string(),
                    1_790_098_627
                ),
            ]
        );
        assert_eq!(state.working_pane_ids, vec!["w28:p2", "w29:p2"]);

        let mut snapshot = ProviderSnapshot::new(Provider::Codex, Vec::new(), 0);
        // The newest rollout on the account belongs to another session.
        snapshot.model = Some("gpt-5.6-terra".to_string());
        for id in ["hermes-live", "ember-live", "hooked"] {
            snapshot
                .session_models
                .insert(id.to_string(), "gpt-6-astra".to_string());
        }
        for pane in &state.panes {
            let session = pane.session.as_ref().and_then(AgentSession::id);
            let values = MetadataTokens::from_snapshot_for_pane(
                &snapshot,
                0,
                session,
                PercentStyle::default(),
                SidebarShape::default(),
            );
            assert_eq!(
                values.quota_provider_model, "Codex/gpt-6-astra",
                "{}",
                pane.pane_id
            );
        }
    }

    #[test]
    fn foreground_cwd_is_preferred_for_a_wrapped_agent_process() {
        let value = json!({"result": {"agents": [{
            "pane_id": "w1:p1",
            "agent": "codex",
            "cwd": "/project",
            "foreground_cwd": "/treehouse/project"
        }]}});
        let mut panes = Vec::new();
        collect_agent_panes(&value, &mut panes);
        assert_eq!(panes[0].cwd, "/treehouse/project");
    }

    /// Herdr reports at most 16 metadata tokens per pane. A snapshot that
    /// fills every optional slot must still fit, or the tail is silently
    /// dropped and the sidebar loses whichever rows land last.
    #[test]
    fn a_fully_populated_pane_stays_within_herdrs_sixteen_token_report_cap() {
        const HERDR_TOKEN_REPORT_CAP: usize = 16;
        for provider in [
            Provider::Codex,
            Provider::Grok,
            Provider::Claude,
            Provider::Agy,
            Provider::OpenCodeGo,
        ] {
            let snapshot = ProviderSnapshot::new(
                provider,
                vec![
                    UsageWindow::new(
                        WindowKind::FiveHour,
                        85.0,
                        Some(ResetAt::from_unix_seconds(9_000)),
                    )
                    .unwrap(),
                    UsageWindow::new(
                        WindowKind::Weekly,
                        42.0,
                        Some(ResetAt::from_unix_seconds(600_000)),
                    )
                    .unwrap(),
                    UsageWindow::new(
                        WindowKind::Monthly,
                        10.0,
                        Some(ResetAt::from_unix_seconds(2_000_000)),
                    )
                    .unwrap(),
                ],
                0,
            )
            .with_model(Some("A Very Long Model Name".to_string()))
            .with_context(Some(ContextUsage {
                used_percent: 61.0,
                cache: Some(CacheUsage {
                    fresh_input_tokens: 1_000,
                    read_tokens: 50_000,
                    creation_tokens: 2_000,
                    hit_percent: 96.4,
                    ttl_seconds: Some(3_540),
                    last_activity_unix: None,
                    expires_at_unix: None,
                    session_totals: None,
                    session_id: None,
                    transcript_offset: 0,
                }),
            }));
            let desired = desired_tokens(
                &MetadataTokens::from_snapshot(&snapshot, 0),
                "a topic that is present",
                SidebarShape::default(),
            );
            assert!(
                desired.len() <= HERDR_TOKEN_REPORT_CAP,
                "{provider:?} would report {} tokens: {:?}",
                desired.len(),
                desired.keys().collect::<Vec<_>>()
            );
            // A monthly window has its own token; it must not ride a weekly one.
            for (name, value) in &desired {
                if name.starts_with("quota_month") {
                    continue;
                }
                assert!(
                    !value.contains("30d"),
                    "{provider:?} put a monthly value in {name}"
                );
            }
        }
    }

    #[test]
    fn plugin_quota_presence_ignores_topic_only_tokens() {
        let mut tokens = BTreeMap::new();
        tokens.insert("quota_topic".to_string(), "keep me".to_string());
        assert!(!plugin_quota_present(&tokens));
        tokens.insert("quota_5h".to_string(), "5h 10%".to_string());
        assert!(plugin_quota_present(&tokens));
    }

    #[test]
    fn retains_opencode_pane_session_id() {
        let value = json!({"result": {"agents": [{
            "pane_id": "w1:p9",
            "agent": "opencode",
            "agent_session": {"agent": "opencode", "value": "ses_go"}
        }]}});
        let mut panes = Vec::new();
        collect_agent_panes(&value, &mut panes);
        assert_eq!(panes[0].harness, Harness::OpenCode);
        assert_eq!(
            panes[0].session.as_ref().and_then(AgentSession::id),
            Some("ses_go")
        );
    }

    #[test]
    fn carries_path_kind_without_exposing_it_as_an_id() {
        let value = json!({"result": {"agents": [{
            "pane_id": "w1:p9",
            "agent": "pi",
            "agent_session": {
                "agent": "pi",
                "kind": "path",
                "source": "herdr:pi",
                "value": "/tmp/pi/sessions/project/session-pi.jsonl"
            }
        }]}});
        let mut panes = Vec::new();
        collect_agent_panes(&value, &mut panes);
        let session = panes[0].session.as_ref().unwrap();
        assert_eq!(panes[0].harness, Harness::Pi);
        assert_eq!(session.kind.as_deref(), Some("path"));
        assert_eq!(session.id(), None);
        assert_eq!(
            session.path(),
            Some("/tmp/pi/sessions/project/session-pi.jsonl")
        );
    }

    #[test]
    fn id_kind_preserves_every_existing_harness_session() {
        for agent in ["claude", "codex", "grok", "agy", "opencode", "devin"] {
            let value = json!({"result": {"agents": [{
                "pane_id": "w1:p1",
                "agent": agent,
                "agent_session": {"kind": "id", "value": "session-id"}
            }]}});
            let mut panes = Vec::new();
            collect_agent_panes(&value, &mut panes);
            assert_eq!(
                panes[0].session.as_ref().and_then(AgentSession::id),
                Some("session-id"),
                "{agent}"
            );
            assert_eq!(
                panes[0].session.as_ref().and_then(AgentSession::path),
                None,
                "{agent}"
            );
        }
    }

    #[test]
    fn unknown_session_kinds_are_not_reinterpreted() {
        for kind in ["PATH", "ID", "uri"] {
            let session = AgentSession {
                kind: Some(kind.to_string()),
                value: "session-value".to_string(),
            };
            assert_eq!(session.id(), None, "{kind}");
            assert_eq!(session.path(), None, "{kind}");
        }
    }

    #[test]
    fn quota_only_discovery_preserves_the_last_published_topic() {
        let value = json!({"result": {"agents": [{
            "pane_id": "w1:p1",
            "agent": "grok",
            "tokens": {"quota_topic": "latest task"}
        }]}});
        let mut panes = Vec::new();
        collect_agent_panes(&value, &mut panes);
        assert_eq!(panes[0].topic, "latest task");
    }

    #[test]
    fn discovers_codex_session_id_and_preserves_session_summary() {
        let value = json!({"result": {"agents": [{
            "pane_id": "w1:p1",
            "agent": "codex",
            "agent_session": {"agent": "codex", "value": "thread-1"},
            "tokens": {"quota_session": "previous summary"}
        }]}});
        let mut panes = Vec::new();
        collect_agent_panes(&value, &mut panes);
        assert_eq!(
            panes[0].session.as_ref().and_then(AgentSession::id),
            Some("thread-1")
        );
        assert_eq!(panes[0].session_summary, "previous summary");
    }

    #[test]
    fn legacy_metadata_tokens_force_one_bounded_cleanup_report() {
        let pane = AgentPane {
            pane_id: "w1:p1".to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Claude,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::from([(String::from("quota_badge"), String::from("[A]"))]),
            status: AgentStatus::Idle,
            focused: false,
        };
        let desired = BTreeMap::from([(String::from("quota_state"), String::from("?"))]);
        assert!(!metadata_matches(&pane.tokens, &desired));
        let names = metadata_report_names(&pane, &desired);
        assert!(names.contains(&"quota_badge"));
        assert!(names.len() <= MAX_METADATA_TOKENS);
    }

    #[test]
    fn weekly_only_inline_week_stays_inside_herdr_metadata_cap() {
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Grok,
            vec![crate::model::UsageWindow::new(
                crate::model::WindowKind::Weekly,
                30.0,
                Some(crate::model::ResetAt::from_unix_seconds(183_600)),
            )
            .unwrap()],
            0,
        )
        .with_context(Some(
            crate::model::ContextUsage::new(42.0)
                .unwrap()
                .with_cache(Some(
                    crate::model::CacheUsage::from_token_counts(100, 800, 100)
                        .unwrap()
                        .with_ttl_estimate(3_600, 0)
                        .with_session_totals(
                            crate::model::CacheTotals::from_token_counts(100, 800, 100),
                            "session-1",
                            1,
                        ),
                )),
        ));
        let desired = desired_tokens(
            &MetadataTokens::from_snapshot(&snapshot, 0),
            "prompt",
            SidebarShape::default(),
        );
        let pane = AgentPane {
            pane_id: "w1:p1".to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Grok,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::new(),
            status: AgentStatus::Idle,
            focused: false,
        };
        let names = metadata_report_names(&pane, &desired);
        assert!(names.len() <= MAX_METADATA_TOKENS);
        assert!(names.contains(&"quota_week_inline_normal"));
        assert!(!names.contains(&"quota_week_normal"));
        assert!(!names.contains(&"quota_5h"));
    }

    #[test]
    fn cache_diagnostics_stay_inside_herdr_metadata_cap() {
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Claude,
            vec![
                crate::model::UsageWindow::new(crate::model::WindowKind::FiveHour, 20.0, None)
                    .unwrap(),
                crate::model::UsageWindow::new(crate::model::WindowKind::Weekly, 30.0, None)
                    .unwrap(),
            ],
            0,
        )
        .with_context(Some(
            crate::model::ContextUsage::new(42.0)
                .unwrap()
                .with_cache(Some(
                    crate::model::CacheUsage::from_token_counts(100, 800, 100)
                        .unwrap()
                        .with_ttl_estimate(3_600, 0)
                        .with_session_totals(
                            crate::model::CacheTotals::from_token_counts(100, 800, 100),
                            "session-1",
                            1,
                        ),
                )),
        ));
        let desired = desired_tokens(
            &MetadataTokens::from_snapshot(&snapshot, 0),
            "prompt",
            SidebarShape::default(),
        );
        let pane = AgentPane {
            pane_id: "w1:p1".to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Claude,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::new(),
            status: AgentStatus::Idle,
            focused: false,
        };
        let names = metadata_report_names(&pane, &desired);
        assert!(names.len() <= MAX_METADATA_TOKENS);
        assert!(names.contains(&"quota_cache"));
        assert!(names.contains(&"quota_cache_ttl"));
    }

    /// The context row is coloured by the context *left* under `gauges`, on
    /// the windows' own bands, whichever side of the ledger it prints.
    #[test]
    fn gauges_publishes_context_into_the_severity_name_its_headroom_earns() {
        let gauges = SidebarShape::from(crate::cli::SidebarLayout::Gauges);
        for (used, expected) in [
            (31.0, "quota_context_normal"),
            (49.0, "quota_context_normal"),
            (50.0, "quota_context_normal"),
            (51.0, "quota_context_warning"),
            (53.0, "quota_context_warning"),
            (79.0, "quota_context_warning"),
            (80.0, "quota_context_warning"),
            (81.0, "quota_context_danger"),
            (85.0, "quota_context_danger"),
        ] {
            for percent in [PercentStyle::Remaining, PercentStyle::Used] {
                let mut tokens = BTreeMap::new();
                apply_context(
                    &mut tokens,
                    &ContextUsage::new(used).unwrap(),
                    0,
                    RowStyle::new(percent, gauges),
                );
                let published = CONTEXT_TOKEN_NAMES
                    .into_iter()
                    .filter(|name| tokens.contains_key(*name))
                    .collect::<Vec<_>>();
                assert_eq!(
                    published,
                    vec![expected],
                    "context {used} used, {percent:?}"
                );
            }
        }
    }

    /// Only one context name is ever filled, so a severity change or a layout
    /// switch can never leave a pane showing two context rows.
    #[test]
    fn a_context_severity_change_clears_the_name_it_moved_away_from() {
        let gauges = SidebarShape::from(crate::cli::SidebarLayout::Gauges);
        let mut tokens = BTreeMap::new();
        let row = RowStyle::new(PercentStyle::Used, gauges);
        apply_context(&mut tokens, &ContextUsage::new(31.0).unwrap(), 0, row);
        apply_context(&mut tokens, &ContextUsage::new(85.0).unwrap(), 0, row);
        assert!(!tokens.contains_key("quota_context_normal"));
        assert_eq!(
            tokens.get("quota_context_danger").map(String::as_str),
            Some("cx 85%")
        );
        apply_context(
            &mut tokens,
            &ContextUsage::new(85.0).unwrap(),
            0,
            RowStyle::default(),
        );
        assert_eq!(
            tokens.get("quota_context").map(String::as_str),
            Some("context 85%")
        );
        for name in ["quota_context_normal", "quota_context_danger"] {
            assert!(!tokens.contains_key(name), "{name}");
        }
    }

    /// Related cache details share a line when both fields are visible and
    /// the joined text fits the content width; they split again when it does
    /// not. Packed and stacked never fold, and hiding either field keeps the
    /// two tokens apart so the empty Herdr row can still collapse.
    #[test]
    fn gauges_join_cache_and_ttl_when_they_fit_the_content_width() {
        let cache_ttl = || {
            BTreeMap::from([
                ("quota_cache".to_string(), "cache 95.2%".to_string()),
                ("quota_cache_ttl".to_string(), "ttl≈29m".to_string()),
            ])
        };
        let mut wide = cache_ttl();
        fold_cache_row(
            &mut wide,
            RowStyle {
                fields: FieldSet::all(),
                percent: PercentStyle::Remaining,
                shape: SidebarShape::new(SidebarLayout::Gauges, 26),
                ..RowStyle::default()
            },
        );
        assert_eq!(
            wide.get("quota_cache").map(String::as_str),
            Some("cache 95.2% · ttl≈29m")
        );
        assert!(!wide.contains_key("quota_cache_ttl"));

        let mut narrow = cache_ttl();
        fold_cache_row(
            &mut narrow,
            RowStyle {
                fields: FieldSet::all(),
                percent: PercentStyle::Remaining,
                shape: SidebarShape::new(SidebarLayout::Gauges, 18),
                ..RowStyle::default()
            },
        );
        assert_eq!(
            narrow.get("quota_cache").map(String::as_str),
            Some("cache 95.2%")
        );
        assert_eq!(
            narrow.get("quota_cache_ttl").map(String::as_str),
            Some("ttl≈29m")
        );

        let mut cache_only = cache_ttl();
        fold_cache_row(
            &mut cache_only,
            RowStyle {
                fields: FieldSet::parse("cache").unwrap(),
                percent: PercentStyle::Remaining,
                shape: SidebarShape::new(SidebarLayout::Gauges, 26),
                ..RowStyle::default()
            },
        );
        assert_eq!(
            cache_only.get("quota_cache").map(String::as_str),
            Some("cache 95.2%")
        );
        assert!(cache_only.contains_key("quota_cache_ttl"));

        let mut packed = cache_ttl();
        fold_cache_row(
            &mut packed,
            RowStyle::new(
                PercentStyle::Remaining,
                SidebarShape::from(SidebarLayout::Packed),
            ),
        );
        assert_eq!(
            packed.get("quota_cache").map(String::as_str),
            Some("cache 95.2%")
        );
        assert!(packed.contains_key("quota_cache_ttl"));
    }

    /// `no cached` stays on `$quota_cache_state` even when the joined text
    /// would fit. Concatenating it into `$quota_cache` would share the line
    /// and lose the amber warning; gauges puts the two tokens on one row.
    #[test]
    fn gauges_do_not_fold_no_cached_into_the_cache_token() {
        let mut tokens = BTreeMap::from([
            ("quota_cache".to_string(), "cache 70.7%".to_string()),
            ("quota_cache_state".to_string(), "no cached".to_string()),
        ]);
        fold_cache_row(
            &mut tokens,
            RowStyle {
                fields: FieldSet::all(),
                percent: PercentStyle::Remaining,
                shape: SidebarShape::new(SidebarLayout::Gauges, 36),
                ..RowStyle::default()
            },
        );
        assert_eq!(
            tokens.get("quota_cache").map(String::as_str),
            Some("cache 70.7%")
        );
        assert_eq!(
            tokens.get("quota_cache_state").map(String::as_str),
            Some("no cached")
        );
    }

    /// `packed` and `stacked` keep the plain uncoloured name they have always
    /// published, and the used percent they have always printed, whatever the
    /// context value and whichever percent style the windows are drawn with.
    #[test]
    fn packed_and_stacked_keep_publishing_the_plain_context_token() {
        for layout in [
            crate::cli::SidebarLayout::Packed,
            crate::cli::SidebarLayout::Stacked,
        ] {
            for percent in [PercentStyle::Remaining, PercentStyle::Used] {
                let mut tokens = BTreeMap::new();
                apply_context(
                    &mut tokens,
                    &ContextUsage::new(85.0).unwrap(),
                    0,
                    RowStyle::new(percent, SidebarShape::from(layout)),
                );
                assert_eq!(
                    tokens.get("quota_context").map(String::as_str),
                    Some("context 85%"),
                    "{layout:?} {percent:?}"
                );
                for name in [
                    "quota_context_normal",
                    "quota_context_warning",
                    "quota_context_danger",
                ] {
                    assert!(!tokens.contains_key(name), "{layout:?} wrote {name}");
                }
            }
        }
    }

    /// The three context names are three more slots against Herdr's sixteen,
    /// even though at most one of them is ever filled.
    #[test]
    fn a_full_gauges_pane_stays_inside_herdr_metadata_cap() {
        let gauges = SidebarShape::from(crate::cli::SidebarLayout::Gauges);
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Claude,
            vec![
                crate::model::UsageWindow::new(
                    crate::model::WindowKind::FiveHour,
                    20.0,
                    Some(crate::model::ResetAt::from_unix_seconds(18_000)),
                )
                .unwrap(),
                crate::model::UsageWindow::new(
                    crate::model::WindowKind::Weekly,
                    30.0,
                    Some(crate::model::ResetAt::from_unix_seconds(183_600)),
                )
                .unwrap(),
                crate::model::UsageWindow::new(
                    crate::model::WindowKind::WeeklyScoped,
                    40.0,
                    Some(crate::model::ResetAt::from_unix_seconds(183_600)),
                )
                .unwrap()
                .with_source_window("Fab", None),
            ],
            0,
        )
        .with_context(Some(
            crate::model::ContextUsage::new(85.0)
                .unwrap()
                .with_cache(Some(
                    crate::model::CacheUsage::from_token_counts(100, 800, 100)
                        .unwrap()
                        .with_ttl_estimate(3_600, 0)
                        .with_session_totals(
                            crate::model::CacheTotals::from_token_counts(100, 800, 100),
                            "session-1",
                            1,
                        ),
                )),
        ));
        let values = MetadataTokens::from_snapshot_for_session(
            &snapshot,
            0,
            None,
            crate::cli::PercentStyle::default(),
            gauges,
        );
        let desired = desired_tokens(&values, "prompt", gauges);
        assert!(desired.contains_key("quota_context_danger"));
        // The scoped row is part of the worst case, not an optional extra.
        assert!(
            desired.contains_key("quota_week_scoped_normal"),
            "{desired:?}"
        );
        let pane = AgentPane {
            pane_id: "w1:p1".to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Claude,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens: BTreeMap::new(),
            status: AgentStatus::Idle,
            focused: false,
        };
        let names = metadata_report_names(&pane, &desired);
        assert!(names.len() <= MAX_METADATA_TOKENS, "{names:?}");
    }

    #[test]
    fn exact_context_without_cache_clears_stale_cache_diagnostics() {
        let mut tokens = BTreeMap::from([
            ("quota_context".to_string(), "context 99%".to_string()),
            ("quota_cache".to_string(), "cache 95.0%".to_string()),
            ("quota_cache_ttl".to_string(), "ttl≈1h".to_string()),
        ]);
        apply_context(
            &mut tokens,
            &ContextUsage::new(12.0).unwrap(),
            0,
            RowStyle::default(),
        );
        assert_eq!(
            tokens.get("quota_context").map(String::as_str),
            Some("context 12%")
        );
        assert!(!tokens.contains_key("quota_cache"));
        assert!(!tokens.contains_key("quota_cache_ttl"));
    }

    /// Hermes has a cache ratio and no context percentage: the cache rows are
    /// written on their own and no context row appears.
    #[test]
    fn cache_without_context_writes_only_the_cache_rows() {
        let cache = CacheUsage::from_token_counts(10, 290, 0)
            .unwrap()
            .with_ttl_estimate(1_800, 1_000);
        let mut tokens = BTreeMap::new();
        apply_cache(&mut tokens, Some(&cache), 1_120);
        assert_eq!(
            (
                tokens.get("quota_cache").map(String::as_str),
                tokens.get("quota_cache_ttl").map(String::as_str),
            ),
            (Some("cache 96.7%"), Some("ttl≈28m"))
        );
        assert!(!tokens.contains_key("quota_context"));
        apply_cache(&mut tokens, Some(&cache), 2_800);
        assert!(!tokens.contains_key("quota_cache_ttl"));
        assert_eq!(
            tokens.get("quota_cache_state").map(String::as_str),
            Some("no cached")
        );
    }

    #[test]
    fn stale_metadata_tokens_are_reported_for_cleanup_with_new_cache_rows() {
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Claude,
            vec![
                crate::model::UsageWindow::new(crate::model::WindowKind::FiveHour, 20.0, None)
                    .unwrap(),
                crate::model::UsageWindow::new(crate::model::WindowKind::Weekly, 30.0, None)
                    .unwrap(),
            ],
            0,
        )
        .with_context(Some(
            crate::model::ContextUsage::new(42.0)
                .unwrap()
                .with_cache(Some(
                    crate::model::CacheUsage::from_token_counts(100, 800, 100)
                        .unwrap()
                        .with_ttl_estimate(3_600, 0)
                        .with_session_totals(
                            crate::model::CacheTotals::from_token_counts(100, 800, 100),
                            "session-1",
                            1,
                        ),
                )),
        ));
        let desired = desired_tokens(
            &MetadataTokens::from_snapshot(&snapshot, 0),
            "prompt",
            SidebarShape::default(),
        );
        let mut tokens = desired.clone();
        tokens.insert("quota_summary".to_string(), "old".to_string());
        tokens.insert("quota_status".to_string(), "OK".to_string());
        tokens.insert("quota_badge".to_string(), "[C]".to_string());
        tokens.insert("quota_session".to_string(), "old".to_string());
        let pane = AgentPane {
            pane_id: "w1:p1".to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Claude,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens,
            status: AgentStatus::Idle,
            focused: false,
        };
        let names = metadata_report_names(&pane, &desired);
        assert!(names.len() <= MAX_METADATA_TOKENS);
        assert!(names.contains(&"quota_cache"));
        assert!(names.contains(&"quota_cache_ttl"));
        assert!(names.contains(&"quota_summary"));
        assert!(names.contains(&"quota_status"));
        assert!(names.contains(&"quota_badge"));
        assert!(names.contains(&"quota_session"));
    }

    #[test]
    fn working_agent_detection_handles_herdr_agent_list_shape() {
        let value = json!({"result": {"agents": [
            {"agent": "claude", "agent_status": "working"},
            {"agent": "codex", "agent_status": "idle"},
            {"agent": "opencode", "agent_status": "working"}
        ]}});
        assert_eq!(working_providers_from(&value), vec![Provider::Claude]);
    }

    #[test]
    fn one_agent_inventory_deduplicates_working_providers() {
        let value = json!({"result": {"agents": [
            {"agent": "codex", "agent_status": "working"},
            {"agent_session": {"agent": "codex"}, "status": "working"},
            {"agent": "claude", "agent_status": "idle"}
        ]}});
        assert_eq!(working_providers_from(&value), vec![Provider::Codex]);
    }

    #[test]
    fn extracts_latest_agy_prompt_instead_of_status_line() {
        let text = "> older\nHello\n> hi\nHello!\n> Accept-edits mode: file edits auto-approved\n";
        assert_eq!(extract_topic(text, Harness::Agy).as_deref(), Some("hi"));
    }

    #[test]
    fn extracts_latest_claude_prompt_and_skips_clear_command() {
        let text = "❯ /clear\n❯ hi\n⏺ Hi! What can I help with?\n❯\n";
        assert_eq!(extract_topic(text, Harness::Claude).as_deref(), Some("hi"));
    }

    #[test]
    fn ignores_codex_default_prompt_placeholder() {
        assert_eq!(
            extract_topic("› Ask Codex to do anything\n", Harness::Codex),
            None
        );
    }

    #[test]
    fn ignores_ai_status_title_as_a_topic() {
        let value = json!({
            "pane_id": "w1:p1",
            "agent": "grok",
            "terminal_title_stripped": "Thinking - L7 Learning Reset"
        });
        let mut panes = Vec::new();
        collect_agent_panes(&value, &mut panes);
        assert_eq!(panes[0].topic, "");
    }

    #[test]
    fn a_missing_five_hour_window_without_context_keeps_week_on_the_limits_row() {
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Claude,
            vec![crate::model::UsageWindow::new(
                crate::model::WindowKind::Weekly,
                31.0,
                Some(crate::model::ResetAt::from_unix_seconds(183_600)),
            )
            .unwrap()],
            0,
        );
        let desired = desired_tokens(
            &MetadataTokens::from_snapshot(&snapshot, 0),
            "prompt",
            SidebarShape::default(),
        );
        assert!(!desired.contains_key("quota_5h_unknown"));
        assert!(!desired.contains_key("quota_5h_normal"));
        assert!(!desired.contains_key("quota_5h_label"));
        assert!(desired.contains_key("quota_week_normal"));
        assert!(!desired.contains_key("quota_week_inline_normal"));
    }

    /// A scoped weekly cap is legitimately absent most of the time — not
    /// every account or model has one, and it never carries over from a
    /// prior observation the way 5h/7d do. Absence must publish nothing, not
    /// an empty or stale row.
    #[test]
    fn an_absent_scoped_weekly_window_publishes_no_row() {
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Claude,
            vec![crate::model::UsageWindow::new(
                crate::model::WindowKind::Weekly,
                31.0,
                Some(crate::model::ResetAt::from_unix_seconds(183_600)),
            )
            .unwrap()],
            0,
        );
        let desired = desired_tokens(
            &MetadataTokens::from_snapshot(&snapshot, 0),
            "prompt",
            SidebarShape::default(),
        );
        assert!(
            !desired
                .keys()
                .any(|name| name.starts_with("quota_week_scoped")),
            "{desired:?}"
        );
    }

    #[test]
    fn a_scoped_weekly_window_publishes_its_own_row_named_by_model() {
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Claude,
            vec![
                crate::model::UsageWindow::new(
                    crate::model::WindowKind::FiveHour,
                    10.0,
                    Some(crate::model::ResetAt::from_unix_seconds(3_600)),
                )
                .unwrap(),
                crate::model::UsageWindow::new(
                    crate::model::WindowKind::Weekly,
                    31.0,
                    Some(crate::model::ResetAt::from_unix_seconds(183_600)),
                )
                .unwrap(),
                crate::model::UsageWindow::new(crate::model::WindowKind::WeeklyScoped, 92.0, None)
                    .unwrap()
                    .with_source_window("Fab", None),
            ],
            0,
        );
        let desired = desired_tokens(
            &MetadataTokens::from_snapshot(&snapshot, 0),
            "prompt",
            SidebarShape::default(),
        );
        assert!(
            desired
                .get("quota_week_scoped_danger")
                .is_some_and(|value| value.contains("Fab")),
            "{desired:?}"
        );
        // Untouched by the account-wide weekly row beside it.
        assert!(desired.contains_key("quota_week_normal"));
    }

    #[test]
    fn empty_five_hour_without_context_keeps_week_on_the_limits_row() {
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Codex,
            vec![crate::model::UsageWindow::new(
                crate::model::WindowKind::Weekly,
                31.0,
                Some(crate::model::ResetAt::from_unix_seconds(183_600)),
            )
            .unwrap()],
            0,
        );
        let desired = desired_tokens(
            &MetadataTokens::from_snapshot(&snapshot, 0),
            "prompt",
            SidebarShape::default(),
        );
        assert!(!desired.contains_key("quota_5h_normal"));
        assert!(!desired.contains_key("quota_5h_label"));
        assert!(desired.contains_key("quota_week_normal"));
        assert!(!desired.contains_key("quota_week_inline_normal"));
    }

    #[test]
    fn present_five_hour_keeps_week_off_the_context_row() {
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Codex,
            vec![
                crate::model::UsageWindow::new(
                    crate::model::WindowKind::FiveHour,
                    5.0,
                    Some(crate::model::ResetAt::from_unix_seconds(14_820)),
                )
                .unwrap(),
                crate::model::UsageWindow::new(
                    crate::model::WindowKind::Weekly,
                    1.0,
                    Some(crate::model::ResetAt::from_unix_seconds(183_600)),
                )
                .unwrap(),
            ],
            0,
        );
        let desired = desired_tokens(
            &MetadataTokens::from_snapshot(&snapshot, 0),
            "prompt",
            SidebarShape::default(),
        );
        assert_eq!(
            desired.get("quota_5h_normal").map(String::as_str),
            Some("5h 95% 4h07m")
        );
        assert_eq!(
            desired.get("quota_week_normal").map(String::as_str),
            Some("7d 99% 2d3h")
        );
        assert!(!desired.contains_key("quota_5h"));
        assert!(!desired.contains_key("quota_5h_label"));
        assert!(!desired.contains_key("quota_5h_eta"));
        assert!(!desired.contains_key("quota_week"));
        assert!(!desired.contains_key("quota_week_inline_normal"));
        assert!(!desired.contains_key("quota_week_inline_warning"));
        assert!(!desired.contains_key("quota_week_inline_danger"));
    }

    #[test]
    fn folding_week_onto_context_clears_limits_week_styles() {
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Grok,
            vec![crate::model::UsageWindow::new(
                crate::model::WindowKind::Weekly,
                25.0,
                Some(crate::model::ResetAt::from_unix_seconds(183_600)),
            )
            .unwrap()],
            0,
        )
        .with_context(Some(crate::model::ContextUsage::new(42.0).unwrap()));
        let desired = desired_tokens(
            &MetadataTokens::from_snapshot(&snapshot, 0),
            "prompt",
            SidebarShape::default(),
        );
        let mut tokens = desired.clone();
        tokens.remove("quota_week_inline_normal");
        tokens.insert("quota_week_normal".to_string(), "7d 75% 5d0h".to_string());
        let pane = AgentPane {
            pane_id: "w1:p1".to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Grok,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens,
            status: AgentStatus::Idle,
            focused: false,
        };
        assert!(!metadata_matches(&pane.tokens, &desired));
        let names = metadata_report_names(&pane, &desired);
        assert!(names.contains(&"quota_week_normal"));
        assert!(names.contains(&"quota_week_inline_normal"));
        assert!(!desired.contains_key("quota_week_normal"));
        assert!(names.len() <= MAX_METADATA_TOKENS);
    }

    #[test]
    fn switching_into_a_five_hour_window_clears_inline_week() {
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Codex,
            vec![
                crate::model::UsageWindow::new(
                    crate::model::WindowKind::FiveHour,
                    5.0,
                    Some(crate::model::ResetAt::from_unix_seconds(14_820)),
                )
                .unwrap(),
                crate::model::UsageWindow::new(
                    crate::model::WindowKind::Weekly,
                    1.0,
                    Some(crate::model::ResetAt::from_unix_seconds(183_600)),
                )
                .unwrap(),
            ],
            0,
        );
        let desired = desired_tokens(
            &MetadataTokens::from_snapshot(&snapshot, 0),
            "prompt",
            SidebarShape::default(),
        );
        let mut tokens = desired.clone();
        tokens.insert("quota_week_inline_normal".to_string(), "7d 99%".to_string());
        let pane = AgentPane {
            pane_id: "w1:p1".to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness: Harness::Codex,
            session: None,
            session_summary: String::new(),
            agy_conversation: None,
            topic: String::new(),
            tokens,
            status: AgentStatus::Idle,
            focused: false,
        };
        assert!(!metadata_matches(&pane.tokens, &desired));
        let names = metadata_report_names(&pane, &desired);
        assert!(names.contains(&"quota_week_inline_normal"));
        assert!(names.contains(&"quota_week_normal"));
        assert!(names.len() <= MAX_METADATA_TOKENS);
    }

    #[test]
    fn a_narrow_sidebar_with_a_known_model_keeps_headroom() {
        let mut tokens = BTreeMap::from([
            ("quota_provider".to_string(), "Grok".to_string()),
            (HEADROOM_TOKEN.to_string(), "086".to_string()),
        ]);
        apply_identity(
            &mut tokens,
            &PaneIdentity {
                provider: "Grok".to_string(),
                model: "grok-4.6".to_string(),
            },
            18,
            VendorRow::Flat,
        );
        assert!(!tokens.contains_key("quota_provider"));
        assert_eq!(tokens.get(HEADROOM_TOKEN).map(String::as_str), Some("086"));
    }

    #[test]
    fn stripping_account_quota_keeps_session_fields() {
        let mut tokens = BTreeMap::from([
            ("quota_provider".to_string(), "Grok".to_string()),
            (
                "quota_provider_model".to_string(),
                "Grok/grok-4.6".to_string(),
            ),
            ("quota_model".to_string(), "grok-4.6".to_string()),
            ("quota_week_inline_normal".to_string(), "7d 87%".to_string()),
            (
                "quota_share_week_inline_normal".to_string(),
                "7d 87%".to_string(),
            ),
            ("quota_context".to_string(), "cx 79%".to_string()),
            (HEADROOM_TOKEN.to_string(), "087".to_string()),
        ]);
        strip_account_quota_tokens(&mut tokens);
        assert!(!tokens.contains_key("quota_week_inline_normal"));
        assert!(!tokens.contains_key("quota_share_week_inline_normal"));
        assert_eq!(
            tokens.get("quota_provider").map(String::as_str),
            Some("Grok")
        );
        assert_eq!(tokens.get(HEADROOM_TOKEN).map(String::as_str), Some("087"));
        assert_eq!(
            tokens.get("quota_model").map(String::as_str),
            Some("grok-4.6")
        );
        assert_eq!(
            tokens.get("quota_provider_model").map(String::as_str),
            Some("Grok/grok-4.6")
        );
    }

    #[test]
    fn nested_share_windows_match_the_snapshot_without_drift() {
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Grok,
            vec![crate::model::UsageWindow::new(
                crate::model::WindowKind::Weekly,
                25.0,
                Some(crate::model::ResetAt::from_unix_seconds(183_600)),
            )
            .unwrap()],
            0,
        )
        .with_context(Some(crate::model::ContextUsage::new(42.0).unwrap()));
        let values = MetadataTokens::from_snapshot(&snapshot, 0);
        let shape = SidebarShape::default();
        let mut current = desired_tokens(&values, "", shape);
        promote_shared_quota(&mut current);
        assert!(
            current.keys().any(|name| name.starts_with("quota_share_")),
            "{current:?}"
        );
        assert!(
            !quota_rows_have_drifted(&current, &values, shape),
            "share tokens must compare equal to the snapshot's quota_* windows"
        );
    }

    #[test]
    fn publishes_exactly_one_styled_variant_for_each_window() {
        let mut tokens = BTreeMap::new();
        insert_severity_token(
            &mut tokens,
            "quota_week",
            "25%",
            Some(crate::model::Severity::Warning),
        );
        assert_eq!(
            tokens.get("quota_week_warning").map(String::as_str),
            Some("25%")
        );
        assert!(!tokens.contains_key("quota_week_normal"));
        assert!(!tokens.contains_key("quota_week_caution"));
        assert!(!tokens.contains_key("quota_week_danger"));
    }

    #[test]
    fn extracts_latest_grok_user_prompt_instead_of_ai_output() {
        let text = "❯ /goal 你在 ti 工作区接手 L7\n先读计划与权威文档，再按七步做 L7 盘点与设计。\n◇ Ran 1 subagent\n计划已读。先冻结坐标并读材料。\n";
        assert_eq!(
            extract_topic(text, Harness::Grok).as_deref(),
            Some("/goal 你在 ti 工作区接手 L7")
        );
    }

    #[test]
    fn grok_build_help_rows_are_not_topics() {
        assert_eq!(extract_topic("❯ /login\n", Harness::Grok), None);
        assert_eq!(
            extract_topic(
                "❯ /login                         Log in or re-authenticate with your account\n",
                Harness::Grok
            ),
            None
        );
    }

    // `recent` and `recent-unwrapped` rebuild the pane's wrapped scrollback,
    // which repaints it: one read, one visible scroll for the user.
    #[test]
    fn topic_reads_never_rebuild_a_pane_scrollback() {
        let args = topic_read_args("w1:p1");
        assert!(args.contains(&"visible"));
        assert!(!args.contains(&"recent"));
        assert!(!args.contains(&"recent-unwrapped"));
    }

    #[test]
    fn truncates_topics_without_splitting_utf8() {
        let topic = truncate_topic(&"你好".repeat(50));
        assert!(topic.ends_with('…'));
        assert!(topic.chars().count() <= 78);
    }
}
