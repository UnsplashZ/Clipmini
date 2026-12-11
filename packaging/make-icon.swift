#!/usr/bin/swift
import AppKit
import Foundation

// Renders Clipmini's original stacked-history artwork on the macOS icon grid.
// The result is an .iconset ready for iconutil; no system symbol or external
// artwork is embedded in the application icon.

enum IconError: Error, CustomStringConvertible {
    case bitmap
    case context
    case gradient
    case png

    var description: String {
        switch self {
        case .bitmap: return "could not allocate icon bitmap"
        case .context: return "could not create icon drawing context"
        case .gradient: return "could not create icon gradient"
        case .png: return "could not encode icon PNG"
        }
    }
}

let variants: [(name: String, pixels: Int)] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
]

func renderIcon(pixels: Int) throws -> Data {
    guard let representation = NSBitmapImageRep(
        bitmapDataPlanes: nil,
        pixelsWide: pixels,
        pixelsHigh: pixels,
        bitsPerSample: 8,
        samplesPerPixel: 4,
        hasAlpha: true,
        isPlanar: false,
        colorSpaceName: .deviceRGB,
        bytesPerRow: 0,
        bitsPerPixel: 0
    ) else {
        throw IconError.bitmap
    }
    representation.size = NSSize(width: pixels, height: pixels)

    guard let context = NSGraphicsContext(bitmapImageRep: representation) else {
        throw IconError.context
    }
    let previous = NSGraphicsContext.current
    NSGraphicsContext.current = context
    defer { NSGraphicsContext.current = previous }

    context.imageInterpolation = .high
    context.cgContext.setShouldAntialias(true)
    let side = CGFloat(pixels)
    context.cgContext.clear(CGRect(x: 0, y: 0, width: side, height: side))

    // The artwork sits inside the standard macOS icon grid: 100 px of
    // transparent margin around an 824 px plate at the 1024 px master size.
    let inset = side * (100.0 / 1024.0)
    let plate = NSRect(x: 0, y: 0, width: side, height: side).insetBy(dx: inset, dy: inset)
    let radius = plate.width * (185.0 / 824.0)
    let platePath = NSBezierPath(roundedRect: plate, xRadius: radius, yRadius: radius)

    let shadow = NSShadow()
    shadow.shadowColor = NSColor.black.withAlphaComponent(0.28)
    shadow.shadowBlurRadius = side * 0.018
    shadow.shadowOffset = NSSize(width: 0, height: -side * 0.008)
    NSGraphicsContext.saveGraphicsState()
    shadow.set()
    NSColor.black.setFill()
    platePath.fill()
    NSGraphicsContext.restoreGraphicsState()

    let top = NSColor(srgbRed: 0.42, green: 0.67, blue: 1.0, alpha: 1.0)
    let bottom = NSColor(srgbRed: 0.11, green: 0.36, blue: 0.90, alpha: 1.0)
    guard let plateGradient = NSGradient(starting: top, ending: bottom) else {
        throw IconError.gradient
    }
    plateGradient.draw(in: platePath, angle: -90)

    guard let sheenGradient = NSGradient(
        starting: NSColor.white.withAlphaComponent(0.22),
        ending: NSColor.white.withAlphaComponent(0.0)
    ) else {
        throw IconError.gradient
    }
    NSGraphicsContext.saveGraphicsState()
    platePath.addClip()
    sheenGradient.draw(
        in: NSRect(x: plate.minX, y: plate.midY, width: plate.width, height: plate.height / 2),
        angle: -90
    )
    NSGraphicsContext.restoreGraphicsState()

    let unit = plate.width
    let back = NSRect(x: plate.minX + unit * 0.17, y: plate.minY + unit * 0.35,
                      width: unit * 0.55, height: unit * 0.43)
    let front = NSRect(x: plate.minX + unit * 0.28, y: plate.minY + unit * 0.22,
                       width: unit * 0.55, height: unit * 0.43)
    let cardRadius = unit * 0.065
    NSColor.white.withAlphaComponent(0.42).setFill()
    NSBezierPath(roundedRect: back, xRadius: cardRadius, yRadius: cardRadius).fill()
    NSColor.white.setFill()
    NSBezierPath(roundedRect: front, xRadius: cardRadius, yRadius: cardRadius).fill()

    bottom.withAlphaComponent(0.9).setFill()
    for (offset, width) in [(0.26, 0.37), (0.14, 0.25)] {
        let line = NSRect(x: front.minX + unit * 0.09, y: front.minY + unit * offset,
                          width: unit * width, height: unit * 0.045)
        NSBezierPath(roundedRect: line, xRadius: line.height / 2,
                     yRadius: line.height / 2).fill()
    }
    context.flushGraphics()

    guard let png = representation.representation(using: .png, properties: [:]) else {
        throw IconError.png
    }
    return png
}

do {
    guard CommandLine.arguments.count == 2 else {
        FileHandle.standardError.write(Data("usage: make-icon.swift <output.iconset>\n".utf8))
        exit(64)
    }
    let output = URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true)
    try FileManager.default.createDirectory(at: output, withIntermediateDirectories: true)
    for variant in variants {
        let data = try renderIcon(pixels: variant.pixels)
        try data.write(to: output.appendingPathComponent(variant.name))
    }
} catch {
    FileHandle.standardError.write(Data("make-icon: \(error)\n".utf8))
    exit(1)
}
