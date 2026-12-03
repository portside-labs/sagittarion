//! Asks the user about unknown or changed SSH host keys. The SSH task waits on a channel while the UI shows
//! the question; closing the dialog any way but "Trust" refuses the key.

use std::sync::mpsc;

use async_trait::async_trait;
use sag_connect::sag_ssh::{HostKeyPrompt, HostKeyVerifier};

pub struct Question {
    pub prompt: HostKeyPrompt,
    reply: Option<tokio::sync::oneshot::Sender<bool>>,
}

impl Question {
    pub fn answer(&mut self, trust: bool) {
        if let Some(tx) = self.reply.take() {
            let _ = tx.send(trust);
        }
    }
}

impl Drop for Question {
    fn drop(&mut self) {
        self.answer(false);
    }
}

pub struct UiVerifier {
    tx: mpsc::Sender<Question>,
    ctx: egui::Context,
}

impl UiVerifier {
    pub fn new(ctx: egui::Context) -> (UiVerifier, mpsc::Receiver<Question>) {
        let (tx, rx) = mpsc::channel();
        (UiVerifier { tx, ctx }, rx)
    }
}

#[async_trait]
impl HostKeyVerifier for UiVerifier {
    async fn confirm(&self, prompt: HostKeyPrompt) -> bool {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.tx.send(Question { prompt, reply: Some(tx) }).is_err() {
            return false;
        }
        self.ctx.request_repaint();
        rx.await.unwrap_or(false)
    }
}
