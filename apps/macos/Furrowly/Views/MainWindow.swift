import AppKit
import FurrowlyKit
import SwiftUI

/// The places the sidebar goes. Settings still waits for its screen.
enum Route: String, CaseIterable, Identifiable {
    case search, index, dashboard, monitors, datasets, settings, setup, reader, quick

    var id: String { rawValue }

    var title: String {
        switch self {
        case .search: return "Search"
        case .index: return "Index"
        case .dashboard: return "Dashboard"
        case .monitors: return "Monitors"
        case .datasets: return "Datasets"
        case .settings: return "Settings"
        case .setup: return "Set up"
        case .reader: return "Reader"
        case .quick: return "Quick search"
        }
    }

    var symbol: String {
        switch self {
        case .search: return "magnifyingglass"
        case .index: return "archivebox"
        case .dashboard: return "chart.bar"
        case .monitors: return "waveform.path.ecg"
        case .datasets: return "tablecells"
        case .settings: return "slider.horizontal.3"
        case .setup: return "magnifyingglass"
        case .reader: return "doc.text"
        case .quick: return "magnifyingglass"
        }
    }
}

/// The app window: the Nebula backdrop, the glass sidebar and the current screen.
struct MainWindow: View {
    @Binding var route: Route
    let search: SearchViewModel
    let index: IndexViewModel
    let dashboard: DashboardViewModel
    let monitors: MonitorsViewModel
    let datasets: DatasetsViewModel
    let settingsVM: SettingsViewModel

    @Environment(AppModel.self) private var appModel: AppModel?
    @Environment(ToastCenter.self) private var toasts: ToastCenter?
    @Environment(\.openWindow) private var openWindow
    @Namespace private var navSpace
    @State private var hoveredRoute: Route?
    #if DEBUG
    @State private var demoReader = ReaderViewModel(
        core: DemoCore(), url: URL(string: "https://sqlite.org/fts5.html#the_bm25_function")!, offline: false
    )
    #endif
    @State private var showSetup = DemoMode.isOn
        ? DemoMode.route == .setup
        : !UserDefaults.standard.bool(forKey: "furrowly.setupDone")

    var body: some View {
        ZStack(alignment: .top) {
            NebulaBackground()
            VStack(spacing: 0) {
                if showsBanner, let appModel {
                    ConnectionBanner(state: appModel.connection) { appModel.retry() }
                        .padding(.horizontal, 12)
                        .padding(.top, 52)
                        .transition(.opacity.combined(with: .offset(y: -6)))
                }
                HStack(alignment: .top, spacing: 0) {
                    if !inSetup { sidebar }
                    screen
                        .id(route)
                        .transition(.opacity.combined(with: .offset(y: 10)))
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
                .nebulaMotion(route, Nebula.Motion.slow)
                .padding(.leading, 12)
                .padding(.trailing, inSetup ? 12 : 0)
                .padding(.vertical, 12)
            }
            .nebulaMotion(showsBanner, Nebula.Motion.standard)
        }
        .environment(\.nebulaDensity, density)
        .overlay(alignment: .bottom) {
            if let message = toasts?.message {
                NebulaToast(text: message)
                    .padding(.bottom, 20)
                    .transition(.opacity.combined(with: .offset(y: 8)))
            }
        }
        .nebulaMotion(toasts?.message, Nebula.Motion.standard)
        .frame(minWidth: 860, minHeight: 600)
        .navigationTitle(route.title)
        .toolbar { toolbarItems }
        .toolbarBackground(.hidden, for: .windowToolbar)
        .background(WindowStyler())
    }

    /// The search start and the set-up flow are the hero; once a search runs, its results and every
    /// other screen take the quieter backdrop.
    private var density: Nebula.Density {
        if inSetup { return .hero }
        guard route == .search else { return .dense }
        return search.isSearching || !search.results.isEmpty ? .dense : .hero
    }

    /// The core is down or its version does not match: the banner sits above every screen.
    private var showsBanner: Bool {
        guard let state = appModel?.connection else { return false }
        switch state {
        case .unavailable, .incompatible: return true
        case .connecting, .connected: return false
        }
    }

    /// The design's window toolbar: a tinted chrome strip with a hairline under it.
    private var toolbarStrip: some View {
        Rectangle()
            .fill(Nebula.chrome.opacity(0.55))
            .frame(height: 52)
            .overlay(alignment: .bottom) {
                Rectangle().fill(Nebula.line.opacity(0.9)).frame(height: 1)
            }
            .ignoresSafeArea(edges: .top)
            .accessibilityHidden(true)
    }

    /// Setup takes the whole window: no sidebar, and `.setup` never shows the search screen.
    private var inSetup: Bool { showSetup || route == .setup }

    @ViewBuilder private var screen: some View {
        if inSetup {
            SetupFlowView(settings: settingsVM, onFinish: {
                showSetup = false
                if route == .setup { route = .search }
            })
            .task { await settingsVM.load() }
        } else {
            switch route {
            case .search: SearchView(model: search)
            case .index: IndexView(model: index)
            case .dashboard: DashboardView(model: dashboard)
            case .monitors: MonitorsView(model: monitors)
            case .datasets: DatasetsView(model: datasets)
            case .settings: SettingsScreen(model: settingsVM, onRunSetup: { showSetup = true })
            case .setup: EmptyView()
            case .reader:
                #if DEBUG
                if DemoMode.isOn {
                    ReaderView(model: demoReader, onBack: { route = .search })
                }
                #else
                EmptyView()
                #endif
            case .quick: EmptyView()
            }
        }
    }

    @ToolbarContentBuilder private var toolbarItems: some ToolbarContent {
        if #available(macOS 26.0, *) {
            ToolbarItem(placement: .principal) { titleLabel }
                .sharedBackgroundVisibility(.hidden)
            ToolbarItem(placement: .primaryAction) { shortcutChip }
                .sharedBackgroundVisibility(.hidden)
        } else {
            ToolbarItem(placement: .principal) { titleLabel }
            ToolbarItem(placement: .primaryAction) { shortcutChip }
        }
    }

    private var titleLabel: some View {
        Text(verbatim: route.title)
            .font(.system(size: 13, weight: .semibold))
            .foregroundStyle(Nebula.text)
            .contentTransition(.opacity)
            .nebulaMotion(route, Nebula.Motion.standard)
    }

    private var shortcutChip: some View {
        Button {
            openWindow(id: "quick")
        } label: {
            Text("\u{2318} K")
                .font(Nebula.mono(11))
                .foregroundStyle(Nebula.mutedStrong)
                .padding(.horizontal, 9)
                .padding(.vertical, 5)
                .background(Nebula.surface, in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous).strokeBorder(Nebula.line))
        }
        .buttonStyle(.plain)
        .nebulaFocusRing()
        .keyboardShortcut("k", modifiers: .command)
        .help("Quick search")
    }

    // MARK: sidebar

    private var sidebar: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 10) {
                Image("FurrowlyMark")
                    .interpolation(.high)
                    .resizable()
                    .frame(width: 31, height: 31)
                    .clipShape(RoundedRectangle(cornerRadius: 9, style: .continuous))
                    .accessibilityHidden(true)
                Text("Furrowly")
                    .font(Nebula.display(19))
                    .foregroundStyle(Nebula.text)
            }
            .padding(.bottom, 17)
            VStack(alignment: .leading, spacing: 3) {
                Text("YOUR WORKSPACE")
                    .font(Nebula.mono(10))
                    .tracking(1)
                    .foregroundStyle(Nebula.mutedStrong)
                ForEach(Route.allCases.filter { $0 != .setup && $0 != .reader && $0 != .quick }) { item in
                    navRow(item)
                }
            }
            Spacer(minLength: 12)
            quickSearchRow
            status
        }
        .padding(16)
        .frame(width: 192)
        .frame(maxHeight: .infinity)
        .nebulaGlass(radius: Nebula.radius20, fill: 0.55)
    }

    private func navRow(_ item: Route) -> some View {
        let selected = route == item
        return Button {
            route = item
        } label: {
            HStack(spacing: 10) {
                Image(systemName: item.symbol)
                    .font(.system(size: 14, weight: selected ? .semibold : .regular))
                    .foregroundStyle(selected ? Nebula.accent : Nebula.mutedStrong)
                    .frame(width: 18)
                    .accessibilityHidden(true)
                Text(verbatim: item.title)
                    .font(Nebula.body(14, selected ? .semibold : .medium))
                Spacer(minLength: 0)
            }
            .foregroundStyle(Nebula.text)
            .padding(10)
            .frame(height: 44)
            .background {
                if selected {
                    // Orange-tinted pill; the label stays in Nebula.text so it keeps 4.5:1 on the tint.
                    RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
                        .fill(Nebula.accent.opacity(0.16))
                        .matchedGeometryEffect(id: "nav", in: navSpace)
                } else if hoveredRoute == item {
                    RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
                        .fill(Nebula.tint.opacity(0.45))
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .nebulaFocusRing()
        .onHover { hoveredRoute = $0 ? item : (hoveredRoute == item ? nil : hoveredRoute) }
        .nebulaMotion(hoveredRoute, Nebula.Motion.fast)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }

    /// Opens the Quick search window; the same window ⌥⌘Space opens from the Furrowly menu.
    private var quickSearchRow: some View {
        Button {
            openWindow(id: "quick")
        } label: {
            // The label never truncates: the hint drops out when the row is too narrow for both.
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 10) {
                    Image(systemName: "bolt")
                        .font(.system(size: 14, weight: .regular))
                        .frame(width: 18)
                        .accessibilityHidden(true)
                    Text("Quick search")
                        .font(Nebula.body(14, .medium))
                        .lineLimit(1)
                        .fixedSize(horizontal: true, vertical: false)
                    Spacer(minLength: 0)
                    Text(verbatim: "\u{2325}\u{2318}Space")
                        .font(Nebula.mono(10))
                        .foregroundStyle(Nebula.mutedStrong)
                }
                HStack(spacing: 10) {
                    Image(systemName: "bolt")
                        .font(.system(size: 14, weight: .regular))
                        .frame(width: 18)
                        .accessibilityHidden(true)
                    Text("Quick search")
                        .font(Nebula.body(14, .medium))
                        .lineLimit(1)
                        .fixedSize(horizontal: true, vertical: false)
                    Spacer(minLength: 0)
                }
            }
            .foregroundStyle(Nebula.text)
            .padding(10)
            .frame(height: 44)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .nebulaFocusRing()
        .help("Quick search  ⌥⌘Space")
    }

    private var status: some View {
        let ready = appModel.map { state in
            if case .connected = state.connection { return true }
            return false
        } ?? false
        return HStack(spacing: 8) {
            Image(systemName: ready ? "checkmark.shield" : "exclamationmark.shield")
                .font(.system(size: 15))
                .foregroundStyle(ready ? Nebula.green : Nebula.dangerText)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text("On this device")
                    .font(Nebula.body(12, .semibold))
                    .foregroundStyle(Nebula.text)
                Text(ready ? "Local index ready" : "Core not connected")
                    .font(Nebula.body(10, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
            }
            Spacer(minLength: 0)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius12, fill: 0.63)
        .accessibilityElement(children: .combine)
    }
}

/// A holding screen for a section whose redesign has not landed.
private struct ComingSoon: View {
    let title: String

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            NebulaEyebrow(text: "NOT BUILT YET")
            Text(verbatim: title)
                .font(Nebula.display(37))
                .tracking(-1.15)
                .foregroundStyle(Nebula.text)
            Text("This section is on the way.")
                .font(Nebula.body(14, .regular))
                .foregroundStyle(Nebula.muted)
        }
        .padding(32)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}

/// Lets the backdrop run under the title bar.
private struct WindowStyler: NSViewRepresentable {
    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        DispatchQueue.main.async {
            guard let window = view.window else { return }
            Self.style(window)
            #if DEBUG
            if DemoMode.isOn {
                // The design frames are 1080 x 790, so demo screenshots line up with them.
                window.setFrame(NSRect(x: 80, y: 80, width: 1080, height: 790), display: true)
            }
            #endif
        }
        return view
    }

    func updateNSView(_ view: NSView, context: Context) {
        // Re-applied on every SwiftUI update, so a late or re-shown window still hides the native title.
        if let window = view.window { Self.style(window) }
    }

    private static func style(_ window: NSWindow) {
        window.titlebarAppearsTransparent = true
        window.styleMask.insert(.fullSizeContentView)
        window.titleVisibility = .hidden
    }
}
