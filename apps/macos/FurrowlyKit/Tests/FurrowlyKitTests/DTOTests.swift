import XCTest
@testable import FurrowlyKit

final class DTOTests: XCTestCase {
    /// `apps/macos/FurrowlyKit/Tests/FurrowlyKitTests/DTOTests.swift` -> repository root.
    private static let repoRoot = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent() // FurrowlyKitTests
        .deletingLastPathComponent() // Tests
        .deletingLastPathComponent() // FurrowlyKit
        .deletingLastPathComponent() // macos
        .deletingLastPathComponent() // apps
        .deletingLastPathComponent() // repository root

    private var fixtures: URL {
        Self.repoRoot.appendingPathComponent("crates/furrowly-api/tests/fixtures/v1")
    }

    private var decoder: JSONDecoder {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return decoder
    }

    private var encoder: JSONEncoder {
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        return encoder
    }

    private struct Envelope<Result: Decodable>: Decodable {
        let result: Result?
        let error: RPCErrorDTO?
    }

    private struct ParamsEnvelope<Params: Decodable>: Decodable {
        let params: Params?
    }

    private func decodeResult<Result: Decodable>(_ file: String, as: Result.Type) throws -> Result {
        let data = try Data(contentsOf: fixtures.appendingPathComponent(file))
        let envelope = try decoder.decode(Envelope<Result>.self, from: data)
        return try XCTUnwrap(envelope.result, file)
    }

    private func decodeError(_ file: String) throws -> RPCErrorDTO {
        let data = try Data(contentsOf: fixtures.appendingPathComponent(file))
        let envelope = try decoder.decode(Envelope<Empty>.self, from: data)
        return try XCTUnwrap(envelope.error, file)
    }

    private func roundTripParams<Params: Codable>(_ file: String, as: Params.Type) throws {
        let data = try Data(contentsOf: fixtures.appendingPathComponent(file))
        let envelope = try decoder.decode(ParamsEnvelope<Params>.self, from: data)
        let params = try XCTUnwrap(envelope.params, file)
        let encoded = try encoder.encode(params)
        let envelopeJSON = try JSONSerialization.jsonObject(with: data) as? [String: Any]
        let original = try XCTUnwrap(envelopeJSON?["params"] as? [String: Any], file)
        let reencoded = try XCTUnwrap(JSONSerialization.jsonObject(with: encoded) as? [String: Any], file)
        XCTAssertEqual(original as NSDictionary, reencoded as NSDictionary, file)
    }

    func testEveryResponseFixtureDecodes() throws {
        let files = try FileManager.default
            .contentsOfDirectory(atPath: fixtures.path)
            .filter { $0.hasSuffix(".response.json") }
            .sorted()
        XCTAssertEqual(files.count, 20, "response fixtures: \(files)")

        for file in files {
            switch file {
            case "crawl.queue.response.json":
                let items = try decodeResult(file, as: [QueueItemDTO].self)
                XCTAssertEqual(items.map(\.state), [.queued, .running, .failed])
            case "feedback.reset.response.json", "feedback.set.response.json",
                "history.clear.response.json", "pins.add.response.json",
                "pins.remove.response.json":
                _ = try decodeResult(file, as: Empty.self)
            case "hello.response.json":
                let hello = try decodeResult(file, as: HelloResult.self)
                XCTAssertEqual(hello.version, 1)
                XCTAssertEqual(hello.capabilities, ["pins", "crawl_queue", "resources_live"])
            case "history.list.response.json":
                let entries = try decodeResult(file, as: [HistoryEntryDTO].self)
                XCTAssertEqual(entries.map(\.mode), [.hybrid, .live, .local])
            case "http.rotate_token.response.json", "http.token.response.json":
                let token = try decodeResult(file, as: TokenDTO.self)
                XCTAssertFalse(token.token.isEmpty)
            case "index.add.response.json":
                let outcome = try decodeResult(file, as: IndexOutcomeDTO.self)
                XCTAssertEqual(outcome.outcome, .indexed)
                XCTAssertNil(outcome.reason)
            case "index.clear.response.json":
                let cleared = try decodeResult(file, as: ClearResultDTO.self)
                XCTAssertEqual(cleared.removedDocuments, 1284)
            case "index.domains.response.json":
                let domains = try decodeResult(file, as: [DomainDTO].self)
                XCTAssertEqual(domains.map(\.domain), ["docs.rs", "tokio.rs", "doc.rust-lang.org"])
                XCTAssertNil(domains[2].lastFetched)
            case "index.status.response.json":
                let status = try decodeResult(file, as: IndexStatusDTO.self)
                XCTAssertEqual(status.documents, 1284)
            case "page.get.response.json":
                let page = try decodeResult(file, as: PageDTO.self)
                XCTAssertEqual(page.source, .cache)
                XCTAssertEqual(page.indexed.outcome, .indexed)
                XCTAssertFalse(page.truncated)
                XCTAssertNotNil(page.html)
            case "pins.list.response.json":
                let pins = try decodeResult(file, as: [PinDTO].self)
                XCTAssertEqual(pins.count, 2)
            case "resources.get.response.json":
                let resources = try decodeResult(file, as: ResourcesDTO.self)
                XCTAssertEqual(resources.http.port, 47615)
                XCTAssertEqual(resources.http.listening, true)
                XCTAssertEqual(resources.coreCpuPercent, 2.5)
            case "search.response.json":
                let response = try decodeResult(file, as: SearchResponseDTO.self)
                XCTAssertEqual(response.results.map(\.origin), [
                    .live(provider: "duckduckgo"),
                    .local,
                    .both(provider: "brave"),
                ])
                XCTAssertEqual(response.results[2].vote, .up)
                XCTAssertEqual(response.notices, ["Some results came from the local cache."])
            case "settings.get.response.json", "settings.update.response.json":
                let settings = try decodeResult(file, as: SettingsDTO.self)
                XCTAssertEqual(settings.providers, [
                    .searxng(baseUrl: "https://searx.be"),
                    .brave(keySet: true),
                    .tavily(keySet: false),
                    .duckduckgo,
                ])
                XCTAssertEqual(settings.httpPort, 47615)
                XCTAssertEqual(settings.budgetOptions.count, 4)
            default:
                XCTFail("No decode assertion for fixture \(file)")
            }
        }
    }

    func testDecodesFutureFieldsAndUnknownOrigin() throws {
        let response = try decodeResult("search.response.future.json", as: SearchResponseDTO.self)
        XCTAssertEqual(response.results.count, 4)
        XCTAssertEqual(response.results[0].origin, .live(provider: "duckduckgo"))
        XCTAssertEqual(response.results[3].origin, .other(kind: "future"))
        XCTAssertEqual(response.notices, [])
    }

    func testSettingsPatchEncodesOnlySetFields() throws {
        let data = try encoder.encode(SettingsPatch(recordHistory: false))
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Bool])
        XCTAssertEqual(object, ["record_history": false])
    }

    func testProviderPatchesEncodeAndRedactKeys() throws {
        let patch = SettingsPatch(providers: [
            .duckduckgo,
            .searxng(baseUrl: "https://searx.be"),
            .brave(apiKey: "brave-secret"),
            .tavily(apiKey: nil),
        ])
        let data = try encoder.encode(patch)
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        let providers = try XCTUnwrap(object["providers"] as? [[String: Any]])
        XCTAssertEqual(providers[0]["type"] as? String, "duckduckgo")
        XCTAssertEqual(providers[1]["type"] as? String, "searxng")
        XCTAssertEqual(providers[1]["base_url"] as? String, "https://searx.be")
        XCTAssertEqual(providers[2]["type"] as? String, "brave")
        XCTAssertEqual(providers[2]["api_key"] as? String, "brave-secret")
        XCTAssertEqual(providers[3]["type"] as? String, "tavily")
        XCTAssertNil(providers[3]["api_key"])

        XCTAssertFalse(String(describing: patch).contains("brave-secret"))
        XCTAssertFalse(String(reflecting: patch).contains("brave-secret"))
        XCTAssertFalse(String(describing: ProviderPatch.brave(apiKey: "brave-secret")).contains("brave-secret"))
        XCTAssertFalse(String(reflecting: ProviderPatch.tavily(apiKey: "tavily-secret")).contains("tavily-secret"))
        XCTAssertFalse(String(describing: TokenDTO(token: "bearer-secret")).contains("bearer-secret"))

        let decoded = try decoder.decode(SettingsPatch.self, from: Data(#"""
            {"providers":[{"type":"searxng","base_url":"https://searx.be"},{"type":"brave","api_key":"brave-secret"}]}
            """#.utf8))
        XCTAssertEqual(decoded.providers, [
            .searxng(baseUrl: "https://searx.be"),
            .brave(apiKey: "brave-secret"),
        ])
    }

    func testUnknownResultEnumValuesDoNotFailDecode() throws {
        let json = """
            {"url":"https://example.com","title":"t","markdown":"m","fetched_at":1,
             "source":"websocket","indexed":{"outcome":"deferred","reason":"later"},"truncated":false}
            """
        let page = try decoder.decode(PageDTO.self, from: Data(json.utf8))
        XCTAssertEqual(page.source, .unknown("websocket"))
        XCTAssertEqual(page.indexed.outcome, .unknown("deferred"))
        XCTAssertEqual(page.indexed.reason, "later")
    }

    func testSearchResponseDefaultsNotices() throws {
        let response = try decoder.decode(
            SearchResponseDTO.self,
            from: Data(#"{"results":[]}"#.utf8)
        )
        XCTAssertEqual(response.notices, [])
    }

    func testRequestFixturesRoundTrip() throws {
        try roundTripParams("crawl.queue.request.json", as: QueueParams.self)
        try roundTripParams("feedback.reset.request.json", as: Empty.self)
        try roundTripParams("feedback.set.request.json", as: FeedbackParams.self)
        try roundTripParams("hello.request.json", as: HelloParams.self)
        try roundTripParams("history.clear.request.json", as: Empty.self)
        try roundTripParams("history.list.request.json", as: HistoryParams.self)
        try roundTripParams("http.rotate_token.request.json", as: Empty.self)
        try roundTripParams("http.token.request.json", as: Empty.self)
        try roundTripParams("index.add.request.json", as: UrlParams.self)
        try roundTripParams("index.clear.request.json", as: ClearParams.self)
        try roundTripParams("index.domains.request.json", as: DomainsParams.self)
        try roundTripParams("index.status.request.json", as: Empty.self)
        try roundTripParams("page.get.request.json", as: PageParams.self)
        try roundTripParams("pins.add.request.json", as: UrlParams.self)
        try roundTripParams("pins.list.request.json", as: Empty.self)
        try roundTripParams("pins.remove.request.json", as: UrlParams.self)
        try roundTripParams("resources.get.request.json", as: Empty.self)
        try roundTripParams("search.request.json", as: SearchParams.self)
        try roundTripParams("settings.get.request.json", as: Empty.self)
        try roundTripParams("settings.update.request.json", as: SettingsPatch.self)
    }

    func testErrorFixturesDecode() throws {
        let handshake = try decodeError("error.handshake_required.json")
        XCTAssertEqual(handshake.code, -32002)
        XCTAssertEqual(handshake.message, "Handshake required")
        XCTAssertNil(handshake.data)

        let unsupported = try decodeError("error.unsupported_version.json")
        XCTAssertEqual(unsupported.code, -32001)
        guard case .object(let data)? = unsupported.data else {
            return XCTFail("expected an object in error data")
        }
        XCTAssertEqual(data["supported"], .array([.number(1)]))
    }
}
