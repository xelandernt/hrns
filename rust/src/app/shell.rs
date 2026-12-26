//! Shell mode: commands the user runs with `!` in the local session workspace.
//!
//! The frontend runs the process; this module owns what the user and the agent see of it. The
//! agent learns about a command only through ordinary prompt text, so any ACP agent works.

use std::collections::HashSet;

use agent_client_protocol::v1::schema::{ToolCallStatus, ToolKind};

use super::picker::Row;
use super::subagent_sessions::ChildSession;
use super::{App, Completion, LocalEffect, QueuedEntry};
use crate::acp::{Action, ShellExit, ShellUpdate, ToolView, short_header};
use crate::attachments::ShellResult;
use crate::highlight::diff::{DetailBlock, sanitize_blocks};
use crate::tool_input::count_label;
use crate::transcript::{BackgroundCommand, Role};

pub(super) const SWITCH_BLOCKED: &str =
    "Stop the shell command or move it to the background (Ctrl+B) first";

/// Output lines a collapsed command shows.
const PREVIEW_LINES: usize = 10;
/// Bytes of output the agent receives from the start and the end of a long result.
const AGENT_HEAD_BYTES: usize = 10_000;
const AGENT_TAIL_BYTES: usize = 20_000;
/// Finished background commands kept for `/shells`, of the user and of the agent each.
const MAX_FINISHED_JOBS: usize = 20;

/// The agent's command that stops one of its background commands.
const STOP_COMMAND: &str = "/stop-shell";
/// Marks a `/shells` row as a command of the agent, before the ID of its tool call.
const AGENT_ROW: &str = "agent:";

const RESULT_PREFIX: &str = "Shell command run by the user: ";
const RESULT_OPEN: &str = "\n<shell-result status=\"";
const RESULT_BODY: &str = "\">\n";
const RESULT_CLOSE: &str = "\n</shell-result>";
/// The closing tag, and how it is written inside output, which must not end the block and pass
/// what follows for the user's own words.
const CLOSING_TAG: &str = "</shell-result";
const ESCAPED_CLOSING_TAG: &str = "&lt;/shell-result";
const EXIT_OK: &str = "exit code 0";
const BACKGROUNDED: &str = "still running in the background";

#[derive(Default)]
pub(super) struct ShellState {
    next_id: u64,
    foreground: Option<u64>,
    jobs: Vec<Job>,
    /// Tool calls of the agent's commands that the user asked to stop.
    stopping_agent: HashSet<String>,
    /// Commands run since launch, oldest first, for completion.
    history: Vec<String>,
}

struct Job {
    id: u64,
    command: String,
    /// The session the command was run in, which receives its result.
    session: Option<String>,
    output: String,
    truncated: bool,
    stopping: bool,
    state: JobState,
}

enum JobState {
    Running,
    Exited(ShellExit),
    Stopped,
    Failed(String),
}

impl ShellState {
    /// Whether a command holds the composer: messages and commands queue behind it.
    pub(super) fn in_foreground(&self) -> bool {
        self.foreground.is_some()
    }

    /// Whether the foreground command still accepts a stop or a move to the background.
    pub(super) fn stoppable(&self) -> bool {
        self.foreground
            .and_then(|id| self.job(id))
            .is_some_and(|job| !job.stopping)
    }

    pub(super) fn running_in_background(&self) -> usize {
        self.background().filter(|job| job.running()).count()
    }

    fn background(&self) -> impl DoubleEndedIterator<Item = &Job> {
        self.jobs
            .iter()
            .filter(|job| self.foreground != Some(job.id))
    }

    fn job(&self, id: u64) -> Option<&Job> {
        self.jobs.iter().find(|job| job.id == id)
    }

    fn job_mut(&mut self, id: u64) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|job| job.id == id)
    }

    fn trim_finished(&mut self) {
        let finished = self.jobs.iter().filter(|job| !job.running()).count();
        let mut excess = finished.saturating_sub(MAX_FINISHED_JOBS);
        self.jobs.retain(|job| {
            let drop = excess > 0 && !job.running();
            excess -= usize::from(drop);
            !drop
        });
    }
}

impl Job {
    fn running(&self) -> bool {
        matches!(self.state, JobState::Running)
    }

    fn status(&self, background: bool) -> String {
        match &self.state {
            JobState::Running if self.stopping => "stopping".into(),
            JobState::Running if background => BACKGROUNDED.into(),
            JobState::Running => "running".into(),
            JobState::Exited(ShellExit::Code(code)) => format!("exit code {code}"),
            JobState::Exited(ShellExit::Signal(signal)) => format!("killed by signal {signal}"),
            JobState::Stopped => "stopped by the user".into(),
            JobState::Failed(error) => format!("could not run: {error}"),
        }
    }

    fn view(&self, background: bool) -> ToolView {
        let status = match self.state {
            JobState::Running => ToolCallStatus::InProgress,
            JobState::Exited(ShellExit::Code(0)) => ToolCallStatus::Completed,
            _ => ToolCallStatus::Failed,
        };
        shell_view(
            &self.command,
            &self.output,
            self.truncated,
            status,
            &self.status(background),
        )
    }

    /// The command and its result as the agent reads them.
    fn result_block(&self, background: bool) -> String {
        // A quote would end the status early when the block is read back from history.
        let status = self.status(background).replace(['"', '\n'], " ");
        format!(
            "{RESULT_PREFIX}{}{RESULT_OPEN}{status}{RESULT_BODY}{}{RESULT_CLOSE}",
            self.command,
            agent_output(&self.output, self.truncated).replace(CLOSING_TAG, ESCAPED_CLOSING_TAG),
        )
    }
}

fn entry_id(id: u64) -> String {
    format!("hrns-user-shell:{id}")
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn shell_view(
    command: &str,
    output: &str,
    truncated: bool,
    status: ToolCallStatus,
    status_text: &str,
) -> ToolView {
    let header = format!("!{command}");
    let output = output.trim_end();
    let total = output.lines().count();
    let hidden = total.saturating_sub(PREVIEW_LINES);
    let summary = match (status_text, output.is_empty()) {
        (EXIT_OK, true) => Some("No output".to_owned()),
        (EXIT_OK, false) => None,
        _ => Some(capitalize(status_text)),
    };
    let mut blocks = Vec::new();
    let mut preview = Vec::new();
    if !output.is_empty() {
        if truncated {
            blocks.push(DetailBlock::Text("… earlier output was dropped".into()));
        }
        blocks.push(DetailBlock::Text(output.to_owned()));
        if hidden > 0 {
            preview.push(DetailBlock::Text(format!(
                "… +{}",
                count_label(hidden, "earlier line", "earlier lines")
            )));
        }
        let tail: Vec<&str> = output.lines().skip(hidden).collect();
        preview.push(DetailBlock::Text(tail.join("\n")));
    }
    sanitize_blocks(&mut blocks);
    sanitize_blocks(&mut preview);
    ToolView {
        header,
        status,
        kind: Some(ToolKind::Execute),
        shell: true,
        background: false,
        subagent: false,
        blocks,
        preview,
        summary,
        total_lines: total,
        // The preview counts the hidden lines itself, above the tail it shows.
        preview_lines: total,
    }
}

/// `output` short enough for a prompt: its start and end, with a marker for what is left out.
fn agent_output(output: &str, truncated: bool) -> String {
    let output = output.trim_end();
    let mut text = String::new();
    if truncated {
        text.push_str("[earlier output omitted]\n");
    }
    if output.is_empty() {
        text.push_str("(no output)");
    } else if output.len() <= AGENT_HEAD_BYTES + AGENT_TAIL_BYTES {
        text.push_str(output);
    } else {
        let mut head = AGENT_HEAD_BYTES;
        while !output.is_char_boundary(head) {
            head -= 1;
        }
        let mut tail = output.len() - AGENT_TAIL_BYTES;
        while !output.is_char_boundary(tail) {
            tail += 1;
        }
        text.push_str(&output[..head]);
        text.push_str(&format!(
            "\n[output truncated: {} bytes omitted]\n",
            tail - head
        ));
        text.push_str(&output[tail..]);
    }
    text
}

/// Read a block written by `Job::result_block` back as the command's view.
fn parse_result(text: &str) -> Option<ToolView> {
    let rest = text
        .strip_prefix(RESULT_PREFIX)?
        .strip_suffix(RESULT_CLOSE)?;
    let (command, rest) = rest.split_once(RESULT_OPEN)?;
    let (status, output) = rest.split_once(RESULT_BODY)?;
    let outcome = if matches!(status, EXIT_OK | BACKGROUNDED) {
        ToolCallStatus::Completed
    } else {
        ToolCallStatus::Failed
    };
    let output = if output == "(no output)" {
        String::new()
    } else {
        output.replace(ESCAPED_CLOSING_TAG, CLOSING_TAG)
    };
    Some(shell_view(command, &output, false, outcome, status))
}

impl App {
    /// Whether a `!` at this point starts a shell command rather than a message.
    pub(super) fn accepts_shell_marker(&self) -> bool {
        cfg!(not(target_family = "wasm")) && self.draft.text().is_empty() && !self.draft.is_shell()
    }

    pub(super) fn enter_shell_mode(&mut self) {
        if self.remote {
            self.command_status = Some("Shell mode is unavailable on remote connections".into());
        } else {
            self.command_status = None;
            self.draft.set_shell(true);
        }
    }

    fn shell_blocker(&self) -> Option<&'static str> {
        if self.remote {
            Some("Shell mode is unavailable on remote connections")
        } else if self.connection_changing() || !self.ready || self.workspace.is_none() {
            Some("Connect before running a shell command")
        } else {
            None
        }
    }

    pub(super) fn submit_shell(&mut self) {
        if let Some(message) = self.shell_blocker() {
            self.transcript.push(Role::Warning, message.into());
            return;
        }
        let command = self.draft.expanded_text().trim().to_owned();
        self.draft.submit();
        self.command_status = None;
        self.shell.history.retain(|previous| *previous != command);
        self.shell.history.push(command.clone());
        self.queue
            .push_back(QueuedEntry::Shell(format!("!{command}")));
        self.flush_queue();
    }

    pub(super) fn start_shell(&mut self, command: &str) {
        let blocker = self.shell_blocker();
        let (None, Some(workspace)) = (blocker, self.workspace.clone()) else {
            self.transcript.push(
                Role::Warning,
                format!("Did not run !{command}: {}", blocker.unwrap_or_default()),
            );
            return;
        };
        self.shell.next_id += 1;
        let id = self.shell.next_id;
        self.shell.jobs.push(Job {
            id,
            command: command.to_owned(),
            session: self.session.clone(),
            output: String::new(),
            truncated: false,
            stopping: false,
            state: JobState::Running,
        });
        self.shell.foreground = Some(id);
        self.show_shell_entry(id);
        self.transcript.follow();
        self.push_local_effect(LocalEffect::RunShell {
            id,
            command: command.to_owned(),
            workspace,
        });
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn shell_stoppable(&self) -> bool {
        self.shell.stoppable()
    }

    pub fn stop_foreground_shell(&mut self) {
        if let Some(id) = self.shell.foreground {
            self.stop_shell(id);
        }
    }

    fn stop_shell(&mut self, id: u64) {
        if let Some(job) = self.shell.job_mut(id)
            && job.running()
            && !job.stopping
        {
            job.stopping = true;
            self.refresh_shell_entry(id);
            self.push_local_effect(LocalEffect::StopShell(id));
        }
    }

    pub(super) fn background_shell(&mut self) {
        let Some(id) = self.shell.foreground.take() else {
            return;
        };
        self.refresh_shell_entry(id);
        self.share_shell_result(id);
        self.command_status = Some("Moved to the background".into());
        self.flush_queue();
    }

    pub(super) fn shell_update(&mut self, id: u64, update: ShellUpdate) {
        let Some(job) = self.shell.job_mut(id) else {
            return;
        };
        job.output = update.output;
        job.truncated = update.truncated;
        let Some(finished) = update.finished else {
            self.refresh_shell_entry(id);
            return;
        };
        job.state = match finished {
            Ok(_) if job.stopping => JobState::Stopped,
            Ok(exit) => JobState::Exited(exit),
            Err(error) => JobState::Failed(error),
        };
        let exited = matches!(job.state, JobState::Exited(_));
        self.refresh_shell_entry(id);
        self.share_shell_result(id);
        let current = self
            .shell
            .job(id)
            .is_some_and(|job| job.session == self.session);
        if self.shell.foreground == Some(id) {
            self.shell.foreground = None;
            self.shell.jobs.retain(|job| job.id != id);
            if exited && current && self.responds_to_shell() {
                let prompt = self.build_text_prompt(String::new());
                // The result stays held for the next message when it cannot be sent now.
                let _ = self.send_prompt(prompt);
            }
        } else {
            self.shell.trim_finished();
            self.command_status = Some("Background command finished · /shells".into());
        }
        self.flush_queue();
    }

    fn responds_to_shell(&self) -> bool {
        // A message already waiting carries the result itself.
        let message_waiting = matches!(
            self.queue.front(),
            Some(QueuedEntry::Prompt(prompt)) if !prompt.text.starts_with('/')
        );
        self.preferences.respond_to_shell_commands
            && self.ready
            && self.status != "Cancelling"
            && !message_waiting
            && self.prompt_setup_message().is_none()
    }

    /// Hold the command's current result for the next message in its session.
    fn share_shell_result(&mut self, id: u64) {
        let background = self.shell.foreground != Some(id);
        let Some(job) = self.shell.job(id) else {
            return;
        };
        let block = ShellResult {
            id,
            text: job.result_block(background),
        };
        if job.session == self.session {
            self.shell_context.push(block);
        } else if let Some(session) = &job.session
            && let Some(input) = self.session_inputs.get_mut(session)
        {
            input.shell_context.push(block);
        }
    }

    fn show_shell_entry(&mut self, id: u64) {
        if let Some(job) = self.shell.job(id) {
            let view = job.view(self.shell.foreground != Some(id));
            self.transcript.user_shell(entry_id(id), view);
        }
    }

    /// Update the command's transcript entry. A session replay drops the entry; the foreground
    /// command gets it back once the replay is over.
    fn refresh_shell_entry(&mut self, id: u64) {
        let restore = self.shell.foreground == Some(id) && !self.transcript.replaying();
        if restore || self.transcript.has_tool(&entry_id(id)) {
            self.show_shell_entry(id);
        }
    }

    /// Show a user-message chunk that carries a shell result as the command it came from.
    /// Returns `false` when the chunk is ordinary text.
    pub(super) fn show_shell_chunk(&mut self, text: &str, message_id: Option<&str>) -> bool {
        let Some(view) = parse_result(text) else {
            return false;
        };
        if !self.transcript.replaying() {
            let own = self
                .pending_prompts
                .iter()
                .any(|prompt| prompt.context.iter().any(|result| result.text == text));
            if message_id.is_some() {
                self.consume_pending_echo(message_id);
            }
            if own {
                // This client ran the command and showed it no later than it sent the result.
                return true;
            }
        }
        self.shell.next_id += 1;
        self.transcript
            .user_shell(entry_id(self.shell.next_id), view);
        true
    }

    /// Show the commands behind `results` that a session replay dropped from the transcript, so
    /// the user sees everything the agent does.
    pub(super) fn restore_shell_entries(&mut self, results: &[ShellResult]) {
        // A command can have two results: its move to the background, and its end.
        let missing: Vec<_> = results
            .iter()
            .filter(|result| !self.transcript.has_tool(&entry_id(result.id)))
            .collect();
        for result in missing {
            if let Some(view) = parse_result(&result.text) {
                self.transcript.user_shell(entry_id(result.id), view);
            }
        }
    }

    /// Drop the results held for a session the chat is leaving for good.
    pub(super) fn clear_shell_context(&mut self) {
        if !self.shell_context.is_empty() {
            self.shell_context.clear();
            self.transcript.push(
                Role::Note,
                "Cleared shell command output the previous session's agent had not seen".into(),
            );
        }
    }

    /// Drop what belongs to the workspace the chat is leaving.
    pub(super) fn clear_shell_for_connection(&mut self) {
        self.clear_shell_context();
        let queued = self.queue.len();
        self.queue
            .retain(|entry| !matches!(entry, QueuedEntry::Shell(_)));
        if self.queue.len() < queued {
            self.transcript.push(
                Role::Note,
                "Cleared queued shell commands for the previous connection".into(),
            );
        }
    }

    /// The agent's background commands, with the subagent that ran each, if any. Newest first.
    fn agent_shells(&self) -> impl Iterator<Item = (Option<&ChildSession>, BackgroundCommand<'_>)> {
        let children = self.child_sessions.iter().rev().flat_map(|child| {
            child
                .transcript
                .background_commands()
                .rev()
                .map(move |command| (Some(child), command))
        });
        self.transcript
            .background_commands()
            .rev()
            .map(|command| (None, command))
            .chain(children)
    }

    /// Commands of the user and the agent that run in the background.
    pub(super) fn background_shells(&self) -> usize {
        let agent = self
            .agent_shells()
            .filter(|(_, command)| command.running())
            .count();
        self.shell.running_in_background() + agent
    }

    pub(super) fn shell_picker_rows(&self) -> Vec<Row> {
        let mut finished = 0;
        // Rows keep their order when a command ends, so the selection stays on the same one.
        let agent = self
            .agent_shells()
            .filter(|(_, command)| {
                finished += usize::from(!command.running());
                command.running() || finished <= MAX_FINISHED_JOBS
            })
            .map(|(child, command)| Row {
                value: format!("{AGENT_ROW}{}", command.id),
                label: command.header.to_owned(),
                detail: format!(
                    "{} · {}",
                    if command.running() && self.shell.stopping_agent.contains(command.id) {
                        "Stopping".into()
                    } else {
                        capitalize(crate::acp::status_label(command.status))
                    },
                    child.map_or("agent", |child| child.title.as_str()),
                ),
                active: false,
                session: None,
            });
        let user = self.shell.background().rev().map(|job| Row {
            value: job.id.to_string(),
            label: short_header(&job.command).unwrap_or_else(|| job.command.clone()),
            detail: if job.running() && !job.stopping {
                "Running".into()
            } else {
                capitalize(&job.status(true))
            },
            active: false,
            session: None,
        });
        user.chain(agent).collect()
    }

    pub(super) fn view_shell(&mut self, value: &str) {
        if let Some(id) = value.strip_prefix(AGENT_ROW) {
            self.view_agent_shell(id);
            return;
        }
        let Ok(id) = value.parse() else { return };
        self.show_shell_entry(id);
        self.transcript.reveal_tool(&entry_id(id));
    }

    fn view_agent_shell(&mut self, id: &str) {
        if self.transcript.reveal_tool(id) {
            return;
        }
        let child = self
            .agent_shells()
            .find(|(_, command)| command.id == id)
            .and_then(|(child, _)| child)
            .map(|child| child.session_id.clone());
        if let Some(child) = child
            && self.child_sessions.open(&child)
            && let Some(child) = self.child_sessions.active_view_mut()
        {
            child.transcript.reveal_tool(id);
        }
    }

    fn stop_agent_shell(&mut self, id: &str) {
        let running = self
            .agent_shells()
            .any(|(_, command)| command.id == id && command.running());
        if !running {
            return;
        }
        if !self.ready || self.agent_command(STOP_COMMAND).is_none() {
            self.command_status = Some("The agent does not let you stop this command".into());
            return;
        }
        let action = Action::StopAgentShell {
            prompt: format!("{STOP_COMMAND} {id}"),
        };
        if self.actions.unbounded_send(action).is_ok() {
            self.shell.stopping_agent.insert(id.to_owned());
        }
    }

    pub(super) fn stop_background_shell(&mut self, value: &str) {
        if let Some(id) = value.strip_prefix(AGENT_ROW) {
            self.stop_agent_shell(id);
            return;
        }
        if let Ok(id) = value.parse() {
            self.stop_shell(id);
        }
    }

    /// Suggest paths for a last word that contains a slash, and earlier commands otherwise.
    pub(super) fn shell_completion(&self) -> Option<Completion> {
        let text = self.draft.text();
        if text.trim().is_empty() || text.contains('\n') || self.draft.cursor() != text.len() {
            return None;
        }
        #[cfg(not(target_family = "wasm"))]
        if let Some(completion) = self.shell_path_completion(text) {
            return Some(completion);
        }
        let items: Vec<_> = self
            .shell
            .history
            .iter()
            .rev()
            .filter(|command| {
                command.starts_with(text) && *command != text && !command.contains('\n')
            })
            .map(|command| super::Suggestion {
                insert: command.clone(),
                description: String::new(),
                kind: super::SuggestionKind::LocalCommand,
            })
            .collect();
        (!items.is_empty()).then_some(Completion {
            items,
            selected: 0,
            replace_from: 0,
            file: None,
        })
    }

    #[cfg(not(target_family = "wasm"))]
    fn shell_path_completion(&self, text: &str) -> Option<Completion> {
        const MAX_PATHS: usize = 50;

        let start = super::completion::last_token_start(text)?;
        let (directory, prefix) = text[start..].rsplit_once('/')?;
        let root = match directory.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => directories::BaseDirs::new()?
                .home_dir()
                .join(rest.trim_start_matches('/')),
            _ => self.workspace.as_ref()?.join(format!("{directory}/")),
        };
        let mut items: Vec<_> = std::fs::read_dir(root)
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                if !name.starts_with(prefix) || (name.starts_with('.') && !prefix.starts_with('.'))
                {
                    return None;
                }
                let name = shell_word(&name)?;
                let suffix = if entry.path().is_dir() { "/" } else { "" };
                Some(super::Suggestion {
                    insert: format!("{directory}/{name}{suffix}"),
                    description: String::new(),
                    kind: super::SuggestionKind::File,
                })
            })
            .filter(|item| item.insert != text[start..])
            .collect();
        items.sort_unstable_by(|a, b| a.insert.cmp(&b.insert));
        items.truncate(MAX_PATHS);
        (!items.is_empty()).then_some(Completion {
            items,
            selected: 0,
            replace_from: start,
            file: None,
        })
    }
}

/// Escape a file name for the shell, or `None` when it has no safe spelling.
#[cfg(not(target_family = "wasm"))]
fn shell_word(name: &str) -> Option<String> {
    let plain = |ch: char| ch.is_alphanumeric() || "._-+@%,:=".contains(ch);
    if name.chars().all(plain) {
        return Some(name.to_owned());
    }
    if cfg!(windows) || name.chars().any(char::is_control) {
        return None;
    }
    let mut word = String::with_capacity(name.len() + 4);
    for ch in name.chars() {
        if !plain(ch) {
            word.push('\\');
        }
        word.push(ch);
    }
    Some(word)
}
