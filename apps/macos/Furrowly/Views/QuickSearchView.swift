import FurrowlyKit
import SwiftUI

/// The small floating search panel: a field and up to five local results, opened from the menu bar.
struct QuickSearchView: View {
    @Bindable var model: SearchViewModel
    @Environment(\.dismiss) private var dismiss
    @Environment(\.openWindow) private var openWindow
    @Environment(AppModel.self) private var appModel: AppModel?
    @FocusState private var fieldFocused: Bool
    @State private var selection = 0
    /// The trimmed query whose search has finished. A mismatch with the field means a search is pending.
    @State private var settledQuery = ""

    private var trimmed: String { model.query.trimmingCharacters(in: .whitespacesAndNewlines) }
    /// True while the field's text has not yet had its own search finish.
    private var pending: Bool { model.isSearching || settledQuery != trimmed }
    private var rows: [SearchResultDTO] { Array(model.results.prefix(5)) }
    private var selected: Int { min(selection, max(rows.count - 1, 0)) }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            header
            searchField
            caption
            content
            footer
        }
        .padding(16)
        .frame(minWidth: 360, idealWidth: 560, maxWidth: 600, alignment: .topLeading)
        .nebulaGlass(radius: Nebula.radius24, fill: 0.64, raised: true, style: .frosted)
        .onAppear { fieldFocused = true }
        .onChange(of: model.results) { _, _ in selection = 0 }
        .onKeyPress(.upArrow) { move(-1); return .handled }
        .onKeyPress(.downArrow) { move(1); return .handled }
        .onKeyPress(.escape) {
            if !DemoMode.isOn {
                model.query = ""
                settledQuery = ""
                selection = 0
                model.clear()
            }
            dismiss()
            return .handled
        }
    }

    // MARK: header and field

    private var header: some View {
        HStack(spacing: 10) {
            Image("FurrowlyMark")
                .interpolation(.high)
                .resizable()
                .frame(width: 22, height: 22)
                .accessibilityHidden(true)
            NebulaEyebrow(text: "FURROWLY QUICK SEARCH")
            Spacer()
            Text(verbatim: "Esc")
                .font(Nebula.mono(10))
                .foregroundStyle(Nebula.mutedStrong)
                .padding(.horizontal, 7)
                .padding(.vertical, 3)
                .background(Nebula.chrome, in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
                .accessibilityHidden(true)
        }
    }

    private var searchField: some View {
        HStack(spacing: 12) {
            Image(systemName: "magnifyingglass")
                .font(Nebula.body(17, .medium))
                .foregroundStyle(Nebula.mutedStrong)
                .accessibilityHidden(true)
            TextField("Search your saved pages", text: $model.query)
                .textFieldStyle(.plain)
                .font(Nebula.body(16, .medium))
                .foregroundStyle(Nebula.text)
                .focused($fieldFocused)
                .onSubmit {
                    if !pending, rows.indices.contains(selected) {
                        open(rows[selected])
                    } else {
                        let submitted = trimmed
                        guard !submitted.isEmpty else {
                            settledQuery = ""
                            model.clear()
                            return
                        }
                        Task {
                            await model.submit()
                            if trimmed == submitted { settledQuery = submitted }
                        }
                    }
                }
                .task(id: model.query) {
                    let current = trimmed
                    guard !current.isEmpty else {
                        settledQuery = ""
                        model.clear()
                        return
                    }
                    // Same 150 ms debounce as SearchView: each keystroke cancels the previous wait.
                    do { try await Task.sleep(for: .milliseconds(150)) } catch { return }
                    await model.submit()
                    if trimmed == current { settledQuery = current }
                }
            if model.isSearching {
                ProgressView()
                    .controlSize(.small)
            }
        }
        .padding(.horizontal, 16)
        .frame(height: 44)
        .nebulaGlass(radius: Nebula.radius12, fill: 0.72, style: .frosted)
        .nebulaFieldFocus(fieldFocused)
    }

    // MARK: caption

    private var caption: some View {
        HStack {
            if !trimmed.isEmpty, !model.results.isEmpty {
                Text(verbatim: "\(model.results.count) local \(model.results.count == 1 ? "result" : "results")")
                    .font(Nebula.body(12, .semibold))
            }
            Spacer()
            Text(verbatim: "Only on this device")
                .font(Nebula.body(12, .semibold))
                .foregroundStyle(Nebula.green)
        }
        .foregroundStyle(Nebula.mutedStrong)
    }

    // MARK: content

    /// Results when there are any; otherwise one line of state copy. Never blank.
    @ViewBuilder private var content: some View {
        if coreDown {
            stateLine("Furrowly isn\u{2019}t running, so search is paused. Open Furrowly to retry.", danger: true)
        } else if trimmed.isEmpty {
            stateLine("Type to search pages saved on this device")
        } else if pending, rows.isEmpty {
            stateLine("Matching \u{201C}\(trimmed)\u{201D} against saved titles and passages.")
        } else if let errorMessage = model.errorMessage, rows.isEmpty {
            Text(verbatim: "Couldn\u{2019}t run this search. \(errorMessage)")
                .font(Nebula.body(13, .regular))
                .foregroundStyle(Nebula.dangerText)
                .fixedSize(horizontal: false, vertical: true)
                .padding(.vertical, 6)
        } else if rows.isEmpty {
            stateLine("No saved pages match \u{201C}\(trimmed)\u{201D}. Try a shorter query.")
        } else {
            VStack(spacing: 4) {
                ForEach(Array(rows.enumerated()), id: \.element.url) { index, result in
                    resultRow(result, isSelected: index == selected)
                        .onHover { if $0 { selection = index } }
                }
            }
        }
    }

    private var coreDown: Bool {
        if case .unavailable? = appModel?.connection { return true }
        return false
    }

    private func stateLine(_ text: String, danger: Bool = false) -> some View {
        Text(verbatim: text)
            .font(Nebula.body(13, .regular))
            .foregroundStyle(danger ? Nebula.dangerText : Nebula.mutedStrong)
            .fixedSize(horizontal: false, vertical: true)
            .padding(.vertical, 6)
    }

    private func resultRow(_ result: SearchResultDTO, isSelected: Bool) -> some View {
        Button { open(result) } label: {
            HStack(spacing: 12) {
                Image(systemName: "magnifyingglass")
                    .font(Nebula.body(13, .medium))
                    .foregroundStyle(isSelected ? Nebula.accentText : Nebula.mutedStrong)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: result.title.isEmpty ? ResultCard.displayURL(result.url) : result.title)
                        .font(Nebula.body(14, .semibold))
                        .foregroundStyle(isSelected ? Nebula.accentText : Nebula.text)
                        .lineLimit(1)
                    Text(verbatim: ResultCard.displayURL(result.url))
                        .font(Nebula.mono(11))
                        .foregroundStyle(Nebula.mutedStrong)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
                Spacer(minLength: 8)
                Image(systemName: "arrow.up.right")
                    .font(Nebula.body(11, .semibold))
                    .foregroundStyle(Nebula.mutedStrong)
                    .accessibilityHidden(true)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 9)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                isSelected ? Nebula.tint : Color.clear,
                in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
            )
            .contentShape(RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
        }
        .buttonStyle(.plain)
        .nebulaFocusRing()
        .nebulaMotion(isSelected, Nebula.Motion.fast)
    }

    // MARK: footer

    private var footer: some View {
        Text(verbatim: "\u{2191} \u{2193} Move  \u{00B7}  \u{21A9} Open  \u{00B7}  Esc Close")
            .font(Nebula.body(11, .medium))
            .foregroundStyle(Nebula.mutedStrong)
            .frame(maxWidth: .infinity, alignment: .center)
    }

    // MARK: actions

    private func move(_ delta: Int) {
        guard !rows.isEmpty else { return }
        selection = min(max(selected + delta, 0), rows.count - 1)
    }

    /// Opens a web result in the reader and closes the panel, keeping results so Back restores them.
    private func open(_ result: SearchResultDTO) {
        guard let url = ResultCard.webURL(result.url) else { return }
        openWindow(id: "reader", value: ReaderTarget(url: url, untrusted: false, fromQuickSearch: true))
        dismiss()
    }
}
