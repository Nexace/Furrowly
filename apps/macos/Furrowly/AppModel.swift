import Foundation
import FurrowlyKit
import Observation

enum AppRoute: Equatable {
    case search(String)
    case read(URL)
}

@MainActor
@Observable
final class AppModel {
    let core: CoreClient
    var connection: ConnectionState = .connecting
    var pendingRoute: AppRoute?
    /// The search screen's mode, so a new reader window knows whether it may fetch.
    var searchMode: SearchMode = .hybrid

    /// What the connected core says it can serve; empty until the handshake lands.
    var capabilities: [String] {
        if case .connected(let capabilities) = connection { return capabilities }
        return []
    }

    init(core: CoreClient) {
        self.core = core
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
