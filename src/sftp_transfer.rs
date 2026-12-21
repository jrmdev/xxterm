//! Offset-based SFTP transfers. An upload becomes visible only after publication.
use super::{Cancellation, Progress, SftpClient};
use crate::ssh::SshConnection;
use anyhow::{anyhow, bail, ensure, Context, Result};
use futures_util::{stream, StreamExt, TryStreamExt};
use russh_sftp::{
    client::{error::Error as SftpError, RawSftpSession},
    protocol::{FileAttributes, OpenFlags, Packet, StatusCode, Version},
};
use std::{path::Path, time::Duration};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

const POSIX_RENAME: &str = "posix-rename@openssh.com";
const WRITE_CHUNK: usize = 32 * 1024;
const READ_CHUNK: u64 = 16 * 1024;
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(30);

async fn raw_session(connection: &SshConnection) -> Result<(RawSftpSession, Version)> {
    let channel = SftpClient::channel(connection).await?;
    let raw = RawSftpSession::new_with_config(channel.into_stream(), SftpClient::config());
    let version = raw.init().await.context("initialize transfer channel")?;
    Ok((raw, version))
}

pub(super) async fn download_large(
    connection: &SshConnection,
    remote: &str,
    output: &mut fs::File,
    size: u64,
    progress: &mut impl FnMut(Progress),
) -> Result<()> {
    let (raw, _) = raw_session(connection).await?;
    let handle = raw
        .open(remote, OpenFlags::READ, FileAttributes::empty())
        .await?
        .handle;
    let mut transferred = 0;
    progress(Progress {
        transferred,
        total: Some(size),
    });
    let reads = stream::iter(0..size.div_ceil(READ_CHUNK))
        .map(|index| {
            let raw = &raw;
            let handle = handle.as_str();
            async move {
                let start = index * READ_CHUNK;
                let len = (size - start).min(READ_CHUNK) as usize;
                let mut chunk = Vec::with_capacity(len);
                while chunk.len() < len {
                    let remaining = len - chunk.len();
                    let reply = raw
                        .read(handle, start + chunk.len() as u64, remaining as u32)
                        .await?;
                    ensure!(
                        !reply.data.is_empty() && reply.data.len() <= remaining,
                        "Invalid read length for {remote}"
                    );
                    chunk.extend(reply.data);
                }
                Ok::<_, anyhow::Error>(chunk)
            }
        })
        .buffered(64);
    tokio::pin!(reads);
    while let Some(chunk) = reads.try_next().await? {
        output.write_all(&chunk).await?;
        transferred += chunk.len() as u64;
        progress(Progress {
            transferred,
            total: Some(size),
        });
    }
    let end = raw.fstat(&handle).await?.attrs.size;
    ensure!(
        end.is_none_or(|length| length == size),
        "{remote} changed size during download"
    );
    raw.close(&handle).await?;
    Ok(())
}

async fn inspect(raw: &RawSftpSession, path: &str) -> Result<Option<FileAttributes>> {
    match raw.lstat(path).await {
        Ok(reply) => Ok(Some(reply.attrs)),
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect {path}")),
    }
}

async fn resolve(raw: &RawSftpSession, path: &str) -> Result<String> {
    raw.realpath(path)
        .await?
        .files
        .into_iter()
        .next()
        .map(|f| f.filename)
        .ok_or_else(|| anyhow!("Cannot resolve symlink {path}"))
}

async fn write_chunks(
    raw: &RawSftpSession,
    handle: &str,
    input: &mut (impl tokio::io::AsyncRead + Unpin),
    size: u64,
    mut progress: impl FnMut(Progress),
) -> Result<u64> {
    let mut writes = futures_util::stream::FuturesUnordered::new();
    let mut offset = 0;
    let mut transferred = 0;
    let mut eof = false;
    progress(Progress {
        transferred,
        total: Some(size),
    });
    while !eof || !writes.is_empty() {
        while !eof && writes.len() < 16 {
            let mut bytes = vec![0; WRITE_CHUNK];
            let count = timeout(UPLOAD_TIMEOUT, input.read(&mut bytes)).await??;
            if count == 0 {
                eof = true;
                break;
            }
            ensure!(
                count as u64 <= size.saturating_sub(offset),
                "Source grew during upload"
            );
            bytes.truncate(count);
            let start = offset;
            writes.push(async move { raw.write(handle, start, bytes).await.map(|_| count) });
            offset += count as u64;
        }
        if let Some(count) = writes.next().await {
            transferred += count? as u64;
            progress(Progress {
                transferred,
                total: Some(size),
            });
        }
    }
    Ok(transferred)
}

pub(crate) async fn upload(
    connection: &SshConnection,
    source: &Path,
    remote: &str,
    cancel: &Cancellation,
    progress: impl FnMut(Progress),
) -> Result<()> {
    let input = cancel
        .run(fs::File::open(source))
        .await?
        .context("open local file")?;
    let initial = cancel.run(input.metadata()).await??;
    ensure!(
        initial.is_file(),
        "{} is not a regular file",
        source.display()
    );
    upload_reader(
        connection,
        input,
        initial.len(),
        remote,
        cancel,
        progress,
        async {
            let current = fs::metadata(source).await?;
            ensure!(
                current.len() == initial.len() && current.modified()? == initial.modified()?,
                "{} changed during upload",
                source.display()
            );
            Ok(())
        },
    )
    .await
}

pub(super) async fn upload_reader(
    connection: &SshConnection,
    mut input: impl tokio::io::AsyncRead + Unpin,
    size: u64,
    remote: &str,
    cancel: &Cancellation,
    progress: impl FnMut(Progress),
    verify: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    let (raw, version) = cancel
        .run(timeout(UPLOAD_TIMEOUT, raw_session(connection)))
        .await???;
    raw.set_timeout(UPLOAD_TIMEOUT.as_secs());
    let (destination, original) = cancel
        .run(async {
            let attrs = inspect(&raw, remote).await?;
            if attrs.as_ref().is_some_and(|a| a.is_symlink()) {
                let path = resolve(&raw, remote).await?;
                let attrs = inspect(&raw, &path)
                    .await?
                    .context("Dangling destination symlink")?;
                Ok::<_, anyhow::Error>((path, Some(attrs)))
            } else {
                Ok((remote.to_owned(), attrs))
            }
        })
        .await??;
    let mut staging_attrs = FileAttributes::empty();
    if let Some(attrs) = &original {
        ensure!(
            attrs.file_type().is_file(),
            "{remote} must be a regular file"
        );
        ensure!(
            version
                .extensions
                .get(POSIX_RENAME)
                .is_some_and(|v| v == "1"),
            "Server does not support atomic replacement of {remote}"
        );
        cancel
            .run(async {
                let writable = raw
                    .open(&destination, OpenFlags::WRITE, FileAttributes::empty())
                    .await?;
                raw.close(writable.handle).await
            })
            .await??;
        staging_attrs.permissions = Some(0o600);
    }
    let parent = destination.rfind('/').map_or("", |i| &destination[..=i]);
    let stage = format!("{parent}{}", super::transfer_staging_name()?);
    let handle = raw
        .open(
            &stage,
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
            staging_attrs,
        )
        .await?
        .handle;
    let write = cancel
        .run(async {
            let count = write_chunks(&raw, &handle, &mut input, size, progress).await?;
            ensure!(count == size, "Source size changed during upload");
            verify.await?;
            if let Some(attrs) = &original {
                let staged = raw.fstat(&handle).await?.attrs;
                let mut preserve = FileAttributes::empty();
                preserve.permissions = attrs.permissions.map(|mode| mode & 0o777);
                if (staged.uid, staged.gid) != (attrs.uid, attrs.gid) {
                    preserve.uid = attrs.uid;
                    preserve.gid = attrs.gid;
                }
                raw.setstat(&stage, preserve).await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .and_then(|r| r);
    let close = timeout(
        if write.is_ok() {
            UPLOAD_TIMEOUT
        } else {
            Duration::from_secs(2)
        },
        raw.close(handle),
    )
    .await;
    let publish: Result<()> = async {
        write?;
        close.context("Timed out closing staged file")??;
        if let Some(attrs) = &original {
            let current = cancel.run(inspect(&raw, &destination)).await??;
            let fingerprint = |a: &FileAttributes| (a.size, a.mtime, a.permissions, a.uid, a.gid);
            ensure!(
                current.as_ref().map(fingerprint) == Some(fingerprint(attrs)),
                "{remote} changed during upload"
            );
        }
        if destination != remote {
            ensure!(
                cancel.run(resolve(&raw, remote)).await?? == destination,
                "{remote} symlink target changed during upload"
            );
        }
        ensure!(!cancel.is_cancelled(), "Upload canceled");
        // Once publication starts, wait for its acknowledgement even if the user cancels.
        if original.is_some() {
            let payload = russh_sftp::ser::to_bytes(&(&stage, &destination))?;
            match raw.extended(POSIX_RENAME, payload.to_vec()).await? {
                Packet::Status(status) if status.status_code == StatusCode::Ok => (),
                other => bail!("Atomic replacement failed: {other:?}"),
            }
        } else {
            raw.rename(&stage, &destination).await?;
        }
        Ok(())
    }
    .await;
    if publish.is_err() {
        let _ = timeout(Duration::from_secs(2), raw.remove(&stage)).await;
    }
    publish.with_context(|| format!("upload {remote}"))
}
