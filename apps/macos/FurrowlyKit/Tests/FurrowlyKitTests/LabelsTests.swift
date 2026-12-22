import XCTest
@testable import FurrowlyKit

final class LabelsTests: XCTestCase {
    /// 2026-03-20T21:46:40Z, the clock used by the Rust label tests.
    private let now = Date(timeIntervalSince1970: 1_774_000_000)
    private var nowSeconds: Int64 { Int64(now.timeIntervalSince1970) }

    func testProvenanceLabels() {
        XCTAssertEqual(
            Labels.provenance(.live(provider: "searxng"), fetchedAt: nil, now: now),
            "Live · SearXNG"
        )
        XCTAssertEqual(
            Labels.provenance(.live(provider: "searxng"), fetchedAt: nowSeconds - 3 * 86_400, now: now),
            "Live · SearXNG"
        )
        XCTAssertEqual(
            Labels.provenance(.local, fetchedAt: nowSeconds - 3 * 86_400, now: now),
            "Cached · 3 days ago"
        )
        XCTAssertEqual(Labels.provenance(.local, fetchedAt: nil, now: now), "Cached")
        XCTAssertEqual(
            Labels.provenance(.both(provider: "brave"), fetchedAt: nowSeconds - 30, now: now),
            "Cached · just now · also on Brave"
        )
        XCTAssertEqual(
            Labels.provenance(.both(provider: "brave"), fetchedAt: nil, now: now),
            "Cached · also on Brave"
        )
        XCTAssertEqual(Labels.provenance(.other(kind: "future"), fetchedAt: nil, now: now), "future")
        XCTAssertEqual(
            Labels.provenance(.live(provider: "unknown"), fetchedAt: nil, now: now),
            "Live · unknown"
        )
    }

    func testRetrievalDateBoundaries() {
        func ago(_ seconds: Int64) -> String {
            Labels.retrieval(nowSeconds - seconds, now: now)
        }
        XCTAssertEqual(ago(0), "just now")
        XCTAssertEqual(ago(59), "just now")
        XCTAssertEqual(ago(60), "1 min ago")
        XCTAssertEqual(ago(59 * 60 + 59), "59 min ago")
        XCTAssertEqual(ago(3_600), "1 h ago")
        XCTAssertEqual(ago(23 * 3_600 + 3_599), "23 h ago")
        XCTAssertEqual(ago(86_400), "1 day ago")
        XCTAssertEqual(ago(2 * 86_400), "2 days ago")
        XCTAssertEqual(ago(7 * 86_400 - 1), "6 days ago")
        XCTAssertEqual(ago(7 * 86_400), "13 Mar 2026")
        XCTAssertEqual(ago(8 * 86_400), "12 Mar 2026")
        XCTAssertEqual(Labels.retrieval(nil, now: now), "")
        XCTAssertEqual(Labels.retrieval(nowSeconds + 500, now: now), "just now")
        // Fixed UTC: 0 is midnight UTC, not 31 Dec 1969.
        XCTAssertEqual(Labels.retrieval(0, now: now), "1 Jan 1970")
        XCTAssertEqual(Labels.retrieval(.min, now: now), "")
    }

    func testBadgesAndModeTitles() {
        XCTAssertEqual(Labels.badge(.live(provider: "brave")), "Live")
        XCTAssertEqual(Labels.badge(.local), "Cached")
        XCTAssertEqual(Labels.badge(.both(provider: "brave")), "Cached")
        XCTAssertEqual(Labels.modeTitle(.hybrid), "Hybrid")
        XCTAssertEqual(Labels.modeTitle(.live), "Web")
        XCTAssertEqual(Labels.modeTitle(.local), "Local")
        XCTAssertEqual(Labels.modeTitle(.offline), "Offline")
    }

    func testFriendlyNoticeAndMonitorSummary() {
        XCTAssertEqual(
            Labels.friendlyNotice("Configure one under [[providers]] in furrowly.toml, or use --mode local."),
            "No web search provider is configured. Add one in Settings › Providers, or switch to Local or Saved only."
        )
        XCTAssertEqual(
            Labels.friendlyNotice("Live search timed out."),
            "Live search timed out."
        )
        XCTAssertEqual(
            Labels.monitorSummary("baseline stored: 1 lines on example.com"),
            "baseline stored: 1 line on example.com"
        )
        XCTAssertEqual(
            Labels.monitorSummary("2 lines added on example.com"),
            "2 lines added on example.com"
        )
    }
}
