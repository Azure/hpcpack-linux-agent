//! Execution filters: administrator scripts in `filters/` that run as root and can rewrite a request.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use log::info;
use serde_json::Value;

use crate::command::{root, run as run_command};
use crate::protocol::TaskId;

const DIRECTORY: &str = "filters";
/// Filters mount shares and the like, which can take a while.
const LIMIT: Duration = Duration::from_secs(600);

/// A filter that ran but refused the request. The scheduler tells this apart by its status code.
#[derive(Debug)]
pub struct FilterError(String);

impl fmt::Display for FilterError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FilterError {}

pub async fn run(name: &str, id: TaskId, input: Value) -> Result<Value> {
    run_in(Path::new(DIRECTORY), name, id, input).await
}

async fn run_in(directory: &Path, name: &str, id: TaskId, input: Value) -> Result<Value> {
    if !directory.join(name).is_file() {
        return Ok(input);
    }
    info!("{id}: running filter {name}");
    // The request contains the user's password, so it is passed through a pipe rather than a file.
    let mut command = root("/bin/bash");
    command.arg(name).current_dir(directory);
    let output = run_command(&mut command, Some(input.to_string().as_bytes()), LIMIT).await;
    if !output.ok() {
        let message =
            format!("{name}: Filter returned exit code {}, execution message {}", output.code, output.stderr.trim());
        return Err(FilterError(message).into());
    }
    if name == "OnJobEnd.sh" {
        return Ok(input);
    }
    serde_json::from_str(&output.stdout).with_context(|| format!("{name}: the output is not valid JSON"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn rewrites_refuses_or_passes_requests() {
        let dir = std::env::temp_dir().join(format!("nm-filter-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let id = TaskId { job: 1, task: 2, requeue: 0 };
        let run = |body: Value| run_in(&dir, "OnTaskStart.sh", id, body);

        assert_eq!(run(json!({ "a": 1 })).await.unwrap(), json!({ "a": 1 }));
        std::fs::write(dir.join("OnTaskStart.sh"), "sed s/1/2/; echo note >&2").unwrap();
        assert_eq!(run(json!({ "a": 1 })).await.unwrap(), json!({ "a": 2 }));
        std::fs::write(dir.join("OnTaskStart.sh"), "echo refused >&2; exit 5").unwrap();
        let error = run(json!({ "a": 1 })).await.unwrap_err();
        assert!(error.downcast_ref::<FilterError>().unwrap().0.contains("exit code 5, execution message refused"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
