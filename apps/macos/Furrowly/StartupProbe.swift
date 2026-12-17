import Darwin
import Foundation

enum StartupProbe {
    static var isEnabled: Bool {
        ProcessInfo.processInfo.environment["FURROWLY_MEASURE_STARTUP"] == "1"
    }

    static func millisecondsSinceStart() -> Double? {
        var mib: [Int32] = [CTL_KERN, KERN_PROC, KERN_PROC_PID, getpid()]
        var info = kinfo_proc()
        var size = MemoryLayout<kinfo_proc>.stride
        guard sysctl(&mib, u_int(mib.count), &info, &size, nil, 0) == 0 else { return nil }
        var now = timeval()
        gettimeofday(&now, nil)
        let start = Double(info.kp_proc.p_starttime.tv_sec) + Double(info.kp_proc.p_starttime.tv_usec) / 1_000_000
        let current = Double(now.tv_sec) + Double(now.tv_usec) / 1_000_000
        return (current - start) * 1000
    }

    static func reportOnceAndExit() {
        guard isEnabled else { return }
        let value = millisecondsSinceStart().map { String(Int($0.rounded())) } ?? "unknown"
        FileHandle.standardOutput.write(Data("startup_ms=\(value)\n".utf8))
        exit(0)
    }
}
