import Foundation
import FurrowlyKit
import SwiftUI

struct ResultCard: View {
    let result: SearchResultDTO
    let now: Date
    var highlight: [String] = []
    var selected = false
    let onVote: (Vote?) -> Void
    let onRead: () -> Void

    @Environment(\.openURL) private var openURL
    @State private var hovering = false

    var body: some View {
        HStack(alignment: .top, spacing: 14) {
            Image(systemName: isLive ? "globe" : "doc.text")
                .font(Nebula.body(18, .medium))
                .foregroundStyle(Nebula.mutedStrong)
                .frame(width: 48, height: 48)
                .background(Nebula.tint, in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 6) {
                title
                Text(snippet)
                    .font(Nebula.body(14, .regular))
                    .foregroundStyle(Nebula.text)
                    .lineLimit(2)
                    .frame(maxWidth: .infinity, alignment: .leading)
                HStack(spacing: 8) {
                    badge
                    Text(verbatim: host)
                        .font(Nebula.mono(11))
                        .foregroundStyle(Nebula.mutedStrong)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer(minLength: 8)
                    Text(verbatim: freshness)
                        .font(Nebula.body(11, .medium))
                        .foregroundStyle(Nebula.mutedStrong)
                        .lineLimit(1)
                }
                // Always in the focus and VoiceOver order; hover only makes them more prominent.
                HStack(spacing: 8) {
                    Spacer()
                    if webURL != nil {
                        Button("Read", action: onRead)
                            .buttonStyle(.borderless)
                            .font(Nebula.body(12, .semibold))
                            .foregroundStyle(Nebula.text)
                            .nebulaFocusRing()
                            .help("Open in the Furrowly reader")
                    }
                    voteButton(.up, symbol: "hand.thumbsup", filled: "hand.thumbsup.fill", label: "Mark result helpful")
                    voteButton(.down, symbol: "hand.thumbsdown", filled: "hand.thumbsdown.fill", label: "Mark result not helpful")
                }
                .padding(.top, 2)
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 14)
        .nebulaGlass(
            radius: Nebula.radius16,
            fill: 0.6,
            border: hovering || selected ? Nebula.accent.opacity(0.82) : nil
        )
        .contentShape(RoundedRectangle(cornerRadius: Nebula.radius16, style: .continuous))
        .onHover { hovering = $0 }
        .nebulaMotion(hovering, Nebula.Motion.fast)
        .accessibilityElement(children: .contain)
    }

    /// Result titles are untrusted page text: always rendered verbatim, never as Markdown.
    @ViewBuilder private var title: some View {
        if let webURL {
            Button {
                openURL(webURL)
            } label: {
                HStack(spacing: 10) {
                    Text(verbatim: result.title)
                        .font(Nebula.display(20))
                        .foregroundStyle(hovering ? Nebula.accentText : Nebula.text)
                        .multilineTextAlignment(.leading)
                        .lineLimit(2)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    Image(systemName: "arrow.right")
                        .font(Nebula.body(13, .semibold))
                        .foregroundStyle(Nebula.accentText)
                        .accessibilityHidden(true)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .nebulaFocusRing()
        } else {
            Text(verbatim: result.title)
                .font(Nebula.display(20))
                .foregroundStyle(Nebula.text)
                .lineLimit(2)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    /// The snippet is untrusted: plain text with the query terms emphasised, never parsed.
    private var snippet: AttributedString {
        var text = AttributedString(result.snippet)
        for term in highlight where term.count >= 2 {
            var from = result.snippet.startIndex
            while let range = result.snippet.range(
                of: term, options: .caseInsensitive, range: from..<result.snippet.endIndex) {
                if let lo = AttributedString.Index(range.lowerBound, within: text),
                   let hi = AttributedString.Index(range.upperBound, within: text) {
                    text[lo..<hi].font = Nebula.body(14, .bold)
                    text[lo..<hi].foregroundColor = Nebula.text
                }
                from = range.upperBound
            }
        }
        return text
    }

    private var freshness: String {
        let age = Labels.retrieval(result.fetchedAt, now: now)
        switch result.origin {
        case .live(let provider): return "via \(Labels.provenance(.live(provider: provider), fetchedAt: nil, now: now).replacingOccurrences(of: "Live · ", with: ""))"
        case .local, .both: return indexedText ?? (age.isEmpty ? "Indexed" : "Indexed \(age)")
        case .other: return ""
        }
    }

    /// "Indexed today", or "Indexed May 12" (with the year when it is not this one).
    private var indexedText: String? {
        guard let fetchedAt = result.fetchedAt else { return nil }
        let date = Date(timeIntervalSince1970: TimeInterval(fetchedAt))
        let calendar = Calendar.current
        if calendar.isDate(date, inSameDayAs: now) { return "Indexed today" }
        if date > now { return "Indexed today" }
        let sameYear = calendar.isDate(date, equalTo: now, toGranularity: .year)
        let style = sameYear
            ? Date.FormatStyle().month(.abbreviated).day()
            : Date.FormatStyle().month(.abbreviated).day().year()
        return "Indexed \(date.formatted(style))"
    }

    private var isLive: Bool { if case .live = result.origin { return true } else { return false } }

    /// The host (the URL's domain), or the plain string when it has none.
    private var host: String { webURL?.host() ?? Self.displayURL(result.url) }

    /// A neutral tinted pill: the lock or globe icon and "Local" or "Web" say what kind of result this is.
    @ViewBuilder private var badge: some View {
        let text = Labels.badge(result.origin)
        if !text.isEmpty {
            HStack(spacing: 5) {
                Image(systemName: isLive ? "globe" : "lock.fill")
                    .font(Nebula.body(9, .semibold))
                    .foregroundStyle(Nebula.mutedStrong)
                    .accessibilityHidden(true)
                Text(verbatim: isLive ? "Web" : "Local")
                    .font(Nebula.body(11, .semibold))
            }
            .foregroundStyle(Nebula.text)
            .padding(.horizontal, 8)
            .frame(height: 22)
            .background(Nebula.tint, in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(badgeAccessibilityLabel)
        }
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
        .foregroundStyle(active ? Nebula.accent : Nebula.mutedStrong)
        .nebulaFocusRing()
        .help(label)
        .accessibilityLabel(label)
        .accessibilityAddTraits(active ? .isSelected : [])
    }

    private var webURL: URL? { Self.webURL(result.url) }

    /// The URL without its scheme; any other string is shown as it is.
    static func displayURL(_ string: String) -> String {
        for prefix in ["https://", "http://"] where string.lowercased().hasPrefix(prefix) {
            return String(string.dropFirst(prefix.count))
        }
        return string
    }

    /// A result opens only when its scheme is http(s); every other string stays plain text.
    static func webURL(_ string: String) -> URL? {
        guard let url = URL(string: string),
              let scheme = url.scheme?.lowercased(),
              scheme == "http" || scheme == "https"
        else { return nil }
        return url
    }
}

#if DEBUG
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
            "provider": "searxng"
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
}
#endif

#if DEBUG
#Preview("Result cards") {
    ZStack {
        NebulaBackground()
        VStack(spacing: 12) {
            ForEach((try? CoreCoding.decoder().decode(SearchResponseDTO.self, from: SearchSampleData.responseJSON))?.results ?? [], id: \.url) { result in
                ResultCard(result: result, now: .now, highlight: ["rust"], onVote: { _ in }, onRead: {})
            }
        }
        .padding(24)
    }
    .frame(width: 640, height: 420)
}
#endif
