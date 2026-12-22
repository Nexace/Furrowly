import AppKit
import Foundation
import FurrowlyKit
import SwiftUI
import UniformTypeIdentifiers

/// The page reader. Page strings are untrusted: they are always drawn with `Text(verbatim:)` and links open
/// only for http, https and mailto.
struct ReaderView: View {
    let model: ReaderViewModel
    var onBack: (() -> Void)? = nil
    /// The window opened in Offline mode: only saved pages can load.
    var offline = false

    @Environment(\.openURL) private var openURL
    @Environment(\.dismiss) private var dismiss
    @State private var isExporting = false
    @State private var exportError: String?

    init(model: ReaderViewModel, onBack: (() -> Void)? = nil, offline: Bool = false) {
        self.model = model
        self.onBack = onBack
        self.offline = offline
    }

    var body: some View {
        let now = Date()
        return ZStack {
            NebulaBackground()
            VStack(alignment: .leading, spacing: 0) {
                status
                header
                if let page = model.page {
                    article(page, now: now)
                } else if model.needsFetchConfirmation {
                    fetchConfirmation
                } else if let error = model.errorMessage {
                    errorState(error)
                } else {
                    ProgressView("Loading…")
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
        }
        .frame(minWidth: 360, minHeight: 400)
        .task { await model.load() }
        .toolbar {
            ToolbarItemGroup(placement: .primaryAction) {
                Button("Copy Markdown") { model.copyMarkdown() }
                    .keyboardShortcut("c", modifiers: [.command, .shift])
                    .help("Copy this page's Markdown to the clipboard")
                    .disabled(model.page == nil)
                Button("Export…") { isExporting = true }
                    .keyboardShortcut("e", modifiers: .command)
                    .help("Save this page as a Markdown file")
                    .disabled(model.page == nil)
            }
        }
        .fileExporter(
            isPresented: $isExporting,
            document: MarkdownDocument(text: model.exportText()),
            contentType: .plainText,
            defaultFilename: model.suggestedFilename
        ) { result in
            if case .failure(let error) = result {
                exportError = error.localizedDescription
            }
        }
        .alert(
            "Couldn\u{2019}t save the file",
            isPresented: Binding(
                get: { exportError != nil },
                set: { if !$0 { exportError = nil } }
            )
        ) {
            Button("OK", role: .cancel) {}
        } message: {
            Text(verbatim: exportError ?? "")
        }
    }

    private var fetchConfirmation: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Fetch and save this page?")
                .font(Nebula.display(24))
                .foregroundStyle(Nebula.text)
            Text("A link asked Furrowly to open this address. It is not in your index yet.")
                .font(Nebula.body(14, .regular))
                .foregroundStyle(Nebula.mutedStrong)
            Text(verbatim: model.targetAddress)
                .font(Nebula.mono(12))
                .foregroundStyle(Nebula.text)
                .textSelection(.enabled)
                .padding(8)
                .frame(maxWidth: .infinity, alignment: .leading)
                .nebulaGlass(radius: Nebula.radius12, fill: 0.7)
            Button("Fetch and save this page") { Task { await model.confirmFetch() } }
                .buttonStyle(NebulaPrimaryButtonStyle())
                .nebulaFocusRing()
                .keyboardShortcut(.defaultAction)
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    /// No page yet and the load failed: the message, a retry and, in Offline mode, why only saved pages open.
    private func errorState(_ message: String) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("This page didn\u{2019}t open")
                .font(Nebula.display(24))
                .foregroundStyle(Nebula.text)
                .accessibilityAddTraits(.isHeader)
            Text(verbatim: message)
                .font(Nebula.body(14, .medium))
                .foregroundStyle(Nebula.dangerText)
                .textSelection(.enabled)
            Button("Try again") { Task { await model.load() } }
                .buttonStyle(NebulaPrimaryButtonStyle())
                .nebulaFocusRing()
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    @ViewBuilder private var status: some View {
        if model.page == nil, offline {
            Text("Offline mode is on. Only pages already saved can open.")
                .font(Nebula.body(13, .medium))
                .foregroundStyle(Nebula.mutedStrong)
                .padding(.horizontal, 24)
                .padding(.top, 12)
        }
        if model.isLoading || (model.page != nil && model.errorMessage != nil) {
            HStack(spacing: 8) {
                if let error = model.errorMessage, model.page != nil {
                    Text(verbatim: error)
                        .font(Nebula.body(13, .medium))
                        .foregroundStyle(Nebula.dangerText)
                        .textSelection(.enabled)
                    NebulaTextAction(title: "Retry") { Task { await model.load() } }
                }
                if model.isLoading {
                    ProgressView()
                        .controlSize(.small)
                }
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 24)
            .padding(.top, 12)
        }
    }

    /// Back to the results on the left; the original page on the right, only for http(s) pages.
    /// Pin is omitted: `ReaderViewModel` has no pin API.
    private var header: some View {
        HStack(spacing: 8) {
            NebulaTextAction(title: "Back to results") {
                if let onBack { onBack() } else { dismiss() }
            }
            .keyboardShortcut(.cancelAction)
            Spacer(minLength: 0)
            if let page = model.page, let url = Self.webURL(page.url) {
                Button("Original page") { NSWorkspace.shared.open(url) }
                    .buttonStyle(NebulaQuietButtonStyle())
                    .nebulaFocusRing()
            }
        }
        .frame(maxWidth: 760)
        .padding(.horizontal, 24)
        .padding(.top, 12)
        .frame(maxWidth: .infinity)
    }

    /// The saved copy: eyebrow, title, source line and the page body in one glass article.
    private func article(_ page: PageDTO, now: Date) -> some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                NebulaEyebrow(text: "SAVED COPY  /  \(host(page.url).uppercased())")
                Text(verbatim: page.title)
                    .font(Nebula.display(34))
                    .tracking(-0.9)
                    .foregroundStyle(Nebula.text)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .textSelection(.enabled)
                    .accessibilityAddTraits(.isHeader)
                HStack(spacing: 8) {
                    urlLine(page.url)
                    Text(verbatim: "\u{00B7} \(provenance(page, now: now))")
                        .font(Nebula.body(12, .medium))
                        .foregroundStyle(Nebula.mutedStrong)
                    if model.isTruncated {
                        NebulaPill(text: "Truncated")
                    }
                    Spacer(minLength: 0)
                }
                Divider().overlay(Nebula.line)
                content
            }
            .padding(24)
            .frame(maxWidth: 760, alignment: .leading)
            .nebulaGlass(radius: Nebula.radius24, fill: 0.7, raised: true)
            .nebulaAppear()
            .padding(24)
            .frame(maxWidth: .infinity)
            .nebulaScrollEnd()
        }
        .nebulaScrollFade()
    }

    private func host(_ string: String) -> String {
        URL(string: string)?.host ?? string
    }

    @ViewBuilder private func urlLine(_ string: String) -> some View {
        if let url = Self.webURL(string) {
            Button {
                openURL(url)
            } label: {
                Text(verbatim: string)
                    .font(Nebula.mono(11))
                    .multilineTextAlignment(.leading)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            .buttonStyle(.plain)
            .nebulaFocusRing()
            .foregroundStyle(Nebula.accentText)
            .help("Open this page in your browser")
        } else {
            Text(verbatim: string)
                .font(Nebula.mono(11))
                .foregroundStyle(Nebula.mutedStrong)
                .textSelection(.enabled)
        }
    }

    private var content: some View {
        LazyVStack(alignment: .leading, spacing: 14) {
            ForEach(Array(model.blocks.enumerated()), id: \.offset) { _, block in
                BlockView(block: block)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .textSelection(.enabled)
        .environment(\.openURL, bodyLinks)
    }

    /// Defence in depth for links inside the parsed page: only http, https and mailto reach the browser.
    private var bodyLinks: OpenURLAction {
        let openURL = self.openURL
        return OpenURLAction { url in
            guard let scheme = url.scheme?.lowercased(),
                  scheme == "http" || scheme == "https" || scheme == "mailto"
            else { return .discarded }
            openURL(url)
            return .handled
        }
    }

    private func provenance(_ page: PageDTO, now: Date) -> String {
        let retrieved = Labels.retrieval(page.fetchedAt, now: now)
        switch page.source {
        case .cache:
            return retrieved.isEmpty ? "Cached" : "Cached · \(retrieved)"
        case .live:
            return retrieved.isEmpty ? "Live · fetched" : "Live · fetched \(retrieved)"
        case .unknown(let kind):
            return kind
        }
    }

    /// The page URL opens only when its scheme is http(s), re-checked here rather than trusted from the model.
    static func webURL(_ string: String) -> URL? {
        guard let url = URL(string: string),
              let scheme = url.scheme?.lowercased(),
              scheme == "http" || scheme == "https"
        else { return nil }
        return url
    }
}

/// Exports the page's Markdown as UTF-8 plain text.
struct MarkdownDocument: FileDocument {
    static let readableContentTypes: [UTType] = [.plainText]

    var text: String

    init(text: String = "") {
        self.text = text
    }

    init(configuration: ReadConfiguration) throws {
        guard let data = configuration.file.regularFileContents else {
            throw CocoaError(.fileReadCorruptFile)
        }
        text = String(decoding: data, as: UTF8.self)
    }

    func fileWrapper(configuration: WriteConfiguration) throws -> FileWrapper {
        FileWrapper(regularFileWithContents: Data(text.utf8))
    }
}

/// The reader window's value. `untrusted` marks a page a `furrowly://` link asked for: cache only until the user confirms.
struct ReaderTarget: Hashable, Codable {
    var url: URL
    var untrusted: Bool
    var fromQuickSearch: Bool? = nil

    init(url: URL, untrusted: Bool, fromQuickSearch: Bool? = nil) {
        self.url = url
        self.untrusted = untrusted
        self.fromQuickSearch = fromQuickSearch
    }
}

/// Builds the reader state from the window's URL and the search mode that opened it.
@MainActor
struct ReaderWindow: View {
    @Environment(\.openWindow) private var openWindow
    @Environment(\.dismiss) private var dismiss
    @State private var model: ReaderViewModel
    let offline: Bool
    let fromQuickSearch: Bool

    init(url: URL, core: any CoreAPI, offline: Bool, untrusted: Bool = false, fromQuickSearch: Bool = false) {
        _model = State(initialValue: ReaderViewModel(core: core, url: url, offline: offline, untrusted: untrusted))
        self.offline = offline
        self.fromQuickSearch = fromQuickSearch
    }

    var body: some View {
        ReaderView(
            model: model,
            onBack: fromQuickSearch ? { openWindow(id: "quick"); dismiss() } : nil,
            offline: offline
        )
    }
}

#if DEBUG
/// Page-shaped sample data for previews, mirroring `crates/furrowly-api/tests/fixtures/v1/page.get.response.json`.
enum ReaderSampleData {
    static let url = URL(string: "https://example.com/articles/bread")!

    static let json = #"""
    {
      "url": "https://example.com/articles/bread",
      "title": "A perfectly normal tutorial",
      "markdown": "# A perfectly normal tutorial\n\nThis tutorial explains **how to bake** a simple loaf of bread at home with *only* flour, water, salt and yeast. The [full method](https://example.com/articles/bread) takes about three hours, most of which is waiting for the dough to rise.\n\n## Ingredients\n\n- 500 g flour\n- 320 g water\n  1. Warm the water\n  2. Add the yeast\n- 10 g salt\n\n[Claim your prize](javascript:alert('xss'))\n\n```rust\nfn main() {\n    println!(\"hello, bread\");\n}\n```\n\n> Let the dough rest until it doubles in size.\n\n---\n\nAfter the dough doubles in size, shape it, let it rest for another thirty minutes, and bake in a hot oven until the crust is deep golden brown.\n",
      "html": "<h1>A perfectly normal tutorial</h1>",
      "fetched_at": 1764806400,
      "source": "cache",
      "indexed": {
        "outcome": "indexed"
      },
      "truncated": false
    }
    """#

    static let jsonData = Data(json.utf8)
    static let page: PageDTO = try! CoreCoding.decoder().decode(PageDTO.self, from: jsonData)
}
#endif

#if DEBUG
#Preview("Reader") {
    ReaderPreview()
}

@MainActor
private struct ReaderPreview: View {
    @State private var model = ReaderViewModel(core: ReaderPreviewCore(), url: ReaderSampleData.url, offline: false)

    var body: some View {
        ReaderView(model: model)
    }
}

/// Answers `page.get` with the sample page.
private struct ReaderPreviewCore: CoreAPI {
    var state: AsyncStream<ConnectionState> {
        AsyncStream { continuation in
            continuation.yield(.connected(capabilities: []))
            continuation.finish()
        }
    }

    func call<P: Encodable & Sendable, R: Decodable & Sendable>(_ method: String, _ params: P) async throws -> R {
        switch method {
        case "page.get":
            return try CoreCoding.decoder().decode(R.self, from: ReaderSampleData.jsonData)
        default:
            throw CoreError.protocolError("Unexpected preview call: \(method)")
        }
    }
}
#endif
