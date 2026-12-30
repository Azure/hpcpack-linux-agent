//! The place where a task runs: a control group, a container, or if there is neither, just a tree of processes.

use std::time::Duration;

use nix::sys::signal::Signal;
use parking_lot::Mutex;
use tokio::time::{sleep, timeout};

use crate::cgroup::{Cgroup, Stats, descendants, signal_all};
use crate::docker::Container;

/// How long it normally takes at most until processes are gone after they were killed.
pub const MOMENT: Duration = Duration::from_secs(1);

/// Whatever the task gets is added here before it is used, so that it can be removed however far the task has come.
#[derive(Default)]
pub struct Sandbox(Mutex<Contents>);

#[derive(Clone, Default)]
struct Contents {
    cgroup: Option<Cgroup>,
    container: Option<Container>,
    /// The process that all others descend from, while it runs
    root: Option<i32>,
    /// Whether the job itself can be running, and not only what leads to it
    has_started: bool,
    /// The last known usage, as the control group of a container disappears together with it
    usage: Stats,
}

impl Sandbox {
    pub fn set_cgroup(&self, cgroup: Option<Cgroup>) {
        self.0.lock().cgroup = cgroup;
    }

    pub fn set_container(&self, container: Container) {
        self.0.lock().container = Some(container);
    }

    pub fn set_root(&self, pid: Option<i32>) {
        self.0.lock().root = pid;
    }

    pub fn set_started(&self) {
        self.0.lock().has_started = true;
    }

    pub fn has_started(&self) -> bool {
        self.0.lock().has_started
    }

    pub fn cgroup(&self) -> Option<Cgroup> {
        self.0.lock().cgroup.clone()
    }

    pub fn container(&self) -> Option<Container> {
        self.0.lock().container.clone()
    }

    pub fn stats(&self) -> Stats {
        let contents = self.0.lock().clone();
        if let Some(stats) = contents.cgroup.as_ref().and_then(Cgroup::stats) {
            self.0.lock().usage = stats.clone();
            return stats;
        }
        let is_tree = contents.cgroup.is_none() && contents.container.is_none();
        let pids = contents.root.filter(|_| is_tree).map(descendants).unwrap_or_default();
        Stats { pids, ..contents.usage }
    }

    pub async fn kill(&self) {
        // The last chance to see what a container has used
        self.stats();
        let Contents { cgroup, root, .. } = self.0.lock().clone();
        match (cgroup, root) {
            (Some(cgroup), _) => cgroup.kill().await,
            (None, Some(root)) => signal_all(&descendants(root), Signal::SIGKILL),
            (None, None) => {}
        }
    }

    /// Asks the processes to end, like Ctrl+C.
    pub async fn interrupt(&self) {
        let Contents { cgroup, root, .. } = self.0.lock().clone();
        match (cgroup, root) {
            (Some(cgroup), _) => cgroup.interrupt().await,
            (None, Some(root)) => signal_all(&descendants(root), Signal::SIGINT),
            (None, None) => {}
        }
    }

    /// Waits until there are no processes.
    pub async fn emptied(&self) {
        while !self.stats().pids.is_empty() {
            sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn remove(&self) {
        self.kill().await;
        // If something is stuck, removing the control group logs it.
        let _ = timeout(MOMENT, self.emptied()).await;
        let (container, cgroup) = {
            let mut contents = self.0.lock();
            contents.root = None;
            (contents.container.take(), contents.cgroup.take())
        };
        match (container, cgroup) {
            // Docker made the control group of a container, and removes it.
            (Some(container), _) => container.remove().await,
            (None, Some(cgroup)) => cgroup.remove().await,
            (None, None) => {}
        }
    }
}
