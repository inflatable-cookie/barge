//! Verify sockets held by the workload's process group. Unknown is never owned.

use std::io;
use std::net::SocketAddrV4;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
const MEMBER_REFRESH: Duration = Duration::from_millis(250);

#[derive(Clone, Copy)]
pub(super) enum Socket {
    Listener(SocketAddrV4),
    Connection {
        server: SocketAddrV4,
        client: SocketAddrV4,
    },
}

/// A process-group snapshot is reused briefly; socket tables and descriptors
/// are still inspected on every decision. Negative cached results are not
/// proof that a listener has disappeared.
pub(super) struct Inspector {
    group: u32,
    #[cfg(target_os = "linux")]
    cache: MemberCache,
}

impl Inspector {
    pub(super) fn new(group: u32) -> Self {
        Self {
            group,
            #[cfg(target_os = "linux")]
            cache: MemberCache::default(),
        }
    }

    pub(super) fn inspect(&mut self, sockets: &[Socket]) -> io::Result<(Vec<bool>, bool)> {
        #[cfg(target_os = "linux")]
        {
            let (members, fresh) = self.cache.get(Instant::now(), || {
                platform::members(self.group, |path| std::fs::read_to_string(path))
            })?;
            Ok((
                platform::inspect(self.group, sockets, &members.pids)?,
                fresh,
            ))
        }
        #[cfg(target_os = "macos")]
        {
            Ok((platform::inspect(self.group, sockets)?, true))
        }
    }
    /// Confirm a negative result across the whole process group. On Linux the
    /// child walk can miss reparented members that still hold the listener.
    pub(super) fn confirm(&mut self, sockets: &[Socket]) -> io::Result<Vec<bool>> {
        #[cfg(target_os = "linux")]
        {
            if let Some((at, Ok(members))) = &self.cache.snapshot {
                if members.complete && at.elapsed() < MEMBER_REFRESH {
                    return platform::inspect(self.group, sockets, &members.pids);
                }
            }
            let pids = platform::scan_group(self.group)?;
            let found = platform::inspect(self.group, sockets, &pids)?;
            self.cache.snapshot = Some((
                Instant::now(),
                Ok(MemberSnapshot {
                    pids,
                    complete: true,
                }),
            ));
            Ok(found)
        }
        #[cfg(target_os = "macos")]
        {
            platform::inspect(self.group, sockets)
        }
    }
}

#[cfg(target_os = "linux")]
struct MemberSnapshot {
    pids: Vec<u32>,
    // A full-group scan includes reparented members; a child walk may not.
    complete: bool,
}

#[cfg(target_os = "linux")]
type Discovery = Result<MemberSnapshot, (io::ErrorKind, String)>;

#[cfg(target_os = "linux")]
#[derive(Default)]
struct MemberCache {
    snapshot: Option<(Instant, Discovery)>,
}

#[cfg(target_os = "linux")]
impl MemberCache {
    fn get(
        &mut self,
        now: Instant,
        load: impl FnOnce() -> io::Result<MemberSnapshot>,
    ) -> io::Result<(&MemberSnapshot, bool)> {
        let refresh = self
            .snapshot
            .as_ref()
            .is_none_or(|(at, _)| now.saturating_duration_since(*at) >= MEMBER_REFRESH);
        if refresh {
            let result = load().map_err(|error| (error.kind(), error.to_string()));
            self.snapshot = Some((now, result));
        }
        let (_, members) = self
            .snapshot
            .as_ref()
            .ok_or_else(|| io::Error::other("missing process snapshot"))?;
        match members {
            Ok(members) => Ok((members, refresh)),
            Err((kind, message)) => Err(io::Error::new(*kind, message.clone())),
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::mem::size_of;

    const PROC_PGRP_ONLY: u32 = 2;
    const SOCKET_INFO: i32 = 3;
    // socket_fdinfo layout from the public macOS sys/proc_info.h ABI.
    // Only fixed-width fields are read; unknown or short records fail closed.
    const SIZE: usize = 792;

    fn process_vanished(pid: i32) -> bool {
        // SAFETY: signal 0 only probes whether the process exists.
        (unsafe { libc::kill(pid, 0) }) == -1
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    pub(super) fn inspect(group: u32, wanted: &[Socket]) -> io::Result<Vec<bool>> {
        // A bounded snapshot: a full buffer is ambiguous, so fail closed.
        let mut pids = vec![0_i32; 4096];
        let bytes = i32::try_from(pids.len() * size_of::<i32>()).map_err(io::Error::other)?;
        // SAFETY: pids is writable for bytes and the call retains no pointer.
        let count =
            unsafe { libc::proc_listpids(PROC_PGRP_ONLY, group, pids.as_mut_ptr().cast(), bytes) };
        if count <= 0 || count >= bytes {
            return Err(io::Error::last_os_error());
        }
        pids.truncate(count as usize / size_of::<i32>());
        let mut incomplete = false;
        let mut found = vec![false; wanted.len()];
        for pid in pids.into_iter().filter(|pid| *pid > 0) {
            let mut fds = vec![
                libc::proc_fdinfo {
                    proc_fd: 0,
                    proc_fdtype: 0
                };
                8192
            ];
            let bytes = i32::try_from(fds.len() * size_of::<libc::proc_fdinfo>())
                .map_err(io::Error::other)?;
            // SAFETY: fds is writable for bytes and the call retains no pointer.
            let count = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDLISTFDS,
                    0,
                    fds.as_mut_ptr().cast(),
                    bytes,
                )
            };
            if count <= 0 || count >= bytes {
                if !process_vanished(pid) {
                    incomplete = true;
                }
                continue;
            }
            fds.truncate(count as usize / size_of::<libc::proc_fdinfo>());
            for fd in fds
                .into_iter()
                .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
            {
                let mut data = [0_u8; SIZE];
                // SAFETY: errno is thread-local; clear it before checking a zero result.
                unsafe {
                    *libc::__error() = 0;
                }
                // SAFETY: data is writable for SIZE bytes, and the call retains no pointer.
                let count = unsafe {
                    libc::proc_pidfdinfo(
                        pid,
                        fd.proc_fd,
                        SOCKET_INFO,
                        data.as_mut_ptr().cast(),
                        SIZE as i32,
                    )
                };
                if count != SIZE as i32 {
                    let errno = io::Error::last_os_error().raw_os_error();
                    // A descriptor closed since enumeration cannot still own this socket.
                    let closed = count == 0 && matches!(errno, Some(libc::EBADF | libc::ENOENT));
                    if !closed && !process_vanished(pid) {
                        incomplete = true;
                    }
                    continue;
                }
                let int = |offset: usize| {
                    i32::from_ne_bytes([
                        data[offset],
                        data[offset + 1],
                        data[offset + 2],
                        data[offset + 3],
                    ])
                };
                let port = |offset: usize| u16::from_be(int(offset) as u16);
                let ip = |offset: usize| {
                    std::net::Ipv4Addr::new(
                        data[offset + 12],
                        data[offset + 13],
                        data[offset + 14],
                        data[offset + 15],
                    )
                };
                if int(256) != 2 || data[288] & 1 == 0 {
                    continue;
                }
                let local = SocketAddrV4::new(ip(312), port(268));
                let remote = SocketAddrV4::new(ip(296), port(264));
                for (socket, found) in wanted.iter().zip(&mut found) {
                    let matches = match *socket {
                        Socket::Listener(server) => {
                            int(344) == 1
                                && local.port() == server.port()
                                && (local.ip() == server.ip() || local.ip().is_unspecified())
                        }
                        Socket::Connection { server, client } => {
                            int(344) == 4 && local == server && remote == client
                        }
                    };
                    *found |= matches;
                }
            }
        }
        if incomplete && found.iter().any(|found| !found) {
            return Err(io::Error::other("incomplete process socket inspection"));
        }
        Ok(found)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::collections::HashSet;
    use std::fs;
    use std::net::Ipv4Addr;

    const MAX_PROCESSES: usize = 65_536;

    fn is_vanished(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
    }

    fn parse_process_group(stat: &str) -> io::Result<Option<u32>> {
        let group = stat
            .rsplit_once(')')
            .and_then(|(_, tail)| tail.split_whitespace().nth(2))
            .ok_or_else(|| io::Error::other("invalid process group"))?;
        // Linux writes -1 for pgrp in /proc/<pid>/stat once a dying task is
        // unhashed (!pid_alive); treat it as vanished so it never fails or counts as owned.
        if group == "-1" {
            return Ok(None);
        }
        group
            .parse()
            .map(Some)
            .map_err(|_| io::Error::other("invalid process group"))
    }

    fn process_group(pid: u32) -> io::Result<Option<u32>> {
        let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(error) if is_vanished(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        parse_process_group(&stat)
    }

    // The optional children interface avoids a system-wide scan on common
    // kernels. If it is absent, inspect a bounded snapshot of /proc instead.
    pub(super) fn members(
        group: u32,
        read_children: impl Fn(&std::path::Path) -> io::Result<String>,
    ) -> io::Result<MemberSnapshot> {
        let mut pending = vec![group];
        let mut visited = HashSet::new();
        let mut members = Vec::new();
        while let Some(pid) = pending.pop() {
            if !visited.insert(pid) {
                continue;
            }
            if visited.len() > MAX_PROCESSES {
                return Err(io::Error::other("service process scan is too large"));
            }
            let Some(pgrp) = process_group(pid)? else {
                continue;
            };
            if pgrp == group {
                members.push(pid);
            }
            let tasks = match fs::read_dir(format!("/proc/{pid}/task")) {
                Ok(tasks) => tasks,
                Err(error) if is_vanished(&error) && process_group(pid)?.is_none() => continue,
                Err(error) => return Err(error),
            };
            for task in tasks {
                let task = match task {
                    Ok(task) => task,
                    Err(error) if is_vanished(&error) => continue,
                    Err(error) => return Err(error),
                };
                let children = match read_children(&task.path().join("children")) {
                    Ok(children) => children,
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => continue,
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound && !task.path().exists() =>
                    {
                        continue
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return scan_group(group).map(|pids| MemberSnapshot {
                            pids,
                            complete: true,
                        })
                    }
                    Err(error) => return Err(error),
                };
                for child in children.split_whitespace() {
                    pending.push(
                        child
                            .parse()
                            .map_err(|_| io::Error::other("invalid child pid"))?,
                    );
                }
            }
        }
        Ok(MemberSnapshot {
            pids: members,
            complete: false,
        })
    }

    pub(super) fn scan_group(group: u32) -> io::Result<Vec<u32>> {
        let mut members = Vec::new();
        let mut examined = 0;
        for entry in fs::read_dir("/proc")? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if is_vanished(&error) => continue,
                Err(error) => return Err(error),
            };
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            examined += 1;
            if examined > MAX_PROCESSES {
                return Err(io::Error::other("service process scan is too large"));
            }
            if process_group(pid)? == Some(group) {
                members.push(pid);
            }
        }
        Ok(members)
    }

    pub(super) fn inspect(group: u32, wanted: &[Socket], members: &[u32]) -> io::Result<Vec<bool>> {
        let mut inodes = HashSet::new();
        let mut incomplete = false;
        for &pid in members {
            if process_group(pid)? != Some(group) {
                continue;
            }
            let fds = match fs::read_dir(format!("/proc/{pid}/fd")) {
                Ok(fds) => fds,
                Err(error) if is_vanished(&error) && process_group(pid)?.is_none() => continue,
                Err(error) => return Err(error),
            };
            for fd in fds {
                let link = match fd.and_then(|fd| fs::read_link(fd.path())) {
                    Ok(link) => link,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) if is_vanished(&error) && process_group(pid)?.is_none() => continue,
                    Err(_) => {
                        incomplete = true;
                        continue;
                    }
                };
                if let Some(inode) = link
                    .to_str()
                    .and_then(|s| s.strip_prefix("socket:["))
                    .and_then(|s| s.strip_suffix(']'))
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    inodes.insert(inode);
                }
            }
        }
        let table = fs::read_to_string("/proc/net/tcp")?;
        let mut found = vec![false; wanted.len()];
        for line in table.lines().skip(1) {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() < 10 {
                return Err(io::Error::other("invalid TCP socket table"));
            }
            let addr = |s: &str| -> Option<SocketAddrV4> {
                let (ip, port) = s.split_once(':')?;
                let ip = u32::from_str_radix(ip, 16).ok()?;
                Some(SocketAddrV4::new(
                    Ipv4Addr::from(ip.to_ne_bytes()),
                    u16::from_str_radix(port, 16).ok()?,
                ))
            };
            let (Some(local), Some(remote), Some(inode)) = (
                addr(fields[1]),
                addr(fields[2]),
                fields[9].parse::<u64>().ok(),
            ) else {
                return Err(io::Error::other("invalid TCP socket table"));
            };
            if inodes.contains(&inode) {
                for (socket, found) in wanted.iter().zip(&mut found) {
                    let matches = match *socket {
                        Socket::Listener(server) => {
                            fields[3] == "0A"
                                && local.port() == server.port()
                                && (local.ip() == server.ip() || local.ip().is_unspecified())
                        }
                        Socket::Connection { server, client } => {
                            fields[3] == "01" && local == server && remote == client
                        }
                    };
                    *found |= matches;
                }
            }
        }
        if incomplete && found.iter().any(|found| !found) {
            return Err(io::Error::other("incomplete process socket inspection"));
        }
        Ok(found)
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use std::net::TcpListener;

        #[test]
        fn confirmation_finds_reparented_listener_and_connection() {
            use std::io::{BufRead, BufReader, Write};
            use std::net::TcpStream;
            use std::os::unix::process::CommandExt;
            use std::process::{Child, Command, Stdio};
            use std::sync::mpsc;
            use std::time::Duration;

            struct Group(Child);
            impl Drop for Group {
                fn drop(&mut self) {
                    // SAFETY: this child leads a private process group and has not been reaped.
                    unsafe {
                        libc::kill(-(self.0.id() as i32), libc::SIGKILL);
                    }
                    let _ = self.0.wait();
                }
            }

            // The inner shell exits after launching the server. The group
            // leader stays alive, so the server is reparented outside its tree.
            let program = "import os,socket; s=socket.socket(); s.bind((socket.inet_ntoa(bytes([127,0,0,1])),0)); s.listen(); print(os.getpid(),s.getsockname()[1],flush=True); c,_=s.accept(); print(1,flush=True); c.recv(1)";
            let command =
                format!("sh -c \"python3 -u -c '{program}' &\"; echo parent-exited; read line");
            let child = Command::new("/bin/sh")
                .args(["-c", &command])
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut group = Group(child);
            let group_id = group.0.id();
            let output = group.0.stdout.take().unwrap();
            let (send, receive) = mpsc::channel();
            let reader = std::thread::spawn(move || {
                for line in BufReader::new(output).lines() {
                    if send.send(line).is_err() {
                        break;
                    }
                }
            });
            let first = receive
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap();
            let second = receive
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap();
            let line = if first == "parent-exited" {
                second
            } else {
                assert_eq!(second, "parent-exited");
                first
            };
            let mut fields = line.split_whitespace();
            let pid: u32 = fields.next().unwrap().parse().unwrap();
            let port: u16 = fields.next().unwrap().parse().unwrap();
            assert!(!members(group_id, |path| fs::read_to_string(path))
                .unwrap()
                .pids
                .contains(&pid));
            let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
            let mut inspector = Inspector::new(group_id);
            let (found, fresh) = inspector.inspect(&[Socket::Listener(address)]).unwrap();
            assert!(fresh && !found[0]);
            assert_eq!(
                inspector.confirm(&[Socket::Listener(address)]).unwrap(),
                [true]
            );
            let mut stream = TcpStream::connect(address).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let line = receive
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap();
            assert_eq!(line.trim(), "1");
            let std::net::SocketAddr::V4(client) = stream.local_addr().unwrap() else {
                unreachable!()
            };
            let sockets = [
                Socket::Connection {
                    server: address,
                    client,
                },
                Socket::Listener(address),
            ];
            let (mut found, fresh) = inspector.inspect(&sockets).unwrap();
            if fresh && !found[0] && !found[1] {
                found = inspector.confirm(&sockets).unwrap();
            }
            assert_eq!(found, [true, true]);
            stream.write_all(&[1]).unwrap();
            drop(group);
            reader.join().unwrap();
        }

        #[test]
        fn vanished_child_does_not_make_the_group_incomplete() {
            // SAFETY: getpgrp has no arguments or side effects.
            let group = unsafe { libc::getpgrp() } as u32;
            let found = members(group, |_| Ok(u32::MAX.to_string())).unwrap();
            assert!(found.pids.contains(&group));
        }

        #[test]
        fn fallback_finds_listener_without_children_interface() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
                unreachable!()
            };
            // SAFETY: getpgrp has no arguments or side effects.
            let group = unsafe { libc::getpgrp() } as u32;
            let found = members(group, |_| Err(io::ErrorKind::NotFound.into())).unwrap();
            assert_eq!(
                inspect(group, &[Socket::Listener(address)], &found.pids).unwrap(),
                [true]
            );
        }

        #[test]
        fn vanished_task_children_esrch_does_not_fail_or_force_scan() {
            // SAFETY: getpgrp has no arguments or side effects.
            let group = unsafe { libc::getpgrp() } as u32;
            let found = members(group, |_| Err(io::Error::from_raw_os_error(libc::ESRCH))).unwrap();
            assert!(found.pids.contains(&group));
            // ESRCH stays on the child walk instead of falling back to scan_group (complete: true).
            assert!(!found.complete);
        }

        #[test]
        fn exiting_process_stat_with_negative_pgrp_is_vanished_and_malformed_fails_closed() {
            let dead = "5442 (true) X 0 -1 -1 0 -1 4227340 51 0 0 0 0 0 0 0 20 0 0 0 76836783";
            assert_eq!(parse_process_group(dead).unwrap(), None);

            let with_parens = "5442 (a)b) X 0 -1 -1 0";
            assert_eq!(parse_process_group(with_parens).unwrap(), None);

            let live = "5442 (server) S 1 5442 5442 0 -1";
            assert_eq!(parse_process_group(live).unwrap(), Some(5442));

            for bad in ["", "5442 (true", "5442 (true) S 1", "5442 (true) S 1 nope"] {
                let err = parse_process_group(bad).unwrap_err();
                assert_eq!(err.to_string(), "invalid process group");
            }
        }
    }
}

#[cfg(test)]
pub(super) fn owns(group: u32, socket: Socket) -> io::Result<bool> {
    let (found, _) = Inspector::new(group).inspect(&[socket])?;
    found
        .first()
        .copied()
        .ok_or_else(|| io::Error::other("missing socket result"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn finds_own_listener_and_exact_accepted_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = match listener.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        // SAFETY: getpgrp has no arguments or side effects.
        let group = unsafe { libc::getpgrp() } as u32;
        assert!(owns(group, Socket::Listener(address)).unwrap());
        let client = TcpStream::connect(address).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let client_address = match client.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        assert!(owns(
            group,
            Socket::Connection {
                server: address,
                client: client_address
            }
        )
        .unwrap());
        let mut inspector = Inspector::new(group);
        let sockets = [
            Socket::Listener(address),
            Socket::Connection {
                server: address,
                client: client_address,
            },
        ];
        let (found, _) = inspector.inspect(&sockets).unwrap();
        assert_eq!(found, [true, true]);
        let wrong = SocketAddrV4::new(*client_address.ip(), client_address.port().wrapping_add(1));
        assert!(!owns(
            group,
            Socket::Connection {
                server: address,
                client: wrong
            }
        )
        .unwrap());
        drop(accepted);
    }
    #[test]
    fn foreign_listener_child() {
        let Ok(port) = std::env::var("BARGE_TEST_FOREIGN_PORT") else {
            return;
        };
        use std::io::{Read, Write};
        let _listener = TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
        println!("BARGE_BOUND");
        std::io::stdout().flush().unwrap();
        let mut byte = [0];
        std::io::stdin().read_exact(&mut byte).unwrap();
    }

    #[test]
    fn foreign_process_taking_released_port_is_not_owned() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = match reservation.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        drop(reservation);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runs::service::ownership::tests::foreign_listener_child",
                "--nocapture",
            ])
            .env("BARGE_TEST_FOREIGN_PORT", address.port().to_string())
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut ready = false;
        for line in output.by_ref().lines() {
            if line.unwrap().contains("BARGE_BOUND") {
                ready = true;
                break;
            }
        }
        // SAFETY: getpgrp has no arguments or side effects.
        let group = unsafe { libc::getpgrp() } as u32;
        let ours = owns(group, Socket::Listener(address));
        let theirs = owns(child.id(), Socket::Listener(address));
        let _ = child.stdin.take().unwrap().write_all(&[1]);
        let status = child.wait().unwrap();
        assert!(ready && status.success());
        assert!(!ours.unwrap());
        assert!(theirs.unwrap());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod cache_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn member_snapshot_is_shared_until_refresh() {
        let mut cache = MemberCache::default();
        let calls = Cell::new(0);
        let now = Instant::now();
        let load = || {
            calls.set(calls.get() + 1);
            Ok(MemberSnapshot {
                pids: vec![7],
                complete: false,
            })
        };
        let (members, fresh) = cache.get(now, load).unwrap();
        assert_eq!(members.pids, [7]);
        assert!(fresh);
        let (_, fresh) = cache.get(now + Duration::from_millis(249), load).unwrap();
        assert!(!fresh);
        assert_eq!(calls.get(), 1);
        let (_, fresh) = cache.get(now + Duration::from_millis(250), load).unwrap();
        assert!(fresh);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn failed_snapshot_is_throttled_too() {
        let mut cache = MemberCache::default();
        let calls = Cell::new(0);
        let now = Instant::now();
        let load = || {
            calls.set(calls.get() + 1);
            Err(io::Error::other("unavailable"))
        };
        assert!(cache.get(now, load).is_err());
        assert!(cache.get(now + Duration::from_millis(100), load).is_err());
        assert_eq!(calls.get(), 1);
        assert!(cache.get(now + Duration::from_millis(250), load).is_err());
        assert_eq!(calls.get(), 2);
    }
}
