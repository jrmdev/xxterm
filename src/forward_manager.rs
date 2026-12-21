//! Forwarding jobs share local/SOCKS transports per saved session.
use crate::{
    forward,
    session_store::PortForward,
    ssh::{ConnectionSpec, SshConnection},
};
use anyhow::{anyhow, bail, Context, Result};
use std::{
    collections::HashMap,
    sync::{mpsc, Arc},
    time::Duration,
};
use tokio::sync::{watch, OnceCell};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Starting,
    Active { bound_port: u16 },
    Stopping,
    Stopped,
    Failed(String),
}

struct Event {
    id: i64,
    generation: u64,
    status: Status,
}
struct Job {
    generation: u64,
    stop: watch::Sender<bool>,
    status: Status,
    owner: Option<u64>,
    session_id: i64,
    launch: Option<Launch>,
    restart: Option<PortForward>,
}

struct Transport {
    connection: OnceCell<Result<Arc<SshConnection>, String>>,
    confirming_key: watch::Sender<bool>,
}

impl Transport {
    fn new(connection: Option<Arc<SshConnection>>) -> Arc<Self> {
        Arc::new(Self {
            connection: OnceCell::new_with(connection.map(Ok)),
            confirming_key: watch::channel(false).0,
        })
    }
}

#[derive(Clone)]
struct Launch {
    chain: Arc<Vec<ConnectionSpec>>,
    transport: Arc<Transport>,
    remote: bool,
    dedicated: bool,
}

impl Launch {
    fn usable(&self) -> bool {
        match self.transport.connection.get() {
            None => true,
            Some(Ok(connection)) => !connection.is_closed(),
            Some(Err(_)) => false,
        }
    }
}

pub struct ForwardManager {
    jobs: HashMap<i64, Job>,
    tx: mpsc::Sender<Event>,
    rx: mpsc::Receiver<Event>,
    next_generation: u64,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl ForwardManager {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            jobs: HashMap::new(),
            tx,
            rx,
            next_generation: 0,
            wake: Arc::new(wake),
        }
    }

    pub fn status(&self, id: i64) -> Status {
        self.jobs
            .get(&id)
            .map(|job| job.status.clone())
            .unwrap_or(Status::Stopped)
    }

    pub fn start(&mut self, definition: PortForward, chain: Vec<ConnectionSpec>) -> Result<()> {
        self.start_owned(definition, chain, None, None)
    }

    pub fn start_shared(
        &mut self,
        definition: PortForward,
        connection: Arc<SshConnection>,
    ) -> Result<()> {
        self.start_owned(definition, Vec::new(), None, Some(connection))
    }

    pub fn start_auto(
        &mut self,
        definition: PortForward,
        chain: Vec<ConnectionSpec>,
        owner: u64,
    ) -> Result<()> {
        self.start_owned(definition, chain, Some(owner), None)
    }

    pub fn start_auto_shared(
        &mut self,
        definition: PortForward,
        connection: Arc<SshConnection>,
        owner: u64,
    ) -> Result<()> {
        self.start_owned(definition, Vec::new(), Some(owner), Some(connection))
    }

    fn start_owned(
        &mut self,
        definition: PortForward,
        chain: Vec<ConnectionSpec>,
        owner: Option<u64>,
        shared_connection: Option<Arc<SshConnection>>,
    ) -> Result<()> {
        if let Some(job) = self.jobs.get_mut(&definition.id) {
            if job.status == Status::Stopping {
                bail!(
                    "Port forward {} is still stopping. Retry after it stops.",
                    definition.id
                );
            }
            if matches!(job.status, Status::Starting | Status::Active { .. }) {
                if owner.is_none() {
                    job.owner = None;
                }
                return Ok(());
            }
        }
        let remote = definition.forward_type == "remote";
        let dedicated = shared_connection.is_none();
        let transport = if let Some(connection) = shared_connection {
            Transport::new(Some(connection))
        } else {
            self.jobs
                .values()
                .filter(|job| job.session_id == definition.session_id)
                .filter_map(|job| job.launch.as_ref())
                .find(|launch| !remote && !launch.remote && launch.dedicated && launch.usable())
                .map(|launch| launch.transport.clone())
                .unwrap_or_else(|| Transport::new(None))
        };
        self.launch(
            definition,
            owner,
            Launch {
                chain: Arc::new(chain),
                transport,
                remote,
                dedicated,
            },
        )
    }

    fn launch(
        &mut self,
        definition: PortForward,
        owner: Option<u64>,
        mut launch: Launch,
    ) -> Result<()> {
        validate(&definition)?;
        launch.remote = definition.forward_type == "remote";
        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;
        let id = definition.id;
        let session_id = definition.session_id;
        let (stop, stop_rx) = watch::channel(false);
        let sender = self.tx.clone();
        let wake = self.wake.clone();
        let worker_launch = launch.clone();
        let deadline = tokio::time::Instant::now() + forward::START_TIMEOUT;
        std::thread::Builder::new()
            .name(format!("xxterm-forward-{id}"))
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .context("start forward runtime")?;
                    runtime.block_on(run(
                        definition,
                        worker_launch,
                        stop_rx,
                        deadline,
                        &sender,
                        &wake,
                        generation,
                    ))
                }));
                let status = match result {
                    Ok(Ok(())) => Status::Stopped,
                    Ok(Err(error)) => Status::Failed(format!("{error:#}")),
                    Err(_) => Status::Failed("Forward worker failed".into()),
                };
                emit(&sender, &wake, id, generation, status);
            })
            .context("spawn forward worker")?;
        self.jobs.insert(
            id,
            Job {
                generation,
                stop,
                status: Status::Starting,
                owner,
                session_id,
                launch: Some(launch),
                restart: None,
            },
        );
        Ok(())
    }

    pub fn restart_if_running(&mut self, definition: PortForward) {
        if let Some(job) = self.jobs.get_mut(&definition.id) {
            if matches!(job.status, Status::Starting | Status::Active { .. })
                || job.restart.is_some()
            {
                job.restart = Some(definition);
                job.status = Status::Stopping;
                job.stop.send_replace(true);
            }
        }
    }

    pub fn stop(&mut self, id: i64) {
        if let Some(job) = self.jobs.get_mut(&id) {
            if !Self::stop_job(job) {
                self.jobs.remove(&id);
            }
        }
    }

    pub fn stop_session(&mut self, session_id: i64) {
        self.jobs
            .retain(|_, job| job.session_id != session_id || Self::stop_job(job));
    }

    pub fn stop_owned(&mut self, owner: u64) {
        for job in self
            .jobs
            .values_mut()
            .filter(|job| job.owner == Some(owner))
        {
            Self::stop_job(job);
        }
    }

    fn stop_job(job: &mut Job) -> bool {
        job.restart = None;
        match job.status {
            Status::Starting | Status::Active { .. } => {
                job.status = Status::Stopping;
                job.stop.send_replace(true);
                true
            }
            Status::Stopping => true,
            Status::Stopped | Status::Failed(_) => false,
        }
    }

    pub fn poll(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            let Some(job) = self.jobs.get_mut(&event.id) else {
                continue;
            };
            if job.generation != event.generation {
                continue;
            }
            let stopping = job.status == Status::Stopping;
            if matches!(event.status, Status::Active { .. }) {
                if !stopping {
                    job.status = event.status;
                }
                continue;
            }
            job.status = if stopping {
                Status::Stopped
            } else {
                event.status
            };
            // Missing jobs already report Stopped. Release the stop sender and
            // launch state for deleted rules instead of retaining every old ID.
            if job.status == Status::Stopped && job.restart.is_none() {
                self.jobs.remove(&event.id);
                continue;
            }
            let Some(launch) = job.launch.take() else {
                continue;
            };
            let Some(updated) = job.restart.take() else {
                continue;
            };
            let owner = job.owner;
            let result = if launch.dedicated
                && (launch.remote || updated.forward_type == "remote" || !launch.usable())
            {
                self.start_owned(updated, (*launch.chain).clone(), owner, None)
            } else {
                self.launch(updated, owner, launch)
            };
            if let Err(error) = result {
                self.jobs.get_mut(&event.id).unwrap().status = Status::Failed(format!("{error:#}"));
            }
        }
    }
}
impl Drop for ForwardManager {
    fn drop(&mut self) {
        for job in self.jobs.values() {
            job.stop.send_replace(true);
        }
    }
}

pub fn validate(definition: &PortForward) -> Result<()> {
    match definition.forward_type.as_str() {
        "local" | "remote" | "dynamic" => Ok(()),
        _ => bail!("Unknown forward type"),
    }
}

fn emit(
    tx: &mpsc::Sender<Event>,
    wake: &Arc<dyn Fn() + Send + Sync>,
    id: i64,
    generation: u64,
    status: Status,
) {
    let _ = tx.send(Event {
        id,
        generation,
        status,
    });
    wake();
}

async fn cancelled(stop: &mut watch::Receiver<bool>) {
    if !*stop.borrow() {
        let _ = stop.changed().await;
    }
}

enum Handle {
    Local(forward::LocalForward),
    Remote(forward::RemoteForward),
}
impl Handle {
    async fn stop(self) -> Result<()> {
        match self {
            Self::Local(handle) => {
                handle.stop().await;
                Ok(())
            }
            Self::Remote(handle) => handle.stop().await,
        }
    }

    async fn wait_stopped(&self, connection: &SshConnection) -> Result<()> {
        match self {
            Self::Local(handle) => {
                let mut status = handle.subscribe();
                let _ = status.changed().await;
                match handle.status() {
                    forward::ForwardStatus::Failed(error) => bail!("{error}"),
                    _ => bail!("Forward listener stopped unexpectedly"),
                }
            }
            Self::Remote(_) => {
                connection.wait_closed().await;
                bail!("SSH forwarding connection closed.")
            }
        }
    }
}

async fn run(
    definition: PortForward,
    launch: Launch,
    mut stop: watch::Receiver<bool>,
    mut deadline: tokio::time::Instant,
    tx: &mpsc::Sender<Event>,
    wake: &Arc<dyn Fn() + Send + Sync>,
    generation: u64,
) -> Result<()> {
    let mut confirming = launch.transport.confirming_key.subscribe();
    let connect = launch.transport.connection.get_or_init(|| async {
        SshConnection::connect_for_forwarding(
            (*launch.chain).clone(),
            launch.transport.confirming_key.clone(),
        )
        .await
        .map_err(|e| format!("{e:#}"))
    });
    tokio::pin!(connect);
    let connection = loop {
        // Every job sharing this transport pauses for the same host key dialog.
        let paused = *confirming.borrow_and_update();
        let since = tokio::time::Instant::now();
        tokio::select! {
            biased;
            _ = cancelled(&mut stop) => return Ok(()),
            _ = confirming.changed() => {
                if paused {
                    deadline += since.elapsed();
                }
            }
            _ = tokio::time::sleep_until(deadline), if !paused => bail!("Start timed out after 10 seconds."),
            result = &mut connect => break result.as_ref().map_err(|error| anyhow!("{error}"))?.clone(),
        }
    };
    // Closing the private transport also rolls back a remote port whose bind reply was lost.
    struct RemoteCleanup<'a>(&'a SshConnection);
    impl Drop for RemoteCleanup<'_> {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let _cleanup = (launch.remote && launch.dedicated).then(|| RemoteCleanup(&connection));
    let bind_host = definition.local_host.trim();
    let target_host = definition.remote_host.as_deref().unwrap_or_default().trim();
    let target_port = definition.remote_port.unwrap_or_default();
    let start = async {
        match definition.forward_type.as_str() {
            "local" => {
                let handle = forward::start_local(
                    connection.clone(),
                    bind_host,
                    definition.local_port,
                    target_host,
                    target_port,
                )
                .await?;
                let port = handle.address().port();
                Ok((Handle::Local(handle), port))
            }
            "dynamic" => {
                let handle =
                    forward::start_dynamic(connection.clone(), bind_host, definition.local_port)
                        .await?;
                let port = handle.address().port();
                Ok((Handle::Local(handle), port))
            }
            "remote" => {
                let handle = forward::start_remote(
                    connection.clone(),
                    bind_host,
                    definition.local_port,
                    target_host,
                    target_port,
                )
                .await?;
                let port =
                    u16::try_from(handle.port()).map_err(|_| anyhow!("Invalid allocated port"))?;
                Ok((Handle::Remote(handle), port))
            }
            _ => bail!("Unknown forward type"),
        }
    };
    let (handle, bound_port) = tokio::select! {
        biased;
        _ = cancelled(&mut stop) => return Ok(()),
        _ = tokio::time::sleep_until(deadline) => bail!("Start timed out after 10 seconds."),
        result = start => result?,
    };
    emit(
        tx,
        wake,
        definition.id,
        generation,
        Status::Active { bound_port },
    );
    tokio::select! {
        biased;
        _ = cancelled(&mut stop) => {
            tokio::time::timeout(Duration::from_secs(2), handle.stop())
                .await
                .context("timed out stopping forward")?
        }
        result = handle.wait_stopped(&connection) => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_events_and_late_activation_do_not_reverse_stop() {
        let mut manager = ForwardManager::new(|| {});
        let (stop, receiver) = watch::channel(false);
        manager.jobs.insert(
            7,
            Job {
                generation: 2,
                stop,
                status: Status::Starting,
                owner: Some(42),
                session_id: 1,
                launch: None,
                restart: None,
            },
        );
        manager.stop_owned(99);
        assert_eq!(manager.status(7), Status::Starting);
        manager.stop_owned(42);
        assert_eq!(manager.status(7), Status::Stopping);
        assert!(*receiver.borrow());
        manager
            .tx
            .send(Event {
                id: 7,
                generation: 2,
                status: Status::Active { bound_port: 1234 },
            })
            .unwrap();
        manager
            .tx
            .send(Event {
                id: 7,
                generation: 1,
                status: Status::Failed("stale".into()),
            })
            .unwrap();
        manager.poll();
        assert_eq!(manager.status(7), Status::Stopping);
        manager
            .tx
            .send(Event {
                id: 7,
                generation: 2,
                status: Status::Stopped,
            })
            .unwrap();
        manager.poll();
        assert_eq!(manager.status(7), Status::Stopped);
        assert!(!manager.jobs.contains_key(&7));
    }

    #[test]
    fn manual_start_promotes_an_automatic_forward_without_restarting_it() {
        let mut manager = ForwardManager::new(|| {});
        let (stop, receiver) = watch::channel(false);
        manager.jobs.insert(
            7,
            Job {
                generation: 4,
                stop,
                status: Status::Active { bound_port: 1234 },
                owner: Some(42),
                session_id: 1,
                launch: None,
                restart: None,
            },
        );
        let definition = PortForward {
            id: 7,
            session_id: 1,
            forward_type: "dynamic".into(),
            local_port: 1234,
            local_host: "127.0.0.1".into(),
            remote_host: None,
            remote_port: None,
            always_start: true,
        };
        manager.start(definition.clone(), vec![]).unwrap();
        manager.stop_owned(42);
        assert!(!*receiver.borrow());
        assert_eq!(manager.status(7), Status::Active { bound_port: 1234 });
        manager.stop(7);
        assert!(*receiver.borrow());
        assert!(manager
            .start(definition, vec![])
            .unwrap_err()
            .to_string()
            .contains("still stopping"));
        assert_eq!(manager.status(7), Status::Stopping);
    }
}
