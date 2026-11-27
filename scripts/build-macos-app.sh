#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT_DIR="${1:-$ROOT}"
mkdir -p "$OUT_DIR"
APP="$OUT_DIR/Kiln.app"
MACOS="$APP/Contents/MacOS"
RES="$APP/Contents/Resources"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n 1)"
VERSION="${VERSION:-0.1.0}"

KILN_BIN="${KILN_BINARY:-}"
if [ -z "$KILN_BIN" ]; then
  echo "==> Building release kiln binary (v$VERSION)..."
  cargo build --release --manifest-path "$ROOT/Cargo.toml"
  KILN_BIN="$ROOT/target/release/kiln"
fi

echo "==> Assembling Kiln.app bundle v$VERSION with Fire icon..."
rm -rf "$APP"
mkdir -p "$MACOS" "$RES"

cp "$KILN_BIN" "$MACOS/kiln"
chmod +x "$MACOS/kiln"

MENUBAR_BIN="${KILN_MENUBAR_BINARY:-}"
if [ -n "$MENUBAR_BIN" ]; then
  echo "==> Copying prebuilt universal KilnMenuBar binary..."
  cp "$MENUBAR_BIN" "$MACOS/KilnMenuBar"
  chmod +x "$MACOS/KilnMenuBar"
else
  echo "==> Compiling native Swift macOS menu bar binary..."
  swiftc -O -framework Cocoa \
    "$ROOT/macos/KilnMenuBar.swift" \
    -o "$MACOS/KilnMenuBar"
fi

echo "==> Generating Retina Fire AppIcon.icns..."
ICONSET="$(mktemp -d)/AppIcon.iconset"
mkdir -p "$ICONSET"
swift - "$ICONSET" <<'SWIFT'
import Cocoa

let outDir = CommandLine.arguments[1]
let sizes: [(Int, String)] = [
    (16, "icon_16x16.png"), (32, "icon_16x16@2x.png"),
    (32, "icon_32x32.png"), (64, "icon_32x32@2x.png"),
    (128, "icon_128x128.png"), (256, "icon_128x128@2x.png"),
    (256, "icon_256x256.png"), (512, "icon_256x256@2x.png"),
    (512, "icon_512x512.png"), (1024, "icon_512x512@2x.png")
]

func renderIcon(px: Int) -> Data? {
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px,
        bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
        colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
    )!
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    let ctx = NSGraphicsContext.current!.cgContext
    let s = CGFloat(px) / 64.0
    ctx.translateBy(x: 0, y: CGFloat(px))
    ctx.scaleBy(x: s, y: -s)

    // Obsidian squircle badge
    let bg = CGPath(roundedRect: CGRect(x: 3, y: 3, width: 58, height: 58), cornerWidth: 14, cornerHeight: 14, transform: nil)
    ctx.addPath(bg)
    ctx.setFillColor(CGColor(srgbRed: 0.09, green: 0.07, blue: 0.06, alpha: 1.0))
    ctx.fillPath()
    ctx.addPath(bg)
    ctx.setStrokeColor(CGColor(srgbRed: 1.0, green: 0.42, blue: 0.17, alpha: 0.45))
    ctx.setLineWidth(1.5)
    ctx.strokePath()

    let cs = CGColorSpaceCreateDeviceRGB()
    // Outer flame
    let outer = CGMutablePath()
    outer.move(to: CGPoint(x: 33.5, y: 8.0))
    outer.addCurve(to: CGPoint(x: 47.0, y: 28.0), control1: CGPoint(x: 33.5, y: 8.0), control2: CGPoint(x: 44.5, y: 17.5))
    outer.addCurve(to: CGPoint(x: 46.0, y: 39.5), control1: CGPoint(x: 48.5, y: 34.0), control2: CGPoint(x: 46.0, y: 39.5))
    outer.addCurve(to: CGPoint(x: 48.5, y: 29.5), control1: CGPoint(x: 48.0, y: 36.5), control2: CGPoint(x: 49.0, y: 33.0))
    outer.addCurve(to: CGPoint(x: 50.0, y: 47.0), control1: CGPoint(x: 52.0, y: 34.0), control2: CGPoint(x: 53.0, y: 41.5))
    outer.addCurve(to: CGPoint(x: 32.0, y: 56.5), control1: CGPoint(x: 46.8, y: 53.5), control2: CGPoint(x: 40.0, y: 56.5))
    outer.addCurve(to: CGPoint(x: 14.0, y: 40.5), control1: CGPoint(x: 22.5, y: 56.5), control2: CGPoint(x: 15.0, y: 49.5))
    outer.addCurve(to: CGPoint(x: 21.5, y: 20.0), control1: CGPoint(x: 13.0, y: 31.5), control2: CGPoint(x: 19.0, y: 24.5))
    outer.addCurve(to: CGPoint(x: 25.0, y: 28.0), control1: CGPoint(x: 21.5, y: 24.0), control2: CGPoint(x: 23.2, y: 26.5))
    outer.addCurve(to: CGPoint(x: 33.5, y: 8.0), control1: CGPoint(x: 23.8, y: 20.5), control2: CGPoint(x: 27.5, y: 12.5))
    outer.closeSubpath()

    ctx.saveGState()
    ctx.addPath(outer)
    ctx.clip()
    let g1 = CGGradient(colorsSpace: cs, colors: [
        CGColor(srgbRed: 1.00, green: 0.85, blue: 0.40, alpha: 1.0),
        CGColor(srgbRed: 1.00, green: 0.42, blue: 0.17, alpha: 1.0),
        CGColor(srgbRed: 0.84, green: 0.16, blue: 0.16, alpha: 1.0)
    ] as CFArray, locations: nil)!
    ctx.drawLinearGradient(g1, start: CGPoint(x: 32, y: 8), end: CGPoint(x: 32, y: 56.5), options: [])
    ctx.restoreGState()

    // Inner flame
    let inner = CGMutablePath()
    inner.move(to: CGPoint(x: 32.0, y: 25.0))
    inner.addCurve(to: CGPoint(x: 39.5, y: 38.0), control1: CGPoint(x: 32.0, y: 25.0), control2: CGPoint(x: 38.5, y: 31.0))
    inner.addCurve(to: CGPoint(x: 32.0, y: 51.0), control1: CGPoint(x: 40.5, y: 44.5), control2: CGPoint(x: 37.2, y: 50.5))
    inner.addCurve(to: CGPoint(x: 23.0, y: 40.5), control1: CGPoint(x: 26.2, y: 51.5), control2: CGPoint(x: 22.5, y: 46.5))
    inner.addCurve(to: CGPoint(x: 27.5, y: 30.5), control1: CGPoint(x: 23.5, y: 35.8), control2: CGPoint(x: 26.5, y: 33.0))
    inner.addCurve(to: CGPoint(x: 30.5, y: 35.8), control1: CGPoint(x: 27.5, y: 33.0), control2: CGPoint(x: 29.0, y: 34.8))
    inner.addCurve(to: CGPoint(x: 32.0, y: 25.0), control1: CGPoint(x: 29.5, y: 31.5), control2: CGPoint(x: 30.5, y: 27.5))
    inner.closeSubpath()

    ctx.saveGState()
    ctx.addPath(inner)
    ctx.clip()
    let g2 = CGGradient(colorsSpace: cs, colors: [
        CGColor(srgbRed: 1.00, green: 0.96, blue: 0.72, alpha: 1.0),
        CGColor(srgbRed: 1.00, green: 0.65, blue: 0.12, alpha: 1.0)
    ] as CFArray, locations: nil)!
    ctx.drawLinearGradient(g2, start: CGPoint(x: 32, y: 25), end: CGPoint(x: 32, y: 51), options: [])
    ctx.restoreGState()

    ctx.setFillColor(CGColor(srgbRed: 1.0, green: 0.99, blue: 0.94, alpha: 0.9))
    ctx.fillEllipse(in: CGRect(x: 28.0, y: 41.0, width: 8.0, height: 10.0))

    NSGraphicsContext.restoreGraphicsState()
    return rep.representation(using: .png, properties: [:])
}

for (px, name) in sizes {
    if let data = renderIcon(px: px) {
        try data.write(to: URL(fileURLWithPath: "\(outDir)/\(name)"))
    }
}
SWIFT

iconutil -c icns "$ICONSET" -o "$RES/AppIcon.icns"
rm -rf "$(dirname "$ICONSET")"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>KilnMenuBar</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>ai.kiln.menubar</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Kiln</string>
    <key>CFBundleDisplayName</key>
    <string>Kiln</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleVersion</key>
    <string>$VERSION</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
PLIST

codesign --force --deep --sign - "$APP" 2>/dev/null || echo "note: codesign skipped"

echo "==> Built $APP (v$VERSION) successfully!"
