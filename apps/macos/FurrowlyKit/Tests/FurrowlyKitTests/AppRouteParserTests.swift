import XCTest
@testable import FurrowlyKit

final class AppRouteParserTests: XCTestCase {
    private func link(_ host: String, _ query: [URLQueryItem]) -> URL {
        var components = URLComponents()
        components.scheme = "furrowly"
        components.host = host
        components.queryItems = query
        return components.url!
    }

    private func readLink(_ target: String) -> URL {
        link("read", [URLQueryItem(name: "url", value: target)])
    }

    func testParsesSearch() {
        XCTAssertEqual(
            AppRouteParser.parse(URL(string: "furrowly://search?q=c%2B%2B%20%26%20rust")!),
            .search("c++ & rust")
        )
        XCTAssertEqual(AppRouteParser.parse(URL(string: "FURROWLY://search?q=rust")!), .search("rust"))
        XCTAssertEqual(AppRouteParser.parse(URL(string: "furrowly://search?q=%20rust%20")!), .search("rust"))
        XCTAssertEqual(AppRouteParser.parse(URL(string: "furrowly://search/?q=rust")!), .search("rust"))
    }

    func testParsesRead() {
        XCTAssertEqual(
            AppRouteParser.parse(URL(string: "furrowly://read?url=https%3A%2F%2Fa.com%2Fx")!),
            .read(URL(string: "https://a.com/x")!)
        )
        XCTAssertEqual(
            AppRouteParser.parse(URL(string: "furrowly://read?url=http%3A%2F%2Fa.com%2Fx%3Fy%3D1%26z%3D2")!),
            .read(URL(string: "http://a.com/x?y=1&z=2")!)
        )
    }

    func testRejectsNonHttpReadTargets() {
        for target in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hello",
            "furrowly://delete",
            "https://",
            "//a.com/x",
        ] {
            XCTAssertNil(AppRouteParser.parse(readLink(target)), target)
        }
    }

    func testRejectsReadTargetsWithCredentials() {
        XCTAssertNil(AppRouteParser.parse(readLink("https://user:pass@a.com/x")))
    }

    func testRejectsUnknownHostAndEmptyQuery() {
        XCTAssertNil(AppRouteParser.parse(URL(string: "furrowly://delete")!))
        XCTAssertNil(AppRouteParser.parse(URL(string: "furrowly://")!))
        XCTAssertNil(AppRouteParser.parse(URL(string: "furrowly://search?q=")!))
        XCTAssertNil(AppRouteParser.parse(URL(string: "furrowly://search?q=%20%20")!))
        XCTAssertNil(AppRouteParser.parse(URL(string: "furrowly://search")!))
        XCTAssertNil(AppRouteParser.parse(URL(string: "furrowly://search?x=rust")!))
    }

    func testRejectsUnexpectedSchemePathFragmentAndParameters() {
        XCTAssertNil(AppRouteParser.parse(URL(string: "https://search?q=rust")!))
        XCTAssertNil(AppRouteParser.parse(URL(string: "furrowly:search?q=rust")!))
        XCTAssertNil(AppRouteParser.parse(URL(string: "furrowly://search/extra?q=rust")!))
        XCTAssertNil(AppRouteParser.parse(URL(string: "furrowly://search:8080?q=rust")!))
        XCTAssertNil(AppRouteParser.parse(URL(string: "furrowly://search?q=rust#top")!))
        XCTAssertNil(AppRouteParser.parse(URL(string: "furrowly://search?q=rust&q=go")!))
        XCTAssertNil(AppRouteParser.parse(URL(string: "furrowly://read?url=https%3A%2F%2Fa.com&x=1")!))
        XCTAssertNil(AppRouteParser.parse(URL(string: "furrowly://search?q=rust&")!))
    }
}
