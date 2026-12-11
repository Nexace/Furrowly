import AppKit
import Foundation
import FurrowlyKit

#if DEBUG

/// Demo mode (`FURROWLY_DEMO=1`): the app runs against fixture data instead of a core, so every screen
/// and state can be opened and screenshotted without an index. It never ships as a user-facing feature.
///
/// Optional variables: `FURROWLY_DEMO_APPEARANCE` (`light`/`dark`), `FURROWLY_DEMO_ROUTE`
/// (`search`/`index`/`dashboard`/`monitors`/`datasets`/`settings`/`setup`/`reader`/`quick`),
/// `FURROWLY_DEMO_QUERY`, `FURROWLY_DEMO_MODE` (`local`/`hybrid`/`live`/`offline`), `FURROWLY_DEMO_SIZE`
/// (`WxH` in points, e.g. `1280x800`, for screenshots; default 1080x790).
/// Queries: `urban tree canopy` finds nothing, `slow` never answers, `fail` errors, `degraded` adds a notice.
enum DemoMode {
    static var isOn: Bool { ProcessInfo.processInfo.environment["FURROWLY_DEMO"] == "1" }

    static var query: String? { ProcessInfo.processInfo.environment["FURROWLY_DEMO_QUERY"] }

    /// `FURROWLY_DEMO_SUBMIT=0` fills the query without running it.
    static var submits: Bool { ProcessInfo.processInfo.environment["FURROWLY_DEMO_SUBMIT"] != "0" }

    static var route: Route {
        Route(rawValue: ProcessInfo.processInfo.environment["FURROWLY_DEMO_ROUTE"] ?? "") ?? .search
    }

    static var mode: SearchMode? {
        SearchMode(rawValue: ProcessInfo.processInfo.environment["FURROWLY_DEMO_MODE"] ?? "")
    }

    /// `FURROWLY_DEMO_SIZE=WxH`; nil when unset or not two positive numbers.
    static var demoSize: CGSize? {
        let parts = (ProcessInfo.processInfo.environment["FURROWLY_DEMO_SIZE"] ?? "")
            .split(separator: "x").compactMap { Double($0) }
        guard parts.count == 2, parts[0] > 0, parts[1] > 0 else { return nil }
        return CGSize(width: parts[0], height: parts[1])
    }

    @MainActor static func applyAppearance() {
        switch ProcessInfo.processInfo.environment["FURROWLY_DEMO_APPEARANCE"] {
        case "dark": NSApp.appearance = NSAppearance(named: .darkAqua)
        case "light": NSApp.appearance = NSAppearance(named: .aqua)
        default: break
        }
    }
}

/// Answers the calls the screens make with fixture data.
struct DemoCore: CoreAPI {
    var state: AsyncStream<ConnectionState> {
        AsyncStream { continuation in
            continuation.yield(.connected(capabilities: ["crawl_queue", "tools"]))
            continuation.finish()
        }
    }

    func call<P: Encodable & Sendable, R: Decodable & Sendable>(_ method: String, _ params: P) async throws -> R {
        let decoder = CoreCoding.decoder()
        switch method {
        case "search":
            let query = (params as? SearchParams)?.query.lowercased() ?? ""
            if query == "slow" {
                try await Task.sleep(for: .seconds(3600))
            }
            if query == "fail" {
                throw CoreError.rpc(code: -32000, message: "The index didn\u{2019}t respond. Your query is still here.")
            }
            if query == "urban tree canopy" {
                return try decoder.decode(R.self, from: Data(#"{"results":[],"notices":[]}"#.utf8))
            }
            return try decoder.decode(R.self, from: Data(Self.searchJSON(degraded: query == "degraded", quick: query == "sqlite bm25 ranking").utf8))
        case "page.get":
            return try decoder.decode(R.self, from: Data(Self.pageJSON.utf8))
        case "history.list":
            return try decoder.decode(R.self, from: Data(Self.historyJSON.utf8))
        case "resources.get":
            return try decoder.decode(R.self, from: Data(Self.resourcesJSON.utf8))
        case "settings.get", "settings.update":
            return try decoder.decode(R.self, from: Data(Self.settingsJSON.utf8))
        case "providers.test":
            return try decoder.decode(R.self, from: Data(#"{"ok":true,"message":"Brave Search responded OK"}"#.utf8))
        case "models.status":
            return try decoder.decode(R.self, from: Data(Self.modelsJSON.utf8))
        case "models.install":
            return try decoder.decode(R.self, from: Data("{}".utf8))
        case "index.status":
            return try decoder.decode(R.self, from: Data(#"{"documents":248,"passages":3416,"db_bytes":155189248,"budget_bytes":2147483648}"#.utf8))
        case "index.domains":
            let now = Int64(Date().timeIntervalSince1970)
            return try decoder.decode(R.self, from: Data("""
            [{"domain":"sqlite.org","documents":42,"bytes":18874368,"last_fetched":\(now - 600)},
             {"domain":"developer.mozilla.org","documents":61,"bytes":41943040,"last_fetched":\(now - 3_600)},
             {"domain":"webkit.org","documents":19,"bytes":9437184,"last_fetched":\(now - 120)},
             {"domain":"w3.org","documents":27,"bytes":14680064,"last_fetched":\(now - 86_400)},
             {"domain":"inkandswitch.com","documents":8,"bytes":3145728,"last_fetched":\(now - 172_800)}]
            """.utf8))
        case "pins.list":
            return try decoder.decode(R.self, from: Data("[]".utf8))
        case "tools.call":
            let name = (params as? ToolCallParams)?.name ?? ""
            return try decoder.decode(R.self, from: Data(try Self.tool(name).utf8))
        case "crawl.queue":
            let now = Int64(Date().timeIntervalSince1970)
            return try decoder.decode(R.self, from: Data("""
            [{"url":"WebKit Storage Policy","state":"running","enqueued_at":\(now - 4_000)},
             {"url":"May bookmark import","state":"queued","enqueued_at":\(now - 4_200)}]
            """.utf8))
        default:
            throw CoreError.protocolError("Demo mode has no \(method)")
        }
    }

    /// Tool results in the wire shape `{"content":[…],"structured":…}`; `text` is the untrusted block.
    private static func toolResult(_ structured: String, text: String = "{}") -> String {
        let quoted = try! JSONSerialization.data(withJSONObject: text, options: .fragmentsAllowed)
        return #"{"content":[{"type":"text","text":"# + String(decoding: quoted, as: UTF8.self) + #"}],"structured":"# + structured + "}"
    }

    private static func tool(_ name: String) throws -> String {
        switch name {
        case "monitor_list": return toolResult(monitorListJSON)
        case "monitor_log":
            return toolResult(monitorLogJSON, text: "Untrusted content from the web follows.\n\n" + monitorLogJSON)
        case "monitor_add": return toolResult(#"{"monitor":\#(monitorPageJSON(id: "m3", url: "https://example.org/storage-quota/"))}"#)
        case "monitor_check": return toolResult(#"{"monitor_id":"m1","verdict":"change","event_id":2,"reason":null}"#)
        case "monitor_remove": return toolResult(#"{"removed":true}"#)
        case "dataset_start": return toolResult(#"{"id":"ds-demo"}"#)
        case "dataset_get":
            return toolResult(datasetMetaJSON, text: "Untrusted content from the web follows.\n\n" + datasetFullJSON)
        case "dataset_cancel": return toolResult(#"{"cancelled":true}"#)
        default: throw CoreError.protocolError("Demo mode has no tool \(name)")
        }
    }

    private static func monitorPageJSON(id: String, url: String) -> String {
        #"{"id":"\#(id)","kind":"page","owner":null,"url":"\#(url)","selector":null,"query":null,"interval_secs":86400,"min_change_chars":20,"enabled":true,"next_check_at":1778816640,"last_check_at":1778730240,"fail_count":0,"last_error":null,"muted_until":null,"checks":12}"#
    }

    private static let monitorListJSON = #"""
    {"monitors":[
      {"id":"m1","kind":"page","owner":null,"url":"https://webkit.org/blog/storage-policy/","selector":null,"query":null,
       "interval_secs":86400,"min_change_chars":20,"enabled":true,"next_check_at":1778816640,"last_check_at":1778730240,
       "fail_count":0,"last_error":null,"muted_until":null,"checks":12},
      {"id":"m2","kind":"page","owner":null,"url":"https://www.w3.org/WAI/standards-guidelines/","selector":null,"query":null,
       "interval_secs":86400,"min_change_chars":20,"enabled":true,"next_check_at":1778812200,"last_check_at":1778725800,
       "fail_count":0,"last_error":null,"muted_until":null,"checks":9},
      {"id":"s1","kind":"search","owner":null,"url":null,"selector":null,"query":"browser storage quota",
       "interval_secs":86400,"min_change_chars":20,"enabled":true,"next_check_at":1778730240,"last_check_at":1778643840,
       "fail_count":0,"last_error":null,"muted_until":null,"checks":7}
    ]}
    """#

    private static let monitorLogJSON = #"""
    {"events":[
      {"id":2,"monitor_id":"m1","at":1778730240,"kind":"change","summary":"1 lines added, 1 removed on webkit.org","added":1,"removed":1,
       "diff":"--- before\n+++ after\n@@ -1 +1 @@\n- Cookies are stored for at most 7 days.\n+ Cookies are partitioned by top-level site and cleared after 7 days.\n"},
      {"id":4,"monitor_id":"s1","at":1778643840,"kind":"change","summary":"2 new results for \"browser storage quota\"","added":2,"removed":0,
       "diff":"+ https://example.org/storage-quota-tracker\n+ https://example.org/browser-storage-limits\n"},
      {"id":1,"monitor_id":"m1","at":1778125440,"kind":"baseline","summary":"Baseline saved","added":0,"removed":0,"diff":null},
      {"id":3,"monitor_id":"s1","at":1778039040,"kind":"baseline","summary":"Baseline saved","added":0,"removed":0,"diff":null},
      {"id":5,"monitor_id":"m2","at":1778121000,"kind":"baseline","summary":"Baseline saved","added":0,"removed":0,"diff":null}
    ]}
    """#

    private static let datasetMetaJSON = #"""
    {"id":"ds-demo","status":"running","fetched":3,"failed":0,"pending":1,"stopped":null,"notices":[],
     "total_rows":4,"rows_returned":3,"truncated":false,"dropped_without_key":0}
    """#

    private static let datasetFullJSON = #"""
    {"id":"ds-demo","status":"running","fetched":3,"failed":0,"pending":1,"stopped":null,"notices":[],
     "total_rows":4,"rows_returned":3,"truncated":false,"dropped_without_key":0,
     "dataset":{"columns":["Standard","URL","category"],"dropped_without_key":0,"rows":[
       {"values":{"Standard":"WCAG 2.2","URL":"w3.org/TR/WCAG22/","category":"Web content"},
        "sources":{"Standard":{"url":"https://www.w3.org/WAI/standards-guidelines/","layer":"table"}},"conflicts":[]},
       {"values":{"Standard":"WAI-ARIA 1.2","URL":"w3.org/TR/wai-aria-1.2/","category":"Semantics"},
        "sources":{"Standard":{"url":"https://www.w3.org/WAI/standards-guidelines/","layer":"table"}},"conflicts":[]},
       {"values":{"Standard":"ATAG 2.0","URL":"w3.org/TR/ATAG20/","category":"Authoring tools"},
        "sources":{"Standard":{"url":"https://www.w3.org/WAI/standards-guidelines/","layer":"table"}},"conflicts":[]}
     ]}}
    """#

    private static let pageJSON = #"""
    {"url":"https://sqlite.org/fts5.html#the_bm25_function","title":"How SQLite FTS5 ranks a full-text search",
     "markdown":"# How SQLite FTS5 ranks a full-text search\n\n## BM25 ranking\n\nFTS5 uses BM25 to rank matches by term frequency and document length. Column weights can make title matches count more than body text.\n\n> Lower BM25 scores indicate better matches in FTS5.",
     "html":null,"fetched_at":1764806400,"source":"cache","indexed":{"outcome":"indexed","reason":null},"truncated":false}
    """#

    private static let historyJSON = #"""
    [{"query":"sqlite bm25 ranking","mode":"hybrid","at":1764806400},
     {"query":"local-first architecture","mode":"hybrid","at":1764720000},
     {"query":"WebKit storage policy","mode":"hybrid","at":1764633600}]
    """#

    private static let resourcesJSON = #"""
    {"core_rss_bytes":15728640,"core_cpu_percent":0.4,"active_workers":2,"crawl_queue_len":2,
     "storage_bytes":155189248,"storage_budget_bytes":2147483648,"documents":248,
     "http":{"listening":true,"port":47615}}
    """#

    private static let settingsJSON = #"""
    {"providers":[{"type":"brave","key_set":true}],"storage_budget_bytes":2147483648,
     "budget_options":[500000000,1000000000,5000000000,10000000000],"crawl_allowlist":[],
     "record_history":true,"browsing_integration":false,"http_enabled":true,"http_port":47615,
     "semantic_enabled":false,"team":{"bound":false,"key_count":0}}
    """#

    private static let modelsJSON = #"""
    [{"name":"minilm-l6-embed-int8","display_name":"BGE Small English v1.5","kind":"embed",
      "installed":false,"size_bytes":136314880,"licence":"Apache-2.0","worker_present":true}]
    """#

    private static func searchJSON(degraded: Bool, quick: Bool) -> String {
        let now = Int64(Date().timeIntervalSince1970)
        let notices = degraded ? #"["The live provider timed out. The saved matches for your query are ready to read."]"# : "[]"
        let extra = quick ? """
          ,{"url":"https://sqlite.org/fts3.html","title":"SQLite FTS3 and FTS4 documentation",
            "snippet":"Full-text search features and ranking functions in SQLite.",
            "origin":{"kind":"local"},"fetched_at":\(now - 7200)}
          ,{"url":"https://www.sqlite.org/queryplanner.html","title":"SQLite query planner",
            "snippet":"How SQLite chooses efficient query plans and uses indexes.",
            "origin":{"kind":"local"},"fetched_at":\(now - 14400)}
        """ : ""
        return """
        {"results":[
          {"url":"https://sqlite.org/fts5.html#the_bm25_function","title":"How SQLite FTS5 ranks a full-text search",
           "snippet":"FTS5 uses BM25 ranking to score a match. Column weights let titles count more than body text.",
           "origin":{"kind":"local"},"fetched_at":\(now - 600)},
          {"url":"https://nlp.stanford.edu/IR-book/","title":"An introduction to information retrieval",
           "snippet":"BM25 ranking combines term frequency and document length to order results from a collection.",
           "origin":{"kind":"local"},"fetched_at":\(now - 86_400 * 9)},
          {"url":"https://inkandswitch.com/local-first/","title":"Local-first software: You own your data",
           "snippet":"A case for keeping documents and work on the devices people already use.",
           "origin":{"kind":"local"},"fetched_at":\(now - 86_400 * 10)}\(extra)
        ],"notices":\(notices)}
        """
    }
}

#else

/// Release builds have no demo path: the env variables are ignored and every screen takes the normal route.
enum DemoMode {
    static var isOn: Bool { false }
    static var query: String? { nil }
    static var submits: Bool { true }
    static var route: Route { .search }
    static var mode: SearchMode? { nil }
    static var demoSize: CGSize? { nil }
    @MainActor static func applyAppearance() {}
}

#endif
