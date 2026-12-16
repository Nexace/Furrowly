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
                .foregroundStyle(Nebula.text)
                .padding(.top, 6)
                .textSelection(.enabled)
                .accessibilityAddTraits(.isHeader)
                .frame(maxWidth: .infinity, alignment: .leading)
        case .paragraph(let text):
            Text(text)
                .font(Nebula.body(16, .regular))
                .foregroundStyle(Nebula.text)
                .lineSpacing(4)
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
        case .code(let code):
            ScrollView(.horizontal) {
                Text(verbatim: code)
                    .font(Nebula.mono(13))
                    .foregroundStyle(Nebula.text)
                    .fixedSize(horizontal: true, vertical: false)
                    .padding(12)
            }
            .background(Nebula.chrome.opacity(0.7), in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(Text("Code block"))
            .accessibilityValue(Text(verbatim: code))
        case .listItem(let depth, let ordinal, let text):
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(verbatim: ordinal.map { "\($0)." } ?? "•")
                    .foregroundStyle(Nebula.mutedStrong)
                Text(text)
            }
            .font(Nebula.body(16, .regular))
            .foregroundStyle(Nebula.text)
            .padding(.leading, CGFloat(max(0, depth)) * 16)
        case .quote(let text):
            HStack(alignment: .top, spacing: 12) {
                // A 3 pt rule: with a 12 pt radius it reads as a capsule.
                RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
                    .fill(Nebula.mutedStrong)
                    .frame(width: 3)
                Text(text)
                    .font(Nebula.body(16, .regular))
                    .foregroundStyle(Nebula.text)
                    .textSelection(.enabled)
            }
            .padding(16)
            .background(Nebula.tint, in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
        case .rule:
            Divider().overlay(Nebula.line)
        }
    }

    private func headingFont(_ level: Int) -> Font {
        switch level {
        case 1: Nebula.display(30)
        case 2: Nebula.display(22)
        case 3: Nebula.display(18)
        default: Nebula.display(16)
        }
    }
}

#if DEBUG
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
#endif
