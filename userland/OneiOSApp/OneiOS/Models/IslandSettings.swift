// SPDX-License-Identifier: MIT
// IslandSettings.swift — Dynamic Island geometry settings persisted to
// /private/var/mobile/Library/Preferences/com.oneios.island.plist with
// live Darwin notification broadcast (org.oneios.island.changed).

import Foundation

#if canImport(Darwin)
import Darwin
@_silgen_name("notify_post")
private func oneiosNotifyPost(_ name: UnsafePointer<CChar>) -> UInt32
#elseif canImport(Glibc)
import Glibc
#endif

/// Dynamic Island presentation mode for Samsung Ultra punch-hole displays.
public enum DynamicIslandMode: String, Codable, Sendable, CaseIterable, Identifiable, Equatable {
    case punchDot = "punch_dot"
    case off = "off"
    case standard = "standard"

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .punchDot: return "Punch Dot"
        case .off: return "Off"
        case .standard: return "Standard"
        }
    }

    public var subtitle: String {
        switch self {
        case .punchDot: return "Half Size (Recommended for S24/S25/S26 Ultra)"
        case .off: return "Hidden when idle (expands for Live Activities)"
        case .standard: return "Stock iPhone 18,2 geometry"
        }
    }

    public var symbolName: String {
        switch self {
        case .punchDot: return "smallcircle.filled.circle.fill"
        case .off: return "eye.slash.fill"
        case .standard: return "capsule.fill"
        }
    }
}

/// Persisted Dynamic Island configuration written to `/private/var/mobile/Library/Preferences/com.oneios.island.plist`.
public struct DynamicIslandPreferences: Codable, Sendable, Equatable {
    public static let schemaVersionValue = 1
    public static let topOffsetRange: ClosedRange<Double> = -11.0 ... -4.3
    public static let compactScaleRange: ClosedRange<Double> = 0.30 ... 1.0

    public var schemaVersion: Int
    public var mode: DynamicIslandMode
    public var topOffsetPt: Double
    public var compactScale: Double
    public var expandOnLiveActivity: Bool
    public var deviceProfile: String
    public var updatedAtMs: Int64

    public init(
        schemaVersion: Int = DynamicIslandPreferences.schemaVersionValue,
        mode: DynamicIslandMode = .punchDot,
        topOffsetPt: Double = -5.5,
        compactScale: Double = 0.50,
        expandOnLiveActivity: Bool = true,
        deviceProfile: String = "samsung_ultra",
        updatedAtMs: Int64 = Int64(Date().timeIntervalSince1970 * 1000)
    ) {
        self.schemaVersion = schemaVersion
        self.mode = mode
        // Keep legacy offsets through mode/scale edits. Only the slider uses the narrower effective range.
        self.topOffsetPt = Self.clamp(topOffsetPt.isFinite ? topOffsetPt : -5.5, to: -11.0 ... 8.0)
        self.compactScale = Self.clamp(compactScale.isFinite ? compactScale : 0.50, to: Self.compactScaleRange)
        self.expandOnLiveActivity = expandOnLiveActivity
        self.deviceProfile = deviceProfile
        self.updatedAtMs = updatedAtMs
    }

    /// Recommended Samsung Galaxy S24/S25/S26 Ultra preset matching `userland/ultra-island/ultra_island_geometry.h`
    /// (`ULTRA_ISLAND_DEFAULT_OFFSET = -5.5`, `ULTRA_ISLAND_DEFAULT_SCALE = 0.50`).
    public static func samsungUltraDefault() -> DynamicIslandPreferences {
        DynamicIslandPreferences(
            mode: .punchDot,
            topOffsetPt: -5.5,
            compactScale: 0.50,
            expandOnLiveActivity: true,
            deviceProfile: "samsung_ultra"
        )
    }

    /// Stock iPhone 18,2 reference preset.
    public static func stockiPhoneDefault() -> DynamicIslandPreferences {
        DynamicIslandPreferences(
            mode: .standard,
            topOffsetPt: 0.0,
            compactScale: 1.0,
            expandOnLiveActivity: true,
            deviceProfile: "iphone18_2"
        )
    }

    /// Computed compact pill geometry (in logical points) relative to a 126x37 pt stock iPhone pill.
    public struct ComputedGeometry: Sendable, Equatable {
        public let visibleWhenIdle: Bool
        public let expanded: Bool
        public let widthPt: Double
        public let heightPt: Double
        public let topPt: Double
        public let cornerRadiusPt: Double
    }

    public func computedGeometry(expanded: Bool = false) -> ComputedGeometry {
        // QHD+ preview of ultra_island_compute on the 480 x 1040 pt Ultra display.
        let showsExpanded = expanded && (expandOnLiveActivity || mode == .standard)
        var width = expanded ? 248.0 : 126.0
        var height = expanded ? 52.0 : 37.0
        var top = 11.0
        if mode == .punchDot && !showsExpanded {
            let scale = Self.clamp(compactScale.isFinite ? compactScale : 0.50, to: Self.compactScaleRange)
            let offset = topOffsetPt.isFinite ? topOffsetPt : -5.5
            top = Self.clamp(top + offset, to: 0.0 ... 6.7)
            height = max(height * scale, 24.0, 6.7 + 23.0 - top)
            width = Self.clamp(width * scale, to: height ... 480.0)
        }
        return ComputedGeometry(
            visibleWhenIdle: mode != .off || (expanded && expandOnLiveActivity),
            expanded: showsExpanded,
            widthPt: width,
            heightPt: height,
            topPt: top,
            cornerRadiusPt: height * 0.5
        )
    }

    public func toPlistDictionary() -> [String: Any] {
        [
            "schemaVersion": schemaVersion,
            "mode": mode.rawValue,
            "topOffsetPt": topOffsetPt,
            "compactScale": compactScale,
            "hideActive": !expandOnLiveActivity,
            "expandOnLiveActivity": expandOnLiveActivity,
            "deviceProfile": deviceProfile,
            "updatedAtMs": updatedAtMs
        ]
    }

    public static func fromPlistDictionary(_ dict: [String: Any]) -> DynamicIslandPreferences {
        let version = (dict["schemaVersion"] as? NSNumber)?.intValue ?? schemaVersionValue
        let modeStr = (dict["mode"] as? String) ?? DynamicIslandMode.punchDot.rawValue
        let mode = DynamicIslandMode(rawValue: modeStr) ?? .punchDot
        let topOffset = (dict["topOffsetPt"] as? NSNumber)?.doubleValue ?? -5.5
        let scale = (dict["compactScale"] as? NSNumber)?.doubleValue ?? 0.50
        let expand: Bool = {
            if let hideActive = dict["hideActive"] as? NSNumber {
                return !hideActive.boolValue
            }
            if let explicit = dict["expandOnLiveActivity"] as? NSNumber {
                return explicit.boolValue
            }
            return true
        }()
        let profile = (dict["deviceProfile"] as? String) ?? "samsung_ultra"
        let updated = (dict["updatedAtMs"] as? NSNumber)?.int64Value
            ?? Int64(Date().timeIntervalSince1970 * 1000)

        return DynamicIslandPreferences(
            schemaVersion: version,
            mode: mode,
            topOffsetPt: topOffset,
            compactScale: scale,
            expandOnLiveActivity: expand,
            deviceProfile: profile,
            updatedAtMs: updated
        )
    }

    private static func clamp(_ value: Double, to range: ClosedRange<Double>) -> Double {
        min(max(value, range.lowerBound), range.upperBound)
    }
}

/// Outcome of persisting Dynamic Island preferences and signaling SpringBoard.
public struct IslandSaveOutcome: Sendable, Equatable {
    public let savedToSystemPlist: Bool
    public let savedToUserDefaultsFallback: Bool
    public let darwinNotificationPosted: Bool
    public let path: String
    public let summary: String
}

/// Reads and writes `/private/var/mobile/Library/Preferences/com.oneios.island.plist`
/// and wakes SpringBoard through its local socket and Darwin notification.
public struct IslandPreferencesStore: Sendable {
    public let plistPath: String
    public let notificationName: String

    public init(
        plistPath: String = OneiOSPaths.islandPreferencesPlist,
        notificationName: String = OneiOSPaths.islandDarwinNotification
    ) {
        self.plistPath = plistPath
        self.notificationName = notificationName
    }

    public func load() -> DynamicIslandPreferences {
        let url = URL(fileURLWithPath: plistPath)
        if let data = try? Data(contentsOf: url),
           let raw = try? PropertyListSerialization.propertyList(from: data, options: [], format: nil),
           let dict = raw as? [String: Any] {
            return DynamicIslandPreferences.fromPlistDictionary(dict)
        }

        if let defaults = UserDefaults(suiteName: OneiOSPaths.islandPreferenceDomain),
           let modeStr = defaults.string(forKey: "mode"),
           let mode = DynamicIslandMode(rawValue: modeStr) {
            let topOffset = defaults.object(forKey: "topOffsetPt") as? Double ?? -5.5
            let scale = defaults.object(forKey: "compactScale") as? Double ?? 0.50
            let expand: Bool = {
                if let hideActive = defaults.object(forKey: "hideActive") as? Bool {
                    return !hideActive
                }
                return defaults.object(forKey: "expandOnLiveActivity") as? Bool ?? true
            }()
            let profile = defaults.string(forKey: "deviceProfile") ?? "samsung_ultra"
            return DynamicIslandPreferences(
                mode: mode,
                topOffsetPt: topOffset,
                compactScale: scale,
                expandOnLiveActivity: expand,
                deviceProfile: profile
            )
        }

        return .samsungUltraDefault()
    }

    @discardableResult
    public func save(_ prefs: DynamicIslandPreferences, preview: Bool = false) -> IslandSaveOutcome {
        var stamped = prefs
        stamped.updatedAtMs = Int64(Date().timeIntervalSince1970 * 1000)

        var wrotePlist = false
        var plistError: String? = nil

        do {
            let targetURL = URL(fileURLWithPath: plistPath)
            var values = stamped.toPlistDictionary()
            if let old = try? Data(contentsOf: targetURL),
               let raw = try? PropertyListSerialization.propertyList(from: old, format: nil),
               let existing = raw as? [String: Any] {
                values.merge(existing) { current, _ in current }
            }
            let data = try PropertyListSerialization.data(
                fromPropertyList: values,
                format: .xml,
                options: 0
            )
            let parentDir = targetURL.deletingLastPathComponent()
            if !FileManager.default.fileExists(atPath: parentDir.path) {
                try FileManager.default.createDirectory(at: parentDir, withIntermediateDirectories: true)
            }
            try data.write(to: targetURL, options: .atomic)
            wrotePlist = true
        } catch {
            plistError = error.localizedDescription
        }

        var wroteFallback = false
        // On iOS the suite backs the very same plist. Never let an older cached
        // dictionary overwrite an atomic save made by this or the UIKit app.
        if !wrotePlist, !preview, let defaults = UserDefaults(suiteName: OneiOSPaths.islandPreferenceDomain) {
            defaults.set(stamped.schemaVersion, forKey: "schemaVersion")
            defaults.set(stamped.mode.rawValue, forKey: "mode")
            defaults.set(stamped.topOffsetPt, forKey: "topOffsetPt")
            defaults.set(stamped.compactScale, forKey: "compactScale")
            defaults.set(!stamped.expandOnLiveActivity, forKey: "hideActive")
            defaults.set(stamped.expandOnLiveActivity, forKey: "expandOnLiveActivity")
            defaults.set(stamped.deviceProfile, forKey: "deviceProfile")
            defaults.set(stamped.updatedAtMs, forKey: "updatedAtMs")
            wroteFallback = true
        }

        let sent = wrotePlist && wakeSpringBoard()
        let notified = wrotePlist && postDarwinNotification(notificationName)

        let summary: String
        if sent || notified {
            summary = "Saved. Sent the layout to SpringBoard."
        } else if wrotePlist {
            summary = "Saved to com.oneios.island.plist"
        } else if wroteFallback {
            let reason = plistError ?? "system preferences path unavailable"
            summary = "Saved locally (standalone preview mode: \(reason))"
        } else {
            summary = "Failed to save preferences: \(plistError ?? "unknown error")"
        }

        return IslandSaveOutcome(
            savedToSystemPlist: wrotePlist,
            savedToUserDefaultsFallback: wroteFallback,
            darwinNotificationPosted: notified,
            path: plistPath,
            summary: summary
        )
    }

    private func wakeSpringBoard() -> Bool {
        #if canImport(Darwin) || canImport(Glibc)
        let path = URL(fileURLWithPath: plistPath).deletingLastPathComponent()
            .appendingPathComponent(".oneios-island.sock").path.utf8CString
        var address = sockaddr_un()
        let size = MemoryLayout<sockaddr_un>.size
        guard path.count <= MemoryLayout.size(ofValue: address.sun_path) else { return false }
        address.sun_family = sa_family_t(AF_UNIX)
        withUnsafeMutableBytes(of: &address.sun_path) { buffer in
            path.withUnsafeBytes { buffer.copyBytes(from: $0) }
        }
        #if canImport(Darwin)
        address.sun_len = UInt8(size)
        let fd = socket(AF_UNIX, SOCK_DGRAM, 0)
        let flags = MSG_DONTWAIT
        #else
        let fd = socket(AF_UNIX, Int32(SOCK_DGRAM.rawValue), 0)
        let flags = Int32(MSG_DONTWAIT)
        #endif
        guard fd >= 0 else { return false }
        defer { close(fd) }
        var wake: UInt8 = 49 // ASCII "1", with settings read only from the plist
        return withUnsafePointer(to: &address) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                sendto(fd, &wake, 1, flags, $0, socklen_t(size)) == 1
            }
        }
        #else
        return false
        #endif
    }

    private func postDarwinNotification(_ name: String) -> Bool {
        #if canImport(Darwin)
        return name.withCString { cstr in
            oneiosNotifyPost(cstr) == 0
        }
        #else
        return false
        #endif
    }
}
