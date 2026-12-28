// Run with osascript -l JavaScript on a development macOS guest.
// Two instances of an oversized triangle select different viewport and
// scissor pairs. Neither scissor touches an edge of its triangle.
ObjC.import("Foundation")
ObjC.import("Metal")
// JXA cannot pass an NSData pointer as an array of Metal structs directly.
ObjC.bindFunction("objc_msgSend", ["void", ["id", "SEL", "void *", "unsigned long"]])

function packed(values, floating) {
    const data = $.NSMutableData.dataWithLength(0)
    const word = $.NSMutableData.dataWithLength(8)
    for (const v of values) {
        const n = floating ? $.NSNumber.numberWithDouble(v) : $.NSNumber.numberWithUnsignedLong(v)
        n.getValueSize(word.mutableBytes, 8)
        data.appendData(word)
    }
    return data
}

const views = packed([0, 0, 32, 64, 0, 1, 32, 0, 32, 64, 0, 1], true)
const rects = packed([1, 2, 30, 57, 34, 3, 29, 55], false)
const source = `
#include <metal_stdlib>
using namespace metal;
struct Out { float4 position [[position]]; uint view [[viewport_array_index]]; float red; };
vertex Out vs(uint i [[vertex_id]], uint instance [[instance_id]]) {
    float2 p = float2(i == 1 ? 3.0 : -1.0, i == 2 ? 3.0 : -1.0);
    return {float4(p, 0, 1), instance, float(instance)};
}
fragment float4 fs(Out in [[stage_in]]) {
    return float4(in.red, 1 - in.red, 0, 1);
}
`
const device = $.MTLCreateSystemDefaultDevice()
const error = Ref()
const lib = device.newLibraryWithSourceOptionsError(source, $.MTLCompileOptions.alloc.init, error)
if (!lib || lib.isNil()) throw Error(ObjC.unwrap(error[0].localizedDescription))
const desc = $.MTLRenderPipelineDescriptor.alloc.init
desc.vertexFunction = lib.newFunctionWithName("vs")
desc.fragmentFunction = lib.newFunctionWithName("fs")
const rgba8 = 70
desc.colorAttachments.objectAtIndexedSubscript(0).pixelFormat = rgba8
const pipeline = device.newRenderPipelineStateWithDescriptorError(desc, error)
if (!pipeline || pipeline.isNil()) throw Error(ObjC.unwrap(error[0].localizedDescription))
const queue = device.newCommandQueue
const fence = device.newFence
const target = $.MTLTextureDescriptor.texture2DDescriptorWithPixelFormatWidthHeightMipmapped(
    rgba8, 64, 64, false)
target.storageMode = 2
target.usage = 4
const pass = $.MTLRenderPassDescriptor.renderPassDescriptor
const color = pass.colorAttachments.objectAtIndexedSubscript(0)
color.texture = device.newTextureWithDescriptor(target)
color.loadAction = 2
color.storeAction = 1
color.clearColor = {red: 0, green: 0, blue: 0, alpha: 1}
const result = device.newBufferWithLengthOptions(64 * 256, 0)
target.storageMode = 0
target.usage = 1
const readback = result.newTextureWithDescriptorOffsetBytesPerRow(target, 0, 256)

const [black, green, red] = [0xff000000, 0xff00ff00, 0xff0000ff].map(
    value => packed([value], false).subdataWithRange($.NSMakeRange(0, 4)))
for (const mode of [0, 1, 0]) {
    const command = queue.commandBuffer
    const encoder = command.renderCommandEncoderWithDescriptor(pass)
    encoder.setRenderPipelineState(pipeline)
    $.objc_msgSend(encoder, $.NSSelectorFromString("setViewports:count:"), views.bytes, 2)
    $.objc_msgSend(encoder, $.NSSelectorFromString("setScissorRects:count:"), rects.bytes, 2)
    encoder.setTriangleFillMode(mode)
    encoder.drawPrimitivesVertexStartVertexCountInstanceCount(3, 0, 3, 2)
    encoder.updateFenceAfterStages(fence, 2) // MTLRenderStageFragment
    encoder.endEncoding
    const blit = command.blitCommandEncoder
    blit.waitForFence(fence)
    blit.copyFromTextureToTexture(color.texture, readback)
    blit.endEncoding
    command.commit
    command.waitUntilCompleted
    if (Number(command.status) !== 4) throw Error(ObjC.unwrap(command.error.localizedDescription))

    const expected = $.NSMutableData.dataWithLength(0)
    for (let y = 0; y < 64; y++) {
        for (let x = 0; x < 64; x++) {
            const left = x >= 1 && x < 31 && y >= 2 && y < 59
            const right = x >= 34 && x < 63 && y >= 3 && y < 58
            expected.appendData(mode === 1 ? black : left ? green : right ? red : black)
        }
    }
    const actual = $.NSData.dataWithBytesLength(result.contents, 64 * 256)
    if (!actual.isEqualToData(expected)) throw Error("Unexpected pixels for fill mode " + mode)
    console.log("Verified both viewport and scissor pairs with fill mode " + mode)
}
