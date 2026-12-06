import FurrowlyKit
import SwiftUI

struct SearchPlaceholderView: View {
    @Environment(AppModel.self) private var model
    var launcher: LauncherStatus = .enabled
    @State private var query = ""
    @FocusState private var focused: Bool

    var body: some View {
        VStack {
            TextField("Search", text: $query)
                .textFieldStyle(.roundedBorder)
                .focused($focused)
                .frame(maxWidth: 480)
                .onAppear {
                    focused = true
                    StartupProbe.reportOnceAndExit()
                }
            Text(connectionText)
            if launcher == .requiresApproval {
                Text("Allow Furrowly in System Settings › General › Login Items")
                Button("Open Login Items") {
                    CoreLauncher.openLoginItemsSettings()
                }
            }
        }
        .frame(minWidth: 520, minHeight: 280)
        .padding()
    }

    private var connectionText: String {
        switch model.connection {
        case .connecting:
            return "Connecting to Furrowly core…"
        case .connected:
            return "Connected to Furrowly core."
        case .unavailable:
            return "Furrowly core isn't running."
        case .incompatible:
            return "This app needs a different Furrowly core version."
        }
    }
}

struct ReaderPlaceholderView: View {
    let url: URL?

    var body: some View {
        Text(url?.absoluteString ?? "No page open")
            .textSelection(.enabled)
            .frame(minWidth: 640, minHeight: 400)
            .padding()
    }
}

struct IndexPlaceholderView: View {
    var body: some View {
        Text("Index")
            .frame(minWidth: 480, minHeight: 320)
            .padding()
    }
}

struct DashboardPlaceholderView: View {
    var body: some View {
        Text("Dashboard")
            .frame(minWidth: 480, minHeight: 320)
            .padding()
    }
}

struct SettingsPlaceholderView: View {
    var body: some View {
        Text("Settings")
            .frame(minWidth: 400, minHeight: 240)
            .padding()
    }
}
