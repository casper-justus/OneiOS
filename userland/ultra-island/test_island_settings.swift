// SPDX-License-Identifier: MIT
// Host-only companion fixture. The socket and plist are confined to a temporary directory.
import Foundation
#if canImport(Glibc)
import Glibc
#else
import Darwin
#endif

enum SettingsFailure: Error { case missingIslandWakeup }

@main
struct IslandSettingsTest {
    static func main() throws {
        let dir = URL(fileURLWithPath: "/tmp/oneios-island-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: dir) }
        let url = dir.appendingPathComponent("com.oneios.island.plist")
        let store = IslandPreferencesStore(plistPath: url.path, notificationName: "org.oneios.island.host-test")
        var old = DynamicIslandPreferences(mode: .off, topOffsetPt: -10.9, compactScale: 1.0).toPlistDictionary()
        old["savedLayouts"] = ["custom"]
        try PropertyListSerialization.data(fromPropertyList: old, format: .xml, options: 0).write(to: url)

        #if canImport(Glibc)
        let fd = socket(AF_UNIX, Int32(SOCK_DGRAM.rawValue), 0)
        let flags = Int32(MSG_DONTWAIT)
        #else
        let fd = socket(AF_UNIX, SOCK_DGRAM, 0)
        let flags = MSG_DONTWAIT
        #endif
        precondition(fd >= 0)
        defer { close(fd) }
        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let name = dir.appendingPathComponent(".oneios-island.sock").path.utf8CString
        withUnsafeMutableBytes(of: &address.sun_path) { buffer in
            precondition(name.count <= buffer.count)
            name.withUnsafeBytes { buffer.copyBytes(from: $0) }
        }
        let result = withUnsafePointer(to: &address) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        precondition(result == 0)

        var prefs = store.load()
        precondition(prefs.mode == .off && prefs.topOffsetPt == -10.9 && prefs.compactScale == 1)
        for step in -110 ... -43 {
            prefs.mode = .punchDot
            prefs.topOffsetPt = Double(step) / 10
            let layout = prefs.computedGeometry()
            precondition(abs(layout.topPt - (11 + prefs.topOffsetPt)) < 0.00001)
            precondition(layout.topPt + layout.heightPt >= 29.69999)
        }

        prefs.topOffsetPt = 8 // legacy offset remains stored until edited
        prefs.compactScale = 0.575
        for mode in DynamicIslandMode.allCases {
            prefs.mode = mode
            for expand in [true, false] {
                prefs.expandOnLiveActivity = expand
                let preview = prefs.computedGeometry(expanded: true)
                precondition(preview.visibleWhenIdle == (mode != .off || expand))
                precondition(preview.expanded == (mode == .standard || expand))
                let saved = store.save(prefs, preview: expand)
                precondition(saved.savedToSystemPlist && !saved.savedToUserDefaultsFallback)
                var wake: UInt8 = 0
                guard recv(fd, &wake, 1, flags) == 1 && wake == 49 else { throw SettingsFailure.missingIslandWakeup }
                let actual = store.load()
                precondition(actual.mode == mode && actual.expandOnLiveActivity == expand)
                precondition(actual.topOffsetPt == 8 && actual.compactScale == 0.575)
                let dict = try PropertyListSerialization.propertyList(from: Data(contentsOf: url), format: nil)
                precondition((dict as? [String: Any])?["savedLayouts"] as? [String] == ["custom"])
            }
        }
        print("ultra-island: Swift preview, final saves, socket wakeups and layout preservation passed")
    }
}
