import XCTest
@testable import FurrowlyKit

@MainActor
final class SearchViewModelTests: XCTestCase {
    private func response(_ urls: [String], notices: [String] = []) -> Result<Data, CoreError> {
        let results = urls.map {
            #"{"url":"\#($0)","title":"T \#($0)","snippet":"S","origin":{"kind":"local"}}"#
        }.joined(separator: ",")
        let notes = notices.map { "\"\($0)\"" }.joined(separator: ",")
        return .success(Data(#"{"results":[\#(results)],"notices":[\#(notes)]}"#.utf8))
    }

    private let empty = Result<Data, CoreError>.success(Data("{}".utf8))

    private func params(_ core: FakeCore, _ index: Int? = nil) throws -> NSDictionary {
        let call = try XCTUnwrap(index.map { core.calls[$0] } ?? core.calls.last)
        return try XCTUnwrap(JSONSerialization.jsonObject(with: call.params) as? NSDictionary)
    }

    func testSubmitSendsQueryModeLimit() async throws {
        let core = FakeCore()
        core.responses["search"] = response(["https://a.com/"])
        let vm = SearchViewModel(core: core)
        vm.query = "rust"
        await vm.submit()
        XCTAssertEqual(core.calls.last?.method, "search")
        let expected: NSDictionary = ["query": "rust", "mode": "hybrid", "limit": 20, "record_history": true]
        XCTAssertEqual(try params(core), expected)
        XCTAssertEqual(vm.results.map(\.url), ["https://a.com/"])
        XCTAssertFalse(vm.isSearching)
    }

    func testCustomLimitPassesThrough() async throws {
        let core = FakeCore()
        core.responses["search"] = response([])
        let vm = SearchViewModel(core: core)
        vm.query = "rust"
        vm.limit = 7
        await vm.submit()
        XCTAssertEqual(try params(core)["limit"] as? Int, 7)
    }

    func testLinkRouteFillsQueryWithoutSearching() async {
        let core = FakeCore()
        core.responses["search"] = response(["https://a.com/"])
        let vm = SearchViewModel(core: core)
        await vm.apply(query: "poison", from: .url)
        XCTAssertEqual(vm.query, "poison")
        XCTAssertTrue(core.calls.isEmpty)
    }

    func testIntentRouteSubmits() async {
        let core = FakeCore()
        core.responses["search"] = response(["https://a.com/"])
        let vm = SearchViewModel(core: core)
        await vm.apply(query: "rust", from: .intent)
        XCTAssertEqual(core.calls.map(\.method), ["search"])
        XCTAssertEqual(vm.results.count, 1)
    }

    func testEmptyOrWhitespaceQueryDoesNothing() async {
        let core = FakeCore()
        let vm = SearchViewModel(core: core)
        vm.query = "  \n"
        await vm.submit()
        XCTAssertTrue(core.calls.isEmpty)
        XCTAssertFalse(vm.isSearching)
        XCTAssertNil(vm.errorMessage)
    }

    func testEmptySubmitClearsPreviousResults() async {
        let core = FakeCore()
        core.responses["search"] = response(["https://a.com/"], notices: ["note"])
        let vm = SearchViewModel(core: core)
        vm.query = "rust"
        await vm.submit()
        XCTAssertEqual(vm.results.count, 1)
        XCTAssertEqual(vm.notices, ["note"])

        vm.query = "   "
        await vm.submit()
        XCTAssertTrue(vm.results.isEmpty)
        XCTAssertTrue(vm.notices.isEmpty)
        XCTAssertNil(vm.errorMessage)
        XCTAssertEqual(core.calls.count, 1)
    }

    func testNewerSubmitWinsOverSlowerOlder() async {
        let core = FakeCore()
        core.enqueue("search", response(["https://old.com/"]), delay: .milliseconds(300))
        core.enqueue("search", response(["https://new.com/"]), delay: .milliseconds(10))
        let vm = SearchViewModel(core: core)
        vm.query = "old"
        async let first: Void = vm.submit()
        try? await Task.sleep(for: .milliseconds(50))
        vm.query = "new"
        await vm.submit()
        await first
        try? await Task.sleep(for: .milliseconds(350))
        XCTAssertEqual(vm.results.map(\.url), ["https://new.com/"])
        XCTAssertFalse(vm.isSearching)
        XCTAssertNil(vm.errorMessage)
    }

    func testSupersededFailureDoesNotTouchNewerSearch() async {
        let core = FakeCore()
        // Wide gaps: a loaded CI runner can stall for 100 ms between the two submits.
        core.enqueue("search", .failure(.timeout), delay: .milliseconds(600))
        core.enqueue("search", response(["https://new.com/"]), delay: .milliseconds(1000))
        let vm = SearchViewModel(core: core)
        vm.query = "old"
        async let first: Void = vm.submit()
        try? await Task.sleep(for: .milliseconds(20))
        vm.query = "new"
        async let second: Void = vm.submit()
        try? await Task.sleep(for: .milliseconds(750))
        XCTAssertTrue(vm.isSearching)
        XCTAssertNil(vm.errorMessage)
        await first
        await second
        XCTAssertEqual(vm.results.map(\.url), ["https://new.com/"])
        XCTAssertFalse(vm.isSearching)
    }

    func testOfflineModeSendsOffline() async throws {
        let core = FakeCore()
        core.responses["search"] = response([])
        let vm = SearchViewModel(core: core)
        vm.query = "rust"
        vm.mode = .offline
        await vm.submit()
        XCTAssertEqual(try params(core)["mode"] as? String, "offline")
    }

    func testNoticesShown() async {
        let core = FakeCore()
        core.responses["search"] = response(["https://a.com/"], notices: ["Live search failed"])
        let vm = SearchViewModel(core: core)
        vm.query = "rust"
        await vm.submit()
        XCTAssertEqual(vm.notices, ["Live search failed"])
    }

    func testResultTextPassesThroughUnchanged() async {
        let core = FakeCore()
        let raw = #"{"results":[{"url":"https://a.com/","title":"<b>**x**</b> [l](u)","snippet":"<script>1</script>","origin":{"kind":"local"}}],"notices":[]}"#
        core.responses["search"] = .success(Data(raw.utf8))
        let vm = SearchViewModel(core: core)
        vm.query = "x"
        await vm.submit()
        XCTAssertEqual(vm.results.first?.title, "<b>**x**</b> [l](u)")
        XCTAssertEqual(vm.results.first?.snippet, "<script>1</script>")
    }

    func testCoreUnavailableSetsMessageAndKeepsResults() async {
        let core = FakeCore()
        core.responses["search"] = response(["https://a.com/"])
        let vm = SearchViewModel(core: core)
        vm.query = "rust"
        await vm.submit()
        core.responses["search"] = .failure(.unavailable)
        await vm.submit()
        XCTAssertEqual(vm.errorMessage, "Furrowly core isn't running.")
        XCTAssertEqual(vm.results.map(\.url), ["https://a.com/"])
        XCTAssertFalse(vm.isSearching)
    }

    func testRPCErrorUsesUserMessage() async {
        let core = FakeCore()
        let error = CoreError.rpc(code: -32000, message: "boom")
        core.responses["search"] = .failure(error)
        let vm = SearchViewModel(core: core)
        vm.query = "rust"
        await vm.submit()
        XCTAssertEqual(vm.errorMessage, error.userMessage)
    }

    func testSuccessClearsEarlierError() async {
        let core = FakeCore()
        core.responses["search"] = .failure(.timeout)
        let vm = SearchViewModel(core: core)
        vm.query = "rust"
        await vm.submit()
        XCTAssertNotNil(vm.errorMessage)
        core.responses["search"] = response([])
        await vm.submit()
        XCTAssertNil(vm.errorMessage)
    }

    private func voting() async -> (SearchViewModel, FakeCore) {
        let core = FakeCore()
        core.responses["search"] = response(["https://a.com/"])
        let vm = SearchViewModel(core: core)
        vm.query = "rust"
        await vm.submit()
        return (vm, core)
    }

    func testVoteIsOptimisticAndRevertsOnError() async throws {
        let (vm, core) = await voting()
        core.enqueue("feedback.set", .failure(.timeout), delay: .milliseconds(100))
        let target = try XCTUnwrap(vm.results.first)
        async let done: Void = vm.vote(target, .up)
        try? await Task.sleep(for: .milliseconds(30))
        XCTAssertEqual(vm.results.first?.vote, .up)
        await done
        XCTAssertNil(vm.results.first?.vote)
        XCTAssertEqual(vm.errorMessage, CoreError.timeout.userMessage)
    }

    func testOlderVoteFailureDoesNotUndoNewVote() async throws {
        let (vm, core) = await voting()
        core.enqueue("feedback.set", .failure(.timeout), delay: .milliseconds(150))
        core.enqueue("feedback.set", empty)
        let target = try XCTUnwrap(vm.results.first)
        async let first: Void = vm.vote(target, .up)
        try await Task.sleep(for: .milliseconds(20))
        await vm.vote(target, .down)
        await first
        XCTAssertEqual(vm.results.first?.vote, .down)
    }

    func testSubmitClearsErrorBeforeResponse() async throws {
        let core = FakeCore()
        core.responses["search"] = .failure(.timeout)
        let vm = SearchViewModel(core: core)
        vm.query = "rust"
        await vm.submit()
        core.enqueue("search", response([]), delay: .milliseconds(150))
        async let search: Void = vm.submit()
        try await Task.sleep(for: .milliseconds(20))
        XCTAssertTrue(vm.isSearching)
        XCTAssertNil(vm.errorMessage)
        await search
    }

    func testVoteSendsQueryUrlVote() async throws {
        let (vm, core) = await voting()
        core.responses["feedback.set"] = empty
        vm.query = "something else typed later"
        await vm.vote(vm.results[0], .up)
        let up: NSDictionary = ["query": "rust", "url": "https://a.com/", "vote": "up"]
        XCTAssertEqual(try params(core), up)
        XCTAssertEqual(vm.results.first?.vote, .up)
        await vm.vote(vm.results[0], nil)
        let cleared = try params(core)
        XCTAssertTrue(cleared["vote"] is NSNull)
        XCTAssertEqual(cleared["query"] as? String, "rust")
        XCTAssertNil(vm.results.first?.vote)
        let raw = String(decoding: try XCTUnwrap(core.calls.last).params, as: UTF8.self)
        XCTAssertTrue(raw.contains(#""vote":null"#), raw)
    }

    func testSuggestionsFromHistoryPrefix() async throws {
        let core = FakeCore()
        core.responses["history.list"] = .success(Data(
            #"[{"query":"rust","mode":"hybrid","at":1},{"query":"ruby","mode":"live","at":2}]"#.utf8))
        let vm = SearchViewModel(core: core)
        vm.query = "ru"
        await vm.updateSuggestions()
        XCTAssertEqual(core.calls.last?.method, "history.list")
        let expected: NSDictionary = ["prefix": "ru", "limit": 8]
        XCTAssertEqual(try params(core), expected)
        XCTAssertEqual(vm.suggestions, ["rust", "ruby"])
    }

    func testSuggestionsEmptyForEmptyQuery() async {
        let core = FakeCore()
        let vm = SearchViewModel(core: core)
        vm.query = "ru"
        core.responses["history.list"] = .success(Data(#"[{"query":"rust","mode":"hybrid","at":1}]"#.utf8))
        await vm.updateSuggestions()
        XCTAssertEqual(vm.suggestions, ["rust"])
        vm.query = "  "
        await vm.updateSuggestions()
        XCTAssertEqual(vm.suggestions, [])
        XCTAssertEqual(core.calls.count, 1)
    }

    func testSuggestionFailureClearsSilently() async {
        let core = FakeCore()
        core.responses["history.list"] = .success(Data(#"[{"query":"rust","mode":"hybrid","at":1}]"#.utf8))
        let vm = SearchViewModel(core: core)
        vm.query = "ru"
        await vm.updateSuggestions()
        core.responses["history.list"] = .failure(.unavailable)
        await vm.updateSuggestions()
        XCTAssertEqual(vm.suggestions, [])
        XCTAssertNil(vm.errorMessage)
    }
}
