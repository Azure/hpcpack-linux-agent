//! Jobs and tasks on this node, in the shape the scheduler expects them in heartbeats and responses.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::cgroup::Stats;
use crate::run::{Run, TaskId};

pub struct Task {
    pub job_id: i32,
    pub task_id: i32,
    pub state: Mutex<TaskState>,
}

pub struct TaskState {
    pub requeue: i32,
    pub affinity: Vec<u64>,
    pub exit_code: i32,
    pub exited: bool,
    /// Someone has taken responsibility for reporting the result, so nobody else may.
    pub claimed: bool,
    pub primary: bool,
    pub message: String,
    pub stats: Stats,
    pub run: Option<Arc<Run>>,
}

impl Task {
    fn new(job_id: i32, task_id: i32) -> Self {
        let state = TaskState {
            requeue: 0,
            affinity: Vec::new(),
            exit_code: 0,
            exited: false,
            claimed: false,
            primary: true,
            message: String::new(),
            stats: Stats::default(),
            run: None,
        };
        Self { job_id, task_id, state: Mutex::new(state) }
    }

    pub fn id(&self) -> TaskId {
        TaskId { job: self.job_id, task: self.task_id, requeue: self.state.lock().unwrap().requeue }
    }

    pub fn run(&self) -> Option<Arc<Run>> {
        self.state.lock().unwrap().run.clone()
    }

    pub fn to_json(&self) -> Value {
        let s = self.state.lock().unwrap();
        let pids: Vec<String> = s.stats.pids.iter().map(ToString::to_string).collect();
        json!({
            "TaskId": self.task_id,
            "TaskRequeueCount": s.requeue,
            "ExitCode": s.exit_code,
            "Exited": s.exited,
            "KernelProcessorTime": s.stats.kernel_ms,
            "UserProcessorTime": s.stats.user_ms,
            "WorkingSet": s.stats.working_set_kb,
            "NumberOfProcesses": pids.len(),
            "PrimaryTask": s.primary,
            "Message": s.message,
            "ProcessIds": pids.join(","),
        })
    }
}

type Tasks = BTreeMap<i32, Arc<Task>>;

pub struct Table {
    node: String,
    jobs: Mutex<BTreeMap<i32, Tasks>>,
    /// Tells the scheduler to compare its view of this node with ours.
    resync: AtomicBool,
}

impl Table {
    pub fn new(node: String) -> Self {
        Self { node, jobs: Mutex::default(), resync: AtomicBool::new(true) }
    }

    pub fn request_resync(&self) {
        self.resync.store(true, Ordering::SeqCst);
    }

    /// The heartbeat body, and whether it asks for a resync. That request must be renewed if sending it fails.
    pub fn heartbeat(&self) -> (Value, bool) {
        let resync = self.resync.swap(false, Ordering::SeqCst);
        let jobs = self.jobs.lock().unwrap();
        let jobs: Vec<Value> = jobs.iter().map(|(id, tasks)| job_json(*id, tasks)).collect();
        let body = json!({
            "Availability": 0,
            "JustStarted": resync,
            "MacAddress": "",
            "Name": self.node,
            "Jobs": jobs,
        });
        (body, resync)
    }

    /// The final report on a task. It never lists processes, as the scheduler would go on waiting for them.
    pub fn completion_json(&self, task: &Task) -> Value {
        task.state.lock().unwrap().stats.pids.clear();
        json!({ "JobId": task.job_id, "TaskInfo": task.to_json(), "NodeName": self.node })
    }

    /// Returns the task and whether it is new.
    pub fn add(&self, job_id: i32, task_id: i32, requeue: i32, affinity: &[u64]) -> (Arc<Task>, bool) {
        let mut jobs = self.jobs.lock().unwrap();
        let tasks = jobs.entry(job_id).or_default();
        let is_new = !tasks.contains_key(&task_id);
        let task = tasks.entry(task_id).or_insert_with(|| Arc::new(Task::new(job_id, task_id))).clone();
        let mut state = task.state.lock().unwrap();
        state.requeue = state.requeue.max(requeue);
        state.affinity = affinity.to_vec();
        drop(state);
        (task, is_new)
    }

    pub fn get(&self, job_id: i32, task_id: i32) -> Option<Arc<Task>> {
        self.jobs.lock().unwrap().get(&job_id)?.get(&task_id).cloned()
    }

    pub fn all(&self) -> Vec<Arc<Task>> {
        self.jobs.lock().unwrap().values().flat_map(|t| t.values().cloned()).collect()
    }

    /// Removes this very task, not a later attempt that has taken its place.
    pub fn remove(&self, task: &Arc<Task>) {
        if let Some(tasks) = self.jobs.lock().unwrap().get_mut(&task.job_id)
            && tasks.get(&task.task_id).is_some_and(|t| Arc::ptr_eq(t, task))
        {
            tasks.remove(&task.task_id);
        }
    }

    pub fn remove_job(&self, job_id: i32) -> Option<Tasks> {
        self.jobs.lock().unwrap().remove(&job_id)
    }

    pub fn job_count(&self) -> usize {
        self.jobs.lock().unwrap().len()
    }

    pub fn cores_in_use(&self, cores: usize) -> usize {
        let mut used = vec![0u64; cores.div_ceil(64)];
        for task in self.all() {
            let state = task.state.lock().unwrap();
            if state.affinity.is_empty() {
                return cores;
            }
            used.iter_mut().zip(&state.affinity).for_each(|(u, a)| *u |= a);
        }
        used.iter().map(|u| u.count_ones() as usize).sum::<usize>().min(cores)
    }
}

pub fn job_json(job_id: i32, tasks: &Tasks) -> Value {
    json!({ "JobId": job_id, "Tasks": tasks.values().map(|t| t.to_json()).collect::<Vec<_>>() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_tasks_and_resync_requests() {
        let table = Table::new("NODE".into());
        let (task, is_new) = table.add(1, 2, 3, &[0b11]);
        assert!(is_new);
        assert!(!table.add(1, 2, 3, &[0b11]).1);
        assert_eq!(table.cores_in_use(8), 2);

        task.state.lock().unwrap().stats.pids = vec![7, 8];
        let (body, resync) = table.heartbeat();
        assert!(resync);
        assert_eq!(body["JustStarted"], true);
        assert_eq!(body["Jobs"][0]["Tasks"][0]["TaskRequeueCount"], 3);
        assert_eq!(body["Jobs"][0]["Tasks"][0]["ProcessIds"], "7,8");
        assert_eq!(table.heartbeat().0["JustStarted"], false);
        let report = table.completion_json(&task);
        assert_eq!(
            (&report["TaskInfo"]["NumberOfProcesses"], &report["TaskInfo"]["ProcessIds"]),
            (&json!(0), &json!(""))
        );

        table.remove(&task);
        assert_eq!(table.heartbeat().0["Jobs"], json!([{ "JobId": 1, "Tasks": [] }]));
    }

    #[test]
    fn keeps_a_newer_attempt() {
        let table = Table::new("NODE".into());
        let (old, _) = table.add(1, 2, 0, &[]);
        table.remove(&old);
        let (new, _) = table.add(1, 2, 1, &[]);
        table.remove(&old);
        assert!(Arc::ptr_eq(&table.get(1, 2).unwrap(), &new));
        assert_eq!(table.cores_in_use(4), 4);
    }
}
