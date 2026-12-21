use anyhow::{ensure, Context, Result};
use eframe::egui;
use ring::digest::{digest, SHA256};
use semver::Version;
use serde::Deserialize;
use std::{
    io::{Cursor, Read},
    path::PathBuf,
    sync::mpsc,
    time::Duration,
};

const RELEASE: &str = "https://api.github.com/repos/jrmdev/xxterm/releases/latest";
const MAX_BINARY: u64 = 256 * 1024 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    digest: Option<String>,
}

fn newer(tag: &str, current: &Version) -> Option<Version> {
    let version = Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()?;
    (version.pre.is_empty() && version.cmp_precedence(current).is_gt()).then_some(version)
}

fn platform() -> Option<String> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return None,
    };
    Some(format!("{}-{arch}", std::env::consts::OS))
}

struct Ready {
    version: Version,
    binary: Vec<u8>,
}

fn unpack(bytes: Vec<u8>, expected: &str, executable: &str) -> Result<Vec<u8>> {
    let hash: String = digest(&SHA256, &bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    ensure!(
        expected == format!("sha256:{hash}"),
        "Release checksum mismatch"
    );
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    let mut file = archive.by_name(executable)?;
    ensure!(
        file.is_file() && (1..=MAX_BINARY).contains(&file.size()),
        "Invalid release executable"
    );
    let mut binary = Vec::new();
    (&mut file).take(MAX_BINARY + 1).read_to_end(&mut binary)?;
    ensure!(
        binary.len() as u64 == file.size(),
        "Invalid executable length"
    );
    Ok(binary)
}

fn download() -> Result<Option<Ready>> {
    let Some(platform) = platform() else {
        return Ok(None);
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .user_agent(concat!("xxterm/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(180)))
        .build()
        .into();
    let metadata = agent
        .get(RELEASE)
        .call()?
        .body_mut()
        .with_config()
        .limit(2_000_000)
        .read_to_vec()?;
    let release: Release = serde_json::from_slice(&metadata)?;
    let Some(version) = newer(
        &release.tag_name,
        &Version::parse(env!("CARGO_PKG_VERSION"))?,
    ) else {
        return Ok(None);
    };
    let name = format!("xxterm_{version}-{platform}.zip");
    let Some(asset) = release.assets.iter().find(|asset| asset.name == name) else {
        return Ok(None);
    };
    let checksum = asset
        .digest
        .as_deref()
        .context("Missing release checksum")?;
    let url = format!(
        "https://github.com/jrmdev/xxterm/releases/download/{}/{name}",
        release.tag_name
    );
    let bytes = agent
        .get(url)
        .call()?
        .body_mut()
        .with_config()
        .limit(MAX_BINARY)
        .read_to_vec()?;
    let binary = unpack(
        bytes,
        checksum,
        if cfg!(windows) {
            "xxterm.exe"
        } else {
            "xxterm"
        },
    )?;
    Ok(Some(Ready { version, binary }))
}

#[derive(Default)]
pub struct Updater {
    pending: Option<mpsc::Receiver<Ready>>,
    ready: Option<Ready>,
    restart: Option<mpsc::Sender<PathBuf>>,
}

impl Updater {
    pub fn start(ctx: egui::Context, restart: mpsc::Sender<PathBuf>) -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            if let Ok(Some(ready)) = download() {
                let _ = tx.send(ready);
                ctx.request_repaint();
            }
        });
        Self {
            pending: Some(rx),
            ready: None,
            restart: Some(restart),
        }
    }

    pub fn poll(&mut self) -> bool {
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(ready) => {
                    self.ready = Some(ready);
                    self.pending = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.pending = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        self.ready.is_some()
    }

    pub fn badge(&mut self, ui: &mut egui::Ui, accent: egui::Color32) {
        let Some(ready) = &self.ready else { return };
        let button = egui::Button::new(
            egui::RichText::new("Update")
                .size(12.0)
                .strong()
                .color(super::button_ink(accent)),
        )
        .fill(accent)
        .corner_radius(6.0)
        .min_size(egui::vec2(52.0, 22.0));
        if !ui
            .add(button)
            .on_hover_text(format!("Install xxterm {}", ready.version))
            .clicked()
        {
            return;
        }
        let answer = rfd::MessageDialog::new()
            .set_title("Update xxterm?")
            .set_level(rfd::MessageLevel::Warning)
            .set_description(format!("Install xxterm {} and restart now?\n\nThis will close active sessions and interrupt transfers. Save your work first.", ready.version))
            .set_buttons(rfd::MessageButtons::YesNo)
            .show();
        if answer != rfd::MessageDialogResult::Yes {
            return;
        }
        match install(&ready.binary) {
            Ok(path) => {
                if let Some(tx) = self.restart.take() {
                    let _ = tx.send(path);
                }
                self.ready = None;
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(error) => show_error(format!("Could not install the update.\n{error:#}")),
        }
    }
}

fn install(binary: &[u8]) -> Result<PathBuf> {
    use std::io::Write;
    let path = std::env::current_exe()?.canonicalize()?;
    let mut staged =
        tempfile::NamedTempFile::new_in(path.parent().context("No installation folder")?)?;
    staged.write_all(binary)?;
    staged.as_file().sync_all()?;
    self_replace::self_replace(staged.path())?;
    Ok(path)
}

pub fn show_error(message: String) {
    rfd::MessageDialog::new()
        .set_title("xxterm update")
        .set_level(rfd::MessageLevel::Error)
        .set_description(message)
        .show();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn only_newer_stable_tags_qualify() {
        let current = Version::new(2, 9, 0);
        for tag in ["1.7.0", "v2.9.0", "2.9.0+build", "3.0.0-beta.1", "latest"] {
            assert_eq!(newer(tag, &current), None);
        }
        for tag in ["2.10.0", "v2.10.0"] {
            assert_eq!(newer(tag, &current), Some(Version::new(2, 10, 0)));
        }
    }

    #[test]
    fn toolbar_shows_update_only_after_worker_finishes() {
        let (tx, rx) = mpsc::channel();
        let mut updater = Updater {
            pending: Some(rx),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let schemes = xxterm::settings::schemes();
        let scheme = schemes.into_iter().next().unwrap();
        let mut draw = || {
            updater.poll();
            let output = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(188.0);
                    super::super::draw_sidebar_toolbar(
                        ui,
                        &mut super::super::SidebarPane::Sessions,
                        &mut false,
                        &mut updater,
                        scheme,
                    );
                });
            });
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(t) => Some(t.galley.job.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(!draw().iter().any(|text| text == "Update"));
        tx.send(Ready {
            version: Version::new(3, 0, 0),
            binary: vec![1],
        })
        .unwrap();
        assert_eq!(draw(), ["⚙", "▣", "⇅", "⇄", "Update", "◀"]);
    }

    #[test]
    fn replaces_disposable_executable() {
        const CHILD: &str = "XXTERM_TEST_UPDATE_COPY";
        const PAYLOAD: &[u8] = b"replacement payload";
        let exe = std::env::current_exe().unwrap();
        if let Some(copy) = std::env::var_os(CHILD) {
            assert_eq!(PathBuf::from(copy), exe.canonicalize().unwrap());
            assert_eq!(exe.file_name().unwrap(), "update-test.exe");
            assert_eq!(install(PAYLOAD).unwrap(), exe.canonicalize().unwrap());
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let copy = directory.path().join("update-test.exe");
        std::fs::copy(exe, &copy).unwrap();
        let copy = copy.canonicalize().unwrap();
        let status = std::process::Command::new(&copy)
            .env(CHILD, &copy)
            .args(["--exact", "updater::tests::replaces_disposable_executable"])
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read(copy).unwrap(), PAYLOAD);
    }

    #[test]
    fn requires_matching_digest_and_root_executable() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("xxterm.exe", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"test executable").unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        let mut checksum = String::from("sha256:");
        for b in digest(&SHA256, &bytes).as_ref() {
            checksum.push_str(&format!("{b:02x}"));
        }
        assert!(unpack(bytes.clone(), "sha256:wrong", "xxterm.exe").is_err());
        assert!(unpack(bytes.clone(), &checksum, "xxterm").is_err());
        assert_eq!(
            unpack(bytes, &checksum, "xxterm.exe").unwrap(),
            b"test executable"
        );
    }
}
