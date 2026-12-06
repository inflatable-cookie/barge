use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use barge::{Absent, Error, Result};

pub(crate) fn parse_size(text: &str) -> Result<u64> {
    let trimmed = text.trim();
    let split = trimmed
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (digits, suffix) = trimmed.split_at(split);
    if digits.is_empty() {
        return Err(Error::usage(format!(
            "size {text:?} must start with a number"
        )));
    }
    let value: u64 = digits
        .parse()
        .map_err(|_| Error::usage(format!("size {text:?} has too many digits")))?;
    let multiplier: u64 = match suffix.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024 * 1024 * 1024 * 1024,
        other => {
            return Err(Error::usage(format!(
                "size {text:?} ends with {other:?}; use bytes, KiB, MiB, GiB or TiB"
            )))
        }
    };
    value
        .checked_mul(multiplier)
        .ok_or_else(|| Error::usage(format!("size {text:?} is too large")))
}

pub(crate) fn parse_duration(flag: &str, text: &str) -> Result<Duration> {
    // Discovery and pairing historically accepted fractional bare seconds.
    if flag == "timeout" {
        if let Ok(seconds) = text.parse::<f64>() {
            return Duration::try_from_secs_f64(seconds)
                .map_err(|_| Error::usage("--timeout must be 0-3600 seconds"));
        }
    }
    let unsigned = text.strip_prefix('+').unwrap_or(text);
    let split = unsigned
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(unsigned.len());
    let (number, unit) = unsigned.split_at(split);
    let multiplier = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        // Already accepted for service TTLs and gateway leases.
        "d" => 86400,
        _ => {
            return Err(Error::usage(format!(
                "--{flag} uses seconds or a suffix of s, m, h or d"
            )))
        }
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(multiplier))
        .map(Duration::from_secs)
        .ok_or_else(|| Error::usage(format!("--{flag} needs a valid duration")))
}

pub(crate) fn positive_duration(flag: &str, text: &str) -> Result<Duration> {
    let duration = parse_duration(flag, text)?;
    if duration.is_zero() {
        return Err(Error::usage(format!(
            "--{flag} must be a positive duration"
        )));
    }
    Ok(duration)
}

pub(crate) fn parse_bool(field: &str, text: &str) -> Result<bool> {
    match text {
        "true" | "yes" => Ok(true),
        "false" | "no" => Ok(false),
        other => Err(Error::usage(format!(
            "--{field} {other:?} must be true or false"
        ))),
    }
}

pub(crate) fn parse_absent(text: &str) -> Result<Absent> {
    if text == "fail" {
        return Ok(Absent::Fail);
    }
    if let Some(path) = text.strip_prefix("fallback:") {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err(Error::usage(format!(
                "--absent {text:?} needs an absolute fallback path"
            )));
        }
        return Ok(Absent::Fallback { path });
    }
    Err(Error::usage(
        "--absent must be fail or fallback:<absolute path>",
    ))
}

pub(crate) fn expect_no_positionals(options: &Options) -> Result<()> {
    if let Some(extra) = options.positionals.first() {
        return Err(Error::usage(format!("unexpected argument {extra:?}")));
    }
    Ok(())
}

/// One command's parsed options.
#[derive(Debug, Default)]
pub(crate) struct Options {
    pub(crate) values: HashMap<String, String>,
    pub(crate) flags: Vec<String>,
    pub(crate) positionals: Vec<String>,
    pub(crate) repeated: Vec<String>,
}

impl Options {
    pub(crate) fn parse(
        arguments: &[String],
        value_flags: &[&str],
        flag_flags: &[&str],
    ) -> Result<Self> {
        Self::parse_with_aliases(arguments, value_flags, flag_flags, &[])
    }

    pub(crate) fn parse_with_aliases(
        arguments: &[String],
        value_flags: &[&str],
        flag_flags: &[&str],
        aliases: &[(&str, &str)],
    ) -> Result<Self> {
        Self::parse_options(arguments, value_flags, flag_flags, None, aliases)
    }

    pub(crate) fn parse_repeated(
        arguments: &[String],
        value_flags: &[&str],
        flag_flags: &[&str],
        repeat: Option<&str>,
    ) -> Result<Self> {
        Self::parse_options(arguments, value_flags, flag_flags, repeat, &[])
    }

    fn parse_options(
        arguments: &[String],
        value_flags: &[&str],
        flag_flags: &[&str],
        repeat: Option<&str>,
        aliases: &[(&str, &str)],
    ) -> Result<Self> {
        let mut options = Self::default();
        let mut index = 0;
        while index < arguments.len() {
            let argument = &arguments[index];
            index += 1;
            if argument == "--" {
                options
                    .positionals
                    .extend(arguments[index..].iter().cloned());
                break;
            }
            let Some(rest) = argument.strip_prefix("--") else {
                options.positionals.push(argument.clone());
                continue;
            };
            let (name, inline) = match rest.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (rest, None),
            };
            let name = aliases
                .iter()
                .find_map(|(old, new)| (*old == name).then_some(*new))
                .unwrap_or(name);
            if flag_flags.contains(&name) {
                if inline.is_some() {
                    return Err(Error::usage(format!("--{name} takes no value")));
                }
                options.flags.push(name.to_string());
                continue;
            }
            if value_flags.contains(&name) || repeat == Some(name) {
                let value = match inline {
                    Some(value) => value,
                    None => {
                        let value = arguments
                            .get(index)
                            .cloned()
                            .ok_or_else(|| Error::usage(format!("--{name} needs a value")))?;
                        index += 1;
                        value
                    }
                };
                if repeat == Some(name) {
                    options.repeated.push(value);
                    continue;
                }
                if options.values.insert(name.to_string(), value).is_some() {
                    return Err(Error::usage(format!("--{name} was given twice")));
                }
                continue;
            }
            return Err(Error::usage(format!("unknown option --{name}")));
        }
        Ok(options)
    }

    pub(crate) fn get(&self, name: &str) -> Option<String> {
        self.values.get(name).cloned()
    }

    pub(crate) fn duration(&self, name: &str) -> Result<Option<Duration>> {
        self.values
            .get(name)
            .map(|text| parse_duration(name, text))
            .transpose()
    }

    pub(crate) fn required(&self, name: &str) -> Result<String> {
        self.get(name)
            .ok_or_else(|| Error::usage(format!("--{name} is required")))
    }

    pub(crate) fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|flag| flag == name)
    }

    pub(crate) fn single(&self, command: &str, field: &str) -> Result<String> {
        match self.positionals.as_slice() {
            [only] => Ok(only.clone()),
            [] => Err(Error::usage(format!("{command} needs <{field}>"))),
            _ => Err(Error::usage(format!("{command} takes one <{field}>"))),
        }
    }

    pub(crate) fn two_positionals(&self, command: &str) -> Result<(String, String)> {
        match self.positionals.as_slice() {
            [area, id] => Ok((area.clone(), id.clone())),
            _ => Err(Error::usage(format!(
                "root {command} needs <namespace>/<area> <id>"
            ))),
        }
    }
}

/// Options that never take a value: the word after one is a command word or a
/// positional, never its value. Anything else starting with `--` consumes the
/// next word as its value, unless that word starts with `-` too.
const VALUELESS_OPTIONS: &[&str] = &[
    "apply",
    "bytes",
    "check",
    "clear-stop-command",
    "clear-wake-command",
    "clear-wake-timeout",
    "client-only",
    "clear-idle-stop",
    "confirm-stopped",
    "dry-run",
    "follow",
    "forward",
    "high-ports",
    "h",
    "help",
    "import-layout",
    "json",
    "no-bytes",
    "no-names",
    "no-wake-command",
    "no-wake-timeout",
    "plan",
    "renew",
    "replace",
    "retarget-unrecorded",
    "tls",
    "yes",
];

/// The command words in an argument list: option names and their values
/// skipped, so `--help` matches the command no matter where the options sit.
/// Stops at `--`, whose words are not parsed as barge arguments.
pub(crate) fn command_words(path: &[String]) -> Vec<&str> {
    let mut words = Vec::new();
    let mut index = 0;
    while index < path.len() {
        let argument = path[index].as_str();
        if argument == "--" {
            break;
        }
        if argument.starts_with('-') && argument != "-" {
            if let Some(name) = argument.strip_prefix("--") {
                let (name, inline) = match name.split_once('=') {
                    Some((name, _)) => (name, true),
                    None => (name, false),
                };
                if !inline && !VALUELESS_OPTIONS.contains(&name) {
                    if let Some(next) = path.get(index + 1) {
                        if !next.starts_with('-') {
                            index += 1;
                        }
                    }
                }
            }
            index += 1;
            continue;
        }
        words.push(argument);
        index += 1;
    }
    words
}

#[cfg(test)]
mod tests {
    use super::{parse_absent, parse_size, Options};
    use barge::Absent;
    use std::path::PathBuf;
    use std::time::Duration;

    #[test]
    fn durations_convert_units_and_keep_legacy_seconds() {
        for (input, seconds) in [
            ("30", 30),
            ("30s", 30),
            ("10m", 600),
            ("2h", 7200),
            ("1d", 86400),
            ("0", 0),
        ] {
            assert_eq!(
                super::parse_duration("for", input).unwrap(),
                Duration::from_secs(seconds)
            );
        }
        assert_eq!(
            super::parse_duration("timeout", "0.5").unwrap(),
            Duration::from_millis(500)
        );
        assert!(super::positive_duration("lease", "0s").is_err());
        for input in ["-1", "0.5", "6ms", "1m30s", "18446744073709551615h"] {
            assert!(super::parse_duration("delay", input).is_err(), "{input}");
        }
    }

    #[test]
    fn sizes_parse_and_refuse() {
        assert_eq!(parse_size("10GiB").unwrap(), 10 * 1024 * 1024 * 1024);
        assert_eq!(parse_size("512").unwrap(), 512);
        assert_eq!(parse_size("1 MiB").unwrap(), 1024 * 1024);
        assert!(parse_size("ten").is_err());
        assert!(parse_size("1PiB").is_err());
    }

    #[test]
    fn options_refuse_unknown_flags() {
        let parsed = Options::parse(
            &["--volume".to_string(), "Builds".to_string()],
            &["volume"],
            &[],
        )
        .unwrap();
        assert_eq!(parsed.get("volume").as_deref(), Some("Builds"));
        assert!(Options::parse(&["--nope".to_string()], &[], &[]).is_err());
    }

    #[test]
    fn absent_policies_parse() {
        assert_eq!(parse_absent("fail").unwrap(), Absent::Fail);
        assert_eq!(
            parse_absent("fallback:/tmp/pool").unwrap(),
            Absent::Fallback {
                path: PathBuf::from("/tmp/pool")
            }
        );
        assert!(parse_absent("fallback:relative").is_err());
    }
}
