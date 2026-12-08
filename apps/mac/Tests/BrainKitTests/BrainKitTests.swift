import AppKit
import XCTest

@testable import BrainKit
@testable import BrainUI

/// Answers each request from a list, and keeps what it was asked
final class FakeTransport: Transport, @unchecked Sendable {
    var answers: [Result<(Int, String), Error>]
    private(set) var requests: [URLRequest] = []

    init(_ answers: [Result<(Int, String), Error>]) {
        self.answers = answers
    }

    func send(_ request: URLRequest) async throws -> (Data, HTTPURLResponse) {
        requests.append(request)
        let (status, body) = try answers.removeFirst().get()
        let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: nil, headerFields: nil)!
        return (Data(body.utf8), response)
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
        let transport = FakeTransport([.success((200, "{}"))])
        let client = BrainClient(login: login, transport: transport)
        let delivery = await client.capture(text: "a good day", key: "k1")
        XCTAssertEqual(delivery, .stored)

        let request = transport.requests[0]
        XCTAssertEqual(request.url?.absoluteString, "https://brain.example.com/api/v1/capture")
        XCTAssertEqual(request.httpMethod, "POST")
        XCTAssertEqual(request.value(forHTTPHeaderField: "authorization"), "Bearer secret")
        let body = try JSONSerialization.jsonObject(with: request.httpBody!) as! [String: String]
        XCTAssertEqual(body, ["text": "a good day", "target": "daily", "idempotency_key": "k1"])
    }

    func testAServerThatIsAwayOrFailingIsWorthARetryAndARefusalIsNot() async {
        let transport = FakeTransport([
            .failure(URLError(.cannotConnectToHost)), .success((503, "")), .success((403, "owner only")),
        ])
        let client = BrainClient(login: login, transport: transport)
        for expected in ["retry", "retry", "refused"] {
            switch await client.capture(text: "x", key: "k") {
            case .retry: XCTAssertEqual(expected, "retry")
            case .refused(let why):
                XCTAssertEqual(expected, "refused")
                XCTAssertTrue(why.contains("403") && why.contains("owner only"), why)
            case .stored: XCTFail("nothing was stored")
            }
        }
    }

    func testWhoamiNamesTheClientAndIsNilWhenRefused() async {
        let transport = FakeTransport([.success((200, "{\"client\": \"gb-mac\"}")), .success((401, ""))])
        let client = BrainClient(login: login, transport: transport)
        let known = await client.whoami()
        let refused = await client.whoami()
        XCTAssertEqual(known, "gb-mac")
        XCTAssertNil(refused)
        XCTAssertEqual(transport.requests[0].url?.absoluteString, "https://brain.example.com/api/whoami")
    }

    func testALoginWithNoTokenSendsNoBearerHeader() async {
        let transport = FakeTransport([.success((200, "{}"))])
        let open = Login(url: login.url, token: nil)
        _ = await BrainClient(login: open, transport: transport).whoami()
        XCTAssertNil(transport.requests[0].value(forHTTPHeaderField: "authorization"))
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

    func testAServerThatIsAwayKeepsEveryEntryAndStopsTheFlush() async throws {
        let outbox = Outbox(folder: tempFolder())
        try outbox.add(Entry(key: "a", text: "first", created: Date(timeIntervalSince1970: 100)))
        try outbox.add(Entry(key: "b", text: "second", created: Date(timeIntervalSince1970: 200)))

        var calls = 0
        let result = await outbox.flush { _ in
            calls += 1
            return .retry("away")
        }
        XCTAssertEqual(calls, 1)
        XCTAssertEqual(result.left, 2)
        XCTAssertEqual(outbox.pending().count, 2)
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

    func testATemplateFillsItsDateAndTime() {
        let text = fill(template: "{{date}} at {{time}}: ", at: date("2026-12-08 21:30"), calendar: calendar)
        XCTAssertEqual(text, "2026-12-08 at 21:30: ")
    }

    func testAnEntryLeftAsTheTemplateSendsNothing() {
        let at = date("2026-12-08 21:30")
        let template = "Day {{date}}\n\n"
        XCTAssertNil(entryText("Day 2026-12-08\n\n", template: template, at: at, calendar: calendar))
        XCTAssertNil(entryText("  \n", template: template, at: at, calendar: calendar))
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
        let settings = SettingsWindow(settings: Settings(), status: "brain: connected as gb-mac")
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
        XCTAssertNotNil(name)
        let text = "journal-live-check line one\n\nline two with \"quotes\" and ação"
        let first = await client.capture(text: text, key: "live-check-1")
        let again = await client.capture(text: text, key: "live-check-1")
        XCTAssertEqual(first, .stored)
        XCTAssertEqual(again, .stored)
        let wrong = await BrainClient(login: Login(url: url, token: "not-a-token")).capture(text: "x", key: "live-check-2")
        guard case .refused = wrong else {
            return XCTFail("a bad token gave \(wrong)")
        }
    }
}
