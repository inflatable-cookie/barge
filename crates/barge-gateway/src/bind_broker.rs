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

    // The protocol has one fixed operation. The address and order are part of
    // version 1, so a compromised client cannot select arbitrary root binds.
    const BIND: &[u8; 4] = b"BGB1";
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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn passes_listening_descriptors_over_socketpair() {
            let (client, broker) = UnixStream::pair().unwrap();
            let local = (Ipv4Addr::LOCALHOST, 0).into();
            std::thread::scope(|scope| {
                let donor = scope.spawn(|| {
                    serve(broker, crate::private_state::uid(), |_| {
                        TcpListener::bind(local)
                    })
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
        fn refuses_foreign_uid_and_unknown_protocol_before_binding() {
            for operator in [crate::private_state::uid() ^ 1, crate::private_state::uid()] {
                let (mut client, broker) = UnixStream::pair().unwrap();
                client.write_all(b"BGB0").unwrap();
                let error = serve(broker, operator, |_| {
                    panic!("refused requests must never bind")
                })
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
    use std::net::SocketAddr;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::time::Duration;

    use super::{protocol, ENTRY, LABEL, SOCKET_PATH};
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
            <key>ProgramArguments</key><array><string>{executable}</string><string>{ENTRY}</string><string>{operator}</string></array>\n\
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
                    if let Err(error) = protocol::serve(stream, operator, |address| {
                        std::net::TcpListener::bind(address)
                    }) {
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
        let [http, https] = tokio::task::spawn_blocking(move || {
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
            protocol::request(stream, addresses)
        })
        .await
        .map_err(io::Error::other)??;
        Ok((
            tokio::net::TcpListener::from_std(http)?,
            tokio::net::TcpListener::from_std(https)?,
        ))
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
pub(crate) use macos::request;
#[cfg(target_os = "macos")]
pub use macos::{launch_daemon, serve_launchd};
