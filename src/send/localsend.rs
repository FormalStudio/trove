//! LocalSend protocol v2, sending only: <https://github.com/localsend/protocol>. This computer
//! announces itself while a sheet is open, and the others answer by registering here or by an
//! announcement of their own.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use trove_i18n::tr;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Device, Found, Job, Kind, Route, Source, State};

/// The protocol's multicast group and port.
pub const GROUP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 167), 53317);

/// How often a blocked read looks whether the transfer was cancelled or the sheet closed.
const POLL: Duration = Duration::from_millis(100);
const CHUNK: usize = 64 * 1024;
/// The most a device's answer may hold.
const ANSWER: u64 = 1 << 20;
/// A registration is one small request: these bound its head, its body and the whole exchange.
const HEAD: u64 = 8 * 1024;
const BODY: u64 = 16 * 1024;
const EXCHANGE: Duration = Duration::from_secs(2);
const HANDSHAKE: Duration = Duration::from_secs(5);
/// How long a device may take to confirm a cancelled session.
const CANCEL: Duration = Duration::from_secs(2);
/// Announcements prove nothing, so a sheet lists no more than this many.
const PEERS: usize = 64;

#[derive(Clone, Debug, PartialEq)]
pub struct Peer {
    pub address: SocketAddr,
    pub https: bool,
    /// The SHA-256 of its certificate when it speaks HTTPS.
    pub fingerprint: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Info {
    alias: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    device_model: Option<String>,
    #[serde(default)]
    device_type: Option<String>,
    fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    protocol: Option<String>,
    #[serde(default)]
    download: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    announce: Option<bool>,
}

fn own_info(port: u16, fingerprint: &str) -> Info {
    let host = std::fs::read_to_string("/etc/hostname")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty());
    Info {
        alias: host.unwrap_or_else(|| "Trove".to_owned()),
        version: "2.1".to_owned(),
        device_model: Some("Trove".to_owned()),
        device_type: Some("desktop".to_owned()),
        fingerprint: fingerprint.to_owned(),
        port: Some(port),
        // Nothing is received, so the listener needs no certificate.
        protocol: Some("http".to_owned()),
        download: false,
        announce: None,
    }
}

/// LocalSend serves HTTPS only to a client with a certificate, and refuses one whose fingerprint
/// is not the one it claims. Not `Debug`, so the key cannot end up in a log.
struct Identity {
    certificate: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    fingerprint: String,
}

/// This run's identity, made on the thread of the first search or transfer.
fn identity() -> io::Result<&'static Identity> {
    static OWN: OnceLock<Result<Identity, String>> = OnceLock::new();
    let own = OWN.get_or_init(|| make_identity().map_err(|e| e.to_string()));
    own.as_ref().map_err(|why| io::Error::other(why.clone()))
}

fn make_identity() -> Result<Identity, rcgen::Error> {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    let mut params = rcgen::CertificateParams::default();
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(rcgen::DnType::CommonName, "Trove");
    let certificate = CertificateDer::from(params.self_signed(&key)?);
    let fingerprint = fingerprint_of(&certificate);
    Ok(Identity { certificate, key: key.serialize_der().into(), fingerprint })
}

fn fingerprint_of(certificate: &[u8]) -> String {
    Sha256::digest(certificate).iter().map(|b| format!("{b:02X}")).collect()
}

pub struct Search {
    /// Dropped with the search, which the thread sees.
    _stop: flume::Sender<()>,
}

impl Search {
    pub fn start(group: Option<SocketAddrV4>, found: flume::Sender<Found>) -> Self {
        let (stop, stopped) = flume::bounded(0);
        if let Some(group) = group {
            let spawned = std::thread::Builder::new().name("trove-localsend".into()).spawn(move || {
                if let Err(why) = search(group, &stopped, &found) {
                    let note = tr!("LocalSend could not look for devices: {why}", why = why);
                    let _ = found.send(Found::Note(Source::LocalSend, Some(note)));
                }
            });
            drop(spawned);
        }
        Self { _stop: stop }
    }
}

fn search(group: SocketAddrV4, stopped: &flume::Receiver<()>, found: &flume::Sender<Found>) -> io::Result<()> {
    // The group's own port where it is free: LocalSend on this computer may hold it.
    let port = if group.ip().is_multicast() { group.port() } else { 0 };
    let any = |port| SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
    let udp = UdpSocket::bind(any(port)).or_else(|_| UdpSocket::bind(any(0)))?;
    if group.ip().is_multicast() {
        udp.join_multicast_v4(group.ip(), &Ipv4Addr::UNSPECIFIED)?;
    }
    udp.set_read_timeout(Some(POLL))?;
    let listener = TcpListener::bind(any(port)).or_else(|_| TcpListener::bind(any(0)))?;
    listener.set_nonblocking(true)?;
    let fingerprint = identity()?.fingerprint.as_str();
    let info = own_info(listener.local_addr()?.port(), fingerprint);
    let announcement =
        serde_json::to_vec(&Info { announce: Some(true), ..own_info(info.port.unwrap_or(0), fingerprint) })?;

    let mut peers: HashMap<String, Device> = HashMap::new();
    let mut buffer = vec![0; 8192];
    let mut rounds = 0u32;
    while !stopped.is_disconnected() {
        // Three announcements in the first two seconds, as datagrams get lost.
        if matches!(rounds, 0 | 5 | 20) {
            udp.send_to(&announcement, group)?;
        }
        rounds = rounds.saturating_add(1);
        let mut seen = Vec::new();
        if let Ok((read, from)) = udp.recv_from(&mut buffer)
            && let Ok(other) = serde_json::from_slice::<Info>(&buffer[..read])
        {
            seen.push((from.ip(), other));
        }
        // A few a round, so a flood of connections cannot keep the search from stopping.
        for (stream, from) in std::iter::from_fn(|| listener.accept().ok()).take(8) {
            if let Ok(other) = register(stream, &info) {
                seen.push((from.ip(), other));
            }
        }
        for (ip, other) in seen {
            if other.fingerprint == fingerprint {
                continue;
            }
            let (key, device) = device(ip, other, group.port());
            if replaces(peers.get(&key), &device) && (peers.len() < PEERS || peers.contains_key(&key)) {
                peers.insert(key, device);
                let mut devices: Vec<_> = peers.values().cloned().collect();
                devices.sort_by(|a, b| a.name.cmp(&b.name));
                let _ = found.send(Found::Devices(Source::LocalSend, devices));
            }
        }
    }
    Ok(())
}

fn device(ip: IpAddr, info: Info, default_port: u16) -> (String, Device) {
    let kind = match info.device_type.as_deref() {
        Some("mobile") => Kind::Phone,
        Some("desktop" | "web" | "headless" | "server") => Kind::Computer,
        _ => Kind::Unknown,
    };
    let peer = Peer {
        address: SocketAddr::new(ip, info.port.unwrap_or(default_port)),
        https: info.protocol.as_deref() != Some("http"),
        fingerprint: info.fingerprint.clone(),
    };
    let via = if peer.https { "LocalSend" } else { tr!("LocalSend, not encrypted") }.to_owned();
    let device = Device { name: info.alias, kind, via, problem: None, route: Route::LocalSend(peer) };
    (info.fingerprint, device)
}

/// Whether an announcement may change what is listed for its fingerprint. Anyone on the network
/// can announce any fingerprint: a move of an HTTPS device still has to show its certificate, but
/// nothing may turn it into plain HTTP, and a plain HTTP device keeps the address it came with.
fn replaces(listed: Option<&Device>, new: &Device) -> bool {
    let https = |d: &Device| matches!(&d.route, Route::LocalSend(peer) if peer.https);
    listed.is_none_or(|old| old != new && https(new))
}

/// Reads of one connection, all within the same deadline.
struct Within {
    stream: TcpStream,
    until: std::time::Instant,
}

impl Read for Within {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // nd-allow(clock-in-ui): a network deadline on a thread of its own
        let left = self.until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buffer)
    }
}

impl Write for Within {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Answers a device that found this computer: `POST /api/localsend/v2/register`.
fn register(stream: TcpStream, own: &Info) -> io::Result<Info> {
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(EXCHANGE))?;
    // nd-allow(clock-in-ui): a network deadline on a thread of its own
    let until = std::time::Instant::now() + EXCHANGE;
    let mut reader = BufReader::new(Within { stream, until });
    let mut line = String::new();
    reader.by_ref().take(HEAD).read_line(&mut line)?;
    let register = line.starts_with("POST /api/localsend/v2/register");
    let head = headers(&mut reader.by_ref().take(HEAD))?;
    let length = head.get("content-length").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let mut body = Vec::new();
    reader.by_ref().take(length.min(BODY)).read_to_end(&mut body)?;
    let stream = &mut reader.get_mut().stream;
    if !register {
        stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Err(io::ErrorKind::InvalidData.into());
    }
    let other = serde_json::from_slice(&body)?;
    let answer = serde_json::to_vec(own)?;
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        answer.len()
    )?;
    stream.write_all(&answer)?;
    Ok(other)
}

fn headers(reader: &mut impl BufRead) -> io::Result<HashMap<String, String>> {
    let mut all = HashMap::new();
    let mut reader = reader.take(ANSWER);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim_end().is_empty() {
            return Ok(all);
        }
        if let Some((name, value)) = line.split_once(':') {
            all.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
    }
}

/// Takes the certificate whose SHA-256 the device announced: each makes its own, so there is no
/// authority to ask.
#[derive(Debug)]
struct Pinned {
    fingerprint: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if fingerprint_of(end_entity).eq_ignore_ascii_case(&self.fingerprint) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(tr!("its certificate is not the one it announced").to_owned()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, signed, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, signed, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

trait Stream: Read + Write {}

impl<T: Read + Write> Stream for T {}

fn connect(peer: &Peer) -> io::Result<Box<dyn Stream>> {
    let tcp = TcpStream::connect_timeout(&peer.address, Duration::from_secs(5))?;
    tcp.set_write_timeout(Some(Duration::from_secs(30)))?;
    if !peer.https {
        tcp.set_read_timeout(Some(POLL))?;
        return Ok(Box::new(tcp));
    }
    let own = identity()?;
    // Deprecated for lacking post-quantum key exchange; the other provider needs a C toolchain.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { fingerprint: peer.fingerprint.clone(), provider }))
        .with_client_auth_cert(vec![own.certificate.clone()], own.key.clone_key().into())
        .map_err(io::Error::other)?;
    let name = ServerName::IpAddress(peer.address.ip().into());
    let mut session = ClientConnection::new(Arc::new(config), name).map_err(io::Error::other)?;
    // The handshake cannot resume after a timed out read, so it does not poll.
    // nd-allow(clock-in-ui): a network deadline on a thread of its own
    let mut handshake = Within { stream: tcp, until: std::time::Instant::now() + HANDSHAKE };
    while session.is_handshaking() {
        session.complete_io(&mut handshake)?;
    }
    let tcp = handshake.stream;
    tcp.set_read_timeout(Some(POLL))?;
    Ok(Box::new(StreamOwned::new(session, tcp)))
}

/// Reads through the socket's timeouts until there is something, the other side is done, or
/// `stop` says so.
struct Patient<'a> {
    stream: Box<dyn Stream>,
    stop: &'a dyn Fn() -> bool,
}

impl Read for Patient<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            if (self.stop)() {
                return Err(io::Error::other("cancelled"));
            }
            match self.stream.read(buffer) {
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                // A device that closes a TLS connection without saying so has still answered.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(0),
                read => return read,
            }
        }
    }
}

/// `POST target`: the status and the body.
fn post(
    peer: &Peer,
    target: &str,
    kind: &str,
    length: u64,
    body: &mut dyn Read,
    stop: &dyn Fn() -> bool,
    mut sent: impl FnMut(u64),
) -> io::Result<(u16, Vec<u8>)> {
    let mut stream = connect(peer)?;
    write!(
        stream,
        "POST {target} HTTP/1.1\r\nHost: {}\r\nContent-Type: {kind}\r\nContent-Length: {length}\r\n\
         Connection: close\r\n\r\n",
        peer.address
    )?;
    let mut chunk = vec![0; CHUNK];
    let mut left = length;
    while left > 0 {
        if stop() {
            return Err(io::Error::other("cancelled"));
        }
        let read = body.read(&mut chunk[..CHUNK.min(usize::try_from(left).unwrap_or(CHUNK))])?;
        if read == 0 {
            return Err(io::Error::other(tr!("a file got shorter while it was sent")));
        }
        stream.write_all(&chunk[..read])?;
        left -= read as u64;
        sent(read as u64);
    }
    stream.flush()?;
    response(BufReader::new(Patient { stream, stop }))
}

fn response(mut reader: impl BufRead) -> io::Result<(u16, Vec<u8>)> {
    let mut line = String::new();
    reader.by_ref().take(ANSWER).read_line(&mut line)?;
    let status = line.split_whitespace().nth(1).and_then(|s| s.parse().ok());
    let status = status.ok_or_else(|| io::Error::other(tr!("it did not answer")))?;
    let headers = headers(&mut reader)?;
    let mut body = Vec::new();
    if headers.get("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        loop {
            let mut size = String::new();
            reader.by_ref().take(64).read_line(&mut size)?;
            let size = u64::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| io::Error::other(tr!("its answer is cut short")))?;
            if size == 0 {
                break;
            }
            // Compared this way round: a size near `u64::MAX` would overflow a sum.
            if size > ANSWER - body.len() as u64 {
                return Err(io::Error::other(tr!("its answer is too long")));
            }
            reader.by_ref().take(size).read_to_end(&mut body)?;
            let mut end = [0; 2];
            reader.read_exact(&mut end)?;
        }
    } else {
        let length = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(ANSWER);
        reader.by_ref().take(length.min(ANSWER)).read_to_end(&mut body)?;
    }
    Ok((status, body))
}

/// A value for a query string.
fn encoded(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Offered {
    id: String,
    file_name: String,
    size: u64,
    file_type: String,
}

#[derive(Serialize)]
struct Prepare {
    info: Info,
    files: HashMap<String, Offered>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Accepted {
    session_id: String,
    files: HashMap<String, String>,
}

pub fn send(peer: Peer, job: Job) {
    let spawned = std::thread::Builder::new().name("trove-localsend-send".into()).spawn(move || {
        let mut session = None;
        let end = transfer(&peer, &job, &mut session);
        let state = if job.cancelled() {
            State::Cancelled
        } else {
            end.unwrap_or_else(|why| State::Failed(tr!("Could not send: {why}", why = why)))
        };
        // The other side drops what it has of a session that did not finish.
        if !matches!(state, State::Done | State::Partly { .. })
            && let Some(session) = session
        {
            let target = format!("/api/localsend/v2/cancel?sessionId={}", encoded(&session));
            // nd-allow(clock-in-ui): a network deadline on a thread of its own
            let until = std::time::Instant::now() + CANCEL;
            // nd-allow(clock-in-ui): as above
            let late = || std::time::Instant::now() >= until;
            let _ = post(&peer, &target, "application/json", 0, &mut io::empty(), &late, |_| {});
        }
        job.report(state);
    });
    drop(spawned);
}

fn transfer(peer: &Peer, job: &Job, session: &mut Option<String>) -> io::Result<State> {
    let mut files = HashMap::new();
    let mut paths = Vec::new();
    let mut total = 0;
    for (i, path) in job.paths.iter().enumerate() {
        let meta = std::fs::metadata(path)?;
        if !meta.is_file() {
            return Ok(State::Failed(tr!("Only files can be sent").to_owned()));
        }
        let id = i.to_string();
        let file_name = path.file_name().map_or_else(|| id.clone(), |n| n.to_string_lossy().into_owned());
        let file_type = mime_guess::from_path(path).first_or_octet_stream().to_string();
        files.insert(id.clone(), Offered { id: id.clone(), file_name, size: meta.len(), file_type });
        paths.push((id, path, meta.len()));
        total += meta.len();
    }
    let prepare = serde_json::to_vec(&Prepare { info: own_info(GROUP.port(), &identity()?.fingerprint), files })?;
    let mut target = "/api/localsend/v2/prepare-upload".to_owned();
    if let Some(pin) = &job.pin {
        target = format!("{target}?pin={}", encoded(pin));
    }
    let stop = || job.cancelled();
    // Answers once somebody on the other side has.
    let (status, body) =
        post(peer, &target, "application/json", prepare.len() as u64, &mut prepare.as_slice(), &stop, |_| {})?;
    let accepted: Accepted = match status {
        200 => serde_json::from_slice(&body)?,
        // Nothing to upload: none of the files was accepted.
        204 => return Ok(none_taken()),
        401 => return Ok(State::NeedsPin { wrong: job.pin.is_some() }),
        403 => return Ok(State::Declined),
        409 => return Ok(State::Failed(tr!("It is busy with another transfer").to_owned())),
        429 => return Ok(State::Failed(tr!("Too many wrong PINs, try again later").to_owned())),
        other => return Ok(State::Failed(tr!("It answered with error {status}", status = other))),
    };
    *session = Some(accepted.session_id.clone());
    let mut left_out = Vec::new();
    let mut done = 0;
    let mut shown = 0;
    for (id, path, size) in paths {
        // A file with no token is one the other side does not want.
        let Some(token) = accepted.files.get(&id) else {
            total -= size;
            left_out.push(path.clone());
            continue;
        };
        let target = format!(
            "/api/localsend/v2/upload?sessionId={}&fileId={}&token={}",
            encoded(&accepted.session_id),
            encoded(&id),
            encoded(token)
        );
        job.report(State::Sending { done, total });
        let mut file = std::fs::File::open(path)?;
        let (status, _) = post(peer, &target, "application/octet-stream", size, &mut file, &stop, |sent| {
            done += sent;
            // A report for each percent is enough to draw.
            if done - shown >= total / 100 {
                shown = done;
                job.report(State::Sending { done, total });
            }
        })?;
        if status != 200 {
            return Ok(State::Failed(tr!("It stopped taking the files (error {status})", status = status)));
        }
    }
    Ok(match left_out.len() {
        0 => State::Done,
        n if n == job.paths.len() => none_taken(),
        _ => State::Partly { left_out },
    })
}

fn none_taken() -> State {
    State::Failed(tr!("It did not take any of the files").to_owned())
}
