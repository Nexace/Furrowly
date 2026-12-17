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
    /// Longest text of one block, in unicode scalars; the rest is cut and the block ends in "…".
    static let maxBlockChars = 20_000
    static let maxCodeChars = 100_000
    /// Pieces handed to the system parser: about `pieceBytes`, never more than `maxPieceBytes`.
    static let pieceBytes = 64_000
    static let maxPieceBytes = 100_000
    /// Budgets for the whole page: runs walked and text kept across all blocks.
    static let maxRuns = 50_000
    static let maxTotalChars = 1_000_000
    private static let allowedSchemes: Set<String> = ["http", "https", "mailto"]

    public static func parse(_ markdown: String) -> [MDBlock] {
        let (input, cut) = clip(markdown)
        var blocks: [MDBlock] = []
        var overflow = cut
        var runs = 0
        var total = 0

        // Foundation's parser costs 10 to 25 µs per block or inline run and cannot be interrupted, so the page
        // goes in pieces and parsing stops as soon as a budget is spent.
        var start = input.startIndex
        pieces: while start < input.endIndex {
            let (end, hardCut) = pieceEnd(input, from: start)
            let piece = String(input[start..<end])
            start = end
            guard let parsed = parseChunk(piece) else {
                // Plain-text fallback: the piece as one capped paragraph.
                let plain = String(piece.unicodeScalars.prefix(maxBlockChars))
                if !plain.isEmpty { blocks.append(.paragraph(AttributedString(plain))) }
                overflow = true
                break
            }

            var open: Group?
            func flush() { if let group = open { blocks.append(group.block) }; open = nil }
            for run in parsed.runs {
                // A superseded load cancels its task; stop walking and let the caller drop the result.
                if Task.isCancelled { return blocks }
                runs += 1
                if runs > maxRuns || total > maxTotalChars { overflow = true; flush(); break pieces }
                let (key, kind) = classify(run.presentationIntent)
                if open == nil || open!.key != key {
                    flush()
                    if blocks.count == maxBlocks { overflow = true; break pieces }
                    open = Group(key: key, kind: kind)
                }
                total += open!.append(sanitized(run, in: parsed), cell: cellID(run.presentationIntent))
            }
            flush()
            if hardCut { overflow = true; break }
        }
        if overflow { blocks.append(.paragraph(AttributedString("…"))) }
        return blocks
    }

    private static func parseChunk(_ text: String) -> AttributedString? {
        let options = AttributedString.MarkdownParsingOptions(
            interpretedSyntax: .full,
            failurePolicy: .returnPartiallyParsedIfPossible
        )
        return try? AttributedString(markdown: text, options: options)
    }

    /// Where the piece starting at `start` ends: after the first blank line outside a code fence once it holds
    /// `pieceBytes`. With no such break within `maxPieceBytes` it is cut there and `hardCut` is true.
    private static func pieceEnd(_ text: String, from start: String.Index) -> (String.Index, hardCut: Bool) {
        let utf8 = text.utf8
        var i = start
        var lineStart = start
        var inFence = false
        while i < utf8.endIndex {
            let byte = utf8[i]
            i = utf8.index(after: i)
            if byte == 0x0A {
                let line = utf8[lineStart..<i].drop(while: { $0 == 0x20 }).prefix(3)
                if line.elementsEqual("```".utf8) || line.elementsEqual("~~~".utf8) { inFence.toggle() }
                let blank = utf8[lineStart..<i].allSatisfy { $0 == 0x20 || $0 == 0x09 || $0 == 0x0A || $0 == 0x0D }
                lineStart = i
                if blank, !inFence, utf8.distance(from: start, to: i) >= pieceBytes { return (i, false) }
            }
            if utf8.distance(from: start, to: i) >= maxPieceBytes {
                return (i, true) // slicing a String rounds down to a scalar boundary
            }
        }
        return (text.endIndex, false)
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
        var size = 0
        var clipped = false
        let cap: Int

        init(key: Int?, kind: Kind) {
            self.key = key
            self.kind = kind
            if case .code = kind { cap = MarkdownBlocks.maxCodeChars } else { cap = MarkdownBlocks.maxBlockChars }
        }

        /// Adds a run's text, cut at the block cap. Returns the scalars kept.
        mutating func append(_ piece: AttributedString, cell: Int?) -> Int {
            var piece = piece
            if case .row = kind, let last = lastCell, let cell, last != cell {
                piece = AttributedString(" | ") + piece
            }
            lastCell = cell
            let room = cap - size
            guard room > 0 else { clipped = true; return 0 }
            let scalars = piece.unicodeScalars
            if scalars.count > room {
                let end = scalars.index(scalars.startIndex, offsetBy: room)
                piece = AttributedString(piece[piece.startIndex..<end])
                clipped = true
            }
            let kept = min(scalars.count, room)
            size += kept
            text.append(piece)
            return kept
        }

        var block: MDBlock {
            switch kind {
            case .heading(let level): return .heading(level: level, clipped ? text + AttributedString("…") : text)
            case .paragraph, .row:
                // Raw HTML blocks arrive without a block intent and end in a newline.
                var trimmed = text
                while trimmed.characters.last == "\n" { trimmed.characters.removeLast() }
                return .paragraph(clipped ? trimmed + AttributedString("…") : trimmed)
            case .code:
                var code = String(text.characters)
                if code.hasSuffix("\n") { code.removeLast() }
                return .code(clipped ? code + "…" : code)
            case .listItem(let depth, let ordinal): return .listItem(depth: depth, ordinal: ordinal, clipped ? text + AttributedString("…") : text)
            case .quote: return .quote(clipped ? text + AttributedString("…") : text)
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
