import FurrowlyKit
import SwiftUI

/// Monitors: the pages and searches the core watches, what changed, and the alert history.
/// Titles, URLs, queries, summaries and diff lines come from the core and the web: they render verbatim.
struct MonitorsView: View {
    let model: MonitorsViewModel

    @Environment(AppModel.self) private var appModel: AppModel?
    @State private var tab: MonitorTab = .pages
    @State private var selectedID: String?
    @State private var adding = false
    @State private var confirmingRemove = false
    @State private var isCompact = false
    @Environment(ToastCenter.self) private var toasts: ToastCenter?

    /// First load in flight: the watch list shows placeholder rows.
    private var loading: Bool { model.isLoading && !model.hasLoaded }

    private enum MonitorTab: String, CaseIterable, Identifiable {
        case pages, searches, history

        var id: String { rawValue }

        var title: String {
            switch self {
            case .pages: return "Watched pages"
            case .searches: return "Watched searches"
            case .history: return "Alert history"
            }
        }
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
                if !model.hasTools {
                    notice("Monitor tools aren\u{2019}t available in this core connection.")
                } else if model.pages.isEmpty, model.searches.isEmpty, !model.isLoading {
                    notice("No monitors yet. Add a page or a search and Furrowly checks it on its schedule.")
                } else {
                    content
                        .id(tab)
                        .transition(.opacity)
                        .nebulaMotion(tab, Nebula.Motion.standard)
                }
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
        .sheet(isPresented: $adding) {
            AddMonitorSheet(model: model)
        }
        .confirmationDialog(
            "Remove this monitor?",
            isPresented: $confirmingRemove,
            titleVisibility: .visible
        ) {
            Button("Remove", role: .destructive) {
                guard let id = selected?.id else { return }
                Task {
                    await model.remove(id: id)
                    toasts?.show(model.errorMessage ?? "Monitor removed.")
                }
            }
        } message: {
            Text("Furrowly stops checking this item. You can add it again later.")
        }
    }

    // MARK: heading

    private var heading: some View {
        HStack(alignment: .top, spacing: 12) {
            VStack(alignment: .leading, spacing: 5) {
                NebulaEyebrow(text: "CHANGE TRACKING")
                Text("Monitors")
                    .font(Nebula.display(37))
                    .tracking(-1.15)
                    .foregroundStyle(Nebula.text)
                    .accessibilityAddTraits(.isHeader)
                Text("Watch web pages and searches for changes in your index.")
                    .font(Nebula.body(14, .regular))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            Spacer(minLength: 12)
            Button("Add monitor") { adding = true }
                .buttonStyle(NebulaPrimaryButtonStyle())
                .nebulaFocusRing()
                .disabled(!model.hasTools)
        }
    }

    private var tabBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 6) {
                ForEach(MonitorTab.allCases) { item in
                    tabButton(item)
                }
            }
            .fixedSize()
        }
    }

    private func tabButton(_ item: MonitorTab) -> some View {
        let selected = tab == item
        return Button {
            tab = item
        } label: {
            Text(verbatim: item.title)
                .font(Nebula.body(13, .semibold))
                .foregroundStyle(selected ? Nebula.text : Nebula.mutedStrong)
                .padding(.horizontal, 14)
                .frame(height: 32)
                .background {
                    if selected {
                        Color.clear.nebulaGlass(radius: Nebula.radius12, fill: 0.9)
                    }
                }
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .nebulaFocusRing()
        .accessibilityAddTraits(selected ? .isSelected : [])
    }

    // MARK: content

    @ViewBuilder private var content: some View {
        switch tab {
        case .pages:
            VStack(alignment: .leading, spacing: 15) {
                watched(model.pages, emptyText: "No pages watched yet.")
                history(limit: 6)
            }
        case .searches:
            VStack(alignment: .leading, spacing: 15) {
                watched(model.searches, emptyText: "No searches watched yet.")
                history(limit: 6)
            }
        case .history:
            history(limit: nil)
        }
    }

    private var items: [MonitorItem] {
        tab == .searches ? model.searches : model.pages
    }

    private var selected: MonitorItem? {
        items.first { $0.id == selectedID } ?? items.first
    }

    private func watched(_ list: [MonitorItem], emptyText: String) -> some View {
        Group {
            if isCompact {
                VStack(alignment: .leading, spacing: 12) {
                    watchList(list, emptyText: emptyText)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    detail(selected)
                        .frame(maxWidth: .infinity, alignment: .topLeading)
                }
            } else {
                HStack(alignment: .top, spacing: 12) {
                    watchList(list, emptyText: emptyText)
                        .frame(width: 264)
                    detail(selected)
                        .frame(maxWidth: .infinity, alignment: .topLeading)
                }
            }
        }
    }

    private func watchList(_ list: [MonitorItem], emptyText: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            NebulaEyebrow(text: "WATCH LIST")
            Text(verbatim: tab == .searches ? "Searches" : "Pages")
                .font(Nebula.display(17))
                .foregroundStyle(Nebula.text)
                .padding(.bottom, 6)
            if loading {
                ForEach(0..<3, id: \.self) { _ in
                    NebulaSkeleton()
                        .padding(10)
                }
            } else if list.isEmpty {
                Text(verbatim: emptyText)
                    .font(Nebula.body(13, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            ForEach(list) { item in
                watchRow(item)
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6)
    }

    private func watchRow(_ item: MonitorItem) -> some View {
        let isSelected = selected?.id == item.id
        return Button {
            selectedID = item.id
        } label: {
            VStack(alignment: .leading, spacing: 2) {
                Text(verbatim: rowTitle(item))
                    .font(Nebula.body(13, .semibold))
                    .foregroundStyle(isSelected ? Nebula.accentText : Nebula.text)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Text(verbatim: rowDetail(item))
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
                    .lineLimit(1)
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                isSelected ? Nebula.tint : Color.clear,
                in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .nebulaFocusRing()
        .accessibilityAddTraits(isSelected ? .isSelected : [])
    }

    private func rowTitle(_ item: MonitorItem) -> String {
        item.isSearch ? "\"\(item.query ?? item.title)\"" : item.title
    }

    private func rowDetail(_ item: MonitorItem) -> String {
        if item.isSearch {
            if let event = item.latestChangeEvent, let at = item.latestChangeAt {
                return "\(event.added) new results \u{00B7} \(dayText(at))"
            }
        } else if let at = item.latestChangeAt {
            let when = Calendar.current.isDateInToday(at) ? "today" : dayText(at)
            return "Changed \(when) at \(clockText(at))"
        }
        if let checked = item.lastCheckAt {
            return "No change \u{00B7} checked at \(clockText(checked))"
        }
        return "Not checked yet"
    }

    // MARK: detail

    @ViewBuilder private func detail(_ item: MonitorItem?) -> some View {
        if let item {
            detailCard(item)
        } else {
            notice(tab == .searches ? "Add a search to see its results here." : "Add a page to see its updates here.")
        }
    }

    private func detailCard(_ item: MonitorItem) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            NebulaEyebrow(text: eyebrow(item))
            Text(verbatim: item.isSearch ? "\"\(item.query ?? item.title)\"" : item.title)
                .font(Nebula.display(24))
                .tracking(-0.4)
                .foregroundStyle(Nebula.text)
                .lineLimit(2)
            Text(verbatim: interval(item))
                .font(Nebula.body(13, .medium))
                .foregroundStyle(Nebula.mutedStrong)
            if let lastError = item.lastError {
                Text(verbatim: "Last check failed: \(lastError)")
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.dangerText)
                    .lineLimit(2)
            }
            changeBody(item)
            Spacer(minLength: 0)
            Rectangle().fill(Nebula.line.opacity(0.7)).frame(height: 1)
            HStack(spacing: 8) {
                Button("Check now") { Task { await model.checkNow(id: item.id) } }
                    .buttonStyle(NebulaPrimaryButtonStyle())
                    .nebulaFocusRing()
                    .disabled(model.isLoading)
                Spacer(minLength: 0)
                Button("Remove") { confirmingRemove = true }
                    .buttonStyle(NebulaQuietButtonStyle(foreground: Nebula.dangerText))
                    .nebulaFocusRing()
                    .disabled(model.isLoading)
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, minHeight: 300, alignment: .topLeading)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6, raised: true)
    }

    private func eyebrow(_ item: MonitorItem) -> String {
        let base = item.isSearch ? "SEARCH UPDATE" : "PAGE UPDATE"
        guard let at = item.latestChangeAt else { return item.isSearch ? "SEARCH" : "PAGE" }
        return "\(base)  /  \(dayText(at).uppercased())"
    }

    private func interval(_ item: MonitorItem) -> String {
        let label = "Check interval: \(item.intervalLabel.lowercased())"
        guard !item.isSearch else { return label }
        return "\(item.host ?? item.url ?? "") \u{00B7} \(label)"
    }

    @ViewBuilder private func changeBody(_ item: MonitorItem) -> some View {
        if let event = item.latestChangeEvent {
            if item.isSearch {
                diffColumn(title: "NEW RESULTS", lines: event.afterLines, color: Nebula.green, marker: "+ ")
            } else if isCompact {
                VStack(alignment: .leading, spacing: 12) {
                    diffColumn(
                        title: "BEFORE \u{00B7} \(previousStamp(for: event))",
                        lines: event.beforeLines, color: Nebula.dangerText, marker: "\u{2212} "
                    )
                    diffColumn(
                        title: "AFTER \u{00B7} \(stampText(event.at))",
                        lines: event.afterLines, color: Nebula.green, marker: "+ "
                    )
                }
            } else {
                HStack(alignment: .top, spacing: 12) {
                    diffColumn(
                        title: "BEFORE \u{00B7} \(previousStamp(for: event))",
                        lines: event.beforeLines, color: Nebula.dangerText, marker: "\u{2212} "
                    )
                    diffColumn(
                        title: "AFTER \u{00B7} \(stampText(event.at))",
                        lines: event.afterLines, color: Nebula.green, marker: "+ "
                    )
                }
            }
        } else {
            Text("No changes recorded yet.")
                .font(Nebula.body(13, .semibold))
                .foregroundStyle(Nebula.text)
            if let checked = item.lastCheckAt {
                Text(verbatim: "Last checked \(stampText(checked))")
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
            } else {
                Text("Not checked yet")
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
            }
        }
    }

    private func diffColumn(title: String, lines: [String], color: Color, marker: String) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(verbatim: title)
                .font(Nebula.mono(11))
                .tracking(1.0)
                .foregroundStyle(Nebula.mutedStrong)
                .lineLimit(1)
            if lines.isEmpty {
                Text("\u{2014}")
                    .font(Nebula.body(13, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            ForEach(Array(lines.prefix(3).enumerated()), id: \.offset) { _, line in
                Text(verbatim: marker + line)
                    .font(Nebula.body(13, .medium))
                    .foregroundStyle(color)
                    .lineLimit(2)
                    .textSelection(.enabled)
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius12, fill: 0.5)
    }

    /// The time of the event before `event` for the same monitor, if the core has one.
    private func previousStamp(for event: MonitorEventItem) -> String {
        let earlier = model.events
            .filter { $0.monitorID == event.monitorID && $0.at < event.at }
            .map(\.at)
            .max()
        return earlier.map(stampText) ?? "Previous snapshot"
    }

    // MARK: history

    private func history(limit: Int?) -> some View {
        let all = model.events.sorted { $0.at > $1.at }
        let shown = limit.map { Array(all.prefix($0)) } ?? all
        let changes = model.events.filter { $0.kind == "change" }.count
        let countLabel = changes == 0 && !all.isEmpty
            ? "\(all.count) event\(all.count == 1 ? "" : "s") · 0 changes"
            : "\(changes) recent change\(changes == 1 ? "" : "s")"
        return VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Alert history")
                    .font(Nebula.display(18))
                    .foregroundStyle(Nebula.text)
                Spacer()
                Text(verbatim: countLabel)
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            if shown.isEmpty, model.isLoading {
                NebulaSkeleton()
                    .padding(.vertical, 6)
            } else if shown.isEmpty {
                Text("No changes yet. Changes show here once a check finds one.")
                    .font(Nebula.body(13, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
                    .padding(.vertical, 6)
            }
            ForEach(shown) { event in
                divider
                historyRow(event)
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6)
    }

    private func historyRow(_ event: MonitorEventItem) -> some View {
        let monitor = monitor(for: event.monitorID)
        let summary = Labels.monitorSummary(event.summary)
        let title: String
        if let monitor {
            title = monitor.isSearch
                ? "\(kindLabel(event.kind)) \u{00B7} \"\(monitor.query ?? monitor.title)\""
                : "\(kindLabel(event.kind)) \u{00B7} \(monitor.title)"
        } else {
            title = "\(kindLabel(event.kind)) \u{00B7} \(event.monitorID)"
        }
        return Button {
            guard let monitor else { return }
            tab = monitor.isSearch ? .searches : .pages
            selectedID = monitor.id
        } label: {
            HStack(alignment: .top, spacing: 12) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: title)
                        .font(Nebula.body(13, .semibold))
                        .foregroundStyle(Nebula.text)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Text(verbatim: summary)
                        .font(Nebula.body(12, .medium))
                        .foregroundStyle(Nebula.mutedStrong)
                        .lineLimit(2)
                }
                Spacer(minLength: 12)
                Text(verbatim: stampText(event.at))
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
                    .monospacedDigit()
            }
            .padding(.vertical, 4)
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .nebulaFocusRing()
        .disabled(monitor == nil)
    }

    private func monitor(for id: String) -> MonitorItem? {
        (model.pages + model.searches).first { $0.id == id }
    }

    private func kindLabel(_ kind: String) -> String {
        switch kind {
        case "change": return "Page updated"
        case "baseline": return "First snapshot"
        case "error": return "Check failed"
        case "recovered": return "Recovered"
        case "flapping": return "Changing often"
        default: return kind.capitalized
        }
    }

    // MARK: shared pieces

    private func notice(_ text: String) -> some View {
        Text(verbatim: text)
            .font(Nebula.body(13, .medium))
            .foregroundStyle(Nebula.mutedStrong)
            .padding(16)
            .frame(maxWidth: .infinity, alignment: .leading)
            .nebulaGlass(radius: Nebula.radius16, fill: 0.6)
    }

    private var divider: some View {
        Rectangle().fill(Nebula.line.opacity(0.7)).frame(height: 1)
    }
}

/// Dates in the list read as the design does: "today", "May 14", "9:14 AM".
private func clockText(_ date: Date) -> String {
    date.formatted(.dateTime.hour().minute())
}

private func dayText(_ date: Date) -> String {
    date.formatted(.dateTime.month(.abbreviated).day())
}

private func stampText(_ date: Date) -> String {
    "\(dayText(date)), \(clockText(date))"
}

/// Adds a page or a search and how often to check it.
private struct AddMonitorSheet: View {
    let model: MonitorsViewModel

    @Environment(\.dismiss) private var dismiss
    @Environment(ToastCenter.self) private var toasts: ToastCenter?
    @State private var isSearch = false
    @State private var target = ""
    @State private var intervalSecs = 86_400
    @FocusState private var targetFocused: Bool

    private static let intervals: [(label: String, secs: Int)] = [
        ("15m", 900), ("1h", 3_600), ("6h", 21_600), ("1d", 86_400), ("7d", 604_800),
    ]

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            NebulaEyebrow(text: "CHANGE TRACKING")
            Text("Add monitor")
                .font(Nebula.display(24))
                .tracking(-0.4)
                .foregroundStyle(Nebula.text)
            Picker("Watch", selection: $isSearch) {
                Text("Page").tag(false)
                Text("Search").tag(true)
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            TextField(isSearch ? "Search query" : "https://\u{2026}", text: $target)
                .textFieldStyle(.plain)
                .font(Nebula.body(14, .medium))
                .focused($targetFocused)
                .padding(.horizontal, 14)
                .frame(height: 44)
                .nebulaGlass(radius: Nebula.radius12, fill: 0.7)
                .nebulaFieldFocus(targetFocused)
                .onSubmit(add)
            Picker("Check every", selection: $intervalSecs) {
                ForEach(Self.intervals, id: \.secs) { option in
                    Text(verbatim: option.label).tag(option.secs)
                }
            }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                    .buttonStyle(NebulaQuietButtonStyle())
                    .nebulaFocusRing()
                    .keyboardShortcut(.cancelAction)
                Button("Add", action: add)
                    .buttonStyle(NebulaPrimaryButtonStyle())
                    .nebulaFocusRing()
                    .keyboardShortcut(.defaultAction)
                    .disabled(trimmed.isEmpty)
            }
        }
        .padding(24)
        .frame(width: 440)
        .background(NebulaBackground())
    }

    private var trimmed: String {
        target.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private func add() {
        let text = trimmed
        guard !text.isEmpty else { return }
        let search = isSearch
        let secs = intervalSecs
        dismiss()
        Task {
            if search {
                await model.addSearch(query: text, intervalSecs: secs)
            } else {
                await model.addPage(url: text, intervalSecs: secs)
            }
            toasts?.show(model.errorMessage ?? (search ? "Search monitor added." : "Page monitor added."))
        }
    }
}
