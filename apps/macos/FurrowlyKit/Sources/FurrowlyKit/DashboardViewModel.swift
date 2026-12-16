import Foundation
import Observation

/// State behind the resource dashboard.
///
/// Queue URLs are core data (ultimately from the open web). This type passes them through unchanged;
/// views must render them as plain text and never interpret them.
@MainActor
@Observable
public final class DashboardViewModel {
    public private(set) var resources: ResourcesDTO?
    public private(set) var queue: [QueueItemDTO] = []
    public private(set) var status: IndexStatusDTO?
    public private(set) var updatedAt: Date?
    public private(set) var errorMessage: String?
    public private(set) var isLoading = false
    public private(set) var hasLoaded = false
    public private(set) var isResourcesStale = false
    public private(set) var isStatusStale = false
    public private(set) var isQueueStale = false
    public private(set) var capabilities: [String]

    public var showsQueue: Bool { capabilities.contains("crawl_queue") }

    public var memoryText: String {
        guard let bytes = resources?.coreRssBytes else { return Self.dash }
        return Self.bytes(bytes, style: .memory)
    }

    public var cpuText: String {
        guard let percent = resources?.coreCpuPercent else { return Self.dash }
        return String(format: "%.1f%%", Double(percent))
    }

    public var storageText: String {
        guard let resources else { return Self.dash }
        return "\(Self.bytes(resources.storageBytes, style: .file)) of \(Self.bytes(resources.storageBudgetBytes, style: .file))"
    }

    public var workersText: String {
        guard let workers = resources?.activeWorkers else { return Self.dash }
        return "\(workers)"
    }

    public var queueText: String {
        guard let length = resources?.crawlQueueLen else { return Self.dash }
        return "\(length)"
    }

    private static let dash = "—"

    @ObservationIgnored private let core: any CoreAPI
    @ObservationIgnored private let interval: Duration
    @ObservationIgnored private var pollTask: Task<Void, Never>?
    @ObservationIgnored private var resourcesFailures = 0
    @ObservationIgnored private var statusFailures = 0
    @ObservationIgnored private var queueFailures = 0

    public init(core: any CoreAPI, capabilities: [String], interval: Duration = .seconds(2)) {
        self.core = core
        self.capabilities = capabilities
        self.interval = interval
    }

    /// The app learns capabilities from the handshake, which can land after `init`.
    public func updateCapabilities(_ capabilities: [String]) {
        self.capabilities = capabilities
        if !showsQueue { queue = [] }
    }

    public func start() {
        guard pollTask == nil else { return }
        let interval = interval
        pollTask = Task { [weak self] in
            while !Task.isCancelled {
                guard self != nil else { return }
                await self?.refresh()
                try? await Task.sleep(for: interval)
            }
        }
    }

    public func stop() {
        pollTask?.cancel()
        pollTask = nil
    }

    private func refresh() async {
        isLoading = true
        defer { isLoading = false; hasLoaded = true }
        do {
            let resources: ResourcesDTO = try await core.call("resources.get", Empty())
            self.resources = resources
            resourcesFailures = 0
            isResourcesStale = false
            errorMessage = resources.http.error.map {
                "Browser search is off: \(CoreError.clean($0))"
            }
            updatedAt = .now
        } catch {
            resourcesFailures = min(resourcesFailures + 1, 2)
            isResourcesStale = resourcesFailures == 2
            errorMessage = Self.message(for: error)
        }
        if let fetched: IndexStatusDTO = try? await core.call("index.status", Empty()) {
            status = fetched
            statusFailures = 0
            isStatusStale = false
        } else {
            statusFailures = min(statusFailures + 1, 2)
            isStatusStale = statusFailures == 2
        }
        guard showsQueue else { return }
        if let fetched: [QueueItemDTO] = try? await core.call("crawl.queue", QueueParams()) {
            queue = fetched
            queueFailures = 0
            isQueueStale = false
        } else {
            queueFailures = min(queueFailures + 1, 2)
            isQueueStale = queueFailures == 2
        }
    }

    private static func bytes(_ count: UInt64, style: ByteCountFormatter.CountStyle) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(clamping: count), countStyle: style)
    }

    private static func message(for error: Error) -> String {
        guard let coreError = error as? CoreError else { return "Something went wrong." }
        if case .rpc(_, let message) = coreError { return CoreError.clean(message) }
        return coreError.userMessage
    }
}
