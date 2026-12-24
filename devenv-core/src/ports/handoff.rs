//! Hand off bound sockets over the daemon's private launch channel.
//! Each socket travels with a marker byte. Only START authorizes launch.

use super::PortReservations;
use rustix::io::{FdFlags, fcntl_setfd, retry_on_intr};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use socket2::Socket;
use std::io::{self, IoSlice, IoSliceMut, Write};
use std::mem::MaybeUninit;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;

const SOCKET: u8 = 0;
const START: u8 = 1;

impl PortReservations {
    pub fn send_to_daemon(self, mut channel: &UnixStream) -> io::Result<()> {
        for socket in self.ports.values().flatten() {
            let fds = [socket.as_fd()];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = SendAncillaryBuffer::new(&mut space);
            if !control.push(SendAncillaryMessage::ScmRights(&fds)) {
                return Err(io::Error::other("missing space for reserved socket"));
            }
            let marker = [IoSlice::new(&[SOCKET])];
            let sent =
                retry_on_intr(|| sendmsg(channel, &marker, &mut control, SendFlags::empty()))?;
            if sent == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
        }
        // Queued descriptors keep the ports reserved. Close our copies before
        // the daemon can start a fast child that needs to bind immediately.
        drop(self);
        channel.write_all(&[START])
    }

    pub fn receive_from_launcher(channel: impl AsFd) -> io::Result<Self> {
        let mut reservations = Self::default();
        loop {
            let mut byte = [0];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let mut marker = [IoSliceMut::new(&mut byte)];
            let msg =
                retry_on_intr(|| recvmsg(&channel, &mut marker, &mut control, RecvFlags::empty()))?;
            if msg.bytes == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            match (byte[0], control.drain().next()) {
                (START, None) => return Ok(reservations),
                (SOCKET, Some(RecvAncillaryMessage::ScmRights(mut fds))) => {
                    let fd = fds.next().ok_or(io::ErrorKind::InvalidData)?;
                    // Receive before starting any runtime threads or children.
                    fcntl_setfd(&fd, FdFlags::CLOEXEC)?;
                    let socket = Socket::from(fd);
                    let addr = socket
                        .local_addr()?
                        .as_socket()
                        .ok_or(io::ErrorKind::InvalidData)?;
                    reservations
                        .ports
                        .entry(addr.port())
                        .or_default()
                        .push(socket);
                }
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::PortAllocator;
    use std::net::TcpListener;

    #[test]
    fn daemon_releases_each_process_independently() {
        let allocator = PortAllocator::new();
        allocator.set_enabled(true);
        let first = allocator.allocate("first", "http", 51730).unwrap();
        let second = allocator.allocate("second", "http", 51730).unwrap();
        let (tx, rx) = UnixStream::pair().unwrap();
        allocator.take_reservations().send_to_daemon(&tx).unwrap();
        let mut received = PortReservations::receive_from_launcher(rx).unwrap();

        for socket in received.ports.values().flatten() {
            assert!(
                rustix::io::fcntl_getfd(socket)
                    .unwrap()
                    .contains(FdFlags::CLOEXEC)
            );
        }
        let first_process = received.take_for(std::iter::once(first));
        assert!(TcpListener::bind(("127.0.0.1", first)).is_err());
        drop(first_process);
        TcpListener::bind(("127.0.0.1", first)).unwrap();
        assert!(TcpListener::bind(("127.0.0.1", second)).is_err());
        drop(received);
        TcpListener::bind(("127.0.0.1", second)).unwrap();
    }

    #[test]
    fn launcher_exit_does_not_authorize_startup() {
        let (tx, rx) = UnixStream::pair().unwrap();
        drop(tx);
        assert!(matches!(
            PortReservations::receive_from_launcher(rx),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof
        ));
    }
}
