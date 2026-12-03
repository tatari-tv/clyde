#![allow(clippy::unwrap_used)]

use super::*;
use common::repo::ProbeOutcome;

const SOURCE: &str = "/p/-w-old/aaaa1111-0000-0000-0000-000000000000.jsonl";
const DEST: &str = "/p/-w-new/aaaa1111-0000-0000-0000-000000000000.jsonl";
const ELSEWHERE: &str = "/p/-w-third/aaaa1111-0000-0000-0000-000000000000.jsonl";

fn row() -> RelocateRow {
    RelocateRow {
        cwd: "/w/new".to_string(),
        project_dir: "/p/-w-new".to_string(),
        transcript_path: DEST.to_string(),
        facts: DestFacts {
            probe: ProbeOutcome::NotARepo,
            resolved: None,
            repo_probe: None,
            repo_host: None,
            repo_host_slug: None,
        },
    }
}

/// The catalog row as step 8 re-reads it: `cwd`, `project_dir`, `transcript_path` as given.
fn record(cwd: &str, project_dir: &str, transcript: &str) -> SessionRecord {
    SessionRecord {
        id: 1,
        session_id: "aaaa1111-0000-0000-0000-000000000000".to_string(),
        cwd: Some(cwd.to_string()),
        project_dir: project_dir.to_string(),
        transcript_path: PathBuf::from(transcript),
        title: None,
        first_prompt: None,
        summary: None,
        tags: vec![],
        tags_source: None,
        git_branch: None,
        repo: None,
        repo_source: None,
        model: None,
        n_msgs: 0,
        created: None,
        activity_at: None,
        modified: Utc::now(),
        cost: None,
        host: "testhost".to_string(),
        archived: false,
        staged_path: None,
    }
}

#[test]
fn verify_step_holds_when_the_row_says_what_the_commit_wrote() {
    let now = record("/w/new", "/p/-w-new", DEST);
    assert_eq!(verify_step(&now, &row(), SOURCE, None), VerifyStep::Holds);
}

/// A racing reindex wrote the old location back: the row still names this move's source, so it is
/// this move's to re-apply, against the value now stored.
#[test]
fn verify_step_reapplies_a_row_a_reindex_reverted() {
    let now = record("/w/old", "/p/-w-old", SOURCE);
    assert_eq!(
        verify_step(&now, &row(), SOURCE, None),
        VerifyStep::Reapply {
            expected: SOURCE.to_string()
        }
    );
    let repo_drift = SessionRecord {
        repo: Some("tatari-tv/old".to_string()),
        ..record("/w/new", "/p/-w-new", DEST)
    };
    assert_eq!(
        verify_step(&repo_drift, &row(), SOURCE, None),
        VerifyStep::Reapply {
            expected: DEST.to_string()
        }
    );
}

/// Another move of the same id committed after this one: its row names a third transcript. This
/// move must not overwrite it.
///
/// BITES: drop the ownership check and the drifted cwd makes this `Reapply`, which overwrites the
/// later move's row.
#[test]
fn verify_step_leaves_a_row_another_writer_moved() {
    let now = record("/w/third", "/p/-w-third", ELSEWHERE);
    assert_eq!(
        verify_step(&now, &row(), SOURCE, None),
        VerifyStep::Superseded {
            transcript: PathBuf::from(ELSEWHERE)
        }
    );
}
