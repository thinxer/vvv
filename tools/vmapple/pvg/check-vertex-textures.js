// Run with osascript -l JavaScript on a development macOS guest.
// Use the same numbered slot in both stages. Wrong-stage writes change red or green.
ObjC.import("Foundation")
ObjC.import("Metal")
ObjC.bindFunction("memset", ["void *", ["void *", "int", "unsigned long"]])

const source = `
#include <metal_stdlib>
using namespace metal;
struct Out { float4 position [[position]]; float red; };
vertex Out vs(uint i [[vertex_id]], texture2d<float> a [[texture(3)]], sampler s [[sampler(2)]]) {
    float2 p = float2(i == 1 ? 3.0 : -1.0, i == 2 ? 3.0 : -1.0);
    return {float4(p, 0, 1), a.sample(s, float2(1.125, 0.125), level(0.0)).r};
}
fragment float4 fs(Out in [[stage_in]], texture2d<float> b [[texture(3)]], sampler s [[sampler(2)]]) {
    return float4(in.red, b.sample(s, float2(1.125, 0.125)).r, 0, 1);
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
// At x = 1.125 the vertex stage repeats to column 0 and the fragment
// stage clamps to column 3. Swapping just the samplers must fail too.
const sd = $.MTLSamplerDescriptor.alloc.init
const edge = device.newSamplerStateWithDescriptor(sd)
sd.sAddressMode = 2 // repeat
const repeat = device.newSamplerStateWithDescriptor(sd)
const linear = $.MTLTextureDescriptor.texture2DDescriptorWithPixelFormatWidthHeightMipmapped(
    rgba8, 4, 4, false)
linear.storageMode = 0
linear.usage = 1
function input(first, rest) {
    const buffer = device.newBufferWithLengthOptions(1024, 0)
    $.memset(buffer.contents, rest, 1024)
    $.memset(buffer.contents, first, 4)
    return buffer.newTextureWithDescriptorOffsetBytesPerRow(linear, 0, 256)
}
const a = input(0x42, 0x17)
const b = input(0xc8, 0x99)
const result = device.newBufferWithLengthOptions(1024, 0)
const readback = result.newTextureWithDescriptorOffsetBytesPerRow(linear, 0, 256)
const target = $.MTLTextureDescriptor.texture2DDescriptorWithPixelFormatWidthHeightMipmapped(
    rgba8, 4, 4, false)
target.storageMode = 2
target.usage = 4
const pass = $.MTLRenderPassDescriptor.renderPassDescriptor
const color = pass.colorAttachments.objectAtIndexedSubscript(0)
color.texture = device.newTextureWithDescriptor(target)
color.loadAction = 2
color.storeAction = 1
const queue = device.newCommandQueue
for (const clamp of [false, true]) {
    $.memset(result.contents, 0, 1024)
    const command = queue.commandBuffer
    const encoder = command.renderCommandEncoderWithDescriptor(pass)
    encoder.setRenderPipelineState(pipeline)
    encoder.setVertexTextureAtIndex(a, 3)
    if (clamp) encoder.setVertexSamplerStateLodMinClampLodMaxClampAtIndex(repeat, 0, 1, 2)
    else encoder.setVertexSamplerStateAtIndex(repeat, 2)
    encoder.setFragmentTextureAtIndex(b, 3)
    encoder.setFragmentSamplerStateAtIndex(edge, 2)
    encoder.drawPrimitivesVertexStartVertexCount(3, 0, 3)
    encoder.endEncoding
    const blit = command.blitCommandEncoder
    blit.copyFromTextureToTexture(color.texture, readback)
    blit.endEncoding
    command.commit
    command.waitUntilCompleted
    if (Number(command.status) !== 4) throw Error(ObjC.unwrap(command.error.localizedDescription))
    const bytes = $.NSData.dataWithBytesLength(result.contents, 1024)
    for (let row = 0; row < 4; row++) {
        const data = bytes.subdataWithRange($.NSMakeRange(row * 256, 16))
        // Four copies of RGBA (0x42, 0x99, 0, 255).
        const encoded = ObjC.unwrap(data.base64EncodedStringWithOptions(0))
        if (encoded !== "QpkA/0KZAP9CmQD/QpkA/w==") throw Error("Unexpected row " + row + ": " + encoded)
    }
    console.log("Verified vertex and fragment textures, LOD clamps " + clamp)
}
