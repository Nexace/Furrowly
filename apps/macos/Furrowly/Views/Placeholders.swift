import SwiftUI

struct LauncherNoticeView: View {
    let launcher: LauncherStatus

    var body: some View {
        if launcher == .requiresApproval {
            HStack(spacing: 8) {
                Text("Allow Furrowly in System Settings › General › Login Items")
                Button("Open Login Items") {
                    CoreLauncher.openLoginItemsSettings()
                }
            }
            .font(.callout)
            .padding(8)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(.quaternary)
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
