//! Harness bridge: SDK connections on background threads, events fanned into
//! GPUI through a channel the workspace polls.
//!
//! The harness API attaches one session per connection (the bridge translates
//! to the daemon's subscribe protocol), so this bridge gives every panel its
//! own connection thread: attach, fetch history, stream events, and serve
//! that panel's commands. Session creation also uses a fresh connection each
//! time, because a connection re-serves its already-attached session.

pub mod swarm_graph;
pub mod swarm_history;

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use jcode_sdk::{ApiEvent, ConnectOptions, JcodeClient, LaunchOptions, SessionInfo};

#[path = "harness_spawn.rs"]
mod spawn_profile;

pub mod swarm_traffic;

#[path = "remote.rs"]
mod remote;

#[cfg(unix)]
#[path = "harness_transport.rs"]
mod transport;

// Shared OpenSSH control sockets are Unix-only. Other platforms retain the
// SDK's existing isolated transport behavior and security defaults.
#[cfg(not(unix))]
mod transport {
    #[derive(Clone, Default)]
    pub(super) struct RemoteTransports;

    impl RemoteTransports {
        pub(super) fn connect(&self, host: &str) -> jcode_sdk::Result<jcode_sdk::JcodeClient> {
            self.connect_with_progress(host, &mut |_| {})
        }

        pub(super) fn connect_with_progress(
            &self,
            host: &str,
            progress: &mut dyn FnMut(&str),
        ) -> jcode_sdk::Result<jcode_sdk::JcodeClient> {
            if host == crate::managed_cloud::HOST {
                return crate::managed_cloud::connect(
                    progress,
                    format!("jcode-desktop-remote/{}", crate::client_version()),
                    crate::managed_cloud::request_connect,
                    jcode_sdk::JcodeClient::connect_ssh,
                )
                .map_err(|message| {
                    jcode_sdk::Error::new(jcode_sdk::ErrorKind::ConnectFailed, message)
                });
            }
            jcode_sdk::JcodeClient::connect_ssh(jcode_sdk::SshConnectOptions {
                // Temporarily disabled until inline tool responses have broader testing.
                supports_user_response: false,
                client_name: format!("jcode-desktop-remote/{}", crate::client_version()),
                connect_timeout: std::time::Duration::from_secs(20),
                request_timeout: Some(std::time::Duration::from_secs(30)),
                ..jcode_sdk::SshConnectOptions::new(host)
            })
        }
    }
}

#[path = "harness_disconnect.rs"]
mod disconnect;
#[path = "harness_history.rs"]
mod history;
#[path = "harness_recovery.rs"]
mod recovery;

/// Decode the host carried by a persisted remote panel ID.
pub fn remote_host(session_id: &str) -> Option<String> {
    remote::SessionAddress::parse(session_id).ok()?.host
}

const SIDEBAR_METADATA_WINDOW: usize = 64 * 1024;

/// Updates flowing from the harness threads into the UI.
#[derive(Debug)]
pub enum Update {
    /// Connection lifecycle status line, shown until connected.
    Status(String),
    /// The local startup draft is still pending, not terminally failed.
    StartupRetry(String),
    /// Remote status persists independently of local runtime startup.
    RemoteStatus {
        host: String,
        message: String,
        request_id: Option<String>,
        failed: bool,
    },
    /// The runtime is up and reachable.
    Connected,
    /// An older TUI supplied only the ID. Preserve its resolved endpoint in
    /// this window's reload snapshot, even if that TUI later exits.
    SessionSocket(PathBuf),
    /// The initial session list, fetched in the background.
    Sessions {
        sessions: Vec<SessionInfo>,
    },
    /// A session was created (in reply to `Command::CreateSession`).
    SessionCreated {
        session: SessionInfo,
        /// Correlates the startup draft without consuming another creation.
        request_id: Option<String>,
    },
    /// A session was forked from an existing panel.
    SessionForked {
        session: SessionInfo,
    },
    /// History fetched for a session after attach.
    History {
        session_id: String,
        messages: Vec<jcode_sdk::HistoryMessage>,
        images: Vec<jcode_sdk::RenderedImage>,
    },
    /// A streaming event for one session. The worker supplies the session id
    /// because some important events (notably errors) do not include one.
    Event {
        session_id: String,
        event: ApiEvent,
    },
    /// Sending a message failed before the harness accepted it.
    SendFailed {
        session_id: String,
        client_id: Option<String>,
        reason: String,
    },
    /// Ordinary prompts still await MessageAccepted. A steer is acknowledged
    /// by its synchronous reply, possibly before an earlier ordinary send.
    MessageSubmitted {
        session_id: String,
        steering_id: Option<String>,
    },
    CommandFailed {
        session_id: String,
        reason: String,
    },
    /// A reasoning effort request finished. `error` is the provider's refusal.
    EffortSettled {
        session_id: String,
        effort: String,
        error: Option<String>,
    },
    /// Reply to `Command::TodoState`. `None` when the runtime cannot serve
    /// todo state (an older bridge) or the read failed.
    TodoState {
        session_id: String,
        state: Option<jcode_sdk::todo::TodoSnapshot>,
    },
    /// Reply to `Command::RefreshModels`. `ok` is false when the daemon's
    /// `RefreshModelList` runtime command (or the follow-up runtime-info read)
    /// failed; `message` then carries the first error. The refreshed
    /// `RuntimeInfo` event is always sent before this update.
    ModelsRefreshed {
        session_id: String,
        ok: bool,
        model_count: usize,
        message: Option<String>,
    },
    /// A per-session connection died.
    SessionLost {
        session_id: String,
        reason: String,
    },
    /// The runtime reported `unknown_session` for this session (it no longer
    /// exists in memory or on disk). The worker stopped reconnecting so the UI
    /// can seamlessly heal by starting a fresh replacement session.
    SessionMissing {
        session_id: String,
        reason: String,
    },
    /// A per-session connection was established again.
    SessionConnected {
        session_id: String,
    },
    /// A session was bookmarked or unbookmarked. A label also names it.
    SessionSaved {
        session_id: String,
        saved: bool,
        label: Option<String>,
    },
    /// The daemon rejected a bookmark change for a live session.
    SessionSaveFailed {
        session_id: String,
        saved: bool,
        error: String,
    },
    /// The control connection died; the bridge will retry.
    Disconnected {
        reason: String,
    },
}

/// Commands flowing from the UI into the bridge.
pub enum Command {
    /// Final UI handle dropped. Stop workers, including their SSH transports.
    Shutdown,
    RefreshSessions,
    RefreshRuntime {
        session_id: String,
    },
    /// Really reload the daemon's model list: on the session worker, run the
    /// `RefreshModelList` runtime command (reloads `config.toml` and pulls
    /// compatible `/models` catalogs), then re-read runtime info so the UI
    /// receives a fresh `RuntimeInfo` event before `Update::ModelsRefreshed`.
    RefreshModels {
        session_id: String,
    },
    /// Credentials for `provider` changed. Tell the daemon on this session's
    /// own connection: the post-login model switch is session-local, so a
    /// notification from any other connection never moves this session.
    AuthChanged {
        session_id: String,
        provider: String,
    },
    CreateSession {
        working_dir: Option<String>,
        request_id: Option<String>,
    },
    /// Create a native session on an SSH host. Paths are sent in SDK JSON,
    /// never interpolated into an SSH command or interpreted locally.
    CreateRemoteSession {
        host: String,
        working_dir: Option<String>,
        request_id: Option<String>,
    },
    /// Open a dedicated connection for this session (attach + stream).
    Watch {
        session_id: String,
    },
    /// Drop a session's dedicated connection.
    Unwatch {
        session_id: String,
    },
    Send {
        session_id: String,
        /// Correlates an optimistic transcript row, including busy retries.
        client_id: Option<String>,
        content: String,
        images: Vec<(String, String)>,
    },
    Cancel {
        session_id: String,
    },
    /// Move the running tool call to the background (the TUI's Alt+B).
    BackgroundTool {
        session_id: String,
    },
    Fork {
        session_id: String,
    },
    ForkWithPrompt {
        session_id: String,
        prompt: String,
    },
    Transfer {
        session_id: String,
    },
    /// Read the session's todo state for the auto-poke/quality-gate policy.
    /// Answered with `Update::TodoState`.
    TodoState {
        session_id: String,
    },
    /// Apply the persistent effects of a follow-up decision.
    AckTodoFollowUp {
        session_id: String,
        effects: jcode_sdk::todo::TodoEffects,
    },
    SetModel {
        session_id: String,
        model: String,
    },
    RuntimeCommand {
        session_id: String,
        command: jcode_sdk::api::RuntimeCommand,
        args: Vec<String>,
    },
    SessionOperation {
        session_id: String,
        operation: SessionOperation,
    },
    /// Pin (bookmark) or unpin a session from the sidebar, open or not. Open
    /// sessions reuse their worker; history rows use a short-lived connection
    /// so pinning never leaves a closed session attached.
    SetSessionSaved {
        session_id: String,
        saved: bool,
    },
    /// Permanently delete sessions across daemon archive state, local disk
    /// artifacts, SQLite metadata index, leases, and presence markers.
    /// When `project_key` is set, also discovers any daemon- or disk-resident
    /// sessions belonging to that project before archiving and scrubbing.
    DeleteSessions {
        session_ids: Vec<String>,
        project_key: Option<String>,
    },
    /// Retain a fork child connection and queue its first prompt after adoption.
    ForkedInternal {
        session: SessionInfo,
        client: JcodeClient,
        prompt: String,
    },
    /// Internal handoff from the asynchronous creator back to the bridge loop.
    CreatedInternal {
        session: SessionInfo,
        client: JcodeClient,
        request_id: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub enum SessionOperation {
    Clear,
    Compact,
    SetEffort(String),
    Rename(Option<String>),
    /// Bookmark (`true`) or unbookmark. A label also becomes the title.
    SetSaved(bool, Option<String>),
    Rewind(usize),
    RewindUndo,
    /// The user acted on an agent applet instance.
    AppletAction {
        instance: String,
        action: jcode_applet_types::Action,
        state: serde_json::Value,
        source_key: Option<String>,
    },
    /// The user closed an agent applet instance.
    CloseApplet(String),
}

enum SessionCommand {
    RefreshRuntime,
    RefreshModels,
    TodoState,
    AckTodoFollowUp(jcode_sdk::todo::TodoEffects),
    AuthChanged(String),
    Send {
        client_id: Option<String>,
        content: String,
        images: Vec<(String, String)>,
    },
    Cancel,
    BackgroundTool,
    Fork,
    ForkWithPrompt {
        prompt: String,
        internal: Sender<Command>,
    },
    Transfer,
    SetModel(String),
    RuntimeCommand(jcode_sdk::api::RuntimeCommand, Vec<String>),
    Operation(SessionOperation),
    Stop,
}

#[derive(Clone)]
pub struct Bridge {
    _lifetime: std::sync::Arc<BridgeLifetime>,
    commands: Sender<Command>,
    updates: UpdateReceiver,
}

struct BridgeLifetime(Sender<Command>);

impl Drop for BridgeLifetime {
    fn drop(&mut self) {
        // The coordinator retains an internal command sender for creation
        // handoffs, so channel disconnection alone cannot end its receive loop.
        let _ = self.0.send(Command::Shutdown);
    }
}

impl Bridge {
    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    /// Drain every pending update without blocking (test helpers only).
    #[cfg(any(test, feature = "test-support"))]
    pub fn drain(&self) -> Vec<Update> {
        self.drain_up_to(usize::MAX)
    }

    /// Leave excess updates queued so a busy producer cannot monopolize the UI.
    pub fn drain_up_to(&self, limit: usize) -> Vec<Update> {
        self.extend_batch(Vec::new(), limit)
    }

    /// Append up to `limit` more updates to `batch`, collapsing runtime info.
    ///
    /// Each snapshot replaces the previous one for its session. The producer
    /// already coalesces queued snapshots, and this also folds an update the
    /// caller received earlier into the newer snapshots drained here.
    /// Superseded copies do not count toward `limit`.
    pub fn extend_batch(&self, batch: Vec<Update>, limit: usize) -> Vec<Update> {
        const MAX_SCAN: usize = 8192;
        let mut slots: Vec<Option<Update>> = Vec::with_capacity(batch.len());
        let mut runtime_slot: HashMap<String, usize> = HashMap::new();
        let mut live = 0usize;
        let mut push = |slots: &mut Vec<Option<Update>>, live: &mut usize, update: Update| {
            if let Some(session) = runtime_info_session(&update) {
                if let Some(previous) = runtime_slot.insert(session.to_owned(), slots.len()) {
                    slots[previous] = None;
                    *live -= 1;
                }
            }
            slots.push(Some(update));
            *live += 1;
        };
        for update in batch {
            push(&mut slots, &mut live, update);
        }
        let target = live.saturating_add(limit);
        let mut scanned = 0;
        while live < target && scanned < MAX_SCAN {
            let Ok(update) = self.updates.try_recv() else {
                break;
            };
            scanned += 1;
            push(&mut slots, &mut live, update);
        }
        slots.into_iter().flatten().collect()
    }

    pub async fn recv(&self) -> Option<Update> {
        self.updates.recv().await.ok()
    }
}

/// The panel session whose identity snapshot this update replaces wholesale.
fn runtime_info_session(update: &Update) -> Option<&str> {
    match update {
        Update::Event {
            session_id,
            event: ApiEvent::RuntimeInfo { .. },
        } => Some(session_id),
        _ => None,
    }
}

/// Ordinary updates are lossless FIFO. Identity snapshots are replaceable, so
/// retain only the newest pending catalog per session, before the UI drains.
/// Adjacent streaming deltas for the same session coalesce in place (see
/// `merge_into_tail_delta`); everything else keeps its own queue slot.
fn merge_into_tail_delta(tail: &mut Update, update: &Update) -> bool {
    let (
        Update::Event {
            session_id: tail_session,
            event: tail_event,
        },
        Update::Event {
            session_id: session,
            event,
        },
    ) = (tail, update)
    else {
        return false;
    };
    if tail_session != session {
        return false;
    }
    match (&mut *tail_event, event) {
        (
            ApiEvent::TextDelta {
                session_id: tail_sid,
                text: tail_text,
                message_id: tail_message,
            },
            ApiEvent::TextDelta {
                session_id: inc_sid,
                text: inc_text,
                message_id: inc_message,
            },
        ) if tail_sid == inc_sid && tail_message == inc_message => {
            tail_text.push_str(inc_text);
            true
        }
        (
            ApiEvent::ReasoningDelta {
                session_id: tail_sid,
                text: tail_text,
            },
            ApiEvent::ReasoningDelta {
                session_id: inc_sid,
                text: inc_text,
            },
        ) if tail_sid == inc_sid => {
            tail_text.push_str(inc_text);
            true
        }
        _ => false,
    }
}

#[derive(Default)]
struct UpdateQueue {
    pending: std::collections::BTreeMap<u64, Update>,
    runtime: HashMap<String, u64>,
    sequence: u64,
    receivers: usize,
}

#[derive(Clone)]
struct UpdateSender {
    queue: std::sync::Arc<std::sync::Mutex<UpdateQueue>>,
    wake: async_channel::Sender<()>,
}

struct UpdateReceiver {
    queue: std::sync::Arc<std::sync::Mutex<UpdateQueue>>,
    wake: async_channel::Receiver<()>,
    notify: async_channel::WeakSender<()>,
}

fn update_channel() -> (UpdateSender, UpdateReceiver) {
    let queue = std::sync::Arc::new(std::sync::Mutex::new(UpdateQueue {
        receivers: 1,
        ..UpdateQueue::default()
    }));
    // Only the wakeup is bounded. Blocking a worker on UI consumption would
    // strand Cancel/Stop and move the backlog into the SDK event subscriber.
    let (wake_tx, wake_rx) = async_channel::bounded(1);
    let notify = wake_tx.downgrade();
    (
        UpdateSender {
            queue: queue.clone(),
            wake: wake_tx,
        },
        UpdateReceiver {
            queue,
            wake: wake_rx,
            notify,
        },
    )
}

impl UpdateSender {
    fn send(&self, update: Update) -> Result<(), async_channel::SendError<Update>> {
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        if self.wake.is_closed() {
            return Err(async_channel::SendError(update));
        }
        // Coalesce into the queue tail only when it is the same kind of
        // delta for the same session: a streaming burst then occupies one
        // slot instead of hundreds, while any intervening event (tool,
        // usage, lifecycle) still breaks the run and is never merged over.
        if let Some((_, tail)) = queue.pending.iter_mut().next_back()
            && merge_into_tail_delta(tail, &update)
        {
            drop(queue);
            let _ = self.wake.try_send(());
            return Ok(());
        }
        let sequence = queue.sequence;
        queue.sequence = sequence.checked_add(1).expect("update sequence exhausted");
        if let Some(session) = runtime_info_session(&update) {
            if let Some(previous) = queue.runtime.insert(session.to_owned(), sequence) {
                queue.pending.remove(&previous);
            }
        }
        // Replacements take their new chronological position, not the old
        // snapshot's position ahead of intervening deltas and lifecycle events.
        queue.pending.insert(sequence, update);
        drop(queue);
        let _ = self.wake.try_send(());
        Ok(())
    }

    #[cfg(test)]
    fn try_send(&self, update: Update) -> Result<(), async_channel::SendError<Update>> {
        self.send(update)
    }
}

impl UpdateReceiver {
    fn try_recv(&self) -> Result<Update, async_channel::TryRecvError> {
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((sequence, update)) = queue.pending.pop_first() {
            if let Some(session) = runtime_info_session(&update) {
                if queue.runtime.get(session) == Some(&sequence) {
                    queue.runtime.remove(session);
                }
            }
            let more = !queue.pending.is_empty();
            drop(queue);
            if more && let Some(notify) = self.notify.upgrade() {
                // A capacity-one signal may wake only one of several waiting
                // receivers. Hand the wakeup on while updates remain queued.
                let _ = notify.try_send(());
            }
            return Ok(update);
        }
        if self.wake.is_closed() {
            Err(async_channel::TryRecvError::Closed)
        } else {
            Err(async_channel::TryRecvError::Empty)
        }
    }

    async fn recv(&self) -> Result<Update, async_channel::RecvError> {
        loop {
            match self.try_recv() {
                Ok(update) => return Ok(update),
                Err(async_channel::TryRecvError::Closed) => return Err(async_channel::RecvError),
                Err(async_channel::TryRecvError::Empty) => {}
            }
            // Recheck the queue after closure too: the final sender can enqueue
            // between the empty check and this wait, then drop its wake handle.
            let _ = self.wake.recv().await;
        }
    }

    #[cfg(test)]
    fn recv_blocking(&self) -> Result<Update, async_channel::RecvError> {
        loop {
            match self.try_recv() {
                Ok(update) => return Ok(update),
                Err(async_channel::TryRecvError::Closed) => return Err(async_channel::RecvError),
                Err(async_channel::TryRecvError::Empty) => {}
            }
            let _ = self.wake.recv_blocking();
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.queue.lock().unwrap().pending.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Clone for UpdateReceiver {
    fn clone(&self) -> Self {
        self.queue
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .receivers += 1;
        Self {
            queue: self.queue.clone(),
            wake: self.wake.clone(),
            notify: self.notify.clone(),
        }
    }
}

impl Drop for UpdateReceiver {
    fn drop(&mut self) {
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        queue.receivers -= 1;
        if queue.receivers == 0 {
            // Release histories/catalogs even if a worker keeps its sender
            // during a slow network request after the last UI receiver drops.
            self.wake.close();
            queue.pending.clear();
            queue.runtime.clear();
        }
    }
}

/// Spawn the bridge. Returns immediately; connection happens on the thread.
pub fn spawn() -> Bridge {
    spawn_for_session(None, None)
}

/// Open a window with a session-scoped daemon override. The single-panel host
/// can have several windows launched by TUIs on different private sockets.
pub fn spawn_for_session(requested: Option<String>, socket: Option<PathBuf>) -> Bridge {
    if screenshot_mode() {
        return spawn_inert();
    }
    let (update_tx, update_rx) = update_channel();
    let (command_tx, command_rx) = channel::<Command>();

    std::thread::Builder::new()
        .name("jcode-bridge".into())
        .spawn({
            let command_tx = command_tx.clone();
            move || {
                let resolve_socket = socket.is_none();
                let transports = SessionTransports::for_launch(requested, socket);
                if resolve_socket && let Some((_, path)) = &transports.live {
                    let _ = update_tx.send(Update::SessionSocket(path.clone()));
                }
                run(update_tx, command_rx, command_tx, transports)
            }
        })
        .expect("spawn bridge thread");

    Bridge {
        _lifetime: std::sync::Arc::new(BridgeLifetime(command_tx.clone())),
        commands: command_tx,
        updates: update_rx,
    }
}

/// A bridge with no runtime behind it. Commands are accepted and dropped, so a
/// test can drive the UI without a jcode daemon.
pub fn spawn_inert() -> Bridge {
    let (_update_tx, update_rx) = update_channel();
    let (command_tx, _command_rx) = channel::<Command>();
    // Leak the receiving ends: nothing should observe or service them, and the
    // senders must stay usable for the lifetime of the test.
    std::mem::forget(_command_rx);
    std::mem::forget(_update_tx);
    Bridge {
        _lifetime: std::sync::Arc::new(BridgeLifetime(command_tx.clone())),
        commands: command_tx,
        updates: update_rx,
    }
}

pub fn screenshot_mode() -> bool {
    std::env::var("JCODE_DESKTOP_SCREENSHOT").as_deref() == Ok("1")
}

/// A runtime-free bridge whose commands can be asserted by UI acceptance tests.
#[cfg(any(test, feature = "test-support"))]
pub fn spawn_recording() -> (Bridge, Receiver<Command>) {
    let (_update_tx, update_rx) = update_channel();
    let (command_tx, command_rx) = channel::<Command>();
    std::mem::forget(_update_tx);
    (
        Bridge {
            _lifetime: std::sync::Arc::new(BridgeLifetime(command_tx.clone())),
            commands: command_tx,
            updates: update_rx,
        },
        command_rx,
    )
}

fn local_options(client_name: &str) -> ConnectOptions {
    ConnectOptions {
        client_name: format!("jcode-desktop-{client_name}/{}", crate::client_version()),
        supports_inline_html: client_name == "panel" && crate::supports_inline_html(),
        ensure_runtime: false,
        // Temporarily disabled until inline tool responses have broader testing.
        supports_user_response: false,
        ..Default::default()
    }
}

#[derive(Clone, Default)]
struct SessionTransports {
    remote: transport::RemoteTransports,
    live: Option<(String, PathBuf)>,
}

impl SessionTransports {
    fn for_launch(requested: Option<String>, socket: Option<PathBuf>) -> Self {
        let live = requested
            .filter(|id| !remote::is_remote(id))
            .and_then(|id| {
                // Older /desktop launches only passed the ID. Resolve the live TUI
                // registration once, never reselect an owner during reconnects.
                let socket =
                    socket.or_else(|| jcode_base::client_focus::socket_for_session(&id))?;
                Some((id, socket))
            });
        Self {
            live,
            ..Default::default()
        }
    }

    fn socket_for(&self, id: &str) -> Option<&Path> {
        self.live
            .as_ref()
            .filter(|(target, _)| target == id)
            .map(|(_, path)| path.as_path())
    }

    fn connect_local(&self, id: &str, client_name: &str) -> jcode_sdk::Result<JcodeClient> {
        let Some(socket) = self.socket_for(id) else {
            return connect(client_name);
        };
        if !socket.has_root() {
            return Err(jcode_sdk::Error::new(
                jcode_sdk::ErrorKind::InvalidOption,
                "Expected an absolute session socket path",
            ));
        }
        // In particular, do not revive or fall back to the shared runtime.
        // It could restore the same ID from disk into a second live agent.
        JcodeClient::connect_to_daemon(socket, local_options(client_name))
    }
}

fn connect(client_name: &str) -> jcode_sdk::Result<JcodeClient> {
    let attempt = || JcodeClient::connect(local_options(client_name));
    let result = match attempt() {
        Err(error) if error.kind == jcode_sdk::ErrorKind::ConnectFailed => {
            // The runtime was started once at bridge startup. If the harness
            // API bridge later dies (a self-dev restart interrupted halfway,
            // a crash), its socket file is left behind with nothing listening
            // and every panel retried the dead socket forever. Respawn the
            // runtime here instead. The bridge holds a single-instance lock,
            // so concurrent respawns from several panels are harmless, and the
            // throttle keeps a genuinely broken install from fork-looping.
            if !revive_local_runtime() {
                return Err(error);
            }
            attempt()
        }
        other => other,
    };
    if result.is_ok() {
        *MISSING_DAEMON.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    result
}

/// Minimum spacing between runtime respawn attempts from reconnect paths.
const RUNTIME_REVIVE_INTERVAL: Duration = Duration::from_secs(2);

const DAEMON_HANDOFF_GRACE: Duration = Duration::from_secs(5);

fn daemon_ready_for_revival(
    first_missing: &mut Option<std::time::Instant>,
    alive: bool,
    now: std::time::Instant,
) -> bool {
    if alive {
        *first_missing = None;
        return true;
    }
    now.duration_since(*first_missing.get_or_insert(now)) >= DAEMON_HANDOFF_GRACE
}

static MISSING_DAEMON: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// Launch options for the local `jcode` companion, consistently resolving
/// the home through `platform_dirs::jcode_home()`
/// (`OIIO_HOME` > `JCODE_HOME` > `~/.oiio`).
///
/// `ensure_runtime` spawns `jcode serve` detached, inheriting this
/// process's environment; the desktop host exports `JCODE_HOME=~/.oiio`
/// early (see `host::oiio_defaults`). Mirroring the resolved home into the
/// options keeps every other SDK launch path (which does consume
/// `jcode_home`/`env`) aligned, and never overrides an explicit home.
fn local_launch_options() -> LaunchOptions {
    let resolved = jcode_desktop_model::platform_dirs::jcode_home();
    let mut env = std::collections::HashMap::new();
    if let Some((key, value)) =
        jcode_home_env_override(std::env::var_os("OIIO_HOME"), std::env::var_os("JCODE_HOME"), resolved.clone())
    {
        env.insert(key, value);
    }
    // The bundled kernel must not self-update over OiiO's packaged
    // `jcode.exe`; the host also defaults this in its own environment.
    if no_auto_update_env_override(std::env::var_os("JCODE_NO_AUTO_UPDATE")).is_some() {
        env.insert(
            std::ffi::OsString::from("JCODE_NO_AUTO_UPDATE"),
            std::ffi::OsString::from("1"),
        );
    }
    LaunchOptions {
        binary: Some(crate::platform::companion_executable("jcode")),
        jcode_home: resolved,
        env,
        ..Default::default()
    }
}

/// The `JCODE_HOME` entry to merge into launch env. An explicit
/// `JCODE_HOME` always wins (no entry); an explicit `OIIO_HOME` alone is
/// bridged into `JCODE_HOME`; otherwise the resolved home is exported.
fn jcode_home_env_override(
    oiio_home: Option<std::ffi::OsString>,
    jcode_home: Option<std::ffi::OsString>,
    resolved: Option<PathBuf>,
) -> Option<(std::ffi::OsString, std::ffi::OsString)> {
    fn explicit<'a>(v: &'a Option<std::ffi::OsString>) -> Option<&'a std::ffi::OsString> {
        v.as_ref().filter(|value| !value.is_empty())
    }
    if explicit(&jcode_home).is_some() {
        return None;
    }
    if let Some(oiio) = explicit(&oiio_home) {
        return Some((
            std::ffi::OsString::from("JCODE_HOME"),
            oiio.clone(),
        ));
    }
    resolved.map(|path| {
        (
            std::ffi::OsString::from("JCODE_HOME"),
            path.into_os_string(),
        )
    })
}

/// `Some(())` when the launch env should carry `JCODE_NO_AUTO_UPDATE=1`:
/// no explicit value (unset or empty) in the inherited environment.
fn no_auto_update_env_override(existing: Option<std::ffi::OsString>) -> Option<()> {
    match existing {
        Some(value) if !value.is_empty() => None,
        _ => Some(()),
    }
}

fn revive_local_runtime() -> bool {
    let alive = jcode_sdk::socket_accepts(&jcode_sdk::api::legacy_socket_path());
    if !daemon_ready_for_revival(
        &mut MISSING_DAEMON.lock().unwrap_or_else(|e| e.into_inner()),
        alive,
        std::time::Instant::now(),
    ) {
        return false;
    }
    static LAST_ATTEMPT: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    {
        let Ok(mut last) = LAST_ATTEMPT.lock() else {
            return false;
        };
        if !revive_due(*last, std::time::Instant::now()) {
            return false;
        }
        *last = Some(std::time::Instant::now());
    }
    let options = local_launch_options();
    let _starting = RUNTIME_START.lock().unwrap_or_else(|e| e.into_inner());
    match jcode_sdk::ensure_runtime(&options, &|_| {}) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("jcode desktop: could not revive local runtime: {error}");
            false
        }
    }
}

/// Serializes every local runtime start in this process. Startup and a panel's
/// reconnect can otherwise both see no API socket and each spawn a bridge.
/// Unix bridges drop the duplicate through their flock, but Windows bridges
/// have no such lock, so two bridges would stay alive. Whoever waits here sees
/// the socket the first caller brought up and returns without spawning.
static RUNTIME_START: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn revive_due(last: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    last.is_none_or(|last| now.saturating_duration_since(last) >= RUNTIME_REVIVE_INTERVAL)
}

/// Gracefully detach idle attachments, including from older runtimes that use
/// the ownership flag for crash detection. Current runtimes classify abrupt
/// disconnects as crashes only when they interrupt an unfinished turn.
struct GracefulDetach<'a> {
    client: &'a JcodeClient,
    session_id: &'a str,
    processing: Cell<bool>,
}

impl GracefulDetach<'_> {
    fn set_processing(&self, processing: bool) {
        self.processing.set(processing);
    }
}

impl Drop for GracefulDetach<'_> {
    fn drop(&mut self) {
        // A desktop window disappearing during a live turn is an interruption,
        // not an idle detach. The runtime persists interrupted work as `crashed`;
        // startup restoration can then surface and resume it.
        if should_detach_on_drop(self.processing.get()) {
            let _ = self.client.detach_session(self.session_id);
        }
    }
}

fn should_detach_on_drop(processing: bool) -> bool {
    !processing
}

fn start_local_runtime(updates: UpdateSender, ready: Sender<()>) {
    // A self-dev reload deliberately takes the runtime socket away for a short
    // time. Keep this bridge (and therefore the GPUI/Wayland process) alive
    // while it comes back instead of turning a transient failure into a dead
    // desktop window.
    loop {
        if updates
            .send(Update::Status("starting jcode runtime...".into()))
            .is_err()
        {
            return;
        }
        let options = local_launch_options();
        let started = {
            let _starting = RUNTIME_START.lock().unwrap_or_else(|e| e.into_inner());
            jcode_sdk::ensure_runtime(&options, &|status| {
                let _ = updates.send(Update::Status(status.to_string()));
            })
        };
        match started {
            Ok(()) => break,
            Err(error) => {
                let _ = updates.send(Update::Disconnected {
                    reason: format!("{error}; retrying"),
                });
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
    let _ = ready.send(());
    let _ = updates.send(Update::Connected);
}

fn run(
    updates: UpdateSender,
    commands: Receiver<Command>,
    internal: Sender<Command>,
    transports: SessionTransports,
) {
    // An update can leave the new companion waiting for the old daemon. Read
    // history immediately, but keep disk, API and periodic replies in order.
    let (ready, wait_for_runtime) = channel();
    let in_flight = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    refresh_sessions(updates.clone(), Some(wait_for_runtime), in_flight.clone());
    // Local startup must not gate SSH work. In particular a broken/missing
    // local runtime cannot strand restored remote panels or remote creates.
    std::thread::Builder::new()
        .name("jcode-bridge-local-startup".into())
        .spawn({
            let updates = updates.clone();
            move || start_local_runtime(updates, ready)
        })
        .expect("spawn local startup thread");
    // One pool per bridge run, never a process-global/dylib-lifetime singleton.
    run_with_transports(updates, commands, internal, transports, in_flight);
}

fn run_with_transports(
    updates: UpdateSender,
    commands: Receiver<Command>,
    internal: Sender<Command>,
    transports: SessionTransports,
    session_refresh_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    // Per-session workers, keyed by session id.
    let mut workers: HashMap<String, Sender<SessionCommand>> = HashMap::new();
    let mut pending_deletes: Vec<std::thread::JoinHandle<()>> = Vec::new();

    while let Ok(command) = commands.recv() {
        match command {
            Command::Shutdown => break,
            Command::RefreshSessions => {
                refresh_sessions(updates.clone(), None, session_refresh_in_flight.clone())
            }
            Command::CreateSession {
                working_dir,
                request_id,
            } => {
                // A fresh connection per creation: an existing connection
                // returns its already-attached session instead of a new one.
                let updates = updates.clone();
                let internal = internal.clone();
                std::thread::Builder::new()
                    .name("jcode-bridge-create".into())
                    .spawn(move || {
                        loop {
                            let result =
                                spawn_profile::create(|| connect("create"), working_dir.clone());
                            match result {
                                Ok((session, client)) => {
                                    let _ = internal.send(Command::CreatedInternal {
                                        session,
                                        client,
                                        request_id,
                                    });
                                    break;
                                }
                                Err(error) => {
                                    if let Some(session_id) = &request_id
                                        && !spawn_profile::retry_startup(Some(session_id))
                                    {
                                        let _ = updates.send(Update::CommandFailed {
                                            session_id: session_id.clone(),
                                            reason: format!("Could not start session: {error}"),
                                        });
                                    }
                                    let retry = spawn_profile::retry_startup(request_id.as_deref());
                                    let status = if retry {
                                        Update::StartupRetry(format!(
                                            "Local session unavailable: {error}. Retrying…"
                                        ))
                                    } else {
                                        Update::Status(format!("create session failed: {error}"))
                                    };
                                    if updates.send(status).is_err() || !retry {
                                        break;
                                    }
                                    // Keep the startup draft usable across a daemon
                                    // restart without requiring a desktop restart.
                                    std::thread::sleep(Duration::from_millis(500));
                                }
                            }
                        }
                    })
                    .expect("spawn create thread");
            }
            Command::CreateRemoteSession {
                host,
                working_dir,
                request_id,
            } => {
                let updates = updates.clone();
                let internal = internal.clone();
                let transports = transports.clone();
                std::thread::Builder::new()
                    .name("jcode-bridge-ssh-create".into())
                    .spawn(move || {
                        let progress_updates = updates.clone();
                        let progress_host = host.clone();
                        let progress_request = request_id.clone();
                        create_remote_session(
                            host,
                            working_dir,
                            request_id,
                            updates,
                            internal,
                            move |host| {
                                transports
                                    .remote
                                    .connect_with_progress(host, &mut |message| {
                                        let _ = progress_updates.send(Update::RemoteStatus {
                                            host: progress_host.clone(),
                                            message: message.to_owned(),
                                            request_id: progress_request.clone(),
                                            failed: false,
                                        });
                                    })
                            },
                        );
                    })
                    .expect("spawn remote create thread");
            }
            Command::ForkedInternal {
                session,
                client,
                prompt,
            } => {
                let session_id = session.session_id.clone();
                let _ = updates.send(Update::SessionForked { session });
                let worker = spawn_attached_session_worker(
                    session_id.clone(),
                    client,
                    &updates,
                    &transports,
                );
                let _ = worker.send(SessionCommand::Send {
                    client_id: None,
                    content: prompt,
                    images: vec![],
                });
                if let Some(old) = workers.insert(session_id, worker) {
                    let _ = old.send(SessionCommand::Stop);
                }
            }
            Command::CreatedInternal {
                session,
                client,
                request_id,
            } => {
                let session_id = session.session_id.clone();
                eprintln!("jcode desktop: adopting created session {session_id}");
                // The adopted worker can report SessionConnected immediately.
                // Publish the panel first so readiness is not drained before the
                // UI has somewhere to apply it. This loop still installs the
                // worker before it can receive the UI's later Watch command.
                let _ = updates.send(Update::SessionCreated {
                    session,
                    request_id,
                });
                let worker = spawn_attached_session_worker(
                    session_id.clone(),
                    client,
                    &updates,
                    &transports,
                );
                if let Some(old) = workers.insert(session_id, worker) {
                    let _ = old.send(SessionCommand::Stop);
                }
            }
            Command::Watch { session_id } => {
                ensure_session_worker(&mut workers, session_id, &updates, &transports);
            }
            Command::Unwatch { session_id } => {
                if let Some(worker) = workers.remove(&session_id) {
                    let _ = worker.send(SessionCommand::Stop);
                }
            }
            Command::Send {
                session_id,
                client_id,
                content,
                images,
            } => {
                let command = SessionCommand::Send {
                    client_id,
                    content,
                    images,
                };
                send_to_session_worker(&mut workers, session_id, command, |session_id| {
                    spawn_session_worker(session_id, &updates, &transports)
                });
            }
            Command::Cancel { session_id } => {
                if let Some(worker) = workers.get(&session_id) {
                    let _ = worker.send(SessionCommand::Cancel);
                }
            }
            Command::BackgroundTool { session_id } => {
                if let Some(worker) = workers.get(&session_id) {
                    let _ = worker.send(SessionCommand::BackgroundTool);
                }
            }
            Command::SetModel { session_id, model } => {
                let command = SessionCommand::SetModel(model);
                send_to_session_worker(&mut workers, session_id, command, |session_id| {
                    spawn_session_worker(session_id, &updates, &transports)
                });
            }
            Command::RefreshRuntime { session_id } => {
                send_to_session_worker(
                    &mut workers,
                    session_id,
                    SessionCommand::RefreshRuntime,
                    |session_id| spawn_session_worker(session_id, &updates, &transports),
                );
            }
            Command::RefreshModels { session_id } => {
                send_to_session_worker(
                    &mut workers,
                    session_id,
                    SessionCommand::RefreshModels,
                    |session_id| spawn_session_worker(session_id, &updates, &transports),
                );
            }
            Command::AuthChanged {
                session_id,
                provider,
            } => {
                send_to_session_worker(
                    &mut workers,
                    session_id,
                    SessionCommand::AuthChanged(provider),
                    |session_id| spawn_session_worker(session_id, &updates, &transports),
                );
            }
            Command::RuntimeCommand {
                session_id,
                command,
                args,
            } => {
                send_to_session_worker(
                    &mut workers,
                    session_id,
                    SessionCommand::RuntimeCommand(command, args),
                    |session_id| spawn_session_worker(session_id, &updates, &transports),
                );
            }
            Command::SessionOperation {
                session_id,
                operation,
            } => {
                let command = SessionCommand::Operation(operation);
                send_to_session_worker(&mut workers, session_id, command, |session_id| {
                    spawn_session_worker(session_id, &updates, &transports)
                });
            }
            Command::SetSessionSaved { session_id, saved } => {
                let operation = SessionCommand::Operation(SessionOperation::SetSaved(saved, None));
                let delivered = workers
                    .get(&session_id)
                    .is_some_and(|worker| worker.send(operation).is_ok());
                if !delivered {
                    workers.remove(&session_id);
                    let updates = updates.clone();
                    let transports = transports.clone();
                    std::thread::Builder::new()
                        .name("jcode-bridge-pin".into())
                        .spawn(move || set_saved_detached(session_id, saved, updates, transports))
                        .expect("spawn pin worker");
                }
            }
            Command::DeleteSessions {
                session_ids,
                project_key,
            } => {
                pending_deletes.retain(|handle| !handle.is_finished());
                let project_key = project_key
                    .map(|key| key.trim().to_owned())
                    .filter(|key| !key.is_empty());
                let mut unique = Vec::new();
                let mut seen = HashSet::new();
                for session_id in session_ids {
                    let trimmed = session_id.trim();
                    if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
                        unique.push(trimmed.to_owned());
                    }
                }
                if unique.is_empty() && project_key.is_none() {
                    continue;
                }
                for session_id in &unique {
                    if let Some(worker) = workers.remove(session_id) {
                        let _ = worker.send(SessionCommand::Stop);
                    }
                }
                let updates = updates.clone();
                let transports = transports.clone();
                let refresh_in_flight = session_refresh_in_flight.clone();
                let handle = std::thread::Builder::new()
                    .name("jcode-bridge-delete".into())
                    .spawn(move || {
                        delete_sessions_detached(
                            unique,
                            project_key,
                            updates,
                            transports,
                            refresh_in_flight,
                        )
                    })
                    .expect("spawn delete worker");
                pending_deletes.push(handle);
            }
            Command::TodoState { session_id } => {
                send_to_session_worker(
                    &mut workers,
                    session_id,
                    SessionCommand::TodoState,
                    |session_id| spawn_session_worker(session_id, &updates, &transports),
                );
            }
            Command::AckTodoFollowUp {
                session_id,
                effects,
            } => {
                send_to_session_worker(
                    &mut workers,
                    session_id,
                    SessionCommand::AckTodoFollowUp(effects),
                    |session_id| spawn_session_worker(session_id, &updates, &transports),
                );
            }
            Command::ForkWithPrompt { session_id, prompt } => {
                send_to_session_worker(
                    &mut workers,
                    session_id,
                    SessionCommand::ForkWithPrompt {
                        prompt,
                        internal: internal.clone(),
                    },
                    |session_id| spawn_session_worker(session_id, &updates, &transports),
                );
            }
            Command::Transfer { session_id } => {
                send_to_session_worker(
                    &mut workers,
                    session_id,
                    SessionCommand::Transfer,
                    |session_id| spawn_session_worker(session_id, &updates, &transports),
                );
            }
            Command::Fork { session_id } => {
                send_to_session_worker(
                    &mut workers,
                    session_id,
                    SessionCommand::Fork,
                    |session_id| spawn_session_worker(session_id, &updates, &transports),
                );
            }
        }
    }
    stop_session_workers(workers);
    for handle in pending_deletes {
        let _ = handle.join();
    }
}

fn stop_session_workers(workers: HashMap<String, Sender<SessionCommand>>) {
    for worker in workers.into_values() {
        let _ = worker.send(SessionCommand::Stop);
    }
}

/// A create is deliberately single-attempt, even for a startup request. An
/// ambiguous timeout must not produce extra sessions on a recovered host.
fn create_remote_session(
    host: String,
    working_dir: Option<String>,
    request_id: Option<String>,
    updates: UpdateSender,
    internal: Sender<Command>,
    connector: impl FnOnce(&str) -> jcode_sdk::Result<JcodeClient>,
) {
    let result = crate::remote_targets::validate_host(&host).and_then(|host| {
        let managed = host == crate::managed_cloud::HOST;
        let _ = updates.send(Update::RemoteStatus {
            host: host.clone(),
            message: if managed {
                "Checking your Jcode Cloud machine…".into()
            } else {
                format!("Connecting to {host} over SSH...")
            },
            request_id: request_id.clone(),
            failed: false,
        });
        let client = connector(&host).map_err(|error| error.to_string())?;
        let _ = updates.send(Update::RemoteStatus {
            host: host.clone(),
            message: if managed {
                "Connected. Creating Jcode session…".into()
            } else {
                "SSH connected. Creating Jcode session...".into()
            },
            request_id: request_id.clone(),
            failed: false,
        });
        let working_dir = working_dir.or_else(|| {
            // The managed bootstrap creates this persistent workspace. Naming
            // it explicitly also lets older cloud bridges report the directory.
            managed.then(|| crate::managed_cloud::DEFAULT_WORKSPACE.to_owned())
        });
        let mut session = client
            .create_session(working_dir.clone())
            .map_err(|error| error.to_string())?;
        if session.working_dir.as_deref().is_none_or(str::is_empty) {
            session.working_dir = working_dir;
        }
        if managed && !screenshot_mode() && !cfg!(any(test, feature = "test-support")) {
            // Start on this computer's default model and effort, not the
            // cloud daemon's. A failure keeps the session on its current model.
            let defaults = crate::managed_cloud_parity::Snapshot::session_defaults();
            if let Err(message) = crate::managed_cloud_parity::apply_to_session(
                &client,
                &session.session_id,
                &defaults,
            ) {
                let _ = updates.send(Update::RemoteStatus {
                    host: host.clone(),
                    message,
                    request_id: request_id.clone(),
                    failed: false,
                });
            }
        }
        session.session_id = remote::namespace(&host, &session.session_id);
        Ok((session, client))
    });
    match result {
        Ok((session, client)) => {
            let _ = updates.send(Update::RemoteStatus {
                host: host.trim().to_owned(),
                message: format!("Connected to {}", host.trim()),
                request_id: request_id.clone(),
                failed: false,
            });
            let _ = internal.send(Command::CreatedInternal {
                session,
                client,
                request_id,
            });
        }
        Err(error) => {
            let _ = updates.send(Update::RemoteStatus {
                host,
                message: format!("Remote session failed: {error}"),
                request_id,
                failed: true,
            });
        }
    }
}

fn refresh_sessions(
    updates: UpdateSender,
    startup: Option<Receiver<()>>,
    in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let home = jcode_home();
    // The workspace asks for this periodically so the sidebar follows sessions
    // created or changed by other Jcode processes. Coalesce requests while the
    // daemon is slow instead of accumulating 30-second list calls.
    if in_flight.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }

    std::thread::Builder::new()
        .name("jcode-bridge-sessions".into())
        .spawn(move || {
            if let Some(ready) = startup {
                let started = std::time::Instant::now();
                let mut sessions = merge_persisted_sessions(Vec::new(), home.as_deref());
                jcode_sdk::enrich_sessions_from_local_swarm_state(&mut sessions);
                jcode_sdk::enrich_sessions_from_local_edit_stats(&mut sessions);
                eprintln!(
                    "jcode desktop: local session metadata loaded in {:.1}ms ({} sessions)",
                    started.elapsed().as_secs_f64() * 1_000.0,
                    sessions.len()
                );
                if updates.send(Update::Sessions { sessions }).is_err() || ready.recv().is_err() {
                    in_flight.store(false, std::sync::atomic::Ordering::Release);
                    return;
                }
            }
            let started = std::time::Instant::now();
            let api_sessions =
                match connect("sessions").and_then(|client| client.list_sessions_limited(100)) {
                    Ok(sessions) => sessions,
                    Err(error) => {
                        eprintln!(
                            "jcode desktop: session list failed after {:.1}ms: {error}",
                            started.elapsed().as_secs_f64() * 1_000.0
                        );
                        Vec::new()
                    }
                };
            let mut sessions = merge_persisted_sessions(api_sessions, home.as_deref());
            jcode_sdk::enrich_sessions_from_local_swarm_state(&mut sessions);
            jcode_sdk::enrich_sessions_from_local_edit_stats(&mut sessions);
            eprintln!(
                "jcode desktop: session list completed in {:.1}ms ({} sessions)",
                started.elapsed().as_secs_f64() * 1_000.0,
                sessions.len()
            );
            let _ = updates.send(Update::Sessions { sessions });
            in_flight.store(false, std::sync::atomic::Ordering::Release);
        })
        .expect("spawn session list thread");
}

#[derive(serde::Deserialize)]
struct PersistedSession {
    #[serde(default)]
    working_dir: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    custom_title: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    provider_key: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    saved: bool,
    #[serde(default)]
    save_label: Option<String>,
    #[serde(default)]
    status: serde_json::Value,
    /// The process that last owned the session. An `Active` record whose
    /// owner is gone crashed without writing its final status.
    #[serde(default)]
    last_pid: Option<u32>,
}

impl PersistedSession {
    /// Lifecycle status as the TUI picker reports it, including crashes the
    /// dead process never had the chance to persist.
    fn lifecycle_status(&self) -> String {
        let status = persisted_session_status(&self.status);
        match self.last_pid {
            Some(pid) if status == "active" && !jcode_base::platform::is_process_running(pid) => {
                "crashed".into()
            }
            _ => status,
        }
    }
}

fn persisted_session_status(status: &serde_json::Value) -> String {
    let name = status
        .as_str()
        .or_else(|| {
            status
                .as_object()
                .and_then(|status| status.keys().next().map(String::as_str))
        })
        .unwrap_or("idle");
    match name.to_ascii_lowercase().as_str() {
        "active" | "closed" | "crashed" | "reloaded" | "compacted" | "ratelimited"
        | "rate_limited" | "error" => name.to_ascii_lowercase(),
        _ => "idle".into(),
    }
}

#[derive(serde::Deserialize)]
struct PersistedTodoTitleItem {
    content: String,
    status: String,
    #[serde(default)]
    group: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnfinishedTodo {
    pub content: String,
    pub status: String,
    pub group: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnfinishedSession {
    pub session_id: String,
    pub title: String,
    pub working_dir: Option<String>,
    pub todos: Vec<UnfinishedTodo>,
}

/// Read the durable todo snapshots for sessions which are no longer open.
/// This intentionally avoids transcripts, so opening the dashboard remains cheap.
pub fn unfinished_sessions(sessions: &[SessionInfo]) -> Vec<UnfinishedSession> {
    let Some(home) = jcode_home() else {
        return Vec::new();
    };
    unfinished_sessions_in(&home, sessions)
}

pub fn unfinished_sessions_in(home: &Path, sessions: &[SessionInfo]) -> Vec<UnfinishedSession> {
    let todos_dir = home.join("todos");
    sessions
        .iter()
        .filter(|session| !remote::is_remote(&session.session_id))
        .filter(|session| !matches!(session.status.as_str(), "active" | "running" | "working"))
        .filter_map(|session| {
            let todos: Vec<PersistedTodoTitleItem> =
                std::fs::read(todos_dir.join(format!("{}.json", session.session_id)))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())?;
            let todos = todos
                .into_iter()
                .filter(|todo| !todo.status.eq_ignore_ascii_case("completed"))
                .map(|todo| UnfinishedTodo {
                    content: todo.content,
                    status: todo.status,
                    group: todo.group,
                })
                .collect::<Vec<_>>();
            (!todos.is_empty()).then(|| UnfinishedSession {
                session_id: session.session_id.clone(),
                title: session
                    .title
                    .clone()
                    .filter(|title| !title.trim().is_empty())
                    .or_else(|| persisted_todo_title(home, &session.session_id))
                    .unwrap_or_else(|| session.session_id.clone()),
                working_dir: session.working_dir.clone(),
                todos,
            })
        })
        .collect()
}

/// Completed and total todos per local session, from durable todo snapshots.
/// Sessions without todos are omitted. Cheap enough for a background refresh.
pub fn todo_progress_in(home: &Path, sessions: &[SessionInfo]) -> HashMap<String, (usize, usize)> {
    let todos_dir = home.join("todos");
    sessions
        .iter()
        .filter(|session| !remote::is_remote(&session.session_id))
        .filter_map(|session| {
            let todos: Vec<PersistedTodoTitleItem> =
                std::fs::read(todos_dir.join(format!("{}.json", session.session_id)))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())?;
            (!todos.is_empty()).then(|| {
                let done = todos
                    .iter()
                    .filter(|todo| todo.status.eq_ignore_ascii_case("completed"))
                    .count();
                (session.session_id.clone(), (done, todos.len()))
            })
        })
        .collect()
}

/// One session a live process owns, for the orchestration panel. Built from
/// presence markers and durable todo snapshots only, never from a transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveSession {
    pub session_id: String,
    pub title: String,
    pub working_dir: Option<String>,
    /// A model turn is in flight right now.
    pub running: bool,
    pub todos: Vec<UnfinishedTodo>,
    /// Model currently selected for this session, if persisted.
    pub model: Option<String>,
    /// Provider/account key for the selected model.
    pub provider: Option<String>,
    /// Reasoning effort currently selected for this session.
    pub effort: Option<String>,
}

impl LiveSession {
    pub fn completed_todos(&self) -> usize {
        self.todos
            .iter()
            .filter(|todo| todo.status.eq_ignore_ascii_case("completed"))
            .count()
    }

    pub fn as_unfinished(&self) -> UnfinishedSession {
        UnfinishedSession {
            session_id: self.session_id.clone(),
            title: self.title.clone(),
            working_dir: self.working_dir.clone(),
            todos: self.todos.clone(),
        }
    }
}

/// Every local session whose owning process is alive. Running sessions sort
/// first, then the most recently created. Cheap enough to poll each second:
/// it reads presence markers, bounded session metadata and todo files.
pub fn live_sessions() -> Vec<LiveSession> {
    let Some(home) = jcode_home() else {
        return Vec::new();
    };
    let presence = jcode_base::session::session_presence()
        .into_iter()
        .map(|presence| (presence.session_id, presence.streaming));
    live_sessions_from(&home, presence)
}

/// Canonical comparison key for a sidebar project key or local working directory.
/// Normalizes separators, trailing slashes, Windows verbatim prefixes (`\\?\`),
/// and Windows ASCII case while preserving remote `ssh://` path case sensitivity.
pub fn normalize_project_key(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(rest) = trimmed.strip_prefix("ssh://") {
        let mut normalized = format!("ssh://{}", rest.replace('\\', "/"));
        while normalized.len() > "ssh://".len() && normalized.ends_with('/') {
            let after_scheme = &normalized["ssh://".len()..];
            if after_scheme.find('/') == Some(after_scheme.len() - 1) {
                break;
            }
            normalized.pop();
        }
        return normalized;
    }
    let mut normalized = if let Some(rest) = trimmed
        .strip_prefix("\\\\?\\UNC\\")
        .or_else(|| trimmed.strip_prefix("//?/UNC/"))
    {
        format!("//{}", rest.replace('\\', "/"))
    } else if let Some(rest) = trimmed
        .strip_prefix("\\\\?\\")
        .or_else(|| trimmed.strip_prefix("//?/"))
    {
        rest.replace('\\', "/")
    } else {
        trimmed.replace('\\', "/")
    };
    while normalized.len() > 1 && normalized.ends_with('/') {
        if normalized.len() == 3 && normalized.as_bytes()[1] == b':' {
            break;
        }
        normalized.pop();
    }
    #[cfg(windows)]
    normalized.make_ascii_lowercase();
    normalized
}

pub fn project_keys_match(left: &str, right: &str) -> bool {
    let left = normalize_project_key(left);
    let right = normalize_project_key(right);
    !left.is_empty() && left == right
}

/// Nearest enclosing Git repository root. Linked worktrees resolve to the main
/// checkout so every branch of one repository shares the same project key as
/// the sidebar.
pub fn git_root(directory: &Path) -> Option<PathBuf> {
    for ancestor in directory.ancestors() {
        let marker = ancestor.join(".git");
        if marker.is_dir() {
            return Some(ancestor.to_path_buf());
        }
        if marker.is_file() {
            return Some(
                linked_worktree_main(ancestor, &marker).unwrap_or_else(|| ancestor.to_path_buf()),
            );
        }
    }
    None
}

fn linked_worktree_main(worktree: &Path, marker: &Path) -> Option<PathBuf> {
    let contents = std::fs::read_to_string(marker).ok()?;
    let gitdir = contents.trim().strip_prefix("gitdir:")?.trim();
    let gitdir = worktree.join(gitdir);
    // Submodules have no commondir and remain their own project.
    let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
    let common = std::fs::canonicalize(gitdir.join(common.trim())).ok()?;
    (common.file_name()? == ".git").then(|| common.parent().map(Path::to_path_buf))?
}

/// Resolve the sidebar project key for a session id + working directory pair.
pub fn project_key_for_session(session_id: &str, working_dir: Option<&str>) -> Option<String> {
    let directory = working_dir.map(str::trim).filter(|dir| !dir.is_empty());
    if let Some(host) = remote_host(session_id) {
        return Some(format!("ssh://{host}{}", directory.unwrap_or_default()));
    }
    let directory = directory?;
    let root = git_root(Path::new(directory)).unwrap_or_else(|| PathBuf::from(directory));
    Some(root.to_string_lossy().into_owned())
}

/// Whether a session with `(session_id, working_dir)` belongs to `project_key`,
/// matching sidebar grouping across Git roots, linked worktrees, subdirectories,
/// removed directories, and `ssh://` remotes.
pub fn session_belongs_to_project(
    session_id: &str,
    working_dir: Option<&str>,
    project_key: &str,
) -> bool {
    let target = normalize_project_key(project_key);
    if target.is_empty() {
        return false;
    }
    let directory = working_dir.map(str::trim).filter(|dir| !dir.is_empty());
    if let Some(host) = remote_host(session_id) {
        let candidate = format!("ssh://{host}{}", directory.unwrap_or_default());
        return normalize_project_key(&candidate) == target;
    }
    if target.starts_with("ssh://") {
        return false;
    }
    let Some(directory) = directory else {
        return false;
    };
    let dir_norm = normalize_project_key(directory);
    if dir_norm == target {
        return true;
    }
    let resolved_root = git_root(Path::new(directory))
        .map(|root| normalize_project_key(&root.to_string_lossy()));
    if resolved_root.as_deref() == Some(target.as_str()) {
        return true;
    }
    // If the project directory no longer exists on disk (`.git` cannot be
    // probed), sessions recorded inside subdirectories still belong to it
    // unless they resolve to a distinct nested repository.
    if resolved_root.is_none() {
        let prefix = if target.ends_with('/') {
            target.clone()
        } else {
            format!("{target}/")
        };
        if dir_norm.starts_with(&prefix) {
            return true;
        }
    }
    false
}

/// Persisted session ids belonging to `project_key` across both on-disk
/// session transcripts and the SQLite recent-session metadata index.
pub fn session_ids_for_project(project_key: &str) -> Vec<String> {
    let Some(home) = jcode_home() else {
        return Vec::new();
    };
    session_ids_for_project_in(&home, project_key)
}

pub fn session_ids_for_project_in(home: &Path, project_key: &str) -> Vec<String> {
    if normalize_project_key(project_key).is_empty() {
        return Vec::new();
    }
    let mut ids = std::collections::BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(home.join("sessions")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(id) = name.strip_suffix(".json") else {
                continue;
            };
            if id.ends_with("-plan") || id.ends_with("-goals") || id.ends_with("-review-state") {
                continue;
            }
            let Some(len) = std::fs::metadata(&path).ok().map(|metadata| metadata.len()) else {
                continue;
            };
            let Some(record) = read_persisted_session(&path, len) else {
                continue;
            };
            if session_belongs_to_project(id, record.working_dir.as_deref(), project_key) {
                ids.insert(id.to_string());
            }
        }
    }
    if let Ok(indexed) = jcode_base::recent_session_index::session_working_dirs_at(home) {
        for (id, working_dir) in indexed {
            if session_belongs_to_project(&id, working_dir.as_deref(), project_key) {
                ids.insert(id);
            }
        }
    }
    ids.into_iter().collect()
}

fn is_safe_local_session_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains("..")
}

fn load_archived_session_ids(home: &Path) -> HashSet<String> {
    std::fs::read_to_string(home.join("sdk-archive.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value.get("sessions").and_then(|v| v.as_object()).cloned())
        .map(|entries| entries.into_iter().map(|(id, _)| id).collect())
        .unwrap_or_default()
}

static ARCHIVE_FILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn record_archived_sessions_at(home: &Path, session_ids: &[String]) -> Result<(), String> {
    if session_ids.is_empty() {
        return Ok(());
    }
    let _guard = ARCHIVE_FILE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let archive_path = home.join("sdk-archive.json");
    let existing = std::fs::read_to_string(&archive_path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    let mut sessions = existing
        .as_ref()
        .and_then(|value| value.get("sessions"))
        .and_then(|value| value.as_object())
        .map(|entries| {
            entries
                .iter()
                .filter_map(|(id, at)| at.as_u64().map(|at| (id.clone(), at)))
                .collect::<std::collections::BTreeMap<String, u64>>()
        })
        .unwrap_or_default();
    let archive_after_days = existing
        .as_ref()
        .and_then(|value| value.get("archive_after_days"))
        .and_then(|value| value.as_u64());
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    for id in session_ids {
        sessions.insert(id.clone(), now_ms);
    }
    std::fs::create_dir_all(home).map_err(|error| error.to_string())?;
    let payload = serde_json::json!({
        "sessions": sessions,
        "archive_after_days": archive_after_days,
    });
    let bytes = serde_json::to_vec_pretty(&payload).map_err(|error| error.to_string())?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let tmp_path = home.join(format!(
        "sdk-archive.{}.{}.tmp",
        std::process::id(),
        nanos
    ));
    std::fs::write(&tmp_path, &bytes).map_err(|error| error.to_string())?;
    if std::fs::rename(&tmp_path, &archive_path).is_err() {
        let write_result = std::fs::write(&archive_path, &bytes);
        let _ = std::fs::remove_file(&tmp_path);
        write_result.map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Remove every local on-disk trace of `session_ids` under `home`: archive
/// tombstones in `sdk-archive.json`, transcript/backup/journal/todo/goal/plan
/// and side-panel files, session leases, presence markers, and SQLite
/// `recent_sessions` index rows.
pub fn delete_session_artifacts_at(home: &Path, session_ids: &[String]) -> Result<(), String> {
    let mut local_ids = Vec::new();
    let mut seen = HashSet::new();
    for raw in session_ids {
        let id = raw.trim();
        if id.is_empty() || remote::is_remote(id) {
            continue;
        }
        if !is_safe_local_session_id(id) {
            return Err(format!("Invalid session id: {id}"));
        }
        if seen.insert(id.to_owned()) {
            local_ids.push(id.to_owned());
        }
    }
    if local_ids.is_empty() {
        return Ok(());
    }

    // Write archive tombstones first so any concurrent or restarted catalog
    // poll hides these ids immediately even if cleanup is interrupted.
    if let Err(error) = record_archived_sessions_at(home, &local_ids) {
        eprintln!("jcode desktop: failed to record deleted sessions in sdk-archive.json: {error}");
    }

    for subdir in ["sessions", "todos", "side_panel"] {
        let dir = home.join(subdir);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let belongs = local_ids.iter().any(|id| {
                name == format!("{id}.json")
                    || name == format!("{id}.bak")
                    || name == format!("{id}.jsonl")
                    || name.starts_with(&format!("{id}."))
                    || name.starts_with(&format!("{id}-"))
            });
            if !belongs {
                continue;
            }
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    let leases_dir = home.join("session_leases");
    let active_dir = home.join("active_pids");
    let streaming_dir = home.join("streaming_pids");
    let internal_dir = home.join("internal_pids");
    for id in &local_ids {
        let _ = std::fs::remove_file(leases_dir.join(format!("{id}.json")));
        let _ = std::fs::remove_file(active_dir.join(id));
        let _ = std::fs::remove_file(streaming_dir.join(id));
        let _ = std::fs::remove_file(internal_dir.join(id));
    }

    if let Err(error) = jcode_base::recent_session_index::delete_sessions_at(home, &local_ids) {
        eprintln!("jcode desktop: failed to remove deleted sessions from metadata index: {error}");
    }

    Ok(())
}

/// Best-effort title for a persisted session id, used by Settings to label
/// hidden sessions without loading the full transcript.
pub fn persisted_session_title(session_id: &str) -> Option<String> {
    let id = session_id.trim();
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        return None;
    }
    let home = jcode_home()?;
    let path = home.join("sessions").join(format!("{id}.json"));
    let metadata = std::fs::metadata(&path).ok()?;
    let record = read_persisted_session(&path, metadata.len())?;
    [record.custom_title, record.title]
        .into_iter()
        .flatten()
        .map(|title| title.trim().to_string())
        .find(|title| !title.is_empty())
}

pub fn live_sessions_from(
    home: &Path,
    presence: impl IntoIterator<Item = (String, bool)>,
) -> Vec<LiveSession> {
    let todos_dir = home.join("todos");
    let archived = load_archived_session_ids(home);
    let mut sessions = presence
        .into_iter()
        .filter(|(session_id, _)| {
            !remote::is_remote(session_id) && !archived.contains(session_id)
        })
        .map(|(session_id, running)| {
            let path = home.join("sessions").join(format!("{session_id}.json"));
            let record = std::fs::metadata(&path)
                .ok()
                .and_then(|metadata| read_persisted_session(&path, metadata.len()));
            let todos: Vec<PersistedTodoTitleItem> =
                std::fs::read(todos_dir.join(format!("{session_id}.json")))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                    .unwrap_or_default();
            let non_empty = |value: Option<String>| value.filter(|value| !value.trim().is_empty());
            let title = record
                .as_ref()
                .and_then(|record| {
                    non_empty(record.custom_title.clone())
                        .or_else(|| non_empty(record.title.clone()))
                })
                .or_else(|| persisted_todo_title(home, &session_id))
                .unwrap_or_else(|| session_id.clone());
            let model = record
                .as_ref()
                .and_then(|record| non_empty(record.model.clone()));
            let provider = record
                .as_ref()
                .and_then(|record| non_empty(record.provider_key.clone()));
            let effort = record
                .as_ref()
                .and_then(|record| non_empty(record.reasoning_effort.clone()));
            LiveSession {
                title,
                working_dir: record.and_then(|record| record.working_dir),
                running,
                todos: todos
                    .into_iter()
                    .map(|todo| UnfinishedTodo {
                        content: todo.content,
                        status: todo.status,
                        group: todo.group,
                    })
                    .collect(),
                session_id,
                model,
                provider,
                effort,
            }
        })
        .collect::<Vec<_>>();
    sessions.sort_by(|a, b| {
        b.running
            .cmp(&a.running)
            .then_with(|| session_recency_ms(&b.session_id).cmp(&session_recency_ms(&a.session_id)))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    sessions
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct SwarmStopState {
    updated_at_unix_ms: u64,
    coordinator_session_id: Option<String>,
    members: Vec<SwarmStopMember>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct SwarmStopMember {
    session_id: String,
    report_back_to_session_id: Option<String>,
    role: Option<String>,
    status: String,
    is_headless: bool,
}

fn is_valid_local_swarm_session_id(id: &str) -> bool {
    !id.is_empty()
        && !remote::is_remote(id)
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains("..")
}

/// Active swarm worker session IDs across all persisted swarm state files.
/// Excludes coordinator sessions, completed/stopped members, and invalid/remote IDs.
pub fn active_swarm_worker_session_ids() -> std::collections::HashSet<String> {
    active_swarm_worker_session_ids_in(&jcode_base::storage::durable_state_dir())
}

pub fn active_swarm_worker_session_ids_in(state_dir: &Path) -> std::collections::HashSet<String> {
    let mut files: Vec<_> = std::fs::read_dir(state_dir.join("swarm"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    let mut swarms: Vec<SwarmStopState> = files
        .into_iter()
        .filter_map(|path| serde_json::from_slice(&std::fs::read(path).ok()?).ok())
        .collect();
    swarms.sort_by_key(|swarm| swarm.updated_at_unix_ms);

    let mut coordinator_ids = std::collections::HashSet::new();
    let mut newest_members: HashMap<String, (SwarmStopMember, Option<String>)> = HashMap::new();
    for swarm in swarms {
        let coord = swarm
            .coordinator_session_id
            .as_deref()
            .map(str::trim)
            .filter(|id| is_valid_local_swarm_session_id(id))
            .map(str::to_string);
        if let Some(ref coord_id) = coord {
            coordinator_ids.insert(coord_id.clone());
        }
        for member in swarm.members {
            let id = member.session_id.trim();
            if !is_valid_local_swarm_session_id(id) {
                continue;
            }
            if member
                .role
                .as_deref()
                .is_some_and(|role| role.trim().eq_ignore_ascii_case("coordinator"))
            {
                coordinator_ids.insert(id.to_string());
            }
            newest_members.insert(id.to_string(), (member, coord.clone()));
        }
    }

    newest_members
        .into_iter()
        .filter_map(|(id, (member, coord))| {
            if coordinator_ids.contains(&id) {
                return None;
            }
            if !jcode_base::plan::is_active_status(&member.status) {
                return None;
            }
            let has_parent = member
                .report_back_to_session_id
                .as_deref()
                .map(str::trim)
                .is_some_and(|parent| !parent.is_empty() && parent != id);
            let is_worker = member.is_headless
                || has_parent
                || coord.as_deref().is_some_and(|coord_id| coord_id != id);
            is_worker.then_some(id)
        })
        .collect()
}

#[derive(serde::Deserialize, Default)]
struct PersistedTodoTitlePlan {
    #[serde(default)]
    user_intention: Option<String>,
}

/// Match the title precedence used by the TUI's `/resume` picker without
/// loading a transcript: current todo group, plan intention, then todo text.
fn persisted_todo_title(home: &Path, session_id: &str) -> Option<String> {
    if remote::is_remote(session_id) {
        return None;
    }
    let todos_dir = home.join("todos");
    let todos: Vec<PersistedTodoTitleItem> =
        std::fs::read(todos_dir.join(format!("{session_id}.json")))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
    let plan: PersistedTodoTitlePlan =
        std::fs::read(todos_dir.join(format!("{session_id}-plan.json")))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
    let current = todos
        .iter()
        .rev()
        .find(|todo| todo.status.eq_ignore_ascii_case("in_progress"))
        .or_else(|| {
            todos
                .iter()
                .rev()
                .find(|todo| !todo.status.eq_ignore_ascii_case("completed"))
        })
        .or_else(|| todos.last());
    let non_empty = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    current
        .and_then(|todo| non_empty(todo.group.as_deref()))
        .or_else(|| non_empty(plan.user_intention.as_deref()))
        .or_else(|| current.and_then(|todo| non_empty(Some(&todo.content))))
}

fn json_string_field(bytes: &[u8], field: &str, last: bool) -> Option<String> {
    let needle = format!("\"{field}\"");
    let mut starts = bytes
        .windows(needle.len())
        .enumerate()
        .filter_map(|(index, window)| (window == needle.as_bytes()).then_some(index));
    let index = if last {
        starts.next_back()?
    } else {
        starts.next()?
    };
    let mut value = &bytes[index + needle.len()..];
    value = value.strip_prefix(b":")?.trim_ascii_start();
    serde_json::Deserializer::from_slice(value)
        .into_iter::<Option<String>>()
        .next()?
        .ok()
        .flatten()
}

/// Session transcripts can be hundreds of megabytes, while the sidebar only
/// needs fields stored before and after the messages array. Read small windows
/// from both ends instead of asking serde to walk every message.
fn read_persisted_session(path: &Path, bytes: u64) -> Option<PersistedSession> {
    use std::io::{Read, Seek, SeekFrom};

    if bytes <= (SIDEBAR_METADATA_WINDOW * 2) as u64 {
        return serde_json::from_reader(std::fs::File::open(path).ok()?).ok();
    }

    let mut file = std::fs::File::open(path).ok()?;
    let mut head = vec![0; SIDEBAR_METADATA_WINDOW];
    file.read_exact(&mut head).ok()?;
    file.seek(SeekFrom::End(-(SIDEBAR_METADATA_WINDOW as i64)))
        .ok()?;
    let mut tail = vec![0; SIDEBAR_METADATA_WINDOW];
    file.read_exact(&mut tail).ok()?;

    Some(PersistedSession {
        working_dir: json_string_field(&tail, "working_dir", true),
        title: json_string_field(&head, "title", false),
        custom_title: json_string_field(&head, "custom_title", false)
            .or_else(|| json_string_field(&tail, "custom_title", true)),
        model: json_string_field(&tail, "model", true),
        provider_key: json_string_field(&tail, "provider_key", true),
        reasoning_effort: json_string_field(&tail, "reasoning_effort", true),
        saved: json_value_field(&tail, "saved", true)
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        save_label: json_string_field(&tail, "save_label", true)
            .or_else(|| json_string_field(&head, "save_label", false)),
        status: json_value_field(&tail, "status", true).unwrap_or_default(),
        last_pid: json_value_field(&tail, "last_pid", true)
            .and_then(|value| value.as_u64())
            .and_then(|pid| u32::try_from(pid).ok()),
    })
}

fn json_value_field(bytes: &[u8], field: &str, last: bool) -> Option<serde_json::Value> {
    let needle = format!("\"{field}\"");
    let mut starts = bytes
        .windows(needle.len())
        .enumerate()
        .filter_map(|(index, window)| (window == needle.as_bytes()).then_some(index));
    let index = if last {
        starts.next_back()?
    } else {
        starts.next()?
    };
    let mut value = &bytes[index + needle.len()..];
    value = value.strip_prefix(b":")?.trim_ascii_start();
    serde_json::Deserializer::from_slice(value)
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()
}

/// The sidebar is a recency view, not an archive browser. Session files include
/// the complete transcript, so parsing an unbounded store can mean reading many
/// gigabytes before the first row appears.
const MAX_PERSISTED_SIDEBAR_SESSIONS: usize = 100;

pub fn jcode_home() -> Option<PathBuf> {
    jcode_desktop_model::platform_dirs::jcode_home()
}

fn session_recency_ms(session_id: &str) -> Option<u128> {
    session_id
        .split('_')
        .filter_map(|part| part.parse::<u64>().ok())
        .find(|value| (1_000_000_000_000..10_000_000_000_000).contains(value))
        .map(u128::from)
}

fn file_recency_ms(entry: &std::fs::DirEntry) -> u128 {
    entry
        .metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

/// Merge the API's live view with records on disk. This deliberately makes the
/// desktop resilient to an older already-running bridge that only reports
/// sessions created during its lifetime.
pub fn merge_persisted_sessions(
    mut sessions: Vec<SessionInfo>,
    home: Option<&Path>,
) -> Vec<SessionInfo> {
    sessions.retain(|session| !session.archived);
    let Some(home) = home else {
        return sessions;
    };

    let archived = load_archived_session_ids(home);
    sessions.retain(|session| !archived.contains(&session.session_id));
    // The harness list API reports attachment state, not the durable lifecycle
    // state used by the TUI picker. Read the same bounded session records so a
    // crashed or errored session does not get flattened to a generic idle row.
    for session in &mut sessions {
        if remote::is_remote(&session.session_id) {
            continue;
        }
        let path = home
            .join("sessions")
            .join(format!("{}.json", session.session_id));
        let bytes = std::fs::metadata(&path).ok().map(|metadata| metadata.len());
        if let Some(record) = read_persisted_session(&path, bytes.unwrap_or_default()) {
            session.status = record.lifecycle_status();
        }
    }

    // A full limited API page is authoritative. Modern bridges source it from
    // the compact metadata index, so rescanning a 100k-file transcript directory
    // here would discard the entire latency win. Keep the disk walk only as a
    // compatibility fallback for old bridges that return a partial/empty list.
    if sessions.len() >= MAX_PERSISTED_SIDEBAR_SESSIONS {
        for session in &mut sessions {
            if session
                .title
                .as_ref()
                .is_none_or(|title| title.trim().is_empty())
            {
                session.title = persisted_todo_title(home, &session.session_id);
            }
        }
        sessions.reverse();
        return sessions;
    }

    let mut known = sessions
        .iter()
        .map(|session| session.session_id.clone())
        .collect::<HashSet<_>>();
    let mut modified_by_id = HashMap::new();
    let mut disk_candidates = Vec::new();
    if let Ok(entries) = std::fs::read_dir(home.join("sessions")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if archived.contains(id) {
                continue;
            }
            // A transcript is rewritten whenever the session receives new
            // activity, so its modification time represents the user's latest
            // interaction. The timestamp embedded in the id is only a fallback
            // for stores where file metadata is unavailable.
            let modified = file_recency_ms(&entry);
            let recency = if modified == 0 {
                session_recency_ms(id).unwrap_or_default()
            } else {
                modified
            };
            modified_by_id.insert(id.to_string(), recency);
            if known.contains(id) {
                continue;
            }
            disk_candidates.push((recency, id.to_string(), path));
        }
    }

    // Select by cheap filesystem metadata first. Deserializing a session also
    // walks its `messages` array even though PersistedSession ignores that field.
    disk_candidates.sort_by_key(|(recency, ..)| std::cmp::Reverse(*recency));
    disk_candidates.truncate(MAX_PERSISTED_SIDEBAR_SESSIONS);

    let mut disk_sessions = Vec::new();
    for (recency, id, path) in disk_candidates {
        if !known.insert(id.clone()) {
            continue;
        }
        let transcript_bytes = std::fs::metadata(&path).ok().map(|metadata| metadata.len());
        let Some(record) = read_persisted_session(&path, transcript_bytes.unwrap_or_default())
        else {
            continue;
        };
        let status = record.lifecycle_status();
        let save_label = record
            .saved
            .then_some(record.save_label)
            .flatten()
            .filter(|label| !label.trim().is_empty());
        let title = record
            .custom_title
            .filter(|title| !title.trim().is_empty())
            .or_else(|| save_label.clone())
            .or_else(|| persisted_todo_title(home, &id))
            .or_else(|| record.title.filter(|title| !title.trim().is_empty()));
        disk_sessions.push((
            recency,
            SessionInfo {
                user_connected: false,
                session_id: id,
                working_dir: record.working_dir,
                title,
                status,
                transcript_bytes,
                saved: record.saved,
                updated_at_ms: i64::try_from(recency).ok(),
                last_active_at_ms: None,
                archived: false,
                archived_at_ms: None,
                save_label,
                parent_session_id: None,
                agent_label: None,
                swarm_status: None,
                edit_stats: None,
            },
        ));
    }
    sessions.extend(disk_sessions.into_iter().map(|(_, session)| session));
    for session in &mut sessions {
        if session
            .title
            .as_ref()
            .is_none_or(|title| title.trim().is_empty())
        {
            session.title = persisted_todo_title(home, &session.session_id);
        }
    }
    sessions.sort_by_key(|session| {
        modified_by_id
            .get(&session.session_id)
            .copied()
            .unwrap_or_else(|| session_recency_ms(&session.session_id).unwrap_or_default())
    });
    sessions
}

fn ensure_session_worker(
    workers: &mut HashMap<String, Sender<SessionCommand>>,
    session_id: String,
    updates: &UpdateSender,
    transports: &SessionTransports,
) -> Sender<SessionCommand> {
    if let Some(worker) = workers.get(&session_id) {
        return worker.clone();
    }
    let tx = spawn_session_worker(session_id.clone(), updates, transports);
    workers.insert(session_id, tx.clone());
    tx
}

fn spawn_session_worker(
    session_id: String,
    updates: &UpdateSender,
    transports: &SessionTransports,
) -> Sender<SessionCommand> {
    let (tx, rx) = channel::<SessionCommand>();
    let updates = updates.clone();
    let transports = transports.clone();
    std::thread::Builder::new()
        .name(format!("jcode-session-{session_id}"))
        .spawn(move || session_worker_with_transports(session_id, rx, updates, None, transports))
        .expect("spawn session worker");
    tx
}

fn spawn_attached_session_worker(
    session_id: String,
    client: JcodeClient,
    updates: &UpdateSender,
    transports: &SessionTransports,
) -> Sender<SessionCommand> {
    let (tx, rx) = channel::<SessionCommand>();
    let updates = updates.clone();
    let transports = transports.clone();
    std::thread::Builder::new()
        .name(format!("jcode-session-{session_id}"))
        .spawn(move || {
            session_worker_with_transports(session_id, rx, updates, Some(client), transports)
        })
        .expect("spawn attached session worker");
    tx
}

fn send_to_session_worker<F>(
    workers: &mut HashMap<String, Sender<SessionCommand>>,
    session_id: String,
    command: SessionCommand,
    mut spawn: F,
) where
    F: FnMut(String) -> Sender<SessionCommand>,
{
    let worker = workers
        .entry(session_id.clone())
        .or_insert_with(|| spawn(session_id.clone()))
        .clone();
    if let Err(error) = worker.send(command) {
        // A worker can disconnect between the map lookup and send. Replace it
        // and retain the user's message instead of silently dropping it.
        let worker = spawn(session_id.clone());
        workers.insert(session_id, worker.clone());
        let _ = worker.send(error.0);
    }
}

enum WorkerCommand {
    Command(SessionCommand),
    Idle,
    Disconnected,
}

fn next_worker_command(
    commands: &Receiver<SessionCommand>,
    pending: &mut VecDeque<SessionCommand>,
) -> WorkerCommand {
    if let Some(command) = pending.pop_front() {
        return WorkerCommand::Command(command);
    }
    match commands.try_recv() {
        Ok(command) => WorkerCommand::Command(command),
        Err(std::sync::mpsc::TryRecvError::Empty) => WorkerCommand::Idle,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => WorkerCommand::Disconnected,
    }
}

// Existing socket-pair tests need no live transport pool.
#[cfg(test)]
fn session_worker(
    session_id: String,
    commands: Receiver<SessionCommand>,
    updates: UpdateSender,
    initial_client: Option<JcodeClient>,
) {
    session_worker_with_transports(
        session_id,
        commands,
        updates,
        initial_client,
        SessionTransports::default(),
    );
}

fn remote_project_host(project_key: &str) -> Option<&str> {
    let rest = project_key.trim().strip_prefix("ssh://")?;
    let host = rest.split_once('/').map_or(rest, |(host, _)| host).trim();
    (!host.is_empty()).then_some(host)
}

/// Archive sessions on the running daemon(s) BEFORE removing their local disk
/// records (because `jcode-harness-api-server` rejects `archive_session` once
/// `sessions/<id>.json` is already gone), then scrub every local persistence
/// layer and refresh the sidebar catalog.
fn delete_sessions_detached(
    session_ids: Vec<String>,
    project_key: Option<String>,
    updates: UpdateSender,
    transports: SessionTransports,
    refresh_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let home = jcode_home();
    let mut shared_local_client: Option<JcodeClient> = None;
    let mut shared_local_failed = false;
    let mut remote_clients: HashMap<String, Option<JcodeClient>> = HashMap::new();

    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    let mut push_id = |id: String| {
        let trimmed = id.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            unique.push(trimmed.to_owned());
        }
    };
    for id in session_ids {
        push_id(id);
    }

    // Re-discover any disk-, SQLite-, or daemon-resident sessions belonging to
    // the deleted project right before archiving, closing the race where a
    // session existed in the daemon before the UI received its first catalog.
    if let Some(project_key) = project_key.as_deref() {
        if let Some(host) = remote_project_host(project_key) {
            let entry = remote_clients
                .entry(host.to_owned())
                .or_insert_with(|| transports.remote.connect(host).ok());
            if let Some(client) = entry.as_ref()
                && let Ok(listed) = client.list_sessions_limited(500)
            {
                for session in listed {
                    let namespaced = remote::namespace(host, &session.session_id);
                    if session_belongs_to_project(
                        &namespaced,
                        session.working_dir.as_deref(),
                        project_key,
                    ) {
                        push_id(namespaced);
                    }
                }
            }
        } else {
            if let Some(home) = home.as_deref() {
                for id in session_ids_for_project_in(home, project_key) {
                    push_id(id);
                }
            }
            if shared_local_client.is_none() && !shared_local_failed {
                match connect("delete") {
                    Ok(client) => shared_local_client = Some(client),
                    Err(_) => shared_local_failed = true,
                }
            }
            if let Some(client) = shared_local_client.as_ref()
                && let Ok(listed) = client.list_sessions_limited(500)
            {
                for session in listed {
                    if session_belongs_to_project(
                        &session.session_id,
                        session.working_dir.as_deref(),
                        project_key,
                    ) {
                        push_id(session.session_id);
                    }
                }
            }
        }
    }

    for session_id in &unique {
        let Ok(address) = remote::SessionAddress::parse(session_id) else {
            continue;
        };
        let real_id = address.session_id.as_str();
        match address.host {
            Some(host) => {
                let entry = remote_clients
                    .entry(host.clone())
                    .or_insert_with(|| transports.remote.connect(&host).ok());
                if let Some(client) = entry.as_ref() {
                    if let Err(error) = client.archive_session(real_id) {
                        eprintln!(
                            "jcode desktop: remote archive_session({session_id}) failed: {error}"
                        );
                    }
                }
            }
            None => {
                if transports.socket_for(real_id).is_some() {
                    if let Ok(client) = transports.connect_local(real_id, "delete") {
                        let _ = client.archive_session(real_id);
                    }
                } else {
                    if shared_local_client.is_none() && !shared_local_failed {
                        match connect("delete") {
                            Ok(client) => shared_local_client = Some(client),
                            Err(_) => shared_local_failed = true,
                        }
                    }
                    if let Some(client) = shared_local_client.as_ref() {
                        if let Err(error) = client.archive_session(real_id) {
                            eprintln!(
                                "jcode desktop: local archive_session({real_id}) failed: {error}"
                            );
                        }
                    }
                }
            }
        }
    }

    if let Some(home) = home.as_deref() {
        if let Err(error) = delete_session_artifacts_at(home, &unique) {
            eprintln!("jcode desktop: delete_session_artifacts_at failed: {error}");
        }
    }

    refresh_sessions(updates, None, refresh_in_flight);
}

/// Pin or unpin a session that has no live panel. The daemon applies saves to
/// the connection's attached session, so attach briefly, save, and detach
/// again: pinning history must not leave it resident or owned by Desktop.
fn set_saved_detached(
    session_id: String,
    saved: bool,
    updates: UpdateSender,
    transports: SessionTransports,
) {
    let result = (|| -> Result<(), String> {
        let address = remote::SessionAddress::parse(&session_id)?;
        let client = match &address.host {
            Some(host) => transports.remote.connect(host),
            None => transports.connect_local(&address.session_id, "pin"),
        }
        .map_err(|error| error.to_string())?;
        let real_id = address.session_id.as_str();
        client
            .attach_session(real_id)
            .map_err(|error| error.to_string())?;
        let saved_result = client.set_session_saved(real_id, saved, None);
        let _ = client.detach_session(real_id);
        saved_result.map_err(|error| error.to_string())
    })();
    match result {
        Ok(()) => {
            let _ = updates.send(Update::SessionSaved {
                session_id,
                saved,
                label: None,
            });
        }
        Err(error) => {
            let verb = if saved { "pin" } else { "unpin" };
            let _ = updates.send(Update::Status(format!("Could not {verb} session: {error}")));
        }
    }
}

/// One session's dedicated API connection, including an adopted client's reconnect.
fn session_worker_with_transports(
    session_id: String,
    commands: Receiver<SessionCommand>,
    updates: UpdateSender,
    initial_client: Option<JcodeClient>,
    transports: SessionTransports,
) {
    // Keep the shared master alive across this worker's API reconnect, but
    // never after the worker stops. Adoption preserves the creator's owner.
    #[cfg(unix)]
    let mut transport_lease = initial_client
        .as_ref()
        .and_then(JcodeClient::shared_ssh_transport);
    let pinned = transports.socket_for(&session_id).is_some();
    session_worker_loop(
        session_id,
        commands,
        updates,
        initial_client,
        pinned,
        |address| match &address.host {
            Some(host) => {
                let result = transports.remote.connect(host);
                #[cfg(unix)]
                {
                    transport_lease = result
                        .as_ref()
                        .ok()
                        .and_then(JcodeClient::shared_ssh_transport);
                }
                result
            }
            None => transports.connect_local(&address.session_id, "panel"),
        },
    );
}

/// Longest wait between reconnect attempts for a session that keeps failing.
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

fn is_unknown_session(error: &jcode_sdk::Error) -> bool {
    matches!(
        error.kind,
        jcode_sdk::ErrorKind::Harness(jcode_sdk::api::ErrorCode::UnknownSession)
    )
}

/// Exponential backoff for a failing session reconnect.
///
/// Transport failures retry promptly at first so a restarting runtime
/// reconnects fast, then back off to 30 s.
fn next_reconnect_delay(current: Duration, error: &jcode_sdk::Error) -> Duration {
    let unknown_session = is_unknown_session(error);
    let next = if unknown_session {
        current.saturating_mul(4)
    } else {
        current.saturating_mul(2)
    };
    next.min(MAX_RECONNECT_DELAY)
}

/// Log the first few failures, then only occasionally, so a permanently
/// missing session cannot fill the diagnostics log.
fn should_log_reconnect(failed_attempts: u32) -> bool {
    failed_attempts < 3 || failed_attempts.is_power_of_two()
}

#[cfg(test)]
fn session_worker_with_connector(
    session_id: String,
    commands: Receiver<SessionCommand>,
    updates: UpdateSender,
    initial_client: Option<JcodeClient>,
    connector: impl FnMut(&remote::SessionAddress) -> jcode_sdk::Result<JcodeClient>,
) {
    session_worker_loop(
        session_id,
        commands,
        updates,
        initial_client,
        false,
        connector,
    )
}

fn session_worker_loop(
    session_id: String,
    commands: Receiver<SessionCommand>,
    updates: UpdateSender,
    mut initial_client: Option<JcodeClient>,
    pinned: bool,
    mut connector: impl FnMut(&remote::SessionAddress) -> jcode_sdk::Result<JcodeClient>,
) {
    let lost = |reason: String| {
        eprintln!("jcode desktop: session {session_id} lost: {reason}");
        let _ = updates.send(Update::SessionLost {
            session_id: session_id.clone(),
            reason,
        });
    };

    let address = match remote::SessionAddress::parse(&session_id) {
        Ok(address) => address,
        Err(error) => {
            let _ = updates.send(Update::Status(error.clone()));
            lost(error);
            return;
        }
    };
    let real_id = address.session_id.as_str();
    let base_reconnect_delay = if address.host.is_some() {
        Duration::from_secs(2)
    } else {
        Duration::from_millis(300)
    };
    let mut reconnect_delay = base_reconnect_delay;
    let mut failed_attempts: u32 = 0;

    let mut pending = VecDeque::new();
    let mut reported_disconnected_events = false;
    // Survives reconnects: a retry scheduled before a dropped connection
    // fires once the replacement transport is attached.
    let mut turn_retry = jcode_sdk::TurnRetry::new(turn_retry_policy());

    // Reconnect in this same worker. The window and workspace stay resident,
    // and history refreshes the panel after the replacement runtime is ready.
    'reconnect: loop {
        if collect_disconnected_commands(&commands, &mut pending) {
            return;
        }
        let already_attached = initial_client.is_some();
        let client = match initial_client
            .take()
            .map(Ok)
            .unwrap_or_else(|| connector(&address))
        {
            Ok(client) => client,
            Err(error) => {
                if disconnect::report_protocol_failure(&error, &session_id, &updates) {
                    return;
                }
                if should_log_reconnect(failed_attempts) {
                    lost(format!("{error}; reconnecting"));
                }
                if collect_disconnected_commands(&commands, &mut pending) {
                    return;
                }
                failed_attempts = failed_attempts.saturating_add(1);
                match wait_for_reconnect(&commands, &mut pending, reconnect_delay) {
                    ReconnectWait::Stop => return,
                    ReconnectWait::Woken => reconnect_delay = base_reconnect_delay,
                    ReconnectWait::Elapsed => {
                        reconnect_delay = next_reconnect_delay(reconnect_delay, &error);
                    }
                }
                continue;
            }
        };
        let events = client.events(None);
        if !already_attached && let Err(error) = client.attach_session(real_id) {
            if disconnect::report_protocol_failure(&error, &session_id, &updates) {
                return;
            }
            // A live handoff must wait for its exact target. A replacement
            // would silently send queued user input into a different chat.
            if !pinned && is_unknown_session(&error) {
                eprintln!(
                    "jcode desktop: session {session_id} missing on runtime ({error}); requesting replacement"
                );
                let _ = updates.send(Update::SessionMissing {
                    session_id: session_id.clone(),
                    reason: error.to_string(),
                });
                return;
            }
            if should_log_reconnect(failed_attempts) {
                lost(format!("{error}; reconnecting"));
            }
            if collect_disconnected_commands(&commands, &mut pending) {
                return;
            }
            failed_attempts = failed_attempts.saturating_add(1);
            match wait_for_reconnect(&commands, &mut pending, reconnect_delay) {
                ReconnectWait::Stop => return,
                ReconnectWait::Woken => reconnect_delay = base_reconnect_delay,
                ReconnectWait::Elapsed => {
                    reconnect_delay = next_reconnect_delay(reconnect_delay, &error);
                }
            }
            continue;
        }
        reconnect_delay = base_reconnect_delay;
        failed_attempts = 0;
        let _detach = GracefulDetach {
            client: &client,
            session_id: real_id,
            processing: Cell::new(false),
        };
        // Activity from the dead transport must not suppress recovery on its
        // replacement. The new attachment supplies its own live state.
        let mut turn_active = false;
        let mut recovery = recovery::Recovery::default();
        // Acceptance and rejection belong to this transport. A lost ack on
        // the previous connection must not block server-directed recovery.
        // Explicit attachment-mismatch retries already live in `pending`.
        let mut unaccepted_sends = VecDeque::new();
        let mut pending_model: Option<String> = None;
        let mut retry_countdown = None;
        eprintln!("jcode desktop: session {session_id} connected");
        let _ = updates.send(Update::SessionConnected {
            session_id: session_id.clone(),
        });

        let mut history = history::HistoryRecovery::default();
        history.load(&client, &events, real_id, &session_id, &updates);

        // Identity for the panel's status footer: which model and provider are
        // serving this session, and through which credential route. Delivered
        // as a normal event so the panel has one place that absorbs identity,
        // whether it arrives by request (here) or unsolicited (model switches).
        if let Ok(info) = client.get_runtime_info(real_id) {
            let _ = updates.send(Update::Event {
                session_id: session_id.clone(),
                event: ApiEvent::RuntimeInfo {
                    session_id: session_id.clone(),
                    provider: info.provider,
                    model: info.model,
                    routes: info.routes,
                    reasoning_effort: info.reasoning_effort,
                    auth_method: info.auth_method,
                    account_label: info.account_label,
                },
            });
        }

        loop {
            // Establish activity and retry state from the bounded bootstrap
            // batch before dispatching queued input to a possibly busy turn.
            while !history.has_buffered() {
                let command = match next_worker_command(&commands, &mut pending) {
                    WorkerCommand::Command(command) => command,
                    WorkerCommand::Idle => break,
                    // Hot reload drops the old bridge and all of its command
                    // senders. Do not leave one busy event loop behind for
                    // every panel from every retained UI generation.
                    WorkerCommand::Disconnected => return,
                };
                match command {
                    SessionCommand::RefreshRuntime => {
                        if let Ok(info) = client.get_runtime_info(real_id) {
                            let _ = updates.send(Update::Event {
                                session_id: session_id.clone(),
                                event: ApiEvent::RuntimeInfo {
                                    session_id: session_id.clone(),
                                    provider: info.provider,
                                    model: info.model,
                                    routes: info.routes,
                                    reasoning_effort: info.reasoning_effort,
                                    auth_method: info.auth_method,
                                    account_label: info.account_label,
                                },
                            });
                        }
                    }
                    SessionCommand::RefreshModels => {
                        // Really reload the daemon catalog on this session's own
                        // connection, then republish runtime info either way so
                        // any partial success still reaches the pickers.
                        let refresh = client.runtime_command(
                            real_id,
                            jcode_sdk::api::RuntimeCommand::RefreshModelList,
                            Vec::new(),
                        );
                        let mut ok = refresh.is_ok();
                        let mut message = refresh.err().map(|error| error.to_string());
                        let mut model_count = 0usize;
                        match client.get_runtime_info(real_id) {
                            Ok(info) => {
                                let available = info
                                    .routes
                                    .iter()
                                    .filter(|route| route.available)
                                    .count();
                                model_count = if available > 0 {
                                    available
                                } else {
                                    info.routes.len()
                                };
                                let _ = updates.send(Update::Event {
                                    session_id: session_id.clone(),
                                    event: ApiEvent::RuntimeInfo {
                                        session_id: session_id.clone(),
                                        provider: info.provider,
                                        model: info.model,
                                        routes: info.routes,
                                        reasoning_effort: info.reasoning_effort,
                                        auth_method: info.auth_method,
                                        account_label: info.account_label,
                                    },
                                });
                            }
                            Err(error) => {
                                ok = false;
                                if message.is_none() {
                                    message = Some(error.to_string());
                                }
                            }
                        }
                        let _ = updates.send(Update::ModelsRefreshed {
                            session_id: session_id.clone(),
                            ok,
                            model_count,
                            message,
                        });
                    }
                    SessionCommand::TodoState => {
                        let state = client
                            .supports("todo_state")
                            .then(|| client.todo_state(real_id).ok())
                            .flatten();
                        let _ = updates.send(Update::TodoState {
                            session_id: session_id.clone(),
                            state,
                        });
                    }
                    SessionCommand::AckTodoFollowUp(effects) => {
                        if client.supports("todo_state") {
                            let _ = client.ack_todo_follow_up(real_id, effects);
                        }
                    }
                    SessionCommand::AuthChanged(provider) => {
                        // The daemon re-resolves this session's route and
                        // pushes the new catalog and model as ordinary events.
                        if let Err(error) = client.notify_auth_changed(&provider) {
                            let _ = updates.send(Update::CommandFailed {
                                session_id: session_id.clone(),
                                reason: format!(
                                    "Signed in, but this session could not switch to the new account: {error}"
                                ),
                            });
                        }
                    }
                    SessionCommand::Send {
                        client_id,
                        content,
                        images,
                    } => {
                        recovery.supersede();
                        // New input starts its own request and retry budget.
                        if turn_retry.user_sent() == jcode_sdk::RetryDecision::Cancelled {
                            send_retry_phase(&updates, &session_id, String::new());
                        }
                        let retry_content = content.clone();
                        let retry_images = images.clone();
                        // Only one ordinary send can await acceptance. An old
                        // idle event must not let another send overwrite it.
                        let steering = turn_active || !unaccepted_sends.is_empty();
                        let result = if steering {
                            client.soft_interrupt_with_id(
                                real_id,
                                &content,
                                images,
                                true,
                                client_id.as_deref(),
                            )
                        } else {
                            // Collection instructions ride along hidden on every
                            // new turn, read fresh so edits apply immediately.
                            let reminder = collection_reminder(&session_id);
                            client.send_message_with_reminder(
                                real_id,
                                &content,
                                images,
                                reminder.as_deref(),
                                None,
                            )
                        };
                        if let Err(error) = result {
                            // A daemon reload can briefly hand this SDK socket
                            // the state of another legacy subscription. Never
                            // surface that transport mix-up as a failed user
                            // message: replace the connection and retry the
                            // original submission on the correctly attached
                            // session worker.
                            if queue_wrong_session_retry(
                                &error.to_string(),
                                &mut pending,
                                client_id.clone(),
                                retry_content.clone(),
                                retry_images.clone(),
                            ) {
                                lost("session connection changed; reconnecting".into());
                                continue 'reconnect;
                            }
                            if is_unknown_session(&error) {
                                // The session disappeared after attach. Re-queue and
                                // reattach: if persisted on disk, attach reloads it
                                // and replays the prompt; if truly gone, attach emits
                                // SessionMissing so the panel heals in place.
                                pending.push_front(SessionCommand::Send {
                                    client_id,
                                    content: retry_content,
                                    images: retry_images,
                                });
                                continue 'reconnect;
                            }
                            let _ = updates.send(Update::SendFailed {
                                session_id: session_id.clone(),
                                client_id,
                                reason: error.to_string(),
                            });
                        } else {
                            // Steering is acknowledged by the synchronous SDK
                            // reply, not a MessageAccepted stream event. Keeping
                            // it here would replay an already-delivered message
                            // when a later ordinary send gets rejected.
                            if !steering {
                                unaccepted_sends.push_back(SessionCommand::Send {
                                    client_id: client_id.clone(),
                                    content: retry_content,
                                    images: retry_images,
                                });
                            }
                            let _ = updates.send(Update::MessageSubmitted {
                                session_id: session_id.clone(),
                                steering_id: if steering { client_id } else { None },
                            });
                            // Mark active immediately instead of waiting for a
                            // streamed status event, so two rapidly submitted
                            // prompts cannot both take the SendMessage path.
                            turn_active = true;
                            _detach.set_processing(true);
                        }
                    }
                    SessionCommand::Cancel => {
                        recovery.supersede();
                        if turn_retry.user_cancelled() == jcode_sdk::RetryDecision::Cancelled {
                            send_retry_phase(&updates, &session_id, String::new());
                        }
                        if let Err(error) = client.cancel(real_id) {
                            let _ = updates.send(Update::CommandFailed {
                                session_id: session_id.clone(),
                                reason: format!("Could not stop the running turn: {error}. Automatic retries have been cancelled, but the runtime may still be working."),
                            });
                        }
                    }
                    SessionCommand::BackgroundTool => {
                        if let Err(error) = client.background_tool(real_id) {
                            let _ = updates.send(Update::CommandFailed {
                                session_id: session_id.clone(),
                                reason: format!(
                                    "Could not move the running tool to the background: {error}"
                                ),
                            });
                        }
                    }
                    SessionCommand::ForkWithPrompt { prompt, internal } => {
                        let fork = (|| -> jcode_sdk::Result<(SessionInfo, JcodeClient)> {
                            let session = client.fork_session(real_id)?;
                            let child_address = remote::SessionAddress {
                                host: address.host.clone(),
                                session_id: session.session_id.clone(),
                            };
                            let child = connector(&child_address)?;
                            child.attach_session(&session.session_id)?;
                            Ok((address.session_info(session), child))
                        })();
                        match fork {
                            Ok((session, child)) => {
                                let _ = internal.send(Command::ForkedInternal {
                                    session,
                                    client: child,
                                    prompt,
                                });
                            }
                            Err(error) => {
                                let _ = updates.send(Update::CommandFailed {
                                    session_id: session_id.clone(),
                                    reason: format!("Failed to fork session with prompt: {error}"),
                                });
                            }
                        }
                    }
                    SessionCommand::Transfer => match client.transfer_session(real_id) {
                        Ok(session) => {
                            let _ = updates.send(Update::SessionForked {
                                session: address.session_info(session),
                            });
                        }
                        Err(error) => {
                            let _ = updates.send(Update::CommandFailed {
                                session_id: session_id.clone(),
                                reason: format!("Failed to transfer session: {error}"),
                            });
                        }
                    },
                    SessionCommand::Fork => match client.fork_session(real_id) {
                        Ok(session) => {
                            let session = address.session_info(session);
                            let _ = updates.send(Update::SessionForked { session });
                        }
                        Err(error) => {
                            let _ = updates.send(Update::CommandFailed {
                                session_id: session_id.clone(),
                                reason: format!("Failed to fork session: {error}"),
                            });
                        }
                    },
                    SessionCommand::SetModel(model) => {
                        if turn_active || !unaccepted_sends.is_empty() {
                            // The server defers `set_model` until the active
                            // turn releases the agent lock. Sending it now
                            // would block this worker loop for up to the SDK's
                            // 30s request timeout, stalling live stream events
                            // and surfacing a false timeout error even though
                            // the switch succeeds when the turn ends.
                            pending_model = Some(model);
                        } else {
                            pending_model = None;
                            if let Err(error) = client.set_model(real_id, &model) {
                                let _ = updates.send(Update::CommandFailed {
                                    session_id: session_id.clone(),
                                    reason: format!("Failed to switch model: {error}"),
                                });
                            }
                        }
                    }
                    SessionCommand::RuntimeCommand(command, args) => {
                        // Route through the session's own client and native id,
                        // including remote transports, never the local runtime.
                        match client.runtime_command(real_id, command, args) {
                            Ok(mut output) => {
                                output.session_id = session_id.clone();
                                let _ = updates.send(Update::Event {
                                    session_id: session_id.clone(),
                                    event: ApiEvent::RuntimeCommandResult {
                                        session_id: output.session_id,
                                        command: output.command,
                                        data: output.data,
                                        message: output.message,
                                    },
                                });
                            }
                            Err(error) => {
                                let _ = updates.send(Update::CommandFailed {
                                    session_id: session_id.clone(),
                                    reason: format!("Runtime command failed: {error}"),
                                });
                            }
                        }
                    }
                    SessionCommand::Operation(operation) => {
                        if matches!(
                            operation,
                            SessionOperation::Clear
                                | SessionOperation::Rewind(_)
                                | SessionOperation::RewindUndo
                        ) {
                            recovery.supersede();
                            if turn_retry.user_cancelled() == jcode_sdk::RetryDecision::Cancelled {
                                send_retry_phase(&updates, &session_id, String::new());
                            }
                        }
                        // Effort settles the panel's optimistic label either
                        // way, so its outcome is reported rather than only a
                        // failure. The identity broadcast that follows carries
                        // the level the provider actually applied.
                        if let SessionOperation::SetEffort(effort) = &operation {
                            let error = client
                                .set_reasoning_effort(real_id, effort)
                                .err()
                                .map(|error| error.to_string());
                            let _ = updates.send(Update::EffortSettled {
                                session_id: session_id.clone(),
                                effort: effort.clone(),
                                error,
                            });
                            continue;
                        }
                        if let SessionOperation::SetSaved(saved, label) = &operation {
                            match client.set_session_saved(real_id, *saved, label.clone()) {
                                Ok(()) => {
                                    let _ = updates.send(Update::SessionSaved {
                                        session_id: session_id.clone(),
                                        saved: *saved,
                                        label: label.clone(),
                                    });
                                }
                                Err(error) => {
                                    let _ = updates.send(Update::SessionSaveFailed {
                                        session_id: session_id.clone(),
                                        saved: *saved,
                                        error: error.to_string(),
                                    });
                                }
                            }
                            continue;
                        }
                        let result = match operation {
                            SessionOperation::Clear => client.clear(real_id),
                            SessionOperation::Compact => client.compact(real_id).map(|_| ()),
                            SessionOperation::SetEffort(_) | SessionOperation::SetSaved(..) => {
                                Ok(())
                            }
                            SessionOperation::AppletAction {
                                instance,
                                action,
                                state,
                                source_key,
                            } => {
                                client.applet_action(real_id, &instance, action, state, source_key)
                            }
                            SessionOperation::CloseApplet(instance) => {
                                client.close_applet(real_id, &instance)
                            }
                            SessionOperation::Rename(title) => {
                                client.rename_session(real_id, title)
                            }
                            SessionOperation::Rewind(index) => client.rewind(real_id, index),
                            SessionOperation::RewindUndo => client.rewind_undo(real_id),
                        };
                        if let Err(error) = result {
                            let _ = updates.send(Update::CommandFailed {
                                session_id: session_id.clone(),
                                reason: format!("Command failed: {error}"),
                            });
                        }
                    }
                    SessionCommand::Stop => return,
                }
            }

            // Update the visible countdown while waiting, not just when the
            // error arrives. A frozen "in 3s" label looks like a stalled retry.
            if let Some(phase) = retry_countdown_phase(&turn_retry, std::time::Instant::now()) {
                if retry_countdown.as_ref() != Some(&phase) {
                    send_retry_phase(&updates, &session_id, phase.clone());
                    retry_countdown = Some(phase);
                }
            } else {
                retry_countdown = None;
            }

            if !history.has_buffered() && !turn_active && unaccepted_sends.is_empty() {
                if let Some(model) = pending_model.take() {
                    if let Err(error) = client.set_model(real_id, &model) {
                        let _ = updates.send(Update::CommandFailed {
                            session_id: session_id.clone(),
                            reason: format!("Failed to switch model: {error}"),
                        });
                    }
                }
            }

            // A transient turn failure scheduled an automatic continuation.
            // The failed prompt is already in the transcript, so resume the
            // session with a hidden reminder rather than resending it.
            if !history.has_buffered()
                && !turn_active
                && unaccepted_sends.is_empty()
                && turn_retry.take_due(std::time::Instant::now())
            {
                recovery.supersede();
                match client
                    .send_system_reminder(real_id, jcode_sdk::turn_retry::CONTINUATION_REMINDER)
                {
                    Ok(()) => {
                        eprintln!(
                            "jcode desktop: session {session_id} auto-retry {}/{}",
                            turn_retry.attempts(),
                            turn_retry.policy().max_attempts
                        );
                        turn_active = true;
                        _detach.set_processing(true);
                        send_retry_phase(
                            &updates,
                            &session_id,
                            format!(
                                "retrying ({}/{})",
                                turn_retry.attempts(),
                                turn_retry.policy().max_attempts
                            ),
                        );
                    }
                    Err(error) => {
                        eprintln!(
                            "jcode desktop: session {session_id} auto-retry send failed: {error}"
                        );
                        turn_retry.send_failed(std::time::Instant::now());
                    }
                }
            }

            // A failed bootstrap read is not a turn failure. Retry just the
            // read with a bounded budget, leaving commands/events live between
            // attempts instead of silently keeping an empty transcript forever.
            if history.due(std::time::Instant::now()) && !client.is_closed() {
                history.load(&client, &events, real_id, &session_id, &updates);
            }

            let event_wait_started = std::time::Instant::now();
            if let Some((event, covered)) = history.next_event(&events, Duration::from_millis(100))
            {
                reported_disconnected_events = false;
                if recover_async_attachment_mismatch(&event, &mut unaccepted_sends, &mut pending) {
                    lost("session connection changed; reconnecting".into());
                    continue 'reconnect;
                }
                if matches!(
                    event,
                    ApiEvent::Error {
                        code: jcode_sdk::api::ErrorCode::UnknownSession,
                        ..
                    }
                ) {
                    while let Some(submission) = unaccepted_sends.pop_back() {
                        pending.push_front(submission);
                    }
                    continue 'reconnect;
                }
                // The API bridge emits this event immediately before closing its
                // stream when the legacy daemon connection disappears. It is a
                // transport lifecycle notification, not a failed model turn.
                // Reconnect now rather than rendering a scary transcript error
                // and waiting for the socket reader to notice EOF separately.
                if is_daemon_connection_closed(&event) {
                    lost("runtime connection closed; reconnecting".into());
                    break;
                }
                // The API socket broadcasts streaming events for every live
                // session. A busy TUI session must not make a newly-created
                // desktop panel look busy: doing so routes its first prompt
                // through soft_interrupt, where it waits forever because that
                // new session has no active turn to interrupt.
                if event_session_id(&event).is_some_and(|id| id != real_id) {
                    continue;
                }
                if matches!(event, ApiEvent::History { .. }) {
                    history.loaded();
                }
                if let ApiEvent::SessionRecovery {
                    continuation_message,
                    ..
                } = &event
                {
                    // This is the same server-owned directive used by the TUI,
                    // not a guess based on a sidebar's cached crash badge.
                    if recovery.claim(
                        continuation_message,
                        turn_active || !unaccepted_sends.is_empty(),
                    ) {
                        if let Err(error) =
                            client.send_system_reminder(real_id, continuation_message)
                        {
                            recovery.finish_submission();
                            let _ = updates.send(Update::CommandFailed {
                                session_id: session_id.clone(),
                                reason: format!("Failed to continue interrupted work: {error}"),
                            });
                        } else {
                            turn_active = true;
                            _detach.set_processing(true);
                            let _ = updates.send(Update::Event {
                                session_id: session_id.clone(),
                                event: ApiEvent::SessionStatus {
                                    session_id: session_id.clone(),
                                    status: "running".into(),
                                    pending_soft_interrupts: None,
                                },
                            });
                        }
                    }
                    continue;
                }
                if recovery.observe(&event) {
                    // Another client already continued the session. Never
                    // steer a second automatic continuation into that turn.
                    turn_active = true;
                    _detach.set_processing(true);
                    continue;
                }
                if recover_async_busy(&event, &mut unaccepted_sends, &mut pending) {
                    // send_message is fire-and-forget, so its busy rejection
                    // arrives here, not in its Result. Replay the intact prompt
                    // through steering before accepting another composer send.
                    turn_active = true;
                    _detach.set_processing(true);
                    continue;
                }
                if matches!(event, ApiEvent::MessageAccepted { .. }) {
                    unaccepted_sends.pop_front();
                } else if matches!(event, ApiEvent::Error { .. }) {
                    // An unrelated terminal failure must not leave an old
                    // payload eligible for recovery on a later busy error.
                    unaccepted_sends.clear();
                }
                update_turn_activity(&event, &mut turn_active);
                _detach.set_processing(turn_active);
                let retry_decision = if matches!(&event, ApiEvent::SoftInterruptInjected {
                    display_role, content: Some(_), ..
                } if jcode_sdk::api::transcript::confirms_input(display_role.as_deref()))
                {
                    turn_retry.user_sent()
                } else {
                    turn_retry.observe(&event, std::time::Instant::now())
                };
                let retry_failure = match &event {
                    ApiEvent::Error { message, .. }
                        if matches!(
                            retry_decision,
                            jcode_sdk::RetryDecision::GaveUp {
                                exhausted: true,
                                ..
                            }
                        ) =>
                    {
                        Some(message.clone())
                    }
                    _ => None,
                };
                let closes_turn =
                    matches!(event, ApiEvent::Error { .. } | ApiEvent::TurnDone { .. });
                if !covered {
                    let _ = updates.send(Update::Event {
                        session_id: session_id.clone(),
                        event: namespace_event(event, &address),
                    });
                }
                // The panel clears its phase when a turn ends, so announce
                // the pending retry after forwarding the closing event.
                match retry_decision {
                    jcode_sdk::RetryDecision::GaveUp {
                        attempts,
                        exhausted: true,
                    } if attempts > 0 => {
                        send_retry_phase(&updates, &session_id, String::new());
                        let _ = updates.send(Update::CommandFailed {
                            session_id: session_id.clone(),
                            reason: format!("Automatic recovery paused after {attempts} retries. Check the connection or provider account, choose another model if needed, then send a message to continue. Last failure: {}", retry_failure.as_deref().unwrap_or("unknown provider failure")),
                        });
                    }
                    jcode_sdk::RetryDecision::Cancelled => {
                        send_retry_phase(&updates, &session_id, String::new());
                    }
                    _ if closes_turn => {
                        if turn_retry.pending().is_some() {
                            let phase =
                                retry_countdown_phase(&turn_retry, std::time::Instant::now())
                                    .expect("pending retry has a countdown");
                            retry_countdown = Some(phase.clone());
                            send_retry_phase(&updates, &session_id, phase);
                        }
                    }
                    _ => {}
                }
            } else if client.is_closed() {
                if let Some(error) = client.disconnect_reason()
                    && disconnect::report_protocol_failure(&error, &session_id, &updates)
                {
                    return;
                }
                lost("runtime connection closed; reconnecting".into());
                break;
            } else if event_wait_started.elapsed() < Duration::from_millis(10) {
                // `EventStream::next_timeout` also returns `None` when its
                // receiver disconnects. In that case it returns immediately,
                // and an otherwise healthy client can turn this loop into a
                // full-core spin. Keep command latency low while placing a
                // firm ceiling on CPU use until the transport reconnects.
                if !reported_disconnected_events {
                    eprintln!(
                        "jcode desktop: event stream for {session_id} returned immediately; backing off"
                    );
                    reported_disconnected_events = true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        if address.host.is_some() {
            // A reachable SSH server whose API immediately closes should not
            // produce an unbounded rapid reconnect storm either.
            if wait_for_reconnect(&commands, &mut pending, reconnect_delay) == ReconnectWait::Stop {
                return;
            }
        }
    }
}

/// Desktop uses the SDK's shared retry policy. Tests shrink the delays.
fn turn_retry_policy() -> jcode_sdk::RetryPolicy {
    #[cfg(test)]
    if let Some(policy) = TEST_RETRY_POLICY.with(|policy| *policy.borrow()) {
        return policy;
    }
    jcode_sdk::RetryPolicy::default()
}

#[cfg(test)]
thread_local! {
    static TEST_RETRY_POLICY: std::cell::RefCell<Option<jcode_sdk::RetryPolicy>> =
        const { std::cell::RefCell::new(None) };
}

fn retry_countdown_phase(retry: &jcode_sdk::TurnRetry, now: std::time::Instant) -> Option<String> {
    let remaining = retry.pending()?.saturating_duration_since(now);
    let seconds = remaining
        .as_secs()
        .saturating_add(u64::from(remaining.subsec_nanos() > 0))
        .max(1);
    Some(format!(
        "retrying in {seconds}s ({}/{})",
        retry.attempts(),
        retry.policy().max_attempts
    ))
}

/// Surface automatic retry progress in the panel status line. An empty phase
/// clears it.
fn send_retry_phase(updates: &UpdateSender, session_id: &str, phase: String) {
    let _ = updates.send(Update::Event {
        session_id: session_id.to_string(),
        event: ApiEvent::ConnectionPhase {
            session_id: session_id.to_string(),
            phase,
        },
    });
}

fn event_session_id(event: &ApiEvent) -> Option<&str> {
    match event {
        ApiEvent::RuntimeCommandResult { session_id, .. } => Some(session_id),
        ApiEvent::TextDelta { session_id, .. }
        | ApiEvent::ReasoningDelta { session_id, .. }
        | ApiEvent::ReasoningDone { session_id, .. }
        | ApiEvent::ToolStart { session_id, .. }
        | ApiEvent::ToolInputDelta { session_id, .. }
        | ApiEvent::ToolExec { session_id, .. }
        | ApiEvent::ToolDone { session_id, .. }
        | ApiEvent::SidePaneImages { session_id, .. }
        | ApiEvent::SidePanelState { session_id, .. }
        | ApiEvent::AppletState { session_id, .. }
        | ApiEvent::WakeRequested { session_id, .. }
        | ApiEvent::SessionRecovery { session_id, .. }
        | ApiEvent::TokenUsage { session_id, .. }
        | ApiEvent::TurnDone { session_id, .. }
        | ApiEvent::TurnStopped { session_id, .. }
        | ApiEvent::BackgroundProgress { session_id, .. }
        | ApiEvent::PeerUserMessage { session_id, .. }
        | ApiEvent::SoftInterruptInjected { session_id, .. }
        | ApiEvent::MessageAccepted { session_id }
        | ApiEvent::PermissionRequest { session_id, .. }
        | ApiEvent::SessionStatus { session_id, .. }
        | ApiEvent::ConnectionPhase { session_id, .. }
        | ApiEvent::ModelInfo { session_id, .. }
        | ApiEvent::Models { session_id, .. }
        | ApiEvent::RuntimeInfo { session_id, .. }
        | ApiEvent::FileContent { session_id, .. }
        | ApiEvent::Files { session_id, .. }
        | ApiEvent::TextMatches { session_id, .. }
        | ApiEvent::FileStatus { session_id, .. }
        | ApiEvent::Compacted { session_id, .. }
        | ApiEvent::SessionRenamed { session_id, .. }
        | ApiEvent::History { session_id, .. } => Some(session_id),
        _ => None,
    }
}

fn namespace_event(mut event: ApiEvent, address: &remote::SessionAddress) -> ApiEvent {
    if address.host.is_none() {
        return event;
    }
    match &mut event {
        ApiEvent::TextDelta { session_id, .. }
        | ApiEvent::ReasoningDelta { session_id, .. }
        | ApiEvent::ReasoningDone { session_id, .. }
        | ApiEvent::ToolStart { session_id, .. }
        | ApiEvent::ToolInputDelta { session_id, .. }
        | ApiEvent::ToolExec { session_id, .. }
        | ApiEvent::ToolDone { session_id, .. }
        | ApiEvent::SidePaneImages { session_id, .. }
        | ApiEvent::SidePanelState { session_id, .. }
        | ApiEvent::AppletState { session_id, .. }
        | ApiEvent::WakeRequested { session_id, .. }
        | ApiEvent::SessionRecovery { session_id, .. }
        | ApiEvent::TokenUsage { session_id, .. }
        | ApiEvent::TurnDone { session_id, .. }
        | ApiEvent::TurnStopped { session_id, .. }
        | ApiEvent::BackgroundProgress { session_id, .. }
        | ApiEvent::PeerUserMessage { session_id, .. }
        | ApiEvent::SoftInterruptInjected { session_id, .. }
        | ApiEvent::MessageAccepted { session_id }
        | ApiEvent::PermissionRequest { session_id, .. }
        | ApiEvent::SessionStatus { session_id, .. }
        | ApiEvent::ConnectionPhase { session_id, .. }
        | ApiEvent::ModelInfo { session_id, .. }
        | ApiEvent::Models { session_id, .. }
        | ApiEvent::RuntimeInfo { session_id, .. }
        | ApiEvent::FileContent { session_id, .. }
        | ApiEvent::Files { session_id, .. }
        | ApiEvent::TextMatches { session_id, .. }
        | ApiEvent::FileStatus { session_id, .. }
        | ApiEvent::Compacted { session_id, .. }
        | ApiEvent::SessionRenamed { session_id, .. }
        | ApiEvent::History { session_id, .. } => *session_id = address.ui_id(session_id),
        ApiEvent::RuntimeCommandResult { session_id, .. } => {
            *session_id = address.ui_id(session_id);
        }
        ApiEvent::Attached { session } | ApiEvent::SessionForked { session } => {
            session.session_id = address.ui_id(&session.session_id);
        }
        ApiEvent::Sessions { sessions } => {
            for session in sessions {
                session.session_id = address.ui_id(&session.session_id);
            }
        }
        _ => {}
    }
    event
}

fn is_daemon_connection_closed(event: &ApiEvent) -> bool {
    matches!(
        event,
        ApiEvent::Error { message, .. }
            if message.eq_ignore_ascii_case("daemon connection closed")
    )
}

fn is_wrong_session_attachment_error(message: &str) -> bool {
    message.contains("this connection is attached to `")
        && message.contains("; attach to it first or use another connection")
}

fn recover_async_attachment_mismatch(
    event: &ApiEvent,
    unaccepted: &mut VecDeque<SessionCommand>,
    pending: &mut VecDeque<SessionCommand>,
) -> bool {
    let ApiEvent::Error { message, .. } = event else {
        return false;
    };
    if !is_wrong_session_attachment_error(message) {
        return false;
    }
    let Some(submission) = unaccepted.pop_front() else {
        return false;
    };
    pending.push_front(submission);
    true
}

/// Hidden instructions from the collection a session belongs to. Keyed by the
/// desktop session id, which also identifies SSH sessions uniquely. A missing
/// or unreadable store simply sends no reminder.
pub fn collection_reminder(session_id: &str) -> Option<String> {
    jcode_sdk::collections::load()
        .ok()?
        .instructions_for(session_id)
}

fn queue_wrong_session_retry(
    error: &str,
    pending: &mut VecDeque<SessionCommand>,
    client_id: Option<String>,
    content: String,
    images: Vec<(String, String)>,
) -> bool {
    if !is_wrong_session_attachment_error(error) {
        return false;
    }
    pending.push_front(SessionCommand::Send {
        client_id,
        content,
        images,
    });
    true
}

fn is_already_processing_error(message: &str) -> bool {
    message
        .to_ascii_lowercase()
        .contains("already processing a message")
}

fn recover_async_busy(
    event: &ApiEvent,
    unaccepted: &mut VecDeque<SessionCommand>,
    pending: &mut VecDeque<SessionCommand>,
) -> bool {
    if !matches!(event, ApiEvent::Error { message, .. } if is_already_processing_error(message)) {
        return false;
    }
    let Some(submission) = unaccepted.pop_front() else {
        return false;
    };
    pending.push_front(submission);
    true
}

fn update_turn_activity(event: &ApiEvent, turn_active: &mut bool) {
    match event {
        ApiEvent::MessageAccepted { .. }
        | ApiEvent::PeerUserMessage { .. }
        | ApiEvent::SoftInterruptInjected { .. }
        | ApiEvent::TextDelta { .. }
        | ApiEvent::ReasoningDelta { .. }
        | ApiEvent::ToolStart { .. } => *turn_active = true,
        ApiEvent::TurnDone { .. } | ApiEvent::TurnStopped { .. } | ApiEvent::Error { .. } => {
            *turn_active = false
        }
        // `attached` describes the transport, not a model turn. Treating every
        // non-idle status as active routed the first prompt in a fresh desktop
        // panel through `soft_interrupt`; with no turn to interrupt, the prompt
        // stayed queued forever and the panel showed only its local echo.
        ApiEvent::SessionStatus { status, .. }
            if matches!(
                status.as_str(),
                "idle" | "cancelled" | "canceled" | "interrupted" | "crashed" | "error" | "failed"
            ) =>
        {
            *turn_active = false;
        }
        ApiEvent::SessionStatus { status, .. }
            if matches!(
                status.as_str(),
                "generating"
                    | "running"
                    | "processing"
                    | "busy"
                    | "thinking"
                    | "streaming"
                    | "running_tools"
            ) =>
        {
            *turn_active = true;
        }
        _ => {}
    }
}

/// Retain user commands while the self-dev runtime is between processes.
/// Returns true when the panel was closed and the worker should stop.
fn collect_disconnected_commands(
    commands: &Receiver<SessionCommand>,
    pending: &mut VecDeque<SessionCommand>,
) -> bool {
    while let Ok(command) = commands.try_recv() {
        if matches!(command, SessionCommand::Stop) {
            return true;
        }
        pending.push_back(command);
    }
    false
}

/// Outcome of waiting between reconnect attempts.
#[derive(Debug, PartialEq, Eq)]
enum ReconnectWait {
    /// The panel closed; end the worker.
    Stop,
    /// The user acted; retry now with the base delay.
    Woken,
    /// The delay elapsed with nothing to do.
    Elapsed,
}

/// Wait out a reconnect delay, but wake at once on any command.
///
/// Backoff can reach 30 s. A Stop must still end the worker promptly, and a
/// user action (sending a message) is a reason to retry now rather than later.
fn wait_for_reconnect(
    commands: &Receiver<SessionCommand>,
    pending: &mut VecDeque<SessionCommand>,
    delay: Duration,
) -> ReconnectWait {
    match commands.recv_timeout(delay) {
        Ok(SessionCommand::Stop) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            ReconnectWait::Stop
        }
        Ok(command) => {
            pending.push_back(command);
            if collect_disconnected_commands(commands, pending) {
                ReconnectWait::Stop
            } else {
                ReconnectWait::Woken
            }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => ReconnectWait::Elapsed,
    }
}

#[cfg(test)]
#[path = "harness_submission_tests.rs"]
mod submission_tests;

#[cfg(all(test, unix))]
#[path = "harness_remote_tests.rs"]
mod remote_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn todo_progress_counts_completed_over_total() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("todos")).unwrap();
        std::fs::write(
            home.path().join("todos/with.json"),
            r#"[{"content":"a","status":"completed"},{"content":"b","status":"in_progress"},{"content":"c","status":"pending"}]"#,
        )
        .unwrap();
        std::fs::write(home.path().join("todos/empty.json"), "[]").unwrap();
        let session = |id: &str| {
            serde_json::from_value::<SessionInfo>(
                serde_json::json!({"session_id": id, "status": "idle"}),
            )
            .unwrap()
        };
        let progress = todo_progress_in(
            home.path(),
            &[session("with"), session("empty"), session("missing")],
        );
        assert_eq!(progress.len(), 1);
        assert_eq!(progress.get("with"), Some(&(1, 3)));
    }

    #[test]
    fn unknown_session_reconnects_back_off_to_the_cap() {
        let unknown = jcode_sdk::Error::new(
            jcode_sdk::ErrorKind::Harness(jcode_sdk::api::ErrorCode::UnknownSession),
            "gone",
        );
        let transport = jcode_sdk::Error::new(jcode_sdk::ErrorKind::ConnectFailed, "down");
        let base = Duration::from_millis(300);
        assert_eq!(
            next_reconnect_delay(base, &unknown),
            Duration::from_millis(1200)
        );
        assert_eq!(
            next_reconnect_delay(base, &transport),
            Duration::from_millis(600)
        );
        let mut delay = base;
        for _ in 0..20 {
            delay = next_reconnect_delay(delay, &unknown);
        }
        assert_eq!(delay, MAX_RECONNECT_DELAY);
    }

    #[test]
    fn missing_daemon_gets_a_handoff_window_not_a_permanent_veto() {
        let now = std::time::Instant::now();
        let mut missing = None;
        assert!(!daemon_ready_for_revival(&mut missing, false, now));
        let later = now + DAEMON_HANDOFF_GRACE;
        assert!(daemon_ready_for_revival(&mut missing, false, later));
        assert!(daemon_ready_for_revival(&mut missing, true, later));
        assert!(!daemon_ready_for_revival(&mut missing, false, later));
    }

    #[test]
    fn runtime_revive_is_throttled() {
        let now = Instant::now();
        assert!(revive_due(None, now));
        assert!(!revive_due(Some(now), now + Duration::from_millis(500)));
        assert!(revive_due(Some(now), now + RUNTIME_REVIVE_INTERVAL));
    }

    #[test]
    fn jcode_home_env_override_bridges_oiio_home() {
        let resolved = Some(PathBuf::from("/h/.oiio"));
        let os = |s: &str| Some(std::ffi::OsString::from(s));
        // Unset or empty explicit homes: resolved home is exported.
        for (oiio, jcode) in [(None, None), (os(""), None), (None, os(""))] {
            let (key, value) = jcode_home_env_override(oiio, jcode, resolved.clone()).unwrap();
            assert_eq!(key, "JCODE_HOME");
            assert_eq!(PathBuf::from(value), resolved.clone().unwrap());
        }
        // OIIO_HOME alone bridges into JCODE_HOME.
        let (key, value) = jcode_home_env_override(os("/x"), None, resolved.clone()).unwrap();
        assert_eq!(key, "JCODE_HOME");
        assert_eq!(PathBuf::from(value), PathBuf::from("/x"));
        // Explicit JCODE_HOME always wins: no override entry.
        assert!(jcode_home_env_override(None, os("/y"), resolved.clone()).is_none());
        assert!(jcode_home_env_override(os("/x"), os("/y"), resolved.clone()).is_none());
        // Nothing resolved: nothing to export.
        assert!(jcode_home_env_override(None, None, None).is_none());
        // No-auto-update defaults on unless explicitly present.
        assert!(no_auto_update_env_override(None).is_some());
        assert!(no_auto_update_env_override(os("")).is_some());
        assert!(no_auto_update_env_override(os("0")).is_none());
    }

    #[test]
    fn reconnect_logging_thins_out() {
        let logged = (0..1000)
            .filter(|&attempt| should_log_reconnect(attempt))
            .count();
        assert!(logged <= 13, "{logged}");
        assert!(should_log_reconnect(0));
    }

    #[test]
    fn reconnect_wait_wakes_on_commands_and_stops() {
        let (tx, rx) = channel();
        let mut pending = VecDeque::new();
        let started = Instant::now();
        assert_eq!(
            wait_for_reconnect(&rx, &mut pending, Duration::from_millis(20)),
            ReconnectWait::Elapsed
        );
        tx.send(SessionCommand::Cancel).unwrap();
        assert_eq!(
            wait_for_reconnect(&rx, &mut pending, Duration::from_secs(30)),
            ReconnectWait::Woken
        );
        assert_eq!(pending.len(), 1);
        tx.send(SessionCommand::Stop).unwrap();
        assert_eq!(
            wait_for_reconnect(&rx, &mut pending, Duration::from_secs(30)),
            ReconnectWait::Stop
        );
        drop(tx);
        assert_eq!(
            wait_for_reconnect(&rx, &mut pending, Duration::from_secs(30)),
            ReconnectWait::Stop
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    fn runtime_update(session: &str, model: String) -> Update {
        Update::Event {
            session_id: session.into(),
            event: ApiEvent::RuntimeInfo {
                session_id: session.into(),
                provider: None,
                model: Some(model),
                reasoning_effort: None,
                auth_method: None,
                account_label: None,
                routes: Vec::new(),
            },
        }
    }

    #[test]
    fn runtime_mailbox_bounds_payloads_before_any_consumer_runs() {
        let (sender, receiver) = update_channel();
        let (finished, done) = channel();
        let worker = std::thread::spawn(move || {
            for index in 0..2000 {
                for session in ["a", "b"] {
                    sender
                        .send(runtime_update(
                            session,
                            format!("{index}:{}", "x".repeat(16_384)),
                        ))
                        .unwrap();
                }
            }
            finished.send(sender).unwrap();
        });
        // No receiver is polled until the producer has finished: bounded
        // send_blocking would deadlock here, consumer-only coalescing retains
        // about 64 MiB of model strings instead of two final snapshots.
        let sender = done
            .recv_timeout(Duration::from_secs(5))
            .expect("producer must not wait for UI");
        worker.join().unwrap();
        assert_eq!(receiver.len(), 2);
        assert_eq!(sender.queue.lock().unwrap().runtime.len(), 2);
        let retained_model_bytes: usize = sender
            .queue
            .lock()
            .unwrap()
            .pending
            .values()
            .map(|update| match update {
                Update::Event {
                    event:
                        ApiEvent::RuntimeInfo {
                            model: Some(model), ..
                        },
                    ..
                } => model.len(),
                _ => 0,
            })
            .sum();
        // The old unbounded channel retained all 65,553,780 model bytes from
        // this workload. This is payload accounting, not a process-RSS claim.
        assert_eq!(retained_model_bytes, 32_778);
        for session in ["a", "b"] {
            let update = receiver.try_recv().unwrap();
            assert_eq!(runtime_info_session(&update), Some(session));
            assert!(
                matches!(update, Update::Event { event: ApiEvent::RuntimeInfo { model: Some(model), .. }, .. } if model.starts_with("1999:"))
            );
        }
        assert!(sender.queue.lock().unwrap().runtime.is_empty());
        sender.send(runtime_update("a", "new".into())).unwrap();
        assert_eq!(receiver.len(), 1, "draining clears the replacement index");
    }

    #[test]
    fn runtime_mailbox_preserves_delta_and_lifecycle_order() {
        let (sender, receiver) = update_channel();
        sender.send(runtime_update("a", "old-a".into())).unwrap();
        sender.send(Update::Status("delta-1".into())).unwrap();
        sender.send(runtime_update("b", "old-b".into())).unwrap();
        sender.send(Update::Status("delta-2".into())).unwrap();
        sender.send(runtime_update("a", "new-a".into())).unwrap();
        sender
            .send(Update::SessionLost {
                session_id: "a".into(),
                reason: "closed".into(),
            })
            .unwrap();
        sender.send(runtime_update("b", "new-b".into())).unwrap();
        let mut seen = Vec::new();
        while let Ok(update) = receiver.try_recv() {
            seen.push(match update {
                Update::Status(value) => value,
                Update::SessionLost { .. } => "lost-a".into(),
                Update::Event {
                    event:
                        ApiEvent::RuntimeInfo {
                            model: Some(model), ..
                        },
                    ..
                } => model,
                _ => panic!("unexpected update"),
            });
        }
        assert_eq!(seen, ["delta-1", "delta-2", "new-a", "lost-a", "new-b"]);
    }

    #[test]
    fn adjacent_text_and_reasoning_deltas_merge_into_queue_tail() {
        let (sender, receiver) = update_channel();
        let text_delta = |session: &str, text: &str| Update::Event {
            session_id: session.into(),
            event: ApiEvent::TextDelta {
                session_id: session.into(),
                text: text.into(),
                message_id: None,
            },
        };
        let reasoning_delta = |session: &str, text: &str| Update::Event {
            session_id: session.into(),
            event: ApiEvent::ReasoningDelta {
                session_id: session.into(),
                text: text.into(),
            },
        };
        sender.send(text_delta("a", "hel")).unwrap();
        sender.send(text_delta("a", "lo")).unwrap();
        sender.send(text_delta("a", " world")).unwrap();
        sender.send(reasoning_delta("a", "think ")).unwrap();
        sender.send(reasoning_delta("a", "harder")).unwrap();
        // Text run coalesced to one slot, reasoning run to another; the two
        // kinds never merge into each other.
        assert_eq!(receiver.len(), 2);
        match receiver.try_recv().unwrap() {
            Update::Event {
                event: ApiEvent::TextDelta { text, .. },
                ..
            } => assert_eq!(text, "hello world"),
            other => panic!("unexpected update: {other:?}"),
        }
        match receiver.try_recv().unwrap() {
            Update::Event {
                event: ApiEvent::ReasoningDelta { text, .. },
                ..
            } => assert_eq!(text, "think harder"),
            other => panic!("unexpected update: {other:?}"),
        }
    }

    #[test]
    fn deltas_do_not_merge_across_other_events_or_sessions() {
        let (sender, receiver) = update_channel();
        let text_delta = |session: &str, text: &str| Update::Event {
            session_id: session.into(),
            event: ApiEvent::TextDelta {
                session_id: session.into(),
                text: text.into(),
                message_id: None,
            },
        };
        sender.send(text_delta("a", "one")).unwrap();
        // An intervening lifecycle event breaks the run.
        sender
            .send(Update::Event {
                session_id: "a".into(),
                event: ApiEvent::ToolStart {
                    session_id: "a".into(),
                    call_id: "call-1".into(),
                    name: "bash".into(),
                },
            })
            .unwrap();
        sender.send(text_delta("a", "two")).unwrap();
        assert_eq!(receiver.len(), 3);
        // A different session's delta is never merged into this tail, and
        // returning to session a after b does not reach back over b.
        sender.send(text_delta("b", "bee")).unwrap();
        sender.send(text_delta("a", "three")).unwrap();
        assert_eq!(receiver.len(), 5);
        let mut seen = Vec::new();
        while let Ok(update) = receiver.try_recv() {
            seen.push(match update {
                Update::Event {
                    event: ApiEvent::TextDelta { text, .. },
                    ..
                } => text,
                Update::Event {
                    event: ApiEvent::ToolStart { .. },
                    ..
                } => "tool".into(),
                other => panic!("unexpected update: {other:?}"),
            });
        }
        assert_eq!(seen, ["one", "tool", "two", "bee", "three"]);
    }

    #[test]
    fn update_mailbox_wakes_async_receiver_and_drains_after_sender_close() {
        use std::future::Future;
        use std::task::{Context, Poll, Wake, Waker};
        struct WakeCount(std::sync::atomic::AtomicUsize);
        impl Wake for WakeCount {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let (sender, receiver) = update_channel();
        let count = std::sync::Arc::new(WakeCount(std::sync::atomic::AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());
        let mut context = Context::from_waker(&waker);
        let mut receive = std::pin::pin!(receiver.recv());
        assert!(receive.as_mut().poll(&mut context).is_pending());
        sender.send(Update::Status("first".into())).unwrap();
        assert!(count.0.load(std::sync::atomic::Ordering::Relaxed) > 0);
        assert!(
            matches!(receive.as_mut().poll(&mut context), Poll::Ready(Ok(Update::Status(value))) if value == "first")
        );
        sender.send(Update::Status("last".into())).unwrap();
        drop(sender);
        assert!(matches!(receiver.recv_blocking(), Ok(Update::Status(value)) if value == "last"));
        assert!(receiver.recv_blocking().is_err());
    }

    #[test]
    fn update_mailbox_hands_wakeup_to_other_waiting_receiver() {
        use std::future::Future;
        use std::task::{Context, Wake, Waker};
        struct WakeCount(std::sync::atomic::AtomicUsize);
        impl Wake for WakeCount {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let (sender, receiver) = update_channel();
        let other = receiver.clone();
        let a = std::sync::Arc::new(WakeCount(std::sync::atomic::AtomicUsize::new(0)));
        let b = std::sync::Arc::new(WakeCount(std::sync::atomic::AtomicUsize::new(0)));
        let wa = Waker::from(a.clone());
        let wb = Waker::from(b.clone());
        let mut ca = Context::from_waker(&wa);
        let mut cb = Context::from_waker(&wb);
        let mut fa = std::pin::pin!(receiver.recv());
        let mut fb = std::pin::pin!(other.recv());
        assert!(fa.as_mut().poll(&mut ca).is_pending());
        assert!(fb.as_mut().poll(&mut cb).is_pending());
        sender.send(Update::Status("one".into())).unwrap();
        sender.send(Update::Status("two".into())).unwrap();
        if a.0.load(std::sync::atomic::Ordering::Relaxed) > 0 {
            assert!(fa.as_mut().poll(&mut ca).is_ready());
            assert!(b.0.load(std::sync::atomic::Ordering::Relaxed) > 0);
            assert!(fb.as_mut().poll(&mut cb).is_ready());
        } else {
            assert!(b.0.load(std::sync::atomic::Ordering::Relaxed) > 0);
            assert!(fb.as_mut().poll(&mut cb).is_ready());
            assert!(a.0.load(std::sync::atomic::Ordering::Relaxed) > 0);
            assert!(fa.as_mut().poll(&mut ca).is_ready());
        }
    }

    #[test]
    fn update_mailbox_last_receiver_releases_payloads_with_live_sender() {
        let (sender, receiver) = update_channel();
        let second = receiver.clone();
        sender
            .send(Update::Status("retained".repeat(4096)))
            .unwrap();
        drop(receiver);
        assert_eq!(second.len(), 1);
        drop(second);
        let queue = sender.queue.lock().unwrap();
        assert!(queue.pending.is_empty());
        assert!(queue.runtime.is_empty());
        drop(queue);
        assert!(sender.send(Update::Status("after close".into())).is_err());
    }

    #[test]
    fn update_mailbox_concurrent_receiver_drop_clears_queue() {
        let (sender, receiver) = update_channel();
        let second = receiver.clone();
        sender
            .send(runtime_update("a", "retained".repeat(4096)))
            .unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let other_barrier = barrier.clone();
        let worker = std::thread::spawn(move || {
            other_barrier.wait();
            drop(second);
        });
        barrier.wait();
        drop(receiver);
        worker.join().unwrap();
        assert!(sender.queue.lock().unwrap().pending.is_empty());
        assert!(sender.send(Update::Status("after close".into())).is_err());
    }

    #[test]
    fn bounded_bridge_batches_preserve_order_and_leave_backlog_queued() {
        let (updates, receiver) = update_channel();
        let (commands, _command_rx) = channel();
        let bridge = Bridge {
            _lifetime: std::sync::Arc::new(BridgeLifetime(commands.clone())),
            commands,
            updates: receiver,
        };
        for index in 0..1000 {
            updates.try_send(Update::Status(index.to_string())).unwrap();
        }
        assert!(bridge.drain_up_to(0).is_empty());
        assert_eq!(bridge.updates.len(), 1000);
        let mut received = Vec::new();
        while !bridge.updates.is_empty() {
            let batch = bridge.drain_up_to(128);
            assert!(!batch.is_empty() && batch.len() <= 128);
            received.extend(batch.into_iter().map(|update| match update {
                Update::Status(value) => value,
                _ => panic!("unexpected event"),
            }));
        }
        assert_eq!(
            received,
            (0..1000).map(|i| i.to_string()).collect::<Vec<_>>()
        );
        assert!(bridge.drain_up_to(128).is_empty());
        drop(updates);
        assert!(bridge.drain_up_to(128).is_empty());
    }

    #[test]
    fn runtime_info_backlog_collapses_to_newest_per_session_in_order() {
        let (updates, receiver) = update_channel();
        let (commands, _command_rx) = channel();
        let bridge = Bridge {
            _lifetime: std::sync::Arc::new(BridgeLifetime(commands.clone())),
            commands,
            updates: receiver,
        };
        let runtime = |session: &str, model: &str| Update::Event {
            session_id: session.into(),
            event: ApiEvent::RuntimeInfo {
                session_id: session.into(),
                provider: None,
                model: Some(model.into()),
                reasoning_effort: None,
                auth_method: None,
                account_label: None,
                routes: Vec::new(),
            },
        };
        // A usage-update storm: thousands of full catalogs for two panels,
        // interleaved with ordinary updates that must all survive in order.
        for index in 0..5000 {
            updates
                .try_send(runtime("a", &format!("a{index}")))
                .unwrap();
            updates
                .try_send(runtime("b", &format!("b{index}")))
                .unwrap();
            if index % 1000 == 0 {
                updates.try_send(Update::Status(index.to_string())).unwrap();
            }
        }
        // Catalog payloads are already bounded before any consumer runs.
        assert_eq!(bridge.updates.len(), 7);
        let first = bridge.updates.try_recv().unwrap();
        let batch = bridge.extend_batch(vec![first], 127);
        let mut rest = batch;
        while !bridge.updates.is_empty() {
            rest.extend(bridge.drain_up_to(127));
        }
        let describe = |update: &Update| match update {
            Update::Status(value) => format!("status {value}"),
            Update::Event {
                event: ApiEvent::RuntimeInfo { model, .. },
                ..
            } => format!("runtime {}", model.clone().unwrap_or_default()),
            _ => panic!("unexpected update"),
        };
        let seen: Vec<_> = rest.iter().map(describe).collect();
        let runtime_count = seen.iter().filter(|s| s.starts_with("runtime")).count();
        // At most one catalog per session per MAX_SCAN window, never thousands.
        assert!(
            runtime_count <= 6,
            "{runtime_count} catalogs applied: {seen:?}"
        );
        assert!(seen.contains(&"runtime a4999".to_string()));
        assert!(seen.contains(&"runtime b4999".to_string()));
        let statuses: Vec<_> = seen.iter().filter(|s| s.starts_with("status")).collect();
        assert_eq!(
            statuses,
            [
                "status 0",
                "status 1000",
                "status 2000",
                "status 3000",
                "status 4000"
            ]
        );
        // The last catalogs follow every status update that preceded them.
        let last_status = seen.iter().rposition(|s| s.starts_with("status")).unwrap();
        let last_a = seen.iter().rposition(|s| s == "runtime a4999").unwrap();
        assert!(last_a > last_status);
    }

    pub(super) fn session_info(id: &str) -> SessionInfo {
        SessionInfo {
            user_connected: false,
            session_id: id.into(),
            working_dir: None,
            title: None,
            status: "idle".into(),
            transcript_bytes: None,
            saved: false,
            updated_at_ms: None,
            last_active_at_ms: None,
            archived: false,
            archived_at_ms: None,
            save_label: None,
            parent_session_id: None,
            agent_label: None,
            swarm_status: None,
            edit_stats: None,
        }
    }

    #[test]
    fn sdk_connection_presence_survives_lifecycle_enrichment() {
        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join("sessions");
        std::fs::create_dir_all(&directory).unwrap();
        for id in ["connected", "loaded-history", "disk-only"] {
            std::fs::write(
                directory.join(format!("{id}.json")),
                serde_json::json!({
                    "title": id,
                    "status": "Active",
                    "last_pid": std::process::id(),
                })
                .to_string(),
            )
            .unwrap();
        }

        // Exercise both compatibility disk enrichment and the authoritative
        // full-page path. A daemon-owned history record is not a user client.
        for full_page in [false, true] {
            let mut connected = session_info("connected");
            connected.user_connected = true;
            let mut sessions = vec![connected, session_info("loaded-history")];
            if full_page {
                for index in sessions.len()..MAX_PERSISTED_SIDEBAR_SESSIONS {
                    sessions.push(session_info(&format!("filler-{index}")));
                }
            }
            let merged = merge_persisted_sessions(sessions, Some(home.path()));
            let connected = merged
                .iter()
                .find(|entry| entry.session_id == "connected")
                .unwrap();
            assert!(connected.user_connected);
            assert_eq!(connected.status, "active");
            let history = merged
                .iter()
                .find(|entry| entry.session_id == "loaded-history")
                .unwrap();
            assert!(!history.user_connected);
            assert_eq!(history.status, "active");
            if !full_page {
                let disk = merged
                    .iter()
                    .find(|entry| entry.session_id == "disk-only")
                    .unwrap();
                assert!(!disk.user_connected);
                assert_eq!(disk.status, "active");
            }
        }
    }

    #[test]
    fn persisted_status_handles_unit_and_detail_variants() {
        assert_eq!(
            persisted_session_status(&serde_json::json!("Closed")),
            "closed"
        );
        assert_eq!(
            persisted_session_status(&serde_json::json!({
                "Crashed": { "message": "process exited" }
            })),
            "crashed"
        );
        assert_eq!(persisted_session_status(&serde_json::json!(null)), "idle");
    }

    #[test]
    fn active_record_with_dead_owner_is_reported_as_crashed() {
        let record = |last_pid| PersistedSession {
            working_dir: None,
            title: None,
            custom_title: None,
            saved: false,
            save_label: None,
            status: serde_json::json!("Active"),
            last_pid,
            model: None,
            provider_key: None,
            reasoning_effort: None,
        };
        // A pid beyond the kernel's pid_max can never be alive.
        assert_eq!(record(Some(u32::MAX - 1)).lifecycle_status(), "crashed");
        assert_eq!(
            record(Some(std::process::id())).lifecycle_status(),
            "active"
        );
        assert_eq!(record(None).lifecycle_status(), "active");
    }

    #[test]
    fn session_recency_uses_timestamp_from_modern_and_legacy_ids() {
        assert_eq!(
            session_recency_ms("session_wolf_1787082160300_cab86a9cb334fa3f"),
            Some(1_787_082_160_300)
        );
        assert_eq!(
            session_recency_ms("session_1768160401354_2233921634250370970"),
            Some(1_768_160_401_354)
        );
        assert_eq!(session_recency_ms("legacy-name"), None);
    }

    #[test]
    fn persisted_sessions_fill_sidebar_in_last_interaction_order_without_duplicates_or_archives() {
        let home = std::env::temp_dir().join(format!(
            "jcode-desktop-sessions-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sessions_dir = home.join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("older.json"),
            r#"{"working_dir":"/old","title":"Old title"}"#,
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(
            sessions_dir.join("newer.json"),
            r#"{"working_dir":"/new","title":"Generated","custom_title":"Latest title"}"#,
        )
        .unwrap();
        std::fs::write(sessions_dir.join("archived.json"), r#"{"title":"Hidden"}"#).unwrap();
        std::fs::write(sessions_dir.join("malformed.json"), "not json").unwrap();
        std::fs::write(
            home.join("sdk-archive.json"),
            r#"{"sessions":{"archived":123}}"#,
        )
        .unwrap();

        let merged = merge_persisted_sessions(vec![session_info("older")], Some(&home));
        let ids = merged
            .iter()
            .map(|session| session.session_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["older", "newer"]);
        assert_eq!(merged[1].title.as_deref(), Some("Latest title"));
        assert_eq!(merged[1].working_dir.as_deref(), Some("/new"));
        assert!(merged[1].transcript_bytes.is_some());

        // Interacting with an older-created session rewrites its transcript and
        // should move it ahead of sessions created later.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(
            sessions_dir.join("older.json"),
            r#"{"working_dir":"/old","title":"Old title","messages":[]}"#,
        )
        .unwrap();
        let merged = merge_persisted_sessions(Vec::new(), Some(&home));
        let ids = merged
            .iter()
            .map(|session| session.session_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["newer", "older"]);

        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn persisted_sidebar_bounds_transcript_parsing_to_recent_sessions() {
        let home = std::env::temp_dir().join(format!(
            "jcode-desktop-bounded-sessions-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sessions_dir = home.join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        for index in 0..MAX_PERSISTED_SIDEBAR_SESSIONS + 20 {
            std::fs::write(
                sessions_dir.join(format!("session-{index:03}.json")),
                format!(r#"{{"title":"Session {index}"}}"#),
            )
            .unwrap();
        }

        let merged = merge_persisted_sessions(Vec::new(), Some(&home));
        assert_eq!(merged.len(), MAX_PERSISTED_SIDEBAR_SESSIONS);

        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn persisted_sidebar_reads_large_transcript_metadata_from_file_edges() {
        let path = std::env::temp_dir().join(format!(
            "jcode-desktop-large-session-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let padding = "x".repeat(SIDEBAR_METADATA_WINDOW * 3);
        let document = format!(
            r#"{{"title":"Quick title","messages":[{{"text":"{padding}"}}],"working_dir":"/large/project"}}"#
        );
        std::fs::write(&path, &document).unwrap();

        let record = read_persisted_session(&path, document.len() as u64).unwrap();
        assert_eq!(record.title.as_deref(), Some("Quick title"));
        assert_eq!(record.working_dir.as_deref(), Some("/large/project"));

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn persisted_sidebar_uses_tui_todo_title_for_live_sessions() {
        let home = std::env::temp_dir().join(format!(
            "jcode-desktop-todo-title-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(home.join("todos")).unwrap();
        std::fs::write(
            home.join("todos/live.json"),
            r#"[{"content":"Fallback item","status":"in_progress","group":"Sidebar performance"}]"#,
        )
        .unwrap();
        let mut live = session_info("live");
        live.title = None;

        let merged = merge_persisted_sessions(vec![live], Some(&home));
        assert_eq!(merged[0].title.as_deref(), Some("Sidebar performance"));

        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn full_api_page_is_ready_without_scanning_persisted_transcripts() {
        let home = std::env::temp_dir().join(format!(
            "jcode-desktop-api-page-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sessions_dir = home.join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("disk-only.json"),
            r#"{"title":"Must not delay the API page"}"#,
        )
        .unwrap();

        let api_sessions = (0..MAX_PERSISTED_SIDEBAR_SESSIONS)
            .map(|index| session_info(&format!("api-{index:03}")))
            .collect::<Vec<_>>();
        let merged = merge_persisted_sessions(api_sessions, Some(&home));

        assert_eq!(merged.len(), MAX_PERSISTED_SIDEBAR_SESSIONS);
        assert_eq!(merged[0].session_id, "api-099");
        assert_eq!(merged.last().unwrap().session_id, "api-000");
        assert!(
            merged
                .iter()
                .all(|session| session.session_id != "disk-only")
        );

        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn daemon_connection_closed_is_a_transport_event() {
        let event = ApiEvent::Error {
            code: jcode_sdk::api::ErrorCode::Internal,
            message: "daemon connection closed".into(),
        };
        assert!(is_daemon_connection_closed(&event));
    }

    #[test]
    fn wrong_session_attachment_is_retried_as_a_transport_failure() {
        let mismatch = "this connection is attached to `session_old`, not `session_new`; attach to it first or use another connection";
        let images = vec![("image/png".into(), "payload".into())];
        let mut pending = VecDeque::new();
        assert!(queue_wrong_session_retry(
            mismatch,
            &mut pending,
            Some("correlation".into()),
            "original prompt".into(),
            images.clone(),
        ));
        let Some(SessionCommand::Send {
            client_id,
            content,
            images: queued_images,
        }) = pending.pop_front()
        else {
            panic!("original send was not queued for retry");
        };
        assert_eq!(client_id.as_deref(), Some("correlation"));
        assert_eq!(content, "original prompt");
        assert_eq!(queued_images, images);

        assert!(!queue_wrong_session_retry(
            "ordinary provider error",
            &mut pending,
            None,
            "must not retry".into(),
            Vec::new(),
        ));
        assert!(pending.is_empty());
    }

    #[test]
    fn asynchronous_attachment_error_replays_the_unaccepted_prompt() {
        let event = ApiEvent::Error {
            code: jcode_sdk::api::ErrorCode::UnknownSession,
            message: "this connection is attached to `old`, not `wanted`; attach to it first or use another connection".into(),
        };
        let images = vec![("image/png".into(), "payload".into())];
        let mut unaccepted = VecDeque::from([SessionCommand::Send {
            client_id: None,
            content: "hi".into(),
            images: images.clone(),
        }]);
        let mut pending = VecDeque::new();

        assert!(recover_async_attachment_mismatch(
            &event,
            &mut unaccepted,
            &mut pending
        ));
        assert!(unaccepted.is_empty());
        assert!(matches!(
            pending.pop_front(),
            Some(SessionCommand::Send { content, images: queued, .. })
                if content == "hi" && queued == images
        ));
    }

    #[test]
    fn session_event_identity_prevents_cross_session_activity() {
        let event = ApiEvent::SessionStatus {
            session_id: "other-session".into(),
            status: "generating".into(),
            pending_soft_interrupts: None,
        };
        assert_eq!(event_session_id(&event), Some("other-session"));
        assert_ne!(event_session_id(&event), Some("this-session"));
    }

    /// Opt-in acceptance check against the real local runtime and configured
    /// model. Run with `cargo test live_prompt_round_trip -- --ignored`.
    #[test]
    #[ignore = "requires a configured model and makes a real model request"]
    fn live_prompt_round_trip() {
        let bridge = spawn();
        bridge.send(Command::CreateSession {
            working_dir: None,
            request_id: None,
        });

        let deadline = Instant::now() + Duration::from_secs(120);
        let (session_id, mut attached) = loop {
            assert!(
                Instant::now() < deadline,
                "runtime did not create a session"
            );
            let updates = bridge.drain();
            if let Some(session_id) = updates.iter().find_map(|update| match update {
                Update::SessionCreated { session, .. } => Some(session.session_id.clone()),
                _ => None,
            }) {
                let attached = updates.iter().any(|update| {
                    matches!(update, Update::SessionConnected { session_id: connected } if connected == &session_id)
                });
                break (session_id, attached);
            }
            std::thread::sleep(Duration::from_millis(50));
        };

        bridge.send(Command::Watch {
            session_id: session_id.clone(),
        });

        // Match the real UI: the panel is ready when its dedicated worker has
        // attached. SessionStatus wording belongs to the daemon and has changed
        // over time, while SessionConnected is the bridge's public readiness
        // signal.
        while !attached {
            assert!(
                Instant::now() < deadline,
                "panel never reached attached status"
            );
            attached = bridge.drain().into_iter().any(
                |update| matches!(update, Update::SessionConnected { session_id: ref connected } if connected == &session_id),
            );
            if !attached {
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        bridge.send(Command::Send {
            session_id: session_id.clone(),
            client_id: None,
            content: "Reply with exactly JCODE_DESKTOP_OK and nothing else.".into(),
            images: Vec::new(),
        });

        let mut accepted = false;
        loop {
            assert!(
                Instant::now() < deadline,
                "runtime never accepted the submitted prompt"
            );
            for update in bridge.drain() {
                match update {
                    Update::MessageSubmitted {
                        session_id: event_session,
                        ..
                    } if event_session == session_id => accepted = true,
                    Update::SendFailed {
                        session_id: event_session,
                        reason,
                        ..
                    } if event_session == session_id => panic!("send failed: {reason}"),
                    _ => {}
                }
            }
            if accepted {
                bridge.send(Command::Cancel {
                    session_id: session_id.clone(),
                });
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn sending_without_a_watched_worker_starts_one_and_delivers() {
        let mut workers = HashMap::new();
        let (tx, rx) = channel();
        send_to_session_worker(
            &mut workers,
            "new-session".into(),
            SessionCommand::Send {
                client_id: None,
                content: "hello".into(),
                images: vec![],
            },
            |_| tx.clone(),
        );

        assert!(workers.contains_key("new-session"));
        assert!(matches!(
            rx.recv_timeout(Duration::from_millis(100)),
            Ok(SessionCommand::Send { content, .. }) if content == "hello"
        ));
    }

    #[test]
    fn sending_to_a_disconnected_worker_restarts_it_without_losing_the_message() {
        let mut workers = HashMap::new();
        let (stale_tx, stale_rx) = channel();
        drop(stale_rx);
        workers.insert("stale-session".into(), stale_tx);
        let (replacement_tx, replacement_rx) = channel();
        let mut starts = 0;

        send_to_session_worker(
            &mut workers,
            "stale-session".into(),
            SessionCommand::Send {
                client_id: None,
                content: "do not drop me".into(),
                images: vec![],
            },
            |_| {
                starts += 1;
                replacement_tx.clone()
            },
        );

        assert_eq!(starts, 1);
        assert!(matches!(
            replacement_rx.recv_timeout(Duration::from_millis(100)),
            Ok(SessionCommand::Send { content, .. }) if content == "do not drop me"
        ));
    }

    #[test]
    fn messages_are_retained_while_the_runtime_is_disconnected() {
        let (tx, rx) = channel();
        tx.send(SessionCommand::Send {
            client_id: None,
            content: "hi".into(),
            images: vec![("image/png".into(), "cG5n".into())],
        })
        .unwrap();
        tx.send(SessionCommand::Cancel).unwrap();
        let mut pending = VecDeque::new();

        assert!(!collect_disconnected_commands(&rx, &mut pending));
        assert_eq!(pending.len(), 2);
        assert!(matches!(
            pending.pop_front(),
            Some(SessionCommand::Send { content, images, .. })
                if content == "hi" && images == [("image/png".into(), "cG5n".into())]
        ));
        assert!(matches!(pending.pop_front(), Some(SessionCommand::Cancel)));
    }

    #[test]
    fn closing_a_disconnected_panel_stops_its_worker() {
        let (tx, rx) = channel();
        tx.send(SessionCommand::Stop).unwrap();
        let mut pending = VecDeque::new();

        assert!(collect_disconnected_commands(&rx, &mut pending));
        assert!(pending.is_empty());
    }

    #[test]
    fn active_worker_observes_command_channel_disconnect_after_pending_work() {
        let (tx, rx) = channel();
        let mut pending = VecDeque::from([SessionCommand::Cancel]);
        drop(tx);

        assert!(matches!(
            next_worker_command(&rx, &mut pending),
            WorkerCommand::Command(SessionCommand::Cancel)
        ));
        assert!(matches!(
            next_worker_command(&rx, &mut pending),
            WorkerCommand::Disconnected
        ));
    }

    #[test]
    fn turn_activity_tracks_acceptance_completion_and_session_status() {
        let mut active = false;
        update_turn_activity(
            &ApiEvent::SessionStatus {
                session_id: "s1".into(),
                status: "attached".into(),
                pending_soft_interrupts: None,
            },
            &mut active,
        );
        assert!(!active, "attaching an idle session is not an active turn");

        update_turn_activity(
            &ApiEvent::MessageAccepted {
                session_id: "s1".into(),
            },
            &mut active,
        );
        assert!(active);

        update_turn_activity(
            &ApiEvent::SessionStatus {
                session_id: "s1".into(),
                status: "idle".into(),
                pending_soft_interrupts: None,
            },
            &mut active,
        );
        assert!(!active);
    }

    #[test]
    fn completed_worker_can_detach_without_waiting_for_idle_status() {
        let mut active = true;
        update_turn_activity(
            &crate::synthetic_turn_done("s1"),
            &mut active,
        );
        assert!(!active);
        assert!(should_detach_on_drop(active));

        // A later turn must restore interruption detection.
        update_turn_activity(
            &ApiEvent::MessageAccepted {
                session_id: "s1".into(),
            },
            &mut active,
        );
        assert!(!should_detach_on_drop(active));
    }

    #[test]
    fn streaming_worker_disconnect_keeps_crash_detection_armed() {
        assert!(!should_detach_on_drop(true));
        assert!(should_detach_on_drop(false));
    }

    #[test]
    fn active_turn_race_error_is_recognized_for_interrupt_retry() {
        assert!(is_already_processing_error("Already processing a message"));
        assert!(is_already_processing_error(
            "request failed: ALREADY PROCESSING A MESSAGE"
        ));
        assert!(!is_already_processing_error("daemon connection closed"));
    }

    #[test]
    fn observer_activity_and_reconnect_status_control_worker_steering() {
        let mut active = false;
        update_turn_activity(
            &ApiEvent::TextDelta {
                message_id: None,
                session_id: "s1".into(),
                text: "observed".into(),
            },
            &mut active,
        );
        assert!(active);
        for status in ["idle", "cancelled", "canceled"] {
            update_turn_activity(
                &ApiEvent::SessionStatus {
                    session_id: "s1".into(),
                    status: "processing".into(),
                    pending_soft_interrupts: None,
                },
                &mut active,
            );
            assert!(active);
            update_turn_activity(
                &ApiEvent::SessionStatus {
                    session_id: "s1".into(),
                    status: "attached".into(),
                    pending_soft_interrupts: None,
                },
                &mut active,
            );
            assert!(active, "transport notification must not change steering");
            update_turn_activity(
                &ApiEvent::SessionStatus {
                    session_id: "s1".into(),
                    status: status.into(),
                    pending_soft_interrupts: None,
                },
                &mut active,
            );
            assert!(!active);
        }
    }
}

#[cfg(test)]
mod side_panel_routing_tests {
    use super::*;

    #[test]
    fn side_panel_events_keep_remote_session_namespace_and_content() {
        let address = remote::SessionAddress::parse("ssh://example/session_one").unwrap();
        let snapshot = jcode_sdk::SidePanelSnapshot {
            focus_revision: 7,
            focused_page_id: Some("notes".into()),
            pages: vec![jcode_sdk::SidePanelPage {
                id: "notes".into(),
                content: "# Remote PDF".into(),
                format: jcode_sdk::SidePanelPageFormat::Pdf,
                pdf_data: Some("JVBERi0xLjcK".into()),
                file_path: "/remote-only/report.pdf".into(),
                ..Default::default()
            }],
        };
        let event = namespace_event(
            ApiEvent::SidePanelState {
                session_id: "session_one".into(),
                snapshot: snapshot.clone(),
            },
            &address,
        );
        assert_eq!(event_session_id(&event), Some("ssh://example/session_one"));
        match event {
            ApiEvent::SidePanelState {
                snapshot: actual, ..
            } => assert_eq!(actual, snapshot),
            _ => panic!("wrong event"),
        }
    }
}

#[cfg(test)]
mod stop_reason_routing_tests {
    use super::*;

    #[test]
    fn legacy_abnormal_statuses_settle_worker_activity() {
        for status in [
            "cancelled",
            "canceled",
            "interrupted",
            "crashed",
            "error",
            "failed",
        ] {
            let mut active = true;
            update_turn_activity(
                &ApiEvent::SessionStatus {
                    session_id: "legacy".into(),
                    status: status.into(),
                    pending_soft_interrupts: None,
                },
                &mut active,
            );
            assert!(!active, "{status}");
        }
    }

    fn stop(reason: jcode_sdk::TurnStopReason) -> ApiEvent {
        ApiEvent::TurnStopped {
            session_id: "session_one".into(),
            reason,
            message: "Provider stopped the response".into(),
            provider_stop_reason: Some("content_filter".into()),
        }
    }

    #[test]
    fn stopped_events_preserve_details_and_route_to_local_or_remote_session() {
        for (address, expected_session) in [
            ("session_one", "session_one"),
            ("ssh://example/session_one", "ssh://example/session_one"),
        ] {
            let address = remote::SessionAddress::parse(address).unwrap();
            for reason in [
                jcode_sdk::TurnStopReason::Interrupted,
                jcode_sdk::TurnStopReason::Failure,
                jcode_sdk::TurnStopReason::Crash,
                jcode_sdk::TurnStopReason::ProviderGuardrail,
                jcode_sdk::TurnStopReason::LimitReached,
                jcode_sdk::TurnStopReason::Unknown,
            ] {
                let original = stop(reason);
                assert_eq!(event_session_id(&original), Some("session_one"));
                let routed = namespace_event(original, &address);
                assert_eq!(event_session_id(&routed), Some(expected_session));
                match routed {
                    ApiEvent::TurnStopped {
                        reason: actual_reason,
                        message,
                        provider_stop_reason,
                        ..
                    } => {
                        assert_eq!(actual_reason, reason);
                        assert_eq!(message, "Provider stopped the response");
                        assert_eq!(provider_stop_reason.as_deref(), Some("content_filter"));
                    }
                    _ => panic!("routing changed the stop event type"),
                }
            }
        }
    }

    #[test]
    fn every_stop_reason_settles_worker_activity_without_waiting_for_done_or_idle() {
        for reason in [
            jcode_sdk::TurnStopReason::Interrupted,
            jcode_sdk::TurnStopReason::Failure,
            jcode_sdk::TurnStopReason::Crash,
            jcode_sdk::TurnStopReason::ProviderGuardrail,
            jcode_sdk::TurnStopReason::LimitReached,
            jcode_sdk::TurnStopReason::Unknown,
        ] {
            for initially_active in [false, true] {
                let mut active = initially_active;
                update_turn_activity(&stop(reason), &mut active);
                assert!(!active, "{reason:?}");
                assert!(should_detach_on_drop(active));
                update_turn_activity(&stop(reason), &mut active);
                update_turn_activity(
                    &ApiEvent::SessionStatus {
                        session_id: "session_one".into(),
                        status: "attached".into(),
                        pending_soft_interrupts: None,
                    },
                    &mut active,
                );
                assert!(
                    !active,
                    "a replay or transport attach cannot revive the turn"
                );
                update_turn_activity(
                    &ApiEvent::MessageAccepted {
                        session_id: "session_one".into(),
                    },
                    &mut active,
                );
                assert!(active, "a new accepted turn must restore steering");
                assert!(!should_detach_on_drop(active));
            }
        }
    }
}

#[cfg(test)]
mod project_delete_tests {
    use super::*;

    #[test]
    fn project_matching_covers_git_roots_worktrees_subdirs_and_remotes() {
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let repo = base.join("repo");
        let sub = repo.join("crates").join("ui");
        let worktree = base.join("repo-wt");
        let nested_repo = base.join("outer").join("nested");
        std::fs::create_dir_all(repo.join(".git/worktrees/wt")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(nested_repo.join(".git")).unwrap();
        std::fs::write(
            repo.join(".git/worktrees/wt/commondir"),
            "../..\n",
        )
        .unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", repo.join(".git/worktrees/wt").display()),
        )
        .unwrap();

        let repo_key = repo.to_string_lossy().into_owned();
        let sub_str = sub.to_string_lossy().into_owned();
        let wt_str = worktree.to_string_lossy().into_owned();
        let outer_key = base.join("outer").to_string_lossy().into_owned();
        let nested_str = nested_repo.to_string_lossy().into_owned();

        assert!(session_belongs_to_project("s1", Some(&repo_key), &repo_key));
        assert!(session_belongs_to_project("s2", Some(&sub_str), &repo_key));
        assert!(session_belongs_to_project("s3", Some(&wt_str), &repo_key));
        // A nested standalone repository must not be attributed to its outer folder.
        assert!(!session_belongs_to_project(
            "s4",
            Some(&nested_str),
            &outer_key
        ));
        // Removed directory fallback still matches subdirectories.
        let missing_root = base.join("deleted-proj");
        let missing_sub = missing_root.join("child");
        assert!(session_belongs_to_project(
            "s5",
            Some(&missing_sub.to_string_lossy()),
            &missing_root.to_string_lossy()
        ));
        // Remote projects match their ssh:// key and never match local paths.
        assert!(session_belongs_to_project(
            "ssh://devbox/session_1",
            Some("/srv/app/"),
            "ssh://devbox/srv/app"
        ));
        assert!(!session_belongs_to_project(
            "ssh://devbox/session_1",
            Some("/srv/app"),
            "/srv/app"
        ));
    }

    #[test]
    fn session_ids_for_project_and_delete_artifacts_prevent_resurrection() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("jcode-home");
        let repo = std::fs::canonicalize(temp.path()).unwrap().join("proj");
        let sub = repo.join("sub");
        let other = std::fs::canonicalize(temp.path()).unwrap().join("other");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::fs::create_dir_all(home.join("todos")).unwrap();
        std::fs::create_dir_all(home.join("side_panel")).unwrap();
        std::fs::create_dir_all(home.join("session_leases")).unwrap();
        std::fs::create_dir_all(home.join("active_pids")).unwrap();
        std::fs::create_dir_all(home.join("streaming_pids")).unwrap();
        std::fs::create_dir_all(home.join("internal_pids")).unwrap();

        let repo_str = repo.to_string_lossy().into_owned();
        let sub_str = sub.to_string_lossy().into_owned();
        let other_str = other.to_string_lossy().into_owned();

        // Write transcript for s_disk (in subdir of repo) and s_keep (in other).
        std::fs::write(
            home.join("sessions/s_disk.json"),
            serde_json::json!({"working_dir": sub_str, "title": "Disk session"}).to_string(),
        )
        .unwrap();
        std::fs::write(home.join("sessions/s_disk.bak"), "backup").unwrap();
        std::fs::write(home.join("todos/s_disk.json"), "[]").unwrap();
        std::fs::write(home.join("side_panel/s_disk-notes.md"), "note").unwrap();
        std::fs::write(home.join("session_leases/s_disk.json"), "{}").unwrap();
        std::fs::write(home.join("active_pids/s_disk"), "1234").unwrap();
        std::fs::write(home.join("streaming_pids/s_disk"), "1234").unwrap();
        std::fs::write(home.join("internal_pids/s_disk"), "").unwrap();

        std::fs::write(
            home.join("sessions/s_keep.json"),
            serde_json::json!({"working_dir": other_str, "title": "Keep"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join("sdk-archive.json"),
            r#"{"sessions":{"already":1},"archive_after_days":30}"#,
        )
        .unwrap();

        // Populate SQLite recent_sessions with both s_disk and an index-only ghost s_index_only.
        for (session_id, working_dir, updated_at_ms) in [
            ("s_disk", sub_str.clone(), 10),
            ("s_index_only", repo_str.clone(), 20),
            ("s_keep", other_str.clone(), 30),
        ] {
            jcode_base::recent_session_index::upsert_at(
                &home,
                &jcode_base::recent_session_index::RecentSessionMetadata {
                    session_id: session_id.into(),
                    working_dir: Some(working_dir),
                    generated_title: None,
                    custom_title: None,
                    todo_title: None,
                    saved: false,
                    save_label: None,
                    updated_at_ms,
                    last_active_at_ms: None,
                },
            )
            .unwrap();
        }

        let found = session_ids_for_project_in(&home, &repo_str);
        assert_eq!(found, vec!["s_disk".to_string(), "s_index_only".to_string()]);

        delete_session_artifacts_at(&home, &found).unwrap();

        assert!(!home.join("sessions/s_disk.json").exists());
        assert!(!home.join("sessions/s_disk.bak").exists());
        assert!(!home.join("todos/s_disk.json").exists());
        assert!(!home.join("side_panel/s_disk-notes.md").exists());
        assert!(!home.join("session_leases/s_disk.json").exists());
        assert!(!home.join("active_pids/s_disk").exists());
        assert!(!home.join("streaming_pids/s_disk").exists());
        assert!(!home.join("internal_pids/s_disk").exists());
        assert!(home.join("sessions/s_keep.json").exists());

        // Metadata index no longer reports deleted sessions.
        let remaining_index =
            jcode_base::recent_session_index::session_working_dirs_at(&home).unwrap();
        assert_eq!(remaining_index, vec![("s_keep".into(), Some(other_str))]);

        // Archive tombstones are recorded while preserving retention policy.
        let archive_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("sdk-archive.json")).unwrap())
                .unwrap();
        assert_eq!(archive_json["archive_after_days"].as_u64(), Some(30));
        assert!(archive_json["sessions"]["already"].as_u64().is_some());
        assert!(archive_json["sessions"]["s_disk"].as_u64().is_some());
        assert!(archive_json["sessions"]["s_index_only"].as_u64().is_some());

        // Neither merge_persisted_sessions nor live_sessions_from revives deleted sessions,
        // even if a stale daemon snapshot or presence list still mentions them.
        let merged = merge_persisted_sessions(
            vec![
                super::tests::session_info("s_disk"),
                super::tests::session_info("s_index_only"),
                super::tests::session_info("s_keep"),
            ],
            Some(&home),
        );
        let merged_ids: Vec<&str> = merged.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(merged_ids, vec!["s_keep"]);

        let live = live_sessions_from(
            &home,
            [
                ("s_disk".to_string(), true),
                ("s_index_only".to_string(), false),
                ("s_keep".to_string(), false),
            ],
        );
        let live_ids: Vec<&str> = live.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(live_ids, vec!["s_keep"]);
    }

    #[test]
    fn active_swarm_worker_session_ids_excludes_coordinator_and_inactive_members() {
        let dir = tempfile::tempdir().unwrap();
        let swarm_dir = dir.path().join("swarm");
        std::fs::create_dir_all(&swarm_dir).unwrap();
        std::fs::write(
            swarm_dir.join("swarm-1.json"),
            r#"{
                "updated_at_unix_ms": 100,
                "coordinator_session_id": "coord_main",
                "members": [
                    {"session_id": "coord_main", "status": "running", "is_headless": false},
                    {"session_id": "coord_member", "role": "coordinator", "status": "running", "is_headless": false},
                    {"session_id": "worker_live", "status": "running", "is_headless": true},
                    {"session_id": "worker_child", "report_back_to_session_id": "coord_main", "status": "running", "is_headless": false},
                    {"session_id": "worker_ready", "report_back_to_session_id": "coord_main", "status": "ready", "is_headless": true},
                    {"session_id": "worker_done", "status": "completed", "is_headless": true},
                    {"session_id": "../bad", "status": "running", "is_headless": true}
                ]
            }"#,
        )
        .unwrap();

        let ids = active_swarm_worker_session_ids_in(dir.path());
        assert!(ids.contains("worker_live"));
        assert!(ids.contains("worker_child"));
        assert!(!ids.contains("coord_main"));
        assert!(!ids.contains("coord_member"));
        assert!(!ids.contains("worker_ready"));
        assert!(!ids.contains("worker_done"));
        assert!(!ids.contains("../bad"));
        assert!(!ids.contains("ordinary_chat"));
    }
}

#[cfg(all(test, unix))]
#[path = "harness_transport_integration_tests.rs"]
mod transport_integration_tests;
