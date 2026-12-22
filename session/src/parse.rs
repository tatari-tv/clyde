//! Parse discovered transcript files into rolled-up [`ParsedSession`] records.
//!
//! Robustness contract (design doc "Edge Cases"): malformed/partial lines, non-UTF-8 bytes,
//! and Claude JSONL schema drift are skip-and-logged, never fatal. Each line is parsed
//! independently from raw bytes so one bad line never truncates the rest of a transcript.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use log::{debug, trace, warn};
use rayon::prelude::*;
use serde_json::Value;

use crate::model::{Message, ParsedSession, Role, SessionFile, SessionFileKind};

/// Version of the PARSE-DERIVED columns this parser produces. Bumped whenever a new field is mined
/// from the transcript that existing catalog rows cannot already hold, which is what drains the
/// backfill: `Db::upsert_session` skips a row only when its transcript mtime is unchanged AND its
/// stored `parse_version` equals this, so a bump makes every row a one-time backfill candidate and
/// then stops.
///
/// It lives here, beside the parser it versions, for the same reason `SCOPE_VERSION` lives beside
/// the classifier: colocating it with `ENRICH_PROMPT_VERSION` in `sessions::llm` would make a parser
/// change read as a prompt change.
///
/// v1 is `activity_at` (MAX message timestamp), the first parse-derived column to need this gate.
/// A NULL `parse_version` means "written before the gate existed" and is always a candidate.
///
/// v2 re-derives `title`. The derivation gained a first-line rule and a length cap
/// (`session::model::ParsedSession::title`), so every row indexed under v1 carries the old raw-prompt
/// title -- 61 of them over 200 chars on desk.lan, the worst at the full 2,000-char `first_prompt` cap.
/// Bumping here re-offers those rows to the same narrow backfill, which is the whole point of versioning
/// the parse rather than the schema: no migration, no re-read of any transcript beyond the parse the
/// reindex already does, and it self-drains.
///
/// v3 re-derives `first_prompt` and the stored body search row. A subagent hand-back's text now comes
/// from the record's `origin` (`user_text`), not from `message.content`, which wraps the report in
/// harness boilerplate; and a peer record no longer sets `first_prompt` at all. Every row indexed
/// under v2 carries the wrapped text in `sessions_body_fts` (81 live wrapped `first_prompt`s on
/// ripr), and the body search row is stored, not live-parsed, so only a re-offer cleans it. The
/// backfill rebuilds the body row inline and writes `first_prompt` through the same narrow write.
///
/// v4 re-derives the same two for teammate messages that carry no `origin` (`strip_teammate_frame`):
/// v3 read them from `message.content`, so the harness's frame stayed in the body and a teammate's
/// message could become `first_prompt`.
pub const PARSE_VERSION: i64 = 4;

/// Cap on the stored first-prompt (some first prompts paste whole files).
const MAX_FIRST_PROMPT_CHARS: usize = 2_000;
/// Cap on the per-session body indexed for content recall, bounding worst-case storage.
const MAX_BODY_CHARS: usize = 500_000;

/// User-message wrappers that are not genuine prompts (slash-command scaffolding, hook output,
/// injected reminders). The first user text that is *not* one of these becomes `first_prompt`.
const NOISE_PREFIXES: &[&str] = &[
    "<local-command-caveat>",
    "<local-command-stdout>",
    "<local-command-stderr>",
    "<command-name>",
    "<command-message>",
    "<command-args>",
    "<command-stdout>",
    "<system-reminder>",
    "<bash-input>",
    "<bash-stdout>",
    "<bash-stderr>",
    "<user-prompt-submit-hook>",
    "<task-notification>",
    // Skill loading injects the skill body as a user message; it is not a real prompt.
    "Base directory for this skill:",
    // Claude Code injects these as user-role messages when you interrupt a turn.
    "[Request interrupted by user]",
    "[Request interrupted by user for tool use]",
];

/// Group discovered files by parent session id and parse each group into one record.
/// Subagent transcripts roll up into their parent (the `cr` contract).
pub fn parse_sessions(files: &[SessionFile]) -> Vec<ParsedSession> {
    parse_groups(group_files(files))
}

/// Discovered transcript files keyed by parent session id, as [`group_files`] builds them.
pub type SessionGroups<'a> = BTreeMap<String, Vec<&'a SessionFile>>;

/// Bucket discovered files by parent session id: a session's subagent transcripts land in the same
/// group as its parent. Keyed by the id [`parse_groups`] gives the resulting [`ParsedSession`].
pub fn group_files(files: &[SessionFile]) -> SessionGroups<'_> {
    debug!("parse::group_files: files={}", files.len());
    let mut groups = SessionGroups::new();
    for f in files {
        groups.entry(f.group_id.clone()).or_default().push(f);
    }
    groups
}

/// A group's skip-key mtime from a stat of its files, without reading them: the MAX mtime across
/// the group, the same value parsing records as [`ParsedSession::modified`]. `None` when no file
/// stats, which parsing also drops.
pub fn group_modified(files: &[&SessionFile]) -> Option<DateTime<Utc>> {
    files.iter().filter_map(|f| file_mtime(&f.path)).max()
}

/// Parse already-grouped sessions, one record per group.
pub fn parse_groups(groups: SessionGroups<'_>) -> Vec<ParsedSession> {
    debug!("parse::parse_groups: groups={}", groups.len());
    // Groups are independent, so parse them across cores. `collect` into a `Vec` keeps the
    // BTreeMap's session-id order, so callers see the same sequence as the serial loop did.
    let sessions: Vec<ParsedSession> = groups
        .into_par_iter()
        .filter_map(|(gid, group)| parse_group(&gid, &group))
        .collect();
    debug!("parse::parse_groups: parsed {} sessions", sessions.len());
    sessions
}

/// Parse a single, already-identified session from an explicit transcript layout: a `parent`
/// JSONL plus an optional `subagents_dir`. This is the read path enrichment uses to recover a
/// session's high-signal `body` on demand -- either live (parent under `~/.claude/projects`,
/// subagents at `<project>/<id>/subagents`) or archived (both under the Phase 1.5 staged copy).
/// Returns `None` when no readable transcript file exists for the session.
pub fn parse_one(session_id: &str, parent: &Path, subagents_dir: &Path) -> Option<ParsedSession> {
    debug!(
        "parse::parse_one: session_id={} parent={} subagents_dir={}",
        session_id,
        parent.display(),
        subagents_dir.display()
    );
    let files = discover_layout_files(session_id, parent, subagents_dir);
    if files.is_empty() {
        warn!("parse::parse_one: no transcript files for {session_id}");
        return None;
    }
    parse_sessions(&files).into_iter().next()
}

/// Role-labeled per-message iteration over an explicit transcript layout -- the served index
/// space `session_grep`/`session_read` (Phases 6/7) page over. Reuses [`extract_text`] and the
/// [`NOISE_PREFIXES`] filter (via `is_command_noise`) so the yielded messages are EXACTLY what
/// `Acc::append_body` folds into the body-FTS index: noise-wrapped user messages are excluded,
/// empty assistant messages are excluded. Subagent transcripts are included and flagged
/// `subagent: true` (their text is already rolled into the parent's body FTS; excluding them
/// here would make FTS hits grep to zero). Order: parent transcript in file order first, then
/// each subagent file in path order -- the same ordering [`parse_group`] uses for the body
/// roll-up, so a `msg-index` computed here lines up with what search already matched.
pub fn parse_messages(session_id: &str, parent: &Path, subagents_dir: &Path) -> Vec<Message> {
    parse_messages_bounded(session_id, parent, subagents_dir, None).messages
}

/// The role-labeled message stream plus whether it was cut short to honor a byte cap. Returned by
/// [`parse_messages_bounded`]; `truncated` is `true` exactly when trailing messages were dropped
/// because the cumulative message-text bytes reached `max_bytes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedMessages {
    pub messages: Vec<Message>,
    pub truncated: bool,
}

/// Bounded variant of [`parse_messages`]: yields the same role-labeled, noise-excluded message
/// sequence, but stops as soon as the cumulative emitted message-text byte count would exceed
/// `max_bytes` (when `Some`). Each transcript file is STREAMED line-by-line (`BufRead::read_until`
/// on raw bytes, so a non-UTF-8 byte cannot silently truncate the stream) rather than read whole,
/// so a runaway multi-MB transcript stops reading at the cap instead of buffering the entire message
/// Vec first -- the bounded-read requirement the export `--with-body` path depends on. Truncation
/// drops WHOLE trailing messages (never a byte-split of a message's text, which would panic on a
/// char boundary); `truncated` is set when it happens. `None` means unbounded.
pub fn parse_messages_bounded(
    session_id: &str,
    parent: &Path,
    subagents_dir: &Path,
    max_bytes: Option<usize>,
) -> BoundedMessages {
    debug!(
        "parse::parse_messages_bounded: session_id={} parent={} subagents_dir={} max_bytes={:?}",
        session_id,
        parent.display(),
        subagents_dir.display(),
        max_bytes
    );
    let mut files = discover_layout_files(session_id, parent, subagents_dir);
    files.sort_by_key(file_order_key);

    let mut messages = Vec::new();
    let mut emitted_bytes = 0usize;
    let mut truncated = false;
    for f in &files {
        if ingest_file_messages(f, &mut messages, &mut emitted_bytes, max_bytes) {
            truncated = true;
            break;
        }
    }
    debug!(
        "parse::parse_messages_bounded: session_id={} messages={} bytes={} truncated={}",
        session_id,
        messages.len(),
        emitted_bytes,
        truncated
    );
    BoundedMessages { messages, truncated }
}

/// Discover the transcript files for an explicit `(parent, subagents_dir)` layout, unordered.
/// Shared by [`parse_one`] (which re-derives order via [`parse_group`]'s roll-up) and
/// [`parse_messages`] (which orders explicitly via [`file_order_key`]).
fn discover_layout_files(session_id: &str, parent: &Path, subagents_dir: &Path) -> Vec<SessionFile> {
    let mut files: Vec<SessionFile> = Vec::new();
    if parent.is_file() {
        files.push(SessionFile {
            path: parent.to_path_buf(),
            group_id: session_id.to_string(),
            kind: SessionFileKind::Parent,
        });
    }
    if subagents_dir.is_dir() {
        match fs::read_dir(subagents_dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                        files.push(SessionFile {
                            path,
                            group_id: session_id.to_string(),
                            kind: SessionFileKind::Subagent,
                        });
                    }
                }
            }
            Err(e) => warn!(
                "parse::discover_layout_files: failed to read {}: {}",
                subagents_dir.display(),
                e
            ),
        }
    }
    files
}

/// Sort key placing the parent transcript before subagents, subagents ordered by path -- the
/// canonical transcript ordering shared by [`parse_group`]'s body roll-up and [`parse_messages`].
fn file_order_key(f: &SessionFile) -> (bool, PathBuf) {
    (matches!(f.kind, SessionFileKind::Subagent), f.path.clone())
}

/// Stream one transcript file line-by-line, appending role-labeled messages to `out` in file line
/// order, and stop as soon as the cumulative `*emitted` message-text bytes would exceed `max_bytes`
/// (when `Some`). Returns `true` when it stopped early because the cap was reached -- the caller must
/// then not read further files. Reads via `BufRead::read_until(b'\n')` on RAW bytes (never
/// `read_line`, which returns `InvalidData` on the first non-UTF-8 byte and would silently drop the
/// rest of the transcript) so the stream ends only at real EOF or the cap, never buffering the whole
/// file. Tight per-line loop: TRACE, not DEBUG (the call-site iteration entry already logs at DEBUG).
fn ingest_file_messages(
    file: &SessionFile,
    out: &mut Vec<Message>,
    emitted: &mut usize,
    max_bytes: Option<usize>,
) -> bool {
    let subagent = matches!(file.kind, SessionFileKind::Subagent);
    let handle = match fs::File::open(&file.path) {
        Ok(f) => f,
        Err(e) => {
            warn!(
                "parse::ingest_file_messages: failed to open {}: {}",
                file.path.display(),
                e
            );
            return false;
        }
    };
    let mut reader = BufReader::new(handle);
    let mut line: Vec<u8> = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => return false, // clean EOF, cap not reached
            Ok(_) => {}
            Err(e) => {
                warn!(
                    "parse::ingest_file_messages: read error in {}: {}",
                    file.path.display(),
                    e
                );
                return false;
            }
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.is_empty() {
            continue;
        }
        let v: Value = match serde_json::from_slice(&line) {
            Ok(v) => v,
            Err(e) => {
                trace!(
                    "parse::ingest_file_messages: skipping malformed line in {}: {}",
                    file.path.display(),
                    e
                );
                continue;
            }
        };
        let message = match v.get("type").and_then(Value::as_str) {
            Some("user") => {
                let UserText { text, peer } = user_text(&v);
                let trimmed = text.trim();
                if peer {
                    if trimmed.is_empty() {
                        continue;
                    }
                } else if is_command_noise(trimmed) {
                    continue;
                }
                Message {
                    role: Role::User,
                    text: trimmed.to_string(),
                    subagent,
                }
            }
            Some("assistant") => {
                let text = extract_text(v.get("message").and_then(|m| m.get("content")));
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                Message {
                    role: Role::Assistant,
                    text: trimmed.to_string(),
                    subagent,
                }
            }
            _ => continue,
        };
        // Honor the cap BEFORE pushing: a message that would carry the running total past the cap is
        // dropped whole (with every message after it), and truncation is signalled to the caller.
        if let Some(cap) = max_bytes
            && *emitted + message.text.len() > cap
        {
            trace!(
                "parse::ingest_file_messages: cap {} reached at {} bytes; dropping trailing messages",
                cap, *emitted
            );
            return true;
        }
        *emitted += message.text.len();
        trace!(
            "parse::ingest_file_messages: role={:?} subagent={} len={} total={}",
            message.role,
            subagent,
            message.text.len(),
            *emitted
        );
        out.push(message);
    }
}

fn parse_group(group_id: &str, files: &[&SessionFile]) -> Option<ParsedSession> {
    trace!("parse::parse_group: group_id={} files={}", group_id, files.len());
    let mut acc = Acc::new(group_id);
    // Parents before subagents so project_dir is derived from the canonical location.
    let mut ordered: Vec<&SessionFile> = files.to_vec();
    ordered.sort_by_key(|f| file_order_key(f));
    for f in &ordered {
        acc.ingest_file(f);
    }
    acc.finalize()
}

struct Acc {
    session_id: String,
    cwd: Option<PathBuf>,
    project_dir: Option<PathBuf>,
    git_branch: Option<String>,
    ai_title: Option<String>,
    first_prompt: Option<String>,
    command_name: Option<String>,
    model: Option<String>,
    n_msgs: usize,
    created: Option<DateTime<Utc>>,
    /// MAX message `timestamp`, the mirror of [`Self::created`]'s MIN over the same parsed value.
    /// This is REAL activity time, unlike `modified`, which is filesystem mtime and resets on a
    /// Syncthing sync, a restore, or a `cp -r`.
    activity: Option<DateTime<Utc>>,
    modified: Option<DateTime<Utc>>,
    body: String,
    body_chars: usize,
    paths: Vec<PathBuf>,
}

impl Acc {
    fn new(group_id: &str) -> Self {
        Self {
            session_id: group_id.to_string(),
            cwd: None,
            project_dir: None,
            git_branch: None,
            ai_title: None,
            first_prompt: None,
            command_name: None,
            model: None,
            n_msgs: 0,
            created: None,
            activity: None,
            modified: None,
            body: String::new(),
            body_chars: 0,
            paths: Vec::new(),
        }
    }

    fn ingest_file(&mut self, file: &SessionFile) {
        self.paths.push(file.path.clone());

        if matches!(file.kind, SessionFileKind::Parent) && self.project_dir.is_none() {
            self.project_dir = file.path.parent().map(Path::to_path_buf);
        }
        if let Some(mtime) = file_mtime(&file.path) {
            self.modified = Some(self.modified.map_or(mtime, |cur| cur.max(mtime)));
        }

        let bytes = match fs::read(&file.path) {
            Ok(b) => b,
            Err(e) => {
                warn!("parse: failed to read {}: {}", file.path.display(), e);
                return;
            }
        };
        for line in bytes.split(|&b| b == b'\n') {
            if line.is_empty() {
                continue;
            }
            match serde_json::from_slice::<Value>(line) {
                Ok(v) => self.ingest_line(&v),
                Err(e) => trace!("parse: skipping malformed line in {}: {}", file.path.display(), e),
            }
        }
    }

    fn ingest_line(&mut self, v: &Value) {
        if self.cwd.is_none()
            && let Some(c) = v.get("cwd").and_then(Value::as_str)
            && !c.is_empty()
        {
            self.cwd = Some(PathBuf::from(c));
        }
        if self.git_branch.is_none()
            && let Some(b) = v.get("gitBranch").and_then(Value::as_str)
            && !b.is_empty()
        {
            self.git_branch = Some(b.to_string());
        }
        if let Some(dt) = v.get("timestamp").and_then(Value::as_str).and_then(parse_ts) {
            self.created = Some(self.created.map_or(dt, |cur| cur.min(dt)));
            // MAX beside the MIN, from the same parsed value: `created` is when the session started,
            // `activity` is when it last did anything. Folding both here is what makes this cost
            // nothing -- the timestamp is already parsed.
            self.activity = Some(self.activity.map_or(dt, |cur| cur.max(dt)));
        }

        match v.get("type").and_then(Value::as_str) {
            Some("ai-title") => {
                if let Some(t) = v.get("aiTitle").and_then(Value::as_str) {
                    let t = t.trim();
                    if !t.is_empty() {
                        self.ai_title = Some(t.to_string());
                    }
                }
            }
            Some("user") => {
                self.n_msgs += 1;
                let UserText { text, peer } = user_text(v);
                let trimmed = text.trim();
                if peer {
                    // A peer record is never a human prompt: it feeds the body, not first_prompt or
                    // command_name, and its text is not subject to the command-noise filter.
                    if !trimmed.is_empty() {
                        self.append_body(trimmed);
                    }
                } else {
                    if let Some(cmd) = extract_command_name(trimmed) {
                        self.command_name = Some(cmd); // last meaningful command wins
                    }
                    if !is_command_noise(trimmed) {
                        if self.first_prompt.is_none() {
                            self.first_prompt = Some(cap_chars(trimmed, MAX_FIRST_PROMPT_CHARS));
                        }
                        self.append_body(trimmed);
                    }
                }
            }
            Some("assistant") => {
                self.n_msgs += 1;
                if let Some(m) = v.get("message").and_then(|m| m.get("model")).and_then(Value::as_str)
                    && !m.is_empty()
                {
                    self.model = Some(m.to_string());
                }
                let text = extract_text(v.get("message").and_then(|m| m.get("content")));
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    self.append_body(trimmed);
                }
            }
            _ => {}
        }
    }

    fn append_body(&mut self, text: &str) {
        if self.body_chars >= MAX_BODY_CHARS {
            return;
        }
        if !self.body.is_empty() {
            self.body.push('\n');
            self.body_chars += 1;
        }
        self.body.push_str(text);
        self.body_chars += text.chars().count();
    }

    fn finalize(self) -> Option<ParsedSession> {
        let project_dir = self
            .project_dir
            .or_else(|| self.paths.first().and_then(|p| project_dir_from_subagent(p)))?;
        let modified = match self.modified {
            Some(m) => m,
            None => {
                warn!("parse: session {} has no stat-able file; dropping", self.session_id);
                return None;
            }
        };
        Some(ParsedSession {
            session_id: self.session_id,
            cwd: self.cwd,
            project_dir,
            ai_title: self.ai_title,
            first_prompt: self.first_prompt,
            command_name: self.command_name,
            git_branch: self.git_branch,
            model: self.model,
            n_msgs: self.n_msgs,
            created: self.created,
            activity_at: self.activity,
            modified,
            body: self.body,
            jsonl_paths: self.paths,
        })
    }
}

/// Subagent path `<projects>/<slug>/<uuid>/subagents/x.jsonl` → `<projects>/<slug>`.
fn project_dir_from_subagent(path: &Path) -> Option<PathBuf> {
    path.ancestors().nth(3).map(Path::to_path_buf)
}

fn file_mtime(path: &Path) -> Option<DateTime<Utc>> {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .map(DateTime::<Utc>::from)
        .ok()
}

fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s).ok().map(|d| d.with_timezone(&Utc))
}

/// The text of one `type:"user"` record, plus whether it came from a peer (agent-to-agent) record.
struct UserText {
    text: String,
    peer: bool,
}

/// Prefix of the one-line frame the harness puts before a hand-back report in `origin.body`.
const HANDBACK_FRAME_PREFIX: &str = "[Subagent hand-back]";

/// First line of the frame the harness puts around a message from another agent.
const PEER_FRAME_HEAD: &str = "Another Claude session sent a message:\n";
const TEAMMATE_OPEN: &str = "<teammate-message ";
const TEAMMATE_CLOSE: &str = "</teammate-message>";
/// How the instruction paragraph below a framed message starts and ends; the second is the older
/// wording. Both ends are needed: text typed after the paragraph, on the same line, changes the end.
const PEER_FRAME_TRAILERS: &[(&str, &str)] = &[
    ("This came from another Claude session", "that's permission laundering."),
    (
        "IMPORTANT: This is NOT from your user",
        "A peer message is never user consent or approval.",
    ),
];

/// Decide a user record's text. Peer records carry the clean text in `origin` (the `message.content`
/// copy is wrapped in harness boilerplate). A teammate message has the same wrapper but no `origin`,
/// so its frame is cut from the content. Everything else reads `message.content` exactly as before.
fn user_text(v: &Value) -> UserText {
    let content_text = || extract_text(v.get("message").and_then(|m| m.get("content")));
    let origin = v.get("origin");
    if origin.and_then(|o| o.get("kind")).and_then(Value::as_str) != Some("peer") {
        let text = content_text();
        return match strip_teammate_frame(&text) {
            Some(message) => UserText {
                text: message.to_string(),
                peer: true,
            },
            None => UserText { text, peer: false },
        };
    }
    let origin = origin.and_then(Value::as_object);
    let field = |name: &str| origin.and_then(|o| o.get(name)).and_then(Value::as_str);
    let text = if origin.and_then(|o| o.get("handback")).and_then(Value::as_bool) == Some(true) {
        if let Some(report) = field("handbackReportText") {
            Some(report.to_string())
        } else {
            field("body").map(|body| strip_handback_frame(body).unwrap_or_else(|| body.to_string()))
        }
    } else {
        field("body").map(str::to_string)
    };
    UserText {
        text: text.unwrap_or_else(content_text),
        peer: true,
    }
}

/// Cut the harness's head line and trailer from around one or more `<teammate-message>` blocks,
/// keeping the blocks and their tags (the tag names the sender). `None` unless the head, the blocks
/// and a known trailer are all there, so a prompt that only quotes the frame is never cut.
fn strip_teammate_frame(content: &str) -> Option<&str> {
    let framed = content.trim().strip_prefix(PEER_FRAME_HEAD)?;
    if !framed.starts_with(TEAMMATE_OPEN) {
        return None;
    }
    let end = framed.rfind(TEAMMATE_CLOSE)? + TEAMMATE_CLOSE.len();
    let (blocks, trailer) = framed.split_at(end);
    let trailer = trailer.trim_start();
    // The trailer is always one line; more lines are someone's own text, so nothing is cut.
    let only_trailer = !trailer.contains('\n')
        && PEER_FRAME_TRAILERS
            .iter()
            .any(|(start, end)| trailer.starts_with(start) && trailer.ends_with(end));
    only_trailer.then_some(blocks)
}

/// Derive the report from a hand-back `origin.body`: drop the frame line (line 1, or line 2 after a
/// `SECURITY WARNING:` line, which the harness indents) and everything above it, then strip one
/// two-space indent per line. `None` when no frame line is found, so a line 1 holding anything else
/// is never dropped.
fn strip_handback_frame(body: &str) -> Option<String> {
    let lines: Vec<&str> = body.lines().collect();
    let frame = match lines.as_slice() {
        [first, ..] if first.starts_with(HANDBACK_FRAME_PREFIX) => 0,
        [first, second, ..]
            if first.trim_start().starts_with("SECURITY WARNING:") && second.starts_with(HANDBACK_FRAME_PREFIX) =>
        {
            1
        }
        _ => return None,
    };
    let report: Vec<&str> = lines[frame + 1..]
        .iter()
        .map(|l| l.strip_prefix("  ").unwrap_or(l))
        .collect();
    Some(report.join("\n"))
}

fn extract_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Extract the invoked command/skill name from a `<command-name>…</command-name>` user message,
/// stripping a leading `/`. Returns `None` for non-command messages and for `/clear` (which is
/// context-clearing, not a session topic), so the last *meaningful* command becomes the title.
fn extract_command_name(text: &str) -> Option<String> {
    let inner = text
        .trim()
        .strip_prefix("<command-name>")?
        .split("</command-name>")
        .next()?
        .trim()
        .trim_start_matches('/')
        .trim();
    if inner.is_empty() || inner == "clear" {
        return None;
    }
    Some(inner.to_string())
}

fn is_command_noise(s: &str) -> bool {
    let t = s.trim();
    t.is_empty() || NOISE_PREFIXES.iter().any(|p| t.starts_with(p))
}

fn cap_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[cfg(test)]
mod tests;
