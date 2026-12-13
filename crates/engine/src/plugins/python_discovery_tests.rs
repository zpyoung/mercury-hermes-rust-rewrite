//! Python discovery and the legacy bridge in the standard build, each case in its own process.
use super::*;

/// Set in a child test process to the fixture root and the case it checks.
const PYTHON_CHILD: &str = "HERMES_TEST_PYTHON_DISCOVERY_CHILD";

fn executable(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// The discovery paths read PATH, HOME and HERMES_PYTHON_HOST, so each case runs in its own
/// test process with only the fixture's values. Nothing in the fixtures is a real Python:
/// each "interpreter" or host is a shell script that fails at once.
#[test]
fn python_discovery_finds_the_launcher_the_home_install_and_the_configured_host() {
    if let Some(value) = std::env::var_os(PYTHON_CHILD) {
        let value = value.into_string().unwrap();
        let (case, root) = value.split_once(':').unwrap();
        let root = PathBuf::from(root);
        let agent = root.join("agent");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let bridge = || runtime.block_on(connect_python_bridge(&root.join("plugin"), &root.join("data"), &root.join("packages"),
            &[], (&root, "default"), "fixture", PluginAdmission::new(Path::new(""), &Installed { name: "fixture".into(), ..Default::default() })));
        match case {
            "launcher" => {
                assert_eq!(python_hermes(), Some((root.join("bin/python3"), agent)));
                let error = format!("{:#}", bridge().err().unwrap());
                assert!(error.contains("Installed Hermes agent tool bridge failed"), "{error}");
            }
            "home" => {
                let home = root.join("home/.hermes/hermes-agent");
                assert_eq!(python_hermes(), Some((home.join(".venv/bin/python"), home)));
            }
            "none" => {
                assert_eq!(python_hermes(), None);
                let error = format!("{:#}", bridge().err().unwrap());
                assert!(error.contains("The installed Hermes agent is unavailable"), "{error}");
            }
            "host" => {
                let error = format!("{:#}", install_python_dependencies(&root.join("target"), &["fixture-package==1.0".into()]).unwrap_err());
                assert!(error.contains("fixture-package==1.0") && error.contains("ERROR: fixture refused"), "{error}");
            }
            other => panic!("unknown case {other}"),
        }
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let agent = root.join("agent");
    fs::create_dir_all(agent.join("hermes_cli")).unwrap();
    executable(&root.join("bin/python3"), "#!/bin/sh\nexit 3\n");
    executable(&root.join("launch/hermes"), &format!(
        "#!/bin/sh\nexec {} -I -c 'import sys; sys.path.insert(0, '\"'\"'{}'\"'\"'); import hermes_cli' \"$@\"\n",
        root.join("bin/python3").display(), agent.display()));
    let venv = root.join("home/.hermes/hermes-agent");
    executable(&venv.join(".venv/bin/python"), "#!/bin/sh\nexit 3\n");
    executable(&root.join("host/hermes-python-host"), "#!/bin/sh\necho 'ERROR: fixture refused' >&2\nexit 1\n");
    let empty = root.join("empty");
    fs::create_dir_all(&empty).unwrap();
    for (case, path, home) in [
        ("launcher", root.join("launch"), empty.clone()),
        ("home", empty.clone(), root.join("home")),
        ("none", empty.clone(), empty.clone()),
        ("host", empty.clone(), empty.clone()),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "plugins::python_discovery_tests::python_discovery_finds_the_launcher_the_home_install_and_the_configured_host", "--nocapture"])
            .env(PYTHON_CHILD, format!("{case}:{}", root.display()))
            .env("PATH", path).env("HOME", home).env_remove("USERPROFILE")
            .env("HERMES_PYTHON_HOST", root.join("host/hermes-python-host"))
            .output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("1 passed"), "{case}: {stdout}{}", String::from_utf8_lossy(&output.stderr));
    }
}
