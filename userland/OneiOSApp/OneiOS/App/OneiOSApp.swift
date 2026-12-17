// SPDX-License-Identifier: MIT
// OneiOSApp.swift — Entry point for the OneiOS system companion app (org.oneios.ControlCenter).

import SwiftUI

@main
struct OneiOSApp: App {
    @Environment(\.scenePhase) private var scenePhase
    @State private var store = TelemetryStore()

    var body: some Scene {
        WindowGroup {
            ContentView(store: store)
                .task {
                    store.start()
                }
                .onChange(of: scenePhase) { _, newPhase in
                    switch newPhase {
                    case .active:
                        store.start()
                    case .background:
                        store.stop()
                    case .inactive:
                        break
                    @unknown default:
                        break
                    }
                }
        }
    }
}
