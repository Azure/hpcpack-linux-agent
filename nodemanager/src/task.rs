//! The life of a task, from its preparation to its end.
//!
//! `Task::run` is the only one that controls the task. Everyone else either looks at it or sends it a request to stop.

use std::future::pending;
use std::os::unix::process::ExitStatusExt;
use std::panic::AssertUnwindSafe;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::FutureExt;
use futures_util::future::join_all;
use log::{debug, error, info, warn};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, sleep_until, timeout};

use crate::account::Account;
use crate::cgroup::Stats;
use crate::command::run;
use crate::docker;
use crate::launch::{TaskFolder, core_list, job_variables, mpi_nodes};
use crate::node::Node;
use crate::output::{self, is_http};
use crate::protocol::{StartInfo, TaskId};
use crate::sandbox::{MOMENT, Sandbox};

const FAILED: i32 = 254;
const NO_TRUST: i32 = 203;
const MESSAGE_BYTES: u32 = 1500;
const PEEK_BYTES: u32 = 5000;
const READ_LIMIT: Duration = Duration::from_secs(10);

pub struct Task {
    id: TaskId,
    /// Differs from `id` if the scheduler has tried to start the task again while it runs.
    requeue_count: AtomicI32,
    info: StartInfo,
    account: Account,
    sandbox: Sandbox,
    folder: OnceLock<TaskFolder>,
    status: Mutex<Status>,
    requests: mpsc::UnboundedSender<StopRequest>,
}

#[derive(Default)]
struct Status {
    exit_code: i32,
    message: String,
    /// What the task has used in total, once it has ended
    ended: Option<Stats>,
}

pub struct StopRequest {
    pub exit_code: i32,
    /// How long the task may take to end by itself. If this is zero, it is killed.
    pub grace: Duration,
    /// Where to report the end of the task if it comes too late for the answer
    pub callback: Option<String>,
    answer: Option<oneshot::Sender<Value>>,
}

pub type StopRequests = mpsc::UnboundedReceiver<StopRequest>;

pub struct Outcome {
    pub exit_code: i32,
    pub message: String,
}

pub enum End {
    /// The task has ended by itself, or it could not be started. This may have been what `request` asked for.
    Finished { outcome: Outcome, request: Option<StopRequest> },
    /// The task was stopped, although some of its processes may be stuck if it is not `gone`.
    Stopped { request: StopRequest, gone: bool },
}

impl StopRequest {
    pub fn is_awaited(&self) -> bool {
        self.answer.is_some()
    }

    pub fn answer(&mut self, report: Value) {
        if let Some(answer) = self.answer.take() {
            let _ = answer.send(report);
        }
    }
}

impl Task {
    pub fn new(id: TaskId, info: StartInfo, account: Account) -> (Arc<Self>, StopRequests) {
        let (sender, requests) = mpsc::unbounded_channel();
        let task = Self {
            id,
            requeue_count: AtomicI32::new(id.requeue),
            info,
            account,
            sandbox: Sandbox::default(),
            folder: OnceLock::new(),
            status: Mutex::default(),
            requests: sender,
        };
        (Arc::new(task), requests)
    }

    pub fn id(&self) -> TaskId {
        self.id
    }

    pub fn affinity(&self) -> &[u64] {
        &self.info.affinity
    }

    pub fn raise_requeue_count(&self, count: i32) {
        self.requeue_count.fetch_max(count, Ordering::Relaxed);
    }

    /// A task without a command line only prepares this node for the ranks of an MPI task on another node.
    pub fn is_secondary(&self) -> bool {
        self.info.command_line.is_empty()
    }

    /// Whether this is a secondary task in a container, which is what the scheduler means by that.
    fn is_secondary_container(&self) -> bool {
        self.is_secondary() && docker::Options::from_info(&self.info).is_some()
    }

    pub fn has_ended(&self) -> bool {
        self.status.lock().ended.is_some()
    }

    /// The state of the task as the scheduler expects it.
    pub fn report(&self) -> Value {
        let status = self.status.lock();
        let stats = status.ended.clone().unwrap_or_else(|| self.sandbox.stats());
        let pids: Vec<String> = stats.pids.iter().map(ToString::to_string).collect();
        json!({
            "TaskId": self.id.task,
            "TaskRequeueCount": self.requeue_count.load(Ordering::Relaxed),
            "ExitCode": status.exit_code,
            "Exited": status.ended.is_some(),
            "KernelProcessorTime": stats.kernel_ms,
            "UserProcessorTime": stats.user_ms,
            "WorkingSet": stats.working_set_kb,
            "NumberOfProcesses": pids.len(),
            "PrimaryTask": !self.is_secondary_container(),
            "Message": status.message,
            "ProcessIds": pids.join(","),
        })
    }

    pub fn set_exit_code(&self, exit_code: i32) {
        self.status.lock().exit_code = exit_code;
    }

    /// From now on, the report is final. It lists no processes, as the scheduler would go on waiting for them.
    pub fn set_ended(&self, outcome: Outcome) {
        let stats = Stats { pids: Vec::new(), ..self.sandbox.stats() };
        *self.status.lock() = Status { exit_code: outcome.exit_code, message: outcome.message, ended: Some(stats) };
    }

    /// Asks the task to stop, and returns its report a moment later, whether it has ended by then or not.
    pub async fn stop(&self, exit_code: i32, grace: Duration, callback: Option<String>) -> Value {
        let (sender, answer) = oneshot::channel();
        // If nobody takes the request, the task has just ended by itself.
        let _ = self.requests.send(StopRequest { exit_code, grace, callback, answer: Some(sender) });
        answer.await.unwrap_or_else(|_| self.report())
    }

    /// Runs the task until it ends or is stopped. What it leaves behind is still there afterwards.
    pub async fn run(&self, node: &Arc<Node>, requests: &mut StopRequests, ready: oneshot::Sender<()>) -> End {
        let request = match self.run_until_killed(node, requests, ready).await {
            Ok(end) => return end,
            Err(request) => request,
        };
        // Only now is it certain that no process will be started any more.
        End::Stopped { request, gone: self.kill().await }
    }

    /// Returns the request to kill the task if there was one. Nothing goes on after that, as `work` has been dropped.
    async fn run_until_killed(
        &self,
        node: &Arc<Node>,
        requests: &mut StopRequests,
        ready: oneshot::Sender<()>,
    ) -> Result<End, StopRequest> {
        let work = AssertUnwindSafe(self.work(node, ready)).catch_unwind();
        tokio::pin!(work);
        let mut last_resort: Option<(Instant, StopRequest)> = None;
        loop {
            let mut request = tokio::select! {
                biased;
                result = &mut work => return Ok(End::Finished { outcome: self.outcome(result), request: None }),
                Some(request) = requests.recv() => request,
                request = when_due(&mut last_resort) => {
                    info!("{}: grace period elapsed", self.id);
                    request
                }
            };
            // There is nothing to interrupt before the job has started.
            if request.grace.is_zero() || !self.sandbox.has_started() {
                self.sandbox.kill().await;
                return Err(request);
            }
            self.sandbox.interrupt().await;
            if let Ok(result) = timeout(MOMENT, &mut work).await {
                return Ok(End::Finished { outcome: self.outcome(result), request: Some(request) });
            }
            self.set_exit_code(request.exit_code);
            request.answer(self.report());
            let due = Instant::now() + request.grace;
            if last_resort.as_ref().is_none_or(|(earlier, _)| due < *earlier) {
                last_resort = Some((due, StopRequest { grace: Duration::ZERO, ..request }));
            }
        }
    }

    fn outcome(&self, result: std::thread::Result<Result<Outcome>>) -> Outcome {
        result.unwrap_or_else(|_| Err(anyhow!("internal error"))).unwrap_or_else(|e| {
            error!("{}: {e:#}", self.id);
            Outcome { exit_code: FAILED, message: format!("Task {}: {e:#}\n", self.id.task) }
        })
    }

    /// Returns whether all processes were gone within a moment.
    async fn kill(&self) -> bool {
        self.sandbox.kill().await;
        timeout(MOMENT, self.sandbox.emptied()).await.is_ok()
    }

    pub async fn clean_up(&self, remove_folder: bool) {
        self.sandbox.remove().await;
        if let Some(folder) = self.folder.get().filter(|_| remove_folder) {
            let path = folder.path.clone();
            // Does not follow symbolic links, including ones swapped in while it runs.
            let removal = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(path));
            if let Ok(Err(e)) = removal.await {
                warn!("{}: cannot remove {}: {e}", self.id, folder.path.display());
            }
        }
    }

    /// Can be dropped at any time, which kills the programs it waits for.
    async fn work(&self, node: &Arc<Node>, ready: oneshot::Sender<()>) -> Result<Outcome> {
        let docker = docker::Options::from_info(&self.info);
        if self.is_secondary() {
            info!("{}: secondary MPI task, no process to start", self.id);
            if let Some(docker) = docker {
                let container = docker.secondary_container(self.id.task, &self.account);
                self.sandbox.set_container(container.clone());
                if let Err(e) = docker.start_secondary(&container).await {
                    error!("{}: cannot start the MPI container: {e:#}", self.id);
                    // Not at the end of the task, as the SSH server of the host may be stopped until then.
                    container.remove().await;
                }
            }
            let _ = ready.send(());
            return pending().await;
        }

        let name = format!("Task_{}_{}", self.id.task, self.id.requeue);
        let cpus = core_list(&self.info.affinity, crate::monitor::core_count());
        let folder = TaskFolder::create(self.id, &self.info)?;
        let folder = self.folder.get_or_init(|| folder);
        let command = if let Some(docker) = &docker {
            let container = docker.task_container(&name, &self.account);
            self.sandbox.set_container(container.clone());
            docker.start_task(&container, &cpus, &folder.path).await?;
            self.sandbox.set_cgroup(match container.first_pid().await {
                Some(pid) => node.hierarchy.of_process(pid),
                None => None,
            });
            let mut c = container.exec(&["-e", &format!("CCP_MPI_HOSTFILE={}", folder.mpi_host_file().display())]);
            c.arg("/bin/bash").arg(folder.script());
            c
        } else {
            folder.hand_over(&self.info, &self.account)?;
            if !self.info.flag("CCP_DISABLE_CGROUP")
                && let Some(cgroup) = node.hierarchy.group(&name)
            {
                self.sandbox.set_cgroup(Some(cgroup.clone()));
                node.hierarchy.set_up(&cgroup, &cpus).await?;
            }
            folder.launch_command(&self.info, &self.account, self.sandbox.cgroup().as_ref())
        };
        if !self.wait_for_trust().await {
            return Ok(Outcome { exit_code: NO_TRUST, message: "Mutual trust failure.\n".to_owned() });
        }
        self.run_process(node, folder, command, docker.is_none()).await
    }

    async fn run_process(
        &self,
        node: &Arc<Node>,
        folder: &TaskFolder,
        mut command: Command,
        is_gated: bool,
    ) -> Result<Outcome> {
        let is_streamed = is_http(&self.info.stdout);
        command.stdin(Stdio::piped()).stderr(Stdio::piped());
        command.stdout(if is_streamed { Stdio::piped() } else { Stdio::null() });
        let mut child = command.spawn().context("cannot start the task")?;
        let pid = child.id().context("the task has no process ID")? as i32;
        self.sandbox.set_root(Some(pid));
        debug!("{}: started process {pid}", self.id);

        // These end when all processes have ended, and finish even if this does not.
        let launcher_output = child.stderr.take().map(|pipe| tokio::spawn(output::collect(pipe)));
        let stream = child.stdout.take().map(|pipe| {
            let (node, uri, id) = (node.clone(), self.info.stdout.clone(), self.id);
            tokio::spawn(async move { output::stream(&node, &uri, id, pipe).await })
        });
        let gate = child.stdin.take().filter(|_| is_gated);
        if let Some(mut gate) = gate {
            let cgroup = self.sandbox.cgroup();
            tokio::select! {
                // `sudo` or `su` has failed.
                _ = child.wait() => {}
                () = folder.wait_at_gate(pid, &self.account, cgroup.as_ref()) => {
                    self.sandbox.set_started();
                    // If this fails, the launcher is gone, and its exit code tells more.
                    let _ = gate.write_all(b"\n").await;
                }
            }
        } else {
            self.sandbox.set_started();
        }
        let status = child.wait().await.context("cannot wait for the task")?;
        let (exit_code, mut message) = self.describe_exit(pid, status);
        if status.code().is_some() && !is_streamed {
            let (stdout, stderr) = self.read_outputs("head", MESSAGE_BYTES, folder).await;
            if let Ok(text) = stdout {
                message += &format!("STDOUT: {text}\n");
            }
            if let Some(Ok(text)) = stderr {
                message += &format!("STDERR: {text}\n");
            }
        }

        // Whatever still runs would keep the pipes open.
        self.sandbox.kill().await;
        self.sandbox.set_root(None);
        if let Some(stream) = stream {
            let _ = stream.await;
        }
        if let Some(output) = launcher_output
            && let Ok(Ok(text)) = timeout(Duration::from_secs(5), output).await
        {
            message += &text;
        }
        Ok(Outcome { exit_code, message })
    }

    fn describe_exit(&self, pid: i32, status: ExitStatus) -> (i32, String) {
        if let Some(code) = status.code() {
            info!("{}: process {pid} exited with code {code}", self.id);
            return (code, String::new());
        }
        let raw = status.into_raw();
        error!("{}: process {pid} ended with wait status {raw}", self.id);
        let mut message = String::new();
        if let Some(signal) = status.signal() {
            message += &format!("Process {pid}: WIFSIGNALED Signal {signal}\n");
        }
        if status.core_dumped() {
            message += &format!("Process {pid}: Core dumped.\n");
        }
        (raw, message + &format!("Process {pid}: wait4 status {raw}\n"))
    }

    /// MPI starts remote ranks over SSH. Keys may still be on their way to the other nodes, so keep trying for a while.
    async fn wait_for_trust(&self) -> bool {
        const TOTAL: Duration = Duration::from_secs(90);
        const SINGLE: Duration = Duration::from_secs(45);
        const OPTIONS: [&str; 5] = [
            "-oGSSAPIAuthentication=no",
            "-oPasswordAuthentication=no",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=no",
            "-oConnectTimeout=45",
        ];
        let nodes = mpi_nodes(&self.info);
        if nodes.len() < 2 {
            return true;
        }
        let deadline = Instant::now() + TOTAL;
        let checks = nodes.into_iter().map(async |node| {
            let target = format!("{}@{node}", self.account.name);
            loop {
                let mut ssh = self.user_command("ssh");
                let o = run(ssh.args(OPTIONS).args([&target, "echo", "1"]), None, SINGLE).await;
                if o.ok() {
                    return true;
                }
                if Instant::now() >= deadline {
                    error!("{}: no SSH trust with {target}: {}", self.id, o.text());
                    return false;
                }
                sleep(Duration::from_secs(1)).await;
            }
        });
        join_all(checks).await.into_iter().all(|trusted| trusted)
    }

    /// Runs a program as the job user, where the task runs.
    fn user_command(&self, program: &str) -> Command {
        match self.sandbox.container() {
            Some(container) => {
                let mut c = container.exec(&[]);
                c.arg(program);
                c
            }
            None => self.account.command(program),
        }
    }

    /// Reads standard output, and standard error if it is separate. At the same time, as Docker needs a while for each.
    async fn read_outputs(
        &self,
        program: &str,
        bytes: u32,
        folder: &TaskFolder,
    ) -> (Result<String>, Option<Result<String>>) {
        let stderr = async {
            let is_separate = folder.stdout != folder.stderr;
            if is_separate { Some(self.read_output(program, bytes, &folder.stderr).await) } else { None }
        };
        tokio::join!(self.read_output(program, bytes, &folder.stdout), stderr)
    }

    /// Reads a task output file as the job user, who may have pointed it at anything.
    async fn read_output(&self, program: &str, bytes: u32, path: &str) -> Result<String> {
        let mut shell = self.user_command("/bin/bash");
        if self.sandbox.container().is_none() {
            shell.envs(job_variables(&self.info));
        }
        // The path is expanded exactly like in the task itself.
        let o = run(shell.arg("-c").arg(format!("{program} -c {bytes} {path}")), None, READ_LIMIT).await;
        if !o.ok() {
            bail!("Reading {path} failed with exitcode {}: {}", o.code, o.text());
        }
        // The user's shell can print more than was asked for.
        let (mut text, bytes) = (o.stdout, bytes as usize);
        if program == "tail" {
            text.drain(..text.floor_char_boundary(text.len().saturating_sub(bytes)));
        } else {
            text.truncate(text.floor_char_boundary(bytes));
        }
        Ok(text)
    }

    /// The end of what the task has printed so far
    pub async fn peek(&self) -> String {
        let Some(folder) = self.folder.get().filter(|_| self.sandbox.has_started()) else { return String::new() };
        let text = |output: Result<String>| output.unwrap_or_else(|e| e.to_string());
        let (stdout, stderr) = self.read_outputs("tail", PEEK_BYTES, folder).await;
        match stderr {
            Some(stderr) => format!("STDOUT:\n{}\nSTDERR:\n{}", text(stdout), text(stderr)),
            None => text(stdout),
        }
    }
}

async fn when_due(request: &mut Option<(Instant, StopRequest)>) -> StopRequest {
    if let Some((due, _)) = request {
        sleep_until(*due).await;
    }
    match request.take() {
        Some((_, request)) => request,
        None => pending().await,
    }
}
