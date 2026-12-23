//! What can cut a task short: Stop, a new instruction, or its deadline
//! (`docs/task-control.md`).

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use cosmo_ipc::State;
use cosmo_reason::history::Interruption;
use cosmo_reason::tools::ToolHost;
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;

/// The signals every task watches.
pub(crate) struct Tasks {
    /// Bumped by a new instruction and by Stop.
    replaced: watch::Sender<u64>,
    /// Bumped by Stop only.
    stopped: watch::Sender<u64>,
    /// See [`Tasks::commit`].
    commit: Mutex<()>,
    /// Tasks in hand, oldest first.
    working: Mutex<Vec<InHand>>,
    next: AtomicU64,
}

struct InHand {
    id: u64,
    /// What the daemon shows while it works; `None` once it has been cut.
    state: Option<State>,
    /// A new instruction cuts it, not only a Stop.
    replaceable: bool,
}

impl Tasks {
    pub fn new() -> Self {
        Self {
            replaced: watch::channel(0).0,
            stopped: watch::channel(0).0,
            commit: Mutex::new(()),
            working: Mutex::new(Vec::new()),
            next: AtomicU64::new(0),
        }
    }

    /// Held while a Stop or a new instruction takes effect, and while a task
    /// publishes what it did, so nothing from a cut task slips out after.
    /// Never held across an await.
    pub fn commit(&self) -> MutexGuard<'_, ()> {
        self.commit.lock().unwrap()
    }

    /// Cut the tasks in hand: all of them for a Stop, else the replaceable
    /// ones.
    pub fn cut(&self, stop: bool) {
        // Stop first: a task woken between the two must read it as a Stop.
        if stop {
            self.stopped.send_modify(|n| *n += 1);
        }
        self.replaced.send_modify(|n| *n += 1);
        // A cut task may take a moment to let go; it no longer shows.
        for task in self.working.lock().unwrap().iter_mut() {
            if stop || task.replaceable {
                task.state = None;
            }
        }
    }

    /// A task that sees every cut made from now on, with `limit` to finish.
    pub fn watch(&self, limit: Duration) -> Task {
        Task {
            replaced: self.replaced.subscribe(),
            stopped: self.stopped.subscribe(),
            deadline: after(limit),
        }
    }

    /// Count `task` as in hand, showing `state`, until the guard drops.
    pub fn begin(self: &Arc<Self>, task: &Task, state: State, replaceable: bool) -> Working {
        // A cut made before this point must count here too.
        let commit = self.commit();
        self.begin_committed(&commit, task, state, replaceable)
    }

    /// [`Tasks::begin`] for a caller that already holds [`Tasks::commit`].
    pub fn begin_committed(
        self: &Arc<Self>,
        _commit: &MutexGuard<'_, ()>,
        task: &Task,
        state: State,
        replaceable: bool,
    ) -> Working {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.working.lock().unwrap().push(InHand {
            id,
            state: shown(task, state, replaceable),
            replaceable,
        });
        Working {
            tasks: Arc::clone(self),
            id,
        }
    }

    pub fn working(&self) -> usize {
        self.working.lock().unwrap().len()
    }

    /// What the newest task still going shows.
    pub fn state(&self) -> Option<State> {
        self.working
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|t| t.state)
    }
}

/// `limit` from now, or far enough to never come.
fn after(limit: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(limit)
        .unwrap_or_else(|| now + Duration::from_secs(365 * 24 * 60 * 60))
}

/// What a task in hand shows: nothing once it has been cut.
fn shown(task: &Task, state: State, replaceable: bool) -> Option<State> {
    let cut = match task.superseded() {
        Some(Interruption::Stopped) => true,
        Some(_) => replaceable,
        None => false,
    };
    (!cut).then_some(state)
}

/// One task in hand (see [`Tasks::begin`]).
pub(crate) struct Working {
    tasks: Arc<Tasks>,
    id: u64,
}

impl Working {
    /// Move it on to `state`, keeping its place, so there is no moment with
    /// nothing in hand between two stages. Call with [`Tasks::commit`] held.
    pub fn set(&self, _commit: &MutexGuard<'_, ()>, task: &Task, state: State, replaceable: bool) {
        let mut working = self.tasks.working.lock().unwrap();
        if let Some(entry) = working.iter_mut().find(|t| t.id == self.id) {
            entry.state = shown(task, state, replaceable);
            entry.replaceable = replaceable;
        }
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        self.tasks
            .working
            .lock()
            .unwrap()
            .retain(|t| t.id != self.id);
    }
}

/// One task's view of what can cut it short.
pub(crate) struct Task {
    replaced: watch::Receiver<u64>,
    stopped: watch::Receiver<u64>,
    deadline: Instant,
}

impl Task {
    /// How long it still has.
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Give it `limit` from now instead, keeping what it has seen cut.
    pub fn set_limit(&mut self, limit: Duration) {
        self.deadline = after(limit);
    }

    /// Whether its deadline has passed.
    pub fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    pub fn stopped(&self) -> bool {
        self.stopped.has_changed().unwrap_or(false)
    }

    /// Whether a Stop or a new instruction has arrived since it began.
    pub fn superseded(&self) -> Option<Interruption> {
        if self.stopped() {
            Some(Interruption::Stopped)
        } else if self.replaced.has_changed().unwrap_or(false) {
            Some(Interruption::Replaced)
        } else {
            None
        }
    }

    /// Run `work` until it finishes or the task is cut, which drops it where
    /// it stands. A new instruction cuts only a `replaceable` task.
    pub async fn run<T>(
        &self,
        replaceable: bool,
        work: impl Future<Output = T>,
    ) -> Result<T, Interruption> {
        let (mut replaced, mut stopped) = (self.replaced.clone(), self.stopped.clone());
        tokio::select! {
            biased;
            Ok(()) = stopped.changed() => Err(Interruption::Stopped),
            Ok(()) = replaced.changed(), if replaceable => Err(Interruption::Replaced),
            () = tokio::time::sleep_until(self.deadline) => Err(Interruption::TooLong),
            done = work => Ok(done),
        }
    }
}

/// A tool host that starts nothing once its task is cut, and knows whether a
/// call was running when it was.
pub(crate) struct Guarded<'a> {
    inner: &'a dyn ToolHost,
    tasks: &'a Tasks,
    task: &'a Task,
    running: AtomicBool,
}

impl<'a> Guarded<'a> {
    pub fn new(inner: &'a dyn ToolHost, tasks: &'a Tasks, task: &'a Task) -> Self {
        Self {
            inner,
            tasks,
            task,
            running: AtomicBool::new(false),
        }
    }

    /// A call was started and hasn't returned.
    pub fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Mark a call as started, unless the task has been cut.
    fn start(&self) -> bool {
        let _commit = self.tasks.commit();
        let cut = self.task.superseded().is_some() || self.task.expired();
        if !cut {
            self.running.store(true, Ordering::SeqCst);
        }
        !cut
    }
}

impl ToolHost for Guarded<'_> {
    fn tool_schemas(&self) -> Vec<Value> {
        self.inner.tool_schemas()
    }

    fn annotations_of(&self, tool: &str) -> cosmo_gate::Annotations {
        self.inner.annotations_of(tool)
    }

    fn execute(
        &self,
        tool: &str,
        args: Value,
    ) -> Pin<Box<dyn Future<Output = String> + Send + '_>> {
        let tool = tool.to_owned();
        Box::pin(async move {
            if !self.start() {
                // [`Task::run`] is about to drop this.
                std::future::pending::<()>().await;
            }
            let result = self.inner.execute(&tool, args).await;
            self.running.store(false, Ordering::SeqCst);
            result
        })
    }
}
