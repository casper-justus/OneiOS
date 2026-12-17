// SPDX-License-Identifier: MIT
// ContentView.swift — Root container with Liquid Glass backdrop, compact status header,
// four tab views, floating LiquidGlassTabBar, and Return-to-Android confirmation dialog.

import SwiftUI

struct ContentView: View {
    @Bindable var store: TelemetryStore
    @State private var selectedTab: OneiOSTab = .overview
    @State private var showReturnConfirmation: Bool = false

    var body: some View {
        ZStack(alignment: .bottom) {
            LiquidGlassBackdrop()

            VStack(spacing: 0) {
                headerBar
                    .padding(.horizontal, 16)
                    .padding(.top, 8)
                    .padding(.bottom, 10)

                Group {
                    switch selectedTab {
                    case .overview:
                        OverviewView(
                            store: store,
                            onRequestReturn: { showReturnConfirmation = true }
                        )
                    case .thermals:
                        ThermalsChartsView(store: store)
                    case .island:
                        DynamicIslandView(store: store)
                    case .logs:
                        LogsDebugView(store: store)
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .animation(.snappy(duration: 0.25), value: selectedTab)
            }
            .safeAreaInset(edge: .bottom) {
                LiquidGlassTabBar(selection: $selectedTab)
                    .padding(.top, 6)
            }
        }
        .alert("Return to Android (One UI)?", isPresented: $showReturnConfirmation) {
            Button("Cancel", role: .cancel) {}
            Button("Return to One UI", role: .destructive) {
                store.triggerReturnToAndroid()
            }
        } message: {
            Text(
                "OneiOS will notify the host return watcher via \(OneiOSPaths.controlSocket) (or \(OneiOSPaths.returnRequest)) and cleanly restore One UI."
            )
        }
    }

    private var headerBar: some View {
        LiquidGlassGroup(spacing: 10) {
            HStack(spacing: 12) {
                HStack(spacing: 10) {
                    ZStack {
                        Circle()
                            .fill(Color.accentColor.opacity(0.18))
                            .frame(width: 36, height: 36)
                        Image(systemName: "cpu.fill")
                            .font(.system(size: 16, weight: .semibold))
                            .foregroundStyle(Color.accentColor)
                    }

                    VStack(alignment: .leading, spacing: 1) {
                        Text("OneiOS")
                            .font(.system(size: 18, weight: .bold, design: .rounded))
                        Text("\(store.snapshot.device.marketingName)  |  iOS \(store.snapshot.device.iosVersion)")
                            .font(.system(size: 11.5, weight: .medium, design: .rounded))
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                }

                Spacer(minLength: 8)

                HStack(spacing: 6) {
                    Image(systemName: store.source.symbolName)
                        .font(.system(size: 11, weight: .semibold))
                    Text(store.source == .hostBridge ? "Live" : "Local")
                        .font(.system(size: 11.5, weight: .semibold, design: .rounded))
                }
                .foregroundStyle(store.source == .hostBridge ? Color.green : Color.orange)
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .oneiosGlassCapsule(
                    tint: store.source == .hostBridge ? .green : .orange,
                    interactive: false
                )
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
            .oneiosGlassCard(cornerRadius: 22)
        }
    }
}
