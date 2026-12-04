//! The platform string grammar and the constraints it parses to.
//!
//! A platform is `<os>-<arch>`. Either part may be `any`, and `host` stands for
//! the invoking machine's value at parse time. `any` alone means `any-any`,
//! `local` stands alone for this machine, a bare OS means any architecture,
//! and a bare architecture means any OS. A bare `host` means the full host
//! platform.
//!
//! A platform string may also carry capability needs after `+`, as
//! `<platform>[+<need>]...`; [`PlatformRequirement::parse`] reads that form.
//! The plain platform parser rejects `+` rather than dropping the needs.

use std::fmt;
use std::str::FromStr;

use serde::de::value::MapAccessDeserializer;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use super::{Capabilities, Platform};
use crate::{Error, Result};

const KNOWN_OSES: &[&str] = &["darwin", "linux"];
const KNOWN_ARCHES: &[&str] = &["aarch64", "x86_64"];
const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;

/// A platform string with its capability needs: `<platform>[+<need>]...`.
///
/// Needs are `display`, `gpu`, `remote`, `cores=N`, `memory=SIZE`, `vram=SIZE` and
/// `label=NAME` and `image=NAME`. Each scalar need may appear once; labels may repeat. `SIZE`
/// is a whole number with a `g` or `m` suffix, in binary units.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlatformRequirement {
    pub platform: PlatformConstraint,
    pub needs: Capabilities,
    pub remote: bool,
    /// Operator-allowlisted image profile on a remote daemon.
    pub image: Option<String>,
}

impl PlatformRequirement {
    /// Parse a platform string with optional need suffixes, such as
    /// `any+display`, `linux-x86_64+gpu` or `any+cores=8+memory=16g`.
    pub fn parse(input: &str) -> Result<Self> {
        parse_requirement(input, Host::current())
    }
}

impl<'de> Deserialize<'de> for PlatformRequirement {
    fn deserialize<D: Deserializer<'de>>(input: D) -> std::result::Result<Self, D::Error> {
        struct RequirementVisitor;

        impl<'de> Visitor<'de> for RequirementVisitor {
            type Value = PlatformRequirement;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    "a platform string such as any+display, or an object such as {\"os\": \"linux\"}",
                )
            }

            fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
                PlatformRequirement::parse(value).map_err(|error| E::custom(error.to_string()))
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let platform = PlatformConstraint::deserialize(MapAccessDeserializer::new(map))?;
                Ok(Self::Value {
                    platform,
                    needs: Capabilities::default(),
                    remote: false,
                    image: None,
                })
            }
        }

        input.deserialize_any(RequirementVisitor)
    }
}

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

/// Parse a platform alone, with an injected host so tests can name any
/// machine. A string with need suffixes is an error, not a silent drop.
fn parse(input: &str, host: Host) -> Result<PlatformConstraint> {
    if input.contains('+') {
        return Err(Error::usage(format!(
            "{input:?} has capability needs; read it with PlatformRequirement::parse"
        )));
    }
    parse_platform(input, host)
}

/// Parse `<platform>[+<need>]...`, with the platform part as [`parse_platform`]
/// reads it.
fn parse_requirement(input: &str, host: Host) -> Result<PlatformRequirement> {
    let mut parts = input.split('+');
    let platform_text = parts.next().unwrap_or_default();
    if platform_text.is_empty() && input.contains('+') {
        return Err(Error::usage(format!(
            "empty platform before \"+\" in {input:?}"
        )));
    }
    let platform = parse_platform(platform_text, host)?;
    let mut needs = Capabilities::default();
    let mut remote = false;
    let mut image = None;
    for need in parts {
        if need == "remote" {
            set_flag(&mut remote, "remote", input)?;
        } else if let Some(name) = need.strip_prefix("image=") {
            validate_image_profile(name)?;
            if platform == PlatformConstraint::Local {
                return Err(Error::usage(format!(
                    "need {need:?} requires a remote platform in {input:?}"
                )));
            }
            set_once(&mut image, name.to_owned(), "image", input)?;
        } else {
            apply_need(&mut needs, need, input)?;
        }
    }
    if remote && platform == PlatformConstraint::Local {
        return Err(Error::usage(
            "local+remote is invalid: local and remote conflict",
        ));
    }
    Ok(PlatformRequirement {
        platform,
        needs,
        remote,
        image,
    })
}

/// Validate the name of an operator-allowlisted run image profile.
pub fn validate_image_profile(name: &str) -> Result<()> {
    fn alphanumeric(byte: u8) -> bool {
        byte.is_ascii_lowercase() || byte.is_ascii_digit()
    }

    let mut bytes = name.bytes();
    if name.len() <= 64
        && bytes.next().is_some_and(alphanumeric)
        && bytes.all(|byte| alphanumeric(byte) || b"._-".contains(&byte))
    {
        return Ok(());
    }
    Err(Error::usage(format!(
        "invalid image profile {name:?}: expected [a-z0-9][a-z0-9._-]* (1 to 64 characters)"
    )))
}

/// Apply one `+` suffix to the needs. Each scalar need may appear once.
fn apply_need(needs: &mut Capabilities, need: &str, input: &str) -> Result<()> {
    if need.is_empty() {
        return Err(Error::usage(format!("empty need in {input:?}")));
    }
    let (name, value) = match need.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (need, None),
    };
    match (name, value) {
        ("display", None) => set_flag(&mut needs.display, name, input),
        ("gpu", None) => set_flag(&mut needs.gpu, name, input),
        ("display" | "gpu", Some(_)) => Err(Error::usage(format!(
            "need {name:?} takes no value in {input:?}"
        ))),
        ("cores" | "memory" | "vram" | "label" | "image", None) => Err(Error::usage(format!(
            "need {name:?} needs a value in {input:?}"
        ))),
        ("cores", Some(value)) => {
            let cores = whole_number(value)
                .and_then(|cores| u32::try_from(cores).ok())
                .filter(|cores| *cores > 0)
                .ok_or_else(|| {
                    Error::usage(format!(
                        "need \"cores\" needs a positive whole number, found {value:?} in {input:?}"
                    ))
                })?;
            set_once(&mut needs.min_cores, cores, name, input)
        }
        ("memory", Some(value)) => {
            let bytes = parse_size(value, name, input)?;
            set_once(&mut needs.min_memory_bytes, bytes, name, input)
        }
        ("vram", Some(value)) => {
            let bytes = parse_size(value, name, input)?;
            set_once(&mut needs.min_vram_bytes, bytes, name, input)
        }
        ("label", Some(value)) => {
            if value.is_empty() || value.contains(char::is_whitespace) {
                return Err(Error::usage(format!(
                    "need \"label\" needs a name without spaces, found {value:?} in {input:?}"
                )));
            }
            if !needs.labels.iter().any(|label| label == value) {
                needs.labels.push(value.to_owned());
            }
            Ok(())
        }
        _ => Err(Error::usage(format!("unknown need {name:?} in {input:?}"))),
    }
}

fn set_flag(flag: &mut bool, name: &str, input: &str) -> Result<()> {
    if *flag {
        return Err(duplicate_need(name, input));
    }
    *flag = true;
    Ok(())
}

fn set_once<T>(slot: &mut Option<T>, value: T, name: &str, input: &str) -> Result<()> {
    if slot.is_some() {
        return Err(duplicate_need(name, input));
    }
    *slot = Some(value);
    Ok(())
}

fn duplicate_need(name: &str, input: &str) -> Error {
    Error::usage(format!(
        "need {name:?} is given more than once in {input:?}"
    ))
}

/// A size such as `16g` or `512m`: a positive whole number with a `g` or `m`
/// suffix, in binary units.
fn parse_size(value: &str, name: &str, input: &str) -> Result<u64> {
    let lower = value.to_ascii_lowercase();
    let (digits, unit) = if let Some(digits) = lower.strip_suffix('g') {
        (digits, GIB)
    } else if let Some(digits) = lower.strip_suffix('m') {
        (digits, MIB)
    } else {
        return Err(size_error(name, value, input));
    };
    whole_number(digits)
        .filter(|count| *count > 0)
        .and_then(|count| count.checked_mul(unit))
        .ok_or_else(|| size_error(name, value, input))
}

fn size_error(name: &str, value: &str, input: &str) -> Error {
    Error::usage(format!(
        "need {name:?} needs a positive size such as 16g or 512m, found {value:?} in {input:?}"
    ))
}

/// Digits only, so a sign or space is not a number here.
fn whole_number(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Parse only the platform part, with an injected host.
fn parse_platform(input: &str, host: Host) -> Result<PlatformConstraint> {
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
    use crate::run::RunRequest;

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

    fn requirement(platform: PlatformConstraint, needs: Capabilities) -> PlatformRequirement {
        PlatformRequirement {
            platform,
            needs,
            remote: false,
            image: None,
        }
    }

    fn parse_requirement_at(input: &str) -> Result<PlatformRequirement> {
        super::parse_requirement(input, APPLE_SILICON)
    }

    #[test]
    fn image_profiles_follow_the_platform_and_other_needs() {
        let any = PlatformRequirement::parse("any+image=playwright").unwrap();
        assert_eq!(any.platform, PlatformConstraint::Any);
        assert_eq!(any.image.as_deref(), Some("playwright"));

        let linux = PlatformRequirement::parse("linux-x86_64+image=cuda+gpu").unwrap();
        assert_eq!(linux.platform, exact("linux", "x86_64"));
        assert_eq!(linux.image.as_deref(), Some("cuda"));
        assert!(linux.needs.gpu);

        assert!(super::validate_image_profile(&"a".repeat(64)).is_ok());
        assert!(super::validate_image_profile(&"a".repeat(65)).is_err());
        assert!(super::validate_image_profile("0a.b-c_d").is_ok());
        for input in [
            "any+image",
            "any+image=",
            "any+image=../bad",
            "any+image=Some",
            "any+image=é",
            "any+image=my profile",
            "any+image=good+image=other",
            "any+image=good+image=good",
            "local+image=good",
        ] {
            let error = PlatformRequirement::parse(input).unwrap_err();
            assert!(error.to_string().contains("image"), "{input}: {error}");
        }
        let error = PlatformRequirement::parse("any+image=../bad").unwrap_err();
        assert!(error.to_string().contains("../bad"));
    }

    const GIB_BYTES: u64 = 1024 * 1024 * 1024;

    #[test]
    fn needs_follow_every_platform_form() {
        let cases = [
            (
                "any+display",
                PlatformConstraint::Any,
                Capabilities {
                    display: true,
                    ..Default::default()
                },
            ),
            (
                "linux-x86_64+gpu",
                exact("linux", "x86_64"),
                Capabilities {
                    gpu: true,
                    ..Default::default()
                },
            ),
            (
                "any+cores=8+memory=16g",
                PlatformConstraint::Any,
                Capabilities {
                    min_cores: Some(8),
                    min_memory_bytes: Some(16 * GIB_BYTES),
                    ..Default::default()
                },
            ),
            (
                "linux+label=oxide",
                os("linux"),
                Capabilities {
                    labels: vec!["oxide".to_owned()],
                    ..Default::default()
                },
            ),
            (
                "local+display",
                PlatformConstraint::Local,
                Capabilities {
                    display: true,
                    ..Default::default()
                },
            ),
            (
                "any-arm64+vram=8G+gpu",
                arch("aarch64"),
                Capabilities {
                    gpu: true,
                    min_vram_bytes: Some(8 * GIB_BYTES),
                    ..Default::default()
                },
            ),
            (
                "any+memory=512m+label=a+label=b+label=a",
                PlatformConstraint::Any,
                Capabilities {
                    min_memory_bytes: Some(512 * 1024 * 1024),
                    labels: vec!["a".to_owned(), "b".to_owned()],
                    ..Default::default()
                },
            ),
        ];
        for (input, platform, needs) in cases {
            assert_eq!(
                parse_requirement_at(input).unwrap(),
                requirement(platform, needs),
                "{input}"
            );
        }
    }

    #[test]
    fn remote_need_and_conflicts() {
        let parsed = parse_requirement_at("any+display+remote").unwrap();
        assert!(parsed.remote && parsed.needs.display);
        for input in ["local+remote", "any+remote+remote"] {
            assert!(parse_requirement_at(input).is_err(), "{input}");
        }
    }

    #[test]
    fn invalid_needs_name_the_bad_part() {
        let cases = [
            ("any+dispaly", r#"unknown need "dispaly" in "any+dispaly""#),
            ("any+display ", r#"unknown need "display " in"#),
            ("any+cores", r#"need "cores" needs a value"#),
            ("any+memory", r#"need "memory" needs a value"#),
            ("any+label", r#"need "label" needs a value"#),
            ("any+display=yes", r#"need "display" takes no value"#),
            ("any+gpu=1", r#"need "gpu" takes no value"#),
            ("any+cores=0", "positive whole number"),
            ("any+cores=+8", "positive whole number"),
            ("any+cores= 8", "positive whole number"),
            ("any+cores=99999999999", "positive whole number"),
            ("any+memory=16", "positive size such as 16g"),
            ("any+memory=0g", "positive size such as 16g"),
            ("any+memory=g", "positive size such as 16g"),
            ("any+vram=1t", "positive size such as 16g"),
            ("any+memory=1.5g", "positive size such as 16g"),
            (
                "any+display+display",
                r#"need "display" is given more than once"#,
            ),
            (
                "any+cores=8+cores=4",
                r#"need "cores" is given more than once"#,
            ),
            (
                "any+memory=16g+memory=8g",
                r#"need "memory" is given more than once"#,
            ),
            ("any+", "empty need"),
            ("any++display", "empty need"),
            ("+display", r#"empty platform before "+""#),
            ("any+label=", "needs a name without spaces"),
            ("any+label=a b", "needs a name without spaces"),
            ("linx-any+display", r#"unknown os "linx""#),
            ("local-any+display", "local stands alone"),
        ];
        for (input, message) in cases {
            let error = parse_requirement_at(input).unwrap_err().to_string();
            assert!(error.contains(message), "{input}: {error}");
        }
    }

    #[test]
    fn the_plain_parser_refuses_needs_instead_of_dropping_them() {
        assert!(parse("any+display", APPLE_SILICON).is_err());
        let error = parse("linux-any+gpu", APPLE_SILICON)
            .unwrap_err()
            .to_string();
        assert!(error.contains("PlatformRequirement::parse"), "{error}");
        assert!("linux-any+gpu".parse::<PlatformConstraint>().is_err());
        assert!(serde_json::from_str::<PlatformConstraint>(r#""any+display""#).is_err());
        assert!(serde_json::from_str::<PlatformRequirement>(r#""any+dispaly""#).is_err());
    }

    #[test]
    fn a_requirement_deserialises_from_either_form() {
        let from_string: PlatformRequirement =
            serde_json::from_str(r#""any+cores=4+display""#).unwrap();
        assert_eq!(from_string.platform, PlatformConstraint::Any);
        assert!(from_string.needs.display);
        assert_eq!(from_string.needs.min_cores, Some(4));

        let from_object: PlatformRequirement = serde_json::from_str(r#"{"os":"linux"}"#).unwrap();
        assert_eq!(
            from_object,
            requirement(os("linux"), Capabilities::default())
        );
    }

    #[test]
    fn merging_keeps_the_stricter_need() {
        let mut needs = Capabilities {
            display: true,
            min_cores: Some(4),
            min_memory_bytes: Some(8 * GIB_BYTES),
            labels: vec!["a".to_owned()],
            ..Default::default()
        };
        needs.merge(&Capabilities {
            gpu: true,
            min_cores: Some(8),
            min_memory_bytes: Some(4 * GIB_BYTES),
            min_vram_bytes: Some(1),
            labels: vec!["a".to_owned(), "b".to_owned()],
            ..Default::default()
        });
        assert_eq!(
            needs,
            Capabilities {
                display: true,
                gpu: true,
                min_cores: Some(8),
                min_memory_bytes: Some(8 * GIB_BYTES),
                min_vram_bytes: Some(1),
                labels: vec!["a".to_owned(), "b".to_owned()],
            }
        );

        let mut empty = Capabilities::default();
        empty.merge(&Capabilities {
            min_cores: Some(2),
            ..Default::default()
        });
        assert_eq!(empty.min_cores, Some(2));
        assert!(!empty.display && !empty.gpu);
    }

    fn request_json(platform: serde_json::Value, needs: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "platform": platform,
            "needs": needs,
            "source": {"repo": "https://example.test/project.git", "base": "base", "tree": "tree"},
            "command": ["check"],
            "budget": {"secs": 30, "nanos": 0},
            "fallback": "local_allowed",
            "owner": {"checkout": "/tmp/barge-test-owner"}
        })
    }

    #[test]
    fn request_platform_needs_merge_with_request_needs() {
        let request: RunRequest = serde_json::from_value(request_json(
            serde_json::json!("any+cores=8+label=oxide"),
            serde_json::json!({"min_cores": 16, "labels": ["gpu-box", "oxide"]}),
        ))
        .unwrap();
        assert_eq!(request.platform, PlatformConstraint::Any);
        assert_eq!(request.needs.min_cores, Some(16));
        assert_eq!(request.needs.labels, vec!["gpu-box", "oxide"]);

        let serialised = serde_json::to_value(&request).unwrap();
        assert_eq!(serialised["platform"], "any");
        assert_eq!(serialised["needs"]["min_cores"], 16);
        let again: RunRequest = serde_json::from_value(serialised).unwrap();
        assert_eq!(again, request);
    }

    #[test]
    fn a_request_without_a_platform_stays_local() {
        let mut json = request_json(serde_json::json!("local"), serde_json::json!({}));
        json.as_object_mut().unwrap().remove("platform");
        let request: RunRequest = serde_json::from_value(json).unwrap();
        assert_eq!(request.platform, PlatformConstraint::Local);
        assert_eq!(request.needs, Capabilities::default());
    }

    #[test]
    fn set_platform_replaces_the_platform_and_merges_needs() {
        let mut request: RunRequest = serde_json::from_value(request_json(
            serde_json::json!("any"),
            serde_json::json!({"min_cores": 2}),
        ))
        .unwrap();
        request.set_platform(PlatformRequirement::parse("local+display").unwrap());
        assert_eq!(request.platform, PlatformConstraint::Local);
        assert!(request.needs.display);
        assert_eq!(request.needs.min_cores, Some(2));
    }

    #[test]
    fn platform_image_overrides_the_request_only_when_specified() {
        let mut json = request_json(serde_json::json!("any"), serde_json::json!({}));
        json["image"] = serde_json::json!("default");
        let request: RunRequest = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(request.image.as_deref(), Some("default"));

        json["platform"] = serde_json::json!("any+image=playwright");
        let mut request: RunRequest = serde_json::from_value(json).unwrap();
        assert_eq!(request.image.as_deref(), Some("playwright"));
        request.set_platform(PlatformRequirement::parse("linux+gpu").unwrap());
        assert_eq!(request.image.as_deref(), Some("playwright"));
        request.set_platform(PlatformRequirement::parse("linux+image=cuda").unwrap());
        assert_eq!(request.image.as_deref(), Some("cuda"));
        assert!(request.needs.gpu);

        let encoded = serde_json::to_value(&request).unwrap();
        assert_eq!(encoded["image"], "cuda");
        assert_eq!(
            serde_json::from_value::<RunRequest>(encoded).unwrap(),
            request
        );
        request.set_platform(PlatformRequirement::parse("local").unwrap());
        assert!(request.validate_image().is_err());
    }
}
