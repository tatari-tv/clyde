//! Shared by every integration test that runs `ls`, `search`, `resume` or `move`: those ask herdr
//! which sessions are open, and a test must not reach a live server on the host.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Write an executable `herdr` into `bin_dir` whose shell body is `body`. The caller puts `bin_dir`
/// first on `PATH`.
pub fn stub_herdr(bin_dir: &Path, body: &str) {
    fs::create_dir_all(bin_dir).unwrap();
    let stub = bin_dir.join("herdr");
    fs::write(&stub, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A `herdr` that answers as the real one does when no server is running.
pub fn stub_herdr_not_running(bin_dir: &Path) {
    stub_herdr(
        bin_dir,
        r#"echo '{"id":"cli:api:snapshot","error":{"code":"server_not_running","message":"no herdr server is running at /stub.sock"}}' >&2
exit 1"#,
    );
}
