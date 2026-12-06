import Foundation
import FurrowlyKit
import SwiftUI

/// Draws one already-sanitised block. Links arrive only as http, https or mailto; the reader view decides
/// whether they open.
struct BlockView: View {
    let block: MDBlock

    init(block: MDBlock) {
        self.block = block
    }

    var body: some View {
        switch block {
        case .heading(let level, let text):
            Text(text)
                .font(headingFont(level))
                .textSelection(.enabled)
                .accessibilityAddTraits(.isHeader)
                .frame(maxWidth: .infinity, alignment: .leading)
        case .paragraph(let text):
            Text(text)
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
        case .code(let code):
            ScrollView(.horizontal) {
                Text(verbatim: code)
                    .font(.system(.callout, design: .monospaced))
                    .fixedSize(horizontal: true, vertical: false)
                    .padding(10)
            }
            .background(.quaternary, in: RoundedRectangle(cornerRadius: 6))
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(Text("Code block"))
            .accessibilityValue(Text(verbatim: code))
        case .listItem(let depth, let ordinal, let text):
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(verbatim: ordinal.map { "\($0)." } ?? "•")
                Text(text)
            }
            .padding(.leading, CGFloat(max(0, depth)) * 16)
        case .quote(let text):
            HStack(alignment: .top, spacing: 8) {
                RoundedRectangle(cornerRadius: 1.5)
                    .fill(.secondary)
                    .frame(width: 3)
                Text(text)
                    .textSelection(.enabled)
            }
        case .rule:
            Divider()
        }
    }

    private func headingFont(_ level: Int) -> Font {
        switch level {
        case 1: .title
        case 2: .title2
        case 3: .title3
        default: .headline
        }
    }
}

#Preview("Blocks") {
    ScrollView {
        LazyVStack(alignment: .leading, spacing: 12) {
            ForEach(Array(MarkdownBlocks.parse(ReaderSampleData.page.markdown).enumerated()), id: \.offset) { _, block in
                BlockView(block: block)
            }
        }
        .frame(maxWidth: 720, alignment: .leading)
        .padding(24)
        .frame(maxWidth: .infinity)
    }
    .frame(width: 768, height: 640)
}
