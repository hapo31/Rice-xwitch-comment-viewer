//! Injected transports drive the production session, handover and supervisor.
use super::chat_delivery::dispatch_chat_message;
use super::*;
use crate::app_events::{AppEventState, TwitchStatusEvent};
use futures_util::{Sink, Stream};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use time::OffsetDateTime;
use tokio_tungstenite::tungstenite::Error;

type Frame = Result<Message, Error>;
#[derive(Debug)]
pub(super) struct FakeSocket {
    frames: VecDeque<Frame>,
    pending_once: bool,
    schedule: VecDeque<tokio::time::Instant>,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    pong: Arc<Mutex<Vec<Message>>>,
}
impl FakeSocket {
    pub(super) fn new(frames: impl IntoIterator<Item = Message>) -> Self {
        Self {
            frames: frames.into_iter().map(Ok).collect(),
            pong: Arc::default(),
            pending_once: false,
            schedule: VecDeque::new(),
            sleep: None,
        }
    }
}
impl Stream for FakeSocket {
    type Item = Frame;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Frame>> {
        use std::future::Future;
        if self.pending_once {
            self.pending_once = false;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        if let Some(at) = self.schedule.front().copied() {
            let sleep = self
                .sleep
                .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(at)));
            if sleep.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            self.sleep = None;
            self.schedule.pop_front();
        }
        self.frames
            .pop_front()
            .map_or(Poll::Pending, |frame| Poll::Ready(Some(frame)))
    }
}
impl Sink<Message> for FakeSocket {
    type Error = Error;
    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }
    fn start_send(self: Pin<&mut Self>, message: Message) -> Result<(), Error> {
        self.pong.lock().unwrap().push(message);
        Ok(())
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }
}
#[derive(Default)]
struct Runtime {
    sockets: Mutex<VecDeque<anyhow::Result<FakeSocket>>>,
    urls: Mutex<Vec<String>>,
    subscriptions: Mutex<Vec<(String, String)>>,
    subscription_errors: Mutex<VecDeque<anyhow::Error>>,
    /// UI chat-event sink.
    chats: Mutex<Vec<ChatMessage>>,
    /// Speech enqueue sink.
    speech_messages: Mutex<Vec<ChatMessage>>,
    statuses: Mutex<Vec<TwitchStatus>>,
    active_connections: Mutex<Vec<TwitchActiveConnection>>,
    logs: Mutex<Vec<String>>,
    app_events: AppEventState,
    active_generation: Mutex<ActiveGeneration>,
}
struct ActiveGeneration(Option<u64>);
impl Default for ActiveGeneration {
    fn default() -> Self {
        Self(Some(7))
    }
}
impl EventSubRuntime for Runtime {
    type Socket = FakeSocket;
    async fn connect(&self, url: &str) -> anyhow::Result<FakeSocket> {
        self.urls.lock().unwrap().push(url.into());
        self.sockets
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected connect")
    }
    async fn subscribe(
        &self,
        params: &EventSubConnectionParams,
        session: &str,
    ) -> anyhow::Result<()> {
        self.subscriptions
            .lock()
            .unwrap()
            .push((params.broadcaster_user_id.clone(), session.into()));
        match self.subscription_errors.lock().unwrap().pop_front() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    fn status(&self, _: TwitchStatusDomain, status: TwitchStatus, _: Option<String>) {
        self.statuses.lock().unwrap().push(status);
    }
    fn chat_status(&self, status: TwitchStatus, message: Option<String>, generation: u64) {
        self.statuses.lock().unwrap().push(status.clone());
        self.app_events
            .record_test_twitch_status(TwitchStatusEvent {
                revision: 0,
                domain: TwitchStatusDomain::Chat,
                status,
                reason: None,
                connection_generation: Some(generation),
                active_connection: None,
                message,
                occurred_at_ms: 1,
            });
    }
    fn connected(&self, params: &EventSubConnectionParams, _: String) {
        self.statuses.lock().unwrap().push(TwitchStatus::Connected);
        self.active_connections
            .lock()
            .unwrap()
            .push(TwitchActiveConnection {
                generation: params.generation,
                broadcaster_user_id: params.broadcaster_user_id.clone(),
                broadcaster_login: params.broadcaster_login.clone(),
            });
    }
    fn log(&self, _: AppLogLevel, message: impl Into<String>) {
        self.logs.lock().unwrap().push(message.into());
    }
    fn chat(&self, message: ChatMessage) {
        let active_generation = self.active_generation.lock().unwrap();
        dispatch_chat_message(
            &message,
            active_generation.0,
            |message| self.chats.lock().unwrap().push(message.clone()),
            |message| self.speech_messages.lock().unwrap().push(message.clone()),
        );
    }
}
fn params() -> EventSubConnectionParams {
    EventSubConnectionParams {
        generation: 7,
        auth_generation: 0,
        broadcaster_user_id: "broadcaster".into(),
        broadcaster_login: "streamer".into(),
        client_id: "client".into(),
        user_id: "reader".into(),
    }
}
fn welcome(id: &str) -> Message {
    Message::Text(serde_json::json!({"metadata":{"message_type":"session_welcome","message_id":"welcome"},"payload":{"session":{"id":id,"keepalive_timeout_seconds":10}}}).to_string())
}
fn chat(id: &str) -> Message {
    chat_for_channel(id, "broadcaster")
}
fn chat_for_channel(id: &str, channel_id: &str) -> Message {
    let mut value: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/channel_chat_message.json")).unwrap();
    value["payload"]["event"]["message_id"] = id.into();
    value["payload"]["event"]["broadcaster_user_id"] = channel_id.into();
    Message::Text(value.to_string())
}
fn cache() -> MessageDedupe {
    MessageDedupe::new(DEDUPE_CACHE_LIMIT, DEDUPE_CACHE_TTL)
}

#[tokio::test]
async fn shared_delivery_boundary_sends_the_same_message_to_both_sinks_or_rejects_both() {
    let runtime = Runtime::default();
    let mut socket = FakeSocket::new([]);
    let mut seen = cache();

    // A current generation reaches both sinks with identical serialized content.
    process_eventsub_frame(
        &runtime,
        &mut socket,
        chat("current-generation"),
        &mut seen,
        OffsetDateTime::now_utc(),
        7,
    )
    .await
    .unwrap();
    {
        let ui = runtime.chats.lock().unwrap();
        let speech = runtime.speech_messages.lock().unwrap();
        assert_eq!(ui.len(), 1);
        assert_eq!(speech.len(), 1);
        assert_eq!(ui[0].connection_generation, Some(7));
        assert_eq!(
            serde_json::to_value(&ui[0]).unwrap(),
            serde_json::to_value(&speech[0]).unwrap()
        );
    }

    // EventSub duplicate delivery remains deduped before the shared boundary.
    process_eventsub_frame(
        &runtime,
        &mut socket,
        chat("current-generation"),
        &mut seen,
        OffsetDateTime::now_utc(),
        7,
    )
    .await
    .unwrap();

    // A same-channel replacement rejects delayed frames from the old session,
    // then delivers new-session frames to both sinks.
    runtime.active_generation.lock().unwrap().0 = Some(8);
    process_eventsub_frame(
        &runtime,
        &mut socket,
        chat("late-old-generation"),
        &mut seen,
        OffsetDateTime::now_utc(),
        7,
    )
    .await
    .unwrap();
    process_eventsub_frame(
        &runtime,
        &mut socket,
        chat("new-generation"),
        &mut seen,
        OffsetDateTime::now_utc(),
        8,
    )
    .await
    .unwrap();

    // A connection to another channel has its own generation and reaches both
    // sinks with the same model.
    runtime.active_generation.lock().unwrap().0 = Some(9);
    process_eventsub_frame(
        &runtime,
        &mut socket,
        chat_for_channel("other-channel", "other-broadcaster"),
        &mut seen,
        OffsetDateTime::now_utc(),
        9,
    )
    .await
    .unwrap();

    // A stopped connection has no active generation and rejects both sinks.
    runtime.active_generation.lock().unwrap().0 = None;
    process_eventsub_frame(
        &runtime,
        &mut socket,
        chat("after-stop"),
        &mut seen,
        OffsetDateTime::now_utc(),
        8,
    )
    .await
    .unwrap();

    let ui = runtime.chats.lock().unwrap();
    let speech = runtime.speech_messages.lock().unwrap();
    assert_eq!(ui.len(), 3);
    assert_eq!(speech.len(), 3);
    let ui_messages: Vec<_> = ui.iter().map(|message| message.id.as_str()).collect();
    let speech_messages: Vec<_> = speech.iter().map(|message| message.id.as_str()).collect();
    assert_eq!(
        ui_messages,
        ["current-generation", "new-generation", "other-channel"]
    );
    assert_eq!(speech_messages, ui_messages);
    assert_eq!(ui[1].connection_generation, Some(8));
    assert_eq!(ui[2].channel_id, "other-broadcaster");
    assert_eq!(ui[2].connection_generation, Some(9));
    assert!(ui.iter().zip(speech.iter()).all(|(ui, speech)| {
        serde_json::to_value(ui).unwrap() == serde_json::to_value(speech).unwrap()
    }));
}

#[tokio::test(start_paused = true)]
async fn production_handover_preserves_ready_old_frames_and_dedupes_new_socket() {
    let runtime = Runtime::default();
    runtime
        .sockets
        .lock()
        .unwrap()
        .push_back(Ok(FakeSocket::new([
            welcome("new"),
            chat("same"),
            chat("new"),
        ])));
    let mut old = FakeSocket::new([chat("same"), chat("old-second")]);
    old.pending_once = true; // Force the new welcome branch to win once.
    let mut seen = cache();
    // Both sockets are ready in the actual select!, not an old-first simulator.
    let (mut next, session) =
        handover_eventsub_session(&runtime, &mut old, "wss://handover".into(), &mut seen, 7)
            .await
            .unwrap();
    assert_eq!(session.id, "new");
    assert_eq!(runtime.chats.lock().unwrap().len(), 2);
    for _ in 0..2 {
        let frame = next.next().await.unwrap().unwrap();
        process_eventsub_frame(
            &runtime,
            &mut next,
            frame,
            &mut seen,
            OffsetDateTime::now_utc(),
            7,
        )
        .await
        .unwrap();
    }
    let ids: Vec<_> = runtime
        .chats
        .lock()
        .unwrap()
        .iter()
        .map(|chat| chat.id.clone())
        .collect();
    assert_eq!(ids, ["same", "old-second", "new"]);
    assert!(runtime.subscriptions.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn production_handover_failure_keeps_old_socket_until_deadline() {
    for connection in [
        Err(anyhow::anyhow!("handshake failed")),
        Ok(FakeSocket::new([Message::Close(None)])),
        Ok(FakeSocket::new([])),
    ] {
        let runtime = Runtime::default();
        runtime.sockets.lock().unwrap().push_back(connection);
        let mut old = FakeSocket::new([chat("during-failure")]);
        let start = tokio::time::Instant::now();
        let result =
            handover_eventsub_session(&runtime, &mut old, "wss://handover".into(), &mut cache(), 7)
                .await;
        assert!(result.unwrap_err().to_string().contains("通常再接続"));
        assert_eq!(start.elapsed(), EVENTSUB_RECONNECT_HANDOVER_TIMEOUT);
        assert_eq!(runtime.chats.lock().unwrap().len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn production_session_subscribes_with_welcome_id_and_times_out() {
    let runtime = Runtime::default();
    runtime
        .sockets
        .lock()
        .unwrap()
        .push_back(Ok(FakeSocket::new([welcome("session-id"), chat("one")])));
    let start = tokio::time::Instant::now();
    let result = run_eventsub_session(
        &runtime,
        &params(),
        "wss://initial",
        &mut EventSubReconnectBackoff::default(),
        &mut cache(),
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("keepalive"));
    assert_eq!(start.elapsed(), Duration::from_secs(15));
    assert_eq!(
        *runtime.subscriptions.lock().unwrap(),
        [("broadcaster".into(), "session-id".into())]
    );
}

#[tokio::test(start_paused = true)]
async fn production_supervisor_retries_transient_error_but_stops_on_terminal_error() {
    let runtime = Runtime::default();
    runtime.sockets.lock().unwrap().extend([
        Ok(FakeSocket::new([welcome("first")])),
        Ok(FakeSocket::new([welcome("second")])),
    ]);
    runtime.subscription_errors.lock().unwrap().extend([
        anyhow::anyhow!("temporary HTTP 503"),
        anyhow::Error::new(EventSubTerminalError::Permanent {
            message: "HTTP 400".into(),
        }),
    ]);
    let start = tokio::time::Instant::now();
    run_eventsub_connection_with(&runtime, &params()).await;
    assert_eq!(start.elapsed(), Duration::from_secs(2));
    assert_eq!(runtime.urls.lock().unwrap().len(), 2);
    assert!(runtime
        .statuses
        .lock()
        .unwrap()
        .iter()
        .any(|status| matches!(status, TwitchStatus::Reconnecting)));
    assert!(runtime
        .logs
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .contains("HTTP 400"));
}

#[tokio::test(start_paused = true)]
async fn obsolete_auth_session_disconnects_only_its_current_chat_generation() {
    for current_generation in [7, 8] {
        let runtime = Runtime::default();
        runtime
            .app_events
            .record_test_twitch_status(TwitchStatusEvent {
                revision: 0,
                domain: TwitchStatusDomain::Chat,
                status: if current_generation == 7 {
                    TwitchStatus::Connecting
                } else {
                    TwitchStatus::Connected
                },
                reason: None,
                connection_generation: Some(current_generation),
                active_connection: (current_generation == 8).then(|| TwitchActiveConnection {
                    generation: current_generation,
                    broadcaster_user_id: "current-broadcaster".into(),
                    broadcaster_login: "current-channel".into(),
                }),
                message: Some("existing chat snapshot".into()),
                occurred_at_ms: 1,
            });
        runtime
            .sockets
            .lock()
            .unwrap()
            .push_back(Ok(FakeSocket::new([welcome("old-session")])));
        runtime
            .subscription_errors
            .lock()
            .unwrap()
            .push_back(anyhow::Error::new(
                EventSubTerminalError::ObsoleteConnection,
            ));

        run_eventsub_connection_with(&runtime, &params()).await;

        let chat_status = runtime
            .app_events
            .snapshot()
            .twitch_statuses
            .into_iter()
            .find(|status| status.domain == TwitchStatusDomain::Chat)
            .expect("production app event state records the current chat snapshot");
        assert_eq!(chat_status.connection_generation, Some(current_generation));
        assert!(matches!(
            (current_generation, chat_status.status),
            (7, TwitchStatus::Disconnected) | (8, TwitchStatus::Connected)
        ));
        assert_eq!(
            chat_status.message.as_deref(),
            if current_generation == 7 {
                Some("Twitch 認証が切り替わったため、旧 EventSub 接続を終了しました。")
            } else {
                Some("existing chat snapshot")
            }
        );
        assert_eq!(
            chat_status
                .active_connection
                .as_ref()
                .map(|connection| connection.generation),
            (current_generation == 8).then_some(8)
        );
        assert_eq!(runtime.urls.lock().unwrap().len(), 1);
        assert_eq!(runtime.subscriptions.lock().unwrap().len(), 1);
        assert!(!runtime
            .statuses
            .lock()
            .unwrap()
            .iter()
            .any(|status| matches!(status, TwitchStatus::AuthRequired)));
    }
}

#[tokio::test(start_paused = true)]
async fn production_session_reuses_dedupe_after_normal_reconnect() {
    let runtime = Runtime::default();
    runtime.sockets.lock().unwrap().extend([
        Ok(FakeSocket::new([welcome("first"), chat("same")])),
        Ok(FakeSocket::new([
            welcome("second"),
            chat("same"),
            chat("second"),
        ])),
    ]);
    let mut seen = cache();
    for _ in 0..2 {
        assert!(run_eventsub_session(
            &runtime,
            &params(),
            "wss://initial",
            &mut EventSubReconnectBackoff::default(),
            &mut seen
        )
        .await
        .is_err());
    }
    assert_eq!(runtime.chats.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn handover_revocation_propagates_to_terminal_supervisor_without_retry() {
    for reason in ["authorization_revoked", "user_removed"] {
        let runtime = Runtime::default();
        let reconnect = Message::Text(
            serde_json::json!({
                "metadata": { "message_type": "session_reconnect", "message_id": "reconnect" },
                "payload": { "session": { "id": "old", "reconnect_url": "wss://handover" } }
            })
            .to_string(),
        );
        let revoked = Message::Text(
            serde_json::json!({
                "metadata": { "message_type": "revocation", "message_id": "revoked" },
                "payload": { "subscription": { "type": "channel.chat.message", "status": reason } }
            })
            .to_string(),
        );
        runtime.sockets.lock().unwrap().extend([
            Ok(FakeSocket::new([welcome("old"), reconnect])),
            Ok(FakeSocket::new([revoked])),
        ]);
        let start = tokio::time::Instant::now();
        run_eventsub_connection_with(&runtime, &params()).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(runtime.urls.lock().unwrap().len(), 2);
        assert_eq!(runtime.subscriptions.lock().unwrap().len(), 1);
        let statuses = runtime.statuses.lock().unwrap();
        assert!(matches!(
            statuses.last(),
            Some(TwitchStatus::Error | TwitchStatus::AuthRequired)
        ));
        assert!(runtime
            .logs
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains(reason));
    }
}

#[tokio::test(start_paused = true)]
async fn production_connection_handle_aborts_pending_session() {
    let runtime = Arc::new(Runtime::default());
    runtime
        .sockets
        .lock()
        .unwrap()
        .push_back(Ok(FakeSocket::new([])));
    let task_runtime = runtime.clone();
    let task = tokio::spawn(async move {
        run_eventsub_connection_with(task_runtime.as_ref(), &params()).await
    });
    let handle = TwitchConnectionHandle::new(1, task);
    let abort = handle.task.abort_handle();
    tokio::task::yield_now().await;
    handle.abort();
    drop(handle);
    tokio::task::yield_now().await;
    assert!(abort.is_finished());
    assert!(runtime.subscriptions.lock().unwrap().is_empty());
}

#[derive(Default)]
struct MemoryCredentials(Mutex<Option<String>>);
impl AuthCredentialStore for MemoryCredentials {
    fn load(&self) -> AuthLoadResult {
        unreachable!("not used by rotation")
    }
    fn save(&self, auth: &TwitchAuthState) -> anyhow::Result<Option<String>> {
        *self.0.lock().unwrap() = Some(serde_json::to_string(&auth.stored_auth().unwrap())?);
        Ok(None)
    }
    fn clear(&self) -> anyhow::Result<()> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}
struct Http {
    calls: Mutex<Vec<String>>,
}
impl OAuthTransport for Http {
    async fn refresh(&self, client: &str, refresh: &str) -> anyhow::Result<TokenResponse> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("refresh:{client}:{refresh}"));
        Ok(TokenResponse {
            access_token: "new-access".into(),
            refresh_token: "new-refresh".into(),
            scope: vec![CHAT_READ_SCOPE.into()],
            expires_in: 3600,
        })
    }
    async fn validate(&self, access: &str) -> anyhow::Result<ValidateResponse> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("validate:{access}"));
        Ok(ValidateResponse {
            client_id: "client".into(),
            login: "viewer".into(),
            user_id: "reader".into(),
            scopes: vec![CHAT_READ_SCOPE.into()],
            expires_in: 3600,
        })
    }
}
fn auth() -> TwitchAuthState {
    TwitchAuthState {
        generation: 1,
        credential_revision: 0,
        pending: None,
        token: Some(TwitchToken {
            access_token: "old-access".into(),
            refresh_token: "old-refresh".into(),
            scopes: vec![CHAT_READ_SCOPE.into()],
            expires_in: 3600,
        }),
        profile: Some(TwitchUserProfile {
            client_id: "client".into(),
            login: "viewer".into(),
            user_id: "reader".into(),
            scopes: vec![CHAT_READ_SCOPE.into()],
            expires_in: 3600,
        }),
    }
}
#[tokio::test]
async fn production_refresh_validates_and_saves_rotation_before_retrying_subscription() {
    let auth = Arc::new(Mutex::new(auth()));
    let backend = Arc::new(MemoryCredentials::default());
    let store = TwitchAuthStore::with_backend(backend.clone());
    let http = Http {
        calls: Mutex::default(),
    };
    let credentials = auth.lock().unwrap().eventsub_credentials().unwrap();
    let attempts = Mutex::new(Vec::new());
    retry_eventsub_subscription(
        credentials.access_token.clone(),
        |access| {
            attempts.lock().unwrap().push(access.clone());
            let saved = backend.0.lock().unwrap().clone();
            async move {
                if access == "old-access" {
                    return Err(SubscriptionRequestError::Unauthorized);
                }
                let stored: StoredTwitchAuth =
                    serde_json::from_str(&saved.expect("save before retry")).unwrap();
                assert_eq!(stored.refresh_token, "new-refresh");
                Ok(())
            }
        },
        || async {
            let (token, profile) = refresh_and_validate(&http, &credentials).await?;
            let (access, changed, warning) =
                persist_credential_rotation(auth.clone(), &store, &credentials, token, profile)
                    .await?;
            assert!(changed);
            assert!(warning.is_none());
            Ok(access)
        },
    )
    .await
    .unwrap();
    assert_eq!(*attempts.lock().unwrap(), ["old-access", "new-access"]);
    assert_eq!(
        *http.calls.lock().unwrap(),
        ["refresh:client:old-refresh", "validate:new-access"]
    );
}
#[tokio::test]
async fn production_validate_result_and_rotation_after_logout_cannot_restore_auth() {
    let auth = Arc::new(Mutex::new(auth()));
    let credentials = auth.lock().unwrap().eventsub_credentials().unwrap();
    let generation = auth.lock().unwrap().generation;
    let http = Http {
        calls: Mutex::default(),
    };
    let (token, profile) = refresh_and_validate(&http, &credentials).await.unwrap();
    let backend = Arc::new(MemoryCredentials::default());
    let store = TwitchAuthStore::with_backend(backend.clone());
    clear_twitch_auth_state_with_store(auth.clone(), &store)
        .await
        .unwrap();
    assert!(
        apply_validated_profile(&mut auth.lock().unwrap(), generation, profile.clone()).is_err()
    );
    assert!(
        persist_credential_rotation(auth.clone(), &store, &credentials, token, profile)
            .await
            .is_err()
    );
    assert!(auth.lock().unwrap().token.is_none());
    assert!(backend.0.lock().unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn notifications_and_keepalive_reset_deadline_but_ping_does_not() {
    let runtime = Runtime::default();
    let keepalive = Message::Text(serde_json::json!({"metadata":{"message_type":"session_keepalive","message_id":"keepalive"},"payload":{}}).to_string());
    let mut socket = FakeSocket::new([
        welcome("session"),
        chat("at-eight"),
        keepalive,
        Message::Ping(vec![1]),
    ]);
    let pong = socket.pong.clone();
    let start = tokio::time::Instant::now();
    socket.schedule = [0, 8, 20, 28]
        .map(|seconds| start + Duration::from_secs(seconds))
        .into();
    runtime.sockets.lock().unwrap().push_back(Ok(socket));
    let result = run_eventsub_session(
        &runtime,
        &params(),
        "wss://initial",
        &mut EventSubReconnectBackoff::default(),
        &mut cache(),
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("keepalive"));
    assert_eq!(start.elapsed(), Duration::from_secs(35));
    assert_eq!(*pong.lock().unwrap(), [Message::Pong(vec![1])]);
}

#[tokio::test(start_paused = true)]
async fn failed_handover_reaches_production_supervisor_backoff_and_resubscription() {
    let runtime = Runtime::default();
    let reconnect = Message::Text(serde_json::json!({"metadata":{"message_type":"session_reconnect","message_id":"reconnect"},"payload":{"session":{"id":"old","reconnect_url":"wss://handover"}}}).to_string());
    runtime.sockets.lock().unwrap().extend([
        Ok(FakeSocket::new([welcome("old"), reconnect, chat("during-handover")])),
        Err(anyhow::anyhow!("handshake failed")),
        Ok(FakeSocket::new([welcome("retry"), Message::Text(serde_json::json!({"metadata":{"message_type":"revocation","message_id":"revoke"},"payload":{"subscription":{"type":"channel.chat.message","status":"user_removed"}}}).to_string())])),
    ]);
    let start = tokio::time::Instant::now();
    run_eventsub_connection_with(&runtime, &params()).await;
    assert_eq!(start.elapsed(), Duration::from_secs(27));
    assert_eq!(runtime.chats.lock().unwrap().len(), 1);
    assert_eq!(runtime.subscriptions.lock().unwrap().len(), 2);
    assert_eq!(runtime.urls.lock().unwrap()[1], "wss://handover");
    assert!(runtime
        .logs
        .lock()
        .unwrap()
        .iter()
        .any(|log| log.contains("25 秒維持")));
}
