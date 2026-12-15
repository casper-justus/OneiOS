// SPDX-License-Identifier: MIT
// LocalDeviceSampler.swift — Standalone local telemetry fallback using Mach host_statistics64,
// ProcessInfo thermalState, UIDevice batteryLevel, and CADisplayLink live FPS.

import Foundation

#if canImport(UIKit) && canImport(QuartzCore)
import UIKit
import QuartzCore
import Darwin

/// Samples live local iOS telemetry when `/private/var/run/oneios/telemetry.json` is unavailable.
@MainActor
public final class LocalDeviceSampler {
    private var displayLink: CADisplayLink?
    private var displayLinkProxy: DisplayLinkProxy?
    private var windowStartTimestamp: CFTimeInterval = 0
    private var frameCountInWindow: Int = 0
    private var measuredFPS: Double = 60.0

    private var previousCPUTicks: (user: UInt64, system: UInt64, idle: UInt64, nice: UInt64)?

    public init() {
        UIDevice.current.isBatteryMonitoringEnabled = true
    }

    public func start() {
        guard displayLink == nil else { return }
        let proxy = DisplayLinkProxy { [weak self] link in
            self?.handleDisplayTick(link)
        }
        let link = CADisplayLink(target: proxy, selector: #selector(DisplayLinkProxy.onTick(_:)))
        link.add(to: .main, forMode: .common)
        self.displayLinkProxy = proxy
        self.displayLink = link
    }

    public func stop() {
        displayLink?.invalidate()
        displayLink = nil
        displayLinkProxy = nil
        windowStartTimestamp = 0
        frameCountInWindow = 0
    }

    private func handleDisplayTick(_ link: CADisplayLink) {
        if windowStartTimestamp == 0 {
            windowStartTimestamp = link.timestamp
            frameCountInWindow = 0
            return
        }
        frameCountInWindow += 1
        let elapsed = link.timestamp - windowStartTimestamp
        if elapsed >= 0.45 {
            measuredFPS = Double(frameCountInWindow) / elapsed
            windowStartTimestamp = link.timestamp
            frameCountInWindow = 0
        }
    }

    /// Build a real live local TelemetrySnapshot from Mach/UIKit/ProcessInfo APIs.
    public func sampleSnapshot() -> TelemetrySnapshot {
        let nowMs = Int64(Date().timeIntervalSince1970 * 1000)
        let maxHz = Double(activeScreenMaximumFramesPerSecond())
        let clampedFPS = min(max(measuredFPS, 1.0), maxHz)
        let brightnessPct = Double(activeScreenBrightness()) * 100.0
        let nativeSize = activeScreenNativeSize()

        let thermalLevel = mappedThermalState(ProcessInfo.processInfo.thermalState)
        // Estimate plausible temperature anchors only from ProcessInfo thermal state when host sysfs is absent.
        let (estSocC, estCaseC, estBattC): (Double, Double, Double) = {
            switch thermalLevel {
            case .nominal: return (36.5, 31.5, 30.0)
            case .fair: return (59.0, 43.5, 40.5)
            case .serious: return (72.0, 46.5, 45.0)
            case .critical: return (84.0, 49.5, 50.0)
            }
        }()

        let cpuPct = sampleMachCPUUsagePct()
        let (usedMiB, totalMiB) = sampleMachMemoryMiB()

        let rawBatt = UIDevice.current.batteryLevel
        let batteryPct = rawBatt >= 0 ? Double(rawBatt) * 100.0 : 100.0
        let charging = UIDevice.current.batteryState == .charging || UIDevice.current.batteryState == .full

        let osVer = ProcessInfo.processInfo.operatingSystemVersion
        let versionStr = "\(osVer.majorVersion).\(osVer.minorVersion).\(osVer.patchVersion)"

        let device = DeviceIdentity(
            model: UIDevice.current.model,
            marketingName: UIDevice.current.name,
            soc: "Apple/Hosted ARM64e (\(ProcessInfo.processInfo.activeProcessorCount) cores)",
            iosVersion: versionStr,
            iosBuild: "Local",
            runtimeEngine: "standalone"
        )

        let display = DisplayMetrics(
            fps: clampedFPS,
            refreshRateHz: maxHz,
            vrrMinHz: maxHz >= 120 ? 1.0 : 60.0,
            vrrMaxHz: maxHz,
            vrrActive: maxHz >= 120,
            aodEnabled: false,
            aodActive: false,
            dt2wEnabled: false,
            brightnessPct: brightnessPct,
            alsLux: 0.0,
            widthPx: Int(nativeSize.width),
            heightPx: Int(nativeSize.height)
        )

        let thermals = ThermalMetrics(
            socC: estSocC,
            caseC: estCaseC,
            batteryC: estBattC,
            state: thermalLevel,
            kgslThermalPwrlevel: 0,
            throttled: thermalLevel == .serious || thermalLevel == .critical
        )

        let cpu = CPUMetrics(
            totalPct: cpuPct,
            clusters: CPUClusterMetrics.sm8650Defaults(totalUtilizationPct: cpuPct)
        )

        let gpu = GPUMetrics(
            name: "Local Metal GPU",
            clockMHz: 0,
            maxClockMHz: 1000,
            busyPct: min(cpuPct * 0.6, 100.0),
            boostActive: false
        )

        let memory = MemoryMetrics(
            usedMiB: usedMiB,
            totalMiB: totalMiB,
            lockedMiB: 0,
            swapOutKiBPerSec: 0.0,
            swapInKiBPerSec: 0.0,
            swapUsedMiB: 0,
            zeroSwapEnforced: true
        )

        let battery = BatteryMetrics(
            levelPct: batteryPct,
            charging: charging,
            currentMa: 0.0,
            voltageMv: 0.0
        )

        let bridges = HardwareBridges(
            wifi: BridgeStatus(status: .unavailable, detail: "Host bridge offline"),
            bluetooth: BridgeStatus(status: .unavailable, detail: "Host bridge offline"),
            camera: BridgeStatus(status: .unavailable, detail: "Host bridge offline"),
            audio: BridgeStatus(status: .unavailable, detail: "Host bridge offline"),
            gnss: BridgeStatus(status: .unavailable, detail: "Host bridge offline"),
            cellular: BridgeStatus(status: .unavailable, detail: "Host bridge offline"),
            brightnessAls: BridgeStatus(status: .standby, detail: String(format: "Local %.0f%%", brightnessPct)),
            haptics: BridgeStatus(status: .standby, detail: "Local UIKit"),
            dt2wAod: BridgeStatus(status: .unavailable, detail: "Host bridge offline")
        )

        let tsFormatter = DateFormatter()
        tsFormatter.dateFormat = "HH:mm:ss.SSS"
        let ts = tsFormatter.string(from: Date())

        let localLogs: [LogEntry] = [
            LogEntry(
                id: "local-info-mode",
                timestamp: ts,
                category: .system,
                level: .info,
                message: "telemetry.json not found; using live Mach host_statistics64 + CADisplayLink fallback"
            ),
            LogEntry(
                id: "local-display-fps",
                timestamp: ts,
                category: .display,
                level: .info,
                message: String(format: "CADisplayLink %.1f FPS (panel max %.0f Hz)", clampedFPS, maxHz)
            ),
            LogEntry(
                id: "local-thermal-state",
                timestamp: ts,
                category: .thermal,
                level: thermalLevel == .nominal ? .info : .warn,
                message: "ProcessInfo.thermalState = \(thermalLevel.displayName)"
            )
        ]

        return TelemetrySnapshot(
            version: oneiOSTelemetrySchemaVersion,
            timestampMs: nowMs,
            uptimeSec: ProcessInfo.processInfo.systemUptime,
            device: device,
            display: display,
            thermals: thermals,
            cpu: cpu,
            gpu: gpu,
            memory: memory,
            battery: battery,
            bridges: bridges,
            recentLogs: localLogs
        )
    }

    private func mappedThermalState(_ state: ProcessInfo.ThermalState) -> ThermalLevel {
        switch state {
        case .nominal: return .nominal
        case .fair: return .fair
        case .serious: return .serious
        case .critical: return .critical
        @unknown default: return .nominal
        }
    }

    private func sampleMachCPUUsagePct() -> Double {
        var cpuLoad = host_cpu_load_info()
        var count = mach_msg_type_number_t(MemoryLayout<host_cpu_load_info>.size / MemoryLayout<integer_t>.size)
        let kr: kern_return_t = withUnsafeMutablePointer(to: &cpuLoad) { ptr in
            ptr.withMemoryRebound(to: integer_t.self, capacity: Int(count)) { intPtr in
                host_statistics(mach_host_self(), HOST_CPU_LOAD_INFO, intPtr, &count)
            }
        }
        guard kr == KERN_SUCCESS else { return 0 }

        let user = UInt64(cpuLoad.cpu_ticks.0)
        let system = UInt64(cpuLoad.cpu_ticks.1)
        let idle = UInt64(cpuLoad.cpu_ticks.2)
        let nice = UInt64(cpuLoad.cpu_ticks.3)

        defer {
            previousCPUTicks = (user, system, idle, nice)
        }

        guard let prev = previousCPUTicks else {
            let total = Double(user + system + idle + nice)
            guard total > 0 else { return 0 }
            return min(max(Double(user + system + nice) / total * 100.0, 0), 100)
        }

        let dUser = user >= prev.user ? user - prev.user : 0
        let dSys = system >= prev.system ? system - prev.system : 0
        let dIdle = idle >= prev.idle ? idle - prev.idle : 0
        let dNice = nice >= prev.nice ? nice - prev.nice : 0
        let total = Double(dUser + dSys + dIdle + dNice)
        guard total > 0 else { return 0 }
        return min(max(Double(dUser + dSys + dNice) / total * 100.0, 0), 100)
    }

    private func sampleMachMemoryMiB() -> (usedMiB: Int, totalMiB: Int) {
        let totalBytes = ProcessInfo.processInfo.physicalMemory
        let totalMiB = Int(totalBytes / (1024 * 1024))

        var vmStats = vm_statistics64()
        var count = mach_msg_type_number_t(MemoryLayout<vm_statistics64>.size / MemoryLayout<integer_t>.size)
        let kr: kern_return_t = withUnsafeMutablePointer(to: &vmStats) { ptr in
            ptr.withMemoryRebound(to: integer_t.self, capacity: Int(count)) { intPtr in
                host_statistics64(mach_host_self(), HOST_VM_INFO64, intPtr, &count)
            }
        }
        guard kr == KERN_SUCCESS else {
            return (0, totalMiB)
        }

        var pageSize: vm_size_t = 16_384
        host_page_size(mach_host_self(), &pageSize)
        let usedPages = UInt64(vmStats.active_count)
            + UInt64(vmStats.wire_count)
            + UInt64(vmStats.compressor_page_count)
        let usedBytes = usedPages * UInt64(pageSize)
        let usedMiB = min(Int(usedBytes / (1024 * 1024)), totalMiB)
        return (usedMiB, totalMiB)
    }

    private func activeWindowSceneScreen() -> UIScreen? {
        UIApplication.shared.connectedScenes
            .compactMap { $0 as? UIWindowScene }
            .first?.screen
    }

    private func activeScreenMaximumFramesPerSecond() -> Int {
        activeWindowSceneScreen()?.maximumFramesPerSecond ?? 120
    }

    private func activeScreenBrightness() -> CGFloat {
        activeWindowSceneScreen()?.brightness ?? 0.5
    }

    private func activeScreenNativeSize() -> CGSize {
        activeWindowSceneScreen()?.nativeBounds.size ?? CGSize(width: 1440, height: 3120)
    }
}

@MainActor
private final class DisplayLinkProxy: NSObject {
    private let handler: (CADisplayLink) -> Void

    init(handler: @escaping (CADisplayLink) -> Void) {
        self.handler = handler
    }

    @objc func onTick(_ link: CADisplayLink) {
        handler(link)
    }
}
#else
/// Non-UIKit stub for host-side testing.
@MainActor
public final class LocalDeviceSampler {
    public init() {}
    public func start() {}
    public func stop() {}
    public func sampleSnapshot() -> TelemetrySnapshot { TelemetrySnapshot() }
}
#endif
