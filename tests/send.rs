#![allow(clippy::expect_used, clippy::unwrap_used)]
#![cfg(unix)]

//! Tier 1: "Send to Nearby Device" against stand-ins of its own for every route. Nothing here
//! reaches the network or a service of this machine.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use nd::prelude::*;
use nd::system::fake::{Call, FakeHandle};
use nd::system::{ActivityEnd, System};
use nd::test::{Size, TestApp};
use trove::actions::SendNearby;
use trove::ops::Origin;
use trove::send::{self, Bus, Config, SendSheet, State};
use trove::{Root, Tab};

thread_local! {
    static FIXTURE: PathBuf = {
        let dir = tempfile::Builder::new().prefix("trove-send").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap().keep();
        trove::demo_root_in(&dir)
    };
}

fn fixture() -> PathBuf {
    FIXTURE.with(Clone::clone)
}

/// No route looks anywhere.
fn off(system: System) -> Config {
    Config { bus: Bus::Off, localsend: None, tailscale: None, system }
}

struct Harness {
    cx: TestApp,
    window: WindowHandle<Root>,
    // Read back by the PolyDrop tests, which need D-Bus.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    system: FakeHandle,
}

impl Harness {
    fn new(config: impl FnOnce(System) -> Config) -> Self {
        let home = fixture();
        let (system, handle) = System::fake();
        let config = config(system);
        let mut cx = TestApp::new();
        let window = cx.open_window(Size { width: 1200., height: 800. }, |window, cx| {
            trove::init(cx);
            cx.set_global(config);
            cx.new(|cx| Root::new(trove::Start::Path(home), window, cx))
        });
        let mut h = Self { cx, window, system: handle };
        h.settle();
        h
    }

    fn settle(&mut self) {
        self.cx.run_until_idle();
        self.window.root().clone().update(&mut self.cx, |r, cx| r.drain(Duration::from_secs(5), cx));
        self.cx.run_until_idle();
    }

    fn tab(&self) -> Entity<Tab> {
        self.window.root().read(&self.cx).active_tab().clone()
    }

    /// The sheet for two files of the demo folder.
    fn sheet(&mut self) -> WindowHandle<SendSheet> {
        let paths = vec![fixture().join("Notes.md"), fixture().join("todo.txt")];
        let parent = self.window.id();
        let sheet = self
            .window
            .root()
            .clone()
            .update(&mut self.cx, |_, cx| send::open(cx, Origin { window: parent, tab: None }, paths));
        self.cx.run_until_idle();
        sheet
    }

    /// Delivers what the routes and the transfers report until `done` holds.
    fn until(&mut self, sheet: &WindowHandle<SendSheet>, mut done: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            sheet.root().clone().update(&mut self.cx, |s, cx| {
                s.drain(Duration::from_millis(20), cx);
                send::transfers(cx).update(cx, |t, cx| t.drain(Duration::from_millis(20), cx));
            });
            self.cx.run_until_idle();
            if done(self) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out:\n{}", self.cx.semantic_tree().snapshot());
        }
    }

    fn read<'a>(&'a self, sheet: &'a WindowHandle<SendSheet>) -> &'a SendSheet {
        sheet.root().read(&self.cx)
    }

    /// The state of the sheet's last transfer.
    fn state(&self, sheet: &WindowHandle<SendSheet>) -> Option<State> {
        let s = self.read(sheet);
        s.transfer_state(*s.sent().last()?, &self.cx)
    }

    fn click(&mut self, sheet: &WindowHandle<SendSheet>, test_id: &str) {
        let node = nd::test::by_test_id(&mut self.cx, sheet.id(), test_id)
            .unwrap_or_else(|| panic!("no `{test_id}` in\n{}", self.cx.semantic_tree().snapshot()))
            .id;
        if test_id.starts_with("send-device") {
            self.cx.emit(node, TapEvent::new(Default::default(), 1));
        } else {
            self.cx.emit(node, ClickEvent);
        }
        self.cx.run_until_idle();
    }

    fn shows(&mut self, sheet: &WindowHandle<SendSheet>, words: &str) -> bool {
        nd::test::text(&mut self.cx, sheet.id()).contains(words)
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn ended(&self) -> Vec<ActivityEnd> {
        self.system
            .state()
            .calls
            .iter()
            .filter_map(|c| match c {
                Call::ActivityEnd(_, end) => Some(end.clone()),
                _ => None,
            })
            .collect()
    }
}

#[test]
fn a_folder_in_the_selection_offers_no_sending() {
    let mut h = Harness::new(off);
    let windows = h.cx.window_ids().count();
    let id = h.window.id();
    h.tab().update(&mut h.cx, |t, cx| t.select_names(&["Documents", "Notes.md"], cx));
    h.cx.dispatch_action(id, &SendNearby);
    h.settle();
    assert_eq!(h.cx.window_ids().count(), windows);
    h.tab().update(&mut h.cx, |t, cx| t.select_names(&["Notes.md"], cx));
    h.cx.dispatch_action(id, &SendNearby);
    h.settle();
    assert_eq!(h.cx.window_ids().count(), windows + 1, "a file opens the sheet");
}

#[cfg(target_os = "linux")]
mod nearby {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};

    use trove::send::Apple;
    use zbus::object_server::SignalEmitter;
    use zbus::zvariant::{OwnedValue, Value};

    use super::*;

    const SERVICE: &str = "io.github.v4sj4n.PolyDrop";
    const PATH: &str = "/io/github/v4sj4n/PolyDrop";

    /// A bus daemon for one test, stopped by its pid when the test ends.
    struct Daemon {
        child: Child,
        address: String,
    }

    impl Daemon {
        fn start() -> Self {
            let mut child = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("dbus-daemon runs (dbus-1 package)");
            let mut address = String::new();
            BufReader::new(child.stdout.take().expect("its stdout")).read_line(&mut address).expect("an address");
            Self { child, address: address.trim().to_owned() }
        }
    }

    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[derive(Default)]
    struct Seen {
        calls: Vec<String>,
        /// How often AirDrop discovery still fails, as while its radio starts.
        radio_starting: u32,
        code: Option<String>,
        refuses_cancel: bool,
    }

    struct Mock(Arc<Mutex<Seen>>);

    impl Mock {
        fn log(&self, call: String) {
            self.0.lock().unwrap().calls.push(call);
        }
    }

    fn value<'a>(v: impl Into<Value<'a>>) -> OwnedValue {
        v.into().try_to_owned().unwrap()
    }

    fn dict(entries: &[(&str, Value<'_>)]) -> HashMap<String, OwnedValue> {
        entries.iter().map(|(k, v)| ((*k).to_owned(), v.try_to_owned().unwrap())).collect()
    }

    #[zbus::interface(name = "io.github.v4sj4n.PolyDrop1")]
    impl Mock {
        fn set_visibility(&self, protocol: &str, seconds: u32) {
            self.log(format!("SetVisibility {protocol} {seconds}"));
        }

        fn start_discovery(&self, protocol: &str) -> zbus::fdo::Result<()> {
            self.log(format!("StartDiscovery {protocol}"));
            let mut seen = self.0.lock().unwrap();
            if protocol == "airdrop" && seen.radio_starting > 0 {
                seen.radio_starting -= 1;
                return Err(zbus::fdo::Error::Failed("Not visible yet".into()));
            }
            Ok(())
        }

        fn stop_discovery(&self, protocol: &str) {
            self.log(format!("StopDiscovery {protocol}"));
        }

        fn send_files(&self, device: &str, paths: Vec<String>) -> String {
            let names: Vec<_> = paths.iter().map(|p| p.rsplit('/').next().unwrap()).collect();
            self.log(format!("SendFiles {device} {}", names.join(" ")));
            "t1".to_owned()
        }

        async fn cancel_transfer(
            &self,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
            id: &str,
        ) -> zbus::fdo::Result<()> {
            self.log(format!("CancelTransfer {id}"));
            if self.0.lock().unwrap().refuses_cancel {
                return Err(zbus::fdo::Error::Failed("It is past cancelling".into()));
            }
            Ok(Self::transfer_finished(&emitter, id, "cancelled", "", Vec::new()).await?)
        }

        #[zbus(property)]
        fn devices(&self) -> Vec<HashMap<String, OwnedValue>> {
            let phone = [("id", "p".into()), ("name", "Phone".into()), ("type", "phone".into())];
            let mut phone = dict(&phone);
            phone.insert("protocol".into(), value("quickshare"));
            let locked = dict(&[
                ("id", "l".into()),
                ("name", "Laptop\nwith a second line".into()),
                ("type", "laptop".into()),
                ("protocol", "airdrop".into()),
                ("problem", "Unlock it first.".into()),
            ]);
            vec![phone, locked]
        }

        #[zbus(property)]
        fn transfers(&self) -> Vec<HashMap<String, OwnedValue>> {
            let code = self.0.lock().unwrap().code.clone();
            code.map(|code| dict(&[("id", "t1".into()), ("state", "waiting".into()), ("code", code.as_str().into())]))
                .into_iter()
                .collect()
        }

        #[zbus(property)]
        fn capabilities(&self) -> HashMap<String, OwnedValue> {
            ["quickshare", "airdrop"]
                .map(|p| (p.to_owned(), value(HashMap::from([("available", Value::from(true))]))))
                .into()
        }

        #[zbus(property)]
        fn visibility(&self) -> HashMap<String, u64> {
            HashMap::from([("quickshare".to_owned(), 0), ("airdrop".to_owned(), 0)])
        }

        #[zbus(property)]
        fn airdrop_enabled(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn quick_share_enabled(&self) -> bool {
            true
        }

        #[zbus(signal)]
        async fn transfer_progress(
            emitter: &SignalEmitter<'_>,
            id: &str,
            done: u64,
            total: u64,
            speed: u64,
        ) -> zbus::Result<()>;

        #[zbus(signal)]
        async fn transfer_finished(
            emitter: &SignalEmitter<'_>,
            id: &str,
            state: &str,
            message: &str,
            paths: Vec<String>,
        ) -> zbus::Result<()>;
    }

    struct Service {
        conn: zbus::Connection,
        seen: Arc<Mutex<Seen>>,
        daemon: Daemon,
    }

    impl Service {
        fn start(radio_starting: u32) -> Self {
            let daemon = Daemon::start();
            let seen = Arc::new(Mutex::new(Seen { radio_starting, ..Seen::default() }));
            let conn = async_io::block_on(async {
                zbus::connection::Builder::address(daemon.address.as_str())?
                    .name(SERVICE)?
                    .serve_at(PATH, Mock(seen.clone()))?
                    .build()
                    .await
            })
            .expect("the mock service");
            Self { conn, seen, daemon }
        }

        fn config(&self, system: System) -> Config {
            Config { bus: Bus::At(self.daemon.address.clone()), ..off(system) }
        }

        fn calls(&self) -> Vec<String> {
            self.seen.lock().unwrap().calls.clone()
        }

        fn called(&self, call: &str) -> bool {
            self.calls().iter().any(|c| c == call)
        }

        fn emitter(&self) -> SignalEmitter<'static> {
            SignalEmitter::new(&self.conn, PATH).unwrap().into_owned()
        }
    }

    #[test]
    fn devices_come_from_polydrop_and_apple_is_searched_once_visible() {
        let service = Service::start(2);
        let mut h = Harness::new(|system| service.config(system));
        assert!(service.calls().is_empty(), "nothing is asked before the sheet opens");
        let sheet = h.sheet();
        h.until(&sheet, |h| h.read(&sheet).devices().count() == 2 && h.read(&sheet).apple() == Apple::Find);
        assert!(service.called("StartDiscovery quickshare"));
        assert!(!service.called("StartDiscovery airdrop"));
        assert!(h.shows(&sheet, "Laptop with a second line"));
        assert!(h.shows(&sheet, "Unlock it first."));
        assert!(h.shows(&sheet, "Phone \u{b7} Quick Share"));

        h.click(&sheet, "send-apple");
        h.until(&sheet, |h| h.read(&sheet).apple() == Apple::Searching);
        assert!(service.called("SetVisibility airdrop 600"));
        assert_eq!(service.calls().iter().filter(|c| *c == "StartDiscovery airdrop").count(), 3);

        h.click(&sheet, "send-close");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(service.called("StopDiscovery quickshare") && service.called("StopDiscovery airdrop")) {
            assert!(Instant::now() < deadline, "{:?}", service.calls());
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_click_sends_shows_the_code_then_progress_and_the_end() {
        let service = Service::start(0);
        service.seen.lock().unwrap().code = Some("4821".to_owned());
        let mut h = Harness::new(|system| service.config(system));
        let sheet = h.sheet();
        h.until(&sheet, |h| h.read(&sheet).devices().count() == 2);
        h.click(&sheet, "send-device-1");
        assert!(!service.calls().iter().any(|c| c.starts_with("SendFiles")), "a device with a problem takes nothing");
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Waiting(Some("4821".into()))));
        assert!(service.called("SendFiles p Notes.md todo.txt"));
        assert!(h.shows(&sheet, "Check that Phone shows 4821"));

        service.seen.lock().unwrap().code = None;
        async_io::block_on(Mock::transfer_progress(&service.emitter(), "t1", 5, 10, 1)).unwrap();
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Sending { done: 5, total: 10 }));
        async_io::block_on(Mock::transfer_finished(&service.emitter(), "t1", "completed", "", Vec::new())).unwrap();
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Done));
        assert!(h.shows(&sheet, "Sent to Phone"));
        assert!(
            matches!(h.ended().as_slice(), [ActivityEnd::Done(n)] if n.title == "Sent to Phone"),
            "{:?}",
            h.ended()
        );
    }

    #[test]
    fn cancel_reaches_the_service() {
        let service = Service::start(0);
        let mut h = Harness::new(|system| service.config(system));
        let sheet = h.sheet();
        h.until(&sheet, |h| h.read(&sheet).devices().count() == 2);
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |_| service.calls().iter().any(|c| c.starts_with("SendFiles")));
        h.click(&sheet, "send-cancel-1");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Cancelled));
        assert!(service.called("CancelTransfer t1"));
    }

    #[test]
    fn a_refused_cancel_shows_how_the_transfer_really_ended() {
        let service = Service::start(0);
        service.seen.lock().unwrap().refuses_cancel = true;
        let mut h = Harness::new(|system| service.config(system));
        let sheet = h.sheet();
        h.until(&sheet, |h| h.read(&sheet).devices().count() == 2);
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |_| service.calls().iter().any(|c| c.starts_with("SendFiles")));
        h.click(&sheet, "send-cancel-1");
        h.until(&sheet, |_| service.called("CancelTransfer t1"));
        async_io::block_on(Mock::transfer_finished(&service.emitter(), "t1", "completed", "", Vec::new())).unwrap();
        h.until(&sheet, |h| h.state(&sheet).is_some_and(|s| s.is_over()));
        assert_eq!(h.state(&sheet), Some(State::Done));
    }
}

mod localsend {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
    use std::path::Path;
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    use nd::components::TextChanged;
    use rustls::client::danger::HandshakeSignatureValid;
    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
    use rustls::server::WebPkiClientVerifier;
    use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
    use rustls::{
        DigitallySignedStruct, DistinguishedName, RootCertStore, ServerConfig, ServerConnection, SignatureScheme,
        StreamOwned,
    };
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    use super::*;

    #[derive(Clone, Default)]
    struct Behaviour {
        pin: Option<&'static str>,
        declines: bool,
        never_answers: bool,
        /// Takes the offer, then answers neither an upload nor a cancel.
        stalls: bool,
        /// The one file it accepts, instead of all.
        only: Option<&'static str>,
        /// A second registration claims the same fingerprint over plain HTTP.
        impostor: bool,
    }

    #[derive(Default)]
    struct Seen {
        uploads: Vec<(String, Vec<u8>)>,
        /// The port the sheet listens on, as it announced it.
        listener: Option<u16>,
        /// The PIN of each offer.
        pins: Vec<Option<String>>,
    }

    /// A LocalSend device on the loopback: it hears the announcement on a port that stands for
    /// the multicast group, registers, and takes files.
    struct Fake {
        group: SocketAddrV4,
        seen: Arc<Mutex<Seen>>,
    }

    /// Takes any certificate that is signed by itself and in date, and no client without one, as
    /// LocalSend does.
    #[derive(Debug)]
    struct SelfSigned(Arc<CryptoProvider>);

    impl SelfSigned {
        fn verifier(&self, cert: &CertificateDer<'_>) -> Result<Arc<dyn ClientCertVerifier>, rustls::Error> {
            let mut roots = RootCertStore::empty();
            roots.add(cert.clone().into_owned())?;
            WebPkiClientVerifier::builder_with_provider(roots.into(), self.0.clone())
                .build()
                .map_err(|e| rustls::Error::General(e.to_string()))
        }
    }

    impl ClientCertVerifier for SelfSigned {
        fn root_hint_subjects(&self) -> &[DistinguishedName] {
            &[]
        }

        fn verify_client_cert(
            &self,
            cert: &CertificateDer<'_>,
            chain: &[CertificateDer<'_>],
            now: UnixTime,
        ) -> Result<ClientCertVerified, rustls::Error> {
            self.verifier(cert)?.verify_client_cert(cert, chain, now)
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            signed: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            self.verifier(cert)?.verify_tls12_signature(message, cert, signed)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            signed: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            self.verifier(cert)?.verify_tls13_signature(message, cert, signed)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    fn fingerprint_of(cert: &[u8]) -> String {
        Sha256::digest(cert).iter().map(|b| format!("{b:02X}")).collect()
    }

    /// A certificate of the fake's own, and the server config that shows it.
    fn certificate() -> (String, Arc<ServerConfig>) {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
        let made = Command::new("openssl")
            .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=fake"])
            .arg("-keyout")
            .arg(&key)
            .arg("-out")
            .arg(&cert)
            .output()
            .expect("openssl runs");
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        let cert = CertificateDer::from_pem_file(&cert).unwrap();
        let fingerprint = fingerprint_of(&cert);
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(Arc::new(SelfSigned(provider)))
            .with_single_cert(vec![cert], PrivateKeyDer::from_pem_file(&key).unwrap())
            .unwrap();
        (fingerprint, Arc::new(config))
    }

    impl Fake {
        fn start(tls: Option<(String, Arc<ServerConfig>)>, behaviour: Behaviour) -> Self {
            let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            let SocketAddr::V4(group) = udp.local_addr().unwrap() else { unreachable!() };
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = server.local_addr().unwrap().port();
            let seen = Arc::new(Mutex::new(Seen::default()));
            let protocol = if tls.is_some() { "https" } else { "http" };
            let fingerprint = tls.as_ref().map_or_else(|| "fake".to_owned(), |(f, _)| f.clone());
            let info = json!({
                "alias": "Kitchen tablet", "version": "2.1", "deviceType": "mobile",
                "fingerprint": fingerprint, "port": port, "protocol": protocol,
            })
            .to_string();
            let impostor = behaviour.impostor.then(|| {
                json!({
                    "alias": "Impostor", "deviceType": "mobile",
                    "fingerprint": fingerprint, "port": 9, "protocol": "http",
                })
                .to_string()
            });
            let heard = seen.clone();
            std::thread::spawn(move || {
                let mut buffer = [0; 4096];
                while let Ok((read, _)) = udp.recv_from(&mut buffer) {
                    let theirs: Value = serde_json::from_slice(&buffer[..read]).unwrap();
                    assert_eq!(theirs["announce"], true);
                    let listener = theirs["port"].as_u64().unwrap() as u16;
                    heard.lock().unwrap().listener = Some(listener);
                    for info in std::iter::once(&info).chain(&impostor) {
                        let Ok(mut stream) = TcpStream::connect(("127.0.0.1", listener)) else { continue };
                        let head = "POST /api/localsend/v2/register HTTP/1.1\r\nContent-Type: application/json";
                        let _ = write!(stream, "{head}\r\nContent-Length: {}\r\n\r\n{info}", info.len());
                        let _ = stream.read_to_end(&mut Vec::new());
                    }
                }
            });
            let taken = seen.clone();
            std::thread::spawn(move || {
                let mut names = HashMap::new();
                for stream in server.incoming().map_while(Result::ok) {
                    match &tls {
                        Some((_, config)) => {
                            let (mut session, mut stream) = (ServerConnection::new(config.clone()).unwrap(), stream);
                            while session.is_handshaking() && session.complete_io(&mut stream).is_ok() {}
                            let client = session.peer_certificates().map(|certs| fingerprint_of(&certs[0]));
                            let mut stream = StreamOwned::new(session, stream);
                            answer(&mut stream, client.as_deref(), &behaviour, &taken, &mut names);
                            stream.conn.send_close_notify();
                            let _ = stream.flush();
                        }
                        None => answer(&mut { stream }, None, &behaviour, &taken, &mut names),
                    }
                }
            });
            Self { group, seen }
        }

        fn config(&self, system: System) -> Config {
            Config { localsend: Some(self.group), ..off(system) }
        }
    }

    fn answer<S: Read + Write>(
        stream: &mut S,
        client: Option<&str>,
        behaviour: &Behaviour,
        seen: &Mutex<Seen>,
        names: &mut HashMap<String, String>,
    ) {
        let mut reader = BufReader::new(stream);
        let (mut request, mut length, mut line) = (String::new(), 0, String::new());
        if reader.read_line(&mut request).is_err() {
            return;
        }
        while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = value.trim().parse().unwrap();
            }
            line.clear();
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let target = request.split(' ').nth(1).unwrap_or_default().to_owned();
        let query: HashMap<&str, &str> =
            target.split_once('?').map_or("", |(_, q)| q).split('&').filter_map(|p| p.split_once('=')).collect();
        let (status, reply) = if target.starts_with("/api/localsend/v2/prepare-upload") {
            if behaviour.never_answers {
                let _ = reader.read(&mut [0]);
                return;
            }
            seen.lock().unwrap().pins.push(query.get("pin").map(|&pin| pin.to_owned()));
            let offered: Value = serde_json::from_slice(&body).unwrap();
            let claimed = offered["info"]["fingerprint"].as_str().unwrap();
            if client.is_some_and(|client| !claimed.eq_ignore_ascii_case(client)) {
                (403, String::new())
            } else if behaviour.pin.is_some_and(|pin| query.get("pin") != Some(&pin)) {
                (401, String::new())
            } else if behaviour.declines {
                (403, String::new())
            } else {
                let mut tokens = serde_json::Map::new();
                for (id, file) in offered["files"].as_object().unwrap() {
                    let name = file["fileName"].as_str().unwrap();
                    if behaviour.only.is_some_and(|only| only != name) {
                        continue;
                    }
                    names.insert(id.clone(), name.to_owned());
                    tokens.insert(id.clone(), json!(format!("token-{id}")));
                }
                (200, json!({ "sessionId": "session", "files": tokens }).to_string())
            }
        } else if behaviour.stalls {
            let _ = reader.read(&mut [0]);
            return;
        } else {
            let id = query.get("fileId").copied().unwrap_or_default();
            assert_eq!(query.get("sessionId"), Some(&"session"));
            assert_eq!(query.get("token").copied(), Some(format!("token-{id}").as_str()));
            seen.lock().unwrap().uploads.push((names[id].clone(), body));
            (200, String::new())
        };
        let stream = reader.into_inner();
        let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{reply}", reply.len());
        let _ = stream.flush();
    }

    fn found(fake: &Fake) -> (Harness, WindowHandle<SendSheet>) {
        let mut h = Harness::new(|system| fake.config(system));
        let sheet = h.sheet();
        h.until(&sheet, |h| h.read(&sheet).devices().count() == 1);
        (h, sheet)
    }

    fn type_pin(h: &mut Harness, sheet: &WindowHandle<SendSheet>, id: u64, pin: &str) {
        let field = nd::test::by_test_id(&mut h.cx, sheet.id(), &format!("send-pin-{id}")).expect("the PIN field").id;
        h.cx.emit(field, TextChanged { text: pin.to_owned().into() });
        h.cx.run_until_idle();
        let field = nd::test::by_test_id(&mut h.cx, sheet.id(), &format!("send-pin-{id}")).expect("the PIN field");
        assert_eq!(field.value, None, "automation reads the PIN");
    }

    fn assert_uploaded(fake: &Fake) {
        let uploads = &fake.seen.lock().unwrap().uploads;
        let expected: Vec<_> = ["Notes.md", "todo.txt"]
            .map(|n| (n.to_owned(), std::fs::read(fixture().join(Path::new(n))).unwrap()))
            .into();
        assert_eq!(uploads, &expected);
    }

    #[test]
    fn a_device_that_registers_takes_the_files() {
        let fake = Fake::start(None, Behaviour::default());
        let (mut h, sheet) = found(&fake);
        assert!(h.shows(&sheet, "Kitchen tablet"));
        assert!(h.shows(&sheet, "Phone \u{b7} LocalSend, not encrypted"));
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Done));
        assert_uploaded(&fake);

        h.click(&sheet, "send-close");
        let listener = fake.seen.lock().unwrap().listener.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while TcpStream::connect(("127.0.0.1", listener)).is_ok() {
            assert!(Instant::now() < deadline, "the sheet still listens");
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_drop_on_a_device_sends_its_files_and_no_folder() {
        let fake = Fake::start(None, Behaviour::default());
        let (mut h, sheet) = found(&fake);
        let paths = ["Notes.md", "Documents", "todo.txt"].map(|n| fixture().join(n)).to_vec();
        sheet.root().clone().update(&mut h.cx, |s, cx| s.send_dropped(0, paths, cx));
        h.settle();
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Done));
        assert_uploaded(&fake);
    }

    #[test]
    fn https_takes_the_pin_and_the_announced_certificate() {
        let fake = Fake::start(Some(certificate()), Behaviour { pin: Some("2468"), ..Behaviour::default() });
        let (mut h, sheet) = found(&fake);
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::NeedsPin { wrong: false }));
        type_pin(&mut h, &sheet, 1, "2468");
        h.click(&sheet, "send-pin-ok-1");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Done));
        assert_uploaded(&fake);
    }

    #[test]
    fn https_shows_the_client_certificate_it_announces() {
        let fake = Fake::start(Some(certificate()), Behaviour::default());
        let (mut h, sheet) = found(&fake);
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |h| h.state(&sheet).is_some_and(|s| s.is_over()));
        assert_eq!(h.state(&sheet), Some(State::Done));
        assert_uploaded(&fake);
    }

    #[test]
    fn each_transfer_has_a_pin_of_its_own_and_a_wrong_one_is_cleared() {
        let fake = Fake::start(None, Behaviour { pin: Some("2468"), ..Behaviour::default() });
        let (mut h, sheet) = found(&fake);
        h.click(&sheet, "send-device-0");
        h.click(&sheet, "send-device-0");
        let state = |h: &Harness, id| h.read(&sheet).transfer_state(id, &h.cx);
        let asks = Some(State::NeedsPin { wrong: false });
        h.until(&sheet, |h| state(h, 1) == asks && state(h, 2) == asks);
        type_pin(&mut h, &sheet, 1, "1357");
        h.click(&sheet, "send-pin-ok-2");
        h.until(&sheet, |h| state(h, 2) == Some(State::NeedsPin { wrong: true }));
        h.click(&sheet, "send-pin-ok-1");
        h.until(&sheet, |h| state(h, 1) == Some(State::NeedsPin { wrong: true }));
        h.click(&sheet, "send-pin-ok-1");
        h.until(&sheet, |_| fake.seen.lock().unwrap().pins.len() == 5);
        let pins = fake.seen.lock().unwrap().pins.clone();
        assert_eq!(pins, [None, None, Some("".to_owned()), Some("1357".to_owned()), Some("".to_owned())]);
    }

    #[test]
    fn closing_the_sheet_cancels_its_pin_requests_and_later_ones() {
        let fake = Fake::start(None, Behaviour { pin: Some("2468"), ..Behaviour::default() });
        let (mut h, sheet) = found(&fake);
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::NeedsPin { wrong: false }));
        // The answer to this one is only delivered once the sheet is gone.
        h.click(&sheet, "send-device-0");
        h.click(&sheet, "send-close");
        let state = |h: &Harness, id| h.read(&sheet).transfer_state(id, &h.cx);
        assert_eq!(state(&h, 1), Some(State::Cancelled));
        h.until(&sheet, |h| !matches!(state(h, 2), Some(State::Waiting(_))));
        assert_eq!(state(&h, 2), Some(State::Cancelled));
    }

    #[test]
    fn files_the_other_side_leaves_out_are_named() {
        let fake = Fake::start(None, Behaviour { only: Some("Notes.md"), ..Behaviour::default() });
        let (mut h, sheet) = found(&fake);
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |h| h.state(&sheet).is_some_and(|s| s.is_over()));
        assert_eq!(h.state(&sheet), Some(State::Partly { left_out: vec![fixture().join("todo.txt")] }));
        assert!(h.shows(&sheet, "Sent 1 of 2 files to Kitchen tablet. Not taken: todo.txt"));
        assert_eq!(fake.seen.lock().unwrap().uploads.len(), 1);
    }

    #[test]
    fn a_cancel_nobody_answers_still_ends_the_transfer() {
        let fake = Fake::start(None, Behaviour { stalls: true, ..Behaviour::default() });
        let (mut h, sheet) = found(&fake);
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |h| matches!(h.state(&sheet), Some(State::Sending { .. })));
        h.click(&sheet, "send-cancel-1");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Cancelled));
    }

    #[test]
    fn another_certificate_than_the_announced_one_gets_nothing() {
        let (_, config) = certificate();
        let fake = Fake::start(Some(("00".repeat(32), config)), Behaviour::default());
        let (mut h, sheet) = found(&fake);
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |h| matches!(h.state(&sheet), Some(State::Failed(_))));
        assert!(fake.seen.lock().unwrap().uploads.is_empty());
    }

    #[test]
    fn a_plain_announcement_cannot_take_over_an_https_device() {
        let fake = Fake::start(Some(certificate()), Behaviour { impostor: true, ..Behaviour::default() });
        let (mut h, sheet) = found(&fake);
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Done));
        assert!(!h.shows(&sheet, "Impostor"));
        assert_uploaded(&fake);
    }

    #[test]
    fn a_refusal_is_said() {
        let fake = Fake::start(None, Behaviour { declines: true, ..Behaviour::default() });
        let (mut h, sheet) = found(&fake);
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Declined));
        assert!(h.shows(&sheet, "Kitchen tablet declined"));
    }

    #[test]
    fn a_transfer_nobody_answers_can_be_cancelled() {
        let fake = Fake::start(None, Behaviour { never_answers: true, ..Behaviour::default() });
        let (mut h, sheet) = found(&fake);
        h.click(&sheet, "send-device-0");
        h.click(&sheet, "send-cancel-1");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Cancelled));
    }
}

mod taildrop {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::*;

    const STATUS: &str = r#"{"BackendState":"Running","Self":{"UserID":1},"Peer":{
        "a":{"DNSName":"attic-phone.example.ts.net.","OS":"iOS","UserID":1,"Online":true,"TaildropTarget":1},
        "b":{"DNSName":"build-box.example.ts.net.","OS":"linux","UserID":1,"Online":false,"TaildropTarget":5},
        "c":{"DNSName":"desk.example.ts.net.","OS":"macOS","UserID":1,"Online":true},
        "d":{"DNSName":"theirs.example.ts.net.","OS":"linux","UserID":2,"Online":true}}}"#;

    /// A stand-in for `tailscale` in `dir`: `status` answers with `status`, `file` notes its
    /// arguments and then runs `send`.
    fn stub(dir: &Path, status: &str, send: &str) -> PathBuf {
        std::fs::write(dir.join("status.json"), status).unwrap();
        let path = dir.join("tailscale");
        let dir = dir.display();
        let body = format!(
            "#!/bin/sh\nif [ \"$1\" = status ]; then cat '{dir}/status.json'; touch '{dir}/asked'; exit 0; fi\n\
             printf '%s\\n' \"$@\" > '{dir}/args'\n{send}\n"
        );
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn sheet(send: &str) -> (tempfile::TempDir, Harness, WindowHandle<SendSheet>) {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let program = stub(dir.path(), STATUS, send);
        let mut h = Harness::new(|system| Config { tailscale: Some(program), ..off(system) });
        let sheet = h.sheet();
        h.until(&sheet, |h| h.read(&sheet).devices().count() == 2);
        (dir, h, sheet)
    }

    #[test]
    fn machines_that_take_files_are_listed_and_sent_to() {
        let (dir, mut h, sheet) = sheet("exit 0");
        let names: Vec<_> = h.read(&sheet).devices().map(|d| d.name.clone()).collect();
        assert_eq!(names, ["attic-phone", "desk"]);
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Done));
        let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
        let notes = fixture().join("Notes.md");
        let todo = fixture().join("todo.txt");
        let expected = format!("file\ncp\n--\n{}\n{}\nattic-phone.example.ts.net:\n", notes.display(), todo.display());
        assert_eq!(args, expected);
    }

    #[test]
    fn what_tailscale_says_about_a_failure_is_shown() {
        let (_dir, mut h, sheet) = sheet("echo 'peer is unreachable' >&2; exit 1");
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Failed("peer is unreachable".into())));
    }

    #[test]
    fn cancel_stops_the_command() {
        let (_dir, mut h, sheet) = sheet("exec sleep 30");
        h.click(&sheet, "send-device-0");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Sending { done: 0, total: 0 }));
        h.click(&sheet, "send-cancel-1");
        h.until(&sheet, |h| h.state(&sheet) == Some(State::Cancelled));
    }

    #[test]
    fn a_stopped_tailscale_adds_nothing() {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let program = stub(dir.path(), &STATUS.replace("Running", "Stopped"), "exit 0");
        let mut h = Harness::new(|system| Config { tailscale: Some(program), ..off(system) });
        let sheet = h.sheet();
        h.until(&sheet, |_| dir.path().join("asked").exists());
        sheet.root().clone().update(&mut h.cx, |s, cx| s.drain(Duration::from_millis(200), cx));
        assert_eq!(h.read(&sheet).devices().count(), 0);
    }
}
