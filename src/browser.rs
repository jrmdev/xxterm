//! Per-terminal SFTP browser state and background operations.
use crate::{
    edit_watch::{self, Fingerprint},
    sftp::{
        sanitize_local_name, transfer_staging_name, Cancellation, DirectoryListing,
        DownloadProgressKind, ExistingFile, FileEntry, Progress, SftpClient,
    },
    ssh::SshConnection,
};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::FutureExt;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

// File dialogs and local disk work must not block SSH packet dispatch.
// Keep one small pool across tabs instead of a runtime per action or editor.
fn worker_runtime() -> Result<&'static tokio::runtime::Runtime> {
    static RUNTIME: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
        std::sync::OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .max_blocking_threads(16)
                .thread_name("xxterm-sftp")
                .enable_all()
                .build()
                .map_err(|error| format!("start SFTP runtime: {error}"))
        })
        .as_ref()
        .map_err(|message| anyhow!("{message}"))
}

pub enum Action {
    List(String),
    Mkdir(String),
    Rename {
        from: String,
        to: String,
    },
    Delete(Vec<String>),
    Upload {
        files: Vec<PathBuf>,
        remote_dir: String,
    },
    Download {
        entries: Vec<FileEntry>,
        destination: PathBuf,
    },
    PickUpload {
        remote_dir: String,
    },
    PickDownload {
        entries: Vec<FileEntry>,
    },
    Open {
        entry: FileEntry,
        editor: Option<String>,
        watch: bool,
    },
}

// One outstanding notification per job. A burst of small files must not
// queue every filename while the UI is blocked. Completion stays in FIFO order.
#[derive(Clone)]
struct EventSender {
    events: mpsc::Sender<Event>,
    latest: Arc<std::sync::Mutex<HashMap<u64, (String, Progress)>>>,
}

impl EventSender {
    fn new(events: mpsc::Sender<Event>) -> Self {
        Self {
            events,
            latest: Default::default(),
        }
    }
    fn send(&self, event: Event) -> Result<(), mpsc::SendError<Event>> {
        self.events.send(event)
    }
    fn progress(
        &self,
        id: u64,
        label: String,
        value: Progress,
        wake: &Arc<dyn Fn() + Send + Sync>,
    ) {
        let first = self
            .latest
            .lock()
            .unwrap()
            .insert(id, (label, value))
            .is_none();
        if first && self.send(Event::Progress(id)).is_ok() {
            wake();
        }
    }
}

enum Event {
    Progress(u64),
    Finished {
        id: u64,
        result: Result<Outcome, String>,
    },
    EditUploadStarted {
        remote: String,
        generation: u64,
        registered: tokio::sync::oneshot::Sender<(u64, Cancellation)>,
    },
    EditUploadFinished {
        id: u64,
        remote: String,
        generation: u64,
        result: Result<(), String>,
    },
    EditorError {
        remote: String,
        local: PathBuf,
        generation: u64,
        error: String,
    },
}
enum Outcome {
    Listing(DirectoryListing),
    Changed,
    NoChange,
    PreparedEdit {
        remote: String,
        local: PathBuf,
        editor: Option<String>,
        baseline: Fingerprint,
    },
}
struct EditWatcher {
    generation: u64,
    error: Option<String>,
    cancel: Cancellation,
    task: tokio::task::JoinHandle<()>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProgressKind {
    Upload,
    Download,
    Delete,
    Other,
}
#[derive(Clone)]
pub struct TransferProgress {
    pub id: u64,
    pub label: String,
    pub value: Option<Progress>,
    pub is_listing: bool,
    pub is_delete: bool,
    pub kind: ProgressKind,
    pub state: ProgressState,
    pub error: Option<String>,
    pub bytes_per_second: Option<u64>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProgressState {
    Running,
    Cancelling,
    Completed,
    Cancelled,
    Failed,
}
struct RateSample {
    last_tick: Instant,
    tick_bytes: u64,
    latest_bytes: u64,
    speed: Option<u64>,
}
impl RateSample {
    fn new(now: Instant, transferred: u64) -> Self {
        Self {
            last_tick: now,
            tick_bytes: transferred,
            latest_bytes: transferred,
            speed: None,
        }
    }
    fn update(&mut self, now: Instant, transferred: u64) {
        if transferred < self.tick_bytes {
            *self = Self::new(now, transferred);
        } else {
            self.latest_bytes = self.latest_bytes.max(transferred);
        }
    }
    fn tick(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last_tick);
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let delta = self.latest_bytes.saturating_sub(self.tick_bytes);
        let raw = delta as f64 / elapsed.as_secs_f64();
        self.speed = Some(if elapsed >= Duration::from_millis(2500) && delta == 0 {
            0
        } else if let Some(speed) = self.speed.filter(|speed| *speed != 0) {
            (0.3 * raw + 0.7 * speed as f64).round() as u64
        } else {
            raw.round() as u64
        });
        self.tick_bytes = self.latest_bytes;
        self.last_tick = now;
    }
}
struct Job {
    cancel: Cancellation,
    may_mutate: bool,
    is_listing: bool,
    edit_path: Option<String>,
    progress: TransferProgress,
    rate: Option<RateSample>,
}
struct FinishedProgress {
    progress: TransferProgress,
    expires: Option<Instant>,
}
pub enum BrowserDialog {
    NewFolder(String),
    Rename { from: String, name: String },
    Delete(Vec<String>),
}

pub struct Browser {
    id: u64,
    connection: Arc<SshConnection>,
    wake: Arc<dyn Fn() + Send + Sync>,
    tx: EventSender,
    rx: mpsc::Receiver<Event>,
    pub path: String,
    pub path_input: String,
    entries: Vec<FileEntry>,
    // Only needed when filtering changes the row-to-entry mapping.
    unhidden_indices: Option<Vec<usize>>,
    pub selected: BTreeSet<String>,
    pub selection_anchor: Option<String>,
    pub dialog: Option<BrowserDialog>,
    show_hidden: bool,
    pub error: Option<String>,
    edit_upload_error: Option<String>,
    jobs: BTreeMap<u64, Job>,
    finished_progress: Vec<FinishedProgress>,
    active_listing: Option<u64>,
    listing_path: String,
    edit_pending: HashMap<String, u64>,
    next_job: u64,
    refresh_pending: bool,
    watchers: HashMap<String, EditWatcher>,
    next_generation: u64,
    typeahead: Typeahead,
    listing_focused: bool,
}

#[derive(Default)]
struct Typeahead {
    query: String,
    last_input: Option<Instant>,
}
impl Typeahead {
    fn reset(&mut self) {
        self.query.clear();
        self.last_input = None;
    }

    fn find(
        &mut self,
        entries: &[FileEntry],
        show_hidden: bool,
        selected: &BTreeSet<String>,
        ch: char,
        now: Instant,
    ) -> Option<String> {
        if ch.is_control() || ch.len_utf16() != 1 {
            return None;
        }
        if self
            .last_input
            .is_some_and(|last| now.saturating_duration_since(last) >= Duration::from_secs(3))
        {
            self.reset();
        }
        let visible: Vec<_> = entries
            .iter()
            .filter(|entry| show_hidden || !entry.name.starts_with('.'))
            .collect();
        if visible.is_empty() {
            return None;
        }
        let start = visible
            .iter()
            .position(|entry| selected.contains(&entry.path))
            .unwrap_or(0);
        let single = ch.to_lowercase().collect::<String>();
        let next = format!("{}{}", self.query, single);
        let find = |query: &str| {
            visible[start..]
                .iter()
                .chain(visible[..start].iter())
                .find(|entry| entry.name.to_lowercase().starts_with(query))
                .map(|entry| entry.path.clone())
        };
        let exact = find(&next);
        let path = exact.clone().or_else(|| find(&single));
        if path.is_some() {
            self.query = if exact.is_some() { next } else { single };
            self.last_input = Some(now);
        } else {
            self.reset();
        }
        path
    }
}

fn retain_visible_selection(
    entries: &[FileEntry],
    selected: &mut BTreeSet<String>,
    anchor: &mut Option<String>,
) {
    let visible: HashSet<&str> = entries
        .iter()
        .filter(|entry| !entry.name.starts_with('.'))
        .map(|entry| entry.path.as_str())
        .collect();
    selected.retain(|path| visible.contains(path.as_str()));
    if !anchor
        .as_ref()
        .is_some_and(|path| visible.contains(path.as_str()))
    {
        *anchor = entries
            .iter()
            .rev()
            .find(|entry| selected.contains(&entry.path))
            .map(|entry| entry.path.clone());
    }
}

fn unhidden_indices(entries: &[FileEntry]) -> Option<Vec<usize>> {
    let first_hidden = entries
        .iter()
        .position(|entry| entry.name.starts_with('.'))?;
    Some(
        (0..first_hidden)
            .chain(
                entries
                    .iter()
                    .enumerate()
                    .skip(first_hidden + 1)
                    .filter_map(|(index, entry)| (!entry.name.starts_with('.')).then_some(index)),
            )
            .collect(),
    )
}

impl Browser {
    pub fn new(connection: Arc<SshConnection>, wake: impl Fn() + Send + Sync + 'static) -> Self {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let (tx, rx) = mpsc::channel();
        Self {
            id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            connection,
            wake: Arc::new(wake),
            tx: EventSender::new(tx),
            rx,
            path: ".".into(),
            path_input: ".".into(),
            entries: Vec::new(),
            unhidden_indices: None,
            selected: BTreeSet::new(),
            selection_anchor: None,
            dialog: None,
            show_hidden: false,
            error: None,
            edit_upload_error: None,
            jobs: BTreeMap::new(),
            finished_progress: Vec::new(),
            active_listing: None,
            listing_path: String::new(),
            edit_pending: HashMap::new(),
            next_job: 0,
            refresh_pending: false,
            watchers: HashMap::new(),
            next_generation: 0,
            typeahead: Typeahead::default(),
            listing_focused: false,
        }
    }
    /// Deliver an editor recovery notice even when the sidebar is hidden.
    pub fn take_edit_upload_error(&mut self) -> Option<String> {
        self.edit_upload_error.take()
    }

    pub fn is_busy(&self) -> bool {
        !self.jobs.is_empty()
    }
    pub fn is_listing(&self) -> bool {
        self.active_listing.is_some()
    }
    pub fn operations(&self) -> impl Iterator<Item = &TransferProgress> {
        self.jobs.values().map(|job| &job.progress)
    }
    pub fn displayed_operations(&self) -> impl Iterator<Item = &TransferProgress> {
        self.finished_progress
            .iter()
            .map(|item| &item.progress)
            .chain(self.operations())
    }
    pub fn progress_repaint_after(&self) -> Option<Duration> {
        let expiry = self
            .finished_progress
            .iter()
            .filter_map(|row| row.expires)
            .min();
        let running = self.operations().any(|operation| {
            operation.kind != ProgressKind::Other
                && operation.value.is_some()
                && operation.state == ProgressState::Running
        });
        expiry
            .map(|expiry| expiry.saturating_duration_since(Instant::now()))
            .into_iter()
            .chain(running.then_some(Duration::from_millis(250)))
            .min()
    }
    pub fn cancel_job(&mut self, id: u64) {
        if let Some(job) = self.jobs.get_mut(&id) {
            job.progress.state = ProgressState::Cancelling;
            job.cancel.cancel();
        }
    }
    pub fn refresh_path(&self) -> String {
        if self.is_listing() {
            self.listing_path.clone()
        } else {
            self.path.clone()
        }
    }
    pub fn dismiss(&mut self, id: u64) {
        if self
            .finished_progress
            .iter()
            .any(|row| row.progress.id == id && row.progress.error == self.error)
        {
            self.error = None;
        }
        self.finished_progress.retain(|item| item.progress.id != id);
    }
    pub fn id(&self) -> u64 {
        self.id
    }
    pub fn set_listing_focus(&mut self, focused: bool) {
        if self.listing_focused && !focused {
            self.typeahead.reset();
        }
        self.listing_focused = focused;
    }
    pub fn reset_typeahead(&mut self) {
        self.typeahead.reset();
    }
    pub fn entries(&self) -> &[FileEntry] {
        &self.entries
    }
    pub fn show_hidden(&self) -> bool {
        self.show_hidden
    }
    fn filtered_indices(&self) -> Option<&[usize]> {
        if self.show_hidden {
            None
        } else {
            self.unhidden_indices.as_deref()
        }
    }
    pub fn visible_count(&self) -> usize {
        self.filtered_indices()
            .map_or(self.entries.len(), <[_]>::len)
    }
    pub fn visible_entry(&self, row: usize) -> &FileEntry {
        let index = self.filtered_indices().map_or(row, |indices| indices[row]);
        &self.entries[index]
    }
    pub fn visible_position(&self, path: &str) -> Option<usize> {
        (0..self.visible_count()).find(|&row| self.visible_entry(row).path == path)
    }
    pub fn set_show_hidden(&mut self, show: bool) {
        if self.show_hidden == show {
            return;
        }
        let before = self.visible_count();
        if !show {
            retain_visible_selection(
                &self.entries,
                &mut self.selected,
                &mut self.selection_anchor,
            );
        }
        self.show_hidden = show;
        if before != self.visible_count() {
            self.typeahead.reset();
        }
    }
    pub fn select_by_typing(&mut self, ch: char, now: Instant) -> Option<String> {
        let path = self
            .typeahead
            .find(&self.entries, self.show_hidden, &self.selected, ch, now)?;
        self.selected.clear();
        self.selected.insert(path.clone());
        self.selection_anchor = Some(path.clone());
        Some(path)
    }
    pub fn cancel(&self) {
        for job in self.jobs.values() {
            job.cancel.cancel();
        }
    }
    pub fn start(&mut self, action: Action) -> Result<()> {
        let listing_path = match &action {
            Action::List(path) => Some(path.clone()),
            _ => None,
        };
        let is_listing = listing_path.is_some();
        let is_delete = matches!(&action, Action::Delete(_));
        let kind = match &action {
            Action::Upload { .. } | Action::PickUpload { .. } => ProgressKind::Upload,
            Action::Open { .. } | Action::Download { .. } | Action::PickDownload { .. } => {
                ProgressKind::Download
            }
            Action::Delete(_) => ProgressKind::Delete,
            _ => ProgressKind::Other,
        };
        let label = match &action {
            Action::List(_) => "Loading directory",
            Action::Mkdir(_) => "Creating folder",
            Action::Rename { .. } => "Renaming",
            Action::Delete(_) => "Deleting",
            Action::Upload { .. } | Action::PickUpload { .. } => "Uploading",
            Action::Download { .. } | Action::PickDownload { .. } => "Downloading",
            Action::Open { watch: true, .. } => "Preparing edit",
            Action::Open { watch: false, .. } => "Opening file",
        }
        .to_string();
        let edit_path = match &action {
            Action::Open {
                entry, watch: true, ..
            } => Some(entry.path.clone()),
            _ => None,
        };
        let may_mutate = matches!(
            &action,
            Action::Mkdir(_)
                | Action::Rename { .. }
                | Action::Delete(_)
                | Action::Upload { .. }
                | Action::PickUpload { .. }
        );
        let connection = self.connection.clone();
        let terminal_id = self.id;
        let previous = if let Action::Open {
            entry, watch: true, ..
        } = &action
        {
            self.watchers.remove(&entry.path).map(|watcher| {
                watcher.cancel.cancel();
                watcher.task
            })
        } else {
            None
        };
        let sender = self.tx.clone();
        let wake = self.wake.clone();
        let cancel = Cancellation::default();
        let cancel_worker = cancel.clone();
        self.next_job = self
            .next_job
            .checked_add(1)
            .context("SFTP operation ID exhausted")?;
        let id = self.next_job;
        self.error = None;
        worker_runtime()?.spawn(async move {
            let result = std::panic::AssertUnwindSafe(async {
                if let Some(previous) = previous {
                    let _ = previous.await;
                }
                execute(
                    connection,
                    action,
                    &cancel_worker,
                    &sender,
                    &wake,
                    id,
                    terminal_id,
                )
                .await
            })
            .catch_unwind()
            .await;
            let result = match result {
                Ok(result) => result.map_err(|error| format!("{error:#}")),
                Err(_) => Err("SFTP worker failed".into()),
            };
            let _ = sender.send(Event::Finished { id, result });
            wake();
        });
        if let Some(path) = listing_path {
            self.listing_path = path;
            if let Some(previous) = self.active_listing.replace(id) {
                self.cancel_job(previous);
            }
        }
        if let Some(path) = &edit_path {
            if let Some(previous) = self.edit_pending.insert(path.clone(), id) {
                self.cancel_job(previous);
            }
        }
        self.jobs.insert(
            id,
            Job {
                cancel,
                may_mutate,
                is_listing,
                edit_path,
                rate: None,
                progress: TransferProgress {
                    id,
                    label,
                    value: None,
                    is_listing,
                    is_delete,
                    kind,
                    state: ProgressState::Running,
                    error: None,
                    bytes_per_second: None,
                },
            },
        );
        Ok(())
    }
    /// Apply worker results and return true when a mutation requires refresh.
    pub fn poll(&mut self) -> bool {
        let now = Instant::now();
        self.finished_progress
            .retain(|item| item.expires.is_none_or(|expiry| expiry > now));
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Progress(id) => {
                    let Some((label, value)) = self.tx.latest.lock().unwrap().remove(&id) else {
                        continue;
                    };
                    if let Some(job) = self.jobs.get_mut(&id) {
                        if matches!(
                            job.progress.kind,
                            ProgressKind::Upload | ProgressKind::Download
                        ) {
                            if job.progress.label != label {
                                job.rate = None;
                            }
                            let rate = job
                                .rate
                                .get_or_insert_with(|| RateSample::new(now, value.transferred));
                            rate.update(now, value.transferred);
                        }
                        job.progress.label = label;
                        job.progress.value = Some(value);
                    }
                }
                Event::Finished { id, result } => {
                    let Some(job) = self.jobs.remove(&id) else {
                        continue;
                    };
                    let cancelled = job.cancel.is_cancelled()
                        && result.as_ref().err().is_some_and(|error| {
                            matches!(
                                error.as_str(),
                                "Transfer canceled"
                                    | "Upload canceled"
                                    | "Download canceled"
                                    | "Delete canceled"
                            )
                        });
                    let stale_listing = job.is_listing && self.active_listing != Some(id);
                    if self.active_listing == Some(id) {
                        self.active_listing = None;
                    }
                    let stale_edit = job
                        .edit_path
                        .as_ref()
                        .is_some_and(|path| self.edit_pending.get(path) != Some(&id));
                    if let Some(path) = &job.edit_path {
                        if !stale_edit {
                            self.edit_pending.remove(path);
                        }
                    }
                    if stale_listing || stale_edit {
                        continue;
                    }
                    self.finish_progress(
                        job.progress,
                        result.as_ref().err().map(String::as_str),
                        cancelled,
                        now,
                    );
                    match result {
                        Ok(Outcome::Listing(listing)) => {
                            if cancelled {
                                continue;
                            }
                            let before = self.visible_count();
                            self.unhidden_indices = unhidden_indices(&listing.entries);
                            self.entries = listing.entries;
                            if self.path != listing.path || before != self.visible_count() {
                                self.typeahead.reset();
                            }
                            self.path = listing.path;
                            self.path_input = self.path.clone();
                            self.selected.clear();
                            self.selection_anchor = None;
                        }
                        Ok(Outcome::Changed) => self.refresh_pending = true,
                        Ok(Outcome::NoChange) => (),
                        Ok(Outcome::PreparedEdit {
                            remote,
                            local,
                            editor,
                            baseline,
                        }) => {
                            if !cancelled {
                                if let Err(error) =
                                    self.start_watching(remote, local.clone(), editor, baseline)
                                {
                                    self.error = Some(format!(
                                        "Unable to start edit watcher: {error:#}. Local copy: {}",
                                        local.display()
                                    ));
                                }
                            }
                        }
                        Err(error) => {
                            if !cancelled {
                                self.error = Some(error);
                            }
                            self.refresh_pending |= job.may_mutate;
                        }
                    }
                }
                Event::EditUploadStarted {
                    remote,
                    generation,
                    registered,
                } => {
                    if !self.watchers.get(&remote).is_some_and(|watcher| {
                        watcher.generation == generation && !watcher.cancel.is_cancelled()
                    }) {
                        continue;
                    }
                    let Some(id) = self.next_job.checked_add(1) else {
                        self.error = Some("SFTP operation ID exhausted".into());
                        continue;
                    };
                    self.next_job = id;
                    let cancel = Cancellation::default();
                    if registered.send((id, cancel.clone())).is_ok() {
                        self.jobs.insert(
                            id,
                            Job {
                                cancel,
                                may_mutate: false,
                                is_listing: false,
                                edit_path: None,
                                rate: None,
                                progress: TransferProgress {
                                    id,
                                    label: edit_upload_label(&remote).to_owned(),
                                    value: Some(Progress {
                                        transferred: 0,
                                        total: None,
                                    }),
                                    is_listing: false,
                                    is_delete: false,
                                    kind: ProgressKind::Upload,
                                    state: ProgressState::Running,
                                    error: None,
                                    bytes_per_second: None,
                                },
                            },
                        );
                    }
                }
                Event::EditUploadFinished {
                    id,
                    remote,
                    generation,
                    result,
                } => {
                    let Some(job) = self.jobs.remove(&id) else {
                        continue;
                    };
                    let cancelled = job.cancel.is_cancelled() && result.is_err();
                    self.finish_progress(
                        job.progress,
                        result.as_ref().err().map(String::as_str),
                        cancelled,
                        now,
                    );
                    if let Some(watcher) = self
                        .watchers
                        .get_mut(&remote)
                        .filter(|watcher| watcher.generation == generation)
                    {
                        match result {
                            Ok(()) => {
                                if watcher
                                    .error
                                    .take()
                                    .is_some_and(|error| self.error.as_ref() == Some(&error))
                                {
                                    self.error = None;
                                }
                                self.refresh_pending |= parent_path(&remote) == self.path;
                            }
                            Err(error) if !cancelled => {
                                self.edit_upload_error = Some(error.clone());
                                watcher.error = Some(error.clone());
                                self.error = Some(error);
                            }
                            Err(_) => (),
                        }
                    }
                }
                Event::EditorError {
                    remote,
                    local,
                    generation,
                    error,
                } => {
                    if let Some(watcher) = self
                        .watchers
                        .get_mut(&remote)
                        .filter(|watcher| watcher.generation == generation)
                    {
                        watcher.cancel.cancel();
                        let message =
                            format!("{error} ({remote}). Local copy: {}", local.display());
                        watcher.error = Some(message.clone());
                        self.error = Some(message);
                    }
                }
            }
        }
        for job in self.jobs.values_mut() {
            if let Some(rate) = &mut job.rate {
                rate.tick(now);
                job.progress.bytes_per_second = rate.speed;
            }
        }
        if self.refresh_pending && self.active_listing.is_none() {
            self.refresh_pending = false;
            true
        } else {
            false
        }
    }
    fn finish_progress(
        &mut self,
        mut progress: TransferProgress,
        error: Option<&str>,
        cancelled: bool,
        now: Instant,
    ) {
        if progress.value.is_none() || progress.kind == ProgressKind::Other {
            return;
        }
        progress.state = if cancelled {
            ProgressState::Cancelled
        } else if let Some(error) = error {
            progress.error = Some(error.to_owned());
            ProgressState::Failed
        } else {
            ProgressState::Completed
        };
        progress.bytes_per_second = None;
        self.retain_finished(progress, now);
    }

    fn retain_finished(&mut self, progress: TransferProgress, now: Instant) {
        let delay = match progress.state {
            ProgressState::Cancelled => Some(1000),
            ProgressState::Failed => None,
            _ => Some(1800),
        };
        // A repeatedly failing editor save should refresh one persistent
        // notification, not retain another copy of the same recovery message.
        if progress.error.is_some() {
            self.finished_progress.retain(|row| {
                row.progress.kind != progress.kind || row.progress.error != progress.error
            });
        }
        self.finished_progress.push(FinishedProgress {
            progress,
            expires: delay.map(|ms| now + Duration::from_millis(ms)),
        });
        while self.finished_progress.len() > 6 {
            let Some(index) = self
                .finished_progress
                .iter()
                .position(|row| row.expires.is_some())
            else {
                break;
            };
            self.finished_progress.remove(index);
        }
    }
    pub fn selected_entries(&self) -> Vec<FileEntry> {
        self.entries
            .iter()
            .filter(|entry| self.selected.contains(&entry.path))
            .cloned()
            .collect()
    }

    fn start_watching(
        &mut self,
        remote: String,
        local: PathBuf,
        editor: Option<String>,
        baseline: Fingerprint,
    ) -> Result<()> {
        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;
        let cancel = Cancellation::default();
        let worker_cancel = cancel.clone();
        let connection = self.connection.clone();
        let sender = self.tx.clone();
        let wake = self.wake.clone();
        let remote_worker = remote.clone();
        let local_worker = local.clone();
        let task = worker_runtime()?.spawn(async move {
            let watch_path = local_worker.clone();
            edit_watch::watch(
                &watch_path,
                baseline,
                &worker_cancel,
                Duration::from_millis(250),
                Duration::from_millis(500),
                || {
                    upload_edit(
                        &connection,
                        &local_worker,
                        &remote_worker,
                        generation,
                        &worker_cancel,
                        &sender,
                        &wake,
                    )
                },
                |_| {},
            )
            .await;
        });
        self.watchers.insert(
            remote.clone(),
            EditWatcher {
                generation,
                error: None,
                cancel: cancel.clone(),
                task,
            },
        );
        let sender = self.tx.clone();
        let wake = self.wake.clone();
        let launch_local = local.clone();
        let launch_remote = remote.clone();
        worker_runtime()?.spawn_blocking(move || {
            if cancel.is_cancelled() {
                return;
            }
            if let Err(error) = open_local(&launch_local, editor) {
                let _ = sender.send(Event::EditorError {
                    remote: launch_remote,
                    local: launch_local,
                    generation,
                    error: format!("Could not open editor: {error:#}"),
                });
                wake();
            }
        });
        Ok(())
    }
}
impl Drop for Browser {
    fn drop(&mut self) {
        self.cancel();
        for watcher in self.watchers.values() {
            watcher.cancel.cancel();
        }
    }
}

fn edit_upload_label(remote: &str) -> &str {
    remote.rsplit('/').next().unwrap_or(remote)
}

async fn upload_edit(
    connection: &Arc<SshConnection>,
    local: &Path,
    remote: &str,
    generation: u64,
    watcher_cancel: &Cancellation,
    sender: &EventSender,
    wake: &Arc<dyn Fn() + Send + Sync>,
) -> Result<()> {
    let (registered, response) = tokio::sync::oneshot::channel();
    sender
        .send(Event::EditUploadStarted {
            remote: remote.to_owned(),
            generation,
            registered,
        })
        .map_err(|_| anyhow!("SFTP browser closed"))?;
    wake();
    let (id, cancel) = response.await.context("edit upload no longer active")?;
    let transfer = async {
        let mut last = Instant::now()
            .checked_sub(Duration::from_millis(100))
            .unwrap_or_else(Instant::now);
        crate::sftp::upload_file(connection, local, remote, &cancel, |value| {
            emit_progress(
                sender,
                wake,
                &mut last,
                edit_upload_label(remote),
                value,
                id,
            );
        })
        .await
    };
    tokio::pin!(transfer);
    let result = tokio::select! {
        biased;
        _ = watcher_cancel.run(std::future::pending::<()>()) => {
            cancel.cancel();
            transfer.await
        }
        result = &mut transfer => result,
    };
    let display_result = result.as_ref().map(|_| ()).map_err(|error| {
        format!(
            "Failed to upload edited file: {error:#} ({remote}). Local copy: {}",
            local.display()
        )
    });
    let _ = sender.send(Event::EditUploadFinished {
        id,
        remote: remote.to_owned(),
        generation,
        result: display_result,
    });
    wake();
    result
}

fn local_copy_directory(terminal_id: u64, edit: bool) -> Result<tempfile::TempDir> {
    let parent = std::env::temp_dir()
        .join("xxterm")
        .join("downloads")
        .join(terminal_id.to_string())
        .join(if edit { "edit" } else { "open" });
    std::fs::create_dir_all(&parent).context("create local download directory")?;
    let name = if edit {
        transfer_staging_name()?
    } else {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_string()
    };
    tempfile::Builder::new()
        .prefix(&name)
        .rand_bytes(0)
        .tempdir_in(parent)
        .context("create local copy directory")
}

async fn execute(
    connection: Arc<SshConnection>,
    action: Action,
    cancel: &Cancellation,
    sender: &EventSender,
    wake: &Arc<dyn Fn() + Send + Sync>,
    id: u64,
    terminal_id: u64,
) -> Result<Outcome> {
    let action = match action {
        Action::PickUpload { remote_dir } => {
            let chosen = cancel
                .run(
                    rfd::AsyncFileDialog::new()
                        .set_title("Select files to upload")
                        .pick_files(),
                )
                .await?;
            let Some(chosen) = chosen else {
                return Ok(Outcome::NoChange);
            };
            Action::Upload {
                files: chosen
                    .into_iter()
                    .map(|file| file.path().to_path_buf())
                    .collect(),
                remote_dir,
            }
        }
        Action::PickDownload { entries } => {
            let chosen = cancel
                .run(
                    rfd::AsyncFileDialog::new()
                        .set_title("Download to")
                        .pick_folder(),
                )
                .await?;
            let Some(chosen) = chosen else {
                return Ok(Outcome::NoChange);
            };
            Action::Download {
                entries,
                destination: chosen.path().to_path_buf(),
            }
        }
        action => action,
    };
    let preparing = match &action {
        Action::Open { entry, .. } => Some(entry.name.as_str()),
        Action::Upload { .. } | Action::Download { .. } => Some("Preparing files"),
        Action::Delete(_) => Some("Deleting"),
        _ => None,
    };
    if let Some(label) = preparing {
        sender.progress(
            id,
            label.to_owned(),
            Progress {
                transferred: 0,
                total: None,
            },
            wake,
        );
    }
    if let Action::Upload { files, remote_dir } = action {
        let mut names = HashSet::new();
        let mut pairs = Vec::new();
        for path in files {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| anyhow!("Local filename is not valid UTF-8"))?;
            if !safe_name(name) || !names.insert(name.to_owned()) {
                bail!("Duplicate or invalid upload filename: {name}");
            }
            let remote = join_remote(&remote_dir, name)?;
            pairs.push((path, remote));
        }
        let mut failures = Vec::new();
        let total = pairs.len();
        let mut uploaded = 0;
        let notify = |label: String| {
            sender.progress(
                id,
                label,
                Progress {
                    transferred: 0,
                    total: None,
                },
                wake,
            );
        };
        for (local, remote) in pairs {
            if cancel.is_cancelled() {
                bail!("Upload canceled");
            }
            let label = local
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let mut last = Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now);
            if let Ok(metadata) = tokio::fs::metadata(&local).await {
                emit_progress(
                    sender,
                    wake,
                    &mut last,
                    &label,
                    Progress {
                        transferred: 0,
                        total: Some(metadata.len()),
                    },
                    id,
                );
            }
            let result = crate::sftp::upload_file(&connection, &local, &remote, cancel, |value| {
                emit_progress(sender, wake, &mut last, &label, value, id)
            })
            .await;
            if result.is_ok() {
                uploaded += 1;
            }
            if let Err(error) = result {
                if cancel.is_cancelled() {
                    bail!("Upload canceled");
                }
                failures.push(format!("{} ({error:#})", local.display()));
            }
        }
        notify(format!("{uploaded} of {total} files uploaded"));
        match failures.as_slice() {
            [] => (),
            [failure] => bail!("Failed to upload: {failure}"),
            _ => bail!(
                "Failed to upload {} files: {}",
                failures.len(),
                failures.join("; ")
            ),
        }
        return Ok(Outcome::Changed);
    }
    let client = cancel.run(SftpClient::open(connection)).await??;
    match action {
        Action::Open {
            entry,
            editor,
            watch,
        } => {
            if entry.is_dir || !safe_name(&entry.name) {
                bail!("Invalid file to open");
            }
            let directory = local_copy_directory(terminal_id, watch)?;
            let local = directory.path().join(sanitize_local_name(&entry.name));
            let mut last = Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now);
            client
                .download(&entry.path, &local, ExistingFile::Refuse, cancel, |value| {
                    emit_progress(sender, wake, &mut last, &entry.name, value, id);
                })
                .await?;
            let baseline = edit_watch::fingerprint(&local)
                .await
                .context("inspect downloaded file")?;
            let _ = directory.keep();
            if watch {
                Ok(Outcome::PreparedEdit {
                    remote: entry.path,
                    local,
                    editor,
                    baseline,
                })
            } else {
                open_local(&local, None)
                    .with_context(|| format!("open local copy {}", local.display()))?;
                Ok(Outcome::NoChange)
            }
        }
        Action::List(path) => Ok(Outcome::Listing(cancel.run(client.list(&path)).await??)),
        Action::Mkdir(path) => {
            cancel.run(client.mkdir(&path)).await??;
            Ok(Outcome::Changed)
        }
        Action::Rename { from, to } => {
            cancel.run(client.rename(&from, &to)).await??;
            Ok(Outcome::Changed)
        }
        Action::Delete(paths) => {
            let mut failures = Vec::new();
            let total = paths.len() as u64;
            let mut last = Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now);
            emit_progress(
                sender,
                wake,
                &mut last,
                "Deleting...",
                Progress {
                    transferred: 0,
                    total: Some(total),
                },
                id,
            );
            for (index, path) in paths.into_iter().enumerate() {
                if cancel.is_cancelled() {
                    bail!("Delete canceled");
                }
                if let Err(error) = client.remove_tree(&path, cancel).await {
                    if cancel.is_cancelled() {
                        return Err(error);
                    }
                    failures.push(format!("{path}: {error:#}"));
                }
                // Count attempted top-level items, as the reference does.
                last = Instant::now()
                    .checked_sub(Duration::from_secs(1))
                    .unwrap_or_else(Instant::now);
                emit_progress(
                    sender,
                    wake,
                    &mut last,
                    "Deleting...",
                    Progress {
                        transferred: index as u64 + 1,
                        total: Some(total),
                    },
                    id,
                );
            }
            if !failures.is_empty() {
                bail!("Some items could not be deleted: {}", failures.join("; "));
            }
            Ok(Outcome::Changed)
        }
        Action::Upload { .. } => unreachable!(),
        Action::Download {
            entries,
            destination,
        } => {
            let mut names = HashSet::new();
            let mut pairs = Vec::new();
            for entry in entries {
                if !safe_name(&entry.name) {
                    bail!("Invalid remote filename");
                }
                let name = sanitize_local_name(&entry.name);
                let collision = if cfg!(windows) {
                    name.to_lowercase()
                } else {
                    name.clone()
                };
                if !names.insert(collision) {
                    bail!("Selected filenames collide after sanitization");
                }
                pairs.push((entry, destination.join(name)));
            }
            let mut failures = Vec::new();
            let mut total_files = 0u64;
            let mut last = Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now);
            emit_progress(
                sender,
                wake,
                &mut last,
                "Starting download...",
                Progress {
                    transferred: 0,
                    total: None,
                },
                id,
            );
            let mut last_label = String::new();
            for (entry, path) in pairs {
                let report = client
                    .download_tree(
                        &entry.path,
                        &path,
                        ExistingFile::Replace,
                        cancel,
                        |path, value, kind| {
                            let label = path
                                .split('/')
                                .rfind(|segment| !segment.is_empty() && *segment != ".")
                                .map(sanitize_local_name)
                                .unwrap_or_else(|| "root".to_owned());
                            let label = if kind == DownloadProgressKind::Directory {
                                format!("Scanning {label}")
                            } else {
                                label
                            };
                            if label != last_label
                                || kind == DownloadProgressKind::Directory
                                || value.transferred == 0
                            {
                                last = Instant::now()
                                    .checked_sub(Duration::from_secs(1))
                                    .unwrap_or_else(Instant::now);
                            }
                            last_label = label.clone();
                            emit_progress(sender, wake, &mut last, &label, value, id);
                        },
                    )
                    .await?;
                total_files = total_files.saturating_add(report.files_downloaded);
                failures.extend(
                    report
                        .failures
                        .into_iter()
                        .map(|(path, error)| format!("{path}: {error}")),
                );
            }
            let label = match total_files {
                0 => "Download complete".to_owned(),
                1 => "1 file downloaded".to_owned(),
                n => format!("{n} files downloaded"),
            };
            emit_progress(
                sender,
                wake,
                &mut last,
                &label,
                Progress {
                    transferred: 1,
                    total: Some(1),
                },
                id,
            );
            if !failures.is_empty() {
                bail!(
                    "Some items could not be downloaded: {}",
                    failures.join("; ")
                );
            }
            Ok(Outcome::NoChange)
        }
        Action::PickUpload { .. } | Action::PickDownload { .. } => unreachable!(),
    }
}

fn open_local(path: &std::path::Path, editor: Option<String>) -> Result<()> {
    match editor.filter(|value| !value.trim().is_empty()) {
        Some(editor) => open::with_detached(path, editor).context("launch selected editor"),
        None => open::that_detached(path).context("launch default application"),
    }
}

fn emit_progress(
    sender: &EventSender,
    wake: &Arc<dyn Fn() + Send + Sync>,
    last: &mut Instant,
    label: &str,
    value: Progress,
    id: u64,
) {
    if last.elapsed() >= Duration::from_millis(100) || value.total == Some(value.transferred) {
        *last = Instant::now();
        sender.progress(id, label.to_string(), value, wake);
    }
}

pub fn join_remote(parent: &str, name: &str) -> Result<String> {
    if !safe_name(name) {
        bail!("Name must be a single path component");
    }
    Ok(if parent == "/" {
        format!("/{name}")
    } else {
        format!("{}/{name}", parent.trim_end_matches('/'))
    })
}
pub fn parent_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some(("", _)) | None => "/".into(),
        Some((parent, _)) => parent.into(),
    }
}
fn safe_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn open_copies_use_the_terminal_download_directory() {
        let id = u64::MAX;
        let copy = local_copy_directory(id, false).unwrap();
        let parent = std::env::temp_dir()
            .join("xxterm/downloads")
            .join(id.to_string())
            .join("open");
        assert_eq!(copy.path().parent(), Some(parent.as_path()));
        assert!(copy
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .parse::<u128>()
            .is_ok());
    }

    #[test]
    fn transfer_rate_samples_smooth_reset_and_decay() {
        let start = Instant::now();
        let mut rate = RateSample::new(start, 0);
        rate.update(start + Duration::from_millis(500), 1000);
        rate.tick(start + Duration::from_secs(1));
        assert_eq!(rate.speed, Some(1000));
        rate.update(start + Duration::from_millis(1500), 3000);
        rate.tick(start + Duration::from_secs(2));
        assert_eq!(rate.speed, Some(1300));
        rate.tick(start + Duration::from_secs(5));
        assert_eq!(rate.speed, Some(0));
        rate.update(start + Duration::from_secs(6), 20);
        assert_eq!(rate.speed, None);
        rate.update(start + Duration::from_secs(7), 1020);
        rate.tick(start + Duration::from_secs(7));
        assert_eq!(rate.speed, Some(1000));
    }
    fn entry(name: &str) -> FileEntry {
        FileEntry {
            name: name.into(),
            path: format!("/dir/{name}"),
            is_dir: false,
            is_symlink: false,
            size: None,
            modified: None,
        }
    }
    #[test]
    fn typeahead_matches_visible_names_and_resets_after_inactivity() {
        let entries = vec![
            entry(".hidden"),
            entry("alpha"),
            entry("alpine"),
            entry("Beta"),
            entry("éclair"),
        ];
        let now = Instant::now();
        let mut selected = BTreeSet::new();
        let mut typeahead = Typeahead::default();
        assert_eq!(
            typeahead
                .find(&entries, false, &selected, 'a', now)
                .as_deref(),
            Some("/dir/alpha")
        );
        selected.insert("/dir/alpha".into());
        assert_eq!(
            typeahead
                .find(
                    &entries,
                    false,
                    &selected,
                    'l',
                    now + Duration::from_millis(100)
                )
                .as_deref(),
            Some("/dir/alpha")
        );
        assert_eq!(
            typeahead
                .find(
                    &entries,
                    false,
                    &selected,
                    'p',
                    now + Duration::from_millis(200)
                )
                .as_deref(),
            Some("/dir/alpha")
        );
        assert_eq!(
            typeahead
                .find(
                    &entries,
                    false,
                    &selected,
                    'i',
                    now + Duration::from_millis(300)
                )
                .as_deref(),
            Some("/dir/alpine")
        );
        assert_eq!(
            typeahead
                .find(
                    &entries,
                    false,
                    &selected,
                    'b',
                    now + Duration::from_secs(4)
                )
                .as_deref(),
            Some("/dir/Beta")
        );
        assert_eq!(
            typeahead.find(
                &entries,
                false,
                &selected,
                '.',
                now + Duration::from_secs(8)
            ),
            None
        );
        assert_eq!(
            typeahead
                .find(&entries, true, &selected, '.', now + Duration::from_secs(9))
                .as_deref(),
            Some("/dir/.hidden")
        );
        assert_eq!(
            typeahead
                .find(
                    &entries,
                    false,
                    &selected,
                    'É',
                    now + Duration::from_secs(13)
                )
                .as_deref(),
            Some("/dir/éclair")
        );
        assert_eq!(
            typeahead.find(
                &entries,
                true,
                &selected,
                '\n',
                now + Duration::from_secs(14)
            ),
            None
        );
    }
    #[test]
    fn hiding_files_removes_them_from_bulk_selection_and_repairs_anchor() {
        let entries = vec![entry(".hidden"), entry("alpha"), entry("beta")];
        let mut selected = BTreeSet::from([
            "/dir/.hidden".into(),
            "/dir/alpha".into(),
            "/dir/beta".into(),
        ]);
        let mut anchor = Some("/dir/.hidden".into());
        retain_visible_selection(&entries, &mut selected, &mut anchor);
        assert_eq!(
            selected,
            BTreeSet::from(["/dir/alpha".into(), "/dir/beta".into()])
        );
        assert_eq!(anchor.as_deref(), Some("/dir/beta"));
        selected.clear();
        anchor = None;
        retain_visible_selection(&entries, &mut selected, &mut anchor);
        assert_eq!(anchor, None);
    }
    #[test]
    fn paths_stay_inside_selected_remote_directory() {
        assert_eq!(
            join_remote("/home/user", "file").unwrap(),
            "/home/user/file"
        );
        assert_eq!(join_remote("/", "file").unwrap(), "/file");
        for invalid in ["", ".", "..", "../file", "a/b"] {
            assert!(join_remote("/home", invalid).is_err());
        }
        assert_eq!(join_remote("/home", "a\\b").unwrap(), "/home/a\\b");
        assert_eq!(parent_path("/home/user/"), "/home");
        assert_eq!(parent_path("/home"), "/");
    }
}

#[test]
fn progress_burst_preserves_latest_before_completion() {
    let (tx, rx) = mpsc::channel();
    let sender = EventSender::new(tx);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    for transferred in 0..100_000 {
        sender.progress(
            7,
            transferred.to_string(),
            Progress {
                transferred,
                total: None,
            },
            &wake,
        );
    }
    assert!(sender
        .send(Event::Finished {
            id: 7,
            result: Ok(Outcome::NoChange)
        })
        .is_ok());
    assert!(matches!(rx.try_recv(), Ok(Event::Progress(7))));
    assert_eq!(
        sender
            .latest
            .lock()
            .unwrap()
            .remove(&7)
            .unwrap()
            .1
            .transferred,
        99_999
    );
    assert!(matches!(rx.try_recv(), Ok(Event::Finished { id: 7, .. })));
    assert!(rx.try_recv().is_err());
}
