// Read a single explicit selection. No window traversal or clipboard fallback.
import AppKit
import ApplicationServices

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data((message + "\n").utf8))
    exit(1)
}

guard AXIsProcessTrusted() else { fail("Accessibility access unavailable. No selection read.") }
if CommandLine.arguments.dropFirst().first == "--check" { exit(0) }
guard CommandLine.arguments.count == 2,
      let app = NSWorkspace.shared.frontmostApplication,
      let bundle = app.bundleIdentifier, bundle == CommandLine.arguments[1]
else { fail("Expected application is not in front.") }
let pid = app.processIdentifier
let target = AXUIElementCreateApplication(pid)
func read(_ element: AXUIElement, _ key: String) -> CFTypeRef? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, key as CFString, &value) == .success else { return nil }
    return value
}
guard let ref = read(target, kAXFocusedUIElementAttribute),
      CFGetTypeID(ref) == AXUIElementGetTypeID() else { fail("No focused element.") }
let field = ref as! AXUIElement
var owner: pid_t = 0
guard AXUIElementGetPid(field, &owner) == .success, owner == pid,
      let role = read(field, kAXRoleAttribute) as? String,
      ["AXTextArea", "AXStaticText", "AXWebArea"].contains(role),
      read(field, kAXSubroleAttribute) as? String != "AXSecureTextField",
      let text = read(field, kAXSelectedTextAttribute) as? String,
      !text.isEmpty, text.utf8.count <= 4096,
      NSWorkspace.shared.frontmostApplication?.processIdentifier == pid
else { fail("Select up to 4096 bytes in a supported non-secure text area.") }
FileHandle.standardOutput.write(Data(text.utf8))
