import Foundation
import Observation
#if canImport(AppKit)
import AppKit
#endif

/// State and actions behind the reader screen.
///
/// `PageDTO.title` and `markdown` are untrusted page content. This type never interprets them beyond
/// `MarkdownBlocks.parse`; views must draw the title as plain text.
@MainActor
@Observable
public final class ReaderViewModel {
    public private(set) var page: PageDTO?
    public private(set) var blocks: [MDBlock] = []
    public private(set) var errorMessage: String?
    public private(set) var isLoading = false
    /// True when the page is not cached and was opened from an untrusted link: the view must ask before fetching.
    public private(set) var needsFetchConfirmation = false

    @ObservationIgnored private let core: any CoreAPI
    @ObservationIgnored private let url: URL
    @ObservationIgnored private let offline: Bool
    @ObservationIgnored private let untrusted: Bool
    @ObservationIgnored private var confirmed = false
    @ObservationIgnored private var loadToken = 0
    @ObservationIgnored private var loadTask: Task<Void, Never>?

    /// Core error code for "the page is not in the index".
    private static let notCachedCode = -32003

    /// `untrusted` means a `furrowly://` link opened this page: it reads the cache only, until `confirmFetch()`.
    public init(core: any CoreAPI, url: URL, offline: Bool, untrusted: Bool = false) {
        self.core = core
        self.url = url
        self.offline = offline
        self.untrusted = untrusted
    }

    /// The full address the confirmation shows, so the user sees what would be fetched.
    public var targetAddress: String { url.absoluteString }

    /// The user clicked "Fetch and save": the one action that lets an untrusted link fetch and index.
    public func confirmFetch() async {
        confirmed = true
        needsFetchConfirmation = false
        await load()
    }

    /// True when the core cut the page at its size limit, so the view can say so.
    public var isTruncated: Bool { page?.truncated ?? false }

    /// Fetches the page (cache only when offline) and indexes it. A newer call cancels and supersedes an older one.
    public func load() async {
        loadToken += 1
        let token = loadToken
        loadTask?.cancel()
        isLoading = true
        errorMessage = nil
        let task = Task { await self.run(token: token) }
        loadTask = task
        await withTaskCancellationHandler { await task.value } onCancel: { task.cancel() }
    }

    private func run(token: Int) async {
        let probe = untrusted && !confirmed
        let params = PageParams(url: url.absoluteString, cacheOnly: offline || probe, index: !probe, format: .markdown)
        do {
            let result: PageDTO = try await core.call("page.get", params)
            // Parsing costs real time on a big page; keep it off the main actor, and stop it when superseded.
            let markdown = result.markdown
            let parse = Task.detached { MarkdownBlocks.parse(markdown) }
            let parsed = await withTaskCancellationHandler { await parse.value } onCancel: { parse.cancel() }
            guard token == loadToken else { return }
            if Task.isCancelled { isLoading = false; return }
            page = result
            blocks = parsed
        } catch {
            guard token == loadToken else { return }
            if error is CancellationError {
                isLoading = false
                return
            }
            if case CoreError.rpc(let code, _) = error, code == Self.notCachedCode, probe, !offline {
                needsFetchConfirmation = true
            } else if offline, case CoreError.rpc(let code, _) = error, code == Self.notCachedCode {
                errorMessage = "This page isn't in your index. Turn off Offline to fetch it."
            } else {
                errorMessage = (error as? CoreError)?.userMessage ?? "Something went wrong."
            }
        }
        isLoading = false
    }

    /// The page as a Markdown file: title, source, retrieval time (UTC), then the page's own Markdown.
    public func exportText() -> String {
        guard let page else { return "" }
        let retrieved = Date(timeIntervalSince1970: TimeInterval(page.fetchedAt))
            .formatted(.iso8601.year().month().day().time(includingFractionalSeconds: false).timeZone(separator: .omitted))
        let title = Self.oneLine(page.title)
        return "# \(title)\n\nSource: \(page.url)\nRetrieved: \(retrieved)\n\n\(page.markdown)"
    }

    /// A file name for `exportText()`: the title (or the host) with path-hostile characters replaced, at most 80 characters.
    public var suggestedFilename: String {
        let fallback = url.host ?? "page"
        let base = Self.safeName(page?.title ?? "")
        return (base.isEmpty ? Self.safeName(fallback) : base) + ".md"
    }

    #if canImport(AppKit)
    /// Copies the page's Markdown (not its HTML) to the pasteboard.
    public func copyMarkdown(to pasteboard: NSPasteboard = .general) {
        guard let page else { return }
        pasteboard.clearContents()
        pasteboard.setString(page.markdown, forType: .string)
    }
    #endif

    /// Control characters would break the export header, so they become spaces; format characters
    /// (bidi overrides, zero-width) are removed.
    private static func oneLine(_ text: String) -> String {
        var out = String.UnicodeScalarView()
        for scalar in text.unicodeScalars {
            switch scalar.properties.generalCategory {
            case .control: out.append(" ")
            case .format: continue
            default: out.append(scalar)
            }
        }
        return String(out).trimmingCharacters(in: .whitespaces)
    }

    /// Longest file name, before ".md", in UTF-8 bytes.
    private static let maxNameBytes = 200

    private static func safeName(_ text: String) -> String {
        let hostile: Set<Character> = ["/", "\\", ":", "?", "*", "\"", "<", ">", "|"]
        var mapped = ""
        for c in text {
            let cats = c.unicodeScalars.map(\.properties.generalCategory)
            if hostile.contains(c) || cats.contains(.control) { mapped.append("-") }
            else if cats.allSatisfy({ $0 == .format }) { continue }
            else { mapped.append(c) }
        }
        // No leading space or dot (hidden file, ".."); trim again after the caps so no trailing space or dot is left.
        var name = Substring(mapped.drop(while: { $0 == "." || $0.isWhitespace }).prefix(80))
        while name.utf8.count > maxNameBytes { name = name.dropLast() }
        while let last = name.last, last == "." || last.isWhitespace { name = name.dropLast() }
        return String(name)
    }
}
