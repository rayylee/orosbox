//! Wire protocol shared by `envd` (inside the guest) and the node agent's
//! Firecracker adapter (on the host).
//!
//! Every connection carries length-prefixed frames:
//!
//! ```text
//! [u32 BE length][u8 kind][payload...]
//! ```
//!
//! `kind == FRAME_CTRL` payloads are JSON messages (`Request` / `Response`).
//! Data kinds (`FRAME_STDOUT`, `FRAME_STDERR`, `FRAME_PTY_DATA`) carry raw
//! bytes, so there is no base64 overhead on the hot path.

use std::io::{self, Read, Write};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

/// AF_VSOCK port envd listens on inside the guest.
pub const ENVD_PORT: u32 = 1024;

/// Absolute path of the envd binary inside the template rootfs.
pub const ENVD_BIN: &str = "/usr/local/bin/envd";

pub const FRAME_CTRL: u8 = 0;
pub const FRAME_STDOUT: u8 = 1;
pub const FRAME_STDERR: u8 = 2;
pub const FRAME_PTY_DATA: u8 = 3;

/// Upper bound for a single frame; guards against corrupt length prefixes.
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

pub fn write_frame<W: Write>(writer: &mut W, kind: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    writer.write_all(&(payload.len() as u32).to_be_bytes())?;
    writer.write_all(&[kind])?;
    writer.write_all(payload)?;
    writer.flush()
}

pub fn read_frame<R: Read>(reader: &mut R) -> io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; 5];
    reader.read_exact(&mut header)?;
    let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    Ok((header[4], payload))
}

pub fn write_ctrl<W: Write, M: Serialize>(writer: &mut W, message: &M) -> io::Result<()> {
    let payload = serde_json::to_vec(message)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    write_frame(writer, FRAME_CTRL, &payload)
}

pub fn read_ctrl<R: Read, M: DeserializeOwned>(reader: &mut R) -> io::Result<M> {
    let (kind, payload) = read_frame(reader)?;
    if kind != FRAME_CTRL {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected control frame, got kind {kind}"),
        ));
    }
    serde_json::from_slice(&payload).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

pub type Env = std::collections::BTreeMap<String, String>;

/// `Init` is the first message on the first connection after boot. envd
/// applies the environment to itself so every later exec inherits it, and
/// configures the guest network. Secrets travel here, never on the kernel
/// command line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InitRequest {
    #[serde(default)]
    pub env: Env,
    #[serde(default)]
    pub hostname: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecRequest {
    pub command: Vec<String>,
    #[serde(default)]
    pub env: Env,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Init(InitRequest),
    Exec(ExecRequest),
    Ping,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    InitAck,
    Started { pid: u32 },
    Exited { exit_code: i32, signal: Option<i32> },
    Error { message: String },
    Pong,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trip() {
        let mut buf = Vec::new();
        write_frame(&mut buf, FRAME_STDOUT, b"hello").unwrap();
        write_frame(&mut buf, FRAME_STDERR, b"").unwrap();
        let mut cursor = std::io::Cursor::new(buf);
        assert_eq!(read_frame(&mut cursor).unwrap(), (FRAME_STDOUT, b"hello".to_vec()));
        assert_eq!(read_frame(&mut cursor).unwrap(), (FRAME_STDERR, Vec::new()));
        assert!(read_frame(&mut cursor).is_err());
    }

    #[test]
    fn control_messages_are_tagged_json() {
        let mut buf = Vec::new();
        write_ctrl(&mut buf, &Request::Exec(ExecRequest {
            command: vec!["/bin/sh".into(), "-c".into(), "echo hi".into()],
            env: Default::default(),
        }))
        .unwrap();
        // [u32 BE length][u8 kind][payload]
        assert_eq!(&buf[..4], &[0, 0, 0, (buf.len() - 5) as u8]);
        assert_eq!(buf[4], FRAME_CTRL);
        let json = &buf[5..];
        assert!(std::str::from_utf8(json).unwrap().contains(r#""type":"exec""#));

        let mut cursor = std::io::Cursor::new(buf);
        let req: Request = read_ctrl(&mut cursor).unwrap();
        match req {
            Request::Exec(exec) => assert_eq!(exec.command[0], "/bin/sh"),
            other => panic!("unexpected request: {other:?}"),
        }

        let mut buf = Vec::new();
        write_ctrl(&mut buf, &Response::Exited { exit_code: 0, signal: None }).unwrap();
        let mut cursor = std::io::Cursor::new(buf);
        let resp: Response = read_ctrl(&mut cursor).unwrap();
        assert!(matches!(resp, Response::Exited { exit_code: 0, signal: None }));
    }

    #[test]
    fn rejects_oversized_length_prefix() {
        let bytes = (MAX_FRAME_BYTES as u32 + 1).to_be_bytes();
        let mut cursor = std::io::Cursor::new(bytes.to_vec());
        assert!(read_frame(&mut cursor).is_err());
    }
}
