#!/usr/bin/swift
import CoreImage
import Foundation

guard CommandLine.arguments.count == 3 else {
    FileHandle.standardError.write(Data("usage: make-icon.swift <source.png> <output.iconset>\n".utf8))
    exit(64)
}

let source = URL(fileURLWithPath: CommandLine.arguments[1])
let output = URL(fileURLWithPath: CommandLine.arguments[2], isDirectory: true)
guard let image = CIImage(contentsOf: source), image.extent.size == CGSize(width: 1024, height: 1024) else {
    FileHandle.standardError.write(Data("make-icon: expected a 1024 x 1024 PNG\n".utf8))
    exit(1)
}

let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!
let context = CIContext(options: [.workingColorSpace: colorSpace])
try FileManager.default.createDirectory(at: output, withIntermediateDirectories: true)
var rendered: [Int: URL] = [1024: source]
for size in [16, 32, 128, 256, 512] {
    for scale in [1, 2] {
        let pixels = size * scale
        let suffix = scale == 2 ? "@2x" : ""
        let destination = output.appendingPathComponent("icon_\(size)x\(size)\(suffix).png")
        if let existing = rendered[pixels] {
            try FileManager.default.copyItem(at: existing, to: destination)
        } else {
            let resized = image.applyingFilter("CILanczosScaleTransform", parameters: [
                kCIInputScaleKey: CGFloat(pixels) / image.extent.width,
                kCIInputAspectRatioKey: 1.0,
            ])
            try context.writePNGRepresentation(of: resized, to: destination, format: .RGBA8, colorSpace: colorSpace)
            rendered[pixels] = destination
        }
    }
}
