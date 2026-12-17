// SPDX-License-Identifier: MIT
// TelemetryStore.swift — Observable MainActor state coordinating live telemetry polling,
// 120-sample Swift Charts history, Dynamic Island persistence, logs, and Return to Android.

import Foundation
import Observation

@MainActor
@Observable
public final class TelemetryStore {
    public var snapshot: TelemetrySnapshot
    public var source: TelemetrySource = .localFallback
    public var history = TelemetryHistoryBuffer(capacity: TelemetryHistoryBuffer.defaultCapacity)
    public var logs: [LogEntry] = []
    public var isPaused: Bool = false

    public var islandPreferences: DynamicIslandPreferences
    public var islandSaveOutcome: IslandSaveOutcome?

    public var isReturningToAndroid: Bool = false
    public var returnResult: ReturnToAndroidResult?

    public var isImportingWifi: Bool = false
    public var importWifiResult: ImportWifiResult?

    public var lastUpdated: Date = Date()

    public var hostControlClient: OneiOSControlClient { controlClient }

    private let controlClient: OneiOSControlClient
    private let islandStore: IslandPreferencesStore
    private let localSampler: LocalDeviceSampler
    private var pollingTask: Task<Void, Never>?
    @ObservationIgnored private var pendingIslandPreview: DispatchWorkItem?

    public init(
        controlClient: OneiOSControlClient = OneiOSControlClient(),
        islandStore: IslandPreferencesStore = IslandPreferencesStore(),
        localSampler: LocalDeviceSampler = LocalDeviceSampler()
    ) {
        self.controlClient = controlClient
        self.islandStore = islandStore
        self.localSampler = localSampler
        self.islandPreferences = islandStore.load()
        self.snapshot = TelemetrySnapshot()
    }

    public func start() {
        localSampler.start()
        guard pollingTask == nil else { return }

        pollingTask = Task { [weak self] in
            guard let self else { return }
            await self.refreshNow()
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(500))
                if Task.isCancelled { break }
                if !self.isPaused {
                    await self.refreshNow()
                }
            }
        }
    }

    public func stop() {
        pollingTask?.cancel()
        pollingTask = nil
        localSampler.stop()
    }

    public func togglePause() {
        isPaused.toggle()
        if !isPaused {
            Task { await refreshNow() }
        }
    }

    public func refreshNow() async {
        let client = self.controlClient
        let (hostSnap, fileLogs) = await Task.detached(priority: .utility) {
            let snap = client.readHostTelemetry()
            let recent = client.readRecentLogEntries(maxLines: 250)
            return (snap, recent)
        }.value

        let now = Date()
        if let hostSnap {
            self.snapshot = hostSnap
            self.source = .hostBridge
            self.logs = OneiOSControlClient.mergeLogs(
                telemetryLogs: hostSnap.recentLogs,
                fileLogs: fileLogs,
                limit: 300
            )
        } else {
            let localSnap = localSampler.sampleSnapshot()
            self.snapshot = localSnap
            self.source = .localFallback
            self.logs = OneiOSControlClient.mergeLogs(
                telemetryLogs: localSnap.recentLogs,
                fileLogs: fileLogs,
                limit: 300
            )
        }

        self.lastUpdated = now
        self.history.append(self.snapshot, at: now)
    }

    public func updateIslandMode(_ mode: DynamicIslandMode) {
        islandPreferences.mode = mode
        islandPreferences.deviceProfile = mode == .standard ? "iphone18_2" : "samsung_ultra"
        persistIslandPreferences()
    }

    public func persistIslandPreferences() {
        pendingIslandPreview?.cancel()
        pendingIslandPreview = nil
        let outcome = islandStore.save(islandPreferences)
        self.islandSaveOutcome = outcome
    }

    func scheduleIslandPreview() {
        guard pendingIslandPreview == nil else { return }
        let update = DispatchWorkItem { [weak self] in
            guard let self else { return }
            self.pendingIslandPreview = nil
            _ = self.islandStore.save(self.islandPreferences, preview: true)
        }
        pendingIslandPreview = update
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(125), execute: update)
    }

    public func resetIslandToUltraDefaults() {
        islandPreferences = .samsungUltraDefault()
        persistIslandPreferences()
    }

    public func triggerReturnToAndroid() {
        guard !isReturningToAndroid else { return }
        isReturningToAndroid = true
        let client = self.controlClient

        Task {
            let result = await Task.detached(priority: .userInitiated) {
                client.requestReturnToAndroid()
            }.value
            self.returnResult = result
            self.isReturningToAndroid = false
        }
    }

    public func triggerImportSavedWifiNetworks() {
        guard !isImportingWifi else { return }
        isImportingWifi = true
        let client = self.controlClient

        Task {
            let result = await Task.detached(priority: .userInitiated) {
                client.requestImportSavedWifiNetworks()
            }.value
            self.importWifiResult = result
            self.isImportingWifi = false
        }
    }

    public func filteredLogs(category: LogCategory, searchText: String) -> [LogEntry] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return logs.filter { entry in
            let matchesCategory = (category == .all) || (entry.category == category)
            if !matchesCategory { return false }
            if query.isEmpty { return true }
            return entry.message.lowercased().contains(query)
                || entry.category.title.lowercased().contains(query)
                || entry.timestamp.lowercased().contains(query)
        }
    }

    /// Formatted diagnostic snapshot for export / copy-to-clipboard.
    public func diagnosticSnapshotReport() -> String {
        let iso = ISO8601DateFormatter().string(from: lastUpdated)
        var lines: [String] = []
        lines.append("OneiOS Diagnostic Snapshot (\(iso))")
        lines.append("Source: \(source.label)")
        lines.append("Device: \(snapshot.device.marketingName) (\(snapshot.device.model)) | \(snapshot.device.soc)")
        lines.append("iOS: \(snapshot.device.iosVersion) (\(snapshot.device.iosBuild)) | Engine: \(snapshot.device.runtimeEngine)")
        lines.append(String(
            format: "Display: %.1f FPS | %.0f Hz (VRR %.0f-%.0f Hz, active=%@) | AOD=%@ | DT2W=%@",
            snapshot.display.fps,
            snapshot.display.refreshRateHz,
            snapshot.display.vrrMinHz,
            snapshot.display.vrrMaxHz,
            snapshot.display.vrrActive ? "yes" : "no",
            snapshot.display.aodEnabled ? "on" : "off",
            snapshot.display.dt2wEnabled ? "on" : "off"
        ))
        lines.append(String(
            format: "Thermals: %@ | SoC %.1f C | Case %.1f C | Battery %.1f C | KGSL thermLvl=%d",
            snapshot.thermals.state.displayName,
            snapshot.thermals.socC,
            snapshot.thermals.caseC,
            snapshot.thermals.batteryC,
            snapshot.thermals.kgslThermalPwrlevel
        ))
        let clustersSummary = snapshot.cpu.clusters.map {
            "\($0.name)(\($0.cpus))=\($0.clockMHz)MHz/\(Int($0.utilizationPct))%"
        }.joined(separator: ", ")
        lines.append(String(format: "CPU: %.1f%% | %@", snapshot.cpu.totalPct, clustersSummary))
        lines.append(String(
            format: "GPU: %@ | %d/%d MHz | busy %.1f%% | boost=%@",
            snapshot.gpu.name,
            snapshot.gpu.clockMHz,
            snapshot.gpu.maxClockMHz,
            snapshot.gpu.busyPct,
            snapshot.gpu.boostActive ? "on" : "off"
        ))
        lines.append(String(
            format: "RAM: %d/%d MiB (locked %d MiB) | Swap out %.1f KiB/s (zero-swap=%@)",
            snapshot.memory.usedMiB,
            snapshot.memory.totalMiB,
            snapshot.memory.lockedMiB,
            snapshot.memory.swapOutKiBPerSec,
            snapshot.memory.zeroSwapEnforced ? "yes" : "no"
        ))
        lines.append("Island: mode=\(islandPreferences.mode.rawValue), topOffsetPt=\(String(format: "%.1f", islandPreferences.topOffsetPt)), compactScale=\(String(format: "%.2f", islandPreferences.compactScale))")
        lines.append("")
        lines.append("Raw Telemetry JSON:")
        lines.append(snapshot.encodePrettyJSON())
        return lines.joined(separator: "\n")
    }
}
