import AppKit
import Foundation

// Inert qualification presenter. It displays synthetic text and reports a UI
// outcome; it cannot read Git state, accept a container request or create a commit.
@MainActor
final class ReviewWindow: NSObject, NSWindowDelegate {
    let window = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 820, height: 620),
        styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
    let textView = NSTextView(frame: NSRect(x: 0, y: 0, width: 760, height: 480))
    private(set) var outcome: String?

    init(text: String) {
        super.init()
        window.title = "Pithos — synthetic host review (no commit)"
        window.minSize = NSSize(width: 600, height: 400)
        window.isReleasedWhenClosed = false
        window.delegate = self

        let heading = NSTextField(labelWithString: "Test only — inspect the complete proposal before choosing.")
        heading.font = NSFont.systemFont(ofSize: 14, weight: .semibold)

        let scroll = NSScrollView()
        scroll.hasVerticalScroller = true
        scroll.borderType = .bezelBorder
        textView.isEditable = false
        textView.isSelectable = true
        textView.isRichText = false
        textView.isAutomaticLinkDetectionEnabled = false
        textView.font = NSFont.monospacedSystemFont(ofSize: 13, weight: .regular)
        textView.textContainerInset = NSSize(width: 8, height: 8)
        textView.minSize = NSSize(width: 0, height: 0)
        textView.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
        textView.isVerticallyResizable = true
        textView.isHorizontallyResizable = false
        textView.autoresizingMask = [.width]
        textView.textContainer?.containerSize = NSSize(width: 760, height: CGFloat.greatestFiniteMagnitude)
        textView.textContainer?.widthTracksTextView = true
        textView.string = text
        scroll.documentView = textView

        let decline = NSButton(title: "Decline", target: self, action: #selector(declineReview))
        decline.bezelStyle = .rounded
        decline.keyEquivalent = "\u{1b}"
        let approve = NSButton(title: "Approve test only", target: self, action: #selector(approveReview))
        approve.bezelStyle = .rounded
        approve.keyEquivalent = ""
        let buttons = NSStackView(views: [decline, approve])
        buttons.orientation = .horizontal
        buttons.spacing = 12

        let content = NSView()
        window.contentView = content
        for view in [heading, scroll, buttons] as [NSView] {
            view.translatesAutoresizingMaskIntoConstraints = false
            content.addSubview(view)
        }
        NSLayoutConstraint.activate([
            heading.topAnchor.constraint(equalTo: content.topAnchor, constant: 16),
            heading.leadingAnchor.constraint(equalTo: content.leadingAnchor, constant: 16),
            heading.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -16),
            scroll.topAnchor.constraint(equalTo: heading.bottomAnchor, constant: 12),
            scroll.leadingAnchor.constraint(equalTo: content.leadingAnchor, constant: 16),
            scroll.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -16),
            scroll.bottomAnchor.constraint(equalTo: buttons.topAnchor, constant: -16),
            buttons.bottomAnchor.constraint(equalTo: content.bottomAnchor, constant: -16),
            buttons.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -16),
        ])
        // No affirmative default button. Return cannot approve by default.
        window.defaultButtonCell = nil
        window.initialFirstResponder = textView
        window.center()
    }

    @objc private func approveReview() { finish("approved") }
    @objc private func declineReview() { finish("declined") }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        finish("closed")
        return false
    }

    private func finish(_ value: String) {
        guard outcome == nil else { return }
        outcome = value
        NSApp.stopModal()
        window.orderOut(nil)
    }
}

@main
struct HostReviewProbe {
    static func emit(_ event: [String: String]) throws {
        let data = try JSONSerialization.data(withJSONObject: event)
        FileHandle.standardOutput.write(data)
        FileHandle.standardOutput.write(Data([10]))
    }

    @MainActor
    static func main() throws {
        let data = FileHandle.standardInput.readDataToEndOfFile()
        guard data.count <= 128_000, let text = String(data: data, encoding: .utf8), !text.isEmpty else {
            throw NSError(domain: "PithosReviewProbe", code: 1,
                          userInfo: [NSLocalizedDescriptionKey: "Invalid synthetic review text"])
        }
        let app = NSApplication.shared
        guard app.setActivationPolicy(.regular), NSScreen.main != nil else {
            throw NSError(domain: "PithosReviewProbe", code: 2,
                          userInfo: [NSLocalizedDescriptionKey: "No graphical review session available"])
        }
        app.finishLaunching()
        let controller = ReviewWindow(text: text)
        controller.window.makeKeyAndOrderFront(nil)
        app.activate(ignoringOtherApps: true)
        controller.textView.scrollRangeToVisible(NSRange(location: 0, length: 0))
        try emit(["event": "ready", "displayed": controller.textView.string])
        app.runModal(for: controller.window)
        try emit(["event": "outcome", "outcome": controller.outcome ?? "cancelled"])
    }
}
