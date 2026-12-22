import AppKit
import FurrowlyKit
import SwiftUI

/// Settings: web providers, privacy, the embedding model, team mode and the MCP setup snippets.
/// API keys are write-only: a saved key is never shown, and the field clears after a save.
/// Core and provider strings render verbatim.
struct SettingsScreen: View {
    @Bindable var model: SettingsViewModel
    var onRunSetup: (() -> Void)? = nil

    @State private var tab: SettingsTab = .providers
    @State private var loaded = false
    @State private var copiedSnippet: String?
    @State private var tokenCopied = false
    @State private var confirmingRotate = false
    @State private var isSingleColumn = false
    @FocusState private var braveFocused: Bool
    @FocusState private var tavilyFocused: Bool
    @FocusState private var marginaliaFocused: Bool
    @FocusState private var searxngFocused: Bool
    @Environment(ToastCenter.self) private var toasts: ToastCenter?

    private enum SettingsTab: String, CaseIterable, Identifiable {
        case providers, privacy, models, mcp, team

        var id: String { rawValue }

        var title: String {
            switch self {
            case .providers: return "Providers"
            case .privacy: return "Privacy"
            case .models: return "Models"
            case .mcp: return "MCP setup"
            case .team: return "Team"
            }
        }
    }

    private struct Snippet: Identifiable {
        let name: String
        let text: String

        var id: String { name }
    }

    private static var cliPath: String {
        let bundled = Bundle.main.bundleURL.appendingPathComponent("Contents/MacOS/furrowly").path
        return FileManager.default.isExecutableFile(atPath: bundled) ? bundled : "furrowly"
    }

    private static func jsonEscape(_ value: String) -> String {
        value.replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
    }

    private static func shellQuote(_ value: String) -> String {
        guard value.contains(where: { $0.isWhitespace || $0 == "\"" || $0 == "'" || $0 == "\\" }) else {
            return value
        }
        return "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    private static var snippets: [Snippet] {
        let path = cliPath
        let shellPath = shellQuote(path)
        let jsonPath = jsonEscape(path)
        let tomlPath = jsonEscape(path)
        return [
            Snippet(name: "Claude Code", text: "claude mcp add --transport stdio furrowly -- \(shellPath) mcp"),
            Snippet(name: "Codex", text: "[mcp_servers.furrowly]\ncommand = \"\(tomlPath)\"\nargs = [\"mcp\"]"),
            Snippet(name: "Cursor", text: "{\"mcpServers\":{\"furrowly\":{\"command\":\"\(jsonPath)\",\"args\":[\"mcp\"]}}}"),
            Snippet(name: "OpenCode", text: "{\"mcp\":{\"servers\":{\"furrowly\":{\"type\":\"local\",\"command\":[\"\(jsonPath)\",\"mcp\"]}}}}"),
        ]
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 15) {
                heading
                tabBar
                if let errorMessage = model.errorMessage {
                    Text(verbatim: errorMessage)
                        .font(Nebula.body(13, .regular))
                        .foregroundStyle(Nebula.dangerText)
                        .textSelection(.enabled)
                }
                content
                    .id(tab)
                    .transition(.opacity)
                    .nebulaMotion(tab, Nebula.Motion.standard)
            }
            .padding(.horizontal, 24)
            .padding(.top, 24)
            .padding(.bottom, 20)
            .frame(maxWidth: .infinity, alignment: .leading)
            .nebulaScrollEnd()
        }
        .background {
            GeometryReader { proxy in
                Color.clear
                    .onAppear { isSingleColumn = proxy.size.width < 900 }
                    .onChange(of: proxy.size.width) { _, width in
                        isSingleColumn = width < 900
                    }
            }
        }
        .nebulaScrollFade()
        .frame(minWidth: 0, minHeight: 400)
        .task {
            await model.load()
            await model.loadModels()
            loaded = true
        }
        .onChange(of: braveFocused) { old, new in
            if old && !new { saveProviders() }
        }
        .onChange(of: tavilyFocused) { old, new in
            if old && !new { saveProviders() }
        }
        .onChange(of: marginaliaFocused) { old, new in
            if old && !new { saveProviders() }
        }
        .onChange(of: searxngFocused) { old, new in
            if old && !new { saveProviders() }
        }
        .confirmationDialog(
            "Rotate browser & API token?",
            isPresented: $confirmingRotate,
            titleVisibility: .visible
        ) {
            Button("Rotate token", role: .destructive) {
                Task {
                    await model.rotateToken()
                    toasts?.show(model.errorMessage ?? "Token rotated.")
                }
            }
        } message: {
            Text("Any signed-in browser tab or extension using the current token will need the new one.")
        }
    }

    // MARK: heading and tabs

    private var heading: some View {
        HStack(alignment: .top) {
        VStack(alignment: .leading, spacing: 5) {
            NebulaEyebrow(text: "PREFERENCES")
            Text("Settings")
                .font(Nebula.display(37))
                .tracking(-1.15)
                .foregroundStyle(Nebula.text)
                .accessibilityAddTraits(.isHeader)
            Text(verbatim: "Manage network access, local storage and the agents that query this index.")
                .font(Nebula.body(14, .regular))
                .foregroundStyle(Nebula.mutedStrong)
        }
        Spacer()
        if !loaded {
            ProgressView()
                .controlSize(.small)
                .accessibilityLabel("Loading settings")
        }
        if let onRunSetup {
            Button("Run set-up again", action: onRunSetup)
                .buttonStyle(NebulaQuietButtonStyle())
                .nebulaFocusRing()
        }
        }
        .nebulaAppear()
    }

    private var tabBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(SettingsTab.allCases) { item in
                    tabButton(item)
                }
            }
        }
    }

    @ViewBuilder private func tabButton(_ item: SettingsTab) -> some View {
        let selected = tab == item
        let action = { tab = item }
        if selected {
            Button(action: action) {
                Text(verbatim: item.title)
            }
            .buttonStyle(NebulaPrimaryButtonStyle())
            .nebulaFocusRing()
            .accessibilityAddTraits(.isSelected)
        } else {
            Button(action: action) {
                Text(verbatim: item.title)
            }
            .buttonStyle(NebulaQuietButtonStyle())
            .nebulaFocusRing()
        }
    }

    // MARK: content

    @ViewBuilder private var content: some View {
        switch tab {
        case .providers:
            providersCard
        case .privacy:
            VStack(alignment: .leading, spacing: 15) {
                privacyCard
                tokenCard
            }
        case .models:
            modelsCard
        case .mcp:
            mcpBlock
        case .team:
            teamCard
        }
    }

    // MARK: cards

    private func card<Content: View>(
        _ title: String,
        pill: NebulaPill? = nil,
        @ViewBuilder content: () -> Content
    ) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(verbatim: title)
                    .font(Nebula.display(17))
                    .foregroundStyle(Nebula.text)
                Spacer(minLength: 8)
                if let pill { pill }
            }
            content()
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .topLeading)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6)
    }

    private var providersCard: some View {
        let configured = model.providerConfigured
        let bravePlaceholder = model.braveKeySet && model.braveKey.isEmpty ? "Key saved" : "Brave API key"
        let tavilyPlaceholder = model.tavilyKeySet && model.tavilyKey.isEmpty ? "Key saved" : "Tavily API key"
        let marginaliaPlaceholder = model.marginaliaKeySet && model.marginaliaKey.isEmpty
            ? "Key saved"
            : "Optional \u{2014} leave blank for shared public key"
        let canTestBrave = model.braveKeySet || !model.braveKey.isEmpty
        return card(
            "Web providers",
            pill: NebulaPill(
                text: configured ? "On" : "Off by default",
                color: configured ? Nebula.green : Nebula.mutedStrong,
                fill: configured ? Nebula.green.opacity(0.14) : Nebula.line.opacity(0.4)
            )
        ) {
            Text(verbatim: "Brave, Tavily, SearXNG, and Marginalia")
                .font(Nebula.body(13, .regular))
                .foregroundStyle(Nebula.mutedStrong)
            VStack(alignment: .leading, spacing: 6) {
                Text(verbatim: "Brave Search")
                    .font(Nebula.body(12, .semibold))
                    .foregroundStyle(Nebula.mutedStrong)
                HStack(spacing: 8) {
                    NebulaKeyField(label: "Brave API key", placeholder: bravePlaceholder, text: $model.braveKey, focus: $braveFocused) {
                        saveProviders()
                    }
                    Button {
                        Task {
                            await model.testBraveProvider()
                            toasts?.show(model.providerTestMessage ?? "")
                        }
                    } label: {
                        Text(verbatim: model.isTestingProvider ? "Testing\u{2026}" : "Test")
                    }
                    .buttonStyle(NebulaQuietButtonStyle())
                    .nebulaFocusRing()
                    .disabled(model.isTestingProvider || !canTestBrave)
                }
            }
            if let message = model.providerTestMessage {
                Text(verbatim: message)
                    .font(Nebula.body(13, .regular))
                    .foregroundStyle(Nebula.text)
                    .textSelection(.enabled)
            }
            VStack(alignment: .leading, spacing: 6) {
                Text(verbatim: "Tavily")
                    .font(Nebula.body(12, .semibold))
                    .foregroundStyle(Nebula.mutedStrong)
                NebulaKeyField(label: "Tavily API key", placeholder: tavilyPlaceholder, text: $model.tavilyKey, focus: $tavilyFocused) {
                    saveProviders()
                }
            }
            VStack(alignment: .leading, spacing: 6) {
                Text(verbatim: "SearXNG instance URL")
                    .font(Nebula.body(12, .semibold))
                    .foregroundStyle(Nebula.mutedStrong)
                TextField("https://searx.example.org", text: $model.searxngURL)
                    .textFieldStyle(.plain)
                    .font(Nebula.body(14, .regular))
                    .foregroundStyle(Nebula.text)
                    .focused($searxngFocused)
                    .onSubmit { saveProviders() }
                    .padding(.horizontal, 12)
                    .frame(maxWidth: .infinity, minHeight: 44, maxHeight: 44, alignment: .leading)
                    .background(Nebula.chrome, in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
                    .overlay {
                        RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
                            .strokeBorder(Nebula.line, lineWidth: 1)
                    }
                    .nebulaFieldFocus(searxngFocused)
            }
            VStack(alignment: .leading, spacing: 6) {
                Toggle("Marginalia", isOn: $model.marginaliaEnabled)
                    .toggleStyle(.switch)
                    .tint(Nebula.action)
                    .font(Nebula.body(12, .semibold))
                    .foregroundStyle(Nebula.mutedStrong)
                    .onChange(of: model.marginaliaEnabled) { _, _ in
                        guard loaded else { return }
                        Task {
                            await model.save()
                            if let error = model.errorMessage {
                                toasts?.show(error)
                            }
                        }
                    }
                NebulaKeyField(
                    label: "Marginalia API key",
                    placeholder: marginaliaPlaceholder,
                    text: $model.marginaliaKey,
                    focus: $marginaliaFocused
                ) {
                    saveProviders()
                }
                Text("Uses a shared public key when left blank.")
                    .font(Nebula.body(11, .regular))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            Text("Keys are stored locally in Furrowly\u{2019}s config file as plain text, readable only by your user.")
                .font(Nebula.body(12, .regular))
                .foregroundStyle(Nebula.mutedStrong)
        }
    }

    private var tokenCard: some View {
        card("Browser & API token") {
            Text(verbatim: "Use this token to sign in to the local web search UI and pair the browser extension.")
                .font(Nebula.body(13, .regular))
                .foregroundStyle(Nebula.mutedStrong)
                .fixedSize(horizontal: false, vertical: true)
            if !model.httpStatusText.isEmpty {
                Text(verbatim: model.httpStatusText)
                    .font(Nebula.mono(11))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            if let token = model.token {
                Text(verbatim: token)
                    .font(Nebula.mono(12))
                    .foregroundStyle(Nebula.text)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(10)
                    .background(Nebula.bg.opacity(0.6), in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
            } else {
                Text(verbatim: "Hidden. Reveal or copy to use it.")
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            HStack(spacing: 8) {
                Button(model.token == nil ? "Reveal" : "Hide") {
                    if model.token == nil {
                        Task { await model.revealToken() }
                    } else {
                        model.hideToken()
                    }
                }
                .buttonStyle(NebulaQuietButtonStyle())
                .nebulaFocusRing()
                Button(tokenCopied ? "Copied" : "Copy") {
                    Task {
                        if model.token == nil { await model.revealToken() }
                        guard let token = model.token else { return }
                        copy(token)
                        tokenCopied = true
                        toasts?.show("Token copied.")
                        try? await Task.sleep(for: .seconds(2))
                        tokenCopied = false
                    }
                }
                .buttonStyle(NebulaQuietButtonStyle())
                .nebulaFocusRing()
                Spacer(minLength: 0)
                Button("Rotate\u{2026}") { confirmingRotate = true }
                    .buttonStyle(NebulaQuietButtonStyle(foreground: Nebula.dangerText))
                    .nebulaFocusRing()
            }
        }
    }

    private var privacyCard: some View {
        card("Privacy") {
            Text(verbatim: "Stored locally: saved text, URLs, metadata, and optional embeddings. Web providers receive only the query and selected filters when used; model downloads contact the host.")
                .font(Nebula.body(13, .regular))
                .foregroundStyle(Nebula.mutedStrong)
                .fixedSize(horizontal: false, vertical: true)
            Text(verbatim: "Appearance follows system contrast and transparency.")
                .font(Nebula.body(13, .semibold))
                .foregroundStyle(Nebula.mutedStrong)
        }
    }

    private var modelsCard: some View {
        let isInstalled = model.embedModel?.installed == true
        return card(
            "Models",
            pill: isInstalled
                ? NebulaPill(text: "Installed", color: Nebula.green, fill: Nebula.green.opacity(0.14))
                : nil
        ) {
            if let embed = model.embedModel {
                let megabytes = Int((Double(embed.sizeBytes) / 1_048_576).rounded())
                let state = embed.installed ? "Installed" : "Not installed"
                Text(verbatim: "\(embed.displayName) \u{00B7} \(megabytes) MB \u{00B7} \(state)")
                    .font(Nebula.body(13, .medium))
                    .foregroundStyle(Nebula.text)
                if let installError = embed.installError {
                    Text(verbatim: installError)
                        .font(Nebula.body(13, .regular))
                        .foregroundStyle(Nebula.dangerText)
                        .textSelection(.enabled)
                }
            } else {
                Text(verbatim: "No model status yet")
                    .font(Nebula.body(13, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            if !isInstalled {
                HStack {
                    Button {
                        guard let name = model.embedModel?.name else { return }
                        Task {
                            await model.installModel(name)
                            toasts?.show(model.embedModel?.installed == true ? "Model installed." : (model.errorMessage ?? "Couldn\u{2019}t install the model."))
                        }
                    } label: {
                        Text(verbatim: model.isInstallingModel ? "Installing\u{2026}" : "Install model")
                    }
                    .buttonStyle(NebulaQuietButtonStyle())
                    .nebulaFocusRing()
                    .disabled(model.isInstallingModel || model.embedModel == nil)
                    Spacer(minLength: 0)
                }
            }
        }
    }

    private var teamCard: some View {
        card("Team mode") {
            if model.team?.bound == true {
                Text(verbatim: "Bound · \(model.team?.keyCount ?? 0) keys")
            }
            Toggle("Team mode", isOn: .constant(model.team?.bound == true))
                .disabled(true)
            Text(verbatim: "Team mode is configured in Furrowly\u{2019}s config file and can\u{2019}t be toggled here yet.")
                .font(Nebula.body(12, .regular))
                .foregroundStyle(Nebula.mutedStrong)
                .fixedSize(horizontal: false, vertical: true)
            Text(verbatim: "Manage team keys from the command line.")
                .font(Nebula.mono(11))
                .foregroundStyle(Nebula.mutedStrong)
        }
    }

    private var mcpBlock: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .firstTextBaseline) {
                Text("MCP setup")
                    .font(Nebula.display(17))
                    .foregroundStyle(Nebula.text)
                Spacer(minLength: 8)
                Text(verbatim: "Local \u{00B7} stdio \u{2014} \(Self.cliPath) mcp")
                    .font(Nebula.mono(11))
                    .foregroundStyle(Nebula.mutedStrong)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            LazyVGrid(
                columns: isSingleColumn
                    ? [GridItem(.flexible(), alignment: .top)]
                    : [GridItem(.adaptive(minimum: 320), spacing: 15, alignment: .top)],
                alignment: .leading,
                spacing: 15
            ) {
                ForEach(Self.snippets) { snippet in
                    card(snippet.name) {
                        Text(verbatim: snippet.text)
                            .font(Nebula.mono(11))
                            .foregroundStyle(Nebula.text)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(10)
                            .background(Nebula.bg.opacity(0.6), in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
                        HStack {
                            NebulaTextAction(title: copiedSnippet == snippet.name ? "Copied" : "Copy") {
                                copy(snippet.text)
                                copiedSnippet = snippet.name
                                toasts?.show("Copied \(snippet.name) snippet.")
                                Task {
                                    try? await Task.sleep(for: .seconds(2))
                                    if copiedSnippet == snippet.name { copiedSnippet = nil }
                                }
                            }
                            Spacer(minLength: 0)
                        }
                    }
                }
            }
        }
    }

    // MARK: actions

    /// Entering a key turns its provider on, since the core stores a key only for an enabled provider.
    private func saveProviders() {
        let typedBrave = !model.braveKey.isEmpty
        let typedTavily = !model.tavilyKey.isEmpty
        let typedMarginalia = !model.marginaliaKey.isEmpty
        if typedBrave { model.braveEnabled = true }
        if typedTavily { model.tavilyEnabled = true }
        if typedMarginalia { model.marginaliaEnabled = true }
        Task {
            await model.save()
            if let error = model.errorMessage {
                toasts?.show(error)
            } else if typedBrave || typedTavily || typedMarginalia {
                toasts?.show("Key saved.")
            }
        }
    }

    private func copy(_ string: String) {
        let pasteboard = NSPasteboard.general
        pasteboard.clearContents()
        pasteboard.setString(string, forType: .string)
    }
}

/// A key field in Nebula chrome: 44 pt, 12 pt radius, hairline edge, muted placeholder, no system bezel.
/// Used by Settings and the setup flow. It never takes focus on its own.
struct NebulaKeyField: View {
    /// Read by VoiceOver in place of the placeholder, which is only visual.
    let label: String
    let placeholder: String
    @Binding var text: String
    var focus: FocusState<Bool>.Binding
    var onSubmit: () -> Void = {}

    @Environment(\.colorSchemeContrast) private var contrast

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
        ZStack(alignment: .leading) {
            if text.isEmpty {
                Text(verbatim: placeholder)
                    .font(Nebula.body(14, .regular))
                    .foregroundStyle(Nebula.mutedStrong)
                    .allowsHitTesting(false)
            }
            SecureField("", text: $text)
                .textFieldStyle(.plain)
                .font(Nebula.body(14, .regular))
                .foregroundStyle(Nebula.text)
                .focused(focus)
                .onSubmit(onSubmit)
                .accessibilityLabel(label)
        }
        .padding(.horizontal, 12)
        .frame(maxWidth: .infinity, minHeight: 44, maxHeight: 44, alignment: .leading)
        .background(Nebula.chrome, in: shape)
        // Increase Contrast swaps the hairline for the text colour, the only edge change this field makes.
        .overlay { shape.strokeBorder(contrast == .increased ? Nebula.text.opacity(0.75) : Nebula.line, lineWidth: 1) }
        .nebulaFieldFocus(focus.wrappedValue)
    }
}

