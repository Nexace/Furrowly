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

    init(model: SearchViewModel) {
        self.model = model
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
            if let appModel {
                ConnectionBanner(state: appModel.connection) {
                    appModel.retry()
                }
                .padding(.horizontal, 12)
                .padding(.bottom, 8)
            }
            if let errorMessage = model.errorMessage {
                Text(verbatim: errorMessage)
                    .font(.callout)
                    .foregroundStyle(.red)
                    .textSelection(.enabled)
                    .padding(.horizontal, 12)
                    .padding(.bottom, 8)
            }
            results
            footer
        }
        .frame(minWidth: 560, minHeight: 400)
        .onAppear {
            searchFocused = true
            appModel?.searchMode = model.mode
            consumePendingRoute()
            StartupProbe.reportOnceAndExit()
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

    private var header: some View {
        VStack(alignment: .leading, spacing: 8) {
            TextField("Search", text: $model.query)
                .textFieldStyle(.roundedBorder)
                .focused($searchFocused)
                .onSubmit { Task { await model.submit() } }
                .searchSuggestions {
                    ForEach(model.suggestions, id: \.self) { suggestion in
                        Button {
                            model.query = suggestion
                            searchFocused = true
                            Task { await model.submit() }
                        } label: {
                            Text(verbatim: suggestion)
                        }
                    }
                }
                .task(id: model.query) {
                    // Debounce lives here: each keystroke cancels the previous wait and its fetch.
                    do { try await Task.sleep(for: .milliseconds(150)) } catch { return }
                    await model.updateSuggestions()
                }
            HStack(spacing: 8) {
                Picker("Mode", selection: $model.mode) {
                    ForEach(SearchMode.allCases, id: \.rawValue) { mode in
                        Text(verbatim: Labels.modeTitle(mode)).tag(mode)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                if model.isSearching {
                    ProgressView()
                        .controlSize(.small)
                }
            }
        }
        .padding(12)
    }

    @ViewBuilder private var results: some View {
        if model.results.isEmpty {
            if !model.isSearching, model.errorMessage == nil {
                Text("No results")
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        } else {
            List(model.results, id: \.url) { result in
                ResultCard(
                    result: result,
                    now: .now,
                    onVote: { vote in Task { await model.vote(result, vote) } },
                    onRead: {
                        if let url = ResultCard.webURL(result.url) {
                            openWindow(id: "reader", value: ReaderTarget(url: url, untrusted: false))
                        }
                    }
                )
            }
            .listStyle(.inset)
        }
    }

    @ViewBuilder private var footer: some View {
        if !model.notices.isEmpty {
            VStack(alignment: .leading, spacing: 2) {
                ForEach(model.notices, id: \.self) { notice in
                    Text(verbatim: notice)
                }
            }
            .font(.footnote)
            .foregroundStyle(.secondary)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(12)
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
        SearchView(model: model)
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
            return try CoreCoding.decoder().decode(R.self, from: Data("[]".utf8))
        default:
            throw CoreError.protocolError("Unexpected preview call: \(method)")
        }
    }
}
