import Foundation

public enum CorePaths {
    /// `FURROWLY_SOCKET` if set and not empty, else `~/Library/Application Support/dev.furrowly.furrowly/core.sock`.
    public static func socketPath(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        home: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> String {
        if let over = environment["FURROWLY_SOCKET"], !over.isEmpty { return over }
        return home.appendingPathComponent("Library/Application Support/dev.furrowly.furrowly/core.sock").path
    }
}
