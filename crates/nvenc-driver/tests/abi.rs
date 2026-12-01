use std::mem::{align_of, offset_of, size_of};
use std::path::{Path, PathBuf};
use std::process::Command;
use vvv_nvenc_driver::sys::*;

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn repo_root() -> PathBuf {
    crate_dir()
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn cc_builtin_include_dir() -> Option<String> {
    let output = Command::new("cc").arg("-print-file-name=include").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let dir = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Path::new(&dir).join("stddef.h").is_file().then_some(dir)
}

fn generate_nvenc_bindings() -> String {
    let crate_dir = crate_dir();
    let header = crate_dir.join("nvenc-wrapper.h");
    let include_dir = repo_root().join("vendor/nvenc");
    let mut builder = bindgen::Builder::default()
        .header(header.to_str().expect("utf8 header path"))
        .clang_arg(format!("-I{}", include_dir.display()))
        .allowlist_type("NV_ENCODE_API_FUNCTION_LIST")
        .allowlist_type("NV_ENC_PIC_FLAGS")
        .allowlist_var("RUST_.*|NV_ENC_PIC_FLAG_.*")
        .prepend_enum_name(false)
        .formatter(bindgen::Formatter::Prettyplease)
        .layout_tests(false)
        .derive_default(true)
        .generate_comments(false);
    if let Some(sys_inc) = cc_builtin_include_dir() {
        builder = builder.clang_args(["-idirafter", &sys_inc]);
    }
    builder
        .generate()
        .expect("generate NVENC bindings")
        .to_string()
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn nvenc_bindings_match_header_bindgen() {
    let generated = generate_nvenc_bindings();
    let path = crate_dir().join("src/generated.rs");
    if std::env::var_os("VVV_UPDATE_NVENC_BINDINGS").is_some() {
        std::fs::write(&path, &generated).expect("write generated NVENC bindings");
        return;
    }
    let checked_in = std::fs::read_to_string(&path).expect("read src/generated.rs");
    assert!(
        checked_in == generated,
        "crates/nvenc-driver/src/generated.rs drifted from nvenc-wrapper.h; \
         regenerate with `VVV_UPDATE_NVENC_BINDINGS=1 cargo test -p vvv-nvenc-driver --test abi`"
    );
}

#[test]
fn nvenc_struct_layouts_and_versions_match_c_header() {
    macro_rules! layout {
        ($ty:ty $(, $field:ident)* $(,)?) => {
            (
                stringify!($ty),
                size_of::<$ty>(),
                align_of::<$ty>(),
                &[$( (stringify!($field), offset_of!($ty, $field)) ),*] as &[(&str, usize)],
            )
        };
    }

    let layouts: &[(&str, usize, usize, &[(&str, usize)])] = &[
        layout!(NV_ENCODE_API_FUNCTION_LIST, version, nvEncOpenEncodeSessionEx, nvEncDestroyEncoder, nvEncLookaheadPicture),
        layout!(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, version, deviceType, device, apiVersion, reserved2),
        layout!(NV_ENC_PRESET_CONFIG, version, presetCfg, reserved2),
        layout!(NV_ENC_CONFIG, version, profileGUID, gopLength, frameIntervalP, rcParams, encodeCodecConfig, reserved2),
        layout!(NV_ENC_INITIALIZE_PARAMS, version, encodeGUID, presetGUID, encodeWidth, frameRateNum, enablePTD, encodeConfig, tuningInfo, reserved2),
        layout!(NV_ENC_CREATE_INPUT_BUFFER, version, width, height, bufferFmt, inputBuffer, reserved2),
        layout!(NV_ENC_CREATE_BITSTREAM_BUFFER, version, size, bitstreamBuffer, reserved2),
        layout!(NV_ENC_RECONFIGURE_PARAMS, version, reInitEncodeParams, reserved2),
        layout!(NV_ENC_LOCK_INPUT_BUFFER, version, inputBuffer, bufferDataPtr, pitch, reserved2),
        layout!(NV_ENC_PIC_PARAMS, version, inputWidth, inputHeight, inputPitch, encodePicFlags, inputBuffer, outputBitstream, bufferFmt, pictureStruct, inputTimeStamp, codecPicParams, reserved6),
        layout!(NV_ENC_LOCK_BITSTREAM, version, outputBitstream, bitstreamSizeInBytes, bitstreamBufferPtr, pictureType, reservedInternal),
        layout!(NV_ENC_REGISTER_RESOURCE, version, resourceType, width, height, pitch, resourceToRegister, registeredResource, bufferFormat, reserved2),
        layout!(NV_ENC_MAP_INPUT_RESOURCE, version, registeredResource, mappedResource, mappedBufferFmt, reserved2),
        layout!(NV_ENC_CONFIG_H264, level, idrPeriod, h264VUIParameters, chromaFormatIDC, inputBitDepth, reserved2),
        layout!(NV_ENC_CONFIG_HEVC, level, idrPeriod, hevcVUIParameters, outputBitDepth, inputBitDepth, numViews, reserved2),
        layout!(NV_ENC_RC_PARAMS, version, rateControlMode, averageBitRate, maxBitRate, vbvBufferSize, reserved1),
    ];

    let versions: &[(&str, u32)] = &[
        ("RUST_NVENCAPI_VERSION", RUST_NVENCAPI_VERSION),
        ("RUST_NV_ENCODE_API_FUNCTION_LIST_VER", RUST_NV_ENCODE_API_FUNCTION_LIST_VER),
        ("RUST_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER", RUST_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER),
        ("RUST_NV_ENC_PRESET_CONFIG_VER", RUST_NV_ENC_PRESET_CONFIG_VER),
        ("RUST_NV_ENC_CONFIG_VER", RUST_NV_ENC_CONFIG_VER),
        ("RUST_NV_ENC_INITIALIZE_PARAMS_VER", RUST_NV_ENC_INITIALIZE_PARAMS_VER),
        ("RUST_NV_ENC_CREATE_INPUT_BUFFER_VER", RUST_NV_ENC_CREATE_INPUT_BUFFER_VER),
        ("RUST_NV_ENC_CREATE_BITSTREAM_BUFFER_VER", RUST_NV_ENC_CREATE_BITSTREAM_BUFFER_VER),
        ("RUST_NV_ENC_RECONFIGURE_PARAMS_VER", RUST_NV_ENC_RECONFIGURE_PARAMS_VER),
        ("RUST_NV_ENC_LOCK_INPUT_BUFFER_VER", RUST_NV_ENC_LOCK_INPUT_BUFFER_VER),
        ("RUST_NV_ENC_PIC_PARAMS_VER", RUST_NV_ENC_PIC_PARAMS_VER),
        ("RUST_NV_ENC_LOCK_BITSTREAM_VER", RUST_NV_ENC_LOCK_BITSTREAM_VER),
        ("RUST_NV_ENC_REGISTER_RESOURCE_VER", RUST_NV_ENC_REGISTER_RESOURCE_VER),
        ("RUST_NV_ENC_MAP_INPUT_RESOURCE_VER", RUST_NV_ENC_MAP_INPUT_RESOURCE_VER),
    ];

    let mut c_src = String::from("#include <stddef.h>\n#include \"nvenc-wrapper.h\"\n");
    for &(name, size, align, fields) in layouts {
        c_src.push_str(&format!(
            "_Static_assert(sizeof({name}) == {size}, \"sizeof mismatch for {name}\");\n\
             _Static_assert(_Alignof({name}) == {align}, \"alignof mismatch for {name}\");\n"
        ));
        for &(field, offset) in fields {
            c_src.push_str(&format!(
                "_Static_assert(offsetof({name}, {field}) == {offset}, \"offsetof mismatch for {name}.{field}\");\n"
            ));
        }
    }
    for &(name, value) in versions {
        let macro_name = name.strip_prefix("RUST_").expect("RUST_ prefix");
        c_src.push_str(&format!(
            "_Static_assert({macro_name} == {value}u, \"version constant mismatch for {name}\");\n"
        ));
    }

    let tmp_path = std::env::temp_dir().join(format!(
        "vvv_nvenc_abi_{}_{:?}.c",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::write(&tmp_path, &c_src).expect("write temp C ABI probe");
    let _guard = TempFileGuard(tmp_path.clone());

    let out = Command::new("cc")
        .arg("-fsyntax-only")
        .arg("-std=c11")
        .arg(format!("-I{}", crate_dir().display()))
        .arg(format!("-I{}", repo_root().join("vendor/nvenc").display()))
        .arg(&tmp_path)
        .output()
        .expect("invoke cc");

    assert!(
        out.status.success(),
        "NVENC C ABI probe failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
