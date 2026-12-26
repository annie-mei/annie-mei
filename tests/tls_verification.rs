#![cfg(target_os = "linux")]

use std::env;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serenity::client::ClientBuilder;
use serenity::http::HttpBuilder;
use serenity::model::gateway::GatewayIntents;
use tracing::instrument;

const PROBE_PORTS: &str = "ANNIE_TLS_PROBE_PORTS";

const MOCK_SERVER_SCRIPT: &str = r#"
import base64
import hashlib
import json
import socket
import ssl
import struct
import sys
import threading

mode = sys.argv[1]  # "rest" or "gateway"
certfile = sys.argv[2]
keyfile = sys.argv[3]
gw_url = sys.argv[4] if len(sys.argv) > 4 else ""
events_path = sys.argv[5]

ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.minimum_version = ssl.TLSVersion.TLSv1_2
ctx.load_cert_chain(certfile=certfile, keyfile=keyfile)

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 0))
port = srv.getsockname()[1]
srv.listen(16)

lock = threading.Lock()
def log_event(ev):
    with lock:
        with open(events_path, "a", encoding="utf-8") as f:
            f.write(ev + "\n")

def recv_ws_frame(conn):
    hdr = b""
    while len(hdr) < 2:
        chunk = conn.recv(2 - len(hdr))
        if not chunk:
            return None, b""
        hdr += chunk
    opcode = hdr[0] & 0x0F
    masked = (hdr[1] & 0x80) != 0
    length = hdr[1] & 0x7F
    if length == 126:
        ext = b""
        while len(ext) < 2:
            ext += conn.recv(2 - len(ext))
        length = struct.unpack("!H", ext)[0]
    elif length == 127:
        ext = b""
        while len(ext) < 8:
            ext += conn.recv(8 - len(ext))
        length = struct.unpack("!Q", ext)[0]
    mask = b""
    if masked:
        while len(mask) < 4:
            mask += conn.recv(4 - len(mask))
    payload = bytearray()
    while len(payload) < length:
        chunk = conn.recv(length - len(payload))
        if not chunk:
            break
        payload.extend(chunk)
    if masked:
        for i in range(len(payload)):
            payload[i] ^= mask[i % 4]
    return opcode, bytes(payload)

def send_ws_frame(conn, opcode, payload):
    length = len(payload)
    header = bytearray([0x80 | opcode])
    if length < 126:
        header.append(length)
    elif length < 65536:
        header.append(126)
        header.extend(struct.pack("!H", length))
    else:
        header.append(127)
        header.extend(struct.pack("!Q", length))
    conn.sendall(bytes(header) + payload)

def handle(raw_conn):
    try:
        raw_conn.settimeout(5.0)
        tls_conn = ctx.wrap_socket(raw_conn, server_side=True)
    except Exception as exc:
        log_event(f"tls_error:{type(exc).__name__}")
        raw_conn.close()
        return

    try:
        tls_conn.settimeout(5.0)
        data = b""
        while b"\r\n\r\n" not in data:
            chunk = tls_conn.recv(4096)
            if not chunk:
                break
            data += chunk
        if not data:
            return
        req_text = data.decode("utf-8", errors="replace")
        first_line = req_text.splitlines()[0] if req_text else ""

        if mode == "rest":
            log_event(f"rest_request:{first_line}")
            body = json.dumps({
                "url": gw_url,
                "shards": 1,
                "session_start_limit": {
                    "total": 1000,
                    "remaining": 999,
                    "reset_after": 14400000,
                    "max_concurrency": 1,
                },
            }).encode("utf-8")
            resp = (
                b"HTTP/1.1 200 OK\r\n"
                b"Content-Type: application/json\r\n"
                + f"Content-Length: {len(body)}\r\n".encode("ascii")
                + b"Connection: close\r\n\r\n"
                + body
            )
            tls_conn.sendall(resp)
        else:
            ws_key = ""
            for line in req_text.splitlines()[1:]:
                if line.lower().startswith("sec-websocket-key:"):
                    ws_key = line.split(":", 1)[1].strip()
                    break
            accept = base64.b64encode(
                hashlib.sha1((ws_key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode("ascii")).digest()
            ).decode("ascii")
            resp = (
                b"HTTP/1.1 101 Switching Protocols\r\n"
                b"Upgrade: websocket\r\n"
                b"Connection: Upgrade\r\n"
                + f"Sec-WebSocket-Accept: {accept}\r\n\r\n".encode("ascii")
            )
            tls_conn.sendall(resp)
            log_event("ws_upgraded")

            hello = json.dumps({"op": 10, "d": {"heartbeat_interval": 41250}}).encode("utf-8")
            send_ws_frame(tls_conn, 0x1, hello)

            opcode, payload = recv_ws_frame(tls_conn)
            if opcode == 0x1:
                parsed = json.loads(payload.decode("utf-8"))
                log_event(f"ws_op:{parsed.get('op')}")

            # Close with Discord fatal code 4004 (Authentication Failed) so Serenity stops cleanly.
            send_ws_frame(tls_conn, 0x8, struct.pack("!H", 4004) + b"synthetic test stop")
    except Exception as exc:
        log_event(f"app_error:{type(exc).__name__}")
    finally:
        try:
            tls_conn.close()
        except Exception:
            pass

print(port, flush=True)

while True:
    try:
        conn, _ = srv.accept()
    except OSError:
        break
    t = threading.Thread(target=handle, args=(conn,), daemon=True)
    t.start()
"#;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    #[instrument]
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_nanos();
        let path = env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .expect("create private test directory");
        Self { path }
    }
}

impl Drop for TempDir {
    #[instrument(skip(self))]
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct MockTlsServer {
    child: Child,
    port: u16,
    events_path: PathBuf,
}

impl MockTlsServer {
    #[instrument(skip(cert, key))]
    fn start(mode: &str, cert: &Path, key: &Path, gw_url: &str, events_path: PathBuf) -> Self {
        let mut child = Command::new("python3")
            .args(["-I", "-c", MOCK_SERVER_SCRIPT])
            .arg(mode)
            .arg(cert)
            .arg(key)
            .arg(gw_url)
            .arg(&events_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn python3 TLS mock server");

        let stdout = child.stdout.take().expect("capture mock server stdout");
        let port = BufReader::new(stdout)
            .lines()
            .next()
            .expect("mock server should report its port")
            .expect("read mock server port")
            .parse()
            .expect("mock server should print a valid TCP port");

        Self {
            child,
            port,
            events_path,
        }
    }

    #[instrument(skip(self))]
    fn events(&self) -> String {
        fs::read_to_string(&self.events_path).unwrap_or_default()
    }
}

impl Drop for MockTlsServer {
    #[instrument(skip(self))]
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[instrument(skip(args))]
fn run_openssl(step: &str, args: &[&str]) {
    let output = Command::new("openssl")
        .args(args)
        .output()
        .expect("invoke openssl CLI");
    assert!(output.status.success(), "OpenSSL failed to {step}");
}

#[instrument]
fn generate_test_pki(
    dir: &Path,
) -> (
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
) {
    let ca_key = dir.join("ca.key");
    let ca_cert = dir.join("ca.pem");

    run_openssl(
        "create test CA",
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            ca_key.to_str().unwrap(),
            "-out",
            ca_cert.to_str().unwrap(),
            "-days",
            "1",
            "-subj",
            "/CN=AnnieMeiTestRootCA",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
        ],
    );

    let make_leaf = |name: &str, san: &str| -> (PathBuf, PathBuf) {
        let key = dir.join(format!("{name}.key"));
        let csr = dir.join(format!("{name}.csr"));
        let cert = dir.join(format!("{name}.pem"));
        let ext = dir.join(format!("{name}.ext"));
        fs::write(
            &ext,
            format!(
                "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName={san}\n"
            ),
        )
        .expect("write leaf ext");

        run_openssl(
            "create test certificate request",
            &[
                "req",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                key.to_str().unwrap(),
                "-out",
                csr.to_str().unwrap(),
                "-subj",
                "/CN=localhost",
            ],
        );
        run_openssl(
            "sign test certificate",
            &[
                "x509",
                "-req",
                "-in",
                csr.to_str().unwrap(),
                "-CA",
                ca_cert.to_str().unwrap(),
                "-CAkey",
                ca_key.to_str().unwrap(),
                "-CAcreateserial",
                "-out",
                cert.to_str().unwrap(),
                "-days",
                "1",
                "-extfile",
                ext.to_str().unwrap(),
            ],
        );
        (cert, key)
    };

    let (valid_cert, valid_key) = make_leaf("valid", "DNS:localhost,IP:127.0.0.1");
    let (wrong_host_cert, wrong_host_key) = make_leaf("wrong-host", "DNS:wrong-host.invalid");

    let untrusted_key = dir.join("untrusted.key");
    let untrusted_cert = dir.join("untrusted.pem");
    run_openssl(
        "create untrusted test certificate",
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            untrusted_key.to_str().unwrap(),
            "-out",
            untrusted_cert.to_str().unwrap(),
            "-days",
            "1",
            "-subj",
            "/CN=localhost",
            "-addext",
            "basicConstraints=CA:FALSE",
            "-addext",
            "subjectAltName=DNS:localhost,IP:127.0.0.1",
        ],
    );

    (
        ca_cert,
        valid_cert,
        valid_key,
        wrong_host_cert,
        wrong_host_key,
        untrusted_cert,
        untrusted_key,
    )
}

#[test]
#[instrument]
fn serenity_native_tls_verifies_certificates_hostnames_rest_and_gateway() {
    let dir = TempDir::new("annie-mei-tls-verify");
    let (ca, valid_cert, valid_key, wrong_host_cert, wrong_host_key, untrusted_cert, untrusted_key) =
        generate_test_pki(&dir.path);

    for (case, cert, key, trusted) in [
        ("valid", &valid_cert, &valid_key, true),
        ("untrusted", &untrusted_cert, &untrusted_key, false),
        ("wrong-host", &wrong_host_cert, &wrong_host_key, false),
    ] {
        let gateway = MockTlsServer::start(
            "gateway",
            cert,
            key,
            "",
            dir.path.join(format!("{case}-gateway.log")),
        );
        // Always use valid REST TLS for discovery, so invalid WSS certificates are tested separately.
        let rest = MockTlsServer::start(
            "rest",
            &valid_cert,
            &valid_key,
            &format!("wss://localhost:{}", gateway.port),
            dir.path.join(format!("{case}-rest.log")),
        );
        let rejected_rest = (!trusted).then(|| {
            MockTlsServer::start(
                "rest",
                cert,
                key,
                "",
                dir.path.join(format!("{case}-rejected-rest.log")),
            )
        });
        let ports = (rest.port, rejected_rest.as_ref().map(|server| server.port));
        let output = Command::new(env::current_exe().expect("resolve current test binary"))
            .args(["--exact", "serenity_native_tls_probe_child", "--ignored"])
            .env("SSL_CERT_FILE", &ca)
            .env("SSL_CERT_DIR", &dir.path)
            .env(
                PROBE_PORTS,
                serde_json::to_string(&ports).expect("encode probe ports"),
            )
            .output()
            .expect("run child TLS verification test");
        assert!(
            output.status.success(),
            "{case} TLS probe failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );

        let rest_events = rest.events();
        assert!(
            rest_events.contains("rest_request:GET /api/v10/gateway/bot"),
            "{case}: expected REST gateway lookup over trusted TLS, got {rest_events:?}"
        );
        let gateway_events = gateway.events();
        if let Some(rejected_rest) = rejected_rest {
            let events = rejected_rest.events();
            assert!(
                events.contains("tls_error:") && !events.contains("rest_request:"),
                "{case}: expected REST handshake rejection, got {events:?}"
            );
            assert!(
                gateway_events.contains("tls_error:") && !gateway_events.contains("ws_upgraded"),
                "{case}: expected Gateway handshake rejection, got {gateway_events:?}"
            );
        } else {
            assert!(
                gateway_events.contains("ws_upgraded") && gateway_events.contains("ws_op:2"),
                "expected Gateway upgrade and Identify over trusted TLS, got {gateway_events:?}"
            );
        }
    }
}

#[tokio::test]
#[ignore = "invoked in an isolated process by the TLS verification test"]
#[instrument]
async fn serenity_native_tls_probe_child() {
    let ports = env::var(PROBE_PORTS).expect("probe server ports");
    let (rest, rejected_rest): (u16, Option<u16>) =
        serde_json::from_str(&ports).expect("decode probe ports");
    let http = |port| {
        HttpBuilder::new("synthetic-bot-token")
            .proxy(format!("https://localhost:{port}"))
            .ratelimiter_disabled(true)
            .build()
    };
    if let Some(port) = rejected_rest {
        let error = http(port)
            .get_bot_gateway()
            .await
            .expect_err("Serenity REST must reject the invalid certificate");
        assert!(matches!(error, serenity::Error::Http(_)), "{error:?}");
    }

    let http = http(rest);
    let bot_gateway = http
        .get_bot_gateway()
        .await
        .expect("trusted REST gateway lookup");
    assert_eq!(bot_gateway.shards, 1);
    let mut client = ClientBuilder::new_with_http(http, GatewayIntents::empty())
        .await
        .expect("build Serenity client for Gateway TLS");
    let seconds = if rejected_rest.is_some() { 2 } else { 10 };
    let start = tokio::time::timeout(Duration::from_secs(seconds), client.start()).await;
    if rejected_rest.is_none() {
        assert!(
            start
                .expect("trusted Gateway should finish within timeout")
                .is_err(),
            "synthetic close code 4004 should stop the client after Identify"
        );
    } else {
        client.shard_manager.shutdown_all().await;
    }
}
