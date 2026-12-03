//! Discovery supplies a transport address. Authentication always uses the installed
//! site CA and the stable service name, including on requests following a restart.
use crate::http_response::SuccessResponse;
use crate::identity::Identity;
use reqwest::{
    blocking::Client,
    dns::{Addrs, Name, Resolve, Resolving},
};
use std::{
    fs,
    io::{self, Read},
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream,
    tungstenite::{
        handshake::client::{Request, Response},
        protocol::WebSocketConfig,
    },
};

pub const HOST: &str = "wccs-site.invalid";
pub const ORIGIN: &str = "https://wccs-site.invalid";
const BEACON: &[u8] = b"WCCS-DISCOVER/1";
const PORT: u16 = 48731;

pub fn enabled(identity: &Identity) -> bool {
    reqwest::Url::parse(&identity.server).is_ok_and(|url| url.host_str() == Some(HOST))
}

fn installed(path: &Path) -> io::Result<bool> {
    let identity = serde_json::from_slice(&fs::read(path)?)?;
    Ok(enabled(&identity))
}

fn tls(path: &Path) -> crate::host::Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(fs::read(path.with_extension("site-ca.der"))?.into())?;
    Ok(rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth())
}

pub fn address(path: &Path) -> io::Result<Ipv4Addr> {
    fs::read_to_string(path.with_extension("discovery.ip"))?
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "site_address_invalid"))
}

struct SiteResolver(PathBuf);
impl Resolve for SiteResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let result = if name.as_str() == HOST {
            address(&self.0)
                .map(|ip| Box::new(std::iter::once(SocketAddr::from((ip, 443)))) as Addrs)
        } else {
            Err(io::Error::other("unexpected_site_hostname"))
        };
        Box::pin(async move { Ok(result?) })
    }
}

pub fn client(path: &Path, timeout: u64, connect: u64) -> io::Result<Client> {
    let mut builder = Client::builder()
        .timeout(Duration::from_secs(timeout))
        .connect_timeout(Duration::from_secs(connect))
        .redirect(reqwest::redirect::Policy::none());
    if installed(path)? {
        builder = builder
            .no_proxy()
            .https_only(true)
            .use_preconfigured_tls(tls(path).map_err(io::Error::other)?)
            .dns_resolver(Arc::new(SiteResolver(path.to_owned())))
            .pool_max_idle_per_host(0);
    }
    builder.build().map_err(io::Error::other)
}

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
pub async fn websocket(
    path: &Path,
    request: Request,
    config: WebSocketConfig,
) -> crate::host::Result<(Socket, Response)> {
    if request.uri().host() != Some(HOST) {
        return Ok(
            tokio_tungstenite::connect_async_with_config(request, Some(config), false).await?,
        );
    }
    if request.uri().scheme_str() != Some("wss") {
        return Err("site_wss_required".into());
    }
    let stream = tokio::net::TcpStream::connect((address(path)?, 443)).await?;
    let connector = Connector::Rustls(Arc::new(tls(path)?));
    Ok(tokio_tungstenite::client_async_tls_with_config(
        request,
        stream,
        Some(config),
        Some(connector),
    )
    .await?)
}

fn verify(path: &Path, candidate: SocketAddr) -> crate::host::Result<()> {
    let client = Client::builder()
        .no_proxy()
        .https_only(true)
        .use_preconfigured_tls(tls(path)?)
        .resolve(HOST, candidate)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()?;
    let response = client
        .get(format!("{ORIGIN}/api/ready"))
        .send()?
        .require_success()?;
    verify_ready_body(response)
}

fn verify_ready_body(response: impl Read) -> crate::host::Result<()> {
    let mut bytes = Vec::new();
    response.take(1025).read_to_end(&mut bytes)?;
    if bytes.len() > 1024 {
        return Err("site_readiness_response_too_large".into());
    }
    let body: serde_json::Value = serde_json::from_slice(&bytes)?;
    if body["service"] != "wccs" || body["ready"] != true {
        return Err("site_controller_not_ready".into());
    }
    Ok(())
}

fn receive(path: &Path, stop: &AtomicBool) -> crate::host::Result<()> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PORT))?;
    socket.set_read_timeout(Some(Duration::from_millis(500)))?;
    let mut buf = [0_u8; 64];
    let mut last_probe = None;
    while !stop.load(Ordering::Relaxed) {
        let (count, peer) = match socket.recv_from(&mut buf) {
            Ok(packet) => packet,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(e) if e.raw_os_error() == Some(10040) => continue, // Oversized Windows datagram.
            Err(e) => return Err(e.into()),
        };
        let std::net::IpAddr::V4(ip) = peer.ip() else {
            continue;
        };
        if &buf[..count] != BEACON
            || address(path).ok() == Some(ip)
            || last_probe.is_some_and(|last: Instant| last.elapsed() < Duration::from_secs(2))
        {
            continue;
        }
        last_probe = Some(Instant::now());
        // Prefer the current healthy controller. A beacon carries no credentials or authority.
        if let Ok(old) = address(path)
            && verify(path, SocketAddr::from((old, 443))).is_ok()
        {
            continue;
        }
        if verify(path, SocketAddr::from((ip, 443))).is_ok() {
            crate::local_state::persist(
                &path.with_extension("discovery.ip"),
                ip.to_string().as_bytes(),
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

pub fn worker(path: PathBuf, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        if let Err(error) = receive(&path, &stop) {
            eprintln!("site_discovery_unavailable {error}");
            for _ in 0..10 {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::verify_ready_body;

    #[test]
    fn readiness_requires_a_complete_bounded_document() {
        let mut bytes = br#"{"service":"wccs","ready":true}"#.to_vec();
        bytes.resize(1024, b' ');
        assert!(verify_ready_body(bytes.as_slice()).is_ok());
        bytes.push(b' ');
        assert!(verify_ready_body(bytes.as_slice()).is_err());
        assert!(verify_ready_body(br#"{"service":"wccs","ready":false}"#.as_slice()).is_err());
    }
}
