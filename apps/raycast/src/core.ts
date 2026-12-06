import { createConnection, type Socket } from "node:net";
import { homedir } from "node:os";
import { join } from "node:path";

import { FrameDecoder, encodeFrame } from "./frame.ts";
import type { Origin } from "./labels.ts";

export interface SearchResult {
  url: string;
  title: string;
  snippet?: string;
  origin: Origin;
  fetched_at?: number;
}

export interface SearchResponse {
  results: SearchResult[];
  notices?: string[];
}

/** The core is not reachable at all. */
export class CoreUnavailableError extends Error {
  constructor() {
    super("Furrowly core isn't running.");
    this.name = "CoreUnavailableError";
  }
}

/** The core answered with a JSON-RPC error. */
export class RpcError extends Error {
  readonly code: number;
  readonly data: unknown;

  constructor(code: number, message: string, data?: unknown) {
    super(message);
    this.name = "RpcError";
    this.code = code;
    this.data = data;
  }
}

const VERSION = "0.4.0";
const CONNECT_TIMEOUT = 5_000;
const HELLO_TIMEOUT = 10_000;
const REQUEST_TIMEOUT = 30_000;

/** `FURROWLY_SOCKET`, else the macOS per-user core socket. */
export function coreSocketPath(): string {
  return (
    process.env.FURROWLY_SOCKET ||
    join(
      homedir(),
      "Library",
      "Application Support",
      "dev.furrowly.furrowly",
      "core.sock",
    )
  );
}

type Pending = {
  resolve: (value: unknown) => void;
  reject: (error: Error) => void;
  timer: ReturnType<typeof setTimeout>;
};

type Envelope = {
  id?: number;
  result?: unknown;
  error?: { code: number; message: string; data?: unknown };
};

class CoreConnection {
  private socket: Socket | null = null;
  private connecting: Promise<void> | null = null;
  private decoder = new FrameDecoder();
  private pending = new Map<number, Pending>();
  private nextId = 1;

  async call<T>(method: string, params: object): Promise<T> {
    await this.ready();
    return this.request<T>(method, params, REQUEST_TIMEOUT);
  }

  /** One connection and one `hello` per command session. */
  private ready(): Promise<void> {
    this.connecting ??= this.handshake().catch((error: unknown) => {
      this.fail();
      throw error;
    });
    return this.connecting;
  }

  private async handshake(): Promise<void> {
    this.decoder = new FrameDecoder();
    const socket = createConnection({ path: coreSocketPath() });
    this.socket = socket;
    socket.on("data", (chunk: Buffer) => this.onData(chunk));
    socket.on("error", () => this.fail(socket));
    socket.on("close", () => this.fail(socket));

    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => {
        socket.destroy();
        reject(new CoreUnavailableError());
      }, CONNECT_TIMEOUT);
      socket.once("connect", () => {
        clearTimeout(timer);
        resolve();
      });
      socket.once("error", () => {
        clearTimeout(timer);
        reject(new CoreUnavailableError());
      });
    });

    let hello: { version?: number };
    try {
      hello = await this.request(
        "hello",
        { client: `furrowly-raycast/${VERSION}`, versions: [1] },
        HELLO_TIMEOUT,
      );
    } catch (error) {
      if (error instanceof RpcError && error.code === -32001) {
        throw new Error(versionMismatch(error));
      }
      throw error;
    }
    if (hello?.version !== 1) {
      throw new Error(
        "Furrowly core answered with an unsupported API version.",
      );
    }
  }

  private request<T>(
    method: string,
    params: object,
    timeout: number,
  ): Promise<T> {
    const socket = this.socket;
    if (!socket || socket.destroyed) {
      return Promise.reject(new CoreUnavailableError());
    }

    const id = this.nextId++;
    const frame = encodeFrame(
      Buffer.from(JSON.stringify({ jsonrpc: "2.0", id, method, params })),
    );

    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error("Furrowly core did not respond."));
        this.fail();
      }, timeout);

      this.pending.set(id, {
        resolve: resolve as (value: unknown) => void,
        reject,
        timer,
      });
      socket.write(frame, (error) => {
        if (!error) return;
        clearTimeout(timer);
        this.pending.delete(id);
        reject(new CoreUnavailableError());
      });
    });
  }

  private onData(chunk: Buffer): void {
    let payloads: Buffer[];
    try {
      payloads = this.decoder.push(chunk);
    } catch {
      this.fail();
      return;
    }

    for (const payload of payloads) {
      let message: Envelope;
      try {
        message = JSON.parse(payload.toString("utf8")) as Envelope;
      } catch {
        this.fail();
        return;
      }

      if (message.id === undefined) continue;
      const pending = this.pending.get(message.id);
      if (!pending) continue;
      this.pending.delete(message.id);
      clearTimeout(pending.timer);

      if (message.error) {
        pending.reject(
          new RpcError(
            message.error.code,
            message.error.message,
            message.error.data,
          ),
        );
      } else {
        pending.resolve(message.result);
      }
    }
  }

  /** Drop one connection and fail everything still waiting on it. */
  private fail(socket: Socket | null = this.socket): void {
    if (socket && socket !== this.socket) {
      // A handler from an older socket; it must not touch the current one.
      socket.destroy();
      return;
    }
    if (this.socket) {
      this.socket.destroy();
      this.socket = null;
    }
    this.connecting = null;
    for (const pending of this.pending.values()) {
      clearTimeout(pending.timer);
      pending.reject(new CoreUnavailableError());
    }
    this.pending.clear();
  }
}

function versionMismatch(error: RpcError): string {
  const supported = (error.data as { supported?: unknown } | null)?.supported;
  const versions = Array.isArray(supported)
    ? supported.join(", ")
    : "an unknown version";
  return `This app needs Furrowly core API v1; the running core supports v${versions}.`;
}

let connection: CoreConnection | undefined;

/** One shared connection for the lifetime of the command. */
export function call<T>(method: string, params: object = {}): Promise<T> {
  connection ??= new CoreConnection();
  return connection.call<T>(method, params);
}
