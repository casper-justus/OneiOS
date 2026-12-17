// SPDX-License-Identifier: MIT
// DynamicIslandView.swift — Dynamic Island & Display controls for Galaxy S24/S25/S26 Ultra:
// live interactive punch-hole preview, Punch Dot / Off / Standard modes persisted to
// /private/var/mobile/Library/Preferences/com.oneios.island.plist + org.oneios.island.changed,
// top-offset and compact-scale sliders, and 120 Hz VRR / AOD / DT2W status readouts.

import SwiftUI

struct DynamicIslandView: View {
    @Bindable var store: TelemetryStore
    @State private var previewExpanded: Bool = false
    @Namespace private var modeNamespace

    private var prefs: DynamicIslandPreferences { store.islandPreferences }
    private var display: DisplayMetrics { store.snapshot.display }

    var body: some View {
        ScrollView {
            LiquidGlassGroup(spacing: 14) {
                VStack(spacing: 14) {
                    interactivePreviewCard
                    geometryTuningCard
                    modeSelectorCard
                    displayCapabilitiesCard
                }
                .padding(.horizontal, 16)
                .padding(.top, 4)
                .padding(.bottom, 24)
            }
        }
        .scrollIndicators(.hidden)
    }

    // MARK: - Live Interactive Punch-Hole & Island Alignment Preview

    private var interactivePreviewCard: some View {
        let geom = prefs.computedGeometry(expanded: previewExpanded)

        return VStack(alignment: .leading, spacing: 12) {
            HStack {
                Label("Ultra Punch-Hole Alignment", systemImage: "iphone.gen3")
                    .font(.system(size: 15, weight: .semibold, design: .rounded))
                Spacer()
                Button {
                    withAnimation(.spring(response: 0.36, dampingFraction: 0.74)) {
                        previewExpanded.toggle()
                    }
                } label: {
                    Label(
                        previewExpanded ? "Idle State" : "Live Activity",
                        systemImage: previewExpanded ? "arrow.down.right.and.arrow.up.left" : "waveform"
                    )
                    .font(.system(size: 11.5, weight: .semibold, design: .rounded))
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
                }
                .buttonStyle(.plain)
                .oneiosGlassCapsule(tint: previewExpanded ? .cyan : nil, interactive: true)
            }

            // Mock Samsung Ultra top bezel showing the physical 23 pt camera lens ring and live island capsule
            ZStack(alignment: .top) {
                RoundedRectangle(cornerRadius: 28, style: .continuous)
                    .fill(
                        LinearGradient(
                            colors: [
                                Color(red: 0.10, green: 0.16, blue: 0.28),
                                Color(red: 0.06, green: 0.09, blue: 0.16)
                            ],
                            startPoint: .top,
                            endPoint: .bottom
                        )
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 28, style: .continuous)
                            .strokeBorder(Color.white.opacity(0.18), lineWidth: 1)
                    )

                // Simulated status bar time and signal indicators
                HStack {
                    Text("9:41")
                        .font(.system(size: 13, weight: .semibold, design: .rounded))
                        .foregroundStyle(.white.opacity(0.9))
                    Spacer()
                    HStack(spacing: 5) {
                        Image(systemName: "cellularbars")
                        Image(systemName: "wifi")
                        Image(systemName: "battery.100percent")
                    }
                    .font(.system(size: 11.5, weight: .semibold))
                    .foregroundStyle(.white.opacity(0.9))
                }
                .padding(.horizontal, 22)
                .padding(.top, 11)

                // Dynamic Island black pill (hidden in Off mode unless Live Activity expanded)
                if geom.visibleWhenIdle {
                    Capsule()
                        .fill(Color.black)
                        .overlay {
                            if geom.expanded {
                                HStack(spacing: 10) {
                                    Image(systemName: "music.note")
                                        .font(.system(size: 14, weight: .semibold))
                                        .foregroundStyle(.cyan)
                                    VStack(alignment: .leading, spacing: 1) {
                                        Text("Live Activity Active")
                                            .font(.system(size: 11.5, weight: .semibold, design: .rounded))
                                            .foregroundStyle(.white)
                                        Text("Expands smoothly over cutout")
                                            .font(.system(size: 9.5, weight: .medium, design: .rounded))
                                            .foregroundStyle(.white.opacity(0.65))
                                    }
                                    Spacer()
                                    Image(systemName: "waveform")
                                        .font(.system(size: 13, weight: .semibold))
                                        .foregroundStyle(.green)
                                }
                                .padding(.horizontal, 14)
                            }
                        }
                        .overlay(
                            Capsule()
                                .strokeBorder(Color.white.opacity(0.16), lineWidth: 0.75)
                        )
                        .frame(width: geom.widthPt, height: geom.heightPt)
                        .padding(.top, geom.topPt)
                        .animation(.spring(response: 0.34, dampingFraction: 0.76), value: geom)
                }

                // Physical Galaxy Ultra front camera punch-hole ring (23 pt at top 6.7 pt)
                Circle()
                    .fill(Color(red: 0.04, green: 0.05, blue: 0.08))
                    .overlay(
                        Circle()
                            .strokeBorder(Color.cyan.opacity(0.65), lineWidth: 1.2)
                    )
                    .overlay(
                        Circle()
                            .fill(Color.blue.opacity(0.28))
                            .frame(width: 7, height: 7)
                            .offset(x: -2, y: -2)
                    )
                    .frame(width: 23, height: 23)
                    .padding(.top, 6.7)
            }
            .frame(height: 112)

            HStack {
                Text("Cyan ring: physical Ultra camera cutout")
                    .font(.system(size: 11, weight: .medium, design: .rounded))
                    .foregroundStyle(.secondary)
                Spacer()
                Text(
                    geom.visibleWhenIdle
                        ? String(format: "%.0fx%.0f pt @ y=%.1f", geom.widthPt, geom.heightPt, geom.topPt)
                        : "Hidden when idle"
                )
                .font(.system(size: 11, weight: .semibold, design: .monospaced))
                .foregroundStyle(.secondary)
            }
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    // MARK: - Mode Selector (Punch Dot / Off / Standard)

    private var modeSelectorCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            Label("Dynamic Island Mode", systemImage: "capsule.tophalf.filled")
                .font(.system(size: 15, weight: .semibold, design: .rounded))

            ForEach(DynamicIslandMode.allCases) { mode in
                let isSelected = (prefs.mode == mode)
                Button {
                    withAnimation(.spring(response: 0.32, dampingFraction: 0.78)) {
                        previewExpanded = false
                        store.updateIslandMode(mode)
                    }
                } label: {
                    HStack(spacing: 12) {
                        Image(systemName: mode.symbolName)
                            .font(.system(size: 17, weight: .semibold))
                            .foregroundStyle(isSelected ? Color.accentColor : Color.secondary)
                            .frame(width: 28)

                        VStack(alignment: .leading, spacing: 2) {
                            HStack(spacing: 6) {
                                Text(mode.title)
                                    .font(.system(size: 14.5, weight: .semibold, design: .rounded))
                                if mode == .punchDot {
                                    Text("Recommended")
                                        .font(.system(size: 10, weight: .bold, design: .rounded))
                                        .foregroundStyle(.cyan)
                                        .padding(.horizontal, 6)
                                        .padding(.vertical, 2)
                                        .background(Color.cyan.opacity(0.16), in: Capsule())
                                }
                            }
                            Text(mode.subtitle)
                                .font(.system(size: 11.5, weight: .regular, design: .rounded))
                                .foregroundStyle(.secondary)
                                .multilineTextAlignment(.leading)
                        }

                        Spacer()

                        Image(systemName: isSelected ? "checkmark.circle.fill" : "circle")
                            .font(.system(size: 18, weight: .semibold))
                            .foregroundStyle(isSelected ? Color.accentColor : Color.secondary.opacity(0.5))
                    }
                    .padding(12)
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                .buttonStyle(.plain)
                .oneiosGlassCard(
                    cornerRadius: 18,
                    tint: isSelected ? Color.accentColor : nil,
                    interactive: true,
                    morphID: isSelected ? "island-mode-active" : "island-mode-\(mode.rawValue)",
                    namespace: modeNamespace
                )
            }
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    // MARK: - Fine-Tune Geometry Sliders

    private var geometryTuningCard: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Label("Fine-Tune Geometry", systemImage: "slider.horizontal.3")
                    .font(.system(size: 15, weight: .semibold, design: .rounded))
                Spacer()
                Button {
                    withAnimation(.spring(response: 0.34, dampingFraction: 0.78)) {
                        previewExpanded = false
                        store.resetIslandToUltraDefaults()
                    }
                } label: {
                    Label("Ultra Defaults", systemImage: "arrow.counterclockwise")
                        .font(.system(size: 11.5, weight: .semibold, design: .rounded))
                        .padding(.horizontal, 10)
                        .padding(.vertical, 6)
                }
                .buttonStyle(.plain)
                .oneiosGlassCapsule(tint: .cyan, interactive: true)
            }

            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text("Top Offset")
                        .font(.system(size: 13, weight: .semibold, design: .rounded))
                    Spacer()
                    Text(String(format: "%+.1f pt", store.islandPreferences.topOffsetPt))
                        .font(.system(size: 12.5, weight: .bold, design: .monospaced))
                        .foregroundStyle(Color.accentColor)
                }
                Slider(
                    value: islandGeometry(\.topOffsetPt),
                    in: DynamicIslandPreferences.topOffsetRange,
                    step: 0.1
                ) {
                    Text("Top Offset")
                } onEditingChanged: { editing in
                    finishGeometryEdit(editing)
                }
                .disabled(prefs.mode != .punchDot)
            }

            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text("Compact Scale")
                        .font(.system(size: 13, weight: .semibold, design: .rounded))
                    Spacer()
                    Text(String(format: "%.2fx", store.islandPreferences.compactScale))
                        .font(.system(size: 12.5, weight: .bold, design: .monospaced))
                        .foregroundStyle(Color.accentColor)
                }
                Slider(
                    value: islandGeometry(\.compactScale),
                    in: DynamicIslandPreferences.compactScaleRange,
                    step: 0.05
                ) {
                    Text("Compact Scale")
                } onEditingChanged: { editing in
                    finishGeometryEdit(editing)
                }
                .disabled(prefs.mode != .punchDot)
            }

            Toggle(isOn: Binding(
                get: { store.islandPreferences.expandOnLiveActivity },
                set: { newValue in
                    store.islandPreferences.expandOnLiveActivity = newValue
                    store.persistIslandPreferences()
                }
            )) {
                VStack(alignment: .leading, spacing: 1) {
                    Text("Expand for Live Activities")
                        .font(.system(size: 13, weight: .semibold, design: .rounded))
                    Text("Allow Music, Timer, and Calls to expand normally")
                        .font(.system(size: 11, weight: .regular, design: .rounded))
                        .foregroundStyle(.secondary)
                }
            }
            .disabled(prefs.mode == .standard)
            .tint(Color.accentColor)

            if let outcome = store.islandSaveOutcome {
                HStack(spacing: 8) {
                    Image(systemName: outcome.savedToSystemPlist ? "checkmark.seal.fill" : "info.circle.fill")
                        .foregroundStyle(outcome.savedToSystemPlist ? Color.green : Color.orange)
                        .font(.system(size: 13, weight: .semibold))
                    Text(outcome.summary)
                        .font(.system(size: 11.5, weight: .medium, design: .rounded))
                        .foregroundStyle(.secondary)
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .oneiosGlassCard(
                    cornerRadius: 14,
                    tint: outcome.savedToSystemPlist ? .green : .orange
                )
            }
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    private func islandGeometry(_ key: WritableKeyPath<DynamicIslandPreferences, Double>) -> Binding<Double> {
        Binding(
            get: {
                let value = store.islandPreferences[keyPath: key]
                let range = DynamicIslandPreferences.topOffsetRange
                return key == \.topOffsetPt ? min(max(value, range.lowerBound), range.upperBound) : value
            },
            set: { value in
                store.islandPreferences[keyPath: key] = value
                store.scheduleIslandPreview()
            }
        )
    }

    private func finishGeometryEdit(_ editing: Bool) {
        if editing {
            previewExpanded = false
        } else {
            store.persistIslandPreferences()
        }
    }

    // MARK: - 120 Hz VRR (LTPO), AOD, and DT2W Status

    private var displayCapabilitiesCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            Label("Panel & Wake Features", systemImage: "sparkles")
                .font(.system(size: 15, weight: .semibold, design: .rounded))

            HStack(spacing: 10) {
                capabilityPill(
                    title: "120 Hz VRR",
                    subtitle: String(format: "%.0f-%.0f Hz LTPO", display.vrrMinHz, display.vrrMaxHz),
                    symbol: "gauge.with.needle.fill",
                    active: display.vrrActive,
                    stateText: display.vrrActive ? String(format: "%.0f Hz", display.refreshRateHz) : "Fixed"
                )
                capabilityPill(
                    title: "AOD",
                    subtitle: "Always-On Display",
                    symbol: "moon.stars.fill",
                    active: display.aodEnabled,
                    stateText: display.aodActive ? "Active" : (display.aodEnabled ? "Ready" : "Off")
                )
                capabilityPill(
                    title: "DT2W",
                    subtitle: "Double-Tap Wake",
                    symbol: "hand.tap.fill",
                    active: display.dt2wEnabled,
                    stateText: display.dt2wEnabled ? "Enabled" : "Off"
                )
            }
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    private func capabilityPill(
        title: String,
        subtitle: String,
        symbol: String,
        active: Bool,
        stateText: String
    ) -> some View {
        let tint: Color = active ? .cyan : .secondary
        return VStack(alignment: .leading, spacing: 5) {
            Image(systemName: symbol)
                .font(.system(size: 15, weight: .semibold))
                .foregroundStyle(tint)
            Text(title)
                .font(.system(size: 12.5, weight: .bold, design: .rounded))
            Text(subtitle)
                .font(.system(size: 10, weight: .medium, design: .rounded))
                .foregroundStyle(.secondary)
                .lineLimit(1)
            Text(stateText)
                .font(.system(size: 11, weight: .semibold, design: .monospaced))
                .foregroundStyle(active ? Color.green : Color.secondary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(11)
        .oneiosGlassCard(cornerRadius: 18, tint: active ? .cyan : nil)
    }
}
