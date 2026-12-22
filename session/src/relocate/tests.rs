#![allow(clippy::unwrap_used)]

use super::*;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;
use tempfile::TempDir;

const ID: &str = "c8714923-6313-48b5-899b-d6842bfcc71f";
const PRIMARY: &str = "/home/u/repo";
const TARGET: &str = "/home/u/elsewhere";

fn old_mtime(offset: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + offset)
}

/// `projects/` with the session's source project dir created inside it.
struct Fixture {
    tmp: TempDir,
    relocation: Relocation,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let projects = tmp.path().join("projects");
        let source_dir = projects.join(encode_dir(Path::new(PRIMARY)));
        fs::create_dir_all(&source_dir).unwrap();
        let relocation = Relocation::new(ID, &source_dir, PRIMARY, Path::new(TARGET)).unwrap();
        Self { tmp, relocation }
    }

    fn projects(&self) -> PathBuf {
        self.tmp.path().join("projects")
    }

    fn write(&self, path: &Path, bytes: &[u8], mtime: SystemTime, mode: u32) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }

    fn source_ref(&self, suffix: &str) -> String {
        format!("{}/{suffix}", self.relocation.source_dir().display())
    }

    fn dest_ref(&self, suffix: &str) -> String {
        format!("{}/{suffix}", self.relocation.dest_dir().display())
    }
}

/// Every file under `root`: relative path -> (bytes, mtime, mode).
fn tree_state(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime, u32)> {
    let mut state = BTreeMap::new();
    if !root.exists() {
        return state;
    }
    for entry in WalkDir::new(root) {
        let entry = entry.unwrap();
        if entry.file_type().is_file() {
            let meta = entry.metadata().unwrap();
            state.insert(
                entry.path().strip_prefix(root).unwrap().to_path_buf(),
                (
                    fs::read(entry.path()).unwrap(),
                    meta.modified().unwrap(),
                    meta.permissions().mode() & 0o777,
                ),
            );
        }
    }
    state
}

/// `s` as a quoted JSON string. Fixture paths live under a tempdir, and a valid Unix `TMPDIR` can
/// hold a `"` or `\`, so every path goes into a fixture line encoded, the way Claude Code writes it.
fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

fn rewrite_str(line: &str, relocation: &Relocation) -> Result<String> {
    rewrite_line(line.as_bytes(), relocation.rewrite()).map(|b| String::from_utf8(b).unwrap())
}

// ---------------------------------------------------------------- rewrite_line

/// The design doc's proof line: only the top-level primary cwd changes; the nested cwd, the float,
/// the escapes, and the whitespace around the colon stay byte-identical.
#[test]
fn rewrite_line_splices_only_the_top_level_primary_cwd() {
    let fx = Fixture::new();
    let line = format!(r#"{{"x":{{"cwd":"{PRIMARY}"}},"n":1.50,"cwd" : "{PRIMARY}","s":"é \/ \n"}}"#);
    let want = format!(r#"{{"x":{{"cwd":"{PRIMARY}"}},"n":1.50,"cwd" : "{TARGET}","s":"é \/ \n"}}"#);
    assert_eq!(rewrite_str(&line, &fx.relocation).unwrap(), want);
}

#[test]
fn rewrite_line_leaves_descendant_and_other_cwds_alone() {
    let fx = Fixture::new();
    for line in [
        format!(r#"{{"cwd":"{PRIMARY}/sub","type":"user"}}"#),
        r#"{"cwd":"/home/u/other","type":"user"}"#.to_string(),
        format!(r#"{{"cwd":"{PRIMARY}/"}}"#),
        r#"{"cwd":null}"#.to_string(),
    ] {
        assert_eq!(rewrite_str(&line, &fx.relocation).unwrap(), line);
    }
}

/// A primary cwd written with JSON escapes still matches, because the comparison is on the decoded
/// value; the span replaced is exactly the escaped original.
#[test]
fn rewrite_line_matches_an_escaped_primary_cwd() {
    let fx = Fixture::new();
    let line = r#"{"cwd":"\/home\/u\/repo","t":1}"#;
    assert_eq!(
        rewrite_str(line, &fx.relocation).unwrap(),
        format!(r#"{{"cwd":"{TARGET}","t":1}}"#)
    );
}

/// BITES: collapse the members into a map and only the last duplicate is rewritten.
#[test]
fn rewrite_line_rewrites_every_duplicate_top_level_cwd() {
    let fx = Fixture::new();
    let line = format!(r#"{{"cwd":"{PRIMARY}","cwd":"{PRIMARY}"}}"#);
    assert_eq!(
        rewrite_str(&line, &fx.relocation).unwrap(),
        format!(r#"{{"cwd":"{TARGET}","cwd":"{TARGET}"}}"#)
    );
}

#[test]
fn rewrite_line_refuses_a_malformed_or_truncated_cwd_line() {
    let fx = Fixture::new();
    for line in [
        format!(r#"{{"cwd":"{PRIMARY}","type":"us"#),
        r#"["cwd"]"#.to_string(),
        r#"{"cwd":"/a"} trailing"#.to_string(),
    ] {
        assert!(rewrite_str(&line, &fx.relocation).is_err(), "must refuse {line}");
    }
    let invalid_utf8 = b"{\"cwd\":\"\xff\"}";
    assert!(rewrite_line(invalid_utf8, fx.relocation.rewrite()).is_err());
}

/// A line without `"cwd"` is never parsed, so non-JSON passes through byte-identical.
#[test]
fn rewrite_line_copies_a_line_without_cwd_unparsed() {
    let fx = Fixture::new();
    let line = b"not json at all \xff";
    assert_eq!(rewrite_line(line, fx.relocation.rewrite()).unwrap(), line);
}

#[test]
fn rewrite_line_replaces_self_references_but_not_lookalikes() {
    let fx = Fixture::new();
    let tool = fx.source_ref(&format!("{ID}/tool-results/abc.txt"));
    let transcript = fx.source_ref(&format!("{ID}.jsonl"));
    let other_session = fx.source_ref("aaaaaaaa-0000-0000-0000-000000000000/tool-results/x.txt");
    let line = format!(
        r#"{{"text":{}}}"#,
        json_str(&format!("saved {tool} and {transcript}; {other_session}"))
    );
    let want = format!(
        r#"{{"text":{}}}"#,
        json_str(&format!(
            "saved {} and {}; {other_session}",
            fx.dest_ref(&format!("{ID}/tool-results/abc.txt")),
            fx.dest_ref(&format!("{ID}.jsonl")),
        ))
    );
    assert_eq!(rewrite_str(&line, &fx.relocation).unwrap(), want);
}

/// The transcript self-reference ends at a path boundary: a backup named `<id>.jsonl.bak` is a
/// different file the move does not carry, so its path stays. The same path ending at the closing
/// quote is the transcript and is rewritten, also later in the same line.
///
/// BITES: drop the boundary check in `Reference::matches_at` and the `.bak` path is rewritten.
#[test]
fn rewrite_line_leaves_a_transcript_lookalike_with_a_longer_name() {
    let fx = Fixture::new();
    let backup = fx.source_ref(&format!("{ID}.jsonl.bak"));
    let transcript = fx.source_ref(&format!("{ID}.jsonl"));
    let line = serde_json::json!({"a": backup, "b": transcript}).to_string();
    let want = serde_json::json!({"a": backup, "b": fx.dest_ref(&format!("{ID}.jsonl"))}).to_string();
    assert_eq!(rewrite_str(&line, &fx.relocation).unwrap(), want);
    for suffix in ["2", "-old", "_x"] {
        let lookalike = serde_json::json!({"a": format!("{transcript}{suffix}")}).to_string();
        assert_eq!(rewrite_str(&lookalike, &fx.relocation).unwrap(), lookalike, "{suffix}");
    }
}

/// The boundary is an allowlist of terminators. `<id>.jsonl~`, `<id>.jsonl#` and `<id>.jsonl.bak`
/// name other files and stay; the transcript path followed by a closing quote, an escaped newline
/// (`\n` in the JSON text), or a closing paren is rewritten. Values go through `serde_json`, so
/// the newline really reaches the rewriter as the two bytes `\` `n`.
///
/// BITES: a denylist of filename bytes (alphanumerics, `.`, `-`, `_`) treats `~` and `#` as
/// boundaries and rewrites both lookalikes.
#[test]
fn rewrite_line_rewrites_the_transcript_only_before_an_explicit_terminator() {
    let fx = Fixture::new();
    let transcript = fx.source_ref(&format!("{ID}.jsonl"));
    let moved = fx.dest_ref(&format!("{ID}.jsonl"));
    for suffix in ["~", "#", ".bak", "+1"] {
        let lookalike = serde_json::json!({"a": format!("{transcript}{suffix}")}).to_string();
        assert_eq!(rewrite_str(&lookalike, &fx.relocation).unwrap(), lookalike, "{suffix}");
    }
    for (suffix, label) in [
        ("", "closing quote"),
        ("\nnext line", "escaped newline"),
        (") done", "paren"),
    ] {
        let line = serde_json::json!({"a": format!("see ({transcript}{suffix}")}).to_string();
        let want = serde_json::json!({"a": format!("see ({moved}{suffix}")}).to_string();
        assert_eq!(rewrite_str(&line, &fx.relocation).unwrap(), want, "{label}");
    }
}

/// The start boundary: a self-reference must begin where a path can begin. The source dir nested
/// inside a longer path (`/backup<old>/...`) is a different file and stays, in both needle forms.
/// The plain path after a quote, an escaped newline, a paren or a space is rewritten, and so is a
/// descendant of `<old>/<id>/`.
///
/// BITES: drop `starts_a_path` from `Reference::matches_at` and both `/backup` lookalikes are
/// rewritten.
#[test]
fn rewrite_line_rewrites_a_self_reference_only_at_a_path_start() {
    let fx = Fixture::new();
    let transcript = fx.source_ref(&format!("{ID}.jsonl"));
    let tool = fx.source_ref(&format!("{ID}/tool-results/x"));
    for nested in [
        format!("/backup{transcript}"),
        format!("/backup{tool}"),
        format!("~{transcript}"),
        format!("/backup\\n{transcript}"),
        format!("/backup\\n{tool}"),
    ] {
        let line = serde_json::json!({"a": nested}).to_string();
        assert_eq!(rewrite_str(&line, &fx.relocation).unwrap(), line, "{nested}");
    }
    let moved_transcript = fx.dest_ref(&format!("{ID}.jsonl"));
    let moved_tool = fx.dest_ref(&format!("{ID}/tool-results/x"));
    for (prefix, label) in [
        ("", "quote"),
        ("line one\n", "escaped newline"),
        ("see (", "paren"),
        ("see ", "space"),
    ] {
        for (path, moved) in [(&transcript, &moved_transcript), (&tool, &moved_tool)] {
            let line = serde_json::json!({"a": format!("{prefix}{path}")}).to_string();
            let want = serde_json::json!({"a": format!("{prefix}{moved}")}).to_string();
            assert_eq!(rewrite_str(&line, &fx.relocation).unwrap(), want, "{label}: {path}");
        }
    }
}

/// A self-reference at the very first byte of a segment is rewritten: at the start of a line, and
/// right after a spliced cwd value. Two references in one segment are both rewritten, each once.
///
/// BITES: skip position 0 in `replace_references` (`at <= copied`) and the leading path stays.
#[test]
fn rewrite_line_rewrites_a_self_reference_at_the_start_of_a_segment() {
    let fx = Fixture::new();
    let transcript = json_str(&fx.source_ref(&format!("{ID}.jsonl")));
    let moved = json_str(&fx.dest_ref(&format!("{ID}.jsonl")));
    let bare = transcript.trim_matches('"');
    let bare_moved = moved.trim_matches('"');
    assert_eq!(rewrite_str(bare, &fx.relocation).unwrap(), bare_moved);
    assert_eq!(
        rewrite_str(&format!("{bare} {bare}"), &fx.relocation).unwrap(),
        format!("{bare_moved} {bare_moved}")
    );
}

/// A scalar directly before a comma, with no whitespace on either side, is skipped as one member
/// and the scan moves on to the next key.
///
/// BITES: any scan that leaves the cursor before the value it just read re-reads the same member
/// and never reaches the cwd.
#[test]
fn rewrite_line_moves_past_tightly_packed_scalars() {
    let fx = Fixture::new();
    let line = format!(r#"{{"f":false,"t":true,"z":null,"n":12345,"cwd":"{PRIMARY}"}}"#);
    let want = format!(r#"{{"f":false,"t":true,"z":null,"n":12345,"cwd":"{TARGET}"}}"#);
    assert_eq!(rewrite_str(&line, &fx.relocation).unwrap(), want);
}

/// The member scan skips every value kind, including brackets, quotes, and a `"cwd"` key text
/// hidden inside strings and nested containers, and lands on the real top-level cwd span.
#[test]
fn rewrite_line_scans_past_every_value_kind_to_the_top_level_cwd() {
    let fx = Fixture::new();
    let prefix = r#"{ "a" : [1, {"cwd":"}]\"{["}, "x\"y"], "b":{"c":[[]],"d":"\\"}, "u":["]"], "v":{"w":"}"}, "t":true, "f":false, "z":null, "e":-1.5e+3,"k\"cwd":"v","#;
    let line = format!(r#"{prefix} "cwd" : "{PRIMARY}" }}"#);
    let want = format!(r#"{prefix} "cwd" : "{TARGET}" }}"#);
    assert_eq!(rewrite_str(&line, &fx.relocation).unwrap(), want);
    assert_eq!(rewrite_str(r#"{}"#, &fx.relocation).unwrap(), "{}");
    let empty_with_cwd_text = r#"{"note":"cwd"}"#;
    assert_eq!(
        rewrite_str(empty_with_cwd_text, &fx.relocation).unwrap(),
        empty_with_cwd_text
    );
}

/// A line whose first key is serde_json's private raw-value marker is an ordinary object here.
#[test]
fn rewrite_line_treats_the_raw_value_marker_key_as_an_ordinary_key() {
    let fx = Fixture::new();
    let line = format!(r#"{{"$serde_json::private::RawValue":"x","cwd":"{PRIMARY}"}}"#);
    let want = format!(r#"{{"$serde_json::private::RawValue":"x","cwd":"{TARGET}"}}"#);
    assert_eq!(rewrite_str(&line, &fx.relocation).unwrap(), want);
}

#[test]
fn rewrite_transcript_keeps_terminators_and_numbers_the_bad_line() {
    let fx = Fixture::new();
    let good = format!("{{\"cwd\":\"{PRIMARY}\"}}\r\n\n{{\"a\":1}}");
    let out = String::from_utf8(rewrite_transcript(good.as_bytes(), fx.relocation.rewrite()).unwrap()).unwrap();
    assert_eq!(out, format!("{{\"cwd\":\"{TARGET}\"}}\r\n\n{{\"a\":1}}"));

    let bad = format!("{{\"a\":1}}\n{{\"cwd\":\"{PRIMARY}\"");
    let err = rewrite_transcript(bad.as_bytes(), fx.relocation.rewrite()).unwrap_err();
    assert!(format!("{err:#}").contains("line 2"), "got {err:#}");
}

// ---------------------------------------------------------------- Relocation::new

#[test]
fn relocation_computes_the_destination_under_the_same_projects_root() {
    let fx = Fixture::new();
    assert_eq!(
        fx.relocation.dest_dir(),
        fx.projects().join(encode_dir(Path::new(TARGET)))
    );
    assert_eq!(
        fx.relocation.dest_transcript(),
        fx.relocation.dest_dir().join(format!("{ID}.jsonl"))
    );
    assert_eq!(fx.relocation.session_id(), ID);
}

#[test]
fn relocation_refuses_unsafe_or_pointless_moves() {
    let fx = Fixture::new();
    let source = fx.relocation.source_dir();
    for id in ["", ".", "..", "a/b"] {
        assert!(
            Relocation::new(id, source, PRIMARY, Path::new(TARGET)).is_err(),
            "id {id:?}"
        );
    }
    assert!(Relocation::new(ID, source, "", Path::new(TARGET)).is_err());
    assert!(Relocation::new(ID, source, PRIMARY, Path::new("relative/dir")).is_err());
    let same = Relocation::new(ID, source, PRIMARY, Path::new(PRIMARY)).unwrap_err();
    assert!(same.to_string().contains("already files under"), "got {same}");
}

// ---------------------------------------------------------------- prepare / finish

/// The Phase 2 fixture: primary cwd twice, a descendant cwd, another repo's cwd, a nested
/// `git_state.cwd`, a `\u`-escaped string, and a tool-results self-reference.
fn fixture_transcript(fx: &Fixture) -> (String, String) {
    let tool_src = fx.source_ref(&format!("{ID}/tool-results/abc.txt"));
    let tool_dst = fx.dest_ref(&format!("{ID}/tool-results/abc.txt"));
    let lines = [
        (
            format!(r#"{{"type":"user","cwd":"{PRIMARY}","sessionId":"{ID}","message":{{"content":"hi"}}}}"#),
            format!(r#"{{"type":"user","cwd":"{TARGET}","sessionId":"{ID}","message":{{"content":"hi"}}}}"#),
        ),
        (
            format!(r#"{{"cwd":"{PRIMARY}/sub","type":"assistant"}}"#),
            format!(r#"{{"cwd":"{PRIMARY}/sub","type":"assistant"}}"#),
        ),
        (
            r#"{"type":"user","cwd":"/home/u/other"}"#.to_string(),
            r#"{"type":"user","cwd":"/home/u/other"}"#.to_string(),
        ),
        (
            format!(r#"{{"type":"x","git_state":{{"cwd":"{PRIMARY}"}},"cwd" : "{PRIMARY}","n":1.50}}"#),
            format!(r#"{{"type":"x","git_state":{{"cwd":"{PRIMARY}"}},"cwd" : "{TARGET}","n":1.50}}"#),
        ),
        (
            r#"{"type":"assistant","text":"café ☃ \/ \n","cwd":"/home/u/other"}"#.to_string(),
            r#"{"type":"assistant","text":"café ☃ \/ \n","cwd":"/home/u/other"}"#.to_string(),
        ),
        (
            format!(
                r#"{{"type":"user","toolUseResult":{}}}"#,
                json_str(&format!("Output saved to {tool_src}"))
            ),
            format!(
                r#"{{"type":"user","toolUseResult":{}}}"#,
                json_str(&format!("Output saved to {tool_dst}"))
            ),
        ),
        (r#"{"type":"summary"}"#.to_string(), r#"{"type":"summary"}"#.to_string()),
    ];
    let source = lines.iter().map(|(s, _)| format!("{s}\n")).collect();
    let want = lines.iter().map(|(_, w)| format!("{w}\n")).collect();
    (source, want)
}

fn populate_full_source(fx: &Fixture) -> String {
    let (transcript, want) = fixture_transcript(fx);
    let r = &fx.relocation;
    fx.write(&r.source_transcript(), transcript.as_bytes(), old_mtime(0), 0o600);
    let tree = r.source_tree();
    let sub = format!(
        "{{\"cwd\":\"{PRIMARY}\",\"isSidechain\":true}}\n{{\"text\":{}}}\n",
        json_str(&fx.source_ref(&format!("{ID}/tool-results/abc.txt")))
    );
    fx.write(
        &tree.join("subagents/agent-a1.jsonl"),
        sub.as_bytes(),
        old_mtime(1),
        0o600,
    );
    // not a transcript: copied verbatim even though it carries the primary cwd
    let meta = format!("{{\"cwd\":\"{PRIMARY}\"}}");
    fx.write(
        &tree.join("subagents/agent-a1.meta.json"),
        meta.as_bytes(),
        old_mtime(2),
        0o664,
    );
    fx.write(
        &tree.join("tool-results/abc.txt"),
        b"tool output\n",
        old_mtime(3),
        0o664,
    );
    fx.write(
        &tree.join("tool-results/pdf-1/page-1.png"),
        b"\x89PNG\xff\x00",
        old_mtime(4),
        0o664,
    );
    want
}

#[test]
fn prepare_and_finish_relocate_the_full_fixture() {
    let fx = Fixture::new();
    let want = populate_full_source(&fx);
    let r = &fx.relocation;
    let source_before = tree_state(r.source_dir());

    let prepared = prepare(r).unwrap();

    // The source is untouched by prepare.
    assert_eq!(tree_state(r.source_dir()), source_before);
    assert!(prepared.changed_sources().unwrap().is_empty());

    let got = fs::read_to_string(r.dest_transcript()).unwrap();
    assert_eq!(got, want, "primary cwds rewritten, everything else byte-identical");
    assert_eq!(
        got.matches(&format!("\"cwd\":\"{PRIMARY}\"")).count(),
        1,
        "only the nested cwd keeps it"
    );
    assert_eq!(got.matches(&format!("\"cwd\":\"{PRIMARY}/sub\"")).count(), 1);
    assert_eq!(got.matches("\"cwd\":\"/home/u/other\"").count(), 2);
    let old_prefix = json_str(&fx.source_ref(ID));
    let old_prefix = old_prefix.trim_matches('"');
    let dest_state = tree_state(r.dest_dir());
    for (path, (bytes, ..)) in &dest_state {
        assert!(
            !String::from_utf8_lossy(bytes).contains(old_prefix),
            "{} still names the old location",
            path.display()
        );
    }

    // Subagent transcript rewritten; other files verbatim; mtimes and modes kept.
    let tree = format!("{ID}/");
    let sub = &dest_state[&PathBuf::from(format!("{tree}subagents/agent-a1.jsonl"))];
    assert!(String::from_utf8_lossy(&sub.0).starts_with(&format!("{{\"cwd\":\"{TARGET}\"")));
    for (path, (bytes, mtime, mode)) in &source_before {
        let dest = &dest_state[path];
        assert_eq!(
            (dest.1, dest.2),
            (*mtime, *mode),
            "{} keeps mtime and mode",
            path.display()
        );
        let rewritten = path.extension().is_some_and(|e| e == "jsonl");
        assert_eq!(
            &dest.0 == bytes,
            !rewritten,
            "{} copied verbatim iff not a transcript",
            path.display()
        );
    }
    assert_eq!(dest_state.len(), source_before.len());

    match finish(prepared).unwrap() {
        Finished::Removed { leftovers } => assert!(leftovers.is_empty(), "{leftovers:?}"),
        other => panic!("expected Removed, got {other:?}"),
    }
    assert!(!r.source_transcript().exists());
    assert!(!r.source_tree().exists());
    assert!(
        r.source_dir().exists(),
        "the source project dir itself is not ours to remove"
    );
    assert_eq!(tree_state(r.dest_dir()), dest_state);
}

#[test]
fn a_parent_only_session_relocates() {
    let fx = Fixture::new();
    let r = &fx.relocation;
    let line = format!("{{\"cwd\":\"{PRIMARY}\"}}\n");
    fx.write(&r.source_transcript(), line.as_bytes(), old_mtime(0), 0o600);

    let prepared = prepare(r).unwrap();
    assert_eq!(prepared.created().count(), 2, "the dest project dir and the transcript");
    assert!(!r.dest_tree().exists());
    match finish(prepared).unwrap() {
        Finished::Removed { leftovers } => assert!(leftovers.is_empty()),
        other => panic!("expected Removed, got {other:?}"),
    }

    assert!(!r.source_transcript().exists());
    assert_eq!(
        fs::read_to_string(r.dest_transcript()).unwrap(),
        format!("{{\"cwd\":\"{TARGET}\"}}\n")
    );
    assert_eq!(
        fs::metadata(r.dest_transcript()).unwrap().modified().unwrap(),
        old_mtime(0)
    );
}

/// The transcript itself must be a regular file: a symlink there would have the move copy, then
/// delete, whatever it points at.
///
/// BITES: accept any file type for the transcript in `snapshot` and the symlink is followed.
#[test]
fn prepare_refuses_a_transcript_that_is_a_symlink() {
    let fx = Fixture::new();
    let real = fx.tmp.path().join("real.jsonl");
    fs::write(&real, b"{}\n").unwrap();
    std::os::unix::fs::symlink(&real, fx.relocation.source_transcript()).unwrap();
    let err = prepare(&fx.relocation).unwrap_err();
    assert!(err.to_string().contains("not a regular file"), "got {err}");
    assert!(!fx.relocation.dest_dir().exists());
    assert_eq!(fs::read(&real).unwrap(), b"{}\n");
}

#[test]
fn prepare_refuses_a_session_with_no_live_transcript() {
    let fx = Fixture::new();
    let err = prepare(&fx.relocation).unwrap_err();
    assert!(err.to_string().contains("no live transcript"), "got {err}");
    assert!(!fx.relocation.dest_dir().exists());
}

/// Abort after a failure injected between prepare and the commit (a failed re-check or catalog
/// write): the source is byte-identical and no destination file remains.
#[test]
fn abort_after_prepare_restores_the_destination_and_leaves_the_source() {
    let fx = Fixture::new();
    populate_full_source(&fx);
    let r = &fx.relocation;
    let source_before = tree_state(r.source_dir());

    let prepared = prepare(r).unwrap();
    assert!(r.dest_transcript().exists());
    prepared.abort().unwrap();

    assert_eq!(tree_state(r.source_dir()), source_before);
    assert!(
        !r.dest_dir().exists(),
        "the dest project dir prepare created is gone too"
    );
}

/// A failure injected INSIDE prepare (a malformed subagent line, found after the parent transcript
/// was already published) rolls back everything written so far.
///
/// BITES: drop the `prepared.abort()` call in `prepare`'s error arm and the dest transcript stays.
#[test]
fn a_failure_inside_prepare_rolls_back_every_written_file() {
    let fx = Fixture::new();
    populate_full_source(&fx);
    let r = &fx.relocation;
    let bad = format!("{{\"cwd\":\"{PRIMARY}\"");
    fx.write(
        &r.source_tree().join("subagents/agent-zz.jsonl"),
        bad.as_bytes(),
        old_mtime(9),
        0o600,
    );
    let source_before = tree_state(r.source_dir());

    let err = prepare(r).unwrap_err();

    assert!(format!("{err:#}").contains("agent-zz.jsonl"), "got {err:#}");
    assert_eq!(tree_state(r.source_dir()), source_before);
    assert!(!r.dest_dir().exists());
}

/// A destination created after preflight is never overwritten, and prepare's own rollback does not
/// remove a project dir it did not create.
#[test]
fn a_destination_created_after_preflight_is_not_overwritten() {
    let fx = Fixture::new();
    populate_full_source(&fx);
    let r = &fx.relocation;
    let source_before = tree_state(r.source_dir());
    fx.write(&r.dest_transcript(), b"someone else's\n", old_mtime(50), 0o644);
    let dest_before = tree_state(r.dest_dir());

    let err = prepare(r).unwrap_err();

    assert!(format!("{err:#}").contains("failed to publish new file"), "got {err:#}");
    assert_eq!(
        tree_state(r.dest_dir()),
        dest_before,
        "the foreign file is byte-identical"
    );
    assert_eq!(tree_state(r.source_dir()), source_before);
}

/// A regular file sitting where the destination project dir belongs is refused at the dir itself.
///
/// BITES: accept `AlreadyExists` without checking the path is a dir and prepare goes on to write
/// under a file, failing later with a different error.
#[test]
fn a_file_where_the_destination_project_dir_belongs_is_refused() {
    let fx = Fixture::new();
    populate_full_source(&fx);
    let r = &fx.relocation;
    fs::write(r.dest_dir(), b"in the way").unwrap();

    let err = prepare(r).unwrap_err();

    assert!(
        err.to_string()
            .contains(&format!("failed to create {}", r.dest_dir().display())),
        "got {err:#}"
    );
    assert_eq!(fs::read(r.dest_dir()).unwrap(), b"in the way");
}

/// Abort succeeds when what prepare created is already gone: a missing path needs no rollback.
///
/// BITES: treat `NotFound` from `remove_file` or `remove_dir` as a failure and abort errors.
#[test]
fn abort_succeeds_when_the_destination_is_already_gone() {
    let fx = Fixture::new();
    populate_full_source(&fx);
    let r = &fx.relocation;
    let prepared = prepare(r).unwrap();
    assert!(prepared.created().count() > 1);
    fs::remove_dir_all(r.dest_dir()).unwrap();

    prepared.abort().unwrap();
}

#[test]
fn an_existing_destination_session_dir_is_refused_even_for_a_parent_only_session() {
    let fx = Fixture::new();
    let r = &fx.relocation;
    fx.write(&r.source_transcript(), b"{\"a\":1}\n", old_mtime(0), 0o600);
    fx.write(
        &r.dest_tree().join("tool-results/x.txt"),
        b"theirs",
        old_mtime(5),
        0o644,
    );
    let dest_before = tree_state(r.dest_dir());

    let err = prepare(r).unwrap_err();

    assert!(err.to_string().contains("destination already exists"), "got {err}");
    assert_eq!(tree_state(r.dest_dir()), dest_before);
}

#[test]
fn a_symlink_in_the_session_dir_is_refused_before_any_write() {
    let fx = Fixture::new();
    populate_full_source(&fx);
    let r = &fx.relocation;
    std::os::unix::fs::symlink("/etc/passwd", r.source_tree().join("tool-results/link")).unwrap();

    let err = prepare(r).unwrap_err();

    assert!(err.to_string().contains("non-regular file"), "got {err}");
    assert!(!r.dest_dir().exists());
}

/// Step 6: a live writer appended after prepare. Both copies stay and nothing is removed.
#[test]
fn finish_keeps_both_copies_when_the_source_grew() {
    let fx = Fixture::new();
    populate_full_source(&fx);
    let r = &fx.relocation;
    let prepared = prepare(r).unwrap();
    let dest_before = tree_state(r.dest_dir());
    let mut grown = fs::read(r.source_transcript()).unwrap();
    grown.extend_from_slice(b"{\"type\":\"user\"}\n");
    fs::write(r.source_transcript(), &grown).unwrap();
    let source_before = tree_state(r.source_dir());

    match finish(prepared).unwrap() {
        Finished::SourceChanged { changed, source, dest } => {
            assert_eq!(changed, vec![r.source_transcript()]);
            assert_eq!((source, dest), (r.source_transcript(), r.dest_transcript()));
        }
        other => panic!("expected SourceChanged, got {other:?}"),
    }
    assert_eq!(tree_state(r.source_dir()), source_before);
    assert_eq!(tree_state(r.dest_dir()), dest_before);
}

#[test]
fn changed_sources_sees_a_file_added_under_the_session_dir() {
    let fx = Fixture::new();
    populate_full_source(&fx);
    let r = &fx.relocation;
    let prepared = prepare(r).unwrap();
    let added = r.source_tree().join("tool-results/new.txt");
    fs::write(&added, b"late").unwrap();

    assert_eq!(prepared.changed_sources().unwrap(), vec![added]);
    prepared.abort().unwrap();
}

/// A removed file, a changed file, and an added file each show up once, by path.
#[test]
fn changed_sources_reports_removed_changed_and_added_once_each() {
    let fx = Fixture::new();
    populate_full_source(&fx);
    let r = &fx.relocation;
    let prepared = prepare(r).unwrap();
    let tree = r.source_tree();
    let removed = tree.join("tool-results/abc.txt");
    let changed = tree.join("subagents/agent-a1.jsonl");
    let added = tree.join("tool-results/new.txt");
    fs::remove_file(&removed).unwrap();
    let mut grown = fs::read(&changed).unwrap();
    grown.extend_from_slice(b"{}\n");
    fs::write(&changed, &grown).unwrap();
    fs::write(&added, b"late").unwrap();

    let mut got = prepared.changed_sources().unwrap();
    got.sort();
    let mut want = vec![removed, changed, added];
    want.sort();
    assert_eq!(got, want);
    prepared.abort().unwrap();
}

#[test]
fn is_subagent_transcript_matches_only_direct_subagent_jsonl() {
    assert!(is_subagent_transcript(Path::new("subagents/agent-a.jsonl")));
    assert!(!is_subagent_transcript(Path::new("subagents/agent-a.meta.json")));
    assert!(!is_subagent_transcript(Path::new("subagents/deep/agent-a.jsonl")));
    assert!(!is_subagent_transcript(Path::new("tool-results/agent-a.jsonl")));
    assert!(!is_subagent_transcript(Path::new("agent-a.jsonl")));
}
