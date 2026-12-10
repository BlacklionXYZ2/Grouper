import Foundation
import GrouperKit

@MainActor
final class MacHubController: ObservableObject {
    private static let hostLocallyKey = "grouper.mac.hostHubLocally"
    nonisolated static let defaultPort: UInt16 = 47600

    @Published private(set) var running = false
    @Published private(set) var localURL: String?
    @Published private(set) var statusText = "Off"

    var hostLocally: Bool {
        get { UserDefaults.standard.bool(forKey: Self.hostLocallyKey) }
        set { UserDefaults.standard.set(newValue, forKey: Self.hostLocallyKey) }
    }

    private var hub: EmbeddedHub?

    static func dataDirectory() throws -> String {
        let appSupport = try FileManager.default.url(
            for: .applicationSupportDirectory,
            in: .userDomainMask,
            appropriateFor: nil,
            create: true
        )
        let dir = appSupport.appendingPathComponent("Grouper/hub", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir.path
    }

    func start(installId: String?) async throws -> String {
        if let hub, hub.isRunning(), let localURL {
            return localURL
        }
        let dir = try Self.dataDirectory()
        statusText = "Starting"
        let started = try await Task.detached(priority: .userInitiated) {
            do {
                return try EmbeddedHub.start(dataDir: dir, port: Self.defaultPort, installId: installId)
            } catch {
                // Fall back to an ephemeral loopback port if 47600 is temporarily busy or held by another process.
                return try EmbeddedHub.start(dataDir: dir, port: 0, installId: installId)
            }
        }.value
        let url = started.url()
        hub = started
        localURL = url
        running = true
        hostLocally = true
        statusText = "Running"
        return url
    }

    func bumpEpoch(minEpoch: UInt64) async throws -> UInt64 {
        guard let hub else {
            throw NSError(domain: "GrouperMacHub", code: 1, userInfo: [NSLocalizedDescriptionKey: "Local hub is not running."])
        }
        return try await Task.detached(priority: .userInitiated) {
            try hub.bumpHubEpoch(minEpoch: minEpoch)
        }.value
    }

    func claim(idToken: String, deviceName: String?, installId: String?) async throws -> ClaimedLocalHub {
        guard let hub else {
            throw NSError(domain: "GrouperMacHub", code: 1, userInfo: [NSLocalizedDescriptionKey: "Local hub is not running."])
        }
        return try await Task.detached(priority: .userInitiated) {
            try hub.claimLocalClient(idToken: idToken, client: "macos", deviceName: deviceName, installId: installId)
        }.value
    }

    func stop() {
        let current = hub
        hub = nil
        running = false
        localURL = nil
        hostLocally = false
        statusText = "Off"
        if let current {
            Task.detached(priority: .utility) {
                current.stop()
            }
        }
    }

    /// Stops any running embedded hub and waits for SQLite to flush (without changing `hostLocally`).
    func stopForQuit() async {
        let current = hub
        hub = nil
        running = false
        localURL = nil
        statusText = "Off"
        if let current {
            await Task.detached(priority: .userInitiated) {
                current.stop()
            }.value
        }
    }

    /// Stops any running embedded hub and archives the local hub data directory so a fresh
    /// hub can be started and force-claimed on the relay without conflicting with stale state.
    func forceResetLocalData() async throws {
        let current = hub
        hub = nil
        running = false
        localURL = nil
        hostLocally = false
        statusText = "Resetting"
        if let current {
            await Task.detached(priority: .userInitiated) {
                current.stop()
            }.value
        }
        let fm = FileManager.default
        let appSupport = try fm.url(
            for: .applicationSupportDirectory,
            in: .userDomainMask,
            appropriateFor: nil,
            create: true
        )
        let dir = appSupport.appendingPathComponent("Grouper/hub", isDirectory: true)
        if fm.fileExists(atPath: dir.path) {
            let stamp = Int(Date().timeIntervalSince1970)
            let backup = appSupport.appendingPathComponent("Grouper/hub.pre-force-move-\(stamp)", isDirectory: true)
            try fm.moveItem(at: dir, to: backup)
        }
        statusText = "Off"
    }
}
