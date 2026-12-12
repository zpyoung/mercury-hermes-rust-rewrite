//! The Quirky managed build (cargo feature `quirky-managed`).
//!
//! A managed gateway runs as a headless child of Quirky on a machine that may have no developer
//! tools. It never starts a Python interpreter or the Hermes Python host, never looks for an
//! installed Python Hermes agent, and never reaches the remote plugin catalog, whatever the
//! profile's settings or installed plugins ask for. Each refused route returns an
//! [`Unsupported`] error naming the capability, so a client sees why instead of a generic
//! failure. Without the feature every check here is a no-op and upstream behavior is unchanged.

use std::{ffi::OsStr, fmt, path::Path};

/// Whether this binary is the Quirky managed build.
pub const MANAGED: bool = cfg!(feature = "quirky-managed");

/// Build profile name reported by `runtime.describe` and the release manifest.
pub const PROFILE: &str = if MANAGED { "quirky-managed" } else { "standard" };

/// The host-issued execution policy contract a managed gateway must be bound to.
pub const AUTHORIZATION_CONTRACT: &str = "execution-policy-v1";

/// Versions of [`AUTHORIZATION_CONTRACT`] this binary enforces on every managed entry path.
/// Empty until the gateway requires a bound policy, which keeps the artifact ineligible for
/// signing and installation.
pub const AUTHORIZATION_VERSIONS: &[u32] = &[];

/// The RPC methods that bind, read and revoke that policy. Empty while no version is enforced.
pub const AUTHORIZATION_METHODS: &[&str] = &[];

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
}

impl Capability {
    /// Every capability the managed build refuses, in a stable order.
    pub const ALL: [Capability; 7] = [
        Capability::PythonPlugins,
        Capability::PythonMemory,
        Capability::PythonCronScripts,
        Capability::PythonHostDiscovery,
        Capability::PluginAutoUpdate,
        Capability::PluginCatalog,
        Capability::PythonExecution,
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

/// Refuse `capability` in a managed build; `Ok(())` otherwise.
#[cfg_attr(test, mutants::skip)]
pub fn refuse(capability: Capability) -> anyhow::Result<()> {
    if MANAGED { Err(Unsupported(capability).into()) } else { Ok(()) }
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
#[cfg_attr(test, mutants::skip)]
fn shebang(program: &Path) -> Option<(String, Option<String>)> {
    let mut head = [0u8; 256];
    let read = std::io::Read::read(&mut std::fs::File::open(program).ok()?, &mut head).ok()?;
    let line = head[..read].strip_prefix(b"#!")?;
    let line = String::from_utf8_lossy(line.split(|b| *b == b'\n').next().unwrap_or_default()).into_owned();
    let mut words = line.split_whitespace();
    Some((words.next()?.to_owned(), words.find(|word| !word.starts_with('-')).map(str::to_owned)))
}

/// Refuse, in a managed build, to start `program` with `args` when it would run Python.
#[cfg_attr(test, mutants::skip)]
pub fn check_program(program: impl AsRef<OsStr>, args: &[impl AsRef<OsStr>]) -> anyhow::Result<()> {
    if !MANAGED {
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

/// The capabilities this binary refuses: all of them when managed, none otherwise.
#[cfg_attr(test, mutants::skip)]
pub fn refused() -> &'static [Capability] {
    if MANAGED { &Capability::ALL } else { &[] }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_unique_and_stable() {
        let ids: Vec<_> = Capability::ALL.iter().map(|c| c.id()).collect();
        assert_eq!(ids, ["python_plugins", "python_memory", "python_cron_scripts", "python_host_discovery",
            "plugin_auto_update", "plugin_catalog", "python_execution"]);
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

    #[cfg(feature = "quirky-managed")]
    #[test]
    fn the_managed_build_refuses_every_capability() {
        assert_eq!(PROFILE, "quirky-managed");
        assert_eq!(refused(), &Capability::ALL);
        for capability in Capability::ALL {
            assert_eq!(unsupported(&refuse(capability).unwrap_err()), Some(capability));
        }
    }

    #[cfg(feature = "quirky-managed")]
    #[test]
    fn the_managed_build_refuses_python_programs_however_they_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("server");
        std::fs::write(&script, "#!/usr/bin/env -S python3 -u\nprint(1)\n").unwrap();
        let direct = dir.path().join("direct");
        std::fs::write(&direct, "#!/opt/python/bin/python3.12 -I\n").unwrap();
        let shell = dir.path().join("shell");
        std::fs::write(&shell, "#!/bin/sh\necho python3\n").unwrap();
        let refused = |program: &Path, args: &[&str]| unsupported(&check_program(program, args).unwrap_err());
        assert_eq!(refused(Path::new("python3"), &["-m", "server"]), Some(Capability::PythonExecution));
        assert_eq!(refused(Path::new("/usr/bin/env"), &["-S", "python3", "x.py"]), Some(Capability::PythonExecution));
        assert_eq!(refused(&script, &[]), Some(Capability::PythonExecution));
        assert_eq!(refused(&direct, &[]), Some(Capability::PythonExecution));
        check_program(&shell, &[] as &[&str]).unwrap();
        check_program("/usr/bin/env", &["node", "server.js"]).unwrap();
        check_program("node", &["python3"]).unwrap();
    }

    #[cfg(not(feature = "quirky-managed"))]
    #[test]
    fn the_standard_build_refuses_nothing() {
        check_program("python3", &["-m", "server"]).unwrap();
        assert_eq!(PROFILE, "standard");
        assert!(refused().is_empty());
        for capability in Capability::ALL {
            refuse(capability).unwrap();
        }
    }
}
