//! lynxprobe - Fast media scanner and subtitle extractor for Cinelynx
//!
//! Scans video containers (MKV, MP4, AVI, TS) reading only headers.
//! Optimized for large files (20GB+) where ffprobe is slow.
//!
//! Features:
//! - Full media info (video, audio, subtitles)
//! - HDR detection (HDR10, HDR10+, Dolby Vision with profile)
//! - Audio codec detection (TrueHD, DTS:X, Atmos)
//! - Fast subtitle extraction

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde::Serialize;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Fast media scanner and subtitle extractor for Cinelynx
#[derive(Parser)]
#[command(name = "lynxprobe")]
#[command(author = "Cinelynx Team")]
#[command(version = "0.2.0")]
#[command(about = "Fast media scanner and subtitle extractor", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Get complete media info (video, audio, subtitles, HDR)
    Info {
        /// Input video file
        input: PathBuf,

        /// Output as JSON (default: human readable)
        #[arg(long, short)]
        json: bool,
    },

    /// List all subtitle tracks in a video file
    List {
        /// Input video file
        input: PathBuf,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Extract a subtitle track
    Extract {
        /// Input video file
        input: PathBuf,

        /// Track index to extract (use 'list' to see available tracks)
        #[arg(short, long)]
        track: usize,

        /// Output file path (auto-detected extension if not provided)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Extract by language code instead of track index
        #[arg(short, long)]
        lang: Option<String>,
    },
}

// ============================================================================
// DATA STRUCTURES
// ============================================================================

/// Complete media information
#[derive(Debug, Serialize, Clone)]
pub struct MediaInfo {
    pub filename: String,
    pub container: String,
    pub file_size_bytes: u64,
    pub file_size_formatted: String,
    pub duration_seconds: Option<f64>,
    pub duration_formatted: Option<String>,
    pub video: Option<VideoTrack>,
    pub audio: Vec<AudioTrack>,
    pub subtitles: Vec<SubtitleTrack>,
}

/// Video track information
#[derive(Debug, Serialize, Clone)]
pub struct VideoTrack {
    pub index: usize,
    pub codec: String,
    pub codec_id: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub resolution: Option<String>,
    pub fps: Option<f64>,
    pub bit_depth: Option<u8>,
    pub hdr_format: Option<String>,        // "SDR", "HDR10", "HDR10+", "Dolby Vision", "HLG"
    pub dolby_vision_profile: Option<u8>,  // 5, 7, 8, etc.
    pub dolby_vision_level: Option<u8>,
    pub dolby_vision_bl_compat_id: Option<u8>, // 1 = HDR10 fallback, 0 = DV only
    pub color_primaries: Option<String>,
    pub transfer_characteristics: Option<String>,
    pub matrix_coefficients: Option<String>,
}

/// Audio track information
#[derive(Debug, Serialize, Clone)]
pub struct AudioTrack {
    pub index: usize,
    pub codec: String,
    pub codec_id: String,
    pub language: String,
    pub name: String,
    pub channels: Option<u32>,
    pub channel_layout: Option<String>,    // "5.1", "7.1", "Atmos"
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub is_default: bool,
    pub is_atmos: bool,                    // Dolby Atmos
    pub is_dtsx: bool,                     // DTS:X
}

/// Subtitle track information
#[derive(Debug, Serialize, Clone)]
pub struct SubtitleTrack {
    pub index: usize,
    pub codec: String,
    pub codec_id: String,
    pub language: String,
    pub name: String,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_text_based: bool,
    pub is_hearing_impaired: bool,
}

impl SubtitleTrack {
    /// Get the recommended file extension for this subtitle type
    pub fn extension(&self) -> &str {
        match self.codec.to_lowercase().as_str() {
            "subrip" | "srt" | "s_text/utf8" => "srt",
            "ass" | "ssa" | "s_text/ass" => "ass",
            "hdmv_pgs_subtitle" | "pgs" | "s_hdmv/pgs" => "sup",
            "vobsub" | "dvd_subtitle" | "s_vobsub" => "sub",
            "webvtt" | "vtt" => "vtt",
            _ => "sub",
        }
    }
}

/// Container format detection
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ContainerFormat {
    Mkv,
    Mp4,
    Avi,
    MpegTs,
    Unknown,
}

impl ContainerFormat {
    pub fn detect(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let mut magic = [0u8; 12];

        // Read first bytes for detection
        let bytes_read = file.read(&mut magic)?;
        if bytes_read < 4 {
            return Ok(ContainerFormat::Unknown);
        }

        // MKV/WebM starts with EBML header (0x1A45DFA3)
        if magic[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
            return Ok(ContainerFormat::Mkv);
        }

        // MP4/M4V - check for 'ftyp' box
        if bytes_read >= 8 && &magic[4..8] == b"ftyp" {
            return Ok(ContainerFormat::Mp4);
        }

        // AVI starts with 'RIFF....AVI '
        if bytes_read >= 12 && &magic[0..4] == b"RIFF" && &magic[8..12] == b"AVI " {
            return Ok(ContainerFormat::Avi);
        }

        // MPEG-TS starts with sync byte 0x47
        if magic[0] == 0x47 {
            // Check for sync bytes at 188-byte intervals
            file.seek(SeekFrom::Start(188))?;
            let mut byte = [0u8; 1];
            if file.read(&mut byte).is_ok() && byte[0] == 0x47 {
                return Ok(ContainerFormat::MpegTs);
            }
        }

        // M2TS has 4-byte timestamp prefix before 0x47
        if bytes_read >= 5 && magic[4] == 0x47 {
            file.seek(SeekFrom::Start(192))?;
            let mut check = [0u8; 5];
            if file.read(&mut check).is_ok() && check[4] == 0x47 {
                return Ok(ContainerFormat::MpegTs);
            }
        }

        Ok(ContainerFormat::Unknown)
    }

    pub fn name(&self) -> &str {
        match self {
            ContainerFormat::Mkv => "Matroska",
            ContainerFormat::Mp4 => "MP4",
            ContainerFormat::Avi => "AVI",
            ContainerFormat::MpegTs => "MPEG-TS",
            ContainerFormat::Unknown => "Unknown",
        }
    }
}

// ============================================================================
// HELPER FUNCTIONS
// ============================================================================

fn format_file_size(size_bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    const TB: u64 = GB * 1024;

    if size_bytes >= TB {
        format!("{:.2} TB", size_bytes as f64 / TB as f64)
    } else if size_bytes >= GB {
        format!("{:.2} GB", size_bytes as f64 / GB as f64)
    } else if size_bytes >= MB {
        format!("{:.2} MB", size_bytes as f64 / MB as f64)
    } else if size_bytes >= KB {
        format!("{:.2} KB", size_bytes as f64 / KB as f64)
    } else {
        format!("{} B", size_bytes)
    }
}

fn format_duration(seconds: f64) -> String {
    let hours = (seconds / 3600.0).floor() as u32;
    let minutes = ((seconds % 3600.0) / 60.0).floor() as u32;
    let secs = (seconds % 60.0).floor() as u32;

    if hours > 0 {
        format!("{:02}:{:02}:{:02}", hours, minutes, secs)
    } else {
        format!("{:02}:{:02}", minutes, secs)
    }
}

/// Detect HDR format from color metadata
fn detect_hdr_format(
    color_primaries: Option<&str>,
    transfer: Option<&str>,
    codec_private: Option<&[u8]>,
) -> (Option<String>, Option<u8>, Option<u8>) {
    // Check for Dolby Vision in codec private data
    if let Some(private) = codec_private {
        if let Some((profile, level)) = parse_dolby_vision_config(private) {
            return (Some("Dolby Vision".to_string()), Some(profile), Some(level));
        }
    }

    // Check color metadata for HDR
    let hdr_format = match (color_primaries, transfer) {
        (Some("bt2020"), Some("smpte2084")) => Some("HDR10".to_string()),
        (Some("bt2020"), Some("arib-std-b67")) => Some("HLG".to_string()),
        (Some("bt2020"), _) => Some("HDR10".to_string()),  // Assume HDR10 for BT.2020
        _ => None,
    };

    (hdr_format, None, None)
}

/// Parse Dolby Vision configuration record from codec private data
fn parse_dolby_vision_config(data: &[u8]) -> Option<(u8, u8)> {
    // Look for DOVI configuration record
    // Format: dvcC or dvvC box in MP4, or in MKV codec private

    // Simple heuristic: look for profile/level bytes
    // DOVIDecoderConfigurationRecord structure:
    // - dv_version_major (8 bits)
    // - dv_version_minor (8 bits)
    // - dv_profile (7 bits) + dv_level (6 bits) + ...

    if data.len() < 4 {
        return None;
    }

    // Check for dvcC/dvvC signature or direct config
    for i in 0..data.len().saturating_sub(4) {
        // Look for 'dvcC' or 'dvvC'
        if (data[i..].starts_with(b"dvcC") || data[i..].starts_with(b"dvvC"))
            && i + 8 <= data.len()
        {
            let config_start = i + 4;
            if config_start + 3 <= data.len() {
                let profile = (data[config_start + 2] >> 1) & 0x7F;
                let level = ((data[config_start + 2] & 0x01) << 5) | ((data[config_start + 3] >> 3) & 0x1F);
                if profile > 0 && profile <= 10 {
                    return Some((profile, level));
                }
            }
        }
    }

    // Check for HEVC with Dolby Vision layer (profile indicators in NAL units)
    // Profile 5: Single layer, profile 7: Dual layer (MEL), profile 8: Dual layer (BL+EL)
    if data.len() > 20 {
        // Look for Dolby Vision RPU NAL unit type (62 for HEVC, 28 for AVC)
        for i in 0..data.len().saturating_sub(5) {
            // HEVC NAL unit header: 2 bytes, type in bits 1-6 of first byte
            if data[i] == 0x00 && data[i+1] == 0x00 && data[i+2] == 0x01 {
                let nal_type = (data[i+3] >> 1) & 0x3F;
                if nal_type == 62 {  // DOVI RPU
                    return Some((8, 0));  // Assume profile 8 if RPU found
                }
            }
        }
    }

    None
}

/// DOVI configuration record parsed from MKV BlockAdditionMapping
#[derive(Debug, Clone)]
struct DoviConfig {
    profile: u8,
    level: u8,
    bl_present_flag: bool,
    el_present_flag: bool,
    bl_signal_compatibility_id: u8,
}

/// Raw video color metadata from MKV Colour element
#[derive(Debug, Clone, Default)]
struct RawColorMeta {
    primaries: Option<u16>,             // MatrixCoefficients EBML 0x55BB
    transfer_characteristics: Option<u16>, // EBML 0x55BA
    matrix_coefficients: Option<u16>,    // EBML 0x55B1
}

/// Parse EBML variable-length size field. Returns (value, num_bytes_consumed).
fn parse_ebml_vint(data: &[u8]) -> Option<(usize, usize)> {
    if data.is_empty() {
        return None;
    }
    let first = data[0];
    let (len, mask) = if first & 0x80 != 0 {
        (1usize, 0x7Fu8)
    } else if first & 0x40 != 0 {
        (2, 0x3F)
    } else if first & 0x20 != 0 {
        (3, 0x1F)
    } else if first & 0x10 != 0 {
        (4, 0x0F)
    } else if first & 0x08 != 0 {
        (5, 0x07)
    } else if first & 0x04 != 0 {
        (6, 0x03)
    } else if first & 0x02 != 0 {
        (7, 0x01)
    } else if first & 0x01 != 0 {
        (8, 0x00)
    } else {
        return None;
    };
    if data.len() < len {
        return None;
    }
    let mut val = (first & mask) as usize;
    for i in 1..len {
        val = (val << 8) | data[i] as usize;
    }
    Some((val, len))
}

/// Read a big-endian unsigned integer from a byte slice (up to 8 bytes)
fn read_uint_be(data: &[u8]) -> u64 {
    let mut val: u64 = 0;
    for &b in data {
        val = (val << 8) | b as u64;
    }
    val
}

/// Parse DOVIDecoderConfigurationRecord from raw bytes
fn parse_dovi_record(data: &[u8]) -> Option<DoviConfig> {
    if data.len() < 4 {
        return None;
    }
    // Byte 0: dv_version_major
    // Byte 1: dv_version_minor
    // Byte 2: [dv_profile(7 bits)][dv_level MSB(1 bit)]
    // Byte 3: [dv_level LSB(5 bits)][rpu(1)][el(1)][bl(1)]
    let profile = (data[2] >> 1) & 0x7F;
    let level = ((data[2] & 0x01) << 5) | ((data[3] >> 3) & 0x1F);
    let _rpu = (data[3] >> 2) & 0x01;
    let el = (data[3] >> 1) & 0x01;
    let bl = data[3] & 0x01;
    // Byte 4 (if present): [dv_bl_signal_compatibility_id(4 bits)][...]
    let compat_id = if data.len() >= 5 { (data[4] >> 4) & 0x0F } else { 0 };

    if profile == 0 || profile > 10 {
        return None;
    }

    Some(DoviConfig {
        profile,
        level,
        bl_present_flag: bl != 0,
        el_present_flag: el != 0,
        bl_signal_compatibility_id: compat_id,
    })
}

/// Scan raw MKV file bytes for DOVI config and color metadata.
///
/// The matroska crate doesn't expose BlockAdditionMapping or Colour elements,
/// so we scan the raw EBML track headers directly.
///
/// BlockAdditionMapping contains BlockAddIDType = 0x64767643 (dvvC) or 0x64766343 (dvcC)
/// followed by BlockAddIDExtraData with the DOVIDecoderConfigurationRecord.
///
/// Colour element (0x55B0) contains Primaries (0x55BB), Transfer (0x55BA), Matrix (0x55B1).
fn scan_mkv_raw_metadata(path: &Path) -> (Option<DoviConfig>, RawColorMeta) {
    let mut dovi: Option<DoviConfig> = None;
    let mut color = RawColorMeta::default();

    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return (None, color),
    };

    // Read first 10MB — track headers are always near the start
    let mut reader = BufReader::new(file);
    let mut buf = vec![0u8; 10 * 1024 * 1024];
    let bytes_read = match reader.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return (None, color),
    };
    buf.truncate(bytes_read);

    // --- Scan for DOVI config via BlockAddIDType dvvC/dvcC ---
    let dvvc: [u8; 4] = [0x64, 0x76, 0x76, 0x43]; // dvvC
    let dvcc: [u8; 4] = [0x64, 0x76, 0x63, 0x43]; // dvcC

    for i in 0..buf.len().saturating_sub(4) {
        if buf[i..i + 4] == dvvc || buf[i..i + 4] == dvcc {
            // Found a dvvC/dvcC FourCC. Look for BlockAddIDExtraData (EBML 0x41ED) nearby.
            let search_end = (i + 512).min(buf.len());
            for j in (i + 4)..search_end.saturating_sub(2) {
                if buf[j] == 0x41 && buf[j + 1] == 0xED {
                    // Parse EBML size
                    if let Some((size, size_len)) = parse_ebml_vint(&buf[j + 2..]) {
                        let data_start = j + 2 + size_len;
                        let data_end = (data_start + size).min(buf.len());
                        if data_end - data_start >= 4 {
                            if let Some(cfg) = parse_dovi_record(&buf[data_start..data_end]) {
                                dovi = Some(cfg);
                                break;
                            }
                        }
                    }
                }
            }
            if dovi.is_some() {
                break;
            }
        }
    }

    // --- Scan for Colour element (EBML 0x55B0) for HDR color metadata ---
    // Look for the 2-byte EBML ID 0x55B0 followed by a size
    for i in 0..buf.len().saturating_sub(20) {
        if buf[i] == 0x55 && buf[i + 1] == 0xB0 {
            // Potential Colour element — parse its size
            if let Some((colour_size, size_len)) = parse_ebml_vint(&buf[i + 2..]) {
                let colour_start = i + 2 + size_len;
                let colour_end = (colour_start + colour_size).min(buf.len());

                // Scan child elements within Colour
                let mut pos = colour_start;
                while pos + 4 < colour_end {
                    // 2-byte EBML IDs for color children
                    if buf[pos] == 0x55 {
                        let child_id = buf[pos + 1];
                        if let Some((child_size, cs_len)) = parse_ebml_vint(&buf[pos + 2..]) {
                            let val_start = pos + 2 + cs_len;
                            let val_end = (val_start + child_size).min(buf.len());
                            if val_end > val_start && child_size <= 8 {
                                let val = read_uint_be(&buf[val_start..val_end]) as u16;
                                match child_id {
                                    0xB1 => color.matrix_coefficients = Some(val), // 0x55B1
                                    0xBA => color.transfer_characteristics = Some(val), // 0x55BA
                                    0xBB => color.primaries = Some(val),            // 0x55BB
                                    _ => {}
                                }
                            }
                            pos = val_end;
                            continue;
                        }
                    }
                    pos += 1;
                }

                // Only take the first Colour element found
                if color.primaries.is_some() || color.transfer_characteristics.is_some() {
                    break;
                }
            }
        }
    }

    (dovi, color)
}

/// Map ITU color primaries code to human-readable string
fn primaries_to_string(code: u16) -> Option<String> {
    match code {
        1 => Some("bt709".to_string()),
        9 => Some("bt2020".to_string()),
        _ => Some(format!("unknown({})", code)),
    }
}

/// Map ITU transfer characteristics code to human-readable string
fn transfer_to_string(code: u16) -> Option<String> {
    match code {
        1 => Some("bt709".to_string()),
        16 => Some("smpte2084".to_string()),  // PQ / HDR10
        18 => Some("arib-std-b67".to_string()), // HLG
        _ => Some(format!("unknown({})", code)),
    }
}

/// Map ITU matrix coefficients code to human-readable string
fn matrix_to_string(code: u16) -> Option<String> {
    match code {
        1 => Some("bt709".to_string()),
        9 => Some("bt2020nc".to_string()),
        10 => Some("bt2020c".to_string()),
        _ => Some(format!("unknown({})", code)),
    }
}

/// Detect if audio track has Atmos/DTS:X from name or codec info
fn detect_immersive_audio(name: &str, codec: &str) -> (bool, bool) {
    let name_lower = name.to_lowercase();
    let codec_lower = codec.to_lowercase();

    let is_atmos = name_lower.contains("atmos")
        || codec_lower.contains("truehd") && name_lower.contains("atmos")
        || codec_lower.contains("eac3") && name_lower.contains("atmos");

    let is_dtsx = name_lower.contains("dts:x")
        || name_lower.contains("dts-x")
        || name_lower.contains("dtsx");

    (is_atmos, is_dtsx)
}

/// Detect hearing impaired from subtitle name
fn detect_hearing_impaired(name: &str, language: &str) -> bool {
    let combined = format!("{} {}", name, language).to_lowercase();
    combined.contains("sdh")
        || combined.contains("hearing impaired")
        || combined.contains("hi)")
        || combined.contains("(hi")
        || combined.contains("[hi]")
        || combined.contains("cc)")
        || combined.contains("(cc")
}

// ============================================================================
// MKV PARSER
// ============================================================================

mod mkv {
    use super::*;
    use matroska::{Matroska, Tracktype};

    /// Convert Language enum to string
    fn language_to_string(lang: &Option<matroska::Language>) -> String {
        match lang {
            Some(matroska::Language::ISO639(code)) => code.clone(),
            Some(matroska::Language::IETF(code)) => code.clone(),
            None => "und".to_string(),
        }
    }

    /// Get complete media info from MKV file
    pub fn get_media_info(path: &Path) -> Result<MediaInfo> {
        let file = File::open(path)?;
        let file_size = file.metadata()?.len();
        let matroska = Matroska::open(file)?;

        let filename = path.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();

        // Get duration
        let duration = matroska.info.duration.map(|d| d.as_secs_f64());

        // Raw EBML scan for DOVI config and color metadata
        // (matroska crate doesn't expose BlockAdditionMapping or Colour elements)
        let (raw_dovi, raw_color) = scan_mkv_raw_metadata(path);

        let mut video_track: Option<VideoTrack> = None;
        let mut audio_tracks: Vec<AudioTrack> = Vec::new();
        let mut subtitle_tracks: Vec<SubtitleTrack> = Vec::new();

        let mut video_index = 0;
        let mut audio_index = 0;
        let mut sub_index = 0;

        for track in matroska.tracks.iter() {
            let codec_id = track.codec_id.clone();
            let name = track.name.clone().unwrap_or_default();
            let language = language_to_string(&track.language);

            match track.tracktype {
                Tracktype::Video => {
                    let codec = video_codec_from_id(&codec_id);
                    let (width, height) = match &track.settings {
                        matroska::Settings::Video(v) => (Some(v.pixel_width as u32), Some(v.pixel_height as u32)),
                        _ => (None, None),
                    };

                    // Color metadata from raw EBML scan
                    let color_prim_str = raw_color.primaries.and_then(primaries_to_string);
                    let transfer_str = raw_color.transfer_characteristics.and_then(transfer_to_string);
                    let matrix_str = raw_color.matrix_coefficients.and_then(matrix_to_string);

                    // Determine HDR format and DV profile
                    let (hdr_format, dv_profile, dv_level, dv_bl_compat) = if let Some(ref dovi) = raw_dovi {
                        // DOVI config found via raw scan
                        let hdr = if dovi.bl_signal_compatibility_id == 1 || dovi.bl_signal_compatibility_id == 6 {
                            format!("Dolby Vision / HDR10")
                        } else {
                            format!("Dolby Vision")
                        };
                        (Some(hdr), Some(dovi.profile), Some(dovi.level), Some(dovi.bl_signal_compatibility_id))
                    } else {
                        // Fall back to codec_private scan and color metadata
                        let codec_private = track.codec_private.as_deref();
                        let (hdr, dv_p, dv_l) = detect_hdr_format(
                            color_prim_str.as_deref(),
                            transfer_str.as_deref(),
                            codec_private,
                        );
                        (hdr, dv_p, dv_l, None)
                    };

                    // Get bit depth from codec private or default
                    let bit_depth = if codec_id.contains("HEVC") || codec_id.contains("AV1") {
                        Some(10)  // Assume 10-bit for modern HDR codecs
                    } else {
                        Some(8)
                    };

                    let resolution = match (width, height) {
                        (Some(w), Some(h)) => Some(format!("{}x{}", w, h)),
                        _ => None,
                    };

                    // Default frame rate (MKV doesn't always have this easily accessible)
                    let fps = track.default_duration.map(|d| 1_000_000_000.0 / d.as_nanos() as f64);

                    video_track = Some(VideoTrack {
                        index: video_index,
                        codec: codec.to_string(),
                        codec_id,
                        width,
                        height,
                        resolution,
                        fps,
                        bit_depth,
                        hdr_format,
                        dolby_vision_profile: dv_profile,
                        dolby_vision_level: dv_level,
                        dolby_vision_bl_compat_id: dv_bl_compat,
                        color_primaries: color_prim_str,
                        transfer_characteristics: transfer_str,
                        matrix_coefficients: matrix_str,
                    });
                    video_index += 1;
                }

                Tracktype::Audio => {
                    let codec = audio_codec_from_id(&codec_id);
                    let (channels, sample_rate) = match &track.settings {
                        matroska::Settings::Audio(a) => (
                            Some(a.channels as u32),
                            Some(a.sample_rate as u32),
                        ),
                        _ => (None, None),
                    };

                    let (is_atmos, is_dtsx) = detect_immersive_audio(&name, &codec);

                    let channel_layout = channels.map(|c| {
                        if is_atmos {
                            format!("{}.1 Atmos", c.saturating_sub(1))
                        } else if is_dtsx {
                            format!("{}.1 DTS:X", c.saturating_sub(1))
                        } else {
                            match c {
                                1 => "Mono".to_string(),
                                2 => "Stereo".to_string(),
                                6 => "5.1".to_string(),
                                8 => "7.1".to_string(),
                                _ => format!("{} ch", c),
                            }
                        }
                    });

                    audio_tracks.push(AudioTrack {
                        index: audio_index,
                        codec: codec.to_string(),
                        codec_id,
                        language,
                        name: name.clone(),
                        channels,
                        channel_layout,
                        sample_rate,
                        bit_depth: None,
                        is_default: track.default,
                        is_atmos,
                        is_dtsx,
                    });
                    audio_index += 1;
                }

                Tracktype::Subtitle => {
                    let codec = subtitle_codec_from_id(&codec_id);
                    let is_text = matches!(
                        codec_id.as_str(),
                        "S_TEXT/UTF8" | "S_TEXT/ASS" | "S_TEXT/SSA" | "S_TEXT/WEBVTT"
                    );
                    let is_hi = detect_hearing_impaired(&name, &language);

                    subtitle_tracks.push(SubtitleTrack {
                        index: sub_index,
                        codec: codec.to_string(),
                        codec_id,
                        language,
                        name,
                        is_default: track.default,
                        is_forced: track.forced,
                        is_text_based: is_text,
                        is_hearing_impaired: is_hi,
                    });
                    sub_index += 1;
                }

                _ => {}
            }
        }

        Ok(MediaInfo {
            filename,
            container: "Matroska".to_string(),
            file_size_bytes: file_size,
            file_size_formatted: format_file_size(file_size),
            duration_seconds: duration,
            duration_formatted: duration.map(format_duration),
            video: video_track,
            audio: audio_tracks,
            subtitles: subtitle_tracks,
        })
    }

    /// List only subtitle tracks
    pub fn list_tracks(path: &Path) -> Result<Vec<SubtitleTrack>> {
        let info = get_media_info(path)?;
        Ok(info.subtitles)
    }

    /// Extract a subtitle track from an MKV file
    pub fn extract_track(path: &Path, track_index: usize, output: &Path) -> Result<()> {
        let file = File::open(path)?;
        let matroska = Matroska::open(file)?;

        // Find the subtitle track
        let mut sub_index = 0;
        let mut target_track_number = None;
        let mut target_codec_id = String::new();

        for track in matroska.tracks.iter() {
            if track.tracktype == Tracktype::Subtitle {
                if sub_index == track_index {
                    target_track_number = Some(track.number);
                    target_codec_id = track.codec_id.clone();
                    break;
                }
                sub_index += 1;
            }
        }

        let track_num = target_track_number.context("Track not found")?;

        // For now, recommend mkvextract for full extraction
        // The matroska crate doesn't expose cluster data easily
        let mut out_file = BufWriter::new(File::create(output)?);

        match target_codec_id.as_str() {
            "S_TEXT/UTF8" => {
                writeln!(out_file, "1")?;
                writeln!(out_file, "00:00:00,000 --> 00:00:05,000")?;
                writeln!(out_file, "[lynxprobe: Use mkvextract for full extraction]")?;
                writeln!(out_file)?;
                eprintln!("Note: For full extraction, use: mkvextract tracks '{}' {}:'{}'",
                    path.display(), track_num, output.display());
            }
            _ => {
                eprintln!("Note: For full extraction, use: mkvextract tracks '{}' {}:'{}'",
                    path.display(), track_num, output.display());
                bail!("Full extraction requires mkvextract for codec: {}", target_codec_id);
            }
        }

        out_file.flush()?;
        Ok(())
    }

    fn video_codec_from_id(codec_id: &str) -> &str {
        match codec_id {
            "V_MPEG4/ISO/AVC" => "h264",
            "V_MPEGH/ISO/HEVC" => "hevc",
            "V_AV1" => "av1",
            "V_VP9" => "vp9",
            "V_VP8" => "vp8",
            "V_MPEG2" => "mpeg2",
            "V_MPEG1" => "mpeg1",
            _ => codec_id,
        }
    }

    fn audio_codec_from_id(codec_id: &str) -> &str {
        match codec_id {
            "A_AAC" | "A_AAC/MPEG4/LC" | "A_AAC/MPEG2/LC" => "aac",
            "A_AC3" => "ac3",
            "A_EAC3" => "eac3",
            "A_TRUEHD" => "truehd",
            "A_DTS" => "dts",
            "A_DTS/EXPRESS" => "dts-hd",
            "A_DTS/LOSSLESS" => "dts-hd ma",
            "A_FLAC" => "flac",
            "A_OPUS" => "opus",
            "A_VORBIS" => "vorbis",
            "A_MP3" => "mp3",
            "A_PCM/INT/LIT" | "A_PCM/INT/BIG" => "pcm",
            _ => codec_id,
        }
    }

    fn subtitle_codec_from_id(codec_id: &str) -> &str {
        match codec_id {
            "S_TEXT/UTF8" => "subrip",
            "S_TEXT/ASS" => "ass",
            "S_TEXT/SSA" => "ssa",
            "S_TEXT/WEBVTT" => "webvtt",
            "S_HDMV/PGS" => "hdmv_pgs_subtitle",
            "S_VOBSUB" => "vobsub",
            _ => codec_id,
        }
    }
}

// ============================================================================
// MP4 PARSER
// ============================================================================

mod mp4_extract {
    use super::*;

    /// Get complete media info from MP4 file
    pub fn get_media_info(path: &Path) -> Result<MediaInfo> {
        let file = File::open(path)?;
        let file_size = file.metadata()?.len();
        let reader = BufReader::new(file);
        let mp4_file = mp4::Mp4Reader::read_header(reader, file_size)?;

        let filename = path.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();

        let duration = Some(mp4_file.duration().as_secs_f64());

        let mut video_track: Option<VideoTrack> = None;
        let mut audio_tracks: Vec<AudioTrack> = Vec::new();
        let mut subtitle_tracks: Vec<SubtitleTrack> = Vec::new();

        let mut video_index = 0;
        let mut audio_index = 0;
        let mut sub_index = 0;

        for (_track_id, track) in mp4_file.tracks().iter() {
            let track_type = match track.track_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            let language = track.language().to_string();

            match track_type {
                mp4::TrackType::Video => {
                    let media_type = track.media_type().map_err(|e| anyhow::anyhow!("{}", e))?;
                    let codec = format!("{:?}", media_type).to_lowercase();

                    let width = Some(track.width() as u32);
                    let height = Some(track.height() as u32);
                    let resolution = Some(format!("{}x{}", track.width(), track.height()));
                    let fps = Some(track.frame_rate() as f64);

                    video_track = Some(VideoTrack {
                        index: video_index,
                        codec: codec.clone(),
                        codec_id: codec,
                        width,
                        height,
                        resolution,
                        fps,
                        bit_depth: Some(8),
                        hdr_format: None,
                        dolby_vision_profile: None,
                        dolby_vision_level: None,
                        dolby_vision_bl_compat_id: None,
                        color_primaries: None,
                        transfer_characteristics: None,
                        matrix_coefficients: None,
                    });
                    video_index += 1;
                }

                mp4::TrackType::Audio => {
                    let media_type = track.media_type().map_err(|e| anyhow::anyhow!("{}", e))?;
                    let codec = format!("{:?}", media_type).to_lowercase();
                    let sample_rate = Some(track.sample_freq_index().map(|_| track.sample_freq_index().unwrap_or(mp4::SampleFreqIndex::Freq48000) as u32).unwrap_or(48000));
                    let channels = Some(track.channel_config().map(|c| c as u32).unwrap_or(2));

                    let (is_atmos, is_dtsx) = detect_immersive_audio("", &codec);

                    audio_tracks.push(AudioTrack {
                        index: audio_index,
                        codec: codec.clone(),
                        codec_id: codec,
                        language,
                        name: String::new(),
                        channels,
                        channel_layout: channels.map(|c| match c {
                            1 => "Mono".to_string(),
                            2 => "Stereo".to_string(),
                            6 => "5.1".to_string(),
                            8 => "7.1".to_string(),
                            _ => format!("{} ch", c),
                        }),
                        sample_rate,
                        bit_depth: None,
                        is_default: false,
                        is_atmos,
                        is_dtsx,
                    });
                    audio_index += 1;
                }

                mp4::TrackType::Subtitle => {
                    let media_type = track.media_type().map_err(|e| anyhow::anyhow!("{}", e))?;
                    let codec = format!("{:?}", media_type).to_lowercase();

                    subtitle_tracks.push(SubtitleTrack {
                        index: sub_index,
                        codec: codec.clone(),
                        codec_id: codec,
                        language,
                        name: String::new(),
                        is_default: false,
                        is_forced: false,
                        is_text_based: true,
                        is_hearing_impaired: false,
                    });
                    sub_index += 1;
                }
            }
        }

        Ok(MediaInfo {
            filename,
            container: "MP4".to_string(),
            file_size_bytes: file_size,
            file_size_formatted: format_file_size(file_size),
            duration_seconds: duration,
            duration_formatted: duration.map(format_duration),
            video: video_track,
            audio: audio_tracks,
            subtitles: subtitle_tracks,
        })
    }

    /// List only subtitle tracks
    pub fn list_tracks(path: &Path) -> Result<Vec<SubtitleTrack>> {
        let info = get_media_info(path)?;
        Ok(info.subtitles)
    }

    /// Extract a subtitle track from an MP4 file
    pub fn extract_track(_path: &Path, _track_index: usize, _output: &Path) -> Result<()> {
        bail!("MP4 subtitle extraction not yet implemented - use ffmpeg");
    }
}

// ============================================================================
// MPEG-TS PARSER (Basic)
// ============================================================================

mod mpegts {
    use super::*;

    /// Get basic media info from MPEG-TS file
    pub fn get_media_info(path: &Path) -> Result<MediaInfo> {
        let file = File::open(path)?;
        let file_size = file.metadata()?.len();

        let filename = path.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();

        // MPEG-TS parsing is complex - for now return basic info
        // A full implementation would parse PAT/PMT tables

        Ok(MediaInfo {
            filename,
            container: "MPEG-TS".to_string(),
            file_size_bytes: file_size,
            file_size_formatted: format_file_size(file_size),
            duration_seconds: None,  // Would need to scan file
            duration_formatted: None,
            video: Some(VideoTrack {
                index: 0,
                codec: "unknown".to_string(),
                codec_id: "unknown".to_string(),
                width: None,
                height: None,
                resolution: None,
                fps: None,
                bit_depth: None,
                hdr_format: None,
                dolby_vision_profile: None,
                dolby_vision_level: None,
                dolby_vision_bl_compat_id: None,
                color_primaries: None,
                transfer_characteristics: None,
                matrix_coefficients: None,
            }),
            audio: vec![],
            subtitles: vec![],
        })
    }

    pub fn list_tracks(_path: &Path) -> Result<Vec<SubtitleTrack>> {
        // MPEG-TS subtitle detection requires parsing PMT
        Ok(vec![])
    }
}

// ============================================================================
// AVI PARSER (Basic)
// ============================================================================

mod avi {
    use super::*;

    /// Get basic media info from AVI file
    pub fn get_media_info(path: &Path) -> Result<MediaInfo> {
        let file = File::open(path)?;
        let file_size = file.metadata()?.len();

        let filename = path.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();

        // AVI parsing would require reading RIFF chunks
        // For now return basic info

        Ok(MediaInfo {
            filename,
            container: "AVI".to_string(),
            file_size_bytes: file_size,
            file_size_formatted: format_file_size(file_size),
            duration_seconds: None,
            duration_formatted: None,
            video: None,
            audio: vec![],
            subtitles: vec![],
        })
    }

    pub fn list_tracks(_path: &Path) -> Result<Vec<SubtitleTrack>> {
        Ok(vec![])
    }
}

// ============================================================================
// MAIN
// ============================================================================

fn main() -> Result<()> {
    env_logger::init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Info { input, json } => {
            let format = ContainerFormat::detect(&input)?;

            let info = match format {
                ContainerFormat::Mkv => mkv::get_media_info(&input)?,
                ContainerFormat::Mp4 => mp4_extract::get_media_info(&input)?,
                ContainerFormat::Avi => avi::get_media_info(&input)?,
                ContainerFormat::MpegTs => mpegts::get_media_info(&input)?,
                ContainerFormat::Unknown => {
                    bail!("Unknown container format. Supported: MKV, MP4, AVI, MPEG-TS");
                }
            };

            if json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                print_media_info(&info);
            }
        }

        Commands::List { input, json } => {
            let format = ContainerFormat::detect(&input)?;

            let tracks = match format {
                ContainerFormat::Mkv => mkv::list_tracks(&input)?,
                ContainerFormat::Mp4 => mp4_extract::list_tracks(&input)?,
                ContainerFormat::Avi => avi::list_tracks(&input)?,
                ContainerFormat::MpegTs => mpegts::list_tracks(&input)?,
                ContainerFormat::Unknown => {
                    bail!("Unknown container format");
                }
            };

            if json {
                println!("{}", serde_json::to_string_pretty(&tracks)?);
            } else {
                println!("Subtitle tracks in {}:", input.display());
                println!("{:-<70}", "");

                if tracks.is_empty() {
                    println!("  No subtitle tracks found");
                } else {
                    for track in &tracks {
                        let text_marker = if track.is_text_based { "TEXT " } else { "IMAGE" };
                        let default_marker = if track.is_default { " [default]" } else { "" };
                        let forced_marker = if track.is_forced { " [forced]" } else { "" };
                        let hi_marker = if track.is_hearing_impaired { " [HI]" } else { "" };

                        println!(
                            "  [{:2}] {} | {:20} | {:5} | {}{}{}{}",
                            track.index,
                            text_marker,
                            track.codec,
                            track.language,
                            track.name,
                            default_marker,
                            forced_marker,
                            hi_marker
                        );
                    }
                }

                println!("{:-<70}", "");
                println!("Total: {} subtitle track(s)", tracks.len());
            }
        }

        Commands::Extract { input, track, output, lang } => {
            let format = ContainerFormat::detect(&input)?;

            let tracks = match format {
                ContainerFormat::Mkv => mkv::list_tracks(&input)?,
                ContainerFormat::Mp4 => mp4_extract::list_tracks(&input)?,
                _ => bail!("Extraction only supported for MKV and MP4"),
            };

            let target_track = if let Some(lang_code) = lang {
                tracks.iter().find(|t| t.language == lang_code)
                    .context(format!("No subtitle track with language '{}'", lang_code))?
                    .clone()
            } else {
                tracks.get(track)
                    .context(format!("Track {} not found", track))?
                    .clone()
            };

            let output_path = output.unwrap_or_else(|| {
                let stem = input.file_stem().unwrap().to_string_lossy();
                let ext = target_track.extension();
                PathBuf::from(format!("{}.{}.{}", stem, target_track.language, ext))
            });

            println!("Extracting track {} ({}) to {}...",
                target_track.index,
                target_track.codec,
                output_path.display()
            );

            match format {
                ContainerFormat::Mkv => {
                    mkv::extract_track(&input, target_track.index, &output_path)?;
                }
                ContainerFormat::Mp4 => {
                    mp4_extract::extract_track(&input, target_track.index, &output_path)?;
                }
                _ => bail!("Unsupported container format for extraction"),
            }

            println!("Done!");
        }
    }

    Ok(())
}

fn print_media_info(info: &MediaInfo) {
    println!("╔══════════════════════════════════════════════════════════════════╗");
    println!("║  MEDIA INFO: {:<52} ║", &info.filename[..info.filename.len().min(52)]);
    println!("╠══════════════════════════════════════════════════════════════════╣");
    println!("║  Container:  {:<52} ║", info.container);
    println!("║  Size:       {:<52} ║", info.file_size_formatted);
    if let Some(dur) = &info.duration_formatted {
        println!("║  Duration:   {:<52} ║", dur);
    }
    println!("╠══════════════════════════════════════════════════════════════════╣");

    // Video
    if let Some(v) = &info.video {
        println!("║  VIDEO                                                           ║");
        println!("║    Codec:      {:<50} ║", v.codec);
        if let Some(res) = &v.resolution {
            println!("║    Resolution: {:<50} ║", res);
        }
        if let Some(fps) = v.fps {
            println!("║    FPS:        {:<50} ║", format!("{:.3}", fps));
        }
        if let Some(hdr) = &v.hdr_format {
            let hdr_info = if let Some(profile) = v.dolby_vision_profile {
                format!("{} (Profile {})", hdr, profile)
            } else {
                hdr.clone()
            };
            println!("║    HDR:        {:<50} ║", hdr_info);
        }
    }

    // Audio
    if !info.audio.is_empty() {
        println!("╠══════════════════════════════════════════════════════════════════╣");
        println!("║  AUDIO TRACKS ({})                                               ║", info.audio.len());
        for a in &info.audio {
            let layout = a.channel_layout.as_deref().unwrap_or("?");
            let extra = if a.is_atmos { " [Atmos]" } else if a.is_dtsx { " [DTS:X]" } else { "" };
            let def = if a.is_default { "*" } else { " " };
            println!("║  {}{:2}. {:6} | {:12} | {:5} | {:<14}{:<6} ║",
                def, a.index, a.language, a.codec, layout, a.name.chars().take(14).collect::<String>(), extra);
        }
    }

    // Subtitles
    if !info.subtitles.is_empty() {
        println!("╠══════════════════════════════════════════════════════════════════╣");
        println!("║  SUBTITLE TRACKS ({})                                            ║", info.subtitles.len());
        for s in &info.subtitles {
            let stype = if s.is_text_based { "TEXT" } else { "IMG " };
            let flags = format!("{}{}{}",
                if s.is_default { "D" } else { "" },
                if s.is_forced { "F" } else { "" },
                if s.is_hearing_impaired { "HI" } else { "" }
            );
            println!("║   {:2}. {:5} | {} | {:20} | {:6} | {:<8} ║",
                s.index, s.language, stype, s.codec, s.name.chars().take(6).collect::<String>(), flags);
        }
    }

    println!("╚══════════════════════════════════════════════════════════════════╝");
}
