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
            Ok((
                platform::inspect(&platform::members(self.group)?, sockets)?,
                true,
            ))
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
            platform::inspect(&platform::members(self.group)?, sockets)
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

    fn last_errno() -> i32 {
        io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    fn clear_errno() {
        // SAFETY: errno is thread-local; clear it before a call whose zero result is checked.
        unsafe {
            *libc::__error() = 0;
        }
    }

    /// Process ids in a process group. A member can exit or become an unreaped
    /// zombie after this list is taken; `inspect` treats that as gone.
    pub(super) fn members(group: u32) -> io::Result<Vec<u32>> {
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
        Ok(pids
            .into_iter()
            .filter_map(|pid| u32::try_from(pid).ok())
            .collect())
    }

    /// Why a query failed. Only a process that is gone or a descriptor that is
    /// closed can be skipped; any other failure leaves the scan incomplete.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Miss {
        /// The process exited or is an unreaped zombie, so it holds no descriptors.
        Gone,
        /// The descriptor closed after the table was read.
        Closed,
        /// Anything else, such as a permission failure: unknown, so incomplete.
        Other,
    }

    /// The descriptor-table and socket queries, behind a seam so failure paths can be tested.
    pub(super) trait Procs {
        fn fd_table(&self, pid: i32) -> Result<Vec<libc::proc_fdinfo>, Miss>;
        fn socket_info(&self, pid: i32, fd: i32) -> Result<[u8; SIZE], Miss>;
    }

    /// The real libproc queries.
    struct Live;

    fn classify(errno: i32) -> Miss {
        if errno == libc::ESRCH {
            Miss::Gone
        } else {
            Miss::Other
        }
    }

    impl Procs for Live {
        fn fd_table(&self, pid: i32) -> Result<Vec<libc::proc_fdinfo>, Miss> {
            let mut fds = vec![
                libc::proc_fdinfo {
                    proc_fd: 0,
                    proc_fdtype: 0
                };
                8192
            ];
            let bytes = i32::try_from(fds.len() * size_of::<libc::proc_fdinfo>())
                .map_err(|_| Miss::Other)?;
            clear_errno();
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
            // A full buffer is ambiguous, so it fails closed.
            if count >= bytes {
                return Err(Miss::Other);
            }
            if count > 0 {
                fds.truncate(count as usize / size_of::<libc::proc_fdinfo>());
                return Ok(fds);
            }
            // A zero count with no error is an empty table; ESRCH is an exited process.
            let errno = last_errno();
            if count == 0 && errno == 0 {
                return Ok(Vec::new());
            }
            Err(classify(errno))
        }

        fn socket_info(&self, pid: i32, fd: i32) -> Result<[u8; SIZE], Miss> {
            let mut data = [0_u8; SIZE];
            clear_errno();
            // SAFETY: data is writable for SIZE bytes, and the call retains no pointer.
            let count = unsafe {
                libc::proc_pidfdinfo(pid, fd, SOCKET_INFO, data.as_mut_ptr().cast(), SIZE as i32)
            };
            if count == SIZE as i32 {
                return Ok(data);
            }
            // A descriptor closed since enumeration cannot still own this socket.
            if count == 0 && matches!(last_errno(), libc::EBADF | libc::ENOENT) {
                return Err(Miss::Closed);
            }
            Err(classify(last_errno()))
        }
    }

    pub(super) fn inspect(pids: &[u32], wanted: &[Socket]) -> io::Result<Vec<bool>> {
        inspect_with(pids, wanted, &Live)
    }

    pub(super) fn inspect_with(
        pids: &[u32],
        wanted: &[Socket],
        procs: &impl Procs,
    ) -> io::Result<Vec<bool>> {
        let mut incomplete = false;
        let mut found = vec![false; wanted.len()];
        for &pid in pids {
            let pid = i32::try_from(pid).map_err(io::Error::other)?;
            let fds = match procs.fd_table(pid) {
                Ok(fds) => fds,
                Err(Miss::Gone | Miss::Closed) => continue,
                Err(Miss::Other) => {
                    incomplete = true;
                    continue;
                }
            };
            for fd in fds
                .into_iter()
                .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
            {
                let data = match procs.socket_info(pid, fd.proc_fd) {
                    Ok(data) => data,
                    Err(Miss::Gone | Miss::Closed) => continue,
                    Err(Miss::Other) => {
                        incomplete = true;
                        continue;
                    }
                };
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

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::net::Ipv4Addr;

        type Table = Result<Vec<libc::proc_fdinfo>, Miss>;
        type Detail = Result<[u8; SIZE], Miss>;

        /// Scripted queries: a failure at either call is set per pid or descriptor.
        struct Scripted {
            table: fn(i32) -> Table,
            detail: fn(i32, i32) -> Detail,
        }

        impl Procs for Scripted {
            fn fd_table(&self, pid: i32) -> Table {
                (self.table)(pid)
            }

            fn socket_info(&self, pid: i32, fd: i32) -> Detail {
                (self.detail)(pid, fd)
            }
        }

        fn socket_fd(fd: i32) -> libc::proc_fdinfo {
            libc::proc_fdinfo {
                proc_fd: fd,
                proc_fdtype: libc::PROX_FDTYPE_SOCKET as u32,
            }
        }

        fn address() -> SocketAddrV4 {
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5353)
        }

        /// A socket record for a TCP listener on `address`, in the layout `inspect_with` reads.
        fn listener_record() -> [u8; SIZE] {
            let mut data = [0_u8; SIZE];
            data[256..260].copy_from_slice(&2_i32.to_ne_bytes());
            data[288] = 1;
            data[268..270].copy_from_slice(&address().port().to_be().to_ne_bytes());
            data[324..328].copy_from_slice(&address().ip().octets());
            data[344..348].copy_from_slice(&1_i32.to_ne_bytes());
            data
        }

        fn wanted() -> [Socket; 1] {
            [Socket::Listener(address())]
        }

        fn incomplete_error(result: io::Result<Vec<bool>>) -> bool {
            result
                .err()
                .is_some_and(|error| error.to_string() == "incomplete process socket inspection")
        }

        #[test]
        fn unreadable_member_leaves_a_missing_socket_incomplete() {
            let procs = Scripted {
                table: |_| Err(Miss::Other),
                detail: |_, _| Err(Miss::Other),
            };
            assert!(incomplete_error(inspect_with(&[7], &wanted(), &procs)));
        }

        #[test]
        fn unreadable_socket_detail_leaves_a_missing_socket_incomplete() {
            let procs = Scripted {
                table: |_| Ok(vec![socket_fd(3)]),
                detail: |_, _| Err(Miss::Other),
            };
            assert!(incomplete_error(inspect_with(&[7], &wanted(), &procs)));
        }

        #[test]
        fn found_socket_is_owned_even_when_another_member_is_unreadable() {
            let procs = Scripted {
                table: |pid| {
                    if pid == 7 {
                        Err(Miss::Other)
                    } else {
                        Ok(vec![socket_fd(4)])
                    }
                },
                detail: |_, _| Ok(listener_record()),
            };
            assert_eq!(inspect_with(&[7, 8], &wanted(), &procs).unwrap(), [true]);
        }

        #[test]
        fn gone_member_and_closed_descriptor_are_skipped_not_incomplete() {
            let procs = Scripted {
                table: |pid| {
                    if pid == 7 {
                        Err(Miss::Gone)
                    } else {
                        Ok(vec![socket_fd(3)])
                    }
                },
                detail: |_, _| Err(Miss::Closed),
            };
            assert_eq!(inspect_with(&[7, 8], &wanted(), &procs).unwrap(), [false]);
        }

        #[test]
        fn member_gone_during_socket_read_is_skipped_not_incomplete() {
            let procs = Scripted {
                table: |_| Ok(vec![socket_fd(3)]),
                detail: |_, _| Err(Miss::Gone),
            };
            assert_eq!(inspect_with(&[7], &wanted(), &procs).unwrap(), [false]);
        }

        #[test]
        fn live_table_lists_own_descriptors() {
            let pid = std::process::id() as i32;
            let fds = Live.fd_table(pid).unwrap();
            assert!(!fds.is_empty());
        }

        #[test]
        fn live_table_reports_a_reaped_process_as_gone() {
            let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
            let pid = child.id() as i32;
            child.wait().unwrap();
            assert!(matches!(Live.fd_table(pid), Err(Miss::Gone)));
        }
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
            use std::io::{BufRead, BufReader};
            use std::os::unix::process::CommandExt;
            use std::process::{Child, Command, Stdio};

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

            // Use a private process group so the `/proc` fallback scan only
            // inspects processes this test owns, never ambient supervisor
            // processes in the test runner's process group.
            let program = "import socket,sys; s=socket.socket(); s.bind(('127.0.0.1',0)); s.listen(); print(s.getsockname()[1],flush=True); sys.stdin.read(1)";
            let child = match Command::new("python3")
                .args(["-u", "-c", program])
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
            {
                Ok(child) => child,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    eprintln!("skipping ownership fallback test: python3 is not installed");
                    return;
                }
                Err(err) => panic!("failed to spawn python3 listener: {err}"),
            };
            let mut group = Group(child);
            let group_id = group.0.id();
            let mut line = String::new();
            BufReader::new(group.0.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            let port: u16 = line.trim().parse().unwrap();
            let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
            let found = members(group_id, |_| Err(io::ErrorKind::NotFound.into())).unwrap();
            assert_eq!(
                inspect(group_id, &[Socket::Listener(address)], &found.pids).unwrap(),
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

/// Inspects only `pids`, so a test never depends on what else shares its process group.
#[cfg(all(test, target_os = "macos"))]
pub(super) fn inspect_pids(pids: &[u32], wanted: &[Socket]) -> io::Result<Vec<bool>> {
    platform::inspect(pids, wanted)
}

/// Inspects only `pids`, so a test never depends on what else shares its process group.
#[cfg(all(test, target_os = "linux"))]
pub(super) fn inspect_pids(pids: &[u32], wanted: &[Socket]) -> io::Result<Vec<bool>> {
    // SAFETY: getpgrp has no arguments or side effects.
    let group = unsafe { libc::getpgrp() } as u32;
    platform::inspect(group, wanted, pids)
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
        // Inspect only this process: the result must not depend on the rest of the test's group.
        let own = [std::process::id()];
        assert_eq!(
            inspect_pids(&own, &[Socket::Listener(address)]).unwrap(),
            [true]
        );
        let client = TcpStream::connect(address).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let client_address = match client.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        let sockets = [
            Socket::Listener(address),
            Socket::Connection {
                server: address,
                client: client_address,
            },
        ];
        assert_eq!(inspect_pids(&own, &sockets).unwrap(), [true, true]);
        let wrong = SocketAddrV4::new(*client_address.ip(), client_address.port().wrapping_add(1));
        assert_eq!(
            inspect_pids(
                &own,
                &[Socket::Connection {
                    server: address,
                    client: wrong
                }]
            )
            .unwrap(),
            [false]
        );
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
        let ours = inspect_pids(&[std::process::id()], &[Socket::Listener(address)]);
        let theirs = owns(child.id(), Socket::Listener(address));
        let _ = child.stdin.take().unwrap().write_all(&[1]);
        let status = child.wait().unwrap();
        assert!(ready && status.success());
        assert_eq!(ours.unwrap(), [false]);
        assert!(theirs.unwrap());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn exited_unreaped_group_member_is_gone_not_incomplete() {
        let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = match reservation.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        drop(reservation);
        // The child exits but stays a zombie in this group until it is reaped.
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        // SAFETY: siginfo_t is plain data; WNOWAIT leaves the child unreaped.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid writes into info and retains no pointer.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        let found = inspect_pids(
            &[std::process::id(), child.id()],
            &[Socket::Listener(address)],
        );
        child.wait().unwrap();
        assert_eq!(waited, 0);
        assert_eq!(found.unwrap(), [false]);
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
