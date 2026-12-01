//! The platform string grammar and the constraints it parses to.
//!
//! A platform is `<os>-<arch>`. Either part may be `any`, and `host` stands for
//! the invoking machine's value at parse time. `any` alone means `any-any`,
//! `local` stands alone for this machine, a bare OS means any architecture,
//! and a bare architecture means any OS. A bare `host` means the full host
//! platform.

use std::fmt;
use std::str::FromStr;

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use super::Platform;
use crate::{Error, Result};

const KNOWN_OSES: &[&str] = &["darwin", "linux"];
const KNOWN_ARCHES: &[&str] = &["aarch64", "x86_64"];

/// A request for a platform, as the one string a project declares or as its
/// object form. Serialises to the object form; both forms deserialise.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformConstraint {
    /// One concrete `os-arch`.
    Exact { os: String, arch: String },
    /// Any architecture of one OS.
    Os(String),
    /// Any OS with one architecture.
    Arch(String),
    /// Any platform.
    Any,
    /// This machine, placed without reading targets or taking a lease.
    #[default]
    Local,
}

/// The invoking machine's canonical OS and architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Host {
    os: &'static str,
    arch: &'static str,
}

impl Host {
    pub(super) fn current() -> Self {
        Self {
            os: canonical_os(std::env::consts::OS),
            arch: canonical_arch(std::env::consts::ARCH),
        }
    }
}

impl PlatformConstraint {
    /// Whether a concrete platform satisfies this constraint.
    pub fn matches(&self, platform: &Platform) -> bool {
        self.matches_target(&platform.os, Some(&platform.arch))
    }

    /// Match an OS and optional architecture. `None` is an unknown
    /// architecture, which only an OS-only or unrestricted constraint meets.
    pub(super) fn matches_target(&self, os: &str, arch: Option<&str>) -> bool {
        let os = canonical_os(os);
        let arch = arch.map(canonical_arch);
        match self {
            Self::Exact {
                os: wanted_os,
                arch: wanted_arch,
            } => canonical_os(wanted_os) == os && arch == Some(canonical_arch(wanted_arch)),
            Self::Os(wanted) => canonical_os(wanted) == os,
            Self::Arch(wanted) => arch == Some(canonical_arch(wanted)),
            Self::Any => true,
            Self::Local => {
                let host = Host::current();
                os == host.os && arch == Some(host.arch)
            }
        }
    }
}

impl FromStr for PlatformConstraint {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self> {
        parse(input, Host::current())
    }
}

/// Parse with an injected host, so tests can name any machine.
fn parse(input: &str, host: Host) -> Result<PlatformConstraint> {
    match input {
        "any" => return Ok(PlatformConstraint::Any),
        "local" => return Ok(PlatformConstraint::Local),
        "host" => return Ok(exact(host.os, host.arch)),
        _ => {}
    }
    let parts: Vec<&str> = input.split('-').collect();
    match parts.as_slice() {
        [part] => bare(part, input),
        [os, arch] => pair(os, arch, input, host),
        _ => Err(Error::usage(format!(
            "expected os-arch, any, host or local, found {input:?}"
        ))),
    }
}

fn bare(part: &str, input: &str) -> Result<PlatformConstraint> {
    if KNOWN_ARCHES.contains(&canonical_arch(part)) {
        return Ok(PlatformConstraint::Arch(canonical_arch(part).to_owned()));
    }
    match known_os(part) {
        Some(os) => Ok(PlatformConstraint::Os(os.to_owned())),
        None => Err(Error::usage(format!(
            "unknown os or architecture {input:?}"
        ))),
    }
}

fn pair(os: &str, arch: &str, input: &str, host: Host) -> Result<PlatformConstraint> {
    if os == "local" || arch == "local" {
        return Err(Error::usage(format!(
            "local stands alone and cannot appear in {input:?}"
        )));
    }
    let os = match os {
        "any" => None,
        "host" => Some(host.os.to_owned()),
        "" => return Err(Error::usage(format!("empty os in {input:?}"))),
        name => Some(
            known_os(name)
                .ok_or_else(|| Error::usage(format!("unknown os {name:?} in {input:?}")))?
                .to_owned(),
        ),
    };
    let arch = match arch {
        "any" => None,
        "host" => Some(host.arch.to_owned()),
        "" => return Err(Error::usage(format!("empty arch in {input:?}"))),
        name => Some(
            known_arch(name)
                .ok_or_else(|| Error::usage(format!("unknown arch {name:?} in {input:?}")))?
                .to_owned(),
        ),
    };
    Ok(match (os, arch) {
        (None, None) => PlatformConstraint::Any,
        (Some(os), None) => PlatformConstraint::Os(os),
        (None, Some(arch)) => PlatformConstraint::Arch(arch),
        (Some(os), Some(arch)) => PlatformConstraint::Exact { os, arch },
    })
}

fn exact(os: &str, arch: &str) -> PlatformConstraint {
    PlatformConstraint::Exact {
        os: os.to_owned(),
        arch: arch.to_owned(),
    }
}

impl fmt::Display for PlatformConstraint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact { os, arch } => write!(f, "{os}-{arch}"),
            Self::Os(os) => write!(f, "{os}-any"),
            Self::Arch(arch) => write!(f, "any-{arch}"),
            Self::Any => f.write_str("any"),
            Self::Local => f.write_str("local"),
        }
    }
}

impl<'de> Deserialize<'de> for PlatformConstraint {
    fn deserialize<D: Deserializer<'de>>(input: D) -> std::result::Result<Self, D::Error> {
        struct PlatformVisitor;

        impl<'de> Visitor<'de> for PlatformVisitor {
            type Value = PlatformConstraint;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    "a platform string such as linux-any, or an object such as {\"os\": \"linux\"}",
                )
            }

            fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
                parse(value, Host::current()).map_err(|error| E::custom(error.to_string()))
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct ExactForm {
                    os: String,
                    arch: String,
                }

                let key: String = map
                    .next_key()?
                    .ok_or_else(|| de::Error::custom("a platform object needs one key"))?;
                let value = match key.as_str() {
                    "exact" => {
                        let form: ExactForm = map.next_value()?;
                        let os = known_os(&form.os).ok_or_else(|| {
                            de::Error::custom(format!("unknown os {:?}", form.os))
                        })?;
                        let arch = known_arch(&form.arch).ok_or_else(|| {
                            de::Error::custom(format!("unknown arch {:?}", form.arch))
                        })?;
                        exact(os, arch)
                    }
                    "os" => {
                        let name: String = map.next_value()?;
                        let os = known_os(&name)
                            .ok_or_else(|| de::Error::custom(format!("unknown os {name:?}")))?;
                        PlatformConstraint::Os(os.to_owned())
                    }
                    "arch" => {
                        let name: String = map.next_value()?;
                        let arch = known_arch(&name)
                            .ok_or_else(|| de::Error::custom(format!("unknown arch {name:?}")))?;
                        PlatformConstraint::Arch(arch.to_owned())
                    }
                    other => {
                        return Err(de::Error::unknown_variant(other, &["exact", "os", "arch"]))
                    }
                };
                if map.next_key::<de::IgnoredAny>()?.is_some() {
                    return Err(de::Error::custom("a platform object needs one key"));
                }
                Ok(value)
            }
        }

        input.deserialize_any(PlatformVisitor)
    }
}

/// The canonical OS name: `macos` is an alias for `darwin`.
pub(super) fn canonical_os(os: &str) -> &str {
    match os {
        "macos" => "darwin",
        os => os,
    }
}

/// The canonical architecture name: `arm64` and `amd64` are aliases.
pub(super) fn canonical_arch(arch: &str) -> &str {
    match arch {
        "arm64" => "aarch64",
        "amd64" => "x86_64",
        arch => arch,
    }
}

fn known_os(name: &str) -> Option<&'static str> {
    KNOWN_OSES
        .iter()
        .copied()
        .find(|known| *known == canonical_os(name))
}

fn known_arch(name: &str) -> Option<&'static str> {
    KNOWN_ARCHES
        .iter()
        .copied()
        .find(|known| *known == canonical_arch(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    const APPLE_SILICON: Host = Host {
        os: "darwin",
        arch: "aarch64",
    };
    const LINUX_X86: Host = Host {
        os: "linux",
        arch: "x86_64",
    };

    fn os(name: &str) -> PlatformConstraint {
        PlatformConstraint::Os(name.to_owned())
    }

    fn arch(name: &str) -> PlatformConstraint {
        PlatformConstraint::Arch(name.to_owned())
    }

    fn platform(os: &str, arch: &str) -> Platform {
        Platform {
            os: os.to_owned(),
            arch: arch.to_owned(),
        }
    }

    #[test]
    fn the_grammar_parses_every_documented_form() {
        let cases = [
            ("darwin-arm64", exact("darwin", "aarch64")),
            ("linux-x86_64", exact("linux", "x86_64")),
            ("linux-any", os("linux")),
            ("any-arm64", arch("aarch64")),
            ("arm64", arch("aarch64")),
            ("aarch64", arch("aarch64")),
            ("x86_64", arch("x86_64")),
            ("amd64", arch("x86_64")),
            ("any-any", PlatformConstraint::Any),
            ("any", PlatformConstraint::Any),
            ("local", PlatformConstraint::Local),
            ("macos-aarch64", exact("darwin", "aarch64")),
            ("macos", os("darwin")),
            ("darwin", os("darwin")),
            ("linux", os("linux")),
            ("linux-amd64", exact("linux", "x86_64")),
        ];
        for (input, expected) in cases {
            assert_eq!(parse(input, APPLE_SILICON).unwrap(), expected, "{input}");
        }
    }

    #[test]
    fn host_takes_the_injected_machine_value_in_either_position() {
        let cases = [
            ("host", exact("darwin", "aarch64")),
            ("host-host", exact("darwin", "aarch64")),
            ("host-any", os("darwin")),
            ("any-host", arch("aarch64")),
        ];
        for (input, expected) in cases {
            assert_eq!(parse(input, APPLE_SILICON).unwrap(), expected, "{input}");
        }
        assert_eq!(parse("host-any", LINUX_X86).unwrap(), os("linux"));
        assert_eq!(parse("any-host", LINUX_X86).unwrap(), arch("x86_64"));
    }

    #[test]
    fn errors_name_the_bad_part() {
        let cases = [
            ("linx-any", r#"unknown os "linx" in "linx-any""#),
            ("linux-arm", r#"unknown arch "arm" in "linux-arm""#),
            ("local-any", "local stands alone"),
            ("any-local", "local stands alone"),
            ("host-", "empty arch"),
            ("-arm64", "empty os"),
            ("arm", "unknown os or architecture"),
            ("local-", "local stands alone"),
            ("linux-x86_64-extra", "expected os-arch"),
            ("linx", "unknown os or architecture"),
            ("", "unknown os or architecture"),
        ];
        for (input, message) in cases {
            let error = parse(input, APPLE_SILICON).unwrap_err().to_string();
            assert!(error.contains(message), "{input}: {error}");
        }
    }

    #[test]
    fn display_round_trips_through_parse() {
        let constraints = [
            exact("darwin", "aarch64"),
            os("linux"),
            arch("x86_64"),
            PlatformConstraint::Any,
            PlatformConstraint::Local,
        ];
        for constraint in constraints {
            let text = constraint.to_string();
            assert_eq!(parse(&text, APPLE_SILICON).unwrap(), constraint, "{text}");
        }
    }

    #[test]
    fn both_serde_forms_deserialise() {
        let from_string: PlatformConstraint = serde_json::from_str(r#""linux-any""#).unwrap();
        assert_eq!(from_string, os("linux"));
        let from_object: PlatformConstraint =
            serde_json::from_str(r#"{"exact":{"os":"macos","arch":"arm64"}}"#).unwrap();
        assert_eq!(from_object, exact("darwin", "aarch64"));
        let arch_object: PlatformConstraint = serde_json::from_str(r#"{"arch":"amd64"}"#).unwrap();
        assert_eq!(arch_object, arch("x86_64"));
        let os_object: PlatformConstraint = serde_json::from_str(r#"{"os":"linux"}"#).unwrap();
        assert_eq!(os_object, os("linux"));
        let local: PlatformConstraint = serde_json::from_str(r#""local""#).unwrap();
        assert_eq!(local, PlatformConstraint::Local);
        assert!(serde_json::from_str::<PlatformConstraint>(r#""linx-any""#).is_err());
        assert!(serde_json::from_str::<PlatformConstraint>(r#"{"os":"linx"}"#).is_err());
        assert!(serde_json::from_str::<PlatformConstraint>(r#"{"cpu":"x"}"#).is_err());
        assert!(
            serde_json::from_str::<PlatformConstraint>(r#"{"os":"linux","arch":"x"}"#).is_err()
        );
    }

    #[test]
    fn serialisation_keeps_the_object_form_for_concrete_constraints() {
        let json = serde_json::to_value(exact("linux", "x86_64")).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"exact": {"os": "linux", "arch": "x86_64"}})
        );
        assert_eq!(
            serde_json::to_value(PlatformConstraint::Any).unwrap(),
            "any"
        );
    }

    #[test]
    fn apple_silicon_matches_by_either_os_name_and_arch_alias() {
        let host = platform("macos", "aarch64");
        assert!(exact("darwin", "aarch64").matches(&host));
        assert!(parse("macos-aarch64", APPLE_SILICON)
            .unwrap()
            .matches(&host));
        assert!(parse("darwin-arm64", APPLE_SILICON).unwrap().matches(&host));
        assert!(parse("darwin-any", APPLE_SILICON).unwrap().matches(&host));
        assert!(!exact("linux", "aarch64").matches(&host));
        assert!(!parse("any-x86_64", APPLE_SILICON).unwrap().matches(&host));
    }

    #[test]
    fn bare_architecture_matches_any_os_with_that_architecture() {
        let constraint = parse("any-arm64", APPLE_SILICON).unwrap();
        assert!(constraint.matches(&platform("darwin", "aarch64")));
        assert!(constraint.matches(&platform("linux", "aarch64")));
        assert!(!constraint.matches(&platform("linux", "x86_64")));
    }

    #[test]
    fn local_matches_only_the_invoking_host() {
        let host = Host::current();
        assert!(PlatformConstraint::Local.matches_target(host.os, Some(host.arch)));
        assert!(!PlatformConstraint::Local.matches_target("linux", Some("riscv64")));
    }

    #[test]
    fn local_is_the_default_for_an_omitted_platform() {
        assert_eq!(PlatformConstraint::default(), PlatformConstraint::Local);
    }
}
