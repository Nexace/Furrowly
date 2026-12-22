import Foundation

// Wire types for the Furrowly local IPC API, version 1. They mirror
// `crates/furrowly-api/src/proto.rs` and are pinned by the fixtures under
// `crates/furrowly-api/tests/fixtures/v1`.
//
// Decode with `JSONDecoder.keyDecodingStrategy = .convertFromSnakeCase`; encode with
// `JSONEncoder.keyEncodingStrategy = .convertToSnakeCase`. Optional properties are omitted
// from encoded objects, like `skip_serializing_if = "Option::is_none"` in the Rust core.

// MARK: - Shared

/// Search mode requested by a client.
public enum SearchMode: String, Codable, Sendable, Equatable, CaseIterable {
    case hybrid
    case live
    case local
    case offline
}

/// A user vote on a search result.
public enum Vote: String, Codable, Sendable, Equatable {
    case up
    case down
}

/// Empty params or result object (`{}`).
public struct Empty: Codable, Sendable, Equatable {
    public init() {}
}

/// A JSON value of no fixed shape, used by `RPCErrorDTO.data`.
public indirect enum JSONValue: Codable, Sendable, Equatable {
    case null
    case bool(Bool)
    case number(Double)
    case string(String)
    case array([JSONValue])
    case object([String: JSONValue])

    public init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        if container.decodeNil() {
            self = .null
        } else if let value = try? container.decode(Bool.self) {
            self = .bool(value)
        } else if let value = try? container.decode(Double.self) {
            self = .number(value)
        } else if let value = try? container.decode(String.self) {
            self = .string(value)
        } else if let value = try? container.decode([JSONValue].self) {
            self = .array(value)
        } else if let value = try? container.decode([String: JSONValue].self) {
            self = .object(value)
        } else {
            throw DecodingError.dataCorruptedError(
                in: container,
                debugDescription: "Unsupported JSON value"
            )
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .null: try container.encodeNil()
        case .bool(let value): try container.encode(value)
        case .number(let value): try container.encode(value)
        case .string(let value): try container.encode(value)
        case .array(let value): try container.encode(value)
        case .object(let value): try container.encode(value)
        }
    }
}

// MARK: - hello

public struct HelloParams: Codable, Sendable, Equatable {
    public var client: String
    public var versions: [UInt32]

    public init(client: String, versions: [UInt32]) {
        self.client = client
        self.versions = versions
    }
}

public struct HelloResult: Codable, Sendable, Equatable {
    public var version: UInt32
    public var server: String
    public var capabilities: [String]
}

// MARK: - search

public struct SearchParams: Codable, Sendable, Equatable {
    public var query: String
    public var mode: SearchMode
    public var limit: UInt32
    public var recordHistory: Bool

    public init(
        query: String,
        mode: SearchMode = .hybrid,
        limit: UInt32 = 20,
        recordHistory: Bool = true
    ) {
        self.query = query
        self.mode = mode
        self.limit = limit
        self.recordHistory = recordHistory
    }

    private enum CodingKeys: String, CodingKey {
        case query, mode, limit, recordHistory
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        query = try container.decode(String.self, forKey: .query)
        mode = try container.decodeIfPresent(SearchMode.self, forKey: .mode) ?? .hybrid
        limit = try container.decodeIfPresent(UInt32.self, forKey: .limit) ?? 20
        recordHistory = try container.decodeIfPresent(Bool.self, forKey: .recordHistory) ?? true
    }
}

public struct SearchResponseDTO: Codable, Sendable, Equatable {
    public var results: [SearchResultDTO]
    public var notices: [String]

    private enum CodingKeys: String, CodingKey {
        case results, notices
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        results = try container.decode([SearchResultDTO].self, forKey: .results)
        notices = try container.decodeIfPresent([String].self, forKey: .notices) ?? []
    }
}

public struct SearchResultDTO: Codable, Sendable, Equatable {
    public var url: String
    public var title: String
    public var snippet: String
    public var origin: Origin
    public var fetchedAt: Int64?
    public var vote: Vote?
}

/// Where a search result came from. Unknown kinds from a newer core are preserved as
/// `.other(kind:)` so the rest of the response still decodes.
public enum Origin: Sendable, Equatable {
    case live(provider: String)
    case local
    case both(provider: String)
    case other(kind: String)
}

extension Origin: Codable {
    private enum CodingKeys: String, CodingKey {
        case kind, provider
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try container.decode(String.self, forKey: .kind)
        switch kind {
        case "local":
            self = .local
        case "live", "both":
            // A known kind without its provider is as unknown as a new kind, like the core.
            guard let provider = try container.decodeIfPresent(String.self, forKey: .provider) else {
                self = .other(kind: kind)
                return
            }
            self = kind == "live" ? .live(provider: provider) : .both(provider: provider)
        default:
            self = .other(kind: kind)
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .live(let provider):
            try container.encode("live", forKey: .kind)
            try container.encode(provider, forKey: .provider)
        case .local:
            try container.encode("local", forKey: .kind)
        case .both(let provider):
            try container.encode("both", forKey: .kind)
            try container.encode(provider, forKey: .provider)
        case .other(let kind):
            try container.encode(kind, forKey: .kind)
        }
    }
}

// MARK: - page.get

public enum PageFormat: String, Codable, Sendable, Equatable {
    case markdown
    case html
}

public struct PageParams: Codable, Sendable, Equatable {
    public var url: String
    public var cacheOnly: Bool
    public var index: Bool
    public var format: PageFormat

    public init(
        url: String,
        cacheOnly: Bool = false,
        index: Bool = true,
        format: PageFormat = .markdown
    ) {
        self.url = url
        self.cacheOnly = cacheOnly
        self.index = index
        self.format = format
    }

    private enum CodingKeys: String, CodingKey {
        case url, cacheOnly, index, format
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        url = try container.decode(String.self, forKey: .url)
        cacheOnly = try container.decodeIfPresent(Bool.self, forKey: .cacheOnly) ?? false
        index = try container.decodeIfPresent(Bool.self, forKey: .index) ?? true
        format = try container.decodeIfPresent(PageFormat.self, forKey: .format) ?? .markdown
    }
}

/// Where a fetched page came from. Unknown values from a newer core are preserved.
public enum PageSource: Sendable, Equatable {
    case cache
    case live
    case unknown(String)
}

extension PageSource: Codable {
    public init(from decoder: Decoder) throws {
        switch try decoder.singleValueContainer().decode(String.self) {
        case "cache": self = .cache
        case "live": self = .live
        case let other: self = .unknown(other)
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .cache: try container.encode("cache")
        case .live: try container.encode("live")
        case .unknown(let raw): try container.encode(raw)
        }
    }
}

public struct PageDTO: Codable, Sendable, Equatable {
    public var url: String
    public var title: String
    public var markdown: String
    public var html: String?
    public var fetchedAt: Int64
    public var source: PageSource
    public var indexed: IndexOutcomeDTO
    public var truncated: Bool
}

/// Params of the methods that take only a URL: `index.add`, `pins.add`, `pins.remove`.
public struct UrlParams: Codable, Sendable, Equatable {
    public var url: String

    public init(url: String) {
        self.url = url
    }
}

// MARK: - index

/// Result of an indexing attempt. Unknown values from a newer core are preserved.
public enum IndexOutcome: Sendable, Equatable {
    case indexed
    case skipped
    case disabled
    case unknown(String)
}

extension IndexOutcome: Codable {
    public init(from decoder: Decoder) throws {
        switch try decoder.singleValueContainer().decode(String.self) {
        case "indexed": self = .indexed
        case "skipped": self = .skipped
        case "disabled": self = .disabled
        case let other: self = .unknown(other)
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .indexed: try container.encode("indexed")
        case .skipped: try container.encode("skipped")
        case .disabled: try container.encode("disabled")
        case .unknown(let raw): try container.encode(raw)
        }
    }
}

public struct IndexOutcomeDTO: Codable, Sendable, Equatable {
    public var outcome: IndexOutcome
    public var reason: String?
}

public struct IndexStatusDTO: Codable, Sendable, Equatable {
    public var documents: UInt64
    public var passages: UInt64
    public var dbBytes: UInt64
    public var budgetBytes: UInt64
}

public struct DomainsParams: Codable, Sendable, Equatable {
    public var limit: UInt32
    public var offset: UInt32

    public init(limit: UInt32 = 100, offset: UInt32 = 0) {
        self.limit = limit
        self.offset = offset
    }

    private enum CodingKeys: String, CodingKey {
        case limit, offset
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        limit = try container.decodeIfPresent(UInt32.self, forKey: .limit) ?? 100
        offset = try container.decodeIfPresent(UInt32.self, forKey: .offset) ?? 0
    }
}

public struct DomainDTO: Codable, Sendable, Equatable {
    public var domain: String
    public var documents: UInt64
    public var bytes: UInt64
    public var lastFetched: Int64?
}

public struct DomainPagesParams: Codable, Sendable, Equatable {
    public var host: String
    public var limit: UInt32
    public var offset: UInt32

    public init(host: String, limit: UInt32 = 50, offset: UInt32 = 0) {
        self.host = host
        self.limit = limit
        self.offset = offset
    }
}

public struct DomainPageDTO: Codable, Sendable, Equatable, Identifiable {
    public var url: String
    public var title: String
    public var fetchedAt: Int64
    public var pinned: Bool

    public var id: String { url }
}

public struct DomainPagesDTO: Codable, Sendable, Equatable {
    public var pages: [DomainPageDTO]
}

public struct ForgetResultDTO: Codable, Sendable, Equatable {
    public var removed: UInt64
}

public struct DatasetListParams: Codable, Sendable, Equatable {
    public var limit: UInt32

    public init(limit: UInt32 = 50) {
        self.limit = limit
    }
}

public struct DatasetSummaryDTO: Codable, Sendable, Equatable, Identifiable {
    public var id: String
    public var status: String
    public var description: String?
    public var rows: UInt64
    public var done: UInt64
    public var failed: UInt64
    public var skipped: UInt64
    public var pending: UInt64
    public var running: UInt64
    public var maxItems: UInt32
    public var createdAt: Int64
    public var finishedAt: Int64?
    public var error: String?
}

public struct DatasetListDTO: Codable, Sendable, Equatable {
    public var datasets: [DatasetSummaryDTO]
}

public enum ClearParams: Sendable, Equatable {
    case all
    case domain(domain: String)
}

extension ClearParams: Codable {
    private enum CodingKeys: String, CodingKey {
        case scope, domain
    }

    private enum Scope: String, Codable {
        case all, domain
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        switch try container.decode(Scope.self, forKey: .scope) {
        case .all:
            self = .all
        case .domain:
            self = .domain(domain: try container.decode(String.self, forKey: .domain))
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .all:
            try container.encode(Scope.all, forKey: .scope)
        case .domain(let domain):
            try container.encode(Scope.domain, forKey: .scope)
            try container.encode(domain, forKey: .domain)
        }
    }
}

public struct ClearResultDTO: Codable, Sendable, Equatable {
    public var removedDocuments: UInt64
}

// MARK: - feedback

public struct FeedbackParams: Codable, Sendable, Equatable {
    public var query: String
    public var url: String
    public var vote: Vote?

    public init(query: String, url: String, vote: Vote? = nil) {
        self.query = query
        self.url = url
        self.vote = vote
    }
}

// MARK: - history

public struct HistoryParams: Codable, Sendable, Equatable {
    public var prefix: String
    public var limit: UInt32

    public init(prefix: String = "", limit: UInt32 = 10) {
        self.prefix = prefix
        self.limit = limit
    }

    private enum CodingKeys: String, CodingKey {
        case prefix, limit
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        prefix = try container.decodeIfPresent(String.self, forKey: .prefix) ?? ""
        limit = try container.decodeIfPresent(UInt32.self, forKey: .limit) ?? 10
    }
}

public struct HistoryEntryDTO: Codable, Sendable, Equatable {
    public var query: String
    public var mode: SearchMode
    public var at: Int64
}

// MARK: - settings

/// A configured search provider as reported by the core. It reports only whether a key is set.
public enum ProviderDTO: Sendable, Equatable {
    case searxng(baseUrl: String)
    case brave(keySet: Bool)
    case tavily(keySet: Bool)
    case marginalia(keySet: Bool)
    case unknown(String)
}

extension ProviderDTO: Codable {
    private enum CodingKeys: String, CodingKey {
        case type, baseUrl, keySet
    }

    private enum Kind: String, Codable {
        case searxng, brave, tavily, marginalia
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let type = try container.decode(String.self, forKey: .type)
        switch Kind(rawValue: type) {
        case .searxng:
            self = .searxng(baseUrl: try container.decode(String.self, forKey: .baseUrl))
        case .brave:
            self = .brave(keySet: try container.decode(Bool.self, forKey: .keySet))
        case .tavily:
            self = .tavily(keySet: try container.decode(Bool.self, forKey: .keySet))
        case .marginalia:
            self = .marginalia(keySet: try container.decode(Bool.self, forKey: .keySet))
        case nil:
            self = .unknown(type)
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .searxng(let baseUrl):
            try container.encode(Kind.searxng, forKey: .type)
            try container.encode(baseUrl, forKey: .baseUrl)
        case .brave(let keySet):
            try container.encode(Kind.brave, forKey: .type)
            try container.encode(keySet, forKey: .keySet)
        case .tavily(let keySet):
            try container.encode(Kind.tavily, forKey: .type)
            try container.encode(keySet, forKey: .keySet)
        case .marginalia(let keySet):
            try container.encode(Kind.marginalia, forKey: .type)
            try container.encode(keySet, forKey: .keySet)
        case .unknown(let type):
            try container.encode(type, forKey: .type)
        }
    }
}

/// A provider update. API keys are write-only: this type holds them, so its description and
/// debug description redact them.
public enum ProviderPatch: Sendable, Equatable {
    case searxng(baseUrl: String)
    case brave(apiKey: String?)
    case tavily(apiKey: String?)
    case marginalia(apiKey: String?)
}

extension ProviderPatch: Codable {
    private enum CodingKeys: String, CodingKey {
        case type, baseUrl, apiKey
    }

    private enum Kind: String, Codable {
        case searxng, brave, tavily, marginalia
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        switch try container.decode(Kind.self, forKey: .type) {
        case .searxng:
            self = .searxng(baseUrl: try container.decode(String.self, forKey: .baseUrl))
        case .brave:
            self = .brave(apiKey: try container.decodeIfPresent(String.self, forKey: .apiKey))
        case .tavily:
            self = .tavily(apiKey: try container.decodeIfPresent(String.self, forKey: .apiKey))
        case .marginalia:
            self = .marginalia(apiKey: try container.decodeIfPresent(String.self, forKey: .apiKey))
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .searxng(let baseUrl):
            try container.encode(Kind.searxng, forKey: .type)
            try container.encode(baseUrl, forKey: .baseUrl)
        case .brave(let apiKey):
            try container.encode(Kind.brave, forKey: .type)
            try container.encodeIfPresent(apiKey, forKey: .apiKey)
        case .tavily(let apiKey):
            try container.encode(Kind.tavily, forKey: .type)
            try container.encodeIfPresent(apiKey, forKey: .apiKey)
        case .marginalia(let apiKey):
            try container.encode(Kind.marginalia, forKey: .type)
            try container.encodeIfPresent(apiKey, forKey: .apiKey)
        }
    }
}

extension ProviderPatch: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String {
        switch self {
        case .searxng(let baseUrl): "searxng(baseUrl: \(baseUrl))"
        case .brave(let apiKey): "brave(apiKey: \(apiKey == nil ? "nil" : "<redacted>"))"
        case .tavily(let apiKey): "tavily(apiKey: \(apiKey == nil ? "nil" : "<redacted>"))"
        case .marginalia(let apiKey): "marginalia(apiKey: \(apiKey == nil ? "nil" : "<redacted>"))"
        }
    }

    public var debugDescription: String { description }
}

public struct SettingsDTO: Codable, Sendable, Equatable {
    public var providers: [ProviderDTO]
    public var storageBudgetBytes: UInt64
    public var budgetOptions: [UInt64]
    public var crawlAllowlist: [String]
    public var recordHistory: Bool
    public var browsingIntegration: Bool
    public var httpEnabled: Bool
    /// Read-only mirror of the core `api.port`; a patch cannot change it.
    public var httpPort: UInt16
    public var semanticEnabled: Bool?
    public var rerankerStatus: RerankerStatusDTO?
    public var team: TeamDTO?
}

public struct RerankerStatusDTO: Codable, Sendable, Equatable {
    public var enabled: Bool
    public var installed: Bool
    public var running: Bool
    public var disabledReason: String?
}

public struct TeamDTO: Codable, Sendable, Equatable {
    public var bound: Bool
    public var keyCount: UInt64?
}

public struct ProviderTestParams: Encodable, Sendable {
    public var index: UInt32?
    public var provider: ProviderPatch?

    public init(index: UInt32? = nil, provider: ProviderPatch? = nil) {
        self.index = index
        self.provider = provider
    }
}

public struct ProviderTestResultDTO: Decodable, Sendable, Equatable {
    public var ok: Bool
    public var errorClass: String?
    public var message: String
}

public enum ModelKindDTO: String, Decodable, Sendable {
    case reranker, embed, unknown

    public init(from decoder: Decoder) throws {
        self = Self(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .unknown
    }
}

public struct InstallProgressDTO: Decodable, Sendable, Equatable {
    public var doneBytes: UInt64
    public var totalBytes: UInt64
}

public struct ModelDTO: Decodable, Sendable, Equatable {
    public var name: String
    public var displayName: String
    public var kind: ModelKindDTO
    public var installed: Bool
    public var sizeBytes: UInt64
    public var licence: String
    public var workerPresent: Bool
    public var installing: InstallProgressDTO?
    public var installError: String?
}

public struct ModelNameParams: Encodable, Sendable {
    public var name: String
    public init(name: String) { self.name = name }
}

public struct SettingsPatch: Codable, Sendable, Equatable {
    public var providers: [ProviderPatch]?
    public var storageBudgetBytes: UInt64?
    public var crawlAllowlist: [String]?
    public var recordHistory: Bool?
    public var browsingIntegration: Bool?
    public var httpEnabled: Bool?
    public var semanticEnabled: Bool?

    public init(
        providers: [ProviderPatch]? = nil,
        storageBudgetBytes: UInt64? = nil,
        crawlAllowlist: [String]? = nil,
        recordHistory: Bool? = nil,
        browsingIntegration: Bool? = nil,
        httpEnabled: Bool? = nil,
        semanticEnabled: Bool? = nil
    ) {
        self.providers = providers
        self.storageBudgetBytes = storageBudgetBytes
        self.crawlAllowlist = crawlAllowlist
        self.recordHistory = recordHistory
        self.browsingIntegration = browsingIntegration
        self.httpEnabled = httpEnabled
        self.semanticEnabled = semanticEnabled
    }
}

extension SettingsPatch: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String {
        var parts: [String] = []
        if let providers {
            parts.append("providers: [\(providers.map(\.description).joined(separator: ", "))]")
        }
        if let storageBudgetBytes { parts.append("storageBudgetBytes: \(storageBudgetBytes)") }
        if let crawlAllowlist { parts.append("crawlAllowlist: \(crawlAllowlist)") }
        if let recordHistory { parts.append("recordHistory: \(recordHistory)") }
        if let browsingIntegration { parts.append("browsingIntegration: \(browsingIntegration)") }
        if let httpEnabled { parts.append("httpEnabled: \(httpEnabled)") }
        if let semanticEnabled { parts.append("semanticEnabled: \(semanticEnabled)") }
        return "SettingsPatch(\(parts.joined(separator: ", ")))"
    }

    public var debugDescription: String { description }
}

/// A bearer token. Its description is redacted so it never lands in logs.
public struct TokenDTO: Codable, Sendable, Equatable {
    public let token: String

    public init(token: String) {
        self.token = token
    }
}

extension TokenDTO: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { "TokenDTO(token: <redacted>)" }
    public var debugDescription: String { description }
}

// MARK: - resources

public struct HttpStatusDTO: Codable, Sendable, Equatable {
    public var listening: Bool
    public var port: UInt16
    public var error: String?
}

public struct ResourcesDTO: Codable, Sendable, Equatable {
    public var coreRssBytes: UInt64?
    public var coreCpuPercent: Float?
    public var activeWorkers: UInt32?
    public var crawlQueueLen: UInt64?
    public var storageBytes: UInt64
    public var storageBudgetBytes: UInt64
    public var documents: UInt64
    public var http: HttpStatusDTO
}

// MARK: - pins

public struct PinDTO: Codable, Sendable, Equatable {
    public var url: String
    public var title: String
    public var fetchedAt: Int64
}

// MARK: - crawl.queue

public struct QueueParams: Codable, Sendable, Equatable {
    public var limit: UInt32

    public init(limit: UInt32 = 20) {
        self.limit = limit
    }

    private enum CodingKeys: String, CodingKey {
        case limit
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        limit = try container.decodeIfPresent(UInt32.self, forKey: .limit) ?? 20
    }
}

public enum QueueState: String, Codable, Sendable, Equatable {
    case queued
    case running
    case failed
}

public struct QueueItemDTO: Codable, Sendable, Equatable {
    public var url: String
    public var state: QueueState
    public var enqueuedAt: Int64
}

// MARK: - errors

public struct RPCErrorDTO: Codable, Sendable, Equatable {
    public var code: Int32
    public var message: String
    public var data: JSONValue?
}
