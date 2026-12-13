//! The managed build refuses the legacy Python bridge at its real entry, before it looks for an
//! agent or starts anything, even with a discoverable agent on PATH and under HOME.
use super::*;

/// Set in the child test process to the fixture root.
const BRIDGE_CHILD: &str = "HERMES_TEST_MANAGED_BRIDGE_CHILD";

fn executable(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn the_managed_bridge_is_refused_with_a_typed_error_and_starts_nothing() {
    if let Some(root) = std::env::var_os(BRIDGE_CHILD) {
        let root = PathBuf::from(root);
        assert_eq!(python_hermes(), None);
        assert_eq!(python_host(), None);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime.block_on(connect_python_bridge(&root.join("plugin"), &root.join("data"), &root.join("packages"),
            &[], (&root, "default"), "fixture", PluginAdmission::new(Path::new(""), &Installed { name: "fixture".into(), ..Default::default() })))
            .err().unwrap();
        assert_eq!(crate::managed::unsupported(&error), Some(crate::managed::Capability::PythonHostDiscovery), "{error:#}");
        assert!(!root.join("data/python_plugin_bridge.py").exists(), "the bridge source was written");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let marker = root.join("launched.log");
    let sentinel = format!("#!/bin/sh\necho \"$0\" >> '{}'\nexit 97\n", marker.display());
    let agent = root.join("agent");
    fs::create_dir_all(agent.join("hermes_cli")).unwrap();
    executable(&root.join("bin/python3"), &sentinel);
    executable(&root.join("launch/hermes"), &format!(
        "#!/bin/sh\nexec {} -I -c 'import sys; sys.path.insert(0, '\"'\"'{}'\"'\"'); import hermes_cli' \"$@\"\n",
        root.join("bin/python3").display(), agent.display()));
    executable(&root.join("home/.hermes/hermes-agent/.venv/bin/python"), &sentinel);
    fs::create_dir_all(root.join("home/.hermes/hermes-agent/hermes_cli")).unwrap();
    executable(&root.join("host/hermes-python-host"), &sentinel);
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "plugins::managed_bridge_tests::the_managed_bridge_is_refused_with_a_typed_error_and_starts_nothing", "--nocapture"])
        .env(BRIDGE_CHILD, &root)
        .env("PATH", format!("{}:{}:/usr/bin:/bin", root.join("launch").display(), root.join("bin").display()))
        .env("HOME", root.join("home"))
        .env("HERMES_PYTHON_HOST", root.join("host/hermes-python-host"))
        .output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}{}", String::from_utf8_lossy(&output.stderr));
    assert!(!marker.exists(), "a sentinel ran: {}", fs::read_to_string(&marker).unwrap_or_default());
}
