//! Portable checkpoint files, independent of the source server catalogue.
use super::*;

struct Cancel(seedbox_application::execution::CancellationToken);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(super) async fn export(
    State(state): State<ApiState>,
    connection: Option<axum::Extension<axum::extract::ConnectInfo<Connection>>>,
    id: Result<Path<(SimulationId, String)>, PathRejection>,
    query: Result<Query<seedbox_api::BundleTransferQuery>, QueryRejection>,
) -> Result<Response, HttpError> {
    use std::io::{Seek, SeekFrom};
    use tokio::io::AsyncReadExt;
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
    // Dropping a connection while spooling cooperatively cancels the blocking
    // writer. Once prepared, the response owns its anonymous spool file.
    let _cancel = Cancel(options.cancellation.clone());
    let (file, size) = tokio::task::spawn_blocking(move || -> Result<_, HttpError> {
        let mut file = tempfile::tempfile().map_err(|e| HttpError::internal(e.to_string()))?;
        execution.export_checkpoint_bundle(&id, &checkpoint, &mut file, &options)?;
        let size = file
            .metadata()
            .map_err(|e| HttpError::internal(e.to_string()))?
            .len();
        file.seek(SeekFrom::Start(0))
            .map_err(|e| HttpError::internal(e.to_string()))?;
        Ok((tokio::fs::File::from_std(file), size))
    })
    .await
    .map_err(|e| HttpError::internal(e.to_string()))??;
    // Only a download that goes ahead gets the wider send buffer, and its
    // connection closes after it so no later request inherits the buffer.
    if let Some(axum::Extension(axum::extract::ConnectInfo(connection))) = connection {
        connection.widen_send_buffer();
    }
    let stream = futures_util::stream::try_unfold(file, |mut file| async move {
        let mut bytes = vec![0; 64 * 1024];
        let count = file.read(&mut bytes).await?;
        if count == 0 {
            return Ok::<_, std::io::Error>(None);
        }
        bytes.truncate(count);
        Ok(Some((bytes, file)))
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

pub(super) async fn import(
    State(state): State<ApiState>,
    query: Result<Query<seedbox_api::BundleTransferQuery>, QueryRejection>,
    headers: axum::http::HeaderMap,
    body: axum::body::Body,
) -> Result<(StatusCode, Json<seedbox_spec::definition::Definition>), HttpError> {
    use futures_util::StreamExt;
    use std::io::{Seek, Write};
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
    // Received bytes reach the spool in blocks of `BLOCK`, one blocking write
    // each, rather than one blocking-pool round trip per socket read.
    const BLOCK: usize = 4 * 1024 * 1024;
    let write = |mut file: std::fs::File, block: Vec<u8>| async move {
        tokio::task::spawn_blocking(move || file.write_all(&block).map(|()| file))
            .await
            .map_err(|e| HttpError::internal(e.to_string()))?
            .map_err(|e| HttpError::internal(e.to_string()))
    };
    let mut file = tempfile::tempfile().map_err(|e| HttpError::internal(e.to_string()))?;
    let mut block = Vec::with_capacity(BLOCK);
    let mut stream = body.into_data_stream();
    let mut total = 0u64;
    while let Some(bytes) = stream.next().await {
        let bytes = bytes.map_err(|e| HttpError::invalid(e.to_string()))?;
        total = total
            .checked_add(bytes.len() as u64)
            .filter(|total| *total <= options.max_bytes)
            .ok_or_else(|| HttpError::invalid("bundle exceeds wire byte limit"))?;
        block.extend_from_slice(&bytes);
        if block.len() >= BLOCK {
            let full = std::mem::replace(&mut block, Vec::with_capacity(BLOCK));
            file = write(file, full).await?;
        }
    }
    let mut file = write(file, block).await?;
    file.rewind()
        .map_err(|e| HttpError::internal(e.to_string()))?;
    let resource =
        tokio::task::spawn_blocking(move || execution.import_checkpoint_bundle(file, &options))
            .await
            .map_err(|e| HttpError::internal(e.to_string()))??;
    Ok((StatusCode::OK, Json(resource)))
}
