//! Bounded binary transfers. Import is deliberately a single non-idempotent POST.
use super::{Client, Error};
use reqwest::{header, Method};
use seedbox_api::{BundleTransferQuery, Simulation, SimulationId, BUNDLE_MAX_BYTES};
use std::{future::Future, time::Duration};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

pub(crate) async fn cancellable<T>(
    cancelled: &impl Fn() -> bool,
    future: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::pin!(future);
    loop {
        if cancelled() {
            return Err(Error::Cancelled);
        }
        tokio::select! {
            result = &mut future => return result,
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }
}

fn validate_limit(max_bytes: u64) -> Result<(), Error> {
    if !(1..=BUNDLE_MAX_BYTES).contains(&max_bytes) {
        return Err(Error::Binary(
            "maxBytes must be between 1 and 68719476736".into(),
        ));
    }
    Ok(())
}

impl Client {
    /// Restore checkpoint inputs only. A caller then submits a new simulation.
    pub async fn import_checkpoint_bundle(
        &self,
        file: tokio::fs::File,
        max_bytes: u64,
        cancelled: impl Fn() -> bool,
    ) -> Result<seedbox_spec::definition::Definition, Error> {
        self.upload_bundle(
            file,
            max_bytes,
            cancelled,
            "/v1/checkpoint-bundles",
            seedbox_api::CHECKPOINT_CONTENT_TYPE,
        )
        .await
    }

    /// Download a complete checkpoint file, never a server-local asset reference.
    pub async fn export_checkpoint_bundle(
        &self,
        id: &SimulationId,
        checkpoint: &str,
        output: &mut tokio::fs::File,
        max_bytes: u64,
        cancelled: impl Fn() -> bool,
    ) -> Result<u64, Error> {
        validate_limit(max_bytes)?;
        let path = crate::simulation_path(id, &["checkpoints", checkpoint, "bundle"])?;
        let request = self
            .request(Method::GET, &path)
            .query(&BundleTransferQuery { max_bytes });
        let response = cancellable(&cancelled, async { Ok(request.send().await?) }).await?;
        self.binary(
            response,
            output,
            max_bytes,
            seedbox_api::CHECKPOINT_CONTENT_TYPE,
            None,
            &cancelled,
        )
        .await
    }

    async fn upload_bundle<T: serde::de::DeserializeOwned>(
        &self,
        mut file: tokio::fs::File,
        max_bytes: u64,
        cancelled: impl Fn() -> bool,
        endpoint: &str,
        content_type: &str,
    ) -> Result<T, Error> {
        validate_limit(max_bytes)?;
        cancellable(&cancelled, async {
            let metadata = file.metadata().await?;
            if !metadata.is_file() {
                return Err(Error::Binary("import requires a regular file".into()));
            }
            if metadata.len() > max_bytes {
                return Err(Error::Binary("bundle exceeds wire byte limit".into()));
            }
            file.rewind().await?;
            // Spool a stable, bounded snapshot so changing input files cannot bypass
            // the limit or produce a successful truncated upload.
            let mut spool = tokio::fs::File::from_std(tempfile::tempfile()?);
            let mut total = 0u64;
            let mut bytes = vec![0; 64 * 1024];
            loop {
                let count = file.read(&mut bytes).await?;
                if count == 0 {
                    break;
                }
                total = total
                    .checked_add(count as u64)
                    .filter(|n| *n <= max_bytes)
                    .ok_or_else(|| Error::Binary("bundle exceeds wire byte limit".into()))?;
                spool.write_all(&bytes[..count]).await?;
            }
            spool.flush().await?;
            spool.rewind().await?;
            let stream = futures_util::stream::try_unfold(spool, |mut file| async move {
                let mut bytes = vec![0; 64 * 1024];
                let count = file.read(&mut bytes).await?;
                if count == 0 {
                    return Ok::<_, std::io::Error>(None);
                }
                bytes.truncate(count);
                Ok(Some((bytes, file)))
            });
            let path = format!("{endpoint}?maxBytes={max_bytes}");
            self.post_stream(&path, content_type, total, stream)
                .await
                .map_err(|error| match error {
                    Error::Rejected { .. } => error,
                    other => Error::ImportUncertain(other.to_string()),
                })
        })
        .await
    }

    /// POST a streamed body over a connection whose socket this client makes,
    /// so that its send buffer can be raised (`widen_send_buffer`); reqwest
    /// offers no hook for the socket it connects.
    async fn post_stream<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        content_type: &str,
        length: u64,
        body: impl futures_util::Stream<Item = std::io::Result<Vec<u8>>> + Send + Sync + 'static,
    ) -> Result<T, Error> {
        use futures_util::TryStreamExt;
        use http_body_util::BodyExt;
        let socket = connect(&self.socket).await?;
        let failed = |e: hyper::Error| Error::Binary(e.to_string());
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(socket))
                .await
                .map_err(failed)?;
        let body = http_body_util::StreamBody::new(
            body.map_ok(|bytes| hyper::body::Frame::data(hyper::body::Bytes::from(bytes))),
        );
        let request = hyper::Request::post(path)
            .header(header::HOST, "seedbox.local")
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, length)
            .body(body)
            .map_err(|e| Error::Binary(e.to_string()))?;
        let exchange = async {
            let response = sender.send_request(request).await.map_err(failed)?;
            let success = response.status().is_success();
            let mut body = response.into_body();
            let mut bytes = Vec::new();
            while let Some(frame) = body.frame().await {
                if let Ok(chunk) = frame.map_err(failed)?.into_data() {
                    super::append_response(&mut bytes, &chunk)?;
                }
            }
            super::document(success, &bytes)
        };
        // The connection is driven here, so dropping this future (a
        // cancelled transfer) closes it. The exchange decides the result: a
        // connection that ends in the same poll that delivered the response
        // (a reply with `Connection: close`, or an early rejection whose
        // upload then fails to send) has left it in the exchange's channel,
        // and one that ended without a response fails the exchange.
        tokio::pin!(exchange, connection);
        tokio::select! {
            biased;
            result = &mut exchange => return result,
            _ = &mut connection => {}
        }
        exchange.await
    }

    pub async fn diagnostics(
        &self,
        id: &SimulationId,
        cancelled: impl Fn() -> bool,
    ) -> Result<seedbox_api::DiagnosticFiles, Error> {
        cancellable(
            &cancelled,
            self.document(self.request(Method::GET, &format!("/v1/simulations/{id}/diagnostics"))),
        )
        .await
    }

    /// Download raw retained evidence into a caller-owned unpublished file.
    pub async fn diagnostic_file(
        &self,
        id: &SimulationId,
        file: &seedbox_api::DiagnosticFile,
        output: &mut tokio::fs::File,
        max_bytes: u64,
        cancelled: impl Fn() -> bool,
    ) -> Result<u64, Error> {
        validate_limit(max_bytes)?;
        let request = self
            .request(
                Method::GET,
                &format!("/v1/simulations/{id}/diagnostics/file"),
            )
            .query(&seedbox_api::DiagnosticFileQuery {
                name: file.name.clone(),
                max_bytes,
            });
        let response = cancellable(&cancelled, async { Ok(request.send().await?) }).await?;
        if response.status().is_success() && response.content_length() != Some(file.size_bytes) {
            return Err(Error::Binary(
                "diagnostic size differs from metadata".into(),
            ));
        }
        self.binary(
            response,
            output,
            max_bytes,
            "application/octet-stream",
            Some(&file.sha256),
            &cancelled,
        )
        .await
    }

    /// Receive a binary response into `output`. Cancellation is checked here,
    /// not around the call, so a block write in flight on `output`'s
    /// duplicate descriptor has ended before this returns.
    async fn binary(
        &self,
        mut response: reqwest::Response,
        output: &mut tokio::fs::File,
        max_bytes: u64,
        content_type: &str,
        digest: Option<&str>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<u64, Error> {
        if !response.status().is_success() {
            return cancellable(cancelled, async {
                let _: Simulation = self.decode(response).await?;
                Err(Error::Binary("unexpected successful error response".into()))
            })
            .await;
        }
        if response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            != Some(content_type)
        {
            return Err(Error::Binary(format!("expected {content_type}")));
        }
        let length = response
            .content_length()
            .ok_or_else(|| Error::Binary("missing binary Content-Length".into()))?;
        if length > max_bytes {
            return Err(Error::Binary(
                "binary response exceeds wire byte limit".into(),
            ));
        }
        use sha2::{Digest, Sha256};
        let expected = if content_type == "application/octet-stream" {
            Some(
                response
                    .headers()
                    .get("x-seedbox-sha256")
                    .and_then(|v| v.to_str().ok())
                    .filter(|v| {
                        v.len() == 64
                            && v.bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    })
                    .ok_or_else(|| Error::Binary("missing diagnostic SHA-256".into()))?
                    .to_owned(),
            )
        } else {
            None
        };
        if expected.as_deref() != digest {
            return Err(Error::Binary(
                "diagnostic digest differs from metadata".into(),
            ));
        }
        let mut hash = Sha256::new();
        let mut total = 0;
        let mut blocks = Blocks::new(output, length).await?;
        let received = cancellable(cancelled, async {
            while let Some(bytes) = response.chunk().await? {
                total += bytes.len() as u64;
                if total > max_bytes || total > length {
                    return Err(Error::Binary(
                        "binary response exceeds declared limit".into(),
                    ));
                }
                if expected.is_some() {
                    hash.update(&bytes);
                }
                blocks.write(&bytes).await?;
            }
            Ok(())
        })
        .await;
        if let Err(error) = received {
            let _ = blocks.written().await;
            return Err(error);
        }
        // The last write is waited for whole, as on the error path, and a
        // cancellation that arrived meanwhile still wins over success.
        blocks.finish().await?;
        if cancelled() {
            return Err(Error::Cancelled);
        }
        if total != length {
            return Err(Error::Binary("truncated binary response".into()));
        }
        if expected.is_some_and(|expected| expected != hex::encode(hash.finalize())) {
            return Err(Error::Binary("diagnostic checksum mismatch".into()));
        }
        Ok(total)
    }
}

/// macOS gives a Unix stream socket 8 KiB buffers, and a sender has at most
/// its send buffer in flight: an upload would cross in 8 KiB pieces. Raise it;
/// a host limit below this size keeps that limit.
/// Connect to the server's socket for an upload, with its send buffer raised.
async fn connect(socket: &std::path::Path) -> Result<tokio::net::UnixStream, Error> {
    let connecting =
        |e: std::io::Error| Error::Binary(format!("connecting to {}: {e}", socket.display()));
    let socket = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::net::UnixStream::connect(socket),
    )
    .await
    .map_err(|_| connecting(std::io::ErrorKind::TimedOut.into()))?
    .map_err(connecting)?;
    widen_send_buffer(&socket);
    Ok(socket)
}

fn widen_send_buffer(socket: &tokio::net::UnixStream) {
    use std::os::fd::AsRawFd;
    const SIZE: libc::c_int = 4 * 1024 * 1024;
    // SAFETY: an open socket, and an option value of the size given. Linux
    // clamps a larger request to its host limit; macOS refuses one and keeps
    // the default. Either only costs speed.
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            std::ptr::from_ref(&SIZE).cast(),
            std::mem::size_of_val(&SIZE) as libc::socklen_t,
        );
    }
}

/// Received bytes reach the file in blocks of `BLOCK`, each written by one
/// blocking task while the next is received: one task round trip per block
/// rather than one per socket read.
struct Blocks {
    file: std::sync::Arc<std::fs::File>,
    block: Vec<u8>,
    /// The block being written. It stays here until its write has ended, so
    /// a wait for it that is dropped (cancellation) leaves it to the next.
    writing: Option<tokio::task::JoinHandle<std::io::Result<Vec<u8>>>>,
}

const BLOCK: usize = 4 * 1024 * 1024;

impl Blocks {
    /// Writes go through a duplicate descriptor, which shares `output`'s
    /// offset. A response of `length` bytes needs no larger buffer.
    async fn new(output: &tokio::fs::File, length: u64) -> Result<Self, Error> {
        Ok(Self {
            file: std::sync::Arc::new(output.try_clone().await?.into_std().await),
            block: Vec::with_capacity(BLOCK.min(usize::try_from(length).unwrap_or(BLOCK))),
            writing: None,
        })
    }

    async fn write(&mut self, mut bytes: &[u8]) -> Result<(), Error> {
        while !bytes.is_empty() {
            if self.block.capacity() == 0 {
                self.block.reserve_exact(BLOCK);
            }
            // Fill the block exactly, so it never outgrows its buffer.
            let take = bytes.len().min(BLOCK - self.block.len());
            self.block.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if self.block.len() == BLOCK {
                self.submit().await?;
            }
        }
        Ok(())
    }

    /// Wait for the block in flight, if any; its buffer comes back for reuse.
    async fn written(&mut self) -> Result<Option<Vec<u8>>, Error> {
        let Some(writing) = self.writing.as_mut() else {
            return Ok(None);
        };
        let result = writing.await;
        self.writing = None;
        Ok(Some(result.map_err(std::io::Error::other)??))
    }

    async fn submit(&mut self) -> Result<(), Error> {
        let spare = self.written().await?.unwrap_or_default();
        let mut block = std::mem::replace(&mut self.block, spare);
        let file = self.file.clone();
        self.writing = Some(tokio::task::spawn_blocking(move || {
            use std::io::Write;
            (&*file).write_all(&block)?;
            block.clear();
            Ok(block)
        }));
        Ok(())
    }

    async fn finish(mut self) -> Result<(), Error> {
        if !self.block.is_empty() {
            self.submit().await?;
        }
        self.written().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedbox_api::CHECKPOINT_CONTENT_TYPE;
    use std::{
        io::{BufRead, Read, Write},
        os::unix::net::UnixListener,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };

    fn headers(stream: &mut std::os::unix::net::UnixStream) -> usize {
        let mut reader = std::io::BufReader::new(stream);
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                if key.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                }
            }
        }
        // Consume the upload before simulating an uncertain post-acceptance drop.
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).unwrap();
        length
    }

    #[tokio::test]
    async fn download_streams_limits_content_type_truncation_and_digest_are_checked() {
        for response in [
            format!("HTTP/1.1 200 OK\r\nContent-Type: {CHECKPOINT_CONTENT_TYPE}\r\nContent-Length: 5\r\n\r\nhello"),
            format!("HTTP/1.1 200 OK\r\nContent-Type: {CHECKPOINT_CONTENT_TYPE}\r\nContent-Length: 6\r\n\r\nhello!"),
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 5\r\n\r\nhello".into(),
            format!("HTTP/1.1 200 OK\r\nContent-Type: {CHECKPOINT_CONTENT_TYPE}\r\nContent-Length: 5\r\n\r\nhi"),
        ] {
            let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
            let socket = root.path().join("api.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let valid = response.ends_with("hello") && response.contains(CHECKPOINT_CONTENT_TYPE);
            let thread = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap(); headers(&mut stream);
                stream.write_all(response.as_bytes()).unwrap();
            });
            let mut output = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
            let result = Client::connect_to(&socket).unwrap().export_checkpoint_bundle(&"k7m2p9qx".parse().unwrap(), "ckpt", &mut output, 5, || false).await;
            assert_eq!(result.is_ok(), valid, "{result:?}");
            if valid { output.rewind().await.unwrap(); let mut bytes = Vec::new(); output.read_to_end(&mut bytes).await.unwrap(); assert_eq!(bytes, b"hello"); }
            thread.join().unwrap();
        }
        let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let socket = root.path().join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let digest = "0".repeat(64);
        let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 5\r\nx-seedbox-sha256: {digest}\r\n\r\nhello");
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            headers(&mut stream);
            stream.write_all(response.as_bytes()).unwrap();
        });
        let mut output = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        let descriptor = seedbox_api::DiagnosticFile {
            name: "file".into(),
            sha256: digest,
            size_bytes: 5,
        };
        let error = Client::connect_to(&socket)
            .unwrap()
            .diagnostic_file(
                &"k7m2p9qx".parse().unwrap(),
                &descriptor,
                &mut output,
                5,
                || false,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("checksum mismatch"));
        thread.join().unwrap();
    }

    #[tokio::test]
    async fn downloads_larger_than_a_block_arrive_whole_and_short_ones_are_refused() {
        let body: Vec<u8> = (0..2 * BLOCK + 3).map(|i| (i % 251) as u8).collect();
        for (body, sent) in [
            (&body[..], body.len()),
            (&body[..2 * BLOCK], 2 * BLOCK),
            (&body[..], BLOCK + 1),
        ] {
            let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
            let socket = root.path().join("api.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let bytes = body.to_vec();
            let thread = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                headers(&mut stream);
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {CHECKPOINT_CONTENT_TYPE}\r\nContent-Length: {}\r\n\r\n", bytes.len()).unwrap();
                stream.write_all(&bytes[..sent]).unwrap();
            });
            let mut output = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
            let result = Client::connect_to(&socket)
                .unwrap()
                .export_checkpoint_bundle(
                    &"k7m2p9qx".parse().unwrap(),
                    "ckpt",
                    &mut output,
                    BUNDLE_MAX_BYTES,
                    || false,
                )
                .await;
            thread.join().unwrap();
            if sent < body.len() {
                assert!(result.is_err(), "a short body was accepted");
                continue;
            }
            assert_eq!(result.unwrap(), body.len() as u64);
            output.rewind().await.unwrap();
            let mut written = Vec::new();
            output.read_to_end(&mut written).await.unwrap();
            assert!(written == body, "the file differs from the body");
        }
    }

    #[tokio::test]
    async fn uploads_raise_their_socket_send_buffer() {
        use std::os::fd::AsRawFd;
        let send_buffer = |socket: &tokio::net::UnixStream| {
            let mut size: libc::c_int = 0;
            let mut length = std::mem::size_of_val(&size) as libc::socklen_t;
            // SAFETY: an open socket and an option buffer of the size given.
            let result = unsafe {
                libc::getsockopt(
                    socket.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    std::ptr::from_mut(&mut size).cast(),
                    &mut length,
                )
            };
            assert_eq!(result, 0);
            size
        };
        let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let path = root.path().join("api.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (default, _peer) = tokio::net::UnixStream::pair().unwrap();
        let before = send_buffer(&default);
        // The socket an upload is sent from, as `post_stream` connects it.
        let socket = connect(&path).await.unwrap();
        let _accepted = listener.accept().await.unwrap();
        let after = send_buffer(&socket);
        // macOS honours the size; Linux doubles it and caps it at wmem_max.
        if cfg!(target_os = "macos") {
            assert_eq!(after, 4 * 1024 * 1024);
        } else {
            assert!(after >= before, "{before} -> {after}");
        }
        // A failed connect names the server's socket, not a transfer file.
        drop(listener);
        let error = connect(&root.path().join("absent.sock")).await.unwrap_err();
        assert!(error.to_string().contains("absent.sock"), "{error}");
    }

    /// A reply to a fully read upload is the result even when the server then
    /// closes the connection, as a shutting-down server does: a rejection
    /// stays a rejection and an acceptance stays an acceptance.
    #[tokio::test]
    async fn an_upload_reply_followed_by_a_closed_connection_is_the_result() {
        let rejection = r#"{"code":"unavailable","message":"server shutting down"}"#;
        let accepted = r#"{"restored":true}"#;
        for (status, body, close) in [
            ("503 Service Unavailable", rejection, true),
            ("400 Bad Request", rejection, false),
            ("200 OK", accepted, true),
            ("200 OK", accepted, false),
        ] {
            let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
            let socket = root.path().join("api.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let thread = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                assert_eq!(headers(&mut stream), 5);
                let close = if close { "Connection: close\r\n" } else { "" };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{close}Content-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                // Then the stream is dropped.
            });
            let mut file = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
            file.write_all(b"hello").await.unwrap();
            let result = Client::connect_to(&socket)
                .unwrap()
                .upload_bundle::<serde_json::Value>(
                    file,
                    10,
                    || false,
                    "/v1/checkpoint-bundles",
                    CHECKPOINT_CONTENT_TYPE,
                )
                .await;
            thread.join().unwrap();
            if status.starts_with("200") {
                assert_eq!(result.unwrap(), serde_json::json!({"restored": true}));
            } else {
                let error = result.unwrap_err();
                assert!(
                    matches!(
                        &error,
                        Error::Rejected { message, .. } if message == "server shutting down"
                    ),
                    "{status}: {error}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_dropped_wait_leaves_the_block_write_to_the_next() {
        // A socket with nobody reading holds a block's write in flight.
        let (writer, mut reader) = std::os::unix::net::UnixStream::pair().unwrap();
        let output =
            tokio::fs::File::from_std(std::fs::File::from(std::os::fd::OwnedFd::from(writer)));
        let mut blocks = Blocks::new(&output, u64::MAX).await.unwrap();
        let block: Vec<u8> = (0..BLOCK).map(|i| (i % 251) as u8).collect();
        blocks.write(&block).await.unwrap();
        // The next block waits for that write; abandon the wait, as
        // cancellation does. The write must stay tracked, not detached.
        assert!(futures_util::FutureExt::now_or_never(blocks.write(&block)).is_none());
        assert!(blocks.writing.is_some(), "the write in flight was detached");
        let reading = std::thread::spawn(move || {
            let mut all = Vec::new();
            reader.read_to_end(&mut all).unwrap();
            all
        });
        assert!(blocks.written().await.unwrap().is_some());
        assert!(blocks.writing.is_none());
        drop(blocks);
        drop(output);
        assert!(reading.join().unwrap() == block, "not the first block once");
    }

    #[tokio::test]
    async fn a_cancelled_download_returns_after_its_block_write_ends() {
        let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let socket = root.path().join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (returned, client_returned) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            headers(&mut stream);
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {CHECKPOINT_CONTENT_TYPE}\r\nContent-Length: {}\r\n\r\n", 2 * BLOCK + 3).unwrap();
            stream.write_all(&vec![7; BLOCK + 1]).unwrap();
            // Stall until the client has returned.
            client_returned
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
        });
        let file = tempfile::tempfile().unwrap();
        let probe = file.try_clone().unwrap();
        let mut output = tokio::fs::File::from_std(file);
        // Cancel once the first block's write has begun to land.
        let result = Client::connect_to(&socket)
            .unwrap()
            .export_checkpoint_bundle(
                &"k7m2p9qx".parse().unwrap(),
                "ckpt",
                &mut output,
                BUNDLE_MAX_BYTES,
                || probe.metadata().unwrap().len() > 0,
            )
            .await;
        // Nothing still writes: the whole block is there, and only it.
        let length = probe.metadata().unwrap().len();
        returned.send(()).unwrap();
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        assert_eq!(length, BLOCK as u64);
        thread.join().unwrap();
    }

    #[tokio::test]
    async fn a_download_cancelled_during_its_last_write_is_cancelled() {
        let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let socket = root.path().join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            headers(&mut stream);
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {CHECKPOINT_CONTENT_TYPE}\r\nContent-Length: 5\r\n\r\nhello").unwrap();
        });
        let file = tempfile::tempfile().unwrap();
        let probe = file.try_clone().unwrap();
        let mut output = tokio::fs::File::from_std(file);
        // The whole body fits one partial block, so nothing reaches the file
        // before the response ends; cancel once that last write has landed.
        let result = Client::connect_to(&socket)
            .unwrap()
            .export_checkpoint_bundle(
                &"k7m2p9qx".parse().unwrap(),
                "ckpt",
                &mut output,
                BUNDLE_MAX_BYTES,
                || probe.metadata().unwrap().len() > 0,
            )
            .await;
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        assert_eq!(probe.metadata().unwrap().len(), 5);
        thread.join().unwrap();
    }

    #[tokio::test]
    async fn stalled_download_and_uncertain_import_are_cancellable_without_retry() {
        for import in [false, true] {
            let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
            let socket = root.path().join("api.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let cancelled = Arc::new(AtomicBool::new(false));
            let flag = cancelled.clone();
            let (returned, client_returned) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                assert_eq!(headers(&mut stream), if import { 5 } else { 0 });
                if !import {
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {CHECKPOINT_CONTENT_TYPE}\r\nContent-Length: 10\r\n\r\nhello").unwrap();
                }
                flag.store(true, Ordering::Release);
                // Keep the connection open until the client has returned; any
                // retry would already be queued on the listener by then.
                client_returned
                    .recv_timeout(Duration::from_secs(30))
                    .unwrap();
                listener.set_nonblocking(true).unwrap();
                assert!(
                    listener.accept().is_err(),
                    "uncertain import must not retry"
                );
            });
            let client = Client::connect_to(&socket).unwrap();
            let mut file = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
            let result = if import {
                file.write_all(b"hello").await.unwrap();
                file.rewind().await.unwrap();
                client
                    .import_checkpoint_bundle(file, 10, || cancelled.load(Ordering::Acquire))
                    .await
                    .map(|_| ())
            } else {
                client
                    .export_checkpoint_bundle(
                        &"k7m2p9qx".parse().unwrap(),
                        "ckpt",
                        &mut file,
                        10,
                        || cancelled.load(Ordering::Acquire),
                    )
                    .await
                    .map(|_| ())
            };
            returned.send(()).unwrap();
            assert!(matches!(result, Err(Error::Cancelled)));
            thread.join().unwrap();
        }
    }

    #[tokio::test]
    async fn stalled_diagnostics_metadata_headers_and_body_are_cancellable() {
        for stall_headers in [false, true] {
            let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
            let socket = root.path().join("api.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let cancelled = Arc::new(AtomicBool::new(false));
            let flag = cancelled.clone();
            let (returned, client_returned) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                assert_eq!(headers(&mut stream), 0);
                if !stall_headers {
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{").unwrap();
                }
                flag.store(true, Ordering::Release);
                // Hold the stalled connection until the client has returned.
                client_returned
                    .recv_timeout(Duration::from_secs(30))
                    .unwrap();
            });
            let client = Client::connect_to(&socket).unwrap();
            let result = tokio::time::timeout(
                Duration::from_secs(30),
                client.diagnostics(&"k7m2p9qx".parse().unwrap(), || {
                    cancelled.load(Ordering::Acquire)
                }),
            )
            .await
            .unwrap();
            returned.send(()).unwrap();
            assert!(matches!(result, Err(Error::Cancelled)));
            thread.join().unwrap();
        }
        let client =
            Client::connect_to(std::path::Path::new("/nonexistent-seedbox-test.sock")).unwrap();
        assert!(matches!(
            client
                .diagnostics(&"k7m2p9qx".parse().unwrap(), || true)
                .await,
            Err(Error::Cancelled)
        ));
    }

    #[tokio::test]
    async fn lost_import_response_is_uncertain_and_never_retried() {
        let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let socket = root.path().join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (returned, client_returned) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert_eq!(headers(&mut stream), 5);
            drop(stream);
            // Once the client has returned, any retry would already be queued.
            client_returned
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
            listener.set_nonblocking(true).unwrap();
            assert!(listener.accept().is_err());
        });
        let client = Client::connect_to(&socket).unwrap();
        let mut file = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        file.write_all(b"hello").await.unwrap();
        let error = client
            .import_checkpoint_bundle(file, 10, || false)
            .await
            .unwrap_err();
        returned.send(()).unwrap();
        assert!(matches!(error, Error::ImportUncertain(_)), "{error}");
        assert!(error.to_string().contains("inspect simulations"));
        thread.join().unwrap();
    }

    #[tokio::test]
    async fn upload_spool_limit_and_pre_cancel_fail_before_connecting() {
        let client =
            Client::connect_to(std::path::Path::new("/nonexistent-seedbox-test.sock")).unwrap();
        let mut file = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        file.write_all(b"oversized").await.unwrap();
        file.rewind().await.unwrap();
        let error = client
            .import_checkpoint_bundle(file, 1, || false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("wire byte limit"));
        let file = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        assert!(matches!(
            client.import_checkpoint_bundle(file, 1, || true).await,
            Err(Error::Cancelled)
        ));
        let mut file = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        assert!(matches!(
            client
                .export_checkpoint_bundle(
                    &"k7m2p9qx".parse().unwrap(),
                    "ckpt",
                    &mut file,
                    0,
                    || false
                )
                .await,
            Err(Error::Binary(_))
        ));
        assert!(matches!(
            client
                .export_checkpoint_bundle(
                    &"k7m2p9qx".parse().unwrap(),
                    "ckpt",
                    &mut file,
                    BUNDLE_MAX_BYTES + 1,
                    || false
                )
                .await,
            Err(Error::Binary(_))
        ));
    }

    #[tokio::test]
    async fn export_checkpoint_bundle_encodes_checkpoint_as_a_single_path_component() {
        let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let socket = root.path().join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(&stream);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {CHECKPOINT_CONTENT_TYPE}\r\nContent-Length: 5\r\n\r\nhello"
            )
            .unwrap();
            request_line
        });
        let mut output = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        let written = Client::connect_to(&socket)
            .unwrap()
            .export_checkpoint_bundle(
                &"k7m2p9qx".parse().unwrap(),
                "../a/b c?x=1#frag",
                &mut output,
                5,
                || false,
            )
            .await
            .unwrap();
        assert_eq!(written, 5);
        let request_line = thread.join().unwrap();
        assert_eq!(
            request_line,
            "GET /v1/simulations/k7m2p9qx/checkpoints/..%2Fa%2Fb%20c%3Fx=1%23frag/bundle?maxBytes=5 HTTP/1.1\r\n"
        );
    }
}
