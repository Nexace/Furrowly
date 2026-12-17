import Foundation
import Observation

/// State and actions behind the index window.
///
/// Domain names, URLs and pin titles are core data (some ultimately from the open web). This type
/// passes them through unchanged; views must render them as plain text and never interpret them.
@MainActor
@Observable
public final class IndexViewModel {
    public private(set) var status: IndexStatusDTO?
    public private(set) var domains: [DomainDTO] = []
    public private(set) var pins: [PinDTO] = []
    public private(set) var hasMoreDomains = false
    public private(set) var message: String?
    public private(set) var isLoading = false
    public private(set) var hasLoaded = false
    public private(set) var capabilities: [String]

    public var showsPins: Bool { capabilities.contains("pins") }

    @ObservationIgnored private let core: any CoreAPI
    private static let pageSize: UInt32 = 100

    public init(core: any CoreAPI, capabilities: [String]) {
        self.core = core
        self.capabilities = capabilities
    }

    /// The app learns capabilities from the handshake, which can land after `init`.
    public func updateCapabilities(_ capabilities: [String]) {
        self.capabilities = capabilities
        if !showsPins { pins = [] }
    }

    public func load() async {
        message = nil
        isLoading = true
        defer { isLoading = false; hasLoaded = true }
        do {
            status = try await core.call("index.status", Empty())
            let page: [DomainDTO] = try await core.call(
                "index.domains", DomainsParams(limit: Self.pageSize, offset: 0))
            domains = page
            hasMoreDomains = page.count == Int(Self.pageSize)
        } catch {
            message = Self.message(for: error)
            return
        }
        await reloadPins()
    }

    public func loadMoreDomains() async {
        guard hasMoreDomains, !isLoading else { return }
        isLoading = true
        defer { isLoading = false; hasLoaded = true }
        do {
            let page: [DomainDTO] = try await core.call(
                "index.domains", DomainsParams(limit: Self.pageSize, offset: UInt32(domains.count)))
            domains += page
            hasMoreDomains = page.count == Int(Self.pageSize)
        } catch {
            message = Self.message(for: error)
        }
    }

    public func clearDomain(_ domain: String) async {
        do {
            let result: ClearResultDTO = try await core.call(
                "index.clear", ClearParams.domain(domain: domain))
            await load()
            if message == nil { message = "Removed \(Self.pages(result.removedDocuments)) from \(domain)." }
        } catch {
            message = Self.message(for: error)
        }
    }

    public func clearAll() async {
        do {
            let result: ClearResultDTO = try await core.call("index.clear", ClearParams.all)
            await load()
            if message == nil { message = "Removed \(Self.pages(result.removedDocuments))." }
        } catch {
            message = Self.message(for: error)
        }
    }

    public func refresh(url: String) async {
        let url = url.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !url.isEmpty else { return }
        isLoading = true
        defer { isLoading = false; hasLoaded = true }
        do {
            let outcome: IndexOutcomeDTO = try await core.call("index.add", UrlParams(url: url))
            switch outcome.outcome {
            case .indexed:
                message = "Indexed \(url)."
            case .skipped:
                message = outcome.reason.map { "Not indexed: \($0)" } ?? "Not indexed."
            case .disabled:
                message = "Indexing is off."
            case .unknown(let raw):
                message = "Indexing: \(raw)"
            }
        } catch {
            message = Self.message(for: error)
        }
    }

    public func pin(url: String) async {
        let url = url.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !url.isEmpty else { return }
        do {
            let _: Empty = try await core.call("pins.add", UrlParams(url: url))
            await reloadPins()
            message = "Pinned \(url)."
        } catch {
            message = Self.message(for: error)
        }
    }

    public func unpin(url: String) async {
        do {
            let _: Empty = try await core.call("pins.remove", UrlParams(url: url))
            await reloadPins()
            message = "Unpinned \(url)."
        } catch {
            message = Self.message(for: error)
        }
    }

    private func reloadPins() async {
        guard showsPins else {
            pins = []
            return
        }
        do {
            pins = try await core.call("pins.list", Empty())
        } catch {
            message = Self.message(for: error)
        }
    }

    private static func pages(_ count: UInt64) -> String {
        "\(count) page\(count == 1 ? "" : "s")"
    }

    private static func message(for error: Error) -> String {
        guard let coreError = error as? CoreError else { return "Something went wrong." }
        if case .rpc(_, let message) = coreError { return CoreError.clean(message) }
        return coreError.userMessage
    }
}
