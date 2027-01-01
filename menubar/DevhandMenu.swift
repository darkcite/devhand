// Menu bar status for devhand. It only displays what `devhand status` prints
// and never touches the job files itself.

import AppKit
import ServiceManagement
import SwiftUI

// MARK: Data

struct Status: Decodable {
    struct Server: Decodable, Identifiable {
        let pid: Int
        let client: String
        let lastCallMs: Double?
        var id: Int { pid }
    }

    struct Job: Decodable, Identifiable {
        let id: String
        let cmd: String
        let cwd: String
        let log: String
        let startedMs: Double
        let endedMs: Double?
        let exit: Int?
        let signal: Int?
        let reason: String?
        let lost: Bool
    }

    let version: String
    let servers: [Server]
    let running: [Job]
    let finished: [Job]
    let freeGib: Double
    let jobsDir: String
}

@MainActor
final class Model: ObservableObject {
    @Published var status: Status?
    @Published var problem: String?
    @Published var now = Date()
    /// While the panel is closed only the icon needs updating, so less often.
    var panelOpen = false
    private var ticks = 0
    private var busy = false
    private var timer: Timer?

    /// The server app is installed next to this one.
    nonisolated static let binary: URL = {
        if let path = ProcessInfo.processInfo.environment["DEVHAND_BIN"] {
            return URL(fileURLWithPath: path)
        }
        return Bundle.main.bundleURL.deletingLastPathComponent()
            .appendingPathComponent("devhand.app/Contents/MacOS/devhand")
    }()

    func start() {
        refresh()
        let timer = Timer(timeInterval: 2, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.tick() }
        }
        timer.tolerance = 0.5
        RunLoop.main.add(timer, forMode: .common)
        self.timer = timer
    }

    private func tick() {
        ticks += 1
        if panelOpen || ticks % 2 == 0 { refresh() }
    }

    func refresh() {
        now = Date()
        guard !busy else { return }
        busy = true
        Task {
            let result = await Self.run(["status"])
            busy = false
            switch result {
            case .success(let data):
                do {
                    status = try Self.decode(data)
                    problem = nil
                } catch {
                    problem = "Unexpected status from devhand. Update both apps."
                }
            case .failure(let error):
                problem = error.localizedDescription
            }
        }
    }

    func stop(_ job: Status.Job) {
        Task {
            _ = await Self.run(["kill", job.id])
            refresh()
        }
    }

    nonisolated static func decode(_ data: Data) throws -> Status {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(Status.self, from: data)
    }

    nonisolated static func run(_ args: [String]) async -> Result<Data, Error> {
        await withCheckedContinuation { done in
            DispatchQueue.global(qos: .utility).async {
                let process = Process()
                let pipe = Pipe()
                process.executableURL = binary
                process.arguments = args
                process.standardInput = FileHandle.nullDevice
                process.standardOutput = pipe
                process.standardError = FileHandle.nullDevice
                do {
                    try process.run()
                    let data = pipe.fileHandleForReading.readDataToEndOfFile()
                    process.waitUntilExit()
                    done.resume(returning: .success(data))
                } catch {
                    done.resume(returning: .failure(error))
                }
            }
        }
    }
}

func span(_ seconds: Double) -> String {
    let s = Int(max(0, seconds))
    if s < 60 { return "\(s)s" }
    if s < 3600 { return "\(s / 60)m \(s % 60)s" }
    if s < 86400 { return "\(s / 3600)h \(s % 3600 / 60)m" }
    return "\(s / 86400)d \(s % 86400 / 3600)h"
}

func since(_ ms: Double, _ now: Date) -> Double { now.timeIntervalSince1970 - ms / 1000 }

// MARK: Views

struct Panel: View {
    @ObservedObject var model: Model
    @State private var atLogin = SMAppService.mainApp.status == .enabled

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            header
            if let problem = model.problem {
                Label(problem, systemImage: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let status = model.status {
                Divider()
                running(status.running)
                if !status.finished.isEmpty {
                    Divider()
                    section("Recent")
                    ForEach(status.finished.prefix(6)) { FinishedRow(job: $0, now: model.now) }
                }
            }
            Divider()
            footer
        }
        .font(.system(size: 12))
        .padding(14)
        .frame(width: 360)
        .onAppear { model.panelOpen = true; model.refresh() }
        .onDisappear { model.panelOpen = false }
    }

    private var header: some View {
        HStack(spacing: 8) {
            Circle()
                .fill(servers.isEmpty ? Color.secondary : Color.green)
                .frame(width: 8, height: 8)
            VStack(alignment: .leading, spacing: 1) {
                Text("devhand").font(.system(size: 13, weight: .semibold))
                Text(connection).foregroundStyle(.secondary)
            }
            Spacer()
            if let free = model.status?.freeGib {
                Text("\(Int(free)) GiB free")
                    .foregroundStyle(free < 10 ? AnyShapeStyle(.red) : AnyShapeStyle(.secondary))
            }
        }
    }

    private var servers: [Status.Server] { model.status?.servers ?? [] }

    private var connection: String {
        guard !servers.isEmpty else { return "No client connected" }
        let names = Array(Set(servers.map(\.client))).sorted().joined(separator: ", ")
        let count = servers.count > 1 ? " (\(servers.count) connections)" : ""
        guard let last = servers.compactMap(\.lastCallMs).max() else { return names + count }
        return "\(names)\(count), active \(span(since(last, model.now))) ago"
    }

    @ViewBuilder
    private func running(_ jobs: [Status.Job]) -> some View {
        section(jobs.isEmpty ? "Running" : "Running (\(jobs.count))")
        if jobs.isEmpty {
            Text("Nothing is running").foregroundStyle(.secondary)
        }
        ForEach(jobs.prefix(8)) { job in
            RunningRow(job: job, now: model.now) { model.stop(job) }
        }
        if jobs.count > 8 {
            Text("and \(jobs.count - 8) more").foregroundStyle(.secondary)
        }
    }

    private func section(_ title: String) -> some View {
        Text(title).font(.system(size: 11, weight: .semibold)).foregroundStyle(.secondary)
    }

    private var footer: some View {
        HStack {
            Toggle("Start at login", isOn: $atLogin)
                .toggleStyle(.checkbox)
                .onChange(of: atLogin) { _, on in
                    do {
                        if on { try SMAppService.mainApp.register() }
                        else { try SMAppService.mainApp.unregister() }
                    } catch {
                        model.problem = "Start at login: \(error.localizedDescription)"
                    }
                    atLogin = SMAppService.mainApp.status == .enabled
                }
            Spacer()
            Button("Jobs Folder") {
                if let dir = model.status?.jobsDir {
                    NSWorkspace.shared.open(URL(fileURLWithPath: dir))
                }
            }
            .disabled(model.status == nil)
            Button("Quit") { NSApp.terminate(nil) }
                .help("Closes this status display. devhand itself keeps working.")
        }
        .controlSize(.small)
    }
}

struct JobText: View {
    let job: Status.Job
    let detail: String

    var body: some View {
        VStack(alignment: .leading, spacing: 1) {
            Text(job.cmd)
                .font(.system(size: 11.5, design: .monospaced))
                .lineLimit(1)
                .truncationMode(.tail)
            Text("\((job.cwd as NSString).lastPathComponent) · \(detail)")
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .contentShape(Rectangle())
        .help("\(job.cmd)\n\nJob \(job.id) in \(job.cwd)\nClick to open the log")
        .onTapGesture { NSWorkspace.shared.open(URL(fileURLWithPath: job.log)) }
    }
}

struct RunningRow: View {
    let job: Status.Job
    let now: Date
    let stop: () -> Void
    @State private var asking = false
    @State private var stopping = false

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "play.circle.fill").foregroundStyle(.blue)
            JobText(job: job, detail: span(since(job.startedMs, now)))
            if stopping {
                ProgressView().controlSize(.mini)
            } else if asking {
                // A job belongs to a session that may be waiting for it.
                Button("Stop") { stopping = true; stop() }.tint(.red)
                Button("Keep") { asking = false }
            } else {
                Button { asking = true } label: { Image(systemName: "stop.circle") }
                    .buttonStyle(.plain)
                    .foregroundStyle(.secondary)
                    .help("Stop this job")
                    .accessibilityLabel("Stop this job")
            }
        }
        .controlSize(.small)
    }
}

struct FinishedRow: View {
    let job: Status.Job
    let now: Date

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: icon).foregroundStyle(color)
            JobText(job: job, detail: "\(outcome), \(span(since(job.endedMs ?? job.startedMs, now))) ago")
        }
    }

    private var failed: Bool { job.exit != 0 }
    private var stopped: Bool { job.reason == "killed" }
    private var icon: String {
        if stopped { return "stop.circle.fill" }
        return failed ? "xmark.circle.fill" : "checkmark.circle.fill"
    }
    private var color: Color { stopped ? .secondary : failed ? .red : .green }

    private var outcome: String {
        let took = job.endedMs.map { span(($0 - job.startedMs) / 1000) } ?? "?"
        switch job.reason {
        case "killed": return "stopped after \(took)"
        case "max_runtime": return "time limit, \(took)"
        case "log_cap": return "log too large, \(took)"
        case "spawn_error": return "could not start"
        default: break
        }
        if job.lost { return "lost" }
        if let signal = job.signal { return "signal \(signal) after \(took)" }
        return job.exit == 0 ? "done in \(took)" : "exit \(job.exit ?? -1) after \(took)"
    }
}

// MARK: App

@main
struct DevhandMenu: App {
    @StateObject private var model: Model

    init() {
        let model = Model()
        _model = StateObject(wrappedValue: model)
        if let i = CommandLine.arguments.firstIndex(of: "--snapshot"), i + 1 < CommandLine.arguments.count {
            snapshot(model, to: CommandLine.arguments[i + 1])
        }
        model.start()
    }

    var body: some Scene {
        MenuBarExtra {
            Panel(model: model)
        } label: {
            let count = model.status?.running.count ?? 0
            Image(systemName: model.problem != nil ? "exclamationmark.triangle" : count > 0 ? "terminal.fill" : "terminal")
                .accessibilityLabel("devhand")
            if count > 0 { Text("\(count)") }
        }
        .menuBarExtraStyle(.window)
    }
}

/// Draws the panel into a PNG, to check its look without opening it.
@MainActor
func snapshot(_ model: Model, to path: String) -> Never {
    let process = Process()
    let pipe = Pipe()
    process.executableURL = Model.binary
    process.arguments = ["status"]
    process.standardOutput = pipe
    try? process.run()
    model.status = try? Model.decode(pipe.fileHandleForReading.readDataToEndOfFile())
    _ = NSApplication.shared
    let dark = ProcessInfo.processInfo.environment["DEVHAND_DARK"] != nil
    let view = NSHostingView(rootView: Panel(model: model).background(Color(nsColor: .windowBackgroundColor)))
    view.appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
    let window = NSWindow(contentRect: .zero, styleMask: .borderless, backing: .buffered, defer: false)
    window.contentView = view
    window.setContentSize(view.fittingSize)
    view.layoutSubtreeIfNeeded()
    RunLoop.main.run(until: Date().addingTimeInterval(0.3))
    guard let image = view.bitmapImageRepForCachingDisplay(in: view.bounds) else { exit(1) }
    view.cacheDisplay(in: view.bounds, to: image)
    guard let png = image.representation(using: .png, properties: [:]),
          (try? png.write(to: URL(fileURLWithPath: path))) != nil else { exit(1) }
    exit(0)
}
