//! What a task prints, either sent to the head node while it runs or read from a file.

use anyhow::Error;
use log::{debug, error};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::node::Node;
use crate::protocol::TaskId;

const LIMIT: usize = 64 * 1024;

pub fn is_http(path: &str) -> bool {
    path.starts_with("http://") || path.starts_with("https://")
}

/// Reads until the end, but keeps no more than `LIMIT`.
pub async fn collect(mut pipe: impl AsyncRead + Unpin) -> String {
    let mut text = Vec::new();
    let mut buffer = [0; 4096];
    while let Ok(n @ 1..) = pipe.read(&mut buffer).await {
        let room = LIMIT - text.len();
        text.extend_from_slice(&buffer[..n.min(room)]);
    }
    String::from_utf8_lossy(&text).into_owned()
}

/// Sends output to the address `clusrun` listens on, in numbered pieces followed by an end marker.
pub async fn stream(node: &Node, uri: &str, id: TaskId, mut pipe: impl AsyncRead + Unpin) {
    let mut order = 0;
    let mut send = async |content: &str, eof: bool| {
        let body = json!({ "NodeName": node.name, "Order": order, "Content": content, "Eof": eof });
        order += 1;
        match node.net.post_anonymous(uri, &body).send().await {
            Ok(r) => debug!("{id}: sent output to {uri}, response code {}", r.status()),
            Err(e) => error!("{id}: cannot send output: {:#}", Error::new(e)),
        }
    };
    let mut pending = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let n = pipe.read(&mut buffer).await.unwrap_or(0);
        pending.extend_from_slice(&buffer[..n]);
        let text = take_text(&mut pending, n == 0);
        if !text.is_empty() {
            send(&text, false).await;
        }
        if n == 0 {
            return send("", true).await;
        }
    }
}

/// Takes the decodable part of `bytes`, leaving a character that is split across reads for the next call.
fn take_text(bytes: &mut Vec<u8>, last: bool) -> String {
    let split = match std::str::from_utf8(bytes) {
        Err(e) if !last && e.error_len().is_none() => e.valid_up_to(),
        _ => bytes.len(),
    };
    let rest = bytes.split_off(split);
    String::from_utf8_lossy(&std::mem::replace(bytes, rest)).into_owned()
}

#[cfg(test)]
mod tests {
    use super::take_text;

    #[test]
    fn keeps_split_characters_together() {
        let mut bytes = "aé".as_bytes()[..2].to_vec();
        assert_eq!(take_text(&mut bytes, false), "a");
        bytes.push(0xa9);
        assert_eq!(take_text(&mut bytes, false), "é");
        assert_eq!(take_text(&mut vec![b'x', 0xff, b'y'], false), "x\u{fffd}y");
        assert_eq!(take_text(&mut vec![0xc3], true), "\u{fffd}");
    }
}
