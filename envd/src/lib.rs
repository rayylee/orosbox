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
//! Data kinds (`FRAME_STDOUT`, `FRAME_STDERR`, `FRAME_PTY_DATA`,
//! `FRAME_FILE_DATA`) carry raw bytes, so there is no base64 overhead on the
//! hot path.
//!
//! One connection carries exactly one request. A PTY connection turns into a
//! long-lived byte stream after `PtyCreate` is acknowledged: the host sends
//! `FRAME_PTY_DATA` for keystrokes plus `PtyResize` / `PtyClose` control
//! frames, envd answers with `FRAME_PTY_DATA` and finally `Exited`.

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
pub const FRAME_FILE_DATA: u8 = 4;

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

/// Guest network configuration handed to envd by `Init`. `addr` is a CIDR
/// (for example `10.200.0.3/24`) for the first virtio NIC, `gateway` the
/// next hop for the default route.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InitNetwork {
    pub addr: String,
    pub gateway: String,
}

/// `Init` is the first message on the first connection after boot. envd
/// applies the environment to itself so every later exec inherits it and
/// configures the guest network. Secrets travel here, never on the kernel
/// command line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InitRequest {
    #[serde(default)]
    pub env: Env,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub network: Option<InitNetwork>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecRequest {
    pub command: Vec<String>,
    #[serde(default)]
    pub env: Env,
}

/// `WriteFile` is followed by `FRAME_FILE_DATA` frames carrying exactly
/// `size` bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteFileRequest {
    pub path: String,
    /// Numeric mode (for example `0o644`); 0 means the default 0o644.
    pub mode: u32,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PtyCreateRequest {
    pub command: Vec<String>,
    #[serde(default)]
    pub env: Env,
    pub rows: u16,
    pub cols: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Init(InitRequest),
    Exec(ExecRequest),
    Ping,
    ReadFile {
        path: String,
    },
    WriteFile(WriteFileRequest),
    ListFiles {
        path: String,
        #[serde(default)]
        recursive: bool,
    },
    DeleteFile {
        path: String,
        #[serde(default)]
        recursive: bool,
    },
    PtyCreate(PtyCreateRequest),
    PtyResize {
        rows: u16,
        cols: u16,
    },
    PtyClose,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    InitAck,
    Started {
        pid: u32,
    },
    Exited {
        exit_code: i32,
        signal: Option<i32>,
    },
    Error {
        message: String,
    },
    Pong,
    /// Generic success: write/delete finished, or the end of a file read.
    Done,
    FileList {
        entries: Vec<FileEntry>,
    },
    PtyCreated,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor(buf: Vec<u8>) -> std::io::Cursor<Vec<u8>> {
        std::io::Cursor::new(buf)
    }

    fn next_req(input: &mut std::io::Cursor<Vec<u8>>) -> Request {
        read_ctrl(input).unwrap()
    }

    fn next_resp(input: &mut std::io::Cursor<Vec<u8>>) -> Response {
        read_ctrl(input).unwrap()
    }

    #[test]
    fn frame_round_trip() {
        let mut buf = Vec::new();
        write_frame(&mut buf, FRAME_STDOUT, b"hello").unwrap();
        write_frame(&mut buf, FRAME_STDERR, b"").unwrap();
        let mut input = cursor(buf);
        assert_eq!(read_frame(&mut input).unwrap(), (FRAME_STDOUT, b"hello".to_vec()));
        assert_eq!(read_frame(&mut input).unwrap(), (FRAME_STDERR, Vec::new()));
        assert!(read_frame(&mut input).is_err());
    }

    #[test]
    fn control_messages_are_tagged_json() {
        let mut buf = Vec::new();
        write_ctrl(
            &mut buf,
            &Request::Exec(ExecRequest {
                command: vec!["/bin/sh".into(), "-c".into(), "echo hi".into()],
                env: Default::default(),
            }),
        )
        .unwrap();
        // [u32 BE length][u8 kind][payload]
        assert_eq!(&buf[..4], &[0, 0, 0, (buf.len() - 5) as u8]);
        assert_eq!(buf[4], FRAME_CTRL);
        let json = &buf[5..];
        assert!(std::str::from_utf8(json).unwrap().contains(r#""type":"exec""#));

        let mut input = cursor(buf);
        let req = next_req(&mut input);
        match req {
            Request::Exec(exec) => assert_eq!(exec.command[0], "/bin/sh"),
            other => panic!("unexpected request: {other:?}"),
        }

        let mut buf = Vec::new();
        write_ctrl(&mut buf, &Response::Exited { exit_code: 0, signal: None }).unwrap();
        let mut input = cursor(buf);
        let resp = next_resp(&mut input);
        assert!(matches!(resp, Response::Exited { exit_code: 0, signal: None }));
    }

    #[test]
    fn file_and_pty_messages_round_trip() {
        let mut buf = Vec::new();
        write_ctrl(
            &mut buf,
            &Request::WriteFile(WriteFileRequest {
                path: "/tmp/blob.bin".into(),
                mode: 0o600,
                size: 256,
            }),
        )
        .unwrap();
        write_frame(&mut buf, FRAME_FILE_DATA, &[0u8; 256]).unwrap();
        write_ctrl(&mut buf, &Request::ListFiles { path: "/tmp".into(), recursive: true }).unwrap();
        write_ctrl(&mut buf, &Request::PtyCreate(PtyCreateRequest {
            command: vec!["/bin/sh".into()],
            env: Default::default(),
            rows: 24,
            cols: 80,
        }))
        .unwrap();
        write_ctrl(&mut buf, &Request::PtyResize { rows: 40, cols: 120 }).unwrap();
        write_ctrl(&mut buf, &Request::PtyClose).unwrap();

        let mut input = cursor(buf);
        match next_req(&mut input) {
            Request::WriteFile(write) => {
                assert_eq!(write.path, "/tmp/blob.bin");
                assert_eq!(write.mode, 0o600);
                assert_eq!(write.size, 256);
            }
            other => panic!("unexpected request: {other:?}"),
        }
        assert_eq!(read_frame(&mut input).unwrap(), (FRAME_FILE_DATA, vec![0u8; 256]));
        assert!(matches!(
            next_req(&mut input),
            Request::ListFiles { path, recursive: true } if path == "/tmp"
        ));
        assert!(matches!(
            next_req(&mut input),
            Request::PtyCreate(pty) if pty.rows == 24 && pty.cols == 80
        ));
        assert!(matches!(
            next_req(&mut input),
            Request::PtyResize { rows: 40, cols: 120 }
        ));
        assert!(matches!(next_req(&mut input), Request::PtyClose));

        let mut buf = Vec::new();
        write_ctrl(&mut buf, &Response::FileList { entries: vec![FileEntry {
            path: "/tmp/hello.txt".into(),
            is_dir: false,
            size: 11,
        }]})
        .unwrap();
        let mut input = cursor(buf);
        match next_resp(&mut input) {
            Response::FileList { entries } => assert_eq!(entries[0].path, "/tmp/hello.txt"),
            other => panic!("unexpected response: {other:?}"),
        }
    }

    #[test]
    fn init_network_is_optional() {
        let req: Request = read_ctrl(&mut cursor({
            let mut buf = Vec::new();
            write_ctrl(&mut buf, &Request::Init(InitRequest::default_for_test())).unwrap();
            buf
        }))
        .unwrap();
        assert!(matches!(req, Request::Init(init) if init.network.is_none()));
    }

    #[test]
    fn rejects_oversized_length_prefix() {
        let bytes = (MAX_FRAME_BYTES as u32 + 1).to_be_bytes();
        let mut input = cursor(bytes.to_vec());
        assert!(read_frame(&mut input).is_err());
    }

    impl InitRequest {
        fn default_for_test() -> Self {
            Self {
                env: Default::default(),
                hostname: String::new(),
                network: None,
            }
        }
    }
}
