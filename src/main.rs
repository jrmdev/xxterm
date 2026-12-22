#![cfg_attr(windows, windows_subsystem = "windows")]

use std::{collections::VecDeque, io::IsTerminal};

use alacritty_terminal::event::Event as TerminalEvent;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::Side;
use alacritty_terminal::term::{cell::Flags, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor};
use eframe::egui::emath::GuiRounding;
use eframe::egui::{self, Color32, FontId, Key, Pos2, Rect, Sense, Vec2};
use xxterm::browser::{self, Action as BrowserAction, Browser, BrowserDialog};
use xxterm::fonts;
use xxterm::forward_manager::{ForwardManager, Status as ForwardStatus};
use xxterm::keyboard;
use xxterm::mouse::{self, Action as MouseAction, Button as MouseButton};
use xxterm::profiles::{self, Profile, Profiles};
use xxterm::pty::{LocalPty, PtyEvent};
use xxterm::session_groups;
use xxterm::settings::{self, Scheme, Settings};
use xxterm::ssh::{ConnectionSpec, HostKeyPolicy, SshConnection};
use xxterm::ssh_pty::{SshPty, SshPtyEvent};
use xxterm::terminal::{Size, Terminal, VisibleLink};
use xxterm::{
    crypto::{self, MasterPasswordState},
    migration,
    session_store::{
        CreatePortForwardInput, CreateSessionInput, PortForward, Session, SessionStore,
        UpdatePortForwardInput, UpdateSessionInput,
    },
};

#[cfg(windows)]
mod admin_terminal;
mod host_key_dialog;
mod sftp_icons;
mod updater;
mod window_chrome;

// Covered windows can lose the pacing normally provided by presentation.
// Let wgpu retire completed uploads before producing more. Limit the wait so
// a stalled driver cannot block input and transport polling indefinitely.
fn wait_for_uploads(device: &wgpu::Device) {
    let _ = device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(std::time::Duration::from_millis(25)),
    });
}

// egui-wgpu uploads vertex, index and texture data before acquiring the surface.
// On a dropped frame it returns without submitting. Flush those writes even
// when there may be no successful presentation until the user switches back.
fn flush_skipped_frames(
    options: &mut eframe::egui_wgpu::WgpuConfiguration,
) -> std::sync::Arc<std::sync::OnceLock<(wgpu::Device, wgpu::Queue)>> {
    let uploads = std::sync::Arc::new(std::sync::OnceLock::<(wgpu::Device, wgpu::Queue)>::new());
    let state = uploads.clone();
    let handle_error = options.on_surface_error.clone();
    options.on_surface_error = std::sync::Arc::new(move |error| {
        if let Some((device, queue)) = state.get() {
            queue.submit([]);
            wait_for_uploads(device);
        }
        handle_error(error)
    });
    uploads
}

fn main() -> anyhow::Result<()> {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(windows)]
    if !arguments.is_empty() {
        use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        // Keep CLI commands usable from an existing terminal.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
    if arguments.first().is_some_and(|arg| arg == "restore-backup") {
        if arguments.len() != 2 {
            anyhow::bail!("Usage: xxterm restore-backup <sqlite-backup-path>");
        }
        if !std::io::stdin().is_terminal() {
            anyhow::bail!(
                "Run restore-backup in an interactive terminal to confirm the replacement"
            );
        }
        eprintln!(
            "This replaces the native xxterm database with the selected backup. The current database will be preserved as a rollback copy."
        );
        eprintln!("Close all xxterm windows, then type RESTORE to continue:");
        let mut confirmation = String::new();
        std::io::stdin().read_line(&mut confirmation)?;
        if confirmation.trim() != "RESTORE" {
            anyhow::bail!("Database restore cancelled");
        }
        let database = native_database_path()?;
        let rollback =
            migration::restore_native_database(&database, std::path::Path::new(&arguments[1]))
                .map_err(anyhow::Error::msg)?;
        println!(
            "Database restored. Previous data is preserved at {}",
            rollback.display()
        );
        return Ok(());
    }
    #[cfg(windows)]
    let startup_profile = match arguments.as_slice() {
        [arg] => admin_terminal::AdminShell::parse(arg)
            .map(|shell| shell.startup())
            .transpose()?,
        _ => None,
    };
    #[cfg(not(windows))]
    let startup_profile: Option<Profile> = None;
    if !arguments.is_empty() && startup_profile.is_none() {
        anyhow::bail!("Unknown command. Usage: xxterm [restore-backup <sqlite-backup-path>]");
    }

    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
        .expect("bundled application icon is valid");
    let mut options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_decorations(false)
            .with_min_inner_size([440.0, 200.0])
            .with_inner_size([1100.0, 700.0])
            .with_icon(icon),
        ..Default::default()
    };
    let uploads = flush_skipped_frames(&mut options.wgpu_options);
    let (restart_tx, restart_rx) = std::sync::mpsc::channel();
    eframe::run_native(
        concat!("xxterm ", env!("CARGO_PKG_VERSION")),
        options,
        Box::new(move |cc| {
            if let Some(state) = &cc.wgpu_render_state {
                let _ = uploads.set((state.device.clone(), state.queue.clone()));
            }
            let mut app = App::new(cc);
            app.updater = updater::Updater::start(cc.egui_ctx.clone(), restart_tx);
            if let Some(profile) = startup_profile {
                app.add_profile(&cc.egui_ctx, profile);
            }
            Ok(Box::new(app))
        }),
    )?;
    if let Ok(path) = restart_rx.try_recv() {
        if let Err(error) = std::process::Command::new(path).spawn() {
            updater::show_error(format!(
                "Update installed. Please reopen xxterm manually.\n{error}"
            ));
        }
    }
    Ok(())
}

enum TerminalTransport {
    Local(LocalPty),
    Ssh(SshPty),
}
enum TransportEvent {
    Output(Vec<u8>),
    Connected(std::sync::Arc<SshConnection>),
    Exit(String),
}
impl TerminalTransport {
    fn write(&self, data: Vec<u8>) -> Result<(), std::sync::mpsc::TrySendError<Vec<u8>>> {
        match self {
            Self::Local(pty) => pty.write(data),
            Self::Ssh(pty) => pty.write(data),
        }
    }
    fn resize(&self, size: Size) -> anyhow::Result<()> {
        match self {
            Self::Local(pty) => pty.resize(size),
            Self::Ssh(pty) => pty.resize(size),
        }
    }
    fn try_recv(&mut self) -> Option<TransportEvent> {
        match self {
            Self::Local(pty) => map_transport_recv(
                pty.output.try_recv(),
                |event| match event {
                    PtyEvent::Output(data) => TransportEvent::Output(data),
                    PtyEvent::Closed => TransportEvent::Exit("[Process exited]".into()),
                },
                |error| matches!(error, std::sync::mpsc::TryRecvError::Empty),
            ),
            Self::Ssh(pty) => map_transport_recv(
                pty.output.try_recv(),
                |event| match event {
                    SshPtyEvent::Output(data) => TransportEvent::Output(data),
                    SshPtyEvent::Connected(connection) => TransportEvent::Connected(connection),
                    SshPtyEvent::Exited(Some(code)) => {
                        TransportEvent::Exit(format!("[Process exited with code {code}]"))
                    }
                    SshPtyEvent::Exited(None) => TransportEvent::Exit("[Process exited]".into()),
                    SshPtyEvent::Failed(error) => {
                        TransportEvent::Exit(format!("[SSH failed: {error}]"))
                    }
                },
                |error| matches!(error, tokio::sync::mpsc::error::TryRecvError::Empty),
            ),
        }
    }
}

fn map_transport_recv<T, E>(
    result: Result<T, E>,
    map: impl FnOnce(T) -> TransportEvent,
    is_empty: impl FnOnce(&E) -> bool,
) -> Option<TransportEvent> {
    match result {
        Ok(event) => Some(map(event)),
        Err(error) if is_empty(&error) => None,
        Err(_) => Some(TransportEvent::Exit("[Terminal output closed]".into())),
    }
}

/// Drain in order, bounded by both message count and output bytes. A single
/// transport message is never split, and hitting either limit schedules a
/// subsequent frame even when the sender has already stopped waking us.
fn drain_terminal_events(
    mut next: impl FnMut() -> Option<TransportEvent>,
    byte_budget: usize,
) -> (Vec<TransportEvent>, bool) {
    let mut events = Vec::new();
    let mut bytes = 0usize;
    while events.len() < 32 && bytes < byte_budget {
        let Some(event) = next() else {
            return (events, false);
        };
        if matches!(event, TransportEvent::Exit(_)) {
            events.push(event);
            return (events, false);
        }
        if let TransportEvent::Output(data) = &event {
            bytes = bytes.saturating_add(data.len());
        }
        events.push(event);
    }
    (events, true)
}

#[derive(Clone)]
enum TerminalSource {
    Local(Profile),
    Ssh(Vec<ConnectionSpec>),
}

struct TerminalView {
    terminal: Terminal,
    transport: Option<TerminalTransport>,
    start_pending: bool,
    source: TerminalSource,
    label: String,
    unseen: bool,
    exited: bool,
    close_requested: bool,
    connection: Option<std::sync::Arc<SshConnection>>,
    session_id: Option<i64>,
    forward_owner: u64,
    browser: Option<Browser>,
    size: Size,
    pending_input: VecDeque<Vec<u8>>,
    pending_bytes: usize,
    error: Option<String>,
    mouse_button: MouseButton,
    mouse_motion: Option<(u32, u32, MouseButton, mouse::Modifiers, bool)>,
    wheel: mouse::WheelTracker,
    history_wheel: mouse::HistoryWheel,
    selecting: bool,
    last_selection_click: Option<(f64, egui::Pos2, u8)>,
    selection_press: Option<(f64, egui::Pos2, u8)>,
    selection_drag_pointer: Option<Pos2>,
    selection_scroll_at: f64,
    scrollbar_drag_offset: Option<f32>,
    pressed_link: Option<VisibleLink>,
    focused: bool,
    selection_flash_until: Option<std::time::Instant>,
    suppress_mouse_paste_until: Option<std::time::Instant>,
    cursor_epoch: std::time::Instant,
    ime: keyboard::ImeState,
    zoom: keyboard::Zoom,
}

impl TerminalView {
    fn new(_ctx: &egui::Context, label: String, source: TerminalSource, history: usize) -> Self {
        static NEXT_OWNER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let size = Size::new(80, 24);
        Self {
            terminal: Terminal::with_history(size, history),
            transport: None,
            start_pending: true,
            source,
            label,
            unseen: false,
            exited: false,
            close_requested: false,
            connection: None,
            session_id: None,
            forward_owner: NEXT_OWNER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            browser: None,
            size,
            pending_input: VecDeque::new(),
            pending_bytes: 0,
            error: None,
            mouse_button: MouseButton::None,
            mouse_motion: None,
            wheel: mouse::WheelTracker::default(),
            history_wheel: mouse::HistoryWheel::default(),
            selecting: false,
            last_selection_click: None,
            selection_press: None,
            selection_drag_pointer: None,
            selection_scroll_at: 0.0,
            scrollbar_drag_offset: None,
            pressed_link: None,
            focused: false,
            selection_flash_until: None,
            suppress_mouse_paste_until: None,
            cursor_epoch: std::time::Instant::now(),
            ime: keyboard::ImeState::default(),
            zoom: keyboard::Zoom::new(14),
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let ctx = ctx.clone();
        let result = match &self.source {
            TerminalSource::Local(profile) => {
                LocalPty::spawn_profile(profile, self.size, move || ctx.request_repaint())
                    .map(TerminalTransport::Local)
            }
            TerminalSource::Ssh(chain) => Ok(TerminalTransport::Ssh(SshPty::spawn(
                chain.clone(),
                self.size,
                move || ctx.request_repaint(),
            ))),
        };
        match result {
            Ok(transport) => {
                self.transport = Some(transport);
                self.exited = false;
                self.error = None;
            }
            Err(error) => {
                self.error = Some(format!("Failed to start terminal: {error:#}"));
                self.exited = true;
            }
        }
    }

    fn retire_transport(&mut self) {
        if let Some(TerminalTransport::Local(pty)) = self.transport.take() {
            std::thread::spawn(move || drop(pty));
        }
        self.connection = None;
        self.browser = None;
    }

    fn queue(&mut self, bytes: impl Into<Vec<u8>>) {
        // A blocked PTY can still produce terminal queries and mouse events.
        // Admit a paste as a unit, then bound the payload of each of the
        // transport's 64 slots as well as the queue waiting on the UI thread.
        const CHUNK: usize = 64 * 1024;
        let bytes = bytes.into();
        if bytes.is_empty() {
            return;
        }
        if self.pending_input.len() + bytes.len().div_ceil(CHUNK) > 4096
            || self.pending_bytes.saturating_add(bytes.len()) > 16 * 1024 * 1024
        {
            self.error = Some("Terminal input queue full. New input was discarded.".into());
            return;
        }
        self.pending_bytes += bytes.len();
        if bytes.len() <= CHUNK {
            self.pending_input.push_back(bytes);
        } else {
            self.pending_input
                .extend(bytes.chunks(CHUNK).map(<[u8]>::to_vec));
        }
    }

    fn queue_user_input(&mut self, bytes: impl Into<Vec<u8>>) {
        self.terminal.term.scroll_display(Scroll::Bottom);
        self.history_wheel.reset();
        self.cursor_epoch = std::time::Instant::now();
        self.queue(bytes);
    }

    fn set_terminal_focus(&mut self, focused: bool) {
        if self.focused == focused {
            return;
        }
        self.focused = focused;
        if focused {
            self.cursor_epoch = std::time::Instant::now();
        }
        if !self.exited && self.terminal.term.mode().contains(TermMode::FOCUS_IN_OUT) {
            self.queue(if focused { b"\x1b[I" } else { b"\x1b[O" }.to_vec());
        }
    }

    fn flush_input(&mut self) {
        let Some(pty) = &self.transport else { return };
        while let Some(bytes) = self.pending_input.pop_front() {
            let len = bytes.len();
            match pty.write(bytes) {
                Ok(()) => self.pending_bytes -= len,
                Err(std::sync::mpsc::TrySendError::Full(bytes)) => {
                    self.pending_input.push_front(bytes);
                    break;
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    self.error = Some("Terminal input closed".into());
                    self.pending_input.clear();
                    self.pending_bytes = 0;
                    break;
                }
            }
        }
    }
}

#[derive(Clone)]
struct SessionForm {
    id: Option<i64>,
    name: String,
    host: String,
    port: String,
    username: String,
    auth: String,
    key_path: String,
    jump: Option<i64>,
    startup: String,
    group: Option<i64>,
    adding_group: bool,
    agent_forwarding: bool,
    secret: String,
}
impl Default for SessionForm {
    fn default() -> Self {
        Self {
            id: None,
            name: String::new(),
            host: String::new(),
            port: "22".into(),
            username: String::new(),
            auth: "password".into(),
            key_path: String::new(),
            jump: None,
            startup: String::new(),
            group: None,
            adding_group: false,
            agent_forwarding: false,
            secret: String::new(),
        }
    }
}
impl From<&Session> for SessionForm {
    fn from(session: &Session) -> Self {
        Self {
            id: Some(session.id),
            name: session.name.clone(),
            host: session.host.clone(),
            port: session.port.to_string(),
            username: session.username.clone(),
            auth: session.auth_method.clone(),
            key_path: session.private_key_path.clone().unwrap_or_default(),
            jump: session.jump_host_session_id,
            startup: session.startup_command.clone().unwrap_or_default(),
            group: session.group_id,
            adding_group: false,
            agent_forwarding: session.agent_forwarding,
            secret: String::new(),
        }
    }
}
impl Drop for SessionForm {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.secret.zeroize();
    }
}

#[derive(Clone, Copy)]
enum PendingMaster {
    Connect(i64),
    Save { setup: bool },
    SaveKey { setup: bool },
    SettingsUnlock,
}

#[derive(Clone, Copy)]
enum MasterSettingsAction {
    Setup,
    Change,
}

struct MasterSettings {
    has_password: bool,
    changing: bool,
    old_password: String,
    new_password: String,
    confirmation: String,
    error: Option<String>,
    success: Option<String>,
}
impl MasterSettings {
    fn new(has_password: bool) -> Self {
        Self {
            has_password,
            changing: false,
            old_password: String::new(),
            new_password: String::new(),
            confirmation: String::new(),
            error: None,
            success: None,
        }
    }
    fn clear_passwords(&mut self) {
        use zeroize::Zeroize;
        self.old_password.zeroize();
        self.new_password.zeroize();
        self.confirmation.zeroize();
    }
}
impl Drop for MasterSettings {
    fn drop(&mut self) {
        self.clear_passwords();
    }
}

enum ConnectResolution {
    Unlock,
    Passphrase(Box<Session>),
    Ready(Vec<ConnectionSpec>),
}
struct KeyPrompt {
    target: i64,
    session: Session,
    input: String,
    save: bool,
}

struct ForwardForm {
    id: Option<i64>,
    session_id: i64,
    kind: String,
    bind: String,
    port: String,
    target: String,
    target_port: String,
    auto: bool,
    error: Option<String>,
}
impl ForwardForm {
    fn new(session_id: i64) -> Self {
        Self {
            id: None,
            session_id,
            kind: "local".into(),
            bind: String::new(),
            port: "8080".into(),
            target: String::new(),
            target_port: "80".into(),
            auto: false,
            error: None,
        }
    }
    fn from_forward(f: &PortForward) -> Self {
        Self {
            id: Some(f.id),
            session_id: f.session_id,
            kind: f.forward_type.clone(),
            bind: f.local_host.clone(),
            port: f.local_port.to_string(),
            target: f.remote_host.clone().unwrap_or_default(),
            target_port: f.remote_port.map(|p| p.to_string()).unwrap_or_default(),
            auto: f.always_start,
            error: None,
        }
    }
}

fn save_forward_form(store: &SessionStore, form: &ForwardForm) -> anyhow::Result<()> {
    let port: u16 = form
        .port
        .parse()
        .map_err(|_| anyhow::anyhow!("Bind port must be between 1 and 65535"))?;
    if port == 0 {
        anyhow::bail!("Bind port must be between 1 and 65535");
    }
    let target_port = if form.kind == "dynamic" {
        None
    } else {
        let port: u16 = form
            .target_port
            .parse()
            .map_err(|_| anyhow::anyhow!("Destination port must be between 1 and 65535"))?;
        if port == 0 {
            anyhow::bail!("Destination port must be between 1 and 65535");
        }
        Some(port)
    };
    let target = form.target.trim();
    let target = (form.kind != "dynamic" && !target.is_empty()).then(|| target.to_owned());
    if let Some(id) = form.id {
        store
            .update_port_forward(
                id,
                UpdatePortForwardInput {
                    forward_type: Some(form.kind.clone()),
                    local_port: Some(port),
                    local_host: Some(form.bind.trim().into()),
                    remote_host: Some(target),
                    remote_port: Some(target_port),
                    always_start: Some(form.auto),
                },
            )
            .map_err(|e| anyhow::anyhow!(e))?;
    } else {
        store
            .create_port_forward(CreatePortForwardInput {
                session_id: form.session_id,
                forward_type: form.kind.clone(),
                local_port: port,
                local_host: form.bind.trim().into(),
                remote_host: target,
                remote_port: target_port,
                always_start: form.auto,
            })
            .map_err(|e| anyhow::anyhow!(e))?;
    }
    Ok(())
}

enum PendingForward {
    Single { session_id: i64, id: i64 },
    All(i64),
}
impl PendingForward {
    fn single(forward: &PortForward) -> Self {
        Self::Single {
            session_id: forward.session_id,
            id: forward.id,
        }
    }

    fn session_id(&self) -> i64 {
        match self {
            Self::Single { session_id, .. } => *session_id,
            Self::All(id) => *id,
        }
    }
}

enum WorkerResult {
    Bootstrap(anyhow::Result<SessionStore>),
    Connection {
        target: i64,
        result: anyhow::Result<ConnectResolution>,
    },
    KeyValidation(Result<(), String>),
    Master {
        pending: PendingMaster,
        result: Result<(), String>,
    },
    MasterSettings {
        action: MasterSettingsAction,
        result: Result<(), String>,
    },
    EditorPicker(Option<std::path::PathBuf>),
    ProfileProgramPicker(Option<std::path::PathBuf>),
    PrivateKeyPicker(Option<std::path::PathBuf>),
    Panicked,
}
struct WorkerMessage {
    id: u64,
    result: WorkerResult,
}
enum FontEvent {
    Loaded {
        request: String,
        result: Box<Result<fonts::FontData, String>>,
        ui_font: Option<fonts::FaceData>,
        ui_bold_font: Option<fonts::FaceData>,
        ui_symbols: Option<fonts::FaceData>,
        terminal_fallbacks: Vec<(String, fonts::FaceData)>,
    },
    Listed(Result<Vec<String>, String>),
}

struct SecretInputs(std::collections::HashMap<i64, String>);
impl Drop for SecretInputs {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        for value in self.0.values_mut() {
            value.zeroize();
        }
    }
}

fn prepare_connection(
    store: &SessionStore,
    master: &MasterPasswordState,
    id: i64,
    mut passphrases: SecretInputs,
    host_key: HostKeyPolicy,
) -> anyhow::Result<ConnectResolution> {
    let mut current = Some(id);
    let mut seen = std::collections::HashSet::new();
    while let Some(next) = current {
        if !seen.insert(next) {
            anyhow::bail!("Jump host cycle detected");
        }
        let session = store.get_session(next).map_err(|e| anyhow::anyhow!(e))?;
        current = session.jump_host_session_id;
        let saved_key = session.auth_method == "key"
            && store
                .get_setting(&format!(
                    "{}{}",
                    crypto::SETTINGS_KEY_PASSPHRASE_PREFIX,
                    next
                ))
                .map_err(|e| anyhow::anyhow!(e))?
                .is_some();
        if (session.auth_method == "password" || (saved_key && !passphrases.0.contains_key(&next)))
            && !master.is_unlocked()
        {
            if !crypto::has_master_password(store).map_err(|e| anyhow::anyhow!(e))? {
                anyhow::bail!(
                    "A master password and saved credentials are required for this session"
                );
            }
            return Ok(ConnectResolution::Unlock);
        }
        if saved_key && !passphrases.0.contains_key(&next) {
            passphrases.0.insert(
                next,
                crypto::get_encrypted_key_passphrase(store, master, next)
                    .map_err(|e| anyhow::anyhow!(e))?,
            );
        }
        if session.auth_method == "key" {
            let path = session.private_key_path.as_ref().ok_or_else(|| {
                anyhow::anyhow!("No private key path configured for {}", session.name)
            })?;
            let supplied = passphrases.0.get(&next);
            match russh::keys::load_secret_key(path, supplied.map(String::as_str)) {
                Ok(_) => (),
                Err(russh::keys::Error::KeyIsEncrypted) => {
                    return Ok(ConnectResolution::Passphrase(Box::new(session)))
                }
                Err(_) if supplied.is_some() => {
                    return Ok(ConnectResolution::Passphrase(Box::new(session)))
                }
                Err(error) => {
                    anyhow::bail!("Failed to load private key for {}: {error}", session.name)
                }
            }
        }
    }
    Ok(ConnectResolution::Ready(xxterm::ssh::resolve_chain(
        store,
        master,
        id,
        &passphrases.0,
        host_key,
    )?))
}
impl Drop for KeyPrompt {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.input.zeroize();
    }
}

// Saved definitions change infrequently. Keep live status in ForwardManager
// so traffic and status updates do not require SQLite access on every repaint.
#[derive(Default)]
struct ForwardRows {
    rows: std::sync::Arc<[(String, PortForward)]>,
    loaded: Option<std::time::Instant>,
}

impl ForwardRows {
    fn snapshot(
        &mut self,
        store: Option<&SessionStore>,
    ) -> std::sync::Arc<[(String, PortForward)]> {
        if self
            .loaded
            .is_none_or(|time| time.elapsed() >= std::time::Duration::from_secs(1))
        {
            self.rows = store
                .and_then(|store| store.list_port_forwards_with_session_names().ok())
                .unwrap_or_default()
                .into();
            self.loaded = Some(std::time::Instant::now());
        }
        self.rows.clone()
    }
}

struct App {
    tabs: Vec<TerminalView>,
    active: Option<usize>,
    dragging_tab: Option<u64>,
    next_local: usize,
    profiles: Profiles,
    profile_form: Option<Profile>,
    profile_manager_open: bool,
    profile_error: Option<String>,
    profiles_writable: bool,
    bootstrap_pending: bool,
    settings: Settings,
    settings_form: Option<Settings>,
    settings_error: Option<String>,
    master_settings: Option<MasterSettings>,
    applied_scheme: String,
    font_tx: std::sync::mpsc::Sender<FontEvent>,
    font_rx: std::sync::mpsc::Receiver<FontEvent>,
    requested_font: String,
    available_fonts: Vec<String>,
    font_warning: Option<String>,
    styled_fonts_ready: bool,
    styled_fonts_pending: bool,
    forwards: ForwardManager,
    forward_manager_dialog: Option<i64>,
    forward_manager_form: Option<ForwardForm>,
    forward_form: Option<ForwardForm>,
    delete_forward: Option<i64>,
    pending_forward: Option<PendingForward>,
    pending_auto_starts: Vec<(u64, PortForward)>,
    forward_filter: Option<i64>,
    forward_rows: ForwardRows,
    store: Option<std::sync::Arc<SessionStore>>,
    sessions: Vec<Session>,
    collapsed_groups: std::collections::BTreeSet<i64>,
    collapsed_groups_writable: bool,
    master: std::sync::Arc<MasterPasswordState>,
    pending_master: Option<PendingMaster>,
    master_input: String,
    error: Option<String>,
    rename: Option<(usize, String)>,
    session_form: Option<SessionForm>,
    session_navigation: VecDeque<(egui::Event, Option<egui_winit::ClipboardShortcut>)>,
    delete_session: Option<i64>,
    group_input: String,
    key_prompt: Option<KeyPrompt>,
    host_keys: Option<host_key_dialog::HostKeyDialog>,
    transient_passphrases: std::collections::HashMap<i64, String>,
    worker_tx: std::sync::mpsc::Sender<WorkerMessage>,
    worker_rx: std::sync::mpsc::Receiver<WorkerMessage>,
    busy: Option<u64>,
    busy_cancellable: bool,
    busy_label: &'static str,
    next_job: u64,
    sidebar: SidebarPane,
    updater: updater::Updater,
    sidebar_collapsed: bool,
    show_hidden_files: bool,
}

#[derive(Clone, Copy)]
struct SessionTabFocus {
    origin: Option<egui::Id>,
}

fn session_tab_focus_id() -> egui::Id {
    egui::Id::new("xxterm-session-tab-focus")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SidebarPane {
    Sessions,
    Sftp,
    Forwards,
}

fn show_sidebar(
    ctx: &egui::Context,
    collapsed: bool,
    update_ready: bool,
    background: Color32,
    contents: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    use egui::containers::panel::PanelState;

    let frame = egui::Frame::NONE
        .fill(background)
        .inner_margin(egui::Margin::same(4));
    if collapsed {
        return egui::SidePanel::left("sidebar-collapsed")
            .resizable(false)
            .exact_width(32.0)
            .frame(frame)
            .show(ctx, contents)
            .response;
    }

    let id = egui::Id::new("sidebar-expanded");
    let preferred = PanelState::load(ctx, id).map_or(240.0, |state| state.rect.width());
    let min = if update_ready { 196.0 } else { 100.0 };
    let max = (ctx.content_rect().width() - window_chrome::MIN_ROW_WIDTH).clamp(min, 600.0);
    let response = egui::SidePanel::left(id)
        .default_width(preferred)
        .width_range(min..=max)
        .frame(frame)
        .show(ctx, |ui| {
            ui.take_available_width();
            contents(ui);
        })
        .response;

    // egui saves the rendered width. Keep the preference unless the user dragged below the cap.
    if preferred > max && response.rect.width() >= max {
        let mut rect = response.rect;
        rect.set_width(preferred);
        ctx.data_mut(|data| data.insert_persisted(id, PanelState { rect }));
    }
    response
}

fn moved_index(index: usize, from: usize, to: usize) -> usize {
    if index == from {
        to
    } else if from < to && (from + 1..=to).contains(&index) {
        index - 1
    } else if to < from && (to..from).contains(&index) {
        index + 1
    } else {
        index
    }
}

/// Reference ordering counts the other tabs whose midpoint is left of the pointer.
fn tab_drop_index(rects: &[(u64, Rect)], dragged_id: u64, x: f32) -> usize {
    rects
        .iter()
        .filter(|(id, _)| *id != dragged_id)
        .take_while(|(_, rect)| x >= rect.center().x)
        .count()
}

fn draw_sidebar_toolbar(
    ui: &mut egui::Ui,
    pane: &mut SidebarPane,
    collapsed: &mut bool,
    updater: &mut updater::Updater,
    scheme: &Scheme,
) -> bool {
    let mut settings_clicked = false;
    let foreground = scheme.ui("text", scheme.foreground());
    let subtle = scheme.ui("subtle", scheme.ansi(8));
    let hover = scheme.ui("surfaceHover", scheme.ansi(8));
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.spacing_mut().button_padding = Vec2::ZERO;
        let widgets = &mut ui.visuals_mut().widgets;
        widgets.inactive.fg_stroke.color = subtle;
        widgets.noninteractive.fg_stroke.color = subtle;
        widgets.hovered.fg_stroke.color = foreground;
        widgets.active.fg_stroke.color = foreground;
        let button = |symbol: &str, active: bool| {
            // A placeholder lets egui resolve the icon color from the button state.
            let color = if active {
                foreground
            } else {
                Color32::PLACEHOLDER
            };
            egui::Button::new(egui::RichText::new(symbol).size(14.0).color(color))
                .min_size(Vec2::splat(24.0))
                .frame(true)
                .frame_when_inactive(active)
                .fill(hover)
                .stroke(egui::Stroke::NONE)
                .corner_radius(4.0)
        };
        ui.horizontal(|ui| {
            if !*collapsed {
                if ui
                    .add(button("⚙", false))
                    .on_hover_text("Settings")
                    .clicked()
                {
                    settings_clicked = true;
                }
                for (target, symbol, label) in [
                    (SidebarPane::Sessions, "▣", "Sessions"),
                    (SidebarPane::Sftp, "⇅", "SFTP"),
                    (SidebarPane::Forwards, "⇄", "Forwards"),
                ] {
                    let active = *pane == target;
                    if ui
                        .add(button(symbol, active))
                        .on_hover_text(label)
                        .clicked()
                    {
                        *pane = target;
                    }
                }
                updater.badge(ui, scheme.ui("accent", scheme.ansi(4)));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if *collapsed { "▶" } else { "◀" };
                let tooltip = if *collapsed {
                    "Expand sidebar"
                } else {
                    "Collapse sidebar"
                };
                if ui
                    .add(button(label, false))
                    .on_hover_text(tooltip)
                    .clicked()
                {
                    *collapsed = !*collapsed;
                }
            });
        });
    });
    settings_clicked
}

fn popup_style(style: &mut egui::Style) {
    egui::containers::menu::menu_style(style);
    style.visuals.window_fill = style.visuals.widgets.noninteractive.bg_fill;
    style.visuals.widgets.noninteractive.bg_stroke = style.visuals.window_stroke;
    style.visuals.widgets.hovered.weak_bg_fill = style.visuals.widgets.hovered.bg_fill;
    style.spacing.interact_size.y = 26.0;
    style.spacing.button_padding = Vec2::new(12.0, 4.0);
    style.spacing.item_spacing.y = 0.0;
    style.spacing.menu_margin = egui::Margin::symmetric(4, 4);
    style.visuals.menu_corner_radius = egui::CornerRadius::same(4);
    for role in [egui::TextStyle::Body, egui::TextStyle::Button] {
        style.text_styles.insert(role, FontId::proportional(13.0));
    }
}

fn context_menu<'a>(response: &'a egui::Response, scheme: &Scheme) -> egui::Popup<'a> {
    let menu = scheme.ui("surfaceAlt", scheme.background());
    let highlight = scheme.ui("menuHover", scheme.ansi(8));
    egui::Popup::context_menu(response).style(move |style: &mut egui::Style| {
        popup_style(style);
        style.visuals.window_fill = menu;
        style.visuals.button_frame = true;
        let widgets = &mut style.visuals.widgets;
        for state in [&mut widgets.hovered, &mut widgets.active] {
            state.weak_bg_fill = highlight;
            state.bg_fill = highlight;
            state.expansion = 0.0;
            state.corner_radius = egui::CornerRadius::same(3);
        }
    })
}

fn delete_menu_item(ui: &mut egui::Ui, scheme: &Scheme) -> egui::Response {
    ui.add(egui::Separator::default().spacing(8.0));
    ui.button(egui::RichText::new("Delete").color(scheme.ui("danger", Color32::LIGHT_RED)))
}

enum SessionAction {
    Connect(i64),
    Edit(i64),
    Forward(i64),
    Delete(i64),
}

fn row_primary_pressed(response: &egui::Response) -> bool {
    // Keep keyboard/accessibility activation, but never toggle again on pointer release.
    (response.enabled()
        && response.contains_pointer()
        && response
            .ctx
            .input(|i| i.pointer.button_pressed(egui::PointerButton::Primary)))
        || (response.clicked() && !response.clicked_by(egui::PointerButton::Primary))
}

fn draw_session_row(
    ui: &mut egui::Ui,
    session: &Session,
    indent: bool,
    scheme: &Scheme,
) -> (egui::Response, Option<SessionAction>) {
    let background = ui.painter().add(egui::Shape::Noop);
    let response = ui
        .push_id(("session-row", session.id), |ui| {
            ui.set_min_width(ui.available_width());
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                ui.add_space(if indent { 3.0 } else { 6.0 });
                ui.horizontal(|ui| {
                    ui.add_space(if indent { 24.0 } else { 12.0 });
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&session.name)
                                    .ui_bold(ui)
                                    .size(13.0)
                                    .color(scheme.ui("text", Color32::LIGHT_GRAY)),
                            )
                            .selectable(false),
                        );
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!(
                                    "{}@{}:{}",
                                    session.username, session.host, session.port
                                ))
                                .monospace()
                                .size(10.0)
                                .color(scheme.ui("muted", Color32::GRAY)),
                            )
                            .selectable(false),
                        );
                    });
                });
                ui.add_space(6.0);
            });
        })
        .response
        .interact(Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let selection_id = egui::Id::new("sidebar-selected-session");
    let secondary_down = response.enabled()
        && response.contains_pointer()
        && ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Secondary));
    if row_primary_pressed(&response) || secondary_down {
        ui.data_mut(|data| data.insert_temp(selection_id, session.id));
        ui.ctx().request_repaint();
    }
    let selected = ui.data(|data| data.get_temp::<i64>(selection_id)) == Some(session.id);
    let fill = if selected {
        scheme.ui("selection", Color32::from_white_alpha(35))
    } else if response.hovered() {
        scheme.ui("surfaceHover", scheme.ansi(8))
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().set(
        background,
        egui::Shape::rect_filled(response.rect, 0.0, fill),
    );
    let mut action = response
        .double_clicked()
        .then_some(SessionAction::Connect(session.id));
    // egui normally opens a context menu on release. Open on press and
    // ignore that gesture's release so it cannot close or reposition the menu.
    let mut popup = context_menu(&response, scheme);
    if secondary_down {
        popup = popup.open_memory(egui::SetOpenCommand::Bool(true));
    } else if ui.input(|i| i.pointer.button_released(egui::PointerButton::Secondary))
        && egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&response))
    {
        popup = popup
            .open_memory(None)
            .close_behavior(egui::PopupCloseBehavior::IgnoreClicks);
    }
    popup.show(|ui| {
        ui.set_min_width(130.0);
        if ui.button("Edit").clicked() {
            action = Some(SessionAction::Edit(session.id));
            ui.close();
        }
        if ui.button("Connect").clicked() {
            action = Some(SessionAction::Connect(session.id));
            ui.close();
        }
        if ui.button("Port Forwards").clicked() {
            action = Some(SessionAction::Forward(session.id));
            ui.close();
        }
        if delete_menu_item(ui, scheme).clicked() {
            action = Some(SessionAction::Delete(session.id));
            ui.close();
        }
    });
    (response, action)
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_ui_bold_fallback(&cc.egui_ctx);
        cc.egui_ctx
            .options_mut(|options| options.zoom_with_keyboard = false);
        let (worker_tx, worker_rx) = std::sync::mpsc::channel();
        let (font_tx, font_rx) = std::sync::mpsc::channel();
        let mut app = Self {
            tabs: Vec::new(),
            active: None,
            dragging_tab: None,
            next_local: 1,
            profiles: Profiles::seeds(),
            profile_form: None,
            profile_manager_open: false,
            profile_error: None,
            profiles_writable: true,
            bootstrap_pending: true,
            settings: Settings::default(),
            settings_form: None,
            settings_error: None,
            master_settings: None,
            applied_scheme: String::new(),
            font_tx,
            font_rx,
            requested_font: String::new(),
            available_fonts: Vec::new(),
            font_warning: None,
            styled_fonts_ready: false,
            styled_fonts_pending: false,
            forwards: {
                let ctx = cc.egui_ctx.clone();
                ForwardManager::new(move || ctx.request_repaint())
            },
            forward_manager_dialog: None,
            forward_manager_form: None,
            forward_form: None,
            delete_forward: None,
            pending_forward: None,
            pending_auto_starts: Vec::new(),
            forward_filter: None,
            forward_rows: ForwardRows::default(),
            store: None,
            sessions: Vec::new(),
            collapsed_groups: Default::default(),
            collapsed_groups_writable: true,
            master: std::sync::Arc::new(MasterPasswordState::new()),
            pending_master: None,
            master_input: String::new(),
            error: None,
            rename: None,
            session_form: None,
            session_navigation: VecDeque::new(),
            delete_session: None,
            group_input: String::new(),
            key_prompt: None,
            host_keys: None,
            transient_passphrases: Default::default(),
            worker_tx,
            worker_rx,
            busy: None,
            busy_cancellable: false,
            busy_label: "Checking credentials",
            next_job: 0,
            sidebar: SidebarPane::Sessions,
            updater: updater::Updater::default(),
            sidebar_collapsed: false,
            show_hidden_files: false,
        };
        app.start_worker(&cc.egui_ctx, false, || {
            WorkerResult::Bootstrap(open_native_store())
        });
        let sender = app.font_tx.clone();
        let ctx = cc.egui_ctx.clone();
        std::thread::spawn(move || {
            let result = fonts::list_monospace().map_err(|error| format!("{error:#}"));
            let _ = sender.send(FontEvent::Listed(result));
            ctx.request_repaint();
        });
        app
    }

    fn add_local(&mut self, ctx: &egui::Context) {
        let profile = self.profiles.default_profile().clone();
        self.add_profile(ctx, profile);
    }

    fn add_profile(&mut self, ctx: &egui::Context, profile: Profile) {
        let label = format!("{} {}", profile.name, self.next_local);
        self.next_local += 1;
        self.tabs.push(TerminalView::new(
            ctx,
            label,
            TerminalSource::Local(profile),
            self.settings.scrollback,
        ));
        self.select_tab(self.tabs.len() - 1);
    }

    fn save_profiles(&mut self, candidate: Profiles) -> anyhow::Result<()> {
        if !self.profiles_writable {
            anyhow::bail!(
                "Saved profiles are unavailable; restart after resolving the storage error"
            );
        }
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Settings are not ready"))?;
        candidate.save(store)?;
        self.profiles = candidate;
        Ok(())
    }

    fn open_settings(&mut self) {
        let status = self
            .store
            .as_ref()
            .ok_or_else(|| "Settings unavailable".to_string())
            .and_then(|store| crypto::has_master_password(store));
        match status {
            Ok(has_password) => {
                self.settings_form = Some(self.settings.clone());
                self.settings_error = None;
                self.master_settings = Some(MasterSettings::new(has_password));
            }
            Err(error) => self.error = Some(format!("Cannot open settings: {error}")),
        }
    }

    fn submit_master_settings(&mut self, action: MasterSettingsAction, ctx: &egui::Context) {
        if self.busy.is_some() {
            return;
        }
        let Some(form) = &mut self.master_settings else {
            return;
        };
        form.error = None;
        form.success = None;
        if form.new_password.encode_utf16().count() < 4 {
            form.error = Some("New master password must be at least 4 characters".into());
            return;
        }
        if form.new_password != form.confirmation {
            form.error = Some("Passwords do not match".into());
            return;
        }
        let Some(store) = self.store.clone() else {
            form.error = Some("Settings unavailable".into());
            return;
        };
        let master = self.master.clone();
        let old = zeroize::Zeroizing::new(form.old_password.clone());
        let new = zeroize::Zeroizing::new(form.new_password.clone());
        self.start_worker(ctx, false, move || {
            let result = match action {
                MasterSettingsAction::Setup => crypto::set_master_password(&store, &master, &new),
                MasterSettingsAction::Change => {
                    crypto::change_master_password(&store, &master, &old, &new)
                }
            };
            WorkerResult::MasterSettings { action, result }
        });
    }

    fn save_profile_manager_form(&mut self) {
        let Some(mut profile) = self.profile_form.clone() else {
            return;
        };
        profile.name = profile.name.trim().into();
        profile.program = profile.program.trim().into();
        profile.args = profile.args.trim().into();
        profile.cwd = profile.cwd.trim().into();
        if profile.name.is_empty() || profile.program.is_empty() {
            self.profile_error = Some("Name and program are required".into());
            return;
        }
        let mut candidate = self.profiles.clone();
        if let Some(existing) = candidate.profiles.iter_mut().find(|p| p.id == profile.id) {
            if profile.id == candidate.default_id {
                self.profile_error = Some(
                    "The default profile cannot be edited. Set another profile as default first."
                        .into(),
                );
                return;
            }
            *existing = profile.clone();
        } else {
            candidate.profiles.push(profile.clone());
        }
        match self.save_profiles(candidate) {
            Ok(()) => {
                self.profile_form = None;
                self.profile_manager_open = false;
                self.profile_error = None;
            }
            Err(error) => self.profile_error = Some(format!("{error:#}")),
        }
    }

    fn update_profile_manager_selection(&mut self, make_default: bool, remove: bool) {
        let Some(profile) = self.profile_form.as_ref() else {
            return;
        };
        let id = profile.id.clone();
        let mut candidate = self.profiles.clone();
        let exists = candidate.profiles.iter().any(|profile| profile.id == id);
        if !exists {
            self.profile_error = Some("The selected profile no longer exists".into());
            return;
        }
        if remove {
            if id == candidate.default_id {
                self.profile_error = Some("The default profile cannot be deleted".into());
                return;
            }
            candidate.profiles.retain(|profile| profile.id != id);
        } else if make_default {
            candidate.default_id = id;
        } else {
            return;
        }

        match self.save_profiles(candidate) {
            Ok(()) => {
                self.profile_form = if remove {
                    profiles::new_id().ok().map(|id| Profile {
                        id,
                        name: String::new(),
                        program: String::new(),
                        args: String::new(),
                        cwd: String::new(),
                        platform: profiles::platform().into(),
                    })
                } else {
                    self.profiles
                        .profiles
                        .iter()
                        .find(|profile| profile.id == self.profiles.default_id)
                        .cloned()
                };
                self.profile_error = None;
            }
            Err(error) => self.profile_error = Some(format!("{error:#}")),
        }
    }

    fn refresh_sessions(&mut self) {
        self.forward_rows.loaded = None;
        if let Some(store) = &self.store {
            match store.list_sessions() {
                Ok(sessions) => self.sessions = sessions,
                Err(error) => self.error = Some(error),
            }
        }
    }

    fn toggle_group(&mut self, id: i64) {
        let mut next = self.collapsed_groups.clone();
        if !next.remove(&id) {
            next.insert(id);
        }
        if self.collapsed_groups_writable {
            if let Some(store) = &self.store {
                if let Err(error) = session_groups::save_collapsed(store, &next) {
                    self.error = Some(format!("Cannot save group state: {error}"));
                }
            }
        }
        self.collapsed_groups = next;
    }

    fn import_ssh_config(&mut self) {
        let result = (|| -> anyhow::Result<()> {
            let store = self
                .store
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Settings database unavailable"))?;
            let path = dirs::home_dir()
                .ok_or_else(|| anyhow::anyhow!("Home directory unavailable"))?
                .join(".ssh")
                .join("config");
            let entries =
                xxterm::ssh_config::parse_ssh_config(&path).map_err(|e| anyhow::anyhow!(e))?;
            store
                .import_from_ssh_config(entries)
                .map_err(|e| anyhow::anyhow!(e))?;
            Ok(())
        })();
        if let Err(error) = result {
            self.error = Some(format!("SSH config import failed: {error:#}"));
        }
        self.refresh_sessions();
    }

    fn start_worker(
        &mut self,
        ctx: &egui::Context,
        cancellable: bool,
        work: impl FnOnce() -> WorkerResult + Send + 'static,
    ) {
        if self.busy.is_some() {
            return;
        }
        self.next_job = self.next_job.wrapping_add(1);
        let id = self.next_job;
        let sender = self.worker_tx.clone();
        let ctx = ctx.clone();
        self.busy = Some(id);
        self.busy_cancellable = cancellable;
        self.busy_label = "Checking credentials";
        if let Err(error) = std::thread::Builder::new()
            .name("xxterm-credentials".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                    .unwrap_or(WorkerResult::Panicked);
                let _ = sender.send(WorkerMessage { id, result });
                ctx.request_repaint();
            })
        {
            self.busy = None;
            self.busy_cancellable = false;
            self.error = Some(format!("Cannot start background operation: {error}"));
        }
    }

    fn cancel_worker(&mut self) {
        if self.busy.is_some() && self.busy_cancellable {
            self.busy = None;
            self.pending_forward = None;
            self.busy_cancellable = false;
            if self.key_prompt.is_none() {
                self.clear_transient_passphrases();
            }
        }
    }

    fn connect_session(&mut self, id: i64, ctx: &egui::Context) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let master = self.master.clone();
        let passphrases = SecretInputs(self.transient_passphrases.clone());
        let host_keys = self
            .host_keys
            .get_or_insert_with(|| host_key_dialog::HostKeyDialog::new(store.clone(), ctx.clone()));
        let policy = HostKeyPolicy::Confirm(host_keys.verifier.clone());
        self.start_worker(ctx, true, move || WorkerResult::Connection {
            target: id,
            result: prepare_connection(&store, &master, id, passphrases, policy),
        });
    }

    fn request_forward_start(&mut self, request: PendingForward, ctx: &egui::Context) {
        if self.busy.is_some() || self.pending_forward.is_some() {
            return;
        }
        let session_id = request.session_id();
        self.pending_forward = Some(request);
        self.connect_session(session_id, ctx);
        if self.busy.is_none() {
            self.pending_forward = None;
        }
    }

    fn stop_all_forwards(&mut self, session_id: i64) {
        self.pending_auto_starts
            .retain(|(_, forward)| forward.session_id != session_id);
        self.forwards.stop_session(session_id);
    }

    fn stop_forward(&mut self, id: i64) {
        self.pending_auto_starts
            .retain(|(_, forward)| forward.id != id);
        self.forwards.stop(id);
    }

    fn apply_connection_result(
        &mut self,
        id: i64,
        ctx: &egui::Context,
        result: anyhow::Result<ConnectResolution>,
    ) {
        match result {
            Ok(ConnectResolution::Unlock) => {
                self.master_input.clear();
                self.pending_master = Some(PendingMaster::Connect(id));
            }
            Ok(ConnectResolution::Passphrase(session)) => {
                self.key_prompt = Some(KeyPrompt {
                    target: id,
                    session: *session,
                    input: String::new(),
                    save: false,
                });
            }
            Ok(ConnectResolution::Ready(chain)) => {
                if let Some(request) = self.pending_forward.take() {
                    if request.session_id() != id {
                        self.error = Some("Forward session changed during connection".into());
                    } else {
                        let definitions = self
                            .store
                            .as_ref()
                            .ok_or_else(|| "Settings unavailable".to_string())
                            .and_then(|store| match request {
                                PendingForward::Single { id: forward_id, .. } => {
                                    let forward = store.get_port_forward(forward_id)?;
                                    if forward.session_id != id {
                                        return Err(format!("Port forward {forward_id} not found"));
                                    }
                                    Ok(vec![forward])
                                }
                                PendingForward::All(session_id) => {
                                    store.list_port_forwards(session_id)
                                }
                            });
                        match definitions {
                            Ok(forwards) => {
                                for forward in forwards {
                                    let forward_id = forward.id;
                                    if let Err(error) = self.forwards.start(forward, chain.clone())
                                    {
                                        self.error = Some(format!(
                                            "Cannot start forward {forward_id}: {error:#}"
                                        ));
                                    }
                                }
                            }
                            Err(error) => {
                                self.error = Some(format!("Cannot load forwards: {error}"))
                            }
                        }
                    }
                    self.clear_transient_passphrases();
                    return;
                }
                let label = self
                    .sessions
                    .iter()
                    .find(|s| s.id == id)
                    .map(|s| s.name.clone())
                    .unwrap_or_else(|| "SSH".into());
                let mut tab = TerminalView::new(
                    ctx,
                    label,
                    TerminalSource::Ssh(chain),
                    self.settings.scrollback,
                );
                tab.session_id = Some(id);
                self.tabs.push(tab);
                self.select_tab(self.tabs.len() - 1);
                self.clear_transient_passphrases();
            }
            Err(error) => {
                self.pending_forward = None;
                self.clear_transient_passphrases();
                self.error = Some(format!("Cannot connect: {error:#}"));
            }
        }
    }

    fn clear_transient_passphrases(&mut self) {
        use zeroize::Zeroize;
        for value in self.transient_passphrases.values_mut() {
            value.zeroize();
        }
        self.transient_passphrases.clear();
    }

    fn submit_key_prompt(&mut self, ctx: &egui::Context) {
        let Some(prompt) = &self.key_prompt else {
            return;
        };
        let path = prompt
            .session
            .private_key_path
            .as_deref()
            .unwrap_or_default()
            .to_owned();
        let secret = zeroize::Zeroizing::new(prompt.input.clone());
        self.start_worker(ctx, true, move || {
            WorkerResult::KeyValidation(
                russh::keys::load_secret_key(path, Some(secret.as_str()))
                    .map(|_| ())
                    .map_err(|error| format!("Incorrect private key passphrase: {error}")),
            )
        });
    }

    fn finish_key_prompt(&mut self, ctx: &egui::Context) {
        let Some(prompt) = &self.key_prompt else {
            return;
        };
        if prompt.save && !self.master.is_unlocked() {
            let Some(store) = &self.store else {
                self.error = Some("Settings unavailable".into());
                return;
            };
            match crypto::has_master_password(store) {
                Ok(has_master) => {
                    self.master_input.clear();
                    self.pending_master = Some(PendingMaster::SaveKey { setup: !has_master });
                }
                Err(error) => self.error = Some(error),
            }
            return;
        }
        if prompt.save {
            let result = self
                .store
                .as_ref()
                .ok_or_else(|| "Settings unavailable".to_string())
                .and_then(|store| {
                    crypto::encrypt_and_store_key_passphrase(
                        store,
                        &self.master,
                        prompt.session.id,
                        &prompt.input,
                    )
                });
            if let Err(error) = result {
                self.error = Some(error);
                return;
            }
        }
        let target = prompt.target;
        self.transient_passphrases
            .insert(prompt.session.id, prompt.input.clone());
        self.key_prompt = None;
        self.connect_session(target, ctx);
    }

    fn submit_master(&mut self, pending: PendingMaster, ctx: &egui::Context) {
        if self.master_input.is_empty() {
            self.error = Some("Master password cannot be empty".into());
            return;
        }
        let Some(store) = self.store.clone() else {
            self.error = Some("Settings unavailable".into());
            return;
        };
        let master = self.master.clone();
        let secret = zeroize::Zeroizing::new(std::mem::take(&mut self.master_input));
        let setup = matches!(
            pending,
            PendingMaster::Save { setup: true } | PendingMaster::SaveKey { setup: true }
        );
        self.start_worker(ctx, false, move || {
            let result = if setup {
                crypto::set_master_password(&store, &master, &secret)
            } else {
                crypto::unlock_master_password(&store, &master, &secret)
            };
            WorkerResult::Master { pending, result }
        });
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        while let Ok(message) = self.worker_rx.try_recv() {
            if self.busy != Some(message.id) {
                continue;
            }
            self.busy = None;
            self.busy_cancellable = false;
            match message.result {
                WorkerResult::Bootstrap(Ok(store)) => {
                    match session_groups::load_collapsed(&store) {
                        Ok(groups) => self.collapsed_groups = groups,
                        Err(error) => {
                            self.collapsed_groups_writable = false;
                            self.error = Some(format!("{error}. Saved state was retained."));
                        }
                    }
                    match Settings::load(&store) {
                        Ok(settings) => self.settings = settings,
                        Err(error) => {
                            self.error = Some(format!("Cannot load display settings: {error}"))
                        }
                    }
                    match Profiles::load(&store) {
                        Ok(profiles) => self.profiles = profiles,
                        Err(error) => {
                            self.profiles_writable = false;
                            self.error = Some(format!("Cannot load terminal profiles: {error:#}. Saved data was retained."));
                        }
                    }
                    #[cfg(any(debug_assertions, feature = "visual-probes"))]
                    if std::env::var_os("XXTERM_VISUAL_PROFILE_MANAGER").is_some() {
                        match profiles::new_id() {
                            Ok(id) => {
                                self.profile_form = Some(Profile {
                                    id,
                                    name: String::new(),
                                    program: String::new(),
                                    args: String::new(),
                                    cwd: String::new(),
                                    platform: profiles::platform().into(),
                                });
                                self.profile_manager_open = true;
                            }
                            Err(error) => {
                                self.error =
                                    Some(format!("Cannot create visual profile draft: {error:#}"));
                            }
                        }
                    }
                    self.store = Some(std::sync::Arc::new(store));
                    self.refresh_sessions();
                    #[cfg(any(debug_assertions, feature = "visual-probes"))]
                    {
                        if std::env::var_os("XXTERM_VISUAL_FORWARD_PANE").is_some() {
                            self.sidebar = SidebarPane::Forwards;
                        }
                        if std::env::var_os("XXTERM_VISUAL_FORWARD_MANAGER").is_some() {
                            self.forward_manager_dialog = self.sessions.first().map(|s| s.id);
                            self.forward_manager_form =
                                self.forward_manager_dialog.map(ForwardForm::new);
                        }
                    }
                    self.bootstrap_pending = false;
                }
                WorkerResult::Bootstrap(Err(error)) => {
                    self.profiles_writable = false;
                    self.error = Some(format!("Cannot open native settings: {error:#}"));
                    self.bootstrap_pending = false;
                }
                WorkerResult::Connection { target, result } => {
                    self.apply_connection_result(target, ctx, result)
                }
                WorkerResult::KeyValidation(Ok(())) => self.finish_key_prompt(ctx),
                WorkerResult::KeyValidation(Err(error)) => self.error = Some(error),
                WorkerResult::Master {
                    pending,
                    result: Ok(()),
                } => {
                    self.pending_master = None;
                    match pending {
                        PendingMaster::Connect(id) => self.connect_session(id, ctx),
                        PendingMaster::Save { .. } => self.save_session(),
                        PendingMaster::SaveKey { .. } => self.finish_key_prompt(ctx),
                        PendingMaster::SettingsUnlock => {
                            if let Some(form) = &mut self.master_settings {
                                form.error = None;
                                form.success = Some("Master password unlocked".into());
                            }
                        }
                    }
                }
                WorkerResult::Master {
                    result: Err(error), ..
                } => self.error = Some(error),
                WorkerResult::MasterSettings { action, result } => {
                    if let Some(form) = &mut self.master_settings {
                        match result {
                            Ok(()) => {
                                form.has_password = true;
                                form.changing = false;
                                form.clear_passwords();
                                form.error = None;
                                form.success = Some(
                                    match action {
                                        MasterSettingsAction::Setup => {
                                            "Master password set successfully"
                                        }
                                        MasterSettingsAction::Change => {
                                            "Master password changed successfully"
                                        }
                                    }
                                    .into(),
                                );
                            }
                            Err(error) => {
                                form.error = Some(error);
                                form.success = None;
                            }
                        }
                    }
                }
                WorkerResult::EditorPicker(path) => {
                    if let (Some(path), Some(form)) = (path, self.settings_form.as_mut()) {
                        form.code_editor = path.to_string_lossy().into_owned();
                    }
                }
                WorkerResult::ProfileProgramPicker(path) => {
                    if let (Some(path), Some(form)) = (path, self.profile_form.as_mut()) {
                        form.program = path.to_string_lossy().into_owned();
                    }
                }
                WorkerResult::PrivateKeyPicker(path) => {
                    if let (Some(path), Some(form)) = (path, self.session_form.as_mut()) {
                        form.key_path = path.to_string_lossy().into_owned();
                    }
                }
                WorkerResult::Panicked => {
                    self.pending_forward = None;
                    self.error = Some("Background operation failed".into());
                }
            }
        }
    }

    fn save_session(&mut self) {
        let Some(form) = self.session_form.clone() else {
            return;
        };
        let result = (|| -> anyhow::Result<bool> {
            let store = self
                .store
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Settings database unavailable"))?;
            let port: u16 = form
                .port
                .parse()
                .map_err(|_| anyhow::anyhow!("Port must be a number from 1 to 65535"))?;
            if port == 0
                || form.name.trim().is_empty()
                || form.host.trim().is_empty()
                || form.username.trim().is_empty()
            {
                anyhow::bail!("Name, host, username and a valid port are required");
            }
            if !form.secret.is_empty() && !self.master.is_unlocked() {
                let setup = !crypto::has_master_password(store).map_err(|e| anyhow::anyhow!(e))?;
                self.master_input.clear();
                self.pending_master = Some(PendingMaster::Save { setup });
                return Ok(false);
            }
            let key_path =
                (!form.key_path.trim().is_empty()).then(|| form.key_path.trim().to_owned());
            let startup = (!form.startup.trim().is_empty()).then(|| form.startup.trim().to_owned());
            let session = if let Some(id) = form.id {
                store
                    .update_session(
                        id,
                        UpdateSessionInput {
                            name: Some(form.name.trim().into()),
                            host: Some(form.host.trim().into()),
                            port: Some(port),
                            username: Some(form.username.trim().into()),
                            auth_method: Some(form.auth.clone()),
                            agent_forwarding: Some(form.agent_forwarding),
                            private_key_path: key_path,
                            jump_host_session_id: form.jump,
                            startup_command: startup,
                            group_id: form.group,
                        },
                    )
                    .map_err(|e| anyhow::anyhow!(e))?
            } else {
                store
                    .create_session(CreateSessionInput {
                        name: form.name.trim().into(),
                        host: form.host.trim().into(),
                        port,
                        username: form.username.trim().into(),
                        auth_method: form.auth.clone(),
                        agent_forwarding: form.agent_forwarding,
                        private_key_path: key_path,
                        jump_host_session_id: form.jump,
                        startup_command: startup,
                        group_id: form.group,
                    })
                    .map_err(|e| anyhow::anyhow!(e))?
            };
            if !form.secret.is_empty() {
                let saved = crypto::encrypt_and_store_password(
                    store,
                    &self.master,
                    session.id,
                    &form.secret,
                );
                if let Err(error) = saved {
                    if form.id.is_none() {
                        let _ = store.delete_session(session.id);
                    }
                    anyhow::bail!("Failed to save credentials: {error}");
                }
            }
            Ok(true)
        })();
        match result {
            Ok(true) => {
                self.session_form = None;
                self.refresh_sessions();
            }
            Ok(false) => (),
            Err(error) => self.error = Some(format!("Cannot save session: {error:#}")),
        }
    }

    fn remove_session(&mut self, id: i64) {
        self.stop_all_forwards(id);
        if let Some(store) = &self.store {
            let result = store
                .delete_session(id)
                .and_then(|_| crypto::delete_encrypted_password(store, id))
                .and_then(|_| crypto::delete_encrypted_key_passphrase(store, id));
            if let Err(error) = result {
                self.error = Some(format!("Cannot delete session: {error}"));
            }
        }
        self.refresh_sessions();
    }

    fn close_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if self.dragging_tab == Some(self.tabs[index].forward_owner) {
            self.dragging_tab = None;
        }
        self.forwards.stop_owned(self.tabs[index].forward_owner);
        self.tabs.remove(index);
        let closed_active_tab = self.active == Some(index);
        self.active = match (self.active, self.tabs.len()) {
            (_, 0) => None,
            (Some(active), _) if active > index => Some(active - 1),
            (Some(active), _) if active == index => None,
            (active, _) => active,
        };
        if closed_active_tab && !self.tabs.is_empty() {
            self.select_tab(index.min(self.tabs.len() - 1));
        } else {
            self.sync_sidebar();
        }
    }

    fn reorder_tab(&mut self, from: usize, to: usize) {
        if from >= self.tabs.len() || to >= self.tabs.len() || from == to {
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active = self.active.map(|index| moved_index(index, from, to));
        if let Some((index, _)) = &mut self.rename {
            *index = moved_index(*index, from, to);
        }
    }

    fn select_tab(&mut self, index: usize) {
        self.tabs[index].unseen = false;
        if self.active != Some(index) {
            self.active = Some(index);
            if self.tabs[index].supports_sftp() {
                self.sidebar = SidebarPane::Sftp;
            } else {
                self.sync_sidebar();
            }
        }
    }

    fn sync_sidebar(&mut self) {
        if self.sidebar == SidebarPane::Sftp
            && !self
                .active
                .and_then(|index| self.tabs.get(index))
                .is_some_and(TerminalView::supports_sftp)
        {
            self.sidebar = SidebarPane::Sessions;
        }
    }

    fn defer_auto_start(&mut self, owner: u64, forward: PortForward) {
        if let Some(pending) = self
            .pending_auto_starts
            .iter_mut()
            .find(|(_, existing)| existing.id == forward.id)
        {
            *pending = (owner, forward);
        } else {
            self.pending_auto_starts.push((owner, forward));
        }
    }

    fn poll_pending_auto_starts(&mut self, ctx: &egui::Context) {
        if self.pending_auto_starts.is_empty() {
            return;
        }
        let connections: std::collections::HashMap<_, _> = self
            .tabs
            .iter()
            .filter(|tab| !tab.exited)
            .filter_map(|tab| {
                Some((
                    tab.forward_owner,
                    (
                        tab.session_id?,
                        match &tab.source {
                            TerminalSource::Ssh(chain) if tab.connection.is_some() => chain.clone(),
                            _ => return None,
                        },
                    ),
                ))
            })
            .collect();
        let pending = std::mem::take(&mut self.pending_auto_starts);
        for (owner, forward) in pending {
            let Some((session_id, chain)) = connections.get(&owner) else {
                continue;
            };
            if *session_id != forward.session_id {
                continue;
            }
            match self.forwards.status(forward.id) {
                ForwardStatus::Starting | ForwardStatus::Active { .. } => continue,
                ForwardStatus::Stopping => {
                    self.pending_auto_starts.push((owner, forward));
                    continue;
                }
                ForwardStatus::Stopped | ForwardStatus::Failed(_) => {}
            }
            let Some(store) = &self.store else {
                continue;
            };
            let current = match store.list_port_forwards(forward.session_id) {
                Ok(forwards) => forwards
                    .into_iter()
                    .find(|candidate| candidate.id == forward.id && candidate.always_start),
                Err(error) => {
                    self.error = Some(error);
                    continue;
                }
            };
            let Some(current) = current else {
                continue;
            };
            if let Err(error) = self.forwards.start_auto(current, chain.clone(), owner) {
                self.error = Some(format!("Cannot restart auto-start forward: {error:#}"));
            }
        }
        if !self.pending_auto_starts.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.master_input.zeroize();
        self.clear_transient_passphrases();
    }
}

fn open_native_store() -> anyhow::Result<SessionStore> {
    let home = native_home()?;
    open_native_store_at(&home)
}

fn native_home() -> anyhow::Result<std::path::PathBuf> {
    // An isolated home allows repeatable desktop comparisons without touching
    // either application's real database. Normal launches use the OS home.
    std::env::var_os("XXTERM_NATIVE_HOME")
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(dirs::home_dir)
        .ok_or_else(|| anyhow::anyhow!("Home directory unavailable"))
}

fn native_database_path() -> anyhow::Result<std::path::PathBuf> {
    Ok(native_home()?
        .join(".config")
        .join("xxterm-native")
        .join("xxterm.db"))
}

fn open_native_store_at(home: &std::path::Path) -> anyhow::Result<SessionStore> {
    let native_dir = home.join(".config").join("xxterm-native");
    std::fs::create_dir_all(&native_dir)?;
    let native = native_dir.join("xxterm.db");
    let original = home.join(".config").join("xxterm").join("xxterm.db");
    migration::open_native_store(&original, &native)
        .map(|(store, _)| store)
        .map_err(anyhow::Error::msg)
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        window_chrome::handle_resize(ctx, raw_input);
        let mut shortcuts = egui_winit::take_clipboard_shortcuts(ctx, raw_input.viewport_id);
        let supported_modifiers = |modifiers: egui::Modifiers| {
            modifiers == egui::Modifiers::NONE || modifiers == egui::Modifiers::SHIFT
        };
        let plain_navigation = |event: &egui::Event| {
            matches!(
                event,
                egui::Event::Key {
                    key: Key::Tab
                        | Key::ArrowUp
                        | Key::ArrowDown
                        | Key::ArrowLeft
                        | Key::ArrowRight
                        | Key::Home
                        | Key::End
                        | Key::Enter
                        | Key::Escape,
                    modifiers,
                    ..
                } if supported_modifiers(*modifiers)
            )
        };
        let plain_key_or_text = |event: &egui::Event| {
            matches!(
                event,
                egui::Event::Key {
                    modifiers,
                    ..
                } if supported_modifiers(*modifiers)
            ) || matches!(
                event,
                egui::Event::Text(_) | egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_)
            )
        };
        let eligible = self.session_form.is_some()
            && self.pending_master.is_none()
            && self.busy.is_none()
            && raw_input.viewport_id == egui::ViewportId::ROOT
            && raw_input.focused
            && raw_input.events.iter().all(plain_key_or_text);
        let mut shortcut_iter = shortcuts.iter().copied();
        let mut next_shortcut = shortcut_iter.next();
        let event_shortcuts: Vec<_> = raw_input
            .events
            .iter()
            .map(|event| {
                let matches_shortcut = next_shortcut.is_some_and(|shortcut| match event {
                    egui::Event::Copy => !shortcut.cut && !shortcut.paste,
                    egui::Event::Cut => shortcut.cut,
                    egui::Event::Paste(_) => shortcut.paste,
                    _ => false,
                });
                if matches_shortcut {
                    let matched = next_shortcut;
                    next_shortcut = shortcut_iter.next();
                    matched
                } else {
                    None
                }
            })
            .collect();
        let eligible = eligible && next_shortcut.is_none();
        let has_navigation = raw_input.events.iter().any(|event| {
            plain_navigation(event) && matches!(event, egui::Event::Key { pressed: true, .. })
        });
        if eligible && (!self.session_navigation.is_empty() || has_navigation) {
            self.session_navigation
                .extend(raw_input.events.drain(..).zip(event_shortcuts));
            shortcuts.clear();
            let mut sent_action = false;
            let mut sent_navigation = false;
            while let Some((event, _)) = self.session_navigation.front() {
                let is_navigation = plain_navigation(event)
                    && matches!(event, egui::Event::Key { pressed: true, .. });
                let is_action = matches!(
                    event,
                    egui::Event::Key { pressed: true, .. }
                        | egui::Event::Text(_)
                        | egui::Event::Copy
                        | egui::Event::Cut
                        | egui::Event::Paste(_)
                );
                if (is_navigation && sent_action) || (sent_navigation && is_action) {
                    break;
                }
                sent_navigation |= is_navigation;
                sent_action |= is_action;
                let (event, shortcut) = self.session_navigation.pop_front().expect("event exists");
                raw_input.events.push(event);
                if let Some(shortcut) = shortcut {
                    shortcuts.push(shortcut);
                }
            }
            if let Some(modifiers) = raw_input.events.iter().find_map(|event| match event {
                egui::Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            }) {
                raw_input.modifiers = modifiers;
            }
            if !self.session_navigation.is_empty() {
                ctx.request_repaint();
            }
        } else if !self.session_navigation.is_empty() {
            // Do not delay unrelated input or detach clipboard metadata from it.
            let mut pending = Vec::new();
            let mut pending_shortcuts = Vec::new();
            for (event, shortcut) in self.session_navigation.drain(..) {
                pending.push(event);
                if let Some(shortcut) = shortcut {
                    pending_shortcuts.push(shortcut);
                }
            }
            pending.append(&mut raw_input.events);
            pending_shortcuts.append(&mut shortcuts);
            raw_input.events = pending;
            shortcuts = pending_shortcuts;
        }
        if self.session_form.is_some() && self.pending_master.is_none() && self.busy.is_none() {
            let pointer_pressed = raw_input.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::PointerButton { pressed: true, .. }
                        | egui::Event::WindowFocused(false)
                )
            });
            if pointer_pressed {
                ctx.data_mut(|data| data.remove::<SessionTabFocus>(session_tab_focus_id()));
            }
            if raw_input.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key {
                        key: Key::Tab,
                        pressed: true,
                        ..
                    }
                )
            }) {
                let origin = ctx.memory(|memory| memory.focused());
                ctx.data_mut(|data| {
                    data.insert_temp(session_tab_focus_id(), SessionTabFocus { origin })
                });
                ctx.request_repaint();
            }
        } else {
            ctx.data_mut(|data| data.remove::<SessionTabFocus>(session_tab_focus_id()));
        }
        ctx.data_mut(|data| data.insert_temp(clipboard_shortcuts_id(), shortcuts));
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if !ctx.input(|i| i.focused) {
            if let Some(state) = frame.wgpu_render_state() {
                wait_for_uploads(&state.device);
            }
        }
        install_ui_bold_fallback(ctx);
        self.poll_worker(ctx);
        let confirming_host = self.host_keys.as_mut().is_some_and(|dialog| dialog.poll());
        if self.styled_fonts_pending {
            self.styled_fonts_ready = true;
            self.styled_fonts_pending = false;
        }
        let appearance = self
            .settings_form
            .as_ref()
            .unwrap_or(&self.settings)
            .clone();
        if self.requested_font != appearance.font_family {
            self.requested_font = appearance.font_family.clone();
            let request = self.requested_font.clone();
            let sender = self.font_tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let result = fonts::load(&request).map_err(|error| format!("{error:#}"));
                let terminal_fallbacks = result
                    .as_ref()
                    .map(|font| fonts::load_terminal_fallbacks(&request, &font.family))
                    .unwrap_or_default();
                if let Some((_, face)) = terminal_fallbacks
                    .iter()
                    .find(|(family, _)| family.eq_ignore_ascii_case("Segoe UI Emoji"))
                {
                    sftp_icons::install(&ctx, face);
                }
                let ui_faces =
                    fonts::load("Segoe UI, SF Pro Text, Cantarell, Noto Sans, Arial").ok();
                let (ui_font, ui_bold_font) = ui_faces
                    .map(|font| (Some(font.regular), font.bold))
                    .unwrap_or_default();
                let ui_symbols = fonts::load("Segoe UI Symbol").ok().map(|font| font.regular);
                let _ = sender.send(FontEvent::Loaded {
                    request,
                    result: Box::new(result),
                    ui_font,
                    ui_bold_font,
                    ui_symbols,
                    terminal_fallbacks,
                });
                ctx.request_repaint();
            });
        }
        while let Ok(event) = self.font_rx.try_recv() {
            match event {
                FontEvent::Loaded {
                    request,
                    result,
                    ui_font,
                    ui_bold_font,
                    ui_symbols,
                    terminal_fallbacks,
                } if request == self.requested_font => {
                    let mut definitions = egui::FontDefinitions::default();
                    install_ui_fonts(&mut definitions, ui_font, ui_bold_font, ui_symbols);
                    let terminal_font = match *result {
                        Ok(data) => {
                            self.font_warning = None;
                            Some(data)
                        }
                        Err(error) => {
                            self.font_warning =
                                Some(format!("{error}; using bundled monospace font"));
                            None
                        }
                    };
                    install_terminal_fonts(&mut definitions, terminal_font, terminal_fallbacks);
                    ctx.set_fonts(definitions);
                    self.styled_fonts_ready = false;
                    self.styled_fonts_pending = true;
                    ctx.request_repaint();
                }
                FontEvent::Listed(Ok(fonts)) => self.available_fonts = fonts,
                FontEvent::Listed(Err(error)) => {
                    self.font_warning = Some(format!("Font discovery: {error}"))
                }
                FontEvent::Loaded { .. } => (),
            }
        }
        let scheme = settings::scheme(&appearance.color_scheme);
        let background = scheme.background();
        if self.applied_scheme != scheme.id {
            apply_visuals(ctx, scheme);
            self.applied_scheme = scheme.id.clone();
        }
        self.forwards.poll();
        let terminal_defaults = terminal_theme_colors(scheme);
        let mut active_exited = false;
        let mut auto_start = Vec::new();
        let mut auto_stop = Vec::new();
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            tab.terminal.term.set_default_colors(terminal_defaults);
            if self.active != Some(index) {
                tab.ime.clear();
            }
            let was_exited = tab.exited;
            let was_connected = tab.connection.is_some();
            tab.poll(ctx, self.active == Some(index));
            if !was_connected && tab.connection.is_some() && !tab.exited {
                if let (Some(session_id), TerminalSource::Ssh(chain)) =
                    (tab.session_id, &tab.source)
                {
                    auto_start.push((session_id, tab.forward_owner, chain.clone()));
                }
            }
            if !was_exited && tab.exited {
                auto_stop.push(tab.forward_owner);
            }
            if self.active == Some(index) && !was_exited && tab.exited {
                active_exited = true;
            }
        }
        for owner in auto_stop {
            self.forwards.stop_owned(owner);
        }
        if let Some(store) = self.store.clone() {
            for (session_id, owner, chain) in auto_start {
                match store.list_port_forwards(session_id) {
                    Ok(forwards) => {
                        for forward in forwards.into_iter().filter(|f| f.always_start) {
                            if matches!(self.forwards.status(forward.id), ForwardStatus::Stopping) {
                                self.defer_auto_start(owner, forward);
                            } else if let Err(error) =
                                self.forwards.start_auto(forward, chain.clone(), owner)
                            {
                                self.error = Some(format!("Cannot auto-start forward: {error:#}"));
                            }
                        }
                    }
                    Err(error) => self.error = Some(error),
                }
            }
        }
        self.poll_pending_auto_starts(ctx);
        if active_exited {
            self.sync_sidebar();
        }
        let mut connect = None;
        let mut import = false;
        let mut create = false;
        let mut edit = None;
        let mut delete = None;
        let mut start_forward = None;
        let mut stop_forward = None;
        let mut session_action = None;
        let mut toggle_group = None;
        let mut hidden_files_changed = None;
        let session_actions_enabled = self.busy.is_none()
            && !confirming_host
            && self.session_form.is_none()
            && self.pending_master.is_none()
            && self.key_prompt.is_none()
            && self.profile_form.is_none()
            && self.forward_form.is_none()
            && self.forward_manager_dialog.is_none()
            && self.delete_forward.is_none()
            && self.settings_form.is_none()
            && self.delete_session.is_none();
        let sidebar_was_collapsed = self.sidebar_collapsed;
        show_sidebar(
            ctx,
            sidebar_was_collapsed,
            self.updater.poll(),
            background,
            |ui| {
                ui.visuals_mut().widgets.inactive.fg_stroke.color =
                    scheme.ui("scrollbar", scheme.ansi(8));
                if !session_actions_enabled {
                    // The modal backdrop already dims the sidebar. Keep the
                    // disabled controls at normal opacity so they are not
                    // faded a second time behind it.
                    if self.busy.is_none() {
                        ui.visuals_mut().disabled_alpha = 1.0;
                    }
                    ui.disable();
                }
                if draw_sidebar_toolbar(
                    ui,
                    &mut self.sidebar,
                    &mut self.sidebar_collapsed,
                    &mut self.updater,
                    scheme,
                ) {
                    self.open_settings();
                }
                self.sync_sidebar();
                if sidebar_was_collapsed || self.sidebar_collapsed {
                    return;
                }
                if self.busy.is_some() {
                    ui.label("Working…");
                }
                match self.sidebar {
                    SidebarPane::Sessions => {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new("SESSIONS")
                                    .size(11.0)
                                    .extra_letter_spacing(1.0)
                                    .color(scheme.ui("text", Color32::LIGHT_GRAY)),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add_space(16.0);
                                    let add = ui
                                        .add(egui::Button::new("+").frame(false))
                                        .on_hover_text("New session");
                                    if add.clicked() {
                                        create = true;
                                    }
                                    context_menu(&add, scheme).show(|ui| {
                                        if ui.button("Import SSH config").clicked() {
                                            import = true;
                                            ui.close();
                                        }
                                    });
                                },
                            );
                        });
                        ui.add_space(5.0);
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            let (ungrouped, groups) = session_groups::group(&self.sessions);
                            for session in ungrouped {
                                if let Some(action) = draw_session_row(ui, session, false, scheme).1
                                {
                                    session_action = Some(action);
                                }
                            }
                            for group in groups {
                                ui.add_space(3.0);
                                let collapsed = self.collapsed_groups.contains(&group.id);
                                let label = format!(
                                    "{}  {} ({})",
                                    if collapsed { "▶" } else { "▼" },
                                    group.name.to_uppercase(),
                                    group.sessions.len()
                                );
                                let group_button = ui.horizontal(|ui| {
                                    ui.add_space(12.0);
                                    ui.add(
                                        egui::Button::new(
                                            egui::RichText::new(label)
                                                .size(11.0)
                                                .ui_bold(ui)
                                                .extra_letter_spacing(0.5),
                                        )
                                        .frame(false),
                                    )
                                });
                                if group_button.inner.clicked() {
                                    toggle_group = Some(group.id);
                                }
                                if !collapsed {
                                    for session in group.sessions {
                                        if let Some(action) =
                                            draw_session_row(ui, session, true, scheme).1
                                        {
                                            session_action = Some(action);
                                        }
                                    }
                                }
                            }
                            if self.sessions.is_empty() {
                                ui.add_space(16.0);
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        egui::RichText::new("No sessions saved")
                                            .size(12.0)
                                            .color(scheme.ui("empty", scheme.ansi(0))),
                                    );
                                });
                            }
                        });
                    }
                    SidebarPane::Sftp => {
                        if let Some(browser) = self
                            .active
                            .and_then(|index| self.tabs.get_mut(index))
                            .and_then(|tab| tab.browser.as_mut())
                        {
                            browser.set_show_hidden(self.show_hidden_files);
                            hidden_files_changed =
                                draw_file_browser(ui, browser, self.store.as_deref(), scheme);
                        } else {
                            let connecting = self
                                .active
                                .and_then(|index| self.tabs.get(index))
                                .is_some_and(TerminalView::supports_sftp);
                            ui.label(if connecting {
                                "Connecting SFTP…"
                            } else {
                                "Connect an SSH session to browse remote files."
                            });
                        }
                    }
                    SidebarPane::Forwards => {
                        let all_forwards = self.forward_rows.snapshot(self.store.as_deref());
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new("FORWARDS")
                                    .size(11.0)
                                    .extra_letter_spacing(1.0)
                                    .color(scheme.ui("text", Color32::LIGHT_GRAY)),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add_space(5.0);
                                    let refresh = egui::Button::new(
                                        egui::RichText::new("↻")
                                            .size(12.0)
                                            .color(scheme.ui("text", Color32::LIGHT_GRAY)),
                                    )
                                    .min_size(Vec2::new(26.0, 26.0))
                                    .fill(scheme.ui("input", scheme.background()))
                                    .stroke(egui::Stroke::new(
                                        1.0_f32,
                                        scheme.ui("inputBorder", scheme.ansi(8)),
                                    ))
                                    .corner_radius(4.0);
                                    if ui.add(refresh).on_hover_text("Refresh forwards").clicked() {
                                        self.forward_filter = None;
                                        self.forward_rows.loaded = None;
                                        ctx.request_repaint();
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        if !all_forwards.iter().any(|(_, forward)| {
                            self.forward_filter
                                .is_none_or(|id| id == forward.session_id)
                        }) {
                            ui.add_space(16.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new("No port forwards configured.")
                                        .size(12.0)
                                        .color(scheme.ui("empty", scheme.ansi(8))),
                                );
                            });
                        }
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.painter().hline(
                            ui.available_rect_before_wrap().x_range(),
                            ui.cursor().top(),
                            egui::Stroke::new(1.0_f32, scheme.ui("border", scheme.ansi(8))),
                        );
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            for (session_name, forward) in all_forwards.iter() {
                                if self
                                    .forward_filter
                                    .is_some_and(|id| id != forward.session_id)
                                {
                                    continue;
                                }
                                let status = self.forwards.status(forward.id);
                                let endpoint = sidebar_forward_endpoint(forward, &status);
                                let (start, stop) = draw_sidebar_forward_row(
                                    ui,
                                    &forward.forward_type,
                                    session_name,
                                    &endpoint,
                                    &status,
                                    scheme,
                                );
                                if start.clicked() {
                                    start_forward = Some(forward.clone());
                                }
                                if stop.clicked() {
                                    stop_forward = Some(forward.id);
                                }
                                ui.painter().hline(
                                    ui.min_rect().x_range(),
                                    ui.cursor().min.y,
                                    egui::Stroke::new(
                                        1.0_f32,
                                        scheme.ui("borderMuted", scheme.ansi(8)),
                                    ),
                                );
                            }
                        });
                    }
                }
            },
        );
        if let Some(show) = hidden_files_changed {
            self.show_hidden_files = show;
            for tab in &mut self.tabs {
                if let Some(browser) = &mut tab.browser {
                    browser.set_show_hidden(show);
                }
            }
        }
        if let Some(id) = toggle_group {
            self.toggle_group(id);
        }
        if let Some(action) = session_action {
            match action {
                SessionAction::Connect(id) => connect = Some(id),
                SessionAction::Edit(id) => {
                    edit = self
                        .sessions
                        .iter()
                        .find(|session| session.id == id)
                        .map(SessionForm::from)
                }
                SessionAction::Forward(id) => {
                    self.forward_manager_dialog = Some(id);
                    self.forward_manager_form = Some(ForwardForm::new(id));
                }
                SessionAction::Delete(id) => delete = Some(id),
            }
        }
        if let Some(id) = stop_forward {
            self.stop_forward(id);
        }
        if let Some(forward) = start_forward {
            self.request_forward_start(PendingForward::single(&forward), ctx);
        }
        if import {
            self.import_ssh_config();
        }
        if create {
            self.group_input.clear();
            self.session_form = Some(SessionForm::default());
        }
        if let Some(form) = edit {
            self.group_input.clear();
            self.session_form = Some(form);
        }
        if let Some(id) = delete {
            self.delete_session = Some(id);
        }
        if let Some(id) = connect {
            self.connect_session(id, ctx);
        }
        let mut to_close = None;
        let mut duplicate = None;
        let mut rename = None;
        let mut new_local = false;
        let mut open_profile = None;
        #[cfg(windows)]
        let mut admin_shell = None;
        let mut open_profile_manager = false;
        let mut tab_to_select = None;
        let mut tab_rects = Vec::new();
        let mut began_drag = None;
        let tab_bar_background =
            background.blend(scheme.ui("borderMuted", Color32::from_white_alpha(26)));
        egui::TopBottomPanel::top("terminal_tabs")
            .frame(egui::Frame::NONE.fill(tab_bar_background))
            .show(ctx, |ui| {
                ui.set_min_height(window_chrome::HEIGHT);
                ui.spacing_mut().item_spacing.x = 0.0;
                let tabs = egui::ScrollArea::horizontal()
                    .max_width(window_chrome::tabs_width(ui.available_width()))
                    .min_scrolled_width(0.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            for (index, tab) in self.tabs.iter_mut().enumerate() {
                                let active = self.active == Some(index);
                                let name = format!(
                                    "{}{}",
                                    tab.label,
                                    if matches!(&tab.source, TerminalSource::Ssh(_)) {
                                        " 🔒"
                                    } else {
                                        ""
                                    }
                                );
                                let text_color = if tab.exited {
                                    scheme.ui("danger", scheme.ansi(1))
                                } else if active {
                                    scheme.ui("text", scheme.foreground())
                                } else {
                                    scheme.ui("muted", scheme.ansi(7))
                                };
                                let mut label =
                                    egui::RichText::new(name).size(12.0).color(text_color);
                                if tab.unseen {
                                    label = label.ui_bold(ui);
                                }
                                let fill = if self.dragging_tab == Some(tab.forward_owner) {
                                    scheme.ui("selection", scheme.ansi(8))
                                } else if active {
                                    scheme.ui("surfaceHover", scheme.ansi(8))
                                } else {
                                    scheme.ui("surfaceAlt", scheme.ansi(0))
                                };
                                let tab_id = tab.forward_owner;
                                let frame = ui
                                    .push_id(("terminal-tab", tab_id), |ui| {
                                        egui::Frame::NONE
                                            .fill(fill)
                                            .corner_radius(egui::CornerRadius {
                                                nw: 5,
                                                ne: 5,
                                                sw: 0,
                                                se: 0,
                                            })
                                            .inner_margin(egui::Margin {
                                                left: 12,
                                                right: 14,
                                                top: 4,
                                                bottom: 4,
                                            })
                                            .show(ui, |ui| {
                                                ui.set_min_height(24.0);
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                ui.spacing_mut().button_padding = Vec2::ZERO;
                                                ui.horizontal(|ui| {
                                                    let label_response =
                                                        ui.add(egui::Label::new(label));
                                                    let response = ui
                                                        .interact(
                                                            label_response.rect,
                                                            egui::Id::new((
                                                                "terminal-drag",
                                                                tab_id,
                                                            )),
                                                            Sense::click_and_drag(),
                                                        )
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        );
                                                    if ui
                                                        .add(
                                                            egui::Button::new(
                                                                egui::RichText::new("×")
                                                                    .size(14.0)
                                                                    .color(text_color),
                                                            )
                                                            .frame(false),
                                                        )
                                                        .on_hover_text("Close")
                                                        .clicked()
                                                    {
                                                        to_close = Some(index);
                                                    }
                                                    response
                                                })
                                                .inner
                                            })
                                    })
                                    .inner;
                                let tab_rect = frame.response.rect;
                                tab_rects.push((tab_id, tab_rect));
                                ui.painter().line_segment(
                                    [tab_rect.right_top(), tab_rect.right_bottom()],
                                    egui::Stroke::new(
                                        1.0_f32,
                                        scheme.ui("borderMuted", Color32::from_white_alpha(26)),
                                    ),
                                );
                                let response = frame.inner;
                                if self.dragging_tab.is_none()
                                    && response.dragged_by(egui::PointerButton::Primary)
                                    && ctx.input(|input| {
                                        input
                                            .pointer
                                            .press_origin()
                                            .zip(input.pointer.interact_pos())
                                            .is_some_and(|(start, now)| {
                                                (now.x - start.x).abs() >= 4.0
                                            })
                                    })
                                {
                                    began_drag = Some(tab_id);
                                }
                                if response.clicked() {
                                    tab_to_select = Some(index);
                                }
                                if response.middle_clicked() {
                                    to_close = Some(index);
                                }
                                context_menu(&response, scheme).show(|ui| {
                                    if ui.button("Rename").clicked() {
                                        rename = Some((index, tab.label.clone()));
                                        ui.close();
                                    }
                                    if ui.button("Duplicate").clicked() {
                                        duplicate = Some((
                                            tab.label.clone(),
                                            tab.source.clone(),
                                            tab.session_id,
                                        ));
                                        ui.close();
                                    }
                                    if ui.button("Close").clicked() {
                                        to_close = Some(index);
                                        ui.close();
                                    }
                                });
                            }
                            let add = ui
                                .add_enabled(
                                    !self.bootstrap_pending,
                                    egui::Button::new(
                                        egui::RichText::new("+")
                                            .size(16.0)
                                            .color(scheme.ui("muted", scheme.ansi(7))),
                                    )
                                    .min_size(Vec2::new(28.0, window_chrome::HEIGHT))
                                    .fill(scheme.ui("surfaceAlt", scheme.ansi(0)))
                                    .stroke(egui::Stroke::NONE)
                                    .corner_radius(0.0),
                                )
                                .on_hover_text("New terminal");
                            if !self.tabs.is_empty() {
                                let pixel = 1.0 / ui.ctx().pixels_per_point();
                                ui.painter().rect_filled(
                                    Rect::from_min_size(
                                        add.rect.min,
                                        Vec2::new(pixel, add.rect.height()),
                                    ),
                                    0.0,
                                    scheme.ui("border", scheme.ansi(8)),
                                );
                            }
                            if add.clicked() {
                                new_local = true;
                            }
                            context_menu(&add, scheme).show(|ui| {
                                for profile in &self.profiles.profiles {
                                    if ui.button(&profile.name).clicked() {
                                        open_profile = Some(profile.clone());
                                        ui.close();
                                    }
                                }
                                #[cfg(windows)]
                                for shell in admin_terminal::AdminShell::ALL {
                                    if ui.button(shell.name()).clicked() {
                                        admin_shell = Some(shell);
                                        ui.close();
                                    }
                                }
                                ui.separator();
                                if ui.button("Edit...").clicked() {
                                    open_profile_manager = true;
                                    ui.close();
                                }
                            });
                            add.rect.right()
                        })
                        .inner
                    });
                // The scroll area can include blank space after the + button.
                let tabs_end = tabs.inner.min(tabs.inner_rect.right());
                window_chrome::show(ui, tabs_end, scheme);
            });
        if let Some(index) = tab_to_select {
            self.select_tab(index);
            ctx.request_repaint();
        }
        if let Some(id) = began_drag {
            self.dragging_tab = Some(id);
        }
        if let Some(id) = self.dragging_tab {
            if let Some(from) = self.tabs.iter().position(|tab| tab.forward_owner == id) {
                if let Some(pointer) = ctx.input(|input| input.pointer.interact_pos()) {
                    let to = tab_drop_index(&tab_rects, id, pointer.x);
                    self.reorder_tab(from, to);
                }
                if !ctx.input(|input| input.pointer.primary_down()) {
                    if let Some(index) = self.tabs.iter().position(|tab| tab.forward_owner == id) {
                        self.select_tab(index);
                        ctx.request_repaint();
                    }
                    self.dragging_tab = None;
                }
            } else {
                self.dragging_tab = None;
            }
        }
        if let Some(index) = to_close.take() {
            self.close_tab(index);
        }
        if let Some(value) = rename {
            self.rename = Some(value);
        }
        if let Some((label, source, session_id)) = duplicate {
            let mut tab = TerminalView::new(ctx, label, source, self.settings.scrollback);
            tab.session_id = session_id;
            self.tabs.push(tab);
            self.select_tab(self.tabs.len() - 1);
        }
        if new_local {
            self.add_local(ctx);
        }
        #[cfg(windows)]
        if let Some(shell) = admin_shell {
            match shell.open() {
                Ok(profile) => open_profile = profile,
                Err(error) => {
                    self.error = Some(format!("Could not open {}. {error}", shell.name()))
                }
            }
        }
        if let Some(profile) = open_profile {
            self.add_profile(ctx, profile);
        }
        if open_profile_manager {
            match profiles::new_id() {
                Ok(id) => {
                    self.profile_form = Some(Profile {
                        id,
                        name: String::new(),
                        program: String::new(),
                        args: String::new(),
                        cwd: String::new(),
                        platform: profiles::platform().into(),
                    });
                    self.profile_manager_open = true;
                    self.profile_error = None;
                }
                Err(error) => self.error = Some(format!("Cannot create profile: {error:#}")),
            }
        }
        let allow_terminal_input = !confirming_host
            && self.session_form.is_none()
            && self.pending_master.is_none()
            && self.key_prompt.is_none()
            && self.delete_session.is_none()
            && self.rename.is_none()
            && self.profile_form.is_none()
            && self.forward_form.is_none()
            && self.delete_forward.is_none()
            && self.settings_form.is_none()
            && self.error.is_none()
            && self
                .active
                .and_then(|index| self.tabs.get(index))
                .and_then(|tab| tab.browser.as_ref())
                .is_none_or(|browser| browser.dialog.is_none());
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            if Some(index) != self.active {
                tab.set_terminal_focus(false);
                tab.flush_input();
            }
        }
        if let Some(index) = self.active {
            if let Some(tab) = self.tabs.get_mut(index) {
                tab.draw(
                    ctx,
                    allow_terminal_input,
                    &appearance,
                    scheme,
                    self.styled_fonts_ready,
                );
                if tab.close_requested {
                    to_close = Some(index);
                }
            }
        } else {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(background))
                .show(ctx, |ui| {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            egui::RichText::new("Click + to open a new terminal")
                                .size(14.0)
                                .color(scheme.ui("empty", scheme.ansi(0))),
                        );
                    });
                });
        }
        if let Some(index) = to_close {
            if index < self.tabs.len() && self.tabs[index].close_requested {
                self.close_tab(index);
            }
        }

        if let Some(mut form) = self.settings_form.take() {
            let mut security = self
                .master_settings
                .take()
                .unwrap_or_else(|| MasterSettings::new(false));
            let mut save = false;
            let mut cancel = false;
            let mut password_action = None;
            let mut lock = false;
            let mut unlock = false;
            let mut browse_editor = false;
            let nested = self.pending_master.is_some()
                || (self.busy.is_some() && self.busy_cancellable)
                || self.error.is_some();
            if !nested {
                // egui's frame stroke sits outside the content width; the reference
                // CSS width includes the two 1px border edges.
                let modal = form_modal(
                    ctx,
                    egui::Id::new("settings_editor"),
                    520.0,
                    16,
                    scheme,
                    |ui| {
                        if self.busy.is_some() {
                            ui.disable();
                        }
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("Global Settings")
                                    .size(16.0)
                                    .ui_bold(ui),
                            );
                            dialog_actions(ui, |ui| {
                                if ui
                                    .add_sized([32.0, 32.0], egui::Button::new("×"))
                                    .on_hover_text("Close")
                                    .clicked()
                                {
                                    cancel = true;
                                }
                            });
                        });
                        ui.add_space(12.0);
                        if security.has_password {
                            ui.horizontal_wrapped(|ui| {
                                let color = if self.master.is_unlocked() {
                                    scheme.ui("success", Color32::LIGHT_GREEN)
                                } else {
                                    scheme.ui("danger", Color32::LIGHT_RED)
                                };
                                let (rect, _) =
                                    ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                                ui.painter().circle_filled(rect.center(), 4.0, color);
                                ui.add_space(8.0);
                                ui.label(
                                    egui::RichText::new(if self.master.is_unlocked() {
                                        "Master password: Unlocked"
                                    } else {
                                        "Master password: Locked"
                                    })
                                    .size(12.0),
                                );
                                ui.add_space(8.0);
                                if self.master.is_unlocked() {
                                    if ui.button("Lock").clicked() {
                                        lock = true;
                                    }
                                } else if ui.button("Unlock").clicked() {
                                    unlock = true;
                                }
                                ui.add_space(8.0);
                                if ui.button("Change...").clicked() {
                                    security.changing = !security.changing;
                                    security.clear_passwords();
                                    security.error = None;
                                    security.success = None;
                                }
                            });
                            if security.changing {
                                ui.add_space(12.0);
                                session_field(
                                    ui,
                                    "Current Master Password",
                                    &mut security.old_password,
                                    "Current password",
                                    true,
                                );
                            }
                        } else {
                            form_help(ui, "A master password is required to securely store SSH session passwords.");
                            ui.add_space(12.0);
                        }
                        if !security.has_password || security.changing {
                            session_field(
                                ui,
                                "New Master Password",
                                &mut security.new_password,
                                if security.has_password {
                                    "New password"
                                } else {
                                    "Enter master password"
                                },
                                true,
                            );
                            session_field(
                                ui,
                                if security.has_password {
                                    "Confirm New Master Password"
                                } else {
                                    "Confirm Master Password"
                                },
                                &mut security.confirmation,
                                if security.has_password {
                                    "Confirm new password"
                                } else {
                                    "Confirm master password"
                                },
                                true,
                            );
                            if let Some(error) = &security.error {
                                ui.colored_label(scheme.ui("danger", Color32::LIGHT_RED), error);
                                ui.add_space(8.0);
                            }
                            if let Some(success) = &security.success {
                                ui.colored_label(
                                    scheme.ui("success", Color32::LIGHT_GREEN),
                                    success,
                                );
                                ui.add_space(8.0);
                            }
                            ui.horizontal(|ui| {
                                if security.changing
                                    && ui
                                        .add_sized([72.0, 32.0], egui::Button::new("Cancel"))
                                        .clicked()
                                {
                                    security.changing = false;
                                    security.clear_passwords();
                                    security.error = None;
                                    security.success = None;
                                }
                                if security.changing {
                                    ui.add_space(8.0);
                                }
                                if ui
                                    .add_sized(
                                        [if security.has_password { 144.0 } else { 151.0 }, 32.0],
                                        filled_button(
                                            if security.has_password {
                                                "Change Password"
                                            } else {
                                                "Set Master Password"
                                            },
                                            scheme.ui("accent", Color32::from_rgb(78, 161, 255)),
                                        ),
                                    )
                                    .clicked()
                                {
                                    password_action = Some(if security.has_password {
                                        MasterSettingsAction::Change
                                    } else {
                                        MasterSettingsAction::Setup
                                    });
                                }
                            });
                        }
                        form_divider(ui, scheme);
                        session_label(ui, "Terminal font");
                        let selected = fonts::families(&form.font_family)
                            .into_iter()
                            .next()
                            .unwrap_or_else(|| "monospace".into());
                        form_combo("terminal_font", &selected)
                            .icon(session_combo_icon)
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                if !self.available_fonts.contains(&selected) {
                                    ui.label(&selected);
                                }
                                for font in &self.available_fonts {
                                    if ui.selectable_label(*font == selected, font).clicked() {
                                        form.font_family = fonts::to_css(font);
                                    }
                                }
                            });
                        if let Some(warning) = &self.font_warning {
                            ui.small(warning);
                        }
                        ui.add_space(14.0);
                        session_label(ui, "Font Size");
                        ui.scope(|ui| {
                            ui.spacing_mut().interact_size.y = 18.0;
                            ui.horizontal(|ui| {
                                let width = (ui.available_width() - 32.0).max(32.0);
                                ui.scope(|ui| {
                                    ui.spacing_mut().slider_width = width;
                                    ui.spacing_mut().slider_rail_height = 4.0;
                                    ui.spacing_mut().interact_size.y = 18.0;
                                    ui.visuals_mut().widgets.inactive.bg_fill =
                                        Color32::TRANSPARENT;
                                    ui.visuals_mut().widgets.inactive.fg_stroke.color =
                                        Color32::TRANSPARENT;
                                    ui.visuals_mut().widgets.hovered.bg_fill = Color32::TRANSPARENT;
                                    ui.visuals_mut().widgets.hovered.fg_stroke.color =
                                        Color32::TRANSPARENT;
                                    ui.visuals_mut().widgets.active.bg_fill = Color32::TRANSPARENT;
                                    ui.visuals_mut().widgets.active.fg_stroke.color =
                                        Color32::TRANSPARENT;
                                    let accent =
                                        scheme.ui("accent", Color32::from_rgb(78, 161, 255));
                                    ui.visuals_mut().selection.bg_fill = Color32::TRANSPARENT;
                                    let response = ui.add(
                                        egui::Slider::new(&mut form.font_size, 10..=24)
                                            .show_value(false)
                                            .trailing_fill(true)
                                            .handle_shape(egui::style::HandleShape::Circle),
                                    );
                                    let radius = 7.0;
                                    let ratio = f32::from(form.font_size.saturating_sub(10)) / 14.0;
                                    let left = response.rect.left() + radius;
                                    let right = response.rect.right() - radius;
                                    let x = egui::lerp(left..=right, ratio);
                                    let track = Rect::from_min_max(
                                        Pos2::new(
                                            response.rect.left(),
                                            response.rect.center().y - 2.0,
                                        ),
                                        Pos2::new(
                                            response.rect.right(),
                                            response.rect.center().y + 2.0,
                                        ),
                                    );
                                    ui.painter().rect_filled(
                                        track,
                                        2.0,
                                        scheme.ui("border", scheme.ansi(8)),
                                    );
                                    ui.painter().rect_filled(
                                        Rect::from_min_max(track.min, Pos2::new(x, track.bottom())),
                                        2.0,
                                        accent,
                                    );
                                    ui.painter().rect_stroke(
                                        track,
                                        2.0,
                                        egui::Stroke::new(1.0_f32, Color32::from_gray(112)),
                                        egui::StrokeKind::Inside,
                                    );
                                    ui.painter().circle_filled(
                                        Pos2::new(x, track.center().y),
                                        radius,
                                        accent,
                                    );
                                });
                                ui.add_space(8.0);
                                ui.label(
                                    egui::RichText::new(form.font_size.to_string())
                                        .font(field_font()),
                                );
                            });
                        });
                        ui.add_space(14.0);
                        session_label(ui, "Color Scheme");
                        let selected = settings::scheme(&form.color_scheme).label.as_str();
                        form_combo("color_scheme", selected)
                            .icon(session_combo_icon)
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                let mut schemes: Vec<_> = settings::schemes().iter().collect();
                                schemes.sort_unstable_by_key(|scheme| scheme.label.to_lowercase());
                                for scheme in schemes {
                                    ui.selectable_value(
                                        &mut form.color_scheme,
                                        scheme.id.clone(),
                                        &scheme.label,
                                    );
                                }
                            });
                        ui.add_space(14.0);
                        session_label(ui, "Scrollback Lines");
                        let mut scrollback = form.scrollback.to_string();
                        let scrollback_response =
                            form_text_edit(ui, "Scrollback Lines", &mut scrollback, "", false);
                        if scrollback_response.changed() {
                            form.scrollback = scrollback.parse().unwrap_or(50_000);
                        }
                        if scrollback_response.has_focus() {
                            if ui.input(|input| input.key_pressed(Key::ArrowUp)) {
                                form.scrollback = scrollback_step(form.scrollback, true);
                            } else if ui.input(|input| input.key_pressed(Key::ArrowDown)) {
                                form.scrollback = scrollback_step(form.scrollback, false);
                            }
                        }
                        ui.add_space(4.0);
                        form_help(
                            ui,
                            "New tabs keep up to this many lines within a 64 MiB grid budget.",
                        );
                        form_divider(ui, scheme);
                        session_label(ui, "Default Code Editor");
                        ui.horizontal(|ui| {
                            let width = (ui.available_width() - 144.0).max(40.0);
                            ui.add_sized(
                                [width, 32.0],
                                centered_singleline_input(&mut form.code_editor)
                                    .interactive(false)
                                    .hint_text("No editor selected"),
                            );
                            ui.add_space(8.0);
                            if ui
                                .add_sized([64.0, 32.0], egui::Button::new("Browse"))
                                .clicked()
                            {
                                browse_editor = true;
                            }
                            ui.add_space(8.0);
                            if ui
                                .add_enabled(
                                    !form.code_editor.trim().is_empty(),
                                    egui::Button::new("Clear").min_size(Vec2::new(64.0, 32.0)),
                                )
                                .clicked()
                            {
                                form.code_editor.clear();
                            }
                        });
                        ui.add_space(14.0);
                        form_help(ui, "Used by the SFTP browser when you choose \"Edit\". Leave blank to use the OS default app.");
                        ui.add_space(12.0);
                        if let Some(error) = &self.settings_error {
                            ui.colored_label(scheme.ui("danger", Color32::LIGHT_RED), error);
                            ui.add_space(12.0);
                        }
                        dialog_actions(ui, |ui| {
                            if ui
                                .add_sized(
                                    [72.0, 32.0],
                                    filled_button(
                                        "Save",
                                        scheme.ui("accent", Color32::from_rgb(78, 161, 255)),
                                    ),
                                )
                                .clicked()
                            {
                                save = true;
                            }
                        });
                    },
                );
                if modal.backdrop_response.secondary_clicked()
                    || (modal.is_top_modal
                        && !modal.any_popup_open
                        && ctx.input(|input| input.key_pressed(Key::Escape)))
                {
                    cancel = true;
                }
            } else if ctx.memory(|memory| {
                memory.top_modal_layer()
                    == Some(egui::LayerId::new(
                        egui::Order::Foreground,
                        egui::Id::new("settings_editor"),
                    ))
            }) {
                ctx.request_repaint();
            }
            if save {
                let result = self
                    .store
                    .as_ref()
                    .ok_or_else(|| "Settings unavailable".to_string())
                    .and_then(|store| form.save(store));
                match result {
                    Ok(()) => {
                        self.settings = form.clone();
                        self.settings_error = None;
                        cancel = true;
                    }
                    Err(error) => self.settings_error = Some(error),
                }
            }
            if !cancel {
                self.settings_form = Some(form);
                self.master_settings = Some(security);
            } else {
                self.settings_error = None;
                self.master_settings = None;
            }
            if lock {
                match self.master.lock() {
                    Ok(()) => {
                        self.clear_transient_passphrases();
                        if let Some(form) = &mut self.master_settings {
                            form.error = None;
                            form.success = Some("Master password locked".into());
                        }
                    }
                    Err(error) => {
                        if let Some(form) = &mut self.master_settings {
                            form.error = Some(error);
                        }
                    }
                }
            }
            if unlock {
                use zeroize::Zeroize;
                self.master_input.zeroize();
                self.pending_master = Some(PendingMaster::SettingsUnlock);
            }
            if let Some(action) = password_action {
                self.submit_master_settings(action, ctx);
            }
            if browse_editor {
                let path = self
                    .settings_form
                    .as_ref()
                    .map(|form| form.code_editor.clone())
                    .unwrap_or_default();
                self.start_worker(ctx, true, move || {
                    let mut picker = rfd::FileDialog::new().set_title("Select Default Code Editor");
                    if let Some(parent) = std::path::Path::new(&path)
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                    {
                        picker = picker.set_directory(parent);
                    }
                    WorkerResult::EditorPicker(picker.pick_file())
                });
                if self.busy.is_some() {
                    self.busy_label = "Selecting editor";
                }
            }
        }

        if let Some(session_id) = self.forward_manager_dialog {
            let rows = self.forward_rows.snapshot(self.store.as_deref());
            let mut session_forwards = rows
                .iter()
                .map(|(_, forward)| forward)
                .filter(|forward| forward.session_id == session_id)
                .peekable();
            let mut form = self
                .forward_manager_form
                .take()
                .unwrap_or_else(|| ForwardForm::new(session_id));
            let mut close = false;
            let mut save = false;
            let mut start_all = false;
            let mut stop_all = false;
            let mut start_one = None;
            let mut stop_one = None;
            let mut edit_one = None;
            let mut delete_one = None;
            let modal = form_modal(
                ctx,
                egui::Id::new(("port_forward_manager", session_id)),
                560.0,
                16,
                scheme,
                |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Port Forwards")
                                .size(16.0)
                                .ui_bold(ui)
                                .color(scheme.ui("text", scheme.foreground())),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_sized([32.0, 32.0], egui::Button::new("×"))
                                .on_hover_text("Close")
                                .clicked()
                            {
                                close = true;
                            }
                        });
                    });
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("CONFIGURED FORWARDS")
                                .size(11.0)
                                .ui_bold(ui)
                                .extra_letter_spacing(1.5)
                                .color(scheme.ui("muted", scheme.ansi(8))),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let small = |label: &str, color: Color32| {
                                egui::Button::new(
                                    egui::RichText::new(label).size(14.0).color(color),
                                )
                                .min_size(Vec2::new(32.0, 30.0))
                                .fill(Color32::TRANSPARENT)
                                .stroke(egui::Stroke::new(
                                    1.0_f32,
                                    scheme.ui("borderMuted", scheme.ansi(8)),
                                ))
                                .corner_radius(4.0)
                            };
                            if ui
                                .add(small("■", scheme.ui("danger", Color32::LIGHT_RED)))
                                .on_hover_text("Stop all")
                                .clicked()
                            {
                                stop_all = true;
                            }
                            if ui
                                .add(small("▶", scheme.ui("success", Color32::GREEN)))
                                .on_hover_text("Start all")
                                .clicked()
                            {
                                start_all = true;
                            }
                            if ui
                                .add(small("↻", scheme.ui("text", Color32::LIGHT_GRAY)))
                                .on_hover_text("Refresh status")
                                .clicked()
                            {
                                ctx.request_repaint();
                            }
                        });
                    });
                    ui.add_space(4.0);
                    if session_forwards.peek().is_none() {
                        ui.add_space(12.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                egui::RichText::new("No port forwards configured")
                                    .size(12.0)
                                    .color(scheme.ui("muted", scheme.ansi(8))),
                            );
                        });
                        ui.add_space(12.0);
                    }
                    for forward in session_forwards {
                        let status = self.forwards.status(forward.id);
                        let active = matches!(status, ForwardStatus::Active { .. });
                        let pending =
                            matches!(status, ForwardStatus::Starting | ForwardStatus::Stopping);
                        ui.horizontal(|ui| {
                            ui.set_height(36.0);
                            ui.label(
                                egui::RichText::new(match &status {
                                    ForwardStatus::Active { .. } => "●",
                                    ForwardStatus::Starting | ForwardStatus::Stopping => "◌",
                                    ForwardStatus::Failed(_) => "✗",
                                    ForwardStatus::Stopped => "○",
                                })
                                .size(14.0)
                                .color(match &status {
                                    ForwardStatus::Active { .. } => {
                                        scheme.ui("success", Color32::GREEN)
                                    }
                                    ForwardStatus::Starting | ForwardStatus::Stopping => {
                                        scheme.ui("warning", Color32::YELLOW)
                                    }
                                    ForwardStatus::Failed(_) => {
                                        scheme.ui("danger", Color32::LIGHT_RED)
                                    }
                                    ForwardStatus::Stopped => scheme.ui("muted", scheme.ansi(8)),
                                }),
                            );
                            ui.add_sized(
                                [60.0, 30.0],
                                egui::Label::new(
                                    egui::RichText::new(if forward.forward_type == "dynamic" {
                                        "SOCKS5"
                                    } else {
                                        &forward.forward_type
                                    })
                                    .size(12.0)
                                    .color(scheme.ui("text", Color32::LIGHT_GRAY)),
                                ),
                            );
                            ui.add_space(25.0);
                            let endpoint = if forward.forward_type == "dynamic" {
                                format!(
                                    "{}:{} (SOCKS5)",
                                    if forward.local_host.is_empty() {
                                        "127.0.0.1"
                                    } else {
                                        &forward.local_host
                                    },
                                    forward.local_port
                                )
                            } else if forward.forward_type == "remote" {
                                format!(
                                    "{}:{} ← {}:{}",
                                    forward.remote_host.as_deref().unwrap_or("?"),
                                    forward
                                        .remote_port
                                        .map(|p| p.to_string())
                                        .unwrap_or_else(|| "?".into()),
                                    if forward.local_host.is_empty() {
                                        "127.0.0.1"
                                    } else {
                                        &forward.local_host
                                    },
                                    forward.local_port
                                )
                            } else {
                                format!(
                                    "{}:{} → {}:{}",
                                    if forward.local_host.is_empty() {
                                        "127.0.0.1"
                                    } else {
                                        &forward.local_host
                                    },
                                    forward.local_port,
                                    forward.remote_host.as_deref().unwrap_or("?"),
                                    forward
                                        .remote_port
                                        .map(|p| p.to_string())
                                        .unwrap_or_else(|| "?".into())
                                )
                            };
                            let endpoint_width = (ui.available_width() - 78.0).max(1.0);
                            ui.add_sized(
                                [endpoint_width, 30.0],
                                egui::Label::new(
                                    egui::RichText::new(&endpoint)
                                        .size(12.0)
                                        .color(scheme.ui("muted", scheme.ansi(8))),
                                )
                                .truncate(),
                            )
                            .on_hover_text(endpoint);
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let icon = |text: &str, color: Color32| {
                                        egui::Button::new(
                                            egui::RichText::new(text).size(14.0).color(color),
                                        )
                                        .min_size(Vec2::new(26.0, 26.0))
                                        .fill(Color32::TRANSPARENT)
                                        .stroke(egui::Stroke::NONE)
                                    };
                                    if ui
                                        .add(icon("×", scheme.ui("danger", Color32::LIGHT_RED)))
                                        .on_hover_text("Delete forward")
                                        .clicked()
                                    {
                                        delete_one = Some(forward.id);
                                    }
                                    if ui
                                        .add(icon("✎", scheme.ui("accent", Color32::LIGHT_BLUE)))
                                        .on_hover_text("Edit forward")
                                        .clicked()
                                    {
                                        edit_one = Some(forward.clone());
                                    }
                                    if active {
                                        if ui
                                            .add(icon("■", scheme.ui("danger", Color32::LIGHT_RED)))
                                            .on_hover_text("Stop")
                                            .clicked()
                                        {
                                            stop_one = Some(forward.id);
                                        }
                                    } else if !pending {
                                        if ui
                                            .add(icon("▶", scheme.ui("success", Color32::GREEN)))
                                            .on_hover_text("Start")
                                            .clicked()
                                        {
                                            start_one = Some(forward.clone());
                                        }
                                    } else {
                                        ui.label(
                                            egui::RichText::new("◌")
                                                .color(scheme.ui("warning", Color32::YELLOW)),
                                        );
                                    }
                                },
                            );
                        });
                        if let ForwardStatus::Failed(error) = status {
                            ui.horizontal(|ui| {
                                ui.add_space(24.0);
                                ui.colored_label(scheme.ui("danger", Color32::LIGHT_RED), error);
                            });
                        }
                    }
                    ui.add_space(16.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(if form.id.is_some() {
                                "UPDATE FORWARD"
                            } else {
                                "ADD FORWARD"
                            })
                            .size(11.0)
                            .ui_bold(ui)
                            .extra_letter_spacing(1.5)
                            .color(scheme.ui("muted", scheme.ansi(8))),
                        );
                    });
                    ui.add_space(4.0);

                    forward_field_label(ui, "Type", scheme);
                    let kind = match form.kind.as_str() {
                        "remote" => "Remote (-R)",
                        "dynamic" => "Dynamic (-D / SOCKS5)",
                        _ => "Local (-L)",
                    };
                    form_combo(("forward_type", session_id), kind)
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut form.kind, "local".into(), "Local (-L)");
                            ui.selectable_value(&mut form.kind, "remote".into(), "Remote (-R)");
                            ui.selectable_value(
                                &mut form.kind,
                                "dynamic".into(),
                                "Dynamic (-D / SOCKS5)",
                            );
                        });
                    ui.add_space(13.0);
                    let remote = form.kind == "remote";
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.set_width(110.0);
                            forward_field_label(
                                ui,
                                if remote { "Remote Port" } else { "Local Port" },
                                scheme,
                            );
                            ui.add_space(4.0);
                            ui.add_sized([110.0, 32.0], centered_singleline_input(&mut form.port));
                        });
                        if form.kind != "dynamic" {
                            ui.add_space(8.0);
                            ui.vertical(|ui| {
                                ui.set_width((ui.available_width() - 108.0).max(1.0));
                                forward_field_label(
                                    ui,
                                    if remote { "Local Host" } else { "Remote Host" },
                                    scheme,
                                );
                                ui.add_space(4.0);
                                ui.add_sized(
                                    [ui.available_width(), 32.0],
                                    centered_singleline_input(&mut form.target).hint_text(
                                        if remote { "localhost" } else { "example.com" },
                                    ),
                                );
                            });
                            ui.add_space(8.0);
                            ui.vertical(|ui| {
                                ui.set_width(100.0);
                                forward_field_label(
                                    ui,
                                    if remote { "Local Port" } else { "Remote Port" },
                                    scheme,
                                );
                                ui.add_space(4.0);
                                ui.add_sized(
                                    [100.0, 32.0],
                                    centered_singleline_input(&mut form.target_port),
                                );
                            });
                        }
                    });
                    ui.add_space(16.0);
                    forward_field_label(
                        ui,
                        if remote {
                            "Remote Bind Address"
                        } else {
                            "Local Host (bind address)"
                        },
                        scheme,
                    );
                    ui.add_space(4.0);
                    ui.add_sized(
                        [ui.available_width(), 32.0],
                        centered_singleline_input(&mut form.bind).hint_text("127.0.0.1"),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let (rect, response) =
                            ui.allocate_exact_size(Vec2::splat(14.0), Sense::click());
                        if response.clicked() {
                            form.auto = !form.auto;
                        }
                        let fill = if form.auto {
                            scheme.ui("accent", Color32::from_rgb(96, 165, 250))
                        } else {
                            scheme.ui("input", scheme.background())
                        };
                        ui.painter()
                            .rect_filled(rect, egui::CornerRadius::same(2), fill);
                        if !form.auto {
                            ui.painter().rect_stroke(
                                rect,
                                2.0,
                                egui::Stroke::new(
                                    1.0_f32,
                                    scheme.ui("subtle", scheme.foreground()),
                                ),
                                egui::StrokeKind::Inside,
                            );
                        }
                        if form.auto {
                            ui.painter().text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "✓",
                                FontId::proportional(11.0),
                                button_ink(fill),
                            );
                        }
                        ui.add_space(8.0);
                        ui.label("Auto-start on connect");
                    });
                    if let Some(error) = &form.error {
                        ui.colored_label(scheme.ui("danger", Color32::LIGHT_RED), error);
                    }
                    ui.add_space(4.0);
                    dialog_actions(ui, |ui| {
                        let primary = egui::Button::new(
                            egui::RichText::new(if form.id.is_some() {
                                "Save Changes"
                            } else {
                                "Add Forward"
                            })
                            .size(12.0)
                            .ui_bold(ui)
                            .color(button_ink(scheme.ui("accent", scheme.ansi(4)))),
                        )
                        .min_size(Vec2::new(104.0, 32.0))
                        .fill(scheme.ui("accent", Color32::from_rgb(96, 165, 250)))
                        .stroke(egui::Stroke::NONE)
                        .corner_radius(4.0);
                        if ui.add(primary).clicked() {
                            save = true;
                        }
                    });
                },
            );
            close |= modal.should_close();
            if close {
                self.forward_manager_dialog = None;
                self.forward_manager_form = None;
            } else if save {
                let edited_id = form.id;
                let result = self
                    .store
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("Settings unavailable"))
                    .and_then(|store| save_forward_form(store, &form));
                self.forward_rows.loaded = None;
                match result {
                    Ok(()) => {
                        if let Some(id) = edited_id {
                            match self.store.as_ref().unwrap().get_port_forward(id) {
                                Ok(updated) => self.forwards.restart_if_running(updated),
                                Err(error) => self.error = Some(error),
                            }
                        }
                        self.forward_manager_form = Some(ForwardForm::new(session_id));
                    }
                    Err(error) => {
                        form.error = Some(format!("{error:#}"));
                        self.forward_manager_form = Some(form);
                    }
                }
            } else {
                self.forward_manager_form = Some(form);
            }
            if start_all {
                self.request_forward_start(PendingForward::All(session_id), ctx);
            }
            if stop_all {
                self.stop_all_forwards(session_id);
            }
            if let Some(forward) = start_one {
                self.request_forward_start(PendingForward::single(&forward), ctx);
            }
            if let Some(id) = stop_one {
                self.stop_forward(id);
            }
            if let Some(forward) = edit_one {
                self.forward_manager_form = Some(ForwardForm::from_forward(&forward));
            }
            if let Some(id) = delete_one {
                self.stop_forward(id);
                if let Some(store) = &self.store {
                    self.forward_rows.loaded = None;
                    if let Err(error) = store.delete_port_forward(id) {
                        self.error = Some(error);
                    }
                }
            }
        }

        if let Some(mut form) = self.forward_form.take() {
            let mut save = false;
            let mut cancel = false;
            let title = if form.id.is_some() {
                "Edit port forward"
            } else {
                "Add port forward"
            };
            let closed = titled_dialog(ctx, title, 560.0, scheme, |ui| {
                egui::Grid::new("forward_fields")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Session");
                        ui.add_enabled_ui(form.id.is_none(), |ui| {
                            let selected = self
                                .sessions
                                .iter()
                                .find(|s| s.id == form.session_id)
                                .map(|s| s.name.as_str())
                                .unwrap_or("Select session");
                            form_combo("forward_session", selected).show_ui(ui, |ui| {
                                for session in &self.sessions {
                                    ui.selectable_value(
                                        &mut form.session_id,
                                        session.id,
                                        &session.name,
                                    );
                                }
                            });
                        });
                        ui.end_row();
                        ui.label("Type");
                        form_combo("forward_type", &form.kind).show_ui(ui, |ui| {
                            for (value, label) in [
                                ("local", "Local (-L)"),
                                ("remote", "Remote (-R)"),
                                ("dynamic", "Dynamic (-D / SOCKS5)"),
                            ] {
                                ui.selectable_value(&mut form.kind, value.into(), label);
                            }
                        });
                        ui.end_row();
                        ui.label(if form.kind == "remote" {
                            "Remote bind address"
                        } else {
                            "Local bind address"
                        });
                        ui.add(centered_singleline_input(&mut form.bind));
                        ui.end_row();
                        ui.label(if form.kind == "remote" {
                            "Remote port"
                        } else {
                            "Local port"
                        });
                        ui.add(centered_singleline_input(&mut form.port));
                        ui.end_row();
                        if form.kind != "dynamic" {
                            ui.label(if form.kind == "remote" {
                                "Local host"
                            } else {
                                "Remote host"
                            });
                            ui.add(centered_singleline_input(&mut form.target));
                            ui.end_row();
                            ui.label(if form.kind == "remote" {
                                "Local port"
                            } else {
                                "Remote port"
                            });
                            ui.add(centered_singleline_input(&mut form.target_port));
                            ui.end_row();
                        }
                    });
                ui.checkbox(&mut form.auto, "Auto-start on connect");
                if let Some(error) = &form.error {
                    ui.colored_label(scheme.ui("danger", Color32::LIGHT_RED), error);
                }
                ui.add_space(12.0);
                dialog_actions(ui, |ui| {
                    if dialog_primary(ui, "Save", scheme.ui("accent", scheme.ansi(4))) {
                        save = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            cancel |= closed;
            if save {
                let edited_id = form.id;
                let result = self
                    .store
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("Settings unavailable"))
                    .and_then(|store| save_forward_form(store, &form));
                self.forward_rows.loaded = None;
                match result {
                    Ok(()) => {
                        if let Some(id) = edited_id {
                            match self.store.as_ref().unwrap().get_port_forward(id) {
                                Ok(updated) => self.forwards.restart_if_running(updated),
                                Err(error) => self.error = Some(error),
                            }
                        }
                        cancel = true;
                    }
                    Err(error) => form.error = Some(format!("{error:#}")),
                }
            }
            if !cancel {
                self.forward_form = Some(form);
            }
        }
        if let Some(id) = self.delete_forward {
            let mut confirm = false;
            let mut cancel = false;
            let closed = titled_dialog(ctx, "Delete port forward?", 360.0, scheme, |ui| {
                ui.label("Delete this saved port forward?");
                ui.add_space(12.0);
                dialog_actions(ui, |ui| {
                    if dialog_primary(ui, "Delete", scheme.ui("danger", scheme.ansi(1))) {
                        confirm = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            cancel |= closed;
            if confirm {
                self.stop_forward(id);
                if let Some(store) = &self.store {
                    self.forward_rows.loaded = None;
                    if let Err(error) = store.delete_port_forward(id) {
                        self.error = Some(error);
                    }
                }
                cancel = true;
            }
            if cancel {
                self.delete_forward = None;
            }
        }

        if self.profile_manager_open {
            let Some(mut profile) = self
                .profile_form
                .take()
                .or_else(|| self.profiles.profiles.first().cloned())
            else {
                self.profile_manager_open = false;
                return;
            };
            let profile_exists = self.profiles.profiles.iter().any(|p| p.id == profile.id);
            let is_default = profile.id == self.profiles.default_id;
            let mut selected = None;
            let mut add_new = false;
            let mut save = false;
            let mut close = false;
            let mut remove = false;
            let mut make_default = false;
            let mut browse_program = false;
            let modal = form_modal(
                ctx,
                egui::Id::new("terminal_profile_manager"),
                860.0,
                20,
                scheme,
                |ui| {
                    ui.visuals_mut().override_text_color =
                        Some(scheme.ui("text", scheme.foreground()));
                    ui.visuals_mut().weak_text_color =
                        Some(scheme.ui("muted", scheme.foreground()));
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Edit terminal profiles")
                                .size(16.0)
                                .ui_bold(ui)
                                .color(scheme.ui("text", scheme.foreground())),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_sized(
                                    [32.0, 32.0],
                                    egui::Button::new(
                                        egui::RichText::new("×")
                                            .color(scheme.ui("text", scheme.foreground())),
                                    )
                                    .fill(scheme.ui("surfaceAlt", scheme.background()))
                                    .stroke(egui::Stroke::new(
                                        1.0_f32,
                                        scheme.ui("border", scheme.ansi(8)),
                                    ))
                                    .corner_radius(6.0),
                                )
                                .on_hover_text("Close")
                                .clicked()
                            {
                                close = true;
                            }
                        });
                    });
                    ui.add_space(14.0);
                    let width = ui.available_width();
                    let stacked = width < 660.0;
                    let left_width = if stacked { width } else { 300.0 };
                    let right_width = if stacked { width } else { width - 324.0 };
                    let layout = if stacked {
                        egui::Layout::top_down(egui::Align::Min)
                    } else {
                        egui::Layout::left_to_right(egui::Align::Min)
                    };
                    ui.with_layout(layout, |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.allocate_ui_with_layout(
                            Vec2::new(left_width, if stacked { 0.0 } else { 140.0 }),
                            egui::Layout::top_down(egui::Align::Min),
                            |left| {
                                egui::Frame::new()
                                    .fill(scheme.ui("surface", scheme.background()))
                                    .stroke(egui::Stroke::new(1.0_f32, scheme.ui("border", scheme.ansi(8))))
                                    .corner_radius(10.0)
                                    .show(left, |ui| {
                                ui.horizontal(|ui| {
                                    ui.add_space(12.0);
                                    ui.label(egui::RichText::new("PROFILES").size(11.0).color(scheme.ui("subtle", scheme.ansi(8))));
                                });
                                let divider_y = ui.cursor().min.y;
                                ui.painter().line_segment(
                                    [Pos2::new(ui.min_rect().left(), divider_y), Pos2::new(ui.max_rect().right(), divider_y)],
                                    egui::Stroke::new(1.0_f32, scheme.ui("border", scheme.ansi(8))),
                                );
                                ui.add_space(2.0);
                                let list_height = if stacked { 170.0 } else { 420.0 };
                                egui::ScrollArea::vertical().max_height(list_height).show(ui, |ui| {
                                    for item in &self.profiles.profiles {
                                        let is_selected = item.id == profile.id;
                                        let default = item.id == self.profiles.default_id;
                                        let (row, response) = ui.allocate_exact_size(
                                            Vec2::new(ui.available_width(), 34.0),
                                            Sense::click(),
                                        );
                                        let painter = ui.painter_at(row);
                                        if is_selected {
                                            painter.rect_filled(row, 0.0, scheme.ui("surfaceHover", scheme.ui("surfaceAlt", scheme.background())));
                                        }
                                        let text_color = scheme.ui("text", scheme.foreground());
                                            painter.text(Pos2::new(row.left() + 12.0, row.center().y), egui::Align2::LEFT_CENTER, &item.name, FontId::proportional(12.0), text_color);
                                        if default {
                                            painter.text(Pos2::new(row.right() - 12.0, row.center().y), egui::Align2::RIGHT_CENTER, "Default", FontId::proportional(11.0), text_color);
                                        }
                                            painter.rect_filled(
                                                Rect::from_min_size(
                                                    Pos2::new(row.left(), row.bottom() - 1.0),
                                                    Vec2::new(row.width(), 1.0),
                                                ),
                                                0.0,
                                                scheme.ui("borderMuted", scheme.ansi(8)),
                                            );
                                        if response.clicked() { selected = Some(item.clone()); }
                                    }
                                });
                                    });
                            },
                        );
                        ui.add_space(if stacked { 14.0 } else { 24.0 });
                        ui.allocate_ui_with_layout(
                            Vec2::new(right_width, if stacked { 0.0 } else { 461.0 }),
                            egui::Layout::top_down(egui::Align::Min),
                            |right| {
                                egui::Frame::new()
                                    .fill(scheme.ui("surface", scheme.background()))
                                    .stroke(egui::Stroke::new(1.0_f32, scheme.ui("border", scheme.ansi(8))))
                                    .corner_radius(10.0)
                                    .inner_margin(18.0)
                                    .show(right, |ui| {
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.label(egui::RichText::new(if profile_exists { "Edit terminal profile" } else { "Add terminal profile" }).size(16.0).ui_bold(ui).color(scheme.ui("text", scheme.foreground())));
                                        ui.add_space(4.0);
                                        ui.label(egui::RichText::new("The selected program will run when opening a new terminal tab.").size(12.0).color(scheme.ui("subtle", scheme.ansi(8))));
                                    });
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                        if ui.add_sized([80.0, 32.0], egui::Button::new(egui::RichText::new("Add New").color(scheme.ui("text", scheme.foreground())))
                                            .fill(scheme.ui("surfaceAlt", scheme.background()))
                                            .stroke(egui::Stroke::new(1.0_f32, scheme.ui("border", scheme.ansi(8))))
                                            .corner_radius(6.0)).clicked() { add_new = true; }
                                    });
                                });
                                ui.add_space(24.0);
                                ui.add_enabled_ui(!is_default, |ui| {
                                    profile_field_label(ui, "NAME", scheme); ui.add_space(10.0); ui.add_sized([ui.available_width(), 32.0], centered_singleline_input(&mut profile.name));
                                    ui.add_space(18.0);
                                    profile_field_label(ui, "PROGRAM", scheme); ui.add_space(10.0);
                                    ui.horizontal(|ui| {
                                        ui.add_sized([ui.available_width() - 78.0, 32.0], centered_singleline_input(&mut profile.program));
                                        ui.add_space(10.0);
                                        browse_program = ui.add_enabled(self.busy.is_none(), egui::Button::new(egui::RichText::new("Browse").color(scheme.ui("text", scheme.foreground())))
                                            .min_size(Vec2::new(65.0, 32.0))
                                            .fill(scheme.ui("surfaceAlt", scheme.background()))
                                            .stroke(egui::Stroke::new(1.0_f32, scheme.ui("border", scheme.ansi(8))))
                                            .corner_radius(6.0)).clicked();
                                    });
                                    ui.add_space(18.0);
                                    profile_field_label(ui, "COMMAND-LINE ARGUMENTS", scheme); ui.add_space(10.0); ui.add_sized([ui.available_width(), 32.0], centered_singleline_input(&mut profile.args));
                                    ui.add_space(18.0);
                                    profile_field_label(ui, "DEFAULT WORKING DIRECTORY", scheme); ui.add_space(10.0); ui.add_sized([ui.available_width(), 32.0], centered_singleline_input(&mut profile.cwd).hint_text("Leave blank to use the system default"));
                                });
                                if is_default { ui.add_space(4.0); ui.label(egui::RichText::new("The default profile cannot be edited. Set another profile as default first.").size(12.0).color(scheme.ui("subtle", scheme.ansi(8)))); }
                                if let Some(error) = &self.profile_error { ui.colored_label(scheme.ui("danger", Color32::LIGHT_RED), error); }
                                ui.add_space(18.0); ui.separator(); ui.add_space(11.0);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    if profile_exists && !is_default && ui.add_enabled(self.profiles_writable, egui::Button::new(egui::RichText::new("Delete Profile").color(scheme.ui("danger", Color32::LIGHT_RED)))
                                        .fill(Color32::TRANSPARENT)
                                        .stroke(egui::Stroke::new(1.0_f32, scheme.ui("danger", Color32::LIGHT_RED)))
                                        .corner_radius(6.0)).clicked() { remove = true; }
                                    dialog_actions(ui, |ui| {
                                        if !is_default && ui.add_enabled(self.profiles_writable, egui::Button::new(egui::RichText::new(if profile_exists { "Save Changes" } else { "Save" }).color(button_ink(scheme.ui("accent", scheme.ansi(4)))))
                                            .min_size(Vec2::new(58.0, 32.0))
                                            .fill(scheme.ui("accent", scheme.ansi(4)))
                                            .stroke(egui::Stroke::NONE)
                                            .corner_radius(6.0)).clicked() { save = true; }
                                        if ui.add_sized([62.0, 32.0], egui::Button::new(egui::RichText::new("Close").color(scheme.ui("text", scheme.foreground())))
                                            .fill(scheme.ui("surfaceAlt", scheme.background()))
                                            .stroke(egui::Stroke::new(1.0_f32, scheme.ui("border", scheme.ansi(8))))
                                            .corner_radius(6.0)).clicked() { close = true; }
                                        if profile_exists && !is_default && ui.add_enabled(self.profiles_writable, egui::Button::new(egui::RichText::new("Set Default").color(scheme.ui("text", scheme.foreground())))
                                            .fill(scheme.ui("surfaceAlt", scheme.background()))
                                            .stroke(egui::Stroke::new(1.0_f32, scheme.ui("border", scheme.ansi(8))))
                                            .corner_radius(6.0)).clicked() { make_default = true; }
                                    });
                                });
                                    });
                            },
                        );
                    });
                },
            );
            close |= modal.should_close();
            self.profile_form = Some(profile);
            if let Some(next) = selected {
                self.profile_form = Some(next);
                self.profile_error = None;
            }
            if add_new {
                match profiles::new_id() {
                    Ok(id) => {
                        self.profile_form = Some(Profile {
                            id,
                            name: String::new(),
                            program: String::new(),
                            args: String::new(),
                            cwd: String::new(),
                            platform: profiles::platform().into(),
                        });
                        self.profile_error = None;
                    }
                    Err(error) => {
                        self.profile_error = Some(format!("Cannot create profile: {error:#}"))
                    }
                }
            }
            if save {
                self.save_profile_manager_form();
            }
            if make_default || remove {
                self.update_profile_manager_selection(make_default, remove);
            }
            if browse_program {
                let current = self
                    .profile_form
                    .as_ref()
                    .map(|p| p.program.clone())
                    .unwrap_or_default();
                self.start_worker(ctx, true, move || {
                    let mut picker = rfd::FileDialog::new().set_title("Select Terminal Program");
                    let current_path = std::path::Path::new(&current);
                    if let Some(parent) = current_path
                        .parent()
                        .filter(|path| !path.as_os_str().is_empty())
                    {
                        picker = picker.set_directory(parent);
                    }
                    if let Some(file_name) = current_path.file_name() {
                        picker = picker.set_file_name(file_name.to_string_lossy());
                    }
                    WorkerResult::ProfileProgramPicker(picker.pick_file())
                });
                if self.busy.is_some() {
                    self.busy_label = "Selecting terminal program";
                }
            }
            if close {
                self.profile_manager_open = false;
                self.profile_form = None;
                self.profile_error = None;
            }
        }

        if let Some(form) = &mut self.session_form {
            let groups = self
                .store
                .as_ref()
                .and_then(|store| store.list_groups().ok())
                .unwrap_or_default();
            let mut save = false;
            let mut cancel = false;
            let mut add_group = false;
            let mut browse_key = false;
            if self.busy.is_none() && self.pending_master.is_none() && self.error.is_none() {
                let modal = form_modal(
                    ctx,
                    egui::Id::new("session_editor"),
                    500.0,
                    16,
                    scheme,
                    |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(if form.id.is_some() {
                                    "Edit Session"
                                } else {
                                    "New Session"
                                })
                                .size(16.0)
                                .ui_bold(ui)
                                .color(scheme.ui("text", scheme.foreground())),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_sized([32.0, 32.0], egui::Button::new("×"))
                                        .on_hover_text("Close")
                                        .clicked()
                                    {
                                        cancel = true;
                                    }
                                },
                            );
                        });
                        ui.add_space(12.0);
                        save |= session_field(ui, "Name", &mut form.name, "", false);
                        ui.horizontal(|ui| {
                            let host_width = (ui.available_width() - 108.0).max(40.0);
                            ui.vertical(|ui| {
                                ui.set_width(host_width);
                                save |= session_field(ui, "Host", &mut form.host, "", false);
                            });
                            ui.add_space(8.0);
                            ui.vertical(|ui| {
                                ui.set_width(100.0);
                                save |= session_field(ui, "Port", &mut form.port, "", false);
                            });
                        });
                        save |= session_field(ui, "Username", &mut form.username, "", false);
                        session_label(ui, "Auth Method");
                        let auth_label = match form.auth.as_str() {
                            "key" => "Private Key",
                            "agent" => "SSH Agent",
                            _ => "Password",
                        };
                        let auth_options = [
                            ("password", "Password"),
                            ("key", "Private Key"),
                            ("agent", "SSH Agent"),
                        ];
                        let auth_selected = auth_options
                            .iter()
                            .position(|(value, _)| *value == form.auth)
                            .unwrap_or(0);
                        let (auth_pending, auth_commit) = session_combo_keyboard(
                            ui,
                            "session_auth",
                            auth_selected,
                            auth_options.len(),
                        );
                        if auth_commit {
                            form.auth = auth_options[auth_pending].0.into();
                        }
                        form_combo("session_auth", auth_label)
                            .icon(session_combo_icon)
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                for (index, (value, label)) in auth_options.iter().enumerate() {
                                    if ui.selectable_label(index == auth_pending, *label).clicked()
                                    {
                                        form.auth = (*value).into();
                                    }
                                }
                            });
                        if form.auth != "agent" {
                            form.agent_forwarding = false;
                        }
                        ui.add_space(13.0);
                        if form.auth == "password" {
                            save |= session_field(
                                ui,
                                "Password",
                                &mut form.secret,
                                if form.id.is_some() {
                                    "Leave blank to keep existing"
                                } else {
                                    ""
                                },
                                true,
                            );
                        } else if form.auth == "key" {
                            session_label(ui, "Private Key Path");
                            ui.horizontal(|ui| {
                                let field_width = (ui.available_width() - 148.0).max(40.0);
                                ui.add_sized(
                                    [field_width, 32.0],
                                    centered_singleline_input(&mut form.key_path)
                                        .interactive(false)
                                        .hint_text(
                                            egui::RichText::new("No private key selected")
                                                .color(ui.visuals().weak_text_color()),
                                        )
                                        .margin(egui::Margin::symmetric(10, 6)),
                                );
                                ui.add_space(8.0);
                                if ui
                                    .add_sized([72.0, 32.0], egui::Button::new("Browse"))
                                    .clicked()
                                {
                                    browse_key = true;
                                }
                                ui.add_space(8.0);
                                if ui
                                    .add_enabled(
                                        !form.key_path.is_empty(),
                                        egui::Button::new("Clear").min_size(Vec2::new(60.0, 32.0)),
                                    )
                                    .clicked()
                                {
                                    form.key_path.clear();
                                }
                            });
                            ui.add_space(13.0);
                        } else {
                            ui.checkbox(&mut form.agent_forwarding, "Enable agent forwarding");
                            ui.add_space(13.0);
                        }
                        save |= session_field(
                            ui,
                            "Startup Command (optional)",
                            &mut form.startup,
                            "e.g. tmux attach",
                            false,
                        );
                        session_label(ui, "Jump Host (optional)");
                        let jump_label = form
                            .jump
                            .and_then(|id| self.sessions.iter().find(|s| s.id == id))
                            .map(|s| format!("{} ({}@{}:{})", s.name, s.username, s.host, s.port))
                            .unwrap_or_else(|| "None".into());
                        let jump_options: Vec<_> = self
                            .sessions
                            .iter()
                            .filter(|session| Some(session.id) != form.id)
                            .collect();
                        let jump_selected = form
                            .jump
                            .and_then(|id| {
                                jump_options
                                    .iter()
                                    .position(|session| session.id == id)
                                    .map(|index| index + 1)
                            })
                            .unwrap_or(0);
                        let (jump_pending, jump_commit) = session_combo_keyboard(
                            ui,
                            "session_jump",
                            jump_selected,
                            jump_options.len() + 1,
                        );
                        if jump_commit {
                            form.jump = jump_pending
                                .checked_sub(1)
                                .map(|index| jump_options[index].id);
                        }
                        form_combo("session_jump", jump_label)
                            .icon(session_combo_icon)
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                if ui.selectable_label(jump_pending == 0, "None").clicked() {
                                    form.jump = None;
                                }
                                for (index, session) in jump_options.iter().enumerate() {
                                    if ui
                                        .selectable_label(
                                            jump_pending == index + 1,
                                            format!(
                                                "{} ({}@{}:{})",
                                                session.name,
                                                session.username,
                                                session.host,
                                                session.port
                                            ),
                                        )
                                        .clicked()
                                    {
                                        form.jump = Some(session.id);
                                    }
                                }
                            });
                        ui.add_space(13.0);
                        session_label(ui, "Group (optional)");
                        let group_label = if form.adding_group {
                            "+ Add new..."
                        } else {
                            form.group
                                .and_then(|id| groups.iter().find(|g| g.id == id))
                                .map(|g| g.name.as_str())
                                .unwrap_or("None")
                        };
                        let group_selected = if form.adding_group {
                            groups.len() + 1
                        } else {
                            form.group
                                .and_then(|id| {
                                    groups
                                        .iter()
                                        .position(|group| group.id == id)
                                        .map(|index| index + 1)
                                })
                                .unwrap_or(0)
                        };
                        let (group_pending, group_commit) = session_combo_keyboard(
                            ui,
                            "session_group",
                            group_selected,
                            groups.len() + 2,
                        );
                        if group_commit {
                            form.adding_group = group_pending == groups.len() + 1;
                            if form.adding_group {
                                self.group_input.clear();
                            } else {
                                form.group =
                                    group_pending.checked_sub(1).map(|index| groups[index].id);
                            }
                        }
                        form_combo("session_group", group_label)
                            .icon(session_combo_icon)
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                if ui.selectable_label(group_pending == 0, "None").clicked() {
                                    form.group = None;
                                    form.adding_group = false;
                                }
                                for (index, group) in groups.iter().enumerate() {
                                    if ui
                                        .selectable_label(group_pending == index + 1, &group.name)
                                        .clicked()
                                    {
                                        form.group = Some(group.id);
                                        form.adding_group = false;
                                    }
                                }
                                if ui
                                    .selectable_label(
                                        group_pending == groups.len() + 1,
                                        "+ Add new...",
                                    )
                                    .clicked()
                                {
                                    form.adding_group = true;
                                    self.group_input.clear();
                                }
                            });
                        if form.adding_group {
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                let response = ui.add_sized(
                                    [(ui.available_width() - 72.0).max(40.0), 32.0],
                                    centered_singleline_input(&mut self.group_input)
                                        .hint_text("Enter group name"),
                                );
                                ui.add_space(8.0);
                                if ui
                                    .add_sized([64.0, 32.0], egui::Button::new("Save"))
                                    .clicked()
                                    || (response.lost_focus()
                                        && ui.input(|i| i.key_pressed(Key::Enter)))
                                {
                                    add_group = true;
                                }
                            });
                        }
                        ui.add_space(13.0);
                        dialog_actions(ui, |ui| {
                            if ui
                                .add_sized(
                                    [72.0, 32.0],
                                    filled_button(
                                        if form.id.is_some() {
                                            "Update"
                                        } else {
                                            "Create"
                                        },
                                        scheme.ui("accent", Color32::from_rgb(78, 161, 255)),
                                    ),
                                )
                                .clicked()
                            {
                                save = true;
                            }
                            ui.add_space(8.0);
                            if ui
                                .add_sized([72.0, 32.0], egui::Button::new("Cancel"))
                                .clicked()
                            {
                                cancel = true;
                            }
                        });
                    },
                );
                if modal.backdrop_response.secondary_clicked()
                    || (modal.is_top_modal
                        && !modal.any_popup_open
                        && ctx.input(|input| input.key_pressed(Key::Escape)))
                {
                    cancel = true;
                }
            } else if ctx.memory(|memory| {
                memory.top_modal_layer()
                    == Some(egui::LayerId::new(
                        egui::Order::Foreground,
                        egui::Id::new("session_editor"),
                    ))
            }) {
                // Let egui retire the modal layer before a password prompt,
                // error, or native picker needs keyboard and pointer input.
                ctx.request_repaint();
            }
            if add_group {
                if let Some(store) = &self.store {
                    let name = self.group_input.trim();
                    if !name.is_empty() {
                        match store.create_group(name.into()) {
                            Ok(group) => {
                                form.group = Some(group.id);
                                form.adding_group = false;
                                self.group_input.clear();
                            }
                            Err(error) => self.error = Some(error),
                        }
                    } else {
                        self.error = Some("Group name is required".into());
                    }
                }
            }
            let picker_path = browse_key.then(|| form.key_path.clone());
            if cancel {
                self.session_form = None;
                self.group_input.clear();
            }
            if save {
                self.save_session();
            }
            if let Some(path) = picker_path {
                self.start_worker(ctx, true, move || {
                    let mut picker = rfd::FileDialog::new().set_title("Select Private Key");
                    if let Some(parent) = std::path::Path::new(&path)
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                    {
                        picker = picker.set_directory(parent);
                    }
                    WorkerResult::PrivateKeyPicker(picker.pick_file())
                });
                if self.busy.is_some() {
                    self.busy_label = "Selecting private key";
                }
            }
        }

        if let Some(id) = self.delete_session {
            let mut confirm = false;
            let mut cancel = false;
            let closed = titled_dialog(ctx, "Delete SSH session?", 360.0, scheme, |ui| {
                if self.busy.is_some() || self.pending_master.is_some() {
                    ui.disable();
                }
                let name = self
                    .sessions
                    .iter()
                    .find(|s| s.id == id)
                    .map(|s| s.name.as_str())
                    .unwrap_or("this session");
                ui.label(format!("Delete {name} and its saved credentials?"));
                ui.add_space(12.0);
                dialog_actions(ui, |ui| {
                    if dialog_primary(ui, "Delete", scheme.ui("danger", scheme.ansi(1))) {
                        confirm = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            cancel |= closed;
            if confirm {
                self.remove_session(id);
                self.delete_session = None;
            }
            if cancel {
                self.delete_session = None;
            }
        }

        if let Some(prompt) = &mut self.key_prompt {
            let mut submit = false;
            let mut cancel = false;
            let closed = titled_dialog(ctx, "Private key passphrase", 420.0, scheme, |ui| {
                if self.busy.is_some() || self.pending_master.is_some() {
                    ui.disable();
                }
                ui.label(format!(
                    "Unlock the private key for {}",
                    prompt.session.name
                ));
                ui.add_sized(
                    [ui.available_width(), 32.0],
                    centered_singleline_input(&mut prompt.input).password(true),
                );
                ui.checkbox(&mut prompt.save, "Save passphrase");
                ui.add_space(12.0);
                dialog_actions(ui, |ui| {
                    if dialog_primary(ui, "Connect", scheme.ui("accent", scheme.ansi(4))) {
                        submit = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            cancel |= closed;
            if cancel {
                self.key_prompt = None;
                self.pending_forward = None;
                self.clear_transient_passphrases();
            }
            if submit {
                self.submit_key_prompt(ctx);
            }
        }

        if let Some(pending) = self.pending_master {
            let mut submit = false;
            let mut cancel = false;
            let setup = matches!(
                pending,
                PendingMaster::Save { setup: true } | PendingMaster::SaveKey { setup: true }
            );
            let closed = titled_dialog(ctx, "Master Password", 420.0, scheme, |ui| {
                if self.busy.is_some() {
                    ui.disable();
                }
                ui.label(if setup {
                    "Set a master password to protect saved credentials."
                } else {
                    "Unlock saved credentials."
                });
                let input = ui.add_sized(
                    [ui.available_width(), 32.0],
                    centered_singleline_input(&mut self.master_input).password(true),
                );
                if self.busy.is_none()
                    && input.lost_focus()
                    && ui.input(|i| i.key_pressed(Key::Enter))
                {
                    submit = true;
                }
                ui.add_space(12.0);
                dialog_actions(ui, |ui| {
                    if dialog_primary(
                        ui,
                        if setup { "Set password" } else { "Unlock" },
                        scheme.ui("accent", scheme.ansi(4)),
                    ) {
                        submit = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            cancel |= closed;
            if cancel {
                self.pending_master = None;
                use zeroize::Zeroize;
                self.master_input.zeroize();
                if matches!(pending, PendingMaster::Connect(_)) {
                    self.pending_forward = None;
                    self.clear_transient_passphrases();
                }
            }
            if submit {
                self.submit_master(pending, ctx);
            }
        }
        if let Some((index, label)) = &mut self.rename {
            let index = *index;
            let mut save = false;
            let mut cancel = false;
            let closed = titled_dialog(ctx, "Rename tab", 360.0, scheme, |ui| {
                ui.add_sized(
                    [ui.available_width(), 32.0],
                    centered_singleline_input(label),
                );
                ui.add_space(12.0);
                dialog_actions(ui, |ui| {
                    if dialog_primary(ui, "Save", scheme.ui("accent", scheme.ansi(4))) {
                        save = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            cancel |= closed;
            if save {
                if let Some(tab) = self.tabs.get_mut(index) {
                    let label = label.trim();
                    if !label.is_empty() {
                        tab.label = label.into();
                    }
                }
                self.rename = None;
            }
            if cancel {
                self.rename = None;
            }
        }
        if self.busy.is_some() && self.busy_cancellable {
            let mut cancel = false;
            let closed = titled_dialog(ctx, self.busy_label, 360.0, scheme, |ui| {
                ui.label(
                    if matches!(
                        self.busy_label,
                        "Selecting editor" | "Selecting private key"
                    ) {
                        "Waiting for the file picker…"
                    } else {
                        "Preparing SSH connection…"
                    },
                );
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
            cancel |= closed;
            if cancel {
                self.cancel_worker();
            }
        }

        if self.error.is_none() {
            self.error = self
                .tabs
                .iter_mut()
                .find_map(|tab| tab.browser.as_mut()?.take_edit_upload_error());
        }
        if let Some(error) = self.error.clone() {
            let mut dismiss = false;
            let closed = titled_dialog(ctx, "xxterm", 420.0, scheme, |ui| {
                ui.label(error);
                ui.add_space(12.0);
                dialog_actions(ui, |ui| {
                    dismiss = dialog_primary(ui, "OK", scheme.ui("accent", scheme.ansi(4)));
                });
            });
            dismiss |= closed;
            if dismiss {
                self.error = None;
            }
        }

        if let Some(dialog) = &mut self.host_keys {
            dialog.show(ctx, scheme);
        }
        let tab_focus =
            ctx.data_mut(|data| data.get_temp::<SessionTabFocus>(session_tab_focus_id()));
        if tab_focus.is_some_and(|pending| ctx.memory(|memory| memory.focused()) != pending.origin)
        {
            ctx.data_mut(|data| data.remove::<SessionTabFocus>(session_tab_focus_id()));
        }
        // Popup contents are laid out on the frame after their anchor is
        // clicked. A quiet window needs a repaint to show that next frame.
        let popup_open = egui::Popup::is_any_open(ctx);
        let popup_state_id = egui::Id::new("xxterm-popup-was-open");
        let was_open = ctx.data_mut(|data| {
            let was_open = data.get_temp::<bool>(popup_state_id).unwrap_or(false);
            data.insert_temp(popup_state_id, popup_open);
            was_open
        });
        let popup_input = ctx.input(|input| {
            input.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::PointerButton { pressed: false, .. }
                        | egui::Event::Key { pressed: true, .. }
                )
            })
        });
        if popup_open && (!was_open || popup_input) {
            ctx.request_repaint();
        }
        window_chrome::resize_cursor(ctx);
    }
}

impl Drop for TerminalView {
    fn drop(&mut self) {
        // ConPTY teardown can block; keep that work off the UI thread.
        self.retire_transport();
    }
}

impl TerminalView {
    fn supports_sftp(&self) -> bool {
        matches!(self.source, TerminalSource::Ssh(_)) && !self.exited
    }

    fn poll(&mut self, ctx: &egui::Context, active: bool) {
        if let Some(until) = self.selection_flash_until {
            if std::time::Instant::now() >= until {
                self.terminal.clear_selection();
                self.selection_flash_until = None;
            } else {
                ctx.request_repaint_after(
                    until.saturating_duration_since(std::time::Instant::now()),
                );
            }
        }
        let (output, saturated) = self.transport.as_mut().map_or_else(
            || (Vec::new(), false),
            |pty| {
                drain_terminal_events(
                    || pty.try_recv(),
                    if active { 256 * 1024 } else { 64 * 1024 },
                )
            },
        );
        if saturated {
            ctx.request_repaint();
        }
        for event in output {
            match event {
                TransportEvent::Output(bytes) => {
                    self.terminal.advance(&bytes);
                    if !active {
                        self.unseen = true;
                    }
                }
                TransportEvent::Connected(connection) => {
                    self.connection = Some(connection.clone());
                    let context = ctx.clone();
                    let mut browser = Browser::new(connection, move || context.request_repaint());
                    if let Err(error) = browser.start(BrowserAction::List(".".into())) {
                        browser.error = Some(format!("{error:#}"));
                    }
                    self.browser = Some(browser);
                }
                TransportEvent::Exit(message) => {
                    // The output channel is terminal after an exit. Retire it now so a
                    // disconnected receiver cannot enqueue the same exit every frame.
                    self.retire_transport();
                    self.exited = true;
                    self.pending_input.clear();
                    self.pending_bytes = 0;
                    self.terminal.advance(format!("\r\n\x1b[31m{message}\r\n      - Press \"r\" to restart\r\n      - Press \"q\" to close\x1b[0m\r\n").as_bytes());
                    if !active {
                        self.unseen = true;
                    }
                }
            }
        }
        if let Some(browser) = &mut self.browser {
            if browser.poll() {
                let error = browser.error.take();
                if let Err(refresh_error) = browser.start(BrowserAction::List(browser.path.clone()))
                {
                    browser.error = Some(format!("{refresh_error:#}"));
                } else {
                    browser.error = error;
                }
            }
        }
        let events: Vec<_> = self.terminal.take_events().collect();
        for event in events {
            match event {
                TerminalEvent::PtyWrite(s) if !self.exited => self.queue(s.into_bytes()),
                TerminalEvent::FocusReport if !self.exited => {
                    self.queue(if self.focused { b"\x1b[I" } else { b"\x1b[O" }.to_vec());
                }
                TerminalEvent::ClipboardStore(_, s) => ctx.copy_text(s),
                TerminalEvent::CursorBlinkingChange => {
                    self.cursor_epoch = std::time::Instant::now();
                }
                _ => (),
            }
        }
        self.flush_input();
        if !self.pending_input.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(10));
        }
    }

    fn handle_scrollbar_event(
        &mut self,
        event: &egui::Event,
        rect: Rect,
        size: Size,
        cell_height: f32,
    ) -> bool {
        let grid = self.terminal.term.grid();
        let geometry = terminal_scrollbar_geometry(
            rect,
            size,
            cell_height,
            grid.history_size(),
            grid.display_offset(),
        );
        match *event {
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                ..
            } if !self.selecting && geometry.is_some_and(|(track, _)| track.contains(pos)) => {
                let (track, thumb) = geometry.unwrap();
                let grab = if thumb.contains(pos) {
                    pos.y - thumb.top()
                } else {
                    thumb.height() / 2.0
                };
                self.scrollbar_drag_offset = Some(grab);
                self.scrollbar_scroll_to(pos.y, grab, track, thumb);
                true
            }
            egui::Event::PointerMoved(pos) if self.scrollbar_drag_offset.is_some() => {
                if let Some((track, thumb)) = geometry {
                    self.scrollbar_scroll_to(
                        pos.y,
                        self.scrollbar_drag_offset.unwrap(),
                        track,
                        thumb,
                    );
                }
                true
            }
            egui::Event::PointerButton {
                button: egui::PointerButton::Primary,
                pressed: false,
                ..
            } if self.scrollbar_drag_offset.is_some() => {
                self.scrollbar_drag_offset = None;
                true
            }
            egui::Event::PointerGone if self.scrollbar_drag_offset.is_some() => {
                self.scrollbar_drag_offset = None;
                true
            }
            egui::Event::PointerButton { pos, .. }
                if geometry.is_some_and(|(track, _)| track.contains(pos)) && !self.selecting =>
            {
                true
            }
            _ => false,
        }
    }

    fn scrollbar_scroll_to(&mut self, pointer_y: f32, grab: f32, track: Rect, thumb: Rect) {
        let travel = track.height() - thumb.height();
        if travel <= 0.0 {
            return;
        }
        let progress = ((pointer_y - grab - track.top()) / travel).clamp(0.0, 1.0);
        let grid = self.terminal.term.grid();
        let desired = ((1.0 - f64::from(progress)) * grid.history_size() as f64).round() as i64;
        let delta = (desired - grid.display_offset() as i64)
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        self.terminal.term.scroll_display(Scroll::Delta(delta));
        self.history_wheel.reset();
    }

    fn draw(
        &mut self,
        ctx: &egui::Context,
        allow_input: bool,
        settings: &Settings,
        scheme: &Scheme,
        styled_fonts: bool,
    ) {
        self.zoom.sync(settings.font_size);
        self.terminal
            .term
            .set_default_colors(terminal_theme_colors(scheme));
        if !allow_input {
            self.ime.clear();
            self.pressed_link = None;
            self.scrollbar_drag_offset = None;
        }
        let palette = *self.terminal.term.colors();
        let cell_colors =
            TerminalCellColors::new(scheme, &palette, self.selection_flash_until.is_some());
        let background = cell_colors.default_bg;
        let foreground = cell_colors.default_fg;
        let cursor_color = color(Color::Named(NamedColor::Cursor), scheme, &palette);
        let cursor_text = scheme.terminal("cursorAccent", background);
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(background))
            .show(ctx, |ui| {
                let font = FontId::monospace(self.zoom.size() as f32);
                let glyph_width = ui.fonts_mut(|fonts| fonts.glyph_width(&font, 'M'));
                let cell_w = terminal_cell_width(glyph_width, ctx.pixels_per_point());
                let row_height = ui.fonts_mut(|fonts| fonts.row_height(&font));
                let cell_h = terminal_cell_height(row_height, ctx.pixels_per_point());
                let (rect, response) =
                    ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
                let popup_command = if allow_input
                    && response.secondary_clicked()
                    && ui.input(|input| input.modifiers.shift)
                {
                    Some(egui::SetOpenCommand::Bool(true))
                } else if response.clicked() {
                    Some(egui::SetOpenCommand::Bool(false))
                } else {
                    None
                };
                context_menu(&response, scheme)
                    .open_memory(popup_command)
                    .show(|ui| {
                        if ui.button("Zoom In").clicked() {
                            self.zoom.change(1);
                            ui.close();
                            ctx.request_repaint();
                        }
                        if ui.button("Zoom Out").clicked() {
                            self.zoom.change(-1);
                            ui.close();
                            ctx.request_repaint();
                        }
                        ui.separator();
                        if ui.button("Close").clicked() {
                            self.close_requested = true;
                            ui.close();
                        }
                    });
                if allow_input && response.clicked() {
                    response.request_focus();
                }
                if allow_input && !response.has_focus() && !ctx.wants_keyboard_input() {
                    response.request_focus();
                }
                if allow_input && response.has_focus() {
                    // egui treats unfiltered arrows, Tab and Escape as focus
                    // navigation. A terminal must receive those keys as data.
                    // Clear navigation already detected this frame and lock
                    // these keys for subsequent frames.
                    ui.memory_mut(|memory| {
                        memory.set_focus_lock_filter(
                            response.id,
                            egui::EventFilter {
                                tab: true,
                                horizontal_arrows: true,
                                vertical_arrows: true,
                                escape: true,
                            },
                        );
                        memory.move_focus(egui::FocusDirection::None);
                    });
                }
                let can_focus = allow_input && response.has_focus() && !self.exited;
                for event in ui.input(|input| input.events.clone()) {
                    if let egui::Event::WindowFocused(focused) = event {
                        self.set_terminal_focus(can_focus && focused);
                    }
                }
                self.set_terminal_focus(can_focus && ui.input(|input| input.focused));
                let size = Size::new(
                    ((rect.width() - 4.0 - TERMINAL_SCROLLBAR_WIDTH) / cell_w).max(2.0) as u16,
                    ((rect.height() - 6.0) / cell_h).max(1.0) as u16,
                );
                if size != self.size {
                    self.terminal.resize(size);
                    if let Some(pty) = &self.transport {
                        if let Err(e) = pty.resize(size) {
                            self.error = Some(format!("Resize failed: {e}"));
                        }
                    }
                    self.size = size;
                }
                // Start with the measured grid. Resizing a just-spawned ConPTY
                // can race the shell's own initial line-editor dimensions.
                if self.start_pending {
                    self.start_pending = false;
                    self.start(ctx);
                }
                let mode = *self.terminal.term.mode();
                let mouse_mode = mode.intersects(TermMode::MOUSE_MODE);
                // X10 reports presses only, so the viewport still handles wheel events.
                let mouse_wheel_mode = mouse_mode && !mode.contains(TermMode::MOUSE_X10);
                if allow_input && response.has_focus() {
                    let events = ui.input(|i| i.events.clone());
                    let mut clipboard_shortcuts: VecDeque<_> = ctx
                        .data_mut(|data| data.remove_temp::<Vec<egui_winit::ClipboardShortcut>>(clipboard_shortcuts_id()))
                        .unwrap_or_default()
                        .into();
                    let ime_committed = events
                        .iter()
                        .any(|event| matches!(event, egui::Event::Ime(egui::ImeEvent::Commit(text)) if !text.is_empty() && text != "\n" && text != "\r"));
                    for event in events {
                        if self.handle_scrollbar_event(&event, rect, size, cell_h) {
                            self.pressed_link = None;
                            continue;
                        }
                        if let egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            ..
                        } = &event
                        {
                            let link = link_at_position(&self.terminal, *pos, rect, cell_w, cell_h, size);
                            if *pressed {
                                self.pressed_link = link;
                            } else if let (Some(down), Some(up)) = (self.pressed_link.take(), link) {
                                if down == up {
                                    let url = up.hyperlink.uri();
                                    if url.starts_with("http://") || url.starts_with("https://") {
                                        ctx.open_url(egui::OpenUrl::new_tab(url));
                                    }
                                }
                            }
                        }
                        if self.exited {
                            if let egui::Event::Text(text) = &event {
                                match text.as_str() {
                                    "r" | "R" => {
                                        self.retire_transport();
                                        self.terminal
                                            .advance(b"\r\n\x1b[32mRestarting...\x1b[0m\r\n");
                                        self.start(ctx);
                                        if !self.exited {
                                            self.terminal.advance(b"\x1b[2J\x1b[H");
                                        }
                                    }
                                    "q" | "Q" => self.close_requested = true,
                                    _ => (),
                                }
                            }
                            continue;
                        }
                        match event {
                            egui::Event::Text(text) => {
                                if self.ime.active {
                                    continue;
                                }
                                let modifiers = ui.input(|i| i.modifiers);
                                if modifiers.alt && !modifiers.ctrl {
                                    self.queue_user_input(vec![0x1b]);
                                }
                                self.queue_user_input(text.into_bytes());
                            }
                            egui::Event::Paste(text) => {
                                let shortcut = clipboard_shortcuts.front().copied().filter(|shortcut| shortcut.paste);
                                if shortcut.is_some() { clipboard_shortcuts.pop_front(); }
                                if let Some(shortcut) = shortcut {
                                    if shortcut.key == Key::V && (shortcut.modifiers.shift || shortcut.modifiers.alt) {
                                        if let Some(bytes) = keyboard::key_bytes(shortcut.key, shortcut.modifiers, mode) {
                                            self.queue_user_input(bytes);
                                        }
                                        continue;
                                    }
                                }
                                if self
                                    .suppress_mouse_paste_until
                                    .is_none_or(|until| std::time::Instant::now() >= until)
                                {
                                    self.queue_user_input(keyboard::paste_bytes(&text, mode));
                                }
                            }
                            egui::Event::Copy | egui::Event::Cut => {
                                let cut = matches!(event, egui::Event::Cut);
                                let shortcut = clipboard_shortcuts.pop_front();
                                if !self.ime.active {
                                    let bytes = match shortcut {
                                        Some(shortcut) if !shortcut.paste && shortcut.cut == cut => keyboard::key_bytes(shortcut.key, shortcut.modifiers, mode),
                                        // Supports clipboard events injected without a key, as before.
                                        None => Some(vec![if cut { 24 } else { 3 }]),
                                        _ => None,
                                    };
                                    if let Some(bytes) = bytes {
                                        self.queue_user_input(bytes);
                                    }
                                }
                            }
                            egui::Event::Ime(event) => {
                                if let Some(bytes) = self.ime.event(event) {
                                    self.queue_user_input(bytes);
                                }
                            }
                            egui::Event::Key {
                                key,
                                pressed: true,
                                modifiers,
                                repeat,
                                ..
                            } => {
                                if self.ime.consumes_key(key, repeat, ime_committed) {
                                    continue;
                                }
                                if modifiers.shift && matches!(key, Key::PageUp | Key::PageDown) {
                                    let lines = i32::from(self.size.rows.saturating_sub(1));
                                    self.terminal.term.scroll_display(Scroll::Delta(if key == Key::PageUp { lines } else { -lines }));
                                    self.history_wheel.reset();
                                } else if let Some(delta) = keyboard::zoom_shortcut(key, modifiers) {
                                    self.zoom.change(delta);
                                    ctx.request_repaint();
                                } else if key == Key::Insert
                                    && modifiers.shift
                                    && !modifiers.ctrl
                                    && !modifiers.alt
                                {
                                    if let Ok(mut clipboard) = arboard::Clipboard::new() {
                                        if let Ok(text) = clipboard.get_text() {
                                            self.queue_user_input(keyboard::paste_bytes(&text, mode));
                                        }
                                    }
                                } else if let Some(bytes) =
                                    keyboard::key_bytes(key, modifiers, mode)
                                {
                                    self.queue_user_input(bytes);
                                }
                            }
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Middle,
                                pressed: true,
                                modifiers,
                            } if rect.contains(pos) && (!mouse_mode || modifiers.shift) => {
                                self.suppress_mouse_paste_until = Some(
                                    std::time::Instant::now()
                                        + std::time::Duration::from_millis(750),
                                );
                                if let Some(text) = read_middle_clipboard() {
                                    self.queue_user_input(keyboard::paste_bytes(&text, mode));
                                }
                            }
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers,
                            } if (!mouse_mode || modifiers.shift || (!pressed && self.selecting))
                                && (rect.contains(pos) || self.selecting) =>
                            {
                                let (col, row, side) = if pressed {
                                    selection_cell(pos, rect, cell_w, cell_h, size)
                                } else {
                                    selection_drag_cell(pos, rect, cell_w, cell_h, size, self.terminal.is_block_selection())
                                };
                                if pressed {
                                    self.selection_flash_until = None;
                                    let now = ui.input(|input| input.time);
                                    let clicks = self.last_selection_click
                                        .filter(|(time, point, _)| now - *time <= 0.3 && point.distance(pos) <= 6.0)
                                        .map_or(1, |(_, _, count)| (count % 3) + 1);
                                    self.selection_press = Some((now, pos, clicks));
                                    self.selection_drag_pointer = Some(pos);
                                    self.selection_scroll_at = now + 0.05;
                                    if modifiers.shift && !mouse_mode {
                                        self.terminal.update_selection(col, row, side);
                                    } else if clicks == 2 {
                                        self.terminal.begin_word_selection(col, row);
                                    } else if clicks == 3 {
                                        self.terminal.begin_line_selection(col, row);
                                    } else if modifiers.alt {
                                        self.terminal.begin_block_selection(col, row, side);
                                    } else {
                                        self.terminal.begin_selection(col, row, side);
                                    }
                                    self.selecting = true;
                                } else if self.selecting {
                                    self.terminal.update_selection(col, row, side);
                                    self.selecting = false;
                                    self.selection_drag_pointer = None;
                                    let now = ui.input(|input| input.time);
                                    self.last_selection_click = self.selection_press.take()
                                        .filter(|(time, start, _)| now - *time <= 0.3 && start.distance(pos) <= 6.0)
                                        .map(|(_, _, count)| (now, pos, count));
                                    if let Some(text) =
                                        self.terminal.selection_text().filter(|s| !s.is_empty())
                                    {
                                        ctx.copy_text(text);
                                        let until = std::time::Instant::now()
                                            + std::time::Duration::from_millis(100);
                                        self.selection_flash_until = Some(until);
                                        ctx.request_repaint_after(
                                            std::time::Duration::from_millis(100),
                                        );
                                    } else {
                                        self.terminal.clear_selection();
                                    }
                                }
                            }
                            egui::Event::PointerMoved(pos) if self.selecting => {
                                self.selection_drag_pointer = Some(pos);
                                let (col, row, side) = selection_drag_cell(
                                    pos, rect, cell_w, cell_h, size, self.terminal.is_block_selection(),
                                );
                                self.terminal.update_selection(col, row, side);
                            }
                            egui::Event::PointerButton {
                                pos,
                                button,
                                pressed,
                                modifiers,
                            } if mouse_mode
                                && (rect.contains(pos)
                                    || (!pressed && self.mouse_button != MouseButton::None))
                                && !modifiers.shift =>
                            {
                                let button = match button {
                                    egui::PointerButton::Primary => MouseButton::Left,
                                    egui::PointerButton::Middle => MouseButton::Middle,
                                    egui::PointerButton::Secondary => MouseButton::Right,
                                    _ => continue,
                                };
                                if button == MouseButton::Middle {
                                    self.suppress_mouse_paste_until = Some(
                                        std::time::Instant::now()
                                            + std::time::Duration::from_millis(750),
                                    );
                                }
                                let position = mouse_position(pos, rect, cell_w, cell_h, size);
                                let action = if pressed {
                                    MouseAction::Press
                                } else {
                                    MouseAction::Release
                                };
                                if let Some(bytes) = mouse::encode(
                                    mode,
                                    button,
                                    action,
                                    position,
                                    mouse_modifiers(modifiers),
                                ) {
                                    self.queue(bytes);
                                }
                                self.mouse_button =
                                    if pressed { button } else { MouseButton::None };
                                self.mouse_motion = None;
                            }
                            egui::Event::PointerMoved(pos) if mouse_mode && rect.contains(pos) => {
                                let position = mouse_position(pos, rect, cell_w, cell_h, size);
                                let modifiers = ui.input(|i| i.modifiers);
                                let report_modifiers = mouse_modifiers(modifiers);
                                let pixels = mode.contains(TermMode::SGR_PIXEL_MOUSE);
                                let (x, y) = if pixels { (position.x, position.y) } else { (u32::from(position.col), u32::from(position.row)) };
                                let movement = (x, y, self.mouse_button, report_modifiers, pixels);
                                if self.mouse_motion != Some(movement) && !modifiers.shift {
                                    if let Some(bytes) = mouse::encode(mode, self.mouse_button, MouseAction::Motion, position, report_modifiers) {
                                        self.queue(bytes);
                                        self.mouse_motion = Some(movement);
                                    }
                                }
                            }
                            egui::Event::MouseWheel {
                                delta, unit, modifiers,
                            } if (mouse_wheel_mode || mode.contains(TermMode::ALT_SCREEN))
                                && !modifiers.shift
                                && delta.y != 0.0
                                && response.hovered() =>
                            {
                                if !self.wheel.consume(delta.y, unit, cell_h, size.rows, mouse_modifiers(modifiers)) { continue; }
                                if let Some(pos) = ui.input(|i| i.pointer.hover_pos()) {
                                    if mouse_wheel_mode {
                                        let position = mouse_position(pos, rect, cell_w, cell_h, size);
                                        let button = if delta.y > 0.0 { MouseButton::WheelUp } else { MouseButton::WheelDown };
                                        if let Some(bytes) = mouse::encode(mode, button, MouseAction::Press, position, mouse_modifiers(modifiers)) {
                                            self.mouse_motion = None;
                                            if mode.intersects(TermMode::SGR_MOUSE | TermMode::SGR_PIXEL_MOUSE) { self.queue_user_input(bytes); } else { self.queue(bytes); }
                                        }
                                    } else {
                                        let key = if delta.y > 0.0 { Key::ArrowUp } else { Key::ArrowDown };
                                        if let Some(bytes) = keyboard::key_bytes(key, egui::Modifiers::default(), mode) {
                                            self.queue_user_input(bytes);
                                        }
                                    }
                                }
                            }
                            egui::Event::MouseWheel { delta, unit, modifiers }
                                if !mouse_wheel_mode && !mode.contains(TermMode::ALT_SCREEN)
                                    && (!modifiers.shift || cfg!(target_os = "macos"))
                                    && delta.y.abs() >= delta.x.abs() && delta.y != 0.0
                                    && response.hovered() =>
                            {
                                let grid = self.terminal.term.grid();
                                let offset = grid.display_offset();
                                let history = grid.history_size();
                                if (offset == 0 && delta.y < 0.0) || (offset == history && delta.y > 0.0) {
                                    self.history_wheel.reset();
                                } else {
                                    let lines = self.history_wheel.lines(delta.y, unit, cell_h, size.rows, mouse_modifiers(modifiers));
                                    self.terminal.term.scroll_display(Scroll::Delta(lines));
                                    let current = self.terminal.term.grid().display_offset();
                                    if (current == 0 && delta.y < 0.0) || (current == history && delta.y > 0.0) {
                                        self.history_wheel.reset();
                                    }
                                }
                            }
                            _ => (),
                        }
                    }
                    if self.selecting {
                        if let Some(pos) = self.selection_drag_pointer {
                            let amount = selection_drag_scroll_amount(pos.y, rect);
                            if amount != 0 {
                                let now = ui.input(|input| input.time);
                                if now >= self.selection_scroll_at {
                                    self.terminal.term.scroll_display(Scroll::Delta(-amount));
                                    let (col, row, side) = selection_drag_cell(
                                        pos, rect, cell_w, cell_h, size, self.terminal.is_block_selection(),
                                    );
                                    self.terminal.update_selection(col, row, side);
                                    self.selection_scroll_at = now + 0.05;
                                }
                                ctx.request_repaint_after(std::time::Duration::from_secs_f64(
                                    (self.selection_scroll_at - now).max(0.0),
                                ));
                            }
                        }
                    }
                }
                let hovered_link = if allow_input && response.hovered() {
                    ui.input(|input| input.pointer.hover_pos()).and_then(|pos| {
                        let grid = self.terminal.term.grid();
                        if terminal_scrollbar_geometry(rect, size, cell_h, grid.history_size(), grid.display_offset())
                            .is_some_and(|(track, _)| track.contains(pos)) { None }
                        else { link_at_position(&self.terminal, pos, rect, cell_w, cell_h, size) }
                    })
                } else {
                    None
                };
                if hovered_link.is_some() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let painter = ui.painter_at(rect);
                if let Some((track, thumb)) = terminal_scrollbar_geometry(
                    rect, size, cell_h, self.terminal.term.grid().history_size(),
                    self.terminal.term.grid().display_offset(),
                ) {
                    let pointer = ui.input(|input| input.pointer.hover_pos());
                    let color = if self.scrollbar_drag_offset.is_some() {
                        scheme.terminal("scrollbarSliderActiveBackground", Color32::from_rgba_unmultiplied(foreground.r(), foreground.g(), foreground.b(), 128))
                    } else if pointer.is_some_and(|point| thumb.contains(point)) {
                        scheme.terminal("scrollbarSliderHoverBackground", Color32::from_rgba_unmultiplied(255, 255, 255, 92))
                    } else {
                        scheme.ui("scrollbar", scheme.ansi(8))
                    };
                    // Keep the wide drag target while drawing a slim, fixed thumb.
                    let bar = Rect::from_center_size(thumb.center(), Vec2::new(6.0, thumb.height()));
                    painter.rect_filled(bar.intersect(track), 3.0, color);
                }
                let content = self.terminal.term.renderable_content();
                let display_offset = content.display_offset;
                let selection = content.selection;
                let cursor = content.cursor;
                let fonts = [
                    Flags::empty(),
                    Flags::BOLD,
                    Flags::ITALIC,
                    Flags::BOLD | Flags::ITALIC,
                ].map(|flags| cell_font(&font, flags, styled_fonts));
                // Paint every background before any glyph so the second half of
                // a wide glyph cannot be covered by a following cell's background.
                let mut background_run: Option<(i32, usize, Color32, usize)> = None;
                let flush_background_run = |run: &mut Option<(i32, usize, Color32, usize)>| {
                    if let Some((line, column, color, cells)) = run.take() {
                        let x = rect.left() + 4.0 + column as f32 * cell_w;
                        let y = rect.top() + 4.0 + (line + display_offset as i32) as f32 * cell_h;
                        painter.rect_filled(
                            Rect::from_min_size(
                                Pos2::new(x, y),
                                Vec2::new(cells as f32 * cell_w, cell_h),
                            ),
                            0.0,
                            color,
                        );
                    }
                };
                for item in content.display_iter {
                    let selected = selection.is_some_and(|selection| selection.contains(item.point));
                    let bg = cell_colors.background(item.cell, selected);
                    if bg == background {
                        flush_background_run(&mut background_run);
                        continue;
                    }
                    let line = item.point.line.0;
                    let column = item.point.column.0;
                    let continues_run = background_run.as_ref().is_some_and(
                        |(run_line, run_column, run_color, run_cells)| {
                            *run_line == line
                                && *run_color == bg
                                && *run_column + *run_cells == column
                        },
                    );
                    if continues_run {
                        if let Some((_, _, _, run_cells)) = &mut background_run {
                            *run_cells += 1;
                        }
                    } else {
                        flush_background_run(&mut background_run);
                        background_run = Some((line, column, bg, 1));
                    }
                }
                flush_background_run(&mut background_run);
                let mut run = String::with_capacity(size.cols as usize);
                let mut run_style: Option<(i32, usize, usize, Color32)> = None;
                let mut run_cells = 0usize;
                let mut has_decorations = hovered_link.is_some();
                let mut glyph_advances = [None; 4];
                let mut flush_run = |text: &mut String,
                                 style: &mut Option<(i32, usize, usize, Color32)>,
                                 cells: &mut usize| {
                    if let Some((line, column, font_index, color)) = style.take() {
                        let visible = text.trim_end_matches(' ');
                        if !visible.is_empty() {
                            let x = rect.left() + 4.0 + column as f32 * cell_w;
                            let y = rect.top()
                                + 4.0
                                + (line + display_offset as i32) as f32 * cell_h;
                            let run_rect = Rect::from_min_size(
                                Pos2::new(x, y),
                                Vec2::new(*cells as f32 * cell_w, cell_h),
                            );
                            let font = &fonts[font_index];
                            let glyph_advance = *glyph_advances[font_index].get_or_insert_with(|| {
                                painter
                                    .layout_no_wrap("M".to_owned(), font.clone(), Color32::PLACEHOLDER)
                                    .rows
                                    .first()
                                    .and_then(|row| row.glyphs.first())
                                    .map_or(cell_w, |glyph| glyph.advance_width)
                            });
                            let layout = terminal_ascii_layout_job(
                                visible.to_owned(),
                                font.clone(),
                                Color32::PLACEHOLDER,
                                cell_w,
                                glyph_advance,
                            );
                            let galley = painter.layout_job(layout);
                            let origin = terminal_text_origin(run_rect, &galley);
                            // A distinct scissor per run forces a separate wgpu draw.
                            // Share the pane clip when the complete glyph mesh fits.
                            let snapped = origin.round_to_pixels(galley.pixels_per_point);
                            let ink = galley.mesh_bounds.translate(snapped.to_vec2());
                            if run_rect.contains_rect(ink) {
                                painter.galley(origin, galley, color);
                            } else {
                                paint_cell_galley(&painter, run_rect, galley, color);
                            }
                        }
                    }
                    *cells = 0;
                    text.clear();
                };
                for item in self.terminal.term.grid().display_iter() {
                    let cell = item.cell;
                    // Ordinary spaces have no ink. Preserve internal spacing, but
                    // skip color and font lookup for blank cells and empty rows.
                    if cell.c == ' ' && cell.flags.is_empty() && cell.zerowidth().is_none() {
                        if run_style.is_some_and(|(line, _, _, _)| line == item.point.line.0) {
                            run.push(' ');
                            run_cells += 1;
                        }
                        continue;
                    }
                    let font_index = cell_font_index(cell.flags, styled_fonts);
                    let wide_spacer = cell
                        .flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER);
                    let wide = cell.flags.contains(Flags::WIDE_CHAR);
                    let zero_width = cell.zerowidth();
                    has_decorations |= cell.flags.intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT);
                    let simple_ascii = cell.c.is_ascii()
                        && zero_width.is_none()
                        && !cell.flags.contains(Flags::HIDDEN)
                        && !wide_spacer
                        && !wide;
                    if !simple_ascii {
                        flush_run(&mut run, &mut run_style, &mut run_cells);
                        if !wide_spacer && !cell.flags.contains(Flags::HIDDEN)
                            && (cell.c != ' ' || zero_width.is_some())
                        {
                            let x = rect.left() + 4.0 + item.point.column.0 as f32 * cell_w;
                            let y = rect.top() + 4.0 + (item.point.line.0 + display_offset as i32) as f32 * cell_h;
                            let width = cell_w * if wide { 2.0 } else { 1.0 };
                            let cell_rect = Rect::from_min_size(
                                Pos2::new(x, y),
                                Vec2::new(width, cell_h),
                            );
                            let mut text = cell.c.to_string();
                            if let Some(zero_width) = zero_width {
                                text.extend(zero_width);
                            }
                            let selected = selection.is_some_and(|selection| selection.contains(item.point));
                            let fg = cell_colors.foreground(cell, selected);
                            paint_cell_text(&painter, cell_rect, text, fonts[font_index].clone(), fg);
                        }
                        continue;
                    }
                    let selected = selection.is_some_and(|selection| selection.contains(item.point));
                    let fg = cell_colors.foreground(cell, selected);
                    let same_run = run_style.as_ref().is_some_and(
                        |(line, column, font, color)| {
                            *line == item.point.line.0
                                && *column + run_cells == item.point.column.0
                                && *font == font_index
                                && *color == fg
                        },
                    );
                    if !same_run {
                        flush_run(&mut run, &mut run_style, &mut run_cells);
                        run_style = Some((
                            item.point.line.0,
                            item.point.column.0,
                            font_index,
                            fg,
                        ));
                    }
                    run.push(cell.c);
                    run_cells += 1;
                }
                flush_run(&mut run, &mut run_style, &mut run_cells);

                if has_decorations {
                    for item in self.terminal.term.grid().display_iter() {
                        let cell = item.cell;
                        let row = item.point.line.0 + display_offset as i32;
                        let hovered = row >= 0 && hovered_link.as_ref().is_some_and(|link| {
                            let index = row as usize * size.cols as usize + item.point.column.0;
                            (link.start..=link.end).contains(&index)
                        });
                        if !cell.flags.intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
                            && !hovered
                        {
                            continue;
                        }
                        let selected = selection.is_some_and(|selection| selection.contains(item.point));
                        let fg = cell_colors.foreground(cell, selected);
                        let x = rect.left() + 4.0 + item.point.column.0 as f32 * cell_w;
                        let y = rect.top() + 4.0 + row as f32 * cell_h;
                        let width = cell_w * if cell.flags.contains(Flags::WIDE_CHAR) { 2.0 } else { 1.0 };
                        let cell_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(width, cell_h));
                        let underline = cell.underline_color().map(|value| cell_colors.foreground_color(value, cell.flags)).unwrap_or(fg);
                        draw_decorations(&painter, cell_rect, cell.flags, fg, underline);
                        if hovered {
                            painter.line_segment(
                                [Pos2::new(cell_rect.left(), cell_rect.bottom() - 1.0), Pos2::new(cell_rect.right(), cell_rect.bottom() - 1.0)],
                                egui::Stroke::new(1.0_f32, fg),
                            );
                        }
                    }
                }
                let cy = cursor.point.line.0 + display_offset as i32;
                if allow_input && response.has_focus() && !self.exited {
                    let ime_row = cy.clamp(0, size.rows as i32 - 1);
                    let pos = Pos2::new(
                        rect.left() + 4.0 + cursor.point.column.0 as f32 * cell_w,
                        rect.top() + 4.0 + ime_row as f32 * cell_h,
                    );
                    let cursor_rect = Rect::from_min_size(pos, Vec2::new(1.0, cell_h));
                    ctx.output_mut(|output| {
                        output.ime = Some(egui::output::IMEOutput { rect, cursor_rect })
                    });
                }
                if cy >= 0
                    && cy < size.rows as i32
                    && !matches!(
                        cursor.shape,
                        alacritty_terminal::vte::ansi::CursorShape::Hidden
                    )
                {
                    let pos = Pos2::new(
                        rect.left() + 4.0 + cursor.point.column.0 as f32 * cell_w,
                        rect.top() + 4.0 + cy as f32 * cell_h,
                    );
                    let focused = response.has_focus();
                    let blinking = self.terminal.term.cursor_style().blinking;
                    let phase = self.cursor_epoch.elapsed().as_millis() % 1000;
                    let visible = !focused || !blinking || phase < 500;
                    if focused && blinking {
                        let until_transition = 500 - (phase % 500) as u64;
                        ctx.request_repaint_after(std::time::Duration::from_millis(until_transition));
                    }
                    if visible {
                        let cursor_rect = Rect::from_min_size(pos, Vec2::new(cell_w, cell_h));
                        if !focused {
                            painter.rect_stroke(
                                cursor_rect,
                                0.0,
                                egui::Stroke::new(1.0_f32, cursor_color),
                                egui::StrokeKind::Inside,
                            );
                        } else {
                            match cursor.shape {
                                alacritty_terminal::vte::ansi::CursorShape::Underline => {
                                    painter.rect_filled(
                                        Rect::from_min_size(
                                            Pos2::new(pos.x, pos.y + cell_h - 2.0),
                                            Vec2::new(cell_w, 2.0),
                                        ),
                                        0.0,
                                        cursor_color,
                                    );
                                }
                                alacritty_terminal::vte::ansi::CursorShape::Beam => {
                                    painter.rect_filled(
                                        Rect::from_min_size(pos, Vec2::new(2.0, cell_h)),
                                        0.0,
                                        cursor_color,
                                    );
                                }
                                _ => {
                                    painter.rect_filled(cursor_rect, 0.0, cursor_color);
                                    let cell = &self.terminal.term.grid()[cursor.point.line]
                                        [cursor.point.column];
                                    let zero_width = cell.zerowidth();
                                    if (cell.c != ' ' || zero_width.is_some())
                                        && !cell
                                            .flags
                                            .intersects(Flags::HIDDEN | Flags::WIDE_CHAR_SPACER)
                                    {
                                        let mut text = cell.c.to_string();
                                        if let Some(zero_width) = zero_width {
                                            text.extend(zero_width);
                                        }
                                        let font_index = cell_font_index(cell.flags, styled_fonts);
                                        paint_cell_text(&painter, cursor_rect, text, fonts[font_index].clone(), cursor_text);
                                    }
                                }
                            }
                        }
                    }
                }
                if allow_input
                    && response.has_focus()
                    && !self.exited
                    && !self.ime.preedit.is_empty()
                {
                    let ime_row = cy.clamp(0, size.rows as i32 - 1);
                    let pos = Pos2::new(
                        rect.left() + 4.0 + cursor.point.column.0 as f32 * cell_w,
                        rect.top() + 4.0 + ime_row as f32 * cell_h,
                    );
                    let galley =
                        painter.layout_no_wrap(self.ime.preedit.clone(), font.clone(), foreground);
                    let text_rect = Rect::from_min_size(pos, galley.size());
                    painter.rect_filled(text_rect, 0.0, background);
                    painter.galley(pos, galley, foreground);
                    painter.line_segment(
                        [
                            Pos2::new(text_rect.left(), text_rect.bottom() - 1.0),
                            Pos2::new(text_rect.right(), text_rect.bottom() - 1.0),
                        ],
                        egui::Stroke::new(1.0_f32, foreground),
                    );
                }
                if let Some(error) = &self.error {
                    painter.text(
                        rect.right_top(),
                        egui::Align2::RIGHT_TOP,
                        error,
                        FontId::proportional(13.0),
                        scheme.ui("danger", Color32::LIGHT_RED),
                    );
                }
            });
        // Input is collected while painting; send it in this frame even when no
        // subsequent UI event arrives to trigger another repaint.
        self.flush_input();
        if !self.pending_input.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(10));
        }
    }
}

fn clipboard_shortcuts_id() -> egui::Id {
    egui::Id::new("xxterm-frame-clipboard-shortcuts")
}

fn form_modal<T>(
    ctx: &egui::Context,
    id: egui::Id,
    max_width: f32,
    padding: i8,
    scheme: &Scheme,
    add: impl FnOnce(&mut egui::Ui) -> T,
) -> egui::ModalResponse<T> {
    let viewport = ctx.content_rect().size();
    let width = (viewport.x - 34.0).min(max_width - 2.0).max(1.0);
    // Match the horizontal gutter so standard-height windows can show the action row.
    let max_height = (viewport.y - 34.0).max(1.0);
    let frame = egui::Frame::new()
        .fill(scheme.ui("surface", scheme.background()))
        .stroke(egui::Stroke::new(
            1.0_f32,
            scheme.ui("border", scheme.ansi(8)),
        ))
        .corner_radius(8.0);
    egui::Modal::new(id)
        .area(egui::Modal::default_area(id).default_size(Vec2::new(width + 2.0, max_height + 2.0)))
        .frame(frame)
        .backdrop_color(scheme.ui("overlay", Color32::from_black_alpha(143)))
        .show(ctx, |ui| {
            // An egui Area uses its previous content size as the next layout bound.
            // Give the scroll area the current viewport limit so the dialog can grow
            // again when a section expands or the window gets larger.
            let bounds =
                Rect::from_min_size(ui.next_widget_position(), Vec2::new(width, max_height));
            ui.scope_builder(egui::UiBuilder::new().max_rect(bounds), |ui| {
                ui.set_clip_rect(ui.clip_rect().intersect(bounds));
                ui.set_width(width);
                configure_form_ui(ui, scheme);
                egui::ScrollArea::vertical()
                    .id_salt("dialog_body")
                    .auto_shrink([false, true])
                    .min_scrolled_height(0.0)
                    .max_height(max_height)
                    .show(ui, |ui| {
                        egui::Frame::new()
                            .inner_margin(padding)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                add(ui)
                            })
                            .inner
                    })
                    .inner
            })
            .inner
        })
}

fn titled_dialog(
    ctx: &egui::Context,
    title: &str,
    width: f32,
    scheme: &Scheme,
    add: impl FnOnce(&mut egui::Ui),
) -> bool {
    let modal = form_modal(ctx, egui::Id::new(title), width, 16, scheme, |ui| {
        let closed = ui
            .horizontal(|ui| {
                ui.label(egui::RichText::new(title).size(16.0).ui_bold(ui));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_sized([32.0, 32.0], egui::Button::new("×"))
                        .on_hover_text("Close")
                        .clicked()
                })
                .inner
            })
            .inner;
        ui.add_space(12.0);
        ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
        add(ui);
        closed
    });
    modal.inner || modal.should_close()
}

fn dialog_actions(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 32.0),
        egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true),
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            add(ui);
        },
    );
}

// Select the higher-contrast ink for the actual button fill, independent
// of whether the surrounding theme is light or dark.
fn button_ink(fill: Color32) -> Color32 {
    let [r, g, b, _] = egui::Rgba::from(fill).to_array();
    let luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if luminance > 0.179 {
        Color32::BLACK
    } else {
        Color32::WHITE
    }
}

fn filled_button(label: &str, fill: Color32) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(label).color(button_ink(fill)))
        .fill(fill)
        .stroke(egui::Stroke::NONE)
        .corner_radius(6.0)
}

fn dialog_primary(ui: &mut egui::Ui, label: &str, fill: Color32) -> bool {
    ui.add(filled_button(label, fill).min_size(Vec2::new(72.0, 32.0)))
        .clicked()
}

fn configure_form_ui(ui: &mut egui::Ui, scheme: &Scheme) {
    ui.visuals_mut().override_text_color = Some(scheme.ui("text", scheme.foreground()));
    ui.spacing_mut().item_spacing = Vec2::ZERO;
    ui.spacing_mut().interact_size.y = 32.0;
    ui.spacing_mut().button_padding = Vec2::new(10.0, 6.0);
    for role in [egui::TextStyle::Body, egui::TextStyle::Button] {
        ui.style_mut()
            .text_styles
            .insert(role, FontId::proportional(13.0));
    }
    ui.visuals_mut().weak_text_color = Some(scheme.ui("muted", scheme.foreground()));
    let border = scheme.ui("inputBorder", scheme.ansi(8));
    let input = scheme.ui("input", scheme.background());
    let hover = scheme.ui("surfaceHover", scheme.ansi(8));
    let visuals = ui.visuals_mut();
    visuals.extreme_bg_color = input;
    for widget in [
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.noninteractive,
    ] {
        widget.bg_fill = input;
        widget.weak_bg_fill = input;
        widget.bg_stroke = egui::Stroke::new(1.0_f32, border);
        widget.corner_radius = egui::CornerRadius::same(6);
    }
    for widget in [&mut visuals.widgets.hovered, &mut visuals.widgets.active] {
        widget.bg_fill = hover;
        widget.weak_bg_fill = hover;
        widget.bg_stroke = egui::Stroke::new(1.0_f32, border);
        widget.corner_radius = egui::CornerRadius::same(6);
    }
    // The reference's thin scrollbar uses the theme's muted token.
    ui.visuals_mut().widgets.inactive.fg_stroke.color = scheme.ui("scrollbar", scheme.ansi(8));
    let scroll_style = &mut ui.spacing_mut().scroll;
    scroll_style.floating = false;
    scroll_style.bar_width = 6.0;
    scroll_style.bar_inner_margin = 3.0;
    scroll_style.bar_outer_margin = 3.0;
}

fn sidebar_forward_endpoint(forward: &PortForward, status: &ForwardStatus) -> String {
    let host = if forward.local_host.is_empty() {
        "127.0.0.1"
    } else {
        &forward.local_host
    };
    let port = match status {
        ForwardStatus::Active { bound_port } if forward.local_port == 0 => *bound_port,
        _ => forward.local_port,
    };
    let bind = format!("{host}:{port}");
    if forward.forward_type == "dynamic" {
        return format!("{bind} (SOCKS5)");
    }
    let target = format!(
        "{}:{}",
        forward
            .remote_host
            .as_deref()
            .filter(|h| !h.is_empty())
            .unwrap_or("?"),
        forward
            .remote_port
            .map_or_else(|| "?".into(), |p| p.to_string())
    );
    if forward.forward_type == "remote" {
        format!("{target} ← {bind}")
    } else {
        format!("{bind} → {target}")
    }
}

fn draw_sidebar_forward_row(
    ui: &mut egui::Ui,
    kind: &str,
    session_name: &str,
    endpoint: &str,
    status: &ForwardStatus,
    scheme: &Scheme,
) -> (egui::Response, egui::Response) {
    let failed = matches!(status, ForwardStatus::Failed(_));
    let height = if failed { 55.0 } else { 41.0 };
    let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
    let text = scheme.ui("text", scheme.foreground());
    let muted = scheme.ui("muted", scheme.ansi(8));
    let (dot, color) = match status {
        ForwardStatus::Active { .. } => ("●", scheme.ui("success", Color32::GREEN)),
        ForwardStatus::Starting | ForwardStatus::Stopping => ("◔", text),
        ForwardStatus::Failed(_) => ("○", scheme.ui("danger", Color32::LIGHT_RED)),
        ForwardStatus::Stopped => ("○", text),
    };
    ui.painter().text(
        Pos2::new(row.left() + 20.0, row.center().y),
        egui::Align2::CENTER_CENTER,
        dot,
        FontId::proportional(10.0),
        color,
    );
    let controls = Rect::from_center_size(
        Pos2::new(row.right() - 35.0, row.center().y),
        Vec2::new(54.0, 24.0),
    );
    let left = row.left() + 40.0;
    let width = (controls.left() - 8.0 - left).max(0.0);
    if width > 0.0 {
        let kind = match kind {
            "local" => "Local",
            "dynamic" => "Dynamic",
            "remote" => "Remote",
            other => other,
        };
        let mut title = egui::text::LayoutJob::default();
        title.append(
            kind,
            0.0,
            egui::TextFormat::simple(FontId::proportional(13.0), text),
        );
        title.append(
            session_name,
            5.0,
            egui::TextFormat::simple(FontId::proportional(12.0), scheme.ui("subtle", muted)),
        );
        let body = Rect::from_min_size(
            Pos2::new(left, row.top() + 5.0),
            Vec2::new(width, height - 10.0),
        );
        // The parent has already allocated the full row. Child controls must
        // not move its cursor back up to the bottom of a centered button.
        let mut body_ui = ui.new_child(egui::UiBuilder::new().max_rect(body));
        body_ui.set_clip_rect(ui.clip_rect().intersect(body));
        body_ui.spacing_mut().item_spacing.y = 1.0;
        body_ui
            .add(egui::Label::new(title).truncate())
            .on_hover_text(session_name);
        body_ui
            .add(
                egui::Label::new(
                    egui::RichText::new(endpoint)
                        .monospace()
                        .size(10.0)
                        .color(muted),
                )
                .truncate(),
            )
            .on_hover_text(endpoint);
        if let ForwardStatus::Failed(error) = status {
            body_ui
                .add(
                    egui::Label::new(egui::RichText::new(error).size(10.0).color(color)).truncate(),
                )
                .on_hover_text(error);
        }
    }
    let mut buttons = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(controls)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    buttons.spacing_mut().item_spacing.x = 6.0;
    buttons.spacing_mut().button_padding = Vec2::ZERO;
    draw_sidebar_forward_controls(&mut buttons, status, scheme)
}

fn draw_sidebar_forward_controls(
    ui: &mut egui::Ui,
    status: &ForwardStatus,
    scheme: &Scheme,
) -> (egui::Response, egui::Response) {
    let active = matches!(status, ForwardStatus::Active { .. });
    let pending = matches!(status, ForwardStatus::Starting | ForwardStatus::Stopping);
    let button = |label: &str, color| {
        egui::Button::new(egui::RichText::new(label).size(11.0).color(color))
            .min_size(Vec2::splat(24.0))
            .fill(scheme.ui("surfaceAlt", scheme.background()))
            .stroke(egui::Stroke::new(
                1.0_f32,
                scheme.ui("border", scheme.ansi(8)),
            ))
            .corner_radius(4.0)
    };
    // The row lays out its controls from right to left.
    let starting = matches!(status, ForwardStatus::Starting);
    let stop = ui
        .add_enabled(
            active || starting,
            button(
                "■",
                if active || starting {
                    scheme.ui("danger", Color32::LIGHT_RED)
                } else {
                    scheme.ui("subtle", Color32::GRAY)
                },
            ),
        )
        .on_hover_text(if starting { "Cancel startup" } else { "Stop" });
    let start = ui
        .add_enabled(
            !active && !pending,
            button("▶", scheme.ui("success", Color32::GREEN)),
        )
        .on_hover_text("Start");
    (start, stop)
}

fn forward_field_label(ui: &mut egui::Ui, label: &str, scheme: &Scheme) {
    ui.label(
        egui::RichText::new(label.to_ascii_uppercase())
            .size(11.0)
            .extra_letter_spacing(0.8)
            .color(scheme.ui("muted", scheme.ansi(8))),
    );
}

fn profile_field_label(ui: &mut egui::Ui, label: &str, scheme: &Scheme) {
    let mut format = egui::TextFormat::simple(
        FontId::proportional(11.0),
        scheme.ui("muted", scheme.ansi(8)),
    );
    format.extra_letter_spacing = 0.88;
    let job = egui::text::LayoutJob::single_section(label.to_owned(), format);
    ui.add(egui::Label::new(job));
}

fn session_combo_icon(ui: &egui::Ui, rect: Rect, _: &egui::style::WidgetVisuals, _: bool) {
    let rect = Rect::from_center_size(
        rect.center(),
        Vec2::new(rect.width() * 0.7, rect.height() * 0.45),
    );
    ui.painter().add(egui::Shape::convex_polygon(
        vec![rect.left_top(), rect.right_top(), rect.center_bottom()],
        ui.visuals().weak_text_color(),
        egui::Stroke::NONE,
    ));
}

/// Keep a pending keyboard selection while a session form combo is open.
/// Enter commits it; closing the popup otherwise leaves the value untouched.
fn session_combo_keyboard(
    ui: &egui::Ui,
    salt: &str,
    selected: usize,
    count: usize,
) -> (usize, bool) {
    let button_id = ui.make_persistent_id(egui::Id::new(salt));
    let state_id = button_id.with("keyboard-selection");
    let open = egui::ComboBox::is_open(ui.ctx(), button_id);
    if !open {
        ui.ctx().data_mut(|data| data.remove::<usize>(state_id));
        if !ui.memory(|memory| memory.has_focus(button_id)) {
            return (selected, false);
        }
    }
    let mut pending = ui
        .ctx()
        .data_mut(|data| data.get_temp::<usize>(state_id))
        .unwrap_or(selected)
        .min(count.saturating_sub(1));
    let mut navigated = false;
    let commit = ui.input_mut(|input| {
        if input.consume_key(egui::Modifiers::NONE, Key::ArrowDown) {
            pending = (pending + 1).min(count.saturating_sub(1));
            navigated = true;
        }
        if input.consume_key(egui::Modifiers::NONE, Key::ArrowUp) {
            pending = pending.saturating_sub(1);
            navigated = true;
        }
        if input.consume_key(egui::Modifiers::NONE, Key::Home) {
            pending = 0;
            navigated = true;
        }
        if input.consume_key(egui::Modifiers::NONE, Key::End) {
            pending = count.saturating_sub(1);
            navigated = true;
        }
        open && input.consume_key(egui::Modifiers::NONE, Key::Enter)
    });
    if navigated {
        ui.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
    }
    if !open {
        if navigated {
            ui.memory_mut(|memory| memory.request_focus(button_id));
        }
        if pending != selected {
            ui.ctx().request_repaint();
        }
        return (pending, pending != selected);
    }
    if commit {
        egui::Popup::close_id(ui.ctx(), button_id.with("popup"));
        ui.ctx().data_mut(|data| data.remove::<usize>(state_id));
        ui.ctx().request_repaint();
    } else {
        ui.ctx()
            .data_mut(|data| data.insert_temp(state_id, pending));
    }
    (pending, commit)
}

fn session_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text.to_uppercase())
            .size(11.0)
            .extra_letter_spacing(0.88)
            .color(ui.visuals().weak_text_color()),
    );
    ui.add_space(6.0);
}

fn install_terminal_fonts(
    definitions: &mut egui::FontDefinitions,
    selected: Option<fonts::FontData>,
    system_fallbacks: Vec<(String, fonts::FaceData)>,
) {
    let from_terminal_face = |face: fonts::FaceData| {
        let mut data = egui::FontData::from_owned(face.bytes);
        data.index = face.index;
        data.pixel_line_metrics = face.vertical_metrics;
        data.hinting = true;
        data
    };
    let (regular, bold, italic, bold_italic) = if let Some(data) = selected {
        let regular = from_terminal_face(data.regular);
        definitions.font_data.insert(
            "terminal-system-font".into(),
            std::sync::Arc::new(regular.clone()),
        );
        definitions
            .families
            .get_mut(&egui::FontFamily::Monospace)
            .expect("default terminal font family")
            .insert(0, "terminal-system-font".into());
        (regular, data.bold, data.italic, data.bold_italic)
    } else {
        let name = &definitions.families[&egui::FontFamily::Monospace][0];
        (
            definitions.font_data[name].as_ref().clone(),
            None,
            None,
            None,
        )
    };

    for (index, (_, face)) in system_fallbacks.into_iter().enumerate() {
        let name = format!("terminal-fallback-{index}");
        let font = from_terminal_face(face);
        definitions
            .font_data
            .insert(name.clone(), std::sync::Arc::new(font));
        definitions
            .families
            .get_mut(&egui::FontFamily::Monospace)
            .expect("default terminal font family")
            .push(name);
    }
    install_terminal_symbols(definitions);

    let italic = italic.map(from_terminal_face);
    let bold = terminal_bold_face(&regular, bold.map(from_terminal_face));
    let bold_italic = if let Some(italic) = &italic {
        terminal_bold_face(italic, bold_italic.map(from_terminal_face))
    } else {
        bold.clone()
    };
    for (name, face) in [
        ("terminal-bold", Some(bold)),
        ("terminal-italic", italic),
        ("terminal-bold-italic", Some(bold_italic)),
    ] {
        let mut fallback = definitions.families[&egui::FontFamily::Monospace].clone();
        if let Some(face) = face {
            definitions
                .font_data
                .insert(name.into(), std::sync::Arc::new(face));
            fallback.insert(0, name.into());
        }
        definitions
            .families
            .insert(egui::FontFamily::Name(name.into()), fallback);
    }
}

fn terminal_bold_face(base: &egui::FontData, selected: Option<egui::FontData>) -> egui::FontData {
    use ab_glyph::VariableFont as _;
    let mut face = selected.unwrap_or_else(|| base.clone());
    // A font matcher may return the same variable font file for both weights.
    if ab_glyph::FontRef::try_from_slice_and_index(face.font.as_ref(), face.index).is_ok_and(
        |face| {
            face.variations()
                .iter()
                .any(|axis| axis.tag == *b"wght" && axis.max_value.min(700.0) > axis.default_value)
        },
    ) {
        face.variable_weight = Some(700.0);
    } else {
        let same_face = face.index == base.index && face.font == base.font;
        // Approximate the browser's synthetic bold with a small em-relative
        // adjustment so counters and cell spacing stay clear at terminal sizes.
        face.embolden = if same_face { 0.02 } else { 0.0 };
    }
    face
}

fn install_terminal_symbols(definitions: &mut egui::FontDefinitions) {
    let symbols = egui::FontData::from_static(include_bytes!(
        "../assets/fonts/SymbolsNerdFontMono-Regular.ttf"
    ));
    definitions.font_data.insert(
        "terminal-bundled-symbols".into(),
        std::sync::Arc::new(symbols),
    );
    definitions
        .families
        .entry(egui::FontFamily::Monospace)
        .or_default()
        .push("terminal-bundled-symbols".into());
    let mut powerline_family = vec!["terminal-bundled-symbols".into()];
    powerline_family.extend(
        definitions
            .families
            .get(&egui::FontFamily::Monospace)
            .cloned()
            .unwrap_or_default(),
    );
    definitions.families.insert(
        egui::FontFamily::Name("terminal-powerline".into()),
        powerline_family,
    );
}

fn install_ui_fonts(
    definitions: &mut egui::FontDefinitions,
    ui_font: Option<fonts::FaceData>,
    ui_bold_font: Option<fonts::FaceData>,
    ui_symbols: Option<fonts::FaceData>,
) {
    if let Some(face) = ui_font {
        let mut font = egui::FontData::from_owned(face.bytes);
        font.index = face.index;
        definitions
            .font_data
            .insert("ui-sans".into(), std::sync::Arc::new(font));
        definitions
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "ui-sans".into());
    }
    if let Some(face) = ui_symbols {
        let mut font = egui::FontData::from_owned(face.bytes);
        font.index = face.index;
        definitions
            .font_data
            .insert("ui-symbols".into(), std::sync::Arc::new(font));
        let family = definitions
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default();
        let index = usize::from(family.first().is_some_and(|name| name == "ui-sans"));
        family.insert(index, "ui-symbols".into());
        definitions
            .families
            .get_mut(&egui::FontFamily::Monospace)
            .expect("default terminal font family")
            .push("ui-symbols".into());
    }
    let mut bold_family = definitions.families[&egui::FontFamily::Proportional].clone();
    if let Some(face) = ui_bold_font {
        let mut font = egui::FontData::from_owned(face.bytes);
        font.index = face.index;
        definitions
            .font_data
            .insert("ui-sans-bold".into(), std::sync::Arc::new(font));
        bold_family.retain(|name| name != "ui-sans");
        bold_family.insert(0, "ui-sans-bold".into());
    }
    // The proportional defaults omit glyphs (e.g. ▼) that Hack provides.
    // Keep the UI faces first, then use the terminal's existing symbol fallbacks.
    for name in &definitions.families[&egui::FontFamily::Monospace] {
        if !bold_family.contains(name) {
            bold_family.push(name.clone());
        }
    }
    definitions.families.insert(ui_bold_family(), bold_family);
}

fn ui_bold_family() -> egui::FontFamily {
    egui::FontFamily::Name("ui-bold".into())
}

fn install_ui_bold_fallback(ctx: &egui::Context) {
    let id = egui::Id::new("ui_bold_family_installed");
    if ctx.data(|data| data.get_temp::<bool>(id).unwrap_or(false)) {
        return;
    }
    let mut definitions = egui::FontDefinitions::default();
    install_ui_fonts(&mut definitions, None, None, None);
    install_terminal_symbols(&mut definitions);
    ctx.set_fonts(definitions);
    ctx.data_mut(|data| data.insert_temp(id, true));
}

trait UiBoldText {
    fn ui_bold(self, ui: &egui::Ui) -> Self;
}

impl UiBoldText for egui::RichText {
    fn ui_bold(self, ui: &egui::Ui) -> Self {
        let family = ui_bold_family();
        if ui.fonts(|fonts| fonts.definitions().families.contains_key(&family)) {
            self.family(family).strong()
        } else {
            self.strong()
        }
    }
}

fn form_help(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .size(12.0)
            .color(ui.visuals().weak_text_color()),
    );
}

fn form_divider(ui: &mut egui::Ui, scheme: &Scheme) {
    ui.add_space(18.0);
    let (rect, _) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().rect_filled(
        rect,
        0.0,
        scheme.ui("borderMuted", Color32::from_white_alpha(26)),
    );
    ui.add_space(18.0);
}

fn scrollback_step(value: usize, up: bool) -> usize {
    const MIN: usize = 1_000;
    const STEP: usize = 1_000;
    const MAX: usize = u32::MAX as usize;
    if up {
        if value < MIN {
            MIN
        } else {
            MIN.saturating_add((value.saturating_sub(MIN) / STEP + 1).saturating_mul(STEP))
                .min(MAX)
        }
    } else if value <= MIN {
        MIN
    } else {
        MIN + ((value.min(MAX) - MIN - 1) / STEP) * STEP
    }
}

fn form_text_edit(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut String,
    hint: &str,
    password: bool,
) -> egui::Response {
    let field_size = Vec2::new(ui.available_width(), 32.0);
    let field_id = ui.make_persistent_id(("session_field", label));
    let tab_focus = ui
        .ctx()
        .data_mut(|data| data.get_temp::<SessionTabFocus>(session_tab_focus_id()));
    if tab_focus.is_some_and(|pending| pending.origin != Some(field_id))
        && ui.memory(|memory| memory.has_focus(field_id))
    {
        let mut state = egui::TextEdit::load_state(ui.ctx(), field_id).unwrap_or_default();
        let start = egui::text::CCursor::new(0);
        let end = egui::text::CCursor::new(value.chars().count());
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(start, end)));
        state.store(ui.ctx(), field_id);
        ui.ctx()
            .data_mut(|data| data.remove::<SessionTabFocus>(session_tab_focus_id()));
    }
    let field_rect = Rect::from_min_size(ui.next_widget_position(), field_size);
    let highlighted =
        ui.rect_contains_pointer(field_rect) || ui.memory(|memory| memory.has_focus(field_id));
    let background = if highlighted {
        ui.visuals().widgets.hovered.bg_fill
    } else {
        ui.visuals().extreme_bg_color
    };
    ui.add_sized(
        field_size,
        centered_singleline_input(value)
            .id(field_id)
            .background_color(background)
            .margin(egui::Margin::symmetric(10, 6))
            .hint_text(egui::RichText::new(hint).color(ui.visuals().weak_text_color()))
            .password(password),
    )
}

fn field_font() -> FontId {
    FontId::monospace(13.0)
}

fn form_combo(salt: impl std::hash::Hash, selected: impl Into<String>) -> egui::ComboBox {
    fn dropdown_style(style: &mut egui::Style) {
        popup_style(style);
        for role in [egui::TextStyle::Body, egui::TextStyle::Button] {
            style.text_styles.insert(role, field_font());
        }
    }
    egui::ComboBox::from_id_salt(salt)
        .selected_text(egui::RichText::new(selected).font(field_font()))
        .popup_style(dropdown_style.into())
}

fn centered_singleline_input(value: &mut String) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(value)
        .font(field_font())
        .vertical_align(egui::Align::Center)
}

fn session_field(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut String,
    hint: &str,
    password: bool,
) -> bool {
    session_label(ui, label);
    let response = form_text_edit(ui, label, value, hint, password);
    ui.add_space(13.0);
    response.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter))
}

fn sftp_entry_icon(entry: &xxterm::sftp::FileEntry) -> &'static str {
    if entry.is_symlink {
        return "🔗";
    }
    if entry.is_dir {
        return "📁";
    }
    let name = entry.name.to_lowercase();
    let extension = name
        .rsplit_once('.')
        .filter(|(base, ext)| !base.is_empty() && !ext.is_empty())
        .map_or("", |(_, ext)| ext);
    match extension {
        "7z" | "bz2" | "gz" | "rar" | "tar" | "tgz" | "txz" | "xz" | "zip" | "zst" => "📦",
        "c" | "cc" | "clj" | "cljs" | "cpp" | "cs" | "css" | "dart" | "ex" | "exs" | "fs"
        | "go" | "h" | "hpp" | "html" | "java" | "js" | "jsx" | "kt" | "kts" | "lua" | "m"
        | "mm" | "php" | "pl" | "py" | "rb" | "rs" | "scala" | "scss" | "sh" | "sql" | "svelte"
        | "swift" | "ts" | "tsx" | "vue" | "zig" => "</>",
        "cfg" | "conf" | "env" | "ini" | "json" | "lock" | "toml" | "yaml" | "yml" | "xml" => "⚙️",
        "csv" | "jsonl" | "ndjson" | "parquet" | "tsv" | "xls" | "xlsx" => "📊",
        "db" | "sqlite" | "sqlite3" => "🗄️",
        "pdf" => "📕",
        "doc" | "docx" | "odt" | "pages" | "ppt" | "pptx" => "📃",
        "avif" | "bmp" | "gif" | "heic" | "ico" | "jpg" | "jpeg" | "png" | "svg" | "tif"
        | "tiff" | "webp" => "🖼️",
        "avi" | "m4v" | "mkv" | "mov" | "mp4" | "mpeg" | "mpg" | "webm" | "wmv" => "🎞️",
        "aac" | "flac" | "m4a" | "mid" | "midi" | "mp3" | "ogg" | "opus" | "wav" => "🎵",
        "asc" | "cer" | "crt" | "key" | "pem" | "pub" => "🔑",
        "log" | "md" | "rst" | "text" | "txt" => "📝",
        _ if matches!(
            name.as_str(),
            "dockerfile" | "makefile" | "rakefile" | "gemfile" | "justfile"
        ) =>
        {
            "</>"
        }
        _ => "📄",
    }
}

fn sftp_entry_icon_color(
    entry: &xxterm::sftp::FileEntry,
    scheme: &xxterm::settings::Scheme,
) -> Color32 {
    if entry.is_symlink {
        return Color32::from_rgb(75, 170, 210);
    }
    if entry.is_dir {
        return Color32::from_rgb(230, 185, 75);
    }
    let name = entry.name.to_lowercase();
    let extension = name
        .rsplit_once('.')
        .filter(|(base, ext)| !base.is_empty() && !ext.is_empty())
        .map_or("", |(_, ext)| ext);
    match extension {
        "7z" | "bz2" | "gz" | "rar" | "tar" | "tgz" | "txz" | "xz" | "zip" | "zst" => {
            Color32::from_rgb(196, 139, 82)
        }
        "cfg" | "conf" | "env" | "ini" | "json" | "lock" | "toml" | "yaml" | "yml" | "xml" => {
            Color32::from_rgb(130, 175, 135)
        }
        "csv" | "jsonl" | "ndjson" | "parquet" | "tsv" | "xls" | "xlsx" => {
            Color32::from_rgb(95, 185, 130)
        }
        "pdf" | "doc" | "docx" | "odt" | "pages" | "ppt" | "pptx" => {
            Color32::from_rgb(220, 115, 115)
        }
        "avif" | "bmp" | "gif" | "heic" | "ico" | "jpg" | "jpeg" | "png" | "svg" | "tif"
        | "tiff" | "webp" => Color32::from_rgb(205, 130, 185),
        "avi" | "m4v" | "mkv" | "mov" | "mp4" | "mpeg" | "mpg" | "webm" | "wmv" | "aac"
        | "flac" | "m4a" | "mid" | "midi" | "mp3" | "ogg" | "opus" | "wav" => {
            Color32::from_rgb(95, 165, 210)
        }
        "asc" | "cer" | "crt" | "key" | "pem" | "pub" => Color32::from_rgb(220, 190, 90),
        _ => scheme.ui("text", Color32::LIGHT_GRAY),
    }
}

fn format_sftp_size(value: Option<u64>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if value < 1024 {
        return format!("{value}\u{a0}B");
    }
    let (divisor, suffix) = if value < 1024 * 1024 {
        (1024.0, "KB")
    } else if value < 1024 * 1024 * 1024 {
        (1_048_576.0, "MB")
    } else {
        (1_073_741_824.0, "GB")
    };
    format!("{:.1}\u{a0}{suffix}", value as f64 / divisor)
}

fn format_sftp_modified(value: u64) -> Option<String> {
    let timestamp = i64::try_from(value).ok()?;
    let local: chrono::DateTime<chrono::Local> =
        chrono::DateTime::from_timestamp(timestamp, 0)?.into();
    #[cfg(windows)]
    if let Some(formatted) = format_windows_date(local) {
        return Some(formatted);
    }
    Some(local.format("%-d/%-m/%Y, %H:%M").to_string())
}

#[cfg(windows)]
fn format_windows_date(local: chrono::DateTime<chrono::Local>) -> Option<String> {
    use chrono::{Datelike, Timelike};
    use windows_sys::Win32::{
        Foundation::SYSTEMTIME,
        Globalization::{GetDateFormatEx, GetTimeFormatEx, DATE_SHORTDATE},
    };
    let datetime = SYSTEMTIME {
        wYear: local.year().try_into().ok()?,
        wMonth: local.month() as u16,
        wDayOfWeek: local.weekday().num_days_from_sunday() as u16,
        wDay: local.day() as u16,
        wHour: local.hour() as u16,
        wMinute: local.minute() as u16,
        wSecond: local.second() as u16,
        wMilliseconds: 0,
    };
    let mut date = [0u16; 128];
    let mut time = [0u16; 128];
    let time_pattern: Vec<u16> = "HH:mm\0".encode_utf16().collect();
    // Null locale name selects the current user's locale. The buffers are
    // fixed-size and Windows returns a count including the terminating NUL.
    let (date_len, time_len) = unsafe {
        (
            GetDateFormatEx(
                std::ptr::null(),
                DATE_SHORTDATE,
                &datetime,
                std::ptr::null(),
                date.as_mut_ptr(),
                date.len() as i32,
                std::ptr::null(),
            ),
            GetTimeFormatEx(
                std::ptr::null(),
                0,
                &datetime,
                time_pattern.as_ptr(),
                time.as_mut_ptr(),
                time.len() as i32,
            ),
        )
    };
    if date_len <= 0 || time_len <= 0 {
        return None;
    }
    Some(format!(
        "{}, {}",
        String::from_utf16_lossy(&date[..date_len as usize - 1]),
        String::from_utf16_lossy(&time[..time_len as usize - 1])
    ))
}

const SFTP_ENTRY_HEIGHT: f32 = 44.0;

fn allocate_sftp_entry(ui: &mut egui::Ui, listing_id: egui::Id) -> (egui::Response, bool) {
    let row = ui.allocate_response(
        Vec2::new(ui.available_width(), SFTP_ENTRY_HEIGHT),
        Sense::click(),
    );
    let pressed = row_primary_pressed(&row);
    // egui gives the row focus on release. Keep keyboard navigation on the
    // listing throughout the gesture without reapplying Ctrl/Shift selection.
    if pressed || row.clicked_by(egui::PointerButton::Primary) {
        ui.memory_mut(|memory| memory.request_focus(listing_id));
    }
    (row, pressed)
}

fn paint_sftp_entry(
    ui: &egui::Ui,
    rect: Rect,
    entry: &xxterm::sftp::FileEntry,
    selected: bool,
    scheme: &Scheme,
) {
    let painter = ui.painter();
    if selected {
        painter.rect_filled(
            rect,
            0.0,
            scheme.ui("selection", Color32::from_white_alpha(35)),
        );
    }
    let text_color = scheme.ui("text", Color32::LIGHT_GRAY);
    let muted = scheme.ui("muted", Color32::GRAY);
    let icon = sftp_entry_icon(entry);
    let icon_center = Pos2::new(rect.left() + 20.0, rect.center().y);
    if let Some(texture) = sftp_icons::texture(ui.ctx(), icon) {
        painter.image(
            texture.id(),
            Rect::from_center_size(icon_center, Vec2::splat(15.0)),
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
    } else if icon == "📦" {
        let left = icon_center.x - 7.0;
        let top = icon_center.y - 6.0;
        let middle = icon_center.y - 2.0;
        let bottom = icon_center.y + 6.0;
        let right = icon_center.x + 7.0;
        let outline = egui::Stroke::new(0.8_f32, Color32::from_rgb(119, 83, 52));
        painter.add(egui::Shape::convex_polygon(
            vec![
                Pos2::new(left, middle),
                Pos2::new(right, middle),
                Pos2::new(right, bottom),
                Pos2::new(left, bottom),
            ],
            Color32::from_rgb(196, 139, 82),
            outline,
        ));
        painter.add(egui::Shape::convex_polygon(
            vec![
                Pos2::new(left, middle),
                Pos2::new(left + 3.0, top),
                Pos2::new(icon_center.x, top + 2.0),
                Pos2::new(icon_center.x, middle),
            ],
            Color32::from_rgb(221, 171, 111),
            outline,
        ));
        painter.add(egui::Shape::convex_polygon(
            vec![
                Pos2::new(icon_center.x, middle),
                Pos2::new(icon_center.x, top + 2.0),
                Pos2::new(right - 3.0, top),
                Pos2::new(right, middle),
            ],
            Color32::from_rgb(185, 127, 72),
            outline,
        ));
        painter.line_segment(
            [icon_center, Pos2::new(icon_center.x, bottom - 1.0)],
            egui::Stroke::new(0.8_f32, Color32::from_rgb(119, 83, 52)),
        );
    } else if matches!(icon, "📄" | "📝" | "📃") {
        let left = icon_center.x - 6.0;
        let top = icon_center.y - 8.0;
        let right = icon_center.x + 6.0;
        let bottom = icon_center.y + 8.0;
        let corner = 4.0;
        painter.add(egui::Shape::convex_polygon(
            vec![
                Pos2::new(left, top),
                Pos2::new(right - corner, top),
                Pos2::new(right, top + corner),
                Pos2::new(right, bottom),
                Pos2::new(left, bottom),
            ],
            Color32::from_rgb(246, 245, 237),
            egui::Stroke::new(1.0_f32, Color32::from_rgb(157, 164, 170)),
        ));
        painter.add(egui::Shape::convex_polygon(
            vec![
                Pos2::new(right - corner, top),
                Pos2::new(right - corner, top + corner),
                Pos2::new(right, top + corner),
            ],
            Color32::from_rgb(213, 224, 232),
            egui::Stroke::NONE,
        ));
        for line_y in [top + 7.0, top + 10.0, top + 13.0] {
            painter.line_segment(
                [
                    Pos2::new(left + 2.0, line_y),
                    Pos2::new(right - 2.0, line_y),
                ],
                egui::Stroke::new(0.8_f32, Color32::from_rgb(132, 165, 193)),
            );
        }
        if icon == "📝" {
            let pencil = [
                Pos2::new(left + 1.0, bottom - 1.0),
                Pos2::new(left + 4.0, bottom - 2.0),
                Pos2::new(right - 1.0, top + 7.0),
                Pos2::new(right - 3.0, top + 6.0),
            ];
            painter.add(egui::Shape::convex_polygon(
                pencil.to_vec(),
                Color32::from_rgb(234, 190, 75),
                egui::Stroke::new(0.6_f32, Color32::from_rgb(119, 91, 44)),
            ));
            painter.line_segment(
                [pencil[0], Pos2::new(left + 2.0, bottom - 3.0)],
                egui::Stroke::new(0.7_f32, Color32::from_rgb(72, 72, 72)),
            );
        }
    } else {
        painter.text(
            icon_center,
            egui::Align2::CENTER_CENTER,
            icon,
            FontId::proportional(15.0),
            sftp_entry_icon_color(entry, scheme),
        );
    }
    let size = if entry.is_dir {
        String::new()
    } else {
        format_sftp_size(entry.size)
    };
    let size_width = painter
        .layout_no_wrap(size.clone(), FontId::monospace(11.0), muted)
        .size()
        .x;
    let text_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 40.0, rect.top()),
        Pos2::new(
            (rect.right() - 16.0 - size_width).max(rect.left() + 40.0),
            rect.bottom(),
        ),
    );
    let clipped = painter.with_clip_rect(text_rect);
    let mut name_layout = egui::text::LayoutJob::simple(
        entry.name.clone(),
        FontId::proportional(13.0),
        text_color,
        text_rect.width(),
    );
    name_layout.wrap.max_rows = 1;
    name_layout.wrap.break_anywhere = true;
    let name = ui.fonts_mut(|fonts| fonts.layout_job(name_layout));
    let modified = entry
        .modified
        .and_then(format_sftp_modified)
        .map(|text| painter.layout_no_wrap(text, FontId::monospace(10.0), muted));
    let line_gap = 2.0;
    let name_height = name.size().y;
    let text_height = name_height
        + modified
            .as_ref()
            .map_or(0.0, |galley| line_gap + galley.size().y);
    let name_top = rect.center().y - text_height / 2.0;
    clipped.galley(Pos2::new(text_rect.left(), name_top), name, text_color);
    if let Some(modified) = modified {
        let modified_top = name_top + name_height + line_gap;
        clipped.galley(Pos2::new(text_rect.left(), modified_top), modified, muted);
    }
    painter.text(
        Pos2::new(rect.right() - 8.0, rect.center().y),
        egui::Align2::RIGHT_CENTER,
        size,
        FontId::monospace(11.0),
        muted,
    );
    painter.hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        egui::Stroke::new(
            1.0_f32,
            scheme.ui("borderMuted", Color32::from_white_alpha(26)),
        ),
    );
}

fn format_sftp_speed(value: u64) -> String {
    if value < 1000 {
        return format!("{value}\u{a0}B/s");
    }
    let (divisor, suffix) = if value < 1_000_000 {
        (1000.0, "KB/s")
    } else if value < 1_000_000_000 {
        (1_000_000.0, "MB/s")
    } else {
        (1_000_000_000.0, "GB/s")
    };
    format!("{:.1}\u{a0}{suffix}", value as f64 / divisor)
}

fn draw_sftp_progress(
    ui: &mut egui::Ui,
    operation: &browser::TransferProgress,
    scheme: &Scheme,
    browser: &mut Browser,
) {
    let Some(value) = operation.value else {
        return;
    };
    let completed = operation.state == browser::ProgressState::Completed;
    let fraction = if completed {
        Some(1.0)
    } else {
        value
            .total
            .filter(|&total| total > 0)
            .map(|total| (value.transferred as f64 / total as f64).min(0.99) as f32)
    };
    let mut title = match operation.kind {
        browser::ProgressKind::Upload => format!("Upload {}", operation.label),
        browser::ProgressKind::Download => format!("Download {}", operation.label),
        browser::ProgressKind::Delete => "Deleting...".to_owned(),
        browser::ProgressKind::Other => return,
    };
    if operation.state == browser::ProgressState::Cancelling {
        title = format!("Cancelling {}", operation.label);
    } else if operation.state == browser::ProgressState::Failed {
        let action = match operation.kind {
            browser::ProgressKind::Upload => "Upload",
            browser::ProgressKind::Download => "Download",
            _ => "Delete",
        };
        title = format!("{action} failed · {}", operation.label);
    } else if operation.state == browser::ProgressState::Completed
        && operation.kind != browser::ProgressKind::Delete
    {
        title = operation.label.clone();
    } else if operation.state == browser::ProgressState::Cancelled {
        title = match operation.kind {
            browser::ProgressKind::Upload => "Upload cancelled",
            browser::ProgressKind::Download => "Download cancelled",
            _ => "Delete cancelled",
        }
        .into();
    } else if operation.kind == browser::ProgressKind::Delete {
        title = match operation.state {
            browser::ProgressState::Completed => "Deleted",
            browser::ProgressState::Failed => "Delete failed",
            _ => "Deleting...",
        }
        .into();
    }
    let mut status = if operation.kind == browser::ProgressKind::Delete {
        value
            .total
            .map(|total| format!("{}/{total}", value.transferred))
            .unwrap_or_default()
    } else if completed {
        String::new()
    } else if let Some(total) = value.total.filter(|&total| total > 0) {
        let percent = (u128::from(value.transferred) * 100 / u128::from(total)).min(99);
        format!(
            "{percent}% · {} / {}",
            format_sftp_size(Some(value.transferred)),
            format_sftp_size(Some(total))
        )
    } else if value.transferred > 0 {
        format_sftp_size(Some(value.transferred))
    } else {
        String::new()
    };
    if operation.state == browser::ProgressState::Cancelled {
        status.clear();
    }
    if let Some(speed) = operation
        .bytes_per_second
        .filter(|_| operation.state == browser::ProgressState::Running)
    {
        if !status.is_empty() {
            status.push_str("\u{a0}•\u{a0}");
        }
        status.push_str(&format_sftp_speed(speed));
    }
    let failed = operation.state == browser::ProgressState::Failed;
    let color = if failed {
        scheme.ui("danger", Color32::LIGHT_RED)
    } else {
        scheme.ui("text", Color32::LIGHT_GRAY)
    };
    ui.horizontal(|ui| {
        let status_width = ui.fonts_mut(|fonts| {
            fonts
                .layout_no_wrap(status.clone(), FontId::proportional(11.0), Color32::WHITE)
                .size()
                .x
        });
        ui.add_sized(
            [
                (ui.available_width() - status_width - 8.0).max(ui.available_width() * 0.32),
                14.0,
            ],
            egui::Label::new(egui::RichText::new(title).size(11.0).color(color)).truncate(),
        );
        ui.add(egui::Label::new(egui::RichText::new(status).size(11.0).color(color)).truncate());
    });
    ui.horizontal(|ui| {
        let running = operation.state == browser::ProgressState::Running;
        let width = (ui.available_width() - if running || failed { 24.0 } else { 0.0 }).max(0.0);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 4.0), Sense::hover());
        ui.painter()
            .rect_filled(rect, 2.0, scheme.ui("progressTrack", Color32::DARK_GRAY));
        let (start, end) = if let Some(fraction) = fraction {
            (0.0, fraction)
        } else if !running {
            (
                0.0,
                if operation.state == browser::ProgressState::Completed {
                    1.0
                } else {
                    0.0
                },
            )
        } else {
            let phase = ui.input(|input| input.time as f32 * 0.55).fract();
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(50));
            let start = (phase * 1.38 - 0.38).max(0.0);
            (start, (phase * 1.38).min(1.0))
        };
        let fill = Rect::from_min_max(
            Pos2::new(rect.left() + rect.width() * start, rect.top()),
            Pos2::new(rect.left() + rect.width() * end, rect.bottom()),
        );
        ui.painter().rect_filled(
            fill,
            2.0,
            if failed {
                scheme.ui("danger", Color32::LIGHT_RED)
            } else {
                scheme.ui("accent", Color32::LIGHT_BLUE)
            },
        );
        if running
            && ui
                .add(egui::Button::new(egui::RichText::new("x").size(11.0)).frame(false))
                .on_hover_text(if operation.kind == browser::ProgressKind::Delete {
                    "Cancel delete queue"
                } else {
                    "Cancel transfer queue"
                })
                .clicked()
        {
            browser.cancel_job(operation.id);
        } else if failed
            && ui
                .small_button("×")
                .on_hover_text("Dismiss error")
                .clicked()
        {
            browser.dismiss(operation.id);
            ui.ctx().request_repaint();
        }
    });
    if let Some(error) = &operation.error {
        ui.add(egui::Label::new(egui::RichText::new(error).size(11.0).color(color)).truncate())
            .on_hover_text(error);
    }
}

fn sftp_selection_shortcut(event: &egui::Event) -> Option<bool> {
    let egui::Event::Key {
        key,
        pressed: true,
        repeat: false,
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    if modifiers.alt {
        return None;
    }
    match key {
        Key::A if !modifiers.shift && (modifiers.ctrl || modifiers.command) => Some(true),
        Key::Escape if !modifiers.ctrl && !modifiers.command => Some(false),
        _ => None,
    }
}

fn sftp_arrow_target(count: usize, current: Option<usize>, down: bool) -> Option<usize> {
    let last = count.checked_sub(1)?;
    Some(match (current, down) {
        (Some(index), true) => (index + 1).min(last),
        (Some(index), false) => index.saturating_sub(1),
        (None, true) => 0,
        (None, false) => last,
    })
}

fn draw_file_browser(
    ui: &mut egui::Ui,
    browser: &mut Browser,
    store: Option<&SessionStore>,
    scheme: &Scheme,
) -> Option<bool> {
    let mut action = None;
    let mut hidden_changed = None;
    let toolbar_button = |label: &str| {
        egui::Button::new(
            egui::RichText::new(label)
                .size(12.0)
                .color(scheme.ui("text", Color32::LIGHT_GRAY)),
        )
        .fill(scheme.ui("input", Color32::DARK_GRAY))
        .stroke(egui::Stroke::new(
            1.0_f32,
            scheme.ui("inputBorder", Color32::GRAY),
        ))
        .corner_radius(4.0)
    };
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("SFTP")
                .size(11.0)
                .extra_letter_spacing(1.0),
        );
        if browser.is_listing() {
            ui.add(
                egui::Spinner::new()
                    .size(14.0)
                    .color(scheme.ui("accent", scheme.ansi(12))),
            );
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(4.0);
            if ui
                .add_sized([26.0, 26.0], toolbar_button("↻"))
                .on_hover_text("Refresh")
                .clicked()
            {
                action = Some(BrowserAction::List(browser.refresh_path()));
            }
            if ui
                .add_sized([26.0, 26.0], toolbar_button("⬆"))
                .on_hover_text("Upload files")
                .clicked()
            {
                action = Some(BrowserAction::PickUpload {
                    remote_dir: browser.path.clone(),
                });
            }
        });
    });
    ui.add_space(4.0);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            if ui
                .add_sized([26.0, 26.0], toolbar_button("↰"))
                .on_hover_text("Parent directory")
                .clicked()
            {
                action = Some(BrowserAction::List(browser::parent_path(&browser.path)));
            }
            let input_width = (ui.available_width() - 36.0).max(0.0);
            let response = ui.add_sized(
                [input_width, 26.0],
                centered_singleline_input(&mut browser.path_input).desired_width(input_width),
            );
            if response.lost_focus() {
                let submit_path = ui.input(|input| input.key_pressed(Key::Enter))
                    && !browser.path_input.trim().is_empty();
                if submit_path {
                    // Typed paths follow the reference's separator normalization.
                    action = Some(BrowserAction::List(
                        browser.path_input.trim().replace('\\', "/"),
                    ));
                    // The reference keeps the path field focused after Enter,
                    // leaving the caret at the end of long paths.
                    response.request_focus();
                }
                browser.path_input = browser.path.clone();
            } else if response.has_focus() && ui.input(|input| input.key_pressed(Key::Escape)) {
                browser.path_input = browser.path.clone();
            }
            if ui
                .add_sized([26.0, 26.0], toolbar_button("+"))
                .on_hover_text("New folder")
                .clicked()
            {
                browser.dialog = Some(BrowserDialog::NewFolder(String::new()));
            }
        });
    });
    if let Some(error) = browser.error.clone() {
        if !browser
            .displayed_operations()
            .any(|op| op.error.as_ref() == Some(&error))
        {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .small_button("×")
                    .on_hover_text("Dismiss error")
                    .clicked()
                {
                    browser.error = None;
                }
                ui.colored_label(scheme.ui("danger", Color32::LIGHT_RED), error);
            });
        }
    }
    let progress: Vec<_> = browser
        .displayed_operations()
        .filter(|operation| {
            operation.kind != browser::ProgressKind::Other && operation.value.is_some()
        })
        .cloned()
        .collect();
    ui.separator();
    let progress_height = if progress.is_empty() {
        0.0
    } else {
        let errors = progress.iter().filter(|op| op.error.is_some()).count();
        (10.0 + progress.len() as f32 * 42.0 + errors as f32 * 20.0)
            .min(ui.available_height() * 0.5)
    };
    let listing_height = (ui.available_height() - progress_height).max(0.0);
    let listing_id = egui::Id::new(("sftp-listing", browser.id()));
    let mut listing_rect = ui.available_rect_before_wrap();
    listing_rect.max.y = listing_rect.min.y + listing_height;
    let listing_response = ui.interact(listing_rect, listing_id, Sense::click());
    // Enter also generates a synthetic click on the focused listing.
    if listing_response.clicked_by(egui::PointerButton::Primary) {
        browser.selected.clear();
        browser.selection_anchor = None;
        browser.reset_typeahead();
        ui.memory_mut(|memory| memory.request_focus(listing_id));
    }
    if listing_response.secondary_clicked() {
        browser.selected.clear();
        browser.selection_anchor = None;
        browser.reset_typeahead();
        ui.memory_mut(|memory| memory.request_focus(listing_id));
    }
    context_menu(&listing_response, scheme).show(|ui| {
        if ui
            .button(if browser.show_hidden() {
                "Hide Hidden Files"
            } else {
                "Show Hidden Files"
            })
            .clicked()
        {
            let show = !browser.show_hidden();
            browser.set_show_hidden(show);
            hidden_changed = Some(show);
            ui.close();
        }
    });
    let focused = ui.memory(|memory| memory.has_focus(listing_id));
    browser.set_listing_focus(focused);
    let entry_count = browser.visible_count();
    let mut scroll_target = None;
    if ui.is_enabled() && focused && browser.dialog.is_none() && !egui::Popup::is_any_open(ui.ctx())
    {
        ui.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                listing_id,
                egui::EventFilter {
                    escape: true,
                    vertical_arrows: true,
                    ..Default::default()
                },
            );
        });
        if let Some(select_all) =
            ui.input(|input| input.events.iter().rev().find_map(sftp_selection_shortcut))
        {
            browser.reset_typeahead();
            browser.selected.clear();
            browser.selection_anchor = None;
            if select_all {
                browser.selected = (0..entry_count)
                    .map(|row| browser.visible_entry(row).path.clone())
                    .collect();
                browser.selection_anchor = entry_count
                    .checked_sub(1)
                    .map(|row| browser.visible_entry(row).path.clone());
            }
        }
        let modifiers = ui.input(|input| input.modifiers);
        if !modifiers.ctrl && !modifiers.alt && !modifiers.command {
            for event in ui.input(|input| input.events.clone()) {
                if matches!(
                    event,
                    egui::Event::Key {
                        key: Key::Enter,
                        pressed: true,
                        repeat: false,
                        ..
                    }
                ) && browser.selected.len() == 1
                {
                    if let Some(entry) = browser.selected_entries().into_iter().find(|e| e.is_dir) {
                        browser.reset_typeahead();
                        action = Some(BrowserAction::List(entry.path));
                    }
                }
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    repeat,
                    modifiers: egui::Modifiers::NONE,
                    ..
                } = event
                {
                    match key {
                        Key::ArrowUp | Key::ArrowDown => {
                            // Cancel directional focus movement even on the first frame after a click.
                            ui.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
                            browser.reset_typeahead();
                            let current = browser
                                .selection_anchor
                                .as_deref()
                                .filter(|_| !browser.selected.is_empty())
                                .and_then(|path| browser.visible_position(path));
                            if let Some(index) =
                                sftp_arrow_target(entry_count, current, key == Key::ArrowDown)
                            {
                                let path = browser.visible_entry(index).path.clone();
                                browser.selected.clear();
                                browser.selected.insert(path.clone());
                                browser.selection_anchor = Some(path);
                                scroll_target = Some(index);
                            }
                        }
                        Key::Backspace if !repeat => {
                            browser.reset_typeahead();
                            let parent = browser::parent_path(&browser.path);
                            if parent != browser.path {
                                action = Some(BrowserAction::List(parent));
                            }
                        }
                        _ => {}
                    }
                }
                if let egui::Event::Text(text) = event {
                    let mut chars = text.chars();
                    if let (Some(ch), None) = (chars.next(), chars.next()) {
                        if let Some(path) = browser.select_by_typing(ch, std::time::Instant::now())
                        {
                            scroll_target = browser.visible_position(&path);
                        }
                    }
                }
            }
        }
    }
    let mut row_hidden_change = None;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical()
            .id_salt(("sftp_entries", browser.id(), &browser.path))
            .max_height(listing_height)
            .min_scrolled_height(listing_height)
            .auto_shrink([false, false])
            .show_rows(ui, SFTP_ENTRY_HEIGHT, entry_count.max(1), |ui, visible| {
                if let Some(index) = scroll_target {
                    let y = ui.max_rect().top()
                        + (index as f32 - visible.start as f32) * SFTP_ENTRY_HEIGHT;
                    ui.scroll_to_rect(
                        Rect::from_min_size(
                            Pos2::new(ui.max_rect().left(), y),
                            Vec2::new(1.0, SFTP_ENTRY_HEIGHT),
                        ),
                        None,
                    );
                }
                if entry_count == 0 && !browser.is_listing() && browser.error.is_none() {
                    ui.add_space(16.0);
                    ui.vertical_centered(|ui| {
                        let count = browser.entries().len();
                        if count == 0 {
                            ui.label(
                                egui::RichText::new("This folder is empty.")
                                    .size(12.0)
                                    .color(scheme.ui("empty", Color32::GRAY)),
                            );
                        } else if ui.button(format!("Show hidden items ({count})")).clicked() {
                            row_hidden_change = Some(true);
                        }
                    });
                }
                for index in visible.take_while(|i| *i < entry_count) {
                    let entry = browser.visible_entry(index).clone();
                    let (response, pressed) = allocate_sftp_entry(ui, listing_id);
                    let response = response.on_hover_text(&entry.name);
                    if pressed {
                        ui.ctx().request_repaint();
                        browser.reset_typeahead();
                        let modifiers = ui.input(|input| input.modifiers);
                        if modifiers.shift {
                            if let Some(anchor) = browser
                                .selection_anchor
                                .as_ref()
                                .and_then(|path| browser.visible_position(path))
                            {
                                if !modifiers.ctrl && !modifiers.command {
                                    browser.selected.clear();
                                }
                                for row in anchor.min(index)..=anchor.max(index) {
                                    browser
                                        .selected
                                        .insert(browser.visible_entry(row).path.clone());
                                }
                            } else {
                                browser.selected.insert(entry.path.clone());
                                browser.selection_anchor = Some(entry.path.clone());
                            }
                        } else if modifiers.ctrl || modifiers.command {
                            if !browser.selected.remove(&entry.path) {
                                browser.selected.insert(entry.path.clone());
                            }
                            browser.selection_anchor = Some(entry.path.clone());
                        } else {
                            browser.selected.clear();
                            browser.selected.insert(entry.path.clone());
                            browser.selection_anchor = Some(entry.path.clone());
                        }
                    }
                    if response.double_clicked() {
                        action = Some(if entry.is_dir {
                            BrowserAction::List(entry.path.clone())
                        } else {
                            BrowserAction::Open {
                                entry: entry.clone(),
                                editor: None,
                                watch: false,
                            }
                        });
                    }
                    if response.secondary_clicked() && !browser.selected.contains(&entry.path) {
                        browser.selected.clear();
                        browser.selected.insert(entry.path.clone());
                        browser.selection_anchor = Some(entry.path.clone());
                    }
                    if response.secondary_clicked() {
                        browser.reset_typeahead();
                        ui.memory_mut(|memory| memory.request_focus(listing_id));
                    }
                    paint_sftp_entry(
                        ui,
                        response.rect,
                        &entry,
                        browser.selected.contains(&entry.path),
                        scheme,
                    );
                    context_menu(&response, scheme).show(|ui| {
                        if ui
                            .button(if browser.show_hidden() {
                                "Hide Hidden Files"
                            } else {
                                "Show Hidden Files"
                            })
                            .clicked()
                        {
                            row_hidden_change = Some(!browser.show_hidden());
                            ui.close();
                            return;
                        }
                        if browser.selected.len() == 1
                            && ui
                                .button(if entry.is_dir { "Open Folder" } else { "Open" })
                                .clicked()
                        {
                            action = Some(if entry.is_dir {
                                BrowserAction::List(entry.path.clone())
                            } else {
                                BrowserAction::Open {
                                    entry: entry.clone(),
                                    editor: None,
                                    watch: false,
                                }
                            });
                            ui.close();
                        }
                        if browser.selected.len() == 1
                            && !entry.is_dir
                            && ui.button("Edit").clicked()
                        {
                            let editor = store.and_then(|store| {
                                store.get_setting("code_editor_command").ok().flatten()
                            });
                            action = Some(BrowserAction::Open {
                                entry: entry.clone(),
                                editor,
                                watch: true,
                            });
                            ui.close();
                        }
                        if ui.button("Download").clicked() {
                            action = Some(BrowserAction::PickDownload {
                                entries: browser.selected_entries(),
                            });
                            ui.close();
                        }
                        if browser.selected.len() == 1 && ui.button("Rename").clicked() {
                            browser.dialog = Some(BrowserDialog::Rename {
                                from: entry.path.clone(),
                                name: entry.name.clone(),
                            });
                            ui.close();
                        }
                        if delete_menu_item(ui, scheme).clicked() {
                            browser.dialog = Some(BrowserDialog::Delete(
                                browser.selected.iter().cloned().collect(),
                            ));
                            ui.close();
                        }
                    });
                }
            });
    });
    if let Some(show) = row_hidden_change {
        browser.set_show_hidden(show);
        hidden_changed = Some(show);
    }
    if let Some(delay) = browser.progress_repaint_after() {
        ui.ctx().request_repaint_after(delay);
    }
    if !progress.is_empty() {
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt("sftp_activity")
            .max_height(progress_height)
            .show(ui, |ui| {
                for operation in &progress {
                    draw_sftp_progress(ui, operation, scheme, browser);
                }
            });
    }
    if let Some(mut dialog) = browser.dialog.take() {
        let mut cancel = false;
        let mut submit = false;
        let (title, action_label) = match &dialog {
            BrowserDialog::NewFolder(_) => ("New folder", "Create"),
            BrowserDialog::Rename { .. } => ("Rename", "Rename"),
            BrowserDialog::Delete(_) => ("Delete remote items?", "Delete"),
        };
        let closed = titled_dialog(ui.ctx(), title, 360.0, scheme, |ui| {
            match &mut dialog {
                BrowserDialog::NewFolder(name) | BrowserDialog::Rename { name, .. } => {
                    ui.label("Name");
                    ui.add_sized(
                        [ui.available_width(), 32.0],
                        centered_singleline_input(name),
                    );
                }
                BrowserDialog::Delete(paths) => {
                    ui.label(format!("Delete {} selected item(s)?", paths.len()));
                }
            }
            let fill = if matches!(dialog, BrowserDialog::Delete(_)) {
                scheme.ui("danger", scheme.ansi(1))
            } else {
                scheme.ui("accent", scheme.ansi(4))
            };
            ui.add_space(12.0);
            dialog_actions(ui, |ui| {
                if dialog_primary(ui, action_label, fill) {
                    submit = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
        cancel |= closed;
        if submit {
            let result = match &dialog {
                BrowserDialog::NewFolder(name) => {
                    browser::join_remote(&browser.path, name).map(BrowserAction::Mkdir)
                }
                BrowserDialog::Rename { from, name } => {
                    browser::join_remote(&browser::parent_path(from), name).map(|to| {
                        BrowserAction::Rename {
                            from: from.clone(),
                            to,
                        }
                    })
                }
                BrowserDialog::Delete(paths) => Ok(BrowserAction::Delete(paths.clone())),
            };
            match result {
                Ok(next) => {
                    action = Some(next);
                    cancel = true;
                }
                Err(error) => browser.error = Some(format!("{error:#}")),
            }
        }
        if !cancel {
            browser.dialog = Some(dialog);
        }
    }

    if let Some(action) = action {
        if let Err(error) = browser.start(action) {
            browser.error = Some(format!("{error:#}"));
        }
    }
    hidden_changed
}

fn mouse_cell(pos: Pos2, rect: Rect, width: f32, height: f32, size: Size) -> (u16, u16) {
    let col = (((pos.x - rect.left() - 4.0) / width).floor() as i32 + 1).clamp(1, size.cols as i32)
        as u16;
    let row = (((pos.y - rect.top() - 4.0) / height).floor() as i32 + 1).clamp(1, size.rows as i32)
        as u16;
    (col, row)
}

fn mouse_position(pos: Pos2, rect: Rect, width: f32, height: f32, size: Size) -> mouse::Position {
    let (col, row) = mouse_cell(pos, rect, width, height, size);
    let max_x = (width * f32::from(size.cols)).ceil().max(1.0) - 1.0;
    let max_y = (height * f32::from(size.rows)).ceil().max(1.0) - 1.0;
    let x = (pos.x - rect.left() - 4.0).clamp(0.0, max_x).floor() as u32;
    let y = (pos.y - rect.top() - 4.0).clamp(0.0, max_y).floor() as u32;
    mouse::Position { col, row, x, y }
}

fn link_at_position(
    terminal: &Terminal,
    pos: Pos2,
    rect: Rect,
    width: f32,
    height: f32,
    size: Size,
) -> Option<VisibleLink> {
    if !rect.contains(pos) {
        return None;
    }
    let x = pos.x - rect.left() - 4.0;
    let y = pos.y - rect.top() - 4.0;
    if x < 0.0 || y < 0.0 || x >= width * f32::from(size.cols) || y >= height * f32::from(size.rows)
    {
        return None;
    }
    terminal.visible_link_at((x / width) as usize, (y / height) as usize)
}

// The reference reserves its CSS scrollbar width even when no thumb is visible.
const TERMINAL_SCROLLBAR_WIDTH: f32 = 14.0;

/// xterm's WebGL renderer floors the glyph advance in device pixels.
fn terminal_cell_width(glyph_width: f32, pixels_per_point: f32) -> f32 {
    let scale = pixels_per_point.max(f32::EPSILON);
    (glyph_width * scale).floor().max(1.0) / scale
}

/// xterm's WebGL renderer rounds the measured CSS height up in device pixels.
fn terminal_cell_height(row_height: f32, pixels_per_point: f32) -> f32 {
    let scale = pixels_per_point.max(f32::EPSILON);
    (row_height * scale).ceil().max(1.0) / scale
}

fn terminal_scrollbar_geometry(
    rect: Rect,
    size: Size,
    cell_height: f32,
    history: usize,
    offset: usize,
) -> Option<(Rect, Rect)> {
    if history == 0 {
        return None;
    }
    let height = (f32::from(size.rows) * cell_height).min((rect.height() - 6.0).max(0.0));
    if height <= 0.0 {
        return None;
    }
    let track = Rect::from_min_size(
        Pos2::new(rect.right() - TERMINAL_SCROLLBAR_WIDTH, rect.top() + 4.0),
        Vec2::new(TERMINAL_SCROLLBAR_WIDTH, height),
    );
    let total = history as f64 + f64::from(size.rows);
    let thumb_height =
        ((height as f64 * f64::from(size.rows) / total) as f32).clamp(20.0_f32.min(height), height);
    let progress = 1.0 - offset.min(history) as f32 / history as f32;
    let thumb = Rect::from_min_size(
        Pos2::new(
            track.left(),
            track.top() + (height - thumb_height) * progress,
        ),
        Vec2::new(track.width(), thumb_height),
    );
    Some((track, thumb))
}

// xterm scrolls every 50ms, up to 15 lines per tick at 50px outside.
fn selection_drag_scroll_amount(y: f32, rect: Rect) -> i32 {
    let offset = if y < rect.top() {
        y - rect.top()
    } else if y > rect.bottom() {
        y - rect.bottom()
    } else {
        return 0;
    };
    let fraction = (offset / 50.0).clamp(-1.0, 1.0);
    (fraction.signum() + (fraction * 14.0).round()) as i32
}

fn selection_drag_cell(
    pos: Pos2,
    rect: Rect,
    width: f32,
    height: f32,
    size: Size,
    block: bool,
) -> (usize, usize, Side) {
    let (col, row, side) = selection_cell(pos, rect, width, height, size);
    if !block && pos.y < rect.top() {
        (0, 0, Side::Left)
    } else if !block && pos.y > rect.bottom() {
        (size.cols as usize - 1, size.rows as usize - 1, Side::Right)
    } else {
        (col, row, side)
    }
}

fn selection_cell(
    pos: Pos2,
    rect: Rect,
    width: f32,
    height: f32,
    size: Size,
) -> (usize, usize, Side) {
    let x = ((pos.x - rect.left() - 4.0) / width).clamp(0.0, size.cols as f32 - 0.001);
    let y = ((pos.y - rect.top() - 4.0) / height).clamp(0.0, size.rows as f32 - 0.001);
    (
        x.floor() as usize,
        y.floor() as usize,
        if x.fract() < 0.5 {
            Side::Left
        } else {
            Side::Right
        },
    )
}

fn read_middle_clipboard() -> Option<String> {
    let mut clipboard = arboard::Clipboard::new().ok()?;
    #[cfg(target_os = "linux")]
    {
        use arboard::{GetExtLinux, LinuxClipboardKind};
        return clipboard
            .get()
            .clipboard(LinuxClipboardKind::Primary)
            .text()
            .ok();
    }
    #[cfg(not(target_os = "linux"))]
    {
        clipboard.get_text().ok()
    }
}

fn mouse_modifiers(m: egui::Modifiers) -> mouse::Modifiers {
    mouse::Modifiers {
        shift: m.shift,
        alt: m.alt,
        ctrl: m.ctrl,
    }
}

fn terminal_theme_colors(scheme: &Scheme) -> alacritty_terminal::term::color::Colors {
    let empty = alacritty_terminal::term::color::Colors::default();
    let mut colors = empty;
    for index in 0..=255u8 {
        let value = color(Color::Indexed(index), scheme, &empty);
        colors[index as usize] = Some(alacritty_terminal::vte::ansi::Rgb {
            r: value.r(),
            g: value.g(),
            b: value.b(),
        });
    }
    for named in [
        NamedColor::Foreground,
        NamedColor::Background,
        NamedColor::Cursor,
    ] {
        let value = color(Color::Named(named), scheme, &empty);
        colors[named] = Some(alacritty_terminal::vte::ansi::Rgb {
            r: value.r(),
            g: value.g(),
            b: value.b(),
        });
    }
    colors
}

fn color(
    color: Color,
    scheme: &Scheme,
    palette: &alacritty_terminal::term::color::Colors,
) -> Color32 {
    let index = match color {
        Color::Named(name) => Some(name as usize),
        Color::Indexed(index) => Some(index as usize),
        Color::Spec(_) => None,
    };
    if let Some(rgb) = index.and_then(|index| palette[index]) {
        return Color32::from_rgb(rgb.r, rgb.g, rgb.b);
    }
    match color {
        Color::Spec(c) => Color32::from_rgb(c.r, c.g, c.b),
        Color::Named(NamedColor::Background) => scheme.background(),
        Color::Named(NamedColor::Foreground) => scheme.foreground(),
        Color::Named(NamedColor::Cursor) => scheme.terminal("cursor", scheme.foreground()),
        Color::Named(n) if (n as usize) < 16 => scheme.ansi(n as usize),
        Color::Indexed(i) if i < 16 => scheme.ansi(i as usize),
        Color::Indexed(i) if i < 232 => {
            let i = i - 16;
            let c = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
            Color32::from_rgb(c(i / 36), c((i / 6) % 6), c(i % 6))
        }
        Color::Indexed(i) => {
            let v = 8 + (i - 232) * 10;
            Color32::from_rgb(v, v, v)
        }
        _ => scheme.foreground(),
    }
}

struct TerminalCellColors<'a> {
    scheme: &'a Scheme,
    palette: &'a alacritty_terminal::term::color::Colors,
    default_fg: Color32,
    default_bg: Color32,
    selection_bg: Color32,
}

impl<'a> TerminalCellColors<'a> {
    fn new(
        scheme: &'a Scheme,
        palette: &'a alacritty_terminal::term::color::Colors,
        flash: bool,
    ) -> Self {
        let mut selection_bg = scheme.terminal("selectionBackground", scheme.ansi(8));
        if flash {
            selection_bg = selection_bg.gamma_multiply(1.4);
        }
        Self {
            scheme,
            palette,
            default_fg: color(Color::Named(NamedColor::Foreground), scheme, palette),
            default_bg: color(Color::Named(NamedColor::Background), scheme, palette),
            selection_bg,
        }
    }

    fn resolve(&self, value: Color) -> Color32 {
        match value {
            Color::Named(NamedColor::Foreground) => self.default_fg,
            Color::Named(NamedColor::Background) => self.default_bg,
            _ => color(value, self.scheme, self.palette),
        }
    }

    fn foreground_color(&self, value: Color, flags: Flags) -> Color32 {
        let value = if flags.contains(Flags::BOLD) {
            match value {
                Color::Named(name) if (name as usize) < 8 => Color::Named(name.to_bright()),
                Color::Indexed(index) if index < 8 => Color::Indexed(index + 8),
                value => value,
            }
        } else {
            value
        };
        let color = self.resolve(value);
        if flags.contains(Flags::DIM) {
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 128)
        } else {
            color
        }
    }

    fn foreground(&self, cell: &alacritty_terminal::term::cell::Cell, selected: bool) -> Color32 {
        let value = if cell.flags.contains(Flags::INVERSE) {
            cell.bg
        } else {
            cell.fg
        };
        let foreground = self.foreground_color(value, cell.flags);
        if selected {
            self.scheme.terminal("selectionForeground", foreground)
        } else {
            foreground
        }
    }

    fn background(&self, cell: &alacritty_terminal::term::cell::Cell, selected: bool) -> Color32 {
        if selected {
            self.selection_bg
        } else if cell.flags.contains(Flags::INVERSE) {
            self.resolve(cell.fg)
        } else {
            self.resolve(cell.bg)
        }
    }
}

fn cell_font_index(flags: Flags, styled_fonts: bool) -> usize {
    if styled_fonts {
        usize::from(flags.contains(Flags::BOLD)) + 2 * usize::from(flags.contains(Flags::ITALIC))
    } else {
        0
    }
}

fn cell_font(base: &FontId, flags: Flags, styled_fonts: bool) -> FontId {
    let family = match cell_font_index(flags, styled_fonts) {
        1 => "terminal-bold",
        2 => "terminal-italic",
        3 => "terminal-bold-italic",
        _ => return base.clone(),
    };
    FontId::new(base.size, egui::FontFamily::Name(family.into()))
}

fn terminal_text_origin(cell: Rect, galley: &egui::Galley) -> Pos2 {
    // Leave an odd pixel of vertical padding below the descenders.
    // Use the same baseline for every run, including the block cursor.
    let scale = galley.pixels_per_point;
    let padding = ((cell.height() - galley.size().y) * scale * 0.5 - 0.5001).ceil();
    Pos2::new(cell.left(), cell.top() + padding / scale)
}

fn paint_cell_galley(
    painter: &egui::Painter,
    cell: Rect,
    galley: std::sync::Arc<egui::Galley>,
    color: Color32,
) {
    let origin = terminal_text_origin(cell, &galley);
    painter.with_clip_rect(cell).galley(origin, galley, color);
}

fn paint_cell_text(
    painter: &egui::Painter,
    cell: Rect,
    text: String,
    mut font: FontId,
    color: Color32,
) {
    if let Some(c) = text.chars().next().filter(|c| c.len_utf8() == text.len()) {
        let scale = painter.ctx().pixels_per_point();
        if matches!(c, '│' | '┃' | '║') {
            paint_terminal_vertical_rule(
                painter,
                cell,
                cell.left(),
                cell.top(),
                cell.width(),
                cell.height(),
                c,
                color,
                scale,
            );
            return;
        }
        if matches!(c, '─' | '┌' | '└' | '┐' | '┘' | '├' | '┤' | '┬' | '┴' | '┼')
        {
            let pixel = 1.0 / scale;
            let x = (cell.center().x * scale).floor() / scale;
            let y = (cell.center().y * scale).floor() / scale;
            let left = if matches!(c, '┌' | '└' | '├') {
                x
            } else {
                cell.left()
            };
            let right = if matches!(c, '┐' | '┘' | '┤') {
                x + pixel
            } else {
                cell.right()
            };
            let p = painter.with_clip_rect(cell);
            p.rect_filled(
                Rect::from_min_max(Pos2::new(left, y), Pos2::new(right, y + pixel)),
                0.0,
                color,
            );
            if c != '─' {
                let top = if matches!(c, '┌' | '┐' | '┬') {
                    y
                } else {
                    cell.top()
                };
                let bottom = if matches!(c, '└' | '┘' | '┴') {
                    y + pixel
                } else {
                    cell.bottom()
                };
                p.rect_filled(
                    Rect::from_min_max(Pos2::new(x, top), Pos2::new(x + pixel, bottom)),
                    0.0,
                    color,
                );
            }
            return;
        }
        if matches!(c as u32, 0xE0A0..=0xE0B3) {
            let family = egui::FontFamily::Name("terminal-powerline".into());
            if painter
                .ctx()
                .fonts(|fonts| fonts.definitions().families.contains_key(&family))
            {
                font.family = family;
            }
        }
    }
    if text.chars().next().is_some_and(|c| {
        !c.is_ascii() && !painter.ctx().fonts_mut(|fonts| fonts.has_glyph(&font, c))
    }) {
        let placeholder = Rect::from_center_size(
            cell.center(),
            Vec2::new(cell.width() * 0.6, cell.height() * 0.6),
        );
        painter.with_clip_rect(cell).rect_stroke(
            placeholder,
            0.0,
            egui::Stroke::new(1.0 / painter.ctx().pixels_per_point(), color),
            egui::StrokeKind::Inside,
        );
        return;
    }
    paint_cell_galley(
        painter,
        cell,
        painter.layout_no_wrap(text, font, color),
        color,
    );
}

fn paint_terminal_vertical_rule(
    painter: &egui::Painter,
    clip: Rect,
    cell_x: f32,
    cell_y: f32,
    cell_width: f32,
    cell_height: f32,
    character: char,
    color: Color32,
    pixels_per_point: f32,
) {
    let scale = pixels_per_point.max(f32::EPSILON);
    let pixel_center = |value: f32| (value * scale).floor() / scale + 0.5 / scale;
    let center = pixel_center(cell_x + cell_width * 0.5);
    // The terminal visits one cell per row, so each box-drawing character is
    // tessellated as its own line segment. Extend the segment into its
    // neighbors to cover the antialiased line caps and keep repeated │ glyphs
    // visually continuous at every display scale.
    let overlap = 1.0 / scale;
    let top = (cell_y * scale).round() / scale - overlap;
    let bottom = ((cell_y + cell_height) * scale).round() / scale + overlap;
    let thickness = if character == '┃' {
        2.0 / scale
    } else {
        1.0 / scale
    };
    let painter = painter.with_clip_rect(clip);
    if character == '║' {
        for offset in [-1.0, 1.0] {
            let x = center + offset / scale;
            painter.line_segment(
                [Pos2::new(x, top), Pos2::new(x, bottom)],
                egui::Stroke::new(1.0 / scale, color),
            );
        }
    } else {
        painter.line_segment(
            [Pos2::new(center, top), Pos2::new(center, bottom)],
            egui::Stroke::new(thickness, color),
        );
    }
}

fn terminal_ascii_layout_job(
    text: String,
    font: FontId,
    color: Color32,
    cell_width: f32,
    glyph_advance: f32,
) -> egui::text::LayoutJob {
    let mut format = egui::TextFormat::simple(font, color);
    format.extra_letter_spacing = cell_width - glyph_advance;
    egui::text::LayoutJob::simple_format(text, format)
}

fn draw_decorations(
    painter: &egui::Painter,
    rect: Rect,
    flags: Flags,
    foreground: Color32,
    underline: Color32,
) {
    let thickness = (rect.height() / 15.0).floor().max(1.0);
    let underline_y = rect.bottom() - thickness * 1.5;
    let stroke = egui::Stroke::new(thickness, underline);
    let line = |x1: f32, y1: f32, x2: f32, y2: f32, stroke| {
        painter.line_segment([Pos2::new(x1, y1), Pos2::new(x2, y2)], stroke)
    };
    if flags.contains(Flags::DOUBLE_UNDERLINE) {
        line(
            rect.left(),
            underline_y - thickness * 2.0,
            rect.right(),
            underline_y - thickness * 2.0,
            stroke,
        );
        line(rect.left(), underline_y, rect.right(), underline_y, stroke);
    } else if flags.contains(Flags::UNDERCURL) {
        let mut points = Vec::new();
        let step = (rect.width() / 8.0).max(1.0);
        let mut x = rect.left();
        while x < rect.right() {
            points.push(Pos2::new(
                x,
                underline_y - thickness
                    + ((x - rect.left()) / step * std::f32::consts::FRAC_PI_2).sin() * thickness,
            ));
            x += step;
        }
        points.push(Pos2::new(rect.right(), underline_y - thickness));
        painter.add(egui::Shape::line(points, stroke));
    } else if flags.intersects(Flags::DOTTED_UNDERLINE | Flags::DASHED_UNDERLINE) {
        let segment = if flags.contains(Flags::DOTTED_UNDERLINE) {
            thickness
        } else {
            thickness * 3.0
        };
        let mut x = rect.left();
        while x < rect.right() {
            line(
                x,
                underline_y,
                (x + segment).min(rect.right()),
                underline_y,
                stroke,
            );
            x += segment * 2.0;
        }
    } else if flags.contains(Flags::UNDERLINE) {
        line(rect.left(), underline_y, rect.right(), underline_y, stroke);
    }
    if flags.contains(Flags::STRIKEOUT) {
        let y = rect.center().y;
        line(
            rect.left(),
            y,
            rect.right(),
            y,
            egui::Stroke::new(thickness, foreground),
        );
    }
}

fn apply_visuals(ctx: &egui::Context, scheme: &Scheme) {
    let bg = scheme.background();
    let light =
        (u32::from(bg.r()) * 299 + u32::from(bg.g()) * 587 + u32::from(bg.b()) * 114) > 128_000;
    let mut visuals = if light {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };
    let surface = scheme.ui("surfaceAlt", scheme.ansi(0));
    let hover = scheme.ui("surfaceHover", scheme.ansi(8));
    let text = scheme.ui("text", scheme.foreground());
    visuals.weak_text_color = Some(scheme.ui("muted", text));
    visuals.window_stroke = egui::Stroke::new(1.0_f32, scheme.ui("border", hover));
    visuals.window_corner_radius = egui::CornerRadius::same(8);
    visuals.panel_fill = bg;
    visuals.window_fill = scheme.ui("surface", bg);
    visuals.extreme_bg_color = scheme.ui("input", scheme.ansi(0));
    visuals.override_text_color = Some(text);
    visuals.widgets.noninteractive.bg_fill = surface;
    visuals.widgets.inactive.bg_fill = surface;
    visuals.widgets.hovered.bg_fill = hover;
    visuals.widgets.active.bg_fill = hover;
    visuals.selection.bg_fill = scheme.ui("selection", hover);
    visuals.selection.stroke.color = text;
    visuals.disabled_alpha = 0.65;
    visuals.widgets.inactive.weak_bg_fill = surface;
    visuals.widgets.hovered.weak_bg_fill = hover;
    visuals.widgets.active.weak_bg_fill = hover;
    visuals.widgets.open.bg_fill = hover;
    visuals.widgets.open.weak_bg_fill = hover;
    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        let scroll = &mut style.spacing.scroll;
        scroll.floating = false;
        scroll.bar_width = 6.0;
        scroll.bar_inner_margin = 2.0;
        scroll.bar_outer_margin = 2.0;
        scroll.foreground_color = true;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires a native wgpu adapter"]
    async fn skipped_frames_submit_uploads_without_a_present() {
        let instance = wgpu::Instance::default();
        let adapter = instance.request_adapter(&Default::default()).await.unwrap();
        let (device, queue) = adapter.request_device(&Default::default()).await.unwrap();
        let mut options = eframe::egui_wgpu::WgpuConfiguration::default();
        let uploads = flush_skipped_frames(&mut options);
        uploads.set((device.clone(), queue.clone())).unwrap();
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 4,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        for value in 1..=8 {
            queue.write_buffer(&buffer, 0, &[value; 4]);
            (options.on_surface_error)(wgpu::SurfaceError::Outdated);
            // Polling alone does not submit pending writes. Check every frame
            // without allowing a successful presentation to flush the queue.
            let slice = buffer.slice(..);
            slice.map_async(wgpu::MapMode::Read, |result| result.unwrap());
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            assert_eq!(&*slice.get_mapped_range(), &[value; 4]);
            buffer.unmap();
        }
    }

    #[test]
    fn forward_repaints_share_rows_until_refresh() {
        let store = SessionStore::in_memory().unwrap();
        let mut cache = ForwardRows::default();
        let rows = cache.snapshot(Some(&store));
        assert!(std::sync::Arc::ptr_eq(&rows, &cache.snapshot(Some(&store))));
        cache.loaded = None;
        assert!(!std::sync::Arc::ptr_eq(
            &rows,
            &cache.snapshot(Some(&store))
        ));
    }

    #[test]
    fn primary_buttons_have_legible_text_in_every_scheme() {
        for scheme in settings::schemes() {
            for token in ["accent", "danger"] {
                let fill = scheme.ui(token, scheme.ansi(4));
                let [r, g, b, _] = egui::Rgba::from(fill).to_array();
                let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                let contrast = if button_ink(fill) == Color32::BLACK {
                    (l + 0.05) / 0.05
                } else {
                    1.05 / (l + 0.05)
                };
                assert!(contrast >= 4.5, "{} {token}", scheme.id);
            }
        }
    }

    #[test]
    fn context_menu_highlights_the_full_hovered_row() {
        let ctx = egui::Context::default();
        let scheme = settings::scheme("gotham");
        apply_visuals(&ctx, scheme);
        ctx.style_mut(|style| style.animation_time = 0.0);
        let run = |events| {
            let mut rows = [Rect::NOTHING; 2];
            let output = ctx.run(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let target = ui.button("Session");
                        context_menu(&target, scheme)
                            .open(true)
                            .anchor(target.rect)
                            .show(|ui| {
                                ui.set_min_width(130.0);
                                rows[0] = ui.button("Edit").rect;
                                rows[1] = delete_menu_item(ui, scheme).rect;
                            });
                    });
                },
            );
            (rows, output)
        };
        run(vec![]);
        let (rows, _) = run(vec![]);
        for row in rows {
            let pos = row.right_center() - Vec2::new(6.0, 0.0);
            let (_, output) = run(vec![egui::Event::PointerMoved(pos)]);
            let highlight = scheme.ui("menuHover", Color32::TRANSPARENT);
            let fills: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Rect(rect) if rect.fill == highlight => Some(rect.rect),
                    _ => None,
                })
                .collect();
            assert!(row.width() >= 130.0);
            assert_eq!(fills, [row]);
        }
    }

    #[test]
    fn context_menu_rows_have_extra_vertical_padding() {
        let scheme = settings::scheme("gotham");
        let row_height = |styled| {
            let ctx = egui::Context::default();
            let mut height = 0.0;
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let response = ui.button("Menu target");
                    let popup = if styled {
                        context_menu(&response, scheme)
                    } else {
                        egui::Popup::context_menu(&response)
                    };
                    popup.open(true).anchor(response.rect).show(|ui| {
                        height = ui.button("Edit").rect.height();
                    });
                });
            });
            height
        };
        assert_eq!(row_height(true), 26.0);
        assert!(row_height(true) > row_height(false));
    }

    #[test]
    fn sidebar_toolbar_icons_gain_contrast_on_hover() {
        for scheme in settings::schemes() {
            let highlight_text = scheme.ui("text", scheme.foreground());
            let ctx = egui::Context::default();
            apply_visuals(&ctx, scheme);
            let mut pane = SidebarPane::Forwards;
            let mut collapsed = false;
            let mut draw = |events| {
                ctx.run(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            draw_sidebar_toolbar(
                                ui,
                                &mut pane,
                                &mut collapsed,
                                &mut updater::Updater::default(),
                                scheme,
                            );
                        });
                    },
                )
            };
            let sessions_icon = |output: &egui::FullOutput| {
                output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.job.text == "▣" => {
                            let color = text.galley.job.sections[0].format.color;
                            let color = if color == Color32::PLACEHOLDER {
                                text.fallback_color
                            } else {
                                color
                            };
                            Some((text.pos + text.galley.size() * 0.5, color))
                        }
                        _ => None,
                    })
                    .expect("Sessions icon")
            };
            let (pos, idle_color) = sessions_icon(&draw(vec![]));
            assert_eq!(
                idle_color,
                scheme.ui("subtle", scheme.ansi(8)),
                "{}",
                scheme.id
            );
            let (_, hover_color) = sessions_icon(&draw(vec![egui::Event::PointerMoved(pos)]));
            assert_eq!(hover_color, highlight_text, "{}", scheme.id);
        }
    }

    #[test]
    fn sidebar_forward_endpoints_show_direction_and_assigned_ports() {
        let mut rule = PortForward {
            id: 1,
            session_id: 1,
            forward_type: "remote".into(),
            local_host: String::new(),
            local_port: 0,
            remote_host: Some("target".into()),
            remote_port: Some(8080),
            always_start: false,
        };
        let active = ForwardStatus::Active { bound_port: 9000 };
        assert_eq!(
            sidebar_forward_endpoint(&rule, &active),
            "target:8080 ← 127.0.0.1:9000"
        );
        rule.forward_type = "local".into();
        rule.local_port = 3000;
        assert_eq!(
            sidebar_forward_endpoint(&rule, &ForwardStatus::Stopped),
            "127.0.0.1:3000 → target:8080"
        );
        rule.forward_type = "dynamic".into();
        assert_eq!(
            sidebar_forward_endpoint(&rule, &ForwardStatus::Stopped),
            "127.0.0.1:3000 (SOCKS5)"
        );
    }

    #[test]
    fn sidebar_forward_row_has_one_stop_control_in_each_state() {
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let endpoint = "127.0.0.1:8834 → 127.0.0.1:8834";
        for (status, can_start, can_stop) in [
            (ForwardStatus::Active { bound_port: 9000 }, false, true),
            (ForwardStatus::Starting, false, true),
            (ForwardStatus::Stopping, false, false),
            (ForwardStatus::Stopped, true, false),
            (ForwardStatus::Failed("Bind failed".into()), true, false),
        ] {
            let ctx = egui::Context::default();
            let mut controls = Rect::NOTHING;
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(240.0, 150.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let top = ui.cursor().top();
                        let right = ui.available_rect_before_wrap().right();
                        let (start, stop) = draw_sidebar_forward_row(
                            ui, "local", "optiplex", endpoint, &status, scheme,
                        );
                        let height = if matches!(status, ForwardStatus::Failed(_)) {
                            55.0
                        } else {
                            41.0
                        };
                        assert_eq!(ui.cursor().top() - top, height);
                        assert_eq!(start.enabled(), can_start);
                        assert_eq!(stop.enabled(), can_stop);
                        assert_eq!(start.rect.size(), Vec2::splat(24.0));
                        assert_eq!(stop.rect.size(), Vec2::splat(24.0));
                        assert_eq!(start.rect.top(), stop.rect.top());
                        assert_eq!(stop.rect.right(), right - 8.0);
                        controls = start.rect.union(stop.rect);
                    });
                },
            );
            for symbol in ["■", "▶"] {
                let controls = output.shapes.iter().filter(|shape| {
                    matches!(&shape.shape, egui::Shape::Text(t) if t.galley.job.text == symbol)
                }).count();
                assert_eq!(controls, 1, "{status:?} {symbol}");
            }
            let address = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.job.text == endpoint => Some(text),
                    _ => None,
                })
                .expect("port-forward endpoint");
            assert!(address.pos.x + address.galley.size().x <= controls.left());
            assert_eq!(address.galley.rows.len(), 1);
        }
    }

    #[test]
    fn bold_chrome_uses_symbol_fallbacks() {
        let mut definitions = egui::FontDefinitions::default();
        // Exercise the custom bold branch without relying on installed fonts.
        let primary = fonts::FaceData {
            bytes: definitions.font_data["Ubuntu-Light"].font.as_ref().to_vec(),
            index: 0,
            vertical_metrics: None,
        };
        install_ui_fonts(&mut definitions, None, Some(primary), None);
        let ctx = egui::Context::default();
        ctx.set_fonts(definitions);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            assert!(ctx
                .fonts_mut(|fonts| fonts.has_glyphs(&FontId::new(12.0, ui_bold_family()), "▶▼🔒")));
        });
    }

    fn terminal_font_coverage(selected: Option<fonts::FontData>) -> [u32; 3] {
        let mut definitions = egui::FontDefinitions::default();
        install_terminal_fonts(&mut definitions, selected, Vec::new());
        let ctx = egui::Context::default();
        ctx.set_fonts(definitions);
        let mut sums = [0; 3];
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            ctx.fonts_mut(|fonts| {
                let regular = FontId::monospace(14.0);
                let galleys =
                    [Flags::empty(), Flags::BOLD, Flags::BOLD | Flags::ITALIC].map(|flags| {
                        fonts.layout_no_wrap(
                            "HMWahx25".into(),
                            cell_font(&regular, flags, true),
                            Color32::WHITE,
                        )
                    });
                let image = fonts.image();
                sums = galleys.map(|galley| {
                    galley.rows[0]
                        .glyphs
                        .iter()
                        .map(|glyph| {
                            let [x, y] = glyph.uv_rect.min.map(usize::from);
                            let [right, bottom] = glyph.uv_rect.max.map(usize::from);
                            (y..bottom)
                                .map(|row| {
                                    (x..right)
                                        .map(|column| u32::from(image[(column, row)].a()))
                                        .sum::<u32>()
                                })
                                .sum::<u32>()
                        })
                        .sum()
                });
            });
        });
        sums
    }

    #[test]
    fn terminal_bold_has_more_ink_with_the_bundled_font() {
        let [regular, bold, bold_italic] = terminal_font_coverage(None);
        assert!(regular > 0);
        assert!(bold > regular * 115 / 100, "regular {regular}, bold {bold}");
        assert_eq!(bold_italic, bold);
    }

    #[test]
    fn lucida_console_synthetic_bold_keeps_small_text_readable() {
        let Ok(font) = fonts::load("Lucida Console") else {
            return;
        };
        let [regular, bold, bold_italic] = terminal_font_coverage(Some(font));
        assert!(
            bold > regular * 115 / 100 && bold < regular * 145 / 100,
            "regular {regular}, bold {bold}"
        );
        assert_eq!(bold_italic, bold);
    }

    #[test]
    fn cascadia_bold_applies_the_variable_weight_when_available() {
        let Ok(font) = fonts::load("Cascadia Code") else {
            return;
        };
        use ab_glyph::VariableFont as _;
        let face =
            ab_glyph::FontRef::try_from_slice_and_index(&font.regular.bytes, font.regular.index)
                .unwrap();
        if !face
            .variations()
            .iter()
            .any(|axis| axis.tag == *b"wght" && axis.max_value >= 700.0)
        {
            return;
        }
        let [regular, bold, _] = terminal_font_coverage(Some(font));
        assert!(regular > 0);
        assert!(bold > regular * 115 / 100, "regular {regular}, bold {bold}");
    }

    #[test]
    fn unsupported_terminal_codepoint_draws_a_placeholder_in_its_cell() {
        let ctx = egui::Context::default();
        let cell = Rect::from_min_size(Pos2::new(5.0, 5.0), Vec2::new(10.0, 18.0));
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::debug());
            paint_cell_text(
                &painter,
                cell,
                '\u{10ffff}'.into(),
                FontId::monospace(14.0),
                Color32::WHITE,
            );
        });
        assert!(output.shapes.iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Rect(r) if cell.contains_rect(r.rect) && r.stroke.color == Color32::WHITE)
        }));
        assert!(!output
            .shapes
            .iter()
            .any(|shape| matches!(shape.shape, egui::Shape::Text(_))));
    }

    fn app(store: SessionStore) -> App {
        let (worker_tx, worker_rx) = std::sync::mpsc::channel();
        let (font_tx, font_rx) = std::sync::mpsc::channel();
        App {
            tabs: Vec::new(),
            active: None,
            dragging_tab: None,
            next_local: 1,
            profiles: Profiles::seeds(),
            profile_form: None,
            profile_manager_open: false,
            profile_error: None,
            profiles_writable: true,
            bootstrap_pending: false,
            settings: Settings::default(),
            settings_form: None,
            settings_error: None,
            master_settings: None,
            applied_scheme: String::new(),
            font_tx,
            font_rx,
            requested_font: String::new(),
            available_fonts: Vec::new(),
            font_warning: None,
            styled_fonts_ready: false,
            styled_fonts_pending: false,
            forwards: ForwardManager::new(|| {}),
            forward_manager_dialog: None,
            forward_manager_form: None,
            forward_form: None,
            delete_forward: None,
            pending_forward: None,
            pending_auto_starts: Vec::new(),
            forward_filter: None,
            forward_rows: ForwardRows::default(),
            store: Some(std::sync::Arc::new(store)),
            sessions: Vec::new(),
            collapsed_groups: Default::default(),
            collapsed_groups_writable: true,
            master: std::sync::Arc::new(MasterPasswordState::new()),
            pending_master: None,
            master_input: String::new(),
            error: None,
            rename: None,
            session_form: None,
            session_navigation: VecDeque::new(),
            delete_session: None,
            group_input: String::new(),
            key_prompt: None,
            host_keys: None,
            transient_passphrases: Default::default(),
            worker_tx,
            worker_rx,
            busy: None,
            busy_cancellable: false,
            busy_label: "Checking credentials",
            next_job: 0,
            sidebar: SidebarPane::Sessions,
            updater: updater::Updater::default(),
            sidebar_collapsed: false,
            show_hidden_files: false,
        }
    }

    fn wait_workers(app: &mut App, ctx: &egui::Context) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while app.busy.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "background operation timed out"
            );
            app.poll_worker(ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn sftp_sidebar_requires_an_active_ssh_tab() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.sidebar = SidebarPane::Sftp;
        app.sync_sidebar();
        assert!(matches!(app.sidebar, SidebarPane::Sessions));
        app.sidebar = SidebarPane::Forwards;
        app.sync_sidebar();
        assert!(matches!(app.sidebar, SidebarPane::Forwards));
    }

    #[test]
    fn ssh_tab_shows_pointing_hand_and_opens_sftp_on_selection() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        let mut ssh = tab("Remote test tab");
        ssh.source = TerminalSource::Ssh(Vec::new());
        ssh.forward_owner = 1;
        app.tabs = vec![tab("Local test tab"), ssh];
        app.active = Some(0);
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut draw = |app: &mut App, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut frame),
            )
        };
        let output = draw(&mut app, vec![]);
        let pos = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text.starts_with("Remote test tab") => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("SSH tab label");
        let output = draw(&mut app, vec![egui::Event::PointerMoved(pos)]);
        assert_eq!(
            output.platform_output.cursor_icon,
            egui::CursorIcon::PointingHand
        );

        for pressed in [true, false] {
            let _ = draw(
                &mut app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                }],
            );
        }
        assert_eq!(app.active, Some(1));
        assert!(matches!(app.sidebar, SidebarPane::Sftp));

        app.sidebar = SidebarPane::Forwards;
        app.select_tab(1);
        assert!(matches!(app.sidebar, SidebarPane::Forwards));
        app.select_tab(0);
        app.close_tab(0);
        assert!(matches!(app.sidebar, SidebarPane::Sftp));
        app.close_tab(0);
        assert!(matches!(app.sidebar, SidebarPane::Sessions));
    }

    #[test]
    fn tab_row_keeps_window_controls_and_drag_space_when_tabs_overflow() {
        use egui::ViewportCommand::{BeginResize, Close, Maximized, Minimized, StartDrag};
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        app.tabs.push(tab("A long terminal tab"));
        app.active = Some(0);
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut draw = |width, maximized, events| {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 500.0))),
                events,
                ..Default::default()
            };
            input
                .viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .maximized = Some(maximized);
            eframe::App::raw_input_hook(&mut app, &ctx, &mut input);
            let output = ctx.run(input, |ctx| eframe::App::update(&mut app, ctx, &mut frame));
            output.viewport_output[&egui::ViewportId::ROOT]
                .commands
                .clone()
        };
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let empty = Pos2::new(520.0, 16.0);
        draw(900.0, false, vec![]);
        for expected in [vec![], vec![Maximized(true)]] {
            draw(
                900.0,
                false,
                vec![egui::Event::PointerMoved(empty), button(empty, true)],
            );
            assert_eq!(draw(900.0, false, vec![button(empty, false)]), expected);
        }
        for width in [900.0, 440.0] {
            draw(width, false, vec![]);
            for (offset, maximized, command) in [
                (110.0, false, Minimized(true)),
                (66.0, false, Maximized(true)),
                (66.0, true, Maximized(false)),
                (22.0, false, Close),
            ] {
                let pos = Pos2::new(width - offset, 16.0);
                draw(
                    width,
                    maximized,
                    vec![egui::Event::PointerMoved(pos), button(pos, true)],
                );
                assert_eq!(draw(width, maximized, vec![button(pos, false)]), [command]);
            }
            let pos = Pos2::new((width - 156.0).min(empty.x), 16.0);
            draw(
                width,
                false,
                vec![egui::Event::PointerMoved(pos), button(pos, true)],
            );
            let moved = pos + Vec2::new(12.0, 0.0);
            assert_eq!(
                draw(width, false, vec![egui::Event::PointerMoved(moved)]),
                [StartDrag],
                "at width {width}"
            );
            draw(width, false, vec![button(moved, false)]);
        }
        let corner = Pos2::new(439.0, 499.0);
        assert_eq!(
            draw(440.0, false, vec![button(corner, true)]),
            [BeginResize(egui::ResizeDirection::SouthEast)]
        );
        assert!(draw(440.0, true, vec![button(corner, true)]).is_empty());
    }

    #[test]
    fn sidebar_restores_dragged_width_after_a_temporary_window_shrink() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut draw = |width, events| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 500.0))),
                events,
                ..Default::default()
            };
            let mut sidebar_width = 0.0;
            let _ = ctx.run(input, |ctx| {
                eframe::App::update(&mut app, ctx, &mut frame);
                sidebar_width = ctx.available_rect().left();
            });
            sidebar_width
        };
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        // The second drag deliberately narrows the sidebar while the window limits its width.
        for (window, from, to) in [(1100.0, 240.0, 360.0), (440.0, 200.0, 175.0)] {
            assert_eq!(draw(window, vec![]), from);
            let start = Pos2::new(from - 2.0, 250.0);
            let end = Pos2::new(to, 250.0);
            draw(
                window,
                vec![egui::Event::PointerMoved(start), button(start, true)],
            );
            draw(window, vec![egui::Event::PointerMoved(end)]);
            assert_eq!(draw(window, vec![button(end, false)]), to);
            draw(320.0, vec![]);
            assert_eq!(draw(1100.0, vec![]), to);
        }
    }

    #[test]
    fn sidebar_collapse_preserves_the_expanded_panel_width() {
        let ctx = egui::Context::default();
        ctx.data_mut(|data| {
            data.insert_persisted(
                egui::Id::new("sidebar-expanded"),
                egui::containers::panel::PanelState {
                    rect: Rect::from_min_size(Pos2::ZERO, Vec2::new(360.0, 600.0)),
                },
            )
        });
        let mut width = 0.0;
        let mut draw = |collapsed| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                    ..Default::default()
                },
                |ctx| {
                    width = show_sidebar(ctx, collapsed, false, Color32::BLACK, |_| {})
                        .rect
                        .width();
                },
            );
            width
        };
        assert_eq!(draw(false), 360.0);
        assert_eq!(draw(true), 32.0);
        assert_eq!(draw(false), 360.0);
    }

    #[test]
    fn sftp_listing_rows_can_take_keyboard_focus_above_background() {
        let ctx = egui::Context::default();
        let entry = xxterm::sftp::FileEntry {
            name: "example.txt".into(),
            path: "/example.txt".into(),
            is_dir: false,
            is_symlink: false,
            size: Some(1024),
            modified: None,
        };
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let listing_id = egui::Id::new(("sftp-listing", 123u64));
        let mut row_rect = Rect::NOTHING;
        let mut row_clicked = false;
        let mut background_clicked = false;
        let run =
            |events, row_rect: &mut Rect, row_clicked: &mut bool, background_clicked: &mut bool| {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let background = ui.interact(
                                ui.available_rect_before_wrap(),
                                listing_id,
                                Sense::click(),
                            );
                            if background.clicked() {
                                *background_clicked = true;
                            }
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                let (row, pressed) = allocate_sftp_entry(ui, listing_id);
                                *row_rect = row.rect;
                                if pressed {
                                    *row_clicked = !*row_clicked;
                                }
                                paint_sftp_entry(ui, row.rect, &entry, *row_clicked, scheme);
                            });
                        });
                    },
                );
            };
        run(
            vec![],
            &mut row_rect,
            &mut row_clicked,
            &mut background_clicked,
        );
        let pos = row_rect.center();
        assert_eq!(row_rect.height(), SFTP_ENTRY_HEIGHT);
        assert!(row_rect.width() > 300.0);
        run(
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
            &mut row_rect,
            &mut row_clicked,
            &mut background_clicked,
        );
        assert!(row_clicked, "press must select before release");
        assert!(ctx.memory(|memory| memory.has_focus(listing_id)));
        run(
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
            &mut row_rect,
            &mut row_clicked,
            &mut background_clicked,
        );
        assert!(row_clicked);
        assert!(!background_clicked);
        assert!(ctx.memory(|memory| memory.has_focus(listing_id)));
        assert!(
            ctx.wants_keyboard_input(),
            "terminal must not capture listing input"
        );
    }

    #[test]
    fn sftp_selection_shortcuts_ignore_repeats_and_shifted_select_all() {
        let shortcut = |key, modifiers, repeat| {
            sftp_selection_shortcut(&egui::Event::Key {
                key,
                modifiers,
                repeat,
                pressed: true,
                physical_key: None,
            })
        };
        let ctrl = egui::Modifiers::CTRL;
        assert_eq!(shortcut(Key::A, ctrl, false), Some(true));
        assert_eq!(
            shortcut(Key::A, egui::Modifiers::COMMAND, false),
            Some(true)
        );
        assert_eq!(shortcut(Key::A, ctrl, true), None);
        assert_eq!(shortcut(Key::A, ctrl | egui::Modifiers::SHIFT, false), None);
        assert_eq!(
            shortcut(Key::Escape, egui::Modifiers::NONE, false),
            Some(false)
        );
    }

    #[test]
    fn sftp_arrow_navigation_starts_and_stops_at_visible_edges() {
        assert_eq!(sftp_arrow_target(0, None, true), None);
        assert_eq!(sftp_arrow_target(2, None, true), Some(0));
        assert_eq!(sftp_arrow_target(2, None, false), Some(1));
        for (current, down, expected) in [(0, true, 1), (1, false, 0), (0, false, 0), (1, true, 1)]
        {
            assert_eq!(sftp_arrow_target(2, Some(current), down), Some(expected));
        }
    }

    #[test]
    fn sftp_entry_centers_text_and_fills_the_selected_row() {
        let ctx = egui::Context::default();
        let scheme = settings::scheme(&Settings::default().color_scheme);
        let timestamp = 1_700_000_000;
        let date = format_sftp_modified(timestamp).unwrap();
        let mut entry = xxterm::sftp::FileEntry {
            name: "example.txt".into(),
            path: "/example.txt".into(),
            is_dir: false,
            is_symlink: false,
            size: Some(128),
            modified: None,
        };
        for modified in [None, Some(timestamp)] {
            entry.modified = modified;
            let mut row = Rect::NOTHING;
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    row = allocate_sftp_entry(ui, egui::Id::new("listing")).0.rect;
                    paint_sftp_entry(ui, row, &entry, true, scheme);
                });
            });
            let text_rect = |value| {
                output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.job.text == value => {
                            Some(Rect::from_min_size(text.pos, text.galley.size()))
                        }
                        _ => None,
                    })
                    .expect("SFTP row text")
            };
            let name = text_rect(entry.name.as_str());
            let block = if modified.is_some() {
                name.union(text_rect(date.as_str()))
            } else {
                name
            };
            assert!((block.center().y - row.center().y).abs() <= 0.5);
            assert!((text_rect("128\u{a0}B").center().y - row.center().y).abs() <= 0.5);
            let selection = scheme.ui("selection", Color32::from_white_alpha(35));
            assert!(output.shapes.iter().any(|shape| {
                matches!(&shape.shape, egui::Shape::Rect(fill) if fill.rect == row && fill.fill == selection)
            }));
        }
    }

    #[test]
    fn sftp_entry_sizes_and_icons_follow_reference_categories() {
        let mut entry = xxterm::sftp::FileEntry {
            name: "source.RS".into(),
            path: "/source.RS".into(),
            is_dir: false,
            is_symlink: false,
            size: None,
            modified: None,
        };
        assert_eq!(sftp_entry_icon(&entry), "</>");
        entry.name = "movie.webm".into();
        assert_eq!(sftp_entry_icon(&entry), "🎞️");
        entry.is_dir = true;
        assert_eq!(sftp_entry_icon(&entry), "📁");
        entry.is_symlink = true;
        assert_eq!(sftp_entry_icon(&entry), "🔗");
        assert_eq!(format_sftp_size(None), "");
        assert_eq!(format_sftp_size(Some(1023)), "1023\u{a0}B");
        assert_eq!(format_sftp_size(Some(1536)), "1.5\u{a0}KB");
        assert_eq!(format_sftp_speed(999), "999\u{a0}B/s");
        assert_eq!(format_sftp_speed(1500), "1.5\u{a0}KB/s");
        assert_eq!(format_sftp_speed(1_500_000), "1.5\u{a0}MB/s");
    }

    #[cfg(windows)]
    #[test]
    fn sftp_modified_time_uses_windows_user_date_order() {
        use chrono::{Datelike, Timelike};
        use windows_sys::Win32::Globalization::{
            GetLocaleInfoEx, GetUserDefaultLocaleName, LOCALE_SSHORTDATE,
        };
        let mut locale = [0u16; 85];
        let len = unsafe { GetUserDefaultLocaleName(locale.as_mut_ptr(), locale.len() as i32) };
        assert!(len > 0);
        let locale = String::from_utf16_lossy(&locale[..len as usize - 1]);
        let mut pattern = [0u16; 128];
        let length = unsafe {
            GetLocaleInfoEx(
                std::ptr::null(),
                LOCALE_SSHORTDATE,
                pattern.as_mut_ptr(),
                pattern.len() as i32,
            )
        };
        assert!(length > 0);
        let pattern = String::from_utf16_lossy(&pattern[..length as usize - 1]);
        if locale == "en-US" && pattern == "M/d/yyyy" {
            let timestamp = 1_700_000_000u64;
            let local: chrono::DateTime<chrono::Local> =
                chrono::DateTime::from_timestamp(timestamp as i64, 0)
                    .unwrap()
                    .into();
            assert_eq!(
                format_sftp_modified(timestamp).unwrap(),
                format!(
                    "{}/{}/{}, {:02}:{:02}",
                    local.month(),
                    local.day(),
                    local.year(),
                    local.hour(),
                    local.minute()
                )
            );
        }
    }

    #[test]
    fn start_and_stop_all_uses_the_session_and_promotes_auto_ownership() {
        let mut app = app(SessionStore::in_memory().unwrap());
        let store = app.store.as_ref().unwrap().clone();
        let make_session = |name: &str| {
            store
                .create_session(CreateSessionInput {
                    name: name.into(),
                    host: "example.test".into(),
                    port: 22,
                    username: "test".into(),
                    auth_method: "agent".into(),
                    agent_forwarding: false,
                    private_key_path: None,
                    jump_host_session_id: None,
                    startup_command: None,
                    group_id: None,
                })
                .unwrap()
                .id
        };
        let first_session = make_session("one");
        let second_session = make_session("two");
        let make_forward = |session_id, port| {
            store
                .create_port_forward(CreatePortForwardInput {
                    session_id,
                    forward_type: "dynamic".into(),
                    local_host: "127.0.0.1".into(),
                    local_port: port,
                    remote_host: None,
                    remote_port: None,
                    always_start: true,
                })
                .unwrap()
        };
        let first = make_forward(first_session, 1111);
        let second = make_forward(first_session, 2222);
        let other = make_forward(second_session, 3333);
        for forward in [&first, &second, &other] {
            app.forwards
                .start_auto(forward.clone(), vec![], 42)
                .unwrap();
        }
        app.pending_forward = Some(PendingForward::All(first_session));
        app.apply_connection_result(
            first_session,
            &egui::Context::default(),
            Ok(ConnectResolution::Ready(vec![])),
        );
        assert!(app.pending_forward.is_none());
        app.forwards.stop_owned(42);
        assert_eq!(app.forwards.status(first.id), ForwardStatus::Starting);
        assert_eq!(app.forwards.status(second.id), ForwardStatus::Starting);
        assert_eq!(app.forwards.status(other.id), ForwardStatus::Stopping);
        app.defer_auto_start(43, first.clone());
        app.defer_auto_start(43, other.clone());
        app.stop_all_forwards(first_session);
        assert_eq!(app.forwards.status(first.id), ForwardStatus::Stopping);
        assert_eq!(app.forwards.status(second.id), ForwardStatus::Stopping);
        assert_eq!(app.pending_auto_starts.len(), 1);
        assert_eq!(app.pending_auto_starts[0].1.id, other.id);

        let deleted = make_forward(first_session, 4444);
        app.pending_forward = Some(PendingForward::single(&deleted));
        store.delete_port_forward(deleted.id).unwrap();
        app.apply_connection_result(
            first_session,
            &egui::Context::default(),
            Ok(ConnectResolution::Ready(vec![])),
        );
        assert_eq!(app.forwards.status(deleted.id), ForwardStatus::Stopped);
        assert!(app.pending_forward.is_none());
    }

    #[test]
    fn form_text_edit_accepts_replacement_with_keyboard() {
        let ctx = egui::Context::default();
        let mut value = "50000".to_owned();
        let run = |value: &mut String, modifiers, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 100.0))),
                    modifiers,
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        form_text_edit(ui, "Scrollback Lines", value, "", false);
                    });
                },
            )
        };
        let _ = run(&mut value, egui::Modifiers::default(), vec![]);
        let pos = Pos2::new(30.0, 20.0);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = run(
            &mut value,
            egui::Modifiers::default(),
            vec![egui::Event::PointerMoved(pos), button(true)],
        );
        let _ = run(&mut value, egui::Modifiers::default(), vec![button(false)]);
        let command = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let _ = run(
            &mut value,
            command,
            vec![egui::Event::Key {
                key: Key::A,
                physical_key: Some(Key::A),
                pressed: true,
                repeat: false,
                modifiers: command,
            }],
        );
        let _ = run(
            &mut value,
            egui::Modifiers::default(),
            vec![egui::Event::Text("12345".into())],
        );
        assert_eq!(value, "12345");
    }

    #[test]
    fn settings_scrollback_text_updates_and_saves() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        app.open_settings();
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |app: &mut App, modifiers, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                    modifiers,
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut frame),
            )
        };
        let _ = run(&mut app, egui::Modifiers::default(), vec![]);
        let output = run(&mut app, egui::Modifiers::default(), vec![]);
        let pos = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == "50000" => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("visible scrollback value");
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = run(
            &mut app,
            egui::Modifiers::default(),
            vec![egui::Event::PointerMoved(pos), button(true)],
        );
        let _ = run(&mut app, egui::Modifiers::default(), vec![button(false)]);
        let command = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let _ = run(
            &mut app,
            command,
            vec![egui::Event::Key {
                key: Key::A,
                physical_key: Some(Key::A),
                pressed: true,
                repeat: false,
                modifiers: command,
            }],
        );
        let _ = run(
            &mut app,
            egui::Modifiers::default(),
            vec![egui::Event::Text("12345".into())],
        );
        assert_eq!(app.settings_form.as_ref().unwrap().scrollback, 12345);
        let _ = run(
            &mut app,
            egui::Modifiers::default(),
            vec![egui::Event::Key {
                key: Key::ArrowUp,
                physical_key: Some(Key::ArrowUp),
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert_eq!(app.settings_form.as_ref().unwrap().scrollback, 13000);
        app.settings_form
            .as_ref()
            .unwrap()
            .save(app.store.as_deref().unwrap())
            .unwrap();
        assert_eq!(
            Settings::load(app.store.as_deref().unwrap())
                .unwrap()
                .scrollback,
            13000
        );
    }

    #[test]
    fn settings_font_slider_accepts_pointer_input() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        app.open_settings();
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |app: &mut App, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut frame),
            )
        };
        let _ = run(&mut app, vec![]);
        let _ = run(&mut app, vec![]);
        let top = ctx
            .memory(|m| m.area_rect(egui::Id::new("settings_editor")))
            .unwrap()
            .top();
        let pos = Pos2::new(680.0, top + 377.0);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = run(&mut app, vec![egui::Event::PointerMoved(pos), button(true)]);
        let _ = run(&mut app, vec![button(false)]);
        assert!(app.settings_form.as_ref().unwrap().font_size > 14);
    }

    #[test]
    fn settings_dialog_sizes_to_content_and_scrolls_when_it_overflows() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        app.open_settings();
        app.master_settings = Some(MasterSettings::new(true));
        let ctx = egui::Context::default();
        ctx.style_mut(|style| style.animation_time = 0.0);
        let mut frame = eframe::Frame::_new_kittest();
        let mut draw = |height: f32| {
            let mut output = egui::FullOutput::default();
            for _ in 0..3 {
                output = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            Pos2::ZERO,
                            Vec2::new(1100.0, height),
                        )),
                        ..Default::default()
                    },
                    |ctx| eframe::App::update(&mut app, ctx, &mut frame),
                );
            }
            let rect = ctx
                .memory(|memory| memory.area_rect(egui::Id::new("settings_editor")))
                .unwrap();
            let scrolls = output.shapes.iter().any(|shape| {
                matches!(&shape.shape, egui::Shape::Rect(r) if
                    (3.0..=9.0).contains(&r.rect.width()) && r.rect.height() > 32.0
                    && (r.rect.right() - rect.right()).abs() <= 14.0
                    && rect.contains_rect(r.rect))
            });
            (rect, scrolls, output)
        };
        let (tall, scrolls, output) = draw(1400.0);
        assert!(
            tall.height() < 620.0,
            "short form filled the tall viewport: {tall:?}"
        );
        assert!(!scrolls, "fitting settings form painted a scrollbar");
        let body_end = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.job.text.contains("app.") => {
                    Some(t.pos.y + t.galley.size().y)
                }
                _ => None,
            })
            .last()
            .expect("editor help text");
        let save = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.job.text == "Save" => Some(t.pos.y),
                _ => None,
            })
            .expect("Save control");
        assert!(
            (0.0..38.0).contains(&(save - body_end)),
            "Save should follow the help text"
        );
        let (short, scrolls, _) = draw(400.0);
        assert!(short.height() <= 369.0, "{short:?}");
        assert!(
            scrolls,
            "overflowing settings form did not paint a scrollbar"
        );
        let (tall_again, scrolls, _) = draw(1400.0);
        assert!((tall.height() - tall_again.height()).abs() < 1.0);
        assert!(
            !scrolls,
            "scrollbar should disappear when the content fits again"
        );
    }

    #[test]
    fn profile_dialog_fits_wide_and_narrow_viewports() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        app.profile_manager_open = true;
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        for (width, height, expected_width) in [(1100.0, 740.0, 860.0), (460.0, 420.0, 428.0)] {
            for _ in 0..3 {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            Pos2::ZERO,
                            Vec2::new(width, height),
                        )),
                        ..Default::default()
                    },
                    |ctx| eframe::App::update(&mut app, ctx, &mut frame),
                );
            }
            let rect = ctx
                .memory(|memory| memory.area_rect(egui::Id::new("terminal_profile_manager")))
                .unwrap();
            assert!((rect.width() - expected_width).abs() < 3.0, "{rect:?}");
            assert!(rect.height() <= height - 31.0, "{rect:?}");
        }
    }

    #[test]
    fn settings_modal_is_centered_and_escape_reverts_preview() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        let original = app.settings.color_scheme.clone();
        let preview = settings::schemes()
            .iter()
            .find(|scheme| scheme.id != original)
            .unwrap()
            .id
            .clone();
        app.open_settings();
        app.settings_form.as_mut().unwrap().color_scheme = preview.clone();
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |app: &mut App, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut frame),
            )
        };
        let _ = run(&mut app, vec![]);
        let _ = run(&mut app, vec![]);
        let rect = ctx
            .memory(|memory| memory.area_rect(egui::Id::new("settings_editor")))
            .unwrap();
        assert!((rect.center().x - 550.0).abs() < 2.0, "{rect:?}");
        assert!((rect.center().y - 350.0).abs() < 2.0, "{rect:?}");
        assert!((rect.width() - 520.0).abs() < 3.0, "{rect:?}");
        assert!((560.0..=669.0).contains(&rect.height()), "{rect:?}");
        assert_eq!(app.applied_scheme, preview);
        let _ = run(
            &mut app,
            vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: Some(Key::Escape),
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert!(app.settings_form.is_none());
        let _ = run(&mut app, vec![]);
        assert_eq!(app.applied_scheme, original);
        assert_eq!(app.settings.color_scheme, original);
    }

    #[test]
    fn settings_modal_yields_input_to_master_unlock() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        app.open_settings();
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |app: &mut App| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut frame),
            )
        };
        let _ = run(&mut app);
        let _ = run(&mut app);
        assert!(ctx.memory(|memory| memory.top_modal_layer()).is_some());
        app.pending_master = Some(PendingMaster::SettingsUnlock);
        let _ = run(&mut app);
        let _ = run(&mut app);
        assert_eq!(
            ctx.memory(|memory| memory.top_modal_layer()),
            Some(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("Master Password")
            ))
        );
        app.pending_master = None;
        let _ = run(&mut app);
        let _ = run(&mut app);
        assert!(ctx.memory(|memory| memory.top_modal_layer()).is_some());
        assert!(app.settings_form.is_some());
    }

    #[test]
    fn settings_master_password_setup_unlock_and_rotation_preserve_secrets() {
        let mut app = app(SessionStore::in_memory().unwrap());
        let ctx = egui::Context::default();
        app.open_settings();
        let form = app.master_settings.as_mut().unwrap();
        form.new_password = "abc".into();
        form.confirmation = "abc".into();
        app.submit_master_settings(MasterSettingsAction::Setup, &ctx);
        assert!(app.busy.is_none());
        assert!(app.master_settings.as_ref().unwrap().error.is_some());
        let form = app.master_settings.as_mut().unwrap();
        form.new_password = "original".into();
        form.confirmation = "different".into();
        app.submit_master_settings(MasterSettingsAction::Setup, &ctx);
        assert!(app.busy.is_none());
        assert!(!crypto::has_master_password(app.store.as_ref().unwrap()).unwrap());
        app.master_settings.as_mut().unwrap().confirmation = "original".into();
        app.submit_master_settings(MasterSettingsAction::Setup, &ctx);
        assert!(app.busy.is_some() && !app.busy_cancellable);
        wait_workers(&mut app, &ctx);
        assert!(app.master.is_unlocked());
        assert!(app.master_settings.as_ref().unwrap().has_password);
        assert!(app
            .master_settings
            .as_ref()
            .unwrap()
            .new_password
            .is_empty());
        let store = app.store.as_ref().unwrap().clone();
        crypto::encrypt_and_store_password(&store, &app.master, 1, "ssh-secret").unwrap();
        crypto::encrypt_and_store_key_passphrase(&store, &app.master, 1, "key-secret").unwrap();
        app.master.lock().unwrap();
        app.pending_master = Some(PendingMaster::SettingsUnlock);
        app.master_input = "original".into();
        app.submit_master(PendingMaster::SettingsUnlock, &ctx);
        wait_workers(&mut app, &ctx);
        assert!(app.master.is_unlocked());
        let form = app.master_settings.as_mut().unwrap();
        form.old_password = "wrong".into();
        form.new_password = "replacement".into();
        form.confirmation = "replacement".into();
        app.submit_master_settings(MasterSettingsAction::Change, &ctx);
        wait_workers(&mut app, &ctx);
        assert!(app.master_settings.as_ref().unwrap().error.is_some());
        assert_eq!(
            crypto::get_encrypted_password(&store, &app.master, 1).unwrap(),
            "ssh-secret"
        );
        app.master_settings.as_mut().unwrap().old_password = "original".into();
        app.submit_master_settings(MasterSettingsAction::Change, &ctx);
        wait_workers(&mut app, &ctx);
        assert!(app.master_settings.as_ref().unwrap().error.is_none());
        assert!(app
            .master_settings
            .as_ref()
            .unwrap()
            .old_password
            .is_empty());
        assert_eq!(
            crypto::get_encrypted_password(&store, &app.master, 1).unwrap(),
            "ssh-secret"
        );
        assert_eq!(
            crypto::get_encrypted_key_passphrase(&store, &app.master, 1).unwrap(),
            "key-secret"
        );
        app.master.lock().unwrap();
        assert!(crypto::unlock_master_password(&store, &app.master, "original").is_err());
        crypto::unlock_master_password(&store, &app.master, "replacement").unwrap();
        assert_eq!(
            crypto::get_encrypted_password(&store, &app.master, 1).unwrap(),
            "ssh-secret"
        );
    }

    #[test]
    fn editor_picker_result_updates_preview_before_settings_are_saved() {
        let mut app = app(SessionStore::in_memory().unwrap());
        let ctx = egui::Context::default();
        app.open_settings();
        app.start_worker(&ctx, true, || {
            WorkerResult::EditorPicker(Some(std::path::PathBuf::from("example-editor")))
        });
        wait_workers(&mut app, &ctx);
        assert_eq!(
            app.settings_form.as_ref().unwrap().code_editor,
            "example-editor"
        );
        assert!(app
            .store
            .as_ref()
            .unwrap()
            .get_setting("code_editor_command")
            .unwrap()
            .is_none());
        app.settings_form
            .as_ref()
            .unwrap()
            .save(app.store.as_ref().unwrap())
            .unwrap();
        assert_eq!(
            app.store
                .as_ref()
                .unwrap()
                .get_setting("code_editor_command")
                .unwrap()
                .as_deref(),
            Some("example-editor")
        );
    }

    #[test]
    fn session_group_collapse_persists_and_can_be_restored() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.toggle_group(42);
        assert!(app.collapsed_groups.contains(&42));
        assert_eq!(
            session_groups::load_collapsed(app.store.as_ref().unwrap()).unwrap(),
            app.collapsed_groups
        );
        app.toggle_group(7);
        app.toggle_group(42);
        assert_eq!(
            session_groups::load_collapsed(app.store.as_ref().unwrap()).unwrap(),
            std::collections::BTreeSet::from([7])
        );
        app.collapsed_groups_writable = false;
        app.toggle_group(7);
        assert!(app.collapsed_groups.is_empty());
        assert_eq!(
            session_groups::load_collapsed(app.store.as_ref().unwrap()).unwrap(),
            std::collections::BTreeSet::from([7])
        );
    }

    #[test]
    fn session_row_highlights_and_connects_on_double_click() {
        let store = SessionStore::in_memory().unwrap();
        let session = store
            .create_session(CreateSessionInput {
                name: "Host".into(),
                host: "example".into(),
                port: 22,
                username: "user".into(),
                auth_method: "agent".into(),
                agent_forwarding: false,
                private_key_path: None,
                jump_host_session_id: None,
                startup_command: None,
                group_id: None,
            })
            .unwrap();
        let ctx = egui::Context::default();
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let rect = std::cell::Cell::new(Rect::NOTHING);
        let connected = std::cell::Cell::new(None);
        let run = |time: f64, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let (response, action) = draw_session_row(ui, &session, true, scheme);
                        rect.set(response.rect);
                        if let Some(SessionAction::Connect(id)) = action {
                            connected.set(Some(id));
                        }
                    });
                },
            )
        };
        let _ = run(0.0, vec![]);
        let position = rect.get().min + Vec2::new(32.0, 12.0);
        let has_fill = |output: &egui::FullOutput, color| {
            output.shapes.iter().any(|shape| {
                matches!(&shape.shape, egui::Shape::Rect(fill) if fill.rect == rect.get() && fill.fill == color)
            })
        };
        let hover = run(0.05, vec![egui::Event::PointerMoved(position)]);
        assert_eq!(
            hover.platform_output.cursor_icon,
            egui::CursorIcon::PointingHand
        );
        assert!(has_fill(&hover, scheme.ui("surfaceHover", scheme.ansi(8))));
        let pointer = |pressed| egui::Event::PointerButton {
            pos: position,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let down = run(
            0.10,
            vec![egui::Event::PointerMoved(position), pointer(true)],
        );
        assert!(has_fill(
            &down,
            scheme.ui("selection", Color32::from_white_alpha(35))
        ));
        assert_eq!(connected.get(), None);
        let _ = run(0.12, vec![pointer(false)]);
        let selected = run(0.15, vec![egui::Event::PointerGone]);
        assert!(has_fill(
            &selected,
            scheme.ui("selection", Color32::from_white_alpha(35))
        ));
        assert_eq!(connected.get(), None);
        let _ = run(
            0.20,
            vec![egui::Event::PointerMoved(position), pointer(true)],
        );
        let _ = run(0.22, vec![pointer(false)]);
        assert_eq!(connected.get(), Some(session.id));
        ctx.data_mut(|data| data.remove::<i64>(egui::Id::new("sidebar-selected-session")));
        let secondary = |pressed| egui::Event::PointerButton {
            pos: position,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: Default::default(),
        };
        let down = run(
            0.40,
            vec![egui::Event::PointerMoved(position), secondary(true)],
        );
        assert!(has_fill(
            &down,
            scheme.ui("selection", Color32::from_white_alpha(35))
        ));
        assert!(egui::Popup::is_any_open(&ctx));
        let _ = run(0.42, vec![]);
        let _ = run(0.45, vec![secondary(false)]);
        assert!(egui::Popup::is_any_open(&ctx));
    }

    #[test]
    fn profile_form_persists_and_protects_default() {
        let mut app = app(SessionStore::in_memory().unwrap());
        let original = app.profiles.default_id.clone();
        let mut profile = app.profiles.default_profile().clone();
        profile.id = profiles::new_id().unwrap();
        profile.name = " Custom shell ".into();
        profile.args = " --flag 'two words' ".into();
        app.profile_form = Some(profile.clone());
        app.profile_manager_open = true;
        app.save_profile_manager_form();
        assert!(app.profile_form.is_none());
        assert!(!app.profile_manager_open);
        assert_eq!(app.profiles.profiles.last().unwrap().name, "Custom shell");
        let mut candidate = app.profiles.clone();
        candidate.default_id = profile.id.clone();
        app.save_profiles(candidate).unwrap();
        profile.name = "not saved".into();
        app.profile_form = Some(profile.clone());
        app.save_profile_manager_form();
        assert!(app.profile_error.is_some());
        let stored = Profiles::load(app.store.as_deref().unwrap()).unwrap();
        assert_eq!(stored.default_id, profile.id);
        assert_eq!(stored.default_profile().name, "Custom shell");
        assert!(stored.profiles.iter().any(|p| p.id == original));
    }

    #[test]
    fn profile_manager_edit_default_and_delete_actions_persist() {
        let mut app = app(SessionStore::in_memory().unwrap());
        let original_default = app.profiles.default_id.clone();
        let mut first = app.profiles.default_profile().clone();
        first.id = profiles::new_id().unwrap();
        first.name = "First custom".into();
        app.profile_form = Some(first.clone());
        app.save_profile_manager_form();

        let mut second = app.profiles.default_profile().clone();
        second.id = profiles::new_id().unwrap();
        second.name = "Second custom".into();
        app.profile_form = Some(second.clone());
        app.save_profile_manager_form();

        second.args = "--edited".into();
        app.profile_form = Some(second.clone());
        app.save_profile_manager_form();
        assert_eq!(
            app.profiles
                .profiles
                .iter()
                .find(|profile| profile.id == second.id)
                .unwrap()
                .args,
            "--edited"
        );

        app.profile_form = Some(first.clone());
        app.update_profile_manager_selection(true, false);
        assert_eq!(app.profiles.default_id, first.id);
        assert_eq!(
            app.profile_form.as_ref().map(|profile| profile.id.as_str()),
            Some(first.id.as_str())
        );

        app.update_profile_manager_selection(false, true);
        assert!(app.profile_error.is_some());
        assert!(app
            .profiles
            .profiles
            .iter()
            .any(|profile| profile.id == first.id));

        app.profile_form = Some(second.clone());
        app.update_profile_manager_selection(false, true);
        assert!(!app
            .profiles
            .profiles
            .iter()
            .any(|profile| profile.id == second.id));
        assert!(app
            .profiles
            .profiles
            .iter()
            .any(|profile| profile.id == original_default));
        assert_eq!(app.profiles.default_id, first.id);
        let stored = Profiles::load(app.store.as_deref().unwrap()).unwrap();
        assert_eq!(stored.default_id, first.id);
        assert!(!stored
            .profiles
            .iter()
            .any(|profile| profile.id == second.id));
    }

    fn session_click(ctx: &egui::Context, offset: f32) -> Pos2 {
        let rect = ctx
            .memory(|m| m.area_rect(egui::Id::new("session_editor")))
            .unwrap();
        Pos2::new(rect.left() + 200.0, rect.top() + offset)
    }

    #[test]
    fn session_text_mouse_focus_does_not_select_existing_value() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        let mut form = SessionForm::default();
        form.name = "abc".into();
        app.session_form = Some(form);
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |app: &mut App, events| {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                events,
                ..Default::default()
            };
            eframe::App::raw_input_hook(app, &ctx, &mut input);
            ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame))
        };
        let _ = run(&mut app, vec![]);
        let _ = run(&mut app, vec![]);
        let pos = session_click(&ctx, 96.0);
        let pointer = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = run(
            &mut app,
            vec![egui::Event::PointerMoved(pos), pointer(true)],
        );
        let _ = run(&mut app, vec![pointer(false)]);
        let _ = run(&mut app, vec![egui::Event::Text("x".into())]);
        assert_eq!(app.session_form.as_ref().unwrap().name, "abcx");
    }

    #[test]
    fn session_mixed_shift_tab_burst_preserves_focus_and_text() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        app.session_form = Some(SessionForm::default());
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |app: &mut App, events| {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                events,
                ..Default::default()
            };
            eframe::App::raw_input_hook(app, &ctx, &mut input);
            ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame))
        };
        let _ = run(&mut app, vec![]);
        let _ = run(&mut app, vec![]);
        let pos = session_click(&ctx, 96.0);
        let pointer = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let key = |pressed, modifiers| egui::Event::Key {
            key: Key::Tab,
            physical_key: Some(Key::Tab),
            pressed,
            repeat: false,
            modifiers,
        };
        let _ = run(
            &mut app,
            vec![egui::Event::PointerMoved(pos), pointer(true)],
        );
        let _ = run(&mut app, vec![pointer(false)]);
        let _ = run(
            &mut app,
            vec![
                egui::Event::Text("a".into()),
                key(true, egui::Modifiers::NONE),
                key(false, egui::Modifiers::NONE),
                egui::Event::Text("b".into()),
                key(true, egui::Modifiers::SHIFT),
                key(false, egui::Modifiers::SHIFT),
                egui::Event::Text("c".into()),
            ],
        );
        for _ in 0..8 {
            let _ = run(&mut app, vec![]);
        }
        let form = app.session_form.as_ref().unwrap();
        assert_eq!(form.name, "c");
        assert_eq!(form.host, "b");
    }

    #[test]
    fn session_mixed_text_and_tab_burst_reaches_the_correct_fields() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        app.session_form = Some(SessionForm::default());
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |app: &mut App, events| {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                events,
                ..Default::default()
            };
            eframe::App::raw_input_hook(app, &ctx, &mut input);
            ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame))
        };
        let _ = run(&mut app, vec![]);
        let _ = run(&mut app, vec![]);
        let pos = session_click(&ctx, 96.0);
        let pointer = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let key = |pressed| egui::Event::Key {
            key: Key::Tab,
            physical_key: Some(Key::Tab),
            pressed,
            repeat: false,
            modifiers: Default::default(),
        };
        let _ = run(
            &mut app,
            vec![egui::Event::PointerMoved(pos), pointer(true)],
        );
        let _ = run(&mut app, vec![pointer(false)]);
        let _ = run(
            &mut app,
            vec![
                egui::Event::Text("alice".into()),
                key(true),
                key(false),
                egui::Event::Text("example".into()),
            ],
        );
        for _ in 0..5 {
            let _ = run(&mut app, vec![]);
        }
        let form = app.session_form.as_ref().unwrap();
        assert_eq!(form.name, "alice");
        assert_eq!(form.host, "example");
    }

    #[test]
    fn session_mixed_paste_and_tab_burst_reaches_the_correct_fields() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        app.session_form = Some(SessionForm::default());
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |app: &mut App, events| {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                events,
                ..Default::default()
            };
            eframe::App::raw_input_hook(app, &ctx, &mut input);
            ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame))
        };
        let _ = run(&mut app, vec![]);
        let _ = run(&mut app, vec![]);
        let pos = session_click(&ctx, 96.0);
        let pointer = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let key = |pressed| egui::Event::Key {
            key: Key::Tab,
            physical_key: Some(Key::Tab),
            pressed,
            repeat: false,
            modifiers: Default::default(),
        };
        let _ = run(
            &mut app,
            vec![egui::Event::PointerMoved(pos), pointer(true)],
        );
        let _ = run(&mut app, vec![pointer(false)]);
        let _ = run(
            &mut app,
            vec![
                egui::Event::Paste("alice".into()),
                key(true),
                key(false),
                egui::Event::Paste("example".into()),
            ],
        );
        for _ in 0..5 {
            let _ = run(&mut app, vec![]);
        }
        let form = app.session_form.as_ref().unwrap();
        assert_eq!(form.name, "alice");
        assert_eq!(form.host, "example");
    }

    #[test]
    fn session_navigation_queue_preserves_mixed_input_and_leaves_terminal_untouched() {
        let mut app = app(SessionStore::in_memory().unwrap());
        let ctx = egui::Context::default();
        let key = |key, pressed| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: Default::default(),
        };
        app.session_form = Some(SessionForm::default());
        let burst = vec![
            key(Key::Tab, true),
            key(Key::Tab, false),
            key(Key::Tab, true),
            key(Key::Tab, false),
        ];
        let mut first = egui::RawInput {
            events: burst.clone(),
            ..Default::default()
        };
        eframe::App::raw_input_hook(&mut app, &ctx, &mut first);
        assert_eq!(first.events, burst[..2]);
        let mut mixed = egui::RawInput {
            events: vec![egui::Event::Text("x".into())],
            ..Default::default()
        };
        eframe::App::raw_input_hook(&mut app, &ctx, &mut mixed);
        assert_eq!(mixed.events, burst[2..]);
        let mut next = egui::RawInput::default();
        eframe::App::raw_input_hook(&mut app, &ctx, &mut next);
        assert_eq!(next.events, vec![egui::Event::Text("x".into())]);
        assert!(app.session_navigation.is_empty());
        let mut first = egui::RawInput {
            events: burst.clone(),
            ..Default::default()
        };
        eframe::App::raw_input_hook(&mut app, &ctx, &mut first);
        let mut clipboard = egui::RawInput {
            events: vec![egui::Event::Paste("pasted".into())],
            ..Default::default()
        };
        eframe::App::raw_input_hook(&mut app, &ctx, &mut clipboard);
        assert_eq!(clipboard.events, burst[2..]);
        let mut next = egui::RawInput::default();
        eframe::App::raw_input_hook(&mut app, &ctx, &mut next);
        assert_eq!(next.events, vec![egui::Event::Paste("pasted".into())]);
        assert!(app.session_navigation.is_empty());
        app.session_form = None;
        let mut terminal = egui::RawInput {
            events: burst.clone(),
            ..Default::default()
        };
        eframe::App::raw_input_hook(&mut app, &ctx, &mut terminal);
        assert_eq!(terminal.events, burst);
        assert!(app.session_navigation.is_empty());
    }

    #[test]
    fn deferred_session_paste_keeps_its_shortcut_when_terminal_takes_focus() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.session_form = Some(SessionForm::default());
        let ctx = egui::Context::default();
        let shortcut = egui_winit::ClipboardShortcut {
            cut: false,
            paste: true,
            key: Key::V,
            modifiers: egui::Modifiers::CTRL,
        };
        ctx.data_mut(|data| {
            data.insert_temp(
                egui::Id::new(("xxterm-clipboard-shortcuts", egui::ViewportId::ROOT)),
                vec![shortcut],
            )
        });
        let mut input = egui::RawInput {
            modifiers: egui::Modifiers::CTRL,
            events: vec![
                egui::Event::Key {
                    key: Key::Tab,
                    physical_key: Some(Key::Tab),
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Paste("pasted".into()),
            ],
            ..Default::default()
        };
        eframe::App::raw_input_hook(&mut app, &ctx, &mut input);
        assert_eq!(input.events.len(), 1);
        assert!(matches!(
            input.events[0],
            egui::Event::Key { key: Key::Tab, .. }
        ));
        let delivered = ctx
            .data_mut(|data| {
                data.remove_temp::<Vec<egui_winit::ClipboardShortcut>>(clipboard_shortcuts_id())
            })
            .unwrap();
        assert!(delivered.is_empty());

        app.session_form = None;
        let mut next = egui::RawInput::default();
        eframe::App::raw_input_hook(&mut app, &ctx, &mut next);
        assert_eq!(next.events, vec![egui::Event::Paste("pasted".into())]);
        let delivered = ctx
            .data_mut(|data| {
                data.remove_temp::<Vec<egui_winit::ClipboardShortcut>>(clipboard_shortcuts_id())
            })
            .unwrap();
        assert_eq!(delivered.len(), 1);
        assert!(delivered[0].paste);
        assert_eq!(delivered[0].key, Key::V);
        assert_eq!(delivered[0].modifiers, egui::Modifiers::CTRL);
    }

    #[test]
    fn session_keyboard_burst_preserves_navigation_order() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        app.session_form = Some(SessionForm::default());
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |app: &mut App, events| {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                events,
                ..Default::default()
            };
            eframe::App::raw_input_hook(app, &ctx, &mut input);
            ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame))
        };
        let _ = run(&mut app, vec![]);
        let _ = run(&mut app, vec![]);
        let pos = session_click(&ctx, 96.0);
        let pointer = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let key = |key, pressed| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: Default::default(),
        };
        let _ = run(
            &mut app,
            vec![egui::Event::PointerMoved(pos), pointer(true)],
        );
        let _ = run(&mut app, vec![pointer(false)]);
        let mut burst = Vec::new();
        for _ in 0..4 {
            burst.extend([key(Key::Tab, true), key(Key::Tab, false)]);
        }
        burst.extend([key(Key::ArrowDown, true), key(Key::ArrowDown, false)]);
        let _ = run(&mut app, burst);
        for _ in 0..8 {
            let _ = run(&mut app, vec![]);
        }
        assert_eq!(app.session_form.as_ref().unwrap().auth, "key");
    }

    #[test]
    fn session_auth_is_reachable_by_tab_and_changes_with_arrow() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        app.session_form = Some(SessionForm::default());
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(&mut app, ctx, &mut frame),
            )
        };
        let _ = run(vec![]);
        let _ = run(vec![]);
        let pos = session_click(&ctx, 96.0);
        let pointer = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let key = |key, pressed| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: Default::default(),
        };
        let _ = run(vec![egui::Event::PointerMoved(pos), pointer(true)]);
        let _ = run(vec![pointer(false)]);
        for _ in 0..4 {
            let _ = run(vec![key(Key::Tab, true)]);
            let _ = run(vec![key(Key::Tab, false)]);
        }
        let focused = ctx.memory(|memory| memory.focused());
        let _ = run(vec![key(Key::ArrowDown, true)]);
        let _ = run(vec![key(Key::ArrowDown, false)]);
        assert_eq!(
            ctx.memory(|memory| memory.focused()),
            focused,
            "arrow navigation should keep focus on the selector"
        );
        let _ = run(vec![key(Key::ArrowDown, true)]);
        let _ = run(vec![key(Key::ArrowDown, false)]);
        let _ = run(vec![key(Key::ArrowUp, true)]);
        let _ = run(vec![key(Key::ArrowUp, false)]);
        assert_eq!(app.session_form.as_ref().unwrap().auth, "key");
    }

    #[test]
    fn session_jump_and_group_menus_accept_keyboard_selection() {
        let store = SessionStore::in_memory().unwrap();
        let jump = store
            .create_session(CreateSessionInput {
                name: "Jump".into(),
                host: "example".into(),
                port: 22,
                username: "user".into(),
                auth_method: "agent".into(),
                agent_forwarding: false,
                private_key_path: None,
                jump_host_session_id: None,
                startup_command: None,
                group_id: None,
            })
            .unwrap();
        let mut app = app(store);
        app.sessions.push(jump.clone());
        app.requested_font = app.settings.font_family.clone();
        app.session_form = Some(SessionForm::default());
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |app: &mut App, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut frame),
            )
        };
        let _ = run(&mut app, vec![]);
        let _ = run(&mut app, vec![]);
        let pointer = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let key = |key, pressed| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: Default::default(),
        };
        let jump_pos = session_click(&ctx, 480.0);
        let _ = run(
            &mut app,
            vec![egui::Event::PointerMoved(jump_pos), pointer(jump_pos, true)],
        );
        let _ = run(&mut app, vec![pointer(jump_pos, false)]);
        let _ = run(&mut app, vec![key(Key::ArrowDown, true)]);
        let _ = run(&mut app, vec![key(Key::ArrowDown, false)]);
        let _ = run(&mut app, vec![key(Key::Enter, true)]);
        let _ = run(&mut app, vec![key(Key::Enter, false)]);
        assert_eq!(app.session_form.as_ref().unwrap().jump, Some(jump.id));
        let group_pos = session_click(&ctx, 544.0);
        let _ = run(
            &mut app,
            vec![
                egui::Event::PointerMoved(group_pos),
                pointer(group_pos, true),
            ],
        );
        let _ = run(&mut app, vec![pointer(group_pos, false)]);
        let _ = run(&mut app, vec![key(Key::End, true)]);
        let _ = run(&mut app, vec![key(Key::End, false)]);
        let _ = run(&mut app, vec![key(Key::Enter, true)]);
        let _ = run(&mut app, vec![key(Key::Enter, false)]);
        assert!(app.session_form.as_ref().unwrap().adding_group);
    }

    #[test]
    fn escape_cancels_session_combo_without_closing_editor() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        app.session_form = Some(SessionForm::default());
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |app: &mut App, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut frame),
            )
        };
        let _ = run(&mut app, vec![]);
        let _ = run(&mut app, vec![]);
        let pos = session_click(&ctx, 288.0);
        let pointer = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = run(
            &mut app,
            vec![egui::Event::PointerMoved(pos), pointer(true)],
        );
        let _ = run(&mut app, vec![pointer(false)]);
        let _ = run(&mut app, vec![]);
        let key = |key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        let _ = run(&mut app, vec![key(Key::ArrowDown)]);
        let _ = run(&mut app, vec![key(Key::Escape)]);
        assert_eq!(app.session_form.as_ref().unwrap().auth, "password");
        assert!(!egui::Popup::is_any_open(&ctx));
    }

    #[test]
    fn session_auth_menu_accepts_keyboard_selection() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        app.session_form = Some(SessionForm::default());
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(&mut app, ctx, &mut frame),
            )
        };
        let _ = run(vec![]);
        let _ = run(vec![]);
        let pos = session_click(&ctx, 288.0);
        let pointer = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = run(vec![egui::Event::PointerMoved(pos), pointer(true)]);
        let _ = run(vec![pointer(false)]);
        let _ = run(vec![]);
        let key = |key, pressed| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: Default::default(),
        };
        let _ = run(vec![key(Key::ArrowDown, true)]);
        let _ = run(vec![key(Key::ArrowDown, false)]);
        let _ = run(vec![key(Key::Enter, true)]);
        let _ = run(vec![key(Key::Enter, false)]);
        assert_eq!(app.session_form.as_ref().unwrap().auth, "key");
        assert!(!egui::Popup::is_any_open(&ctx));
    }

    #[test]
    fn session_editor_auth_menu_opens_inside_modal() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        let mut form = SessionForm::default();
        form.name = "Sample name".into();
        app.session_form = Some(form);
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(&mut app, ctx, &mut frame),
            )
        };
        let _ = run(vec![]);
        let _ = run(vec![]);
        let pos = session_click(&ctx, 288.0);
        let pointer = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = run(vec![egui::Event::PointerMoved(pos), pointer(true)]);
        let _ = run(vec![pointer(false)]);
        let mut output = run(vec![]);
        for _ in 0..90 {
            output = run(vec![]);
        }
        assert!(
            egui::Popup::is_any_open(&ctx),
            "authentication menu should remain open"
        );
        for value in [
            "Sample name",
            "22",
            "e.g. tmux attach",
            "None",
            "Private Key",
        ] {
            let job = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.job.text == value => {
                        Some(&text.galley.job)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing field or option {value}"));
            assert_eq!(
                job.sections[0].format.font_id,
                FontId::monospace(13.0),
                "{value}"
            );
        }
        let key_pos = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == "Private Key" => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("authentication options should be painted");
        let key_pointer = |pressed| egui::Event::PointerButton {
            pos: key_pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = run(vec![egui::Event::PointerMoved(key_pos), key_pointer(true)]);
        let _ = run(vec![key_pointer(false)]);
        assert_eq!(app.session_form.as_ref().unwrap().auth, "key");
    }

    #[test]
    fn session_editor_is_centered_and_escape_closes_it() {
        let mut app = app(SessionStore::in_memory().unwrap());
        assert_eq!(SessionForm::default().auth, "password");
        app.requested_font = app.settings.font_family.clone();
        app.session_form = Some(SessionForm::default());
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |app: &mut App, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut frame),
            )
        };
        let _ = run(&mut app, vec![]);
        let _ = run(&mut app, vec![]);
        let rect = ctx
            .memory(|memory| memory.area_rect(egui::Id::new("session_editor")))
            .unwrap();
        assert!((rect.center().x - 550.0).abs() < 2.0, "{rect:?}");
        assert!((rect.center().y - 350.0).abs() < 2.0, "{rect:?}");
        assert!((rect.width() - 500.0).abs() < 3.0, "{rect:?}");
        assert!((560.0..=669.0).contains(&rect.height()), "{rect:?}");
        app.session_form.as_mut().unwrap().name = "draft".into();
        let background = Pos2::new(230.0, 50.0);
        let pointer = |pressed| egui::Event::PointerButton {
            pos: background,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = run(
            &mut app,
            vec![egui::Event::PointerMoved(background), pointer(true)],
        );
        let _ = run(&mut app, vec![pointer(false)]);
        assert_eq!(app.session_form.as_ref().unwrap().name, "draft");
        let _ = run(
            &mut app,
            vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: Some(Key::Escape),
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert!(app.session_form.is_none());
    }

    #[test]
    fn private_key_picker_updates_the_open_form_without_saving() {
        let mut app = app(SessionStore::in_memory().unwrap());
        let ctx = egui::Context::default();
        app.session_form = Some(SessionForm::default());
        app.start_worker(&ctx, true, || {
            WorkerResult::PrivateKeyPicker(Some("chosen-key".into()))
        });
        wait_workers(&mut app, &ctx);
        assert_eq!(app.session_form.as_ref().unwrap().key_path, "chosen-key");
        assert!(app
            .store
            .as_ref()
            .unwrap()
            .list_sessions()
            .unwrap()
            .is_empty());
        app.busy = Some(9);
        app.busy_cancellable = true;
        app.cancel_worker();
        app.worker_tx
            .send(WorkerMessage {
                id: 9,
                result: WorkerResult::PrivateKeyPicker(Some("stale-key".into())),
            })
            .unwrap();
        app.poll_worker(&ctx);
        assert_eq!(app.session_form.as_ref().unwrap().key_path, "chosen-key");
    }

    #[test]
    fn session_modal_yields_input_to_master_password_prompt() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.requested_font = app.settings.font_family.clone();
        let mut form = SessionForm::default();
        form.name = "host".into();
        form.host = "example.test".into();
        form.username = "user".into();
        form.secret = "secret".into();
        app.session_form = Some(form);
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = |app: &mut App| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut frame),
            )
        };
        let _ = run(&mut app);
        let _ = run(&mut app);
        assert!(ctx.memory(|memory| memory.top_modal_layer()).is_some());
        app.save_session();
        assert!(matches!(
            app.pending_master,
            Some(PendingMaster::Save { setup: true })
        ));
        let _ = run(&mut app);
        let _ = run(&mut app);
        assert_eq!(
            ctx.memory(|memory| memory.top_modal_layer()),
            Some(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("Master Password")
            ))
        );
        app.pending_master = None;
        let _ = run(&mut app);
        let _ = run(&mut app);
        assert!(ctx.memory(|memory| memory.top_modal_layer()).is_some());
        assert!(app.session_form.is_some());
    }

    #[test]
    fn session_editor_allows_an_unset_private_key_like_the_reference() {
        let mut app = app(SessionStore::in_memory().unwrap());
        let mut form = SessionForm::default();
        form.name = "host".into();
        form.host = "example.test".into();
        form.username = "user".into();
        form.auth = "key".into();
        app.session_form = Some(form);
        app.save_session();
        assert!(app.error.is_none());
        assert!(app.session_form.is_none());
        let sessions = app.store.as_ref().unwrap().list_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].auth_method, "key");
        assert!(sessions[0].private_key_path.is_none());
    }

    #[test]
    fn session_form_stores_credentials_and_deletes_them_with_session() {
        let mut app = app(SessionStore::in_memory().unwrap());
        let mut form = SessionForm::default();
        form.name = "example".into();
        form.host = "example.test".into();
        form.username = "tester".into();
        form.auth = "password".into();
        form.secret = "test-secret".into();
        app.session_form = Some(form);
        app.save_session();
        assert!(matches!(
            app.pending_master,
            Some(PendingMaster::Save { setup: true })
        ));
        assert!(app.sessions.is_empty());
        let ctx = egui::Context::default();
        app.master_input = "test-master".into();
        app.submit_master(app.pending_master.unwrap(), &ctx);
        assert!(app.busy.is_some());
        wait_workers(&mut app, &ctx);
        assert!(app.session_form.is_none());
        assert_eq!(app.sessions.len(), 1);
        let id = app.sessions[0].id;
        assert_eq!(
            crypto::get_encrypted_password(app.store.as_ref().unwrap(), &app.master, id).unwrap(),
            "test-secret"
        );
        let mut edited = SessionForm::from(&app.sessions[0]);
        edited.name = "renamed".into();
        app.session_form = Some(edited);
        app.save_session();
        assert_eq!(app.sessions[0].name, "renamed");
        assert_eq!(
            crypto::get_encrypted_password(app.store.as_ref().unwrap(), &app.master, id).unwrap(),
            "test-secret"
        );
        app.remove_session(id);
        assert!(app.sessions.is_empty());
        assert!(app
            .store
            .as_ref()
            .unwrap()
            .get_setting(&format!("encrypted_pwd_{id}"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn first_launch_imports_copy_and_does_not_rewrite_original() {
        let temp = tempfile::tempdir().unwrap();
        let original_dir = temp.path().join(".config/xxterm");
        std::fs::create_dir_all(&original_dir).unwrap();
        let original = SessionStore::open(original_dir.join("xxterm.db")).unwrap();
        original.set_setting("font_size", "17").unwrap();
        let native = open_native_store_at(temp.path()).unwrap();
        assert_eq!(
            native.get_setting("font_size").unwrap().as_deref(),
            Some("17")
        );
        native.set_setting("font_size", "20").unwrap();
        assert_eq!(
            original.get_setting("font_size").unwrap().as_deref(),
            Some("17")
        );
    }

    #[test]
    fn encrypted_key_prompts_and_can_save_passphrase() {
        let temp = tempfile::tempdir().unwrap();
        let key =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();
        let encrypted = key.encrypt(&mut rand::rng(), "key-secret").unwrap();
        let encoded = encrypted
            .to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .unwrap();
        let path = temp.path().join("encrypted-key");
        std::fs::write(&path, encoded.as_bytes()).unwrap();
        let mut app = app(SessionStore::in_memory().unwrap());
        let session = app
            .store
            .as_ref()
            .unwrap()
            .create_session(CreateSessionInput {
                name: "encrypted".into(),
                host: "127.0.0.1".into(),
                port: 9,
                username: "test".into(),
                auth_method: "key".into(),
                agent_forwarding: false,
                private_key_path: Some(path.to_string_lossy().into_owned()),
                jump_host_session_id: None,
                startup_command: None,
                group_id: None,
            })
            .unwrap();
        app.refresh_sessions();
        let ctx = egui::Context::default();
        app.connect_session(session.id, &ctx);
        wait_workers(&mut app, &ctx);
        assert!(app.key_prompt.is_some());
        app.key_prompt.as_mut().unwrap().input = "wrong".into();
        app.submit_key_prompt(&ctx);
        wait_workers(&mut app, &ctx);
        assert!(app.error.is_some());
        app.error = None;
        let prompt = app.key_prompt.as_mut().unwrap();
        prompt.input = "key-secret".into();
        prompt.save = true;
        app.submit_key_prompt(&ctx);
        wait_workers(&mut app, &ctx);
        assert!(matches!(
            app.pending_master,
            Some(PendingMaster::SaveKey { setup: true })
        ));
        app.master_input = "master".into();
        app.submit_master(app.pending_master.unwrap(), &ctx);
        wait_workers(&mut app, &ctx);
        assert!(app.key_prompt.is_none());
        assert_eq!(
            crypto::get_encrypted_key_passphrase(
                app.store.as_ref().unwrap(),
                &app.master,
                session.id
            )
            .unwrap(),
            "key-secret"
        );
        assert_eq!(app.tabs.len(), 1);
    }

    #[test]
    fn blocked_terminal_bounds_pending_input() {
        let mut view = tab("blocked");
        for _ in 0..5000 {
            view.queue(vec![1]);
        }
        assert_eq!(view.pending_input.len(), 4096);
        assert_eq!(view.pending_bytes, 4096);
        assert!(view.error.is_some());
        let mut view = tab("large paste");
        view.queue(vec![0; 16 * 1024 * 1024 + 1]);
        assert!(view.pending_input.is_empty());
        assert!(view.error.is_some());
        let data = (0..150_000).map(|n| n as u8).collect::<Vec<_>>();
        view.queue(data.clone());
        assert_eq!(view.pending_input.len(), 3);
        assert_eq!(view.pending_input.make_contiguous().concat(), data);
    }

    fn tab(name: &str) -> TerminalView {
        let size = Size::new(80, 24);
        TerminalView {
            terminal: Terminal::new(size),
            transport: None,
            start_pending: false,
            source: TerminalSource::Local(Profiles::seeds().default_profile().clone()),
            label: name.into(),
            unseen: false,
            exited: false,
            close_requested: false,
            connection: None,
            session_id: None,
            forward_owner: 0,
            browser: None,
            size,
            pending_input: VecDeque::new(),
            pending_bytes: 0,
            error: None,
            mouse_button: MouseButton::None,
            mouse_motion: None,
            wheel: mouse::WheelTracker::default(),
            history_wheel: mouse::HistoryWheel::default(),
            selecting: false,
            last_selection_click: None,
            selection_press: None,
            selection_drag_pointer: None,
            selection_scroll_at: 0.0,
            scrollbar_drag_offset: None,
            pressed_link: None,
            focused: false,
            selection_flash_until: None,
            suppress_mouse_paste_until: None,
            cursor_epoch: std::time::Instant::now(),
            ime: keyboard::ImeState::default(),
            zoom: keyboard::Zoom::new(14),
        }
    }

    #[test]
    fn terminal_ascii_rows_share_the_pane_clip() {
        let mut view = tab("batch");
        let ctx = egui::Context::default();
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let frame = |view: &mut TerminalView| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0))),
                    focused: false,
                    ..Default::default()
                },
                |ctx| view.draw(ctx, false, &settings, scheme, false),
            )
        };
        let _ = frame(&mut view);
        view.terminal.advance(
            "0123456789 abcdefghijklmnopqrstuvwxyz\r\n"
                .repeat(30)
                .as_bytes(),
        );
        let output = frame(&mut view);
        let rows = output
            .shapes
            .iter()
            .filter(|shape| {
                matches!(&shape.shape,
            egui::Shape::Text(t) if t.galley.job.text.starts_with("0123456789"))
            })
            .count();
        assert_eq!(rows, 30);
        let batches = ctx.tessellate(output.shapes, output.pixels_per_point);
        assert!(
            batches.len() <= 3,
            "{} primitives for {rows} rows",
            batches.len()
        );
    }

    #[test]
    #[ignore = "manual CPU frame baseline; reports egui draw+tessellation, not GPU presentation"]
    fn benchmark_terminal_frame_cpu_with_50k_input_lines() {
        use std::fmt::Write as _;
        use std::time::{Duration, Instant};

        const LINES: usize = 50_000;
        const WARMUP: usize = 25;
        const SAMPLES: usize = 300;
        let background_workload = std::env::var_os("XXTERM_BENCH_BACKGROUND").is_some();
        let size = Size::new(128, 48);
        let mut terminal = tab("benchmark");
        terminal.size = size;
        terminal.terminal = Terminal::with_history(size, LINES);

        let mut transcript = String::with_capacity(LINES * 160);
        for line in 0..LINES {
            let color = 16 + (line * 37 % 216);
            if background_workload {
                let mut body = format!("{line:06} full-row color background workload");
                body.truncate(size.cols as usize);
                body.extend(std::iter::repeat(' ').take(size.cols as usize - body.len()));
                writeln!(transcript, "\x1b[48;5;{color}m{body}\x1b[0m\r").unwrap();
            } else {
                writeln!(
                    transcript,
                    "\x1b[38;5;{color}m{line:06} tmux window output 0123456789 abcdefghijklmnopqrstuvwxyz 0123456789\x1b[0m\r"
                )
                .unwrap();
            }
        }
        terminal.terminal.advance(transcript.as_bytes());
        terminal.terminal.term.scroll_display(Scroll::Top);

        let ctx = egui::Context::default();
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 700.0));
        let run_frame = |terminal: &mut TerminalView| {
            let full = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    focused: false,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, false, &settings, scheme, false),
            );
            ctx.tessellate(full.shapes, full.pixels_per_point).len()
        };

        let mut primitive_count = 0;
        for _ in 0..WARMUP {
            primitive_count = run_frame(&mut terminal);
        }
        let mut samples = Vec::<Duration>::with_capacity(SAMPLES);
        for _ in 0..SAMPLES {
            let start = Instant::now();
            primitive_count = run_frame(&mut terminal);
            samples.push(start.elapsed());
        }
        samples.sort_unstable();
        let percentile_us = |percentile: usize| {
            let index = (samples.len() - 1) * percentile / 100;
            samples[index].as_micros()
        };
        eprintln!(
            "XXTERM_FRAME_BENCH {{\"scope\":\"egui draw + tessellation; excludes wgpu submit/present\",\"scenario\":\"{}\",\"os\":\"Windows\",\"window_px\":[1100,700],\"input_lines\":{LINES},\"scrollback_lines\":{},\"warmup_frames\":{WARMUP},\"samples\":{SAMPLES},\"primitives\":{primitive_count},\"p50_us\":{},\"p95_us\":{},\"p99_us\":{}}}",
            if background_workload { "background" } else { "foreground" },
            terminal.terminal.term.grid().history_size(),
            percentile_us(50),
            percentile_us(95),
            percentile_us(99),
        );
    }

    #[test]
    fn terminal_reports_focus_mode_activation_and_focus_transitions() {
        let ctx = egui::Context::default();
        let mut terminal = tab("focus");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, allow_input, focused, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    focused,
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, allow_input, &settings, scheme, false),
            )
        };
        let _ = run(&mut terminal, true, true, vec![]);
        assert!(terminal.focused);
        assert!(terminal.pending_input.is_empty());
        terminal.terminal.advance(b"\x1b[?1004h");
        terminal.poll(&ctx, true);
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"\x1b[I");
        let _ = run(
            &mut terminal,
            true,
            false,
            vec![egui::Event::WindowFocused(false)],
        );
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"\x1b[O");
        let _ = run(
            &mut terminal,
            true,
            true,
            vec![egui::Event::WindowFocused(true)],
        );
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"\x1b[I");
        let _ = run(
            &mut terminal,
            true,
            true,
            vec![
                egui::Event::WindowFocused(false),
                egui::Event::WindowFocused(true),
            ],
        );
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"\x1b[O");
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"\x1b[I");
        let _ = run(&mut terminal, false, true, vec![]);
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"\x1b[O");
        let _ = run(&mut terminal, true, true, vec![]);
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"\x1b[I");
        terminal.set_terminal_focus(false);
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"\x1b[O");
        terminal.terminal.advance(b"\x1b[?1004l");
        terminal.poll(&ctx, false);
        terminal.set_terminal_focus(true);
        assert!(terminal.pending_input.is_empty());
        terminal
            .terminal
            .advance(b"\x1b[?1004h\x1b[?1004l\x1b[?1004h");
        terminal.poll(&ctx, true);
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"\x1b[I");
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"\x1b[I");
        assert!(terminal.pending_input.is_empty());
    }

    #[test]
    fn terminal_steady_cursor_remains_visible_during_blink_off_phase() {
        let ctx = egui::Context::default();
        let mut terminal = tab("cursor");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let cursor_color = scheme.terminal("cursor", scheme.foreground());
        let draw = |terminal: &mut TerminalView| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    focused: true,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let _ = draw(&mut terminal);
        assert!(terminal.focused);
        let has_cursor = |output: &egui::FullOutput| {
            output.shapes.iter().any(|shape| match &shape.shape {
                egui::Shape::Rect(rect) => {
                    rect.fill == cursor_color
                        && rect.rect.width() < 30.0
                        && rect.rect.height() < 40.0
                }
                _ => false,
            })
        };
        terminal.terminal.advance(b"\x1b[2 q");
        terminal.cursor_epoch = std::time::Instant::now() - std::time::Duration::from_millis(650);
        assert!(
            has_cursor(&draw(&mut terminal)),
            "steady cursor must remain visible"
        );
        terminal.terminal.advance(b"\x1b[1 q");
        terminal.cursor_epoch = std::time::Instant::now() - std::time::Duration::from_millis(650);
        assert!(
            !has_cursor(&draw(&mut terminal)),
            "blinking cursor must hide in its off phase"
        );
        terminal.queue_user_input(b"x".to_vec());
        assert!(
            has_cursor(&draw(&mut terminal)),
            "typing should immediately reveal the cursor"
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires WSL, tmux and a working Windows ConPTY"]
    fn real_tmux_observes_terminal_focus_transitions() {
        use std::process::Command;
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

        let socket = format!(
            "xxterm-focus-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis()
        );
        struct Server(String);
        impl Drop for Server {
            fn drop(&mut self) {
                let _ = Command::new("wsl.exe")
                    .args(["-e", "tmux", "-L", &self.0, "kill-server"])
                    .output();
                let _ = Command::new("wsl.exe")
                    .args(["-e", "rm", "-f", "--", &format!("/tmp/{}.conf", self.0)])
                    .output();
            }
        }
        let _server = Server(socket.clone());
        let tmux = |arguments: &[&str]| {
            Command::new("wsl.exe")
                .args(["-e", "tmux", "-L", &socket])
                .args(arguments)
                .output()
                .unwrap()
        };
        let ctx = egui::Context::default();
        let mut terminal = tab("real tmux focus");
        terminal.transport = Some(TerminalTransport::Local(
            LocalPty::spawn("wsl.exe", terminal.size, || {}).unwrap(),
        ));
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, focused: bool, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    focused,
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let _ = run(&mut terminal, true, vec![]);
        terminal.queue(format!("printf 'set -g focus-events on\\n' > /tmp/{socket}.conf; tmux -L {socket} -f /tmp/{socket}.conf new-session -s probe\r").into_bytes());
        terminal.flush_input();
        let wait_for = |stage: &str,
                        terminal: &mut TerminalView,
                        predicate: &mut dyn FnMut(&TerminalView) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < deadline {
                terminal.poll(&ctx, true);
                if predicate(terminal) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            panic!(
                "timed out waiting for tmux {stage}; mode={:?}, focused={}, pending={:?}",
                terminal.terminal.term.mode(),
                terminal.focused,
                terminal.pending_input
            );
        };
        wait_for("attachment", &mut terminal, &mut |_| {
            let output = tmux(&["list-clients"]);
            output.status.success() && !output.stdout.is_empty()
        });
        let focused_flag = || {
            let output = tmux(&["list-clients", "-F", "#{client_flags}"]);
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .split([',', '\n'])
                    .any(|flag| flag.trim() == "focused")
        };
        wait_for("focus reporting enabled", &mut terminal, &mut |terminal| {
            terminal
                .terminal
                .term
                .mode()
                .contains(TermMode::FOCUS_IN_OUT)
                && focused_flag()
        });
        let _ = run(
            &mut terminal,
            false,
            vec![egui::Event::WindowFocused(false)],
        );
        wait_for("focus out", &mut terminal, &mut |_| !focused_flag());
        let _ = run(&mut terminal, true, vec![egui::Event::WindowFocused(true)]);
        wait_for("focus in", &mut terminal, &mut |_| focused_flag());
    }

    #[test]
    #[ignore = "requires XXTERM_REAL_SSH_ALIAS, tmux, Python, less, nano and seq on the authorized host"]
    fn real_ssh_tmux_interactive_workflows() {
        use std::process::Command;
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
        use xxterm::ssh::Authentication;

        let alias = std::env::var("XXTERM_REAL_SSH_ALIAS").expect("set XXTERM_REAL_SSH_ALIAS");
        let config = Command::new("ssh").args(["-G", &alias]).output().unwrap();
        assert!(config.status.success());
        let config = String::from_utf8(config.stdout).unwrap();
        let field = |key: &str| {
            config
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap()
                .trim()
                .to_owned()
        };
        let spec = ConnectionSpec {
            name: alias.clone(),
            host: field("hostname "),
            port: field("port ").parse().unwrap(),
            username: field("user "),
            auth: Authentication::Key {
                path: field("identityfile ").into(),
                passphrase: None,
            },
            agent_forwarding: false,
            host_key: HostKeyPolicy::KnownHosts,
            startup_command: None,
        };
        let socket = format!(
            "xxterm-focus-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis()
        );
        let nested_socket = format!("{socket}-inner");
        struct Server {
            alias: String,
            socket: String,
            nested_socket: String,
        }
        impl Drop for Server {
            fn drop(&mut self) {
                for socket in [&self.nested_socket, &self.socket] {
                    let command = format!("tmux -L {socket} kill-server");
                    let _ = Command::new("ssh")
                        .args(["-o", "BatchMode=yes", &self.alias, &command])
                        .output();
                }
            }
        }
        let _server = Server {
            alias: alias.clone(),
            socket: socket.clone(),
            nested_socket: nested_socket.clone(),
        };
        let ctx = egui::Context::default();
        let mut terminal = tab("remote tmux focus");
        terminal.transport = Some(TerminalTransport::Ssh(SshPty::spawn(
            vec![spec],
            terminal.size,
            || {},
        )));
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, focused: bool, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    focused,
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let _ = run(&mut terminal, true, vec![]);
        let remote = |arguments: &str| {
            let command = format!("tmux -L {socket} {arguments}");
            Command::new("ssh")
                .args(["-o", "BatchMode=yes", &alias, &command])
                .output()
                .unwrap()
        };
        let wait_for = |stage: &str,
                        terminal: &mut TerminalView,
                        predicate: &mut dyn FnMut(&TerminalView) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < deadline {
                terminal.poll(&ctx, true);
                assert!(!terminal.exited, "SSH terminal exited at {stage}");
                if predicate(terminal) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            panic!(
                "timed out waiting for remote tmux {stage}; mode={:?}, focused={}",
                terminal.terminal.term.mode(),
                terminal.focused
            );
        };
        wait_for("connection", &mut terminal, &mut |terminal| {
            terminal.connection.is_some()
        });
        wait_for("SFTP listing", &mut terminal, &mut |terminal| {
            terminal
                .browser
                .as_ref()
                .is_some_and(|browser| !browser.is_busy())
        });
        {
            let browser = terminal.browser.as_mut().unwrap();
            let sizing_ctx = egui::Context::default();
            for _ in 0..30 {
                let mut width = 0.0;
                let _ = sizing_ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            Pos2::ZERO,
                            Vec2::new(1100.0, 700.0),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        width = show_sidebar(ctx, false, false, scheme.background(), |ui| {
                            draw_file_browser(ui, browser, None, scheme);
                        })
                        .rect
                        .width();
                    },
                );
                assert!(
                    (width - 240.0).abs() < 1.0,
                    "SFTP controls changed sidebar width to {width}"
                );
            }
            let browser = &mut Browser::new(terminal.connection.as_ref().unwrap().clone(), || {});
            let browser_ctx = egui::Context::default();
            let draw = |browser: &mut Browser, events| {
                browser_ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(260.0, 600.0))),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let _ = draw_file_browser(ui, browser, None, scheme);
                        });
                    },
                )
            };
            let _ = draw(browser, vec![]);
            let pos = Pos2::new(100.0, 300.0);
            let _ = draw(
                browser,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Secondary,
                        pressed: true,
                        modifiers: Default::default(),
                    },
                ],
            );
            let _ = draw(
                browser,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Secondary,
                    pressed: false,
                    modifiers: Default::default(),
                }],
            );
            let output = draw(browser, vec![]);
            let label = if browser.show_hidden() {
                "Hide Hidden Files"
            } else {
                "Show Hidden Files"
            };
            let target = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.job.text == label => {
                        Some(text.pos + text.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .expect("background menu must offer hidden-files toggle");
            let was_hidden = browser.show_hidden();
            let _ = draw(
                browser,
                vec![
                    egui::Event::PointerMoved(target),
                    egui::Event::PointerButton {
                        pos: target,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: Default::default(),
                    },
                ],
            );
            let _ = draw(
                browser,
                vec![egui::Event::PointerButton {
                    pos: target,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                }],
            );
            assert_ne!(
                browser.show_hidden(),
                was_hidden,
                "hidden-files context menu must toggle the setting"
            );
        }
        terminal
            .queue(format!("tmux -L {socket} -f /dev/null new-session -s probe\r").into_bytes());
        terminal.flush_input();
        wait_for("attachment", &mut terminal, &mut |_| {
            let output = remote("list-clients");
            output.status.success() && !output.stdout.is_empty()
        });
        let enabled = remote("set-option -g focus-events on");
        assert!(
            enabled.status.success(),
            "{}",
            String::from_utf8_lossy(&enabled.stderr)
        );
        let focused_flag = || {
            let output = remote("list-clients -F '#{client_flags}'");
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .split([',', '\n'])
                    .any(|flag| flag.trim() == "focused")
        };
        wait_for("focus reporting enabled", &mut terminal, &mut |terminal| {
            terminal
                .terminal
                .term
                .mode()
                .contains(TermMode::FOCUS_IN_OUT)
                && focused_flag()
        });
        let _ = run(
            &mut terminal,
            false,
            vec![egui::Event::WindowFocused(false)],
        );
        wait_for("focus out", &mut terminal, &mut |_| !focused_flag());
        let _ = run(&mut terminal, true, vec![egui::Event::WindowFocused(true)]);
        wait_for("focus in", &mut terminal, &mut |_| focused_flag());

        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 400.0))),
                ..Default::default()
            },
            |ctx| terminal.draw(ctx, true, &settings, scheme, false),
        );
        let expected_size = format!("{}x{}", terminal.size.cols, terminal.size.rows);
        wait_for("client resize", &mut terminal, &mut |_| {
            let output = remote("list-clients -F '#{client_width}x#{client_height}'");
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).trim() == expected_size
        });
        let _ = run(&mut terminal, true, vec![]);

        for command in [
            "set-option -g set-clipboard on",
            "set-option -as terminal-features ',*:clipboard'",
            "set-buffer -w xxterm-ssh-clipboard-probe",
        ] {
            let output = remote(command);
            assert!(
                output.status.success(),
                "tmux command failed: {command}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut copies = 0;
        let mut settled = None;
        while Instant::now() < deadline {
            terminal.poll(&ctx, true);
            let commands = ctx.output_mut(|output| std::mem::take(&mut output.commands));
            copies += commands.iter().filter(|command| matches!(command, egui::OutputCommand::CopyText(text) if text == "xxterm-ssh-clipboard-probe")).count();
            if copies > 0 {
                let since = settled.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_millis(500) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            copies, 1,
            "tmux OSC 52 must produce exactly one clipboard write"
        );

        let prefix = egui::Event::Key {
            key: Key::B,
            physical_key: Some(Key::B),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                ctrl: true,
                ..Default::default()
            },
        };
        let _ = run(&mut terminal, true, vec![prefix.clone()]);
        let _ = run(&mut terminal, true, vec![egui::Event::Text("[".into())]);
        wait_for("keyboard copy mode", &mut terminal, &mut |_| {
            let output = remote("display-message -p -t probe '#{pane_in_mode}'");
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "1"
        });
        let _ = run(&mut terminal, true, vec![egui::Event::Text("q".into())]);
        wait_for("exit copy mode", &mut terminal, &mut |_| {
            let output = remote("display-message -p -t probe '#{pane_in_mode}'");
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "0"
        });
        let _ = run(&mut terminal, true, vec![prefix.clone()]);
        let _ = run(&mut terminal, true, vec![egui::Event::Text("d".into())]);
        wait_for("detach", &mut terminal, &mut |terminal| {
            let output = remote("list-clients");
            output.status.success()
                && output.stdout.is_empty()
                && !terminal.terminal.term.mode().contains(TermMode::ALT_SCREEN)
        });
        let attach = format!("tmux -L {socket} attach-session -t probe");
        let _ = run(&mut terminal, true, vec![egui::Event::Text(attach)]);
        let _ = run(
            &mut terminal,
            true,
            vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: Some(Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        wait_for("reattach", &mut terminal, &mut |_| {
            let output = remote("list-clients");
            output.status.success() && !output.stdout.is_empty()
        });

        use base64::{engine::general_purpose::STANDARD, Engine};
        let program = r#"import os,tty,termios,base64,select
old=termios.tcgetattr(0)
tty.setraw(0)
os.write(1,b'\x1b[?2004h\r\nXXPASTEREADY\r\n')
data=b''
while b'\x1b[201~' not in data:
 data+=os.read(0,4096)
if select.select([0],[],[],0.3)[0]:
 data+=os.read(0,4096)
os.write(1,b'\r\nXXPASTE'+base64.b64encode(data)+b'DONE\r\n')
os.write(1,b'XXKEYREADY\r\n')
keys=b''
while len(keys)<4:
 keys+=os.read(0,4-len(keys))
os.write(1,b'XXKEY'+base64.b64encode(keys)+b'DONE\r\n')
termios.tcsetattr(0,termios.TCSANOW,old)
os.write(1,b'\x1b[?2004l')
"#;
        let command = format!(
            "python3 -c \"exec(__import__('base64').b64decode('{}'))\"",
            STANDARD.encode(program)
        );
        let _ = run(&mut terminal, true, vec![egui::Event::Text(command)]);
        let _ = run(
            &mut terminal,
            true,
            vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: Some(Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        let screen_contains = |terminal: &TerminalView, needle: &str| {
            let grid = terminal.terminal.term.grid();
            let text: String = (0..terminal.size.rows as i32)
                .flat_map(|row| {
                    (0..terminal.size.cols as usize).map(move |col| {
                        grid[alacritty_terminal::index::Line(row)]
                            [alacritty_terminal::index::Column(col)]
                        .c
                    })
                })
                .collect();
            text.contains(needle)
        };
        wait_for("bracketed paste enabled", &mut terminal, &mut |terminal| {
            terminal
                .terminal
                .term
                .mode()
                .contains(TermMode::BRACKETED_PASTE)
                && screen_contains(terminal, "XXPASTEREADY")
        });
        let paste = "alpha\nβeta";
        let expected_paste =
            STANDARD.encode(keyboard::paste_bytes(paste, TermMode::BRACKETED_PASTE));
        let _ = run(&mut terminal, true, vec![egui::Event::Paste(paste.into())]);
        wait_for("bracketed paste delivery", &mut terminal, &mut |terminal| {
            screen_contains(terminal, &format!("XXPASTE{expected_paste}DONE"))
        });
        wait_for("modified key reader", &mut terminal, &mut |terminal| {
            screen_contains(terminal, "XXKEYREADY")
        });
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        let ctrl_alt = egui::Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        };
        for (key, modifiers) in [
            (Key::Minus, ctrl_shift),
            (Key::Num2, ctrl_shift),
            (Key::Num3, ctrl_alt),
        ] {
            let _ = run(
                &mut terminal,
                true,
                vec![egui::Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
            );
        }
        let expected_keys = STANDARD.encode(b"\x1f\0\x1b3");
        wait_for("modified key delivery", &mut terminal, &mut |terminal| {
            screen_contains(terminal, &format!("XXKEY{expected_keys}DONE"))
        });
        wait_for("paste peer exit", &mut terminal, &mut |_| {
            let output = remote("display-message -p -t probe '#{pane_current_command}'");
            output.status.success()
                && !String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .starts_with("python")
        });

        // Run a full-screen producer inside tmux while sending input through
        // the actual UI/SSH path. The program reports the bytes it received.
        let load_program = r#"import os,tty,termios,select,time,base64
old=termios.tcgetattr(0)
tty.setraw(0)
data=b''
during=False
try:
 for i in range(400):
  os.write(1,b'\x1b[H'+b'0123456789'*200+b'\r\nXXLOADBUSY')
  if select.select([0],[],[],0)[0]:
   data+=os.read(0,4096)
   during=True
  time.sleep(.003)
 if not data and select.select([0],[],[],3)[0]:
  data+=os.read(0,4096)
 os.write(1,b'\x1b[2J\x1b[HXXLOADEND'+(b'1:' if during else b'0:')+base64.b64encode(data)+b'DONE')
finally:
 termios.tcsetattr(0,termios.TCSANOW,old)
"#;
        let load_command = format!(
            "python3 -c \"exec(__import__('base64').b64decode('{}'))\"",
            STANDARD.encode(load_program)
        );
        let _ = run(&mut terminal, true, vec![egui::Event::Text(load_command)]);
        let _ = run(
            &mut terminal,
            true,
            vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: Some(Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        wait_for("sustained output", &mut terminal, &mut |terminal| {
            screen_contains(terminal, "XXLOADBUSY")
        });
        let _ = run(&mut terminal, true, vec![egui::Event::Text("k".into())]);
        let expected_load = format!("XXLOADEND1:{}DONE", STANDARD.encode(b"k"));
        wait_for(
            "input during sustained output",
            &mut terminal,
            &mut |terminal| screen_contains(terminal, &expected_load),
        );
        wait_for("output producer exit", &mut terminal, &mut |_| {
            let output = remote("display-message -p -t probe '#{pane_current_command}'");
            output.status.success()
                && !String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .starts_with("python")
        });

        // Exercise an actual full-screen program within the tmux pane. The
        // input comes from a pipe and LESSHISTFILE disables history writes.
        let _ = run(
            &mut terminal,
            true,
            vec![egui::Event::Text(
                "seq -f 'XXLESS%03g' 1 400 | LESS=-R LESSHISTFILE=- less".into(),
            )],
        );
        let enter = || egui::Event::Key {
            key: Key::Enter,
            physical_key: Some(Key::Enter),
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        let _ = run(&mut terminal, true, vec![enter()]);
        wait_for("less initial screen", &mut terminal, &mut |terminal| {
            screen_contains(terminal, "XXLESS001")
        });
        let _ = run(
            &mut terminal,
            true,
            vec![egui::Event::Text("/XXLESS250".into())],
        );
        let _ = run(&mut terminal, true, vec![enter()]);
        wait_for("less search", &mut terminal, &mut |terminal| {
            screen_contains(terminal, "XXLESS250") && screen_contains(terminal, "XXLESS251")
        });
        let _ = run(
            &mut terminal,
            true,
            vec![egui::Event::Key {
                key: Key::ArrowDown,
                physical_key: Some(Key::ArrowDown),
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        wait_for("less arrow navigation", &mut terminal, &mut |terminal| {
            let grid = terminal.terminal.term.grid();
            let top: String = (0..terminal.size.cols as usize)
                .map(|column| {
                    grid[alacritty_terminal::index::Line(0)]
                        [alacritty_terminal::index::Column(column)]
                    .c
                })
                .collect();
            top.contains("XXLESS251")
        });
        let _ = run(&mut terminal, true, vec![egui::Event::Text("q".into())]);
        wait_for("less exit", &mut terminal, &mut |_| {
            let output = remote("display-message -p -t probe '#{pane_current_command}'");
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() != "less"
        });

        // An unnamed buffer and explicit discard keep the server unchanged.
        let _ = run(
            &mut terminal,
            true,
            vec![egui::Event::Text("nano -I".into())],
        );
        let _ = run(&mut terminal, true, vec![enter()]);
        wait_for("nano start", &mut terminal, &mut |terminal| {
            let output = remote("display-message -p -t probe '#{pane_current_command}'");
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).trim() == "nano"
                && screen_contains(terminal, "GNU nano")
        });
        let _ = run(
            &mut terminal,
            true,
            vec![egui::Event::Text("xxterm nano test".into())],
        );
        wait_for("nano editing", &mut terminal, &mut |terminal| {
            screen_contains(terminal, "xxterm nano test")
        });
        let _ = run(
            &mut terminal,
            true,
            vec![egui::Event::Key {
                key: Key::X,
                physical_key: Some(Key::X),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    ctrl: true,
                    ..Default::default()
                },
            }],
        );
        wait_for("nano discard prompt", &mut terminal, &mut |terminal| {
            screen_contains(terminal, "Save modified buffer")
        });
        let _ = run(&mut terminal, true, vec![egui::Event::Text("n".into())]);
        wait_for("nano exit", &mut terminal, &mut |_| {
            let output = remote("display-message -p -t probe '#{pane_current_command}'");
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() != "nano"
        });

        let passthrough = remote("set-option -g allow-passthrough on");
        assert!(
            passthrough.status.success(),
            "{}",
            String::from_utf8_lossy(&passthrough.stderr)
        );
        let inner = |arguments: &str| {
            let command = format!("tmux -L {nested_socket} {arguments}");
            Command::new("ssh")
                .args(["-o", "BatchMode=yes", &alias, &command])
                .output()
                .unwrap()
        };
        let nested_command =
            format!("env -u TMUX tmux -L {nested_socket} -f /dev/null new-session -s nested");
        let _ = run(&mut terminal, true, vec![egui::Event::Text(nested_command)]);
        let _ = run(
            &mut terminal,
            true,
            vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: Some(Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        wait_for("nested tmux attachment", &mut terminal, &mut |_| {
            let output = inner("list-clients");
            output.status.success() && !output.stdout.is_empty()
        });
        for command in [
            "set-option -g set-clipboard on",
            "set-option -as terminal-features ',*:clipboard'",
            "set-buffer -w xxterm-nested-clipboard-probe",
        ] {
            let output = inner(command);
            assert!(
                output.status.success(),
                "nested tmux command failed: {command}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut copies = 0;
        let mut settled = None;
        while Instant::now() < deadline {
            terminal.poll(&ctx, true);
            let commands = ctx.output_mut(|output| std::mem::take(&mut output.commands));
            copies += commands.iter().filter(|command| matches!(command, egui::OutputCommand::CopyText(text) if text == "xxterm-nested-clipboard-probe")).count();
            if copies > 0 {
                let since = settled.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_millis(500) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            copies, 1,
            "nested tmux clipboard must produce exactly one copy"
        );
        let _ = run(&mut terminal, true, vec![prefix.clone()]);
        let _ = run(&mut terminal, true, vec![prefix]);
        let _ = run(&mut terminal, true, vec![egui::Event::Text("d".into())]);
        wait_for("nested detach", &mut terminal, &mut |_| {
            let output = inner("list-clients");
            let outer = remote("list-clients");
            output.status.success()
                && output.stdout.is_empty()
                && outer.status.success()
                && !outer.stdout.is_empty()
        });

        let enabled = remote("set-option -g mouse on");
        assert!(
            enabled.status.success(),
            "{}",
            String::from_utf8_lossy(&enabled.stderr)
        );
        let split = remote("split-window -h -t probe");
        assert!(
            split.status.success(),
            "{}",
            String::from_utf8_lossy(&split.stderr)
        );
        wait_for("mouse tracking", &mut terminal, &mut |terminal| {
            let mode = terminal.terminal.term.mode();
            mode.intersects(TermMode::MOUSE_MODE) && mode.contains(TermMode::SGR_MOUSE)
        });
        let font = FontId::monospace(settings.font_size as f32);
        let (width, height) =
            ctx.fonts_mut(|fonts| (fonts.glyph_width(&font, 'M'), fonts.row_height(&font)));
        let point = Pos2::new(4.0 + width * 3.5, 4.0 + height * 2.5);
        let pointer = |pressed| egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = run(
            &mut terminal,
            true,
            vec![egui::Event::PointerMoved(point), pointer(true)],
        );
        let _ = run(&mut terminal, true, vec![pointer(false)]);
        wait_for("mouse pane selection", &mut terminal, &mut |_| {
            let output = remote("list-panes -t probe -F '#{pane_index} #{pane_active}'");
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.trim() == "0 1")
        });
        let _ = run(
            &mut terminal,
            true,
            vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: Vec2::new(0.0, 1.0),
                modifiers: Default::default(),
            }],
        );
        wait_for("mouse wheel copy mode", &mut terminal, &mut |_| {
            let output = remote("display-message -p -t probe '#{pane_in_mode}'");
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "1"
        });
    }

    #[test]
    fn terminal_pixel_mouse_motion_reports_within_a_cell() {
        let ctx = egui::Context::default();
        let mut terminal = tab("pixel mouse");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let _ = run(&mut terminal, vec![]);
        terminal.terminal.advance(b"\x1b[?1003h\x1b[?1016h");
        let _ = run(
            &mut terminal,
            vec![egui::Event::PointerMoved(Pos2::new(5.0, 5.0))],
        );
        assert_eq!(
            terminal.pending_input.pop_front().unwrap(),
            b"\x1b[<35;1;1M"
        );
        let _ = run(
            &mut terminal,
            vec![egui::Event::PointerMoved(Pos2::new(6.0, 5.0))],
        );
        assert_eq!(
            terminal.pending_input.pop_front().unwrap(),
            b"\x1b[<35;2;1M"
        );
        let _ = run(
            &mut terminal,
            vec![egui::Event::PointerMoved(Pos2::new(6.0, 5.0))],
        );
        assert!(terminal.pending_input.is_empty());
        terminal.terminal.advance(b"\x1b[?1006h");
        let _ = run(
            &mut terminal,
            vec![egui::Event::PointerMoved(Pos2::new(5.0, 5.0))],
        );
        assert_eq!(
            terminal.pending_input.pop_front().unwrap(),
            b"\x1b[<35;1;1M"
        );
        let _ = run(
            &mut terminal,
            vec![egui::Event::PointerMoved(Pos2::new(6.0, 5.0))],
        );
        assert!(terminal.pending_input.is_empty());
    }

    #[test]
    fn new_terminal_measures_grid_before_starting_transport() {
        let ctx = egui::Context::default();
        let mut profile = Profiles::seeds().default_profile().clone();
        profile.program = "xxterm-nonexistent-test-program".into();
        let mut terminal =
            TerminalView::new(&ctx, "probe".into(), TerminalSource::Local(profile), 1000);
        assert!(terminal.start_pending);
        assert!(terminal.transport.is_none());
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                ..Default::default()
            },
            |ctx| terminal.draw(ctx, true, &settings, scheme, false),
        );
        assert!(!terminal.start_pending);
        assert!(terminal.exited);
        assert!(terminal
            .error
            .as_deref()
            .unwrap()
            .contains("Failed to start"));
        assert_ne!(terminal.size, Size::new(80, 24));
    }

    #[test]
    #[cfg(windows)]
    fn terminal_type_matches_windows_xterm_font_measurements() {
        // Measured in Chromium with xterm's OffscreenCanvas settings. Consolas
        // and Cascadia exercise different OpenType choices for the baseline.
        for (family, size, width, ascent, descent, ink_heights) in [
            ("Consolas", 13.0, 7.0, 12.0, 3.0, [8, 6, 9, 12]),
            ("Consolas", 14.0, 7.0, 13.0, 4.0, [9, 7, 10, 13]),
            ("Cascadia Code", 13.0, 7.0, 12.0, 3.0, [9, 7, 10, 13]),
            ("Cascadia Code", 14.0, 8.0, 13.0, 3.0, [10, 7, 10, 13]),
        ] {
            let Ok(face) = fonts::load(family) else {
                continue;
            };
            let mut defs = egui::FontDefinitions::default();
            install_terminal_fonts(&mut defs, Some(face), Vec::new());
            let ctx = egui::Context::default();
            ctx.set_fonts(defs);
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                ctx.fonts_mut(|fonts| {
                    let font = FontId::monospace(size);
                    let height = fonts.row_height(&font);
                    let galley = fonts.layout_no_wrap("H".into(), font.clone(), Color32::WHITE);
                    let glyph = &galley.rows[0].glyphs[0];
                    assert_eq!(glyph.font_ascent, ascent, "{family} {size} baseline");
                    assert_eq!(terminal_cell_width(glyph.advance_width, 1.0), width);
                    for scale in [1.0_f32, 1.25, 1.5, 2.0] {
                        assert_eq!(
                            terminal_cell_height(height, scale) * scale,
                            ((ascent + descent) * scale).ceil(),
                            "{family} {size} row at {scale}x"
                        );
                    }
                    for (ch, expected) in ['H', 'x', 'd', 'j'].into_iter().zip(ink_heights) {
                        let galley =
                            fonts.layout_no_wrap(ch.to_string(), font.clone(), Color32::WHITE);
                        let uv = galley.rows[0].glyphs[0].uv_rect;
                        let image = fonts.image();
                        let [left, top] = uv.min.map(usize::from);
                        let [right, bottom] = uv.max.map(usize::from);
                        let mut ink = (top..bottom)
                            .filter(|&y| (left..right).any(|x| image[(x, y)].a() >= 128));
                        let first = ink.next().expect("visible glyph");
                        let last = ink.next_back().unwrap_or(first);
                        assert_eq!(last - first + 1, expected, "{family} {size} {ch}");
                    }
                });
            });
        }
    }

    #[test]
    fn terminal_cell_width_uses_device_pixel_grid() {
        assert_eq!(terminal_cell_width(8.2, 1.0), 8.0);
        assert_eq!(terminal_cell_width(8.2, 1.25), 8.0);
        assert_eq!(terminal_cell_width(8.2, 2.0), 8.0);
        assert_eq!(terminal_cell_width(8.7, 2.0), 8.5);
    }

    #[test]
    fn terminal_text_is_aligned_with_its_colored_row() {
        for scale in [1.0, 1.25, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(scale);
            let mut terminal = tab("colored rows");
            let settings = Settings::default();
            let draw = |terminal: &mut TerminalView| {
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 120.0))),
                        ..Default::default()
                    },
                    |ctx| {
                        terminal.draw(
                            ctx,
                            true,
                            &settings,
                            settings::scheme(&settings.color_scheme),
                            false,
                        )
                    },
                )
            };
            let _ = draw(&mut terminal);
            terminal
                .terminal
                .advance(b"\x1b[2J\x1b[H\x1b[48;2;1;2;3mPID\x1b[0m\r\nroot");
            let output = draw(&mut terminal);
            let background = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Rect(r) if r.fill == Color32::from_rgb(1, 2, 3) => Some(r.rect),
                    _ => None,
                })
                .unwrap();
            let run = output
                .shapes
                .iter()
                .find(|shape| {
                    matches!(&shape.shape,
            egui::Shape::Text(t) if t.galley.job.text.starts_with("PID"))
                })
                .unwrap();
            // Runs may share the pane clip if no ink escapes the row.
            assert!(run.clip_rect.contains(background.center()));
            let egui::Shape::Text(text) = &run.shape else {
                unreachable!()
            };
            let ink = text
                .galley
                .mesh_bounds
                .translate(text.pos.round_to_pixels(scale).to_vec2());
            assert!(
                run.clip_rect.y_range() == background.y_range()
                    || (ink.top() >= background.top() && ink.bottom() <= background.bottom())
            );
            let center = text.pos.y + text.galley.size().y * 0.5;
            assert!((center - background.center().y).abs() <= 0.5 / scale);
        }
    }

    #[test]
    fn terminal_scrollbar_drags_and_does_not_report_mouse_to_application() {
        let ctx = egui::Context::default();
        let mut terminal = tab("scrollbar");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let _ = run(&mut terminal, vec![]);
        for n in 0..150 {
            terminal
                .terminal
                .advance(format!("line {n:03}\r\n").as_bytes());
        }
        terminal.terminal.advance(b"\x1b[?1000h\x1b[?1006h");
        let _ = run(&mut terminal, vec![]);
        let font = FontId::monospace(settings.font_size as f32);
        let cell_h = terminal_cell_height(
            ctx.fonts_mut(|fonts| fonts.row_height(&font)),
            ctx.pixels_per_point(),
        );
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        let history = terminal.terminal.term.grid().history_size();
        let (track, thumb) =
            terminal_scrollbar_geometry(rect, terminal.size, cell_h, history, 0).unwrap();
        let start = thumb.center();
        let end = Pos2::new(start.x, track.top() + thumb.height() / 2.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = run(
            &mut terminal,
            vec![egui::Event::PointerMoved(start), button(start, true)],
        );
        let _ = run(&mut terminal, vec![egui::Event::PointerMoved(end)]);
        let _ = run(&mut terminal, vec![button(end, false)]);
        assert_eq!(terminal.terminal.term.grid().display_offset(), history);
        assert!(terminal.pending_input.is_empty());
        assert!(!terminal.selecting);
        assert!(terminal.scrollbar_drag_offset.is_none());

        let middle = Pos2::new(track.center().x, track.center().y);
        let _ = run(&mut terminal, vec![button(middle, true)]);
        let _ = run(&mut terminal, vec![button(middle, false)]);
        let offset = terminal.terminal.term.grid().display_offset();
        assert!(
            (offset as i64 - history as i64 / 2).abs() <= 1,
            "{offset} of {history}"
        );
        assert!(terminal.pending_input.is_empty());
    }

    #[test]
    fn terminal_scrollbar_geometry_clamps_small_thumbs_and_empty_history() {
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        let size = Size::new(80, 40);
        assert!(terminal_scrollbar_geometry(rect, size, 14.0, 0, 0).is_none());
        let (track, bottom) = terminal_scrollbar_geometry(rect, size, 14.0, 50_000, 0).unwrap();
        assert_eq!(bottom.height(), 20.0);
        assert_eq!(bottom.bottom(), track.bottom());
        let (_, top) = terminal_scrollbar_geometry(rect, size, 14.0, 50_000, 50_000).unwrap();
        assert_eq!(top.top(), track.top());
    }

    #[test]
    fn terminal_double_and_triple_click_copy_word_and_line() {
        let ctx = egui::Context::default();
        let mut terminal = tab("selection");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, time, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let _ = run(&mut terminal, 1.0, vec![]);
        terminal.terminal.advance(b"alpha beta");
        let font = FontId::monospace(settings.font_size as f32);
        let (width, height) =
            ctx.fonts_mut(|fonts| (fonts.glyph_width(&font, 'M'), fonts.row_height(&font)));
        let pos = Pos2::new(4.0 + width * 1.25, 4.0 + height * 0.5);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = run(
            &mut terminal,
            1.01,
            vec![egui::Event::PointerMoved(pos), button(true)],
        );
        let _ = run(&mut terminal, 1.02, vec![button(false)]);
        let _ = run(&mut terminal, 1.10, vec![button(true)]);
        let word = run(&mut terminal, 1.11, vec![button(false)]);
        assert!(word.platform_output.commands.iter().any(
            |command| matches!(command, egui::OutputCommand::CopyText(text) if text == "alpha")
        ));
        let _ = run(&mut terminal, 1.20, vec![button(true)]);
        let line = run(&mut terminal, 1.21, vec![button(false)]);
        assert!(line.platform_output.commands.iter().any(
            |command| matches!(command, egui::OutputCommand::CopyText(text) if text == "alpha beta")
        ));
    }

    #[test]
    fn terminal_shift_selection_extends_existing_and_release_stays_local() {
        let ctx = egui::Context::default();
        let mut terminal = tab("shift selection");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, time, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let _ = run(&mut terminal, 1.0, vec![]);
        terminal.terminal.advance(b"alpha beta");
        terminal.terminal.begin_selection(0, 0, Side::Left);
        let font = FontId::monospace(settings.font_size as f32);
        let (width, height) =
            ctx.fonts_mut(|fonts| (fonts.glyph_width(&font, 'M'), fonts.row_height(&font)));
        let pos = Pos2::new(4.0 + width * 4.75, 4.0 + height * 0.5);
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        let button = |pressed, modifiers| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers,
        };
        let _ = run(
            &mut terminal,
            1.1,
            vec![egui::Event::PointerMoved(pos), button(true, shift)],
        );
        let output = run(&mut terminal, 1.2, vec![button(false, shift)]);
        assert!(output.platform_output.commands.iter().any(
            |command| matches!(command, egui::OutputCommand::CopyText(text) if text == "alpha")
        ));

        terminal.terminal.advance(b"\x1b[?1000h");
        let _ = run(&mut terminal, 2.0, vec![button(true, shift)]);
        let _ = run(
            &mut terminal,
            2.1,
            vec![button(false, egui::Modifiers::default())],
        );
        assert!(!terminal.selecting);
        assert!(
            terminal.pending_input.is_empty(),
            "selection release must not be sent to the remote app"
        );
    }

    #[test]
    fn terminal_drag_outside_scrolls_history_and_selects_to_edge() {
        let ctx = egui::Context::default();
        let mut terminal = tab("drag scroll");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, time, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let _ = run(&mut terminal, 1.0, vec![]);
        for n in 0..100 {
            terminal
                .terminal
                .advance(format!("line {n:03}\r\n").as_bytes());
        }
        let font = FontId::monospace(settings.font_size as f32);
        let (width, height) =
            ctx.fonts_mut(|fonts| (fonts.glyph_width(&font, 'M'), fonts.row_height(&font)));
        let start = Pos2::new(4.0 + width * 2.0, 4.0 + height * 2.5);
        let above = Pos2::new(start.x, -50.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = run(
            &mut terminal,
            1.01,
            vec![egui::Event::PointerMoved(start), button(start, true)],
        );
        let _ = run(&mut terminal, 1.02, vec![egui::Event::PointerMoved(above)]);
        let _ = run(&mut terminal, 1.07, vec![]);
        let first = terminal.terminal.term.grid().display_offset();
        assert_eq!(first, 15);
        let _ = run(&mut terminal, 1.13, vec![]);
        assert_eq!(terminal.terminal.term.grid().display_offset(), 30);
        let _ = run(&mut terminal, 1.14, vec![button(above, false)]);
        assert!(!terminal.selecting);
        assert!(terminal
            .terminal
            .selection_text()
            .unwrap()
            .starts_with("line"));
    }

    #[test]
    fn terminal_osc8_hover_and_click_respect_link_and_mouse_mode() {
        let ctx = egui::Context::default();
        let mut terminal = tab("links");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let _ = run(&mut terminal, vec![]);
        terminal.terminal.advance(b"\x1b]8;;https://example.test/\x1b\\web\x1b]8;;\x1b\\\r\n\x1b]8;;file:///tmp/test\x1b\\file\x1b]8;;\x1b\\");
        let font = FontId::monospace(settings.font_size as f32);
        let (width, height) =
            ctx.fonts_mut(|fonts| (fonts.glyph_width(&font, 'M'), fonts.row_height(&font)));
        let web = Pos2::new(4.0 + width * 0.25, 4.0 + height * 0.5);
        let file = Pos2::new(web.x, web.y + height);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let hovered = run(&mut terminal, vec![egui::Event::PointerMoved(web)]);
        assert_eq!(
            hovered.platform_output.cursor_icon,
            egui::CursorIcon::PointingHand
        );
        let _ = run(&mut terminal, vec![button(web, true)]);
        let clicked = run(&mut terminal, vec![button(web, false)]);
        assert!(clicked.platform_output.commands.iter().any(|command| matches!(command, egui::OutputCommand::OpenUrl(url) if url.url == "https://example.test/")));

        let _ = run(
            &mut terminal,
            vec![egui::Event::PointerMoved(file), button(file, true)],
        );
        let clicked = run(&mut terminal, vec![button(file, false)]);
        assert!(!clicked
            .platform_output
            .commands
            .iter()
            .any(|command| matches!(command, egui::OutputCommand::OpenUrl(_))));

        let _ = run(
            &mut terminal,
            vec![egui::Event::PointerMoved(web), button(web, true)],
        );
        let released = run(
            &mut terminal,
            vec![egui::Event::PointerMoved(file), button(file, false)],
        );
        assert!(!released
            .platform_output
            .commands
            .iter()
            .any(|command| matches!(command, egui::OutputCommand::OpenUrl(_))));

        terminal.terminal.advance(b"\x1b[?1000h");
        let _ = run(
            &mut terminal,
            vec![egui::Event::PointerMoved(web), button(web, true)],
        );
        let clicked = run(&mut terminal, vec![button(web, false)]);
        assert!(clicked.platform_output.commands.iter().any(|command| matches!(command, egui::OutputCommand::OpenUrl(url) if url.url == "https://example.test/")));
        assert!(
            !terminal.pending_input.is_empty(),
            "mouse event reaches the terminal application"
        );
    }

    #[test]
    fn terminal_frame_preserves_clipboard_shortcut_keys() {
        let ctx = egui::Context::default();
        let mut terminal = tab("shortcuts");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, event, shortcut| {
            ctx.data_mut(|data| data.insert_temp(clipboard_shortcuts_id(), vec![shortcut]));
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    events: vec![event],
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        let shortcut = |cut, key, modifiers| egui_winit::ClipboardShortcut {
            cut,
            paste: false,
            key,
            modifiers,
        };
        let _ = run(
            &mut terminal,
            egui::Event::Copy,
            shortcut(false, Key::Insert, ctrl),
        );
        assert!(terminal.pending_input.is_empty());
        let _ = run(
            &mut terminal,
            egui::Event::Paste("must not paste".into()),
            egui_winit::ClipboardShortcut {
                cut: false,
                paste: true,
                key: Key::V,
                modifiers: egui::Modifiers {
                    shift: true,
                    ..ctrl
                },
            },
        );
        assert!(terminal.pending_input.is_empty());
        let _ = run(
            &mut terminal,
            egui::Event::Paste("paste once".into()),
            egui_winit::ClipboardShortcut {
                cut: false,
                paste: true,
                key: Key::V,
                modifiers: ctrl,
            },
        );
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"paste once");
        let _ = run(
            &mut terminal,
            egui::Event::Cut,
            shortcut(true, Key::Delete, shift),
        );
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"\x1b[3;2~");
        let _ = run(
            &mut terminal,
            egui::Event::Copy,
            shortcut(false, Key::C, ctrl),
        );
        assert_eq!(terminal.pending_input.pop_front().unwrap(), [3]);
        let _ = run(
            &mut terminal,
            egui::Event::Cut,
            shortcut(true, Key::X, ctrl),
        );
        assert_eq!(terminal.pending_input.pop_front().unwrap(), [24]);
        let _ = run(
            &mut terminal,
            egui::Event::Copy,
            shortcut(
                false,
                Key::C,
                egui::Modifiers {
                    shift: true,
                    ..ctrl
                },
            ),
        );
        assert!(terminal.pending_input.is_empty());
    }

    #[test]
    fn terminal_frame_sends_shifted_control_and_meta_punctuation() {
        let ctx = egui::Context::default();
        let mut terminal = tab("modified keys");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        let ctrl_alt = egui::Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        };
        let events = [
            (Key::Minus, ctrl_shift),
            (Key::Num2, ctrl_shift),
            (Key::Num3, ctrl_alt),
        ]
        .into_iter()
        .map(|(key, modifiers)| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        })
        .collect();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                events,
                ..Default::default()
            },
            |ctx| terminal.draw(ctx, true, &settings, scheme, false),
        );
        assert_eq!(
            terminal.pending_input.iter().cloned().collect::<Vec<_>>(),
            vec![vec![31], vec![0], b"\x1b3".to_vec()]
        );
        assert_eq!(terminal.zoom.size(), settings.font_size);
    }

    #[test]
    fn terminal_frame_routes_ime_once_and_exposes_candidate_position() {
        let ctx = egui::Context::default();
        let mut terminal = tab("test");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let _ = run(&mut terminal, vec![]);
        let _ = run(
            &mut terminal,
            vec![
                egui::Event::Ime(egui::ImeEvent::Enabled),
                egui::Event::Text("a".into()),
            ],
        );
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"a");
        let output = run(
            &mut terminal,
            vec![
                egui::Event::Ime(egui::ImeEvent::Preedit("にほ".into())),
                egui::Event::Copy,
            ],
        );
        assert_eq!(terminal.ime.preedit, "にほ");
        assert!(terminal.pending_input.is_empty());
        assert!(output.platform_output.ime.is_some());
        let _ = run(
            &mut terminal,
            vec![
                egui::Event::Key {
                    key: Key::Enter,
                    physical_key: Some(Key::Enter),
                    pressed: true,
                    repeat: false,
                    modifiers: Default::default(),
                },
                egui::Event::Ime(egui::ImeEvent::Commit("日本".into())),
            ],
        );
        assert_eq!(
            terminal.pending_input.pop_front().unwrap(),
            "日本".as_bytes()
        );
        assert!(terminal.pending_input.is_empty());
        assert!(terminal.ime.preedit.is_empty());
    }

    #[test]
    fn history_page_keys_scroll_locally_and_typing_returns_to_live_screen() {
        let ctx = egui::Context::default();
        let mut terminal = tab("history");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 300.0))),
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let _ = run(&mut terminal, vec![]);
        terminal
            .terminal
            .advance("history\r\n".repeat(100).as_bytes());
        let key_event = |key, modifiers| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        };
        let shift_ctrl = egui::Modifiers {
            shift: true,
            ctrl: true,
            ..Default::default()
        };
        let _ = run(&mut terminal, vec![key_event(Key::PageUp, shift_ctrl)]);
        assert_eq!(
            terminal.terminal.term.grid().display_offset(),
            usize::from(terminal.size.rows - 1)
        );
        assert!(terminal.pending_input.is_empty());
        let _ = run(
            &mut terminal,
            vec![key_event(
                Key::Enter,
                egui::Modifiers {
                    ctrl: true,
                    ..Default::default()
                },
            )],
        );
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"\r");
        assert_eq!(terminal.terminal.term.grid().display_offset(), 0);
        assert!(terminal.pending_input.is_empty());
    }

    #[test]
    fn history_wheel_accumulates_and_x10_keeps_local_scrolling() {
        let ctx = egui::Context::default();
        let mut terminal = tab("history wheel");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 300.0))),
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let _ = run(
            &mut terminal,
            vec![egui::Event::PointerMoved(Pos2::new(10.0, 10.0))],
        );
        terminal
            .terminal
            .advance("history\r\n".repeat(100).as_bytes());
        let wheel = |unit, delta, modifiers| egui::Event::MouseWheel {
            unit,
            delta: Vec2::new(0.0, delta),
            modifiers,
        };
        let _ = run(
            &mut terminal,
            vec![wheel(egui::MouseWheelUnit::Line, 1.0, Default::default())],
        );
        let font = FontId::monospace(settings.font_size as f32);
        let height = terminal_cell_height(
            ctx.fonts_mut(|fonts| fonts.row_height(&font)),
            ctx.pixels_per_point(),
        );
        assert_eq!(
            terminal.terminal.term.grid().display_offset(),
            (50.0 / height).round() as usize
        );
        terminal.terminal.term.scroll_display(Scroll::Bottom);
        terminal.history_wheel.reset();
        for _ in 0..4 {
            let _ = run(
                &mut terminal,
                vec![wheel(egui::MouseWheelUnit::Point, 3.0, Default::default())],
            );
        }
        assert_eq!(
            terminal.terminal.term.grid().display_offset(),
            (15.0 / height).round() as usize
        );
        terminal.terminal.term.scroll_display(Scroll::Bottom);
        terminal.history_wheel.reset();
        terminal.terminal.advance(b"\x1b[?9h");
        let _ = run(
            &mut terminal,
            vec![wheel(egui::MouseWheelUnit::Line, 1.0, Default::default())],
        );
        assert!(terminal.terminal.term.grid().display_offset() > 0);
        assert!(terminal.pending_input.is_empty());
        terminal.terminal.advance(b"\x1b[?1000h");
        let before = terminal.terminal.term.grid().display_offset();
        let _ = run(
            &mut terminal,
            vec![wheel(
                egui::MouseWheelUnit::Line,
                1.0,
                egui::Modifiers {
                    shift: true,
                    ..Default::default()
                },
            )],
        );
        assert_eq!(terminal.terminal.term.grid().display_offset(), before);
        assert!(terminal.pending_input.is_empty());
    }

    #[test]
    fn wheel_in_alternate_screen_sends_cursor_keys_when_mouse_reporting_is_off() {
        let ctx = egui::Context::default();
        let mut terminal = tab("alternate wheel");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 300.0))),
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        terminal.terminal.advance(b"\x1b[?1049h\x1b[?1h");
        let _ = run(
            &mut terminal,
            vec![egui::Event::PointerMoved(Pos2::new(10.0, 10.0))],
        );
        let _ = run(
            &mut terminal,
            vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: Vec2::new(0.0, 1.0),
                modifiers: Default::default(),
            }],
        );
        assert_eq!(terminal.pending_input.pop_front().unwrap(), b"\x1bOA");
        assert!(terminal.pending_input.is_empty());
        terminal.terminal.advance(b"\x1b[?1002h\x1b[?1006h");
        let _ = run(
            &mut terminal,
            vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: Vec2::new(0.0, -1.0),
                modifiers: Default::default(),
            }],
        );
        let report = terminal.pending_input.pop_front().unwrap();
        assert!(report.starts_with(b"\x1b[<65;"));
        assert!(terminal.pending_input.is_empty());
    }

    #[test]
    fn terminal_zoom_changes_only_active_pane_and_resizes_grid() {
        let ctx = egui::Context::default();
        ctx.options_mut(|options| options.zoom_with_keyboard = false);
        let mut terminal = tab("first");
        let other = tab("second");
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let run = |terminal: &mut TerminalView, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ctx| terminal.draw(ctx, true, &settings, scheme, false),
            )
        };
        let _ = run(&mut terminal, vec![]);
        let original = terminal.size;
        let modifiers = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let _ = run(
            &mut terminal,
            vec![egui::Event::Key {
                key: Key::Plus,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
        );
        let _ = run(&mut terminal, vec![]);
        assert_eq!(terminal.zoom.size(), 15);
        assert_eq!(other.zoom.size(), 14);
        assert!(terminal.size.cols < original.cols);
        assert!(terminal.pending_input.is_empty());
    }

    #[test]
    fn sgr_styles_use_reference_palette_and_produce_decorations() {
        use alacritty_terminal::index::{Column, Line};
        let scheme = settings::scheme("one-dark");
        let mut terminal = tab("styled");
        terminal
            .terminal
            .advance(b"\x1b[1;31mB\x1b[0;2;32mD\x1b[0;3;4;9mU\x1b[0m");
        let grid = terminal.terminal.term.grid();
        let bold = &grid[Line(0)][Column(0)];
        let dim = &grid[Line(0)][Column(1)];
        let decorated = &grid[Line(0)][Column(2)];
        let palette = terminal.terminal.term.colors();
        let colors = TerminalCellColors::new(scheme, palette, false);
        assert!(bold.flags.contains(Flags::BOLD));
        assert_eq!(colors.foreground(bold, false), scheme.ansi(9));
        assert_eq!(colors.foreground(dim, false).a(), 128);
        assert!(decorated
            .flags
            .contains(Flags::ITALIC | Flags::UNDERLINE | Flags::STRIKEOUT));
        assert_eq!(
            cell_font(&FontId::monospace(14.0), decorated.flags, true).family,
            egui::FontFamily::Name("terminal-italic".into())
        );
        let ctx = egui::Context::default();
        let settings = Settings::default();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                ..Default::default()
            },
            |ctx| terminal.draw(ctx, true, &settings, scheme, false),
        );
        let lines = output
            .shapes
            .iter()
            .filter(|shape| matches!(shape.shape, egui::Shape::LineSegment { .. }))
            .count();
        assert!(lines >= 2, "underline and strikeout must both be painted");
    }

    #[test]
    fn batched_ascii_glyphs_advance_on_the_terminal_cell_grid() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        let font = FontId::monospace(14.0);
        let color = Color32::WHITE;
        let glyph_advance = ctx.fonts_mut(|fonts| {
            fonts
                .layout_no_wrap("M".to_owned(), font.clone(), color)
                .rows[0]
                .glyphs[0]
                .advance_width
        });
        let cell_width = terminal_cell_width(glyph_advance, ctx.pixels_per_point());
        let layout =
            terminal_ascii_layout_job("ABCDE".to_owned(), font, color, cell_width, glyph_advance);
        let galley = ctx.fonts_mut(|fonts| fonts.layout_job(layout));
        let glyphs = &galley.rows[0].glyphs;
        assert_eq!(glyphs.len(), 5);
        for adjacent in glyphs.windows(2) {
            let advance = adjacent[1].pos.x - adjacent[0].pos.x;
            assert!(
                (advance - cell_width).abs() < 0.05,
                "glyph step {advance} did not match terminal cell width {cell_width}"
            );
        }
    }

    #[test]
    fn terminal_paints_combining_marks_on_spaces_and_skips_blank_text_runs() {
        let mut terminal = tab("combining space");
        terminal.terminal.advance(" \u{301}".as_bytes());
        let ctx = egui::Context::default();
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                ..Default::default()
            },
            |ctx| terminal.draw(ctx, false, &settings, scheme, false),
        );
        let mut texts = output.shapes.iter().filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => Some(text.galley.job.text.as_str()),
            _ => None,
        });
        assert_eq!(texts.next(), Some(" \u{301}"));
        assert_eq!(texts.next(), None);
    }

    #[test]
    fn osc_palette_changes_and_resets_rendered_terminal_colors() {
        use alacritty_terminal::index::{Column, Line};
        let scheme = settings::scheme("one-dark");
        let mut terminal = tab("dynamic palette");
        terminal.terminal.advance(b"\x1b]4;1;rgb:12/34/56\x07\x1b]10;rgb:21/43/65\x07\x1b]11;rgb:ab/cd/ef\x07\x1b]12;rgb:fe/dc/ba\x07\x1b[31mA\x1b[0mB");
        let palette = terminal.terminal.term.colors();
        let grid = terminal.terminal.term.grid();
        let colors = TerminalCellColors::new(scheme, palette, false);
        assert_eq!(
            colors.foreground(&grid[Line(0)][Column(0)], false),
            Color32::from_rgb(0x12, 0x34, 0x56)
        );
        assert_eq!(
            colors.foreground(&grid[Line(0)][Column(1)], false),
            Color32::from_rgb(0x21, 0x43, 0x65)
        );
        assert_eq!(
            color(Color::Named(NamedColor::Background), scheme, palette),
            Color32::from_rgb(0xab, 0xcd, 0xef)
        );
        assert_eq!(
            color(Color::Named(NamedColor::Cursor), scheme, palette),
            Color32::from_rgb(0xfe, 0xdc, 0xba)
        );
        let ctx = egui::Context::default();
        let settings = Settings::default();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                ..Default::default()
            },
            |ctx| terminal.draw(ctx, true, &settings, scheme, false),
        );
        assert!(output.shapes.iter().any(|shape| matches!(&shape.shape, egui::Shape::Rect(rect) if rect.fill == Color32::from_rgb(0xab, 0xcd, 0xef))), "terminal background should use the OSC override");
        terminal
            .terminal
            .advance(b"\x1b]104;1\x07\x1b]110\x07\x1b]111\x07\x1b]112\x07");
        let palette = terminal.terminal.term.colors();
        assert_eq!(color(Color::Indexed(1), scheme, palette), scheme.ansi(1));
        assert_eq!(
            color(Color::Named(NamedColor::Foreground), scheme, palette),
            scheme.foreground()
        );
        assert_eq!(
            color(Color::Named(NamedColor::Background), scheme, palette),
            scheme.background()
        );
        assert_eq!(
            color(Color::Named(NamedColor::Cursor), scheme, palette),
            scheme.terminal("cursor", scheme.foreground())
        );
    }

    #[test]
    fn osc_color_queries_reply_in_order_before_later_changes() {
        let scheme = settings::scheme("one-dark");
        let mut terminal = tab("color queries");
        terminal
            .terminal
            .term
            .set_default_colors(terminal_theme_colors(scheme));
        terminal.terminal.advance(b"\x1b]4;1;rgb:12/34/56\x07\x1b]4;1;?\x07\x1b]104;1\x07\x1b]4;1;?\x07\x1b]10;rgb:21/43/65\x07\x1b]10;?\x07\x1b]110\x07\x1b]10;?\x07");
        let replies: Vec<_> = terminal
            .terminal
            .take_events()
            .filter_map(|event| match event {
                TerminalEvent::PtyWrite(data) => Some(data),
                _ => None,
            })
            .collect();
        let reply = |prefix: &str, value: Color32| {
            format!(
                "\x1b]{prefix};rgb:{0:02x}{0:02x}/{1:02x}{1:02x}/{2:02x}{2:02x}\x1b\\",
                value.r(),
                value.g(),
                value.b()
            )
        };
        assert_eq!(
            replies,
            vec![
                reply("4;1", Color32::from_rgb(0x12, 0x34, 0x56)),
                reply("4;1", scheme.ansi(1)),
                reply("10", Color32::from_rgb(0x21, 0x43, 0x65)),
                reply("10", scheme.foreground()),
            ]
        );
    }

    #[test]
    fn wide_cell_background_is_painted_before_foreground() {
        let mut terminal = tab("wide");
        terminal.terminal.advance("\x1b[41m界\x1b[0m".as_bytes());
        let ctx = egui::Context::default();
        let settings = Settings::default();
        let scheme = settings::scheme(&settings.color_scheme);
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                ..Default::default()
            },
            |ctx| terminal.draw(ctx, true, &settings, scheme, false),
        );
        let (background_index, background) = output
            .shapes
            .iter()
            .enumerate()
            .find_map(|(index, shape)| match &shape.shape {
                egui::Shape::Rect(rect) if rect.fill == scheme.ansi(1) => Some((index, rect.rect)),
                _ => None,
            })
            .expect("wide background painted");
        let advance = ctx.fonts_mut(|fonts| {
            fonts.glyph_width(&FontId::monospace(settings.font_size as f32), 'M')
        });
        assert_eq!(
            background.width(),
            2.0 * terminal_cell_width(advance, ctx.pixels_per_point())
        );
        let foreground_index = output
            .shapes
            .iter()
            .position(|shape| {
                shape.clip_rect == background
                    && match &shape.shape {
                        egui::Shape::Text(text) => text.galley.job.text == "界",
                        egui::Shape::Rect(rect) => rect.stroke.color == scheme.foreground(),
                        _ => false,
                    }
            })
            .expect("wide glyph or its missing-glyph placeholder was painted");
        assert!(background_index < foreground_index);
    }

    #[test]
    fn closing_tabs_preserves_the_active_tab_or_selects_nearest() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.tabs = vec![tab("one"), tab("two"), tab("three")];
        app.active = Some(1);
        app.close_tab(0);
        assert_eq!(app.active, Some(0));
        assert_eq!(app.tabs[app.active.unwrap()].label, "two");
        app.close_tab(0);
        assert_eq!(app.active, Some(0));
        assert_eq!(app.tabs[0].label, "three");
        app.close_tab(0);
        assert_eq!(app.active, None);
    }

    #[test]
    fn reordering_preserves_active_tab_and_pending_rename_identity() {
        let mut app = app(SessionStore::in_memory().unwrap());
        for (id, name) in [(1, "one"), (2, "two"), (3, "three"), (4, "four")] {
            let mut terminal = tab(name);
            terminal.forward_owner = id;
            terminal.terminal.advance(name.as_bytes());
            app.tabs.push(terminal);
        }
        app.active = Some(2);
        app.rename = Some((1, "renamed".into()));
        app.reorder_tab(0, 3);
        assert_eq!(
            app.tabs
                .iter()
                .map(|t| t.label.as_str())
                .collect::<Vec<_>>(),
            ["two", "three", "four", "one"]
        );
        assert_eq!(app.tabs[app.active.unwrap()].forward_owner, 3);
        assert_eq!(app.tabs[app.rename.as_ref().unwrap().0].forward_owner, 2);
        app.reorder_tab(3, 0);
        assert_eq!(app.tabs[app.active.unwrap()].forward_owner, 3);
        assert_eq!(app.tabs[app.rename.as_ref().unwrap().0].forward_owner, 2);
        for from in 0..4 {
            for to in 0..4 {
                for index in 0..4 {
                    let mut order = vec![0, 1, 2, 3];
                    let value = order.remove(from);
                    order.insert(to, value);
                    assert_eq!(order[moved_index(index, from, to)], index);
                }
            }
        }
    }
    #[test]
    fn tab_drop_uses_other_tab_midpoints() {
        let rects = vec![
            (
                1,
                Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(100.0, 30.0)),
            ),
            (
                2,
                Rect::from_min_max(Pos2::new(100.0, 0.0), Pos2::new(200.0, 30.0)),
            ),
            (
                3,
                Rect::from_min_max(Pos2::new(200.0, 0.0), Pos2::new(300.0, 30.0)),
            ),
        ];
        assert_eq!(tab_drop_index(&rects, 2, 49.0), 0);
        assert_eq!(tab_drop_index(&rects, 2, 51.0), 1);
        assert_eq!(tab_drop_index(&rects, 2, 251.0), 2);
    }

    #[test]
    fn egui_keeps_dragging_a_tab_after_its_position_changes() {
        let ctx = egui::Context::default();
        let mut first_rect = Rect::NOTHING;
        let mut dragged = false;
        let run =
            |order: &[u64], events: Vec<egui::Event>, first_rect: &mut Rect, dragged: &mut bool| {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 100.0))),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            ui.horizontal(|ui| {
                                for id in order {
                                    let label = ui.add(egui::Label::new(format!("tab {id}")));
                                    let response = ui.interact(
                                        label.rect,
                                        egui::Id::new(("terminal-drag", *id)),
                                        Sense::click_and_drag(),
                                    );
                                    if *id == 1 {
                                        *first_rect = response.rect;
                                        *dragged =
                                            response.dragged_by(egui::PointerButton::Primary);
                                    }
                                }
                            });
                        });
                    },
                );
            };
        run(&[1, 2, 3], vec![], &mut first_rect, &mut dragged);
        let start = first_rect.center();
        run(
            &[1, 2, 3],
            vec![
                egui::Event::PointerMoved(start),
                egui::Event::PointerButton {
                    pos: start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
            &mut first_rect,
            &mut dragged,
        );
        run(
            &[1, 2, 3],
            vec![egui::Event::PointerMoved(start + Vec2::new(40.0, 0.0))],
            &mut first_rect,
            &mut dragged,
        );
        assert!(dragged);
        run(
            &[2, 1, 3],
            vec![egui::Event::PointerMoved(start + Vec2::new(45.0, 0.0))],
            &mut first_rect,
            &mut dragged,
        );
        assert!(dragged, "tab identity must remain stable across reordering");
    }

    #[test]
    fn wgpu_has_a_native_backend_for_this_platform() {
        let enabled = wgpu::Instance::enabled_backend_features();
        assert!(!enabled.contains(wgpu::Backends::GL));
        #[cfg(windows)]
        assert!(enabled.intersects(wgpu::Backends::DX12 | wgpu::Backends::VULKAN));
        #[cfg(target_os = "macos")]
        assert!(enabled.contains(wgpu::Backends::METAL));
        #[cfg(all(unix, not(target_os = "macos")))]
        assert!(enabled.contains(wgpu::Backends::VULKAN));
    }

    #[test]
    fn transport_receiver_distinguishes_empty_from_disconnected() {
        let (sender, receiver) = std::sync::mpsc::channel::<Vec<u8>>();
        let map = |data| TransportEvent::Output(data);
        let is_empty = |error: &std::sync::mpsc::TryRecvError| {
            matches!(error, std::sync::mpsc::TryRecvError::Empty)
        };
        assert!(map_transport_recv(receiver.try_recv(), map, is_empty).is_none());
        sender.send(b"kept".to_vec()).unwrap();
        assert!(matches!(
            map_transport_recv(receiver.try_recv(), map, is_empty),
            Some(TransportEvent::Output(data)) if data == b"kept"
        ));
        drop(sender);
        let (events, saturated) = drain_terminal_events(
            || map_transport_recv(receiver.try_recv(), map, is_empty),
            65_536,
        );
        assert_eq!(
            events.len(),
            1,
            "a disconnect should print one close notice"
        );
        assert!(
            matches!(&events[0], TransportEvent::Exit(message) if message == "[Terminal output closed]")
        );
        assert!(!saturated);
    }

    #[test]
    fn terminal_drain_limits_bytes_without_losing_order_or_exit() {
        let mut incoming = VecDeque::from([
            TransportEvent::Output(vec![b'a'; 40_000]),
            TransportEvent::Output(vec![b'b'; 40_000]),
            TransportEvent::Output(b"last".to_vec()),
            TransportEvent::Exit("done".into()),
        ]);
        let (first, saturated) = drain_terminal_events(|| incoming.pop_front(), 65_536);
        assert!(saturated);
        assert_eq!(first.len(), 2);
        assert!(
            matches!(&first[0], TransportEvent::Output(data) if data.len() == 40_000 && data[0] == b'a')
        );
        assert!(
            matches!(&first[1], TransportEvent::Output(data) if data.len() == 40_000 && data[0] == b'b')
        );
        let (second, saturated) = drain_terminal_events(|| incoming.pop_front(), 65_536);
        assert!(!saturated);
        assert!(matches!(&second[0], TransportEvent::Output(data) if data == b"last"));
        assert!(matches!(&second[1], TransportEvent::Exit(message) if message == "done"));
        assert!(incoming.is_empty());
        let mut messages: VecDeque<_> = (0..33)
            .map(|_| TransportEvent::Output(vec![b'x']))
            .collect();
        let (events, saturated) = drain_terminal_events(|| messages.pop_front(), 65_536);
        assert_eq!(events.len(), 32);
        assert!(saturated);
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn credential_worker_leaves_application_state_available_and_ignores_stale_results() {
        let mut app = app(SessionStore::in_memory().unwrap());
        let ctx = egui::Context::default();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        app.start_worker(&ctx, true, move || {
            started_tx.send(()).unwrap();
            release_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            WorkerResult::KeyValidation(Err("test failure".into()))
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let active_job = app.busy.unwrap();
        app.worker_tx
            .send(WorkerMessage {
                id: active_job.wrapping_add(1),
                result: WorkerResult::Panicked,
            })
            .unwrap();
        app.poll_worker(&ctx);
        assert_eq!(app.busy, Some(active_job));
        assert!(app.error.is_none());
        // The UI can continue updating terminal state while the worker waits.
        let mut terminal = Terminal::new(Size::new(20, 4));
        terminal.advance(b"responsive");
        assert_eq!(
            terminal.term.grid()[alacritty_terminal::index::Line(0)]
                [alacritty_terminal::index::Column(0)]
            .c,
            'r'
        );
        release_tx.send(()).unwrap();
        wait_workers(&mut app, &ctx);
        assert_eq!(app.error.as_deref(), Some("test failure"));
    }

    #[test]
    fn cancelled_worker_cannot_override_a_newer_operation() {
        let mut app = app(SessionStore::in_memory().unwrap());
        let ctx = egui::Context::default();
        let (release_old, wait_old) = std::sync::mpsc::channel();
        app.start_worker(&ctx, true, move || {
            wait_old
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            WorkerResult::KeyValidation(Err("old".into()))
        });
        let old_id = app.busy.unwrap();
        app.cancel_worker();
        assert!(app.busy.is_none());
        let (release_new, wait_new) = std::sync::mpsc::channel();
        app.start_worker(&ctx, true, move || {
            wait_new
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            WorkerResult::KeyValidation(Err("new".into()))
        });
        let new_id = app.busy.unwrap();
        assert_ne!(old_id, new_id);
        release_old.send(()).unwrap();
        let late = app
            .worker_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(late.id, old_id);
        app.worker_tx.send(late).unwrap();
        app.poll_worker(&ctx);
        assert_eq!(app.busy, Some(new_id));
        assert!(app.error.is_none());
        release_new.send(()).unwrap();
        wait_workers(&mut app, &ctx);
        assert_eq!(app.error.as_deref(), Some("new"));
    }

    #[test]
    fn background_database_initialization_populates_sessions() {
        let mut app = app(SessionStore::in_memory().unwrap());
        app.store = None;
        app.bootstrap_pending = true;
        let ctx = egui::Context::default();
        app.start_worker(&ctx, false, || {
            let result = (|| -> anyhow::Result<SessionStore> {
                let store = SessionStore::in_memory().map_err(|error| anyhow::anyhow!(error))?;
                store
                    .create_session(CreateSessionInput {
                        name: "from disk".into(),
                        host: "localhost".into(),
                        port: 22,
                        username: "user".into(),
                        auth_method: "agent".into(),
                        agent_forwarding: false,
                        private_key_path: None,
                        jump_host_session_id: None,
                        startup_command: None,
                        group_id: None,
                    })
                    .map_err(|error| anyhow::anyhow!(error))?;
                Ok(store)
            })();
            WorkerResult::Bootstrap(result)
        });
        assert!(app.store.is_none());
        app.cancel_worker();
        assert!(
            app.busy.is_some(),
            "database setup must not be discarded while writing"
        );
        wait_workers(&mut app, &ctx);
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].name, "from disk");
        assert!(!app.bootstrap_pending);
        assert!(
            app.tabs.is_empty(),
            "the reference starts without an open terminal"
        );
    }

    #[test]
    fn failed_master_unlock_can_be_retried_without_losing_prompt() {
        let mut app = app(SessionStore::in_memory().unwrap());
        crypto::set_master_password(app.store.as_ref().unwrap(), &app.master, "correct").unwrap();
        app.master.lock().unwrap();
        let ctx = egui::Context::default();
        let pending = PendingMaster::Save { setup: false };
        app.pending_master = Some(pending);
        app.master_input = "wrong".into();
        app.submit_master(pending, &ctx);
        wait_workers(&mut app, &ctx);
        assert!(app.error.is_some());
        assert!(app.pending_master.is_some());
        assert!(!app.master.is_unlocked());
        assert!(app.master_input.is_empty());
        app.error = None;
        app.master_input = "correct".into();
        app.submit_master(pending, &ctx);
        wait_workers(&mut app, &ctx);
        assert!(app.error.is_none());
        assert!(app.pending_master.is_none());
        assert!(app.master.is_unlocked());
    }

    #[test]
    #[ignore = "requires an explicitly authorized SSH test host"]
    fn real_host_connects_through_application_model() {
        let alias = std::env::var("XXTERM_REAL_SSH_ALIAS").expect("set XXTERM_REAL_SSH_ALIAS");
        let output = std::process::Command::new("ssh")
            .args(["-G", &alias])
            .output()
            .unwrap();
        assert!(output.status.success());
        let config = String::from_utf8(output.stdout).unwrap();
        let field = |key: &str| {
            config
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap()
                .trim()
                .to_owned()
        };
        let mut app = app(SessionStore::in_memory().unwrap());
        let session = app
            .store
            .as_ref()
            .unwrap()
            .create_session(CreateSessionInput {
                name: "authorized-test".into(),
                host: field("hostname "),
                port: field("port ").parse().unwrap(),
                username: field("user "),
                auth_method: "key".into(),
                agent_forwarding: false,
                private_key_path: Some(field("identityfile ")),
                jump_host_session_id: None,
                startup_command: None,
                group_id: None,
            })
            .unwrap();
        app.refresh_sessions();
        let ctx = egui::Context::default();
        app.connect_session(session.id, &ctx);
        wait_workers(&mut app, &ctx);
        assert!(app.error.is_none(), "connection preparation failed");
        assert_eq!(app.tabs.len(), 1);
        // This opt-in test has no interactive UI. Require an existing local
        // OpenSSH pin for every hop instead of answering a first-use prompt.
        let TerminalSource::Ssh(chain) = &mut app.tabs[0].source else {
            panic!("expected SSH terminal");
        };
        for hop in chain {
            hop.host_key = HostKeyPolicy::KnownHosts;
        }
        let settings = app.settings.clone();
        let scheme = settings::scheme(&settings.color_scheme);
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                ..Default::default()
            },
            |ctx| app.tabs[0].draw(ctx, true, &settings, scheme, false),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while app.tabs[0].connection.is_none() && std::time::Instant::now() < deadline {
            app.tabs[0].poll(&ctx, true);
            assert!(!app.tabs[0].exited, "SSH terminal exited before connecting");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(app.tabs[0].connection.is_some(), "SSH connection timed out");
        app.tabs[0].queue(b"printf 'xxterm_model_%s\\n' probe\n".to_vec());
        app.tabs[0].flush_input();
        let mut found = false;
        while std::time::Instant::now() < deadline {
            app.tabs[0].poll(&ctx, true);
            let grid = app.tabs[0].terminal.term.grid();
            let screen: String = (0..24)
                .flat_map(|row| {
                    (0..80).map(move |col| {
                        grid[alacritty_terminal::index::Line(row)]
                            [alacritty_terminal::index::Column(col)]
                        .c
                    })
                })
                .collect();
            if screen.contains("xxterm_model_probe") {
                found = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(found, "remote output did not reach terminal model");
    }
}
