import AppKit
import CoreText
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
        for name in ["InstrumentSans-Variable", "IBMPlexMono-Medium"] {
            guard let url = Bundle.main.url(forResource: name, withExtension: "ttf") else { continue }
            CTFontManagerRegisterFontsForURL(url as CFURL, .process, nil)
        }
    }

    /// Instrument Sans SemiBold, for headings and big numbers.
    static func display(_ size: CGFloat) -> Font {
        .custom("InstrumentSans-Regular_SemiBold", size: size)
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

    @Environment(\.colorScheme) private var scheme

    func body(content: Content) -> some View {
        let shape = RoundedRectangle(cornerRadius: radius, style: .continuous)
        content
            .background {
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
            .overlay {
                shape.strokeBorder(borderColor ?? Nebula.line.opacity(0.82), lineWidth: 1)
            }
            .overlay {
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
    @Environment(\.colorScheme) private var scheme

    var body: some View {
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

/// Press feedback for the primary button.
extension NebulaPrimaryButtonStyle {
    static let pressScale: CGFloat = 0.98
}
