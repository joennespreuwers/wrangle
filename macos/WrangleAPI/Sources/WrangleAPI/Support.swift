// Hand-written support for the generated API types (not generated).

import Foundation

/// Any JSON value (used where the API carries free-form data).
public enum JSONValue: Codable, Sendable, Equatable {
    case null
    case bool(Bool)
    case number(Double)
    case string(String)
    case array([JSONValue])
    case object([String: JSONValue])

    public init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        if c.decodeNil() { self = .null }
        else if let b = try? c.decode(Bool.self) { self = .bool(b) }
        else if let n = try? c.decode(Double.self) { self = .number(n) }
        else if let s = try? c.decode(String.self) { self = .string(s) }
        else if let a = try? c.decode([JSONValue].self) { self = .array(a) }
        else { self = .object(try c.decode([String: JSONValue].self)) }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        switch self {
        case .null: try c.encodeNil()
        case .bool(let b): try c.encode(b)
        case .number(let n): try c.encode(n)
        case .string(let s): try c.encode(s)
        case .array(let a): try c.encode(a)
        case .object(let o): try c.encode(o)
        }
    }
}

/// Where the daemon listens; the same rule as `wrangle_api::endpoint`.
public enum DaemonEndpoint {
    /// `$WRANGLE_HOME`, else `~/Library/Application Support/Wrangle`.
    public static func dataDirectory(environment: [String: String] = ProcessInfo.processInfo.environment) -> URL {
        if let home = environment["WRANGLE_HOME"], !home.isEmpty {
            return URL(fileURLWithPath: home, isDirectory: true)
        }
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        return base.appendingPathComponent("Wrangle", isDirectory: true)
    }

    /// The Unix socket of the daemon that owns `dataDirectory`.
    public static func socketPath(dataDirectory: URL) -> String {
        dataDirectory.appendingPathComponent("run/wrangled.sock").path
    }
}

/// One JSON-RPC 2.0 request line.
public struct RPCRequest<Params: Encodable & Sendable>: Encodable, Sendable {
    public let jsonrpc = "2.0"
    public var id: UInt64
    public var method: String
    public var params: Params

    public init<R>(id: UInt64, method: APIMethod<Params, R>, params: Params) {
        self.id = id
        self.method = method.name
        self.params = params
    }
}

/// One line from the daemon: a reply (`id`) or a notification (`method`).
public struct RPCMessage: Decodable, Sendable {
    public var id: UInt64?
    public var method: String?
    public var result: JSONValue?
    public var error: RpcError?
    /// For `event` notifications.
    public var params: EventEnvelope?

    enum CodingKeys: String, CodingKey { case id, method, result, error, params }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decodeIfPresent(UInt64.self, forKey: .id)
        method = try c.decodeIfPresent(String.self, forKey: .method)
        result = try c.decodeIfPresent(JSONValue.self, forKey: .result)
        error = try c.decodeIfPresent(RpcError.self, forKey: .error)
        params = method == "event" ? try c.decodeIfPresent(EventEnvelope.self, forKey: .params) : nil
    }
}
