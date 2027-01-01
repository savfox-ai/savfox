//! Event pipeline: sending events, recording history, token usage tracking.

use super::*;

impl Session {
    /// Persist the event to rollout and send it to clients.
    pub(crate) async fn send_event(&self, turn_context: &TurnContext, msg: EventMsg) {
        // M11: derive the legacy fan-out from a borrow rather than cloning
        // `msg` upfront. `as_legacy_events` already takes `&self`, so we
        // can compute the legacy list before moving `msg` into the Event.
        let show_raw_agent_reasoning = self.show_raw_agent_reasoning();
        let legacy_events = msg.as_legacy_events(show_raw_agent_reasoning);

        let event = Event {
            id: turn_context.sub_id.clone(),
            msg,
        };
        self.send_event_raw(event).await;

        for legacy in legacy_events {
            let legacy_event = Event {
                id: turn_context.sub_id.clone(),
                msg: legacy,
            };
            self.send_event_raw(legacy_event).await;
        }
    }

    pub(crate) async fn send_event_raw(&self, event: Event) {
        // Record the last known agent status.
        if let Some(status) = agent_status_from_event(&event.msg) {
            self.agent_status.send_replace(status);
        }
        // M11: skip rollout persistence for per-token streaming deltas.
        // The final aggregated message / item already lands in rollout via
        // the ItemCompleted path, so persisting every fragment is pure IO
        // and allocation overhead with no replay benefit.
        if crate::event_queue::delta_bytes(&event.msg).is_none() {
            let rollout_items = [RolloutItem::EventMsg(event.msg.clone())];
            self.persist_rollout_items(&rollout_items).await;
        }
        if let Err(e) = self.tx_event.send(event).await {
            debug!("dropping event because channel is closed: {e}");
        }
    }

    /// Persist the event to the rollout file, flush it, and only then deliver it to clients.
    ///
    /// Most events can be delivered immediately after queueing the rollout write, but some
    /// clients (e.g. app-server session/rollback) re-read the rollout file synchronously on
    /// receipt of the event and depend on the marker already being visible on disk.
    pub(crate) async fn send_event_raw_flushed(&self, event: Event) {
        // Record the last known agent status.
        if let Some(status) = agent_status_from_event(&event.msg) {
            self.agent_status.send_replace(status);
        }
        // The flushed variant exists for events whose persistence ordering
        // matters (e.g. session-rollback markers), so callers should never
        // invoke it for streaming deltas. We guard anyway to keep the M11
        // invariant in one place and avoid surprise IO if a delta caller
        // is added in the future.
        if crate::event_queue::delta_bytes(&event.msg).is_none() {
            self.persist_rollout_items(&[RolloutItem::EventMsg(event.msg.clone())])
                .await;
            self.flush_rollout().await;
        }
        if let Err(e) = self.tx_event.send(event).await {
            debug!("dropping event because channel is closed: {e}");
        }
    }

    pub(crate) async fn emit_turn_item_started(&self, turn_context: &TurnContext, item: &TurnItem) {
        self.send_event(
            turn_context,
            EventMsg::ItemStarted(ItemStartedEvent {
                session_id: self.conversation_id,
                turn_id: turn_context.sub_id.clone(),
                item: item.clone(),
            }),
        )
        .await;
    }

    pub(crate) async fn emit_turn_item_completed(
        &self,
        turn_context: &TurnContext,
        item: TurnItem,
    ) {
        self.send_event(
            turn_context,
            EventMsg::ItemCompleted(ItemCompletedEvent {
                session_id: self.conversation_id,
                turn_id: turn_context.sub_id.clone(),
                item,
            }),
        )
        .await;
    }

    /// Records input items: always append to conversation history and
    /// persist these response items to rollout.
    pub(crate) async fn record_conversation_items(
        &self,
        turn_context: &TurnContext,
        items: &[ResponseItem],
    ) {
        self.record_into_history(items, turn_context).await;
        self.persist_rollout_response_items(items).await;
        self.send_raw_response_items(turn_context, items).await;
    }

    pub(super) async fn reconstruct_history_from_rollout(
        &self,
        turn_context: &TurnContext,
        rollout_items: &[RolloutItem],
    ) -> Vec<ResponseItem> {
        let mut history = ContextManager::new();
        for item in rollout_items {
            match item {
                RolloutItem::ResponseItem(response_item) => {
                    history.record_items(
                        std::iter::once(response_item),
                        turn_context.truncation_policy,
                    );
                }
                RolloutItem::Compacted(compacted) => {
                    if let Some(replacement) = &compacted.replacement_history {
                        history.replace(replacement.clone());
                    } else {
                        let user_messages = collect_user_messages(history.raw_items());
                        let rebuilt = compact::build_compacted_history(
                            self.build_initial_context(turn_context).await,
                            &user_messages,
                            &compacted.message,
                        );
                        history.replace(rebuilt);
                    }
                }
                RolloutItem::EventMsg(EventMsg::SessionRolledBack(rollback)) => {
                    history.drop_last_n_user_turns(rollback.num_turns);
                }
                _ => {}
            }
        }
        history.raw_items().to_vec()
    }

    /// Append ResponseItems to the in-memory conversation history only.
    pub(crate) async fn record_into_history(
        &self,
        items: &[ResponseItem],
        turn_context: &TurnContext,
    ) {
        let mut state = self.state.lock().await;
        state.record_items(items.iter(), turn_context.truncation_policy);
    }

    pub(crate) async fn record_model_warning(&self, message: impl Into<String>, ctx: &TurnContext) {
        self.services
            .otel_manager
            .counter("savfox.model_warning", 1, &[]);
        let item = ResponseItem::Message {
            id: None,
            role: "user".to_owned(),
            content: vec![ContentItem::InputText {
                text: format!("Warning: {}", message.into()),
            }],
            end_turn: None,
            phase: None,
        };

        self.record_conversation_items(ctx, &[item]).await;
    }

    pub(crate) async fn replace_history(&self, items: Vec<ResponseItem>) {
        let mut state = self.state.lock().await;
        state.replace_history(items);
    }

    async fn persist_rollout_response_items(&self, items: &[ResponseItem]) {
        let rollout_items: Vec<RolloutItem> = items
            .iter()
            .cloned()
            .map(RolloutItem::ResponseItem)
            .collect();
        self.persist_rollout_items(&rollout_items).await;
    }

    async fn send_raw_response_items(&self, turn_context: &TurnContext, items: &[ResponseItem]) {
        for item in items {
            self.send_event(
                turn_context,
                EventMsg::RawResponseItem(RawResponseItemEvent { item: item.clone() }),
            )
            .await;
        }
    }

    pub(crate) async fn persist_rollout_items(&self, items: &[RolloutItem]) {
        let recorder = {
            let guard = self.services.rollout.lock().await;
            guard.clone()
        };
        if let Some(rec) = recorder
            && let Err(e) = rec.record_items(items).await
        {
            error!("failed to record rollout items: {e:#}");
        }
    }

    pub(crate) async fn clone_history(&self) -> ContextManager {
        let state = self.state.lock().await;
        state.clone_history()
    }

    pub(crate) async fn update_token_usage_info(
        &self,
        turn_context: &TurnContext,
        token_usage: Option<&TokenUsage>,
    ) {
        let event = {
            let mut state = self.state.lock().await;
            let attribution = token_usage.map(|usage| {
                self.services
                    .agent_control
                    .record_reported_tokens(usage.total_tokens);
                state.update_token_info_from_usage(
                    usage,
                    turn_context.client.get_model_context_window(),
                );
                crate::protocol::TokenUsageAttribution {
                    model_provider_id: turn_context.client.config().model_provider_id.clone(),
                    request_model: turn_context.client.request_model_slug(),
                }
            });
            state.token_count_event(attribution)
        };
        self.send_event(turn_context, EventMsg::TokenCount(event))
            .await;
    }

    pub(crate) async fn recompute_token_usage(&self, turn_context: &TurnContext) {
        let Some(estimated_total_tokens) = self
            .clone_history()
            .await
            .estimate_token_count(turn_context)
        else {
            return;
        };
        {
            let mut state = self.state.lock().await;
            let mut info = state.token_info().unwrap_or(TokenUsageInfo {
                total_token_usage: TokenUsage::default(),
                last_token_usage: TokenUsage::default(),
                model_context_window: None,
            });

            info.last_token_usage = TokenUsage {
                input_tokens: 0,
                cached_input_tokens: 0,
                output_tokens: 0,
                reasoning_output_tokens: 0,
                total_tokens: estimated_total_tokens.max(0),
            };

            if info.model_context_window.is_none() {
                info.model_context_window = turn_context.client.get_model_context_window();
            }

            state.set_token_info(Some(info));
        }
        self.send_token_count_event(turn_context).await;
    }

    pub(crate) async fn update_rate_limits(
        &self,
        turn_context: &TurnContext,
        new_rate_limits: RateLimitSnapshot,
    ) {
        {
            let mut state = self.state.lock().await;
            state.set_rate_limits(new_rate_limits);
        }
        self.send_token_count_event(turn_context).await;
    }

    async fn send_token_count_event(&self, turn_context: &TurnContext) {
        let event = self.state.lock().await.token_count_event(None);
        self.send_event(turn_context, EventMsg::TokenCount(event))
            .await;
    }

    pub(crate) async fn set_total_tokens_full(&self, turn_context: &TurnContext) {
        if let Some(context_window) = turn_context.client.get_model_context_window() {
            let mut state = self.state.lock().await;
            state.set_token_usage_full(context_window);
        }
        self.send_token_count_event(turn_context).await;
    }

    pub(crate) async fn record_response_item_and_emit_turn_item(
        &self,
        turn_context: &TurnContext,
        response_item: ResponseItem,
    ) {
        // Add to conversation history and persist response item to rollout.
        self.record_conversation_items(turn_context, std::slice::from_ref(&response_item))
            .await;

        // Derive a turn item and emit lifecycle events if applicable.
        if let Some(item) = parse_turn_item(&response_item) {
            self.emit_turn_item_started(turn_context, &item).await;
            self.emit_turn_item_completed(turn_context, item).await;
        }
    }

    // Transfer accepted input to a shared write while the turn still owns it.
    // Never hold the turn lock across recorder backpressure or event delivery.
    pub(super) async fn record_turn_input(
        self: &Arc<Self>,
        context: &Arc<TurnContext>,
        opening: bool,
    ) -> Option<()> {
        use futures::FutureExt;
        let (items, write) = {
            let mut active = self.active_turn.lock().await;
            let turn = active.as_mut()?;
            let task = turn.tasks.get_mut(&context.sub_id)?;
            if !Arc::ptr_eq(&task.turn_context, context) {
                return None;
            }
            let items = if opening {
                vec![ResponseItem::from(crate::input::prepare_user_input(
                    task.opening_input.take()?,
                ))]
            } else {
                turn.turn_state
                    .lock()
                    .await
                    .take_pending_input(true)
                    .into_iter()
                    .map(ResponseItem::from)
                    .collect::<Vec<_>>()
            };
            if items.is_empty() {
                return Some(());
            }
            let items = Arc::new(items);
            let batch = items.clone();
            let session = Arc::downgrade(self);
            let ctx = context.clone();
            let write = async move {
                if let Some(session) = session.upgrade() {
                    session.record_into_history(&batch, &ctx).await;
                    session.persist_rollout_response_items(&batch).await;
                }
            }
            .boxed()
            .shared();
            task.input_write = Some(write.clone());
            (items, write)
        };
        write.await;
        self.send_raw_response_items(context, &items).await;
        Some(())
    }

    pub(super) async fn emit_user_turn_item(
        &self,
        turn_context: &TurnContext,
        input: &[UserInput],
    ) {
        // Keep UI-only text spans from the original input.
        let turn_item = TurnItem::UserMessage(UserMessageItem::new(input));
        self.emit_turn_item_started(turn_context, &turn_item).await;
        self.emit_turn_item_completed(turn_context, turn_item).await;
    }

    pub(crate) async fn notify_background_event(
        &self,
        turn_context: &TurnContext,
        message: impl Into<String>,
    ) {
        let event = EventMsg::BackgroundEvent(BackgroundEventEvent {
            message: message.into(),
        });
        self.send_event(turn_context, event).await;
    }

    pub(crate) async fn notify_stream_error(
        &self,
        turn_context: &TurnContext,
        message: impl Into<String>,
        savfox_error: SavfoxError,
    ) {
        let additional_details = savfox_error.to_string();
        let savfox_error_info = SavfoxErrorInfo::ResponseStreamDisconnected {
            http_status_code: savfox_error.http_status_code_value(),
        };
        let event = EventMsg::StreamError(StreamErrorEvent {
            message: message.into(),
            savfox_error_info: Some(savfox_error_info),
            additional_details: Some(additional_details),
        });
        self.send_event(turn_context, event).await;
    }
}
