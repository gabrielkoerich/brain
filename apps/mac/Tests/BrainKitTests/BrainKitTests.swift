import AppKit
import XCTest

@testable import BrainKit
@testable import BrainUI

/// One answer of the fake server. `brain` says whether it carries the header every answer of brain has
struct Answer {
    var status: Int
    var body = ""
    var brain = true
    var error: Error?

    static func fails(_ error: Error) -> Answer { Answer(status: 0, error: error) }
}

/// Answers each request from a list, and keeps what it was asked
final class FakeTransport: Transport, @unchecked Sendable {
    var answers: [Answer]
    private(set) var requests: [URLRequest] = []

    init(_ answers: [Answer]) {
        self.answers = answers
    }

    func send(_ request: URLRequest) async throws -> (Data, HTTPURLResponse) {
        requests.append(request)
        let answer = answers.removeFirst()
        if let error = answer.error {
            throw error
        }
        let headers = answer.brain ? ["x-brain": "1"] : [:]
        let response = HTTPURLResponse(url: request.url!, statusCode: answer.status, httpVersion: nil, headerFields: headers)!
        return (Data(answer.body.utf8), response)
    }
}

func tempFolder() -> URL {
    let folder = FileManager.default.temporaryDirectory.appendingPathComponent("brain-app-\(UUID().uuidString)")
    try! FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    return folder
}

final class LoginTests: XCTestCase {
    func write(_ text: String, mode: Int) -> [String: String] {
        let folder = tempFolder()
        let dir = folder.appendingPathComponent("brain")
        try! FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let file = dir.appendingPathComponent("credentials")
        try! text.write(to: file, atomically: true, encoding: .utf8)
        try! FileManager.default.setAttributes([.posixPermissions: mode], ofItemAtPath: file.path)
        return ["XDG_CONFIG_HOME": folder.path]
    }

    func testReadsTheFileBrainSetupWrites() throws {
        let environment = write("url = \"https://brain.example.com\"\ntoken = \"abc\\\"d\"\n", mode: 0o600)
        let login = try Login.load(environment: environment)
        XCTAssertEqual(login.url.absoluteString, "https://brain.example.com")
        XCTAssertEqual(login.token, "abc\"d")
    }

    func testAUrlAloneIsALoginWithNoToken() throws {
        let login = try Login.load(environment: write("url = \"http://127.0.0.1:8787\"\n", mode: 0o600))
        XCTAssertNil(login.token)
    }

    func testTheEnvironmentWinsOverTheFile() throws {
        var environment = write("url = \"https://file.example.com\"\ntoken = \"file\"\n", mode: 0o600)
        environment["BRAIN_URL"] = "https://env.example.com"
        let login = try Login.load(environment: environment)
        XCTAssertEqual(login.url.absoluteString, "https://env.example.com")
        XCTAssertEqual(login.token, "file")
    }

    func testAFileOthersCanReadIsRefused() {
        let environment = write("url = \"https://brain.example.com\"\n", mode: 0o644)
        XCTAssertThrowsError(try Login.load(environment: environment)) { error in
            XCTAssertEqual(error as? Login.Failure, .readableByOthers(Login.path(environment: environment)))
        }
    }

    func testALinkToAPrivateFileIsReadAsTheCliReadsIt() throws {
        let environment = write("url = \"https://brain.example.com\"\n", mode: 0o600)
        let real = Login.path(environment: environment)
        let linked = tempFolder()
        try FileManager.default.createDirectory(at: linked.appendingPathComponent("brain"), withIntermediateDirectories: true)
        try FileManager.default.createSymbolicLink(atPath: linked.appendingPathComponent("brain/credentials").path, withDestinationPath: real)
        let login = try Login.load(environment: ["XDG_CONFIG_HOME": linked.path])
        XCTAssertEqual(login.url.host, "brain.example.com")
    }

    func testEveryStringFormTheTomlWriterPicksIsRead() {
        let fields = Login.parse("""
        a = "plain"
        b = 'has "double" quotes'
        c = \"\"\"has 'both' "kinds"\"\"\"
        d = "tab\\there and \\u00e9"
        e = '''literal \\n stays'''
        """)
        XCTAssertEqual(fields["a"], "plain")
        XCTAssertEqual(fields["b"], "has \"double\" quotes")
        XCTAssertEqual(fields["c"], "has 'both' \"kinds\"")
        XCTAssertEqual(fields["d"], "tab\there and é")
        XCTAssertEqual(fields["e"], "literal \\n stays")
    }

    func testAUrlThatIsNotAnHttpAddressIsNamed() {
        for bad in ["localhost:8787", "brain.example.com", "ftp://brain.example.com"] {
            XCTAssertThrowsError(try Login.load(environment: ["BRAIN_URL": bad, "BRAIN_TOKEN": "t"])) { error in
                XCTAssertEqual(error as? Login.Failure, .badURL(bad))
            }
        }
    }

    func testNoFileSaysToRunSetup() {
        let environment = ["XDG_CONFIG_HOME": tempFolder().path]
        XCTAssertThrowsError(try Login.load(environment: environment)) { error in
            XCTAssertTrue("\(error)".contains("brain setup"), "\(error)")
        }
    }
}

final class ClientTests: XCTestCase {
    let login = Login(url: URL(string: "https://brain.example.com")!, token: "secret")

    func testCaptureSendsTheTextToTheDailyNoteWithItsKey() async throws {
        let transport = FakeTransport([Answer(status: 200, body: "{}")])
        let client = BrainClient(login: login, transport: transport)
        let delivery = await client.capture(text: "a good day", key: "k1")
        XCTAssertEqual(delivery, .stored)

        let request = transport.requests[0]
        XCTAssertEqual(request.url?.absoluteString, "https://brain.example.com/api/v1/capture")
        XCTAssertEqual(request.httpMethod, "POST")
        XCTAssertEqual(request.value(forHTTPHeaderField: "authorization"), "Bearer secret")
        XCTAssertNil(request.value(forHTTPHeaderField: "x-brain-client"))
        let body = try JSONSerialization.jsonObject(with: request.httpBody!) as! [String: String]
        XCTAssertEqual(body, ["text": "a good day", "target": "daily", "idempotency_key": "k1"])
    }

    /// Each row is what brain's own spool does with that answer
    func testOnlyBrainStoresOrRefusesAnEntry() async {
        let cases: [(Answer, String)] = [
            (.fails(URLError(.cannotConnectToHost)), "retry"),
            (Answer(status: 503), "retry"),
            (Answer(status: 429), "retry"),
            // A revoked token is about the login, so the queue keeps every entry
            (Answer(status: 401), "retry"),
            // A redirect is returned as it is, and would have lost the body
            (Answer(status: 302), "retry"),
            // A login page of a proxy or a captive portal answers 200 and is not brain
            (Answer(status: 200, body: "<html>sign in</html>", brain: false), "retry"),
            (Answer(status: 404, body: "not here", brain: false), "retry"),
            (Answer(status: 403, body: "owner only"), "refused"),
            (Answer(status: 400, body: "bad"), "refused"),
            (Answer(status: 200, body: "{}"), "stored"),
        ]
        for (answer, expected) in cases {
            let client = BrainClient(login: login, transport: FakeTransport([answer]))
            let got: String
            switch await client.capture(text: "x", key: "k") {
            case .stored: got = "stored"
            case .retry: got = "retry"
            case .refused: got = "refused"
            }
            XCTAssertEqual(got, expected, "status \(answer.status), from brain \(answer.brain)")
        }
    }

    func testARefusalCarriesTheServersReasonAndA401SaysToLogInAgain() async {
        let transport = FakeTransport([Answer(status: 403, body: "owner only"), Answer(status: 401)])
        let client = BrainClient(login: login, transport: transport)
        guard case .refused(let why) = await client.capture(text: "x", key: "k") else {
            return XCTFail("a 403 of brain is a refusal")
        }
        XCTAssertTrue(why.contains("403") && why.contains("owner only"), why)
        guard case .retry(let login) = await client.capture(text: "x", key: "k") else {
            return XCTFail("a 401 keeps the entry")
        }
        XCTAssertTrue(login.contains("brain setup"), login)
    }

    func testWhoamiTellsAClientARefusedLoginAndASilentServerApart() async {
        let transport = FakeTransport([
            Answer(status: 200, body: "{\"client\": \"gb-mac\"}"), Answer(status: 401),
            Answer(status: 200, body: "<html>", brain: false), .fails(URLError(.timedOut)),
        ])
        let client = BrainClient(login: login, transport: transport)
        var seen: [Identity] = []
        for _ in 0..<4 {
            seen.append(await client.whoami())
        }
        XCTAssertEqual(seen, [.client("gb-mac"), .refused(401), .away, .away])
        let broken = await BrainClient(login: login, transport: FakeTransport([Answer(status: 500)])).whoami()
        XCTAssertEqual(broken, .away, "a failing server is not a refused login")
        XCTAssertEqual(transport.requests[0].url?.absoluteString, "https://brain.example.com/api/whoami")

        let lines = FakeTransport([Answer(status: 401), .fails(URLError(.timedOut))])
        let sink = BrainSink(client: BrainClient(login: login, transport: lines))
        let refused = await sink.status()
        let away = await sink.status()
        XCTAssertTrue(refused.contains("does not take this login"), refused)
        XCTAssertTrue(away.contains("does not answer"), away)
    }

    func testALoginWithNoTokenSendsTheClientHeaderTheServerAsksFor() async {
        let transport = FakeTransport([Answer(status: 200, body: "{}"), Answer(status: 200, body: "{}")])
        let client = BrainClient(login: Login(url: login.url, token: nil), transport: transport)
        _ = await client.whoami()
        _ = await client.capture(text: "x", key: "k")
        for request in transport.requests {
            XCTAssertNil(request.value(forHTTPHeaderField: "authorization"))
            XCTAssertNotNil(request.value(forHTTPHeaderField: "x-brain-client"))
        }
    }
}

final class OutboxTests: XCTestCase {
    func testEntriesSurviveARestartAndLeaveOldestFirstOnceStored() async throws {
        let folder = tempFolder()
        let first = Entry(key: "a", text: "first", created: Date(timeIntervalSince1970: 100))
        let second = Entry(key: "b", text: "second", created: Date(timeIntervalSince1970: 200))
        try Outbox(folder: folder).add(second)
        try Outbox(folder: folder).add(first)

        // Another instance stands for the app after a restart
        let outbox = Outbox(folder: folder)
        XCTAssertEqual(outbox.pending().map(\.text), ["first", "second"])

        var sent: [String] = []
        let result = await outbox.flush { entry in
            sent.append(entry.text)
            return .stored
        }
        XCTAssertEqual(sent, ["first", "second"])
        XCTAssertEqual(result.stored, 2)
        XCTAssertEqual(outbox.pending(), [])
    }

    func testAServerThatIsAwayKeepsEveryEntryAndAsksOncePerKind() async throws {
        let outbox = Outbox(folder: tempFolder())
        try outbox.add(Entry(key: "a", text: "first", created: Date(timeIntervalSince1970: 100)))
        try outbox.add(Entry(key: "b", text: "second", created: Date(timeIntervalSince1970: 200)))
        try outbox.add(Entry(key: "c", kind: .activity, text: "an hour", created: Date(timeIntervalSince1970: 300)))

        var calls = 0
        let result = await outbox.flush { _ in
            calls += 1
            return .retry("away")
        }
        // One try for the journal entries and one for the hour, never one per entry
        XCTAssertEqual(calls, 2)
        XCTAssertEqual(result.left, 3)
        XCTAssertEqual(outbox.pending().count, 3)
    }

    func testARefusedEntryIsSetAsideAndTheRestStillGoes() async throws {
        let folder = tempFolder()
        let outbox = Outbox(folder: folder)
        try outbox.add(Entry(key: "a", text: "bad", created: Date(timeIntervalSince1970: 100)))
        try outbox.add(Entry(key: "b", text: "good", created: Date(timeIntervalSince1970: 200)))

        let result = await outbox.flush { entry in entry.text == "bad" ? .refused("no") : .stored }
        XCTAssertEqual(result.stored, 1)
        XCTAssertEqual(result.refused, 1)
        XCTAssertEqual(outbox.pending(), [])
        XCTAssertEqual(outbox.refused().map(\.text), ["bad"])
        XCTAssertEqual(outbox.refused().first?.refusal, "no")
        XCTAssertTrue(FileManager.default.fileExists(atPath: folder.appendingPathComponent("refused/a.json").path))
    }
}

/// A sink that takes a while, and counts what it was given
actor SlowSink: Sink {
    private(set) var delivered: [String] = []

    func status() async -> String { "slow" }

    nonisolated func takes(_ kind: Kind) -> Bool { true }

    func deliver(_ entry: Entry) async -> Delivery {
        try? await Task.sleep(nanoseconds: 50_000_000)
        delivered.append(entry.key)
        return .stored
    }
}

final class CourierTests: XCTestCase {
    func testFlushesAskedForAtTheSameTimeSendEachEntryOnce() async throws {
        let outbox = Outbox(folder: tempFolder())
        try outbox.add(Entry(key: "a", text: "first", created: Date(timeIntervalSince1970: 100)))
        try outbox.add(Entry(key: "b", text: "second", created: Date(timeIntervalSince1970: 200)))
        let sink = SlowSink()
        let courier = Courier()

        async let one = courier.run(outbox: outbox, sink: sink)
        async let two = courier.run(outbox: outbox, sink: sink)
        async let three = courier.run(outbox: outbox, sink: sink)
        let lines = await [one, two, three]
        // One call did the work and the others left it to that call
        XCTAssertEqual(lines.compactMap { $0?.status }, ["slow"])
        XCTAssertEqual(lines.compactMap { $0?.again }, [true], "the calls that were turned away ask for one more round")
        let quiet = await courier.run(outbox: outbox, sink: sink)
        XCTAssertEqual(quiet?.again, false)
        let delivered = await sink.delivered
        XCTAssertEqual(delivered.sorted(), ["a", "b"])
        XCTAssertEqual(outbox.pending(), [])
    }
}

final class SinkTests: XCTestCase {
    var calendar: Calendar = {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Sao_Paulo")!
        return calendar
    }()

    func testAFolderSinkAppendsEachEntryAsOneBulletInTheLocalDaysFile() async throws {
        let folder = tempFolder()
        let sink = FolderSink(folder: folder, calendar: calendar)
        // 01:30 UTC on the 9th is 22:30 on the 8th in Sao Paulo
        let late = Date(timeIntervalSince1970: 1_796_693_400)
        let first = await sink.deliver(Entry(key: "a", text: "one\n\ntwo", created: late))
        let second = await sink.deliver(Entry(key: "b", text: "three", created: late.addingTimeInterval(60)))
        XCTAssertEqual(first, .stored)
        XCTAssertEqual(second, .stored)

        let day = calendar.dateComponents([.year, .month, .day], from: late)
        let name = String(format: "%04d-%02d-%02d.md", day.year!, day.month!, day.day!)
        let text = try String(contentsOf: folder.appendingPathComponent(name), encoding: .utf8)
        let stamp = String(name.dropLast(3))
        XCTAssertEqual(text, "# \(stamp)\n\n- 22:30 one\n  \n  two\n\n- 22:31 three\n")
        let status = await sink.status()
        XCTAssertEqual(status, "writes to \(folder.path)")
    }

    func testAnEntrySentAgainAfterACrashIsWrittenOnceAndACrlfFileStaysOne() async throws {
        let folder = tempFolder()
        let sink = FolderSink(folder: folder, calendar: calendar)
        let entry = Entry(key: "a", text: "one\ntwo", created: Date(timeIntervalSince1970: 1_796_693_400))
        let day = calendar.dateComponents([.year, .month, .day], from: entry.created)
        let file = folder.appendingPathComponent(String(format: "%04d-%02d-%02d.md", day.year!, day.month!, day.day!))
        try "# Day\r\n\r\nkept by hand\r\n".write(to: file, atomically: true, encoding: .utf8)

        let first = await sink.deliver(entry)
        let again = await sink.deliver(entry)
        XCTAssertEqual(first, .stored)
        XCTAssertEqual(again, .stored)
        let text = try String(contentsOf: file, encoding: .utf8)
        XCTAssertEqual(text, "# Day\r\n\r\nkept by hand\r\n\r\n- 22:30 one\r\n  two\r\n")
    }

    func testAShortEntryIsStillWrittenAfterALongerOneThatStartsTheSame() async throws {
        let folder = tempFolder()
        let sink = FolderSink(folder: folder, calendar: calendar)
        let at = Date(timeIntervalSince1970: 1_796_693_400)
        _ = await sink.deliver(Entry(key: "a", text: "ok\nmore", created: at))
        _ = await sink.deliver(Entry(key: "b", text: "ok", created: at))
        _ = await sink.deliver(Entry(key: "b", text: "ok", created: at))
        let file = try FileManager.default.contentsOfDirectory(at: folder, includingPropertiesForKeys: nil)[0]
        let text = try String(contentsOf: file, encoding: .utf8)
        XCTAssertTrue(text.hasSuffix("\n- 22:30 ok\n  more\n\n- 22:30 ok\n"), text)
    }

    func testAMissingFolderKeepsTheEntryAndMakesNoFolder() async {
        let missing = tempFolder().appendingPathComponent("not-mounted")
        let sink = FolderSink(folder: missing, calendar: calendar)
        guard case .retry = await sink.deliver(Entry(text: "x")) else {
            return XCTFail("an entry was stored in a folder that is not there")
        }
        XCTAssertFalse(FileManager.default.fileExists(atPath: missing.path))
        let status = await sink.status()
        XCTAssertTrue(status.contains("is not a folder"), status)
    }

    func testSettingsChooseTheFolderWhenOneIsSetAndBrainOtherwise() throws {
        var settings = Settings()
        settings.folder = "~/Notes/Journal"
        XCTAssertTrue(try settings.sink(environment: [:]) is FolderSink)

        settings.folder = "  "
        let environment = ["BRAIN_URL": "http://127.0.0.1:8787", "BRAIN_TOKEN": "t"]
        XCTAssertTrue(try settings.sink(environment: environment) is BrainSink)
        // With no login brain cannot be the sink, and the error says what to run
        XCTAssertThrowsError(try settings.sink(environment: ["XDG_CONFIG_HOME": tempFolder().path]))
    }
}

final class GovernorTests: XCTestCase {
    let idle = Load(loadPerCore: 0.1, memory: .normal, heat: .nominal, onBattery: false, lowPower: false)

    func testAnIdleMacOnPowerRunsTheJob() {
        XCTAssertEqual(mayRun(load: idle, limits: Limits(), paused: false), .run)
    }

    func testEachSignOfABusyMacMakesTheJobWait() {
        var busy: [(Load, String)] = []
        var load = idle
        load.loadPerCore = 0.9
        busy.append((load, "CPU load"))
        load = idle
        load.memory = .warning
        busy.append((load, "memory"))
        load = idle
        load.heat = .serious
        busy.append((load, "hot"))
        load = idle
        load.lowPower = true
        busy.append((load, "low power"))
        load = idle
        load.onBattery = true
        busy.append((load, "battery"))

        for (load, reason) in busy {
            guard case .wait(let why) = mayRun(load: load, limits: Limits(), paused: false) else {
                return XCTFail("a job ran with \(reason)")
            }
            XCTAssertTrue(why.contains(reason), why)
        }
    }

    func testBatteryIsAllowedWhenTheOwnerSaysSoAndAPauseAlwaysWins() {
        var load = idle
        load.onBattery = true
        XCTAssertEqual(mayRun(load: load, limits: Limits(runOnBattery: true), paused: false), .run)
        XCTAssertEqual(mayRun(load: idle, limits: Limits(), paused: true), .wait("paused"))
    }

    func testTheLiveReadingIsInRange() {
        let load = Load.now()
        XCTAssertGreaterThanOrEqual(load.loadPerCore, 0)
        XCTAssertLessThan(load.loadPerCore, 100)
    }
}

final class JournalTests: XCTestCase {
    var calendar: Calendar = {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Sao_Paulo")!
        return calendar
    }()

    func date(_ text: String) -> Date {
        let formatter = DateFormatter()
        formatter.calendar = calendar
        formatter.timeZone = calendar.timeZone
        formatter.dateFormat = "yyyy-MM-dd HH:mm"
        return formatter.date(from: text)!
    }

    func testAScheduleFiresTodayWhenItsTimeIsAheadAndTomorrowWhenItPassed() {
        let evening = Schedule(hour: 21, minute: 30)
        XCTAssertEqual(evening.next(after: date("2026-12-08 10:00"), calendar: calendar), date("2026-12-08 21:30"))
        XCTAssertEqual(evening.next(after: date("2026-12-08 21:30"), calendar: calendar), date("2026-12-09 21:30"))
    }

    func testWeekdaysAreSkipped() {
        // 2026-12-08 is a Tuesday. Friday is weekday 6
        let friday = Schedule(hour: 9, minute: 0, weekdays: [6])
        XCTAssertEqual(friday.next(after: date("2026-12-08 10:00"), calendar: calendar), date("2026-12-11 09:00"))
    }

    func testTheEarliestOfSeveralSchedulesIsNext() {
        let schedules = [Schedule(id: "night", hour: 21, minute: 30), Schedule(id: "noon", hour: 12, minute: 0)]
        let next = nextJournal(schedules, after: date("2026-12-08 10:00"), calendar: calendar)
        XCTAssertEqual(next?.schedule.id, "noon")
        XCTAssertEqual(next?.at, date("2026-12-08 12:00"))
        XCTAssertNil(nextJournal([], after: date("2026-12-08 10:00"), calendar: calendar))
    }

    func testTimesAreParsedAndABadOneIsNamed() throws {
        let schedules = try Schedule.parse(times: "09:00, 21:30", weekdays: [2], template: "t")
        XCTAssertEqual(schedules.map(\.time), ["09:00", "21:30"])
        XCTAssertEqual(schedules[0].weekdays, [2])
        XCTAssertEqual(try Schedule.parse(times: " ", weekdays: [], template: "t"), [])
        XCTAssertThrowsError(try Schedule.parse(times: "09:00, 25:00", weekdays: [], template: "t")) { error in
            XCTAssertEqual(error as? Schedule.BadTime, Schedule.BadTime(text: "25:00"))
        }
    }

    func testTheSameTimeTwiceIsOneSchedule() throws {
        XCTAssertEqual(try Schedule.parse(times: "21:30, 21:30,9:00", weekdays: [], template: "t").map(\.time), ["21:30", "09:00"])
    }

    func testATimeThatPassedWhileTheMacSleptIsCaughtUpOnTheSameDayOnly() {
        let schedules = [Schedule(id: "noon", hour: 12, minute: 0), Schedule(id: "night", hour: 21, minute: 30)]
        // Asleep from 21:00 to 21:45: the 21:30 window is due
        XCTAssertEqual(
            missedJournal(schedules, since: date("2026-12-08 21:00"), now: date("2026-12-08 21:45"), calendar: calendar)?.id, "night"
        )
        // The timer fired on time, which is the same question
        XCTAssertEqual(
            missedJournal(schedules, since: date("2026-12-08 20:00"), now: date("2026-12-08 21:30"), calendar: calendar)?.id, "night"
        )
        // Both passed: one window, for the later time
        XCTAssertEqual(
            missedJournal(schedules, since: date("2026-12-08 08:00"), now: date("2026-12-08 23:00"), calendar: calendar)?.id, "night"
        )
        // Nothing passed
        XCTAssertNil(missedJournal(schedules, since: date("2026-12-08 21:31"), now: date("2026-12-08 22:00"), calendar: calendar))
        // Closed on Friday night, opened on Monday morning: the days missed are not asked about
        XCTAssertNil(missedJournal(schedules, since: date("2026-12-04 20:00"), now: date("2026-12-07 09:00"), calendar: calendar))
        // Opened on Monday afternoon: today's noon is
        XCTAssertEqual(
            missedJournal(schedules, since: date("2026-12-04 20:00"), now: date("2026-12-07 13:00"), calendar: calendar)?.id, "noon"
        )
    }

    func testATemplateFillsItsDateAndTime() {
        let text = fill(template: "{{date}} at {{time}}: ", at: date("2026-12-08 21:30"), calendar: calendar)
        XCTAssertEqual(text, "2026-12-08 at 21:30: ")
    }

    func testAnEntryLeftAsTheTemplateSendsNothing() {
        let at = date("2026-12-08 21:30")
        let template = "Day {{date}}\n\n"
        XCTAssertNil(entryText("Day 2026-12-08\n\n", template: template, at: at, calendar: calendar))
        XCTAssertNil(entryText("  \n", template: template, at: at, calendar: calendar))
        // A blank line more or less is not an entry
        XCTAssertNil(entryText("Day 2026-12-08\n\n\n\n", template: template, at: at, calendar: calendar))
        XCTAssertNil(entryText("Day  2026-12-08", template: template, at: at, calendar: calendar))
        XCTAssertEqual(
            entryText("Day 2026-12-08\n\nshipped the app\n", template: template, at: at, calendar: calendar),
            "Day 2026-12-08\n\nshipped the app"
        )
    }
}

final class SettingsTests: XCTestCase {
    func testSettingsRoundTripAndAnOlderFileKeepsTheDefaults() throws {
        let folder = tempFolder()
        XCTAssertEqual(Settings.load(from: folder), Settings())

        var settings = Settings()
        settings.schedules = [Schedule(id: "09:00", hour: 9, minute: 0, weekdays: [2, 3], template: "Morning")]
        settings.limits.runOnBattery = true
        settings.paused = true
        settings.folder = "~/Notes"
        try settings.save(to: folder)
        XCTAssertEqual(Settings.load(from: folder), settings)

        try "{\"paused\": true}".write(to: folder.appendingPathComponent("settings.json"), atomically: true, encoding: .utf8)
        let older = Settings.load(from: folder)
        XCTAssertTrue(older.paused)
        XCTAssertEqual(older.schedules, Settings().schedules)
    }
}

/// Draws each window to a PNG in the folder `BRAIN_APP_RENDER` names, so a person can look at the layout.
/// It runs only when that variable is set, since a CI runner may have no window server
final class RenderTests: XCTestCase {
    @MainActor
    func testWindowsRenderToImages() throws {
        guard let out = ProcessInfo.processInfo.environment["BRAIN_APP_RENDER"] else {
            throw XCTSkip("set BRAIN_APP_RENDER to a folder")
        }
        _ = NSApplication.shared
        let journal = JournalPanel(template: Schedule.defaultTemplate, opened: Date())
        let settings = SettingsWindow()
        settings.show(settings: Settings(), status: "brain: connected as gb-mac")
        journal.show()
        for (name, window) in [("journal", journal as NSWindow), ("settings", settings as NSWindow)] {
            window.layoutIfNeeded()
            window.displayIfNeeded()
            let view = window.contentView!.superview ?? window.contentView!
            let image = view.bitmapImageRepForCachingDisplay(in: view.bounds)!
            view.cacheDisplay(in: view.bounds, to: image)
            let file = URL(fileURLWithPath: out).appendingPathComponent("\(name).png")
            try image.representation(using: .png, properties: [:])!.write(to: file)
            window.close()
        }
    }
}

/// Sends one entry to a real server named by `BRAIN_APP_LIVE_URL` and `BRAIN_APP_LIVE_TOKEN`, so the request
/// format is checked against brain itself. It runs only when both are set
final class LiveTests: XCTestCase {
    func testAnEntryReachesTheDailyNoteOnceEvenWhenSentTwice() async throws {
        let environment = ProcessInfo.processInfo.environment
        guard let url = environment["BRAIN_APP_LIVE_URL"].flatMap(URL.init(string:)), let token = environment["BRAIN_APP_LIVE_TOKEN"] else {
            throw XCTSkip("set BRAIN_APP_LIVE_URL and BRAIN_APP_LIVE_TOKEN")
        }
        let client = BrainClient(login: Login(url: url, token: token))
        let name = await client.whoami()
        guard case .client = name else {
            return XCTFail("whoami gave \(name)")
        }
        let text = "journal-live-check line one\n\nline two with \"quotes\" and ação"
        let first = await client.capture(text: text, key: "live-check-1")
        let again = await client.capture(text: text, key: "live-check-1")
        XCTAssertEqual(first, .stored)
        XCTAssertEqual(again, .stored)
        let wrong = await BrainClient(login: Login(url: url, token: "not-a-token")).capture(text: "x", key: "live-check-2")
        // A token the server does not know is a 401, which keeps the entry in the queue
        guard case .retry = wrong else {
            return XCTFail("a bad token gave \(wrong)")
        }
        let unknown = await BrainClient(login: Login(url: url, token: "not-a-token")).whoami()
        XCTAssertEqual(unknown, .refused(401))
    }
}

final class ActivityTests: XCTestCase {
    var calendar: Calendar = {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Sao_Paulo")!
        return calendar
    }()

    /// 17:00 UTC on 2026-12-08, 14:00 in Sao Paulo
    let start = Date(timeIntervalSince1970: 1_796_749_200)
    let safari = FrontWindow(pid: 10, app: "Safari", bundle: "com.apple.Safari", title: "Rust docs")
    let login = Login(url: URL(string: "https://brain.example.com")!, token: "t")

    func state(_ front: FrontWindow?, secure: Bool = false, locked: Bool = false, titles: Bool = true, frames: Bool = true, idle: Double = 1) -> ScreenState {
        ScreenState(front: front, secureInput: secure, locked: locked, canReadTitles: titles, canReadFrames: frames, idleSeconds: idle)
    }

    func policy(paused: Bool = false, running: Bool = true, exclusions: Exclusions = Exclusions()) -> CapturePolicy {
        CapturePolicy(exclusions: exclusions, paused: paused, running: running, frameSeconds: 60)
    }

    // MARK: What is never captured

    func testPasswordManagersSystemSecretWindowsAndThisAppAreExcluded() {
        let exclusions = Exclusions()
        XCTAssertTrue(exclusions.allows(bundle: "com.apple.Safari", title: "Rust docs"))
        for bundle in [
            "com.1password.1password", "2BUA8C4S2C.com.1password.1password", "com.agilebits.onepassword7",
            "com.bitwarden.desktop", "me.proton.pass.electron", "in.sinew.Enpass-Desktop", "com.markmcguill.strongbox",
            "com.callpod.keepermac", "org.keepassxc.keepassxc", "COM.APPLE.Passwords", "com.apple.SecurityAgent",
            "com.apple.loginwindow", "com.apple.ScreenSaver.Engine", "com.gabrielkoerich.brain.app", "",
        ] {
            XCTAssertFalse(exclusions.allows(bundle: bundle, title: "Vault"), bundle)
        }
    }

    func testAPrivateWindowIsExcludedByWhatItsTitleSaysInTheLanguagesListed() {
        let exclusions = Exclusions()
        for title in [
            "Bank — Private Browsing", "New Tab (Incognito)", "Bank - Brave (Private)", "Bank - Private with Tor",
            "Banco - Google Chrome (Navegação anônima)", "Banco - Incógnito", "Banco — Mozilla Firefox Navegação privativa",
            "Bank — Privater Modus", "Banque — Navigation privée", "Banca — Navigazione anonima", "Bank - InPrivate",
        ] {
            XCTAssertFalse(exclusions.allows(bundle: "com.apple.Safari", title: title), title)
        }
        // A private window whose title says nothing is not told apart, which the README states as a limit
        XCTAssertTrue(exclusions.allows(bundle: "com.apple.Safari", title: "Bank"))
    }

    func testTheOwnersListsAddToTheBuiltInOnesAndAPartialFileKeepsTheRest() throws {
        let own = Exclusions(bundles: ["com.mybank.app"], bundleWords: ["trading"], titleWords: ["statement"])
        XCTAssertFalse(own.allows(bundle: "com.mybank.app", title: "Home"))
        XCTAssertFalse(own.allows(bundle: "com.acme.TradingDesk", title: "Home"))
        XCTAssertFalse(own.allows(bundle: "com.apple.Preview", title: "Statement 2026.pdf"))
        XCTAssertFalse(own.allows(bundle: "com.1password.1password", title: "Vault"), "the built-in list still applies")

        // One list named in the file, and no other setting is lost with it
        let folder = tempFolder()
        try "{\"paused\": true, \"activity\": true, \"exclusions\": {\"bundles\": [\"com.mybank.app\"]}}"
            .write(to: folder.appendingPathComponent("settings.json"), atomically: true, encoding: .utf8)
        let settings = Settings.load(from: folder)
        XCTAssertTrue(settings.paused)
        XCTAssertTrue(settings.activity)
        XCTAssertEqual(settings.exclusions.bundles, ["com.mybank.app"])
        XCTAssertEqual(settings.exclusions.titleWords, [])
        XCTAssertFalse(settings.exclusions.allows(bundle: "com.mybank.app", title: "x"))
        // A saved file holds the owner's additions only, so a newer build's longer built-in list still applies
        try Settings().save(to: folder)
        XCTAssertFalse(try String(contentsOf: folder.appendingPathComponent("settings.json"), encoding: .utf8).contains("1password"))
    }

    // MARK: The watcher's decisions

    func testNoWindowAndNoLineWhilePausedOffLockedOnAPasswordFieldOrInAnExcludedWindow() {
        XCTAssertEqual(policy().window(state(safari)), safari)
        XCTAssertNil(policy(paused: true).window(state(safari)))
        XCTAssertNil(policy(running: false).window(state(safari)))
        XCTAssertNil(policy().window(state(safari, secure: true)))
        XCTAssertNil(policy().window(state(safari, locked: true)))
        XCTAssertNil(policy().window(state(nil)))
        let vault = FrontWindow(pid: 11, app: "1Password", bundle: "com.1password.1password", title: "Vault")
        XCTAssertNil(policy().window(state(vault)))
        // Each of them forgets the last window, so nothing of it is written, not even its name
        for blocked in [state(safari, secure: true), state(vault), state(safari, locked: true)] {
            XCTAssertEqual(policy().step(blocked, last: safari, framed: true, sinceLastFrame: 999), .forget)
        }
        XCTAssertEqual(policy(paused: true).step(state(safari), last: safari, framed: true, sinceLastFrame: 999), .forget)
    }

    func testANewWindowGetsALineAndTheSameWindowAFrameOnlyWhenOneIsDueAndTheOwnerIsThere() {
        XCTAssertEqual(policy().step(state(safari), last: nil, framed: false, sinceLastFrame: 999), .line(safari))
        var other = safari
        other.title = "Another page"
        XCTAssertEqual(policy().step(state(other), last: safari, framed: true, sinceLastFrame: 0), .line(other))
        XCTAssertEqual(policy().step(state(safari), last: safari, framed: true, sinceLastFrame: 59), .nothing)
        XCTAssertEqual(policy().step(state(safari), last: safari, framed: true, sinceLastFrame: 60), .frame(safari))
        XCTAssertEqual(policy().step(state(safari, idle: 121), last: safari, framed: true, sinceLastFrame: 600), .nothing)
        // A window that came to the front right after a frame of another has none yet, and gets it once the gap allows
        XCTAssertEqual(policy().step(state(safari), last: safari, framed: false, sinceLastFrame: 6), .nothing)
        XCTAssertEqual(policy().step(state(safari), last: safari, framed: false, sinceLastFrame: 10), .frame(safari))
    }

    func testAFrameIsReadOnlyWithBothPermissionsATitleTheSameWindowAnIdleMacAndAGapSinceTheLast() {
        let ok = state(safari)
        XCTAssertTrue(policy().mayRead(ok, target: safari, sinceLastFrame: 10, load: .run))
        XCTAssertFalse(policy().mayRead(state(safari, titles: false), target: safari, sinceLastFrame: 10, load: .run), "no Accessibility")
        XCTAssertFalse(policy().mayRead(state(safari, frames: false), target: safari, sinceLastFrame: 10, load: .run), "no Screen Recording")
        var untitled = safari
        untitled.title = ""
        XCTAssertFalse(policy().mayRead(state(untitled), target: untitled, sinceLastFrame: 10, load: .run), "no title")
        var other = safari
        other.title = "Bank"
        XCTAssertFalse(policy().mayRead(state(other), target: safari, sinceLastFrame: 10, load: .run), "the owner moved on")
        XCTAssertFalse(policy().mayRead(ok, target: safari, sinceLastFrame: 9, load: .run), "a title that flickers gives no frame every tick")
        XCTAssertFalse(policy().mayRead(state(safari, idle: 121), target: safari, sinceLastFrame: 10, load: .run), "nobody is there")
        XCTAssertFalse(policy().mayRead(ok, target: safari, sinceLastFrame: 10, load: .wait("on battery")), "the resource rule")
        XCTAssertFalse(policy().mayRead(state(safari, secure: true), target: safari, sinceLastFrame: 10, load: .run))
        XCTAssertFalse(policy(paused: true).mayRead(ok, target: safari, sinceLastFrame: 10, load: .run))
        XCTAssertFalse(policy(running: false).mayRead(ok, target: safari, sinceLastFrame: 10, load: .run))
    }

    func testTextIsKeptOnlyIfNothingChangedWhileTheFrameWasRead() {
        XCTAssertTrue(policy().mayKeep(state(safari), target: safari, text: "new text", lastText: "old"))
        XCTAssertFalse(policy().mayKeep(state(safari), target: safari, text: nil, lastText: "old"))
        XCTAssertFalse(policy().mayKeep(state(safari), target: safari, text: "old", lastText: "old"), "the same text again")
        var bank = safari
        bank.title = "Bank — Private Browsing"
        XCTAssertFalse(policy().mayKeep(state(bank), target: safari, text: "t", lastText: ""), "a private window came to the front")
        XCTAssertFalse(policy().mayKeep(state(safari, secure: true), target: safari, text: "t", lastText: ""), "a password field got the keyboard")
        XCTAssertFalse(policy(paused: true).mayKeep(state(safari), target: safari, text: "t", lastText: ""), "paused during the read")
        XCTAssertFalse(policy(running: false).mayKeep(state(safari), target: safari, text: "t", lastText: ""), "turned off during the read")
    }

    func testOnlyTheWindowThatWasCheckedIsRead() {
        let exclusions = Exclusions()
        let allows = { (title: String) in exclusions.allows(bundle: "com.apple.Safari", title: title) }
        let front = CGRect(x: 100, y: 50, width: 1200, height: 800)
        let behind = CGRect(x: 0, y: 0, width: 1600, height: 1000)
        let shape = { (title: String, frame: CGRect) in WindowShape(title: title, frame: frame) }

        // The window with the size and place Accessibility gave is the one, whatever the others are called
        XCTAssertEqual(pickWindow([shape("Bank — Private Browsing", behind), shape("Rust docs", front)], title: "Rust docs", frame: front, allows: allows), 1)
        // The window server may name it differently than Accessibility does
        XCTAssertEqual(pickWindow([shape("Rust docs", front), shape("Other", behind)], title: "Rust docs - Google Chrome", frame: front, allows: allows), 0)
        // A title inside another window's title is no match: that is another window
        XCTAssertNil(pickWindow([shape("Rust docs and my bank", behind)], title: "Rust docs", frame: front, allows: allows))
        XCTAssertNil(pickWindow([shape("Rust", behind)], title: "Rust docs", frame: front, allows: allows))
        // The window found must pass the check with its own title too
        XCTAssertNil(pickWindow([shape("Rust docs (Incognito)", front)], title: "Rust docs", frame: front, allows: allows))
        XCTAssertNil(pickWindow([shape("Bank — Private Browsing", front)], title: "Bank — Private Browsing", frame: front, allows: allows))
        // Two windows of one size at one place cannot be told apart
        XCTAssertNil(pickWindow([shape("A", front), shape("B", front)], title: "A - app", frame: front, allows: allows))
        // The same size elsewhere counts only with the exact title
        let moved = CGRect(x: 400, y: 300, width: 1200, height: 800)
        XCTAssertEqual(pickWindow([shape("Rust docs", moved)], title: "Rust docs", frame: front, allows: allows), 0)
        XCTAssertNil(pickWindow([shape("Other", moved)], title: "Rust docs", frame: front, allows: allows))

        // With no size from Accessibility only an exact and single title counts
        XCTAssertEqual(pickWindow([shape("Bank — Private Browsing", behind), shape("Rust docs", front)], title: "Rust docs", frame: nil, allows: allows), 1)
        XCTAssertNil(pickWindow([shape("Rust docs - Google Chrome", front)], title: "Rust docs", frame: nil, allows: allows))
        XCTAssertNil(pickWindow([shape("Rust docs", front), shape("Rust docs", behind)], title: "Rust docs", frame: nil, allows: allows))
        XCTAssertNil(pickWindow([shape("Rust docs", front)], title: "", frame: front, allows: allows))
    }

    // MARK: The store and the session

    func testMomentsAreKeptByHourInPrivateFilesAndAnHourInProgressIsHandedOverOnlyWhenAsked() throws {
        let store = ActivityStore(folder: tempFolder().appendingPathComponent("activity"))
        try store.add(Moment(at: start, app: "Safari", bundle: "com.apple.Safari", title: "Docs", text: "one"))
        try store.add(Moment(at: start.addingTimeInterval(600), app: "Xcode", bundle: "com.apple.dt.Xcode", title: "main.swift"))
        try store.add(Moment(at: start.addingTimeInterval(3700), app: "Mail", bundle: "com.apple.mail", title: "Inbox"))

        XCTAssertEqual(store.hours(before: start.addingTimeInterval(1800)), [])
        XCTAssertEqual(store.hours(before: start.addingTimeInterval(3800)), ["2026-12-08-17"])
        // Turning capture off or quitting takes every hour, the one in progress too
        XCTAssertEqual(store.hours(), ["2026-12-08-17", "2026-12-08-18"])
        XCTAssertEqual(store.moments(of: "2026-12-08-17").map(\.app), ["Safari", "Xcode"])

        let file = store.folder.appendingPathComponent("2026-12-08-17.jsonl")
        let mode = { (path: String) in (try? FileManager.default.attributesOfItem(atPath: path)[.posixPermissions] as? NSNumber)?.intValue }
        XCTAssertEqual(mode(file.path), 0o600)
        XCTAssertEqual(mode(store.folder.path), 0o700)

        // A line that does not parse hides nothing else
        try (String(contentsOf: file, encoding: .utf8) + "not json\n").write(to: file, atomically: true, encoding: .utf8)
        XCTAssertEqual(store.moments(of: "2026-12-08-17").count, 2)
        store.remove("2026-12-08-17")
        XCTAssertEqual(store.hours(), ["2026-12-08-18"])
    }

    func testASessionShowsEachWindowsNewTextInAFencedBlock() {
        let moments = [
            Moment(at: start, app: "Safari", bundle: "b", title: "Budget A", text: "Chapter one\nTotal: 100\n# not a heading\n[[not a link]] #not-a-tag"),
            Moment(at: start.addingTimeInterval(60), app: "Safari", bundle: "b", title: "Budget A", text: "Chapter one\nTotal: 100"),
            Moment(at: start.addingTimeInterval(120), app: "Safari", bundle: "b", title: "Budget A", text: "Chapter one\nOK"),
            // The same line in another window is that window's own and is kept
            Moment(at: start.addingTimeInterval(180), app: "Numbers", bundle: "n", title: "Budget B\nsecond line", text: "Total: 100\n~~~ in the text"),
            Moment(at: start.addingTimeInterval(300), app: "Xcode", bundle: "x", title: "main.swift"),
        ]
        XCTAssertEqual(render(moments: moments, calendar: calendar), """
        # Screen activity 2026-12-08 14:00

        ## 14:00 Safari: Budget A

        ~~~text
        Chapter one
        Total: 100
        # not a heading
        [[not a link]] #not-a-tag
        ~~~

        ## 14:02 Safari: Budget A

        ~~~text
        OK
        ~~~

        ## 14:03 Numbers: Budget B second line

        ~~~~text
        Total: 100
        ~~~ in the text
        ~~~~

        ## 14:05 Xcode: main.swift

        """)
        XCTAssertNil(render(moments: [], calendar: calendar))
    }

    func testTheCutHoldsAlsoForOneDenseFrame() {
        let dense = [Moment(at: start, app: "A", bundle: "b", title: "T", text: (0..<20_000).map { "line number \($0) of a long page" }.joined(separator: "\n"))]
        let one = render(moments: dense, calendar: calendar, cap: 5_000)!
        XCTAssertLessThanOrEqual(one.count, 5_000, "one frame alone must not pass the cut")
        XCTAssertTrue(one.contains("(cut at 5000 characters)"))
        // The frame is cut, and what fits of it is kept
        XCTAssertTrue(one.contains("line number 0 of a long page"), String(one.prefix(200)))
        XCTAssertGreaterThan(one.count, 4_000)

        let many = (0..<50).map { n in
            Moment(at: start.addingTimeInterval(Double(n) * 60), app: "A", bundle: "b", title: "T\(n)", text: String(repeating: "word\(n) ", count: 100))
        }
        let text = render(moments: many, calendar: calendar, cap: 5_000)!
        XCTAssertLessThan(text.count, 5_200)
        XCTAssertTrue(text.contains("(cut at 5000 characters)"), String(text.suffix(80)))
    }

    func testTheIdOfAStretchNamesTheMacTheHourAndItsStart() {
        let key = activityKey(host: "GB’s MacBook Pro", hour: "2026-12-08-17", first: start.addingTimeInterval(125))
        XCTAssertEqual(key, "screen-gb-s-macbook-pro-2026-12-08-17-0205")
        XCTAssertTrue(key.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-") }, "the server takes letters, digits, - and _")
        // Another Mac, or a second stretch in the same hour, never replaces this one on the server
        XCTAssertNotEqual(key, activityKey(host: "studio", hour: "2026-12-08-17", first: start.addingTimeInterval(125)))
        XCTAssertNotEqual(key, activityKey(host: "GB’s MacBook Pro", hour: "2026-12-08-17", first: start.addingTimeInterval(1800)))
        XCTAssertEqual(activityKey(host: "", hour: "h", first: start), "screen-mac-h-0000")
    }

    func testCommonSecretShapesAreTakenOutBeforeTheTextIsStored() {
        // The samples are put together here, so this file holds no text a secret scanner takes for a real one
        let github = "ghp_" + String(repeating: "abcdefghij", count: 4)
        let jwt = ["eyJ" + String(repeating: "a", count: 17), "eyJ" + String(repeating: "b", count: 24), String(repeating: "c", count: 43)].joined(separator: ".")
        let aws = "AKIA" + String(repeating: "IOSFODNN", count: 2)
        let anthropic = "sk-" + "ant-api03-" + String(repeating: "abcdefghij", count: 3)
        let sha = String(repeating: "3f78a0c1", count: 5)
        let basic = Data("user:passphrase".utf8).base64EncodedString()
        let opaque = "opaque" + "token" + "1234"
        let text = """
        export GITHUB_TOKEN=\(github)
        Authorization: Bearer \(jwt)
        Authorization: Bearer \(opaque)
        Authorization: Basic \(basic)
        Authorization: Bearer\u{00A0}nbsp\(opaque)
        token=bearer.abcdefgh
        password: basic-pass-9
        secret = Bearer
        the task-aaaaaaaaaaaaaaaaaaaaaaaa item
        password: hunter2hunter2
        senha = minhasenha123
        \(aws)
        \(anthropic)
        commit \(sha)
        a normal line about the password policy
        """
        let (clean, found) = Redactor.redact(text)
        for secret in [github, jwt, "hunter2hunter2", "minhasenha123", aws, anthropic, sha, opaque, basic, "bearer.abcdefgh", "basic-pass-9"] {
            XCTAssertFalse(clean.contains(secret), secret)
        }
        XCTAssertGreaterThanOrEqual(found, 7)
        XCTAssertTrue(clean.contains("a normal line about the password policy"), clean)
        XCTAssertTrue(clean.contains("password: [redacted]"), clean)
        // The scheme word stays and its token goes, and a word that only holds "sk-" is no key
        XCTAssertTrue(clean.contains("Authorization: Bearer [redacted]"), clean)
        XCTAssertTrue(clean.contains("Authorization: Basic [redacted]"), clean)
        XCTAssertTrue(clean.contains("Authorization: Bearer\u{00A0}[redacted]"), clean)
        XCTAssertTrue(clean.contains("the task-aaaaaaaaaaaaaaaaaaaaaaaa item"), clean)
        // A value that only starts with a scheme word, or is that word, is a value like any other
        XCTAssertTrue(clean.contains("token=[redacted]"), clean)
        XCTAssertTrue(clean.contains("secret = [redacted]"), clean)
        XCTAssertEqual(Redactor.redact("nothing secret here").found, 0)
    }

    // MARK: Where a stretch goes

    func testAStretchIsPushedAsASessionOfTheScreenAgent() async throws {
        let transport = FakeTransport([Answer(status: 200, body: "{\"written\": true, \"ignored\": false}")])
        let sink = BrainSink(client: BrainClient(login: login, transport: transport))
        let key = activityKey(host: "studio", hour: "2026-12-08-17", first: start)
        let delivery = await sink.deliver(Entry(key: key, kind: .activity, text: "# Screen activity\n", created: start))
        XCTAssertEqual(delivery, .stored)

        let request = transport.requests[0]
        XCTAssertEqual(request.url?.absoluteString, "https://brain.example.com/api/sessions")
        let body = try JSONSerialization.jsonObject(with: request.httpBody!) as! [String: Any]
        XCTAssertEqual(body["agent"] as? String, "screen")
        XCTAssertEqual(body["id"] as? String, "screen-studio-2026-12-08-17-0000")
        XCTAssertEqual(body["text"] as? String, "# Screen activity\n")
        XCTAssertEqual(body["started"] as? String, "2026-12-08T17:00:00Z")
        XCTAssertEqual((body["hash"] as? String)?.count, 64)
        XCTAssertNil(body["append"])
    }

    func testABrainThatIsNotSetUpKeepsTheStretchesSaysWhyAndStillTakesTheJournal() async throws {
        let outbox = Outbox(folder: tempFolder())
        let now = Date()
        try outbox.add(Entry(key: "s1", kind: .activity, text: "screen text", created: now.addingTimeInterval(-7200)))
        try outbox.add(Entry(key: "s2", kind: .activity, text: "more screen text", created: now.addingTimeInterval(-3600)))
        try outbox.add(Entry(key: "j", kind: .journal, text: "a day", created: now))
        // whoami, then a 400 for the first stretch (the agent is not listed), then the journal entry
        let transport = FakeTransport([
            Answer(status: 200, body: "{\"client\": \"gb\"}"), Answer(status: 400, body: "bad push"), Answer(status: 200, body: "{}"),
        ])
        let round = await Courier().run(outbox: outbox, sink: BrainSink(client: BrainClient(login: login, transport: transport)))
        XCTAssertEqual(outbox.pending().map(\.key), ["s1", "s2"])
        XCTAssertEqual(outbox.refused(), [])
        XCTAssertEqual(transport.requests.map { $0.url!.lastPathComponent }, ["whoami", "sessions", "capture"])
        // The menu shows the reason, which names what to set
        XCTAssertTrue(round?.waiting[.activity]?.contains("session_agents") == true, "\(String(describing: round?.waiting))")
        XCTAssertNil(round?.waiting[.journal])
    }

    func testARefusalOfOneStretchDeletesItAndNeverSetsScreenTextAsideOrBlocksTheNext() async throws {
        let outbox = Outbox(folder: tempFolder())
        try outbox.add(Entry(key: "s1", kind: .activity, text: "too large", created: Date(timeIntervalSinceNow: -7200)))
        try outbox.add(Entry(key: "s2", kind: .activity, text: "fine", created: Date(timeIntervalSinceNow: -3600)))
        try outbox.add(Entry(key: "j", kind: .journal, text: "refused day", created: Date()))
        // A 413 is about that one stretch, so the next one is still sent
        let transport = FakeTransport([Answer(status: 413, body: "too large"), Answer(status: 200, body: "{}"), Answer(status: 403, body: "owner only")])
        let sink = BrainSink(client: BrainClient(login: login, transport: transport))
        let result = await outbox.flush { entry in await sink.deliver(entry) }
        XCTAssertEqual(result.stored, 1)
        XCTAssertEqual(result.refused, 2)
        XCTAssertEqual(outbox.pending(), [])
        // The journal entry is set aside for the owner to read. The screen text is gone
        XCTAssertEqual(outbox.refused().map(\.key), ["j"])
        let aside = try FileManager.default.contentsOfDirectory(atPath: outbox.refusedFolder.path)
        XCTAssertEqual(aside, ["j.json"])
    }

    func testScreenTextNoDestinationTookInAWeekIsDropped() throws {
        let outbox = Outbox(folder: tempFolder())
        let now = Date()
        try outbox.add(Entry(key: "old", kind: .activity, text: "old", created: now.addingTimeInterval(-8 * 86_400)))
        try outbox.add(Entry(key: "new", kind: .activity, text: "new", created: now.addingTimeInterval(-3600)))
        try outbox.add(Entry(key: "j", kind: .journal, text: "an old day", created: now.addingTimeInterval(-30 * 86_400)))
        outbox.drop(.activity, olderThan: now.addingTimeInterval(-7 * 86_400))
        // A journal entry is the owner's writing and waits as long as it takes
        XCTAssertEqual(outbox.pending().map(\.key), ["j", "new"])
    }

    func testAFolderTakesAStretchAsAFileOfItsOwn() async throws {
        let folder = tempFolder()
        let sink = FolderSink(folder: folder, calendar: calendar)
        let entry = Entry(key: "screen-studio-2026-12-08-17-0000", kind: .activity, text: "# Screen activity\n", created: start)
        let first = await sink.deliver(entry)
        let again = await sink.deliver(entry)
        XCTAssertEqual(first, .stored)
        XCTAssertEqual(again, .stored)
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: folder.appendingPathComponent("Activity").path), ["screen-studio-2026-12-08-17-0000.md"])
    }

    func testTheSettingsWindowChangesOnlyWhatItEdits() {
        var settings = Settings()
        // The owner paused and turned capture on from the menu while the window was open
        settings.paused = true
        settings.activity = true
        settings.exclusions = Exclusions(bundles: ["com.mybank.app"])
        let edit = SettingsEdit(schedules: [Schedule(id: "09:00", hour: 9, minute: 0)], maxLoadPerCore: 0.7, runOnBattery: true, folder: "~/Notes")
        edit.apply(to: &settings)
        XCTAssertTrue(settings.paused)
        XCTAssertTrue(settings.activity)
        XCTAssertEqual(settings.exclusions.bundles, ["com.mybank.app"])
        XCTAssertEqual(settings.schedules.map(\.time), ["09:00"])
        XCTAssertEqual(settings.limits, Limits(maxLoadPerCore: 0.7, runOnBattery: true))
        XCTAssertEqual(settings.folder, "~/Notes")
    }

    func testAnEntryFromBeforeKindsIsAJournalEntry() throws {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        let old = try decoder.decode(Entry.self, from: Data("{\"key\": \"k\", \"text\": \"t\", \"created\": \"2026-12-08T17:00:00Z\"}".utf8))
        XCTAssertEqual(old.kind, .journal)
    }
}

final class FrameTests: XCTestCase {
    /// Draws lines of text on a white image, as a window would show them
    func image(_ lines: [String]) -> CGImage {
        let size = CGSize(width: 900, height: 80 + 60 * lines.count)
        let context = CGContext(
            data: nil, width: Int(size.width), height: Int(size.height), bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        )!
        context.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
        context.fill(CGRect(origin: .zero, size: size))
        let attributes: [NSAttributedString.Key: Any] = [.font: NSFont.systemFont(ofSize: 30), .foregroundColor: NSColor.black]
        for (index, line) in lines.enumerated() {
            let text = CTLineCreateWithAttributedString(NSAttributedString(string: line, attributes: attributes))
            context.textPosition = CGPoint(x: 40, y: size.height - CGFloat(70 + 60 * index))
            CTLineDraw(text, context)
        }
        return context.makeImage()!
    }

    func testTheTextOfAFrameIsReadLineByLine() throws {
        let read = FrameReader.recognise(image(["Borrowing rules in Rust", "cargo build --release", "src/main.rs line 42"]))
        let text = try XCTUnwrap(read)
        XCTAssertTrue(text.contains("Borrowing rules in Rust"), text)
        XCTAssertTrue(text.contains("cargo build --release"), text)
        XCTAssertTrue(text.contains("src/main.rs"), text)
        XCTAssertEqual(text.split(separator: "\n").count, 3, text)
    }

    func testAFrameWithNoTextGivesNothing() {
        XCTAssertNil(FrameReader.recognise(image([])))
    }
}

/// Pushes one hour of screen activity to the real server of `BRAIN_APP_LIVE_URL`, which must list the screen agent
final class LiveActivityTests: XCTestCase {
    func testAnHourOfScreenActivityIsStoredOnceByARealServer() async throws {
        let environment = ProcessInfo.processInfo.environment
        guard let url = environment["BRAIN_APP_LIVE_URL"].flatMap(URL.init(string:)), let token = environment["BRAIN_APP_LIVE_TOKEN"] else {
            throw XCTSkip("set BRAIN_APP_LIVE_URL and BRAIN_APP_LIVE_TOKEN")
        }
        let sink = BrainSink(client: BrainClient(login: Login(url: url, token: token)))
        let text = "# Screen activity 2026-12-08 14:00\n\n## 14:00 Safari: Docs\n\nliveactivityword on a page, with [[a link]]\n"
        let at = Date(timeIntervalSince1970: 1_796_749_200)
        let entry = Entry(key: activityKey(host: "live-test", hour: "2026-12-08-17", first: at), kind: .activity, text: text, created: at)
        let first = await sink.deliver(entry)
        let again = await sink.deliver(entry)
        XCTAssertEqual(first, .stored)
        XCTAssertEqual(again, .stored)
    }
}
