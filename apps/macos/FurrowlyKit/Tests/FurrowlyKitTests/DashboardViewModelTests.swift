import XCTest
@testable import FurrowlyKit

@MainActor
final class DashboardViewModelTests: XCTestCase {
    private func resourcesJSON(
        rss: UInt64? = 24_117_248,
        cpu: Float? = 3.14,
        workers: UInt32? = 2,
        queueLen: UInt64? = 3,
        storage: UInt64 = 212_000_000,
        budget: UInt64 = 500_000_000,
        httpError: String? = nil
    ) -> Data {
        var fields = [
            #""storage_bytes":\#(storage)"#,
            #""storage_budget_bytes":\#(budget)"#,
            #""documents":1284"#,
        ]
        if let rss { fields.append(#""core_rss_bytes":\#(rss)"#) }
        if let cpu { fields.append(#""core_cpu_percent":\#(cpu)"#) }
        if let workers { fields.append(#""active_workers":\#(workers)"#) }
        if let queueLen { fields.append(#""crawl_queue_len":\#(queueLen)"#) }
        let error = httpError.map { #","error":"\#($0)""# } ?? ""
        fields.append(#""http":{"listening":true,"port":47615\#(error)}"#)
        return Data("{\(fields.joined(separator: ","))}".utf8)
    }

    private let queueJSON = Data(
        (#"[{"url":"https://example.com/one","state":"running","enqueued_at":1764968000},"#
            + #"{"url":"https://example.com/two","state":"queued","enqueued_at":1764969000}]"#).utf8)

    /// Polls the main actor between sleeps until `condition` holds.
    private func waitUntil(
        _ condition: @escaping () -> Bool,
        file: StaticString = #filePath,
        line: UInt = #line
    ) async throws {
        for _ in 0..<200 {
            if condition() { return }
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTFail("Timed out waiting", file: file, line: line)
    }

    private func pollingCore() -> FakeCore {
        let core = FakeCore()
        core.responses["resources.get"] = .success(resourcesJSON())
        core.responses["crawl.queue"] = .success(queueJSON)
        return core
    }

    func testPollsUntilStopped() async throws {
        let core = FakeCore()
        core.responses["resources.get"] = .success(resourcesJSON())
        let vm = DashboardViewModel(core: core, capabilities: [], interval: .milliseconds(10))

        XCTAssertFalse(vm.isLoading)
        XCTAssertFalse(vm.hasLoaded)
        vm.start()
        try await waitUntil { vm.hasLoaded && core.calls.filter { $0.method == "resources.get" }.count >= 4 }

        vm.stop()
        try await Task.sleep(for: .milliseconds(30)) // let an in-flight poll finish
        XCTAssertFalse(vm.isLoading)
        XCTAssertTrue(vm.hasLoaded)
        let after = core.calls.filter { $0.method == "resources.get" }.count
        try await Task.sleep(for: .milliseconds(60))
        XCTAssertEqual(core.calls.filter { $0.method == "resources.get" }.count, after)
    }

    func testQueueOnlyWithCapability() async throws {
        let without = pollingCore()
        let plain = DashboardViewModel(core: without, capabilities: [])
        plain.start()
        try await waitUntil { plain.resources != nil }
        plain.stop()
        XCTAssertFalse(without.calls.contains { $0.method == "crawl.queue" })
        XCTAssertTrue(plain.queue.isEmpty)

        let with = pollingCore()
        let vm = DashboardViewModel(core: with, capabilities: ["crawl_queue"])
        vm.start()
        try await waitUntil { !vm.queue.isEmpty }
        vm.stop()
        XCTAssertTrue(with.calls.contains { $0.method == "crawl.queue" })
        XCTAssertEqual(vm.queue.map(\.url), ["https://example.com/one", "https://example.com/two"])
        XCTAssertEqual(vm.queue.map(\.state), [.running, .queued])
    }

    func testNullStatsShowDash() async throws {
        let core = FakeCore()
        core.responses["resources.get"] =
            .success(resourcesJSON(rss: nil, cpu: nil, workers: nil, queueLen: nil))
        let vm = DashboardViewModel(core: core, capabilities: [])

        XCTAssertEqual(vm.memoryText, "—")
        XCTAssertEqual(vm.cpuText, "—")
        XCTAssertEqual(vm.storageText, "—")

        vm.start()
        try await waitUntil { vm.resources != nil }
        vm.stop()
        XCTAssertEqual(vm.memoryText, "—")
        XCTAssertEqual(vm.cpuText, "—")
        XCTAssertEqual(vm.workersText, "—")
        XCTAssertEqual(vm.queueText, "—")
    }

    func testFormatting() async throws {
        let core = pollingCore()
        let vm = DashboardViewModel(core: core, capabilities: [])

        vm.start()
        try await waitUntil { vm.resources != nil }
        vm.stop()

        XCTAssertEqual(vm.memoryText, "23 MB")
        XCTAssertEqual(vm.cpuText, "3.1%")
        XCTAssertEqual(vm.storageText, "212 MB of 500 MB")
        XCTAssertEqual(vm.workersText, "2")
        XCTAssertEqual(vm.queueText, "3")
    }

    func testHttpErrorSurfaced() async throws {
        let core = FakeCore()
        core.responses["resources.get"] = .success(resourcesJSON(httpError: "address in use"))
        let vm = DashboardViewModel(core: core, capabilities: [])

        vm.start()
        try await waitUntil { vm.resources != nil }
        vm.stop()

        XCTAssertEqual(vm.errorMessage, "Browser search is off: address in use")
    }

    func testStaleFlagsRequireConsecutiveFailuresAndResetOnSuccess() async throws {
        let core = pollingCore()
        let status = Data(#"{"documents":42,"passages":1,"db_bytes":100,"budget_bytes":500}"#.utf8)
        core.responses["index.status"] = .success(status)
        let vm = DashboardViewModel(core: core, capabilities: ["crawl_queue"], interval: .seconds(10))
        func poll() async throws {
            let count = core.calls.filter { $0.method == "crawl.queue" }.count
            vm.start()
            try await waitUntil { core.calls.filter { $0.method == "crawl.queue" }.count > count && !vm.isLoading }
            vm.stop()
        }
        try await poll()
        for method in ["resources.get", "index.status", "crawl.queue"] {
            core.responses[method] = .failure(.timeout)
        }
        try await poll()
        XCTAssertFalse(vm.isResourcesStale)
        XCTAssertFalse(vm.isStatusStale)
        XCTAssertFalse(vm.isQueueStale)
        try await poll()
        XCTAssertTrue(vm.isResourcesStale)
        XCTAssertTrue(vm.isStatusStale)
        XCTAssertTrue(vm.isQueueStale)
        XCTAssertEqual(vm.resources?.storageBytes, 212_000_000)
        XCTAssertEqual(vm.status?.documents, 42)
        XCTAssertEqual(vm.queue.count, 2)
        core.responses["resources.get"] = .success(resourcesJSON())
        core.responses["index.status"] = .success(status)
        core.responses["crawl.queue"] = .success(queueJSON)
        try await poll()
        XCTAssertFalse(vm.isResourcesStale)
        XCTAssertFalse(vm.isStatusStale)
        XCTAssertFalse(vm.isQueueStale)
        for method in ["resources.get", "index.status", "crawl.queue"] {
            core.responses[method] = .failure(.timeout)
        }
        try await poll()
        XCTAssertFalse(vm.isResourcesStale)
        XCTAssertFalse(vm.isStatusStale)
        XCTAssertFalse(vm.isQueueStale)
    }

    func testPollingDoesNotKeepDashboardAliveBetweenRefreshes() async throws {
        let core = pollingCore()
        var vm: DashboardViewModel? = DashboardViewModel(core: core, capabilities: [], interval: .seconds(1))
        weak var weakVM = vm
        vm?.start()
        try await waitUntil { vm?.hasLoaded == true }
        vm = nil
        XCTAssertNil(weakVM)
    }
}
