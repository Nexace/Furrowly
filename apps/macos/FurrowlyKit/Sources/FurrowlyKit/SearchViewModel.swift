import Foundation
import Observation

/// State and actions behind the search screen.
///
/// Result titles, snippets and URLs are untrusted page content. This type passes them through
/// unchanged; views must render them as plain text and never interpret them.
///
/// Debounce is the view's job: call `updateSuggestions()` after the user pauses typing.
@MainActor
@Observable
public final class SearchViewModel {
    public var query = ""
    public var mode: SearchMode = .hybrid
    public var limit: UInt32 = 20
    public private(set) var results: [SearchResultDTO] = []
    public private(set) var notices: [String] = []
    public private(set) var isSearching = false
    public private(set) var errorMessage: String?
    public private(set) var suggestions: [String] = []
    /// The latest distinct queries from search history, for the start screen.
    public private(set) var recent: [String] = []

    @ObservationIgnored private let core: any CoreAPI
    /// The query that produced `results`; votes are filed against it, not the current text field.
    @ObservationIgnored private var resultsQuery = ""
    @ObservationIgnored private var searchToken = 0
    @ObservationIgnored private var searchTask: Task<Void, Never>?
    @ObservationIgnored private var suggestionToken = 0

    public init(core: any CoreAPI) {
        self.core = core
    }

    /// Runs a search for `query`. A newer call cancels and supersedes an older one still running.
    /// An empty or whitespace-only query clears previous results.
    public func submit() async {
        errorMessage = nil
        let text = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else {
            clear()
            return
        }
        searchToken += 1
        let token = searchToken
        searchTask?.cancel()
        isSearching = true
        let task = Task { await self.runSearch(SearchParams(query: text, mode: mode, limit: limit), token: token) }
        searchTask = task
        await task.value
    }

    /// Cancels any in-flight search and clears previous results and notices.
    public func clear() {
        searchToken += 1
        searchTask?.cancel()
        searchTask = nil
        isSearching = false
        results = []
        notices = []
        resultsQuery = ""
        errorMessage = nil
    }

    /// Applies a search route. A link (`.url`) only fills the query; the user submits it. An intent submits.
    public func apply(query text: String, from source: RouteSource) async {
        query = text
        if source == .intent { await submit() }
    }

    private func runSearch(_ params: SearchParams, token: Int) async {
        do {
            let response: SearchResponseDTO = try await core.call("search", params)
            guard token == searchToken else { return }
            results = response.results
            notices = response.notices
            resultsQuery = params.query
            errorMessage = nil
        } catch {
            // A superseded search must not touch the newer one's state.
            guard token == searchToken, !(error is CancellationError) else { return }
            errorMessage = Self.message(for: error)
        }
        isSearching = false
    }

    /// Sets or clears (`nil`) the vote on `result` at once, and puts the old vote back if the core refuses.
    public func vote(_ result: SearchResultDTO, _ vote: Vote?) async {
        guard let index = results.firstIndex(where: { $0.url == result.url }) else { return }
        let previous = results[index].vote
        let query = resultsQuery
        results[index].vote = vote
        do {
            let _: Empty = try await core.call("feedback.set", VoteParams(query: query, url: result.url, vote: vote))
        } catch {
            if resultsQuery == query, let now = results.firstIndex(where: { $0.url == result.url }),
               results[now].vote == vote {
                results[now].vote = previous
            }
            errorMessage = Self.message(for: error)
        }
    }

    /// Fills `suggestions` from search history starting with `query`. Failures clear them quietly.
    public func updateSuggestions() async {
        suggestionToken += 1
        let token = suggestionToken
        let prefix = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !prefix.isEmpty else {
            suggestions = []
            return
        }
        let found: [String]
        do {
            let entries: [HistoryEntryDTO] = try await core.call("history.list", HistoryParams(prefix: prefix, limit: 8))
            found = entries.map(\.query)
        } catch {
            found = []
        }
        if token == suggestionToken { suggestions = found }
    }

    /// Fills `recent` with the latest distinct queries. Failures leave it as it was.
    public func loadRecent() async {
        guard let entries: [HistoryEntryDTO] = try? await core.call("history.list", HistoryParams(prefix: "", limit: 12)) else { return }
        var seen = Set<String>()
        recent = entries.map(\.query).filter { seen.insert($0).inserted }.prefix(3).map { $0 }
    }

    private static func message(for error: Error) -> String {
        (error as? CoreError)?.userMessage ?? "Something went wrong."
    }
}

/// `feedback.set` params. Unlike `FeedbackParams`, a cleared vote is sent as `"vote":null`.
private struct VoteParams: Encodable, Sendable {
    var query: String
    var url: String
    var vote: Vote?

    private enum CodingKeys: String, CodingKey { case query, url, vote }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(query, forKey: .query)
        try container.encode(url, forKey: .url)
        try container.encode(vote, forKey: .vote) // `encode`, not `encodeIfPresent`: nil is `null`
    }
}
