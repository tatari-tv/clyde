#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use common::EfficiencyConfig;
use common::time::{day_span, parse_rfc3339};
use jiff::{Timestamp, ZonedDateTime};
use session::ParsedSession;
use sessions::{Db, ExportContext, ExportFilters};

use super::*;
use crate::extract::extract_one;
use crate::fold::fold;
use crate::score::scored;

/// `reposlugs-ptns: ["tatari-tv/*"]`, named explicitly: the work fixtures in this file are all
/// `tatari-tv` rows, and no classifier test leans on an implicit default.
fn tatari_wide_ptns() -> Vec<common::repo::ptn::ReposlugPtn> {
    vec![common::repo::ptn::ReposlugPtn::parse("tatari-tv/*").unwrap()]
}

const MULTI_SUBAGENT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/efficiency/multi-subagent.jsonl"
);

/// The session id `common::scan` derives for a parent transcript is the file STEM, so the on-disk
/// filename and the catalog row's `session_id` must be this exact UUID-v4 for the two to line up.
const SID: &str = "00000000-0000-4000-8000-000000000abc";

fn config() -> EfficiencyConfig {
    EfficiencyConfig::default()
}

fn dt(s: &str) -> Timestamp {
    parse_rfc3339(s).unwrap()
}

/// A `SessionEfficiency` computed through the REAL pipeline on the multi-subagent fixture.
fn real_session_efficiency() -> crate::fold::SessionEfficiency {
    let fe = extract_one(Path::new(MULTI_SUBAGENT)).unwrap();
    scored(fold(SID, &[fe]), &config())
}

/// The single-computation-path guarantee: the three flat ranking scalars an [`OwnedEfficiency`]
/// materializes are BYTE-identical to the values sitting inside its own serialized `efficiency_json`
/// (they were pulled from the SAME aggregate). BITES: source a scalar from anywhere but the
/// serialized struct and this diverges.
#[test]
fn from_session_scalars_match_the_serialized_json() {
    let session = real_session_efficiency();
    let owned = OwnedEfficiency::from_session(&CollectedSession {
        session_id: SID.to_string(),
        last_active: ZonedDateTime::now(),
        efficiency: session,
        outcomes: crate::outcome::Outcomes::default(),
    })
    .unwrap();

    let value: serde_json::Value = serde_json::from_str(&owned.efficiency_json).unwrap();
    let agg = &value["aggregate"];

    // cache-read-share: Option<f64> -- None serializes to JSON null.
    match owned.cache_read_share {
        Some(share) => assert_eq!(
            agg["cache-read-share"].as_f64().unwrap(),
            share,
            "cache_read_share scalar must equal the aggregate value inside the JSON"
        ),
        None => assert!(
            agg["cache-read-share"].is_null(),
            "a None cache_read_share scalar must correspond to JSON null"
        ),
    }
    assert_eq!(
        agg["raw"]["tool-errors"].as_i64().unwrap(),
        owned.tool_errors,
        "tool_errors scalar must equal aggregate.raw.tool-errors in the JSON"
    );
    assert_eq!(
        agg["raw"]["cost-usd"].as_f64().unwrap(),
        owned.cost_usd,
        "cost_usd scalar must equal aggregate.raw.cost-usd in the JSON"
    );
}

/// End-to-end backfill: an EXISTING catalog row with `efficiency_json IS NULL` (the exact state a v6
/// migration leaves every old session in) gets POPULATED by `reindex_efficiency`, and its
/// `updated_at` revision is UNCHANGED -- writing a derived annotation must not move the export cursor.
/// BITES: drop the trigger-suppression in `set_efficiency_many` and `updated_at` advances; skip the
/// `efficiency IS NULL` recompute and the row stays null.
#[test]
fn reindex_populates_null_sessions_without_bumping_updated_at() {
    // A real projects tree: <projects>/<project>/<SID>.jsonl carrying the fixture transcript.
    let tmp = tempfile::TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let project = projects.join("-home-alice-repos-example-org-widget");
    std::fs::create_dir_all(&project).unwrap();
    let transcript = project.join(format!("{SID}.jsonl"));
    std::fs::copy(MULTI_SUBAGENT, &transcript).unwrap();

    // A catalog row for that session, efficiency NULL (as a fresh index / post-migration leaves it).
    let db = Db::open_memory().unwrap();
    let parsed = ParsedSession {
        session_id: SID.to_string(),
        cwd: Some(PathBuf::from("/home/alice/repos/example-org/widget")),
        project_dir: project.clone(),
        ai_title: Some("widget work".to_string()),
        first_prompt: Some("first".to_string()),
        command_name: None,
        git_branch: Some("main".to_string()),
        model: Some("claude-opus-4-8".to_string()),
        n_msgs: 11,
        created: Some(dt("2026-06-20T10:00:00Z")),
        activity_at: None,
        modified: dt("2026-06-21T10:00:00Z"),
        body: "indexed body".to_string(),
        jsonl_paths: vec![transcript.clone()],
    };
    db.upsert_session(&parsed, "host-01").unwrap();

    // Before: the row is a backfill candidate, and its export record has no efficiency.
    let candidate_ids: Vec<String> = db
        .sessions_missing_efficiency()
        .unwrap()
        .into_iter()
        .map(|c| c.session_id)
        .collect();
    assert_eq!(
        candidate_ids,
        vec![SID.to_string()],
        "the freshly-indexed row must report as missing efficiency"
    );
    let ctx = ExportContext {
        now: dt("2026-07-01T00:00:00Z"),
        dormant_after: day_span(7),
        host: "host-01".to_string(),
        scope_policy: session::ScopePolicy::new(&[std::path::PathBuf::from("/home/alice/repos")], &tatari_wide_ptns()),
        work_remote_hosts: vec!["github.com".to_string()],
    };
    let before = db.export(&ExportFilters::default(), &ctx).unwrap();
    let updated_at_before = before.sessions[0].updated_at;
    assert!(
        before.sessions[0].efficiency.is_none(),
        "efficiency must be null before the reindex pass"
    );

    // Run the backfill pass.
    let stats = reindex_efficiency(&db, &config(), &[]).unwrap();
    assert_eq!(stats.candidates, 1, "one un-annotated session");
    assert_eq!(stats.computed, 1, "it is found on disk and computed");
    assert_eq!(stats.written, 1, "and written");

    // After: no longer a candidate, efficiency populated, updated_at UNCHANGED.
    assert!(
        db.sessions_missing_efficiency().unwrap().is_empty(),
        "the backfilled session must no longer report as missing efficiency"
    );
    assert_eq!(stats.unrecoverable, 0, "the live transcript was there to price");
    // The fixture names only `claude-opus-4-7` / `claude-opus-4-8`, both priced by the embedded feed,
    // so the standing `unpriced` ledger line reads 0 rather than being absent.
    assert_eq!(stats.unpriced, 0, "every model in this fixture prices");
    let after = db.export(&ExportFilters::default(), &ctx).unwrap();
    assert_eq!(
        after.sessions[0].updated_at, updated_at_before,
        "writing efficiency must NOT advance updated_at (it is a derived read-side annotation)"
    );
    let eff = after.sessions[0]
        .efficiency
        .as_ref()
        .expect("efficiency must be populated after the reindex pass");
    assert_eq!(
        eff["session-id"].as_str(),
        Some(SID),
        "the stored efficiency blob is the computed SessionEfficiency for this session"
    );
    assert!(
        eff["subagents"].as_array().map(|a| !a.is_empty()).unwrap_or(false),
        "the multi-subagent fixture yields a non-empty per-subagent breakdown: {eff}"
    );

    // A second pass is a no-op (idempotent): nothing left to annotate, cursor still unchanged.
    let again = reindex_efficiency(&db, &config(), &[]).unwrap();
    assert_eq!(again.candidates, 0, "second pass finds nothing to do");
    assert_eq!(again.written, 0);
    let after2 = db.export(&ExportFilters::default(), &ctx).unwrap();
    assert_eq!(
        after2.sessions[0].updated_at, updated_at_before,
        "an idempotent second pass still does not move the cursor"
    );
}

const SID2: &str = "11111111-1111-4111-8111-111111111def";

/// Reindex persists BOTH Phase 2 catalog extensions for a real session: per-model `TokenTotals` land
/// inside `efficiency_json` (`aggregate.raw.by-model`), and the relocated per-session `Outcomes` land
/// in the dedicated `outcome_json` column. BITES: drop the `by_model` fold in `add_usage` and the
/// `by-model` map is empty; drop the `outcome::union` call in `build_session` and `outcome_json` is
/// an empty object missing the commit/edit.
#[test]
fn reindex_persists_per_model_tokens_and_outcomes() {
    let tmp = tempfile::TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let project = projects.join("-home-alice-repos-example-org-widget");
    std::fs::create_dir_all(&project).unwrap();
    let transcript = project.join(format!("{SID2}.jsonl"));
    // A transcript mixing two models (per-model token split) with a commit + a confirmed Edit
    // (outcomes). The token records carry `usage`; the outcome records carry gitOperation / tool_use.
    let lines = [
        format!(
            r#"{{"type":"assistant","sessionId":"{SID2}","message":{{"role":"assistant","model":"claude-opus-4-8","usage":{{"input_tokens":100,"output_tokens":50,"cache_read_input_tokens":0,"cache_creation_input_tokens":200}}}}}}"#
        ),
        format!(
            r#"{{"type":"assistant","sessionId":"{SID2}","message":{{"role":"assistant","model":"<synthetic>","usage":{{"input_tokens":10,"output_tokens":5}}}}}}"#
        ),
        format!(
            r#"{{"type":"user","sessionId":"{SID2}","toolUseResult":{{"gitOperation":{{"commit":{{"sha":"abc123","kind":"committed"}}}}}}}}"#
        ),
        format!(
            r#"{{"type":"assistant","sessionId":"{SID2}","message":{{"content":[{{"type":"tool_use","id":"e1","name":"Edit","input":{{"file_path":"/r/a.rs"}}}}]}}}}"#
        ),
        format!(
            r#"{{"type":"user","sessionId":"{SID2}","message":{{"content":[{{"type":"tool_result","tool_use_id":"e1","is_error":false,"content":"ok"}}]}}}}"#
        ),
    ];
    std::fs::write(&transcript, lines.join("\n")).unwrap();

    let db = Db::open_memory().unwrap();
    let parsed = ParsedSession {
        session_id: SID2.to_string(),
        cwd: Some(PathBuf::from("/home/alice/repos/example-org/widget")),
        project_dir: project.clone(),
        ai_title: Some("widget work".to_string()),
        first_prompt: Some("first".to_string()),
        command_name: None,
        git_branch: Some("main".to_string()),
        model: Some("claude-opus-4-8".to_string()),
        n_msgs: 5,
        created: Some(dt("2026-06-20T10:00:00Z")),
        activity_at: None,
        modified: dt("2026-06-21T10:00:00Z"),
        body: "indexed body".to_string(),
        jsonl_paths: vec![transcript.clone()],
    };
    db.upsert_session(&parsed, "host-01").unwrap();

    let stats = reindex_efficiency(&db, &config(), &[]).unwrap();
    assert_eq!(stats.written, 1, "the session is annotated");

    // Per-model tokens are inside efficiency_json (aggregate.raw.by-model), kebab-case.
    let eff_json = db.get_efficiency_json(SID2).unwrap().expect("efficiency persisted");
    let eff: serde_json::Value = serde_json::from_str(&eff_json).unwrap();
    let by_model = &eff["aggregate"]["raw"]["by-model"];
    assert_eq!(
        by_model["claude-opus-4-8"]["input"].as_u64(),
        Some(100),
        "opus input tokens: {eff_json}"
    );
    assert_eq!(by_model["claude-opus-4-8"]["output"].as_u64(), Some(50));
    assert_eq!(by_model["claude-opus-4-8"]["cache-5m-write"].as_u64(), Some(200));
    assert_eq!(by_model["<synthetic>"]["input"].as_u64(), Some(10));
    assert_eq!(by_model["<synthetic>"]["output"].as_u64(), Some(5));

    // Outcomes are in the dedicated outcome_json column, parseable back into the relocated shape.
    let outcome_json = db
        .get_outcome_json(SID2)
        .unwrap()
        .expect("outcome_json persisted (non-NULL)");
    let outcomes: crate::outcome::Outcomes = serde_json::from_str(&outcome_json).unwrap();
    assert_eq!(outcomes.commits, vec!["abc123".to_string()], "committed sha persisted");
    assert_eq!(outcomes.files_edited, 1, "one confirmed Edit persisted");
    assert!(outcomes.prs.is_empty());
}

const SID_UNPRICED: &str = "55555555-5555-4555-8555-555555555fab";

/// A model the embedded feed cannot price, carrying REAL tokens, is disclosed all the way through the
/// persisted blob AND counted in [`PersistStats::unpriced`], so a `clyde session reindex` run says out
/// loud that some of its dollars are missing instead of storing a confident-looking low `cost_usd`.
///
/// BITES: restore the bare `unwrap_or_else(|| 0.0)` in `RawCounters::add_usage` and both the blob's
/// `unpriced-models` and this count go empty/zero while `cost-usd` stays low. Drop the
/// `unpriced_models.is_empty()` filter in `reindex_efficiency` and the count stops tracking the blob.
#[test]
fn reindex_discloses_and_counts_a_session_whose_model_could_not_be_priced() {
    let tmp = tempfile::TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let project = projects.join("-home-alice-repos-example-org-widget");
    std::fs::create_dir_all(&project).unwrap();
    let transcript = project.join(format!("{SID_UNPRICED}.jsonl"));
    // One priced turn plus one turn on a model no feed carries, with real tokens on both. The priced
    // turn is what makes the assertion below meaningful: `cost-usd` is non-zero yet still LOW.
    let lines = [
        format!(
            r#"{{"type":"assistant","sessionId":"{SID_UNPRICED}","message":{{"role":"assistant","model":"claude-opus-4-8","usage":{{"input_tokens":100,"output_tokens":50,"cache_read_input_tokens":0,"cache_creation_input_tokens":200}}}}}}"#
        ),
        format!(
            r#"{{"type":"assistant","sessionId":"{SID_UNPRICED}","message":{{"role":"assistant","model":"claude-not-in-any-feed-9","usage":{{"input_tokens":9000,"output_tokens":4000}}}}}}"#
        ),
    ];
    std::fs::write(&transcript, lines.join("\n")).unwrap();

    let db = Db::open_memory().unwrap();
    db.upsert_session(&parsed_row(SID_UNPRICED, &project, &transcript), "host-01")
        .unwrap();

    let stats = reindex_efficiency(&db, &config(), &[]).unwrap();
    assert_eq!(stats.computed, 1);
    assert_eq!(
        stats.unpriced, 1,
        "the session's dollars cannot be trusted, and the ledger says so"
    );

    let eff_json = db.get_efficiency_json(SID_UNPRICED).unwrap().expect("annotated");
    let eff: serde_json::Value = serde_json::from_str(&eff_json).unwrap();
    assert_eq!(
        eff["aggregate"]["raw"]["unpriced-models"],
        serde_json::json!(["claude-not-in-any-feed-9"]),
        "the unpriced model is named in the persisted blob, which is what MCP `session_efficiency` \
         and `clyde efficiency session` pass through verbatim: {eff_json}"
    );
    // The priced turn still priced: the disclosure rides ALONGSIDE the dollars, it does not replace
    // them, and the unpriced turn's 13,000 tokens contributed exactly $0 of that figure.
    let cost = eff["aggregate"]["raw"]["cost-usd"].as_f64().unwrap();
    assert!(cost > 0.0, "the opus turn priced: {eff_json}");
    assert_eq!(
        eff["aggregate"]["raw"]["by-model"]["claude-not-in-any-feed-9"]["total"].as_u64(),
        Some(13000),
        "the unpriced model's tokens are still counted, so the gap is quantifiable"
    );
}

const SID_ARCHIVED: &str = "22222222-2222-4222-8222-2222222222ab";
const SID_GONE: &str = "33333333-3333-4333-8333-3333333333cd";

/// A catalog row for `session_id` whose transcript is `transcript` inside `project`.
fn parsed_row(session_id: &str, project: &Path, transcript: &Path) -> ParsedSession {
    ParsedSession {
        session_id: session_id.to_string(),
        cwd: Some(PathBuf::from("/home/alice/repos/example-org/widget")),
        project_dir: project.to_path_buf(),
        ai_title: Some("widget work".to_string()),
        first_prompt: Some("first".to_string()),
        command_name: None,
        git_branch: Some("main".to_string()),
        model: Some("claude-opus-4-8".to_string()),
        n_msgs: 11,
        created: Some(dt("2026-06-20T10:00:00Z")),
        activity_at: None,
        modified: dt("2026-06-21T10:00:00Z"),
        body: "indexed body".to_string(),
        jsonl_paths: vec![transcript.to_path_buf()],
    }
}

/// THE regression this design doc exists for: an ARCHIVED row with a staged copy MUST be priced.
///
/// `archived` means the live transcript was TTL-reaped, not that the session cost nothing, and clyde
/// staged a durable copy precisely so the spend survives. On `desk.lan` 199 of June's 558 catalog
/// rows were in exactly this state, every one with `cost_usd IS NULL`, which is what made
/// `report collect` read 51.8% under the settled Analytics ground truth.
///
/// BITES: re-add `AND archived = 0` to `Db::sessions_missing_efficiency` and `candidates` drops to 0,
/// so `computed` does too and the staged spend stays unpriced forever.
#[test]
fn reindex_prices_an_archived_row_from_its_staged_copy() {
    let tmp = tempfile::TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let project = projects.join("-home-alice-repos-example-org-widget");
    std::fs::create_dir_all(&project).unwrap();
    let transcript = project.join(format!("{SID_ARCHIVED}.jsonl"));
    std::fs::copy(MULTI_SUBAGENT, &transcript).unwrap();

    let db = Db::open_memory().unwrap();
    db.upsert_session(&parsed_row(SID_ARCHIVED, &project, &transcript), "host-01")
        .unwrap();

    // Stage a durable copy, then reap the live transcript: exactly the sequence the 30-day TTL
    // produces on a machine where `clyde session stage` ran first.
    let staged = tmp.path().join("staged").join(SID_ARCHIVED);
    std::fs::create_dir_all(&staged).unwrap();
    std::fs::copy(MULTI_SUBAGENT, staged.join(format!("{SID_ARCHIVED}.jsonl"))).unwrap();
    db.set_staged_path(SID_ARCHIVED, &staged).unwrap();
    std::fs::remove_file(&transcript).unwrap();
    assert_eq!(
        db.reconcile_archived().unwrap(),
        1,
        "the reaped row is flagged archived"
    );

    let stats = reindex_efficiency(&db, &config(), &[]).unwrap();
    assert_eq!(stats.candidates, 1, "an archived row is still a candidate");
    assert_eq!(stats.computed, 1, "and it is PRICED, from the staged copy");
    assert_eq!(stats.unrecoverable, 0, "its bytes were recoverable");
    assert_eq!(stats.written, 1);

    // efficiency_json is populated, and carries a real cost (the scalar `cost_usd` column is
    // materialized from this same aggregate; `from_session_scalars_match_the_serialized_json` pins
    // that equality, so asserting the JSON here asserts the column too).
    let eff_json = db
        .get_efficiency_json(SID_ARCHIVED)
        .unwrap()
        .expect("the archived row must be annotated");
    let eff: serde_json::Value = serde_json::from_str(&eff_json).unwrap();
    assert_eq!(eff["session-id"].as_str(), Some(SID_ARCHIVED));
    assert!(
        eff["aggregate"]["raw"]["cost-usd"].is_number(),
        "a priced archived row carries a numeric cost-usd: {eff_json}"
    );
    assert!(
        db.sessions_missing_efficiency().unwrap().is_empty(),
        "no longer a backfill candidate"
    );
}

/// The genuinely unrecoverable residue: archived with NO staged copy. Its transcript aged off disk
/// before any staging sweep ran, so its dollars are gone permanently (64 such rows on `desk.lan`,
/// all May 2026). It must be COUNTED, not silently dropped, so `computed < candidates` is always
/// accounted for.
///
/// BITES: treat an empty `pricing_files` result as "just skip it" and `unrecoverable` reads 0 while
/// a candidate vanishes from the ledger with no accounting anywhere.
#[test]
fn reindex_counts_an_archived_row_with_no_staged_copy_as_unrecoverable() {
    let tmp = tempfile::TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let project = projects.join("-home-alice-repos-example-org-widget");
    std::fs::create_dir_all(&project).unwrap();
    let transcript = project.join(format!("{SID_GONE}.jsonl"));
    std::fs::copy(MULTI_SUBAGENT, &transcript).unwrap();

    let db = Db::open_memory().unwrap();
    db.upsert_session(&parsed_row(SID_GONE, &project, &transcript), "host-01")
        .unwrap();

    // Reap the live transcript WITHOUT ever staging it.
    std::fs::remove_file(&transcript).unwrap();
    assert_eq!(db.reconcile_archived().unwrap(), 1);

    let stats = reindex_efficiency(&db, &config(), &[]).unwrap();
    assert_eq!(stats.candidates, 1, "it is still offered as a candidate");
    assert_eq!(stats.computed, 0, "but there are no bytes anywhere to price");
    assert_eq!(stats.unrecoverable, 1, "so it is COUNTED, never silently dropped");
    assert_eq!(stats.written, 0);
    assert_eq!(
        stats.candidates,
        stats.computed + stats.unrecoverable,
        "every candidate is accounted for (acceptance criterion A1)"
    );

    assert!(
        db.get_efficiency_json(SID_GONE).unwrap().is_none(),
        "nothing was invented for a session with no readable bytes"
    );
}

const SID_DORMANT: &str = "44444444-4444-4444-8444-4444444444ef";

/// The Phase 5 sequence at the library seam `cmd_reindex` drives: index -> STAGE dormant -> price.
///
/// A dormant session gets a durable copy BEFORE the TTL can reap it, so its spend is still priceable
/// after its live transcript is gone. This is the causal closure for the 64 unrecoverable rows on
/// desk.lan: without a scheduled staging pass, the 1,486 live-but-dormant sessions with no durable
/// copy were all on track to join them.
///
/// BITES: remove the `stage_dormant` call from `cmd_reindex` and a session reaped before anyone runs
/// `clyde session stage` by hand becomes permanently unpriceable -- `computed` drops to 0 and
/// `unrecoverable` rises to 1 here.
#[test]
fn staging_before_the_efficiency_pass_survives_a_reap() {
    let tmp = tempfile::TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let project = projects.join("-home-alice-repos-example-org-widget");
    std::fs::create_dir_all(&project).unwrap();
    let transcript = project.join(format!("{SID_DORMANT}.jsonl"));
    std::fs::copy(MULTI_SUBAGENT, &transcript).unwrap();

    let db = Db::open_memory().unwrap();
    // `parsed_row`'s `modified` is 2026-06-21, comfortably past any 7d dormancy cutoff.
    db.upsert_session(&parsed_row(SID_DORMANT, &project, &transcript), "host-01")
        .unwrap();

    let staged_root = tmp.path().join("staged");
    let cutoff = dt("2026-07-01T00:00:00Z");

    // First sweep copies the dormant session.
    let first = sessions::stage_dormant(&db, Some(cutoff), &staged_root).unwrap();
    assert_eq!(first.considered, 1);
    assert_eq!(first.staged, 1, "the dormant session is staged: {first:?}");
    assert!(first.files_copied >= 1);
    assert!(
        staged_root
            .join(SID_DORMANT)
            .join(format!("{SID_DORMANT}.jsonl"))
            .is_file()
    );

    // Second sweep is idempotent: `copy_if_newer` compares mtimes, so nothing is re-copied.
    let second = sessions::stage_dormant(&db, Some(cutoff), &staged_root).unwrap();
    assert_eq!(second.staged, 0, "no re-copy on the second sweep: {second:?}");
    assert_eq!(second.up_to_date, 1, "it is reported as already current");
    assert_eq!(second.files_copied, 0);

    // Now the TTL wins: the live transcript is reaped.
    std::fs::remove_file(&transcript).unwrap();
    assert_eq!(db.reconcile_archived().unwrap(), 1);

    // The spend survives, because the staging sweep beat the reap.
    let stats = reindex_efficiency(&db, &config(), &[]).unwrap();
    assert_eq!(stats.candidates, 1);
    assert_eq!(stats.computed, 1, "priced from the staged copy after the reap");
    assert_eq!(stats.unrecoverable, 0, "nothing was lost");
    assert!(db.get_efficiency_json(SID_DORMANT).unwrap().is_some());
}

// ---------------------------------------------------------------------------------------------
// Catalog v15 + reindex: per-day buckets without losing stored accounting.

const SID_V14_GONE: &str = "66666666-6666-4666-8666-6666666666ab";
const SID_V14_MIXED: &str = "77777777-7777-4777-8777-7777777777cd";
const SID_V14_BROKEN: &str = "88888888-8888-4888-8888-8888888888ef";
const USAGE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/efficiency/usage.jsonl");

/// A real blob as a pre-v15 clyde wrote it: the current shape with every `by-day` key removed.
fn v14_blob(session_id: &str) -> String {
    fn strip(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(map) => {
                map.remove("by-day");
                map.values_mut().for_each(strip);
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let fe = extract_one(Path::new(MULTI_SUBAGENT)).unwrap();
    let mut json = serde_json::to_value(scored(fold(session_id, &[fe]), &config())).unwrap();
    strip(&mut json);
    let blob = json.to_string();
    assert!(!blob.contains("by-day"));
    blob
}

/// Write a v14 catalog at `path` holding `rows` `(session id, transcript, staged dir)`, each
/// annotated with a pre-v15 blob, then stamp `user_version = 14`.
fn build_v14_catalog(path: &Path, project: &Path, rows: &[(&str, &Path, Option<&Path>)]) {
    let db = Db::open_at(path).unwrap();
    for (sid, transcript, staged) in rows {
        db.upsert_session(&parsed_row(sid, project, transcript), "host-01")
            .unwrap();
        if let Some(staged) = staged {
            db.set_staged_path(sid, staged).unwrap();
        }
        let blob = v14_blob(sid);
        db.set_efficiency_many(&[sessions::EfficiencyWrite {
            session_id: sid,
            efficiency_json: &blob,
            cache_read_share: None,
            tool_errors: 0,
            cost_usd: 9.75,
            outcome_json: "{}",
        }])
        .unwrap();
    }
    drop(db);
    let conn = rusqlite_conn(path);
    conn.pragma_update(None, "user_version", 14i64).unwrap();
}

fn rusqlite_conn(path: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(path).unwrap()
}

fn stored_cost(path: &Path, sid: &str) -> Option<f64> {
    rusqlite_conn(path)
        .query_row("SELECT cost_usd FROM sessions WHERE session_id = ?1", [sid], |r| {
            r.get(0)
        })
        .unwrap()
}

/// The v15 promise for the row a blanket NULL would have lost: a v14 row whose transcript bytes
/// are gone KEEPS its blob and its spend through the v15 migration AND the reindex after it, and is
/// counted `kept`, never `unrecoverable`. BITES: route a bucket-less blob with no bytes to the
/// unrecoverable arm (or NULL it in v15) and the stored accounting is gone.
#[test]
fn migrate_v15_then_reindex_keeps_an_unrecoverable_rows_blob_and_spend() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().join("projects").join("-home-alice-repos-example-org-widget");
    std::fs::create_dir_all(&project).unwrap();
    let path = tmp.path().join("sessions.db");
    let reaped = project.join(format!("{SID_V14_GONE}.jsonl"));
    build_v14_catalog(&path, &project, &[(SID_V14_GONE, &reaped, None)]);
    let before = v14_blob(SID_V14_GONE);

    let db = Db::open_at(&path).unwrap();
    let stats = reindex_efficiency(&db, &config(), &[]).unwrap();
    assert_eq!(stats.candidates, 1, "a bucket-less blob is offered");
    assert_eq!(stats.computed, 0);
    assert_eq!(stats.kept, 1, "its bytes are gone, so its blob stays");
    assert_eq!(
        stats.unrecoverable, 0,
        "its spend is in the catalog, so it is not unrecoverable"
    );
    assert_eq!(stats.candidates, stats.computed + stats.unrecoverable + stats.kept);
    assert_eq!(
        db.get_efficiency_json(SID_V14_GONE).unwrap().as_deref(),
        Some(before.as_str())
    );
    drop(db);
    assert_eq!(stored_cost(&path, SID_V14_GONE), Some(9.75), "and its spend");
}

/// A v14 row for a partly-live, partly-staged session recomputes from the UNION of both layouts:
/// its parent is still live, one subagent survives only in the staged copy. BITES: restore the
/// live-else-staged `pricing_files` and the staged subagent's tokens vanish from the recompute.
#[test]
fn migrate_v15_then_reindex_recomputes_a_mixed_live_staged_session_from_both() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().join("projects").join("-home-alice-repos-example-org-widget");
    std::fs::create_dir_all(&project).unwrap();
    let live_parent = project.join(format!("{SID_V14_MIXED}.jsonl"));
    std::fs::copy(MULTI_SUBAGENT, &live_parent).unwrap();
    let staged = tmp.path().join("staged").join(SID_V14_MIXED);
    std::fs::create_dir_all(staged.join("subagents")).unwrap();
    std::fs::copy(MULTI_SUBAGENT, staged.join(format!("{SID_V14_MIXED}.jsonl"))).unwrap();
    std::fs::copy(USAGE, staged.join("subagents").join("agent-reaped.jsonl")).unwrap();
    let path = tmp.path().join("sessions.db");
    build_v14_catalog(&path, &project, &[(SID_V14_MIXED, &live_parent, Some(&staged))]);

    let db = Db::open_at(&path).unwrap();
    let stats = reindex_efficiency(&db, &config(), &[]).unwrap();
    assert_eq!((stats.computed, stats.recomputed, stats.kept), (1, 1, 0));

    let want = fold(
        SID_V14_MIXED,
        &[
            extract_one(&live_parent).unwrap(),
            extract_one(Path::new(USAGE)).unwrap(),
        ],
    );
    let stored: crate::fold::SessionEfficiency =
        serde_json::from_str(&db.get_efficiency_json(SID_V14_MIXED).unwrap().unwrap()).unwrap();
    assert_eq!(
        stored.aggregate.raw.total_tokens(),
        want.aggregate.raw.total_tokens(),
        "live parent + staged-only subagent, each once"
    );
    let bucketed: u64 = stored
        .aggregate
        .raw
        .by_day
        .values()
        .flat_map(|m| m.values())
        .map(|t| t.total)
        .sum();
    assert_eq!(bucketed, stored.aggregate.raw.total_tokens(), "now bucketed");
    assert!(
        db.sessions_missing_efficiency().unwrap().is_empty(),
        "no longer a candidate"
    );
}

/// A recompute that fails keeps the old blob: one of the row's files cannot be read, so overwriting
/// would trade the stored accounting for part of it. BITES: drop the `failed > 0 && has_blob` arm
/// in `collect_layouts` and the blob is replaced by the readable files alone.
#[cfg(unix)]
#[test]
fn migrate_v15_then_reindex_keeps_the_old_blob_when_a_file_fails_to_extract() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().join("projects").join("-home-alice-repos-example-org-widget");
    std::fs::create_dir_all(project.join(SID_V14_BROKEN).join("subagents")).unwrap();
    let parent = project.join(format!("{SID_V14_BROKEN}.jsonl"));
    std::fs::copy(MULTI_SUBAGENT, &parent).unwrap();
    let unreadable = project.join(SID_V14_BROKEN).join("subagents").join("agent-x.jsonl");
    std::fs::copy(USAGE, &unreadable).unwrap();
    let path = tmp.path().join("sessions.db");
    build_v14_catalog(&path, &project, &[(SID_V14_BROKEN, &parent, None)]);
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&unreadable).is_ok() {
        eprintln!("skipped: running with privileges that read a mode-000 file");
        return;
    }
    let before = v14_blob(SID_V14_BROKEN);

    let db = Db::open_at(&path).unwrap();
    let stats = reindex_efficiency(&db, &config(), &[]).unwrap();
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!((stats.computed, stats.kept, stats.written), (0, 1, 0));
    assert_eq!(
        db.get_efficiency_json(SID_V14_BROKEN).unwrap().as_deref(),
        Some(before.as_str())
    );
}

const SID_V14_TRUNCATED: &str = "99999999-9999-4999-8999-999999999901";

/// A recompute that succeeds on FEWER bytes than the blob saw keeps the blob: the only copy left on
/// disk is a truncated one (a staged copy taken before the session ended), so every file extracts
/// and the recompute is complete for what remains, yet it accounts for fewer tokens than the stored
/// blob. It is counted `kept`, never `computed`. BITES: drop the `recomputed < stored` arm in
/// `collect_layouts` and the blob is overwritten with less accounting.
#[test]
fn migrate_v15_then_reindex_keeps_the_old_blob_when_the_recompute_sees_fewer_tokens() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().join("projects").join("-home-alice-repos-example-org-widget");
    std::fs::create_dir_all(&project).unwrap();
    let truncated = project.join(format!("{SID_V14_TRUNCATED}.jsonl"));
    let full = std::fs::read_to_string(MULTI_SUBAGENT).unwrap();
    let head: Vec<&str> = full.lines().take(full.lines().count() / 2).collect();
    std::fs::write(&truncated, head.join("\n") + "\n").unwrap();
    let path = tmp.path().join("sessions.db");
    build_v14_catalog(&path, &project, &[(SID_V14_TRUNCATED, &truncated, None)]);
    let before = v14_blob(SID_V14_TRUNCATED);
    let stored: crate::fold::SessionEfficiency = serde_json::from_str(&before).unwrap();
    let on_disk = fold(SID_V14_TRUNCATED, &[extract_one(&truncated).unwrap()]);
    assert!(
        on_disk.aggregate.raw.total_tokens() < stored.aggregate.raw.total_tokens(),
        "precondition: the truncated copy holds fewer tokens than the blob"
    );

    let db = Db::open_at(&path).unwrap();
    let stats = reindex_efficiency(&db, &config(), &[]).unwrap();
    assert_eq!(
        (stats.candidates, stats.computed, stats.kept, stats.written),
        (1, 0, 1, 0),
        "{stats:?}"
    );
    assert_eq!(stats.candidates, stats.computed + stats.unrecoverable + stats.kept);
    assert_eq!(
        db.get_efficiency_json(SID_V14_TRUNCATED).unwrap().as_deref(),
        Some(before.as_str()),
        "the stored blob is untouched"
    );
}

const SID_V14_SAME: &str = "99999999-9999-4999-8999-999999999902";

/// The guard's other edge: a recompute that sees EXACTLY the tokens the blob accounts for (the same
/// bytes, now bucketed) replaces the blob. BITES: `recomputed <= stored` keeps every unchanged row
/// bucket-less forever.
#[test]
fn migrate_v15_then_reindex_recomputes_when_the_recompute_matches_the_blob() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().join("projects").join("-home-alice-repos-example-org-widget");
    std::fs::create_dir_all(&project).unwrap();
    let transcript = project.join(format!("{SID_V14_SAME}.jsonl"));
    std::fs::copy(MULTI_SUBAGENT, &transcript).unwrap();
    let path = tmp.path().join("sessions.db");
    build_v14_catalog(&path, &project, &[(SID_V14_SAME, &transcript, None)]);
    let stored: crate::fold::SessionEfficiency = serde_json::from_str(&v14_blob(SID_V14_SAME)).unwrap();

    let db = Db::open_at(&path).unwrap();
    let stats = reindex_efficiency(&db, &config(), &[]).unwrap();
    assert_eq!((stats.computed, stats.recomputed, stats.kept), (1, 1, 0), "{stats:?}");
    let written: crate::fold::SessionEfficiency =
        serde_json::from_str(&db.get_efficiency_json(SID_V14_SAME).unwrap().unwrap()).unwrap();
    assert_eq!(
        written.aggregate.raw.total_tokens(),
        stored.aggregate.raw.total_tokens()
    );
    assert!(!written.aggregate.raw.by_day.is_empty(), "now bucketed");
}
