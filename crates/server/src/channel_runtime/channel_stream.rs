use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::session_bridge::GatewayChannel;

// ── StreamEvent ─────────────────────────────────────────────────────

/// One replaceable preview per invocation. Completion supersedes any unread
/// preview and cannot be overwritten by late callbacks.
enum StreamEvent {
    Preview { text: String, full: bool },
    Complete(Option<String>),
}

#[derive(Clone)]
pub(crate) struct StreamSender {
    tx: watch::Sender<StreamEvent>,
    limit: usize,
}

impl StreamSender {
    pub(crate) fn delta(&self, delta: &str) {
        self.tx.send_if_modified(|event| {
            let StreamEvent::Preview { text, full } = event else {
                return false;
            };
            if *full || delta.is_empty() {
                return false;
            }
            let end = delta.floor_char_boundary(self.limit - text.len());
            text.push_str(&delta[..end]);
            *full = end < delta.len() || text.len() == self.limit;
            end > 0
        });
    }

    pub(crate) fn complete(self, reply: &str) {
        // The caller retains the complete text for ordinary chunked delivery.
        let reply = (!reply.is_empty() && reply.len() <= self.limit).then(|| reply.to_owned());
        self.tx.send_replace(StreamEvent::Complete(reply));
    }
}

// ── StreamSink trait ─────────────────────────────────────────────────

/// Platform-agnostic interface for sending, editing, and deleting messages.
// async-trait adds must_use to futures already covered by that lint.
#[allow(clippy::double_must_use)]
#[async_trait]
pub(crate) trait StreamSink: Send + Sync + 'static {
    /// Send the initial message and return its ID (platform-specific string).
    async fn send_initial(&self, text: &str) -> Option<String>;
    /// An ambiguous receipt must prevent an automatic resend of that text.
    async fn send_checked(&self, text: &str) -> anyhow::Result<Option<String>> {
        Ok(self.send_initial(text).await)
    }
    /// Edit the message identified by `message_id` with new content.
    async fn edit_message(&self, message_id: &str, text: &str) -> anyhow::Result<()>;
    /// Delete the message identified by `message_id`.
    async fn delete_message(&self, message_id: &str);
    /// Maximum text length for a single message on this platform.
    fn max_length(&self) -> usize;
    /// Minimum interval between edits to avoid rate-limiting.
    fn throttle_interval(&self) -> Duration;
    /// Platform name for logging.
    fn platform_tag(&self) -> &'static str;
}

// ── ChannelStreamWriter ──────────────────────────────────────────────

/// Minimum accumulated characters before the first flush.
const MIN_FIRST_CHARS: usize = 20;

/// Generic stream writer that works with any platform implementing `StreamSink`.
pub(crate) struct ChannelStreamWriter {
    sink: Box<dyn StreamSink>,
    rx: watch::Receiver<StreamEvent>,
    /// If an initial "⏳" status message was sent, its ID is stored here
    /// so it can be deleted when the first real delta arrives.
    status_msg_id: Option<String>,
}

impl ChannelStreamWriter {
    pub(crate) fn channel(
        sink: Box<dyn StreamSink>,
        status_msg_id: Option<String>,
    ) -> (StreamSender, Self) {
        let limit = sink.max_length();
        let (tx, rx) = watch::channel(StreamEvent::Preview {
            text: String::new(),
            full: false,
        });
        (
            StreamSender { tx, limit },
            Self {
                sink,
                rx,
                status_msg_id,
            },
        )
    }

    /// Return true only after the complete final revision was acknowledged.
    /// False tells the caller to use its ordinary final-send retry path.
    /// An error means delivery is unknown and fallback could duplicate the reply.
    pub(crate) async fn run(mut self) -> anyhow::Result<bool> {
        let mut uncertain = None;
        let mut buffer = String::new();
        let mut message_id: Option<String> = None;
        let mut last_flush = Instant::now();
        let mut flushed_len: usize = 0;
        let mut status_deleted = self.status_msg_id.is_none();

        let tag = self.sink.platform_tag();
        let throttle = self.sink.throttle_interval();
        let max_len = self.sink.max_length();

        debug!(platform = tag, "Stream writer started");

        let final_reply = loop {
            let timed_out = match tokio::time::timeout(throttle, self.rx.changed()).await {
                Ok(Err(_)) => break None,
                Ok(Ok(())) => false,
                Err(_) => true,
            };
            // Never hold the watch read lock across a sink await. Copy only
            // when a preview is due, even if the model emits tiny fragments.
            let should_flush = {
                let event = self.rx.borrow_and_update();
                match &*event {
                    StreamEvent::Complete(reply) => break reply.clone(),
                    StreamEvent::Preview { text, .. } => {
                        let due = uncertain.is_none()
                            && (timed_out || last_flush.elapsed() >= throttle)
                            && text.len() > flushed_len
                            && (message_id.is_some() || text.len() >= MIN_FIRST_CHARS);
                        if due {
                            buffer.clone_from(text);
                        }
                        due
                    }
                }
            };
            if !status_deleted && !timed_out {
                if let Some(ref sid) = self.status_msg_id {
                    self.sink.delete_message(sid).await;
                }
                status_deleted = true;
            }
            if should_flush {
                if let Err(err) = self
                    .flush(tag, max_len, &buffer, &mut message_id, &mut flushed_len)
                    .await
                {
                    warn!(platform = tag, %err, "preview delivery unknown, waiting for final revision");
                    uncertain = Some(err);
                }
                last_flush = Instant::now();
            }
        };

        // Delete status if never deleted (no deltas received at all).
        if !status_deleted && let Some(ref sid) = self.status_msg_id {
            self.sink.delete_message(sid).await;
        }

        // On cancellation the caller sends an error. Oversized completed replies go
        // through normal chunking. In both cases retire any published preview.
        let Some(reply) = final_reply else {
            if let Some(ref mid) = message_id {
                self.sink.delete_message(mid).await;
            }
            return Ok(false);
        };
        if let Some(err) = uncertain
            && buffer == reply
        {
            return Err(err);
        }
        if message_id.is_some() && flushed_len == buffer.len() && buffer == reply {
            return Ok(true);
        }
        // An initial message ID only proves that an earlier prefix arrived.
        // Confirm the final revision, retrying edits of the same message rather
        // than issuing duplicate new messages on a transient edit failure.
        for attempt in 0..3 {
            if self
                .flush(tag, max_len, &reply, &mut message_id, &mut flushed_len)
                .await?
            {
                debug!(
                    platform = tag,
                    total_len = reply.len(),
                    "Stream writer finished"
                );
                return Ok(true);
            }
            if attempt < 2 {
                tokio::time::sleep(throttle).await;
            }
        }
        warn!(
            platform = tag,
            "final streaming revision failed; falling back to final send"
        );
        if let Some(ref mid) = message_id {
            self.sink.delete_message(mid).await;
        }
        Ok(false)
    }

    async fn flush(
        &self,
        tag: &str,
        max_len: usize,
        text: &str,
        message_id: &mut Option<String>,
        flushed_len: &mut usize,
    ) -> anyhow::Result<bool> {
        let display_text = if text.len() > max_len {
            &text[..text.floor_char_boundary(max_len)]
        } else {
            text
        };

        if let Some(ref mid) = *message_id {
            if let Err(error) = self.sink.edit_message(mid, display_text).await {
                warn!(platform = tag, %error, "stream edit failed");
                return Ok(false);
            }
        } else if let Some(mid) = self.sink.send_checked(display_text).await? {
            debug!(platform = tag, id = %mid, "Initial message sent");
            *message_id = Some(mid);
        } else {
            debug!(platform = tag, "Initial send returned no id");
            return Ok(false);
        }
        *flushed_len = text.len();
        Ok(true)
    }
}

// ── Platform Sinks ───────────────────────────────────────────────────
//
// Each sink holds only a `reqwest::Client` and the credentials needed to
// call the stateless helpers in `savfox_channels::{platform}::client`.
// This decouples the streaming layer from `GatewayChannel`.

#[cfg(feature = "external-channels")]
mod external {
    use super::*;
    /// Telegram streaming sink.
    pub(crate) struct TelegramSink {
        client: reqwest::Client,
        bot_token: String,
        chat_id: String,
        reply_to: Option<String>,
    }

    impl TelegramSink {
        pub(super) fn new(
            client: reqwest::Client,
            bot_token: String,
            chat_id: String,
            reply_to: Option<String>,
        ) -> Self {
            Self {
                client,
                bot_token,
                chat_id,
                reply_to,
            }
        }
    }

    #[async_trait]
    impl StreamSink for TelegramSink {
        async fn send_initial(&self, text: &str) -> Option<String> {
            self.send_checked(text).await.unwrap_or_else(|err| {
                warn!(%err, "Telegram status message delivery unknown");
                None
            })
        }

        async fn send_checked(&self, text: &str) -> anyhow::Result<Option<String>> {
            match savfox_channels::telegram::client::send_message(
                &self.client,
                &self.bot_token,
                &self.chat_id,
                text,
                Some("HTML"),
                self.reply_to.as_deref(),
            )
            .await
            {
                Ok(mid) => Ok(mid.map(|id| id.to_string())),
                Err(err) if err.is::<savfox_channels::telegram::client::DeliveryUnknown>() => {
                    Err(err)
                }
                Err(err) => {
                    warn!("[telegram-stream] send failed: {err}");
                    Ok(None)
                }
            }
        }

        async fn edit_message(&self, message_id: &str, text: &str) -> anyhow::Result<()> {
            let mid = message_id.parse::<i64>()?;
            savfox_channels::telegram::client::edit_message(
                &self.client,
                &self.bot_token,
                &self.chat_id,
                mid,
                text,
                Some("HTML"),
            )
            .await
        }

        async fn delete_message(&self, message_id: &str) {
            if let Ok(mid) = message_id.parse::<i64>() {
                let _ = savfox_channels::telegram::client::delete_message(
                    &self.client,
                    &self.bot_token,
                    &self.chat_id,
                    mid,
                )
                .await;
            }
        }

        fn max_length(&self) -> usize {
            4000
        }

        fn throttle_interval(&self) -> Duration {
            Duration::from_millis(1500)
        }

        fn platform_tag(&self) -> &'static str {
            "telegram"
        }
    }

    /// Discord streaming sink.
    pub(crate) struct DiscordSink {
        client: reqwest::Client,
        bot_token: String,
        channel_id: String,
        reply_to: Option<String>,
    }

    impl DiscordSink {
        pub(super) fn new(
            client: reqwest::Client,
            bot_token: String,
            channel_id: String,
            reply_to: Option<String>,
        ) -> Self {
            Self {
                client,
                bot_token,
                channel_id,
                reply_to,
            }
        }
    }

    #[async_trait]
    impl StreamSink for DiscordSink {
        async fn send_initial(&self, text: &str) -> Option<String> {
            match savfox_channels::discord::client::send_message_returning_id(
                &self.client,
                &self.bot_token,
                &self.channel_id,
                text,
                self.reply_to.as_deref(),
            )
            .await
            {
                Ok(mid) => mid,
                Err(err) => {
                    warn!("[discord-stream] send failed: {err}");
                    None
                }
            }
        }

        async fn edit_message(&self, message_id: &str, text: &str) -> anyhow::Result<()> {
            savfox_channels::discord::client::edit_message(
                &self.client,
                &self.bot_token,
                &self.channel_id,
                message_id,
                text,
            )
            .await
        }

        async fn delete_message(&self, message_id: &str) {
            let _ = savfox_channels::discord::client::delete_message(
                &self.client,
                &self.bot_token,
                &self.channel_id,
                message_id,
            )
            .await;
        }

        fn max_length(&self) -> usize {
            2000
        }

        fn throttle_interval(&self) -> Duration {
            Duration::from_millis(1000)
        }

        fn platform_tag(&self) -> &'static str {
            "discord"
        }
    }

    /// Slack streaming sink.
    pub(crate) struct SlackSink {
        client: reqwest::Client,
        bot_token: String,
        channel_id: String,
        thread_ts: Option<String>,
    }

    impl SlackSink {
        pub(super) fn new(
            client: reqwest::Client,
            bot_token: String,
            channel_id: String,
            thread_ts: Option<String>,
        ) -> Self {
            Self {
                client,
                bot_token,
                channel_id,
                thread_ts,
            }
        }
    }

    #[async_trait]
    impl StreamSink for SlackSink {
        async fn send_initial(&self, text: &str) -> Option<String> {
            match savfox_channels::slack::client::send_message_returning_id(
                &self.client,
                &self.bot_token,
                &self.channel_id,
                text,
                self.thread_ts.as_deref(),
            )
            .await
            {
                Ok(ts) => ts,
                Err(err) => {
                    warn!("[slack-stream] send failed: {err}");
                    None
                }
            }
        }

        async fn edit_message(&self, ts: &str, text: &str) -> anyhow::Result<()> {
            savfox_channels::slack::client::edit_message(
                &self.client,
                &self.bot_token,
                &self.channel_id,
                ts,
                text,
            )
            .await
        }

        async fn delete_message(&self, ts: &str) {
            let _ = savfox_channels::slack::client::delete_message(
                &self.client,
                &self.bot_token,
                &self.channel_id,
                ts,
            )
            .await;
        }

        fn max_length(&self) -> usize {
            40000
        }

        fn throttle_interval(&self) -> Duration {
            Duration::from_millis(1000)
        }

        fn platform_tag(&self) -> &'static str {
            "slack"
        }
    }

    /// Mattermost streaming sink.
    pub(crate) struct MattermostSink {
        client: reqwest::Client,
        server_url: String,
        access_token: String,
        channel_id: String,
        root_id: Option<String>,
    }

    impl MattermostSink {
        pub(super) fn new(
            client: reqwest::Client,
            server_url: String,
            access_token: String,
            channel_id: String,
            root_id: Option<String>,
        ) -> Self {
            Self {
                client,
                server_url,
                access_token,
                channel_id,
                root_id,
            }
        }
    }

    #[async_trait]
    impl StreamSink for MattermostSink {
        async fn send_initial(&self, text: &str) -> Option<String> {
            match savfox_channels::mattermost::client::send_message_returning_id(
                &self.client,
                &self.server_url,
                &self.access_token,
                &self.channel_id,
                text,
                self.root_id.as_deref(),
            )
            .await
            {
                Ok(pid) => pid,
                Err(err) => {
                    warn!("[mattermost-stream] send failed: {err}");
                    None
                }
            }
        }

        async fn edit_message(&self, post_id: &str, text: &str) -> anyhow::Result<()> {
            savfox_channels::mattermost::client::edit_message(
                &self.client,
                &self.server_url,
                &self.access_token,
                post_id,
                text,
            )
            .await
        }

        async fn delete_message(&self, post_id: &str) {
            let _ = savfox_channels::mattermost::client::delete_message(
                &self.client,
                &self.server_url,
                &self.access_token,
                post_id,
            )
            .await;
        }

        fn max_length(&self) -> usize {
            16383
        }

        fn throttle_interval(&self) -> Duration {
            Duration::from_millis(1000)
        }

        fn platform_tag(&self) -> &'static str {
            "mattermost"
        }
    }

    /// Feishu/Lark streaming sink.
    pub(crate) struct FeishuSink {
        client: reqwest::Client,
        base_url: String,
        tenant_token: String,
        receive_id: String,
        receive_id_type: String,
    }

    impl FeishuSink {
        pub(super) fn new(
            client: reqwest::Client,
            base_url: String,
            tenant_token: String,
            receive_id: String,
            receive_id_type: String,
        ) -> Self {
            Self {
                client,
                base_url,
                tenant_token,
                receive_id,
                receive_id_type,
            }
        }
    }

    #[async_trait]
    impl StreamSink for FeishuSink {
        async fn send_initial(&self, text: &str) -> Option<String> {
            match savfox_channels::feishu::client::send_message_returning_id(
                &self.client,
                &self.base_url,
                &self.tenant_token,
                &self.receive_id,
                &self.receive_id_type,
                text,
            )
            .await
            {
                Ok(mid) => mid,
                Err(err) => {
                    warn!("[feishu-stream] send failed: {err}");
                    None
                }
            }
        }

        async fn edit_message(&self, message_id: &str, text: &str) -> anyhow::Result<()> {
            savfox_channels::feishu::client::edit_message(
                &self.client,
                &self.base_url,
                &self.tenant_token,
                message_id,
                text,
            )
            .await
        }

        async fn delete_message(&self, message_id: &str) {
            let _ = savfox_channels::feishu::client::delete_message(
                &self.client,
                &self.base_url,
                &self.tenant_token,
                message_id,
            )
            .await;
        }

        fn max_length(&self) -> usize {
            // Feishu text messages have no strict limit, but keep a reasonable cap.
            30000
        }

        fn throttle_interval(&self) -> Duration {
            Duration::from_millis(1000)
        }

        fn platform_tag(&self) -> &'static str {
            "feishu"
        }
    }

    /// DingTalk streaming sink.
    ///
    /// DingTalk does not support editing text messages after sending, so
    /// `edit_message` is implemented as "recall old message + send new message".
    pub(crate) struct DingtalkSink {
        client: reqwest::Client,
        openapi_host: String,
        access_token: String,
        robot_code: String,
        target: DingtalkTarget,
        /// Track the current processQueryKey so we can recall-and-resend.
        current_key: tokio::sync::Mutex<Option<String>>,
    }

    pub(crate) enum DingtalkTarget {
        Dm { user_id: String },
        Group { conversation_id: String },
    }

    impl DingtalkSink {
        pub(super) fn new(
            client: reqwest::Client,
            openapi_host: String,
            access_token: String,
            robot_code: String,
            target: DingtalkTarget,
        ) -> Self {
            Self {
                client,
                openapi_host,
                access_token,
                robot_code,
                target,
                current_key: tokio::sync::Mutex::new(None),
            }
        }

        async fn send_text(&self, text: &str) -> Option<String> {
            let result = match &self.target {
                DingtalkTarget::Dm { user_id } => {
                    savfox_channels::dingtalk::client::send_dm_message_returning_id(
                        &self.client,
                        &self.openapi_host,
                        &self.access_token,
                        &self.robot_code,
                        user_id,
                        text,
                    )
                    .await
                }
                DingtalkTarget::Group { conversation_id } => {
                    savfox_channels::dingtalk::client::send_group_message_returning_id(
                        &self.client,
                        &self.openapi_host,
                        &self.access_token,
                        &self.robot_code,
                        conversation_id,
                        text,
                    )
                    .await
                }
            };
            match result {
                Ok(key) => key,
                Err(err) => {
                    warn!("[dingtalk-stream] send failed: {err}");
                    None
                }
            }
        }

        async fn recall(&self, process_query_key: &str) {
            let result = match &self.target {
                DingtalkTarget::Dm { .. } => {
                    savfox_channels::dingtalk::client::recall_dm_message(
                        &self.client,
                        &self.openapi_host,
                        &self.access_token,
                        &self.robot_code,
                        process_query_key,
                    )
                    .await
                }
                DingtalkTarget::Group { conversation_id } => {
                    savfox_channels::dingtalk::client::recall_group_message(
                        &self.client,
                        &self.openapi_host,
                        &self.access_token,
                        &self.robot_code,
                        conversation_id,
                        process_query_key,
                    )
                    .await
                }
            };
            if let Err(err) = result {
                warn!("[dingtalk-stream] recall failed: {err}");
            }
        }
    }

    #[async_trait]
    impl StreamSink for DingtalkSink {
        async fn send_initial(&self, text: &str) -> Option<String> {
            let key = self.send_text(text).await?;
            *self.current_key.lock().await = Some(key.clone());
            Some(key)
        }

        async fn edit_message(&self, _message_id: &str, text: &str) -> anyhow::Result<()> {
            let old_key = self.current_key.lock().await.clone();
            let new_key = self
                .send_text(text)
                .await
                .ok_or_else(|| anyhow::anyhow!("DingTalk replacement send failed"))?;
            *self.current_key.lock().await = Some(new_key);
            // Keep the old content visible until its replacement was accepted.
            if let Some(old_key) = old_key {
                self.recall(&old_key).await;
            }
            Ok(())
        }

        async fn delete_message(&self, message_id: &str) {
            let current = self.current_key.lock().await.take();
            self.recall(current.as_deref().unwrap_or(message_id)).await;
        }

        fn max_length(&self) -> usize {
            20000
        }

        fn throttle_interval(&self) -> Duration {
            // Longer throttle to avoid rate limits: each "edit" = recall + send = 2 API calls.
            Duration::from_millis(5000)
        }

        fn platform_tag(&self) -> &'static str {
            "dingtalk"
        }
    }
}
#[cfg(feature = "external-channels")]
use external::*;

// ── Sink factory ─────────────────────────────────────────────────────

/// Extra context for sink creation that some platforms need beyond the
/// basic `channel_id` and `reply_target`.
pub(crate) struct StreamSinkContext<'a> {
    pub peer_id: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    pub chat_type: Option<&'a str>,
    pub saved_channel_config_id: Option<&'a str>,
}

/// Create a `StreamSink` for the given platform, resolving tokens as needed.
/// Returns `None` if the platform doesn't support editing or tokens are missing.
pub(crate) async fn create_stream_sink(
    platform: &str,
    channel_id: &str,
    reply_target: Option<&str>,
    gw: &Arc<GatewayChannel>,
    ctx: Option<&StreamSinkContext<'_>>,
) -> Option<Box<dyn StreamSink>> {
    #[cfg(not(feature = "external-channels"))]
    {
        let _ = (platform, channel_id, reply_target, gw, ctx);
        None
    }
    #[cfg(feature = "external-channels")]
    {
        let client = gw.http_client().clone();

        match platform {
            "telegram" => {
                let token = if let Some(config_id) =
                    ctx.and_then(|context| context.saved_channel_config_id)
                {
                    let saved = savfox_core::config::channel_store::get_channel_config(
                        &gw.config().savfox_home,
                        config_id,
                    )
                    .await
                    .ok()??;
                    savfox_channels::telegram::TelegramChannelConfig::from_channel_config(&saved)?
                        .bot_token?
                } else {
                    gw.resolve_telegram_bot_token().await?
                };
                Some(Box::new(TelegramSink::new(
                    client,
                    token,
                    channel_id.to_owned(),
                    reply_target.map(ToOwned::to_owned),
                )))
            }
            "discord" => {
                let token = if let Some(config_id) =
                    ctx.and_then(|context| context.saved_channel_config_id)
                {
                    let saved = savfox_core::config::channel_store::get_channel_config(
                        &gw.config().savfox_home,
                        config_id,
                    )
                    .await
                    .ok()??;
                    savfox_channels::discord::DiscordChannelConfig::from_channel_config(&saved)?
                        .bot_token?
                } else {
                    gw.resolve_discord_bot_token().await?
                };
                Some(Box::new(DiscordSink::new(
                    client,
                    token,
                    channel_id.to_owned(),
                    reply_target.map(ToOwned::to_owned),
                )))
            }
            "slack" => {
                let token = gw.resolve_slack_bot_token().await?;
                Some(Box::new(SlackSink::new(
                    client,
                    token,
                    channel_id.to_owned(),
                    reply_target.map(ToOwned::to_owned),
                )))
            }
            "mattermost" => {
                let (server, token) = gw.resolve_mattermost_config().await?;
                Some(Box::new(MattermostSink::new(
                    client,
                    server,
                    token,
                    channel_id.to_owned(),
                    reply_target.map(ToOwned::to_owned),
                )))
            }
            "feishu" | "lark" => {
                // Feishu requires tenant token which may need runtime fetching.
                // Instance-backed events must resolve the exact saved config ID.
                let cfg = if let Some(config_id) =
                    ctx.and_then(|context| context.saved_channel_config_id)
                {
                    let saved = savfox_core::config::channel_store::get_channel_config(
                        &gw.config().savfox_home,
                        config_id,
                    )
                    .await
                    .ok()??;
                    let cfg =
                        savfox_channels::feishu::FeishuChannelConfig::from_channel_config(&saved)?;
                    savfox_channels::feishu::FeishuOutboundConfig {
                        base_url: cfg.base_url,
                        app_access_token: cfg.app_access_token,
                        app_id: cfg.app_id,
                        app_secret: cfg.app_secret,
                        receive_id_type: cfg.receive_id_type,
                    }
                } else {
                    crate::channel_runtime::feishu::resolve_feishu_outbound_config(
                        &gw.config().savfox_home,
                    )
                    .await
                    .ok()??
                };

                // Try direct tenant token first, then fetch via app_id/app_secret.
                let tenant_token = if let Some(t) = cfg
                    .app_access_token
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    t.to_owned()
                } else if let (Some(app_id), Some(app_secret)) = (
                    cfg.app_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty()),
                    cfg.app_secret
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty()),
                ) {
                    crate::channel_runtime::feishu::fetch_feishu_tenant_access_token(
                        &client,
                        &cfg.base_url,
                        app_id,
                        app_secret,
                    )
                    .await
                    .ok()?
                } else {
                    std::env::var("FEISHU_TENANT_ACCESS_TOKEN")
                        .or_else(|_| std::env::var("FEISHU_APP_ACCESS_TOKEN"))
                        .ok()?
                };

                let receive_id_type = savfox_channels::feishu::client::infer_receive_id_type(
                    channel_id,
                    &cfg.receive_id_type,
                );
                Some(Box::new(FeishuSink::new(
                    client,
                    cfg.base_url.clone(),
                    tenant_token,
                    channel_id.to_owned(),
                    receive_id_type,
                )))
            }
            "dingtalk" => {
                // DingTalk uses the Open API for send/recall. Requires client_id/client_secret
                // from the channel config to obtain an access token.
                let cfg = if let Some(config_id) =
                    ctx.and_then(|context| context.saved_channel_config_id)
                {
                    let saved = savfox_core::config::channel_store::get_channel_config(
                        &gw.config().savfox_home,
                        config_id,
                    )
                    .await
                    .ok()??;
                    savfox_channels::dingtalk::DingtalkChannelConfig::from_channel_config(&saved)?
                } else {
                    savfox_channels::dingtalk::load_dingtalk_channel_config(
                        &gw.config().savfox_home,
                    )
                    .await
                    .ok()??
                };
                let client_id = cfg
                    .client_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())?;
                let client_secret = cfg
                    .client_secret
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())?;

                let access_token = savfox_channels::dingtalk::client::fetch_access_token(
                    &client,
                    &cfg.openapi_host,
                    client_id,
                    client_secret,
                )
                .await
                .ok()?;

                // Determine target: DM (need user_id) or group (need conversation_id).
                let chat_type = ctx.and_then(|c| c.chat_type);
                let target = if let Some("dm" | "private" | "direct" | "single") = chat_type {
                    let user_id = ctx
                        .and_then(|c| c.peer_id)
                        .filter(|v| !v.trim().is_empty())?;
                    DingtalkTarget::Dm {
                        user_id: user_id.to_owned(),
                    }
                } else {
                    // Group chat or unknown — use conversation_id from thread_id.
                    let conversation_id = ctx
                        .and_then(|c| c.thread_id)
                        .filter(|v| !v.trim().is_empty())?;
                    DingtalkTarget::Group {
                        conversation_id: conversation_id.to_owned(),
                    }
                };

                Some(Box::new(DingtalkSink::new(
                    client,
                    cfg.openapi_host.clone(),
                    access_token,
                    client_id.to_owned(),
                    target,
                )))
            }
            _ => None,
        }
    }
}

/// Send an initial "⏳" status message on the given sink.
/// Returns the message ID that should be passed to `ChannelStreamWriter::channel`.
pub(crate) async fn send_status_message(sink: &dyn StreamSink) -> Option<String> {
    sink.send_initial("\u{23f3}").await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[cfg(feature = "external-channels")]
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{Mutex, Notify};

    use super::*;

    #[derive(Default)]
    struct DeliveryState {
        initial: Notify,
        unknown: bool,
        delivered: Mutex<String>,
        failures: AtomicUsize,
        attempts: AtomicUsize,
        deleted: AtomicUsize,
        edit_delay: Duration,
        pause_once: AtomicUsize,
        final_edits: AtomicUsize,
    }

    struct FailingSink(Arc<DeliveryState>);

    #[async_trait]
    impl StreamSink for FailingSink {
        async fn send_checked(&self, text: &str) -> anyhow::Result<Option<String>> {
            if self.0.unknown {
                self.0.attempts.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("delivery unknown");
            }
            Ok(self.send_initial(text).await)
        }

        async fn send_initial(&self, text: &str) -> Option<String> {
            *self.0.delivered.lock().await = text.to_owned();
            self.0.initial.notify_one();
            Some("message-1".to_owned())
        }

        async fn edit_message(&self, message_id: &str, text: &str) -> anyhow::Result<()> {
            assert_eq!(
                message_id, "message-1",
                "retries must edit the existing message"
            );
            self.0.attempts.fetch_add(1, Ordering::SeqCst);
            let pause = self.0.pause_once.swap(0, Ordering::SeqCst);
            let delay = self.0.edit_delay + Duration::from_millis(pause as u64);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if self
                .0
                .failures
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                    value.checked_sub(1)
                })
                .is_ok()
            {
                anyhow::bail!("injected edit failure");
            }
            if text.ends_with("[footer]") {
                self.0.final_edits.fetch_add(1, Ordering::SeqCst);
            }
            *self.0.delivered.lock().await = text.to_owned();
            Ok(())
        }

        async fn delete_message(&self, _message_id: &str) {
            self.0.deleted.fetch_add(1, Ordering::SeqCst);
        }

        fn max_length(&self) -> usize {
            4000
        }
        fn throttle_interval(&self) -> Duration {
            Duration::from_millis(2)
        }
        fn platform_tag(&self) -> &'static str {
            "test"
        }
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::print_stderr)]
    async fn slow_channels_keep_one_bounded_preview_and_deliver_one_final_revision() {
        for (delay_ms, pause_ms) in [(0, 0), (500, 0), (0, 5000)] {
            let state = Arc::new(DeliveryState {
                edit_delay: Duration::from_millis(delay_ms),
                ..Default::default()
            });
            let (tx, writer) =
                ChannelStreamWriter::channel(Box::new(FailingSink(state.clone())), None);
            let handle = tokio::spawn(writer.run());
            let mut peak_bytes = 0;
            for i in 0..3000 {
                if i == 1500 {
                    state.pause_once.store(pause_ms, Ordering::SeqCst);
                }
                tx.delta("x");
                {
                    let preview = tx.tx.borrow();
                    let StreamEvent::Preview { text, .. } = &*preview else {
                        panic!("premature completion");
                    };
                    peak_bytes = peak_bytes.max(text.len());
                    assert_eq!(text.len(), i + 1);
                }
                tokio::time::advance(Duration::from_millis(10)).await;
                tokio::task::yield_now().await;
            }
            assert_eq!(peak_bytes, 3000);
            assert!(state.attempts.load(Ordering::SeqCst) > 0);
            let reply = format!("{}[footer]", "x".repeat(3000));
            let started = Instant::now();
            let late = tx.clone();
            tx.complete(&reply);
            late.delta("ignored");
            assert!(
                tokio::time::timeout(Duration::from_secs(2), handle)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
            );
            assert_eq!(*state.delivered.lock().await, reply);
            assert_eq!(state.final_edits.load(Ordering::SeqCst), 1);
            eprintln!(
                "delay={delay_ms}ms pause={pause_ms}ms slots=1 peak_preview={peak_bytes}B final={}B ack={:?} edits={}",
                reply.len(),
                started.elapsed(),
                state.attempts.load(Ordering::SeqCst)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn saturated_preview_preserves_utf8_and_cancellation_exits() {
        let state = Arc::new(DeliveryState::default());
        let (tx, writer) = ChannelStreamWriter::channel(Box::new(FailingSink(state.clone())), None);
        let prefix = "x".repeat(tx.limit - 1);
        tx.delta(&prefix);
        tx.delta("界");
        tx.delta(&"z".repeat(100_000));
        assert!(
            matches!(&*tx.tx.borrow(), StreamEvent::Preview { text, full: true } if text == &prefix)
        );
        let handle = tokio::spawn(writer.run());
        state.initial.notified().await;
        drop(tx);
        assert!(
            !tokio::time::timeout(Duration::from_secs(1), handle)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        );
        assert_eq!(state.deleted.load(Ordering::SeqCst), 1);
    }

    async fn stream_with_edit_failures(failures: usize) -> (bool, Arc<DeliveryState>) {
        let state = Arc::new(DeliveryState::default());
        state.failures.store(failures, Ordering::SeqCst);
        let (sender, writer) =
            ChannelStreamWriter::channel(Box::new(FailingSink(state.clone())), None);
        let handle = tokio::spawn(writer.run());
        sender.delta("this prefix is already visible");
        tokio::time::timeout(Duration::from_secs(2), state.initial.notified())
            .await
            .unwrap();
        sender.delta(" and this is the final answer");
        sender.complete("this prefix is already visible and this is the final answer [footer]");
        (
            tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            state,
        )
    }

    #[tokio::test]
    async fn acknowledged_preview_is_replaced_by_a_different_final_reply_of_the_same_length() {
        let state = Arc::new(DeliveryState::default());
        let (tx, writer) = ChannelStreamWriter::channel(Box::new(FailingSink(state.clone())), None);
        let handle = tokio::spawn(writer.run());
        let preview = "the answer is provisional";
        let reply = "the answer is definitive!";
        assert_eq!(preview.len(), reply.len());
        tx.delta(preview);
        tokio::time::timeout(Duration::from_secs(2), state.initial.notified())
            .await
            .expect("preview reaches the sink");
        tx.complete(reply);
        assert!(handle.await.expect("writer completes").unwrap());
        assert_eq!(&*state.delivered.lock().await, reply);
        assert_eq!(state.attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn completion_without_deltas_publishes_the_entire_reply_with_its_footer() {
        let state = Arc::new(DeliveryState::default());
        let (tx, writer) = ChannelStreamWriter::channel(Box::new(FailingSink(state.clone())), None);
        let reply = "(no response from agent)\n\n---\nmodel footer";
        tx.complete(reply);
        assert!(writer.run().await.unwrap());
        assert_eq!(&*state.delivered.lock().await, reply);
    }

    #[tokio::test]
    async fn missing_or_oversized_completion_retires_the_streamed_preview() {
        for final_reply in [None, Some("x".repeat(4001))] {
            let state = Arc::new(DeliveryState::default());
            let (tx, writer) =
                ChannelStreamWriter::channel(Box::new(FailingSink(state.clone())), None);
            let handle = tokio::spawn(writer.run());
            tx.delta("this prefix is already visible");
            tokio::time::timeout(Duration::from_secs(2), state.initial.notified())
                .await
                .expect("preview reaches the sink");
            if let Some(reply) = final_reply {
                tx.complete(&reply);
            } else {
                drop(tx);
            }
            assert!(!handle.await.expect("writer completes").unwrap());
            assert_eq!(state.deleted.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn final_edit_failure_is_retried_without_duplicate_initial_send() {
        let (sent, state) = stream_with_edit_failures(1).await;
        assert!(sent);
        assert!(state.attempts.load(Ordering::SeqCst) >= 2);
        assert_eq!(
            &*state.delivered.lock().await,
            "this prefix is already visible and this is the final answer [footer]"
        );
        assert_eq!(state.deleted.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn exhausted_final_edit_retries_request_fallback_instead_of_success() {
        let (sent, state) = stream_with_edit_failures(usize::MAX).await;
        assert!(!sent, "an initial prefix is not successful final delivery");
        assert!(state.attempts.load(Ordering::SeqCst) >= 3);
        assert_eq!(
            &*state.delivered.lock().await,
            "this prefix is already visible"
        );
        assert_eq!(state.deleted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn unknown_delivery_does_not_retry_or_request_fallback() {
        let state = Arc::new(DeliveryState {
            unknown: true,
            ..Default::default()
        });
        let (tx, writer) = ChannelStreamWriter::channel(Box::new(FailingSink(state.clone())), None);
        tx.complete("reply");
        assert!(writer.run().await.is_err());
        assert_eq!(state.attempts.load(Ordering::SeqCst), 1);
    }

    #[cfg(feature = "external-channels")]
    async fn response_server(status: &str, body: &str) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            let header_end = loop {
                let count = socket.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                request.extend_from_slice(&chunk[..count]);
                if let Some(offset) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    break offset + 4;
                }
            };
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap_or(0);
            while request.len() < header_end + length {
                let count = socket.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                request.extend_from_slice(&chunk[..count]);
            }
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        (base_url, task)
    }

    #[tokio::test]
    #[cfg(feature = "external-channels")]
    async fn feishu_stream_edits_surface_http_and_business_rejections() {
        for (status, body) in [
            ("429 Too Many Requests", "{}"),
            ("200 OK", r#"{"code":230001,"msg":"rejected"}"#),
            ("200 OK", "not-json"),
        ] {
            let (base_url, task) = response_server(status, body).await;
            let sink = FeishuSink::new(
                reqwest::Client::new(),
                base_url,
                "test-token".to_owned(),
                "chat".to_owned(),
                "chat_id".to_owned(),
            );
            assert!(
                sink.edit_message("message-1", "final answer")
                    .await
                    .is_err()
            );
            task.await.unwrap();
        }
        let (base_url, task) = response_server("200 OK", r#"{"code":0}"#).await;
        let sink = FeishuSink::new(
            reqwest::Client::new(),
            base_url,
            "test-token".to_owned(),
            "chat".to_owned(),
            "chat_id".to_owned(),
        );
        sink.edit_message("message-1", "final answer")
            .await
            .unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    #[cfg(feature = "external-channels")]
    async fn mattermost_stream_edit_surfaces_server_failure() {
        let (base_url, task) = response_server("503 Service Unavailable", "{}").await;
        let sink = MattermostSink::new(
            reqwest::Client::new(),
            base_url,
            "test-token".to_owned(),
            "chat".to_owned(),
            None,
        );
        assert!(
            sink.edit_message("message-1", "final answer")
                .await
                .is_err()
        );
        task.await.unwrap();
    }
}
