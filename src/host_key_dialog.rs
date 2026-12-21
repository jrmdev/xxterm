use std::sync::{mpsc, Arc};

use eframe::egui;
use xxterm::{
    session_store::SessionStore,
    settings::Scheme,
    ssh::{HostKeyRequest, HostKeyVerifier},
};

pub struct HostKeyDialog {
    pub verifier: HostKeyVerifier,
    requests: mpsc::Receiver<HostKeyRequest>,
    current: Option<HostKeyRequest>,
}

impl HostKeyDialog {
    pub fn new(store: Arc<SessionStore>, ctx: egui::Context) -> Self {
        let (send, requests) = mpsc::channel();
        let verifier = HostKeyVerifier::new(store, move |request| {
            if send.send(request).is_ok() {
                ctx.request_repaint();
            }
        });
        Self {
            verifier,
            requests,
            current: None,
        }
    }

    pub fn poll(&mut self) -> bool {
        // A tab or forwarding job can be closed during the handshake.
        while self.current.as_ref().is_none_or(|r| r.reply.is_closed()) {
            self.current = self.requests.try_recv().ok();
            if self.current.is_none() {
                return false;
            }
        }
        true
    }

    pub fn show(&mut self, ctx: &egui::Context, scheme: &Scheme) {
        let Some(request) = &self.current else { return };
        let mut trust = false;
        let mut cancel = false;
        let closed = super::titled_dialog(ctx, "Verify SSH host key", 520.0, scheme, |ui| {
            ui.label("This is the first connection to this SSH server in xxterm.");
            ui.monospace(format!("Host  {}", request.host));
            ui.monospace(format!("Port  {}", request.port));
            ui.monospace(format!("Key   {}", request.algorithm));
            ui.add(egui::Label::new(egui::RichText::new(&request.fingerprint).monospace()).wrap());
            ui.add_space(8.0);
            ui.label("Compare this fingerprint with one from a trusted source. If you cannot verify it, cancel the connection.");
            ui.add_space(12.0);
            super::dialog_actions(ui, |ui| {
                trust = super::dialog_primary(
                    ui,
                    "Trust and save",
                    scheme.ui("accent", scheme.ansi(4)),
                );
                cancel = ui.button("Cancel").clicked();
            });
        });
        if closed || cancel || trust {
            if let Some(request) = self.current.take() {
                let _ = request.reply.send(trust && !closed && !cancel);
            }
            ctx.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, PointerButton, Pos2, Rect, Vec2};
    use tokio::sync::oneshot;

    #[test]
    fn host_key_requires_a_deliberate_choice() {
        for accept in [false, true] {
            let ctx = egui::Context::default();
            let mut dialog =
                HostKeyDialog::new(Arc::new(SessionStore::in_memory().unwrap()), ctx.clone());
            let (reply, mut answer) = oneshot::channel();
            dialog.current = Some(HostKeyRequest {
                host: "demo.example.net".into(),
                port: 2222,
                algorithm: "ssh-ed25519".into(),
                fingerprint: "SHA256:test".into(),
                reply,
            });
            let mut draw = |events| {
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                        events,
                        ..Default::default()
                    },
                    |ctx| dialog.show(ctx, xxterm::settings::scheme("one-dark")),
                )
            };
            let _ = draw(vec![]);
            let _ = draw(vec![]);
            let key = |key| Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            };
            let out = draw(vec![key(Key::Enter)]);
            assert_eq!(answer.try_recv(), Err(oneshot::error::TryRecvError::Empty));
            let text_pos = |label: &str| {
                out.shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Text(t) if t.galley.job.text.contains(label) => {
                            Some(t.pos + t.galley.size() * 0.5)
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("missing {label}"))
            };
            for value in ["demo.example.net", "2222", "ssh-ed25519", "SHA256:test"] {
                text_pos(value);
            }
            if accept {
                let pos = text_pos("Trust and save");
                for pressed in [true, false] {
                    let _ = draw(vec![
                        Event::PointerMoved(pos),
                        Event::PointerButton {
                            pos,
                            button: PointerButton::Primary,
                            pressed,
                            modifiers: Default::default(),
                        },
                    ]);
                }
            } else {
                let _ = draw(vec![key(Key::Escape)]);
            }
            assert_eq!(answer.try_recv(), Ok(accept));
        }
    }
}
