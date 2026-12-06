import FurrowlyKit
import SwiftUI

extension DomainDTO: @retroactive Identifiable {
    public var id: String { domain }
}

struct IndexView: View {
    let model: IndexViewModel

    @Environment(AppModel.self) private var appModel: AppModel?
    @State private var refreshURL = ""
    @State private var pinURL = ""
    @State private var selection = Set<String>()
    @State private var pendingDomain: String?
    @State private var confirmingClearAll = false

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            header
            if let message = model.message {
                Text(verbatim: message)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }
            domainsTable
            refreshSection
            if model.showsPins {
                pinsSection
            }
        }
        .padding(16)
        .frame(minWidth: 680, minHeight: 520)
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

    private var header: some View {
        HStack(alignment: .firstTextBaseline) {
            if let status = model.status {
                Text(verbatim: summary(status))
                    .font(.title3)
            } else {
                Text("Index")
                    .font(.title3)
            }
            Spacer()
            Button("Clear entire cache…") {
                confirmingClearAll = true
            }
        }
    }

    private var domainsTable: some View {
        VStack(alignment: .leading, spacing: 6) {
            Table(model.domains, selection: $selection) {
                TableColumn("Domain") { domain in
                    Text(verbatim: domain.domain)
                }
                TableColumn("Pages") { domain in
                    Text(verbatim: domain.documents.formatted())
                }
                TableColumn("Size") { domain in
                    Text(verbatim: Self.size(domain.bytes))
                }
                TableColumn("Last fetched") { domain in
                    Text(verbatim: Labels.retrieval(domain.lastFetched, now: .now))
                }
            }
            .contextMenu(forSelectionType: String.self) { selection in
                if let domain = selection.first {
                    Button {
                        pendingDomain = domain
                    } label: {
                        Text(verbatim: "Clear pages from \(domain)…")
                    }
                }
            }
            if model.hasMoreDomains {
                Button("Load More") {
                    Task { await model.loadMoreDomains() }
                }
            }
        }
    }

    private var refreshSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Refresh a page")
                .font(.headline)
            HStack {
                TextField("https://…", text: $refreshURL)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit(refresh)
                Button("Refresh") { refresh() }
                    .disabled(trimmed(refreshURL).isEmpty)
            }
        }
    }

    private var pinsSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Pins")
                .font(.headline)
            ForEach(model.pins, id: \.url) { pin in
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(verbatim: pin.title)
                        Text(verbatim: pin.url)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Remove") {
                        Task { await model.unpin(url: pin.url) }
                    }
                }
            }
            HStack {
                TextField("Pin a page", text: $pinURL)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit(addPin)
                Button("Pin") { addPin() }
                    .disabled(trimmed(pinURL).isEmpty)
            }
        }
    }

    private var domainDialogPresented: Binding<Bool> {
        Binding(
            get: { pendingDomain != nil },
            set: { if !$0 { pendingDomain = nil } }
        )
    }

    private func refresh() {
        let url = trimmed(refreshURL)
        guard !url.isEmpty else { return }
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

    private func summary(_ status: IndexStatusDTO) -> String {
        let pages = "\(status.documents.formatted()) page\(status.documents == 1 ? "" : "s")"
        return "\(pages) · \(Self.size(status.dbBytes)) of \(Self.size(status.budgetBytes))"
    }

    private static func size(_ bytes: UInt64) -> String {
        if bytes % 1_000_000_000 == 0 { return "\(bytes / 1_000_000_000) GB" }
        return "\(bytes / 1_000_000) MB"
    }
}
