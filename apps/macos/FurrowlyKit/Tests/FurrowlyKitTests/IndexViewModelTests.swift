import XCTest
@testable import FurrowlyKit

@MainActor
final class IndexViewModelTests: XCTestCase {
    private func statusJSON(
        documents: UInt64 = 1284,
        db: UInt64 = 182345728,
        budget: UInt64 = 500000000
    ) -> Data {
        Data(#"{"documents":\#(documents),"passages":9671,"db_bytes":\#(db),"budget_bytes":\#(budget)}"#.utf8)
    }

    private func domainsJSON(_ domains: [String]) -> Data {
        let list = domains.map {
            #"{"domain":"\#($0)","documents":2,"bytes":1000,"last_fetched":1764960000}"#
        }.joined(separator: ",")
        return Data("[\(list)]".utf8)
    }

    private let pinsJSON = Data(
        #"[{"url":"https://docs.rs/serde/","title":"serde","fetched_at":1764950000}]"#.utf8)

    private func params(_ core: FakeCore, _ index: Int? = nil) throws -> NSDictionary {
        let call = try XCTUnwrap(index.map { core.calls[$0] } ?? core.calls.last)
        return try XCTUnwrap(JSONSerialization.jsonObject(with: call.params) as? NSDictionary)
    }

    private func core(domains: [String] = ["docs.rs", "tokio.rs"]) -> FakeCore {
        let core = FakeCore()
        core.responses["index.status"] = .success(statusJSON())
        core.responses["index.domains"] = .success(domainsJSON(domains))
        core.responses["pins.list"] = .success(pinsJSON)
        return core
    }

    func testLoadFetchesStatusDomainsAndPins() async throws {
        let core = core()
        let vm = IndexViewModel(core: core, capabilities: ["pins"])
        XCTAssertFalse(vm.isLoading)
        XCTAssertFalse(vm.hasLoaded)
        await vm.load()
        XCTAssertFalse(vm.isLoading)
        XCTAssertTrue(vm.hasLoaded)

        XCTAssertEqual(core.calls.map(\.method), ["index.status", "index.domains", "pins.list"])
        XCTAssertEqual(vm.status?.documents, 1284)
        XCTAssertEqual(vm.status?.dbBytes, 182345728)
        XCTAssertEqual(vm.status?.budgetBytes, 500000000)
        XCTAssertEqual(vm.domains.map(\.domain), ["docs.rs", "tokio.rs"])
        XCTAssertEqual(vm.pins.map(\.url), ["https://docs.rs/serde/"])
        XCTAssertFalse(vm.hasMoreDomains)
        XCTAssertTrue(vm.showsPins)

        let page = try params(core, 1)
        XCTAssertEqual(page["limit"] as? Int, 100)
        XCTAssertEqual(page["offset"] as? Int, 0)
    }

    func testPinsHiddenWithoutCapability() async {
        let core = core()
        let vm = IndexViewModel(core: core, capabilities: [])
        await vm.load()

        XCTAssertFalse(vm.showsPins)
        XCTAssertTrue(vm.pins.isEmpty)
        XCTAssertEqual(core.calls.map(\.method), ["index.status", "index.domains"])
    }

    func testLoadClearsPreviousMessage() async {
        let core = core()
        let vm = IndexViewModel(core: core, capabilities: [])
        await vm.refresh(url: "bad")
        XCTAssertNotNil(vm.message)
        await vm.load()
        XCTAssertNil(vm.message)
    }

    func testPaginationOffsets() async throws {
        let core = FakeCore()
        core.responses["index.status"] = .success(statusJSON())
        core.enqueue("index.domains", .success(domainsJSON((0..<100).map { "d\($0).com" })))
        core.enqueue("index.domains", .success(domainsJSON(["a.com", "b.com", "c.com"])))
        let vm = IndexViewModel(core: core, capabilities: [])

        await vm.load()
        XCTAssertEqual(vm.domains.count, 100)
        XCTAssertTrue(vm.hasMoreDomains)

        await vm.loadMoreDomains()
        XCTAssertEqual(try params(core, 2)["offset"] as? Int, 100)
        XCTAssertEqual(vm.domains.count, 103)
        XCTAssertFalse(vm.hasMoreDomains)
    }

    func testClearDomainSendsScopeAndReloads() async throws {
        let core = core()
        core.responses["index.clear"] = .success(Data(#"{"removed_documents":3}"#.utf8))
        let vm = IndexViewModel(core: core, capabilities: [])
        await vm.load()

        await vm.clearDomain("a.com")

        let clear = try XCTUnwrap(core.calls.first { $0.method == "index.clear" })
        let sent = try XCTUnwrap(JSONSerialization.jsonObject(with: clear.params) as? NSDictionary)
        XCTAssertEqual(sent, ["scope": "domain", "domain": "a.com"])
        XCTAssertEqual(vm.message, "Removed 3 pages from a.com.")
        XCTAssertEqual(core.calls.filter { $0.method == "index.status" }.count, 2)
        XCTAssertEqual(core.calls.filter { $0.method == "index.domains" }.count, 2)
    }

    func testClearAllSendsScopeAll() async throws {
        let core = core()
        core.responses["index.clear"] = .success(Data(#"{"removed_documents":5}"#.utf8))
        let vm = IndexViewModel(core: core, capabilities: [])
        await vm.load()

        await vm.clearAll()

        let clear = try XCTUnwrap(core.calls.first { $0.method == "index.clear" })
        XCTAssertEqual(try XCTUnwrap(JSONSerialization.jsonObject(with: clear.params) as? NSDictionary),
                       ["scope": "all"])
        XCTAssertEqual(vm.message, "Removed 5 pages.")
        XCTAssertEqual(core.calls.filter { $0.method == "index.status" }.count, 2)
    }

    func testRefreshReportsOutcome() async throws {
        let core = FakeCore()
        core.responses["index.add"] =
            .success(Data(#"{"outcome":"skipped","reason":"robots.txt"}"#.utf8))
        let vm = IndexViewModel(core: core, capabilities: [])

        await vm.refresh(url: "https://a.com/private")
        XCTAssertEqual(try params(core), ["url": "https://a.com/private"])
        XCTAssertEqual(vm.message, "Not indexed: robots.txt")
    }

    func testRefreshReloadsAfterIndexed() async throws {
        let core = core(domains: ["docs.rs", "docs.python.org"])
        core.responses["index.add"] = .success(Data(#"{"outcome":"indexed"}"#.utf8))
        let vm = IndexViewModel(core: core, capabilities: [])

        await vm.refresh(url: "https://docs.python.org/3/tutorial/index.html")
        XCTAssertEqual(vm.message, "Indexed https://docs.python.org/3/tutorial/index.html.")
        XCTAssertEqual(core.calls.filter { $0.method == "index.status" }.count, 1)
        XCTAssertEqual(core.calls.filter { $0.method == "index.domains" }.count, 1)
        XCTAssertEqual(vm.domains.map(\.domain), ["docs.rs", "docs.python.org"])
    }

    func testInvalidUrlMessage() async {
        let core = FakeCore()
        core.responses["index.add"] = .failure(.rpc(code: -32602, message: "invalid url"))
        let vm = IndexViewModel(core: core, capabilities: [])

        await vm.refresh(url: "nope")
        XCTAssertEqual(vm.message, "invalid url")
    }

    func testLoadPagesAndForget() async throws {
        let core = core(domains: ["example.com"])
        core.responses["index.pages"] = .success(Data(#"{"pages":[{"url":"https://example.com/a","title":"Page A","fetched_at":1764960000,"pinned":false}]}"#.utf8))
        core.responses["index.forget"] = .success(Data(#"{"removed":1}"#.utf8))
        let vm = IndexViewModel(core: core, capabilities: ["index_pages", "index_forget", "pins"])

        await vm.loadPages(for: "example.com")
        XCTAssertEqual(vm.domainPages["example.com"]?.map(\.title), ["Page A"])

        await vm.forget(url: "https://example.com/a", host: "example.com")
        let forget = try XCTUnwrap(core.calls.first { $0.method == "index.forget" })
        XCTAssertEqual(try XCTUnwrap(JSONSerialization.jsonObject(with: forget.params) as? NSDictionary),
                       ["url": "https://example.com/a"])
        XCTAssertEqual(vm.message, "Removed https://example.com/a.")
        XCTAssertEqual(core.calls.filter { $0.method == "index.pages" }.count, 2)
        XCTAssertEqual(core.calls.filter { $0.method == "index.domains" }.count, 1)
    }

    func testRefreshWithExplicitHostReloadsExpandedPages() async throws {
        let core = core(domains: ["example.com"])
        core.responses["index.pages"] = .success(Data(#"{"pages":[{"url":"https://www.example.com/a","title":"Page A","fetched_at":1764960000,"pinned":false}]}"#.utf8))
        core.responses["index.add"] = .success(Data(#"{"outcome":"indexed"}"#.utf8))
        let vm = IndexViewModel(core: core, capabilities: ["index_pages"])

        await vm.loadPages(for: "example.com")
        await vm.refresh(url: "https://www.example.com/a", host: "example.com")
        XCTAssertEqual(core.calls.filter { $0.method == "index.pages" }.count, 2)
        XCTAssertEqual(vm.message, "Indexed https://www.example.com/a.")
    }

    func testPagesSkippedWithoutCapability() async {
        let core = core(domains: ["example.com"])
        let vm = IndexViewModel(core: core, capabilities: [])
        await vm.loadPages(for: "example.com")
        XCTAssertTrue(core.calls.isEmpty)
        XCTAssertFalse(vm.showsPages)
        XCTAssertFalse(vm.canForget)
    }
}
