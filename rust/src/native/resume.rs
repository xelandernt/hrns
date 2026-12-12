//! The launcher command line that reopens a session, printed when the terminal quits.

use std::borrow::Cow;
use std::env;
use std::path::{Path, PathBuf};

use super::connect::Target;
use crate::acp::ProfileId;

/// The configuration file a resume command has to name: one the launcher was given that
/// `HRNS_CONFIG_FILE` would not select again in the user's shell.
pub(super) fn config(config_path: Option<&Path>) -> Option<&Path> {
    let selected = env::var_os("HRNS_CONFIG_FILE")
        .and_then(|path| std::path::absolute(PathBuf::from(path)).ok());
    config_path.filter(|path| selected.as_deref() != Some(*path))
}

/// The `hrns` command line that reopens `session` on the connection it belongs to, or `None`
/// when the launcher has no spelling for that connection.
///
/// The connection is always named, because a bare `hrns --session` goes to whichever
/// connection was used last. No secret is part of the line: a token is left out, and so is
/// whatever part of an endpoint may hold one.
///
/// The session and its workspace come from the agent, so a line holding a control character
/// is not printed: it could redraw the terminal to show another command than the one built.
/// Neither is a line with a word that no quoting spells the same way in every shell.
pub(super) fn command(
    profile: &ProfileId,
    target: &Target,
    session: &str,
    workspace: &Path,
    config: Option<&Path>,
) -> Option<String> {
    let mut words: Vec<Cow<'_, str>> = vec!["hrns".into()];
    if let Some(config) = config {
        words.extend(["--config".into(), quote(config.to_str()?)?]);
    }
    let mut agent = None;
    match (profile, target) {
        (ProfileId::Builtin, _) => words.push("--local".into()),
        (ProfileId::Saved(name), _) => words.extend(["--profile".into(), quote(name)?]),
        (ProfileId::AdHoc(_), Target::Remote { url, .. }) => {
            let server = quote(&without_credentials(url))?.into_owned();
            words.extend(["--server".into(), server.into()]);
        }
        (ProfileId::AdHoc(_), Target::Stdio(process)) => {
            words.push("--stdio".into());
            agent = Some(process);
        }
        (ProfileId::AdHoc(_), Target::Local(_)) => return None,
    }
    if matches!(target, Target::Stdio(_)) {
        // The launcher starts a stdio agent where it is run, so the workspace is spelled out.
        words.extend(["--cwd".into(), quote(workspace.to_str()?)?]);
    }
    words.extend(["--session".into(), quote(session)?]);
    if let Some(process) = agent {
        words.extend(["--".into(), quote(&process.command)?]);
        for arg in &process.args {
            words.push(quote(arg)?);
        }
    }
    let line = words.join(" ");
    (!line.contains(char::is_control)).then_some(line)
}

/// `url` without the parts that may hold a credential: user information, query and fragment.
fn without_credentials(url: &str) -> Cow<'_, str> {
    let url = &url[..url.find(['?', '#']).unwrap_or(url.len())];
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.into();
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    match authority.rsplit_once('@') {
        Some((_, host)) => format!("{scheme}://{host}{path}").into(),
        None => url.into(),
    }
}

/// Spell `word` so that POSIX shells, fish, PowerShell and `cmd.exe` all read it as that one
/// literal word, or `None` when no spelling does.
fn quote(word: &str) -> Option<Cow<'_, str>> {
    // No shell gives these a meaning. zsh expands a leading `=`, and PowerShell splits a word
    // that starts with `-` at `.` and `:`.
    let inert = |byte: u8| byte.is_ascii_alphanumeric() || b"-_".contains(&byte);
    let bare = match word.as_bytes() {
        [] | [b'=', ..] => false,
        [b'-', ..] => word.bytes().all(inert),
        _ => word
            .bytes()
            .all(|byte| inert(byte) || b"./:=+".contains(&byte)),
    };
    if bare {
        return Some(Cow::Borrowed(word));
    }
    // Double quotes are the only ones `cmd.exe` knows, so they come first. Inside them a shell
    // still expands `$`, a backtick, `!` and `%`, a backslash escapes another or the closing
    // quote, and PowerShell also ends the string at a typographic double quote.
    let double = !word.contains(['"', '$', '`', '!', '%', '\u{201c}', '\u{201d}', '\u{201e}'])
        && !word.contains(r"\\")
        && !word.ends_with('\\');
    if double {
        return Some(Cow::Owned(format!("\"{word}\"")));
    }
    // Single quotes are literal everywhere else. PowerShell and POSIX shells escape a single
    // quote inside them differently, and PowerShell also takes the typographic ones as quotes.
    let single = !word.contains(['\'', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}']);
    single.then(|| Cow::Owned(format!("'{word}'")))
}
