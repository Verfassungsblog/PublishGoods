import {show_alert} from "../tools";

const RECONNECT_BASE_DELAY_MS = 1000;
const RECONNECT_MAX_DELAY_MS = 30000;

/** The websocket URL of a server path, `wss:` if the page was loaded over https */
export function socket_url(path: string): string {
    const protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
    return `${protocol}//${window.location.host}${path}`;
}

/** Typed event handlers: `M` maps the event names to their data */
export class Emitter<M> {
    private handlers: { [K in keyof M]?: ((data: M[K]) => void)[] } = {};

    on = <K extends keyof M>(event: K, handler: (data: M[K]) => void) => {
        (this.handlers[event] ??= []).push(handler);
    };

    off = <K extends keyof M>(event: K, handler: (data: M[K]) => void) => {
        this.handlers[event] = this.handlers[event]?.filter(h => h !== handler);
    };

    /** Calls the handlers of `event`, a failing handler is logged and doesn't stop the others */
    emit = <K extends keyof M>(event: K, data: M[K]) => {
        // a handler may (un)register handlers
        for (const handler of (this.handlers[event] || []).slice()) {
            try {
                handler(data);
            } catch (e) {
                console.error(`${String(event)} handler failed`, e);
            }
        }
    };
}

/**
 * Reconnects a lost websocket with exponential backoff and jitter, and tells the user once when the
 * connection was lost and when it was restored.
 */
export class Reconnector {
    private attempts = 0;
    private timer: ReturnType<typeof setTimeout> | null = null;
    private first_connection = true;
    private lost_alerted = false;

    /** `reconnect` opens a new socket, `alerts` are shown when the connection is lost and restored */
    constructor(private readonly reconnect: () => void, private readonly alerts: { lost: string, restored: string }) {
    }

    /** A connection opened: returns whether it's a reconnect (events may have been missed meanwhile) */
    opened(): boolean {
        // also a reconnect if the very first attempts failed and an alert was shown
        const reconnect = !this.first_connection || this.lost_alerted;
        this.first_connection = false;
        return reconnect;
    }

    /**
     * The server accepted the session. Only now is the connection proven usable: resetting the
     * backoff on mere socket open would let a server that accepts and immediately closes be retried
     * at the minimum delay forever.
     */
    established() {
        this.attempts = 0;
        if (this.lost_alerted) {
            this.lost_alerted = false;
            show_alert(this.alerts.restored, 'success');
        }
    }

    /** The connection was lost unasked: tells the user (once, not per retry) and reconnects later */
    lost() {
        if (!this.lost_alerted) {
            this.lost_alerted = true;
            show_alert(this.alerts.lost, 'warning');
        }
        if (this.timer !== null) return;
        // ~1s, 2s, 4s, ... capped at 30s, each randomized to 50-100%
        const delay = Math.min(RECONNECT_MAX_DELAY_MS, RECONNECT_BASE_DELAY_MS * 2 ** this.attempts);
        this.attempts++;
        this.timer = setTimeout(() => {
            this.timer = null;
            this.reconnect();
        }, delay * (0.5 + Math.random() * 0.5));
    }

    /** The connection is ended on purpose: no reconnect, the next connection counts as the first */
    stop() {
        this.first_connection = true;
        if (this.timer !== null) {
            clearTimeout(this.timer);
            this.timer = null;
        }
    }
}
