// Run with osascript -l JavaScript on a disposable desktop while the host
// runs live_edr_hevc. Draw linear P3 patches, including five times SDR white.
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
const layers = []
const colors = [0, .01, .05, .18, .25, .5, .75, 1, 1.25, 1.5, 2, 3, 4, 5, [1, 0, 0], [0, 1, 0]]
const width = frame.size.width / colors.length
for (let i = 0; i < colors.length; i++) {
    const layer = $.CAMetalLayer.layer
    layer.device = device
    layer.pixelFormat = 115 // RGBA16Float
    layer.colorspace = space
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
