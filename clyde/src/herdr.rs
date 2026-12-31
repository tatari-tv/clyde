//! Which Claude sessions are open in herdr right now, and in which workspace and tab.
//!
//! clyde only reads: it runs `herdr api snapshot` at query time and stores nothing. The data is for
//! display and for `session ls --herdr`; it never affects which session is resumed or moved.

use std::collections::BTreeMap;
use std::fmt;
use std::io::ErrorKind;
use std::process::{Command, Output};
use std::time::Duration;

use colored::Colorize;
use eyre::Result;
use log::debug;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sessions::{SearchResults, SessionRecord};

/// A healthy snapshot takes milliseconds, so this only bounds a hung herdr.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(2);

const SNAPSHOT_LABEL: &str = "herdr api snapshot";

/// herdr's agent name for Claude Code.
const CLAUDE: &str = "claude";

/// `agent_session.kind` when `value` is a session id.
const SESSION_ID_KIND: &str = "id";

/// `error.code` herdr puts on stderr, with exit status 1, when no server answers on its socket.
const SERVER_NOT_RUNNING: &str = "server_not_running";

/// The JSON key added to a listed session that is open in herdr.
const JSON_KEY: &str = "herdr";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct HerdrLocation {
    pub(crate) workspace: String,
    pub(crate) tab: String,
}

/// One parsed snapshot. The default value is "nothing is open", which adds no labels.
#[derive(Debug, Default)]
pub(crate) struct HerdrIndex {
    /// Every tab and workspace label, including those with no Claude session in them.
    labels: Vec<String>,
    /// Session id to every distinct place it is open, in the snapshot's pane order.
    sessions: BTreeMap<String, Vec<HerdrLocation>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HerdrError {
    /// herdr is not installed, or no server is running. Normal on a host that does not use it.
    Unavailable(String),
    /// herdr is there, but did not give a usable snapshot.
    Failed(String),
}

impl HerdrError {
    /// The cause goes into one terminal line and may quote herdr's output.
    fn failed(cause: impl fmt::Display) -> Self {
        Self::Failed(cause.to_string().replace(char::is_control, " ").trim().to_string())
    }
}

impl fmt::Display for HerdrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(cause) | Self::Failed(cause) => f.write_str(cause),
        }
    }
}

impl std::error::Error for HerdrError {}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Match {
    NoSuchLabel,
    /// Ids open under a matching tab or workspace. Empty when no Claude session is open there.
    Sessions(Vec<String>),
}

#[derive(Deserialize)]
struct Response {
    result: ResponseResult,
}

#[derive(Deserialize)]
struct ResponseResult {
    snapshot: Snapshot,
}

#[derive(Deserialize)]
struct Snapshot {
    workspaces: Vec<Workspace>,
    tabs: Vec<Tab>,
    panes: Vec<Pane>,
}

#[derive(Deserialize)]
struct Workspace {
    workspace_id: String,
    label: String,
}

#[derive(Deserialize)]
struct Tab {
    tab_id: String,
    label: String,
}

#[derive(Deserialize)]
struct Pane {
    pane_id: String,
    workspace_id: String,
    tab_id: String,
    agent: Option<String>,
    agent_session: Option<AgentSession>,
}

#[derive(Deserialize)]
struct AgentSession {
    agent: String,
    kind: String,
    value: String,
}

#[derive(Deserialize)]
struct ErrorResponse {
    error: ErrorBody,
}

#[derive(Deserialize)]
struct ErrorBody {
    code: String,
    message: Option<String>,
}

impl HerdrIndex {
    fn parse(json: &[u8]) -> Result<Self, HerdrError> {
        let response: Response = serde_json::from_slice(json)
            .map_err(|e| HerdrError::failed(format!("{SNAPSHOT_LABEL} printed an unexpected document: {e}")))?;
        let snapshot = response.result.snapshot;
        let workspaces: BTreeMap<&str, &str> = snapshot
            .workspaces
            .iter()
            .map(|w| (w.workspace_id.as_str(), w.label.as_str()))
            .collect();
        let tabs: BTreeMap<&str, &str> = snapshot
            .tabs
            .iter()
            .map(|t| (t.tab_id.as_str(), t.label.as_str()))
            .collect();

        let mut sessions: BTreeMap<String, Vec<HerdrLocation>> = BTreeMap::new();
        for pane in &snapshot.panes {
            let Some(session_id) = open_session_id(pane)? else {
                continue;
            };
            let (Some(workspace), Some(tab)) = (
                workspaces.get(pane.workspace_id.as_str()),
                tabs.get(pane.tab_id.as_str()),
            ) else {
                return Err(HerdrError::failed(format!(
                    "{SNAPSHOT_LABEL} has no tab {:?} or workspace {:?} for pane {:?}",
                    pane.tab_id, pane.workspace_id, pane.pane_id
                )));
            };
            let location = HerdrLocation {
                workspace: workspace.to_string(),
                tab: tab.to_string(),
            };
            let locations = sessions.entry(session_id.to_string()).or_default();
            if !locations.contains(&location) {
                locations.push(location);
            }
        }

        let labels: Vec<String> = workspaces
            .values()
            .chain(tabs.values())
            .map(|l| l.to_string())
            .collect();
        debug!(
            "HerdrIndex::parse: panes={} labels={} open sessions={}",
            snapshot.panes.len(),
            labels.len(),
            sessions.len()
        );
        Ok(Self { labels, sessions })
    }

    /// Case-insensitive, whole-label comparison: default tab labels are numbers, and a substring
    /// `1` would also match `10`.
    pub(crate) fn matching(&self, name: &str) -> Match {
        let name = name.to_lowercase();
        let is_match = |label: &str| label.to_lowercase() == name;
        if !self.labels.iter().any(|label| is_match(label)) {
            return Match::NoSuchLabel;
        }
        Match::Sessions(
            self.sessions
                .iter()
                .filter(|(_, locations)| locations.iter().any(|l| is_match(&l.workspace) || is_match(&l.tab)))
                .map(|(id, _)| id.clone())
                .collect(),
        )
    }

    /// `workspace/tab` for every place the session is open. Labels are user-set text, so control
    /// characters are dropped before they reach a terminal.
    pub(crate) fn terminal_label(&self, session_id: &str) -> Option<String> {
        let locations = self.sessions.get(session_id)?;
        let label = locations
            .iter()
            .map(|l| format!("{}/{}", l.workspace, l.tab))
            .collect::<Vec<_>>()
            .join(", ");
        Some(label.replace(char::is_control, ""))
    }

    /// The `ls` array with a `herdr` key on each open session, or `None` when no listed session is
    /// open and the caller should print the records unchanged.
    pub(crate) fn labeled_records(&self, records: &[SessionRecord]) -> Option<Value> {
        self.labeled(records, records.iter(), |value| value)
    }

    /// The `search` object with a `herdr` key on each open hit, or `None` as in
    /// [`Self::labeled_records`].
    pub(crate) fn labeled_hits(&self, results: &SearchResults) -> Option<Value> {
        self.labeled(
            results,
            results.results.iter().map(|h| &h.record),
            |value| &mut value["results"],
        )
    }

    /// `rows` picks the array inside the serialized `value` whose elements line up with `records`.
    /// A value that fails to serialize gives `None`: the caller then prints the original, and that
    /// path reports the error.
    fn labeled<'a, T: Serialize + ?Sized>(
        &self,
        value: &T,
        records: impl Iterator<Item = &'a SessionRecord>,
        rows: impl FnOnce(&mut Value) -> &mut Value,
    ) -> Option<Value> {
        let open: Vec<Option<&Vec<HerdrLocation>>> = records.map(|r| self.sessions.get(&r.session_id)).collect();
        if open.iter().all(Option::is_none) {
            return None;
        }
        let mut json = serde_json::to_value(value).ok()?;
        for (row, locations) in rows(&mut json).as_array_mut()?.iter_mut().zip(open) {
            if let Some(locations) = locations {
                row[JSON_KEY] = serde_json::to_value(locations).ok()?;
            }
        }
        Some(json)
    }
}

/// The session id of a pane that is running Claude now. herdr keeps `agent_session` after Claude
/// exits, so `pane.agent` is what separates an open session from a shell it left behind.
fn open_session_id(pane: &Pane) -> Result<Option<&str>, HerdrError> {
    if pane.agent.as_deref() != Some(CLAUDE) {
        return Ok(None);
    }
    let Some(session) = &pane.agent_session else {
        debug!(
            "open_session_id: pane {:?} runs claude with no session id",
            pane.pane_id
        );
        return Ok(None);
    };
    if session.agent != CLAUDE || session.kind != SESSION_ID_KIND {
        debug!(
            "open_session_id: pane {:?} skipped, agent_session is {:?} {:?}",
            pane.pane_id, session.agent, session.kind
        );
        return Ok(None);
    }
    if session.value.is_empty() {
        return Err(HerdrError::failed(format!(
            "{SNAPSHOT_LABEL} has an empty claude session id for pane {:?}",
            pane.pane_id
        )));
    }
    Ok(Some(&session.value))
}

/// Ask herdr for its live state. herdr picks the socket.
fn snapshot() -> Result<HerdrIndex, HerdrError> {
    let mut cmd = Command::new("herdr");
    cmd.args(["api", "snapshot"]);
    let output = common::proc::run_to_file(SNAPSHOT_LABEL, &mut cmd, SNAPSHOT_TIMEOUT, |e| {
        eyre::Report::new(spawn_error(&e))
    })
    .map_err(|report| {
        report
            .downcast::<HerdrError>()
            .unwrap_or_else(|other| HerdrError::failed(format!("{other:#}")))
    })?;
    read_output(&output)
}

fn spawn_error(e: &std::io::Error) -> HerdrError {
    if e.kind() == ErrorKind::NotFound {
        HerdrError::Unavailable("`herdr` is not on PATH".to_string())
    } else {
        HerdrError::failed(format!("failed to run `herdr`: {e}"))
    }
}

fn read_output(output: &Output) -> Result<HerdrIndex, HerdrError> {
    if output.status.success() {
        return HerdrIndex::parse(&output.stdout);
    }
    if output.status.code() == Some(1)
        && let Ok(response) = serde_json::from_slice::<ErrorResponse>(&output.stderr)
        && response.error.code == SERVER_NOT_RUNNING
    {
        let cause = response
            .error
            .message
            .unwrap_or_else(|| "no herdr server is running".to_string());
        return Err(HerdrError::Unavailable(cause));
    }
    Err(HerdrError::failed(format!(
        "{SNAPSHOT_LABEL} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    )))
}

/// What `ls --herdr <name>` resolved to.
#[derive(Debug)]
pub(crate) struct Found {
    pub(crate) index: HerdrIndex,
    pub(crate) session_ids: Vec<String>,
}

/// The sessions open under the tab or workspace called `name`. Every way of not knowing is an error:
/// an empty listing would read as "no such session" when herdr was never asked.
pub(crate) fn find(name: &str) -> Result<Found> {
    let index = snapshot().map_err(|e| eyre::eyre!("cannot look up {name:?} in herdr: {e}"))?;
    match index.matching(name) {
        Match::NoSuchLabel => eyre::bail!("no herdr tab or workspace is named {name:?}"),
        Match::Sessions(session_ids) => {
            debug!("herdr::find: name={name:?} open sessions={}", session_ids.len());
            Ok(Found { index, session_ids })
        }
    }
}

impl Found {
    /// The stderr line for matched sessions that `records` leaves out, or `None` when all are listed.
    pub(crate) fn unlisted_message(&self, records: &[SessionRecord]) -> Option<String> {
        let unlisted = self
            .session_ids
            .iter()
            .filter(|id| !records.iter().any(|r| &r.session_id == *id))
            .count();
        if unlisted == 0 {
            return None;
        }
        let noun = if unlisted == 1 { "session is" } else { "sessions are" };
        Some(format!(
            "{unlisted} open {noun} not listed: not in the catalog, archived, or removed by another filter or --limit"
        ))
    }
}

/// The labels for a listing of `rows` sessions the user did not ask herdr about. Never fails: with
/// no herdr the listing is simply unlabeled, and a broken herdr also gets one stderr warning, since
/// missing labels with no reason given would read as "not open".
pub(crate) fn labels_for(rows: usize) -> HerdrIndex {
    if rows == 0 {
        return HerdrIndex::default();
    }
    match snapshot() {
        Ok(index) => index,
        Err(HerdrError::Unavailable(cause)) => {
            debug!("labels_for: no herdr labels: {cause}");
            HerdrIndex::default()
        }
        Err(HerdrError::Failed(cause)) => {
            eprintln!("{} no herdr labels: {cause}", "warning:".yellow());
            HerdrIndex::default()
        }
    }
}

#[cfg(test)]
mod tests;
