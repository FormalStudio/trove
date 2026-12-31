//! AirDrop and Quick Share through PolyDrop's D-Bus service. The service is activated by the
//! first call, so none is made until a sheet opens.

use super::{Bus, Found, Job};
#[cfg(not(target_os = "linux"))] // nd-allow(cfg-target-os): PolyDrop is a D-Bus service of Linux
use trove_i18n::tr;

#[cfg(target_os = "linux")] // nd-allow(cfg-target-os): PolyDrop is a D-Bus service of Linux
pub use linux::{Search, send};

#[cfg(not(target_os = "linux"))] // nd-allow(cfg-target-os): PolyDrop is a D-Bus service of Linux
pub struct Search;

#[cfg(not(target_os = "linux"))] // nd-allow(cfg-target-os): PolyDrop is a D-Bus service of Linux
impl Search {
    pub fn start(_: Bus, _: flume::Sender<Found>) -> Self {
        Self
    }

    pub fn find_apple(&self) {}
}

#[cfg(not(target_os = "linux"))] // nd-allow(cfg-target-os): PolyDrop is a D-Bus service of Linux
pub fn send(_: Bus, _: String, job: Job) {
    job.report(super::State::Failed(tr!("PolyDrop runs on Linux only").to_owned()));
}

#[cfg(target_os = "linux")] // nd-allow(cfg-target-os): PolyDrop is a D-Bus service of Linux
mod linux {
    use std::collections::{HashMap, HashSet};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use futures_lite::{StreamExt, future, stream};
    use trove_i18n::{tr, tr_mark};
    use zbus::fdo::DBusProxy;
    use zbus::zvariant::{DynamicType, OwnedValue, Value};
    use zbus::{Connection, MatchRule, MessageStream};

    use super::{Bus, Found, Job};
    use crate::send::{Apple, Device, Kind, Route, Source, State};

    const SERVICE: &str = "io.github.v4sj4n.PolyDrop";
    const PATH: &str = "/io/github/v4sj4n/PolyDrop";
    const INTERFACE: &str = "io.github.v4sj4n.PolyDrop1";
    const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
    const UNSUPPORTED: &str = tr_mark!("This version of PolyDrop is not supported");
    /// How long AirDrop visibility lasts, the most the service allows.
    const VISIBLE_SECONDS: u32 = 600;
    /// AirDrop's radio takes about ten seconds to start, and discovery fails until it has.
    const APPLE_TRIES: u32 = 30;

    type Properties = HashMap<String, OwnedValue>;

    pub struct Search {
        commands: flume::Sender<()>,
    }

    impl Search {
        pub fn start(bus: Bus, found: flume::Sender<Found>) -> Self {
            let (commands, rx) = flume::unbounded();
            if bus != Bus::Off {
                spawn("trove-nearby", async move {
                    if let Err(why) = search(bus, rx, &found).await {
                        let _ = found.send(Found::Note(Source::Nearby, Some(explain(&why))));
                    }
                });
            }
            Self { commands }
        }

        /// Shows this computer on AirDrop, turning AirDrop on first where it is off.
        pub fn find_apple(&self) {
            let _ = self.commands.send(());
        }
    }

    fn spawn(name: &str, work: impl Future<Output = ()> + Send + 'static) {
        // With no thread to be had there is nothing to search with or send over.
        let _ = std::thread::Builder::new().name(name.into()).spawn(move || async_io::block_on(work));
    }

    async fn connect(bus: &Bus) -> zbus::Result<Connection> {
        match bus {
            Bus::At(address) => zbus::connection::Builder::address(address.as_str())?.build().await,
            Bus::Session | Bus::Off => Connection::session().await,
        }
    }

    /// The service's own sentence where it sends one.
    fn explain(error: &zbus::Error) -> String {
        match error {
            zbus::Error::MethodError(name, ..) if name.starts_with("org.freedesktop.DBus.Error.Spawn.") => {
                tr!("PolyDrop could not start").to_owned()
            }
            zbus::Error::MethodError(_, Some(why), _) => why.clone(),
            other => other.to_string(),
        }
    }

    async fn call<B>(conn: &Connection, interface: &str, method: &str, body: &B) -> zbus::Result<zbus::Message>
    where
        B: serde::Serialize + DynamicType,
    {
        conn.call_method(Some(SERVICE), PATH, Some(interface), method, body).await
    }

    async fn properties(conn: &Connection) -> zbus::Result<Properties> {
        call(conn, PROPERTIES, "GetAll", &(INTERFACE,)).await?.body().deserialize()
    }

    fn get<T: TryFrom<OwnedValue>>(map: &Properties, key: &str) -> Option<T> {
        map.get(key).and_then(|v| v.try_clone().ok()).and_then(|v| T::try_from(v).ok())
    }

    fn dicts(map: &Properties, key: &str) -> Option<Vec<Properties>> {
        get::<Vec<HashMap<String, OwnedValue>>>(map, key)
    }

    enum Event {
        /// Something changed on the service, or it came or went.
        Bus,
        Apple,
        Tick,
        Closed,
    }

    #[derive(Default)]
    struct Looking {
        started: HashSet<&'static str>,
        /// Tries left to start the AirDrop search after it was asked for.
        apple_tries: u32,
    }

    async fn search(bus: Bus, commands: flume::Receiver<()>, found: &flume::Sender<Found>) -> zbus::Result<()> {
        let conn = connect(&bus).await?;
        let dbus = DBusProxy::new(&conn).await?;
        let owner = dbus.receive_name_owner_changed_with_args(&[(0, SERVICE)]).await?;
        let rule = MatchRule::builder().msg_type(zbus::message::Type::Signal).path(PATH)?.build();
        let changes = MessageStream::for_match_rule(rule, &conn, None).await?;
        let commands =
            commands.into_stream().map(|()| Event::Apple).chain(stream::once_future(async { Event::Closed }));
        let mut events = std::pin::pin!(changes.map(|_| Event::Bus).or(owner.map(|_| Event::Bus)).or(commands));

        let activatable = dbus.list_activatable_names().await?.iter().any(|n| n.as_str() == SERVICE);
        let mut looking = Looking::default();
        let mut present = activatable || dbus.name_has_owner(SERVICE.try_into()?).await?;
        if present {
            refresh(&conn, &bus, &mut looking, found).await;
        }
        loop {
            let next = events.next();
            let event = if looking.apple_tries > 0 {
                future::or(next, async {
                    async_io::Timer::after(Duration::from_secs(1)).await;
                    Some(Event::Tick)
                })
                .await
            } else {
                next.await
            };
            match event {
                Some(Event::Bus) => {
                    present = dbus.name_has_owner(SERVICE.try_into()?).await?;
                    if present {
                        refresh(&conn, &bus, &mut looking, found).await;
                    } else {
                        looking = Looking::default();
                        let _ = found.send(Found::Devices(Source::Nearby, Vec::new()));
                        let _ = found.send(Found::Apple(Apple::Unavailable));
                    }
                }
                Some(Event::Apple) if present => {
                    if let Err(why) = show_on_airdrop(&conn).await {
                        let _ = found.send(Found::Note(Source::Nearby, Some(explain(&why))));
                        refresh(&conn, &bus, &mut looking, found).await;
                    } else {
                        looking.apple_tries = APPLE_TRIES;
                        try_apple(&conn, &mut looking, found).await;
                    }
                }
                Some(Event::Tick) => try_apple(&conn, &mut looking, found).await,
                Some(Event::Apple) => {}
                Some(Event::Closed) | None => break,
            }
        }
        for protocol in looking.started {
            let _ = call(&conn, INTERFACE, "StopDiscovery", &(protocol,)).await;
        }
        Ok(())
    }

    async fn show_on_airdrop(conn: &Connection) -> zbus::Result<()> {
        let all = properties(conn).await?;
        if get::<bool>(&all, "AirdropEnabled") == Some(false) {
            call(conn, PROPERTIES, "Set", &(INTERFACE, "AirdropEnabled", Value::from(true))).await?;
        }
        call(conn, INTERFACE, "SetVisibility", &("airdrop", VISIBLE_SECONDS)).await?;
        Ok(())
    }

    async fn try_apple(conn: &Connection, looking: &mut Looking, found: &flume::Sender<Found>) {
        if looking.apple_tries == 0 {
            return;
        }
        match call(conn, INTERFACE, "StartDiscovery", &("airdrop",)).await {
            Ok(_) => {
                looking.apple_tries = 0;
                looking.started.insert("airdrop");
                let _ = found.send(Found::Apple(Apple::Searching));
            }
            Err(why) => {
                looking.apple_tries -= 1;
                if looking.apple_tries == 0 {
                    let _ = found.send(Found::Note(Source::Nearby, Some(explain(&why))));
                    let _ = found.send(Found::Apple(Apple::Find));
                }
            }
        }
    }

    /// Reads the service, starts what should be searching and tells the sheet what is there.
    async fn refresh(conn: &Connection, bus: &Bus, looking: &mut Looking, found: &flume::Sender<Found>) {
        let note = |why: Option<String>| {
            let _ = found.send(Found::Note(Source::Nearby, why));
        };
        let all = match properties(conn).await {
            Ok(all) => all,
            Err(why) => return note(Some(explain(&why))),
        };
        let (Some(devices), Some(capabilities), Some(visibility)) = (
            dicts(&all, "Devices"),
            get::<HashMap<String, OwnedValue>>(&all, "Capabilities"),
            get::<HashMap<String, u64>>(&all, "Visibility"),
        ) else {
            return note(Some(trove_i18n::text(UNSUPPORTED).to_owned()));
        };
        let available = |protocol: &str| {
            get::<Properties>(&capabilities, protocol).and_then(|c| get::<bool>(&c, "available")).unwrap_or(false)
        };

        if available("quickshare")
            && get::<bool>(&all, "QuickShareEnabled") != Some(false)
            && !looking.started.contains("quickshare")
        {
            match call(conn, INTERFACE, "StartDiscovery", &("quickshare",)).await {
                Ok(_) => {
                    looking.started.insert("quickshare");
                }
                Err(why) => note(Some(explain(&why))),
            }
        }

        if available("airdrop") {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let enabled = get::<bool>(&all, "AirdropEnabled") != Some(false);
            if looking.started.contains("airdrop") {
                let _ = found.send(Found::Apple(Apple::Searching));
            } else if looking.apple_tries == 0 {
                if enabled && visibility.get("airdrop").is_some_and(|until| *until > now) {
                    looking.apple_tries = APPLE_TRIES;
                    let _ = found.send(Found::Apple(Apple::Starting));
                    try_apple(conn, looking, found).await;
                } else {
                    let _ = found.send(Found::Apple(if enabled { Apple::Find } else { Apple::TurnOn }));
                }
            }
        } else {
            let _ = found.send(Found::Apple(Apple::Unavailable));
        }

        let bus_devices = devices.iter().filter_map(|d| {
            let protocol: String = get(d, "protocol")?;
            let via = match protocol.as_str() {
                "quickshare" => "Quick Share".to_owned(),
                "airdrop" => "AirDrop".to_owned(),
                _ => protocol,
            };
            let kind = match get::<String>(d, "type").as_deref() {
                Some("phone") => Kind::Phone,
                Some("tablet") => Kind::Tablet,
                Some("laptop") => Kind::Computer,
                _ => Kind::Unknown,
            };
            Some((get::<String>(d, "id")?, get::<String>(d, "name")?, kind, via, get::<String>(d, "problem")))
        });
        let list = bus_devices
            .map(|(id, name, kind, via, problem)| Device {
                name,
                kind,
                via,
                problem,
                route: Route::Nearby(bus.clone(), id),
            })
            .collect();
        let _ = found.send(Found::Devices(Source::Nearby, list));
    }

    pub fn send(bus: Bus, device: String, job: Job) {
        spawn("trove-nearby-send", async move {
            if let Err(why) = transfer(bus, &device, &job).await {
                job.report(State::Failed(explain(&why)));
            }
        });
    }

    enum Step {
        Message(zbus::Message),
        Cancel,
        Lost,
    }

    async fn transfer(bus: Bus, device: &str, job: &Job) -> zbus::Result<()> {
        let conn = connect(&bus).await?;
        let dbus = DBusProxy::new(&conn).await?;
        let owner = dbus.receive_name_owner_changed_with_args(&[(0, SERVICE)]).await?;
        let rule = MatchRule::builder().msg_type(zbus::message::Type::Signal).path(PATH)?.build();
        let messages = MessageStream::for_match_rule(rule, &conn, None).await?;
        let mut paths = Vec::with_capacity(job.paths.len());
        for path in &job.paths {
            let Some(path) = path.to_str() else {
                job.report(State::Failed(tr!("A file name is not valid UTF-8").to_owned()));
                return Ok(());
            };
            paths.push(path);
        }
        let cancel = job.cancel_signal();
        let id: String = call(&conn, INTERFACE, "SendFiles", &(device, paths)).await?.body().deserialize()?;
        let cancel = cancel.into_stream().map(|()| Step::Cancel).chain(stream::once_future(async { Step::Cancel }));
        let messages = messages.filter_map(Result::ok).map(Step::Message);
        let mut steps = std::pin::pin!(messages.or(owner.map(|_| Step::Lost)).or(cancel));
        // The code is there before the first signal about this transfer is.
        report_waiting(&conn, &id, job).await;
        while let Some(step) = steps.next().await {
            let message = match step {
                // The reply is no end: the service confirms a cancel it took with
                // `TransferFinished`, and a transfer it could not cancel goes on or is over.
                Step::Cancel => {
                    let _ = call(&conn, INTERFACE, "CancelTransfer", &(id.as_str(),)).await;
                    continue;
                }
                Step::Lost => {
                    if !dbus.name_has_owner(SERVICE.try_into()?).await? {
                        job.report(State::Failed(tr!("PolyDrop stopped during the transfer").to_owned()));
                        return Ok(());
                    }
                    continue;
                }
                Step::Message(message) => message,
            };
            let header = message.header();
            let body = message.body();
            match header.member().map(|m| m.as_str()) {
                Some("PropertiesChanged") => report_waiting(&conn, &id, job).await,
                Some("TransferProgress") => {
                    let (of, done, total, _): (String, u64, u64, u64) = body.deserialize()?;
                    if of == id {
                        job.report(State::Sending { done, total });
                    }
                }
                Some("TransferFinished") => {
                    let (of, state, why, _): (String, String, String, Vec<String>) = body.deserialize()?;
                    if of == id {
                        job.report(finished(&state, why));
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn finished(state: &str, why: String) -> State {
        match state {
            "completed" => State::Done,
            "declined" => State::Declined,
            "cancelled" => State::Cancelled,
            "expired" => State::Failed(tr!("Nobody answered in time").to_owned()),
            _ if why.is_empty() => State::Failed(tr!("The transfer failed").to_owned()),
            _ => State::Failed(why),
        }
    }

    /// While the other side has not answered: the code to compare, if the protocol shows one.
    async fn report_waiting(conn: &Connection, id: &str, job: &Job) {
        let Ok(all) = properties(conn).await else { return };
        let Some(transfers) = dicts(&all, "Transfers") else { return };
        let Some(mine) = transfers.iter().find(|t| get::<String>(t, "id").as_deref() == Some(id)) else { return };
        if get::<String>(mine, "state").as_deref() == Some("waiting") {
            job.report(State::Waiting(get(mine, "code")));
        }
    }
}
