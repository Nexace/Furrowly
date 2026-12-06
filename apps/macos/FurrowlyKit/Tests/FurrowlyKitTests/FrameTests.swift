import XCTest
@testable import FurrowlyKit

final class FrameTests: XCTestCase {
    func testFrameRoundTripAndPartialBuffer() throws {
        let payload = Data(#"{"id":1}"#.utf8)
        let wire = Frame.encode(payload)
        XCTAssertEqual(Array(wire.prefix(4)), [0, 0, 0, UInt8(payload.count)], "big-endian length")
        var buffer = Data()
        let cuts = [3, 6, wire.count]
        var fed = 0
        for cut in cuts {
            buffer.append(wire[fed..<cut])
            fed = cut
            let got = try Frame.decode(&buffer, max: 1024)
            if cut < wire.count {
                XCTAssertNil(got)
            } else {
                XCTAssertEqual(got, payload)
                XCTAssertTrue(buffer.isEmpty)
            }
        }
    }

    func testEmptyPayload() throws {
        var buffer = Frame.encode(Data())
        XCTAssertEqual(buffer, Data([0, 0, 0, 0]))
        XCTAssertEqual(try Frame.decode(&buffer, max: 8), Data())
        XCTAssertTrue(buffer.isEmpty)
    }

    func testExactlyMaxAndMaxPlusOne() throws {
        var buffer = Frame.encode(Data(repeating: 0x61, count: 16))
        XCTAssertEqual(try Frame.decode(&buffer, max: 16)?.count, 16)
        var over = Frame.encode(Data(repeating: 0x61, count: 17))
        XCTAssertThrowsError(try Frame.decode(&over, max: 16)) {
            XCTAssertEqual($0 as? FrameError, .tooLarge(17))
        }
    }

    func testFrameRejectsOversize() {
        // 9 MiB header alone is enough: no payload has to arrive.
        var buffer = Data([0x00, 0x90, 0x00, 0x00])
        XCTAssertThrowsError(try Frame.decode(&buffer, max: Frame.maxResponse)) {
            XCTAssertEqual($0 as? FrameError, .tooLarge(9 * 1024 * 1024))
        }
    }

    func testSplitHeaderAndTrailingBytesStay() throws {
        var buffer = Data([0, 0])
        XCTAssertNil(try Frame.decode(&buffer, max: 8))
        buffer.append(contentsOf: [0, 2, 0x68, 0x69, 0, 0, 0])
        XCTAssertEqual(try Frame.decode(&buffer, max: 8), Data("hi".utf8))
        XCTAssertEqual(buffer, Data([0, 0, 0]), "next frame's partial header is kept")
    }

    func testTwoFramesInOneBuffer() throws {
        var buffer = Frame.encode(Data("a".utf8)) + Frame.encode(Data("bc".utf8))
        XCTAssertEqual(try Frame.decode(&buffer, max: 8), Data("a".utf8))
        XCTAssertEqual(try Frame.decode(&buffer, max: 8), Data("bc".utf8))
        XCTAssertNil(try Frame.decode(&buffer, max: 8))
    }
}

final class CoreErrorTests: XCTestCase {
    func testUserMessages() {
        XCTAssertEqual(CoreError.unavailable.userMessage, "Furrowly core isn't running.")
        XCTAssertEqual(CoreError.incompatible(supported: [2]).userMessage,
                       "This app needs Furrowly core API v1; the running core supports v2.")
        XCTAssertEqual(CoreError.incompatible(supported: [2, 3]).userMessage,
                       "This app needs Furrowly core API v1; the running core supports v2, 3.")
    }

    func testRpcMessageIsBoundedAndCleaned() {
        let long = "a\u{1B}[31m" + String(repeating: "x", count: 600)
        let text = CoreError.rpc(code: -32003, message: long).userMessage
        XCTAssertFalse(text.unicodeScalars.contains { $0.value < 0x20 })
        XCTAssertTrue(text.hasPrefix("Furrowly core reported an error (-32003): a [31m"))
        XCTAssertEqual(text.count, "Furrowly core reported an error (-32003): ".count + 512)
    }

    func testRpcMessageReplacesFormatAndSeparatorCharacters() {
        // Bidi override, zero-width space, line separator, paragraph separator.
        let text = CoreError.clean("a\u{202E}b\u{200B}c\u{2028}d\u{2029}e")
        XCTAssertEqual(text, "a b c d e")
    }

    func testRpcMessageIsCappedByScalarsNotCharacters() {
        // One Character made of 600 scalars (a base letter and combining marks).
        let cluster = "e" + String(repeating: "\u{0301}", count: 599)
        XCTAssertEqual(cluster.count, 1)
        XCTAssertEqual(CoreError.clean(cluster).unicodeScalars.count, 512)
    }

    func testSocketPathOverrideAndDefault() {
        XCTAssertEqual(CorePaths.socketPath(environment: ["FURROWLY_SOCKET": "/tmp/x/s"], home: URL(filePath: "/h")), "/tmp/x/s")
        XCTAssertEqual(CorePaths.socketPath(environment: ["FURROWLY_SOCKET": ""], home: URL(filePath: "/h")),
                       "/h/Library/Application Support/dev.furrowly.furrowly/core.sock")
    }
}
