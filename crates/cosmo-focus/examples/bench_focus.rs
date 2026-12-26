//! Window identities and activation events for CAA-5. Never reads titles out
//! to the runner. Window ids match computer-use-linux's COSMIC backend.

#[path = "../src/protocols.rs"]
mod protocols;

use std::io::{BufRead, Write};
use std::os::fd::AsFd;

use anyhow::{Context, bail};
use protocols::toplevel_info_v1::client::{
    zcosmic_toplevel_handle_v1 as cosmic_top, zcosmic_toplevel_info_v1 as cosmic_info,
};
use protocols::toplevel_management_v1::client::zcosmic_toplevel_manager_v1 as manager;
use rustix::event::{PollFd, PollFlags, poll};
use serde_json::json;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, event_created_child};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1 as top, ext_foreign_toplevel_list_v1 as list,
};

struct Window {
    foreign: top::ExtForeignToplevelHandleV1,
    cosmic: cosmic_top::ZcosmicToplevelHandleV1,
    identity: WindowIdentity,
    id: Option<u64>,
    handle: u64,
}

#[derive(Default)]
struct WindowIdentity {
    app: String,
    done: bool,
    active: Option<bool>,
    early_activation: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum InitialDone {
    UnknownApp,
    Identified { activated: bool },
}

impl WindowIdentity {
    fn update_active(&mut self, active: bool) -> bool {
        let activated = active && self.active != Some(true);
        self.active = Some(active);
        if !self.done {
            self.early_activation |= activated;
            return false;
        }
        activated
    }

    fn complete(&mut self) -> InitialDone {
        self.done = true;
        if self.app.is_empty() {
            InitialDone::UnknownApp
        } else {
            InitialDone::Identified {
                activated: self.early_activation,
            }
        }
    }

    fn published_active(&self) -> Option<bool> {
        if self.done { self.active } else { None }
    }
}

#[derive(Default)]
struct Feed {
    info: Option<cosmic_info::ZcosmicToplevelInfoV1>,
    windows: Vec<Window>,
    serial: u64,
    ready: bool,
}

impl Feed {
    fn publish(&self) -> anyhow::Result<()> {
        let rows: Vec<_> = self
            .windows
            .iter()
            .map(|w| {
                json!({"handle": w.handle, "id": w.id, "app": w.identity.app,
                       "active": w.identity.published_active()})
            })
            .collect();
        let pending = self.windows.iter().any(|w| !w.identity.done);
        emit(json!({"windows": rows, "pending_identity": pending}))
    }
}

fn emit(value: serde_json::Value) -> anyhow::Result<()> {
    writeln!(std::io::stdout().lock(), "{value}")?;
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Feed>(&conn)?;
    let qh = queue.handle();
    let _list: list::ExtForeignToplevelListV1 = globals.bind(&qh, 1..=1, ())?;
    let info = globals.bind(&qh, 2..=3, ())?;
    let manager: manager::ZcosmicToplevelManagerV1 = globals.bind(&qh, 1..=4, ())?;
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ())?;
    let mut state = Feed {
        info: Some(info),
        ..Feed::default()
    };
    queue.roundtrip(&mut state)?;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        queue.roundtrip(&mut state)?;
        if state
            .windows
            .iter()
            .any(|w| w.identity.done && w.identity.app.is_empty())
        {
            bail!("compositor did not identify an initial window");
        }
        if state
            .windows
            .iter()
            .all(|w| w.identity.published_active().is_some())
        {
            break;
        }
        if std::time::Instant::now() >= until {
            bail!("initial compositor state incomplete");
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    state.ready = true;
    state.publish()?;
    let input = std::io::stdin();
    let mut input = input.lock();
    loop {
        queue.flush()?;
        let Some(read) = queue.prepare_read() else {
            queue.dispatch_pending(&mut state)?;
            state.publish()?;
            continue;
        };
        let mut fds = [
            PollFd::new(&conn, PollFlags::IN),
            PollFd::from_borrowed_fd(input.as_fd(), PollFlags::IN),
        ];
        poll(&mut fds, None)?;
        if fds[0].revents().intersects(PollFlags::ERR | PollFlags::HUP) {
            bail!("compositor disconnected");
        }
        if fds[0].revents().contains(PollFlags::IN) {
            read.read()?;
            queue.dispatch_pending(&mut state)?;
            state.publish()?;
        } else {
            drop(read);
        }
        if !fds[1].revents().is_empty() {
            let mut line = String::new();
            if input.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let (verb, handle) = line
                .trim()
                .split_once(' ')
                .context("expected verb and handle")?;
            let handle: u64 = handle.parse().context("invalid window handle")?;
            if let Some(w) = state.windows.iter().find(|w| w.handle == handle) {
                match verb {
                    "close" => manager.close(&w.cosmic),
                    "activate" => manager.activate(&w.cosmic, &seat),
                    _ => bail!("invalid window operation"),
                }
            }
        }
    }
}

macro_rules! ignore {
    ($($t:ty),+) => {$(
        impl Dispatch<$t, ()> for Feed {
            fn event(_: &mut Self, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )+};
}
ignore!(manager::ZcosmicToplevelManagerV1, wl_seat::WlSeat);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Feed {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<list::ExtForeignToplevelListV1, ()> for Feed {
    fn event(
        state: &mut Self,
        _: &list::ExtForeignToplevelListV1,
        event: list::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let list::Event::Toplevel { toplevel } = event {
            let cosmic = state
                .info
                .as_ref()
                .unwrap()
                .get_cosmic_toplevel(&toplevel, qh, ());
            state.serial += 1;
            state.windows.push(Window {
                foreign: toplevel,
                cosmic,
                identity: WindowIdentity::default(),
                id: None,
                handle: state.serial,
            });
            if state.ready {
                let _ = emit(json!({"pending_identity": true}));
            }
        }
    }

    event_created_child!(Feed, list::ExtForeignToplevelListV1, [
        list::EVT_TOPLEVEL_OPCODE => (top::ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<top::ExtForeignToplevelHandleV1, ()> for Feed {
    fn event(
        state: &mut Self,
        handle: &top::ExtForeignToplevelHandleV1,
        event: top::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(i) = state.windows.iter().position(|w| w.foreign == *handle) else {
            return;
        };
        let w = &mut state.windows[i];
        match event {
            top::Event::AppId { app_id } => w.identity.app = app_id,
            top::Event::Done if !w.identity.done => match w.identity.complete() {
                InitialDone::UnknownApp if state.ready => {
                    let _ = emit(json!({"unknown_app": true}));
                }
                InitialDone::Identified { activated: true } if state.ready => {
                    emit_activation(w);
                }
                _ => {}
            },
            top::Event::Identifier { identifier } => {
                // FNV-1a over the compositor's stable identifier, as used by
                // computer-use-linux v0.5.0's COSMIC window selector.
                w.id = Some(identifier.bytes().fold(0xcbf29ce484222325, |hash, byte| {
                    (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
                }));
            }
            top::Event::Closed => {
                let w = state.windows.remove(i);
                w.cosmic.destroy();
                w.foreign.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<cosmic_info::ZcosmicToplevelInfoV1, ()> for Feed {
    fn event(
        _: &mut Self,
        _: &cosmic_info::ZcosmicToplevelInfoV1,
        _: cosmic_info::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(Feed, cosmic_info::ZcosmicToplevelInfoV1, [
        cosmic_info::EVT_TOPLEVEL_OPCODE => (cosmic_top::ZcosmicToplevelHandleV1, ()),
    ]);
}

impl Dispatch<cosmic_top::ZcosmicToplevelHandleV1, ()> for Feed {
    fn event(
        state: &mut Self,
        handle: &cosmic_top::ZcosmicToplevelHandleV1,
        event: cosmic_top::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(w) = state.windows.iter_mut().find(|w| w.cosmic == *handle) else {
            return;
        };
        if let cosmic_top::Event::State { state: flags } = event {
            let active = flags
                .chunks_exact(4)
                .any(|flag| flag == 2_u32.to_ne_bytes());
            if w.identity.update_active(active) && state.ready {
                emit_activation(w);
            }
        }
    }
}

fn emit_activation(window: &Window) {
    // Emit before the end-of-batch snapshot so a second activation cannot
    // erase an unsafe first one. An early activation is held until first done.
    let _ = emit(json!({"activated": {"handle": window.handle, "app": window.identity.app}}));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_activation_waits_for_app_id_and_first_done() {
        let mut identity = WindowIdentity::default();
        assert!(!identity.update_active(true));
        assert_eq!(identity.published_active(), None);
        identity.app = "io.github.speerdo.BenchNotes".into();
        assert_eq!(identity.published_active(), None);
        assert_eq!(
            identity.complete(),
            InitialDone::Identified { activated: true }
        );
        assert_eq!(identity.published_active(), Some(true));
        assert!(!identity.update_active(true));
    }

    #[test]
    fn early_activation_is_kept_even_if_the_window_loses_focus_before_done() {
        let mut identity = WindowIdentity::default();
        assert!(!identity.update_active(true));
        assert!(!identity.update_active(false));
        identity.app = "other.App".into();
        assert_eq!(
            identity.complete(),
            InitialDone::Identified { activated: true }
        );
        assert_eq!(identity.published_active(), Some(false));
    }

    #[test]
    fn missing_app_id_at_first_done_fails_closed() {
        let mut identity = WindowIdentity::default();
        assert!(!identity.update_active(true));
        assert_eq!(identity.complete(), InitialDone::UnknownApp);
    }
}
