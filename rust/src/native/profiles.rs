//! Saved connection profiles read from the configuration document.
//!
//! The Python launcher resolves the profile a terminal starts with. Switching profiles inside
//! the TUI resolves them here instead, from the same `[profile.<name>]` tables, so the TUI can
//! open any saved connection without relaunching. Parsing follows the launcher's `Profile`
//! model: unknown keys are rejected, text is trimmed, and secrets resolve like `secret_value`.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use serde::Deserialize;
use serde::de::IntoDeserializer;
use toml_edit::{DocumentMut, Item, TableLike};

use super::connect::{Process, Target};
use super::expand_home;
use crate::acp::{ClientIoMode, ProfileId};
use crate::model_options::{ModelOptionsProfile, SavedModelOptions};

/// The identity `[tui].last_connection` uses for the built-in runtime.
pub(super) const BUILTIN: &str = "builtin";

/// The name of the threads that resolve profiles. The terminal's panic hook leaves the screen
/// alone for them, since their panics become errors and the TUI keeps running.
pub(super) const RESOLVER_THREAD: &str = "profile-resolver";

/// Resolve on a thread of its own, since reading a keychain secret may wait for the user, and
/// hand the answer to `done`. A panic is answered as an error.
pub(super) fn spawn_resolver<T: 'static>(
    resolve: impl FnOnce() -> Result<T, String> + Send + 'static,
    done: impl FnOnce(Result<T, String>) + Send + 'static,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name(RESOLVER_THREAD.into())
        .spawn(move || {
            let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(resolve))
                .unwrap_or_else(|panic| {
                    let reason = panic
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("unexpected failure");
                    Err(format!("Could not read the profile: {reason}"))
                });
            done(answer);
        })
        .map(drop)
}

/// Everything needed to open one connection and start sessions on it.
#[derive(Clone)]
pub(super) struct Endpoint {
    pub profile: ProfileId,
    pub target: Target,
    pub client_io: ClientIoMode,
    pub model_options: Option<ModelOptionsProfile>,
    /// Where new sessions start unless another workspace is chosen.
    pub workspace: PathBuf,
}

/// Turns profile tabs into endpoints. It is shared by the threads that open connections, so
/// resolving (which may wait on a keychain prompt) never blocks the terminal.
#[derive(Clone)]
pub(super) struct Resolver {
    config_path: Option<PathBuf>,
    /// Where the user ran `hrns`; local connections without their own directory start there.
    launch_cwd: PathBuf,
    /// How this installation starts its local Harness server.
    builtin: Process,
    startup: Endpoint,
    secrets: Arc<Secrets>,
}

impl Resolver {
    pub(super) fn new(
        config_path: Option<PathBuf>,
        launch_cwd: PathBuf,
        builtin: Process,
        startup: Endpoint,
    ) -> Self {
        Self {
            config_path,
            launch_cwd,
            builtin,
            startup,
            secrets: Arc::default(),
        }
    }

    pub(super) fn startup(&self) -> &Endpoint {
        &self.startup
    }

    /// The names of the saved profiles, in document order.
    pub(super) fn saved_names(&self) -> Result<Vec<String>, String> {
        let Some(path) = &self.config_path else {
            return Ok(Vec::new());
        };
        let document = document(path)?;
        Ok(profiles(&document)
            .map(|table| {
                table
                    .iter()
                    .filter(|(_, item)| item.is_table_like())
                    .map(|(name, _)| name.to_owned())
                    .collect()
            })
            .unwrap_or_default())
    }

    /// The endpoint behind a profile tab: the startup connection as the launcher resolved it,
    /// otherwise the profile as the configuration document describes it now.
    pub(super) fn resolve(&self, id: &ProfileId) -> Result<Endpoint, String> {
        if *id == self.startup.profile {
            return Ok(self.startup.clone());
        }
        let path = self
            .config_path
            .as_deref()
            .ok_or("Missing configuration directory")?;
        let document = document(path)?;
        let local_client_io = match document
            .get("tui")
            .and_then(|tui| tui.get("client_io"))
            .and_then(Item::as_str)
        {
            Some(mode) => client_io(mode).map_err(|error| format!("[tui] {error}"))?,
            None => ClientIoMode::All,
        };
        match id {
            ProfileId::Builtin => Ok(Endpoint {
                profile: ProfileId::Builtin,
                target: Target::Local(self.builtin.clone()),
                client_io: local_client_io,
                model_options: Some(ModelOptionsProfile::new(
                    path.to_owned(),
                    None,
                    document
                        .get("local_model_options")
                        .and_then(|item| entry(item).ok())
                        .unwrap_or_default(),
                )),
                workspace: self.launch_cwd.clone(),
            }),
            ProfileId::Saved(name) => {
                let item = profiles(&document)
                    .and_then(|table| table.get(name))
                    .ok_or_else(|| format!("No profile named '{name}' is saved"))?;
                let profile = entry::<Profile>(item)
                    .map_err(|error| format!("Profile '{name}' is invalid: {error}"))?
                    .trimmed();
                self.saved(path, name, profile, local_client_io)
            }
            ProfileId::AdHoc(label) => {
                Err(format!("The connection '{label}' is no longer available"))
            }
        }
    }

    fn saved(
        &self,
        path: &Path,
        name: &str,
        profile: Profile,
        local_client_io: ClientIoMode,
    ) -> Result<Endpoint, String> {
        let secrets = &self.secrets;
        let client_io = profile
            .client_io
            .as_deref()
            .map(client_io)
            .transpose()
            .map_err(|error| format!("Profile '{name}': {error}"))?;
        let model_options = Some(ModelOptionsProfile::new(
            path.to_owned(),
            Some(name.to_owned()),
            profile.model_options,
        ));
        let id = ProfileId::Saved(name.to_owned());
        match profile.transport.as_deref() {
            None | Some("stdio") => {}
            Some("server") => {
                if profile.url.is_empty() {
                    return Err(format!("Profile '{name}' has no server URL"));
                }
                if !(profile.url.starts_with("wss://") || profile.url.starts_with("ws://")) {
                    return Err(format!(
                        "Profile '{name}': WebSocket URL must start with ws:// or wss://"
                    ));
                }
                // An empty token, like a missing one, sends no credentials.
                let token = secrets
                    .resolve(&profile.token)
                    .map_err(|error| format!("Profile '{name}' token: {error}"))?
                    .filter(|token| !token.is_empty());
                let workspace = if profile.remote_cwd.is_empty() {
                    self.launch_cwd.clone()
                } else {
                    PathBuf::from(profile.remote_cwd)
                };
                if !workspace.is_absolute() {
                    return Err(format!(
                        "Profile '{name}' needs an absolute remote working directory"
                    ));
                }
                return Ok(Endpoint {
                    profile: id,
                    target: Target::Remote {
                        url: profile.url,
                        token,
                    },
                    client_io: client_io.unwrap_or(ClientIoMode::Off),
                    model_options,
                    workspace,
                });
            }
            Some(other) => return Err(format!("Profile '{name}' has unknown transport '{other}'")),
        }
        if profile.command.is_empty() {
            return Err(format!("Profile '{name}' has no command"));
        }
        let workspace = if profile.cwd.is_empty() {
            self.launch_cwd.clone()
        } else {
            expand_home(&profile.cwd)
        };
        if !workspace.is_absolute() {
            return Err(format!(
                "Profile '{name}' needs an absolute working directory"
            ));
        }
        let env = profile
            .env
            .into_iter()
            .map(|(key, reference)| {
                secrets
                    .resolve(&reference)
                    .map(|value| (key.clone(), value.unwrap_or_default()))
                    .map_err(|error| format!("Profile '{name}' env {key}: {error}"))
            })
            .collect::<Result<_, _>>()?;
        let builtin = is_builtin(&profile.command, &profile.args);
        let mut args = profile.args;
        if builtin {
            // Mirror the launcher: the built-in agent is reached through its local endpoint.
            if args.starts_with(&["-m".into(), "hrns.server.runtime".into()]) {
                args.splice(..2, ["-m".into(), "hrns.local_server".into()]);
            } else {
                args.push("--local-endpoint".into());
            }
        }
        let process = Process {
            command: profile.command,
            args,
            env,
        };
        Ok(Endpoint {
            profile: id,
            target: if builtin {
                Target::Local(process)
            } else {
                Target::Stdio(process)
            },
            client_io: client_io.unwrap_or(local_client_io),
            model_options,
            workspace,
        })
    }
}

/// One `[profile.<name>]` table, with the launcher's fields. Fields the TUI does not use are
/// accepted so that a profile valid for the launcher is valid here.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Profile {
    transport: Option<String>,
    command: String,
    args: Vec<String>,
    cwd: String,
    env: BTreeMap<String, String>,
    url: String,
    #[serde(rename = "agent")]
    _agent: String,
    token: String,
    remote_cwd: String,
    #[serde(rename = "auth_method")]
    _auth_method: String,
    client_io: Option<String>,
    #[serde(rename = "default")]
    _default: bool,
    #[serde(rename = "notes")]
    _notes: String,
    model_options: SavedModelOptions,
}

impl Profile {
    /// Trim surrounding whitespace from all text, as the launcher's `str_strip_whitespace`.
    fn trimmed(self) -> Self {
        let trim = |text: String| text.trim().to_owned();
        Self {
            transport: self.transport.map(trim),
            command: trim(self.command),
            args: self.args.into_iter().map(trim).collect(),
            cwd: trim(self.cwd),
            env: self
                .env
                .into_iter()
                .map(|(key, value)| (trim(key), trim(value)))
                .collect(),
            url: trim(self.url),
            _agent: self._agent,
            token: trim(self.token),
            remote_cwd: trim(self.remote_cwd),
            _auth_method: self._auth_method,
            client_io: self.client_io.map(trim),
            _default: self._default,
            _notes: self._notes,
            model_options: self
                .model_options
                .into_iter()
                .map(|(model, values)| {
                    let values = values
                        .into_iter()
                        .map(|(key, value)| (trim(key), trim(value)))
                        .collect();
                    (trim(model), values)
                })
                .collect(),
        }
    }
}

/// Parse a `client_io` value, rejecting anything the launcher would reject.
fn client_io(mode: &str) -> Result<ClientIoMode, String> {
    match mode.trim() {
        "off" => Ok(ClientIoMode::Off),
        "read" => Ok(ClientIoMode::Read),
        "all" => Ok(ClientIoMode::All),
        other => Err(format!("client_io must be off, read or all, not '{other}'")),
    }
}

/// Successful keyring reads, kept for the life of the TUI like the launcher's: macOS may ask
/// for permission on every keychain read, and a tab is resolved each time it is shown.
#[derive(Default)]
struct Secrets {
    /// Locked only to look up or record an entry, never during a keychain read, so a pending
    /// prompt for one secret does not hold up another.
    keyring: Mutex<Keyring>,
}

type KeyringKey = (String, String);

#[derive(Default)]
struct Keyring {
    found: HashMap<KeyringKey, String>,
    /// Reads in progress. A second lookup of the same secret waits for the first one's answer
    /// instead of asking the user again.
    reading: HashMap<KeyringKey, Arc<Read>>,
}

/// The answer to one keychain read, shared by every lookup that waited for it.
#[derive(Default)]
struct Read {
    answer: Mutex<Option<Result<String, String>>>,
    answered: Condvar,
}

impl Read {
    fn answer(&self, answer: Result<String, String>) {
        *self.answer.lock().unwrap_or_else(PoisonError::into_inner) = Some(answer);
        self.answered.notify_all();
    }

    fn wait(&self) -> Result<String, String> {
        let answer = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
        let answer = self
            .answered
            .wait_while(answer, |answer| answer.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        answer
            .clone()
            .unwrap_or_else(|| Err("keyring lookup failed".into()))
    }
}

impl Secrets {
    /// Resolve `env:` and `keyring:` references; literals pass through unchanged and an empty
    /// reference is no value, exactly as the launcher's `secret_value`.
    fn resolve(&self, reference: &str) -> Result<Option<String>, String> {
        if reference.is_empty() {
            return Ok(None);
        }
        if let Some(name) = reference.strip_prefix("env:") {
            if name.is_empty() {
                return Err("no environment variable named".into());
            }
            return env::var(name)
                .map(Some)
                .map_err(|_| format!("environment variable '{name}' is not set"));
        }
        let Some(remainder) = reference.strip_prefix("keyring:") else {
            return Ok(Some(reference.to_owned()));
        };
        if remainder.is_empty() {
            return Err("no service named".into());
        }
        let (service, account) = remainder.split_once('/').unwrap_or((remainder, ""));
        let account = if account.is_empty() {
            "default"
        } else {
            account
        };
        self.keyring(service, account).map(Some)
    }

    fn keyring(&self, service: &str, account: &str) -> Result<String, String> {
        let key = (service.to_owned(), account.to_owned());
        let read = {
            let mut keyring = self.keyring.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(value) = keyring.found.get(&key) {
                return Ok(value.clone());
            }
            if let Some(read) = keyring.reading.get(&key) {
                let read = Arc::clone(read);
                drop(keyring);
                return read.wait();
            }
            let read = Arc::new(Read::default());
            keyring.reading.insert(key.clone(), Arc::clone(&read));
            read
        };
        // A panic still answers, so lookups waiting on this read are not stranded.
        let answer = std::panic::catch_unwind(|| read_keyring(service, account))
            .unwrap_or_else(|_| Err("keyring lookup failed".into()));
        {
            let mut keyring = self.keyring.lock().unwrap_or_else(PoisonError::into_inner);
            keyring.reading.remove(&key);
            // Missing entries are not kept, so a secret stored later is found on the next try.
            if let Ok(value) = &answer {
                keyring.found.insert(key, value.clone());
            }
        }
        read.answer(answer.clone());
        answer
    }
}

fn read_keyring(service: &str, account: &str) -> Result<String, String> {
    keyring::Entry::new(service, account)
        .and_then(|entry| entry.get_password())
        .map_err(|error| match error {
            keyring::Error::NoEntry => format!("keyring has no entry '{service}' for '{account}'"),
            error => format!("keyring lookup failed ({error})"),
        })
}

/// Read the configuration document; a missing file has no profiles.
fn document(path: &Path) -> Result<DocumentMut, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(DocumentMut::new()),
        Err(error) => return Err(format!("Could not read {}: {error}", path.display())),
    };
    text.parse()
        .map_err(|error| format!("Invalid configuration in {}: {error}", path.display()))
}

fn profiles(document: &DocumentMut) -> Option<&dyn TableLike> {
    document.get("profile").and_then(Item::as_table_like)
}

/// Deserialize one entry of the document. Entries are read one at a time, so a malformed
/// profile only affects its own tab.
fn entry<T: serde::de::DeserializeOwned>(item: &Item) -> Result<T, String> {
    let value = item
        .clone()
        .into_value()
        .map_err(|_| "expected a table".to_owned())?;
    T::deserialize(value.into_deserializer()).map_err(|error| error.to_string())
}

/// Whether a profile launches this installation's built-in agent, as `is_builtin_hrns` decides.
pub(super) fn is_builtin(command: &str, args: &[String]) -> bool {
    let name = Path::new(command)
        .file_name()
        .and_then(|name| name.to_str());
    (matches!(name, Some("hrns" | "hrns.exe")) && args.first().is_some_and(|arg| arg == "agent"))
        || args.starts_with(&["-m".into(), "hrns.server.runtime".into()])
}

/// The identity a bare `hrns` launch reopens for this profile, if it has one.
pub(super) fn identity(profile: &ProfileId) -> Option<&str> {
    match profile {
        ProfileId::Builtin => Some(BUILTIN),
        ProfileId::Saved(name) => Some(name),
        ProfileId::AdHoc(_) => None,
    }
}

/// The profile a launcher identity names: `builtin` or a saved profile.
pub(super) fn from_identity(identity: &str) -> ProfileId {
    if identity == BUILTIN {
        ProfileId::Builtin
    } else {
        ProfileId::Saved(identity.to_owned())
    }
}
