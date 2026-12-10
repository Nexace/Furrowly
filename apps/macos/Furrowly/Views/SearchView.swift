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
    @FocusState private var searchFocused: Bool
    @State private var hasSearched = false
    @Namespace private var scopeSpace

    init(model: SearchViewModel) {
        self.model = model
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                if let appModel {
                    ConnectionBanner(state: appModel.connection) {
                        appModel.retry()
                    }
                }
                hero
                content
            }
            .padding(.horizontal, 26)
            .padding(.top, compact ? 19 : 60)
            .padding(.bottom, 20)
            .frame(maxWidth: .infinity, alignment: .leading)
            .nebulaMotion(compact, Nebula.Motion.slow)
        }
        .scrollIndicators(.hidden)
        .frame(minWidth: 560, minHeight: 400)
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
        .onChange(of: appModel?.pendingRoute) { _, _ in
            consumePendingRoute()
        }
        .onReceive(NotificationCenter.default.publisher(for: .furrowlyFocusSearch)) { _ in
            searchFocused = true
        }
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

    private var hero: some View {
        VStack(alignment: .leading, spacing: 12) {
            VStack(alignment: .leading, spacing: compact ? 5 : 11) {
                NebulaEyebrow(text: compact ? "LOCAL WEB INDEX" : "PRIVATE BY DEFAULT  /  ON-DEVICE INDEX")
                if compact {
                    Text("Search")
                        .font(Nebula.display(45))
                        .tracking(-2)
                        .foregroundStyle(Nebula.text)
                        .accessibilityAddTraits(.isHeader)
                        .transition(.opacity)
                } else {
                    Text("Your corner of the web.")
                        .font(Nebula.display(54))
                        .tracking(-1.65)
                        .foregroundStyle(Nebula.text)
                        .minimumScaleFactor(0.6)
                        .lineLimit(2)
                        .accessibilityAddTraits(.isHeader)
                    Text("Search the pages you and your agents have read. Your local queries stay on this device.")
                        .font(Nebula.body(16, .regular))
                        .foregroundStyle(Nebula.muted)
                        .transition(.opacity)
                }
            }
            searchField
            scope
        }
        .padding(.horizontal, 22)
        .padding(.top, 18)
        .padding(.bottom, 15)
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
        .nebulaGlass(radius: Nebula.radius24, fill: 0.64, raised: true)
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
                .task(id: model.query) {
                    // Debounce lives here: each keystroke cancels the previous wait and its fetch.
                    do { try await Task.sleep(for: .milliseconds(150)) } catch { return }
                    await model.updateSuggestions()
                }
            if model.isSearching {
                ProgressView()
                    .controlSize(.small)
            }
            Button("Search") { submit() }
                .buttonStyle(NebulaPrimaryButtonStyle())
                .keyboardShortcut(.return, modifiers: [])
                .disabled(model.query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
        }
        .padding(.leading, 16)
        .padding(.trailing, 8)
        .frame(height: 56)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.72)
    }

    /// Local, All, Web and Offline: the four search modes, in the design's segmented control.
    private var scope: some View {
        HStack(spacing: 2) {
            ForEach(Self.scopes, id: \.mode) { item in
                let selected = model.mode == item.mode
                Button {
                    withAnimation(Nebula.Motion.standard) { model.mode = item.mode }
                } label: {
                    Text(verbatim: item.title)
                        .font(Nebula.body(13, selected ? .semibold : .medium))
                        .foregroundStyle(selected ? Nebula.accent : Nebula.muted)
                        .padding(.horizontal, 16)
                        .frame(height: 38)
                        .background {
                            if selected {
                                RoundedRectangle(cornerRadius: 9, style: .continuous)
                                    .fill(Nebula.tint)
                                    .matchedGeometryEffect(id: "scope", in: scopeSpace)
                            }
                        }
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(selected ? .isSelected : [])
            }
        }
        .padding(3)
        .background(Nebula.chrome, in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
                .strokeBorder(Nebula.line)
        )
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Search scope")
    }

    private static let scopes: [(mode: SearchMode, title: String)] = [
        (.local, "Local"), (.hybrid, "All"), (.live, "Web"), (.offline, "Offline"),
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
                    kind: .offline, title: "Searching offline",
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
            .foregroundStyle(Nebula.muted)
            ForEach(Array(model.results.enumerated()), id: \.element.url) { index, result in
                ResultCard(
                    result: result,
                    now: .now,
                    highlight: model.query.split(separator: " ").map(String.init),
                    onVote: { vote in Task { await model.vote(result, vote) } },
                    onRead: {
                        if let url = ResultCard.webURL(result.url) {
                            openWindow(id: "reader", value: ReaderTarget(url: url, untrusted: false))
                        }
                    }
                )
                .nebulaAppear(delay: min(Double(index) * 0.04, 0.2))
            }
        }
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
