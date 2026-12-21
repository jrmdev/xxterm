//! Local PTY transport. Reader and writer work off the GUI thread.
use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};

use crate::profiles::{parse_arguments, Profile};
use crate::terminal::Size;

pub enum PtyEvent {
    Output(Vec<u8>),
    Closed,
}

pub struct LocalPty {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    input: Option<SyncSender<Vec<u8>>>,
    writer_thread: Option<thread::JoinHandle<()>>,
    pub output: Receiver<PtyEvent>,
}

impl LocalPty {
    pub fn spawn(
        program: &str,
        size: Size,
        wake: impl Fn() + Send + 'static,
    ) -> anyhow::Result<Self> {
        Self::spawn_command(program, &[], "", size, wake)
    }

    pub fn spawn_profile(
        profile: &Profile,
        size: Size,
        wake: impl Fn() + Send + 'static,
    ) -> anyhow::Result<Self> {
        let args = parse_arguments(&profile.args)?;
        Self::spawn_command(
            profile.program.trim(),
            &args,
            profile.cwd.trim(),
            size,
            wake,
        )
    }

    fn spawn_command(
        program: &str,
        args: &[String],
        cwd: &str,
        size: Size,
        wake: impl Fn() + Send + 'static,
    ) -> anyhow::Result<Self> {
        let pair = native_pty_system().openpty(pty_size(size))?;
        let mut cmd = CommandBuilder::new(program);
        for arg in args {
            cmd.arg(arg);
        }
        if !cwd.is_empty() {
            cmd.cwd(cwd);
        }
        if cfg!(unix) {
            cmd.env("TERM", "xterm-256color");
            cmd.env("COLORTERM", "truecolor");
        }
        let child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;
        // Bounded output provides backpressure without losing or reordering bytes.
        let (output_tx, output) = mpsc::sync_channel(64);
        let (input, input_rx) = mpsc::sync_channel::<Vec<u8>>(64);
        thread::spawn(move || {
            let mut buffer = [0; 8192];
            let mut draining = false;
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if !draining
                            && output_tx
                                .send(PtyEvent::Output(buffer[..n].to_vec()))
                                .is_err()
                        {
                            // On Windows, ClosePseudoConsole can wait for its output
                            // pipe to drain even after the child has exited.
                            draining = true;
                        }
                        if !draining {
                            wake();
                        }
                    }
                }
            }
            if !draining {
                let _ = output_tx.send(PtyEvent::Closed);
                wake();
            }
        });
        let writer_thread = thread::spawn(move || {
            while let Ok(data) = input_rx.recv() {
                if writer.write_all(&data).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            master: pair.master,
            child,
            input: Some(input),
            writer_thread: Some(writer_thread),
            output,
        })
    }

    pub fn write(&self, data: Vec<u8>) -> Result<(), mpsc::TrySendError<Vec<u8>>> {
        self.input
            .as_ref()
            .expect("PTY input available until drop")
            .try_send(data)
    }

    pub fn resize(&self, size: Size) -> anyhow::Result<()> {
        self.master.resize(pty_size(size))?;
        Ok(())
    }
}

impl Drop for LocalPty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        // Unblock a reader waiting on the bounded output channel before ConPTY closes.
        let (_, replacement) = mpsc::sync_channel(0);
        drop(std::mem::replace(&mut self.output, replacement));
        drop(self.input.take());
        if let Some(writer) = self.writer_thread.take() {
            let _ = writer.join();
        }
    }
}

fn pty_size(size: Size) -> PtySize {
    PtySize {
        rows: size.rows,
        cols: size.cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn profile_arguments_and_working_directory_reach_child() {
        let directory = tempfile::tempdir().unwrap();
        let (program, args) = if cfg!(windows) {
            ("cmd.exe", r#"/D /C "echo xxterm-profile-argument & cd""#)
        } else {
            (
                "/bin/sh",
                r#"-c "printf 'xxterm-profile-argument\\n'; pwd""#,
            )
        };
        let profile = Profile {
            id: "test".into(),
            name: "test".into(),
            program: program.into(),
            args: args.into(),
            cwd: directory.path().to_string_lossy().into_owned(),
            platform: crate::profiles::platform().into(),
        };
        let pty = LocalPty::spawn_profile(&profile, Size::new(80, 24), || {}).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut output = Vec::new();
        let mut terminal = crate::terminal::Terminal::new(Size::new(80, 24));
        while Instant::now() < deadline {
            match pty.output.recv_timeout(Duration::from_millis(250)) {
                Ok(PtyEvent::Output(bytes)) => {
                    terminal.advance(&bytes);
                    for event in terminal.take_events() {
                        if let alacritty_terminal::event::Event::PtyWrite(response) = event {
                            pty.write(response.into_bytes()).unwrap();
                        }
                    }
                    output.extend(bytes);
                    let text = String::from_utf8_lossy(&output).to_lowercase();
                    if text.contains("xxterm-profile-argument")
                        && text.contains(&profile.cwd.to_lowercase())
                    {
                        break;
                    }
                }
                Ok(PtyEvent::Closed) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
        }
        let output = String::from_utf8_lossy(&output).to_lowercase();
        assert!(output.contains("xxterm-profile-argument"), "{output}");
        assert!(output.contains(&profile.cwd.to_lowercase()), "{output}");
    }

    #[cfg_attr(not(unix), ignore = "requires Unix local PTY")]
    #[test]
    fn local_shell_terminal_environment_matches_reference() {
        let pty = LocalPty::spawn_command(
            "/bin/sh",
            &[
                "-c".into(),
                "printf 'TERM=%s\\nCOLORTERM=%s\\n' \"$TERM\" \"$COLORTERM\"".into(),
            ],
            "",
            Size::new(80, 24),
            || {},
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut output = Vec::new();
        while Instant::now() < deadline {
            match pty.output.recv_timeout(Duration::from_millis(250)) {
                Ok(PtyEvent::Output(bytes)) => {
                    output.extend(bytes);
                    let text = String::from_utf8_lossy(&output);
                    if text.contains("COLORTERM=truecolor") {
                        break;
                    }
                }
                Ok(PtyEvent::Closed) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
        }
        let output = String::from_utf8_lossy(&output);
        assert!(output.contains("TERM=xterm-256color"), "{output}");
        assert!(output.contains("COLORTERM=truecolor"), "{output}");
    }

    #[test]
    fn local_shell_round_trip_and_resize() {
        let (program, command, expected) = if cfg!(windows) {
            (
                "cmd.exe",
                "echo xxterm_%OS%_probe\r\n",
                "xxterm_Windows_NT_probe",
            )
        } else {
            (
                "/bin/sh",
                "printf '%s%s\\n' xxterm_ pty_probe\n",
                "xxterm_pty_probe",
            )
        };
        let pty = LocalPty::spawn(program, Size::new(80, 24), || {}).unwrap();
        pty.resize(Size::new(90, 30)).unwrap();
        pty.write(command.as_bytes().to_vec()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut output = Vec::new();
        let mut terminal = crate::terminal::Terminal::new(Size::new(90, 30));
        while Instant::now() < deadline {
            match pty.output.recv_timeout(Duration::from_millis(250)) {
                Ok(PtyEvent::Output(bytes)) => {
                    terminal.advance(&bytes);
                    for event in terminal.take_events() {
                        if let alacritty_terminal::event::Event::PtyWrite(response) = event {
                            pty.write(response.into_bytes()).unwrap();
                        }
                    }
                    output.extend_from_slice(&bytes);
                    if output
                        .windows(expected.len())
                        .any(|w| w == expected.as_bytes())
                    {
                        return;
                    }
                }
                Ok(PtyEvent::Closed) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        panic!(
            "shell did not produce probe: {}",
            String::from_utf8_lossy(&output)
        );
    }
}
