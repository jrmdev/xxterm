//! SFTP operations on a live native SSH connection.
use crate::ssh::SshConnection;
use anyhow::{anyhow, bail, Context, Result};
use futures_util::{stream, StreamExt, TryStreamExt};
use russh::{client, Channel, ChannelMsg};
#[path = "sftp_transfer.rs"]
mod transfer;
use russh_sftp::client::{Config, SftpSession};
use std::{future::Future, path::Path, sync::Arc, time::UNIX_EPOCH};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::watch,
};
pub(crate) use transfer::upload as upload_file;

#[derive(Clone)]
pub struct Cancellation {
    sender: watch::Sender<bool>,
}
impl Default for Cancellation {
    fn default() -> Self {
        let (sender, _) = watch::channel(false);
        Self { sender }
    }
}
impl Cancellation {
    pub fn cancel(&self) {
        self.sender.send_replace(true);
    }
    pub fn is_cancelled(&self) -> bool {
        *self.sender.borrow()
    }
    pub(crate) async fn run<F: Future>(&self, future: F) -> Result<F::Output> {
        let mut receiver = self.sender.subscribe();
        if *receiver.borrow() {
            bail!("Transfer canceled");
        }
        tokio::select! {
            biased;
            _ = receiver.changed() => Err(anyhow!("Transfer canceled")),
            output = future => Ok(output),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: Option<u64>,
    pub modified: Option<u64>,
}
pub struct DirectoryListing {
    pub path: String,
    pub entries: Vec<FileEntry>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub transferred: u64,
    pub total: Option<u64>,
}
#[derive(Debug, Default)]
pub struct BatchReport {
    pub failures: Vec<(String, String)>,
    pub files_attempted: u64,
    pub files_downloaded: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadProgressKind {
    File,
    Directory,
}
#[derive(Debug, Clone, Copy)]
pub enum ExistingFile {
    Replace,
    Refuse,
}

pub struct SftpClient {
    session: SftpSession,
    _connection: Arc<SshConnection>,
}

impl SftpClient {
    pub async fn open(connection: Arc<SshConnection>) -> Result<Self> {
        let channel = Self::channel(&connection).await?;
        let session = SftpSession::new_with_config(channel.into_stream(), Self::config())
            .await
            .context("initialize SFTP")?;
        Ok(Self {
            session,
            _connection: connection,
        })
    }

    async fn channel(connection: &SshConnection) -> Result<Channel<client::Msg>> {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let mut channel = connection
                .handle()
                .read()
                .await
                .channel_open_session()
                .await
                .context("open SFTP channel")?;
            channel
                .request_subsystem(true, "sftp")
                .await
                .context("request SFTP subsystem")?;
            loop {
                match channel.wait().await {
                    Some(ChannelMsg::Success) => return Ok(channel),
                    Some(ChannelMsg::Failure) => bail!("Server rejected SFTP subsystem"),
                    Some(ChannelMsg::WindowAdjusted { .. }) => (),
                    other => bail!("Unexpected SFTP subsystem response: {other:?}"),
                }
            }
        })
        .await
        .context("Timed out waiting for SFTP subsystem")?
    }

    fn config() -> Config {
        Config {
            max_packet_len: 1024 * 1024,
            max_concurrent_writes: 32,
            request_timeout_secs: 300,
        }
    }

    pub async fn list(&self, path: &str) -> Result<DirectoryListing> {
        let normalized = normalize(path);
        let canonical = if normalized.starts_with('/')
            && !normalized.split('/').any(|s| s == "." || s == "..")
        {
            normalized
        } else {
            self.session
                .canonicalize(normalized)
                .await
                .context("resolve remote directory")?
        };
        let listing = self
            .session
            .read_dir(&canonical)
            .await
            .context("read remote directory")?;
        let mut entries: Vec<_> = stream::iter(
            listing
                .into_iter()
                .filter(|e| !matches!(e.file_name().as_str(), "." | "..")),
        )
        .map(|entry| async move {
            let name = entry.file_name();
            // SFTP paths use POSIX separators. A backslash is a valid literal
            // character in a remote filename and must survive every operation.
            if !valid_listing_name(&name) {
                bail!("Server returned an invalid directory entry");
            }
            let metadata = entry.metadata();
            let is_symlink = entry.file_type().is_symlink();
            let path = entry.path();
            let is_dir = entry.file_type().is_dir()
                || (is_symlink
                    && self
                        .session
                        .metadata(&path)
                        .await
                        .map(|m| m.file_type().is_dir())
                        .unwrap_or(false));
            Ok::<_, anyhow::Error>(FileEntry {
                name,
                path,
                is_dir,
                is_symlink,
                size: metadata.size,
                modified: metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())),
            })
        })
        .buffer_unordered(16)
        .try_collect()
        .await?;
        entries.sort_by_cached_key(|entry| {
            (!entry.is_dir, entry.name.to_lowercase(), entry.name.clone())
        });
        Ok(DirectoryListing {
            path: canonical,
            entries,
        })
    }

    pub async fn mkdir(&self, path: &str) -> Result<()> {
        self.session
            .create_dir(normalize(path))
            .await
            .context("create remote directory")
    }
    pub async fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.session
            .rename(normalize(from), normalize(to))
            .await
            .context("rename remote path")
    }
    pub async fn remove_file(&self, path: &str) -> Result<()> {
        validate_delete(path)?;
        self.session
            .remove_file(normalize(path))
            .await
            .context("remove remote file")
    }

    /// Walk with lstat, never recurse through symlinks or trust path separators
    /// supplied by the server. Directory removal is post-order.
    pub async fn remove_tree(&self, path: &str, cancel: &Cancellation) -> Result<()> {
        validate_delete(path)?;
        let mut stack = vec![(normalize(path), false)];
        while let Some((path, visited)) = stack.pop() {
            if cancel.is_cancelled() {
                bail!("Delete canceled");
            }
            if visited {
                cancel
                    .run(self.session.remove_dir(&path))
                    .await?
                    .context("remove remote directory")?;
                continue;
            }
            let metadata = cancel
                .run(self.session.symlink_metadata(&path))
                .await?
                .context("inspect remote path")?;
            if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
                cancel
                    .run(self.session.remove_file(&path))
                    .await?
                    .context("remove remote file")?;
                continue;
            }
            stack.push((path.clone(), true));
            let entries = cancel
                .run(self.session.read_dir(&path))
                .await?
                .context("read remote directory")?;
            for entry in entries {
                let name = entry.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                if !valid_name(&name) {
                    bail!("Server returned an invalid directory entry");
                }
                stack.push((entry.path(), false));
            }
        }
        Ok(())
    }

    /// A partial download stays in a temporary file; destination installation
    /// happens only after transfer and flush succeed.
    pub async fn download(
        &self,
        remote: &str,
        destination: &Path,
        existing: ExistingFile,
        cancel: &Cancellation,
        mut progress: impl FnMut(Progress),
    ) -> Result<()> {
        let remote = normalize(remote);
        let total = cancel
            .run(self.session.metadata(&remote))
            .await?
            .context("inspect remote file")?
            .size;
        self.download_file(&remote, destination, existing, cancel, total, &mut progress)
            .await
    }

    async fn download_file(
        &self,
        remote: &str,
        destination: &Path,
        existing: ExistingFile,
        cancel: &Cancellation,
        total: Option<u64>,
        mut progress: impl FnMut(Progress),
    ) -> Result<()> {
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| anyhow!("Destination must have a parent directory"))?;
        let temp = tempfile::Builder::new()
            .prefix(".xxterm-download-")
            .tempfile_in(parent)
            .context("create temporary download")?;
        let (file, path) = temp.into_parts();
        let mut output = tokio::fs::File::from_std(file);
        if let Some(size) = total.filter(|size| *size >= 8 * 1024 * 1024) {
            cancel
                .run(transfer::download_large(
                    &self._connection,
                    &remote,
                    &mut output,
                    size,
                    &mut progress,
                ))
                .await??;
        } else {
            let mut input = cancel
                .run(self.session.open(remote))
                .await?
                .context("open remote file")?;
            transfer(&mut input, &mut output, total, cancel, &mut progress).await?;
        }
        cancel
            .run(output.sync_all())
            .await?
            .context("sync downloaded file")?;
        drop(output);
        if cancel.is_cancelled() {
            bail!("Transfer canceled");
        }
        match existing {
            ExistingFile::Replace => path.persist(destination),
            ExistingFile::Refuse => path.persist_noclobber(destination),
        }
        .map_err(|e| anyhow!("install downloaded file: {}", e.error))?;
        Ok(())
    }

    pub async fn upload(
        &self,
        source: &Path,
        remote: &str,
        cancel: &Cancellation,
        progress: impl FnMut(Progress),
    ) -> Result<()> {
        transfer::upload(&self._connection, source, remote, cancel, progress).await
    }

    /// Write a borrowed buffer using the same staged publication as a file upload.
    pub async fn upload_bytes(
        &self,
        data: &[u8],
        remote: &str,
        cancel: &Cancellation,
        progress: impl FnMut(Progress),
    ) -> Result<()> {
        transfer::upload_reader(
            &self._connection,
            data,
            data.len() as u64,
            remote,
            cancel,
            progress,
            std::future::ready(Ok(())),
        )
        .await
    }

    /// Download a remote directory tree without following directory symlinks.
    /// Each failed child is recorded while other children continue.
    pub async fn download_tree(
        &self,
        remote: &str,
        destination: &Path,
        existing: ExistingFile,
        cancel: &Cancellation,
        mut progress: impl FnMut(&str, Progress, DownloadProgressKind),
    ) -> Result<BatchReport> {
        let mut report = BatchReport::default();
        let metadata = match cancel.run(self.session.metadata(remote)).await? {
            Ok(attrs) => attrs,
            Err(error) => {
                report.failures.push((remote.to_owned(), error.to_string()));
                return Ok(report);
            }
        };
        let mut stack = vec![(normalize(remote), destination.to_path_buf(), metadata)];
        while let Some((path, local, metadata)) = stack.pop() {
            if cancel.is_cancelled() {
                bail!("Download canceled");
            }
            if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() {
                if let Err(error) = cancel.run(tokio::fs::create_dir_all(&local)).await? {
                    report.failures.push((path, error.to_string()));
                    continue;
                }
                progress(
                    &path,
                    Progress {
                        transferred: 0,
                        total: None,
                    },
                    DownloadProgressKind::Directory,
                );
                let entries = match cancel.run(self.session.read_dir(&path)).await? {
                    Ok(entries) => entries,
                    Err(error) => {
                        report.failures.push((path, error.to_string()));
                        continue;
                    }
                };
                let mut names = std::collections::HashSet::new();
                let first_child = stack.len();
                for entry in entries {
                    let name = entry.file_name();
                    if name == "." || name == ".." {
                        continue;
                    }
                    if !valid_name(&name) {
                        report
                            .failures
                            .push((entry.path(), "Invalid remote filename".into()));
                        continue;
                    }
                    let local_name = sanitize_local_name(&name);
                    let key = if cfg!(windows) {
                        local_name.to_lowercase()
                    } else {
                        local_name.clone()
                    };
                    if !names.insert(key) {
                        report.failures.push((
                            entry.path(),
                            "Local filename collides after sanitization".into(),
                        ));
                        continue;
                    }
                    stack.push((entry.path(), local.join(local_name), entry.metadata()));
                }
                stack[first_child..].reverse();
            } else {
                report.files_attempted = report.files_attempted.saturating_add(1);
                let total = if metadata.is_symlink() {
                    match cancel.run(self.session.metadata(&path)).await? {
                        Ok(attrs) => attrs.size,
                        Err(error) => {
                            report.failures.push((path, error.to_string()));
                            continue;
                        }
                    }
                } else {
                    metadata.size
                };
                if let Err(error) = self
                    .download_file(&path, &local, existing, cancel, total, |p| {
                        progress(&path, p, DownloadProgressKind::File)
                    })
                    .await
                {
                    if cancel.is_cancelled() {
                        bail!("Download canceled");
                    }
                    report.failures.push((path, error.to_string()));
                } else {
                    report.files_downloaded += 1;
                }
            }
        }
        Ok(report)
    }
}

async fn transfer<R: tokio::io::AsyncRead + Unpin, W: tokio::io::AsyncWrite + Unpin>(
    reader: &mut R,
    writer: &mut W,
    total: Option<u64>,
    cancel: &Cancellation,
    progress: &mut impl FnMut(Progress),
) -> Result<()> {
    let capacity = total.unwrap_or(256 * 1024).clamp(1, 256 * 1024) as usize;
    let mut buffer = vec![0; capacity];
    let mut transferred = 0;
    progress(Progress { transferred, total });
    loop {
        let size = cancel
            .run(reader.read(&mut buffer))
            .await?
            .context("read transfer")?;
        if size == 0 {
            break;
        }
        if total.is_some_and(|expected| size as u64 > expected.saturating_sub(transferred)) {
            bail!("Remote file changed size during download");
        }
        cancel
            .run(writer.write_all(&buffer[..size]))
            .await?
            .context("write transfer")?;
        transferred += size as u64;
        progress(Progress { transferred, total });
    }
    if total.is_some_and(|size| size != transferred) {
        bail!("Remote file changed size during download");
    }
    cancel
        .run(writer.flush())
        .await?
        .context("flush transfer")?;
    Ok(())
}

fn normalize(path: &str) -> String {
    if path.is_empty() {
        "/".into()
    } else {
        path.to_owned()
    }
}
fn valid_name(name: &str) -> bool {
    valid_listing_name(name)
}
fn valid_listing_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}
pub(crate) fn transfer_staging_name() -> Result<String> {
    let nonce = ring::rand::generate::<[u8; 16]>(&ring::rand::SystemRandom::new())
        .map_err(|_| anyhow!("Cannot generate staging filename"))?;
    Ok(format!(
        ".xxterm-{:032x}.part",
        u128::from_be_bytes(nonce.expose())
    ))
}

pub(crate) fn sanitize_local_name(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|ch| {
            if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || ch.is_control()
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = sanitized.trim_end_matches([' ', '.']);
    if trimmed.is_empty() {
        "_".into()
    } else {
        trimmed.into()
    }
}
fn validate_delete(path: &str) -> Result<()> {
    let normalized = normalize(path);
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.split('/').any(|p| p == ".." || p == ".") {
        bail!("Refusing unsafe remote deletion");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_entry_names_and_delete_guards() {
        for bad in ["", ".", "..", "a/b", "a\0b"] {
            assert!(!valid_name(bad));
        }
        for bad in ["", "/", ".", "/a/../", "../a"] {
            assert!(validate_delete(bad).is_err());
        }
        assert!(valid_name("hello world"));
        assert!(valid_name("a\\b"));
        assert!(valid_listing_name("a\\b"));
        assert!(validate_delete("/a/b").is_ok());
        assert!(validate_delete("/a\\b").is_ok());
        assert_eq!(normalize(r"/a\b"), r"/a\b");
    }
    #[tokio::test]
    async fn growing_download_stops_at_declared_size() {
        let mut output = Vec::new();
        let err = transfer(
            &mut tokio::io::repeat(1),
            &mut output,
            Some(4),
            &Cancellation::default(),
            &mut |_| {},
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("changed size"));
        assert_eq!(output, [1; 4]);
    }

    #[tokio::test]
    async fn cancelled_pending_operations_end_promptly() {
        let cancel = Cancellation::default();
        let other = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            other.cancel();
        });
        let result = cancel.run(std::future::pending::<()>()).await;
        assert!(result.is_err());
    }
}
