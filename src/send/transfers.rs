//! What is being sent. The transfers live in a global entity, so one goes on after its sheet
//! closes; each is shown by the system as an activity and ends in a notification.

use std::path::PathBuf;
use std::time::Duration;
use trove_i18n::tr;

use nd::core::WindowId;
use nd::prelude::*;
use nd::system::{Activity, ActivityEnd, ActivityId, ActivityKind, ActivityProgress, Notification, SystemEvent};

use super::{Config, Device, one_line, title_of};

const ACTIVITY: &str = "trove.send.";

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// Waiting for the other side to accept, with the code both show when there is one.
    Waiting(Option<String>),
    /// `total` is 0 where the route reports no progress.
    Sending {
        done: u64,
        total: u64,
    },
    Done,
    /// Sent, but for the files the other side did not take.
    Partly {
        left_out: Vec<PathBuf>,
    },
    Declined,
    Cancelled,
    Failed(String),
    /// `wrong` after a PIN that was not taken.
    NeedsPin {
        wrong: bool,
    },
}

impl State {
    pub fn is_over(&self) -> bool {
        matches!(self, Self::Done | Self::Partly { .. } | Self::Declined | Self::Cancelled | Self::Failed(_))
    }
}

/// What a route's thread needs to send, and where it says how that goes.
pub struct Job {
    pub paths: Vec<PathBuf>,
    pub pin: Option<String>,
    cancel: flume::Receiver<()>,
    id: u64,
    reports: flume::Sender<(u64, State)>,
}

impl Job {
    pub fn report(&self, state: State) {
        let _ = self.reports.send((self.id, state));
    }

    pub fn cancelled(&self) -> bool {
        !self.cancel.is_empty()
    }

    /// Resolves once the user cancels, or the app lets the transfer go.
    pub fn cancel_signal(&self) -> flume::Receiver<()> {
        self.cancel.clone()
    }
}

pub struct Transfer {
    pub id: u64,
    pub device: Device,
    pub paths: Vec<PathBuf>,
    pub state: State,
    /// The window that can answer for it.
    sheet: WindowId,
    cancel: flume::Sender<()>,
}

impl Transfer {
    /// The sentence the sheet shows.
    pub fn status(&self) -> String {
        let name = one_line(&self.device.name);
        match &self.state {
            State::Waiting(Some(code)) => tr!("Check that {name} shows {code}", name = name, code = code),
            State::Waiting(None) => tr!("Waiting for {name}", name = name),
            State::Sending { .. } => tr!("Sending to {name}", name = name),
            State::Done => tr!("Sent to {name}", name = name),
            State::Partly { left_out } => {
                let all = self.paths.len();
                let sent = all - left_out.len();
                tr!(
                    "Sent {sent} of {all} files to {name}. Not taken: {files}",
                    sent = sent,
                    all = all,
                    name = name,
                    files = title_of(left_out)
                )
            }
            State::Declined => tr!("{name} declined", name = name),
            State::Cancelled => tr!("Cancelled").to_owned(),
            State::Failed(why) => one_line(why),
            State::NeedsPin { wrong: false } => tr!("{name} asks for its PIN", name = name),
            State::NeedsPin { wrong: true } => tr!("{name} did not take that PIN", name = name),
        }
    }
}

pub struct Transfers {
    config: Config,
    list: Vec<Transfer>,
    reports: flume::Sender<(u64, State)>,
    rx: flume::Receiver<(u64, State)>,
    next: u64,
}

struct Shared(Entity<Transfers>);

/// The app's transfers, made with the first one.
pub fn transfers(cx: &mut App) -> Entity<Transfers> {
    if let Some(shared) = cx.try_global::<Shared>() {
        return shared.0.clone();
    }
    let config = super::config(cx);
    let (reports, rx) = flume::unbounded();
    let system = config.system.clone();
    let entity = cx.new(|cx: &mut Context<Transfers>| {
        crate::pump::pump(rx.clone(), cx.weak_entity(), |t: &mut Transfers, batch, cx| {
            t.apply(batch, cx);
            true
        });
        Transfers { config, list: Vec::new(), reports, rx, next: 0 }
    });
    cx.set_global(Shared(entity.clone()));
    let weak = entity.downgrade();
    nd::system::on_event(&system, move |event, cx| {
        if let SystemEvent::Activity { id, action: Some(action) } = event
            && action == "cancel"
            && let Some(id) = id.0.strip_prefix(ACTIVITY).and_then(|rest| rest.rsplit('.').next()?.parse().ok())
        {
            let _ = weak.update(cx, |t, cx| t.cancel(id, cx));
        }
    });
    entity
}

impl Transfers {
    pub fn get(&self, id: u64) -> Option<&Transfer> {
        self.list.iter().find(|t| t.id == id)
    }

    pub fn start(&mut self, device: Device, paths: Vec<PathBuf>, sheet: WindowId, cx: &mut Context<Self>) -> u64 {
        self.next += 1;
        let id = self.next;
        let (cancel, _) = flume::bounded(1);
        self.list.push(Transfer { id, device, paths, state: State::Waiting(None), sheet, cancel });
        self.run(id, None, cx);
        id
    }

    /// The same transfer again with the PIN the device asked for.
    pub fn retry_with_pin(&mut self, id: u64, pin: String, cx: &mut Context<Self>) {
        if self.get(id).is_some_and(|t| matches!(t.state, State::NeedsPin { .. })) {
            self.run(id, Some(pin), cx);
        }
    }

    fn run(&mut self, id: u64, pin: Option<String>, cx: &mut Context<Self>) {
        let Some(t) = self.list.iter_mut().find(|t| t.id == id) else { return };
        let (cancel, cancelled) = flume::bounded(1);
        t.cancel = cancel;
        t.state = State::Waiting(None);
        let job = Job { paths: t.paths.clone(), pin, cancel: cancelled, id, reports: self.reports.clone() };
        t.device.route.send(&self.config, job);
        self.show(id);
        cx.notify();
    }

    pub fn cancel(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(t) = self.list.iter_mut().find(|t| t.id == id) else { return };
        if t.state.is_over() {
            return;
        }
        let _ = t.cancel.try_send(());
        // No thread is left to answer for a transfer that waits for a PIN.
        if matches!(t.state, State::NeedsPin { .. }) {
            self.apply(vec![(id, State::Cancelled)], cx);
        }
    }

    /// Nobody is left to type a PIN once the sheet has closed.
    pub(super) fn sheet_closed(&mut self, sheet: WindowId, cx: &mut Context<Self>) {
        let asking = self.list.iter().filter(|t| t.sheet == sheet && matches!(t.state, State::NeedsPin { .. }));
        let batch: Vec<_> = asking.map(|t| (t.id, State::Cancelled)).collect();
        self.apply(batch, cx);
    }

    fn apply(&mut self, batch: Vec<(u64, State)>, cx: &mut Context<Self>) {
        for (id, state) in batch {
            let Some(t) = self.list.iter_mut().find(|t| t.id == id) else { continue };
            if t.state.is_over() {
                continue;
            }
            let unanswerable = matches!(state, State::NeedsPin { .. }) && !cx.window_ids().any(|w| w == t.sheet);
            t.state = if unanswerable { State::Cancelled } else { state };
            self.show(id);
        }
        cx.notify();
    }

    /// The activity as the transfer stands now.
    fn show(&self, id: u64) {
        let Some(t) = self.get(id) else { return };
        let name = one_line(&t.device.name);
        let what = title_of(&t.paths);
        let activity = ActivityId(format!("{ACTIVITY}{}.{id}", std::process::id()));
        let activities = self.config.system.activities();
        let end = match &t.state {
            State::Done => {
                Some(ActivityEnd::Done(Notification::new(tr!("Sent to {name}", name = name)).body(what.clone())))
            }
            State::Partly { .. } => {
                Some(ActivityEnd::Done(Notification::new(tr!("Partly sent to {name}", name = name)).body(t.status())))
            }
            State::Declined | State::Failed(_) => {
                Some(ActivityEnd::Failed(Notification::new(tr!("Not sent to {name}", name = name)).body(t.status())))
            }
            State::Cancelled => Some(ActivityEnd::Cancelled),
            _ => None,
        };
        if let Some(end) = end {
            drop(activities.end(activity, end));
            return;
        }
        let progress = match t.state {
            State::Sending { done, total } if total > 0 => ActivityProgress::Bytes { done, total },
            _ => ActivityProgress::Working,
        };
        let shown = Activity::new(activity.0, ActivityKind::Task, tr!("Sending to {name}", name = name))
            .detail(what)
            .progress(progress)
            .action("cancel", tr!("Cancel"));
        drop(activities.set(shown));
    }

    /// Applies what the threads have reported, waiting up to `wait` for the first report: the
    /// host's pump, for tier 1 tests.
    pub fn drain(&mut self, wait: Duration, cx: &mut Context<Self>) {
        let mut batch: Vec<_> = self.rx.recv_timeout(wait).into_iter().collect();
        batch.extend(self.rx.try_iter());
        if !batch.is_empty() {
            self.apply(batch, cx);
        }
    }
}
