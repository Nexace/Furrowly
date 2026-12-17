import Foundation
import FurrowlyKit
import Observation

@MainActor
@Observable
final class AppModel {
    /// The running app's model, for App Intents that have no view hierarchy to read it from.
    static weak var current: AppModel?

    let core: CoreClient
    var connection: ConnectionState = .connecting
    var pendingRoute: AppRoute?
    /// Set before `pendingRoute`; `.url` for `furrowly://` links, `.intent` for Spotlight and Siri.
    var pendingSource: RouteSource = .url
    /// The search screen's mode, so a new reader window knows whether it may fetch.
    var searchMode: SearchMode = .hybrid

    /// What the connected core says it can serve; empty until the handshake lands.
    var capabilities: [String] {
        if case .connected(let capabilities) = connection { return capabilities }
        return []
    }

    init(core: CoreClient, demo: Bool = false) {
        self.core = core
        Self.current = self
        #if DEBUG
        if demo {
            connection = .connected(capabilities: ["crawl_queue", "tools"])
            return
        }
        #endif
        Task { [weak self] in
            guard let self else { return }
            for await state in self.core.state {
                self.connection = state
            }
        }
    }

    /// The banner's Retry: asks the launcher to start the core again.
    func retry() {
        Task { await CoreLauncher.start() }
    }
}
