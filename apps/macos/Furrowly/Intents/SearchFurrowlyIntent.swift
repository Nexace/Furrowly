import AppIntents
import FurrowlyKit

/// Spotlight and Siri entry point: opens the app and hands the query to the search window as a route.
struct SearchFurrowlyIntent: AppIntent {
    static let title: LocalizedStringResource = "Search Furrowly"
    static let openAppWhenRun = true

    @Parameter(title: "Query")
    var query: String

    init() {}

    init(query: String) {
        self.query = query
    }

    func perform() async throws -> some IntentResult {
        let query = query
        await MainActor.run {
            AppModel.current?.pendingSource = .intent
            AppModel.current?.pendingRoute = .search(query)
        }
        return .result()
    }
}

struct FurrowlyShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: SearchFurrowlyIntent(),
            phrases: [
                "Search with \(.applicationName)",
                "Search \(.applicationName)",
            ],
            shortTitle: "Search Furrowly",
            systemImageName: "magnifyingglass"
        )
    }
}
