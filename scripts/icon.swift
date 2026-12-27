import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let output = URL(fileURLWithPath: CommandLine.arguments[1])
for size in [16, 32, 128, 256, 512] {
  for scale in [1, 2] {
    let n = size * scale
    let ctx = CGContext(
      data: nil, width: n, height: n, bitsPerComponent: 8, bytesPerRow: n * 4,
      space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    ctx.scaleBy(x: CGFloat(n) / 1024, y: CGFloat(n) / 1024)
    let box = CGPath(
      roundedRect: CGRect(x: 92, y: 92, width: 840, height: 840), cornerWidth: 193,
      cornerHeight: 193, transform: nil)
    ctx.addPath(box)
    ctx.clip()
    let colors = [
      CGColor(red: 0.06, green: 0.68, blue: 0.58, alpha: 1),
      CGColor(red: 0.015, green: 0.25, blue: 0.31, alpha: 1),
    ]
    ctx.drawLinearGradient(
      CGGradient(
        colorsSpace: CGColorSpaceCreateDeviceRGB(), colors: colors as CFArray, locations: [0, 1])!,
      start: CGPoint(x: 220, y: 930), end: CGPoint(x: 750, y: 90),
      options: [.drawsBeforeStartLocation, .drawsAfterEndLocation])
    for y in [380, 507, 634] {
      ctx.setFillColor(CGColor(red: 0.93, green: 1, blue: 0.99, alpha: y == 634 ? 1 : 0.78))
      ctx.setStrokeColor(CGColor(red: 0.02, green: 0.40, blue: 0.38, alpha: 1))
      ctx.setLineWidth(25)
      ctx.setLineJoin(.round)
      ctx.move(to: CGPoint(x: 200, y: y))
      ctx.addLine(to: CGPoint(x: 512, y: y + 165))
      ctx.addLine(to: CGPoint(x: 824, y: y))
      ctx.addLine(to: CGPoint(x: 512, y: y - 165))
      ctx.closePath()
      ctx.drawPath(using: .fillStroke)
    }
    let suffix = scale == 1 ? "" : "@2x"
    let url = output.appendingPathComponent("icon_\(size)x\(size)\(suffix).png")
    let dest = CGImageDestinationCreateWithURL(
      url as CFURL, UTType.png.identifier as CFString, 1, nil)!
    CGImageDestinationAddImage(dest, ctx.makeImage()!, nil)
    precondition(CGImageDestinationFinalize(dest))
  }
}

// Encode PNG representations directly for headless Command Line Tools builds.
func be(_ size: Int) -> Data {
  var number = UInt32(size).bigEndian
  return withUnsafeBytes(of: &number) { Data($0) }
}
var payload = Data()
for (key, stem) in [
  ("icp4", "16x16"), ("icp5", "32x32"), ("icp6", "32x32@2x"), ("ic07", "128x128"),
  ("ic08", "256x256"), ("ic09", "512x512"), ("ic10", "512x512@2x"), ("ic11", "16x16@2x"),
  ("ic12", "32x32@2x"), ("ic13", "128x128@2x"), ("ic14", "256x256@2x"),
] {
  let bytes = try Data(contentsOf: output.appendingPathComponent("icon_\(stem).png"))
  payload.append(Data(key.utf8) + be(bytes.count + 8) + bytes)
}
try (Data("icns".utf8) + be(payload.count + 8) + payload).write(
  to: URL(fileURLWithPath: CommandLine.arguments[2]))
