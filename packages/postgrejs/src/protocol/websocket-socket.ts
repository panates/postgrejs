import { SafeEventEmitter } from '../safe-event-emitter.js';

/** The part of the WHATWG `WebSocket` this class uses. */
export interface WebSocketLike {
  binaryType: string;
  readonly readyState: number;
  onopen: ((ev: any) => void) | null;
  onmessage: ((ev: { data: unknown }) => void) | null;
  onerror: ((ev: any) => void) | null;
  onclose: ((ev: { code: number; reason: string }) => void) | null;
  send(data: Uint8Array): void;
  close(code?: number, reason?: string): void;
}

/** Builds the WebSocket; tests pass their own. */
export type WebSocketFactory = (
  url: string,
  protocols?: string[],
) => WebSocketLike;

/**
 * The error for a WebSocket that closed with a code other than a normal
 * close.
 *
 * @internal
 */
export class WebSocketClosedError extends Error {
  /**
   * @param url - The address the WebSocket was opened to.
   * @param closeCode - The close code the far end sent.
   * @param closeReason - The reason it sent with the code, maybe empty.
   */
  constructor(
    url: string,
    readonly closeCode: number,
    readonly closeReason: string,
  ) {
    super(
      `WebSocket to ${url} closed with code ${closeCode}` +
        (closeReason ? `: ${closeReason}` : ''),
    );
    this.name = 'WebSocketClosedError';
  }
}

/* The close code postgrejs-gateway reads as "end my session". */
const CLOSE_LOGOUT = 4001;

/* `readyState` 1 is OPEN in the WHATWG spec. Named here rather than read
   from `WebSocket.OPEN` so a factory may return any conforming object. */
const OPEN = 1;

const defaultFactory: WebSocketFactory = (url, protocols) => {
  const Ctor = (globalThis as any).WebSocket;
  if (!Ctor)
    throw new Error(
      'A ws:// or wss:// host needs a global WebSocket, which this runtime does not have.',
    );
  return (
    protocols ? new Ctor(url, protocols) : new Ctor(url)
  ) as WebSocketLike;
};

/**
 * A `net.Socket`-shaped view of a WebSocket that carries the PostgreSQL
 * protocol unchanged, one binary frame per write.
 *
 * It is what a connection uses when its host is a `ws://` or `wss://`
 * address: in a browser, which cannot open a TCP socket, and anywhere else
 * that reaches PostgreSQL through a WebSocket relay. The relay decides
 * which server the bytes go to, so `connect()` ignores the host and port
 * it is given.
 */
/* Same shape as WorkerdSocket for the same reason: PgSocket talks to a
   structural ClientSocket, and this is the whole of that contract a
   WebSocket can meet. setNoDelay and setKeepAlive answer nothing, since
   a WebSocket has neither; cork/uncork have no syscall to gather.

   A WebSocket cannot be paused, so pause() holds incoming frames back
   instead and resume() releases them in order. That is what PgSocket's
   backpressure needs: it pauses so a slow consumer does not get more
   rows than it asked for, and the rows must still arrive in sequence. */
export class WebSocketSocket extends SafeEventEmitter {
  private _ws?: WebSocketLike;
  private _destroyed = false;
  private _paused = false;
  private _held: Buffer[] = [];
  private _timer?: ReturnType<typeof setTimeout>;
  private _closeEmitted = false;
  /* A browser fires `error` and then `close` for one failure; this keeps
     PgSocket from hearing about it twice. */
  private _errored = false;
  private _closeCode = 1000;

  /**
   * @param url - The relay's address, `ws://` or `wss://`.
   * @param factory - Builds the WebSocket; the global constructor by default.
   * @param protocols - The subprotocols to ask for, none by default.
   */
  constructor(
    private readonly _url: string,
    private readonly _factory: WebSocketFactory = defaultFactory,
    private readonly _protocols?: string[],
  ) {
    super();
  }

  /** Whether `destroy()` has been called or the WebSocket has closed. */
  get destroyed(): boolean {
    return this._destroyed;
  }

  /** Whether writes are still accepted. */
  get writable(): boolean {
    return !this._destroyed && this._ws?.readyState === OPEN;
  }

  /**
   * Opens the WebSocket and emits `connect` once it is open.
   *
   * Callers pass the same arguments they would to `net.Socket.connect()`,
   * so every socket can be treated alike; they are ignored, since the URL
   * decides where the connection goes.
   */
  connect(): this {
    let ws: WebSocketLike;
    try {
      ws = this._ws = this._factory(this._url, this._protocols);
    } catch (e: any) {
      queueMicrotask(() => this._fail(e));
      return this;
    }
    ws.binaryType = 'arraybuffer';
    ws.onopen = () => {
      if (this._destroyed) return;
      this.emit('connect');
    };
    ws.onmessage = ev => this._receive(ev.data);
    ws.onerror = () => {
      // The event carries no detail in a browser, by design, so the URL
      // is the most this can say.
      this._fail(new Error(`WebSocket error on ${this._url}`));
    };
    ws.onclose = ev => {
      this._destroyed = true;
      if (
        ev.code !== 1000 &&
        ev.code !== 1005 &&
        !this._errored &&
        !this._closeEmitted
      ) {
        this._errored = true;
        this.emit(
          'error',
          new WebSocketClosedError(this._url, ev.code, ev.reason),
        );
      }
      this._emitClose();
    };
    return this;
  }

  /**
   * Sends bytes as one binary frame.
   *
   * @param data - The bytes to send.
   * @param cb - Called once the frame is handed to the WebSocket, or with
   * the error if it could not be.
   * @returns Whether the frame was handed over.
   */
  write(data: Uint8Array | string, cb?: (err?: Error | null) => void): boolean {
    if (!this.writable) {
      const err = new Error('WebSocket is not open');
      if (cb) queueMicrotask(() => cb(err));
      return false;
    }
    this._ws!.send(typeof data === 'string' ? Buffer.from(data) : data);
    if (cb) queueMicrotask(() => cb(null));
    return true;
  }

  /**
   * Sends a last frame, if given, then closes.
   *
   * @param data - Bytes to send before closing.
   * @param cb - Called once the frame was handed over.
   */
  /* The cancel request is sent this way: one frame and goodbye. */
  end(data?: Uint8Array | (() => void), cb?: () => void): this {
    if (typeof data === 'function') {
      cb = data;
      data = undefined;
    }
    if (data && this.writable) this._ws!.send(data);
    if (cb) queueMicrotask(cb);
    this._close();
    return this;
  }

  /** Closes the WebSocket without sending anything more. */
  destroy(err?: Error): this {
    if (err) this._fail(err);
    else this._close();
    return this;
  }

  /**
   * Closes the WebSocket with code 4001, which tells postgrejs-gateway to
   * end the session the connection belongs to.
   */
  logout(): this {
    this._closeCode = CLOSE_LOGOUT;
    this._close();
    return this;
  }

  /** Holds incoming frames back until `resume()`. */
  pause(): this {
    this._paused = true;
    return this;
  }

  /** Releases the frames held while paused, in order, then reads on. */
  resume(): this {
    this._paused = false;
    while (!this._paused && this._held.length)
      this.emit('data', this._held.shift());
    return this;
  }

  /**
   * Fires `cb` if nothing has happened for `ms` milliseconds; `0` clears
   * it. Used only for the connect timeout.
   */
  setTimeout(ms: number, cb?: () => void): this {
    if (this._timer) clearTimeout(this._timer);
    this._timer = undefined;
    if (ms > 0 && cb) this._timer = setTimeout(cb, ms);
    return this;
  }

  setNoDelay(): this {
    return this;
  }

  setKeepAlive(): this {
    return this;
  }

  cork(): void {
    /* nothing to gather */
  }

  uncork(): void {
    /* nothing to gather */
  }

  protected _receive(data: unknown): void {
    if (this._destroyed) return;
    if (typeof data === 'string') {
      this._fail(
        new Error(
          `WebSocket ${this._url} sent a text frame; the relay must send the PostgreSQL protocol as binary frames`,
        ),
      );
      return;
    }
    const chunk = Buffer.from(
      ArrayBuffer.isView(data)
        ? new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
        : new Uint8Array(data as ArrayBuffer),
    );
    if (this._paused) this._held.push(chunk);
    else this.emit('data', chunk);
  }

  protected _fail(err: Error): void {
    if (this._errored || this._closeEmitted) return;
    this._errored = true;
    this.emit('error', err);
    this._close();
  }

  protected _close(): void {
    if (this._timer) clearTimeout(this._timer);
    this._timer = undefined;
    if (this._destroyed) return;
    this._destroyed = true;
    const ws = this._ws;
    if (ws) {
      try {
        ws.close(this._closeCode);
      } catch {
        /* already closing */
      }
    }
    // A WebSocket that never opened, or a stand-in that does not call
    // onclose, would otherwise leave PgSocket waiting for 'close'.
    queueMicrotask(() => this._emitClose());
  }

  protected _emitClose(): void {
    if (this._closeEmitted) return;
    this._closeEmitted = true;
    if (this._timer) clearTimeout(this._timer);
    this._timer = undefined;
    this.emit('close', false);
  }
}
