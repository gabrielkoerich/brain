import AppKit
import BrainKit

/// Journal times and the limits of the resource rule. The first version has one template for every time
@MainActor
final class SettingsWindow: NSWindow {
    var onSave: ((Settings) -> Void)?

    private var settings: Settings
    private let statusLine = NSTextField(labelWithString: "")
    private let times = NSTextField(string: "")
    private var days: [NSButton] = []
    private let template = NSTextView()
    private let maxLoad = NSTextField(string: "")
    private let battery = NSButton(checkboxWithTitle: "Run model jobs on battery", target: nil, action: nil)
    private let folder = NSTextField(string: "")
    private let problem = NSTextField(labelWithString: "")

    init(settings: Settings, status: String) {
        self.settings = settings
        super.init(
            contentRect: NSRect(x: 0, y: 0, width: 460, height: 500),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        title = "brain settings"
        isReleasedWhenClosed = false

        // Calendar weekdays run from 1 for Sunday
        days = Calendar.current.veryShortWeekdaySymbols.enumerated().map { index, symbol in
            let box = NSButton(checkboxWithTitle: symbol, target: nil, action: nil)
            box.tag = index + 1
            return box
        }
        let dayRow = NSStackView(views: days)
        dayRow.orientation = .horizontal

        template.isRichText = false
        template.font = .systemFont(ofSize: 13)
        template.autoresizingMask = [.width]
        let scroll = NSScrollView()
        scroll.documentView = template
        scroll.hasVerticalScroller = true
        scroll.borderType = .bezelBorder
        scroll.heightAnchor.constraint(equalToConstant: 120).isActive = true

        problem.textColor = .systemRed
        statusLine.textColor = .secondaryLabelColor
        times.placeholderString = "21:30, or 09:00, 21:30"
        maxLoad.placeholderString = "0.5"
        folder.placeholderString = "Empty sends to brain. Or a folder such as ~/Notes/Journal"

        let save = NSButton(title: "Save", target: self, action: #selector(save))
        save.keyEquivalent = "\r"

        let stack = NSStackView(views: [
            statusLine,
            label("Journal times, separated by commas"), times,
            label("Days. None checked means every day"), dayRow,
            label("Template. {{date}} and {{time}} are filled in"), scroll,
            label("Model jobs wait above this CPU load per core"), maxLoad,
            battery,
            label("Write to a folder of markdown files in place of brain"), folder,
            problem,
            save,
        ])
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 8
        stack.edgeInsets = NSEdgeInsets(top: 16, left: 16, bottom: 16, right: 16)
        contentView = stack
        for wide in [times, scroll, maxLoad, folder] as [NSView] {
            wide.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -32).isActive = true
        }
    }

    private func label(_ text: String) -> NSTextField {
        let label = NSTextField(labelWithString: text)
        label.font = .systemFont(ofSize: 12, weight: .medium)
        return label
    }

    func show(settings: Settings, status: String) {
        self.settings = settings
        statusLine.stringValue = status
        times.stringValue = settings.schedules.map(\.time).joined(separator: ", ")
        let chosen = settings.schedules.first?.weekdays ?? []
        for box in days {
            box.state = chosen.contains(box.tag) ? .on : .off
        }
        template.string = settings.schedules.first?.template ?? Schedule.defaultTemplate
        maxLoad.stringValue = String(settings.limits.maxLoadPerCore)
        battery.state = settings.limits.runOnBattery ? .on : .off
        folder.stringValue = settings.folder ?? ""
        problem.stringValue = ""
        center()
        NSApp.activate(ignoringOtherApps: true)
        makeKeyAndOrderFront(nil)
    }

    @objc private func save() {
        let weekdays = Set(days.filter { $0.state == .on }.map(\.tag))
        do {
            var changed = settings
            changed.schedules = try Schedule.parse(times: times.stringValue, weekdays: weekdays, template: template.string)
            guard let load = Double(maxLoad.stringValue.replacingOccurrences(of: ",", with: ".")), load > 0 else {
                problem.stringValue = "\(maxLoad.stringValue) is not a load such as 0.5"
                return
            }
            changed.limits.maxLoadPerCore = load
            changed.limits.runOnBattery = battery.state == .on
            let path = folder.stringValue.trimmingCharacters(in: .whitespaces)
            changed.folder = path.isEmpty ? nil : path
            onSave?(changed)
            close()
        } catch {
            problem.stringValue = "\(error)"
        }
    }
}
