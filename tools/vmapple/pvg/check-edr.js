// Run with osascript -l JavaScript on a disposable desktop while the host
// runs live_edr_hevc. Check native BT.2020 PQ, P3 and sRGB against the same neutral ramp.
ObjC.import("AppKit")
ObjC.import("QuartzCore")
ObjC.import("CoreGraphics")
ObjC.import("Metal")

const app = $.NSApplication.sharedApplication
const screen = $.NSScreen.mainScreen
const frame = screen.frame
console.log("EDR potential " + screen.maximumPotentialExtendedDynamicRangeColorComponentValue)
if (screen.maximumPotentialExtendedDynamicRangeColorComponentValue <= 1)
    throw Error("This screen has no EDR headroom")

const win = $.NSWindow.alloc.initWithContentRectStyleMaskBackingDefer(frame, 0, 2, false)
win.level = 6
win.opaque = true
win.contentView.wantsLayer = true
const device = $.MTLCreateSystemDefaultDevice()
const queue = device.newCommandQueue
const space = $.CGColorSpaceCreateWithName($.kCGColorSpaceExtendedLinearDisplayP3)
const pq = $.CGColorSpaceCreateWithName($.kCGColorSpaceDisplayP3_PQ)
// The JavaScript bridge on macOS 27.3 exposes the legacy name for BT.2100 PQ.
if (!$.kCGColorSpaceITUR_2020_PQ_EOTF) throw Error("Missing BT.2020 PQ color space")
const bt = $.CGColorSpaceCreateWithName($.kCGColorSpaceITUR_2020_PQ_EOTF)
const srgb = $.CGColorSpaceCreateWithName($.kCGColorSpaceExtendedLinearSRGB)
console.log("Display " + screen.colorSpace.localizedName.js + " " + frame.size.width + "x" + frame.size.height)
const layers = []
// Compare linear white with the same Metal layer setup as an Apple HP viewer.
// Patches 2 and 3 are full-range PQ codes for 100 and 203 nits.
const white = 520 / 1023
// Patches 14–19 use linear P3, 20–23 use BT.2020 PQ, 24–27 use
// linear sRGB, and 28–31 return to linear P3.
const colors = [
    0, 1, white, 594 / 1023, .01, .05, .18, .25, .5, .75, 2, 3, 5, 10,
    [1, 0, 0], [0, 1, 0], [0, 0, 1], [1, .25, .125], [.25, 1, .125], [.25, .125, 1],
    [white, 0, 0], [0, white, 0], [0, 0, white], [white, white, white],
    [1, 0, 0], [0, 1, 0], [0, 0, 1], [1, 1, 1],
    [2, 0, 0], [0, 2, 0], [0, 0, 2], .125
]
const width = frame.size.width / colors.length
for (let i = 0; i < colors.length; i++) {
    const layer = $.CAMetalLayer.layer
    layer.device = device
    if (i === 2 || i === 3 || (i >= 20 && i < 24)) {
        layer.pixelFormat = 94 // BGR10A2Unorm
        layer.colorspace = i >= 20 ? bt : pq
        layer.edrMetadata = $.CAEDRMetadata.HDR10MetadataWithMinLuminanceMaxLuminanceOpticalOutputScale(.0005, 1000, 100)
    } else {
        layer.pixelFormat = 115 // RGBA16Float
        layer.colorspace = i >= 24 && i < 28 ? srgb : space
    }
    layer.wantsExtendedDynamicRangeContent = true
    layer.frame = $.CGRectMake(i * width, 0, width, frame.size.height)
    win.contentView.layer.addSublayer(layer)
    layers.push(layer)
}
win.orderFrontRegardless
for (let i = 0; i < colors.length; i++) {
    const c = colors[i]
    const rgb = Array.isArray(c) ? c : [c, c, c]
    const draw = layers[i].nextDrawable
    const pass = $.MTLRenderPassDescriptor.renderPassDescriptor
    const att = pass.colorAttachments.objectAtIndexedSubscript(0)
    att.texture = draw.texture
    att.loadAction = 2 // clear
    att.storeAction = 1
    att.clearColor = {red: rgb[0], green: rgb[1], blue: rgb[2], alpha: 1}
    const cmd = queue.commandBuffer
    const enc = cmd.renderCommandEncoderWithDescriptor(pass)
    enc.endEncoding
    cmd.presentDrawable(draw)
    cmd.commit
    cmd.waitUntilCompleted
    if (Number(cmd.status) !== 4) throw Error("Failed to draw EDR patch")
}
$.CATransaction.flush
console.log("EDR current " + screen.maximumExtendedDynamicRangeColorComponentValue)
// Keep presenting while the bridge exchanges format preferences.
for (let i = 0; i < 60; i++) {
    win.setFrameOrigin($.NSMakePoint(i % 2, 0))
    $.NSRunLoop.currentRunLoop.runUntilDate($.NSDate.dateWithTimeIntervalSinceNow(.08))
}
win.orderOut(null)
