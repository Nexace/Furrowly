import Foundation

/// A destination the app knows how to open. Parsers and intents produce these; the UI consumes them.
public enum AppRoute: Equatable, Sendable {
    case search(String)
    case read(URL)
}

/// Where a route came from. Only `.intent` (the user ran Spotlight or Siri) may act without a further click;
/// `.url` comes from a `furrowly://` link, which any web page can trigger, so it never fetches or submits.
public enum RouteSource: Equatable, Sendable {
    case url
    case intent
}

/// Parses `furrowly://` links.
///
/// Only the hosts documented in the plan are accepted, with exactly one known query parameter, no path,
/// fragment or credentials. Query values are untrusted input: the parser validates them but never fetches,
/// deletes or otherwise acts on them. Callers receive a route or `nil`, and the UI decides what to do.
public enum AppRouteParser {
    public static func parse(_ url: URL) -> AppRoute? {
        guard url.scheme?.lowercased() == "furrowly",
              let components = URLComponents(url: url, resolvingAgainstBaseURL: false),
              components.user == nil,
              components.password == nil,
              components.port == nil,
              components.path.isEmpty || components.path == "/",
              components.fragment == nil,
              let items = components.queryItems,
              let host = components.host?.lowercased()
        else { return nil }

        switch host {
        case "search":
            guard items.count == 1, items[0].name == "q",
                  let query = items[0].value?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !query.isEmpty
            else { return nil }
            return .search(query)
        case "read":
            guard items.count == 1, items[0].name == "url",
                  let value = items[0].value,
                  let target = URL(string: value),
                  let scheme = target.scheme?.lowercased(),
                  scheme == "http" || scheme == "https",
                  target.user == nil,
                  target.password == nil,
                  let targetHost = target.host,
                  !targetHost.isEmpty
            else { return nil }
            return .read(target)
        default:
            return nil
        }
    }
}
