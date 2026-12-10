import FurrowlyKit
import SwiftUI

extension DomainDTO: @retroactive Identifiable {
    public var id: String { domain }
}

/// The index: what is stored on this device, by site. Every row is a real domain the core reports.
struct IndexView: View {
    let model: IndexViewModel

    @Environment(AppModel.self) private var appModel: AppModel?
    @State private var addURL = ""
    @State private var pinURL = ""
    @State private var filter = ""
    @State private var pendingDomain: String?
    @State private var confirmingClearAll = false
    @State private var adding = false

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                heading
                if adding { addPanel.transition(.opacity.combined(with: .offset(y: -6))) }
                if let message = model.message {
                    Text(verbatim: message)
                        .font(Nebula.body(13, .medium))
                        .foregroundStyle(Nebula.muted)
                        .textSelection(.enabled)
                }
                filterField
                table
                if model.showsPins { pins }
            }
            .padding(.horizontal, 32)
            .padding(.top, 25)
            .padding(.bottom, 20)
            .frame(maxWidth: .infinity, alignment: .leading)
            .nebulaMotion(adding, Nebula.Motion.standard)
        }
        .scrollIndicators(.hidden)
        .frame(minWidth: 640, minHeight: 480)
        .task {
            if let appModel {
                model.updateCapabilities(appModel.capabilities)
            }
            await model.load()
        }
        .onChange(of: appModel?.connection) { _, state in
            guard case .connected(let capabilities) = state else { return }
            model.updateCapabilities(capabilities)
            Task { await model.load() }
        }
        .confirmationDialog(
            "Clear pages?",
            isPresented: domainDialogPresented,
            titleVisibility: .visible
        ) {
            Button("Clear Pages", role: .destructive) {
                guard let domain = pendingDomain else { return }
                pendingDomain = nil
                Task { await model.clearDomain(domain) }
            }
        } message: {
            Text(verbatim: "This removes every cached page from \(pendingDomain ?? "this domain"). It can't be undone.")
        }
        .confirmationDialog(
            "Clear entire cache?",
            isPresented: $confirmingClearAll,
            titleVisibility: .visible
        ) {
            Button("Clear Cache", role: .destructive) {
                Task { await model.clearAll() }
            }
        } message: {
            Text("This removes every cached page except pins. It can't be undone.")
        }
    }

    // MARK: heading

    private var heading: some View {
        HStack(alignment: .top, spacing: 12) {
            VStack(alignment: .leading, spacing: 5) {
                NebulaEyebrow(text: "LOCAL WEB INDEX")
                Text("Index")
                    .font(Nebula.display(37))
                    .tracking(-1.65)
                    .foregroundStyle(Nebula.text)
                    .accessibilityAddTraits(.isHeader)
                Text("Search and maintain the pages stored on this device.")
                    .font(Nebula.body(14, .regular))
                    .foregroundStyle(Nebula.muted)
            }
            Spacer(minLength: 12)
            HStack(spacing: 8) {
                quietButton("Clear cache\u{2026}") { confirmingClearAll = true }
                Button("Add URL") { withAnimation(Nebula.Motion.standard) { adding.toggle() } }
                    .buttonStyle(NebulaPrimaryButtonStyle())
            }
        }
    }

    private func quietButton(_ title: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Text(verbatim: title)
                .font(Nebula.body(14, .semibold))
                .foregroundStyle(Nebula.text)
                .padding(.horizontal, 16)
                .frame(height: 44)
                .nebulaGlass(radius: Nebula.radius12, fill: 0.9)
        }
        .buttonStyle(.plain)
    }

    private var addPanel: some View {
        HStack(spacing: 10) {
            Image(systemName: "link")
                .foregroundStyle(Nebula.accent)
                .accessibilityHidden(true)
            TextField("https://\u{2026}", text: $addURL)
                .textFieldStyle(.plain)
                .font(Nebula.body(14, .medium))
                .onSubmit(add)
            Button("Index page") { add() }
                .buttonStyle(NebulaPrimaryButtonStyle())
                .disabled(trimmed(addURL).isEmpty)
        }
        .padding(.leading, 14)
        .padding(.trailing, 6)
        .frame(height: 56)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.72)
    }

    private var filterField: some View {
        HStack(spacing: 10) {
            Image(systemName: "magnifyingglass")
                .font(.system(size: 13))
                .foregroundStyle(Nebula.muted)
                .accessibilityHidden(true)
            TextField("Find a site", text: $filter)
                .textFieldStyle(.plain)
                .font(Nebula.body(14, .regular))
        }
        .padding(.horizontal, 14)
        .frame(height: 44)
        .nebulaGlass(radius: Nebula.radius12, fill: 0.7)
    }

    // MARK: table

    private var shown: [DomainDTO] {
        let query = filter.trimmingCharacters(in: .whitespaces).lowercased()
        guard !query.isEmpty else { return model.domains }
        return model.domains.filter { $0.domain.lowercased().contains(query) }
    }

    private var table: some View {
        VStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 3) {
                Text(verbatim: summary)
                    .font(Nebula.body(19, .semibold))
                    .foregroundStyle(Nebula.text)
                if let status = model.status {
                    Text(verbatim: "\(Self.size(status.dbBytes)) of \(Self.size(status.budgetBytes)) used")
                        .font(Nebula.body(12, .medium))
                        .foregroundStyle(Nebula.muted)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 15)
            .padding(.vertical, 12)
            Divider().overlay(Nebula.line)
            row(["Site", "Pages", "Size", "Last fetched", ""])
            if shown.isEmpty {
                Text(model.domains.isEmpty ? "Nothing is indexed yet." : "No site matches.")
                    .font(Nebula.body(13, .medium))
                    .foregroundStyle(Nebula.muted)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(15)
            }
            ForEach(Array(shown.enumerated()), id: \.element.domain) { index, domain in
                Divider().overlay(Nebula.line.opacity(0.7))
                domainRow(domain)
                    .nebulaAppear(delay: min(Double(index) * 0.03, 0.18))
            }
            Divider().overlay(Nebula.line)
            HStack {
                Text(verbatim: "Showing \(shown.count) of \(model.domains.count)\(model.hasMoreDomains ? "+" : "") sites")
                    .font(Nebula.body(12, .regular))
                    .foregroundStyle(Nebula.muted)
                Spacer()
                if model.hasMoreDomains {
                    quietButton("Load more") { Task { await model.loadMoreDomains() } }
                }
            }
            .padding(15)
        }
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6, raised: true)
    }

    private func row(_ cells: [String]) -> some View {
        HStack(spacing: 12) {
            Text(verbatim: cells[0]).frame(maxWidth: .infinity, alignment: .leading)
            Text(verbatim: cells[1]).frame(width: 70, alignment: .trailing)
            Text(verbatim: cells[2]).frame(width: 90, alignment: .trailing)
            Text(verbatim: cells[3]).frame(width: 130, alignment: .leading)
            Text(verbatim: cells[4]).frame(width: 70, alignment: .trailing)
        }
        .font(Nebula.body(12, .semibold))
        .foregroundStyle(Nebula.muted)
        .padding(.horizontal, 15)
        .frame(height: 32)
        .background(Nebula.chrome.opacity(0.5))
    }

    private func domainRow(_ domain: DomainDTO) -> some View {
        HStack(spacing: 12) {
            HStack(spacing: 10) {
                Image(systemName: "doc.text")
                    .font(.system(size: 13))
                    .foregroundStyle(Nebula.muted)
                    .accessibilityHidden(true)
                Text(verbatim: domain.domain)
                    .font(Nebula.body(14, .semibold))
                    .foregroundStyle(Nebula.text)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            Text(verbatim: domain.documents.formatted())
                .frame(width: 70, alignment: .trailing)
            Text(verbatim: Self.size(domain.bytes))
                .frame(width: 90, alignment: .trailing)
            Text(verbatim: Labels.retrieval(domain.lastFetched, now: .now))
                .frame(width: 130, alignment: .leading)
            Button {
                pendingDomain = domain.domain
            } label: {
                Text("Clear")
                    .font(Nebula.body(13, .semibold))
                    .foregroundStyle(Nebula.accent)
            }
            .buttonStyle(.plain)
            .frame(width: 70, alignment: .trailing)
            .accessibilityLabel("Clear pages from \(domain.domain)")
        }
        .font(Nebula.body(13, .medium))
        .foregroundStyle(Nebula.text)
        .padding(.horizontal, 15)
        .frame(height: 46)
    }

    // MARK: pins

    private var pins: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Pins")
                .font(Nebula.body(18, .semibold))
                .foregroundStyle(Nebula.text)
            ForEach(model.pins, id: \.url) { pin in
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(verbatim: pin.title)
                            .font(Nebula.body(13, .semibold))
                            .foregroundStyle(Nebula.text)
                        Text(verbatim: pin.url)
                            .font(Nebula.mono(11))
                            .foregroundStyle(Nebula.muted)
                            .lineLimit(1)
                    }
                    Spacer()
                    Button("Remove") { Task { await model.unpin(url: pin.url) } }
                        .buttonStyle(.plain)
                        .font(Nebula.body(13, .semibold))
                        .foregroundStyle(Nebula.accent)
                }
            }
            HStack {
                TextField("Pin a page", text: $pinURL)
                    .textFieldStyle(.plain)
                    .font(Nebula.body(13, .regular))
                    .onSubmit(addPin)
                Button("Pin") { addPin() }
                    .buttonStyle(.plain)
                    .font(Nebula.body(13, .semibold))
                    .foregroundStyle(Nebula.accent)
                    .disabled(trimmed(pinURL).isEmpty)
            }
        }
        .padding(15)
        .frame(maxWidth: .infinity, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6)
    }

    // MARK: helpers

    private var domainDialogPresented: Binding<Bool> {
        Binding(
            get: { pendingDomain != nil },
            set: { if !$0 { pendingDomain = nil } }
        )
    }

    private func add() {
        let url = trimmed(addURL)
        guard !url.isEmpty else { return }
        addURL = ""
        Task { await model.refresh(url: url) }
    }

    private func addPin() {
        let url = trimmed(pinURL)
        guard !url.isEmpty else { return }
        pinURL = ""
        Task { await model.pin(url: url) }
    }

    private func trimmed(_ text: String) -> String {
        text.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var summary: String {
        guard let status = model.status else { return "Index" }
        return "\(status.documents.formatted()) page\(status.documents == 1 ? "" : "s")"
    }

    private static func size(_ bytes: UInt64) -> String {
        if bytes % 1_000_000_000 == 0 { return "\(bytes / 1_000_000_000) GB" }
        return "\(bytes / 1_000_000) MB"
    }
}
