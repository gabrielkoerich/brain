import AppKit
import ApplicationServices
import Carbon.HIToolbox
import ScreenCaptureKit
import Vision

/// The window in front, as far as the system tells without a frame
struct FrontWindow: Equatable {
    var pid: pid_t
    var app: String
    var bundle: String
    var title: String
}

/// What macOS lets this app see. Each call asks the system, so a change in System Settings shows at once
@MainActor
enum Screen {
    /// Window titles come through Accessibility
    static var canReadTitles: Bool { AXIsProcessTrusted() }

    /// Frames come through Screen Recording
    static var canReadFrames: Bool { CGPreflightScreenCaptureAccess() }

    /// Shows the system's own prompts. macOS shows each once and then only in System Settings
    static func askForAccess() {
        let prompt = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
        _ = AXIsProcessTrustedWithOptions([prompt: true] as CFDictionary)
        _ = CGRequestScreenCaptureAccess()
    }

    static func openSettings(_ pane: String) {
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?\(pane)") {
            NSWorkspace.shared.open(url)
        }
    }

    /// True while a password field has the keyboard, in any app
    static var secureInput: Bool { IsSecureEventInputEnabled() }

    /// Seconds since the owner last touched the keyboard or the mouse
    static var idleSeconds: Double {
        guard let any = CGEventType(rawValue: ~0) else {
            return 0
        }
        return CGEventSource.secondsSinceLastEventType(.combinedSessionState, eventType: any)
    }

    static func front() -> FrontWindow? {
        guard let app = NSWorkspace.shared.frontmostApplication else {
            return nil
        }
        var title = ""
        if canReadTitles {
            let element = AXUIElementCreateApplication(app.processIdentifier)
            var window: CFTypeRef?
            if AXUIElementCopyAttributeValue(element, kAXFocusedWindowAttribute as CFString, &window) == .success, let window {
                var value: CFTypeRef?
                // The window is an AXUIElement whenever the call succeeds
                if AXUIElementCopyAttributeValue(window as! AXUIElement, kAXTitleAttribute as CFString, &value) == .success {
                    title = value as? String ?? ""
                }
            }
        }
        return FrontWindow(
            pid: app.processIdentifier,
            app: app.localizedName ?? "",
            bundle: app.bundleIdentifier ?? "",
            title: title
        )
    }
}

/// Takes one frame of an app's main window and reads its text. The image lives in memory only and is gone when this returns
enum FrameReader {
    /// The widest frame worth reading. A larger one costs time and finds no more text
    static let maxWidth = 2400.0

    /**
     * Reads the window that was checked, and no other. The app may have more windows on screen, such
     * as a private one behind the one in front, so the frame is taken only of the window whose title
     * is `title`, and that window's own title must pass `allows` again. With no such window, or with
     * two of that title, nothing is read
     **/
    static func text(of pid: pid_t, title: String, allows: @Sendable (String) -> Bool) async -> String? {
        guard let content = try? await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true) else {
            return nil
        }
        // Layer 0 holds normal windows
        let windows = content.windows.filter {
            $0.owningApplication?.processID == pid && $0.windowLayer == 0 && $0.frame.width > 200 && $0.frame.height > 100
        }
        guard let window = pick(windows.map { $0.title ?? "" }, title: title, allows: allows).map({ windows[$0] }) else {
            return nil
        }
        let scale = min(2.0, maxWidth / window.frame.width)
        let configuration = SCStreamConfiguration()
        configuration.width = Int(window.frame.width * scale)
        configuration.height = Int(window.frame.height * scale)
        configuration.showsCursor = false
        let filter = SCContentFilter(desktopIndependentWindow: window)
        guard let image = try? await SCScreenshotManager.captureImage(contentFilter: filter, configuration: configuration) else {
            return nil
        }
        return recognise(image)
    }

    /// The index of the one window to read among the app's window titles, or nil when it cannot be told apart
    static func pick(_ titles: [String], title: String, allows: (String) -> Bool) -> Int? {
        // A window with no title cannot be matched to the one that was checked
        guard !title.isEmpty, allows(title) else {
            return nil
        }
        let matches = titles.indices.filter { titles[$0] == title }
        return matches.count == 1 ? matches[0] : nil
    }

    static func recognise(_ image: CGImage) -> String? {
        let request = VNRecognizeTextRequest()
        request.recognitionLevel = .accurate
        // Code, paths and names are on screen as often as prose, and correction would rewrite them
        request.usesLanguageCorrection = false
        guard (try? VNImageRequestHandler(cgImage: image).perform([request])) != nil else {
            return nil
        }
        let lines = (request.results ?? []).compactMap { $0.topCandidates(1).first?.string }
        return lines.isEmpty ? nil : lines.joined(separator: "\n")
    }
}
