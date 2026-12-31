//! Per-task control groups (v1 and v2), driven directly through cgroupfs.
//!
//! The kernel's own bookkeeping is the only source for which processes belong to a task; it is writable by root only.

use std::collections::{BTreeSet, HashMap};
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use log::{info, warn};
use nix::sys::signal::{Signal, kill};
use nix::sys::statfs::{CGROUP2_SUPER_MAGIC, statfs};
use nix::unistd::Pid;
use procfs::ProcessCGroup;
use procfs::process::{Process, all_processes};
use tokio::time::sleep;

const ROOT: &str = "/sys/fs/cgroup";
const PREFIX: &str = "nmgroup_";
const V1_CONTROLLERS: [&str; 4] = ["cpuacct", "cpuset", "memory", "freezer"];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stats {
    pub user_ms: u64,
    pub kernel_ms: u64,
    pub working_set_kb: u64,
    pub pids: Vec<i32>,
}

pub enum Hierarchy {
    V2(PathBuf),
    V1(HashMap<&'static str, PathBuf>),
    None,
}

#[derive(Clone, Debug)]
pub enum Cgroup {
    V2(PathBuf),
    V1(HashMap<&'static str, PathBuf>),
}

impl Hierarchy {
    pub fn detect() -> Self {
        if statfs(ROOT).is_ok_and(|s| s.filesystem_type() == CGROUP2_SUPER_MAGIC) {
            // hpccgroot.service is delegated to the VM extension, hpcagent.service to the standalone agent.
            let slice = Path::new(ROOT).join("hpcpack.slice");
            let delegated = ["hpccgroot.service", "hpcagent.service"].map(|s| slice.join(s));
            return Self::V2(delegated.into_iter().find(|p| p.is_dir()).unwrap_or_else(|| ROOT.into()));
        }
        let mut mounts = HashMap::new();
        for mount in procfs::mounts().unwrap_or_default().iter().filter(|m| m.fs_vfstype == "cgroup") {
            // Several controllers can share one mount.
            for controller in V1_CONTROLLERS.iter().filter(|c| mount.fs_mntops.contains_key(**c)) {
                mounts.entry(*controller).or_insert_with(|| PathBuf::from(&mount.fs_file));
            }
        }
        if mounts.len() == V1_CONTROLLERS.len() { Self::V1(mounts) } else { Self::None }
    }

    /// The group for a task, which has to be set up before it is used.
    pub fn group(&self, task: &str) -> Option<Cgroup> {
        let name = format!("{PREFIX}{task}");
        match self {
            Self::V2(root) => Some(Cgroup::V2(root.join(name))),
            Self::V1(m) => Some(Cgroup::V1(m.iter().map(|(c, p)| (*c, p.join(&name))).collect())),
            Self::None => None,
        }
    }

    /// Creates the group, limited to `cpus`.
    pub async fn set_up(&self, group: &Cgroup, cpus: &str) -> Result<()> {
        // Right after a start, the agent itself is still in the way until systemd has run SystemdPost.sh, which takes
        // a few seconds.
        let mut attempts = 30;
        loop {
            attempts -= 1;
            match self.try_set_up(group, cpus) {
                Err(e) if attempts > 0 => warn!("Cannot create {}, retrying: {e:#}", group.primary().display()),
                result => return result.with_context(|| format!("cannot create {}", group.primary().display())),
            }
            sleep(Duration::from_millis(500)).await;
        }
    }

    fn try_set_up(&self, group: &Cgroup, cpus: &str) -> Result<()> {
        for dir in group.dirs() {
            match fs::create_dir(dir) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
                    return Err(e).with_context(|| format!("mkdir {}", dir.display()));
                }
                _ => {}
            }
        }
        match (self, group) {
            (Self::V2(root), Cgroup::V2(dir)) => {
                if !dir.join("cpuset.cpus").exists() {
                    write(root, "cgroup.subtree_control", "+cpu +cpuset +memory")?;
                }
                write(dir, "cpuset.cpus", cpus)
            }
            (Self::V1(mounts), Cgroup::V1(dirs)) => {
                let mems = fs::read_to_string(mounts["cpuset"].join("cpuset.mems"))?;
                write(&dirs["cpuset"], "cpuset.mems", mems.trim())?;
                write(&dirs["cpuset"], "cpuset.cpus", cpus)
            }
            _ => unreachable!("the group was derived from this hierarchy"),
        }
    }

    /// Terminates and removes groups left over from a previous run of the agent.
    pub async fn cleanup(&self) {
        let parents: Vec<&PathBuf> = match self {
            Self::V2(root) => vec![root],
            Self::V1(m) => m.values().collect(),
            Self::None => return,
        };
        let entries = parents.into_iter().flat_map(|p| fs::read_dir(p).into_iter().flatten().flatten());
        let names: BTreeSet<String> = entries.filter_map(|e| e.file_name().into_string().ok()).collect();
        for task in names.iter().filter_map(|n| n.strip_prefix(PREFIX)) {
            info!("Removing left over control group of {task}");
            if let Some(group) = self.group(task) {
                group.kill().await;
                group.remove().await;
            }
        }
    }

    /// The group Docker placed a container in, looked up from the container's first process.
    pub fn of_process(&self, pid: i32) -> Option<Cgroup> {
        let groups = Process::new(pid).and_then(|p| p.cgroups()).ok()?;
        let find = |wanted: &dyn Fn(&ProcessCGroup) -> bool| {
            let path = groups.0.iter().find(|g| wanted(g))?.pathname.trim_start_matches('/');
            (!path.is_empty()).then_some(path)
        };
        match self {
            Self::V2(_) => find(&|g| g.hierarchy == 0).map(|p| Cgroup::V2(Path::new(ROOT).join(p))),
            Self::V1(m) => {
                let dirs = m
                    .iter()
                    .map(|(c, mount)| Some((*c, mount.join(find(&|g| g.controllers.iter().any(|name| name == c))?))));
                dirs.collect::<Option<_>>().map(Cgroup::V1)
            }
            Self::None => None,
        }
    }
}

impl Cgroup {
    fn dirs(&self) -> Vec<&PathBuf> {
        match self {
            Self::V2(dir) => vec![dir],
            Self::V1(dirs) => dirs.values().collect(),
        }
    }

    /// Files to which a process writes `0` to join the group.
    pub fn procs_files(&self) -> Vec<CString> {
        let files = self.dirs().into_iter().map(|d| d.join("cgroup.procs"));
        files.filter_map(|f| CString::new(f.as_os_str().as_bytes()).ok()).collect()
    }

    pub fn attach(&self, pid: i32) {
        for dir in self.dirs() {
            // The process may have ended already.
            let _ = fs::write(dir.join("cgroup.procs"), pid.to_string());
        }
    }

    pub fn pids(&self) -> Vec<i32> {
        let mut pids = Vec::new();
        collect_pids(self.primary(), &mut pids);
        pids
    }

    fn primary(&self) -> &Path {
        match self {
            Self::V2(dir) => dir,
            Self::V1(dirs) => &dirs["freezer"],
        }
    }

    async fn freeze(&self, frozen: bool) {
        let (file, value, state_file, state) = match (self, frozen) {
            (Self::V2(_), true) => ("cgroup.freeze", "1", "cgroup.events", "frozen 1"),
            (Self::V2(_), false) => ("cgroup.freeze", "0", "cgroup.events", "frozen 0"),
            (Self::V1(_), true) => ("freezer.state", "FROZEN", "freezer.state", "FROZEN"),
            (Self::V1(_), false) => ("freezer.state", "THAWED", "freezer.state", "THAWED"),
        };
        let dir = self.primary();
        if fs::write(dir.join(file), value).is_err() {
            return;
        }
        for _ in 0..40 {
            match fs::read_to_string(dir.join(state_file)) {
                Ok(s) if !s.lines().any(|l| l == state) => sleep(Duration::from_millis(50)).await,
                _ => return,
            }
        }
    }

    /// Freezing first means no process can fork its way out between listing and signalling.
    async fn signal(&self, signal: Signal) {
        self.freeze(true).await;
        signal_all(&self.pids(), signal);
        self.freeze(false).await;
    }

    pub async fn interrupt(&self) {
        self.signal(Signal::SIGINT).await;
    }

    pub async fn kill(&self) {
        if let Self::V2(dir) = self
            && fs::write(dir.join("cgroup.kill"), "1").is_ok()
        {
            return;
        }
        if !self.pids().is_empty() {
            self.signal(Signal::SIGKILL).await;
        }
    }

    /// Returns `None` when the group is gone, as Docker removes a container's group once it has stopped.
    pub fn stats(&self) -> Option<Stats> {
        if !self.primary().exists() {
            return None;
        }
        let pids = self.pids();
        Some(match self {
            Self::V2(dir) => {
                let cpu = fs::read_to_string(dir.join("cpu.stat")).unwrap_or_default();
                let memory = number(dir, "memory.peak").or_else(|| number(dir, "memory.current"));
                Stats {
                    user_ms: field(&cpu, "user_usec") / 1000,
                    kernel_ms: field(&cpu, "system_usec") / 1000,
                    working_set_kb: memory.unwrap_or(0) / 1024,
                    pids,
                }
            }
            Self::V1(dirs) => {
                let cpu = fs::read_to_string(dirs["cpuacct"].join("cpuacct.stat")).unwrap_or_default();
                let memory = number(&dirs["memory"], "memory.max_usage_in_bytes");
                Stats {
                    user_ms: field(&cpu, "user") * 10,
                    kernel_ms: field(&cpu, "system") * 10,
                    working_set_kb: memory.unwrap_or(0) / 1024,
                    pids,
                }
            }
        })
    }

    pub async fn remove(&self) {
        for _ in 0..30 {
            let failed = self.dirs().into_iter().filter(|d| remove_tree(d).is_err()).count();
            if failed == 0 {
                return;
            }
            sleep(Duration::from_millis(100)).await;
        }
        warn!("Cannot remove control group {}", self.primary().display());
    }
}

fn write(dir: &Path, file: &str, value: &str) -> Result<()> {
    let path = dir.join(file);
    fs::write(&path, value).with_context(|| format!("write {value:?} to {}", path.display()))
}

fn number(dir: &Path, file: &str) -> Option<u64> {
    fs::read_to_string(dir.join(file)).ok()?.trim().parse().ok()
}

fn field(text: &str, name: &str) -> u64 {
    let value = text.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' '));
    value.and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

fn subdirs(dir: &Path) -> impl Iterator<Item = PathBuf> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries.filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path())
}

fn collect_pids(dir: &Path, pids: &mut Vec<i32>) {
    let procs = fs::read_to_string(dir.join("cgroup.procs")).unwrap_or_default();
    pids.extend(procs.lines().filter_map(|l| l.parse::<i32>().ok()).filter(|p| *p > 0));
    for child in subdirs(dir) {
        collect_pids(&child, pids);
    }
}

fn remove_tree(dir: &Path) -> io::Result<()> {
    for child in subdirs(dir) {
        remove_tree(&child)?;
    }
    match fs::remove_dir(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

pub fn signal_all(pids: &[i32], signal: Signal) {
    for pid in pids {
        // The process may have ended already.
        let _ = kill(Pid::from_raw(*pid), signal);
    }
}

/// `root` and everything descended from it, for tasks that run without a control group.
pub fn descendants(root: i32) -> Vec<i32> {
    let mut found = Vec::new();
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    let processes = all_processes().into_iter().flatten().flatten();
    for process in processes.filter_map(|p| p.stat().ok()).filter(|p| p.state != 'Z') {
        if process.pid == root {
            found.push(root);
        } else {
            children.entry(process.ppid).or_default().push(process.pid);
        }
    }
    let mut next = 0;
    while let Some(parent) = found.get(next) {
        found.extend(children.remove(parent).unwrap_or_default());
        next += 1;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_descendants() {
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let me = std::process::id() as i32;
        let found = descendants(me);
        assert!(found.contains(&me) && found.contains(&(child.id() as i32)), "{found:?}");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(descendants(i32::MAX).is_empty());
    }
}
