//! Chat adapter interfaces shared by the gateway, engine and platform implementations.

#[cfg(feature = "arkret")]
pub mod arkret;

use async_trait::async_trait;
use serde_json::Value;

/// Actions emitted by a channel implementation from inbound webhook or event payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelAction {
    /// Start a new agent thread with the given prompt.
    StartThread { channel: String, prompt: String },
    /// Send a message to an existing thread.
    SendToThread { thread_id: String, message: String },
    /// Respond to an approval request.
    Approve { thread_id: String, decision: bool },
    /// No action needed for the inbound payload.
    Ignore,
}

/// Structured message for rich chat platform formatting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RichMessage {
    /// Main text content.
    pub text: String,
    /// Optional code blocks with language tags.
    pub code_blocks: Vec<CodeBlock>,
    /// Optional title/header.
    pub title: Option<String>,
    /// Color accent (platform-specific rendering).
    pub color: Option<String>,
}

/// Code block content attached to a rich message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeBlock {
    pub language: String,
    pub content: String,
}

impl RichMessage {
    /// Write a nonblank title first, followed by the text and fenced code blocks.
    #[must_use]
    pub fn to_plain_text(&self) -> String {
        let mut sections = Vec::new();
        if let Some(title) = self.title.as_ref().filter(|title| !title.trim().is_empty()) {
            sections.push(title.clone());
        }
        if !self.text.trim().is_empty() {
            sections.push(self.text.clone());
        }
        for block in &self.code_blocks {
            let longest = block
                .content
                .split(|ch| ch != '`')
                .map(str::len)
                .max()
                .unwrap_or(0);
            let fence = "`".repeat(3.max(longest + 1));
            let language = block
                .language
                .split(['\r', '\n', '`'])
                .next()
                .unwrap_or_default();
            sections.push(format!("{fence}{language}\n{}\n{fence}", block.content));
        }
        sections.join("\n")
    }
}

/// Trait for chat platform channel adapters.
// async-trait adds must_use to futures already covered by that lint.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait Channel: Send + Sync {
    /// Initialize the channel (connect to platform API, register commands, etc.).
    async fn start(&mut self) -> anyhow::Result<()>;

    /// Send a plain text message to a chat channel.
    async fn send_message(&self, channel: &str, message: &str) -> anyhow::Result<()>;

    /// Send a structured/rich message to a chat channel (code blocks, embeds, etc.).
    ///
    /// Default: formats as plain text with code blocks and delegates to `send_message`.
    /// Override for platform-specific rich formatting (embeds, cards, HTML, etc.).
    async fn send_rich_message(&self, channel: &str, msg: RichMessage) -> anyhow::Result<()> {
        let text = msg.to_plain_text();
        if text.is_empty() {
            return Ok(());
        }
        self.send_message(channel, &text).await
    }

    /// Handle an incoming webhook payload from the platform.
    async fn handle_webhook(&self, payload: Value) -> anyhow::Result<ChannelAction>;
}

pub const CHANNEL_NAMES: &[&str] = &[
    "discord",
    "dingtalk",
    "feishu",
    "googlechat",
    "irc",
    "line",
    "arkret",
    "matrix",
    "mattermost",
    "msteams",
    "signal",
    "slack",
    "telegram",
    "webhook",
    "whatsapp",
    "zalo",
];

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::task::{Context, Poll, Waker};

    use super::*;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    #[async_trait]
    impl Channel for Recorder {
        async fn start(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_message(&self, _: &str, message: &str) -> anyhow::Result<()> {
            self.0
                .lock()
                .expect("message log poisoned")
                .push(message.to_owned());
            Ok(())
        }
        async fn handle_webhook(&self, _: Value) -> anyhow::Result<ChannelAction> {
            Ok(ChannelAction::Ignore)
        }
    }

    #[test]
    fn fallback_keeps_title_and_code_and_skips_blank_messages() {
        let channel = Recorder::default();
        let title = RichMessage {
            title: Some("Heading".into()),
            ..Default::default()
        };
        let mut body = title.clone();
        body.text = "Body".into();
        let code = RichMessage {
            text: "Example".into(),
            code_blocks: vec![CodeBlock {
                language: "md".into(),
                content: "```".into(),
            }],
            ..Default::default()
        };
        for msg in [title, body, code, RichMessage::default()] {
            // The recorder never suspends.
            let mut future = channel.send_rich_message("test", msg);
            assert!(matches!(
                future
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop())),
                Poll::Ready(Ok(()))
            ));
        }
        assert_eq!(
            *channel.0.lock().expect("message log poisoned"),
            ["Heading", "Heading\nBody", "Example\n````md\n```\n````"]
        );
    }
}
