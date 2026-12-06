//! macOS launchd bind broker. Barge and other hosts use the same job and protocol.

/// Machine-wide launchd label.
pub const LABEL: &str = "dev.barge.gateway.bind-broker";
/// Root-owned socket supplied by launchd.
pub const SOCKET_PATH: &str = "/private/var/run/dev.barge.gateway.bind-broker.sock";
/// Installed launchd definition.
pub const PLIST_PATH: &str = "/Library/LaunchDaemons/dev.barge.gateway.bind-broker.plist";
/// Internal broker argument understood by the hosting executable.
pub const ENTRY: &str = "__gateway-bind-broker";

#[cfg(any(target_os = "macos", test))]
mod protocol {
    use std::io::{self, Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use crate::listener_handoff as rights;

    // Bind is fixed to the two conventional listeners. Alias management uses
    // its own versioned operation, leaving existing bind clients compatible.
    const BIND: &[u8; 4] = b"BGB1";
    const LOOPBACK: &[u8; 4] = b"BGL1";
    const ACK: u8 = b'1';
    const UNCHANGED: u8 = b'0';
    const TRACKED_ADD: u8 = 3;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Loopback {
        Add,
        Remove,
    }

    fn check_alias(ip: Ipv4Addr) -> io::Result<()> {
        if ip.is_loopback() && ip != Ipv4Addr::LOCALHOST && ip != Ipv4Addr::new(127, 0, 0, 0) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "bind broker only changes IPv4 loopback aliases",
            ))
        }
    }
    const DEADLINE: Duration = Duration::from_secs(3);

    pub(super) fn addresses() -> [SocketAddr; 2] {
        [
            (Ipv4Addr::LOCALHOST, 80).into(),
            (Ipv4Addr::LOCALHOST, 443).into(),
        ]
    }

    fn bounded(stream: &UnixStream) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        {
            let enabled: libc::c_int = 1;
            // SAFETY: the open stream and initialized option live for this synchronous call.
            if unsafe {
                libc::setsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&enabled as *const libc::c_int).cast(),
                    std::mem::size_of_val(&enabled) as libc::socklen_t,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        stream.set_read_timeout(Some(DEADLINE))?;
        stream.set_write_timeout(Some(DEADLINE))
    }

    pub(super) fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
        #[cfg(target_os = "macos")]
        return Ok(nix::unistd::getpeereid(stream)?.0.as_raw());
        #[cfg(target_os = "linux")]
        return Ok(nix::sys::socket::getsockopt(
            stream,
            nix::sys::socket::sockopt::PeerCredentials,
        )?
        .uid());
    }

    pub(super) fn serve(
        mut stream: UnixStream,
        operator: u32,
        bind: impl Fn(SocketAddr) -> io::Result<TcpListener>,
        alias: impl Fn(Loopback, Ipv4Addr) -> io::Result<bool>,
    ) -> io::Result<()> {
        if peer_uid(&stream)? != operator {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "foreign bind broker peer",
            ));
        }
        bounded(&stream)?;
        let mut request = [0; BIND.len()];
        stream.read_exact(&mut request)?;
        if &request == LOOPBACK {
            let mut payload = [0; 5];
            stream.read_exact(&mut payload)?;
            let [action, a, b, c, d] = payload;
            let tracked = action == TRACKED_ADD;
            let action = match action {
                1 | TRACKED_ADD => Loopback::Add,
                2 => Loopback::Remove,
                _ => return Err(rights::invalid("unknown bind broker alias operation")),
            };
            let ip = Ipv4Addr::new(a, b, c, d);
            check_alias(ip)?;
            let changed = alias(action, ip)?;
            return stream.write_all(&[if tracked && !changed { UNCHANGED } else { ACK }]);
        }
        if &request != BIND {
            return Err(rights::invalid("unknown bind broker protocol"));
        }
        let [http, https] = addresses();
        let http = bind(http)?;
        let https = bind(https)?;
        rights::send(stream.as_raw_fd(), &[http.as_raw_fd(), https.as_raw_fd()])?;
        let mut ack = [0];
        stream.read_exact(&mut ack)?;
        if ack != [rights::ADOPTED] {
            return Err(rights::invalid("broker bind was not acknowledged"));
        }
        Ok(())
    }

    pub(super) fn request(
        mut stream: UnixStream,
        addresses: [SocketAddr; 2],
    ) -> io::Result<[TcpListener; 2]> {
        bounded(&stream)?;
        stream.write_all(BIND)?;
        let [http, https] = rights::receive(stream.as_raw_fd())?;
        let listeners = [
            rights::tcp(http, addresses[0])?,
            rights::tcp(https, addresses[1])?,
        ];
        if listeners[0].local_addr()? == listeners[1].local_addr()? {
            return Err(rights::invalid("broker returned duplicate listener"));
        }
        stream.write_all(&[rights::ADOPTED])?;
        Ok(listeners)
    }

    pub(super) fn request_alias(
        stream: UnixStream,
        action: Loopback,
        ip: Ipv4Addr,
    ) -> io::Result<()> {
        let action = match action {
            Loopback::Add => 1,
            Loopback::Remove => 2,
        };
        match exchange_alias(stream, action, ip)? {
            ACK => Ok(()),
            _ => Err(rights::invalid("invalid bind broker alias reply")),
        }
    }

    // A true reply proves this request created the alias. Older brokers
    // close on the new operation. A lost reply can look the same, so even
    // after retrying the idempotent legacy add we have no creation proof.
    pub(super) fn ensure_alias(
        mut connect: impl FnMut() -> io::Result<UnixStream>,
        ip: Ipv4Addr,
    ) -> io::Result<bool> {
        match exchange_alias(connect()?, TRACKED_ADD, ip) {
            Ok(ACK) => Ok(true),
            Ok(UNCHANGED) => Ok(false),
            Ok(_) => Err(rights::invalid("invalid bind broker alias reply")),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                request_alias(connect()?, Loopback::Add, ip)?;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn exchange_alias(mut stream: UnixStream, action: u8, ip: Ipv4Addr) -> io::Result<u8> {
        check_alias(ip)?;
        bounded(&stream)?;
        let [a, b, c, d] = ip.octets();
        stream.write_all(LOOPBACK)?;
        stream.write_all(&[action, a, b, c, d])?;
        let mut response = [0];
        stream.read_exact(&mut response)?;
        Ok(response[0])
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn passes_listening_descriptors_over_socketpair() {
            let (client, broker) = UnixStream::pair().unwrap();
            let local = (Ipv4Addr::LOCALHOST, 0).into();
            std::thread::scope(|scope| {
                let donor = scope.spawn(|| {
                    serve(
                        broker,
                        crate::private_state::uid(),
                        |_| TcpListener::bind(local),
                        |_, _| panic!("a bind must not configure an alias"),
                    )
                });
                let [http, https] = request(client, [local; 2]).unwrap();
                donor.join().unwrap().unwrap();
                for listener in [http, https] {
                    listener.set_nonblocking(false).unwrap();
                    let _client =
                        std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                    listener.accept().unwrap();
                }
            });
        }

        #[test]
        fn configures_only_authenticated_loopback_aliases() {
            let ip = Ipv4Addr::new(127, 1, 0, 83);
            for action in [Loopback::Add, Loopback::Remove] {
                let (client, broker) = UnixStream::pair().unwrap();
                std::thread::scope(|scope| {
                    let server = scope.spawn(|| {
                        serve(
                            broker,
                            crate::private_state::uid(),
                            |_| panic!("alias requests never bind"),
                            |actual, addr| {
                                assert_eq!((actual, addr), (action, ip));
                                Ok(false)
                            },
                        )
                    });
                    request_alias(client, action, ip).unwrap();
                    server.join().unwrap().unwrap();
                });
            }
            for (operator, octets) in [
                (crate::private_state::uid() ^ 1, ip.octets()),
                (crate::private_state::uid(), [192, 0, 2, 1]),
                (crate::private_state::uid(), Ipv4Addr::LOCALHOST.octets()),
            ] {
                let (mut client, broker) = UnixStream::pair().unwrap();
                client.write_all(LOOPBACK).unwrap();
                let [a, b, c, d] = octets;
                client.write_all(&[2, a, b, c, d]).unwrap();
                let result = serve(
                    broker,
                    operator,
                    |_| panic!("refused requests never bind"),
                    |_, _| panic!("refused requests never change the interface"),
                );
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
            }
        }

        #[test]
        fn tracked_add_distinguishes_creation_from_an_existing_alias() {
            let ip = Ipv4Addr::new(127, 1, 0, 83);
            for created in [false, true] {
                let (client, broker) = UnixStream::pair().unwrap();
                std::thread::scope(|scope| {
                    let server = scope.spawn(|| {
                        serve(
                            broker,
                            crate::private_state::uid(),
                            |_| panic!("alias requests never bind"),
                            |action, addr| {
                                assert_eq!((action, addr), (Loopback::Add, ip));
                                Ok(created)
                            },
                        )
                    });
                    let mut client = Some(client);
                    assert_eq!(
                        ensure_alias(|| Ok(client.take().unwrap()), ip).unwrap(),
                        created
                    );
                    server.join().unwrap().unwrap();
                });
            }
        }

        #[test]
        fn fallback_after_a_closed_tracked_request_does_not_claim_creation() {
            let ip = Ipv4Addr::new(127, 1, 0, 83);
            let (first, mut closed) = UnixStream::pair().unwrap();
            let (second, mut legacy) = UnixStream::pair().unwrap();
            std::thread::scope(|scope| {
                let server = scope.spawn(|| {
                    let mut frame = [0; 9];
                    closed.read_exact(&mut frame).unwrap();
                    assert_eq!(&frame[..5], b"BGL1\x03");
                    drop(closed);
                    legacy.read_exact(&mut frame).unwrap();
                    assert_eq!(&frame[..5], b"BGL1\x01");
                    assert_eq!(frame[5..], ip.octets());
                    legacy.write_all(&[ACK]).unwrap();
                });
                let mut clients = [first, second].into_iter();
                assert!(!ensure_alias(|| Ok(clients.next().unwrap()), ip).unwrap());
                server.join().unwrap();
            });
        }

        #[test]
        fn refuses_foreign_uid_and_unknown_protocol_before_binding() {
            for operator in [crate::private_state::uid() ^ 1, crate::private_state::uid()] {
                let (mut client, broker) = UnixStream::pair().unwrap();
                client.write_all(b"BGB0").unwrap();
                let error = serve(
                    broker,
                    operator,
                    |_| panic!("refused requests must never bind"),
                    |_, _| panic!("refused requests must never configure aliases"),
                )
                .unwrap_err();
                if operator == crate::private_state::uid() {
                    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                } else {
                    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                }
            }
        }
    }
}

/// Which activated socket the broker accepts from launchd.
///
/// `getsockname` on the launchd socket does not always name [SOCKET_PATH].
/// It may say `/var/run/...` (`/var` links to `/private/var`), carry NUL
/// padding, or, when launchd activates on demand, keep its pre-rename staging
/// path `/var/run/com.apple.launchd.<token>/broker`. The staging path is
/// accepted only when that directory is root-owned and private and the socket
/// at [SOCKET_PATH] is root-owned and not world-accessible.
#[cfg(any(target_os = "macos", test))]
mod activation {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Kind {
        Directory,
        Socket,
        Other,
    }

    #[derive(Clone, Copy, Debug)]
    pub(super) struct Node {
        pub kind: Kind,
        pub uid: u32,
        pub gid: u32,
        pub mode: u32,
    }

    /// Filesystem facts the check reads, so tests run without root.
    pub(super) trait Namespace {
        /// Metadata without following a final symlink.
        fn node(&self, path: &Path) -> Option<Node>;
        fn canonical(&self, path: &Path) -> Option<PathBuf>;
    }

    const RUN: &str = "/private/var/run";

    /// Root-owned and not writable outside a root system group. macOS ships
    /// `/private/var/run` as root:daemon 0775.
    fn run_dir_trusted(node: Node) -> bool {
        node.kind == Kind::Directory
            && node.uid == 0
            && node.mode & 0o002 == 0
            && (node.mode & 0o020 == 0 || matches!(node.gid, 0 | 1))
    }

    fn trim_nul(raw: &[u8]) -> &Path {
        let end = raw.iter().position(|byte| *byte == 0).unwrap_or(raw.len());
        Path::new(OsStr::from_bytes(&raw[..end]))
    }

    pub(super) fn accepted(raw: &[u8], expected: &Path, ns: &impl Namespace) -> bool {
        let path = trim_nul(raw);
        let canonical = |path: &Path| ns.canonical(path).unwrap_or_else(|| path.to_path_buf());
        canonical(path) == canonical(expected) || staged(path, expected, ns)
    }

    fn staged(path: &Path, expected: &Path, ns: &impl Namespace) -> bool {
        if path.file_name() != Some(OsStr::new("broker")) {
            return false;
        }
        let Some(staging) = path.parent() else {
            return false;
        };
        let token = staging
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(|name| name.strip_prefix("com.apple.launchd."));
        if !token.is_some_and(|token| !token.is_empty()) {
            return false;
        }
        let run = Path::new(RUN);
        if staging
            .parent()
            .and_then(|parent| ns.canonical(parent))
            .as_deref()
            != Some(run)
            || !ns.node(run).is_some_and(run_dir_trusted)
        {
            return false;
        }
        let private_dir = ns.node(staging).is_some_and(|dir| {
            dir.kind == Kind::Directory && dir.uid == 0 && dir.mode & 0o077 == 0
        });
        let trusted_socket = ns.node(expected).is_some_and(|socket| {
            socket.kind == Kind::Socket && socket.uid == 0 && socket.mode & 0o007 == 0
        });
        private_dir && trusted_socket
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::collections::HashMap;

        const EXPECTED: &str = "/private/var/run/dev.barge.gateway.bind-broker.sock";
        const STAGED: &str = "/var/run/com.apple.launchd.AbC123/broker";

        #[derive(Default)]
        struct Fake {
            nodes: HashMap<PathBuf, Node>,
            links: HashMap<PathBuf, PathBuf>,
        }

        impl Fake {
            fn macos() -> Self {
                let mut fake = Self::default();
                fake.links.insert("/var/run".into(), RUN.into());
                fake.links.insert(
                    "/var/run/dev.barge.gateway.bind-broker.sock".into(),
                    EXPECTED.into(),
                );
                fake.set(RUN, Kind::Directory, 0, 1, 0o40775);
                fake.set(
                    "/var/run/com.apple.launchd.AbC123",
                    Kind::Directory,
                    0,
                    0,
                    0o40700,
                );
                fake.set(EXPECTED, Kind::Socket, 0, 20, 0o140660);
                fake
            }

            fn set(&mut self, path: &str, kind: Kind, uid: u32, gid: u32, mode: u32) {
                let node = Node {
                    kind,
                    uid,
                    gid,
                    mode,
                };
                self.nodes.insert(path.into(), node);
            }
        }

        impl Namespace for Fake {
            fn node(&self, path: &Path) -> Option<Node> {
                self.nodes.get(path).copied()
            }
            fn canonical(&self, path: &Path) -> Option<PathBuf> {
                self.links
                    .get(path)
                    .cloned()
                    .or_else(|| self.nodes.contains_key(path).then(|| path.to_path_buf()))
            }
        }

        fn accepts(raw: &str, fake: &Fake) -> bool {
            accepted(raw.as_bytes(), Path::new(EXPECTED), fake)
        }

        #[test]
        fn accepts_the_pinned_path_its_var_alias_and_nul_padding() {
            let fake = Fake::macos();
            assert!(accepts(EXPECTED, &fake));
            assert!(accepts(
                "/var/run/dev.barge.gateway.bind-broker.sock",
                &fake
            ));
            assert!(accepts(&format!("{EXPECTED}\0\0\0"), &fake));
            assert!(!accepts("/private/var/run/other.sock", &fake));
        }

        #[test]
        fn accepts_launchd_staging_only_when_every_owner_checks_out() {
            assert!(accepts(STAGED, &Fake::macos()));
            assert!(accepts(&format!("{STAGED}\0"), &Fake::macos()));

            let mut open_dir = Fake::macos();
            open_dir.set(
                "/var/run/com.apple.launchd.AbC123",
                Kind::Directory,
                0,
                0,
                0o40755,
            );
            assert!(!accepts(STAGED, &open_dir));

            let mut user_dir = Fake::macos();
            user_dir.set(
                "/var/run/com.apple.launchd.AbC123",
                Kind::Directory,
                501,
                0,
                0o40700,
            );
            assert!(!accepts(STAGED, &user_dir));

            let mut user_socket = Fake::macos();
            user_socket.set(EXPECTED, Kind::Socket, 501, 20, 0o140660);
            assert!(!accepts(STAGED, &user_socket));

            let mut world_socket = Fake::macos();
            world_socket.set(EXPECTED, Kind::Socket, 0, 20, 0o140666);
            assert!(!accepts(STAGED, &world_socket));

            let mut not_socket = Fake::macos();
            not_socket.set(EXPECTED, Kind::Other, 0, 20, 0o100600);
            assert!(!accepts(STAGED, &not_socket));

            let mut writable_run = Fake::macos();
            writable_run.set(RUN, Kind::Directory, 0, 20, 0o40775);
            assert!(!accepts(STAGED, &writable_run));
        }

        #[test]
        fn refuses_staging_shapes_outside_launchd_run() {
            let fake = Fake::macos();
            assert!(!accepts("/var/run/com.apple.launchd.AbC123/other", &fake));
            assert!(!accepts("/var/run/com.apple.launchd./broker", &fake));
            assert!(!accepts("/var/run/elsewhere.AbC123/broker", &fake));
            assert!(!accepts("/tmp/com.apple.launchd.AbC123/broker", &fake));
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_char;
    use std::io;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::time::Duration;

    use super::{activation, protocol, protocol::Loopback, ENTRY, LABEL, SOCKET_PATH};
    use crate::listener_handoff::invalid;
    use crate::private_state::uid;

    /// Generate the shared launchd definition. The executable must be installed
    /// in a root-owned location that the operator cannot modify.
    pub fn launch_daemon(executable: &Path, operator: u32, group: u32) -> io::Result<String> {
        if operator == 0 {
            return Err(invalid("bind broker requires a non-root operator"));
        }
        let executable = crate::setup::plist_path(executable)?;
        Ok(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- {} -->\n\
            <plist version=\"1.0\"><dict><key>Label</key><string>{LABEL}</string>\n\
            <key>ProgramArguments</key><array><string>{executable}</string><string>gateway</string><string>{ENTRY}</string><string>{operator}</string></array>\n\
            <key>Sockets</key><dict><key>broker</key><dict><key>SockPathName</key><string>{SOCKET_PATH}</string>\n\
            <key>SockPathOwner</key><integer>0</integer><key>SockPathGroup</key><integer>{group}</integer>\n\
            <key>SockPathMode</key><integer>432</integer><key>SockType</key><string>stream</string>\n\
            </dict></dict></dict></plist>\n",
            crate::setup::MANAGED
        ))
    }

    /// The live filesystem behind [activation::Namespace].
    struct Disk;

    impl activation::Namespace for Disk {
        fn node(&self, path: &Path) -> Option<activation::Node> {
            let meta = std::fs::symlink_metadata(path).ok()?;
            let file_type = meta.file_type();
            let kind = if file_type.is_dir() {
                activation::Kind::Directory
            } else if file_type.is_socket() {
                activation::Kind::Socket
            } else {
                activation::Kind::Other
            };
            Some(activation::Node {
                kind,
                uid: meta.uid(),
                gid: meta.gid(),
                mode: meta.mode(),
            })
        }

        fn canonical(&self, path: &Path) -> Option<std::path::PathBuf> {
            std::fs::canonicalize(path).ok()
        }
    }

    /// Run the privileged broker as a root launchd job for the selected UID.
    pub fn serve_launchd(operator: u32) -> io::Result<()> {
        if uid() != 0 || operator == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "bind broker requires root and a non-root operator",
            ));
        }
        let listener = UnixListener::from(activate()?);
        // Accepted streams inherit the listener's flags; the protocol reads
        // with blocking timeouts.
        listener.set_nonblocking(false)?;
        let address = listener.local_addr()?;
        use std::os::unix::ffi::OsStrExt;
        let actual = address
            .as_pathname()
            .map(|path| path.as_os_str().as_bytes());
        if !actual.is_some_and(|raw| activation::accepted(raw, Path::new(SOCKET_PATH), &Disk)) {
            let message = format!("unexpected launchd broker socket {address:?}");
            eprintln!("barge bind broker: {message}");
            return Err(invalid(message));
        }
        let mut delay = Duration::from_millis(100);
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    delay = Duration::from_millis(100);
                    if let Err(error) = protocol::serve(
                        stream,
                        operator,
                        std::net::TcpListener::bind,
                        apply_loopback,
                    ) {
                        tracing::debug!(%error, "bind broker request declined");
                    }
                }
                Err(error) => {
                    if delay == Duration::from_millis(100) {
                        tracing::warn!(%error, "bind broker accept failed");
                    }
                    std::thread::sleep(delay);
                    delay = (delay * 2).min(Duration::from_secs(5));
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn request(
        http: SocketAddr,
        https: SocketAddr,
    ) -> io::Result<(tokio::net::TcpListener, tokio::net::TcpListener)> {
        let addresses = [http, https];
        if addresses != protocol::addresses() {
            return Err(invalid(
                "the macOS broker binds only 127.0.0.1:80 and 127.0.0.1:443",
            ));
        }
        let [http, https] =
            tokio::task::spawn_blocking(move || protocol::request(connect()?, addresses))
                .await
                .map_err(io::Error::other)??;
        Ok((
            tokio::net::TcpListener::from_std(http)?,
            tokio::net::TcpListener::from_std(https)?,
        ))
    }

    fn connect() -> io::Result<UnixStream> {
        let parent = std::fs::symlink_metadata("/private/var/run")?;
        let socket = std::fs::symlink_metadata(SOCKET_PATH)?;
        if !parent.is_dir()
            || parent.uid() != 0
            || parent.mode() & 0o002 != 0
            || (parent.mode() & 0o020 != 0 && !matches!(parent.gid(), 0 | 1))
            || !socket.file_type().is_socket()
            || socket.uid() != 0
            || socket.mode() & 0o007 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "untrusted bind broker socket",
            ));
        }
        let stream = UnixStream::connect(SOCKET_PATH)?;
        if protocol::peer_uid(&stream)? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "bind broker peer is not root",
            ));
        }
        Ok(stream)
    }

    /// Ensure an IPv4 alias is present on `lo0` through the installed broker.
    pub fn ensure_loopback_alias(ip: Ipv4Addr) -> io::Result<()> {
        protocol::request_alias(connect()?, Loopback::Add, ip)
    }

    /// Ensure the alias and report whether its creation was confirmed.
    pub(crate) fn ensure_tracked_loopback_alias(ip: Ipv4Addr) -> io::Result<bool> {
        protocol::ensure_alias(connect, ip)
    }

    /// Remove an IPv4 alias from `lo0` through the installed broker.
    pub fn remove_loopback_alias(ip: Ipv4Addr) -> io::Result<()> {
        protocol::request_alias(connect()?, Loopback::Remove, ip)
    }

    fn apply_loopback(action: Loopback, ip: Ipv4Addr) -> io::Result<bool> {
        let configured = ifconfig(&["lo0"])?;
        let present = String::from_utf8_lossy(&configured).lines().any(|line| {
            let mut fields = line.split_whitespace();
            fields.next() == Some("inet")
                && fields.next().and_then(|field| field.parse().ok()) == Some(ip)
        });
        let ip = ip.to_string();
        match action {
            Loopback::Add if !present => {
                ifconfig(&["lo0", "alias", &ip, "netmask", "255.255.255.255"])?;
            }
            Loopback::Remove if present => {
                ifconfig(&["lo0", "-alias", &ip])?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn ifconfig(args: &[&str]) -> io::Result<Vec<u8>> {
        let output = std::process::Command::new("/sbin/ifconfig")
            .args(args)
            .output()?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(io::Error::other(format!(
                "ifconfig {} exited with {}: {}",
                args.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )))
        }
    }

    #[cfg(test)]
    #[test]
    fn launch_daemon_calls_the_gateway_broker_subcommand() {
        let plist = launch_daemon(Path::new("/opt/bin/barge"), 501, 20).unwrap();
        assert!(plist.contains(&format!(
            "<string>/opt/bin/barge</string><string>gateway</string><string>{ENTRY}</string><string>501</string>"
        )));
    }

    extern "C" {
        fn launch_activate_socket(
            name: *const c_char,
            fds: *mut *mut libc::c_int,
            count: *mut usize,
        ) -> libc::c_int;
    }

    fn activate() -> io::Result<OwnedFd> {
        let mut fds = std::ptr::null_mut();
        let mut count = 0;
        // SAFETY: The C string is static and both output pointers are valid
        // writable slots. launchd transfers the malloc array and each FD.
        let status = unsafe { launch_activate_socket(c"broker".as_ptr(), &mut fds, &mut count) };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
        if fds.is_null() {
            return Err(invalid("launchd supplied no broker socket"));
        }
        // SAFETY: On success launchd supplies count initialized descriptors
        // in a malloc array. Adopt them before freeing the array.
        let owned = unsafe {
            let owned: Vec<_> = std::slice::from_raw_parts(fds, count)
                .iter()
                .map(|&fd| OwnedFd::from_raw_fd(fd))
                .collect();
            libc::free(fds.cast());
            owned
        };
        let [fd]: [OwnedFd; 1] = owned
            .try_into()
            .map_err(|_| invalid("launchd must supply one broker socket"))?;
        Ok(fd)
    }
}

#[cfg(target_os = "macos")]
pub use macos::{ensure_loopback_alias, launch_daemon, remove_loopback_alias, serve_launchd};
#[cfg(target_os = "macos")]
pub(crate) use macos::{ensure_tracked_loopback_alias, request};
