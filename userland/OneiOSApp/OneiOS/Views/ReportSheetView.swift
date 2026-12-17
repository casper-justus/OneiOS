// SPDX-License-Identifier: MIT
// ReportSheetView.swift — Liquid Glass unified iOS + Android iOSOnAnd tracker report sheet
// with auto-populated subsystem chips, live telemetry summary card, attested submission,
// clipboard JSON fallback, and persisted Report ID status checker (up to 12 IDs).

import SwiftUI

#if canImport(UIKit)
import UIKit
#endif

struct ReportSheetView: View {
    let store: TelemetryStore

    @Environment(\.dismiss) private var dismiss

    @State private var subsystemStates: [ReportSubsystem: SubsystemReportState]
    @State private var worksNotes: String = ""
    @State private var brokenNotes: String = ""
    @State private var changedNotes: String = ""

    @State private var isSending: Bool = false
    @State private var confirmingSubmission = false
    @State private var sendOutcome: AttestedReportOutcome?
    @State private var copiedJSON: Bool = false
    @State private var copiedRefID: Int?

    @State private var savedReportIDs: [Int] = []
    @State private var loadingStatusIDs: Set<Int> = []
    @State private var statusByReportID: [Int: OneiOSTrackerReport.Status] = [:]
    @State private var statusErrorByReportID: [Int: String] = [:]

    private let service: TrackerReportService

    init(store: TelemetryStore, service: TrackerReportService? = nil) {
        self.store = store
        let resolvedService = service ?? TrackerReportService(controlClient: store.hostControlClient)
        self.service = resolvedService
        self._subsystemStates = State(initialValue: ReportSubsystem.initialStates(from: store.snapshot))
        self._savedReportIDs = State(initialValue: resolvedService.historyStore.loadReportIDs())
    }

    private var snap: TelemetrySnapshot { store.snapshot }

    private var worksCount: Int {
        ReportSubsystem.allCases.filter { subsystemStates[$0] == .works }.count
    }

    private var brokenCount: Int {
        ReportSubsystem.allCases.filter { subsystemStates[$0] == .broken }.count
    }

    private var peakCPUMHz: Int {
        snap.cpu.clusters.map(\.clockMHz).max() ?? 0
    }

    private var draftPayload: OneiOSTrackerReport.Payload {
        let worksText = ReportSubsystem.composeSectionText(
            states: subsystemStates,
            matching: .works,
            extraNotes: worksNotes
        )
        let brokenText = ReportSubsystem.composeSectionText(
            states: subsystemStates,
            matching: .broken,
            extraNotes: brokenNotes
        )
        return OneiOSTrackerReport.payload(
            from: snap,
            islandPreferences: store.islandPreferences,
            works: worksText,
            broken: brokenText,
            changed: changedNotes
        )
    }

    var body: some View {
        NavigationStack {
            ZStack {
                LiquidGlassBackdrop()

                ScrollView {
                    LiquidGlassGroup(spacing: 14) {
                        VStack(spacing: 14) {
                            liveSummaryCard
                            subsystemChipsCard
                            notesCard
                            actionsCard
                            if let sendOutcome {
                                outcomeBanner(sendOutcome)
                            }
                            if !savedReportIDs.isEmpty {
                                submittedReportsCard
                            }
                        }
                        .padding(.horizontal, 16)
                        .padding(.top, 8)
                        .padding(.bottom, 28)
                    }
                }
                .scrollIndicators(.hidden)
            }
            .navigationTitle("Tracker Report")
            .alert("Share report with iOSOnAnd?", isPresented: $confirmingSubmission) {
                Button("Cancel", role: .cancel) {}
                Button("Send Report", action: submitAttestedReport)
            } message: {
                Text("Your notes and selections can appear publicly. This also sends app and runtime versions, the phone model, selected settings, and a live snapshot of performance, temperatures and bridge status. Full log files are shared separately from OneOS.")
            }
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") {
                        dismiss()
                    }
                }
            }
        }
    }

    // MARK: - Live Telemetry Summary Card

    private var liveSummaryCard: some View {
        let engineLabel = OneiOSTrackerReport.engineDisplayLabel(snap.device.runtimeEngine)
        let swapColor: Color = snap.memory.swapOutKiBPerSec <= 0.1 ? .green : .red

        return VStack(alignment: .leading, spacing: 12) {
            HStack {
                Label("Live Session Snapshot", systemImage: "waveform.path.ecg")
                    .font(.system(size: 14.5, weight: .semibold, design: .rounded))
                Spacer()
                Text(engineLabel)
                    .font(.system(size: 11, weight: .bold, design: .rounded))
                    .foregroundStyle(.cyan)
                    .padding(.horizontal, 9)
                    .padding(.vertical, 4)
                    .oneiosGlassCapsule(tint: .cyan)
            }

            LazyVGrid(
                columns: [GridItem(.flexible(), spacing: 8), GridItem(.flexible(), spacing: 8)],
                spacing: 8
            ) {
                summaryTile(
                    icon: "display",
                    title: "Frame Rate",
                    value: String(format: "%.1f FPS", snap.display.fps),
                    detail: String(format: "%.0f Hz%@", snap.display.refreshRateHz, snap.display.vrrActive ? " VRR" : ""),
                    tint: snap.display.fps >= 90 ? .green : .cyan
                )
                summaryTile(
                    icon: snap.thermals.state.symbolName,
                    title: "SoC / Case / Battery",
                    value: String(
                        format: "%.1f / %.1f / %.1f °C",
                        snap.thermals.socC,
                        snap.thermals.caseC,
                        snap.thermals.batteryC
                    ),
                    detail: snap.thermals.state.displayName,
                    tint: snap.thermals.state.tintColor
                )
                summaryTile(
                    icon: "cpu",
                    title: "CPU / GPU Clock",
                    value: "\(peakCPUMHz > 0 ? "\(peakCPUMHz)" : "--") / \(snap.gpu.clockMHz > 0 ? "\(snap.gpu.clockMHz)" : "--") MHz",
                    detail: String(format: "CPU %.0f%%  |  GPU %.0f%%", snap.cpu.totalPct, snap.gpu.busyPct),
                    tint: .indigo
                )
                summaryTile(
                    icon: "internaldrive",
                    title: "Swap & Engine",
                    value: String(format: "%.0f KiB/s", snap.memory.swapOutKiBPerSec),
                    detail: "\(engineLabel)  |  \(snap.device.model)",
                    tint: swapColor
                )
            }
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    private func summaryTile(
        icon: String,
        title: String,
        value: String,
        detail: String,
        tint: Color
    ) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 5) {
                Image(systemName: icon)
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(tint)
                Text(title)
                    .font(.system(size: 10.5, weight: .semibold, design: .rounded))
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Text(value)
                .font(.system(size: 13.5, weight: .bold, design: .rounded))
                .monospacedDigit()
                .lineLimit(1)
                .minimumScaleFactor(0.8)
            Text(detail)
                .font(.system(size: 10.5, weight: .medium, design: .rounded))
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .oneiosGlassCard(cornerRadius: 16, tint: tint)
    }

    // MARK: - Interactive What Works / What's Broken Subsystem Chips

    private var subsystemChipsCard: some View {
        let columns = [
            GridItem(.flexible(), spacing: 8),
            GridItem(.flexible(), spacing: 8)
        ]

        return VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 8) {
                Label("Subsystems", systemImage: "checklist")
                    .font(.system(size: 14.5, weight: .semibold, design: .rounded))
                Spacer()
                Text("\(worksCount) works")
                    .font(.system(size: 11, weight: .semibold, design: .rounded))
                    .foregroundStyle(.green)
                Text("\(brokenCount) broken")
                    .font(.system(size: 11, weight: .semibold, design: .rounded))
                    .foregroundStyle(.red)
                Button {
                    withAnimation(.spring(response: 0.30, dampingFraction: 0.78)) {
                        subsystemStates = ReportSubsystem.initialStates(from: store.snapshot)
                    }
                } label: {
                    Image(systemName: "arrow.clockwise")
                        .font(.system(size: 11.5, weight: .semibold))
                        .padding(6)
                }
                .buttonStyle(.plain)
                .oneiosGlassCapsule(interactive: true)
            }

            Text("Auto-populated from live host bridges. Tap any chip to cycle Works, Broken, or Untested.")
                .font(.system(size: 11.5, weight: .regular, design: .rounded))
                .foregroundStyle(.secondary)

            LazyVGrid(columns: columns, spacing: 8) {
                ForEach(ReportSubsystem.allCases) { subsystem in
                    let state = subsystemStates[subsystem] ?? .untested
                    let tint = chipTint(for: state)
                    Button {
                        withAnimation(.spring(response: 0.28, dampingFraction: 0.80)) {
                            subsystemStates[subsystem] = state.nextState()
                        }
                    } label: {
                        HStack(spacing: 7) {
                            Image(systemName: subsystem.symbolName)
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(tint ?? .secondary)
                                .frame(width: 16)
                            Text(subsystem.title)
                                .font(.system(size: 12, weight: .semibold, design: .rounded))
                                .foregroundStyle(.primary)
                                .lineLimit(1)
                                .minimumScaleFactor(0.85)
                            Spacer(minLength: 2)
                            Image(systemName: state.badgeSymbolName)
                                .font(.system(size: 12.5, weight: .semibold))
                                .foregroundStyle(tint ?? .secondary)
                        }
                        .padding(.horizontal, 10)
                        .padding(.vertical, 9)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .buttonStyle(.plain)
                    .oneiosGlassCard(cornerRadius: 15, tint: tint, interactive: true)
                }
            }
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    private func chipTint(for state: SubsystemReportState) -> Color? {
        switch state {
        case .works: return .green
        case .broken: return .red
        case .untested: return nil
        }
    }

    // MARK: - Optional Notes Card

    private var notesCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            Label("Notes (Optional)", systemImage: "square.and.pencil")
                .font(.system(size: 14.5, weight: .semibold, design: .rounded))

            noteField(
                title: "What Works (extra detail)",
                placeholder: "e.g. Smooth 120 Hz scrolling, Wi-Fi stable",
                text: $worksNotes
            )

            noteField(
                title: "What's Broken (extra detail)",
                placeholder: "e.g. Camera preview black after wake",
                text: $brokenNotes
            )

            noteField(
                title: "What Changed / Context",
                placeholder: "e.g. Switched to ikernel Alpha build",
                text: $changedNotes
            )
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    private func noteField(title: String, placeholder: String, text: Binding<String>) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            Text(title)
                .font(.system(size: 11.5, weight: .semibold, design: .rounded))
                .foregroundStyle(.secondary)
            TextField(placeholder, text: text, axis: .vertical)
                .lineLimit(2...4)
                .font(.system(size: 13, design: .rounded))
                .padding(.horizontal, 12)
                .padding(.vertical, 9)
                .background(
                    Color.primary.opacity(0.05),
                    in: RoundedRectangle(cornerRadius: 14, style: .continuous)
                )
        }
    }

    // MARK: - Send & Copy Actions

    private var actionsCard: some View {
        VStack(spacing: 10) {
            Button {
                confirmingSubmission = true
            } label: {
                HStack(spacing: 8) {
                    if isSending {
                        ProgressView()
                            .controlSize(.small)
                    } else {
                        Image(systemName: "checkmark.shield.fill")
                            .font(.system(size: 15, weight: .semibold))
                    }
                    Text(isSending ? "Attesting & Sending..." : "Send Attested Report")
                        .font(.system(size: 15, weight: .semibold, design: .rounded))
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 13)
                .foregroundStyle(.primary)
            }
            .buttonStyle(.plain)
            .disabled(isSending)
            .oneiosGlassCapsule(tint: .accentColor, interactive: true)

            Button {
                copyReportJSON(OneiOSTrackerReport.prettyJSON(draftPayload))
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: copiedJSON ? "checkmark" : "doc.on.doc")
                        .font(.system(size: 14, weight: .semibold))
                    Text(copiedJSON ? "Copied Report JSON" : "Copy Report JSON")
                        .font(.system(size: 14, weight: .semibold, design: .rounded))
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 11)
                .foregroundStyle(.primary)
            }
            .buttonStyle(.plain)
            .oneiosGlassCapsule(tint: copiedJSON ? .green : nil, interactive: true)

            Text("Review what will be shared before sending. Copying the draft keeps it on your device.")
                .font(.system(size: 10.5, design: .monospaced))
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    // MARK: - Submission Outcome Banner

    private func outcomeBanner(_ outcome: AttestedReportOutcome) -> some View {
        switch outcome {
        case .submitted(let submitted):
            let ref = OneiOSTrackerReport.referenceLine(
                reportId: submitted.reportId,
                trackerUrl: service.trackerURL,
                issueNumber: submitted.issueNumber
            )
            return AnyView(
                VStack(alignment: .leading, spacing: 8) {
                    HStack(spacing: 8) {
                        Image(systemName: "checkmark.seal.fill")
                            .foregroundStyle(.green)
                        Text("Report #\(submitted.reportId) Submitted")
                            .font(.system(size: 14, weight: .bold, design: .rounded))
                        Spacer()
                        if let issue = submitted.issueNumber {
                            Text("GitHub #\(issue)")
                                .font(.system(size: 11, weight: .bold, design: .monospaced))
                                .foregroundStyle(.cyan)
                        }
                    }

                    Text(ref)
                        .font(.system(size: 11.5, design: .monospaced))
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)

                    if let warning = submitted.warning {
                        Text(warning)
                            .font(.system(size: 11.5, design: .rounded))
                            .foregroundStyle(.orange)
                    }

                    Button {
                        copyText(ref)
                        copiedRefID = submitted.reportId
                    } label: {
                        Label(
                            copiedRefID == submitted.reportId ? "Copied Reference" : "Copy Report Reference",
                            systemImage: copiedRefID == submitted.reportId ? "checkmark" : "link"
                        )
                        .font(.system(size: 12, weight: .semibold, design: .rounded))
                        .padding(.horizontal, 12)
                        .padding(.vertical, 7)
                    }
                    .buttonStyle(.plain)
                    .oneiosGlassCapsule(tint: .green, interactive: true)
                }
                .padding(14)
                .frame(maxWidth: .infinity, alignment: .leading)
                .oneiosGlassCard(cornerRadius: 20, tint: .green)
            )

        case .standaloneFallback(let reason, let draftJSON):
            return AnyView(
                VStack(alignment: .leading, spacing: 8) {
                    HStack(spacing: 8) {
                        Image(systemName: "info.circle.fill")
                            .foregroundStyle(.orange)
                        Text("Standalone Draft Fallback")
                            .font(.system(size: 14, weight: .bold, design: .rounded))
                    }
                    Text(reason)
                        .font(.system(size: 12, design: .rounded))
                        .foregroundStyle(.secondary)
                    Button {
                        copyReportJSON(draftJSON)
                    } label: {
                        Label("Copy Report JSON Draft", systemImage: "doc.on.doc")
                            .font(.system(size: 12, weight: .semibold, design: .rounded))
                            .padding(.horizontal, 12)
                            .padding(.vertical, 7)
                    }
                    .buttonStyle(.plain)
                    .oneiosGlassCapsule(tint: .orange, interactive: true)
                }
                .padding(14)
                .frame(maxWidth: .infinity, alignment: .leading)
                .oneiosGlassCard(cornerRadius: 20, tint: .orange)
            )

        case .failed(let message, let draftJSON):
            return AnyView(
                VStack(alignment: .leading, spacing: 8) {
                    HStack(spacing: 8) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(.red)
                        Text("Could Not Send Report")
                            .font(.system(size: 14, weight: .bold, design: .rounded))
                    }
                    Text(message)
                        .font(.system(size: 12, design: .rounded))
                        .foregroundStyle(.secondary)
                    Button {
                        copyReportJSON(draftJSON)
                    } label: {
                        Label("Copy Report JSON Fallback", systemImage: "doc.on.doc")
                            .font(.system(size: 12, weight: .semibold, design: .rounded))
                            .padding(.horizontal, 12)
                            .padding(.vertical, 7)
                    }
                    .buttonStyle(.plain)
                    .oneiosGlassCapsule(tint: .orange, interactive: true)
                }
                .padding(14)
                .frame(maxWidth: .infinity, alignment: .leading)
                .oneiosGlassCard(cornerRadius: 20, tint: .red)
            )
        }
    }

    // MARK: - Persisted Report IDs (up to 12)

    private var submittedReportsCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Label("Recent Reports", systemImage: "clock.arrow.circlepath")
                    .font(.system(size: 14.5, weight: .semibold, design: .rounded))
                Spacer()
                Text("\(savedReportIDs.count)/\(OneiOSTrackerReport.maxSavedReports) saved")
                    .font(.system(size: 11, weight: .semibold, design: .rounded))
                    .foregroundStyle(.secondary)
            }

            ForEach(savedReportIDs, id: \.self) { id in
                let status = statusByReportID[id]
                let statusErr = statusErrorByReportID[id]
                let loading = loadingStatusIDs.contains(id)

                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 8) {
                        Text("Report #\(id)")
                            .font(.system(size: 13, weight: .bold, design: .monospaced))
                        if let issue = status?.issueNumber {
                            Text("GitHub #\(issue)")
                                .font(.system(size: 11, weight: .semibold, design: .monospaced))
                                .foregroundStyle(.cyan)
                        }
                        if let state = status?.issueState {
                            Text(state.uppercased())
                                .font(.system(size: 10, weight: .bold, design: .monospaced))
                                .foregroundStyle(state == "open" ? Color.green : Color.secondary)
                        }
                        Spacer()
                        Button {
                            checkStatus(for: id)
                        } label: {
                            if loading {
                                ProgressView()
                                    .controlSize(.mini)
                            } else {
                                Label("Check", systemImage: "arrow.clockwise")
                                    .font(.system(size: 11, weight: .semibold, design: .rounded))
                            }
                        }
                        .buttonStyle(.plain)
                        .padding(.horizontal, 9)
                        .padding(.vertical, 5)
                        .oneiosGlassCapsule(interactive: true)
                        .disabled(loading)

                        Button {
                            savedReportIDs = service.historyStore.forget(id)
                        } label: {
                            Image(systemName: "trash")
                                .font(.system(size: 11, weight: .semibold))
                                .foregroundStyle(.secondary)
                                .padding(5)
                        }
                        .buttonStyle(.plain)
                    }

                    if let status {
                        HStack(spacing: 8) {
                            if !status.createdAt.isEmpty {
                                Text(status.createdAt)
                                    .font(.system(size: 10.5, design: .monospaced))
                                    .foregroundStyle(.secondary)
                            }
                            if !status.brokenExcerpt.isEmpty {
                                Text(status.brokenExcerpt)
                                    .font(.system(size: 11, design: .rounded))
                                    .foregroundStyle(.secondary)
                                    .lineLimit(2)
                            }
                        }
                    } else if let statusErr {
                        Text(statusErr)
                            .font(.system(size: 11, design: .rounded))
                            .foregroundStyle(.orange)
                    }
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .oneiosGlassCard(cornerRadius: 15)
            }
        }
        .padding(16)
        .oneiosGlassCard(cornerRadius: 24)
    }

    // MARK: - Actions

    private func submitAttestedReport() {
        guard !isSending else { return }
        let payload = draftPayload
        isSending = true
        sendOutcome = nil

        Task {
            let outcome = await service.sendAttestedReport(draftPayload: payload)
            self.sendOutcome = outcome
            self.savedReportIDs = service.historyStore.loadReportIDs()
            self.isSending = false
        }
    }

    private func checkStatus(for id: Int) {
        guard !loadingStatusIDs.contains(id) else { return }
        loadingStatusIDs.insert(id)
        statusErrorByReportID[id] = nil

        Task {
            let result = await service.fetchReportStatus(reportId: id)
            switch result {
            case .success(let status):
                statusByReportID[id] = status
            case .failure(let err):
                statusErrorByReportID[id] = err.message
            }
            loadingStatusIDs.remove(id)
        }
    }

    private func copyReportJSON(_ text: String) {
        copyText(text)
        copiedJSON = true
        Task {
            try? await Task.sleep(for: .seconds(2))
            copiedJSON = false
        }
    }

    private func copyText(_ text: String) {
        #if canImport(UIKit)
        UIPasteboard.general.string = text
        #endif
    }
}
