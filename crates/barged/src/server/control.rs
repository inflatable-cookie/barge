//! The local control socket: how someone on this machine approves a pairing
//! or toggles the allow-runs presence override.
//!
//! A loopback source address proves nothing, since run containers share the
//! host network and every local account can dial it. A Unix socket in a
//! directory only the daemon can write, with the peer's credentials checked,
//! does. It serves the pairing decision endpoints and presence allow/auto, and
//! nothing else.

use std::io::{self, Write};
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use barge_machine::{ControlSocketLocation, CONTROL_SOCKET_SCHEMA};

use super::{
    encode, failure, method_not_allowed, read_request_body, read_request_head, write_json_response,
    Daemon, Handled, PairRoute, Refusal, MAX_BODY, READ_TIMEOUT,
};
use crate::{Error, Result};

/// Which uids may use the socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Admission {
    daemon: u32,
    owner: Option<u32>,
}

impl Admission {
    fn current(owner: Option<u32>) -> Self {
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        let daemon = unsafe { libc::geteuid() };
        Self { daemon, owner }
    }

    fn admits(&self, uid: u32) -> bool {
        uid == self.daemon || self.owner == Some(uid)
    }
}

/// The `uid_map` that maps every uid to itself, as outside a user namespace.
const IDENTITY_UID_MAP: [&str; 3] = ["0", "0", "4294967295"];

/// A peer's uid arrives as this namespace numbers it, while `control.owner` is
/// looked up in the account database. Only where every uid maps to itself are
/// the two known to mean the same account.
fn check_owner_can_be_identified(uid_map: io::Result<String>) -> std::result::Result<(), String> {
    let map = uid_map.map_err(|error| format!("cannot read /proc/self/uid_map: {error}"))?;
    if map.split_whitespace().eq(IDENTITY_UID_MAP) {
        return Ok(());
    }
    Err("barged is in a user namespace, so a caller's uid cannot be matched to control.owner; turn off the unit's sandbox settings (docs/install-barged.md)".to_string())
}

#[cfg(target_os = "linux")]
fn own_uid_map() -> io::Result<String> {
    std::fs::read_to_string("/proc/self/uid_map")
}

/// Only Linux has user namespaces.
#[cfg(not(target_os = "linux"))]
fn own_uid_map() -> io::Result<String> {
    Ok(IDENTITY_UID_MAP.join(" "))
}

/// The bound control socket. Dropping it removes the file.
#[derive(Debug)]
pub(super) struct ControlSocket {
    listener: UnixListener,
    path: PathBuf,
    admission: Admission,
}

impl ControlSocket {
    /// Bind `path`, replacing a socket left by an earlier daemon. With an
    /// `owner`, the directory must already exist and deny other accounts: the
    /// operator makes it with the group the owner belongs to.
    pub(super) fn bind(path: &Path, owner: Option<u32>) -> Result<Self> {
        Self::bind_mapped(path, owner, own_uid_map())
    }

    fn bind_mapped(path: &Path, owner: Option<u32>, uid_map: io::Result<String>) -> Result<Self> {
        let refused = |what: String| {
            Error::new(format!(
                "cannot serve the control socket {}: {what}",
                path.display()
            ))
        };
        if owner.is_some() {
            check_owner_can_be_identified(uid_map).map_err(&refused)?;
            let parent = path.parent().unwrap_or_else(|| Path::new("/"));
            let mode = std::fs::metadata(parent)
                .map_err(|error| refused(format!("its directory: {error}")))?
                .permissions()
                .mode();
            if mode & 0o007 != 0 {
                return Err(refused(format!(
                    "{} is open to every account; make it mode 0750",
                    parent.display()
                )));
            }
        }
        remove_stale(path).map_err(|error| refused(error.to_string()))?;
        let listener = UnixListener::bind(path).map_err(|error| refused(error.to_string()))?;
        let socket = Self {
            listener,
            path: path.to_path_buf(),
            admission: Admission::current(owner),
        };
        let mode = if owner.is_some() { 0o660 } else { 0o600 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .and_then(|()| socket.listener.set_nonblocking(true))
            .map_err(|error| refused(error.to_string()))?;
        Ok(socket)
    }

    /// The next connection, if one is waiting.
    pub(super) fn accept(&self) -> io::Result<Option<UnixStream>> {
        match self.listener.accept() {
            Ok((stream, _)) => Ok(Some(stream)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path) {
            eprintln!(
                "barged: cannot remove the control socket {}: {error}",
                self.path.display()
            );
        }
    }
}

/// Remove a socket nothing is listening on. A live one belongs to another
/// daemon, and anything that is not a socket is not ours to delete.
fn remove_stale(path: &Path) -> io::Result<()> {
    let kind = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata.file_type(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !kind.is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "something other than a socket is there",
        ));
    }
    match UnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another barged is serving it",
        )),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
            std::fs::remove_file(path)
        }
        Err(error) => Err(error),
    }
}

/// The effective uid of the process at the other end.
#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the descriptor is open for the stream's lifetime, and
    // `credentials` is a writable `ucred` of the length passed.
    let read = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast::<libc::c_void>(),
            &mut length,
        )
    };
    if read != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(credentials.uid)
}

/// The effective uid of the process at the other end.
#[cfg(not(target_os = "linux"))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: the descriptor is open for the stream's lifetime, and both
    // pointers are to writable ids.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

impl Daemon {
    /// Tell a caller on this machine where the control socket is, whatever the
    /// config calls it. Others learn nothing about this filesystem.
    pub(super) fn control_location(
        &self,
        peer: Option<SocketAddr>,
    ) -> std::result::Result<(u16, String), Refusal> {
        if !peer.is_some_and(|peer| self.is_local_address(peer.ip())) {
            return Err((
                404,
                failure("not_found", "the control socket is for this machine only"),
            ));
        }
        let location = ControlSocketLocation {
            schema: CONTROL_SOCKET_SCHEMA.to_string(),
            socket: self.control.socket.clone(),
        };
        Ok((200, encode(&location)?))
    }

    /// Answer one control connection. The caller's uid is checked before
    /// anything it sent is read.
    pub(super) fn handle_control(&self, socket: &ControlSocket, mut stream: UnixStream) {
        if let Err(error) = stream
            .set_nonblocking(false)
            .and_then(|()| stream.set_read_timeout(Some(READ_TIMEOUT)))
            .and_then(|()| stream.set_write_timeout(Some(READ_TIMEOUT)))
        {
            eprintln!("barged: cannot read a control connection: {error}");
            return;
        }
        let (status, body) = self
            .answer_control(socket, &mut stream)
            .unwrap_or_else(|refusal| refusal);
        write_json_response(&mut stream, status, &body);
        let _ = stream.flush();
    }

    fn answer_control(
        &self,
        socket: &ControlSocket,
        stream: &mut UnixStream,
    ) -> std::result::Result<(u16, String), Refusal> {
        let uid = peer_uid(stream).map_err(|error| {
            (
                403,
                failure(
                    "not_authorized",
                    format!("cannot identify the caller: {error}"),
                ),
            )
        })?;
        if !socket.admission.admits(uid) {
            return Err((
                403,
                failure(
                    "not_authorized",
                    format!("uid {uid} is neither barged's account nor its configured owner"),
                ),
            ));
        }
        let head = read_request_head(stream)?;
        self.refuse_browser(&head.headers)?;
        let deadline = head.deadline;
        let request = read_request_body(stream, head, MAX_BODY, deadline)?;
        let path = request.url.split(['?', '#']).next().unwrap_or("");
        if path == "/v1/presence/allow" || path == "/v1/presence/auto" {
            return match (request.method.as_str(), path) {
                ("POST", "/v1/presence/allow") => self.presence_allow(&request.body),
                ("POST", "/v1/presence/auto") => self.presence_auto(&request.body),
                _ => Err(method_not_allowed(path.to_string(), &request.method)),
            };
        }
        let Some(route) = PairRoute::parse(path) else {
            return Err((
                404,
                failure(
                    "not_found",
                    format!("{path} is not served on the control socket"),
                ),
            ));
        };
        match self.pair_route(route, &request.method, path, &request.body)? {
            Handled::Json(status, body) => Ok((status, body)),
            _ => Err(method_not_allowed(path.to_string(), &request.method)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::Arc;

    use super::super::tests::{lan_config, FixedLookup, NoPower};
    use super::*;
    use crate::{PowerController, SystemClock};

    /// A socket file nothing answers on: bound and never listening. Dropping a
    /// listener instead races any child another test is spawning, which holds
    /// the descriptor until it execs.
    fn leave_stale_socket(path: &Path) {
        // SAFETY: an all-zero `sockaddr_un` is a valid value.
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = path.as_os_str().as_bytes();
        assert!(bytes.len() < address.sun_path.len());
        for (to, from) in address.sun_path.iter_mut().zip(bytes) {
            *to = *from as libc::c_char;
        }
        // SAFETY: `address` is live and of the length passed, and the
        // descriptor is closed only after it is bound.
        unsafe {
            let socket = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            assert!(socket >= 0);
            let bound = libc::bind(
                socket,
                (&raw const address).cast::<libc::sockaddr>(),
                std::mem::size_of_val(&address) as libc::socklen_t,
            );
            assert_eq!(bound, 0, "{}", io::Error::last_os_error());
            libc::close(socket);
        }
    }

    /// What the socket answers a real connection from this test's account,
    /// when the daemon is told it runs as `daemon` for `owner`.
    fn answer_to_this_account(daemon: Option<u32>, owner: Option<u32>) -> String {
        let temp = barge::testing::TempDir::new("ctl").unwrap();
        let alias = temp.short_alias().unwrap();
        let clock = Arc::new(SystemClock);
        let controller = PowerController::new(Arc::new(NoPower), clock.clone());
        let peers = Arc::new(FixedLookup(None));
        let served = Daemon::new(&lan_config(&temp), controller, peers, clock).unwrap();
        let path = alias.child("c.sock");
        let mut socket = ControlSocket::bind(&path, None).unwrap();
        socket.admission = Admission {
            daemon: daemon.unwrap_or(socket.admission.daemon),
            owner,
        };
        let mut client = UnixStream::connect(&path).unwrap();
        client
            .write_all(b"GET /v1/pair/pending HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        served.handle_control(&socket, socket.accept().unwrap().unwrap());
        let mut response = Vec::new();
        // A refusal closes with the request unread, which may reset the stream.
        let _ = client.read_to_end(&mut response);
        String::from_utf8(response).unwrap()
    }

    #[test]
    fn a_peer_is_judged_by_the_uid_the_kernel_reports() {
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        let other = me + 1;
        assert!(answer_to_this_account(None, None).starts_with("HTTP/1.1 200 "));
        assert!(answer_to_this_account(Some(other), Some(me)).starts_with("HTTP/1.1 200 "));
        for owner in [None, Some(other)] {
            let refused = answer_to_this_account(Some(other), owner);
            assert!(refused.starts_with("HTTP/1.1 403 "), "{refused}");
        }
    }

    #[test]
    fn only_the_daemon_and_its_owner_are_admitted() {
        let alone = Admission {
            daemon: 992,
            owner: None,
        };
        assert!(alone.admits(992));
        for other in [0, 1000, 65534] {
            assert!(!alone.admits(other), "{other}");
        }

        let owned = Admission {
            owner: Some(1000),
            ..alone
        };
        assert!(owned.admits(992) && owned.admits(1000));
        assert!(!owned.admits(1001) && !owned.admits(65534));
    }

    /// The map outside any user namespace, whatever this test runs in.
    fn unmapped() -> io::Result<String> {
        Ok("         0          0 4294967295\n".to_string())
    }

    #[test]
    fn an_owner_is_refused_unless_every_uid_maps_to_itself() {
        let temp = barge::testing::TempDir::new("ctl").unwrap();
        let alias = temp.short_alias().unwrap();
        let path = alias.child("c.sock");
        for map in [
            // The owner's number is inside the range but names another account.
            "1000 100999 1\n",
            "0 100000 65536\n",
            // An identity range that leaves other uids unaccounted for.
            "1000 1000 1\n",
            "0 0 1000\n1000 100999 1\n",
            "",
        ] {
            let refused =
                ControlSocket::bind_mapped(&path, Some(1000), Ok(map.to_string())).unwrap_err();
            assert!(
                refused.message().contains("user namespace"),
                "{map:?} {refused}"
            );
        }
        let unread = Err(io::Error::from(io::ErrorKind::NotFound));
        let refused = ControlSocket::bind_mapped(&path, Some(1000), unread).unwrap_err();
        assert!(refused.message().contains("uid_map"), "{refused}");
        assert!(!path.exists());
        // Without an owner only the daemon is admitted, in any namespace.
        drop(ControlSocket::bind_mapped(&path, None, Ok("1000 100999 1\n".to_string())).unwrap());
    }

    #[test]
    fn the_socket_is_private_to_the_daemon_and_removed_on_drop() {
        let temp = barge::testing::TempDir::new("ctl").unwrap();
        let alias = temp.short_alias().unwrap();
        let path = alias.child("c.sock");
        let socket = ControlSocket::bind(&path, None).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let live = ControlSocket::bind(&path, None).unwrap_err();
        assert!(live.message().contains("another barged"), "{live}");
        drop(socket);
        assert!(!path.exists());
    }

    #[test]
    fn a_stale_socket_is_replaced_and_any_other_file_is_left_alone() {
        let temp = barge::testing::TempDir::new("ctl").unwrap();
        let alias = temp.short_alias().unwrap();
        let path = alias.child("c.sock");
        leave_stale_socket(&path);
        drop(ControlSocket::bind(&path, None).unwrap());

        std::fs::write(&path, "keep").unwrap();
        assert!(ControlSocket::bind(&path, None).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep");
    }

    #[test]
    fn an_owner_needs_a_directory_closed_to_other_accounts() {
        let temp = barge::testing::TempDir::new("ctl").unwrap();
        let alias = temp.short_alias().unwrap();
        let dir = alias.child("d");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("c.sock");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let open = ControlSocket::bind_mapped(&path, Some(1000), unmapped()).unwrap_err();
        assert!(open.message().contains("0750"), "{open}");

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap();
        let socket = ControlSocket::bind_mapped(&path, Some(1000), unmapped()).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o660);
        drop(socket);
    }
}
