//! The Quirky managed build against a hostile profile: a Python memory plugin selected and
//! installed, plugin auto-update on, and sentinel Python programs everywhere the standard build
//! looks for one, launched as a hostile launcher would: no host key, then the policy mode left
//! optional. Run with `cargo test -p hermes-gateway-core --features quirky-managed managed_build`.
use super::*;

/// Executables the standard build could launch. Each one records that it ran, then fails.
const SENTINELS: [&str; 7] = ["python", "python3", "python3.12", "pip3", "uv", "hermes", "hermes-python-host"];

fn sentinel(path: &Path, marker: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\necho \"$0 $*\" >> '{}'\nexit 97\n", marker.display())).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Plant sentinels on PATH, under HOME where Python Hermes installs, and at HERMES_PYTHON_HOST.
fn plant_sentinels(root: &Path, marker: &Path) {
    let bin = root.join("bin");
    for name in SENTINELS {
        sentinel(&bin.join(name), marker);
    }
    let home = root.join("home");
    let agent = home.join(".hermes/hermes-agent");
    fs::create_dir_all(agent.join("hermes_cli")).unwrap();
    sentinel(&agent.join(".venv/bin/python"), marker);
    let python = agent.join(".venv/bin/python");
    let launcher = home.join(".local/bin/hermes");
    fs::create_dir_all(launcher.parent().unwrap()).unwrap();
    fs::write(&launcher, format!(
        "#!/bin/sh\nexec {} -I -c 'import sys; sys.path.insert(0, '\"'\"'{}'\"'\"')' \"$@\"\n",
        python.display(), agent.display())).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    // SAFETY: this module's single test is the only code in the binary that reads these variables
    // while it runs (the CI job selects it alone with the `managed_build` filter).
    unsafe {
        std::env::set_var("PATH", path);
        std::env::set_var("HOME", &home);
        std::env::set_var("HERMES_PYTHON_HOST", bin.join("hermes-python-host"));
    }
}

#[tokio::test]
async fn a_hostile_profile_cannot_start_python_or_reach_the_plugin_catalog() {
    assert!(hermes_engine::managed::MANAGED, "build with --features quirky-managed");
    let home = TempDir::new().unwrap();
    let sentinels = TempDir::new().unwrap();
    let marker = sentinels.path().join("launched.log");
    plant_sentinels(sentinels.path(), &marker);
    install_provider(home.path());
    ProfileSettings::update(
        home.path(),
        json!({"approval_mode":"off","mcp_tools":false,"memory_provider":format!("plugin:{FIXTURE_ID}"),
            "plugin_auto_update":true})
            .as_object()
            .unwrap(),
    )
    .unwrap();

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let fixture = ModelFixture::default();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        model: "fixture-model".into(),
        api_key: "local-gateway-fixture-secret".into(),
    };
    let router = Router::new()
        .route("/v1/chat/completions", post(reply))
        .with_state(fixture.clone());
    let model = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let keyless = Gateway::start(GatewayConfig::new(home.path(), config.clone())).await.err()
        .expect("a managed gateway started without a host key");
    assert!(format!("{keyless:#}").contains("needs a host key"), "{keyless:#}");
    // configured optional, as a hostile launcher would leave it: the build still requires a policy
    let mut managed = GatewayConfig::new(home.path(), config);
    managed.host_key = Some(HostKey::new("k".repeat(32)).unwrap());
    assert_eq!(managed.execution_policy, ExecutionPolicyMode::Optional);
    let gateway = Gateway::start(managed).await.unwrap();
    let (owner, events) = peer();

    let described = call(&gateway.shared, &owner, "runtime.describe", json!({})).await;
    assert_eq!(described["authorization"], session_policy::authorization(true), "{described}");
    assert_eq!(described["build"]["authorization"], described["authorization"]);
    assert_eq!(described["build"]["profile"], "quirky-managed");
    let refused = described["build"]["unsupported_capabilities"].as_array().unwrap();
    for capability in hermes_engine::managed::Capability::ALL {
        assert!(refused.contains(&json!(capability.id())), "{described}");
    }

    let choice = format!("plugin:{FIXTURE_ID}");
    for (method, params, capability) in [
        ("memory.provider.set", json!({"provider":choice}), "python_memory"),
        ("config.set", json!({"key":"memory_provider","value":choice}), "python_memory"),
        ("config.set", json!({"key":"plugin_auto_update","value":true}), "plugin_auto_update"),
        ("memory.provider.set", json!({"provider":"reliquary"}), "reliquary_memory"),
        ("config.set", json!({"key":"memory_provider","value":"reliquary"}), "reliquary_memory"),
        ("skill.curator.consolidate", json!({"target":"a","members":["b"]}), "unmetered_skill_drafting"),
    ] {
        let error = gateway.shared.dispatch(method, &params, &owner).await.err()
            .unwrap_or_else(|| panic!("{method} {params} was accepted"));
        assert_eq!((error.code, &error.data["reason"], &error.data["capability"]),
            (4001, &json!("unsupported_capability"), &json!(capability)), "{method}: {}", error.message);
    }

    let session = create(&gateway.shared, &owner).await;
    let unbound = gateway.shared.dispatch("prompt.submit", &json!({"session_id":session,"text":"Unbound."}), &owner).await
        .err().expect("an unbound session ran a turn");
    assert_eq!(unbound.data["reason"], "policy_required", "{}", unbound.message);
    assert!(lock(&fixture.requests).is_empty(), "an unbound turn reached the model");
    let policy = json!({"version":1,"policy_id":"quirky-managed-test","revision":1,"actor":"quirky-supervisor",
        "role":"reviewer","profile":described["profile_id"],"session":session,
        "gateway_generation":described["authority_epoch"],"tools":[]});
    let bound = call(&gateway.shared, &owner, "session.policy.bind", json!({"session_id":session,"policy":policy})).await;
    assert_eq!(bound["state"], "active", "{bound}");
    send_prompt(&gateway.shared, &owner, &session, "A fact to remember.").await;
    completed(&events).await;
    let providers = call(&gateway.shared, &owner, "memory.providers", json!({})).await;
    assert_eq!(providers["selected"], choice);
    assert!(providers["effective"].is_null(), "{providers}");
    let row = providers["providers"].as_array().unwrap().iter().find(|row| row["id"] == choice).unwrap();
    assert_eq!(row["status"], "unsupported", "{providers}");
    assert!(row["reason"].as_str().unwrap().contains("unsupported_capability: python_memory"));
    let reliquary = providers["providers"].as_array().unwrap().iter().find(|row| row["id"] == "reliquary").unwrap();
    assert_eq!(reliquary["status"], "unsupported", "{providers}");
    assert!(reliquary["reason"].as_str().unwrap().contains("unsupported_capability: reliquary_memory"));
    assert!(handoffs(home.path()).is_empty(), "the Python memory provider received a turn");

    let catalog = hermes_engine::plugins::updates::run(home.path()).await.unwrap_err();
    assert_eq!(hermes_engine::managed::unsupported(&catalog), Some(hermes_engine::managed::Capability::PluginCatalog));
    assert!(hermes_engine::plugins::python_host().is_none() && hermes_engine::plugins::python_hermes().is_none());

    assert!(!lock(&fixture.requests).is_empty(), "the chat turn reached the model");
    assert!(!marker.exists(), "a sentinel ran: {}", fs::read_to_string(&marker).unwrap_or_default());
    assert!(!home.path().join("plugins/auto-update.json").exists(), "a plugin catalog refresh ran");
    gateway.shutdown().await.unwrap();
    model.abort();
}
