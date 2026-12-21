//! SSH local, dynamic SOCKS5 and remote forwarding primitives.
use crate::ssh::SshConnection;
use anyhow::{anyhow, bail, Context, Result};
use std::{
    collections::{HashMap, VecDeque},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{self, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
    time::{timeout, timeout_at, Instant},
};

type SshChannel = russh::Channel<russh::client::Msg>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForwardStatus {
    Active,
    Stopped,
    Failed(String),
}

pub struct LocalForward {
    address: SocketAddr,
    stop: watch::Sender<bool>,
    status: watch::Receiver<ForwardStatus>,
    task: Option<JoinHandle<()>>,
}
pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(10);

impl LocalForward {
    pub fn address(&self) -> SocketAddr {
        self.address
    }
    pub fn status(&self) -> ForwardStatus {
        self.status.borrow().clone()
    }
    pub fn subscribe(&self) -> watch::Receiver<ForwardStatus> {
        self.status.clone()
    }
    pub async fn stop(mut self) {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}
impl Drop for LocalForward {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

enum ListenerKind {
    Local { host: String, port: u16 },
    Dynamic,
}

fn unbracket(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

pub async fn start_local(
    connection: Arc<SshConnection>,
    bind_host: &str,
    bind_port: u16,
    remote_host: &str,
    remote_port: u16,
) -> Result<LocalForward> {
    start_listener(
        connection,
        bind_host,
        bind_port,
        ListenerKind::Local {
            host: unbracket(remote_host).into(),
            port: remote_port,
        },
    )
    .await
}
pub async fn start_dynamic(
    connection: Arc<SshConnection>,
    bind_host: &str,
    bind_port: u16,
) -> Result<LocalForward> {
    start_listener(connection, bind_host, bind_port, ListenerKind::Dynamic).await
}

async fn start_listener(
    connection: Arc<SshConnection>,
    bind_host: &str,
    bind_port: u16,
    kind: ListenerKind,
) -> Result<LocalForward> {
    let host = if bind_host.is_empty() {
        "127.0.0.1"
    } else {
        unbracket(bind_host)
    };
    let listener = TcpListener::bind((host, bind_port))
        .await
        .with_context(|| format!("Cannot listen on {host}:{bind_port}"))?;
    let address = listener.local_addr().context("read forward address")?;
    let (stop, mut stop_rx) = watch::channel(false);
    let (state_tx, status) = watch::channel(ForwardStatus::Active);
    let task = tokio::spawn(async move {
        let mut clients = tokio::task::JoinSet::new();
        let final_status = loop {
            tokio::select! {
                biased;
                _ = stop_rx.changed() => break ForwardStatus::Stopped,
                _ = connection.wait_closed() => {
                    break ForwardStatus::Failed("SSH forwarding connection closed.".into());
                }
                _ = clients.join_next(), if !clients.is_empty() => (),
                result = listener.accept() => match result {
                    Ok((stream, peer)) => {
                        let connection = connection.clone();
                        match &kind {
                            ListenerKind::Local { host, port } => {
                                let host = host.clone(); let port = *port;
                                clients.spawn(async move { let _ = bridge_direct(connection, stream, host, port, peer).await; });
                            }
                            ListenerKind::Dynamic => { clients.spawn(async move { let _ = socks5(connection, stream, peer).await; }); }
                        }
                    }
                    Err(error) if matches!(error.kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::ConnectionReset) => continue,
                    Err(error) => {
                        break ForwardStatus::Failed(format!("Port forward could not accept connections: {error}"));
                    }
                }
            }
        };
        drop(listener);
        clients.shutdown().await;
        state_tx.send_replace(final_status);
    });
    Ok(LocalForward {
        address,
        stop,
        status,
        task: Some(task),
    })
}

async fn direct_channel(
    connection: &SshConnection,
    host: &str,
    port: u16,
    peer: SocketAddr,
    deadline: Instant,
) -> Result<SshChannel> {
    timeout_at(deadline, async {
        connection
            .handle()
            .read()
            .await
            .channel_open_direct_tcpip(host, port.into(), peer.ip().to_string(), peer.port().into())
            .await
    })
    .await
    .context("direct TCP channel timed out")?
    .context("open direct TCP channel")
}

async fn bridge_direct(
    connection: Arc<SshConnection>,
    stream: TcpStream,
    host: String,
    port: u16,
    peer: SocketAddr,
) -> Result<()> {
    let deadline = Instant::now() + START_TIMEOUT;
    let channel = direct_channel(&connection, &host, port, peer, deadline).await?;
    bridge_tcp_channel(stream, channel).await?;
    Ok(())
}

async fn bridge_tcp_channel(mut stream: TcpStream, channel: SshChannel) -> std::io::Result<()> {
    let (mut tcp_rx, tcp_tx) = stream.split();
    let (ssh_rx, mut ssh_tx) = io::split(channel.into_stream());
    let upload = async {
        io::copy(&mut tcp_rx, &mut ssh_tx).await?;
        ssh_tx.shutdown().await
    };
    tokio::try_join!(upload, relay_download(ssh_rx, tcp_tx))?;
    Ok(())
}

// russh dispatches all channels on one session task. If one channel's receive
// queue fills, even unrelated direct-tcpip open replies stop being dispatched.
// Drain bursts while TCP is backpressured. Bound both the backlog and the time
// a completely stalled reader can hold the session once that backlog fills.
const MAX_PENDING_DOWNLOAD: usize = 2 * 1024 * 1024;
const FULL_QUEUE_TIMEOUT: Duration = Duration::from_secs(3);

async fn relay_download(
    mut ssh: impl AsyncRead + Unpin,
    mut tcp: impl AsyncWrite + Unpin,
) -> io::Result<()> {
    let mut pending = VecDeque::<u8>::new();
    let mut buf = vec![0; 32 * 1024];
    loop {
        let space = (MAX_PENDING_DOWNLOAD - pending.len()).min(buf.len());
        tokio::select! {
            biased;
            written = tcp.write_buf(&mut pending), if !pending.is_empty() => {
                if written? == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                if pending.is_empty() && pending.capacity() > buf.len() {
                    pending = VecDeque::new();
                }
            }
            read = ssh.read(&mut buf[..space]), if space != 0 => {
                let n = read?;
                if n == 0 {
                    tcp.write_all_buf(&mut pending).await?;
                    return tcp.shutdown().await;
                }
                pending.extend(&buf[..n]);
            }
            _ = tokio::time::sleep(FULL_QUEUE_TIMEOUT), if space == 0 => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "forward download queue stayed full"));
            }
        }
    }
}

async fn socks5(
    connection: Arc<SshConnection>,
    mut stream: TcpStream,
    peer: SocketAddr,
) -> Result<()> {
    let deadline = Instant::now() + START_TIMEOUT;
    let _ = stream.set_nodelay(true);
    let Some((host, port)) = timeout_at(deadline, read_socks_destination(&mut stream)).await??
    else {
        return Ok(());
    };
    let channel = match direct_channel(&connection, &host, port, peer, deadline).await {
        Ok(channel) => channel,
        Err(error) => {
            socks_reply(&mut stream, 1).await?;
            return Err(error);
        }
    };
    if let Err(error) = socks_reply(&mut stream, 0).await {
        let _ = channel.close().await;
        return Err(error.into());
    }
    bridge_tcp_channel(stream, channel).await?;
    Ok(())
}

async fn read_socks_destination(stream: &mut TcpStream) -> std::io::Result<Option<(String, u16)>> {
    let mut greeting = [0; 2];
    stream.read_exact(&mut greeting).await?;
    if greeting[0] != 5 {
        return Ok(None);
    }
    let mut buffer = [0; 255];
    let methods = &mut buffer[..greeting[1] as usize];
    stream.read_exact(methods).await?;
    if !methods.contains(&0) {
        stream.write_all(&[5, 0xff]).await?;
        return Ok(None);
    }
    stream.write_all(&[5, 0]).await?;
    let mut header = [0; 4];
    stream.read_exact(&mut header).await?;
    if header[0] != 5 || header[2] != 0 {
        return Ok(None);
    }
    if header[1] != 1 {
        socks_reply(stream, 7).await?;
        return Ok(None);
    }
    let host = match header[3] {
        1 => {
            let mut raw = [0; 4];
            stream.read_exact(&mut raw).await?;
            Some(Ipv4Addr::from(raw).to_string())
        }
        3 => {
            let name = &mut buffer[..stream.read_u8().await? as usize];
            stream.read_exact(name).await?;
            (!name.is_empty() && name.iter().all(u8::is_ascii_graphic))
                .then(|| String::from_utf8_lossy(name).into_owned())
        }
        4 => {
            let mut raw = [0; 16];
            stream.read_exact(&mut raw).await?;
            Some(Ipv6Addr::from(raw).to_string())
        }
        _ => {
            socks_reply(stream, 8).await?;
            return Ok(None);
        }
    };
    // Read the full request before rejecting an invalid domain, so closing the
    // socket with unread port bytes cannot reset the connection before the reply.
    let port = stream.read_u16().await?;
    let Some(host) = host else {
        socks_reply(stream, 8).await?;
        return Ok(None);
    };
    Ok(Some((host, port)))
}

async fn socks_reply(stream: &mut TcpStream, code: u8) -> std::io::Result<()> {
    stream.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await
}

type RouteKey = (String, u32);
struct Route {
    id: u64,
    target: (String, u16),
    stop: Option<watch::Sender<()>>,
}

pub(crate) struct RemoteDestination {
    target: (String, u16),
    stopped: watch::Receiver<()>,
}

pub(crate) async fn bridge_remote(channel: SshChannel, destination: Option<RemoteDestination>) {
    if let Some(RemoteDestination {
        target,
        mut stopped,
    }) = destination
    {
        let connect = timeout(
            START_TIMEOUT,
            TcpStream::connect((target.0.as_str(), target.1)),
        );
        let stream = tokio::select! {
            biased;
            _ = stopped.changed() => None,
            result = connect => match result {
                Ok(Ok(stream)) => Some(stream),
                _ => None,
            },
        };
        if let Some(stream) = stream {
            tokio::select! {
                biased;
                _ = stopped.changed() => {},
                _ = bridge_tcp_channel(stream, channel) => {},
            }
            return;
        }
    }
    let _ = channel.close().await;
}

#[derive(Default)]
pub(crate) struct RemoteRoutes {
    entries: Mutex<HashMap<RouteKey, Route>>,
    next_id: AtomicU64,
    request_lock: Arc<tokio::sync::Mutex<()>>,
}
impl RemoteRoutes {
    pub(crate) fn destination(&self, address: &str, port: u32) -> Option<RemoteDestination> {
        let entries = self.entries.lock().ok()?;
        let route = if let Some(route) = entries.get(&(address.to_string(), port)) {
            route
        } else if let Some(route) = entries.get(&(address.to_string(), 0)) {
            route
        } else {
            // Servers may report a different bind address. Only fall back when the
            // port identifies exactly one route, avoiding cross-forward misrouting.
            let mut matching = entries.iter().filter(|((_, p), _)| *p == port);
            let first = matching.next().map(|(_, route)| route);
            if matching.next().is_some() {
                return None;
            }
            let mut pending = entries.iter().filter(|((_, p), _)| *p == 0);
            let pending_first = pending.next().map(|(_, route)| route);
            if pending.next().is_some() || (first.is_some() && pending_first.is_some()) {
                return None;
            }
            first.or(pending_first)?
        };
        Some(RemoteDestination {
            target: route.target.clone(),
            stopped: route.stop.as_ref()?.subscribe(),
        })
    }
    fn insert(&self, key: RouteKey, target: (String, u16), id: u64) -> Result<()> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow!("Remote route lock poisoned"))?;
        if entries.contains_key(&key) {
            bail!("Remote forward already registered");
        }
        let (stop, _) = watch::channel(());
        entries.insert(
            key,
            Route {
                id,
                target,
                stop: Some(stop),
            },
        );
        Ok(())
    }
    fn deactivate(&self, key: &RouteKey, id: u64) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(route) = entries.get_mut(key).filter(|route| route.id == id) {
                route.stop = None;
            }
        }
    }
    fn remove(&self, key: &RouteKey, id: u64) {
        if let Ok(mut entries) = self.entries.lock() {
            if entries.get(key).is_some_and(|route| route.id == id) {
                entries.remove(key);
            }
        }
    }
    fn promote(&self, initial: &RouteKey, key: RouteKey, id: u64) -> Result<()> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow!("Remote route lock poisoned"))?;
        if entries.contains_key(&key) {
            bail!("Remote forward already registered");
        }
        if entries.get(initial).is_none_or(|route| route.id != id) {
            bail!("Pending remote forward missing");
        }
        let route = entries.remove(initial).expect("route checked above");
        entries.insert(key, route);
        Ok(())
    }
}

struct PendingRoute {
    routes: Arc<RemoteRoutes>,
    key: RouteKey,
    id: u64,
    active: bool,
}
impl Drop for PendingRoute {
    fn drop(&mut self) {
        if self.active {
            self.routes.remove(&self.key, self.id);
        }
    }
}

struct RemoteLease {
    connection: Arc<SshConnection>,
    routes: Arc<RemoteRoutes>,
    key: RouteKey,
    id: u64,
}

impl RemoteLease {
    fn cancel(self) -> JoinHandle<Result<()>> {
        // Close clients immediately and reserve the route until cancellation finishes.
        self.routes.deactivate(&self.key, self.id);
        let runtime = self.connection.runtime().clone();
        runtime.spawn(async move {
            let _request = self.routes.request_lock.lock().await;
            let result = self
                .connection
                .handle()
                .read()
                .await
                .cancel_tcpip_forward(&self.key.0, self.key.1)
                .await
                .context("cancel remote forward");
            self.routes.remove(&self.key, self.id);
            result
        })
    }
}

pub struct RemoteForward {
    lease: Option<RemoteLease>,
}
impl RemoteForward {
    pub fn port(&self) -> u32 {
        self.lease.as_ref().expect("forward active").key.1
    }
    pub async fn stop(mut self) -> Result<()> {
        self.lease
            .take()
            .expect("forward active")
            .cancel()
            .await
            .context("remote forward cancellation task stopped")?
    }
}
impl Drop for RemoteForward {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            drop(lease.cancel());
        }
    }
}

pub async fn start_remote(
    connection: Arc<SshConnection>,
    bind_host: &str,
    bind_port: u16,
    target_host: &str,
    target_port: u16,
) -> Result<RemoteForward> {
    let bind_host = if bind_host.is_empty() {
        "127.0.0.1"
    } else {
        unbracket(bind_host)
    }
    .to_string();
    let routes = connection.remote_routes();
    let request = routes.request_lock.clone().lock_owned().await;
    let id = routes.next_id.fetch_add(1, Ordering::Relaxed);
    let initial = (bind_host.clone(), bind_port as u32);
    routes.insert(
        initial.clone(),
        (unbracket(target_host).into(), target_port),
        id,
    )?;
    let mut pending = PendingRoute {
        routes: routes.clone(),
        key: initial.clone(),
        id,
        active: true,
    };
    // Keep the request alive if its caller is canceled: the server may have
    // bound the listener already, but its allocated port is not known until
    // the reply arrives. The acknowledgement transfers cleanup to the lease.
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    let (owned_tx, owned_rx) = tokio::sync::oneshot::channel();
    let request_connection = connection.clone();
    let request_host = bind_host.clone();
    connection.runtime().spawn(async move {
        // Serialize the rollback with subsequent requests on this transport.
        let _request = request;
        if reply_tx.is_closed() {
            return;
        }
        let handle = request_connection.handle();
        let requested = handle
            .read()
            .await
            .tcpip_forward(&request_host, bind_port.into())
            .await;
        let port = requested.as_ref().ok().map(|allocated| {
            if bind_port == 0 {
                *allocated
            } else {
                bind_port.into()
            }
        });
        if reply_tx.send(requested).is_err() || owned_rx.await.is_err() {
            if let Some(port) = port.filter(|port| *port != 0) {
                let _ = handle
                    .read()
                    .await
                    .cancel_tcpip_forward(&request_host, port)
                    .await;
            }
        }
    });
    let requested = reply_rx
        .await
        .context("remote forward request task stopped")?;
    let port = match requested {
        Ok(allocated) => {
            if bind_port == 0 {
                allocated
            } else {
                bind_port.into()
            }
        }
        Err(error) => {
            return Err(error).context("SSH server could not open the remote listener");
        }
    };
    let key = (bind_host.clone(), port);
    if bind_port == 0 {
        if port == 0 || port > u16::MAX.into() {
            bail!("Server returned an invalid allocated port");
        }
        routes.promote(&initial, key.clone(), id)?;
        pending.key = key.clone();
    }
    pending.active = false;
    let _ = owned_tx.send(());
    Ok(RemoteForward {
        lease: Some(RemoteLease {
            connection,
            routes: routes.clone(),
            key,
            id,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routes_never_fall_back_to_an_ambiguous_port() {
        let routes = RemoteRoutes::default();
        let destination = |host, port| routes.destination(host, port).map(|route| route.target);
        routes
            .insert(("127.0.0.1".into(), 1234), ("first".into(), 1), 1)
            .unwrap();
        assert_eq!(destination("localhost", 1234), Some(("first".into(), 1)));
        routes
            .insert(("::1".into(), 1234), ("second".into(), 2), 2)
            .unwrap();
        assert_eq!(destination("localhost", 1234), None);
        assert_eq!(destination("::1", 1234), Some(("second".into(), 2)));
        routes
            .insert(("127.0.0.1".into(), 0), ("pending".into(), 3), 3)
            .unwrap();
        assert_eq!(destination("127.0.0.1", 9876), Some(("pending".into(), 3)));
        routes
            .promote(&("127.0.0.1".into(), 0), ("127.0.0.1".into(), 9876), 3)
            .unwrap();
        assert_eq!(destination("127.0.0.1", 9876), Some(("pending".into(), 3)));
    }
}

#[cfg(test)]
mod relay_tests {
    use super::*;
    #[tokio::test]
    async fn stalled_download_releases_session() {
        let (writer, _paused) = io::duplex(1);
        let err = timeout(
            FULL_QUEUE_TIMEOUT + Duration::from_secs(3),
            relay_download(io::repeat(1), writer),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn download_drains_before_half_close() {
        let data = (0..MAX_PENDING_DOWNLOAD + 13)
            .map(|n| n as u8)
            .collect::<Vec<_>>();
        let (writer, mut reader) = io::duplex(1023);
        let mut received = Vec::new();
        tokio::try_join!(
            relay_download(data.as_slice(), writer),
            reader.read_to_end(&mut received)
        )
        .unwrap();
        assert_eq!(data, received);
    }
}
