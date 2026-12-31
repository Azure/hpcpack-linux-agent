//! The jobs and tasks on this node.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use log::warn;
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::account::{Account, SshKeys};
use crate::protocol::TaskId;
use crate::task::Task;

type Tasks = BTreeMap<i32, Arc<Task>>;

pub struct Jobs {
    state: Mutex<State>,
    /// Tells the scheduler to compare its view of this node with ours.
    resync: AtomicBool,
}

#[derive(Default)]
struct State {
    jobs: BTreeMap<i32, Job>,
    /// Requests to start a task that are still being prepared. They can be overtaken by requests to end it.
    starts: HashMap<u64, PendingStart>,
    last_start: u64,
}

pub struct Job {
    pub account: Account,
    pub keys: SshKeys,
    pub tasks: Tasks,
}

struct PendingStart {
    id: TaskId,
    task_ended: bool,
    job_ended: bool,
}

/// A request to start a task. While this exists, a request to end the task is not lost.
pub struct StartTicket<'a> {
    jobs: &'a Jobs,
    number: u64,
}

impl StartTicket<'_> {
    /// Adds the job, or returns the keys if it has been ended in the meantime.
    pub fn add_job(&self, job: i32, account: Account, keys: SshKeys) -> Result<(), SshKeys> {
        let mut state = self.jobs.state.lock();
        if state.starts[&self.number].job_ended {
            return Err(keys);
        }
        state.jobs.insert(job, Job { account, keys, tasks: Tasks::new() });
        Ok(())
    }

    /// Adds the task, unless it is there already. From then on, it can be found and stopped.
    pub fn add_task(&self, task: &Arc<Task>) -> Result<bool> {
        let id = task.id();
        let mut state = self.jobs.state.lock();
        let start = &state.starts[&self.number];
        if start.job_ended || start.task_ended {
            bail!("{id} was ended before it started");
        }
        let job = state.jobs.get_mut(&id.job).with_context(|| not_started(id.job))?;
        // A task that has ended is only there until the scheduler has its result. It may start the task again before.
        if let Some(existing) = job.tasks.get(&id.task).filter(|t| !t.has_ended()) {
            warn!("{id}: the task has started already");
            existing.raise_requeue_count(id.requeue);
            return Ok(false);
        }
        job.tasks.insert(id.task, task.clone());
        Ok(true)
    }
}

impl Drop for StartTicket<'_> {
    fn drop(&mut self) {
        self.jobs.state.lock().starts.remove(&self.number);
    }
}

fn not_started(job: i32) -> String {
    format!("Job {job} was not started on this node.")
}

impl Jobs {
    pub fn new() -> Self {
        Self { state: Mutex::default(), resync: AtomicBool::new(true) }
    }

    pub fn announce_start(&self, id: TaskId) -> StartTicket<'_> {
        let mut state = self.state.lock();
        state.last_start += 1;
        let number = state.last_start;
        state.starts.insert(number, PendingStart { id, task_ended: false, job_ended: false });
        StartTicket { jobs: self, number }
    }

    pub fn account(&self, job: i32) -> Result<Account> {
        self.state.lock().jobs.get(&job).map(|j| j.account.clone()).with_context(|| not_started(job))
    }

    pub fn contains(&self, job: i32) -> bool {
        self.state.lock().jobs.contains_key(&job)
    }

    pub fn task(&self, job: i32, task: i32) -> Option<Arc<Task>> {
        self.state.lock().jobs.get(&job)?.tasks.get(&task).cloned()
    }

    /// Returns the task to stop, and prevents it from starting if it is about to.
    pub fn end_task(&self, job: i32, task: i32) -> Option<Arc<Task>> {
        let mut state = self.state.lock();
        let starts = state.starts.values_mut().filter(|s| s.id.job == job && s.id.task == task);
        starts.for_each(|s| s.task_ended = true);
        state.jobs.get(&job)?.tasks.get(&task).cloned()
    }

    /// Removes and returns the job, and prevents its tasks from starting.
    pub fn end_job(&self, job: i32) -> Option<Job> {
        let mut state = self.state.lock();
        state.starts.values_mut().filter(|s| s.id.job == job).for_each(|s| s.job_ended = true);
        state.jobs.remove(&job)
    }

    /// Removes this very task, not a later attempt that has taken its place.
    pub fn remove(&self, task: &Arc<Task>) {
        let id = task.id();
        if let Some(job) = self.state.lock().jobs.get_mut(&id.job)
            && job.tasks.get(&id.task).is_some_and(|t| Arc::ptr_eq(t, task))
        {
            job.tasks.remove(&id.task);
        }
    }

    /// Leaves SSH keys to another job of the same user, or returns them if there is none.
    pub fn bequeath(&self, account: &Account, keys: SshKeys) -> Option<SshKeys> {
        match self.state.lock().jobs.values_mut().find(|j| j.account.name == account.name) {
            Some(heir) => heir.keys.adopt(keys),
            None => return Some(keys),
        }
        None
    }

    pub fn request_resync(&self) {
        self.resync.store(true, Ordering::Relaxed);
    }

    /// The heartbeat, and whether it asks for a resync. That has to be requested again if the heartbeat gets lost.
    pub fn heartbeat(&self, node: &str) -> (Value, bool) {
        let resync = self.resync.swap(false, Ordering::Relaxed);
        // Copied first, as looking up the usage of the tasks takes a moment.
        let jobs: Vec<(i32, Tasks)> = self.state.lock().jobs.iter().map(|(id, job)| (*id, job.tasks.clone())).collect();
        let jobs: Vec<Value> = jobs.iter().map(|(id, tasks)| job_report(*id, tasks)).collect();
        let body = json!({ "Availability": 0, "JustStarted": resync, "MacAddress": "", "Name": node, "Jobs": jobs });
        (body, resync)
    }

    pub fn job_count(&self) -> usize {
        self.state.lock().jobs.len()
    }

    pub fn task_count(&self) -> usize {
        self.state.lock().jobs.values().map(|j| j.tasks.len()).sum()
    }

    pub fn cores_in_use(&self, cores: usize) -> usize {
        let state = self.state.lock();
        let mut used = vec![0u64; cores.div_ceil(64)];
        for task in state.jobs.values().flat_map(|j| j.tasks.values()) {
            if task.affinity().is_empty() {
                return cores;
            }
            used.iter_mut().zip(task.affinity()).for_each(|(u, a)| *u |= a);
        }
        used.iter().map(|u| u.count_ones() as usize).sum::<usize>().min(cores)
    }
}

pub fn job_report(job: i32, tasks: &Tasks) -> Value {
    json!({ "JobId": job, "Tasks": tasks.values().map(|t| t.report()).collect::<Vec<_>>() })
}
