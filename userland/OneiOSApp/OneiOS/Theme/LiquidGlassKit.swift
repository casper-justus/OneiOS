// SPDX-License-Identifier: MIT
// LiquidGlassKit.swift — Apple iOS 26/27 Liquid Glass surface primitives with clean
// `#available(iOS 26.0, *)` + `.ultraThinMaterial` fallback for older Xcode/iOS SDKs.

import SwiftUI

/// Tabs in the floating Liquid Glass navigation pill bar.
public enum OneiOSTab: String, CaseIterable, Identifiable, Sendable {
    case overview
    case thermals
    case island
    case logs

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .overview: return "Overview"
        case .thermals: return "Thermals"
        case .island: return "Island"
        case .logs: return "Logs"
        }
    }

    public var symbolName: String {
        switch self {
        case .overview: return "gauge.with.dots.needle.67percent"
        case .thermals: return "chart.xyaxis.line"
        case .island: return "capsule.tophalf.filled"
        case .logs: return "terminal.fill"
        }
    }
}

/// Container that activates Apple's `GlassEffectContainer` on Xcode 26/27 + iOS 26+
/// so sibling glass cards and pills morph smoothly with unified specular refraction.
public struct LiquidGlassGroup<Content: View>: View {
    private let spacing: CGFloat
    private let content: Content

    public init(spacing: CGFloat = 14, @ViewBuilder content: () -> Content) {
        self.spacing = spacing
        self.content = content()
    }

    public var body: some View {
        #if compiler(>=6.2)
        if #available(iOS 26.0, *) {
            GlassEffectContainer(spacing: spacing) {
                content
            }
        } else {
            content
        }
        #else
        content
        #endif
    }
}

/// Reusable Liquid Glass surface modifier with optional tint, interactivity, and morph ID.
public struct LiquidGlassSurfaceModifier<S: InsettableShape>: ViewModifier {
    let shape: S
    let tint: Color?
    let interactive: Bool
    let morphID: String?
    let namespace: Namespace.ID?

    @Environment(\.colorScheme) private var colorScheme

    public func body(content: Content) -> some View {
        #if compiler(>=6.2)
        if #available(iOS 26.0, *) {
            applyModernGlass(to: content)
        } else {
            applyFallbackMaterial(to: content)
        }
        #else
        applyFallbackMaterial(to: content)
        #endif
    }

    #if compiler(>=6.2)
    @available(iOS 26.0, *)
    @ViewBuilder
    private func applyModernGlass(to content: Content) -> some View {
        let baseGlass: Glass = {
            var g = Glass.regular
            if let tint {
                g = g.tint(tint.opacity(0.18))
            }
            if interactive {
                g = g.interactive()
            }
            return g
        }()

        if let morphID, let namespace {
            content
                .glassEffect(baseGlass, in: shape)
                .glassEffectID(morphID, in: namespace)
        } else {
            content
                .glassEffect(baseGlass, in: shape)
        }
    }
    #endif

    @ViewBuilder
    private func applyFallbackMaterial(to content: Content) -> some View {
        content
            .background {
                ZStack {
                    shape.fill(.ultraThinMaterial)
                    if let tint {
                        shape.fill(tint.opacity(colorScheme == .dark ? 0.14 : 0.10))
                    }
                    shape.strokeBorder(
                        LinearGradient(
                            colors: [
                                Color.white.opacity(colorScheme == .dark ? 0.30 : 0.72),
                                Color.white.opacity(colorScheme == .dark ? 0.08 : 0.24)
                            ],
                            startPoint: .topLeading,
                            endPoint: .bottomTrailing
                        ),
                        lineWidth: 0.85
                    )
                }
            }
            .shadow(
                color: Color.black.opacity(colorScheme == .dark ? 0.30 : 0.08),
                radius: 14,
                x: 0,
                y: 8
            )
    }
}

public extension View {
    func oneiosGlassCard(
        cornerRadius: CGFloat = 24,
        tint: Color? = nil,
        interactive: Bool = false,
        morphID: String? = nil,
        namespace: Namespace.ID? = nil
    ) -> some View {
        modifier(
            LiquidGlassSurfaceModifier(
                shape: RoundedRectangle(cornerRadius: cornerRadius, style: .continuous),
                tint: tint,
                interactive: interactive,
                morphID: morphID,
                namespace: namespace
            )
        )
    }

    func oneiosGlassCapsule(
        tint: Color? = nil,
        interactive: Bool = false,
        morphID: String? = nil,
        namespace: Namespace.ID? = nil
    ) -> some View {
        modifier(
            LiquidGlassSurfaceModifier(
                shape: Capsule(),
                tint: tint,
                interactive: interactive,
                morphID: morphID,
                namespace: namespace
            )
        )
    }
}

/// Adaptive ambient backdrop designed to give Liquid Glass surfaces rich depth in Dark & Light modes.
public struct LiquidGlassBackdrop: View {
    @Environment(\.colorScheme) private var colorScheme

    public init() {}

    public var body: some View {
        ZStack {
            LinearGradient(
                colors: colorScheme == .dark
                    ? [
                        Color(red: 0.04, green: 0.06, blue: 0.11),
                        Color(red: 0.06, green: 0.09, blue: 0.16),
                        Color(red: 0.04, green: 0.05, blue: 0.09)
                    ]
                    : [
                        Color(red: 0.90, green: 0.94, blue: 0.99),
                        Color(red: 0.94, green: 0.96, blue: 1.00),
                        Color(red: 0.89, green: 0.93, blue: 0.98)
                    ],
                startPoint: .topLeading,
                endPoint: .bottomTrailing
            )

            Circle()
                .fill(Color.cyan.opacity(colorScheme == .dark ? 0.18 : 0.22))
                .frame(width: 320, height: 320)
                .blur(radius: 90)
                .offset(x: -120, y: -260)

            Circle()
                .fill(Color.indigo.opacity(colorScheme == .dark ? 0.22 : 0.16))
                .frame(width: 340, height: 340)
                .blur(radius: 100)
                .offset(x: 140, y: 120)

            Circle()
                .fill(Color.teal.opacity(colorScheme == .dark ? 0.14 : 0.14))
                .frame(width: 280, height: 280)
                .blur(radius: 85)
                .offset(x: -90, y: 310)
        }
        .ignoresSafeArea()
    }
}

/// Floating Liquid Glass tab bar with spring morphing across the four OneiOS sections.
public struct LiquidGlassTabBar: View {
    @Binding var selection: OneiOSTab
    @Namespace private var tabNamespace

    public init(selection: Binding<OneiOSTab>) {
        self._selection = selection
    }

    public var body: some View {
        LiquidGlassGroup(spacing: 8) {
            HStack(spacing: 6) {
                ForEach(OneiOSTab.allCases) { tab in
                    let isSelected = (selection == tab)
                    Button {
                        withAnimation(.spring(response: 0.34, dampingFraction: 0.78)) {
                            selection = tab
                        }
                    } label: {
                        VStack(spacing: 3) {
                            Image(systemName: tab.symbolName)
                                .font(.system(size: 16, weight: isSelected ? .semibold : .medium))
                                .symbolRenderingMode(.hierarchical)
                            Text(tab.title)
                                .font(.system(size: 10.5, weight: isSelected ? .semibold : .medium, design: .rounded))
                        }
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 9)
                        .padding(.horizontal, 6)
                        .foregroundStyle(isSelected ? Color.accentColor : Color.primary.opacity(0.75))
                        .background {
                            if isSelected {
                                Capsule()
                                    .fill(Color.accentColor.opacity(0.16))
                                    .matchedGeometryEffect(id: "active-tab-pill", in: tabNamespace)
                            }
                        }
                    }
                    .buttonStyle(.plain)
                    .oneiosGlassCapsule(
                        tint: isSelected ? Color.accentColor : nil,
                        interactive: true,
                        morphID: isSelected ? "tab-selected" : "tab-\(tab.rawValue)",
                        namespace: tabNamespace
                    )
                }
            }
            .padding(6)
            .oneiosGlassCapsule(tint: nil, interactive: false)
        }
        .padding(.horizontal, 16)
        .padding(.bottom, 6)
    }
}

/// Color mappings for thermal levels and hardware bridge health.
public extension ThermalLevel {
    var tintColor: Color {
        switch self {
        case .nominal: return .green
        case .fair: return .yellow
        case .serious: return .orange
        case .critical: return .red
        }
    }
}

public extension BridgeHealth {
    var tintColor: Color {
        switch self {
        case .online: return .green
        case .standby: return .cyan
        case .degraded: return .orange
        case .offline: return .red
        case .unavailable: return .secondary
        }
    }
}

public extension LogSeverity {
    var tintColor: Color {
        switch self {
        case .debug: return .secondary
        case .info: return .cyan
        case .warn: return .orange
        case .error: return .red
        }
    }
}

/// Circular metric ring used for live FPS & VRR display.
public struct MetricRingView: View {
    let progress: Double
    let tint: Color
    let primaryText: String
    let secondaryText: String

    public init(progress: Double, tint: Color, primaryText: String, secondaryText: String) {
        self.progress = min(max(progress, 0), 1)
        self.tint = tint
        self.primaryText = primaryText
        self.secondaryText = secondaryText
    }

    public var body: some View {
        ZStack {
            Circle()
                .stroke(tint.opacity(0.18), lineWidth: 8)
            Circle()
                .trim(from: 0, to: progress)
                .stroke(
                    AngularGradient(
                        colors: [tint.opacity(0.55), tint, tint.opacity(0.85)],
                        center: .center
                    ),
                    style: StrokeStyle(lineWidth: 8, lineCap: .round)
                )
                .rotationEffect(.degrees(-90))
                .animation(.easeOut(duration: 0.35), value: progress)

            VStack(spacing: 1) {
                Text(primaryText)
                    .font(.system(size: 20, weight: .bold, design: .rounded))
                    .monospacedDigit()
                Text(secondaryText)
                    .font(.system(size: 10, weight: .semibold, design: .rounded))
                    .foregroundStyle(.secondary)
            }
        }
        .frame(width: 78, height: 78)
    }
}

/// Lightweight inline sparkline for Overview cards.
public struct InlineSparkline: View {
    let values: [Double]
    let minValue: Double
    let maxValue: Double
    let tint: Color

    public init(values: [Double], minValue: Double, maxValue: Double, tint: Color) {
        self.values = values
        self.minValue = minValue
        self.maxValue = maxValue
        self.tint = tint
    }

    public var body: some View {
        GeometryReader { geo in
            let points = normalizedPoints(in: geo.size)
            if points.count >= 2 {
                ZStack {
                    Path { path in
                        path.move(to: CGPoint(x: points[0].x, y: geo.size.height))
                        for pt in points {
                            path.addLine(to: pt)
                        }
                        if let last = points.last {
                            path.addLine(to: CGPoint(x: last.x, y: geo.size.height))
                        }
                        path.closeSubpath()
                    }
                    .fill(
                        LinearGradient(
                            colors: [tint.opacity(0.28), tint.opacity(0.02)],
                            startPoint: .top,
                            endPoint: .bottom
                        )
                    )

                    Path { path in
                        path.move(to: points[0])
                        for pt in points.dropFirst() {
                            path.addLine(to: pt)
                        }
                    }
                    .stroke(tint, style: StrokeStyle(lineWidth: 2, lineCap: .round, lineJoin: .round))
                }
            }
        }
    }

    private func normalizedPoints(in size: CGSize) -> [CGPoint] {
        guard values.count >= 2 else { return [] }
        let span = max(maxValue - minValue, 0.001)
        let stepX = size.width / CGFloat(values.count - 1)
        return values.enumerated().map { idx, v in
            let clamped = min(max((v - minValue) / span, 0), 1)
            let x = CGFloat(idx) * stepX
            let y = size.height * (1.0 - CGFloat(clamped))
            return CGPoint(x: x, y: y)
        }
    }
}
