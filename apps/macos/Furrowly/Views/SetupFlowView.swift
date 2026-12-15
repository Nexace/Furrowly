import FurrowlyKit
import Foundation
import SwiftUI

/// First-run setup: local search by default, then an optional web provider and an optional embedding model.
/// Provider names, model names and core messages render verbatim.
struct SetupFlowView: View {
    @Bindable var settings: SettingsViewModel
    var onFinish: () -> Void

    @State private var step = SetupFlowView.initialStep
    @State private var forward = true
    @State private var provider = "Brave"
    @State private var wantsModel = false
    @FocusState private var keyFocused: Bool
    @State private var providerError: String?
    @State private var modelError: String?
    @Environment(ToastCenter.self) private var toasts: ToastCenter?

    private let providers = ["Brave", "Tavily", "SearXNG", "Marginalia"]

    /// Demo mode only: `FURROWLY_DEMO_STEP=2` or `3` opens that step for screenshots. Otherwise step 1.
    private static var initialStep: Int {
        guard DemoMode.isOn, let raw = ProcessInfo.processInfo.environment["FURROWLY_DEMO_STEP"],
              let value = Int(raw) else { return 1 }
        return min(max(value, 2), 3)
    }

    var body: some View {
        // Scrolls when the step is taller than the window, so the card never clips its own buttons.
        ScrollView {
            HStack(alignment: .top, spacing: 16) {
                brandPanel
                card
            }
            .frame(maxWidth: .infinity)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .task { await settings.loadModels() }
    }

    private func go(_ to: Int) {
        forward = to > step
        step = to
    }

    private func finish() {
        UserDefaults.standard.set(true, forKey: "furrowly.setupDone")
        onFinish()
    }

    // MARK: brand panel

    private var brandPanel: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 10) {
                Image("FurrowlyMark")
                    .interpolation(.high)
                    .resizable()
                    .frame(width: 31, height: 31)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text("FURROWLY")
                        .font(Nebula.mono(12))
                        .tracking(1.4)
                        .foregroundStyle(Nebula.text)
                    Text("DESKTOP")
                        .font(Nebula.mono(10))
                        .tracking(1)
                        .foregroundStyle(Nebula.mutedStrong)
                }
            }
            Spacer(minLength: 16)
            furrowDrawing
                .frame(maxWidth: .infinity)
                .frame(height: 184)
                .accessibilityHidden(true)
            Spacer(minLength: 16)
            VStack(alignment: .leading, spacing: 10) {
                Text("Your web.\nYour index.")
                    .font(Nebula.display(32))
                    .tracking(-0.9)
                    .minimumScaleFactor(0.8)
                    .foregroundStyle(Nebula.text)
                    .accessibilityAddTraits(.isHeader)
                Text("A private search engine for the pages you and your agents read.")
                    .font(Nebula.body(13, .regular))
                    .foregroundStyle(Nebula.mutedStrong)
            }
        }
        .padding(24)
        .frame(width: 232)
        .frame(maxHeight: .infinity, alignment: .topLeading)
        .nebulaGlass(radius: Nebula.radius24, fill: 0.7, raised: true, style: .frosted)
    }

    /// A furrow: a magnifier-like circle with one wavy line in the accent colour and the rest muted.
    private var furrowDrawing: some View {
        Canvas { context, size in
            let side = min(size.width, size.height)
            let radius = side * 0.36
            let center = CGPoint(x: size.width / 2, y: size.height / 2)
            let ring = Path(ellipseIn: CGRect(
                x: center.x - radius, y: center.y - radius, width: radius * 2, height: radius * 2
            ))

            var handle = Path()
            handle.move(to: CGPoint(x: center.x + radius * 0.72, y: center.y + radius * 0.72))
            handle.addLine(to: CGPoint(x: center.x + radius * 1.25, y: center.y + radius * 1.25))
            context.stroke(handle, with: .color(Nebula.muted), style: StrokeStyle(lineWidth: 10, lineCap: .round))
            context.stroke(ring, with: .color(Nebula.muted), lineWidth: 6)

            var inner = context
            inner.clip(to: ring)
            let rows: CGFloat = 12
            for row in 0..<Int(rows) {
                let y = center.y - radius + CGFloat(row + 1) * (radius * 2 / (rows + 1))
                var wave = Path()
                for x in stride(from: 0, through: radius * 2, by: 4) {
                    let phase = x / (radius * 2) * .pi * 3 + CGFloat(row) * 0.35
                    let point = CGPoint(x: center.x - radius + x, y: y + sin(phase) * 4)
                    if x == 0 { wave.move(to: point) } else { wave.addLine(to: point) }
                }
                let accent = row == 7
                inner.stroke(
                    wave,
                    with: .color(accent ? Nebula.green : Nebula.muted.opacity(0.45)),
                    lineWidth: accent ? 2 : 1
                )
            }
        }
    }

    // MARK: card

    private var card: some View {
        VStack(alignment: .leading, spacing: 22) {
            progressBar
            ZStack(alignment: .topLeading) {
                stepContent
                    .id(step)
                    .transition(.opacity.combined(with: .offset(x: forward ? 20 : -20)))
            }
            .nebulaMotion(step, Nebula.Motion.slow)
            .frame(maxWidth: .infinity, alignment: .topLeading)
        }
        .padding(24)
        .frame(maxWidth: .infinity, alignment: .topLeading)
        // Takes only its content height, so the step spacers do not stretch the card to the window.
        .fixedSize(horizontal: false, vertical: true)
        .nebulaGlass(radius: Nebula.radius24, fill: 0.7, raised: true, style: .frosted)
    }

    private var progressBar: some View {
        HStack(spacing: 6) {
            ForEach(1...3, id: \.self) { index in
                RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
                    .fill(index == step ? Nebula.action : (index < step ? Nebula.action.opacity(0.45) : Nebula.line))
                    .frame(height: 4)
                    .frame(maxWidth: .infinity)
            }
        }
        .nebulaMotion(step, Nebula.Motion.standard)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Step \(step) of 3")
    }

    @ViewBuilder
    private var stepContent: some View {
        switch step {
        case 1: localStep
        case 2: providerStep
        default: meaningStep
        }
    }

    // MARK: step 1

    private var localStep: some View {
        VStack(alignment: .leading, spacing: 18) {
            heading(eyebrow: "STEP 01 / 03", title: "Set up search", text: "Start with a private index on this device. You can add web providers or semantic search later.")
            VStack(alignment: .leading, spacing: 8) {
                NebulaPill(text: "Default")
                Text("Local only")
                    .font(Nebula.display(16))
                    .foregroundStyle(Nebula.text)
                Text("No account. No network. Pages you save and searches you run are kept on this device.")
                    .font(Nebula.body(14, .regular))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            .padding(16)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Nebula.tint, in: RoundedRectangle(cornerRadius: Nebula.radius16, style: .continuous))
            .overlay {
                RoundedRectangle(cornerRadius: Nebula.radius16, style: .continuous)
                    .strokeBorder(Nebula.line, lineWidth: 1)
            }
            Spacer(minLength: 0)
            VStack(alignment: .leading, spacing: 12) {
                Button("Continue with local search") { go(2) }
                    .buttonStyle(NebulaPrimaryButtonStyle())
                    .nebulaFocusRing()
            }
        }
    }

    // MARK: step 2

    private var providerStep: some View {
        VStack(alignment: .leading, spacing: 18) {
            heading(eyebrow: "STEP 02 / 03", title: "Add a web provider", text: "Optional. Search the live web alongside pages already in your local index.")
            HStack(spacing: 6) {
                ForEach(providers, id: \.self) { name in
                    providerChip(name)
                }
            }
            VStack(alignment: .leading, spacing: 10) {
                Text("\(provider) Search API key")
                    .font(Nebula.body(15, .semibold))
                    .foregroundStyle(Nebula.text)
                HStack(spacing: 8) {
                    NebulaKeyField(
                        label: "\(provider) API key", placeholder: "Paste your key",
                        text: $settings.braveKey, focus: $keyFocused
                    )
                        .disabled(provider != "Brave")
                    Button("Test") { Task { await settings.testBraveProvider() } }
                        .buttonStyle(NebulaQuietButtonStyle())
                        .nebulaFocusRing()
                        .disabled(provider != "Brave" || settings.isTestingProvider)
                }
                if let providerError {
                    Text(verbatim: providerError)
                        .font(Nebula.body(13, .regular))
                        .foregroundStyle(Nebula.dangerText)
                        .textSelection(.enabled)
                }
                if let message = settings.providerTestMessage {
                    Text(verbatim: message)
                        .font(Nebula.body(13, .regular))
                        .foregroundStyle(Nebula.mutedStrong)
                }
            }
            .padding(16)
            .frame(maxWidth: .infinity, alignment: .leading)
            .nebulaGlass(radius: Nebula.radius16, fill: 0.6)
            Text("Keys are stored in furrowly.toml as plain text, readable only by your user. When you choose Web or All, the provider receives your query and requested filters. Saved pages stay here.")
                .font(Nebula.body(12, .regular))
                .foregroundStyle(Nebula.mutedStrong)
            Spacer(minLength: 0)
            HStack(spacing: 12) {
                Button("Back") { go(1) }
                    .buttonStyle(NebulaQuietButtonStyle())
                    .nebulaFocusRing()
                Spacer(minLength: 0)
                Button("Skip provider") { go(3) }
                    .buttonStyle(NebulaQuietButtonStyle())
                    .nebulaFocusRing()
                Button("Continue", action: continueFromProvider)
                .buttonStyle(NebulaPrimaryButtonStyle())
                .nebulaFocusRing()
            }
        }
    }

    /// Saves a typed Brave key before step 3. On failure the step stays and the core's message shows here.
    private func continueFromProvider() {
        guard !settings.braveKey.isEmpty else {
            go(3)
            return
        }
        settings.braveEnabled = true
        providerError = nil
        Task {
            await settings.save()
            if let message = settings.errorMessage {
                providerError = message
                toasts?.show(message)
            } else {
                toasts?.show("Key saved.")
                go(3)
            }
        }
    }

    /// Only Brave is wired in this build; the other providers stay visible but cannot be picked.
    private func providerChip(_ name: String) -> some View {
        let selected = provider == name
        let available = name == "Brave"
        return Button(name) { provider = name }
            .buttonStyle(.plain)
            .nebulaFocusRing()
            .disabled(!available)
            .font(Nebula.body(13, .semibold))
            .foregroundStyle(selected ? Nebula.accentText : Nebula.mutedStrong)
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .background(
                selected ? Nebula.tint : Nebula.line.opacity(0.35),
                in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
            )
            .help(available ? "" : "Not supported in this build yet")
            .accessibilityAddTraits(selected ? .isSelected : [])
    }

    // MARK: step 3

    private var meaningStep: some View {
        let model = settings.embedModel
        let sizeMB = model.map { "\($0.sizeBytes / 1_048_576)" } ?? "130"
        return VStack(alignment: .leading, spacing: 18) {
            heading(eyebrow: "STEP 03 / 03", title: "Search by meaning", text: "Optional. An on-device model can match related ideas, not just exact words.")
            VStack(alignment: .leading, spacing: 10) {
                Toggle(isOn: $wantsModel) {
                    Text(verbatim: model?.displayName ?? "Embedding model")
                        .font(Nebula.body(15, .semibold))
                        .foregroundStyle(Nebula.text)
                }
                .toggleStyle(.switch)
                .tint(Nebula.action)
                .disabled(model == nil)
                if model == nil, let loadError = settings.errorMessage {
                    Text(verbatim: loadError)
                        .font(Nebula.body(13, .regular))
                        .foregroundStyle(Nebula.dangerText)
                        .textSelection(.enabled)
                }
                Text("Approximately \(sizeMB) MB download · Off by default")
                    .font(Nebula.body(13, .semibold))
                    .foregroundStyle(Nebula.mutedStrong)
                Text("Only the model download needs a connection. Once installed, embeddings are generated on this device.")
                    .font(Nebula.body(12, .regular))
                    .foregroundStyle(Nebula.mutedStrong)
                if let modelError {
                    Text(verbatim: modelError)
                        .font(Nebula.body(13, .regular))
                        .foregroundStyle(Nebula.dangerText)
                        .textSelection(.enabled)
                }
            }
            .padding(16)
            .frame(maxWidth: .infinity, alignment: .leading)
            .nebulaGlass(radius: Nebula.radius16, fill: 0.6)
            Spacer(minLength: 0)
            HStack(spacing: 12) {
                Button("Back") { go(2) }
                    .buttonStyle(NebulaQuietButtonStyle())
                    .nebulaFocusRing()
                Spacer(minLength: 0)
                Button("Open search") { openSearch() }
                    .buttonStyle(NebulaPrimaryButtonStyle())
                    .nebulaFocusRing()
                    .disabled(settings.isInstallingModel)
            }
        }
    }

    private func openSearch() {
        guard wantsModel, let model = settings.embedModel, !model.installed else {
            finish()
            return
        }
        Task {
            modelError = nil
            await settings.installModel(model.name)
            if settings.embedModel?.installed == true {
                finish()
            } else {
                modelError = settings.errorMessage ?? "Model installation could not be confirmed."
            }
        }
    }

    // MARK: shared

    private func heading(eyebrow: String, title: String, text: String) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            NebulaEyebrow(text: eyebrow)
            Text(verbatim: title)
                .font(Nebula.display(34))
                .tracking(-0.9)
                .foregroundStyle(Nebula.text)
                .accessibilityAddTraits(.isHeader)
            Text(verbatim: text)
                .font(Nebula.body(15, .regular))
                .foregroundStyle(Nebula.mutedStrong)
        }
    }
}
