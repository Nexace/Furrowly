import Foundation

public enum FrameError: Error, Equatable, Sendable {
    /// The length header exceeds the limit.
    case tooLarge(Int)
}

/// Length-prefixed framing: a 4-byte big-endian length, then that many bytes of UTF-8 JSON.
public enum Frame {
    /// Largest request frame the core accepts.
    public static let maxRequest = 64 * 1024
    /// Largest response frame the core sends.
    public static let maxResponse = 8 * 1024 * 1024

    public static func encode(_ payload: Data) -> Data {
        var out = Data(capacity: payload.count + 4)
        withUnsafeBytes(of: UInt32(payload.count).bigEndian) { out.append(contentsOf: $0) }
        out.append(payload)
        return out
    }

    /// Remove and return the first complete frame's payload, or `nil` if more bytes are needed.
    /// The length is checked against `max` as soon as the header is in, before any payload arrives.
    public static func decode(_ buffer: inout Data, max: Int) throws -> Data? {
        guard buffer.count >= 4 else { return nil }
        let start = buffer.startIndex
        let length = (0..<4).reduce(0) { ($0 << 8) | Int(buffer[start + $1]) }
        if length > max { throw FrameError.tooLarge(length) }
        guard buffer.count >= 4 + length else { return nil }
        let payload = Data(buffer[(start + 4)..<(start + 4 + length)])
        buffer = Data(buffer[(start + 4 + length)...])
        return payload
    }
}
