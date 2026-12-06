import XCTest
@testable import FurrowlyKit

final class MarkdownBlocksTests: XCTestCase {
    private func text(_ block: MDBlock) -> String {
        switch block {
        case .heading(_, let s), .paragraph(let s), .listItem(_, _, let s), .quote(let s): return String(s.characters)
        case .code(let s): return s
        case .rule: return ""
        }
    }

    private func runs(_ blocks: [MDBlock]) -> [AttributedString.Runs.Run] {
        blocks.flatMap { block -> [AttributedString.Runs.Run] in
            switch block {
            case .heading(_, let s), .paragraph(let s), .listItem(_, _, let s), .quote(let s): return Array(s.runs)
            default: return []
            }
        }
    }

    private func links(_ blocks: [MDBlock]) -> [URL] { runs(blocks).compactMap(\.link) }

    func testHeadingsParagraphsAndLists() {
        XCTAssertEqual(MarkdownBlocks.parse("# T\n\nPara\n\n- a\n- b"), [
            .heading(level: 1, AttributedString("T")),
            .paragraph(AttributedString("Para")),
            .listItem(depth: 1, ordinal: nil, AttributedString("a")),
            .listItem(depth: 1, ordinal: nil, AttributedString("b")),
        ])
    }

    func testOrderedNestedQuoteRuleAndCode() {
        let blocks = MarkdownBlocks.parse("1. x\n2. y\n   - n\n\n> q\n\n---\n\n## H")
        XCTAssertEqual(blocks, [
            .listItem(depth: 1, ordinal: 1, AttributedString("x")),
            .listItem(depth: 1, ordinal: 2, AttributedString("y")),
            .listItem(depth: 2, ordinal: nil, AttributedString("n")),
            .quote(AttributedString("q")),
            .rule,
            .heading(level: 2, AttributedString("H")),
        ])
    }

    func testCodeBlockPreservedVerbatim() {
        let blocks = MarkdownBlocks.parse("```swift\nlet a = 1\n\n  let b = <b>&amp;\n```")
        XCTAssertEqual(blocks, [.code("let a = 1\n\n  let b = <b>&amp;")])
    }

    func testTableRowBecomesOneParagraph() {
        let blocks = MarkdownBlocks.parse("| a | b |\n|---|---|\n| 1 | 2 |")
        XCTAssertEqual(blocks.map(text), ["a | b", "1 | 2"])
    }

    func testDropsJavascriptLinks() {
        let blocks = MarkdownBlocks.parse("[x](javascript:alert(1))")
        XCTAssertEqual(blocks, [.paragraph(AttributedString("x"))])
        XCTAssertTrue(links(blocks).isEmpty)
    }

    func testDropsEveryDisallowedScheme() {
        let md = ["JaVaScRiPt:alert(1)", "&#106;avascript:x", "data:text/html,hi", "file:///etc/passwd", "vbscript:x",
                  "rel/path", "/abs/path", "//host/path", "#frag", "ftp://h/x", "tel:123", "x-evil:y"]
            .map { "[t](\($0))" }.joined(separator: "\n\n")
        let blocks = MarkdownBlocks.parse(md)
        XCTAssertEqual(blocks.count, 12)
        XCTAssertTrue(links(blocks).isEmpty, "\(links(blocks))")
        XCTAssertTrue(blocks.allSatisfy { text($0) == "t" })
    }

    func testKeepsHttpsAndMailtoLinks() {
        let blocks = MarkdownBlocks.parse("[a](https://a.com/x) [b](HTTP://b.com) [c](mailto:me@a.com) [d](https://a.com@evil.com/)")
        XCTAssertEqual(links(blocks).map(\.absoluteString), [
            "https://a.com/x", "HTTP://b.com", "mailto:me@a.com", "https://a.com@evil.com/",
        ])
    }

    func testImagesBecomeAltText() {
        let blocks = MarkdownBlocks.parse("![the alt](https://x.com/y.png) and ![](https://x.com/z.png)")
        XCTAssertEqual(blocks.map(text), ["the alt and "])
        XCTAssertTrue(runs(blocks).allSatisfy { $0.imageURL == nil && $0.link == nil })
    }

    func testRawHtmlStaysInertText() {
        let md = "<script>alert(1)</script>\n\nhi <img src=x onerror=1> there <a href=\"javascript:x\">k</a>\n\n<div onclick=x>b</div>"
        let blocks = MarkdownBlocks.parse(md)
        let joined = blocks.map(text).joined(separator: "|")
        XCTAssertFalse(blocks.isEmpty)
        XCTAssertTrue(runs(blocks).allSatisfy { $0.link == nil && $0.imageURL == nil && $0.inlinePresentationIntent == nil })
        XCTAssertEqual(joined, "<script>alert(1)</script>|hi <img src=x onerror=1> there <a href=\"javascript:x\">k</a>|<div onclick=x>b</div>")
    }

    func testCapsBlocks() {
        let md = (0..<3000).map { "p\($0)" }.joined(separator: "\n\n")
        let blocks = MarkdownBlocks.parse(md)
        XCTAssertEqual(blocks.count, MarkdownBlocks.maxBlocks + 1)
        XCTAssertEqual(blocks.last, .paragraph(AttributedString("…")))
        XCTAssertEqual(blocks.first, .paragraph(AttributedString("p0")))
    }

    func testExactlyMaxBlocksHasNoEllipsis() {
        let md = (0..<2000).map { "p\($0)" }.joined(separator: "\n\n")
        XCTAssertEqual(MarkdownBlocks.parse(md).count, 2000)
    }

    func testPathologicalNestingIsFastAndBounded() {
        let start = Date()
        for md in [String(repeating: ">", count: 50_000) + " x",
                   String(repeating: "- ", count: 50_000) + "x",
                   (0..<2000).map { String(repeating: "  ", count: $0 % 100) + "- x" }.joined(separator: "\n"),
                   String(repeating: "1. ", count: 50_000) + "x"] {
            let blocks = MarkdownBlocks.parse(md)
            for case .listItem(let depth, _, _) in blocks { XCTAssertLessThanOrEqual(depth, MarkdownBlocks.maxListDepth) }
        }
        XCTAssertLessThan(Date().timeIntervalSince(start), 2)
    }

    func testHugeInputIsTruncatedAndFast() {
        let start = Date()
        let md = String(repeating: "a\n\n", count: 1_000_000) // 3 MB of tiny paragraphs
        let blocks = MarkdownBlocks.parse(md)
        XCTAssertEqual(blocks.count, MarkdownBlocks.maxBlocks + 1)
        XCTAssertLessThan(Date().timeIntervalSince(start), 2)
    }

    func testInputCutOnCharacterBoundary() {
        let md = String(repeating: "é😀", count: MarkdownBlocks.maxInputBytes) // far over the cap
        let blocks = MarkdownBlocks.parse(md)
        XCTAssertEqual(blocks.last, .paragraph(AttributedString("…")))
        XCTAssertFalse(blocks.map(text).joined().contains("\u{FFFD}"))
    }

    func testEmptyInput() {
        XCTAssertEqual(MarkdownBlocks.parse(""), [])
    }
}
