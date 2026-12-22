import Foundation

/// What the app needs from the core connection. `CoreClient` is the real one; tests use `FakeCore`.
public protocol CoreAPI: Sendable {
    func call<P: Encodable & Sendable, R: Decodable & Sendable>(_ method: String, _ params: P) async throws -> R
    /// Yields the current state first, then every change.
    var state: AsyncStream<ConnectionState> { get }
}

public enum ConnectionState: Sendable, Equatable {
    case connecting
    case connected(capabilities: [String])
    case unavailable
    case incompatible(supported: [UInt32])
}

public enum CoreError: Error, Equatable, Sendable {
    case unavailable
    case incompatible(supported: [UInt32])
    case rpc(code: Int, message: String)
    case timeout
    case protocolError(String)

    /// Longest core-supplied message `userMessage` shows.
    static let maxRPCMessage = 512

    public var userMessage: String {
        switch self {
        case .unavailable:
            return "Furrowly core isn't running."
        case .incompatible(let supported):
            let list = supported.isEmpty ? "another API version" : "v" + supported.map(String.init).joined(separator: ", ")
            return "This app needs Furrowly core API v1; the running core supports \(list)."
        case .rpc(let code, let message):
            return "Furrowly core reported an error (\(code)): \(Self.clean(message))"
        case .timeout:
            return "Furrowly core didn't answer in time."
        case .protocolError:
            return "Furrowly core sent an unexpected response."
        }
    }

    /// Bound a core-supplied message (it may echo untrusted text) to `maxRPCMessage` scalars and replace
    /// control, format (bidi overrides, zero-width) and line/paragraph separator characters with a space.
    public static func clean(_ message: String) -> String {
        var out = String.UnicodeScalarView()
        for scalar in message.unicodeScalars.prefix(maxRPCMessage) {
            switch scalar.properties.generalCategory {
            case .control, .format, .lineSeparator, .paragraphSeparator: out.append(" ")
            default: out.append(scalar)
            }
        }
        return String(out)
    }
}

/// The one JSON configuration for every request and response (snake_case on the wire).
public enum CoreCoding {
    public static func encoder() -> JSONEncoder {
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        return encoder
    }

    public static func decoder() -> JSONDecoder {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return decoder
    }
}
