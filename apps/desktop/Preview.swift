import ImageIO
import SwiftUI

// No persistent thumbnail cache. Decode only visible, online assets after a fresh identity check.
private actor PreviewDecoder {
  static let shared = PreviewDecoder()
  func thumbnail(_ path: String) -> CGImage? {
    guard !Task.isCancelled,
      let source = CGImageSourceCreateWithURL(
        URL(fileURLWithPath: path) as CFURL,
        [kCGImageSourceShouldCache: false] as CFDictionary)
    else { return nil }
    return CGImageSourceCreateThumbnailAtIndex(
      source, 0,
      [
        kCGImageSourceCreateThumbnailFromImageAlways: true,
        kCGImageSourceCreateThumbnailWithTransform: true,
        kCGImageSourceThumbnailMaxPixelSize: 480,
        kCGImageSourceShouldCacheImmediately: true,
      ] as CFDictionary)
  }
}
final class Thumbnail: ObservableObject {
  @Published var image: CGImage?
}
struct AssetPreview: View {
  @EnvironmentObject var space: Space
  let asset: Asset
  var height: CGFloat
  @StateObject private var thumbnail = Thumbnail()
  var body: some View {
    ZStack {
      RoundedRectangle(cornerRadius: 10).fill(asset.color.opacity(0.09))
      if let image = thumbnail.image, asset.online {
        Image(decorative: image, scale: 2).resizable().scaledToFit()
      } else {
        Image(systemName: asset.symbol).font(.system(size: 40, weight: .light)).foregroundStyle(
          asset.color)
      }
    }.frame(height: height).clipShape(RoundedRectangle(cornerRadius: 10))
      .task(id: asset) {
        thumbnail.image = nil
        guard asset.kind == "图片", asset.online, asset.size > 0, asset.size <= 128 * 1024 * 1024
        else { return }
        let request: JSON = ["action": "original", "asset": asset.id, "filter": space.criteria]
        let path: String? = await withCheckedContinuation { continuation in
          space.engine.call(["request"], request) { result in
            let value = try? result.get() as? JSON
            continuation.resume(returning: value?["path"] as? String)
          }
        }
        if !Task.isCancelled, let path, let cg = await PreviewDecoder.shared.thumbnail(path),
          !Task.isCancelled
        {
          thumbnail.image = cg
        }
      }
  }
}
