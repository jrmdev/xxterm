//! Non-blocking bridge between the native UI and asynchronous SSH channels.
use crate::{
    ssh::{ConnectionSpec, ShellEvent, SshConnection},
    terminal::Size,
};
use std::{sync::Arc, thread};
use tokio::sync::{mpsc, watch};

pub enum SshPtyEvent {
    Connected(Arc<SshConnection>),
    Output(Vec<u8>),
    Exited(Option<u32>),
    Failed(String),
}

pub struct SshPty {
    input: mpsc::Sender<Vec<u8>>,
    resize: watch::Sender<Size>,
    stop: watch::Sender<bool>,
    pub output: mpsc::Receiver<SshPtyEvent>,
}

impl SshPty {
    pub fn spawn(
        chain: Vec<ConnectionSpec>,
        size: Size,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (input, input_rx) = mpsc::channel(64);
        let (resize, resize_rx) = watch::channel(size);
        let (stop, stop_rx) = watch::channel(false);
        let (output_tx, output) = mpsc::channel(64);
        let wake = Arc::new(wake);
        thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = output_tx
                        .blocking_send(SshPtyEvent::Failed(format!("SSH runtime: {error}")));
                    wake();
                    return;
                }
            };
            runtime.block_on(run(chain, input_rx, resize_rx, stop_rx, output_tx, wake));
        });
        Self {
            input,
            resize,
            stop,
            output,
        }
    }

    pub fn write(&self, bytes: Vec<u8>) -> Result<(), std::sync::mpsc::TrySendError<Vec<u8>>> {
        self.input.try_send(bytes).map_err(|error| match error {
            mpsc::error::TrySendError::Full(bytes) => std::sync::mpsc::TrySendError::Full(bytes),
            mpsc::error::TrySendError::Closed(bytes) => {
                std::sync::mpsc::TrySendError::Disconnected(bytes)
            }
        })
    }

    pub fn resize(&self, size: Size) -> anyhow::Result<()> {
        if self.resize.is_closed() {
            anyhow::bail!("SSH terminal is closed");
        }
        self.resize.send_replace(size);
        Ok(())
    }
}

impl Drop for SshPty {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

async fn send(
    output: &mpsc::Sender<SshPtyEvent>,
    wake: &Arc<impl Fn() + Send + Sync>,
    stop: &mut watch::Receiver<bool>,
    event: SshPtyEvent,
) -> bool {
    if *stop.borrow() {
        return false;
    }
    tokio::select! {
        biased;
        _ = stop.changed() => false,
        result = output.send(event) => { if result.is_ok() { wake(); true } else { false } }
    }
}

async fn run(
    chain: Vec<ConnectionSpec>,
    mut input: mpsc::Receiver<Vec<u8>>,
    mut resize: watch::Receiver<Size>,
    mut stop: watch::Receiver<bool>,
    output: mpsc::Sender<SshPtyEvent>,
    wake: Arc<impl Fn() + Send + Sync + 'static>,
) {
    let connect = async {
        let connection = SshConnection::connect(chain).await?;
        // Use the latest dimensions after authentication, not the dimensions from
        // when the user started connecting. A slow auth flow may span several resizes.
        let open_size = *resize.borrow_and_update();
        let shell = connection.open_shell(open_size).await?;
        Ok::<_, anyhow::Error>((connection, shell, open_size))
    };
    let result = tokio::select! { _ = stop.changed() => return, result = connect => result };
    let (connection, shell, open_size) = match result {
        Ok(pair) => pair,
        Err(error) => {
            let _ = send(
                &output,
                &wake,
                &mut stop,
                SshPtyEvent::Failed(format!("{error:#}")),
            )
            .await;
            return;
        }
    };
    if !send(
        &output,
        &wake,
        &mut stop,
        SshPtyEvent::Connected(connection),
    )
    .await
    {
        return;
    }
    let (mut reader, writer) = shell.into_split();
    let output_reader = output.clone();
    let wake_reader = wake.clone();
    let mut stop_reader = stop.clone();
    let mut reader_task = tokio::spawn(async move {
        loop {
            let event = tokio::select! { _ = stop_reader.changed() => return, event = reader.next_event() => event };
            let terminal = matches!(event, ShellEvent::Closed | ShellEvent::ExitStatus(_));
            let event = match event {
                ShellEvent::Output(bytes) => SshPtyEvent::Output(bytes),
                ShellEvent::ExitStatus(code) => SshPtyEvent::Exited(Some(code)),
                ShellEvent::Closed => SshPtyEvent::Exited(None),
            };
            if !send(&output_reader, &wake_reader, &mut stop_reader, event).await || terminal {
                return;
            }
        }
    });
    // Apply the latest dimensions if they changed while the shell request ran.
    let initial = *resize.borrow_and_update();
    if initial != open_size {
        let result = tokio::select! { _ = stop.changed() => None, result = writer.resize(initial) => Some(result) };
        match result {
            None => {
                reader_task.abort();
                return;
            }
            Some(Err(error)) => {
                let _ = send(
                    &output,
                    &wake,
                    &mut stop,
                    SshPtyEvent::Failed(format!("{error:#}")),
                )
                .await;
                reader_task.abort();
                return;
            }
            Some(Ok(())) => (),
        }
    }
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            changed = resize.changed() => {
                if changed.is_err() { break; }
                let size = *resize.borrow_and_update();
                let result = tokio::select! { _ = stop.changed() => None, _ = &mut reader_task => None, result = writer.resize(size) => Some(result) };
                match result { None => break, Some(Err(error)) => { let _ = send(&output, &wake, &mut stop, SshPtyEvent::Failed(format!("{error:#}"))).await; break; }, Some(Ok(())) => () }
            }
            bytes = input.recv() => match bytes {
                Some(bytes) => {
                    // Keep the write future alive across resize notifications: cancelling and
                    // restarting it could duplicate a partially transmitted paste.
                    let write = writer.write(&bytes);
                    tokio::pin!(write);
                    let result = loop {
                        tokio::select! {
                            biased;
                            _ = stop.changed() => break None,
                            _ = &mut reader_task => break None,
                            changed = resize.changed() => {
                                if changed.is_err() { break None; }
                                let size = *resize.borrow_and_update();
                                let result = tokio::select! {
                                    _ = stop.changed() => None,
                                    _ = &mut reader_task => None,
                                    result = writer.resize(size) => Some(result),
                                };
                                match result {
                                    None => break None,
                                    Some(Err(error)) => break Some(Err(error)),
                                    Some(Ok(())) => (),
                                }
                            }
                            result = &mut write => break Some(result),
                        }
                    };
                    match result { None => break, Some(Err(error)) => { let _ = send(&output, &wake, &mut stop, SshPtyEvent::Failed(format!("{error:#}"))).await; break; }, Some(Ok(())) => () }
                }
                None => break,
            },
            _ = &mut reader_task => break,
        }
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), writer.close()).await;
    reader_task.abort();
}
