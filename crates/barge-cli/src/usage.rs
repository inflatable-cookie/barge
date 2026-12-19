//! The public command paths and their help. Dispatch checks this table before
//! calling a command module, which owns that command's argument validation.

use crate::args::command_words;

struct Command {
    path: &'static str,
    args: &'static str,
    description: &'static str,
    forms: &'static [&'static str],
}

impl Command {
    const fn new(path: &'static str, args: &'static str, description: &'static str) -> Self {
        Self {
            path,
            args,
            description,
            forms: &[],
        }
    }

    const fn forms(mut self, forms: &'static [&'static str]) -> Self {
        self.forms = forms;
        self
    }

    fn synopsis(&self, args: &str) -> String {
        if args.is_empty() {
            self.path.to_owned()
        } else {
            format!("{} {args}", self.path)
        }
    }
}

struct Area {
    title: &'static str,
    commands: &'static [Command],
}

const AREAS: &[Area] = &[
    Area {
        title: "Storage",
        commands: &[
            Command::new("status", "[--storage]", "show a four-area overview or storage detail"),
            Command::new("usage", "[--volume NAME]", "show cached folder sizes and cleanup candidates"),
            Command::new("volume add", "--name N --mount PATH [options]", "add a volume by mount and UUID").forms(&[
                "--name N --mount PATH [--uuid U] [--root-dir DIR] [--availability permanent|ephemeral] [--durability expendable|kept] [--reserve SIZE] [--floor SIZE] [--import-layout]",
            ]),
            Command::new("volume add-ram", "--name N --size SIZE [--mount PATH] [--reserve SIZE] [--short-layout]", "add a RAM-backed scratch volume or migrate it to a short layout"),
            Command::new("volume eject", "<name>", "detach a managed RAM disk"),
            Command::new("volume remove", "<name>", "forget a volume and the areas on it"),
            Command::new("volume list", "", "list registered volumes and their state"),
            Command::new("volume status", "<name>", "show a volume's identity and free space"),
            Command::new("area add", "--namespace NS --name A --volume V [options]", "add a storage area").forms(&[
                "--namespace NS --name A --volume V [--folder DIR] [--absent fail|fallback:PATH] [--soft-cap SIZE] [--counts-toward-reserve true|false]",
            ]),
            Command::new("area list", "[--volume V]", "list areas and their locations"),
            Command::new("root list", "<namespace>/<area> [--bytes]", "list roots, holds, pins and stragglers"),
            Command::new("root pin", "<namespace>/<area> <id> [--reason TEXT]", "protect a root from pruning"),
            Command::new("root unpin", "<namespace>/<area> <id>", "remove a root's pin"),
            Command::new("root evict", "<namespace>/<area> <id>", "move a root to trash and delete it"),
            Command::new("scratch new", "--label L [options]", "create an expiring scratch directory (default TTL 24h)").forms(&[
                "--label L [--project P] [--volume V [--fallback V]] [--ttl DUR]",
            ]),
            Command::new("scratch done", "<path|id> [--volume V] [--project P]", "delete a finished scratch directory"),
            Command::new("scratch sweep", "--volume V [--project P]", "delete expired idle scratch roots"),
            Command::new("scratch defaults", "[options]", "show or set account scratch defaults").forms(&[
                "[--volume V | --clear-volume] [--fallback V | --clear-fallback] [--ttl DUR | --clear-ttl]",
            ]),
            Command::new("skill install", "[--check] [--dry-run]", "install or check the global Barge agent skill"),
            Command::new("skill uninstall", "[--dry-run]", "remove the Barge-owned global agent skill"),
            Command::new("maintain", "[--dry-run] [--budget DUR]", "sweep expired scratch, stragglers and leftover area trash (budget from config or --budget)"),
            Command::new("maintain install", "[--dry-run]", "install the scheduled housekeeping timer"),
            Command::new("maintain uninstall", "[--dry-run]", "remove the scheduled housekeeping timer"),
            Command::new("prune", "--volume V [--dry-run]", "evict idle roots to meet space policy"),
            Command::new("layout show", "", "show resource placements"),
            Command::new("layout set", "<class> --volume V --path PATH [--absent POLICY]", "set a resource placement"),
            Command::new("path", "<class> [--project P]", "resolve a resource path"),
            Command::new("env", "[--shell zsh|bash|fish]", "print shell assignments (no JSON)"),
            Command::new("bind list", "", "list recorded bindings"),
            Command::new("bind plan", "--consumer C --class K --link PATH --to DEST", "print a binding plan for review"),
            Command::new("bind apply", "--plan FILE|- [--replace]", "apply a reviewed binding plan"),
            Command::new("bind adopt", "--consumer C --class K --link PATH [--to DEST]", "record an existing link"),
            Command::new("bind undo", "<consumer>", "restore the entry a binding replaced"),
            Command::new("move", "--plan | --apply --plan FILE|-", "plan or apply a resource move").forms(&[
                "<class> <new-path> --plan",
                "--item PATH --into CLASS[/SUB] --plan",
                "--apply --plan FILE|- [--confirm-stopped] [--retarget-unrecorded]",
            ]),
            Command::new("survey", "<volume> [--bytes]", "classify top-level items and optionally walk them for sizes"),
            Command::new("doctor", "", "check volume, layout and binding drift"),
            Command::new("init", "[--path DIR] [--check | --remove]", "show migration notice or remove retired AGENTS.local.md"),
        ],
    },
    Area {
        title: "Machines",
        commands: &[
            Command::new("machine discover", "[--timeout DUR]", "find nearby machines"),
            Command::new("machine add", "<name> | --name N --hostname H [options]", "add a discovered or manually configured machine").forms(&[
                "<name> [--name N] [--timeout DUR] [--wake-timeout DUR] [--stop-command JSON] [--idle-stop DUR]",
                "--name N --hostname H [--mac MAC] [--tailscale-name N] [--broadcast IPv4] [--port PORT] [--daemon-port PORT] [--wake-command JSON] [--wake-timeout DUR] [--stop-command JSON] [--idle-stop DUR]",
            ]),
            Command::new("machine set", "<name> [options]", "update a registered machine").forms(&[
                "<name> [--hostname H] [--mac MAC] [--tailscale-name N] [--wake-command JSON | --clear-wake-command] [--wake-timeout DUR | --clear-wake-timeout] [--stop-command JSON | --clear-stop-command] [--idle-stop DUR | --clear-idle-stop]",
            ]),
            Command::new("machine list", "", "list registered machines"),
            Command::new("machine remove", "<name>", "remove a machine from the registry"),
            Command::new("machine wake", "<name>", "wake a machine"),
            Command::new("machine stop", "<name>", "run the configured host-side stop command"),
            Command::new("machine pair", "<name> [--client-name N] [--timeout DUR]", "show a code and wait up to 10 minutes for the machine to approve it"),
            Command::new("machine approve", "<name> [request]", "approve a pairing request over the LAN"),
            Command::new("machine deny", "<name> [request]", "deny a pairing request over the LAN"),
            Command::new("machine unpair", "<name>", "forget this client's pairing credentials"),
            Command::new("machine clients", "<name>", "list paired clients"),
            Command::new("machine revoke", "<name> <client-id>", "revoke a paired client"),
            Command::new("machine status", "<name>", "show the machine state reported by barged"),
            Command::new("machine hold", "<name> [--reason TEXT]", "block new run leases on this account"),
            Command::new("machine release", "<name>", "clear this account's operator hold"),
            Command::new("machine presence active", "<name> [--for DUR] [--reason TEXT]", "temporarily report the user as active"),
            Command::new("machine presence allow-runs", "<name> [--for DUR]", "temporarily allow runs while the user is active"),
            Command::new("machine presence auto", "<name> [--client-only]", "clear the allow-runs override or this client's active state"),
            Command::new("machine sleep", "<name> [--delay DUR]", "schedule sleep"),
            Command::new("machine restart", "<name> [--delay DUR] [--yes]", "schedule a restart (JSON requires --yes)"),
            Command::new("machine shutdown", "<name> [--delay DUR] [--yes]", "schedule a shutdown (JSON requires --yes)"),
            Command::new("machine cancel", "<name>", "cancel a pending power action"),
        ],
    },
    Area {
        title: "Work",
        commands: &[
            Command::new("run resolve", "[--platform PLATFORM] [--cwd PATH]", "preview placement for a request from stdin"),
            Command::new("run remote", "[--platform PLATFORM] [--cwd PATH]", "execute a request from stdin on a remote machine"),
            Command::new("run targets", "", "list declared run targets"),
            Command::new("run log", "<ref>", "fetch raw log bytes using a log reference (no JSON)"),
            Command::new("run output", "<ref> <path> <dest>", "verify and copy a collected output"),
            Command::new("run status", "", "show run leases and operator holds"),
            Command::new("run return", "<id>", "return a machine lease without checking its hold"),
            Command::new("container status", "", "show container leases and their endings"),
            Command::new("container release", "[--release-undetermined] <id>", "tear down an ended stack and return its lease; --release-undetermined also returns one whose owner is undetermined (volumes kept; a consumer on an older Barge can renew unseen, so check nothing uses the project first)"),
            Command::new("service start", "<name> [options] -- ARGV...", "start a leased service on a machine").forms(&[
                "<name> [--name NAME] [--port NAME=PORT]... [--ttl DUR] [--request FILE] [--image PROFILE] [--cwd PATH] [--forward [--renew] [--no-names]] -- ARGV...",
            ]),
            Command::new("service list", "<name>", "list live services"),
            Command::new("service status", "<name> <id>", "show a service's lifecycle, lease and ports"),
            Command::new("service renew", "<name> <id> [--ttl DUR]", "reset a service's lease"),
            Command::new("service stop", "<name> <id>", "stop a service and wait for cleanup"),
            Command::new("service logs", "<name> <id> [--follow]", "read a service log tail or follow live output"),
        ],
    },
    Area {
        title: "Network",
        commands: &[
            Command::new("gateway install", "[--dry-run] [options]", "install the local gateway and resolver setup").forms(&[
                "[--dry-run] [--high-ports] [--ca-root DIR] [--suffix DOMAIN]...",
            ]),
            Command::new("gateway uninstall", "[--dry-run]", "remove the gateway's system setup"),
            Command::new("gateway start", "[--replace] [--high-ports]", "start the gateway in the foreground (no JSON)"),
            Command::new("gateway stop", "", "stop the running gateway"),
            Command::new("gateway status", "", "show gateway listeners and route count"),
            Command::new("gateway routes", "", "list gateway routes"),
            Command::new("gateway import", "FILE [--dry-run]", "import routes from an Effigy hosts file"),
            Command::new("gateway add", "<name> <host:port|-> <tool> <token> [options]", "add a gateway route").forms(&[
                "<name> <host:port|-> <tool> <token> [--tls] [--tcp <ip:port> <host:port>] [--checkout PATH] [--lease DUR]",
            ]),
            Command::new("gateway remove", "<name> <tool> <token>", "remove a gateway route"),
            Command::new("service forward", "<name> <id> [options]", "forward a service port to local loopback").forms(&[
                "<name> <id> [--port NAME] [--local 127.0.0.1:PORT] [--renew] [--no-names]",
            ]),
        ],
    },
];

/// Old paths still dispatch through the canonical command. Presence release
/// used a caller-scoped operation, so keep the same scope on that alias.
type Alias = (&'static str, &'static str, &'static [&'static str]);

const ALIASES: &[Alias] = &[
    ("volume register", "volume add", &[]),
    ("area declare", "area add", &[]),
    ("gateway serve", "gateway start", &[]),
    ("gateway down", "gateway stop", &[]),
    ("gateway register", "gateway add", &[]),
    ("gateway unregister", "gateway remove", &[]),
    ("container return", "container release", &[]),
    ("machine presence hold", "machine presence active", &[]),
    ("machine presence allow", "machine presence allow-runs", &[]),
    (
        "machine presence release",
        "machine presence auto",
        &["--client-only"],
    ),
];

fn commands() -> impl Iterator<Item = &'static Command> {
    AREAS.iter().flat_map(|area| area.commands)
}

fn matches_path(words: &[impl AsRef<str>], path: &str) -> bool {
    let mut words = words.iter();
    path.split(' ')
        .all(|part| words.next().is_some_and(|word| word.as_ref() == part))
}

fn alias(words: &[impl AsRef<str>]) -> Option<Alias> {
    ALIASES
        .iter()
        .copied()
        .find(|(old, _, _)| matches_path(words, old))
}

pub(crate) fn canonical_arguments(arguments: &[String]) -> Option<Vec<String>> {
    let (old, new, extra) = alias(arguments)?;
    Some(
        new.split(' ')
            .chain(extra.iter().copied())
            .chain(
                arguments[old.split(' ').count()..]
                    .iter()
                    .map(String::as_str),
            )
            .map(str::to_owned)
            .collect(),
    )
}

pub(crate) fn known_command(arguments: &[impl AsRef<str>]) -> bool {
    commands().any(|command| matches_path(arguments, command.path))
}

pub(crate) fn usage_text() -> String {
    let mut help = String::from(
        "barge manages developer storage, machines, work and networking.\n\n\
         usage: barge [--json] <command>\n\n\
         --json       print a machine-readable document\n\
         --version    show the installed version\n\
         -h, --help   show help for a command\n\
         help [area]  show all commands or one area\n\n\
         Durations use s, m or h (30s, 10m, 2h). Bare integers mean seconds.\n\
         Sizes use bytes, KiB, MiB, GiB or TiB.\n",
    );
    for area in AREAS {
        help.push_str(&format!("\n{}\n", area.title));
        append_entries(&mut help, area.commands.iter());
    }
    help
}

pub(crate) fn help_for(arguments: &[String]) -> String {
    let words = command_words(arguments);
    let words = words.strip_prefix(&["help"]).unwrap_or(&words);
    if let [title] = words {
        if let Some(area) = AREAS
            .iter()
            .find(|area| area.title.eq_ignore_ascii_case(title))
        {
            let mut help = format!(
                "usage: barge help {}\n\n{}\n",
                title.to_ascii_lowercase(),
                area.title
            );
            append_entries(&mut help, area.commands.iter());
            return help;
        }
    }

    if let Some((_, path, _)) = alias(words) {
        if let Some(command) = commands().find(|command| command.path == path) {
            return leaf_help(command);
        }
    }
    if let Some(command) = commands()
        .filter(|command| matches_path(words, command.path))
        .max_by_key(|command| command.path.len())
    {
        return leaf_help(command);
    }

    for length in (1..=words.len()).rev() {
        let group = words[..length].join(" ");
        let prefix = format!("{group} ");
        let mut entries = commands()
            .filter(|command| command.path.starts_with(&prefix))
            .peekable();
        if entries.peek().is_some() {
            let mut help = format!("usage: barge {group} <command>\n\n");
            append_entries(&mut help, entries);
            return help;
        }
    }
    usage_text()
}

fn leaf_help(command: &Command) -> String {
    let mut help = String::new();
    let forms = if command.forms.is_empty() {
        std::slice::from_ref(&command.args)
    } else {
        command.forms
    };
    for args in forms {
        help.push_str(&format!("usage: barge {}\n", command.synopsis(args)));
    }
    help.push('\n');
    append_entries(&mut help, std::iter::once(command));
    help
}

fn append_entries<'a>(help: &mut String, entries: impl Iterator<Item = &'a Command>) {
    let entries: Vec<_> = entries
        .map(|command| (command.synopsis(command.args), command.description))
        .collect();
    let width = entries
        .iter()
        .map(|(line, _)| line.len())
        .max()
        .unwrap_or(0);
    for (line, description) in entries {
        help.push_str(&format!("  {line:width$}  {description}\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_dispatch_entry_has_its_own_help() {
        let mut paths = std::collections::HashSet::new();
        for command in commands() {
            assert!(
                paths.insert(command.path),
                "duplicate path {}",
                command.path
            );
            let args: Vec<_> = command.path.split(' ').map(str::to_owned).collect();
            assert!(known_command(&args), "{}", command.path);
            let help = help_for(&args);
            assert!(help.starts_with(&format!("usage: barge {}", command.path)));
            assert!(!command.description.is_empty());
            assert_eq!(help.matches(command.description).count(), 1, "{help}");
        }
    }

    #[test]
    fn aliases_get_canonical_help_without_appearing_in_the_index() {
        let index = usage_text();
        for (old, new, _) in ALIASES {
            let args: Vec<_> = old.split(' ').map(str::to_owned).collect();
            assert!(
                !index.lines().any(|line| {
                    let words: Vec<_> = line.split_whitespace().collect();
                    matches_path(&words, old)
                }),
                "{old}"
            );
            assert!(known_command(&canonical_arguments(&args).unwrap()), "{old}");
            assert!(help_for(&args).starts_with(&format!("usage: barge {new}")));
        }
    }
}
