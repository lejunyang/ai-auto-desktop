//! Video for `aad assist`, encoded by an ffmpeg the host provides.
//!
//! This project ships no encoder. `--ffmpeg`, then `AAD_FFMPEG`, then `ffmpeg`
//! on PATH is used when it runs; each video codec is offered only when one of
//! its encoders passes a trial at startup, so a listed but unusable encoder
//! (NVENC without an NVIDIA GPU, AMF without AMD) is never chosen.
//!
//! Pictures are fed to ffmpeg one at a time as raw pixels, and only when the
//! screen changed: a still screen costs nothing, and a small change costs a
//! small frame, because the encoder codes unchanged blocks as skipped. Each
//! frame must come out before the next goes in; an encoder that holds frames
//! back (Media Foundation's H.264 does until its input ends) fails the trial.
//!
//! ffmpeg writes H.264 as FLV and VP9/AV1 as IVF: both put each frame's
//! length before it, so a frame is passed on the moment it is complete
//! instead of when the next one starts. H.264 leaves as Annex B with its
//! parameter sets in front of every keyframe, so any decoder can start there;
//! VP9 and AV1 frames leave as they are, the form WebCodecs decodes.
use super::{Codec, PixelFormat, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How video is encoded, from the command line.
#[derive(Clone, Debug)]
pub struct Settings {
    /// 1..100, mapped onto each encoder's own quantizer scale.
    pub quality: u8,
    /// Target bitrate in kbit/s; constant quality when not given.
    pub bitrate: Option<u32>,
    /// Frames between keyframes; 0 for only the first.
    pub gop: u32,
    /// The encoder's speed preset; each encoder's fastest when not given.
    pub preset: Option<String>,
    /// Full-resolution chroma (4:4:4) instead of 4:2:0.
    pub chroma444: bool,
    /// Output options passed to ffmpeg as they are.
    pub extra: Vec<String>,
    /// The frame rate ffmpeg is told; frames still come only on change.
    pub fps: u32,
    /// Largest output size; 0 for no limit.
    pub max_width: u32,
    pub max_height: u32,
}

/// An ffmpeg that ran.
#[derive(Clone, Debug)]
pub struct Ffmpeg {
    pub path: PathBuf,
    pub version: String,
}

/// The ffmpeg to use before checking that it runs: `explicit`, `AAD_FFMPEG`
/// or PATH, with whether it was asked for by name. A bare executable name is
/// looked up on PATH the way the command would.
fn resolve(explicit: Option<&Path>) -> Option<(PathBuf, bool)> {
    let from_env = std::env::var_os("AAD_FFMPEG")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    resolve_in(explicit, from_env, &path_dirs())
}

fn resolve_in(
    explicit: Option<&Path>,
    from_env: Option<PathBuf>,
    dirs: &[PathBuf],
) -> Option<(PathBuf, bool)> {
    match explicit.map(Path::to_path_buf).or(from_env) {
        Some(path) => Some((search_named(&path, dirs).unwrap_or(path), true)),
        None => search_named(Path::new("ffmpeg"), dirs).map(|path| (path, false)),
    }
}

/// The directories a bare executable name is looked up in.
fn path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect())
        .unwrap_or_default()
}

/// A bare executable name as a file on PATH; any other path is left for the
/// command to resolve itself.
fn search_named(path: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
    if path.is_absolute() || path.components().count() != 1 {
        return None;
    }
    let name = path.to_str()?;
    let mut names = vec![name.to_string()];
    if cfg!(windows) && path.extension().is_none() {
        names.push(format!("{name}.exe"));
    }
    dirs.iter()
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| executable(candidate))
}

/// Whether `path` is a file the command would run: the same test the
/// platform's own PATH search makes, so the path fixed here is the one that
/// executes. On Unix that is an executable file for this user; a directory
/// or a plain file without execute permission is passed over, as execvp
/// would pass it over.
fn executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // access(2) answers for the user who would execute it, including
        // ACLs and root, rather than the mode bits alone.
        // SAFETY: `path` is a valid NUL-terminated C string.
        unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// ffmpeg from `explicit`, `AAD_FFMPEG` or PATH. `Ok(None)` when none was
/// asked for and none is on PATH; an error when the one asked for does not run.
pub fn locate(explicit: Option<&Path>) -> Result<Option<Ffmpeg>> {
    let Some((path, required)) = resolve(explicit) else {
        return Ok(None);
    };
    let output = command(&path)
        .args(["-hide_banner", "-version"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            let version = text
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("ffmpeg version "))
                .and_then(|rest| rest.split_whitespace().next())
                .unwrap_or("unknown")
                .to_string();
            // However it was spelled, the file that runs is named by its
            // canonical path, so the cache and every later start agree.
            let path = std::fs::canonicalize(&path).unwrap_or(path);
            Ok(Some(Ffmpeg { path, version }))
        }
        Ok(_) | Err(_) if !required => Ok(None),
        Ok(output) => Err(format!(
            "ffmpeg at {} exited with {}",
            path.display(),
            output.status
        )),
        Err(e) => Err(format!("cannot run ffmpeg at {}: {e}", path.display())),
    }
}

#[cfg(windows)]
fn command(path: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    // No console window flashing up when aad itself runs without one.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(path);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

#[cfg(not(windows))]
fn command(path: &Path) -> Command {
    Command::new(path)
}

/// What this project knows about one ffmpeg encoder.
struct Known {
    name: &'static str,
    codec: Codec,
    hardware: bool,
    /// Pixel format for 4:2:0, and for 4:4:4 when the encoder takes it.
    yuv420: &'static str,
    yuv444: Option<&'static str>,
    args: fn(&Settings) -> Vec<String>,
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|w| (*w).to_string()).collect()
}

/// `quality` 1..100 onto a quantizer from `best` to `worst`.
fn quantizer(quality: u8, best: u32, worst: u32) -> u32 {
    let quality = u32::from(quality.clamp(1, 100));
    worst - (worst - best) * (quality - 1) / 99
}

fn preset<'a>(settings: &'a Settings, fastest: &'a str) -> &'a str {
    settings.preset.as_deref().unwrap_or(fastest)
}

fn bitrate(kbps: u32) -> Vec<String> {
    vec![
        "-b:v".into(),
        format!("{kbps}k"),
        "-maxrate".into(),
        format!("{kbps}k"),
        "-bufsize".into(),
        format!("{}k", kbps.max(2) / 2),
    ]
}

fn x264(s: &Settings) -> Vec<String> {
    let mut args = words(&["-preset", preset(s, "ultrafast"), "-tune", "zerolatency"]);
    args.extend(words(&["-bf", "0"]));
    match s.bitrate {
        Some(kbps) => args.extend(bitrate(kbps)),
        None => args.extend(["-crf".into(), quantizer(s.quality, 12, 51).to_string()]),
    }
    if s.chroma444 {
        args.extend(words(&["-profile:v", "high444"]));
    }
    args
}

fn nvenc(s: &Settings) -> Vec<String> {
    let mut args = words(&["-preset", preset(s, "p1"), "-tune", "ull"]);
    args.extend(words(&["-zerolatency", "1", "-delay", "0", "-bf", "0"]));
    match s.bitrate {
        Some(kbps) => {
            args.extend(words(&["-rc", "cbr"]));
            args.extend(bitrate(kbps));
        }
        None => {
            args.extend(words(&["-rc", "constqp", "-qp"]));
            args.push(quantizer(s.quality, 12, 51).to_string());
        }
    }
    args
}

fn h264_nvenc(s: &Settings) -> Vec<String> {
    let mut args = nvenc(s);
    if s.chroma444 {
        args.extend(words(&["-profile:v", "high444p"]));
    }
    args
}

fn qsv(s: &Settings) -> Vec<String> {
    let mut args = words(&["-preset", preset(s, "veryfast"), "-async_depth", "1"]);
    args.extend(words(&["-look_ahead", "0", "-bf", "0"]));
    match s.bitrate {
        Some(kbps) => args.extend(bitrate(kbps)),
        // -q:v asks for constant QP.
        None => args.extend(["-q:v".into(), quantizer(s.quality, 12, 51).to_string()]),
    }
    args
}

fn amf(s: &Settings) -> Vec<String> {
    let mut args = words(&["-usage", "ultralowlatency", "-quality"]);
    args.push(preset(s, "speed").to_string());
    args.extend(words(&["-bf", "0"]));
    match s.bitrate {
        Some(kbps) => {
            args.extend(words(&["-rc", "cbr"]));
            args.extend(bitrate(kbps));
        }
        None => {
            let qp = quantizer(s.quality, 12, 51).to_string();
            args.extend(words(&["-rc", "cqp", "-qp_i", &qp, "-qp_p", &qp]));
        }
    }
    args
}

fn videotoolbox(s: &Settings) -> Vec<String> {
    let mut args = words(&["-realtime", "1", "-prio_speed", "1", "-bf", "0"]);
    match s.bitrate {
        Some(kbps) => args.extend(bitrate(kbps)),
        None => args.extend(["-q:v".into(), s.quality.clamp(1, 100).to_string()]),
    }
    args
}

fn libvpx(s: &Settings) -> Vec<String> {
    let mut args = words(&["-deadline", "realtime", "-cpu-used", preset(s, "8")]);
    args.extend(words(&["-row-mt", "1", "-lag-in-frames", "0"]));
    match s.bitrate {
        Some(kbps) => args.extend(bitrate(kbps)),
        None => {
            args.extend(["-crf".into(), quantizer(s.quality, 10, 63).to_string()]);
            args.extend(words(&["-b:v", "0"]));
        }
    }
    args
}

fn svtav1(s: &Settings) -> Vec<String> {
    // Low-delay prediction: no frame waits for a later one.
    let mut args = words(&[
        "-preset",
        preset(s, "12"),
        "-svtav1-params",
        "pred-struct=1",
    ]);
    match s.bitrate {
        Some(kbps) => args.extend(["-b:v".into(), format!("{kbps}k")]),
        None => args.extend(["-crf".into(), quantizer(s.quality, 10, 63).to_string()]),
    }
    args
}

fn aom(s: &Settings) -> Vec<String> {
    let mut args = words(&["-usage", "realtime", "-cpu-used", preset(s, "8")]);
    args.extend(words(&["-row-mt", "1", "-lag-in-frames", "0"]));
    match s.bitrate {
        Some(kbps) => args.extend(bitrate(kbps)),
        None => {
            args.extend(["-crf".into(), quantizer(s.quality, 10, 63).to_string()]);
            args.extend(words(&["-b:v", "0"]));
        }
    }
    args
}

/// An encoder this table does not know: only the generic options, the rest
/// from --ffmpeg-arg.
fn generic(s: &Settings) -> Vec<String> {
    s.bitrate.map(bitrate).unwrap_or_default()
}

/// Every encoder tried when none is named, hardware first. Media Foundation's
/// H.264 is left out: it holds frames back until its input ends.
const KNOWN: &[Known] = &[
    Known {
        name: "h264_nvenc",
        codec: Codec::H264,
        hardware: true,
        yuv420: "yuv420p",
        yuv444: Some("yuv444p"),
        args: h264_nvenc,
    },
    Known {
        name: "h264_qsv",
        codec: Codec::H264,
        hardware: true,
        yuv420: "nv12",
        yuv444: None,
        args: qsv,
    },
    Known {
        name: "h264_amf",
        codec: Codec::H264,
        hardware: true,
        yuv420: "nv12",
        yuv444: None,
        args: amf,
    },
    Known {
        name: "h264_videotoolbox",
        codec: Codec::H264,
        hardware: true,
        yuv420: "nv12",
        yuv444: None,
        args: videotoolbox,
    },
    Known {
        name: "libx264",
        codec: Codec::H264,
        hardware: false,
        yuv420: "yuv420p",
        yuv444: Some("yuv444p"),
        args: x264,
    },
    Known {
        name: "vp9_qsv",
        codec: Codec::Vp9,
        hardware: true,
        yuv420: "nv12",
        yuv444: None,
        args: qsv,
    },
    Known {
        name: "libvpx-vp9",
        codec: Codec::Vp9,
        hardware: false,
        yuv420: "yuv420p",
        yuv444: Some("yuv444p"),
        args: libvpx,
    },
    Known {
        name: "av1_nvenc",
        codec: Codec::Av1,
        hardware: true,
        yuv420: "yuv420p",
        yuv444: None,
        args: nvenc,
    },
    Known {
        name: "av1_qsv",
        codec: Codec::Av1,
        hardware: true,
        yuv420: "nv12",
        yuv444: None,
        args: qsv,
    },
    Known {
        name: "av1_amf",
        codec: Codec::Av1,
        hardware: true,
        yuv420: "nv12",
        yuv444: None,
        args: amf,
    },
    Known {
        name: "libsvtav1",
        codec: Codec::Av1,
        hardware: false,
        yuv420: "yuv420p",
        yuv444: None,
        args: svtav1,
    },
    Known {
        name: "libaom-av1",
        codec: Codec::Av1,
        hardware: false,
        yuv420: "yuv420p",
        yuv444: Some("yuv444p"),
        args: aom,
    },
];

fn known(name: &str) -> Option<&'static Known> {
    KNOWN.iter().find(|k| k.name == name)
}

/// The codec an encoder named on the command line produces.
pub fn codec_of(encoder: &str) -> Result<Codec> {
    if let Some(known) = known(encoder) {
        return Ok(known.codec);
    }
    let lower = encoder.to_ascii_lowercase();
    if lower.contains("264") {
        Ok(Codec::H264)
    } else if lower.contains("vp9") {
        Ok(Codec::Vp9)
    } else if lower.contains("av1") {
        Ok(Codec::Av1)
    } else {
        Err(format!(
            "--encoder {encoder}: not an H.264, VP9 or AV1 encoder this server can stream"
        ))
    }
}

/// Encoders to try for `codec`: those named for it, else every known one.
fn candidates(codec: Codec, named: &[String]) -> Vec<String> {
    let mine: Vec<String> = named
        .iter()
        .filter(|name| codec_of(name).ok() == Some(codec))
        .cloned()
        .collect();
    if !mine.is_empty() {
        return mine;
    }
    KNOWN
        .iter()
        .filter(|k| k.codec == codec)
        .map(|k| k.name.to_string())
        .collect()
}

/// The encoders ffmpeg was built with.
fn listed(ffmpeg: &Ffmpeg) -> Vec<String> {
    let Ok(output) = command(&ffmpeg.path)
        .args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let flags = parts.next()?;
            let name = parts.next()?;
            (flags.len() == 6 && flags.starts_with('V')).then(|| name.to_string())
        })
        .collect()
}

/// Which encoder each video codec uses, and what was tried.
#[derive(Clone, Debug, Default)]
pub struct Probe {
    pub ffmpeg: Option<Ffmpeg>,
    pub chosen: Vec<(Codec, String)>,
    pub tried: Vec<Value>,
}

impl Probe {
    pub fn encoder(&self, codec: Codec) -> Option<&str> {
        self.chosen
            .iter()
            .find(|(c, _)| *c == codec)
            .map(|(_, name)| name.as_str())
    }

    /// Makes `encoder` the one chosen for `codec`.
    pub fn choose(&mut self, codec: Codec, encoder: &str) {
        match self.chosen.iter_mut().find(|(c, _)| *c == codec) {
            Some(entry) => entry.1 = encoder.to_string(),
            None => self.chosen.push((codec, encoder.to_string())),
        }
    }

    pub fn report(&self) -> Value {
        let chosen: serde_json::Map<String, Value> = self
            .chosen
            .iter()
            .map(|(codec, name)| (codec.name().to_string(), json!(name)))
            .collect();
        json!({
            "ffmpeg": self.ffmpeg.as_ref().map(|f| json!({"path": f.path, "version": f.version})),
            "encoders": chosen,
            "tried": self.tried,
        })
    }
}

/// Finds a working encoder for each of `codecs`, trying codecs in parallel and
/// each codec's candidates in order.
pub fn probe(
    ffmpeg: Option<Ffmpeg>,
    codecs: &[Codec],
    named: &[String],
    settings: &Settings,
) -> Probe {
    let Some(ffmpeg) = ffmpeg else {
        return Probe::default();
    };
    let listed = listed(&ffmpeg);
    let threads: Vec<_> = codecs
        .iter()
        .map(|&codec| {
            let names: Vec<String> = candidates(codec, named)
                .into_iter()
                .filter(|name| listed.contains(name))
                .collect();
            let (ffmpeg, settings) = (ffmpeg.clone(), settings.clone());
            std::thread::spawn(move || {
                let mut tried = Vec::new();
                for name in names {
                    let hardware = known(&name).map(|k| k.hardware);
                    let began = Instant::now();
                    let result = trial(&ffmpeg, &name, &settings);
                    let ms = began.elapsed().as_millis() as u64;
                    match result {
                        Ok(()) => {
                            tried.push(json!({"encoder": name, "hardware": hardware, "ok": true, "ms": ms}));
                            return (codec, Some(name), tried);
                        }
                        Err(error) => tried.push(
                            json!({"encoder": name, "hardware": hardware, "ok": false, "error": error, "ms": ms}),
                        ),
                    }
                }
                (codec, None, tried)
            })
        })
        .collect();
    let mut probe = Probe {
        ffmpeg: Some(ffmpeg),
        ..Probe::default()
    };
    for thread in threads {
        if let Ok((codec, chosen, tried)) = thread.join() {
            if let Some(name) = chosen {
                probe.chosen.push((codec, name));
            }
            probe.tried.extend(tried);
        }
    }
    probe
}

/// A probe and where it came from.
pub struct Probed {
    pub probe: Probe,
    /// The cache file read or written; `None` when there is no cache directory.
    pub cache: Option<PathBuf>,
    /// Whether `probe` came from the cache, so ffmpeg did not run at all.
    pub hit: bool,
}

/// The user's cache directory: XDG_CACHE_HOME (or ~/.cache) on Linux,
/// ~/Library/Caches on macOS and LOCALAPPDATA on Windows.
fn user_cache() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(|home| PathBuf::from(home).join("Library").join("Caches"))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        std::env::var_os("XDG_CACHE_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|value| !value.is_empty())
                    .map(|home| PathBuf::from(home).join(".cache"))
            })
    }
}

/// Where the probe cache lives: one file in the user's cache directory.
pub fn cache_path() -> Option<PathBuf> {
    Some(
        user_cache()?
            .join("ai-auto-desktop")
            .join("assist-video-probe.json"),
    )
}

/// What makes a cached probe valid: the ffmpeg binary and everything that
/// changes what the trial does.
fn cache_key(
    ffmpeg: &Path,
    codecs: &[Codec],
    named: &[String],
    settings: &Settings,
) -> Option<Value> {
    // A bare name that PATH did not have is left for the command to fail
    // with its own error; it does not name a cacheable file here.
    if ffmpeg.is_relative() && ffmpeg.components().count() == 1 {
        return None;
    }
    let path = std::fs::canonicalize(ffmpeg).ok()?;
    let meta = std::fs::metadata(&path).ok()?;
    // Without an mtime the key cannot tell two builds of the same size
    // apart, so there is no key and no cache.
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let mtime = u64::try_from(mtime.as_nanos()).ok()?;
    Some(json!({
        "format": 1,
        "aad": env!("CARGO_PKG_VERSION"),
        "ffmpeg": {
            "path": path.to_string_lossy(),
            "size": meta.len(),
            "mtime_ns": mtime,
        },
        "codecs": codecs
            .iter()
            .map(|codec| json!({
                "codec": codec.name(),
                "candidates": candidates(*codec, named),
            }))
            .collect::<Vec<_>>(),
        "settings": {
            "quality": settings.quality,
            "bitrate": settings.bitrate,
            "gop": settings.gop,
            "preset": settings.preset,
            "chroma444": settings.chroma444,
            "extra": settings.extra,
            "fps": settings.fps,
            "max_width": settings.max_width,
            "max_height": settings.max_height,
        },
    }))
}

/// The cache file as written: the key it was probed under and the report.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CachedDocument {
    key: Value,
    probe: CachedReport,
}

/// A probe report read back. Every field is typed, so a document that is
/// valid JSON but damaged inside is a miss, not a silently reduced probe.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CachedReport {
    ffmpeg: CachedFfmpeg,
    encoders: std::collections::BTreeMap<String, String>,
    tried: Vec<CachedTry>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CachedFfmpeg {
    path: String,
    version: String,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct CachedTry {
    encoder: String,
    hardware: Option<bool>,
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// The probe stored under `key`, if the cache names exactly this ffmpeg,
/// version, candidate order and settings and holds a well-formed report.
/// Anything unreadable or inconsistent is a miss.
fn read_cache(cache: &Path, key: &Value) -> Option<Probe> {
    let text = std::fs::read_to_string(cache).ok()?;
    let document: CachedDocument = serde_json::from_str(&text).ok()?;
    if document.key != *key {
        return None;
    }
    // The codecs and candidate order the key was probed for. Every encoder
    // in the report must belong to one of them.
    let mut allowed: Vec<(Codec, Vec<&str>)> = Vec::new();
    for entry in key.get("codecs")?.as_array()? {
        let codec = Codec::named(entry.get("codec")?.as_str()?)?;
        if !codec.is_video() {
            return None;
        }
        let candidates = entry
            .get("candidates")?
            .as_array()?
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()?;
        allowed.push((codec, candidates));
    }
    let report = document.probe;
    // The cached path is the canonical one; an older or moved entry that
    // cannot be resolved, or that names another file than the key, is a miss.
    let path = std::fs::canonicalize(&report.ffmpeg.path).ok()?;
    if path.to_string_lossy().as_ref() != key.get("ffmpeg")?.get("path")?.as_str()? {
        return None;
    }
    let mut chosen = Vec::new();
    let mut tried = Vec::new();
    for entry in &report.tried {
        let (codec, _) = allowed
            .iter()
            .find(|(_, candidates)| candidates.contains(&entry.encoder.as_str()))?;
        if entry.hardware != known(&entry.encoder).map(|k| k.hardware) {
            return None;
        }
        match (entry.ok, entry.error.as_deref()) {
            (false, Some(error)) if !error.is_empty() => {}
            (true, None) => {
                // The trial stops at the first encoder that works, so a
                // codec has at most one successful entry.
                if chosen.iter().any(|(c, _)| c == codec) {
                    return None;
                }
                chosen.push((*codec, entry.encoder.clone()));
            }
            _ => return None,
        }
        tried.push(serde_json::to_value(entry).ok()?);
    }
    // The stored mapping is exactly the index of successful trials; a
    // cleared or short mapping would hide a working encoder.
    let expected: std::collections::BTreeMap<String, String> = chosen
        .iter()
        .map(|(codec, encoder)| (codec.name().to_string(), encoder.clone()))
        .collect();
    if expected != report.encoders {
        return None;
    }
    Some(Probe {
        ffmpeg: Some(Ffmpeg {
            path,
            version: report.ffmpeg.version,
        }),
        chosen,
        tried,
    })
}

/// Writes a probe for `key`; a cache that cannot be written only means the
/// next run probes again.
fn write_cache(cache: &Path, key: &Value, probe: &Probe) {
    if probe.ffmpeg.is_none() {
        return;
    }
    let Some(dir) = cache.parent() else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let document = json!({"key": key, "probe": probe.report()});
    let _ = std::fs::write(cache, document.to_string());
}

/// Forgets the cached probe: the encoder it chose did not open now.
pub fn invalidate(cache: Option<&Path>) {
    if let Some(cache) = cache {
        let _ = std::fs::remove_file(cache);
    }
}

/// Finds a working encoder for each of `codecs`, from the cache when it still
/// matches so that ffmpeg does not run at all. `refresh` probes again and
/// rewrites the cache, as `--probe-video` does.
pub fn probe_cached(
    explicit: Option<&Path>,
    codecs: &[Codec],
    named: &[String],
    settings: &Settings,
    refresh: bool,
    cache: Option<&Path>,
) -> Result<Probed> {
    let Some((ffmpeg, _)) = resolve(explicit) else {
        return Ok(Probed {
            probe: Probe::default(),
            cache: None,
            hit: false,
        });
    };
    let key = cache_key(&ffmpeg, codecs, named, settings);
    if !refresh {
        if let (Some(key), Some(cache)) = (&key, cache) {
            if let Some(probe) = read_cache(cache, key) {
                return Ok(Probed {
                    probe,
                    cache: Some(cache.to_path_buf()),
                    hit: true,
                });
            }
        }
    }
    let probe = probe(locate(explicit)?, codecs, named, settings);
    if let (Some(key), Some(cache)) = (&key, cache) {
        write_cache(cache, key, &probe);
    }
    Ok(Probed {
        probe,
        cache: cache.map(Path::to_path_buf),
        hit: false,
    })
}

/// Records `failed` as a failure and returns the next candidate for `codec`
/// that has not failed yet, in the order the probe tries them.
pub fn next_candidate(
    probe: &mut Probe,
    codec: Codec,
    named: &[String],
    failed: &str,
    error: &str,
) -> Option<String> {
    probe.tried.push(json!({
        "encoder": failed,
        "hardware": known(failed).map(|k| k.hardware),
        "ok": false,
        "error": error,
    }));
    candidates(codec, named).into_iter().find(|name| {
        !probe.tried.iter().any(|entry| {
            entry.get("encoder").and_then(Value::as_str) == Some(name.as_str())
                && entry.get("ok").and_then(Value::as_bool) == Some(false)
        })
    })
}

/// How long the trial waits for one of its two frames. Hardware encoders can
/// take a second or two to open. Software encoders must keep up with a live
/// screen: SVT-AV1 1.4.1's low-delay mode still holds a mini-GOP of eight
/// frames (low-delay prediction, `lookahead=0` and `hierarchical-levels`
/// made no difference), so it is not waited on for long; libaom-av1 is the
/// AV1 encoder that does emit frame by frame.
fn trial_wait(encoder: &str, frame: usize) -> Duration {
    let hardware = known(encoder).is_some_and(|k| k.hardware);
    let ms = match (hardware, frame) {
        (true, 0) => 15_000,
        (true, _) => 5_000,
        (false, _) => 1_000,
    };
    Duration::from_millis(ms)
}

/// Encodes two small pictures one at a time; each must come out before the
/// next goes in, the first as a keyframe.
pub(super) fn trial(ffmpeg: &Ffmpeg, encoder: &str, settings: &Settings) -> Result<()> {
    let (width, height) = (256, 256);
    let mut video = Encoder::start(ffmpeg, encoder, settings, width, height, PixelFormat::Bgra)?;
    for (index, shade) in [0x40u8, 0xc0].into_iter().enumerate() {
        let mut pixels = vec![0x20u8; (width * height * 4) as usize];
        pixels[..(width * 16 * 4) as usize].fill(shade);
        video.push(Arc::new(pixels));
        let wait = trial_wait(encoder, index);
        let packet = video.next(wait)?.ok_or_else(|| {
            format!(
                "frame {} did not come out within {} ms; this server needs each frame encoded \
                 before the next picture goes in, with no frame held back for a later one",
                index + 1,
                wait.as_millis()
            )
        })?;
        if index == 0 && !packet.key {
            return Err("the first frame was not a keyframe".into());
        }
    }
    Ok(())
}

/// The output size for an input: scaled down to fit, and even, which 4:2:0
/// needs.
pub fn output_size(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let mut scale: f64 = 1.0;
    if max_width > 0 && width > max_width {
        scale = scale.min(f64::from(max_width) / f64::from(width));
    }
    if max_height > 0 && height > max_height {
        scale = scale.min(f64::from(max_height) / f64::from(height));
    }
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (
        even(f64::from(width) * scale),
        even(f64::from(height) * scale),
    )
}

/// One encoded frame.
pub struct Packet {
    pub data: Vec<u8>,
    pub key: bool,
    /// The WebCodecs codec string, known from the stream's first keyframe.
    pub webcodecs: Option<String>,
}

#[derive(Default)]
struct Slot {
    next: Option<Arc<Vec<u8>>>,
    writing: bool,
    closed: bool,
}

/// One ffmpeg encoding pictures of one size and pixel format.
pub struct Encoder {
    child: Child,
    slot: Arc<(Mutex<Slot>, Condvar)>,
    packets: Receiver<Result<Packet>>,
    errors: Arc<Mutex<VecDeque<String>>>,
    pub name: String,
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub input: (u32, u32, PixelFormat),
    /// Pictures written or waiting whose frames have not come out yet, and
    /// since when the oldest has been waiting.
    pending: usize,
    since: Option<Instant>,
}

impl Encoder {
    pub fn start(
        ffmpeg: &Ffmpeg,
        encoder: &str,
        settings: &Settings,
        width: u32,
        height: u32,
        format: PixelFormat,
    ) -> Result<Self> {
        let codec = codec_of(encoder)?;
        let entry = known(encoder);
        let pixel_format = match (entry, settings.chroma444) {
            (Some(k), false) => k.yuv420,
            (Some(k), true) => k
                .yuv444
                .ok_or_else(|| format!("{encoder} cannot encode 4:4:4; use --chroma 420"))?,
            (None, false) => "yuv420p",
            (None, true) => "yuv444p",
        };
        let (out_width, out_height) =
            output_size(width, height, settings.max_width, settings.max_height);
        let filter = if (out_width, out_height) == (width, height) {
            None
        } else if width - out_width <= 1 && height - out_height <= 1 {
            // Only odd: drop the last column or row rather than resample.
            Some(format!("crop={out_width}:{out_height}:0:0"))
        } else {
            Some(format!("scale={out_width}:{out_height}:flags=bicubic"))
        };
        let gop = if settings.gop == 0 {
            1_000_000
        } else {
            settings.gop
        };
        let mut args = words(&["-hide_banner", "-loglevel", "error"]);
        // Without these ffmpeg reads ahead to measure its input before it
        // encodes anything: below 5 fps nothing comes out for 20 frames.
        args.extend(words(&["-probesize", "32", "-fpsprobesize", "0"]));
        args.extend(words(&["-f", "rawvideo", "-pix_fmt", format.name()]));
        args.extend(["-s".into(), format!("{width}x{height}")]);
        args.extend(["-framerate".into(), settings.fps.clamp(1, 60).to_string()]);
        args.extend(words(&["-i", "-", "-an"]));
        if let Some(filter) = filter {
            args.extend(["-vf".into(), filter]);
        }
        args.extend(["-c:v".into(), encoder.to_string()]);
        args.extend(["-pix_fmt".into(), pixel_format.to_string()]);
        args.extend(["-g".into(), gop.to_string()]);
        args.extend((entry
            .map_or(generic as fn(&Settings) -> Vec<String>, |k| k.args))(
            settings,
        ));
        args.extend(settings.extra.iter().cloned());
        args.extend(words(&["-flush_packets", "1"]));
        match codec {
            Codec::H264 => args.extend(words(&["-f", "flv", "-flvflags", "no_duration_filesize"])),
            _ => args.extend(words(&["-f", "ivf"])),
        }
        args.push("-".into());

        let mut child = command(&ffmpeg.path)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start ffmpeg: {e}"))?;
        let stdin = child.stdin.take().ok_or("ffmpeg has no input")?;
        let stdout = child.stdout.take().ok_or("ffmpeg has no output")?;
        let stderr = child.stderr.take().ok_or("ffmpeg has no error output")?;

        let errors = Arc::new(Mutex::new(VecDeque::new()));
        {
            let errors = errors.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr)
                    .lines()
                    .map_while(std::io::Result::ok)
                {
                    let mut errors = errors.lock().unwrap();
                    if errors.len() == 8 {
                        errors.pop_front();
                    }
                    errors.push_back(line);
                }
            });
        }
        let slot = Arc::new((Mutex::new(Slot::default()), Condvar::new()));
        {
            let slot = slot.clone();
            std::thread::spawn(move || feed(stdin, &slot));
        }
        let (sender, packets) = mpsc::channel();
        std::thread::spawn(move || {
            let result = match codec {
                Codec::H264 => read_flv(stdout, &sender),
                _ => read_ivf(stdout, codec, &sender),
            };
            if let Err(error) = result {
                let _ = sender.send(Err(error));
            }
        });
        Ok(Self {
            child,
            slot,
            packets,
            errors,
            name: encoder.to_string(),
            codec,
            width: out_width,
            height: out_height,
            input: (width, height, format),
            pending: 0,
            since: None,
        })
    }

    /// Queues a picture, replacing one not yet taken: a slow encoder gets the
    /// newest screen rather than a backlog.
    pub fn push(&mut self, pixels: Arc<Vec<u8>>) {
        let (lock, wake) = &*self.slot;
        let replaced = lock.lock().unwrap().next.replace(pixels).is_some();
        wake.notify_one();
        if !replaced {
            self.pending += 1;
            self.since.get_or_insert_with(Instant::now);
        }
    }

    /// Whether a picture went in whose frame has not come out. An encoder
    /// that dropped one is not waited for longer than two seconds.
    pub fn in_flight(&self) -> bool {
        self.pending > 0
            && self
                .since
                .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
    }

    /// Whether a picture is still waiting or being written.
    pub fn busy(&self) -> bool {
        let slot = self.slot.0.lock().unwrap();
        slot.next.is_some() || slot.writing
    }

    /// The next frame, if one is ready.
    pub fn poll(&mut self) -> Result<Option<Packet>> {
        self.next(Duration::ZERO)
    }

    fn next(&mut self, wait: Duration) -> Result<Option<Packet>> {
        let received = if wait.is_zero() {
            self.packets.try_recv().map_err(|e| match e {
                mpsc::TryRecvError::Empty => RecvTimeoutError::Timeout,
                mpsc::TryRecvError::Disconnected => RecvTimeoutError::Disconnected,
            })
        } else {
            self.packets.recv_timeout(wait)
        };
        match received {
            Ok(Ok(packet)) => {
                self.pending = self.pending.saturating_sub(1);
                self.since = (self.pending > 0).then(Instant::now);
                Ok(Some(packet))
            }
            Ok(Err(error)) => Err(self.failure(&error)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(self.failure("ffmpeg stopped")),
        }
    }

    fn failure(&mut self, what: &str) -> String {
        // Give the error output a moment to arrive.
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(30));
        let errors: Vec<String> = self.errors.lock().unwrap().iter().cloned().collect();
        if errors.is_empty() {
            format!("{}: {what}", self.name)
        } else {
            format!("{}: {what}: {}", self.name, errors.join(" | "))
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let (lock, wake) = &*self.slot;
        lock.lock().unwrap().closed = true;
        wake.notify_one();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Writes queued pictures to ffmpeg until the encoder is dropped.
fn feed(mut stdin: ChildStdin, slot: &(Mutex<Slot>, Condvar)) {
    let (lock, wake) = slot;
    loop {
        let pixels = {
            let mut state = lock.lock().unwrap();
            loop {
                if state.closed {
                    return;
                }
                if let Some(pixels) = state.next.take() {
                    state.writing = true;
                    break pixels;
                }
                state = wake.wait(state).unwrap();
            }
        };
        let written = stdin.write_all(&pixels).and_then(|()| stdin.flush());
        lock.lock().unwrap().writing = false;
        if written.is_err() {
            return;
        }
    }
}

fn exact(reader: &mut impl Read, n: usize) -> Result<Option<Vec<u8>>> {
    let mut buffer = vec![0u8; n];
    let mut filled = 0;
    while filled < n {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err("ffmpeg's output ended inside a frame".into()),
            Ok(read) => filled += read,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(Some(buffer))
}

/// The SPS and PPS from an AVCDecoderConfigurationRecord, and the NAL length size.
pub(crate) fn parse_avcc(record: &[u8]) -> Result<(usize, Vec<Vec<u8>>)> {
    let bad = || "bad H.264 configuration from ffmpeg".to_string();
    if record.len() < 7 || record[0] != 1 {
        return Err(bad());
    }
    let length_size = usize::from(record[4] & 3) + 1;
    let mut sets = Vec::new();
    let mut at = 5;
    for mask in [0x1f, 0xff] {
        let count = usize::from(*record.get(at).ok_or_else(bad)? & mask);
        at += 1;
        for _ in 0..count {
            let len = usize::from(u16::from_be_bytes(
                record.get(at..at + 2).ok_or_else(bad)?.try_into().unwrap(),
            ));
            sets.push(record.get(at + 2..at + 2 + len).ok_or_else(bad)?.to_vec());
            at += 2 + len;
        }
    }
    Ok((length_size, sets))
}

/// Length-prefixed NAL units as Annex B.
pub(crate) fn annex_b(data: &[u8], length_size: usize, out: &mut Vec<u8>) -> Result<()> {
    let mut at = 0;
    while at < data.len() {
        let head = data
            .get(at..at + length_size)
            .ok_or("bad H.264 frame from ffmpeg")?;
        let len = head
            .iter()
            .fold(0usize, |acc, b| acc << 8 | usize::from(*b));
        let unit = data
            .get(at + length_size..at + length_size + len)
            .ok_or("bad H.264 frame from ffmpeg")?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
        at += length_size + len;
    }
    Ok(())
}

fn read_flv(mut stdout: impl Read, sender: &mpsc::Sender<Result<Packet>>) -> Result<()> {
    let header = exact(&mut stdout, 9)?.ok_or("ffmpeg wrote nothing")?;
    if &header[..3] != b"FLV" {
        return Err("ffmpeg did not write FLV".into());
    }
    let offset = u32::from_be_bytes(header[5..9].try_into().unwrap()) as usize;
    exact(&mut stdout, offset.saturating_sub(9) + 4)?;
    let mut config: Option<(usize, Vec<Vec<u8>>)> = None;
    let mut codec_string = None;
    while let Some(tag) = exact(&mut stdout, 11)? {
        let size = usize::from(tag[1]) << 16 | usize::from(tag[2]) << 8 | usize::from(tag[3]);
        let data = exact(&mut stdout, size + 4)?.ok_or("ffmpeg's output ended inside a frame")?;
        let data = &data[..size];
        if tag[0] != 9 || data.len() < 5 || data[0] & 0x0f != 7 {
            continue;
        }
        match data[1] {
            0 => {
                let (length_size, sets) = parse_avcc(&data[5..])?;
                if let Some(sps) = sets.iter().find(|s| s.first().map(|b| b & 0x1f) == Some(7)) {
                    if sps.len() >= 4 {
                        codec_string =
                            Some(format!("avc1.{:02x}{:02x}{:02x}", sps[1], sps[2], sps[3]));
                    }
                }
                config = Some((length_size, sets));
            }
            1 => {
                let (length_size, sets) = config
                    .as_ref()
                    .ok_or("H.264 frame before its configuration")?;
                let key = data[0] >> 4 == 1;
                let mut out = Vec::with_capacity(data.len() + 64);
                if key {
                    for set in sets {
                        out.extend_from_slice(&[0, 0, 0, 1]);
                        out.extend_from_slice(set);
                    }
                }
                annex_b(&data[5..], *length_size, &mut out)?;
                let packet = Packet {
                    data: out,
                    key,
                    webcodecs: codec_string.clone(),
                };
                if sender.send(Ok(packet)).is_err() {
                    return Ok(());
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Whether a VP9 frame is a keyframe, and its profile.
pub(crate) fn vp9_key(frame: &[u8]) -> (bool, u8) {
    let Some(&b) = frame.first() else {
        return (false, 0);
    };
    let profile = (b >> 5 & 1) | (b >> 4 & 1) << 1;
    let (show_existing, frame_type) = if profile == 3 {
        (b >> 2 & 1, b >> 1 & 1)
    } else {
        (b >> 3 & 1, b >> 2 & 1)
    };
    (show_existing == 0 && frame_type == 0, profile)
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn take(&mut self, n: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..n {
            let byte = *self.data.get(self.at / 8)?;
            value = value << 1 | u32::from(byte >> (7 - self.at % 8) & 1);
            self.at += 1;
        }
        Some(value)
    }
}

/// The OBUs of an AV1 temporal unit: (type, payload).
fn obus(unit: &[u8]) -> Vec<(u8, &[u8])> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < unit.len() {
        let header = unit[at];
        let kind = header >> 3 & 0x0f;
        let extension = header & 0x04 != 0;
        let has_size = header & 0x02 != 0;
        at += 1 + usize::from(extension);
        let size = if has_size {
            let mut size = 0usize;
            let mut shift = 0;
            loop {
                let Some(&byte) = unit.get(at) else {
                    return found;
                };
                at += 1;
                size |= usize::from(byte & 0x7f) << shift;
                shift += 7;
                if byte & 0x80 == 0 || shift > 56 {
                    break;
                }
            }
            size
        } else {
            unit.len().saturating_sub(at)
        };
        let Some(payload) = unit.get(at..at + size) else {
            return found;
        };
        found.push((kind, payload));
        at += size;
    }
    found
}

/// Whether an AV1 temporal unit starts with a keyframe, and the codec string
/// its sequence header gives.
pub(crate) fn av1_key(unit: &[u8]) -> (bool, Option<String>) {
    let units = obus(unit);
    let codec = units
        .iter()
        .find(|(kind, _)| *kind == 1)
        .map(|(_, header)| {
            let mut bits = Bits {
                data: header,
                at: 0,
            };
            let profile = bits.take(3).unwrap_or(0);
            let _still = bits.take(1);
            let reduced = bits.take(1).unwrap_or(0);
            let (level, tier) = if reduced == 1 {
                (bits.take(5), 0)
            } else if bits.take(1) == Some(0) {
                // No timing info: initial_display_delay_present, the operating
                // point count, the first point's idc, then its level and tier.
                let _delay = bits.take(1);
                let _points = bits.take(5);
                let _idc = bits.take(12);
                let level = bits.take(5);
                let tier = match level {
                    Some(level) if level > 7 => bits.take(1).unwrap_or(0),
                    _ => 0,
                };
                (level, tier)
            } else {
                (None, 0)
            };
            let tier = if tier == 1 { "H" } else { "M" };
            format!("av01.{profile}.{:02}{tier}.08", level.unwrap_or(8))
        });
    let key = units
        .iter()
        .find(|(kind, _)| *kind == 3 || *kind == 6)
        .and_then(|(_, header)| header.first())
        .is_some_and(|b| b >> 7 == 0 && b >> 5 & 3 == 0);
    (key, codec)
}

fn read_ivf(
    mut stdout: impl Read,
    codec: Codec,
    sender: &mpsc::Sender<Result<Packet>>,
) -> Result<()> {
    let header = exact(&mut stdout, 32)?.ok_or("ffmpeg wrote nothing")?;
    if &header[..4] != b"DKIF" {
        return Err("ffmpeg did not write IVF".into());
    }
    let length = usize::from(u16::from_le_bytes(header[6..8].try_into().unwrap()));
    exact(&mut stdout, length.saturating_sub(32))?;
    let mut codec_string = None;
    while let Some(head) = exact(&mut stdout, 12)? {
        let size = u32::from_le_bytes(head[..4].try_into().unwrap()) as usize;
        let data = exact(&mut stdout, size)?.ok_or("ffmpeg's output ended inside a frame")?;
        let key = match codec {
            Codec::Vp9 => {
                let (key, profile) = vp9_key(&data);
                if key {
                    codec_string = Some(if profile == 1 {
                        "vp09.01.41.08.03.01.01.01.00".to_string()
                    } else {
                        format!("vp09.0{profile}.41.08")
                    });
                }
                key
            }
            _ => {
                let (key, string) = av1_key(&data);
                if string.is_some() {
                    codec_string = string;
                }
                key
            }
        };
        let packet = Packet {
            data,
            key,
            webcodecs: codec_string.clone(),
        };
        if sender.send(Ok(packet)).is_err() {
            return Ok(());
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
pub(crate) mod fake {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    pub const VERSION: &str = "fake-1.0";

    /// Writes a fake ffmpeg into `dir`: it logs every run to `log`, answers
    /// `-version` and `-encoders`, writes two VP9 IVF frames for the 256×256
    /// trial and one for a stream, and fails a stream for the encoders named
    /// in `broken`.
    pub fn ffmpeg(dir: &Path, log: &Path, broken: &[&str]) -> PathBuf {
        let path = dir.join("ffmpeg");
        let fail = if broken.is_empty() {
            String::new()
        } else {
            format!(
                "case \"$enc\" in {}) echo \"fake: $enc cannot open\" >&2; exit 1;; esac\n",
                broken.join("|")
            )
        };
        // IVF header up to the frame count, then the frames the reader takes.
        let header = r"DKIF\000\000\040\000VP90\000\001\000\001\350\003\000\000\001\000\000\000";
        let frame = r"\002\000\000\000\000\000\000\000\000\000\000\000\200\000";
        let script = format!(
            r#"#!/bin/sh
echo "$@" >> "{log}"
for a in "$@"; do
  case "$a" in
    -version) echo "ffmpeg version {version}"; exit 0;;
    -encoders) printf ' V....D vp9_qsv\n V....D libvpx-vp9\n'; exit 0;;
  esac
done
size=""; enc=""; prev=""
for a in "$@"; do
  case "$prev" in
    -s) size="$a";;
    -c:v) enc="$a";;
  esac
  prev="$a"
done
if [ "$size" = "256x256" ]; then
  printf '{header}\002\000\000\000\000\000\000\000{frame}\002\000\000\000\001\000\000\000\000\000\000\000\200\000'
  exit 0
fi
{fail}printf '{header}\001\000\000\000\000\000\000\000{frame}'
"#,
            log = log.display(),
            version = VERSION,
            header = header,
            frame = frame,
            fail = fail,
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Serializes fake script creation and execution: Linux vfork can return
    /// ETXTBSY when parallel tests write and immediately execute their own
    /// scripts.
    #[cfg(unix)]
    static FAKE_FFMPEG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Holds [`FAKE_FFMPEG_LOCK`] until the returned guard is dropped.
    #[cfg(unix)]
    pub(crate) fn fake_ffmpeg_lock() -> std::sync::MutexGuard<'static, ()> {
        FAKE_FFMPEG_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn quality_maps_onto_each_quantizer_scale() {
        assert_eq!(quantizer(100, 12, 51), 12);
        assert_eq!(quantizer(1, 12, 51), 51);
        assert_eq!(quantizer(70, 10, 63), 27);
        assert_eq!(quantizer(0, 12, 51), 51);
    }

    #[test]
    fn outputs_fit_the_limits_and_stay_even() {
        assert_eq!(output_size(3840, 2160, 1600, 0), (1600, 900));
        assert_eq!(output_size(1365, 767, 0, 0), (1364, 766));
        assert_eq!(output_size(1000, 3000, 1600, 1000), (332, 1000));
        assert_eq!(output_size(1, 1, 0, 0), (2, 2));
    }

    #[test]
    fn encoders_are_matched_to_their_codec() {
        assert_eq!(codec_of("h264_nvenc"), Ok(Codec::H264));
        assert_eq!(codec_of("libopenh264"), Ok(Codec::H264));
        assert_eq!(codec_of("libvpx-vp9"), Ok(Codec::Vp9));
        assert_eq!(codec_of("librav1e"), Ok(Codec::Av1));
        assert!(codec_of("mjpeg").is_err());
        let named = vec!["libx264".to_string()];
        assert_eq!(candidates(Codec::H264, &named), vec!["libx264"]);
        // Naming an H.264 encoder leaves the other codecs on their defaults.
        assert!(candidates(Codec::Vp9, &named).contains(&"libvpx-vp9".to_string()));
        assert!(!candidates(Codec::H264, &[]).contains(&"h264_mf".to_string()));
    }

    #[test]
    fn h264_leaves_as_annex_b_with_parameter_sets() {
        let record = [
            1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 4, 0x67, 0x64, 0, 0x1f, 1, 0, 2, 0x68, 0xee,
        ];
        let (length_size, sets) = parse_avcc(&record).unwrap();
        assert_eq!(length_size, 4);
        assert_eq!(sets, vec![vec![0x67, 0x64, 0, 0x1f], vec![0x68, 0xee]]);
        let mut out = Vec::new();
        annex_b(&[0, 0, 0, 2, 0x65, 0x88, 0, 0, 0, 1, 0x06], 4, &mut out).unwrap();
        assert_eq!(out, vec![0, 0, 0, 1, 0x65, 0x88, 0, 0, 0, 1, 0x06]);
        assert!(annex_b(&[0, 0, 0, 9, 0x65], 4, &mut out).is_err());
    }

    #[test]
    fn keyframes_are_recognised_in_vp9_and_av1() {
        // VP9 profile 0: frame marker 10, profile 00, show_existing 0, frame_type 0.
        assert_eq!(vp9_key(&[0b1000_0000]), (true, 0));
        assert_eq!(vp9_key(&[0b1000_0100]), (false, 0));
        assert_eq!(vp9_key(&[0b1010_0000]), (true, 1));
        // AV1: temporal delimiter, sequence header (profile 0, level 8), frame (key).
        let unit = [
            0x12,
            0x00,
            0x0a,
            0x04,
            0x00,
            0x00,
            0x00,
            0x40,
            0x32,
            0x01,
            0b0001_0000,
        ];
        let (key, codec) = av1_key(&unit);
        assert!(key);
        assert_eq!(codec.as_deref(), Some("av01.0.08M.08"));
        let inter = [0x12, 0x00, 0x32, 0x01, 0b0010_0000];
        assert!(!av1_key(&inter).0);
    }

    #[cfg(unix)]
    fn settings() -> Settings {
        Settings {
            quality: 70,
            bitrate: None,
            gop: 0,
            preset: None,
            chroma444: false,
            extra: Vec::new(),
            fps: 30,
            max_width: 0,
            max_height: 0,
        }
    }

    #[cfg(unix)]
    fn runs(log: &Path) -> String {
        std::fs::read_to_string(log).unwrap_or_default()
    }

    #[test]
    #[cfg(unix)]
    fn a_matching_cache_spares_running_ffmpeg() {
        let _lock = fake_ffmpeg_lock();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runs.log");
        let ffmpeg = fake::ffmpeg(dir.path(), &log, &[]);
        let cache = dir.path().join("cache").join("probe.json");
        let settings = settings();
        let first = probe_cached(
            Some(&ffmpeg),
            &[Codec::Vp9],
            &[],
            &settings,
            false,
            Some(&cache),
        )
        .unwrap();
        assert!(!first.hit);
        assert_eq!(first.probe.encoder(Codec::Vp9), Some("vp9_qsv"));
        assert!(!runs(&log).is_empty());
        std::fs::write(&log, "").unwrap();
        let second = probe_cached(
            Some(&ffmpeg),
            &[Codec::Vp9],
            &[],
            &settings,
            false,
            Some(&cache),
        )
        .unwrap();
        assert!(second.hit);
        assert_eq!(second.probe.encoder(Codec::Vp9), Some("vp9_qsv"));
        // A hit runs no ffmpeg at all: not -version, not -encoders, no trial.
        assert_eq!(runs(&log), "");
    }

    #[test]
    #[cfg(unix)]
    fn a_relative_alias_is_cached_as_the_canonical_ffmpeg() {
        let _lock = fake_ffmpeg_lock();
        let cwd = std::env::current_dir().unwrap();
        let dir = tempfile::Builder::new()
            .prefix("aad-ffmpeg-alias-")
            .tempdir_in(&cwd)
            .unwrap();
        let log = dir.path().join("runs.log");
        let ffmpeg = fake::ffmpeg(dir.path(), &log, &[]);
        let canonical = std::fs::canonicalize(&ffmpeg).unwrap();
        let alias = dir.path().join("ffmpeg-alias");
        std::os::unix::fs::symlink(&ffmpeg, &alias).unwrap();
        let relative = alias.strip_prefix(&cwd).unwrap().to_path_buf();
        assert!(relative.is_relative());
        let cache = dir.path().join("probe.json");
        let settings = settings();
        let first = probe_cached(
            Some(&relative),
            &[Codec::Vp9],
            &[],
            &settings,
            false,
            Some(&cache),
        )
        .unwrap();
        assert!(!first.hit);
        assert_eq!(first.probe.ffmpeg.as_ref().unwrap().path, canonical);
        // The cache names the file that runs, not the alias it was given.
        let document: Value =
            serde_json::from_str(&std::fs::read_to_string(&cache).unwrap()).unwrap();
        assert_eq!(
            document["probe"]["ffmpeg"]["path"].as_str(),
            Some(canonical.to_string_lossy().as_ref())
        );
        assert_eq!(
            document["key"]["ffmpeg"]["path"].as_str(),
            Some(canonical.to_string_lossy().as_ref())
        );
        // Another spelling of the same file hits without running ffmpeg.
        std::fs::write(&log, "").unwrap();
        let second = probe_cached(
            Some(&canonical),
            &[Codec::Vp9],
            &[],
            &settings,
            false,
            Some(&cache),
        )
        .unwrap();
        assert!(second.hit);
        assert_eq!(second.probe.ffmpeg.as_ref().unwrap().path, canonical);
        assert_eq!(runs(&log), "");
    }

    #[test]
    #[cfg(unix)]
    fn a_bare_ffmpeg_name_is_looked_up_on_path() {
        let _lock = fake_ffmpeg_lock();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runs.log");
        let ffmpeg = fake::ffmpeg(dir.path(), &log, &[]);
        let dirs = vec![dir.path().to_path_buf()];
        // `--ffmpeg ffmpeg` and AAD_FFMPEG=ffmpeg name a PATH entry, not a
        // file beside the current directory.
        assert_eq!(
            resolve_in(Some(Path::new("ffmpeg")), None, &dirs),
            Some((ffmpeg.clone(), true))
        );
        assert_eq!(
            resolve_in(None, Some(PathBuf::from("ffmpeg")), &dirs),
            Some((ffmpeg.clone(), true))
        );
        assert_eq!(resolve_in(None, None, &dirs), Some((ffmpeg.clone(), false)));
        // A relative path is still resolved against the current directory.
        assert_eq!(
            resolve_in(Some(Path::new("./ffmpeg")), None, &dirs),
            Some((PathBuf::from("./ffmpeg"), true))
        );
        // The resolved path is what the cache round trip uses.
        let cache = dir.path().join("probe.json");
        let settings = settings();
        let first = probe_cached(
            Some(&ffmpeg),
            &[Codec::Vp9],
            &[],
            &settings,
            false,
            Some(&cache),
        )
        .unwrap();
        assert!(!first.hit);
        assert!(
            probe_cached(
                Some(&ffmpeg),
                &[Codec::Vp9],
                &[],
                &settings,
                false,
                Some(&cache)
            )
            .unwrap()
            .hit
        );
    }

    #[test]
    #[cfg(unix)]
    fn path_search_passes_over_what_the_command_cannot_execute() {
        let _lock = fake_ffmpeg_lock();
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let log = dir.path().join("runs.log");
        let ffmpeg = fake::ffmpeg(&second, &log, &[]);
        let dirs = vec![first.clone(), second.clone()];
        // A directory named like the executable is not one.
        std::fs::create_dir_all(first.join("ffmpeg")).unwrap();
        assert_eq!(resolve_in(None, None, &dirs), Some((ffmpeg.clone(), false)));
        // A plain file without execute permission is passed over, as execvp
        // would pass it over, and the executable further down PATH is used.
        std::fs::remove_dir(first.join("ffmpeg")).unwrap();
        std::fs::write(first.join("ffmpeg"), "not executable").unwrap();
        assert_eq!(
            resolve_in(Some(Path::new("ffmpeg")), None, &dirs),
            Some((ffmpeg.clone(), true))
        );
        assert_eq!(
            resolve_in(None, Some(PathBuf::from("ffmpeg")), &dirs),
            Some((ffmpeg.clone(), true))
        );
        assert_eq!(resolve_in(None, None, &dirs), Some((ffmpeg.clone(), false)));
    }

    #[test]
    #[cfg(unix)]
    fn changing_ffmpeg_size_or_mtime_misses() {
        let _lock = fake_ffmpeg_lock();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runs.log");
        let ffmpeg = fake::ffmpeg(dir.path(), &log, &[]);
        let cache = dir.path().join("probe.json");
        let settings = settings();
        assert!(
            !probe_cached(
                Some(&ffmpeg),
                &[Codec::Vp9],
                &[],
                &settings,
                false,
                Some(&cache)
            )
            .unwrap()
            .hit
        );
        // Same path, different bytes: another build.
        let mut text = std::fs::read_to_string(&ffmpeg).unwrap();
        text.push_str("\n# another build\n");
        std::fs::write(&ffmpeg, &text).unwrap();
        assert!(
            !probe_cached(
                Some(&ffmpeg),
                &[Codec::Vp9],
                &[],
                &settings,
                false,
                Some(&cache)
            )
            .unwrap()
            .hit
        );
        // Same bytes and size, newer mtime: still another build.
        std::fs::File::options()
            .write(true)
            .open(&ffmpeg)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
            .unwrap();
        assert!(
            !probe_cached(
                Some(&ffmpeg),
                &[Codec::Vp9],
                &[],
                &settings,
                false,
                Some(&cache)
            )
            .unwrap()
            .hit
        );
    }

    #[test]
    #[cfg(unix)]
    fn corrupt_cache_and_unwritable_directory_are_misses() {
        let _lock = fake_ffmpeg_lock();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runs.log");
        let ffmpeg = fake::ffmpeg(dir.path(), &log, &[]);
        let cache = dir.path().join("cache").join("probe.json");
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(&cache, "{ not json").unwrap();
        let settings = settings();
        let corrupt = probe_cached(
            Some(&ffmpeg),
            &[Codec::Vp9],
            &[],
            &settings,
            false,
            Some(&cache),
        )
        .unwrap();
        assert!(!corrupt.hit);
        assert_eq!(corrupt.probe.encoder(Codec::Vp9), Some("vp9_qsv"));
        // The unreadable file was replaced by a good one.
        assert!(std::fs::read_to_string(&cache).unwrap().contains("\"key\""));
        // A cache that cannot be written still probes and works.
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, "not a directory").unwrap();
        let unwritable = blocked.join("probe.json");
        let missed = probe_cached(
            Some(&ffmpeg),
            &[Codec::Vp9],
            &[],
            &settings,
            false,
            Some(&unwritable),
        )
        .unwrap();
        assert!(!missed.hit);
        assert_eq!(missed.probe.encoder(Codec::Vp9), Some("vp9_qsv"));
    }

    #[test]
    #[cfg(unix)]
    fn damaged_cache_entries_are_misses() {
        let _lock = fake_ffmpeg_lock();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runs.log");
        let ffmpeg = fake::ffmpeg(dir.path(), &log, &[]);
        let cache = dir.path().join("probe.json");
        let settings = settings();
        let probe_once = |refresh: bool| {
            probe_cached(
                Some(&ffmpeg),
                &[Codec::Vp9],
                &[],
                &settings,
                refresh,
                Some(&cache),
            )
            .unwrap()
        };
        assert!(!probe_once(false).hit);
        let good: Value = serde_json::from_str(&std::fs::read_to_string(&cache).unwrap()).unwrap();
        assert!(probe_once(false).hit);

        type Damage = Box<dyn Fn(&mut Value)>;
        let damages: Vec<(&str, Damage)> = vec![
            (
                "encoder value null",
                Box::new(|d| d["probe"]["encoders"]["vp9"] = Value::Null),
            ),
            (
                "encoder value number",
                Box::new(|d| d["probe"]["encoders"]["vp9"] = serde_json::json!(42)),
            ),
            (
                "encoder for a codec that was not probed",
                Box::new(|d| d["probe"]["encoders"]["h264"] = serde_json::json!("libx264")),
            ),
            (
                "encoder that is not a candidate",
                Box::new(|d| d["probe"]["encoders"]["vp9"] = serde_json::json!("av1_nvenc")),
            ),
            (
                "chosen encoder with no working trial",
                Box::new(|d| d["probe"]["tried"] = serde_json::json!([])),
            ),
            (
                "successful trial missing from the encoders mapping",
                Box::new(|d| d["probe"]["encoders"] = serde_json::json!({})),
            ),
            (
                "chosen encoder recorded as failed",
                Box::new(|d| {
                    d["probe"]["tried"][0]["ok"] = serde_json::json!(false);
                    d["probe"]["tried"][0]["error"] = serde_json::json!("no");
                }),
            ),
            (
                "tried entry without hardware",
                Box::new(|d| {
                    d["probe"]["tried"]
                        .as_array_mut()
                        .unwrap()
                        .push(serde_json::json!({"encoder": "libvpx-vp9", "ok": true}));
                }),
            ),
            (
                "tried ok not a bool",
                Box::new(|d| d["probe"]["tried"][0]["ok"] = serde_json::json!("yes")),
            ),
            (
                "failed tried entry without error",
                Box::new(|d| {
                    d["probe"]["tried"].as_array_mut().unwrap().push(
                        serde_json::json!({"encoder": "libvpx-vp9", "hardware": false, "ok": false}),
                    );
                }),
            ),
            (
                "successful tried entry with an error",
                Box::new(|d| {
                    d["probe"]["tried"].as_array_mut().unwrap().push(
                        serde_json::json!({"encoder": "libvpx-vp9", "hardware": false, "ok": true, "error": "no"}),
                    );
                }),
            ),
            (
                "tried entry with an unknown field",
                Box::new(|d| d["probe"]["tried"][0]["note"] = serde_json::json!("x")),
            ),
            (
                "negative milliseconds",
                Box::new(|d| d["probe"]["tried"][0]["ms"] = serde_json::json!(-1)),
            ),
            (
                "tried encoder that is not a candidate",
                Box::new(|d| {
                    d["probe"]["tried"].as_array_mut().unwrap().push(
                        serde_json::json!({"encoder": "av1_nvenc", "hardware": true, "ok": false, "error": "no"}),
                    );
                }),
            ),
        ];
        for (what, damage) in damages {
            let mut document = good.clone();
            damage(&mut document);
            std::fs::write(&cache, document.to_string()).unwrap();
            let missed = probe_once(false);
            assert!(!missed.hit, "{what} was a cache hit");
            assert_eq!(missed.probe.encoder(Codec::Vp9), Some("vp9_qsv"), "{what}");
            // The miss probed and rewrote a good document, which hits again.
            assert!(probe_once(false).hit, "{what} left no usable cache");
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_cache_that_found_no_encoder_is_a_hit() {
        // A real probe that found no usable encoder leaves an empty mapping
        // and the failed trials; that is a result, not damage.
        let _lock = fake_ffmpeg_lock();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runs.log");
        let ffmpeg = fake::ffmpeg(dir.path(), &log, &[]);
        let canonical = std::fs::canonicalize(&ffmpeg).unwrap();
        let settings = settings();
        let key = cache_key(&canonical, &[Codec::Vp9], &[], &settings).unwrap();
        let document = serde_json::json!({
            "key": key,
            "probe": {
                "ffmpeg": {"path": canonical.to_string_lossy(), "version": "fake-1.0"},
                "encoders": {},
                "tried": [
                    {"encoder": "vp9_qsv", "hardware": true, "ok": false, "error": "no", "ms": 3},
                    {"encoder": "libvpx-vp9", "hardware": false, "ok": false, "error": "no", "ms": 2},
                ],
            },
        });
        let cache = dir.path().join("probe.json");
        std::fs::write(&cache, document.to_string()).unwrap();
        let hit = probe_cached(
            Some(&ffmpeg),
            &[Codec::Vp9],
            &[],
            &settings,
            false,
            Some(&cache),
        )
        .unwrap();
        assert!(hit.hit);
        assert_eq!(hit.probe.encoder(Codec::Vp9), None);
        // A hit runs no ffmpeg, even with no encoder chosen.
        assert_eq!(runs(&log), "");
    }

    #[test]
    #[cfg(unix)]
    fn a_failure_followed_by_the_same_success_still_hits() {
        // --encoder vp9_qsv --encoder vp9_qsv: the first trial failed and
        // the repeated name worked. The earlier false record is not damage.
        let _lock = fake_ffmpeg_lock();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runs.log");
        let ffmpeg = fake::ffmpeg(dir.path(), &log, &[]);
        let canonical = std::fs::canonicalize(&ffmpeg).unwrap();
        let settings = settings();
        let named = vec!["vp9_qsv".to_string(), "vp9_qsv".to_string()];
        let key = cache_key(&canonical, &[Codec::Vp9], &named, &settings).unwrap();
        let document = serde_json::json!({
            "key": key,
            "probe": {
                "ffmpeg": {"path": canonical.to_string_lossy(), "version": "fake-1.0"},
                "encoders": {"vp9": "vp9_qsv"},
                "tried": [
                    {"encoder": "vp9_qsv", "hardware": true, "ok": false, "error": "no", "ms": 1},
                    {"encoder": "vp9_qsv", "hardware": true, "ok": true, "ms": 2},
                ],
            },
        });
        let cache = dir.path().join("probe.json");
        std::fs::write(&cache, document.to_string()).unwrap();
        let hit = probe_cached(
            Some(&ffmpeg),
            &[Codec::Vp9],
            &named,
            &settings,
            false,
            Some(&cache),
        )
        .unwrap();
        assert!(hit.hit);
        assert_eq!(hit.probe.encoder(Codec::Vp9), Some("vp9_qsv"));
        assert_eq!(runs(&log), "");
    }

    #[test]
    #[cfg(unix)]
    fn settings_and_candidates_change_the_cache_key() {
        let _lock = fake_ffmpeg_lock();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runs.log");
        let ffmpeg = fake::ffmpeg(dir.path(), &log, &[]);
        let cache = dir.path().join("probe.json");
        let base = settings();
        assert!(
            !probe_cached(
                Some(&ffmpeg),
                &[Codec::Vp9],
                &[],
                &base,
                false,
                Some(&cache)
            )
            .unwrap()
            .hit
        );
        let mut changed = base.clone();
        changed.quality = 40;
        assert!(
            !probe_cached(
                Some(&ffmpeg),
                &[Codec::Vp9],
                &[],
                &changed,
                false,
                Some(&cache)
            )
            .unwrap()
            .hit
        );
        // The settings just probed are a hit again.
        assert!(
            probe_cached(
                Some(&ffmpeg),
                &[Codec::Vp9],
                &[],
                &changed,
                false,
                Some(&cache)
            )
            .unwrap()
            .hit
        );
        // Another --encoder changes the candidates, and so the key.
        let named = vec!["libvpx-vp9".to_string()];
        assert!(
            !probe_cached(
                Some(&ffmpeg),
                &[Codec::Vp9],
                &named,
                &changed,
                false,
                Some(&cache)
            )
            .unwrap()
            .hit
        );
        let named = vec!["vp9_qsv".to_string(), "libvpx-vp9".to_string()];
        assert!(
            !probe_cached(
                Some(&ffmpeg),
                &[Codec::Vp9],
                &named,
                &changed,
                false,
                Some(&cache)
            )
            .unwrap()
            .hit
        );
    }

    #[test]
    #[cfg(unix)]
    fn probe_video_refreshes_the_cache() {
        let _lock = fake_ffmpeg_lock();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runs.log");
        let ffmpeg = fake::ffmpeg(dir.path(), &log, &[]);
        let cache = dir.path().join("probe.json");
        let settings = settings();
        assert!(
            !probe_cached(
                Some(&ffmpeg),
                &[Codec::Vp9],
                &[],
                &settings,
                false,
                Some(&cache)
            )
            .unwrap()
            .hit
        );
        std::fs::write(&log, "").unwrap();
        let refreshed = probe_cached(
            Some(&ffmpeg),
            &[Codec::Vp9],
            &[],
            &settings,
            true,
            Some(&cache),
        )
        .unwrap();
        assert!(!refreshed.hit);
        assert!(!runs(&log).is_empty());
        assert!(
            probe_cached(
                Some(&ffmpeg),
                &[Codec::Vp9],
                &[],
                &settings,
                false,
                Some(&cache)
            )
            .unwrap()
            .hit
        );
    }
}
