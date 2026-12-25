//! Runs the user's `!` shell commands, each watched by its own thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::acp::{Event, Events, ShellExit, ShellUpdate};
use crate::client_io::{TerminalOutput, capture_output, exit_of};

/// The most recent output kept of each command.
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const POLL: Duration = Duration::from_millis(20);
const OUTPUT_INTERVAL: Duration = Duration::from_millis(100);
/// How long a stopped command may take to exit before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// How long to wait for output after the exit; a child left behind can hold the pipes open.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub(super) struct Shells {
    events: Events,
    running: Arc<Mutex<HashMap<u64, Watcher>>>,
}

struct Watcher {
    /// A message, or dropping this, stops the command.
    stop: Sender<()>,
    thread: JoinHandle<()>,
}

impl Shells {
    pub(super) fn new(events: Events) -> Self {
        Self {
            events,
            running: Arc::default(),
        }
    }

    fn running(&self) -> MutexGuard<'_, HashMap<u64, Watcher>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn run(&self, id: u64, command: String, workspace: PathBuf) {
        let mut running = self.running();
        running.retain(|_, watcher| !watcher.thread.is_finished());
        let (stop, stopped) = std::sync::mpsc::channel();
        let events = self.events.clone();
        let spawned = std::thread::Builder::new()
            .name("user-shell".into())
            .spawn(move || watch(id, &command, &workspace, &stopped, &events));
        match spawned {
            Ok(thread) => {
                running.insert(id, Watcher { stop, thread });
            }
            Err(error) => send(&self.events, id, None, Some(Err(error.to_string()))),
        }
    }

    pub(super) fn stop(&self, id: u64) {
        if let Some(watcher) = self.running().get(&id) {
            // The watcher is gone once its command has exited.
            let _ = watcher.stop.send(());
        }
    }

    /// Stop every command and wait until they have exited.
    pub(super) fn finish(&self) {
        // Held to the end, so no command starts in the meantime.
        let mut running = self.running();
        let threads: Vec<_> = running.drain().map(|(_, watcher)| watcher.thread).collect();
        for thread in threads {
            let _ = thread.join();
        }
    }

    /// When the process is asked to exit or its terminal closes, stop every command before the
    /// signal takes effect: in sessions of their own, they would outlive the TUI. This does not
    /// involve the UI thread, which crossterm keeps in an endless read once the terminal is gone.
    #[cfg(unix)]
    pub(super) async fn finish_on_signal(self) {
        use tokio::signal::unix::{SignalKind, signal};

        let (Ok(mut terminate), Ok(mut hangup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
        ) else {
            return;
        };
        let received = tokio::select! {
            _ = terminate.recv() => libc::SIGTERM,
            _ = hangup.recv() => libc::SIGHUP,
        };
        self.finish();
        // SAFETY: Restoring the default action and raising a signal touch no memory of ours.
        unsafe {
            libc::signal(received, libc::SIG_DFL);
            libc::raise(received);
        }
    }
}

/// A running command.
struct Process {
    child: Child,
    #[cfg(windows)]
    job: Job,
}

fn watch(id: u64, command: &str, workspace: &Path, stop: &Receiver<()>, events: &Events) {
    let mut process = match spawn(command, workspace) {
        Ok(process) => process,
        Err(error) => {
            send(events, id, None, Some(Err(error)));
            return;
        }
    };
    let output = Arc::new(Mutex::new(TerminalOutput::new(MAX_OUTPUT_BYTES)));
    let readers = [
        capture_output(process.child.stdout.take(), &output),
        capture_output(process.child.stderr.take(), &output),
    ];
    let mut shown = 0;
    let mut next_output = Instant::now();
    let mut kill_at: Option<Instant> = None;
    let result = loop {
        match process.child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(error) => break Err(error.to_string()),
        }
        if Instant::now() >= next_output {
            let received = output.lock().map_or(shown, |output| output.received());
            if received != shown {
                shown = received;
                send(events, id, Some(&output), None);
            }
            next_output = Instant::now() + OUTPUT_INTERVAL;
        }
        match kill_at {
            Some(deadline) => {
                if Instant::now() >= deadline {
                    kill_tree(&mut process);
                }
                std::thread::sleep(POLL);
            }
            None if stop.recv_timeout(POLL) != Err(RecvTimeoutError::Timeout) => {
                interrupt(&mut process);
                kill_at = Some(Instant::now() + STOP_GRACE);
            }
            None => {}
        }
    };
    if kill_at.is_some() {
        // Children that ignored the stop do not outlive the command they belong to.
        kill_tree(&mut process);
    }
    #[cfg(windows)]
    if kill_at.is_none() {
        // As on Unix, what a finished command left running stays.
        let _ = process.job.limit(0);
    }
    let drained = Instant::now() + DRAIN_GRACE;
    while readers.iter().flatten().any(|reader| !reader.is_finished()) && Instant::now() < drained {
        std::thread::sleep(Duration::from_millis(5));
    }
    let finished = result.map(|status| {
        let exit = exit_of(status);
        match (exit.code, exit.signal) {
            (Some(code), _) => ShellExit::Code(code),
            (None, signal) => ShellExit::Signal(signal.unwrap_or_else(|| "unknown".into())),
        }
    });
    send(events, id, Some(&output), Some(finished));
}

fn send(
    events: &Events,
    id: u64,
    output: Option<&Arc<Mutex<TerminalOutput>>>,
    finished: Option<Result<ShellExit, String>>,
) {
    let (output, truncated) = output
        .and_then(|output| output.lock().ok().map(|mut output| output.snapshot()))
        .unwrap_or_default();
    let _ = events.unbounded_send(Event::Shell {
        id,
        update: ShellUpdate {
            output: plain_text(&output),
            truncated,
            finished,
        },
    });
}

/// `output` as it would read on a terminal: no escape sequences, and only the last state of a
/// line that was redrawn with carriage returns.
fn plain_text(output: &str) -> String {
    let mut text = String::with_capacity(output.len());
    for line in output.split_inclusive('\n') {
        let (line, end) = match line.strip_suffix('\n') {
            Some(line) => (line, "\n"),
            None => (line, ""),
        };
        let line = line.trim_end_matches('\r');
        let line = line.rsplit_once('\r').map_or(line, |(_, last)| last);
        // The stripper drops tabs along with other control characters.
        for (index, part) in line.split('\t').enumerate() {
            if index > 0 {
                text.push('\t');
            }
            text.push_str(&strip_ansi_escapes::strip_str(part));
        }
        text.push_str(end);
    }
    text
}

fn spawn(command: &str, workspace: &Path) -> Result<Process, String> {
    if !workspace.is_dir() {
        return Err(format!(
            "workspace {} is not a directory",
            workspace.display()
        ));
    }
    let start = |mut process: Command| {
        process
            .current_dir(workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    };
    #[cfg(unix)]
    let process = {
        use std::os::unix::process::CommandExt;

        let shell = std::env::var_os("SHELL")
            .map(PathBuf::from)
            .filter(|shell| shell.is_absolute())
            .unwrap_or_else(|| PathBuf::from("/bin/sh"));
        let mut process = Command::new(shell);
        process.arg("-c").arg(command);
        // SAFETY: `setsid` is async-signal-safe, and nothing else runs between fork and exec.
        unsafe {
            // Its own session has no controlling terminal, so a program that would prompt there
            // fails instead of drawing over the TUI or stopping in the background.
            process.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        start(process).map(|child| Process { child })
    };
    #[cfg(windows)]
    let process = {
        use std::os::windows::process::CommandExt;

        let powershell = |program: &str| {
            let mut process = Command::new(program);
            process.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]);
            process.arg(command);
            process.creation_flags(CREATE_NO_WINDOW);
            process
        };
        let started = match start(powershell("pwsh")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                start(powershell("powershell"))
            }
            result => result,
        };
        started.and_then(|mut child| {
            let job = Job::new().and_then(|job| job.assign(&child).map(|()| job));
            match job {
                Ok(job) => Ok(Process { child, job }),
                Err(error) => {
                    let _ = child.kill();
                    Err(error)
                }
            }
        })
    };
    process.map_err(|error| error.to_string())
}

/// Ask the command and its children to exit.
#[cfg(unix)]
fn interrupt(process: &mut Process) {
    signal_group(&process.child, libc::SIGTERM);
}

#[cfg(unix)]
fn kill_tree(process: &mut Process) {
    signal_group(&process.child, libc::SIGKILL);
}

#[cfg(unix)]
fn signal_group(child: &Child, signal: libc::c_int) {
    if let Ok(group) = libc::pid_t::try_from(child.id()) {
        // SAFETY: `killpg` only sends a signal. The command leads this group: its id is reserved
        // until it is reaped, and afterwards for as long as the group has members.
        unsafe {
            libc::killpg(group, signal);
        }
    }
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Windows has no signal that every program honors, so stopping ends the tree at once.
#[cfg(windows)]
fn interrupt(process: &mut Process) {
    kill_tree(process);
}

#[cfg(windows)]
fn kill_tree(process: &mut Process) {
    process.job.terminate();
}

/// The command and its descendants. Windows kills them when the last handle to the job closes,
/// so they do not outlive the TUI even when it crashes or its window is closed.
#[cfg(windows)]
struct Job(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Job {
    fn new() -> std::io::Result<Self> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        // SAFETY: Both arguments are optional; without attributes the handle is not inherited.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: The handle was just created and nothing else owns it.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(handle) });
        job.limit(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
        Ok(job)
    }

    fn limit(&self, flags: u32) -> std::io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = flags;
        // SAFETY: The handle is open, and the pointer and size describe `limits`.
        let set = unsafe {
            SetInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )
        };
        if set == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Children started before this returns are not covered; the shell takes longer to load.
    fn assign(&self, child: &Child) -> std::io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

        // SAFETY: Both handles are open.
        if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), child.as_raw_handle()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn terminate(&self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;

        // SAFETY: The handle is open.
        unsafe {
            TerminateJobObject(self.0.as_raw_handle(), 1);
        }
    }
}
