//! Requests from the scheduler. The head node decides what they look like, so nothing here may change.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Deserializer};

/// One attempt to run a task. The scheduler counts up `requeue` when it starts the task again.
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

/// `startjobandtask` and `starttask`: a .NET tuple, of which the latter only has the first two items.
#[derive(Deserialize)]
pub struct Start {
    #[serde(rename = "m_Item1")]
    target: Target,
    #[serde(rename = "m_Item2")]
    pub info: StartInfo,
    #[serde(rename = "m_Item3", default, deserialize_with = "null_as_default")]
    pub user: String,
    #[serde(rename = "m_Item4", default, deserialize_with = "null_as_default")]
    pub password: String,
    #[serde(rename = "m_Item5", default, deserialize_with = "null_as_default")]
    pub private_key: String,
    #[serde(rename = "m_Item6", default, deserialize_with = "null_as_default")]
    pub public_key: String,
}

impl Start {
    pub fn id(&self) -> TaskId {
        TaskId { job: self.target.job, task: self.target.task, requeue: self.info.requeue }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartInfo {
    #[serde(rename = "taskRequeueCount")]
    requeue: i32,
    #[serde(default, deserialize_with = "null_as_default")]
    pub command_line: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub stdin: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub stdout: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub stderr: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub working_directory: String,
    #[serde(default, deserialize_with = "masks")]
    pub affinity: Vec<u64>,
    #[serde(rename = "environmentVariables", default, deserialize_with = "variables")]
    pub env: BTreeMap<String, String>,
}

impl StartInfo {
    pub fn env(&self, name: &str) -> &str {
        self.env.get(name).map(String::as_str).unwrap_or_default()
    }

    /// Whether a variable is set to `1`.
    pub fn flag(&self, name: &str) -> bool {
        self.env(name) == "1"
    }
}

/// `peektaskoutput`
#[derive(Deserialize)]
pub struct Target {
    #[serde(rename = "JobId")]
    pub job: i32,
    #[serde(rename = "TaskId")]
    pub task: i32,
}

#[derive(Deserialize)]
pub struct EndTask {
    #[serde(flatten)]
    pub target: Target,
    #[serde(rename = "TaskCancelGracePeriod")]
    pub grace_seconds: i32,
}

#[derive(Deserialize)]
pub struct EndJob {
    #[serde(rename = "JobId")]
    pub job: i32,
}

fn null_as_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(d: D) -> Result<T, D::Error> {
    Ok(Option::deserialize(d)?.unwrap_or_default())
}

/// Core masks are unsigned, but the scheduler writes them as signed numbers.
fn masks<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u64>, D::Error> {
    let masks: Option<Vec<i128>> = Option::deserialize(d)?;
    Ok(masks.unwrap_or_default().into_iter().map(|mask| mask as u64).collect())
}

fn variables<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, String>, D::Error> {
    let variables: Option<BTreeMap<String, Option<String>>> = Option::deserialize(d)?;
    Ok(variables.unwrap_or_default().into_iter().map(|(name, value)| (name, value.unwrap_or_default())).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_what_the_scheduler_sends() {
        let start = Start::deserialize(json!({
            "m_Item1": { "JobId": 1, "ResIds": [5], "TaskId": 2 },
            "m_Item2": {
                "affinity": [-1, i64::MIN, 1, u64::MAX], "commandLine": "hostname", "stdin": null, "taskRequeueCount": 3,
                "environmentVariables": { "A": "b", "N": null },
            },
            "m_Item3": "CORP\\alice", "m_Item4": null,
        }));
        let start = start.unwrap();
        assert_eq!(start.id().to_string(), "Job 1, Task 2.3");
        assert_eq!(start.info.affinity, [u64::MAX, 1 << 63, 1, u64::MAX]);
        assert_eq!((start.info.command_line.as_str(), start.info.stdin.as_str()), ("hostname", ""));
        assert_eq!((start.info.env["A"].as_str(), start.info.env["N"].as_str()), ("b", ""));
        assert_eq!((start.user.as_str(), start.password.as_str(), start.public_key.as_str()), ("CORP\\alice", "", ""));

        let nulls = json!({
            "m_Item1": { "JobId": 1, "TaskId": 2 },
            "m_Item2": { "affinity": null, "environmentVariables": null, "taskRequeueCount": 0 },
        });
        assert!(Start::deserialize(nulls).is_ok());
        let end = EndTask::deserialize(json!({ "JobId": 1, "TaskId": 2, "TaskCancelGracePeriod": 5 })).unwrap();
        assert_eq!((end.target.job, end.target.task, end.grace_seconds), (1, 2, 5));
    }
}
