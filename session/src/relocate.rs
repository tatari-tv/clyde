//! Relocate one session's files from its project directory to another one.
//!
//! The move runs in caller-sequenced steps so a catalog commit can sit in the middle:
//!
//! ```text
//! Relocation::new -> prepare -> (re-check: Prepared::changed_sources) -> commit -> finish
//!                       \-> Prepared::abort on any failure before the commit
//! ```
//!
//! [`prepare`] writes rewritten copies under the destination project dir and never touches the
//! source. [`Prepared::abort`] removes exactly what [`prepare`] created. [`finish`] removes the
//! source, but only when it still matches the snapshot [`prepare`] took; otherwise both copies stay.
//!
//! Transcript rewrite ([`rewrite_line`]): a top-level `cwd` equal to the session's primary cwd is
//! replaced by the target, byte-spliced at the span a scan of the validated line reports; the session's
//! self-references (`<projects>/<old-enc>/<id>/` and `<projects>/<old-enc>/<id>.jsonl`, the latter
//! only at a path boundary, so `<id>.jsonl.bak` is not one) become
//! their destination forms. Every other byte is copied unchanged.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use eyre::{Context, Result, bail, eyre};
use walkdir::WalkDir;

use crate::project::encode_dir;

const CWD_KEY: &str = "cwd";
const CWD_NEEDLE: &[u8] = b"\"cwd\"";
const SUBAGENTS_DIR: &str = "subagents";
const TRANSCRIPT_EXT: &str = "jsonl";

/// Everything a move needs to know about one session, validated up front.
#[derive(Debug, Clone)]
pub struct Relocation {
    session_id: String,
    source_dir: PathBuf,
    dest_dir: PathBuf,
    rewrite: Rewrite,
}

impl Relocation {
    /// Plan a move of `session_id` out of `source_dir` (the catalog row's `project_dir`) to the
    /// project dir Claude Code uses for `target_cwd` (already canonicalized by the caller).
    ///
    /// The projects root is `source_dir`'s parent, never recomputed: the destination is
    /// `<source_dir parent>/<encode_dir(target_cwd)>`. Refuses an id that could escape the
    /// project dir, a relative target, non-UTF-8 paths, and a destination equal to the source.
    pub fn new(session_id: &str, source_dir: &Path, primary_cwd: &str, target_cwd: &Path) -> Result<Self> {
        log::debug!(
            "Relocation::new: id={session_id} source_dir={} primary_cwd={primary_cwd} target_cwd={}",
            source_dir.display(),
            target_cwd.display()
        );
        if session_id.is_empty() || session_id == "." || session_id == ".." || session_id.contains(['/', '\0']) {
            bail!("invalid session id for a move: {session_id:?}");
        }
        if primary_cwd.is_empty() {
            bail!("session {session_id} has no recorded cwd");
        }
        if !target_cwd.is_absolute() {
            bail!("target directory must be absolute: {}", target_cwd.display());
        }
        let target = target_cwd
            .to_str()
            .ok_or_else(|| eyre!("target directory is not UTF-8: {}", target_cwd.display()))?;
        let projects_root = source_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| eyre!("project dir has no parent projects root: {}", source_dir.display()))?;
        let dest_dir = projects_root.join(encode_dir(target_cwd));
        if dest_dir == source_dir {
            bail!(
                "session {session_id} already files under {}; nothing to relocate",
                source_dir.display()
            );
        }
        let rewrite = Rewrite::new(session_id, source_dir, &dest_dir, primary_cwd, target)?;
        log::debug!("Relocation::new: id={session_id} dest_dir={}", dest_dir.display());
        Ok(Self {
            session_id: session_id.to_string(),
            source_dir: source_dir.to_path_buf(),
            dest_dir,
            rewrite,
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn source_dir(&self) -> &Path {
        &self.source_dir
    }

    pub fn dest_dir(&self) -> &Path {
        &self.dest_dir
    }

    /// `<source_dir>/<id>.jsonl`
    pub fn source_transcript(&self) -> PathBuf {
        transcript_in(&self.source_dir, &self.session_id)
    }

    /// `<dest_dir>/<id>.jsonl`
    pub fn dest_transcript(&self) -> PathBuf {
        transcript_in(&self.dest_dir, &self.session_id)
    }

    /// `<source_dir>/<id>/`, which most sessions do not have.
    pub fn source_tree(&self) -> PathBuf {
        self.source_dir.join(&self.session_id)
    }

    /// `<dest_dir>/<id>/`
    pub fn dest_tree(&self) -> PathBuf {
        self.dest_dir.join(&self.session_id)
    }

    pub fn rewrite(&self) -> &Rewrite {
        &self.rewrite
    }
}

fn transcript_in(dir: &Path, session_id: &str) -> PathBuf {
    dir.join(format!("{session_id}.{TRANSCRIPT_EXT}"))
}

/// The byte-level substitutions applied to every relocated transcript line.
#[derive(Debug, Clone)]
pub struct Rewrite {
    primary_cwd: String,
    target_cwd_json: String,
    references: Vec<Reference>,
}

/// One self-reference substitution.
#[derive(Debug, Clone)]
struct Reference {
    old: Vec<u8>,
    new: Vec<u8>,
    /// The match must end at an explicit terminator ([`ends_a_path`]): `<old>/<id>.jsonl` must not
    /// also rewrite `<old>/<id>.jsonl.bak` or `<old>/<id>.jsonl~`. The `<id>/` dir prefix has no end
    /// boundary, since everything under it moves. Both forms must START at a path boundary
    /// ([`starts_a_path`]), so `/backup<old>/<id>.jsonl` is not mistaken for this session's file.
    bounded: bool,
}

impl Reference {
    /// Whether a match that honors the boundaries starts at `at`.
    fn matches_at(&self, haystack: &[u8], at: usize) -> bool {
        let Some(rest) = haystack.get(at..) else {
            return false;
        };
        if !rest.starts_with(&self.old) {
            return false;
        }
        let next = rest.get(self.old.len()).copied();
        let ends = !self.bounded || next.is_none_or(ends_a_path);
        ends && starts_a_path(haystack, at)
    }
}

/// Whether a path may begin at `at`: the start of the input, an opening quote, whitespace, or
/// punctuation that opens or separates a path in prose, or right after a JSON escape (`\n`, `\t`,
/// `\r`, `\"`). An allowlist like [`ends_a_path`]: after any other byte (`/`, alphanumerics, `.`,
/// `-`, `_`, `~`) the match sits inside a longer, different path.
fn starts_a_path(haystack: &[u8], at: usize) -> bool {
    let Some(prev_at) = at.checked_sub(1) else {
        return true;
    };
    let Some(&prev) = haystack.get(prev_at) else {
        return true;
    };
    if matches!(
        prev,
        b'"' | b' ' | b'\t' | b'\n' | b'\r' | b'\'' | b'`' | b'(' | b'[' | b'{' | b'<' | b',' | b';' | b':' | b'='
    ) {
        return true;
    }
    // `\n` is an escape only when an odd run of backslashes precedes the `n`: `\\n` is an escaped
    // backslash followed by a literal `n`, which continues another path.
    let backslashes = haystack
        .get(..prev_at)
        .unwrap_or_default()
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count();
    backslashes % 2 == 1 && matches!(prev, b'n' | b't' | b'r')
}

/// A byte that ends a path where it sits in a transcript line: the closing quote, a JSON escape
/// (`\"`, `\n`), whitespace, or punctuation that wraps or separates a path in prose. An allowlist,
/// not a denylist of filename bytes: anything else (`~`, `#`, `+`, `.`, alphanumerics, non-ASCII)
/// may continue a different file's name, and leaving a self-reference unrewritten is the safe miss.
fn ends_a_path(byte: u8) -> bool {
    matches!(
        byte,
        b'"' | b'\\' | b' ' | b'\t' | b'\n' | b'\r' | b'\'' | b'`' | b')' | b']' | b'}' | b'>' | b',' | b';' | b':'
    )
}

impl Rewrite {
    fn new(session_id: &str, source_dir: &Path, dest_dir: &Path, primary_cwd: &str, target_cwd: &str) -> Result<Self> {
        let source = source_dir
            .to_str()
            .ok_or_else(|| eyre!("project dir is not UTF-8: {}", source_dir.display()))?;
        let dest = dest_dir
            .to_str()
            .ok_or_else(|| eyre!("destination dir is not UTF-8: {}", dest_dir.display()))?;
        let mut references = Vec::new();
        for (suffix, bounded) in [
            (format!("{session_id}/"), false),
            (format!("{session_id}.{TRANSCRIPT_EXT}"), true),
        ] {
            references.push(Reference {
                old: json_string_body(&format!("{source}/{suffix}"))?.into_bytes(),
                new: json_string_body(&format!("{dest}/{suffix}"))?.into_bytes(),
                bounded,
            });
        }
        Ok(Self {
            primary_cwd: primary_cwd.to_string(),
            target_cwd_json: serde_json::to_string(target_cwd).context("failed to JSON-encode the target cwd")?,
            references,
        })
    }
}

/// The text of `s` as it appears between the quotes of a JSON string, which is how a path sits
/// inside a transcript line.
fn json_string_body(s: &str) -> Result<String> {
    let quoted = serde_json::to_string(s).context("failed to JSON-encode a self-reference")?;
    quoted
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .map(str::to_string)
        .ok_or_else(|| eyre!("JSON string encoding lacked quotes: {quoted}"))
}

/// The top-level members of one JSON object, in source order, each value as the exact byte span
/// it occupies in the line. A list rather than a map so a duplicated key is seen, not collapsed.
///
/// A hand-written scan, not serde_json's `raw_value` feature: that feature unifies across the
/// whole binary and changes how every `serde_json::Value` parses (an object whose first key is
/// `$serde_json::private::RawValue` becomes a raw-value envelope), which dropped transcript lines
/// at reindex. The line is validated with a plain `Value` parse first, so the scan only ever walks
/// well-formed JSON; it still fails rather than guesses if it meets something unexpected.
fn top_level_members(text: &str) -> Result<Vec<(String, usize, usize)>> {
    let value: serde_json::Value = serde_json::from_str(text).context("line containing \"cwd\" is not valid JSON")?;
    if !value.is_object() {
        bail!("line containing \"cwd\" is not a JSON object");
    }
    let mut scan = Scan::new(text);
    let mut members = Vec::new();
    scan.skip_ws();
    scan.expect(b'{')?;
    scan.skip_ws();
    if scan.peek() == Some(b'}') {
        return Ok(members);
    }
    loop {
        scan.skip_ws();
        let key_start = scan.at();
        scan.skip_string()?;
        let key: String = serde_json::from_str(
            text.get(key_start..scan.at())
                .ok_or_else(|| eyre!("object key is not a span of its line"))?,
        )
        .context("unreadable object key")?;
        scan.skip_ws();
        scan.expect(b':')?;
        scan.skip_ws();
        let value_start = scan.at();
        scan.skip_value()?;
        members.push((key, value_start, scan.at()));
        scan.skip_ws();
        let at = scan.at();
        match scan.next_byte()? {
            b',' => continue,
            b'}' => return Ok(members),
            other => return Err(eyre!("unexpected byte {:?} at {at} in a JSON object", other as char)),
        }
    }
}

/// A forward-only cursor over the bytes of one already-validated JSON line.
///
/// The cursor is the unread tail of the line, and the only way to move it is to drop bytes from
/// the front. It cannot stand still across [`Scan::next_byte`] or move back, so a caller that
/// loops on it ends with the line. An index stepped inside a loop has neither property: one
/// arithmetic slip leaves it in place or walks it backward, and [`top_level_members`] then
/// collects the same member forever.
struct Scan<'a> {
    len: usize,
    rest: &'a [u8],
}

impl<'a> Scan<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            len: text.len(),
            rest: text.as_bytes(),
        }
    }

    /// The cursor's byte offset in the line.
    fn at(&self) -> usize {
        self.len - self.rest.len()
    }

    fn advance(&mut self, count: usize) {
        self.rest = self.rest.get(count..).unwrap_or_default();
    }

    fn peek(&self) -> Option<u8> {
        self.rest.first().copied()
    }

    fn next_byte(&mut self) -> Result<u8> {
        let (&byte, rest) = self
            .rest
            .split_first()
            .ok_or_else(|| eyre!("JSON line ended early at {}", self.at()))?;
        self.rest = rest;
        Ok(byte)
    }

    fn expect(&mut self, want: u8) -> Result<()> {
        let at = self.at();
        let got = self.next_byte()?;
        if got != want {
            bail!("expected {:?} at {at}, found {:?}", want as char, got as char);
        }
        Ok(())
    }

    fn skip_ws(&mut self) {
        let count = self
            .rest
            .iter()
            .take_while(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
            .count();
        self.advance(count);
    }

    /// Past a string, opening quote at the cursor, closing quote consumed.
    fn skip_string(&mut self) -> Result<()> {
        if self.peek() != Some(b'"') {
            bail!("expected a string at {}", self.at());
        }
        self.skip_delimited()
    }

    /// Past one string, object or array whose opening byte is at the cursor, closing byte
    /// consumed. Brackets inside strings do not count, and an escaped quote does not end a string.
    fn skip_delimited(&mut self) -> Result<()> {
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        for (offset, &byte) in self.rest.iter().enumerate() {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = !in_string,
                _ if in_string => {}
                b'{' | b'[' => depth += 1,
                b'}' | b']' => depth -= 1,
                _ => {}
            }
            if depth == 0 && !in_string {
                self.advance(offset + 1);
                return Ok(());
            }
        }
        Err(eyre!("JSON line ended inside the value at {}", self.at()))
    }

    /// Past one value of any kind.
    fn skip_value(&mut self) -> Result<()> {
        match self.peek() {
            Some(b'"' | b'{' | b'[') => self.skip_delimited(),
            Some(_) => {
                let count = self
                    .rest
                    .iter()
                    .take_while(|byte| !matches!(byte, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r'))
                    .count();
                if count == 0 {
                    bail!("empty JSON value at {}", self.at());
                }
                self.advance(count);
                Ok(())
            }
            None => Err(eyre!("JSON line ended before a value")),
        }
    }
}

/// Rewrite one transcript line, with or without its line terminator.
///
/// A line containing `"cwd"` must parse as a JSON object, or the move is refused: a truncated or
/// malformed line could hide a primary-cwd value. Each top-level `cwd` whose string value equals
/// the primary cwd is replaced by the JSON-encoded target; nested and non-matching cwds are left
/// alone. Self-references are then replaced everywhere outside those spans.
pub fn rewrite_line(line: &[u8], rewrite: &Rewrite) -> Result<Vec<u8>> {
    let spans = if contains(line, CWD_NEEDLE) {
        primary_cwd_spans(line, &rewrite.primary_cwd)?
    } else {
        Vec::new()
    };
    let mut out = Vec::with_capacity(line.len());
    let mut cursor = 0;
    for (start, end) in spans {
        let before = line.get(cursor..start).ok_or_else(|| eyre!("cwd span out of order"))?;
        replace_references(before, &rewrite.references, &mut out);
        out.extend_from_slice(rewrite.target_cwd_json.as_bytes());
        cursor = end;
    }
    let rest = line.get(cursor..).ok_or_else(|| eyre!("cwd span past end of line"))?;
    replace_references(rest, &rewrite.references, &mut out);
    Ok(out)
}

/// Byte ranges of every top-level `cwd` value equal to `primary_cwd`, in line order.
fn primary_cwd_spans(line: &[u8], primary_cwd: &str) -> Result<Vec<(usize, usize)>> {
    let text = std::str::from_utf8(line).context("line containing \"cwd\" is not UTF-8")?;
    let mut spans = Vec::new();
    for (key, start, end) in top_level_members(text)? {
        if key != CWD_KEY {
            continue;
        }
        let raw = text
            .get(start..end)
            .ok_or_else(|| eyre!("cwd value is not a span of its line"))?;
        match serde_json::from_str::<String>(raw) {
            Ok(cwd) if cwd == primary_cwd => spans.push((start, end)),
            _ => continue,
        }
    }
    Ok(spans)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

/// Append `segment` to `out`, replacing every occurrence of each reference, leftmost first.
///
/// One pass over the positions of `segment`, so the walk ends with the segment whatever a match
/// reports: a search loop that re-seeks from a cursor never ends if the cursor fails to advance.
fn replace_references(segment: &[u8], references: &[Reference], out: &mut Vec<u8>) {
    let mut copied = 0;
    for at in 0..segment.len() {
        if at < copied {
            continue;
        }
        if let Some(reference) = references.iter().find(|reference| reference.matches_at(segment, at)) {
            out.extend_from_slice(segment.get(copied..at).unwrap_or_default());
            out.extend_from_slice(&reference.new);
            copied = at + reference.old.len();
        }
    }
    out.extend_from_slice(segment.get(copied..).unwrap_or_default());
}

/// Rewrite a whole transcript, line by line, keeping every line terminator as it was.
/// A malformed line is reported with its 1-based line number.
///
/// Each line goes to [`rewrite_line`] with its terminator attached. A terminator is JSON
/// whitespace and a path boundary, so it changes neither the parse nor a match, and it is copied
/// through with the rest of the line.
pub fn rewrite_transcript(bytes: &[u8], rewrite: &Rewrite) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len());
    for (index, line) in bytes.split_inclusive(|&b| b == b'\n').enumerate() {
        let rewritten = rewrite_line(line, rewrite).with_context(|| format!("line {}", index + 1))?;
        out.extend_from_slice(&rewritten);
    }
    Ok(out)
}

/// One regular file's identity at snapshot time: what the re-check and [`finish`] compare.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStat {
    len: u64,
    mtime: SystemTime,
    permissions: fs::Permissions,
}

impl FileStat {
    fn of(meta: &fs::Metadata, path: &Path) -> Result<Self> {
        Ok(Self {
            len: meta.len(),
            mtime: meta
                .modified()
                .with_context(|| format!("failed to read mtime of {}", path.display()))?,
            permissions: meta.permissions(),
        })
    }
}

/// One entry under `<id>/`, relative to it. Walk order: a dir precedes its contents.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeEntry {
    Dir(PathBuf),
    File(PathBuf, FileStat),
}

/// The source as [`prepare`] found it. `tree` is `None` when the session has no `<id>/`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    transcript: Option<FileStat>,
    tree: Option<Vec<TreeEntry>>,
}

/// Stat the source transcript and walk `<id>/`. A symlink, or anything that is neither a regular
/// file nor a dir, is refused: the move copies and later deletes these paths.
fn snapshot(relocation: &Relocation) -> Result<Snapshot> {
    let transcript_path = relocation.source_transcript();
    let transcript = match fs::symlink_metadata(&transcript_path) {
        Ok(meta) if meta.file_type().is_file() => Some(FileStat::of(&meta, &transcript_path)?),
        Ok(_) => {
            return Err(eyre!(
                "source transcript is not a regular file: {}",
                transcript_path.display()
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("failed to stat {}", transcript_path.display())),
    };

    let tree_root = relocation.source_tree();
    let tree = match fs::symlink_metadata(&tree_root) {
        Ok(meta) if meta.file_type().is_dir() => Some(walk_tree(&tree_root)?),
        Ok(_) => return Err(eyre!("session dir is not a directory: {}", tree_root.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("failed to stat {}", tree_root.display())),
    };
    Ok(Snapshot { transcript, tree })
}

fn walk_tree(root: &Path) -> Result<Vec<TreeEntry>> {
    let mut entries = Vec::new();
    for entry in WalkDir::new(root).follow_links(false).sort_by_file_name() {
        let entry = entry.with_context(|| format!("failed to walk {}", root.display()))?;
        let rel = entry
            .path()
            .strip_prefix(root)
            .with_context(|| format!("walked outside {}", root.display()))?
            .to_path_buf();
        let file_type = entry.file_type();
        if file_type.is_dir() {
            entries.push(TreeEntry::Dir(rel));
        } else if file_type.is_file() {
            let meta = entry
                .metadata()
                .with_context(|| format!("failed to stat {}", entry.path().display()))?;
            entries.push(TreeEntry::File(rel, FileStat::of(&meta, entry.path())?));
        } else {
            bail!("refusing to move a non-regular file: {}", entry.path().display());
        }
    }
    Ok(entries)
}

/// `subagents/<name>.jsonl`, relative to `<id>/`: the only tree files that get rewritten.
fn is_subagent_transcript(rel: &Path) -> bool {
    let mut parts = rel.components();
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(dir), Some(_), None) if dir.as_os_str() == SUBAGENTS_DIR
    ) && rel.extension().is_some_and(|ext| ext == TRANSCRIPT_EXT)
}

/// The destination copies written by [`prepare`], plus the source snapshot they were made from.
///
/// Exactly one of [`Prepared::abort`] (before the commit) or [`finish`] (after it) should consume
/// this. Dropping it leaves the destination copies in place.
#[must_use = "a Prepared move must be aborted or finished"]
#[derive(Debug)]
pub struct Prepared {
    relocation: Relocation,
    source: Snapshot,
    created_files: Vec<PathBuf>,
    created_dirs: Vec<PathBuf>,
}

/// Write rewritten copies of the session under the destination project dir (Relocation order,
/// step 2). The source is only read.
///
/// The destination project dir is created if missing. `<id>.jsonl` and every
/// `<id>/subagents/*.jsonl` are rewritten; every other file under `<id>/` is copied byte for byte.
/// Each file is published with [`common::atomic::publish_new`]: the source mtime is kept and an
/// existing destination file is never overwritten. An existing `<dest>/<id>/` is refused.
///
/// On any failure, everything created so far is removed before the error returns.
pub fn prepare(relocation: &Relocation) -> Result<Prepared> {
    log::debug!(
        "prepare: id={} source_dir={} dest_dir={}",
        relocation.session_id,
        relocation.source_dir.display(),
        relocation.dest_dir.display()
    );
    let source = snapshot(relocation)?;
    if source.transcript.is_none() {
        bail!("no live transcript at {}", relocation.source_transcript().display());
    }
    let mut prepared = Prepared {
        relocation: relocation.clone(),
        source,
        created_files: Vec::new(),
        created_dirs: Vec::new(),
    };
    match prepared.populate() {
        Ok(()) => {
            log::debug!(
                "prepare: id={} wrote {} files, {} dirs",
                relocation.session_id,
                prepared.created_files.len(),
                prepared.created_dirs.len()
            );
            Ok(prepared)
        }
        Err(e) => {
            log::warn!("prepare: id={} failed, rolling back: {e:#}", relocation.session_id);
            match prepared.abort() {
                Ok(()) => Err(e),
                Err(abort_err) => Err(e.wrap_err(format!("and the rollback also failed: {abort_err:#}"))),
            }
        }
    }
}

impl Prepared {
    pub fn relocation(&self) -> &Relocation {
        &self.relocation
    }

    /// Every destination path this move created, files then dirs.
    pub fn created(&self) -> impl Iterator<Item = &Path> {
        self.created_files
            .iter()
            .chain(self.created_dirs.iter())
            .map(PathBuf::as_path)
    }

    fn populate(&mut self) -> Result<()> {
        let dest_dir = self.relocation.dest_dir.clone();
        match fs::create_dir(&dest_dir) {
            Ok(()) => self.created_dirs.push(dest_dir.clone()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dest_dir.is_dir() => {}
            Err(e) => return Err(e).with_context(|| format!("failed to create {}", dest_dir.display())),
        }

        let dest_tree = self.relocation.dest_tree();
        if fs::symlink_metadata(&dest_tree).is_ok() {
            bail!("destination already exists: {}", dest_tree.display());
        }

        let transcript = self
            .source
            .transcript
            .clone()
            .ok_or_else(|| eyre!("source snapshot lost its transcript"))?;
        self.publish(
            &self.relocation.source_transcript(),
            &self.relocation.dest_transcript(),
            &transcript,
            true,
        )?;

        let Some(tree) = self.source.tree.clone() else {
            return Ok(());
        };
        let source_tree = self.relocation.source_tree();
        for entry in tree {
            match entry {
                TreeEntry::Dir(rel) => {
                    let dir = dest_tree.join(&rel);
                    fs::create_dir(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
                    self.created_dirs.push(dir);
                }
                TreeEntry::File(rel, stat) => {
                    let rewrite = is_subagent_transcript(&rel);
                    self.publish(&source_tree.join(&rel), &dest_tree.join(&rel), &stat, rewrite)?;
                }
            }
        }
        Ok(())
    }

    fn publish(&mut self, source: &Path, dest: &Path, stat: &FileStat, rewrite: bool) -> Result<()> {
        log::trace!("prepare: {} -> {} rewrite={rewrite}", source.display(), dest.display());
        let bytes = fs::read(source).with_context(|| format!("failed to read {}", source.display()))?;
        let bytes = if rewrite {
            rewrite_transcript(&bytes, &self.relocation.rewrite).with_context(|| format!("in {}", source.display()))?
        } else {
            bytes
        };
        common::atomic::publish_new(dest, &bytes, stat.mtime)?;
        self.created_files.push(dest.to_path_buf());
        fs::set_permissions(dest, stat.permissions.clone())
            .with_context(|| format!("failed to copy permissions onto {}", dest.display()))?;
        Ok(())
    }

    /// Source paths that no longer match the snapshot [`prepare`] took: changed size, mtime, or
    /// permissions, or added or removed under `<id>/`. Empty means the source is unchanged.
    /// This is the re-check before the commit (step 3) and the re-stat before removal (step 5).
    pub fn changed_sources(&self) -> Result<Vec<PathBuf>> {
        let now = snapshot(&self.relocation)?;
        let mut changed = Vec::new();
        if now.transcript != self.source.transcript {
            changed.push(self.relocation.source_transcript());
        }
        // The unchanged tree is the common case: one linear comparison, no indexing.
        if now.tree != self.source.tree {
            let root = self.relocation.source_tree();
            if now.tree.is_some() != self.source.tree.is_some() {
                changed.push(root.clone());
            }
            let before = by_path(self.source.tree.as_deref().unwrap_or_default());
            let after = by_path(now.tree.as_deref().unwrap_or_default());
            // Removed or changed, then added: each path at most once.
            for (rel, entry) in &before {
                if after.get(rel) != Some(entry) {
                    changed.push(root.join(rel));
                }
            }
            for rel in after.keys().filter(|rel| !before.contains_key(*rel)) {
                changed.push(root.join(rel));
            }
        }
        log::debug!(
            "changed_sources: id={} changed={}",
            self.relocation.session_id,
            changed.len()
        );
        Ok(changed)
    }

    /// Remove everything [`prepare`] created (step 3's rollback), leaving the source untouched.
    ///
    /// Files go first, then dirs deepest-first with `remove_dir`, so a file someone else put in a
    /// dir this move created is never deleted: that dir stays and is reported.
    pub fn abort(self) -> Result<()> {
        log::debug!(
            "abort: id={} files={} dirs={}",
            self.relocation.session_id,
            self.created_files.len(),
            self.created_dirs.len()
        );
        let mut failures = Vec::new();
        for file in self.created_files.iter().rev() {
            match fs::remove_file(file) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => failures.push(format!("{}: {e}", file.display())),
            }
        }
        for dir in self.created_dirs.iter().rev() {
            match fs::remove_dir(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => failures.push(format!("{}: {e}", dir.display())),
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            log::warn!("abort: id={} left {} paths", self.relocation.session_id, failures.len());
            Err(eyre!("rollback left destination paths behind: {}", failures.join("; ")))
        }
    }
}

/// A tree snapshot indexed by relative path, for the re-check's diff.
fn by_path(entries: &[TreeEntry]) -> BTreeMap<&Path, &TreeEntry> {
    entries.iter().map(|entry| (entry_path(entry), entry)).collect()
}

fn entry_path(entry: &TreeEntry) -> &Path {
    match entry {
        TreeEntry::Dir(rel) | TreeEntry::File(rel, _) => rel,
    }
}

/// A source path [`finish`] could not remove.
#[derive(Debug)]
pub struct Leftover {
    pub path: PathBuf,
    pub error: io::Error,
}

/// What [`finish`] did with the source.
#[derive(Debug)]
pub enum Finished {
    /// The source matched the snapshot and was removed. Any path that failed to go is listed.
    Removed { leftovers: Vec<Leftover> },
    /// The source changed after [`prepare`] (a live writer won the race). Nothing was removed;
    /// both copies remain.
    SourceChanged {
        changed: Vec<PathBuf>,
        source: PathBuf,
        dest: PathBuf,
    },
}

/// Remove the source after the commit (Relocation order, steps 5-6).
///
/// The source is re-stated first. If anything changed since [`prepare`], nothing is removed and
/// [`Finished::SourceChanged`] names both transcripts. Otherwise the snapshotted transcript goes
/// first (so Claude Code never sees two `<id>.jsonl`), then each snapshotted file under `<id>/`,
/// then its dirs deepest-first. Only snapshotted paths are touched, never a recursive delete, so
/// a file that appeared late keeps its dir and is reported as a leftover.
///
/// An `Err` means the re-stat itself failed and nothing was removed.
pub fn finish(prepared: Prepared) -> Result<Finished> {
    let relocation = &prepared.relocation;
    log::debug!(
        "finish: id={} source_dir={}",
        relocation.session_id,
        relocation.source_dir.display()
    );
    let changed = prepared.changed_sources()?;
    if !changed.is_empty() {
        log::warn!(
            "finish: id={} source changed after prepare, keeping both copies: {changed:?}",
            relocation.session_id
        );
        return Ok(Finished::SourceChanged {
            changed,
            source: relocation.source_transcript(),
            dest: relocation.dest_transcript(),
        });
    }

    let mut leftovers = Vec::new();
    let mut remove = |path: PathBuf, result: io::Result<()>| {
        if let Err(error) = result {
            log::warn!("finish: failed to remove {}: {error}", path.display());
            leftovers.push(Leftover { path, error });
        }
    };
    let transcript = relocation.source_transcript();
    remove(transcript.clone(), fs::remove_file(&transcript));
    if let Some(tree) = &prepared.source.tree {
        let root = relocation.source_tree();
        for entry in tree {
            if let TreeEntry::File(rel, _) = entry {
                let path = root.join(rel);
                let result = fs::remove_file(&path);
                remove(path, result);
            }
        }
        for entry in tree.iter().rev() {
            if let TreeEntry::Dir(rel) = entry {
                let path = root.join(rel);
                let result = fs::remove_dir(&path);
                remove(path, result);
            }
        }
    }
    log::debug!(
        "finish: id={} removed source, leftovers={}",
        relocation.session_id,
        leftovers.len()
    );
    Ok(Finished::Removed { leftovers })
}

#[cfg(test)]
mod tests;
