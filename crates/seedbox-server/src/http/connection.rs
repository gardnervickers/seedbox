//! The accepted connection a request arrived on, for handlers that tune its
//! socket. `serve` attaches it to every request; a router served without it
//! leaves sockets at their defaults.
#[cfg(test)]
mod tests;
use std::{
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    sync::Arc,
};

#[derive(Clone)]
pub struct Connection(Option<Arc<OwnedFd>>);

impl
    axum::extract::connect_info::Connected<
        axum::serve::IncomingStream<'_, tokio::net::UnixListener>,
    > for Connection
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, tokio::net::UnixListener>) -> Self {
        Self(stream.io().as_fd().try_clone_to_owned().ok().map(Arc::new))
    }
}

/// The send buffer a checkpoint file download gets.
const SEND_BUFFER: libc::c_int = 4 * 1024 * 1024;

impl Connection {
    /// macOS gives a Unix stream socket an 8 KiB send buffer, and a sender
    /// has at most its send buffer in flight: a 14 GB checkpoint file would
    /// cross in 1.7 million reads. Raise this connection's send buffer for
    /// such a download. Only that: a stalled reader of logs or events must
    /// still hold the server back at the default buffer, so the download's
    /// response closes the connection rather than leave it for reuse.
    ///
    /// Linux clamps a larger request to its host limit (`net.core.wmem_max`);
    /// macOS refuses one above `kern.ipc.maxsockbuf` and keeps the default.
    /// Either only costs speed, so a refusal is ignored.
    pub(super) fn widen_send_buffer(&self) {
        if let Some(socket) = &self.0 {
            let _ = widen_send_buffer(socket.as_fd());
        }
    }
}

fn widen_send_buffer(socket: BorrowedFd<'_>) -> std::io::Result<()> {
    // SAFETY: an open socket, and an option value of the size given.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            std::ptr::from_ref(&SEND_BUFFER).cast(),
            std::mem::size_of_val(&SEND_BUFFER) as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
