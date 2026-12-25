//! Coordination of the users editing a project at the same time: per-field edit locks, presence
//! and notifications about changes saved via the REST API.
//!
//! Every editor tab opens one websocket per project ([`collab`]), a "connection", and reconnects
//! with the same tab id after losing it. The connections of a project share a room in the
//! [`CollabManager`]. A connection may lock top level fields of
//! sections ([`FieldKey`]) for a lease of [`LEASE`], renewed while the field is edited; fields
//! locked by another connection are rejected by `PATCH /sections` (see
//! [`CollabManager::check_writable`]). The values are still written via REST, whose requests name
//! the tab they come from ([`CollabConn`]); the socket only carries locks, presence and the
//! notifications the handlers publish after their commit.
//!
//! The messages of a room are delivered in the order of the commits (see [`Ticket`]): a message
//! sent while writes are pending waits for their notifications. A connection that gets a lock has
//! been told every value written before it was granted.
//!
//! Protocol: JSON text frames, [`ClientMsg`] from the client and [`ServerMsg`] from the server,
//! tagged by `type`.

use crate::db::repositories::{DbError, persons, project_sections, users};
use crate::templates_editor::template::{Field, ProjectViews, TemplateLayout};
use crate::templates_editor::values::{self, Reconciled};
use crate::permissions::{AuthorizedProject, ProjectResource, Resource, id_segment};
use crate::projects::websocket::{HEARTBEAT_INTERVAL, HEARTBEAT_TIMEOUT};
use crate::session::session_guard::Session;
use crate::templates_editor::template::{FieldValue, FieldValues};
use crate::utils::api_helpers::{ApiError, ApiErrorType};
use dashmap::DashMap;
use rocket::State;
use rocket::futures::{SinkExt, StreamExt};
use rocket::request::{FromRequest, Outcome};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use uuid::Uuid;
use vb_exchange::projects::Person;

/// How long a lock is held without being renewed
pub const LEASE: Duration = Duration::from_secs(30);

/// How long the holder of a lock that is taken over may still save its last changes before the
/// lock moves to the requester
pub const TAKEOVER_GRACE: Duration = Duration::from_secs(2);

/// Interval of the reaper ending expired leases and due takeovers, see [`CollabManager::reap`]
const REAP_INTERVAL: Duration = Duration::from_secs(1);

/// How long a connection trusts the top level fields of a section it looked up, see
/// [`project_sections::top_level_fields`]
const FIELDS_CACHE: Duration = Duration::from_secs(10);

/// Capacity of the broadcast channel of a room. A connection lagging further behind is closed and
/// resyncs on reconnect.
const ROOM_CAPACITY: usize = 256;

/// What a lock is held on: a top level field of a section
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct FieldKey {
    pub section_id: Uuid,
    pub field: String,
}

/// A connection, as shown to the others as holder of a lock
#[derive(Serialize, Clone, Debug, PartialEq)]
#[cfg_attr(test, derive(Deserialize))]
pub struct Holder {
    pub conn_id: Uuid,
    pub user_id: Uuid,
    /// Display name of the user
    pub name: String,
    /// CSS hex color of the user, the same for all of its connections
    pub color: String,
}

impl Holder {
    /// The holder info of the connection `conn_id` of the user, with the user's color
    pub fn new(conn_id: Uuid, user_id: Uuid, name: String) -> Self {
        Holder {
            conn_id,
            user_id,
            name,
            color: user_color(user_id),
        }
    }
}

/// A deterministic color of the user: a hue derived from the id, with a saturation and lightness
/// that keep it readable as background of white text
fn user_color(user_id: Uuid) -> String {
    let hue = (user_id.as_u128() % 360) as f64 / 60.0;
    let (saturation, lightness) = (0.65, 0.42);
    let chroma = (1.0 - (2.0 * lightness - 1.0f64).abs()) * saturation;
    let x = chroma * (1.0 - (hue % 2.0 - 1.0).abs());
    let (r, g, b) = match hue as u8 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let m = lightness - chroma / 2.0;
    let byte = |c: f64| ((c + m) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}", byte(r), byte(g), byte(b))
}

/// A connection in the presence list
#[derive(Serialize, Clone, Debug, PartialEq)]
#[cfg_attr(test, derive(Deserialize))]
pub struct Client {
    #[serde(flatten)]
    pub holder: Holder,
    /// The section the connection shows, see [`ClientMsg::ViewSection`]
    pub section_id: Option<Uuid>,
    /// The browser tab of the connection, kept over reconnects, see [`CollabManager::join`]. Only
    /// the tab itself knows it.
    #[serde(skip)]
    tab: Uuid,
}

/// A held lock, as listed in [`ServerMsg::Welcome`] and told by [`ServerMsg::Locked`] and
/// [`ServerMsg::LockDenied`]
#[derive(Serialize, Clone, Debug, PartialEq)]
#[cfg_attr(test, derive(Deserialize))]
pub struct HeldLock {
    #[serde(flatten)]
    pub key: FieldKey,
    pub holder: Holder,
}

/// Fields locked by other connections, by section id and field name, answered as
/// [`crate::utils::api_helpers::ApiErrorType::FieldsLocked`]
pub type LockedFields = BTreeMap<Uuid, BTreeMap<String, Holder>>;

impl From<LockedFields> for ApiError {
    fn from(locked: LockedFields) -> Self {
        ApiErrorType::FieldsLocked(serde_json::to_value(locked).expect("serializable")).into()
    }
}

/// The top level values of a section a write changed, by field name; `None` for removed ones
pub type ChangedValues = HashMap<String, Option<FieldValue>>;

/// The changed top level values of a section as the editor gets them from `get_section`: each
/// changed field is in both maps, with its value in the one it belongs to now and `None` in the
/// other (and in both if it was removed). Clients merge them into what they have.
#[derive(Serialize, Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(Deserialize))]
pub struct SectionChange {
    pub section_id: Uuid,
    /// The values that fit the view's fields, with the parts of groups and list rows the editor
    /// can't show left out (see `values::split_values`)
    pub values: ChangedValues,
    /// The values that don't fit the view's fields (any more), e.g. one moved aside by a write
    pub orphaned_values: ChangedValues,
}

impl SectionChange {
    /// Splits the changed values of the section with the view's `fields`, `None` if the section
    /// doesn't fit the layout any more (all of its values are orphaned then)
    pub fn new(
        section_id: Uuid,
        fields: Option<&[Field]>,
        changed: impl IntoIterator<Item = (String, Option<FieldValue>)>,
    ) -> Self {
        let mut change = SectionChange {
            section_id,
            values: ChangedValues::new(),
            orphaned_values: ChangedValues::new(),
        };
        for (name, value) in changed {
            let (mut shown, mut orphaned) = match (fields, value) {
                (_, None) => (FieldValues::default(), FieldValues::default()),
                (Some(fields), Some(value)) => values::split_values(
                    fields,
                    FieldValues(HashMap::from([(name.clone(), value)])),
                ),
                (None, Some(value)) => (
                    FieldValues::default(),
                    FieldValues(HashMap::from([(name.clone(), value)])),
                ),
            };
            change.values.insert(name.clone(), shown.0.remove(&name));
            let orphaned = orphaned.0.remove(&name);
            change.orphaned_values.insert(name, orphaned);
        }
        change
    }
}

/// Messages of a client
#[derive(Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// Locks the field, answered with [`ServerMsg::LockGranted`] or [`ServerMsg::LockDenied`]
    Lock(FieldKey),
    /// Extends the lease of a lock the connection holds
    Renew(FieldKey),
    /// Releases a lock the connection holds, or withdraws its pending takeover of it
    Unlock(FieldKey),
    /// Takes the lock over from its holder, after the holder unlocked it or [`TAKEOVER_GRACE`]
    TakeOver(FieldKey),
    /// The section the connection shows (presence)
    ViewSection { section_id: Option<Uuid> },
}

/// Messages of the server. The notifications about changes are not sent to the connection whose
/// request caused them (see [`CollabConn`]).
#[derive(Serialize, Debug, Clone)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    /// The first message of a connection: its id and the state of the room, including itself
    Welcome {
        conn_id: Uuid,
        user_id: Uuid,
        locks: Vec<HeldLock>,
        clients: Vec<Client>,
    },
    LockGranted(FieldKey),
    LockDenied(HeldLock),
    /// To everyone but the new holder
    Locked(HeldLock),
    /// To everyone, including the former holder
    Unlocked(FieldKey),
    /// To the holder of a lock that `by` takes over: it should save the field and unlock it
    LockRevoked {
        #[serde(flatten)]
        key: FieldKey,
        by: Holder,
    },
    /// Stored top level values of a section changed, split like `get_section` (see
    /// [`SectionChange`]), and the persons the shown ones reference
    ValuesChanged {
        #[serde(flatten)]
        change: SectionChange,
        persons: HashMap<Uuid, Person>,
    },
    /// Sections were added or moved, clients fetch the tree again
    TreeChanged,
    /// Sections were deleted, clients fetch the tree again
    SectionDeleted {
        section_ids: Vec<Uuid>,
    },
    /// The template of the project changed, clients reload. `by` is the user's display name.
    TemplateChanged {
        by: Option<String>,
    },
    PresenceJoined {
        client: Client,
    },
    PresenceLeft {
        conn_id: Uuid,
    },
    PresenceMoved {
        conn_id: Uuid,
        section_id: Option<Uuid>,
    },
    Error {
        status: u16,
        message: String,
    },
}

/// A message on the broadcast channel of a room with the connections that forward it
#[derive(Debug)]
pub struct Delivery {
    /// Only to this connection
    to: Option<Uuid>,
    /// Not to this connection
    skip: Option<Uuid>,
    /// The [`ServerMsg`] as JSON, serialized once for all connections
    pub text: String,
}

impl Delivery {
    /// Whether the connection `conn_id` forwards the message to its client
    pub fn is_for(&self, conn_id: Uuid) -> bool {
        self.to.is_none_or(|to| to == conn_id) && self.skip != Some(conn_id)
    }
}

/// A lock held by a connection
struct Lease {
    holder: Holder,
    expires: Instant,
    /// A pending [`ClientMsg::TakeOver`]
    takeover: Option<Takeover>,
}

struct Takeover {
    to: Holder,
    /// When the lock moves to `to` even if the holder didn't unlock it
    deadline: Instant,
}

/// The connections of a project
struct ProjectRoom {
    /// Tells a room apart from one created later for the project, see [`Ticket`]
    id: Uuid,
    tx: broadcast::Sender<Arc<Delivery>>,
    clients: HashMap<Uuid, Client>,
    locks: HashMap<FieldKey, Lease>,
    /// The messages waiting for the notifications of earlier writes, by [`Ticket`] number: a
    /// write's are `None` until it ended, messages sent meanwhile get a number of their own (see
    /// [`ProjectRoom::send`]). Sent in the order of the numbers.
    queued: BTreeMap<u64, Option<Vec<Delivery>>>,
    next_ticket: u64,
}

impl ProjectRoom {
    fn new() -> Self {
        ProjectRoom {
            id: Uuid::new_v4(),
            tx: broadcast::channel(ROOM_CAPACITY).0,
            clients: HashMap::new(),
            locks: HashMap::new(),
            queued: BTreeMap::new(),
            next_ticket: 0,
        }
    }

    /// Whether the room can go: no connections and no write waiting to notify them
    fn unused(&self) -> bool {
        self.clients.is_empty() && self.queued.is_empty()
    }

    /// See [`CollabManager::conn_of_tab`]
    fn conn_of_tab(&self, tab: Uuid, user_id: Uuid) -> Option<Uuid> {
        self.clients
            .values()
            .find(|client| client.tab == tab && client.holder.user_id == user_id)
            .map(|client| client.holder.conn_id)
    }

    /// Sends `msg` to `to` (everyone if `None`) except `skip`, after the notifications of the
    /// writes pending (see [`Ticket`]). Called while the room is borrowed, so the order of the
    /// messages is the order of the changes.
    fn send(&mut self, to: Option<Uuid>, skip: Option<Uuid>, msg: ServerMsg) {
        let text = serde_json::to_string(&msg).expect("serializable");
        let delivery = Delivery { to, skip, text };
        if self.queued.is_empty() {
            // no receivers is fine
            let _ = self.tx.send(Arc::new(delivery));
        } else {
            let number = self.next_ticket;
            self.next_ticket += 1;
            self.queued.insert(number, Some(vec![delivery]));
        }
    }

    /// Gives the free `key` to `holder`
    fn grant(&mut self, key: FieldKey, holder: Holder, now: Instant) {
        let conn_id = holder.conn_id;
        self.send(Some(conn_id), None, ServerMsg::LockGranted(key.clone()));
        self.send(
            None,
            Some(conn_id),
            ServerMsg::Locked(HeldLock {
                key: key.clone(),
                holder: holder.clone(),
            }),
        );
        self.locks.insert(
            key,
            Lease {
                holder,
                expires: now + LEASE,
                takeover: None,
            },
        );
    }

    /// Removes the lock without handing it to a pending takeover
    fn remove(&mut self, key: &FieldKey) -> Option<Lease> {
        let lease = self.locks.remove(key)?;
        self.send(None, None, ServerMsg::Unlocked(key.clone()));
        Some(lease)
    }

    /// Ends the lease of `key`; the requester of a pending takeover gets the lock
    fn release(&mut self, key: &FieldKey, now: Instant) {
        if let Some(Lease {
            takeover: Some(takeover),
            ..
        }) = self.remove(key)
            && self.clients.contains_key(&takeover.to.conn_id)
        {
            self.grant(key.clone(), takeover.to, now);
        }
    }

    /// The lease of `key`, after ending it if it expired
    fn current(&mut self, key: &FieldKey, now: Instant) -> Option<&mut Lease> {
        if self
            .locks
            .get(key)
            .is_some_and(|lease| lease.expires <= now)
        {
            self.release(key, now);
        }
        self.locks.get_mut(key)
    }
}

/// The rooms of all projects with connected clients. Rooms live in memory: like the documents of
/// [`crate::projects::websocket::WebsocketManager`], this works for a single server process only.
///
/// All methods are synchronous; the room is borrowed only within them, so no DashMap guard is
/// ever held across an `.await`. Methods taking `now` get the current time from the caller, which
/// lets the tests move time.
#[derive(Default)]
pub struct CollabManager {
    rooms: DashMap<Uuid, ProjectRoom>,
}

impl CollabManager {
    /// Starts the task ending expired leases and due takeovers (see [`Self::reap`]), every
    /// [`REAP_INTERVAL`]
    pub fn spawn_reaper(self: &Arc<Self>) {
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(REAP_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                manager.reap(Instant::now());
            }
        });
    }

    /// Adds the connection of `holder` from the browser tab `tab` to the room of the project
    /// (creating it). Returns the [`ServerMsg::Welcome`] for it and the receiver of the room's
    /// messages, subscribed before the snapshot was taken, so nothing is missed. The others get
    /// [`ServerMsg::PresenceJoined`].
    ///
    /// A connection of the same tab and user still in the room (one the tab lost, which the
    /// server didn't notice yet) is replaced: its locks (with their leases) and the takeovers it
    /// requested move to the new connection, the others get [`ServerMsg::PresenceLeft`] for it and
    /// [`ServerMsg::Locked`] with the new holder. Its later [`Self::leave`] does nothing then.
    pub fn join(
        &self,
        project_id: Uuid,
        holder: Holder,
        tab: Uuid,
    ) -> (ServerMsg, broadcast::Receiver<Arc<Delivery>>) {
        let mut room = self
            .rooms
            .entry(project_id)
            .or_insert_with(ProjectRoom::new);
        let rx = room.tx.subscribe();
        let conn_id = holder.conn_id;
        let user_id = holder.user_id;
        let old = room.conn_of_tab(tab, user_id);
        let client = Client {
            holder: holder.clone(),
            section_id: None,
            tab,
        };
        room.clients.insert(conn_id, client.clone());
        room.send(None, Some(conn_id), ServerMsg::PresenceJoined { client });
        if let Some(old) = old {
            room.clients.remove(&old);
            room.send(
                None,
                Some(conn_id),
                ServerMsg::PresenceLeft { conn_id: old },
            );
            let mut moved = Vec::new();
            for (key, lease) in &mut room.locks {
                if lease.holder.conn_id == old {
                    lease.holder = holder.clone();
                    moved.push(key.clone());
                }
                if let Some(takeover) = &mut lease.takeover
                    && takeover.to.conn_id == old
                {
                    takeover.to = holder.clone();
                }
            }
            for key in moved {
                room.send(
                    None,
                    Some(conn_id),
                    ServerMsg::Locked(HeldLock {
                        key,
                        holder: holder.clone(),
                    }),
                );
            }
        }
        let welcome = ServerMsg::Welcome {
            conn_id,
            user_id,
            locks: room
                .locks
                .iter()
                .map(|(key, lease)| HeldLock {
                    key: key.clone(),
                    holder: lease.holder.clone(),
                })
                .collect(),
            clients: room.clients.values().cloned().collect(),
        };
        (welcome, rx)
    }

    /// Removes the connection: its locks are released (moving to pending takeovers), takeovers it
    /// requested are withdrawn, the others get [`ServerMsg::PresenceLeft`]. The room is removed
    /// with its last connection. Nothing happens for a connection no longer in the room, e.g. one
    /// replaced by a resuming connection (see [`Self::join`]).
    pub fn leave(&self, project_id: Uuid, conn_id: Uuid, now: Instant) {
        let Some(mut room) = self.rooms.get_mut(&project_id) else {
            return;
        };
        if room.clients.remove(&conn_id).is_none() {
            return;
        }
        for lease in room.locks.values_mut() {
            if lease
                .takeover
                .as_ref()
                .is_some_and(|takeover| takeover.to.conn_id == conn_id)
            {
                lease.takeover = None;
            }
        }
        let held: Vec<FieldKey> = room
            .locks
            .iter()
            .filter(|(_, lease)| lease.holder.conn_id == conn_id)
            .map(|(key, _)| key.clone())
            .collect();
        for key in held {
            room.release(&key, now);
        }
        room.send(None, None, ServerMsg::PresenceLeft { conn_id });
        drop(room);
        self.rooms.remove_if(&project_id, |_, room| room.unused());
    }

    /// Handles a message of the connection. The caller checked that a field to lock is a top level
    /// field of a section of the project. Messages of connections not in the room are ignored.
    pub fn handle(&self, project_id: Uuid, conn_id: Uuid, msg: ClientMsg, now: Instant) {
        let Some(mut room) = self.rooms.get_mut(&project_id) else {
            return;
        };
        let Some(me) = room
            .clients
            .get(&conn_id)
            .map(|client| client.holder.clone())
        else {
            return;
        };
        let take_over = matches!(msg, ClientMsg::TakeOver(_));
        match msg {
            ClientMsg::Lock(key) | ClientMsg::TakeOver(key) => match room.current(&key, now) {
                None => room.grant(key, me, now),
                Some(lease) if lease.holder.conn_id == conn_id => {
                    lease.expires = now + LEASE;
                    room.send(Some(conn_id), None, ServerMsg::LockGranted(key));
                }
                Some(lease) if !take_over => {
                    let holder = lease.holder.clone();
                    room.send(
                        Some(conn_id),
                        None,
                        ServerMsg::LockDenied(HeldLock { key, holder }),
                    );
                }
                Some(lease) => {
                    let holder = lease.holder.clone();
                    let replaced = lease.takeover.replace(Takeover {
                        to: me.clone(),
                        deadline: now + TAKEOVER_GRACE,
                    });
                    // a takeover requested earlier by another connection is refused
                    if let Some(replaced) = replaced
                        && replaced.to.conn_id != conn_id
                    {
                        room.send(
                            Some(replaced.to.conn_id),
                            None,
                            ServerMsg::LockDenied(HeldLock {
                                key: key.clone(),
                                holder: holder.clone(),
                            }),
                        );
                    }
                    room.send(
                        Some(holder.conn_id),
                        None,
                        ServerMsg::LockRevoked { key, by: me },
                    );
                }
            },
            ClientMsg::Renew(key) => {
                if let Some(lease) = room.current(&key, now)
                    && lease.holder.conn_id == conn_id
                {
                    lease.expires = now + LEASE;
                }
            }
            ClientMsg::Unlock(key) => match room.locks.get_mut(&key) {
                Some(lease) if lease.holder.conn_id == conn_id => room.release(&key, now),
                Some(lease)
                    if lease
                        .takeover
                        .as_ref()
                        .is_some_and(|takeover| takeover.to.conn_id == conn_id) =>
                {
                    lease.takeover = None;
                }
                _ => {}
            },
            ClientMsg::ViewSection { section_id } => {
                if let Some(client) = room.clients.get_mut(&conn_id) {
                    client.section_id = section_id;
                }
                room.send(
                    None,
                    Some(conn_id),
                    ServerMsg::PresenceMoved {
                        conn_id,
                        section_id,
                    },
                );
            }
        }
    }

    /// Ends expired leases and moves locks whose takeover grace ended to the requester
    pub fn reap(&self, now: Instant) {
        for mut room in self.rooms.iter_mut() {
            if room.locks.is_empty() {
                continue;
            }
            let due: Vec<FieldKey> = room
                .locks
                .iter()
                .filter(|(_, lease)| {
                    lease.expires <= now
                        || lease
                            .takeover
                            .as_ref()
                            .is_some_and(|takeover| takeover.deadline <= now)
                })
                .map(|(key, _)| key.clone())
                .collect();
            for key in due {
                room.release(&key, now);
            }
        }
    }

    /// The connection of the browser tab `tab` of the user in the room of the project: the one
    /// the tab has, or the one it lost while the server didn't notice yet (it still holds the
    /// tab's locks then, until the tab reconnects or it times out)
    pub fn conn_of_tab(&self, project_id: Uuid, tab: Uuid, user_id: Uuid) -> Option<Uuid> {
        self.rooms.get(&project_id)?.conn_of_tab(tab, user_id)
    }

    /// Whether a connection other than `origin` is in the room of the project, i.e. receives what
    /// [`Self::publish`] sends on behalf of `origin`
    pub fn has_others(&self, project_id: Uuid, origin: Option<Uuid>) -> bool {
        self.rooms
            .get(&project_id)
            .is_some_and(|room| room.clients.keys().any(|&conn_id| Some(conn_id) != origin))
    }

    /// Checks that the connection `conn_id` (`None` for a request without a valid one, see
    /// [`CollabConn`]) may write the fields: those not locked or locked by `conn_id`. During a
    /// pending takeover the holder may still write. Otherwise returns the fields locked by others.
    pub fn check_writable<'a>(
        &self,
        project_id: Uuid,
        conn_id: Option<Uuid>,
        fields: impl IntoIterator<Item = (Uuid, &'a str)>,
        now: Instant,
    ) -> Result<(), LockedFields> {
        let Some(room) = self.rooms.get(&project_id) else {
            return Ok(());
        };
        let mut locked = LockedFields::new();
        for (section_id, field) in fields {
            let key = FieldKey {
                section_id,
                field: field.to_string(),
            };
            if let Some(lease) = room.locks.get(&key)
                && lease.expires > now
                && Some(lease.holder.conn_id) != conn_id
            {
                locked
                    .entry(section_id)
                    .or_default()
                    .insert(key.field, lease.holder.clone());
            }
        }
        if locked.is_empty() {
            Ok(())
        } else {
            Err(locked)
        }
    }

    /// Sends `msg` to every connection of the project but `origin`, the one whose request caused
    /// the change. Called after the change was committed; nothing happens if no one is connected.
    pub fn publish(&self, project_id: Uuid, origin: Option<Uuid>, msg: ServerMsg) {
        if let Some(mut room) = self.rooms.get_mut(&project_id) {
            room.send(None, origin, msg);
        }
    }

    /// Drops the locks on fields of the sections (all of the project if `None`), e.g. after they
    /// were deleted or the template changed. Pending takeovers of them are dropped as well.
    pub fn release(&self, project_id: Uuid, section_ids: Option<&[Uuid]>) {
        if let Some(mut room) = self.rooms.get_mut(&project_id) {
            let keys: Vec<FieldKey> = room
                .locks
                .keys()
                .filter(|key| section_ids.is_none_or(|ids| ids.contains(&key.section_id)))
                .cloned()
                .collect();
            for key in keys {
                room.remove(&key);
            }
        }
    }

    /// A place in the order of the notifications of the project's writes, see [`Ticket`]. Taken
    /// while the write holds the project lock (`project_sections::lock_project`) and before it
    /// checks the locks ([`Self::check_writable`]), so the order of the tickets is the order of
    /// the commits, and a lock granted after the check is told after the write's notifications.
    pub fn ticket(self: &Arc<Self>, project_id: Uuid, origin: Option<Uuid>) -> Ticket {
        let mut room = self
            .rooms
            .entry(project_id)
            .or_insert_with(ProjectRoom::new);
        let number = room.next_ticket;
        room.next_ticket += 1;
        room.queued.insert(number, None);
        Ticket {
            manager: Arc::clone(self),
            project_id,
            room_id: room.id,
            number,
            origin,
            done: false,
        }
    }

    /// Ends the ticket with its messages and sends those of the tickets up to the first one
    /// still waiting
    fn complete(&self, ticket: &Ticket, msgs: Vec<ServerMsg>) {
        let Some(mut room) = self.rooms.get_mut(&ticket.project_id) else {
            return;
        };
        if room.id != ticket.room_id {
            return;
        }
        let deliveries = msgs
            .into_iter()
            .map(|msg| Delivery {
                to: None,
                skip: ticket.origin,
                text: serde_json::to_string(&msg).expect("serializable"),
            })
            .collect();
        room.queued.insert(ticket.number, Some(deliveries));
        while let Some(entry) = room.queued.first_entry()
            && entry.get().is_some()
        {
            for delivery in entry.remove().expect("checked") {
                // no receivers is fine
                let _ = room.tx.send(Arc::new(delivery));
            }
        }
        drop(room);
        self.rooms.remove_if(&ticket.project_id, |_, room| room.unused());
    }

    /// Adds what the layout of the project requires but the project lacks (see
    /// `project_sections::reconcile_project`) and tells the connections but `origin` what was
    /// added: [`ServerMsg::TreeChanged`] for new sections, [`ServerMsg::ValuesChanged`] for new
    /// values of existing ones, ordered with the concurrent writes by a ticket taken under the
    /// project lock. Returns the layout and the complete tree.
    pub async fn reconcile(
        self: &Arc<Self>,
        pool: &PgPool,
        project_id: Uuid,
        origin: Option<Uuid>,
    ) -> Result<(TemplateLayout, ProjectViews), DbError> {
        let (layout, tree, reconciled) =
            project_sections::reconcile_project(pool, project_id, || {
                self.ticket(project_id, origin)
            })
            .await?;
        if let Some((ticket, changes)) = reconciled {
            Self::publish_reconciled(pool, ticket, &layout, &changes);
        }
        Ok((layout, tree))
    }

    fn publish_reconciled(
        pool: &PgPool,
        ticket: Ticket,
        layout: &TemplateLayout,
        changes: &[Reconciled],
    ) {
        if changes
            .iter()
            .any(|change| matches!(change, Reconciled::Section { .. }))
        {
            // makes the clients load the tree, which is current already: it needn't wait
            ticket
                .manager
                .publish(ticket.project_id, ticket.origin, ServerMsg::TreeChanged);
        }
        let sections: Vec<SectionChange> = changes
            .iter()
            .filter_map(|change| match change {
                Reconciled::Fields {
                    section_id,
                    view,
                    set,
                } => Some(SectionChange::new(
                    *section_id,
                    layout.view(view).map(|view| view.fields.as_slice()),
                    set.0
                        .iter()
                        .map(|(field, value)| (field.clone(), Some(value.clone()))),
                )),
                Reconciled::Section { .. } => None,
            })
            .collect();
        ticket.publish_values(pool, sections);
    }

    /// After the projects got another template or the layout of their template changed: drops
    /// all their locks and tells their connections but `origin` to reload
    /// ([`ServerMsg::TemplateChanged`]). `by`: the user who changed it, `None` for the system.
    pub async fn template_changed(
        &self,
        pool: &PgPool,
        projects: &[Uuid],
        origin: Option<Uuid>,
        by: Option<Uuid>,
    ) {
        let mut name = None;
        for &project_id in projects {
            self.release(project_id, None);
            if !self.has_others(project_id, origin) {
                continue;
            }
            if name.is_none()
                && let Some(user_id) = by
            {
                name = Some(display_name(pool, user_id).await);
            }
            self.publish(
                project_id,
                origin,
                ServerMsg::TemplateChanged { by: name.clone() },
            );
        }
    }

    /// After the layout of `template_id` changed from `old` to `new` (see
    /// [`project_sections::template_layout_changed`]): [`Self::template_changed`] for its
    /// projects. Failures are only logged, the layout is saved already.
    pub async fn layout_changed(
        &self,
        pool: &PgPool,
        template_id: Uuid,
        old: &TemplateLayout,
        new: &TemplateLayout,
        by: Uuid,
    ) {
        match project_sections::template_layout_changed(pool, template_id, old, new).await {
            Ok(projects) => self.template_changed(pool, &projects, None, Some(by)).await,
            Err(e) => error!("Couldn't look up the projects of template {template_id} to tell their editors: {e:?}"),
        }
    }
}

/// The place of a write's notifications in the order of the project's writes, see
/// [`CollabManager::ticket`]: the notifications of later tickets wait until it was published or
/// dropped (e.g. the transaction failed), which publishes nothing.
pub struct Ticket {
    manager: Arc<CollabManager>,
    project_id: Uuid,
    room_id: Uuid,
    number: u64,
    /// The connection whose request made the write, it doesn't get the notifications
    origin: Option<Uuid>,
    /// Published (or dropped)
    done: bool,
}

impl Ticket {
    /// Publishes `msg` to the connections of the project but the origin, after the commit
    #[cfg(test)]
    fn publish(mut self, msg: ServerMsg) {
        self.complete(vec![msg]);
    }

    fn complete(&mut self, msgs: Vec<ServerMsg>) {
        if !std::mem::replace(&mut self.done, true) {
            self.manager.complete(self, msgs);
        }
    }

    /// Publishes [`ServerMsg::ValuesChanged`] for each of the sections with the persons their
    /// shown values reference, expanded like `get_section?expand=persons`, after the commit. The
    /// persons are looked up in a task, so the request doesn't wait for it; a failing lookup only
    /// leaves them out.
    pub fn publish_values(mut self, pool: &PgPool, sections: Vec<SectionChange>) {
        if sections.is_empty() || !self.manager.has_others(self.project_id, self.origin) {
            return;
        }
        let pool = pool.clone();
        tokio::spawn(async move {
            let ids: Vec<Vec<Uuid>> = sections
                .iter()
                .map(|change| {
                    project_sections::person_ids(&FieldValues(
                        change
                            .values
                            .iter()
                            .filter_map(|(field, value)| Some((field.clone(), value.clone()?)))
                            .collect(),
                    ))
                })
                .collect();
            let mut all: Vec<Uuid> = ids.iter().flatten().copied().collect();
            all.sort();
            all.dedup();
            let project_id = self.project_id;
            let expanded = persons::get_many(&pool, project_id, &all)
                .await
                .unwrap_or_else(|e| {
                    warn!("Couldn't load the persons of changed values of project {project_id}: {e:?}");
                    HashMap::new()
                });
            let msgs = sections
                .into_iter()
                .zip(ids)
                .map(|(change, ids)| ServerMsg::ValuesChanged {
                    change,
                    persons: ids
                        .into_iter()
                        .filter_map(|id| expanded.get(&id).map(|person| (id, person.clone())))
                        .collect(),
                })
                .collect();
            self.complete(msgs);
        });
    }
}

impl Drop for Ticket {
    /// A ticket not published publishes nothing, the later ones are sent
    fn drop(&mut self) {
        self.complete(vec![]);
    }
}

/// The name of the user shown to the others, "Unknown user" if it can't be looked up
pub async fn display_name(pool: &PgPool, user_id: Uuid) -> String {
    match users::get(pool, user_id).await {
        Ok(user) => user.name,
        Err(e) => {
            warn!("Couldn't look up the name of user {user_id}: {e:?}");
            "Unknown user".to_string()
        }
    }
}

/// The connection a REST request was sent from, by the header `X-Collab-Tab` naming its browser
/// tab: the tab's connection in the room of the project of the route (`/api/projects/<id>/...`),
/// also one the tab lost that the server didn't notice yet (see [`CollabManager::conn_of_tab`]),
/// so the tab may still write the fields it locked while it reconnects. Only connections of the
/// session's user count, anything else (no header, an unknown tab) is `None`: then only unlocked
/// fields are writable, and the request never fails because of the header.
pub struct CollabConn(pub Option<Uuid>);

#[rocket::async_trait]
impl<'r> FromRequest<'r> for CollabConn {
    type Error = ();

    async fn from_request(request: &'r rocket::Request<'_>) -> Outcome<Self, ()> {
        let Some(tab) = request
            .headers()
            .get_one("X-Collab-Tab")
            .and_then(|header| Uuid::parse_str(header).ok())
        else {
            return Outcome::Success(CollabConn(None));
        };
        let Some(project_id) = id_segment(request, ProjectResource::COLLECTION)
            .and_then(|segment| Uuid::parse_str(segment).ok())
        else {
            return Outcome::Success(CollabConn(None));
        };
        let (Outcome::Success(session), Outcome::Success(manager)) = (
            request.guard::<Session>().await,
            request.guard::<&State<Arc<CollabManager>>>().await,
        ) else {
            return Outcome::Success(CollabConn(None));
        };
        Outcome::Success(CollabConn(manager.conn_of_tab(
            project_id,
            tab,
            session.user_id,
        )))
    }
}

/// Removes the connection from its room when the socket's future ends or is dropped, see
/// [`CollabManager::leave`]
struct Membership {
    manager: Arc<CollabManager>,
    project_id: Uuid,
    conn_id: Uuid,
}

impl Drop for Membership {
    fn drop(&mut self) {
        self.manager
            .leave(self.project_id, self.conn_id, Instant::now());
    }
}

/// GET /api/projects/<project_id>/collab
/// Upgrades to the websocket of the project's room: answers [`ClientMsg`]s, forwards the room's
/// messages meant for the connection and pings like `websocket::websocket`. On any end of the
/// connection, its locks are released and it leaves the presence list. A connection lagging
/// behind the room's messages is closed, so the client reconnects and resyncs.
///
/// `tab`: the id of the client's browser tab, the same for its reconnects, see
/// [`CollabManager::join`]. Without a valid one, the connection is a tab of its own.
#[get("/api/projects/<_>/collab?<tab>")]
pub async fn collab(
    ws: ws::WebSocket,
    tab: Option<&str>,
    auth: AuthorizedProject,
    session: Session,
    pool: &State<PgPool>,
    manager: &State<Arc<CollabManager>>,
) -> ws::Channel<'static> {
    let pool = pool.inner().clone();
    let manager = Arc::clone(manager.inner());
    let project_id = auth.id;
    let user_id = session.user_id;
    let tab = tab
        .and_then(|tab| Uuid::parse_str(tab).ok())
        .unwrap_or_else(Uuid::new_v4);
    let name = display_name(&pool, user_id).await;
    ws.channel(move |mut stream| {
        Box::pin(async move {
            let conn_id = Uuid::new_v4();
            let (welcome, mut rx) =
                manager.join(project_id, Holder::new(conn_id, user_id, name), tab);
            let _membership = Membership {
                manager: Arc::clone(&manager),
                project_id,
                conn_id,
            };
            let to_text = |msg: &ServerMsg| {
                ws::Message::Text(serde_json::to_string(msg).expect("serializable"))
            };
            if let Err(e) = stream.send(to_text(&welcome)).await {
                info!("Collab client {conn_id} gone before the welcome: {e}");
                return Ok(());
            }
            let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            heartbeat.tick().await; // the first tick completes immediately
            let mut last_activity = tokio::time::Instant::now();
            // the top level fields of the sections looked up, see `FIELDS_CACHE`
            let mut fields_of: HashMap<Uuid, (Instant, Vec<String>)> = HashMap::new();

            loop {
                tokio::select! {
                    _ = heartbeat.tick() => {
                        if last_activity.elapsed() > HEARTBEAT_TIMEOUT {
                            info!("Collab client {conn_id} timed out, no frames for {:?}", last_activity.elapsed());
                            break;
                        }
                        if let Err(e) = stream.send(ws::Message::Ping(Vec::new())).await {
                            info!("Collab client {conn_id} gone, failed to send heartbeat ping: {e}");
                            break;
                        }
                    },
                    frame = stream.next() => {
                        let text = match frame {
                            None => {
                                info!("Collab client {conn_id} closed the stream");
                                break;
                            }
                            Some(Err(e)) => {
                                info!("Collab client {conn_id} connection error: {e}");
                                break;
                            }
                            Some(Ok(frame)) => {
                                last_activity = tokio::time::Instant::now();
                                match frame {
                                    ws::Message::Text(text) => Ok(text),
                                    ws::Message::Close(frame) => {
                                        info!("Collab client {conn_id} sent close frame {frame:?}");
                                        break;
                                    }
                                    ws::Message::Binary(_) => Err(ServerMsg::Error { status: 400, message: "expected a JSON text frame".into() }),
                                    // control frames carry no message
                                    _ => continue,
                                }
                            }
                        };
                        // the message, or the error answering it
                        let msg = async {
                            let msg = serde_json::from_str::<ClientMsg>(&text?)
                                .map_err(|e| ServerMsg::Error { status: 400, message: format!("invalid message: {e}") })?;
                            // only top level fields of sections of the project may be locked, looked
                            // up again after a while as sections are deleted and layouts change
                            if let ClientMsg::Lock(key) | ClientMsg::TakeOver(key) = &msg {
                                let now = Instant::now();
                                fields_of.retain(|_, (looked_up, _)| now.duration_since(*looked_up) < FIELDS_CACHE);
                                if !fields_of.contains_key(&key.section_id) {
                                    match project_sections::top_level_fields(&pool, project_id, key.section_id).await {
                                        Ok(fields) => {
                                            fields_of.insert(key.section_id, (now, fields));
                                        }
                                        Err(DbError::NotFound(_)) => return Err(ServerMsg::Error { status: 404, message: format!("unknown section {}", key.section_id) }),
                                        Err(e) => {
                                            error!("Couldn't look up section {} for collab client {conn_id}: {e:?}", key.section_id);
                                            return Err(ServerMsg::Error { status: 500, message: "internal error".into() });
                                        }
                                    }
                                }
                                if !fields_of[&key.section_id].1.contains(&key.field) {
                                    return Err(ServerMsg::Error { status: 400, message: format!("section {} has no field `{}`", key.section_id, key.field) });
                                }
                            }
                            Ok(msg)
                        };
                        match msg.await {
                            Ok(msg) => manager.handle(project_id, conn_id, msg, Instant::now()),
                            Err(error) => {
                                if stream.send(to_text(&error)).await.is_err() {
                                    break;
                                }
                            }
                        }
                    },
                    delivery = rx.recv() => match delivery {
                        Ok(delivery) => {
                            if delivery.is_for(conn_id) && let Err(e) = stream.send(ws::Message::Text(delivery.text.clone())).await {
                                info!("Collab client {conn_id} gone, failed to send: {e}");
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!("Collab client {conn_id} missed {skipped} messages, closing the connection to force a resync");
                            break;
                        }
                        // the room is gone, which it isn't while the connection is in it
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                }
            }
            // `_membership` leaves the room
            Ok(())
        })
    })
}

/// The next [`ServerMsg::ValuesChanged`] the room sends, which [`Ticket::publish_values`]
/// publishes from a task after the response
#[cfg(test)]
pub async fn next_values_changed(rx: &mut broadcast::Receiver<Arc<Delivery>>) -> Arc<Delivery> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let delivery = rx.recv().await.expect("the room is open");
            if delivery.text.contains(r#""type":"values_changed""#) {
                return delivery;
            }
        }
    })
    .await
    .expect("a values_changed is published")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Room {
        manager: Arc<CollabManager>,
        project: Uuid,
        t0: Instant,
    }

    impl Room {
        fn new() -> Self {
            Room {
                manager: Arc::default(),
                project: Uuid::new_v4(),
                t0: Instant::now(),
            }
        }

        /// Joins a connection of `user` from a new tab, returns its id and receiver (the welcome
        /// left out)
        fn join(&self, user: Uuid) -> (Uuid, broadcast::Receiver<Arc<Delivery>>) {
            let (conn, _, rx) = self.join_tab(user, Uuid::new_v4());
            (conn, rx)
        }

        /// Joins a connection of `user` from `tab`, returns its id, welcome and receiver
        fn join_tab(
            &self,
            user: Uuid,
            tab: Uuid,
        ) -> (Uuid, ServerMsg, broadcast::Receiver<Arc<Delivery>>) {
            let conn = Uuid::new_v4();
            let (welcome, rx) =
                self.manager
                    .join(self.project, Holder::new(conn, user, "User".into()), tab);
            assert!(matches!(welcome, ServerMsg::Welcome { conn_id, .. } if conn_id == conn));
            (conn, welcome, rx)
        }

        /// Whether the connection is in the room
        fn connected(&self, conn: Uuid) -> bool {
            self.manager
                .rooms
                .get(&self.project)
                .is_some_and(|room| room.clients.contains_key(&conn))
        }

        fn send(&self, conn: Uuid, msg: ClientMsg, after: Duration) {
            self.manager
                .handle(self.project, conn, msg, self.t0 + after);
        }

        fn writable(&self, conn: Option<Uuid>, key: &FieldKey, after: Duration) -> bool {
            self.manager
                .check_writable(
                    self.project,
                    conn,
                    [(key.section_id, key.field.as_str())],
                    self.t0 + after,
                )
                .is_ok()
        }
    }

    /// The messages the connection forwarded since the last call
    fn received(rx: &mut broadcast::Receiver<Arc<Delivery>>, conn: Uuid) -> Vec<ServerMsg> {
        let mut msgs = vec![];
        while let Ok(delivery) = rx.try_recv() {
            if delivery.is_for(conn) {
                msgs.push(serde_json::from_str(&delivery.text).unwrap());
            }
        }
        msgs
    }

    fn key(field: &str) -> FieldKey {
        FieldKey {
            section_id: Uuid::nil(),
            field: field.into(),
        }
    }

    const NOW: Duration = Duration::ZERO;

    #[test]
    fn grants_and_denies_per_connection() {
        let room = Room::new();
        let user = Uuid::new_v4();
        let (a, mut rx_a) = room.join(user);
        // the same user in another tab is another holder
        let (b, mut rx_b) = room.join(user);
        received(&mut rx_a, a);
        let title = key("title");

        room.send(a, ClientMsg::Lock(title.clone()), NOW);
        assert!(matches!(&received(&mut rx_a, a)[..], [ServerMsg::LockGranted(k)] if *k == title));
        let msgs = received(&mut rx_b, b);
        assert!(
            matches!(&msgs[..],
            [ServerMsg::Locked(HeldLock { key, holder })] if *key == title && holder.conn_id == a),
            "{msgs:?}"
        );

        room.send(b, ClientMsg::Lock(title.clone()), NOW);
        assert!(matches!(&received(&mut rx_b, b)[..],
            [ServerMsg::LockDenied(HeldLock { holder, .. })] if holder.conn_id == a));
        // locking again renews, without a `locked` for the others
        room.send(a, ClientMsg::Lock(title.clone()), NOW);
        assert!(matches!(
            &received(&mut rx_a, a)[..],
            [ServerMsg::LockGranted(_)]
        ));
        assert!(received(&mut rx_b, b).is_empty());

        // only the holder unlocks
        room.send(b, ClientMsg::Unlock(title.clone()), NOW);
        assert!(!room.writable(Some(b), &title, NOW));
        room.send(a, ClientMsg::Unlock(title.clone()), NOW);
        assert!(matches!(
            &received(&mut rx_a, a)[..],
            [ServerMsg::Unlocked(_)]
        ));
        assert!(matches!(
            &received(&mut rx_b, b)[..],
            [ServerMsg::Unlocked(_)]
        ));
        assert!(room.writable(Some(b), &title, NOW));
    }

    #[test]
    fn leases_expire_unless_renewed() {
        let room = Room::new();
        let (a, mut rx_a) = room.join(Uuid::new_v4());
        let (b, _) = room.join(Uuid::new_v4());
        let (title, notes) = (key("title"), key("notes"));
        room.send(a, ClientMsg::Lock(title.clone()), NOW);
        room.send(a, ClientMsg::Lock(notes.clone()), NOW);
        received(&mut rx_a, a);

        let renewed = LEASE - Duration::from_secs(5);
        room.send(a, ClientMsg::Renew(title.clone()), renewed);
        // a renew of a lock the connection doesn't hold does nothing
        room.send(b, ClientMsg::Renew(notes.clone()), renewed);
        room.manager.reap(room.t0 + LEASE);
        assert!(matches!(&received(&mut rx_a, a)[..], [ServerMsg::Unlocked(k)] if *k == notes));
        assert!(room.writable(Some(b), &notes, LEASE));
        assert!(!room.writable(Some(b), &title, LEASE));
        // an expired lease no one reaped yet doesn't block
        assert!(room.writable(None, &title, renewed + LEASE));
        room.send(b, ClientMsg::Lock(title.clone()), renewed + LEASE);
        assert!(!room.writable(Some(a), &title, renewed + LEASE));
    }

    #[test]
    fn takeover_waits_for_the_unlock_or_the_grace() {
        let room = Room::new();
        let (a, mut rx_a) = room.join(Uuid::new_v4());
        let (b, mut rx_b) = room.join(Uuid::new_v4());
        let title = key("title");
        room.send(a, ClientMsg::Lock(title.clone()), NOW);
        received(&mut rx_a, a);
        received(&mut rx_b, b);

        room.send(b, ClientMsg::TakeOver(title.clone()), NOW);
        assert!(matches!(&received(&mut rx_a, a)[..],
            [ServerMsg::LockRevoked { by, .. }] if by.conn_id == b));
        assert!(received(&mut rx_b, b).is_empty());
        // the holder still saves its last changes
        assert!(room.writable(Some(a), &title, NOW));
        assert!(!room.writable(Some(b), &title, NOW));

        // the holder unlocks before the grace ends: the lock moves at once
        room.send(
            a,
            ClientMsg::Unlock(title.clone()),
            Duration::from_millis(500),
        );
        let msgs = received(&mut rx_b, b);
        assert!(
            matches!(
                &msgs[..],
                [ServerMsg::Unlocked(_), ServerMsg::LockGranted(_)]
            ),
            "{msgs:?}"
        );
        let msgs = received(&mut rx_a, a);
        assert!(
            matches!(&msgs[..],
            [ServerMsg::Unlocked(_), ServerMsg::Locked(HeldLock { holder, .. })] if holder.conn_id == b),
            "{msgs:?}"
        );
        assert!(room.writable(Some(b), &title, NOW));
        assert!(!room.writable(Some(a), &title, NOW));

        // a holder that doesn't unlock loses the lock after the grace
        room.send(a, ClientMsg::TakeOver(title.clone()), LEASE / 2);
        room.manager.reap(room.t0 + LEASE / 2 + TAKEOVER_GRACE / 2);
        assert!(room.writable(Some(b), &title, LEASE / 2));
        room.manager.reap(room.t0 + LEASE / 2 + TAKEOVER_GRACE);
        assert!(room.writable(Some(a), &title, LEASE / 2));
        assert!(!room.writable(Some(b), &title, LEASE / 2));
        assert!(matches!(
            received(&mut rx_a, a).last(),
            Some(ServerMsg::LockGranted(_))
        ));

        // taking over a free field is locking it
        let notes = key("notes");
        room.send(b, ClientMsg::TakeOver(notes.clone()), NOW);
        assert!(
            matches!(&received(&mut rx_b, b).last(), Some(ServerMsg::LockGranted(k)) if *k == notes)
        );
    }

    #[test]
    fn leaving_releases_locks_and_takeovers() {
        let room = Room::new();
        let (a, _) = room.join(Uuid::new_v4());
        let (b, mut rx_b) = room.join(Uuid::new_v4());
        let (c, mut rx_c) = room.join(Uuid::new_v4());
        let (title, notes) = (key("title"), key("notes"));
        room.send(a, ClientMsg::Lock(title.clone()), NOW);
        room.send(a, ClientMsg::Lock(notes.clone()), NOW);
        // b's takeover of `title` is pending when a leaves: b gets it, `notes` is free
        room.send(b, ClientMsg::TakeOver(title.clone()), NOW);
        received(&mut rx_b, b);
        received(&mut rx_c, c);

        room.manager.leave(room.project, a, room.t0);
        assert!(room.writable(Some(b), &title, NOW));
        assert!(room.writable(Some(c), &notes, NOW));
        let msgs = received(&mut rx_c, c);
        assert!(
            msgs.iter()
                .any(|msg| matches!(msg, ServerMsg::PresenceLeft { conn_id } if *conn_id == a))
        );
        assert_eq!(
            msgs.iter()
                .filter(|msg| matches!(msg, ServerMsg::Unlocked(_)))
                .count(),
            2
        );
        assert!(!room.connected(a));

        // a pending takeover of a leaving requester is withdrawn
        room.send(c, ClientMsg::TakeOver(title.clone()), NOW);
        room.manager.leave(room.project, c, room.t0);
        room.manager.reap(room.t0 + TAKEOVER_GRACE);
        assert!(room.writable(Some(b), &title, NOW));

        room.manager.leave(room.project, b, room.t0);
        assert!(
            room.manager.rooms.is_empty(),
            "the room goes with the last client"
        );
    }

    #[test]
    fn reconnecting_tabs_move_locks_and_takeovers() {
        let room = Room::new();
        let user = Uuid::new_v4();
        let tab = Uuid::new_v4();
        let (old, _, _) = room.join_tab(user, tab);
        let (other, mut rx_other) = room.join(Uuid::new_v4());
        let (title, notes, series) = (key("title"), key("notes"), key("series"));
        room.send(old, ClientMsg::Lock(title.clone()), NOW);
        room.send(other, ClientMsg::Lock(notes.clone()), NOW);
        // a takeover `old` requested
        room.send(old, ClientMsg::TakeOver(notes.clone()), NOW);
        received(&mut rx_other, other);

        // another user's connection doesn't replace it, neither does another tab of the user
        let (stranger, _, _) = room.join_tab(Uuid::new_v4(), tab);
        let (fresh, _) = room.join(user);
        assert!(room.connected(old));
        assert_eq!(room.manager.conn_of_tab(room.project, tab, user), Some(old));
        assert!(room.writable(Some(old), &title, NOW));
        room.manager.leave(room.project, stranger, room.t0);
        room.manager.leave(room.project, fresh, room.t0);
        received(&mut rx_other, other);

        let (new, welcome, mut rx_new) = room.join_tab(user, tab);
        let ServerMsg::Welcome { locks, clients, .. } = welcome else {
            unreachable!()
        };
        assert!(
            locks
                .iter()
                .any(|lock| lock.key == title && lock.holder.conn_id == new)
        );
        assert!(clients.iter().all(|client| client.holder.conn_id != old));
        assert!(!room.connected(old));
        // requests of the tab write as the new connection
        assert_eq!(room.manager.conn_of_tab(room.project, tab, user), Some(new));
        let msgs = received(&mut rx_other, other);
        assert!(
            msgs.iter()
                .any(|msg| matches!(msg, ServerMsg::PresenceLeft { conn_id } if *conn_id == old)),
            "{msgs:?}"
        );
        assert!(
            msgs.iter().any(|msg| matches!(msg,
                ServerMsg::Locked(HeldLock { key, holder }) if *key == title && holder.conn_id == new)),
            "{msgs:?}"
        );
        assert!(
            !msgs.iter().any(|msg| matches!(msg, ServerMsg::Unlocked(_))),
            "{msgs:?}"
        );
        // the new connection only gets its welcome
        assert!(received(&mut rx_new, new).is_empty());
        // the lease moved as it was: it still expires after `LEASE`
        assert!(room.writable(Some(new), &title, NOW));
        assert!(!room.writable(Some(old), &title, NOW));
        assert!(room.writable(None, &title, LEASE));

        // the old connection's cleanup doesn't release the moved locks
        room.manager.leave(room.project, old, room.t0);
        assert!(!room.writable(None, &title, NOW));
        assert!(received(&mut rx_other, other).is_empty());
        // and messages of the old connection are ignored
        room.send(old, ClientMsg::Lock(series.clone()), NOW);
        assert!(room.writable(None, &series, NOW));

        // the moved takeover hands `notes` to the new connection after the grace
        room.manager.reap(room.t0 + TAKEOVER_GRACE);
        assert!(room.writable(Some(new), &notes, NOW));
        assert!(!room.writable(Some(other), &notes, NOW));
        assert!(matches!(
            received(&mut rx_new, new).last(),
            Some(ServerMsg::LockGranted(k)) if *k == notes
        ));
    }

    /// A template change drops the locks of each project and tells the others to reload, with
    /// the display name of the user ("Unknown user" if there is none, never the e-mail)
    #[sqlx::test]
    async fn template_changes_drop_locks_and_name_the_user(pool: PgPool) -> sqlx::Result<()> {
        let team = users::ensure_default_team(&pool).await.unwrap();
        let user = users::insert(&pool, "editor@example.com", "Editor", "hash", team)
            .await
            .unwrap()
            .id;
        let room = Room::new();
        let (a, _) = room.join(user);
        let (b, mut rx_b) = room.join(Uuid::new_v4());
        let title = key("title");
        room.send(b, ClientMsg::Lock(title.clone()), NOW);
        received(&mut rx_b, b);

        let other_project = Uuid::new_v4();
        room.manager
            .template_changed(&pool, &[room.project, other_project], Some(a), Some(user))
            .await;
        assert!(room.writable(Some(a), &title, NOW));
        let msgs = received(&mut rx_b, b);
        assert!(
            matches!(&msgs[..],
            [ServerMsg::Unlocked(_), ServerMsg::TemplateChanged { by: Some(by) }] if by == "Editor"),
            "{msgs:?}"
        );

        room.manager
            .template_changed(&pool, &[room.project], None, Some(Uuid::new_v4()))
            .await;
        assert!(matches!(&received(&mut rx_b, b)[..],
            [ServerMsg::TemplateChanged { by: Some(by) }] if by == "Unknown user"));
        room.manager
            .template_changed(&pool, &[room.project], None, None)
            .await;
        assert!(matches!(
            &received(&mut rx_b, b)[..],
            [ServerMsg::TemplateChanged { by: None }]
        ));
        Ok(())
    }

    #[test]
    fn tickets_publish_in_their_order() {
        let room = Room::new();
        let (a, _) = room.join(Uuid::new_v4());
        let (b, mut rx_b) = room.join(Uuid::new_v4());
        received(&mut rx_b, b);
        let first = room.manager.ticket(room.project, Some(a));
        let second = room.manager.ticket(room.project, Some(a));
        let third = room.manager.ticket(room.project, Some(a));

        // a later write waits for the earlier ones
        second.publish(ServerMsg::TemplateChanged { by: None });
        assert!(received(&mut rx_b, b).is_empty());
        first.publish(ServerMsg::TreeChanged);
        assert!(matches!(
            &received(&mut rx_b, b)[..],
            [ServerMsg::TreeChanged, ServerMsg::TemplateChanged { .. }]
        ));
        // a failed write publishes nothing, the later ones are sent
        let fourth = room.manager.ticket(room.project, Some(a));
        fourth.publish(ServerMsg::TreeChanged);
        drop(third);
        assert!(matches!(
            &received(&mut rx_b, b)[..],
            [ServerMsg::TreeChanged]
        ));

        // the room stays while a write may still notify, a ticket of a room gone publishes nothing
        let pending = room.manager.ticket(room.project, Some(a));
        room.manager.leave(room.project, a, room.t0);
        room.manager.leave(room.project, b, room.t0);
        assert!(!room.manager.rooms.is_empty());
        drop(pending);
        assert!(room.manager.rooms.is_empty());
        let stale = room.manager.ticket(room.project, None);
        room.manager.rooms.clear();
        let (c, mut rx_c) = room.join(Uuid::new_v4());
        received(&mut rx_c, c);
        stale.publish(ServerMsg::TreeChanged);
        assert!(received(&mut rx_c, c).is_empty());
    }

    /// A lock granted while a write is pending is told after the write's notifications, so the
    /// new holder has the value written before it got the lock
    #[test]
    fn room_messages_wait_for_pending_writes() {
        let room = Room::new();
        let (a, mut rx_a) = room.join(Uuid::new_v4());
        let (b, mut rx_b) = room.join(Uuid::new_v4());
        received(&mut rx_a, a);
        received(&mut rx_b, b);
        let title = key("title");
        let write = room.manager.ticket(room.project, Some(b));
        room.send(a, ClientMsg::Lock(title.clone()), NOW);
        // the lock is held at once, its messages wait
        assert!(!room.writable(Some(b), &title, NOW));
        assert!(received(&mut rx_a, a).is_empty());
        assert!(received(&mut rx_b, b).is_empty());

        write.publish(ServerMsg::TreeChanged);
        assert!(matches!(
            &received(&mut rx_a, a)[..],
            [ServerMsg::TreeChanged, ServerMsg::LockGranted(_)]
        ));
        assert!(matches!(&received(&mut rx_b, b)[..], [ServerMsg::Locked(_)]));
        assert!(room.manager.rooms.get(&room.project).unwrap().queued.is_empty());

        // without pending writes, messages are sent right away
        room.send(a, ClientMsg::Unlock(title.clone()), NOW);
        assert!(matches!(&received(&mut rx_b, b)[..], [ServerMsg::Unlocked(_)]));
    }

    #[test]
    fn section_changes_are_split_like_get_section() {
        let fields: Vec<Field> =
            serde_json::from_value(serde_json::json!([{"name": "title", "type": "text"}])).unwrap();
        let text = |value: &str| Some(FieldValue::Text(value.into()));
        let change = SectionChange::new(
            Uuid::nil(),
            Some(&fields),
            [
                ("title".to_string(), text("T")),
                ("title_previous".to_string(), Some(FieldValue::Int(1))),
                ("gone".to_string(), None),
            ],
        );
        assert_eq!(change.values["title"], text("T"));
        assert_eq!(change.orphaned_values["title"], None);
        assert_eq!(change.values["title_previous"], None);
        assert_eq!(change.orphaned_values["title_previous"], Some(FieldValue::Int(1)));
        assert_eq!(change.values["gone"], None);
        assert_eq!(change.orphaned_values["gone"], None);
        // a section without view: everything is orphaned
        let change = SectionChange::new(Uuid::nil(), None, [("title".to_string(), text("T"))]);
        assert_eq!(change.values["title"], None);
        assert_eq!(change.orphaned_values["title"], text("T"));
    }

    #[test]
    fn check_writable_reports_the_holders() {
        let room = Room::new();
        let user = Uuid::new_v4();
        let tab = Uuid::new_v4();
        let (a, _, _) = room.join_tab(user, tab);
        let (b, _) = room.join(Uuid::new_v4());
        let (title, notes) = (key("title"), key("notes"));
        room.send(a, ClientMsg::Lock(title.clone()), NOW);
        let fields = [(title.section_id, "title"), (notes.section_id, "notes")];
        assert!(
            room.manager
                .check_writable(room.project, Some(a), fields, room.t0)
                .is_ok()
        );
        for conn in [Some(b), None] {
            let locked = room
                .manager
                .check_writable(room.project, conn, fields, room.t0)
                .unwrap_err();
            assert_eq!(locked.len(), 1);
            assert_eq!(locked[&title.section_id]["title"].conn_id, a);
            assert_eq!(locked[&title.section_id]["title"].user_id, user);
        }
        // other projects aren't affected
        assert!(
            room.manager
                .check_writable(Uuid::new_v4(), None, fields, room.t0)
                .is_ok()
        );
        // tabs belong to their user
        assert_eq!(room.manager.conn_of_tab(room.project, tab, user), Some(a));
        assert_eq!(room.manager.conn_of_tab(room.project, tab, Uuid::new_v4()), None);
        assert_eq!(room.manager.conn_of_tab(room.project, Uuid::new_v4(), user), None);

        room.manager
            .release(room.project, Some(&[title.section_id]));
        assert!(room.writable(None, &title, NOW));
        room.send(a, ClientMsg::Lock(title.clone()), NOW);
        room.manager.release(room.project, None);
        assert!(room.writable(None, &title, NOW));
    }

    #[test]
    fn publish_skips_the_origin() {
        let room = Room::new();
        let (a, mut rx_a) = room.join(Uuid::new_v4());
        assert!(!room.manager.has_others(room.project, Some(a)));
        assert!(room.manager.has_others(room.project, None));
        let (b, mut rx_b) = room.join(Uuid::new_v4());
        assert!(room.manager.has_others(room.project, Some(a)));
        received(&mut rx_a, a);

        room.manager
            .publish(room.project, Some(a), ServerMsg::TreeChanged);
        assert!(received(&mut rx_a, a).is_empty());
        assert!(matches!(
            &received(&mut rx_b, b)[..],
            [ServerMsg::TreeChanged]
        ));
        room.manager
            .publish(room.project, None, ServerMsg::TreeChanged);
        assert_eq!(received(&mut rx_a, a).len(), 1);
        assert_eq!(received(&mut rx_b, b).len(), 1);
    }

    #[test]
    fn presence_and_wire_format() {
        let room = Room::new();
        let (a, _) = room.join(Uuid::new_v4());
        let (b, mut rx_b) = room.join(Uuid::new_v4());
        let section = Uuid::new_v4();
        room.send(
            a,
            ClientMsg::ViewSection {
                section_id: Some(section),
            },
            NOW,
        );
        let msgs = received(&mut rx_b, b);
        let json = serde_json::to_value(&msgs[0]).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"type": "presence_moved", "conn_id": a, "section_id": section})
        );

        let (welcome, _) = room.manager.join(
            room.project,
            Holder::new(Uuid::new_v4(), Uuid::new_v4(), "C".into()),
            Uuid::new_v4(),
        );
        let json = serde_json::to_value(&welcome).unwrap();
        assert_eq!(json["type"], "welcome");
        assert_eq!(json["clients"].as_array().unwrap().len(), 3);
        let moved = json["clients"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["conn_id"] == a.to_string())
            .unwrap();
        assert_eq!(moved["section_id"], section.to_string());
        assert!(moved["color"].as_str().unwrap().starts_with('#'));

        let msg: ClientMsg = serde_json::from_str(&format!(
            r#"{{"type": "take_over", "section_id": "{section}", "field": "title"}}"#
        ))
        .unwrap();
        assert_eq!(
            msg,
            ClientMsg::TakeOver(FieldKey {
                section_id: section,
                field: "title".into()
            })
        );
        let lock = HeldLock {
            key: key("title"),
            holder: Holder::new(a, Uuid::nil(), "A".into()),
        };
        let holder = serde_json::json!({
            "conn_id": a,
            "user_id": Uuid::nil(),
            "name": "A",
            "color": user_color(Uuid::nil()),
        });
        for (msg, tag) in [
            (ServerMsg::LockDenied(lock.clone()), "lock_denied"),
            (ServerMsg::Locked(lock), "locked"),
        ] {
            assert_eq!(
                serde_json::to_value(&msg).unwrap(),
                serde_json::json!({"type": tag, "section_id": Uuid::nil(), "field": "title", "holder": holder})
            );
        }
        assert_eq!(
            serde_json::to_value(ServerMsg::TreeChanged).unwrap(),
            serde_json::json!({"type": "tree_changed"})
        );
        assert_eq!(user_color(Uuid::nil()), user_color(Uuid::nil()));
        assert_eq!(user_color(Uuid::nil()).len(), 7);
    }
}
