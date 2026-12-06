import FurrowlyKit
import SwiftUI

struct DashboardView: View {
    let model: DashboardViewModel

    @Environment(AppModel.self) private var appModel: AppModel?

    private let columns = [GridItem(.adaptive(minimum: 160), spacing: 12)]

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                if let errorMessage = model.errorMessage {
                    Text(verbatim: errorMessage)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                }
                tiles
                if model.showsQueue {
                    queueList
                }
            }
            .padding(16)
        }
        .frame(minWidth: 640, minHeight: 480)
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

    private var tiles: some View {
        LazyVGrid(columns: columns, spacing: 12) {
            tile("Memory", model.memoryText)
            tile("CPU", model.cpuText)
            storageTile
            tile("Workers", model.workersText)
            tile("Crawl queue", model.queueText)
        }
    }

    private func tile(_ title: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title)
                .font(.headline)
                .foregroundStyle(.secondary)
            Text(verbatim: value)
                .font(.title2)
                .monospacedDigit()
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
    }

    private var storageTile: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("Storage")
                .font(.headline)
                .foregroundStyle(.secondary)
            Text(verbatim: model.storageText)
                .font(.title3)
                .monospacedDigit()
            if let resources = model.resources {
                Gauge(
                    value: Double(resources.storageBytes),
                    in: 0...Double(max(resources.storageBudgetBytes, 1))
                ) {
                    EmptyView()
                }
                .gaugeStyle(.linearCapacity)
                .accessibilityLabel("Storage used")
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
    }

    private var queueList: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Queued pages")
                .font(.headline)
            if model.queue.isEmpty {
                Text("Nothing queued.")
                    .foregroundStyle(.secondary)
            } else {
                ForEach(Array(model.queue.enumerated()), id: \.offset) { _, item in
                    HStack(alignment: .firstTextBaseline, spacing: 12) {
                        Text(verbatim: item.url)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .textSelection(.enabled)
                        Spacer()
                        Text(verbatim: item.state.rawValue.capitalized)
                            .foregroundStyle(.secondary)
                        Text(verbatim: Labels.retrieval(item.enqueuedAt, now: .now))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
    }
}
