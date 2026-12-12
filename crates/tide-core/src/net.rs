//! HTTP plumbing: one probing request, and ranged GETs that never give up on a
//! healthy server.
//!
//! Deliberate choices:
//! * **HTTP/1.1 only.** Eight parallel HTTP/1.1 connections give eight TCP
//!   congestion windows. Multiplexing over one HTTP/2 connection gives one, and
//!   is measurably slower for large single-host downloads.
//! * **`Accept-Encoding: identity`.** A compressed transport would make byte
//!   offsets meaningless and break Range requests.
//! * **Probe with `Range: bytes=0-0`.** A `206` proves ranges work *and* yields
//!   the total size via `Content-Range`; a `200` proves they do not. It is one
//!   request and costs one byte, unlike HEAD-then-GET probing.

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::header::{
    HeaderName, HeaderValue, ACCEPT_ENCODING, CONTENT_DISPOSITION, CONTENT_RANGE, ETAG, IF_RANGE,
    LAST_MODIFIED, RANGE,
};
use reqwest::{Client, Response, StatusCode};
use url::Url;

use crate::error::{Error, Result};
use crate::segment::UNKNOWN_END;
use crate::util;

const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ATTEMPTS: u32 = 8;

/// Build the shared HTTP client.
///
/// The pool is deliberately generous: several jobs and dozens of connections
/// reuse TLS sessions instead of renegotiating per segment retry.
pub fn build_client(user_agent: &str) -> Result<Client> {
    Client::builder()
        .user_agent(user_agent)
        .connect_timeout(Duration::from_secs(15))
        // Per-read timeout, not a whole-request timeout: a 40 GiB download is
        // allowed to take hours, but a dead socket must not hang forever.
        .read_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(32)
        .pool_idle_timeout(Duration::from_secs(30))
        .http1_only()
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .map_err(Error::Http)
}

fn apply_headers(
    mut req: reqwest::RequestBuilder,
    headers: &BTreeMap<String, String>,
) -> reqwest::RequestBuilder {
    for (key, value) in headers {
        match (
            HeaderName::from_bytes(key.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            (Ok(name), Ok(value)) => req = req.header(name, value),
            _ => tracing::debug!(header = %key, "ignoring an invalid request header"),
        }
    }
    req
}

fn header_string(resp: &Response, name: HeaderName) -> Option<String> {
    resp.headers()
        .get(&name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// Everything the planner needs to know about a URL.
#[derive(Debug, Clone)]
pub struct Probe {
    /// `None` when the server did not announce a size (chunked / streaming).
    pub total: Option<u64>,
    pub accept_ranges: bool,
    pub final_url: Url,
    /// Name suggested by `Content-Disposition`, already sanitised.
    pub filename: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// Parse `Content-Range: bytes 0-0/12345` (or `bytes */12345`) into 12345.
fn parse_content_range_total(value: &str) -> Option<u64> {
    let (_, total) = value.rsplit_once('/')?;
    total.trim().parse::<u64>().ok()
}

/// One request that tells us whether the server supports byte ranges.
pub async fn probe(
    client: &Client,
    url: &Url,
    headers: &BTreeMap<String, String>,
) -> Result<Probe> {
    let req = apply_headers(client.get(url.clone()), headers)
        .header(ACCEPT_ENCODING, "identity")
        .header(RANGE, "bytes=0-0");

    let resp = tokio::time::timeout(PROBE_TIMEOUT, req.send())
        .await
        .map_err(|_| Error::msg("timed out while probing the URL"))??;

    let status = resp.status();
    let final_url = resp.url().clone();
    let etag = header_string(&resp, ETAG);
    let last_modified = header_string(&resp, LAST_MODIFIED);
    let filename = header_string(&resp, CONTENT_DISPOSITION)
        .and_then(|v| util::filename_from_content_disposition(&v));

    let (total, accept_ranges) = match status {
        StatusCode::PARTIAL_CONTENT => (
            header_string(&resp, CONTENT_RANGE).and_then(|v| parse_content_range_total(&v)),
            true,
        ),
        // The server answered a ranged request with the whole entity: it ignores
        // Range, so the plan must be a single connection from byte 0.
        StatusCode::OK => (resp.content_length(), false),
        StatusCode::RANGE_NOT_SATISFIABLE => (
            header_string(&resp, CONTENT_RANGE).and_then(|v| parse_content_range_total(&v)),
            true,
        ),
        status if status.is_redirection() => {
            return Err(Error::msg("the URL redirects too many times"))
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            return Err(Error::msg(format!(
                "HTTP {status}: authentication or permission required"
            )))
        }
        StatusCode::NOT_FOUND => return Err(Error::msg("HTTP 404: the file does not exist")),
        status => return Err(Error::msg(format!("HTTP {status}"))),
    };

    Ok(Probe {
        total,
        accept_ranges,
        final_url,
        filename,
        etag,
        last_modified,
    })
}

/// Issue one ranged GET, retrying transient failures with exponential backoff.
///
/// Returns the raw response; the caller classifies `206` vs `200` because only
/// it knows whether a full response is acceptable for this segment.
pub async fn request_range(
    client: &Client,
    url: &Url,
    headers: &BTreeMap<String, String>,
    start: u64,
    end: u64,
    if_range: Option<&str>,
) -> Result<Response> {
    let mut attempt = 0u32;
    loop {
        let range = if end == UNKNOWN_END {
            format!("bytes={start}-")
        } else {
            format!("bytes={start}-{end}")
        };
        let mut req = apply_headers(client.get(url.clone()), headers)
            .header(ACCEPT_ENCODING, "identity")
            .header(RANGE, range);
        if start > 0 {
            if let Some(validator) = if_range {
                req = req.header(IF_RANGE, validator);
            }
        }

        let outcome = req.send().await;
        match outcome {
            Ok(resp) => {
                let status = resp.status();
                if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
                    if attempt >= MAX_ATTEMPTS {
                        return Err(Error::msg(format!(
                            "the server kept answering HTTP {status}"
                        )));
                    }
                } else {
                    return Ok(resp);
                }
            }
            Err(err) => {
                if attempt >= MAX_ATTEMPTS {
                    return Err(Error::Http(err));
                }
                tracing::debug!(error = %err, attempt, "ranged request failed, retrying");
            }
        }

        attempt += 1;
        tokio::time::sleep(backoff(attempt)).await;
    }
}

fn backoff(attempt: u32) -> Duration {
    let base = 250u64.saturating_mul(1u64 << attempt.min(5));
    // Tiny deterministic jitter keeps eight connections from retrying in lockstep.
    let jitter = (attempt as u64 * 37) % 100;
    Duration::from_millis((base + jitter).min(8_000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_content_range() {
        assert_eq!(parse_content_range_total("bytes 0-0/1234"), Some(1234));
        assert_eq!(parse_content_range_total("bytes */42"), Some(42));
        assert_eq!(parse_content_range_total("bytes 0-0/*"), None);
        assert_eq!(parse_content_range_total("nonsense"), None);
    }

    #[test]
    fn backoff_is_bounded() {
        assert!(backoff(0) >= Duration::from_millis(250));
        assert!(backoff(30) <= Duration::from_millis(8_000));
    }
}
