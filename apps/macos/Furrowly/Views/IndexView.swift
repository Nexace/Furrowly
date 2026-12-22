import FurrowlyKit
import SwiftUI

extension DomainDTO: @retroactive Identifiable {
    public var id: String { domain }
}

/// The index: what is stored on this device, by site. Every row is a real domain the core reports.
struct IndexView: View {
    let model: IndexViewModel

    @Environment(AppModel.self) private var appModel: AppModel?
    @Environment(\.openWindow) private var openWindow
    @State private var addURL = ""
    @State private var pinURL = ""
    @State private var filter = ""
    @State private var expandedDomain: String?
    @State private var pendingDomain: String?
    @State private var confirmingClearAll = false
    @State private var adding = false
    @State private var addError: String?
    @State private var isCompact = false
    @FocusState private var addFocused: Bool
    @FocusState private var filterFocused: Bool
    @FocusState private var pinFocused: Bool
    @Environment(ToastCenter.self) private var toasts: ToastCenter?

    /// First load in flight: show placeholder rows instead of empty-state text.
    private var loading: Bool { model.isLoading && !model.hasLoaded }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                heading
                if adding { addPanel.transition(.opacity.combined(with: .offset(y: -6))) }
                if let message = model.message {
                    Text(verbatim: message)
                        .font(Nebula.body(13, .medium))
                        .foregroundStyle(Nebula.mutedStrong)
                        .textSelection(.enabled)
                }
                filterField
                table
                if model.showsPins { pins }
            }
            .padding(.horizontal, 24)
            .padding(.top, 24)
            .padding(.bottom, 20)
            .frame(maxWidth: .infinity, alignment: .leading)
            .nebulaMotion(adding, Nebula.Motion.standard)
            .nebulaScrollEnd()
        }
        .background {
            GeometryReader { proxy in
                Color.clear
                    .onAppear { isCompact = proxy.size.width < 680 }
                    .onChange(of: proxy.size.width) { _, width in
                        isCompact = width < 680
                    }
            }
        }
        .nebulaScrollFade()
        .frame(minWidth: 0, minHeight: 400)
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
        .onChange(of: addURL) { _, _ in addError = nil }
        .confirmationDialog(
            "Clear pages?",
            isPresented: domainDialogPresented,
            titleVisibility: .visible
        ) {
            Button("Clear Pages", role: .destructive) {
                guard let domain = pendingDomain else { return }
                pendingDomain = nil
                if expandedDomain == domain { expandedDomain = nil }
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
                expandedDomain = nil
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
                    .tracking(-1.15)
                    .foregroundStyle(Nebula.text)
                    .accessibilityAddTraits(.isHeader)
                Text("Search and maintain the pages stored on this device.")
                    .font(Nebula.body(14, .regular))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            Spacer(minLength: 12)
            HStack(spacing: 8) {
                Button("Clear cache\u{2026}") { confirmingClearAll = true }
                    .buttonStyle(NebulaQuietButtonStyle())
                    .nebulaFocusRing()
                Button("Add URL") { withAnimation(Nebula.Motion.standard) { adding.toggle() } }
                    .buttonStyle(NebulaPrimaryButtonStyle())
                    .nebulaFocusRing()
                    .accessibilityAddTraits(adding ? .isSelected : [])
            }
        }
    }

    private var addPanel: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 10) {
                Image(systemName: "link")
                    .foregroundStyle(Nebula.mutedStrong)
                    .accessibilityHidden(true)
                TextField("https://\u{2026}", text: $addURL)
                    .textFieldStyle(.plain)
                    .font(Nebula.body(14, .medium))
                    .focused($addFocused)
                    .onSubmit(add)
                Button("Index page") { add() }
                    .buttonStyle(NebulaPrimaryButtonStyle())
                    .nebulaFocusRing()
            }
            .padding(.leading, 14)
            .padding(.trailing, 6)
            .frame(height: 56)
            .nebulaGlass(radius: Nebula.radius16, fill: 0.72)
            .nebulaFieldFocus(addFocused, radius: Nebula.radius16)
            if let addError {
                Text(verbatim: addError)
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.dangerText)
                    .padding(.leading, 14)
            }
        }
    }

    private var filterField: some View {
        HStack(spacing: 10) {
            Image(systemName: "magnifyingglass")
                .font(Nebula.body(13, .regular))
                .foregroundStyle(Nebula.mutedStrong)
                .accessibilityHidden(true)
            TextField("Find a site", text: $filter)
                .textFieldStyle(.plain)
                .font(Nebula.body(14, .regular))
                .focused($filterFocused)
        }
        .padding(.horizontal, 14)
        .frame(height: 44)
        .nebulaGlass(radius: Nebula.radius12, fill: 0.7)
        .nebulaFieldFocus(filterFocused)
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
                    .font(Nebula.display(19))
                    .foregroundStyle(Nebula.text)
                if let status = model.status {
                    Text(verbatim: "\(Self.size(status.dbBytes)) of \(Self.size(status.budgetBytes)) used")
                        .font(Nebula.body(12, .medium))
                        .foregroundStyle(Nebula.mutedStrong)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 16)
            .padding(.vertical, 12)
            Divider().overlay(Nebula.line)
            NebulaTableRow(isHeader: true) {
                Text("Site").frame(maxWidth: .infinity, alignment: .leading)
                Text("Pages").frame(width: isCompact ? 52 : 70, alignment: .trailing)
                Text("Size").frame(width: isCompact ? 72 : 90, alignment: .trailing)
                if !isCompact {
                    Text("Last fetched").frame(width: 130, alignment: .leading)
                }
                Color.clear.frame(width: isCompact ? 52 : 70)
            }
            if loading {
                ForEach(0..<3, id: \.self) { _ in
                    Divider().overlay(Nebula.line.opacity(0.7))
                    NebulaSkeleton()
                        .padding(.horizontal, 16)
                        .frame(height: 46)
                }
            } else if shown.isEmpty, !(model.domains.isEmpty && model.message != nil) {
                // A failed load shows its error above the table, not the "nothing indexed" copy.
                Text(model.domains.isEmpty ? "Nothing is indexed yet." : "No site matches.")
                    .font(Nebula.body(13, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(16)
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
                    .foregroundStyle(Nebula.mutedStrong)
                Spacer()
                if model.hasMoreDomains {
                    Button("Load more") { Task { await model.loadMoreDomains() } }
                        .buttonStyle(NebulaQuietButtonStyle())
                        .nebulaFocusRing()
                        .disabled(model.isLoading)
                }
            }
            .padding(16)
        }
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6, raised: true)
    }

    private func domainRow(_ domain: DomainDTO) -> some View {
        let expanded = expandedDomain == domain.domain
        return VStack(spacing: 0) {
            NebulaTableRow {
                Button {
                    let expanding = !expanded
                    withAnimation(Nebula.Motion.fast) {
                        expandedDomain = expanding ? domain.domain : nil
                    }
                    if expanding && model.showsPages {
                        Task { await model.loadPages(for: domain.domain) }
                    }
                } label: {
                    HStack(spacing: 10) {
                        Image(systemName: expanded ? "chevron.down" : "chevron.right")
                            .font(Nebula.body(11, .semibold))
                            .foregroundStyle(Nebula.mutedStrong)
                            .frame(width: 12)
                            .accessibilityHidden(true)
                        Text(verbatim: domain.domain)
                            .font(Nebula.body(14, .semibold))
                            .foregroundStyle(Nebula.text)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .nebulaFocusRing()
                .accessibilityLabel(expanded ? "Collapse \(domain.domain)" : "Expand \(domain.domain)")
                Text(verbatim: domain.documents.formatted())
                    .frame(width: isCompact ? 52 : 70, alignment: .trailing)
                Text(verbatim: Self.size(domain.bytes))
                    .frame(width: isCompact ? 72 : 90, alignment: .trailing)
                if !isCompact {
                    Text(verbatim: Labels.retrieval(domain.lastFetched, now: .now))
                        .frame(width: 130, alignment: .leading)
                }
                NebulaTextAction(title: "Clear") { pendingDomain = domain.domain }
                    .frame(width: isCompact ? 52 : 70, alignment: .trailing)
                    .accessibilityLabel("Clear pages from \(domain.domain)")
            }
            if expanded {
                expandedContent(for: domain)
            }
        }
    }

    @ViewBuilder
    private func expandedContent(for domain: DomainDTO) -> some View {
        if !model.showsPages {
            HStack(spacing: 12) {
                Text(verbatim: "\(domain.documents.formatted()) page\(domain.documents == 1 ? "" : "s") · \(Self.size(domain.bytes)) stored")
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
                Spacer(minLength: 8)
                if let url = Self.domainURL(domain.domain) {
                    Button("Open in Reader") {
                        openWindow(id: "reader", value: ReaderTarget(url: url, untrusted: false))
                    }
                    .buttonStyle(NebulaQuietButtonStyle())
                    .nebulaFocusRing()
                }
            }
            .padding(.horizontal, isCompact ? 20 : 38)
            .padding(.vertical, 10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Nebula.chrome.opacity(0.35))
        } else if model.loadingPagesFor.contains(domain.domain) && model.domainPages[domain.domain] == nil {
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text("Loading saved pages\u{2026}")
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            .padding(.horizontal, isCompact ? 20 : 38)
            .padding(.vertical, 10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Nebula.chrome.opacity(0.35))
        } else if let pages = model.domainPages[domain.domain], !pages.isEmpty {
            VStack(spacing: 0) {
                ForEach(pages) { page in
                    pageRow(page, host: domain.domain)
                    Divider().overlay(Nebula.line.opacity(0.45))
                }
            }
            .background(Nebula.chrome.opacity(0.35))
        } else {
            Text("No saved pages returned for this site.")
                .font(Nebula.body(12, .medium))
                .foregroundStyle(Nebula.mutedStrong)
                .padding(.horizontal, isCompact ? 20 : 38)
                .padding(.vertical, 10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Nebula.chrome.opacity(0.35))
        }
    }

    private func pageRow(_ page: DomainPageDTO, host: String) -> some View {
        let displayTitle = page.title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? page.url : page.title
        return VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(verbatim: displayTitle)
                            .font(Nebula.body(13, .medium))
                            .foregroundStyle(Nebula.text)
                            .lineLimit(1)
                            .truncationMode(.tail)
                        if page.pinned {
                            NebulaPill(text: "Pinned")
                        }
                    }
                    Text(verbatim: page.url)
                        .font(Nebula.mono(11))
                        .foregroundStyle(Nebula.mutedStrong)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
                Spacer(minLength: 8)
                Text(verbatim: Labels.retrieval(page.fetchedAt, now: .now))
                    .font(Nebula.body(11, .regular))
                    .foregroundStyle(Nebula.mutedStrong)
                    .monospacedDigit()
            }
            HStack(spacing: 12) {
                if let url = URL(string: page.url) {
                    NebulaTextAction(title: "Open") {
                        openWindow(id: "reader", value: ReaderTarget(url: url, untrusted: false))
                    }
                }
                NebulaTextAction(title: "Re-index") {
                    Task {
                        await model.refresh(url: page.url, host: host)
                        toasts?.show(model.message ?? "Indexing finished.")
                    }
                }
                if model.showsPins {
                    NebulaTextAction(title: page.pinned ? "Unpin" : "Pin") {
                        Task {
                            if page.pinned {
                                await model.unpin(url: page.url)
                                toasts?.show(model.message ?? "Unpinned.")
                            } else {
                                await model.pin(url: page.url)
                                toasts?.show(model.message ?? "Pinned.")
                            }
                        }
                    }
                }
                if model.canForget {
                    NebulaTextAction(title: "Delete") {
                        Task {
                            await model.forget(url: page.url, host: host)
                            toasts?.show(model.message ?? "Page removed.")
                        }
                    }
                }
                Spacer(minLength: 0)
            }
        }
        .padding(.horizontal, isCompact ? 20 : 38)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private static func domainURL(_ domain: String) -> URL? {
        if domain.contains("://") { return URL(string: domain) }
        return URL(string: "https://\(domain)/")
    }

    // MARK: pins

    private var pins: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Pins")
                .font(Nebula.display(18))
                .foregroundStyle(Nebula.text)
            ForEach(model.pins, id: \.url) { pin in
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(verbatim: pin.title)
                            .font(Nebula.body(13, .semibold))
                            .foregroundStyle(Nebula.text)
                        Text(verbatim: pin.url)
                            .font(Nebula.mono(11))
                            .foregroundStyle(Nebula.mutedStrong)
                            .lineLimit(1)
                    }
                    Spacer()
                    NebulaTextAction(title: "Remove") { Task { await model.unpin(url: pin.url) } }
                }
            }
            HStack {
                TextField("Pin a page", text: $pinURL)
                    .textFieldStyle(.plain)
                    .font(Nebula.body(13, .regular))
                    .focused($pinFocused)
                    .onSubmit(addPin)
                Button("Pin") { addPin() }
                    .buttonStyle(NebulaQuietButtonStyle())
                    .nebulaFocusRing()
                    .disabled(trimmed(pinURL).isEmpty)
            }
            .nebulaFieldFocus(pinFocused)
        }
        .padding(16)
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
        if let problem = Self.urlProblem(url) {
            addError = problem
            return
        }
        addURL = ""
        Task {
            await model.refresh(url: url)
            toasts?.show(model.message ?? "Indexing finished.")
        }
    }

    /// Only http and https pages can be indexed; the add is never sent when this returns a message.
    static func urlProblem(_ text: String) -> String? {
        guard !text.isEmpty else { return "Enter a web address." }
        guard let url = URL(string: text), let scheme = url.scheme?.lowercased(), scheme == "http" || scheme == "https",
              url.host?.isEmpty == false
        else { return "Use a full web address that starts with https:// or http://." }
        return nil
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
        ByteCountFormatter.string(fromByteCount: Int64(clamping: bytes), countStyle: .file)
    }
}
