import Foundation
import Observation

public struct MonitorEventItem: Identifiable, Sendable {
    public var id: Int64
    public var monitorID: String
    public var at: Date
    public var kind: String
    public var summary: String
    public var added: Int
    public var removed: Int
    public var beforeLines: [String]
    public var afterLines: [String]
}

public struct MonitorItem: Identifiable, Sendable {
    public var id: String
    public var isSearch: Bool
    public var url: String?
    public var query: String?
    public var host: String?
    public var title: String
    public var intervalSecs: Int
    public var intervalLabel: String
    public var lastCheckAt: Date?
    public var nextCheckAt: Date?
    public var enabled: Bool
    public var lastError: String?
    public var latestChangeAt: Date?
    public var latestChangeEvent: MonitorEventItem?
}

private struct MonitorWire: Codable, Sendable {
    var id: String
    var kind: String
    var url: String?
    var query: String?
    var intervalSecs: Int
    var enabled: Bool
    var nextCheckAt: Double?
    var lastCheckAt: Double?
    var lastError: String?
}
private struct MonitorList: Codable, Sendable { var monitors: [MonitorWire] }
private struct EventList: Codable, Sendable { var events: [EventWire] }
private struct EventWire: Codable, Sendable {
    var id: Int64
    var monitorId: String
    var at: Double
    var kind: String
    var summary: String
    var added: Int
    var removed: Int
    var diff: String?

    var item: MonitorEventItem {
        var before: [String] = [], after: [String] = []
        for line in (diff ?? "").components(separatedBy: "\n") {
            if line.hasPrefix("--- ") || line.hasPrefix("+++ ") || line.hasPrefix("@@") { continue }
            if line.hasPrefix("-"), before.count < 20 { before.append(String(line.dropFirst())) }
            if line.hasPrefix("+"), after.count < 20 { after.append(String(line.dropFirst())) }
        }
        return MonitorEventItem(id: id, monitorID: monitorId, at: Date(timeIntervalSince1970: at),
                                kind: kind, summary: summary, added: added, removed: removed,
                                beforeLines: before, afterLines: after)
    }
}

@MainActor @Observable
public final class MonitorsViewModel {
    public private(set) var capabilities: [String]
    public var hasTools: Bool { capabilities.contains("tools") }
    public private(set) var pages: [MonitorItem] = []
    public private(set) var searches: [MonitorItem] = []
    public private(set) var events: [MonitorEventItem] = []
    public private(set) var isLoading = false
    public private(set) var hasLoaded = false
    public private(set) var errorMessage: String?
    @ObservationIgnored private let core: any CoreAPI

    public init(core: any CoreAPI, capabilities: [String], interval: Duration = .seconds(2)) {
        self.core = core
        self.capabilities = capabilities
    }
    public func updateCapabilities(_ capabilities: [String]) { self.capabilities = capabilities }

    public func load() async {
        guard hasTools else { return }
        isLoading = true
        defer { isLoading = false; hasLoaded = true }
        do {
            let list: ToolResultDTO<MonitorList> = try await core.call("tools.call", ToolCallParams(name: "monitor_list", args: .object([:])))
            let log: ToolResultDTO<EventList> = try await core.call("tools.call", ToolCallParams(name: "monitor_log", args: .object(["limit": .number(50)])))
            events = log.structured.events.map(\.item)
            let items = list.structured.monitors.map { monitor in
                let change = events.first { $0.monitorID == monitor.id && $0.kind == "change" }
                let label: String
                switch monitor.intervalSecs {
                case 900: label = "Every 15 minutes"
                case 3600: label = "Hourly"
                case 21600: label = "Every 6 hours"
                case 86400: label = "Daily"
                case 604800: label = "Weekly"
                default: label = "\(monitor.intervalSecs)s interval"
                }
                return MonitorItem(id: monitor.id, isSearch: monitor.kind == "search", url: monitor.url,
                    query: monitor.query, host: monitor.url.flatMap { URL(string: $0)?.host },
                    title: monitor.kind == "search" ? (monitor.query ?? "") : toolTitle(monitor.url ?? ""),
                    intervalSecs: monitor.intervalSecs, intervalLabel: label,
                    lastCheckAt: monitor.lastCheckAt.map(Date.init(timeIntervalSince1970:)),
                    nextCheckAt: monitor.nextCheckAt.map(Date.init(timeIntervalSince1970:)),
                    enabled: monitor.enabled, lastError: monitor.lastError,
                    latestChangeAt: change?.at, latestChangeEvent: change)
            }
            pages = zip(list.structured.monitors, items).filter { $0.0.kind == "page" }.map(\.1)
            searches = zip(list.structured.monitors, items).filter { $0.0.kind == "search" }.map(\.1)
            errorMessage = nil
        } catch { errorMessage = toolMessage(error) }
    }
    private func perform(_ name: String, _ args: [String: JSONValue]) async {
        guard hasTools else { return }
        do {
            let _: ToolResultDTO<JSONValue> = try await core.call("tools.call", ToolCallParams(name: name, args: .object(args)))
            await load()
        } catch { errorMessage = toolMessage(error) }
    }
    public func addPage(url: String, intervalSecs: Int) async {
        await perform("monitor_add", ["url": .string(url), "interval_secs": .number(Double(intervalSecs))])
    }
    public func addSearch(query: String, intervalSecs: Int) async {
        await perform("monitor_add", ["query": .string(query), "interval_secs": .number(Double(intervalSecs))])
    }
    public func checkNow(id: String) async { await perform("monitor_check", ["id": .string(id)]) }
    public func remove(id: String) async { await perform("monitor_remove", ["id": .string(id)]) }
}
