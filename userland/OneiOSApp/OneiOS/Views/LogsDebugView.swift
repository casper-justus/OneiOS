// SPDX-License-Identifier: MIT
// LogsDebugView.swift — Live tail of OneiOS host/guest diagnostic lines from
// /private/var/run/oneios/telemetry.json and /private/var/run/oneios/recent.log
// with search, category filter chips, auto-scroll, and copy-to-clipboard.

import SwiftUI

#if canImport(UIKit)
import UIKit
#endif

struct LogsDebugView: View {
    let store: TelemetryStore

    @State private var selectedCategory: LogCategory = .all
    @State private var searchText: String = ""
    @State private var autoScroll: Bool = true
    @State private var copiedLogs: Bool = false
    @State private var showReportSheet: Bool = false
    @Namespace private var filterNamespace

    private var filtered: [LogEntry] {
        store.filteredLogs(category: selectedCategory, searchText: searchText)
    }

    var body: some View {
        VStack(spacing: 10) {
            searchAndActionsBar
                .padding(.horizontal, 16)

            filterChipsBar

            logStreamCard
                .padding(.horizontal, 16)
                .padding(.bottom, 12)
        }
        .padding(.top, 4)
        .sheet(isPresented: $showReportSheet) {
            ReportSheetView(store: store)
        }
    }

    private var searchAndActionsBar: some View {
        LiquidGlassGroup(spacing: 8) {
            HStack(spacing: 8) {
                HStack(spacing: 8) {
                    Image(systemName: "magnifyingglass")
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(.secondary)
                    TextField("Filter logs...", text: $searchText)
                        .font(.system(size: 13.5, design: .rounded))
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    if !searchText.isEmpty {
                        Button {
                            searchText = ""
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .font(.system(size: 13))
                                .foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                    }
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 9)
                .oneiosGlassCapsule()

                Button {
                    autoScroll.toggle()
                } label: {
                    Image(systemName: autoScroll ? "arrow.down.to.line.circle.fill" : "arrow.down.to.line.circle")
                        .font(.system(size: 15, weight: .semibold))
                        .foregroundStyle(autoScroll ? Color.cyan : Color.secondary)
                        .padding(9)
                }
                .buttonStyle(.plain)
                .oneiosGlassCapsule(tint: autoScroll ? .cyan : nil, interactive: true)

                Button {
                    copyFilteredLogs()
                } label: {
                    Label(
                        copiedLogs ? "Copied" : "Copy",
                        systemImage: copiedLogs ? "checkmark" : "doc.on.doc"
                    )
                    .font(.system(size: 12.5, weight: .semibold, design: .rounded))
                    .padding(.horizontal, 11)
                    .padding(.vertical, 9)
                }
                .buttonStyle(.plain)
                .oneiosGlassCapsule(tint: copiedLogs ? .green : nil, interactive: true)

                Button {
                    showReportSheet = true
                } label: {
                    Label("Report", systemImage: "paperplane.fill")
                        .font(.system(size: 12.5, weight: .semibold, design: .rounded))
                        .padding(.horizontal, 11)
                        .padding(.vertical, 9)
                }
                .buttonStyle(.plain)
                .oneiosGlassCapsule(tint: .accentColor, interactive: true)
            }
        }
    }

    private var filterChipsBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            LiquidGlassGroup(spacing: 8) {
                HStack(spacing: 8) {
                    ForEach(LogCategory.filterChips) { chip in
                        let isSelected = (selectedCategory == chip)
                        Button {
                            withAnimation(.spring(response: 0.30, dampingFraction: 0.78)) {
                                selectedCategory = chip
                            }
                        } label: {
                            HStack(spacing: 5) {
                                Image(systemName: chip.symbolName)
                                    .font(.system(size: 11, weight: .semibold))
                                Text(chip.title)
                                    .font(.system(size: 12, weight: .semibold, design: .rounded))
                            }
                            .foregroundStyle(isSelected ? Color.accentColor : Color.primary.opacity(0.8))
                            .padding(.horizontal, 11)
                            .padding(.vertical, 7)
                        }
                        .buttonStyle(.plain)
                        .oneiosGlassCapsule(
                            tint: isSelected ? Color.accentColor : nil,
                            interactive: true,
                            morphID: isSelected ? "log-chip-selected" : "log-chip-\(chip.rawValue)",
                            namespace: filterNamespace
                        )
                    }
                }
                .padding(.horizontal, 16)
            }
        }
    }

    private var logStreamCard: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Label("Diagnostic Tail", systemImage: "terminal")
                    .font(.system(size: 13.5, weight: .semibold, design: .rounded))
                Spacer()
                Text("\(filtered.count) lines")
                    .font(.system(size: 11, weight: .semibold, design: .monospaced))
                    .foregroundStyle(.secondary)
                Button {
                    Task { await store.refreshNow() }
                } label: {
                    Image(systemName: "arrow.clockwise")
                        .font(.system(size: 12.5, weight: .semibold))
                }
                .buttonStyle(.plain)
            }

            Divider().opacity(0.35)

            if filtered.isEmpty {
                VStack(spacing: 8) {
                    Image(systemName: "text.magnifyingglass")
                        .font(.system(size: 28, weight: .light))
                        .foregroundStyle(.secondary)
                    Text("No matching diagnostic lines")
                        .font(.system(size: 13.5, weight: .semibold, design: .rounded))
                        .foregroundStyle(.secondary)
                    Text("Reads \(OneiOSPaths.telemetryJSON) and \(OneiOSPaths.recentLog)")
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(.secondary)
                        .multilineTextAlignment(.center)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .padding(.vertical, 32)
            } else {
                ScrollViewReader { proxy in
                    ScrollView {
                        LazyVStack(alignment: .leading, spacing: 6) {
                            ForEach(filtered) { entry in
                                logRow(entry)
                                    .id(entry.id)
                            }
                        }
                        .padding(.vertical, 4)
                    }
                    .onChange(of: filtered.last?.id) { _, lastID in
                        if autoScroll, let lastID {
                            withAnimation(.easeOut(duration: 0.2)) {
                                proxy.scrollTo(lastID, anchor: .bottom)
                            }
                        }
                    }
                }
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .oneiosGlassCard(cornerRadius: 24)
    }

    private func logRow(_ entry: LogEntry) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 6) {
                if !entry.timestamp.isEmpty {
                    Text(entry.timestamp)
                        .font(.system(size: 10, weight: .medium, design: .monospaced))
                        .foregroundStyle(.secondary)
                }
                Text(entry.category.title.uppercased())
                    .font(.system(size: 9.5, weight: .bold, design: .monospaced))
                    .foregroundStyle(entry.level.tintColor)
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1.5)
                    .background(entry.level.tintColor.opacity(0.14), in: Capsule())
                Spacer()
            }

            Text(entry.message)
                .font(.system(size: 11.5, weight: .regular, design: .monospaced))
                .foregroundStyle(.primary)
                .textSelection(.enabled)
        }
        .padding(.vertical, 4)
        .padding(.horizontal, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.primary.opacity(0.035), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
    }

    private func copyFilteredLogs() {
        let joined = filtered.map { entry in
            let ts = entry.timestamp.isEmpty ? "--" : entry.timestamp
            return "[\(ts)] [\(entry.category.rawValue)] [\(entry.level.rawValue)] \(entry.message)"
        }.joined(separator: "\n")

        #if canImport(UIKit)
        UIPasteboard.general.string = joined.isEmpty ? store.diagnosticSnapshotReport() : joined
        #endif

        copiedLogs = true
        Task {
            try? await Task.sleep(for: .seconds(2))
            copiedLogs = false
        }
    }
}
