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
