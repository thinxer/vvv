// Run in the macOS guest with osascript -l JavaScript bench-surfaces.js
ObjC.import("Foundation")
ObjC.import("IOSurface")
ObjC.import("Metal")
ObjC.bindFunction("arc4random_buf", ["void", ["void *", "unsigned long"]])
ObjC.bindFunction("memcmp", ["int", ["void *", "void *", "unsigned long"]])

const width = 2752, height = 2064, pitch = width * 4, bytes = pitch * height
const attrs = $({
    IOSurfaceWidth: width, IOSurfaceHeight: height, IOSurfaceBytesPerRow: pitch,
    IOSurfaceBytesPerElement: 4, IOSurfacePixelFormat: 0x42475241 // BGRA
})
const device = $.MTLCreateSystemDefaultDevice()
const queue = device.newCommandQueue
const clock = $.NSProcessInfo.processInfo
const desc = $.MTLTextureDescriptor.texture2DDescriptorWithPixelFormatWidthHeightMipmapped(
    80, width, height, false) // MTLPixelFormatBGRA8Unorm
desc.storageMode = 0 // MTLStorageModeShared

function makeSurface() {
    const surface = $.IOSurfaceCreate(attrs)
    const texture = device.newTextureWithDescriptorIosurfacePlane(desc, surface, 0)
    if (!texture || Number(texture.width) !== width) throw Error("Cannot create surface texture")
    return {surface, texture}
}

function access(surface, flags, use) {
    if ($.IOSurfaceLock(surface, flags, null)) throw Error("IOSurfaceLock failed")
    try {
        use($.IOSurfaceGetBaseAddress(surface))
    } finally {
        if ($.IOSurfaceUnlock(surface, flags, null)) throw Error("IOSurfaceUnlock failed")
    }
}

const source = makeSurface()
access(source.surface, 0, p => $.arc4random_buf(p, bytes))

function measure(fresh, count) {
    const times = []
    let dst = fresh ? null : makeSurface()
    for (let i = -5; i < count; ++i) {
        const start = clock.systemUptime
        if (fresh) dst = makeSurface()
        const command = queue.commandBuffer
        const blit = command.blitCommandEncoder
        blit.copyFromTextureToTexture(source.texture, dst.texture)
        blit.endEncoding
        command.commit
        command.waitUntilCompleted
        const elapsed = 1000 * (clock.systemUptime - start)
        if (Number(command.status) !== 4) throw Error("Metal command failed, status " + command.status)
        if (i >= 0) times.push(elapsed)
    }
    // Verify the last copy outside the timing interval. Flag 1 is read-only.
    access(source.surface, 1, src => access(dst.surface, 1, out => {
        if ($.memcmp(src, out, bytes)) throw Error("Blit data mismatch")
    }))
    times.sort((a, b) => a - b)
    const mean = times.reduce((a, b) => a + b, 0) / count
    console.log((fresh ? "fresh" : "reuse") + " ms, mean " + mean.toFixed(2) +
        ", p50 " + times[Math.floor(count / 2)].toFixed(2) +
        ", p90 " + times[Math.floor(count * 0.9)].toFixed(2))
}

console.log(ObjC.unwrap(device.name) + " " + width + "x" + height)
measure(false, 30)
measure(true, 60)
