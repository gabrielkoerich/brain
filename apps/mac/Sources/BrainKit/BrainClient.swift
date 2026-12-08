import CryptoKit
import Foundation

/// The one call the client makes, so a test answers without a server
public protocol Transport: Sendable {
    func send(_ request: URLRequest) async throws -> (Data, HTTPURLResponse)
}

/**
 * Sends a request and returns a redirect as it is. Following one would turn the POST into a GET
 * without its body, and the page it lands on would answer 200 for an entry that never reached brain
 **/
public struct URLSessionTransport: Transport {
    // One session for the life of the app. A session lives until it is invalidated, so one per client would leak
    private static let session = URLSession(configuration: .ephemeral, delegate: NoRedirects(), delegateQueue: nil)

    public init() {}

    public func send(_ request: URLRequest) async throws -> (Data, HTTPURLResponse) {
        let (data, response) = try await Self.session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw URLError(.badServerResponse)
        }
        return (data, http)
    }
}

private final class NoRedirects: NSObject, URLSessionTaskDelegate {
    func urlSession(
        _ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest, completionHandler: @escaping (URLRequest?) -> Void
    ) {
        completionHandler(nil)
    }
}

/// What the server did with a write
public enum Delivery: Equatable, Sendable {
    case stored
    /// The server is away, failed or does not take this login now, so the same request is worth another try
    case retry(String)
    /// brain judged the request itself and refused it, and a retry would be refused again
    case refused(String)
}

/// Who the server says this login is
public enum Identity: Equatable, Sendable {
    case client(String)
    /// brain answered and does not take the login
    case refused(Int)
    case away
}

public struct BrainClient: Sendable {
    /// Every answer of brain carries this header. An answer without it came from a proxy or a login page
    static let brainHeader = "x-brain"
    /// What a request with no token carries, which tells the server a program sent it and not a page
    static let clientHeader = "x-brain-client"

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
        } else {
            request.setValue("brain-app", forHTTPHeaderField: Self.clientHeader)
        }
        if let json {
            request.setValue("application/json", forHTTPHeaderField: "content-type")
            request.httpBody = try? JSONSerialization.data(withJSONObject: json, options: [.sortedKeys])
        }
        return request
    }

    public func whoami() async -> Identity {
        guard let (data, response) = try? await transport.send(request("api/whoami")),
              response.value(forHTTPHeaderField: Self.brainHeader) != nil else {
            return .away
        }
        // Only these two are about the login. A 500 of brain is a server in trouble
        guard response.statusCode == 200 else {
            return [401, 403].contains(response.statusCode) ? .refused(response.statusCode) : .away
        }
        let body = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        return .client(body?["client"] as? String ?? "unknown")
    }

    /// Appends `text` to today's daily note. The key makes a retry of the same entry land once
    public func capture(text: String, key: String) async -> Delivery {
        let body: [String: Any] = ["text": text, "target": "daily", "idempotency_key": key]
        do {
            let (data, response) = try await transport.send(request("api/v1/capture", method: "POST", json: body))
            return Self.judge(
                status: response.statusCode,
                fromBrain: response.value(forHTTPHeaderField: Self.brainHeader) != nil,
                body: String(data: data, encoding: .utf8) ?? ""
            )
        } catch {
            return .retry(error.localizedDescription)
        }
    }

    /// The agent name the server must list under `[[session_agents]]` to take screen activity
    public static let screenAgent = "screen"

    /**
     * Pushes one hour of screen activity as a session of the `screen` agent. The server writes the
     * session's frontmatter itself, so only the text is sent. Sending the same hour again replaces it
     **/
    public func pushActivity(id: String, text: String, started: Date) async -> Delivery {
        let stamp = ISO8601DateFormatter().string(from: started)
        let hash = SHA256.hash(data: Data(text.utf8)).map { String(format: "%02x", $0) }.joined()
        let body: [String: Any] = [
            "agent": Self.screenAgent, "id": id, "hash": hash, "mtime": Int(started.timeIntervalSince1970),
            "text": text, "started": stamp,
        ]
        do {
            let (data, response) = try await transport.send(request("api/sessions", method: "POST", json: body))
            let verdict = Self.judge(
                status: response.statusCode,
                fromBrain: response.value(forHTTPHeaderField: Self.brainHeader) != nil,
                body: String(data: data, encoding: .utf8) ?? ""
            )
            // A brain that does not list the agent answers 400, and a login with no admin grant 403. Both
            // refuse every stretch alike until the setup is fixed, so the stretch waits. Any other
            // refusal is about this one stretch, and the queue then deletes it
            if case .refused(let why) = verdict, [400, 403].contains(response.statusCode) {
                return .retry("brain does not take screen activity: \(why). It needs [[session_agents]] name = \"\(Self.screenAgent)\" in brain.toml and a login with an admin grant")
            }
            return verdict
        } catch {
            return .retry(error.localizedDescription)
        }
    }

    /**
     * The rule of brain's own spool. Only brain can store or refuse an entry, so an answer without its
     * header is an outage, whatever its status. A 401 or a 429 is about the login or the rate and not
     * about this entry, so the queue stops and keeps everything
     **/
    static func judge(status: Int, fromBrain: Bool, body: String) -> Delivery {
        guard fromBrain else {
            return .retry("the answer (\(status)) did not come from brain")
        }
        switch status {
        case 200..<300:
            return .stored
        case 401:
            return .retry("the server does not take this login (401). Run `brain setup`")
        case 300..<400, 408, 429, 500...:
            return .retry("the server answered \(status)")
        default:
            return .refused("the server answered \(status) \(body)".trimmingCharacters(in: .whitespaces))
        }
    }
}
