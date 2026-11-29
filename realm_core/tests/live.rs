use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

use realm_core::endpoint::{BindOpts, ConnectOpts, Endpoint, RemoteAddr};
use realm_core::live::LiveEndpoint;
use realm_core::tcp::run_tcp_live;
use realm_core::udp::run_udp_live;

fn free_port() -> u16 {
    let sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    sock.local_addr().unwrap().port()
}

fn endpoint(port: u16, remote: SocketAddr) -> Endpoint {
    Endpoint {
        laddr: format!("127.0.0.1:{}", port).parse().unwrap(),
        raddr: RemoteAddr::SocketAddr(remote),
        bind_opts: BindOpts::default(),
        conn_opts: ConnectOpts {
            connect_timeout: 3,
            associate_timeout: 10,
            ..Default::default()
        },
        extra_raddrs: Vec::new(),
        sni: None,
    }
}

/// Answer every read with the backend id.
async fn tcp_backend(id: u8) -> SocketAddr {
    let lis = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = lis.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let (mut stream, _) = lis.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 64];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 || stream.write_all(&[id]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    addr
}

/// Answer every datagram with the backend id.
async fn udp_backend(id: u8) -> SocketAddr {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();

    tokio::spawn(async move {
        let mut buf = [0u8; 64];
        while let Ok((_, peer)) = sock.recv_from(&mut buf).await {
            let _ = sock.send_to(&[id], peer).await;
        }
    });

    addr
}

async fn tcp_ask(stream: &mut TcpStream) -> std::io::Result<u8> {
    stream.write_all(b"x").await?;
    let mut buf = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf)).await??;
    if n == 0 {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(buf[0])
}

async fn udp_ask(sock: &UdpSocket, realm: SocketAddr) -> u8 {
    sock.send_to(b"x", realm).await.unwrap();
    let mut buf = [0u8; 8];
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), sock.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, 1);
    buf[0]
}

#[tokio::test]
async fn tcp_update_keeps_unchanged_and_closes_changed() {
    let _ = env_logger::try_init();

    let (b1, b2) = (tcp_backend(1).await, tcp_backend(2).await);
    let port = free_port();
    let realm: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();

    let live = LiveEndpoint::new(endpoint(port, b1));
    let worker = tokio::spawn(run_tcp_live(live.clone()));
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut c1 = TcpStream::connect(realm).await.unwrap();
    assert_eq!(tcp_ask(&mut c1).await.unwrap(), 1);

    // reload with the same rule: the connection survives
    live.update(endpoint(port, b1), false, |_| false);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(tcp_ask(&mut c1).await.unwrap(), 1);

    // the rule changed: the old connection is closed, new ones use the new remote
    live.update(endpoint(port, b2), true, |_| false);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(tcp_ask(&mut c1).await.is_err());

    let mut c2 = TcpStream::connect(realm).await.unwrap();
    assert_eq!(tcp_ask(&mut c2).await.unwrap(), 2);

    // stop: connections closed, listener released
    live.stop();
    tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(tcp_ask(&mut c2).await.is_err());
    TcpListener::bind(realm).await.unwrap();
}

#[tokio::test]
async fn udp_update_keeps_unchanged_and_moves_changed() {
    let _ = env_logger::try_init();

    let (b1, b2) = (udp_backend(1).await, udp_backend(2).await);
    let port = free_port();
    let realm: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();

    let live = LiveEndpoint::new(endpoint(port, b1));
    let worker = tokio::spawn(run_udp_live(live.clone()));
    tokio::time::sleep(Duration::from_millis(200)).await;

    let cli = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    assert_eq!(udp_ask(&cli, realm).await, 1);

    live.update(endpoint(port, b1), false, |_| false);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(udp_ask(&cli, realm).await, 1);

    // the same client is moved to the new remote
    live.update(endpoint(port, b2), true, |_| false);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(udp_ask(&cli, realm).await, 2);

    live.stop();
    tokio::time::timeout(Duration::from_secs(3), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    UdpSocket::bind(realm).await.unwrap();
}

#[tokio::test]
async fn udp_ddns_change_closes_only_old_ip() {
    let _ = env_logger::try_init();

    let b1 = udp_backend(1).await;
    let port = free_port();
    let realm: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();

    let live = LiveEndpoint::new(endpoint(port, b1));
    tokio::spawn(run_udp_live(live.clone()));
    tokio::time::sleep(Duration::from_millis(200)).await;

    let cli = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    assert_eq!(udp_ask(&cli, realm).await, 1);

    let snap = live.load();
    let state = snap.route(None).state;
    assert!(!state.cancel_ip("10.9.9.9".parse().unwrap()));
    assert!(state.cancel_ip(b1.ip()));

    // a new association is opened right away
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(udp_ask(&cli, realm).await, 1);
    live.stop();
}
