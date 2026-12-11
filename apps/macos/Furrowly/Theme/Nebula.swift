import AppKit
import CoreText
import Observation
import SwiftUI

/// The Nebula design tokens for the macOS app: colours for light and dark, fonts, glass surfaces and
/// the Jupiter (light) and Webb (dark) backdrops. Values come from the Figma variables.
enum Nebula {
    // MARK: colour

    private static func hex(_ value: UInt32, alpha: CGFloat = 1) -> NSColor {
        NSColor(
            srgbRed: CGFloat((value >> 16) & 0xFF) / 255,
            green: CGFloat((value >> 8) & 0xFF) / 255,
            blue: CGFloat(value & 0xFF) / 255,
            alpha: alpha
        )
    }

    private static func dynamic(light: UInt32, dark: UInt32) -> Color {
        Color(nsColor: NSColor(name: nil) { appearance in
            appearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua ? hex(dark) : hex(light)
        })
    }

    static let bg = dynamic(light: 0xE9EDF0, dark: 0x04070D)
    static let surface = dynamic(light: 0xF9FAFB, dark: 0x0B1220)
    static let line = dynamic(light: 0xC8D1D9, dark: 0x233048)
    static let chrome = dynamic(light: 0xE0E5EA, dark: 0x080E1A)
    static let text = dynamic(light: 0x172435, dark: 0xF3F5F9)
    static let muted = dynamic(light: 0x4B5866, dark: 0xA7B3C6)
    /// Muted text under 14 pt: a step darker than `muted` so small text reads at 4.5:1 on the glass.
    static let mutedStrong = dynamic(light: 0x3A4654, dark: 0xC4CEDD)
    static let accent = dynamic(light: 0xA33008, dark: 0xFF7440)
    // Half way between the design's tint (F9E1D5 / 382433) and the surface: a lighter wash.
    static let tint = dynamic(light: 0xF9EDE8, dark: 0x3A2119)
    static let green = dynamic(light: 0x166652, dark: 0x7AD9B7)
    static let action = dynamic(light: 0xBE3A0D, dark: 0xF04E1B)
    static let onAction = Color.white
    static let orange = dynamic(light: 0xA42929, dark: 0xE5484D)
    static let dangerText = dynamic(light: 0xA6311B, dark: 0xFF9A8A)

    // MARK: type

    static func registerFonts() {
        for name in ["BricolageGrotesque-Variable", "InstrumentSans-Variable", "IBMPlexMono-Medium"] {
            guard let url = Bundle.main.url(forResource: name, withExtension: "ttf") else { continue }
            CTFontManagerRegisterFontsForURL(url as CFURL, .process, nil)
        }
    }

    /// Bricolage Grotesque SemiBold (Bold above 37pt) for headings and big numbers.
    /// Falls back to Instrument Sans, then the system font, if a face is missing.
    static func display(_ size: CGFloat) -> Font {
        let bold = size > 37
        let bricolage = bold ? "BricolageGrotesque-96ptExtraBold_Bold" : "BricolageGrotesque-96ptExtraBold_SemiBold"
        if NSFont(name: bricolage, size: size) != nil { return .custom(bricolage, size: size) }
        let instrument = "InstrumentSans-Regular_SemiBold"
        if NSFont(name: instrument, size: size) != nil { return .custom(instrument, size: size) }
        return .system(size: size, weight: bold ? .bold : .semibold)
    }

    /// IBM Plex Mono Medium, for eyebrow labels and URLs.
    static func mono(_ size: CGFloat) -> Font {
        .custom("IBMPlexMono-Medium", size: size)
    }

    static func body(_ size: CGFloat, _ weight: Font.Weight = .medium) -> Font {
        .system(size: size, weight: weight)
    }

    // MARK: motion

    /// The design's motion scale: 150 to 250 ms, ease in and out. Reduce Motion turns it all off.
    enum Motion {
        static let fast = Animation.easeOut(duration: 0.15)
        static let standard = Animation.easeInOut(duration: 0.2)
        static let slow = Animation.easeInOut(duration: 0.25)
        static let entrance = Animation.easeOut(duration: 0.25)
    }

    // MARK: shape

    static let radius12: CGFloat = 12
    static let radius16: CGFloat = 16
    static let radius24: CGFloat = 24
}

// MARK: - glass

/// A frosted surface: the backdrop blurred, a tinted fill, a soft top highlight and a hairline edge.
private struct GlassSurface: ViewModifier {
    let radius: CGFloat
    let fill: Double
    let raised: Bool
    let borderColor: Color?
    /// Previews force a variant here; the live app leaves them nil and reads the system setting.
    var forceReduceTransparency: Bool?
    var forceIncreasedContrast: Bool?

    @Environment(\.colorScheme) private var scheme
    @Environment(\.accessibilityReduceTransparency) private var systemReduceTransparency
    @Environment(\.colorSchemeContrast) private var systemContrast

    func body(content: Content) -> some View {
        let shape = RoundedRectangle(cornerRadius: radius, style: .continuous)
        let reduceTransparency = forceReduceTransparency ?? systemReduceTransparency
        let increased = forceIncreasedContrast ?? (systemContrast == .increased)
        content
            .background {
                if reduceTransparency {
                    shape.fill(Nebula.surface)
                } else {
                    shape
                        .fill(scheme == .dark ? .regularMaterial : .ultraThinMaterial)
                        .overlay(shape.fill(Nebula.surface.opacity(scheme == .dark ? fill * 0.42 : fill)))
                        .overlay(shape.fill(.white.opacity(scheme == .dark ? 0.045 : 0)))
                        .overlay(
                            shape.fill(
                                LinearGradient(
                                    colors: [
                                        .white.opacity(scheme == .dark ? 0.16 : 0.28),
                                        .white.opacity(0.02),
                                    ],
                                    startPoint: .top,
                                    endPoint: .bottom
                                )
                            )
                        )
                }
            }
            .overlay {
                // An explicit border (hover, selected) keeps its accent; only the default line gets stronger.
                if let borderColor {
                    shape.strokeBorder(borderColor, lineWidth: 1)
                } else if increased {
                    shape.strokeBorder(Nebula.text.opacity(0.55), lineWidth: 1.5)
                } else {
                    shape.strokeBorder(Nebula.line.opacity(0.82), lineWidth: 1)
                }
            }
            .overlay {
                if !reduceTransparency {
                    shape
                        .inset(by: 1)
                        .strokeBorder(
                            LinearGradient(
                                colors: [.white.opacity(scheme == .dark ? 0.22 : 0.9), .clear],
                                startPoint: .top,
                                endPoint: .center
                            ),
                            lineWidth: 1
                        )
                        .allowsHitTesting(false)
                }
            }
            .shadow(color: .black.opacity(raised ? 0.10 : 0.05), radius: raised ? 16 : 2, y: raised ? 8 : 1)
            .shadow(color: .black.opacity(raised ? 0.05 : 0.0), radius: 2, y: 2)
    }
}

extension View {
    /// A Nebula glass card.
    func nebulaGlass(
        radius: CGFloat = Nebula.radius16,
        fill: Double = 0.6,
        raised: Bool = false,
        border: Color? = nil
    ) -> some View {
        modifier(GlassSurface(radius: radius, fill: fill, raised: raised, borderColor: border))
    }
}

// MARK: - backdrop

/// The window backdrop: Jupiter in light mode, a darker Jupiter in dark mode, with the soft light pools from the design.
struct NebulaBackground: View {
    /// Previews force the variant here; the live app leaves it nil.
    var forceReduceTransparency: Bool?

    @Environment(\.colorScheme) private var scheme
    @Environment(\.accessibilityReduceTransparency) private var systemReduceTransparency

    var body: some View {
        let reduceTransparency = forceReduceTransparency ?? systemReduceTransparency
        GeometryReader { proxy in
            ZStack {
                Nebula.bg
                Image(scheme == .dark ? "JupiterDark" : "Jupiter")
                    .resizable()
                    .scaledToFill()
                    .frame(width: proxy.size.width, height: proxy.size.height)
                    .clipped()
                    .saturation(scheme == .dark ? 0.9 : 1)
                    .brightness(scheme == .dark ? -0.18 : 0)
                if reduceTransparency {
                    // Keeps the backdrop image but dims it so text on top stays readable without glass.
                    Nebula.bg.opacity(0.35)
                }
                if scheme == .dark {
                    // Pulls the blues toward black-blue while the orange of the nebula stays lit.
                    Nebula.bg.opacity(0.5)
                }
                if scheme == .dark {
                    // The top of the window fades into the dark.
                    LinearGradient(
                        colors: [Nebula.bg.opacity(0.55), Nebula.bg.opacity(0.25), Nebula.bg.opacity(0)],
                        startPoint: .top,
                        endPoint: UnitPoint(x: 0.5, y: 0.5)
                    )
                }
                if scheme == .light {
                    RadialGradient(
                        colors: [.white.opacity(0.66), .white.opacity(0.20), .clear],
                        center: UnitPoint(x: 0.06, y: 0.12),
                        startRadius: 0,
                        endRadius: 470
                    )
                    RadialGradient(
                        colors: [Color(red: 0.77, green: 0.64, blue: 0.53).opacity(0.2), .clear],
                        center: UnitPoint(x: 0.96, y: 0.88),
                        startRadius: 0,
                        endRadius: 360
                    )
                }
            }
        }
        .ignoresSafeArea()
        .accessibilityHidden(true)
    }
}

// MARK: - controls

/// The primary orange-red button: 44 pt tall, 12 pt radius, white label.
struct NebulaPrimaryButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(Nebula.body(14, .semibold))
            .foregroundStyle(Nebula.onAction)
            .padding(.horizontal, 16)
            .frame(minHeight: 44)
            .background(
                Nebula.action.opacity(configuration.isPressed ? 0.85 : 1),
                in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
            )
            .scaleEffect(configuration.isPressed ? Self.pressScale : 1)
            .animation(Nebula.Motion.fast, value: configuration.isPressed)
    }
}

/// A small status pill: tinted fill, 11 pt semibold label.
struct NebulaPill: View {
    let text: String
    var color: Color = Nebula.accent
    var fill: Color = Nebula.tint

    var body: some View {
        Text(verbatim: text)
            .font(Nebula.body(11, .semibold))
            .foregroundStyle(color)
            .padding(.horizontal, 7)
            .padding(.vertical, 3)
            .background(fill, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
    }
}

/// The monospaced, tracked eyebrow above a heading.
struct NebulaEyebrow: View {
    let text: String

    var body: some View {
        Text(verbatim: text)
            .font(Nebula.mono(11))
            .tracking(1.35)
            .foregroundStyle(Nebula.accent)
    }
}

/// The quiet action: white glass, dark text (or `foreground`), dimmed when disabled. Callers add `nebulaFocusRing()`.
struct NebulaQuietButtonStyle: ButtonStyle {
    var foreground: Color = Nebula.text
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(Nebula.body(14, .semibold))
            .foregroundStyle(foreground)
            .padding(.horizontal, 16)
            .frame(height: 44)
            .nebulaGlass(radius: Nebula.radius12, fill: 0.9)
            .opacity(isEnabled ? (configuration.isPressed ? 0.7 : 1) : 0.4)
    }
}

/// A small text action for table rows: underlines on hover so the target reads as clickable.
struct NebulaTextAction: View {
    let title: String
    var tint: Color = Nebula.accent
    let action: () -> Void

    @State private var hovering = false

    var body: some View {
        Button(action: action) {
            Text(verbatim: title)
                .font(Nebula.body(13, .semibold))
                .foregroundStyle(tint)
                .underline(hovering)
        }
        .buttonStyle(.plain)
        .nebulaFocusRing()
        .onHover { hovering = $0 }
    }
}

/// A table row in Nebula chrome: a 46 pt body row, or a 32 pt header band. The caller lays out the cells.
struct NebulaTableRow<Content: View>: View {
    var isHeader = false
    @ViewBuilder let content: Content

    var body: some View {
        HStack(spacing: 12) { content }
            .font(isHeader ? Nebula.body(12, .semibold) : Nebula.body(13, .medium))
            .foregroundStyle(isHeader ? Nebula.mutedStrong : Nebula.text)
            .padding(.horizontal, 15)
            .frame(height: isHeader ? 32 : 46)
            .background(isHeader ? Nebula.chrome.opacity(0.5) : Color.clear)
    }
}

/// A loading placeholder: a rounded bar with a light sweep. Under Reduce Motion it stays still.
struct NebulaSkeleton: View {
    var height: CGFloat = 14

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var sweep = false

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 6, style: .continuous)
        shape.fill(Nebula.line.opacity(0.45))
            .overlay {
                if !reduceMotion {
                    GeometryReader { proxy in
                        LinearGradient(colors: [.clear, .white.opacity(0.35), .clear], startPoint: .leading, endPoint: .trailing)
                            .frame(width: proxy.size.width * 0.6)
                            .offset(x: sweep ? proxy.size.width : -proxy.size.width * 0.6)
                    }
                    .clipShape(shape)
                }
            }
            .frame(height: height)
            .onAppear {
                guard !reduceMotion else { return }
                withAnimation(.linear(duration: 1.4).repeatForever(autoreverses: false)) { sweep = true }
            }
            .accessibilityHidden(true)
    }
}

// MARK: - toast

/// Holds the one line the bottom toast shows. Shown from `MainWindow`; any view can call `show`.
@MainActor
@Observable
final class ToastCenter {
    private(set) var message: String?
    @ObservationIgnored private var dismissTask: Task<Void, Never>?

    func show(_ text: String) {
        guard !text.isEmpty else { return }
        dismissTask?.cancel()
        message = text
        AccessibilityNotification.Announcement(text).post()
        dismissTask = Task {
            try? await Task.sleep(for: .seconds(3))
            guard !Task.isCancelled else { return }
            message = nil
        }
    }
}

/// A small glass capsule. Hidden from VoiceOver because `ToastCenter.show` already announces it.
struct NebulaToast: View {
    let text: String

    var body: some View {
        Text(verbatim: text)
            .font(Nebula.body(13, .semibold))
            .foregroundStyle(Nebula.text)
            .multilineTextAlignment(.center)
            .lineLimit(2)
            .padding(.horizontal, 18)
            .padding(.vertical, 11)
            .nebulaGlass(radius: 22, fill: 0.9, raised: true)
            .allowsHitTesting(false)
            .accessibilityHidden(true)
    }
}

// MARK: - motion

private struct MotionModifier<V: Equatable>: ViewModifier {
    let value: V
    let animation: Animation
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func body(content: Content) -> some View {
        content.animation(reduceMotion ? nil : animation, value: value)
    }
}

/// Fades and lifts a view in when it first appears, after an optional delay.
private struct AppearModifier: ViewModifier {
    let delay: Double
    @State private var shown = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func body(content: Content) -> some View {
        content
            .opacity(shown || reduceMotion ? 1 : 0)
            .offset(y: shown || reduceMotion ? 0 : 8)
            .onAppear {
                guard !shown else { return }
                withAnimation(Nebula.Motion.entrance.delay(delay)) { shown = true }
            }
    }
}

extension View {
    /// Animates changes of `value` on the design's motion scale; a no-op under Reduce Motion.
    func nebulaMotion<V: Equatable>(_ value: V, _ animation: Animation = Nebula.Motion.standard) -> some View {
        modifier(MotionModifier(value: value, animation: animation))
    }

    /// Fades and lifts the view in on first appearance.
    func nebulaAppear(delay: Double = 0) -> some View {
        modifier(AppearModifier(delay: delay))
    }
}

// MARK: - keyboard focus

/// A 2 pt accent ring, 2 pt outside the shape, for controls that use `.buttonStyle(.plain)` (no native ring).
/// Buttons are already in the focus chain, so this only observes their focus; it adds no focus stop.
private struct FocusRing: ViewModifier {
    let radius: CGFloat
    @FocusState private var focused: Bool

    func body(content: Content) -> some View {
        content
            .focused($focused)
            .overlay {
                RoundedRectangle(cornerRadius: radius + 4, style: .continuous)
                    .strokeBorder(Nebula.accent, lineWidth: 2)
                    .padding(-4)
                    .opacity(focused ? 1 : 0)
                    .nebulaMotion(focused, Nebula.Motion.fast)
                    .allowsHitTesting(false)
                    .accessibilityHidden(true)
            }
    }
}

extension View {
    /// Shows the Nebula focus ring while this control has keyboard focus.
    func nebulaFocusRing(radius: CGFloat = Nebula.radius12) -> some View {
        modifier(FocusRing(radius: radius))
    }
}

// MARK: - scroll cue

private let scrollFadeSpace = "nebulaScrollFade"

private struct ViewportHeightKey: PreferenceKey {
    static let defaultValue: CGFloat = 0
    static func reduce(value: inout CGFloat, nextValue: () -> CGFloat) { value = nextValue() }
}

private struct ContentBottomKey: PreferenceKey {
    static let defaultValue: CGFloat = 0
    static func reduce(value: inout CGFloat, nextValue: () -> CGFloat) { value = nextValue() }
}

/// Fades the bottom 24 pt of a ScrollView while more content lies below. Pairs with `nebulaScrollEnd()`
/// on the scroll content, which reports where that content ends. Uses only macOS 14 APIs.
private struct ScrollFade: ViewModifier {
    @State private var viewport: CGFloat = 0
    @State private var contentBottom: CGFloat = 0

    func body(content: Content) -> some View {
        let more = contentBottom > viewport + 1
        content
            .coordinateSpace(name: scrollFadeSpace)
            .background {
                GeometryReader { proxy in
                    Color.clear.preference(key: ViewportHeightKey.self, value: proxy.size.height)
                }
            }
            .onPreferenceChange(ViewportHeightKey.self) { viewport = $0 }
            .onPreferenceChange(ContentBottomKey.self) { contentBottom = $0 }
            .mask {
                VStack(spacing: 0) {
                    Rectangle()
                    LinearGradient(colors: [.black, more ? .clear : .black], startPoint: .top, endPoint: .bottom)
                        .frame(height: 24)
                }
            }
    }
}

private struct ScrollEndReporter: ViewModifier {
    func body(content: Content) -> some View {
        content.background {
            GeometryReader { proxy in
                Color.clear.preference(key: ContentBottomKey.self, value: proxy.frame(in: .named(scrollFadeSpace)).maxY)
            }
        }
    }
}

extension View {
    /// Apply to a main ScrollView: a soft bottom fade while more content lies below. Indicators stay visible.
    func nebulaScrollFade() -> some View {
        modifier(ScrollFade())
    }

    /// Apply to the root of a `nebulaScrollFade()` ScrollView's content.
    func nebulaScrollEnd() -> some View {
        modifier(ScrollEndReporter())
    }
}

/// Press feedback for the primary button.
extension NebulaPrimaryButtonStyle {
    static let pressScale: CGFloat = 0.98
}

#Preview("Reduce Transparency") {
    NebulaVariantPreview(reduceTransparency: true, increasedContrast: false)
}

#Preview("Increased Contrast") {
    NebulaVariantPreview(reduceTransparency: false, increasedContrast: true)
}

/// One glass card, one small muted label and one focused control, for checking the two accessibility variants.
private struct NebulaVariantPreview: View {
    let reduceTransparency: Bool
    let increasedContrast: Bool

    var body: some View {
        ZStack {
            NebulaBackground(forceReduceTransparency: reduceTransparency)
            VStack(alignment: .leading, spacing: 12) {
                Text("Local results are cached on this device.")
                    .font(Nebula.body(13, .regular))
                    .foregroundStyle(Nebula.mutedStrong)
                    .padding(16)
                    .modifier(GlassSurface(
                        radius: Nebula.radius16, fill: 0.6, raised: false, borderColor: nil,
                        forceReduceTransparency: reduceTransparency, forceIncreasedContrast: increasedContrast
                    ))
                Button("Scope") {}
                    .buttonStyle(.plain)
                    .padding(.horizontal, 14)
                    .frame(height: 44)
                    .modifier(GlassSurface(
                        radius: Nebula.radius12, fill: 0.85, raised: false, borderColor: nil,
                        forceReduceTransparency: reduceTransparency, forceIncreasedContrast: increasedContrast
                    ))
                    .nebulaFocusRing()
            }
            .padding(24)
        }
        .frame(width: 480, height: 280)
    }
}
