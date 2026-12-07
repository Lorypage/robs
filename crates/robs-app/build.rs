//! Build script for the `robs` desktop application binary.
//!
//! On Windows MSVC targets, parses `docs/robs-logo.ico` and emits a Win32 compiled
//! resource file (`robs_icon.res`) containing `RT_ICON` and `RT_GROUP_ICON` entries,
//! then links it into the `robs` executable so Explorer, Task Manager, and shortcuts
//! display the ROBS application icon. Zero external build tools (`rc.exe`) or crates
//! are required.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Win32 resource type identifier for an individual icon image (`RT_ICON`).
const RT_ICON: u16 = 3;

/// Win32 resource type identifier for an icon group directory (`RT_GROUP_ICON`).
const RT_GROUP_ICON: u16 = 14;

/// Standard resource memory flags (`MOVEABLE | PURE | DISCARDABLE`).
const RESOURCE_MEMORY_FLAGS: u16 = 0x1030;

/// US English (`en-US`) Win32 language identifier.
const LANG_EN_US: u16 = 0x0409;

/// Size of a fixed Win32 `.res` header when both TYPE and NAME are 16-bit ordinals.
const RES_HEADER_SIZE: u32 = 32;

/// Parsed single image entry from a Windows `.ico` file.
struct IcoEntry<'a> {
    /// Width in pixels (`0` denotes 256).
    width: u8,
    /// Height in pixels (`0` denotes 256).
    height: u8,
    /// Palette color count (`0` for >= 8 bpp / PNG).
    color_count: u8,
    /// Reserved byte (0).
    reserved: u8,
    /// Color planes.
    planes: u16,
    /// Bits per pixel.
    bit_count: u16,
    /// Raw PNG or DIB payload slice.
    data: &'a [u8],
}

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let manifest_dir = PathBuf::from(
        env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set by Cargo"),
    );
    let ico_path = manifest_dir.join("../../docs/robs-logo.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env != "msvc" {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set by Cargo"));
    let res_path = out_dir.join("robs_icon.res");

    build_icon_res(&ico_path, &res_path)
        .unwrap_or_else(|err| panic!("failed to build Win32 icon resource: {err}"));

    // Link only into the `robs` binary target so unit/integration test harnesses are unaffected.
    println!("cargo:rustc-link-arg-bin=robs={}", res_path.display());
}

/// Reads an `.ico` file and writes a Win32 32-bit `.res` file containing all
/// `RT_ICON` images and one `RT_GROUP_ICON` directory resource (ID `1`).
fn build_icon_res(ico_path: &Path, res_path: &Path) -> Result<(), String> {
    let ico_bytes = fs::read(ico_path)
        .map_err(|e| format!("unable to read '{}': {e}", ico_path.display()))?;
    let entries = parse_ico(&ico_bytes)?;

    let mut res = Vec::with_capacity(ico_bytes.len() + 512);

    // 1. Mandatory 32-byte Win32 empty resource header record.
    write_res_record(&mut res, 0, 0, 0, 0, &[]);

    // 2. Individual RT_ICON records (1-based ordinal IDs).
    for (idx, entry) in entries.iter().enumerate() {
        let icon_id = u16::try_from(idx + 1)
            .map_err(|_| "icon contains more than 65535 images".to_string())?;
        write_res_record(
            &mut res,
            RT_ICON,
            icon_id,
            RESOURCE_MEMORY_FLAGS,
            LANG_EN_US,
            entry.data,
        );
    }

    // 3. RT_GROUP_ICON record (ordinal ID 1) referencing the RT_ICON entries.
    let mut group_data = Vec::with_capacity(6 + entries.len() * 14);
    group_data.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group_data.extend_from_slice(&1u16.to_le_bytes()); // idType = 1 (icon)
    let count = u16::try_from(entries.len())
        .map_err(|_| "icon count exceeds u16::MAX".to_string())?;
    group_data.extend_from_slice(&count.to_le_bytes()); // idCount

    for (idx, entry) in entries.iter().enumerate() {
        let icon_id = (idx + 1) as u16;
        let bytes_in_res = u32::try_from(entry.data.len())
            .map_err(|_| "icon image exceeds u32::MAX bytes".to_string())?;
        group_data.push(entry.width);
        group_data.push(entry.height);
        group_data.push(entry.color_count);
        group_data.push(entry.reserved);
        group_data.extend_from_slice(&entry.planes.to_le_bytes());
        group_data.extend_from_slice(&entry.bit_count.to_le_bytes());
        group_data.extend_from_slice(&bytes_in_res.to_le_bytes());
        group_data.extend_from_slice(&icon_id.to_le_bytes());
    }

    write_res_record(
        &mut res,
        RT_GROUP_ICON,
        1,
        RESOURCE_MEMORY_FLAGS,
        LANG_EN_US,
        &group_data,
    );

    fs::write(res_path, &res)
        .map_err(|e| format!("unable to write '{}': {e}", res_path.display()))
}

/// Parses a standard Windows `.ico` container (`ICONDIR` + `ICONDIRENTRY[]` + payloads).
fn parse_ico(bytes: &[u8]) -> Result<Vec<IcoEntry<'_>>, String> {
    if bytes.len() < 6 {
        return Err("ICO file is smaller than 6-byte ICONDIR header".into());
    }

    let reserved = read_u16_le(bytes, 0);
    let ico_type = read_u16_le(bytes, 2);
    let count = usize::from(read_u16_le(bytes, 4));

    if reserved != 0 || ico_type != 1 {
        return Err(format!(
            "invalid ICO header: reserved={reserved}, type={ico_type}"
        ));
    }
    if count == 0 {
        return Err("ICO file contains zero images".into());
    }

    let dir_end = 6usize
        .checked_add(count.checked_mul(16).ok_or("ICO directory overflow")?)
        .ok_or("ICO directory size overflow")?;
    if bytes.len() < dir_end {
        return Err("ICO file truncated inside ICONDIRENTRY table".into());
    }

    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let base = 6 + i * 16;
        let width = bytes[base];
        let height = bytes[base + 1];
        let color_count = bytes[base + 2];
        let reserved = bytes[base + 3];
        let planes = read_u16_le(bytes, base + 4);
        let bit_count = read_u16_le(bytes, base + 6);
        let size = read_u32_le(bytes, base + 8) as usize;
        let offset = read_u32_le(bytes, base + 12) as usize;

        let end = offset
            .checked_add(size)
            .ok_or_else(|| format!("ICO entry {i} offset/size overflow"))?;
        if end > bytes.len() {
            return Err(format!(
                "ICO entry {i} out of bounds (offset={offset}, size={size}, len={})",
                bytes.len()
            ));
        }

        entries.push(IcoEntry {
            width,
            height,
            color_count,
            reserved,
            planes,
            bit_count,
            data: &bytes[offset..end],
        });
    }

    Ok(entries)
}

/// Appends a single ordinal-keyed Win32 `.res` resource record plus 4-byte alignment padding.
fn write_res_record(
    out: &mut Vec<u8>,
    type_id: u16,
    name_id: u16,
    memory_flags: u16,
    language_id: u16,
    data: &[u8],
) {
    let data_size = u32::try_from(data.len()).expect("resource payload exceeds u32::MAX");
    out.extend_from_slice(&data_size.to_le_bytes()); // DataSize
    out.extend_from_slice(&RES_HEADER_SIZE.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // TYPE ordinal marker
    out.extend_from_slice(&type_id.to_le_bytes()); // TYPE id
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // NAME ordinal marker
    out.extend_from_slice(&name_id.to_le_bytes()); // NAME id
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes()); // MemoryFlags
    out.extend_from_slice(&language_id.to_le_bytes()); // LanguageId
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);

    let pad = (4 - (data.len() % 4)) % 4;
    for _ in 0..pad {
        out.push(0);
    }
}

/// Reads a little-endian `u16` at byte offset `offset`.
fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

/// Reads a little-endian `u32` at byte offset `offset`.
fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}
