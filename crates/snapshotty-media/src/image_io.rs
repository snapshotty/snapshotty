use std::fs::File;
use std::io::{BufReader, BufWriter, Cursor, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use gif::{DisposalMethod, Encoder, Frame, Repeat};
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageEncoder as _, ImageFormat, RgbaImage};
use snapshotty_config::ImageFormatOption;

use crate::error::{MediaError, MediaResult};
use crate::ocr::{create_temp_file, flatten_to_rgb_white};

const DEFAULT_FFMPEG_BIN: &str = "/usr/bin/ffmpeg";
const DEFAULT_GIF_FPS: u32 = 15;
const DEFAULT_GIF_MAX_WIDTH: u32 = 960;

#[derive(Debug, Clone)]
struct FfmpegCapabilities {
    available: bool,
    has_libwebp: bool,
    has_hevc: bool,
    has_heif_muxer: bool,
    has_av1: bool,
    has_avif_muxer: bool,
}

fn ffmpeg_capabilities() -> &'static FfmpegCapabilities {
    static CAPS: OnceLock<FfmpegCapabilities> = OnceLock::new();
    CAPS.get_or_init(|| {
        let bin = ffmpeg_bin();
        let Ok(enc_out) = Command::new(bin).arg("-encoders").output() else {
            return FfmpegCapabilities {
                available: false,
                has_libwebp: false,
                has_hevc: false,
                has_heif_muxer: false,
                has_av1: false,
                has_avif_muxer: false,
            };
        };
        if !enc_out.status.success() {
            return FfmpegCapabilities {
                available: false,
                has_libwebp: false,
                has_hevc: false,
                has_heif_muxer: false,
                has_av1: false,
                has_avif_muxer: false,
            };
        }
        let enc_str = String::from_utf8_lossy(&enc_out.stdout);
        let mux_str = Command::new(bin)
            .arg("-muxers")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();

        FfmpegCapabilities {
            available: true,
            has_libwebp: enc_str.contains("libwebp"),
            has_hevc: enc_str.contains("libx265") || enc_str.contains("libkvazaar"),
            has_heif_muxer: mux_str.contains(" heif "),
            has_av1: enc_str.contains("libaom-av1") || enc_str.contains("libsvtav1"),
            has_avif_muxer: mux_str.contains(" avif "),
        }
    })
}

fn ffmpeg_bin() -> &'static str {
    if Path::new(DEFAULT_FFMPEG_BIN).is_file() {
        DEFAULT_FFMPEG_BIN
    } else {
        "ffmpeg"
    }
}

/// Probes still-image encoding capabilities across `image` and `ffmpeg`.
pub struct ImageEncoderSupport;

impl ImageEncoderSupport {
    pub fn can_encode(format: ImageFormatOption) -> bool {
        let caps = ffmpeg_capabilities();
        match format {
            ImageFormatOption::Png | ImageFormatOption::Jpeg | ImageFormatOption::Webp => true,
            ImageFormatOption::Heic => caps.available && caps.has_hevc && caps.has_heif_muxer,
            ImageFormatOption::Avif => caps.available && caps.has_av1 && caps.has_avif_muxer,
        }
    }

    pub fn is_lossy(format: ImageFormatOption) -> bool {
        !matches!(format, ImageFormatOption::Png)
    }

    pub fn supports_alpha(format: ImageFormatOption) -> bool {
        !matches!(format, ImageFormatOption::Jpeg)
    }

    pub fn format_from_extension(ext: &str) -> Option<ImageFormatOption> {
        ImageFormatOption::from_toml(ext)
    }
}

/// Encodes still images to PNG (with `pHYs` DPI chunk), JPEG, WebP, HEIC, or AVIF.
pub struct ImageEncoder;

impl ImageEncoder {
    /// Encodes `image` to `path` in `format`.
    pub fn encode_to_file(
        image: &DynamicImage,
        path: &Path,
        format: ImageFormatOption,
        quality: f32,
        scale_factor: f64,
        strip_metadata: bool,
    ) -> MediaResult<()> {
        let bytes = Self::encode_to_bytes(image, format, quality, scale_factor, strip_metadata)?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, bytes)?;
        Ok(())
    }

    /// Encodes `image` in memory to `format`.
    pub fn encode_to_bytes(
        image: &DynamicImage,
        format: ImageFormatOption,
        quality: f32,
        scale_factor: f64,
        strip_metadata: bool,
    ) -> MediaResult<Vec<u8>> {
        let q = quality.clamp(0.0, 1.0);
        let scale = scale_factor.max(0.25);

        match format {
            ImageFormatOption::Png => Self::encode_png(image, scale, strip_metadata),
            ImageFormatOption::Jpeg => Self::encode_jpeg(image, q, scale, strip_metadata),
            ImageFormatOption::Webp => Self::encode_webp(image, q),
            ImageFormatOption::Heic | ImageFormatOption::Avif => {
                if !ImageEncoderSupport::can_encode(format) {
                    return Err(MediaError::UnsupportedFormat(
                        format.raw_value().to_string(),
                    ));
                }
                Self::encode_via_ffmpeg(image, format, q)
            }
        }
    }

    fn encode_png(
        image: &DynamicImage,
        scale_factor: f64,
        strip_metadata: bool,
    ) -> MediaResult<Vec<u8>> {
        let rgba = image.to_rgba8();
        let (w, h) = rgba.dimensions();
        let mut raw_png = Vec::new();
        {
            let encoder = image::codecs::png::PngEncoder::new(&mut raw_png);
            encoder
                .write_image(rgba.as_raw(), w, h, image::ExtendedColorType::Rgba8)
                .map_err(|e| MediaError::EncodingFailed(e.to_string()))?;
        }
        let dpi = scale_factor * 72.0;
        let ppm = (dpi / 0.0254).round().clamp(1.0, u32::MAX as f64) as u32;
        Ok(rewrite_png_with_phys_and_strip(
            &raw_png,
            ppm,
            strip_metadata,
        ))
    }

    fn encode_jpeg(
        image: &DynamicImage,
        quality: f32,
        scale_factor: f64,
        strip_metadata: bool,
    ) -> MediaResult<Vec<u8>> {
        let rgb = flatten_to_rgb_white(image);
        let q_u8 = (quality * 100.0).round().clamp(1.0, 100.0) as u8;
        let mut out = Vec::new();
        {
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, q_u8);
            encoder
                .encode_image(&rgb)
                .map_err(|e| MediaError::EncodingFailed(e.to_string()))?;
        }
        if !strip_metadata {
            let dpi = (scale_factor * 72.0).round().clamp(72.0, 65535.0) as u16;
            stamp_jfif_dpi(&mut out, dpi);
        }
        Ok(out)
    }

    fn encode_webp(image: &DynamicImage, quality: f32) -> MediaResult<Vec<u8>> {
        let caps = ffmpeg_capabilities();
        if quality < 0.99
            && caps.available
            && caps.has_libwebp
            && let Ok(bytes) = Self::encode_via_ffmpeg(image, ImageFormatOption::Webp, quality)
        {
            return Ok(bytes);
        }

        let rgba = image.to_rgba8();
        let (w, h) = rgba.dimensions();
        let mut out = Vec::new();
        let encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut out);
        encoder
            .encode(rgba.as_raw(), w, h, image::ExtendedColorType::Rgba8)
            .map_err(|e| MediaError::EncodingFailed(e.to_string()))?;
        Ok(out)
    }

    fn encode_via_ffmpeg(
        image: &DynamicImage,
        format: ImageFormatOption,
        quality: f32,
    ) -> MediaResult<Vec<u8>> {
        let mut png_bytes = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .map_err(|e| MediaError::EncodingFailed(e.to_string()))?;

        let ext = format.raw_value();
        let (out_tmp_path, _out_cleanup) = create_temp_file("snapshotty_enc", &format!(".{ext}"))?;

        let mut cmd = Command::new(ffmpeg_bin());
        cmd.arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-y")
            .arg("-f")
            .arg("image2pipe")
            .arg("-vcodec")
            .arg("png")
            .arg("-i")
            .arg("pipe:0")
            .arg("-frames:v")
            .arg("1");

        match format {
            ImageFormatOption::Webp => {
                let q = (quality * 100.0).round().clamp(1.0, 100.0) as u32;
                cmd.arg("-c:v")
                    .arg("libwebp")
                    .arg("-quality")
                    .arg(q.to_string())
                    .arg("-f")
                    .arg("webp");
            }
            ImageFormatOption::Avif => {
                let crf = ((1.0 - quality) * 55.0).round().clamp(4.0, 60.0) as u32;
                let caps = ffmpeg_capabilities();
                if caps.has_av1 {
                    cmd.arg("-c:v")
                        .arg("libaom-av1")
                        .arg("-still-picture")
                        .arg("1")
                        .arg("-crf")
                        .arg(crf.to_string())
                        .arg("-b:v")
                        .arg("0");
                }
                cmd.arg("-f").arg("avif");
            }
            ImageFormatOption::Heic => {
                let crf = ((1.0 - quality) * 45.0).round().clamp(4.0, 50.0) as u32;
                cmd.arg("-c:v")
                    .arg("libx265")
                    .arg("-crf")
                    .arg(crf.to_string())
                    .arg("-f")
                    .arg("heif");
            }
            _ => {
                return Err(MediaError::UnsupportedFormat(ext.to_string()));
            }
        }

        cmd.arg(&out_tmp_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&png_bytes)?;
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(MediaError::EncodingFailed(format!(
                "ffmpeg {ext} encode failed: {stderr}"
            )));
        }
        let encoded = std::fs::read(&out_tmp_path)?;
        if encoded.is_empty() {
            return Err(MediaError::EncodingFailed(format!(
                "ffmpeg produced empty {ext} output"
            )));
        }
        Ok(encoded)
    }
}

/// Resizes and encodes images with optional target file-size optimization via
/// binary search on lossy quality.
pub struct ImageOptimizer;

impl ImageOptimizer {
    pub fn optimize(
        image: &DynamicImage,
        format: ImageFormatOption,
        quality: f32,
        max_dimension: Option<u32>,
        scale_percent: Option<f32>,
        max_file_size_kb: Option<u64>,
    ) -> MediaResult<(Vec<u8>, ImageFormatOption)> {
        if !ImageEncoderSupport::can_encode(format) {
            return Err(MediaError::UnsupportedFormat(
                format.raw_value().to_string(),
            ));
        }

        let (orig_w, orig_h) = image.dimensions();
        if orig_w == 0 || orig_h == 0 {
            return Err(MediaError::ImageConversion("empty image".to_string()));
        }

        let mut target_w = orig_w as f64;
        let mut target_h = orig_h as f64;

        if let Some(pct) = scale_percent {
            let factor = (pct as f64 / 100.0).clamp(0.05, 4.0);
            target_w = (target_w * factor).round().max(1.0);
            target_h = (target_h * factor).round().max(1.0);
        }

        if let Some(max_dim) = max_dimension
            && max_dim > 0
            && target_w.max(target_h) > max_dim as f64
        {
            let factor = max_dim as f64 / target_w.max(target_h);
            target_w = (target_w * factor).round().max(1.0);
            target_h = (target_h * factor).round().max(1.0);
        }

        let tw = target_w as u32;
        let th = target_h as u32;
        let working = if tw != orig_w || th != orig_h {
            image.resize_exact(tw, th, FilterType::Lanczos3)
        } else {
            image.clone()
        };

        let initial_q = quality.clamp(0.05, 1.0);
        let initial_bytes = ImageEncoder::encode_to_bytes(&working, format, initial_q, 1.0, false)?;

        let Some(max_kb) = max_file_size_kb else {
            return Ok((initial_bytes, format));
        };
        let limit_bytes = (max_kb as usize).saturating_mul(1024);
        if initial_bytes.len() <= limit_bytes || !ImageEncoderSupport::is_lossy(format) {
            return Ok((initial_bytes, format));
        }

        let mut low = 0.05f32;
        let mut high = initial_q;
        let mut best_fitting: Option<Vec<u8>> = None;
        let mut smallest = initial_bytes;

        for _ in 0..8 {
            let mid = (low + high) * 0.5;
            let candidate = ImageEncoder::encode_to_bytes(&working, format, mid, 1.0, false)?;
            if candidate.len() < smallest.len() {
                smallest = candidate.clone();
            }
            if candidate.len() <= limit_bytes {
                best_fitting = Some(candidate);
                low = mid;
            } else {
                high = mid;
            }
        }

        Ok((best_fitting.unwrap_or(smallest), format))
    }
}

/// Converts video files to animated GIFs using `ffmpeg` two-pass
/// `palettegen` / `paletteuse`.
pub struct GifConverter;

impl GifConverter {
    pub fn convert_video_to_gif(
        video_path: &Path,
        output_gif_path: &Path,
        fps: Option<u32>,
        max_width: Option<u32>,
        progress_cb: Option<&dyn Fn(f64)>,
    ) -> MediaResult<()> {
        if !video_path.is_file() {
            return Err(MediaError::GifConversionFailed(format!(
                "video file not found: {}",
                video_path.display()
            )));
        }
        if let Some(parent) = output_gif_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let fps = fps.unwrap_or(DEFAULT_GIF_FPS).clamp(1, 60);
        let max_width = max_width.unwrap_or(DEFAULT_GIF_MAX_WIDTH).max(16);
        let vf_scale = format!("fps={fps},scale='min({max_width},iw)':-1:flags=lanczos");

        if let Some(cb) = progress_cb {
            cb(0.05);
        }

        let (palette_path, _palette_cleanup) = create_temp_file("snapshotty_palette", ".png")?;

        // Pass 1: generate optimal palette
        let pass1 = Command::new(ffmpeg_bin())
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-y")
            .arg("-i")
            .arg(video_path)
            .arg("-vf")
            .arg(format!("{vf_scale},palettegen=stats_mode=diff"))
            .arg(&palette_path)
            .output()?;

        if !pass1.status.success() {
            let err = String::from_utf8_lossy(&pass1.stderr).trim().to_string();
            return Err(MediaError::GifConversionFailed(format!(
                "palettegen failed: {err}"
            )));
        }

        if let Some(cb) = progress_cb {
            cb(0.45);
        }

        // Pass 2: encode GIF using paletteuse
        let pass2 = Command::new(ffmpeg_bin())
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-y")
            .arg("-i")
            .arg(video_path)
            .arg("-i")
            .arg(&palette_path)
            .arg("-lavfi")
            .arg(format!(
                "{vf_scale} [x]; [x][1:v] paletteuse=dither=bayer:bayer_scale=5:diff_mode=rectangle"
            ))
            .arg("-loop")
            .arg("0")
            .arg(output_gif_path)
            .output()?;

        if !pass2.status.success() {
            let err = String::from_utf8_lossy(&pass2.stderr).trim().to_string();
            return Err(MediaError::GifConversionFailed(format!(
                "paletteuse failed: {err}"
            )));
        }

        if let Some(cb) = progress_cb {
            cb(1.0);
        }
        Ok(())
    }
}

/// Resizes animated GIFs in pure Rust via `gif` + `image`, preserving per-frame
/// delays and infinite/finite loop count.
pub struct GifResizer;

impl GifResizer {
    pub fn resize_gif(
        input_gif: &Path,
        output_gif: &Path,
        width: u32,
        height: u32,
        progress_cb: Option<&dyn Fn(f64)>,
    ) -> MediaResult<()> {
        Self::resize_gif_range(input_gif, output_gif, width, height, None, progress_cb)
    }

    /// Like [`Self::resize_gif`], keeping only frames shown inside `range` (`(start, end)` seconds).
    /// Frames straddling either edge are kept with their delay shortened to the visible part.
    pub fn resize_gif_range(
        input_gif: &Path,
        output_gif: &Path,
        width: u32,
        height: u32,
        range: Option<(f64, f64)>,
        progress_cb: Option<&dyn Fn(f64)>,
    ) -> MediaResult<()> {
        let target_w = u16::try_from(width.max(1))
            .map_err(|_| MediaError::GifConversionFailed("width exceeds u16".to_string()))?;
        let target_h = u16::try_from(height.max(1))
            .map_err(|_| MediaError::GifConversionFailed("height exceeds u16".to_string()))?;

        let file = File::open(input_gif)?;
        let mut opts = gif::DecodeOptions::new();
        opts.set_color_output(gif::ColorOutput::RGBA);
        let mut decoder = opts
            .read_info(BufReader::new(file))
            .map_err(|e| MediaError::GifConversionFailed(e.to_string()))?;

        let src_w = decoder.width() as u32;
        let src_h = decoder.height() as u32;
        if src_w == 0 || src_h == 0 {
            return Err(MediaError::GifConversionFailed(
                "empty GIF dimensions".to_string(),
            ));
        }
        let repeat: Repeat = decoder.repeat();

        struct DecodedFrame {
            canvas: RgbaImage,
            delay: u16,
        }

        let mut canvas = RgbaImage::new(src_w, src_h);
        let mut frames = Vec::new();
        let mut elapsed_cs: u64 = 0;

        while let Some(frame) = decoder
            .read_next_frame()
            .map_err(|e| MediaError::GifConversionFailed(e.to_string()))?
        {
            let previous_canvas = if frame.dispose == DisposalMethod::Previous {
                Some(canvas.clone())
            } else {
                None
            };

            let fw = frame.width as u32;
            let fh = frame.height as u32;
            let fx = frame.left as u32;
            let fy = frame.top as u32;

            for y in 0..fh {
                let dst_y = fy + y;
                if dst_y >= src_h {
                    continue;
                }
                for x in 0..fw {
                    let dst_x = fx + x;
                    if dst_x >= src_w {
                        continue;
                    }
                    let idx = ((y * fw + x) * 4) as usize;
                    let alpha = frame.buffer[idx + 3];
                    if alpha > 0 {
                        canvas.put_pixel(
                            dst_x,
                            dst_y,
                            image::Rgba([
                                frame.buffer[idx],
                                frame.buffer[idx + 1],
                                frame.buffer[idx + 2],
                                alpha,
                            ]),
                        );
                    }
                }
            }

            frames.push(DecodedFrame {
                canvas: canvas.clone(),
                delay: frame.delay,
            });
            // Frame timing in hundredths of a second (GIF delay units).
            if let Some((start, end)) = range {
                let delay = frame.delay;
                let frame_start = elapsed_cs;
                elapsed_cs += u64::from(delay);
                let (s_cs, e_cs) = ((start * 100.0).round() as i64, (end * 100.0).round() as i64);
                let (f0, f1) = (frame_start as i64, elapsed_cs as i64);
                let keep = if delay == 0 {
                    f0 >= s_cs && f0 < e_cs
                } else {
                    f1 > s_cs && f0 < e_cs
                };
                if keep {
                    if delay > 0 {
                        let visible = (f1.min(e_cs) - f0.max(s_cs)).max(1);
                        if let Some(last) = frames.last_mut() {
                            last.delay = u16::try_from(visible).unwrap_or(u16::MAX);
                        }
                    }
                } else {
                    frames.pop();
                }
            }

            match frame.dispose {
                DisposalMethod::Background => {
                    for y in 0..fh {
                        let dst_y = fy + y;
                        if dst_y >= src_h {
                            continue;
                        }
                        for x in 0..fw {
                            let dst_x = fx + x;
                            if dst_x < src_w {
                                canvas.put_pixel(dst_x, dst_y, image::Rgba([0, 0, 0, 0]));
                            }
                        }
                    }
                }
                DisposalMethod::Previous => {
                    if let Some(prev) = previous_canvas {
                        canvas = prev;
                    }
                }
                DisposalMethod::Any | DisposalMethod::Keep => {}
            }
        }

        if frames.is_empty() {
            return Err(MediaError::GifConversionFailed(if range.is_some() {
                "the trimmed range contains no GIF frames".to_string()
            } else {
                "no frames decoded from input GIF".to_string()
            }));
        }

        if let Some(parent) = output_gif.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let out_file = File::create(output_gif)?;
        let mut encoder = Encoder::new(BufWriter::new(out_file), target_w, target_h, &[])
            .map_err(|e| MediaError::GifConversionFailed(e.to_string()))?;
        encoder
            .set_repeat(repeat)
            .map_err(|e| MediaError::GifConversionFailed(e.to_string()))?;

        let total = frames.len();
        for (i, item) in frames.into_iter().enumerate() {
            let resized = image::imageops::resize(
                &item.canvas,
                target_w as u32,
                target_h as u32,
                FilterType::Lanczos3,
            );
            let mut raw = resized.into_raw();
            let mut out_frame = Frame::from_rgba_speed(target_w, target_h, &mut raw, 10);
            out_frame.delay = item.delay;
            out_frame.dispose = DisposalMethod::Background;
            encoder
                .write_frame(&out_frame)
                .map_err(|e| MediaError::GifConversionFailed(e.to_string()))?;

            if let Some(cb) = progress_cb {
                cb((i + 1) as f64 / total as f64);
            }
        }

        Ok(())
    }
}

/// Inserts or replaces the `pHYs` DPI chunk in a PNG stream and optionally
/// strips ancillary metadata chunks (`eXIf`, `tEXt`, `iTXt`, `zTXt`, `tIME`).
fn rewrite_png_with_phys_and_strip(
    png_bytes: &[u8],
    pixels_per_meter: u32,
    strip_metadata: bool,
) -> Vec<u8> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if png_bytes.len() < 8 || &png_bytes[..8] != PNG_SIG {
        return png_bytes.to_vec();
    }

    let mut out = Vec::with_capacity(png_bytes.len() + 21);
    out.extend_from_slice(PNG_SIG);

    let mut phys_data = [0u8; 9];
    phys_data[0..4].copy_from_slice(&pixels_per_meter.to_be_bytes());
    phys_data[4..8].copy_from_slice(&pixels_per_meter.to_be_bytes());
    phys_data[8] = 1; // Unit = Meter

    let mut phys_written = false;
    let mut cursor = Cursor::new(&png_bytes[8..]);
    let mut len_buf = [0u8; 4];

    while cursor.read_exact(&mut len_buf).is_ok() {
        let len = u32::from_be_bytes(len_buf) as usize;
        let mut chunk_type = [0u8; 4];
        if cursor.read_exact(&mut chunk_type).is_err() {
            return png_bytes.to_vec();
        }
        let mut data = vec![0u8; len];
        if cursor.read_exact(&mut data).is_err() {
            return png_bytes.to_vec();
        }
        let mut crc_buf = [0u8; 4];
        if cursor.read_exact(&mut crc_buf).is_err() {
            return png_bytes.to_vec();
        }

        if &chunk_type == b"pHYs" {
            continue;
        }
        if strip_metadata && matches!(&chunk_type, b"eXIf" | b"tEXt" | b"iTXt" | b"zTXt" | b"tIME")
        {
            continue;
        }
        if !phys_written && &chunk_type == b"IDAT" {
            write_png_chunk(&mut out, *b"pHYs", &phys_data);
            phys_written = true;
        }

        write_png_chunk(&mut out, chunk_type, &data);

        if &chunk_type == b"IHDR" && !phys_written {
            write_png_chunk(&mut out, *b"pHYs", &phys_data);
            phys_written = true;
        }
    }

    out
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let crc = png_crc32(&chunk_type, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn png_crc32(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in chunk_type.iter().chain(data.iter()) {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn stamp_jfif_dpi(jpeg: &mut [u8], dpi: u16) {
    // Standard JFIF APP0 header begins at offset 2: FF E0 len(2) "JFIF\0" ver(2) units(1) x(2) y(2)
    if jpeg.len() >= 18
        && jpeg[0] == 0xFF
        && jpeg[1] == 0xD8
        && jpeg[2] == 0xFF
        && jpeg[3] == 0xE0
        && &jpeg[6..11] == b"JFIF\0"
    {
        jpeg[13] = 1; // dots per inch
        jpeg[14..16].copy_from_slice(&dpi.to_be_bytes());
        jpeg[16..18].copy_from_slice(&dpi.to_be_bytes());
    }
}

// =============================================================================
// Quick Access Optimization Parity (Level Ladder + 2-Stage Size Cap + Savings)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuickAccessOptimizeSourceInfo {
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub native_scale: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuickAccessOptimizeLevel {
    pub fraction: f64,
    pub scale: f64,
    pub pixel_width: u32,
    pub pixel_height: u32,
}

impl QuickAccessOptimizeLevel {
    pub fn is_original(&self) -> bool {
        (self.fraction - 1.0).abs() < 0.001
    }

    pub fn scale_label(&self) -> String {
        let rounded = (self.scale * 100.0).round() / 100.0;
        if (rounded - rounded.round()).abs() < 0.01 {
            format!("{}x", rounded.round() as u32)
        } else {
            let s = format!("{rounded:.2}");
            let trimmed = s.trim_end_matches('0').trim_end_matches('.');
            format!("{trimmed}x")
        }
    }

    pub fn dimensions_label(&self) -> String {
        format!("{}×{}", self.pixel_width, self.pixel_height)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuickAccessOptimizeFormat {
    #[default]
    Original,
    Png,
    Jpeg,
    Webp,
    Heic,
    Avif,
}

impl QuickAccessOptimizeFormat {
    pub fn file_extension(&self, for_original: &str) -> String {
        let orig = for_original
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        match self {
            Self::Original => {
                if orig.is_empty() {
                    "png".to_string()
                } else {
                    orig
                }
            }
            Self::Png => "png".to_string(),
            Self::Jpeg => {
                if orig == "jpeg" {
                    "jpeg".to_string()
                } else {
                    "jpg".to_string()
                }
            }
            Self::Webp => "webp".to_string(),
            Self::Heic => {
                if orig == "heif" {
                    "heif".to_string()
                } else {
                    "heic".to_string()
                }
            }
            Self::Avif => "avif".to_string(),
        }
    }

    pub fn is_lossy(&self) -> bool {
        matches!(self, Self::Jpeg | Self::Webp | Self::Heic | Self::Avif)
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::Webp => "WebP",
            Self::Heic => "HEIC",
            Self::Avif => "AVIF",
        }
    }

    pub fn to_image_format_option(&self, original_ext: &str) -> ImageFormatOption {
        match self {
            Self::Original => {
                ImageFormatOption::from_toml(original_ext).unwrap_or(ImageFormatOption::Png)
            }
            Self::Png => ImageFormatOption::Png,
            Self::Jpeg => ImageFormatOption::Jpeg,
            Self::Webp => ImageFormatOption::Webp,
            Self::Heic => ImageFormatOption::Heic,
            Self::Avif => ImageFormatOption::Avif,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickAccessOptimizeSettings {
    pub scale_percent: u32,
    pub format: QuickAccessOptimizeFormat,
    pub quality_percent: u32,
    pub max_file_size: Option<usize>,
}

impl QuickAccessOptimizeSettings {
    pub const SCALE_RANGE: std::ops::RangeInclusive<u32> = 10..=100;
    pub const QUALITY_RANGE: std::ops::RangeInclusive<u32> = 10..=100;
    pub const MIN_MAX_FILE_SIZE: usize = 10_000;

    pub fn clamped(&self) -> Self {
        Self {
            scale_percent: self
                .scale_percent
                .clamp(*Self::SCALE_RANGE.start(), *Self::SCALE_RANGE.end()),
            format: self.format,
            quality_percent: self
                .quality_percent
                .clamp(*Self::QUALITY_RANGE.start(), *Self::QUALITY_RANGE.end()),
            max_file_size: self.max_file_size.map(|v| v.max(Self::MIN_MAX_FILE_SIZE)),
        }
    }

    pub fn summary(&self) -> String {
        let clamped = self.clamped();
        if clamped.format.is_lossy() {
            format!(
                "{}% · {} {}",
                clamped.scale_percent,
                clamped.format.display_name(),
                clamped.quality_percent
            )
        } else {
            format!(
                "{}% · {}",
                clamped.scale_percent,
                clamped.format.display_name()
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuickAccessOptimizeRendering {
    pub data: Vec<u8>,
    pub file_extension: String,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub scale: f64,
    pub quality_percent: Option<u32>,
    pub meets_file_size_limit: bool,
}

impl QuickAccessOptimizeRendering {
    pub fn dimensions_label(&self) -> String {
        format!("{}×{}", self.pixel_width, self.pixel_height)
    }
}

pub struct QuickAccessOptimizeMenuFormatting;

impl QuickAccessOptimizeMenuFormatting {
    pub fn savings_label(byte_count: usize, original_byte_count: Option<usize>) -> Option<String> {
        let orig = original_byte_count?;
        if orig == 0 || byte_count >= orig {
            return None;
        }
        let pct = (((orig - byte_count) as f64 / orig as f64) * 100.0).round() as u32;
        if pct == 0 {
            None
        } else {
            Some(format!("\u{2212}{pct}%"))
        }
    }
}

pub struct QuickAccessImageOptimizer;

impl QuickAccessImageOptimizer {
    pub const MINIMUM_LEVEL_LONG_EDGE: u32 = 320;
    pub const MINIMUM_CAP_LONG_EDGE: u32 = 160;

    pub fn levels(source: QuickAccessOptimizeSourceInfo) -> Vec<QuickAccessOptimizeLevel> {
        let native_scale = if source.native_scale.is_finite() && source.native_scale >= 1.0 {
            source.native_scale
        } else {
            1.0
        };
        let fractions: &[f64] = if native_scale >= 2.0 {
            &[0.25, 0.5, 0.75, 1.0]
        } else {
            &[0.5, 0.75, 1.0]
        };

        fractions
            .iter()
            .filter_map(|&fraction| {
                let pw = ((f64::from(source.pixel_width) * fraction).round() as u32).max(1);
                let ph = ((f64::from(source.pixel_height) * fraction).round() as u32).max(1);
                let is_original = (fraction - 1.0).abs() < 0.001;
                if !is_original && pw.max(ph) < Self::MINIMUM_LEVEL_LONG_EDGE {
                    return None;
                }
                Some(QuickAccessOptimizeLevel {
                    fraction,
                    scale: native_scale * fraction,
                    pixel_width: pw,
                    pixel_height: ph,
                })
            })
            .collect()
    }

    pub fn native_scale_from_dpi(dpi: Option<f64>) -> Option<f64> {
        let d = dpi?;
        if !d.is_finite() || d <= 0.0 {
            return None;
        }
        let ratio = d / 72.0;
        let snapped = ratio.round();
        if snapped >= 1.0 && (ratio - snapped).abs() <= 0.15 {
            Some(snapped)
        } else {
            Some((ratio * 100.0).round() / 100.0)
        }
    }

    pub fn supports_path(path: &Path) -> bool {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return false;
        };
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "webp" | "heic" | "heif" | "avif"
        )
    }

    pub fn render_level(
        level: &QuickAccessOptimizeLevel,
        image: &DynamicImage,
        file_extension: &str,
    ) -> MediaResult<Vec<u8>> {
        let format = ImageEncoderSupport::format_from_extension(file_extension)
            .unwrap_or(ImageFormatOption::Png);
        let tw = level.pixel_width.max(1);
        let th = level.pixel_height.max(1);
        let working = if image.width() != tw || image.height() != th {
            image.resize_exact(tw, th, FilterType::Lanczos3)
        } else {
            image.clone()
        };
        ImageEncoder::encode_to_bytes(&working, format, 0.85, level.scale, false)
    }

    pub fn render_settings(
        settings: &QuickAccessOptimizeSettings,
        image: &DynamicImage,
        source: QuickAccessOptimizeSourceInfo,
        original_extension: &str,
    ) -> MediaResult<QuickAccessOptimizeRendering> {
        let clamped = settings.clamped();
        let file_extension = clamped.format.file_extension(original_extension);
        let format_opt = clamped.format.to_image_format_option(original_extension);
        let base_fraction = f64::from(clamped.scale_percent) / 100.0;
        let native_scale = if source.native_scale.is_finite() && source.native_scale >= 1.0 {
            source.native_scale
        } else {
            1.0
        };
        let mut target_w = ((f64::from(source.pixel_width) * base_fraction).round() as u32).max(1);
        let mut target_h = ((f64::from(source.pixel_height) * base_fraction).round() as u32).max(1);
        let mut target_scale = native_scale * base_fraction;
        let is_lossy = ImageEncoderSupport::is_lossy(format_opt);
        let mut final_quality = if is_lossy {
            Some(clamped.quality_percent)
        } else {
            None
        };

        let mut working = if image.width() != target_w || image.height() != target_h {
            image.resize_exact(target_w, target_h, FilterType::Lanczos3)
        } else {
            image.clone()
        };
        let mut data = ImageEncoder::encode_to_bytes(
            &working,
            format_opt,
            (clamped.quality_percent as f32) / 100.0,
            target_scale,
            false,
        )?;

        let Some(limit) = clamped.max_file_size else {
            return Ok(QuickAccessOptimizeRendering {
                data,
                file_extension,
                pixel_width: target_w,
                pixel_height: target_h,
                scale: target_scale,
                quality_percent: final_quality,
                meets_file_size_limit: true,
            });
        };

        // Stage 1: binary search lossy quality at requested dimensions.
        if data.len() > limit && is_lossy {
            let mut low = *QuickAccessOptimizeSettings::QUALITY_RANGE.start();
            let mut high = clamped.quality_percent;
            let mut best: Option<(u32, Vec<u8>)> = None;
            for _ in 0..8 {
                if low > high {
                    break;
                }
                let mid = (low + high) / 2;
                let cand = ImageEncoder::encode_to_bytes(
                    &working,
                    format_opt,
                    (mid as f32) / 100.0,
                    target_scale,
                    false,
                )?;
                if cand.len() <= limit {
                    best = Some((mid, cand));
                    low = mid + 1;
                } else if mid == 0 {
                    break;
                } else {
                    high = mid - 1;
                }
                if low == high && best.is_some() {
                    break;
                }
            }
            if let Some((q, bytes)) = best {
                data = bytes;
                final_quality = Some(q);
            }
        }

        // Stage 2: downscale dimensions if Stage 1 did not fit within byte cap.
        if data.len() > limit {
            for shrink in [0.85, 0.70, 0.55, 0.40, 0.28, 0.20, 0.14] {
                let sw = ((f64::from(target_w) * shrink).round() as u32).max(1);
                let sh = ((f64::from(target_h) * shrink).round() as u32).max(1);
                if sw.max(sh) < Self::MINIMUM_CAP_LONG_EDGE {
                    break;
                }
                let scaled = native_scale * base_fraction * shrink;
                let img_s = image.resize_exact(sw, sh, FilterType::Lanczos3);
                let q = if is_lossy { 45 } else { 100 };
                let cand = ImageEncoder::encode_to_bytes(
                    &img_s,
                    format_opt,
                    (q as f32) / 100.0,
                    scaled,
                    false,
                )?;
                if cand.len() < data.len() {
                    data = cand;
                    target_w = sw;
                    target_h = sh;
                    target_scale = scaled;
                    working = img_s;
                    final_quality = if is_lossy { Some(q) } else { None };
                    if data.len() <= limit {
                        break;
                    }
                }
            }
        }
        let _ = working;

        let meets_limit = data.len() <= limit;
        Ok(QuickAccessOptimizeRendering {
            data,
            file_extension,
            pixel_width: target_w,
            pixel_height: target_h,
            scale: target_scale,
            quality_percent: final_quality,
            meets_file_size_limit: meets_limit,
        })
    }
}

#[cfg(test)]
mod quick_access_optimize_tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    fn noisy_rgba(w: u32, h: u32) -> DynamicImage {
        let mut seed: u32 = 0x9E37_79B9;
        let img = ImageBuffer::from_fn(w, h, |x, y| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let r = (seed >> 24) as u8;
            let g = ((x * 255) / w.max(1)) as u8;
            let b = ((y * 255) / h.max(1)) as u8;
            Rgba([r, g, b, 255])
        });
        DynamicImage::ImageRgba8(img)
    }

    #[test]
    fn retina_and_standard_ladders_match_expected_steps_and_min_size() {
        let retina = QuickAccessImageOptimizer::levels(QuickAccessOptimizeSourceInfo {
            pixel_width: 2880,
            pixel_height: 1800,
            native_scale: 2.0,
        });
        assert_eq!(
            retina.iter().map(|l| l.scale_label()).collect::<Vec<_>>(),
            vec!["0.5x", "1x", "1.5x", "2x"]
        );
        assert_eq!(
            retina
                .iter()
                .map(|l| l.dimensions_label())
                .collect::<Vec<_>>(),
            vec!["720×450", "1440×900", "2160×1350", "2880×1800"]
        );
        assert_eq!(retina.iter().filter(|l| l.is_original()).count(), 1);

        let std_1x = QuickAccessImageOptimizer::levels(QuickAccessOptimizeSourceInfo {
            pixel_width: 1920,
            pixel_height: 1080,
            native_scale: 1.0,
        });
        assert_eq!(
            std_1x.iter().map(|l| l.scale_label()).collect::<Vec<_>>(),
            vec!["0.5x", "0.75x", "1x"]
        );

        let small = QuickAccessImageOptimizer::levels(QuickAccessOptimizeSourceInfo {
            pixel_width: 800,
            pixel_height: 400,
            native_scale: 2.0,
        });
        assert_eq!(
            small.iter().map(|l| l.scale_label()).collect::<Vec<_>>(),
            vec!["1x", "1.5x", "2x"]
        );

        let tiny = QuickAccessImageOptimizer::levels(QuickAccessOptimizeSourceInfo {
            pixel_width: 300,
            pixel_height: 200,
            native_scale: 2.0,
        });
        assert_eq!(tiny.len(), 1);
        assert!(tiny[0].is_original());
    }

    #[test]
    fn dpi_snapping_savings_label_and_supports_path_match_spec() {
        assert_eq!(
            QuickAccessImageOptimizer::native_scale_from_dpi(Some(144.0)),
            Some(2.0)
        );
        assert_eq!(
            QuickAccessImageOptimizer::native_scale_from_dpi(Some(143.99)),
            Some(2.0)
        );
        assert_eq!(
            QuickAccessImageOptimizer::native_scale_from_dpi(Some(72.0)),
            Some(1.0)
        );
        assert_eq!(QuickAccessImageOptimizer::native_scale_from_dpi(None), None);

        assert_eq!(
            QuickAccessOptimizeMenuFormatting::savings_label(380, Some(1000)).as_deref(),
            Some("−62%")
        );
        assert_eq!(
            QuickAccessOptimizeMenuFormatting::savings_label(1000, Some(1000)),
            None
        );
        assert_eq!(
            QuickAccessOptimizeMenuFormatting::savings_label(10, None),
            None
        );

        assert!(QuickAccessImageOptimizer::supports_path(Path::new(
            "/tmp/a.PNG"
        )));
        assert!(QuickAccessImageOptimizer::supports_path(Path::new(
            "/tmp/a.webp"
        )));
        assert!(!QuickAccessImageOptimizer::supports_path(Path::new(
            "/tmp/a.gif"
        )));
        assert!(!QuickAccessImageOptimizer::supports_path(Path::new(
            "/tmp/a.mov"
        )));
    }

    #[test]
    fn two_stage_file_size_limit_reduces_quality_and_dimensions_to_fit() {
        let img = noisy_rgba(1200, 800);
        let source = QuickAccessOptimizeSourceInfo {
            pixel_width: 1200,
            pixel_height: 800,
            native_scale: 2.0,
        };
        let unlimited = QuickAccessImageOptimizer::render_settings(
            &QuickAccessOptimizeSettings {
                scale_percent: 100,
                format: QuickAccessOptimizeFormat::Jpeg,
                quality_percent: 95,
                max_file_size: None,
            },
            &img,
            source,
            "png",
        )
        .unwrap();
        let cap = (unlimited.data.len() / 3).max(12_000);
        let capped = QuickAccessImageOptimizer::render_settings(
            &QuickAccessOptimizeSettings {
                scale_percent: 100,
                format: QuickAccessOptimizeFormat::Jpeg,
                quality_percent: 95,
                max_file_size: Some(cap),
            },
            &img,
            source,
            "png",
        )
        .unwrap();
        assert!(capped.meets_file_size_limit);
        assert!(capped.data.len() <= cap);
        assert!(capped.quality_percent.unwrap_or(95) < 95);
    }
}
