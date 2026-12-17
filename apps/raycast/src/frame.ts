/// Length-prefixed framing: a 4-byte big-endian length, then that many bytes of UTF-8 JSON.
/// Mirrors `apps/macos/FurrowlyKit/Sources/FurrowlyKit/Frame.swift`.

/** Largest response frame the core sends. */
export const MAX_FRAME_BYTES = 8 * 1024 * 1024;

export class FrameError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "FrameError";
  }
}

export function encodeFrame(payload: Buffer): Buffer {
  const header = Buffer.alloc(4);
  header.writeUInt32BE(payload.length, 0);
  return Buffer.concat([header, payload]);
}

/** Buffers bytes and returns each complete frame as soon as it arrives. */
export class FrameDecoder {
  private buffer: Buffer = Buffer.alloc(0);

  push(chunk: Buffer): Buffer[] {
    this.buffer =
      this.buffer.length === 0 ? chunk : Buffer.concat([this.buffer, chunk]);

    const frames: Buffer[] = [];
    while (this.buffer.length >= 4) {
      const length = this.buffer.readUInt32BE(0);
      if (length > MAX_FRAME_BYTES) {
        throw new FrameError(
          `frame of ${length} bytes exceeds ${MAX_FRAME_BYTES}`,
        );
      }
      if (this.buffer.length < 4 + length) break;
      frames.push(Buffer.from(this.buffer.subarray(4, 4 + length)));
      this.buffer = this.buffer.subarray(4 + length);
    }
    return frames;
  }
}
