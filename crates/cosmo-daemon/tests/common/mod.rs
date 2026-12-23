//! A made-up desktop for tests that confirm held calls: what has focus, what
//! Cosmo's terminal pane holds, the clipboard and the screen lock.
// Each test binary uses its own part of this.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use cosmo_daemon::confirm::Surroundings;
use cosmo_daemon::engine::Engine;
use cosmo_focus::control::Window;
use cosmo_gate::{LockSource, LockState};
use cosmo_tools::terminal::Pane;
use futures::future::BoxFuture;
use tokio::sync::Notify;

pub struct Screen {
    pub focused: Mutex<Option<Window>>,
    pub pane: Mutex<Pane>,
    pub clipboard: Mutex<String>,
    pub lock: Mutex<LockState>,
    /// Set when the terminal pane can't be read.
    pub pane_unreadable: Mutex<bool>,
    /// While set, reading the pane waits for it to be notified.
    pub pane_pause: Mutex<Option<Arc<Notify>>>,
    /// Notified when a read starts waiting.
    pub pane_waiting: Notify,
}

impl Default for Screen {
    fn default() -> Self {
        Self {
            focused: Mutex::new(Some(window("w1", "org.example.Editor", "Notes"))),
            pane: Mutex::new(Pane {
                id: "%0".into(),
                command: "bash".into(),
                directory: "/home/user".into(),
                cursor_line: "$".into(),
            }),
            clipboard: Mutex::new("hello".into()),
            lock: Mutex::new(LockState::Unlocked),
            pane_unreadable: Mutex::new(false),
            pane_pause: Mutex::new(None),
            pane_waiting: Notify::new(),
        }
    }
}

pub fn window(identifier: &str, app_id: &str, title: &str) -> Window {
    Window {
        identifier: identifier.into(),
        app_id: app_id.into(),
        title: title.into(),
        ..Window::default()
    }
}

impl Surroundings for Screen {
    fn focused(&self) -> BoxFuture<'_, Result<Option<Window>, String>> {
        Box::pin(async { Ok(self.focused.lock().unwrap().clone()) })
    }

    fn pane(&self) -> BoxFuture<'_, Result<Option<Pane>, String>> {
        Box::pin(async {
            let pause = self.pane_pause.lock().unwrap().clone();
            if let Some(resume) = pause {
                self.pane_waiting.notify_one();
                resume.notified().await;
            }
            if *self.pane_unreadable.lock().unwrap() {
                return Err("tmux didn't answer".into());
            }
            Ok(Some(self.pane.lock().unwrap().clone()))
        })
    }

    fn clipboard(&self) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(async { Ok(self.clipboard.lock().unwrap().clone()) })
    }
}

struct Lock(Arc<Screen>);

impl LockSource for Lock {
    fn probe(&self) -> LockState {
        *self.0.lock.lock().unwrap()
    }
}

/// Give `engine` a desktop of its own, unlocked.
pub fn attach(engine: &Engine) -> Arc<Screen> {
    let screen = Arc::new(Screen::default());
    engine.attach_surroundings(Arc::clone(&screen) as Arc<dyn Surroundings>);
    engine.attach_lock_source(Arc::new(Lock(Arc::clone(&screen))));
    screen
}
