//! Running external programs with explicit argument vectors and a clean environment.

use std::ffi::OsStr;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::time::Duration;

use log::debug;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Exit code reported when a program cannot be started or does not finish in time.
pub const NOT_RUN: i32 = 174;

/// Some programs run on behalf of a job, which must not be able to exhaust the memory of the agent.
const MAX_OUTPUT: u64 = 4 * 1024 * 1024;

pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == 0
    }

    pub fn text(&self) -> String {
        format!("{}{}", self.stdout, self.stderr).trim().to_owned()
    }
}

/// A command run as root. Nothing from a job's environment may ever be added to it.
pub fn root(program: impl AsRef<OsStr>) -> Command {
    let mut c = Command::new(program);
    c.env_clear().env("PATH", DEFAULT_PATH).env("HOME", "/root").env("LC_ALL", "C");
    c.stdin(Stdio::null()).kill_on_drop(true);
    c
}

pub async fn run(command: &mut Command, input: Option<&[u8]>, limit: Duration) -> Output {
    let program = command.as_std().get_program().to_string_lossy().into_owned();
    let failed = |stderr| Output { code: NOT_RUN, stdout: String::new(), stderr };
    let output = match tokio::time::timeout(limit, collect(command, input)).await {
        Ok(Ok(o)) => Output {
            code: o.status.code().unwrap_or_else(|| 128 + o.status.signal().unwrap_or(0)),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        },
        Ok(Err(e)) => failed(format!("{program}: {e}")),
        Err(_) => failed(format!("{program} timed out")),
    };
    debug!("{program} exited with {}", output.code);
    output
}

async fn collect(command: &mut Command, input: Option<&[u8]>) -> io::Result<std::process::Output> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn()?;
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let feed = async {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            // The program may legitimately exit without reading its input.
            let _ = stdin.write_all(input).await;
        }
        Ok(())
    };
    let ((), stdout, stderr) = tokio::try_join!(feed, read(stdout), read(stderr))?;
    Ok(std::process::Output { status: child.wait().await?, stdout, stderr })
}

/// Fails when there is too much output, which makes the caller drop and thereby kill the program.
async fn read(pipe: Option<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    if let Some(pipe) = pipe {
        pipe.take(MAX_OUTPUT + 1).read_to_end(&mut data).await?;
    }
    if data.len() as u64 > MAX_OUTPUT { Err(io::Error::other("too much output")) } else { Ok(data) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn limits_time_and_output() {
        let second = Duration::from_secs(1);
        let o = run(root("cat").arg("-"), Some(b"text"), second).await;
        assert_eq!((o.code, o.stdout.as_str()), (0, "text"));
        let o = run(&mut root("yes"), None, 20 * second).await;
        assert!(o.code == NOT_RUN && o.stderr.contains("too much output"), "{}", o.stderr);
        let o = run(root("sleep").arg("9"), None, second / 10).await;
        assert!(o.code == NOT_RUN && o.stderr.contains("timed out"), "{}", o.stderr);
    }
}
