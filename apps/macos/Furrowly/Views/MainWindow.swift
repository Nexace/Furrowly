import AppKit
import FurrowlyKit
import SwiftUI

/// The places the sidebar goes. Settings still waits for its screen.
enum Route: String, CaseIterable, Identifiable {
    case search, index, dashboard, monitors, datasets, settings, setup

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
    @Namespace private var navSpace
    @State private var hoveredRoute: Route?
    @State private var showSetup = DemoMode.isOn
        ? DemoMode.route == .setup
        : !UserDefaults.standard.bool(forKey: "furrowly.setupDone")

    var body: some View {
        ZStack(alignment: .top) {
            NebulaBackground()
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
        .frame(minWidth: 860, minHeight: 600)
        .navigationTitle(route.title)
        .toolbar { toolbarItems }
        .toolbarBackground(.hidden, for: .windowToolbar)
        .background(WindowStyler())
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
            route = .search
            NotificationCenter.default.post(name: .furrowlyFocusSearch, object: nil)
        } label: {
            Text("\u{2318} K")
                .font(Nebula.mono(11))
                .foregroundStyle(Nebula.muted)
                .padding(.horizontal, 9)
                .padding(.vertical, 5)
                .background(Nebula.surface, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(Nebula.line))
        }
        .buttonStyle(.plain)
        .keyboardShortcut("k", modifiers: .command)
        .help("Search")
    }

    // MARK: sidebar

    private var sidebar: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 10) {
                Image("FurrowlyMark")
                    .resizable()
                    .frame(width: 31, height: 31)
                    .accessibilityHidden(true)
                Text("Furrowly")
                    .font(.system(size: 19, weight: .bold))
                    .foregroundStyle(Nebula.text)
            }
            .padding(.bottom, 17)
            VStack(alignment: .leading, spacing: 3) {
                Text("YOUR WORKSPACE")
                    .font(Nebula.mono(10))
                    .tracking(1)
                    .foregroundStyle(Nebula.muted)
                ForEach(Route.allCases.filter { $0 != .setup }) { item in
                    navRow(item)
                }
            }
            Spacer(minLength: 12)
            status
        }
        .padding(16)
        .frame(width: 192)
        .frame(maxHeight: .infinity)
        .nebulaGlass(radius: 20, fill: 0.55)
    }

    private func navRow(_ item: Route) -> some View {
        let selected = route == item
        return Button {
            route = item
        } label: {
            HStack(spacing: 10) {
                Image(systemName: item.symbol)
                    .font(.system(size: 14, weight: .regular))
                    .frame(width: 18)
                    .accessibilityHidden(true)
                Text(verbatim: item.title)
                    .font(Nebula.body(14, selected ? .semibold : .medium))
                Spacer(minLength: 0)
            }
            .foregroundStyle(selected ? Nebula.accent : Nebula.text)
            .padding(10)
            .frame(height: 44)
            .background {
                if selected {
                    RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
                        .fill(Nebula.tint)
                        .matchedGeometryEffect(id: "nav", in: navSpace)
                } else if hoveredRoute == item {
                    RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
                        .fill(Nebula.tint.opacity(0.45))
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { hoveredRoute = $0 ? item : (hoveredRoute == item ? nil : hoveredRoute) }
        .nebulaMotion(hoveredRoute, Nebula.Motion.fast)
        .accessibilityAddTraits(selected ? .isSelected : [])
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
                    .foregroundStyle(Nebula.muted)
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
                .tracking(-1.65)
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
            if DemoMode.isOn {
                // The design frames are 1080 x 790, so demo screenshots line up with them.
                window.setFrame(NSRect(x: 80, y: 80, width: 1080, height: 790), display: true)
            }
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
