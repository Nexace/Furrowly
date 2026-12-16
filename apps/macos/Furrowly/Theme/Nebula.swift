import AppKit
import CoreText
import Observation
import SwiftUI

/// The Nebula design tokens for the macOS app: colours for light and dark, fonts, glass surfaces and
/// the Jupiter (light) and JupiterDark (dark) backdrops.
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

    // WCAG contrast, light ivory/card F8F4EA and tint F1E6D4; dark card 283037, bg 1B2127 and tint 444A52:
    // Old accent C5522C: 4.14:1 ivory, 3.68:1 tint; E35F33: 3.79:1 card, 2.54:1 tint (small text fails).
    // accentText A8431F: 5.48:1 ivory/card, 4.88:1 tint; FFAB8A: 7.30:1 card, 8.85:1 bg, 4.88:1 tint.
    // FF8A5C was considered but only reaches 3.85:1 on dark tint, the pill fill.
    // muted 6A6157: 5.53:1 ivory, 4.92:1 tint; B3AA9C: 5.83:1 card, 7.07:1 bg, 3.90:1 tint (fails).
    // mutedStrong 4E473E: 8.33:1 ivory, 7.41:1 tint; C9C1B3: 7.50:1 card, 5.01:1 tint (passes).
    // green 166652: 6.26:1 ivory, 5.57:1 tint; 7AD9B7: 7.93:1 card, 5.30:1 tint (passes).
    // dangerText 9E2B1F: 6.78:1 ivory, 6.03:1 tint; old FF9A8A: 4.36:1 tint (fails);
    // FFA99A: 7.27:1 card, 8.81:1 bg, 4.85:1 tint.
    // Key-field placeholder (muted on solid chrome): 5.53:1 light, 5.83:1 dark.
    // Disabled primary: mutedStrong on line E9DBC5 6.71:1 light, on 3A4048 5.86:1 dark (label never dims below this).
    // Scope selected outline and label: accentText 4.88:1 on tint both densities (was accent, 2.54:1 dark).
    // Hero subtitle (mutedStrong over the Jupiter backdrop under the hero): worst sampled 3.43:1 at veil 0.12,
    // 4.15:1 at 0.28, 4.50:1 at 0.36, so the light hero veil is 0.40.
    // Flat cards clamp opacity to >=0.78 light, >=0.88 dark. Blends over white/tint or black/tint
    // remain >=5.3:1 for accentText and mutedStrong in both densities. Increase Contrast strengthens
    // only the GlassSurface border, leaving fills and text unchanged, so these ratios still apply.
    static let bg = dynamic(light: 0xF8F4EA, dark: 0x1B2127)
    static let surface = dynamic(light: 0xF8F4EA, dark: 0x283037)
    static let line = dynamic(light: 0xE9DBC5, dark: 0x3A4048)
    static let chrome = dynamic(light: 0xF8F4EA, dark: 0x283037)
    static let text = dynamic(light: 0x283037, dark: 0xF8F4EA)
    static let muted = dynamic(light: 0x6A6157, dark: 0xB3AA9C)
    /// Muted text under 14 pt: a step darker than `muted` so small text reads at 4.5:1 on the glass.
    static let mutedStrong = dynamic(light: 0x4E473E, dark: 0xC9C1B3)
    static let accent = dynamic(light: 0xC5522C, dark: 0xE35F33)
    /// Small text and text links only; use accent for fills, borders, icons and large (>=24 pt) text.
    static let accentText = dynamic(light: 0xA8431F, dark: 0xFFAB8A)
    static let tint = dynamic(light: 0xF1E6D4, dark: 0x444A52)
    static let green = dynamic(light: 0x166652, dark: 0x7AD9B7)
    static let action = dynamic(light: 0xC5522C, dark: 0xE35F33)
    /// White on light clay (4.6:1); dark slate on the lit dark orange (4.6:1), since white fails there (3.5:1).
    static let onAction = dynamic(light: 0xFFFFFF, dark: 0x1B2127)
    static let dangerText = dynamic(light: 0x9E2B1F, dark: 0xFFA99A)

    // MARK: type

    static func registerFonts() {
        for name in ["InstrumentSans-Variable", "IBMPlexMono-Medium"] {
            guard let url = Bundle.main.url(forResource: name, withExtension: "ttf") else { continue }
            CTFontManagerRegisterFontsForURL(url as CFURL, .process, nil)
        }
    }

    /// Instrument Sans Bold above 37pt, SemiBold below, for headings and big numbers.
    /// Falls back to the system font if the face is missing. PostScript names checked in the font file.
    static func display(_ size: CGFloat) -> Font {
        let bold = size >= 37
        let face = bold ? "InstrumentSans-Regular_Bold" : "InstrumentSans-Regular_SemiBold"
        if NSFont(name: face, size: size) != nil { return .custom(face, size: size) }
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
    static let radius20: CGFloat = 20
    static let radius24: CGFloat = 24

    // MARK: density

    /// Hero (the search start) keeps the backdrop vivid; dense (results, other screens) quiets it for reading.
    enum Density: Sendable {
        case hero, dense
    }
}

private struct NebulaDensityKey: EnvironmentKey {
    static let defaultValue: Nebula.Density = .dense
}

extension EnvironmentValues {
    /// How much the backdrop is veiled. Set per route by `MainWindow`; `NebulaBackground` reads it.
    var nebulaDensity: Nebula.Density {
        get { self[NebulaDensityKey.self] }
        set { self[NebulaDensityKey.self] = newValue }
    }
}

// MARK: - glass

/// `flat`: a near-opaque card with a hairline edge, for reading. `frosted`: blurred glass, used only for the search hero.
enum NebulaGlass: Sendable {
    case flat, frosted
}

/// A Nebula card: a tinted fill (flat or frosted), a hairline edge and a soft shadow. Raised cards lift further.
private struct GlassSurface: ViewModifier {
    let radius: CGFloat
    let fill: Double
    let raised: Bool
    let style: NebulaGlass
    let borderColor: Color?
    /// Previews force a variant here; the live app leaves them nil and reads the system setting.
    var forceReduceTransparency: Bool?
    var forceIncreasedContrast: Bool?

    @Environment(\.colorScheme) private var scheme
    @Environment(\.accessibilityReduceTransparency) private var systemReduceTransparency
    @Environment(\.colorSchemeContrast) private var systemContrast

    func body(content: Content) -> some View {
        let shape = RoundedRectangle(cornerRadius: radius, style: .continuous)
        let dark = scheme == .dark
        let reduceTransparency = forceReduceTransparency ?? systemReduceTransparency
        let increased = forceIncreasedContrast ?? (systemContrast == .increased)
        // Flat cards are nearly solid; the clamp keeps the backdrop from showing through the text.
        let flatOpacity = dark ? min(max(fill, 0.88), 0.92) : min(max(fill, 0.78), 0.92)
        let frosted = style == .frosted && !reduceTransparency
        content
            .background {
                if reduceTransparency {
                    shape.fill(Nebula.surface)
                } else if frosted {
                    shape
                        .fill(dark ? .regularMaterial : .ultraThinMaterial)
                        .overlay(shape.fill(Nebula.surface.opacity(dark ? fill * 0.42 : fill)))
                        .overlay(
                            shape.fill(
                                LinearGradient(
                                    colors: [.white.opacity(dark ? 0.16 : 0.28), .white.opacity(0.02)],
                                    startPoint: .top,
                                    endPoint: .bottom
                                )
                            )
                        )
                } else {
                    shape.fill(Nebula.surface.opacity(flatOpacity))
                }
            }
            .overlay {
                // An explicit border (hover, selected) keeps its accent; only the default line gets stronger.
                if let borderColor {
                    shape.strokeBorder(borderColor, lineWidth: 1)
                } else if increased {
                    shape.strokeBorder(Nebula.text.opacity(0.75), lineWidth: 1)
                } else if dark {
                    shape.strokeBorder(.white.opacity(0.08), lineWidth: 1)
                } else {
                    shape.strokeBorder(Nebula.line, lineWidth: 1)
                }
            }
            .overlay {
                // The frosted card's top highlight: the light catches the upper edge.
                if frosted {
                    shape
                        .inset(by: 1)
                        .strokeBorder(
                            LinearGradient(
                                colors: [.white.opacity(dark ? 0.18 : 0.9), .clear],
                                startPoint: .top,
                                endPoint: .center
                            ),
                            lineWidth: 1
                        )
                        .allowsHitTesting(false)
                }
            }
            // Dark frosted glass glows faintly so it reads against the dark backdrop.
            .shadow(color: .white.opacity(frosted && dark ? 0.06 : 0), radius: 12)
            .shadow(color: .black.opacity(raised ? 0.12 : 0.06), radius: raised ? 16 : 2, y: raised ? 8 : 1)
            .shadow(color: .black.opacity(raised ? 0.05 : 0), radius: 2, y: 2)
    }
}

extension View {
    /// A Nebula card. `style: .frosted` is for the search hero only; everything else stays `.flat`.
    func nebulaGlass(
        radius: CGFloat = Nebula.radius16,
        fill: Double = 0.6,
        raised: Bool = false,
        style: NebulaGlass = .flat,
        border: Color? = nil
    ) -> some View {
        modifier(GlassSurface(radius: radius, fill: fill, raised: raised, style: style, borderColor: border))
    }
}

// MARK: - backdrop

/// The window backdrop: Jupiter in light mode, JupiterDark in dark mode, veiled by the density the route asks for.
struct NebulaBackground: View {
    /// Previews force the variant here; the live app leaves it nil.
    var forceReduceTransparency: Bool?

    @Environment(\.colorScheme) private var scheme
    @Environment(\.accessibilityReduceTransparency) private var systemReduceTransparency
    @Environment(\.nebulaDensity) private var density

    /// How much of the palette veils the image: hero keeps it vivid, dense quiets it behind reading.
    private var veil: Double {
        switch (density, scheme == .dark) {
        case (.hero, false): 0.40
        case (.hero, true): 0.18
        case (.dense, false): 0.38
        case (.dense, true): 0.55
        }
    }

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
                // Crossfades when the density changes; Reduce Motion makes the change instant.
                Nebula.bg.opacity(veil).nebulaMotion(veil, Nebula.Motion.slow)
            }
        }
        .ignoresSafeArea()
        .accessibilityHidden(true)
    }
}

// MARK: - controls

/// The primary orange-red button: 44 pt tall, 12 pt radius by default, white label.
/// Pass `cornerRadius` for a concentric fit inside a pill (pill radius minus the inset).
/// Disabled: a line-coloured fill with a muted label; the label never dims below 4.5:1.
struct NebulaPrimaryButtonStyle: ButtonStyle {
    var cornerRadius: CGFloat = Nebula.radius12
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(Nebula.body(14, .semibold))
            .foregroundStyle(isEnabled ? Nebula.onAction : Nebula.mutedStrong)
            .padding(.horizontal, 16)
            .frame(minHeight: 44)
            .background(
                isEnabled ? Nebula.action.opacity(configuration.isPressed ? 0.85 : 1) : Nebula.line,
                in: RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
            )
            .scaleEffect(configuration.isPressed ? Self.pressScale : 1)
            .nebulaMotion(configuration.isPressed, Nebula.Motion.fast)
    }
}

/// A small status pill: tinted fill, 11 pt semibold label.
struct NebulaPill: View {
    let text: String
    var color: Color = Nebula.accentText
    var fill: Color = Nebula.tint

    var body: some View {
        Text(verbatim: text)
            .font(Nebula.body(11, .semibold))
            .foregroundStyle(color)
            .padding(.horizontal, 7)
            .padding(.vertical, 3)
            .background(fill, in: RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous))
    }
}

/// The monospaced, tracked eyebrow above a heading. Neutral muted; orange is reserved for
/// selected states, primary actions and links.
struct NebulaEyebrow: View {
    let text: String

    var body: some View {
        Text(verbatim: text)
            .font(Nebula.mono(11))
            .tracking(1.35)
            .foregroundStyle(Nebula.mutedStrong)
    }
}

/// The quiet action: white glass, dark text (or `foreground`). Disabled keeps full opacity and switches the label
/// to muted, so it stays readable. Callers add `nebulaFocusRing()`.
struct NebulaQuietButtonStyle: ButtonStyle {
    var foreground: Color = Nebula.text
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(Nebula.body(14, .semibold))
            .foregroundStyle(isEnabled ? foreground : Nebula.mutedStrong)
            .padding(.horizontal, 16)
            .frame(height: 44)
            .nebulaGlass(radius: Nebula.radius12, fill: 0.9)
            .opacity(configuration.isPressed ? 0.7 : 1)
    }
}

/// A small text action for table rows: underlines on hover so the target reads as clickable.
struct NebulaTextAction: View {
    let title: String
    var tint: Color = Nebula.accentText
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
            .padding(.horizontal, 16)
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
        let shape = RoundedRectangle(cornerRadius: Nebula.radius12, style: .continuous)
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
            .nebulaGlass(radius: Nebula.radius24, fill: 0.9, raised: true)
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

/// A 2 pt accentText ring, 2 pt outside the shape, for controls that use `.buttonStyle(.plain)` (no native ring).
/// accentText (not accent) so the ring keeps 3:1 on tint: 4.88:1 tint light and dark, 5.48:1 ivory, 7.30:1 card dark.
/// Buttons are already in the focus chain, so this only observes their focus; it adds no focus stop.
private struct FocusRing: ViewModifier {
    let radius: CGFloat
    @FocusState private var focused: Bool

    func body(content: Content) -> some View {
        content
            .focused($focused)
            .overlay {
                RoundedRectangle(cornerRadius: radius + 4, style: .continuous)
                    .strokeBorder(Nebula.accentText, lineWidth: 2)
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

/// A 2 pt accent-text outline around a text field's container while the field has keyboard focus.
/// Callers pass their own `@FocusState` value, so the ring follows the field, not the container.
private struct FieldFocus: ViewModifier {
    let focused: Bool
    let radius: CGFloat

    func body(content: Content) -> some View {
        content.overlay {
            RoundedRectangle(cornerRadius: radius, style: .continuous)
                .strokeBorder(Nebula.accentText, lineWidth: 2)
                .opacity(focused ? 1 : 0)
                .nebulaMotion(focused, Nebula.Motion.fast)
                .allowsHitTesting(false)
                .accessibilityHidden(true)
        }
    }
}

extension View {
    /// Shows the Nebula field focus outline while the field's `@FocusState` is true.
    func nebulaFieldFocus(_ focused: Bool, radius: CGFloat = Nebula.radius12) -> some View {
        modifier(FieldFocus(focused: focused, radius: radius))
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
                        radius: Nebula.radius16, fill: 0.6, raised: false, style: .flat, borderColor: nil,
                        forceReduceTransparency: reduceTransparency, forceIncreasedContrast: increasedContrast
                    ))
                Button("Scope") {}
                    .buttonStyle(.plain)
                    .padding(.horizontal, 14)
                    .frame(height: 44)
                    .modifier(GlassSurface(
                        radius: Nebula.radius12, fill: 0.85, raised: false, style: .flat, borderColor: nil,
                        forceReduceTransparency: reduceTransparency, forceIncreasedContrast: increasedContrast
                    ))
                    .nebulaFocusRing()
            }
            .padding(24)
        }
        .frame(width: 480, height: 280)
    }
}
