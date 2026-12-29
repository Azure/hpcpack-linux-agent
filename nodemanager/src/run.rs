//! One execution of a task: prepare, run as the job user, collect the result, clean up.
//!
//! The job user owns the task folder and can change anything in it at any time. After handing the folder over, root
//! neither reads nor executes anything from it, and everything needed to control the task stays in this struct.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use log::{debug, error, info, warn};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::time::{Instant, sleep, timeout};

use crate::account::Account;
use crate::cgroup::{Cgroup, Hierarchy, Stats, descendants};
use crate::command::{DEFAULT_PATH, root, run};
use crate::docker::{self, Container, mpi_nodes};
use crate::net::Net;

pub const DEFAULT_EXIT_CODE: i32 = 254;
const TRUST_EXIT_CODE: i32 = 203;
const MESSAGE_BYTES: u32 = 1500;
const PEEK_BYTES: u32 = 5000;
const WRAPPER_OUTPUT_LIMIT: usize = 64 * 1024;
const READ_LIMIT: Duration = Duration::from_secs(10);

/// Set by `sudo -H` or `su` for the job user; the scheduler's values describe the submitting user.
const ACCOUNT_VARIABLES: [&str; 4] = ["HOME", "USER", "LOGNAME", "SHELL"];

#[derive(Clone, Copy)]
pub struct TaskId {
    pub job: i32,
    pub task: i32,
    pub requeue: i32,
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Job {}, Task {}.{}", self.job, self.task, self.requeue)
    }
}

#[derive(Default)]
pub struct StartInfo {
    pub command_line: String,
    pub stdin: String,
    pub stdout: String,
    pub stderr: String,
    pub work_dir: String,
    pub affinity: Vec<u64>,
    pub env: BTreeMap<String, String>,
}

pub struct Outcome {
    pub exit_code: i32,
    pub message: String,
    pub stats: Stats,
}

#[derive(Default)]
struct Live {
    cgroup: Option<Cgroup>,
    container: Option<Container>,
    pid: Option<i32>,
    usage: Stats,
    stdout: String,
    stderr: String,
}

pub struct Run {
    id: TaskId,
    info: StartInfo,
    account: Account,
    node: String,
    net: Arc<Net>,
    live: Mutex<Live>,
    cancelled: AtomicBool,
}

impl Run {
    pub fn new(id: TaskId, info: StartInfo, account: Account, node: String, net: Arc<Net>) -> Self {
        Self { id, info, account, node, net, live: Mutex::default(), cancelled: AtomicBool::new(false) }
    }

    fn name(&self) -> String {
        format!("Task_{}_{}", self.id.task, self.id.requeue)
    }

    fn streaming(&self) -> bool {
        is_http(&self.info.stdout)
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub async fn execute(&self, hierarchy: &Hierarchy) -> Outcome {
        let id = self.id;
        let mut message = String::new();
        let mut folder = None;
        let result = self.attempt(hierarchy, &mut folder, &mut message).await;
        let exit_code = result.unwrap_or_else(|e| {
            error!("{id}: {e:#}");
            message.push_str(&format!("Task {}: {e:#}\n", id.task));
            DEFAULT_EXIT_CODE
        });

        self.kill().await;
        let stats = self.settle().await;
        let (cgroup, container) = {
            let mut live = self.live.lock().unwrap();
            live.pid = None;
            (live.cgroup.take(), live.container.take())
        };
        match (container, cgroup) {
            (Some(container), _) => container.remove().await,
            (None, Some(cgroup)) => cgroup.remove().await,
            _ => {}
        }
        // The folder of a failed task is kept for troubleshooting.
        if let Some(folder) = folder.filter(|_| exit_code == 0) {
            // Does not follow symbolic links, including ones swapped in while it runs.
            let removal = tokio::task::spawn_blocking(move || {
                fs::remove_dir_all(&folder).with_context(|| format!("cannot remove {}", folder.display()))
            });
            if let Ok(Err(e)) = removal.await {
                warn!("{id}: {e:#}");
            }
        }
        Outcome { exit_code, message, stats }
    }

    async fn attempt(&self, hierarchy: &Hierarchy, folder: &mut Option<PathBuf>, message: &mut String) -> Result<i32> {
        let id = self.id;
        let docker = docker::Options::from_env(&self.info.env);
        let dir = nix::unistd::mkdtemp(format!("/tmp/nodemanager_task_{}_{}.XXXXXX", id.task, id.requeue).as_str())
            .context("cannot create the task folder")?;
        let dir = &*folder.insert(dir);

        let work_dir = if self.info.work_dir.is_empty() { "~" } else { &self.info.work_dir };
        let stdout = output_path(&self.info.stdout, "stdout.txt", work_dir, dir);
        let stderr = output_path(&self.info.stderr, "stderr.txt", work_dir, dir);
        let redirect = if self.streaming() {
            "2>&1".to_owned()
        } else if stdout == stderr {
            format!(">{stdout} 2>&1")
        } else {
            format!(">{stdout} 2>{stderr}")
        };
        let input = if self.info.stdin.is_empty() { String::new() } else { format!(" <{}", self.info.stdin) };
        {
            let mut live = self.live.lock().unwrap();
            (live.stdout, live.stderr) = (stdout, stderr);
        }

        let host_file = dir.join("mpi_hostfile");
        let (command, script) = (dir.join("cmd.sh"), dir.join("run_dir_in_out.sh"));
        let launch = dir.join("launch.sh");
        create_file(&host_file, &mpi_host_file(&self.info.env))?;
        create_file(&command, &format!("#!/bin/bash\n\n{}\n", self.info.command_line))?;
        create_file(
            &script,
            &format!("#!/bin/bash\n\ncd {work_dir} || exit $?\n\n/bin/bash {} {redirect}{input}\n", command.display()),
        )?;
        let cpus = affinity_list(&self.info.affinity, crate::monitor::core_count());

        let mut child = if let Some(docker) = &docker {
            let container = docker.start_task(&self.name(), &cpus, dir, &self.account).await?;
            let group = match container.first_pid().await {
                Some(pid) => hierarchy.of_process(pid),
                None => None,
            };
            let mut command = container.exec(Some(&container.user));
            command.arg("-e").arg(format!("CCP_MPI_HOSTFILE={}", host_file.display()));
            command.args([&container.id, "/bin/bash"]).arg(&script);
            {
                let mut live = self.live.lock().unwrap();
                (live.container, live.cgroup) = (Some(container), group);
            }
            command
        } else {
            create_file(&launch, &self.launch_script(&host_file, &script))?;
            for file in [&host_file, &command, &script, &launch, dir] {
                self.account.own(file).with_context(|| format!("cannot change the owner of {}", file.display()))?;
            }
            if self.info.env.get("CCP_DISABLE_CGROUP").is_none_or(|v| v != "1") {
                let group = hierarchy.create(&self.name(), &cpus).await?;
                self.live.lock().unwrap().cgroup = group;
            }
            self.switch_user(&launch)
        };

        if !self.wait_for_trust().await {
            message.push_str("Mutual trust failure.\n");
            return Ok(TRUST_EXIT_CODE);
        }
        if self.cancelled() {
            bail!("the task was cancelled before it started");
        }

        child.stdin(Stdio::piped()).stderr(Stdio::piped());
        child.stdout(if self.streaming() { Stdio::piped() } else { Stdio::null() });
        let mut child = child.spawn().context("cannot start the task")?;
        let pid = child.id().context("the task has no process ID")? as i32;
        self.live.lock().unwrap().pid = Some(pid);
        debug!("{id}: started process {pid}");
        if self.cancelled() {
            self.kill().await;
        }

        let stdin = child.stdin.take();
        let wrapper_output = tokio::spawn(read_text(child.stderr.take()));
        let stream = child.stdout.take().map(|out| {
            tokio::spawn(stream_output(self.net.clone(), self.info.stdout.clone(), self.node.clone(), id, out))
        });
        let status = {
            let wait = child.wait();
            tokio::pin!(wait);
            tokio::select! {
                biased;
                status = &mut wait => status,
                () = self.open_gate(pid, &launch, stdin), if docker.is_none() => wait.await,
            }
        }
        .context("cannot wait for the task")?;

        let exit_code = describe_exit(id, pid, status, message);
        if status.code().is_some() && !self.streaming() {
            let (stdout, stderr) = self.output_paths();
            if let Ok(text) = self.read_output("head", MESSAGE_BYTES, &stdout).await {
                message.push_str(&format!("STDOUT: {text}\n"));
            }
            if stdout != stderr
                && let Ok(text) = self.read_output("head", MESSAGE_BYTES, &stderr).await
            {
                message.push_str(&format!("STDERR: {text}\n"));
            }
        }

        // Anything still running would keep the pipes open.
        self.kill().await;
        if let Some(stream) = stream {
            let _ = stream.await;
        }
        if let Ok(Ok(text)) = timeout(Duration::from_secs(5), wrapper_output).await {
            message.push_str(&text);
        }
        Ok(exit_code)
    }

    /// Runs `launch` as the job user through PAM, so that limits such as locked memory for RDMA apply.
    ///
    /// The root side of `sudo` and `su` gets a clean environment. `launch` applies the job's environment afterwards.
    fn switch_user(&self, launch: &Path) -> Command {
        let sudo = ["/usr/bin/sudo", "/bin/sudo", "/usr/local/bin/sudo"].iter().find(|p| Path::new(p).exists());
        let use_su = self.info.env.get("CCP_SWITCH_USER").is_some_and(|v| v == "1") || sudo_requires_tty();
        let mut c = match sudo.filter(|_| !use_su) {
            Some(sudo) => {
                let mut c = root(sudo);
                c.args(["-n", "-H", "-u", &self.account.name, "--", "/bin/bash"]).arg(launch);
                c
            }
            None => {
                let mut c = root("su");
                c.args(["-s", "/bin/bash", "-c"]).arg(format!("exec /bin/bash {}", launch.display()));
                c.arg(&self.account.name);
                c
            }
        };
        c.current_dir("/");
        let files = self.live.lock().unwrap().cgroup.as_ref().map(Cgroup::procs_files).unwrap_or_default();
        unsafe {
            c.pre_exec(move || {
                for file in &files {
                    let fd = libc::open(file.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                    if fd < 0 || libc::write(fd, b"0".as_ptr().cast(), 1) != 1 {
                        return Err(io::Error::last_os_error());
                    }
                    libc::close(fd);
                }
                Ok(())
            });
        }
        c
    }

    fn launch_script(&self, host_file: &Path, script: &Path) -> String {
        let mut env = self.info.env.clone();
        env.retain(|k, v| {
            !k.is_empty() && !k.contains(['=', '\0']) && !v.contains('\0') && !ACCOUNT_VARIABLES.contains(&k.as_str())
        });
        env.entry("PATH".to_owned()).or_insert_with(|| DEFAULT_PATH.to_owned());
        env.insert("CCP_MPI_HOSTFILE".to_owned(), host_file.to_string_lossy().into_owned());
        let variables: String = env.iter().map(|(k, v)| quote(&format!("{k}={v}")) + " \\\n").collect();
        format!(
            "#!/bin/bash\nread -r _ || exit\nexec /usr/bin/env -u LC_ALL -- \\\n{variables}/bin/bash {}\n",
            script.display()
        )
    }

    /// `pam_systemd` can move the process that `sudo` or `su` starts into a login session, out of the task's control
    /// group. `launch.sh` waits for a line on its input, which is sent once everything is back in the group. It exits
    /// if the input is closed instead.
    async fn open_gate(&self, pid: i32, launch: &Path, stdin: Option<ChildStdin>) {
        let Some(mut stdin) = stdin else { return };
        let launch = launch.to_string_lossy();
        loop {
            let pids = descendants(pid);
            let ready = pids.iter().any(|p| is_waiting_shell(*p, self.account.uid, &launch));
            if ready || self.cancelled() {
                if let Some(group) = &self.live.lock().unwrap().cgroup {
                    pids.iter().for_each(|p| group.attach(*p));
                }
                // Checked after attaching: a later cancellation finds every process in the group.
                if self.cancelled() {
                    self.kill().await;
                } else {
                    let _ = stdin.write_all(b"\n").await;
                }
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    }

    /// MPI starts remote ranks over SSH. Keys may still be on their way to the other nodes, so keep trying for a while.
    async fn wait_for_trust(&self) -> bool {
        const TOTAL: Duration = Duration::from_secs(90);
        const SINGLE: Duration = Duration::from_secs(45);
        let nodes: BTreeSet<&str> = mpi_nodes(&self.info.env).into_iter().collect();
        if nodes.len() < 2 {
            return true;
        }
        let deadline = Instant::now() + TOTAL;
        let checks = nodes.into_iter().map(|node| async move {
            let target = format!("{}@{node}", self.account.name);
            loop {
                let container = self.live.lock().unwrap().container.clone();
                let mut c = match container {
                    Some(container) => {
                        let mut c = container.exec(Some(&container.user));
                        c.args([&container.id, "ssh"]);
                        c
                    }
                    None => self.account.command("ssh"),
                };
                for option in [
                    "GSSAPIAuthentication=no",
                    "PasswordAuthentication=no",
                    "BatchMode=yes",
                    "StrictHostKeyChecking=no",
                    "ConnectTimeout=45",
                ] {
                    c.args(["-o", option]);
                }
                let o = run(c.args([&target, "echo", "1"]), None, SINGLE).await;
                if o.ok() {
                    return true;
                }
                if self.cancelled() || Instant::now() >= deadline {
                    error!("{}: no SSH trust with {target}: {}", self.id, o.text());
                    return false;
                }
                sleep(Duration::from_secs(1)).await;
            }
        });
        let mut trusted = true;
        for ok in join_all(checks).await {
            trusted &= ok;
        }
        trusted
    }

    fn output_paths(&self) -> (String, String) {
        let live = self.live.lock().unwrap();
        (live.stdout.clone(), live.stderr.clone())
    }

    /// Reads a task output file as the job user, who may have pointed it at anything.
    async fn read_output(&self, program: &str, bytes: u32, path: &str) -> Result<String> {
        // Paths may contain `~` or variables, so the user's shell expands them exactly like in the task itself.
        let script = format!("{program} -c {bytes} {path}");
        let container = self.live.lock().unwrap().container.clone();
        let mut c = match container {
            Some(container) => {
                let mut c = container.exec(Some(&container.user));
                c.args([&container.id, "/bin/bash"]);
                c
            }
            None => {
                let mut c = self.account.command("/bin/bash");
                let env = self
                    .info
                    .env
                    .iter()
                    .filter(|(k, v)| !k.is_empty() && !k.contains(['=', '\0']) && !v.contains('\0'));
                c.envs(env.filter(|(k, _)| !ACCOUNT_VARIABLES.contains(&k.as_str())));
                c
            }
        };
        let o = run(c.args(["-c", &script]), None, READ_LIMIT).await;
        if !o.ok() {
            bail!("Reading {path} failed with exitcode {}: {}", o.code, o.text());
        }
        // The user's shell can print more than was asked for.
        let mut text = o.stdout;
        if program == "tail" {
            text.drain(..text.floor_char_boundary(text.len().saturating_sub(bytes as usize)));
        } else {
            text.truncate(text.floor_char_boundary(bytes as usize));
        }
        Ok(text)
    }

    pub async fn peek(&self) -> String {
        let (stdout, stderr) = self.output_paths();
        if stdout.is_empty() {
            return String::new();
        }
        let read =
            async |path: &str| self.read_output("tail", PEEK_BYTES, path).await.unwrap_or_else(|e| e.to_string());
        let out = read(&stdout).await;
        if stdout == stderr { out } else { format!("STDOUT:\n{out}\nSTDERR:\n{}", read(&stderr).await) }
    }

    pub fn stats(&self) -> Stats {
        let (cgroup, container, pid) = {
            let live = self.live.lock().unwrap();
            (live.cgroup.clone(), live.container.is_some(), live.pid)
        };
        let pids = match (&cgroup, pid) {
            (Some(group), _) => {
                if let Some(stats) = group.stats() {
                    self.live.lock().unwrap().usage = stats.clone();
                    return stats;
                }
                Vec::new()
            }
            (None, Some(pid)) if !container => descendants(pid),
            _ => Vec::new(),
        };
        Stats { pids, ..self.live.lock().unwrap().usage.clone() }
    }

    async fn kill(&self) {
        // The group of a container disappears with it, so this is the last chance to see what it used.
        self.stats();
        let (cgroup, pid) = {
            let live = self.live.lock().unwrap();
            (live.cgroup.clone(), live.pid)
        };
        match (cgroup, pid) {
            (Some(group), _) => group.kill().await,
            (None, Some(pid)) => signal_tree(pid, libc::SIGKILL),
            _ => {}
        }
    }
    async fn settle(&self) -> Stats {
        let mut stats = self.stats();
        for _ in 0..10 {
            if stats.pids.is_empty() {
                break;
            }
            sleep(Duration::from_millis(100)).await;
            stats = self.stats();
        }
        stats
    }

    /// Asks the task to stop, or kills it when `forced`, and reports what is left of it a moment later.
    pub async fn terminate(&self, forced: bool) -> Stats {
        self.cancelled.store(true, Ordering::SeqCst);
        if forced {
            self.kill().await;
        } else {
            let (cgroup, pid) = {
                let live = self.live.lock().unwrap();
                (live.cgroup.clone(), live.pid)
            };
            match (cgroup, pid) {
                (Some(group), Some(_)) => group.interrupt().await,
                (None, Some(pid)) => signal_tree(pid, libc::SIGINT),
                _ => {}
            }
        }
        let stats = self.settle().await;
        if !stats.pids.is_empty() {
            warn!("{}: the task did not exit within 1s, process IDs {:?}", self.id, stats.pids);
        }
        stats
    }
}

/// Older distributions configure `sudo` to refuse services.
fn sudo_requires_tty() -> bool {
    let sudoers = fs::read_to_string("/etc/sudoers").unwrap_or_default();
    sudoers.lines().any(|l| l.split_whitespace().eq(["Defaults", "requiretty"]))
}

fn is_http(path: &str) -> bool {
    path.starts_with("http://") || path.starts_with("https://")
}

fn output_path(path: &str, default: &str, work_dir: &str, folder: &Path) -> String {
    if path.is_empty() {
        folder.join(default).to_string_lossy().into_owned()
    } else if path.starts_with('/') || is_http(path) {
        path.to_owned()
    } else {
        format!("{work_dir}/{path}")
    }
}

fn create_file(path: &Path, contents: &str) -> Result<()> {
    let mut options = OpenOptions::new();
    let mut file = options.write(true).create_new(true).mode(0o644).open(path);
    if let Ok(file) = &mut file {
        file.write_all(contents.as_bytes())?;
    }
    file.map(drop).with_context(|| format!("cannot create {}", path.display()))
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn signal_tree(pid: i32, signal: i32) {
    for pid in descendants(pid) {
        unsafe { libc::kill(pid, signal) };
    }
}

fn is_waiting_shell(pid: i32, uid: u32, launch: &str) -> bool {
    let proc = Path::new("/proc").join(pid.to_string());
    let read = |file: &str| fs::read_to_string(proc.join(file)).unwrap_or_default();
    // `sudo` and `su` have the script in their command line too, hence the check for bash itself.
    let status = read("status");
    let owner = status.lines().find_map(|l| l.strip_prefix("Uid:")?.split_whitespace().next()?.parse::<u32>().ok());
    owner == Some(uid) && read("comm").trim() == "bash" && read("cmdline").split('\0').any(|arg| arg == launch)
}

fn describe_exit(id: TaskId, pid: i32, status: ExitStatus, message: &mut String) -> i32 {
    if let Some(code) = status.code() {
        info!("{id}: process {pid} exited with code {code}");
        return code;
    }
    let raw = status.into_raw();
    if let Some(signal) = status.signal() {
        message.push_str(&format!("Process {pid}: WIFSIGNALED Signal {signal}\n"));
    }
    if status.core_dumped() {
        message.push_str(&format!("Process {pid}: Core dumped.\n"));
    }
    message.push_str(&format!("Process {pid}: wait4 status {raw}\n"));
    error!("{id}: process {pid} ended with wait status {raw}");
    raw
}

async fn read_text(pipe: Option<impl AsyncRead + Unpin>) -> String {
    let mut text = Vec::new();
    if let Some(mut pipe) = pipe {
        let mut buffer = [0; 4096];
        while let Ok(n @ 1..) = pipe.read(&mut buffer).await {
            let room = WRAPPER_OUTPUT_LIMIT - text.len();
            text.extend_from_slice(&buffer[..n.min(room)]);
        }
    }
    String::from_utf8_lossy(&text).into_owned()
}

/// Sends output to the address `clusrun` listens on, in numbered pieces followed by an end marker.
async fn stream_output(net: Arc<Net>, uri: String, node: String, id: TaskId, mut pipe: impl AsyncRead + Unpin) {
    let mut order = 0;
    let mut pending = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let n = pipe.read(&mut buffer).await.unwrap_or(0);
        pending.extend_from_slice(&buffer[..n]);
        let text = take_text(&mut pending, n == 0);
        for (content, eof) in [(text, false), (String::new(), n == 0)] {
            if content.is_empty() && !eof {
                continue;
            }
            let body = json!({ "NodeName": node, "Order": order, "Content": content, "Eof": eof });
            order += 1;
            match net.post_anonymous(&uri, &body).send().await {
                Ok(r) => debug!("{id}: sent output to {uri}, response code {}", r.status()),
                Err(e) => error!("{id}: cannot send output to {uri}: {e}"),
            }
        }
        if n == 0 {
            return;
        }
    }
}

/// Takes the decodable part of `bytes`, leaving a character that is split across reads for the next call.
fn take_text(bytes: &mut Vec<u8>, last: bool) -> String {
    let split = match std::str::from_utf8(bytes) {
        Err(e) if !last && e.error_len().is_none() => e.valid_up_to(),
        _ => bytes.len(),
    };
    let rest = bytes.split_off(split);
    String::from_utf8_lossy(&std::mem::replace(bytes, rest)).into_owned()
}

/// Turns the scheduler's core masks into a list such as `0,2,3`. Without a mask, a task may use every core.
fn affinity_list(masks: &[u64], cores: usize) -> String {
    let cores = cores.max(1);
    let mut list = BTreeSet::new();
    for (i, mask) in masks.iter().enumerate() {
        list.extend((0..64).filter(|bit| mask >> bit & 1 == 1).map(|bit| (i * 64 + bit) % cores));
    }
    if list.is_empty() {
        return format!("0-{}", cores - 1);
    }
    list.iter().map(ToString::to_string).collect::<Vec<_>>().join(",")
}

/// Host file for the MPI library selected by `CCP_MPI_HOSTFILE_FORMAT`.
fn mpi_host_file(env: &BTreeMap<String, String>) -> String {
    let get = |name: &str| env.get(name).map(String::as_str).unwrap_or_default();
    let separator = match get("CCP_MPI_HOSTFILE_FORMAT") {
        "1" => Some(":"),
        "2" => Some(" slots="),
        "3" => Some(" "),
        _ => None,
    };
    let fields: Vec<&str> = get("CCP_NODES_CORES").split_whitespace().skip(1).collect();
    let line = |pair: &[&str]| match (separator, pair) {
        (Some(s), [node, cores]) => format!("{node}{s}{cores}\n"),
        _ => format!("{}\n", pair[0]),
    };
    fields.chunks(2).map(line).collect()
}

async fn join_all<F: Future>(futures: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut pending: Vec<_> = futures.into_iter().map(|f| (Box::pin(f), None)).collect();
    std::future::poll_fn(|cx| {
        for (future, output) in &mut pending {
            if output.is_none()
                && let std::task::Poll::Ready(value) = future.as_mut().poll(cx)
            {
                *output = Some(value);
            }
        }
        if pending.iter().all(|(_, o)| o.is_some()) { std::task::Poll::Ready(()) } else { std::task::Poll::Pending }
    })
    .await;
    pending.into_iter().filter_map(|(_, o)| o).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_affinity_masks() {
        assert_eq!(affinity_list(&[], 8), "0-7");
        assert_eq!(affinity_list(&[0], 8), "0-7");
        assert_eq!(affinity_list(&[0b1101], 8), "0,2,3");
        assert_eq!(affinity_list(&[1 << 63, 1], 128), "63,64");
        assert_eq!(affinity_list(&[1 << 9], 8), "1");
    }

    #[test]
    fn writes_mpi_host_files() {
        let file = |format: &str| {
            mpi_host_file(&BTreeMap::from([
                ("CCP_NODES_CORES".to_owned(), "2 n1 4 n2 8".to_owned()),
                ("CCP_MPI_HOSTFILE_FORMAT".to_owned(), format.to_owned()),
            ]))
        };
        assert_eq!(file(""), "n1\nn2\n");
        assert_eq!(file("1"), "n1:4\nn2:8\n");
        assert_eq!(file("2"), "n1 slots=4\nn2 slots=8\n");
        assert_eq!(file("3"), "n1 4\nn2 8\n");
        assert_eq!(mpi_host_file(&BTreeMap::new()), "");
    }

    #[test]
    fn places_output_files() {
        let folder = Path::new("/tmp/t");
        assert_eq!(output_path("", "stdout.txt", "~", folder), "/tmp/t/stdout.txt");
        assert_eq!(output_path("a.txt", "stdout.txt", "~", folder), "~/a.txt");
        assert_eq!(output_path("/x/a", "stdout.txt", "~", folder), "/x/a");
        assert_eq!(output_path("http://h/api", "stdout.txt", "~", folder), "http://h/api");
    }

    #[test]
    fn keeps_split_characters_together() {
        let mut bytes = "aé".as_bytes()[..2].to_vec();
        assert_eq!(take_text(&mut bytes, false), "a");
        bytes.push(0xa9);
        assert_eq!(take_text(&mut bytes, false), "é");
        let mut bad = vec![b'x', 0xff, b'y'];
        assert_eq!(take_text(&mut bad, false), "x\u{fffd}y");
        assert_eq!(take_text(&mut vec![0xc3], true), "\u{fffd}");
    }

    #[test]
    fn quotes_for_the_shell() {
        let value = "it's $HOME `id` \"x\"\n\\";
        let out =
            std::process::Command::new("sh").args(["-c", &format!("printf %s {}", quote(value))]).output().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), value);
    }
}
