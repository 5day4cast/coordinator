//! Fault-injection tests driving `run_relay(RelayListener::Tcp(...))` over real TCP sockets.

use std::net::SocketAddr;
use std::time::Duration;

use coordinator_escrow::lnurl_relay::{
    read_control, write_control, RelayRequest, RelayResponse, MAX_CONTROL_BYTES,
};
use coordinator_lnurl_relay::{run_relay, RelayListener};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn spawn_tcp_relay() -> (SocketAddr, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(run_relay(RelayListener::Tcp(listener)));
    (addr, handle)
}

async fn send_request_expect_rejected(addr: SocketAddr, req: &RelayRequest) {
    let mut client = TcpStream::connect(addr).await.unwrap();
    write_control(&mut client, req).await.unwrap();
    let resp: RelayResponse =
        tokio::time::timeout(Duration::from_secs(2), read_control(&mut client))
            .await
            .expect("relay timed out")
            .expect("relay closed before response");
    assert!(matches!(resp, RelayResponse::Rejected), "got {resp:?}");
}

#[tokio::test]
async fn rejects_malformed_and_oversized_control_frames_and_stays_healthy() {
    let (addr, handle) = spawn_tcp_relay().await;

    // 1. Oversized length prefix (> MAX_CONTROL_BYTES = 4096)
    {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_u32((MAX_CONTROL_BYTES + 1) as u32)
            .await
            .unwrap();
        let mut buf = [0u8; 16];
        let res = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf))
            .await
            .unwrap();
        assert!(matches!(res, Ok(0)) || res.is_err());
    }

    // 2. Zero-length frame prefix
    {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_u32(0).await.unwrap();
        let mut buf = [0u8; 16];
        let res = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf))
            .await
            .unwrap();
        assert!(matches!(res, Ok(0)) || res.is_err());
    }

    // 3. Malformed JSON & unknown field (deny_unknown_fields)
    for payload in [
        b"{not json" as &[u8],
        br#"{"Connect":{"address":"127.0.0.1:443","extra":1}}"#,
        br#"{"Resolve":{"host":"example.com","port":443,"extra":true}}"#,
        br#"{"Connect":{"address":"example.com:443"}}"#,
    ] {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_u32(payload.len() as u32).await.unwrap();
        client.write_all(payload).await.unwrap();
        let mut buf = [0u8; 16];
        let res = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf))
            .await
            .unwrap();
        assert!(matches!(res, Ok(0)) || res.is_err());
    }

    // Relay is still alive and serves subsequent requests.
    send_request_expect_rejected(
        addr,
        &RelayRequest::Connect {
            address: "127.0.0.1:443".parse().unwrap(),
        },
    )
    .await;

    handle.abort();
    let _ = handle.await;
}

#[tokio::test]
async fn rejects_ssrf_private_loopback_and_link_local_connect_targets() {
    let (addr, handle) = spawn_tcp_relay().await;

    for target in [
        "127.0.0.1:443",
        "10.0.0.1:443",
        "169.254.169.254:80",
        "172.16.0.1:443",
        "192.168.1.1:443",
        "100.64.0.1:443",
        "[::1]:443",
        "[fe80::1]:443",
        "[fc00::1]:443",
        "[::ffff:127.0.0.1]:443",
        "8.8.8.8:0",
    ] {
        send_request_expect_rejected(
            addr,
            &RelayRequest::Connect {
                address: target.parse().unwrap(),
            },
        )
        .await;
    }

    handle.abort();
    let _ = handle.await;
}

#[tokio::test]
async fn rejects_unsafe_dns_host_resolution_requests() {
    let (addr, handle) = spawn_tcp_relay().await;

    for (host, port) in [
        ("localhost", 443),
        ("service.onion", 443),
        ("service.ONION", 443),
        ("", 443),
        ("-leading.example.com", 443),
        ("trailing-.example.com", 443),
        ("a..b.example.com", 443),
        ("user@wallet.example", 443),
        ("host/path.example", 443),
        ("wallet.example", 0),
    ] {
        send_request_expect_rejected(
            addr,
            &RelayRequest::Resolve {
                host: host.into(),
                port,
            },
        )
        .await;
    }

    handle.abort();
    let _ = handle.await;
}

#[tokio::test]
async fn handles_abrupt_eof_and_rst_mid_control_without_degrading() {
    let (addr, handle) = spawn_tcp_relay().await;

    for _ in 0..10 {
        // Immediate EOF with 0 bytes.
        let s = TcpStream::connect(addr).await.unwrap();
        drop(s);

        // Partial length header + drop.
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(&[0x00, 0x00]).await.unwrap();
        drop(s);

        // Full length header + truncated body + drop.
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_u32(128).await.unwrap();
        s.write_all(b"{\"Connect\":").await.unwrap();
        drop(s);
    }

    // Relay still handles fresh requests cleanly.
    send_request_expect_rejected(
        addr,
        &RelayRequest::Resolve {
            host: "localhost".into(),
            port: 443,
        },
    )
    .await;

    handle.abort();
    let _ = handle.await;
}

#[tokio::test]
async fn sheds_excess_concurrent_connections_and_recovers_after_cleanup() {
    let (addr, handle) = spawn_tcp_relay().await;

    // Hold MAX_CONNECTIONS (64) sockets open with incomplete control frames so each child waits.
    let mut held = Vec::with_capacity(64);
    for _ in 0..64 {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_u32(32).await.unwrap();
        held.push(client);
    }

    // Wait briefly so the accept loop registers all 64 tasks in the JoinSet.
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Additional connections beyond the cap must be shed promptly (closed by the relay).
    let mut shed_count = 0usize;
    for _ in 0..8 {
        let mut extra = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 8];
        if let Ok(Ok(0) | Err(_)) =
            tokio::time::timeout(Duration::from_millis(500), extra.read(&mut buf)).await
        {
            shed_count += 1;
        }
    }
    assert!(
        shed_count >= 1,
        "expected excess connections past cap to be shed"
    );

    // Drop all stalled clients and verify the relay cleans up and accepts new traffic.
    drop(held);
    tokio::time::sleep(Duration::from_millis(150)).await;

    send_request_expect_rejected(
        addr,
        &RelayRequest::Connect {
            address: "127.0.0.1:443".parse().unwrap(),
        },
    )
    .await;

    handle.abort();
    let _ = handle.await;
}
