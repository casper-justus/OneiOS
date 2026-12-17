// SPDX-License-Identifier: MIT
// ThermalsChartsView.swift — Rolling 120-sample Swift Charts plotting:
// 1. Temperature History (SoC, Case, Battery C) with thermal threshold RuleMarks
// 2. Frame Rate & GPU Clock History (FPS vs KGSL MHz)
// 3. CPU Cluster & Memory/Swap History + Pause/Resume and Diagnostic Snapshot export.

import SwiftUI
import Charts

#if canImport(UIKit)
import UIKit
#endif

struct ThermalsChartsView: View {
    let store: TelemetryStore
    @State private var copiedSnapshot: Bool = false

    private var samples: [TelemetrySample] { store.history.samples }
    private var snap: TelemetrySnapshot { store.snapshot }

    var body: some View {
        ScrollView {
            LiquidGlassGroup(spacing: 14) {
                VStack(spacing: 14) {
                    controlsBar
                    temperatureChartCard
                    fpsAndGpuChartCard
                    cpuAndMemoryChartCard
                }
                .padding(.horizontal, 16)
                .padding(.top, 4)
                .padding(.bottom, 24)
            }
        }
        .scrollIndicators(.hidden)
    }

    // MARK: - Controls (Pause/Resume + Export/Copy Snapshot)

    private var controlsBar: some View {
        HStack(spacing: 10) {
            Button {
                store.togglePause()
            } label: {
                Label(
                    store.isPaused ? "Resume" : "Pause",
                    systemImage: store.isPaused ? "play.fill" : "pause.fill"
                )
                .font(.system(size: 13, weight: .semibold, design: .rounded))
                .padding(.horizontal, 14)
                .padding(.vertical, 9)
            }
            .buttonStyle(.plain)
            .oneiosGlassCapsule(tint: store.isPaused ? .orange : .cyan, interactive: true)

            Button {
                copyDiagnosticSnapshot()
            } label: {
                Label(
                    copiedSnapshot ? "Copied" : "Copy Snapshot",
                    systemImage: copiedSnapshot ? "checkmark.circle.fill" : "doc.on.doc"
                )
                .font(.system(size: 13, weight: .semibold, design: .rounded))
                .padding(.horizontal, 14)
                .padding(.vertical, 9)
            }
            .buttonStyle(.plain)
            .oneiosGlassCapsule(tint: copiedSnapshot ? .green : nil, interactive: true)

            ShareLink(item: store.diagnosticSnapshotReport()) {
                Image(systemName: "square.and.arrow.up")
                    .font(.system(size: 14, weight: .semibold))
                    .padding(9)
            }
            .buttonStyle(.plain)
            .oneiosGlassCapsule(interactive: true)

            Spacer()

            Text("\(samples.count)/\(TelemetryHistoryBuffer.defaultCapacity)")
                .font(.system(size: 11.5, weight: .semibold, design: .monospaced))
                .foregroundStyle(.secondary)
        }
    }

    // MARK: - Chart 1: Temperature History (SoC, Case, Battery)

    private var temperatureChartCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Label("Temperature History (°C)", systemImage: "thermometer.medium")
                    .font(.system(size: 15, weight: .semibold, design: .rounded))
                Spacer()
                Text(snap.thermals.state.displayName)
                    .font(.system(size: 11.5, weight: .semibold, design: .rounded))
                    .foregroundStyle(snap.thermals.state.tintColor)
            }

            HStack(spacing: 14) {
                legendValue(label: "SoC", value: String(format: "%.1f°C", snap.thermals.socC), color: .orange)
                legendValue(label: "Case", value: String(format: "%.1f°C", snap.thermals.caseC), color: .cyan)
                legendValue(label: "Battery", value: String(format: "%.1f°C", snap.thermals.batteryC), color: .green)
            }

            Chart {
                ForEach(samples) { item in
                    AreaMark(
                        x: .value("Sample", item.id),
                        y: .value("SoC", item.socC)
                    )
                    .foregroundStyle(
                        LinearGradient(
                            colors: [Color.orange.opacity(0.24), Color.orange.opacity(0.01)],
                            startPoint: .top,
                            endPoint: .bottom
                        )
                    )

                    LineMark(
                        x: .value("Sample", item.id),
                        y: .value("SoC", item.socC),
                        series: .value("Sensor", "SoC")
                    )
                    .foregroundStyle(.orange)
                    .lineStyle(StrokeStyle(lineWidth: 2.2))

                    LineMark(
                        x: .value("Sample", item.id),
                        y: .value("Case", item.caseC),
                        series: .value("Sensor", "Case")
                    )
                    .foregroundStyle(.cyan)
                    .lineStyle(StrokeStyle(lineWidth: 2.0))

                    LineMark(
                        x: .value("Sample", item.id),
                        y: .value("Battery", item.batteryC),
                        series: .value("Sensor", "Battery")
                    )
                    .foregroundStyle(.green)
                    .lineStyle(StrokeStyle(lineWidth: 1.8))
                }

                // Threshold RuleMarks matching kgsl_boost.rs case thresholds (Warm 43 C, Hot 46 C, Critical 49 C)
                RuleMark(y: .value("Warm", 43.0))
                    .foregroundStyle(Color.yellow.opacity(0.65))
                    .lineStyle(StrokeStyle(lineWidth: 1, dash: [4, 4]))
                    .annotation(position: .top, alignment: .trailing) {
                        Text("43°C Warm")
                            .font(.system(size: 9.5, weight: .semibold, design: .rounded))
                            .foregroundStyle(.yellow)
                    }

                RuleMark(y: .value("Hot", 46.0))
                    .foregroundStyle(Color.orange.opacity(0.75))
                    .lineStyle(StrokeStyle(lineWidth: 1, dash: [4, 4]))

                RuleMark(y: .value("Critical", 49.0))
                    .foregroundStyle(Color.red.opacity(0.75))
                    .lineStyle(StrokeStyle(lineWidth: 1, dash: [3, 3]))
                    .annotation(position: .top, alignment: .leading) {
                        Text("49°C Crit")
                            .font(.system(size: 9.5, weight: .semibold, design: .rounded))
                            .foregroundStyle(.red)
                    }
            }
            .chartYScale(domain: 20 ... 90)
            .chartXAxis(.hidden)
            .chartYAxis {
                AxisMarks(position: .leading, values: [25, 45, 65, 85]) { value in
                    AxisGridLine().foregroundStyle(Color.primary.opacity(0.08))
                    AxisValueLabel {
                        if let v = value.as(Int.self) {
                            Text("\(v)°")
                                .font(.system(size: 10, design: .monospaced))
                        }
                    }
                }
            }
            .frame(height: 175)
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    // MARK: - Chart 2: Frame Rate & GPU Clock History (FPS vs KGSL MHz)

    private var fpsAndGpuChartCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Label("Frame Rate & GPU Clock", systemImage: "speedometer")
                    .font(.system(size: 15, weight: .semibold, design: .rounded))
                Spacer()
                Text("KGSL scaled x10 MHz")
                    .font(.system(size: 10.5, weight: .medium, design: .rounded))
                    .foregroundStyle(.secondary)
            }

            HStack(spacing: 14) {
                legendValue(label: "FPS", value: String(format: "%.1f", snap.display.fps), color: .green)
                legendValue(
                    label: "KGSL",
                    value: snap.gpu.clockMHz > 0 ? "\(snap.gpu.clockMHz) MHz" : "Local",
                    color: .indigo
                )
                legendValue(label: "GPU Busy", value: String(format: "%.0f%%", snap.gpu.busyPct), color: .purple)
            }

            Chart {
                ForEach(samples) { item in
                    AreaMark(
                        x: .value("Sample", item.id),
                        y: .value("FPS", item.fps)
                    )
                    .foregroundStyle(
                        LinearGradient(
                            colors: [Color.green.opacity(0.24), Color.green.opacity(0.01)],
                            startPoint: .top,
                            endPoint: .bottom
                        )
                    )

                    LineMark(
                        x: .value("Sample", item.id),
                        y: .value("FPS", item.fps),
                        series: .value("Metric", "FPS")
                    )
                    .foregroundStyle(.green)
                    .lineStyle(StrokeStyle(lineWidth: 2.2))

                    // Scale MHz by 1/10 so 231..1000 MHz plots cleanly on the 0..120 axis beside 1..120 FPS.
                    LineMark(
                        x: .value("Sample", item.id),
                        y: .value("KGSL", item.gpuClockMHz / 10.0),
                        series: .value("Metric", "KGSL MHz/10")
                    )
                    .foregroundStyle(.indigo)
                    .lineStyle(StrokeStyle(lineWidth: 2.0))
                }

                RuleMark(y: .value("120 Hz", 120.0))
                    .foregroundStyle(Color.green.opacity(0.45))
                    .lineStyle(StrokeStyle(lineWidth: 1, dash: [4, 4]))

                RuleMark(y: .value("60 Hz", 60.0))
                    .foregroundStyle(Color.secondary.opacity(0.35))
                    .lineStyle(StrokeStyle(lineWidth: 1, dash: [4, 4]))
            }
            .chartYScale(domain: 0 ... 130)
            .chartXAxis(.hidden)
            .chartYAxis {
                AxisMarks(position: .leading, values: [0, 30, 60, 90, 120]) { value in
                    AxisGridLine().foregroundStyle(Color.primary.opacity(0.08))
                    AxisValueLabel {
                        if let v = value.as(Int.self) {
                            Text("\(v)")
                                .font(.system(size: 10, design: .monospaced))
                        }
                    }
                }
            }
            .frame(height: 165)
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    // MARK: - Chart 3: CPU Cluster & Memory / Swap

    private var cpuAndMemoryChartCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Label("CPU Cluster & Memory / Swap", systemImage: "cpu")
                    .font(.system(size: 15, weight: .semibold, design: .rounded))
                Spacer()
                let swapOk = snap.memory.swapOutKiBPerSec <= 0.1
                Text(String(format: "Swap %.0f KiB/s", snap.memory.swapOutKiBPerSec))
                    .font(.system(size: 11, weight: .semibold, design: .monospaced))
                    .foregroundStyle(swapOk ? Color.green : Color.red)
            }

            HStack(spacing: 14) {
                legendValue(label: "CPU Total", value: String(format: "%.0f%%", snap.cpu.totalPct), color: .cyan)
                legendValue(label: "Prime cpu7", value: String(format: "%.0f%%", snap.cpu.primeUtilizationPct), color: .orange)
                legendValue(
                    label: "RAM",
                    value: String(format: "%.0f%%", snap.memory.usedFraction * 100.0),
                    color: .mint
                )
            }

            Chart {
                ForEach(samples) { item in
                    AreaMark(
                        x: .value("Sample", item.id),
                        y: .value("CPU Total", item.cpuTotalPct)
                    )
                    .foregroundStyle(
                        LinearGradient(
                            colors: [Color.cyan.opacity(0.22), Color.cyan.opacity(0.01)],
                            startPoint: .top,
                            endPoint: .bottom
                        )
                    )

                    LineMark(
                        x: .value("Sample", item.id),
                        y: .value("CPU Total", item.cpuTotalPct),
                        series: .value("Series", "CPU Total")
                    )
                    .foregroundStyle(.cyan)
                    .lineStyle(StrokeStyle(lineWidth: 2.0))

                    LineMark(
                        x: .value("Sample", item.id),
                        y: .value("Prime", item.cpuPrimePct),
                        series: .value("Series", "Prime cpu7")
                    )
                    .foregroundStyle(.orange)
                    .lineStyle(StrokeStyle(lineWidth: 1.8))

                    LineMark(
                        x: .value("Sample", item.id),
                        y: .value("RAM", item.memoryUsedPct),
                        series: .value("Series", "RAM %")
                    )
                    .foregroundStyle(.mint)
                    .lineStyle(StrokeStyle(lineWidth: 1.8, dash: [5, 3]))
                }
            }
            .chartYScale(domain: 0 ... 105)
            .chartXAxis(.hidden)
            .chartYAxis {
                AxisMarks(position: .leading, values: [0, 25, 50, 75, 100]) { value in
                    AxisGridLine().foregroundStyle(Color.primary.opacity(0.08))
                    AxisValueLabel {
                        if let v = value.as(Int.self) {
                            Text("\(v)%")
                                .font(.system(size: 10, design: .monospaced))
                        }
                    }
                }
            }
            .frame(height: 165)
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    private func legendValue(label: String, value: String, color: Color) -> some View {
        HStack(spacing: 5) {
            Circle()
                .fill(color)
                .frame(width: 7, height: 7)
            Text(label)
                .font(.system(size: 11, weight: .medium, design: .rounded))
                .foregroundStyle(.secondary)
            Text(value)
                .font(.system(size: 11.5, weight: .bold, design: .monospaced))
        }
    }

    private func copyDiagnosticSnapshot() {
        let report = store.diagnosticSnapshotReport()
        #if canImport(UIKit)
        UIPasteboard.general.string = report
        #endif
        copiedSnapshot = true
        Task {
            try? await Task.sleep(for: .seconds(2))
            copiedSnapshot = false
        }
    }
}
