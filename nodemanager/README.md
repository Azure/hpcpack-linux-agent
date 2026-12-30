# Node agent

`nodemanager` runs as root on every Linux compute node and executes jobs for the HPC Pack scheduler.
It ships in two forms, which `build.sh` lays out side by side:

| Form | Installed with | Started by |
| --- | --- | --- |
| Standalone agent | `scripts/setup.py` | `scripts/hpcagent` as a system service |
| Azure VM extension `LinuxNodeAgent2016U1` | `../VMExtension/hpcnodemanager.py` | the extension |

## Building

You only need Docker. The compiler and all libraries are in the [container](Dockerfile) that does the build.

```bash
git submodule update --init
./build.sh                       # or ./build.sh <version> to create the NuGet package too, with .NET 10 or later
docker build --target test .     # formatting, lints and unit tests
tests/run.sh                     # full tests on all supported distributions, or on the given images
```

The agent uses the glibc and OpenSSL of the machine it runs on. OpenSSL 3 and 1.1 have different library names, so
there is one build for each, and the script `nodemanager` starts the one that matches:

| System | OpenSSL |
| --- | --- |
| EL 9, Ubuntu 22.04, Debian 12, SLES 15 SP3 with `libopenssl3`, and later | 3 |
| EL 8, Ubuntu 20.04, SLES 15 SP3 or later with `libopenssl1_1` | 1.1.1 |
| EL 7, Ubuntu 18.04, SLES 15 SP2, and earlier | not supported, as OpenSSL or glibc is too old |

## Releasing

1. Run the *NuGet* workflow with a new version. It builds, tests and pushes `HPCPackLinuxAgent` to Azure Artifacts.
2. Set that version in `Directory.Packages.props` of the HPC Pack repository.

## Security

Anyone who knows the cluster authentication key can run commands as root on every node, and jobs are not trusted.
Keep to these rules when changing the agent:

* No file that contains the key is ever readable by other users, not even for a moment.
* The key is sent to head node services only, never to an address that a job can choose.
* What the agent needs to know to control a task is kept in memory or read from the kernel, never from the
  task folder, which belongs to the job.
* Root does not open, execute or delete anything below a directory that a job can write to, except to remove the
  task folder without following links. `Account::command` runs a program as the user instead.
* Variables from a job's environment are only set after switching to its user.
* Programs are started with a list of arguments, not through a shell.
* All cryptography comes from the OpenSSL of the system, linked dynamically, through the crates `openssl` and
  `native-tls`. Microsoft's SDL (Cryptography.10010) allows neither other libraries, such as ring and aws-lc, nor
  static linking. The build fails if they get in. Support for OpenSSL 1.1 can go once EL 8 is no longer supported.

Jobs that may choose Docker options or volumes can become root on the node. That is how Docker works.

## Source

| File | Contents |
| --- | --- |
| `server.rs` | HTTP endpoint: authentication, dispatching, forwarding to other nodes |
| `protocol.rs` | Requests from the scheduler |
| `executor.rs` | What each request does, and who is told about the end of a task |
| `jobs.rs` | The jobs and tasks on this node |
| `task.rs` | Life of a task, from its preparation to its end |
| `sandbox.rs`, `cgroup.rs`, `docker.rs` | Where a task runs: control groups v1 and v2, containers |
| `launch.rs`, `account.rs` | Task folder, switching to the job user, SSH keys |
| `output.rs` | Output of tasks |
| `reports.rs`, `monitor.rs` | Heartbeat, registration, metrics and hardware description |
| `hosts.rs`, `filter.rs` | `/etc/hosts` entries, execution filters |
| `node.rs`, `net.rs`, `config.rs`, `command.rs`, `logging.rs` | Shared infrastructure |

`Task::run` is the only one that controls a task. It runs the task as one `async` function, `Task::work`, and drops it to
cancel it. `work` therefore adds everything that has to be removed to the `Sandbox` before it creates it. All others send
a request to stop the task and wait for the answer.

What the agent sends and accepts has to stay as it is, down to the names in the JSON, as head nodes of all versions
depend on it.