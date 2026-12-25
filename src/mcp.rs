//! Line-delimited JSON-RPC. Only the transport writes to stdout.
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{
    StreamExt,
    future::{AbortHandle, BoxFuture, abortable},
    stream::FuturesUnordered,
};
use image::{ImageFormat, ImageReader};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{self, AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{OwnedSemaphorePermit, RwLock, Semaphore, broadcast, watch};
use tokio::time::{Duration, Instant, sleep, timeout};

use crate::{
    control::{
        self, Action, ControlError, ControlHandle, ControlStatus, Envelope, HoldSpec, SessionEvent,
        SessionState, StepRef, Update,
    },
    daemon::{DaemonIpc, GrantOwner},
    desktop::{
        CaptureRequest, CoordinateSpace, DesktopError, ObservationRef, Rect, SemanticSnapshot,
        WindowIdentity,
    },
    host::{
        ActRequest, AnnotationRequest, Assessment, ClientId, ExternalAction, ExternalReply,
        ExternalRequest, Host, HostCapabilities, HostError, HostObservation, HostOperations,
        IpcHost, LocalHost, ObserveResult, ObserveToken, PostAction, Rejection, RequestId,
        RequestState, ReviewId, SubmissionOutcome, SubmitOptions, SubmitReply,
    },
    overlay::OverlayShape,
    ui_copy::ERR_MCP_BLOCKED,
};

mod controller;
pub use controller::serve_attach_only;

#[derive(Debug, Error)]
pub enum McpError {
    #[error("MCP is unavailable")]
    Unavailable,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error(transparent)]
    Host(#[from] HostError),
}

/// All desktop requests go through the owner. Stdout is reserved for JSON-RPC.
pub async fn serve_stdio(host: &LocalHost) -> Result<(), McpError> {
    serve_standalone(host, BufReader::new(io::stdin()), io::stdout()).await
}

pub async fn serve_stdio_over_ipc(host: &IpcHost) -> Result<(), McpError> {
    controller::serve(host, BufReader::new(io::stdin()), io::stdout(), None).await
}

enum Packet {
    Request(Value),
    Response(Value),
}

impl Packet {
    fn hold(&self) -> bool {
        self.calls("desktop_act")
            && matches!(self, Self::Request(r) if r["params"]["arguments"]["action"].get("hold").is_some())
    }

    fn release(&self) -> bool {
        let Self::Request(r) = self else { return false };
        let action = &r["params"]["arguments"]["action"];
        self.calls("desktop_act")
            && (action.get("release").is_some() || action.get("release_all").is_some())
    }

    fn lookup(&self) -> bool {
        self.calls("session_status")
            && matches!(self, Self::Request(r) if is_lookup(&r["params"]["arguments"]))
    }

    fn cancellation(&self) -> Option<&Value> {
        let Self::Request(r) = self else { return None };
        (r["jsonrpc"] == "2.0" && r["method"] == "notifications/cancelled" && r.get("id").is_none())
            .then(|| &r["params"]["requestId"])
    }

    fn waiter(&self) -> Option<&Value> {
        let Self::Request(r) = self else { return None };
        (self.lookup()
            && r["jsonrpc"] == "2.0"
            && valid_id(&r["id"])
            && r["params"]["arguments"]["wait_ms"].as_u64()? > 0)
            .then(|| &r["id"])
    }

    fn busy(self) -> Option<Outbound> {
        self.busy_response().map(Outbound::from)
    }

    fn busy_response(self) -> Option<Value> {
        let r = match self {
            Self::Response(reply) => return Some(reply),
            Self::Request(r) => r,
        };
        let id = r.get("id")?;
        if let Some(reply) = review_argument_error(&r) {
            return Some(reply);
        }
        // Capacity limits must not turn malformed lookups into retryable requests.
        if r["params"]["name"] == "session_status"
            && is_lookup(&r["params"]["arguments"])
            && let Err(error) = lookup_params(r["params"]["arguments"].clone())
        {
            return Some(json!({"jsonrpc":"2.0","id":id,"error":error}));
        }
        Some(json!({"jsonrpc":"2.0","id":id,"error":{
            "code":-32002,"message":"Connection busy. Retry after a pending request finishes.",
            "data":{"state":"busy"}
        }}))
    }

    fn calls(&self, tool: &str) -> bool {
        matches!(self, Packet::Request(value)
            if value["method"] == "tools/call" && value["params"]["name"] == tool)
    }
}

/// Run the stdio protocol on any pair of asynchronous streams.
pub async fn serve_rw(
    control: ControlHandle,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    serve_loop(&LocalHost::new(control), reader, writer, None).await
}

/// Run the standalone stdio protocol on any pair of asynchronous streams,
/// flushing pending replies and exiting once the session terminates.
pub async fn serve_rw_standalone(
    control: ControlHandle,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    serve_standalone(&LocalHost::new(control), reader, writer).await
}

pub use serve_rw as serve_rw_attached;

pub async fn serve_rw_over_ipc(
    ipc: Arc<dyn DaemonIpc>,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    controller::serve(&IpcHost::new(ipc), reader, writer, None).await
}

struct StopWatcher<'a> {
    control: &'a ControlHandle,
    events: broadcast::Receiver<SessionEvent>,
    terminated: bool,
    check_status: bool,
}

impl<'a> StopWatcher<'a> {
    async fn new(control: &'a ControlHandle) -> Result<Self, McpError> {
        let events = control.events().await?;
        let terminated = control.status().await?.state == SessionState::Terminated;
        Ok(Self {
            control,
            events,
            terminated,
            check_status: false,
        })
    }

    async fn wait(&mut self) {
        if self.terminated {
            return;
        }
        loop {
            if self.check_status {
                match self.control.status().await {
                    Ok(status) if status.state != SessionState::Terminated => {
                        self.check_status = false;
                    }
                    Ok(_) | Err(_) => {
                        self.terminated = true;
                        return;
                    }
                }
            }
            match self.events.recv().await {
                Ok(SessionEvent::State(SessionState::Terminated))
                | Err(broadcast::error::RecvError::Closed) => {
                    self.terminated = true;
                    return;
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.check_status = true;
                }
            }
        }
    }
}

async fn serve_standalone(
    host: &LocalHost,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    let stop = StopWatcher::new(host.control()).await?;
    serve_loop(host, reader, writer, Some(stop)).await
}

async fn serve_loop(
    host: &dyn Host,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
    stop: Option<StopWatcher<'_>>,
) -> Result<(), McpError> {
    let dispatcher = Dispatcher::new(host);
    let gate = stop.as_ref().map(|s| OutputGate {
        isolation: s.control.handoff_isolation(),
        responses: s.control.image_responses.clone(),
    });
    let result = serve_client(&dispatcher, reader, writer, stop, gate).await;
    dispatcher.retire().await;
    result
}

const MAX_QUEUED: usize = 32;
const MAX_QUEUED_BASE64: usize = 32 * 1024 * 1024;
const MAX_WAITS: usize = 4;
type PacketFuture<'a> = BoxFuture<'a, Option<Outbound>>;

// Once ordinary replies fill the queue, reserve a bounded window for busy
// errors and another for control replies. Even a peer that never drains its
// output must still be able to cancel a wait, release input or stop.
const MAX_BUSY_REPLIES: usize = MAX_QUEUED * 2;
const MAX_CONTROL_REPLIES: usize = MAX_BUSY_REPLIES + MAX_QUEUED;

fn queue_reply(
    outbound: &mut VecDeque<Outbound>,
    reply: Option<Outbound>,
    limit: usize,
    overflow: &mut bool,
) {
    if let Some(reply) = reply {
        if outbound.len() < limit {
            outbound.push_back(reply);
        } else {
            *overflow = true;
        }
    }
}

// Poll by reference. A losing select branch must leave the original future
// (in particular a partially written JSON line) in its slot.
async fn complete<F: Future + Unpin>(slot: &mut Option<F>) -> F::Output {
    let output = slot.as_mut().unwrap().await;
    *slot = None;
    output
}

struct Outbound {
    value: Value,
    image: Option<ImageReply>,
}

enum ImageReply {
    Observation {
        _bytes: OwnedSemaphorePermit,
    },
    // Keep the landed receipt separate from the optional encoded view.
    Mutation {
        data: Value,
        failed: bool,
        terminal: Option<PostView>,
        _bytes: Vec<OwnedSemaphorePermit>,
    },
}

impl From<Value> for Outbound {
    fn from(value: Value) -> Self {
        Self { value, image: None }
    }
}

struct PostView {
    views: Arc<Mutex<ClientViews>>,
    previous: Option<u64>,
    bounds: Rect,
    id: u64,
}

impl Outbound {
    // A checkpoint has no action authority. A queued terminal image acquires
    // it only once delivered, and cannot replace a newer observation.
    fn delivered(&mut self) {
        let Some(ImageReply::Mutation { terminal, .. }) = &mut self.image else {
            return;
        };
        let Some(view) = terminal.take() else { return };
        let mut views = view.views.lock().unwrap();
        if views.last.as_ref().map(|last| last.id) != view.previous {
            return;
        }
        let source = views
            .last
            .as_ref()
            .and_then(|last| last.source)
            .and_then(|old| {
                Some(ObservationRef {
                    surface_id: old.surface_id,
                    observation_id: view.id.try_into().ok()?,
                })
            });
        views.last = Some(SentView {
            bounds: view.bounds,
            id: view.id,
            source,
            token: None,
            cropped: false,
            correlation: None,
        });
    }

    fn retire_image(&mut self) {
        const MESSAGE: &str = "Observation unavailable during handoff";
        match self.image.take() {
            None => {}
            Some(ImageReply::Observation { .. }) => {
                self.value =
                    json!({"jsonrpc":"2.0","id":self.value["id"],"error":error(-32000, MESSAGE)});
            }
            Some(ImageReply::Mutation {
                mut data, failed, ..
            }) => {
                data["observation_error"] = json!(MESSAGE);
                data["retryable"] = json!(false);
                self.value["result"] = tool_result(data, failed).value;
            }
        }
    }
}

struct OutputGate {
    isolation: watch::Receiver<bool>,
    responses: Arc<RwLock<()>>,
}

async fn serve_client(
    dispatcher: &Dispatcher<'_>,
    mut reader: impl AsyncBufRead + Unpin,
    output: impl AsyncWrite + Unpin,
    mut stop: Option<StopWatcher<'_>>,
    gate: Option<OutputGate>,
) -> Result<(), McpError> {
    let mut line = Vec::new();
    let mut ordinary: Option<PacketFuture<'_>> = None;
    let mut queued = VecDeque::<Packet>::new();
    let mut holding = false;
    let mut waits = FuturesUnordered::new();
    // A JSON number and a JSON string are distinct keys, even for the same digits.
    let mut cancel = HashMap::<Value, AbortHandle>::new();
    let mut immediate_lookup: Option<PacketFuture<'_>> = None;
    let mut release: Option<PacketFuture<'_>> = None;
    let mut releases = VecDeque::new();
    let mut stop_call: Option<PacketFuture<'_>> = None;
    let mut stops = VecDeque::new();
    let mut before_stop = 0;
    // Only ordinary requests can produce images. Register before dispatch,
    // through encoding, queueing and the final write or cancellation.
    let mut delivery = None;
    let attached = stop.is_none() && gate.is_some();
    let mut isolation = gate.as_ref().map(|g| g.isolation.clone());
    let mut producing_image = false;
    let mut writing_image = false;
    let mut outbound = VecDeque::<Outbound>::new();
    let mut output = Some(output);
    let mut writer = None;
    let mut eof = false;
    let mut overflow = false;
    let mut read_error = None;
    loop {
        if attached && isolation.as_ref().is_some_and(|rx| *rx.borrow()) {
            // Nothing from this controller can be submitted after revocation.
            // Keep admitted replies, including a priority Stop acknowledgement.
            eof = true;
            queued.retain(|packet| matches!(packet, Packet::Response(_)));
            before_stop = before_stop.min(queued.len());
        }
        if delivery.is_some()
            && !producing_image
            && !writing_image
            && outbound.iter().all(|reply| reply.image.is_none())
        {
            delivery = None;
        }
        if writer.is_none()
            && let Some(reply) = outbound.pop_front()
        {
            writing_image = reply.image.is_some();
            let cancel = if writing_image {
                isolation.clone()
            } else {
                None
            };
            writer = Some(Box::pin(write_response(
                output.take().unwrap(),
                reply,
                cancel,
            )));
        }
        // A lost reply is a transport failure. Keep the priority path open
        // until the writer drains, then finish outstanding work and disconnect.
        if overflow && writer.is_none() {
            eof = true;
        }
        let room = outbound.len() < MAX_QUEUED;
        // A second Release may be the one that matches the current Hold.
        // Neither control queue competes with ordinary input or the other slot.
        if release.is_none()
            && let Some(packet) = releases.pop_front()
        {
            release = Some(Box::pin(dispatcher.packet(packet)));
        }
        if stop_call.is_none()
            && let Some(packet) = stops.pop_front()
        {
            before_stop = queued.len();
            stop_call = Some(Box::pin(dispatcher.packet(packet)));
        }
        if room && stop_call.is_none() {
            if ordinary.is_none()
                && let Some(packet) = queued.pop_front()
            {
                holding = packet.hold();
                producing_image = packet.calls("desktop_observe")
                    || (packet.calls("desktop_act")
                        && matches!(&packet, Packet::Request(r) if r["params"]["arguments"]["return_observation"] == true
                            || r["params"]["arguments"]["workflow"]["checkpoints"].is_array()));
                if producing_image
                    && delivery.is_none()
                    && let Some(gate) = &gate
                {
                    delivery = Some(gate.responses.read().await);
                    isolation.as_mut().unwrap().borrow_and_update();
                }
                ordinary = Some(Box::pin(dispatcher.packet(packet)));
            }
            if holding
                && immediate_lookup.is_none()
                && let Some(i) = queued.iter().position(Packet::lookup)
            {
                immediate_lookup = Some(Box::pin(dispatcher.packet(queued.remove(i).unwrap())));
            }
        }
        let yield_to_owner =
            ordinary.is_some() && !holding || release.is_some() || stop_call.is_some();
        tokio::select! {
            biased;
            _ = async { stop.as_mut().unwrap().wait().await }, if !eof && stop.is_some() => eof = true,
            reply = complete(&mut release), if release.is_some() => {
                queue_reply(&mut outbound, reply, MAX_CONTROL_REPLIES, &mut overflow);
            }
            reply = complete(&mut stop_call), if stop_call.is_some() => {
                // Stop takes effect immediately. Flush earlier ordinary replies in
                // order before acknowledging it, even if stdin stays open.
                if let Some(reply) = reply {
                    // Reserve one acknowledgement even if both reply windows filled.
                    if queued.len() < MAX_QUEUED || queued.len() == MAX_QUEUED && reply.value.get("result").is_some() {
                        queued.insert(before_stop, Packet::Response(reply.value));
                    } else {
                        queue_reply(&mut outbound, Some(reply), MAX_CONTROL_REPLIES, &mut overflow);
                    }
                }
            }
            Ok(()) = async { isolation.as_mut().unwrap().changed().await }, if delivery.is_some() || (attached && !eof) => {
                dispatcher.clear_view();
                for reply in &mut outbound {
                    reply.retire_image();
                }
            }
            done = complete(&mut writer), if writer.is_some() => {
                let (stream, unsent) = done?;
                output = Some(stream);
                if let Some(reply) = unsent {
                    outbound.push_front(reply);
                }
                writing_image = false;
            }
            reply = complete(&mut immediate_lookup), if immediate_lookup.is_some() => outbound.extend(reply),
            Some((id, reply)) = waits.next(), if !waits.is_empty() => {
                cancel.remove(&id);
                outbound.extend(reply);
            }
            reply = complete(&mut ordinary), if ordinary.is_some() && (!holding || release.is_none()) => {
                holding = false;
                producing_image = false;
                let mut reply = reply;
                if let Some(value) = &mut reply && isolation.as_ref().is_some_and(|rx| *rx.borrow()) {
                    dispatcher.clear_view();
                    value.retire_image();
                }
                outbound.extend(reply);
            }
            read = async {
                // Give the owner a turn to answer quick requests even when
                // the entire input pipeline is already buffered.
                if yield_to_owner {
                    tokio::task::yield_now().await;
                }
                reader.read_until(b'\n', &mut line).await
            }, if !eof => {
                match read {
                    Ok(0) => { eof = true; continue; }
                    Err(e) => { read_error = Some(e); eof = true; continue; }
                    Ok(_) => {}
                }
                let packet = decode(&mut line);
                if let Some(id) = packet.cancellation() {
                    if let Some(handle) = cancel.get(id) {
                        handle.abort();
                    }
                } else if packet.release() || packet.calls("session_stop") {
                    let controls = if packet.release() { &mut releases } else { &mut stops };
                    if controls.len() < MAX_QUEUED {
                        controls.push_back(packet);
                    } else {
                        queue_reply(&mut outbound, packet.busy(), MAX_CONTROL_REPLIES, &mut overflow);
                    }
                } else if !room || overflow {
                    queue_reply(&mut outbound, packet.busy(), MAX_BUSY_REPLIES, &mut overflow);
                } else if let Some(id) = packet.waiter() {
                    if waits.len() == MAX_WAITS || cancel.contains_key(id) {
                        outbound.extend(packet.busy());
                    } else {
                        let id = id.clone();
                        let (wait, handle) = abortable(dispatcher.packet(packet));
                        cancel.insert(id.clone(), handle);
                        waits.push(async move { (id, wait.await.ok().flatten()) });
                    }
                } else if packet.lookup() && immediate_lookup.is_none()
                    && (holding || queued.len() >= MAX_QUEUED || queued.is_empty())
                {
                    immediate_lookup = Some(Box::pin(dispatcher.packet(packet)));
                } else if queued.len() < MAX_QUEUED {
                    queued.push_back(packet);
                } else {
                    outbound.extend(packet.busy());
                }
            }
            else => break,
        }
    }
    if overflow {
        return Err(io::Error::other("MCP client exceeded the reply backlog").into());
    }
    read_error.map_or(Ok(()), |e| Err(e.into()))
}

async fn write_response<W: AsyncWrite + Unpin>(
    mut writer: W,
    response: impl Into<Outbound>,
    isolation: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<(W, Option<Outbound>), McpError> {
    let mut response = response.into();
    let mut encoded = serde_json::to_vec(&response.value)?;
    encoded.push(b'\n');
    // Keep only the ID, isError and any landed receipt while stdout stalls.
    // The reservation stays charged through flush or cancellation.
    if response.image.is_some() {
        response.value["result"]["content"].take();
    } else {
        response.value.take();
    }
    if let Some(mut isolation) = isolation {
        let mut remaining = encoded.as_slice();
        tokio::select! {
            biased;
            _ = async { let _ = isolation.wait_for(|active| *active).await; } => {
                if remaining.len() == encoded.len() {
                    // Drop the image delivery guard before retrying blocked stdout.
                    response.retire_image();
                    return Ok((writer, Some(response)));
                }
                // A partial JSON line cannot be reused.
                return Err(McpError::Unavailable);
            }
            result = async {
                writer.write_all_buf(&mut remaining).await?;
                writer.flush().await
            } => result?,
        }
    } else {
        writer.write_all(&encoded).await?;
        writer.flush().await?;
    }
    response.delivered();
    Ok((writer, None))
}

fn valid_id(id: &Value) -> bool {
    id.is_string() || id.is_i64() || id.is_u64()
}

fn decode(line: &mut Vec<u8>) -> Packet {
    let request = match serde_json::from_slice(line) {
        Ok(value) => Packet::Request(value),
        Err(_) => {
            Packet::Response(json!({"jsonrpc":"2.0","id":null,"error":error(-32700,"Parse error")}))
        }
    };
    line.clear();
    request
}

fn error(code: i32, message: impl Into<String>) -> Value {
    json!({"code": code, "message": message.into()})
}

// Some nested action and geometry types accept unknown fields. Check keys
// before deserialization, leaving literal text and other values untouched.
fn review_argument_error(request: &Value) -> Option<Value> {
    fn contains_override(value: &Value) -> bool {
        match value {
            Value::Object(fields) => fields.iter().any(|(key, value)| {
                matches!(
                    key.as_str(),
                    "review_policy"
                        | "unattended"
                        | "reduced"
                        | "review_override"
                        | "skip_review"
                        | "bypass_review"
                        | "auto_confirm"
                        | "force_allow"
                ) || contains_override(value)
            }),
            Value::Array(items) => items.iter().any(contains_override),
            _ => false,
        }
    }
    if request["method"] != "tools/call" || !contains_override(&request["params"]["arguments"]) {
        return None;
    }
    Some(json!({
        "jsonrpc":"2.0", "id":request["id"],
        "error":error(-32602, "Review policy is read-only")
    }))
}

/// One client, independent of JSON-RPC framing. Only the Owner can issue its
/// registration. Priority calls never borrow a pending action's view state.
pub struct Dispatcher<'a> {
    host: &'a dyn Host,
    session: Mutex<Option<Arc<ClientSession<'a>>>>,
    persistent: bool,
    image_budget: Arc<Semaphore>,
}

// Keep in-flight replies attached to their original Session, even if another
// call observes a reset while an image is being encoded.
struct ClientSession<'a> {
    id: String,
    host: &'a dyn Host,
    registration: tokio::sync::OnceCell<Option<HostCapabilities>>,
    read_caps: Mutex<Option<(control::ExecutionEpoch, ClientId, HostOperations)>>,
    last_activity: Mutex<Instant>,
    views: Arc<Mutex<ClientViews>>,
    image_budget: Arc<Semaphore>,
}

impl<'a> Dispatcher<'a> {
    pub fn new(host: &'a dyn Host) -> Self {
        Self {
            host,
            session: Mutex::default(),
            persistent: false,
            image_budget: Arc::new(Semaphore::new(MAX_QUEUED_BASE64)),
        }
    }

    fn attached(host: &'a dyn Host, id: String, caps: HostCapabilities) -> Self {
        let mut dispatcher = Self::new(host);
        let mut session = ClientSession::new(host, id, dispatcher.image_budget.clone());
        session.registration = tokio::sync::OnceCell::new_with(Some(Some(caps)));
        dispatcher.session = Mutex::new(Some(Arc::new(session)));
        dispatcher.persistent = true;
        dispatcher
    }

    async fn read(
        &self,
        renew_idle: bool,
    ) -> Result<(ControlStatus, Arc<ClientSession<'a>>), Value> {
        let status = self.host.status().await.map_err(host_error)?;
        let mut session = self.session.lock().unwrap();
        // Only a fresh read may replace an idle registration and its views.
        // Mutations and result lookups stay attached to the original scope.
        if session.as_ref().is_none_or(|s| {
            s.id != status.session_id
                || (renew_idle
                    && matches!(s.registration.get(), Some(Some(_)))
                    && s.last_activity.lock().unwrap().elapsed() >= control::REGISTRATION_TIMEOUT)
        }) {
            if self.persistent {
                return Err(error(-32000, "Controller registration expired"));
            }
            *session = Some(Arc::new(ClientSession::new(
                self.host,
                status.session_id.clone(),
                self.image_budget.clone(),
            )));
        }
        Ok((status, session.as_ref().unwrap().clone()))
    }

    // A priority Release must not wait on another status round trip. Never
    // re-register and retry a mutation when its original client has expired.
    async fn current(&self) -> Result<Arc<ClientSession<'a>>, Value> {
        let client = self.session.lock().unwrap().clone();
        match client {
            Some(client) => Ok(client),
            None => Ok(self.read(false).await?.1),
        }
    }
}

impl<'a> ClientSession<'a> {
    fn new(host: &'a dyn Host, id: String, image_budget: Arc<Semaphore>) -> Self {
        Self {
            id,
            host,
            image_budget,
            registration: Default::default(),
            read_caps: Default::default(),
            last_activity: Mutex::new(Instant::now()),
            views: Default::default(),
        }
    }

    // Only the caller that negotiated the registration has a fresh snapshot.
    async fn register(&self) -> Result<(Option<&HostCapabilities>, bool), HostError> {
        let mut initial = false;
        let registration = self
            .registration
            .get_or_try_init(|| async {
                let Some(host) = self.host.external() else {
                    return Ok(None);
                };
                let sent = Instant::now();
                match host.request(ExternalRequest::RegisterClient).await {
                    Ok(ExternalReply::Registered(caps)) => {
                        *self.last_activity.lock().unwrap() = sent;
                        initial = true;
                        Ok(Some(caps))
                    }
                    Err(HostError::ProtocolMismatch(reason))
                        if reason == crate::host::ipc::EXTERNAL_UNSUPPORTED =>
                    {
                        Ok(None)
                    }
                    Err(err) => Err(err),
                    _ => Err(HostError::ProtocolMismatch("Expected registration".into())),
                }
            })
            .await?;
        Ok((registration.as_ref(), initial))
    }

    async fn read_capabilities(
        &self,
        epoch: control::ExecutionEpoch,
    ) -> Result<Option<(ClientId, HostOperations)>, HostError> {
        if let Some((cached, client, operations)) = *self.read_caps.lock().unwrap()
            && cached == epoch
        {
            return Ok(Some((client, operations)));
        }
        let caps = self
            .status_capabilities()
            .await?
            .map(|c| (c.client_scope, c.operations));
        *self.read_caps.lock().unwrap() = caps.map(|(client, ops)| (epoch, client, ops));
        Ok(caps)
    }

    async fn status_capabilities(&self) -> Result<Option<HostCapabilities>, HostError> {
        let (original, initial) = self.register().await?;
        let Some(original) = original else {
            return Ok(None);
        };
        if initial {
            return Ok(Some(original.clone()));
        }
        // Refresh the existing registration only. Older v2 daemons can
        // expose only the original negotiation and current supervision.
        let host = self.host.external().unwrap();
        let client = original.client_scope;
        let sent = Instant::now();
        match host.request(ExternalRequest::Capabilities { client }).await {
            Ok(ExternalReply::Registered(caps))
                if caps.client_scope == client
                    && caps.instance_id == original.instance_id
                    && caps.surface.binding_generation == original.surface.binding_generation =>
            {
                let mut last = self.last_activity.lock().unwrap();
                *last = (*last).max(sent);
                Ok(Some(caps))
            }
            Err(HostError::ProtocolMismatch(reason))
                if reason == crate::host::ipc::EXTERNAL_UNSUPPORTED =>
            {
                Ok(Some(original.clone()))
            }
            Err(error) => Err(error),
            _ => Err(HostError::ProtocolMismatch(
                "Expected current capabilities".into(),
            )),
        }
    }
}

impl Dispatcher<'_> {
    pub async fn retire(self) {
        if let Some(session) = self.session.into_inner().unwrap()
            && let Some(Some(registration)) = session.registration.get()
            && let Some(host) = self.host.external()
        {
            let _ = host
                .request(ExternalRequest::RetireClient {
                    client: registration.client_scope,
                })
                .await;
        }
    }

    fn clear_view(&self) {
        if let Some(session) = self.session.lock().unwrap().as_ref() {
            session.views.lock().unwrap().last = None;
        }
    }

    async fn packet(&self, packet: Packet) -> Option<Outbound> {
        match packet {
            Packet::Request(request) => self.response(request).await,
            Packet::Response(response) => Some(Outbound::from(response)),
        }
    }

    pub async fn dispatch(&self, request: Value) -> Option<Value> {
        let mut reply = self.response(request).await?;
        reply.delivered();
        Some(reply.value)
    }

    async fn response(&self, request: Value) -> Option<Outbound> {
        let _req = crate::logging::next_req();
        let id = request.get("id");
        let method = request.get("method").and_then(Value::as_str);
        if request["jsonrpc"] != "2.0" || method.is_none() || id.is_some_and(|id| !valid_id(id)) {
            return Some(Outbound::from(
                json!({"jsonrpc":"2.0","id":null,"error":error(-32600,"Invalid Request")}),
            ));
        }
        // Notifications carry no id. In particular, never run a fire-and-forget mutation.
        let id = id?;
        if let Some(reply) = review_argument_error(&request) {
            return Some(Outbound::from(reply));
        }
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        let response = match self.method(method?, params).await {
            Ok(mut result) => {
                let mut response = json!({"jsonrpc":"2.0", "id":id});
                response["result"] = result.value;
                result.value = response;
                result
            }
            Err(error) => Outbound::from(json!({"jsonrpc":"2.0", "id":id, "error":error})),
        };
        Some(response)
    }

    async fn method(&self, method: &str, params: Value) -> Result<Outbound, Value> {
        if !params.is_object() {
            return Err(error(-32602, "Invalid params"));
        }
        match method {
            "initialize" => {
                let version = params["protocolVersion"]
                    .as_str()
                    .filter(|v| matches!(*v, "2024-11-05" | "2025-03-26" | "2025-06-18"))
                    .unwrap_or("2025-11-25");
                Ok(Outbound::from(json!({
                    "protocolVersion":version,
                    "capabilities":{"tools":{"listChanged":false}},
                    "serverInfo":{"name":"deskdive","version":env!("CARGO_PKG_VERSION")}
                })))
            }
            "ping" => Ok(Outbound::from(json!({}))),
            "tools/call" => self.call(params).await,
            "tools/list" => Ok(Outbound::from(json!({"tools":tools()}))),
            _ => Err(error(-32601, "Method not found")),
        }
    }
}

fn tools() -> &'static Value {
    static TOOLS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    TOOLS.get_or_init(tool_schemas)
}

fn tool_schemas() -> Value {
    use control::block::*;
    let number = json!({"type":"integer","minimum":0});
    let text = json!({"type":"string"});
    let id = json!({"type":"string","pattern":"^[0-9]+$"});
    let source = json!({"type":"object","required":["surface_id","observation_id"],
        "properties":{"surface_id":id,"observation_id":id}});
    let coordinates = json!({"type":["string","object"],"properties":{"view_normalized":id},
        "description":"source_normalized or {view_normalized: view_id}."});
    let origin = json!({"type":"object","required":["session_id","generation_id","epoch","turn_id"],
        "properties":{"session_id":text,"generation_id":id,"epoch":id,"turn_id":id}});
    let step = json!({"type":"object","required":["step"],"properties":{"step":{"type":"object",
        "required":["origin","proposal_id","step_index"],
        "properties":{"origin":origin,"proposal_id":id,"step_index":number},
        "description":"Step from session_status get_result."}}});
    let empty = json!({"type":"object","properties":{},"additionalProperties":false});
    let point = json!({
        "type":"object","required":["x","y"],
        "properties":{"x":{"type":"number","minimum":0,"maximum":1},"y":{"type":"number","minimum":0,"maximum":1}}
    });
    let target = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
        "properties":{"point":point,"query":text,"node":{"type":"integer","minimum":0}}});
    let positive = json!({"type":"integer","minimum":1});
    let rect = json!({"type":"object","required":["x","y","width","height"],
        "properties":{"x":{"type":"integer"},"y":{"type":"integer"},"width":positive,"height":positive}});
    let envelope = json!({
        "type":"object","required":["session_id","generation_id","seq","command_id","scene_revision"],
        "properties":{"session_id":text,"generation_id":number,"seq":number,"command_id":text,
            "observation_id":{"type":["integer","null"]},"scene_revision":number}
    });
    let circle = json!({"type":"object","required":["center","radius_px"],"properties":{"center":point,"radius_px":{"type":"number","exclusiveMinimum":0}}});
    let box_shape = json!({"type":"object","required":["bounds"],"properties":{"bounds":rect}});
    let arrow =
        json!({"type":"object","required":["from","to"],"properties":{"from":point,"to":point}});
    let label =
        json!({"type":"object","required":["at","text"],"properties":{"at":point,"text":text}});
    let shape = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,"properties":{
        "circle":circle,
        "box":box_shape,
        "normalized_rect":{"type":"object","required":["top_left","bottom_right"],"properties":{"top_left":point,"bottom_right":point},"additionalProperties":false},
        "arrow":arrow,
        "label":label
    }});
    let action = json!({
        "type":"object",
        "description":"Exactly one action key (for stopping or clearing overlays, use session_stop or overlay_annotate with shapes: []).",
        "minProperties":1,
        "maxProperties":1,
        "additionalProperties":false,
        "properties":{
            "text":{"type":"string","description":"Type literal text via Unicode injection; this is not a physical key press, so pages may see an empty KeyboardEvent.code. For a real key press (games, shortcut handlers), use key with a single-character chord instead."},
            "key":{"type":"object","description":"Press a real key chord, e.g. {\"chord\":[\"Down\"]} or {\"chord\":[\"s\"]} for a single printable character as a virtual-key press.","required":["chord"],"properties":{"chord":{"type":"array","items":text,"minItems":1}}},
            "click":{"type":"object","required":["target","button","count"],"properties":{"target":target,"button":{"type":"string","enum":["left","right","middle"]},"count":{"type":"integer","minimum":1,"maximum":255}}},
            "move":{"type":"object","required":["target"],"properties":{"target":target}},
            "drag":{"type":"object","required":["from","to"],"properties":{"from":target,"to":target}},
            "scroll":{"type":"object","required":["target","delta"],"properties":{"target":target,"delta":{"type":"integer"}}},
            "inspect":{"type":"object","properties":{"target":target}},
            "wait":{"type":"object","required":["secs","nanos"],"properties":{"secs":number,"nanos":number}},
            "begin_turn":empty,
            "finish":{"type":"object","required":["turn_id"],"properties":{"turn_id":id}},
            "hold":{"type":"object","required":["inputs","duration_ms"],"properties":{
                "duration_ms":positive,"inputs":{"type":"object","properties":{
                    "keys":{"type":"object","required":["keys"],"properties":{"keys":{"type":"array","items":text,"minItems":1,"maxItems":2},"modifier":text}},
                    "button":{"type":"object","required":["button","anchor"],"properties":{"button":text,"anchor":point}}
                }}}},
            "release":step,
            "release_all":step,
            "circle":circle,
            "box":box_shape,
            "arrow":arrow,
            "label":label
        }
    });
    let mut elementary = json!({"type":"object","minProperties":1,"maxProperties":1,"properties":{
        "move": action["properties"]["move"],
        "click": action["properties"]["click"],
        "scroll": action["properties"]["scroll"],
        "type_text":{"type":"object","required":["text"],"properties":{"text":{"type":"string","minLength":1}}},
        "press_key":{"type":"object","required":["chord"],"properties":{"chord":{"type":"array","minItems":1,"items":{"type":"string","pattern":"\\S"}}}},
        "wait":{"type":"object","required":["ms"],"properties":{"ms":number}}
    }});
    elementary["properties"]["click"]["required"] = json!(["target"]);
    elementary["properties"]["scroll"]["properties"]["delta"] =
        json!({"type":"integer","minimum":-20,"maximum":20,"not":{"const":0}});
    let legacy =
        json!({"type":"array","items":elementary,"minItems":1,"maxItems":ActionBlock::MAX_STEPS});
    let variants = &mut elementary["properties"];
    variants["click"]["properties"]["count"]["maximum"] = json!(MAX_WORKFLOW_CLICK_COUNT);
    variants["press_key"]["properties"]["chord"]["maxItems"] = json!(MAX_WORKFLOW_CHORD_KEYS);
    variants["type_text"]["properties"]["text"]["maxLength"] = json!(MAX_WORKFLOW_TEXT_SCALARS);
    variants["wait"]["properties"]["ms"]["maximum"] = json!(MAX_WORKFLOW_WAIT_MS);
    let workflow = json!({"type":"object","required":["steps"],"properties":{
        "steps":{"type":"array","minItems":1,"maxItems":MAX_WORKFLOW_STEPS,"items":elementary,
            "contains":{"not":{"required":["wait"]}},
            "description":"At least one input. All steps share the observed foreground window, a 12 second deadline, 2000 ms of waits and 256 text characters. Review discards later steps."},
        "checkpoints":{"type":"array","items":{"type":"integer","minimum":1,"maximum":MAX_WORKFLOW_STEPS-1},
            "maxItems":MAX_WORKFLOW_CHECKPOINTS,"uniqueItems":true,
            "description":"Increasing 1-based step numbers before the last step. Images are delivered once, independently of the final observation."}
    }});
    let update = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
        "properties":{"ready":action,"block":legacy,"semantic_action":{"type":"object","required":["intent","target","expected_effect"],
            "properties":{"intent":{"type":"string","description":"Use open_url, launch_app, focus_window or clipboard_paste for native operations."},"target":text,"expected_effect":text}}}});
    let mut schemas = json!([
        {"name":"desktop_observe","description":"Capture a HUD-free JPEG. Optional roi crops virtual desktop pixels before max_size scaling. Keep using full source bounds for normalized desktop_act points.","inputSchema":{
            "type":"object","additionalProperties":false,"properties":{
                "monitor_id":{"type":"string","minLength":1},
                "include_image":{"type":"boolean","default":true,"description":"False reads semantics without pixels. Matching view_correlation hints link separate samples and confer no action authority."},
                "source":source,
                "max_size":{"type":"array","items":positive,"minItems":2,"maxItems":2},
                "roi":rect,
                "since_observation_id":{"type":"integer","minimum":0,"description":"Pass the latest observation ID from this connection to omit unchanged images."}
            }}},
        {"name":"desktop_act","description":"Submit one action, update or guarded workflow using the latest delivered observation. Guide blocks desktop input. DryRun returns a plan. Destructive actions require local confirmation unless the local Owner explicitly selects Unattended. StepConfirm and explicit policy reviews always require local confirmation.","inputSchema":{
            "type":"object","oneOf":[
                {"required":["action"]},{"required":["update"]},{"required":["workflow"]}
            ],"allOf":[
                {"if":{"required":["workflow"]},"then":{"required":["request_id"],"properties":{"coordinates":{"const":"source_normalized"},"post_action":{"const":"automatic"}}}}
            ],"properties":{
                "envelope":envelope,"action":action,"update":update,"workflow":workflow,"coordinates":coordinates,
                "request_id":{"type":"string","pattern":"^[0-9]+$","description":"Increasing ID for correlated actions, required for turn and hold controls."},
                "post_action":{"type":"string","enum":["automatic","client_managed"],"default":"automatic","description":"For point moves, clicks and scrolls, client_managed skips optional verification. Local review and progress checks still apply."},
                "return_observation":{"type":"boolean","default":false,"description":"Return a fresh final JPEG for move, click, scroll, drag, text, key or an actuating block or workflow. A missing image does not undo the action."}
            },"additionalProperties":false}},
        {"name":"overlay_annotate","description":"Append shapes on the captured desktop, including in Guide. An empty list clears the canvas. Unavailable during review.","inputSchema":{
            "type":"object","properties":{"envelope":envelope,"base_revision":number,"request_id":id,"shapes":{"type":"array","items":shape}},"required":["shapes"],"additionalProperties":false}},
        {"name":"session_status","description":"Read session state, look up a result, or take a HUD command addressed to this client.","inputSchema":{
            "type":"object","dependentRequired":{"wait_ms":["get_result"]},"properties":{
                "get_result":id,
                "wait_ms":{"type":"integer","minimum":0,"maximum":MAX_WAIT_MS,"default":0,"description":"Wait for get_result to settle. On timeout the last pending result includes timed_out=true."},
                "take_command":{"type":"boolean","const":true,"description":"Consume one command. Supply request_id and omit get_result."},
                "request_id":{"type":"string","pattern":"^[0-9]+$","description":"Increasing request ID for take_command, shared with correlated actions."}
            },"additionalProperties":false}},
        {"name":"session_resume","description":"Check whether local control has resumed. This read-only check cannot clear a pause, stop, edit or pending review.","inputSchema":empty},
        {"name":"session_stop","description":"Stop automation, release held input and flush audio.","inputSchema":empty}
    ]);
    fn close(schema: &mut Value) {
        if schema["properties"].is_object() {
            schema["additionalProperties"] = false.into();
            for property in schema["properties"].as_object_mut().unwrap().values_mut() {
                close(property);
            }
        }
        if schema["items"].is_object() {
            close(&mut schema["items"]);
        }
    }
    close(&mut schemas[1]["inputSchema"]);
    schemas
}

// Legacy Action, Target, Envelope and NormPoint are shared with other protocols
// and tolerate extra fields there. Apply the MCP field set before deserialization.
fn act_params(args: Value) -> Result<Act, Value> {
    fn known_fields(value: &Value, schema: &Value) -> bool {
        match value {
            Value::Object(fields) => fields.iter().all(|(key, value)| {
                schema["properties"]
                    .get(key)
                    .is_some_and(|s| known_fields(value, s))
            }),
            Value::Array(values) => values.iter().all(|v| known_fields(v, &schema["items"])),
            _ => true,
        }
    }
    if ["action", "update", "workflow"]
        .iter()
        .filter(|&&k| args.get(k).is_some())
        .count()
        != 1
        || args.get("request_id").is_some_and(|v| {
            !v.as_str()
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))
        })
        || !known_fields(&args, &tools()[1]["inputSchema"])
    {
        return Err(error(
            -32602,
            "Expected one action, update or workflow with valid fields",
        ));
    }
    params(args)
}

const MAX_WAIT_MS: u64 = 10_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    get_result: RequestId,
    #[serde(default)]
    wait_ms: u64,
}

fn is_lookup(args: &Value) -> bool {
    args.get("get_result").is_some() || args.get("wait_ms").is_some()
}

fn lookup_params(args: Value) -> Result<Lookup, Value> {
    let lookup: Lookup = params(args)?;
    if lookup.wait_ms > MAX_WAIT_MS {
        return Err(error(-32602, "wait_ms must be between 0 and 10000"));
    }
    Ok(lookup)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Act {
    envelope: Option<Envelope>,
    action: Option<McpAction>,
    update: Option<Update>,
    workflow: Option<Box<control::Workflow>>,
    request_id: Option<RequestId>,
    #[serde(default)]
    coordinates: CoordinateSpace,
    #[serde(default)]
    post_action: PostAction,
    #[serde(default)]
    return_observation: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum McpAction {
    Legacy(Action),
    Scoped(ScopedAction),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum ScopedAction {
    BeginTurn {},
    Finish {
        #[serde(with = "crate::decimal")]
        turn_id: u64,
    },
    Hold(HoldSpec),
    // Owner admits a single held group. Both forms require its exact step.
    #[serde(alias = "release_all")]
    Release {
        step: StepRef,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Annotate {
    envelope: Option<Envelope>,
    base_revision: Option<u64>,
    request_id: Option<RequestId>,
    shapes: Vec<AnnotationShape>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum AnnotationShape {
    Absolute(OverlayShape),
    Rectangle {
        normalized_rect: crate::overlay::NormalizedRect,
    },
}

fn params<T: DeserializeOwned>(value: Value) -> Result<T, Value> {
    serde_json::from_value(value).map_err(|err| error(-32602, err.to_string()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observe {
    include_image: Option<bool>,
    source: Option<ObservationRef>,
    monitor_id: Option<String>,
    max_size: Option<(u32, u32)>,
    roi: Option<Rect>,
    since_observation_id: Option<u64>,
}

fn capture_params(args: Value) -> Result<Observe, Value> {
    // An explicit null selector must never silently widen a capture.
    if args
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(error(
            -32602,
            "Omit unused capture options instead of passing null",
        ));
    }
    let request: Observe = params(args)?;
    if request.source.is_some()
        && (request.roi.is_none()
            || request.monitor_id.is_some()
            || request.since_observation_id.is_some())
    {
        return Err(error(
            -32602,
            "A source crop requires only roi and optional max_size",
        ));
    }
    if request
        .monitor_id
        .as_ref()
        .is_some_and(|id| id.trim().is_empty())
        || matches!(request.max_size, Some((0, _) | (_, 0)))
        || request
            .roi
            .is_some_and(|roi| roi.width == 0 || roi.height == 0)
    {
        return Err(error(-32602, "Invalid capture region or size"));
    }
    Ok(request)
}

fn blocked(state: SessionState) -> Value {
    let state = json!(state);
    let message = ERR_MCP_BLOCKED.replacen("{}", state.as_str().unwrap(), 1);
    json!({"code":-32001,"message":message,"data":{"state":state}})
}

fn host_error(err: HostError) -> Value {
    match err {
        HostError::Busy(owner) => control_error(ControlError::Busy(owner)),
        HostError::Blocked(state) => blocked(state),
        HostError::Invalid(message) => error(-32602, message),
        HostError::Control(err) => control_error(err),
        _ => error(-32000, err.to_string()),
    }
}

fn control_error(err: ControlError) -> Value {
    match err {
        ControlError::Busy(owner) => json!({
            "code": -32002,
            "message": "Desktop busy. Retry after the active controller finishes.",
            "data": {"state": "busy", "owner": owner}
        }),
        ControlError::Blocked(state) => blocked(state),
        ControlError::InvalidRoi {
            ref monitor_id,
            bounds,
        } => json!({
            "code": -32602, "message": err.to_string(),
            "data": {"monitor_id":monitor_id, "bounds":bounds}
        }),
        ControlError::InvalidRequest(reason)
        | ControlError::Desktop(DesktopError::InvalidInput(reason)) => error(-32602, reason),
        _ => error(-32000, err.to_string()),
    }
}

fn tool_result(data: Value, failed: bool) -> Outbound {
    Outbound::from(json!({
        "content":[{"type":"text","text":data.to_string()}],
        "structuredContent":data,
        "isError":failed,
    }))
}

fn envelope(status: &ControlStatus) -> Envelope {
    Envelope {
        session_id: status.session_id.clone(),
        generation_id: status.generation_id,
        scene_revision: status.scene_revision,
        command_id: format!("mcp-{}", status.next_seq),
        seq: status.next_seq,
        observation_id: status.observation_id,
    }
}

impl Dispatcher<'_> {
    async fn call(&self, request: Value) -> Result<Outbound, Value> {
        let name = request["name"]
            .as_str()
            .ok_or_else(|| error(-32602, "Expected a tool name"))?;
        let args = request
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !args.is_object() {
            return Err(error(-32602, "Expected an arguments object"));
        }
        match name {
            "session_status" if is_lookup(&args) => self.lookup(lookup_params(args)?).await,
            "session_status" if args.get("take_command").is_some() => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Take {
                    take_command: bool,
                    request_id: RequestId,
                }
                let Take {
                    take_command,
                    request_id,
                } = params(args)?;
                if !take_command {
                    return Err(error(-32602, "Expected take_command=true"));
                }
                let session = self.current().await?;
                let client = session.client().await?;
                session
                    .result(
                        ExternalRequest::TakeCommand { client, request_id },
                        request_id,
                        false,
                    )
                    .await
            }
            "session_status" | "session_stop" | "session_resume" => {
                if args != json!({}) {
                    return Err(error(-32602, "This tool takes no arguments"));
                }
                if name == "session_stop" {
                    self.host.stop().await.map_err(host_error)?;
                }
                let (status, session) = self.read(name == "session_status").await?;
                // A remote read never clears a physical pause.
                if name == "session_resume" && control::blocked(status.state) {
                    return Err(blocked(status.state));
                }
                let mut data = json!(status);
                if name == "session_status" {
                    let mut review = status.supervision.as_ref().and_then(|s| s.review);
                    if let Some(mut caps) =
                        session.status_capabilities().await.map_err(host_error)?
                    {
                        // Supervision describes this status even if a peer reports
                        // its original review policy on subsequent registrations.
                        review = review.or(caps.review);
                        caps.review = review;
                        // A blocked Owner cannot negotiate crop or semantic access.
                        *session.read_caps.lock().unwrap() = (!control::blocked(status.state))
                            .then_some((
                                status.execution_epoch,
                                caps.client_scope,
                                caps.operations,
                            ));
                        data["host_capabilities"] = json!(caps);
                    }
                    if let Some(review) = review {
                        data["review"] = json!(review);
                    }
                }
                Ok(tool_result(data, false))
            }
            "desktop_observe" => self.observe(capture_params(args)?).await,
            "desktop_act" => self.act(act_params(args)?).await,
            "overlay_annotate" => self.annotate(params(args)?).await,
            _ => Err(error(-32602, "Unknown tool")),
        }
    }

    async fn lookup(&self, lookup: Lookup) -> Result<Outbound, Value> {
        let request_id = lookup.get_result;
        let mut last = None;
        let poll = async {
            // Retain this registration even if a concurrent read opens another session.
            let session = self.current().await?;
            let client = session.client().await?;
            let mut delay = 25;
            loop {
                let state = session
                    .request_state(ExternalRequest::GetResult { client, request_id })
                    .await?;
                if lookup.wait_ms == 0 || !state.is_pending() {
                    return session.result_reply(state, request_id, false).await;
                }
                last = Some(state);
                sleep(Duration::from_millis(delay)).await;
                delay = (delay * 2).min(200);
            }
        };
        if lookup.wait_ms == 0 {
            return poll.await;
        }
        match timeout(Duration::from_millis(lookup.wait_ms), poll).await {
            Ok(reply) => reply,
            Err(_) => {
                let Some(state) = last else {
                    return Ok(unavailable_result(request_id));
                };
                let mut data = if let RequestState::Submitted(reply) = &state
                    && let SubmissionOutcome::Reviewing(id) = reply.outcome
                {
                    reviewing(id, reply.review_progress)
                } else {
                    json!({"request_id":request_id,"state":state})
                };
                data["timed_out"] = true.into();
                Ok(tool_result(data, false))
            }
        }
    }
}

impl ClientSession<'_> {
    async fn client(&self) -> Result<ClientId, Value> {
        let (registration, _) = self.register().await.map_err(host_error)?;
        registration
            .map(|registration| registration.client_scope)
            .ok_or_else(|| {
                host_error(HostError::Unavailable(
                    "External operations unsupported".into(),
                ))
            })
    }

    async fn external(&self, request: ExternalRequest) -> Result<ExternalReply, Value> {
        let host = self
            .host
            .external()
            .ok_or_else(|| error(-32000, "External operations unsupported"))?;
        let read = matches!(
            request,
            ExternalRequest::Observe { .. } | ExternalRequest::Crop { .. }
        );
        let lookup = matches!(request, ExternalRequest::GetResult { .. });
        let sent = Instant::now();
        let reply = host.request(request).await;
        if lookup && matches!(reply, Err(HostError::ProtocolMismatch(_))) {
            // The daemon fences a previous instance's registration by nonce.
            return Ok(ExternalReply::Result(RequestState::Refused(
                control::RefusalCode::ResultUnavailable,
            )));
        }
        // Owner renews at observation access, before capture, crop or traversal can fail.
        let renewed = match &reply {
            Ok(_) => true,
            Err(
                HostError::Io(_)
                | HostError::ProtocolMismatch(_)
                | HostError::Blocked(_)
                | HostError::Control(ControlError::Blocked(_) | ControlError::Unavailable),
            ) => false,
            Err(_) => read,
        };
        if renewed {
            // An expired registration also returns ResultUnavailable on lookup.
            let mut last = self.last_activity.lock().unwrap();
            if sent.duration_since(*last) < control::REGISTRATION_TIMEOUT {
                *last = (*last).max(sent);
            }
        }
        reply.map_err(host_error)
    }
}

impl Dispatcher<'_> {
    async fn status(&self) -> Result<(ControlStatus, Arc<ClientSession<'_>>), Value> {
        let (status, session) = self.read(false).await?;
        if control::blocked(status.state) {
            return Err(blocked(status.state));
        }
        Ok((status, session))
    }

    async fn observe(&self, request: Observe) -> Result<Outbound, Value> {
        let include_image = request.include_image.unwrap_or(true);
        let observe = |client| ExternalRequest::Observe {
            client,
            include_image,
            monitor_id: request.monitor_id.clone(),
            roi: request.roi,
            max_size: request.max_size,
            since_observation_id: request.since_observation_id,
        };
        // Selectors are independent of registration. Reject before any host I/O.
        observe(ClientId(uuid::Uuid::nil()))
            .validate_selectors()
            .map_err(host_error)?;
        // A legacy daemon cannot negotiate external operations in any Session.
        if !include_image
            && self
                .session
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| matches!(s.registration.get(), Some(None)))
        {
            return Err(host_error(HostError::Unavailable(
                "semantic_only unavailable".into(),
            )));
        }
        let (status, session) = self.read(true).await?;
        if control::blocked(status.state) {
            return Err(blocked(status.state));
        }
        let caps = session
            .read_capabilities(status.execution_epoch)
            .await
            .map_err(host_error)?;
        if !include_image {
            let (client, _) = caps.filter(|(_, ops)| ops.semantic_only).ok_or_else(|| {
                host_error(HostError::Unavailable("semantic_only unavailable".into()))
            })?;
            return match session.external(observe(client)).await? {
                ExternalReply::Semantic(snapshot) => {
                    let mut data = json!({"semantic":snapshot});
                    // A semantic traversal can span a scene change. Only check
                    // status again when there is a candidate link to publish.
                    if let Some(hint) = session.view_hint(client, &status, &snapshot)
                        && let Ok(current) = self.host.status().await
                        && session.view_hint(client, &current, &snapshot) == Some(hint)
                    {
                        data["view_correlation"] = json!(hint);
                    }
                    Ok(tool_result(data, false))
                }
                _ => Err(error(-32000, "Expected a semantic snapshot")),
            };
        }

        let (result, viewport) = if let Some((client, ops)) = caps {
            let operation = if let (Some(source), Some(roi)) = (request.source, request.roi) {
                if !ops.crop {
                    return Err(error(-32000, "Crop unavailable"));
                }
                ExternalRequest::Crop {
                    client,
                    source,
                    roi,
                    max_size: request.max_size,
                }
            } else {
                observe(client)
            };
            let ExternalReply::Image { result, viewport } = session.external(operation).await?
            else {
                return Err(error(-32000, "Expected a desktop image"));
            };
            (result, Some(viewport))
        } else {
            if request.source.is_some() {
                return Err(error(-32000, "Crop unavailable"));
            }
            let capture = CaptureRequest {
                monitor_id: request.monitor_id.clone(),
                max_size: request.max_size,
            };
            let since = session
                .views
                .lock()
                .unwrap()
                .last
                .as_ref()
                .filter(|view| {
                    request.since_observation_id == Some(view.id)
                        && status.observation_id == Some(view.id)
                })
                .and_then(|view| view.token.clone());
            (
                self.host
                    .observe_since(capture, request.roi, since)
                    .await
                    .map_err(host_error)?,
                None,
            )
        };
        let correlation = viewport.as_ref().and_then(|view| {
            let (id, window) = match &result {
                ObserveResult::Full(obs) => (obs.observation_id, obs.active_window.as_ref()?),
                ObserveResult::Unchanged {
                    observation_id,
                    active_window,
                    ..
                } => (*observation_id, active_window.as_ref()?),
            };
            let (_, operations) = caps?;
            if !operations.semantic_only
                || view.source.observation_id.get() != id
                || window.id.trim().is_empty()
                || window.app.as_ref().is_none_or(|app| app.trim().is_empty())
            {
                return None;
            }
            Some(ViewCorrelation {
                hint: uuid::Uuid::new_v4(),
                generation: status.generation_id,
                scene: status.scene_revision,
                topology: view.topology_revision,
                window: WindowIdentity::from(window),
            })
        });
        let mut header = envelope(&status);
        match result {
            ObserveResult::Full(mut obs) => {
                let id = obs.observation_id;
                let bounds = obs.bounds;
                let cropped = request.roi.is_some_and(|roi| roi != obs.bounds);
                let token = obs.take_observe_token();
                let monitor_id = token
                    .as_ref()
                    .and_then(|t| t.monitor_id.clone())
                    .or(request.monitor_id);
                let (mut meta, image, bytes) =
                    encode_observation(obs, &session.image_budget).await?;
                header.observation_id = Some(id);
                meta["monitor_id"] = json!(monitor_id);
                meta["max_size"] = json!(request.max_size);
                meta["roi"] = json!(request.roi);
                meta["envelope"] = json!(header);
                if let Some(viewport) = &viewport {
                    meta["viewport"] = json!(viewport);
                }
                if let Some(link) = &correlation {
                    meta["view_correlation"] = json!(link.hint);
                }
                session.views.lock().unwrap().last = Some(SentView {
                    bounds,
                    id,
                    token,
                    source: viewport.map(|v| v.source),
                    cropped,
                    correlation,
                });
                Ok(Outbound {
                    value: image_result(&meta, image),
                    image: Some(ImageReply::Observation { _bytes: bytes }),
                })
            }
            ObserveResult::Unchanged { observation_id, .. } => {
                let mut views = session.views.lock().unwrap();
                let view = views
                    .last
                    .as_mut()
                    .filter(|v| Some(v.id) == request.since_observation_id)
                    .ok_or_else(|| error(-32603, "Missing comparison token"))?;
                view.id = observation_id;
                header.observation_id = Some(observation_id);
                let mut meta =
                    json!({"status":"unchanged","observation_id":observation_id,"envelope":header});
                if let Some(viewport) = viewport {
                    meta["viewport"] = json!(viewport);
                    view.source = Some(viewport.source);
                }
                if let Some(link) = &correlation {
                    meta["view_correlation"] = json!(link.hint);
                }
                view.correlation = correlation;
                Ok(tool_result(meta, false))
            }
        }
    }
}

impl ClientSession<'_> {
    // The immutable registration pins this session's client and host instance.
    // Match only native window identifiers shared by both samples, never titles.
    fn view_hint(
        &self,
        client: ClientId,
        status: &ControlStatus,
        sample: &SemanticSnapshot,
    ) -> Option<uuid::Uuid> {
        let registration = self.registration.get()?.as_ref()?;
        let views = self.views.lock().unwrap();
        let view = views.last.as_ref()?;
        let link = view.correlation.as_ref()?;
        (client == registration.client_scope
            && self.id == status.session_id
            && status.observation_id == Some(view.id)
            && link.generation == status.generation_id
            && link.scene == status.scene_revision
            && sample.binding.surface_id == view.source?.surface_id
            && sample.binding.binding_generation == registration.surface.binding_generation
            && sample.topology_revision == link.topology
            && sample.window.id == link.window.id
            && sample.window.app == link.window.app)
            .then_some(link.hint)
    }

    fn implicit(&self, status: &ControlStatus) -> Envelope {
        let mut header = envelope(status);
        if let Some(view) = self.views.lock().unwrap().last.as_ref() {
            header.observation_id = Some(view.id);
        }
        header
    }

    fn source(
        &self,
        id: RequestId,
        header: Option<&Envelope>,
        status: &ControlStatus,
    ) -> Result<ObservationRef, Value> {
        if header.is_some_and(|h| {
            h.session_id != status.session_id
                || h.generation_id != status.generation_id
                || h.scene_revision != status.scene_revision
        }) {
            return Err(error(-32602, "stale_context"));
        }
        let explicit = header.and_then(|h| h.observation_id);
        let mut views = self.views.lock().unwrap();
        // Resolve an omitted source once. Owner still compares the complete
        // canonical mutation and alone decides whether this is a replay.
        let prior = views.sources.iter().find(|(key, _)| *key == id);
        if let Some((_, source)) = prior
            && explicit.is_none_or(|n| n == source.observation_id.get())
        {
            return Ok(*source);
        }
        let source = views
            .last
            .as_ref()
            .filter(|view| explicit.is_none_or(|n| n == view.id))
            .and_then(|view| view.source)
            .ok_or_else(|| error(-32602, "Observe before a scoped action"))?;
        if prior.is_none() {
            if views.sources.len() == crate::host::MAX_REQUEST_RECORDS {
                views.sources.pop_front();
            }
            views.sources.push_back((id, source));
        }
        Ok(source)
    }
}

impl Dispatcher<'_> {
    async fn act(&self, act: Act) -> Result<Outbound, Value> {
        let options = SubmitOptions {
            post_action: act.post_action,
            return_observation: act.return_observation,
        };
        let action = if let Some(workflow) = act.workflow {
            if act.request_id.is_none()
                || act.coordinates != CoordinateSpace::SourceNormalized
                || act.post_action != PostAction::Automatic
            {
                return Err(error(
                    -32602,
                    "Workflows require request_id, source_normalized coordinates and automatic post_action",
                ));
            }
            control::ControlValidation::workflow(&workflow).map_err(control_error)?;
            ExternalAction::Workflow(workflow)
        } else {
            match (act.action, act.update) {
                (Some(McpAction::Legacy(action)), None) => {
                    ExternalAction::Update(Update::Ready(action))
                }
                (
                    None,
                    Some(
                        update @ (Update::Ready(_)
                        | Update::SemanticAction { .. }
                        | Update::Block(_)),
                    ),
                ) => ExternalAction::Update(update),
                (Some(McpAction::Scoped(command)), None) if options == SubmitOptions::default() => {
                    if let ScopedAction::Hold(hold) = command {
                        ExternalAction::Hold(hold)
                    } else {
                        if act.envelope.is_some()
                            || act.coordinates != CoordinateSpace::SourceNormalized
                        {
                            return Err(error(-32602, "Unexpected action coordinates or envelope"));
                        }
                        let request_id = act
                            .request_id
                            .ok_or_else(|| error(-32602, "Missing request_id"))?;
                        let session = self.current().await?;
                        let client = session.client().await?;
                        let request = match command {
                            ScopedAction::BeginTurn {} => {
                                ExternalRequest::BeginTurn { client, request_id }
                            }
                            ScopedAction::Finish { turn_id } => ExternalRequest::Finish {
                                client,
                                request_id,
                                turn_id,
                            },
                            ScopedAction::Release { step } => ExternalRequest::Release {
                                client,
                                request_id,
                                step,
                            },
                            ScopedAction::Hold(_) => unreachable!(),
                        };
                        return session.result(request, request_id, false).await;
                    }
                }
                _ => return Err(error(-32602, "Provide one action, update or workflow")),
            }
        };
        if let ExternalAction::Update(update) = &action {
            control::ControlValidation::update(update).map_err(control_error)?;
            options
                .validate(Some(GrantOwner::Mcp), update)
                .map_err(host_error)?;
        }
        let (status, session) = self.status().await?;
        let workflow = matches!(action, ExternalAction::Workflow(_));
        if (act.return_observation || workflow)
            && session
                .views
                .lock()
                .unwrap()
                .last
                .as_ref()
                .is_some_and(|v| v.cropped)
        {
            return Err(error(
                -32602,
                "After a crop, omit return_observation and use desktop_observe with roi.",
            ));
        }
        let expanded = match &action {
            ExternalAction::Workflow(_) => options.return_observation,
            ExternalAction::Update(update) => options.extended_post(update),
            _ => false,
        };
        if workflow || expanded {
            let ops = session
                .read_capabilities(status.execution_epoch)
                .await
                .map_err(host_error)?
                .map(|(_, ops)| ops)
                .unwrap_or_default();
            if (workflow && !ops.workflow_v1) || (expanded && !ops.desktop_post_v1) {
                return Err(error(-32000, "Requested desktop operation unavailable"));
            }
        }
        if let Some(request_id) = act.request_id {
            let observation = session.source(request_id, act.envelope.as_ref(), &status)?;
            let client = session.client().await?;
            let action = ActRequest {
                observation,
                coordinates: act.coordinates,
                action,
                options,
            };
            if workflow {
                crate::host::CanonicalMutation::Act(action.clone())
                    .normalized()
                    .map_err(host_error)?;
            }
            return session
                .result(
                    ExternalRequest::Act {
                        client,
                        request_id,
                        action,
                    },
                    request_id,
                    options.return_observation,
                )
                .await;
        }
        let ExternalAction::Update(update) = action else {
            return Err(error(-32602, "Missing request_id"));
        };
        if act.coordinates != CoordinateSpace::SourceNormalized {
            return Err(error(-32602, "View coordinates require request_id"));
        }
        let header = act.envelope.unwrap_or_else(|| session.implicit(&status));
        session.legacy_submit(header, update, options).await
    }

    async fn annotate(&self, annotation: Annotate) -> Result<Outbound, Value> {
        let (status, session) = self.status().await?;
        let base_revision = annotation.base_revision.unwrap_or_else(|| {
            annotation
                .envelope
                .as_ref()
                .map_or(status.scene_revision, |h| h.scene_revision)
        });
        let update = Update::SceneDelta {
            base_revision,
            changes: annotation
                .shapes
                .into_iter()
                .map(|shape| match shape {
                    AnnotationShape::Absolute(shape) => Ok(shape),
                    AnnotationShape::Rectangle { normalized_rect } => {
                        let views = session.views.lock().unwrap();
                        let source = views
                            .last
                            .as_ref()
                            .filter(|v| {
                                annotation
                                    .envelope
                                    .as_ref()
                                    .and_then(|e| e.observation_id)
                                    .is_none_or(|id| id == v.id)
                            })
                            .ok_or_else(|| error(-32602, "stale_context"))?;
                        normalized_rect
                            .resolve(source.bounds)
                            .map_err(|_| error(-32602, "invalid_request"))
                    }
                })
                .collect::<Result<_, _>>()?,
        };
        control::ControlValidation::update(&update).map_err(control_error)?;
        if let Some(request_id) = annotation.request_id {
            if base_revision != status.scene_revision {
                return Err(error(-32602, "stale_context"));
            }
            let observation = session.source(request_id, annotation.envelope.as_ref(), &status)?;
            let client = session.client().await?;
            let Update::SceneDelta { changes, .. } = update else {
                unreachable!()
            };
            let annotation = AnnotationRequest {
                observation,
                coordinates: CoordinateSpace::SourceNormalized,
                changes,
            };
            return session
                .result(
                    ExternalRequest::Annotate {
                        client,
                        request_id,
                        annotation,
                    },
                    request_id,
                    false,
                )
                .await;
        }
        // Legacy scene deltas retain Session ownership across MCP connections.
        // Owner treats them as read-only and never acquires an execution grant.
        let header = annotation
            .envelope
            .unwrap_or_else(|| session.implicit(&status));
        session
            .legacy_submit(header, update, SubmitOptions::default())
            .await
    }
}

impl ClientSession<'_> {
    async fn legacy_submit(
        &self,
        envelope: Envelope,
        update: Update,
        options: SubmitOptions,
    ) -> Result<Outbound, Value> {
        let reply = if let Some(caps) = self.register().await.map_err(host_error)?.0 {
            // Only Owner allocates the internal ordinal. No public request ID
            // is consumed or synthesized for a legacy action or annotation.
            match self
                .request_state(ExternalRequest::LegacySubmit {
                    client: caps.client_scope,
                    envelope,
                    update,
                    options,
                })
                .await?
            {
                RequestState::Submitted(reply) => *reply,
                RequestState::Refused(code) => {
                    let data = control::ResultMsg::Failed(code.label().into()).wire_payload();
                    return Ok(tool_result(data, true));
                }
                _ => return Err(error(-32000, "Expected a submission receipt")),
            }
        } else {
            let owner = (!matches!(update, Update::SceneDelta { .. })).then_some(GrantOwner::Mcp);
            self.host
                .submit_with_options(owner, envelope, update, options)
                .await
                .map_err(host_error)?
        };
        submission_result(reply, options.return_observation, self, Vec::new()).await
    }

    async fn request_state(&self, request: ExternalRequest) -> Result<RequestState, Value> {
        match self.external(request).await? {
            ExternalReply::Result(state) => Ok(state),
            _ => Err(error(-32000, "Expected a request result")),
        }
    }

    async fn result(
        &self,
        request: ExternalRequest,
        request_id: RequestId,
        inline: bool,
    ) -> Result<Outbound, Value> {
        let mut response = self.external(request).await?;
        response.check_workflow_images();
        match response {
            ExternalReply::Workflow { reply, checkpoints } => {
                submission_result(*reply, inline, self, checkpoints).await
            }
            ExternalReply::Result(state) => self.result_reply(state, request_id, inline).await,
            _ => Err(error(-32000, "Expected a request result")),
        }
    }

    async fn result_reply(
        &self,
        state: RequestState,
        request_id: RequestId,
        inline: bool,
    ) -> Result<Outbound, Value> {
        match state {
            RequestState::Submitted(reply) => {
                submission_result(*reply, inline, self, Vec::new()).await
            }
            RequestState::Refused(code @ control::RefusalCode::ConfirmationUnavailable) => {
                let mut data = control::ResultMsg::Failed(code.label().into()).wire_payload();
                data["request_id"] = json!(request_id);
                data["state"] = json!(state);
                Ok(tool_result(data, true))
            }
            state => Ok(tool_result(
                json!({"request_id":request_id,"state":state}),
                matches!(state, RequestState::Refused(_)),
            )),
        }
    }
}

fn unavailable_result(request_id: RequestId) -> Outbound {
    let state = RequestState::Refused(control::RefusalCode::ResultUnavailable);
    tool_result(json!({"request_id":request_id,"state":state}), true)
}

fn reviewing(ReviewId(id): ReviewId, progress: Option<crate::host::ReviewProgress>) -> Value {
    let mut data = json!({"status":"reviewing","review_id":id,"reason":"Awaiting confirmation on the desktop"});
    if let Some(progress) = progress {
        data["review_progress"] = json!(progress);
    }
    data
}

async fn submission_result(
    reply: SubmitReply,
    return_observation: bool,
    session: &ClientSession<'_>,
    checkpoints: Vec<(u8, HostObservation)>,
) -> Result<Outbound, Value> {
    let data = match reply.outcome {
        SubmissionOutcome::Applied {
            receipt,
            verification,
        } => {
            let mut data = match &verification {
                Assessment::NotRequested => json!({"status":"executed"}),
                Assessment::Evidence(verdict) => {
                    json!({"status":"verified", "verdict":verdict, "elapsed_ms":receipt.execution_ms})
                }
                Assessment::Unavailable(reason) => {
                    json!({"status":"applied_unverified","reason":reason,"retryable":false})
                }
            };
            data["observation_id"] = json!(receipt.observation_id);
            data["timings"] = json!({
                "queued_ms":receipt.queued_ms,
                "grounding_ms":receipt.grounding_ms,
                "execution_ms":receipt.execution_ms
            });
            if return_observation {
                let mut output = session
                    .mutation_images(
                        data,
                        false,
                        Vec::new(),
                        reply.observation,
                        true,
                        verification == Assessment::NotRequested,
                    )
                    .await;
                // Single actions have always advanced the implicit legacy
                // envelope before the next pipelined request. A blocked writer
                // must not prevent that request from triggering handoff.
                output.delivered();
                return Ok(output);
            }
            data
        }
        SubmissionOutcome::Planned(plan) => {
            let mut data = json!(plan);
            data["status"] = json!("planned");
            data["executed"] = json!(false);
            data
        }
        SubmissionOutcome::Block(outcome) => {
            let planned = matches!(outcome, control::BlockOutcome::Planned { .. });
            let aborted = matches!(outcome, control::BlockOutcome::Aborted { .. });
            let mut data = control::ResultMsg::Block(outcome).wire_payload();
            if planned {
                data["executed"] = json!(false);
                return Ok(tool_result(data, false));
            }
            if return_observation || !checkpoints.is_empty() {
                return Ok(session
                    .mutation_images(
                        data,
                        aborted,
                        checkpoints,
                        reply.observation.filter(|_| return_observation),
                        return_observation,
                        false,
                    )
                    .await);
            }
            return Ok(tool_result(data, aborted));
        }
        SubmissionOutcome::Reviewing(id) => reviewing(id, reply.review_progress),
        SubmissionOutcome::Rejected(rejection) => {
            return match rejection {
                Rejection::Busy(owner) => Err(host_error(HostError::Busy(owner))),
                Rejection::Blocked(state) => Err(blocked(state)),
                Rejection::Nack {
                    reason,
                    current_generation,
                    current_revision,
                } => Ok(tool_result(
                    json!({"status":"nack","reason":reason,"current_generation":current_generation,"current_revision":current_revision}),
                    true,
                )),
                Rejection::Failed(reason) => Ok(tool_result(
                    control::ResultMsg::Failed(reason).wire_payload(),
                    true,
                )),
                Rejection::Invalid(message) => Err(error(-32602, message)),
            };
        }
    };
    Ok(tool_result(data, false))
}

impl ClientSession<'_> {
    async fn mutation_images(
        &self,
        mut data: Value,
        failed: bool,
        checkpoints: Vec<(u8, HostObservation)>,
        terminal: Option<HostObservation>,
        requested: bool,
        unverified: bool,
    ) -> Outbound {
        let mut receipt = data.clone();
        if unverified {
            receipt["status"] = json!("applied_unverified");
            receipt["verification"] = json!(Assessment::NotRequested);
        }
        let mut images = Vec::new();
        let mut permits = Vec::new();
        let mut metadata = Vec::new();
        for (ordinal, frame) in checkpoints {
            if let Ok((mut meta, image, bytes)) =
                encode_observation(frame, &self.image_budget).await
            {
                meta["step"] = json!(ordinal);
                metadata.push(meta);
                images.push(image);
                permits.push(bytes);
            }
        }
        if !metadata.is_empty() {
            data["checkpoints"] = Value::Array(metadata);
        }
        let mut post = None;
        if let Some(frame) = terminal {
            let id = frame.observation_id;
            let bounds = frame.bounds;
            if let Ok((meta, image, bytes)) = encode_observation(frame, &self.image_budget).await {
                post = Some(PostView {
                    views: self.views.clone(),
                    previous: self.views.lock().unwrap().last.as_ref().map(|last| last.id),
                    bounds,
                    id,
                });
                data["observation"] = meta;
                // Mirror the standalone-observe shape: consumers keyed on
                // the top-level active_window must not read an inline
                // observation as window-less.
                if let Some(active) = data["observation"].get("active_window").cloned() {
                    data["active_window"] = active;
                }
                images.push(image);
                permits.push(bytes);
            }
        }
        if requested && data.get("observation").is_none() {
            if unverified {
                data = receipt.clone();
            }
            data["observation_error"] = json!("Post-action observation unavailable");
            data["retryable"] = json!(false);
        }
        if images.is_empty() {
            return tool_result(data, failed);
        }
        Outbound {
            value: image_content(&data, images, failed),
            image: Some(ImageReply::Mutation {
                data: receipt,
                failed,
                terminal: post,
                _bytes: permits,
            }),
        }
    }
}

// One delivered baseline per client plus bounded references for retries.
// Never retain a screenshot or borrow another recipient's history.
#[derive(Default)]
struct ClientViews {
    last: Option<SentView>,
    sources: VecDeque<(RequestId, ObservationRef)>,
}

struct SentView {
    bounds: crate::desktop::Rect,
    source: Option<ObservationRef>,
    id: u64,
    token: Option<ObserveToken>,
    cropped: bool,
    correlation: Option<ViewCorrelation>,
}

struct ViewCorrelation {
    hint: uuid::Uuid,
    generation: u64,
    scene: u64,
    topology: u64,
    window: WindowIdentity,
}

async fn encode_observation(
    observation: HostObservation,
    budget: &Arc<Semaphore>,
) -> Result<(Value, String, OwnedSemaphorePermit), Value> {
    let image = observation.image;
    // Reserve before allocating Base64. Only ordinary image production can
    // wait here, so Release, Stop, result lookups and cancellation stay live.
    let size = base64::encoded_len(image.len(), true)
        .filter(|&size| size <= MAX_QUEUED_BASE64)
        .ok_or_else(|| error(-32603, "Image exceeds the output limit"))?;
    let bytes = budget
        .clone()
        .acquire_many_owned(size as u32)
        .await
        .map_err(|_| error(-32603, "Image encoder unavailable"))?;
    let ((width, height), data) = tokio::task::spawn_blocking(move || {
        let dimensions = ImageReader::with_format(std::io::Cursor::new(&image), ImageFormat::Jpeg)
            .into_dimensions()?;
        Ok::<_, image::ImageError>((dimensions, STANDARD.encode(image)))
    })
    .await
    .map_err(|_| error(-32603, "Image encoder unavailable"))?
    .map_err(|err| error(-32603, err.to_string()))?;
    let meta = json!({
        "bounds": observation.bounds,
        "monitors": observation.monitors,
        "active_window": observation.active_window,
        "pointer": observation.pointer,
        "width": width,
        "height": height,
        "observation_id": observation.observation_id,
    });
    #[cfg(any(all(test, unix), target_os = "macos"))]
    let meta = {
        let mut meta = meta;
        if let Some(ocr) = observation.ocr {
            meta["ocr"] = json!(ocr);
        }
        meta
    };
    Ok((meta, data, bytes))
}

fn image_result(meta: &Value, data: String) -> Value {
    image_content(meta, [data], false)
}

fn image_content(meta: &Value, images: impl IntoIterator<Item = String>, failed: bool) -> Value {
    // Clients such as Codex CLI drop sibling images if structuredContent is present.
    let mut result = json!({"content":[{"type":"text","text":meta.to_string()}],"isError":failed});
    for data in images {
        let mut image = json!({"type":"image","mimeType":"image/jpeg"});
        image["data"] = Value::String(data);
        result["content"].as_array_mut().unwrap().push(image);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::local::test_host;

    fn tool(id: u64, name: &str, args: Value) -> Value {
        json!({"jsonrpc":"2.0", "id":id, "method":"tools/call", "params":{"name":name, "arguments":args}})
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ocr_metadata_is_optional_and_travels_with_one_image_through_ipc() {
        let (host, _) = test_host().await;
        let mut frame = host.observe(Default::default(), None).await.unwrap();
        let budget = Arc::new(Semaphore::new(MAX_QUEUED_BASE64));
        let (meta, _, _) = encode_observation(frame.clone(), &budget).await.unwrap();
        assert!(meta.get("ocr").is_none());
        let rows = json!({
            "source": "ocr", "truncated": false,
            "rows": [{"text": "sample", "bounds": {"x":1,"y":2,"width":3,"height":4}}]
        });
        frame.ocr = Some(serde_json::from_value(rows.clone()).unwrap());
        let wire = rmp_serde::to_vec_named(&frame).unwrap();
        let (meta, image, _) = encode_observation(rmp_serde::from_slice(&wire).unwrap(), &budget)
            .await
            .unwrap();
        assert_eq!(meta["ocr"], rows);
        assert_eq!(STANDARD.decode(image).unwrap(), frame.image);
        assert!(!format!("{:?}", frame.ocr).contains("sample"));
    }

    #[tokio::test]
    async fn view_coordinate_action_and_get_result_dispatch_only_once() {
        let (host, desktop) = test_host().await;
        let dispatcher = Dispatcher::new(&host);
        let response = dispatcher
            .dispatch(tool(
                1,
                "desktop_observe",
                json!({
                    "roi":{"x":-15,"y":5,"width":30,"height":10},"max_size":[15,5]
                }),
            ))
            .await
            .unwrap();
        let meta: Value =
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let act = tool(
            2,
            "desktop_act",
            json!({
                "request_id":"1", "coordinates":{"view_normalized":meta["viewport"]["view_id"]},
                "action":{"move":{"target":{"point":{"x":0.0,"y":0.0}}}}, "post_action":"client_managed"
            }),
        );
        let applied = dispatcher.dispatch(act.clone()).await.unwrap();
        assert_eq!(applied["result"]["isError"], false, "{applied}");
        let next = dispatcher
            .dispatch(tool(4, "desktop_observe", json!({})))
            .await
            .unwrap();
        assert_eq!(next["result"]["isError"], false);
        assert_eq!(dispatcher.dispatch(act).await.unwrap(), applied);
        let lookup = dispatcher
            .dispatch(tool(3, "session_status", json!({"get_result":"1"})))
            .await
            .unwrap();
        assert_eq!(lookup["result"], applied["result"]);
        let recorded = desktop.recorded();
        let [crate::desktop::Primitive::Move { point }] = recorded.as_slice() else {
            panic!("{recorded:?}")
        };
        assert_eq!(
            point.to_pixel(desktop.observations()[0].bounds).unwrap(),
            (-15, 5)
        );
        dispatcher.retire().await;
        host.stop().await.unwrap();
    }

    #[tokio::test]
    async fn semantic_selectors_reject_before_ipc_and_unsupported_reads_preserve_the_crop() {
        struct NoRequests;
        impl DaemonIpc for NoRequests {
            fn request(
                &self,
                _: crate::daemon::IpcRequest,
            ) -> futures::future::BoxFuture<'_, io::Result<crate::daemon::IpcResponse>>
            {
                panic!("invalid selector reached the daemon")
            }
        }
        let ipc = IpcHost::new(Arc::new(NoRequests));
        let roi = json!({"x":-10,"y":0,"width":20,"height":20});
        for mut args in [
            json!({"roi":roi}),
            json!({"max_size":[10,10]}),
            json!({"monitor_id":"left"}),
            json!({"since_observation_id":1}),
        ] {
            args["include_image"] = false.into();
            let reply = Dispatcher::new(&ipc)
                .dispatch(tool(1, "desktop_observe", args))
                .await
                .unwrap();
            assert_eq!(reply["error"]["code"], -32602);
        }
        let (host, driver) = test_host().await;
        let dispatcher = Dispatcher::new(&host);
        let status = dispatcher
            .dispatch(tool(1, "session_status", json!({})))
            .await
            .unwrap();
        let ops = &status["result"]["structuredContent"]["host_capabilities"]["operations"];
        assert!(ops["semantic_only"].is_boolean());
        let image = dispatcher
            .dispatch(tool(2, "desktop_observe", json!({"roi":roi})))
            .await
            .unwrap();
        let meta: Value =
            serde_json::from_str(image["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(meta["viewport"]["delivered_raster"], json!([20, 20]));
        if ops["semantic_only"] == false {
            let result = dispatcher
                .dispatch(tool(3, "desktop_observe", json!({"include_image": false})))
                .await
                .unwrap();
            assert_eq!(result["error"]["code"], -32000);
        }
        let act = dispatcher.dispatch(tool(4, "desktop_act", json!({
            "action":{"move":{"target":{"point":{"x":0.1,"y":0.1}}}}, "return_observation":true
        }))).await.unwrap();
        assert_eq!(act["error"]["code"], -32602);
        assert_eq!(driver.observations().len(), 1);
        assert!(driver.recorded().is_empty());
        dispatcher.retire().await;
        host.stop().await.unwrap();
    }

    #[tokio::test]
    async fn lookup_and_release_pass_an_unfinished_hold_on_the_same_pipe() {
        use tokio::time::{Duration, timeout};

        let (host, driver) = test_host().await;
        let (client, server) = io::duplex(8192);
        let (read, write) = io::split(server);
        let task = tokio::spawn(serve_rw(
            host.control().clone(),
            BufReader::new(read),
            write,
        ));
        let (read, mut write) = io::split(client);
        let mut lines = BufReader::new(read).lines();
        let read = async |lines: &mut io::Lines<BufReader<io::ReadHalf<io::DuplexStream>>>| {
            let line = timeout(Duration::from_millis(500), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        };
        write_response(
            &mut write,
            tool(
                1,
                "desktop_act",
                json!({"action":{"begin_turn":{}}, "request_id":"1"}),
            ),
            None,
        )
        .await
        .unwrap();
        let begin = read(&mut lines).await;
        assert!(
            begin["result"]["structuredContent"]["state"]["begun"].is_object(),
            "{begin}"
        );
        write_response(&mut write, tool(2, "desktop_observe", json!({})), None)
            .await
            .unwrap();
        assert_eq!(read(&mut lines).await["result"]["isError"], false);
        write_response(&mut write, tool(3, "desktop_act", json!({
            "request_id":"2", "action":{"hold":{"duration_ms":1000,"inputs":{"keys":{"keys":["a"]}}}}
        })), None).await.unwrap();
        timeout(Duration::from_millis(500), async {
            while driver.held_keys().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        write_response(
            &mut write,
            tool(4, "session_status", json!({"get_result":"2"})),
            None,
        )
        .await
        .unwrap();
        let state = read(&mut lines).await;
        assert_eq!(state["id"], 4, "{state}");
        let step = &state["result"]["structuredContent"]["state"]["in_flight"];
        assert!(step["proposal_id"].is_string(), "{state}");
        write_response(
            &mut write,
            tool(
                5,
                "desktop_act",
                json!({
                    "request_id":"3","action":{"release":{"step":step}}
                }),
            ),
            None,
        )
        .await
        .unwrap();
        let release = read(&mut lines).await;
        assert_eq!(
            release["result"]["structuredContent"]["state"], "completed",
            "{release}"
        );
        assert_eq!(read(&mut lines).await["id"], 3);
        assert!(driver.held_keys().is_empty());
        write.shutdown().await.unwrap();
        task.await.unwrap().unwrap();
        host.stop().await.unwrap();
    }

    fn contains_key(value: &Value, needle: &str) -> bool {
        match value {
            Value::Object(map) => {
                map.contains_key(needle) || map.values().any(|entry| contains_key(entry, needle))
            }
            Value::Array(items) => items.iter().any(|entry| contains_key(entry, needle)),
            _ => false,
        }
    }

    #[test]
    fn tool_schemas_require_one_submission_and_keep_action_wire_compatibility() {
        let list = tools();
        assert!(contains_key(list, "oneOf"));
        assert_eq!(list[1]["inputSchema"]["oneOf"].as_array().unwrap().len(), 3);
        let act = list
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "desktop_act")
            .unwrap();
        let action = &act["inputSchema"]["properties"]["action"];
        assert_eq!(action["type"], "object");
        let props = action["properties"].as_object().unwrap();
        for key in [
            "text", "key", "click", "move", "drag", "scroll", "inspect", "wait", "circle", "box",
            "arrow", "label",
        ] {
            assert!(props.contains_key(key), "missing action schema key {key}");
        }
        assert_eq!(props["click"]["properties"]["button"]["type"], "string");
        assert!(
            params::<Act>(json!({
                "action": {
                    "click": {
                        "target": {"point": {"x": 0.5, "y": 0.5}},
                        "button": "left",
                        "count": 1
                    }
                }
            }))
            .is_ok()
        );
        assert!(
            params::<Act>(json!({
                "action": {
                    "circle": {"center": {"x": 0.25, "y": 0.25}, "radius_px": 10.0}
                }
            }))
            .is_ok()
        );
        assert!(params::<Act>(json!({"action": "stop"})).is_ok());
        assert!(params::<Act>(json!({"action": "clear"})).is_ok());
    }

    #[test]
    fn capture_arguments_preserve_monitor_and_resolution() {
        let capture = capture_params(json!({"monitor_id":"right", "max_size":[640, 360]})).unwrap();
        assert_eq!(capture.monitor_id.as_deref(), Some("right"));
        assert_eq!(capture.max_size, Some((640, 360)));
    }

    #[test]
    fn semantic_update_accepts_the_frozen_wire_format_and_rejects_a_remote_confirmation() {
        let update = json!({"semantic_action":{
            "intent":"focus_window", "target":"Notes", "expected_effect":"Notes has focus"
        }});
        let args: Act = params(json!({"update":update})).unwrap();
        assert!(
            matches!(args.update, Some(Update::SemanticAction { target, .. }) if target == "Notes")
        );
        assert!(params::<Act>(json!({"update":update, "confirm":true})).is_err());
    }
}

#[tokio::test]
async fn retiring_an_aborted_image_keeps_the_error_and_receipt() {
    let budget = Arc::new(Semaphore::new(10));
    let data = json!({"status":"block","outcome":{"status":"aborted","completed_steps":1,"planned_steps":2}});
    let mut output = Outbound {
        value: json!({"id":4,"jsonrpc":"2.0","result":image_content(&data, ["jpeg".to_owned()], true)}),
        image: Some(ImageReply::Mutation {
            data: data.clone(),
            failed: true,
            terminal: None,
            _bytes: vec![budget.clone().acquire_many_owned(10).await.unwrap()],
        }),
    };
    output.retire_image();
    assert_eq!(output.value["result"]["isError"], true);
    assert_eq!(
        output.value["result"]["structuredContent"]["outcome"],
        data["outcome"]
    );
    assert!(!output.value.to_string().contains("jpeg"));
    assert_eq!(budget.available_permits(), 10);
}

#[tokio::test]
async fn only_a_flushed_terminal_image_moves_the_client_baseline() {
    let (host, _) = crate::host::local::test_host().await;
    let budget = Arc::new(Semaphore::new(MAX_QUEUED_BASE64));
    let client = ClientSession::new(&host, String::new(), budget.clone());
    let terminal = host.observe(Default::default(), None).await.unwrap();
    let id = terminal.observation_id;
    for retired in [true, false] {
        let mut output = client
            .mutation_images(
                json!({"status":"block"}),
                false,
                Vec::new(),
                Some(terminal.clone()),
                true,
                false,
            )
            .await;
        output.value = json!({"jsonrpc":"2.0","id":1,"result":output.value});
        assert!(client.views.lock().unwrap().last.is_none());
        if retired {
            output.retire_image();
        }
        let (wire, _) = write_response(Vec::new(), output, None).await.unwrap();
        let reply: Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(
            reply["result"]["content"].as_array().unwrap().len(),
            if retired { 1 } else { 2 }
        );
        assert_eq!(
            client.views.lock().unwrap().last.as_ref().map(|v| v.id),
            (!retired).then_some(id)
        );
        assert_eq!(budget.available_permits(), MAX_QUEUED_BASE64);
    }
}
