//! Claude Code's project-directory encoding: the directory name under `<claude-dir>/projects/`
//! that holds every transcript launched from a given working directory.
//!
//! Mirrors the encoder in the Claude Code 2.1.334 binary:
//!
//! ```js
//! enc(p) = { e = p.replace(/[^a-zA-Z0-9]/g, "-");
//!            e.length <= 200 ? e : `${e.slice(0, 200)}-${Math.abs(hash(p)).toString(36)}` }
//! hash(s) = { t = 0; for (i of s) t = (t << 5) - t + s.charCodeAt(i) | 0; return t }
//! ```
//!
//! JS strings are UTF-16, so every step counts UTF-16 code units: a non-BMP character is two
//! units and encodes to `--`, and the hash folds each unit.

use std::path::Path;

/// Encoded names longer than this are cut and suffixed with the hash.
const MAX_ENCODED_UNITS: usize = 200;

/// Encode `path` the way Claude Code names its project directory.
pub fn encode_dir(path: &Path) -> String {
    let text = path.to_string_lossy();
    let units: Vec<u16> = text.encode_utf16().collect();
    let encoded: String = units
        .iter()
        .map(|&unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() => char::from(byte),
            _ => '-',
        })
        .collect();
    if units.len() <= MAX_ENCODED_UNITS {
        return encoded;
    }
    // every unit became one ASCII char, so a byte cut is a unit cut
    let head = encoded.get(..MAX_ENCODED_UNITS).unwrap_or(&encoded);
    format!("{head}-{}", base36(hash_units(&units).unsigned_abs()))
}

/// `t = (t << 5) - t + unit | 0` over i32, wrapping like JS.
fn hash_units(units: &[u16]) -> i32 {
    units.iter().fold(0i32, |acc, &unit| {
        acc.wrapping_shl(5).wrapping_sub(acc).wrapping_add(i32::from(unit))
    })
}

/// `u32::MAX` is `1z141z3` in base 36.
const BASE36_WIDTH: u32 = 7;

/// `Math.abs(i32).toString(36)`: `unsigned_abs` keeps `i32::MIN` at 2147483648 like JS.
///
/// Every place is computed from `n` directly, so the work is seven steps whatever the arithmetic
/// yields. A loop that divides `n` down to zero and pushes a digit each pass never ends, and
/// allocates on every pass, if the division stops shrinking `n`.
fn base36(n: u32) -> String {
    let padded: String = (0..BASE36_WIDTH)
        .rev()
        .filter_map(|place| char::from_digit(n / 36u32.pow(place) % 36, 36))
        .collect();
    let digits = padded.trim_start_matches('0');
    if digits.is_empty() { "0".to_string() } else { digits.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn enc(p: &str) -> String {
        encode_dir(Path::new(p))
    }

    #[test]
    fn real_dirs_from_local_corpus() {
        let vectors = [
            (
                "/home/saidler/repos/tatari-tv/clyde",
                "-home-saidler-repos-tatari-tv-clyde",
            ),
            ("/home/saidler", "-home-saidler"),
            (
                "/home/saidler/.cache/claude-tmp/skilltest-6gn25bjf",
                "-home-saidler--cache-claude-tmp-skilltest-6gn25bjf",
            ),
            (
                "/home/saidler/repos/scottidler/.wt-claude-user-unit-failure-visibility",
                "-home-saidler-repos-scottidler--wt-claude-user-unit-failure-visibility",
            ),
            (
                "/media/saidler/4tb/claude-tmp/claude-1000/-tmp/85177044-4c4d-4445-926a-e9790caad788/scratchpad/cutover/out/after2/edit-clean",
                "-media-saidler-4tb-claude-tmp-claude-1000--tmp-85177044-4c4d-4445-926a-e9790caad788-scratchpad-cutover-out-after2-edit-clean",
            ),
        ];
        for (path, want) in vectors {
            assert_eq!(enc(path), want, "{path}");
        }
    }

    #[test]
    fn non_bmp_char_is_two_units_so_two_dashes() {
        assert_eq!(enc("/a/\u{1F600}/b"), "-a----b");
    }

    #[test]
    fn non_ascii_bmp_char_is_one_dash() {
        assert_eq!(enc("/a/\u{e9}/b"), "-a---b");
    }

    #[test]
    fn exactly_200_units_is_not_truncated() {
        let path = format!("/{}", "a".repeat(199));
        let got = enc(&path);
        assert_eq!(got, format!("-{}", "a".repeat(199)));
        assert!(enc(&format!("{path}a")).len() > 200);
    }

    // Expected values computed with the JS formula from the Claude Code binary, in node.
    #[test]
    fn over_200_ascii_path_gets_base36_hash() {
        let path = format!("/home/saidler/{}deep", "repos/tatari-tv/clyde/".repeat(12));
        let want = "-home-saidler-repos-tatari-tv-clyde-repos-tatari-tv-clyde-repos-tatari-tv-clyde-repos-tatari-tv-clyde-repos-tatari-tv-clyde-repos-tatari-tv-clyde-repos-tatari-tv-clyde-repos-tatari-tv-clyde-repos-tata-fuiud4";
        assert_eq!(enc(&path), want);
    }

    #[test]
    fn over_200_non_ascii_path_hashes_utf16_units() {
        let path = format!(
            "/media/saidler/4tb/{}leaf\u{1F600}x",
            "\u{e9}-segment_with.dots/".repeat(11)
        );
        let want = "-media-saidler-4tb---segment-with-dots---segment-with-dots---segment-with-dots---segment-with-dots---segment-with-dots---segment-with-dots---segment-with-dots---segment-with-dots---segment-with-dots---ksduvy";
        assert_eq!(enc(&path), want);
    }

    #[test]
    fn hash_wraps_like_js_int32() {
        // twelve 'z' overflow i32; compare against an i64 model of the JS `| 0` truncation
        let units: Vec<u16> = "zzzzzzzzzzzz".encode_utf16().collect();
        assert_eq!(hash_units(&units), js_reference_hash("zzzzzzzzzzzz"));
    }

    fn js_reference_hash(s: &str) -> i32 {
        let mut t: i64 = 0;
        for u in s.encode_utf16() {
            t = ((t << 5) - t + i64::from(u)) as i32 as i64;
        }
        t as i32
    }

    #[test]
    fn base36_edges() {
        assert_eq!(base36(0), "0");
        assert_eq!(base36(9), "9");
        assert_eq!(base36(10), "a");
        assert_eq!(base36(35), "z");
        assert_eq!(base36(36), "10");
        assert_eq!(base36(1295), "zz");
        assert_eq!(base36(1296), "100");
        assert_eq!(base36(i32::MIN.unsigned_abs()), "zik0zk");
        assert_eq!(base36(u32::MAX), "1z141z3");
    }

    /// Needs a local Claude Code corpus: every project dir's name must equal `encode_dir` of the
    /// first top-level `cwd` recorded in one of its transcripts. Dirs with no recorded cwd skip.
    #[test]
    #[ignore = "reads the local ~/.claude/projects corpus"]
    fn encode_dir_matches_local_corpus() {
        let root: PathBuf = dirs::home_dir().expect("home dir").join(".claude").join("projects");
        let (mut matched, mut skipped) = (0usize, 0usize);
        let mut mismatches = Vec::new();
        for entry in std::fs::read_dir(&root).expect("read projects dir") {
            let dir = entry.expect("dir entry").path();
            if !dir.is_dir() {
                continue;
            }
            match first_cwd(&dir) {
                None => skipped += 1,
                Some(cwd) => {
                    let name = dir.file_name().expect("name").to_string_lossy().into_owned();
                    let got = encode_dir(Path::new(&cwd));
                    if got == name {
                        matched += 1;
                    } else {
                        mismatches.push(format!("{cwd:?}: dir {name} != encoded {got}"));
                    }
                }
            }
        }
        eprintln!(
            "corpus: match={matched} mismatch={} skipped={skipped}",
            mismatches.len()
        );
        assert!(mismatches.is_empty(), "mismatches:\n{}", mismatches.join("\n"));
        assert!(matched > 0, "no project dir had a recorded cwd");
    }

    fn first_cwd(dir: &Path) -> Option<String> {
        for file in std::fs::read_dir(dir).ok()?.flatten() {
            let path = file.path();
            if path.extension().is_none_or(|e| e != "jsonl") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            for line in text.lines().filter(|l| l.contains("\"cwd\"")) {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                    continue;
                };
                if let Some(cwd) = value.get("cwd").and_then(|c| c.as_str()) {
                    return Some(cwd.to_string());
                }
            }
        }
        None
    }
}
