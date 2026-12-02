use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use toml_edit::{DocumentMut, Item};

#[derive(Deserialize, Default)]
struct Settings {
    #[serde(default)]
    mcp: McpSettings,
}

#[derive(Deserialize, Default)]
struct McpSettings {
    #[serde(flatten)]
    credentials: CredentialSettings,
    #[serde(default)]
    servers: BTreeMap<String, Server>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub(super) struct CredentialSettings {
    pub token_store: StoreKind,
    pub token_store_path: String,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum StoreKind {
    #[default]
    File,
    Keyring,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OAuth {
    Enabled(bool),
    Settings(OAuthSettings),
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub(super) struct OAuthSettings {
    pub client_id: String,
    pub client_secret: String,
    pub scopes: Vec<String>,
    pub callback_port: Option<u16>,
}

#[derive(Deserialize)]
#[serde(default)]
pub(super) struct Server {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub enabled: bool,
    pub always_allow: bool,
    pub include_tools: Vec<String>,
    pub exclude_tools: Vec<String>,
    pub timeout: f64,
    oauth: Option<OAuth>,
    #[serde(skip)]
    pub credentials: CredentialSettings,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: String::new(),
            url: String::new(),
            headers: BTreeMap::new(),
            enabled: true,
            always_allow: false,
            include_tools: Vec::new(),
            exclude_tools: Vec::new(),
            timeout: 10.0,
            oauth: None,
            credentials: CredentialSettings::default(),
        }
    }
}

impl Server {
    pub fn oauth(&self) -> Option<OAuthSettings> {
        if self.url.is_empty()
            || self
                .headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("authorization"))
        {
            return None;
        }
        match &self.oauth {
            Some(OAuth::Enabled(false)) => None,
            Some(OAuth::Settings(settings)) => Some(settings.clone()),
            _ => Some(OAuthSettings::default()),
        }
    }

    pub fn transport(&self) -> &'static str {
        if self.url.is_empty() { "stdio" } else { "http" }
    }

    pub fn target(&self) -> String {
        if self.url.is_empty() {
            self.command.clone()
        } else {
            reqwest::Url::parse(&self.url)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .unwrap_or_else(|| "invalid HTTP URL".into())
        }
    }
}

pub(super) fn read(explicit: Option<&Path>) -> io::Result<BTreeMap<String, (Server, PathBuf)>> {
    let Some(path) = explicit.map(Path::to_owned).or_else(|| {
        directories::BaseDirs::new().map(|dirs| {
            // Match Python's `platformdirs.user_config_path("hrns")`, which nests
            // `<appauthor>/<appname>` (`hrns/hrns`) under `%LOCALAPPDATA%` on Windows.
            #[cfg(windows)]
            let app_dir = dirs.config_local_dir().join("hrns").join("hrns");
            #[cfg(not(windows))]
            let app_dir = dirs.config_local_dir().join("hrns");
            app_dir.join("config.toml")
        })
    }) else {
        return Ok(BTreeMap::new());
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound && explicit.is_none() => {
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(error),
    };
    let document = text.parse::<DocumentMut>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid TOML in {}", path.display()),
        )
    })?;
    let settings: Settings = toml_edit::de::from_document(document)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid [mcp] configuration"))?;
    Ok(settings
        .mcp
        .servers
        .into_iter()
        .map(|(name, mut server)| {
            server.credentials = settings.mcp.credentials.clone();
            (name, (server, path.clone()))
        })
        .collect())
}

pub(super) fn allow(path: &Path, name: &str) -> io::Result<()> {
    crate::config_file::edit(path, |document| {
        let server = document
            .get_mut("mcp")
            .and_then(Item::as_table_like_mut)
            .and_then(|mcp| mcp.get_mut("servers"))
            .and_then(Item::as_table_like_mut)
            .and_then(|servers| servers.get_mut(name))
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| io::Error::other("The MCP server configuration no longer exists"))?;
        server.insert("always_allow", toml_edit::value(true));
        Ok(())
    })
}

pub(super) fn expand(value: &str) -> Result<String, String> {
    let mut rest = value;
    let mut output = String::new();
    while let Some((prefix, reference)) = rest.split_once("{env:") {
        output.push_str(prefix);
        let Some((name, suffix)) = reference.split_once('}') else {
            return Err("Unclosed MCP environment reference".into());
        };
        let variable =
            env::var(name).map_err(|_| format!("Environment variable {name} is unavailable"))?;
        output.push_str(&variable);
        rest = suffix;
    }
    output.push_str(rest);
    Ok(output)
}
