import {FieldValue, Person} from "../api_requests";
import {Emitter, Reconnector, socket_url} from "./Reconnect";

/** A connection holding a field lock (one browser tab of a user) */
export interface Holder {
    conn_id: string;
    user_id: string;
    name: string;
    /** CSS color of the user */
    color: string;
}

/** A connection to the project, with the section it shows (null: none, e.g. the project settings) */
export interface PresenceClient extends Holder {
    section_id: string | null;
}

/** The events of a {@link CollabClient} with their data */
export interface CollabEvents {
    /** Connected (again), lock table and presence were replaced. Changes made before may not have
     * been broadcast to this tab (also on the first connection: data loaded while it was set up
     * may predate it), the shown data should be loaded again, see {@link CollabClient.sessions} */
    welcome: {};
    /** Another connection locked a field (also after a lock of this tab was denied unasked) */
    locked: { section_id: string, field: string, holder: Holder };
    /** A field was unlocked, also one this tab held (e.g. its lease expired) */
    unlocked: { section_id: string, field: string };
    /** Another connection takes over a field this tab holds: save it, then unlock it */
    lock_revoked: { section_id: string, field: string, by: Holder };
    /** Another connection saved values of a section: the stored values of the fields it changed
     * (null: removed, or in the other map), split like a loaded section into the ones its view
     * shows and the orphaned ones, and the persons the shown ones reference */
    values_changed: {
        section_id: string,
        values: { [field: string]: FieldValue | null },
        orphaned_values: { [field: string]: FieldValue | null },
        persons: { [id: string]: Person },
    };
    /** Another connection added or moved sections, or the server created missing ones */
    tree_changed: {};
    /** Another connection deleted sections (the tree changed, no `tree_changed` is sent) */
    section_deleted: { section_ids: string[] };
    /** Another connection changed the project's template, `by` is the name of its user */
    template_changed: { by: string | null };
    /** The connections to the project changed (joined, left, moved to another section) */
    presence: {};
    /** Whether the socket is connected */
    status: boolean;
}

/** Key of a field in the lock tables */
const key_of = (section_id: string, field: string) => section_id + "\u0000" + field;

/** A lock request the server doesn't answer (e.g. it replied with an error) counts as granted */
const LOCK_TIMEOUT_MS = 10000;

/**
 * Connection of this tab to the project's collaboration socket: field locks, presence of the other
 * users and broadcasts of changes made elsewhere. Reconnects with backoff, a reconnect starts a new
 * server session (new `conn_id`) of the same tab (`tab_id`), which takes over the locks of the
 * previous one if the server still has it; locks this tab wants are requested again then.
 *
 * The server doesn't send the broadcasts caused by this tab's own requests (sent with
 * `X-Collab-Tab`) back to it.
 */
export class CollabClient extends Emitter<CollabEvents> {
    /** Identifies this tab at the server, for its requests as well */
    readonly tab_id: string = crypto.randomUUID();
    private conn: string | null = null;
    /** The server sessions this tab had, see {@link sessions} */
    private session_count = 0;
    private user: string | null = null;

    private socket: WebSocket | null = null;
    private closed = false;
    private reconnector = new Reconnector(() => {
        if (!this.closed) this.connect();
    }, {
        lost: "Live sync with other users lost. Trying to reconnect…",
        restored: "Live sync with other users restored.",
    });

    /** Locks of other connections */
    private locks = new Map<string, Holder>();
    /** Locks this connection holds */
    private held = new Set<string>();
    /** Locks this tab wants (requested and not unlocked), requested again after a reconnect */
    private wanted = new Map<string, { section_id: string, field: string }>();
    /** Unanswered lock requests */
    private pending = new Map<string, ((result: { granted: true } | { granted: false, holder: Holder }) => void)[]>();
    private presence = new Map<string, PresenceClient>();
    private section_id: string | null = null;

    constructor(private readonly project_id: string) {
        super();
        this.connect();
    }

    /** This tab's connection id, null while disconnected */
    get conn_id(): string | null {
        return this.conn;
    }

    /** The user of this tab, known after the first connection */
    get user_id(): string | null {
        return this.user;
    }

    get connected(): boolean {
        return this.conn !== null;
    }

    /**
     * Counts the server sessions (welcomes) of this tab. Data loaded is kept up to date by the
     * broadcasts if the load started during the session it ended in; otherwise changes may have
     * been missed and it should be loaded again (unless a welcome event does that).
     */
    get sessions(): number {
        return this.session_count;
    }

    /**
     * Locks a field for this connection. Resolves when the server answered, without a connection
     * right away as granted: saving then only succeeds for fields nobody locked (409 otherwise).
     * `take_over` asks another holder to give the field up first.
     */
    lock(section_id: string, field: string, type: "lock" | "take_over" = "lock"): Promise<{ granted: true } | { granted: false, holder: Holder }> {
        const key = key_of(section_id, field);
        this.wanted.set(key, {section_id, field});
        if (!this.connected) return Promise.resolve({granted: true});
        return new Promise(resolve => {
            const waiting = this.pending.get(key) || [];
            waiting.push(resolve);
            this.pending.set(key, waiting);
            this.send({type, section_id, field});
            setTimeout(() => {
                const index = this.pending.get(key)?.indexOf(resolve) ?? -1;
                if (index < 0) return;
                this.pending.get(key)!.splice(index, 1);
                resolve({granted: true});
            }, LOCK_TIMEOUT_MS);
        });
    }

    /** Extends the lease of a held lock, it expires after 30 s without */
    renew(section_id: string, field: string) {
        this.send({type: "renew", section_id, field});
    }

    unlock(section_id: string, field: string) {
        const key = key_of(section_id, field);
        this.wanted.delete(key);
        this.held.delete(key);
        this.send({type: "unlock", section_id, field});
    }

    /**
     * Stops wanting a lock without unlocking it, e.g. because another connection holds it: it isn't
     * requested again after a reconnect.
     */
    abandon(section_id: string, field: string) {
        this.wanted.delete(key_of(section_id, field));
    }

    /** Tells the other users which section this tab shows */
    view_section(section_id: string | null) {
        this.section_id = section_id;
        this.send({type: "view_section", section_id});
    }

    /** The other connection holding a field, null if none (or this one) does */
    holder_of(section_id: string, field: string): Holder | null {
        return this.locks.get(key_of(section_id, field)) || null;
    }

    /** Whether this connection holds the lock of a field */
    holds(section_id: string, field: string): boolean {
        return this.held.has(key_of(section_id, field));
    }

    /** The connections to the project, this one included */
    clients(): PresenceClient[] {
        return Array.from(this.presence.values());
    }

    /** Disconnects until {@link open} is called, e.g. when the page is left */
    close() {
        this.closed = true;
        this.reconnector.stop();
        const socket = this.socket;
        // its close event is ignored, the connection ends here
        this.socket = null;
        socket?.close();
        this.disconnected();
    }

    /** Connects again after {@link close}, e.g. when the page is shown from the back-forward cache */
    open() {
        if (!this.closed) return;
        this.closed = false;
        this.connect();
    }

    /** Sends a message, dropped while disconnected (the state is sent again on the next welcome) */
    private send(message: object) {
        if (this.connected && this.socket?.readyState === WebSocket.OPEN) {
            this.socket.send(JSON.stringify(message));
        }
    }

    private connect() {
        // the server moves the locks of the tab's previous connection to the new one if it still has it
        const socket = new WebSocket(socket_url(`/api/projects/${this.project_id}/collab?tab=${encodeURIComponent(this.tab_id)}`));
        this.socket = socket;
        socket.onmessage = (event) => {
            if (this.socket !== socket) return;
            let message: any;
            try {
                message = JSON.parse(event.data);
            } catch (e) {
                console.error("Invalid collab message", event.data);
                return;
            }
            this.handle(message);
        };
        socket.onerror = (error) => console.error("Collab socket error:", error);
        socket.onclose = (event) => {
            // ignore sockets that were already replaced
            if (this.socket !== socket) return;
            this.socket = null;
            console.log(`Collab socket closed: code=${event.code} reason=${JSON.stringify(event.reason)}`);
            this.disconnected();
            if (!this.closed) this.reconnector.lost();
        };
    }

    /** The socket is gone: the locks of the connection are released (or resumed by the next one) */
    private disconnected() {
        const was_connected = this.connected;
        this.conn = null;
        this.held.clear();
        this.pending.forEach(waiting => waiting.forEach(resolve => resolve({granted: true})));
        this.pending.clear();
        if (was_connected) this.emit("status", false);
    }

    private handle(message: any) {
        const key = message.section_id !== undefined && message.field !== undefined
            ? key_of(message.section_id, message.field) : "";
        switch (message.type) {
            case "welcome": {
                this.conn = message.conn_id;
                this.user = message.user_id;
                this.session_count++;
                this.reconnector.established();
                this.locks.clear();
                this.held.clear();
                for (const lock of message.locks as ({ section_id: string, field: string, holder: Holder })[]) {
                    const lock_key = key_of(lock.section_id, lock.field);
                    if (lock.holder.conn_id !== this.conn_id) {
                        this.locks.set(lock_key, lock.holder);
                    } else if (this.wanted.has(lock_key)) {
                        // resumed from the previous connection
                        this.held.add(lock_key);
                    } else {
                        // resumed, but given up while the connection was lost
                        this.send({type: "unlock", section_id: lock.section_id, field: lock.field});
                    }
                }
                this.presence.clear();
                for (const client of message.clients as PresenceClient[]) {
                    this.presence.set(client.conn_id, client);
                }
                // the state of this tab is sent again (locks held already are renewed by it)
                this.wanted.forEach(({section_id, field}) => this.send({type: "lock", section_id, field}));
                this.send({type: "view_section", section_id: this.section_id});
                this.emit("status", true);
                this.emit("presence", {});
                this.emit("welcome", {});
                break;
            }
            case "lock_granted": {
                this.held.add(key);
                this.locks.delete(key);
                (this.pending.get(key) || []).forEach(resolve => resolve({granted: true}));
                this.pending.delete(key);
                break;
            }
            case "lock_denied": {
                this.locks.set(key, message.holder);
                this.held.delete(key);
                this.wanted.delete(key);
                const waiting = this.pending.get(key) || [];
                this.pending.delete(key);
                waiting.forEach(resolve => resolve({granted: false, holder: message.holder}));
                // e.g. a lock requested again after a reconnect: shown like a lock of the other connection
                if (waiting.length === 0) this.emit("locked", {section_id: message.section_id, field: message.field, holder: message.holder});
                break;
            }
            case "locked":
                // e.g. lost to a take over: not requested again after a reconnect
                this.locks.set(key, message.holder);
                this.held.delete(key);
                this.wanted.delete(key);
                this.emit("locked", {section_id: message.section_id, field: message.field, holder: message.holder});
                break;
            case "unlocked":
                this.locks.delete(key);
                this.held.delete(key);
                this.emit("unlocked", {section_id: message.section_id, field: message.field});
                break;
            case "lock_revoked":
                this.emit("lock_revoked", {section_id: message.section_id, field: message.field, by: message.by});
                break;
            case "values_changed":
                this.emit("values_changed", {
                    section_id: message.section_id,
                    values: message.values || {},
                    orphaned_values: message.orphaned_values || {},
                    persons: message.persons || {},
                });
                break;
            case "tree_changed":
                this.emit("tree_changed", {});
                break;
            case "section_deleted": {
                // the server sent `unlocked` for each lock of the deleted sections before
                const deleted = message.section_ids as string[];
                this.wanted.forEach(({section_id}, k) => {
                    if (deleted.indexOf(section_id) >= 0) this.wanted.delete(k);
                });
                this.emit("section_deleted", {section_ids: deleted});
                break;
            }
            case "template_changed":
                // the server sent `unlocked` for each lock of the project before
                this.wanted.clear();
                this.emit("template_changed", {by: message.by ?? null});
                break;
            case "presence_joined":
                this.presence.set(message.client.conn_id, message.client);
                this.emit("presence", {});
                break;
            case "presence_left":
                this.presence.delete(message.conn_id);
                this.emit("presence", {});
                break;
            case "presence_moved": {
                const client = this.presence.get(message.conn_id);
                if (client) client.section_id = message.section_id;
                this.emit("presence", {});
                break;
            }
            case "error":
                console.error(`Collab error ${message.status}: ${message.message}`);
                break;
            default:
                console.warn("Unknown collab message", message);
        }
    }
}

/** How a lock holder is shown: its name, or "you (another tab)" for the user's other tabs */
export function holder_label(h: Holder, me: CollabClient): string {
    return h.user_id === me.user_id ? "you (another tab)" : h.name;
}
