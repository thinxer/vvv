// Run in the development guest with osascript -l JavaScript.
// Check that the Metal validator accepts the pitch advertised to RenderBox.
ObjC.import("Foundation")
ObjC.import("Metal")
ObjC.bindFunction("memset", ["void *", ["void *", "int", "unsigned long"]])

const device = $.MTLCreateSystemDefaultDevice()
const queue = device.newCommandQueue

function checkTexture(format, texelSize, pitch, offset) {
    const desc = $.MTLTextureDescriptor.texture2DDescriptorWithPixelFormatWidthHeightMipmapped(
        format, 2, 2, false)
    desc.storageMode = 0
    desc.usage = 1
    const src = device.newBufferWithLengthOptions(4096, 0)
    const dst = device.newBufferWithLengthOptions(4096, 0)
    $.memset(src.contents, 0x42, 4096)
    $.memset(dst.contents, 0, 4096)
    const a = src.newTextureWithDescriptorOffsetBytesPerRow(desc, offset, pitch)
    const b = dst.newTextureWithDescriptorOffsetBytesPerRow(desc, 0, 256)
    const command = queue.commandBuffer
    const blit = command.blitCommandEncoder
    blit.copyFromTextureToTexture(a, b)
    blit.endEncoding
    command.commit
    command.waitUntilCompleted
    if (Number(command.status) !== 4) throw Error("Texture copy failed")
    const bytes = 2 * texelSize
    const expected = $.NSData.dataWithBytesLength(src.contents, bytes)
    const zero = $.NSMutableData.dataWithLength(256 - bytes)
    const result = $.NSData.dataWithBytesLength(dst.contents, 512)
    for (const row of [0, 256]) {
        if (!expected.isEqualToData(result.subdataWithRange($.NSMakeRange(row, bytes))) ||
            !zero.isEqualToData(result.subdataWithRange($.NSMakeRange(row + bytes, 256 - bytes)))) {
            throw Error("Bad texels or padding for format " + format + " at pitch " + pitch)
        }
    }
}

for (const [format, size] of [[80, 4], [70, 4], [10, 1], [112, 8]]) {
    const alignment = Number(device.minimumLinearTextureAlignmentForPixelFormat(format))
    console.log("format " + format + " linear alignment " + alignment)
    if (alignment !== 16) throw Error("Unexpected linear texture alignment")
    for (const pitch of [16, 64, 256]) checkTexture(format, size, pitch, alignment)
}
console.log("Linear texture copies and padding verified")
