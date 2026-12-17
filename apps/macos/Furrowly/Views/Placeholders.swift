import SwiftUI

/// Shown over the top of the window when Login Items needs approval. The top padding keeps it below the
/// transparent title bar and the traffic lights.
struct LauncherNoticeView: View {
    let launcher: LauncherStatus

    var body: some View {
        if launcher == .requiresApproval {
            HStack(spacing: 12) {
                Text("Allow Furrowly in System Settings › General › Login Items")
                    .font(Nebula.body(13, .semibold))
                    .foregroundStyle(Nebula.text)
                Spacer(minLength: 8)
                NebulaTextAction(title: "Open Login Items") {
                    CoreLauncher.openLoginItemsSettings()
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
            .nebulaGlass(radius: Nebula.radius12, fill: 0.85)
            .padding(.horizontal, 12)
            .padding(.top, 36)
        }
    }
}
