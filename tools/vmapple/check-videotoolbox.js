// Run in the macOS guest with osascript -l JavaScript and absolute clip paths.
// This checks hardware-only session creation, then exercises normal AVFoundation
// playback decoding separately. Compare the latter with the host's gpu.log.
ObjC.import("AVFoundation");
ObjC.import("VideoToolbox");
ObjC.bindFunction("VTIsHardwareDecodeSupported", ["bool", ["uint32"]]);
ObjC.bindFunction("VTRegisterSupplementalVideoDecoderIfAvailable", ["void", ["uint32"]]);
// JXA needs explicit bridging for the CFString key and CFTypeRef output.
ObjC.bindFunction("VTSessionCopyProperty", ["int", ["void *", "id", "void *", "id *"]]);

function check(status, operation) {
    if (Number(status) !== 0) throw new Error(operation + " returned " + status);
}

function requireHardware(track) {
    const spec = $.NSDictionary.dictionaryWithObjectForKey(
        $(true), $.kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder);
    const session = Ref();
    check($.VTDecompressionSessionCreate(
        $(), track.formatDescriptions.firstObject, spec, $(), $(), session), "create");
    try {
        const hw = Ref();
        check($.VTSessionCopyProperty(
            session[0], $("UsingHardwareAcceleratedVideoDecoder"), $(), hw), "query");
        if (!ObjC.unwrap(hw[0])) throw new Error("Software decoder selected");
    } finally {
        $.VTDecompressionSessionInvalidate(session[0]);
    }
}

function readClip(path, format) {
    const asset = $.NSClassFromString("AVURLAsset").URLAssetWithURLOptions(
        $.NSURL.fileURLWithPath(path), $({}));
    const tracks = asset.tracksWithMediaType($.AVMediaTypeVideo);
    if (!tracks.count) throw new Error("No video track in " + path);
    const track = tracks.firstObject;
    requireHardware(track);
    const reader = $.NSClassFromString("AVAssetReader").alloc.initWithAssetError(asset, Ref());
    const output = $.NSClassFromString("AVAssetReaderTrackOutput").alloc
        .initWithTrackOutputSettings(track, $({"PixelFormatType": format}));
    reader.addOutput(output);
    if (!reader.startReading) throw new Error(reader.error.localizedDescription.js);
    let frames = 0;
    while (Number(reader.status) === 1 && frames < 120) {
        const sample = output.copyNextSampleBuffer;
        if (!sample || Number(reader.status) !== 1) break;
        frames++;
    }
    if (Number(reader.status) === 3) throw new Error(reader.error.localizedDescription.js);
    if (!frames) throw new Error("No decoded frames in " + path);
    if (Number(reader.status) === 1) reader.cancelReading;
    console.log(path + " hardware session verified, AVAssetReader returned " + frames + " frames");
}

function run(paths) {
    $.VTRegisterSupplementalVideoDecoderIfAvailable(0x76703039); // vp09
    for (const name of ["avc1", "hvc1", "vp09", "av01"]) {
        let code = 0;
        for (let i = 0; i < 4; i++) code = code * 256 + name.charCodeAt(i);
        console.log(name + " hardware support " + $.VTIsHardwareDecodeSupported(code));
    }
    const tenBit = paths[0] === "--p010";
    if (tenBit) paths.shift();
    const format = tenBit ? 0x78343230 : 0x34323076; // x420 or 420v
    for (const path of paths) readClip(path, format);
}
