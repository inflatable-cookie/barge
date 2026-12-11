use std::net::{Ipv4Addr, Shutdown, SocketAddrV4};

use barge_machine::{
    DaemonClient, MachineLink, Path as Route, ServiceForward, ServicePort, ServiceStart,
    SERVICE_TUNNEL_PROTOCOL,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream as AsyncStream;

use super::*;

const ID: &str = "tunnel-service";
const CONNECT: &str = "/v1/services/tunnel-service/ports/http/connect";
const WEBSOCKET_REQUEST: &str = "GET /echo HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
const WEBSOCKET_RESPONSE: &str = "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";
const MASKED_HELLO: [u8; 8] = [0x81, 0x82, 1, 2, 3, 4, b'h' ^ 1, b'i' ^ 2];

#[test]
fn authenticated_forward_relays_tcp_and_websocket_until_service_stop() {
    let key = [0xab; 32];
    let server = TestServer::start_with_auth(
        RunsConfig {
            enabled: true,
            mode: Some(RunMode::Workstation),
            volume: Some("Builds".to_owned()),
            max_services: 1,
            max_service_tunnels: 2,
            ..RunsConfig::default()
        },
        None,
        Arc::new(NoPower),
        None,
        Some(&key),
    );
    let unsigned = DaemonClient::at(format!("http://{}", server.addr));
    let signed = unsigned.clone().with_client_key("legacy", key.to_vec());
    assert_eq!(
        request_at(
            server.addr,
            "GET",
            CONNECT,
            b"",
            &[
                ("Connection", "Upgrade"),
                ("Upgrade", SERVICE_TUNNEL_PROTOCOL)
            ]
        )
        .0,
        401
    );
    let fixture = GitFixture::new(&[("a.txt", "tunnel fixture")]);
    let repo = "https://example.invalid/tunnel.git";
    let upload_path = "/v1/runs/upload";
    let upload = serde_json::to_vec(&RunUploadRequest::new(
        "seed-tunnel",
        repo,
        Some(base64::encode(&fixture.bundle)),
        None,
    ))
    .unwrap();
    let timestamp = (barged::SystemClock.now_unix_ms() / 1000).to_string();
    let nonce = "00".repeat(16);
    let signature = auth::sign(&key, "POST", upload_path, &timestamp, &nonce, &upload).unwrap();
    let digest = auth::hex(&Sha256::digest(&upload));
    assert_eq!(
        request_at(
            server.addr,
            "POST",
            upload_path,
            &upload,
            &[
                (source_upload::SHA256_HEADER, digest.as_str()),
                (auth::CLIENT_ID, "legacy"),
                (auth::TIMESTAMP, &timestamp),
                (auth::NONCE, &nonce),
                (auth::SIGNATURE, &signature),
            ]
        )
        .0,
        200
    );

    let mut run = sleep_run(ID, repo, &fixture, 0, 0);
    run.version = RunVersion::V2;
    run.env
        .insert("RUN_TUNNEL_TEST_FIXTURE".to_owned(), "1".to_owned());
    run.command = vec![
        std::env::current_exe()
            .unwrap()
            .into_os_string()
            .into_string()
            .unwrap(),
        "--exact".to_owned(),
        "tunnels::tunnel_server_fixture".to_owned(),
        "--nocapture".to_owned(),
    ];
    let ports = ["http", "idle"]
        .into_iter()
        .zip([4173, 4174])
        .map(|(name, port)| ServicePort {
            name: name.to_owned(),
            port,
        })
        .collect();
    with_loopback_completion(server.addr, || {
        signed
            .service_start(&ServiceStart::new(run, None, ports))
            .unwrap();
        let mut logs = BufReader::new(signed.service_follow_logs(ID).unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(
                logs.read_line(&mut line).unwrap(),
                0,
                "tunnel fixture ended before readiness"
            );
            if line.contains("tunnel fixture listening") {
                break;
            }
        }
    });

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(20),
            exercise_forward(signed, &server.clock),
        )
        .await
        .unwrap();
    });
}

async fn exercise_forward(client: DaemonClient, clock: &AtomicClock) {
    let status = loop {
        let status = client.service_status(ID).unwrap();
        if status.phase == barge_machine::ServicePhase::Running {
            break status;
        }
        tokio::task::yield_now().await;
    };
    assert_eq!(status.active_tunnels, Some(0));
    let error = client.service_connect(ID, "missing").await.unwrap_err();
    assert!(error.message().contains("HTTP 404"), "{error}");
    // The idle listener remains open but does not accept. Verification times
    // out for this connection without ending the otherwise healthy service.
    let error = client.service_connect(ID, "idle").await.unwrap_err();
    assert!(error.message().contains("HTTP 502"), "{error}");
    assert_eq!(
        client.service_status(ID).unwrap().phase,
        barge_machine::ServicePhase::Running
    );

    let link = MachineLink::new(vec![(Route::Lan, client.clone())], None);
    let forward = ServiceForward::bind(
        link,
        status,
        vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))],
    )
    .await
    .unwrap();
    let address = forward.ports().next().unwrap().local_address;
    let worker = tokio::spawn(forward.run(true, |port, error| panic!("{port}: {error}")));

    let mut echo = AsyncStream::connect(address).await.unwrap();
    echo.write_all(b"E\x00round trip").await.unwrap();
    echo.shutdown().await.unwrap();
    let mut reply = Vec::new();
    echo.read_to_end(&mut reply).await.unwrap();
    assert_eq!(reply, b"\x00round trip");
    drop(echo);

    let mut server_half = AsyncStream::connect(address).await.unwrap();
    server_half.write_all(b"C").await.unwrap();
    assert_eq!(server_half.read(&mut [0]).await.unwrap(), 0);
    wait_for_count(&client, 1).await;
    server_half.write_all(b"after FIN").await.unwrap();
    server_half.shutdown().await.unwrap();
    wait_for_count(&client, 0).await;

    let mut websocket = tokio::io::BufReader::new(AsyncStream::connect(address).await.unwrap());
    websocket
        .write_all(WEBSOCKET_REQUEST.as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    while !response.ends_with("\r\n\r\n") {
        assert_ne!(websocket.read_line(&mut response).await.unwrap(), 0);
    }
    assert_eq!(response, WEBSOCKET_RESPONSE);
    websocket.write_all(&MASKED_HELLO).await.unwrap();
    let mut frame = [0; 4];
    websocket.read_exact(&mut frame).await.unwrap();
    assert_eq!(&frame, b"\x81\x02hi");

    // Count both an open WebSocket via the listener and a direct tunnel.
    let mut held = client.service_connect(ID, "http").await.unwrap();
    held.write_all(b"H").await.unwrap();
    assert_eq!(held.read_u8().await.unwrap(), b'+');
    assert_eq!(client.service_status(ID).unwrap().active_tunnels, Some(2));
    let error = client.service_connect(ID, "http").await.unwrap_err();
    assert!(error.message().contains("tunnel limit is 2"), "{error}");

    let shortened = client.service_renew(ID, Some(2)).unwrap();
    clock.advance_ms(1_000);
    clock.advance_run_ms(1_000);
    loop {
        let status = client.service_status(ID).unwrap();
        if status.lease_until_unix_ms > shortened.lease_until_unix_ms {
            assert_eq!(status.lease_ttl_s, Some(2));
            break;
        }
        tokio::task::yield_now().await;
    }

    client.service_stop(ID).unwrap();
    assert_eq!(held.read(&mut [0]).await.unwrap(), 0);
    assert_eq!(websocket.read(&mut [0]).await.unwrap(), 0);
    let ended = worker.await.unwrap().unwrap_err();
    assert!(ended.message().contains(ID), "{ended}");
    wait_for_refused(address).await;
    wait_for_count(&client, 0).await;
    let error = client.service_connect(ID, "http").await.unwrap_err();
    assert!(error.message().contains("HTTP 409"), "{error}");
}

async fn wait_for_count(client: &DaemonClient, count: usize) {
    loop {
        if client.service_status(ID).unwrap().active_tunnels == Some(count) {
            return;
        }
        tokio::task::yield_now().await;
    }
}

/// Wait until nothing listens on the forward's former port anymore.
///
/// Stopping the service ends the forward, but under parallel load a last
/// handshake can still complete while the listener is closing, so a single
/// immediate connect may briefly succeed before the reset arrives. Poll with
/// a deadline instead of asserting one refused connect.
async fn wait_for_refused(address: SocketAddrV4) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if AsyncStream::connect(&address).await.is_err() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "forward port {address} still answers after service stop"
        );
        tokio::task::yield_now().await;
    }
}

// Re-entered as the workstation command and stopped with the service.
#[test]
fn tunnel_server_fixture() {
    if std::env::var_os("RUN_TUNNEL_TEST_FIXTURE").is_none() {
        return;
    }
    let port: u16 = std::env::var("BARGE_PORT_HTTP").unwrap().parse().unwrap();
    let listener = bind_service_port(port);
    let idle: u16 = std::env::var("BARGE_PORT_IDLE").unwrap().parse().unwrap();
    let _idle = bind_service_port(idle);
    println!("tunnel fixture listening");
    for stream in listener.incoming() {
        thread::spawn(move || fixture_connection(stream.unwrap()).unwrap());
    }
}

fn fixture_connection(stream: TcpStream) -> std::io::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut kind = [0];
    stream.read_exact(&mut kind)?;
    match kind[0] {
        b'E' => {
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes)?;
            stream.get_mut().write_all(&bytes)?;
        }
        b'C' => {
            stream.get_ref().shutdown(Shutdown::Write)?;
            let mut after = Vec::new();
            stream.read_to_end(&mut after)?;
            assert_eq!(after, b"after FIN");
        }
        b'H' => {
            stream.get_mut().write_all(b"+")?;
            std::io::copy(&mut stream, &mut std::io::sink())?;
        }
        b'G' => {
            let mut request = String::from("G");
            while !request.ends_with("\r\n\r\n") {
                assert_ne!(stream.read_line(&mut request)?, 0);
            }
            assert_eq!(request, WEBSOCKET_REQUEST);
            stream.get_mut().write_all(WEBSOCKET_RESPONSE.as_bytes())?;
            let mut frame = [0; 8];
            stream.read_exact(&mut frame)?;
            assert_eq!(frame, MASKED_HELLO);
            stream.get_mut().write_all(b"\x81\x02hi")?;
            std::io::copy(&mut stream, &mut std::io::sink())?;
        }
        other => panic!("fixture received an unknown command {other}"),
    }
    Ok(())
}
