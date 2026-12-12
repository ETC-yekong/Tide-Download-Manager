//! Blocking-style client used by the CLI, GUI and native-messaging host.
//!
//! One `Client` is one connection. `call()` waits for the matching response and
//! buffers any events that arrive meanwhile; `next_event()` then drains those
//! buffers before reading the socket. That allows a single connection to both
//! issue commands and subscribe to the event stream (the daemon tags frames
//! with `id` or `event`, so they never collide).

use std::collections::VecDeque;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::{
    methods, AddParams, ApiError, Endpoint, Event, JobView, PingInfo, Request, Response,
    ServerMessage, Settings, StatsView, MAX_FRAME_BYTES,
};

/// How long a single request may take before we call the daemon unresponsive.
/// `add` only queues work, so this never covers the transfer itself.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BUFFERED_EVENTS: usize = 512;

pub struct Client {
    reader: BufReader<tokio::io::ReadHalf<super::BoxStream>>,
    writer: tokio::io::WriteHalf<super::BoxStream>,
    next_id: u64,
    pending: VecDeque<Event>,
    endpoint: String,
}

impl Client {
    pub async fn connect() -> Result<Self, ApiError> {
        Self::connect_to(&Endpoint::discover()).await
    }

    pub async fn connect_to(endpoint: &Endpoint) -> Result<Self, ApiError> {
        let stream = endpoint
            .connect()
            .await
            .map_err(|e| ApiError::new("connect", format!("cannot reach Tide daemon: {e}")))?;
        let (r, w) = tokio::io::split(stream);
        Ok(Self {
            reader: BufReader::new(r),
            writer: w,
            next_id: 0,
            pending: VecDeque::new(),
            endpoint: endpoint.to_string(),
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Send a request and wait for its response.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, ApiError> {
        self.next_id += 1;
        let id = self.next_id;
        let mut line = serde_json::to_string(&Request::new(id, method, params))
            .map_err(|e| ApiError::internal(e.to_string()))?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .map_err(|e| ApiError::new("io", e.to_string()))?;
        self.writer
            .flush()
            .await
            .map_err(|e| ApiError::new("io", e.to_string()))?;

        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        loop {
            let msg = tokio::time::timeout_at(deadline, self.read_message())
                .await
                .map_err(|_| ApiError::new("timeout", format!("`{method}` timed out")))??;
            match msg {
                None => {
                    return Err(ApiError::new(
                        "disconnected",
                        "daemon closed the connection",
                    ))
                }
                Some(ServerMessage::Event(ev)) => {
                    if self.pending.len() < MAX_BUFFERED_EVENTS {
                        self.pending.push_back(ev);
                    }
                }
                Some(ServerMessage::Response(resp)) => {
                    // Ignore a late answer to a request we already gave up on.
                    if resp.id != id {
                        continue;
                    }
                    return if resp.ok {
                        Ok(resp.result.unwrap_or(Value::Null))
                    } else {
                        Err(resp
                            .error
                            .unwrap_or_else(|| ApiError::internal("error without body")))
                    };
                }
            }
        }
    }

    pub async fn call_as<T: DeserializeOwned>(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<T, ApiError> {
        let value = self.call(method, params).await?;
        serde_json::from_value(value)
            .map_err(|e| ApiError::new("protocol", format!("malformed `{method}` response: {e}")))
    }

    /// Next pushed event; blocks until one arrives or the daemon goes away.
    pub async fn next_event(&mut self) -> Result<Event, ApiError> {
        if let Some(ev) = self.pending.pop_front() {
            return Ok(ev);
        }
        loop {
            match self.read_message().await? {
                None => return Err(ApiError::new("disconnected", "daemon closed the connection")),
                Some(ServerMessage::Event(ev)) => return Ok(ev),
                Some(ServerMessage::Response(_)) => continue,
            }
        }
    }

    async fn read_message(&mut self) -> Result<Option<ServerMessage>, ApiError> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = self
                .reader
                .read_line(&mut line)
                .await
                .map_err(|e| ApiError::new("io", e.to_string()))?;
            if n == 0 {
                return Ok(None);
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.len() > MAX_FRAME_BYTES {
                return Err(ApiError::new("frame_too_large", "frame exceeds protocol limit"));
            }
            let msg = serde_json::from_str(trimmed)
                .map_err(|e| ApiError::new("protocol", format!("bad frame: {e}")))?;
            return Ok(Some(msg));
        }
    }

    // ---- typed convenience wrappers -------------------------------------

    pub async fn ping(&mut self) -> Result<PingInfo, ApiError> {
        self.call_as(methods::PING, Value::Null).await
    }

    pub async fn add(&mut self, params: &AddParams) -> Result<JobView, ApiError> {
        let v = serde_json::to_value(params).map_err(|e| ApiError::internal(e.to_string()))?;
        self.call_as(methods::ADD, v).await
    }

    pub async fn list(&mut self) -> Result<Vec<JobView>, ApiError> {
        self.call_as(methods::LIST, json!({})).await
    }

    pub async fn get(&mut self, id: &str) -> Result<JobView, ApiError> {
        self.call_as(methods::GET, json!({ "id": id })).await
    }

    pub async fn pause(&mut self, id: &str) -> Result<JobView, ApiError> {
        self.call_as(methods::PAUSE, json!({ "id": id })).await
    }

    pub async fn resume(&mut self, id: &str) -> Result<JobView, ApiError> {
        self.call_as(methods::RESUME, json!({ "id": id })).await
    }

    pub async fn retry(&mut self, id: &str) -> Result<JobView, ApiError> {
        self.call_as(methods::RETRY, json!({ "id": id })).await
    }

    pub async fn cancel(&mut self, id: &str) -> Result<JobView, ApiError> {
        self.call_as(methods::CANCEL, json!({ "id": id })).await
    }

    pub async fn remove(&mut self, id: &str, delete_files: bool) -> Result<(), ApiError> {
        self.call_as(methods::REMOVE, json!({ "id": id, "delete_files": delete_files }))
            .await
    }

    pub async fn settings(&mut self) -> Result<Settings, ApiError> {
        self.call_as(methods::SETTINGS_GET, Value::Null).await
    }

    pub async fn set_settings(&mut self, patch: Value) -> Result<Settings, ApiError> {
        self.call_as(methods::SETTINGS_SET, patch).await
    }

    pub async fn stats(&mut self) -> Result<StatsView, ApiError> {
        self.call_as(methods::STATS, Value::Null).await
    }

    pub async fn subscribe(&mut self) -> Result<(), ApiError> {
        self.call(methods::SUBSCRIBE, json!({})).await.map(|_| ())
    }
}

/// Serialise a value as one protocol line (useful for tests and tooling).
pub fn encode_line<T: Serialize>(value: &T) -> Result<String, ApiError> {
    let mut s = serde_json::to_string(value).map_err(|e| ApiError::internal(e.to_string()))?;
    s.push('\n');
    Ok(s)
}

/// Convenience for the daemon: turn a handler result into a response line.
pub fn response_line(id: u64, result: Result<Value, ApiError>) -> String {
    let resp = match result {
        Ok(v) => Response::ok(id, v),
        Err(e) => Response::err(id, e),
    };
    serde_json::to_string(&resp).unwrap_or_else(|_| {
        r#"{"id":0,"ok":false,"error":{"code":"internal","message":"serialisation failure"}}"#
            .to_string()
    })
}
