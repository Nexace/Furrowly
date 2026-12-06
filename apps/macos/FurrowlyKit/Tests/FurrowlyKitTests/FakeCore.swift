import Foundation
@testable import FurrowlyKit

/// A `CoreAPI` for view-model tests: canned results per method, and a record of what was called.
final class FakeCore: CoreAPI, @unchecked Sendable {
    private let lock = NSLock()
    private var _responses: [String: Result<Data, CoreError>] = [:]
    private var _calls: [(method: String, params: Data)] = []
    private var _queued: [String: [(result: Result<Data, CoreError>, delay: Duration)]] = [:]
    private var _continuation: AsyncStream<ConnectionState>.Continuation?
    let state: AsyncStream<ConnectionState>

    /// JSON of each method's `result`, in the wire's snake_case, or the error to throw.
    var responses: [String: Result<Data, CoreError>] {
        get { lock.withLock { _responses } }
        set { lock.withLock { _responses = newValue } }
    }

    /// Answer the next call of `method` with `result` after `delay`. Queued answers are used in order,
    /// before `responses`.
    func enqueue(_ method: String, _ result: Result<Data, CoreError>, delay: Duration = .zero) {
        lock.withLock { _queued[method, default: []].append((result, delay)) }
    }

    var calls: [(method: String, params: Data)] { lock.withLock { _calls } }

    /// Yield on it to publish a state change.
    var stateContinuation: AsyncStream<ConnectionState>.Continuation? {
        get { lock.withLock { _continuation } }
        set { lock.withLock { _continuation = newValue } }
    }

    init(initial: ConnectionState = .connected(capabilities: [])) {
        let (stream, continuation) = AsyncStream.makeStream(of: ConnectionState.self)
        state = stream
        _continuation = continuation
        continuation.yield(initial)
    }

    func call<P: Encodable & Sendable, R: Decodable & Sendable>(_ method: String, _ params: P) async throws -> R {
        let encoded = try CoreCoding.encoder().encode(params)
        let (queued, fallback) = lock.withLock {
            _calls.append((method, encoded))
            let queued = _queued[method]?.isEmpty == false ? _queued[method]!.removeFirst() : nil
            return (queued, _responses[method])
        }
        if let queued, queued.delay > .zero { try await Task.sleep(for: queued.delay) }
        let canned = queued?.result ?? fallback
        switch canned {
        case .success(let data)?:
            do { return try CoreCoding.decoder().decode(R.self, from: data) }
            catch { throw CoreError.protocolError("unexpected result shape") }
        case .failure(let error)?:
            throw error
        case nil:
            throw CoreError.rpc(code: -32601, message: "Method not found")
        }
    }
}
