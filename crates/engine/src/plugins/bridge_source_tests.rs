//! The legacy bridge source is written once and rewritten only when it changes.
use super::*;

#[test]
fn the_bridge_source_is_written_when_missing_or_changed_and_reused_when_current() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("plugin-data/fixture");
    let bridge = write_bridge_source(&data, "first").unwrap();
    assert_eq!(bridge, data.join("python_plugin_bridge.py"));
    assert_eq!(fs::read_to_string(&bridge).unwrap(), "first", "a missing source is written");

    // a read-only copy proves the current source is reused: rewriting it would fail
    let mut permissions = fs::metadata(&bridge).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&bridge, permissions.clone()).unwrap();
    write_bridge_source(&data, "first").expect("the current source is reused, not rewritten");
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(&bridge, permissions).unwrap();

    write_bridge_source(&data, "second").unwrap();
    assert_eq!(fs::read_to_string(&bridge).unwrap(), "second", "a changed source is rewritten");
}
