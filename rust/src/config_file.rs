use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, InlineTable, Item, Table, value};

use crate::preferences::Preferences;
use crate::theme;

pub fn default_path() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|dirs| {
        // Match Python's `platformdirs.user_config_path("hrns")`, which nests
        // `<appauthor>/<appname>` (`hrns/hrns`) under `%LOCALAPPDATA%` on Windows.
        #[cfg(windows)]
        let app_dir = dirs.config_local_dir().join("hrns").join("hrns");
        #[cfg(not(windows))]
        let app_dir = dirs.config_local_dir().join("hrns");
        app_dir.join("config.toml")
    })
}

pub fn resolve_path(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit.map(Path::to_owned).or_else(default_path)
}

pub fn code_mode_default(explicit: Option<&Path>) -> io::Result<Option<bool>> {
    let Some(path) = resolve_path(explicit) else {
        return Ok(None);
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let document = text.parse::<DocumentMut>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid TOML in {}", path.display()),
        )
    })?;
    Ok(document.get("code_mode").and_then(Item::as_bool))
}

pub fn save_code_mode_default(explicit: Option<&Path>, enabled: bool) -> io::Result<()> {
    let path = resolve_path(explicit)
        .ok_or_else(|| io::Error::other("Missing configuration directory"))?;
    edit(&path, |document| {
        document.insert("code_mode", value(enabled));
        Ok(())
    })
}

pub fn load_preferences(explicit: Option<&Path>) -> io::Result<Preferences> {
    let Some(path) = resolve_path(explicit) else {
        return Ok(Preferences::default());
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Preferences::default()),
        Err(error) => return Err(error),
    };
    let document = text.parse::<DocumentMut>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid TOML in {}", path.display()),
        )
    })?;
    let Some(tui) = document.get("tui").and_then(Item::as_table_like) else {
        return Ok(Preferences::default());
    };
    let mut preferences = Preferences::default();
    if let Some(sidebar) = tui.get("sidebar").and_then(Item::as_bool) {
        preferences.sidebar = sidebar;
    }
    if let Some(width) = tui
        .get("sidebar_width")
        .and_then(Item::as_integer)
        .and_then(|width| u16::try_from(width).ok())
    {
        preferences.sidebar_width = width;
    }
    if let Some(show_thoughts) = tui.get("show_thoughts").and_then(Item::as_bool) {
        preferences.show_thoughts = show_thoughts;
    }
    if let Some(details) = tui
        .get("details")
        .and_then(Item::as_str)
        .and_then(crate::preferences::DetailsMode::parse)
    {
        preferences.details = details;
    }
    if let Some(terminal_title) = tui.get("terminal_title").and_then(Item::as_bool) {
        preferences.terminal_title = terminal_title;
    }
    if let Some(respond) = tui.get("respond_to_shell_commands").and_then(Item::as_bool) {
        preferences.respond_to_shell_commands = respond;
    }
    if let Some(name) = tui
        .get("theme")
        .and_then(Item::as_str)
        .filter(|name| theme::NAMES.contains(name))
    {
        preferences.theme = Some(name.to_owned());
    }
    Ok(preferences)
}

pub fn save_preferences(explicit: Option<&Path>, preferences: &Preferences) -> io::Result<()> {
    let path = resolve_path(explicit)
        .ok_or_else(|| io::Error::other("Missing configuration directory"))?;
    let defaults = Preferences::default();
    edit(&path, |document| {
        if !document.contains_key("tui") {
            document.insert("tui", Item::Table(Table::new()));
        }
        let tui = document
            .get_mut("tui")
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| io::Error::other("Expected a table for tui"))?;
        if preferences.sidebar == defaults.sidebar {
            tui.remove("sidebar");
        } else {
            tui.insert("sidebar", value(preferences.sidebar));
        }
        if preferences.sidebar_width == defaults.sidebar_width {
            tui.remove("sidebar_width");
        } else {
            tui.insert("sidebar_width", value(i64::from(preferences.sidebar_width)));
        }
        if preferences.show_thoughts == defaults.show_thoughts {
            tui.remove("show_thoughts");
        } else {
            tui.insert("show_thoughts", value(preferences.show_thoughts));
        }
        if preferences.details == defaults.details {
            tui.remove("details");
        } else {
            tui.insert("details", value(preferences.details.label()));
        }
        if preferences.terminal_title == defaults.terminal_title {
            tui.remove("terminal_title");
        } else {
            tui.insert("terminal_title", value(preferences.terminal_title));
        }
        if preferences.respond_to_shell_commands == defaults.respond_to_shell_commands {
            tui.remove("respond_to_shell_commands");
        } else {
            tui.insert(
                "respond_to_shell_commands",
                value(preferences.respond_to_shell_commands),
            );
        }
        match preferences.theme.as_deref() {
            Some(name) if name != theme::DEFAULT && theme::NAMES.contains(&name) => {
                tui.insert("theme", value(name));
            }
            Some(name) if name == theme::DEFAULT => {
                tui.remove("theme");
            }
            _ => {}
        }
        if tui.is_empty() {
            document.remove("tui");
        }
        Ok(())
    })
}

/// Record the connection a bare `hrns` launch reopens, as the Python launcher does.
pub fn save_last_connection(path: &Path, identity: &str) -> io::Result<()> {
    edit(path, |document| {
        if !document.contains_key("tui") {
            document.insert("tui", Item::Table(Table::new()));
        }
        document
            .get_mut("tui")
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| io::Error::other("Expected a table for tui"))?
            .insert("last_connection", value(identity));
        Ok(())
    })
}

/// Record the session a remote connection had open last; the Python launcher resumes it.
pub fn save_last_session(
    path: &Path,
    connection: &str,
    session: &str,
    cwd: &str,
) -> io::Result<()> {
    edit(path, |document| {
        let sessions = document
            .entry("tui")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or_else(|| io::Error::other("Expected a table for tui"))?
            .entry("last_sessions")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or_else(|| io::Error::other("Expected a table for tui.last_sessions"))?;
        let mut record = InlineTable::new();
        record.insert("session", session.into());
        record.insert("cwd", cwd.into());
        sessions.insert(connection, value(record));
        Ok(())
    })
}

pub fn edit(
    path: &Path,
    update: impl FnOnce(&mut DocumentMut) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing configuration directory"))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::other("Missing configuration filename"))?;
    fs::create_dir_all(parent)?;
    let mut lock_name = file_name.to_os_string();
    lock_name.push(".lock");
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(parent.join(lock_name))?;
    lock.lock()?;
    let mut document = match fs::read_to_string(path) {
        Ok(text) => text.parse::<DocumentMut>().map_err(io::Error::other)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => DocumentMut::new(),
        Err(error) => return Err(error),
    };
    update(&mut document)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(document.to_string().as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}
