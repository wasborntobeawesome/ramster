// Renders the ramster app icon (a memory chip whose face is a screen of
// falling green code, on a black rounded square) at every iconset size with
// CoreGraphics and CoreText. Usage:
//   swift packaging/make-icon.swift <out.iconset> [preview-512.png]
//   iconutil -c icns <out.iconset> -o packaging/ramster.icns
// `make icon` runs both steps. The rain is pseudo-random with fixed seeds, so
// every size and every run draws the same picture.

import AppKit

func rgb(_ hex: UInt32, _ a: CGFloat = 1) -> CGColor {
    CGColor(srgbRed: CGFloat((hex >> 16) & 0xff) / 255, green: CGFloat((hex >> 8) & 0xff) / 255,
            blue: CGFloat(hex & 0xff) / 255, alpha: a)
}
func rounded(_ r: CGRect, _ radius: CGFloat) -> CGPath {
    CGPath(roundedRect: r, cornerWidth: radius, cornerHeight: radius, transform: nil)
}
let space = CGColorSpace(name: CGColorSpace.sRGB)!
func grad(_ cs: [CGColor], _ locs: [CGFloat]) -> CGGradient {
    CGGradient(colorsSpace: space, colors: cs as CFArray, locations: locs)!
}
func vfill(_ ctx: CGContext, _ path: CGPath, _ rect: CGRect, _ top: CGColor, _ bottom: CGColor) {
    ctx.saveGState(); ctx.addPath(path); ctx.clip()
    ctx.drawLinearGradient(grad([bottom, top], [0, 1]), start: CGPoint(x: 0, y: rect.minY),
                           end: CGPoint(x: 0, y: rect.maxY), options: [])
    ctx.restoreGState()
}

let body = CGRect(x: 100, y: 100, width: 824, height: 824)
let bodyPath = rounded(body, 185)
let neon: UInt32 = 0x00FF6A, mint: UInt32 = 0xDDFFE9

struct Rng {
    var s: UInt64
    mutating func next() -> CGFloat { s ^= s << 13; s ^= s >> 7; s ^= s << 17; return CGFloat(s % 10_000) / 10_000 }
}
let glyphs = Array("01ﾗﾑｽﾀｰ7F3ｱｶｻﾀﾅﾊﾏﾔ0101ABCDE89ﾒﾓﾘﾊﾐﾋｰｳｼﾅﾓﾆｻﾜﾂｵﾘ")

var fontCache: [Int: (CTFont, CTFont)] = [:]
func fonts(_ size: CGFloat) -> (CTFont, CTFont) {
    let k = Int(size.rounded())
    if let f = fontCache[k] { return f }
    let f = (CTFontCreateWithName("Menlo-Bold" as CFString, CGFloat(k), nil),
             CTFontCreateWithName("HiraginoSans-W6" as CFString, CGFloat(k) * 0.92, nil))
    fontCache[k] = f
    return f
}

func glyph(_ ctx: CGContext, _ ch: Character, at p: CGPoint, size: CGFloat, color: CGColor, glow: CGFloat) {
    let (latin, kana) = fonts(size)
    let f = ch.unicodeScalars.first!.value > 0x7f ? kana : latin
    let line = CTLineCreateWithAttributedString(NSAttributedString(string: String(ch), attributes: [
        NSAttributedString.Key(kCTFontAttributeName as String): f,
        NSAttributedString.Key(kCTForegroundColorAttributeName as String): color]))
    ctx.saveGState()
    if glow > 0 { ctx.setShadow(offset: .zero, blur: glow, color: rgb(neon, 0.95)) }
    ctx.textMatrix = .identity
    ctx.textPosition = p
    CTLineDraw(line, ctx)
    ctx.restoreGState()
}

/// Background: near-black green with a soft radial glow in the middle.
func background(_ ctx: CGContext, glowAt c: CGPoint = CGPoint(x: 512, y: 470), glow: CGFloat = 0.28) {
    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: 0, height: -12), blur: 26, color: rgb(0, 0.5))
    ctx.addPath(bodyPath); ctx.setFillColor(rgb(0x010603)); ctx.fillPath()
    ctx.restoreGState()
    ctx.saveGState(); ctx.addPath(bodyPath); ctx.clip()
    ctx.setFillColor(rgb(0x010603)); ctx.fill(body)
    ctx.drawRadialGradient(grad([rgb(0x0B3A1C, glow * 3), rgb(0x010603, 0)], [0, 1]),
                           startCenter: c, startRadius: 0, endCenter: c, endRadius: 520, options: [])
    ctx.restoreGState()
}

/// Finish: scanlines, vignette, glassy edge highlight.
func finish(_ ctx: CGContext, small: Bool) {
    ctx.saveGState(); ctx.addPath(bodyPath); ctx.clip()
    if !small {
        ctx.setFillColor(rgb(0x000000, 0.18))
        var y = body.minY
        while y < body.maxY { ctx.fill(CGRect(x: body.minX, y: y, width: body.width, height: 3)); y += 9 }
    }
    let c = CGPoint(x: 512, y: 512)
    ctx.drawRadialGradient(grad([rgb(0, 0), rgb(0, 0), rgb(0, 0.55)], [0, 0.62, 1]),
                           startCenter: c, startRadius: 0, endCenter: c, endRadius: 600, options: [])
    // Top sheen.
    ctx.drawLinearGradient(grad([rgb(0xFFFFFF, 0), rgb(0xFFFFFF, 0.07)], [0, 1]),
                           start: CGPoint(x: 0, y: 600), end: CGPoint(x: 0, y: body.maxY), options: [])
    ctx.restoreGState()
    // Rim light.
    ctx.saveGState()
    ctx.addPath(rounded(body.insetBy(dx: 3, dy: 3), 182))
    ctx.setLineWidth(small ? 14 : 6)
    ctx.setStrokeColor(rgb(0x7DFFB0, small ? 0.35 : 0.22))
    ctx.strokePath()
    ctx.restoreGState()
}

/// One layer of falling code inside `area`. Heads are at the bottom of each
/// trail (the code falls down): a white-hot glyph with bloom, then fading green.
func rainLayer(_ ctx: CGContext, area: CGRect, size: CGFloat, alpha: CGFloat, seed: UInt64,
               density: CGFloat = 1, heads: Bool = true, scale: ((CGPoint) -> (CGPoint, CGFloat))? = nil) {
    var r = Rng(s: seed)
    let step = size * 1.12, colW = size * 0.95 / density
    var x = area.minX + r.next() * colW
    while x < area.maxX {
        let head = area.minY - step * 2 + r.next() * (area.height + step * 4)
        let len = Int(4 + r.next() * 14)
        for k in 0..<len {
            let y = head + CGFloat(k) * step
            if y > area.maxY + step { break }
            let ch = glyphs[Int(r.next() * CGFloat(glyphs.count)) % glyphs.count]
            let t = CGFloat(k) / CGFloat(len)
            let a = alpha * (k == 0 ? 1 : max(0.06, 0.92 - 0.95 * t))
            var p = CGPoint(x: x, y: y), s = size
            if let f = scale { (p, s) = f(p); s *= size }
            let isHead = heads && k == 0
            let col = isHead ? rgb(mint, a) : (k == 1 ? rgb(0x8BFFB8, a) : rgb(neon, a))
            glyph(ctx, ch, at: p, size: s, color: col, glow: isHead ? s * 0.55 : (k < 3 ? s * 0.25 : 0))
        }
        x += colW * (0.85 + r.next() * 0.4)
    }
}

/// Simplified rain for 16-32 px: glowing streaks with bright heads.
func streaks(_ ctx: CGContext, area: CGRect, cols: Int, seed: UInt64, alpha: CGFloat = 1) {
    var r = Rng(s: seed)
    for i in 0..<cols {
        let x = area.minX + (CGFloat(i) + 0.5) * area.width / CGFloat(cols)
        let head = area.minY + r.next() * area.height * 0.6, len = area.height * (0.3 + r.next() * 0.45)
        let rect = CGRect(x: x - 24, y: head, width: 48, height: len)
        vfill(ctx, rounded(rect, 24), rect, rgb(neon, 0), rgb(neon, 0.9 * alpha))
        ctx.setFillColor(rgb(mint, alpha)); ctx.fillEllipse(in: CGRect(x: x - 26, y: head - 6, width: 52, height: 52))
    }
}


/// Draws in a 1024x1024 space (origin bottom-left): one big memory chip whose
/// face is a screen of falling green code. `small` (16/32 px) swaps the glyphs,
/// which turn into noise, for glowing streaks.
func draw(_ ctx: CGContext, small: Bool) {
    background(ctx, glow: 0.35)
    ctx.saveGState(); ctx.addPath(bodyPath); ctx.clip()
    if !small { rainLayer(ctx, area: body, size: 30, alpha: 0.22, seed: 13, density: 1.1, heads: false) }
    ctx.restoreGState()
    let s: CGFloat = small ? 460 : 470
    let chip = CGRect(x: 512 - s / 2, y: 512 - s / 2, width: s, height: s)
    // Pins on four sides.
    let pins = small ? 4 : 7, pl: CGFloat = small ? 70 : 64, pw = s / CGFloat(pins * 2 + 1)
    ctx.saveGState(); ctx.setShadow(offset: .zero, blur: small ? 8 : 22, color: rgb(neon, 0.8))
    for i in 0..<pins {
        let o = chip.minX + pw * CGFloat(2 * i + 1)
        let oy = chip.minY + pw * CGFloat(2 * i + 1)
        for p in [CGRect(x: o, y: chip.maxY - 10, width: pw, height: pl), CGRect(x: o, y: chip.minY - pl + 10, width: pw, height: pl),
                  CGRect(x: chip.minX - pl + 10, y: oy, width: pl, height: pw), CGRect(x: chip.maxX - 10, y: oy, width: pl, height: pw)] {
            ctx.addPath(rounded(p, 6)); ctx.setFillColor(rgb(0x2BE07C)); ctx.fillPath()
        }
    }
    ctx.restoreGState()
    let cp = rounded(chip, 46)
    ctx.saveGState(); ctx.setShadow(offset: CGSize(width: 0, height: -16), blur: 36, color: rgb(0, 0.85))
    ctx.addPath(cp); ctx.setFillColor(rgb(0x031008)); ctx.fillPath(); ctx.restoreGState()
    // Screen inset.
    let screen = chip.insetBy(dx: small ? 70 : 54, dy: small ? 70 : 54)
    let sp = rounded(screen, 24)
    ctx.saveGState(); ctx.addPath(sp); ctx.clip()
    ctx.setFillColor(rgb(0x000A04)); ctx.fill(screen)
    if small { streaks(ctx, area: screen, cols: 3, seed: 8) }
    else {
        rainLayer(ctx, area: screen, size: 24, alpha: 0.45, seed: 29, density: 1.2, heads: false)
        rainLayer(ctx, area: screen, size: 40, alpha: 1, seed: 17, density: 1.15)
    }
    ctx.drawLinearGradient(grad([rgb(0xFFFFFF, 0), rgb(0xFFFFFF, 0.10)], [0, 1]),
                           start: CGPoint(x: 0, y: screen.midY), end: CGPoint(x: 0, y: screen.maxY), options: [])
    ctx.restoreGState()
    ctx.addPath(sp); ctx.setStrokeColor(rgb(neon, 0.5)); ctx.setLineWidth(small ? 10 : 4); ctx.strokePath()
    ctx.saveGState(); ctx.setShadow(offset: .zero, blur: small ? 10 : 30, color: rgb(neon))
    ctx.addPath(cp); ctx.setStrokeColor(rgb(0x4DFF96)); ctx.setLineWidth(small ? 20 : 9); ctx.strokePath()
    ctx.restoreGState()
    if !small { ctx.setFillColor(rgb(neon, 0.9)); ctx.fillEllipse(in: CGRect(x: chip.minX + 22, y: chip.maxY - 46, width: 22, height: 22)) }
    finish(ctx, small: small)
}

func png(_ px: Int) -> Data {
    let ctx = CGContext(
        data: nil, width: px, height: px, bitsPerComponent: 8, bytesPerRow: 0,
        space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    ctx.interpolationQuality = .high
    ctx.scaleBy(x: CGFloat(px) / 1024, y: CGFloat(px) / 1024)
    draw(ctx, small: px <= 32)
    let rep = NSBitmapImageRep(cgImage: ctx.makeImage()!)
    return rep.representation(using: .png, properties: [:])!
}

let args = CommandLine.arguments
guard args.count >= 2 else {
    FileHandle.standardError.write("usage: make-icon.swift <out.iconset> [preview.png]\n".data(using: .utf8)!)
    exit(2)
}
let out = URL(fileURLWithPath: args[1])
try FileManager.default.createDirectory(at: out, withIntermediateDirectories: true)
for base in [16, 32, 128, 256, 512] {
    for scale in [1, 2] {
        let name = scale == 1 ? "icon_\(base)x\(base).png" : "icon_\(base)x\(base)@2x.png"
        try png(base * scale).write(to: out.appendingPathComponent(name))
    }
}
if args.count >= 3 {
    let preview = URL(fileURLWithPath: args[2])
    try FileManager.default.createDirectory(
        at: preview.deletingLastPathComponent(), withIntermediateDirectories: true)
    try png(512).write(to: preview)
}
print("wrote \(out.path)")
