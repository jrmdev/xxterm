//! Native SSH connection chains and terminal channels, independent of the UI.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use russh::client::AuthResult;
use russh::keys::{
    agent::{
        client::{AgentClient, AgentStream},
        AgentIdentity,
    },
    Algorithm, HashAlg, PrivateKeyWithHashAlg, PublicKey,
};
use russh::{client, Channel, ChannelMsg};
use tokio::{
    io::copy_bidirectional,
    sync::{oneshot, watch, RwLock},
};

use crate::{
    crypto::{self, MasterPasswordState},
    session_store::SessionStore,
    terminal::Size,
};

type DynamicAgent = AgentClient<Box<dyn AgentStream + Send + Unpin>>;
pub type SharedSshHandle = Arc<RwLock<client::Handle<SshHandler>>>;

#[derive(Clone)]
pub enum HostKeyPolicy {
    Pinned(PublicKey),
    /// Non-interactive clients must already have an OpenSSH known_hosts entry.
    KnownHosts,
    Confirm(HostKeyVerifier),
}

pub struct HostKeyRequest {
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint: String,
    pub reply: oneshot::Sender<bool>,
}

#[derive(Clone)]
pub struct HostKeyVerifier {
    store: Arc<SessionStore>,
    prompt: Arc<dyn Fn(HostKeyRequest) + Send + Sync>,
    // Parallel forwarding rules may encounter the same new key together.
    pending: Arc<tokio::sync::Mutex<()>>,
    forward_wait: Option<watch::Sender<bool>>,
}

impl HostKeyVerifier {
    pub fn new(
        store: Arc<SessionStore>,
        prompt: impl Fn(HostKeyRequest) + Send + Sync + 'static,
    ) -> Self {
        Self {
            store,
            prompt: Arc::new(prompt),
            pending: Default::default(),
            forward_wait: None,
        }
    }

    async fn verify(&self, host: &str, port: u16, key: &PublicKey) -> Result<bool> {
        let host = host.to_ascii_lowercase();
        let setting = format!("native_ssh_host_key:{port}:{host}");
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let known = || -> Result<bool> {
            let Some(expected) = self
                .store
                .get_setting(&setting)
                .map_err(anyhow::Error::msg)?
            else {
                return Ok(false);
            };
            if expected != fingerprint {
                bail!(
                    "SSH host key changed for [{host}]:{port}. Connection blocked. Expected {expected}, received {fingerprint}. Verify the change with the server administrator."
                );
            }
            Ok(true)
        };
        if known()? {
            return Ok(true);
        }
        // Exclude time spent waiting for a human from a forward's network deadline.
        // Drop also runs if the connection is cancelled while waiting.
        struct Waiting<'a>(&'a watch::Sender<bool>);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.send_replace(false);
            }
        }
        let _waiting = self.forward_wait.as_ref().map(|tx| {
            tx.send_replace(true);
            Waiting(tx)
        });
        let _guard = self.pending.lock().await;
        if known()? {
            return Ok(true);
        }
        let (reply, answer) = oneshot::channel();
        (self.prompt)(HostKeyRequest {
            host: host.clone(),
            port,
            algorithm: key.algorithm().to_string(),
            fingerprint: fingerprint.clone(),
            reply,
        });
        if !answer.await.unwrap_or(false) {
            bail!("SSH host key confirmation cancelled");
        }
        // Never overwrite a pin saved by another connection or app instance
        // while this dialog was open.
        self.store
            .compare_and_set_settings(&[(&setting, None, &fingerprint)])
            .map_err(anyhow::Error::msg)
            .context("Could not save the SSH host key")?;
        Ok(true)
    }
}

#[derive(Clone)]
pub enum Authentication {
    Password(String),
    Key {
        path: PathBuf,
        passphrase: Option<String>,
    },
    Agent,
}

#[derive(Clone)]
pub struct ConnectionSpec {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: Authentication,
    pub agent_forwarding: bool,
    pub host_key: HostKeyPolicy,
    pub startup_command: Option<String>,
}

pub struct SshHandler {
    host: String,
    port: u16,
    host_key: HostKeyPolicy,
    agent_forwarding: bool,
    remote_routes: Arc<crate::forward::RemoteRoutes>,
    _connected: Option<watch::Sender<()>>,
}

impl client::Handler for SshHandler {
    type Error = anyhow::Error;
    async fn check_server_key(&mut self, key: &PublicKey) -> Result<bool> {
        match &self.host_key {
            HostKeyPolicy::Pinned(expected) => Ok(expected == key),
            HostKeyPolicy::KnownHosts => {
                Ok(russh::keys::check_known_hosts(&self.host, self.port, key)?)
            }
            HostKeyPolicy::Confirm(verifier) => verifier.verify(&self.host, self.port, key).await,
        }
    }
    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<client::Msg>,
        connected_address: &str,
        connected_port: u32,
        _: &str,
        _: u32,
        _: &mut client::Session,
    ) -> Result<()> {
        let route = self
            .remote_routes
            .destination(connected_address, connected_port);
        tokio::spawn(crate::forward::bridge_remote(channel, route));
        Ok(())
    }
    async fn server_channel_open_agent_forward(
        &mut self,
        channel: Channel<client::Msg>,
        _: &mut client::Session,
    ) -> Result<()> {
        if self.agent_forwarding {
            if let Ok(agent) = connect_agent().await {
                tokio::spawn(async move {
                    let mut agent = agent.into_inner();
                    let mut channel = channel.into_stream();
                    let _ = copy_bidirectional(&mut channel, &mut agent).await;
                });
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
async fn connect_agent() -> Result<DynamicAgent> {
    Ok(AgentClient::connect_env()
        .await
        .context("connect SSH agent")?
        .dynamic())
}

#[cfg(windows)]
async fn connect_agent() -> Result<DynamicAgent> {
    if let Ok(path) = std::env::var("SSH_AUTH_SOCK") {
        if let Ok(agent) = AgentClient::connect_named_pipe(&path).await {
            return Ok(agent.dynamic());
        }
    }
    if let Ok(agent) = AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
        return Ok(agent.dynamic());
    }
    Ok(AgentClient::connect_pageant()
        .await
        .context("connect SSH agent")?
        .dynamic())
}

#[cfg(not(any(unix, windows)))]
async fn connect_agent() -> Result<DynamicAgent> {
    bail!("SSH agent is unsupported on this platform")
}

async fn rsa_hash(handle: &client::Handle<SshHandler>, algorithm: &Algorithm) -> Option<HashAlg> {
    if matches!(algorithm, Algorithm::Rsa { .. }) {
        handle
            .best_supported_rsa_hash()
            .await
            .ok()
            .flatten()
            .flatten()
    } else {
        None
    }
}

async fn authenticate_agent(
    handle: &mut client::Handle<SshHandler>,
    username: &str,
) -> Result<AuthResult> {
    let mut agent = connect_agent().await?;
    let identities = agent
        .request_identities()
        .await
        .context("enumerate SSH agent identities")?;
    if identities.is_empty() {
        bail!("SSH agent has no identities loaded");
    }
    let mut last_failure = None;
    let mut last_error = None;
    for identity in identities {
        let hash = rsa_hash(handle, &identity.public_key().algorithm()).await;
        let result = match identity {
            AgentIdentity::PublicKey { key, .. } => {
                handle
                    .authenticate_publickey_with(username, key, hash, &mut agent)
                    .await
            }
            AgentIdentity::Certificate { certificate, .. } => {
                handle
                    .authenticate_certificate_with(username, certificate, hash, &mut agent)
                    .await
            }
        };
        match result {
            Ok(AuthResult::Success) => return Ok(AuthResult::Success),
            Ok(failure) => last_failure = Some(failure),
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    last_failure.ok_or_else(|| {
        anyhow!(last_error.unwrap_or_else(|| "SSH agent authentication failed".into()))
    })
}

/// Resolve saved jump-host references and credentials without touching the UI.
pub fn resolve_chain(
    store: &SessionStore,
    secrets: &MasterPasswordState,
    target: i64,
    passphrases: &HashMap<i64, String>,
    host_key: HostKeyPolicy,
) -> Result<Vec<ConnectionSpec>> {
    let mut seen = HashSet::new();
    let mut sessions = Vec::new();
    let mut current = Some(target);
    while let Some(id) = current {
        if !seen.insert(id) {
            bail!("Jump host cycle detected in session configuration");
        }
        let session = store.get_session(id).map_err(|e| anyhow!(e))?;
        current = session.jump_host_session_id;
        sessions.push(session);
    }
    sessions.reverse();
    sessions
        .into_iter()
        .map(|session| {
            let auth = match session.auth_method.as_str() {
                "password" => Authentication::Password(
                    crypto::get_encrypted_password(store, secrets, session.id).map_err(|_| {
                        anyhow!(
                            "No password stored for session {} (master password may be locked)",
                            session.name
                        )
                    })?,
                ),
                "key" => Authentication::Key {
                    path: session
                        .private_key_path
                        .clone()
                        .ok_or_else(|| {
                            anyhow!(
                                "No private key path configured for session {}",
                                session.name
                            )
                        })?
                        .into(),
                    passphrase: passphrases.get(&session.id).cloned(),
                },
                "agent" => Authentication::Agent,
                other => bail!("Unknown auth method {other}"),
            };
            Ok(ConnectionSpec {
                name: session.name,
                host: session.host,
                port: session.port,
                username: session.username,
                auth,
                agent_forwarding: session.agent_forwarding,
                host_key: host_key.clone(),
                startup_command: if session.id == target {
                    session.startup_command
                } else {
                    None
                },
            })
        })
        .collect()
}

/// All upstream handles are retained until the connection is dropped.
pub struct SshConnection {
    handles: Vec<SharedSshHandle>,
    remote_routes: Arc<crate::forward::RemoteRoutes>,
    agent_forwarding: bool,
    startup_command: Option<String>,
    _runtime_shutdown: watch::Sender<bool>,
    closed: watch::Receiver<()>,
    runtime: tokio::runtime::Handle,
}

struct ConnectCancellation(Option<watch::Sender<bool>>);
impl ConnectCancellation {
    fn disarm(&mut self) {
        self.0.take();
    }
}
impl Drop for ConnectCancellation {
    fn drop(&mut self) {
        if let Some(shutdown) = self.0.take() {
            shutdown.send_replace(true);
        }
    }
}

impl SshConnection {
    pub async fn connect(chain: Vec<ConnectionSpec>) -> Result<Arc<Self>> {
        Self::connect_chain(chain, false).await
    }

    pub(crate) async fn connect_for_forwarding(
        mut chain: Vec<ConnectionSpec>,
        waiting: watch::Sender<bool>,
    ) -> Result<Arc<Self>> {
        for spec in &mut chain {
            if let HostKeyPolicy::Confirm(verifier) = &mut spec.host_key {
                verifier.forward_wait = Some(waiting.clone());
            }
        }
        Self::connect_chain(chain, true).await
    }

    async fn connect_chain(chain: Vec<ConnectionSpec>, forwarding_only: bool) -> Result<Arc<Self>> {
        let (ready_tx, ready_rx) = oneshot::channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut cancellation = ConnectCancellation(Some(shutdown_tx.clone()));
        let runtime_shutdown = shutdown_tx.clone();
        std::thread::Builder::new()
            .name("xxterm-ssh-connection".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(anyhow!("start SSH runtime: {error}")));
                        return;
                    }
                };
                let mut connect_cancel = shutdown_rx.clone();
                match runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = connect_cancel.changed() => Err(anyhow!("SSH connection cancelled")),
                        result = Self::connect_inner(chain, runtime_shutdown, forwarding_only) => result,
                    }
                }) {
                    Ok(connection) => {
                        if let Err(error) = ready_tx.send(Ok(connection)) {
                            drop(error);
                        } else {
                            // russh's driver tasks live on this runtime. Keep it
                            // running for as long as any terminal or forward
                            // retains the shared connection.
                            runtime.block_on(async {
                                let mut shutdown_rx = shutdown_rx;
                                let _ = shutdown_rx.changed().await;
                            });
                        }
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                    }
                }
            })
            .context("spawn SSH connection runtime")?;
        let connection = ready_rx.await.context("SSH connection runtime stopped")??;
        cancellation.disarm();
        Ok(connection)
    }

    async fn connect_inner(
        chain: Vec<ConnectionSpec>,
        runtime_shutdown: watch::Sender<bool>,
        forwarding_only: bool,
    ) -> Result<Arc<Self>> {
        if chain.is_empty() {
            bail!("No SSH session configured");
        }
        let mut handles: Vec<SharedSshHandle> = Vec::with_capacity(chain.len());
        let mut target_routes = None;
        let (connected, closed) = watch::channel(());
        for (index, spec) in chain.iter().enumerate() {
            let config = Arc::new(client::Config {
                nodelay: true,
                keepalive_interval: Some(Duration::from_secs(15)),
                keepalive_max: 3,
                ..Default::default()
            });
            let routes = Arc::new(crate::forward::RemoteRoutes::default());
            let handler = SshHandler {
                host: spec.host.clone(),
                port: spec.port,
                host_key: spec.host_key.clone(),
                agent_forwarding: !forwarding_only
                    && spec.agent_forwarding
                    && matches!(spec.auth, Authentication::Agent),
                remote_routes: routes.clone(),
                _connected: (index + 1 == chain.len()).then(|| connected.clone()),
            };
            let mut handle = if let Some(upstream) = handles.last() {
                let channel = upstream
                    .read()
                    .await
                    .channel_open_direct_tcpip(spec.host.clone(), spec.port as u32, "127.0.0.1", 0)
                    .await
                    .context("open jump host channel")?;
                client::connect_stream(config, channel.into_stream(), handler)
                    .await
                    .with_context(|| format!("connect through jump host to {}", spec.name))?
            } else {
                client::connect(config, (spec.host.as_str(), spec.port), handler)
                    .await
                    .with_context(|| format!("connect to {}", spec.name))?
            };
            let result = match &spec.auth {
                Authentication::Password(password) => handle
                    .authenticate_password(&spec.username, password)
                    .await
                    .context("password authentication")?,
                Authentication::Key { path, passphrase } => {
                    let key = russh::keys::load_secret_key(path, passphrase.as_deref())
                        .context("load private key")?;
                    let hash = rsa_hash(&handle, &key.algorithm()).await;
                    handle
                        .authenticate_publickey(
                            &spec.username,
                            PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                        )
                        .await
                        .context("public key authentication")?
                }
                Authentication::Agent => authenticate_agent(&mut handle, &spec.username).await?,
            };
            if !matches!(result, AuthResult::Success) {
                bail!("Authentication failed for session {}", spec.name);
            }
            handles.push(Arc::new(RwLock::new(handle)));
            target_routes = Some(routes);
        }
        let target = chain.last().expect("non-empty chain");
        Ok(Arc::new(Self {
            handles,
            remote_routes: target_routes.expect("non-empty chain"),
            agent_forwarding: !forwarding_only
                && target.agent_forwarding
                && matches!(target.auth, Authentication::Agent),
            startup_command: target.startup_command.clone(),
            _runtime_shutdown: runtime_shutdown,
            closed,
            runtime: tokio::runtime::Handle::current(),
        }))
    }

    pub(crate) fn is_closed(&self) -> bool {
        *self._runtime_shutdown.borrow() || self.closed.has_changed().is_err()
    }
    pub(crate) async fn wait_closed(&self) {
        let _ = self.closed.clone().changed().await;
    }
    pub(crate) fn close(&self) {
        self._runtime_shutdown.send_replace(true);
    }
    pub(crate) fn runtime(&self) -> &tokio::runtime::Handle {
        &self.runtime
    }
    pub fn handle(&self) -> SharedSshHandle {
        self.handles.last().expect("non-empty chain").clone()
    }

    pub(crate) fn remote_routes(&self) -> Arc<crate::forward::RemoteRoutes> {
        self.remote_routes.clone()
    }

    pub async fn open_shell(self: &Arc<Self>, size: Size) -> Result<SshShell> {
        let mut channel = self
            .handle()
            .read()
            .await
            .channel_open_session()
            .await
            .context("open SSH session channel")?;
        let mut pending = VecDeque::new();
        channel
            .request_pty(
                true,
                "xterm-256color",
                size.cols.into(),
                size.rows.into(),
                0,
                0,
                &[],
            )
            .await
            .context("request PTY")?;
        if !confirm_request(&mut channel, "PTY", &mut pending).await? {
            bail!("Server rejected PTY request");
        }
        if self.agent_forwarding {
            channel
                .agent_forward(true)
                .await
                .context("request agent forwarding")?;
            // Like the reference, keep the terminal usable when the server
            // declines agent forwarding; authentication has already succeeded.
            let _ = confirm_request(&mut channel, "agent forwarding", &mut pending).await?;
        }
        channel.request_shell(true).await.context("request shell")?;
        if !confirm_request(&mut channel, "shell", &mut pending).await? {
            channel
                .exec(true, "bash")
                .await
                .context("request fallback shell")?;
            if !confirm_request(&mut channel, "fallback shell", &mut pending).await? {
                bail!("Server rejected shell and fallback shell requests");
            }
        }
        if let Some(command) = self
            .startup_command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            channel
                .data(format!("{command}\n").as_bytes())
                .await
                .context("send startup command")?;
        }
        Ok(SshShell {
            channel,
            pending,
            _connection: self.clone(),
        })
    }
}

async fn confirm_request(
    channel: &mut Channel<client::Msg>,
    name: &str,
    pending: &mut VecDeque<ShellEvent>,
) -> Result<bool> {
    let wait = async {
        let mut early_bytes = 0usize;
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Success) => return Ok(true),
                Some(ChannelMsg::Failure) => return Ok(false),
                Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                    early_bytes += data.len();
                    if early_bytes > 1_048_576 {
                        bail!("Too much output before {name} response");
                    }
                    pending.push_back(ShellEvent::Output(data.to_vec()));
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    pending.push_back(ShellEvent::ExitStatus(exit_status))
                }
                Some(ChannelMsg::Eof | ChannelMsg::Close) | None => {
                    bail!("SSH channel closed before {name} response")
                }
                _ => (),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(15), wait)
        .await
        .map_err(|_| anyhow!("Timed out waiting for {name} response"))?
}

pub struct SshShell {
    channel: Channel<client::Msg>,
    pending: VecDeque<ShellEvent>,
    _connection: Arc<SshConnection>,
}
pub enum ShellEvent {
    Output(Vec<u8>),
    ExitStatus(u32),
    Closed,
}

impl SshShell {
    /// Split read and write halves so input and resize remain responsive while
    /// the output task awaits remote bytes.
    pub fn into_split(self) -> (SshReader, SshWriter) {
        let (reader, writer) = self.channel.split();
        (
            SshReader {
                reader,
                pending: self.pending,
                _connection: self._connection.clone(),
            },
            SshWriter {
                writer,
                _connection: self._connection,
            },
        )
    }
    pub async fn write(&self, bytes: &[u8]) -> Result<()> {
        self.channel.data(bytes).await.context("write SSH channel")
    }
    pub async fn resize(&self, size: Size) -> Result<()> {
        self.channel
            .window_change(size.cols.into(), size.rows.into(), 0, 0)
            .await
            .context("resize SSH channel")
    }
    pub async fn close(&self) -> Result<()> {
        self.channel.eof().await.context("send EOF")?;
        self.channel.close().await.context("close SSH channel")
    }
    pub async fn next_event(&mut self) -> ShellEvent {
        if let Some(event) = self.pending.pop_front() {
            return event;
        }
        loop {
            match self.channel.wait().await {
                Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                    return ShellEvent::Output(data.to_vec())
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    return ShellEvent::ExitStatus(exit_status)
                }
                Some(ChannelMsg::Eof | ChannelMsg::Close) | None => return ShellEvent::Closed,
                _ => (),
            }
        }
    }
}

pub struct SshReader {
    reader: russh::ChannelReadHalf,
    pending: VecDeque<ShellEvent>,
    _connection: Arc<SshConnection>,
}
pub struct SshWriter {
    writer: russh::ChannelWriteHalf<client::Msg>,
    _connection: Arc<SshConnection>,
}

impl SshReader {
    pub async fn next_event(&mut self) -> ShellEvent {
        if let Some(event) = self.pending.pop_front() {
            return event;
        }
        loop {
            match self.reader.wait().await {
                Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                    return ShellEvent::Output(data.to_vec())
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    return ShellEvent::ExitStatus(exit_status)
                }
                Some(ChannelMsg::Eof | ChannelMsg::Close) | None => return ShellEvent::Closed,
                _ => (),
            }
        }
    }
}

impl SshWriter {
    pub async fn write(&self, bytes: &[u8]) -> Result<()> {
        self.writer.data(bytes).await.context("write SSH channel")
    }
    pub async fn resize(&self, size: Size) -> Result<()> {
        self.writer
            .window_change(size.cols.into(), size.rows.into(), 0, 0)
            .await
            .context("resize SSH channel")
    }
    pub async fn close(&self) -> Result<()> {
        self.writer.eof().await.context("send EOF")?;
        self.writer.close().await.context("close SSH channel")
    }
}
