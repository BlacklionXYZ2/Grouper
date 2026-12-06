import Foundation
import GrouperAPI
import Security

enum GrouperSecret: String, Sendable {
    case admin = "grouper.admin"
    case device = "grouper.device"
    /// The hub's id for this Mac's device (not secret, kept beside its token).
    case deviceId = "grouper.device.id"
    /// This app install's random id (`InstallID`), not secret. Kept across sign-outs; only
    /// removing the app should lose it (and the Keychain may outlive even that).
    case installId = "grouper.install.id"
    /// The relay sign-in token for the hub address in `AppModel.relayHubKey` (docs/relay-design.md).
    case relay = "grouper.relay"
}

/// This app install's `install_id` (docs/accounts-design.md, "Contract"): made on first use,
/// kept in the Keychain across sign-outs, sent with Google sign-in and the Mac's node
/// registration so the hub reuses this install's devices instead of adding new ones.
@MainActor
enum AppInstall {
    private static var cached: String?

    /// The id, created and saved on first use. Nil only when the Keychain can't save it; the
    /// app then signs in without one (the hub makes a new device, as before install ids).
    static var id: String? {
        if let cached { return cached }
        if let saved = KeychainStore.read(.installId), InstallID.isValid(saved) {
            cached = saved
            return saved
        }
        let made = InstallID.generate()
        do {
            try KeychainStore.save(made, as: .installId)
        } catch {
            return nil
        }
        cached = made
        return made
    }
}

/// Stores all Grouper app credentials in a single Keychain item (`grouper.credentials` / `bundle`)
/// and caches them in memory so macOS only ever prompts once per app signature instead of once per key.
enum KeychainStore {
    private static let bundleService = "grouper.credentials"
    private static let bundleAccount = "bundle"
    private static let legacyAccount = "token"

    private static let lock = NSLock()
    private nonisolated(unsafe) static var cache: [String: String]?

    static func read(_ secret: GrouperSecret) -> String? {
        lock.lock()
        defer { lock.unlock() }
        let dict = loadBundleLocked()
        return dict[secret.rawValue]
    }

    static func save(_ value: String, as secret: GrouperSecret) throws {
        lock.lock()
        defer { lock.unlock() }
        var dict = loadBundleLocked()
        if dict[secret.rawValue] == value { return }
        dict[secret.rawValue] = value
        try writeBundleLocked(dict)
        cache = dict
    }

    static func delete(_ secret: GrouperSecret) {
        lock.lock()
        defer { lock.unlock() }
        var dict = loadBundleLocked()
        if dict.removeValue(forKey: secret.rawValue) == nil { return }
        if dict.isEmpty {
            _ = SecItemDelete([
                kSecClass as String: kSecClassGenericPassword,
                kSecAttrService as String: bundleService,
                kSecAttrAccount as String: bundleAccount,
            ] as CFDictionary)
            cache = [:]
        } else {
            try? writeBundleLocked(dict)
            cache = dict
        }
    }

    private static func loadBundleLocked() -> [String: String] {
        if let cache { return cache }
        if let data = readRaw(service: bundleService, account: bundleAccount),
           let decoded = try? JSONDecoder().decode([String: String].self, from: data) {
            cache = decoded
            return decoded
        }

        // On iOS, migrate legacy per-key items silently if the bundle doesn't exist yet.
        // On macOS, skip reading legacy items so upgrading never triggers 5 separate ACL prompts.
        var migrated: [String: String] = [:]
        #if os(iOS)
        let legacyKeys: [GrouperSecret] = [.admin, .device, .deviceId, .installId, .relay]
        for key in legacyKeys {
            if let data = readRaw(service: key.rawValue, account: legacyAccount),
               let str = String(data: data, encoding: .utf8), !str.isEmpty {
                migrated[key.rawValue] = str
            }
        }
        if !migrated.isEmpty {
            try? writeBundleLocked(migrated)
        }
        #endif
        cache = migrated
        return migrated
    }

    private static func readRaw(service: String, account: String) -> Data? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var result: CFTypeRef?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let data = result as? Data else { return nil }
        return data
    }

    private static func writeBundleLocked(_ dict: [String: String]) throws {
        let data = try JSONEncoder().encode(dict)
        let base: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: bundleService,
            kSecAttrAccount as String: bundleAccount,
        ]
        let status = SecItemUpdate(base as CFDictionary, [kSecValueData as String: data] as CFDictionary)
        if status == errSecItemNotFound {
            var create = base
            create[kSecValueData as String] = data
            create[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
            let created = SecItemAdd(create as CFDictionary, nil)
            guard created == errSecSuccess else { throw KeychainError.status(created) }
        } else if status != errSecSuccess {
            throw KeychainError.status(status)
        }
    }
}

enum KeychainError: Error, LocalizedError, Sendable {
    case status(OSStatus)

    var errorDescription: String? {
        switch self {
        case .status(let code):
            #if os(macOS)
            if let message = SecCopyErrorMessageString(code, nil) as String? {
                return "Keychain error: \(message) (\(code))"
            }
            #endif
            return "Keychain error (OSStatus \(code))."
        }
    }
}
