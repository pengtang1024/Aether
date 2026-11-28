//! Regression tests: a failed artifact download must not leave a `.part` file.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aether_update::{UpdateClient, UpdateError};
use base64::Engine;
use ed25519_dalek::SigningKey;
use sha2::{Digest, Sha256};

/// No single test may block the suite if a response unexpectedly hangs.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15);

enum Response {
    /// A complete, well-formed response.
    Full(Vec<u8>),
    /// Send fewer bytes than `Content-Length` promises, then drop the socket.
    Truncated { sent: Vec<u8>, declared_len: usize },
}

/// Start a one-shot local HTTP server and return its address.
fn start_server(response: Response) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            serve(&mut stream, response);
        }
    });
    addr
}

fn serve(stream: &mut TcpStream, response: Response) {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => request.extend_from_slice(&buffer[..read]),
        }
    }
    match response {
        Response::Full(body) => {
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        }
        Response::Truncated { sent, declared_len } => {
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {declared_len}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&sent);
            let _ = stream.flush();
            // Dropping `stream` here closes the connection in the middle of the
            // declared body, which makes the response body reader fail.
        }
    }
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aether-part-cleanup-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn client(addr: SocketAddr, root: &Path) -> UpdateClient {
    let signing = SigningKey::from_bytes(&[7_u8; 32]);
    let public_key =
        base64::engine::general_purpose::STANDARD.encode(signing.verifying_key().as_bytes());
    UpdateClient::new(
        &format!("http://{addr}/update.json"),
        &public_key,
        "0.1.0",
        "linux-x86_64",
        root,
    )
    .unwrap()
}

/// Run the blocking download in its own thread so a hung response cannot
/// stall the whole test binary.
fn download(
    client: UpdateClient,
    url: String,
    sha256: String,
    size: Option<u64>,
    directory: PathBuf,
) -> Result<PathBuf, UpdateError> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let result = client.download_artifact(&url, &sha256, size, &directory, "asset.bin");
        let _ = sender.send(result);
    });
    match receiver.recv_timeout(DOWNLOAD_TIMEOUT) {
        Ok(result) => result,
        Err(error) => panic!("download did not finish within {DOWNLOAD_TIMEOUT:?}: {error}"),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn interrupted_download_leaves_no_part_file() {
    let sent = b"only half of the promised bytes".to_vec();
    let addr = start_server(Response::Truncated {
        declared_len: sent.len() * 4,
        sent,
    });
    let root = temp_dir("interrupted");
    let sha256 = hex(&Sha256::digest(b"unrelated bytes"));
    let result = download(
        client(addr, &root),
        format!("http://{addr}/interrupted.bin"),
        sha256,
        None,
        root.clone(),
    );

    assert!(result.is_err(), "a truncated response must be an error");
    let part = root.join("interrupted.bin.part");
    assert!(
        !part.exists(),
        "stale temp file remains: {}",
        part.display()
    );
    assert!(
        !root.join("interrupted.bin").exists(),
        "target must not exist"
    );
    fs::remove_dir_all(root).ok();
}

#[test]
fn successful_download_renames_and_leaves_no_part_file() {
    let body = b"complete artifact bytes".to_vec();
    let addr = start_server(Response::Full(body.clone()));
    let root = temp_dir("success");
    let sha256 = hex(&Sha256::digest(&body));
    let target = download(
        client(addr, &root),
        format!("http://{addr}/asset.bin"),
        sha256,
        Some(body.len() as u64),
        root.clone(),
    )
    .expect("complete, matching response must succeed");

    assert_eq!(target, root.join("asset.bin"));
    assert_eq!(fs::read(&target).unwrap(), body);
    assert!(
        !root.join("asset.bin.part").exists(),
        "temp file was not renamed away"
    );
    fs::remove_dir_all(root).ok();
}
