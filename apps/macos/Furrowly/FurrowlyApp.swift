import Foundation
import FurrowlyKit
import SwiftUI

@main
struct FurrowlyApp: App {
    @Environment(\.openWindow) private var openWindow
    @State private var model: AppModel
    @State private var search: SearchViewModel
    @State private var quickSearch: SearchViewModel
    @State private var settings: SettingsViewModel
    @State private var index: IndexViewModel
    @State private var dashboard: DashboardViewModel
    @State private var monitors: MonitorsViewModel
    @State private var datasets: DatasetsViewModel
    @State private var launcher: LauncherStatus
    @State private var route: Route

    init() {
        Nebula.registerFonts()
        let demo = DemoMode.isOn
        _launcher = State(initialValue: demo ? .enabled : CoreLauncher.ensureRegistered())
        let model = AppModel(
            core: CoreClient(
                clientName: CoreClient.defaultClientName,
                starter: { await CoreLauncher.start() }
            ),
            demo: demo
        )
        let core: any CoreAPI = demo ? DemoCore() : model.core
        _model = State(initialValue: model)
        let search = SearchViewModel(core: core)
        if demo {
            if let mode = DemoMode.mode { search.mode = mode }
            if let query = DemoMode.query { search.query = query }
        }
        _search = State(initialValue: search)
        let quickSearch = SearchViewModel(core: core)
        quickSearch.mode = .local
        quickSearch.limit = 5
        _quickSearch = State(initialValue: quickSearch)
        _settings = State(initialValue: SettingsViewModel(core: core))
        _index = State(initialValue: IndexViewModel(core: core, capabilities: demo ? ["crawl_queue"] : []))
        _dashboard = State(initialValue: DashboardViewModel(core: core, capabilities: demo ? ["crawl_queue"] : []))
        _monitors = State(initialValue: MonitorsViewModel(core: core, capabilities: demo ? ["tools"] : []))
        _datasets = State(initialValue: DatasetsViewModel(core: core, capabilities: demo ? ["tools"] : []))
        _route = State(initialValue: demo ? DemoMode.route : .search)
    }

    var body: some Scene {
        WindowGroup(id: "search") {
            VStack(spacing: 0) {
                LauncherNoticeView(launcher: launcher)
                MainWindow(
                    route: $route, search: search, index: index, dashboard: dashboard, monitors: monitors,
                    datasets: datasets, settingsVM: settings
                )
            }
            .environment(model)
            .onOpenURL {
                model.pendingSource = .url
                model.pendingRoute = AppRouteParser.parse($0)
            }
            .task {
                guard DemoMode.isOn else { return }
                DemoMode.applyAppearance()
                if DemoMode.query != nil, DemoMode.submits, DemoMode.route == .search {
                    try? await Task.sleep(for: .milliseconds(600))
                    await search.submit()
                }
            }
        }
        .defaultSize(width: 1080, height: 790)
        .commands {
            CommandGroup(after: .newItem) {
                Button("Search") {
                    openWindow(id: "search")
                    route = .search
                    NotificationCenter.default.post(name: .furrowlyFocusSearch, object: nil)
                }
                .keyboardShortcut("l", modifiers: .command)
                Button("Quick Search") { openWindow(id: "quick") }
                    .keyboardShortcut(.space, modifiers: [.option, .command])
                Button("Index") {
                    openWindow(id: "search")
                    route = .index
                }
                .keyboardShortcut("i", modifiers: [.command, .shift])
                Button("Dashboard") {
                    openWindow(id: "search")
                    route = .dashboard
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
        Window("Quick search", id: "quick") { QuickSearchView(model: quickSearch) }
            .windowResizability(.contentSize)
        Settings { SettingsScreen(model: settings) }
    }
}
