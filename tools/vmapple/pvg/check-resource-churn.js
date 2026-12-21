// Run on macOS with osascript -l JavaScript. Use multiple short-lived
// clients to exercise GPU task teardown while other clients render.
ObjC.import("Foundation")
ObjC.import("Metal")
function run(argv) {
    const batches = Number(argv[0] || 32)
    const count = Number(argv[1] || 32)
    const device = $.MTLCreateSystemDefaultDevice()
    const desc = $.MTLTextureDescriptor.texture2DDescriptorWithPixelFormatWidthHeightMipmapped(
        70, 64, 64, false)
    desc.storageMode = 3 // memoryless
    desc.usage = 4 // render target
    const begin = Date.now()
    for (let batch = 0; batch < batches; ++batch) {
        const queue = device.newCommandQueue
        const command = queue.commandBuffer
        for (let i = 0; i < count; ++i) {
            const pass = $.MTLRenderPassDescriptor.renderPassDescriptor
            const color = pass.colorAttachments.objectAtIndexedSubscript(0)
            color.texture = device.newTextureWithDescriptor(desc)
            if (!color.texture || color.texture.isNil()) throw Error("memoryless texture creation failed")
            color.loadAction = 2 // clear
            color.storeAction = 0 // discard
            const encoder = command.renderCommandEncoderWithDescriptor(pass)
            if (!encoder || encoder.isNil()) throw Error("render pass creation failed")
            encoder.endEncoding
        }
        command.commit
        command.waitUntilCompleted
        if (Number(command.status) !== 4) throw Error(ObjC.unwrap(command.error.localizedDescription))
    }
    console.log("Completed " + batches * count + " memoryless render passes on " +
        batches + " queues in " + (Date.now() - begin) + " ms")
}
