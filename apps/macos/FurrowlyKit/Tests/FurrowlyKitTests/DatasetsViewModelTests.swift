import XCTest
@testable import FurrowlyKit

@MainActor
final class DatasetsViewModelTests: XCTestCase {
    private func result(_ body: String) throws -> Data {
        let object: [String: Any] = ["content": [["type": "text", "text": "untrusted header\n\n" + body]],
            "structured": ["id": "job", "status": "completed", "fetched": 1, "failed": 0, "pending": 0,
                           "notices": [], "total_rows": 1, "rows_returned": 1, "truncated": false,
                           "dropped_without_key": 0]]
        return try JSONSerialization.data(withJSONObject: object)
    }
    private let body = #"{"columns":["unit_price","active"],"rows":[{"values":{"unit_price":12.5,"active":true},"sources":{"unit_price":{"url":"https://example.com/my-item","layer":"web"}},"conflicts":[]}],"dataset":{"id":"job"}}"#
    func testLoad() async throws {
        let core = FakeCore()
        core.responses["tools.call"] = .success(try result(body))
        let vm = DatasetsViewModel(core: core, capabilities: ["tools"])
        XCTAssertFalse(vm.isLoading)
        XCTAssertFalse(vm.hasLoaded)
        await vm.load(id: "job")
        XCTAssertFalse(vm.isLoading)
        XCTAssertTrue(vm.hasLoaded)
        XCTAssertEqual(vm.table?.columns, ["unit_price", "active"])
        XCTAssertEqual(vm.table?.rows.first?.map(\.text), ["12.5", "true"])
        XCTAssertEqual(vm.job?.title, "My item")
        XCTAssertEqual(vm.job?.progressFraction, 1)
    }
    func testStartSchemaPreservesKeys() async throws {
        let core = FakeCore()
        core.enqueue("tools.call", .success(Data(#"{"content":[],"structured":{"id":"job"}}"#.utf8)))
        core.enqueue("tools.call", .success(try result(body)))
        let vm = DatasetsViewModel(core: core, capabilities: ["tools"])
        let started = await vm.start(sourceURL: "https://example.com", prompt: "find", fields: [" unit_price ", "unit_price", "active"], key: "unit_price")
        XCTAssertTrue(started)
        let params = try XCTUnwrap(JSONSerialization.jsonObject(with: core.calls[0].params) as? [String: Any])
        let args = try XCTUnwrap(params["args"] as? [String: Any])
        let schema = try XCTUnwrap(args["schema"] as? [String: Any])
        let properties = try XCTUnwrap(schema["properties"] as? [String: Any])
        XCTAssertNotNil(properties["unit_price"])
        XCTAssertEqual(schema["required"] as? [String], ["unit_price", "active"])
        XCTAssertEqual(args["key"] as? String, "unit_price")
        XCTAssertEqual(args["seed_urls"] as? [String], ["https://example.com"])
    }
    func testInvalidKeyAndCapabilityGate() async {
        let core = FakeCore()
        let vm = DatasetsViewModel(core: core, capabilities: ["tools"])
        let started = await vm.start(sourceURL: "", prompt: "", fields: ["a"], key: "b")
        XCTAssertFalse(started)
        XCTAssertNotNil(vm.errorMessage)
        vm.updateCapabilities([])
        await vm.load(id: "job")
        XCTAssertTrue(core.calls.isEmpty)
    }
    func testExportCSV() async throws {
        let core = FakeCore()
        core.enqueue("tools.call", .success(try result(body)))
        core.enqueue("tools.call", .success(try result("a,b\n1,2")))
        let vm = DatasetsViewModel(core: core, capabilities: ["tools"])
        await vm.load(id: "job")
        let csv = await vm.exportCSV()
        XCTAssertEqual(csv, "a,b\n1,2")
    }

    func testNewLoadWinsAndFailedLoadClearsOldDataset() async throws {
        let core = FakeCore()
        core.enqueue("tools.call", .success(try result(body)), delay: .milliseconds(150))
        core.enqueue("tools.call", .success(try result(body)))
        let vm = DatasetsViewModel(core: core, capabilities: ["tools"])
        async let old: Void = vm.load(id: "old")
        try await Task.sleep(for: .milliseconds(20))
        await vm.load(id: "new")
        await old
        XCTAssertEqual(vm.jobID, "new")
        core.responses["tools.call"] = .failure(.timeout)
        await vm.load(id: "missing")
        XCTAssertEqual(vm.jobID, "missing")
        XCTAssertNil(vm.job)
        XCTAssertNil(vm.table)
        XCTAssertNotNil(vm.errorMessage)
    }

    func testToolTitleEmptyAndTrailingSlash() {
        XCTAssertEqual(toolTitle(""), "")
        XCTAssertEqual(toolTitle("https://example.com/"), "example.com")
        XCTAssertEqual(toolTitle("https://example.com/my-item/"), "My item")
    }

    func testLoadRecentUsesDatasetListCapability() async throws {
        let core = FakeCore()
        core.responses["dataset.list"] = .success(Data(#"{"datasets":[{"id":"ds-1","status":"completed","description":"W3C specs","rows":5,"done":5,"failed":0,"skipped":0,"pending":0,"running":0,"max_items":50,"created_at":1700000000,"finished_at":1700000010,"error":null}]}"#.utf8))
        let vm = DatasetsViewModel(core: core, capabilities: ["tools", "datasets"])
        await vm.loadRecent()
        XCTAssertEqual(vm.recentDatasets.map(\.id), ["ds-1"])
        XCTAssertEqual(vm.recentDatasets.first?.description, "W3C specs")

        vm.updateCapabilities(["tools"])
        XCTAssertTrue(vm.recentDatasets.isEmpty)
    }
}
