mod quit;
mod websocket;

use std::env;
use std::io::{self, stdout};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agent_client_protocol::{AcpAgent, AcpAgentConfig, Channel};
use crossterm::clipboard::CopyToClipboard;
use crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, MouseButton, MouseEventKind,
};
use crossterm::event::{Event as TerminalEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::Print;
use futures::channel::mpsc;
use ratatui::layout::Position;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::{WebSocketConfig, frame::coding::CloseCode};

use crate::acp::{
    self, Actions, ClientIoMode, Connection, Event, Events, Services, SessionConnection,
    SessionTarget,
};
use crate::app::{App, CopyOutcome, Key, LocalEffect, Startup};
use crate::attachments;
use crate::model_options::ModelOptionsProfile;
use crate::socket;
use crate::terminal_title::TerminalTitle;
use crate::transcript::ACTION_FRAME_MILLIS;

const HELP: &str =
    "Usage: hrns-tui [--cwd PATH] [--session ID] [--server URL | --stdio COMMAND [ARGS...]]
       [--client-io off|read|all] [--theme NAME]
       [--mcp-config PATH]
       Native WebSocket authentication reads HRNS_TUI_TOKEN.
       With no transport option, starts the built-in hrns agent.";

/// Motion reporting needs SGR coordinates (`?1006h`):
/// - On Unix, `EnableMouseCapture` also sets deprecated RXVT mode (`?1015h`), so we clear `?1015l`
///   and re-assert `?1006h` afterward (terminals like macOS Terminal.app store mouse encoding as a
///   single enum and reset to legacy X10 when `?1015l` is processed, breaking coordinates past col 95).
/// - On Windows, `EnableMouseCapture` uses `SetConsoleMode(ENABLE_MOUSE_INPUT)` and skips VT mouse
///   sequences; some terminal hosts (e.g. JetBrains JediTerm via ConPTY) then emit legacy X10
///   mouse reports that ConPTY leaks as raw key events (`[MCn2...`) into the input buffer. Writing
///   `?1006h` requests SGR reports so ConPTY translates them into `MOUSE_EVENT` records instead,
///   and `?1006l` resets the encoding on cleanup.
const MOUSE_ENCODING: &str = if cfg!(windows) {
    "\x1b[?1006h"
} else {
    "\x1b[?1015l\x1b[?1006h"
};

const MOUSE_ENCODING_DISABLE: &str = if cfg!(windows) { "\x1b[?1006l" } else { "" };

#[derive(Clone, PartialEq, Eq)]
enum Target {
    Remote(String),
    Local { command: String, args: Vec<String> },
    Stdio { command: String, args: Vec<String> },
}

impl Target {
    fn builtin() -> Self {
        Self::Local {
            command: "hrns".into(),
            args: vec!["agent".into(), "--local-endpoint".into()],
        }
    }
}

struct Options {
    session: SessionTarget,
    target: Target,
    client_io: ClientIoMode,
    theme: Option<String>,
    config_path: Option<PathBuf>,
    model_options_profile: Option<ModelOptionsProfile>,
}

impl Options {
    fn parse() -> Result<Option<Self>, String> {
        let mut argv = env::args().skip(1);
        let mut cwd = None;
        let mut target = None;
        let mut session = None;
        let mut client_io = None;
        let mut theme = None;
        let mut config_path = None;
        let mut model_options_profile = None;
        while let Some(arg) = argv.next() {
            match arg.as_str() {
                "--help" | "-h" => return Ok(None),
                "--client-io" if client_io.is_none() => {
                    client_io = Some(ClientIoMode::parse(
                        &argv.next().ok_or("--client-io requires a mode")?,
                    ));
                }
                "--theme" if theme.is_none() => {
                    theme = Some(argv.next().ok_or("--theme requires a name")?);
                }
                "--mcp-config" if config_path.is_none() => {
                    config_path = Some(PathBuf::from(
                        argv.next().ok_or("--mcp-config requires a path")?,
                    ));
                }
                "--model-options-profile" if model_options_profile.is_none() => {
                    let settings = argv
                        .next()
                        .ok_or("--model-options-profile requires settings")?;
                    model_options_profile = Some(
                        serde_json::from_str(&settings)
                            .map_err(|_| "Invalid model options profile settings")?,
                    );
                }
                "--cwd" if cwd.is_none() => {
                    cwd = Some(PathBuf::from(argv.next().ok_or("--cwd requires a path")?));
                }
                "--session" if session.is_none() => {
                    session = Some(
                        argv.next()
                            .filter(|id| !id.is_empty())
                            .ok_or("--session requires an ID")?,
                    );
                }
                "--server" if target.is_none() => {
                    let url = argv.next().ok_or("--server requires a URL")?;
                    if !url.starts_with("ws://") && !url.starts_with("wss://") {
                        return Err("Expected a ws:// or wss:// endpoint".into());
                    }
                    target = Some(Target::Remote(url));
                }
                "--stdio" if target.is_none() => {
                    target = Some(Target::Stdio {
                        command: argv.next().ok_or("--stdio requires a command")?,
                        args: argv.by_ref().collect(),
                    });
                }
                "--local" if target.is_none() => {
                    target = Some(Target::Local {
                        command: argv.next().ok_or("--local requires a command")?,
                        args: argv.by_ref().collect(),
                    });
                }
                _ => return Err(format!("Unknown or repeated option {arg:?}\n{HELP}")),
            }
        }
        let cwd = match cwd {
            Some(cwd) if matches!(target, Some(Target::Remote(_))) => Some(cwd),
            Some(cwd) => Some(std::path::absolute(cwd).map_err(|error| error.to_string())?),
            None if session.is_some() && !matches!(target, Some(Target::Stdio { .. })) => None,
            None => Some(env::current_dir().map_err(|error| error.to_string())?),
        };
        let target = target.unwrap_or_else(Target::builtin);
        let client_io = client_io.unwrap_or(match &target {
            Target::Remote(_) => ClientIoMode::Off,
            _ => ClientIoMode::All,
        });
        let config_path = config_path
            .or_else(|| env::var_os("HRNS_CONFIG_FILE").map(PathBuf::from))
            .map(std::path::absolute)
            .transpose()
            .map_err(|error| error.to_string())?;
        Ok(Some(Self {
            session: SessionTarget { cwd, session },
            target,
            client_io,
            theme,
            config_path,
            model_options_profile,
        }))
    }

    fn label(&self) -> String {
        let location = match &self.target {
            Target::Remote(url) => url
                .split_once("://")
                .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
                .and_then(|authority| authority.rsplit('@').next())
                .unwrap_or("remote"),
            Target::Local { .. } | Target::Stdio { .. } => "local",
        };
        location.to_owned()
    }
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    if env::args()
        .nth(1)
        .as_deref()
        .is_some_and(|arg| matches!(arg, "--version" | "-V"))
    {
        println!("hrns-tui {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let Some(options) = Options::parse()? else {
        println!("{HELP}");
        return Ok(());
    };

    if matches!(options.target, Target::Stdio { .. })
        && let Some(cwd) = &options.session.cwd
    {
        env::set_current_dir(cwd)?;
    }
    let (action_tx, mut action_rx) = mpsc::unbounded();
    let (event_tx, mut event_rx) = mpsc::unbounded();
    let local_events = event_tx.clone();
    let (requests_tx, requests_rx) = mpsc::unbounded();
    let destination = options.label();
    let startup_transport = options.target.clone();
    let config_path = options.config_path.clone();
    let startup = Startup {
        client_io: options.client_io,
        theme: options.theme.clone(),
        code_mode_default: crate::config_file::code_mode_default(config_path.as_deref())
            .ok()
            .flatten(),
    };
    let services = Services {
        client_io: options.client_io,
        config_path: options.config_path.clone(),
        model_options_profile: options.model_options_profile.clone(),
        ..Services::default()
    };
    let (shutdown, stop_rx) = mpsc::unbounded();
    let (preferences, preferences_warning) =
        match crate::config_file::load_preferences(config_path.as_deref()) {
            Ok(preferences) => (preferences, None),
            Err(error) => (
                crate::preferences::Preferences::default(),
                Some(format!("Could not read TUI preferences ({error})")),
            ),
        };
    let config_writer = ConfigWriter::spawn(config_path, local_events.clone());
    let mut terminal = ratatui::try_init()?;
    let mut effects = LocalEffectContext {
        events: local_events,
        requests: requests_tx,
        startup: startup_transport,
        active_transport: options.target.clone(),
        config_writer,
        title: TerminalTitle::new(),
    };
    let worker = std::thread::spawn(move || {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())
            .map(|runtime| {
                runtime.block_on(supervise(
                    &options,
                    &mut action_rx,
                    event_tx.clone(),
                    requests_rx,
                    stop_rx,
                    services,
                ));
            });
        if let Err(error) = result {
            let _ = event_tx.unbounded_send(Event::Error(error));
            let _ = event_tx.unbounded_send(Event::Disconnected);
        }
    });
    let mut app = App::new(destination, action_tx, preferences, startup);
    if let Some(warning) = preferences_warning {
        app.event(Event::Warning(warning));
    }
    let result = (|| -> io::Result<()> {
        crossterm::execute!(
            stdout(),
            EnableBracketedPaste,
            EnableFocusChange,
            EnableMouseCapture,
            Print(MOUSE_ENCODING)
        )?;
        let mut dirty = true;
        let started = Instant::now();
        let mut next_refresh = started + Duration::from_secs(2);
        let mut last_draw_tick = 0;
        let mut quit = quit::Quit::default();
        loop {
            for _ in 0..256 {
                let Ok(update) = event_rx.try_recv() else {
                    break;
                };
                quit.event(&update, &app);
                app.event(update);
                dirty = true;
            }
            if quit.finished() {
                break;
            }
            dirty |= app.poll_file_completion();
            if Instant::now() >= next_refresh {
                app.refresh_agents();
                next_refresh = Instant::now() + Duration::from_secs(2);
            }
            while let Some(effect) = app.take_local_effect() {
                local_effect(effect, &mut app, &mut effects, &mut terminal);
                dirty = true;
            }
            effects.title.show(app.terminal_title());
            let animation_tick = started.elapsed().as_millis() / ACTION_FRAME_MILLIS;
            if dirty || (animation_tick != last_draw_tick && app.animating_actions()) {
                terminal.draw(|frame| {
                    app.draw(frame, animation_tick);
                    quit.draw(frame, &app.palette());
                })?;
                last_draw_tick = animation_tick;
                dirty = false;
            }
            if !event::poll(Duration::from_millis(16))? {
                continue;
            }
            match event::read()? {
                TerminalEvent::Key(key) if key.kind != KeyEventKind::Release => {
                    if quit.active() {
                        quit.key(key, &app);
                        dirty = true;
                        continue;
                    }
                    if matches!(key.code, KeyCode::Char('c' | 'q'))
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        quit.open(&app);
                        dirty = true;
                        continue;
                    }
                    if let Some(key) = translate(key) {
                        app.key(key);
                        while let Some(effect) = app.take_local_effect() {
                            local_effect(effect, &mut app, &mut effects, &mut terminal);
                        }
                        dirty = true;
                    }
                }
                TerminalEvent::Paste(text) => {
                    if !quit.active() {
                        app.paste(&text);
                    }
                    dirty = true;
                }
                TerminalEvent::Mouse(mouse) if !quit.active() && mouse.modifiers.is_empty() => {
                    let position = Position::new(mouse.column, mouse.row);
                    dirty |= match mouse.kind {
                        MouseEventKind::ScrollUp => app.pointer_scroll(position, -3),
                        MouseEventKind::ScrollDown => app.pointer_scroll(position, 3),
                        MouseEventKind::Down(MouseButton::Left) => app.pointer_down(position),
                        MouseEventKind::Drag(MouseButton::Left) => {
                            app.pointer_drag(position) | app.pointer_move(position)
                        }
                        MouseEventKind::Up(MouseButton::Left) => {
                            app.pointer_up(position) | app.pointer_move(position)
                        }
                        MouseEventKind::Moved => app.pointer_move(position),
                        _ => false,
                    };
                }
                TerminalEvent::FocusGained => {
                    // Windows Terminal and ConPTY drop mouse modes on focus changes, as do some
                    // other terminals; re-assert them the way OpenCode's terminal does.
                    crossterm::execute!(stdout(), EnableMouseCapture, Print(MOUSE_ENCODING))?;
                }
                TerminalEvent::Resize(_, _) => dirty = true,
                _ => {}
            }
        }
        Ok(())
    })();
    let paste = disable_terminal_modes();
    effects.title.reset();
    let restore = ratatui::try_restore();
    let _ = shutdown.unbounded_send(());
    effects.config_writer.finish();
    let _ = worker.join();
    result?;
    paste?;
    restore?;
    Ok(())
}

enum ConfigWrite {
    Preferences(crate::preferences::Preferences),
    CodeModeDefault {
        enabled: bool,
        applies_next_turn: bool,
    },
}

struct ConfigWriter {
    tx: Option<std::sync::mpsc::Sender<ConfigWrite>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ConfigWriter {
    fn spawn(config_path: Option<PathBuf>, events: Events) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<ConfigWrite>();
        let handle = std::thread::spawn(move || {
            while let Ok(write) = rx.recv() {
                match write {
                    ConfigWrite::Preferences(preferences) => {
                        if let Err(error) = crate::config_file::save_preferences(
                            config_path.as_deref(),
                            &preferences,
                        ) {
                            let _ = events.unbounded_send(Event::Warning(format!(
                                "Could not save TUI preferences ({error})"
                            )));
                        }
                    }
                    ConfigWrite::CodeModeDefault {
                        enabled,
                        applies_next_turn,
                    } => {
                        let result = crate::config_file::save_code_mode_default(
                            config_path.as_deref(),
                            enabled,
                        )
                        .map_err(|error| error.to_string());
                        let _ = events.unbounded_send(Event::CodeModeDefaultSaved {
                            enabled,
                            applies_next_turn,
                            result,
                        });
                    }
                }
            }
        });
        Self {
            tx: Some(tx),
            handle: Some(handle),
        }
    }

    fn send(&self, write: ConfigWrite) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(write);
        }
    }

    fn finish(&mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct LocalEffectContext {
    events: Events,
    requests: mpsc::UnboundedSender<Connection>,
    startup: Target,
    active_transport: Target,
    config_writer: ConfigWriter,
    title: TerminalTitle,
}

fn local_effect(
    effect: LocalEffect,
    app: &mut App,
    ctx: &mut LocalEffectContext,
    terminal: &mut ratatui::DefaultTerminal,
) {
    match effect {
        LocalEffect::Reconnect => {
            let _ = ctx.requests.unbounded_send(Connection::Reconnect);
        }
        LocalEffect::Connect(target) => match connection_target(&ctx.startup, &target) {
            Ok((transport, cwd, _)) => {
                if matches!(transport, Target::Stdio { .. })
                    && let Err(error) = env::set_current_dir(cwd)
                {
                    app.event(Event::Error(format!(
                        "Could not open the local workspace: {error}"
                    )));
                    return;
                }
                ctx.active_transport = transport;
                let _ = ctx.requests.unbounded_send(Connection::Connect(target));
            }
            Err(error) => app.event(Event::Error(error)),
        },
        LocalEffect::Switch(target) => {
            let _ = ctx.requests.unbounded_send(Connection::Switch(target));
        }
        LocalEffect::SavePreferences(preferences) => {
            ctx.config_writer
                .send(ConfigWrite::Preferences(preferences));
        }
        LocalEffect::SaveCodeModeDefault {
            enabled,
            applies_next_turn,
        } => {
            ctx.config_writer.send(ConfigWrite::CodeModeDefault {
                enabled,
                applies_next_turn,
            });
        }
        LocalEffect::Copy { text, target } => {
            app.copy_finished(
                target,
                copy_to_clipboard(&text).map_err(|err| err.to_string()),
            );
        }
        LocalEffect::OpenUrl(url) => {
            if !crate::elicitation::is_safe_http_url(&url) {
                app.event(Event::Warning(
                    "Refused to open URL with an unsupported scheme.".into(),
                ));
            } else if let Err(error) = open::that_detached(&url) {
                app.event(Event::Warning(format!(
                    "Could not open browser automatically ({error}). Copy the URL with `c`."
                )));
            }
        }
        LocalEffect::TerminalAuth { request, respond } => {
            let outcome = run_terminal_auth(&ctx.active_transport, &request, terminal);
            // The login command owned the terminal and may have set its own title.
            ctx.title.forget();
            if outcome.is_ok() {
                app.event(Event::Connecting);
                let _ = ctx.requests.unbounded_send(Connection::Reconnect);
            }
            if let Some(sender) = respond {
                let _ = sender.send(acp::AuthChoice::TerminalFinished(outcome.clone()));
            }
            app.event(Event::Authenticated {
                method_id: request.method_id,
                result: outcome,
            });
        }
        LocalEffect::Export {
            path,
            default_name,
            content,
        } => {
            let (base, explicit_file) = prepare_export_base(app, path.as_deref(), &default_name);
            let events = ctx.events.clone();
            std::thread::spawn(move || {
                let event = match write_export_file(base, &default_name, explicit_file, &content) {
                    Ok(written) => {
                        Event::CommandStatus(format!("Exported to {}", written.display()))
                    }
                    Err((target, error)) => {
                        Event::Error(format!("Could not export to {}: {error}", target.display()))
                    }
                };
                let _ = events.unbounded_send(event);
            });
        }
        LocalEffect::Attach(path) if path.is_empty() => {
            app.event(Event::Warning("Use /attach <path> to select a file".into()));
        }
        LocalEffect::Attach(path) => {
            app.event(Event::LoadingAttachment);
            let events = ctx.events.clone();
            let path = app.local_attachment_path(expand_home(&path));
            std::thread::spawn(move || {
                let attachment = attachments::read_native(&path.to_string_lossy())
                    .map(Box::new)
                    .map_err(|error| format!("Could not attach file: {error}"));
                let _ = events.unbounded_send(Event::Attachment(attachment));
            });
        }
    }
}

fn run_terminal_auth(
    transport: &Target,
    request: &acp::TerminalAuthRequest,
    terminal: &mut ratatui::DefaultTerminal,
) -> Result<(), String> {
    let (command, base_args) = match transport {
        Target::Local { command, args } | Target::Stdio { command, args } => (command, args),
        Target::Remote(_) => {
            return Err("Terminal authentication is unavailable on remote connections.".into());
        }
    };
    let _ = disable_terminal_modes();
    let _ = ratatui::try_restore();

    let status = std::process::Command::new(command)
        .args(base_args)
        .args(&request.args)
        .envs(&request.env)
        .status()
        .map_err(|error| format!("Could not launch terminal authentication: {error}"));

    if let Ok(reinit) = ratatui::try_init() {
        *terminal = reinit;
    }
    let _ = crossterm::execute!(
        stdout(),
        EnableBracketedPaste,
        EnableFocusChange,
        EnableMouseCapture,
        Print(MOUSE_ENCODING)
    );
    let _ = terminal.clear();

    let status = status?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Terminal authentication exited with {status}"))
    }
}

fn disable_terminal_modes() -> io::Result<()> {
    let mouse = crossterm::execute!(stdout(), DisableMouseCapture);
    let rest = crossterm::execute!(
        stdout(),
        Print(MOUSE_ENCODING_DISABLE),
        DisableBracketedPaste,
        DisableFocusChange
    );
    mouse.and(rest)
}

fn prepare_export_base(app: &App, explicit: Option<&str>, default_name: &str) -> (PathBuf, bool) {
    match explicit {
        Some(raw) => {
            let trailing_dir = raw.ends_with('/') || raw.ends_with(std::path::MAIN_SEPARATOR);
            let resolved = app.local_attachment_path(expand_home(raw));
            if trailing_dir {
                (resolved.join(default_name), false)
            } else {
                (resolved, true)
            }
        }
        None => (
            app.local_attachment_path(PathBuf::from(default_name)),
            false,
        ),
    }
}

fn expand_home(path: &str) -> PathBuf {
    let home = || env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"));
    if path == "~"
        && let Some(home) = home()
    {
        PathBuf::from(home)
    } else if let Some(relative) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\"))
        && let Some(home) = home()
    {
        PathBuf::from(home).join(relative)
    } else {
        PathBuf::from(path)
    }
}

fn write_export_file(
    base: PathBuf,
    default_name: &str,
    explicit_file: bool,
    content: &str,
) -> Result<PathBuf, (PathBuf, io::Error)> {
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    let (target, avoid_overwrite) = if explicit_file && base.is_dir() {
        (base.join(default_name), true)
    } else {
        (base, !explicit_file)
    };

    if let Some(parent) = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        && let Err(error) = fs::create_dir_all(parent)
    {
        return Err((target, error));
    }

    if !avoid_overwrite {
        return fs::write(&target, content)
            .map(|()| target.clone())
            .map_err(|error| (target, error));
    }

    let parent = target.parent().unwrap_or_else(|| Path::new(""));
    let stem = target
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("hrns-conversation");
    let ext = target.extension().and_then(|e| e.to_str());

    for index in 1u32..=10_000 {
        let candidate = if index == 1 {
            target.clone()
        } else {
            let name = match ext {
                Some(ext) => format!("{stem}-{index}.{ext}"),
                None => format!("{stem}-{index}"),
            };
            parent.join(name)
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                return file
                    .write_all(content.as_bytes())
                    .map(|()| candidate.clone())
                    .map_err(|error| (candidate, error));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err((candidate, error)),
        }
    }

    Err((
        target,
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not find an unused export filename",
        ),
    ))
}

fn copy_to_clipboard(text: &str) -> io::Result<CopyOutcome> {
    #[cfg(windows)]
    if !over_ssh() {
        return match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
            Ok(()) => Ok(CopyOutcome::Copied),
            Err(native_error) => send_terminal_clipboard(text).map_err(|terminal_error| {
                io::Error::other(format!(
                    "Windows clipboard: {native_error}; terminal clipboard: {terminal_error}"
                ))
            }),
        };
    }

    #[cfg(target_os = "macos")]
    if !over_ssh() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let mut child = Command::new("/usr/bin/pbcopy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let written = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("pbcopy input pipe unavailable"))
            .and_then(|mut stdin| stdin.write_all(text.as_bytes()));
        let status = child.wait()?;
        written?;
        return if status.success() {
            Ok(CopyOutcome::Copied)
        } else {
            Err(io::Error::other(format!("pbcopy exited with {status}")))
        };
    }

    send_terminal_clipboard(text)
}

#[cfg(any(windows, target_os = "macos"))]
fn over_ssh() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .into_iter()
        .any(|name| env::var_os(name).is_some())
}

fn send_terminal_clipboard(text: &str) -> io::Result<CopyOutcome> {
    crossterm::execute!(stdout(), CopyToClipboard::to_clipboard_from(text))?;
    Ok(CopyOutcome::Sent)
}

async fn supervise(
    options: &Options,
    actions: &mut Actions,
    events: Events,
    mut requests: mpsc::UnboundedReceiver<Connection>,
    mut stop: mpsc::UnboundedReceiver<()>,
    services: Services,
) {
    use futures::{FutureExt, StreamExt, select_biased};
    let mut session = SessionConnection::new(options.session.clone());
    let mut transport = options.target.clone();
    loop {
        let request = {
            let (scoped_events, scoped_receiver) = mpsc::unbounded();
            let mut scoped_receiver = scoped_receiver.fuse();
            let connection = connect(
                &transport,
                &options.target,
                session.begin_attempt(),
                actions,
                scoped_events,
                services.clone(),
            )
            .fuse();
            futures::pin_mut!(connection);
            loop {
                select_biased! {
                    _ = stop.next() => return,
                    request = requests.next() => break Ok(request),
                    event = scoped_receiver.select_next_some() => session.forward(event, &events),
                    result = connection => break Err(result),
                }
            }
        };
        let request = match request {
            Ok(request) => request,
            Err(result) => {
                if session.finish(result, &events) {
                    continue;
                }
                select_biased! {
                    _ = stop.next() => return,
                    request = requests.next() => request,
                }
            }
        };
        let Some(request) = request else { return };
        apply(options, &mut transport, &mut session, request, &events);
    }
}

fn apply(
    options: &Options,
    transport: &mut Target,
    session: &mut SessionConnection,
    request: Connection,
    events: &Events,
) {
    match request {
        Connection::Reconnect => {}
        Connection::Switch(next) => {
            session.switch(next, !matches!(transport, Target::Stdio { .. }))
        }
        Connection::Connect(next) => match connection_target(&options.target, &next) {
            Ok((next_transport, cwd, label)) => {
                *transport = next_transport;
                session.switch(
                    SessionTarget {
                        cwd: Some(cwd),
                        session: None,
                    },
                    false,
                );
                let _ = events.unbounded_send(Event::ConnectionChanged(label));
            }
            Err(error) => {
                let _ = events.unbounded_send(Event::Error(error));
            }
        },
    }
    let _ = events.unbounded_send(Event::Connecting);
}

fn connection_target(
    startup: &Target,
    next: &acp::ConnectTarget,
) -> Result<(Target, PathBuf, String), String> {
    if next.endpoint == "local" {
        let cwd = next
            .cwd
            .as_ref()
            .map_or_else(env::current_dir, std::path::absolute)
            .map_err(|error| error.to_string())?;
        let target = match startup {
            target @ (Target::Local { .. } | Target::Stdio { .. }) => target.clone(),
            Target::Remote(_) => Target::builtin(),
        };
        return Ok((target, cwd, "local".into()));
    }
    let uri = next
        .endpoint
        .parse::<tokio_tungstenite::tungstenite::http::Uri>()
        .map_err(|_| "Invalid ACP endpoint")?;
    let host = uri.host().ok_or("Invalid ACP endpoint")?;
    let loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]");
    if !(uri.scheme_str() == Some("wss") || uri.scheme_str() == Some("ws") && loopback)
        || uri
            .authority()
            .is_some_and(|authority| authority.as_str().contains('@'))
        || uri.query().is_some()
        || next.endpoint.contains('#')
    {
        return Err("Use a wss:// ACP endpoint without credentials, query or fragment (ws:// works on loopback)".into());
    }
    let cwd = next.cwd.clone().unwrap_or_else(|| PathBuf::from("/"));
    if !cwd.to_string_lossy().starts_with('/') {
        return Err("Enter an absolute remote workspace path".into());
    }
    Ok((Target::Remote(next.endpoint.clone()), cwd, host.to_owned()))
}

async fn connect(
    transport: &Target,
    startup: &Target,
    target: SessionTarget,
    actions: &mut Actions,
    events: Events,
    mut services: Services,
) -> Result<(), String> {
    if transport != startup {
        services.model_options_profile = None;
    }
    match transport {
        Target::Local { command, args } => {
            services.managed_sessions = true;
            services.terminal_auth = true;
            let output = tokio::process::Command::new(command)
                .args(args)
                .kill_on_drop(true)
                .output()
                .await
                .map_err(|error| format!("Could not start the local Harness server: {error}"))?;
            if !output.status.success() {
                return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
            }
            #[derive(serde::Deserialize)]
            struct Endpoint {
                port: u16,
                token: String,
                store_id: String,
            }
            let endpoint: Endpoint = serde_json::from_slice(&output.stdout)
                .map_err(|_| "Invalid local Harness endpoint")?;
            services.local_provider_management = true;
            services.approval_scope = format!("store:{}", endpoint.store_id);
            let url = format!("ws://127.0.0.1:{}/acp/agent", endpoint.port);
            connect_websocket(
                &url,
                Some(&endpoint.token),
                target,
                actions,
                events,
                services,
            )
            .await
        }
        Target::Stdio { command, args } => {
            let identity =
                serde_json::to_string(&(command, args)).map_err(|error| error.to_string())?;
            services.approval_scope = format!("stdio:{identity}");
            services.terminal_auth = true;
            services.local_provider_management = matches!(
                args.as_slice(),
                [module_flag, module, ..] if module_flag == "-m" && module == "hrns.server.runtime"
            ) || (matches!(
                Path::new(command)
                    .file_name()
                    .and_then(|name| name.to_str()),
                Some("hrns" | "hrns.exe")
            ) && args
                .first()
                .is_some_and(|arg| arg == "agent"));
            let agent = AcpAgent::new(AcpAgentConfig::new(command.clone()).args(args.clone()));
            acp::connect(agent, target, actions, events, services)
                .await
                .map_err(|error| error.message)
        }
        Target::Remote(url) => {
            services.remote = true;
            services.managed_sessions = true;
            services.approval_scope = format!("websocket:{url}");
            let token = if transport == startup {
                env::var("HRNS_TUI_TOKEN").ok()
            } else {
                services.client_io = ClientIoMode::Off;
                None
            };
            connect_websocket(url, token.as_deref(), target, actions, events, services).await
        }
    }
}

async fn connect_websocket(
    url: &str,
    token: Option<&str>,
    target: SessionTarget,
    actions: &mut Actions,
    events: Events,
    mut services: Services,
) -> Result<(), String> {
    let mut request = url
        .into_client_request()
        .map_err(|_| "Invalid ACP endpoint")?;
    let uri = request.uri();
    if uri.scheme_str() != Some("wss") && !uri.host().is_some_and(websocket::is_loopback) {
        return Err("Use wss:// for remote ACP connections".into());
    }
    if let Some(token) = token {
        if services.remote {
            services.api_key_login = acp::key_login::RemoteApiKeyLogin::new(url, token);
        }
        let mut header = format!("Bearer {token}")
            .parse::<tokio_tungstenite::tungstenite::http::HeaderValue>()
            .map_err(|_| "Invalid ACP bearer token")?;
        header.set_sensitive(true);
        request.headers_mut().insert("authorization", header);
    }
    // Match the Harness WebSocket bridge's message limit even for unfragmented frames.
    let config = WebSocketConfig::default().max_frame_size(Some(64 * 1024 * 1024));
    let ws = tokio::time::timeout(Duration::from_secs(15), websocket::open(request, config))
        .await
        .map_err(|_| "Timed out connecting to the ACP endpoint")??;
    let (transport, bridge) = Channel::duplex();
    let (wire, session) = futures::join!(
        socket::pump(ws, bridge, |text| Message::Text(text.into()), message_text),
        acp::connect(transport, target, actions, events, services),
    );
    wire?;
    session.map_err(|error| acp::request_error(&error))
}

fn message_text(message: Message) -> Result<Option<String>, String> {
    match message {
        Message::Text(text) => Ok(Some(text.to_string())),
        Message::Binary(_) => Err("The ACP endpoint sent a binary WebSocket frame".into()),
        Message::Close(Some(frame)) if frame.code != CloseCode::Normal => Err(format!(
            "ACP WebSocket closed ({}) {}",
            frame.code, frame.reason
        )),
        _ => Ok(None),
    }
}

fn translate(key: KeyEvent) -> Option<Key> {
    match key.code {
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => Some(Key::Newline),
        KeyCode::Enter => Some(Key::Enter),
        KeyCode::Backspace => Some(Key::Backspace),
        KeyCode::Delete => Some(Key::Delete),
        KeyCode::F(2) => Some(Key::RenameSession),
        KeyCode::Left if key.modifiers == KeyModifiers::SHIFT => Some(Key::EditQueuedPrompt),
        KeyCode::Left => Some(Key::Left),
        KeyCode::Right => Some(Key::Right),
        KeyCode::Home => Some(Key::Home),
        KeyCode::End if key.modifiers == KeyModifiers::CONTROL => Some(Key::LatestOutput),
        KeyCode::End => Some(Key::End),
        KeyCode::Up if key.modifiers == KeyModifiers::ALT => Some(Key::PreviousPrompt),
        KeyCode::Down if key.modifiers == KeyModifiers::ALT => Some(Key::NextPrompt),
        KeyCode::Up if key.modifiers == KeyModifiers::SHIFT => Some(Key::TranscriptScrollUp),
        KeyCode::Down if key.modifiers == KeyModifiers::SHIFT => Some(Key::TranscriptScrollDown),
        KeyCode::Up => Some(Key::HistoryUp),
        KeyCode::Down => Some(Key::HistoryDown),
        KeyCode::PageUp => Some(Key::ScrollUp),
        KeyCode::PageDown => Some(Key::ScrollDown),
        KeyCode::Char('b') if key.modifiers == KeyModifiers::CONTROL => Some(Key::ToggleSidebar),
        KeyCode::Char('o') if key.modifiers == KeyModifiers::CONTROL => Some(Key::ToggleTools),
        KeyCode::Char('r') if key.modifiers == KeyModifiers::CONTROL => Some(Key::Reconnect),
        KeyCode::Char('g') if key.modifiers == KeyModifiers::CONTROL => Some(Key::Agents),
        KeyCode::Char('n') if key.modifiers == KeyModifiers::CONTROL => Some(Key::NewSession),
        KeyCode::Esc => Some(Key::Escape),
        KeyCode::BackTab => Some(Key::BackTab),
        KeyCode::Tab => Some(Key::Tab),
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            Some(Key::Text(c))
        }
        _ => None,
    }
}
