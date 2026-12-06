import FurrowlyKit
import SwiftUI

/// The core is down or the versions disagree; hidden while connected.
struct ConnectionBanner: View {
    let state: ConnectionState
    let onRetry: () -> Void

    init(state: ConnectionState, onRetry: @escaping () -> Void = {}) {
        self.state = state
        self.onRetry = onRetry
    }

    var body: some View {
        Group {
            if let message {
                HStack(spacing: 8) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(.orange)
                        .accessibilityHidden(true)
                    Text(verbatim: message)
                        .accessibilityAddTraits(.isStaticText)
                    Spacer(minLength: 8)
                    Button("Retry", action: onRetry)
                }
                .font(.callout)
                .padding(10)
                .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
            }
        }
        .onChange(of: state) { _, newState in
            if let message = Self.message(for: newState) {
                AccessibilityNotification.Announcement(message).post()
            }
        }
    }

    private var message: String? { Self.message(for: state) }

    /// The same copy the core errors carry, so the banner and inline errors agree.
    private static func message(for state: ConnectionState) -> String? {
        switch state {
        case .unavailable:
            return CoreError.unavailable.userMessage
        case .incompatible(let supported):
            return CoreError.incompatible(supported: supported).userMessage
        case .connecting, .connected:
            return nil
        }
    }
}

#Preview("Connection banner") {
    VStack(alignment: .leading, spacing: 12) {
        ConnectionBanner(state: .unavailable)
        ConnectionBanner(state: .incompatible(supported: [2]))
        ConnectionBanner(state: .connected(capabilities: []))
        ConnectionBanner(state: .connecting)
    }
    .padding()
    .frame(width: 560)
}
