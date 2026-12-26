use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[cfg(target_family = "wasm")]
const WASM_KEY: &str = "hrns.tui.preferences.v1";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ApprovalMode {
    #[default]
    Ask,
    Reads,
    All,
}

pub struct ApprovalKey(String);

impl ApprovalKey {
    pub fn new(scope: &str, session: &str) -> Self {
        let mut digest = Sha256::new();
        digest.update((scope.len() as u64).to_le_bytes());
        digest.update(scope);
        digest.update(session);
        Self(URL_SAFE_NO_PAD.encode(digest.finalize()))
    }

    pub fn load(&self) -> ApprovalMode {
        self.read()
            .as_deref()
            .and_then(ApprovalMode::parse)
            .unwrap_or_default()
    }

    #[cfg(not(target_family = "wasm"))]
    fn read(&self) -> Option<String> {
        std::fs::read_to_string(self.path()?).ok()
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn save(&self, mode: ApprovalMode) -> Result<(), String> {
        let path = self.path().ok_or("Missing device state directory")?;
        write_device_setting(&path, mode.label())
    }

    #[cfg(not(target_family = "wasm"))]
    fn path(&self) -> Option<std::path::PathBuf> {
        Some(approvals_dir()?.join(&self.0))
    }

    #[cfg(target_family = "wasm")]
    fn read(&self) -> Option<String> {
        storage()?.get_item(&self.storage_key()).ok().flatten()
    }

    #[cfg(target_family = "wasm")]
    pub fn save(&self, mode: ApprovalMode) -> Result<(), String> {
        storage()
            .ok_or("Browser storage unavailable")?
            .set_item(&self.storage_key(), mode.label())
            .map_err(|_| "Browser storage rejected the approval mode".into())
    }

    #[cfg(target_family = "wasm")]
    fn storage_key(&self) -> String {
        format!("hrns.tui.approvals.v1.{}", self.0)
    }
}

#[cfg(not(target_family = "wasm"))]
fn write_device_setting(path: &std::path::Path, value: &str) -> Result<(), String> {
    use std::io::Write;

    let directory = path.parent().ok_or("Missing device state directory")?;
    std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let mut file = tempfile::NamedTempFile::new_in(directory).map_err(|error| error.to_string())?;
    file.write_all(value.as_bytes())
        .map_err(|error| error.to_string())?;
    file.persist(path).map_err(|error| error.to_string())?;
    Ok(())
}

impl ApprovalMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "ask" => Some(Self::Ask),
            "reads" => Some(Self::Reads),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Reads => "reads",
            Self::All => "all",
        }
    }
}

/// How much of each action block the transcript shows by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DetailsMode {
    On,
    Less,
    #[default]
    Off,
}

impl DetailsMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "on" => Some(Self::On),
            "less" => Some(Self::Less),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Less => "less",
            Self::Off => "off",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub sidebar: bool,
    pub sidebar_width: u16,
    pub show_thoughts: bool,
    pub details: DetailsMode,
    /// Mirror the session title into the terminal window/tab title (native TUI only).
    pub terminal_title: bool,
    /// Let the agent respond to a `!` shell command without a further message.
    pub respond_to_shell_commands: bool,
    pub theme: Option<String>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            sidebar: false,
            sidebar_width: 0,
            show_thoughts: true,
            details: DetailsMode::default(),
            terminal_title: true,
            respond_to_shell_commands: true,
            theme: None,
        }
    }
}

impl Preferences {
    pub fn clamp_sidebar_width(desired: u16, available: u16) -> u16 {
        let min_width = 24.min(available);
        let max_width = available.saturating_sub(36).max(min_width);
        desired.clamp(min_width, max_width)
    }

    pub fn sidebar_width(&self, available: u16) -> u16 {
        let width = if self.sidebar_width == 0 {
            40
        } else {
            self.sidebar_width
        };
        Self::clamp_sidebar_width(width, available)
    }
}

#[cfg(not(target_family = "wasm"))]
fn approvals_dir() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;

    #[cfg(windows)]
    {
        let dirs = directories::BaseDirs::new()?;
        Some(
            dirs.data_local_dir()
                .join("hrns")
                .join("hrns")
                .join("approvals"),
        )
    }
    #[cfg(not(windows))]
    {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
            })?;
        Some(base.join("hrns").join("approvals"))
    }
}

#[cfg(target_family = "wasm")]
pub fn load() -> Preferences {
    storage()
        .and_then(|storage| storage.get_item(WASM_KEY).ok().flatten())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

#[cfg(target_family = "wasm")]
pub fn save(preferences: &Preferences) {
    let Some(storage) = storage() else {
        return;
    };
    if let Ok(text) = serde_json::to_string(preferences) {
        let _ = storage.set_item(WASM_KEY, &text);
    }
}

#[cfg(target_family = "wasm")]
fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}
