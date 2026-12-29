//! Local accounts that run jobs, and their SSH keys.
//!
//! A home directory belongs to the job user, who can put symbolic links in it. Root therefore never opens a path
//! below it: every such access runs with the user's own identity.

use std::ffi::{CString, OsStr};
use std::io;
use std::os::unix::fs::chown;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use log::{debug, error, info, warn};
use nix::unistd::{User, getgrouplist};
use tokio::process::Command;

use crate::command::{DEFAULT_PATH, Output, root, run};

const LIMIT: Duration = Duration::from_secs(60);
/// The home directory may be on a file server that is down, or contain pipes in place of files.
const HOME_LIMIT: Duration = Duration::from_secs(10);
pub const WINDOWS_SYSTEM: &str = r"NT AUTHORITY\SYSTEM";

#[derive(Clone, Debug)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    gid: u32,
    groups: Vec<libc::gid_t>,
    pub home: PathBuf,
}

/// Which SSH files were created for a job, and so must be removed after it.
#[derive(Clone, Default)]
pub struct SshKeys {
    private: bool,
    public: bool,
    authorized: Option<String>,
}

impl SshKeys {
    pub fn adopt(&mut self, other: Self) {
        self.private |= other.private;
        self.public |= other.public;
        self.authorized = self.authorized.take().or(other.authorized);
    }
}

impl Account {
    pub fn lookup(name: &str) -> Result<Option<Self>> {
        // These can ask a directory service.
        let user = tokio::task::block_in_place(|| User::from_name(name))?;
        let Some(user) = user else { return Ok(None) };
        let group_name = CString::new(name)?;
        let groups = tokio::task::block_in_place(|| getgrouplist(&group_name, user.gid))?;
        Ok(Some(Self {
            name: user.name,
            uid: user.uid.as_raw(),
            gid: user.gid.as_raw(),
            groups: groups.into_iter().map(|g| g.as_raw()).collect(),
            home: user.dir,
        }))
    }

    /// A command that runs entirely with this account's identity. Privileges are dropped before `exec`, so it is safe
    /// to add variables such as `LD_PRELOAD` from the job's environment.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut c = Command::new(program);
        c.env_clear().env("PATH", DEFAULT_PATH).env("HOME", &self.home);
        c.env("USER", &self.name).env("LOGNAME", &self.name).current_dir("/");
        c.stdin(Stdio::null()).kill_on_drop(true);
        let (uid, gid, groups) = (self.uid, self.gid, self.groups.clone());
        unsafe {
            c.pre_exec(move || {
                if libc::setgroups(groups.len(), groups.as_ptr()) != 0
                    || libc::setgid(gid) != 0
                    || libc::setuid(uid) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        c
    }

    pub fn own(&self, path: &Path) -> io::Result<()> {
        chown(path, Some(self.uid), Some(self.gid))
    }

    /// Runs a fixed script as this account; `args` arrive as positional parameters and are never parsed by the shell.
    async fn script(&self, script: &str, args: &[&OsStr], input: Option<&[u8]>) -> Output {
        run(self.command("/bin/sh").args(["-c", script, "sh"]).args(args), input, HOME_LIMIT).await
    }

    fn ssh_dir(&self) -> PathBuf {
        self.home.join(".ssh")
    }

    pub async fn add_ssh_keys(&self, private: &str, public: &str) -> SshKeys {
        let mut keys = SshKeys::default();
        if private.is_empty() {
            return keys;
        }
        let home = run(self.command("/usr/bin/test").arg("-d").arg(&self.home), None, HOME_LIMIT).await;
        if home.code == 1
            && let Err(e) = std::fs::create_dir_all(&self.home).and_then(|()| self.own(&self.home))
        {
            warn!("Cannot create home directory of {}: {e}", self.name);
        }

        keys.private = self.add_key_file("id_rsa", private, "600").await;
        if !keys.private {
            return keys;
        }
        let mut public = public.trim().to_owned();
        if public.is_empty() {
            let file = self.ssh_dir().join("id_rsa");
            let o = run(self.command("ssh-keygen").args(["-y", "-f"]).arg(file), None, HOME_LIMIT).await;
            if !o.ok() {
                error!("Cannot derive the public key for {}: {}", self.name, o.text());
                return keys;
            }
            public = o.stdout.trim().to_owned();
        }
        keys.public = self.add_key_file("id_rsa.pub", &public, "644").await;
        if keys.public {
            const APPEND: &str = r#"umask 077; f="$1/authorized_keys"
[ ! -e "$f" ] || [ -f "$f" ] || exit
[ ! -s "$f" ] || [ -z "$(tail -c 1 "$f")" ] || echo >> "$f"
cat >> "$f" && chmod 600 "$f""#;
            let o = self.script(APPEND, &[self.ssh_dir().as_os_str()], Some(format!("{public}\n").as_bytes())).await;
            if o.ok() {
                keys.authorized = Some(public);
            } else {
                error!("Cannot authorize the SSH key of {}: {}", self.name, o.text());
            }
        }
        keys
    }

    async fn add_key_file(&self, name: &str, key: &str, mode: &str) -> bool {
        const EXISTS: i32 = 17;
        const CREATE: &str = r#"umask 077; mkdir -p "$1" && chmod 700 "$1" || exit
[ ! -e "$1/$2" ] && [ ! -L "$1/$2" ] || exit 17
set -C; cat > "$1/$2" && chmod "$3" "$1/$2""#;
        let dir = self.ssh_dir();
        let o = self.script(CREATE, &[dir.as_os_str(), name.as_ref(), mode.as_ref()], Some(key.as_bytes())).await;
        match o.code {
            0 => debug!("Created {name} for {}", self.name),
            EXISTS => info!("{} already has {name}, keeping it", self.name),
            _ => error!("Cannot create {name} for {}: {}", self.name, o.text()),
        }
        o.ok()
    }

    pub async fn remove_ssh_keys(&self, keys: &SshKeys) {
        const REMOVE: &str = r#"rm -f "$1/$2""#;
        const REVOKE: &str = r#"umask 077; f="$1/authorized_keys"; [ -f "$f" ] || exit 0
rest="$(grep -vxF -e "$2" "$f")"; if [ -n "$rest" ]; then printf '%s\n' "$rest" > "$f"; else : > "$f"; fi"#;
        let dir = self.ssh_dir();
        let mut results = Vec::new();
        if keys.private {
            results.push(self.script(REMOVE, &[dir.as_os_str(), "id_rsa".as_ref()], None).await);
        }
        if keys.public {
            results.push(self.script(REMOVE, &[dir.as_os_str(), "id_rsa.pub".as_ref()], None).await);
        }
        if let Some(key) = &keys.authorized {
            results.push(self.script(REVOKE, &[dir.as_os_str(), key.as_ref()], None).await);
        }
        for o in results.iter().filter(|o| !o.ok()) {
            warn!("Cannot remove an SSH key of {}: {}", self.name, o.text());
        }
    }
}

/// The account name for a job, or `None` when the job is mapped to root.
pub fn map_user(user: &str, is_admin: bool, map_admin_user: bool, preserve_domain: bool) -> Result<Option<String>> {
    if user.is_empty() || (is_admin && !map_admin_user) || user.eq_ignore_ascii_case(WINDOWS_SYSTEM) {
        return Ok(None);
    }
    let name = if preserve_domain { user } else { user.rsplit('\\').next().unwrap_or(user) };
    // These would be read as an option, a numeric ID or a second field by useradd, sudo, su or chpasswd.
    if name.is_empty()
        || name.starts_with(['-', '+', '~', '#'])
        || name.chars().any(|c| c == ':' || c == '/' || c.is_control())
    {
        bail!("invalid user name {name:?}");
    }
    Ok(Some(if name == "root" { "hpc_faked_root".to_owned() } else { name.to_owned() }))
}

pub async fn ensure(name: &str, password: &str, is_admin: bool) -> Result<Account> {
    let account = match Account::lookup(name)? {
        Some(a) => a,
        None => create(name, password, is_admin).await?,
    };
    if account.uid == 0 {
        bail!("user {name} is an alias of root");
    }
    Ok(account)
}

async fn create(name: &str, password: &str, is_admin: bool) -> Result<Account> {
    const NAME_IN_USE: i32 = 9;
    let o = run(root("useradd").args(["-m", "-s", "/bin/bash", "--", name]), None, LIMIT).await;
    if !o.ok() && o.code != NAME_IN_USE {
        bail!("Create user {name} failed with error code {}: {}", o.code, o.text());
    }
    if o.ok() {
        info!("Created user {name}");
        if !password.is_empty() && !password.contains(['\n', '\r']) {
            let line = format!("{name}:{password}\n");
            let o = run(&mut root("chpasswd"), Some(line.as_bytes()), LIMIT).await;
            if !o.ok() {
                warn!("Cannot set the password of {name}: error code {}", o.code);
            }
        }
        if is_admin {
            let mut o = run(root("usermod").args(["-aG", "sudo", "--", name]), None, LIMIT).await;
            if !o.ok() {
                o = run(root("usermod").args(["-aG", "wheel", "--", name]), None, LIMIT).await;
            }
            if !o.ok() {
                error!("Cannot add {name} to the sudo or wheel group: {}", o.text());
            }
        }
    }
    // A caching name service may keep reporting that the user does not exist for a moment.
    for _ in 0..20 {
        if let Some(account) = Account::lookup(name)? {
            return Ok(account);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    None.with_context(|| format!("user {name} was created but cannot be looked up"))
}

#[cfg(test)]
mod tests {
    use super::map_user;

    #[test]
    fn maps_users() {
        let map = |u, admin, map_admin, domain| map_user(u, admin, map_admin, domain).unwrap();
        assert_eq!(map("", false, false, false), None);
        assert_eq!(map(r"CORP\alice", true, false, false), None);
        assert_eq!(map(r"nt authority\system", false, false, false), None);
        assert_eq!(map(r"CORP\alice", true, true, false).as_deref(), Some("alice"));
        assert_eq!(map(r"CORP\alice", false, false, true).as_deref(), Some(r"CORP\alice"));
        assert_eq!(map(r"CORP\root", false, false, false).as_deref(), Some("hpc_faked_root"));
        for bad in ["#0", "-ofoo", r"CORP\", "a:b", "../x", "a\nb"] {
            assert!(map_user(bad, false, false, false).is_err(), "{bad:?}");
        }
    }
}
