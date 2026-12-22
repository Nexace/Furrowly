import AppKit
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
    @State private var toasts = ToastCenter()

    /// Screenshot window size from `FURROWLY_DEMO_SIZE`; nil outside demo mode, so the default size applies.
    private var demoSize: CGSize? { DemoMode.isOn ? DemoMode.demoSize : nil }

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
        #if DEBUG
        let core: any CoreAPI = demo ? DemoCore() : model.core
        #else
        let core: any CoreAPI = model.core
        #endif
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
        if demo && DemoMode.route == .quick { quickSearch.query = "sqlite bm25 ranking" }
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
                if DemoMode.isOn && route == .quick {
                    ZStack {
                        NebulaBackground()
                        QuickSearchView(model: quickSearch)
                    }
                    .frame(minWidth: 860, minHeight: 600)
                } else {
                    MainWindow(
                        route: $route, search: search, index: index, dashboard: dashboard, monitors: monitors,
                        datasets: datasets, settingsVM: settings
                    )
                }
            }
            // Overlaid, not stacked, so the notice never pushes the window content down.
            .overlay(alignment: .top) { LauncherNoticeView(launcher: launcher) }
            .environment(model)
            .environment(toasts)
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
        .defaultSize(width: demoSize?.width ?? 1080, height: demoSize?.height ?? 680)
        .commands {
            CommandGroup(after: .newItem) {
                Button("Search") {
                    focusMainWindow()
                    route = .search
                    NotificationCenter.default.post(name: .furrowlyFocusSearch, object: nil)
                }
                .keyboardShortcut("l", modifiers: .command)
                Button("Quick Search") { openWindow(id: "quick") }
                    .keyboardShortcut("k", modifiers: .command)
                Button("Index") {
                    focusMainWindow()
                    route = .index
                }
                .keyboardShortcut("i", modifiers: [.command, .shift])
                Button("Dashboard") {
                    focusMainWindow()
                    route = .dashboard
                }
                .keyboardShortcut("d", modifiers: [.command, .shift])
            }
        }
        WindowGroup(id: "reader", for: ReaderTarget.self) { $target in
            if let target {
                #if DEBUG
                ReaderWindow(
                    url: target.url, core: DemoMode.isOn ? DemoCore() : model.core,
                    offline: model.searchMode == .offline,
                    untrusted: target.untrusted,
                    fromQuickSearch: target.fromQuickSearch ?? false
                )
                #else
                ReaderWindow(
                    url: target.url, core: model.core,
                    offline: model.searchMode == .offline,
                    untrusted: target.untrusted,
                    fromQuickSearch: target.fromQuickSearch ?? false
                )
                #endif
                    .environment(model)
                    .environment(\.nebulaDensity, .dense)
            } else {
                Text("No page open")
            }
        }
        Window("Quick search", id: "quick") {
            QuickSearchView(model: quickSearch)
                .environment(model)
        }
            .windowResizability(.contentSize)
        Settings {
            SettingsScreen(model: settings)
                .frame(minWidth: 640, minHeight: 480)
        }
    }

    @MainActor
    private func focusMainWindow() {
        if let window = NSApp.windows.first(where: { $0.identifier?.rawValue == MainWindow.windowIdentifier }) {
            window.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
        } else {
            openWindow(id: "search")
        }
    }
}
