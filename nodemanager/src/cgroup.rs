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
use nix::sys::statfs::{CGROUP2_SUPER_MAGIC, statfs};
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
        let mounts = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        let mounts = v1_mounts(&mounts);
        if mounts.len() == V1_CONTROLLERS.len() { Self::V1(mounts) } else { Self::None }
    }

    fn group(&self, name: &str) -> Option<Cgroup> {
        match self {
            Self::V2(root) => Some(Cgroup::V2(root.join(name))),
            Self::V1(m) => Some(Cgroup::V1(m.iter().map(|(c, p)| (*c, p.join(name))).collect())),
            Self::None => None,
        }
    }

    /// Creates the group for a task, limited to `cpus`. Returns `None` when the host has no usable hierarchy.
    pub async fn create(&self, task: &str, cpus: &str) -> Result<Option<Cgroup>> {
        let Some(group) = self.group(&format!("{PREFIX}{task}")) else { return Ok(None) };
        let mut attempt = 0;
        loop {
            match self.setup(&group, cpus) {
                Ok(()) => return Ok(Some(group)),
                Err(e) if attempt < 2 => warn!("Cannot create control group for {task}, retrying: {e:#}"),
                Err(e) => {
                    group.remove().await;
                    return Err(e.context(format!("cannot create control group for {task}")));
                }
            }
            attempt += 1;
            sleep(Duration::from_millis(500)).await;
        }
    }

    fn setup(&self, group: &Cgroup, cpus: &str) -> Result<()> {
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
        for name in names.iter().filter(|n| n.starts_with(PREFIX)) {
            info!("Removing left over control group {name}");
            if let Some(group) = self.group(name) {
                group.kill().await;
                group.remove().await;
            }
        }
    }

    /// The group Docker placed a container in, looked up from the container's first process.
    pub fn of_process(&self, pid: i32) -> Option<Cgroup> {
        let membership = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
        let find = |wanted: &str| {
            membership.lines().find_map(|line| {
                let mut fields = line.splitn(3, ':').skip(1);
                let (controllers, path) = (fields.next()?, fields.next()?);
                controllers.split(',').any(|c| c == wanted).then(|| path.trim_start_matches('/'))
            })
        };
        match self {
            Self::V2(_) => find("").filter(|p| !p.is_empty()).map(|p| Cgroup::V2(Path::new(ROOT).join(p))),
            Self::V1(m) => {
                let dirs = m.iter().map(|(c, mount)| Some((*c, mount.join(find(c).filter(|p| !p.is_empty())?))));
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
    async fn signal(&self, signal: i32) {
        self.freeze(true).await;
        for pid in self.pids() {
            unsafe { libc::kill(pid, signal) };
        }
        self.freeze(false).await;
    }

    pub async fn interrupt(&self) {
        self.signal(libc::SIGINT).await;
    }

    pub async fn kill(&self) {
        if let Self::V2(dir) = self
            && fs::write(dir.join("cgroup.kill"), "1").is_ok()
        {
            return;
        }
        if !self.pids().is_empty() {
            self.signal(libc::SIGKILL).await;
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

fn v1_mounts(mounts: &str) -> HashMap<&'static str, PathBuf> {
    let mut found = HashMap::new();
    for line in mounts.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        if let [_, path, "cgroup", options, ..] = f[..] {
            for controller in V1_CONTROLLERS {
                if options.split(',').any(|o| o == controller) {
                    found.entry(controller).or_insert_with(|| path.into());
                }
            }
        }
    }
    found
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

/// `root` and everything descended from it, for tasks that run without a control group.
pub fn descendants(root: i32) -> Vec<i32> {
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else { continue };
        // The command name is in parentheses and can itself contain spaces and parentheses.
        let mut fields = stat.rsplit(')').next().unwrap_or_default().split_whitespace();
        let (state, parent) = (fields.next(), fields.next().and_then(|p| p.parse::<i32>().ok()));
        if let (Some(state), Some(parent)) = (state, parent)
            && state != "Z"
        {
            if pid == root {
                children.entry(0).or_default().push(pid);
            } else {
                children.entry(parent).or_default().push(pid);
            }
        }
    }
    let mut found = children.remove(&0).unwrap_or_default();
    found.retain(|p| *p == root);
    let mut next = 0;
    while next < found.len() {
        let more = children.remove(&found[next]).unwrap_or_default();
        found.extend(more);
        next += 1;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_v1_controllers_mounted_together_and_apart() {
        let mounts = "cgroup /sys/fs/cgroup/cpu,cpuacct cgroup rw,nosuid,cpu,cpuacct 0 0\n\
                      cgroup /sys/fs/cgroup/cpuset cgroup rw,cpuset 0 0\n\
                      cgroup /sys/fs/cgroup/memory cgroup rw,memory 0 0\n\
                      cgroup /sys/fs/cgroup/freezer cgroup rw,freezer 0 0\n\
                      cgroup /sys/fs/cgroup/systemd cgroup rw,name=systemd 0 0\n";
        let found = v1_mounts(mounts);
        assert_eq!(found.len(), 4);
        assert_eq!(found["cpuacct"], Path::new("/sys/fs/cgroup/cpu,cpuacct"));
    }

    #[test]
    fn reads_stat_fields_by_whole_name() {
        assert_eq!(field("user_usec 7\nuser 3\n", "user"), 3);
        assert_eq!(field("usage_usec 9\nuser_usec 7000\n", "user_usec"), 7000);
        assert_eq!(field("", "user"), 0);
    }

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
