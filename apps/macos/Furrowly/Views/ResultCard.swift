import Foundation
import FurrowlyKit
import SwiftUI

struct ResultCard: View {
    let result: SearchResultDTO
    let now: Date
    let onVote: (Vote?) -> Void
    let onRead: () -> Void

    @Environment(\.openURL) private var openURL

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            title
            Text(verbatim: result.url)
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .truncationMode(.middle)
            Text(verbatim: result.snippet)
                .font(.callout)
                .lineLimit(3)
            HStack(spacing: 8) {
                Text(verbatim: Labels.provenance(result.origin, fetchedAt: result.fetchedAt, now: now))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                badge
                Spacer(minLength: 8)
                if webURL != nil {
                    Button("Read", action: onRead)
                        .buttonStyle(.borderless)
                        .help("Open in the Furrowly reader")
                }
                voteButton(.up, symbol: "hand.thumbsup", filled: "hand.thumbsup.fill", label: "Mark result helpful")
                voteButton(.down, symbol: "hand.thumbsdown", filled: "hand.thumbsdown.fill", label: "Mark result not helpful")
            }
        }
        .padding(.vertical, 4)
    }

    /// Result titles are untrusted page text: always rendered verbatim, never as Markdown.
    @ViewBuilder private var title: some View {
        if let webURL {
            Button {
                openURL(webURL)
            } label: {
                Text(verbatim: result.title)
                    .font(.headline)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .buttonStyle(.plain)
            .foregroundStyle(Color.accentColor)
        } else {
            Text(verbatim: result.title)
                .font(.headline)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    @ViewBuilder private var badge: some View {
        let text = Labels.badge(result.origin)
        if !text.isEmpty {
            Text(verbatim: text)
                .font(.caption2.weight(.semibold))
                .padding(.horizontal, 6)
                .padding(.vertical, 2)
                .foregroundStyle(badgeTint)
                .background(badgeTint.opacity(0.15), in: Capsule())
                .accessibilityLabel(badgeAccessibilityLabel)
        }
    }

    private var badgeTint: Color {
        if case .live = result.origin { return .accentColor }
        return .secondary
    }

    private var badgeAccessibilityLabel: String {
        switch result.origin {
        case .live: return "Live result"
        case .local, .both: return "Cached result"
        case .other: return ""
        }
    }

    private func voteButton(_ vote: Vote, symbol: String, filled: String, label: String) -> some View {
        let active = result.vote == vote
        return Button {
            onVote(active ? nil : vote)
        } label: {
            Image(systemName: active ? filled : symbol)
        }
        .buttonStyle(.borderless)
        .foregroundStyle(active ? Color.accentColor : Color.secondary)
        .help(label)
        .accessibilityLabel(label)
        .accessibilityAddTraits(active ? .isSelected : [])
    }

    private var webURL: URL? { Self.webURL(result.url) }

    /// A result opens only when its scheme is http(s); every other string stays plain text.
    static func webURL(_ string: String) -> URL? {
        guard let url = URL(string: string),
              let scheme = url.scheme?.lowercased(),
              scheme == "http" || scheme == "https"
        else { return nil }
        return url
    }
}

/// Sample data shaped like `crates/furrowly-api/tests/fixtures/v1/search.response.json`.
enum SearchSampleData {
    static let json = """
    {
      "results": [
        {
          "url": "https://tokio.rs/",
          "title": "Tokio - An asynchronous Rust runtime",
          "snippet": "Tokio is an asynchronous runtime for Rust: multithreaded, work-stealing, and built for network applications.",
          "origin": {
            "kind": "live",
            "provider": "duckduckgo"
          }
        },
        {
          "url": "https://doc.rust-lang.org/book/ch16-00-concurrency.html",
          "title": "Fearless Concurrency - The Rust Programming Language",
          "snippet": "Handling concurrent programming safely and efficiently is another of Rust's major goals.",
          "origin": {
            "kind": "local"
          },
          "fetched_at": 1764806400
        },
        {
          "url": "https://docs.rs/tokio/latest/tokio/",
          "title": "tokio - Rust",
          "snippet": "A runtime for writing reliable, asynchronous, and slim applications with the Rust programming language.",
          "origin": {
            "kind": "both",
            "provider": "brave"
          },
          "fetched_at": 1764710400,
          "vote": "up"
        }
      ],
      "notices": [
        "Some results came from the local cache."
      ]
    }
    """

    static let responseJSON = Data(json.utf8)
    static let response: SearchResponseDTO = try! CoreCoding.decoder()
        .decode(SearchResponseDTO.self, from: responseJSON)
}

#Preview("Result cards") {
    List(SearchSampleData.response.results, id: \.url) { result in
        ResultCard(result: result, now: .now, onVote: { _ in }, onRead: {})
    }
    .frame(width: 640, height: 420)
}
