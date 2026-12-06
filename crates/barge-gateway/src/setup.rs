//! Read-only setup plans and the host-supplied elevation boundary.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::error::invalid;
use crate::routes::normalize_name;
use crate::Error;

/// Header used by the library's generated system configuration.
pub const MANAGED: &str = "Managed by Barge gateway";
/// DNS suffix used when no custom suffixes are configured.
pub const DEFAULT_SUFFIX: &str = "test";
/// Conventional DNS listener port for resolver plans.
pub const DNS_PORT: u16 = 15353;
/// Explicit unprivileged Linux fallback for HTTP.
pub const FALLBACK_HTTP_PORT: u16 = 18080;
/// Explicit unprivileged Linux fallback for HTTPS.
pub const FALLBACK_HTTPS_PORT: u16 = 18443;

/// Platform resolver integration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolver {
    /// Per-domain files under /etc/resolver.
    Macos,
    /// A systemd-resolved drop-in and a service reload.
    SystemdResolved,
}

/// A resolver or service-manager command, with arguments kept separate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// Executable path.
    pub program: PathBuf,
    /// Arguments in execution order.
    pub args: Vec<String>,
}

impl Command {
    /// Construct a command from an executable and arguments.
    pub fn new(
        program: impl Into<PathBuf>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }
}

impl std::fmt::Display for Command {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.program.display())?;
        for arg in &self.args {
            write!(formatter, " {arg:?}")?;
        }
        Ok(())
    }
}

/// Generated configuration that is owned only while its contents match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedFile {
    /// Exact destination.
    pub path: PathBuf,
    /// Expected contents, including the ownership header.
    pub contents: String,
}

impl ManagedFile {
    /// Inspect the path. An existing symlink, nonregular file or different
    /// content is a conflict. Returns true only for the expected contents.
    pub fn present(&self) -> Result<bool, Error> {
        match self.path.symlink_metadata() {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Err(self.conflict()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)?;
        if !file.metadata()?.is_file() {
            return Err(self.conflict());
        }
        let mut bytes = Vec::new();
        file.take(self.contents.len() as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes != self.contents.as_bytes() {
            return Err(self.conflict());
        }
        Ok(true)
    }

    fn conflict(&self) -> Error {
        invalid(format!(
            "{} exists with contents or a file type Barge did not install",
            self.path.display()
        ))
    }
}

/// The machine changes that a host must authorize and implement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ElevatedStep {
    /// Create an absent configuration file. Refuse if the destination appears.
    Create(ManagedFile),
    /// Remove a configuration file only if its expected contents still match.
    Remove(ManagedFile),
    /// Run a privileged operation.
    Run(Command),
}

impl std::fmt::Display for ElevatedStep {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Create(file) => write!(
                formatter,
                "create elevated {}\n{}",
                file.path.display(),
                file.contents
            ),
            Self::Remove(file) => write!(formatter, "remove elevated {}", file.path.display()),
            Self::Run(command) => write!(formatter, "run elevated {command}"),
        }
    }
}

/// Resolver operation to plan without writing any files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolverAction {
    /// Add the missing resolver files.
    Install,
    /// Check that all expected resolver files match.
    Verify,
    /// Remove matching resolver files.
    Remove,
}

/// Validate DNS suffixes and return them in canonical order without duplicates.
pub fn normalize_suffixes(suffixes: &[String]) -> Result<Vec<String>, Error> {
    let mut names = suffixes
        .iter()
        .map(|suffix| normalize_name(suffix))
        .collect::<Result<Vec<_>, _>>()?;
    names.sort_unstable();
    names.dedup();
    Ok(names)
}

/// A read-only resolver plan. The host supplies sudo, osascript, or a fixture.
#[derive(Debug)]
pub struct ResolverPlan {
    files: Vec<ManagedFile>,
    steps: Vec<ElevatedStep>,
    action: ResolverAction,
    inspect: bool,
}

impl ResolverPlan {
    /// Inspect resolver configuration under `root` (normally `/`). Any
    /// conflicting managed path blocks installation before elevation. Removal
    /// also refuses a modified file so an operator can resolve the conflict.
    pub fn new(
        root: &Path,
        platform: Resolver,
        suffixes: &[String],
        port: u16,
        action: ResolverAction,
    ) -> Result<Self, Error> {
        Self::plan(root, platform, suffixes, port, action, true)
    }

    /// Describe the install on a clear system for a blocked dry run.
    pub fn preview_install(
        root: &Path,
        platform: Resolver,
        suffixes: &[String],
        port: u16,
    ) -> Result<Self, Error> {
        Self::plan(
            root,
            platform,
            suffixes,
            port,
            ResolverAction::Install,
            false,
        )
    }

    fn plan(
        root: &Path,
        platform: Resolver,
        suffixes: &[String],
        port: u16,
        action: ResolverAction,
        inspect: bool,
    ) -> Result<Self, Error> {
        if !root.is_absolute() || port == 0 || suffixes.is_empty() {
            return Err(invalid(
                "resolver setup needs an absolute root, a DNS port and at least one DNS suffix",
            ));
        }
        let names = normalize_suffixes(suffixes)?;
        let files = match platform {
            Resolver::Macos => names
                .iter()
                .map(|suffix| ManagedFile {
                    path: root.join("etc/resolver").join(suffix),
                    contents: format!("# {MANAGED}\nnameserver 127.0.0.1\nport {port}\n"),
                })
                .collect(),
            Resolver::SystemdResolved => {
                let domains = names
                    .iter()
                    .map(|suffix| format!("~{suffix}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                vec![ManagedFile {
                    path: root.join("etc/systemd/resolved.conf.d/90-barge-gateway.conf"),
                    contents: format!(
                        "# {MANAGED}\n[Resolve]\nDNS=127.0.0.1:{port}\nDomains={domains}\n"
                    ),
                }]
            }
        };
        let mut steps = Vec::new();
        if action != ResolverAction::Verify {
            for file in &files {
                match (action, inspect && file.present()?) {
                    (ResolverAction::Install, false) => {
                        steps.push(ElevatedStep::Create(file.clone()))
                    }
                    (ResolverAction::Remove, true) => {
                        steps.push(ElevatedStep::Remove(file.clone()))
                    }
                    _ => {}
                }
            }
            if platform == Resolver::SystemdResolved {
                // A retry also applies files left by a previous failed restart.
                steps.push(ElevatedStep::Run(Command::new(
                    "/usr/bin/systemctl",
                    ["restart", "systemd-resolved.service"],
                )));
            }
        }
        Ok(Self {
            files,
            steps,
            action,
            inspect,
        })
    }

    /// Exact resolver files inspected by this plan.
    pub fn files(&self) -> &[ManagedFile] {
        &self.files
    }

    /// Exact machine changes, in execution order. Empty for verification.
    pub fn steps(&self) -> &[ElevatedStep] {
        &self.steps
    }

    /// Apply the plan through the host's elevation seam, then verify file state.
    pub fn apply(
        &self,
        mut elevate: impl FnMut(&ElevatedStep) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if !self.inspect {
            return Err(invalid("a resolver preview cannot be applied"));
        }
        for step in &self.steps {
            match step {
                ElevatedStep::Create(file) if file.present()? => continue,
                ElevatedStep::Remove(file) if !file.present()? => continue,
                _ => elevate(step)?,
            }
        }
        self.verify()
    }

    /// Verify the expected resolver files are installed, or absent for removal.
    pub fn verify(&self) -> Result<(), Error> {
        for file in &self.files {
            if file.present()? == (self.action == ResolverAction::Remove) {
                return Err(invalid(format!(
                    "resolver file {} is {}",
                    file.path.display(),
                    if self.action == ResolverAction::Remove {
                        "still installed"
                    } else {
                        "missing"
                    }
                )));
            }
        }
        Ok(())
    }
}

/// Quote an absolute path for a launchd property list.
pub fn plist_path(path: &Path) -> io::Result<String> {
    let path_text = path
        .to_str()
        .filter(|text| path.is_absolute() && !text.chars().any(char::is_control))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid launchd path {}", path.display()),
            )
        })?;
    Ok(path_text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn plans_and_verifies_both_resolvers_through_the_elevation_seam() {
        for platform in [Resolver::Macos, Resolver::SystemdResolved] {
            let root = tempfile::tempdir().unwrap();
            let names = ["test".to_owned(), "DEV.cumberland.co.uk.".to_owned()];
            let plan =
                |action| ResolverPlan::new(root.path(), platform, &names, 15453, action).unwrap();
            let mut raised = Vec::new();
            let mut elevate = |step: &ElevatedStep| {
                raised.push(step.clone());
                match step {
                    ElevatedStep::Create(file) => {
                        fs::create_dir_all(file.path.parent().unwrap())?;
                        fs::write(&file.path, &file.contents)?;
                    }
                    ElevatedStep::Remove(file) => fs::remove_file(&file.path)?,
                    ElevatedStep::Run(_) => {}
                }
                Ok(())
            };
            let install = plan(ResolverAction::Install);
            assert!(install.files().iter().all(|file| !file.path.exists()));
            assert!(plan(ResolverAction::Verify).verify().is_err());
            install.apply(&mut elevate).unwrap();
            plan(ResolverAction::Verify).verify().unwrap();
            let first = &install.files()[0];
            match platform {
                Resolver::Macos => {
                    assert!(first.path.ends_with("etc/resolver/dev.cumberland.co.uk"));
                    assert!(first
                        .contents
                        .ends_with("nameserver 127.0.0.1\nport 15453\n"));
                }
                Resolver::SystemdResolved => {
                    assert!(first
                        .path
                        .ends_with("etc/systemd/resolved.conf.d/90-barge-gateway.conf"));
                    assert!(first
                        .contents
                        .ends_with("DNS=127.0.0.1:15453\nDomains=~dev.cumberland.co.uk ~test\n"));
                }
            }
            plan(ResolverAction::Remove).apply(&mut elevate).unwrap();
            assert!(install.files().iter().all(|file| !file.path.exists()));
            assert_eq!(
                raised
                    .iter()
                    .filter(|step| matches!(step, ElevatedStep::Run(_)))
                    .count(),
                if platform == Resolver::SystemdResolved {
                    2
                } else {
                    0
                }
            );
        }
    }

    #[test]
    fn foreign_resolver_path_refuses_install_and_remove() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("etc/resolver");
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join("test");
        fs::write(&file, "nameserver 127.0.0.2\n").unwrap();
        for action in [ResolverAction::Install, ResolverAction::Remove] {
            let refusal = ResolverPlan::new(
                root.path(),
                Resolver::Macos,
                &["test".to_owned()],
                DNS_PORT,
                action,
            )
            .unwrap_err();
            assert!(refusal.to_string().contains(file.to_str().unwrap()));
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), "nameserver 127.0.0.2\n");
    }
}
