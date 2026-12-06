import FurrowlyKit
import SwiftUI

@main
struct FurrowlyApp: App {
    @Environment(\.openWindow) private var openWindow
    @State private var model: AppModel
    @State private var launcher: LauncherStatus

    init() {
        _launcher = State(initialValue: CoreLauncher.ensureRegistered())
        _model = State(initialValue: AppModel(core: CoreClient(
            clientName: CoreClient.defaultClientName,
            starter: { await CoreLauncher.start() }
        )))
    }

    var body: some Scene {
        WindowGroup(id: "search") {
            SearchPlaceholderView(launcher: launcher)
                .environment(model)
        }
        .commands {
            CommandGroup(after: .newItem) {
                Button("Search") {
                    openWindow(id: "search")
                }
                .keyboardShortcut("l", modifiers: .command)
                Button("Index") {
                    openWindow(id: "index")
                }
                .keyboardShortcut("i", modifiers: [.command, .shift])
                Button("Dashboard") {
                    openWindow(id: "dashboard")
                }
                .keyboardShortcut("d", modifiers: [.command, .shift])
            }
        }
        WindowGroup(id: "reader", for: URL.self) { $url in
            ReaderPlaceholderView(url: url)
                .environment(model)
        }
        Window("Index", id: "index") {
            IndexPlaceholderView()
                .environment(model)
        }
        Window("Dashboard", id: "dashboard") {
            DashboardPlaceholderView()
                .environment(model)
        }
        Settings {
            SettingsPlaceholderView()
        }
    }
}
