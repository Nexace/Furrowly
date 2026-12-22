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
    /// Query last submitted (or whose results arrived); popover stays hidden until text differs again.
    @State private var lastSubmittedQuery: String?
    /// True after Escape dismisses the history dropdown; resets when the query changes.
    @State private var recentDismissed = false
    @Namespace private var scopeSpace
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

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
                .padding(.horizontal, 24)
                .padding(.top, compact ? 19 : 60)
                .padding(.bottom, 20)
                .frame(maxWidth: .infinity, alignment: .leading)
                .nebulaMotion(compact, Nebula.Motion.slow)
                .nebulaScrollEnd()
            }
            .nebulaScrollFade()
            .frame(minWidth: 0, minHeight: 400)
            .onChange(of: selectedIndex) { _, index in
                guard let index, model.results.indices.contains(index) else { return }
                proxy.scrollTo(index, anchor: .center)
                AccessibilityNotification.Announcement("Result \(index + 1) of \(model.results.count)").post()
            }
        }
        .onAppear {
            searchFocused = true
            appModel?.searchMode = model.mode
            #if DEBUG
            StartupProbe.reportOnceAndExit()
            #endif
        }
        .task { await model.loadRecent() }
        .onChange(of: model.isSearching) { _, searching in
            if searching {
                hasSearched = true
                lastSubmittedQuery = model.query
            }
        }
        .onChange(of: model.query) { _, _ in
            recentDismissed = false
        }
        .onChange(of: model.mode) { _, mode in
            appModel?.searchMode = mode
        }
        .onChange(of: model.results) { _, _ in
            selectedIndex = nil
            lastSubmittedQuery = model.query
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
        let trimmed = model.query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            hasSearched = false
            lastSubmittedQuery = nil
            model.clear()
            return
        }
        hasSearched = true
        lastSubmittedQuery = model.query
        Task { await model.submit() }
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
            if showRecent {
                recentMenu
                    .transition(.opacity)
            }
            scope
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(alignment: .topTrailing) {
            // The full hero sits above the title row, so the 54 pt title never runs under the contour.
            Image("FurrowContour")
                .resizable()
                .frame(width: 180, height: 54)
                .offset(y: compact ? 0 : -54)
                .padding(.trailing, 24)
                .opacity(0.9)
                .accessibilityHidden(true)
        }
        // Lifts the search field's recent-queries popover above the content that follows the hero.
        .zIndex(1)
    }

    private var searchField: some View {
        HStack(spacing: 12) {
            Image(systemName: "magnifyingglass")
                .font(Nebula.body(17, .medium))
                .foregroundStyle(Nebula.mutedStrong)
                .accessibilityHidden(true)
            TextField("Search your saved pages", text: $model.query)
                .textFieldStyle(.plain)
                .font(Nebula.body(16, .medium))
                .foregroundStyle(Nebula.text)
                .focused($searchFocused)
                .onSubmit { submit() }
                .onKeyPress(.downArrow) { moveSelection(1) }
                .onKeyPress(.escape) {
                    if showRecent {
                        recentDismissed = true
                        return .handled
                    }
                    return .ignored
                }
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
                    hasSearched = false
                    lastSubmittedQuery = nil
                    model.clear()
                    searchFocused = true
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .font(Nebula.body(15, .regular))
                        .foregroundStyle(Nebula.mutedStrong)
                }
                .buttonStyle(.plain)
                .nebulaFocusRing()
                .help("Clear search")
                .accessibilityLabel("Clear search")
            }
            // 44 pt tall in the 56 pt pill: 6 pt inset top/right/bottom. Radius 24 − 6 = 18, snapped to 16.
            Button("Search") { submit() }
                .buttonStyle(NebulaPrimaryButtonStyle(cornerRadius: Nebula.radius16))
                .nebulaFocusRing(radius: Nebula.radius16)
                .keyboardShortcut(.return, modifiers: [])
                .disabled(model.query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
        }
        .padding(.leading, 20)
        .padding(.trailing, 6)
        .frame(height: 56)
        // Clip the field contents to the pill before the glass; its border/shadow then draw uniformly around them.
        .clipShape(RoundedRectangle(cornerRadius: Nebula.radius24, style: .continuous))
        // A pill: frosted glass with a top highlight and a faint lift, flat when Reduce Transparency is on.
        .nebulaGlass(radius: Nebula.radius24, fill: 0.72, raised: true, style: .frosted)
        .nebulaFieldFocus(searchFocused, radius: Nebula.radius24)
    }

    /// Recents matching the typed text; popover shows only while editing unsubmitted text.
    private var filteredRecent: [String] {
        model.recent.filter { $0.range(of: model.query, options: .caseInsensitive) != nil }
    }

    private var showRecent: Bool {
        searchFocused && !recentDismissed && !model.query.isEmpty && model.query != lastSubmittedQuery && !filteredRecent.isEmpty
    }

    /// Up to five recent queries under the field while it is focused and has at least one character.
    private var recentMenu: some View {
        VStack(alignment: .leading, spacing: 2) {
            ForEach(filteredRecent.prefix(5), id: \.self) { item in
                Button {
                    model.query = item
                    submit()
                } label: {
                    HStack(spacing: 8) {
                        Image(systemName: "clock")
                            .font(Nebula.body(12, .regular))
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
                .nebulaFocusRing(radius: Nebula.radius12)
            }
        }
        .padding(6)
        .frame(maxWidth: .infinity, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius12, fill: 0.9, raised: true)
    }

    /// Local, All, Web and Saved only: the four search modes. The selected one gets an orange outline on a tinted fill.
    private var scope: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 2) {
                ForEach(Self.scopes, id: \.mode) { item in
                    let selected = model.mode == item.mode
                    Button {
                        withAnimation(reduceMotion ? nil : Nebula.Motion.standard) { model.mode = item.mode }
                    } label: {
                        HStack(spacing: 7) {
                            Image(systemName: item.symbol)
                                .font(Nebula.body(13, .medium))
                                .foregroundStyle(selected ? Nebula.accentText : Nebula.mutedStrong)
                                .accessibilityHidden(true)
                            Text(verbatim: item.title)
                                .font(Nebula.body(13, selected ? .semibold : .medium))
                                .lineLimit(1)
                        }
                        .foregroundStyle(selected ? Nebula.text : Nebula.mutedStrong)
                        .padding(.horizontal, 14)
                        .frame(height: 44)
                        .background {
                            if selected {
                                // Outline is accentText (4.88:1 on tint) so it reads as a control edge in both densities.
                                RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
                                    .fill(Nebula.tint)
                                    .overlay(
                                        RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
                                            .strokeBorder(Nebula.accentText, lineWidth: 1)
                                    )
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
        }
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
                    action: {
                        model.query = ""
                        hasSearched = false
                        lastSubmittedQuery = nil
                        model.clear()
                        searchFocused = true
                    })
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
                // One row that scrolls sideways: long queries never push the hero wider than the window.
                ScrollView(.horizontal, showsIndicators: false) {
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
                                    .lineLimit(1)
                                    .padding(.horizontal, 14)
                                    .frame(height: 44)
                                    .nebulaGlass(radius: Nebula.radius12, fill: 0.85)
                            }
                            .buttonStyle(.plain)
                            .nebulaFocusRing()
                        }
                    }
                    .padding(.vertical, 4)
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
                    message: model.notices.map(Labels.friendlyNotice).joined(separator: " "),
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
        .onChange(of: resultsFocused) { _, focused in
            if focused, selectedIndex == nil, !model.results.isEmpty {
                selectedIndex = 0
            }
        }
        .onKeyPress(.downArrow) { moveSelection(1) }
        .onKeyPress(.upArrow) { moveSelection(-1) }
        .onKeyPress(keys: [.return, .space]) { openSelected($0) }
    }
}

#if DEBUG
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
#endif
