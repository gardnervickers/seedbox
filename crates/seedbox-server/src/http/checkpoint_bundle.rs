//! Portable checkpoint files, independent of the source server catalogue.
//!
//! Neither direction spools the file: export streams objects from the store
//! behind an exact Content-Length, and import feeds the request body to the
//! archive reader as it arrives. Blocking work exchanges blocks of `BLOCK`
//! bytes with the connection, never one task round trip per socket read.
use super::*;
use std::io::{self, Read, Write};
use tokio::sync::{mpsc, oneshot};

const BLOCK: usize = 1024 * 1024;
/// Blocks in flight between the connection and the blocking side.
const QUEUE: usize = 4;
/// How often a side waiting on the other checks for cancellation: a client
/// that stops reading or sending must not hold a blocking thread through a
/// server shutdown. `serve` polls shutdown at the same interval.
const WAKE: std::time::Duration = std::time::Duration::from_millis(50);

struct Cancel(seedbox_application::execution::CancellationToken);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Wait in the blocking side for `future`, giving up once `cancellation` is set.
fn wait<T>(
    runtime: &tokio::runtime::Handle,
    cancellation: &seedbox_application::execution::CancellationToken,
    mut future: impl std::future::Future<Output = T> + Unpin,
) -> io::Result<T> {
    loop {
        if cancellation.is_cancelled() {
            return Err(io::Error::other("checkpoint transfer cancelled"));
        }
        if let Ok(value) = runtime.block_on(tokio::time::timeout(WAKE, &mut future)) {
            return Ok(value);
        }
    }
}

/// Resolve once `cancellation` is set.
async fn cancelled(cancellation: &seedbox_application::execution::CancellationToken) {
    while !cancellation.is_cancelled() {
        tokio::time::sleep(WAKE).await;
    }
}

/// The response body's side of an export: each write is a whole block.
struct Blocks {
    sender: mpsc::Sender<io::Result<Vec<u8>>>,
    runtime: tokio::runtime::Handle,
    cancellation: seedbox_application::execution::CancellationToken,
}
impl Write for Blocks {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let permit = wait(
            &self.runtime,
            &self.cancellation,
            Box::pin(self.sender.reserve()),
        )?
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "export response closed"))?;
        permit.send(Ok(bytes.to_vec()));
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) async fn export(
    State(state): State<ApiState>,
    connection: Option<axum::Extension<axum::extract::ConnectInfo<Connection>>>,
    id: Result<Path<(SimulationId, String)>, PathRejection>,
    query: Result<Query<seedbox_api::BundleTransferQuery>, QueryRejection>,
) -> Result<Response, HttpError> {
    let Path((id, checkpoint)) = id.map_err(|e| HttpError::invalid(e.body_text()))?;
    let mut options = bundle_options(query)?;
    options.cancellation = state.shutdown.owned();
    let execution = state.execution.ok_or_else(|| {
        HttpError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::Unavailable,
            "execution service unavailable",
        )
    })?;
    // Dropping the connection, before or during the body, cooperatively
    // cancels the blocking writer.
    let cancel = Cancel(options.cancellation.clone());
    let (length, declared) = oneshot::channel();
    let (blocks, body) = mpsc::channel(QUEUE);
    let runtime = tokio::runtime::Handle::current();
    let writer = tokio::task::spawn_blocking(move || {
        let failed = blocks.clone();
        let cancellation = options.cancellation.clone();
        let result = execution.export_checkpoint_bundle(&id, &checkpoint, &options, |size| {
            length
                .send(size)
                .map_err(|_| io::Error::other("checkpoint export cancelled"))?;
            let blocks = Blocks {
                sender: blocks,
                runtime,
                cancellation,
            };
            Ok(io::BufWriter::with_capacity(BLOCK, blocks))
        });
        // After the headers an error can only end the body short, which the
        // client refuses as truncated. A full queue ends it short as well.
        if let Err(error) = &result {
            let _ = failed.try_send(Err(io::Error::other(error.to_string())));
        }
        result
    });
    let Ok(size) = declared.await else {
        writer
            .await
            .map_err(|e| HttpError::internal(e.to_string()))??;
        return Err(HttpError::internal(
            "checkpoint export ended before its length",
        ));
    };
    // Only a download that goes ahead gets the wider send buffer, and its
    // connection closes after it so no later request inherits the buffer.
    if let Some(axum::Extension(axum::extract::ConnectInfo(connection))) = connection {
        connection.widen_send_buffer();
    }
    let stream = futures_util::stream::unfold((body, cancel), |(mut body, cancel)| async move {
        let block = body.recv().await?;
        Some((block, (body, cancel)))
    });
    Ok((
        [
            (
                axum::http::header::CONTENT_TYPE,
                seedbox_api::CHECKPOINT_CONTENT_TYPE.to_owned(),
            ),
            (axum::http::header::CONTENT_LENGTH, size.to_string()),
            (axum::http::header::CONNECTION, "close".to_owned()),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

/// The request body as a blocking reader. An empty block marks its end; a
/// closed queue without one is an upload that ended early.
struct Upload {
    blocks: mpsc::Receiver<io::Result<Vec<u8>>>,
    runtime: tokio::runtime::Handle,
    cancellation: seedbox_application::execution::CancellationToken,
    block: Vec<u8>,
    offset: usize,
    ended: bool,
}
impl Read for Upload {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        while self.offset == self.block.len() {
            if self.ended {
                return Ok(0);
            }
            match wait(
                &self.runtime,
                &self.cancellation,
                Box::pin(self.blocks.recv()),
            )? {
                Some(Ok(block)) => {
                    self.ended = block.is_empty();
                    self.block = block;
                    self.offset = 0;
                }
                Some(Err(error)) => return Err(error),
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "upload ended before its last byte",
                    ))
                }
            }
        }
        let count = bytes.len().min(self.block.len() - self.offset);
        bytes[..count].copy_from_slice(&self.block[self.offset..][..count]);
        self.offset += count;
        Ok(count)
    }
}

pub(super) async fn import(
    State(state): State<ApiState>,
    query: Result<Query<seedbox_api::BundleTransferQuery>, QueryRejection>,
    headers: axum::http::HeaderMap,
    body: axum::body::Body,
) -> Result<(StatusCode, Json<seedbox_spec::definition::Definition>), HttpError> {
    use futures_util::StreamExt;
    let mut options = bundle_options(query)?;
    options.cancellation = state.shutdown.owned();
    let _cancel = Cancel(options.cancellation.clone());
    if headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        != Some(seedbox_api::CHECKPOINT_CONTENT_TYPE)
    {
        return Err(HttpError::invalid(
            "expected application/vnd.seedbox.checkpoint+tar body",
        ));
    }
    let execution = state.execution.ok_or_else(|| {
        HttpError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::Unavailable,
            "execution service unavailable",
        )
    })?;
    let max_bytes = options.max_bytes;
    let (blocks, upload) = mpsc::channel(QUEUE);
    let cancellation = options.cancellation.clone();
    let upload = Upload {
        blocks: upload,
        runtime: tokio::runtime::Handle::current(),
        cancellation: cancellation.clone(),
        block: Vec::new(),
        offset: 0,
        ended: false,
    };
    let reader =
        tokio::task::spawn_blocking(move || execution.import_checkpoint_bundle(upload, &options));
    let mut stream = body.into_data_stream();
    let mut block = Vec::with_capacity(BLOCK);
    let mut total = 0u64;
    // Once the reader stops early (an invalid archive), the rest of the body
    // is read and dropped, so the client gets the reader's error as a
    // response rather than a closed connection.
    let mut reading = true;
    // A client that stops sending must not hold the request through a server
    // shutdown.
    let shutdown = cancelled(&cancellation);
    tokio::pin!(shutdown);
    let received: Result<(), HttpError> = async {
        loop {
            let bytes = tokio::select! {
                bytes = stream.next() => bytes,
                () = &mut shutdown => {
                    return Err(HttpError::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        ErrorCode::Unavailable,
                        "server shutting down",
                    ))
                }
            };
            let Some(bytes) = bytes else { break };
            let bytes = bytes.map_err(|e| HttpError::invalid(e.to_string()))?;
            total = total
                .checked_add(bytes.len() as u64)
                .filter(|total| *total <= max_bytes)
                .ok_or_else(|| HttpError::invalid("bundle exceeds wire byte limit"))?;
            if reading {
                block.extend_from_slice(&bytes);
                if block.len() >= BLOCK {
                    let full = std::mem::replace(&mut block, Vec::with_capacity(BLOCK));
                    reading = blocks.send(Ok(full)).await.is_ok();
                }
            }
        }
        if reading && !block.is_empty() {
            reading = blocks.send(Ok(block)).await.is_ok();
        }
        if reading {
            let _ = blocks.send(Ok(Vec::new())).await;
        }
        Ok(())
    }
    .await;
    if let Err(error) = received {
        let _ = blocks
            .send(Err(io::Error::other(error.error.message.clone())))
            .await;
        drop(blocks);
        let _ = reader.await;
        return Err(error);
    }
    drop(blocks);
    let resource = reader
        .await
        .map_err(|e| HttpError::internal(e.to_string()))??;
    Ok((StatusCode::OK, Json(resource)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedbox_application::execution::CancellationToken;

    /// A side waiting on the other returns once the transfer is cancelled,
    /// whether cancellation comes first or while it waits.
    #[tokio::test]
    async fn a_wait_returns_when_cancelled() {
        for cancel_first in [true, false] {
            let cancellation = CancellationToken::default();
            if cancel_first {
                cancellation.cancel();
            }
            let (polled, waiting) = oneshot::channel();
            let runtime = tokio::runtime::Handle::current();
            let token = cancellation.clone();
            let side = tokio::task::spawn_blocking(move || {
                // Never ready; says so once it is being waited on.
                let mut polled = Some(polled);
                let pending = std::future::poll_fn(move |_| {
                    if let Some(polled) = polled.take() {
                        let _ = polled.send(());
                    }
                    std::task::Poll::<()>::Pending
                });
                wait(&runtime, &token, Box::pin(pending)).is_err()
            });
            if !cancel_first {
                waiting.await.unwrap();
                cancellation.cancel();
            }
            assert!(side.await.unwrap());
        }
    }

    /// The export's writer, facing a full queue because the client stopped
    /// reading, and the import's reader, facing an empty one because it
    /// stopped sending, both wait through `wait`, so a cancelled transfer
    /// ends them without queueing anything.
    #[tokio::test]
    async fn blocked_transfer_sides_return_when_cancelled() {
        let cancellation = CancellationToken::default();
        let (sender, mut receiver) = mpsc::channel(1);
        sender.send(Ok(vec![1])).await.unwrap();
        let mut blocks = Blocks {
            sender,
            runtime: tokio::runtime::Handle::current(),
            cancellation: cancellation.clone(),
        };
        let (_sender, empty) = mpsc::channel(1);
        let mut upload = Upload {
            blocks: empty,
            runtime: tokio::runtime::Handle::current(),
            cancellation: cancellation.clone(),
            block: Vec::new(),
            offset: 0,
            ended: false,
        };
        cancellation.cancel();
        let sides = tokio::task::spawn_blocking(move || {
            (
                blocks.write(b"x").is_err(),
                upload.read(&mut [0; 8]).is_err(),
            )
        });
        assert_eq!(sides.await.unwrap(), (true, true));
        assert_eq!(receiver.recv().await.unwrap().unwrap(), vec![1]);
        assert!(receiver.try_recv().is_err(), "nothing was queued");
    }
}
