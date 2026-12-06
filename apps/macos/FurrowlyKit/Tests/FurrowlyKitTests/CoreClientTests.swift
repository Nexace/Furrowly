import Darwin
import XCTest
@testable import FurrowlyKit

/// `CoreClient` against a scripted server on a real Unix socket (no Rust core needed).
final class CoreClientTests: XCTestCase {
    private struct Echo: Codable, Sendable { var text: String }
    private struct Note: Codable, Sendable { var noteText: String }

    private func serve(
        _ path: String,
        _ handler: @escaping @Sendable (ServerConnection) -> Void
    ) throws -> FakeServer {
        let server = try FakeServer(path: path, handler: handler)
        addTeardownBlock { server.stop() }
        return server
    }

    private func client(
        _ path: String,
        timeout: Duration = .seconds(30),
        starter: (@Sendable () async -> Void)? = nil
    ) -> CoreClient {
        let client = CoreClient(socketPath: path, clientName: "furrowly-test/1", starter: starter, callTimeout: timeout)
        addTeardownBlock { await client.stop() }
        return client
    }

    /// Records every state a client publishes.
    private final class Recorder: @unchecked Sendable {
        private let lock = NSLock()
        private var seen: [ConnectionState] = []
        var states: [ConnectionState] { lock.withLock { seen } }

        init(_ api: some CoreAPI) {
            let stream = api.state
            Task { [self] in
                for await state in stream { lock.withLock { seen.append(state) } }
            }
        }

        func wait(for state: ConnectionState, seconds: TimeInterval = 8) async -> Bool {
            let end = Date().addingTimeInterval(seconds)
            while Date() < end {
                if states.contains(state) { return true }
                try? await Task.sleep(for: .milliseconds(20))
            }
            return false
        }
    }

    private static func loopback(_ conn: ServerConnection) {
        conn.greet(capabilities: ["search", "index.status"])
        while let req = conn.readRequest() {
            conn.reply(id: req.id, result: ["text": req.params["text"] ?? ""])
        }
    }

    func testHelloThenCallRoundTrip() async throws {
        let (_, path) = try tempSocketDir()
        let hello = LockedBox<(id: UInt64, params: [String: Any])?>(nil)
        _ = try serve(path) { conn in
            if let req = conn.greet(capabilities: ["search"]) { hello.value = (req.id, req.params) }
            while let req = conn.readRequest() {
                conn.reply(id: req.id, result: ["text": req.params["text"] ?? ""])
            }
        }
        let c = client(path)
        let rec = Recorder(c)
        let echoed: Echo = try await c.call("echo", Echo(text: "hi"))
        XCTAssertEqual(echoed.text, "hi")
        XCTAssertEqual(hello.value?.id, 1, "ids start at 1")
        XCTAssertEqual(hello.value?.params["client"] as? String, "furrowly-test/1")
        XCTAssertEqual(hello.value?.params["versions"] as? [Int], [1])
        let sawConnected = await rec.wait(for: .connected(capabilities: ["search"]))
        XCTAssertTrue(sawConnected)
        XCTAssertEqual(rec.states.first, .connecting)
    }

    func testSnakeCaseOnTheWire() async throws {
        let (_, path) = try tempSocketDir()
        let got = LockedBox<[String: Any]>([:])
        _ = try serve(path) { conn in
            conn.greet()
            while let req = conn.readRequest() {
                got.value = req.params
                conn.reply(id: req.id, result: ["note_text": "back"])
            }
        }
        let c = client(path)
        let note: Note = try await c.call("n", Note(noteText: "x"))
        XCTAssertEqual(got.value["note_text"] as? String, "x")
        XCTAssertEqual(note.noteText, "back")
    }

    func testIncompatibleHelloBecomesIncompatibleState() async throws {
        let (_, path) = try tempSocketDir()
        _ = try serve(path) { conn in
            guard let hello = conn.readRequest() else { return }
            conn.replyError(id: hello.id, code: -32001, message: "Unsupported API version", data: ["supported": [2]])
            conn.close()
        }
        let c = client(path)
        let rec = Recorder(c)
        let sawIncompatible = await rec.wait(for: .incompatible(supported: [2]))
        XCTAssertTrue(sawIncompatible)
        do {
            let _: Empty = try await c.call("search", Empty())
            XCTFail("expected an error")
        } catch let error as CoreError {
            XCTAssertEqual(error, .incompatible(supported: [2]))
            XCTAssertEqual(error.userMessage, "This app needs Furrowly core API v1; the running core supports v2.")
        }
    }

    func testOutOfOrderResponsesMatchedById() async throws {
        let (_, path) = try tempSocketDir()
        _ = try serve(path) { conn in
            conn.greet()
            var batch: [(id: UInt64, text: Any)] = []
            while batch.count < 3, let req = conn.readRequest() { batch.append((req.id, req.params["text"] ?? "")) }
            for item in batch.reversed() { conn.reply(id: item.id, result: ["text": item.text]) }
            while conn.readRequest(timeout: 5) != nil {}
        }
        let c = client(path)
        let results = try await withThrowingTaskGroup(of: (String, String).self) { group in
            for name in ["a", "b", "c"] {
                group.addTask { (name, (try await c.call("echo", Echo(text: name)) as Echo).text) }
            }
            return try await group.reduce(into: [:]) { $0[$1.0] = $1.1 }
        }
        XCTAssertEqual(results, ["a": "a", "b": "b", "c": "c"])
    }

    func testResponseOverEightMiBIsProtocolErrorAndConnectionDrops() async throws {
        let (_, path) = try tempSocketDir()
        let sawClose = LockedBox(false)
        _ = try serve(path) { conn in
            conn.greet()
            guard conn.readRequest() != nil else { return }
            // Only the header is needed: the client must refuse before reading a payload.
            conn.writeRaw(Data([0x00, 0x90, 0x00, 0x00]) + Data(count: 1024))
            // A dropped connection reads EOF (nil) rather than timing out.
            if conn.readFrame(timeout: 5) == nil { sawClose.value = true }
        }
        let c = client(path)
        do {
            let _: Empty = try await c.call("big", Empty())
            XCTFail("expected an error")
        } catch let error as CoreError {
            XCTAssertEqual(error, .protocolError("response frame too large"))
        }
        let end = Date().addingTimeInterval(5)
        while !sawClose.value, Date() < end { try await Task.sleep(for: .milliseconds(20)) }
        XCTAssertTrue(sawClose.value, "the client closed the connection")
    }

    func testCallTimesOutAndLateAnswerIsDropped() async throws {
        let (_, path) = try tempSocketDir()
        _ = try serve(path) { conn in
            conn.greet()
            guard let slow = conn.readRequest() else { return }
            guard let fast = conn.readRequest() else { return }
            conn.reply(id: fast.id, result: ["text": "fast"])
            Thread.sleep(forTimeInterval: 0.6)
            conn.reply(id: slow.id, result: ["text": "late"]) // nobody waits any more
            while let req = conn.readRequest() { conn.reply(id: req.id, result: ["text": "again"]) }
        }
        let c = client(path, timeout: .milliseconds(300))
        let started = Date()
        do {
            let _: Echo = try await c.call("slow", Echo(text: "x"))
            XCTFail("expected a timeout")
        } catch let error as CoreError {
            XCTAssertEqual(error, .timeout)
            XCTAssertLessThan(Date().timeIntervalSince(started), 2)
        }
        let fast: Echo = try await c.call("fast", Echo(text: "y"))
        XCTAssertEqual(fast.text, "fast")
        try await Task.sleep(for: .milliseconds(800))
        let again: Echo = try await c.call("again", Echo(text: "z"))
        XCTAssertEqual(again.text, "again", "connection survived a timeout and a late answer")
    }

    func testNinthCallWaitsForAFreeSlot() async throws {
        let (_, path) = try tempSocketDir()
        let ninthEarly = LockedBox(false)
        _ = try serve(path) { conn in
            conn.greet()
            var first: [(id: UInt64, text: Any)] = []
            while first.count < 8, let req = conn.readRequest() { first.append((req.id, req.params["text"] ?? "")) }
            if conn.readRequest(timeout: 0.4) != nil { ninthEarly.value = true }
            for item in first { conn.reply(id: item.id, result: ["text": item.text]) }
            while let req = conn.readRequest() { conn.reply(id: req.id, result: ["text": req.params["text"] ?? ""]) }
        }
        let c = client(path)
        let texts = try await withThrowingTaskGroup(of: String.self) { group in
            for i in 0..<9 { group.addTask { (try await c.call("echo", Echo(text: "n\(i)")) as Echo).text } }
            return try await group.reduce(into: Set<String>()) { $0.insert($1) }
        }
        XCTAssertEqual(texts.count, 9)
        XCTAssertFalse(ninthEarly.value, "no more than 8 requests were in flight")
    }

    func testTimedOutCallsKeepTheirSlotsUntilAnswered() async throws {
        let (_, path) = try tempSocketDir()
        let extra = LockedBox(0)
        _ = try serve(path) { conn in
            conn.greet()
            var stuck: [UInt64] = []
            while stuck.count < 8, let req = conn.readRequest() { stuck.append(req.id) }
            // Both of these must not arrive: all eight slots are still taken.
            while conn.readRequest(timeout: 0.9) != nil { extra.value += 1 }
            conn.reply(id: stuck[0], result: [:]) // frees one slot
            while let req = conn.readRequest() { conn.reply(id: req.id, result: ["text": "ok"]) }
        }
        let c = client(path, timeout: .milliseconds(300))
        await withTaskGroup(of: Void.self) { group in
            for _ in 0..<8 {
                group.addTask {
                    let r: Result<Echo, Error> = await Result { try await c.call("stuck", Echo(text: "s")) }
                    XCTAssertEqual((r.failure as? CoreError), .timeout)
                }
            }
        }
        do {
            let _: Echo = try await c.call("ninth", Echo(text: "n"))
            XCTFail("expected a timeout")
        } catch let error as CoreError {
            XCTAssertEqual(error, .timeout)
        }
        XCTAssertEqual(extra.value, 0, "a call with no free slot sends nothing")
        try await Task.sleep(for: .milliseconds(1200))
        let ok: Echo = try await c.call("after", Echo(text: "a"))
        XCTAssertEqual(ok.text, "ok")
    }

    func testRequestOver64KiBIsRefusedLocally() async throws {
        let (_, path) = try tempSocketDir()
        let seen = LockedBox<[String]>([])
        _ = try serve(path) { conn in
            conn.greet()
            while let req = conn.readRequest() {
                seen.value.append(req.method)
                conn.reply(id: req.id, result: ["text": "ok"])
            }
        }
        let c = client(path)
        do {
            let _: Echo = try await c.call("huge", Echo(text: String(repeating: "x", count: 70_000)))
            XCTFail("expected an error")
        } catch let error as CoreError {
            XCTAssertEqual(error, .protocolError("request too large"))
        }
        let ok: Echo = try await c.call("small", Echo(text: "x"))
        XCTAssertEqual(ok.text, "ok")
        XCTAssertEqual(seen.value, ["small"])
    }

    func testZeroLengthFrameIsAMalformedResponse() async throws {
        let (_, path) = try tempSocketDir()
        let sawClose = LockedBox(false)
        _ = try serve(path) { conn in
            conn.greet()
            guard conn.readRequest() != nil else { return }
            conn.write(Data())
            if conn.readFrame(timeout: 5) == nil { sawClose.value = true }
        }
        let c = client(path)
        do {
            let _: Empty = try await c.call("x", Empty())
            XCTFail("expected an error")
        } catch let error as CoreError {
            XCTAssertEqual(error, .protocolError("malformed response"))
        }
        let end = Date().addingTimeInterval(5)
        while !sawClose.value, Date() < end { try await Task.sleep(for: .milliseconds(20)) }
        XCTAssertTrue(sawClose.value)
    }

    func testNullOrEmptyResultIsFineForEmptyOnly() async throws {
        let (_, path) = try tempSocketDir()
        _ = try serve(path) { conn in
            conn.greet()
            while let req = conn.readRequest() {
                switch req.method {
                case "null": conn.reply(id: req.id, result: NSNull())
                case "object": conn.reply(id: req.id, result: [String: Any]())
                default: conn.write(Data(#"{"jsonrpc":"2.0","id":\#(req.id)}"#.utf8)) // result absent
                }
            }
        }
        let c = client(path)
        let _: Empty = try await c.call("null", Empty())
        let _: Empty = try await c.call("object", Empty())
        let _: Empty = try await c.call("absent", Empty())
        let r: Result<Echo, Error> = await Result { try await c.call("null", Echo(text: "x")) }
        XCTAssertEqual(r.failure as? CoreError, .protocolError("missing result"))
    }

    func testHelloWithAnUnofferedVersionIsIncompatible() async throws {
        let (_, path) = try tempSocketDir()
        _ = try serve(path) { conn in
            guard let hello = conn.readRequest() else { return }
            conn.reply(id: hello.id, result: ["version": 7, "server": "x", "capabilities": [String]()])
            _ = conn.readFrame(timeout: 2)
        }
        let c = client(path)
        let rec = Recorder(c)
        let saw = await rec.wait(for: .incompatible(supported: [7]))
        XCTAssertTrue(saw)
    }

    func testRpcErrorMapsToCoreError() async throws {
        let (_, path) = try tempSocketDir()
        _ = try serve(path) { conn in
            conn.greet()
            while let req = conn.readRequest() {
                conn.replyError(id: req.id, code: -32003, message: String(repeating: "m", count: 600))
            }
        }
        let c = client(path)
        do {
            let _: Echo = try await c.call("missing", Echo(text: "x"))
            XCTFail("expected an error")
        } catch let error as CoreError {
            XCTAssertEqual(error, .rpc(code: -32003, message: String(repeating: "m", count: 512)))
        }
    }

    func testShortCallTimeoutIsIndependentOfSlowHandshake() async throws {
        let (_, path) = try tempSocketDir()
        _ = try serve(path) { conn in
            guard let hello = conn.readRequest() else { return }
            Thread.sleep(forTimeInterval: 0.8) // slower than the 300 ms call budget, well inside hello's own
            conn.reply(id: hello.id, result: ["version": 1, "server": "fake/0", "capabilities": [String]()])
            while let req = conn.readRequest() { conn.reply(id: req.id, result: ["text": "ok"]) }
        }
        let c = client(path, timeout: .milliseconds(300))
        let started = Date()
        do {
            let _: Echo = try await c.call("first", Echo(text: "x"))
            XCTFail("expected a timeout")
        } catch let error as CoreError {
            XCTAssertEqual(error, .timeout, "the caller's budget ends; the handshake carries on")
            XCTAssertLessThan(Date().timeIntervalSince(started), 0.7)
        }
        try await Task.sleep(for: .milliseconds(900))
        let ok: Echo = try await c.call("second", Echo(text: "y"))
        XCTAssertEqual(ok.text, "ok", "the handshake was not cut short by the 300 ms call timeout")
    }

    func testSocketPathLongerThanSunPathIsUnavailable() async throws {
        XCTAssertTrue(CoreClient.fitsSunPath("/" + String(repeating: "a", count: 102)))
        XCTAssertFalse(CoreClient.fitsSunPath("/" + String(repeating: "a", count: 103)))
        let c = client("/tmp/" + String(repeating: "a", count: 120) + "/core.sock")
        let r: Result<Empty, Error> = await Result { try await c.call("x", Empty()) }
        XCTAssertEqual(r.failure as? CoreError, .unavailable)
    }

    func testConnectionIsReplacedWhenEverySlotIsHeldByTimedOutCalls() async throws {
        let (_, path) = try tempSocketDir()
        let firstConnectionClosed = LockedBox(false)
        let connections = LockedBox(0)
        _ = try serve(path) { conn in
            conn.greet()
            connections.value += 1
            if connections.value == 1 {
                var n = 0
                while n < 8, conn.readRequest() != nil { n += 1 } // never answered
                if conn.readFrame(timeout: 5) == nil { firstConnectionClosed.value = true }
            } else {
                while let req = conn.readRequest() { conn.reply(id: req.id, result: ["text": "fresh"]) }
            }
        }
        let c = CoreClient(socketPath: path, clientName: "furrowly-test/1", callTimeout: .milliseconds(100), stuckLimit: .milliseconds(500))
        addTeardownBlock { await c.stop() }
        await withTaskGroup(of: Void.self) { group in
            for _ in 0..<8 {
                group.addTask { let _: Result<Echo, Error> = await Result { try await c.call("stuck", Echo(text: "s")) } }
            }
        }
        let end = Date().addingTimeInterval(6)
        while connections.value < 2, Date() < end { try await Task.sleep(for: .milliseconds(50)) }
        XCTAssertEqual(connections.value, 2, "reconnected")
        XCTAssertTrue(firstConnectionClosed.value, "the wedged connection was dropped")
        var fresh: Echo?
        while fresh == nil, Date() < end {
            fresh = try? await c.call("again", Echo(text: "a"))
            if fresh == nil { try await Task.sleep(for: .milliseconds(100)) }
        }
        XCTAssertEqual(fresh?.text, "fresh")
    }

    func testUnavailableImmediatelyWhenNothingListens() async throws {
        let (_, path) = try tempSocketDir()
        let c = client(path)
        let rec = Recorder(c)
        let started = Date()
        do {
            let _: Empty = try await c.call("index.status", Empty())
            XCTFail("expected an error")
        } catch let error as CoreError {
            XCTAssertEqual(error, .unavailable)
        }
        XCTAssertLessThan(Date().timeIntervalSince(started), 1)
        let sawUnavailable = await rec.wait(for: .unavailable, seconds: 1)
        XCTAssertTrue(sawUnavailable)
        // Now in an outage: a second call does not wait for anything.
        let again = Date()
        let r: Result<Empty, Error> = await Result { try await c.call("index.status", Empty()) }
        XCTAssertEqual(r.failure as? CoreError, .unavailable)
        XCTAssertLessThan(Date().timeIntervalSince(again), 0.2)
    }

    func testStarterRunsOnceAndClientConnectsWhenCoreAppears() async throws {
        let (_, path) = try tempSocketDir()
        let started = LockedBox(0)
        let server = LockedBox<FakeServer?>(nil)
        addTeardownBlock { server.value?.stop() }
        let c = client(path, starter: {
            started.value += 1
            try? await Task.sleep(for: .milliseconds(200))
            server.value = try? FakeServer(path: path, handler: Self.loopback)
        })
        let rec = Recorder(c)
        let sawConnected = await rec.wait(for: .connected(capabilities: ["search", "index.status"]))
        XCTAssertTrue(sawConnected)
        XCTAssertEqual(started.value, 1)
        let echoed: Echo = try await c.call("echo", Echo(text: "up"))
        XCTAssertEqual(echoed.text, "up")
        XCTAssertEqual(rec.states, [.connecting, .unavailable, .connected(capabilities: ["search", "index.status"])])
    }

    func testReconnectsAfterConnectionDrops() async throws {
        let (_, path) = try tempSocketDir()
        let helloCount = LockedBox(0)
        _ = try serve(path) { conn in
            conn.greet()
            helloCount.value += 1
            if helloCount.value == 1 {
                _ = conn.readRequest() // take one request, then die without answering
                conn.close()
                return
            }
            while let req = conn.readRequest() { conn.reply(id: req.id, result: ["text": "two"]) }
        }
        let c = client(path)
        let rec = Recorder(c)
        do {
            let _: Echo = try await c.call("echo", Echo(text: "x"))
            XCTFail("expected the in-flight call to fail")
        } catch let error as CoreError {
            XCTAssertEqual(error, .unavailable)
        }
        let again = await rec.wait(for: .unavailable, seconds: 2)
        XCTAssertTrue(again)
        let end = Date().addingTimeInterval(6)
        while rec.states.last != .connected(capabilities: ["search"]), Date() < end { try await Task.sleep(for: .milliseconds(50)) }
        let echoed: Echo = try await c.call("echo", Echo(text: "x"))
        XCTAssertEqual(echoed.text, "two")
    }

    func testDeadConnectionFoundBeforeWritingIsReplacedOnce() async throws {
        let (_, path) = try tempSocketDir()
        let hellos = LockedBox(0)
        _ = try serve(path) { conn in
            conn.greet()
            hellos.value += 1
            while let req = conn.readRequest() { conn.reply(id: req.id, result: ["text": "ok"]) }
        }
        let c = client(path)
        let first: Echo = try await c.call("echo", Echo(text: "1"))
        XCTAssertEqual(first.text, "ok")
        await c.silentlyKillConnectionForTesting()
        let second: Echo = try await c.call("echo", Echo(text: "2"))
        XCTAssertEqual(second.text, "ok")
        XCTAssertEqual(hellos.value, 2)
    }

    func testSocketInSymlinkedDirectoryIsNotUsed() async throws {
        let (root, path) = try tempSocketDir()
        let link = root + "/link"
        try FileManager.default.createSymbolicLink(atPath: link, withDestinationPath: root + "/s")
        let server = try serve(path, Self.loopback)
        let c = client(link + "/core.sock")
        let r: Result<Echo, Error> = await Result { try await c.call("echo", Echo(text: "x")) }
        XCTAssertEqual(r.failure as? CoreError, .unavailable)
        XCTAssertEqual(server.acceptedCount, 0, "nothing was even connected")
    }

    func testStateStreamStartsWithCurrentState() async throws {
        let (_, path) = try tempSocketDir()
        _ = try serve(path, Self.loopback)
        let c = client(path)
        let _: Echo = try await c.call("echo", Echo(text: "x"))
        var first: ConnectionState?
        for await state in c.state {
            first = state
            break
        }
        XCTAssertEqual(first, .connected(capabilities: ["search", "index.status"]))
    }

    func testFakeCoreServesCannedResponsesAndRecordsCalls() async throws {
        let fake = FakeCore()
        fake.responses["index.status"] = .success(Data(#"{"documents":2,"passages":3,"db_bytes":4,"budget_bytes":5}"#.utf8))
        fake.responses["bad"] = .failure(.unavailable)
        let status: IndexStatusDTO = try await fake.call("index.status", Empty())
        XCTAssertEqual(status.documents, 2)
        XCTAssertEqual(status.budgetBytes, 5)
        do {
            let _: Empty = try await fake.call("bad", Empty())
            XCTFail("expected an error")
        } catch { XCTAssertEqual(error as? CoreError, .unavailable) }
        XCTAssertEqual(fake.calls.map(\.method), ["index.status", "bad"])
        XCTAssertEqual(fake.calls[0].params, Data("{}".utf8))
    }
}

/// A value shared between a test and the server threads.
final class LockedBox<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var stored: T
    init(_ value: T) { stored = value }
    var value: T {
        get { lock.withLock { stored } }
        set { lock.withLock { stored = newValue } }
    }
}

extension Result where Failure == Error {
    init(_ body: () async throws -> Success) async {
        do { self = .success(try await body()) } catch { self = .failure(error) }
    }

    var failure: Error? {
        if case .failure(let error) = self { return error }
        return nil
    }
}

extension XCTestCase {
    /// `makeSocketDir()`, removed when the test ends.
    func tempSocketDir() throws -> (root: String, socket: String) {
        let dir = try makeSocketDir()
        addTeardownBlock { try? FileManager.default.removeItem(atPath: dir.root) }
        return dir
    }
}
