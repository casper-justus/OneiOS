// SPDX-License-Identifier: MIT
// TelemetryModel.swift — Shared OneiOS telemetry schema (v1), rolling chart history,
// thermal classification, and diagnostic snapshot formatting.

import Foundation

/// Schema version shared between host `control_link.rs` and the OneiOS companion app.
public let oneiOSTelemetrySchemaVersion = 1

/// Canonical runtime IPC and telemetry paths shared with the host bridge.
public enum OneiOSPaths {
    public static let runtimeDirectory = "/private/var/run/oneios"
    public static let telemetryJSON = "/private/var/run/oneios/telemetry.json"
    public static let controlSocket = "/private/var/run/oneios/control.sock"
    public static let returnRequest = "/private/var/run/oneios/return.request"
    public static let attestRequest = "/private/var/run/oneios/attest.request"
    public static let attestResponse = "/private/var/run/oneios/attest.response.json"
    public static let importWifiRequest = "/private/var/run/oneios/import_wifi.request"
    public static let recentLog = "/private/var/run/oneios/recent.log"
    public static let islandPreferencesPlist = "/private/var/mobile/Library/Preferences/com.oneios.island.plist"
    public static let islandDarwinNotification = "org.oneios.island.changed"
    public static let islandPreferenceDomain = "com.oneios.island"
}

/// Source of the currently displayed telemetry snapshot.
public enum TelemetrySource: String, Codable, Sendable, Equatable {
    case hostBridge = "host_bridge"
    case localFallback = "local_fallback"

    public var label: String {
        switch self {
        case .hostBridge: return "Host Bridge Live"
        case .localFallback: return "Standalone Local"
        }
    }

    public var symbolName: String {
        switch self {
        case .hostBridge: return "antenna.radiowaves.left.and.right"
        case .localFallback: return "iphone"
        }
    }
}

/// Unified thermal state aligned with Apple ProcessInfo.ThermalState and OneiOS host thermal tiers.
public enum ThermalLevel: String, Codable, Sendable, CaseIterable, Equatable {
    case nominal
    case fair
    case serious
    case critical

    public var displayName: String {
        switch self {
        case .nominal: return "Nominal"
        case .fair: return "Fair"
        case .serious: return "Serious"
        case .critical: return "Critical"
        }
    }

    public var symbolName: String {
        switch self {
        case .nominal: return "thermometer.low"
        case .fair: return "thermometer.medium"
        case .serious: return "thermometer.high"
        case .critical: return "flame.fill"
        }
    }

    /// Classify temperature when explicit host thermal state is absent.
    /// Thresholds match OneiOS `kgsl_boost.rs` (Warm >= 43 C case / 46 C batt, Hot >= 46 C / 49 C, Critical >= 49 C / 52 C).
    public static func classify(socC: Double, caseC: Double, batteryC: Double) -> ThermalLevel {
        if caseC >= 49.0 || batteryC >= 52.0 || socC >= 82.0 {
            return .critical
        }
        if caseC >= 46.0 || batteryC >= 49.0 || socC >= 70.0 {
            return .serious
        }
        if caseC >= 43.0 || batteryC >= 46.0 || socC >= 58.0 {
            return .fair
        }
        return .nominal
    }
}

/// Operational status of a OneiOS hardware bridge.
public enum BridgeHealth: String, Codable, Sendable, Equatable {
    case online
    case standby
    case degraded
    case offline
    case unavailable

    public var displayName: String {
        switch self {
        case .online: return "Online"
        case .standby: return "Standby"
        case .degraded: return "Degraded"
        case .offline: return "Offline"
        case .unavailable: return "Standalone"
        }
    }
}

/// Log category matching Logs & Debug filter chips.
public enum LogCategory: String, Codable, Sendable, CaseIterable, Identifiable, Equatable {
    case all = "all"
    case thermal = "thermal"
    case display = "display"
    case wifi = "wifi"
    case bt = "bt"
    case camera = "camera"
    case cellular = "cellular"
    case gps = "gps"
    case system = "system"

    public var id: String { rawValue }

    /// Filter chips displayed in Logs & Debug.
    public static let filterChips: [LogCategory] = [
        .all, .thermal, .display, .wifi, .bt, .camera, .cellular, .gps
    ]

    public var title: String {
        switch self {
        case .all: return "All"
        case .thermal: return "Thermal"
        case .display: return "Display"
        case .wifi: return "Wi-Fi"
        case .bt: return "BT"
        case .camera: return "Camera"
        case .cellular: return "Cellular"
        case .gps: return "GPS"
        case .system: return "System"
        }
    }

    public var symbolName: String {
        switch self {
        case .all: return "line.3.horizontal.decrease.circle"
        case .thermal: return "thermometer.medium"
        case .display: return "display"
        case .wifi: return "wifi"
        case .bt: return "dot.radiowaves.left.and.right"
        case .camera: return "camera"
        case .cellular: return "antenna.radiowaves.left.and.right"
        case .gps: return "location"
        case .system: return "terminal"
        }
    }

    /// Infer category from a raw host/guest log line.
    public static func infer(from line: String) -> LogCategory {
        let lower = line.lowercased()
        if lower.contains("thermal") || lower.contains("case=") || lower.contains("batt=") || lower.contains("soc=") || lower.contains("temp") {
            return .thermal
        }
        if lower.contains("display") || lower.contains("scanout") || lower.contains("vrr") || lower.contains("fps") || lower.contains("kgsl") || lower.contains("aod") || lower.contains("dt2w") || lower.contains("panel") || lower.contains("frame:") {
            return .display
        }
        if lower.contains("wifi") || lower.contains("wi-fi") || lower.contains("wlan") || lower.contains("net_uplink") {
            return .wifi
        }
        if lower.contains("bluetooth") || lower.contains("bt_link") || lower.contains("bt:") || lower.contains("[bt]") || lower.contains("hci") {
            return .bt
        }
        if lower.contains("camera") || lower.contains("avcapture") || lower.contains("isp") {
            return .camera
        }
        if lower.contains("cellular") || lower.contains("baseband") || lower.contains("commcenter") || lower.contains("ril") || lower.contains("modem") || lower.contains("onecell") {
            return .cellular
        }
        if lower.contains("gps") || lower.contains("gnss") || lower.contains("locationd") {
            return .gps
        }
        return .system
    }
}

public enum LogSeverity: String, Codable, Sendable, Equatable {
    case debug
    case info
    case warn
    case error

    public static func infer(from line: String) -> LogSeverity {
        let lower = line.lowercased()
        if lower.contains("error") || lower.contains("panic") || lower.contains("fatal") || lower.contains("failed") {
            return .error
        }
        if lower.contains("warn") || lower.contains("throttle") || lower.contains("degraded") || lower.contains("timeout") {
            return .warn
        }
        if lower.contains("debug") || lower.contains("trace") {
            return .debug
        }
        return .info
    }
}

public struct LogEntry: Codable, Sendable, Identifiable, Equatable {
    public let id: String
    public let timestamp: String
    public let category: LogCategory
    public let level: LogSeverity
    public let message: String

    enum CodingKeys: String, CodingKey {
        case timestamp
        case category
        case level
        case message
    }

    public init(
        id: String? = nil,
        timestamp: String,
        category: LogCategory,
        level: LogSeverity,
        message: String
    ) {
        self.timestamp = timestamp
        self.category = category
        self.level = level
        self.message = message
        self.id = id ?? "\(timestamp)|\(category.rawValue)|\(message)"
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let timestamp = try container.decodeIfPresent(String.self, forKey: .timestamp) ?? ""
        let message = try container.decodeIfPresent(String.self, forKey: .message) ?? ""
        let rawCat = try container.decodeIfPresent(String.self, forKey: .category)?.lowercased()
        let category = rawCat.flatMap(LogCategory.init(rawValue:)) ?? LogCategory.infer(from: message)
        let rawLevel = try container.decodeIfPresent(String.self, forKey: .level)?.lowercased()
        let level = rawLevel.flatMap(LogSeverity.init(rawValue:)) ?? LogSeverity.infer(from: message)
        self.init(timestamp: timestamp, category: category, level: level, message: message)
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(timestamp, forKey: .timestamp)
        try container.encode(category.rawValue, forKey: .category)
        try container.encode(level.rawValue, forKey: .level)
        try container.encode(message, forKey: .message)
    }
}

public struct DeviceIdentity: Codable, Sendable, Equatable {
    public let model: String
    public let marketingName: String
    public let soc: String
    public let iosVersion: String
    public let iosBuild: String
    public let runtimeEngine: String

    public init(
        model: String = "SM-S928B",
        marketingName: String = "Galaxy S24 Ultra",
        soc: String = "Snapdragon 8 Gen 3 (SM8650)",
        iosVersion: String = "27.0.1",
        iosBuild: String = "24A446",
        runtimeEngine: String = "ikernel"
    ) {
        self.model = model
        self.marketingName = marketingName
        self.soc = soc
        self.iosVersion = iosVersion
        self.iosBuild = iosBuild
        self.runtimeEngine = runtimeEngine
    }
}

public struct DisplayMetrics: Codable, Sendable, Equatable {
    public let fps: Double
    public let refreshRateHz: Double
    public let vrrMinHz: Double
    public let vrrMaxHz: Double
    public let vrrActive: Bool
    public let aodEnabled: Bool
    public let aodActive: Bool
    public let dt2wEnabled: Bool
    public let brightnessPct: Double
    public let alsLux: Double
    public let widthPx: Int
    public let heightPx: Int

    public init(
        fps: Double = 60.0,
        refreshRateHz: Double = 120.0,
        vrrMinHz: Double = 1.0,
        vrrMaxHz: Double = 120.0,
        vrrActive: Bool = true,
        aodEnabled: Bool = true,
        aodActive: Bool = false,
        dt2wEnabled: Bool = true,
        brightnessPct: Double = 55.0,
        alsLux: Double = 0.0,
        widthPx: Int = 1440,
        heightPx: Int = 3120
    ) {
        self.fps = fps
        self.refreshRateHz = refreshRateHz
        self.vrrMinHz = vrrMinHz
        self.vrrMaxHz = vrrMaxHz
        self.vrrActive = vrrActive
        self.aodEnabled = aodEnabled
        self.aodActive = aodActive
        self.dt2wEnabled = dt2wEnabled
        self.brightnessPct = brightnessPct
        self.alsLux = alsLux
        self.widthPx = widthPx
        self.heightPx = heightPx
    }
}

public struct ThermalMetrics: Codable, Sendable, Equatable {
    public let socC: Double
    public let caseC: Double
    public let batteryC: Double
    public let state: ThermalLevel
    public let kgslThermalPwrlevel: Int
    public let throttled: Bool

    public init(
        socC: Double = 36.0,
        caseC: Double = 32.0,
        batteryC: Double = 31.0,
        state: ThermalLevel? = nil,
        kgslThermalPwrlevel: Int = 0,
        throttled: Bool = false
    ) {
        self.socC = socC
        self.caseC = caseC
        self.batteryC = batteryC
        self.state = state ?? ThermalLevel.classify(socC: socC, caseC: caseC, batteryC: batteryC)
        self.kgslThermalPwrlevel = kgslThermalPwrlevel
        self.throttled = throttled
    }
}

public struct CPUClusterMetrics: Codable, Sendable, Identifiable, Equatable {
    public let id: String
    public let name: String
    public let cpus: String
    public let clockMHz: Int
    public let maxClockMHz: Int
    public let utilizationPct: Double

    public init(
        id: String,
        name: String,
        cpus: String,
        clockMHz: Int,
        maxClockMHz: Int,
        utilizationPct: Double
    ) {
        self.id = id
        self.name = name
        self.cpus = cpus
        self.clockMHz = clockMHz
        self.maxClockMHz = maxClockMHz
        self.utilizationPct = utilizationPct
    }

    public var clockFraction: Double {
        guard maxClockMHz > 0 else { return 0 }
        return min(max(Double(clockMHz) / Double(maxClockMHz), 0), 1)
    }

    /// Default Snapdragon 8 Gen 3 (SM8650, Galaxy S24 Ultra) cluster topology.
    public static func sm8650Defaults(totalUtilizationPct: Double = 0) -> [CPUClusterMetrics] {
        [
            CPUClusterMetrics(
                id: "little",
                name: "Little",
                cpus: "cpu0-1",
                clockMHz: 0,
                maxClockMHz: 2265,
                utilizationPct: totalUtilizationPct
            ),
            CPUClusterMetrics(
                id: "mid",
                name: "Mid",
                cpus: "cpu2-4",
                clockMHz: 0,
                maxClockMHz: 2956,
                utilizationPct: totalUtilizationPct
            ),
            CPUClusterMetrics(
                id: "big",
                name: "Big",
                cpus: "cpu5-6",
                clockMHz: 0,
                maxClockMHz: 3148,
                utilizationPct: totalUtilizationPct
            ),
            CPUClusterMetrics(
                id: "prime",
                name: "Prime",
                cpus: "cpu7",
                clockMHz: 0,
                maxClockMHz: 3398,
                utilizationPct: totalUtilizationPct
            )
        ]
    }
}

public struct CPUMetrics: Codable, Sendable, Equatable {
    public let totalPct: Double
    public let clusters: [CPUClusterMetrics]

    public init(totalPct: Double = 0, clusters: [CPUClusterMetrics] = CPUClusterMetrics.sm8650Defaults()) {
        self.totalPct = totalPct
        self.clusters = clusters
    }

    public var primeUtilizationPct: Double {
        clusters.first(where: { $0.id == "prime" })?.utilizationPct ?? totalPct
    }
}

public struct GPUMetrics: Codable, Sendable, Equatable {
    public let name: String
    public let clockMHz: Int
    public let maxClockMHz: Int
    public let busyPct: Double
    public let boostActive: Bool

    public init(
        name: String = "Adreno 750 (KGSL)",
        clockMHz: Int = 0,
        maxClockMHz: Int = 1000,
        busyPct: Double = 0,
        boostActive: Bool = false
    ) {
        self.name = name
        self.clockMHz = clockMHz
        self.maxClockMHz = maxClockMHz
        self.busyPct = busyPct
        self.boostActive = boostActive
    }
}

public struct MemoryMetrics: Codable, Sendable, Equatable {
    public let usedMiB: Int
    public let totalMiB: Int
    public let lockedMiB: Int
    public let swapOutKiBPerSec: Double
    public let swapInKiBPerSec: Double
    public let swapUsedMiB: Int
    public let zeroSwapEnforced: Bool

    public init(
        usedMiB: Int = 0,
        totalMiB: Int = 11468,
        lockedMiB: Int = 0,
        swapOutKiBPerSec: Double = 0.0,
        swapInKiBPerSec: Double = 0.0,
        swapUsedMiB: Int = 0,
        zeroSwapEnforced: Bool = true
    ) {
        self.usedMiB = usedMiB
        self.totalMiB = totalMiB
        self.lockedMiB = lockedMiB
        self.swapOutKiBPerSec = swapOutKiBPerSec
        self.swapInKiBPerSec = swapInKiBPerSec
        self.swapUsedMiB = swapUsedMiB
        self.zeroSwapEnforced = zeroSwapEnforced
    }

    public var usedFraction: Double {
        guard totalMiB > 0 else { return 0 }
        return min(max(Double(usedMiB) / Double(totalMiB), 0), 1)
    }

    public var usedGiB: Double { Double(usedMiB) / 1024.0 }
    public var totalGiB: Double { Double(totalMiB) / 1024.0 }
}

public struct BatteryMetrics: Codable, Sendable, Equatable {
    public let levelPct: Double
    public let charging: Bool
    public let currentMa: Double
    public let voltageMv: Double

    public init(
        levelPct: Double = 100.0,
        charging: Bool = false,
        currentMa: Double = 0.0,
        voltageMv: Double = 4000.0
    ) {
        self.levelPct = levelPct
        self.charging = charging
        self.currentMa = currentMa
        self.voltageMv = voltageMv
    }
}

public struct BridgeStatus: Codable, Sendable, Equatable {
    public let status: BridgeHealth
    public let detail: String

    public init(status: BridgeHealth = .unavailable, detail: String = "No bridge data") {
        self.status = status
        self.detail = detail
    }
}

public struct HardwareBridges: Codable, Sendable, Equatable {
    public let wifi: BridgeStatus
    public let bluetooth: BridgeStatus
    public let camera: BridgeStatus
    public let audio: BridgeStatus
    public let gnss: BridgeStatus
    public let cellular: BridgeStatus
    public let brightnessAls: BridgeStatus
    public let haptics: BridgeStatus
    public let dt2wAod: BridgeStatus

    public init(
        wifi: BridgeStatus = BridgeStatus(),
        bluetooth: BridgeStatus = BridgeStatus(),
        camera: BridgeStatus = BridgeStatus(),
        audio: BridgeStatus = BridgeStatus(),
        gnss: BridgeStatus = BridgeStatus(),
        cellular: BridgeStatus = BridgeStatus(),
        brightnessAls: BridgeStatus = BridgeStatus(),
        haptics: BridgeStatus = BridgeStatus(),
        dt2wAod: BridgeStatus = BridgeStatus()
    ) {
        self.wifi = wifi
        self.bluetooth = bluetooth
        self.camera = camera
        self.audio = audio
        self.gnss = gnss
        self.cellular = cellular
        self.brightnessAls = brightnessAls
        self.haptics = haptics
        self.dt2wAod = dt2wAod
    }

    public struct Descriptor: Identifiable, Sendable {
        public let id: String
        public let title: String
        public let symbolName: String
        public let status: BridgeStatus
    }

    public var allDescriptors: [Descriptor] {
        [
            Descriptor(id: "wifi", title: "Wi-Fi", symbolName: "wifi", status: wifi),
            Descriptor(id: "bluetooth", title: "Bluetooth", symbolName: "dot.radiowaves.left.and.right", status: bluetooth),
            Descriptor(id: "camera", title: "Camera", symbolName: "camera.fill", status: camera),
            Descriptor(id: "audio", title: "Audio", symbolName: "speaker.wave.2.fill", status: audio),
            Descriptor(id: "gnss", title: "GNSS / GPS", symbolName: "location.fill", status: gnss),
            Descriptor(id: "cellular", title: "Cellular", symbolName: "antenna.radiowaves.left.and.right", status: cellular),
            Descriptor(id: "brightnessAls", title: "Brightness / ALS", symbolName: "sun.max.fill", status: brightnessAls),
            Descriptor(id: "haptics", title: "Haptics", symbolName: "iphone.radiowaves.left.and.right", status: haptics),
            Descriptor(id: "dt2wAod", title: "DT2W / AOD", symbolName: "hand.tap.fill", status: dt2wAod)
        ]
    }
}

/// Top-level JSON telemetry payload read from `/private/var/run/oneios/telemetry.json` (schema v1).
public struct TelemetrySnapshot: Codable, Sendable, Equatable {
    public let version: Int
    public let timestampMs: Int64
    public let uptimeSec: Double
    public let device: DeviceIdentity
    public let display: DisplayMetrics
    public let thermals: ThermalMetrics
    public let cpu: CPUMetrics
    public let gpu: GPUMetrics
    public let memory: MemoryMetrics
    public let battery: BatteryMetrics
    public let bridges: HardwareBridges
    public let recentLogs: [LogEntry]

    enum CodingKeys: String, CodingKey {
        case version
        case timestampMs
        case uptimeSec
        case device
        case display
        case thermals
        case cpu
        case gpu
        case memory
        case battery
        case bridges
        case recentLogs
    }

    public init(
        version: Int = oneiOSTelemetrySchemaVersion,
        timestampMs: Int64 = Int64(Date().timeIntervalSince1970 * 1000),
        uptimeSec: Double = ProcessInfo.processInfo.systemUptime,
        device: DeviceIdentity = DeviceIdentity(),
        display: DisplayMetrics = DisplayMetrics(),
        thermals: ThermalMetrics = ThermalMetrics(),
        cpu: CPUMetrics = CPUMetrics(),
        gpu: GPUMetrics = GPUMetrics(),
        memory: MemoryMetrics = MemoryMetrics(),
        battery: BatteryMetrics = BatteryMetrics(),
        bridges: HardwareBridges = HardwareBridges(),
        recentLogs: [LogEntry] = []
    ) {
        self.version = version
        self.timestampMs = timestampMs
        self.uptimeSec = uptimeSec
        self.device = device
        self.display = display
        self.thermals = thermals
        self.cpu = cpu
        self.gpu = gpu
        self.memory = memory
        self.battery = battery
        self.bridges = bridges
        self.recentLogs = recentLogs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.version = try c.decodeIfPresent(Int.self, forKey: .version) ?? oneiOSTelemetrySchemaVersion
        self.timestampMs = try c.decodeIfPresent(Int64.self, forKey: .timestampMs)
            ?? Int64(Date().timeIntervalSince1970 * 1000)
        self.uptimeSec = try c.decodeIfPresent(Double.self, forKey: .uptimeSec) ?? 0
        self.device = try c.decodeIfPresent(DeviceIdentity.self, forKey: .device) ?? DeviceIdentity()
        self.display = try c.decodeIfPresent(DisplayMetrics.self, forKey: .display) ?? DisplayMetrics()
        self.thermals = try c.decodeIfPresent(ThermalMetrics.self, forKey: .thermals) ?? ThermalMetrics()
        self.cpu = try c.decodeIfPresent(CPUMetrics.self, forKey: .cpu) ?? CPUMetrics()
        self.gpu = try c.decodeIfPresent(GPUMetrics.self, forKey: .gpu) ?? GPUMetrics()
        self.memory = try c.decodeIfPresent(MemoryMetrics.self, forKey: .memory) ?? MemoryMetrics()
        self.battery = try c.decodeIfPresent(BatteryMetrics.self, forKey: .battery) ?? BatteryMetrics()
        self.bridges = try c.decodeIfPresent(HardwareBridges.self, forKey: .bridges) ?? HardwareBridges()
        self.recentLogs = try c.decodeIfPresent([LogEntry].self, forKey: .recentLogs) ?? []
    }

    public static func decode(from data: Data) throws -> TelemetrySnapshot {
        let decoder = JSONDecoder()
        // Primary: decode exact snake_case v1 payload emitted by `runtime/xnuhost/src/ikernel_host/control_link.rs`.
        if let rawObj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
           rawObj["timestamp_ms"] != nil || rawObj["thermal"] != nil || rawObj["device"] is String {
            let host = try decoder.decode(ControlLinkHostSnapshot.self, from: data)
            return host.toTelemetrySnapshot()
        }
        return try decoder.decode(TelemetrySnapshot.self, from: data)
    }

    public func encodePrettyJSON() -> String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        guard let data = try? encoder.encode(self),
              let text = String(data: data, encoding: .utf8) else {
            return "{}"
        }
        return text
    }
}

/// Exact snake_case wire format serialized by `runtime/xnuhost/src/ikernel_host/control_link.rs`
/// into `/private/var/run/oneios/telemetry.json` (version 1).
private struct ControlLinkHostSnapshot: Decodable {
    struct HostDisplay: Decodable {
        let width: Int?
        let height: Int?
        let scale: Int?
        let target_hz: Int?
        let fps: Double?
        let vrr: Bool?
        let aod: Bool?
        let dt2w: Bool?
    }

    struct HostThermal: Decodable {
        let state: String?
        let soc_c: Double?
        let case_c: Double?
        let battery_c: Double?
        let battery_pct: Int?
        let battery_ma: Int64?
    }

    struct HostCluster: Decodable {
        let name: String
        let busy_pct: Double?
        let freq_mhz: Int?
        let max_mhz: Int?
    }

    struct HostCPU: Decodable {
        let total_pct: Double?
        let clusters: [HostCluster]?
    }

    struct HostGPU: Decodable {
        let freq_mhz: Int?
        let max_mhz: Int?
        let busy_pct: Double?
    }

    struct HostMemory: Decodable {
        let used_mib: Int?
        let total_mib: Int?
        let swap_out_kib_s: Double?
    }

    struct HostBridges: Decodable {
        let wifi: String?
        let bt: String?
        let camera: String?
        let audio: String?
        let gnss: String?
        let baseband: String?
        let brightness: String?
        let haptics: String?
    }

    let version: Int?
    let timestamp_ms: Int64?
    let uptime_s: Double?
    let device: String?
    let engine: String?
    let display: HostDisplay?
    let thermal: HostThermal?
    let cpu: HostCPU?
    let gpu: HostGPU?
    let memory: HostMemory?
    let bridges: HostBridges?

    func toTelemetrySnapshot() -> TelemetrySnapshot {
        let rawDevice = device ?? "SM-S928"
        let marketingName: String = {
            let lower = rawDevice.lowercased()
            if lower.contains("s928") || lower.contains("s24") { return "Galaxy S24 Ultra" }
            if lower.contains("s938") || lower.contains("s25") { return "Galaxy S25 Ultra" }
            if lower.contains("s948") || lower.contains("s26") { return "Galaxy S26 Ultra" }
            return rawDevice
        }()

        let osVer = ProcessInfo.processInfo.operatingSystemVersion
        let iosVersionStr = osVer.majorVersion >= 16
            ? "\(osVer.majorVersion).\(osVer.minorVersion).\(osVer.patchVersion)"
            : "27.0.1"

        let identity = DeviceIdentity(
            model: rawDevice,
            marketingName: marketingName,
            soc: "Snapdragon 8 Gen 3 (SM8650)",
            iosVersion: iosVersionStr,
            iosBuild: "24A446",
            runtimeEngine: engine ?? "ikernel"
        )

        let targetHz = Double(display?.target_hz ?? 120)
        let vrrOn = display?.vrr ?? (targetHz >= 120)
        let aodOn = display?.aod ?? false
        let dt2wOn = display?.dt2w ?? false
        let displayMetrics = DisplayMetrics(
            fps: display?.fps ?? targetHz,
            refreshRateHz: targetHz,
            vrrMinHz: vrrOn ? 1.0 : targetHz,
            vrrMaxHz: targetHz,
            vrrActive: vrrOn,
            aodEnabled: aodOn,
            aodActive: false,
            dt2wEnabled: dt2wOn,
            brightnessPct: 50.0,
            alsLux: 0.0,
            widthPx: display?.width ?? 1440,
            heightPx: display?.height ?? 3120
        )

        let socC = thermal?.soc_c ?? 0.0
        let caseC = thermal?.case_c ?? 0.0
        let battC = thermal?.battery_c ?? 0.0
        let parsedLevel: ThermalLevel? = {
            guard let raw = thermal?.state?.lowercased() else { return nil }
            switch raw {
            case "nominal", "cool", "normal": return .nominal
            case "fair", "warm", "light": return .fair
            case "serious", "hot", "moderate", "severe": return .serious
            case "critical", "emergency", "shutdown": return .critical
            default: return nil
            }
        }()
        let resolvedLevel = parsedLevel ?? ThermalLevel.classify(socC: socC, caseC: caseC, batteryC: battC)
        let thermalMetrics = ThermalMetrics(
            socC: socC,
            caseC: caseC,
            batteryC: battC,
            state: resolvedLevel,
            kgslThermalPwrlevel: 0,
            throttled: resolvedLevel == .serious || resolvedLevel == .critical
        )

        let mappedClusters: [CPUClusterMetrics] = {
            guard let rawClusters = cpu?.clusters, !rawClusters.isEmpty else {
                return CPUClusterMetrics.sm8650Defaults(totalUtilizationPct: cpu?.total_pct ?? 0)
            }
            return rawClusters.enumerated().map { idx, c in
                let (id, label): (String, String) = {
                    if c.name == "cpu7" || (idx == rawClusters.count - 1 && rawClusters.count >= 4) {
                        return ("prime", "Prime")
                    }
                    switch idx {
                    case 0: return ("little", "Little")
                    case 1: return ("mid", "Mid")
                    case 2: return ("big", "Big")
                    default: return ("cluster\(idx)", "Cluster \(idx)")
                    }
                }()
                return CPUClusterMetrics(
                    id: id,
                    name: label,
                    cpus: c.name,
                    clockMHz: c.freq_mhz ?? 0,
                    maxClockMHz: c.max_mhz ?? 3000,
                    utilizationPct: c.busy_pct ?? 0
                )
            }
        }()
        let cpuMetrics = CPUMetrics(
            totalPct: cpu?.total_pct ?? 0,
            clusters: mappedClusters
        )

        let gpuFreq = gpu?.freq_mhz ?? 0
        let gpuMetrics = GPUMetrics(
            name: "Adreno 750 (KGSL)",
            clockMHz: gpuFreq,
            maxClockMHz: gpu?.max_mhz ?? 1000,
            busyPct: gpu?.busy_pct ?? 0,
            boostActive: gpuFreq >= 600
        )

        let usedMiB = memory?.used_mib ?? 0
        let totalMiB = memory?.total_mib ?? 11468
        let swapOut = memory?.swap_out_kib_s ?? 0.0
        let memoryMetrics = MemoryMetrics(
            usedMiB: usedMiB,
            totalMiB: totalMiB,
            lockedMiB: usedMiB,
            swapOutKiBPerSec: swapOut,
            swapInKiBPerSec: 0.0,
            swapUsedMiB: 0,
            zeroSwapEnforced: swapOut <= 0.1
        )

        let battMa = Double(thermal?.battery_ma ?? 0)
        let batteryMetrics = BatteryMetrics(
            levelPct: Double(thermal?.battery_pct ?? 100),
            charging: battMa > 0,
            currentMa: battMa,
            voltageMv: 4000.0
        )

        let dt2wAodStatus: BridgeStatus = {
            if dt2wOn && aodOn {
                return BridgeStatus(status: .online, detail: "DT2W + AOD")
            } else if dt2wOn {
                return BridgeStatus(status: .online, detail: "DT2W ready")
            } else if aodOn {
                return BridgeStatus(status: .online, detail: "AOD ready")
            } else {
                return BridgeStatus(status: .standby, detail: vrrOn ? "VRR active" : "Standard")
            }
        }()

        let hardwareBridges = HardwareBridges(
            wifi: Self.mapBridgeState(bridges?.wifi),
            bluetooth: Self.mapBridgeState(bridges?.bt),
            camera: Self.mapBridgeState(bridges?.camera),
            audio: Self.mapBridgeState(bridges?.audio),
            gnss: Self.mapBridgeState(bridges?.gnss),
            cellular: Self.mapBridgeState(bridges?.baseband),
            brightnessAls: Self.mapBridgeState(bridges?.brightness),
            haptics: Self.mapBridgeState(bridges?.haptics),
            dt2wAod: dt2wAodStatus
        )

        return TelemetrySnapshot(
            version: version ?? oneiOSTelemetrySchemaVersion,
            timestampMs: timestamp_ms ?? Int64(Date().timeIntervalSince1970 * 1000),
            uptimeSec: uptime_s ?? 0,
            device: identity,
            display: displayMetrics,
            thermals: thermalMetrics,
            cpu: cpuMetrics,
            gpu: gpuMetrics,
            memory: memoryMetrics,
            battery: batteryMetrics,
            bridges: hardwareBridges,
            recentLogs: []
        )
    }

    private static func mapBridgeState(_ raw: String?) -> BridgeStatus {
        switch raw?.lowercased() {
        case "ready":
            return BridgeStatus(status: .online, detail: "Ready")
        case "idle":
            return BridgeStatus(status: .standby, detail: "Idle")
        case "disabled":
            return BridgeStatus(status: .offline, detail: "Disabled")
        case "unavailable":
            return BridgeStatus(status: .unavailable, detail: "Unavailable")
        default:
            return BridgeStatus(status: .unavailable, detail: "Unknown")
        }
    }
}

/// Single time-series sample for rolling Swift Charts history (120 samples max).
public struct TelemetrySample: Identifiable, Sendable, Equatable {
    public let id: Int
    public let timestamp: Date
    public let socC: Double
    public let caseC: Double
    public let batteryC: Double
    public let fps: Double
    public let refreshRateHz: Double
    public let gpuClockMHz: Double
    public let gpuBusyPct: Double
    public let cpuTotalPct: Double
    public let cpuPrimePct: Double
    public let memoryUsedPct: Double
    public let swapOutKiBPerSec: Double

    public init(index: Int, snapshot: TelemetrySnapshot, timestamp: Date = Date()) {
        self.id = index
        self.timestamp = timestamp
        self.socC = snapshot.thermals.socC
        self.caseC = snapshot.thermals.caseC
        self.batteryC = snapshot.thermals.batteryC
        self.fps = snapshot.display.fps
        self.refreshRateHz = snapshot.display.refreshRateHz
        self.gpuClockMHz = Double(snapshot.gpu.clockMHz)
        self.gpuBusyPct = snapshot.gpu.busyPct
        self.cpuTotalPct = snapshot.cpu.totalPct
        self.cpuPrimePct = snapshot.cpu.primeUtilizationPct
        self.memoryUsedPct = snapshot.memory.usedFraction * 100.0
        self.swapOutKiBPerSec = snapshot.memory.swapOutKiBPerSec
    }
}

/// Fixed-capacity ring history buffer capped at 120 samples for smooth Swift Charts rendering.
public struct TelemetryHistoryBuffer: Sendable, Equatable {
    public static let defaultCapacity = 120

    public let capacity: Int
    public private(set) var samples: [TelemetrySample] = []
    private var nextIndex: Int = 0

    public init(capacity: Int = TelemetryHistoryBuffer.defaultCapacity) {
        self.capacity = max(1, capacity)
    }

    public mutating func append(_ snapshot: TelemetrySnapshot, at timestamp: Date = Date()) {
        let sample = TelemetrySample(index: nextIndex, snapshot: snapshot, timestamp: timestamp)
        nextIndex += 1
        samples.append(sample)
        if samples.count > capacity {
            samples.removeFirst(samples.count - capacity)
        }
    }

    public mutating func reset() {
        samples.removeAll(keepingCapacity: true)
    }
}
