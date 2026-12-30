//! Tasks in Docker containers.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use log::{info, warn};
use parking_lot::Mutex;
use tokio::process::Command;
use tokio::time::sleep;

use crate::account::Account;
use crate::command::{Output, root, run};
use crate::launch::mpi_nodes;
use crate::protocol::StartInfo;

const NAME_PREFIX: &str = "hpcTask_";
/// Identifies a container before its ID is known. The name does not, as jobs can choose another one.
const LABEL: &str = "com.microsoft.hpcpack.task";
const SSH_MOUNT: &str = "/tmp/hpcSshKey/.ssh";
const ENV_FILE_DIR: &str = "/run/hpcnodemanager";

const QUICK: Duration = Duration::from_secs(120);
/// Starting a container may have to pull a large image first.
const START: Duration = Duration::from_secs(3600);

#[derive(Clone)]
pub struct Container(Arc<Inner>);

struct Inner {
    name: String,
    account: Account,
    keep_for_debugging: bool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    phase: Phase,
    host_ssh_stopped: bool,
}

#[derive(Clone, Default)]
enum Phase {
    /// `docker run` has not ended. If it is interrupted, there may or may not be a container.
    #[default]
    Starting,
    Failed,
    Running {
        id: String,
        is_ready: bool,
    },
    Removed,
}

pub struct Options<'a>(&'a StartInfo);

impl<'a> Options<'a> {
    /// Returns `None` unless the job asks for a container.
    pub fn from_info(info: &'a StartInfo) -> Option<Self> {
        (!info.env("CCP_DOCKER_IMAGE").is_empty()).then_some(Self(info))
    }

    fn flag(&self, name: &str) -> bool {
        !matches!(self.0.env(name), "" | "0")
    }

    fn skips_ssh(&self) -> bool {
        self.0.env("CCP_DOCKER_SKIP_SSH_SETUP") == "1"
    }

    /// The container for a task. It does not exist before it is started.
    pub fn task_container(&self, name: &str, account: &Account) -> Container {
        let is_debugged = self.flag("CCP_DOCKER_DEBUG");
        Container::new(format!("{name}{}", if is_debugged { "_DEBUG" } else { "" }), account, is_debugged)
    }

    /// The container in which the ranks of another node's MPI task run on this node.
    pub fn secondary_container(&self, task: i32, account: &Account) -> Container {
        Container::new(format!("{task}_MPI"), account, false)
    }

    /// `docker run` with the options shared by primary and secondary MPI containers.
    fn run_command(&self, container: &Container, shares_ssh: bool) -> Command {
        let nvidia = self.flag("CCP_DOCKER_NVIDIA");
        let wrapper =
            nvidia && ["/usr/bin", "/usr/local/bin"].iter().any(|d| Path::new(d).join("nvidia-docker").exists());
        let mut c = root(if wrapper { "nvidia-docker" } else { "docker" });
        c.args(["run", "-i", "-d", "--name", &container.0.name]);
        if nvidia && !wrapper {
            c.args(["--gpus", "all"]);
        }
        c.args(self.0.env("CCP_DOCKER_START_OPTION").split_whitespace());
        c.arg("--label").arg(format!("{LABEL}={}", container.0.name));
        if shares_ssh {
            c.arg("-v").arg(format!("{}:{SSH_MOUNT}:ro", container.0.account.ssh_dir().display()));
            c.args(["--network", "host"]);
        }
        c
    }

    fn image(&self) -> Result<&'a str> {
        let image = self.0.env("CCP_DOCKER_IMAGE").trim();
        if image.starts_with('-') || image.contains(char::is_whitespace) {
            bail!("invalid docker image {image:?}");
        }
        Ok(image)
    }

    pub async fn start_task(&self, container: &Container, cpus: &str, folder: &Path) -> Result<()> {
        let shares_ssh = mpi_nodes(self.0).len() > 1 && !self.skips_ssh();
        let folder = folder.to_string_lossy();
        let mut c = self.run_command(container, shares_ssh);
        for volume in self.0.env("CCP_DOCKER_VOLUMES").split(',').map(str::trim).filter(|v| !v.is_empty()) {
            c.args(["-v", volume]);
        }
        let env_file = EnvFile::create(&container.0.name, self.0, &mut c)?;
        c.args(["--cpuset-cpus", cpus]).arg("--env-file").arg(&env_file.0);
        c.arg("-v").arg(format!("{folder}:{folder}:z"));
        container.start(c.arg(self.image()?)).await?;
        container.add_user().await?;
        container.must(&["chown", "-R", &container.0.account.uid.to_string(), &folder]).await?;
        if shares_ssh {
            container.take_over_ssh().await?;
        }
        container.set_ready();
        Ok(())
    }

    pub async fn start_secondary(&self, container: &Container) -> Result<()> {
        let shares_ssh = !self.skips_ssh();
        container.start(self.run_command(container, shares_ssh).arg(self.image()?)).await?;
        container.add_user().await?;
        if shares_ssh {
            container.take_over_ssh().await?;
        }
        Ok(())
    }
}

impl Container {
    fn new(name: String, account: &Account, keep_for_debugging: bool) -> Self {
        let name = format!("{NAME_PREFIX}{name}");
        Self(Arc::new(Inner { name, account: account.clone(), keep_for_debugging, state: Mutex::default() }))
    }

    /// The ID, or before that is known, the name
    fn reference(&self) -> String {
        match &self.0.state.lock().phase {
            Phase::Running { id, .. } => id.clone(),
            _ => self.0.name.clone(),
        }
    }

    async fn start(&self, command: &mut Command) -> Result<()> {
        let o = run(command, None, START).await;
        let id = o.stdout.lines().last().unwrap_or_default().trim().to_owned();
        let is_valid = id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit());
        let is_running = o.ok() && is_valid;
        self.0.state.lock().phase =
            if is_running { Phase::Running { id: id.clone(), is_ready: false } } else { Phase::Failed };
        if !o.ok() {
            bail!("Failed to start docker container, exit code {}: {}", o.code, o.text());
        }
        if !is_valid {
            bail!("docker returned an unexpected container ID {id:?}");
        }
        Ok(())
    }

    fn set_ready(&self) {
        if let Phase::Running { is_ready, .. } = &mut self.0.state.lock().phase {
            *is_ready = true;
        }
    }

    /// `docker exec` as the job user. The caller adds the program.
    pub fn exec(&self, options: &[&str]) -> Command {
        let mut c = root("docker");
        c.args(["exec", "-u", &self.0.account.name]).args(options).arg(self.reference());
        c
    }

    async fn inside(&self, args: &[&str]) -> Output {
        docker(&[&["exec", &self.reference()], args].concat()).await
    }

    async fn must(&self, args: &[&str]) -> Result<()> {
        let o = self.inside(args).await;
        if !o.ok() {
            bail!("'{}' in the container failed with exit code {}: {}", args.join(" "), o.code, o.text());
        }
        Ok(())
    }

    /// Gives the container an account with the name and ID of the job user. With any other ID, the task folder would
    /// belong to whoever has that ID on the host.
    async fn add_user(&self) -> Result<()> {
        const ADD: &str = r#"name=$1 uid=$2 home=$3
[ "$(id -u "$name" 2>/dev/null)" = "$uid" ] && exit
mkdir -p "$(dirname "$home")"
other=$(getent passwd "$uid" | cut -d: -f1)
if id "$name" >/dev/null 2>&1; then usermod -o -u "$uid" "$name"
elif [ -n "$other" ]; then usermod -l "$name" -d "$home" -m "$other"
fi
[ "$(id -u "$name" 2>/dev/null)" = "$uid" ] || useradd -o -m -s /bin/bash -u "$uid" -d "$home" "$name"
[ "$(id -u "$name")" = "$uid" ]"#;
        let Account { name, uid, home, .. } = &self.0.account;
        let o = self.inside(&["sh", "-c", ADD, "sh", name, &uid.to_string(), &home.to_string_lossy()]).await;
        if !o.ok() {
            bail!("Cannot create user {name} in the container: {}", o.text());
        }
        Ok(())
    }

    /// MPI ranks reach each other over SSH on the host's network, so the container's server replaces the host's.
    async fn take_over_ssh(&self) -> Result<()> {
        let ssh_dir = self.0.account.ssh_dir();
        let ssh_dir = ssh_dir.to_string_lossy();
        self.must(&["cp", "-rT", SSH_MOUNT, &ssh_dir]).await?;
        self.must(&["chown", "-R", &self.0.account.name, &ssh_dir]).await?;
        self.inside(&["rm", "-f", &format!("{ssh_dir}/known_hosts")]).await;
        self.0.state.lock().host_ssh_stopped = true;
        host_ssh("stop").await;
        self.must(&["/etc/init.d/ssh", "start"]).await?;
        self.inside(&["mount", "-a"]).await;
        Ok(())
    }

    pub async fn first_pid(&self) -> Option<i32> {
        let o = docker(&["inspect", "--format", "{{.State.Pid}}", &self.reference()]).await;
        o.stdout.trim().parse().ok().filter(|p| *p > 0)
    }

    pub async fn remove(&self) {
        let phase = self.0.state.lock().phase.clone();
        match phase {
            Phase::Removed => {}
            Phase::Running { is_ready: true, .. } if self.0.keep_for_debugging => {}
            Phase::Running { id, .. } => remove(&id).await,
            Phase::Failed => remove_all(&self.label_filter()).await,
            Phase::Starting => {
                remove_all(&self.label_filter()).await;
                // The daemon may have been about to create it.
                sleep(Duration::from_secs(1)).await;
                remove_all(&self.label_filter()).await;
            }
        }
        self.0.state.lock().phase = Phase::Removed;
        if self.0.state.lock().host_ssh_stopped {
            host_ssh("start").await;
            self.0.state.lock().host_ssh_stopped = false;
        }
    }

    fn label_filter(&self) -> String {
        format!("label={LABEL}={}", self.0.name)
    }
}

/// Removes containers left over from a previous run of the agent. Labels do not tell, as images can inherit them.
pub async fn cleanup() {
    remove_all(&format!("name=^/{NAME_PREFIX}")).await;
}

async fn remove_all(filter: &str) {
    let list = docker(&["ps", "-a", "-q", "-f", filter]).await;
    for id in list.stdout.split_whitespace().filter(|_| list.ok()) {
        remove(id).await;
    }
}

async fn remove(id: &str) {
    info!("Removing container {id}");
    let o = docker(&["rm", "-f", id]).await;
    if !o.ok() {
        warn!("Cannot remove container {id}: {}", o.text());
    }
}

async fn docker(args: &[&str]) -> Output {
    run(root("docker").args(args), None, QUICK).await
}

async fn host_ssh(action: &str) {
    let release = fs::read_to_string("/etc/os-release").unwrap_or_default().to_lowercase();
    let service = if release.contains("ubuntu") || release.contains("debian") { "ssh" } else { "sshd" };
    let o = run(root("service").args([service, action]), None, QUICK).await;
    if !o.ok() {
        warn!("service {service} {action} failed: {}", o.text());
    }
}

/// The job's environment can hold credentials, so it is passed through a root-only file that is deleted after use.
struct EnvFile(PathBuf);

impl EnvFile {
    fn create(name: &str, info: &StartInfo, command: &mut Command) -> Result<Self> {
        fs::create_dir_all(ENV_FILE_DIR)?;
        let path = Path::new(ENV_FILE_DIR).join(format!("{name}.env"));
        let _ = fs::remove_file(&path);
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
        let this = Self(path);
        for (k, v) in info.env.iter().filter(|(k, _)| !k.is_empty() && !k.contains(['\n', '=', '\0'])) {
            if v.contains('\n') {
                // The file format has no way to express line breaks.
                command.arg("-e").arg(format!("{k}={v}"));
            } else {
                writeln!(file, "{k}={v}").context("cannot write the environment file")?;
            }
        }
        Ok(this)
    }
}

impl Drop for EnvFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
