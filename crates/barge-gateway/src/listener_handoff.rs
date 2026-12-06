//! SCM_RIGHTS framing shared by the host transition and the macOS bind broker.
use std::io::{self, IoSlice, IoSliceMut};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixListener;
use std::path::Path;

use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use nix::sys::socket::{
    getsockopt, recvmsg, sendmsg, sockopt, ControlMessage, ControlMessageOwned, MsgFlags,
};
use tokio::io::Interest;
use tokio::net::UnixStream;

#[cfg(target_os = "macos")]
use crate::macos_socket;

const DESCRIPTORS: u8 = b'D';
pub(crate) const ADOPTED: u8 = b'A';
pub(crate) const COMMITTED: u8 = b'C';

pub(crate) async fn send_ready(stream: &UnixStream, fds: &[RawFd]) -> io::Result<()> {
    stream
        .async_io(Interest::WRITABLE, || send(stream.as_raw_fd(), fds))
        .await
}

pub(crate) async fn receive_ready<const N: usize>(stream: &UnixStream) -> io::Result<[OwnedFd; N]> {
    stream
        .async_io(Interest::READABLE, || receive(stream.as_raw_fd()))
        .await
}

pub(crate) fn send(socket: RawFd, fds: &[RawFd]) -> io::Result<()> {
    let sent = sendmsg::<()>(
        socket,
        &[IoSlice::new(&[DESCRIPTORS])],
        &[ControlMessage::ScmRights(fds)],
        MsgFlags::empty(),
        None,
    )?;
    if sent == 1 {
        Ok(())
    } else {
        Err(invalid("short listener transfer"))
    }
}

pub(crate) fn receive<const N: usize>(socket: RawFd) -> io::Result<[OwnedFd; N]> {
    let mut byte = [0];
    // Keep space for surplus rights so they can be closed on refusal. The
    // kernel closes rights beyond the allocated control buffer.
    let mut ancillary = nix::cmsg_space!([RawFd; 256]);
    let mut iov = [IoSliceMut::new(&mut byte)];
    #[cfg(target_os = "linux")]
    let flags = MsgFlags::MSG_CMSG_CLOEXEC;
    #[cfg(target_os = "macos")]
    let flags = MsgFlags::empty();
    let reply = recvmsg::<()>(socket, &mut iov, Some(&mut ancillary), flags)?;
    let mut received = Vec::new();
    for control in reply.cmsgs()? {
        if let ControlMessageOwned::ScmRights(fds) = control {
            for fd in fds {
                // SAFETY: SCM_RIGHTS installs a new descriptor owned by this
                // process for each entry returned by recvmsg.
                received.push(unsafe { OwnedFd::from_raw_fd(fd) });
            }
        }
    }
    if reply.bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "listener transfer closed",
        ));
    }
    if reply.bytes != 1
        || reply
            .flags
            .intersects(MsgFlags::MSG_CTRUNC | MsgFlags::MSG_TRUNC)
        || byte != [DESCRIPTORS]
    {
        return Err(invalid("invalid listener transfer frame"));
    }
    for fd in &received {
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    }
    received
        .try_into()
        .map_err(|_| invalid("incorrect listener descriptor count"))
}

pub(crate) fn tcp(fd: OwnedFd, expected: SocketAddr) -> io::Result<TcpListener> {
    if getsockopt(&fd, sockopt::SockType)? != nix::sys::socket::SockType::Stream || !listening(&fd)?
    {
        return Err(invalid("handed TCP descriptor is not listening"));
    }
    let listener = TcpListener::from(fd);
    check_address(listener.local_addr()?, expected)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

pub(crate) fn udp(fd: OwnedFd, expected: SocketAddr) -> io::Result<UdpSocket> {
    if getsockopt(&fd, sockopt::SockType)? != nix::sys::socket::SockType::Datagram {
        return Err(invalid("handed DNS descriptor is not a datagram socket"));
    }
    let socket = UdpSocket::from(fd);
    check_address(socket.local_addr()?, expected)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

pub(crate) fn control(fd: OwnedFd, path: &Path) -> io::Result<UnixListener> {
    if getsockopt(&fd, sockopt::SockType)? != nix::sys::socket::SockType::Stream {
        return Err(invalid("handed control descriptor is not a stream socket"));
    }
    #[cfg(target_os = "linux")]
    if !listening(&fd)? {
        return Err(invalid("handed control descriptor is not listening"));
    }
    let socket = UnixListener::from(fd);
    if socket.local_addr()?.as_pathname() != Some(path) {
        return Err(invalid("handed control descriptor has a different path"));
    }
    socket.set_nonblocking(true)?;
    Ok(socket)
}

fn check_address(actual: SocketAddr, expected: SocketAddr) -> io::Result<()> {
    if actual.ip() == expected.ip()
        && actual.port() != 0
        && (expected.port() == 0 || actual.port() == expected.port())
    {
        Ok(())
    } else {
        Err(invalid(format!(
            "handed listener at {actual} does not match {expected}"
        )))
    }
}

#[cfg(target_os = "linux")]
fn listening(fd: &impl AsFd) -> io::Result<bool> {
    Ok(getsockopt(fd, sockopt::AcceptConn)?)
}

#[cfg(target_os = "macos")]
fn listening(fd: &impl AsFd) -> io::Result<bool> {
    macos_socket::is_tcp_listener(fd.as_fd().as_raw_fd())
}

pub(crate) fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
