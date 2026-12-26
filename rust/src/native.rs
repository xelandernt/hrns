mod browse;
mod connect;
mod diff;
mod profiles;
mod quit;
mod resume;
mod shell;
mod websocket;

use std::collections::BTreeMap;
use std::env;
use std::io::{self, Write, stdout};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::clipboard::CopyToClipboard;
use crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, MouseButton, MouseEventKind,
};
use crossterm::event::{Event as TerminalEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
#[cfg(unix)]
use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::style::Print;
use futures::channel::mpsc;
use ratatui::backend::Backend;
use ratatui::layout::Position;

use crate::acp::{
    self, ClientIoMode, Connection, Event, Events, ProfileId, Services, SessionTarget,
};
use crate::app::{App, CopyOutcome, Key, LocalEffect, Startup};
use crate::attachments;
use crate::model_options::ModelOptionsProfile;
use crate::terminal_title::TerminalTitle;
use crate::transcript::ACTION_FRAME_MILLIS;
use connect::{Process, Request, Target, connection_target, destination, supervise, url_host};

const HELP: &str =
    "Usage: hrns-tui [--cwd PATH] [--session ID] [--server URL | --stdio COMMAND [ARGS...]]
       [--client-io off|read|all] [--theme NAME]
       [--mcp-config PATH] [--connection builtin|PROFILE]
       [--builtin JSON-ARGV] [--launch-cwd PATH]
       HRNS_TUI_STARTUP_ENV_<NAME> sets NAME for the startup agent only.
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

struct Options {
    session: SessionTarget,
    target: Target,
    client_io: ClientIoMode,
    theme: Option<String>,
    config_path: Option<PathBuf>,
    model_options_profile: Option<ModelOptionsProfile>,
    connection: Option<String>,
    /// How this installation starts its local Harness server.
    builtin: Process,
    /// Where the user ran `hrns`, before the launcher moved into a profile's directory.
    launch_cwd: PathBuf,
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
        let mut connection = None;
        let mut builtin = None;
        let mut launch_cwd = None;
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
                "--connection" if connection.is_none() => {
                    connection = Some(
                        argv.next()
                            .filter(|name| !name.is_empty())
                            .ok_or("--connection requires a name")?,
                    );
                }
                "--builtin" if builtin.is_none() => {
                    let argv: Vec<String> =
                        serde_json::from_str(&argv.next().ok_or("--builtin requires a command")?)
                            .map_err(|_| "--builtin expects a JSON array of strings")?;
                    let (command, args) =
                        argv.split_first().ok_or("--builtin requires a command")?;
                    builtin = Some(Process {
                        command: command.clone(),
                        args: args.to_vec(),
                        env: BTreeMap::new(),
                    });
                }
                "--launch-cwd" if launch_cwd.is_none() => {
                    launch_cwd = Some(PathBuf::from(
                        argv.next().ok_or("--launch-cwd requires a path")?,
                    ));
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
                    target = Some(Target::Remote {
                        url,
                        token: env::var("HRNS_TUI_TOKEN").ok(),
                    });
                }
                "--stdio" if target.is_none() => {
                    target = Some(Target::Stdio(Process {
                        command: argv.next().ok_or("--stdio requires a command")?,
                        args: argv.by_ref().collect(),
                        env: BTreeMap::new(),
                    }));
                }
                "--local" if target.is_none() => {
                    target = Some(Target::Local(Process {
                        command: argv.next().ok_or("--local requires a command")?,
                        args: argv.by_ref().collect(),
                        env: BTreeMap::new(),
                    }));
                }
                _ => return Err(format!("Unknown or repeated option {arg:?}\n{HELP}")),
            }
        }
        let cwd = match cwd {
            Some(cwd) if matches!(target, Some(Target::Remote { .. })) => Some(cwd),
            Some(cwd) => Some(std::path::absolute(cwd).map_err(|error| error.to_string())?),
            None if session.is_some() && !matches!(target, Some(Target::Stdio { .. })) => None,
            None => Some(env::current_dir().map_err(|error| error.to_string())?),
        };
        let launch_cwd = match launch_cwd {
            Some(path) => std::path::absolute(path),
            None => env::current_dir(),
        }
        .map_err(|error| error.to_string())?;
        let builtin = builtin.unwrap_or_else(Process::default_builtin);
        let target = target.unwrap_or_else(|| Target::Local(builtin.clone()));
        let client_io = client_io.unwrap_or(match &target {
            Target::Remote { .. } => ClientIoMode::Off,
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
            connection,
            builtin,
            launch_cwd,
        }))
    }

    fn label(&self) -> String {
        match &self.target {
            Target::Remote { url, .. } => url_host(url).to_owned(),
            Target::Local(_) | Target::Stdio(_) => "local".into(),
        }
    }

    /// The connection the terminal starts with, named the way its profile tab is.
    fn endpoint(&self) -> profiles::Endpoint {
        let profile = match self.connection.as_deref() {
            Some(identity) => profiles::from_identity(identity),
            None if self.target == Target::Local(self.builtin.clone()) => ProfileId::Builtin,
            None => ProfileId::AdHoc(match &self.target {
                // `local` names the built-in tab, so a command line is named by its program.
                Target::Local(process) | Target::Stdio(process) => {
                    Path::new(&process.command).file_name().map_or_else(
                        || process.command.clone(),
                        |name| name.to_string_lossy().into_owned(),
                    )
                }
                Target::Remote { .. } => self.label(),
            }),
        };
        profiles::Endpoint {
            profile,
            target: self.target.clone(),
            client_io: self.client_io,
            model_options: self.model_options_profile.clone(),
            workspace: self
                .session
                .cwd
                .clone()
                .or_else(|| env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("/")),
        }
    }
}

/// Prefix of the variables the launcher sets for the startup agent only (a profile's resolved
/// `env`). They never become the TUI's own variables, so agents and servers it starts for other
/// profiles do not inherit them, while the user's own environment stays as it was.
const STARTUP_ENV_PREFIX: &str = "HRNS_TUI_STARTUP_ENV_";

/// Move the startup agent's variables, and the startup server's token, out of the environment.
/// Returns warnings for variables that could not be passed on.
fn take_startup_env(target: &mut Target) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut taken = vec![std::ffi::OsString::from("HRNS_TUI_TOKEN")];
    for (key, value) in env::vars_os() {
        let Some(name) = key
            .to_str()
            .and_then(|key| key.strip_prefix(STARTUP_ENV_PREFIX))
        else {
            continue;
        };
        match (value.into_string(), &mut *target) {
            (Ok(value), Target::Local(process) | Target::Stdio(process)) => {
                process.env.insert(name.to_owned(), value);
            }
            (Ok(_), Target::Remote { .. }) => {}
            (Err(_), _) => warnings.push(format!(
                "{name} was not passed to the agent because it is not valid UTF-8"
            )),
        }
        taken.push(key);
    }
    for key in taken {
        // SAFETY: `run` calls this before starting any thread, and its caller guarantees the
        // process has no other thread, so nothing reads the environment concurrently.
        unsafe { env::remove_var(key) };
    }
    warnings
}

/// Run the native client.
///
/// # Safety
///
/// The process must have no other thread yet: this edits the process environment (see
/// `take_startup_env`), which is only sound while no other thread can read it.
pub unsafe fn run() -> Result<(), Box<dyn std::error::Error>> {
    if env::args()
        .nth(1)
        .as_deref()
        .is_some_and(|arg| matches!(arg, "--version" | "-V"))
    {
        println!("hrns-tui {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let Some(mut options) = Options::parse()? else {
        println!("{HELP}");
        return Ok(());
    };
    let startup_warnings = take_startup_env(&mut options.target);

    if matches!(options.target, Target::Stdio(_))
        && let Some(cwd) = &options.session.cwd
    {
        env::set_current_dir(cwd)?;
    }
    let (action_tx, mut action_rx) = mpsc::unbounded();
    let (event_tx, mut event_rx) = mpsc::unbounded();
    let local_events = event_tx.clone();
    let (requests_tx, requests_rx) = mpsc::unbounded();
    let (browse_tx, browse_rx) = mpsc::unbounded();
    let startup_endpoint = options.endpoint();
    let destination = destination(&startup_endpoint);
    let config_path = options.config_path.clone();
    let startup = Startup {
        client_io: options.client_io,
        theme: options.theme.clone(),
        code_mode_default: crate::config_file::code_mode_default(config_path.as_deref())
            .ok()
            .flatten(),
        profile: startup_endpoint.profile.clone(),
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
    let resolver = profiles::Resolver::new(
        crate::config_file::resolve_path(config_path.as_deref()),
        options.launch_cwd.clone(),
        options.builtin.clone(),
        startup_endpoint.clone(),
    );
    let config_writer = ConfigWriter::spawn(config_path, local_events.clone());
    let mut terminal = init_terminal()?;
    let mut effects = LocalEffectContext {
        shells: shell::Shells::new(local_events.clone()),
        events: local_events,
        requests: requests_tx,
        browse: Some(browse_tx),
        active: startup_endpoint.target.clone(),
        resolutions: std::sync::mpsc::channel(),
        resolver: resolver.clone(),
        config_writer,
        title: TerminalTitle::new(),
    };
    let session = options.session.clone();
    #[cfg(unix)]
    let shells = effects.shells.clone();
    let worker = std::thread::spawn(move || {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())
            .map(|runtime| {
                runtime.block_on(async {
                    #[cfg(unix)]
                    tokio::spawn(shells.finish_on_signal());
                    futures::join!(
                        supervise(
                            session,
                            startup_endpoint,
                            &mut action_rx,
                            event_tx.clone(),
                            requests_rx,
                            stop_rx,
                            services,
                        ),
                        browse::run(browse_rx, event_tx.clone(), resolver),
                    );
                });
            });
        if let Err(error) = result {
            let _ = event_tx.unbounded_send(Event::Error(error));
            let _ = event_tx.unbounded_send(Event::Disconnected);
        }
    });
    let mut app = App::new(destination, action_tx, preferences, startup);
    for warning in preferences_warning.into_iter().chain(startup_warnings) {
        app.event(Event::Warning(warning));
    }
    let result = (|| -> io::Result<()> {
        enable_terminal_modes()?;
        let mut dirty = true;
        let started = Instant::now();
        let mut next_refresh = started + Duration::from_secs(2);
        let mut last_draw_tick = 0;
        let mut quit = quit::Quit::default();
        let mut last_interrupt = None;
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
            while let Ok(resolution) = effects.resolutions.1.try_recv() {
                effects.finish_open(resolution, &mut app);
                dirty = true;
            }
            while let Some(effect) = app.take_local_effect() {
                local_effect(effect, &mut app, &mut effects, &mut terminal);
                dirty = true;
            }
            effects.title.show(app.terminal_title());
            let animation_tick = started.elapsed().as_millis() / ACTION_FRAME_MILLIS;
            if dirty || (animation_tick != last_draw_tick && app.animating()) {
                // Ratatui shows the cursor before moving it. Keep it hidden through the
                // diff so Windows does not briefly show it at the last changed cell.
                terminal.hide_cursor()?;
                let mut cursor = None;
                terminal.draw(|frame| {
                    let position = app.draw(frame, animation_tick);
                    quit.draw(frame, &app.palette());
                    if !quit.active() {
                        app.annotate_transcript_links(frame);
                        cursor = position;
                    }
                })?;
                if let Some(position) = cursor {
                    terminal.set_cursor_position(position)?;
                    terminal.show_cursor()?;
                    Backend::flush(terminal.backend_mut())?;
                }
                last_draw_tick = animation_tick;
                dirty = false;
            }
            if last_interrupt.is_some_and(|time: Instant| time.elapsed() > Duration::from_secs(1)) {
                last_interrupt = None;
                dirty |= app.show_quit_hint(false);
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
                    let ctrl_c =
                        key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL;
                    if ctrl_c {
                        if key.kind != KeyEventKind::Press {
                            continue;
                        }
                        if app.shell_stoppable() {
                            if cfg!(target_os = "macos") || !app.copy_transcript_selection() {
                                app.stop_foreground_shell();
                            }
                            last_interrupt = None;
                            dirty = true;
                            continue;
                        }
                        if last_interrupt
                            .take()
                            .is_some_and(|time| time.elapsed() <= Duration::from_secs(1))
                        {
                            app.show_quit_hint(false);
                            quit.open(&app);
                        } else {
                            last_interrupt = Some(Instant::now());
                            if cfg!(target_os = "macos") || !app.copy_transcript_selection() {
                                app.show_quit_hint(true);
                            }
                        }
                        dirty = true;
                        continue;
                    }
                    last_interrupt = None;
                    dirty |= app.show_quit_hint(false);
                    if key.code == KeyCode::Char('q') && key.modifiers == KeyModifiers::CONTROL {
                        quit.open(&app);
                        dirty = true;
                        continue;
                    }
                    if cfg!(target_os = "macos")
                        && key.code == KeyCode::Char('c')
                        && key.modifiers == KeyModifiers::SUPER
                    {
                        if key.kind == KeyEventKind::Press {
                            dirty |= app.copy_transcript_selection();
                        }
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
                        MouseEventKind::Down(MouseButton::Left) => {
                            app.native_pointer_down(position)
                        }
                        MouseEventKind::Drag(MouseButton::Left) => {
                            app.native_pointer_drag(position) | app.pointer_move(position)
                        }
                        MouseEventKind::Up(MouseButton::Left) => {
                            app.native_pointer_up(position) | app.pointer_move(position)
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
                TerminalEvent::FocusLost => {
                    last_interrupt = None;
                    dirty |= app.show_quit_hint(false);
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
    effects.browse.take();
    effects.shells.finish();
    effects.config_writer.finish();
    let _ = worker.join();
    // Browsed agents' trees get their final signal before the process exits.
    browse::finish_terminations();
    result?;
    paste?;
    restore?;
    let resume = app
        .resumable_session()
        .and_then(|(profile, session, workspace)| {
            let config = resume::config(options.config_path.as_deref());
            resume::command(profile, &effects.active, session, workspace, config)
        });
    if let Some(command) = resume {
        // The terminal may already be gone; there is nobody left to tell.
        let _ = writeln!(stdout(), "Resume this session with:\n{command}");
    }
    Ok(())
}

enum ConfigWrite {
    Preferences(crate::preferences::Preferences),
    LastConnection(String),
    LastSession {
        connection: String,
        session: String,
        cwd: String,
    },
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
                    ConfigWrite::LastConnection(identity) => {
                        let result = crate::config_file::resolve_path(config_path.as_deref())
                            .ok_or_else(|| io::Error::other("Missing configuration directory"))
                            .and_then(|path| {
                                crate::config_file::save_last_connection(&path, &identity)
                            });
                        if let Err(error) = result {
                            let _ = events.unbounded_send(Event::Warning(format!(
                                "Could not remember the connection ({error})"
                            )));
                        }
                    }
                    ConfigWrite::LastSession {
                        connection,
                        session,
                        cwd,
                    } => {
                        let result = crate::config_file::resolve_path(config_path.as_deref())
                            .ok_or_else(|| io::Error::other("Missing configuration directory"))
                            .and_then(|path| {
                                crate::config_file::save_last_session(
                                    &path,
                                    &connection,
                                    &session,
                                    &cwd,
                                )
                            });
                        if let Err(error) = result {
                            let _ = events.unbounded_send(Event::Warning(format!(
                                "Could not remember the session ({error})"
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
    requests: mpsc::UnboundedSender<Request>,
    browse: Option<mpsc::UnboundedSender<acp::Browse>>,
    /// The chat connection's target, as last requested.
    active: Target,
    resolver: profiles::Resolver,
    /// Connection changes prepared on other threads, handed back to the terminal loop.
    resolutions: (
        std::sync::mpsc::Sender<Resolution>,
        std::sync::mpsc::Receiver<Resolution>,
    ),
    config_writer: ConfigWriter,
    title: TerminalTitle,
    shells: shell::Shells,
}

/// A prepared connection change: the endpoint, and the session to open there (a new one in
/// the endpoint's workspace when `None`).
type Resolved = Result<(profiles::Endpoint, Option<SessionTarget>), String>;

struct Resolution {
    request: u64,
    result: Resolved,
}

impl LocalEffectContext {
    fn send_browse(&self, request: acp::Browse) {
        if let Some(browse) = &self.browse {
            let _ = browse.unbounded_send(request);
        }
    }

    /// Prepare a connection change on its own thread, since reading a keychain secret may wait
    /// for the user. The terminal loop applies the result, if it is still wanted.
    fn open(
        &self,
        request: u64,
        resolve: impl FnOnce(&profiles::Resolver) -> Resolved + Send + 'static,
    ) {
        let resolver = self.resolver.clone();
        let resolutions = self.resolutions.0.clone();
        // A failure must still answer, or the change would stay pending and hold the queue.
        if let Err(error) = profiles::spawn_resolver(
            move || resolve(&resolver),
            move |result| {
                let _ = resolutions.send(Resolution { request, result });
            },
        ) {
            let _ = self.resolutions.0.send(Resolution {
                request,
                result: Err(format!("Could not prepare the connection: {error}")),
            });
        }
    }

    fn finish_open(&mut self, resolution: Resolution, app: &mut App) {
        match resolution.result {
            Err(error) => app.connection_failed(resolution.request, error),
            Ok((endpoint, target)) => {
                if app.connection_resolved(resolution.request)
                    && let Err(error) = self.open_endpoint(endpoint, target)
                {
                    app.connection_not_opened(error);
                }
            }
        }
    }

    /// Point the chat connection at `endpoint`, opening `target` there or a new session in the
    /// endpoint's workspace. A saved profile or the built-in runtime becomes the connection a
    /// bare `hrns` launch reopens.
    fn open_endpoint(
        &mut self,
        endpoint: profiles::Endpoint,
        target: Option<SessionTarget>,
    ) -> Result<(), String> {
        let target = target.unwrap_or_else(|| SessionTarget {
            cwd: Some(endpoint.workspace.clone()),
            session: None,
        });
        if matches!(endpoint.target, Target::Stdio(_))
            && let Some(cwd) = &target.cwd
        {
            env::set_current_dir(cwd)
                .map_err(|error| format!("Could not open the local workspace: {error}"))?;
        }
        if let Some(identity) = profiles::identity(&endpoint.profile) {
            self.config_writer
                .send(ConfigWrite::LastConnection(identity.to_owned()));
        }
        self.active = endpoint.target.clone();
        let _ = self.requests.unbounded_send(Request::Open {
            endpoint: Box::new(endpoint),
            target,
        });
        Ok(())
    }
}

fn local_effect(
    effect: LocalEffect,
    app: &mut App,
    ctx: &mut LocalEffectContext,
    terminal: &mut ratatui::DefaultTerminal,
) {
    match effect {
        LocalEffect::Reconnect => {
            let _ = ctx
                .requests
                .unbounded_send(Request::Session(Connection::Reconnect));
        }
        LocalEffect::Connect { request, target } => ctx.open(request, move |resolver| {
            connection_target(resolver, &target).map(|endpoint| (endpoint, None))
        }),
        LocalEffect::OpenProfile {
            request,
            profile,
            target,
        } => ctx.open(request, move |resolver| {
            resolver
                .resolve(&profile)
                .map(|endpoint| (endpoint, Some(target)))
        }),
        LocalEffect::LoadProfiles => app.profiles_loaded(ctx.resolver.saved_names()),
        LocalEffect::Browse(request) => ctx.send_browse(request),
        LocalEffect::Switch(target) => {
            let _ = ctx
                .requests
                .unbounded_send(Request::Session(Connection::Switch(target)));
        }
        LocalEffect::SavePreferences(preferences) => {
            ctx.config_writer
                .send(ConfigWrite::Preferences(preferences));
        }
        LocalEffect::RememberSession {
            profile,
            session,
            cwd,
        } => {
            // Only a saved remote profile resumes: a local connection starts in the launch
            // directory, and an ad-hoc server belongs to no file, like `last_connection`.
            if let ProfileId::Saved(connection) = profile
                && matches!(ctx.active, Target::Remote { .. })
                && let Some(cwd) = cwd.to_str()
            {
                ctx.config_writer.send(ConfigWrite::LastSession {
                    connection,
                    session,
                    cwd: cwd.to_owned(),
                });
            }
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
            let outcome = run_terminal_auth(&ctx.active, &request, terminal);
            // The login command owned the terminal and may have set its own title.
            ctx.title.forget();
            if outcome.is_ok() {
                app.event(Event::Connecting);
                let _ = ctx
                    .requests
                    .unbounded_send(Request::Session(Connection::Reconnect));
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
        LocalEffect::Diff {
            request,
            session,
            workspace,
        } => {
            let events = ctx.events.clone();
            std::thread::spawn(move || {
                let result = diff::collect(&workspace);
                let _ = events.unbounded_send(Event::Diff {
                    request,
                    session,
                    result,
                });
            });
        }
        LocalEffect::RunShell {
            id,
            command,
            workspace,
        } => ctx.shells.run(id, command, workspace),
        LocalEffect::StopShell(id) => ctx.shells.stop(id),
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

/// Take over the terminal like `ratatui::try_init`, whose panic hook restores the screen. That
/// hook is skipped for profile resolver threads: their panics become errors in the transcript
/// and the TUI keeps running on the screen it has.
fn init_terminal() -> io::Result<ratatui::DefaultTerminal> {
    let terminal = ratatui::try_init()?;
    let restore = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name() != Some(profiles::RESOLVER_THREAD) {
            restore(info);
        }
    }));
    Ok(terminal)
}

fn run_terminal_auth(
    transport: &Target,
    request: &acp::TerminalAuthRequest,
    terminal: &mut ratatui::DefaultTerminal,
) -> Result<(), String> {
    let process = match transport {
        Target::Local(process) | Target::Stdio(process) => process,
        Target::Remote { .. } => {
            return Err("Terminal authentication is unavailable on remote connections.".into());
        }
    };
    let _ = disable_terminal_modes();
    let _ = ratatui::try_restore();

    let status = std::process::Command::new(&process.command)
        .args(&process.args)
        .envs(&process.env)
        .args(&request.args)
        .envs(&request.env)
        .status()
        .map_err(|error| format!("Could not launch terminal authentication: {error}"));

    if let Ok(reinit) = init_terminal() {
        *terminal = reinit;
    }
    let _ = enable_terminal_modes();
    let _ = terminal.clear();

    let status = status?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Terminal authentication exited with {status}"))
    }
}

fn enable_terminal_modes() -> io::Result<()> {
    #[cfg(unix)]
    crossterm::execute!(
        stdout(),
        PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_EVENT_TYPES,
        )
    )?;

    crossterm::execute!(
        stdout(),
        EnableBracketedPaste,
        EnableFocusChange,
        EnableMouseCapture,
        Print(MOUSE_ENCODING)
    )
}

fn disable_terminal_modes() -> io::Result<()> {
    #[cfg(unix)]
    let keyboard = crossterm::execute!(stdout(), PopKeyboardEnhancementFlags);
    #[cfg(not(unix))]
    let keyboard = Ok(());
    let mouse = crossterm::execute!(stdout(), DisableMouseCapture);
    let rest = crossterm::execute!(
        stdout(),
        Print(MOUSE_ENCODING_DISABLE),
        DisableBracketedPaste,
        DisableFocusChange
    );
    keyboard.and(mouse).and(rest)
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

/// Expand a leading `~` or `~user`, as Python's `os.path.expanduser`; a user without a known
/// home leaves the path as it is.
fn expand_home(path: &str) -> PathBuf {
    let Some(rest) = path.strip_prefix('~') else {
        return PathBuf::from(path);
    };
    // Like Python, only Windows also ends the user name at a backslash.
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    let (user, relative) = rest.split_once(separators).unwrap_or((rest, ""));
    let home = if user.is_empty() {
        own_home()
    } else {
        user_home(user)
    };
    match home {
        Some(home) if relative.is_empty() => home,
        Some(home) => home.join(relative),
        None => PathBuf::from(path),
    }
}

/// The user's home directory: `HOME`, or the password database when it is unset.
#[cfg(unix)]
fn own_home() -> Option<PathBuf> {
    if let Some(home) = env::var_os("HOME") {
        return Some(PathBuf::from(home));
    }
    // SAFETY: `getuid` cannot fail and has no preconditions.
    let uid = unsafe { libc::getuid() };
    password_home(|entry, buffer, length, found| {
        // SAFETY: the pointers come from `password_home`, which sizes and owns them.
        unsafe { libc::getpwuid_r(uid, entry, buffer, length, found) }
    })
}

/// The user's home directory, from `USERPROFILE` as Python reads it on Windows.
#[cfg(not(unix))]
fn own_home() -> Option<PathBuf> {
    env::var_os("USERPROFILE").map(PathBuf::from)
}

/// Another user's home directory, from the password database.
#[cfg(unix)]
fn user_home(user: &str) -> Option<PathBuf> {
    let name = std::ffi::CString::new(user).ok()?;
    password_home(|entry, buffer, length, found| {
        // SAFETY: `name` is NUL-terminated and outlives the call; the other pointers come from
        // `password_home`, which sizes and owns them.
        unsafe { libc::getpwnam_r(name.as_ptr(), entry, buffer, length, found) }
    })
}

/// The home directory of the password database entry `lookup` finds. `lookup` is a reentrant
/// `getpw*_r` call, which keeps its result in the entry and buffer it is given.
#[cfg(unix)]
fn password_home(
    lookup: impl FnOnce(
        *mut libc::passwd,
        *mut libc::c_char,
        libc::size_t,
        *mut *mut libc::passwd,
    ) -> libc::c_int,
) -> Option<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;

    // SAFETY: `passwd` is plain data; an all-zero value is valid and is only read after the
    // lookup filled it in.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    let mut found = std::ptr::null_mut();
    let status = lookup(&mut entry, buffer.as_mut_ptr(), buffer.len(), &mut found);
    if status != 0 || found.is_null() || entry.pw_dir.is_null() {
        return None;
    }
    // SAFETY: the lookup succeeded, so `pw_dir` points to a NUL-terminated string in `buffer`,
    // which is still alive.
    let directory = unsafe { CStr::from_ptr(entry.pw_dir) };
    Some(PathBuf::from(OsStr::from_bytes(directory.to_bytes())))
}

/// Another user's home directory: a sibling of the current one, as Python assumes on Windows.
#[cfg(not(unix))]
fn user_home(user: &str) -> Option<PathBuf> {
    let home = PathBuf::from(env::var_os("USERPROFILE")?);
    Some(home.parent()?.join(user))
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
        KeyCode::Up if key.modifiers == KeyModifiers::SHIFT => Some(Key::TranscriptScrollUp),
        KeyCode::Down if key.modifiers == KeyModifiers::SHIFT => Some(Key::TranscriptScrollDown),
        KeyCode::Up => Some(Key::HistoryUp),
        KeyCode::Down => Some(Key::HistoryDown),
        KeyCode::PageUp => Some(Key::ScrollUp),
        KeyCode::PageDown => Some(Key::ScrollDown),
        KeyCode::Char('b') if key.modifiers == KeyModifiers::CONTROL => Some(Key::ToggleSidebar),
        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => Some(Key::ClearLine),
        KeyCode::Char('o') if key.modifiers == KeyModifiers::CONTROL => Some(Key::ToggleTools),
        KeyCode::Char('x') if key.modifiers == KeyModifiers::CONTROL => Some(Key::CancelSubagent),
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
