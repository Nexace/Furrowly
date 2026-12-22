import XCTest
@testable import FurrowlyKit

@MainActor
final class SettingsViewModelTests: XCTestCase {
    private func settingsJSON(
        searxng: String? = nil,
        brave: Bool = false,
        braveKeySet: Bool = false,
        tavily: Bool = false,
        tavilyKeySet: Bool = false,
        marginalia: Bool = false,
        marginaliaKeySet: Bool = false,
        budget: UInt64 = 500_000_000,
        allowlist: [String] = [],
        recordHistory: Bool = true,
        browsingIntegration: Bool = false,
        httpEnabled: Bool = true,
        httpPort: UInt16 = 47615
    ) -> Data {
        var providers: [String] = []
        if let searxng { providers.append(#"{"type":"searxng","base_url":"\#(searxng)"}"#) }
        if brave { providers.append(#"{"type":"brave","key_set":\#(braveKeySet)}"#) }
        if tavily { providers.append(#"{"type":"tavily","key_set":\#(tavilyKeySet)}"#) }
        if marginalia { providers.append(#"{"type":"marginalia","key_set":\#(marginaliaKeySet)}"#) }
        let allow = allowlist.map { #""\#($0)""# }.joined(separator: ",")
        let json = #"{"providers":[\#(providers.joined(separator: ","))],"storage_budget_bytes":\#(budget),"budget_options":[500000000,1000000000,5000000000,10000000000],"crawl_allowlist":[\#(allow)],"record_history":\#(recordHistory),"browsing_integration":\#(browsingIntegration),"http_enabled":\#(httpEnabled),"http_port":\#(httpPort)}"#
        return Data(json.utf8)
    }

    private func resourcesJSON(
        listening: Bool = true,
        port: UInt16 = 47615,
        error: String? = nil
    ) -> Data {
        let errorPart = error.map { #","error":"\#($0)""# } ?? ""
        let json = #"{"storage_bytes":1,"storage_budget_bytes":500000000,"documents":0,"http":{"listening":\#(listening),"port":\#(port)\#(errorPart)}}"#
        return Data(json.utf8)
    }

    private let empty = Result<Data, CoreError>.success(Data("{}".utf8))

    private func loaded(_ settings: Data? = nil) async -> (SettingsViewModel, FakeCore) {
        let core = FakeCore()
        core.responses["settings.get"] = .success(settings ?? settingsJSON())
        core.responses["resources.get"] = .success(resourcesJSON())
        let vm = SettingsViewModel(core: core)
        await vm.load()
        return (vm, core)
    }

    private func params(_ core: FakeCore, _ index: Int? = nil) throws -> NSDictionary {
        let call = try XCTUnwrap(index.map { core.calls[$0] } ?? core.calls.last)
        return try XCTUnwrap(JSONSerialization.jsonObject(with: call.params) as? NSDictionary)
    }

    private func updates(_ core: FakeCore) -> [(method: String, params: Data)] {
        core.calls.filter { $0.method == "settings.update" }
    }

    // MARK: - load

    func testLoadMapsProviders() async {
        let (vm, core) = await loaded(settingsJSON(brave: true, braveKeySet: true))
        XCTAssertTrue(vm.braveEnabled)
        XCTAssertTrue(vm.braveKeySet)
        XCTAssertEqual(vm.searxngURL, "")
        XCTAssertFalse(vm.tavilyEnabled)
        XCTAssertFalse(vm.tavilyKeySet)
        XCTAssertEqual(core.calls.map(\.method), ["settings.get", "resources.get"])
        XCTAssertEqual(vm.httpStatus, HttpStatusDTO(listening: true, port: 47615, error: nil))
        XCTAssertNil(vm.errorMessage)
    }

    func testBrowsingIntegrationOffByDefaultFixture() async {
        let (vm, _) = await loaded()
        XCTAssertFalse(vm.browsingIntegration)
        XCTAssertTrue(vm.recordHistory)
        XCTAssertEqual(vm.httpPort, 47615)
    }

    func testTemplateUsesPort() async {
        let (vm, _) = await loaded(settingsJSON(httpPort: 47615))
        XCTAssertEqual(vm.searchEngineTemplate, "http://127.0.0.1:47615/search?q=%s")
    }

    func testExtendedSettingsDecode() throws {
        let json = String(decoding: settingsJSON(), as: UTF8.self).dropLast()
            + #","semantic_enabled":false,"reranker_status":{"enabled":true,"installed":true,"running":false},"team":{"bound":false,"key_count":0}}"#
        let settings = try CoreCoding.decoder().decode(SettingsDTO.self, from: Data(json.utf8))
        XCTAssertEqual(settings.semanticEnabled, false)
        XCTAssertEqual(settings.rerankerStatus?.installed, true)
        XCTAssertEqual(settings.team?.keyCount, 0)
    }

    func testProviderTestUsesCandidateAndStoredKey() async throws {
        let (vm, core) = await loaded(settingsJSON(brave: true, braveKeySet: true))
        core.responses["providers.test"] = .success(Data(#"{"ok":true,"message":"answered"}"#.utf8))
        vm.braveKey = "candidate"
        await vm.testBraveProvider()
        XCTAssertEqual(vm.providerTestMessage, "answered")
        XCTAssertFalse(vm.isTestingProvider)
        XCTAssertEqual(core.calls.last?.method, "providers.test")
        var provider = try XCTUnwrap(try params(core)["provider"] as? [String: String])
        XCTAssertEqual(provider["api_key"], "candidate")
        vm.braveKey = ""
        await vm.testBraveProvider()
        provider = try XCTUnwrap(try params(core)["provider"] as? [String: String])
        XCTAssertNil(provider["api_key"])
        XCTAssertEqual(provider["type"], "brave")
        XCTAssertTrue(vm.providerConfigured)
    }

    func testModelsLoadAndInstall() async throws {
        let (vm, core) = await loaded()
        core.responses["models.status"] = .success(Data(#"[{"name":"embed","display_name":"Embedding","kind":"embed","installed":false,"size_bytes":123,"licence":"Apache-2.0","worker_present":true}]"#.utf8))
        core.responses["models.install"] = empty
        await vm.loadModels()
        XCTAssertEqual(vm.embedModel?.name, "embed")
        await vm.installModel("embed")
        XCTAssertFalse(vm.isInstallingModel)
        let install = try XCTUnwrap(core.calls.first { $0.method == "models.install" })
        let params = try XCTUnwrap(JSONSerialization.jsonObject(with: install.params) as? [String: String])
        XCTAssertEqual(params["name"], "embed")
        XCTAssertEqual(core.calls.last?.method, "models.status")
    }

    func testUnknownModelKindDecodes() throws {
        let kind = try CoreCoding.decoder().decode(ModelKindDTO.self, from: Data(#""future""#.utf8))
        XCTAssertEqual(kind, .unknown)
    }

    // MARK: - save patches

    func testSaveSendsOnlyChangedFields() async throws {
        let (vm, core) = await loaded()
        core.responses["settings.update"] = .success(settingsJSON(budget: 1_000_000_000))
        vm.budget = 1_000_000_000
        await vm.save()
        XCTAssertEqual(try params(core), ["storage_budget_bytes": 1_000_000_000])
    }

    func testBraveKeySentOnceThenCleared() async throws {
        let (vm, core) = await loaded(settingsJSON(brave: true, braveKeySet: false))
        core.responses["settings.update"] = .success(settingsJSON(brave: true, braveKeySet: true))
        vm.braveKey = "k"
        await vm.save()
        let providers = try XCTUnwrap(try params(core)["providers"] as? [[String: Any]])
        XCTAssertTrue(providers.contains {
            $0["type"] as? String == "brave" && $0["api_key"] as? String == "k"
        }, "\(providers)")
        XCTAssertEqual(vm.braveKey, "")
        XCTAssertTrue(vm.braveKeySet)

        vm.recordHistory = false
        await vm.save()
        XCTAssertNil(try params(core)["providers"])
        XCTAssertEqual(updates(core).count, 2)
    }

    func testEnabledBraveWithoutNewKeySendsNullKey() async throws {
        let (vm, core) = await loaded(settingsJSON(brave: false))
        core.responses["settings.update"] = .success(settingsJSON(brave: true))
        vm.braveEnabled = true
        await vm.save()
        let providers = try XCTUnwrap(try params(core)["providers"] as? [[String: Any]])
        let brave = try XCTUnwrap(providers.first { $0["type"] as? String == "brave" })
        XCTAssertNil(brave["api_key"])
        XCTAssertEqual(brave.count, 1)
    }

    func testKeysClearedAfterSave() async {
        let (vm, core) = await loaded(settingsJSON(brave: true, braveKeySet: true, tavily: true, tavilyKeySet: true))
        core.responses["settings.update"] = .success(
            settingsJSON(brave: true, braveKeySet: true, tavily: true, tavilyKeySet: true))
        vm.braveKey = "b"
        vm.tavilyKey = "t"
        await vm.save()
        XCTAssertEqual(vm.braveKey, "")
        XCTAssertEqual(vm.tavilyKey, "")
        XCTAssertTrue(vm.braveKeySet)
        XCTAssertTrue(vm.tavilyKeySet)
    }

    func testUnchangedFieldsNeverSent() async {
        let (vm, core) = await loaded()
        await vm.save()
        XCTAssertEqual(core.calls.map(\.method), ["settings.get", "resources.get"])
        XCTAssertNil(vm.errorMessage)
    }

    func testEchoOfRedactedSearxngURLAllowed() async throws {
        let (vm, core) = await loaded(settingsJSON(searxng: "https://searx.be"))
        core.responses["settings.update"] = .success(
            settingsJSON(searxng: "https://searx.be", recordHistory: false))
        vm.recordHistory = false
        await vm.save()
        XCTAssertEqual(try params(core), ["record_history": false])
        XCTAssertEqual(vm.searxngURL, "https://searx.be")
    }

    func testEchoOfRedactedSearxngURLSentWhenProvidersChange() async throws {
        let (vm, core) = await loaded(
            settingsJSON(searxng: "https://searx.be", brave: true, braveKeySet: true))
        core.responses["settings.update"] = .success(settingsJSON(searxng: "https://searx.be"))
        vm.braveEnabled = false
        await vm.save()
        let providers = try XCTUnwrap(try params(core)["providers"] as? [[String: Any]])
        XCTAssertEqual(providers.count, 1)
        XCTAssertEqual(providers.first?["type"] as? String, "searxng")
        XCTAssertEqual(providers.first?["base_url"] as? String, "https://searx.be")
    }

    func testHttpStatusTextShowsServerError() async {
        let core = FakeCore()
        core.responses["settings.get"] = .success(settingsJSON())
        core.responses["resources.get"] = .success(
            resourcesJSON(listening: false, error: "port 47615 is in use"))
        let vm = SettingsViewModel(core: core)
        await vm.load()
        XCTAssertEqual(vm.httpStatusText, "Not listening: port 47615 is in use")
    }

    func testCustomBudgetPreserved() async throws {
        let (vm, core) = await loaded(settingsJSON(budget: 700_000_000))
        XCTAssertEqual(vm.budget, 700_000_000)
        let custom = try XCTUnwrap(vm.budgetChoices.last)
        XCTAssertEqual(custom.0, 700_000_000)
        XCTAssertTrue(custom.1.hasPrefix("Custom ("), custom.1)
        XCTAssertEqual(vm.budgetChoices.count, SettingsViewModel.budgetOptions.count + 1)

        core.responses["settings.update"] = .success(settingsJSON(budget: 700_000_000, recordHistory: false))
        vm.recordHistory = false
        await vm.save()
        let patch = try params(core)
        XCTAssertNil(patch["storage_budget_bytes"])
        XCTAssertEqual(patch["record_history"] as? Bool, false)
    }

    func testAllowlistNormalizedLocally() async throws {
        let (vm, core) = await loaded(settingsJSON(allowlist: []))
        core.responses["settings.update"] = .success(
            settingsJSON(allowlist: ["docs.rs", "tokio.rs"]))
        vm.allowlistText = " Docs.RS \n\n tokio.rs "
        await vm.save()
        XCTAssertEqual(try params(core), ["crawl_allowlist": ["docs.rs", "tokio.rs"]])
        XCTAssertEqual(vm.allowlistText, "docs.rs\ntokio.rs")
    }

    // MARK: - local validation

    func testInvalidSearxngURLRejectedLocally() async {
        let (vm, core) = await loaded()
        vm.searxngURL = "ftp://x"
        await vm.save()
        XCTAssertEqual(vm.errorMessage, "Enter an http or https URL.")
        XCTAssertTrue(updates(core).isEmpty)

        vm.searxngURL = "https://"
        await vm.save()
        XCTAssertEqual(vm.errorMessage, "Enter an http or https URL.")
        XCTAssertTrue(updates(core).isEmpty)
    }

    func testTurningEveryProviderOffIsSaved() async throws {
        let (vm, core) = await loaded(settingsJSON(searxng: "https://searx.be"))
        core.responses["settings.update"] = .success(settingsJSON())
        vm.searxngURL = ""
        await vm.save()
        let providers = try XCTUnwrap(try params(core)["providers"] as? [[String: Any]])
        XCTAssertTrue(providers.isEmpty)
        XCTAssertNil(vm.errorMessage)
    }

    func testInvalidAllowlistRejected() async {
        let (vm, core) = await loaded()
        vm.allowlistText = "https://docs.rs"
        await vm.save()
        XCTAssertEqual(vm.errorMessage, "Enter bare domains like docs.rs.")
        XCTAssertTrue(updates(core).isEmpty)
    }

    // MARK: - server errors

    func testServerValidationErrorShown() async {
        let (vm, core) = await loaded()
        let message = "storage budget must be at least 50000000 bytes, got 1"
        core.responses["settings.update"] = .failure(.rpc(code: -32602, message: message))
        vm.budget = 1
        await vm.save()
        XCTAssertEqual(vm.errorMessage, message)
        XCTAssertEqual(updates(core).count, 1)
    }

    func testFailedSaveKeepsEditsAndKeys() async {
        let (vm, core) = await loaded(settingsJSON(budget: 500_000_000))
        let message = "storage budget must be at least 50000000 bytes, got 1"
        core.responses["settings.update"] = .failure(.rpc(code: -32602, message: message))
        vm.budget = 1
        vm.braveEnabled = true
        vm.tavilyEnabled = true
        vm.braveKey = "brave"
        vm.tavilyKey = "tavily"
        await vm.save()
        XCTAssertEqual(vm.budget, 1)
        XCTAssertEqual(vm.braveKey, "brave")
        XCTAssertEqual(vm.tavilyKey, "tavily")
        XCTAssertTrue(vm.braveEnabled)
        XCTAssertTrue(vm.tavilyEnabled)
        XCTAssertEqual(vm.errorMessage, message)
    }

    func testSaveBeforeLoadReportsError() async {
        let vm = SettingsViewModel(core: FakeCore())
        await vm.save()
        XCTAssertEqual(vm.errorMessage, "Load settings before saving.")
    }

    func testUnknownProviderDoesNotBlockDecodeOrAllowDestructiveProviderSave() async {
        let json = String(decoding: settingsJSON(), as: UTF8.self)
            .replacingOccurrences(of: #""providers":[]"#, with: #""providers":[{"type":"future"}]"#)
        let (vm, core) = await loaded(Data(json.utf8))
        XCTAssertNil(vm.errorMessage)
        vm.braveEnabled = true
        await vm.save()
        XCTAssertNotNil(vm.errorMessage)
        XCTAssertTrue(updates(core).isEmpty)
    }

    func testMarginaliaEnablePreservesAndDisable() async throws {
        let (vm, core) = await loaded(settingsJSON(brave: true, braveKeySet: true, marginalia: true, marginaliaKeySet: false))
        XCTAssertTrue(vm.marginaliaEnabled)
        XCTAssertFalse(vm.marginaliaKeySet)
        XCTAssertTrue(vm.providerConfigured)

        // Turning Brave off preserves Marginalia with nil api_key.
        core.responses["settings.update"] = .success(settingsJSON(marginalia: true, marginaliaKeySet: false))
        vm.braveEnabled = false
        await vm.save()
        var providers = try XCTUnwrap(try params(core)["providers"] as? [[String: Any]])
        XCTAssertEqual(providers.count, 1)
        XCTAssertEqual(providers.first?["type"] as? String, "marginalia")
        XCTAssertNil(providers.first?["api_key"])

        // Disabling Marginalia removes it.
        core.responses["settings.update"] = .success(settingsJSON())
        vm.marginaliaEnabled = false
        await vm.save()
        providers = try XCTUnwrap(try params(core)["providers"] as? [[String: Any]])
        XCTAssertTrue(providers.isEmpty)
        XCTAssertFalse(vm.marginaliaEnabled)
        XCTAssertFalse(vm.providerConfigured)
    }

    func testUnknownProviderRoundTripsType() throws {
        let provider = try CoreCoding.decoder().decode(ProviderDTO.self, from: Data(#"{"type":"future"}"#.utf8))
        XCTAssertEqual(provider, .unknown("future"))
        let data = try CoreCoding.encoder().encode(provider)
        XCTAssertEqual(try CoreCoding.decoder().decode(ProviderDTO.self, from: data), provider)
    }

    // MARK: - token

    func testRevealAndHideToken() async {
        let (vm, core) = await loaded()
        core.responses["http.token"] = .success(Data(#"{"token":"abc"}"#.utf8))
        await vm.revealToken()
        XCTAssertEqual(vm.token, "abc")
        XCTAssertEqual(core.calls.last?.method, "http.token")
        vm.hideToken()
        XCTAssertNil(vm.token)
    }

    func testRotateTokenRefusalShowsServerMessage() async {
        let (vm, core) = await loaded()
        let message = "FURROWLY_API_TOKEN is set; unset it to rotate the token"
        core.responses["http.rotate_token"] = .failure(.rpc(code: -32000, message: message))
        await vm.rotateToken()
        XCTAssertEqual(vm.errorMessage, message)
        XCTAssertNil(vm.token)
    }

    // MARK: - maintenance

    func testClearHistoryAndResetFeedbackCalls() async {
        let (vm, core) = await loaded()
        core.responses["history.clear"] = empty
        core.responses["feedback.reset"] = empty
        await vm.clearHistory()
        XCTAssertEqual(core.calls.last?.method, "history.clear")
        await vm.resetFeedback()
        XCTAssertEqual(core.calls.last?.method, "feedback.reset")
        XCTAssertNil(vm.errorMessage)
    }

    // MARK: - serialisation

    func testSaveWaitsForPreviousSave() async throws {
        let (vm, core) = await loaded()
        core.enqueue("settings.update", .success(settingsJSON(budget: 1_000_000_000)),
                     delay: .milliseconds(200))
        core.enqueue("settings.update",
                     .success(settingsJSON(budget: 1_000_000_000, recordHistory: false)))

        vm.budget = 1_000_000_000
        async let first: Void = vm.save()
        try? await Task.sleep(for: .milliseconds(30))
        vm.recordHistory = false
        async let second: Void = vm.save()
        await first
        await second

        XCTAssertEqual(updates(core).count, 2)
        XCTAssertEqual(try params(core), ["record_history": false])
    }
}
