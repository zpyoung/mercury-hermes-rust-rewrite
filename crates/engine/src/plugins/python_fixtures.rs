//! Fixture Python programs for the discovery and managed-bridge tests: shell scripts that record
//! each launch and fail, so a test can prove whether anything was started.
use super::*;

/// Writes an executable script, creating its directory.
pub(super) fn executable(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A script that appends its own path to `marker` and exits 97.
pub(super) fn sentinel(marker: &Path) -> String {
    format!("#!/bin/sh\necho \"$0\" >> '{}'\nexit 97\n", marker.display())
}

/// Runs each sentinel once and requires it to record its launch, then clears the marker, so a
/// later empty marker means nothing ran rather than that the fixtures could not run.
pub(super) fn require_ready(marker: &Path, sentinels: &[PathBuf]) {
    for path in sentinels {
        let status = Command::new(path).status().unwrap();
        assert_eq!(status.code(), Some(97), "{} did not run", path.display());
    }
    let launched = fs::read_to_string(marker).unwrap_or_default();
    let expected: Vec<String> = sentinels.iter().map(|p| p.display().to_string()).collect();
    assert_eq!(launched.lines().collect::<Vec<_>>(), expected, "every sentinel records its launch");
    fs::remove_file(marker).unwrap();
}

#[test]
fn a_sentinel_records_its_launch_and_fails() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("launched.log");
    let script = root.path().join("bin/python3");
    executable(&script, &sentinel(&marker));
    require_ready(&marker, std::slice::from_ref(&script));
    assert!(!marker.exists(), "readiness clears the marker");

    let silent = root.path().join("bin/python");
    executable(&silent, "#!/bin/sh\nexit 97\n");
    let refused = std::panic::catch_unwind(|| require_ready(&marker, &[silent]));
    assert!(refused.is_err(), "a fixture that records nothing is not ready");
}
