import AppKit
import BrainUI

// A menu bar app: no Dock icon and no main window. The top level of main.swift runs on the main thread
MainActor.assumeIsolated {
    let app = NSApplication.shared
    let delegate = AppDelegate()
    app.delegate = delegate
    app.setActivationPolicy(.accessory)
    app.run()
}
