import Foundation
import Observation

/// State and actions behind the settings screen.
///
/// API keys are write-only: a save sends a non-empty typed key once, then the field is cleared.
/// Nothing here logs, prints or stores a key or token beyond the view's lifetime.
@MainActor
@Observable
public final class SettingsViewModel {
    public var searxngURL = ""
    public var braveKey = ""
    public var tavilyKey = ""
    public var marginaliaKey = ""
    public var braveEnabled = false
    public var tavilyEnabled = false
    public var marginaliaEnabled = false
    public var budget: UInt64 = 0
    public var allowlistText = ""
    public var recordHistory = true
    public var browsingIntegration = false
    public var httpEnabled = false

    public private(set) var braveKeySet = false
    public private(set) var tavilyKeySet = false
    public private(set) var marginaliaKeySet = false
    public private(set) var httpPort: UInt16 = 0
    public private(set) var token: String?
    public private(set) var errorMessage: String?
    public private(set) var httpStatus: HttpStatusDTO?
    public private(set) var team: TeamDTO?
    public private(set) var models: [ModelDTO] = []
    public private(set) var isInstallingModel = false
    public private(set) var providerTestMessage: String?
    public private(set) var isTestingProvider = false

    public var embedModel: ModelDTO? { models.first { $0.kind == .embed } }
    public var providerConfigured: Bool {
        braveKeySet || tavilyKeySet || marginaliaEnabled || marginaliaKeySet
            || !braveKey.isEmpty || !tavilyKey.isEmpty || !marginaliaKey.isEmpty
            || !trimmedSearxngURL.isEmpty
    }

    public static let budgetOptions: [(UInt64, String)] = [
        (500_000_000, "500 MB"),
        (1_000_000_000, "1 GB"),
        (5_000_000_000, "5 GB"),
        (10_000_000_000, "10 GB"),
    ]

    /// The presets, plus the current non-preset budget as a custom choice.
    public var budgetChoices: [(UInt64, String)] {
        guard !Self.budgetOptions.contains(where: { $0.0 == budget }) else {
            return Self.budgetOptions
        }
        return Self.budgetOptions + [(budget, "Custom (\(Self.format(budget)))")]
    }

    public var httpStatusText: String {
        guard let status = httpStatus else { return "" }
        if let error = status.error { return "Not listening: \(error)" }
        return status.listening ? "Listening on 127.0.0.1:\(status.port)" : ""
    }

    public var searchEngineTemplate: String {
        "http://127.0.0.1:\(httpPort)/search?q=%s"
    }

    @ObservationIgnored private let core: any CoreAPI
    /// The last state the server confirmed; patches are diffs against it.
    @ObservationIgnored private var baseline: SettingsDTO?
    /// Save calls chain on it so a later save computes its patch after the earlier response.
    @ObservationIgnored private var saveTask: Task<Void, Never>?

    public init(core: any CoreAPI) {
        self.core = core
    }

    // MARK: - load

    public func load() async {
        do {
            let settings: SettingsDTO = try await core.call("settings.get", Empty())
            apply(settings, preserving: nil)
            errorMessage = nil
        } catch {
            errorMessage = Self.message(for: error)
        }
        await refreshResources()
    }

    public func loadModels() async {
        do {
            models = try await core.call("models.status", Empty())
        } catch {
            errorMessage = Self.message(for: error)
        }
    }

    public func installModel(_ name: String) async {
        guard !isInstallingModel else { return }
        isInstallingModel = true
        defer { isInstallingModel = false }
        do {
            let _: Empty = try await core.call("models.install", ModelNameParams(name: name))
            // models.install returns before the download finishes: poll status until it settles.
            for _ in 0..<600 {
                await loadModels()
                guard let model = models.first(where: { $0.name == name }) else { return }
                if model.installed || model.installError != nil || model.installing == nil { return }
                if Task.isCancelled { return }
                try? await Task.sleep(for: .milliseconds(500))
            }
        } catch {
            errorMessage = Self.message(for: error)
        }
    }

    public func testBraveProvider() async {
        guard !isTestingProvider else { return }
        isTestingProvider = true
        providerTestMessage = nil
        defer { isTestingProvider = false }
        do {
            let params = ProviderTestParams(provider: .brave(apiKey: braveKey.isEmpty ? nil : braveKey))
            let result: ProviderTestResultDTO = try await core.call("providers.test", params)
            providerTestMessage = result.message
        } catch {
            providerTestMessage = Self.message(for: error)
        }
    }

    // MARK: - save

    public func save() async {
        let previous = saveTask
        let task = Task {
            await previous?.value
            await self.performSave()
        }
        saveTask = task
        await task.value
    }

    private func performSave() async {
        if let message = validationMessage() {
            errorMessage = message
            return
        }
        guard let baseline else { errorMessage = "Load settings before saving."; return }
        let patch = patch(against: baseline)
        if patch.providers != nil && baseline.providers.contains(where: { if case .unknown = $0 { true } else { false } }) {
            errorMessage = "Cannot change providers until this app supports all configured providers."
            return
        }
        guard patch != SettingsPatch() else { return }
        let snapshot = editableState()
        do {
            let updated: SettingsDTO = try await core.call("settings.update", patch)
            apply(updated, preserving: snapshot)
            errorMessage = nil
        } catch {
            await refreshSettings()
            await refreshResources()
            errorMessage = Self.message(for: error)
        }
    }

    private func validationMessage() -> String? {
        let url = trimmedSearxngURL
        if !url.isEmpty && !Self.isWebURL(url) { return "Enter an http or https URL." }
        if normalizedAllowlist().contains(where: { !Self.isDomain($0) }) {
            return "Enter bare domains like docs.rs."
        }
        return nil
    }

    private func patch(against baseline: SettingsDTO) -> SettingsPatch {
        var patch = SettingsPatch()
        patch.providers = providersPatch(against: baseline)
        if budget != baseline.storageBudgetBytes { patch.storageBudgetBytes = budget }
        let allowlist = normalizedAllowlist()
        if allowlist != baseline.crawlAllowlist { patch.crawlAllowlist = allowlist }
        if recordHistory != baseline.recordHistory { patch.recordHistory = recordHistory }
        if browsingIntegration != baseline.browsingIntegration { patch.browsingIntegration = browsingIntegration }
        if httpEnabled != baseline.httpEnabled { patch.httpEnabled = httpEnabled }
        return patch
    }

    /// The whole provider list, or nil when nothing about providers changed.
    private func providersPatch(against baseline: SettingsDTO) -> [ProviderPatch]? {
        let base = Self.providerState(baseline.providers)
        let url = trimmedSearxngURL
        let changed = url != base.searxng
            || braveEnabled != base.brave
            || tavilyEnabled != base.tavily
            || marginaliaEnabled != base.marginalia
            || !braveKey.isEmpty
            || !tavilyKey.isEmpty
            || !marginaliaKey.isEmpty
        guard changed else { return nil }
        var list: [ProviderPatch] = []
        if !url.isEmpty { list.append(.searxng(baseUrl: url)) }
        if braveEnabled { list.append(.brave(apiKey: braveKey.isEmpty ? nil : braveKey)) }
        if tavilyEnabled { list.append(.tavily(apiKey: tavilyKey.isEmpty ? nil : tavilyKey)) }
        if marginaliaEnabled {
            list.append(.marginalia(apiKey: marginaliaKey.isEmpty ? nil : marginaliaKey))
        }
        return list
    }

    // MARK: - maintenance

    public func clearHistory() async {
        await perform("history.clear")
    }

    public func resetFeedback() async {
        await perform("feedback.reset")
    }

    private func perform(_ method: String) async {
        do {
            let _: Empty = try await core.call(method, Empty())
        } catch {
            errorMessage = Self.message(for: error)
        }
    }

    // MARK: - token

    public func revealToken() async {
        do {
            let dto: TokenDTO = try await core.call("http.token", Empty())
            token = dto.token
        } catch {
            errorMessage = Self.message(for: error)
        }
    }

    public func rotateToken() async {
        do {
            let dto: TokenDTO = try await core.call("http.rotate_token", Empty())
            token = dto.token
            errorMessage = nil
        } catch {
            errorMessage = Self.message(for: error)
        }
    }

    public func hideToken() {
        token = nil
    }

    // MARK: - state mapping

    /// Applies a server response. Fields the user edited after `snapshot` was taken are kept,
    /// so an earlier save's response cannot undo a queued edit.
    private func apply(_ settings: SettingsDTO, preserving snapshot: Editable?) {
        let user = editableState()
        let providers = Self.providerState(settings.providers)
        searxngURL = providers.searxng
        braveEnabled = providers.brave
        braveKeySet = providers.braveKey
        tavilyEnabled = providers.tavily
        tavilyKeySet = providers.tavilyKey
        marginaliaEnabled = providers.marginalia
        marginaliaKeySet = providers.marginaliaKey
        budget = settings.storageBudgetBytes
        allowlistText = settings.crawlAllowlist.joined(separator: "\n")
        recordHistory = settings.recordHistory
        browsingIntegration = settings.browsingIntegration
        httpEnabled = settings.httpEnabled
        httpPort = settings.httpPort
        team = settings.team
        braveKey = ""
        tavilyKey = ""
        marginaliaKey = ""
        baseline = settings
        if let snapshot { restore(user, over: snapshot) }
    }

    private func restore(_ user: Editable, over snapshot: Editable) {
        if user.searxngURL != snapshot.searxngURL { searxngURL = user.searxngURL }
        if user.braveKey != snapshot.braveKey { braveKey = user.braveKey }
        if user.tavilyKey != snapshot.tavilyKey { tavilyKey = user.tavilyKey }
        if user.marginaliaKey != snapshot.marginaliaKey { marginaliaKey = user.marginaliaKey }
        if user.braveEnabled != snapshot.braveEnabled { braveEnabled = user.braveEnabled }
        if user.tavilyEnabled != snapshot.tavilyEnabled { tavilyEnabled = user.tavilyEnabled }
        if user.marginaliaEnabled != snapshot.marginaliaEnabled { marginaliaEnabled = user.marginaliaEnabled }
        if user.budget != snapshot.budget { budget = user.budget }
        if user.allowlistText != snapshot.allowlistText { allowlistText = user.allowlistText }
        if user.recordHistory != snapshot.recordHistory { recordHistory = user.recordHistory }
        if user.browsingIntegration != snapshot.browsingIntegration {
            browsingIntegration = user.browsingIntegration
        }
        if user.httpEnabled != snapshot.httpEnabled { httpEnabled = user.httpEnabled }
    }

    private func refreshSettings() async {
        if let settings: SettingsDTO = try? await core.call("settings.get", Empty()) {
            let user = editableState()
            apply(settings, preserving: nil)
            searxngURL = user.searxngURL
            braveKey = user.braveKey
            tavilyKey = user.tavilyKey
            marginaliaKey = user.marginaliaKey
            braveEnabled = user.braveEnabled
            tavilyEnabled = user.tavilyEnabled
            marginaliaEnabled = user.marginaliaEnabled
            budget = user.budget
            allowlistText = user.allowlistText
            recordHistory = user.recordHistory
            browsingIntegration = user.browsingIntegration
            httpEnabled = user.httpEnabled
        }
    }

    private func refreshResources() async {
        if let resources: ResourcesDTO = try? await core.call("resources.get", Empty()) {
            httpStatus = resources.http
        }
    }

    private struct Editable: Equatable {
        var searxngURL: String
        var braveKey: String
        var tavilyKey: String
        var marginaliaKey: String
        var braveEnabled: Bool
        var tavilyEnabled: Bool
        var marginaliaEnabled: Bool
        var budget: UInt64
        var allowlistText: String
        var recordHistory: Bool
        var browsingIntegration: Bool
        var httpEnabled: Bool
    }

    private func editableState() -> Editable {
        Editable(
            searxngURL: searxngURL,
            braveKey: braveKey,
            tavilyKey: tavilyKey,
            marginaliaKey: marginaliaKey,
            braveEnabled: braveEnabled,
            tavilyEnabled: tavilyEnabled,
            marginaliaEnabled: marginaliaEnabled,
            budget: budget,
            allowlistText: allowlistText,
            recordHistory: recordHistory,
            browsingIntegration: browsingIntegration,
            httpEnabled: httpEnabled
        )
    }

    // MARK: - helpers

    private var trimmedSearxngURL: String {
        searxngURL.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private func normalizedAllowlist() -> [String] {
        allowlistText.split(whereSeparator: { $0.isNewline })
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() }
            .filter { !$0.isEmpty }
    }

    private static func providerState(
        _ providers: [ProviderDTO]
    ) -> (searxng: String, brave: Bool, braveKey: Bool, tavily: Bool, tavilyKey: Bool, marginalia: Bool, marginaliaKey: Bool) {
        var state = (searxng: "", brave: false, braveKey: false, tavily: false, tavilyKey: false, marginalia: false, marginaliaKey: false)
        for provider in providers {
            switch provider {
            case .searxng(let url):
                state.searxng = url
            case .brave(let keySet):
                state.brave = true
                state.braveKey = keySet
            case .tavily(let keySet):
                state.tavily = true
                state.tavilyKey = keySet
            case .marginalia(let keySet):
                state.marginalia = true
                state.marginaliaKey = keySet
            case .unknown:
                break
            }
        }
        return state
    }

    private static func isWebURL(_ text: String) -> Bool {
        guard let url = URL(string: text),
              let scheme = url.scheme?.lowercased(),
              scheme == "http" || scheme == "https"
        else { return false }
        return url.host?.isEmpty == false
    }

    private static func isDomain(_ text: String) -> Bool {
        !text.isEmpty && text.allSatisfy {
            $0.isASCII && ($0.isLetter || $0.isNumber || ".-_".contains($0))
        }
    }

    private static func format(_ bytes: UInt64) -> String {
        if bytes % 1_000_000_000 == 0 { return "\(bytes / 1_000_000_000) GB" }
        return "\(bytes / 1_000_000) MB"
    }

    private static func message(for error: Error) -> String {
        guard let coreError = error as? CoreError else { return "Something went wrong." }
        if case .rpc(_, let message) = coreError { return CoreError.clean(message) }
        return coreError.userMessage
    }
}
