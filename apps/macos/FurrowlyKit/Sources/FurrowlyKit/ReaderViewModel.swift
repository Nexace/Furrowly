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

    @ObservationIgnored private let core: any CoreAPI
    @ObservationIgnored private let url: URL
    @ObservationIgnored private let offline: Bool
    @ObservationIgnored private var loadToken = 0

    /// Core error code for "the page is not in the index".
    private static let notCachedCode = -32003

    public init(core: any CoreAPI, url: URL, offline: Bool) {
        self.core = core
        self.url = url
        self.offline = offline
    }

    /// True when the core cut the page at its size limit, so the view can say so.
    public var isTruncated: Bool { page?.truncated ?? false }

    /// Fetches the page (cache only when offline) and indexes it. A newer call supersedes an older one.
    public func load() async {
        loadToken += 1
        let token = loadToken
        isLoading = true
        errorMessage = nil
        let params = PageParams(url: url.absoluteString, cacheOnly: offline, index: true, format: .markdown)
        do {
            let result: PageDTO = try await core.call("page.get", params)
            // Parsing costs real time on a big page; keep it off the main actor.
            let markdown = result.markdown
            let parsed = await Task.detached { MarkdownBlocks.parse(markdown) }.value
            guard token == loadToken else { return }
            page = result
            blocks = parsed
        } catch {
            guard token == loadToken, !(error is CancellationError) else { return }
            if offline, case CoreError.rpc(let code, _) = error, code == Self.notCachedCode {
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

    /// Newlines and other control characters would break the export header, so they become spaces.
    private static func oneLine(_ text: String) -> String {
        String(text.unicodeScalars.map { $0.properties.generalCategory == .control ? " " : Character($0) })
            .trimmingCharacters(in: .whitespaces)
    }

    private static func safeName(_ text: String) -> String {
        let hostile: Set<Character> = ["/", "\\", ":", "?", "*", "\"", "<", ">", "|"]
        let mapped = text.trimmingCharacters(in: .whitespacesAndNewlines).map { c -> Character in
            hostile.contains(c) || c.unicodeScalars.contains(where: { $0.properties.generalCategory == .control }) ? "-" : c
        }
        // No leading dots: a hidden file or "..".
        let trimmed = String(mapped).drop(while: { $0 == "." }).prefix(80)
        return String(trimmed)
    }
}
