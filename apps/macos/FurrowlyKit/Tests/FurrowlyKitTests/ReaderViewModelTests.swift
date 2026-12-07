import XCTest
#if canImport(AppKit)
import AppKit
#endif
@testable import FurrowlyKit

@MainActor
final class ReaderViewModelTests: XCTestCase {
    private let url = URL(string: "https://a.com/x")!

    private func page(title: String = "Title", markdown: String = "# Hi\n\nBody", truncated: Bool = false,
                      fetchedAt: Int64 = 1_773_309_600, url: String = "https://a.com/x") -> Result<Data, CoreError> {
        let object: [String: Any] = [
            "url": url, "title": title, "markdown": markdown, "html": "<h1>Hi</h1>", "fetched_at": fetchedAt,
            "source": "cache", "indexed": ["outcome": "indexed"], "truncated": truncated,
        ]
        return .success(try! JSONSerialization.data(withJSONObject: object))
    }

    private func loaded(_ result: Result<Data, CoreError>, offline: Bool = false) async -> (ReaderViewModel, FakeCore) {
        let core = FakeCore()
        core.responses["page.get"] = result
        let vm = ReaderViewModel(core: core, url: url, offline: offline)
        await vm.load()
        return (vm, core)
    }

    private func params(_ core: FakeCore) throws -> NSDictionary {
        try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(core.calls.last).params) as? NSDictionary)
    }

    func testLoadRequestsMarkdownAndIndexes() async throws {
        let (vm, core) = await loaded(page())
        XCTAssertEqual(core.calls.last?.method, "page.get")
        let expected: NSDictionary = ["url": "https://a.com/x", "cache_only": false, "index": true, "format": "markdown"]
        XCTAssertEqual(try params(core), expected)
        XCTAssertEqual(vm.page?.title, "Title")
        XCTAssertEqual(vm.blocks.count, 2)
        XCTAssertFalse(vm.isLoading)
        XCTAssertNil(vm.errorMessage)
        XCTAssertFalse(vm.isTruncated)
    }

    func testUntrustedProbeIsCacheOnlyAndDoesNotIndex() async throws {
        let core = FakeCore()
        core.responses["page.get"] = page()
        let vm = ReaderViewModel(core: core, url: url, offline: false, untrusted: true)
        await vm.load()
        let expected: NSDictionary = ["url": "https://a.com/x", "cache_only": true, "index": false, "format": "markdown"]
        XCTAssertEqual(try params(core), expected)
        XCTAssertEqual(vm.page?.title, "Title")
        XCTAssertFalse(vm.needsFetchConfirmation)
    }

    func testUntrustedNotCachedAsksBeforeFetching() async throws {
        let core = FakeCore()
        core.responses["page.get"] = .failure(.rpc(code: -32003, message: "not cached"))
        let vm = ReaderViewModel(core: core, url: url, offline: false, untrusted: true)
        await vm.load()
        XCTAssertTrue(vm.needsFetchConfirmation)
        XCTAssertNil(vm.errorMessage)
        XCTAssertNil(vm.page)
        XCTAssertEqual(vm.targetAddress, "https://a.com/x")
        XCTAssertEqual(core.calls.count, 1)

        core.responses["page.get"] = page()
        await vm.confirmFetch()
        XCTAssertFalse(vm.needsFetchConfirmation)
        XCTAssertEqual(core.calls.count, 2)
        let expected: NSDictionary = ["url": "https://a.com/x", "cache_only": false, "index": true, "format": "markdown"]
        XCTAssertEqual(try params(core), expected)
        XCTAssertEqual(vm.page?.title, "Title")
    }

    func testUntrustedOfflineNeverFetchesEvenAfterConfirm() async throws {
        let core = FakeCore()
        core.responses["page.get"] = .failure(.rpc(code: -32003, message: "not cached"))
        let vm = ReaderViewModel(core: core, url: url, offline: true, untrusted: true)
        await vm.load()
        XCTAssertFalse(vm.needsFetchConfirmation)
        XCTAssertEqual(vm.errorMessage, "This page isn't in your index. Turn off Offline to fetch it.")
        await vm.confirmFetch()
        XCTAssertEqual(try params(core)["cache_only"] as? Bool, true)
    }

    func testOfflineUsesCacheOnly() async throws {
        let (_, core) = await loaded(page(), offline: true)
        XCTAssertEqual(try params(core)["cache_only"] as? Bool, true)
    }

    func testNotCachedOfflineMessage() async {
        let (vm, _) = await loaded(.failure(.rpc(code: -32003, message: "the page is not in the index")), offline: true)
        XCTAssertEqual(vm.errorMessage, "This page isn't in your index. Turn off Offline to fetch it.")
        XCTAssertNil(vm.page)
        XCTAssertFalse(vm.isLoading)
    }

    func testNotCachedOnlineUsesGenericMessage() async {
        let err = CoreError.rpc(code: -32003, message: "nope")
        let (vm, _) = await loaded(.failure(err), offline: false)
        XCTAssertEqual(vm.errorMessage, err.userMessage)
    }

    func testOtherErrorsUseUserMessage() async {
        let (vm, _) = await loaded(.failure(.unavailable))
        XCTAssertEqual(vm.errorMessage, CoreError.unavailable.userMessage)
    }

    func testTruncatedFlag() async {
        let (vm, _) = await loaded(page(truncated: true))
        XCTAssertTrue(vm.isTruncated)
    }

    func testHostileMarkdownIsParsedSafely() async {
        let (vm, _) = await loaded(page(markdown: "[x](javascript:alert(1)) ![i](https://evil/p.png)"))
        XCTAssertEqual(vm.blocks, [.paragraph(AttributedString("x i"))])
    }

    func testSupersededLoadIsIgnored() async throws {
        let core = FakeCore()
        core.enqueue("page.get", page(title: "Slow"), delay: .milliseconds(300))
        core.enqueue("page.get", page(title: "Fast"))
        let vm = ReaderViewModel(core: core, url: url, offline: false)
        async let first: Void = vm.load()
        try await Task.sleep(for: .milliseconds(50))
        await vm.load()
        await first
        XCTAssertEqual(vm.page?.title, "Fast")
        XCTAssertFalse(vm.isLoading)
    }

    func testExportIncludesSourceAndDate() async {
        let (vm, _) = await loaded(page(markdown: "# Hi\n\nBody"))
        XCTAssertEqual(vm.exportText(), "# Title\n\nSource: https://a.com/x\nRetrieved: 2026-03-12T10:00:00Z\n\n# Hi\n\nBody")
    }

    func testExportWithoutPageIsEmpty() {
        XCTAssertEqual(ReaderViewModel(core: FakeCore(), url: url, offline: false).exportText(), "")
    }

    func testExportTitleCannotInjectLines() async {
        let (vm, _) = await loaded(page(title: "A\n\nSource: evil\r\nB"))
        XCTAssertTrue(vm.exportText().hasPrefix("# A  Source: evil  B\n\nSource: https://a.com/x\n"), vm.exportText())
    }

    func testSuggestedFilenameIsSafe() async {
        var (vm, _) = await loaded(page(title: "A/B: C?"))
        XCTAssertEqual(vm.suggestedFilename, "A-B- C-.md")
        (vm, _) = await loaded(page(title: ""))
        XCTAssertEqual(vm.suggestedFilename, "a.com.md")
        (vm, _) = await loaded(page(title: "  ..hidden\u{0}\n  "))
        XCTAssertEqual(vm.suggestedFilename, "hidden--.md")
        (vm, _) = await loaded(page(title: String(repeating: "x", count: 200)))
        XCTAssertEqual(vm.suggestedFilename, String(repeating: "x", count: 80) + ".md")
        (vm, _) = await loaded(page(title: "..."))
        XCTAssertEqual(vm.suggestedFilename, "a.com.md")
    }

    func testFormatCharactersAreStrippedFromTitleAndFilename() async {
        let (vm, _) = await loaded(page(title: "A\u{202E}B\u{200B}C\u{2066}D"))
        XCTAssertEqual(vm.suggestedFilename, "ABCD.md")
        XCTAssertTrue(vm.exportText().hasPrefix("# ABCD\n\n"))
    }

    func testFilenameTrimsAfterCapAndCapsBytes() async {
        var (vm, _) = await loaded(page(title: String(repeating: "x", count: 79) + " . tail"))
        XCTAssertEqual(vm.suggestedFilename, String(repeating: "x", count: 79) + ".md")
        (vm, _) = await loaded(page(title: String(repeating: "😀", count: 80)))
        XCTAssertLessThanOrEqual(vm.suggestedFilename.utf8.count, 200 + 3)
        XCTAssertTrue(vm.suggestedFilename.hasSuffix("😀.md"))
        (vm, _) = await loaded(page(title: String(repeating: "é\u{0301}\u{0302}\u{0303}\u{0304}", count: 80)))
        XCTAssertLessThanOrEqual(vm.suggestedFilename.utf8.count, 200 + 3)
    }

    func testCancelledLoadClearsIsLoading() async throws {
        let core = FakeCore()
        core.enqueue("page.get", page(), delay: .seconds(5))
        let vm = ReaderViewModel(core: core, url: url, offline: false)
        let task = Task { await vm.load() }
        try await Task.sleep(for: .milliseconds(50))
        XCTAssertTrue(vm.isLoading)
        task.cancel()
        await task.value
        XCTAssertFalse(vm.isLoading)
        XCTAssertNil(vm.errorMessage)
    }

    func testSuggestedFilenameBeforeLoadUsesHost() {
        XCTAssertEqual(ReaderViewModel(core: FakeCore(), url: url, offline: false).suggestedFilename, "a.com.md")
    }

    #if canImport(AppKit)
    func testCopyMarkdownCopiesMarkdownOnly() async throws {
        let (vm, _) = await loaded(page(markdown: "# Hi\n\nBody"))
        let board = NSPasteboard(name: NSPasteboard.Name("furrowly-test-\(UUID().uuidString)"))
        defer { board.releaseGlobally() }
        vm.copyMarkdown(to: board)
        XCTAssertEqual(board.string(forType: .string), "# Hi\n\nBody")
        XCTAssertNil(board.string(forType: .html))
    }
    #endif
}
