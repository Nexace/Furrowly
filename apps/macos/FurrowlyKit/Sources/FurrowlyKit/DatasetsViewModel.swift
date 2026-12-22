import Foundation
import CoreFoundation
import Observation

public struct DatasetCell: Sendable, Equatable {
    public var text: String
    public init(text: String) { self.text = text }
}
public struct DatasetTable: Sendable {
    public var columns: [String]
    public var keyColumn: String?
    public var rows: [[DatasetCell]]
}
public struct DatasetJobItem: Sendable {
    public var id: String
    public var status: String
    public var title: String
    public var fetched: Int
    public var failed: Int
    public var pending: Int
    public var totalRows: Int
    public var rowsReturned: Int
    public var truncated: Bool
    public var stopped: String?
    public var notices: [String]
    public var isRunning: Bool { status == "queued" || status == "running" }
    public var isFinished: Bool { !isRunning }
    public var progressFraction: Double {
        let denominator = fetched + failed + pending
        let value = denominator > 0 ? Double(fetched) / Double(denominator)
            : (totalRows > 0 ? Double(rowsReturned) / Double(totalRows) : 0)
        return min(1, max(0, value))
    }
}
private struct DatasetMeta: Codable, Sendable {
    var id: String
    var status: String
    var fetched: Int
    var failed: Int
    var pending: Int
    var stopped: String?
    var notices: [String]
    var totalRows: Int
    var rowsReturned: Int
    var truncated: Bool
    var droppedWithoutKey: Int
}
private struct StartedDataset: Codable, Sendable { var id: String }

@MainActor @Observable
public final class DatasetsViewModel {
    public private(set) var capabilities: [String]
    public var hasTools: Bool { capabilities.contains("tools") }
    public var hasDatasetList: Bool { capabilities.contains("datasets") }
    public private(set) var recentDatasets: [DatasetSummaryDTO] = []
    public private(set) var job: DatasetJobItem?
    public private(set) var jobID: String?
    public private(set) var table: DatasetTable?
    public private(set) var isLoading = false
    public private(set) var hasLoaded = false
    public private(set) var errorMessage: String?
    @ObservationIgnored private let core: any CoreAPI
    @ObservationIgnored private let interval: Duration
    @ObservationIgnored private var pollTask: Task<Void, Never>?
    @ObservationIgnored private var generation = 0
    @ObservationIgnored private var keyColumn: String?

    public init(core: any CoreAPI, capabilities: [String], interval: Duration = .seconds(2)) {
        self.core = core
        self.capabilities = capabilities
        self.interval = interval
    }
    public func updateCapabilities(_ capabilities: [String]) {
        self.capabilities = capabilities
        if !hasDatasetList { recentDatasets = [] }
    }

    public func loadRecent() async {
        guard hasDatasetList else { return }
        do {
            let result: DatasetListDTO = try await core.call("dataset.list", DatasetListParams(limit: 20))
            recentDatasets = result.datasets
        } catch {
            errorMessage = toolMessage(error)
        }
    }

    public func load(id: String, key: String? = nil) async {
        guard hasTools else { return }
        generation += 1
        let token = generation
        if jobID != id { jobID = id; job = nil; table = nil; keyColumn = key }
        else if let key { keyColumn = key }
        errorMessage = nil
        isLoading = true
        defer { if token == generation { isLoading = false; hasLoaded = true } }
        do {
            let result: ToolResultDTO<DatasetMeta> = try await core.call("tools.call",
                ToolCallParams(name: "dataset_get", args: .object(["id": .string(id), "format": .string("json"),
                    "with_sources": .bool(true), "max_rows_returned": .number(200)])))
            guard token == generation else { return }
            guard let text = result.content.first?.text, let body = Self.jsonBody(text) else {
                throw CoreError.protocolError("invalid dataset")
            }
            let object = (body["dataset"] as? [String: Any]).flatMap { $0["columns"] == nil ? nil : $0 } ?? body
            guard
                  let columns = object["columns"] as? [String],
                  let rows = object["rows"] as? [[String: Any]] else {
                throw CoreError.protocolError("invalid dataset")
            }
            let parsedRows = rows.map { row in
                let values = row["values"] as? [String: Any] ?? [:]
                return columns.map { DatasetCell(text: Self.display(values[$0])) }
            }
            table = DatasetTable(columns: columns, keyColumn: keyColumn ?? columns.first, rows: parsedRows)
            let sources = rows.first?["sources"] as? [String: [String: Any]] ?? [:]
            let source = columns.compactMap { sources[$0]?["url"] as? String }.first
            let meta = result.structured
            jobID = id
            job = DatasetJobItem(id: meta.id, status: meta.status, title: source.map(toolTitle) ?? "Dataset",
                fetched: meta.fetched, failed: meta.failed, pending: meta.pending,
                totalRows: meta.totalRows, rowsReturned: meta.rowsReturned, truncated: meta.truncated,
                stopped: meta.stopped, notices: meta.notices)
            errorMessage = nil
        } catch {
            guard token == generation else { return }
            errorMessage = toolMessage(error)
        }
    }

    public func start(sourceURL: String, prompt: String, fields: [String], key: String) async -> Bool {
        guard hasTools else { return false }
        var seen = Set<String>()
        let fields = fields.map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty && seen.insert($0).inserted }
        guard fields.contains(key) else {
            errorMessage = "Key must be one of the fields."
            return false
        }
        let properties = Dictionary(uniqueKeysWithValues: fields.map { ($0, JSONValue.object(["type": .string("string")])) })
        let schema: JSONValue = .object(["type": .string("object"), "properties": .object(properties),
                                         "required": .array(fields.map(JSONValue.string))])
        var args: [String: JSONValue] = ["description": .string(prompt), "schema": schema, "key": .string(key)]
        if !sourceURL.isEmpty { args["seed_urls"] = .array([.string(sourceURL)]) }
        generation += 1
        let token = generation
        isLoading = false
        do {
            let result: ToolResultDTO<StartedDataset> = try await core.call("tools.call",
                ToolCallParams(name: "dataset_start", args: .object(args)))
            guard token == generation else { return false }
            stop()
            await load(id: result.structured.id, key: key)
            if job?.isRunning == true { startPolling() }
            return true
        } catch {
            guard token == generation else { return false }
            errorMessage = toolMessage(error)
            return false
        }
    }
    public func startPolling() {
        guard pollTask == nil, job?.isRunning == true else { return }
        let interval = interval
        pollTask = Task { [weak self] in
            while !Task.isCancelled {
                do { try await Task.sleep(for: interval) } catch { break }
                guard let id = self?.jobID, self?.job?.isRunning == true else { break }
                await self?.load(id: id)
                if self?.job?.isRunning != true { break }
            }
            if !Task.isCancelled { self?.pollTask = nil }
        }
    }
    public func stop() {
        pollTask?.cancel()
        pollTask = nil
    }
    public func cancel() async {
        guard hasTools, let jobID else { return }
        generation += 1
        let token = generation
        isLoading = false
        do {
            let _: ToolResultDTO<JSONValue> = try await core.call("tools.call",
                ToolCallParams(name: "dataset_cancel", args: .object(["id": .string(jobID)])))
            guard token == generation else { return }
            await load(id: jobID)
        } catch {
            guard token == generation else { return }
            errorMessage = toolMessage(error)
        }
    }
    public func exportCSV() async -> String? { await export(format: "csv") }
    public func exportJSON() async -> String? {
        guard let text = await export(format: "json"), let data = text.data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let dataset = object["dataset"],
              let encoded = try? JSONSerialization.data(withJSONObject: dataset, options: [.prettyPrinted, .fragmentsAllowed])
        else { return nil }
        return String(data: encoded, encoding: .utf8)
    }
    private func export(format: String) async -> String? {
        guard hasTools, let jobID else { return nil }
        do {
            let result: ToolResultDTO<JSONValue> = try await core.call("tools.call",
                ToolCallParams(name: "dataset_get", args: .object(["id": .string(jobID),
                    "format": .string(format), "with_sources": .bool(true)])))
            guard let text = result.content.first?.text, let range = text.range(of: "\n\n") else { return nil }
            return String(text[range.upperBound...])
        } catch { errorMessage = toolMessage(error); return nil }
    }
    private static func jsonBody(_ text: String) -> [String: Any]? {
        guard let range = text.range(of: "\n\n"), let data = text[range.upperBound...].data(using: .utf8) else { return nil }
        return (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
    }
    private static func display(_ value: Any?) -> String {
        guard let value, !(value is NSNull) else { return "" }
        if let string = value as? String { return string }
        if let number = value as? NSNumber {
            if CFGetTypeID(number) == CFBooleanGetTypeID() { return number.boolValue ? "true" : "false" }
            return number.stringValue
        }
        guard let data = try? JSONSerialization.data(withJSONObject: value, options: [.fragmentsAllowed, .sortedKeys]) else { return "" }
        return String(data: data, encoding: .utf8) ?? ""
    }
}
