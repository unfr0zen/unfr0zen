import SwiftUI

private func adaptive(_ day: UInt32, _ night: UInt32) -> Color {
  Color(
    UIColor { traits in
      let rgb = traits.userInterfaceStyle == .dark ? night : day
      return UIColor(
        red: CGFloat(rgb >> 16) / 255, green: CGFloat((rgb >> 8) & 255) / 255,
        blue: CGFloat(rgb & 255) / 255, alpha: 1)
    })
}

let sky = adaptive(0xe4f2ff, 0x021329)
let ink = adaptive(0x06183b, 0xf8faff)
let frost = adaptive(0xcbe2fa, 0x132b48)
let flame = adaptive(0xbf400b, 0xff921b)
let waterBlue = adaptive(0x0064c6, 0x35bbff)
let linkBlue = adaptive(0x0052ba, 0x84cdff)
let selection = LinearGradient(
  colors: [
    Color(red: 0.04, green: 0.47, blue: 0.9),
    Color(red: 0, green: 0.29, blue: 0.69),
  ], startPoint: .top, endPoint: .bottom)

extension View {
  func winterPanel<S: InsettableShape>(_ shape: S) -> some View {
    background(
      LinearGradient(
        colors: [adaptive(0xfafcff, 0x1b3555), adaptive(0xe9f3ff, 0x0b1c32)],
        startPoint: .topLeading, endPoint: .bottomTrailing), in: shape
    )
    .overlay(shape.strokeBorder(adaptive(0xffffff, 0x314965)))
    .shadow(color: Color.blue.opacity(0.06), radius: 8, y: 4)
  }
}
