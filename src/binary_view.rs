use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::dir_view::{format_file_size, reveal_in_finder};

pub const HEX_PAGE_SIZE: usize = 4096;
const PROBE_HEADER_BYTES: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryKind {
    Video,
    Audio,
    Image { gpui_native: bool },
    Wasm,
    Other,
}

impl BinaryKind {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Video => "VIDEO",
            Self::Audio => "AUDIO",
            Self::Image { .. } => "IMAGE",
            Self::Wasm => "WASM",
            Self::Other => "BINARY",
        }
    }

    pub fn kind_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Image { .. } => "image",
            Self::Wasm => "wasm",
            Self::Other => "binary",
        }
    }

    pub fn has_overview(self) -> bool {
        !matches!(self, Self::Other)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinaryTab {
    Overview,
    Hex,
}

fn read_header_sample(path: &Path, max_bytes: usize) -> Vec<u8> {
    let Ok(f) = File::open(path) else {
        return Vec::new();
    };
    let mut buf = Vec::with_capacity(max_bytes.min(PROBE_HEADER_BYTES));
    let _ = f.take(max_bytes as u64).read_to_end(&mut buf);
    buf
}

/// Fast, bounded binary file detection (reads at most 8 KB).
/// Returns `None` for normal UTF-8 text files (including `.svg` and empty 0-byte text files).
pub fn probe_binary_file(path: &Path) -> Option<BinaryKind> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "mp4" | "mov" | "m4v" | "mkv" | "webm" | "avi" | "flv" | "wmv" | "ts" | "m2ts" | "3gp" => {
            return Some(BinaryKind::Video);
        }
        "mp3" | "wav" | "m4a" | "aac" | "flac" | "ogg" | "opus" | "aiff" | "caf" => {
            return Some(BinaryKind::Audio);
        }
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ico" | "tif" | "tiff" | "avif"
        | "tga" | "qoi" => {
            return Some(BinaryKind::Image { gpui_native: true });
        }
        "icns" | "heic" | "heif" => {
            return Some(BinaryKind::Image { gpui_native: false });
        }
        "wasm" => {
            return Some(BinaryKind::Wasm);
        }
        "pdf" | "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "7z" | "dmg" | "pkg"
        | "exe" | "dll" | "so" | "dylib" | "a" | "o" | "rlib" | "class" | "pyc" | "sqlite"
        | "sqlite3" | "db" | "ttf" | "otf" | "woff" | "woff2" => {
            return Some(BinaryKind::Other);
        }
        _ => {}
    }

    let sample = read_header_sample(path, PROBE_HEADER_BYTES);
    probe_binary_bytes(&sample)
}

pub fn probe_binary_bytes(sample: &[u8]) -> Option<BinaryKind> {
    if sample.is_empty() {
        return None;
    }
    if sample.starts_with(b"\0asm") {
        return Some(BinaryKind::Wasm);
    }
    if sample.starts_with(b"\x89PNG\r\n\x1a\n")
        || sample.starts_with(b"\xff\xd8\xff")
        || sample.starts_with(b"GIF87a")
        || sample.starts_with(b"GIF89a")
        || (sample.len() >= 12 && &sample[0..4] == b"RIFF" && &sample[8..12] == b"WEBP")
    {
        return Some(BinaryKind::Image { gpui_native: true });
    }
    if sample.len() >= 12 && &sample[4..8] == b"ftyp" {
        let brand = &sample[8..12];
        if brand == b"heic" || brand == b"heix" || brand == b"mif1" {
            return Some(BinaryKind::Image { gpui_native: false });
        }
        if brand == b"avif" || brand == b"avis" {
            return Some(BinaryKind::Image { gpui_native: true });
        }
        return Some(BinaryKind::Video);
    }
    if sample.contains(&0) {
        return Some(BinaryKind::Other);
    }
    match std::str::from_utf8(sample) {
        Ok(_) => None,
        // Valid UTF-8 truncated mid-codepoint at the 8 KB buffer boundary:
        Err(e) if e.error_len().is_none() => None,
        Err(_) => Some(BinaryKind::Other),
    }
}

pub fn detect_magic_summary(sample: &[u8], kind: BinaryKind) -> String {
    if sample.starts_with(b"\0asm") {
        if sample.len() >= 8 {
            let ver = u32::from_le_bytes([sample[4], sample[5], sample[6], sample[7]]);
            return format!("WebAssembly v{ver}");
        }
        return "WebAssembly".into();
    }
    if sample.starts_with(b"%PDF-") {
        return "PDF Document".into();
    }
    if sample.starts_with(b"PK\x03\x04") || sample.starts_with(b"PK\x05\x06") {
        return "ZIP Archive".into();
    }
    if sample.starts_with(b"\x1f\x8b") {
        return "Gzip Archive".into();
    }
    if sample.starts_with(b"\x7fELF") {
        return "ELF Executable / Object".into();
    }
    if sample.starts_with(&[0xcf, 0xfa, 0xed, 0xfe])
        || sample.starts_with(&[0xce, 0xfa, 0xed, 0xfe])
        || sample.starts_with(&[0xfe, 0xed, 0xfa, 0xcf])
    {
        return "Mach-O Binary".into();
    }
    if sample.starts_with(&[0xca, 0xfe, 0xba, 0xbe]) {
        return "Mach-O Universal / Java Class".into();
    }
    if sample.starts_with(b"SQLite format 3\0") {
        return "SQLite 3 Database".into();
    }
    if sample.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "PNG Image".into();
    }
    if sample.starts_with(b"\xff\xd8\xff") {
        return "JPEG Image".into();
    }
    if sample.starts_with(b"GIF87a") || sample.starts_with(b"GIF89a") {
        return "GIF Image".into();
    }
    if sample.len() >= 12 && &sample[0..4] == b"RIFF" && &sample[8..12] == b"WEBP" {
        return "WebP Image".into();
    }
    if sample.len() >= 12 && &sample[4..8] == b"ftyp" {
        return "ISO Media / MP4 / QuickTime".into();
    }
    match kind {
        BinaryKind::Video => "Video File".into(),
        BinaryKind::Audio => "Audio File".into(),
        BinaryKind::Image { .. } => "Image File".into(),
        BinaryKind::Wasm => "WebAssembly".into(),
        BinaryKind::Other => "Binary Data".into(),
    }
}

// --- Pure-Rust WebAssembly Section / Import / Export Inspector ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmSectionInfo {
    pub id: u8,
    pub kind_name: &'static str,
    pub custom_name: Option<String>,
    pub offset: u64,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmImportInfo {
    pub module: String,
    pub field: String,
    pub kind: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmExportInfo {
    pub name: String,
    pub kind: &'static str,
    pub index: u32,
}

#[derive(Debug, Clone)]
pub struct WasmSummary {
    pub version: u32,
    pub sections: Vec<WasmSectionInfo>,
    pub imports: Vec<WasmImportInfo>,
    pub total_imports: usize,
    pub exports: Vec<WasmExportInfo>,
    pub total_exports: usize,
    pub func_count: Option<u32>,
}

fn wasm_section_name(id: u8) -> &'static str {
    match id {
        0 => "Custom",
        1 => "Type",
        2 => "Import",
        3 => "Function",
        4 => "Table",
        5 => "Memory",
        6 => "Global",
        7 => "Export",
        8 => "Start",
        9 => "Element",
        10 => "Code",
        11 => "Data",
        12 => "DataCount",
        _ => "Unknown",
    }
}

fn wasm_desc_kind(b: u8) -> &'static str {
    match b {
        0x00 => "func",
        0x01 => "table",
        0x02 => "memory",
        0x03 => "global",
        0x04 => "tag",
        _ => "other",
    }
}

fn read_uleb128_from_reader<R: Read>(r: &mut R) -> Result<(u32, u64), String> {
    let mut result: u32 = 0;
    let mut shift: u32 = 0;
    let mut bytes_read: u64 = 0;
    loop {
        let mut b = [0u8; 1];
        r.read_exact(&mut b).map_err(|e| format!("Unexpected EOF in LEB128: {e}"))?;
        bytes_read += 1;
        let byte = b[0];
        if shift >= 35 {
            return Err("LEB128 overflow".into());
        }
        result |= ((byte & 0x7f) as u32) << shift;
        if (byte & 0x80) == 0 {
            return Ok((result, bytes_read));
        }
        shift += 7;
    }
}

struct SliceCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> SliceCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        let b = *self.data.get(self.pos).ok_or_else(|| "Unexpected EOF".to_string())?;
        self.pos += 1;
        Ok(b)
    }

    fn read_uleb128(&mut self) -> Result<u32, String> {
        let mut result: u32 = 0;
        let mut shift: u32 = 0;
        loop {
            let byte = self.read_u8()?;
            if shift >= 35 {
                return Err("LEB128 overflow".into());
            }
            result |= ((byte & 0x7f) as u32) << shift;
            if (byte & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
    }

    fn read_name(&mut self) -> Result<String, String> {
        let len = self.read_uleb128()? as usize;
        let end = self.pos.checked_add(len).ok_or_else(|| "Name length overflow".to_string())?;
        let bytes = self.data.get(self.pos..end).ok_or_else(|| "Truncated name".to_string())?;
        self.pos = end;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    fn skip_limits(&mut self) -> Result<(), String> {
        let flags = self.read_u8()?;
        let _min = self.read_uleb128()?;
        if (flags & 0x01) != 0 {
            let _max = self.read_uleb128()?;
        }
        Ok(())
    }
}

/// Inspect a WebAssembly binary directly via `Read + Seek`, skipping large `Code`/`Data` payloads.
pub fn parse_wasm_summary_reader<R: Read + Seek>(r: &mut R, total_len: u64) -> Result<WasmSummary, String> {
    let mut header = [0u8; 8];
    r.read_exact(&mut header)
        .map_err(|_| "File is smaller than 8-byte WebAssembly header".to_string())?;
    if &header[0..4] != b"\0asm" {
        return Err("Missing `\\0asm` WebAssembly magic header".into());
    }
    let version = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);

    let mut sections = Vec::new();
    let mut imports = Vec::new();
    let mut total_imports = 0usize;
    let mut exports = Vec::new();
    let mut total_exports = 0usize;
    let mut func_count = None;

    const MAX_INSPECT_SECTION: u64 = 2 * 1024 * 1024;

    loop {
        let sec_offset = r.stream_position().map_err(|e| e.to_string())?;
        if sec_offset >= total_len {
            break;
        }
        let mut id_buf = [0u8; 1];
        if r.read_exact(&mut id_buf).is_err() {
            break;
        }
        let id = id_buf[0];
        let (sec_size_u32, _) = read_uleb128_from_reader(r)?;
        let sec_size = sec_size_u32 as u64;
        let payload_start = r.stream_position().map_err(|e| e.to_string())?;
        let payload_end = payload_start.saturating_add(sec_size);
        if payload_end > total_len {
            return Err(format!(
                "Section {} at 0x{:x} declares {} bytes beyond EOF",
                wasm_section_name(id),
                sec_offset,
                sec_size
            ));
        }

        let mut custom_name = None;

        match id {
            0 if sec_size > 0 => {
                // Custom section: decode just the leading name (cap at 512 bytes).
                let to_read = sec_size.min(512) as usize;
                let mut buf = vec![0u8; to_read];
                if r.read_exact(&mut buf).is_ok() {
                    let mut cur = SliceCursor::new(&buf);
                    if let Ok(name) = cur.read_name() {
                        custom_name = Some(name);
                    }
                }
            }
            2 if sec_size <= MAX_INSPECT_SECTION => {
                let mut buf = vec![0u8; sec_size as usize];
                if r.read_exact(&mut buf).is_ok() {
                    let mut cur = SliceCursor::new(&buf);
                    if let Ok(count) = cur.read_uleb128() {
                        total_imports = count as usize;
                        for _ in 0..count {
                            let Ok(module) = cur.read_name() else { break };
                            let Ok(field) = cur.read_name() else { break };
                            let Ok(kind_byte) = cur.read_u8() else { break };
                            let kind = wasm_desc_kind(kind_byte);
                            // Advance past import descriptor payload
                            let skip_ok = match kind_byte {
                                0x00 => cur.read_uleb128().is_ok(),
                                0x01 => cur.read_u8().is_ok() && cur.skip_limits().is_ok(),
                                0x02 => cur.skip_limits().is_ok(),
                                0x03 => cur.read_u8().is_ok() && cur.read_u8().is_ok(),
                                0x04 => cur.read_u8().is_ok() && cur.read_uleb128().is_ok(),
                                _ => false,
                            };
                            if imports.len() < 120 {
                                imports.push(WasmImportInfo {
                                    module,
                                    field,
                                    kind,
                                });
                            }
                            if !skip_ok {
                                break;
                            }
                        }
                    }
                }
            }
            3 | 10 if sec_size > 0 => {
                // Function / Code section: first LEB128 is the function count.
                if let Ok((count, _)) = read_uleb128_from_reader(r) {
                    func_count = Some(count);
                }
            }
            7 if sec_size <= MAX_INSPECT_SECTION => {
                let mut buf = vec![0u8; sec_size as usize];
                if r.read_exact(&mut buf).is_ok() {
                    let mut cur = SliceCursor::new(&buf);
                    if let Ok(count) = cur.read_uleb128() {
                        total_exports = count as usize;
                        for _ in 0..count {
                            let Ok(name) = cur.read_name() else { break };
                            let Ok(kind_byte) = cur.read_u8() else { break };
                            let Ok(index) = cur.read_uleb128() else { break };
                            if exports.len() < 200 {
                                exports.push(WasmExportInfo {
                                    name,
                                    kind: wasm_desc_kind(kind_byte),
                                    index,
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        sections.push(WasmSectionInfo {
            id,
            kind_name: wasm_section_name(id),
            custom_name,
            offset: sec_offset,
            size: sec_size,
        });

        r.seek(SeekFrom::Start(payload_end))
            .map_err(|e| e.to_string())?;
    }

    Ok(WasmSummary {
        version,
        sections,
        imports,
        total_imports,
        exports,
        total_exports,
        func_count,
    })
}

pub fn parse_wasm_file(path: &Path) -> Result<WasmSummary, String> {
    let mut f = File::open(path).map_err(|e| format!("Failed to open file: {e}"))?;
    let total_len = f.metadata().map(|m| m.len()).unwrap_or(0);
    parse_wasm_summary_reader(&mut f, total_len)
}

// --- Paginated Hex View Helpers ---

pub fn read_hex_page(path: &Path, offset: u64, len: usize) -> Vec<u8> {
    let Ok(mut f) = File::open(path) else {
        return Vec::new();
    };
    if f.seek(SeekFrom::Start(offset)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::with_capacity(len);
    let _ = f.take(len as u64).read_to_end(&mut buf);
    buf
}

pub fn format_hex_row(offset: u64, chunk: &[u8]) -> (String, String, String) {
    let addr = format!("{offset:08x}");
    let mut hex = String::with_capacity(49);
    let mut ascii = String::with_capacity(16);
    for i in 0..16 {
        if i == 8 {
            hex.push(' ');
        }
        if let Some(&b) = chunk.get(i) {
            hex.push_str(&format!("{b:02x}"));
            if i < 15 {
                hex.push(' ');
            }
            if (0x20..=0x7e).contains(&b) {
                ascii.push(b as char);
            } else {
                ascii.push('.');
            }
        } else {
            hex.push_str("  ");
            if i < 15 {
                hex.push(' ');
            }
        }
    }
    (addr, hex, ascii)
}

pub fn format_hex_snippet(bytes: &[u8], max_rows: usize) -> String {
    let mut lines = Vec::new();
    for (i, chunk) in bytes.chunks(16).take(max_rows).enumerate() {
        let (addr, hex, ascii) = format_hex_row((i * 16) as u64, chunk);
        lines.push(format!("{addr}  {hex}  |{ascii}|"));
    }
    lines.join("\n")
}

fn parse_offset_input(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

// --- Async macOS Media Metadata & Thumbnail Probe ---

#[derive(Debug, Clone, Default)]
struct MediaProbeResult {
    duration: Option<String>,
    dimensions: Option<String>,
    codecs: Option<String>,
    thumbnail_png: Option<PathBuf>,
}

fn format_duration_secs(secs_f: f64) -> String {
    let total = secs_f.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn probe_macos_media_sync(path: &Path, want_thumbnail: bool) -> MediaProbeResult {
    let mut result = MediaProbeResult::default();

    // Spotlight metadata via built-in /usr/bin/mdls
    if let Ok(out) = Command::new("/usr/bin/mdls")
        .args([
            "-name",
            "kMDItemDurationSeconds",
            "-name",
            "kMDItemPixelWidth",
            "-name",
            "kMDItemPixelHeight",
            "-name",
            "kMDItemCodecs",
        ])
        .arg(path)
        .output()
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut width: Option<String> = None;
        let mut height: Option<String> = None;
        let mut in_codecs = false;
        let mut codecs_vec: Vec<String> = Vec::new();

        for line in stdout.lines() {
            let trimmed = line.trim();
            if in_codecs {
                if trimmed == ")" {
                    in_codecs = false;
                } else {
                    let cleaned = trimmed.trim_matches(|c| c == ',' || c == '"' || c == ' ');
                    if !cleaned.is_empty() {
                        codecs_vec.push(cleaned.to_string());
                    }
                }
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim();
                let val = v.trim();
                if val == "(null)" {
                    continue;
                }
                match key {
                    "kMDItemDurationSeconds" => {
                        if let Ok(secs) = val.parse::<f64>() {
                            result.duration = Some(format_duration_secs(secs));
                        }
                    }
                    "kMDItemPixelWidth" => width = Some(val.to_string()),
                    "kMDItemPixelHeight" => height = Some(val.to_string()),
                    "kMDItemCodecs" => {
                        if val == "(" {
                            in_codecs = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if let (Some(w), Some(h)) = (width, height) {
            result.dimensions = Some(format!("{w} × {h}"));
        }
        if !codecs_vec.is_empty() {
            result.codecs = Some(codecs_vec.join(", "));
        }
    }

    // Generate thumbnail frame via macOS Quick Look (qlmanage -t)
    if want_thumbnail {
        let thumb_dir = std::env::temp_dir().join(format!("sapium-thumbs-{}", std::process::id()));
        if fs::create_dir_all(&thumb_dir).is_ok()
            && let Ok(out) = Command::new("/usr/bin/qlmanage")
                .args(["-t", "-s", "640", "-o"])
                .arg(&thumb_dir)
                .arg(path)
                .output()
            && out.status.success()
            && let Some(fname) = path.file_name().and_then(|n| n.to_str())
        {
            let expected = thumb_dir.join(format!("{fname}.png"));
            if expected.is_file() {
                result.thumbnail_png = Some(expected);
            }
        }
    }

    result
}

// --- BinaryPreviewView ---

pub struct BinaryPreviewView {
    path: PathBuf,
    kind: BinaryKind,
    tab: BinaryTab,
    file_size: u64,
    magic_summary: String,
    wasm_summary: Option<Result<WasmSummary, String>>,
    media_probe: MediaProbeResult,
    hex_offset: u64,
    hex_bytes: Vec<u8>,
    jump_input: Entity<InputState>,
    _subs: Vec<Subscription>,
}

impl BinaryPreviewView {
    pub fn context_info(&self, tab_ref: String, title: String) -> crate::ipc::ActiveFeatureStateDto {
        let sub_tab = match self.tab {
            BinaryTab::Overview => "overview",
            BinaryTab::Hex => "hex",
        };
        let (wasm_sections, wasm_imports, wasm_exports) = match &self.wasm_summary {
            Some(Ok(w)) => (
                Some(w.sections.len()),
                Some(w.total_imports),
                Some(w.total_exports),
            ),
            _ => (None, None, None),
        };
        crate::ipc::ActiveFeatureStateDto::BinaryView {
            tab_ref,
            title,
            path: Some(self.path.display().to_string()),
            binary_kind: self.kind.kind_str().to_string(),
            sub_tab: sub_tab.to_string(),
            file_size: self.file_size,
            magic_summary: self.magic_summary.clone(),
            hex_offset_ref: format!("hex:0x{:08x}", self.hex_offset),
            duration: self.media_probe.duration.clone(),
            dimensions: self.media_probe.dimensions.clone(),
            codecs: self.media_probe.codecs.clone(),
            wasm_sections,
            wasm_imports,
            wasm_exports,
        }
    }

    pub fn short_status_label(&self) -> String {
        match self.tab {
            BinaryTab::Overview => format!("binary:{}", self.kind.kind_str()),
            BinaryTab::Hex => format!("binary:hex@0x{:08x}", self.hex_offset),
        }
    }

    pub fn new(
        path: PathBuf,
        kind: BinaryKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let jump_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Jump offset (0x1000 or 4096)…")
        });
        let jump_sub =
            cx.subscribe_in(&jump_input, window, |this, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let raw = input.read(cx).value().to_string();
                    if let Some(off) = parse_offset_input(&raw) {
                        this.jump_to_offset(off, cx);
                    }
                }
            });

        let tab = if kind.has_overview() {
            BinaryTab::Overview
        } else {
            BinaryTab::Hex
        };

        let mut view = Self {
            path,
            kind,
            tab,
            file_size: 0,
            magic_summary: String::new(),
            wasm_summary: None,
            media_probe: MediaProbeResult::default(),
            hex_offset: 0,
            hex_bytes: Vec::new(),
            jump_input,
            _subs: vec![jump_sub],
        };
        view.load_sync_state();
        view.spawn_media_probe_if_needed(window, cx);
        view
    }

    fn load_sync_state(&mut self) {
        self.file_size = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        let sample = read_header_sample(&self.path, 64);
        self.magic_summary = detect_magic_summary(&sample, self.kind);
        self.wasm_summary = if self.kind == BinaryKind::Wasm {
            Some(parse_wasm_file(&self.path))
        } else {
            None
        };
        self.hex_offset = self.hex_offset.min(self.max_page_offset());
        self.hex_bytes = read_hex_page(&self.path, self.hex_offset, HEX_PAGE_SIZE);
    }

    fn spawn_media_probe_if_needed(&self, window: &mut Window, cx: &mut Context<Self>) {
        let needs_probe = matches!(
            self.kind,
            BinaryKind::Video | BinaryKind::Audio | BinaryKind::Image { gpui_native: false }
        );
        if !needs_probe {
            return;
        }
        let want_thumb = matches!(
            self.kind,
            BinaryKind::Video | BinaryKind::Image { gpui_native: false }
        );
        let path = self.path.clone();
        let weak = cx.entity().downgrade();
        cx.spawn_in(window, async move |_, cx| {
            let probe = cx
                .background_executor()
                .spawn(async move { probe_macos_media_sync(&path, want_thumb) })
                .await;
            let _ = cx.update(|_, cx| {
                if let Some(entity) = weak.upgrade() {
                    entity.update(cx, |this, cx| {
                        this.media_probe = probe;
                        cx.notify();
                    });
                }
            });
        })
        .detach();
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.load_sync_state();
        cx.notify();
    }

    fn max_page_offset(&self) -> u64 {
        if self.file_size == 0 {
            return 0;
        }
        let page = HEX_PAGE_SIZE as u64;
        ((self.file_size - 1) / page) * page
    }

    fn jump_to_offset(&mut self, offset: u64, cx: &mut Context<Self>) {
        let aligned = (offset / 16) * 16;
        let clamped = if self.file_size == 0 {
            0
        } else {
            aligned.min(self.file_size.saturating_sub(1) / 16 * 16)
        };
        self.hex_offset = clamped;
        self.hex_bytes = read_hex_page(&self.path, self.hex_offset, HEX_PAGE_SIZE);
        cx.notify();
    }

    fn open_in_system_app(&self) {
        let _ = Command::new("open").arg(&self.path).spawn();
    }

    fn open_quick_look(&self) {
        let _ = Command::new("/usr/bin/qlmanage")
            .arg("-p")
            .arg(&self.path)
            .spawn();
    }

    fn render_media_overview(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let tab_bar = theme.tab_bar;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let secondary = theme.secondary;
        let muted = theme.muted;

        let is_video = self.kind == BinaryKind::Video;
        let file_name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("media")
            .to_string();

        let mut meta_items: Vec<String> = vec![
            self.magic_summary.clone(),
            format_file_size(self.file_size),
        ];
        if let Some(dim) = &self.media_probe.dimensions {
            meta_items.push(dim.clone());
        }
        if let Some(dur) = &self.media_probe.duration {
            meta_items.push(dur.clone());
        }
        if let Some(codecs) = &self.media_probe.codecs {
            meta_items.push(codecs.clone());
        }

        let primary_label = if is_video {
            "Play in System Player"
        } else {
            "Play Audio in System App"
        };

        div()
            .id("binary-media-overview")
            .flex_1()
            .overflow_y_scroll()
            .p_6()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(640.0))
                    .rounded_lg()
                    .border_1()
                    .border_color(border.opacity(0.8))
                    .bg(tab_bar.opacity(0.65))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .when_some(self.media_probe.thumbnail_png.clone(), |el, thumb| {
                        el.child(
                            div()
                                .w_full()
                                .h(px(320.0))
                                .bg(rgb(0x09090b))
                                .border_b_1()
                                .border_color(border.opacity(0.6))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    img(thumb)
                                        .object_fit(ObjectFit::Contain)
                                        .max_w_full()
                                        .max_h(px(320.0)),
                                ),
                        )
                    })
                    .child(
                        div()
                            .p_5()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(fg)
                                            .child(file_name),
                                    )
                                    .child(
                                        div()
                                            .font_family("Menlo")
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .child(meta_items.join(" · ")),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg.opacity(0.8))
                                    .child(
                                        "Playback is delegated to macOS so hardware decoding, audio, and codecs work natively.",
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id("media-play-system-btn")
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .px_3()
                                            .py_1p5()
                                            .rounded_sm()
                                            .border_1()
                                            .border_color(border)
                                            .bg(secondary)
                                            .cursor_pointer()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .hover(move |s| s.bg(muted))
                                            .on_click(cx.listener(|this, _, _, _| {
                                                this.open_in_system_app();
                                            }))
                                            .child(Icon::new(IconName::Play).size(px(12.0)))
                                            .child(primary_label),
                                    )
                                    .child(
                                        div()
                                            .id("media-quick-look-btn")
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .px_2p5()
                                            .py_1p5()
                                            .rounded_sm()
                                            .border_1()
                                            .border_color(border.opacity(0.75))
                                            .cursor_pointer()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .hover(move |s| s.bg(muted.opacity(0.45)).text_color(fg))
                                            .on_click(cx.listener(|this, _, _, _| {
                                                this.open_quick_look();
                                            }))
                                            .child(Icon::new(IconName::Eye).size(px(12.0)))
                                            .child("Quick Look"),
                                    )
                                    .child(
                                        div()
                                            .id("media-reveal-finder-btn")
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .px_2p5()
                                            .py_1p5()
                                            .rounded_sm()
                                            .border_1()
                                            .border_color(border.opacity(0.75))
                                            .cursor_pointer()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .hover(move |s| s.bg(muted.opacity(0.45)).text_color(fg))
                                            .on_click(cx.listener(|this, _, _, _| {
                                                reveal_in_finder(&this.path);
                                            }))
                                            .child(Icon::new(IconName::ExternalLink).size(px(12.0)))
                                            .child("Reveal in Finder"),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_image_overview(&self, gpui_native: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let tab_bar = theme.tab_bar;
        let muted_fg = theme.muted_foreground;

        let image_path = if gpui_native {
            Some(self.path.clone())
        } else {
            self.media_probe.thumbnail_png.clone()
        };

        div()
            .id("binary-image-overview")
            .flex_1()
            .overflow_y_scroll()
            .p_6()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .child(match image_path {
                Some(p) => div()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(border.opacity(0.75))
                    .bg(tab_bar.opacity(0.5))
                    .child(
                        img(p)
                            .object_fit(ObjectFit::Contain)
                            .max_w(px(880.0))
                            .max_h(px(620.0)),
                    )
                    .into_any_element(),
                None => div()
                    .px_4()
                    .py_6()
                    .text_xs()
                    .text_color(muted_fg)
                    .child("Loading macOS preview thumbnail… (or click Quick Look above)")
                    .into_any_element(),
            })
            .into_any_element()
    }

    fn render_wasm_overview(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let tab_bar = theme.tab_bar;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let secondary = theme.secondary;

        let mut content = div()
            .w_full()
            .max_w(px(920.0))
            .mx_auto()
            .py_4()
            .flex()
            .flex_col()
            .gap_4();

        match self.wasm_summary.as_ref() {
            Some(Ok(summary)) => {
                let stats_line = format!(
                    "WebAssembly v{} · {} sections · {} functions · {} imports · {} exports · {}",
                    summary.version,
                    summary.sections.len(),
                    summary
                        .func_count
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "—".into()),
                    summary.total_imports,
                    summary.total_exports,
                    format_file_size(self.file_size),
                );
                content = content.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(border.opacity(0.75))
                        .bg(tab_bar.opacity(0.6))
                        .font_family("Menlo")
                        .text_xs()
                        .text_color(fg)
                        .child(stats_line),
                );

                // Sections table
                let mut sec_table = div()
                    .rounded_md()
                    .border_1()
                    .border_color(border.opacity(0.75))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .px_3()
                            .py_1p5()
                            .bg(tab_bar)
                            .border_b_1()
                            .border_color(border.opacity(0.75))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(muted_fg)
                            .child(div().w(px(48.0)).child("ID"))
                            .child(div().flex_1().child("SECTION"))
                            .child(div().w(px(104.0)).text_right().child("OFFSET"))
                            .child(div().w(px(104.0)).text_right().child("SIZE")),
                    );

                for sec in &summary.sections {
                    let label = match &sec.custom_name {
                        Some(cn) => format!("{} ({cn})", sec.kind_name),
                        None => sec.kind_name.to_string(),
                    };
                    sec_table = sec_table.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .px_3()
                            .py_1()
                            .border_b_1()
                            .border_color(border.opacity(0.35))
                            .font_family("Menlo")
                            .text_xs()
                            .child(div().w(px(48.0)).text_color(muted_fg).child(format!("{}", sec.id)))
                            .child(div().flex_1().text_color(fg).truncate().child(label))
                            .child(
                                div()
                                    .w(px(104.0))
                                    .text_right()
                                    .text_color(muted_fg)
                                    .child(format!("0x{:06x}", sec.offset)),
                            )
                            .child(
                                div()
                                    .w(px(104.0))
                                    .text_right()
                                    .text_color(muted_fg)
                                    .child(format_file_size(sec.size)),
                            ),
                    );
                }
                content = content.child(sec_table);

                // Exports
                if !summary.exports.is_empty() {
                    let mut exp_box = div()
                        .rounded_md()
                        .border_1()
                        .border_color(border.opacity(0.75))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .px_3()
                                .py_1p5()
                                .bg(tab_bar)
                                .border_b_1()
                                .border_color(border.opacity(0.75))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(muted_fg)
                                .child(format!("EXPORTS ({})", summary.total_exports)),
                        );
                    for exp in &summary.exports {
                        exp_box = exp_box.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .px_3()
                                .py_1()
                                .border_b_1()
                                .border_color(border.opacity(0.3))
                                .font_family("Menlo")
                                .text_xs()
                                .child(
                                    div()
                                        .w(px(56.0))
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(secondary)
                                        .text_size(px(10.5))
                                        .text_color(muted_fg)
                                        .child(exp.kind),
                                )
                                .child(div().flex_1().text_color(fg).truncate().child(exp.name.clone()))
                                .child(
                                    div()
                                        .text_color(muted_fg.opacity(0.7))
                                        .child(format!("#{}", exp.index)),
                                ),
                        );
                    }
                    content = content.child(exp_box);
                }

                // Imports
                if !summary.imports.is_empty() {
                    let mut imp_box = div()
                        .rounded_md()
                        .border_1()
                        .border_color(border.opacity(0.75))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .px_3()
                                .py_1p5()
                                .bg(tab_bar)
                                .border_b_1()
                                .border_color(border.opacity(0.75))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(muted_fg)
                                .child(format!("IMPORTS ({})", summary.total_imports)),
                        );
                    for imp in &summary.imports {
                        imp_box = imp_box.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .px_3()
                                .py_1()
                                .border_b_1()
                                .border_color(border.opacity(0.3))
                                .font_family("Menlo")
                                .text_xs()
                                .child(
                                    div()
                                        .w(px(56.0))
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(secondary)
                                        .text_size(px(10.5))
                                        .text_color(muted_fg)
                                        .child(imp.kind),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .text_color(fg)
                                        .truncate()
                                        .child(format!("{}.{}", imp.module, imp.field)),
                                ),
                        );
                    }
                    content = content.child(imp_box);
                }
            }
            Some(Err(err)) => {
                content = content.child(
                    div()
                        .p_4()
                        .rounded_md()
                        .border_1()
                        .border_color(border)
                        .bg(tab_bar.opacity(0.6))
                        .text_xs()
                        .text_color(muted_fg)
                        .child(format!(
                            "Could not parse WebAssembly sections ({err}). Switch to the Hex tab to inspect raw bytes."
                        )),
                );
            }
            None => {}
        }

        div()
            .id("binary-wasm-overview")
            .flex_1()
            .overflow_y_scroll()
            .px_4()
            .child(content)
            .into_any_element()
    }

    fn render_hex_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let tab_bar = theme.tab_bar;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let secondary = theme.secondary;
        let muted = theme.muted;

        let end_off = self.hex_offset + self.hex_bytes.len() as u64;
        let max_off = self.max_page_offset();
        let can_prev = self.hex_offset > 0;
        let can_next = self.hex_offset < max_off;
        let range_label = if self.file_size == 0 {
            "Empty file (0 bytes)".to_string()
        } else {
            format!(
                "0x{:08x} – 0x{:08x} / 0x{:08x} ({})",
                self.hex_offset,
                end_off.saturating_sub(1),
                self.file_size,
                format_file_size(self.file_size)
            )
        };

        let nav_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .px_4()
            .py_1p5()
            .border_b_1()
            .border_color(border.opacity(0.65))
            .bg(tab_bar.opacity(0.45))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .id("hex-first-btn")
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(border.opacity(0.7))
                            .bg(secondary)
                            .cursor_pointer()
                            .text_xs()
                            .text_color(if can_prev { fg } else { muted_fg.opacity(0.4) })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.jump_to_offset(0, cx);
                            }))
                            .child("First"),
                    )
                    .child(
                        div()
                            .id("hex-prev-btn")
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(border.opacity(0.7))
                            .bg(secondary)
                            .cursor_pointer()
                            .text_xs()
                            .text_color(if can_prev { fg } else { muted_fg.opacity(0.4) })
                            .on_click(cx.listener(|this, _, _, cx| {
                                let next = this.hex_offset.saturating_sub(HEX_PAGE_SIZE as u64);
                                this.jump_to_offset(next, cx);
                            }))
                            .child("‹ Prev 4 KB"),
                    )
                    .child(
                        div()
                            .id("hex-next-btn")
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(border.opacity(0.7))
                            .bg(secondary)
                            .cursor_pointer()
                            .text_xs()
                            .text_color(if can_next { fg } else { muted_fg.opacity(0.4) })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let next = (this.hex_offset + HEX_PAGE_SIZE as u64).min(max_off);
                                this.jump_to_offset(next, cx);
                            }))
                            .child("Next 4 KB ›"),
                    )
                    .child(
                        div()
                            .id("hex-last-btn")
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(border.opacity(0.7))
                            .bg(secondary)
                            .cursor_pointer()
                            .text_xs()
                            .text_color(if can_next { fg } else { muted_fg.opacity(0.4) })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.jump_to_offset(max_off, cx);
                            }))
                            .child("Last"),
                    )
                    .child(
                        div()
                            .font_family("Menlo")
                            .text_xs()
                            .text_color(muted_fg)
                            .pl_2()
                            .child(range_label),
                    ),
            )
            .child(
                div()
                    .w(px(210.0))
                    .font_family("Menlo")
                    .child(Input::new(&self.jump_input)),
            );

        let mut rows = div()
            .id("hex-dump-scroll")
            .flex_1()
            .overflow_y_scroll()
            .px_4()
            .py_2()
            .flex()
            .flex_col()
            .gap_0p5()
            .font_family("Menlo")
            .text_xs();

        if self.hex_bytes.is_empty() {
            rows = rows.child(div().py_4().text_color(muted_fg).child("(0 bytes)"));
        } else {
            for (idx, chunk) in self.hex_bytes.chunks(16).enumerate() {
                let row_off = self.hex_offset + (idx * 16) as u64;
                let (addr, hex, ascii) = format_hex_row(row_off, chunk);
                rows = rows.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_4()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .hover(move |s| s.bg(muted.opacity(0.25)))
                        .child(div().text_color(muted_fg.opacity(0.75)).child(addr))
                        .child(div().text_color(fg.opacity(0.92)).child(hex))
                        .child(div().text_color(muted_fg).child(ascii)),
                );
            }
        }

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(nav_bar)
            .child(rows)
            .into_any_element()
    }
}

impl Render for BinaryPreviewView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let tab_bar = theme.tab_bar;
        let border = theme.border;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let secondary = theme.secondary;
        let muted = theme.muted;

        let has_overview = self.kind.has_overview();
        let open_label = match self.kind {
            BinaryKind::Video | BinaryKind::Audio => "Play in System",
            _ => "Open Externally",
        };
        let open_icon = match self.kind {
            BinaryKind::Video | BinaryKind::Audio => IconName::Play,
            _ => IconName::ExternalLink,
        };

        let tab_btn = |id: &'static str,
                       label: &'static str,
                       target: BinaryTab,
                       active: bool,
                       cx: &mut Context<Self>| {
            div()
                .id(id)
                .px_2()
                .py_1()
                .rounded_sm()
                .cursor_pointer()
                .text_xs()
                .bg(if active {
                    secondary
                } else {
                    gpui_kit::transparent_black()
                })
                .border_1()
                .border_color(if active {
                    border
                } else {
                    gpui_kit::transparent_black()
                })
                .text_color(if active { fg } else { muted_fg })
                .hover(move |s| s.bg(muted.opacity(0.5)).text_color(fg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tab = target;
                    cx.notify();
                }))
                .child(label)
        };

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(border.opacity(0.75))
            .bg(tab_bar.opacity(0.65))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(secondary)
                            .border_1()
                            .border_color(border.opacity(0.75))
                            .font_family("Menlo")
                            .text_size(px(10.5))
                            .text_color(fg)
                            .child(self.kind.badge()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .truncate()
                            .child(format!(
                                "{} · {}",
                                self.magic_summary,
                                format_file_size(self.file_size)
                            )),
                    )
                    .when(has_overview, |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_0p5()
                                .pl_2()
                                .child(tab_btn(
                                    "bin-tab-overview",
                                    "Overview",
                                    BinaryTab::Overview,
                                    self.tab == BinaryTab::Overview,
                                    cx,
                                ))
                                .child(tab_btn(
                                    "bin-tab-hex",
                                    "Hex",
                                    BinaryTab::Hex,
                                    self.tab == BinaryTab::Hex,
                                    cx,
                                )),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .id("bin-open-system-btn")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(border)
                            .bg(secondary)
                            .cursor_pointer()
                            .text_xs()
                            .text_color(fg)
                            .hover(move |s| s.bg(muted))
                            .on_click(cx.listener(|this, _, _, _| {
                                this.open_in_system_app();
                            }))
                            .child(Icon::new(open_icon).size(px(11.0)))
                            .child(open_label),
                    )
                    .child(
                        div()
                            .id("bin-quick-look-btn")
                            .p_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_color(muted_fg)
                            .hover(move |s| s.bg(muted.opacity(0.45)).text_color(fg))
                            .tooltip(|window, cx| Tooltip::new("Quick Look").build(window, cx))
                            .on_click(cx.listener(|this, _, _, _| {
                                this.open_quick_look();
                            }))
                            .child(Icon::new(IconName::Eye).size(px(12.0))),
                    )
                    .child(
                        div()
                            .id("bin-reveal-finder-btn")
                            .p_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_color(muted_fg)
                            .hover(move |s| s.bg(muted.opacity(0.45)).text_color(fg))
                            .tooltip(|window, cx| Tooltip::new("Reveal in Finder").build(window, cx))
                            .on_click(cx.listener(|this, _, _, _| {
                                reveal_in_finder(&this.path);
                            }))
                            .child(Icon::new(IconName::FolderOpen).size(px(12.0))),
                    ),
            );

        let body = match self.tab {
            BinaryTab::Hex => self.render_hex_view(cx),
            BinaryTab::Overview => match self.kind {
                BinaryKind::Video | BinaryKind::Audio => self.render_media_overview(cx),
                BinaryKind::Image { gpui_native } => self.render_image_overview(gpui_native, cx),
                BinaryKind::Wasm => self.render_wasm_overview(cx),
                BinaryKind::Other => self.render_hex_view(cx),
            },
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .child(header)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[::core::prelude::v1::test]
    fn probes_binary_vs_utf8_text_accurately() {
        assert_eq!(
            probe_binary_file(Path::new("movie.mp4")),
            Some(BinaryKind::Video)
        );
        assert_eq!(
            probe_binary_file(Path::new("photo.png")),
            Some(BinaryKind::Image { gpui_native: true })
        );
        assert_eq!(
            probe_binary_file(Path::new("module.wasm")),
            Some(BinaryKind::Wasm)
        );
        assert_eq!(probe_binary_bytes(b"\0asm\x01\0\0\0"), Some(BinaryKind::Wasm));
        assert_eq!(probe_binary_bytes(b"abc\0def"), Some(BinaryKind::Other));
        assert_eq!(probe_binary_bytes(b""), None);

        // UTF-8 Chinese text split mid-character at the 8192-byte boundary must still be text (None)
        let mut utf8_buf = vec![b'a'; 8190];
        let ch = "中".as_bytes(); // 3 bytes: 0xe4, 0xb8, 0xad
        utf8_buf.extend_from_slice(&ch[..2]); // truncated at 8192
        assert_eq!(utf8_buf.len(), 8192);
        assert_eq!(probe_binary_bytes(&utf8_buf), None);

        // SVG is XML text, not binary
        let tmp = std::env::temp_dir().join(format!("sapium-svg-test-{}.svg", std::process::id()));
        fs::write(&tmp, "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>").unwrap();
        assert_eq!(probe_binary_file(&tmp), None);
        let _ = fs::remove_file(&tmp);
    }

    #[::core::prelude::v1::test]
    fn parses_valid_wasm_module_sections_imports_and_exports() {
        // Construct a minimal valid Wasm v1 module:
        // Header + Type(1) + Import(env.log func) + Function(1) + Export(add func#1, memory mem#0) + Custom("name")
        let mut wasm: Vec<u8> = Vec::new();
        wasm.extend_from_slice(b"\0asm\x01\x00\x00\x00");

        // Type section (id=1): 1 func type () -> ()
        wasm.extend_from_slice(&[1, 4, 1, 0x60, 0, 0]);

        // Import section (id=2): 1 import "env"."log" func type 0
        let imp_payload = [
            1, // count
            3, b'e', b'n', b'v', // module
            3, b'l', b'o', b'g', // field
            0x00, 0, // func index 0
        ];
        wasm.push(2);
        wasm.push(imp_payload.len() as u8);
        wasm.extend_from_slice(&imp_payload);

        // Function section (id=3): 1 function of type 0
        wasm.extend_from_slice(&[3, 2, 1, 0]);

        // Export section (id=7): 2 exports: "add" (func 1), "memory" (mem 0)
        let exp_payload = [
            2, // count
            3, b'a', b'd', b'd', 0x00, 1, // "add" func 1
            6, b'm', b'e', b'm', b'o', b'r', b'y', 0x02, 0, // "memory" mem 0
        ];
        wasm.push(7);
        wasm.push(exp_payload.len() as u8);
        wasm.extend_from_slice(&exp_payload);

        // Custom section (id=0): name = "name"
        let cust_payload = [4, b'n', b'a', b'm', b'e', 0x00];
        wasm.push(0);
        wasm.push(cust_payload.len() as u8);
        wasm.extend_from_slice(&cust_payload);

        let len = wasm.len() as u64;
        let mut cursor = Cursor::new(wasm);
        let summary = parse_wasm_summary_reader(&mut cursor, len).expect("valid wasm");

        assert_eq!(summary.version, 1);
        assert_eq!(summary.sections.len(), 5);
        assert_eq!(summary.func_count, Some(1));
        assert_eq!(summary.total_imports, 1);
        assert_eq!(summary.imports[0].module, "env");
        assert_eq!(summary.imports[0].field, "log");
        assert_eq!(summary.imports[0].kind, "func");
        assert_eq!(summary.total_exports, 2);
        assert_eq!(summary.exports[0].name, "add");
        assert_eq!(summary.exports[1].name, "memory");
        assert_eq!(summary.exports[1].kind, "memory");
        assert_eq!(summary.sections[4].custom_name.as_deref(), Some("name"));
    }

    #[::core::prelude::v1::test]
    fn formats_hex_dump_rows_cleanly() {
        let (addr, hex, ascii) = format_hex_row(0x10, b"\0asm\x01\0\0\0Hello!!!");
        assert_eq!(addr, "00000010");
        assert_eq!(hex, "00 61 73 6d 01 00 00 00  48 65 6c 6c 6f 21 21 21");
        assert_eq!(ascii, ".asm....Hello!!!");
    }
}
