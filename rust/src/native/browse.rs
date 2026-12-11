//! The Agents view's browsing connection.
//!
//! Selecting another profile's tab opens a second, list-only ACP connection beside the chat
//! connection, so its sessions can be browsed without leaving the current chat. Only one
//! browsing connection exists at a time; opening another tab or closing the view ends it.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::ByteStreams;
use futures::channel::{mpsc, oneshot};
use futures::{FutureExt, StreamExt, select_biased};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use super::connect::{
    Process, Target, local_endpoint, open_websocket, over_websocket, websocket_request,
};
use super::profiles::{Endpoint, Resolver, spawn_resolver};
use crate::acp::{self, Browse, BrowseInfo, BrowsePage, Event, Events, ProfileId};

/// How many trailing lines of a browsed agent's standard error are kept for its error message.
const STDERR_LINES: usize = 20;

/// Serve browse requests until the sender closes. Requests are handled in order, so a newer
/// `Open` or a `Close` always supersedes the connection, or the profile lookup, before it.
pub(super) async fn run(
    mut requests: mpsc::UnboundedReceiver<Browse>,
    events: Events,
    resolver: Resolver,
) {
    let mut next = requests.next().await;
    loop {
        let Some(request) = next else { return };
        let Browse::Open {
            generation,
            profile,
        } = request
        else {
            next = requests.next().await;
            continue;
        };
        let (pages, page_receiver) = mpsc::unbounded();
        let connection = open(
            &resolver,
            profile,
            generation,
            page_receiver,
            events.clone(),
        )
        .fuse();
        futures::pin_mut!(connection);
        next = loop {
            select_biased! {
                request = requests.next() => match request {
                    Some(Browse::List { generation: current, request_id, cursor }) => {
                        if current == generation {
                            let _ = pages.unbounded_send(BrowsePage { request_id, cursor });
                        }
                    }
                    other => break other,
                },
                result = connection => {
                    let error = result
                        .err()
                        .unwrap_or_else(|| "The agent closed the connection".into());
                    let _ = events.unbounded_send(Event::BrowseFailed { generation, error });
                    break requests.next().await;
                }
            }
        };
    }
}

async fn open(
    resolver: &Resolver,
    profile: ProfileId,
    generation: u64,
    pages: mpsc::UnboundedReceiver<BrowsePage>,
    events: Events,
) -> Result<(), String> {
    // Reading a keychain secret may wait for the user. A detached thread keeps that from
    // holding up the chat, and nothing waits for it: when this browse is superseded or the
    // TUI quits, its answer is simply dropped.
    let endpoint = {
        let resolver = resolver.clone();
        let (answer, resolved) = oneshot::channel();
        spawn_resolver(
            move || resolver.resolve(&profile),
            move |endpoint| {
                let _ = answer.send(endpoint);
            },
        )
        .map_err(|error| format!("Could not read the profile: {error}"))?;
        resolved.await.map_err(|_| "Could not read the profile")??
    };
    serve(&endpoint, generation, pages, events).await
}

async fn serve(
    endpoint: &Endpoint,
    generation: u64,
    pages: mpsc::UnboundedReceiver<BrowsePage>,
    events: Events,
) -> Result<(), String> {
    let info = BrowseInfo {
        managed_sessions: !matches!(endpoint.target, Target::Stdio(_)),
        workspace: endpoint.workspace.clone(),
        remote: matches!(endpoint.target, Target::Remote { .. }),
    };
    match &endpoint.target {
        Target::Local(process) => {
            let (url, token, _) = local_endpoint(process).await?;
            let ws = open_websocket(websocket_request(&url, Some(&token))?).await?;
            over_websocket(ws, |transport| {
                acp::browse(transport, generation, pages, events, info)
            })
            .await
        }
        Target::Remote { url, token } => {
            let ws = open_websocket(websocket_request(url, token.as_deref())?).await?;
            over_websocket(ws, |transport| {
                acp::browse(transport, generation, pages, events, info)
            })
            .await
        }
        Target::Stdio(process) => {
            let mut child = Child::spawn(process, &endpoint.workspace)?;
            let (stdin, stdout) = child.pipes()?;
            let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
            let result = acp::browse(transport, generation, pages, events, info).await;
            match result {
                Ok(()) => Ok(()),
                Err(error) => Err(child.explain(acp::request_error(&error)).await),
            }
        }
    }
}

/// A stdio agent started for browsing. Dropping it ends the agent and every process it
/// started, so launcher wrappers such as `npx` do not leave the real agent running.
struct Child {
    /// Taken when the agent is terminated.
    child: Option<tokio::process::Child>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    stderr_reader: Option<tokio::task::JoinHandle<()>>,
}

impl Child {
    fn spawn(process: &Process, cwd: &Path) -> Result<Self, String> {
        if !cwd.is_dir() {
            return Err(format!(
                "The working directory {} does not exist",
                cwd.display()
            ));
        }
        let mut command = tokio::process::Command::new(&process.command);
        command
            .args(&process.args)
            .envs(&process.env)
            .current_dir(cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // On Windows `terminate_tree` ends the agent with its tree; elsewhere the agent itself
        // is killed when its handle drops.
        #[cfg(not(windows))]
        command.kill_on_drop(true);
        // Lead a new process group, so the whole tree can be signalled.
        #[cfg(unix)]
        command.process_group(0);
        // CREATE_NO_WINDOW: a console agent must not open a window of its own.
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let mut child = command
            .spawn()
            .map_err(|error| format!("Could not start {}: {error}", process.command))?;
        let stderr = Arc::new(Mutex::new(VecDeque::new()));
        let stderr_reader = child.stderr.take().map(|pipe| {
            let lines = Arc::clone(&stderr);
            tokio::spawn(async move {
                let mut reader = BufReader::new(pipe).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    if let Ok(mut lines) = lines.lock() {
                        if lines.len() == STDERR_LINES {
                            lines.pop_front();
                        }
                        lines.push_back(line);
                    }
                }
            })
        });
        Ok(Self {
            child: Some(child),
            stderr,
            stderr_reader,
        })
    }

    fn pipes(
        &mut self,
    ) -> Result<(tokio::process::ChildStdin, tokio::process::ChildStdout), String> {
        let child = self.child.as_mut().ok_or("The agent is not running")?;
        let stdin = child
            .stdin
            .take()
            .ok_or("The agent's input is unavailable")?;
        let stdout = child
            .stdout
            .take()
            .ok_or("The agent's output is unavailable")?;
        Ok((stdin, stdout))
    }

    /// Add what the agent last wrote to standard error to a connection error, since an agent
    /// that fails at startup usually says why there.
    async fn explain(&mut self, error: String) -> String {
        if let Some(reader) = &mut self.stderr_reader {
            // The agent has usually exited; give its last output a moment to arrive.
            let _ = tokio::time::timeout(Duration::from_millis(300), reader).await;
        }
        let last = self.stderr.lock().ok().and_then(|lines| {
            lines
                .iter()
                .rev()
                .find(|line| !line.trim().is_empty())
                .map(|line| line.trim().to_owned())
        });
        match last {
            Some(line) => format!("{error}: {line}"),
            None => error,
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if let Some(reader) = self.stderr_reader.take() {
            reader.abort();
        }
        if let Some(child) = self.child.take() {
            terminate_tree(child);
        }
    }
}

/// Signals still to be sent to browsed agents' trees. The process joins them before it exits,
/// so a tree is not left running because the TUI quit right after leaving a tab.
static TERMINATIONS: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(Vec::new());

fn defer_termination(work: impl FnOnce() + Send + 'static) {
    let handle = std::thread::spawn(work);
    if let Ok(mut pending) = TERMINATIONS.lock() {
        pending.retain(|handle| !handle.is_finished());
        pending.push(handle);
    }
}

/// Wait for every pending termination; called once the worker has stopped.
pub(super) fn finish_terminations() {
    let pending = TERMINATIONS
        .lock()
        .map(|mut pending| std::mem::take(&mut *pending))
        .unwrap_or_default();
    for handle in pending {
        let _ = handle.join();
    }
}

/// End the process tree an agent leads: SIGTERM to the whole group, then SIGKILL to whatever
/// is left after two seconds. The thread holds the agent until it has exited and reaps it, so
/// the agent gets the same grace as its children and no zombie keeps the group alive.
#[cfg(unix)]
fn terminate_tree(mut child: tokio::process::Child) {
    let Some(group) = child.id().and_then(|pid| i32::try_from(pid).ok()) else {
        return;
    };
    // SAFETY: `killpg` only sends a signal. The agent is not reaped yet, so its id, which is
    // the group's, cannot have been reused.
    unsafe {
        libc::killpg(group, libc::SIGTERM);
    }
    defer_termination(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while group_alive(&mut child, group) {
            if std::time::Instant::now() >= deadline {
                // SAFETY: the group was checked just now; while the agent is unreaped its id
                // stays reserved, and once it is reaped the check above saw live members.
                unsafe {
                    libc::killpg(group, libc::SIGKILL);
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Reap the agent, so dropping its handle has nothing left to kill.
        for _ in 0..40 {
            if !matches!(child.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
}

/// Whether the agent's process group still has members, reaping the agent once it exited.
#[cfg(unix)]
fn group_alive(child: &mut tokio::process::Child, group: i32) -> bool {
    // An unreaped agent keeps the group's id reserved, so it is alive in that sense too.
    matches!(child.try_wait(), Ok(None))
        // SAFETY: signal 0 only checks whether the group has members.
        || unsafe { libc::killpg(group, 0) } == 0
}

/// End the process tree an agent leads, off the worker so the chat connection does not wait.
/// The thread holds the agent's handle until `taskkill` has walked the tree, so its id cannot
/// be reused meanwhile.
#[cfg(windows)]
fn terminate_tree(mut child: tokio::process::Child) {
    use std::os::windows::process::CommandExt;

    defer_termination(move || {
        if let Some(pid) = child.id() {
            let _ = std::process::Command::new("taskkill")
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(0x0800_0000)
                .status();
        }
        let _ = child.start_kill();
    });
}

#[cfg(not(any(unix, windows)))]
fn terminate_tree(child: tokio::process::Child) {
    drop(child);
}
