//! A library keeps only the latest publication. Slow subscribers can always catch up over HTTP.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    extract::{
        Path, Query, State,
        rejection::QueryRejection,
        ws::{
            CloseFrame, Message, WebSocket, WebSocketUpgrade, rejection::WebSocketUpgradeRejection,
        },
    },
    http::{HeaderMap, header},
    response::Response,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};

use super::{Error, Head, Result, SyncService, changes, library};
use crate::auth::{self, Principal, now};

#[derive(Default)]
pub(super) struct Hub {
    rooms: Mutex<HashMap<(String, String), Room>>,
}

#[derive(Default)]
struct Room {
    devices: HashMap<String, usize>,
    peers: watch::Sender<usize>,
    latest: watch::Sender<Option<Publication>>,
    state: watch::Sender<(i64, StateChange)>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum StateChange {
    #[default]
    Active,
    Trashed,
    Purged,
}

#[derive(Clone)]
struct Publication {
    device: String,
    from: Option<String>,
    head: Head,
}

struct Subscription {
    hub: Arc<Hub>,
    key: (String, String),
    device: String,
    peers: watch::Receiver<usize>,
    latest: watch::Receiver<Option<Publication>>,
    state: watch::Receiver<(i64, StateChange)>,
}

impl Hub {
    fn subscribe(self: &Arc<Self>, p: &Principal, id: &str) -> Result<Subscription> {
        let device = p.device_id.clone().ok_or(auth::Error::Unauthorized)?;
        let key = (p.user_id.clone(), id.to_owned());
        let mut rooms = self.rooms.lock().unwrap();
        let room = rooms.entry(key.clone()).or_default();
        *room.devices.entry(device.clone()).or_default() += 1;
        room.peers
            .send_if_modified(|n| adjust(n, room.devices.len()));
        Ok(Subscription {
            hub: self.clone(),
            key,
            device,
            peers: room.peers.subscribe(),
            latest: room.latest.subscribe(),
            state: room.state.subscribe(),
        })
    }

    pub(super) fn change(&self, user: &str, id: &str, rev: i64, state: StateChange) {
        let rooms = self.rooms.lock().unwrap();
        if let Some(room) = rooms.get(&(user.to_owned(), id.to_owned())) {
            // Notifications can resume on a different task after a later transition has committed.
            room.state.send_if_modified(|previous| {
                if previous.0 >= rev {
                    return false;
                }
                *previous = (rev, state);
                true
            });
        }
    }

    pub(super) fn publish(&self, p: &Principal, id: &str, from: Option<String>, head: Head) {
        let rooms = self.rooms.lock().unwrap();
        if let Some(room) = rooms.get(&(p.user_id.clone(), id.to_owned())) {
            room.latest.send_if_modified(|previous| {
                if previous.as_ref().is_some_and(|v| v.head.seq >= head.seq) {
                    return false;
                }
                *previous = Some(Publication {
                    device: p.device_id.clone().unwrap_or_default(),
                    from,
                    head,
                });
                true
            });
        }
    }
}

fn adjust(n: &mut usize, devices: usize) -> bool {
    let others = devices.saturating_sub(1);
    std::mem::replace(n, others) != others
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut rooms = self.hub.rooms.lock().unwrap();
        let room = rooms.get_mut(&self.key).unwrap();
        let count = room.devices.get_mut(&self.device).unwrap();
        *count -= 1;
        if *count == 0 {
            room.devices.remove(&self.device);
        }
        if room.devices.is_empty() {
            rooms.remove(&self.key);
        } else {
            room.peers
                .send_if_modified(|n| adjust(n, room.devices.len()));
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Options {
    protocol: Option<String>,
    #[serde(default)]
    caps: String,
}

pub(super) async fn upgrade(
    State(s): State<SyncService>,
    Path(id): Path<String>,
    headers: HeaderMap,
    query: std::result::Result<Query<Options>, QueryRejection>,
    socket: std::result::Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response> {
    let Query(options) = query.map_err(|_| Error::Invalid)?;
    let web = headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL);
    if options.protocol.as_deref().is_some_and(|v| v != "4")
        || (web && options.protocol.is_none())
        || (!web && !headers.contains_key("quiet-protocol"))
    {
        return Err(auth::Error::Upgrade.into());
    }
    let token = if web {
        // The common origin policy runs before this handler. Browser credentials additionally require an Origin.
        if !headers.contains_key(header::ORIGIN) || headers.contains_key(header::AUTHORIZATION) {
            return Err(auth::Error::Forbidden.into());
        }
        browser_token(&headers)?
    } else {
        auth::bearer(&headers)?
    };
    let p = s.auth.authenticate(token, "device").await?;
    library::head(&s, &p.user_id, &id).await?;
    let mut ws = socket.map_err(|_| Error::Invalid)?;
    if web {
        ws = ws.protocols(["quiet"]);
    }
    Ok(ws
        .max_message_size(8192)
        .max_frame_size(8192)
        .on_upgrade(move |socket| serve(s, p, id, options, socket)))
}

fn browser_token(headers: &HeaderMap) -> Result<&str> {
    let mut quiet = false;
    let mut token = None;
    for value in headers.get_all(header::SEC_WEBSOCKET_PROTOCOL) {
        for item in value
            .to_str()
            .map_err(|_| Error::Invalid)?
            .split(',')
            .map(str::trim)
        {
            if item == "quiet" {
                quiet = true;
            } else if let Some(raw) = item.strip_prefix("bearer.")
                && token.replace(raw).is_some()
            {
                return Err(auth::Error::Unauthorized.into());
            }
        }
    }
    token
        .filter(|_| quiet)
        .ok_or(auth::Error::Unauthorized.into())
}

async fn serve(s: SyncService, p: Principal, id: String, options: Options, mut socket: WebSocket) {
    let mut stop = s.stop.clone();
    let mut revoked = s.auth.revoked.subscribe();
    let Ok(mut sub) = s.live.subscribe(&p, &id) else {
        return;
    };
    let code = {
        let relay = relay(&s, &p, &id, &options, &mut sub, &mut socket);
        tokio::pin!(relay);
        // Suspend delivery during the initial authorization check and every subsequent recheck. A lagged receiver also rechecks.
        'authorize: loop {
            let until = match s.auth.expires(&p).await {
                Ok(time) => time,
                Err(auth::Error::Unauthorized) => break 4401,
                Err(_) => break 1011,
            };
            loop {
                let wait = Duration::from_millis((until - now()).max(0) as u64);
                if wait.is_zero() {
                    continue 'authorize;
                }
                tokio::select! {
                    biased;
                    _ = stop.changed() => break 'authorize 1001,
                    change = revoked.recv() => {
                        if change.is_ok_and(|user| user.as_ref() != p.user_id) {
                            continue;
                        }
                        continue 'authorize;
                    }
                    _ = sleep(wait) => continue 'authorize,
                    result = &mut relay => break 'authorize match result {
                        Ok(()) => return,
                        Err(Error::NotFound) => 4410,
                        Err(Error::Auth(auth::Error::Unauthorized)) => 4401,
                        Err(_) => 1011,
                    }
                }
            }
        }
    };
    drop(sub);
    let close = CloseFrame {
        code,
        reason: "".into(),
    };
    let _ = timeout(
        Duration::from_secs(1),
        socket.send(Message::Close(Some(close))),
    )
    .await;
}

fn text_head(head: &Head) -> Message {
    Message::Text(
        json!({"type":"head","commit":head.commit,"seq":head.seq})
            .to_string()
            .into(),
    )
}

async fn send(socket: &mut WebSocket, message: Message) -> Result<()> {
    timeout(Duration::from_secs(10), socket.send(message))
        .await
        .map_err(|_| Error::Unavailable)?
        .map_err(|_| Error::Unavailable)
}

// Tungstenite answers control frames automatically. The web client sends JSON heartbeats.
async fn heartbeat(socket: &mut WebSocket) -> Option<Message> {
    while let Some(Ok(message)) = socket.recv().await {
        match message {
            Message::Close(_) => break,
            Message::Text(t)
                if serde_json::from_str::<Value>(&t).is_ok_and(|v| v["type"] == "ping") =>
            {
                return Some(Message::Text(r#"{"type":"pong"}"#.into()));
            }
            _ => {}
        }
    }
    None
}

async fn relay(
    s: &SyncService,
    p: &Principal,
    id: &str,
    options: &Options,
    sub: &mut Subscription,
    socket: &mut WebSocket,
) -> Result<()> {
    let mut state = sub.state.clone();
    loop {
        let (_, phase) = *state.borrow_and_update();
        if phase == StateChange::Purged {
            return Err(Error::NotFound);
        }
        // Pause immediately, including an incremental read in progress. A restored room starts again with its latest HEAD.
        tokio::select! {
            biased;
            _ = state.changed() => continue,
            result = async {
                if phase == StateChange::Trashed {
                    while let Some(pong) = heartbeat(socket).await {
                        send(socket, pong).await?;
                    }
                    Ok(())
                } else {
                    active(s, p, id, options, sub, socket).await
                }
            } => return result,
        }
    }
}

async fn active(
    s: &SyncService,
    p: &Principal,
    id: &str,
    options: &Options,
    sub: &mut Subscription,
    socket: &mut WebSocket,
) -> Result<()> {
    let peers = options.caps.split(',').any(|c| c == "peers");
    let binary = options.caps.split(',').any(|c| c == "changes");
    let head = library::head(s, &p.user_id, id).await?;
    let mut seq = head.seq;
    send(socket, text_head(&head)).await?;
    if peers {
        sub.peers.mark_changed();
    }
    loop {
        let message = tokio::select! {
            _ = sub.latest.changed() => {
                let Some(event) = sub.latest.borrow_and_update().clone() else { continue };
                if event.head.seq <= seq { continue; }
                seq = event.head.seq;
                if event.device == sub.device { continue; }
                let mut message = text_head(&event.head);
                if binary && let Ok(Ok(data)) = timeout(Duration::from_secs(2), incremental(s, p, &event)).await && data.len() <= 1000 * 1024 {
                    message = Message::Binary(data.into());
                }
                s.auth.expires(p).await?;
                message
            },
            _ = sub.peers.changed(), if peers => {
                let count = *sub.peers.borrow_and_update();
                Message::Text(json!({"type":"peers","devices":count}).to_string().into())
            },
            pong = heartbeat(socket) => match pong {
                Some(message) => message,
                None => return Ok(()),
            },
        };
        send(socket, message).await?;
    }
}

async fn incremental(s: &SyncService, p: &Principal, event: &Publication) -> Result<Vec<u8>> {
    let _buffer = s.buffers.try_acquire().map_err(|_| Error::Unavailable)?;
    let _guard = s.gc_lock(&p.user_id).read_owned().await;
    changes::encode(
        s,
        &p.user_id,
        &event.head,
        event.from.as_deref(),
        event.head.commit.as_deref(),
        256 << 10,
        true,
    )
    .await
}
