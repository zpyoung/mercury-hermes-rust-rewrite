//! The Quirky managed build (cargo feature `quirky-managed`).
//!
//! A managed gateway runs as a headless child of Quirky on a machine that may have no developer
//! tools. It never starts a Python interpreter or the Hermes Python host, never looks for an
//! installed Python Hermes agent, and never reaches the remote plugin catalog, whatever the
//! profile's settings or installed plugins ask for. Each refused route returns an
//! [`Unsupported`] error naming the capability, so a client sees why instead of a generic
//! failure. Every decision here takes whether the build is managed as an argument, and callers
//! pass [`MANAGED`], so the standard build's tests exercise both outcomes; there, the call sites
//! pass `false` and upstream behavior is unchanged.

use std::{ffi::OsStr, fmt, path::Path};

/// Whether this binary is the Quirky managed build.
pub const MANAGED: bool = cfg!(feature = "quirky-managed");

/// Build profile name reported by `runtime.describe` and the release manifest.
pub const PROFILE: &str = if MANAGED { "quirky-managed" } else { "standard" };

/// A route the managed build refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    /// Plugins served by the Hermes Python host, and installing their Python packages.
    PythonPlugins,
    /// `memory_provider: plugin:<id>` backed by a Python plugin, and its history projection.
    PythonMemory,
    /// Scheduled jobs whose script is a `.py` file.
    PythonCronScripts,
    /// Finding an installed Python Hermes agent (`hermes` on PATH, `~/.hermes/hermes-agent`).
    PythonHostDiscovery,
    /// The startup and daily plugin catalog refresh and automatic plugin updates.
    PluginAutoUpdate,
    /// Fetching the remote plugin catalog on request.
    PluginCatalog,
    /// A plugin, MCP or scheduled-job process that is a Python interpreter, a Python package tool
    /// or the Hermes Python host, named directly, through `env` or by a script's `#!` line.
    PythonExecution,
    /// Mounting or enrolling Reliquary memory. Its background processing calls models outside a
    /// granted turn, and removal from its derived indexes is not qualified for this build.
    ReliquaryMemory,
    /// `/learn`, `/refine` and model-assisted consolidation, which call the model outside a
    /// granted turn. Learning goes through a turn granted `skill_manage` or `skill.import`.
    UnmeteredSkillDrafting,
}

impl Capability {
    /// Every capability the managed build refuses, in a stable order.
    pub const ALL: [Capability; 9] = [
        Capability::PythonPlugins,
        Capability::PythonMemory,
        Capability::PythonCronScripts,
        Capability::PythonHostDiscovery,
        Capability::PluginAutoUpdate,
        Capability::PluginCatalog,
        Capability::PythonExecution,
        Capability::ReliquaryMemory,
        Capability::UnmeteredSkillDrafting,
    ];

    /// Stable identifier used in errors, `runtime.describe` and the release manifest.
    pub const fn id(self) -> &'static str {
        match self {
            Capability::PythonPlugins => "python_plugins",
            Capability::PythonMemory => "python_memory",
            Capability::PythonCronScripts => "python_cron_scripts",
            Capability::PythonHostDiscovery => "python_host_discovery",
            Capability::PluginAutoUpdate => "plugin_auto_update",
            Capability::PluginCatalog => "plugin_catalog",
            Capability::PythonExecution => "python_execution",
            Capability::ReliquaryMemory => "reliquary_memory",
            Capability::UnmeteredSkillDrafting => "unmetered_skill_drafting",
        }
    }
}

/// The error a managed build returns for a refused capability. Its message starts with
/// `unsupported_capability:` so it stays recognizable after `anyhow` adds context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsupported(pub Capability);

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unsupported_capability: {} is not available in the Quirky managed build", self.0.id())
    }
}

impl std::error::Error for Unsupported {}

/// Refuse `capability` when `managed`; `Ok(())` otherwise. Callers pass [`MANAGED`].
pub fn refuse(managed: bool, capability: Capability) -> anyhow::Result<()> {
    if managed { Err(Unsupported(capability).into()) } else { Ok(()) }
}

/// The refused capability anywhere in `error`'s chain, for mapping to a wire error.
pub fn unsupported(error: &anyhow::Error) -> Option<Capability> {
    error.chain().find_map(|cause| cause.downcast_ref::<Unsupported>()).map(|refused| refused.0)
}

/// Whether a program file name is a Python interpreter, Python package tool or the Hermes
/// Python host: `python3.12`, `pythonw.exe`, `pip3`, `uv`, `uvx`, `pypy3`, `hermes-python-host`.
pub fn python_program(name: &str) -> bool {
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name).to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    let versioned = |prefix: &str| {
        name.strip_prefix(prefix).is_some_and(|rest| {
            let rest = rest.strip_suffix('w').unwrap_or(rest);
            rest.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
    };
    versioned("python") || versioned("pypy") || versioned("pip") || matches!(name, "uv" | "uvx" | "hermes-python-host")
}

/// The interpreter a script's `#!` line names, followed by its first non-option argument.
fn shebang(program: &Path) -> Option<(String, Option<String>)> {
    let mut head = [0u8; 256];
    let read = std::io::Read::read(&mut std::fs::File::open(program).ok()?, &mut head).ok()?;
    let line = head[..read].strip_prefix(b"#!")?;
    let line = String::from_utf8_lossy(line.split(|b| *b == b'\n').next().unwrap_or_default()).into_owned();
    let mut words = line.split_whitespace();
    Some((words.next()?.to_owned(), words.find(|word| !word.starts_with('-')).map(str::to_owned)))
}

/// When `managed`, refuse to start `program` with `args` if it would run Python. Callers pass
/// [`MANAGED`].
pub fn check_program(managed: bool, program: impl AsRef<OsStr>, args: &[impl AsRef<OsStr>]) -> anyhow::Result<()> {
    if !managed {
        return Ok(());
    }
    let program = Path::new(program.as_ref());
    let first = args.iter().map(|arg| arg.as_ref().to_string_lossy().into_owned()).find(|arg| !arg.starts_with('-'));
    let (name, through_env) = match shebang(program) {
        Some((interpreter, argument)) => (interpreter, argument),
        None => (program.to_string_lossy().into_owned(), first),
    };
    let env = name.rsplit(['/', '\\']).next().is_some_and(|base| base == "env");
    let python = python_program(&name) || (env && through_env.as_deref().is_some_and(python_program));
    if python { Err(Unsupported(Capability::PythonExecution).into()) } else { Ok(()) }
}

/// The capabilities a build refuses: all of them when `managed`, none otherwise.
pub fn refused(managed: bool) -> &'static [Capability] {
    if managed { &Capability::ALL } else { &[] }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_unique_and_stable() {
        let ids: Vec<_> = Capability::ALL.iter().map(|c| c.id()).collect();
        assert_eq!(ids, ["python_plugins", "python_memory", "python_cron_scripts", "python_host_discovery",
            "plugin_auto_update", "plugin_catalog", "python_execution", "reliquary_memory", "unmetered_skill_drafting"]);
    }

    #[test]
    fn python_programs_are_recognized_by_name() {
        for name in ["python", "python3", "python3.12", "/usr/bin/python3", "pythonw.exe", "C:\\Py\\python.exe", "pip",
            "pip3.11", "uv", "uvx", "pypy3", "hermes-python-host", "/app/hermes-python-host.exe"] {
            assert!(python_program(name), "{name}");
        }
        for name in ["node", "bash", "python-lsp", "pythonista", "mypython", "hermes-gateway", "uvicorn", "pipx-helper"] {
            assert!(!python_program(name), "{name}");
        }
    }

    #[test]
    fn a_refusal_survives_added_context() {
        let error = anyhow::Error::from(Unsupported(Capability::PythonMemory)).context("Could not open memory");
        assert_eq!(unsupported(&error), Some(Capability::PythonMemory));
        assert!(format!("{error:#}").contains("unsupported_capability: python_memory"));
        assert_eq!(unsupported(&anyhow::anyhow!("other")), None);
    }

    #[test]
    fn a_managed_decision_refuses_every_capability_and_a_standard_one_none() {
        assert_eq!(refused(true), &Capability::ALL);
        assert!(refused(false).is_empty());
        for capability in Capability::ALL {
            assert_eq!(unsupported(&refuse(true, capability).unwrap_err()), Some(capability));
            refuse(false, capability).unwrap();
        }
    }

    #[test]
    fn a_managed_decision_refuses_python_programs_however_they_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("server");
        std::fs::write(&script, "#!/usr/bin/env -S python3 -u\nprint(1)\n").unwrap();
        let direct = dir.path().join("direct");
        std::fs::write(&direct, "#!/opt/python/bin/python3.12 -I\n").unwrap();
        let shell = dir.path().join("shell");
        std::fs::write(&shell, "#!/bin/sh\necho python3\n").unwrap();
        let empty = dir.path().join("empty");
        std::fs::write(&empty, "").unwrap();
        let refused = |program: &Path, args: &[&str]| unsupported(&check_program(true, program, args).unwrap_err());
        assert_eq!(refused(Path::new("python3"), &["-m", "server"]), Some(Capability::PythonExecution));
        assert_eq!(refused(Path::new("/usr/bin/env"), &["-S", "python3", "x.py"]), Some(Capability::PythonExecution));
        assert_eq!(refused(&script, &[]), Some(Capability::PythonExecution));
        assert_eq!(refused(&direct, &[]), Some(Capability::PythonExecution));
        check_program(true, &shell, &[] as &[&str]).unwrap();
        check_program(true, &empty, &[] as &[&str]).unwrap();
        check_program(true, "/usr/bin/env", &["node", "server.js"]).unwrap();
        check_program(true, "node", &["python3"]).unwrap();
        for program in [Path::new("python3"), &script, &direct] {
            check_program(false, program, &["-m", "server"]).unwrap();
        }
    }

    #[test]
    fn a_shebang_names_its_interpreter_and_first_operand() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("s");
        std::fs::write(&script, "#!/usr/bin/env -S -i python3 -u\nbody\n").unwrap();
        assert_eq!(shebang(&script), Some(("/usr/bin/env".into(), Some("python3".into()))));
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        assert_eq!(shebang(&script), Some(("/bin/sh".into(), None)));
        std::fs::write(&script, "echo no shebang\n").unwrap();
        assert_eq!(shebang(&script), None);
        assert_eq!(shebang(&dir.path().join("missing")), None);
    }

    #[test]
    fn this_build_reports_its_profile() {
        assert_eq!(PROFILE, if cfg!(feature = "quirky-managed") { "quirky-managed" } else { "standard" });
        assert_eq!(MANAGED, cfg!(feature = "quirky-managed"));
    }
}
