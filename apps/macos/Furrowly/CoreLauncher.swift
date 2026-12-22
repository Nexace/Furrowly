import Foundation
import ServiceManagement

enum LauncherStatus: Equatable {
    case enabled
    case requiresApproval
    case unavailable
}

enum CoreLauncher {
    static let plistName = "dev.furrowly.core.plist"

    static func ensureRegistered() -> LauncherStatus {
        // The measurement run must never register (registration alone starts nothing, but it is still a side effect).
        if ProcessInfo.processInfo.environment["FURROWLY_MEASURE_STARTUP"] == "1" {
            return .enabled
        }
        let service = SMAppService.agent(plistName: plistName)
        switch service.status {
        case .enabled:
            return .enabled
        case .requiresApproval:
            return .requiresApproval
        case .notRegistered, .notFound:
            do {
                try service.register()
            } catch {
                return .unavailable
            }
            return service.status == .requiresApproval ? .requiresApproval : .enabled
        @unknown default:
            return .unavailable
        }
    }

    static func openLoginItemsSettings() {
        SMAppService.openSystemSettingsLoginItems()
    }

    static func start() async {
        let executable = Bundle.main.bundleURL.appendingPathComponent("Contents/MacOS/furrowly")
        let process = Process()
        process.executableURL = executable
        process.arguments = ["serve", "--detach"]
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            process.terminationHandler = { _ in continuation.resume() }
            do {
                try process.run()
            } catch {
                process.terminationHandler = nil
                continuation.resume()
                return
            }
        }
        // The core's own detach path waits until the core answers.
    }
}
