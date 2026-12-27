//! Local transport only. The executable decides whether to start a server;
//! connection failures never launch processes or silently change endpoints.
#![cfg(unix)]
mod sse;
mod transfers;
pub use sse::{CheckpointExportStream, LogStream};
pub use sse::{EventStream, FrameStream, SimulationStream};

use reqwest::{Method, RequestBuilder};
use seedbox_api::{ApiError, ServerInfo, Simulation, SimulationId, SimulationList, SubmitRequest};
use serde::de::DeserializeOwned;
use std::{path::Path, time::Duration};

const RESPONSE_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "transfer cancelled; an uploaded import may still complete; do not retry automatically"
    )]
    Cancelled,
    #[error("import result uncertain: {0}; upload may have been accepted; inspect simulations before importing again")]
    ImportUncertain(String),
    #[error("binary transfer: {0}")]
    Binary(String),
    #[error("transfer file: {0}")]
    Io(#[from] std::io::Error),
    #[error("server stream: {0}")]
    Stream(String),
    #[error("request randomness unavailable: {0}")]
    Random(String),
    #[error("server connection: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("server request: {0}")]
    Request(serde_json::Error),
    #[error("server response: {0}")]
    Protocol(#[from] serde_json::Error),
    #[error("server response exceeds {RESPONSE_LIMIT} bytes")]
    ResponseTooLarge,
    #[error("server rejected request ({code:?}): {message}")]
    Rejected {
        code: seedbox_api::ErrorCode,
        message: String,
    },
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    socket: std::path::PathBuf,
}

impl Client {
    pub fn request_id() -> Result<String, Error> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|e| Error::Random(e.to_string()))?;
        Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }
    pub fn connect_to(socket: &Path) -> Result<Self, Error> {
        Ok(Self {
            http: reqwest::Client::builder()
                .unix_socket(socket.to_owned())
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(2))
                .build()?,
            socket: socket.to_owned(),
        })
    }

    /// Explain resident execution reservations and queued work.
    pub async fn capacity(&self) -> Result<seedbox_api::ExecutionCapacity, Error> {
        self.document(self.request(Method::GET, "/v1/capacity"))
            .await
    }

    pub async fn info(&self) -> Result<ServerInfo, Error> {
        self.document(self.request(Method::GET, "/v1")).await
    }

    pub async fn submit(&self, request: &SubmitRequest) -> Result<Simulation, Error> {
        self.document(self.json_request("/v1/simulations", request)?)
            .await
    }

    /// Submit a saved self-contained simulation document as a new immutable run.
    pub async fn submit_definition(
        &self,
        document: &serde_json::Value,
        start_paused: bool,
    ) -> Result<Simulation, Error> {
        let mut options: seedbox_api::ExecutionOptions = serde_json::from_value(
            document
                .get("options")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
        )?;
        options.start_paused = start_paused;
        let mut metadata = serde_json::Map::new();
        for key in ["name", "labels", "annotations"] {
            if let Some(value) = document.get("metadata").and_then(|m| m.get(key)) {
                metadata.insert(key.into(), value.clone());
            }
        }
        let request = serde_json::json!({
            "requestId": Self::request_id()?,
            "spec": document["spec"],
            "metadata": metadata,
            "options": options,
        });
        let request: SubmitRequest = serde_json::from_value(request)?;
        self.submit(&request).await
    }

    /// Export a checkpoint as a complete simulation definition with binary assets.
    /// Export has no total-duration deadline, but fails after 30 seconds without
    /// a complete progress event or keepalive while waiting. Dropping this future cancels its
    /// request-owned work without changing the source simulation/checkpoint.
    pub async fn checkpoint_definition(
        &self,
        id: &SimulationId,
        checkpoint: &str,
    ) -> Result<Simulation, Error> {
        use futures_util::StreamExt;
        let mut updates = self.checkpoint_export(id, checkpoint).await?;
        while let Some(update) = updates.next().await {
            match update? {
                seedbox_api::CheckpointExport::Progress { .. } => {}
                seedbox_api::CheckpointExport::Completed { simulation } => return Ok(*simulation),
                seedbox_api::CheckpointExport::Failed { error } => {
                    return Err(Error::Rejected {
                        code: error.code,
                        message: error.message,
                    })
                }
            }
        }
        Err(Error::Stream(
            "checkpoint export ended without a terminal record".into(),
        ))
    }

    /// Observe a request-owned checkpoint export, with bounded/coalesced progress
    /// and a terminal completed definition or structured error. There is no total
    /// duration deadline; 30 seconds waiting without a complete event or keepalive
    /// fails with a stalled-export error. Caller work between yielded events does
    /// not consume the next wait budget. Dropping the stream cancels only this export.
    pub async fn checkpoint_export(
        &self,
        id: &SimulationId,
        checkpoint: &str,
    ) -> Result<CheckpointExportStream, Error> {
        let path = simulation_path(id, &["checkpoints", checkpoint, "definition"])?;
        let response = self.event_response(&path).await?;
        Ok(sse::checkpoint_exports(response))
    }

    /// Derive a new simulation using server-owned source inputs and selected entries.
    pub async fn derive(
        &self,
        source: &SimulationId,
        request: &seedbox_api::DeriveRequest,
    ) -> Result<Simulation, Error> {
        self.document(
            self.request(Method::POST, &format!("/v1/simulations/{source}/derive"))
                .json(request),
        )
        .await
    }

    pub async fn submit_seeds(
        &self,
        request: &seedbox_api::SeedRangeRequest,
    ) -> Result<seedbox_api::SeedRangeStatus, Error> {
        self.document(self.json_request("/v1/seed-ranges", request)?)
            .await
    }
    pub async fn seed_range(
        &self,
        id: &SimulationId,
    ) -> Result<seedbox_api::SeedRangeStatus, Error> {
        self.document(self.request(Method::GET, &format!("/v1/simulations/{id}/seeds")))
            .await
    }
    pub async fn stop_seeds(
        &self,
        id: &SimulationId,
    ) -> Result<seedbox_api::SeedRangeStatus, Error> {
        self.document(self.request(Method::POST, &format!("/v1/simulations/{id}/seeds/stop")))
            .await
    }

    pub async fn compare(
        &self,
        baseline: &SimulationId,
        simulation: &SimulationId,
    ) -> Result<seedbox_api::SimulationComparison, Error> {
        self.document(self.request(
            Method::GET,
            &format!("/v1/simulations/{baseline}/compare/{simulation}"),
        ))
        .await
    }

    pub async fn describe(&self, id: &SimulationId) -> Result<Simulation, Error> {
        self.document(self.request(Method::GET, &format!("/v1/simulations/{id}")))
            .await
    }

    pub async fn timeline(&self, id: &SimulationId) -> Result<seedbox_api::FaultTimeline, Error> {
        self.document(self.request(Method::GET, &format!("/v1/simulations/{id}/timeline")))
            .await
    }

    pub async fn checkpoints(
        &self,
        id: &SimulationId,
    ) -> Result<Vec<seedbox_api::ControlReceipt>, Error> {
        self.document(self.request(Method::GET, &format!("/v1/simulations/{id}/checkpoints")))
            .await
    }

    pub async fn delete(&self, id: &SimulationId) -> Result<serde_json::Value, Error> {
        self.document(self.request(Method::DELETE, &format!("/v1/simulations/{id}")))
            .await
    }

    pub async fn stop(&self, id: &SimulationId) -> Result<Simulation, Error> {
        self.document(self.request(Method::POST, &format!("/v1/simulations/{id}/stop")))
            .await
    }

    pub async fn watch(&self, id: &SimulationId) -> Result<SimulationStream, Error> {
        Ok(sse::simulations(
            self.event_response(&format!("/v1/simulations/{id}/watch"))
                .await?,
        ))
    }

    /// Server-owned schemas with current machine, link and heal target choices.
    pub async fn fault_types(
        &self,
        id: &SimulationId,
    ) -> Result<seedbox_api::FaultCatalogue, Error> {
        self.document(self.request(Method::GET, &format!("/v1/simulations/{id}/fault-types")))
            .await
    }

    /// Explain an action without preparing it or allocating a fault ID.
    pub async fn preview_fault(
        &self,
        id: &SimulationId,
        action: &serde_json::Value,
    ) -> Result<seedbox_api::FaultPreview, Error> {
        self.document(
            self.request(Method::POST, &format!("/v1/simulations/{id}/fault-preview"))
                .json(&serde_json::json!({"action": action})),
        )
        .await
    }

    /// Submit a control. Callers that present schema-generated actions without
    /// decoding them locally use `serde_json::Value` for both documents.
    pub async fn request_control<T: DeserializeOwned>(
        &self,
        id: &SimulationId,
        request: &impl serde::Serialize,
    ) -> Result<T, Error> {
        self.document(
            self.request(Method::POST, &format!("/v1/simulations/{id}/controls"))
                .json(request),
        )
        .await
    }

    pub async fn control_receipt<T: DeserializeOwned>(
        &self,
        id: &SimulationId,
        request_id: &str,
    ) -> Result<T, Error> {
        let path = simulation_path(id, &["controls", request_id])?;
        self.document(self.request(Method::GET, &path)).await
    }

    pub async fn playback(
        &self,
        id: &SimulationId,
    ) -> Result<seedbox_api::PlaybackObservation, Error> {
        self.document(self.request(Method::GET, &format!("/v1/simulations/{id}/playback")))
            .await
    }

    /// Retained event history, then live events until the simulation completes.
    pub async fn events(&self, id: &SimulationId) -> Result<EventStream, Error> {
        self.events_with(id, true).await
    }

    /// Without `follow`, the stream ends after the retained history.
    pub async fn events_with(&self, id: &SimulationId, follow: bool) -> Result<EventStream, Error> {
        Ok(sse::events(
            self.event_response(&format!(
                "/v1/simulations/{id}/events{}",
                follow_query(follow)
            ))
            .await?,
        ))
    }

    /// The world's machines, links and faults as the server has observed them.
    pub async fn world(&self, id: &SimulationId) -> Result<seedbox_api::WorldState, Error> {
        self.document(self.request(Method::GET, &format!("/v1/simulations/{id}/world")))
            .await
    }

    /// Routed frames from now on. Batches lost by a slow reader are reported as gaps.
    pub async fn frames(&self, id: &SimulationId) -> Result<FrameStream, Error> {
        Ok(sse::frames(
            self.event_response(&format!("/v1/simulations/{id}/frames"))
                .await?,
        ))
    }

    pub async fn all_logs(&self, id: &SimulationId) -> Result<LogStream, Error> {
        self.all_logs_with(id, true).await
    }

    /// Without `follow`, the stream ends after the retained history.
    pub async fn all_logs_with(&self, id: &SimulationId, follow: bool) -> Result<LogStream, Error> {
        Ok(sse::logs(
            self.event_response(&format!(
                "/v1/simulations/{id}/logs{}",
                follow_query(follow)
            ))
            .await?,
        ))
    }

    pub async fn logs(&self, id: &SimulationId, machine: &str) -> Result<LogStream, Error> {
        self.logs_with(id, machine, true).await
    }

    /// Without `follow`, the stream ends after the retained history.
    pub async fn logs_with(
        &self,
        id: &SimulationId,
        machine: &str,
        follow: bool,
    ) -> Result<LogStream, Error> {
        let path = simulation_path(id, &["logs", machine])?;
        Ok(sse::logs(
            self.event_response(&format!("{path}{}", follow_query(follow)))
                .await?,
        ))
    }

    async fn event_response(&self, path: &str) -> Result<reqwest::Response, Error> {
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            self.request(Method::GET, path)
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .send(),
        )
        .await
        .map_err(|_| Error::Stream("timed out waiting for watch headers".into()))??;
        if !response.status().is_success() {
            let _: Simulation = self.decode(response).await?;
            return Err(Error::Stream("unexpected successful error response".into()));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if content_type.split(';').next() != Some("text/event-stream") {
            return Err(Error::Stream("expected text/event-stream".into()));
        }
        Ok(response)
    }

    pub async fn list(&self, after: Option<&SimulationId>) -> Result<SimulationList, Error> {
        let mut request = self.request(Method::GET, "/v1/simulations");
        if let Some(id) = after {
            request = request.query(&[("after", id.as_str())]);
        }
        self.document(request).await
    }

    fn json_request(
        &self,
        path: &str,
        value: &impl serde::Serialize,
    ) -> Result<RequestBuilder, Error> {
        let body = serde_json::to_vec(value).map_err(Error::Request)?;
        Ok(self
            .request(Method::POST, path)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body))
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        // The authority is syntactic only; every connection uses the explicit
        // Unix socket, with ambient proxies and redirects disabled.
        self.http
            .request(method, format!("http://seedbox.local{path}"))
    }

    async fn document<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T, Error> {
        let response = request.timeout(Duration::from_secs(30)).send().await?;
        self.decode(response).await
    }

    async fn decode<T: DeserializeOwned>(
        &self,
        mut response: reqwest::Response,
    ) -> Result<T, Error> {
        let success = response.status().is_success();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            append_response(&mut bytes, &chunk)?;
        }
        document(success, &bytes)
    }
}

/// Add a received chunk to a response body of at most `RESPONSE_LIMIT` bytes.
fn append_response(bytes: &mut Vec<u8>, chunk: &[u8]) -> Result<(), Error> {
    if chunk.len() > RESPONSE_LIMIT - bytes.len() {
        return Err(Error::ResponseTooLarge);
    }
    bytes.extend_from_slice(chunk);
    Ok(())
}

/// A response body: the document on success, the server's error otherwise.
fn document<T: DeserializeOwned>(success: bool, bytes: &[u8]) -> Result<T, Error> {
    if !success {
        let error: ApiError = serde_json::from_slice(bytes)?;
        return Err(Error::Rejected {
            code: error.code,
            message: error.message,
        });
    }
    Ok(serde_json::from_slice(bytes)?)
}

/// Percent-encode each segment as one path component, never as API syntax.
pub(crate) fn simulation_path(id: &SimulationId, segments: &[&str]) -> Result<String, Error> {
    let mut url = reqwest::Url::parse("http://seedbox.local/v1/simulations/")
        .map_err(|e| Error::Stream(e.to_string()))?;
    url.path_segments_mut()
        .map_err(|_| Error::Stream("invalid API base URL".into()))?
        .pop_if_empty()
        .push(id.as_str())
        .extend(segments);
    Ok(url.path().to_owned())
}

fn follow_query(follow: bool) -> &'static str {
    if follow {
        ""
    } else {
        "?follow=false"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialization_errors_are_reported_before_connecting() {
        struct Unserializable;
        impl serde::Serialize for Unserializable {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("fixture cannot be serialized"))
            }
        }
        let client = Client::connect_to(Path::new("/nonexistent-seedbox-test.sock")).unwrap();
        let error = client
            .json_request("/v1/simulations", &Unserializable)
            .unwrap_err();
        assert!(matches!(error, Error::Request(_)));
        assert_eq!(
            error.to_string(),
            "server request: fixture cannot be serialized"
        );
    }

    #[test]
    fn path_segments_are_encoded_as_single_components() {
        let id: SimulationId = "k7m2p9qx".parse().unwrap();
        assert_eq!(
            simulation_path(&id, &["logs", "a/b c?"]).unwrap(),
            "/v1/simulations/k7m2p9qx/logs/a%2Fb%20c%3F"
        );
        assert_eq!(
            simulation_path(&id, &["checkpoints", "../a/b c?x=1#frag", "definition"]).unwrap(),
            "/v1/simulations/k7m2p9qx/checkpoints/..%2Fa%2Fb%20c%3Fx=1%23frag/definition"
        );
        assert_eq!(
            simulation_path(&id, &["checkpoints", "../a/b c?x=1#frag", "bundle"]).unwrap(),
            "/v1/simulations/k7m2p9qx/checkpoints/..%2Fa%2Fb%20c%3Fx=1%23frag/bundle"
        );
    }

    #[tokio::test]
    async fn checkpoint_export_encodes_checkpoint_as_a_single_path_component() {
        use std::{
            io::{BufRead, Write},
            os::unix::net::UnixListener,
        };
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
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .unwrap();
            request_line
        });
        let id: SimulationId = "k7m2p9qx".parse().unwrap();
        let _stream = Client::connect_to(&socket)
            .unwrap()
            .checkpoint_export(&id, "../a/b c?x=1#frag")
            .await
            .unwrap();
        let request_line = thread.join().unwrap();
        assert_eq!(
            request_line,
            "GET /v1/simulations/k7m2p9qx/checkpoints/..%2Fa%2Fb%20c%3Fx=1%23frag/definition HTTP/1.1\r\n"
        );
    }
}
