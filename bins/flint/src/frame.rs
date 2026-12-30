//! What Flint and its core say to each other (`internal/helper/protocol.go` there): frames on
//! standard input, a JSON line in answer to each.

use std::io::{self, Read};

use concord_config::Map;
use serde::{Deserialize, Serialize};

/// Far over any config Flint makes; a longer length is not Flint's.
const FRAME_LIMIT: u32 = 16 << 20;

#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub body: Vec<u8>,
}

/// `None` once the input ends, whether between frames or inside one.
pub fn read(input: &mut impl Read) -> io::Result<Option<Frame>> {
    let mut size = [0; 4];
    if let Err(err) = input.read_exact(&mut size) {
        return ended(err);
    }
    let size = u32::from_be_bytes(size);
    if size == 0 || size > FRAME_LIMIT {
        return Err(io::Error::other(format!("a frame of {size} bytes")));
    }
    let mut kind = [0; 1];
    let mut body = vec![0; size as usize - 1];
    let read = input.read_exact(&mut kind);
    match read.and_then(|()| input.read_exact(&mut body)) {
        Ok(()) => Ok(Some(Frame {
            kind: kind[0],
            body,
        })),
        Err(err) => ended(err),
    }
}

fn ended(err: io::Error) -> io::Result<Option<Frame>> {
    match err.kind() {
        io::ErrorKind::UnexpectedEof => Ok(None),
        _ => Err(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct Measure {
    pub proxy: Map,
    pub url: String,
    pub timeout_ms: u64,
    #[serde(default)]
    pub lang: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Reply {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delay: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<Stats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<Exit>,
}

impl Reply {
    pub fn error(text: impl Into<String>) -> Self {
        Reply {
            error: text.into(),
            ..Reply::default()
        }
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Exit {
    pub ip: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub country: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub up: i64,
    pub down: i64,
    pub up_total: i64,
    pub down_total: i64,
    pub connections: Vec<Connection>,
    pub open: usize,
}

#[derive(Debug, Serialize)]
pub struct Connection {
    pub id: String,
    pub host: String,
    pub port: u16,
    pub network: &'static str,
    pub via: String,
    pub rule: String,
    pub upload: u64,
    pub download: u64,
    pub start: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut bytes = (body.len() as u32 + 1).to_be_bytes().to_vec();
        bytes.push(kind);
        bytes.extend_from_slice(body);
        bytes
    }

    #[test]
    fn frames_are_read_one_after_another_until_the_input_ends() {
        let mut bytes = framed(b'c', b"mode: rule");
        bytes.extend(framed(b's', b""));
        let mut input = bytes.as_slice();
        let config = read(&mut input).unwrap().unwrap();
        assert_eq!(
            (config.kind, config.body.as_slice()),
            (b'c', &b"mode: rule"[..])
        );
        assert_eq!(read(&mut input).unwrap().unwrap().kind, b's');
        assert_eq!(read(&mut input).unwrap(), None);
    }

    #[test]
    fn an_input_that_ends_inside_a_frame_has_ended() {
        let bytes = framed(b'c', b"mode: rule");
        for cut in 0..bytes.len() {
            assert_eq!(read(&mut &bytes[..cut]).unwrap(), None, "{cut}");
        }
    }

    #[test]
    fn a_length_no_frame_has_is_an_error() {
        assert!(read(&mut &[0u8; 8][..]).is_err());
        assert!(read(&mut &[0xff; 8][..]).is_err());
    }
}
