use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "common/abi_layouts.rs"]
mod abi_layouts;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Checks every struct, union, non-bitfield field offset, handle, and core scalar
/// in `vk_sys.rs` against `vendor/venus-protocol/include/vulkan/vulkan_core.h`
/// using the host C compiler (`_Static_assert`).
#[test]
fn vk_sys_struct_and_handle_layouts_match_vulkan_core_h() {
    const MESA_ONLY_STRUCTS: &[&str] = &[
        "VkCommandStreamDescriptionMESA",
        "VkCommandStreamDependencyMESA",
        "VkRingCreateInfoMESA",
        "VkRingMonitorInfoMESA",
        "VkRingPriorityInfoMESA",
        "VkMemoryResourcePropertiesMESA",
        "VkImportMemoryResourceInfoMESA",
        "VkMemoryResourceAllocationSizePropertiesMESA",
        "VkImportSemaphoreResourceInfoMESA",
        "VkDeviceQueueTimelineInfoMESA",
        "VkCopyImageToMemoryInfoMESA",
        "VkMemoryToImageCopyMESA",
        "VkCopyMemoryToImageInfoMESA",
    ];
    let mesa_only: HashSet<&str> = MESA_ONLY_STRUCTS.iter().copied().collect();
    let mut seen_mesa = HashSet::new();

    let mut c_src = String::from(
        "#include <stddef.h>\n#include \"vulkan/vulkan_core.h\"\n",
    );

    let mut checked_structs = 0usize;
    let mut checked_fields = 0usize;
    for s in abi_layouts::VK_SYS_STRUCT_LAYOUTS {
        if mesa_only.contains(s.name) {
            seen_mesa.insert(s.name);
            continue;
        }
        checked_structs += 1;
        c_src.push_str(&format!(
            "_Static_assert(sizeof({}) == {}, \"sizeof mismatch for {}\");\n",
            s.name, s.size, s.name
        ));
        c_src.push_str(&format!(
            "_Static_assert(_Alignof({}) == {}, \"alignof mismatch for {}\");\n",
            s.name, s.align, s.name
        ));
        for &(field_name, field_offset) in s.fields {
            checked_fields += 1;
            c_src.push_str(&format!(
                "_Static_assert(offsetof({}, {}) == {}, \"offsetof mismatch for {}.{}\");\n",
                s.name, field_name, field_offset, s.name, field_name
            ));
        }
    }

    assert_eq!(
        seen_mesa.len(),
        mesa_only.len(),
        "MESA_ONLY_STRUCTS drifted from abi_layouts.rs"
    );
    assert!(
        checked_structs >= 570,
        "expected >= 570 Vulkan structs/unions, checked {checked_structs}"
    );
    assert!(
        checked_fields >= 3200,
        "expected >= 3200 struct fields, checked {checked_fields}"
    );

    for &(name, size, align) in abi_layouts::VK_SYS_HANDLE_SIZES {
        c_src.push_str(&format!(
            "_Static_assert(sizeof({name}) == {size}, \"sizeof mismatch for {name}\");\n"
        ));
        c_src.push_str(&format!(
            "_Static_assert(_Alignof({name}) == {align}, \"alignof mismatch for {name}\");\n"
        ));
    }

    let tmp_path = std::env::temp_dir().join(format!(
        "vvv_venus_abi_layouts_{}_{:?}.c",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::write(&tmp_path, &c_src).expect("write temp C layout probe");
    let _guard = TempFileGuard(tmp_path.clone());

    let include_dir = repo_root().join("vendor/venus-protocol/include");
    let out = Command::new("cc")
        .arg("-fsyntax-only")
        .arg("-std=c11")
        .arg(format!("-I{}", include_dir.display()))
        .arg(&tmp_path)
        .output()
        .expect("invoke cc");

    assert!(
        out.status.success(),
        "C ABI layout probe failed ({checked_structs} structs, {checked_fields} fields):\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FnSig {
    params: Vec<String>,
    ret: String,
}

fn split_top_level(s: &str, delim: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut angle = 0i32;
    let mut start = 0usize;
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] as char {
            '(' => paren += 1,
            ')' => paren -= 1,
            '[' => bracket += 1,
            ']' => bracket -= 1,
            '<' => angle += 1,
            '>' => {
                // Skip `->` arrow syntax so angle depth stays balanced.
                if i > 0 && bytes[i - 1] == b'-' {
                    i += 1;
                    continue;
                }
                angle -= 1;
            }
            c if c == delim && paren == 0 && bracket == 0 && angle == 0 => {
                parts.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn strip_rust_type_prefixes(raw: &str) -> String {
    let mut s = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    for prefix in [
        "::core::ffi::",
        "core::ffi::",
        "::std::ffi::",
        "std::ffi::",
        "::std::os::raw::",
        "::core::option::",
        "core::option::",
        "::std::option::",
        "std::option::",
        "::libc::",
        "libc::",
    ] {
        s = s.replace(prefix, "");
    }
    s.replace("* const ", "*const ")
        .replace("* mut ", "*mut ")
        .trim_end_matches(',')
        .trim()
        .to_string()
}

fn normalize_type(
    raw: &str,
    scalar_aliases: &BTreeMap<String, String>,
    depth: usize,
) -> String {
    assert!(depth < 16, "alias recursion overflow on {raw}");
    let s = strip_rust_type_prefixes(raw);
    if let Some(inner) = s.strip_prefix("*const ") {
        return format!("*const {}", normalize_type(inner, scalar_aliases, depth + 1));
    }
    if let Some(inner) = s.strip_prefix("*mut ") {
        return format!("*mut {}", normalize_type(inner, scalar_aliases, depth + 1));
    }
    if s.starts_with('[') && s.ends_with(']') {
        let inner = &s[1..s.len() - 1];
        let parts = split_top_level(inner, ';');
        if parts.len() == 2 {
            return format!(
                "[{}; {}]",
                normalize_type(parts[0], scalar_aliases, depth + 1),
                parts[1].trim()
            );
        }
    }
    match s.as_str() {
        "PFN_vkVoidFunction" => return "*const c_void".to_string(),
        "c_uchar" | "uint8_t" | "__uint8_t" => return "u8".to_string(),
        "c_schar" | "int8_t" | "__int8_t" => return "i8".to_string(),
        "c_ushort" | "uint16_t" | "__uint16_t" => return "u16".to_string(),
        "c_short" | "int16_t" | "__int16_t" => return "i16".to_string(),
        "c_uint" | "uint32_t" | "__uint32_t" => return "u32".to_string(),
        "c_int" | "int32_t" | "__int32_t" => return "i32".to_string(),
        "c_ulong" | "c_ulonglong" | "uint64_t" | "__uint64_t" => return "u64".to_string(),
        "c_long" | "c_longlong" | "int64_t" | "__int64_t" => return "i64".to_string(),
        "f32" | "c_float" => return "f32".to_string(),
        "f64" | "c_double" => return "f64".to_string(),
        _ => {}
    }
    if let Some(target) = scalar_aliases.get(&s) {
        return normalize_type(target, scalar_aliases, depth + 1);
    }
    s
}

fn parse_fn_sig(
    rhs: &str,
    aliases: &BTreeMap<String, String>,
    scalar_aliases: &BTreeMap<String, String>,
) -> Option<FnSig> {
    let mut cur = strip_rust_type_prefixes(rhs);
    for _ in 0..8 {
        if let Some(next) = aliases.get(&cur) {
            cur = strip_rust_type_prefixes(next);
        } else {
            break;
        }
    }
    let inner = cur
        .strip_prefix("Option<")
        .and_then(|x| x.strip_suffix('>'))?
        .trim();
    let after_fn = inner.strip_prefix("unsafe extern \"C\" fn(")?;
    let mut depth = 1i32;
    let mut match_idx = None;
    for (idx, ch) in after_fn.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    match_idx = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let idx = match_idx?;
    let params_str = after_fn[..idx].trim();
    let rest = after_fn[idx + 1..].trim().trim_end_matches(',').trim();
    let ret = if let Some(ret_ty) = rest.strip_prefix("->") {
        normalize_type(ret_ty, scalar_aliases, 0)
    } else {
        "()".to_string()
    };

    let mut params = Vec::new();
    if !params_str.is_empty() {
        for p in split_top_level(params_str, ',') {
            let ty_str = if let Some((_, ty)) = p.split_once(':') {
                ty.trim()
            } else {
                p.trim()
            };
            params.push(normalize_type(ty_str, scalar_aliases, 0));
        }
    }
    Some(FnSig { params, ret })
}

/// Extracts top-level `pub type Name = Rhs;` and `pub use self::Rhs as Name;` declarations at brace depth 0.
fn parse_top_level_type_aliases(src: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut brace_depth = 0i32;
    let mut stmt = String::new();
    for line in src.lines() {
        let line = line.trim();
        let starts_decl = line.starts_with("pub type ") || line.starts_with("pub use self::");
        if brace_depth == 0 && (starts_decl || !stmt.is_empty()) {
            if !stmt.is_empty() {
                stmt.push(' ');
            }
            stmt.push_str(line);
            if let Some(semi) = stmt.find(';') {
                let decl = stmt[..semi].trim();
                if let Some(rest) = decl.strip_prefix("pub type ") {
                    if let Some((name, rhs)) = rest.split_once('=') {
                        map.insert(name.trim().to_string(), rhs.trim().to_string());
                    }
                } else if let Some(rest) = decl.strip_prefix("pub use self::")
                    && let Some((target, name)) = rest.split_once(" as ")
                {
                    map.insert(name.trim().to_string(), target.trim().to_string());
                }
                stmt.clear();
            }
            continue;
        }
        for ch in line.chars() {
            match ch {
                '{' => brace_depth += 1,
                '}' => brace_depth -= 1,
                _ => {}
            }
        }
    }
    map
}

fn cc_builtin_include_dir() -> Option<String> {
    let output = Command::new("cc").arg("-print-file-name=include").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let dir = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Path::new(&dir).join("stddef.h").is_file().then_some(dir)
}

fn vk_vk_aliases(types: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    types
        .iter()
        .filter(|(_, rhs)| {
            let v = rhs.trim();
            v.starts_with("Vk")
                && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && v != "VkFlags"
                && v != "VkFlags64"
        })
        .map(|(k, v)| (k.clone(), v.trim().to_string()))
        .collect()
}

/// Verifies all 332 `PFN_vk*` C-ABI signatures in `vk_sys.rs` against `bindgen`
/// parsing `vendor/venus-protocol/include/vulkan/vulkan_core.h`.
#[test]
fn vk_sys_pfn_signatures_match_bindgen_vulkan_core_h() {
    let root = repo_root();
    let include_dir = root.join("vendor/venus-protocol/include");
    let header = include_dir.join("vulkan/vulkan_core.h");

    let mut builder = bindgen::Builder::default()
        .header(header.to_str().expect("utf8 header path"))
        .clang_arg(format!("-I{}", include_dir.display()))
        .use_core()
        .allowlist_type("PFN_vk.*")
        .formatter(bindgen::Formatter::Prettyplease)
        .layout_tests(false)
        .derive_default(false)
        .generate_comments(false);
    if let Some(sys_inc) = cc_builtin_include_dir() {
        builder = builder.clang_args(["-idirafter", &sys_inc]);
    }
    let bg_src = builder
        .generate()
        .expect("bindgen vulkan_core.h")
        .to_string();

    let vk_sys_src = std::fs::read_to_string(root.join("crates/venus-renderer/src/generated/vk_sys.rs"))
        .expect("read vk_sys.rs");

    let rust_types = parse_top_level_type_aliases(&vk_sys_src);
    let bg_types = parse_top_level_type_aliases(&bg_src);
    let rust_vk_aliases = vk_vk_aliases(&rust_types);
    let bg_vk_aliases = vk_vk_aliases(&bg_types);

    // Negative sanity check: our signature comparator MUST reject array-vs-pointer and mut-vs-const ABI mismatches.
    let empty = BTreeMap::new();
    let bad_array_sig = parse_fn_sig(
        "Option<unsafe extern \"C\" fn(commandBuffer: VkCommandBuffer, blendConstants: [f32; 4])>",
        &empty,
        &empty,
    )
    .unwrap();
    let good_ptr_sig = parse_fn_sig(
        "Option<unsafe extern \"C\" fn(commandBuffer: VkCommandBuffer, blendConstants: *const f32)>",
        &empty,
        &empty,
    )
    .unwrap();
    let mut_ptr_sig = parse_fn_sig(
        "Option<unsafe extern \"C\" fn(commandBuffer: VkCommandBuffer, blendConstants: *mut f32)>",
        &empty,
        &empty,
    )
    .unwrap();
    assert_ne!(bad_array_sig, good_ptr_sig);
    assert_ne!(mut_ptr_sig, good_ptr_sig);

    let mut checked = 0usize;
    let mut mismatches = Vec::new();

    for (name, rust_rhs) in &rust_types {
        if !name.starts_with("PFN_vk") {
            continue;
        }
        let rust_sig = parse_fn_sig(rust_rhs, &rust_types, &rust_vk_aliases)
            .unwrap_or_else(|| panic!("failed to parse vk_sys PFN {name}: {rust_rhs}"));
        let Some(bg_rhs) = bg_types.get(name) else {
            mismatches.push(format!("{name}: missing from bindgen output"));
            continue;
        };
        let bg_sig = parse_fn_sig(bg_rhs, &bg_types, &bg_vk_aliases)
            .unwrap_or_else(|| panic!("failed to parse bindgen PFN {name}: {bg_rhs}"));

        checked += 1;
        if rust_sig != bg_sig {
            mismatches.push(format!(
                "{name}:\n  vk_sys:  {rust_sig:?}\n  bindgen: {bg_sig:?}"
            ));
        }
    }

    assert!(
        checked >= 332,
        "expected >= 332 PFN_vk* entries checked, only found {checked}"
    );
    assert!(
        mismatches.is_empty(),
        "PFN_vk* C-ABI mismatches ({}):\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[test]
fn context_implements_exhaustive_venus_dispatch_directly() {
    let ctx_src = std::fs::read_to_string(
        repo_root().join("crates/venus-renderer/src/context.rs"),
    )
    .expect("read context.rs");
    assert!(ctx_src.contains("impl VenusDispatch for ContextDispatcher"));
    assert!(!ctx_src.contains("PartialVenusDispatch"));
    assert!(!ctx_src.contains("PartialDispatchAdapter"));
}
