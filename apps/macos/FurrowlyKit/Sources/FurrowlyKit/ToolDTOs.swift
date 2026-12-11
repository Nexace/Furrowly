import Foundation

public struct ToolCallParams: Encodable, Sendable {
    public var name: String
    public var args: JSONValue
    public init(name: String, args: JSONValue) {
        self.name = name
        self.args = args
    }
}

public struct ToolContentDTO: Codable, Sendable {
    public var type: String
    public var text: String?
}

public struct ToolResultDTO<T: Codable & Sendable>: Codable, Sendable {
    public var content: [ToolContentDTO]
    public var structured: T
}

func toolMessage(_ error: Error) -> String {
    guard let error = error as? CoreError else { return "Something went wrong." }
    if case .rpc(_, let message) = error { return CoreError.clean(message) }
    return error.userMessage
}

func toolTitle(_ value: String) -> String {
    guard let url = URL(string: value) else { return value }
    let component = url.pathComponents.last { $0 != "/" && !$0.isEmpty }
    guard let component else { return url.host ?? value }
    let text = (component.removingPercentEncoding ?? component)
        .replacingOccurrences(of: "-", with: " ").replacingOccurrences(of: "_", with: " ")
    return text.prefix(1).uppercased() + text.dropFirst()
}
