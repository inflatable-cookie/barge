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

    use super::{protocol, protocol::Loopback, ENTRY, LABEL, SOCKET_PATH};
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

    /// Run the privileged broker as a root launchd job for the selected UID.
    pub fn serve_launchd(operator: u32) -> io::Result<()> {
        if uid() != 0 || operator == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "bind broker requires root and a non-root operator",
            ));
        }
        let listener = UnixListener::from(activate()?);
        let address = listener.local_addr()?;
        // Darwin can include a trailing NUL in the returned sockaddr path.
        use std::os::unix::ffi::OsStrExt;
        let expected = SOCKET_PATH.as_bytes();
        let actual = address
            .as_pathname()
            .map(|path| path.as_os_str().as_bytes());
        if !actual.is_some_and(|path| path.strip_suffix(&[0]).unwrap_or(path) == expected) {
            return Err(invalid(format!(
                "unexpected launchd broker socket {address:?}"
            )));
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
