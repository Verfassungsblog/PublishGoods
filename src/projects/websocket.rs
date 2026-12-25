use crate::db::repositories::{folders, project_sections};
use crate::db::section_content;
use crate::permissions::AuthorizedProject;
use crate::projects::websocket::WebsocketMessage::{
    DOCUPDATE, RECEIVEDDOCUPDATE, REMOVECURSOR, SETCURSOR,
};
use crate::settings::Settings;
use dashmap::DashMap;
use dashmap::mapref::one::{Ref, RefMut};
use rocket::State;
use rocket::futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Error;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use uuid::Uuid;
use yrs::StateVector;
use yrs::updates::decoder::Decode;
use yrs::{Doc, ReadTxn, Transact, Update};

/// Tracks all currently-open collaborative documents (one per section being edited) and
/// owns the DB pool / settings needed to load and persist their CRDT content.
pub struct WebsocketManager {
    documents: Arc<DashMap<uuid::Uuid, DocumentState>>,
    pool: PgPool,
    settings: Arc<Settings>,
}

impl WebsocketManager {
    /// Creates an empty `WebsocketManager` backed by the given DB pool and settings.
    pub fn new(pool: PgPool, settings: Arc<Settings>) -> Self {
        Self {
            documents: Arc::new(DashMap::new()),
            pool,
            settings,
        }
    }

    /// Drops a loaded document without saving it, e.g. after its section was deleted. Clients
    /// still attached get no further updates for it.
    pub fn evict_document(&self, document_id: &uuid::Uuid) {
        if let Some((_, doc)) = self.documents.remove(document_id) {
            // wakes the save worker, which ends as the document is gone
            doc.save_requester.notify_one();
        }
    }

    pub fn get_document(&self, document_id: &uuid::Uuid) -> Option<Ref<'_, Uuid, DocumentState>> {
        self.documents.get(document_id)
    }

    pub fn get_document_mut(
        &self,
        document_id: &uuid::Uuid,
    ) -> Option<dashmap::mapref::one::RefMut<'_, uuid::Uuid, DocumentState>> {
        self.documents.get_mut(document_id)
    }

    /// Loads a document from storage, decodes it, and insert it into the websocket manager
    /// Doesn't return the document state, only adds it to the documents [DashMap].
    ///
    /// Params:
    /// - project_id: The project the document belongs to
    /// - document_id: The id of the document to load
    /// - client_id: The id of the client that requested the document, will be inserted into the document's clients list
    ///
    /// Before loading, verifies (via `project_section_docs`) that the document belongs to
    /// `project_id`; documents of other projects and unknown documents are refused.
    ///
    /// Returns None if the document is already loaded, belongs to another project, or an
    /// error occurs
    pub async fn load_document_from_storage(
        &self,
        project_id: &uuid::Uuid,
        document_id: &uuid::Uuid,
        client_id: Option<&Uuid>,
    ) -> Option<()> {
        // Check if the document is already loaded
        if self.documents.contains_key(document_id) {
            return None;
        }
        debug!("Creating ydoc for section {}", document_id);

        // The document must belong to a block editor of a section of `project_id`
        // (`project_section_docs`, written together with the section), the client-supplied
        // project id alone isn't trusted.
        match project_sections::project_of_doc(&self.pool, *document_id).await {
            Ok(Some(actual_project_id)) if actual_project_id == *project_id => {}
            other => {
                error!(
                    "Refusing to load document {}: belongs to {:?}, not project {}",
                    document_id, other, project_id
                );
                return None;
            }
        }

        let ydoc = Doc::new();
        let binary_update = section_content::read(&self.settings, *document_id)
            .await
            .unwrap_or_default();

        if !binary_update.is_empty() {
            let update = match Update::decode_v1(&binary_update) {
                Ok(update) => update,
                Err(e) => {
                    error!("Couldn't decode section {}: {}", document_id, e);
                    return None;
                }
            };
            if let Err(e) = ydoc.transact_mut().apply_update(update) {
                error!(
                    "Couldn't apply update to ydoc for section {}: {}",
                    document_id, e
                );
                return None;
            }
        }

        let (tx, _) = broadcast::channel(100);
        let save_requester = Arc::new(tokio::sync::Notify::new());
        let doc_state = DocumentState {
            project_id: *project_id,
            broadcast_tx: tx,
            save_requester: save_requester.clone(),
            active_clients: client_id.map(|x| vec![*x]).unwrap_or_default(),
            doc: ydoc,
        };
        // Another client may have loaded the document while this one was reading it, its state
        // (with the edits made since) wins
        match self.documents.entry(*document_id) {
            dashmap::Entry::Occupied(_) => return None,
            dashmap::Entry::Vacant(entry) => {
                entry.insert(doc_state);
            }
        }
        self.spawn_document_save_worker(project_id, document_id, save_requester);
        Some(())
    }

    /// Combines [load_document_from_storage] and [get_document].
    ///
    /// Returns None if the document is neither in the documents DashMap nor could be loaded from
    /// storage, e.g. because it belongs to another project. Unknown documents are never created.
    pub async fn get_or_load_from_storage(
        &self,
        project_id: &uuid::Uuid,
        document_id: &uuid::Uuid,
        client_id: Option<&Uuid>,
    ) -> Option<Ref<'_, Uuid, DocumentState>> {
        if let Some(doc) = self.get_document(document_id) {
            return (doc.project_id == *project_id).then_some(doc);
        }
        // `None` may also mean another client loaded it concurrently, so look again
        self.load_document_from_storage(project_id, document_id, client_id)
            .await;
        self.get_document(document_id)
            .filter(|doc| doc.project_id == *project_id)
    }

    /// Combines [`self.load_document_from_storage`] and [self.get_document_mut].
    ///
    /// Returns None if the document is neither in the documents DashMap nor could be loaded from storage
    pub async fn get_mut_or_load_from_storage(
        &self,
        project_id: &uuid::Uuid,
        document_id: &uuid::Uuid,
        client_id: Option<&Uuid>,
    ) -> Option<RefMut<'_, Uuid, DocumentState>> {
        if let Some(doc) = self.get_document_mut(document_id) {
            return (doc.project_id == *project_id).then_some(doc);
        }
        self.load_document_from_storage(project_id, document_id, client_id)
            .await;
        self.get_document_mut(document_id)
            .filter(|doc| doc.project_id == *project_id)
    }

    fn spawn_document_save_worker(
        &self,
        project_id: &uuid::Uuid,
        document_id: &uuid::Uuid,
        save_requester: Arc<tokio::sync::Notify>,
    ) {
        let project_id = *project_id;
        let document_id = *document_id;
        let documents = Arc::clone(&self.documents);
        let pool = self.pool.clone();
        let settings = Arc::clone(&self.settings);

        tokio::task::spawn(async move {
            let mut last_save_time = std::time::Instant::now();

            loop {
                save_requester.notified().await; // Wait for notification to save. Even if notify_one() is called multiple times we will only save one time
                debug!(
                    "Save for document {} requested, {:?} elapsed since last safe.",
                    document_id,
                    last_save_time.elapsed()
                );
                if last_save_time.elapsed() < std::time::Duration::from_millis(500) {
                    debug!(
                        "Postponed save for document {} because it was already saved recently.",
                        document_id
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    // Wait 500ms before saving again
                }
                last_save_time = std::time::Instant::now();
                // a clone, so no shard lock of the DashMap is held while saving. A document
                // that was evicted and loaded again has its own worker.
                let doc = match documents.get(&document_id) {
                    Some(doc) if Arc::ptr_eq(&doc.save_requester, &save_requester) => doc.clone(),
                    _ => {
                        debug!(
                            "Document {} no longer in DashMap, killing save worker",
                            document_id
                        );
                        break;
                    }
                };
                match doc
                    .save_document_to_storage(&project_id, &document_id, &pool, &settings)
                    .await
                {
                    Ok(_) => {
                        debug!("Saved document {}", document_id);
                    }
                    Err(_) => {
                        error!("Failed to save document {}", document_id);
                    }
                }
            }
        });
    }
}

/// Represents a single document (e.g. a section).
///
/// Holds the actual content as a [Doc] and a list of all active clients
/// Also makes sure that the document is saved to the project_storage on changes.
///
/// ## Saving Logic
/// Since we don't want to do unnecessary saves to the project_storage (e.g. when many clients
/// are doing changes in a short time frame), we need to debounce the save operation.
/// Each document has its own tokio task for saving and gets notified of changes via a tokio Notify notification.
/// The thread keeps track of the last save time and waits for at least 500ms before saving again.
#[derive(Clone)]
pub struct DocumentState {
    /// project the document belongs to, clients of other projects can't join it
    pub project_id: uuid::Uuid,
    /// channel to broadcast messages to all clients in this document
    pub broadcast_tx: broadcast::Sender<BroadcastMessage>,
    /// notify channel
    pub save_requester: Arc<tokio::sync::Notify>,
    /// list of client ids currently connected to this document
    pub active_clients: Vec<uuid::Uuid>,
    /// actual yrs document
    pub doc: Doc,
}

impl DocumentState {
    pub fn spawn_document_save_worker() {
        tokio::task::spawn(async move {});
    }

    /// Encodes the document's current state as a yrs update and persists it to the CRDT
    /// content file for `document_id`, then touches the owning project's last-interaction
    /// timestamp. Fails without writing anything if the section no longer belongs to
    /// `project_id` (e.g. it was deleted or reassigned concurrently). The document's row stays
    /// locked while the file is written, so a delete can't remove the file in between.
    pub async fn save_document_to_storage(
        &self,
        project_id: &uuid::Uuid,
        document_id: &uuid::Uuid,
        pool: &PgPool,
        settings: &Settings,
    ) -> Result<(), ()> {
        let binary_update = self.doc.transact().encode_diff_v1(&StateVector::default());

        // Bail out if the section was deleted (or reassigned to another project) concurrently.
        let mut tx = pool.begin().await.map_err(|_| ())?;
        match project_sections::lock_doc(&mut tx, *document_id).await {
            Ok(Some(actual_project_id)) if actual_project_id == *project_id => {}
            _ => return Err(()),
        }

        section_content::write(settings, *document_id, &binary_update)
            .await
            .map_err(|_| ())?;
        tx.commit().await.map_err(|_| ())?;
        folders::touch_project_last_interaction(pool, *project_id)
            .await
            .map_err(|_| ())?;

        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct BroadcastMessage {
    pub sender_id: uuid::Uuid,
    pub message: WebsocketMessage,
}

/// Application-level WebSocket messages encoded as a single identifier byte followed by a payload.
/// The first byte of an incoming frame selects the variant:
/// - `10` => `CONNECT` (JSON)
/// - `11` => `WELCOME` (JSON)
/// - `20` => `GETDOC` (raw bytes)
/// - `30` => `DOCUPDATE` (raw bytes)
/// - `31` => `RECEIVEDDOCUPDATE` (no payload)
/// - `40` => `SETCURSOR` (JSON)
/// - `41` => `REMOVECURSOR` (JSON)
/// - `50` => `DISCONNECT` (JSON)
/// - `60` => `ERROR` (JSON)
#[derive(Clone, Debug)]
pub enum WebsocketMessage {
    /// Client requests to connect to a document session.
    CONNECT(ConnectMessage),
    /// Server acknowledges a successful connection and assigns a client identifier.
    WELCOME(WelcomeMessage),
    /// Client requests the current document contents; payload contains their StateVector
    GETDOC(Vec<u8>),
    /// Document delta/update payload; payload is an encoded yrs/yjs update
    DOCUPDATE(Vec<u8>),
    /// Document update received
    RECEIVEDDOCUPDATE,
    /// Client announces or updates its selection/cursor location.
    SETCURSOR(SetCursorMessage),
    /// Client removes its cursor/selection from the shared state.
    REMOVECURSOR(RemoveCursorMessage),
    /// Client indicates it is disconnecting from the document session. They may connect to another document or disconnect completely.
    DISCONNECT(DisconnectMessage),
    /// Server reports an error condition.
    ERROR(ErrorMessage),
}
/// Errors that can occur while decoding/encoding `WebsocketMessage` frames.
#[derive(Debug)]
pub enum WebsocketDecodeEncodeError {
    /// The provided frame had no bytes, so no message identifier could be read.
    EmptyMessage,
    /// The first byte did not match any known message identifier.
    UnknownMessageType,
    /// JSON (de)serialization failed for a message whose payload is JSON.
    SerdeError(serde_json::Error),
}
/// Converts a `serde_json::Error` into `WebsocketDecodeEncodeError` to simplify decoding code.
impl From<serde_json::Error> for WebsocketDecodeEncodeError {
    fn from(value: Error) -> Self {
        WebsocketDecodeEncodeError::SerdeError(value)
    }
}

impl From<WebsocketMessage> for Vec<u8> {
    fn from(val: WebsocketMessage) -> Self {
        let mut res = Vec::new();
        match val {
            WebsocketMessage::CONNECT(msg) => {
                res.push(10);
                res.extend(serde_json::to_vec(&msg).unwrap());
            }
            WebsocketMessage::WELCOME(msg) => {
                res.push(11);
                res.extend(serde_json::to_vec(&msg).unwrap());
            }
            WebsocketMessage::GETDOC(data) => {
                res.push(20);
                res.extend(data);
            }
            WebsocketMessage::DOCUPDATE(data) => {
                res.push(30);
                res.extend(data);
            }
            WebsocketMessage::RECEIVEDDOCUPDATE => {
                res.push(31);
            }
            WebsocketMessage::SETCURSOR(msg) => {
                res.push(40);
                res.extend(serde_json::to_vec(&msg).unwrap());
            }
            WebsocketMessage::REMOVECURSOR(msg) => {
                res.push(41);
                res.extend(serde_json::to_vec(&msg).unwrap());
            }
            WebsocketMessage::DISCONNECT(msg) => {
                res.push(50);
                res.extend(serde_json::to_vec(&msg).unwrap());
            }
            WebsocketMessage::ERROR(msg) => {
                res.push(60);
                res.extend(serde_json::to_vec(&msg).unwrap());
            }
        }
        res
    }
}
/// Decodes a WebSocket frame (as bytes) into a `WebsocketMessage`.
/// Expects the first byte to be a message identifier; the remaining bytes are the payload.
impl TryFrom<Vec<u8>> for WebsocketMessage {
    type Error = WebsocketDecodeEncodeError;
    fn try_from(value: Vec<u8>) -> Result<Self, Self::Error> {
        let identifier_byte = match value.first() {
            Some(byte) => byte,
            None => return Err(WebsocketDecodeEncodeError::EmptyMessage),
        };
        match identifier_byte {
            10 => Ok(WebsocketMessage::CONNECT(serde_json::from_slice::<
                ConnectMessage,
            >(&value[1..])?)),
            11 => Ok(WebsocketMessage::WELCOME(serde_json::from_slice::<
                WelcomeMessage,
            >(&value[1..])?)),
            20 => Ok(WebsocketMessage::GETDOC(value[1..].to_vec())),
            30 => Ok(WebsocketMessage::DOCUPDATE(value[1..].to_vec())),
            31 => Ok(WebsocketMessage::RECEIVEDDOCUPDATE),
            40 => Ok(WebsocketMessage::SETCURSOR(serde_json::from_slice::<
                SetCursorMessage,
            >(&value[1..])?)),
            41 => Ok(WebsocketMessage::REMOVECURSOR(serde_json::from_slice::<
                RemoveCursorMessage,
            >(&value[1..])?)),
            50 => Ok(WebsocketMessage::DISCONNECT(serde_json::from_slice::<
                DisconnectMessage,
            >(&value[1..])?)),
            60 => Ok(WebsocketMessage::ERROR(serde_json::from_slice::<
                ErrorMessage,
            >(&value[1..])?)),
            &_ => Err(WebsocketDecodeEncodeError::UnknownMessageType),
        }
    }
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ConnectMessage {
    /// Identifier of the document the client wants to join.
    pub document_id: uuid::Uuid,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct WelcomeMessage {
    /// Server-assigned identifier for this client connection.
    pub client_id: uuid::Uuid,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SetCursorMessage {
    /// Identifier of the client whose cursor/selection is being updated.
    pub client_id: uuid::Uuid,
    /// Identifier of the editor block the cursor refers to.
    pub block_id: uuid::Uuid,
    /// Start offset of the cursor/selection within the referenced block.
    pub start: usize,
    /// Optional end offset for a selection; `None` represents a caret without a selection range.
    pub end: Option<usize>,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RemoveCursorMessage {
    /// Identifier of the client whose cursor/selection should be removed.
    pub client_id: uuid::Uuid,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DisconnectMessage {
    /// Identifier of the client that is disconnecting.
    pub client_id: uuid::Uuid,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ErrorMessage {
    /// (HTTP-like) Status code representing the error category.
    pub status: u16,
    /// Human-readable error description.
    pub error: String,
}

/// Interval between server-initiated WebSocket `Ping` frames. Keeps idle connections alive through
/// reverse proxies / load balancers that close connections without traffic (e.g. nginx's default
/// `proxy_read_timeout` of 60s), so it must stay well below the shortest such timeout.
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);

/// A connection that sent nothing (not even a `Pong` answering our pings) for this long is
/// considered dead, e.g. a client that lost its network without the TCP connection being closed.
pub(crate) const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(60);

/// Upgrades the connection to a WebSocket and drives the collaborative-editing protocol
/// for a project: parses/dispatches incoming client messages via [`handle_client_msg`],
/// relays broadcast updates from other clients, and on disconnect removes the client from
/// the document's active-client list, saving and evicting the document once no clients
/// remain attached to it.
#[get("/api/projects/<_>/websocket")]
pub async fn websocket<'a>(
    ws: ws::WebSocket,
    auth: AuthorizedProject,
    pool: &'a State<PgPool>,
    settings: &'a State<Settings>,
    websocket_manager: &'a State<Arc<WebsocketManager>>,
) -> ws::Channel<'a> {
    let pool = pool.inner().clone();
    let settings = settings.inner().clone();
    let project_id = auth.id;
    ws.channel(move |mut stream| Box::pin(async move {
        let client_id = uuid::Uuid::new_v4();
        let mut document_id : Option<uuid::Uuid> = None;
        let mut broadcast_rx : Option<broadcast::Receiver<BroadcastMessage>> = None;

        let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await; // the first tick completes immediately
        let mut last_activity = tokio::time::Instant::now();

        'conn: loop {
            tokio::select! {
                // Keep the connection from looking idle to proxies
                _ = heartbeat.tick() => {
                    if last_activity.elapsed() > HEARTBEAT_TIMEOUT {
                        info!("WebSocket client {} timed out, no frames for {:?} (document {:?})", client_id, last_activity.elapsed(), document_id);
                        break;
                    }
                    if let Err(e) = stream.send(ws::Message::Ping(Vec::new())).await {
                        info!("WebSocket client {} gone, failed to send heartbeat ping: {}", client_id, e);
                        break;
                    }
                },
                // Handle messages from the client
                msg_result = stream.next() => {
                    let result = match msg_result {
                        Some(result) => result,
                        None => {
                            info!("WebSocket client {} closed the stream (document {:?})", client_id, document_id);
                            break;
                        }
                    };
                    let msg = match result {
                        Ok(msg) => msg,
                        Err(e) => {
                            info!("WebSocket client {} connection error (document {:?}): {}", client_id, document_id, e);
                            break;
                        }
                    };

                    last_activity = tokio::time::Instant::now();

                    match msg {
                        // Control frames carry no protocol message (browsers answer our pings with pongs).
                        ws::Message::Ping(_) | ws::Message::Pong(_) => continue,
                        ws::Message::Close(frame) => {
                            info!("WebSocket client {} sent close frame {:?} (document {:?})", client_id, frame, document_id);
                            break;
                        }
                        _ => {}
                    }

                    let data = msg.into_data();
                    let ws_msg = match WebsocketMessage::try_from(data) {
                        Ok(msg) => msg,
                        Err(e) => {
                            error!("Failed to parse WebSocket message: {:?}", e);
                            let error_msg = match e {
                                WebsocketDecodeEncodeError::EmptyMessage => {
                                    warn!("Received empty WebSocket message, ignoring");
                                    Some(ErrorMessage {
                                        status: 400,
                                        error: "Empty message".to_string(),
                                    })
                                }
                                WebsocketDecodeEncodeError::UnknownMessageType => {
                                    warn!("Received WebSocket message with unknown type, ignoring");
                                    Some(ErrorMessage {
                                        status: 400,
                                        error: "Unknown message type".to_string(),
                                    })
                                }
                                WebsocketDecodeEncodeError::SerdeError(json_err) => {
                                    error!("JSON deserialization error in WebSocket message: {}", json_err);
                                    Some(ErrorMessage {
                                        status: 400,
                                        error: format!("JSON error: {}", json_err),
                                    })
                                }
                            };

                            if let Some(msg) = error_msg {
                                let error_ws_msg = WebsocketMessage::ERROR(msg);
                                let data: Vec<u8> = error_ws_msg.into();
                                if let Err(e) = stream.send(data.into()).await {
                                    error!("Failed to send error message: {}", e);
                                    break 'conn;
                                }
                            }
                            continue;
                        }
                    };

                    let result = handle_client_msg(
                        ws_msg,
                        &client_id,
                        &project_id,
                        &mut document_id,
                        &mut broadcast_rx,
                        websocket_manager.inner().clone(),
                        pool.clone(),
                        &settings,
                    ).await;

                    match result {
                        Ok(responses) => {
                            for response in responses {
                                let data: Vec<u8> = response.into();
                                if let Err(e) = stream.send(data.into()).await {
                                    error!("Failed to send response: {}", e);
                                    break 'conn;
                                }
                            }
                        }
                        Err(err) => {
                            let data: Vec<u8> = WebsocketMessage::ERROR(err).into();
                            if let Err(e) = stream.send(data.into()).await {
                                error!("Failed to send handle_client_msg error: {}", e);
                                break;
                            }
                        }
                    }
                },
                // Handle messages from the broadcast channel
                Some(recv_result) = async {
                    match broadcast_rx.as_mut() {
                        Some(rx) => Some(rx.recv().await),
                        None => None,
                    }
                } => {
                    match recv_result {
                        Ok(broadcast_msg) => {
                            if broadcast_msg.sender_id != client_id { // Don't send messages back to the sender
                                let data: Vec<u8> = broadcast_msg.message.into();
                                if let Err(e) = stream.send(data.into()).await {
                                    error!("Failed to send broadcast message: {}", e);
                                    break;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            // Updates were lost for this client; closing makes it reconnect and
                            // resync (CONNECT/GETDOC + push of its local state) instead of diverging.
                            warn!("WebSocket client {} lagged behind and missed {} broadcast messages, closing connection to force a resync", client_id, skipped);
                            break;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            broadcast_rx = None;
                        }
                    }
                },
                else => break,
            }
        }

        // Cleanup on disconnect
        //todo: send remove cursor message to all clients
        if let Some(doc_id) = document_id
            && let Some(mut state) = websocket_manager.documents.get_mut(&doc_id) {
                state.active_clients.retain(|&id| id != client_id);
                if state.active_clients.is_empty() {
                    let state_to_save = state.clone();
                    let save_worker_notifier = state.save_requester.clone();
                    drop(state); // Release lock before saving and potentially removing

                    // Re-check and remove atomically
                    websocket_manager.documents.remove_if(&doc_id, |_, s| {
                        s.active_clients.is_empty()
                    });

                    // If it was removed, save it
                    if !websocket_manager.documents.contains_key(&doc_id) {
                        save_worker_notifier.notify_one(); // Shutdown save worker notifier.
                        let _ = state_to_save.save_document_to_storage(
                            &project_id,
                            &doc_id,
                            &pool,
                            &settings
                        ).await;
                    }
                }
            }

        Ok(())
    }))
}

/// Dispatches a single decoded `WebsocketMessage` from a client, updating the shared
/// document state (creating/loading it on `CONNECT`, applying and broadcasting updates on
/// `DOCUPDATE`, relaying cursor messages, and saving/evicting the document on
/// `DISCONNECT` when it was the last active client) and returns the response message(s)
/// to send back to the sender.
async fn handle_client_msg(
    msg: WebsocketMessage,
    client_id: &uuid::Uuid,
    project_id: &uuid::Uuid,
    document_id: &mut Option<uuid::Uuid>,
    broadcast_rx: &mut Option<broadcast::Receiver<BroadcastMessage>>,
    websocket_manager: Arc<WebsocketManager>,
    pool: PgPool,
    settings: &Settings,
) -> Result<Vec<WebsocketMessage>, ErrorMessage> {
    match msg {
        WebsocketMessage::CONNECT(msg) => {
            debug!("Received CONNECT message from client {}", client_id);
            *document_id = Some(msg.document_id);
            let doc_id = msg.document_id;

            let Some(state) = websocket_manager
                .get_or_load_from_storage(project_id, &doc_id, Some(client_id))
                .await
            else {
                *document_id = None;
                return Err(ErrorMessage {
                    status: 404,
                    error: "Document could not be loaded.".to_string(),
                });
            };

            broadcast_rx.replace(state.broadcast_tx.subscribe());
            drop(state); // release the read guard before taking the write guard below

            // Loading a document registers the client, but joining an already-loaded one (e.g. a
            // second collaborator or a reconnect) doesn't. Without this the client wouldn't count as
            // active and the document would be saved and evicted while it is still connected.
            if let Some(mut state) = websocket_manager.get_document_mut(&doc_id)
                && !state.active_clients.contains(client_id)
            {
                state.active_clients.push(*client_id);
            }

            let responses = vec![WebsocketMessage::WELCOME(WelcomeMessage {
                client_id: *client_id,
            })];

            Ok(responses)
        }
        WebsocketMessage::GETDOC(raw_statevec) => {
            debug!("Received GETDOC message from client {}", client_id);
            if let Some(doc_id) = document_id {
                let statevec: StateVector = match StateVector::decode_v1(&raw_statevec) {
                    Ok(statevec) => statevec,
                    Err(e) => {
                        error!("Failed to decode StateVector: {}", e);
                        return Err(ErrorMessage {
                            status: 400,
                            error: format!("Failed to decode StateVector: {}", e),
                        });
                    }
                };
                if let Some(state) = websocket_manager.get_document_mut(doc_id) {
                    let binary_update = state.doc.transact().encode_diff_v1(&statevec);
                    return Ok(vec![WebsocketMessage::DOCUPDATE(binary_update)]);
                }
            }
            Err(ErrorMessage {
                status: 404,
                error: "Document not found. Make sure you connect first and provide a valid document id.".to_string(),
            })
        }
        WebsocketMessage::DOCUPDATE(raw_update) => {
            debug!("Received DOCUPDATE message from client {}", client_id);

            if let Some(doc_id) = document_id {
                // Decode update from client
                let update: Update = match Update::decode_v1(&raw_update) {
                    Ok(update) => update,
                    Err(e) => {
                        error!("Failed to decode update: {}", e);
                        return Err(ErrorMessage {
                            status: 400,
                            error: format!("Failed to decode update: {}", e),
                        });
                    }
                };

                // Apply update to server document state
                let doc = match websocket_manager.get_document_mut(doc_id){
                    Some(doc) => doc,
                    None => {
                        return Err(ErrorMessage {
                            status: 404,
                            error: "Document not found. Make sure you connect first and provide a valid document id.".to_string(),
                        })
                    }
                };

                let mut txn = doc.doc.transact_mut();
                if let Err(e) = txn.apply_update(update) {
                    error!("Failed to apply yrs update: {}", e);
                    return Err(ErrorMessage {
                        status: 500,
                        error: format!("Failed to apply update: {}", e),
                    });
                }

                // Broadcast update to all clients (except the sender)
                let sender = doc.broadcast_tx.clone();
                drop(txn); // must drop txn before dropping doc or using it

                // Notify save worker to save the document
                doc.save_requester.notify_one();

                drop(doc);

                let _ = sender.send(BroadcastMessage {
                    sender_id: *client_id,
                    message: DOCUPDATE(raw_update),
                });
            }
            Ok(vec![RECEIVEDDOCUPDATE])
        }
        WebsocketMessage::SETCURSOR(msg) => {
            // Broadcast update to all clients (except the sender)
            if let Some(doc_id) = document_id {
                let doc = match websocket_manager.get_document_mut(doc_id) {
                    Some(doc) => doc,
                    None => {
                        return Err(ErrorMessage {
                            status: 404,
                            error: "Document not found. Make sure you connect first and provide a valid document id.".to_string(),
                        })
                    }
                };

                let sender = doc.broadcast_tx.clone();
                drop(doc);
                let _ = sender.send(BroadcastMessage {
                    sender_id: *client_id,
                    message: SETCURSOR(msg),
                });
            }
            Ok(vec![])
        }
        WebsocketMessage::REMOVECURSOR(msg) => {
            // Broadcast update to all clients (except the sender)
            if let Some(doc_id) = document_id {
                let doc = match websocket_manager.get_document_mut(doc_id) {
                    Some(doc) => doc,
                    None => {
                        return Err(ErrorMessage {
                            status: 404,
                            error: "Document not found. Make sure you connect first and provide a valid document id.".to_string(),
                        })
                    }
                };

                let sender = doc.broadcast_tx.clone();
                drop(doc);
                let _ = sender.send(BroadcastMessage {
                    sender_id: *client_id,
                    message: REMOVECURSOR(msg),
                });
            }
            Ok(vec![])
        }
        WebsocketMessage::DISCONNECT(_msg) => {
            // Remove client from document state, remove document state if no clients are left
            if let Some(doc_id) = document_id {
                let doc_id = *doc_id;

                if let Some(mut state) = websocket_manager.get_document_mut(&doc_id) {
                    let sender = state.broadcast_tx.clone();
                    let _ = sender.send(BroadcastMessage {
                        sender_id: *client_id,
                        message: REMOVECURSOR(RemoveCursorMessage {
                            client_id: *client_id,
                        }),
                    });
                    state.active_clients.retain(|&id| id != *client_id);
                    if state.active_clients.is_empty() {
                        let state_to_save = state.clone();
                        let save_worker_notifier = state.save_requester.clone();
                        drop(state);

                        websocket_manager
                            .documents
                            .remove_if(&doc_id, |_, s| s.active_clients.is_empty());

                        if !websocket_manager.documents.contains_key(&doc_id) {
                            save_worker_notifier.notify_one(); // Notify the save worker to shut itself down
                            let _ = state_to_save
                                .save_document_to_storage(project_id, &doc_id, &pool, settings)
                                .await;
                        }
                    }
                }
                *document_id = None;
            }
            Ok(vec![])
        }
        _ => {
            error!("Unexpected websocket message: {:?}", msg);
            Ok(vec![])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::repositories::users;
    use crate::settings::ExportServer;
    use yrs::{Text, WriteTxn};

    fn dummy_settings() -> Settings {
        Settings {
            app_title: "test".to_string(),
            project_cache_time: 0,
            data_path: "/tmp".to_string(),
            database_max_connections: 1,
            file_lock_timeout: 0,
            backup_to_file_interval: 0,
            max_connections_to_rendering_server: 0,
            max_import_threads: 0,
            export_servers: vec![ExportServer {
                hostname: "".to_string(),
                port: 0,
                domain_name: "".to_string(),
            }],
            ..crate::session::login::integration_tests::test_settings()
        }
    }

    async fn seed_project(pool: &PgPool) -> Uuid {
        let team_id = users::ensure_default_team(pool).await.unwrap();
        sqlx::query_scalar!(
            "INSERT INTO projects (title, owner_team_id) VALUES ('Test', $1) RETURNING id",
            team_id
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Adds a chapter to the project, returns the id of its content document
    async fn seed_doc(pool: &PgPool, project_id: Uuid) -> Uuid {
        use crate::db::repositories::project_sections;
        use crate::templates_editor::legacy_template::*;
        use crate::templates_editor::template::FieldValue;
        let layout = legacy_layout();
        let mut tx = pool.begin().await.unwrap();
        let tree = project_sections::create_for_project(&mut tx, project_id, &layout, "Test")
            .await
            .unwrap();
        let chapter = crate::templates_editor::values::instantiate(&layout, SECTION_VIEW).unwrap();
        project_sections::add_child(
            &mut tx,
            project_id,
            tree.0[CONTENTS_VIEW].id,
            None,
            &chapter,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        match chapter.values.0[CONTENT] {
            FieldValue::Yrs(doc) => doc,
            _ => unreachable!(),
        }
    }

    #[sqlx::test]
    async fn refuses_to_load_a_section_that_belongs_to_another_project(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let real_project = seed_project(&pool).await;
        let other_project = seed_project(&pool).await;
        let section_id = seed_doc(&pool, real_project).await;

        let manager = WebsocketManager::new(pool.clone(), Arc::new(dummy_settings()));
        // Unknown documents are refused as well
        let unknown = Uuid::new_v4();
        assert_eq!(
            manager
                .load_document_from_storage(&real_project, &unknown, None)
                .await,
            None
        );
        // Attempt to attach to the section under the WRONG project id.
        let result = manager
            .load_document_from_storage(&other_project, &section_id, None)
            .await;
        assert_eq!(result, None);
        assert!(!manager.documents.contains_key(&section_id));

        // The correct project id succeeds.
        let result = manager
            .load_document_from_storage(&real_project, &section_id, None)
            .await;
        assert_eq!(result, Some(()));
        assert!(manager.documents.contains_key(&section_id));
        Ok(())
    }

    #[sqlx::test]
    async fn get_or_load_never_hands_out_documents_of_other_projects(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let real_project = seed_project(&pool).await;
        let other_project = seed_project(&pool).await;
        let section_id = seed_doc(&pool, real_project).await;
        let manager = WebsocketManager::new(pool.clone(), Arc::new(dummy_settings()));

        // refused and unknown documents aren't created as new empty documents
        assert!(
            manager
                .get_or_load_from_storage(&other_project, &section_id, None)
                .await
                .is_none()
        );
        assert!(
            manager
                .get_or_load_from_storage(&real_project, &Uuid::new_v4(), None)
                .await
                .is_none()
        );
        assert!(manager.documents.is_empty());

        // once loaded for its project, other projects still can't join it
        assert!(
            manager
                .get_or_load_from_storage(&real_project, &section_id, None)
                .await
                .is_some()
        );
        assert!(
            manager
                .get_or_load_from_storage(&other_project, &section_id, None)
                .await
                .is_none()
        );
        assert!(
            manager
                .get_mut_or_load_from_storage(&other_project, &section_id, None)
                .await
                .is_none()
        );
        Ok(())
    }

    #[sqlx::test]
    async fn save_document_to_storage_writes_crdt_bytes_and_touches_project(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let section_id = seed_doc(&pool, project_id).await;

        let settings = dummy_settings();
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            let text = txn.get_or_insert_text("content");
            text.push(&mut txn, "hello");
        }
        let (tx, _) = broadcast::channel(1);
        let state = DocumentState {
            project_id,
            broadcast_tx: tx,
            save_requester: Arc::new(tokio::sync::Notify::new()),
            active_clients: vec![],
            doc,
        };

        state
            .save_document_to_storage(&project_id, &section_id, &pool, &settings)
            .await
            .unwrap();

        let bytes = section_content::read(&settings, section_id).await.unwrap();
        assert!(!bytes.is_empty());
        section_content::delete(&settings, section_id)
            .await
            .unwrap();

        // Saving against the wrong project id must fail without writing anything.
        let other_project = seed_project(&pool).await;
        let result = state
            .save_document_to_storage(&other_project, &section_id, &pool, &settings)
            .await;
        assert!(result.is_err());
        Ok(())
    }

    #[sqlx::test]
    async fn connect_registers_every_client_on_an_already_loaded_document(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let section_id = seed_doc(&pool, project_id).await;

        let settings = Arc::new(dummy_settings());
        let manager = Arc::new(WebsocketManager::new(pool.clone(), settings.clone()));
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());

        // Two sessions (a collaborator, or the same user after a reconnect) CONNECT in turn.
        for client_id in [first, second] {
            let mut document_id = None;
            let mut broadcast_rx = None;
            let responses = handle_client_msg(
                WebsocketMessage::CONNECT(ConnectMessage {
                    document_id: section_id,
                }),
                &client_id,
                &project_id,
                &mut document_id,
                &mut broadcast_rx,
                manager.clone(),
                pool.clone(),
                &settings,
            )
            .await
            .expect("CONNECT should succeed");
            assert!(matches!(
                responses.as_slice(),
                [WebsocketMessage::WELCOME(_)]
            ));
            assert!(broadcast_rx.is_some());
        }

        // Otherwise the first session leaving would empty the list and evict the document under
        // the second one.
        let state = manager.get_document(&section_id).unwrap();
        assert_eq!(state.active_clients, vec![first, second]);
        Ok(())
    }
}
