import XCTest
@testable import FurrowlyKit

@MainActor
final class MonitorsViewModelTests: XCTestCase {
    private let list = Data(#"{"content":[],"structured":{"monitors":[{"id":"p","kind":"page","url":"https://example.com/my-page","interval_secs":3600,"enabled":true,"next_check_at":1700000000},{"id":"s","kind":"search","query":"hello","interval_secs":900,"enabled":true,"next_check_at":1700000000}]}}"#.utf8)
    private let log = Data(#"{"content":[],"structured":{"events":[{"id":2,"monitor_id":"p","at":1700000000,"kind":"change","summary":"changed","added":1,"removed":1,"diff":"--- before\n+++ after\n@@ -1 +1 @@\n-old\n+new"},{"id":1,"monitor_id":"p","at":1600000000,"kind":"change","summary":"older","added":0,"removed":0}]}}"#.utf8)
    private let empty = Data(#"{"content":[],"structured":{"monitors":[],"events":[]}}"#.utf8)
    private let ok = Data(#"{"content":[],"structured":{}}"#.utf8)

    func testLoadAndDiff() async {
        let core = FakeCore()
        core.enqueue("tools.call", .success(list)); core.enqueue("tools.call", .success(log))
        let vm = MonitorsViewModel(core: core, capabilities: ["tools"])
        XCTAssertFalse(vm.isLoading)
        XCTAssertFalse(vm.hasLoaded)
        await vm.load()
        XCTAssertFalse(vm.isLoading)
        XCTAssertTrue(vm.hasLoaded)
        XCTAssertEqual(vm.pages.first?.title, "My page")
        XCTAssertEqual(vm.pages.first?.host, "example.com")
        XCTAssertEqual(vm.pages.first?.intervalLabel, "Hourly")
        XCTAssertEqual(vm.searches.first?.title, "hello")
        XCTAssertEqual(vm.pages.first?.latestChangeEvent?.beforeLines, ["old"])
        XCTAssertEqual(vm.pages.first?.latestChangeEvent?.afterLines, ["new"])
        XCTAssertEqual(vm.pages.first?.latestChangeEvent?.id, 2)
    }
    func testEmptyAndError() async {
        let core = FakeCore()
        core.enqueue("tools.call", .success(empty)); core.enqueue("tools.call", .success(empty))
        let vm = MonitorsViewModel(core: core, capabilities: ["tools"])
        await vm.load()
        XCTAssertTrue(vm.pages.isEmpty)
        core.enqueue("tools.call", .failure(.rpc(code: 1, message: "bad")))
        await vm.load()
        XCTAssertEqual(vm.errorMessage, "bad")
    }
    func testActionsReload() async throws {
        let core = FakeCore()
        for response in [ok, list, log, ok, list, log] { core.enqueue("tools.call", .success(response)) }
        let vm = MonitorsViewModel(core: core, capabilities: ["tools"])
        await vm.addPage(url: "https://example.com", intervalSecs: 900)
        await vm.remove(id: "p")
        let add = try XCTUnwrap(JSONSerialization.jsonObject(with: core.calls[0].params) as? NSDictionary)
        XCTAssertEqual(add["name"] as? String, "monitor_add")
        XCTAssertEqual(add["args"] as? NSDictionary, ["url": "https://example.com", "interval_secs": 900])
        let remove = try XCTUnwrap(JSONSerialization.jsonObject(with: core.calls[3].params) as? NSDictionary)
        XCTAssertEqual(remove["args"] as? NSDictionary, ["id": "p"])
        XCTAssertEqual(core.calls.count, 6)
    }

    func testActionClearsPreviousErrorBeforeCompleting() async throws {
        let core = FakeCore()
        core.enqueue("tools.call", .failure(.rpc(code: 1, message: "bad")))
        core.enqueue("tools.call", .success(ok), delay: .milliseconds(150))
        core.enqueue("tools.call", .success(list))
        core.enqueue("tools.call", .success(log))
        let vm = MonitorsViewModel(core: core, capabilities: ["tools"])
        await vm.remove(id: "p")
        XCTAssertEqual(vm.errorMessage, "bad")
        async let action: Void = vm.addPage(url: "https://example.com", intervalSecs: 900)
        try await Task.sleep(for: .milliseconds(20))
        XCTAssertNil(vm.errorMessage)
        await action
        XCTAssertNil(vm.errorMessage)
    }
}
