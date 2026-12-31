//! The operations that the scheduler can request.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::future::join_all;
use log::{error, info, warn};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};
use tokio::time::sleep;

use crate::account::{self, Account, SshKeys};
use crate::jobs::{StartTicket, job_report};
use crate::monitor::Monitor;
use crate::net::expect_ok;
use crate::node::Node;
use crate::protocol::{EndJob, EndTask, Start, StartInfo, Target, TaskId};
use crate::sandbox::MOMENT;
use crate::task::{End, Outcome, StopRequest, StopRequests, Task};
use crate::{docker, filter, hosts, reports};

const JOB_ENDED: i32 = 170;
const TASK_ENDED: i32 = 171;

pub struct Executor {
    node: Arc<Node>,
    monitor: Arc<Monitor>,
    /// Triggers a heartbeat to the current address, even if one to an earlier address is stuck.
    heartbeat_due: Arc<Notify>,
    /// Held while SSH keys of an account are added or removed, so that ending one job cannot remove the keys that
    /// another job of the same user is about to rely on.
    key_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Executor {
    pub async fn start(node: Arc<Node>) -> Arc<Self> {
        node.hierarchy.cleanup().await;
        docker::cleanup().await;

        let monitor = Monitor::start(node.clone());
        let heartbeat_due = Arc::new(Notify::new());
        tokio::spawn(reports::register(node.clone(), monitor.clone()));
        tokio::spawn(reports::send_heartbeats(node.clone(), heartbeat_due.clone()));
        tokio::spawn(hosts::run(node.clone()));
        Arc::new(Self { node, monitor, heartbeat_due, key_locks: Mutex::default() })
    }

    pub async fn start_job_and_task(self: &Arc<Self>, body: Value, callback: String) -> Result<Value> {
        let id = Start::deserialize(&body)?.id();
        let ticket = self.node.jobs.announce_start(id);
        let request = Start::deserialize(filter::run("OnJobTaskStart.sh", id, body).await?)?;
        self.start_job(&ticket, &request).await?;
        self.launch(&ticket, request.id(), request.info, callback).await
    }

    pub async fn start_task(self: &Arc<Self>, body: Value, callback: String) -> Result<Value> {
        let id = Start::deserialize(&body)?.id();
        let ticket = self.node.jobs.announce_start(id);
        let request = Start::deserialize(filter::run("OnTaskStart.sh", id, body).await?)?;
        self.launch(&ticket, request.id(), request.info, callback).await
    }

    /// Prepares the account of the job, unless another task has done so already.
    async fn start_job(&self, ticket: &StartTicket<'_>, request: &Start) -> Result<()> {
        let id = request.id();
        let is_admin = request.info.flag("CCP_ISADMIN");
        let map_admin = request.info.flag("CCP_MAP_ADMIN_USER");
        let name = account::map_user(&request.user, is_admin, map_admin, request.info.flag("CCP_PRESERVE_DOMAIN"))?;
        let account = match &name {
            Some(name) => account::ensure(name, &request.password, is_admin).await?,
            None => Account::lookup("root")?.context("there is no root account")?,
        };

        let lock = self.key_lock(&account);
        let guard = lock.lock().await;
        if self.node.jobs.contains(id.job) {
            return Ok(());
        }
        // An administrator mapped to root keeps root's own keys.
        let keys = if !is_admin || map_admin || request.user.eq_ignore_ascii_case(account::WINDOWS_SYSTEM) {
            account.add_ssh_keys(&request.private_key, &request.public_key).await
        } else {
            SshKeys::default()
        };
        if let Err(keys) = ticket.add_job(id.job, account.clone(), keys) {
            drop(guard);
            self.remove_keys(&account, keys).await;
            bail!("{id} was ended before it started");
        }
        Ok(())
    }

    fn key_lock(&self, account: &Account) -> Arc<tokio::sync::Mutex<()>> {
        self.key_locks.lock().entry(account.name.clone()).or_default().clone()
    }

    /// Removes the SSH keys of a job that is gone, unless the user has another one here.
    async fn remove_keys(&self, account: &Account, keys: SshKeys) {
        let lock = self.key_lock(account);
        let _guard = lock.lock().await;
        if let Some(keys) = self.node.jobs.bequeath(account, keys) {
            account.remove_ssh_keys(&keys).await;
        }
    }

    async fn launch(
        self: &Arc<Self>,
        ticket: &StartTicket<'_>,
        id: TaskId,
        info: StartInfo,
        callback: String,
    ) -> Result<Value> {
        let (task, requests) = Task::new(id, info, self.node.jobs.account(id.job)?);
        if ticket.add_task(&task)? {
            let (ready, is_ready) = oneshot::channel();
            tokio::spawn(self.clone().supervise(task.clone(), requests, callback, ready));
            // The scheduler expects the container for the ranks to be there when it starts the primary task.
            if task.is_secondary() {
                let _ = is_ready.await;
            }
        }
        Ok(Value::Null)
    }

    /// Runs a task and tells the scheduler how it ended: in the answer to the request to stop it, or in a report.
    async fn supervise(
        self: Arc<Self>,
        task: Arc<Task>,
        mut requests: StopRequests,
        callback: String,
        ready: oneshot::Sender<()>,
    ) {
        let (outcome, mut asked, callback) = match task.run(&self.node, &mut requests, ready).await {
            End::Finished { outcome, request } => (outcome, Vec::from_iter(request), Some(callback)),
            End::Stopped { mut request, gone } => {
                let outcome = Outcome { exit_code: request.exit_code, message: String::new() };
                if task.is_secondary() {
                    // The next container needs the ports of this one.
                    task.clean_up(false).await;
                }
                if gone && request.is_awaited() {
                    task.set_ended(outcome);
                    self.node.jobs.remove(&task);
                    answer_all(&task, vec![request], requests);
                    return task.clean_up(false).await;
                }
                task.set_exit_code(outcome.exit_code);
                request.answer(task.report());
                (outcome, Vec::new(), request.callback)
            }
        };

        // The end is reported after cleaning up, as the next task may need what this one has used, but even if a process
        // is stuck in the kernel, as the scheduler would wait forever. The folder of a failed task is kept.
        let (cleaned, succeeded) = (task.clone(), outcome.exit_code == 0);
        let cleaning = tokio::spawn(async move { cleaned.clean_up(succeeded).await });
        // Whoever asks for the end does not wait for as long as Docker may need.
        let patience = async {
            if asked.is_empty() {
                asked.extend(requests.recv().await);
            }
            sleep(MOMENT).await;
        };
        tokio::select! {
            _ = cleaning => {}
            () = patience => {}
        }
        task.set_ended(outcome);
        let is_known = answer_all(&task, asked, requests);
        let is_delivered = match callback.filter(|_| !is_known) {
            Some(callback) => self.report_end(&task, &callback).await,
            None => true,
        };
        // Otherwise, the scheduler finds the result in the next heartbeat and then ends the task. If the task was not
        // there, it would run again.
        if is_delivered {
            self.node.jobs.remove(&task);
        }
    }

    async fn report_end(&self, task: &Task, callback: &str) -> bool {
        let node = &self.node;
        let id = task.id();
        let body = json!({ "JobId": id.job, "TaskInfo": task.report(), "NodeName": node.name });
        let result = async {
            let configured = node.config.str("TaskCompletionUri");
            let uri = if configured.is_empty() { callback } else { &configured };
            let uri = node.net.resolve(uri, "DefaultServiceName").await?;
            expect_ok(node.net.post(&uri, &body)?.send().await?)?;
            info!("{id}: reported completion to {uri}");
            anyhow::Ok(())
        };
        if let Err(e) = result.await {
            error!("{id}: cannot report completion: {e:#}");
            node.jobs.request_resync();
            node.net.invalidate();
            return false;
        }
        true
    }

    pub async fn end_job(self: &Arc<Self>, body: Value) -> Result<Value> {
        let EndJob { job } = EndJob::deserialize(&body)?;
        info!("Job {job}: ending");
        tokio::spawn(async move {
            let id = TaskId { job, task: 0, requeue: 0 };
            if let Err(e) = filter::run("OnJobEnd.sh", id, body).await {
                error!("Job {job}: {e:#}");
            }
        });
        let Some(ended) = self.node.jobs.end_job(job) else {
            warn!("Job {job}: already finished");
            return Ok(Value::Null);
        };
        join_all(ended.tasks.values().map(|task| task.stop(JOB_ENDED, Duration::ZERO, None))).await;
        self.remove_keys(&ended.account, ended.keys).await;
        Ok(job_report(job, &ended.tasks))
    }

    pub async fn end_task(&self, body: Value, callback: String) -> Result<Value> {
        let EndTask { target: Target { job, task }, grace_seconds } = EndTask::deserialize(body)?;
        let Some(task) = self.node.jobs.end_task(job, task) else {
            warn!("Job {job}, Task {task}: already finished");
            return Ok(Value::Null);
        };
        if task.has_ended() {
            // The scheduler has the result by now.
            self.node.jobs.remove(&task);
            return Ok(task.report());
        }
        info!("{}: ending, grace period {grace_seconds}s", task.id());
        let grace = Duration::from_secs(grace_seconds.max(0) as u64);
        Ok(task.stop(TASK_ENDED, grace, Some(callback)).await)
    }

    pub async fn peek_task_output(&self, body: Value) -> Result<Value> {
        let Target { job, task } = Target::deserialize(body)?;
        Ok(match self.node.jobs.task(job, task) {
            Some(task) => task.peek().await.into(),
            None => "".into(),
        })
    }

    pub fn ping(&self, callback: &str) -> Result<Value> {
        let config = &self.node.config;
        if !callback.is_empty() && config.str("HeartbeatUri") != callback {
            config.set("HeartbeatUri", callback)?;
            self.heartbeat_due.notify_one();
        }
        Ok(Value::Null)
    }

    pub fn metric(&self, callback: &str) -> Result<Value> {
        self.monitor.report_to(callback)?;
        Ok(Value::Null)
    }

    pub fn metric_config(&self, body: &Value, callback: &str) -> Result<Value> {
        self.metric(callback)?;
        self.monitor.configure(body);
        Ok(Value::Null)
    }
}

/// Answers all requests to stop a task that has ended, including those that arrive at this very moment.
///
/// Returns whether that makes a report unnecessary. If a request has left the task time to end by itself, it does not.
fn answer_all(task: &Task, asked: Vec<StopRequest>, mut requests: StopRequests) -> bool {
    requests.close();
    let mut is_known = false;
    for mut request in asked.into_iter().chain(std::iter::from_fn(|| requests.try_recv().ok())) {
        request.answer(task.report());
        is_known |= request.grace.is_zero();
    }
    is_known
}
