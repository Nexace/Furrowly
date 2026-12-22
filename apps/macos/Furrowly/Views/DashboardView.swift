import FurrowlyKit
import SwiftUI

/// The dashboard: what the local index contains and what the core is doing right now.
/// Every number comes from the core; a number the core has not reported shows a dash.
struct DashboardView: View {
    let model: DashboardViewModel

    @Environment(AppModel.self) private var appModel: AppModel?

    /// First load in flight: stat cards show placeholders instead of dashes.
    private var loading: Bool { model.isLoading && !model.hasLoaded }
    /// Any figure the core could not refresh; the notice and the heading pill follow this.
    private var anyStale: Bool { model.isStatusStale || model.isQueueStale || model.isResourcesStale }

    @State private var isCompact = false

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
                if anyStale {
                    Text("Some numbers are out of date. Furrowly retries automatically.")
                        .font(Nebula.body(13, .medium))
                        .foregroundStyle(Nebula.mutedStrong)
                }
                totals
                resources
                    .nebulaAppear(delay: 0.12)
                if isCompact {
                    VStack(alignment: .leading, spacing: 12) {
                        jobs.nebulaAppear(delay: 0.16)
                        health.nebulaAppear(delay: 0.20)
                    }
                } else {
                    HStack(alignment: .top, spacing: 12) {
                        jobs.nebulaAppear(delay: 0.16)
                        health.nebulaAppear(delay: 0.20)
                    }
                }
                snapshot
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
        .onAppear {
            if let appModel {
                model.updateCapabilities(appModel.capabilities)
            }
            model.start()
        }
        .onDisappear {
            model.stop()
        }
        .onChange(of: appModel?.connection) { _, state in
            guard case .connected(let capabilities) = state else { return }
            model.updateCapabilities(capabilities)
        }
    }

    // MARK: heading

    private var heading: some View {
        HStack(alignment: .top, spacing: 12) {
            VStack(alignment: .leading, spacing: 5) {
                NebulaEyebrow(text: "LOCAL INDEX TELEMETRY")
                Text("Dashboard")
                    .font(Nebula.display(37))
                    .tracking(-1.15)
                    .foregroundStyle(Nebula.text)
                    .accessibilityAddTraits(.isHeader)
                Text("A live view of what your index contains and what is still processing.")
                    .font(Nebula.body(14, .regular))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            Spacer(minLength: 12)
            if model.resources == nil, model.errorMessage != nil {
                NebulaPill(text: "Unavailable", color: Nebula.dangerText)
            } else if anyStale {
                NebulaPill(text: "Out of date", color: Nebula.dangerText)
            } else if model.resources != nil {
                NebulaPill(text: "Local index healthy", color: Nebula.green)
            }
        }
    }

    // MARK: totals

    private var totals: some View {
        Group {
            if isCompact {
                VStack(spacing: 12) {
                    statCard("Documents", number(model.resources?.documents ?? model.status?.documents), "Saved web pages")
                        .nebulaAppear(delay: 0.00)
                    statCard("Passages", number(model.status?.passages), "Searchable text segments")
                        .nebulaAppear(delay: 0.04)
                    statCard("Storage used", storage, "Index, cache, and model files")
                        .nebulaAppear(delay: 0.08)
                }
            } else {
                HStack(spacing: 12) {
                    statCard("Documents", number(model.resources?.documents ?? model.status?.documents), "Saved web pages")
                        .nebulaAppear(delay: 0.00)
                    statCard("Passages", number(model.status?.passages), "Searchable text segments")
                        .nebulaAppear(delay: 0.04)
                    statCard("Storage used", storage, "Index, cache, and model files")
                        .nebulaAppear(delay: 0.08)
                }
                // Equal-height cards when one caption wraps in a narrow window.
                .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private func statCard(_ title: String, _ value: String, _ caption: String) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(verbatim: title)
                .font(Nebula.body(13, .semibold))
                .foregroundStyle(Nebula.mutedStrong)
            if loading {
                NebulaSkeleton(height: 30)
                    .frame(width: 120)
                    .padding(.vertical, 4)
            } else {
                Text(verbatim: value)
                    .font(Nebula.display(37))
                    .tracking(-1.15)
                    .foregroundStyle(Nebula.text)
                    .monospacedDigit()
                    .contentTransition(.numericText())
                    .nebulaMotion(value, Nebula.Motion.slow)
                    .minimumScaleFactor(0.6)
                    .lineLimit(1)
            }
            Text(verbatim: caption)
                .font(Nebula.body(12, .medium))
                .foregroundStyle(Nebula.mutedStrong)
        }
        .padding(16)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6)
        .accessibilityElement(children: .combine)
    }

    private func number(_ value: UInt64?) -> String {
        guard let value else { return "\u{2014}" }
        return value.formatted(.number)
    }

    private var storage: String {
        guard let resources = model.resources else { return "\u{2014}" }
        return ByteCountFormatter.string(fromByteCount: Int64(clamping: resources.storageBytes), countStyle: .file)
    }

    // MARK: resources

    private var resources: some View {
        VStack(alignment: .leading, spacing: 11) {
            HStack {
                VStack(alignment: .leading, spacing: 3) {
                    Text("Core resources")
                        .font(Nebula.display(19))
                        .foregroundStyle(Nebula.text)
                    Text("What the Furrowly core is using on this Mac.")
                        .font(Nebula.body(12, .medium))
                        .foregroundStyle(Nebula.mutedStrong)
                }
                Spacer()
                if let resources = model.resources, resources.storageBudgetBytes > 0 {
                    NebulaPill(text: "\(Int(storageFraction(resources) * 100))% of storage budget")
                }
            }
            if let resources = model.resources {
                GeometryReader { proxy in
                    let used = storageFraction(resources)
                    ZStack(alignment: .leading) {
                        Capsule().fill(Nebula.muted.opacity(0.25))
                        Capsule().fill(Nebula.green).frame(width: max(8, proxy.size.width * used))
                            .nebulaMotion(used, Nebula.Motion.slow)
                    }
                }
                .frame(height: 8)
                .accessibilityElement()
                .accessibilityLabel("Storage used")
                .accessibilityValue(model.storageText)
            }
            LazyVGrid(
                columns: [GridItem(.flexible(), alignment: .leading), GridItem(.flexible(), alignment: .leading)],
                alignment: .leading, spacing: 8
            ) {
                legend("Memory", model.memoryText, Nebula.green)
                legend("CPU", model.cpuText, Nebula.muted)
                legend("Workers", model.workersText, Nebula.muted)
                legend("Storage", model.storageText, Nebula.muted)
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6, raised: true)
    }

    /// The used share of the storage budget, clamped so an over-budget core still reads as 0...100%.
    private func storageFraction(_ resources: ResourcesDTO) -> Double {
        min(1, max(0, Double(resources.storageBytes) / Double(max(resources.storageBudgetBytes, 1))))
    }

    private func legend(_ title: String, _ value: String, _ color: Color) -> some View {
        HStack(spacing: 6) {
            Circle().fill(color).frame(width: 7, height: 7).accessibilityHidden(true)
            Text(verbatim: "\(title) \(value)")
                .font(Nebula.body(12, .semibold))
                .foregroundStyle(Nebula.text)
                .lineLimit(1)
                .minimumScaleFactor(0.8)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    // MARK: jobs and health

    private var jobs: some View {
        VStack(alignment: .leading, spacing: 7) {
            HStack {
                Text("Running jobs")
                    .font(Nebula.display(18))
                    .foregroundStyle(Nebula.text)
                Spacer()
                if model.showsQueue, !model.queue.isEmpty {
                    NebulaPill(text: "\(model.queue.count) queued")
                }
            }
            if !model.showsQueue {
                Text("Job details need a newer core.")
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
            } else if model.isQueueStale {
                divider
                Text("Job details are out of date. Furrowly retries automatically.")
                    .font(Nebula.body(12, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
            } else if model.queue.isEmpty {
                divider
                Text("Nothing queued.")
                    .font(Nebula.body(13, .semibold))
                    .foregroundStyle(Nebula.text)
            } else {
                ForEach(Array(model.queue.prefix(4).enumerated()), id: \.offset) { _, item in
                    divider
                    Text(verbatim: item.url)
                        .font(Nebula.body(13, .semibold))
                        .foregroundStyle(Nebula.text)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .textSelection(.enabled)
                    Text(verbatim: "\(item.state.rawValue.capitalized) \u{00B7} \(Labels.retrieval(item.enqueuedAt, now: .now))")
                        .font(Nebula.body(12, .medium))
                        .foregroundStyle(Nebula.mutedStrong)
                }
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6)
    }

    private var health: some View {
        VStack(alignment: .leading, spacing: 7) {
            HStack {
                Text("Health checks")
                    .font(Nebula.display(18))
                    .foregroundStyle(Nebula.text)
                Spacer()
                Image(systemName: "waveform.path.ecg")
                    .foregroundStyle(Nebula.green)
                    .accessibilityHidden(true)
            }
            divider
            healthRow("Local search", localSearchHealth.0, localSearchHealth.1)
            divider
            if let http = model.resources?.http {
                healthRow("HTTP API", http.listening ? "Listening on \(http.port)" : "Off",
                          http.listening ? Nebula.green : (http.error != nil ? Nebula.dangerText : Nebula.mutedStrong))
                if let error = http.error {
                    Text(verbatim: CoreError.clean(error))
                        .font(Nebula.body(11, .regular))
                        .foregroundStyle(Nebula.dangerText)
                        .lineLimit(2)
                        .textSelection(.enabled)
                }
            } else {
                healthRow("HTTP API", "\u{2014}", Nebula.mutedStrong)
            }
            divider
            healthRow("Storage budget", model.storageText, Nebula.mutedStrong)
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.6)
    }

    /// Checking until the first snapshot, Unavailable when it failed, Out of date when a figure is stale.
    private var localSearchHealth: (String, Color) {
        if model.resources == nil {
            return model.errorMessage == nil ? ("Checking", Nebula.mutedStrong) : ("Unavailable", Nebula.dangerText)
        }
        return model.isResourcesStale ? ("Out of date", Nebula.dangerText) : ("Available", Nebula.green)
    }

    private func healthRow(_ title: String, _ value: String, _ color: Color) -> some View {
        HStack(spacing: 12) {
            Text(verbatim: title)
                .font(Nebula.body(13, .medium))
                .foregroundStyle(Nebula.text)
            Spacer()
            Text(verbatim: value)
                .font(Nebula.body(12, .medium))
                .foregroundStyle(color)
        }
    }

    private var divider: some View {
        Rectangle().fill(Nebula.line.opacity(0.8)).frame(height: 1)
    }

    private var snapshot: some View {
        HStack(spacing: 8) {
            Image(systemName: "clock")
                .font(Nebula.body(12, .regular))
                .accessibilityHidden(true)
            if let updatedAt = model.updatedAt {
                Text("Snapshot updated \(updatedAt.formatted(date: .abbreviated, time: .shortened))")
            } else {
                Text("Waiting for the first snapshot")
            }
        }
        .font(Nebula.body(12, .regular))
        .foregroundStyle(Nebula.mutedStrong)
    }
}
