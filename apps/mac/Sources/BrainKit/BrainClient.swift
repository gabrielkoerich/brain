import Foundation

/// The one call the client makes, so a test answers without a server
public protocol Transport: Sendable {
    func send(_ request: URLRequest) async throws -> (Data, HTTPURLResponse)
}

public struct URLSessionTransport: Transport {
    public init() {}

    public func send(_ request: URLRequest) async throws -> (Data, HTTPURLResponse) {
        let (data, response) = try await URLSession.shared.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw URLError(.badServerResponse)
        }
        return (data, http)
    }
}

/// What the server did with a write
public enum Delivery: Equatable, Sendable {
    case stored
    /// The server is away or failed, so the same request is worth another try
    case retry(String)
    /// The server refused the request itself, and a retry would be refused again
    case refused(String)
}

public struct BrainClient: Sendable {
    public let login: Login
    let transport: Transport

    public init(login: Login, transport: Transport = URLSessionTransport()) {
        self.login = login
        self.transport = transport
    }

    func request(_ path: String, method: String = "GET", json: [String: Any]? = nil) -> URLRequest {
        var request = URLRequest(url: login.url.appendingPathComponent(path))
        request.httpMethod = method
        request.timeoutInterval = 15
        if let token = login.token {
            request.setValue("Bearer \(token)", forHTTPHeaderField: "authorization")
        }
        if let json {
            request.setValue("application/json", forHTTPHeaderField: "content-type")
            request.httpBody = try? JSONSerialization.data(withJSONObject: json, options: [.sortedKeys])
        }
        return request
    }

    /// The client name the server knows this token by, or nil when it does not answer or refuses the token
    public func whoami() async -> String? {
        guard let (data, response) = try? await transport.send(request("api/whoami")), response.statusCode == 200 else {
            return nil
        }
        let body = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        return body?["client"] as? String
    }

    /// Appends `text` to today's daily note. The key makes a retry of the same entry land once
    public func capture(text: String, key: String) async -> Delivery {
        let body: [String: Any] = ["text": text, "target": "daily", "idempotency_key": key]
        do {
            let (data, response) = try await transport.send(request("api/v1/capture", method: "POST", json: body))
            switch response.statusCode {
            case 200..<300:
                return .stored
            case 408, 429, 500...:
                return .retry("the server answered \(response.statusCode)")
            default:
                let message = String(data: data, encoding: .utf8) ?? ""
                return .refused("the server answered \(response.statusCode) \(message)".trimmingCharacters(in: .whitespaces))
            }
        } catch {
            return .retry(error.localizedDescription)
        }
    }
}
