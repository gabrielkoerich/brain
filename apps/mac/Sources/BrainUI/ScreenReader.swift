import AppKit
import ApplicationServices
import BrainKit
import Carbon.HIToolbox
import ScreenCaptureKit
import Vision

/// What macOS says about the screen right now. Every decision on it is made in `CapturePolicy`
@MainActor
enum Screen {
    /// Window titles come through Accessibility. A change in System Settings shows on the next call
    static var canReadTitles: Bool { AXIsProcessTrusted() }

    /// Frames come through Screen Recording. macOS may ask the owner to restart the app after it is allowed
    static var canReadFrames: Bool { CGPreflightScreenCaptureAccess() }

    /// Shows the system's own prompts. The one for Accessibility shows on each call while it is not allowed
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

    /// True when the screen is locked or another user's session is on the display
    static var locked: Bool {
        guard let session = CGSessionCopyCurrentDictionary() as? [String: Any] else {
            return true
        }
        let onConsole = session[kCGSessionOnConsoleKey as String] as? Bool ?? false
        let screenLocked = session["CGSSessionScreenIsLocked"] as? Bool ?? false
        return !onConsole || screenLocked
    }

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
            // An app that hangs must not hold the menu for the default six seconds
            AXUIElementSetMessagingTimeout(element, 0.25)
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

    /// Where the app's focused window is and how large, in the top-left coordinates the window server uses
    static func focusedFrame(of pid: pid_t) -> CGRect? {
        let element = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(element, 0.25)
        var window: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, kAXFocusedWindowAttribute as CFString, &window) == .success, let window else {
            return nil
        }
        var position: CFTypeRef?
        var size: CFTypeRef?
        // The window is an AXUIElement whenever the call succeeds, and the two values are AXValues
        guard AXUIElementCopyAttributeValue(window as! AXUIElement, kAXPositionAttribute as CFString, &position) == .success,
              AXUIElementCopyAttributeValue(window as! AXUIElement, kAXSizeAttribute as CFString, &size) == .success,
              let position, let size else {
            return nil
        }
        var origin = CGPoint.zero
        var extent = CGSize.zero
        guard AXValueGetValue(position as! AXValue, .cgPoint, &origin), AXValueGetValue(size as! AXValue, .cgSize, &extent) else {
            return nil
        }
        return CGRect(origin: origin, size: extent)
    }

    static func state() -> ScreenState {
        ScreenState(
            front: front(), secureInput: secureInput, locked: locked,
            canReadTitles: canReadTitles, canReadFrames: canReadFrames, idleSeconds: idleSeconds
        )
    }
}

/// Takes one frame of one window and reads its text. The image lives in memory only and is gone when this returns
enum FrameReader {
    /// The widest frame worth reading. A larger one costs time and finds no more text
    static let maxWidth = 2400.0

    /// Reads the window `pickWindow` chooses among the app's windows, and no other
    static func text(of pid: pid_t, title: String, frame: CGRect?, allows: @Sendable (String) -> Bool) async -> String? {
        guard let content = try? await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true) else {
            return nil
        }
        // Layer 0 holds normal windows
        let windows = content.windows.filter {
            $0.owningApplication?.processID == pid && $0.windowLayer == 0 && $0.frame.width > 200 && $0.frame.height > 100
        }
        let shapes = windows.map { WindowShape(title: $0.title ?? "", frame: $0.frame) }
        guard let window = pickWindow(shapes, title: title, frame: frame, allows: allows).map({ windows[$0] }) else {
            return nil
        }
        let scale = min(2.0, maxWidth / window.frame.width)
        let configuration = SCStreamConfiguration()
        configuration.width = Int(window.frame.width * scale)
        configuration.height = Int(window.frame.height * scale)
        configuration.showsCursor = false
        // A sheet or a dialog over the window, such as a password prompt, stays out of the frame
        if #available(macOS 14.2, *) {
            configuration.includeChildWindows = false
        }
        let filter = SCContentFilter(desktopIndependentWindow: window)
        guard let image = try? await SCScreenshotManager.captureImage(contentFilter: filter, configuration: configuration) else {
            return nil
        }
        return recognise(image)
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
