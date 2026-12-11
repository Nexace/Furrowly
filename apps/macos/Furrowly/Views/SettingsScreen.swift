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
    @FocusState private var braveFocused: Bool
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

    private static let snippets: [Snippet] = [
        Snippet(name: "Claude Code", text: "claude mcp add --transport stdio furrowly -- furrowly mcp"),
        Snippet(name: "Codex", text: "[mcp_servers.furrowly]\ncommand = \"furrowly\"\nargs = [\"mcp\"]"),
        Snippet(name: "Cursor", text: "{\"mcpServers\":{\"furrowly\":{\"command\":\"furrowly\",\"args\":[\"mcp\"]}}}"),
        Snippet(name: "OpenCode", text: "{\"mcp\":{\"servers\":{\"furrowly\":{\"type\":\"local\",\"command\":[\"furrowly\",\"mcp\"]}}}}"),
    ]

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
            .padding(.horizontal, 32)
            .padding(.top, 25)
            .padding(.bottom, 20)
            .frame(maxWidth: .infinity, alignment: .leading)
            .nebulaScrollEnd()
        }
        .nebulaScrollFade()
        .frame(minWidth: 640, minHeight: 480)
        .task {
            await model.load()
            await model.loadModels()
        }
        .onChange(of: braveFocused) { old, new in
            if old && !new { saveProviders() }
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
                .foregroundStyle(Nebula.muted)
        }
        Spacer()
        if let onRunSetup {
            Button("Run set-up again", action: onRunSetup)
                .buttonStyle(AccentTextButtonStyle())
                .nebulaFocusRing()
        }
        }
        .nebulaAppear()
    }

    private var tabBar: some View {
        HStack(spacing: 8) {
            ForEach(SettingsTab.allCases) { item in
                tabButton(item)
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
            .buttonStyle(AccentTextButtonStyle())
            .nebulaFocusRing()
        }
    }

    // MARK: content

    @ViewBuilder private var content: some View {
        switch tab {
        case .providers:
            VStack(alignment: .leading, spacing: 15) {
                HStack(alignment: .top, spacing: 15) {
                    VStack(spacing: 15) {
                        providersCard
                        privacyCard
                    }
                    VStack(spacing: 15) {
                        modelsCard
                        teamCard
                    }
                }
                mcpBlock
            }
        case .privacy:
            privacyCard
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
                    .font(Nebula.body(17, .semibold))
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
        let placeholder = model.braveKeySet && model.braveKey.isEmpty ? "Key saved" : "Brave API key"
        let canTest = model.braveKeySet || !model.braveKey.isEmpty
        return card(
            "Web providers",
            pill: NebulaPill(
                text: configured ? "On" : "Off by default",
                color: configured ? Nebula.green : Nebula.mutedStrong,
                fill: configured ? Nebula.green.opacity(0.14) : Nebula.line.opacity(0.4)
            )
        ) {
            Text(verbatim: "Brave, Tavily, SearXNG and Marginalia")
                .font(Nebula.body(13, .regular))
                .foregroundStyle(Nebula.mutedStrong)
            HStack(spacing: 8) {
                NebulaKeyField(placeholder: placeholder, text: $model.braveKey, focus: $braveFocused) {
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
                .disabled(model.isTestingProvider || !canTest)
            }
            if let message = model.providerTestMessage {
                Text(verbatim: message)
                    .font(Nebula.body(13, .regular))
                    .foregroundStyle(Nebula.text)
                    .textSelection(.enabled)
            }
            Text("Keys are stored in furrowly.toml as plain text, readable only by your user.")
                .font(Nebula.body(12, .regular))
                .foregroundStyle(Nebula.mutedStrong)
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
                .foregroundStyle(Nebula.accent)
        }
    }

    private var modelsCard: some View {
        card("Models") {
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
                .disabled(model.isInstallingModel || model.embedModel == nil || model.embedModel?.installed == true)
                Spacer(minLength: 0)
            }
        }
    }

    private var teamCard: some View {
        card("Team mode") {
            if model.team?.bound == true {
                Text(verbatim: "Bound · \(model.team?.keyCount ?? 0) keys")
            }
            Toggle("Team mode", isOn: .constant(false))
                .disabled(true)
            Text(verbatim: "No toggle in the core \u{2014} set [team] bind in furrowly.toml.")
                .font(Nebula.body(12, .regular))
                .foregroundStyle(Nebula.mutedStrong)
                .fixedSize(horizontal: false, vertical: true)
            HStack {
                Button {
                } label: {
                    Text(verbatim: "Manage keys")
                }
                .buttonStyle(NebulaQuietButtonStyle())
                .nebulaFocusRing()
                .disabled(true)
                Spacer(minLength: 0)
            }
            Text(verbatim: "Use the CLI: furrowly team key add")
                .font(Nebula.mono(11))
                .foregroundStyle(Nebula.mutedStrong)
        }
    }

    private var mcpBlock: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .firstTextBaseline) {
                Text("MCP setup")
                    .font(Nebula.body(17, .semibold))
                    .foregroundStyle(Nebula.text)
                Spacer(minLength: 8)
                Text(verbatim: "Local \u{00B7} stdio \u{2014} furrowly mcp")
                    .font(Nebula.mono(11))
                    .foregroundStyle(Nebula.accent)
            }
            LazyVGrid(
                columns: [GridItem(.flexible(), spacing: 15), GridItem(.flexible(), spacing: 15)],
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
                            Button {
                                copy(snippet.text)
                            } label: {
                                Text(verbatim: "Copy")
                            }
                            .buttonStyle(AccentTextButtonStyle())
                            .nebulaFocusRing()
                            Spacer(minLength: 0)
                        }
                    }
                }
            }
        }
    }

    // MARK: actions

    /// Entering a key turns Brave on, since the core stores a key only for an enabled provider.
    private func saveProviders() {
        let typed = !model.braveKey.isEmpty
        if typed { model.braveEnabled = true }
        Task {
            await model.save()
            guard typed else { return }
            toasts?.show(model.errorMessage ?? "Key saved.")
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
    let placeholder: String
    @Binding var text: String
    var focus: FocusState<Bool>.Binding
    var onSubmit: () -> Void = {}

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
        ZStack(alignment: .leading) {
            if text.isEmpty {
                Text(verbatim: placeholder)
                    .font(Nebula.body(14, .regular))
                    .foregroundStyle(Nebula.muted)
                    .allowsHitTesting(false)
            }
            SecureField("", text: $text)
                .textFieldStyle(.plain)
                .font(Nebula.body(14, .regular))
                .foregroundStyle(Nebula.text)
                .focused(focus)
                .onSubmit(onSubmit)
        }
        .padding(.horizontal, 12)
        .frame(maxWidth: .infinity, minHeight: 44, maxHeight: 44, alignment: .leading)
        .background(Nebula.chrome, in: shape)
        .overlay { shape.strokeBorder(Nebula.line, lineWidth: 1) }
    }
}

/// The secondary action: accent text, dimmed when disabled.
private struct AccentTextButtonStyle: ButtonStyle {
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(Nebula.body(13, .semibold))
            .foregroundStyle(Nebula.accent)
            .padding(.horizontal, 6)
            .frame(minHeight: 32)
            .opacity(isEnabled ? (configuration.isPressed ? 0.7 : 1) : 0.4)
    }
}
