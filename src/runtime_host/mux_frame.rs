//! Shared multiplexed stdio framing used by both the Docker API relay
//! (`docker_api_transport`) and the Engine HTTP proxy relay (`engine_proxy`),
//! matching `helpers/vm-proxy`.

#![cfg_attr(not(any(windows, test)), allow(dead_code))]

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt as _};

pub(super) const OPEN: u8 = 1;
pub(super) const DATA: u8 = 2;
pub(super) const EOF: u8 = 3;
pub(super) const CLOSE: u8 = 4;
pub(super) const READY: u8 = 5;
pub(super) const CREDIT: u8 = 6;
pub(super) const HEADER_LEN: usize = 9;
pub(super) const MAX_PAYLOAD: usize = 256 * 1024;
pub(super) const WINDOW: usize = 8;

pub(super) fn encode_frame(kind: u8, id: u32, payload: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(HEADER_LEN + payload.len());
    result.push(kind);
    result.extend_from_slice(&id.to_be_bytes());
    result.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    result.extend_from_slice(payload);
    result
}

pub(super) fn parse_header(header: &[u8; HEADER_LEN]) -> (u8, u32, usize) {
    let id = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
    let len = u32::from_be_bytes([header[5], header[6], header[7], header[8]]);
    (header[0], id, len as usize)
}

/// Reads and validates one frame. Not cancel-safe: callers must only run this
/// in a dedicated reader task (or time out an unestablished handshake before
/// the steady-state reader starts).
pub(super) async fn read_frame(
    reader: &mut (impl AsyncRead + Unpin),
) -> io::Result<(u8, u32, Vec<u8>)> {
    let mut header = [0; HEADER_LEN];
    reader.read_exact(&mut header).await?;
    let (kind, id, len) = parse_header(&header);
    if len > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            t!("runtime_host.error.frame_too_large").into_owned(),
        ));
    }
    if !matches!(kind, OPEN | DATA | EOF | CLOSE | READY | CREDIT)
        || (kind != DATA && len != 0)
        || ((kind == READY) != (id == 0))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid multiplexed relay frame",
        ));
    }
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload).await?;
    Ok((kind, id, payload))
}
