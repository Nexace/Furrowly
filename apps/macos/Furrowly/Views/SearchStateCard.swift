import SwiftUI

/// The five ways search needs a moment, from the "When search needs a moment" boards.
enum SearchStateKind {
    case empty, loading, error, offline, degraded

    var badge: String {
        switch self {
        case .empty: return "EMPTY"
        case .loading: return "LOADING"
        case .error: return "ERROR"
        case .offline: return "OFFLINE"
        case .degraded: return "DEGRADED"
        }
    }

    var symbol: String {
        switch self {
        case .empty: return "magnifyingglass"
        case .loading: return "arrow.triangle.2.circlepath"
        case .error: return "exclamationmark.circle"
        case .offline: return "wifi.slash"
        case .degraded: return "exclamationmark.triangle"
        }
    }
}

/// One state card: a kind badge, a title and message, a status line and one action.
struct SearchStateCard: View {
    let kind: SearchStateKind
    let title: String
    let message: String
    let status: String
    var actionTitle: String?
    var action: () -> Void = {}

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 5) {
                Image(systemName: kind.symbol)
                    .font(Nebula.body(10, .semibold))
                    .accessibilityHidden(true)
                Text(verbatim: kind.badge)
                    .font(Nebula.mono(10))
                    .tracking(0.8)
            }
            .foregroundStyle(Nebula.text)
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(
                (kind == .offline ? Nebula.chrome : Nebula.tint),
                in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
            )
            Text(verbatim: title)
                .font(Nebula.display(22))
                .tracking(0.1)
                .foregroundStyle(Nebula.text)
                .fixedSize(horizontal: false, vertical: true)
            Text(verbatim: message)
                .font(Nebula.body(13, .regular))
                .foregroundStyle(Nebula.mutedStrong)
                .fixedSize(horizontal: false, vertical: true)
            HStack(spacing: 7) {
                Circle().fill(Nebula.green).frame(width: 5, height: 5)
                Text(verbatim: status)
                    .font(Nebula.body(11, .medium))
                    .foregroundStyle(Nebula.mutedStrong)
                    .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 4)
            .frame(minHeight: 26)
            .background(Nebula.chrome.opacity(0.7), in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
            if kind == .loading {
                ProgressView()
                    .progressViewStyle(.linear)
                    .tint(Nebula.action)
                    .accessibilityLabel("Searching")
            } else if let actionTitle {
                Button(action: action) {
                    HStack {
                        Text(verbatim: actionTitle)
                        Spacer()
                        Image(systemName: "arrow.right")
                            .accessibilityHidden(true)
                    }
                    .font(Nebula.body(14, .semibold))
                    .foregroundStyle(Nebula.onAction)
                    .padding(.horizontal, 16)
                    .frame(height: 44)
                    .background(Nebula.action, in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
                }
                .buttonStyle(.plain)
                .nebulaFocusRing()
            }
        }
        .padding(16)
        .frame(maxWidth: 420, alignment: .leading)
        .nebulaGlass(radius: Nebula.radius16, fill: 0.78)
        .accessibilityElement(children: .contain)
    }
}

#Preview("Search states") {
    ZStack {
        NebulaBackground()
        VStack(spacing: 12) {
            SearchStateCard(
                kind: .empty, title: "No matching pages",
                message: "No saved pages match this search. Try a shorter query.",
                status: "Local scope", actionTitle: "Clear search")
            SearchStateCard(
                kind: .loading, title: "Searching your index",
                message: "Matching your query against saved titles and passages.",
                status: "Local index · Search in progress")
            SearchStateCard(
                kind: .offline, title: "Searching saved pages",
                message: "Saved pages are still searchable. Live web results aren't available right now.",
                status: "Web scope unavailable", actionTitle: "Search locally")
        }
        .padding(30)
    }
    .frame(width: 520, height: 700)
}
