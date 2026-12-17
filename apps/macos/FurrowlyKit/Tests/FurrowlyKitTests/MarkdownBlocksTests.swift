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

    // MARK: - Size bounds

    func testSingleHugeParagraphIsClippedAndFast() {
        let start = Date()
        let blocks = MarkdownBlocks.parse(String(repeating: "word ", count: 500_000)) // 2.5 MB
        XCTAssertEqual(blocks.count, 2) // the clipped paragraph, then the "…" for the cut-off rest
        guard case .paragraph(let text) = blocks[0] else { return XCTFail("not a paragraph") }
        XCTAssertEqual(text.unicodeScalars.count, MarkdownBlocks.maxBlockChars + 1)
        XCTAssertTrue(String(text.characters).hasSuffix("…"))
        XCTAssertLessThan(Date().timeIntervalSince(start), 2)
    }

    func testHugeCodeBlockIsClippedAndFast() {
        let start = Date()
        let blocks = MarkdownBlocks.parse("```\n" + String(repeating: "x", count: 2_400_000) + "\n```")
        guard case .code(let code)? = blocks.first else { return XCTFail("not code") }
        XCTAssertLessThanOrEqual(code.unicodeScalars.count, MarkdownBlocks.maxCodeChars + 1)
        XCTAssertGreaterThan(code.unicodeScalars.count, MarkdownBlocks.maxCodeChars / 2)
        XCTAssertEqual(blocks.last, .paragraph(AttributedString("…")))
        XCTAssertLessThan(Date().timeIntervalSince(start), 2)
    }

    func testManyInlineRunsAreBounded() {
        let start = Date()
        let blocks = MarkdownBlocks.parse(String(repeating: "*a* ", count: 600_000))
        guard case .paragraph(let first) = blocks[0] else { return XCTFail("not a paragraph") }
        XCTAssertLessThanOrEqual(first.unicodeScalars.count, MarkdownBlocks.maxBlockChars + 1)
        XCTAssertLessThanOrEqual(blocks.count, 3)
        // Catches quadratic behaviour (minutes); a loaded CI runner took 2.1 s against the old 2 s.
        XCTAssertLessThan(Date().timeIntervalSince(start), 10)
    }

    func testTotalCharacterBudget() {
        // 2000 blocks of 20,000 chars would be 40 MB without the page budget.
        let md = (0..<2000).map { _ in String(repeating: "a", count: 20_000) }.joined(separator: "\n\n")
        let blocks = MarkdownBlocks.parse(String(md.prefix(MarkdownBlocks.maxInputBytes)))
        let total = blocks.map(text).reduce(0) { $0 + $1.unicodeScalars.count }
        XCTAssertLessThanOrEqual(total, MarkdownBlocks.maxTotalChars + MarkdownBlocks.maxBlockChars + 10)
        XCTAssertEqual(blocks.last, .paragraph(AttributedString("…")))
    }

    func testPagesLargerThanOnePieceKeepEveryBlockInOrder() {
        let paragraphs = (0..<800).map { "p\($0) " + String(repeating: "x", count: 1100) }
        let md = paragraphs.joined(separator: "\n\n") // about 0.9 MB, parsed in many pieces
        let blocks = MarkdownBlocks.parse(md)
        XCTAssertTrue(blocks.map(text) == paragraphs, "\(blocks.count) blocks")
    }

    func testCodeFenceIsNotSplitAtItsBlankLines() {
        let code = (0..<5000).map { i in i % 2 == 0 ? "line \(i)" : "" }.joined(separator: "\n") // blank lines inside
        let blocks = MarkdownBlocks.parse("```\n" + code + "\n```\n\nafter")
        XCTAssertEqual(blocks.count, 2)
        XCTAssertEqual(blocks.last, .paragraph(AttributedString("after")))
    }

    func testCancelledParseStopsEarly() async {
        let md = (0..<3000).map { "p\($0)" }.joined(separator: "\n\n")
        let task = Task.detached {
            while !Task.isCancelled { await Task.yield() }
            return MarkdownBlocks.parse(md)
        }
        task.cancel()
        let blocks = await task.value
        XCTAssertTrue(blocks.isEmpty, "\(blocks.count)")
    }

    // MARK: - Link edge cases

    func testAutolinkJavascriptIsDropped() {
        let blocks = MarkdownBlocks.parse("<javascript:x> and <https://ok.com/a> and <me@a.com>")
        XCTAssertEqual(links(blocks).map(\.scheme), ["https", "mailto"])
    }

    func testReferenceStyleJavascriptIsDropped() {
        let blocks = MarkdownBlocks.parse("see [x][r] and [ok][s]\n\n[r]: javascript:alert(1)\n[s]: https://ok.com/")
        XCTAssertEqual(blocks.map(text).first, "see x and ok")
        XCTAssertEqual(links(blocks).map(\.absoluteString), ["https://ok.com/"])
    }

    func testLinksInsideOtherStructuresAreFiltered() {
        let bad = "[x](javascript:1)", good = "[y](https://ok.com/)"
        let md = "**\(bad)** *\(good)*\n\n# \(bad) \(good)\n\n- \(bad) \(good)\n\n> \(bad) \(good)\n\n| a |\n|---|\n| \(bad) \(good) |"
        let blocks = MarkdownBlocks.parse(md)
        XCTAssertEqual(blocks.count, 6)
        XCTAssertEqual(links(blocks).map(\.absoluteString), Array(repeating: "https://ok.com/", count: 5))
        XCTAssertEqual(blocks.map(text).last, "x y")
    }

    func testLinkedImageKeepsAltAndLink() {
        let blocks = MarkdownBlocks.parse("[![a pic](i.png)](https://x.com/) [![b](j.png)](javascript:1)")
        XCTAssertEqual(blocks.map(text), ["a pic b"])
        XCTAssertEqual(links(blocks).map(\.absoluteString), ["https://x.com/"])
        XCTAssertTrue(runs(blocks).allSatisfy { $0.imageURL == nil })
    }

    func testSoftAndHardBreaksSurvive() {
        let blocks = MarkdownBlocks.parse("one\ntwo  \nthree\\\nfour")
        XCTAssertEqual(blocks.count, 1)
        let intents = runs(blocks).compactMap(\.inlinePresentationIntent)
        XCTAssertTrue(intents.contains(.softBreak))
        XCTAssertTrue(intents.contains(.lineBreak))
        XCTAssertTrue(text(blocks[0]).contains("one") && text(blocks[0]).contains("four"))
    }

    func testEmptyInput() {
        XCTAssertEqual(MarkdownBlocks.parse(""), [])
    }
}
