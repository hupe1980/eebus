//! The mandatory CBC suite against OpenSSL, in both roles.
//!
//! `src/tls_cbc.rs` is this crate's own record protection, so a handshake between two of
//! this crate's nodes shows that it agrees with itself. OpenSSL is a peer that offers
//! `TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA256` alone, as a SHIP stack may.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use eebus::cert::{self, CertParams, Identity};
use eebus::tls::{ShipTls, peer_ski};
use rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA256;

const CIPHER: &str = "ECDHE-ECDSA-AES128-SHA256";
/// Longer than a record, so that it arrives in several.
const LINE: usize = 1_500;

struct Peer(Child);

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `openssl` with `identity`, speaking TLS 1.2 and the one suite.
fn openssl(identity: &Identity, role: &str, arguments: &[&str]) -> Peer {
    let directory = std::env::temp_dir().join(format!("eebus-{}-{role}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let (certificate, key) = (directory.join("cert.pem"), directory.join("key.pem"));
    std::fs::write(&certificate, identity.certificate_pem()).unwrap();
    std::fs::write(&key, identity.key_pem().as_bytes()).unwrap();

    let mut child = Command::new("openssl")
        .args([role, "-tls1_2", "-quiet", "-cipher", CIPHER, "-cert"])
        .arg(&certificate)
        .arg("-key")
        .arg(&key)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("this suite needs `openssl` on the PATH");
    // Read by the process once it is running; gone when the test is.
    std::thread::sleep(Duration::from_millis(500));
    assert!(child.try_wait().unwrap().is_none(), "openssl {role} exited");
    std::fs::remove_dir_all(&directory).unwrap();
    Peer(child)
}

fn node(name: &str) -> Identity {
    cert::self_signed(CertParams::new(name)).unwrap()
}

fn line() -> Vec<u8> {
    let mut line: Vec<u8> = (0..LINE).map(|i| b'a' + (i % 26) as u8).collect();
    line.push(b'\n');
    line
}

#[test]
fn an_openssl_client_with_only_the_mandatory_suite_is_served() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let theirs = node("i:1_u:OpenSSL");
    let mut peer = openssl(&theirs, "s_client", &["-connect", &address]);

    let ours = ShipTls::new(node("i:1_u:Ours"));
    let (mut socket, _) = listener.accept().unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut connection = rustls::ServerConnection::new(ours.server_config().unwrap()).unwrap();
    let mut stream = rustls::Stream::new(&mut connection, &mut socket);

    let sent = line();
    peer.0.stdin.as_mut().unwrap().write_all(&sent).unwrap();
    let mut received = vec![0; sent.len()];
    stream.read_exact(&mut received).unwrap();
    assert_eq!(received, sent);

    stream.write_all(&sent).unwrap();
    stream.flush().unwrap();
    let mut echoed = vec![0; sent.len()];
    peer.0
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut echoed)
        .unwrap();
    assert_eq!(echoed, sent, "OpenSSL reads what this crate encrypts");

    let suite = connection.negotiated_cipher_suite().unwrap().suite();
    assert_eq!(suite, TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA256);
    assert_eq!(peer_ski(&connection), Some(theirs.ski));
}

#[test]
fn an_openssl_server_with_only_the_mandatory_suite_is_dialled() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let theirs = node("i:1_u:OpenSSL");
    let accept = port.to_string();
    let _peer = openssl(
        &theirs,
        "s_server",
        &["-accept", &accept, "-Verify", "1", "-rev"],
    );

    let ours = ShipTls::new(node("i:1_u:Ours"));
    let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let name = "peer.local".try_into().unwrap();
    let mut connection =
        rustls::ClientConnection::new(ours.client_config().unwrap(), name).unwrap();
    let mut stream = rustls::Stream::new(&mut connection, &mut socket);

    // `-rev` answers each line reversed.
    let sent = line();
    stream.write_all(&sent).unwrap();
    let mut received = vec![0; sent.len()];
    stream.read_exact(&mut received).unwrap();
    received[..LINE].reverse();
    assert_eq!(received, sent);

    let suite = connection.negotiated_cipher_suite().unwrap().suite();
    assert_eq!(suite, TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA256);
    assert_eq!(peer_ski(&connection), Some(theirs.ski));
}
