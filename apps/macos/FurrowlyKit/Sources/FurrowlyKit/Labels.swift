import Foundation

/// Shared UI copy, mirroring `crates/furrowly-http/src/labels.rs`.
///
/// Dates take an injected `now` so tests pin the clock. The fallback date ("12 Mar 2026") is
/// always formatted in UTC with the en_US_POSIX locale and the Gregorian calendar, matching the
/// core's `%-d %b %Y` output in every user time zone. A timestamp so far out that the Rust
/// `chrono` formatter cannot represent it reads as an empty string.
public enum Labels {
    // DateFormatter is thread-safe for formatting; one shared instance keeps rendering cheap.
    private static let dateFormatter: DateFormatter = {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.calendar = Calendar(identifier: .gregorian)
        formatter.timeZone = TimeZone(secondsFromGMT: 0)
        formatter.dateFormat = "d MMM yyyy"
        return formatter
    }()

    /// `Live · <Provider>`, `Cached · <date>` or `Cached · <date> · also on <Provider>`.
    /// A missing date drops its separator too. An unknown origin kind reads as the kind itself.
    public static func provenance(_ origin: Origin, fetchedAt: Int64?, now: Date) -> String {
        switch origin {
        case .live(let provider):
            return "Live · \(providerName(provider))"
        case .local:
            return parts(["Cached"], fetchedAt, now).joined(separator: " · ")
        case .both(let provider):
            return (parts(["Cached"], fetchedAt, now) + ["also on \(providerName(provider))"])
                .joined(separator: " · ")
        case .other(let kind):
            return kind
        }
    }

    /// `Live` for a live-only result, `Cached` for one from the index. An unknown origin has no
    /// badge this build can claim.
    public static func badge(_ origin: Origin) -> String {
        switch origin {
        case .live: return "Live"
        case .local, .both: return "Cached"
        case .other: return ""
        }
    }

    /// Age of a fetch time: "just now", "N min ago", "N h ago", "N days ago", then "12 Mar 2026".
    /// A missing time, or one too extreme to format, reads as an empty string; a future time
    /// reads as "just now".
    public static func retrieval(_ fetchedAt: Int64?, now: Date) -> String {
        guard let fetchedAt else { return "" }
        let now = Int64(now.timeIntervalSince1970)
        let difference = now.subtractingReportingOverflow(fetchedAt)
        let age = difference.overflow ? Int64.max : difference.partialValue

        let minute: Int64 = 60
        let hour: Int64 = 60 * minute
        let day: Int64 = 24 * hour

        if age < minute { return "just now" }
        if age < hour { return "\(age / minute) min ago" }
        if age < day { return "\(age / hour) h ago" }
        if age < 7 * day {
            let days = age / day
            return days == 1 ? "1 day ago" : "\(days) days ago"
        }
        return formattedDate(fetchedAt)
    }

    /// The UI calls live search "Web"; the other modes keep their names.
    public static func modeTitle(_ mode: SearchMode) -> String {
        switch mode {
        case .hybrid: return "Hybrid"
        case .live: return "Web"
        case .local: return "Local"
        case .offline: return "Offline"
        }
    }

    /// Rewrites core CLI-oriented notices into copy that fits the macOS GUI.
    public static func friendlyNotice(_ notice: String) -> String {
        if notice.contains("[[providers]]") || notice.contains("--mode local") {
            return "No web search provider is configured. Add one in Settings › Providers, or switch to Local or Saved only."
        }
        return notice
    }

    /// Fixes `"1 lines"` grammar emitted by the core monitor summary formatter.
    public static func monitorSummary(_ summary: String) -> String {
        summary.replacingOccurrences(of: "1 lines", with: "1 line")
    }

    private static func parts(_ leading: [String], _ fetchedAt: Int64?, _ now: Date) -> [String] {
        guard let fetchedAt else { return leading }
        let age = retrieval(fetchedAt, now: now)
        return age.isEmpty ? leading : leading + [age]
    }

    /// The provider id as shown to the user; an id this build does not know is shown as it is.
    private static func providerName(_ id: String) -> String {
        switch id {
        case "searxng": return "SearXNG"
        case "brave": return "Brave"
        case "tavily": return "Tavily"
        case "marginalia": return "Marginalia"
        default: return id
        }
    }

    /// Outside chrono's representable range (about ±262,000 years) the Rust formatter returns "".
    private static func formattedDate(_ fetchedAt: Int64) -> String {
        guard fetchedAt > -8_300_000_000_000, fetchedAt < 8_300_000_000_000 else { return "" }
        return dateFormatter.string(from: Date(timeIntervalSince1970: TimeInterval(fetchedAt)))
    }
}
