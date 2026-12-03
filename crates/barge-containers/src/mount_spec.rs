//! Typed bind and volume mount specification parsing, validation, normalization,
//! and engine-flag rendering.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::BindMount;

/// A mount specification error.
#[derive(Debug)]
#[non_exhaustive]
pub enum MountSpecError {
    /// The raw mount specification was empty or whitespace-only.
    EmptySpec,
    /// The specification lacked the `:` separator between source and target.
    MissingSeparator,
    /// The mount source (host path or volume name) was empty.
    EmptySource,
    /// The container target path was empty.
    EmptyTarget,
    /// The container target path was not absolute.
    RelativeTarget,
    /// A path, volume name, or option contained a NUL byte.
    ContainsNul,
    /// A bind source or target path contained a colon (`:`), which cannot be
    /// represented unambiguously in `<source>:<target>[:options]` syntax.
    ContainsColon,
    /// The named volume is not a valid engine volume identifier.
    InvalidVolumeName,
    /// An empty option segment was supplied (for example `ro,,z` or trailing `,`).
    EmptyOption,
    /// An unrecognized or unsupported mount option was supplied.
    UnsupportedOption(String),
    /// Conflicting mount options were supplied (for example `ro` and `rw`).
    ConflictingOptions(&'static str),
    /// A bind-only conversion or operation was requested on a named volume mount.
    NotABindMount,
    /// An absolute host source was supplied where only a root-relative source is allowed.
    AbsoluteSourceNotAllowed,
    /// A root-relative bind source canonicalized outside the allowed root directory.
    EscapesRoot,
    /// A `${...}` interpolation reference was not terminated with `}`.
    UnterminatedVar,
    /// An empty `${}` interpolation reference was encountered.
    EmptyVarName,
    /// A referenced environment variable was not set.
    MissingVar(String),
    /// Canonicalizing a bind source path failed.
    Io {
        /// Static description of the filesystem step.
        operation: &'static str,
        /// Underlying I/O error.
        source: io::Error,
    },
}

impl fmt::Display for MountSpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySpec => f.write_str("mount specification is empty"),
            Self::MissingSeparator => {
                f.write_str("mount specification must have the form <source>:<target>[:options]")
            }
            Self::EmptySource => f.write_str("mount source is empty"),
            Self::EmptyTarget => f.write_str("mount target path is empty"),
            Self::RelativeTarget => f.write_str("mount target path must be absolute"),
            Self::ContainsNul => f.write_str("mount specification cannot contain NUL bytes"),
            Self::ContainsColon => f.write_str("mount path cannot contain `:`"),
            Self::InvalidVolumeName => f.write_str("invalid named volume identifier"),
            Self::EmptyOption => f.write_str("mount options contain an empty segment"),
            Self::UnsupportedOption(opt) => write!(f, "unsupported mount option `{opt}`"),
            Self::ConflictingOptions(reason) => write!(f, "conflicting mount options: {reason}"),
            Self::NotABindMount => f.write_str("mount specification is a named volume, not a bind"),
            Self::AbsoluteSourceNotAllowed => {
                f.write_str("absolute bind source is not allowed within root scope")
            }
            Self::EscapesRoot => f.write_str("bind source escapes the allowed root directory"),
            Self::UnterminatedVar => f.write_str("unterminated `${...}` variable reference"),
            Self::EmptyVarName => f.write_str("empty `${}` variable reference"),
            Self::MissingVar(name) => write!(f, "environment variable `{name}` is not set"),
            Self::Io { operation, source } => write!(f, "cannot {operation}: {source}"),
        }
    }
}

impl std::error::Error for MountSpecError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// The origin of a container mount.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MountSource {
    /// A host filesystem path bound into the container.
    Bind(PathBuf),
    /// A named container-engine volume.
    Volume(String),
}

/// Supported OCI / Docker / nerdctl mount options.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum MountOption {
    /// Mount read-only (`ro`).
    ReadOnly,
    /// Mount read-write (`rw`).
    ReadWrite,
    /// Shared SELinux relabelling (`z`).
    SelinuxShared,
    /// Private SELinux relabelling (`Z`).
    SelinuxPrivate,
    /// macOS delegated consistency (`delegated`).
    Delegated,
    /// macOS cached consistency (`cached`).
    Cached,
    /// macOS consistent mode (`consistent`).
    Consistent,
    /// Disable copying image data into an empty named volume (`nocopy`).
    NoCopy,
    /// Mount propagation: `private`.
    Private,
    /// Mount propagation: `rprivate`.
    RPrivate,
    /// Mount propagation: `shared`.
    Shared,
    /// Mount propagation: `rshared`.
    RShared,
    /// Mount propagation: `slave`.
    Slave,
    /// Mount propagation: `rslave`.
    RSlave,
}

impl MountOption {
    /// Canonical flag token as accepted by `--volume` / `-v`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "ro",
            Self::ReadWrite => "rw",
            Self::SelinuxShared => "z",
            Self::SelinuxPrivate => "Z",
            Self::Delegated => "delegated",
            Self::Cached => "cached",
            Self::Consistent => "consistent",
            Self::NoCopy => "nocopy",
            Self::Private => "private",
            Self::RPrivate => "rprivate",
            Self::Shared => "shared",
            Self::RShared => "rshared",
            Self::Slave => "slave",
            Self::RSlave => "rslave",
        }
    }

    const fn is_propagation(self) -> bool {
        matches!(
            self,
            Self::Private
                | Self::RPrivate
                | Self::Shared
                | Self::RShared
                | Self::Slave
                | Self::RSlave
        )
    }

    const fn is_consistency(self) -> bool {
        matches!(self, Self::Delegated | Self::Cached | Self::Consistent)
    }
}

impl fmt::Display for MountOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MountOption {
    type Err = MountSpecError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let token = raw.trim();
        if token.is_empty() {
            return Err(MountSpecError::EmptyOption);
        }
        if token.contains('\0') {
            return Err(MountSpecError::ContainsNul);
        }
        match token {
            "ro" => Ok(Self::ReadOnly),
            "rw" => Ok(Self::ReadWrite),
            "z" => Ok(Self::SelinuxShared),
            "Z" => Ok(Self::SelinuxPrivate),
            "delegated" => Ok(Self::Delegated),
            "cached" => Ok(Self::Cached),
            "consistent" => Ok(Self::Consistent),
            "nocopy" => Ok(Self::NoCopy),
            "private" => Ok(Self::Private),
            "rprivate" => Ok(Self::RPrivate),
            "shared" => Ok(Self::Shared),
            "rshared" => Ok(Self::RShared),
            "slave" => Ok(Self::Slave),
            "rslave" => Ok(Self::RSlave),
            other => Err(MountSpecError::UnsupportedOption(other.to_owned())),
        }
    }
}

/// Scope controlling how relative and absolute bind sources are resolved on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BindScope {
    /// Only relative paths that canonicalize inside the supplied root directory are allowed.
    WithinRoot,
    /// Absolute paths and relative paths that canonicalize outside the root are allowed.
    External,
}

/// A validated bind or named-volume mount specification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountSpec {
    source: MountSource,
    target: PathBuf,
    options: Vec<MountOption>,
}

impl MountSpec {
    /// Parse a `<source>:<target>[:options]` mount specification string.
    ///
    /// # Errors
    /// Returns [`MountSpecError`] when the syntax, paths, volume name, or
    /// options are malformed, contain NUL bytes, or conflict.
    pub fn parse(raw: &str) -> Result<Self, MountSpecError> {
        if raw.contains('\0') {
            return Err(MountSpecError::ContainsNul);
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(MountSpecError::EmptySpec);
        }
        let mut parts = trimmed.splitn(3, ':');
        let raw_source = parts.next().unwrap_or_default().trim();
        let Some(raw_target) = parts.next() else {
            return Err(MountSpecError::MissingSeparator);
        };
        let raw_target = raw_target.trim();
        if raw_source.is_empty() {
            return Err(MountSpecError::EmptySource);
        }
        if raw_target.is_empty() {
            return Err(MountSpecError::EmptyTarget);
        }
        let source = if looks_like_bind_mount_source(raw_source) {
            MountSource::Bind(PathBuf::from(raw_source))
        } else {
            validate_volume_name(raw_source)?;
            MountSource::Volume(raw_source.to_owned())
        };
        let target = PathBuf::from(raw_target);
        validate_target(&target)?;

        let mut options = Vec::new();
        if let Some(raw_options) = parts.next() {
            let raw_options = raw_options.trim();
            if raw_options.is_empty() {
                return Err(MountSpecError::EmptyOption);
            }
            for segment in raw_options.split(',') {
                let option = MountOption::from_str(segment)?;
                push_validated_option(&mut options, option, &source)?;
            }
        }
        Ok(Self {
            source,
            target,
            options,
        })
    }

    /// Construct a validated bind mount specification.
    ///
    /// # Errors
    /// Returns [`MountSpecError`] if `source` or `target` is empty, `target` is
    /// not absolute, or either contains NUL bytes.
    pub fn bind(
        source: impl Into<PathBuf>,
        target: impl Into<PathBuf>,
    ) -> Result<Self, MountSpecError> {
        let source = source.into();
        let target = target.into();
        validate_bind_source(&source)?;
        validate_target(&target)?;
        Ok(Self {
            source: MountSource::Bind(source),
            target,
            options: Vec::new(),
        })
    }

    /// Construct a validated named-volume mount specification.
    ///
    /// # Errors
    /// Returns [`MountSpecError`] if `name` is invalid, `target` is empty or
    /// relative, or either contains NUL bytes.
    pub fn volume(
        name: impl Into<String>,
        target: impl Into<PathBuf>,
    ) -> Result<Self, MountSpecError> {
        let name = name.into();
        let target = target.into();
        validate_volume_name(&name)?;
        validate_target(&target)?;
        Ok(Self {
            source: MountSource::Volume(name),
            target,
            options: Vec::new(),
        })
    }

    /// Add one validated mount option, deduplicating identical options.
    ///
    /// # Errors
    /// Returns [`MountSpecError::ConflictingOptions`] if the option conflicts
    /// with an existing option or is invalid for the mount kind.
    pub fn with_option(mut self, option: MountOption) -> Result<Self, MountSpecError> {
        push_validated_option(&mut self.options, option, &self.source)?;
        Ok(self)
    }

    /// Add multiple mount options in order.
    ///
    /// # Errors
    /// Returns [`MountSpecError`] if any option conflicts or is invalid.
    pub fn with_options(
        mut self,
        options: impl IntoIterator<Item = MountOption>,
    ) -> Result<Self, MountSpecError> {
        for option in options {
            push_validated_option(&mut self.options, option, &self.source)?;
        }
        Ok(self)
    }

    /// The mount source (host path or named volume).
    #[must_use]
    pub fn source(&self) -> &MountSource {
        &self.source
    }

    /// The absolute destination path inside the container.
    #[must_use]
    pub fn target(&self) -> &Path {
        &self.target
    }

    /// Normalized mount options.
    #[must_use]
    pub fn options(&self) -> &[MountOption] {
        &self.options
    }

    /// Whether the mount is read-only.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.options.contains(&MountOption::ReadOnly)
    }

    /// Whether this specification describes a host bind mount.
    #[must_use]
    pub fn is_bind(&self) -> bool {
        matches!(self.source, MountSource::Bind(_))
    }

    /// Whether this specification describes a named volume mount.
    #[must_use]
    pub fn is_volume(&self) -> bool {
        matches!(self.source, MountSource::Volume(_))
    }

    /// Convert a bind mount specification into [`BindMount`], returning `None`
    /// for named volume mounts.
    #[must_use]
    pub fn to_bind_mount(&self) -> Option<BindMount> {
        match &self.source {
            MountSource::Bind(source) => Some(BindMount {
                source: source.clone(),
                target: self.target.clone(),
                read_only: self.is_read_only(),
            }),
            MountSource::Volume(_) => None,
        }
    }

    /// Canonicalize a bind mount's host source path against `base_dir` under the
    /// requested [`BindScope`]. Named volume mounts are returned unchanged.
    ///
    /// # Errors
    /// Returns [`MountSpecError`] if an absolute source is rejected under
    /// [`BindScope::WithinRoot`], if the source escapes `base_dir`, or if
    /// canonicalization fails.
    pub fn normalize_bind_source(
        &self,
        base_dir: &Path,
        scope: BindScope,
    ) -> Result<Self, MountSpecError> {
        let MountSource::Bind(source) = &self.source else {
            return Ok(self.clone());
        };
        let canonical = match scope {
            BindScope::WithinRoot => {
                if source.is_absolute() {
                    return Err(MountSpecError::AbsoluteSourceNotAllowed);
                }
                let canonical_root =
                    base_dir
                        .canonicalize()
                        .map_err(|source| MountSpecError::Io {
                            operation: "canonicalize mount root",
                            source,
                        })?;
                let resolved = canonical_root.join(source);
                let canonical = resolved
                    .canonicalize()
                    .map_err(|source| MountSpecError::Io {
                        operation: "canonicalize bind mount source",
                        source,
                    })?;
                if canonical.strip_prefix(&canonical_root).is_err() {
                    return Err(MountSpecError::EscapesRoot);
                }
                canonical
            }
            BindScope::External => {
                let resolved = if source.is_absolute() {
                    source.clone()
                } else {
                    base_dir.join(source)
                };
                resolved
                    .canonicalize()
                    .map_err(|source| MountSpecError::Io {
                        operation: "canonicalize external bind mount source",
                        source,
                    })?
            }
        };
        Ok(Self {
            source: MountSource::Bind(canonical),
            target: self.target.clone(),
            options: self.options.clone(),
        })
    }

    /// Render the value for a `--volume` / `-v` engine flag (`<source>:<target>[:options]`).
    #[must_use]
    pub fn render_volume_flag(&self) -> OsString {
        let mut out = match &self.source {
            MountSource::Bind(path) => path.as_os_str().to_owned(),
            MountSource::Volume(name) => OsString::from(name),
        };
        out.push(":");
        out.push(&self.target);
        if !self.options.is_empty() {
            out.push(":");
            for (index, option) in self.options.iter().enumerate() {
                if index > 0 {
                    out.push(",");
                }
                out.push(option.as_str());
            }
        }
        out
    }

    /// Render the value for a `--mount` engine flag (`type=...,source=...,target=...`).
    #[must_use]
    pub fn render_mount_flag(&self) -> OsString {
        let mut out = match &self.source {
            MountSource::Bind(path) => {
                let mut value = OsString::from("type=bind,source=");
                value.push(path);
                value
            }
            MountSource::Volume(name) => {
                let mut value = OsString::from("type=volume,source=");
                value.push(name);
                value
            }
        };
        out.push(",target=");
        out.push(&self.target);
        for option in &self.options {
            match option {
                MountOption::ReadOnly => out.push(",readonly"),
                MountOption::ReadWrite => {}
                MountOption::NoCopy => out.push(",volume-nocopy"),
                MountOption::Delegated | MountOption::Cached | MountOption::Consistent => {
                    out.push(",consistency=");
                    out.push(option.as_str());
                }
                MountOption::Private
                | MountOption::RPrivate
                | MountOption::Shared
                | MountOption::RShared
                | MountOption::Slave
                | MountOption::RSlave => {
                    out.push(",bind-propagation=");
                    out.push(option.as_str());
                }
                MountOption::SelinuxShared | MountOption::SelinuxPrivate => {
                    // `--mount` does not have a portable SELinux relabel key across all engines;
                    // callers needing SELinux relabelling should prefer `render_volume_flag`.
                }
            }
        }
        out
    }
}

impl FromStr for MountSpec {
    type Err = MountSpecError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl fmt::Display for MountSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.source {
            MountSource::Bind(path) => write!(f, "{}:{}", path.display(), self.target.display())?,
            MountSource::Volume(name) => write!(f, "{name}:{}", self.target.display())?,
        }
        if !self.options.is_empty() {
            f.write_str(":")?;
            for (index, option) in self.options.iter().enumerate() {
                if index > 0 {
                    f.write_str(",")?;
                }
                f.write_str(option.as_str())?;
            }
        }
        Ok(())
    }
}

impl TryFrom<&BindMount> for MountSpec {
    type Error = MountSpecError;

    fn try_from(mount: &BindMount) -> Result<Self, Self::Error> {
        let spec = Self::bind(&mount.source, &mount.target)?;
        if mount.read_only {
            spec.with_option(MountOption::ReadOnly)
        } else {
            Ok(spec)
        }
    }
}

impl TryFrom<BindMount> for MountSpec {
    type Error = MountSpecError;

    fn try_from(mount: BindMount) -> Result<Self, Self::Error> {
        Self::try_from(&mount)
    }
}

impl TryFrom<&MountSpec> for BindMount {
    type Error = MountSpecError;

    fn try_from(spec: &MountSpec) -> Result<Self, Self::Error> {
        spec.to_bind_mount().ok_or(MountSpecError::NotABindMount)
    }
}

impl TryFrom<MountSpec> for BindMount {
    type Error = MountSpecError;

    fn try_from(spec: MountSpec) -> Result<Self, Self::Error> {
        Self::try_from(&spec)
    }
}

/// Split one `source:target[:options]` mount string into trimmed parts.
///
/// Empty sources or targets return `None` so callers skip malformed entries
/// instead of rendering a half-mount.
#[must_use]
pub fn parse_mount_parts(mount: &str) -> Option<(&str, &str, Option<&str>)> {
    let mut parts = mount.splitn(3, ':');
    let source = parts.next()?.trim();
    let target = parts.next()?.trim();
    if source.is_empty() || target.is_empty() {
        return None;
    }
    let options = parts.next().map(str::trim);
    Some((source, target, options))
}

/// Return `true` when a mount source names a filesystem path rather than a named
/// volume: absolute, `./`/`../`-relative, bare `.`/`..`, or containing a slash.
#[must_use]
pub fn looks_like_bind_mount_source(source: &str) -> bool {
    source.starts_with('/')
        || source.starts_with("./")
        || source.starts_with("../")
        || source == "."
        || source == ".."
        || source.contains('/')
}

/// Expand `${VAR}` references (against process environment) and a leading `~`
/// (against `$HOME`) in a host path. Bare `$VAR` without braces is left as-is.
///
/// # Errors
/// Returns [`MountSpecError`] on unterminated `${...}`, empty `${}`, NUL bytes,
/// or a missing referenced variable.
pub fn expand_host_path(raw: &str) -> Result<String, MountSpecError> {
    expand_host_path_with(raw, |name| std::env::var(name).ok())
}

/// Expand `${VAR}` references and a leading `~` using the supplied lookup
/// function instead of reading process environment variables directly.
///
/// # Errors
/// Returns [`MountSpecError`] on unterminated `${...}`, empty `${}`, NUL bytes,
/// or a missing referenced variable.
pub fn expand_host_path_with(
    raw: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String, MountSpecError> {
    if raw.contains('\0') {
        return Err(MountSpecError::ContainsNul);
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(idx) = rest.find("${") {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + 2..];
        let Some(close) = after.find('}') else {
            return Err(MountSpecError::UnterminatedVar);
        };
        let var_name = &after[..close];
        if var_name.is_empty() {
            return Err(MountSpecError::EmptyVarName);
        }
        let value =
            lookup(var_name).ok_or_else(|| MountSpecError::MissingVar(var_name.to_owned()))?;
        if value.contains('\0') {
            return Err(MountSpecError::ContainsNul);
        }
        out.push_str(&value);
        rest = &after[close + 1..];
    }
    out.push_str(rest);

    if let Some(tail) = out.strip_prefix('~') {
        if tail.is_empty() || tail.starts_with('/') {
            let home = lookup("HOME").ok_or_else(|| MountSpecError::MissingVar("HOME".into()))?;
            if home.contains('\0') {
                return Err(MountSpecError::ContainsNul);
            }
            let mut expanded = String::with_capacity(home.len() + tail.len());
            expanded.push_str(&home);
            expanded.push_str(tail);
            return Ok(expanded);
        }
    }

    Ok(out)
}

fn validate_bind_source(source: &Path) -> Result<(), MountSpecError> {
    if source.as_os_str().is_empty() {
        return Err(MountSpecError::EmptySource);
    }
    if has_nul(source.as_os_str()) {
        return Err(MountSpecError::ContainsNul);
    }
    if has_colon(source.as_os_str()) {
        return Err(MountSpecError::ContainsColon);
    }
    Ok(())
}

fn validate_target(target: &Path) -> Result<(), MountSpecError> {
    if target.as_os_str().is_empty() {
        return Err(MountSpecError::EmptyTarget);
    }
    if has_nul(target.as_os_str()) {
        return Err(MountSpecError::ContainsNul);
    }
    if has_colon(target.as_os_str()) {
        return Err(MountSpecError::ContainsColon);
    }
    if !target.is_absolute() {
        return Err(MountSpecError::RelativeTarget);
    }
    Ok(())
}

fn validate_volume_name(name: &str) -> Result<(), MountSpecError> {
    if name.is_empty() {
        return Err(MountSpecError::EmptySource);
    }
    if name.contains('\0') {
        return Err(MountSpecError::ContainsNul);
    }
    if !name
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return Err(MountSpecError::InvalidVolumeName);
    }
    Ok(())
}

fn push_validated_option(
    options: &mut Vec<MountOption>,
    option: MountOption,
    source: &MountSource,
) -> Result<(), MountSpecError> {
    if option == MountOption::NoCopy && matches!(source, MountSource::Bind(_)) {
        return Err(MountSpecError::ConflictingOptions(
            "`nocopy` is only valid on named volume mounts",
        ));
    }
    if option.is_propagation() && matches!(source, MountSource::Volume(_)) {
        return Err(MountSpecError::ConflictingOptions(
            "bind propagation options are only valid on bind mounts",
        ));
    }
    if options.contains(&option) {
        return Ok(());
    }
    if (option == MountOption::ReadOnly && options.contains(&MountOption::ReadWrite))
        || (option == MountOption::ReadWrite && options.contains(&MountOption::ReadOnly))
    {
        return Err(MountSpecError::ConflictingOptions(
            "`ro` and `rw` cannot both be set",
        ));
    }
    if (option == MountOption::SelinuxShared && options.contains(&MountOption::SelinuxPrivate))
        || (option == MountOption::SelinuxPrivate && options.contains(&MountOption::SelinuxShared))
    {
        return Err(MountSpecError::ConflictingOptions(
            "`z` and `Z` cannot both be set",
        ));
    }
    if option.is_propagation() && options.iter().any(|existing| existing.is_propagation()) {
        return Err(MountSpecError::ConflictingOptions(
            "multiple bind propagation options cannot be set",
        ));
    }
    if option.is_consistency() && options.iter().any(|existing| existing.is_consistency()) {
        return Err(MountSpecError::ConflictingOptions(
            "multiple consistency options cannot be set",
        ));
    }
    options.push(option);
    Ok(())
}

fn has_nul(value: &OsStr) -> bool {
    value.as_encoded_bytes().contains(&0)
}

fn has_colon(value: &OsStr) -> bool {
    value.as_encoded_bytes().contains(&b':')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mount_parts_handles_valid_and_malformed_inputs() {
        assert_eq!(
            parse_mount_parts("./assets:/srv/assets:ro"),
            Some(("./assets", "/srv/assets", Some("ro")))
        );
        assert_eq!(
            parse_mount_parts("pgdata:/var/lib/postgresql/data"),
            Some(("pgdata", "/var/lib/postgresql/data", None))
        );
        assert_eq!(parse_mount_parts(""), None);
        assert_eq!(parse_mount_parts("only-one-part"), None);
        assert_eq!(parse_mount_parts(":/target"), None);
        assert_eq!(parse_mount_parts("/source:"), None);
    }

    #[test]
    fn looks_like_bind_mount_source_distinguishes_paths_from_volumes() {
        for bind in ["/abs/path", "./rel", "../up", ".", "..", "nested/dir"] {
            assert!(looks_like_bind_mount_source(bind), "{bind}");
        }
        for volume in ["pgdata", "app_cache-1", "my.volume"] {
            assert!(!looks_like_bind_mount_source(volume), "{volume}");
        }
    }

    #[test]
    fn mount_spec_parses_and_renders_bind_and_volume_specs() {
        let bind = MountSpec::parse("/host/src:/workspace:ro,z,ro").unwrap();
        assert!(bind.is_bind());
        assert!(!bind.is_volume());
        assert!(bind.is_read_only());
        assert_eq!(
            bind.options(),
            &[MountOption::ReadOnly, MountOption::SelinuxShared]
        );
        assert_eq!(bind.render_volume_flag(), "/host/src:/workspace:ro,z");
        assert_eq!(
            bind.render_mount_flag(),
            "type=bind,source=/host/src,target=/workspace,readonly"
        );
        assert_eq!(bind.to_string(), "/host/src:/workspace:ro,z");

        let vol = MountSpec::parse("cargo_cache:/usr/local/cargo:nocopy").unwrap();
        assert!(vol.is_volume());
        assert!(!vol.is_read_only());
        assert_eq!(
            vol.render_volume_flag(),
            "cargo_cache:/usr/local/cargo:nocopy"
        );
        assert_eq!(
            vol.render_mount_flag(),
            "type=volume,source=cargo_cache,target=/usr/local/cargo,volume-nocopy"
        );
        assert!(vol.to_bind_mount().is_none());
        assert!(matches!(
            BindMount::try_from(&vol),
            Err(MountSpecError::NotABindMount)
        ));
    }

    #[test]
    fn mount_spec_rejects_malformed_and_conflicting_specs() {
        assert!(matches!(
            MountSpec::parse(""),
            Err(MountSpecError::EmptySpec)
        ));
        assert!(matches!(
            MountSpec::parse("no-colon"),
            Err(MountSpecError::MissingSeparator)
        ));
        assert!(matches!(
            MountSpec::parse(":/dst"),
            Err(MountSpecError::EmptySource)
        ));
        assert!(matches!(
            MountSpec::parse("/src:"),
            Err(MountSpecError::EmptyTarget)
        ));
        assert!(matches!(
            MountSpec::parse("/src:relative/target"),
            Err(MountSpecError::RelativeTarget)
        ));
        assert!(matches!(
            MountSpec::parse("/src\0bad:/dst"),
            Err(MountSpecError::ContainsNul)
        ));
        assert!(matches!(
            MountSpec::parse("-badvol:/dst"),
            Err(MountSpecError::InvalidVolumeName)
        ));
        assert!(matches!(
            MountSpec::parse("/src:/dst:"),
            Err(MountSpecError::EmptyOption)
        ));
        assert!(matches!(
            MountSpec::parse("/src:/dst:ro,,z"),
            Err(MountSpecError::EmptyOption)
        ));
        assert!(matches!(
            MountSpec::parse("/src:/dst:bogus"),
            Err(MountSpecError::UnsupportedOption(ref opt)) if opt == "bogus"
        ));
        assert!(matches!(
            MountSpec::parse("/src:/dst:ro,rw"),
            Err(MountSpecError::ConflictingOptions(_))
        ));
        assert!(matches!(
            MountSpec::parse("/src:/dst:z,Z"),
            Err(MountSpecError::ConflictingOptions(_))
        ));
        assert!(matches!(
            MountSpec::parse("/src:/dst:nocopy"),
            Err(MountSpecError::ConflictingOptions(_))
        ));
        assert!(matches!(
            MountSpec::parse("myvol:/dst:rprivate"),
            Err(MountSpecError::ConflictingOptions(_))
        ));
        assert!(matches!(
            MountSpec::bind("/host/with:colon", "/dst"),
            Err(MountSpecError::ContainsColon)
        ));
        assert!(matches!(
            MountSpec::bind("/host/ok", "/dst/with:colon"),
            Err(MountSpecError::ContainsColon)
        ));
        assert!(matches!(
            MountSpec::try_from(&BindMount {
                source: PathBuf::from("/host/with:colon"),
                target: PathBuf::from("/dst"),
                read_only: false,
            }),
            Err(MountSpecError::ContainsColon)
        ));
    }

    #[test]
    fn bind_mount_round_trips_through_mount_spec() {
        let mount = BindMount {
            source: PathBuf::from("/tmp/host"),
            target: PathBuf::from("/container/dst"),
            read_only: true,
        };
        let spec = MountSpec::try_from(&mount).unwrap();
        assert_eq!(spec.render_volume_flag(), "/tmp/host:/container/dst:ro");
        let back = BindMount::try_from(&spec).unwrap();
        assert_eq!(back.source, mount.source);
        assert_eq!(back.target, mount.target);
        assert_eq!(back.read_only, mount.read_only);
    }

    #[test]
    fn normalize_bind_source_enforces_root_and_external_scopes() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let sibling = root.path().join("sibling");
        std::fs::create_dir_all(repo.join("assets")).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();

        let relative = MountSpec::parse("./assets:/srv/assets:ro").unwrap();
        let normalized = relative
            .normalize_bind_source(&repo, BindScope::WithinRoot)
            .unwrap();
        assert_eq!(
            normalized.source(),
            &MountSource::Bind(repo.join("assets").canonicalize().unwrap())
        );

        let escape = MountSpec::parse("../sibling:/srv/sibling").unwrap();
        assert!(matches!(
            escape.normalize_bind_source(&repo, BindScope::WithinRoot),
            Err(MountSpecError::EscapesRoot)
        ));
        let external = escape
            .normalize_bind_source(&repo, BindScope::External)
            .unwrap();
        assert_eq!(
            external.source(),
            &MountSource::Bind(sibling.canonicalize().unwrap())
        );

        let abs = MountSpec::parse("/tmp:/srv/tmp").unwrap();
        assert!(matches!(
            abs.normalize_bind_source(&repo, BindScope::WithinRoot),
            Err(MountSpecError::AbsoluteSourceNotAllowed)
        ));
    }

    #[test]
    fn expand_host_path_with_handles_vars_tilde_and_errors() {
        let lookup = |name: &str| match name {
            "HOME" => Some("/home/tester".to_owned()),
            "DATA" => Some("/srv/data".to_owned()),
            _ => None,
        };
        assert_eq!(
            expand_host_path_with("~/sub", lookup).unwrap(),
            "/home/tester/sub"
        );
        assert_eq!(expand_host_path_with("~", lookup).unwrap(), "/home/tester");
        assert_eq!(
            expand_host_path_with("${DATA}/cache", lookup).unwrap(),
            "/srv/data/cache"
        );
        // Bare $VAR without braces is left untouched.
        assert_eq!(
            expand_host_path_with("/home/$USER/x", lookup).unwrap(),
            "/home/$USER/x"
        );
        // Non-ASCII UTF-8 characters survive expansion intact.
        assert_eq!(
            expand_host_path_with("${DATA}/café", lookup).unwrap(),
            "/srv/data/café"
        );
        assert!(matches!(
            expand_host_path_with("${UNCLOSED", lookup),
            Err(MountSpecError::UnterminatedVar)
        ));
        assert!(matches!(
            expand_host_path_with("${}", lookup),
            Err(MountSpecError::EmptyVarName)
        ));
        assert!(matches!(
            expand_host_path_with("${MISSING}/x", lookup),
            Err(MountSpecError::MissingVar(ref name)) if name == "MISSING"
        ));
    }
}
