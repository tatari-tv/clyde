#![allow(clippy::unwrap_used)]

use super::*;
use jiff::Timestamp;

const V1_FEED: &str = r#"{
    "schema_version": 1,
    "data_version": "2026-04-28T00:00:00Z",
    "min_library_version": "0.0.0",
    "pricing": {
        "claude-opus-4-7": {
            "input_per_mtok": 5,
            "output_per_mtok": 25,
            "cache_5m_write_per_mtok": 6.25,
            "cache_1h_write_per_mtok": 10,
            "cache_read_per_mtok": 0.5
        }
    }
}"#;

const LEGACY_FEED: &str = r#"{
    "pricing": {
        "claude-opus-4-7": {
            "input_per_mtok": 5,
            "output_per_mtok": 25,
            "cache_5m_write_per_mtok": 6.25,
            "cache_1h_write_per_mtok": 10,
            "cache_read_per_mtok": 0.5
        }
    }
}"#;

fn write_feed(dir: &tempfile::TempDir, content: &str) -> std::path::PathBuf {
    let path = dir.path().join("pricing.json");
    std::fs::write(&path, content).unwrap();
    path
}

#[test]
fn embedded_loads_baseline_pricing() {
    let p = Pricing::embedded();
    assert!(matches!(p.source(), Source::Embedded));
    assert_eq!(p.schema_version(), CURRENT_SCHEMA_VERSION);
    assert!(p.lookup("claude-opus-4-7").is_some());
}

#[test]
fn from_bytes_v1_shape_succeeds() {
    let p = Pricing::from_bytes(V1_FEED.as_bytes(), "v1.test".to_string(), Source::Embedded).unwrap();
    assert_eq!(p.schema_version(), 1);
    assert_eq!(p.data_version(), Some("2026-04-28T00:00:00Z"));
    assert!(p.lookup("claude-opus-4-7").is_some());
}

#[test]
fn from_bytes_legacy_shape_succeeds() {
    let p = Pricing::from_bytes(LEGACY_FEED.as_bytes(), "legacy.test".to_string(), Source::Embedded).unwrap();
    assert_eq!(p.schema_version(), 1, "legacy feeds default to schema_version=1");
    assert_eq!(p.data_version(), None);
    assert!(p.lookup("claude-opus-4-7").is_some());
}

#[test]
fn from_bytes_malformed_returns_error() {
    let result = Pricing::from_bytes(b"not json", "bad.test".to_string(), Source::Embedded);
    assert!(matches!(result, Err(PricingError::Malformed { .. })));
}

#[test]
fn from_bytes_unknown_schema_returns_error() {
    let json = r#"{"schema_version": 99, "pricing": {}}"#;
    let result = Pricing::from_bytes(json.as_bytes(), "future.test".to_string(), Source::Embedded);
    assert!(matches!(result, Err(PricingError::UnsupportedSchema { got: 99, .. })));
}

#[test]
fn from_bytes_min_library_too_high_falls_back_to_embedded() {
    let json = r#"{
        "schema_version": 1,
        "data_version": "2099-01-01T00:00:00Z",
        "min_library_version": "999.0.0",
        "pricing": {
            "claude-opus-4-7": {
                "input_per_mtok": 999.0,
                "output_per_mtok": 999.0,
                "cache_5m_write_per_mtok": 999.0,
                "cache_1h_write_per_mtok": 999.0,
                "cache_read_per_mtok": 999.0
            }
        }
    }"#;
    let p = Pricing::from_bytes(json.as_bytes(), "future.test".to_string(), Source::Embedded).unwrap();
    assert!(matches!(p.source(), Source::Embedded));
    let opus = p.lookup("claude-opus-4-7").unwrap();
    assert!(
        opus.input_per_mtok < 999.0,
        "fell back to embedded baseline, not feed pricing"
    );
}

#[test]
fn calculate_usd_via_pricing_struct() {
    let p = Pricing::embedded();
    let usage = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 0,
        cache_5m_write_tokens: 0,
        cache_1h_write_tokens: 0,
        cache_read_tokens: 0,
    };
    let cost = p.calculate_usd("claude-opus-4-7", &usage).unwrap();
    assert!(cost > 0.0);
}

#[test]
fn lookup_normalizes_bare_names() {
    let p = Pricing::embedded();
    assert!(p.lookup("opus").is_some());
    assert!(p.lookup("claude-opus-4-7-20251231").is_some());
}

#[test]
fn with_user_override_missing_falls_back_to_embedded() {
    // Reads `XDG_CONFIG_HOME` indirectly. App-name isolation keeps this test from COLLIDING with a
    // sibling's fixture, but it does not make the read synchronized: `fetch::tests` rewrites the
    // variable process-wide, and an unguarded read can land mid-rewrite.
    let guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = Pricing::with_user_override("definitely-not-a-real-app-name-12345").unwrap();
    assert!(matches!(p.source(), Source::Embedded));
    drop(guard);
}

#[test]
fn with_user_override_loads_from_path() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = write_feed(&dir, V1_FEED);

    let p = Pricing::load_from_path(&target, |path| Source::UserOverride(path.to_path_buf())).unwrap();
    match p.source() {
        Source::UserOverride(path) => assert_eq!(path, &target),
        other => panic!("expected UserOverride source, got {:?}", other),
    }
    assert!(p.lookup("claude-opus-4-7").is_some());
}

#[test]
fn malformed_override_falls_through_to_embedded() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("pricing.json");
    std::fs::write(&target, "not json").unwrap();

    let result = Pricing::load_from_path(&target, |path| Source::UserOverride(path.to_path_buf()));
    assert!(matches!(result, Err(PricingError::Malformed { .. })));
}

#[test]
fn semver_compare_basic() {
    assert!(version_is_higher("1.0.0", "0.9.9"));
    assert!(version_is_higher("0.2.0", "0.1.99"));
    assert!(!version_is_higher("0.1.0", "0.1.0"));
    assert!(!version_is_higher("0.1.0", "1.0.0"));
}

#[test]
fn semver_handles_partial() {
    assert!(version_is_higher("2", "1.99.99"));
    assert!(!version_is_higher("1", "1.0.0"));
}

#[test]
fn semver_strips_prerelease() {
    assert!(!version_is_higher("1.0.0-alpha", "1.0.0"));
}

#[test]
fn from_bytes_records_source() {
    let url = "https://example.test/pricing.json".to_string();
    let fetched_at = Timestamp::now();
    let p = Pricing::from_bytes(
        V1_FEED.as_bytes(),
        url.clone(),
        Source::Fetched {
            url: url.clone(),
            fetched_at,
        },
    )
    .unwrap();
    match p.source() {
        Source::Fetched { url: u, .. } => assert_eq!(u, &url),
        other => panic!("expected Fetched source, got {:?}", other),
    }
}

#[test]
fn embedded_pricing_json_loads_via_feed() {
    let bytes = include_bytes!("../../data/pricing.json");
    let p = Pricing::from_bytes(bytes, "data/pricing.json".to_string(), Source::Embedded).unwrap();
    assert_eq!(p.schema_version(), CURRENT_SCHEMA_VERSION);
    assert!(p.data_version().is_some(), "feed should carry data_version");
    assert!(p.lookup("claude-opus-4-7").is_some());
    // schema v2: bare aliases and family rules now resolve from the feed itself.
    assert!(p.lookup("opus").is_some(), "alias resolves via feed-carried table");
    assert!(
        p.lookup("claude-3-opus-20240229").is_some(),
        "family rule resolves via feed"
    );
}

#[test]
fn block_less_feed_falls_back_to_embedded_normalization() {
    // A v1-shaped feed (no aliases/family_rules) must still resolve bare aliases
    // via the embedded tables rather than regressing to empty - the regression
    // the Staff Engineer flagged for v1 caches / hand-written overrides.
    // The fixture must carry whatever the EMBEDDED `opus` alias currently targets, since that is
    // the table this test proves we fall back to; a feed missing that key would fail the alias
    // assertion below for the wrong reason (absent model, not absent fallback). `claude-opus-4-8`
    // stays alongside it to keep the direct-key lookup covered.
    let v1 = r#"{
        "schema_version": 1,
        "pricing": {
            "claude-opus-5": {
                "input_per_mtok": 5,
                "output_per_mtok": 25,
                "cache_5m_write_per_mtok": 6.25,
                "cache_1h_write_per_mtok": 10,
                "cache_read_per_mtok": 0.5
            },
            "claude-opus-4-8": {
                "input_per_mtok": 5,
                "output_per_mtok": 25,
                "cache_5m_write_per_mtok": 6.25,
                "cache_1h_write_per_mtok": 10,
                "cache_read_per_mtok": 0.5
            }
        }
    }"#;
    let p = Pricing::from_bytes(v1.as_bytes(), "v1.test".to_string(), Source::Embedded).unwrap();
    assert!(
        p.lookup("opus").is_some(),
        "bare alias resolves via embedded-table fallback on a block-less feed"
    );
    assert!(p.lookup("claude-opus-4-8").is_some());
}

#[test]
fn feed_with_blocks_is_authoritative_over_embedded() {
    // A feed that ships its own aliases is honored as-is; the embedded table is
    // not merged in on top.
    let feed = r#"{
        "schema_version": 2,
        "aliases": { "flagship": "claude-opus-4-8" },
        "pricing": {
            "claude-opus-4-8": {
                "input_per_mtok": 5,
                "output_per_mtok": 25,
                "cache_5m_write_per_mtok": 6.25,
                "cache_1h_write_per_mtok": 10,
                "cache_read_per_mtok": 0.5
            }
        }
    }"#;
    let p = Pricing::from_bytes(feed.as_bytes(), "v2.test".to_string(), Source::Embedded).unwrap();
    assert!(p.lookup("flagship").is_some(), "feed-supplied alias resolves");
    assert!(
        p.lookup("opus").is_none(),
        "embedded alias not merged when the feed carries its own table"
    );
}

#[test]
fn user_override_path_returns_app_specific_dir() {
    // Same indirect `XDG_CONFIG_HOME` read as above; same lock.
    let guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = user_override_path("test-app");
    let path = path.unwrap();
    assert!(path.ends_with("test-app/pricing.json"));
    drop(guard);
}

// ---- AC-P8: the embedded baseline reports its own version ---------------------------------------

/// `Pricing::embedded()` must carry the embedded JSON's `data_version`, not `None`.
///
/// Read out of `data/pricing.json` rather than hardcoded: the daily refresh cron rewrites that
/// timestamp, so a literal here would fail every time the feed refreshes and teach the next reader to
/// "fix" it by loosening the assertion.
///
/// Why it matters beyond tidiness: `cost`'s day-cost cache keys on `data_version()` and folds `None` to
/// the literal "none", so a `None` here puts every embedded-resolved run from every crate version ever
/// built into one bucket, and the release that adds a model serves the prior release's under-count.
///
/// BITES: restore `data_version: None` in `Pricing::embedded()` and this fails.
#[test]
fn embedded_reports_the_embedded_data_version() {
    let raw: serde_json::Value =
        serde_json::from_str(include_str!("../../data/pricing.json")).expect("embedded pricing JSON parses");
    let expected = raw
        .get("data_version")
        .and_then(|v| v.as_str())
        .expect("the embedded feed carries a data_version");

    assert_eq!(
        Pricing::embedded().data_version(),
        Some(expected),
        "embedded() must carry the baseline's own version, not None"
    );
}

/// The property the day-cost cache actually depends on, stated as its own assertion: an
/// embedded-resolved run never lands in the `"none"` bucket. `cost::cache::compute_cache_key` cannot be
/// called from this crate (`cost` depends on `pricing`, not the reverse), so this asserts the input that
/// makes both of its call sites discriminate rather than reaching across the dependency edge.
///
/// BITES: restore `data_version: None` in `Pricing::embedded()` and this fails.
#[test]
fn an_embedded_resolved_run_is_never_the_none_cache_bucket() {
    assert!(
        Pricing::embedded().data_version().is_some(),
        "a None version hashes as the literal \"none\", collapsing every embedded baseline into one \
         cache bucket at BOTH compute_cache_key call sites"
    );
}
