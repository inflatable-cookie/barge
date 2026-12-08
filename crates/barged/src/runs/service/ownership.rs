//! Verify sockets held by the workload's process group. Unknown is never owned.

use std::io;
use std::net::SocketAddrV4;

#[derive(Clone, Copy)]
pub(super) enum Socket {
    Listener(SocketAddrV4),
    Connection {
        server: SocketAddrV4,
        client: SocketAddrV4,
    },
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

    pub(super) fn owns(group: u32, wanted: Socket) -> io::Result<bool> {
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
                    if !process_vanished(pid) {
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
                let matches = match wanted {
                    Socket::Listener(server) => {
                        int(344) == 1
                            && local.port() == server.port()
                            && (local.ip() == server.ip() || local.ip().is_unspecified())
                    }
                    Socket::Connection { server, client } => {
                        int(344) == 4 && local == server && remote == client
                    }
                };
                if matches {
                    return Ok(true);
                }
            }
        }
        if incomplete {
            return Err(io::Error::other("incomplete process socket inspection"));
        }
        Ok(false)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::collections::HashSet;
    use std::fs;
    use std::net::Ipv4Addr;

    const MAX_PROCESSES: usize = 65_536;

    fn process_group(pid: u32) -> io::Result<Option<u32>> {
        let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let group = stat
            .rsplit_once(')')
            .and_then(|(_, tail)| tail.split_whitespace().nth(2))
            .and_then(|value| value.parse().ok());
        group
            .map(Some)
            .ok_or_else(|| io::Error::other("invalid process group"))
    }

    // The optional children interface avoids a system-wide scan on common
    // kernels. If it is absent, inspect a bounded snapshot of /proc instead.
    fn members(
        group: u32,
        read_children: impl Fn(&std::path::Path) -> io::Result<String>,
    ) -> io::Result<Vec<u32>> {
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
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound && process_group(pid)?.is_none() =>
                {
                    continue
                }
                Err(error) => return Err(error),
            };
            for task in tasks {
                let task = match task {
                    Ok(task) => task,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                let children = match read_children(&task.path().join("children")) {
                    Ok(children) => children,
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound && !task.path().exists() =>
                    {
                        continue
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return scan_group(group)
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
        Ok(members)
    }

    fn scan_group(group: u32) -> io::Result<Vec<u32>> {
        let mut members = Vec::new();
        let mut examined = 0;
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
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

    pub(super) fn owns(group: u32, wanted: Socket) -> io::Result<bool> {
        owns_with_members(
            group,
            wanted,
            members(group, |path| fs::read_to_string(path))?,
        )
    }

    fn owns_with_members(group: u32, wanted: Socket, members: Vec<u32>) -> io::Result<bool> {
        let mut inodes = HashSet::new();
        let mut incomplete = false;
        for pid in members {
            if process_group(pid)? != Some(group) {
                continue;
            }
            let fds = match fs::read_dir(format!("/proc/{pid}/fd")) {
                Ok(fds) => fds,
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound && process_group(pid)?.is_none() =>
                {
                    continue
                }
                Err(error) => return Err(error),
            };
            for fd in fds {
                let link = match fd.and_then(|fd| fs::read_link(fd.path())) {
                    Ok(link) => link,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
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
            let matches = match wanted {
                Socket::Listener(server) => {
                    fields[3] == "0A"
                        && local.port() == server.port()
                        && (local.ip() == server.ip() || local.ip().is_unspecified())
                }
                Socket::Connection { server, client } => {
                    fields[3] == "01" && local == server && remote == client
                }
            };
            if matches && inodes.contains(&inode) {
                return Ok(true);
            }
        }
        if incomplete {
            return Err(io::Error::other("incomplete process socket inspection"));
        }
        Ok(false)
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use std::net::TcpListener;

        #[test]
        fn vanished_child_does_not_make_the_group_incomplete() {
            // SAFETY: getpgrp has no arguments or side effects.
            let group = unsafe { libc::getpgrp() } as u32;
            let found = members(group, |_| Ok(u32::MAX.to_string())).unwrap();
            assert!(found.contains(&group));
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
            assert!(owns_with_members(group, Socket::Listener(address), found).unwrap());
        }
    }
}

pub(super) fn owns(group: u32, socket: Socket) -> io::Result<bool> {
    platform::owns(group, socket)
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
