// SPDX-License-Identifier: MIT
// ControlProtocol.swift — Host control client shared with `control_link.rs`:
// 1. Primary transport: Unix domain stream socket `/private/var/run/oneios/control.sock`
//    - `return_to_android` (with fallback `/private/var/run/oneios/return.request`)
//    - `attest` (with fallback `/private/var/run/oneios/attest.request` -> `/private/var/run/oneios/attest.response.json`)
//    - `import_wifi` (opt-in, with fallback `/private/var/run/oneios/import_wifi.request`)
// 2. Tail reader for `/private/var/run/oneios/recent.log`

import Foundation

#if canImport(Darwin)
import Darwin
import Dispatch
#elseif canImport(Glibc)
import Glibc
#endif

/// Newline-delimited JSON request written to `/private/var/run/oneios/control.sock`.
public struct ControlCommandRequest: Codable, Sendable, Equatable {
    public let version: Int
    public let action: String
    public let source: String
    public let reason: String
    public let timestampMs: Int64

    public init(
        action: String,
        source: String = "org.oneios.ControlCenter",
        reason: String,
        timestampMs: Int64 = Int64(Date().timeIntervalSince1970 * 1000)
    ) {
        self.version = oneiOSTelemetrySchemaVersion
        self.action = action
        self.source = source
        self.reason = reason
        self.timestampMs = timestampMs
    }

    public static func returnToAndroid(
        reason: String = "user requested return from OneiOS app"
    ) -> ControlCommandRequest {
        ControlCommandRequest(action: "return_to_android", reason: reason)
    }

    public static func importWifi(
        reason: String = "user opted in to import saved Wi-Fi networks"
    ) -> ControlCommandRequest {
        ControlCommandRequest(action: "import_wifi", reason: reason)
    }
}

/// Wire request for host-side `oneios-tool` tracker challenge attestation over `control.sock`
/// or `/private/var/run/oneios/attest.request`.
public struct HostAttestationRequest: Codable, Sendable, Equatable {
    public let action: String
    public let nonce: String
    public let sig: String
    public let expiresAt: String
    public let difficulty: Int

    enum CodingKeys: String, CodingKey {
        case action
        case nonce
        case sig
        case expiresAt = "expires_at"
        case difficulty
    }

    public init(nonce: String, sig: String, expiresAt: String, difficulty: Int = 16) {
        self.action = "attest"
        self.nonce = nonce
        self.sig = sig
        self.expiresAt = expiresAt
        self.difficulty = difficulty
    }

    public func encodeLineJSON() throws -> Data {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        var data = try encoder.encode(self)
        data.append(0x0A)
        return data
    }
}

/// Transport that fulfilled a host attestation exchange.
public enum HostAttestationTransport: String, Sendable, Equatable {
    case controlSocket = "control_socket"
    case fileFallback = "file_fallback"
}

/// Attestation payload returned by host `oneios-tool` (`{ metrics, attestation, fingerprint }`).
public struct HostAttestationPayload: Sendable, Equatable {
    public let metrics: String?
    public let attestation: String?
    public let fingerprint: String?
    public let transport: HostAttestationTransport

    public init(
        metrics: String?,
        attestation: String?,
        fingerprint: String?,
        transport: HostAttestationTransport
    ) {
        self.metrics = metrics
        self.attestation = attestation
        self.fingerprint = fingerprint
        self.transport = transport
    }
}

/// Result of requesting host-side PoW attestation for a tracker challenge.
public enum HostAttestationResult: Sendable, Equatable {
    case attested(HostAttestationPayload)
    case hostRefused(message: String)
    case standaloneUnavailable(reason: String)

    public var payload: HostAttestationPayload? {
        if case .attested(let payload) = self {
            return payload
        }
        return nil
    }
}

/// Result of opt-in Import Saved Wi-Fi Networks request.
public enum ImportWifiResult: Sendable, Equatable {
    case sentViaControlSocket(message: String)
    case wroteImportRequestFile(path: String)
    case standaloneUnavailable(reason: String)

    public var isSuccess: Bool {
        switch self {
        case .sentViaControlSocket, .wroteImportRequestFile:
            return true
        case .standaloneUnavailable:
            return false
        }
    }

    public var title: String {
        switch self {
        case .sentViaControlSocket:
            return "Wi-Fi Import Requested"
        case .wroteImportRequestFile:
            return "Wi-Fi Import Queued"
        case .standaloneUnavailable:
            return "Standalone Preview Mode"
        }
    }

    public var detail: String {
        switch self {
        case .sentViaControlSocket(let msg):
            return msg.isEmpty ? "Host control socket accepted saved Wi-Fi network import." : msg
        case .wroteImportRequestFile(let path):
            return "Wrote opt-in Wi-Fi import request to \(path). The host bridge will import saved networks shortly."
        case .standaloneUnavailable(let reason):
            return "No active OneiOS host bridge found (\(reason)). On a live OneiOS session, this imports saved Android Wi-Fi networks on demand."
        }
    }
}

/// Newline-delimited JSON response returned from `/private/var/run/oneios/control.sock`.
public struct ControlCommandResponse: Codable, Sendable, Equatable {
    public let version: Int
    public let ok: Bool
    public let message: String

    public init(version: Int = oneiOSTelemetrySchemaVersion, ok: Bool, message: String) {
        self.version = version
        self.ok = ok
        self.message = message
    }
}

/// Result of attempting to trigger Return to Android (One UI).
public enum ReturnToAndroidResult: Sendable, Equatable {
    case sentViaControlSocket(message: String)
    case wroteReturnRequestFile(path: String)
    case standaloneUnavailable(reason: String)

    public var isSuccess: Bool {
        switch self {
        case .sentViaControlSocket, .wroteReturnRequestFile:
            return true
        case .standaloneUnavailable:
            return false
        }
    }

    public var title: String {
        switch self {
        case .sentViaControlSocket:
            return "Returning to One UI"
        case .wroteReturnRequestFile:
            return "Return Request Queued"
        case .standaloneUnavailable:
            return "Standalone Preview Mode"
        }
    }

    public var detail: String {
        switch self {
        case .sentViaControlSocket(let msg):
            return msg.isEmpty ? "Host control socket acknowledged return to Android." : msg
        case .wroteReturnRequestFile(let path):
            return "Wrote return request marker to \(path). One UI return watcher will switch back shortly."
        case .standaloneUnavailable(let reason):
            return "No active OneiOS host bridge found (\(reason)). On a live OneiOS session, this cleanly returns to One UI."
        }
    }
}

/// Client for OneiOS host control socket, file fallbacks, telemetry JSON, and recent logs.
public struct OneiOSControlClient: Sendable {
    public let telemetryPath: String
    public let controlSocketPath: String
    public let returnRequestPath: String
    public let attestRequestPath: String
    public let attestResponsePath: String
    public let importWifiRequestPath: String
    public let recentLogPath: String

    public init(
        telemetryPath: String = OneiOSPaths.telemetryJSON,
        controlSocketPath: String = OneiOSPaths.controlSocket,
        returnRequestPath: String = OneiOSPaths.returnRequest,
        attestRequestPath: String = OneiOSPaths.attestRequest,
        attestResponsePath: String = OneiOSPaths.attestResponse,
        importWifiRequestPath: String = OneiOSPaths.importWifiRequest,
        recentLogPath: String = OneiOSPaths.recentLog
    ) {
        self.telemetryPath = telemetryPath
        self.controlSocketPath = controlSocketPath
        self.returnRequestPath = returnRequestPath
        self.attestRequestPath = attestRequestPath
        self.attestResponsePath = attestResponsePath
        self.importWifiRequestPath = importWifiRequestPath
        self.recentLogPath = recentLogPath
    }

    /// Read and decode `/private/var/run/oneios/telemetry.json` if present and valid.
    public func readHostTelemetry() -> TelemetrySnapshot? {
        let url = URL(fileURLWithPath: telemetryPath)
        guard let data = try? Data(contentsOf: url), !data.isEmpty else {
            return nil
        }
        return try? TelemetrySnapshot.decode(from: data)
    }

    /// Request a clean return to Android (One UI).
    /// Tries `/private/var/run/oneios/control.sock` first, then falls back to `/private/var/run/oneios/return.request`.
    public func requestReturnToAndroid(
        reason: String = "user requested return from OneiOS app"
    ) -> ReturnToAndroidResult {
        let request = ControlCommandRequest.returnToAndroid(reason: reason)

        if let socketResponse = sendCommandOverUnixSocket(request) {
            if socketResponse.ok {
                return .sentViaControlSocket(message: socketResponse.message)
            }
        }

        // Fallback: atomic file write matching xnuhost / oneios_switch.sh convention.
        let iso = ISO8601DateFormatter().string(from: Date())
        let line = "app: \(request.source) \(request.reason) at \(iso)\n"
        let targetURL = URL(fileURLWithPath: returnRequestPath)
        let parentURL = targetURL.deletingLastPathComponent()

        guard FileManager.default.fileExists(atPath: parentURL.path) else {
            return .standaloneUnavailable(
                reason: "\(parentURL.path) does not exist"
            )
        }

        do {
            try Data(line.utf8).write(to: targetURL, options: .atomic)
            return .wroteReturnRequestFile(path: returnRequestPath)
        } catch {
            return .standaloneUnavailable(reason: error.localizedDescription)
        }
    }

    /// Opt-in request to import saved Android Wi-Fi networks into iOS.
    /// Sends `{"action":"import_wifi",...}` over `/private/var/run/oneios/control.sock`,
    /// falling back to atomic write of `/private/var/run/oneios/import_wifi.request`.
    public func requestImportSavedWifiNetworks(
        reason: String = "user opted in to import saved Wi-Fi networks"
    ) -> ImportWifiResult {
        let request = ControlCommandRequest.importWifi(reason: reason)

        if let socketResponse = sendCommandOverUnixSocket(request, timeoutSeconds: 5) {
            if socketResponse.ok {
                return .sentViaControlSocket(message: socketResponse.message)
            }
            return .standaloneUnavailable(
                reason: socketResponse.message.isEmpty
                    ? "Host bridge declined import_wifi request"
                    : socketResponse.message
            )
        }

        let targetURL = URL(fileURLWithPath: importWifiRequestPath)
        let parentURL = targetURL.deletingLastPathComponent()

        guard FileManager.default.fileExists(atPath: parentURL.path) else {
            return .standaloneUnavailable(reason: "\(parentURL.path) does not exist")
        }

        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        var payload: Data
        if let encoded = try? encoder.encode(request) {
            payload = encoded
            payload.append(0x0A)
        } else {
            payload = Data("{\"action\":\"import_wifi\"}\n".utf8)
        }

        do {
            try payload.write(to: targetURL, options: .atomic)
            return .wroteImportRequestFile(path: importWifiRequestPath)
        } catch {
            return .standaloneUnavailable(reason: error.localizedDescription)
        }
    }

    /// Exchange a tracker challenge with the OneiOS host bridge (`oneios-tool` attestation).
    /// Tries `/private/var/run/oneios/control.sock` first, then falls back to writing
    /// `/private/var/run/oneios/attest.request` and reading `/private/var/run/oneios/attest.response.json`.
    public func requestAttestation(
        _ request: HostAttestationRequest,
        timeoutSeconds: Int = 15
    ) -> HostAttestationResult {
        guard let linePayload = try? request.encodeLineJSON() else {
            return .standaloneUnavailable(reason: "Failed to encode attestation request JSON")
        }

        // 1. Primary transport: control.sock (allow up to 128 KiB for metrics + attestation).
        if let rawReply = sendRawJSONOverUnixSocket(
            linePayload,
            maxResponseBytes: 131_072,
            timeoutSeconds: timeoutSeconds
        ) {
            let parsed = Self.parseAttestationResponse(rawReply, transport: .controlSocket)
            if case .attested = parsed {
                return parsed
            }
            if case .hostRefused = parsed {
                return parsed
            }
        }

        // 2. Fallback transport: atomic attest.request -> attest.response.json.
        let reqURL = URL(fileURLWithPath: attestRequestPath)
        let respURL = URL(fileURLWithPath: attestResponsePath)
        let parentURL = reqURL.deletingLastPathComponent()

        guard FileManager.default.fileExists(atPath: parentURL.path) else {
            return .standaloneUnavailable(reason: "\(parentURL.path) does not exist")
        }

        // Remove stale response only if it carries a different challenge nonce.
        if let existingData = try? Data(contentsOf: respURL),
           !existingData.isEmpty,
           Self.responseBelongsToDifferentNonce(existingData, expectedNonce: request.nonce) {
            try? FileManager.default.removeItem(at: respURL)
        }

        do {
            try linePayload.write(to: reqURL, options: .atomic)
        } catch {
            return .standaloneUnavailable(reason: error.localizedDescription)
        }

        // Immediate read if already present (e.g. host responded synchronously or test fixture staged).
        if let immediateData = try? Data(contentsOf: respURL), !immediateData.isEmpty {
            let parsed = Self.parseAttestationResponse(immediateData, transport: .fileFallback)
            if case .attested = parsed {
                return parsed
            }
            if case .hostRefused = parsed {
                return parsed
            }
        }

        // On Darwin (iOS), wait event-driven via kqueue DispatchSource for the host bridge to
        // atomically move `attest.response.json` into place (no polling loop or sleep).
        #if canImport(Darwin)
        if timeoutSeconds > 0, let awaitedData = waitForAttestationResponseFile(
            at: respURL,
            in: parentURL,
            timeoutSeconds: timeoutSeconds
        ) {
            return Self.parseAttestationResponse(awaitedData, transport: .fileFallback)
        }
        #endif

        return .standaloneUnavailable(
            reason: "Host bridge did not write \(attestResponsePath)"
        )
    }

    /// Parse `{ metrics, attestation, fingerprint }` from either `control.sock` or `attest.response.json`.
    /// Accepts `metrics` and `attestation` as either JSON strings or nested JSON objects (matching `OneiosLogsJob.kt`).
    public static func parseAttestationResponse(
        _ data: Data,
        transport: HostAttestationTransport
    ) -> HostAttestationResult {
        guard let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return .standaloneUnavailable(reason: "Could not parse host attestation JSON")
        }

        if let ok = root["ok"] as? Bool, !ok {
            let msg = (root["message"] as? String)
                ?? (root["error"] as? String)
                ?? "Host refused attestation request"
            return .hostRefused(message: msg)
        }

        if let err = root["error"] as? String, !err.isEmpty {
            return .hostRefused(message: err)
        }

        let attestationText = normalizeJSONValueToString(root["attestation"])
        let metricsText = normalizeJSONValueToString(root["metrics_json"])
            ?? normalizeJSONValueToString(root["metrics"])
        let fingerprint = (root["fingerprint"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            .nilIfEmpty

        guard let attestationText, !attestationText.isEmpty else {
            return .standaloneUnavailable(reason: "Host attestation response missing attestation payload")
        }

        return .attested(
            HostAttestationPayload(
                metrics: metricsText,
                attestation: attestationText,
                fingerprint: fingerprint,
                transport: transport
            )
        )
    }

    private static func responseBelongsToDifferentNonce(_ data: Data, expectedNonce: String) -> Bool {
        guard let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return false
        }
        if let topNonce = root["nonce"] as? String, !topNonce.isEmpty {
            return topNonce != expectedNonce
        }
        if let attObj = root["attestation"] as? [String: Any],
           let attNonce = attObj["nonce"] as? String, !attNonce.isEmpty {
            return attNonce != expectedNonce
        }
        if let attStr = root["attestation"] as? String,
           let attData = attStr.data(using: .utf8),
           let attObj = try? JSONSerialization.jsonObject(with: attData) as? [String: Any],
           let attNonce = attObj["nonce"] as? String, !attNonce.isEmpty {
            return attNonce != expectedNonce
        }
        return false
    }

    private static func normalizeJSONValueToString(_ value: Any?) -> String? {
        if let str = value as? String {
            let trimmed = str.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : trimmed
        }
        if let dict = value as? [String: Any],
           JSONSerialization.isValidJSONObject(dict),
           let encoded = try? JSONSerialization.data(withJSONObject: dict, options: [.sortedKeys]),
           let text = String(data: encoded, encoding: .utf8) {
            return text
        }
        if let arr = value as? [Any],
           JSONSerialization.isValidJSONObject(arr),
           let encoded = try? JSONSerialization.data(withJSONObject: arr, options: [.sortedKeys]),
           let text = String(data: encoded, encoding: .utf8) {
            return text
        }
        return nil
    }

    #if canImport(Darwin)
    private func waitForAttestationResponseFile(
        at responseURL: URL,
        in directoryURL: URL,
        timeoutSeconds: Int
    ) -> Data? {
        let dirFD = open(directoryURL.path, O_EVTONLY)
        guard dirFD >= 0 else { return nil }

        let semaphore = DispatchSemaphore(value: 0)
        let queue = DispatchQueue(label: "org.oneios.attest.fs-watch")
        let source = DispatchSource.makeFileSystemObjectSource(
            fileDescriptor: dirFD,
            eventMask: [.write, .rename, .extend],
            queue: queue
        )
        source.setEventHandler {
            if let data = try? Data(contentsOf: responseURL), !data.isEmpty {
                semaphore.signal()
            }
        }
        source.setCancelHandler {
            close(dirFD)
        }
        source.resume()
        defer { source.cancel() }

        // Re-check after arming kqueue to avoid missing a rename between write and watch setup.
        if let data = try? Data(contentsOf: responseURL), !data.isEmpty {
            return data
        }

        _ = semaphore.wait(timeout: .now() + .seconds(timeoutSeconds))
        guard let data = try? Data(contentsOf: responseURL), !data.isEmpty else {
            return nil
        }
        return data
    }
    #endif

    /// Send a single newline-terminated JSON command over `AF_UNIX` `SOCK_STREAM`.
    public func sendCommandOverUnixSocket(
        _ command: ControlCommandRequest,
        timeoutSeconds: Int = 2
    ) -> ControlCommandResponse? {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        guard var payload = try? encoder.encode(command) else {
            return nil
        }
        payload.append(0x0A) // newline terminator

        guard let lineData = sendRawJSONOverUnixSocket(
            payload,
            maxResponseBytes: 8192,
            timeoutSeconds: timeoutSeconds
        ) else {
            return nil
        }

        if lineData.isEmpty {
            return ControlCommandResponse(ok: true, message: "Command accepted by host socket")
        }

        if let decoded = try? JSONDecoder().decode(ControlCommandResponse.self, from: lineData) {
            return decoded
        }

        if let plain = String(data: lineData, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines),
           !plain.isEmpty {
            let lower = plain.lowercased()
            let ok = !lower.hasPrefix("err") && !lower.hasPrefix("fail")
            return ControlCommandResponse(ok: ok, message: plain)
        }

        return nil
    }

    /// Low-level `AF_UNIX` `SOCK_STREAM` single newline-delimited request/response helper.
    private func sendRawJSONOverUnixSocket(
        _ payload: Data,
        maxResponseBytes: Int,
        timeoutSeconds: Int
    ) -> Data? {
        #if canImport(Darwin) || canImport(Glibc)
        guard FileManager.default.fileExists(atPath: controlSocketPath) else {
            return nil
        }

        #if canImport(Darwin)
        let sockType = SOCK_STREAM
        #else
        let sockType = Int32(SOCK_STREAM.rawValue)
        #endif

        let fd = socket(AF_UNIX, sockType, 0)
        guard fd >= 0 else { return nil }
        defer { close(fd) }

        var tv = timeval(tv_sec: timeoutSeconds, tv_usec: 0)
        _ = withUnsafePointer(to: &tv) { ptr in
            setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, ptr, socklen_t(MemoryLayout<timeval>.size))
        }
        _ = withUnsafePointer(to: &tv) { ptr in
            setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, ptr, socklen_t(MemoryLayout<timeval>.size))
        }

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)

        let pathBytes = Array(controlSocketPath.utf8)
        let maxPathLen = MemoryLayout.size(ofValue: addr.sun_path) - 1
        guard pathBytes.count <= maxPathLen else { return nil }

        withUnsafeMutableBytes(of: &addr.sun_path) { buf in
            for (idx, byte) in pathBytes.enumerated() {
                buf[idx] = byte
            }
            buf[pathBytes.count] = 0
        }

        let addrLen = socklen_t(MemoryLayout<sockaddr_un>.size)
        let connected = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                connect(fd, sockPtr, addrLen)
            }
        }
        guard connected == 0 else { return nil }

        let written = payload.withUnsafeBytes { rawBuf -> Int in
            guard let base = rawBuf.baseAddress else { return -1 }
            var total = 0
            while total < rawBuf.count {
                let n = send(fd, base.advanced(by: total), rawBuf.count - total, 0)
                if n <= 0 { return -1 }
                total += n
            }
            return total
        }
        guard written == payload.count else { return nil }

        var responseData = Data()
        var chunk = [UInt8](repeating: 0, count: 4096)
        while responseData.count < maxResponseBytes {
            let n = recv(fd, &chunk, chunk.count, 0)
            if n <= 0 { break }
            responseData.append(contentsOf: chunk[0..<n])
            if responseData.contains(0x0A) { break }
        }

        if let nl = responseData.firstIndex(of: 0x0A) {
            return responseData.subdata(in: 0..<nl)
        }
        return responseData
        #else
        return nil
        #endif
    }

    /// Read up to the last `maxLines` lines from `/private/var/run/oneios/recent.log`.
    public func readRecentLogEntries(maxLines: Int = 250) -> [LogEntry] {
        let url = URL(fileURLWithPath: recentLogPath)
        guard let handle = try? FileHandle(forReadingFrom: url) else {
            return []
        }
        defer { try? handle.close() }

        let fileSize = (try? handle.seekToEnd()) ?? 0
        let maxBytes: UInt64 = 65_536
        if fileSize > maxBytes {
            try? handle.seek(toOffset: fileSize - maxBytes)
        } else {
            try? handle.seek(toOffset: 0)
        }

        guard let data = try? handle.readToEnd(),
              let text = String(data: data, encoding: .utf8) else {
            return []
        }

        let rawLines = text
            .split(whereSeparator: \.isNewline)
            .suffix(maxLines)
            .map(String.init)

        return rawLines.enumerated().map { idx, line in
            Self.parseRawLogLine(line, sequence: idx)
        }
    }

    /// Parse structured `[HH:MM:SS.mmm] [category] [level] message` or unstructured `xnuhost.log` lines.
    public static func parseRawLogLine(_ raw: String, sequence: Int = 0) -> LogEntry {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            return LogEntry(id: "empty-\(sequence)", timestamp: "", category: .system, level: .info, message: "")
        }

        // Try structured `[timestamp] [category] [level] message`
        if trimmed.hasPrefix("[") {
            var remaining = trimmed[...]
            var tokens: [String] = []
            while remaining.hasPrefix("["), tokens.count < 3 {
                guard let closeIdx = remaining.firstIndex(of: "]") else { break }
                let token = String(remaining[remaining.index(after: remaining.startIndex)..<closeIdx])
                tokens.append(token)
                remaining = remaining[remaining.index(after: closeIdx)...].drop(while: { $0 == " " })
            }
            if tokens.count >= 2 && !remaining.isEmpty {
                let ts = tokens[0]
                let cat = LogCategory(rawValue: tokens[1].lowercased()) ?? LogCategory.infer(from: String(remaining))
                let lvl = tokens.count >= 3
                    ? (LogSeverity(rawValue: tokens[2].lowercased()) ?? LogSeverity.infer(from: String(remaining)))
                    : LogSeverity.infer(from: String(remaining))
                let msg = String(remaining)
                return LogEntry(id: "\(sequence)|\(ts)|\(msg)", timestamp: ts, category: cat, level: lvl, message: msg)
            }
        }

        // Unstructured line: extract leading timestamp if it starts with HH:MM:SS or ISO timestamp.
        let parts = trimmed.split(separator: " ", maxSplits: 1, omittingEmptySubsequences: true)
        var timestamp = ""
        var body = trimmed
        if parts.count == 2,
           parts[0].contains(":"),
           parts[0].count >= 8,
           parts[0].count <= 28,
           parts[0].first?.isNumber == true {
            timestamp = String(parts[0])
            body = String(parts[1])
        }

        return LogEntry(
            id: "\(sequence)|\(timestamp)|\(body)",
            timestamp: timestamp,
            category: LogCategory.infer(from: trimmed),
            level: LogSeverity.infer(from: trimmed),
            message: body
        )
    }

    /// Merge telemetry JSON logs with `recent.log` tail while preserving order and deduplicating exact matches.
    public static func mergeLogs(telemetryLogs: [LogEntry], fileLogs: [LogEntry], limit: Int = 300) -> [LogEntry] {
        var seen = Set<String>()
        var combined: [LogEntry] = []
        combined.reserveCapacity(min(limit, telemetryLogs.count + fileLogs.count))

        for entry in fileLogs + telemetryLogs {
            guard !entry.message.isEmpty else { continue }
            let key = "\(entry.timestamp)|\(entry.message)"
            if seen.insert(key).inserted {
                combined.append(entry)
            }
        }

        if combined.count > limit {
            return Array(combined.suffix(limit))
        }
        return combined
    }
}

private extension String {
    var nilIfEmpty: String? {
        isEmpty ? nil : self
    }
}
