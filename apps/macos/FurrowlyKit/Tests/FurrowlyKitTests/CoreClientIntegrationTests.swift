import Darwin
import XCTest
@testable import FurrowlyKit

/// `CoreClient` against the real `furrowly serve`. Skipped unless `FURROWLY_BIN` names the binary:
/// `cargo build -p furrowly-cli && FURROWLY_BIN=$PWD/target/debug/furrowly swift test --package-path apps/macos/FurrowlyKit`
private struct CoreBinaryMissing: Error {}

final class CoreClientIntegrationTests: XCTestCase {
    private var root = ""
    private var socket = ""
    private var bin = ""
    private var process: Process?

    override func setUpWithError() throws {
        let env = ProcessInfo.processInfo.environment
        guard let bin = env["FURROWLY_BIN"], !bin.isEmpty else {
            let how = "Set FURROWLY_BIN to the core binary: cargo build -p furrowly-cli && "
                + "FURROWLY_BIN=$PWD/target/debug/furrowly swift test --package-path apps/macos/FurrowlyKit"
            // In CI a missing binary must not pass silently.
            if env["CI"] != nil, env["CI"] != "" {
                XCTFail("FURROWLY_BIN is not set, so the integration tests did not run. " + how)
                throw CoreBinaryMissing()
            }
            throw XCTSkip(how)
        }
        self.bin = bin
        (root, socket) = try makeSocketDir()
        for dir in ["d", "c"] {
            try FileManager.default.createDirectory(atPath: root + "/" + dir, withIntermediateDirectories: true)
        }
    }

    override func tearDown() {
        terminateCore()
        if !root.isEmpty { try? FileManager.default.removeItem(atPath: root) }
    }

    private func launchCore() throws {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: bin)
        p.arguments = ["serve"]
        var env = ProcessInfo.processInfo.environment
        env["FURROWLY_DATA_DIR"] = root + "/d"
        env["FURROWLY_CONFIG_DIR"] = root + "/c"
        env["FURROWLY_SOCKET"] = socket
        p.environment = env
        p.standardOutput = FileHandle.nullDevice
        p.standardError = FileHandle.nullDevice
        try p.run()
        process = p
    }

    private func terminateCore() {
        guard let p = process else { return }
        if p.isRunning {
            p.terminate()
            p.waitUntilExit()
        }
        process = nil
    }

    private func makeClient(starter: (@Sendable () async -> Void)? = nil) -> CoreClient {
        let client = CoreClient(socketPath: socket, clientName: "furrowly-test/1", starter: starter)
        addTeardownBlock { await client.stop() }
        return client
    }

    /// Wait until the core accepts connections (a socket file can exist before `listen`).
    private func waitForSocket() async throws {
        let end = Date().addingTimeInterval(10)
        while !canConnect(to: socket), Date() < end {
            try await Task.sleep(for: .milliseconds(50))
        }
        XCTAssertTrue(canConnect(to: socket), "the core did not start listening")
    }

    func testHelloAndIndexStatus() async throws {
        try launchCore()
        try await waitForSocket()
        let client = makeClient()
        let status: IndexStatusDTO = try await client.call("index.status", Empty())
        XCTAssertEqual(status.documents, 0)
        var current: ConnectionState?
        for await state in client.state {
            current = state
            break
        }
        guard case .connected(let capabilities)? = current else { return XCTFail("state \(String(describing: current))") }
        XCTAssertTrue(capabilities.contains("pins"))
    }

    func testConcurrentCallsMatchedById() async throws {
        try launchCore()
        try await waitForSocket()
        let client = makeClient()
        // Each method has its own result shape, so a response routed to the wrong call fails to decode.
        try await withThrowingTaskGroup(of: Void.self) { group in
            for i in 0..<30 {
                group.addTask {
                    switch i % 3 {
                    case 0: let _: IndexStatusDTO = try await client.call("index.status", Empty())
                    case 1: let _: SettingsDTO = try await client.call("settings.get", Empty())
                    default: let _: [HistoryEntryDTO] = try await client.call("history.list", HistoryParams())
                    }
                }
            }
            try await group.waitForAll()
        }
    }

    func testUnavailableWhenCoreDown() async throws {
        let client = makeClient()
        let started = Date()
        do {
            let _: IndexStatusDTO = try await client.call("index.status", Empty())
            XCTFail("expected .unavailable")
        } catch {
            XCTAssertEqual(error as? CoreError, .unavailable)
        }
        XCTAssertLessThan(Date().timeIntervalSince(started), 1)
        var current: ConnectionState?
        for await state in client.state {
            current = state
            break
        }
        XCTAssertEqual(current, .unavailable)
    }

    func testReconnectsAfterCoreRestart() async throws {
        try launchCore()
        try await waitForSocket()
        let client = makeClient()
        let _: IndexStatusDTO = try await client.call("index.status", Empty())

        terminateCore()
        let seen = LockedBox<[ConnectionState]>([])
        let watcher = Task {
            for await state in client.state { seen.value.append(state) }
        }
        defer { watcher.cancel() }
        let end = Date().addingTimeInterval(5)
        while !seen.value.contains(.unavailable), Date() < end { try await Task.sleep(for: .milliseconds(20)) }
        XCTAssertTrue(seen.value.contains(.unavailable), "\(seen.value)")

        try launchCore()
        let restarted = Date()
        var result: IndexStatusDTO?
        while result == nil, Date().timeIntervalSince(restarted) < 6 {
            result = try? await client.call("index.status", Empty())
            if result == nil { try await Task.sleep(for: .milliseconds(100)) }
        }
        XCTAssertNotNil(result, "a call succeeds within 6 s of the restart")
        let firstDown = try XCTUnwrap(seen.value.firstIndex(of: .unavailable), "unavailable was never published")
        XCTAssertTrue(seen.value[firstDown...].contains { if case .connected = $0 { true } else { false } },
                      "unavailable, then connected: \(seen.value)")
    }
}
