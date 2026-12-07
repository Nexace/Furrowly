import Foundation
import FurrowlyKit
import SwiftUI

@main
struct FurrowlyApp: App {
    @Environment(\.openWindow) private var openWindow
    @State private var model: AppModel
    @State private var search: SearchViewModel
    @State private var settings: SettingsViewModel
    @State private var index: IndexViewModel
    @State private var dashboard: DashboardViewModel
    @State private var launcher: LauncherStatus

    init() {
        _launcher = State(initialValue: CoreLauncher.ensureRegistered())
        let model = AppModel(core: CoreClient(
            clientName: CoreClient.defaultClientName,
            starter: { await CoreLauncher.start() }
        ))
        _model = State(initialValue: model)
        _search = State(initialValue: SearchViewModel(core: model.core))
        _settings = State(initialValue: SettingsViewModel(core: model.core))
        _index = State(initialValue: IndexViewModel(core: model.core, capabilities: []))
        _dashboard = State(initialValue: DashboardViewModel(core: model.core, capabilities: []))
    }

    var body: some Scene {
        WindowGroup(id: "search") {
            VStack(spacing: 0) {
                LauncherNoticeView(launcher: launcher)
                SearchView(model: search)
            }
            .environment(model)
            .onOpenURL {
                model.pendingSource = .url
                model.pendingRoute = AppRouteParser.parse($0)
            }
        }
        .commands {
            CommandGroup(after: .newItem) {
                Button("Search") {
                    openWindow(id: "search")
                    NotificationCenter.default.post(name: .furrowlyFocusSearch, object: nil)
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
        WindowGroup(id: "reader", for: ReaderTarget.self) { $target in
            if let target {
                ReaderWindow(
                    url: target.url, core: model.core, offline: model.searchMode == .offline,
                    untrusted: target.untrusted
                )
                    .environment(model)
            } else {
                Text("No page open")
            }
        }
        Window("Index", id: "index") {
            IndexView(model: index)
                .environment(model)
        }
        Window("Dashboard", id: "dashboard") {
            DashboardView(model: dashboard)
                .environment(model)
        }
        Settings {
            SettingsView(model: settings)
        }
    }
}
