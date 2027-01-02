//! Session workspace. Browser transport remains independent from widget state.
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::result::Result;

mod options;
mod workspace;

use base64::Engine;
use glory::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

use super::helpers::{
    build_openai_chat_message_payload, parse_history_messages, parse_terminal_events,
};
use super::stream_updates::StreamUpdates;
use crate::api::client::stream_chat;
use crate::api::types::{AgentEntry, ChatAttachment, ChatMessage, SessionEntry, SessionsResponse};
use crate::components::markdown_renderer::markdown;
use crate::pages::common::{self, Query};
use crate::ui::{AppContext, error_text, set};

// Each asynchronous operation owns its result only until a newer operation
// or a change to the view invalidates its ticket, even within one session.
#[derive(Clone, Default)]
struct RequestGeneration(Rc<Cell<u64>>);

impl RequestGeneration {
    fn advance(&self) -> u64 {
        let next = self.0.get().wrapping_add(1);
        self.0.set(next);
        next
    }

    fn accepts(&self, ticket: u64, requested: &str, current: &str) -> bool {
        self.0.get() == ticket && requested == current
    }
}

#[derive(Clone)]
struct Conversation {
    session: Cage<String>,
    messages: Cage<Vec<ChatMessage>>,
    prompt: Cage<String>,
    agent: Cage<String>,
    model: Cage<String>,
    thinking: Cage<String>,
    reasoning: Cage<String>,
    busy: Cage<bool>,
    history_busy: Cage<bool>,
    history: RequestGeneration,
    submission: RequestGeneration,
    error: Cage<String>,
    request: Cage<String>,
    abort: Rc<RefCell<Option<web_sys::AbortController>>>,
    updates: Rc<RefCell<Option<StreamUpdates>>>,
    terminal_input: Cage<String>,
    checkpoint_summary: Cage<String>,
}

impl Conversation {
    fn new(scope: &Scope, path: &str) -> Self {
        Self {
            session: scope.cage(session_from_path(path)),
            messages: scope.cage(Vec::new()),
            prompt: scope.cage(String::new()),
            agent: scope.cage(query_value(path, "agent").unwrap_or_else(|| "default".into())),
            model: scope.cage(
                query_value(path, "model")
                    .unwrap_or_else(|| preference("savfox_default_model", "default")),
            ),
            thinking: scope.cage("medium".into()),
            reasoning: scope.cage("stream".into()),
            busy: scope.cage(false),
            history_busy: scope.cage(false),
            history: RequestGeneration::default(),
            submission: RequestGeneration::default(),
            error: scope.cage(String::new()),
            request: scope.cage(String::new()),
            abort: Rc::new(RefCell::new(None)),
            updates: Rc::new(RefCell::new(None)),
            terminal_input: scope.cage(String::new()),
            checkpoint_summary: scope.cage(String::new()),
        }
    }

    fn apply_history(&self, ticket: u64, session: &str, result: Result<Value, String>) {
        if !self
            .session
            .try_get()
            .is_ok_and(|current| self.history.accepts(ticket, session, &current))
        {
            return;
        }
        match result {
            // The history handler also returns application errors inside
            // successful RPC envelopes. A failed refresh must keep the view.
            Ok(value) => match value.get("error").and_then(Value::as_str) {
                Some(error) => set(self.error, error.to_owned()),
                None => set(self.messages, parse_history_messages(&value)),
            },
            Err(error) => set(self.error, error),
        }
        set(self.history_busy, false);
    }

    fn clear_view(&self) {
        self.history.advance();
        self.submission.advance();
        set(self.history_busy, false);
        set(self.messages, Vec::new());
        set(self.error, String::new());
    }
}

pub fn render(ctx: &AppContext, path: &str) -> Box<dyn Widget> {
    let scope = &ctx.scope;
    let state = Conversation::new(scope, path);
    let sessions = common::query(ctx, "sessions.list", None);
    let agents = common::query(ctx, "agents.list", None);
    let models = common::query(ctx, "models.list", None);
    let draft_agent = state.agent;
    let draft_model = state.model;
    let draft_session = state.session;
    let agent_catalog = agents.value;
    ctx.scope.effect(move || {
        let data = agent_catalog.get();
        let selected = draft_agent.get();
        if draft_session.get_untracked().is_empty() && draft_model.get_untracked() == "default" {
            let entry = common::array(&data, &["agents"]).into_iter().find(|entry| {
                common::item_id(entry) == selected
                    || (selected == "default" && entry["is_default"].as_bool() == Some(true))
            });
            if let Some(model) = entry
                .and_then(|entry| {
                    entry
                        .pointer("/native/model")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .filter(|value| !value.is_empty())
            {
                set(draft_model, model);
            }
        }
    });
    let selected = state.session;
    let agent = state.agent;
    let model = state.model;
    let catalog = sessions.value.map(session_catalog);
    ctx.scope.effect(move || {
        let selected = selected.get();
        let entry = catalog.with(|entries| {
            entries
                .iter()
                .find(|entry| entry.session_id == selected)
                .cloned()
        });
        if let Some(entry) = entry {
            if let Some(next) = &entry.agent_id
                && agent.get_untracked() != *next
            {
                set(agent, next.clone());
            }
            if let Some(next) = &entry.model
                && model.get_untracked() != *next
            {
                set(model, next.clone());
            }
        }
    });
    history_effect(ctx, &state);
    stream_notifications(ctx, &state);
    let abort = state.abort.clone();
    let updates = state.updates.clone();
    let history = state.history.clone();
    let _ = ctx.scope.on_cleanup(move || {
        history.advance();
        if let Some(controller) = abort.borrow_mut().take() {
            controller.abort();
        }
        if let Some(updates) = updates.borrow_mut().take() {
            updates.finish();
        }
    });

    workspace::render(ctx, &state, &sessions, catalog, &agents, &models)
}

// Decode and sort once per sessions.list update. Selection and filtering share
// the same entries without copying the raw JSON or the full session records.
fn session_catalog(value: &Value) -> Vec<Rc<SessionEntry>> {
    let Ok(mut response) = SessionsResponse::deserialize(value) else {
        return Vec::new();
    };
    response
        .entries
        .sort_by(|a, b| b.last_activity.cmp(&a.last_activity));
    response.entries.into_iter().map(Rc::new).collect()
}

fn history_effect(ctx: &AppContext, state: &Conversation) {
    let ctx_effect = ctx.clone();
    let state = state.clone();
    ctx.scope.effect(move || {
        let connected = ctx_effect.connected.get();
        let session = state.session.get();
        let ticket = state.history.advance();
        if !connected || session.is_empty() || state.busy.get_untracked() {
            set(state.history_busy, false);
            return;
        }
        set(state.history_busy, true);
        let ctx = ctx_effect.clone();
        let state = state.clone();
        ctx_effect.spawn(async move {
            let result = ctx
                .rpc
                .call::<Value>(
                    "chat.history",
                    Some(json!({"session_id":session,"limit":200})),
                )
                .await;
            state.apply_history(ticket, &session, result);
        });
    });
}

fn stream_notifications(ctx: &AppContext, state: &Conversation) {
    let state = state.clone();
    ctx.on_notification("agent.stream", move |payload| {
        if !matches_request(&payload, &state) {
            return;
        }
        if payload["kind"] == "status"
            && let Some(status) = payload["status"].as_str()
        {
            let _ = state.messages.try_revise(|messages| {
                if let Some(last) = messages.last_mut()
                    && last.role == "assistant"
                    && last.terminal_events.len() < 128
                {
                    last.terminal_events.extend(parse_terminal_events(Some(
                        &json!([{"event":"status","status":status}]),
                    )));
                }
            });
        }
        if let Some(delta) = payload["delta"].as_str() {
            let kind = payload["kind"].as_str().unwrap_or("text");
            if let Some(updates) = state.updates.borrow().as_ref()
                && matches!(kind, "text" | "reasoning" | "thinking")
            {
                updates.push(delta, kind != "text");
            }
        }
    });
}

fn matches_request(payload: &Value, state: &Conversation) -> bool {
    let request = state.request.try_get().unwrap_or_default();
    !request.is_empty() && payload["request_id"].as_str() == Some(request.as_str())
}

#[derive(Clone)]
struct ChatSubmission {
    text: String,
    attachments: Vec<ChatAttachment>,
}

#[derive(Clone, Copy)]
struct ComposerState {
    files: Cage<Vec<glory::render::FileInfo>>,
    picker_status: Cage<sapid::FileStatus>,
    file_controller: Cage<Option<sapid::FileController>>,
    composing: Cage<bool>,
    reading_attachments: Cage<bool>,
}

fn submit_chat(
    ctx: &AppContext,
    state: &Conversation,
    agents: &Cage<Value>,
    sessions: &Query,
    composer: ComposerState,
) {
    let ComposerState {
        files,
        picker_status,
        file_controller,
        composing,
        reading_attachments,
    } = composer;
    if state.busy.get() || reading_attachments.get() {
        return;
    }
    let text = state.prompt.get();
    let selected = files.get();
    let rejection = if !ctx.connected.get() {
        Some("Message could not be sent: disconnected")
    } else if composing.get() {
        Some("Message could not be sent: finish composing the text first")
    } else if picker_status.get() == sapid::FileStatus::Choosing {
        Some("Message could not be sent: finish choosing files first")
    } else if text.trim().is_empty() && selected.is_empty() {
        Some("Message could not be sent: enter a message or attach a file")
    } else {
        None
    };
    if let Some(message) = rejection {
        set(state.error, message.to_owned());
        return;
    }
    let controller = file_controller.get();
    let ticket = state.submission.advance();
    let session = state.session.get_untracked();
    set(reading_attachments, true);
    set(state.error, String::new());
    let ctx = ctx.clone();
    let state = state.clone();
    let agents = agents.get();
    let sessions = sessions.clone();
    ctx.clone().spawn(async move {
        let result = read_attachments(selected, controller.as_ref()).await;
        // New Session can reset an already empty session ID while a file is
        // loading. Invalidate both success and error before touching the draft.
        if !state
            .submission
            .accepts(ticket, &session, &state.session.get_untracked())
        {
            set(reading_attachments, false);
            return;
        }
        let attachments = match result {
            Ok(attachments) => attachments,
            Err(error) => {
                set(state.error, error);
                set(reading_attachments, false);
                return;
            }
        };
        if let Some(controller) = controller {
            let _ = controller.clear();
            crate::ui::flush();
        }
        state.history.advance();
        set(state.history_busy, false);
        set(state.busy, true);
        set(reading_attachments, false);
        let submission = ChatSubmission { text, attachments };
        let result = send(&ctx, &state, submission, agents).await;
        if let Some(updates) = state.updates.borrow_mut().take() {
            updates.finish();
        }
        if result.is_ok() {
            crate::utils::notifications::notify_if_enabled(
                "Savfox response ready",
                "Your conversation has a new response.",
            );
        }
        if let Err(error) = result {
            set(state.error, error);
        }
        set(state.busy, false);
        set(state.request, String::new());
        state.abort.borrow_mut().take();
        sessions.refresh();
    });
}

fn composer(
    ctx: &AppContext,
    state: &Conversation,
    agents: &Query,
    sessions: &Query,
) -> Box<dyn Widget> {
    let ctx = ctx.clone();
    let state = state.clone();
    let agents = agents.clone();
    let sessions = sessions.clone();
    Box::new(widget(move |scope| {
        let files = scope.cage(Vec::new());
        let picker_status = scope.cage(sapid::FileStatus::Idle);
        let file_controller = scope.cage(None::<sapid::FileController>);
        let composing = scope.cage(false);
        let reading_attachments = scope.cage(false);
        let input = ComposerState {
            files,
            picker_status,
            file_controller,
            composing,
            reading_attachments,
        };
        let editable = scope.bond({
            let connected = ctx.connected;
            let busy = state.busy;
            move || connected.get() && !busy.get() && !reading_attachments.get()
        });
        let can_send = scope.bond(move || {
            editable.get() && !composing.get() && picker_status.get() != sapid::FileStatus::Choosing
        });
        let editor = sapid::field("savfox-chat-message")
            .label(if ctx.locale.get_untracked() == crate::i18n::Locale::ZhCn {
                "消息"
            } else {
                "Message"
            })
            .control({
                let prompt = state.prompt;
                let ctx = ctx.clone();
                let state = state.clone();
                let agents = agents.clone();
                let sessions = sessions.clone();
                move |field| {
                    sapid::textarea()
                        .field(field)
                        .rows(2)
                        .min_rows(2)
                        .max_rows(10)
                        .autosize(true)
                        .placeholder(if ctx.locale.get_untracked() == crate::i18n::Locale::ZhCn {
                            "提问、描述任务，或粘贴代码…"
                        } else {
                            "Ask a question, describe a task, or paste code…"
                        })
                        .value(prompt)
                        .enabled(editable)
                        .on_value_change(move |value| set(prompt, value))
                        .on(glory::render::EventKind::Composition, move |event| {
                            if let glory::render::Event::Composition { active } = event {
                                set(composing, active);
                            }
                        })
                        .on(glory::render::EventKind::Keyboard, {
                            let ctx = ctx.clone();
                            let state = state.clone();
                            let agents = agents.clone();
                            let sessions = sessions.clone();
                            move |event| {
                                if matches!(
                                    event,
                                    glory::render::Event::Keyboard {
                                        command: glory::render::KeyboardCommand::Submit,
                                        ..
                                    }
                                ) {
                                    submit_chat(&ctx, &state, &agents.value, &sessions, input);
                                }
                            }
                        })
                }
            });
        let actions = glory::ui::view().class("sapid-prompt-actions").fill((
            sapid::submit_button()
                .label(ctx.tr("chat.send_message"))
                .enabled(can_send),
            sapid::button()
                .label(ctx.tr("chat.stop_generation"))
                .enabled(scope.bond({
                    let connected = ctx.connected;
                    let busy = state.busy;
                    move || connected.get() && busy.get()
                }))
                .on_press({
                    let ctx = ctx.clone();
                    let state = state.clone();
                    move || {
                        if let Some(controller) = state.abort.borrow().as_ref() {
                            controller.abort();
                        }
                        let task_ctx = ctx.clone();
                        let session = state.session.get();
                        let error = state.error;
                        ctx.spawn(async move {
                            if !session.is_empty()
                                && let Err(message) = task_ctx
                                    .rpc
                                    .call::<Value>(
                                        "chat.abort",
                                        Some(json!({"session_id":session})),
                                    )
                                    .await
                            {
                                set(error, message);
                            }
                        });
                        set(state.request, String::new());
                    }
                }),
            sapid::file_input()
                .label(ctx.tr("chat.attach_image"))
                .configuration(glory::render::FileConfig {
                    multiple: true,
                    max_files: 8,
                    filters: vec![glory::render::FileFilter::Mime("image/*".into())],
                    max_file_bytes: 10 * 1024 * 1024,
                    max_total_bytes: 32 * 1024 * 1024,
                    ..Default::default()
                })
                .enabled(editable)
                .files_ref(files)
                .status_ref(picker_status)
                .controller_ref(file_controller),
        ));
        sapid::form("savfox-chat")
            .class(scope.bond({
                let busy = state.busy;
                move || {
                    if busy.get() {
                        "chat-composer chat-composer--busy".into()
                    } else {
                        "chat-composer".into()
                    }
                }
            }))
            .enabled(ctx.connected)
            .fill((editor, actions))
            .on_submit({
                let ctx = ctx.clone();
                let state = state.clone();
                let agents = agents.clone();
                let sessions = sessions.clone();
                move |_| {
                    submit_chat(&ctx, &state, &agents.value, &sessions, input);
                }
            })
            .build(scope)
    }))
}

async fn send(
    ctx: &AppContext,
    state: &Conversation,
    submission: ChatSubmission,
    agents: Value,
) -> Result<(), String> {
    let attachments = submission.attachments;
    let prompt = submission.text.trim().to_owned();
    let session = state.session.get();
    let agent = state.agent.get();
    let model = state.model.get();
    let label = savfox_server_protocol::derive_session_label(Some(&prompt), None, None)
        .unwrap_or_else(|| "New session".into());
    let mut patch = json!({"label":label,"model":model,"overrides":{"model":model,"thinking":state.thinking.get(),"reasoning":state.reasoning.get()}});
    if session.is_empty() {
        patch["agent"] = json!(agent);
    } else {
        patch["session_id"] = json!(session);
    }
    let patched = ctx.rpc.call::<Value>("sessions.patch", Some(patch)).await?;
    let session = patched["session_id"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or(&session)
        .to_owned();
    if session.is_empty() {
        return Err("Gateway did not return a session ID".into());
    }
    // Keep the current page mounted while giving this draft a shareable URL.
    crate::utils::deep_link::replace_url(&format!("/sessions?session_id={}", encode(&session)));
    if state.session.get_untracked() != session {
        let _ = state.session.try_revise(|value| *value = session.clone());
    }
    set(state.prompt, String::new());
    let _ = state.messages.try_revise(|messages| {
        messages.push(ChatMessage {
            role: "user".into(),
            content: prompt.clone(),
            attachments: attachments.clone(),
            timestamp: None,
            thinking: None,
            terminal_events: Vec::new(),
        });
        messages.push(ChatMessage {
            role: "assistant".into(),
            content: String::new(),
            attachments: Vec::new(),
            timestamp: None,
            thinking: None,
            terminal_events: Vec::new(),
        });
    });
    crate::ui::flush();
    let last_index = state.messages.with_untracked(|messages| messages.len() - 1);
    let active_message = state.messages.item(last_index);
    let updates = StreamUpdates::new(active_message);
    *state.updates.borrow_mut() = Some(updates.clone());
    let entries = common::array(&agents, &["agents", "entries"]);
    let terminal = entries
        .into_iter()
        .filter_map(|entry| serde_json::from_value::<AgentEntry>(entry).ok())
        .any(|entry| {
            (entry.id.as_deref() == Some(&agent) || entry.name == agent)
                && entry.kind.as_str() == "terminal"
        });
    if terminal {
        let request = uuid::Uuid::new_v4().to_string();
        set(state.request, request.clone());
        let sent=ctx.rpc.call::<Value>("chat.send",Some(json!({"message":prompt,"agent":agent,"session_id":session,"request_id":request,"attachments":attachments}))).await;
        let result = match sent {
            Ok(value) => value,
            Err(error) => {
                // Query the owner-bound snapshot after a transport failure.
                // Never replay the prompt or repeat a tool call.
                let mut recovered = None;
                for _ in 0..60 {
                    if state.request.try_get().ok().as_ref() != Some(&request) {
                        break;
                    }
                    if ctx.connected.try_get().unwrap_or(false) {
                        let Ok(snapshot) = ctx
                            .rpc
                            .call::<Value>("chat.run.get", Some(json!({"request_id":request})))
                            .await
                        else {
                            break;
                        };
                        if snapshot["session_id"] != session {
                            break;
                        }
                        match snapshot["status"].as_str() {
                            Some("completed") => {
                                recovered = Some(
                                    json!({"response":snapshot["reply"],"terminal":{"events":snapshot["usage"]["events"]}}),
                                );
                                break;
                            }
                            Some("starting" | "running") => {}
                            _ => break,
                        }
                    }
                    crate::utils::sleep_ms(1000).await;
                }
                recovered.ok_or(error)?
            }
        };
        updates.finish();
        let _ = active_message.try_revise(|message| {
            if let Some(content) = result
                .get("raw_response")
                .or_else(|| result.get("response"))
                .and_then(Value::as_str)
            {
                message.content = content.into();
            }
            message.terminal_events = parse_terminal_events(
                result
                    .get("terminal")
                    .and_then(|terminal| terminal.get("events")),
            );
        });
        crate::ui::flush();
    } else {
        let controller = web_sys::AbortController::new().map_err(|error| format!("{error:?}"))?;
        *state.abort.borrow_mut() = Some(controller.clone());
        let reasoning_updates = updates.clone();
        let mut reasoning = move |chunk: &str| {
            reasoning_updates.push(chunk, true);
        };
        let result = stream_chat(
            build_openai_chat_message_payload(&prompt, &attachments),
            model,
            Some(session),
            move |chunk| {
                updates.push(chunk, false);
            },
            Some(&mut reasoning),
            Some(controller.signal()),
        )
        .await;
        if let Err(error) = result
            && !controller.signal().aborted()
        {
            return Err(error);
        }
    }
    Ok(())
}

async fn read_attachments(
    files: Vec<glory::render::FileInfo>,
    controller: Option<&sapid::FileController>,
) -> Result<Vec<ChatAttachment>, String> {
    let mut attachments = Vec::new();
    if files.is_empty() {
        return Ok(attachments);
    }
    let controller = controller.ok_or("File access is unavailable")?;
    for file in files {
        if !file.media_type.starts_with("image/") {
            return Err("Only image attachments are supported".into());
        }
        let bytes = crate::utils::files::read(controller, &file).await?;
        attachments.push(ChatAttachment {
            filename: file.name,
            mime_type: file.media_type,
            data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        });
    }
    Ok(attachments)
}

fn query_value(path: &str, key: &str) -> Option<String> {
    path.split_once('?')?.1.split('&').find_map(|entry| {
        let (name, value) = entry.split_once('=')?;
        (name == key).then(|| js_sys_decode(value))
    })
}
fn js_sys_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (
                (bytes[index + 1] as char).to_digit(16),
                (bytes[index + 2] as char).to_digit(16),
            )
        {
            decoded.push((high * 16 + low) as u8);
            index += 3;
            continue;
        }
        decoded.push(if bytes[index] == b'+' {
            b' '
        } else {
            bytes[index]
        });
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}
fn session_from_path(path: &str) -> String {
    query_value(path, "session_id")
        .or_else(|| query_value(path, "session"))
        .or_else(|| {
            path.strip_prefix("/sessions/")
                .map(|value| value.split('?').next().unwrap_or_default().into())
        })
        .unwrap_or_default()
}
fn encode(value: &str) -> String {
    crate::utils::deep_link::encode_query(value)
}
fn preference(key: &str, fallback: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .and_then(|window| window.local_storage().ok().flatten())
            .and_then(|storage| storage.get_item(key).ok().flatten())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| fallback.into())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = key;
        fallback.into()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn history_completion_cannot_replace_newer_or_locally_edited_messages() {
        let history = super::RequestGeneration::default();
        let pending = history.clone();
        let first = history.advance();
        assert!(!pending.accepts(first, "a", "b"));
        let refresh = history.advance();
        assert!(!pending.accepts(first, "a", "a"));
        assert!(pending.accepts(refresh, "a", "a"));
        history.advance(); // A local send, disconnect or unmount.
        assert!(!pending.accepts(refresh, "a", "a"));
    }

    #[test]
    fn stale_success_and_failure_do_not_change_the_current_view() {
        use glory::prelude::*;
        use serde_json::json;

        let app = App::new(glory::ssr::Renderer::new);
        let state = super::Conversation::new(app.scope(), "/sessions");
        let file = state.submission.advance();
        let old = state.history.advance();
        let messages = json!({"messages":[{"role":"assistant","text":"current"}]});
        state.clear_view();
        assert!(!state.submission.accepts(file, "", ""));
        state.apply_history(old, "", Ok(messages.clone()));
        assert!(state.messages.get().is_empty());

        let current = state.history.advance();
        super::set(state.history_busy, true);
        state.apply_history(old, "", Err("stale".into()));
        assert!(state.history_busy.get());
        assert!(state.error.get().is_empty());
        state.apply_history(current, "", Ok(messages));
        assert!(!state.history_busy.get());
        assert_eq!(state.messages.get()[0].content, "current");

        // An application error inside a successful RPC envelope must not
        // clear messages already on screen.
        let failed = state.history.advance();
        state.apply_history(failed, "", Ok(json!({"messages":[],"error":"unavailable"})));
        assert_eq!(state.messages.get()[0].content, "current");
        assert_eq!(state.error.get(), "unavailable");
    }

    #[test]
    fn session_catalog_sorts_newest_first_and_handles_unloaded_data() {
        let entries = super::session_catalog(&serde_json::json!({"entries":[
            {"session_id":"no-date"},
            {"session_id":"old","last_activity":"2025-01-01"},
            {"session_id":"new","last_activity":"2026-01-01","label":"Recent"}
        ]}));
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.session_id.as_str())
                .collect::<Vec<_>>(),
            ["new", "old", "no-date"]
        );
        assert_eq!(entries[0].display_label(), "Recent");
        assert!(super::session_catalog(&serde_json::Value::Null).is_empty());
    }

    #[test]
    fn session_deep_links_preserve_encoded_query_values() {
        assert_eq!(
            super::session_from_path("/sessions?session_id=a%2Fb"),
            "a/b"
        );
        assert_eq!(super::session_from_path("/sessions?session=older"), "older");
        assert_eq!(super::session_from_path("/sessions/a"), "a");
        assert_eq!(super::session_from_path("/sessions?session=%你"), "%你");
    }
}
