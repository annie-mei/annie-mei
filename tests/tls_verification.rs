use std::env;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serenity::client::ClientBuilder;
use serenity::http::HttpBuilder;
use serenity::model::gateway::GatewayIntents;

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
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_nanos();
        let path = env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).expect("create temp test directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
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
    fn start(
        script_path: &Path,
        mode: &str,
        cert: &Path,
        key: &Path,
        gw_url: &str,
        events_path: PathBuf,
    ) -> Self {
        let mut child = Command::new("python3")
            .arg(script_path)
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
        let mut reader = BufReader::new(stdout);
        let mut port_line = String::new();
        reader
            .read_line(&mut port_line)
            .expect("read mock server port");
        let port: u16 = port_line
            .trim()
            .parse()
            .expect("mock server should print a valid TCP port");

        Self {
            child,
            port,
            events_path,
        }
    }

    fn events(&self) -> String {
        fs::read_to_string(&self.events_path).unwrap_or_default()
    }
}

impl Drop for MockTlsServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_openssl(args: &[&str]) {
    let output = Command::new("openssl")
        .args(args)
        .output()
        .expect("invoke openssl CLI");
    assert!(
        output.status.success(),
        "openssl {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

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

    run_openssl(&[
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
    ]);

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

        run_openssl(&[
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
        ]);
        run_openssl(&[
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
        ]);
        (cert, key)
    };

    let (valid_cert, valid_key) = make_leaf("valid", "DNS:localhost,IP:127.0.0.1");
    let (wrong_host_cert, wrong_host_key) = make_leaf("wrong-host", "DNS:wrong-host.invalid");

    let untrusted_key = dir.join("untrusted.key");
    let untrusted_cert = dir.join("untrusted.pem");
    run_openssl(&[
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
    ]);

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
fn serenity_native_tls_verifies_certificates_hostnames_rest_and_gateway() {
    let dir = TempDir::new("annie-mei-tls-verify");
    let script_path = dir.path().join("mock_tls_server.py");
    fs::write(&script_path, MOCK_SERVER_SCRIPT).expect("write mock TLS server script");

    let (
        ca_cert,
        valid_cert,
        valid_key,
        wrong_host_cert,
        wrong_host_key,
        untrusted_cert,
        untrusted_key,
    ) = generate_test_pki(dir.path());

    let gw_valid = MockTlsServer::start(
        &script_path,
        "gateway",
        &valid_cert,
        &valid_key,
        "",
        dir.path().join("gw-valid.log"),
    );
    let gw_untrusted = MockTlsServer::start(
        &script_path,
        "gateway",
        &untrusted_cert,
        &untrusted_key,
        "",
        dir.path().join("gw-untrusted.log"),
    );
    let gw_wrong_host = MockTlsServer::start(
        &script_path,
        "gateway",
        &wrong_host_cert,
        &wrong_host_key,
        "",
        dir.path().join("gw-wrong-host.log"),
    );

    let rest_valid = MockTlsServer::start(
        &script_path,
        "rest",
        &valid_cert,
        &valid_key,
        &format!("wss://localhost:{}", gw_valid.port),
        dir.path().join("rest-valid.log"),
    );
    let rest_for_untrusted_gw = MockTlsServer::start(
        &script_path,
        "rest",
        &valid_cert,
        &valid_key,
        &format!("wss://localhost:{}", gw_untrusted.port),
        dir.path().join("rest-for-untrusted-gw.log"),
    );
    let rest_for_wrong_host_gw = MockTlsServer::start(
        &script_path,
        "rest",
        &valid_cert,
        &valid_key,
        &format!("wss://localhost:{}", gw_wrong_host.port),
        dir.path().join("rest-for-wrong-host-gw.log"),
    );
    let rest_untrusted = MockTlsServer::start(
        &script_path,
        "rest",
        &untrusted_cert,
        &untrusted_key,
        "",
        dir.path().join("rest-untrusted.log"),
    );
    let rest_wrong_host = MockTlsServer::start(
        &script_path,
        "rest",
        &wrong_host_cert,
        &wrong_host_key,
        "",
        dir.path().join("rest-wrong-host.log"),
    );

    let current_exe = env::current_exe().expect("resolve current test binary");
    let output = Command::new(current_exe)
        .args([
            "--exact",
            "serenity_native_tls_probe_child",
            "--ignored",
            "--nocapture",
        ])
        .env("SSL_CERT_FILE", &ca_cert)
        .env("SSL_CERT_DIR", dir.path())
        .env("ANNIE_TLS_REST_VALID_PORT", rest_valid.port.to_string())
        .env(
            "ANNIE_TLS_REST_UNTRUSTED_PORT",
            rest_untrusted.port.to_string(),
        )
        .env(
            "ANNIE_TLS_REST_WRONG_HOST_PORT",
            rest_wrong_host.port.to_string(),
        )
        .env(
            "ANNIE_TLS_REST_FOR_UNTRUSTED_GW_PORT",
            rest_for_untrusted_gw.port.to_string(),
        )
        .env(
            "ANNIE_TLS_REST_FOR_WRONG_HOST_GW_PORT",
            rest_for_wrong_host_gw.port.to_string(),
        )
        .output()
        .expect("run child TLS verification test");

    assert!(
        output.status.success(),
        "child TLS verification failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let rest_valid_events = rest_valid.events();
    assert!(
        rest_valid_events.contains("rest_request:GET /api/v10/gateway/bot"),
        "expected Discord REST gateway lookup over valid TLS; events: {rest_valid_events:?}"
    );

    let rest_untrusted_events = rest_untrusted.events();
    assert!(
        rest_untrusted_events.contains("tls_error:")
            && !rest_untrusted_events.contains("rest_request:"),
        "REST client must reject untrusted certificates during TLS handshake; events: {rest_untrusted_events:?}"
    );

    let rest_wrong_host_events = rest_wrong_host.events();
    assert!(
        rest_wrong_host_events.contains("tls_error:")
            && !rest_wrong_host_events.contains("rest_request:"),
        "REST client must reject hostname mismatches during TLS handshake; events: {rest_wrong_host_events:?}"
    );

    let gw_valid_events = gw_valid.events();
    assert!(
        gw_valid_events.contains("ws_upgraded") && gw_valid_events.contains("ws_op:2"),
        "expected Discord Gateway WSS handshake + Identify (op 2) over valid TLS; events: {gw_valid_events:?}"
    );

    let gw_untrusted_events = gw_untrusted.events();
    assert!(
        gw_untrusted_events.contains("tls_error:") && !gw_untrusted_events.contains("ws_upgraded"),
        "Gateway WSS client must reject untrusted certificates during TLS handshake; events: {gw_untrusted_events:?}"
    );

    let gw_wrong_host_events = gw_wrong_host.events();
    assert!(
        gw_wrong_host_events.contains("tls_error:")
            && !gw_wrong_host_events.contains("ws_upgraded"),
        "Gateway WSS client must reject mismatched hostnames during TLS handshake; events: {gw_wrong_host_events:?}"
    );
}

#[tokio::test]
#[ignore = "invoked in an isolated process by serenity_native_tls_verifies_certificates_hostnames_rest_and_gateway"]
async fn serenity_native_tls_probe_child() {
    let rest_valid_port = env::var("ANNIE_TLS_REST_VALID_PORT").expect("valid rest port");
    let rest_untrusted_port =
        env::var("ANNIE_TLS_REST_UNTRUSTED_PORT").expect("untrusted rest port");
    let rest_wrong_host_port =
        env::var("ANNIE_TLS_REST_WRONG_HOST_PORT").expect("wrong-host rest port");
    let rest_for_untrusted_gw_port =
        env::var("ANNIE_TLS_REST_FOR_UNTRUSTED_GW_PORT").expect("rest port for untrusted gw");
    let rest_for_wrong_host_gw_port =
        env::var("ANNIE_TLS_REST_FOR_WRONG_HOST_GW_PORT").expect("rest port for wrong-host gw");

    // 1. REST succeeds against trusted CA with matching hostname.
    let valid_http = HttpBuilder::new("synthetic-bot-token")
        .proxy(format!("https://localhost:{rest_valid_port}"))
        .ratelimiter_disabled(true)
        .build();
    let bot_gateway = valid_http
        .get_bot_gateway()
        .await
        .expect("Serenity REST should succeed against trusted CA with matching hostname");
    assert_eq!(bot_gateway.shards, 1);

    // 2. REST rejects untrusted self-signed certificate.
    let untrusted_http = HttpBuilder::new("synthetic-bot-token")
        .proxy(format!("https://localhost:{rest_untrusted_port}"))
        .ratelimiter_disabled(true)
        .build();
    let untrusted_err = untrusted_http
        .get_bot_gateway()
        .await
        .expect_err("Serenity REST must reject untrusted certificates");
    let untrusted_msg = format!("{untrusted_err:?}");
    assert!(
        untrusted_msg.contains("Http("),
        "expected HTTP/TLS transport error, got: {untrusted_msg}"
    );

    // 3. REST rejects certificate signed by trusted CA with mismatched hostname.
    let wrong_host_http = HttpBuilder::new("synthetic-bot-token")
        .proxy(format!("https://localhost:{rest_wrong_host_port}"))
        .ratelimiter_disabled(true)
        .build();
    let wrong_host_err = wrong_host_http
        .get_bot_gateway()
        .await
        .expect_err("Serenity REST must reject hostname mismatches even for trusted CAs");
    let wrong_host_msg = format!("{wrong_host_err:?}");
    assert!(
        wrong_host_msg.contains("Http("),
        "expected HTTP/TLS transport error, got: {wrong_host_msg}"
    );

    // 4. Gateway WSS succeeds against trusted CA with matching hostname, completes Identify,
    //    and exits cleanly on Discord close code 4004.
    let mut valid_client = ClientBuilder::new_with_http(valid_http, GatewayIntents::empty())
        .await
        .expect("build Serenity client for valid gateway TLS");
    let valid_start = tokio::time::timeout(Duration::from_secs(10), valid_client.start())
        .await
        .expect("valid gateway TLS test should finish within timeout");
    assert!(
        valid_start.is_err(),
        "synthetic close code 4004 should stop client cleanly after Identify"
    );

    // 5. Gateway WSS rejects untrusted certificate (never upgrades to WebSocket).
    let untrusted_gw_http = HttpBuilder::new("synthetic-bot-token")
        .proxy(format!("https://localhost:{rest_for_untrusted_gw_port}"))
        .ratelimiter_disabled(true)
        .build();
    let mut untrusted_gw_client =
        ClientBuilder::new_with_http(untrusted_gw_http, GatewayIntents::empty())
            .await
            .expect("build Serenity client for untrusted gateway TLS");
    let _ = tokio::time::timeout(Duration::from_secs(2), untrusted_gw_client.start()).await;
    untrusted_gw_client.shard_manager.shutdown_all().await;

    // 6. Gateway WSS rejects trusted CA certificate with mismatched hostname (never upgrades).
    let wrong_host_gw_http = HttpBuilder::new("synthetic-bot-token")
        .proxy(format!("https://localhost:{rest_for_wrong_host_gw_port}"))
        .ratelimiter_disabled(true)
        .build();
    let mut wrong_host_gw_client =
        ClientBuilder::new_with_http(wrong_host_gw_http, GatewayIntents::empty())
            .await
            .expect("build Serenity client for wrong-host gateway TLS");
    let _ = tokio::time::timeout(Duration::from_secs(2), wrong_host_gw_client.start()).await;
    wrong_host_gw_client.shard_manager.shutdown_all().await;
}
