// Local foreground-only AX sampler. stdout is a private pipe to local_context.py.
import AppKit
import ApplicationServices

func request(_ payload: [String: Any]) -> Any {
    guard var data = try? JSONSerialization.data(withJSONObject: payload) else { exit(1) }
    data.append(10)
    FileHandle.standardOutput.write(data)
    guard let line = readLine(), let reply = try? JSONSerialization.jsonObject(
        with: Data(line.utf8), options: [.fragmentsAllowed]) else { exit(1) }
    return reply
}

func attribute(_ node: AXUIElement, _ key: String) -> CFTypeRef? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(node, key as CFString, &value) == .success else { return nil }
    return value
}

func element(_ node: AXUIElement, _ key: String) -> AXUIElement? {
    guard let value = attribute(node, key), CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
    return (value as! AXUIElement)
}

func snapshot(_ root: AXUIElement, _ pid: pid_t, _ bundle: String) -> String {
    let end = ProcessInfo.processInfo.systemUptime + 0.25
    var queue = [(root, 0)]
    var index = 0
    var text = ""
    while index < queue.count && ProcessInfo.processInfo.systemUptime < end {
        let (node, depth) = queue[index]
        index += 1
        var owner: pid_t = 0
        guard AXUIElementGetPid(node, &owner) == .success, owner == pid,
              let role = attribute(node, "AXRole") as? String else { continue }
        if ["AXTextField", "AXSecureTextField", "AXComboBox", "AXSearchField", "AXToolbar",
            "AXMenuBar", "AXTabGroup", "AXSheet", "AXDialog"].contains(role) { continue }
        let subrole = attribute(node, "AXSubrole") as? String ?? ""
        if subrole == "AXSecureTextField" || attribute(node, "AXHidden") as? Bool == true { continue }
        if role == "AXTextArea" {
            let hints = ["AXPlaceholderValue","AXTitle","AXDescription","AXIdentifier","AXDOMIdentifier"]
                .compactMap { attribute(node, $0) as? String }.map { String($0.prefix(256)) }
            guard request(["op":"field","bundle":bundle,"role":role,"subrole":subrole,
                           "hints":hints]) as? Bool == true else { continue }
        }
        if ["AXStaticText","AXTextArea","AXHeading","AXCell","AXLink"].contains(role),
           let value = (attribute(node, "AXValue") as? String) ?? (attribute(node, "AXTitle") as? String) {
            let remaining = 12000 - text.utf8.count
            if remaining < 8 { break }
            text += String(decoding: value.utf8.prefix(remaining - 4), as: UTF8.self) + "\n"
        }
        guard depth < 8, queue.count < 300 else { continue }
        var children: CFArray?
        var status = AXUIElementCopyAttributeValues(node, "AXVisibleChildren" as CFString,
                                                     0, 300 - queue.count, &children)
        if status == .attributeUnsupported || status == .noValue {
            status = AXUIElementCopyAttributeValues(node, "AXChildren" as CFString,
                                                    0, 300 - queue.count, &children)
        }
        if status == .success, let list = children as? [AXUIElement] {
            for child in list { queue.append((child, depth + 1)) }
        }
    }
    return text
}

final class Watcher: NSObject {
    let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
    var allowed = Set(CommandLine.arguments.dropFirst())
    let parent = getppid()
    var paused = false
    var count = 0
    func refresh() {
        item.button?.title = paused ? "Shogun Ⅱ" : "● Shogun \(count)"
        let menu = NSMenu()
        func add(_ label: String, _ action: Selector) -> NSMenuItem {
            let entry = menu.addItem(withTitle: label, action: action, keyEquivalent: "")
            entry.target = self
            return entry
        }
        _ = add(paused ? "Resume" : "Pause", #selector(toggle))
        for bundle in allowed.sorted() {
            add("Revoke " + bundle, #selector(revoke(_:))).representedObject = bundle
        }
        _ = add("Stop capture", #selector(stop))
        item.menu = menu
    }
    @objc func toggle() {
        paused.toggle()
        // Pausing suspends the Rust session at once, so a read already prepared is never saved.
        _ = request(["op": paused ? "suspend" : "resume"])
        refresh()
    }
    @objc func revoke(_ sender: NSMenuItem) {
        guard let bundle = sender.representedObject as? String else { return }
        allowed.remove(bundle)
        _ = request(["op":"revoke","bundle":bundle])
        if allowed.isEmpty { stop() }
        refresh()
    }
    @objc func stop() {
        _ = request(["op":"stop"])
        NSApp.terminate(nil)
    }
    var locked = false
    var observer: AXObserver?
    var observedPid: pid_t = 0
    var lastRead = 0.0
    /// Event-driven reads: an app switch, a focused-window change or a value change in the
    /// observed app schedules a read; the 2 s timer only fills gaps.
    func observe(_ pid: pid_t) {
        guard pid != observedPid else { return }
        if let old = observer {
            CFRunLoopRemoveSource(CFRunLoopGetCurrent(), AXObserverGetRunLoopSource(old), .defaultMode)
        }
        observer = nil
        observedPid = pid
        var created: AXObserver?
        let callback: AXObserverCallback = { _, _, _, refcon in
            guard let refcon else { return }
            let watcher = Unmanaged<Watcher>.fromOpaque(refcon).takeUnretainedValue()
            watcher.schedule()
        }
        guard AXObserverCreate(pid, callback, &created) == .success, let created else { return }
        let target = AXUIElementCreateApplication(pid)
        let me = Unmanaged.passUnretained(self).toOpaque()
        for name in [kAXFocusedWindowChangedNotification, kAXMainWindowChangedNotification,
                     kAXTitleChangedNotification, kAXValueChangedNotification] {
            _ = AXObserverAddNotification(created, target, name as CFString, me)
        }
        CFRunLoopAddSource(CFRunLoopGetCurrent(), AXObserverGetRunLoopSource(created), .defaultMode)
        observer = created
    }
    var scheduled = false
    func schedule() {
        guard !scheduled else { return }
        scheduled = true
        // Debounce bursts of value changes (typing) into one read.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { [weak self] in
            self?.scheduled = false
            self?.tick()
        }
    }
    @objc func appChanged(_ note: Notification) { schedule() }
    @objc func tick() {
        guard getppid() == parent, parent > 1 else { exit(1) }
        guard !paused, item.isVisible else { return }
        guard AXIsProcessTrusted() else {
            _ = request(["op":"stop"])
            exit(2)
        }
        let session = CGSessionCopyCurrentDictionary() as? [String:Any]
        let isLocked = session?["CGSSessionScreenIsLocked"] as? Bool == true
            || session?["kCGSSessionOnConsoleKey"] as? Bool != true
        if isLocked != locked {
            locked = isLocked
            _ = request(["op": isLocked ? "suspend" : "resume"])
        }
        let now = ProcessInfo.processInfo.systemUptime
        guard !isLocked, now - lastRead >= 0.4 else { return }
        lastRead = now
        guard let app = NSWorkspace.shared.frontmostApplication,
              let bundle = app.bundleIdentifier, allowed.contains(bundle) else { return }
        let pid = app.processIdentifier
        observe(pid)
        let target = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(target, 0.1)
        guard let window = element(target, "AXFocusedWindow"),
              attribute(window, "AXSubrole") as? String == "AXStandardWindow" else { return }
        let title = attribute(window, "AXTitle") as? String ?? ""
        guard request(["op":"allow","bundle":bundle,"title":title]) as? Bool == true else { return }
        let text = snapshot(window, pid, bundle)
        guard !text.isEmpty, NSWorkspace.shared.frontmostApplication?.processIdentifier == pid,
              let current = element(target, "AXFocusedWindow"), CFEqual(window, current),
              (attribute(current, "AXTitle") as? String ?? "") == title else { return }
        let document = attribute(current, "AXDocument") as? String ?? ""
        let stamp = Int64(Date().timeIntervalSince1970 * 1000)
        if request(["op":"observe","bundle":bundle,"title":title,"document":document,
                    "text":text,"ts_ms":stamp]) as? Bool == true {
            count += 1
            item.button?.title = "● Shogun \(count)"
        }
    }
}
guard AXIsProcessTrusted(), CommandLine.arguments.count > 1 else { exit(2) }
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let watcher = Watcher()
watcher.refresh()
let center = NSWorkspace.shared.notificationCenter
for name in [NSWorkspace.didActivateApplicationNotification, NSWorkspace.didWakeNotification,
             NSWorkspace.sessionDidBecomeActiveNotification] {
    center.addObserver(watcher, selector: #selector(Watcher.appChanged(_:)), name: name, object: nil)
}
for name in [NSWorkspace.willSleepNotification, NSWorkspace.sessionDidResignActiveNotification] {
    center.addObserver(forName: name, object: nil, queue: .main) { _ in
        watcher.locked = true
        _ = request(["op":"suspend"])
    }
}
Timer.scheduledTimer(timeInterval: 2, target: watcher, selector: #selector(Watcher.tick),
                     userInfo: nil, repeats: true)
app.run()
