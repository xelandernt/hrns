use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Item};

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
        document.insert("code_mode", toml_edit::value(enabled));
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
