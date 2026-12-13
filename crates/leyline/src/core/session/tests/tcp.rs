use socket2::{Domain, SockRef, Socket, Type};
use tokio::net::{TcpListener, TcpStream};

use crate::{Browser, Platform, Session};

async fn limits(session: Option<Session>) -> (u32, usize, bool) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback socket");
    let address = listener.local_addr().expect("listener address");
    let stream = match session {
        Some(session) => session
            .inner
            .connector
            .dialer()
            .dial("127.0.0.1", address.port())
            .await
            .expect("session TCP connection"),
        None => TcpStream::connect(address).await.expect("loopback socket"),
    };
    let socket = SockRef::from(&stream);
    (
        socket.tcp_mss().expect("TCP MSS"),
        socket.recv_buffer_size().expect("receive buffer"),
        socket.tcp_nodelay().expect("TCP_NODELAY"),
    )
}

#[tokio::test]
async fn bare_tcp_uses_os_limits() {
    let native = limits(None).await;
    let bare = limits(Some(Session::builder().build().unwrap())).await;
    assert_eq!(bare.0, native.0);
    assert_eq!(bare.1, native.1);
    assert!(bare.2);
}

#[tokio::test]
async fn tcp_profiles_keep_mss_and_nodelay() {
    let profile = Platform::Linux.tcp_profile();
    let browser = Session::builder()
        .identity(crate::core::Identity::new(
            Browser::Chrome149,
            Platform::Linux,
        ))
        .build()
        .expect("Chrome session");
    let explicit = Session::builder()
        .tcp_profile(profile.clone())
        .build()
        .expect("TCP profile session");
    for session in [browser, explicit] {
        let (mss, _, nodelay) = limits(Some(session)).await;
        assert!(mss > 0 && mss <= profile.mss);
        assert!(nodelay);
    }
}

#[tokio::test]
async fn socket_config_keeps_explicit_buffer() {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None).expect("TCP socket");
    socket
        .set_recv_buffer_size(262_144)
        .expect("receive buffer override");
    let session = Session::builder()
        .recv_buffer_size(262_144)
        .build()
        .expect("socket configuration");
    let (_, buffer, _) = limits(Some(session)).await;
    assert_eq!(buffer, socket.recv_buffer_size().expect("receive buffer"));
}

#[tokio::test]
async fn each_address_family_keeps_its_own_local_address() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback socket");
    let url = format!(
        "http://127.0.0.1:{}/",
        listener.local_addr().expect("listener address").port()
    );
    let session = Session::builder()
        .local_address(std::net::IpAddr::from([127, 0, 0, 1]))
        .local_address(std::net::IpAddr::from(std::net::Ipv6Addr::LOCALHOST))
        .build()
        .expect("session");
    let peer = tokio::select! {
        accepted = listener.accept() => accepted.expect("accepted connection").1,
        sent = session.get(url).send() => panic!("no connection accepted: {:?}", sent.err()),
    };
    assert_eq!(peer.ip(), std::net::IpAddr::from([127, 0, 0, 1]));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn tcp_busy_poll_warns_and_connects_when_unprivileged() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback socket");
    let addr = listener.local_addr().expect("listener address");
    let session = Session::builder()
        .tcp_busy_poll(std::time::Duration::from_micros(50))
        .strict_socket_options(false)
        .build()
        .expect("session");
    let stream = session
        .inner
        .connector
        .dialer()
        .dial("127.0.0.1", addr.port())
        .await
        .expect("unprivileged SO_BUSY_POLL should warn and still connect");
    assert_eq!(stream.peer_addr().expect("peer"), addr);
}

#[test]
fn strict_socket_options_maps_only_option_errors_to_config_error() {
    let strict = crate::net::SocketOptions {
        strict: true,
        ..Default::default()
    };
    let connect_eperm = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    assert!(!strict.is_interface_config_error(&connect_eperm));
    let option_eperm = crate::net::SocketOptions::strict_option_error(std::io::Error::from(
        std::io::ErrorKind::PermissionDenied,
    ));
    assert!(strict.is_interface_config_error(&option_eperm));
    let non_strict = crate::net::SocketOptions::default();
    assert!(!non_strict.is_interface_config_error(&option_eperm));
}
