// Clean-room MIT native macOS accessibility, input, app launch, and screenshot helper.
// Uses Apple's public ApplicationServices (AXUIElement), CoreGraphics (CGEvent),
// AppKit (NSWorkspace), and /usr/sbin/screencapture APIs.

import Foundation
import Dispatch
import ApplicationServices
import CoreGraphics
import AppKit

private func emitJSON(_ payload: [String: Any], exitCode: Int32 = 0) -> Never {
    do {
        let data = try JSONSerialization.data(withJSONObject: payload, options: [])
        FileHandle.standardOutput.write(data)
        FileHandle.standardOutput.write(Data([0x0A]))
    } catch {
        let fallback = "{\"ok\":false,\"code\":\"serialize_error\",\"error\":\"failed to encode json\"}\n"
        if let data = fallback.data(using: .utf8) {
            FileHandle.standardOutput.write(data)
        }
        exit(1)
    }
    exit(exitCode)
}

private func emitError(code: String, message: String, hint: String? = nil, exitCode: Int32 = 1) -> Never {
    var payload: [String: Any] = [
        "ok": false,
        "code": code,
        "error": message,
    ]
    if let hint = hint {
        payload["hint"] = hint
    }
    emitJSON(payload, exitCode: exitCode)
}

private let accessibilityHint =
    "Open System Settings > Privacy & Security > Accessibility and enable your terminal or phone-cli, then retry."
private let screenRecordingHint =
    "Open System Settings > Privacy & Security > Screen & System Audio Recording and enable your terminal or phone-cli, then retry."

private func requireAccessibility() {
    if !AXIsProcessTrusted() {
        emitError(
            code: "accessibility_denied",
            message: "macOS Accessibility permission is not granted for this process",
            hint: accessibilityHint
        )
    }
}

private func currentArch() -> String {
    #if arch(arm64)
    return "arm64"
    #elseif arch(x86_64)
    return "x86_64"
    #else
    return "unknown"
    #endif
}

private func mainDisplayDimensions() -> (Int, Int) {
    let bounds = CGDisplayBounds(CGMainDisplayID())
    let width = max(1, Int(bounds.width.rounded()))
    let height = max(1, Int(bounds.height.rounded()))
    return (width, height)
}

private func handleDoctor() -> Never {
    let axTrusted = AXIsProcessTrusted()
    let screenGranted = CGPreflightScreenCaptureAccess()
    let frontApp = NSWorkspace.shared.frontmostApplication
    let (width, height) = mainDisplayDimensions()
    let osVer = ProcessInfo.processInfo.operatingSystemVersion
    let versionString = "\(osVer.majorVersion).\(osVer.minorVersion).\(osVer.patchVersion)"
    let hostName = Host.current().localizedName ?? ProcessInfo.processInfo.hostName

    var payload: [String: Any] = [
        "ok": true,
        "accessibilityTrusted": axTrusted,
        "screenRecordingGranted": screenGranted,
        "displayWidth": width,
        "displayHeight": height,
        "macosVersion": versionString,
        "hostName": hostName,
        "arch": currentArch(),
    ]
    if let bundleId = frontApp?.bundleIdentifier {
        payload["frontmostApp"] = bundleId
    }
    if let appName = frontApp?.localizedName {
        payload["frontmostAppName"] = appName
    }
    if !axTrusted {
        payload["accessibilityHint"] = accessibilityHint
    }
    if !screenGranted {
        payload["screenRecordingHint"] = screenRecordingHint
    }
    emitJSON(payload)
}

private struct AXElementKey: Hashable {
    let element: AXUIElement

    static func == (lhs: AXElementKey, rhs: AXElementKey) -> Bool {
        CFEqual(lhs.element, rhs.element)
    }

    func hash(into hasher: inout Hasher) {
        hasher.combine(CFHash(element))
    }
}

private func axCopyAttribute(_ el: AXUIElement, _ attr: String) -> CFTypeRef? {
    var value: CFTypeRef?
    let err = AXUIElementCopyAttributeValue(el, attr as CFString, &value)
    guard err == .success else { return nil }
    return value
}

private func axString(_ el: AXUIElement, _ attr: String) -> String? {
    guard let raw = axCopyAttribute(el, attr) else { return nil }
    if let s = raw as? String {
        let trimmed = s.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return nil }
        if trimmed.count > 512 {
            return String(trimmed.prefix(512))
        }
        return trimmed
    }
    return nil
}

private func axValueString(_ el: AXUIElement) -> String? {
    guard let raw = axCopyAttribute(el, kAXValueAttribute as String) else { return nil }
    if let s = raw as? String {
        let trimmed = s.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return nil }
        if trimmed.count > 512 {
            return String(trimmed.prefix(512))
        }
        return trimmed
    }
    if let num = raw as? NSNumber {
        return num.stringValue
    }
    return nil
}

private func axBool(_ el: AXUIElement, _ attr: String) -> Bool? {
    guard let raw = axCopyAttribute(el, attr) else { return nil }
    if let b = raw as? Bool {
        return b
    }
    if let num = raw as? NSNumber {
        return num.boolValue
    }
    return nil
}

private func axDouble(_ el: AXUIElement, _ attr: String) -> Double? {
    guard let raw = axCopyAttribute(el, attr) else { return nil }
    if let num = raw as? NSNumber {
        let d = num.doubleValue
        return d.isFinite ? d : nil
    }
    return nil
}

private func axPoint(_ el: AXUIElement, _ attr: String) -> CGPoint? {
    guard let raw = axCopyAttribute(el, attr),
          CFGetTypeID(raw) == AXValueGetTypeID() else { return nil }
    let axVal = unsafeBitCast(raw, to: AXValue.self)
    var pt = CGPoint.zero
    guard AXValueGetValue(axVal, .cgPoint, &pt) else { return nil }
    return pt
}

private func axSize(_ el: AXUIElement, _ attr: String) -> CGSize? {
    guard let raw = axCopyAttribute(el, attr),
          CFGetTypeID(raw) == AXValueGetTypeID() else { return nil }
    let axVal = unsafeBitCast(raw, to: AXValue.self)
    var sz = CGSize.zero
    guard AXValueGetValue(axVal, .cgSize, &sz) else { return nil }
    return sz
}

private func axElement(_ el: AXUIElement, _ attr: String) -> AXUIElement? {
    guard let raw = axCopyAttribute(el, attr),
          CFGetTypeID(raw) == AXUIElementGetTypeID() else { return nil }
    return unsafeBitCast(raw, to: AXUIElement.self)
}

private func axElementArray(_ el: AXUIElement, _ attr: String) -> [AXUIElement] {
    guard let raw = axCopyAttribute(el, attr),
          let arr = raw as? [AXUIElement] else { return [] }
    return arr
}

private func axActions(_ el: AXUIElement) -> [String] {
    var names: CFArray?
    let err = AXUIElementCopyActionNames(el, &names)
    guard err == .success, let arr = names as? [String] else { return [] }
    return arr
}

private let editableOrInteractiveRoles: Set<String> = [
    "AXButton",
    "AXPopUpButton",
    "AXMenuButton",
    "AXCheckBox",
    "AXRadioButton",
    "AXSwitch",
    "AXSlider",
    "AXTextField",
    "AXTextArea",
    "AXSearchField",
    "AXComboBox",
    "AXLink",
    "AXTab",
    "AXMenuItem",
    "AXMenuBarItem",
    "AXDisclosureTriangle",
    "AXIncrementor",
    "AXSegmentedControl",
    "AXColorWell",
]

private let actionableNames: Set<String> = [
    "AXPress",
    "AXConfirm",
    "AXShowMenu",
    "AXPick",
    "AXIncrement",
    "AXDecrement",
    "AXOpen",
]

private func handleSnapshot(req: [String: Any]) -> Never {
    requireAccessibility()

    let maxDepth = min(max((req["maxDepth"] as? Int) ?? 16, 1), 32)
    let maxNodes = min(max((req["maxNodes"] as? Int) ?? 2000, 1), 4000)

    guard let frontApp = NSWorkspace.shared.frontmostApplication else {
        emitError(code: "no_frontmost_app", message: "no frontmost macOS application found")
    }

    let pid = frontApp.processIdentifier
    let appBundle = frontApp.bundleIdentifier ?? frontApp.localizedName ?? "macos"
    let appName = frontApp.localizedName ?? appBundle
    let (displayWidth, displayHeight) = mainDisplayDimensions()

    let appEl = AXUIElementCreateApplication(pid)
    AXUIElementSetMessagingTimeout(appEl, 1.0)

    var roots: [(AXUIElement, Int)] = []
    if let focusedWindow = axElement(appEl, kAXFocusedWindowAttribute as String) {
        roots.append((focusedWindow, maxDepth))
    } else if let mainWindow = axElement(appEl, kAXMainWindowAttribute as String) {
        roots.append((mainWindow, maxDepth))
    } else {
        let windows = axElementArray(appEl, kAXWindowsAttribute as String)
        for win in windows.prefix(4) {
            roots.append((win, maxDepth))
        }
    }

    if let menuBar = axElement(appEl, kAXMenuBarAttribute as String) {
        roots.append((menuBar, min(maxDepth, 4)))
    }

    if roots.isEmpty {
        roots.append((appEl, min(maxDepth, 6)))
    }

    var visited = Set<AXElementKey>()
    var visitedCount = 0
    var elements: [[String: Any]] = []
    let deadline = Date().addingTimeInterval(3.0)

    func walk(_ el: AXUIElement, depth: Int, depthCap: Int) {
        if visitedCount >= maxNodes || depth > depthCap || Date() > deadline {
            return
        }
        let key = AXElementKey(element: el)
        if !visited.insert(key).inserted {
            return
        }
        visitedCount += 1

        let role = axString(el, kAXRoleAttribute as String) ?? "AXUnknown"
        let subrole = axString(el, kAXSubroleAttribute as String)
        let title = axString(el, kAXTitleAttribute as String)
        let desc = axString(el, kAXDescriptionAttribute as String)
        let identifier = axString(el, kAXIdentifierAttribute as String)
        let value = axValueString(el)
        let placeholder = axString(el, "AXPlaceholderValue")
        let enabled = axBool(el, kAXEnabledAttribute as String) ?? true
        let focused = axBool(el, kAXFocusedAttribute as String) ?? false
        let selected = axBool(el, kAXSelectedAttribute as String) ?? false
        let actions = axActions(el)

        let hasActionableVerb = actions.contains { actionableNames.contains($0) }
        let isRoleInteractive = editableOrInteractiveRoles.contains(role)
        let actionable = enabled && (hasActionableVerb || isRoleInteractive)

        var checked: Bool? = nil
        if role == "AXCheckBox" || role == "AXSwitch" || role == "AXRadioButton" {
            if let numVal = axDouble(el, kAXValueAttribute as String) {
                checked = numVal != 0.0
            }
        }

        var rangeDict: [String: Any]? = nil
        if role == "AXSlider" || role == "AXProgressIndicator" || role == "AXIncrementor" {
            if let minV = axDouble(el, kAXMinValueAttribute as String),
               let maxV = axDouble(el, kAXMaxValueAttribute as String),
               maxV > minV {
                let curV = axDouble(el, kAXValueAttribute as String) ?? minV
                rangeDict = ["min": minV, "max": maxV, "current": curV]
            }
        }

        if let pos = axPoint(el, kAXPositionAttribute as String),
           let sz = axSize(el, kAXSizeAttribute as String),
           pos.x.isFinite, pos.y.isFinite, sz.width.isFinite, sz.height.isFinite {
            let x = Int(pos.x.rounded())
            let y = Int(pos.y.rounded())
            let w = Int(sz.width.rounded())
            let h = Int(sz.height.rounded())

            let clippedX = max(x, 0)
            let clippedY = max(y, 0)
            let clippedRight = displayWidth > 0 ? min(x + w, displayWidth) : (x + w)
            let clippedBottom = displayHeight > 0 ? min(y + h, displayHeight) : (y + h)
            let clippedW = clippedRight - clippedX
            let clippedH = clippedBottom - clippedY

            let hasLabel = title != nil || desc != nil || identifier != nil || value != nil || placeholder != nil
            let isContainerRole = role == "AXWindow" || role == "AXApplication" || role == "AXGroup"
                || role == "AXScrollArea" || role == "AXSplitGroup" || role == "AXLayoutArea"
                || role == "AXToolbar" || role == "AXMenuBar" || role == "AXWebArea"

            if clippedW > 0 && clippedH > 0 && (actionable || focused || selected || checked != nil || rangeDict != nil || (hasLabel && !isContainerRole)) {
                var item: [String: Any] = [
                    "role": role,
                    "frame": [clippedX, clippedY, clippedW, clippedH],
                    "enabled": enabled,
                    "focused": focused,
                    "selected": selected,
                    "actionable": actionable,
                ]
                if let subrole = subrole { item["subrole"] = subrole }
                if let title = title { item["title"] = title }
                if let desc = desc { item["description"] = desc }
                if let identifier = identifier { item["identifier"] = identifier }
                if let value = value { item["value"] = value }
                if let placeholder = placeholder { item["placeholder"] = placeholder }
                if let checked = checked { item["checked"] = checked }
                if let rangeDict = rangeDict { item["range"] = rangeDict }
                if !actions.isEmpty { item["actions"] = actions }
                elements.append(item)
            }
        }

        if depth >= depthCap || visitedCount >= maxNodes {
            return
        }

        var children = axElementArray(el, kAXVisibleChildrenAttribute as String)
        if children.isEmpty {
            children = axElementArray(el, kAXChildrenAttribute as String)
        }
        for child in children {
            if visitedCount >= maxNodes || Date() > deadline {
                break
            }
            walk(child, depth: depth + 1, depthCap: depthCap)
        }
    }

    for (root, cap) in roots {
        if visitedCount >= maxNodes || Date() > deadline {
            break
        }
        walk(root, depth: 0, depthCap: cap)
    }

    emitJSON([
        "ok": true,
        "app": appBundle,
        "appName": appName,
        "width": displayWidth,
        "height": displayHeight,
        "visitedNodes": visitedCount,
        "elements": elements,
    ])
}

private func doubleField(_ req: [String: Any], _ key: String) -> Double? {
    if let d = req[key] as? Double { return d }
    if let i = req[key] as? Int { return Double(i) }
    if let n = req[key] as? NSNumber { return n.doubleValue }
    return nil
}

private func intField(_ req: [String: Any], _ key: String) -> Int? {
    if let i = req[key] as? Int { return i }
    if let d = req[key] as? Double { return Int(d.rounded()) }
    if let n = req[key] as? NSNumber { return n.intValue }
    return nil
}

private func postMouseEvent(_ type: CGEventType, at point: CGPoint, button: CGMouseButton = .left) {
    if let ev = CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: point, mouseButton: button) {
        ev.post(tap: .cghidEventTap)
    }
}

private func handleTap(req: [String: Any], isLong: Bool) -> Never {
    requireAccessibility()
    guard let x = doubleField(req, "x"), let y = doubleField(req, "y") else {
        emitError(code: "bad_request", message: "tap requires numeric x and y")
    }
    let durationMs: Int
    if isLong {
        durationMs = min(max(intField(req, "durationMs") ?? 600, 50), 10_000)
    } else {
        durationMs = min(max(intField(req, "durationMs") ?? 25, 10), 500)
    }

    let point = CGPoint(x: x, y: y)
    postMouseEvent(.mouseMoved, at: point)
    usleep(10_000)
    postMouseEvent(.leftMouseDown, at: point)
    usleep(UInt32(durationMs) * 1000)
    postMouseEvent(.leftMouseUp, at: point)

    emitJSON([
        "ok": true,
        "action": isLong ? "long_tap" : "tap",
        "x": Int(x.rounded()),
        "y": Int(y.rounded()),
        "durationMs": durationMs,
    ])
}

private func handleSwipe(req: [String: Any]) -> Never {
    requireAccessibility()
    guard let x1 = doubleField(req, "x1"),
          let y1 = doubleField(req, "y1"),
          let x2 = doubleField(req, "x2"),
          let y2 = doubleField(req, "y2") else {
        emitError(code: "bad_request", message: "swipe requires numeric x1, y1, x2, y2")
    }
    let durationMs = min(max(intField(req, "durationMs") ?? 300, 30), 10_000)
    let start = CGPoint(x: x1, y: y1)
    let end = CGPoint(x: x2, y: y2)

    let steps = min(max(durationMs / 16, 4), 60)
    let stepSleepUs = UInt32(max(5_000, (durationMs * 1000) / steps))

    postMouseEvent(.mouseMoved, at: start)
    usleep(10_000)
    postMouseEvent(.leftMouseDown, at: start)
    for i in 1...steps {
        let t = Double(i) / Double(steps)
        let cur = CGPoint(
            x: start.x + (end.x - start.x) * t,
            y: start.y + (end.y - start.y) * t
        )
        postMouseEvent(.leftMouseDragged, at: cur)
        usleep(stepSleepUs)
    }
    postMouseEvent(.leftMouseUp, at: end)

    emitJSON([
        "ok": true,
        "action": "swipe",
        "durationMs": durationMs,
    ])
}

private func handleScroll(req: [String: Any]) -> Never {
    requireAccessibility()
    let (w, h) = mainDisplayDimensions()
    let x = doubleField(req, "x") ?? Double(w / 2)
    let y = doubleField(req, "y") ?? Double(h / 2)
    let dx = intField(req, "dx") ?? 0
    let dy = intField(req, "dy") ?? 0
    if dx == 0 && dy == 0 {
        emitError(code: "bad_request", message: "scroll requires non-zero dx or dy")
    }

    let point = CGPoint(x: x, y: y)
    postMouseEvent(.mouseMoved, at: point)
    usleep(10_000)

    let steps = 5
    var remX = dx
    var remY = dy
    for i in 0..<steps {
        let left = steps - i
        let stepX = remX / left
        let stepY = remY / left
        remX -= stepX
        remY -= stepY
        if stepX != 0 || stepY != 0 {
            if let ev = CGEvent(
                scrollWheelEvent2Source: nil,
                units: .pixel,
                wheelCount: 2,
                wheel1: Int32(stepY),
                wheel2: Int32(stepX),
                wheel3: 0
            ) {
                ev.post(tap: .cghidEventTap)
            }
            usleep(16_000)
        }
    }

    emitJSON([
        "ok": true,
        "action": "scroll",
        "x": Int(x.rounded()),
        "y": Int(y.rounded()),
        "dx": dx,
        "dy": dy,
    ])
}

private func virtualKeyCode(for key: String) -> CGKeyCode? {
    switch key {
    case "return", "enter": return 36
    case "tab": return 48
    case "space": return 49
    case "backspace", "delete", "del": return 51
    case "escape", "esc": return 53
    case "forward_delete", "forwarddelete": return 117
    case "left", "arrow_left", "arrow-left": return 123
    case "right", "arrow_right", "arrow-right": return 124
    case "down", "arrow_down", "arrow-down": return 125
    case "up", "arrow_up", "arrow-up": return 126
    case "home": return 115
    case "end": return 119
    case "pageup", "page_up", "page-up": return 116
    case "pagedown", "page_down", "page-down": return 121
    case "f1": return 122
    case "f2": return 120
    case "f3": return 99
    case "f4": return 118
    case "f5": return 96
    case "f6": return 97
    case "f7": return 98
    case "f8": return 100
    case "f9": return 101
    case "f10": return 109
    case "f11": return 103
    case "f12": return 111
    case "a": return 0
    case "s": return 1
    case "d": return 2
    case "f": return 3
    case "h": return 4
    case "g": return 5
    case "z": return 6
    case "x": return 7
    case "c": return 8
    case "v": return 9
    case "b": return 11
    case "q": return 12
    case "w": return 13
    case "e": return 14
    case "r": return 15
    case "y": return 16
    case "t": return 17
    case "1": return 18
    case "2": return 19
    case "3": return 20
    case "4": return 21
    case "6": return 22
    case "5": return 23
    case "=": return 24
    case "9": return 25
    case "7": return 26
    case "-": return 27
    case "8": return 28
    case "0": return 29
    case "]": return 30
    case "o": return 31
    case "u": return 32
    case "[": return 33
    case "i": return 34
    case "p": return 35
    case "l": return 37
    case "j": return 38
    case "'": return 39
    case "k": return 40
    case ";": return 41
    case "\\": return 42
    case ",": return 43
    case "/": return 44
    case "n": return 45
    case "m": return 46
    case ".": return 47
    case "`": return 50
    default: return nil
    }
}

private func postKeyChord(code: CGKeyCode, flags: CGEventFlags) {
    if let down = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: true) {
        down.flags = flags
        down.post(tap: .cghidEventTap)
    }
    usleep(12_000)
    if let up = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false) {
        up.flags = flags
        up.post(tap: .cghidEventTap)
    }
}

private func handlePress(req: [String: Any]) -> Never {
    requireAccessibility()
    guard let rawKey = (req["key"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
          !rawKey.isEmpty else {
        emitError(code: "bad_request", message: "press requires a non-empty key")
    }

    var flags: CGEventFlags = []
    var baseKey = rawKey.lowercased()

    if let mods = req["modifiers"] as? [String] {
        for m in mods {
            switch m.lowercased() {
            case "cmd", "command", "meta", "super": flags.insert(.maskCommand)
            case "ctrl", "control": flags.insert(.maskControl)
            case "alt", "opt", "option": flags.insert(.maskAlternate)
            case "shift": flags.insert(.maskShift)
            default:
                emitError(code: "bad_request", message: "unknown modifier \"\(m)\"")
            }
        }
    } else if baseKey.contains("+") {
        let parts = baseKey.split(separator: "+", omittingEmptySubsequences: false).map(String.init)
        guard parts.count >= 2 else {
            emitError(code: "bad_request", message: "invalid key chord \"\(rawKey)\"")
        }
        for m in parts.dropLast() {
            switch m {
            case "cmd", "command", "meta", "super": flags.insert(.maskCommand)
            case "ctrl", "control": flags.insert(.maskControl)
            case "alt", "opt", "option": flags.insert(.maskAlternate)
            case "shift": flags.insert(.maskShift)
            default:
                emitError(code: "bad_request", message: "unknown modifier \"\(m)\" in chord \"\(rawKey)\"")
            }
        }
        baseKey = parts.last ?? ""
    }

    guard let code = virtualKeyCode(for: baseKey) else {
        emitError(code: "bad_request", message: "unsupported macOS key \"\(rawKey)\"")
    }

    postKeyChord(code: code, flags: flags)
    emitJSON([
        "ok": true,
        "action": "press",
        "key": rawKey,
    ])
}

private func postUnicodeChunk(_ units: [UniChar]) {
    guard !units.isEmpty else { return }
    var buf = units
    if let down = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: true) {
        down.keyboardSetUnicodeString(stringLength: buf.count, unicodeString: &buf)
        down.post(tap: .cghidEventTap)
    }
    usleep(6_000)
    if let up = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: false) {
        up.keyboardSetUnicodeString(stringLength: buf.count, unicodeString: &buf)
        up.post(tap: .cghidEventTap)
    }
    usleep(6_000)
}

private func handleType(req: [String: Any]) -> Never {
    requireAccessibility()
    guard let text = req["text"] as? String else {
        emitError(code: "bad_request", message: "type requires a text string")
    }
    let clear = (req["clear"] as? Bool) ?? false

    if clear {
        postKeyChord(code: 0, flags: .maskCommand) // Cmd+A
        usleep(30_000)
        postKeyChord(code: 51, flags: []) // Backspace
        usleep(30_000)
    }

    let units = Array(text.utf16)
    var chunk: [UniChar] = []
    chunk.reserveCapacity(16)

    func flushChunk() {
        if !chunk.isEmpty {
            postUnicodeChunk(chunk)
            chunk.removeAll(keepingCapacity: true)
        }
    }

    var idx = 0
    while idx < units.count {
        let u = units[idx]
        if u == 0x000A {
            flushChunk()
            postKeyChord(code: 36, flags: [])
            idx += 1
            continue
        }
        if u == 0x0009 {
            flushChunk()
            postKeyChord(code: 48, flags: [])
            idx += 1
            continue
        }
        let isHighSurrogate = u >= 0xD800 && u <= 0xDBFF
        if isHighSurrogate && idx + 1 < units.count {
            if chunk.count + 2 > 16 {
                flushChunk()
            }
            chunk.append(u)
            chunk.append(units[idx + 1])
            idx += 2
        } else {
            if chunk.count + 1 > 16 {
                flushChunk()
            }
            chunk.append(u)
            idx += 1
        }
    }
    flushChunk()

    emitJSON([
        "ok": true,
        "action": "type",
        "clear": clear,
        "utf16Length": units.count,
    ])
}

private func isURLTarget(_ target: String) -> Bool {
    guard let colonIdx = target.firstIndex(of: ":") else { return false }
    let scheme = String(target[..<colonIdx])
    let rest = String(target[target.index(after: colonIdx)...])
    if scheme.isEmpty || rest.isEmpty { return false }
    let validScheme = scheme.unicodeScalars.enumerated().allSatisfy { idx, scalar in
        if idx == 0 {
            return (scalar >= "a" && scalar <= "z") || (scalar >= "A" && scalar <= "Z")
        }
        return (scalar >= "a" && scalar <= "z")
            || (scalar >= "A" && scalar <= "Z")
            || (scalar >= "0" && scalar <= "9")
            || scalar == "+" || scalar == "-" || scalar == "."
    }
    return validScheme && (rest.hasPrefix("//") || scheme == "mailto" || scheme == "tel")
}

private final class LaunchErrorBox: @unchecked Sendable {
    var error: Error?
}

private func handleOpen(req: [String: Any]) -> Never {
    guard let rawTarget = (req["target"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
          !rawTarget.isEmpty else {
        emitError(code: "bad_request", message: "open requires a non-empty target")
    }

    if isURLTarget(rawTarget) {
        guard let url = URL(string: rawTarget) else {
            emitError(code: "bad_request", message: "invalid URL \"\(rawTarget)\"")
        }
        if NSWorkspace.shared.open(url) {
            emitJSON(["ok": true, "action": "open", "target": rawTarget, "kind": "url"])
        } else {
            emitError(code: "open_failed", message: "failed to open URL \"\(rawTarget)\"")
        }
    }

    if let appURL = NSWorkspace.shared.urlForApplication(withBundleIdentifier: rawTarget) {
        let config = NSWorkspace.OpenConfiguration()
        config.activates = true
        let sem = DispatchSemaphore(value: 0)
        let box = LaunchErrorBox()
        NSWorkspace.shared.openApplication(at: appURL, configuration: config) { _, err in
            box.error = err
            sem.signal()
        }
        let waitRes = sem.wait(timeout: .now() + .seconds(5))
        if waitRes == .timedOut {
            emitError(code: "open_timeout", message: "timed out launching \"\(rawTarget)\"")
        }
        if let err = box.error {
            emitError(code: "open_failed", message: "failed to launch \"\(rawTarget)\": \(err.localizedDescription)")
        }
        emitJSON(["ok": true, "action": "open", "target": rawTarget, "kind": "bundle"])
    }

    if rawTarget.hasPrefix("-") {
        emitError(code: "bad_request", message: "refusing application name starting with '-': \"\(rawTarget)\"")
    }

    let proc = Process()
    proc.executableURL = URL(fileURLWithPath: "/usr/bin/open")
    proc.arguments = ["-a", rawTarget]
    let errPipe = Pipe()
    proc.standardError = errPipe
    proc.standardOutput = Pipe()
    do {
        try proc.run()
        proc.waitUntilExit()
    } catch {
        emitError(code: "open_failed", message: "failed to invoke /usr/bin/open: \(error.localizedDescription)")
    }
    if proc.terminationStatus != 0 {
        let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
        let errMsg = String(data: errData, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? "unknown error"
        emitError(code: "open_failed", message: "failed to open application \"\(rawTarget)\": \(errMsg)")
    }

    emitJSON(["ok": true, "action": "open", "target": rawTarget, "kind": "app"])
}

private func terminateAndReap(_ proc: Process) {
    if proc.isRunning {
        proc.terminate()
        let deadline = Date().addingTimeInterval(0.25)
        while proc.isRunning && Date() < deadline {
            usleep(10_000)
        }
        if proc.isRunning {
            kill(proc.processIdentifier, SIGKILL)
        }
    }
    proc.waitUntilExit()
}

private func handleScreenshot(req: [String: Any]) -> Never {
    if !CGPreflightScreenCaptureAccess() {
        emitError(
            code: "screen_recording_denied",
            message: "macOS Screen Recording permission is not granted for this process",
            hint: screenRecordingHint
        )
    }

    guard let outPath = (req["outputPath"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
          !outPath.isEmpty,
          outPath.hasPrefix("/") else {
        emitError(code: "bad_request", message: "screenshot requires an absolute outputPath owned by caller", exitCode: 2)
    }

    let rawTimeoutMs = (req["timeoutMs"] as? NSNumber)?.intValue ?? 12_000
    let timeoutMs = max(1_000, min(30_000, rawTimeoutMs))

    let fd = open(outPath, O_CREAT | O_EXCL | O_RDWR | O_NOFOLLOW, 0o600)
    if fd < 0 {
        emitError(code: "io_error", message: "failed to allocate private screenshot temp file")
    }
    close(fd)

    let proc = Process()
    proc.executableURL = URL(fileURLWithPath: "/usr/sbin/screencapture")
    proc.arguments = ["-x", "-m", "-t", "png", outPath]
    let errPipe = Pipe()
    proc.standardInput = FileHandle.nullDevice
    proc.standardOutput = FileHandle.nullDevice
    proc.standardError = errPipe

    let doneSem = DispatchSemaphore(value: 0)
    proc.terminationHandler = { _ in
        doneSem.signal()
    }

    let signalQueue = DispatchQueue(label: "phone.macos.screenshot.signals")
    signal(SIGTERM, SIG_IGN)
    signal(SIGINT, SIG_IGN)
    let termSource = DispatchSource.makeSignalSource(signal: SIGTERM, queue: signalQueue)
    termSource.setEventHandler {
        terminateAndReap(proc)
        try? errPipe.fileHandleForReading.close()
        _exit(143)
    }
    let intSource = DispatchSource.makeSignalSource(signal: SIGINT, queue: signalQueue)
    intSource.setEventHandler {
        terminateAndReap(proc)
        try? errPipe.fileHandleForReading.close()
        _exit(130)
    }
    termSource.resume()
    intSource.resume()

    do {
        try proc.run()
        try? errPipe.fileHandleForWriting.close()
    } catch {
        termSource.cancel()
        intSource.cancel()
        try? errPipe.fileHandleForReading.close()
        emitError(code: "screenshot_error", message: "failed to run /usr/sbin/screencapture: \(error.localizedDescription)")
    }

    let waitResult = doneSem.wait(timeout: .now() + .milliseconds(timeoutMs))
    termSource.cancel()
    intSource.cancel()
    if waitResult == .timedOut {
        terminateAndReap(proc)
        try? errPipe.fileHandleForReading.close()
        emitError(
            code: "timeout",
            message: "screencapture timed out after \(timeoutMs)ms",
            hint: screenRecordingHint
        )
    }

    let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
    try? errPipe.fileHandleForReading.close()
    if proc.terminationStatus != 0 {
        let errMsg = String(data: errData, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? "screencapture failed"
        emitError(code: "screenshot_error", message: "screencapture exited \(proc.terminationStatus): \(errMsg)", hint: screenRecordingHint)
    }

    var st = stat()
    if lstat(outPath, &st) != 0 || (st.st_mode & S_IFMT) != S_IFREG || st.st_size < 24 {
        emitError(code: "unsafe_path", message: "screenshot output is not a valid regular file")
    }

    emitJSON([
        "ok": true,
        "bytes": Int(st.st_size),
        "path": outPath,
    ])
}

let inputData = FileHandle.standardInput.readDataToEndOfFile()
guard !inputData.isEmpty else {
    emitError(code: "bad_request", message: "expected JSON command payload on stdin", exitCode: 2)
}
guard let rawObj = try? JSONSerialization.jsonObject(with: inputData, options: []),
      let req = rawObj as? [String: Any],
      let cmd = req["cmd"] as? String else {
    emitError(code: "bad_request", message: "invalid JSON command payload on stdin", exitCode: 2)
}

switch cmd {
case "doctor":
    handleDoctor()
case "snapshot":
    handleSnapshot(req: req)
case "tap":
    handleTap(req: req, isLong: false)
case "long_tap":
    handleTap(req: req, isLong: true)
case "swipe", "drag":
    handleSwipe(req: req)
case "scroll":
    handleScroll(req: req)
case "type":
    handleType(req: req)
case "press":
    handlePress(req: req)
case "open":
    handleOpen(req: req)
case "screenshot":
    handleScreenshot(req: req)
default:
    emitError(code: "bad_request", message: "unknown macos helper command \"\(cmd)\"", exitCode: 2)
}
