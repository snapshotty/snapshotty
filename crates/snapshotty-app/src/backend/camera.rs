//! Webcam picture-in-picture for screen recordings.
//!
//! While a recording runs, the chosen camera (a Video4Linux device) is recorded to its own file with
//! ffmpeg, as fragmented MP4 so it survives a crash. When the recording stops, the camera is burned
//! into the saved video as a picture-in-picture in the bottom-right corner (circle, square or
//! rectangle, optionally mirrored). The camera file is not kept.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// A camera the system offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraDevice {
    /// `/dev/videoN`
    pub path: String,
    pub name: String,
}

/// Cameras (capture nodes) found under `/sys/class/video4linux`, first node of each device only.
pub fn list_cameras() -> Vec<CameraDevice> {
    list_cameras_in(Path::new("/sys/class/video4linux"))
}

fn list_cameras_in(root: &Path) -> Vec<CameraDevice> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut found: Vec<(u32, CameraDevice)> = entries
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            let number: u32 = file.strip_prefix("video")?.parse().ok()?;
            let dir = e.path();
            // A camera exposes extra nodes (metadata); only the first one captures video.
            let index = std::fs::read_to_string(dir.join("index")).unwrap_or_else(|_| "0".into());
            if index.trim() != "0" {
                return None;
            }
            let name = std::fs::read_to_string(dir.join("name"))
                .map(|n| n.trim().to_string())
                .unwrap_or_default();
            Some((
                number,
                CameraDevice {
                    path: format!("/dev/video{number}"),
                    name: if name.is_empty() { file } else { name },
                },
            ))
        })
        .collect();
    found.sort_by_key(|(n, _)| *n);
    found.into_iter().map(|(_, d)| d).collect()
}

/// The camera to use: the saved choice if it still exists, otherwise the first one.
pub fn pick_camera(saved: &str, available: &[CameraDevice]) -> Option<CameraDevice> {
    available
        .iter()
        .find(|c| !saved.is_empty() && c.path == saved)
        .or_else(|| available.first())
        .cloned()
}

/// Starts recording `device` to `out` (fragmented MP4). The caller stops it with SIGINT.
pub fn spawn_camera_recorder(device: &str, out: &Path) -> Result<Child> {
    Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "v4l2",
            "-i",
        ])
        .arg(device)
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+frag_keyframe+empty_moov+default_base_moof",
            "-flush_packets",
            "1",
        ])
        .arg(out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("could not start recording the camera {device}"))
}

/// Shape of the camera picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipShape {
    Circle,
    Square,
    Rectangle,
}

impl PipShape {
    pub fn from_setting(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "square" => Self::Square,
            "rectangle" | "rect" => Self::Rectangle,
            _ => Self::Circle,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PipOptions {
    pub shape: PipShape,
    pub mirror: bool,
    /// Width of the picture as a fraction of the video width.
    pub size_fraction: f64,
    /// Corner radius in video pixels for square and rectangle shapes.
    pub corner_radius: f64,
}

/// The ffmpeg `-filter_complex` that puts the camera (input 1) over the screen (input 0).
pub fn pip_filter(screen_width: u32, opts: PipOptions) -> String {
    let side = {
        let w = (f64::from(screen_width) * opts.size_fraction.clamp(0.08, 0.5)).round() as i64;
        ((w.max(64)) & !1) as u32
    };
    let margin = ((f64::from(screen_width) * 0.03).round() as u32).max(8);
    let mut chain = Vec::new();
    if opts.mirror {
        chain.push("hflip".to_string());
    }
    match opts.shape {
        PipShape::Rectangle => chain.push(format!("scale={side}:-2")),
        PipShape::Circle | PipShape::Square => {
            chain.push("crop='min(iw,ih)':'min(iw,ih)'".to_string());
            chain.push(format!("scale={side}:{side}"));
        }
    }
    let alpha = match opts.shape {
        PipShape::Circle => "if(lte(hypot(X-W/2,Y-H/2),min(W,H)/2),255,0)".to_string(),
        _ => {
            let r = opts.corner_radius.clamp(0.0, f64::from(side) / 2.0);
            format!(
                "if(gt(abs(X-W/2),W/2-{r})*gt(abs(Y-H/2),H/2-{r})*gt(hypot(abs(X-W/2)-(W/2-{r}),abs(Y-H/2)-(H/2-{r})),{r}),0,255)"
            )
        }
    };
    chain.push("format=rgba".to_string());
    chain.push(format!("geq=r='r(X,Y)':g='g(X,Y)':b='b(X,Y)':a='{alpha}'"));
    format!(
        "[1:v]{}[cam];[0:v][cam]overlay=x=main_w-overlay_w-{margin}:y=main_h-overlay_h-{margin}:eof_action=pass,format=yuv420p[out]",
        chain.join(",")
    )
}

/// Burns the camera recording into `screen` (replacing it). Audio is copied. The result is checked
/// to be as long as the original before it replaces it.
pub fn burn_in(screen: &Path, camera: &Path, opts: PipOptions) -> Result<()> {
    let info = snapshotty_video::MediaProbeInfo::probe(screen)?;
    let filter = pip_filter(info.natural_size.width.round() as u32, opts);
    let ext = screen.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let tmp: PathBuf = screen.with_file_name(format!(".camera-burn.{ext}"));
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(screen)
        .arg("-i")
        .arg(camera)
        .args([
            "-filter_complex",
            &filter,
            "-map",
            "[out]",
            "-map",
            "0:a?",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "20",
            "-c:a",
            "copy",
        ]);
    if ext == "mp4" {
        cmd.args(["-movflags", "+faststart"]);
    } else {
        cmd.args(["-f", "mov"]);
    }
    let status = cmd
        .arg(&tmp)
        .stdin(Stdio::null())
        .status()
        .context("could not run ffmpeg")?;
    let ok = status.success()
        && snapshotty_video::MediaProbeInfo::probe(&tmp)
            .is_ok_and(|i| (i.duration_seconds - info.duration_seconds).abs() < 1.0);
    if !ok {
        let _ = std::fs::remove_file(&tmp);
        bail!("ffmpeg could not add the camera picture");
    }
    std::fs::rename(&tmp, screen).context("could not replace the recording")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn have_ffmpeg() -> bool {
        Command::new("ffmpeg").arg("-version").output().is_ok()
    }

    fn solid(path: &Path, color: &str, w: u32, h: u32, secs: u32) {
        let ok = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("color=c={color}:s={w}x{h}:r=10:d={secs}"))
            .args(["-f", "lavfi", "-i"])
            .arg(format!("sine=frequency=440:duration={secs}"))
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"])
            .arg(path)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }

    /// RGB of the pixel at (x, y) of the first frame.
    fn pixel(video: &Path, x: u32, y: u32) -> [u8; 3] {
        let out = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(video)
            .args([
                "-vf",
                &format!("format=rgb24,crop=1:1:{x}:{y}"),
                "-frames:v",
                "1",
            ])
            .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
            .output()
            .unwrap();
        [out.stdout[0], out.stdout[1], out.stdout[2]]
    }

    fn near(p: [u8; 3], want: [u8; 3]) -> bool {
        p.iter()
            .zip(want)
            .all(|(a, b)| (i32::from(*a) - i32::from(b)).abs() < 60)
    }

    #[test]
    fn a_circular_camera_lands_in_the_corner_with_round_edges() {
        if !have_ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let screen = dir.path().join("screen.mp4");
        let cam = dir.path().join("cam.mp4");
        solid(&screen, "blue", 640, 360, 2);
        solid(&cam, "red", 320, 240, 2);
        burn_in(
            &screen,
            &cam,
            PipOptions {
                shape: PipShape::Circle,
                mirror: true,
                size_fraction: 0.25,
                corner_radius: 16.0,
            },
        )
        .unwrap();

        let info = snapshotty_video::MediaProbeInfo::probe(&screen).unwrap();
        assert_eq!(
            (
                info.natural_size.width as u32,
                info.natural_size.height as u32
            ),
            (640, 360)
        );
        assert!((info.duration_seconds - 2.0).abs() < 0.6);
        assert_eq!(
            info.audio_track_ids.len(),
            1,
            "the recording's audio is kept"
        );

        // Picture 160 px wide, margin 19 px: it spans x 461..621, y 181..341, centre (541, 261).
        assert!(
            near(pixel(&screen, 541, 261), [255, 0, 0]),
            "camera in the middle"
        );
        assert!(
            near(pixel(&screen, 10, 10), [0, 0, 255]),
            "screen elsewhere"
        );
        // The square's corner lies outside the circle, so the screen shows through.
        assert!(
            near(pixel(&screen, 464, 184), [0, 0, 255]),
            "circle corner is cut"
        );
    }

    #[test]
    fn a_rectangle_keeps_the_camera_aspect_and_square_corners_are_rounded() {
        if !have_ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let screen = dir.path().join("screen.mp4");
        let cam = dir.path().join("cam.mp4");
        solid(&screen, "blue", 640, 360, 1);
        solid(&cam, "red", 320, 240, 1);
        burn_in(
            &screen,
            &cam,
            PipOptions {
                shape: PipShape::Rectangle,
                mirror: false,
                size_fraction: 0.25,
                corner_radius: 30.0,
            },
        )
        .unwrap();
        // 160x120 picture at x 461..621, y 221..341.
        assert!(near(pixel(&screen, 541, 281), [255, 0, 0]));
        assert!(
            near(pixel(&screen, 541, 200), [0, 0, 255]),
            "above the picture"
        );
        assert!(
            near(pixel(&screen, 463, 223), [0, 0, 255]),
            "rounded corner is cut"
        );
    }

    #[test]
    fn cameras_are_listed_from_sysfs_and_the_saved_one_wins() {
        let root = tempfile::tempdir().unwrap();
        for (n, name, index) in [
            (0, "Integrated Camera", "0"),
            (1, "Integrated Camera", "1"),
            (2, "USB Webcam", "0"),
        ] {
            let d = root.path().join(format!("video{n}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("name"), format!("{name}\n")).unwrap();
            std::fs::write(d.join("index"), index).unwrap();
        }
        let cams = list_cameras_in(root.path());
        assert_eq!(
            cams.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
            vec!["/dev/video0", "/dev/video2"],
            "metadata node video1 is skipped"
        );
        assert_eq!(
            pick_camera("/dev/video2", &cams).unwrap().name,
            "USB Webcam"
        );
        assert_eq!(pick_camera("/dev/gone", &cams).unwrap().path, "/dev/video0");
        assert_eq!(pick_camera("", &[]), None);
    }

    #[test]
    fn shape_names_map_with_circle_as_the_default() {
        assert_eq!(PipShape::from_setting("square"), PipShape::Square);
        assert_eq!(PipShape::from_setting("Rectangle"), PipShape::Rectangle);
        assert_eq!(PipShape::from_setting("anything"), PipShape::Circle);
    }
}
