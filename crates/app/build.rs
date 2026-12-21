use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=RELEASE_TAG");
    let tag = env::var("RELEASE_TAG").unwrap_or_default();
    let version = match tag.trim() {
        "" => env!("CARGO_PKG_VERSION"),
        version => version,
    };
    println!("cargo:rustc-env=SB_APP_VERSION={version}");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let ico_path = manifest_dir.join("assets").join("sb.ico");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", ico_path.display());

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let ico_bytes = fs::read(&ico_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", ico_path.display()));
    let res_bytes = build_win32_icon_res(&ico_bytes, 1);

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let res_path = out_dir.join("sb-icon.res");
    write_if_changed(&res_path, &res_bytes);

    // Link the compiled Win32 `.res` into `workbench.exe` (`RT_GROUP_ICON` ID 1).
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

fn write_if_changed(path: &Path, data: &[u8]) {
    if fs::read(path).ok().as_deref() == Some(data) {
        return;
    }
    fs::write(path, data)
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", path.display()));
}

#[derive(Clone, Copy)]
struct IcoEntry<'a> {
    width: u8,
    height: u8,
    color_count: u8,
    reserved: u8,
    planes: u16,
    bit_count: u16,
    bytes: &'a [u8],
}

fn parse_ico(ico: &[u8]) -> Vec<IcoEntry<'_>> {
    assert!(ico.len() >= 6, "invalid .ico header");
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    assert_eq!(reserved, 0, ".ico reserved field must be 0");
    assert_eq!(ico_type, 1, ".ico type must be 1 (ICON)");
    assert!(count > 0, ".ico must contain at least one frame");

    let dir_end = 6 + count * 16;
    assert!(ico.len() >= dir_end, "truncated .ico directory");

    let mut entries = Vec::with_capacity(count);
    for idx in 0..count {
        let base = 6 + idx * 16;
        let bytes_in_res = u32::from_le_bytes([
            ico[base + 8],
            ico[base + 9],
            ico[base + 10],
            ico[base + 11],
        ]) as usize;
        let offset = u32::from_le_bytes([
            ico[base + 12],
            ico[base + 13],
            ico[base + 14],
            ico[base + 15],
        ]) as usize;
        let end = offset
            .checked_add(bytes_in_res)
            .expect("overflow in .ico entry offset");
        assert!(end <= ico.len(), "truncated .ico frame payload #{idx}");

        entries.push(IcoEntry {
            width: ico[base],
            height: ico[base + 1],
            color_count: ico[base + 2],
            reserved: ico[base + 3],
            planes: u16::from_le_bytes([ico[base + 4], ico[base + 5]]),
            bit_count: u16::from_le_bytes([ico[base + 6], ico[base + 7]]),
            bytes: &ico[offset..end],
        });
    }
    entries
}

/// Emits a standard Win32 binary `.res` file containing `RT_ICON` (type 3, IDs `1..=N`)
/// and `RT_GROUP_ICON` (type 14, ID `group_icon_id`) without external `rc.exe` dependency.
fn build_win32_icon_res(ico: &[u8], group_icon_id: u16) -> Vec<u8> {
    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;
    const MEM_ICON: u16 = 0x1010; // MOVEABLE | PURE
    const MEM_GROUP_ICON: u16 = 0x1030; // MOVEABLE | PURE | DISCARDABLE
    const LANG_ENGLISH_US: u16 = 0x0409;

    let entries = parse_ico(ico);
    let mut out = Vec::with_capacity(ico.len() + 512);

    // 1. Standard 32-byte empty Win32 `.res` sentinel header.
    push_res_entry(&mut out, 0, 0, 0, 0, &[]);

    // 2. Individual `RT_ICON` resources (1-based ordinal IDs).
    for (idx, entry) in entries.iter().enumerate() {
        let icon_id = u16::try_from(idx + 1).expect("too many icon frames");
        push_res_entry(
            &mut out,
            RT_ICON,
            icon_id,
            MEM_ICON,
            LANG_ENGLISH_US,
            entry.bytes,
        );
    }

    // 3. `RT_GROUP_ICON` resource (`NEWHEADER` + `GRPICONDIRENTRY` * N) bound to `group_icon_id`.
    let mut group = Vec::with_capacity(6 + entries.len() * 14);
    group.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group.extend_from_slice(&1u16.to_le_bytes()); // idType = 1 (RES_ICON)
    group.extend_from_slice(&(entries.len() as u16).to_le_bytes()); // idCount
    for (idx, entry) in entries.iter().enumerate() {
        let icon_id = (idx + 1) as u16;
        group.push(entry.width);
        group.push(entry.height);
        group.push(entry.color_count);
        group.push(entry.reserved);
        group.extend_from_slice(&entry.planes.to_le_bytes());
        group.extend_from_slice(&entry.bit_count.to_le_bytes());
        group.extend_from_slice(&(entry.bytes.len() as u32).to_le_bytes());
        group.extend_from_slice(&icon_id.to_le_bytes());
    }

    push_res_entry(
        &mut out,
        RT_GROUP_ICON,
        group_icon_id,
        MEM_GROUP_ICON,
        LANG_ENGLISH_US,
        &group,
    );

    out
}

fn push_res_entry(
    out: &mut Vec<u8>,
    type_id: u16,
    name_id: u16,
    memory_flags: u16,
    language_id: u16,
    data: &[u8],
) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize (fixed 32 bytes for ordinal IDs)
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // TYPE ordinal marker
    out.extend_from_slice(&type_id.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // NAME ordinal marker
    out.extend_from_slice(&name_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes());
    out.extend_from_slice(&language_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
