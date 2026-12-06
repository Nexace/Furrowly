import Foundation

/// One block of a page, ready to draw. Text carries only inline styling (bold, italic, code, strikethrough)
/// and `.link` for http, https and mailto URLs; nothing else survives `MarkdownBlocks.parse`.
public enum MDBlock: Equatable, Sendable {
    case heading(level: Int, AttributedString)
    case paragraph(AttributedString)
    case code(String)
    case listItem(depth: Int, ordinal: Int?, AttributedString)
    case quote(AttributedString)
    case rule
}

/// Turns untrusted page Markdown into display blocks. The result can never load or run anything:
/// images become their alt text, links with any scheme but http, https or mailto lose the link (the text stays),
/// and raw HTML stays literal text. Input, block count and list depth are all capped.
public enum MarkdownBlocks {
    public static let maxBlocks = 2000
    public static let maxListDepth = 16
    /// Input past this many bytes is dropped before parsing.
    static let maxInputBytes = 2_500_000
    /// Parsing costs about 10 µs per line-sized block, so this bounds it to well under a second.
    static let maxInputLines = 50_000
    private static let allowedSchemes: Set<String> = ["http", "https", "mailto"]

    public static func parse(_ markdown: String) -> [MDBlock] {
        let (input, cut) = clip(markdown)
        let options = AttributedString.MarkdownParsingOptions(
            interpretedSyntax: .full,
            failurePolicy: .returnPartiallyParsedIfPossible
        )
        guard let parsed = try? AttributedString(markdown: input, options: options) else {
            return cut ? [.paragraph(AttributedString("…"))] : []
        }

        var blocks: [MDBlock] = []
        var open: Group?
        var overflow = cut
        func flush() { if let group = open { blocks.append(group.block) }; open = nil }

        for run in parsed.runs {
            let (key, kind) = classify(run.presentationIntent)
            if open == nil || open!.key != key {
                flush()
                if blocks.count == maxBlocks { overflow = true; break }
                open = Group(key: key, kind: kind)
            }
            open!.append(sanitized(run, in: parsed), cell: cellID(run.presentationIntent))
        }
        flush()
        if overflow { blocks.append(.paragraph(AttributedString("…"))) }
        return blocks
    }

    // MARK: - Input cap

    /// Cuts `text` at `maxInputBytes` (on a scalar boundary) and at `maxInputLines` lines.
    private static func clip(_ text: String) -> (String, Bool) {
        let utf8 = text.utf8
        var limit = utf8.endIndex
        if utf8.count > maxInputBytes { limit = utf8.index(utf8.startIndex, offsetBy: maxInputBytes) }
        var lines = 0
        var i = utf8.startIndex
        while i < limit {
            if utf8[i] == 0x0A {
                lines += 1
                if lines >= maxInputLines { limit = i; break }
            }
            i = utf8.index(after: i)
        }
        guard limit < utf8.endIndex else { return (text, false) }
        return (String(text.unicodeScalars[..<limit]), true) // rounds down to a scalar boundary
    }

    // MARK: - Blocks

    private enum Kind {
        case heading(Int), paragraph, code, listItem(depth: Int, ordinal: Int?), quote, rule, row
    }

    private struct Group {
        let key: Int?
        let kind: Kind
        var text = AttributedString()
        var lastCell: Int?

        init(key: Int?, kind: Kind) {
            self.key = key
            self.kind = kind
        }

        mutating func append(_ piece: AttributedString, cell: Int?) {
            if case .row = kind, let last = lastCell, let cell, last != cell {
                text.append(AttributedString(" | "))
            }
            lastCell = cell
            text.append(piece)
        }

        var block: MDBlock {
            switch kind {
            case .heading(let level): return .heading(level: level, text)
            case .paragraph, .row:
                // Raw HTML blocks arrive without a block intent and end in a newline.
                var trimmed = text
                while trimmed.characters.last == "\n" { trimmed.characters.removeLast() }
                return .paragraph(trimmed)
            case .code:
                var code = String(text.characters)
                if code.hasSuffix("\n") { code.removeLast() }
                return .code(code)
            case .listItem(let depth, let ordinal): return .listItem(depth: depth, ordinal: ordinal, text)
            case .quote: return .quote(text)
            case .rule: return .rule
            }
        }
    }

    /// The block identity (runs with the same key are one block) and block kind for a run's intent.
    private static func classify(_ intent: PresentationIntent?) -> (Int?, Kind) {
        guard let components = intent?.components, let leaf = components.first else { return (nil, .paragraph) }
        switch leaf.kind {
        case .header(let level): return (leaf.identity, .heading(min(max(level, 1), 6)))
        case .codeBlock: return (leaf.identity, .code)
        case .thematicBreak: return (leaf.identity, .rule)
        case .tableCell:
            // A table row is one paragraph; its cells are joined by " | ".
            return (components.dropFirst().first?.identity ?? leaf.identity, .row)
        default: break
        }
        if let item = components.firstIndex(where: { if case .listItem = $0.kind { true } else { false } }) {
            var ordinal: Int?
            if case .listItem(let n) = components[item].kind,
               item + 1 < components.count, case .orderedList = components[item + 1].kind { ordinal = n }
            let depth = components.reduce(0) { count, c in
                switch c.kind {
                case .orderedList, .unorderedList: count + 1
                default: count
                }
            }
            return (leaf.identity, .listItem(depth: min(depth, maxListDepth), ordinal: ordinal))
        }
        if components.contains(where: { if case .blockQuote = $0.kind { true } else { false } }) {
            return (leaf.identity, .quote)
        }
        return (leaf.identity, .paragraph)
    }

    private static func cellID(_ intent: PresentationIntent?) -> Int? {
        guard let leaf = intent?.components.first, case .tableCell = leaf.kind else { return nil }
        return leaf.identity
    }

    // MARK: - Inline safety

    private static let allowedInline: InlinePresentationIntent = [
        .emphasized, .stronglyEmphasized, .code, .strikethrough, .softBreak, .lineBreak,
    ]

    /// One run's text with only whitelisted attributes: inline styling and an allowed link. Everything else
    /// (image URL, block intent, raw-HTML markers, list delimiters) is dropped; image alt text stays.
    private static func sanitized(_ run: AttributedString.Runs.Run, in text: AttributedString) -> AttributedString {
        var piece = AttributedString(String(text[run.range].characters))
        if run.imageURL != nil, piece.characters.allSatisfy({ $0 == "\u{FFFC}" }) { return AttributedString() } // empty alt
        if let inline = run.inlinePresentationIntent?.intersection(allowedInline), !inline.isEmpty {
            piece.inlinePresentationIntent = inline
        }
        if let link = run.link, allowedSchemes.contains(link.scheme?.lowercased() ?? "") { piece.link = link }
        return piece
    }
}
