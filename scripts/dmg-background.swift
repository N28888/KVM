// Draws the installer window's background: swift dmg-background.swift <out.png> <scale>
import AppKit

let scale = Int(CommandLine.arguments[2])!
let (w, h) = (660, 400)
let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: w * scale, pixelsHigh: h * scale, bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
rep.size = NSSize(width: w, height: h)
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
// Top-left origin, like Finder's icon positions.
let flip = NSAffineTransform()
flip.translateX(by: 0, yBy: CGFloat(h))
flip.scaleX(by: 1, yBy: -1)
flip.concat()

let ink = NSColor(white: 0.11, alpha: 1)
NSGradient(starting: NSColor(white: 0.98, alpha: 1), ending: NSColor(white: 0.90, alpha: 1))!.draw(in: NSRect(x: 0, y: 0, width: w, height: h), angle: 90)

// Two screens, one behind each icon.
for x in [50.0, 390.0] {
    let screen = NSBezierPath(roundedRect: NSRect(x: x, y: 96, width: 220, height: 200), xRadius: 22, yRadius: 22)
    NSColor.white.setFill()
    screen.fill()
    ink.setStroke()
    screen.lineWidth = 5
    screen.stroke()
}

// The cursor on its way from one to the other.
for (i, x) in [286.0, 300.0, 314.0].enumerated() {
    ink.withAlphaComponent(0.2 + 0.2 * CGFloat(i)).setFill()
    NSBezierPath(ovalIn: NSRect(x: x - 3, y: 193, width: 6, height: 6)).fill()
}
let cursor = NSBezierPath()
for (i, p) in [(332.0, 172.0), (332.0, 218.0), (344.5, 206.5), (364.5, 204.5)].enumerated() {
    let p = NSPoint(x: p.0, y: p.1)
    if i == 0 { cursor.move(to: p) } else { cursor.line(to: p) }
}
cursor.close()
ink.setFill()
cursor.fill()

func text(_ s: String, _ size: CGFloat, _ weight: NSFont.Weight, _ alpha: CGFloat, y: CGFloat) {
    let a = NSAttributedString(string: s, attributes: [.font: NSFont.systemFont(ofSize: size, weight: weight), .foregroundColor: ink.withAlphaComponent(alpha)])
    // Text needs an unflipped context.
    NSGraphicsContext.saveGraphicsState()
    flip.concat()
    a.draw(at: NSPoint(x: (CGFloat(w) - a.size().width) / 2, y: CGFloat(h) - y - a.size().height))
    NSGraphicsContext.restoreGraphicsState()
}
text("把 KVM 拖到 Applications", 22, .semibold, 1, y: 36)
text("打开后按提示允许“辅助功能”，再和 Windows 配对", 13, .regular, 0.65, y: 332)

try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: CommandLine.arguments[1]))
