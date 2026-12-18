//! Git working-tree diff collection for the native `/diff` command.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::acp::DiffOutput;
use crate::highlight::diff::{DetailBlock, DiffEntry};

const MAX_PATHS: usize = 100;
const MAX_TOTAL_LINES: usize = 2_000;
const MAX_UNTRACKED_BYTES: u64 = 128 * 1024;
const BINARY_SAMPLE_BYTES: usize = 8 * 1024;
const DIFF_FLAGS: [&str; 5] = [
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--no-renames",
    "--unified=3",
];

/// Collect staged, unstaged, and untracked changes for the whole worktree containing
/// `workspace`.
pub(super) fn collect(workspace: &Path) -> Result<DiffOutput, String> {
    let workspace = std::path::absolute(workspace)
        .map_err(|error| format!("could not resolve the workspace: {error}"))?;
    let Some(root) = repo_root(&workspace)? else {
        return Ok(message("Not a git repository"));
    };
    let status = run_git(
        &root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ],
    )?;
    if !status.status.success() {
        return Err(git_failure(&status));
    }
    let entries = parse_status(&status.stdout);
    if entries.is_empty() {
        return Ok(message("No working tree changes"));
    }
    let total = entries.len();
    let mut builder = Builder::default();
    for entry in entries.iter().take(MAX_PATHS) {
        builder.add(&root, entry)?;
        if builder.truncated {
            break;
        }
    }
    Ok(builder.finish(total))
}

fn message(summary: &str) -> DiffOutput {
    DiffOutput {
        summary: summary.to_owned(),
        blocks: Vec::new(),
    }
}

fn repo_root(workspace: &Path) -> Result<Option<PathBuf>, String> {
    let output = run_git(workspace, &["rev-parse", "--show-toplevel"])?;
    if output.status.success() {
        let bytes = trim_line_ending(&output.stdout);
        if bytes.is_empty() {
            return Err("git did not report a repository root".into());
        }
        return Ok(Some(path_from_bytes(bytes)));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.to_ascii_lowercase().contains("not a git repository") {
        Ok(None)
    } else {
        Err(git_failure_text(stderr.trim(), output.status.code()))
    }
}

fn trim_line_ending(mut bytes: &[u8]) -> &[u8] {
    if bytes.ends_with(b"\n") {
        bytes = &bytes[..bytes.len() - 1];
    }
    if bytes.ends_with(b"\r") {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

fn git_command(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-c")
        .arg("core.fsmonitor=false")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn run_git(root: &Path, args: &[&str]) -> Result<Output, String> {
    let mut command = git_command(root);
    command.args(args);
    finish_command(root, &mut command)
}

fn git_diff(root: &Path, cached: bool, path: &Path) -> Result<Output, String> {
    let mut command = git_command(root);
    command.arg("diff");
    if cached {
        command.arg("--cached");
    }
    command.args(DIFF_FLAGS).arg("--").arg(path);
    finish_command(root, &mut command)
}

fn finish_command(root: &Path, command: &mut Command) -> Result<Output, String> {
    command.output().map_err(|error| {
        if !root.is_dir() {
            format!("workspace {} is not a directory", root.display())
        } else if error.kind() == io::ErrorKind::NotFound {
            "git is not installed or not on PATH".to_owned()
        } else {
            format!("could not run git: {error}")
        }
    })
}

fn git_failure_text(stderr: &str, code: Option<i32>) -> String {
    if stderr.is_empty() {
        match code {
            Some(code) => format!("git exited with status {code}"),
            None => "git was terminated by a signal".to_owned(),
        }
    } else {
        stderr.to_owned()
    }
}

fn git_failure(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    git_failure_text(stderr.trim(), output.status.code())
}

fn diff_path(
    root: &Path,
    cached: bool,
    path: &Path,
    remaining: usize,
) -> Result<ParsedDiff, String> {
    let output = git_diff(root, cached, path)?;
    if !output.status.success() {
        return Ok(ParsedDiff {
            note: Some(format!("Could not diff: {}", git_failure(&output))),
            ..ParsedDiff::default()
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_diff(&stdout, remaining))
}

struct StatusEntry {
    index: u8,
    worktree: u8,
    path: Vec<u8>,
}

fn parse_status(output: &[u8]) -> Vec<StatusEntry> {
    output
        .split(|byte| *byte == 0)
        .filter_map(|record| {
            if record.len() < 4 || record[2] != b' ' {
                return None;
            }
            let (index, worktree) = (record[0], record[1]);
            if index == b'!' || worktree == b'!' {
                return None;
            }
            Some(StatusEntry {
                index,
                worktree,
                path: record[3..].to_vec(),
            })
        })
        .collect()
}

#[derive(Default)]
struct Builder {
    blocks: Vec<DetailBlock>,
    additions: usize,
    removals: usize,
    lines: usize,
    truncated: bool,
}

impl Builder {
    fn remaining(&self) -> usize {
        MAX_TOTAL_LINES.saturating_sub(self.lines)
    }

    fn push_gap(&mut self) {
        if !self.blocks.is_empty() {
            self.blocks.push(DetailBlock::Gap);
        }
    }

    fn add(&mut self, root: &Path, entry: &StatusEntry) -> Result<(), String> {
        if self.truncated {
            return Ok(());
        }
        let raw = path_from_bytes(&entry.path);
        let display = display_path(&raw);
        if entry.index == b'?' && entry.worktree == b'?' {
            self.add_untracked(root, &raw, &display)?;
            return Ok(());
        }
        if entry.index != b' ' {
            let parsed = diff_path(root, true, &raw, self.remaining())?;
            self.add_section(&display, "staged", parsed);
        }
        if self.truncated || entry.worktree == b' ' {
            return Ok(());
        }
        let parsed = diff_path(root, false, &raw, self.remaining())?;
        self.add_section(&display, "unstaged", parsed);
        Ok(())
    }

    fn add_section(&mut self, display: &str, label: &str, parsed: ParsedDiff) {
        if parsed.rows.is_empty() && parsed.note.is_none() {
            self.truncated |= parsed.truncated;
            return;
        }
        self.additions += parsed.added;
        self.removals += parsed.removed;
        self.lines += parsed.rows.len();
        self.push_gap();
        self.blocks
            .push(DetailBlock::Subheading(format!("{display} · {label}")));
        if !parsed.rows.is_empty() {
            self.blocks.push(DetailBlock::DiffRows {
                path: display.to_owned(),
                rows: parsed.rows,
            });
        }
        if let Some(note) = parsed.note {
            self.blocks.push(DetailBlock::Text(note));
        }
        self.truncated |= parsed.truncated;
    }

    fn add_untracked(&mut self, root: &Path, raw: &Path, display: &str) -> Result<(), String> {
        let path = root.join(raw);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("could not inspect {display}: {error}")),
        };
        let mut rows = Vec::new();
        let mut note = None;
        if metadata.file_type().is_symlink() {
            note = Some("Symbolic link".to_owned());
        } else if !metadata.is_file() {
            note = Some("Not a regular file".to_owned());
        } else if metadata.len() > MAX_UNTRACKED_BYTES {
            note = Some(format!(
                "File too large to display ({} bytes)",
                metadata.len()
            ));
        } else {
            let bytes =
                fs::read(&path).map_err(|error| format!("could not read {display}: {error}"))?;
            if bytes.is_empty() {
                note = Some("Empty file".to_owned());
            } else if is_binary(&bytes) {
                note = Some("Binary file".to_owned());
            } else {
                match String::from_utf8(bytes) {
                    Ok(text) => {
                        let remaining = self.remaining();
                        for line in text.lines() {
                            if rows.len() >= remaining {
                                self.truncated = true;
                                break;
                            }
                            rows.push(DiffEntry::Insert(line.to_owned()));
                        }
                        if rows.is_empty() && !self.truncated {
                            note = Some("Empty file".to_owned());
                        }
                    }
                    Err(_) => note = Some("Binary file".to_owned()),
                }
            }
        }
        if rows.is_empty() && note.is_none() {
            return Ok(());
        }
        self.additions += rows.len();
        self.lines += rows.len();
        self.push_gap();
        self.blocks
            .push(DetailBlock::Subheading(format!("{display} · untracked")));
        if !rows.is_empty() {
            self.blocks.push(DetailBlock::DiffRows {
                path: display.to_owned(),
                rows,
            });
        }
        if let Some(note) = note {
            self.blocks.push(DetailBlock::Text(note));
        }
        Ok(())
    }

    fn finish(mut self, total: usize) -> DiffOutput {
        if self.truncated {
            self.push_gap();
            self.blocks.push(DetailBlock::Text(format!(
                "Diff truncated after {MAX_TOTAL_LINES} lines"
            )));
        }
        if total > MAX_PATHS {
            self.push_gap();
            self.blocks.push(DetailBlock::Text(format!(
                "Showing the first {MAX_PATHS} of {total} changed files"
            )));
        }
        if self.blocks.is_empty() {
            self.blocks
                .push(DetailBlock::Text("No textual changes".into()));
        }
        let files = if total == 1 {
            "1 file changed".to_owned()
        } else {
            format!("{total} files changed")
        };
        DiffOutput {
            summary: format!("{files} · +{} -{}", self.additions, self.removals),
            blocks: self.blocks,
        }
    }
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(BINARY_SAMPLE_BYTES)].contains(&0)
}

#[derive(Default)]
struct ParsedDiff {
    rows: Vec<DiffEntry>,
    added: usize,
    removed: usize,
    note: Option<String>,
    truncated: bool,
}

fn parse_diff(stdout: &str, remaining: usize) -> ParsedDiff {
    let mut parsed = ParsedDiff::default();
    let mut in_hunk = false;
    let mut hunks = 0usize;
    let mut old_mode: Option<String> = None;
    let mut new_mode: Option<String> = None;
    let mut new_file = false;
    let mut deleted_file = false;
    for line in stdout.lines() {
        if let Some(mode) = line.strip_prefix("old mode ") {
            old_mode = Some(mode.trim().to_owned());
            continue;
        }
        if let Some(mode) = line.strip_prefix("new mode ") {
            new_mode = Some(mode.trim().to_owned());
            continue;
        }
        if line.starts_with("new file mode ") {
            new_file = true;
            continue;
        }
        if line.starts_with("deleted file mode ") {
            deleted_file = true;
            continue;
        }
        if line.starts_with("Binary files ") || line == "GIT binary patch" {
            parsed.note = Some("Binary file changed".into());
            continue;
        }
        if line.starts_with("@@@") {
            parsed.note = Some("Unmerged change".into());
            continue;
        }
        if line.starts_with("@@ ") || line == "@@" {
            in_hunk = true;
            if hunks > 0 {
                if parsed.rows.len() >= remaining {
                    parsed.truncated = true;
                    break;
                }
                parsed.rows.push(DiffEntry::Separator);
            }
            hunks += 1;
            continue;
        }
        if !in_hunk {
            continue;
        }
        let Some(prefix) = line.as_bytes().first().copied() else {
            continue;
        };
        if !matches!(prefix, b'+' | b'-' | b' ') {
            continue;
        }
        if parsed.rows.len() >= remaining {
            parsed.truncated = true;
            break;
        }
        match prefix {
            b'+' => {
                parsed.added += 1;
                parsed.rows.push(DiffEntry::Insert(line[1..].to_owned()));
            }
            b'-' => {
                parsed.removed += 1;
                parsed.rows.push(DiffEntry::Delete(line[1..].to_owned()));
            }
            _ => parsed.rows.push(DiffEntry::Context(line[1..].to_owned())),
        }
    }
    if parsed.rows.is_empty() && parsed.note.is_none() {
        parsed.note = if new_file {
            Some("New empty file".into())
        } else if deleted_file {
            Some("Deleted empty file".into())
        } else if old_mode != new_mode && (old_mode.is_some() || new_mode.is_some()) {
            Some(format!(
                "Mode {} → {}",
                old_mode.as_deref().unwrap_or("?"),
                new_mode.as_deref().unwrap_or("?")
            ))
        } else if !stdout.trim().is_empty() {
            Some("No textual changes".into())
        } else {
            None
        };
    }
    parsed
}
