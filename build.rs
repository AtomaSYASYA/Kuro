//! Generates Kuro's Logo #02 ("Vinyl Glitch") Windows icon at build time
//! with zero external tools (`windres`/`rc.exe`) or extra crates:
//! - `assets/kuro.ico` (standard multi-resolution icon)
//! - `assets/kuro.res` (standard Win32 binary resource file)
//! - `$OUT_DIR/kuro_icon.o` (x86_64 COFF `.rsrc` object linked directly by `rust-lld`)

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const SIZES: &[u32] = &[16, 32, 48, 64, 256];

const BG_RGB: (f32, f32, f32) = (0.0, 0.0, 0.0); // #000000
const FG_RGB: (f32, f32, f32) = (245.0, 245.0, 245.0); // #F5F5F5 (Mono)

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    // Render Logo #02 ("Vinyl Glitch") with 4x4 supersampling.
    // Use 32-bit BGRA DIB for 16..=64 (maximum Windows GDI compatibility) and PNG for 256.
    let mut payloads: Vec<(u32, Vec<u8>)> = Vec::with_capacity(SIZES.len());
    for &size in SIZES {
        let rgba = render_vinyl_glitch_rgba(size);
        let bytes = if size >= 256 {
            encode_png_rgba(size, size, &rgba)
        } else {
            encode_ico_dib_bgra(size, size, &rgba)
        };
        payloads.push((size, bytes));
    }

    // Write assets/kuro.ico and assets/kuro.res for shortcuts / external tooling.
    let assets_dir = manifest_dir.join("assets");
    let _ = fs::create_dir_all(&assets_dir);
    let ico_path = assets_dir.join("kuro.ico");
    let res_path = assets_dir.join("kuro.res");
    let ico_bytes = build_ico(&payloads);
    let res_bytes = build_win32_res(&payloads);
    write_if_changed(&ico_path, &ico_bytes);
    write_if_changed(&res_path, &res_bytes);

    // Emit native x86_64 COFF `.rsrc` object and link it straight into kuro.exe via rust-lld.
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_arch == "x86_64" {
        let obj_path = out_dir.join("kuro_icon.o");
        let coff_bytes = build_coff_rsrc_x64(&payloads);
        fs::write(&obj_path, coff_bytes).expect("failed to write kuro_icon.o");
        println!("cargo:rustc-link-arg-bin=kuro={}", obj_path.display());
    }
}

fn write_if_changed(path: &Path, data: &[u8]) {
    if fs::read(path).ok().as_deref() == Some(data) {
        return;
    }
    let _ = fs::write(path, data);
}

fn render_vinyl_glitch_rgba(size: u32) -> Vec<u8> {
    // Exact flat/butt-cap analytic geometry matching `src/main.rs::build_vinyl_glitch_icon()`
    // scaled cleanly from the 64x64 reference space to any icon resolution, in pure Mono (#F5F5F5 on #000000).
    let s = size as f32;
    let half = s * 0.5;
    let scale = 64.0 / s;
    let inv_s2 = std::f32::consts::FRAC_1_SQRT_2;

    // Subtle crisp frame on larger icons so OLED black stands out cleanly on dark wallpapers.
    let frame_border = if size >= 48 { (s * 0.012).max(1.0) } else { 0.0 };
    let frame_rgb = (38.0_f32, 38.0_f32, 38.0_f32);

    // Slightly boost dot visibility at 16x16 so it never collapses to a faint pixel.
    let dot_r = if size <= 16 { 5.8_f32 } else { 4.9_f32 };

    let ss = 4usize;
    let inv_samples = 1.0 / ((ss * ss) as f32);
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);

    for py in 0..size {
        for px in 0..size {
            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;

            for sy in 0..ss {
                let py_sub = py as f32 + (sy as f32 + 0.5) / ss as f32;
                let y = (py_sub - half) * scale;
                for sx in 0..ss {
                    let px_sub = px as f32 + (sx as f32 + 0.5) / ss as f32;
                    let x = (px_sub - half) * scale;

                    let r = (x * x + y * y).sqrt();
                    let slash = (x + y) * inv_s2;

                    let mut col = BG_RGB;
                    if frame_border > 0.0
                        && (px_sub < frame_border
                            || px_sub > s - frame_border
                            || py_sub < frame_border
                            || py_sub > s - frame_border)
                    {
                        col = frame_rgb;
                    }

                    // Razor-sharp flat/butt-cap ring arcs & diagonal glitch chords + white Mono center dot.
                    if r <= dot_r
                        || (r >= 17.6 && r <= 23.4 && slash.abs() >= 3.4)
                        || (r >= 10.2 && r <= 21.8 && (slash.abs() - 4.3).abs() <= 1.05)
                    {
                        col = FG_RGB;
                    }

                    acc_r += col.0;
                    acc_g += col.1;
                    acc_b += col.2;
                }
            }

            rgba.push((acc_r * inv_samples).round().clamp(0.0, 255.0) as u8);
            rgba.push((acc_g * inv_samples).round().clamp(0.0, 255.0) as u8);
            rgba.push((acc_b * inv_samples).round().clamp(0.0, 255.0) as u8);
            rgba.push(255u8);
        }
    }

    rgba
}

/// Encodes a 32-bit BGRA bottom-up Windows ICO DIB (BITMAPINFOHEADER + XOR pixels + AND mask).
fn encode_ico_dib_bgra(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    let and_stride = ((w + 31) / 32) * 4;
    let xor_size = w * h * 4;
    let and_size = and_stride * h;
    let mut out = Vec::with_capacity((40 + xor_size + and_size) as usize);

    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(w as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&((h * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&xor_size.to_le_bytes()); // biSizeImage
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    // Bottom-up BGRA pixels.
    for y in (0..h).rev() {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            out.push(rgba[idx + 2]);
            out.push(rgba[idx + 1]);
            out.push(rgba[idx]);
            out.push(rgba[idx + 3]);
        }
    }

    // AND mask (all opaque -> zeroes).
    out.resize(out.len() + and_size as usize, 0);
    out
}

/// Encodes a valid standard RGBA PNG using uncompressed zlib stored blocks (zero external crates).
fn encode_png_rgba(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(((w * 4 + 1) * h) as usize);
    let row_bytes = (w * 4) as usize;
    for y in 0..h as usize {
        raw.push(0); // filter type None
        let start = y * row_bytes;
        raw.extend_from_slice(&rgba[start..start + row_bytes]);
    }

    let mut zlib = Vec::with_capacity(raw.len() + 64);
    zlib.push(0x78); // CMF: deflate, 32K window
    zlib.push(0x01); // FLG: check bits ok, no dict, fastest
    let mut offset = 0usize;
    while offset < raw.len() {
        let chunk_len = (raw.len() - offset).min(65535);
        let bfinal = u8::from(offset + chunk_len >= raw.len());
        zlib.push(bfinal); // BFINAL | BTYPE=00 (stored)
        let len_u16 = chunk_len as u16;
        zlib.extend_from_slice(&len_u16.to_le_bytes());
        zlib.extend_from_slice(&(!len_u16).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // color type RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);
    png
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut crc = crc32_update(0xFFFF_FFFF, chunk_type);
    crc = crc32_update(crc, data);
    out.extend_from_slice(&(!crc).to_be_bytes());
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn build_group_icon_dir(payloads: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 + payloads.len() * 14);
    out.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    out.extend_from_slice(&1u16.to_le_bytes()); // idType = ICON
    out.extend_from_slice(&(payloads.len() as u16).to_le_bytes()); // idCount
    for (idx, (size, bytes)) in payloads.iter().enumerate() {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.push(dim);
        out.push(dim);
        out.push(0); // bColorCount
        out.push(0); // bReserved
        out.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
        out.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes()); // dwBytesInRes
        out.extend_from_slice(&((idx + 1) as u16).to_le_bytes()); // nID
    }
    out
}

fn build_ico(payloads: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let header_len = 6 + payloads.len() * 16;
    let mut offset = header_len as u32;
    let mut out = Vec::with_capacity(header_len + payloads.iter().map(|(_, b)| b.len()).sum::<usize>());

    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(payloads.len() as u16).to_le_bytes());

    for (size, bytes) in payloads {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.push(dim);
        out.push(dim);
        out.push(0);
        out.push(0);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += bytes.len() as u32;
    }

    for (_, bytes) in payloads {
        out.extend_from_slice(bytes);
    }
    out
}

fn build_win32_res(payloads: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    // Required 32-byte null resource header.
    push_res_entry(&mut out, 0, 0, &[], 0, 0);

    for (idx, (_, bytes)) in payloads.iter().enumerate() {
        push_res_entry(&mut out, 3, (idx + 1) as u16, bytes, 0x1010, 0x0409);
    }

    let group_dir = build_group_icon_dir(payloads);
    push_res_entry(&mut out, 14, 1, &group_dir, 0x1030, 0x0409);
    out
}

fn push_res_entry(
    out: &mut Vec<u8>,
    res_type: u16,
    res_id: u16,
    data: &[u8],
    mem_flags: u16,
    lang_id: u16,
) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // TYPE ordinal marker
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // NAME ordinal marker
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&mem_flags.to_le_bytes());
    out.extend_from_slice(&lang_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

/// Builds a minimal x86_64 COFF object file containing a `.rsrc` section with
/// `RT_ICON` (type 3, IDs 1..=N) and `RT_GROUP_ICON` (type 14, ID 1).
fn build_coff_rsrc_x64(payloads: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let n_icons = payloads.len();
    let group_dir = build_group_icon_dir(payloads);

    // Directory layout offsets inside `.rsrc`:
    //   Root dir (2 types: 3, 14):                     16 + 2 * 8  = 32
    //   Type 3 (RT_ICON) dir (n_icons IDs):            16 + n_icons * 8
    //   Type 14 (RT_GROUP_ICON) dir (1 ID):            16 + 1 * 8  = 24
    //   Lang dirs (n_icons + 1, each 1 lang 0x0409):   (n_icons + 1) * 24
    //   Data entries (n_icons + 1, each 16 bytes):     (n_icons + 1) * 16
    //   Raw payloads (each 4-byte aligned)
    let root_off = 0usize;
    let type3_off = root_off + 16 + 2 * 8;
    let type14_off = type3_off + 16 + n_icons * 8;
    let lang_base_off = type14_off + 16 + 8;
    let total_items = n_icons + 1;
    let data_entry_base_off = lang_base_off + total_items * 24;
    let payload_base_off = data_entry_base_off + total_items * 16;

    let mut rsrc = vec![0u8; payload_base_off];
    let mut reloc_offsets = Vec::with_capacity(total_items);

    let write_u16 = |buf: &mut [u8], off: usize, v: u16| {
        buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
    };
    let write_u32 = |buf: &mut [u8], off: usize, v: u32| {
        buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    };
    let write_dir_hdr = |buf: &mut [u8], off: usize, num_ids: u16| {
        write_u16(buf, off + 12, 0); // NumberOfNamedEntries
        write_u16(buf, off + 14, num_ids); // NumberOfIdEntries
    };
    let write_dir_entry = |buf: &mut [u8], off: usize, id: u32, target: u32, is_subdir: bool| {
        write_u32(buf, off, id);
        write_u32(buf, off + 4, if is_subdir { target | 0x8000_0000 } else { target });
    };

    // Root directory: RT_ICON (3), RT_GROUP_ICON (14) — ascending order!
    write_dir_hdr(&mut rsrc, root_off, 2);
    write_dir_entry(&mut rsrc, root_off + 16, 3, type3_off as u32, true);
    write_dir_entry(&mut rsrc, root_off + 24, 14, type14_off as u32, true);

    // Type 3 directory (RT_ICON): IDs 1..=n_icons
    write_dir_hdr(&mut rsrc, type3_off, n_icons as u16);
    for i in 0..n_icons {
        let lang_off = lang_base_off + i * 24;
        write_dir_entry(
            &mut rsrc,
            type3_off + 16 + i * 8,
            (i + 1) as u32,
            lang_off as u32,
            true,
        );
    }

    // Type 14 directory (RT_GROUP_ICON): ID 1
    write_dir_hdr(&mut rsrc, type14_off, 1);
    let group_lang_off = lang_base_off + n_icons * 24;
    write_dir_entry(&mut rsrc, type14_off + 16, 1, group_lang_off as u32, true);

    // Append payloads + populate language dirs and data entries.
    for i in 0..total_items {
        let bytes = if i < n_icons {
            &payloads[i].1[..]
        } else {
            &group_dir[..]
        };

        let lang_off = lang_base_off + i * 24;
        let entry_off = data_entry_base_off + i * 16;
        let data_off = rsrc.len() as u32;

        write_dir_hdr(&mut rsrc, lang_off, 1);
        write_dir_entry(&mut rsrc, lang_off + 16, 0x0409, entry_off as u32, false);

        // IMAGE_RESOURCE_DATA_ENTRY: OffsetToData holds section-relative offset for ADDR32NB.
        write_u32(&mut rsrc, entry_off, data_off);
        write_u32(&mut rsrc, entry_off + 4, bytes.len() as u32);
        write_u32(&mut rsrc, entry_off + 8, 0); // CodePage
        write_u32(&mut rsrc, entry_off + 12, 0); // Reserved
        reloc_offsets.push(entry_off as u32);

        rsrc.extend_from_slice(bytes);
        while rsrc.len() % 4 != 0 {
            rsrc.push(0);
        }
    }

    // COFF File Header (20) + Section Header (40) + .rsrc + relocs (10 each) + 1 symbol (18) + strtab (4)
    let sec_raw_off = 60u32;
    let sec_raw_len = rsrc.len() as u32;
    let reloc_off = sec_raw_off + sec_raw_len;
    let num_relocs = reloc_offsets.len() as u16;
    let symtab_off = reloc_off + (reloc_offsets.len() as u32) * 10;

    let mut obj = Vec::with_capacity((symtab_off + 22) as usize);

    // IMAGE_FILE_HEADER
    obj.extend_from_slice(&0x8664u16.to_le_bytes()); // Machine = AMD64
    obj.extend_from_slice(&1u16.to_le_bytes()); // NumberOfSections
    obj.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp
    obj.extend_from_slice(&symtab_off.to_le_bytes()); // PointerToSymbolTable
    obj.extend_from_slice(&1u32.to_le_bytes()); // NumberOfSymbols
    obj.extend_from_slice(&0u16.to_le_bytes()); // SizeOfOptionalHeader
    obj.extend_from_slice(&0u16.to_le_bytes()); // Characteristics

    // IMAGE_SECTION_HEADER (`.rsrc`)
    obj.extend_from_slice(b".rsrc\0\0\0");
    obj.extend_from_slice(&0u32.to_le_bytes()); // VirtualSize
    obj.extend_from_slice(&0u32.to_le_bytes()); // VirtualAddress
    obj.extend_from_slice(&sec_raw_len.to_le_bytes()); // SizeOfRawData
    obj.extend_from_slice(&sec_raw_off.to_le_bytes()); // PointerToRawData
    obj.extend_from_slice(&reloc_off.to_le_bytes()); // PointerToRelocations
    obj.extend_from_slice(&0u32.to_le_bytes()); // PointerToLinenumbers
    obj.extend_from_slice(&num_relocs.to_le_bytes()); // NumberOfRelocations
    obj.extend_from_slice(&0u16.to_le_bytes()); // NumberOfLinenumbers
    obj.extend_from_slice(&0x4000_0040u32.to_le_bytes()); // CNT_INITIALIZED_DATA | MEM_READ

    // Raw `.rsrc` bytes.
    obj.extend_from_slice(&rsrc);

    // Relocations: IMAGE_REL_AMD64_ADDR32NB (0x0003) -> symbol index 0 (`.rsrc`).
    for va in reloc_offsets {
        obj.extend_from_slice(&va.to_le_bytes());
        obj.extend_from_slice(&0u32.to_le_bytes()); // SymbolTableIndex = 0
        obj.extend_from_slice(&0x0003u16.to_le_bytes()); // IMAGE_REL_AMD64_ADDR32NB
    }

    // Symbol table: 1 static section symbol for `.rsrc`.
    obj.extend_from_slice(b".rsrc\0\0\0");
    obj.extend_from_slice(&0u32.to_le_bytes()); // Value
    obj.extend_from_slice(&1i16.to_le_bytes()); // SectionNumber (1-based)
    obj.extend_from_slice(&0u16.to_le_bytes()); // Type
    obj.push(3u8); // IMAGE_SYM_CLASS_STATIC
    obj.push(0u8); // NumberOfAuxSymbols

    // Empty string table (4-byte size = 4).
    obj.extend_from_slice(&4u32.to_le_bytes());

    obj
}
