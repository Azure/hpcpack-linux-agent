//! How the process of a task is started: the files it needs, and the way from root to the job user.
//!
//! The job user owns the task folder and can change anything in it at any time. After handing the folder over, root
//! neither reads nor executes anything from it.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use tokio::process::Command;
use tokio::time::sleep;

use crate::account::Account;
use crate::cgroup::{Cgroup, descendants};
use crate::command::{DEFAULT_PATH, root};
use crate::output::is_http;
use crate::protocol::{StartInfo, TaskId};

/// Set by `sudo -H` or `su` for the job user; the scheduler's values describe the submitting user.
const ACCOUNT_VARIABLES: [&str; 4] = ["HOME", "USER", "LOGNAME", "SHELL"];

/// The task folder and what is in it
pub struct TaskFolder {
    pub path: PathBuf,
    /// Where the output goes. These can be relative to `~` or contain variables, so only the user's shell can use them.
    pub stdout: String,
    pub stderr: String,
}

impl TaskFolder {
    pub fn create(id: TaskId, info: &StartInfo) -> Result<Self> {
        let template = format!("/tmp/nodemanager_task_{}_{}.XXXXXX", id.task, id.requeue);
        let path = nix::unistd::mkdtemp(template.as_str()).context("cannot create the task folder")?;
        let work_dir = if info.working_directory.is_empty() { "~" } else { &info.working_directory };
        let output = |requested: &str, default: &str| match requested {
            "" => path.join(default).to_string_lossy().into_owned(),
            _ if requested.starts_with('/') || is_http(requested) => requested.to_owned(),
            _ => format!("{work_dir}/{requested}"),
        };
        let (stdout, stderr) = (output(&info.stdout, "stdout.txt"), output(&info.stderr, "stderr.txt"));
        let this = Self { path, stdout, stderr };

        let redirect = if is_http(&this.stdout) {
            "2>&1".to_owned()
        } else if this.stdout == this.stderr {
            format!(">{} 2>&1", this.stdout)
        } else {
            format!(">{} 2>{}", this.stdout, this.stderr)
        };
        let input = if info.stdin.is_empty() { String::new() } else { format!(" <{}", info.stdin) };
        let command = this.path.join("cmd.sh");
        create_file(&command, &format!("#!/bin/bash\n\n{}\n", info.command_line))?;
        create_file(
            &this.script(),
            &format!("#!/bin/bash\n\ncd {work_dir} || exit $?\n\n/bin/bash {} {redirect}{input}\n", command.display()),
        )?;
        create_file(&this.mpi_host_file(), &mpi_hosts(info))?;
        Ok(this)
    }

    pub fn mpi_host_file(&self) -> PathBuf {
        self.path.join("mpi_hostfile")
    }

    /// Runs the command line of the task in its working directory and with its input and output.
    pub fn script(&self) -> PathBuf {
        self.path.join("run_dir_in_out.sh")
    }

    fn launcher(&self) -> PathBuf {
        self.path.join("launch.sh")
    }

    /// Adds the script that applies the job's environment, and gives everything to the job user.
    pub fn hand_over(&self, info: &StartInfo, account: &Account) -> Result<()> {
        let host_file = self.mpi_host_file().to_string_lossy().into_owned();
        let mut env: BTreeMap<&str, &str> = job_variables(info).collect();
        env.entry("PATH").or_insert(DEFAULT_PATH);
        env.insert("CCP_MPI_HOSTFILE", &host_file);
        let env: String = env.iter().map(|(k, v)| quote(&format!("{k}={v}")) + " \\\n").collect();
        create_file(
            &self.launcher(),
            &format!(
                "#!/bin/bash\nread -r _ || exit\nexec /usr/bin/env -u LC_ALL -- \\\n{env}/bin/bash {}\n",
                self.script().display()
            ),
        )?;
        let files = fs::read_dir(&self.path)?.map(|entry| entry.map(|e| e.path()));
        for file in files.chain([Ok(self.path.clone())]) {
            let file = file?;
            account.own(&file).with_context(|| format!("cannot change the owner of {}", file.display()))?;
        }
        Ok(())
    }

    /// Runs the launcher as the job user through PAM, so that limits such as locked memory for RDMA apply.
    ///
    /// The root side of `sudo` and `su` gets a clean environment. The launcher applies the job's environment later.
    pub fn launch_command(&self, info: &StartInfo, account: &Account, cgroup: Option<&Cgroup>) -> Command {
        let launcher = self.launcher();
        let sudo = ["/usr/bin/sudo", "/bin/sudo", "/usr/local/bin/sudo"].iter().find(|p| Path::new(p).exists());
        let mut c = match sudo.filter(|_| !info.flag("CCP_SWITCH_USER") && !sudo_requires_tty()) {
            Some(sudo) => {
                let mut c = root(sudo);
                c.args(["-n", "-H", "-u", &account.name, "--", "/bin/bash"]).arg(launcher);
                c
            }
            None => {
                let mut c = root("su");
                c.args(["-s", "/bin/bash", "-c"]).arg(format!("exec /bin/bash {}", launcher.display()));
                c.arg(&account.name);
                c
            }
        };
        c.current_dir("/");
        let files: Vec<CString> = cgroup.map(Cgroup::procs_files).unwrap_or_default();
        let join = move || {
            for file in &files {
                let file = open(file.as_c_str(), OFlag::O_WRONLY | OFlag::O_CLOEXEC, Mode::empty())?;
                nix::unistd::write(&file, b"0")?;
            }
            Ok(())
        };
        // SAFETY: after `fork`, `join` only makes system calls. It neither allocates nor takes locks.
        unsafe { c.pre_exec(join) };
        c
    }

    /// Waits until the job can start, with all of its processes in the control group. It starts with a line of input.
    ///
    /// `pam_systemd` can move the process that `sudo` or `su` starts into a login session, out of the group. The
    /// launcher therefore waits for that line. If its input is closed instead, it exits.
    pub async fn wait_at_gate(&self, pid: i32, account: &Account, cgroup: Option<&Cgroup>) {
        let launcher = self.launcher().to_string_lossy().into_owned();
        loop {
            let pids = descendants(pid);
            if pids.iter().any(|p| is_waiting_shell(*p, account.uid.as_raw(), &launcher)) {
                if let Some(cgroup) = cgroup {
                    pids.iter().for_each(|p| cgroup.attach(*p));
                }
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    }
}

/// The variables of a job that can be set for a process that runs as its user.
pub fn job_variables(info: &StartInfo) -> impl Iterator<Item = (&str, &str)> {
    let variables = info.env.iter().map(|(k, v)| (k.as_str(), v.as_str()));
    variables.filter(|(k, v)| {
        !k.is_empty() && !k.contains(['=', '\0']) && !v.contains('\0') && !ACCOUNT_VARIABLES.contains(k)
    })
}

/// Turns the scheduler's core masks into a list such as `0,2,3`. Without a mask, a task may use every core.
pub fn core_list(masks: &[u64], cores: usize) -> String {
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

/// Host names from `CCP_NODES`, which looks like `2 node1 4 node2 4`.
pub fn mpi_nodes(info: &StartInfo) -> BTreeSet<&str> {
    info.env("CCP_NODES").split_whitespace().skip(1).step_by(2).collect()
}

/// Host file for the MPI library selected by `CCP_MPI_HOSTFILE_FORMAT`.
fn mpi_hosts(info: &StartInfo) -> String {
    let separator = match info.env("CCP_MPI_HOSTFILE_FORMAT") {
        "1" => Some(":"),
        "2" => Some(" slots="),
        "3" => Some(" "),
        _ => None,
    };
    let fields: Vec<&str> = info.env("CCP_NODES_CORES").split_whitespace().skip(1).collect();
    let line = |pair: &[&str]| match (separator, pair) {
        (Some(s), [node, cores]) => format!("{node}{s}{cores}\n"),
        _ => format!("{}\n", pair[0]),
    };
    fields.chunks(2).map(line).collect()
}

/// Older distributions configure `sudo` to refuse services.
fn sudo_requires_tty() -> bool {
    let sudoers = fs::read_to_string("/etc/sudoers").unwrap_or_default();
    sudoers.lines().any(|l| l.split_whitespace().eq(["Defaults", "requiretty"]))
}

fn is_waiting_shell(pid: i32, uid: u32, launcher: &str) -> bool {
    let proc = Path::new("/proc").join(pid.to_string());
    let read = |file: &str| fs::read_to_string(proc.join(file)).unwrap_or_default();
    // `sudo` and `su` have the script in their command line too, hence the check for bash itself.
    let status = read("status");
    let owner = status.lines().find_map(|l| l.strip_prefix("Uid:")?.split_whitespace().next()?.parse::<u32>().ok());
    owner == Some(uid) && read("comm").trim() == "bash" && read("cmdline").split('\0').any(|arg| arg == launcher)
}

fn create_file(path: &Path, contents: &str) -> Result<()> {
    let mut options = OpenOptions::new();
    let file = options.write(true).create_new(true).mode(0o644).open(path);
    file.and_then(|mut f| f.write_all(contents.as_bytes())).with_context(|| format!("cannot create {}", path.display()))
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[test]
    fn converts_core_masks() {
        assert_eq!(core_list(&[], 8), "0-7");
        assert_eq!(core_list(&[0], 8), "0-7");
        assert_eq!(core_list(&[0b1101], 8), "0,2,3");
        assert_eq!(core_list(&[1 << 63, 1], 128), "63,64");
        assert_eq!(core_list(&[1 << 9], 8), "1");
    }

    #[test]
    fn writes_host_files_for_all_mpi_libraries() {
        for (format, expected) in
            [("", "n1\nn2\n"), ("1", "n1:4\nn2:8\n"), ("2", "n1 slots=4\nn2 slots=8\n"), ("3", "n1 4\nn2 8\n")]
        {
            let env = json!({ "CCP_NODES_CORES": "2 n1 4 n2 8", "CCP_MPI_HOSTFILE_FORMAT": format });
            let info = StartInfo::deserialize(json!({ "taskRequeueCount": 0, "environmentVariables": env })).unwrap();
            assert_eq!(mpi_hosts(&info), expected);
        }
    }
}
