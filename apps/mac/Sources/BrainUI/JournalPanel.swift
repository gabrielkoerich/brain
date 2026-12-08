import AppKit
import BrainKit

/// The window that asks about the day. It floats above other windows and takes the keyboard when it opens
@MainActor
final class JournalPanel: NSPanel {
    /// Returns false when the entry could not be kept, and the window then stays open with its text
    var onSave: ((String) -> Bool)?
    var onLater: (() -> Void)?

    private let template: String
    private let opened: Date
    private let text = NSTextView()

    init(template: String, opened: Date) {
        self.template = template
        self.opened = opened
        super.init(
            contentRect: NSRect(x: 0, y: 0, width: 520, height: 360),
            styleMask: [.titled, .closable, .resizable, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        title = "About today"
        level = .floating
        isReleasedWhenClosed = false
        hidesOnDeactivate = false

        text.isRichText = false
        text.font = .systemFont(ofSize: 14)
        text.textContainerInset = NSSize(width: 8, height: 8)
        text.autoresizingMask = [.width]
        text.isVerticallyResizable = true
        text.string = fill(template: template, at: opened)

        let scroll = NSScrollView()
        scroll.documentView = text
        scroll.hasVerticalScroller = true
        scroll.borderType = .bezelBorder

        let save = NSButton(title: "Save", target: self, action: #selector(save))
        save.keyEquivalent = "\r"
        save.keyEquivalentModifierMask = [.command]
        let later = NSButton(title: "In an hour", target: self, action: #selector(later))
        let skip = NSButton(title: "Skip today", target: self, action: #selector(skip))
        let buttons = NSStackView(views: [skip, later, NSView(), save])
        buttons.orientation = .horizontal

        let stack = NSStackView(views: [scroll, buttons])
        stack.orientation = .vertical
        stack.spacing = 10
        stack.edgeInsets = NSEdgeInsets(top: 36, left: 14, bottom: 14, right: 14)
        contentView = stack
    }

    func show() {
        // A window the owner is writing in stays where it is, with its cursor
        if isVisible {
            orderFrontRegardless()
            return
        }
        center()
        NSApp.activate(ignoringOtherApps: true)
        makeKeyAndOrderFront(nil)
        makeFirstResponder(text)
        text.setSelectedRange(NSRange(location: (text.string as NSString).length, length: 0))
    }

    @objc private func save() {
        // Nothing written over the template sends nothing
        if let entry = entryText(text.string, template: template, at: opened), onSave?(entry) == false {
            return
        }
        close()
    }

    @objc private func later() {
        onLater?()
        close()
    }

    @objc private func skip() {
        close()
    }

    override var canBecomeKey: Bool { true }
}
