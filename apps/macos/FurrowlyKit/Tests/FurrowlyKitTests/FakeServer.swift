import Darwin
import Foundation
@testable import FurrowlyKit

/// A throwaway directory with a 0700 `s` subdirectory for a socket. The path stays short because
/// `sockaddr_un.sun_path` holds about 100 bytes.
func makeSocketDir() throws -> (root: String, socket: String) {
    let root = "/tmp/ft-" + String(UUID().uuidString.prefix(8).lowercased())
    try FileManager.default.createDirectory(
        atPath: root + "/s", withIntermediateDirectories: true,
        attributes: [.posixPermissions: 0o700]
    )
    return (root, root + "/s/core.sock")
}

/// True once a connection to the Unix socket at `path` succeeds (that is, it is listening, not merely bound).
func canConnect(to path: String) -> Bool {
    let fd = socket(AF_UNIX, SOCK_STREAM, 0)
    guard fd >= 0 else { return false }
    defer { close(fd) }
    var addr = sockaddr_un()
    addr.sun_family = sa_family_t(AF_UNIX)
    _ = withUnsafeMutableBytes(of: &addr.sun_path) { buf in
        path.withCString { strncpy(buf.baseAddress!.assumingMemoryBound(to: CChar.self), $0, buf.count - 1) }
    }
    return withUnsafePointer(to: &addr) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) == 0 }
    }
}

/// A server speaking the core's framing on a real Unix socket, for client tests without Rust.
final class FakeServer: @unchecked Sendable {
    let path: String
    private var listener: Int32 = -1
    private let lock = NSLock()
    private var running = true
    private var conns: [ServerConnection] = []
    private var accepted = 0
    private let handler: @Sendable (ServerConnection) -> Void

    var acceptedCount: Int { lock.withLock { accepted } }

    init(path: String, handler: @escaping @Sendable (ServerConnection) -> Void) throws {
        self.path = path
        self.handler = handler
        unlink(path)
        listener = socket(AF_UNIX, SOCK_STREAM, 0)
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        _ = withUnsafeMutableBytes(of: &addr.sun_path) { buf in
            path.withCString { strncpy(buf.baseAddress!.assumingMemoryBound(to: CChar.self), $0, buf.count - 1) }
        }
        let bound = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(listener, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
        }
        guard bound == 0, listen(listener, 16) == 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        chmod(path, 0o600)
        Thread.detachNewThread { [self] in acceptLoop() }
    }

    private func acceptLoop() {
        while lock.withLock({ running }) {
            var pfd = pollfd(fd: listener, events: Int16(POLLIN), revents: 0)
            guard poll(&pfd, 1, 50) > 0 else { continue }
            let fd = accept(listener, nil, nil)
            guard fd >= 0 else { continue }
            let conn = ServerConnection(fd: fd)
            lock.withLock {
                accepted += 1
                conns.append(conn)
            }
            let handler = handler
            Thread.detachNewThread { handler(conn) }
        }
        close(listener)
    }

    func stop() {
        let open: [ServerConnection] = lock.withLock {
            running = false
            return conns
        }
        open.forEach { $0.close() }
        unlink(path)
    }
}

/// One accepted connection: blocking frame I/O, meant to run on its own thread.
final class ServerConnection: @unchecked Sendable {
    private let fd: Int32
    private var buffer = Data()

    init(fd: Int32) { self.fd = fd }

    /// The next frame's payload, or nil on EOF, error or `timeout` seconds without a whole frame.
    func readFrame(timeout: TimeInterval = 10) -> Data? {
        let end = Date().addingTimeInterval(timeout)
        while true {
            if let payload = try? Frame.decode(&buffer, max: Int.max) { return payload }
            let left = Int32(max(0, end.timeIntervalSinceNow * 1000))
            var pfd = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
            guard poll(&pfd, 1, left) > 0 else { return nil }
            var chunk = [UInt8](repeating: 0, count: 65536)
            let n = read(fd, &chunk, chunk.count)
            if n <= 0 { return nil }
            buffer.append(contentsOf: chunk[0..<n])
        }
    }

    /// The next request as `(id, method, params)`.
    func readRequest(timeout: TimeInterval = 10) -> (id: UInt64, method: String, params: [String: Any])? {
        guard let data = readFrame(timeout: timeout),
              let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let id = (json["id"] as? NSNumber)?.uint64Value,
              let method = json["method"] as? String else { return nil }
        return (id, method, json["params"] as? [String: Any] ?? [:])
    }

    func write(_ payload: Data) {
        writeRaw(Frame.encode(payload))
    }

    func writeRaw(_ bytes: Data) {
        bytes.withUnsafeBytes { raw in
            var sent = 0
            while sent < raw.count {
                let n = Darwin.write(fd, raw.baseAddress! + sent, raw.count - sent)
                if n <= 0 { return }
                sent += n
            }
        }
    }

    func reply(id: UInt64, result: Any) {
        write(try! JSONSerialization.data(withJSONObject: ["jsonrpc": "2.0", "id": id, "result": result]))
    }

    func replyError(id: UInt64, code: Int, message: String, data: [String: Any]? = nil) {
        var error: [String: Any] = ["code": code, "message": message]
        if let data { error["data"] = data }
        write(try! JSONSerialization.data(withJSONObject: ["jsonrpc": "2.0", "id": id, "error": error]))
    }

    /// Read `hello` and accept it. Returns the request.
    @discardableResult
    func greet(capabilities: [String] = ["search"]) -> (id: UInt64, method: String, params: [String: Any])? {
        guard let hello = readRequest() else { return nil }
        reply(id: hello.id, result: ["version": 1, "server": "fake/0", "capabilities": capabilities])
        return hello
    }

    private let closeLock = NSLock()
    private var closed = false

    func close() {
        let first = closeLock.withLock { () -> Bool in
            defer { closed = true }
            return !closed
        }
        guard first else { return }
        shutdown(fd, SHUT_RDWR)
        Darwin.close(fd)
    }
}
