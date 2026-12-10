import AppKit
import CryptoKit
import Foundation
import SwiftUI

/// Native 1-click GitHub Releases self-updater for Grouper on macOS.
///
/// Downloads `Grouper-macOS-arm64.zip` from `BlacklionXYZ2/Grouper`'s latest release
/// via `URLSession` (so macOS does not attach browser quarantine flags), verifies SHA-256
/// and `codesign`, swaps the running `.app` bundle in place, and relaunches automatically.
@MainActor
final class AppUpdater: ObservableObject {
    nonisolated static let repository = "BlacklionXYZ2/Grouper"
    nonisolated static let assetName = "Grouper-macOS-arm64.zip"
    private static let checkInterval: Duration = .seconds(6 * 60 * 60)

    struct ReleaseInfo: Equatable, Sendable {
        let version: String
        let tagName: String
        let downloadURL: URL
        let htmlURL: URL
        let notes: String
        let sha256: String?
    }

    enum UpdateState: Equatable {
        case idle
        case checking
        case upToDate
        case available(ReleaseInfo)
        case downloading(String)
        case installing
        case failed(String)
    }

    @Published private(set) var state: UpdateState = .idle
    @Published private(set) var lastChecked: Date?

    /// Hook invoked right before terminating so the embedded hub & node can stop and flush SQLite.
    var onBeforeTerminate: (@MainActor () async -> Void)?

    private var backgroundTask: Task<Void, Never>?

    var currentVersion: String {
        (Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .nonEmpty ?? "0.0.0"
    }

    var availableRelease: ReleaseInfo? {
        if case .available(let info) = state { return info }
        return nil
    }

    var isBusy: Bool {
        switch state {
        case .checking, .downloading, .installing: return true
        default: return false
        }
    }

    func startBackgroundChecks() {
        guard backgroundTask == nil else { return }
        backgroundTask = Task { [weak self] in
            try? await Task.sleep(for: .seconds(4))
            while !Task.isCancelled {
                await self?.checkForUpdates(silent: true)
                try? await Task.sleep(for: Self.checkInterval)
            }
        }
    }

    func checkForUpdates(silent: Bool = false) async {
        guard !isBusy else { return }
        if !silent { state = .checking }
        do {
            let release = try await Self.fetchLatestRelease(currentVersion: currentVersion)
            lastChecked = Date()
            if Self.isNewer(remote: release.version, local: currentVersion) {
                state = .available(release)
            } else if !silent {
                state = .upToDate
            }
        } catch {
            if !silent {
                state = .failed(error.localizedDescription)
            }
        }
    }

    func installAvailableUpdate() async {
        guard let release = availableRelease else { return }
        await install(release)
    }

    func install(_ release: ReleaseInfo) async {
        guard !isBusy else { return }
        let destAppURL = Self.installDestinationURL()
        state = .downloading("Downloading Grouper \(release.tagName)…")

        do {
            let stageDir = FileManager.default.temporaryDirectory
                .appendingPathComponent("grouper-update-\(UUID().uuidString)", isDirectory: true)
            try FileManager.default.createDirectory(at: stageDir, withIntermediateDirectories: true)
            let zipURL = stageDir.appendingPathComponent(Self.assetName)

            var request = URLRequest(url: release.downloadURL)
            request.setValue("Grouper-macOS/\(currentVersion)", forHTTPHeaderField: "User-Agent")
            let (tempFile, response) = try await URLSession.shared.download(for: request)
            if let http = response as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
                throw UpdaterError.message("GitHub returned HTTP \(http.statusCode) while downloading \(release.tagName).")
            }
            try FileManager.default.moveItem(at: tempFile, to: zipURL)

            state = .installing
            let expectedSha = release.sha256
            let extractedAppURL = try await Task.detached(priority: .userInitiated) {
                if let expectedSha, !expectedSha.isEmpty {
                    let actualSha = try Self.sha256Hex(of: zipURL)
                    guard actualSha.caseInsensitiveCompare(expectedSha) == .orderedSame else {
                        throw UpdaterError.message("Download integrity check failed (SHA-256 mismatch).")
                    }
                }
                let extractDir = stageDir.appendingPathComponent("extracted", isDirectory: true)
                try FileManager.default.createDirectory(at: extractDir, withIntermediateDirectories: true)
                try Self.runProcess("/usr/bin/ditto", arguments: ["-x", "-k", zipURL.path, extractDir.path])

                guard let appBundle = Self.findAppBundle(in: extractDir) else {
                    throw UpdaterError.message("The update archive did not contain Grouper.app.")
                }
                _ = try? Self.runProcess("/usr/bin/xattr", arguments: ["-dr", "com.apple.quarantine", appBundle.path])
                try Self.runProcess("/usr/bin/codesign", arguments: ["--verify", "--deep", "--strict", appBundle.path])
                return appBundle
            }.value

            // Stop embedded hub and node cleanly so SQLite WAL flushes before swap.
            if let onBeforeTerminate {
                await onBeforeTerminate()
            }

            try Self.launchSwapHelper(
                pid: ProcessInfo.processInfo.processIdentifier,
                newAppPath: extractedAppURL.path,
                destAppPath: destAppURL.path,
                stageDirPath: stageDir.path
            )
            NSApplication.shared.terminate(nil)
        } catch {
            state = .failed(error.localizedDescription)
        }
    }

    // MARK: - Helpers

    private nonisolated static func installDestinationURL() -> URL {
        let current = Bundle.main.bundleURL.standardizedFileURL
        // If running directly out of a read-only mounted DMG/volume, install into /Applications instead.
        if current.path.hasPrefix("/Volumes/") || !FileManager.default.isWritableFile(atPath: current.deletingLastPathComponent().path) {
            return URL(fileURLWithPath: "/Applications/Grouper.app")
        }
        return current
    }

    private nonisolated static func fetchLatestRelease(currentVersion: String) async throws -> ReleaseInfo {
        guard let url = URL(string: "https://api.github.com/repos/\(repository)/releases/latest") else {
            throw UpdaterError.message("Invalid GitHub Releases URL.")
        }
        var request = URLRequest(url: url)
        request.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
        request.setValue("Grouper-macOS/\(currentVersion)", forHTTPHeaderField: "User-Agent")
        request.timeoutInterval = 15

        let (data, response) = try await URLSession.shared.data(for: request)
        if let http = response as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
            throw UpdaterError.message("Couldn't check GitHub Releases (HTTP \(http.statusCode)).")
        }
        let decoded = try JSONDecoder().decode(GitHubReleaseDTO.self, from: data)
        guard let asset = decoded.assets.first(where: { $0.name == assetName }),
              let downloadURL = URL(string: asset.browserDownloadUrl) else {
            throw UpdaterError.message("Release \(decoded.tagName) does not include \(assetName) yet.")
        }
        let sha256: String? = asset.digest?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .strippingPrefix("sha256:")
            .nonEmpty
        let htmlURL = URL(string: decoded.htmlUrl) ?? URL(string: "https://github.com/\(repository)/releases")!
        return ReleaseInfo(
            version: normalizeVersion(decoded.tagName),
            tagName: decoded.tagName,
            downloadURL: downloadURL,
            htmlURL: htmlURL,
            notes: decoded.body ?? "",
            sha256: sha256
        )
    }

    nonisolated static func normalizeVersion(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.hasPrefix("v") || trimmed.hasPrefix("V") {
            return String(trimmed.dropFirst())
        }
        return trimmed
    }

    nonisolated static func isNewer(remote: String, local: String) -> Bool {
        let r = parseSemver(remote)
        let l = parseSemver(local)
        guard let r, let l else { return false }
        if r.major != l.major { return r.major > l.major }
        if r.minor != l.minor { return r.minor > l.minor }
        return r.patch > l.patch
    }

    private nonisolated static func parseSemver(_ raw: String) -> (major: Int, minor: Int, patch: Int)? {
        let clean = normalizeVersion(raw).split(separator: "-", maxSplits: 1).first.map(String.init) ?? ""
        let parts = clean.split(separator: ".").compactMap { Int($0) }
        guard !parts.isEmpty else { return nil }
        return (
            major: parts[0],
            minor: parts.count > 1 ? parts[1] : 0,
            patch: parts.count > 2 ? parts[2] : 0
        )
    }

    private nonisolated static func sha256Hex(of fileURL: URL) throws -> String {
        let handle = try FileHandle(forReadingFrom: fileURL)
        defer { try? handle.close() }
        var hasher = SHA256()
        while autoreleasepool(invoking: {
            let chunk = handle.readData(ofLength: 64 * 1024)
            guard !chunk.isEmpty else { return false }
            hasher.update(data: chunk)
            return true
        }) {}
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }

    private nonisolated static func findAppBundle(in directory: URL) -> URL? {
        guard let enumerator = FileManager.default.enumerator(
            at: directory,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsHiddenFiles]
        ) else { return nil }
        for case let item as URL in enumerator {
            if item.pathExtension == "app" {
                return item
            }
        }
        return nil
    }

    @discardableResult
    private nonisolated static func runProcess(_ executable: String, arguments: [String]) throws -> String {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: executable)
        proc.arguments = arguments
        let outPipe = Pipe()
        let errPipe = Pipe()
        proc.standardOutput = outPipe
        proc.standardError = errPipe
        try proc.run()
        proc.waitUntilExit()
        let out = String(data: outPipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
        let err = String(data: errPipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
        guard proc.terminationStatus == 0 else {
            let detail = err.trimmingCharacters(in: .whitespacesAndNewlines).nonEmpty
                ?? out.trimmingCharacters(in: .whitespacesAndNewlines).nonEmpty
                ?? "exit status \(proc.terminationStatus)"
            throw UpdaterError.message("\(URL(fileURLWithPath: executable).lastPathComponent) failed: \(detail)")
        }
        return out
    }

    private nonisolated static func launchSwapHelper(
        pid: Int32,
        newAppPath: String,
        destAppPath: String,
        stageDirPath: String
    ) throws {
        let script = """
        #!/bin/sh
        PID="$1"
        NEW_APP="$2"
        DEST_APP="$3"
        STAGE_DIR="$4"
        i=0
        while kill -0 "$PID" 2>/dev/null && [ "$i" -lt 100 ]; do
          sleep 0.2
          i=$((i + 1))
        done
        BACKUP="${DEST_APP}.old"
        rm -rf "$BACKUP"
        if [ -d "$DEST_APP" ]; then
          mv "$DEST_APP" "$BACKUP" || exit 1
        fi
        if mv "$NEW_APP" "$DEST_APP"; then
          rm -rf "$BACKUP"
        else
          if [ -d "$BACKUP" ] && [ ! -d "$DEST_APP" ]; then
            mv "$BACKUP" "$DEST_APP"
          fi
          exit 1
        fi
        /usr/bin/xattr -dr com.apple.quarantine "$DEST_APP" 2>/dev/null || true
        /usr/bin/open -n "$DEST_APP"
        rm -rf "$STAGE_DIR"
        """
        let scriptURL = URL(fileURLWithPath: stageDirPath).appendingPathComponent("apply-update.sh")
        try script.write(to: scriptURL, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: scriptURL.path)

        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/sh")
        proc.arguments = [scriptURL.path, String(pid), newAppPath, destAppPath, stageDirPath]
        proc.standardInput = FileHandle.nullDevice
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = FileHandle.nullDevice
        try proc.run()
    }

    private enum UpdaterError: LocalizedError {
        case message(String)
        var errorDescription: String? {
            switch self {
            case .message(let text): return text
            }
        }
    }

    private struct GitHubReleaseDTO: Decodable {
        let tagName: String
        let htmlUrl: String
        let body: String?
        let assets: [AssetDTO]

        enum CodingKeys: String, CodingKey {
            case tagName = "tag_name"
            case htmlUrl = "html_url"
            case body
            case assets
        }

        struct AssetDTO: Decodable {
            let name: String
            let browserDownloadUrl: String
            let digest: String?

            enum CodingKeys: String, CodingKey {
                case name
                case browserDownloadUrl = "browser_download_url"
                case digest
            }
        }
    }
}

private extension String {
    var nonEmpty: String? {
        isEmpty ? nil : self
    }

    func strippingPrefix(_ prefix: String) -> String {
        hasPrefix(prefix) ? String(dropFirst(prefix.count)) : self
    }
}
