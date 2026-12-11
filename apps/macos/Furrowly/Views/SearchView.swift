import Combine
import Foundation
import FurrowlyKit
import SwiftUI

extension Notification.Name {
    /// Posted by the ⌘L menu command so an open search window focuses its field.
    static let furrowlyFocusSearch = Notification.Name("dev.furrowly.focusSearch")
}

struct SearchView: View {
    @Bindable var model: SearchViewModel
    @Environment(AppModel.self) private var appModel: AppModel?
    @Environment(\.openWindow) private var openWindow
    @Environment(\.openURL) private var openURL
    @FocusState private var searchFocused: Bool
    /// Keyboard focus is on the result list (not the field); `selectedIndex` is the highlighted card.
    @FocusState private var resultsFocused: Bool
    @State private var selectedIndex: Int?
    @State private var hasSearched = false
    @Namespace private var scopeSpace
    @Environment(\.colorScheme) private var scheme

    init(model: SearchViewModel) {
        self.model = model
    }

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    hero
                    content
                }
                .padding(.horizontal, 26)
                .padding(.top, compact ? 19 : 60)
                .padding(.bottom, 20)
                .frame(maxWidth: .infinity, alignment: .leading)
                .nebulaMotion(compact, Nebula.Motion.slow)
                .nebulaScrollEnd()
            }
            .nebulaScrollFade()
            .frame(minWidth: 560, minHeight: 400)
            .onChange(of: selectedIndex) { _, index in
                guard let index, model.results.indices.contains(index) else { return }
                proxy.scrollTo(index, anchor: .center)
                AccessibilityNotification.Announcement("Result \(index + 1) of \(model.results.count)").post()
            }
        }
        .onAppear {
            searchFocused = true
            appModel?.searchMode = model.mode
            consumePendingRoute()
            StartupProbe.reportOnceAndExit()
        }
        .task { await model.loadRecent() }
        .onChange(of: model.isSearching) { _, searching in
            if searching { hasSearched = true }
        }
        .onChange(of: model.mode) { _, mode in
            appModel?.searchMode = mode
        }
        .onChange(of: model.results) { _, _ in
            selectedIndex = nil
        }
        .onChange(of: appModel?.pendingRoute) { _, _ in
            consumePendingRoute()
        }
        .onReceive(NotificationCenter.default.publisher(for: .furrowlyFocusSearch)) { _ in
            searchFocused = true
        }
    }

    // MARK: result keyboard navigation

    /// Down from the field enters the list; Up from the first result returns to the field.
    private func moveSelection(_ step: Int) -> KeyPress.Result {
        let count = model.results.count
        guard count > 0 else { return .ignored }
        let current = selectedIndex ?? -1
        if step < 0, current <= 0 {
            selectedIndex = nil
            resultsFocused = false
            searchFocused = true
        } else {
            selectedIndex = min(max(current + step, 0), count - 1)
            resultsFocused = true
            searchFocused = false
        }
        return .handled
    }

    /// Return opens the selected result in the browser; Space or ⌘Return opens it in the Reader.
    private func openSelected(_ press: KeyPress) -> KeyPress.Result {
        guard let index = selectedIndex, model.results.indices.contains(index),
              let url = ResultCard.webURL(model.results[index].url)
        else { return .ignored }
        if press.key == .space || press.modifiers.contains(.command) {
            openWindow(id: "reader", value: ReaderTarget(url: url, untrusted: false))
        } else {
            openURL(url)
        }
        return .handled
    }

    /// The compact heading shows once a search is under way or has results.
    private var compact: Bool {
        hasSearched || model.isSearching || !model.results.isEmpty
    }

    private func submit() {
        hasSearched = true
        Task { await model.submit() }
    }

    /// Takes a route set by `onOpenURL` or an App Intent and does only what that route names.
    private func consumePendingRoute() {
        guard let appModel, let route = appModel.pendingRoute else { return }
        let source = appModel.pendingSource
        appModel.pendingRoute = nil
        appModel.pendingSource = .url
        switch route {
        case .search(let query):
            searchFocused = true
            Task { await model.apply(query: query, from: source) }
        case .read(let url):
            openWindow(id: "reader", value: ReaderTarget(url: url, untrusted: source == .url))
        }
    }

    // MARK: hero

    /// The title and subtitle sit straight on the backdrop; only the search field and scope are glass.
    private var hero: some View {
        VStack(alignment: .leading, spacing: 16) {
            VStack(alignment: .leading, spacing: compact ? 6 : 11) {
                NebulaEyebrow(text: compact ? "LOCAL WEB INDEX" : "PRIVATE BY DEFAULT  /  ON-DEVICE INDEX")
                if compact {
                    Text("Search")
                        .font(Nebula.display(45))
                        .tracking(-1.5)
                        .foregroundStyle(Nebula.text)
                        .accessibilityAddTraits(.isHeader)
                        .transition(.opacity)
                } else {
                    Text("Your corner of the web.")
                        .font(Nebula.display(54))
                        .tracking(-1.15)
                        .foregroundStyle(Nebula.text)
                        .minimumScaleFactor(0.6)
                        .lineLimit(2)
                        .accessibilityAddTraits(.isHeader)
                }
                Text("Search the pages you and your agents have read. Your local queries stay on this device.")
                    .font(Nebula.body(16, .regular))
                    .foregroundStyle(Nebula.mutedStrong)
                    .transition(.opacity)
            }
            searchField
            scope
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(alignment: .topTrailing) {
            Image("FurrowContour")
                .resizable()
                .frame(width: 340, height: 102)
                .padding(.trailing, 24)
                .padding(.top, 9)
                .opacity(0.9)
                .accessibilityHidden(true)
        }
        // Lifts the search field's recent-queries popover above the content that follows the hero.
        .zIndex(1)
    }

    private var searchField: some View {
        HStack(spacing: 12) {
            Image(systemName: "magnifyingglass")
                .font(.system(size: 17, weight: .medium))
                .foregroundStyle(Nebula.accent)
                .accessibilityHidden(true)
            TextField("Search your saved pages", text: $model.query)
                .textFieldStyle(.plain)
                .font(Nebula.body(16, .medium))
                .foregroundStyle(Nebula.text)
                .focused($searchFocused)
                .onSubmit { submit() }
                .onKeyPress(.downArrow) { moveSelection(1) }
                .task(id: model.query) {
                    // Debounce lives here: each keystroke cancels the previous wait and its fetch.
                    do { try await Task.sleep(for: .milliseconds(150)) } catch { return }
                    await model.updateSuggestions()
                }
            if model.isSearching {
                ProgressView()
                    .controlSize(.small)
            }
            if !model.query.isEmpty {
                Button {
                    model.query = ""
                    searchFocused = true
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .font(.system(size: 15))
                        .foregroundStyle(Nebula.mutedStrong)
                }
                .buttonStyle(.plain)
                .nebulaFocusRing()
                .help("Clear search")
                .accessibilityLabel("Clear search")
            }
            Button("Search") { submit() }
                .buttonStyle(NebulaPrimaryButtonStyle())
                .nebulaFocusRing()
                .keyboardShortcut(.return, modifiers: [])
                .disabled(model.query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
        }
        .padding(.leading, 20)
        .padding(.trailing, 6)
        .frame(height: 56)
        // A pill: frosted glass with a top highlight and a faint lift, flat when Reduce Transparency is on.
        .nebulaGlass(radius: 28, fill: 0.72, raised: true, style: .frosted)
        .overlay(alignment: .top) {
            if searchFocused, model.query.isEmpty, !model.recent.isEmpty {
                recentMenu
                    .offset(y: 64)
                    .transition(.opacity)
                    .zIndex(1)
            }
        }
        .zIndex(1)
    }

    /// Up to five recent queries under the field while it is focused and empty.
    private var recentMenu: some View {
        VStack(alignment: .leading, spacing: 2) {
            ForEach(model.recent.prefix(5), id: \.self) { item in
                Button {
                    model.query = item
                    submit()
                } label: {
                    HStack(spacing: 8) {
                        Image(systemName: "clock")
                            .font(.system(size: 12))
                            .accessibilityHidden(true)
                        Text(verbatim: item)
                            .font(Nebula.body(13, .medium))
                            .lineLimit(1)
                        Spacer(minLength: 0)
                    }
                    .foregroundStyle(Nebula.text)
                    .padding(.horizontal, 10)
                    .frame(height: 34)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .nebulaFocusRing(radius: 8)
            }
        }
        .padding(6)
        .frame(maxWidth: .infinity, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius12, fill: 0.9, raised: true)
    }

    /// Local, All, Web and Saved only: the four search modes. The selected one gets an orange outline on a tinted fill.
    private var scope: some View {
        HStack(spacing: 2) {
            ForEach(Self.scopes, id: \.mode) { item in
                let selected = model.mode == item.mode
                Button {
                    withAnimation(Nebula.Motion.standard) { model.mode = item.mode }
                } label: {
                    HStack(spacing: 7) {
                        Image(systemName: item.symbol)
                            .font(.system(size: 13, weight: .medium))
                            .foregroundStyle(selected ? Nebula.accent : Nebula.mutedStrong)
                            .accessibilityHidden(true)
                        Text(verbatim: item.title)
                            .font(Nebula.body(13, selected ? .semibold : .medium))
                    }
                    .foregroundStyle(selected ? Nebula.text : Nebula.mutedStrong)
                    .padding(.horizontal, 14)
                    .frame(height: 44)
                    .background {
                        if selected {
                            RoundedRectangle(cornerRadius: 9, style: .continuous)
                                .fill(Nebula.tint)
                                .overlay(
                                    RoundedRectangle(cornerRadius: 9, style: .continuous)
                                        .strokeBorder(Nebula.accent, lineWidth: 1)
                                )
                                // Dark mode reads the outline as light: a faint orange glow lifts the selected segment.
                                .shadow(color: scheme == .dark ? Nebula.accent.opacity(0.35) : .clear, radius: 6)
                                .matchedGeometryEffect(id: "scope", in: scopeSpace)
                        }
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .nebulaFocusRing()
                .help(item.help ?? "")
                .accessibilityAddTraits(selected ? .isSelected : [])
            }
        }
        .padding(3)
        .nebulaGlass(radius: Nebula.radius12, fill: 0.85)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Search scope")
    }

    private static let scopes: [(mode: SearchMode, title: String, symbol: String, help: String?)] = [
        (.local, "Local", "laptopcomputer", nil), (.hybrid, "All", "square.3.layers.3d", nil),
        (.live, "Web", "globe", nil),
        (.offline, "Saved only", "tray", "Search only pages already saved on this device. No network."),
    ]

    // MARK: content

    /// Which block `content` shows, so a change of block can cross-fade.
    private var contentKey: String {
        if model.isSearching, model.results.isEmpty { return "loading" }
        if model.errorMessage != nil, model.results.isEmpty { return "error" }
        if model.results.isEmpty, hasSearched { return model.mode == .offline ? "offline" : "empty" }
        return model.results.isEmpty ? "threads" : "results"
    }

    private var content: some View {
        stateContent
            .transition(.opacity.combined(with: .offset(y: 6)))
            .id(contentKey)
            .nebulaMotion(contentKey)
    }

    @ViewBuilder private var stateContent: some View {
        if model.isSearching, model.results.isEmpty {
            SearchStateCard(
                kind: .loading, title: "Searching your index",
                message: "Matching \u{201C}\(model.query)\u{201D} against saved titles and passages.",
                status: "\(Labels.modeTitle(model.mode)) · Search in progress")
        } else if let errorMessage = model.errorMessage, model.results.isEmpty {
            SearchStateCard(
                kind: .error, title: "Couldn\u{2019}t run this search",
                message: errorMessage,
                status: "Query retained", actionTitle: "Retry search", action: submit)
        } else if model.results.isEmpty, hasSearched {
            if model.mode == .offline {
                SearchStateCard(
                    kind: .offline, title: "Searching saved pages",
                    message: "Saved pages are still searchable. Live web results aren\u{2019}t available in this mode.",
                    status: "Web scope unavailable", actionTitle: "Search locally",
                    action: { model.mode = .local; submit() })
            } else {
                SearchStateCard(
                    kind: .empty, title: "No matching pages",
                    message: "No saved pages match \u{201C}\(model.query)\u{201D}. Try a shorter query.",
                    status: "\(Labels.modeTitle(model.mode)) scope", actionTitle: "Clear search",
                    action: { model.query = ""; hasSearched = false; searchFocused = true })
            }
        } else if model.results.isEmpty {
            threads
        } else {
            resultList
        }
    }

    /// Recent queries, or history matches while the user types.
    @ViewBuilder private var threads: some View {
        let items = model.suggestions.isEmpty ? model.recent : model.suggestions
        if !items.isEmpty {
            VStack(alignment: .leading, spacing: 9) {
                NebulaEyebrow(text: model.suggestions.isEmpty ? "CONTINUE A RESEARCH THREAD" : "FROM YOUR HISTORY")
                HStack(spacing: 8) {
                    ForEach(items, id: \.self) { item in
                        Button {
                            model.query = item
                            searchFocused = true
                            submit()
                        } label: {
                            Text(verbatim: item)
                                .font(Nebula.body(13, .semibold))
                                .foregroundStyle(Nebula.text)
                                .padding(.horizontal, 14)
                                .frame(height: 44)
                                .nebulaGlass(radius: Nebula.radius12, fill: 0.85)
                        }
                        .buttonStyle(.plain)
                        .nebulaFocusRing()
                    }
                }
            }
            .padding(.top, 18)
        }
    }

    private var resultList: some View {
        VStack(alignment: .leading, spacing: 12) {
            if !model.notices.isEmpty {
                SearchStateCard(
                    kind: .degraded, title: "Some results are limited",
                    message: model.notices.joined(separator: " "),
                    status: Labels.modeTitle(model.mode))
            }
            HStack {
                Text("\(model.results.count) \(model.results.count == 1 ? "result" : "results")\(model.mode == .local ? " in your index" : "")")
                    .font(Nebula.body(13, .semibold))
                Spacer()
                Text("Sorted by relevance")
                    .font(Nebula.body(12, .regular))
            }
            .foregroundStyle(Nebula.mutedStrong)
            ForEach(Array(model.results.enumerated()), id: \.element.url) { index, result in
                ResultCard(
                    result: result,
                    now: .now,
                    highlight: model.query.split(separator: " ").map(String.init),
                    selected: selectedIndex == index,
                    onVote: { vote in Task { await model.vote(result, vote) } },
                    onRead: {
                        if let url = ResultCard.webURL(result.url) {
                            openWindow(id: "reader", value: ReaderTarget(url: url, untrusted: false))
                        }
                    }
                )
                .id(index)
                .nebulaAppear(delay: min(Double(index) * 0.04, 0.2))
            }
        }
        .focusable()
        .focusEffectDisabled()
        .focused($resultsFocused)
        .onKeyPress(.downArrow) { moveSelection(1) }
        .onKeyPress(.upArrow) { moveSelection(-1) }
        .onKeyPress(keys: [.return, .space]) { openSelected($0) }
    }
}

#Preview("Search") {
    SearchPreview()
}

@MainActor
private struct SearchPreview: View {
    @State private var model = SearchViewModel(core: PreviewCore())

    var body: some View {
        ZStack {
            NebulaBackground()
            SearchView(model: model)
        }
        .frame(width: 860, height: 620)
        .task {
                model.query = "rust"
                await model.submit()
            }
    }
}

/// Answers the calls the search screen makes with the fixture-shaped sample data.
private struct PreviewCore: CoreAPI {
    var state: AsyncStream<ConnectionState> {
        AsyncStream { continuation in
            continuation.yield(.connected(capabilities: []))
            continuation.finish()
        }
    }

    func call<P: Encodable & Sendable, R: Decodable & Sendable>(_ method: String, _ params: P) async throws -> R {
        switch method {
        case "search":
            return try CoreCoding.decoder().decode(R.self, from: SearchSampleData.responseJSON)
        case "history.list":
            return try CoreCoding.decoder().decode(R.self, from: Data(#"[{"query":"sqlite bm25 ranking","mode":"hybrid","at":1764806400},{"query":"local-first architecture","mode":"hybrid","at":1764720000},{"query":"WebKit storage policy","mode":"hybrid","at":1764633600}]"#.utf8))
        default:
            throw CoreError.protocolError("Unexpected preview call: \(method)")
        }
    }
}
