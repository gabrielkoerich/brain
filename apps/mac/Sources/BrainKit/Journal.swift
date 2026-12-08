import Foundation

/// When the day journal opens by itself, and with which text
public struct Schedule: Codable, Equatable, Identifiable, Sendable {
    public var id: String
    public var hour: Int
    public var minute: Int
    /// Calendar weekdays, 1 for Sunday to 7 for Saturday. Empty means every day
    public var weekdays: Set<Int>
    public var template: String

    public init(id: String = UUID().uuidString, hour: Int, minute: Int, weekdays: Set<Int> = [], template: String = Schedule.defaultTemplate) {
        self.id = id
        self.hour = hour
        self.minute = minute
        self.weekdays = weekdays
        self.template = template
    }

    public static let defaultTemplate = "What happened today?\n\n\nWhat is next?\n\n"

    /// The first time after `date` that this schedule fires
    public func next(after date: Date, calendar: Calendar = .current) -> Date? {
        let time = DateComponents(hour: hour, minute: minute, second: 0)
        var from = date
        for _ in 0..<8 {
            guard let fire = calendar.nextDate(after: from, matching: time, matchingPolicy: .nextTime) else {
                return nil
            }
            if weekdays.isEmpty || weekdays.contains(calendar.component(.weekday, from: fire)) {
                return fire
            }
            from = fire
        }
        return nil
    }

    /// `"09:00, 21:30"` as schedules. A part that is not a time of day is an error that names it
    public static func parse(times: String, weekdays: Set<Int>, template: String) throws -> [Schedule] {
        let parts = times.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }
        var seen = Set<String>()
        // The same time twice would open two windows at once
        return try parts.filter { !$0.isEmpty }.map { part in
            let pieces = part.split(separator: ":")
            guard pieces.count == 2, let hour = Int(pieces[0]), let minute = Int(pieces[1]),
                  (0..<24).contains(hour), (0..<60).contains(minute) else {
                throw BadTime(text: part)
            }
            return Schedule(id: String(format: "%02d:%02d", hour, minute), hour: hour, minute: minute, weekdays: weekdays, template: template)
        }.filter { seen.insert($0.id).inserted }
    }

    public struct BadTime: Error, Equatable, CustomStringConvertible {
        public var text: String

        public var description: String { "\(text) is not a time such as 21:30" }
    }

    public var time: String { String(format: "%02d:%02d", hour, minute) }
}

/// The schedule that fires next, with its time
public func nextJournal(_ schedules: [Schedule], after date: Date, calendar: Calendar = .current) -> (schedule: Schedule, at: Date)? {
    schedules
        .compactMap { schedule in schedule.next(after: date, calendar: calendar).map { (schedule, $0) } }
        .min { $0.1 < $1.1 }
}

/// Fills `{{date}}` and `{{time}}`, the marks brain's own templates use
public func fill(template: String, at date: Date, calendar: Calendar = .current) -> String {
    let parts = calendar.dateComponents([.year, .month, .day, .hour, .minute], from: date)
    let day = String(format: "%04d-%02d-%02d", parts.year ?? 0, parts.month ?? 0, parts.day ?? 0)
    let time = String(format: "%02d:%02d", parts.hour ?? 0, parts.minute ?? 0)
    return template.replacingOccurrences(of: "{{date}}", with: day).replacingOccurrences(of: "{{time}}", with: time)
}

/// What a journal entry sends: the trimmed text, or nil when the owner added no word to the template
public func entryText(_ written: String, template: String, at date: Date, calendar: Calendar = .current) -> String? {
    // A blank line added or removed is not an entry, so the two are compared without their white space
    let words = { (text: String) in text.filter { !$0.isWhitespace } }
    let text = written.trimmingCharacters(in: .whitespacesAndNewlines)
    if text.isEmpty || words(text) == words(fill(template: template, at: date, calendar: calendar)) {
        return nil
    }
    return text
}

/**
 * The schedule whose time passed between `since` and `now` with no window, because the Mac slept or
 * the app was not running. Only a time of today counts, so a Mac opened after a weekend asks once
 * about today and never about the days it missed
 **/
public func missedJournal(_ schedules: [Schedule], since: Date, now: Date, calendar: Calendar = .current) -> Schedule? {
    schedules
        .compactMap { schedule -> (Schedule, Date)? in
            var latest: Date?
            var from = since
            while let fire = schedule.next(after: from, calendar: calendar), fire <= now {
                latest = fire
                from = fire
            }
            return latest.map { (schedule, $0) }
        }
        .filter { calendar.isDate($0.1, inSameDayAs: now) }
        .max { $0.1 < $1.1 }?
        .0
}
