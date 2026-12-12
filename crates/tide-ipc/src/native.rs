//! Chrome/Firefox native-messaging framing.
//!
//! Browsers speak a different framing from the daemon: a 32-bit *native-endian*
//! length prefix (little-endian on every platform Tide ships on) followed by
//! UTF-8 JSON. The host translates between the two.
//!
//! Limits per the Chrome docs: 1 MiB host -> browser, 4 GiB browser -> host.
//! We cap both at 8 MiB; the extension only sends URLs and headers.

use std::io;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Chrome's documented maximum for messages sent *to* the browser.
pub const MAX_TO_BROWSER: u32 = 1024 * 1024;
/// Generous cap for messages from the browser.
pub const MAX_FROM_BROWSER: u32 = 8 * 1024 * 1024;

pub async fn read_json<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf);
    if len == 0 {
        return Ok(None);
    }
    if len > MAX_FROM_BROWSER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("native message of {len} bytes is too large"),
        ));
    }
    let mut buf = vec![0u8; len as usize];
    reader.read_exact(&mut buf).await?;
    let value = serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(value))
}

pub async fn write_json<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if body.len() > MAX_TO_BROWSER as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "native message to browser is too large",
        ));
    }
    writer.write_all(&(body.len() as u32).to_le_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn roundtrip() {
        let mut buf = Vec::new();
        write_json(&mut buf, &json!({"type":"ping"})).await.unwrap();
        assert_eq!(&buf[..4], &(15u32).to_le_bytes());
        let mut cursor = std::io::Cursor::new(buf);
        let got = read_json(&mut cursor).await.unwrap().unwrap();
        assert_eq!(got["type"], "ping");
        assert!(read_json(&mut cursor).await.unwrap().is_none());
    }
}
