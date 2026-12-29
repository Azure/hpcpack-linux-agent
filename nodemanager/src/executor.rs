//! The operations the scheduler can request, and the periodic reports sent back to it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use log::{debug, error, info, warn};
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio::time::sleep;

use crate::account::{self, Account, SshKeys};
use crate::cgroup::Hierarchy;
use crate::config::Config;
use crate::monitor::Monitor;
use crate::net::{Net, expect_ok};
use crate::run::{Outcome, Run, StartInfo, TaskId};
use crate::table::{Table, Task, job_json};
use crate::{docker, filter, hosts};

const END_JOB_EXIT_CODE: i32 = 170;
const END_TASK_EXIT_CODE: i32 = 171;
const HEARTBEAT_SECONDS: u64 = 30;
const REGISTER_SECONDS: u64 = 300;

struct JobUser {
    account: Account,
    keys: SshKeys,
}

struct Stopped {
    gone: bool,
    /// Whether this call claimed the result, rather than the task's own completion.
    claimed: bool,
}

/// Never locked while waiting for anything, unlike the lock of a single account.
#[derive(Default)]
struct Users {
    by_job: HashMap<i32, JobUser>,
    accounts: HashMap<String, AccountUse>,
    /// Requests to start a task that are still being prepared.
    starting: Vec<Arc<Starting>>,
}

#[derive(Default)]
struct AccountUse {
    jobs: HashSet<i32>,
    /// Held while SSH keys are added or removed, so that ending one job cannot remove the keys that another job of the
    /// same user is about to rely on.
    lock: Arc<tokio::sync::Mutex<()>>,
}

struct Starting {
    id: TaskId,
    task_ended: AtomicBool,
    job_ended: AtomicBool,
}

/// Registers a request for as long as it exists.
struct StartGuard<'a> {
    users: &'a Mutex<Users>,
    entry: Arc<Starting>,
}

impl<'a> StartGuard<'a> {
    fn new(users: &'a Mutex<Users>, id: TaskId) -> Self {
        let entry = Arc::new(Starting { id, task_ended: AtomicBool::new(false), job_ended: AtomicBool::new(false) });
        users.lock().unwrap().starting.push(entry.clone());
        Self { users, entry }
    }

    /// Only meaningful while `users` is locked.
    fn check(&self) -> Result<()> {
        if self.job_ended() || self.entry.task_ended.load(Ordering::SeqCst) {
            bail!("{} was ended before it started", self.entry.id);
        }
        Ok(())
    }
}

impl StartGuard<'_> {
    fn job_ended(&self) -> bool {
        self.entry.job_ended.load(Ordering::SeqCst)
    }
}

impl Drop for StartGuard<'_> {
    fn drop(&mut self) {
        self.users.lock().unwrap().starting.retain(|s| !Arc::ptr_eq(s, &self.entry));
    }
}

impl Users {
    fn account_lock(&mut self, name: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.accounts.entry(name.to_owned()).or_default().lock.clone()
    }
}

#[derive(Default)]
struct Loops {
    heartbeat: Option<JoinHandle<()>>,
    metric: Option<JoinHandle<()>>,
}

pub struct Executor {
    node: String,
    config: Arc<Config>,
    net: Arc<Net>,
    table: Arc<Table>,
    monitor: Arc<Monitor>,
    hierarchy: Hierarchy,
    users: Mutex<Users>,
    loops: Mutex<Loops>,
}

impl Executor {
    pub async fn start(node: String, config: Arc<Config>, net: Arc<Net>) -> Arc<Self> {
        let hierarchy = Hierarchy::detect();
        match &hierarchy {
            Hierarchy::V2(root) => info!("Using cgroup v2 at {}", root.display()),
            Hierarchy::V1(_) => info!("Using cgroup v1"),
            Hierarchy::None => warn!("No usable cgroup hierarchy, tasks are tracked by their process tree"),
        }
        hierarchy.cleanup().await;
        docker::cleanup().await;

        let table = Arc::new(Table::new(node.clone()));
        let monitor = Monitor::start(node.clone(), config.clone(), net.clone(), table.clone());
        let this = Arc::new(Self {
            node,
            config,
            net,
            table,
            monitor,
            hierarchy,
            users: Default::default(),
            loops: Default::default(),
        });
        tokio::spawn(this.clone().register_loop());
        tokio::spawn(hosts::run(this.config.clone(), this.net.clone()));
        this.restart_heartbeat();
        this.restart_metric();
        this
    }

    pub async fn start_job_and_task(self: &Arc<Self>, body: Value, callback: String) -> Result<Value> {
        let id = task_id(&body)?;
        let guard = StartGuard::new(&self.users, id);
        let body = filter::run("OnJobTaskStart.sh", id, body).await?;
        let id = task_id(&body)?;
        let info = start_info(&body)?;
        let flag = |name: &str| info.env.get(name).is_some_and(|v| v == "1");
        let is_admin = flag("CCP_ISADMIN");
        let map_admin = flag("CCP_MAP_ADMIN_USER");
        let requested = text(&body, "m_Item3");
        let is_system = requested.eq_ignore_ascii_case(account::WINDOWS_SYSTEM);
        let mapped = account::map_user(&requested, is_admin, map_admin, flag("CCP_PRESERVE_DOMAIN"))?;

        let account = match &mapped {
            Some(name) => account::ensure(name, &text(&body, "m_Item4"), is_admin).await?,
            None => Account::lookup("root")?.context("there is no root account")?,
        };
        let lock = self.users.lock().unwrap().account_lock(&account.name);
        let keys_lock = lock.lock().await;
        let known = self.users.lock().unwrap().by_job.contains_key(&id.job);
        if !known {
            // An administrator mapped to root keeps root's own keys.
            let keys = if !is_admin || map_admin || is_system {
                account.add_ssh_keys(&text(&body, "m_Item5"), &text(&body, "m_Item6")).await
            } else {
                SshKeys::default()
            };
            let user = JobUser { account, keys };
            let orphan = {
                let mut users = self.users.lock().unwrap();
                if guard.job_ended() {
                    Some(user)
                } else {
                    users.accounts.entry(user.account.name.clone()).or_default().jobs.insert(id.job);
                    users.by_job.insert(id.job, user);
                    None
                }
            };
            if orphan.is_some() {
                drop(keys_lock);
                self.release(id.job, orphan).await;
                bail!("{id} was ended before it started");
            }
        }
        drop(keys_lock);
        self.launch(&guard, id, info, callback).await
    }

    pub async fn start_task(self: &Arc<Self>, body: Value, callback: String) -> Result<Value> {
        let id = task_id(&body)?;
        let guard = StartGuard::new(&self.users, id);
        let body = filter::run("OnTaskStart.sh", id, body).await?;
        self.launch(&guard, task_id(&body)?, start_info(&body)?, callback).await
    }

    async fn launch(
        self: &Arc<Self>,
        guard: &StartGuard<'_>,
        id: TaskId,
        info: StartInfo,
        callback: String,
    ) -> Result<Value> {
        let is_secondary = info.command_line.is_empty();
        let docker_env = if is_secondary { info.env.clone() } else { BTreeMap::new() };
        // From here until the task can be found and stopped, no request to end it may be handled.
        let (task, account, run) = {
            let users = self.users.lock().unwrap();
            guard.check()?;
            let Some(user) = users.by_job.get(&id.job) else {
                self.table.remove_job(id.job);
                bail!("Job {} was not started on this node.", id.job);
            };
            let account = user.account.clone();
            let (task, is_new) = self.table.add(id.job, id.task, id.requeue, &info.affinity);
            if !is_new {
                warn!("{id}: the task has started already");
                return Ok(Value::Null);
            }
            let run = (!is_secondary)
                .then(|| Arc::new(Run::new(id, info, account.clone(), self.node.clone(), self.net.clone())));
            task.state.lock().unwrap().run = run.clone();
            (task, account, run)
        };

        let Some(run) = run else {
            info!("{id}: secondary MPI task, no process to start");
            if let Some(options) = docker::Options::from_env(&docker_env) {
                task.state.lock().unwrap().primary = false;
                if let Err(e) = options.start_secondary(id.task, &account).await {
                    error!("{id}: cannot start the MPI container: {e:#}");
                }
                if !self.table.get(id.job, id.task).is_some_and(|t| Arc::ptr_eq(&t, &task)) {
                    // The task was ended while its image was being pulled.
                    docker::stop_secondary(id.task).await;
                }
            }
            return Ok(Value::Null);
        };
        let this = self.clone();
        tokio::spawn(async move {
            let outcome = run.execute(&this.hierarchy).await;
            this.finish(&task, outcome, &callback).await;
        });
        Ok(Value::Null)
    }

    async fn finish(&self, task: &Arc<Task>, outcome: Outcome, callback: &str) {
        let report = {
            let mut state = task.state.lock().unwrap();
            state.run = None;
            // Otherwise the task was ended on request, which has its own exit code and way of reporting.
            let report = !std::mem::replace(&mut state.claimed, true);
            if report {
                state.exited = true;
                state.exit_code = outcome.exit_code;
                state.message = outcome.message;
                state.stats = outcome.stats;
            }
            report
        };
        if report {
            self.report_completion(task, callback).await;
        }
        self.table.remove(task);
    }

    async fn report_completion(&self, task: &Task, callback: &str) {
        let id = task.id();
        let body = self.table.completion_json(task);
        let result = async {
            let configured = self.config.str("TaskCompletionUri");
            let uri = if configured.is_empty() { callback } else { &configured };
            let uri = self.net.resolve(uri, "DefaultServiceName").await?;
            expect_ok(self.net.post(&uri, &body)?.send().await?)?;
            info!("{id}: reported completion to {uri}");
            anyhow::Ok(())
        };
        if let Err(e) = result.await {
            error!("{id}: cannot report completion: {e:#}");
            self.table.request_resync();
            self.net.invalidate();
        }
    }

    pub async fn end_job(self: &Arc<Self>, body: Value) -> Result<Value> {
        let job = int(&body, "JobId")?;
        info!("Job {job}: ending");
        tokio::spawn(async move {
            let id = TaskId { job, task: 0, requeue: 0 };
            if let Err(e) = filter::run("OnJobEnd.sh", id, body).await {
                error!("Job {job}: {e:#}");
            }
        });

        let (user, tasks) = {
            let mut users = self.users.lock().unwrap();
            let starting = users.starting.iter().filter(|s| s.id.job == job);
            starting.for_each(|s| s.job_ended.store(true, Ordering::SeqCst));
            (users.by_job.remove(&job), self.table.remove_job(job))
        };
        let mut response = Value::Null;
        if let Some(tasks) = tasks {
            for task in tasks.values() {
                self.stop(task, true, END_JOB_EXIT_CODE).await;
            }
            response = job_json(job, &tasks);
        } else {
            warn!("Job {job}: already finished");
        }
        self.release(job, user).await;
        Ok(response)
    }

    /// Removes the SSH keys of a user when their last job on this node has ended.
    async fn release(&self, job: i32, user: Option<JobUser>) {
        let Some(user) = user else { return };
        let name = &user.account.name;
        let lock = self.users.lock().unwrap().account_lock(name);
        let _keys = lock.lock().await;
        {
            let mut users = self.users.lock().unwrap();
            let jobs = &mut users.accounts.entry(name.clone()).or_default().jobs;
            jobs.remove(&job);
            let heirs: Vec<i32> = jobs.iter().copied().collect();
            // The last job of this user removes the keys, whichever job created them.
            for heir in heirs {
                if let Some(heir) = users.by_job.get_mut(&heir) {
                    return heir.keys.adopt(user.keys);
                }
            }
        }
        user.account.remove_ssh_keys(&user.keys).await;
    }

    pub async fn end_task(self: &Arc<Self>, body: Value, callback: String) -> Result<Value> {
        let (job, task) = (int(&body, "JobId")?, int(&body, "TaskId")?);
        let grace = int(&body, "TaskCancelGracePeriod")?.max(0) as u64;
        let found = {
            let users = self.users.lock().unwrap();
            let starting = users.starting.iter().filter(|s| s.id.job == job && s.id.task == task);
            starting.for_each(|s| s.task_ended.store(true, Ordering::SeqCst));
            self.table.get(job, task)
        };
        let Some(task) = found else {
            warn!("Job {job}, Task {task}: already finished");
            return Ok(Value::Null);
        };
        info!("{}: ending, grace period {grace}s", task.id());
        if self.stop(&task, grace == 0, END_TASK_EXIT_CODE).await.gone {
            self.table.remove(&task);
        } else {
            let (this, task) = (self.clone(), task.clone());
            tokio::spawn(async move {
                sleep(Duration::from_secs(grace)).await;
                info!("{}: grace period elapsed", task.id());
                let stopped = this.stop(&task, true, END_TASK_EXIT_CODE).await;
                // Without a grace period, the result was claimed before but could not be reported yet.
                let report = stopped.claimed || grace == 0;
                // Even if a process is stuck in the kernel, as the scheduler would wait forever.
                task.state.lock().unwrap().exited = true;
                this.table.remove(&task);
                if report {
                    this.report_completion(&task, &callback).await;
                }
            });
        }
        Ok(task.to_json())
    }

    /// Stops a task and records what remains of it.
    async fn stop(&self, task: &Arc<Task>, forced: bool, exit_code: i32) -> Stopped {
        let (run, primary, mut claimed) = {
            let mut state = task.state.lock().unwrap();
            // Claimed before killing anything, or the task would report being killed as its own result.
            let claimed = forced && !std::mem::replace(&mut state.claimed, true);
            (state.run.clone(), state.primary, claimed)
        };
        if !primary {
            docker::stop_secondary(task.task_id).await;
        }
        let stats = match &run {
            Some(run) => Some(run.terminate(forced).await),
            None => None,
        };
        let gone = stats.as_ref().is_none_or(|s| s.pids.is_empty());
        let mut state = task.state.lock().unwrap();
        if !forced && gone && !state.claimed {
            state.claimed = true;
            claimed = true;
        }
        if claimed || !state.claimed {
            state.exit_code = exit_code;
            state.exited = gone;
            if let Some(stats) = stats {
                state.stats = stats;
            }
        }
        Stopped { gone, claimed }
    }

    pub async fn ping(self: &Arc<Self>, callback: String) -> Result<Value> {
        if !callback.is_empty() && self.config.str("HeartbeatUri") != callback {
            self.config.set("HeartbeatUri", &callback)?;
            self.restart_heartbeat();
        }
        Ok(Value::Null)
    }

    pub async fn metric(self: &Arc<Self>, callback: String) -> Result<Value> {
        if self.config.str("MetricUri") != callback {
            self.config.set("MetricUri", &callback)?;
            info!("Reporting metrics to {callback}");
            self.restart_metric();
        }
        Ok(Value::Null)
    }

    pub async fn metric_config(self: &Arc<Self>, body: Value, callback: String) -> Result<Value> {
        self.metric(callback).await?;
        self.monitor.configure(&body);
        Ok(Value::Null)
    }

    pub async fn peek_task_output(&self, body: Value) -> Result<Value> {
        let task = self.table.get(int(&body, "JobId")?, int(&body, "TaskId")?);
        Ok(match task.and_then(|t| t.run()) {
            Some(run) => run.peek().await.into(),
            None => "".into(),
        })
    }

    fn restart_heartbeat(self: &Arc<Self>) {
        let new = tokio::spawn(self.clone().heartbeat_loop());
        if let Some(old) = self.loops.lock().unwrap().heartbeat.replace(new) {
            old.abort();
        }
    }

    fn restart_metric(self: &Arc<Self>) {
        let uri = self.config.str("MetricUri");
        let new = (!uri.is_empty()).then(|| tokio::spawn(self.monitor.clone().report_loop(uri)));
        let old = std::mem::replace(&mut self.loops.lock().unwrap().metric, new);
        if let Some(old) = old {
            old.abort();
        }
    }

    async fn heartbeat_loop(self: Arc<Self>) {
        let mut pace = Pace::new(HEARTBEAT_SECONDS, 2);
        loop {
            for task in self.table.all() {
                if let Some(run) = task.run() {
                    let stats = run.stats();
                    task.state.lock().unwrap().stats = stats;
                }
            }
            let (body, resync) = self.table.heartbeat();
            let result = self.report("HeartbeatUri", &body, &mut pace).await;
            if result.is_err() && resync {
                self.table.request_resync();
            }
            sleep(self.next(&mut pace, "heartbeat", result)).await;
        }
    }

    async fn register_loop(self: Arc<Self>) {
        let mut pace = Pace::new(REGISTER_SECONDS, 2);
        sleep(Duration::from_secs(3)).await;
        loop {
            let result = match self.monitor.registration() {
                Some(body) => self.report("RegisterUri", &body, &mut pace).await,
                None => Err(anyhow::anyhow!("no data collected yet")),
            };
            sleep(self.next(&mut pace, "registration", result)).await;
        }
    }

    /// Posts a report. The response is the number of milliseconds until the next one, if positive.
    async fn report(&self, setting: &str, body: &Value, pace: &mut Pace) -> Result<()> {
        let uri = self.net.resolve(&self.config.str(setting), "DefaultServiceName").await?;
        debug!("Reporting to {uri}: {body}");
        let reply = expect_ok(self.net.post(&uri, body)?.send().await?)?.text().await?;
        if let Ok(milliseconds @ 1..) = reply.trim().parse::<i64>() {
            pace.interval = (milliseconds as u64 / 1000).max(1);
        }
        Ok(())
    }

    fn next(&self, pace: &mut Pace, what: &str, result: Result<()>) -> Duration {
        let Err(e) = result else { return pace.succeeded() };
        warn!("The {what} report failed: {e:#}");
        self.net.invalidate();
        let delay = pace.failed();
        if pace.failures > 3 {
            self.table.request_resync();
        }
        delay
    }
}

/// Time between reports: the regular interval, or a growing but never longer delay after failures.
pub struct Pace {
    pub interval: u64,
    factor: u64,
    failures: u32,
}

impl Pace {
    pub fn new(interval: u64, factor: u64) -> Self {
        Self { interval, factor, failures: 0 }
    }

    pub fn succeeded(&mut self) -> Duration {
        self.failures = 0;
        Duration::from_secs(self.interval)
    }

    pub fn failed(&mut self) -> Duration {
        self.failures = self.failures.saturating_add(1);
        let delay = self.factor.saturating_pow(self.failures).saturating_mul(2);
        Duration::from_secs(delay.min(self.interval))
    }
}

fn int(body: &Value, name: &str) -> Result<i32> {
    let value = body.get(name).and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok());
    value.with_context(|| format!("{name} is missing or not a number"))
}

fn text(body: &Value, name: &str) -> String {
    body.get(name).and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn task_id(body: &Value) -> Result<TaskId> {
    let (ids, info) = (&body["m_Item1"], &body["m_Item2"]);
    Ok(TaskId { job: int(ids, "JobId")?, task: int(ids, "TaskId")?, requeue: int(info, "taskRequeueCount")? })
}

fn start_info(body: &Value) -> Result<StartInfo> {
    let info = &body["m_Item2"];
    // The scheduler serializes masks as signed numbers.
    let mask = |v: &Value| v.as_u64().or_else(|| v.as_i64().map(|i| i as u64)).context("invalid affinity");
    let affinity = info["affinity"].as_array().into_iter().flatten().map(mask).collect::<Result<_>>()?;
    let env = info["environmentVariables"].as_object().into_iter().flatten();
    let env: BTreeMap<String, String> =
        env.map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned())).collect();
    Ok(StartInfo {
        command_line: text(info, "commandLine"),
        stdin: text(info, "stdin"),
        stdout: text(info, "stdout"),
        stderr: text(info, "stderr"),
        work_dir: text(info, "workingDirectory"),
        affinity,
        env,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_start_requests() {
        let body = json!({
            "m_Item1": { "JobId": 1, "ResIds": [5], "TaskId": 2 },
            "m_Item2": {
                "affinity": [-1, 1], "commandLine": "hostname", "stdin": null, "taskRequeueCount": 3,
                "environmentVariables": { "A": "b", "N": null },
            },
        });
        assert_eq!(task_id(&body).unwrap().to_string(), "Job 1, Task 2.3");
        let info = start_info(&body).unwrap();
        assert_eq!(info.affinity, [u64::MAX, 1]);
        assert_eq!((info.command_line.as_str(), info.stdin.as_str()), ("hostname", ""));
        assert_eq!((info.env["A"].as_str(), info.env["N"].as_str()), ("b", ""));
        assert!(task_id(&json!({ "m_Item1": { "JobId": 1 } })).is_err());
    }

    #[test]
    fn backs_off_up_to_the_interval() {
        let mut pace = Pace::new(30, 2);
        let delays: Vec<u64> = (0..5).map(|_| pace.failed().as_secs()).collect();
        assert_eq!(delays, [4, 8, 16, 30, 30]);
        assert_eq!(pace.succeeded().as_secs(), 30);
        assert_eq!(pace.failed().as_secs(), 4);
        assert_eq!(Pace::new(1, 1).failed().as_secs(), 1);
    }
}
