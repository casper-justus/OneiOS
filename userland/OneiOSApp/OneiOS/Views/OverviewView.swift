// SPDX-License-Identifier: MIT
// OverviewView.swift — Dashboard tab with live FPS/VRR ring & sparkline, SoC/Case/Battery
// thermal cards, CPU cluster clocks, GPU clock & busy %, zero-swap RAM readout,
// hardware bridge status pills, and Return to Android (One UI) Liquid Glass action card.

import SwiftUI

struct OverviewView: View {
    let store: TelemetryStore
    let onRequestReturn: () -> Void

    @State private var showReportSheet: Bool = false
    @State private var showImportWifiConfirmation: Bool = false

    private var snap: TelemetrySnapshot { store.snapshot }

    var body: some View {
        ScrollView {
            LiquidGlassGroup(spacing: 14) {
                VStack(spacing: 14) {
                    fpsAndVrrCard
                    thermalCardsRow
                    computeAndMemoryCard
                    bridgesSectionCard
                    subsystemToolsCard
                    returnToAndroidCard
                }
                .padding(.horizontal, 16)
                .padding(.top, 4)
                .padding(.bottom, 24)
            }
        }
        .scrollIndicators(.hidden)
        .sheet(isPresented: $showReportSheet) {
            ReportSheetView(store: store)
        }
        .alert("Import Saved Wi-Fi Networks?", isPresented: $showImportWifiConfirmation) {
            Button("Cancel", role: .cancel) {}
            Button("Import Saved Networks") {
                store.triggerImportSavedWifiNetworks()
            }
        } message: {
            Text(
                "iOS boots cleanly unassociated by default without importing Android Wi-Fi credentials. This is strictly an opt-in, on-demand action that sends {\"action\":\"import_wifi\"} over \(OneiOSPaths.controlSocket) (or \(OneiOSPaths.importWifiRequest))."
            )
        }
    }

    // MARK: - Live FPS & VRR Badge + Ring + Sparkline

    private var fpsAndVrrCard: some View {
        let fps = snap.display.fps
        let maxHz = max(snap.display.vrrMaxHz, 60.0)
        let ringColor: Color = fps >= 90 ? .green : (fps >= 50 ? .cyan : .orange)
        let fpsHistory = store.history.samples.suffix(48).map(\.fps)

        return HStack(spacing: 16) {
            MetricRingView(
                progress: fps / maxHz,
                tint: ringColor,
                primaryText: String(format: "%.0f", fps),
                secondaryText: "FPS"
            )

            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 8) {
                    Label("Display & VRR", systemImage: "display")
                        .font(.system(size: 15, weight: .semibold, design: .rounded))
                    Spacer()
                    Text(
                        String(
                            format: "VRR %.0f-%.0f Hz",
                            snap.display.vrrMinHz,
                            snap.display.vrrMaxHz
                        )
                    )
                    .font(.system(size: 11, weight: .semibold, design: .rounded))
                    .foregroundStyle(snap.display.vrrActive ? Color.cyan : Color.secondary)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .oneiosGlassCapsule(tint: snap.display.vrrActive ? .cyan : nil)
                }

                HStack(spacing: 14) {
                    metricLabel(
                        title: "Refresh",
                        value: String(format: "%.0f Hz", snap.display.refreshRateHz)
                    )
                    metricLabel(
                        title: "Brightness",
                        value: String(format: "%.0f%%", snap.display.brightnessPct)
                    )
                    metricLabel(
                        title: "Panel",
                        value: "\(snap.display.widthPx)x\(snap.display.heightPx)"
                    )
                }

                InlineSparkline(
                    values: fpsHistory.isEmpty ? [fps, fps] : fpsHistory,
                    minValue: 0,
                    maxValue: maxHz,
                    tint: ringColor
                )
                .frame(height: 26)
            }
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24, tint: ringColor)
    }

    // MARK: - SoC, Case, Battery Temperature Cards

    private var thermalCardsRow: some View {
        let state = snap.thermals.state
        return VStack(spacing: 10) {
            HStack {
                Label("Thermals", systemImage: state.symbolName)
                    .font(.system(size: 14, weight: .semibold, design: .rounded))
                Spacer()
                HStack(spacing: 5) {
                    Circle()
                        .fill(state.tintColor)
                        .frame(width: 7, height: 7)
                    Text(state.displayName)
                        .font(.system(size: 12, weight: .semibold, design: .rounded))
                        .foregroundStyle(state.tintColor)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 4)
                .oneiosGlassCapsule(tint: state.tintColor)
            }

            HStack(spacing: 10) {
                thermalCard(
                    title: "SoC",
                    symbol: "cpu",
                    tempC: snap.thermals.socC,
                    warnAt: 62,
                    critAt: 78
                )
                thermalCard(
                    title: "Case",
                    symbol: "iphone",
                    tempC: snap.thermals.caseC,
                    warnAt: 43,
                    critAt: 46
                )
                thermalCard(
                    title: "Battery",
                    symbol: snap.battery.charging ? "battery.100percent.bolt" : "battery.75percent",
                    tempC: snap.thermals.batteryC,
                    warnAt: 46,
                    critAt: 49,
                    subtitle: String(format: "%.0f%%", snap.battery.levelPct)
                )
            }
        }
    }

    private func thermalCard(
        title: String,
        symbol: String,
        tempC: Double,
        warnAt: Double,
        critAt: Double,
        subtitle: String? = nil
    ) -> some View {
        let tint: Color = tempC >= critAt ? .red : (tempC >= warnAt ? .orange : .green)
        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 5) {
                Image(systemName: symbol)
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(tint)
                Text(title)
                    .font(.system(size: 12, weight: .semibold, design: .rounded))
                    .foregroundStyle(.secondary)
            }

            Text(String(format: "%.1f °C", tempC))
                .font(.system(size: 19, weight: .bold, design: .rounded))
                .monospacedDigit()

            if let subtitle {
                Text(subtitle)
                    .font(.system(size: 11, weight: .medium, design: .rounded))
                    .foregroundStyle(.secondary)
            } else {
                Text(tempC >= critAt ? "Hot" : (tempC >= warnAt ? "Warm" : "Cool"))
                    .font(.system(size: 11, weight: .medium, design: .rounded))
                    .foregroundStyle(tint)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .oneiosGlassCard(cornerRadius: 20, tint: tint)
    }

    // MARK: - CPU Clusters, GPU Clock & Busy %, RAM & Zero-Swap

    private var computeAndMemoryCard: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Label("Compute & Memory", systemImage: "memorychip")
                    .font(.system(size: 15, weight: .semibold, design: .rounded))
                Spacer()
                Text(String(format: "CPU %.0f%%", snap.cpu.totalPct))
                    .font(.system(size: 12.5, weight: .bold, design: .rounded))
                    .monospacedDigit()
                    .foregroundStyle(Color.accentColor)
            }

            // CPU Cluster Clocks (Little / Mid / Big / Prime cpu7)
            VStack(spacing: 8) {
                ForEach(snap.cpu.clusters) { cluster in
                    HStack(spacing: 10) {
                        VStack(alignment: .leading, spacing: 1) {
                            Text(cluster.name)
                                .font(.system(size: 12.5, weight: .semibold, design: .rounded))
                            Text(cluster.cpus)
                                .font(.system(size: 10.5, weight: .medium, design: .monospaced))
                                .foregroundStyle(.secondary)
                        }
                        .frame(width: 62, alignment: .leading)

                        GeometryReader { geo in
                            ZStack(alignment: .leading) {
                                Capsule()
                                    .fill(Color.primary.opacity(0.08))
                                Capsule()
                                    .fill(clusterColor(cluster.id))
                                    .frame(
                                        width: max(
                                            4,
                                            geo.size.width * CGFloat(min(max(cluster.utilizationPct / 100.0, 0), 1))
                                        )
                                    )
                            }
                        }
                        .frame(height: 8)

                        Text(cluster.clockMHz > 0 ? "\(cluster.clockMHz) MHz" : "-- MHz")
                            .font(.system(size: 11.5, weight: .semibold, design: .monospaced))
                            .frame(width: 68, alignment: .trailing)

                        Text(String(format: "%2.0f%%", cluster.utilizationPct))
                            .font(.system(size: 11.5, weight: .semibold, design: .monospaced))
                            .foregroundStyle(.secondary)
                            .frame(width: 34, alignment: .trailing)
                    }
                }
            }

            Divider().opacity(0.35)

            // GPU & RAM Split Row
            HStack(spacing: 12) {
                VStack(alignment: .leading, spacing: 4) {
                    Label("GPU", systemImage: "cube.transparent")
                        .font(.system(size: 12, weight: .semibold, design: .rounded))
                        .foregroundStyle(.secondary)
                    Text(snap.gpu.clockMHz > 0 ? "\(snap.gpu.clockMHz) MHz" : "Local")
                        .font(.system(size: 17, weight: .bold, design: .rounded))
                        .monospacedDigit()
                    Text(
                        String(
                            format: "Busy %.0f%%  |  %@",
                            snap.gpu.busyPct,
                            snap.gpu.boostActive ? "Boost On" : "Idle"
                        )
                    )
                    .font(.system(size: 11, weight: .medium, design: .rounded))
                    .foregroundStyle(snap.gpu.boostActive ? Color.cyan : Color.secondary)
                }
                .frame(maxWidth: .infinity, alignment: .leading)

                Divider().frame(height: 46).opacity(0.35)

                VStack(alignment: .leading, spacing: 4) {
                    Label("RAM & Swap", systemImage: "internaldrive")
                        .font(.system(size: 12, weight: .semibold, design: .rounded))
                        .foregroundStyle(.secondary)
                    Text(String(format: "%.1f / %.1f GiB", snap.memory.usedGiB, snap.memory.totalGiB))
                        .font(.system(size: 17, weight: .bold, design: .rounded))
                        .monospacedDigit()
                    let swapColor: Color = snap.memory.swapOutKiBPerSec <= 0.1 ? .green : .red
                    Text(String(format: "Swap %.0f KiB/s", snap.memory.swapOutKiBPerSec))
                        .font(.system(size: 11, weight: .semibold, design: .rounded))
                        .foregroundStyle(swapColor)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    // MARK: - Hardware Bridges Grid

    private var bridgesSectionCard: some View {
        let columns = [
            GridItem(.flexible(), spacing: 8),
            GridItem(.flexible(), spacing: 8),
            GridItem(.flexible(), spacing: 8)
        ]

        return VStack(alignment: .leading, spacing: 12) {
            HStack {
                Label("Hardware Bridges", systemImage: "point.3.connected.trianglepath.dotted")
                    .font(.system(size: 15, weight: .semibold, design: .rounded))
                Spacer()
                let onlineCount = snap.bridges.allDescriptors.filter { $0.status.status == .online }.count
                Text("\(onlineCount)/\(snap.bridges.allDescriptors.count) online")
                    .font(.system(size: 11.5, weight: .semibold, design: .rounded))
                    .foregroundStyle(.secondary)
            }

            LazyVGrid(columns: columns, spacing: 8) {
                ForEach(snap.bridges.allDescriptors) { item in
                    VStack(alignment: .leading, spacing: 5) {
                        HStack(spacing: 5) {
                            Image(systemName: item.symbolName)
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(item.status.status.tintColor)
                            Spacer(minLength: 2)
                            Circle()
                                .fill(item.status.status.tintColor)
                                .frame(width: 6, height: 6)
                        }

                        Text(item.title)
                            .font(.system(size: 11.5, weight: .semibold, design: .rounded))
                            .lineLimit(1)

                        Text(item.status.detail)
                            .font(.system(size: 10, weight: .medium, design: .rounded))
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .oneiosGlassCard(
                        cornerRadius: 16,
                        tint: item.status.status == .online ? item.status.status.tintColor : nil
                    )
                }
            }
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    // MARK: - Subsystem Tools & Tracker Reporting

    private var subsystemToolsCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Label("Subsystem Tools & Reporting", systemImage: "wrench.and.screwdriver.fill")
                    .font(.system(size: 15, weight: .semibold, design: .rounded))
                Spacer()
                Text("Opt-In")
                    .font(.system(size: 11, weight: .semibold, design: .rounded))
                    .foregroundStyle(.secondary)
            }

            Text("iOS boots cleanly unassociated by default. Import saved Wi-Fi networks only on demand, or send an attested iOSOnAnd tracker report.")
                .font(.system(size: 12, weight: .regular, design: .rounded))
                .foregroundStyle(.secondary)

            Button {
                showImportWifiConfirmation = true
            } label: {
                HStack(spacing: 8) {
                    if store.isImportingWifi {
                        ProgressView()
                            .controlSize(.small)
                    } else {
                        Image(systemName: "wifi.circle.fill")
                            .font(.system(size: 15, weight: .semibold))
                            .foregroundStyle(.cyan)
                    }
                    Text(store.isImportingWifi ? "Requesting Wi-Fi Import..." : "Import Saved Wi-Fi Networks")
                        .font(.system(size: 14.5, weight: .semibold, design: .rounded))
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 12)
                .foregroundStyle(.primary)
            }
            .buttonStyle(.plain)
            .disabled(store.isImportingWifi)
            .oneiosGlassCapsule(tint: .cyan, interactive: true)

            if let wifiResult = store.importWifiResult {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: wifiResult.isSuccess ? "checkmark.circle.fill" : "info.circle.fill")
                        .foregroundStyle(wifiResult.isSuccess ? Color.green : Color.orange)
                        .font(.system(size: 14, weight: .semibold))
                    VStack(alignment: .leading, spacing: 2) {
                        Text(wifiResult.title)
                            .font(.system(size: 12.5, weight: .semibold, design: .rounded))
                        Text(wifiResult.detail)
                            .font(.system(size: 11.5, weight: .regular, design: .rounded))
                            .foregroundStyle(.secondary)
                    }
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .oneiosGlassCard(cornerRadius: 14, tint: wifiResult.isSuccess ? .green : .orange)
            }

            Button {
                showReportSheet = true
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: "paperplane.fill")
                        .font(.system(size: 14.5, weight: .semibold))
                        .foregroundStyle(Color.accentColor)
                    Text("Send Attested Tracker Report")
                        .font(.system(size: 14.5, weight: .semibold, design: .rounded))
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 12)
                .foregroundStyle(.primary)
            }
            .buttonStyle(.plain)
            .oneiosGlassCapsule(tint: .accentColor, interactive: true)
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    // MARK: - Return to Android (One UI) Action Card

    private var returnToAndroidCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 12) {
                ZStack {
                    RoundedRectangle(cornerRadius: 14, style: .continuous)
                        .fill(Color.orange.opacity(0.20))
                        .frame(width: 44, height: 44)
                    Image(systemName: "arrow.uturn.backward.circle.fill")
                        .font(.system(size: 22, weight: .semibold))
                        .foregroundStyle(.orange)
                }

                VStack(alignment: .leading, spacing: 2) {
                    Text("Return to Android (One UI)")
                        .font(.system(size: 16, weight: .bold, design: .rounded))
                    Text("Cleanly hand display, touch, and clocks back to One UI")
                        .font(.system(size: 12, weight: .medium, design: .rounded))
                        .foregroundStyle(.secondary)
                }

                Spacer()
            }

            Button {
                onRequestReturn()
            } label: {
                HStack(spacing: 8) {
                    if store.isReturningToAndroid {
                        ProgressView()
                            .controlSize(.small)
                    } else {
                        Image(systemName: "rectangle.portrait.and.arrow.right")
                            .font(.system(size: 15, weight: .semibold))
                    }
                    Text(store.isReturningToAndroid ? "Requesting Return..." : "Switch Back to One UI")
                        .font(.system(size: 15, weight: .semibold, design: .rounded))
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 13)
                .foregroundStyle(.primary)
            }
            .buttonStyle(.plain)
            .disabled(store.isReturningToAndroid)
            .oneiosGlassCapsule(tint: .orange, interactive: true)

            if let result = store.returnResult {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: result.isSuccess ? "checkmark.circle.fill" : "info.circle.fill")
                        .foregroundStyle(result.isSuccess ? Color.green : Color.orange)
                        .font(.system(size: 14, weight: .semibold))
                    VStack(alignment: .leading, spacing: 2) {
                        Text(result.title)
                            .font(.system(size: 12.5, weight: .semibold, design: .rounded))
                        Text(result.detail)
                            .font(.system(size: 11.5, weight: .regular, design: .rounded))
                            .foregroundStyle(.secondary)
                    }
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .oneiosGlassCard(cornerRadius: 14, tint: result.isSuccess ? .green : .orange)
            }
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24, tint: .orange)
    }

    private func metricLabel(title: String, value: String) -> some View {
        VStack(alignment: .leading, spacing: 1) {
            Text(title)
                .font(.system(size: 10, weight: .medium, design: .rounded))
                .foregroundStyle(.secondary)
            Text(value)
                .font(.system(size: 12.5, weight: .semibold, design: .rounded))
                .monospacedDigit()
        }
    }

    private func clusterColor(_ id: String) -> Color {
        switch id {
        case "prime": return .orange
        case "big": return .indigo
        case "mid": return .cyan
        default: return .teal
        }
    }
}
