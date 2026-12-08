import AppKit
import Combine
import FurrowlyKit
import SwiftUI

struct SettingsView: View {
    @Bindable var model: SettingsViewModel
    @Environment(\.scenePhase) private var scenePhase
    @FocusState private var focus: Field?
    @State private var isLoading = false
    @State private var confirmingClearHistory = false
    @State private var confirmingResetFeedback = false
    @State private var confirmingRotateToken = false

    private enum Field: Hashable {
        case searxng, braveKey, tavilyKey, allowlist
    }

    var body: some View {
        VStack(spacing: 0) {
            TabView {
                searchTab
                    .tabItem { Label("Search", systemImage: "magnifyingglass") }
                indexTab
                    .tabItem { Label("Index", systemImage: "tray.full") }
                browserTab
                    .tabItem { Label("Browser", systemImage: "safari") }
            }
            if let errorMessage = model.errorMessage {
                Text(verbatim: errorMessage)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 20)
                    .padding(.bottom, 12)
            }
        }
        .formStyle(.grouped)
        .frame(width: 560, height: 560)
        .task {
            isLoading = true
            await model.load()
            isLoading = false
        }
        .onChange(of: focus) { old, new in
            if old != nil, old != new { save() }
        }
        .onChange(of: scenePhase) { _, phase in
            if phase != .active { model.hideToken() }
        }
        .onDisappear { model.hideToken() }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didResignKeyNotification)) { _ in
            model.hideToken()
        }
        .confirmationDialog("Clear search history?", isPresented: $confirmingClearHistory, titleVisibility: .visible) {
            Button("Clear History", role: .destructive) {
                Task { await model.clearHistory() }
            }
        } message: {
            Text("This deletes the search history stored on this Mac. It can't be undone.")
        }
        .confirmationDialog("Reset feedback?", isPresented: $confirmingResetFeedback, titleVisibility: .visible) {
            Button("Reset Feedback", role: .destructive) {
                Task { await model.resetFeedback() }
            }
        } message: {
            Text("This deletes the ratings you've given search results. It can't be undone.")
        }
        .confirmationDialog("Rotate browser token?", isPresented: $confirmingRotateToken, titleVisibility: .visible) {
            Button("Rotate Token", role: .destructive) {
                Task { await model.rotateToken() }
            }
        } message: {
            Text("The current token stops working, and the browser extension needs the new one.")
        }
    }

    private var searchTab: some View {
        Form {
            Section("Search engines") {
                Text("None is on by default. Without one, Web and Hybrid searches show local results.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                TextField("SearXNG URL", text: $model.searxngURL)
                    .focused($focus, equals: .searxng)
                    .onSubmit { save() }
                Text("Leave empty to turn SearXNG off.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Toggle("Brave", isOn: $model.braveEnabled)
                    .onChange(of: model.braveEnabled) { _, _ in save() }
                SecureField("API key", text: $model.braveKey)
                    .focused($focus, equals: .braveKey)
                    .onSubmit { save() }
                if model.braveKeySet {
                    Text("Key saved")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Toggle("Tavily", isOn: $model.tavilyEnabled)
                    .onChange(of: model.tavilyEnabled) { _, _ in save() }
                SecureField("API key", text: $model.tavilyKey)
                    .focused($focus, equals: .tavilyKey)
                    .onSubmit { save() }
                if model.tavilyKeySet {
                    Text("Key saved")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            Section {
                Toggle("Record search history", isOn: $model.recordHistory)
                    .onChange(of: model.recordHistory) { _, _ in save() }
                Button("Clear history…") { confirmingClearHistory = true }
                Button("Reset feedback…") { confirmingResetFeedback = true }
            }
        }
    }

    private var indexTab: some View {
        Form {
            Section("Index") {
                Picker("Storage budget", selection: $model.budget) {
                    ForEach(model.budgetChoices.indices, id: \.self) { index in
                        Text(verbatim: model.budgetChoices[index].1)
                            .tag(model.budgetChoices[index].0)
                    }
                }
                .onChange(of: model.budget) { _, _ in save() }
            }
            Section("Crawl allowlist") {
                TextEditor(text: $model.allowlistText)
                    .font(.body.monospaced())
                    .frame(minHeight: 140)
                    .focused($focus, equals: .allowlist)
                    .onKeyPress(.return, phases: .down) { press in
                        guard press.modifiers.contains(.command) else { return .ignored }
                        save()
                        return .handled
                    }
                Text("One domain per line. Only pages on these domains are indexed.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }

    private var browserTab: some View {
        Form {
            Section("Search engine") {
                LabeledContent("URL") {
                    HStack(spacing: 8) {
                        Text(verbatim: model.searchEngineTemplate)
                            .textSelection(.enabled)
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Button("Copy") { copyPlain(model.searchEngineTemplate) }
                    }
                }
                Text("Chrome, Edge, Brave, Arc: Settings › Search engine › Manage › Add")
                Text(verbatim: "Firefox: open http://127.0.0.1:\(model.httpPort), then right-click the address bar › Add Furrowly.")
                Text("Safari doesn't support custom search engines.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Section("Browser token") {
                if let token = model.token {
                    Text(verbatim: token)
                        .font(.body.monospaced())
                        .textSelection(.enabled)
                    HStack {
                        Button("Copy") { copyConcealed(token) }
                        Button("Rotate…") { confirmingRotateToken = true }
                    }
                } else {
                    Button("Show token") {
                        Task { await model.revealToken() }
                    }
                }
            }
            Section("Browsing") {
                Toggle("Browser integration", isOn: $model.browsingIntegration)
                    .onChange(of: model.browsingIntegration) { _, _ in save() }
                Text("Lets the browser extension send pages you visit for indexing. Off by default.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Section("Local HTTP") {
                Toggle("Enable local HTTP search", isOn: $model.httpEnabled)
                    .onChange(of: model.httpEnabled) { _, _ in save() }
                Text(verbatim: model.httpStatusText)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }

    private func save() {
        guard !isLoading else { return }
        Task { await model.save() }
    }

    private func copyPlain(_ string: String) {
        let pasteboard = NSPasteboard.general
        pasteboard.clearContents()
        pasteboard.setString(string, forType: .string)
    }

    private func copyConcealed(_ string: String) {
        let pasteboard = NSPasteboard.general
        pasteboard.clearContents()
        pasteboard.declareTypes([.string, NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType")], owner: nil)
        pasteboard.setString(string, forType: .string)
    }
}
