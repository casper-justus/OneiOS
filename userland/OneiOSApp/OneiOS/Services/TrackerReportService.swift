// SPDX-License-Identifier: MIT
// TrackerReportService.swift — Unified iOS + Android iOSOnAnd tracker report & attestation sender.
// Wire-compatible with Android OneOS `OneiosTrackerReport.kt` (`https://hackios.appaiproxy.com`):
//   1. `POST /api/reports/challenge` -> `{ nonce, sig, expires_at, difficulty }`
//   2. Host attestation via `/private/var/run/oneios/control.sock` (`{"action":"attest",...}`)
//      with atomic fallback `/private/var/run/oneios/attest.request` -> `attest.response.json`
//   3. `POST /api/reports` with exact JSON keys & clipping (`2000` / `120`)
//   4. `GET /api/reports/{id}` status lookup + `UserDefaults` persistence for up to 12 Report IDs

import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// Error type for iOSOnAnd tracker protocol and transport failures.
public struct TrackerReportError: Error, LocalizedError, Sendable, Equatable {
    public let message: String

    public init(_ message: String) {
        self.message = message
    }

    public var errorDescription: String? { message }
}

/// Interactive status for a subsystem chip in the Report sheet.
public enum SubsystemReportState: String, Codable, Sendable, Equatable {
    case untested
    case works
    case broken

    public func nextState() -> SubsystemReportState {
        switch self {
        case .untested: return .works
        case .works: return .broken
        case .broken: return .untested
        }
    }

    public var label: String {
        switch self {
        case .untested: return "Untested"
        case .works: return "Works"
        case .broken: return "Broken"
        }
    }

    public var badgeSymbolName: String {
        switch self {
        case .untested: return "minus.circle"
        case .works: return "checkmark.circle.fill"
        case .broken: return "xmark.circle.fill"
        }
    }
}

/// Subsystems tracked in the unified OneiOS Report sheet, auto-populated from live `TelemetrySnapshot`.
public enum ReportSubsystem: String, CaseIterable, Identifiable, Sendable, Equatable {
    case wifi
    case bluetooth
    case airdrop
    case camera
    case audio
    case haptics
    case brightnessAls
    case gpsLocation
    case cellular
    case displayVrr
    case dt2wAod
    case dynamicIsland
    case touchSPen

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .wifi: return "Wi-Fi"
        case .bluetooth: return "Bluetooth"
        case .airdrop: return "AirDrop"
        case .camera: return "Camera"
        case .audio: return "Audio"
        case .haptics: return "Haptics"
        case .brightnessAls: return "Brightness/ALS"
        case .gpsLocation: return "GPS/Location"
        case .cellular: return "Cellular"
        case .displayVrr: return "120 Hz/VRR"
        case .dt2wAod: return "DT2W/AOD"
        case .dynamicIsland: return "Dynamic Island"
        case .touchSPen: return "Touch/S Pen"
        }
    }

    public var symbolName: String {
        switch self {
        case .wifi: return "wifi"
        case .bluetooth: return "dot.radiowaves.left.and.right"
        case .airdrop: return "wave.3.forward.circle"
        case .camera: return "camera.fill"
        case .audio: return "speaker.wave.2.fill"
        case .haptics: return "iphone.radiowaves.left.and.right"
        case .brightnessAls: return "sun.max.fill"
        case .gpsLocation: return "location.fill"
        case .cellular: return "antenna.radiowaves.left.and.right"
        case .displayVrr: return "display"
        case .dt2wAod: return "hand.tap.fill"
        case .dynamicIsland: return "capsule.tophalf.filled"
        case .touchSPen: return "pencil.tip"
        }
    }

    /// Auto-populate initial Works / Broken / Untested states from live `TelemetrySnapshot.bridges` and display state.
    public static func initialStates(from snapshot: TelemetrySnapshot) -> [ReportSubsystem: SubsystemReportState] {
        func mapHealth(_ health: BridgeHealth) -> SubsystemReportState {
            switch health {
            case .online:
                return .works
            case .degraded, .offline:
                return .broken
            case .standby, .unavailable:
                return .untested
            }
        }

        let b = snapshot.bridges
        return [
            .wifi: mapHealth(b.wifi.status),
            .bluetooth: mapHealth(b.bluetooth.status),
            .airdrop: .untested,
            .camera: mapHealth(b.camera.status),
            .audio: mapHealth(b.audio.status),
            .haptics: mapHealth(b.haptics.status),
            .brightnessAls: mapHealth(b.brightnessAls.status),
            .gpsLocation: mapHealth(b.gnss.status),
            .cellular: mapHealth(b.cellular.status),
            .displayVrr: (snapshot.display.vrrActive || snapshot.display.refreshRateHz >= 119.0) ? .works : .untested,
            .dt2wAod: {
                let mapped = mapHealth(b.dt2wAod.status)
                if mapped != .untested { return mapped }
                return (snapshot.display.dt2wEnabled || snapshot.display.aodEnabled) ? .works : .untested
            }(),
            .dynamicIsland: .untested,
            .touchSPen: .untested
        ]
    }

    /// Combine selected subsystem chips matching `target` with optional free-text notes.
    public static func composeSectionText(
        states: [ReportSubsystem: SubsystemReportState],
        matching target: SubsystemReportState,
        extraNotes: String
    ) -> String {
        let selected = ReportSubsystem.allCases
            .filter { states[$0] == target }
            .map(\.title)
        let trimmedNotes = extraNotes.trimmingCharacters(in: .whitespacesAndNewlines)

        if selected.isEmpty {
            return trimmedNotes
        }
        let chipList = selected.joined(separator: ", ")
        if trimmedNotes.isEmpty {
            return chipList
        }
        return "\(chipList). \(trimmedNotes)"
    }
}

/// Pure protocol helpers with exact wire parity to Android OneOS `OneiosTrackerReport.kt`.
public enum OneiOSTrackerReport {
    public static let defaultTrackerURL = "https://hackios.appaiproxy.com"
    public static let maxText = 2000
    public static let maxField = 120
    public static let maxDeviceSlug = 64
    public static let maxSettings = 64
    public static let maxRedactionKey = 40
    public static let maxBundleBytes: Int64 = 100_000_000
    public static let rawMetadataHeader = "X-OneiOS-Report"
    public static let maxSavedReports = 12

    public struct Challenge: Codable, Sendable, Equatable {
        public let nonce: String
        public let sig: String
        public let expiresAt: String
        public let difficulty: Int

        enum CodingKeys: String, CodingKey {
            case nonce
            case sig
            case expiresAt = "expires_at"
            case difficulty
        }

        public init(nonce: String, sig: String, expiresAt: String, difficulty: Int = 16) {
            self.nonce = nonce
            self.sig = sig
            self.expiresAt = expiresAt
            self.difficulty = difficulty
        }
    }

    public struct Payload: Sendable, Equatable {
        public let works: String
        public let broken: String
        public let changed: String
        public let appVersion: String
        public let runtimeVersion: String
        public let deviceModel: String
        public let deviceSlug: String?
        public let settings: [String]
        public let redactions: [String: Int]
        public let metricsJson: String?
        public let attestationJson: String?

        public init(
            works: String,
            broken: String,
            changed: String,
            appVersion: String,
            runtimeVersion: String,
            deviceModel: String,
            deviceSlug: String? = nil,
            settings: [String] = [],
            redactions: [String: Int] = [:],
            metricsJson: String? = nil,
            attestationJson: String? = nil
        ) {
            self.works = OneiOSTrackerReport.clip(works.trimmingCharacters(in: .whitespacesAndNewlines), max: OneiOSTrackerReport.maxText)
            self.broken = OneiOSTrackerReport.clip(broken.trimmingCharacters(in: .whitespacesAndNewlines), max: OneiOSTrackerReport.maxText)
            self.changed = OneiOSTrackerReport.clip(changed.trimmingCharacters(in: .whitespacesAndNewlines), max: OneiOSTrackerReport.maxText)
            self.appVersion = OneiOSTrackerReport.clip(appVersion.trimmingCharacters(in: .whitespacesAndNewlines), max: OneiOSTrackerReport.maxField)
            self.runtimeVersion = OneiOSTrackerReport.clip(runtimeVersion.trimmingCharacters(in: .whitespacesAndNewlines), max: OneiOSTrackerReport.maxField)
            self.deviceModel = OneiOSTrackerReport.clip(deviceModel.trimmingCharacters(in: .whitespacesAndNewlines), max: OneiOSTrackerReport.maxField)
            let trimmedSlug = deviceSlug?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            self.deviceSlug = trimmedSlug.isEmpty
                ? nil
                : OneiOSTrackerReport.clip(trimmedSlug, max: OneiOSTrackerReport.maxDeviceSlug)
            self.settings = Array(settings.prefix(OneiOSTrackerReport.maxSettings))
                .map { OneiOSTrackerReport.clip($0, max: OneiOSTrackerReport.maxField) }
            self.redactions = redactions.filter { key, value in
                !key.isEmpty && key.count <= OneiOSTrackerReport.maxRedactionKey && value >= 0
            }
            let trimmedMetrics = metricsJson?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            self.metricsJson = trimmedMetrics.isEmpty ? nil : trimmedMetrics
            let trimmedAttestation = attestationJson?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            self.attestationJson = trimmedAttestation.isEmpty ? nil : trimmedAttestation
        }
    }

    public struct Submitted: Sendable, Equatable {
        public let reportId: Int
        public let reportUrl: String
        public let issueNumber: Int?
        public let issueUrl: String
        public let issueState: String
        public let hasBundle: Bool
        public let warning: String?

        public init(
            reportId: Int,
            reportUrl: String,
            issueNumber: Int?,
            issueUrl: String,
            issueState: String,
            hasBundle: Bool,
            warning: String?
        ) {
            self.reportId = reportId
            self.reportUrl = reportUrl
            self.issueNumber = issueNumber
            self.issueUrl = issueUrl
            self.issueState = issueState
            self.hasBundle = hasBundle
            self.warning = warning
        }
    }

    public struct Status: Sendable, Equatable {
        public let reportId: Int
        public let reportUrl: String
        public let issueNumber: Int?
        public let issueUrl: String
        public let issueState: String
        public let hasBundle: Bool
        public let brokenExcerpt: String
        public let createdAt: String

        public init(
            reportId: Int,
            reportUrl: String,
            issueNumber: Int?,
            issueUrl: String,
            issueState: String,
            hasBundle: Bool,
            brokenExcerpt: String,
            createdAt: String
        ) {
            self.reportId = reportId
            self.reportUrl = reportUrl
            self.issueNumber = issueNumber
            self.issueUrl = issueUrl
            self.issueState = issueState
            self.hasBundle = hasBundle
            self.brokenExcerpt = brokenExcerpt
            self.createdAt = createdAt
        }
    }

    /// Infer tracker device slug from Samsung/Android host model identifier.
    public static func inferDeviceSlug(from model: String) -> String? {
        let lower = model.lowercased()
        if lower.contains("s928") || lower.contains("s24 ultra") || lower.contains("s24-ultra") {
            return "s24-ultra"
        }
        if lower.contains("s938") || lower.contains("s25 ultra") || lower.contains("s25-ultra") {
            return "s25-ultra"
        }
        if lower.contains("s948") || lower.contains("s26 ultra") || lower.contains("s26-ultra") {
            return "s26-ultra"
        }
        return nil
    }

    /// Friendly display label for the current OneiOS runtime engine.
    public static func engineDisplayLabel(_ runtimeEngine: String) -> String {
        let lower = runtimeEngine.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if lower.isEmpty || lower == "ikernel" {
            return "ikernel Alpha"
        }
        if lower == "xnu" || lower == "xnuhost" {
            return "xnu"
        }
        return runtimeEngine
    }

    /// Build a normalized `Payload` from live `TelemetrySnapshot` and Dynamic Island preferences.
    public static func payload(
        from snapshot: TelemetrySnapshot,
        islandPreferences: DynamicIslandPreferences,
        works: String,
        broken: String,
        changed: String,
        redactions: [String: Int] = [:],
        metricsJson: String? = nil,
        attestationJson: String? = nil,
        appVersion: String? = nil
    ) -> Payload {
        let resolvedAppVersion: String = {
            if let appVersion, !appVersion.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                return appVersion
            }
            let short = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "1.0"
            let build = Bundle.main.infoDictionary?["CFBundleVersion"] as? String ?? "1"
            return "OneiOS.app \(short) (\(build))"
        }()

        let runtimeVersion = "\(snapshot.device.runtimeEngine) / iOS \(snapshot.device.iosVersion) (\(snapshot.device.iosBuild))"
        let deviceModel: String = {
            let mkt = snapshot.device.marketingName.trimmingCharacters(in: .whitespacesAndNewlines)
            let mdl = snapshot.device.model.trimmingCharacters(in: .whitespacesAndNewlines)
            if mkt.isEmpty { return mdl }
            if mdl.isEmpty || mkt == mdl { return mkt }
            return "\(mkt) (\(mdl))"
        }()

        let settings: [String] = [
            "engine=\(snapshot.device.runtimeEngine)",
            "vrr=\(snapshot.display.vrrActive ? "on" : "off")",
            "target_hz=\(Int(snapshot.display.refreshRateHz))",
            "aod=\(snapshot.display.aodEnabled ? "on" : "off")",
            "dt2w=\(snapshot.display.dt2wEnabled ? "on" : "off")",
            "island_mode=\(islandPreferences.mode.rawValue)",
            "zero_swap=\(snapshot.memory.zeroSwapEnforced ? "on" : "off")"
        ]

        return Payload(
            works: works,
            broken: broken,
            changed: changed,
            appVersion: resolvedAppVersion,
            runtimeVersion: runtimeVersion,
            deviceModel: deviceModel,
            deviceSlug: inferDeviceSlug(from: snapshot.device.model) ?? inferDeviceSlug(from: snapshot.device.marketingName),
            settings: settings,
            redactions: redactions,
            metricsJson: metricsJson,
            attestationJson: attestationJson
        )
    }

    /// Cuts `s` to at most `max` UTF-16 code units without splitting a surrogate pair,
    /// matching `OneiosTrackerReport.clip` on Android JVM.
    public static func clip(_ s: String, max: Int) -> String {
        guard max > 0 else { return "" }
        let units = Array(s.utf16)
        guard units.count > max else { return s }
        var end = max
        let lastUnit = units[end - 1]
        // High surrogate range: 0xD800...0xDBFF
        if lastUnit >= 0xD800 && lastUnit <= 0xDBFF {
            end -= 1
        }
        return String(decoding: units[0..<end], as: UTF16.self)
    }

    /// Parses `{ nonce, sig, expires_at, difficulty }` from `/api/reports/challenge`.
    public static func parseChallenge(_ body: String) -> Result<Challenge, TrackerReportError> {
        guard let data = body.data(using: .utf8),
              let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return .failure(TrackerReportError("Could not parse tracker challenge."))
        }
        guard let nonce = (root["nonce"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
              !nonce.isEmpty else {
            return .failure(TrackerReportError("Tracker challenge missing nonce."))
        }
        guard let sig = (root["sig"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
              !sig.isEmpty else {
            return .failure(TrackerReportError("Tracker challenge missing sig."))
        }
        guard let expiresAt = (root["expires_at"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
              !expiresAt.isEmpty else {
            return .failure(TrackerReportError("Tracker challenge missing expires_at."))
        }
        let difficulty = intValue(root["difficulty"]) ?? 16
        return .success(Challenge(nonce: nonce, sig: sig, expiresAt: expiresAt, difficulty: difficulty))
    }

    /// Extracts `{ error, hint }` from a tracker HTTP error response or falls back to the status code.
    public static func httpError(statusCode: Int, body: String?) -> String {
        if let body,
           let data = body.data(using: .utf8),
           let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
            let err = (root["error"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let hint = (root["hint"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            if !err.isEmpty && !hint.isEmpty {
                return "\(err): \(hint)"
            }
            if !err.isEmpty {
                return err
            }
        }
        return "Tracker answered HTTP \(statusCode)"
    }

    /// Formats a shareable reference line matching Android `OneiosTrackerReport.referenceLine`.
    public static func referenceLine(reportId: Int, trackerUrl: String, issueNumber: Int? = nil) -> String {
        let base = trimTrailingSlashes(trackerUrl)
        let suffix: String
        if let issueNumber, issueNumber > 0 {
            suffix = " (GitHub #\(issueNumber))"
        } else {
            suffix = ""
        }
        return "Report #\(reportId)\(suffix): \(base)/reports/\(reportId)"
    }

    /// Exact compact UTF-8 JSON body matching `OneiosTrackerReport.jsonBody` key-for-key.
    public static func jsonBody(_ payload: Payload) -> Data {
        var parts: [String] = []
        func addStr(_ key: String, _ value: String) {
            if !value.isEmpty {
                parts.append("\"\(key)\":\(jsonQuote(value))")
            }
        }
        addStr("works", payload.works)
        addStr("broken", payload.broken)
        addStr("changed", payload.changed)
        addStr("app_version", payload.appVersion)
        addStr("runtime_version", payload.runtimeVersion)
        addStr("device_model", payload.deviceModel)
        if let slug = payload.deviceSlug {
            addStr("device_slug", slug)
        }
        if !payload.settings.isEmpty {
            parts.append("\"settings\":\(jsonStringArray(payload.settings))")
        }
        if !payload.redactions.isEmpty {
            parts.append("\"redactions\":\(jsonIntMap(payload.redactions))")
        }
        if let metrics = payload.metricsJson {
            parts.append("\"metrics\":\(jsonQuote(metrics))")
        }
        if let attestation = payload.attestationJson {
            parts.append("\"attestation\":\(jsonQuote(attestation))")
        }
        return Data("{\(parts.joined(separator: ","))}".utf8)
    }

    /// Pretty-printed JSON representation of `jsonBody(payload)` for clipboard / local draft export.
    public static func prettyJSON(_ payload: Payload) -> String {
        let compact = jsonBody(payload)
        if let obj = try? JSONSerialization.jsonObject(with: compact),
           let pretty = try? JSONSerialization.data(withJSONObject: obj, options: [.prettyPrinted, .sortedKeys]),
           let text = String(data: pretty, encoding: .utf8) {
            return text
        }
        return String(data: compact, encoding: .utf8) ?? "{}"
    }

    /// Base64 metadata header (`X-OneiOS-Report`) matching Android raw ZIP submission contract.
    public static func rawMetadataHeader(_ payload: Payload) throws -> String {
        let encoded = jsonBody(payload).base64EncodedString()
        guard encoded.count <= 64 * 1024 else {
            throw TrackerReportError("Report details are too long.")
        }
        return encoded
    }

    /// Parses the JSON response from `POST /api/reports` (201/202 success or 4xx/5xx `{error, hint}`).
    public static func parseSubmitResponse(
        trackerUrl: String,
        statusCode: Int,
        body: String
    ) -> Result<Submitted, TrackerReportError> {
        guard statusCode == 201 || statusCode == 202 else {
            return .failure(TrackerReportError(httpError(statusCode: statusCode, body: body)))
        }
        guard let data = body.data(using: .utf8),
              let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let report = root["report"] as? [String: Any] else {
            return .failure(TrackerReportError("Tracker response did not include report details."))
        }
        guard let id = intValue(report["id"]) else {
            return .failure(TrackerReportError("Tracker response did not include a report ID."))
        }
        let issueNum = intValue(report["issue_number"]).flatMap { $0 > 0 ? $0 : nil }
        let issueUrl = (report["issue_url"] as? String) ?? ""
        let rawState = (report["issue_state"] as? String) ?? ""
        let issueState = rawState.isEmpty ? "unknown" : rawState
        let hasBundle = (report["has_bundle"] as? Bool) ?? false
        let rawWarning = (root["warning"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let warning = rawWarning.isEmpty ? nil : rawWarning
        let base = trimTrailingSlashes(trackerUrl)
        return .success(
            Submitted(
                reportId: id,
                reportUrl: "\(base)/reports/\(id)",
                issueNumber: issueNum,
                issueUrl: issueUrl,
                issueState: issueState,
                hasBundle: hasBundle,
                warning: warning
            )
        )
    }

    /// Parses the JSON response from `GET /api/reports/{id}`.
    public static func parseReportStatus(
        trackerUrl: String,
        body: String
    ) -> Result<Status, TrackerReportError> {
        guard let data = body.data(using: .utf8),
              let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return .failure(TrackerReportError("Could not parse tracker response."))
        }
        guard let report = root["report"] as? [String: Any] else {
            return .failure(TrackerReportError("Tracker response did not include report details."))
        }
        guard let id = intValue(report["id"]) else {
            return .failure(TrackerReportError("Tracker response did not include a report ID."))
        }
        let issueNum = intValue(report["issue_number"]).flatMap { $0 > 0 ? $0 : nil }
        let issueUrl = (report["issue_url"] as? String) ?? ""
        let rawState = (report["issue_state"] as? String) ?? ""
        let issueState = rawState.isEmpty ? "unknown" : rawState
        let hasBundle = (report["has_bundle"] as? Bool) ?? false
        let brokenExcerpt = (report["broken_excerpt"] as? String) ?? ""
        let createdRaw = (report["created_at"] as? String) ?? ""
        let createdAt = String(createdRaw.prefix(10))
        let base = trimTrailingSlashes(trackerUrl)
        return .success(
            Status(
                reportId: id,
                reportUrl: "\(base)/reports/\(id)",
                issueNumber: issueNum,
                issueUrl: issueUrl,
                issueState: issueState,
                hasBundle: hasBundle,
                brokenExcerpt: brokenExcerpt,
                createdAt: createdAt
            )
        )
    }

    /// Parse a positive numeric report ID string (accepting optional `#` prefix, max 9 digits).
    public static func reportId(from raw: String) -> Int? {
        var trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.hasPrefix("#") {
            trimmed.removeFirst()
        }
        guard !trimmed.isEmpty,
              trimmed.count <= 9,
              trimmed.allSatisfy({ $0 >= "0" && $0 <= "9" }),
              let value = Int(trimmed),
              value > 0 else {
            return nil
        }
        return value
    }

    /// Prepend `id`, deduplicate, and cap at `maxSavedReports` (12).
    public static func rememberReport(current: [Int], id: Int) -> [Int] {
        guard id > 0 else { return Array(current.prefix(maxSavedReports)) }
        let merged = [id] + current.filter { $0 != id }
        return Array(merged.prefix(maxSavedReports))
    }

    // MARK: - Private JSON & Number Helpers

    private static func trimTrailingSlashes(_ s: String) -> String {
        var result = s
        while result.hasSuffix("/") {
            result.removeLast()
        }
        return result
    }

    private static func intValue(_ any: Any?) -> Int? {
        if let i = any as? Int { return i }
        if let n = any as? NSNumber {
            // Avoid accidentally converting JSON booleans (NSNumber wrapping Bool) into 0/1.
            if String(cString: n.objCType) == "c" || String(cString: n.objCType) == "B" {
                return nil
            }
            return n.intValue
        }
        if let d = any as? Double { return Int(d) }
        return nil
    }

    private static func jsonQuote(_ s: String) -> String {
        var out = "\""
        out.reserveCapacity(s.count + 2)
        for scalar in s.unicodeScalars {
            switch scalar.value {
            case 0x5C: out.append("\\\\")
            case 0x22: out.append("\\\"")
            case 0x0A: out.append("\\n")
            case 0x0D: out.append("\\r")
            case 0x09: out.append("\\t")
            default:
                if scalar.value < 0x20 {
                    out.append(String(format: "\\u%04x", scalar.value))
                } else {
                    out.unicodeScalars.append(scalar)
                }
            }
        }
        out.append("\"")
        return out
    }

    private static func jsonStringArray(_ items: [String]) -> String {
        "[" + items.map { jsonQuote($0) }.joined(separator: ",") + "]"
    }

    private static func jsonIntMap(_ map: [String: Int]) -> String {
        let sorted = map.sorted { $0.key < $1.key }
        let entries = sorted.map { "\(jsonQuote($0.key)):\($0.value)" }
        return "{\(entries.joined(separator: ","))}"
    }
}

/// Persists up to 12 submitted Report IDs in `UserDefaults`.
public struct TrackerReportHistoryStore: @unchecked Sendable {
    public static let defaultStorageKey = "oneios.tracker.submittedReportIDs"

    private let defaults: UserDefaults
    private let key: String

    public init(
        defaults: UserDefaults = .standard,
        key: String = TrackerReportHistoryStore.defaultStorageKey
    ) {
        self.defaults = defaults
        self.key = key
    }

    public func loadReportIDs() -> [Int] {
        if let raw = defaults.string(forKey: key), !raw.isEmpty {
            let parsed = raw
                .split(separator: ",")
                .compactMap { OneiOSTrackerReport.reportId(from: String($0)) }
            return Array(parsed.prefix(OneiOSTrackerReport.maxSavedReports))
        }
        if let ints = defaults.array(forKey: key) as? [Int] {
            return Array(ints.filter { $0 > 0 }.prefix(OneiOSTrackerReport.maxSavedReports))
        }
        return []
    }

    @discardableResult
    public func remember(_ id: Int) -> [Int] {
        let updated = OneiOSTrackerReport.rememberReport(current: loadReportIDs(), id: id)
        save(updated)
        return updated
    }

    @discardableResult
    public func forget(_ id: Int) -> [Int] {
        let updated = loadReportIDs().filter { $0 != id }
        save(updated)
        return updated
    }

    private func save(_ ids: [Int]) {
        let serialized = ids.map(String.init).joined(separator: ",")
        defaults.set(serialized, forKey: key)
    }
}

/// High-level outcome of attempting a full attested tracker submission.
public enum AttestedReportOutcome: Sendable, Equatable {
    case submitted(OneiOSTrackerReport.Submitted)
    case standaloneFallback(reason: String, draftJSON: String)
    case failed(message: String, draftJSON: String)
}

/// Network + host attestation client for submitting reports and checking status on `https://hackios.appaiproxy.com`.
public final class TrackerReportService: @unchecked Sendable {
    public let trackerURL: String
    public let apiKey: String?
    public let userAgent: String
    public let controlClient: OneiOSControlClient
    public let historyStore: TrackerReportHistoryStore
    private let session: URLSession

    public init(
        trackerURL: String = OneiOSTrackerReport.defaultTrackerURL,
        apiKey: String? = Bundle.main.infoDictionary?["OneiOSTrackerKey"] as? String,
        userAgent: String? = nil,
        controlClient: OneiOSControlClient = OneiOSControlClient(),
        historyStore: TrackerReportHistoryStore = TrackerReportHistoryStore(),
        session: URLSession = .shared
    ) {
        var base = trackerURL
        while base.hasSuffix("/") { base.removeLast() }
        self.trackerURL = base
        let trimmedKey = apiKey?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        self.apiKey = trimmedKey.isEmpty ? nil : trimmedKey
        let ver = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "1.0"
        self.userAgent = userAgent ?? "OneiOS-App/\(ver)"
        self.controlClient = controlClient
        self.historyStore = historyStore
        self.session = session
    }

    /// `POST /api/reports/challenge` (with transparent fallback to `GET` if server answers HTTP 405).
    public func fetchChallenge() async -> Result<OneiOSTrackerReport.Challenge, TrackerReportError> {
        guard let url = URL(string: "\(trackerURL)/api/reports/challenge") else {
            return .failure(TrackerReportError("Invalid tracker challenge URL."))
        }

        let first = await performRequest(url: url, method: "POST", body: nil, timeout: 10)
        switch first {
        case .success(let (code, body)):
            if code == 405 {
                let retry = await performRequest(url: url, method: "GET", body: nil, timeout: 10)
                switch retry {
                case .success(let (retryCode, retryBody)):
                    guard retryCode == 200 || retryCode == 201 else {
                        return .failure(TrackerReportError(
                            "Could not get a report challenge: \(OneiOSTrackerReport.httpError(statusCode: retryCode, body: retryBody))"
                        ))
                    }
                    return OneiOSTrackerReport.parseChallenge(retryBody)
                case .failure(let err):
                    return .failure(err)
                }
            }
            guard code == 200 || code == 201 else {
                return .failure(TrackerReportError(
                    "Could not get a report challenge: \(OneiOSTrackerReport.httpError(statusCode: code, body: body))"
                ))
            }
            return OneiOSTrackerReport.parseChallenge(body)
        case .failure(let err):
            return .failure(err)
        }
    }

    /// Ask the OneiOS host bridge (`control.sock` or `attest.request` -> `attest.response.json`) to
    /// solve the tracker PoW challenge using the same `oneios-tool` attestation system as Android OneOS.
    public func requestHostAttestation(
        for challenge: OneiOSTrackerReport.Challenge,
        timeoutSeconds: Int = 15
    ) async -> HostAttestationResult {
        let client = self.controlClient
        let req = HostAttestationRequest(
            nonce: challenge.nonce,
            sig: challenge.sig,
            expiresAt: challenge.expiresAt,
            difficulty: challenge.difficulty
        )
        return await Task.detached(priority: .userInitiated) {
            client.requestAttestation(req, timeoutSeconds: timeoutSeconds)
        }.value
    }

    /// `POST /api/reports` with exact JSON body parity to `OneiosTrackerReport.kt`.
    public func submitReport(
        _ payload: OneiOSTrackerReport.Payload
    ) async -> Result<OneiOSTrackerReport.Submitted, TrackerReportError> {
        guard let url = URL(string: "\(trackerURL)/api/reports") else {
            return .failure(TrackerReportError("Invalid tracker report URL."))
        }
        let bodyData = OneiOSTrackerReport.jsonBody(payload)
        let response = await performRequest(
            url: url,
            method: "POST",
            body: bodyData,
            contentType: "application/json; charset=utf-8",
            timeout: 30
        )
        switch response {
        case .success(let (code, text)):
            let parsed = OneiOSTrackerReport.parseSubmitResponse(
                trackerUrl: trackerURL,
                statusCode: code,
                body: text
            )
            if case .success(let submitted) = parsed {
                historyStore.remember(submitted.reportId)
            }
            return parsed
        case .failure(let err):
            return .failure(err)
        }
    }

    /// `GET /api/reports/{id}` to inspect report status and linked GitHub issue number.
    public func fetchReportStatus(
        reportId: Int
    ) async -> Result<OneiOSTrackerReport.Status, TrackerReportError> {
        guard reportId > 0, let url = URL(string: "\(trackerURL)/api/reports/\(reportId)") else {
            return .failure(TrackerReportError("Invalid report ID."))
        }
        let response = await performRequest(url: url, method: "GET", body: nil, timeout: 10)
        switch response {
        case .success(let (code, text)):
            guard code == 200 else {
                return .failure(TrackerReportError(OneiOSTrackerReport.httpError(statusCode: code, body: text)))
            }
            return OneiOSTrackerReport.parseReportStatus(trackerUrl: trackerURL, body: text)
        case .failure(let err):
            return .failure(err)
        }
    }

    /// End-to-end flow: fetch challenge -> host attestation -> submit report -> persist Report ID.
    /// Gracefully returns `.standaloneFallback` with copyable report JSON when running without host attestation.
    public func sendAttestedReport(
        draftPayload: OneiOSTrackerReport.Payload
    ) async -> AttestedReportOutcome {
        let draftJSON = OneiOSTrackerReport.prettyJSON(draftPayload)

        let challenge: OneiOSTrackerReport.Challenge
        switch await fetchChallenge() {
        case .success(let ch):
            challenge = ch
        case .failure(let err):
            return .failed(message: err.message, draftJSON: draftJSON)
        }

        let attestationPayload: HostAttestationPayload
        switch await requestHostAttestation(for: challenge) {
        case .attested(let att):
            attestationPayload = att
        case .hostRefused(let message):
            return .failed(message: "Host attestation refused: \(message)", draftJSON: draftJSON)
        case .standaloneUnavailable(let reason):
            return .standaloneFallback(
                reason: "Host attestation is unavailable (\(reason)). Use Copy Report JSON to export this draft locally.",
                draftJSON: draftJSON
            )
        }

        let attestedPayload = OneiOSTrackerReport.Payload(
            works: draftPayload.works,
            broken: draftPayload.broken,
            changed: draftPayload.changed,
            appVersion: draftPayload.appVersion,
            runtimeVersion: draftPayload.runtimeVersion,
            deviceModel: draftPayload.deviceModel,
            deviceSlug: draftPayload.deviceSlug,
            settings: draftPayload.settings,
            redactions: draftPayload.redactions,
            metricsJson: attestationPayload.metrics ?? draftPayload.metricsJson,
            attestationJson: attestationPayload.attestation
        )

        switch await submitReport(attestedPayload) {
        case .success(let submitted):
            return .submitted(submitted)
        case .failure(let err):
            return .failed(message: err.message, draftJSON: OneiOSTrackerReport.prettyJSON(attestedPayload))
        }
    }

    // MARK: - Private HTTP Helper

    private func performRequest(
        url: URL,
        method: String,
        body: Data?,
        contentType: String? = nil,
        timeout: TimeInterval
    ) async -> Result<(Int, String), TrackerReportError> {
        var req = URLRequest(url: url)
        req.httpMethod = method
        req.timeoutInterval = timeout
        req.setValue("application/json", forHTTPHeaderField: "Accept")
        req.setValue(userAgent, forHTTPHeaderField: "User-Agent")
        if let apiKey {
            req.setValue("Bearer \(apiKey)", forHTTPHeaderField: "Authorization")
        }
        if let contentType {
            req.setValue(contentType, forHTTPHeaderField: "Content-Type")
        }
        req.httpBody = body

        do {
            let (data, response): (Data, URLResponse) = try await withCheckedThrowingContinuation { continuation in
                let task = session.dataTask(with: req) { data, response, error in
                    if let error {
                        continuation.resume(throwing: error)
                    } else if let response {
                        continuation.resume(returning: (data ?? Data(), response))
                    } else {
                        continuation.resume(throwing: TrackerReportError("Tracker request returned no response."))
                    }
                }
                task.resume()
            }
            guard let http = response as? HTTPURLResponse else {
                return .failure(TrackerReportError("Tracker did not return an HTTP response."))
            }
            let capped = data.count > 262_144 ? data.prefix(262_144) : data
            let text = String(data: capped, encoding: .utf8) ?? ""
            return .success((http.statusCode, text))
        } catch {
            return .failure(TrackerReportError(error.localizedDescription))
        }
    }
}
