import Darwin
import Foundation
import Network
import os

/// A self-healing client for the Furrowly core's local API (length-prefixed JSON-RPC over a Unix socket).
///
/// - One connection, opened at `init` and reopened after any loss; `hello` is repeated each time.
/// - While there is no connection, calls fail with `.unavailable` at once (nothing is queued). The one
///   exception is the first attempt after `init` (state `.connecting`), which calls wait for.
/// - Up to 8 requests are in flight (the core's limit); more wait here. A call that times out keeps its
///   slot until the core answers or the connection closes, because the core still counts it as running.
/// - Reconnecting: `starter` runs once per outage, then an attempt every 0.5 s for 3 s, then back-off
///   0.5, 1, 2, 4, 5, 5 ... s. Back-off attempts do not publish `.connecting`; the state stays as it was.
/// - Results of page-content calls are untrusted data from the open web: show them as text only.
public actor CoreClient: CoreAPI {
    static let maxInFlight = 8
    static let apiVersions: [UInt32] = [1]
    /// Fixed handshake limits, independent of the per-call timeout (the core drops a silent peer after 5 s).
    static let connectTimeout: Duration = .seconds(5)
    static let helloTimeout: Duration = .seconds(10)
    /// `sockaddr_un.sun_path` holds 104 bytes on macOS, including the terminator.
    static let maxSocketPathBytes = 103
    private static let log = Logger(subsystem: "dev.furrowly", category: "core-client")

    private let socketPath: String
    private let clientName: String
    private let starter: (@Sendable () async -> Void)?
    private let callTimeout: Duration
    private let stuckLimit: Duration
    private let hub = StateHub(.connecting)
    private let queue = DispatchQueue(label: "dev.furrowly.coreclient")

    private var session: Session?
    private var handshaking: Session?
    private var nextSessionID = 0
    private var nextToken: UInt64 = 0
    private var attemptTask: Task<Outcome, Never>?
    private var loopRunning = false
    private var loopTask: Task<Void, Never>?
    private var windowEnd = ContinuousClock.now
    private var backoff = 0.5
    private var stopped = false

    /// `clientName` is sent as-is in `hello`; see `defaultClientName`.
    public init(
        socketPath: String = CorePaths.socketPath(),
        clientName: String,
        starter: (@Sendable () async -> Void)? = nil
    ) {
        self.init(socketPath: socketPath, clientName: clientName, starter: starter, callTimeout: .seconds(30), stuckLimit: .seconds(60))
    }

    init(
        socketPath: String,
        clientName: String,
        starter: (@Sendable () async -> Void)? = nil,
        callTimeout: Duration,
        stuckLimit: Duration = .seconds(60)
    ) {
        self.socketPath = socketPath
        self.clientName = clientName
        self.starter = starter
        self.callTimeout = callTimeout
        self.stuckLimit = stuckLimit
        Task { await self.start() }
    }

    /// Begin the first connection attempt (a call made before this runs starts it too).
    private func start() {
        if hub.value == .connecting { startLoop(tryNow: true) }
    }

    /// `furrowly-macos/<CFBundleShortVersionString>`, or `furrowly-macos/dev` outside an app bundle.
    public static var defaultClientName: String {
        let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String
        return "furrowly-macos/\(version ?? "dev")"
    }

    public nonisolated var state: AsyncStream<ConnectionState> { hub.stream() }

    /// Stop reconnecting and close the connection. The client cannot be used afterwards.
    public func stop() {
        stopped = true
        loopTask?.cancel()
        for s in [session, handshaking].compactMap({ $0 }) { end(s, .unavailable, outage: false) }
        hub.finish()
    }

    // MARK: - Calls

    public func call<P: Encodable & Sendable, R: Decodable & Sendable>(_ method: String, _ params: P) async throws -> R {
        let deadline = ContinuousClock.now + callTimeout
        var retried = false
        while true {
            let s = try await liveSession(deadline: deadline)
            // The connection died without us hearing yet, and nothing was written: replace it once.
            if s.connection.state != .ready {
                guard !retried else { throw CoreError.unavailable }
                retried = true
                end(s, .unavailable, outage: false)
                if await attempt() != .connected { startLoop(tryNow: false) }
                continue
            }
            let data = try await roundTrip(s, deadline: deadline) { id in
                try CoreCoding.encoder().encode(RequestEnvelope(id: id, method: method, params: params))
            }
            let envelope: Envelope<R>
            do { envelope = try CoreCoding.decoder().decode(Envelope<R>.self, from: data) }
            catch { throw CoreError.protocolError("malformed response") }
            if let e = envelope.error {
                throw CoreError.rpc(code: Int(e.code), message: CoreError.clean(e.message))
            }
            if let result = envelope.result { return result }
            // `result` may be null or absent for methods that return nothing.
            if let empty = Empty() as? R { return empty }
            throw CoreError.protocolError("missing result")
        }
    }

    /// The published connection. Waits only for an attempt that callers are allowed to wait for.
    private func liveSession(deadline: ContinuousClock.Instant) async throws -> Session {
        while true {
            if let s = session { return s }
            switch hub.value {
            case .unavailable: throw CoreError.unavailable
            case .incompatible(let supported): throw CoreError.incompatible(supported: supported)
            case .connecting, .connected:
                if hub.value == .connecting { start() }
                guard let task = attemptTask else { throw CoreError.unavailable }
                try await wait(for: task, until: deadline)
            }
        }
    }

    /// Wait for an attempt, but no longer than the call's own deadline.
    private func wait(for task: Task<Outcome, Never>, until deadline: ContinuousClock.Instant) async throws {
        let gate = OnceGate()
        let watcher = Task { _ = await task.value; gate.finish(true) }
        let timer = Task {
            if await self.sleep(until: deadline) { gate.finish(false) }
        }
        let finished = await gate.wait()
        watcher.cancel()
        timer.cancel()
        if !finished { throw CoreError.timeout }
    }

    // MARK: - Request bookkeeping

    private struct Pending {
        var cont: CheckedContinuation<Data, Error>?
        let timer: Task<Void, Never>
    }

    private struct SlotWaiter {
        let token: UInt64
        let cont: CheckedContinuation<Void, Error>
        let timer: Task<Void, Never>
    }

    private final class Session {
        let id: Int
        let connection: NWConnection
        var buffer = Data()
        var pending: [UInt64: Pending] = [:]
        var waiters: [SlotWaiter] = []
        var inUse = 0
        var nextRequestID: UInt64 = 1 // 0 is the core's own id for errors it cannot tie to a request
        var closed = false
        var silenced = false
        var stuckWatchdog: Task<Void, Never>?
        init(id: Int, connection: NWConnection) {
            self.id = id
            self.connection = connection
        }
    }

    private func lookup(_ id: Int) -> Session? {
        if let s = session, s.id == id { return s }
        if let s = handshaking, s.id == id { return s }
        return nil
    }

    private func roundTrip(
        _ s: Session,
        deadline: ContinuousClock.Instant,
        build: (UInt64) throws -> Data
    ) async throws -> Data {
        // shortcut: cancellation waits for response or timeout; add cancellation-aware slot bookkeeping when safe.
        try await acquireSlot(s, deadline: deadline)
        if s.closed {
            releaseSlot(s)
            throw CoreError.unavailable
        }
        let id = s.nextRequestID
        s.nextRequestID += 1
        let frame: Data
        do {
            let payload = try build(id)
            guard payload.count <= Frame.maxRequest else { throw CoreError.protocolError("request too large") }
            frame = Frame.encode(payload)
        } catch {
            releaseSlot(s)
            throw error as? CoreError ?? CoreError.protocolError("request cannot be encoded")
        }
        let sid = s.id
        return try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Data, Error>) in
            let timer = Task {
                guard await self.sleep(until: deadline) else { return }
                self.timeoutFired(sid, id)
            }
            s.pending[id] = Pending(cont: cont, timer: timer)
            s.connection.send(content: frame, completion: .contentProcessed { [weak self] error in
                guard error != nil else { return }
                Task { await self?.sendFailed(sid) }
            })
        }
    }

    private func sleep(until deadline: ContinuousClock.Instant) async -> Bool {
        do { try await Task.sleep(until: deadline, clock: .continuous) } catch { return false }
        return true
    }

    private func timeoutFired(_ sid: Int, _ id: UInt64) {
        guard let s = lookup(sid), var p = s.pending[id], let cont = p.cont else { return }
        p.cont = nil
        s.pending[id] = p // the entry, and so the slot, stays until the core answers
        cont.resume(throwing: CoreError.timeout)
        updateStuckWatchdog(s)
    }

    /// Every slot taken by a call that gave up: the core may never answer them, so after `stuckLimit`
    /// the connection is dropped and replaced (which frees the slots).
    private func isStuck(_ s: Session) -> Bool {
        s.pending.count >= Self.maxInFlight && s.pending.values.allSatisfy { $0.cont == nil }
    }

    private func updateStuckWatchdog(_ s: Session) {
        if isStuck(s) {
            guard s.stuckWatchdog == nil else { return }
            let sid = s.id
            s.stuckWatchdog = Task {
                do { try await Task.sleep(for: self.stuckLimit) } catch { return }
                self.stuckFired(sid)
            }
        } else {
            s.stuckWatchdog?.cancel()
            s.stuckWatchdog = nil
        }
    }

    private func stuckFired(_ sid: Int) {
        guard let s = lookup(sid), isStuck(s) else { return }
        Self.log.debug("all request slots held by timed-out calls; reconnecting")
        end(s, .unavailable, outage: true)
    }

    private func sendFailed(_ sid: Int) {
        if let s = lookup(sid) { end(s, .unavailable, outage: true) }
    }

    private func acquireSlot(_ s: Session, deadline: ContinuousClock.Instant) async throws {
        if s.closed { throw CoreError.unavailable }
        if s.inUse < Self.maxInFlight && s.waiters.isEmpty {
            s.inUse += 1
            return
        }
        let token = nextToken
        nextToken += 1
        let sid = s.id
        try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, Error>) in
            let timer = Task {
                guard await self.sleep(until: deadline) else { return }
                self.slotWaitTimedOut(sid, token)
            }
            s.waiters.append(SlotWaiter(token: token, cont: cont, timer: timer))
        }
    }

    private func slotWaitTimedOut(_ sid: Int, _ token: UInt64) {
        guard let s = lookup(sid), let i = s.waiters.firstIndex(where: { $0.token == token }) else { return }
        s.waiters.remove(at: i).cont.resume(throwing: CoreError.timeout)
    }

    /// Hand the slot to the next waiter, or free it.
    private func releaseSlot(_ s: Session) {
        if s.waiters.isEmpty {
            s.inUse -= 1
        } else {
            let w = s.waiters.removeFirst()
            w.timer.cancel()
            w.cont.resume()
        }
    }

    // MARK: - Receiving

    private func receiveNext(_ s: Session) {
        let sid = s.id
        s.connection.receive(minimumIncompleteLength: 1, maximumLength: 256 * 1024) { [weak self] data, _, isComplete, error in
            Task { await self?.received(sid, data, isComplete: isComplete, failed: error != nil) }
        }
    }

    private func received(_ sid: Int, _ data: Data?, isComplete: Bool, failed: Bool) {
        guard let s = lookup(sid), !s.closed, !s.silenced else { return }
        if let data { s.buffer.append(data) }
        do {
            while let frame = try Frame.decode(&s.buffer, max: Frame.maxResponse) {
                guard let id = (try? CoreCoding.decoder().decode(IDOnly.self, from: frame))?.id else {
                    end(s, .protocolError("malformed response"), outage: true)
                    return
                }
                // An answer nobody waits for (an id we never sent) is dropped.
                guard let p = s.pending.removeValue(forKey: id) else { continue }
                p.timer.cancel()
                releaseSlot(s)
                p.cont?.resume(returning: frame)
                updateStuckWatchdog(s)
            }
        } catch {
            end(s, .protocolError("response frame too large"), outage: true)
            return
        }
        if failed || isComplete {
            end(s, .unavailable, outage: true)
        } else {
            receiveNext(s)
        }
    }

    private func connectionStateEnded(_ sid: Int) {
        guard let s = lookup(sid), !s.silenced else { return }
        end(s, .unavailable, outage: true)
    }

    /// Close a connection; every call on it fails with `reason`. For the published connection,
    /// `outage` also publishes `.unavailable` and starts reconnecting.
    private func end(_ s: Session, _ reason: CoreError, outage: Bool) {
        guard !s.closed else { return }
        s.closed = true
        s.connection.stateUpdateHandler = nil
        s.connection.cancel()
        s.stuckWatchdog?.cancel()
        let pending = s.pending
        s.pending = [:]
        s.inUse = 0
        let waiters = s.waiters
        s.waiters = []
        for p in pending.values {
            p.timer.cancel()
            p.cont?.resume(throwing: reason)
        }
        for w in waiters {
            w.timer.cancel()
            w.cont.resume(throwing: reason)
        }
        if handshaking === s { handshaking = nil }
        if session === s {
            session = nil
            if outage {
                hub.set(.unavailable)
                startLoop(tryNow: false)
            }
        }
    }

    // MARK: - Connecting

    private enum Outcome: Equatable {
        case connected
        case unavailable
        case incompatible([UInt32])
    }

    /// One connect-and-hello attempt, shared by everyone who asks while it runs.
    private func attempt() async -> Outcome {
        await startAttempt().value
    }

    @discardableResult
    private func startAttempt() -> Task<Outcome, Never> {
        if let task = attemptTask { return task }
        let task = Task {
            let outcome = await self.connectOnce()
            self.attemptTask = nil
            return outcome
        }
        attemptTask = task
        return task
    }

    private func startLoop(tryNow: Bool) {
        guard !loopRunning, !stopped else { return }
        loopRunning = true
        if tryNow { startAttempt() } // so calls made right after `init` can wait for it
        // The loop holds the client weakly between ticks, so dropping the last reference ends it.
        loopTask = Task { [weak self] in
            var delay = await self?.loopTick(first: true, tryNow: tryNow)
            while let wait = delay {
                try? await Task.sleep(for: wait)
                delay = await self?.loopTick(first: false, tryNow: false)
            }
        }
    }

    /// One step of the reconnect schedule. Returns how long to sleep before the next step, or nil
    /// when the loop is over (connected, or stopped).
    private func loopTick(first: Bool, tryNow: Bool) async -> Duration? {
        func over() -> Duration? {
            loopRunning = false
            return nil
        }
        if stopped || session != nil { return over() }
        if first {
            backoff = 0.5
            let outcome: Outcome = tryNow ? await attempt() : .unavailable
            if session != nil || stopped { return over() }
            guard outcome == .unavailable else { return nextBackoff() } // core is up: skip starter and window
            if let starter { await starter() }
            windowEnd = ContinuousClock.now + .seconds(3)
            return .milliseconds(500)
        }
        _ = await attempt()
        if session != nil || stopped { return over() }
        return ContinuousClock.now < windowEnd ? .milliseconds(500) : nextBackoff()
    }

    private func nextBackoff() -> Duration {
        defer { backoff = min(backoff * 2, 5) }
        return .seconds(backoff)
    }

    private func connectOnce() async -> Outcome {
        guard !stopped, Self.fitsSunPath(socketPath) else {
            Self.log.debug("socket path is too long for sockaddr_un: \(self.socketPath.utf8.count) bytes")
            return failed()
        }
        guard Self.peerPathIsOurs(socketPath) else { return failed() }
        nextSessionID += 1
        let s = Session(id: nextSessionID, connection: NWConnection(to: .unix(path: socketPath), using: .tcp))
        handshaking = s
        guard await open(s) else {
            end(s, .unavailable, outage: false)
            return failed()
        }
        receiveNext(s)
        let hello = HelloParams(client: clientName, versions: Self.apiVersions)
        let deadline = ContinuousClock.now + Self.helloTimeout
        do {
            let data = try await roundTrip(s, deadline: deadline) { id in
                try CoreCoding.encoder().encode(RequestEnvelope(id: id, method: "hello", params: hello))
            }
            let envelope = try CoreCoding.decoder().decode(Envelope<HelloResult>.self, from: data)
            if let e = envelope.error {
                end(s, .unavailable, outage: false)
                guard e.code == -32001 else { return failed() }
                var supported: [UInt32] = []
                if case .object(let object)? = e.data, case .array(let items)? = object["supported"] {
                    supported = items.compactMap { item in
                        if case .number(let n) = item, n >= 0, n <= Double(UInt32.max) { return UInt32(n) }
                        return nil
                    }
                }
                hub.set(.incompatible(supported: supported))
                return .incompatible(supported)
            }
            guard let result = envelope.result, !s.closed, !stopped else {
                end(s, .unavailable, outage: false)
                return failed()
            }
            guard Self.apiVersions.contains(result.version) else {
                // The core picked a version we did not offer.
                end(s, .unavailable, outage: false)
                hub.set(.incompatible(supported: [result.version]))
                return .incompatible([result.version])
            }
            handshaking = nil
            session = s
            hub.set(.connected(capabilities: result.capabilities))
            return .connected
        } catch {
            end(s, .unavailable, outage: false)
            return failed()
        }
    }

    private func failed() -> Outcome {
        hub.set(.unavailable)
        return .unavailable
    }

    private func open(_ s: Session) async -> Bool {
        let gate = OnceGate()
        let sid = s.id
        s.connection.stateUpdateHandler = { [weak self] state in
            switch state {
            case .ready:
                gate.finish(true)
            case .failed, .cancelled, .waiting:
                gate.finish(false)
                Task { await self?.connectionStateEnded(sid) }
            default:
                break
            }
        }
        s.connection.start(queue: queue)
        let timer = Task {
            try? await Task.sleep(for: Self.connectTimeout)
            gate.finish(false)
        }
        let ok = await gate.wait()
        timer.cancel()
        return ok
    }

    static func fitsSunPath(_ path: String) -> Bool {
        path.utf8.count <= maxSocketPathBytes
    }

    /// Nothing is sent to a socket whose directory or file is not ours: a squatted socket would see the
    /// request. (The core makes the reciprocal check on its peer.)
    private static func peerPathIsOurs(_ path: String) -> Bool {
        let parent = (path as NSString).deletingLastPathComponent
        var st = stat()
        guard lstat(parent.isEmpty ? "." : parent, &st) == 0, st.st_mode & S_IFMT == S_IFDIR, st.st_uid == geteuid() else {
            return false
        }
        return lstat(path, &st) == 0 && st.st_mode & S_IFMT == S_IFSOCK && st.st_uid == geteuid()
    }

    // MARK: - Test hook

    /// Close the socket without telling the client, as if the core died unnoticed.
    func silentlyKillConnectionForTesting() async {
        guard let s = session else { return }
        s.silenced = true
        s.connection.cancel()
        // NWConnection reports the new state asynchronously; wait until a call would see it.
        while s.connection.state != .cancelled { try? await Task.sleep(for: .milliseconds(5)) }
    }
}

// MARK: - Wire envelopes

private struct RequestEnvelope<P: Encodable>: Encodable {
    let jsonrpc = "2.0"
    let id: UInt64
    let method: String
    let params: P
}

private struct Envelope<R: Decodable>: Decodable {
    let id: UInt64
    let result: R?
    let error: RPCErrorDTO?
}

private struct IDOnly: Decodable {
    let id: UInt64
}

// MARK: - Small concurrency helpers

/// The latest state plus every subscriber, behind a lock so `state` can be read from anywhere.
private final class StateHub: @unchecked Sendable {
    private let lock = NSLock()
    private var current: ConnectionState
    private var subscribers: [Int: AsyncStream<ConnectionState>.Continuation] = [:]
    private var nextID = 0
    private var finished = false

    init(_ initial: ConnectionState) { current = initial }

    var value: ConnectionState { lock.withLock { current } }

    func set(_ new: ConnectionState) {
        // Yielding under the lock is safe: `yield` never calls `onTermination` (the buffer is unbounded)
        // and keeps states in order across threads.
        lock.withLock {
            guard new != current, !finished else { return }
            current = new
            for c in subscribers.values { c.yield(new) }
        }
    }

    func stream() -> AsyncStream<ConnectionState> {
        let (stream, continuation) = AsyncStream.makeStream(of: ConnectionState.self)
        lock.withLock {
            continuation.yield(current)
            if finished {
                continuation.finish()
                return
            }
            let id = nextID
            nextID += 1
            subscribers[id] = continuation
            continuation.onTermination = { [weak self] _ in
                self?.lock.withLock { _ = self?.subscribers.removeValue(forKey: id) }
            }
        }
        return stream
    }

    func finish() {
        // Finishing runs `onTermination`, which takes the lock, so finish outside it.
        let all: [AsyncStream<ConnectionState>.Continuation] = lock.withLock {
            finished = true
            defer { subscribers = [:] }
            return Array(subscribers.values)
        }
        all.forEach { $0.finish() }
    }
}

/// A one-shot Bool that any thread may set and one task may await.
private final class OnceGate: @unchecked Sendable {
    private let lock = NSLock()
    private var result: Bool?
    private var waiter: CheckedContinuation<Bool, Never>?

    func finish(_ value: Bool) {
        let waiting: CheckedContinuation<Bool, Never>? = lock.withLock {
            guard result == nil else { return nil }
            result = value
            defer { waiter = nil }
            return waiter
        }
        waiting?.resume(returning: value)
    }

    func wait() async -> Bool {
        await withCheckedContinuation { cont in
            let ready: Bool? = lock.withLock {
                if result == nil { waiter = cont }
                return result
            }
            if let ready { cont.resume(returning: ready) }
        }
    }
}
