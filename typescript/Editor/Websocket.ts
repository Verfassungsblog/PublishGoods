import {show_alert} from "../tools";
import {Emitter, Reconnector, socket_url} from "./Reconnect";

export enum WebsocketMessageType {
    CONNECT = 10,
    WELCOME = 11,
    GETDOC = 20,
    DOCUPDATE = 30,
    RECEIVEDDOCUPDATE = 31,
    SETCURSOR = 40,
    REMOVECURSOR = 41,
    DISCONNECT = 50,
    ERROR = 60,
}
export interface ConnectMessage {
    document_id: string;
}

export interface WelcomeMessage {
    client_id: string;
}

export interface SetCursorMessage {
    client_id: string;
    block_id: string;
    start: number;
    end: number | null;
}

export interface RemoveCursorMessage {
    client_id: string;
}

export interface DisconnectMessage {
    client_id: string;
}

export interface ErrorMessage {
    status: number;
    error: string;
}

export interface OpenMessage {
    /** True if this is a re-established connection (not the first one of this client). */
    reconnect: boolean;
}

export type WebsocketEventMap = {
    'open': OpenMessage;
    'welcome': WelcomeMessage;
    'docUpdate': Uint8Array;
    'receivedDocUpdate': null;
    'setCursor': SetCursorMessage;
    'removeCursor': RemoveCursorMessage;
    'error': ErrorMessage;
    'disconnect': DisconnectMessage;
};

export function WebsocketClient(projectId: string) {
    let ws: WebSocket | null = null;
    let clientId: string | null = null;
    let connection_end_requested: boolean = false;

    const events = new Emitter<WebsocketEventMap>();
    const url = socket_url(`/api/projects/${projectId}/websocket`);
    const reconnector = new Reconnector(() => {
        if (connection_end_requested) return;
        // Failures are handled by onclose scheduling the next attempt.
        connect().catch(() => {});
    }, {
        lost: 'Verbindung zum Server verloren. Versuche, die Verbindung wiederherzustellen...',
        restored: 'Verbindung zum Server wiederhergestellt!',
    });

    function connect(): Promise<void> {
        return new Promise((resolve, reject) => {
            const socket = new WebSocket(url);
            ws = socket;
            socket.binaryType = 'arraybuffer';
            let opened = false;
            let opened_time = 0;

            socket.onopen = () => {
                opened = true;
                opened_time = performance.now();
                console.log('WebSocket connected');
                const reconnect = reconnector.opened();
                resolve();
                // Every (re)connection is a fresh server-side session, so listeners must redo the handshake.
                events.emit('open', { reconnect });
            };

            socket.onerror = (error) => {
                console.error('WebSocket error:', error);
                // Only meaningful while the promise is still pending; rejecting a settled promise is a no-op.
                if (!opened) reject(error);
            };

            socket.onmessage = (event) => {
                handleMessage(event.data);
            };

            socket.onclose = (event) => {
                // Ignore close events of sockets that were already replaced (but don't strand their promise).
                if (ws !== socket) {
                    if (!opened) reject(new Error(`WebSocket replaced before opening (code ${event.code})`));
                    return;
                }
                ws = null;
                clientId = null;
                console.log(
                    `WebSocket closed: code=${event.code} reason=${JSON.stringify(event.reason)} ` +
                    `wasClean=${event.wasClean} openFor=${opened ? Math.round(performance.now() - opened_time) + 'ms' : 'never opened'}`
                );
                if (!opened) reject(new Error(`WebSocket closed before opening (code ${event.code})`));
                if(!connection_end_requested) { // Only try to reconnect if disconnect wasn't requested by the user
                    console.log('WebSocket closed. Trying to reconnect...');
                    reconnector.lost();
                }
            };
        });
    }

    function handleMessage(data: ArrayBuffer): void {
        const view = new Uint8Array(data);
        if (view.length === 0) return;

        const type = view[0] as WebsocketMessageType;
        const payload = view.slice(1);

        switch (type) {
            case WebsocketMessageType.WELCOME:
                const welcome: WelcomeMessage = JSON.parse(new TextDecoder().decode(payload));
                clientId = welcome.client_id;
                reconnector.established();
                events.emit('welcome', welcome);
                break;
            case WebsocketMessageType.DOCUPDATE:
                events.emit('docUpdate', payload);
                break;
            case WebsocketMessageType.RECEIVEDDOCUPDATE:
                events.emit('receivedDocUpdate', null);
                break;
            case WebsocketMessageType.SETCURSOR:
                const setCursor: SetCursorMessage = JSON.parse(new TextDecoder().decode(payload));
                events.emit('setCursor', setCursor);
                break;
            case WebsocketMessageType.REMOVECURSOR:
                const removeCursor: RemoveCursorMessage = JSON.parse(new TextDecoder().decode(payload));
                events.emit('removeCursor', removeCursor);
                break;
            case WebsocketMessageType.DISCONNECT:
                const disconnect: DisconnectMessage = JSON.parse(new TextDecoder().decode(payload));
                events.emit('disconnect', disconnect);
                break;
            case WebsocketMessageType.ERROR:
                const error: ErrorMessage = JSON.parse(new TextDecoder().decode(payload));
                events.emit('error', error);
                break;
            default:
                console.warn('Unknown WebSocket message type:', type);
        }
    }

    function sendConnect(documentId: string): void {
        connection_end_requested = false;
        const msg: ConnectMessage = { document_id: documentId };
        sendJson(WebsocketMessageType.CONNECT, msg);
    }

    function sendGetDoc(stateVector: Uint8Array): void {
        sendBinary(WebsocketMessageType.GETDOC, stateVector);
    }

    function sendDocUpdate(update: Uint8Array): void {
        sendBinary(WebsocketMessageType.DOCUPDATE, update);
    }

    function sendSetCursor(blockId: string, start: number, end: number | null): void {
        if (!clientId) return;
        const msg: SetCursorMessage = {
            client_id: clientId,
            block_id: blockId,
            start,
            end
        };
        sendJson(WebsocketMessageType.SETCURSOR, msg);
    }

    function sendRemoveCursor(): void {
        if (!clientId) return;
        const msg: RemoveCursorMessage = { client_id: clientId };
        sendJson(WebsocketMessageType.REMOVECURSOR, msg);
    }

    function sendDisconnect(): void {
        connection_end_requested = true;
        reconnector.stop();
        if (clientId && ws && ws.readyState === WebSocket.OPEN) {
            const msg: DisconnectMessage = { client_id: clientId };
            sendJson(WebsocketMessageType.DISCONNECT, msg);
        }
        ws?.close();
    }

    function sendJson(type: WebsocketMessageType, msg: any): void {
        const json = JSON.stringify(msg);
        const payload = new TextEncoder().encode(json);
        sendBinary(type, payload);
    }

    function sendBinary(type: WebsocketMessageType, payload: Uint8Array): void {
        if (!ws || ws.readyState !== WebSocket.OPEN) {
            console.error('WebSocket is not open');
            show_alert("Couldn't save changes: Connection to server lost!", "danger");
            return;
        }
        const data = new Uint8Array(1 + payload.length);
        data[0] = type;
        data.set(payload, 1);
        ws.send(data);
    }

    function getClientId(): string | null {
        return clientId;
    }

    return {
        connect,
        on: events.on,
        sendConnect,
        sendGetDoc,
        sendDocUpdate,
        sendSetCursor,
        sendRemoveCursor,
        sendDisconnect,
        getClientId
    };
}
