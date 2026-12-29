//! Docker tasks. Containers are tracked by the ID Docker returned, which is kept in memory only.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use log::{info, warn};
use tokio::process::Command;

use crate::account::Account;
use crate::command::{Output, root, run};

const NAME_PREFIX: &str = "hpcTask_";
const SSH_MOUNT: &str = "/tmp/hpcSshKey/.ssh";
const SKIP_SSH_LABEL: &str = "CCP_DOCKER_SKIP_SSH_SETUP";
const ENV_FILE_DIR: &str = "/run/hpcnodemanager";

const QUICK: Duration = Duration::from_secs(120);
/// Starting a container may have to pull a large image first.
const START: Duration = Duration::from_secs(3600);

#[derive(Clone, Debug)]
pub struct Container {
    pub id: String,
    pub user: String,
    keep: bool,
    host_ssh_stopped: bool,
}

pub struct Options<'a> {
    env: &'a BTreeMap<String, String>,
}

impl<'a> Options<'a> {
    /// Returns `None` unless the job asks for a container.
    pub fn from_env(env: &'a BTreeMap<String, String>) -> Option<Self> {
        let this = Self { env };
        (!this.get("CCP_DOCKER_IMAGE").is_empty()).then_some(this)
    }

    fn get(&self, name: &str) -> &'a str {
        self.env.get(name).map(String::as_str).unwrap_or_default()
    }

    fn flag(&self, name: &str) -> bool {
        !matches!(self.get(name), "" | "0")
    }

    fn skip_ssh(&self) -> bool {
        self.get("CCP_DOCKER_SKIP_SSH_SETUP") == "1"
    }

    /// `docker run` with the options shared by primary and secondary MPI containers.
    fn run_command(&self, name: &str) -> Command {
        let nvidia = self.flag("CCP_DOCKER_NVIDIA");
        let wrapper =
            nvidia && ["/usr/bin", "/usr/local/bin"].iter().any(|d| Path::new(d).join("nvidia-docker").exists());
        let mut c = root(if wrapper { "nvidia-docker" } else { "docker" });
        c.args(["run", "-i", "-d", "--name", name]);
        if nvidia && !wrapper {
            c.args(["--gpus", "all"]);
        }
        c.args(self.get("CCP_DOCKER_START_OPTION").split_whitespace());
        c
    }

    fn image(&self) -> Result<&'a str> {
        let image = self.get("CCP_DOCKER_IMAGE").trim();
        if image.starts_with('-') || image.contains(char::is_whitespace) {
            bail!("invalid docker image {image:?}");
        }
        Ok(image)
    }

    pub async fn start_task(&self, task: &str, cpus: &str, folder: &Path, account: &Account) -> Result<Container> {
        let debug = self.flag("CCP_DOCKER_DEBUG");
        let name = format!("{NAME_PREFIX}{task}{}", if debug { "_DEBUG" } else { "" });
        let share_ssh = mpi_nodes(self.env).len() > 1 && !self.skip_ssh();

        let mut c = self.run_command(&name);
        for volume in self.get("CCP_DOCKER_VOLUMES").split(',').map(str::trim).filter(|v| !v.is_empty()) {
            c.args(["-v", volume]);
        }
        if share_ssh {
            c.args(ssh_options(account));
        }
        let env_file = EnvFile::create(&name, self.env, &mut c)?;
        c.args(["--cpuset-cpus", cpus]).arg("--env-file").arg(&env_file.0);
        c.arg("-v").arg(format!("{0}:{0}:z", folder.display()));
        let mut container = start(c.arg(self.image()?), account, debug).await?;

        let folder = folder.to_string_lossy();
        let result = async {
            container.add_user(account).await?;
            container.must(&["chown", "-R", &account.uid.to_string(), &folder]).await?;
            if share_ssh {
                container.take_over_ssh(account).await?;
            }
            Ok(())
        };
        if let Err(e) = result.await {
            container.keep = false;
            container.remove().await;
            return Err(e);
        }
        Ok(container)
    }

    /// The container in which the ranks of another node's MPI task run on this node.
    pub async fn start_secondary(&self, task_id: i32, account: &Account) -> Result<()> {
        let mut c = self.run_command(&secondary_name(task_id));
        c.arg("--label").arg(format!("{SKIP_SSH_LABEL}={}", i32::from(self.skip_ssh())));
        if !self.skip_ssh() {
            c.args(ssh_options(account));
        }
        let mut container = start(c.arg(self.image()?), account, false).await?;
        let result = async {
            container.add_user(account).await?;
            if self.skip_ssh() { Ok(()) } else { container.take_over_ssh(account).await }
        };
        let result = result.await;
        if result.is_err() {
            container.remove().await;
        }
        result
    }
}

pub async fn stop_secondary(task_id: i32) {
    let name = secondary_name(task_id);
    let format = format!("{{{{ index .Config.Labels {SKIP_SSH_LABEL:?} }}}}");
    let label = docker(&["inspect", "--format", &format, &name]).await;
    let removed = docker(&["rm", "-f", &name]).await;
    if !removed.ok() {
        warn!("Cannot remove container {name}: {}", removed.text());
    }
    if label.stdout.trim() == "0" {
        host_ssh("start").await;
    }
}

/// Removes containers left over from a previous run of the agent.
pub async fn cleanup() {
    let filter = format!("name=^/{NAME_PREFIX}");
    let list = docker(&["ps", "-a", "-q", "-f", &filter]).await;
    for id in list.stdout.split_whitespace().filter(|_| list.ok()) {
        info!("Removing left over container {id}");
        docker(&["rm", "-f", id]).await;
    }
}

impl Container {
    pub fn exec(&self, user: Option<&str>) -> Command {
        let mut c = root("docker");
        c.arg("exec");
        if let Some(user) = user {
            c.args(["-u", user]);
        }
        c
    }

    async fn inside(&self, args: &[&str]) -> Output {
        run(self.exec(None).arg(&self.id).args(args), None, QUICK).await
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
    async fn add_user(&self, account: &Account) -> Result<()> {
        const ADD: &str = r#"name=$1 uid=$2 home=$3
[ "$(id -u "$name" 2>/dev/null)" = "$uid" ] && exit
mkdir -p "$(dirname "$home")"
other=$(getent passwd "$uid" | cut -d: -f1)
if id "$name" >/dev/null 2>&1; then usermod -o -u "$uid" "$name"
elif [ -n "$other" ]; then usermod -l "$name" -d "$home" -m "$other"
fi
[ "$(id -u "$name" 2>/dev/null)" = "$uid" ] || useradd -o -m -s /bin/bash -u "$uid" -d "$home" "$name"
[ "$(id -u "$name")" = "$uid" ]"#;
        let home = account.home.to_string_lossy();
        let o = self.inside(&["sh", "-c", ADD, "sh", &account.name, &account.uid.to_string(), &home]).await;
        if !o.ok() {
            bail!("Cannot create user {} in the container: {}", account.name, o.text());
        }
        Ok(())
    }

    /// MPI ranks reach each other over SSH on the host's network, so the container's server replaces the host's.
    async fn take_over_ssh(&mut self, account: &Account) -> Result<()> {
        let ssh_dir = account.home.join(".ssh");
        let ssh_dir = ssh_dir.to_string_lossy();
        self.must(&["cp", "-rT", SSH_MOUNT, &ssh_dir]).await?;
        self.must(&["chown", "-R", &account.name, &ssh_dir]).await?;
        self.inside(&["rm", "-f", &format!("{ssh_dir}/known_hosts")]).await;
        self.host_ssh_stopped = true;
        host_ssh("stop").await;
        self.must(&["/etc/init.d/ssh", "start"]).await?;
        self.inside(&["mount", "-a"]).await;
        Ok(())
    }

    pub async fn first_pid(&self) -> Option<i32> {
        let o = docker(&["inspect", "--format", "{{.State.Pid}}", &self.id]).await;
        o.stdout.trim().parse().ok().filter(|p| *p > 0)
    }

    pub async fn remove(&self) {
        if !self.keep {
            let o = docker(&["rm", "-f", &self.id]).await;
            if !o.ok() {
                warn!("Cannot remove container {}: {}", self.id, o.text());
            }
        }
        if self.host_ssh_stopped {
            host_ssh("start").await;
        }
    }
}

async fn docker(args: &[&str]) -> Output {
    run(root("docker").args(args), None, QUICK).await
}

async fn start(command: &mut Command, account: &Account, keep: bool) -> Result<Container> {
    let o = run(command, None, START).await;
    if !o.ok() {
        bail!("Failed to start docker container, exit code {}: {}", o.code, o.text());
    }
    let id = o.stdout.lines().last().unwrap_or_default().trim().to_owned();
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("docker returned an unexpected container ID {id:?}");
    }
    Ok(Container { id, user: account.name.clone(), keep, host_ssh_stopped: false })
}

async fn host_ssh(action: &str) {
    let release = fs::read_to_string("/etc/os-release").unwrap_or_default().to_lowercase();
    let service = if release.contains("ubuntu") || release.contains("debian") { "ssh" } else { "sshd" };
    let o = run(root("service").args([service, action]), None, QUICK).await;
    if !o.ok() {
        warn!("service {service} {action} failed: {}", o.text());
    }
}

fn ssh_options(account: &Account) -> [String; 4] {
    let mount = format!("{}:{SSH_MOUNT}:ro", account.home.join(".ssh").display());
    ["-v".into(), mount, "--network".into(), "host".into()]
}

fn secondary_name(task_id: i32) -> String {
    format!("{NAME_PREFIX}{task_id}_MPI")
}

/// Host names from `CCP_NODES`, which looks like `2 node1 4 node2 4`.
pub fn mpi_nodes(env: &BTreeMap<String, String>) -> Vec<&str> {
    let nodes = env.get("CCP_NODES").map(String::as_str).unwrap_or_default();
    nodes.split_whitespace().skip(1).step_by(2).collect()
}

/// The job's environment can hold credentials, so it is passed through a root-only file that is deleted after use.
struct EnvFile(std::path::PathBuf);

impl EnvFile {
    fn create(name: &str, env: &BTreeMap<String, String>, command: &mut Command) -> Result<Self> {
        fs::create_dir_all(ENV_FILE_DIR)?;
        let path = Path::new(ENV_FILE_DIR).join(format!("{name}.env"));
        let _ = fs::remove_file(&path);
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
        let this = Self(path);
        for (k, v) in env.iter().filter(|(k, _)| !k.is_empty() && !k.contains(['\n', '=', '\0'])) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_node_lists() {
        let env = |v: &str| BTreeMap::from([("CCP_NODES".to_owned(), v.to_owned())]);
        assert_eq!(mpi_nodes(&env("2 n1 4 n2 8")), ["n1", "n2"]);
        assert_eq!(mpi_nodes(&env("1 n1 4")), ["n1"]);
        assert!(mpi_nodes(&BTreeMap::new()).is_empty());
    }

    #[test]
    fn rejects_images_that_are_options() {
        let env = |v: &str| BTreeMap::from([("CCP_DOCKER_IMAGE".to_owned(), v.to_owned())]);
        assert!(Options::from_env(&env("")).is_none());
        assert!(Options::from_env(&env("--privileged")).unwrap().image().is_err());
        assert_eq!(Options::from_env(&env("ubuntu:24.04")).unwrap().image().unwrap(), "ubuntu:24.04");
    }
}
