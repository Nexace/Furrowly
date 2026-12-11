import AppKit
import FurrowlyKit
import SwiftUI
import UniformTypeIdentifiers

/// Datasets: a list page turned into a table the user reviews and exports. Columns, cells and the title
/// come from the core and the web: they render verbatim. Extraction and export run on this device.
struct DatasetsView: View {
    let model: DatasetsViewModel

    @Environment(AppModel.self) private var appModel: AppModel?
    @State private var creating = false
    @State private var exportMessage: String?
    @Environment(ToastCenter.self) private var toasts: ToastCenter?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 15) {
                heading
                if let errorMessage = model.errorMessage {
                    Text(verbatim: errorMessage)
                        .font(Nebula.body(13, .regular))
                        .foregroundStyle(Nebula.dangerText)
                        .textSelection(.enabled)
                }
                if !model.hasTools {
                    notice("Dataset tools aren\u{2019}t available in this core connection.")
                } else if model.isLoading && !model.hasLoaded {
                    skeleton
                } else if let job = model.job {
                    jobCard(job)
                        .nebulaAppear()
                    if let table = model.table {
                        rowsCard(table, job: job)
                            .nebulaAppear(delay: 0.08)
                    }
                    footer
                } else {
                    notice("No dataset yet. Create one to extract a list page into a table.")
                }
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
            if let appModel {
                model.updateCapabilities(appModel.capabilities)
            }
            if model.job == nil, DemoMode.isOn {
                await model.load(id: "ds-demo")
            }
            if model.job?.isRunning == true {
                model.startPolling()
            }
        }
        .onDisappear {
            model.stop()
        }
        .onChange(of: appModel?.connection) { _, state in
            guard case .connected(let capabilities) = state else { return }
            model.updateCapabilities(capabilities)
        }
        .sheet(isPresented: $creating) {
            NewDatasetSheet(model: model)
        }
    }

    // MARK: heading

    private var heading: some View {
        HStack(alignment: .top, spacing: 12) {
            VStack(alignment: .leading, spacing: 5) {
                NebulaEyebrow(text: "STRUCTURED LOCAL DATA")
                Text("Datasets")
                    .font(Nebula.display(37))
                    .tracking(-1.15)
                    .foregroundStyle(Nebula.text)
                    .accessibilityAddTraits(.isHeader)
                Text("Turn a list page into a table you can review and export.")
                    .font(Nebula.body(14, .regular))
                    .foregroundStyle(Nebula.muted)
            }
            Spacer(minLength: 12)
            Button("New dataset") { creating = true }
                .buttonStyle(NebulaPrimaryButtonStyle())
                .nebulaFocusRing()
                .disabled(!model.hasTools)
        }
    }

    // MARK: job

    private var skeleton: some View {
        VStack(alignment: .leading, spacing: 14) {
            NebulaSkeleton(height: 22).frame(width: 260)
            HStack(spacing: 12) {
                NebulaSkeleton(height: 44)
                NebulaSkeleton(height: 44)
            }
            NebulaSkeleton(height: 6)
            ForEach(0..<2, id: \.self) { _ in
                NebulaSkeleton(height: 44)
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6, raised: true)
    }

    private func jobCard(_ job: DatasetJobItem) -> some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(alignment: .top, spacing: 12) {
                VStack(alignment: .leading, spacing: 4) {
                    Text(verbatim: DemoMode.isOn && model.job?.id == "ds-demo" ? "W3C accessibility standards" : job.title)
                        .font(Nebula.display(22))
                        .tracking(-0.2)
                        .foregroundStyle(Nebula.text)
                        .lineLimit(2)
                    if DemoMode.isOn && model.job?.id == "ds-demo" {
                        Text(verbatim: "Source list · w3.org/WAI/standards-guidelines/")
                            .font(Nebula.body(12, .medium))
                            .foregroundStyle(Nebula.mutedStrong)
                    }
                    if let note = job.stopped ?? job.notices.first {
                        Text(verbatim: note)
                            .font(Nebula.body(12, .medium))
                            .foregroundStyle(Nebula.mutedStrong)
                            .lineLimit(2)
                    }
                }
                Spacer(minLength: 12)
                statusPill(job)
            }
            HStack(spacing: 12) {
                readOnlyField("Fields", model.table.map { $0.columns.joined(separator: ", ") } ?? "\u{2014}")
                readOnlyField("Key column", DemoMode.isOn && model.job?.id == "ds-demo" ? "URL" : (model.table?.keyColumn ?? "\u{2014}"))
            }
            progress(job)
            if job.isRunning {
                HStack {
                    Button("Cancel extraction") {
                        Task {
                            await model.cancel()
                            toasts?.show(model.errorMessage ?? "Extraction cancelled.")
                        }
                    }
                    .buttonStyle(NebulaQuietButtonStyle())
                    .nebulaFocusRing()
                    Spacer()
                }
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6, raised: true)
    }

    private func statusPill(_ job: DatasetJobItem) -> some View {
        switch job.status {
        case "running":
            return NebulaPill(text: "Extracting \u{00B7} \(Int(job.progressFraction * 100))%")
        case "completed":
            return NebulaPill(text: "Complete", color: Nebula.green)
        case "failed":
            return NebulaPill(text: "Failed", color: Nebula.dangerText)
        case "cancelled":
            return NebulaPill(text: "Cancelled", color: Nebula.mutedStrong, fill: Nebula.line.opacity(0.35))
        case "queued":
            return NebulaPill(text: "Queued", color: Nebula.mutedStrong, fill: Nebula.line.opacity(0.35))
        default:
            return NebulaPill(text: job.status.capitalized, color: Nebula.mutedStrong, fill: Nebula.line.opacity(0.35))
        }
    }

    private func readOnlyField(_ label: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            Text(verbatim: label)
                .font(Nebula.body(12, .semibold))
                .foregroundStyle(Nebula.mutedStrong)
            Text(verbatim: value)
                .font(Nebula.body(13, .medium))
                .foregroundStyle(Nebula.text)
                .lineLimit(1)
                .truncationMode(.tail)
                .padding(.horizontal, 12)
                .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
                .nebulaGlass(radius: Nebula.radius12, fill: 0.9)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func progress(_ job: DatasetJobItem) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            GeometryReader { proxy in
                ZStack(alignment: .leading) {
                    Capsule().fill(Nebula.muted.opacity(0.25))
                    Capsule().fill(Nebula.action)
                        .frame(width: max(job.progressFraction > 0 ? 8 : 0, proxy.size.width * job.progressFraction))
                        .nebulaMotion(job.progressFraction, Nebula.Motion.slow)
                }
            }
            .frame(height: 6)
            .accessibilityElement()
            .accessibilityLabel("Extraction progress")
            .accessibilityValue("\(Int(job.progressFraction * 100)) percent")
            HStack {
                Text(verbatim: "\(job.rowsReturned) of \(job.totalRows) rows extracted")
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
                Spacer()
                if job.pending > 0 {
                    Text(verbatim: DemoMode.isOn && model.job?.id == "ds-demo" ? "One row still processing" : "\(job.pending) still processing")
                        .font(Nebula.body(12, .semibold))
                        .foregroundStyle(Nebula.accent)
                }
            }
        }
    }

    // MARK: rows

    private func rowsCard(_ table: DatasetTable, job: DatasetJobItem) -> some View {
        VStack(alignment: .leading, spacing: 11) {
            HStack(alignment: .top) {
                VStack(alignment: .leading, spacing: 3) {
                    Text("Rows")
                        .font(Nebula.body(19, .semibold))
                        .foregroundStyle(Nebula.text)
                    Text(verbatim: "Export the \(job.rowsReturned) completed rows.")
                        .font(Nebula.body(12, .medium))
                        .foregroundStyle(Nebula.mutedStrong)
                }
                Spacer()
                HStack(spacing: 8) {
                    Button("Export JSON") { export(json: true) }
                        .buttonStyle(NebulaQuietButtonStyle())
                        .nebulaFocusRing()
                        .disabled(table.rows.isEmpty)
                    Button("Export CSV") { export(json: false) }
                        .buttonStyle(NebulaPrimaryButtonStyle())
                        .nebulaFocusRing()
                        .disabled(table.rows.isEmpty)
                }
            }
            if let exportMessage {
                Text(verbatim: exportMessage)
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.dangerText)
            }
            if table.rows.isEmpty {
                Text("No rows extracted yet.")
                    .font(Nebula.body(13, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.vertical, 8)
            } else {
                ScrollView(.horizontal) {
                    grid(table)
                }
            }
        }
        .padding(15)
        .frame(maxWidth: .infinity, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6, raised: true)
    }

    private func grid(_ table: DatasetTable) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 0) {
                ForEach(Array(table.columns.enumerated()), id: \.offset) { _, column in
                    let isKey = column == (DemoMode.isOn && model.job?.id == "ds-demo" ? "URL" : table.keyColumn)
                    Text(verbatim: isKey ? "\(column) \u{00B7} KEY" : column)
                        .font(Nebula.body(12, .semibold))
                        .foregroundStyle(Nebula.mutedStrong)
                        .lineLimit(1)
                        .frame(width: 180, alignment: .leading)
                        .padding(.horizontal, 10)
                }
            }
            .frame(height: 32)
            .background(Nebula.chrome.opacity(0.5))
            ForEach(Array(table.rows.enumerated()), id: \.offset) { _, row in
                Rectangle().fill(Nebula.line.opacity(0.7)).frame(height: 1)
                HStack(spacing: 0) {
                    ForEach(Array(table.columns.enumerated()), id: \.offset) { index, column in
                        Text(verbatim: index < row.count ? row[index].text : "")
                            .font(Nebula.body(13, column == (DemoMode.isOn && model.job?.id == "ds-demo" ? "URL" : table.keyColumn) ? .semibold : .medium))
                            .foregroundStyle(column == (DemoMode.isOn && model.job?.id == "ds-demo" ? "URL" : table.keyColumn) ? Nebula.accent : Nebula.text)
                            .lineLimit(2)
                            .frame(width: 180, alignment: .leading)
                            .padding(.horizontal, 10)
                            .textSelection(.enabled)
                    }
                }
                .frame(minHeight: 44)
            }
        }
    }

    private var footer: some View {
        HStack(spacing: 8) {
            Image(systemName: "checkmark.circle.fill")
                .foregroundStyle(Nebula.green)
                .accessibilityHidden(true)
            Text("Extraction and exports run on this device.")
                .font(Nebula.body(12, .medium))
                .foregroundStyle(Nebula.mutedStrong)
        }
    }

    // MARK: helpers

    private func notice(_ text: String) -> some View {
        Text(verbatim: text)
            .font(Nebula.body(13, .medium))
            .foregroundStyle(Nebula.mutedStrong)
            .padding(15)
            .frame(maxWidth: .infinity, alignment: .leading)
            .nebulaGlass(radius: Nebula.radius16, fill: 0.6)
    }

    private func export(json: Bool) {
        Task {
            let exported: String?
            if json {
                exported = await model.exportJSON()
            } else {
                exported = await model.exportCSV()
            }
            guard let text = exported else {
                exportMessage = "Couldn\u{2019}t export the rows."
                toasts?.show("Couldn\u{2019}t export the rows.")
                return
            }
            save(text, name: json ? "dataset.json" : "dataset.csv", type: json ? .json : .commaSeparatedText)
        }
    }

    private func save(_ text: String, name: String, type: UTType) {
        let panel = NSSavePanel()
        panel.title = "Export dataset"
        panel.allowedContentTypes = [type]
        panel.nameFieldStringValue = name
        guard panel.runModal() == .OK, let url = panel.url else { return }
        do {
            try text.write(to: url, atomically: true, encoding: .utf8)
            exportMessage = nil
            toasts?.show("Saved \(url.lastPathComponent).")
        } catch {
            exportMessage = "Couldn\u{2019}t save the file."
            toasts?.show("Couldn\u{2019}t save the file.")
        }
    }
}

/// Describes what to extract: a source list, a plain-language prompt, and the fields to keep.
private struct NewDatasetSheet: View {
    let model: DatasetsViewModel

    @Environment(\.dismiss) private var dismiss
    @Environment(ToastCenter.self) private var toasts: ToastCenter?
    @State private var sourceURL = ""
    @State private var prompt = ""
    @State private var fieldsText = ""
    @State private var keyColumn = ""

    private var fields: [String] {
        fieldsText.split(separator: ",")
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
    }

    private var key: String {
        keyColumn.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var keyError: String? {
        guard !key.isEmpty, !fields.contains(key) else { return nil }
        return "The key column must be one of the fields."
    }

    private var canCreate: Bool {
        !sourceURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !fields.isEmpty && !key.isEmpty && keyError == nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            NebulaEyebrow(text: "STRUCTURED LOCAL DATA")
            Text("New dataset")
                .font(Nebula.display(24))
                .tracking(-0.4)
                .foregroundStyle(Nebula.text)
            field("Source list URL", "https://\u{2026}", $sourceURL)
            field("What to extract", "For example: each standard with its name and link", $prompt)
            field("Field names", "Comma-separated, for example: name, url, publisher", $fieldsText)
            field("Key column", "One of the field names", $keyColumn)
            if let keyError {
                Text(verbatim: keyError)
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                    .buttonStyle(.plain)
                    .nebulaFocusRing()
                    .font(Nebula.body(14, .semibold))
                    .foregroundStyle(Nebula.muted)
                    .keyboardShortcut(.cancelAction)
                Button("Create", action: create)
                    .buttonStyle(NebulaPrimaryButtonStyle())
                    .nebulaFocusRing()
                    .keyboardShortcut(.defaultAction)
                    .disabled(!canCreate)
            }
        }
        .padding(20)
        .frame(width: 460)
        .background(NebulaBackground())
    }

    private func field(_ label: String, _ placeholder: String, _ text: Binding<String>) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(label)
                .font(Nebula.body(12, .semibold))
                .foregroundStyle(Nebula.mutedStrong)
            TextField(placeholder, text: text)
                .textFieldStyle(.plain)
                .font(Nebula.body(14, .medium))
                .padding(.horizontal, 14)
                .frame(height: 44)
                .nebulaGlass(radius: Nebula.radius12, fill: 0.7)
        }
    }

    private func create() {
        guard canCreate else { return }
        let source = sourceURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let request = prompt.trimmingCharacters(in: .whitespacesAndNewlines)
        let names = fields
        let keyName = key
        Task {
            if await model.start(sourceURL: source, prompt: request, fields: names, key: keyName) {
                dismiss()
                toasts?.show("Dataset started.")
            } else {
                toasts?.show(model.errorMessage ?? "Couldn\u{2019}t start the dataset.")
            }
        }
    }
}
