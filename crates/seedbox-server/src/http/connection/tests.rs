use super::*;

fn send_buffer(socket: BorrowedFd<'_>) -> libc::c_int {
    let mut size: libc::c_int = 0;
    let mut length = std::mem::size_of_val(&size) as libc::socklen_t;
    // SAFETY: an open socket, and an option buffer of the length given.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            std::ptr::from_mut(&mut size).cast(),
            &mut length,
        )
    };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    size
}

#[test]
fn a_widened_send_buffer_takes_effect() {
    let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let before = send_buffer(socket.as_fd());
    widen_send_buffer(socket.as_fd()).unwrap();
    let after = send_buffer(socket.as_fd());
    assert!(after > before, "{before} -> {after}");
    // macOS's default limit (kern.ipc.maxsockbuf, 8 MiB) admits the size.
    #[cfg(target_os = "macos")]
    assert_eq!(after, SEND_BUFFER);
}
