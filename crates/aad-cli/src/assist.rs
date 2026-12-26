//! `aad assist`: show a person the screen and pass their mouse and keyboard on.
//!
//! For the moments an agent needs a human: a login it cannot do, a captcha, a
//! judgement call. The screen of one browser page (CDP screencast) or of the
//! desktop (Windows; Linux on X11; macOS) is streamed over a WebSocket
//! on a loopback port, and the
//! viewer's input comes back the same way. Several viewers may watch at once,
//! each in the codec it chose; one of them at a time controls the screen
//! (the first to come; any can take over). A random token in the URL is
//! required for every connection; a host such as omem proxies it to its own
//! page. This is a channel for people and works in screen positions, so it is
//! not offered over MCP, where an agent must act on observed elements.
//!
//! Protocol. Control messages are JSON text frames; the screen is binary frames.
//! - server text: `{"type":"ready","source":..,"frames":{"header":"aad-frame/1",
//!   "codec":"webp","codecs":["webp","jpeg","tiles","h264",..]},"mode":{"codec":"webp"},
//!   "video":{"h264":"h264_nvenc",..}}`; `{"type":"mode","mode":{"codec":"tiles",
//!   "video":"h264"}}` after a hello; `{"type":"stream","codec":"h264",
//!   "webcodecs":"avc1.42c01f","encoder":..,"width":..,"height":..}` before the
//!   first frame of every video stream (a new stream starts with a keyframe);
//!   `{"type":"cursor","x":0..1,"y":0..1,"visible":true,"shape":{"png":..,
//!   "width":..,"height":..,"hotspot":[x,y],"screen":[w,h]}}` where the desktop's
//!   pointer is (`shape` when it changed, in screen pixels);
//!   `{"type":"control","you":true,"holder":true,"viewers":2}` when who
//!   controls changes (`you`: this viewer's input is passed on); and
//!   `{"type":"error","message":..}`.
//! - server binary: one frame per message, a big-endian header then the
//!   payload: version u8 (1), codec u8 (1 = jpeg, 2 = webp, each a whole
//!   picture; 3 = h264 as Annex B, 4 = vp9, 5 = av1 as OBUs, each one video
//!   frame; 6 = tiles, patches over the last frame, see [`tiles`]), flags u8
//!   (bit 0: keyframe, decodable on its own; bit 1: regions follow), reserved
//!   u8, width u32, height u32, header length u16, reserved u16, timestamp u64
//!   (milliseconds since the stream started): [`HEADER_LEN`] bytes. With
//!   regions, a u16 count and x, y, w, h u16 each follow: only there did the
//!   picture change, and a video frame shown beside tiles is drawn only there.
//!   A reader skips `header length` bytes, so later versions can append
//!   fields; a codec it does not know is skipped, not misdrawn.
//! - viewer text: optionally first `{"type":"hello","accept":["tiles","h264","webp"]}`,
//!   naming the codecs it can draw in order of preference (the first offered
//!   codec, WebP by default, when not said); tiles first with a video codec
//!   after them means both, adaptively. A later hello switches.
//!   `{"type":"keyframe"}` asks for a frame decodable on its own, after a
//!   decoding error. Then
//!   `{"type":"mouse","action":"move|down|up|wheel","x":0..1,"y":0..1,
//!   "button":"left|right|middle","count":1..3,"dx":px,"dy":px}` (`count`
//!   makes double and triple clicks on a page),
//!   `{"type":"key","action":"down|up","key":"/","code":"Slash"}` for keys that
//!   type nothing and for shortcuts (see [`keys`]: `code` names the physical
//!   key, so shortcuts work on any layout), `{"type":"text","text":"..."}` for
//!   typed text, `{"type":"take"}` to take control from another viewer (what
//!   that one held is let go), `{"type":"release"}` to let go of every key and button the
//!   viewer holds (also done when it leaves), and `{"type":"clipboard"}`,
//!   answered with `{"type":"clipboard","text":..,"characters":..,
//!   "truncated":..}` (the desktop's clipboard, a page's selected text; not
//!   with --view-only or --no-clipboard). Where `ready` carries `clipboard`,
//!   that answer also lists HTML, a picture and files to fetch with
//!   `GET /clipboard/<id>?token=` (see [`downloads`]), and the viewer may
//!   send `{"type":"paste",..}` with every format and files in `AADP` binary
//!   frames (see [`transfer`]). Key, mouse and text events may carry
//!   `"modifiers":["Control","Shift"]`, the modifiers the viewer holds: any
//!   not pressed here yet are pressed first, any let go are released. A
//!   browser page also takes `{"type":"viewport","width":..,"height":..}`, in
//!   CSS pixels, and is laid out at that size. `ready` names the `os` of this
//!   side, so a Mac viewer knows whether its Command key is Control here.
//!
//! Nothing is sent while the screen stays the same. Pictures are sent whole;
//! tiles send only the 32-pixel tiles that changed, and moved regions as
//! copies; video (see [`video`]) codes what did not change as skipped blocks.
//! Adaptively, small changes go as tiles and large or rapid ones as video,
//! and once the screen settles what video drew is sent again as sharp tiles.
use clap::Args;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

mod downloads;
mod page_clip;
mod scale;
mod tiles;
mod transfer;
mod video;

use aad_platform::{damage, keys, PixelFormat, Raw};

#[derive(Args)]
pub struct AssistArgs {
    /// Stream this browser's page: its loopback CDP port.
    #[arg(long, value_name = "PORT", conflicts_with = "desktop")]
    browser_port: Option<u16>,
    /// Which page of that browser (metadata.page_id from `aad apps`); the
    /// first page when left out.
    #[arg(long, requires = "browser_port")]
    page: Option<String>,
    /// Stream the desktop. On Wayland, use --view-only and choose a monitor
    /// in the system screen-sharing dialog.
    #[arg(long)]
    desktop: bool,
    /// Share one display, by its number from --list-screens.
    #[arg(
        long,
        value_name = "N",
        requires = "desktop",
        conflicts_with = "window"
    )]
    monitor: Option<usize>,
    /// Share one window: its handle from --list-screens, or part of its
    /// title. It is followed as it moves; what lies over it shows too.
    #[arg(long, value_name = "HANDLE_OR_TITLE", requires = "desktop")]
    window: Option<String>,
    /// List the displays and windows that can be shared, then exit.
    #[arg(long)]
    list_screens: bool,
    /// Loopback address to listen on.
    #[arg(long, default_value = "127.0.0.1:0")]
    listen: String,
    /// Most frames per second (1..60); 5 for pictures and 30 for video when
    /// not given. An unchanged screen is not sent again.
    #[arg(long)]
    fps: Option<u32>,
    /// Picture and video quality (1..100). For video it sets the encoder's
    /// constant quantizer unless --bitrate is given.
    #[arg(long, default_value_t = 70)]
    quality: u8,
    /// Only show the screen; ignore the viewer's mouse and keyboard.
    #[arg(long)]
    view_only: bool,
    /// Codecs to offer, comma separated, from webp, jpeg, tiles, h264, vp9
    /// and av1. A viewer that sends no hello gets the first. `auto` offers
    /// webp, jpeg, tiles and every video codec ffmpeg can encode here.
    #[arg(long, default_value = "auto", value_delimiter = ',')]
    codecs: Vec<String>,
    /// The ffmpeg that encodes video; else AAD_FFMPEG, else ffmpeg on PATH.
    /// This project does not ship one: without it only pictures are sent.
    #[arg(long, value_name = "PATH")]
    ffmpeg: Option<PathBuf>,
    /// An ffmpeg encoder to use, such as libx264, h264_nvenc or libsvtav1;
    /// repeat to give fallbacks or one per codec. Hardware encoders are tried
    /// before software ones when none is named for a codec.
    #[arg(long = "encoder", value_name = "NAME")]
    encoders: Vec<String>,
    /// Video bitrate in kbit/s, held constant; constant quality from
    /// --quality when not given.
    #[arg(long, value_name = "KBPS")]
    bitrate: Option<u32>,
    /// Frames between video keyframes; 0 sends one only when a viewer starts
    /// or asks for one.
    #[arg(long, default_value_t = 0)]
    gop: u32,
    /// The encoder's speed preset, such as x264 `veryfast` or NVENC `p4`;
    /// each encoder's fastest when not given.
    #[arg(long)]
    preset: Option<String>,
    /// Video chroma: 420, or 444 for sharper coloured text (fewer encoders
    /// and decoders take it).
    #[arg(long, default_value = "420", value_parser = ["420", "444"])]
    chroma: String,
    /// One more ffmpeg output option, passed as it is; repeat for each word,
    /// e.g. `--ffmpeg-arg=-x264-params --ffmpeg-arg=ref=2`.
    #[arg(long = "ffmpeg-arg", value_name = "ARG", allow_hyphen_values = true)]
    ffmpeg_args: Vec<String>,
    /// Widest picture sent; a wider screen is scaled down. 0 for no limit.
    #[arg(long, default_value_t = 1600)]
    max_width: u32,
    /// Tallest picture sent; 0 for no limit.
    #[arg(long, default_value_t = 0)]
    max_height: u32,
    /// Report which video codecs and encoders work here, then exit. Probes
    /// again and refreshes the cache in the user's cache directory that
    /// otherwise lets a matching run start without running ffmpeg.
    #[arg(long)]
    probe_video: bool,
    /// For a viewer taking tiles and video: send a change as video when it
    /// covers at least this percentage of the screen.
    #[arg(long, default_value_t = 30, value_name = "PERCENT")]
    video_area: u32,
    /// ... or when changes of at least 1% of the screen come this many times
    /// a second (scrolling, playback). Once the screen settles, what video
    /// drew is sent again as sharp tiles.
    #[arg(long, default_value_t = 8, value_name = "PER_SECOND")]
    video_rate: u32,
    /// Do not send where the desktop's mouse pointer is and what it looks like.
    #[arg(long)]
    hide_cursor: bool,
    /// Do not let the viewer read this side's clipboard (it may after a copy
    /// shortcut, unless --view-only).
    #[arg(long)]
    no_clipboard: bool,
    /// Most megabytes of files in one paste or one copy passed between the
    /// viewer and this side; 0 passes text, rich text and pictures but no
    /// files.
    #[arg(long, value_name = "MB", default_value_t = 100)]
    clipboard_max_mb: u64,
    /// Most viewers at once (1..32). The first to connect controls the
    /// screen and the others watch; any of them can take control.
    #[arg(long, default_value_t = 4)]
    max_viewers: usize,
}

type Result<T> = std::result::Result<T, String>;

/// Bytes before each binary frame's payload.
pub const HEADER_LEN: usize = 24;
const HEADER_VERSION: u8 = 1;

/// How a frame's payload is encoded. Numbers are part of the wire format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
    /// A whole JPEG picture.
    Jpeg = 1,
    /// A whole lossy WebP picture: about a third smaller than JPEG at the
    /// same quality, and sharper on text.
    Webp = 2,
    /// One H.264 access unit, Annex B, parameter sets before each keyframe.
    H264 = 3,
    /// One VP9 frame.
    Vp9 = 4,
    /// One AV1 temporal unit (low-overhead OBUs).
    Av1 = 5,
    /// Only the regions that changed, drawn over the previous frame (see
    /// [`tiles`]).
    Tiles = 6,
}

impl Codec {
    const ALL: [Codec; 6] = [
        Codec::Webp,
        Codec::Jpeg,
        Codec::Tiles,
        Codec::H264,
        Codec::Vp9,
        Codec::Av1,
    ];
    const VIDEO: [Codec; 3] = [Codec::H264, Codec::Vp9, Codec::Av1];

    fn name(self) -> &'static str {
        match self {
            Codec::Jpeg => "jpeg",
            Codec::Webp => "webp",
            Codec::H264 => "h264",
            Codec::Vp9 => "vp9",
            Codec::Av1 => "av1",
            Codec::Tiles => "tiles",
        }
    }

    fn named(name: &str) -> Option<Codec> {
        Codec::ALL.into_iter().find(|c| c.name() == name)
    }

    fn is_video(self) -> bool {
        Codec::VIDEO.contains(&self)
    }
}

/// The first codec in the viewer's list that this server offers.
fn choose(accept: &[Value], offered: &[Codec]) -> Option<Codec> {
    accept
        .iter()
        .find_map(|wanted| offered.iter().copied().find(|codec| wanted == codec.name()))
}

/// The codecs `--codecs` asks for, with the encoders found for video.
fn offered(asked: &[String], probe: &video::Probe) -> Result<Vec<Codec>> {
    let mut codecs = Vec::new();
    for name in asked.iter().map(|n| n.trim().to_ascii_lowercase()) {
        if name == "auto" {
            codecs.extend([Codec::Webp, Codec::Jpeg, Codec::Tiles]);
            codecs.extend(
                Codec::VIDEO
                    .into_iter()
                    .filter(|c| probe.encoder(*c).is_some()),
            );
            continue;
        }
        let codec = Codec::named(&name).ok_or_else(|| {
            format!(
                "--codecs: unknown codec {name:?}; use webp, jpeg, tiles, h264, vp9, av1 or auto"
            )
        })?;
        if codec.is_video() && probe.encoder(codec).is_none() {
            return Err(match &probe.ffmpeg {
                None => format!(
                    "--codecs {name}: video needs ffmpeg; pass --ffmpeg PATH or set AAD_FFMPEG"
                ),
                Some(_) => format!(
                    "--codecs {name}: no {name} encoder worked here: {}",
                    json!(probe.tried)
                ),
            });
        }
        codecs.push(codec);
    }
    let mut seen = Vec::new();
    codecs.retain(|c| {
        let new = !seen.contains(c);
        seen.push(*c);
        new
    });
    if codecs.is_empty() {
        return Err("--codecs: offer at least one codec".into());
    }
    Ok(codecs)
}

/// When an unchanged picture is sent again anyway, so a late viewer sees it.
/// Video needs no repeat: a viewer starts on a keyframe of the current screen.
const RESEND: Duration = Duration::from_secs(3);

/// Paces captures and drops pictures identical to the last one sent.
struct Pace {
    interval: Duration,
    last: Instant,
    last_digest: u64,
    last_sent: Instant,
}

impl Pace {
    fn new(fps: u32) -> Self {
        let long_ago = Instant::now() - Duration::from_secs(60);
        Self {
            interval: Self::interval(fps),
            last: long_ago,
            last_digest: 0,
            last_sent: long_ago,
        }
    }

    fn interval(fps: u32) -> Duration {
        Duration::from_millis(1000 / u64::from(fps.clamp(1, 60)))
    }

    fn rate(&mut self, fps: u32) {
        self.interval = Self::interval(fps);
    }

    /// Whether it is time to take another picture.
    fn due(&mut self) -> bool {
        if self.last.elapsed() < self.interval {
            return false;
        }
        self.last = Instant::now();
        true
    }

    /// Whether a picture with these bytes should be sent.
    fn changed(&mut self, bytes: &[u8]) -> bool {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        let digest = hasher.finish();
        if digest == self.last_digest && self.last_sent.elapsed() < RESEND {
            return false;
        }
        self.last_digest = digest;
        self.last_sent = Instant::now();
        true
    }

    /// Send the next picture even if it looks the same, e.g. after a codec switch.
    fn reset(&mut self) {
        self.last_digest = 0;
    }
}

#[derive(Clone)]
struct Frame {
    codec: Codec,
    /// Decodable without earlier frames.
    keyframe: bool,
    data: Vec<u8>,
    width: u32,
    height: u32,
    /// Where the picture changed, in frame pixels: a video frame shown beside
    /// tiles is drawn only there, so what tiles drew sharp elsewhere stays.
    regions: Option<Vec<damage::Rect>>,
}

/// Most regions sent with a frame; more are joined into one around them all.
const MAX_REGIONS: usize = 256;

/// The binary message for one frame: header, then payload. With regions,
/// flag bit 1 is set and the header grows by a u16 count and x, y, w, h u16
/// each.
fn encode(frame: &Frame, at_ms: u64) -> Vec<u8> {
    let regions: Option<Vec<damage::Rect>> = frame.regions.as_ref().map(|regions| {
        if regions.len() <= MAX_REGIONS {
            return regions.clone();
        }
        let left = regions.iter().map(|r| r.x).min().unwrap_or(0);
        let top = regions.iter().map(|r| r.y).min().unwrap_or(0);
        let right = regions.iter().map(|r| r.x + r.w).max().unwrap_or(0);
        let bottom = regions.iter().map(|r| r.y + r.h).max().unwrap_or(0);
        vec![damage::Rect {
            x: left,
            y: top,
            w: right - left,
            h: bottom - top,
        }]
    });
    let header = HEADER_LEN + regions.as_ref().map_or(0, |r| 2 + 8 * r.len());
    let mut message = Vec::with_capacity(header + frame.data.len());
    message.push(HEADER_VERSION);
    message.push(frame.codec as u8);
    message.push(u8::from(frame.keyframe) | if regions.is_some() { 2 } else { 0 });
    message.push(0);
    message.extend_from_slice(&frame.width.to_be_bytes());
    message.extend_from_slice(&frame.height.to_be_bytes());
    message.extend_from_slice(&(header as u16).to_be_bytes());
    message.extend_from_slice(&0u16.to_be_bytes());
    message.extend_from_slice(&at_ms.to_be_bytes());
    if let Some(regions) = &regions {
        message.extend_from_slice(&(regions.len() as u16).to_be_bytes());
        for r in regions {
            for value in [r.x, r.y, r.w, r.h] {
                message.extend_from_slice(&(value.min(u32::from(u16::MAX)) as u16).to_be_bytes());
            }
        }
    }
    message.extend_from_slice(&frame.data);
    message
}

/// What the stream needs from a source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Want {
    /// Pictures in this codec, which a source may encode itself.
    Picture(Codec),
    /// Uncompressed pixels, for a video encoder.
    Raw,
}

#[derive(Clone)]
enum Picture {
    Encoded(Frame),
    Raw(Raw),
}

/// Where frames come from and where input goes.
trait Source {
    fn check(&mut self) -> Result<()> {
        Ok(())
    }
    fn name(&self) -> Value;
    /// The screen, if it changed since the last capture. A source may answer
    /// [`Want::Picture`] with raw pixels, which are then encoded here.
    fn capture(&mut self, want: Want) -> Result<Option<Picture>>;
    /// Most captures per second.
    fn rate(&mut self, fps: u32);
    fn input(&mut self, event: &Value) -> Result<()>;
    /// A `cursor` message when the pointer changed; `fresh` for a new viewer.
    fn cursor(&mut self, _fresh: bool) -> Option<Value> {
        None
    }
    /// Lets go of every key and button the viewer still holds: when it
    /// leaves or loses focus, nothing stays pressed on this side.
    fn release(&mut self) {}
    /// The next capture returns the screen as it is even if nothing changed,
    /// for a viewer that has no picture yet.
    fn refresh(&mut self);
    /// The clipboard's text, for a viewer copying from this side.
    fn clipboard(&mut self) -> Result<Value> {
        Err("this source has no clipboard to read".into())
    }
    /// Whether [`Source::paste`] takes every format, files included, and
    /// [`Source::copied`] reads them.
    fn transfers(&self) -> bool {
        false
    }
    /// Everything the clipboard holds, for a viewer copying from this side.
    fn copied(&mut self) -> Result<Copied> {
        Err("this source cannot read more than text".into())
    }
    /// Pastes `clip` where the focus is. `press` has the paste key pressed
    /// from a paste's own thread.
    fn paste(&mut self, _clip: Clip, _press: Press) -> Started {
        Started::Done(Err("this source cannot paste more than text".into()))
    }
}

/// A paste begun by a source: finished already, or under way on a thread
/// of its own (a desktop's clipboard must answer the program pasted into
/// while the screen keeps streaming).
enum Started {
    Done(Result<Value>),
    Thread(Pasting),
}

use aad_platform::clip::{Clip, Copied, Pasting, Press};

/// Most clipboard text handed to a viewer at once.
const CLIPBOARD_CHARACTERS: usize = 100_000;

/// Everything about the stream decided at startup.
struct Config {
    offered: Vec<Codec>,
    /// Shared by every viewer: when one encoder fails to open, the next
    /// candidate is chosen here for all of them.
    probe: Mutex<video::Probe>,
    /// The probe cache to forget when a chosen encoder does not open.
    cache: Option<PathBuf>,
    /// `--encoder`, in order, to know the remaining candidates.
    encoders: Vec<String>,
    video: video::Settings,
    quality: u8,
    max_width: u32,
    max_height: u32,
    fps: Option<u32>,
    view_only: bool,
    video_area: u32,
    video_rate: u32,
    hide_cursor: bool,
    no_clipboard: bool,
    max_viewers: usize,
    limits: transfer::Limits,
}

impl Config {
    /// Whole pictures are costly, so they come 5 a second by default; the
    /// other modes send only changes and default to 30.
    fn fps(&self, mode: Mode) -> u32 {
        self.fps
            .unwrap_or(if matches!(mode, Mode::Picture(_)) {
                5
            } else {
                30
            })
            .clamp(1, 60)
    }

    /// What a viewer that says nothing gets: the first codec offered.
    fn first(&self) -> Mode {
        Mode::of(self.offered[0], &[], &self.offered)
    }

    fn encoder(&self, codec: Codec) -> Option<String> {
        self.probe
            .lock()
            .unwrap()
            .encoder(codec)
            .map(str::to_string)
    }

    fn ffmpeg(&self) -> Option<video::Ffmpeg> {
        self.probe.lock().unwrap().ffmpeg.clone()
    }

    /// Tries the next encoder for `codec` after `failed`, skipping every one
    /// that has failed already; the shared probe now chooses the one that
    /// passes. `None` when none is left.
    fn retry(&self, codec: Codec, failed: &str, error: &str) -> Option<String> {
        let mut probe = self.probe.lock().unwrap();
        let ffmpeg = probe.ffmpeg.clone()?;
        let (mut failed, mut error) = (failed.to_string(), error.to_string());
        loop {
            let Some(name) =
                video::next_candidate(&mut probe, codec, &self.encoders, &failed, &error)
            else {
                probe.chosen.retain(|(c, _)| *c != codec);
                return None;
            };
            match video::trial(&ffmpeg, &name, &self.video) {
                Ok(()) => {
                    probe.choose(codec, &name);
                    return Some(name);
                }
                Err(why) => {
                    failed = name;
                    error = why;
                }
            }
        }
    }
}

fn video_settings(args: &AssistArgs) -> video::Settings {
    video::Settings {
        quality: args.quality.clamp(1, 100),
        bitrate: args.bitrate,
        gop: args.gop,
        preset: args.preset.clone(),
        chroma444: args.chroma == "444",
        extra: args.ffmpeg_args.clone(),
        fps: args.fps.unwrap_or(30).clamp(1, 60),
        max_width: args.max_width,
        max_height: args.max_height,
    }
}

/// Finds ffmpeg and a working encoder for each video codec `--codecs` asks
/// for, from the probe cache when it still matches.
fn probe(args: &AssistArgs, settings: &video::Settings) -> Result<video::Probed> {
    for encoder in &args.encoders {
        video::codec_of(encoder)?;
    }
    let wanted: Vec<Codec> = Codec::VIDEO
        .into_iter()
        .filter(|codec| {
            args.probe_video
                || args.codecs.iter().any(|name| {
                    let name = name.trim().to_ascii_lowercase();
                    name == "auto" || name == codec.name()
                })
        })
        .collect();
    if wanted.is_empty() {
        return Ok(video::Probed {
            probe: video::Probe::default(),
            cache: None,
            hit: false,
        });
    }
    video::probe_cached(
        args.ffmpeg.as_deref(),
        &wanted,
        &args.encoders,
        settings,
        args.probe_video,
        video::cache_path().as_deref(),
    )
}

pub fn run(args: &AssistArgs) -> Result<Value> {
    let settings = video_settings(args);
    if args.list_screens {
        return desktop::screens();
    }
    if args.probe_video {
        let probed = probe(args, &settings)?;
        let mut report = probed.probe.report();
        if let Some(cache) = &probed.cache {
            report["cache"] = json!({
                "path": cache.display().to_string(),
                "hit": probed.hit,
                "refreshed": true,
            });
        }
        return Ok(report);
    }
    let listen: std::net::SocketAddr = args.listen.parse().map_err(|e| format!("--listen: {e}"))?;
    if !listen.ip().is_loopback() {
        return Err("--listen must be a loopback address; proxy it to reach it elsewhere".into());
    }
    let video::Probed { probe, cache, hit } = probe(args, &settings)?;
    let mut video_report = probe.report();
    if let Some(cache) = &cache {
        video_report["cache"] = json!({"path": cache.display().to_string(), "hit": hit});
    }
    let config = Config {
        offered: offered(&args.codecs, &probe)?,
        probe: Mutex::new(probe),
        cache,
        encoders: args.encoders.clone(),
        video: settings,
        quality: args.quality.clamp(1, 100),
        max_width: args.max_width,
        max_height: args.max_height,
        fps: args.fps,
        view_only: args.view_only,
        video_area: args.video_area.clamp(1, 100),
        video_rate: args.video_rate.max(1),
        hide_cursor: args.hide_cursor,
        no_clipboard: args.no_clipboard,
        max_viewers: args.max_viewers.clamp(1, 32),
        limits: transfer::Limits::new(args.clipboard_max_mb),
    };
    let _request_gate =
        aad_browser::gate_session::GateParticipant::join(args.browser_port.unwrap_or_default())
            .map_err(|e| e.to_string())?;
    let first = config.first();
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        let _ = ctrlc::set_handler(move || stop.store(true, Ordering::SeqCst));
    }
    let mut source: Box<dyn Source> = match (args.browser_port, args.desktop) {
        (Some(port), false) => Box::new(browser::Page::start(
            port,
            args.page.as_deref(),
            config.fps(first),
            config.quality,
            (config.max_width, config.max_height),
        )?),
        (None, true) => {
            let area = match (args.monitor, &args.window) {
                (Some(index), _) => desktop::Area::Monitor(index),
                (None, Some(window)) => desktop::Area::Window(window.clone()),
                (None, None) => desktop::Area::All,
            };
            #[cfg(target_os = "linux")]
            if aad_linux::wayland_portal::is_wayland_session() {
                if !args.view_only || area != desktop::Area::All {
                    return Err("Wayland sharing requires --desktop --view-only; select one monitor in the system dialog".into());
                }
                Box::new(desktop::Wayland::start(
                    config.fps(first),
                    args.fps.unwrap_or(30),
                    &stop,
                )?)
            } else {
                desktop::open(config.fps(first), &area)?
            }
            #[cfg(not(target_os = "linux"))]
            desktop::open(config.fps(first), &area)?
        }
        _ => return Err("pass --browser-port PORT or --desktop".into()),
    };
    let token = uuid::Uuid::new_v4().simple().to_string();
    let listener = TcpListener::bind(listen).map_err(|e| e.to_string())?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let announce = json!({
        "url": format!("http://{address}/?token={token}"),
        "websocket": format!("ws://{address}/ws?token={token}"),
        "token": token,
        "source": source.name(),
        "view_only": args.view_only,
        "codecs": config.offered.iter().map(|c| c.name()).collect::<Vec<_>>(),
        "video": video_report,
    });
    println!("{announce}");
    let _ = std::io::stdout().flush();

    host(listener, &token, source.as_mut(), &config, &stop)?;
    Ok(json!({"status": "stopped"}))
}

/// Messages to the viewer, written on their own thread so a slow network
/// never holds up input. Captures wait while frames are queued, so the viewer
/// gets the newest screen rather than a backlog, and no video frame is ever
/// dropped from the middle of a stream.
#[derive(Clone)]
struct Outbox {
    sender: mpsc::Sender<(u8, Vec<u8>)>,
    frames: Arc<AtomicUsize>,
    failed: Arc<AtomicBool>,
}

impl Outbox {
    fn start(mut stream: TcpStream) -> (Self, std::thread::JoinHandle<()>) {
        let (sender, outgoing) = mpsc::channel::<(u8, Vec<u8>)>();
        let frames = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let writer = {
            let (frames, failed) = (frames.clone(), failed.clone());
            std::thread::spawn(move || {
                for (opcode, payload) in outgoing {
                    let written = write_frame(&mut stream, opcode, &payload);
                    if opcode == 2 {
                        frames.fetch_sub(1, Ordering::SeqCst);
                    }
                    if written.is_err() {
                        failed.store(true, Ordering::SeqCst);
                        break;
                    }
                    if opcode == 8 {
                        break;
                    }
                }
            })
        };
        (
            Self {
                sender,
                frames,
                failed,
            },
            writer,
        )
    }

    fn text(&self, message: &Value) {
        let _ = self.sender.send((1, message.to_string().into_bytes()));
    }

    fn frame(&self, message: Vec<u8>) {
        self.frames.fetch_add(1, Ordering::SeqCst);
        if self.sender.send((2, message)).is_err() {
            self.frames.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn control(&self, opcode: u8, payload: Vec<u8>) {
        let _ = self.sender.send((opcode, payload));
    }

    /// Frames not yet written to the network.
    fn queued(&self) -> usize {
        self.frames.load(Ordering::SeqCst)
    }

    fn failed(&self) -> bool {
        self.failed.load(Ordering::SeqCst)
    }
}

/// A viewer whose WebSocket handshake is done: its stream and the reader
/// holding whatever it already sent.
struct Connection {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
}

/// Reads one HTTP request: the viewer page, a WebSocket upgrade, or a
/// refusal. Runs on its own thread, so a slow client holds up no one.
fn handshake(
    mut stream: TcpStream,
    token: &str,
    listing: &downloads::Listing,
) -> Result<Option<Connection>> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut request = String::new();
    reader.read_line(&mut request).map_err(|e| e.to_string())?;
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
        if headers.len() > 64 {
            return Err("too many headers".into());
        }
    }
    let target = request.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let given = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("token="))
        .unwrap_or_default();
    if !same(given.as_bytes(), token.as_bytes()) {
        let _ = stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return Ok(None);
    }
    if let Some(id) = path.strip_prefix("/clipboard/") {
        // A download may take a while; it has this thread to itself.
        let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
        listing.serve(id, &mut stream);
        return Ok(None);
    }
    if path != "/ws" {
        let page = VIEWER.as_bytes();
        let head = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", page.len());
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(page);
        return Ok(None);
    }
    let key = headers
        .iter()
        .find(|(name, _)| name == "sec-websocket-key")
        .map(|(_, value)| value.clone())
        .ok_or("not a WebSocket request")?;
    let accept = {
        use base64::Engine;
        use sha1::Digest;
        let mut hash = sha1::Sha1::new();
        hash.update(key.as_bytes());
        hash.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        base64::engine::general_purpose::STANDARD.encode(hash.finalize())
    };
    stream
        .write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes())
        .map_err(|e| e.to_string())?;
    // On the handle the reader holds: on Windows a cloned socket keeps its
    // own timeout, and a viewer that only watches would be cut off after 5 s.
    reader
        .get_ref()
        .set_read_timeout(None)
        .map_err(|e| e.to_string())?;
    Ok(Some(Connection { stream, reader }))
}

/// One connected viewer, with its own codec, mode and pipeline.
struct Viewer<'a> {
    id: u64,
    stream: TcpStream,
    outbox: Outbox,
    writer: Option<std::thread::JoinHandle<()>>,
    inbox: mpsc::Receiver<Inbound>,
    closed: Arc<AtomicBool>,
    /// Whether its input is passed on, for its reading thread.
    controls: Arc<AtomicBool>,
    pipeline: Pipeline<'a>,
    started: Instant,
    /// The latest picture it could not take yet, with every change since the
    /// last one it took, so tiles miss nothing.
    waiting: Option<Picture>,
    /// Has not been sent the cursor's shape yet.
    fresh: bool,
}

impl Viewer<'_> {
    fn ready(&self) -> bool {
        self.outbox.queued() <= 1 && !self.pipeline.busy()
    }

    fn gone(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.outbox.failed()
    }

    /// Hands it a picture now, or keeps it until it can take one.
    fn offer(&mut self, picture: Picture) -> Result<()> {
        let picture = match self.waiting.take() {
            Some(older) => later(older, picture),
            None => picture,
        };
        if self.ready() {
            self.pipeline.feed(picture)
        } else {
            self.waiting = Some(picture);
            Ok(())
        }
    }

    fn close(mut self) {
        self.outbox.control(8, Vec::new());
        drop(self.outbox);
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// The same picture, marked as no change: new to a viewer that has none,
/// nothing to one that has.
fn unchanged(picture: Picture) -> Picture {
    match picture {
        Picture::Raw(mut raw) => {
            raw.damage = Some(damage::Damage::default());
            Picture::Raw(raw)
        }
        encoded => encoded,
    }
}

/// A picture that replaces one not yet sent: raw pixels carry every change
/// since the older one's predecessor, or none known if either knew none.
fn later(older: Picture, newer: Picture) -> Picture {
    match (older, newer) {
        (Picture::Raw(older), Picture::Raw(mut newer)) => {
            newer.damage = match (older.damage, newer.damage.take()) {
                (Some(mut before), Some(after)) => {
                    before.merge(after);
                    Some(before)
                }
                _ => None,
            };
            Picture::Raw(newer)
        }
        (_, newer) => newer,
    }
}

/// Who may control the source, and what everyone is told about it.
struct Control {
    /// The viewer whose input is passed on.
    holder: Option<u64>,
}

/// The modifier keys, by the bit [`keys::Key::modifier`] gives them, the
/// name a viewer reports them by and the key pressed for them here.
const MODIFIERS: [(u32, &str, &str); 4] = [
    (1, "Alt", "AltLeft"),
    (2, "Control", "ControlLeft"),
    (4, "Meta", "MetaLeft"),
    (8, "Shift", "ShiftLeft"),
];

/// The modifiers pressed on this side for the controlling viewer.
///
/// A key, mouse or text event may say which modifiers the viewer holds at that
/// moment (`"modifiers":["Control"]`); those not yet pressed here are pressed
/// first and those no longer held are let go. A shortcut then arrives as meant
/// even when the viewer never sent the modifier's own key: the window got the
/// focus with Ctrl already down, or a tool sent only the combined key.
#[derive(Default)]
struct Held(u32);

impl Held {
    /// Presses and lets go of modifiers until those in `wanted` are held,
    /// leaving alone those in `own`.
    fn reach(&mut self, source: &mut dyn Source, wanted: u32, own: u32) -> Result<()> {
        for (bit, name, code) in MODIFIERS {
            let on = wanted & bit != 0;
            if bit & own != 0 || on == (self.0 & bit != 0) {
                continue;
            }
            source.input(
                &json!({"type": "key", "action": if on { "down" } else { "up" },
                "key": name, "code": code}),
            )?;
            self.0 ^= bit;
        }
        Ok(())
    }

    /// Presses `modifier`+`code` alone (a paste key), then puts the
    /// modifiers back as the viewer held them. The keys go a moment apart:
    /// measured on Windows, a V sent right after its Ctrl reached Word as a
    /// typed "v" (a keyboard hook or input method in between), the same keys
    /// 50 ms apart pasted.
    fn chord(
        &mut self,
        source: &mut dyn Source,
        modifier: &str,
        key: &str,
        code: &str,
    ) -> Result<()> {
        const APART: Duration = Duration::from_millis(30);
        let before = self.0;
        let bit = MODIFIERS
            .iter()
            .find(|(_, name, _)| *name == modifier)
            .map_or(0, |(bit, _, _)| *bit);
        self.reach(source, bit, 0)?;
        std::thread::sleep(APART);
        let pressed = source
            .input(&json!({"type": "key", "action": "down", "key": key, "code": code}))
            .and_then(|()| {
                std::thread::sleep(APART);
                source.input(&json!({"type": "key", "action": "up", "key": key, "code": code}))
            });
        std::thread::sleep(APART);
        let back = self.reach(source, before, 0);
        pressed.and(back)
    }

    fn apply(&mut self, source: &mut dyn Source, event: &Value) -> Result<()> {
        // The modifier an event is itself the key of is pressed or let go by that event.
        let own = if event["type"] == "key" {
            keys::of(event).map_or(0, keys::Key::modifier)
        } else {
            0
        };
        if let Some(list) = event["modifiers"].as_array() {
            let wanted = list
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|name| MODIFIERS.iter().find(|(_, n, _)| *n == name))
                .fold(0, |bits, (bit, _, _)| bits | bit);
            self.reach(source, wanted, own)?;
        }
        source.input(event)?;
        if own != 0 {
            if event["action"] == "up" {
                self.0 &= !own;
            } else {
                self.0 |= own;
            }
        }
        Ok(())
    }
}

impl Control {
    fn tell(&self, viewers: &[Viewer], view_only: bool) {
        for viewer in viewers {
            viewer.outbox.text(&json!({"type": "control",
                "you": !view_only && self.holder == Some(viewer.id),
                "holder": self.holder.is_some(), "viewers": viewers.len()}));
        }
    }
}

/// Serves every viewer from one source until stopped: one capture feeds all
/// of them, each in its own mode, and one of them at a time controls it.
fn host(
    listener: TcpListener,
    token: &str,
    source: &mut dyn Source,
    config: &Config,
    stop: &AtomicBool,
) -> Result<()> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let (arrived, arrivals) = mpsc::channel::<Connection>();
    let mut viewers: Vec<Viewer> = Vec::new();
    let mut control = Control { holder: None };
    let mut held = Held::default();
    let mut next_id = 0u64;
    let mut rate = 0;
    let codecs: Vec<&str> = config.offered.iter().map(|c| c.name()).collect();
    // Every format both ways, where the source can and the viewer may.
    let transfers = source.transfers() && !config.no_clipboard && !config.view_only;
    let scratch = if transfers {
        Some(Arc::new(transfer::Scratch::create()?))
    } else {
        None
    };
    let clipboard = transfers.then(|| {
        json!({"paste": true, "copy": true, "files": config.limits.files > 0,
            "limits": config.limits.describe()})
    });
    // What the latest `clipboard` answer offers for download.
    let listing = downloads::Listing::default();
    let mut pastes = Pastes::default();
    let (press_requests, presses) = mpsc::channel::<mpsc::Sender<Result<()>>>();
    while !stop.load(Ordering::SeqCst) {
        source.check()?;
        // New connections are read on threads of their own.
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let (arrived, token) = (arrived.clone(), token.to_string());
                    let listing = listing.clone();
                    std::thread::spawn(move || match handshake(stream, &token, &listing) {
                        Ok(Some(connection)) => {
                            let _ = arrived.send(connection);
                        }
                        Ok(None) => {}
                        Err(error) => eprintln!("aad assist: {error}"),
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.to_string()),
            }
        }
        let mut changed = false;
        // Viewers that left; the controller's keys and buttons are let go.
        let (gone, staying): (Vec<_>, Vec<_>) = viewers.into_iter().partition(Viewer::gone);
        viewers = staying;
        for viewer in gone {
            if control.holder == Some(viewer.id) {
                source.release();
                held = Held::default();
                control.holder = None;
            }
            viewer.close();
            changed = true;
        }
        if control.holder.is_none() && !config.view_only {
            control.holder = viewers.first().map(|v| v.id);
        }
        while let Ok(Connection {
            mut stream,
            mut reader,
        }) = arrivals.try_recv()
        {
            if viewers.len() >= config.max_viewers {
                let refusal = json!({"type": "error", "message": format!("{} viewers are watching already (--max-viewers)", viewers.len())});
                std::thread::spawn(move || {
                    let _ = write_frame(&mut stream, 1, refusal.to_string().as_bytes());
                    let _ = write_frame(&mut stream, 8, &[]);
                    // Closed with what the viewer sent still unread, the
                    // connection would be reset and the refusal lost.
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    let _ = reader
                        .get_ref()
                        .set_read_timeout(Some(Duration::from_secs(2)));
                    let mut sink = [0u8; 4096];
                    while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
                });
                continue;
            }
            let (outbox, writer) = Outbox::start(stream.try_clone().map_err(|e| e.to_string())?);
            let (sender, inbox) = mpsc::channel::<Inbound>();
            let closed = Arc::new(AtomicBool::new(false));
            let controls = Arc::new(AtomicBool::new(false));
            {
                let (closed, outbox, mut reader) = (closed.clone(), outbox.clone(), reader);
                let (controls, scratch, limits) =
                    (controls.clone(), scratch.clone(), config.limits);
                // A paste's text comes whole in one message.
                let most = limits.text as u64 + 1024 * 1024;
                std::thread::spawn(move || {
                    let mut uploads = transfer::Uploads::default();
                    // Uploads are written here, so a large file never holds up the screen.
                    let upload = |outcome: transfer::Outcome| {
                        for reply in &outcome.replies {
                            outbox.text(reply);
                        }
                        outcome
                            .ready
                            .is_none_or(|ready| sender.send(Inbound::Paste(ready)).is_ok())
                    };
                    let mut incoming = Incoming::new(&mut reader, most);
                    while let Ok(Some((opcode, payload))) = incoming.next() {
                        let carry_on = match opcode {
                            1 => match serde_json::from_slice::<Value>(&payload) {
                                Ok(message) if message["type"] == "paste" => upload(match &scratch {
                                    Some(_) if !controls.load(Ordering::SeqCst) => {
                                        transfer::Outcome::refused(&message, "another viewer has control")
                                    }
                                    Some(scratch) => uploads.message(&message, &limits, scratch),
                                    None => transfer::Outcome::refused(
                                        &message,
                                        "this server takes no pastes (--no-clipboard, --view-only, or a source that cannot)",
                                    ),
                                }),
                                Ok(message) => sender.send(Inbound::Message(message)).is_ok(),
                                Err(_) => true,
                            },
                            2 if scratch.is_some() => upload(uploads.chunk(&payload)),
                            8 => break,
                            9 => {
                                outbox.control(10, payload);
                                true
                            }
                            _ => true,
                        };
                        if !carry_on {
                            break;
                        }
                    }
                    closed.store(true, Ordering::SeqCst);
                });
            }
            let pipeline = Pipeline::new(config, config.first());
            // The encoders chosen now: a failed one may have been replaced
            // since an earlier viewer connected.
            let video: serde_json::Map<String, Value> = config
                .probe
                .lock()
                .unwrap()
                .chosen
                .iter()
                .filter(|(codec, _)| config.offered.contains(codec))
                .map(|(codec, name)| (codec.name().to_string(), json!(name)))
                .collect();
            let mut ready = json!({"type": "ready", "source": source.name(), "os": std::env::consts::OS, "view_only": config.view_only,
                "frames": {"header": "aad-frame/1", "codec": config.offered[0].name(), "codecs": codecs},
                "mode": pipeline.mode.describe(), "video": video});
            if let Some(clipboard) = &clipboard {
                ready["clipboard"] = clipboard.clone();
            }
            outbox.text(&ready);
            next_id += 1;
            if control.holder.is_none() && !config.view_only {
                control.holder = Some(next_id);
            }
            viewers.push(Viewer {
                id: next_id,
                stream,
                outbox,
                writer: Some(writer),
                inbox,
                closed,
                controls,
                pipeline,
                started: Instant::now(),
                waiting: None,
                fresh: true,
            });
            changed = true;
        }
        for viewer in &viewers {
            let controls = !config.view_only && control.holder == Some(viewer.id);
            viewer.controls.store(controls, Ordering::SeqCst);
        }
        for viewer in &mut viewers {
            while let Ok(inbound) = viewer.inbox.try_recv() {
                let controls = !config.view_only && control.holder == Some(viewer.id);
                let event = match inbound {
                    Inbound::Message(event) => event,
                    Inbound::Paste(ready) if controls => {
                        pastes.queue.push_back((viewer.outbox.clone(), ready));
                        continue;
                    }
                    Inbound::Paste(ready) => {
                        viewer
                            .outbox
                            .text(&transfer::failed(&ready.id, "another viewer has control"));
                        continue;
                    }
                };
                match event["type"].as_str() {
                    Some("hello") => match event["accept"].as_array().map(|a| (choose(a, &config.offered), a)) {
                        None => {}
                        Some((Some(chosen), accept)) => {
                            let mode = Mode::of(chosen, accept, &config.offered);
                            viewer.pipeline.switch(mode);
                            viewer.outbox.text(&json!({"type": "mode", "mode": mode.describe()}));
                        }
                        Some((None, _)) => viewer.outbox.text(&json!({"type": "error",
                            "message": format!("no common codec; this server sends {}", codecs.join(", "))})),
                    },
                    Some("keyframe") => viewer.pipeline.keyframe(),
                    _ if config.view_only => {}
                    Some("take") => {
                        if !controls {
                            // Whatever the last controller held is let go first.
                            source.release();
                            held = Held::default();
                            control.holder = Some(viewer.id);
                            changed = true;
                        }
                    }
                    // Only the controlling viewer's input is passed on.
                    _ if !controls => {}
                    Some("release") => {
                        source.release();
                        held = Held::default();
                    }
                    Some("clipboard") if config.no_clipboard => viewer.outbox.text(&json!({"type": "error",
                        "message": "this server does not share its clipboard (--no-clipboard)"})),
                    Some("clipboard") => match if transfers {
                        source
                            .copied()
                            .map(|copied| listing.list(copied, &config.limits))
                    } else {
                        source.clipboard()
                    } {
                        Ok(clipboard) => viewer.outbox.text(&clipboard),
                        Err(error) => viewer.outbox.text(&json!({"type": "error", "message": error})),
                    },
                    _ => {
                        if let Err(error) = held.apply(source, &event) {
                            viewer.outbox.text(&json!({"type": "error", "message": error}));
                        }
                    }
                }
            }
        }
        // A paste's thread asks for the paste key once its formats are up.
        while let Ok(reply) = presses.try_recv() {
            let _ = reply.send(held.chord(source, PASTE_MODIFIER, "v", "KeyV"));
        }
        pastes.run(source, &press_requests, scratch.as_deref());
        if changed {
            control.tell(&viewers, config.view_only);
        }
        if viewers.is_empty() {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        // Captures come as often as the most demanding viewer asks.
        let fps = viewers
            .iter()
            .map(|v| config.fps(v.pipeline.mode))
            .max()
            .unwrap_or(5);
        if fps != rate {
            source.rate(fps);
            rate = fps;
        }
        if !config.hide_cursor {
            let fresh = viewers.iter().any(|v| v.fresh);
            if let Some(cursor) = source.cursor(fresh) {
                for viewer in &mut viewers {
                    viewer.outbox.text(&cursor);
                    viewer.fresh = false;
                }
            }
        }
        for viewer in &mut viewers {
            viewer.pipeline.tick();
            if viewer.ready() {
                if let Some(picture) = viewer.waiting.take() {
                    if let Err(error) = viewer.pipeline.feed(picture) {
                        if viewer.pipeline.fail(&error, &viewer.outbox).is_err() {
                            viewer.closed.store(true, Ordering::SeqCst);
                        }
                    }
                }
            }
        }
        // A viewer that just came, or switched mode, needs the screen even
        // while it stays the same.
        if viewers
            .iter()
            .any(|v| v.pipeline.empty() && v.waiting.is_none())
        {
            source.refresh();
        }
        if viewers.iter().any(Viewer::ready) {
            // One kind of picture for everyone, or raw pixels when they differ.
            let wants: Vec<Want> = viewers.iter().map(|v| v.pipeline.want()).collect();
            let want = if wants.iter().all(|w| *w == wants[0]) {
                wants[0]
            } else {
                Want::Raw
            };
            if let Some(picture) = source.capture(want)? {
                let last = viewers.len() - 1;
                let mut picture = Some(picture);
                for (index, viewer) in viewers.iter_mut().enumerate() {
                    let copy = if index == last {
                        picture.take()
                    } else {
                        picture.clone()
                    };
                    if let Some(copy) = copy {
                        if let Err(error) = viewer.offer(copy) {
                            if viewer.pipeline.fail(&error, &viewer.outbox).is_err() {
                                viewer.closed.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                }
            }
        }
        for viewer in &mut viewers {
            loop {
                match viewer.pipeline.poll() {
                    Ok(Some(Output::Text(message))) => viewer.outbox.text(&message),
                    Ok(Some(Output::Frame(frame))) => {
                        let at = viewer.started.elapsed().as_millis() as u64;
                        viewer.outbox.frame(encode(&frame, at));
                    }
                    Ok(None) => break,
                    Err(error) => {
                        if viewer.pipeline.fail(&error, &viewer.outbox).is_err() {
                            viewer.closed.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    if control.holder.is_some() {
        source.release();
    }
    // The clipboard is put back before the scratch folder goes.
    drop(press_requests);
    drop(presses);
    pastes.finish();
    for viewer in viewers {
        viewer.close();
    }
    Ok(())
}

/// What a viewer's reading thread passes to the host.
enum Inbound {
    Message(Value),
    /// A paste whose content is all in.
    Paste(transfer::Ready),
}

/// The key held with V to paste here.
const PASTE_MODIFIER: &str = if cfg!(target_os = "macos") {
    "Meta"
} else {
    "Control"
};

/// Pastes waiting their turn and the one under way: the clipboard is one,
/// so they go one at a time.
#[derive(Default)]
struct Pastes {
    queue: VecDeque<(Outbox, transfer::Ready)>,
    running: Option<Running>,
}

/// The paste under way: where to answer, its id, its thread, and the plain
/// text to type if the clipboard does not carry it.
struct Running {
    outbox: Outbox,
    id: String,
    thread: Pasting,
    fallback: Option<String>,
}

impl Pastes {
    /// Tells the viewer about a paste that ended and starts the next.
    fn run(
        &mut self,
        source: &mut dyn Source,
        press_requests: &mpsc::Sender<mpsc::Sender<Result<()>>>,
        scratch: Option<&transfer::Scratch>,
    ) {
        if self
            .running
            .as_ref()
            .is_some_and(|running| running.thread.is_finished())
        {
            if let Some(running) = self.running.take() {
                let result = running
                    .thread
                    .join()
                    .unwrap_or_else(|_| Err("the paste failed unexpectedly".into()));
                let answer = finish_paste(source, &running.id, result, running.fallback.as_deref());
                running.outbox.text(&answer);
            }
        }
        if self.running.is_some() {
            return;
        }
        let Some((outbox, ready)) = self.queue.pop_front() else {
            return;
        };
        if let Some(scratch) = scratch {
            scratch.forget_older(Duration::from_secs(3600));
        }
        let requests = press_requests.clone();
        let press: Press = Box::new(move || {
            let (reply, answer) = mpsc::channel();
            requests
                .send(reply)
                .map_err(|_| "the server is stopping".to_string())?;
            answer
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| "the paste key was not pressed".to_string())?
        });
        let fallback = ready
            .clip
            .text
            .clone()
            .filter(|text| text.len() <= MOST_TYPED);
        match source.paste(ready.clip, press) {
            Started::Done(result) => {
                let answer = finish_paste(source, &ready.id, result, fallback.as_deref());
                outbox.text(&answer);
            }
            Started::Thread(thread) => {
                self.running = Some(Running {
                    outbox,
                    id: ready.id,
                    thread,
                    fallback,
                });
            }
        }
    }

    /// Waits for the paste under way, so the clipboard is put back.
    fn finish(&mut self) {
        if let Some(running) = self.running.take() {
            let _ = running.thread.join();
        }
    }
}

/// Why a paste did not go through, for the viewer: a code and an English
/// message.
fn not_pasted(report: &Value) -> (&'static str, &'static str) {
    match report["reason"].as_str() {
        Some("contended") => (
            "contended",
            "another program kept taking the clipboard (a clipboard manager or remote-desktop clipboard sync), so nothing was pasted",
        ),
        Some("lost") => (
            "lost",
            "another program took the clipboard before the program in front read it",
        ),
        Some("reader_refused") => ("reader_refused", "could not verify that the image reader belongs to the focused window"),
        _ => (
            "not_asked",
            "the program in front did not ask for the paste (is a text field or folder focused?)",
        ),
    }
}

/// The most text typed when the clipboard did not work; typing more would
/// hold up everything else for long.
const MOST_TYPED: usize = 64 * 1024;

/// Types `text` in pieces the text input takes.
fn type_text(source: &mut dyn Source, text: &str) -> Result<()> {
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.len().min(4096);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        source.input(&json!({"type": "text", "text": &rest[..end]}))?;
        rest = &rest[end..];
    }
    Ok(())
}

/// The viewer's answer about a paste that ended; plain text the clipboard
/// could not carry is typed (`fallback`).
fn finish_paste(
    source: &mut dyn Source,
    id: &str,
    result: Result<Value>,
    fallback: Option<&str>,
) -> Value {
    let mut answer = typed_or_pasted(source, id, result.as_ref(), fallback)
        .unwrap_or_else(|| pasted(id, result.clone()));
    // What the platform saw (who asked for the clipboard, who took it away),
    // so a failure on a real desktop can be told apart.
    if let Ok(report) = &result {
        let detail: serde_json::Map<String, Value> = ["takers", "asked", "takes", "saved_ms"]
            .into_iter()
            .filter_map(|key| {
                report
                    .get(key)
                    .map(|value| (key.to_string(), value.clone()))
            })
            .collect();
        if !detail.is_empty() {
            answer["detail"] = Value::Object(detail);
        }
    }
    answer
}

/// The answer when the clipboard did not carry plain text and it was typed
/// instead (or typing it failed); `None` when there was nothing to type.
fn typed_or_pasted(
    source: &mut dyn Source,
    id: &str,
    result: std::result::Result<&Value, &String>,
    fallback: Option<&str>,
) -> Option<Value> {
    if let (Ok(report), Some(text)) = (result, fallback) {
        if report["pasted"] == false && report["type_instead"] == true {
            let (code, message) = not_pasted(report);
            return Some(match type_text(source, text) {
                Ok(()) => json!({"type": "paste", "id": id, "state": "pasted",
                    "formats": ["text"], "typed": true, "code": code}),
                Err(error) => transfer::failed_because(
                    id,
                    code,
                    format!("{message}; typing it failed: {error}"),
                ),
            });
        }
    }
    None
}

/// The viewer's answer about a paste that ended.
fn pasted(id: &str, result: Result<Value>) -> Value {
    match result {
        Ok(report) if report["pasted"] == false => {
            let (code, message) = not_pasted(&report);
            transfer::failed_because(id, code, message)
        }
        Ok(report) => {
            let mut message = json!({"type": "paste", "id": id, "state": "pasted"});
            if let Some(formats) = report.get("formats") {
                message["formats"] = formats.clone();
            }
            message
        }
        Err(error) => transfer::failed(id, error),
    }
}

enum Output {
    Text(Value),
    Frame(Frame),
}

/// How frames are made for one viewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Whole pictures in this codec.
    Picture(Codec),
    /// Every change as video.
    Video(Codec),
    /// Only the changed regions, as patches.
    Tiles,
    /// Patches for small changes, this video codec for large or rapid ones,
    /// and patches again, sharp, for what video drew once the screen settles.
    Adaptive(Codec),
}

impl Mode {
    /// The video codec this mode encodes with, if any.
    fn video_codec(self) -> Option<Codec> {
        match self {
            Mode::Video(codec) | Mode::Adaptive(codec) => Some(codec),
            Mode::Picture(_) | Mode::Tiles => None,
        }
    }

    /// The mode for a codec the viewer chose: tiles become adaptive when the
    /// viewer also takes a video codec this server offers.
    fn of(chosen: Codec, accept: &[Value], offered: &[Codec]) -> Mode {
        match chosen {
            Codec::Tiles => accept
                .iter()
                .find_map(|wanted| {
                    offered
                        .iter()
                        .copied()
                        .find(|c| c.is_video() && wanted == c.name())
                })
                .map_or(Mode::Tiles, Mode::Adaptive),
            c if c.is_video() => Mode::Video(c),
            c => Mode::Picture(c),
        }
    }

    fn describe(self) -> Value {
        match self {
            Mode::Picture(c) | Mode::Video(c) => json!({"codec": c.name()}),
            Mode::Tiles => json!({"codec": "tiles"}),
            Mode::Adaptive(c) => json!({"codec": "tiles", "video": c.name()}),
        }
    }
}

/// How long the screen must stay still before what video drew is sent
/// again as patches.
const SETTLE: Duration = Duration::from_millis(400);

/// Which stage the next frame comes from, so frames leave in the order their
/// pictures went in even when the two stages finish out of order.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    Tiles,
    Video,
}

/// Turns captures into frames for the viewer's mode, sending only what
/// changed.
struct Pipeline<'a> {
    config: &'a Config,
    mode: Mode,
    pictures: Option<Pictures>,
    tiles: Option<tiles::Tiles>,
    video: Option<video::Encoder>,
    /// The last raw picture sent on: what the next is compared with, and what
    /// a new stream starts from.
    last: Option<Raw>,
    last_sent: Instant,
    /// The last picture that arrived encoded, to send again on request.
    last_frame: Option<Frame>,
    /// A new video stream has not been announced yet.
    announce: bool,
    /// Adaptive: regions last drawn by video, to send again sharp.
    blurred: Option<damage::Mask>,
    /// Adaptive: when large changes happened in the last second.
    changes: VecDeque<Instant>,
    /// Adaptive: the stages frames are awaited from, oldest first.
    order: VecDeque<Next>,
    /// The screen at the size pictures and video are sent at, kept up to date
    /// from each change.
    scaled: scale::Downscale,
    /// Adaptive: where each video frame in flight changed the screen.
    regions: VecDeque<Vec<damage::Rect>>,
    out: VecDeque<Output>,
}

impl<'a> Pipeline<'a> {
    fn new(config: &'a Config, mode: Mode) -> Self {
        Self {
            config,
            mode,
            pictures: None,
            tiles: None,
            video: None,
            last: None,
            last_sent: Instant::now(),
            last_frame: None,
            announce: false,
            blurred: None,
            changes: VecDeque::new(),
            order: VecDeque::new(),
            scaled: scale::Downscale::default(),
            regions: VecDeque::new(),
            out: VecDeque::new(),
        }
    }

    /// Nothing to show yet: no picture has come since it started or switched.
    fn empty(&self) -> bool {
        self.last.is_none() && self.last_frame.is_none()
    }

    fn want(&self) -> Want {
        match self.mode {
            Mode::Picture(codec) => Want::Picture(codec),
            _ => Want::Raw,
        }
    }

    fn busy(&self) -> bool {
        self.pictures.as_ref().is_some_and(Pictures::busy)
            || self.tiles.as_ref().is_some_and(tiles::Tiles::busy)
            || self.video.as_ref().is_some_and(video::Encoder::busy)
            // Adaptive: one picture at a time, so patches never land under
            // a video frame of an older screen.
            || (matches!(self.mode, Mode::Adaptive(_))
                && self.video.as_ref().is_some_and(video::Encoder::in_flight))
    }

    fn switch(&mut self, mode: Mode) {
        if mode != self.mode {
            self.mode = mode;
            self.pictures = None;
            self.tiles = None;
            self.video = None;
            self.blurred = None;
            self.order.clear();
            self.regions.clear();
            self.scaled = scale::Downscale::default();
            self.last_frame = None;
            self.restart();
        }
    }

    /// The current screen again, from a keyframe.
    fn keyframe(&mut self) {
        self.video = None;
        self.order.retain(|next| *next != Next::Video);
        self.regions.clear();
        if let Some(frame) = self.last_frame.clone() {
            self.out.push_back(Output::Frame(frame));
        }
        self.restart();
    }

    /// Sends the last raw picture again, whole.
    fn restart(&mut self) {
        if let Some(raw) = self.last.clone() {
            if let Err(error) = self.send(raw, None) {
                self.out
                    .push_back(Output::Text(json!({"type": "error", "message": error})));
            }
        }
    }

    fn feed(&mut self, picture: Picture) -> Result<()> {
        match picture {
            Picture::Encoded(frame) => {
                self.last_frame = Some(frame.clone());
                self.out.push_back(Output::Frame(frame));
                Ok(())
            }
            Picture::Raw(raw) => self.raw(raw),
        }
    }

    fn raw(&mut self, raw: Raw) -> Result<()> {
        let damage = match &self.last {
            Some(last)
                if (last.width, last.height, last.format)
                    == (raw.width, raw.height, raw.format) =>
            {
                Some(match &raw.damage {
                    Some(damage) => {
                        damage::refine(&last.pixels, &raw.pixels, raw.width, raw.height, damage)
                    }
                    None => damage::Damage {
                        moves: Vec::new(),
                        dirty: damage::diff(&last.pixels, &raw.pixels, raw.width, raw.height)
                            .rects(),
                    },
                })
            }
            _ => None,
        };
        if damage.as_ref().is_some_and(damage::Damage::is_empty) {
            // Pictures are repeated now and then for a viewer that missed one.
            if matches!(self.mode, Mode::Picture(_)) && self.last_sent.elapsed() >= RESEND {
                return self.send(raw, None);
            }
            return Ok(());
        }
        self.send(raw, damage)
    }

    /// Sends a picture on; `damage` is what changed since the last one, or
    /// `None` for a whole new picture.
    fn send(&mut self, raw: Raw, damage: Option<damage::Damage>) -> Result<()> {
        self.last = Some(raw.clone());
        self.last_sent = Instant::now();
        let (max_width, max_height) = (self.config.max_width, self.config.max_height);
        match self.mode {
            Mode::Picture(codec) => {
                let size = fit(raw.width, raw.height, max_width, max_height);
                let raw = self.scaled(raw, damage.as_ref(), size);
                if !self.pictures.as_ref().is_some_and(|p| p.codec == codec) {
                    self.pictures = Some(Pictures::start(codec, self.config));
                }
                if let Some(pictures) = &self.pictures {
                    pictures.push(raw);
                }
            }
            Mode::Video(codec) => {
                let size = video::output_size(raw.width, raw.height, max_width, max_height);
                let raw = self.scaled(raw, damage.as_ref(), size);
                self.video(codec, &raw)?;
            }
            Mode::Tiles => self.tiles(raw, damage),
            Mode::Adaptive(codec) => {
                // Kept up to date through tiles too, for when video takes over.
                let small = video::output_size(raw.width, raw.height, max_width, max_height);
                let small = self.scaled(raw.clone(), damage.as_ref(), small);
                let Some(damage) = damage else {
                    self.blurred = None;
                    self.tiles(raw, None);
                    return Ok(());
                };
                let size = (raw.width, raw.height);
                // Moves cost nothing as patches when the picture is not scaled.
                let unscaled = video::output_size(
                    size.0,
                    size.1,
                    self.config.max_width,
                    self.config.max_height,
                ) == size;
                let counted = if unscaled {
                    damage::Damage {
                        moves: Vec::new(),
                        dirty: damage.dirty.clone(),
                    }
                } else {
                    damage.clone()
                };
                let share = damage::Mask::of(&counted, size.0, size.1).share();
                let now = Instant::now();
                if share >= 0.01 {
                    self.changes.push_back(now);
                }
                while self
                    .changes
                    .front()
                    .is_some_and(|at| now - *at > Duration::from_secs(1))
                {
                    self.changes.pop_front();
                }
                let motion = share * 100.0 >= f64::from(self.config.video_area)
                    || (share >= 0.01 && self.changes.len() >= self.config.video_rate as usize);
                if motion {
                    // Only the changed part of the decoded frame is drawn.
                    let scale = (
                        f64::from(small.width) / f64::from(size.0),
                        f64::from(small.height) / f64::from(size.1),
                    );
                    let regions = damage::Mask::of(&damage, size.0, size.1)
                        .rects()
                        .into_iter()
                        .filter_map(|r| r.scale(scale).clip(small.width, small.height))
                        .collect();
                    self.video(codec, &small)?;
                    self.regions.push_back(regions);
                    let mask = damage::Mask::of(&damage, size.0, size.1);
                    match &mut self.blurred {
                        Some(blurred) => blurred.union(&mask),
                        None => self.blurred = Some(mask),
                    }
                } else {
                    let mut damage = damage;
                    if let Some(blurred) = self.blurred.take() {
                        damage.dirty.extend(blurred.rects());
                    }
                    self.tiles(raw, Some(damage));
                }
            }
        }
        Ok(())
    }

    /// The picture at `size`, rescaling only what `damage` covers.
    fn scaled(&mut self, raw: Raw, damage: Option<&damage::Damage>, size: (u32, u32)) -> Raw {
        if size == (raw.width, raw.height) {
            raw
        } else {
            self.scaled.apply(&raw, damage, size)
        }
    }

    fn tiles(&mut self, raw: Raw, damage: Option<damage::Damage>) {
        let config = self.config;
        let adaptive = matches!(self.mode, Mode::Adaptive(_));
        let tiles = self.tiles.get_or_insert_with(|| {
            tiles::Tiles::start(
                config.quality,
                (config.max_width, config.max_height),
                adaptive,
            )
        });
        let full = damage.is_none();
        tiles.push(raw, damage.unwrap_or_default(), full);
        if matches!(self.mode, Mode::Adaptive(_)) {
            self.order.push_back(Next::Tiles);
        }
    }

    fn video(&mut self, codec: Codec, raw: &Raw) -> Result<()> {
        let shape = (raw.width, raw.height, raw.format);
        if !self
            .video
            .as_ref()
            .is_some_and(|encoder| encoder.input == shape)
        {
            // A new size or a first picture: a new stream, from a keyframe.
            self.video = None;
            self.order.retain(|next| *next != Next::Video);
            self.regions.clear();
            let ffmpeg = self.config.ffmpeg().ok_or("no ffmpeg")?;
            let name = self
                .config
                .encoder(codec)
                .ok_or_else(|| format!("no {} encoder", codec.name()))?;
            self.video = Some(video::Encoder::start(
                &ffmpeg,
                &name,
                &self.config.video,
                raw.width,
                raw.height,
                raw.format,
            )?);
            self.announce = true;
        }
        if let Some(encoder) = &mut self.video {
            encoder.push(raw.pixels.clone());
        }
        if matches!(self.mode, Mode::Adaptive(_)) {
            self.order.push_back(Next::Video);
        }
        Ok(())
    }

    /// Adaptive: once the screen settles, what video drew is sent again as
    /// sharp patches.
    fn tick(&mut self) {
        if matches!(self.mode, Mode::Adaptive(_))
            && self.blurred.is_some()
            && self.last_sent.elapsed() >= SETTLE
            && !self.busy()
        {
            if let (Some(raw), Some(blurred)) = (self.last.clone(), self.blurred.take()) {
                let dirty = blurred.rects();
                self.tiles(
                    raw,
                    Some(damage::Damage {
                        moves: Vec::new(),
                        dirty,
                    }),
                );
            }
        }
    }

    fn poll(&mut self) -> Result<Option<Output>> {
        if let Some(output) = self.out.pop_front() {
            return Ok(Some(output));
        }
        if let Some(pictures) = &self.pictures {
            if let Some(frame) = pictures.poll()? {
                return Ok(Some(Output::Frame(frame)));
            }
        }
        let adaptive = matches!(self.mode, Mode::Adaptive(_));
        let next = self.order.front().copied();
        if !adaptive || next == Some(Next::Tiles) {
            if let Some(tiles) = &self.tiles {
                if let Some(frame) = tiles.poll()? {
                    self.order.pop_front();
                    return Ok(Some(Output::Frame(frame)));
                }
            }
        }
        if !adaptive || next == Some(Next::Video) {
            if let Some(encoder) = &mut self.video {
                if let Some(packet) = encoder.poll()? {
                    self.order.pop_front();
                    let frame = Frame {
                        codec: encoder.codec,
                        keyframe: packet.key,
                        data: packet.data,
                        width: encoder.width,
                        height: encoder.height,
                        regions: if adaptive {
                            self.regions.pop_front()
                        } else {
                            None
                        },
                    };
                    if self.announce {
                        self.announce = false;
                        self.out.push_back(Output::Frame(frame));
                        return Ok(Some(Output::Text(json!({"type": "stream",
                            "codec": encoder.codec.name(), "webcodecs": packet.webcodecs,
                            "encoder": encoder.name, "width": encoder.width, "height": encoder.height}))));
                    }
                    return Ok(Some(Output::Frame(frame)));
                }
                // An encoder that dropped a picture is not waited for.
                if adaptive && !encoder.in_flight() && !encoder.busy() {
                    self.order.pop_front();
                    self.regions.pop_front();
                }
            } else if adaptive {
                self.order.pop_front();
            }
        }
        Ok(None)
    }

    /// A video encoder failed: forget the cached probe, try the same codec's
    /// next encoder, and only when none is left go on without video if the
    /// viewer can.
    fn fail(&mut self, error: &str, outbox: &Outbox) -> Result<()> {
        if let Some(codec) = self.mode.video_codec() {
            video::invalidate(self.config.cache.as_deref());
            let failed = self
                .video
                .as_ref()
                .map(|encoder| encoder.name.clone())
                .or_else(|| self.config.encoder(codec));
            if let Some(failed) = failed {
                if let Some(name) = self.config.retry(codec, &failed, error) {
                    self.video = None;
                    self.order.retain(|next| *next != Next::Video);
                    self.regions.clear();
                    outbox.text(&json!({"type": "error",
                        "message": format!("{error}; trying {name} instead")}));
                    self.restart();
                    return Ok(());
                }
            }
        }
        let fallback = match self.mode {
            Mode::Adaptive(_) => Some(Mode::Tiles),
            Mode::Video(_) => self
                .config
                .offered
                .iter()
                .copied()
                .find(|c| !c.is_video())
                .map(|c| Mode::of(c, &[], &self.config.offered)),
            _ => None,
        };
        let message = match fallback {
            Some(mode) => format!(
                "{error}; sending {} instead",
                mode.describe()["codec"].as_str().unwrap_or("pictures")
            ),
            None => error.to_string(),
        };
        outbox.text(&json!({"type": "error", "message": message}));
        let Some(mode) = fallback else {
            return Err(error.to_string());
        };
        self.video = None;
        self.switch(mode);
        outbox.text(&json!({"type": "mode", "mode": mode.describe()}));
        Ok(())
    }
}

#[derive(Default)]
struct PictureSlot {
    next: Option<Raw>,
    working: bool,
    closed: bool,
}

/// Encodes raw pictures as WebP or JPEG on its own thread.
struct Pictures {
    codec: Codec,
    slot: Arc<(Mutex<PictureSlot>, Condvar)>,
    frames: mpsc::Receiver<Result<Frame>>,
}

impl Pictures {
    fn start(codec: Codec, config: &Config) -> Self {
        let slot = Arc::new((Mutex::new(PictureSlot::default()), Condvar::new()));
        let (sender, frames) = mpsc::channel();
        let (quality, max) = (config.quality, (config.max_width, config.max_height));
        {
            let slot = slot.clone();
            std::thread::spawn(move || {
                let (lock, wake) = &*slot;
                loop {
                    let raw = {
                        let mut state = lock.lock().unwrap();
                        loop {
                            if state.closed {
                                return;
                            }
                            if let Some(raw) = state.next.take() {
                                state.working = true;
                                break raw;
                            }
                            state = wake.wait(state).unwrap();
                        }
                    };
                    let frame = picture(&raw, codec, quality, max);
                    let sent = sender.send(frame);
                    lock.lock().unwrap().working = false;
                    if sent.is_err() {
                        return;
                    }
                }
            });
        }
        Self {
            codec,
            slot,
            frames,
        }
    }

    fn push(&self, raw: Raw) {
        let (lock, wake) = &*self.slot;
        lock.lock().unwrap().next = Some(raw);
        wake.notify_one();
    }

    fn busy(&self) -> bool {
        let state = self.slot.0.lock().unwrap();
        state.next.is_some() || state.working
    }

    fn poll(&self) -> Result<Option<Frame>> {
        match self.frames.try_recv() {
            Ok(frame) => frame.map(Some),
            Err(_) => Ok(None),
        }
    }
}

impl Drop for Pictures {
    fn drop(&mut self) {
        let (lock, wake) = &*self.slot;
        lock.lock().unwrap().closed = true;
        wake.notify_one();
    }
}

/// The largest size within the limits that keeps the aspect ratio.
fn fit(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let mut scale: f64 = 1.0;
    if max_width > 0 && width > max_width {
        scale = scale.min(f64::from(max_width) / f64::from(width));
    }
    if max_height > 0 && height > max_height {
        scale = scale.min(f64::from(max_height) / f64::from(height));
    }
    let side = |v: u32| ((f64::from(v) * scale).round() as u32).max(1);
    (side(width), side(height))
}

/// One raw picture as a whole WebP or JPEG.
fn picture(
    raw: &Raw,
    codec: Codec,
    quality: u8,
    (max_width, max_height): (u32, u32),
) -> Result<Frame> {
    let (r, b) = match raw.format {
        PixelFormat::Bgra => (2, 0),
        PixelFormat::Rgba => (0, 2),
    };
    let rgb: Vec<u8> = raw
        .pixels
        .chunks_exact(4)
        .flat_map(|p| [p[r], p[1], p[b]])
        .collect();
    let image = image::RgbImage::from_raw(raw.width, raw.height, rgb).ok_or("bad screen buffer")?;
    let (width, height) = fit(raw.width, raw.height, max_width, max_height);
    let image = if (width, height) == (raw.width, raw.height) {
        image
    } else {
        image::imageops::thumbnail(&image, width, height)
    };
    let data = match codec {
        Codec::Webp => webp::Encoder::from_rgb(image.as_raw(), image.width(), image.height())
            .encode(f32::from(quality))
            .to_vec(),
        Codec::Jpeg => {
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality)
                .encode_image(&image)
                .map_err(|e| e.to_string())?;
            jpeg
        }
        _ => return Err(format!("{} is not a picture codec", codec.name())),
    };
    Ok(Frame {
        codec,
        keyframe: true,
        data,
        width: image.width(),
        height: image.height(),
        regions: None,
    })
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The viewer's messages, each whole: a browser sends a large one (a piece
/// of an uploaded file) as fragments, which are joined here. Control frames
/// (ping, close) may come between fragments and are passed on at once.
struct Incoming<R> {
    reader: R,
    /// The largest message taken.
    most: u64,
    /// A message whose last fragment has not come yet.
    partial: Option<(u8, Vec<u8>)>,
}

impl<R: Read> Incoming<R> {
    fn new(reader: R, most: u64) -> Self {
        Self {
            reader,
            most,
            partial: None,
        }
    }

    /// The next message, `None` at end of stream.
    fn next(&mut self) -> std::io::Result<Option<(u8, Vec<u8>)>> {
        loop {
            let Some((fin, opcode, payload)) = read_frame(&mut self.reader, self.most)? else {
                return Ok(None);
            };
            if opcode >= 8 {
                return Ok(Some((opcode, payload)));
            }
            let (kind, mut data) = match (opcode, self.partial.take()) {
                (0, Some(partial)) => partial,
                // A continuation of nothing.
                (0, None) => continue,
                (kind, _) => (kind, Vec::new()),
            };
            if (data.len() + payload.len()) as u64 > self.most {
                return Err(std::io::Error::other("viewer message too large"));
            }
            if data.is_empty() {
                data = payload;
            } else {
                data.extend_from_slice(&payload);
            }
            if fin {
                return Ok(Some((kind, data)));
            }
            self.partial = Some((kind, data));
        }
    }
}

/// One frame from the viewer, unmasked: whether it ends its message, its
/// opcode and payload. `None` at end of stream.
fn read_frame(reader: &mut impl Read, most: u64) -> std::io::Result<Option<(bool, u8, Vec<u8>)>> {
    let mut head = [0u8; 2];
    if reader.read_exact(&mut head).is_err() {
        return Ok(None);
    }
    let fin = head[0] & 0x80 != 0;
    let opcode = head[0] & 0x0f;
    let masked = head[1] & 0x80 != 0;
    let mut length = u64::from(head[1] & 0x7f);
    if length == 126 {
        let mut ext = [0u8; 2];
        reader.read_exact(&mut ext)?;
        length = u64::from(u16::from_be_bytes(ext));
    } else if length == 127 {
        let mut ext = [0u8; 8];
        reader.read_exact(&mut ext)?;
        length = u64::from_be_bytes(ext);
    }
    if length > most {
        return Err(std::io::Error::other("viewer message too large"));
    }
    let mut mask = [0u8; 4];
    if masked {
        reader.read_exact(&mut mask)?;
    }
    let mut payload = vec![0u8; length as usize];
    reader.read_exact(&mut payload)?;
    if masked {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    Ok(Some((fin, opcode, payload)))
}

fn write_frame(writer: &mut impl Write, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut head = vec![0x80 | opcode];
    match payload.len() {
        n if n < 126 => head.push(n as u8),
        n if n <= 0xffff => {
            head.push(126);
            head.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            head.push(127);
            head.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    writer.write_all(&head)?;
    writer.write_all(payload)?;
    writer.flush()
}

fn fraction(event: &Value, key: &str) -> Result<f64> {
    event[key]
        .as_f64()
        .filter(|v| (0.0..=1.0).contains(v))
        .ok_or_else(|| format!("{key} must be a fraction from 0 to 1"))
}

mod browser {
    use super::{
        fraction, keys, page_clip, unknown, Clip, Codec, Copied, Frame, Pace, Picture, PixelFormat,
        Press, Raw, Result, Source, Started, Want,
    };
    use aad_browser::cdp::Client;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// One page. Chrome's screencast pushes a frame whenever the page paints,
    /// as JPEG or PNG: JPEG is sent as it is, PNG is decoded for a video
    /// encoder. Screencast offers no WebP, so WebP pictures are taken with
    /// captureScreenshot at the paced rate instead.
    pub struct Page {
        client: Client,
        page: String,
        pace: Pace,
        quality: u8,
        max: (u32, u32),
        /// The format the screencast is running in.
        screencast: Option<&'static str>,
        /// The newest screencast frame not yet passed on.
        pending: Option<Value>,
        /// The page's size in CSS pixels.
        size: (f64, f64),
        buttons: u32,
        modifiers: u32,
        /// Where the pointer last was, in CSS pixels.
        pointer: (f64, f64),
        /// The key-up event for each key held down.
        held: Vec<Value>,
        /// The last picture captured, for a viewer that arrives while the
        /// page stays the same, and whether one is wanted.
        last: Option<(Want, Picture)>,
        refresh: bool,
    }

    fn cdp(e: aad_browser::cdp::CdpError) -> String {
        e.to_string()
    }

    fn decode(data: &Value) -> Result<Vec<u8>> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(data.as_str().unwrap_or_default())
            .map_err(|e| format!("bad picture from the browser: {e}"))
    }

    impl Page {
        pub fn start(
            port: u16,
            page: Option<&str>,
            fps: u32,
            quality: u8,
            max: (u32, u32),
        ) -> Result<Self> {
            let targets = Client::list_targets(port).map_err(cdp)?;
            let target = targets
                .iter()
                .filter(|t| t.kind == "page")
                .find(|t| page.is_none_or(|id| t.id == id))
                .ok_or("no such page in that browser")?;
            let mut client = Client::attach(target).map_err(cdp)?;
            client.set_deadline(Instant::now() + Duration::from_secs(5));
            client.command("Page.enable", json!({})).map_err(cdp)?;
            Ok(Self {
                client,
                page: target.id.clone(),
                pace: Pace::new(fps),
                quality,
                max,
                screencast: None,
                pending: None,
                size: (0.0, 0.0),
                buttons: 0,
                modifiers: 0,
                pointer: (0.0, 0.0),
                held: Vec::new(),
                last: None,
                refresh: false,
            })
        }

        fn call(&mut self, method: &str, params: Value) -> Result<Value> {
            self.client
                .set_deadline(Instant::now() + Duration::from_secs(3));
            self.client.command(method, params).map_err(cdp)
        }

        fn command(&mut self, method: &str, params: Value) -> Result<()> {
            self.call(method, params).map(|_| ())
        }

        /// A call that may carry a lot (a pasted file) or wait on the page.
        fn long_call(&mut self, method: &str, params: Value) -> Result<Value> {
            self.client
                .set_deadline(Instant::now() + Duration::from_secs(30));
            self.client.command(method, params).map_err(cdp)
        }

        fn screencast(&mut self, format: Option<&'static str>) -> Result<()> {
            if format != self.screencast {
                if self.screencast.is_some() {
                    self.command("Page.stopScreencast", json!({}))?;
                    self.pending = None;
                }
                if let Some(format) = format {
                    let mut params = json!({"format": format, "everyNthFrame": 1});
                    if format == "jpeg" {
                        params["quality"] = json!(self.quality);
                    }
                    if self.max.0 > 0 {
                        params["maxWidth"] = json!(self.max.0);
                    }
                    if self.max.1 > 0 {
                        params["maxHeight"] = json!(self.max.1);
                    }
                    self.command("Page.startScreencast", params)?;
                }
                self.screencast = format;
                self.pace.reset();
            }
            Ok(())
        }

        /// The newest painted frame, at most once per paced interval; a frame
        /// that arrives early waits rather than being lost.
        fn screencast_frame(&mut self) -> Result<Option<Vec<u8>>> {
            let batch = self.client.drain_events();
            if let Some(failure) = batch.failure {
                return Err(format!("the page went away: {failure}"));
            }
            for event in batch.events {
                if event["method"] != "Page.screencastFrame" {
                    continue;
                }
                let params = &event["params"];
                // Unacknowledged frames stop the stream.
                let _ = self.command(
                    "Page.screencastFrameAck",
                    json!({"sessionId": params["sessionId"]}),
                );
                self.pending = Some(params.clone());
            }
            if self.pending.is_none() || !self.pace.due() {
                return Ok(None);
            }
            let params = self.pending.take().unwrap_or_default();
            let metadata = &params["metadata"];
            self.size = (
                metadata["deviceWidth"].as_f64().unwrap_or(0.0),
                metadata["deviceHeight"].as_f64().unwrap_or(0.0),
            );
            decode(&params["data"]).map(Some)
        }

        fn screenshot(&mut self) -> Result<Option<Frame>> {
            // Events still arrive and would pile up unread.
            if let Some(failure) = self.client.drain_events().failure {
                return Err(format!("the page went away: {failure}"));
            }
            if !self.pace.due() {
                return Ok(None);
            }
            let metrics = self.call("Page.getLayoutMetrics", json!({}))?;
            let viewport = &metrics["cssVisualViewport"];
            self.size = (
                viewport["clientWidth"].as_f64().unwrap_or(0.0),
                viewport["clientHeight"].as_f64().unwrap_or(0.0),
            );
            let quality = self.quality;
            let shot = self.call(
                "Page.captureScreenshot",
                json!({"format": "webp", "quality": quality, "optimizeForSpeed": true}),
            )?;
            let data = decode(&shot["data"])?;
            if !self.pace.changed(&data) {
                return Ok(None);
            }
            let (width, height) =
                picture_size(&data).unwrap_or((self.size.0 as u32, self.size.1 as u32));
            Ok(Some(Frame {
                codec: Codec::Webp,
                keyframe: true,
                data,
                width,
                height,
                regions: None,
            }))
        }

        /// A new picture of the page, if it painted since the last.
        fn take(&mut self, want: Want) -> Result<Option<Picture>> {
            match want {
                Want::Picture(Codec::Jpeg) => {
                    self.screencast(Some("jpeg"))?;
                    let Some(data) = self.screencast_frame()? else {
                        return Ok(None);
                    };
                    let (width, height) =
                        picture_size(&data).unwrap_or((self.size.0 as u32, self.size.1 as u32));
                    Ok(Some(Picture::Encoded(Frame {
                        codec: Codec::Jpeg,
                        keyframe: true,
                        data,
                        width,
                        height,
                        regions: None,
                    })))
                }
                Want::Picture(_) => {
                    self.screencast(None)?;
                    Ok(self.screenshot()?.map(Picture::Encoded))
                }
                Want::Raw => {
                    self.screencast(Some("png"))?;
                    let Some(data) = self.screencast_frame()? else {
                        return Ok(None);
                    };
                    let image = image::load_from_memory_with_format(&data, image::ImageFormat::Png)
                        .map_err(|e| format!("bad picture from the browser: {e}"))?
                        .to_rgba8();
                    let (width, height) = image.dimensions();
                    Ok(Some(Picture::Raw(Raw {
                        pixels: Arc::new(image.into_raw()),
                        width,
                        height,
                        format: PixelFormat::Rgba,
                        // A screencast frame says nothing of what changed.
                        damage: None,
                    })))
                }
            }
        }
    }

    /// The pixel size an encoded picture declares.
    fn picture_size(data: &[u8]) -> Option<(u32, u32)> {
        image::io::Reader::new(std::io::Cursor::new(data))
            .with_guessed_format()
            .ok()?
            .into_dimensions()
            .ok()
    }

    /// The selected text of the focused field or of the page, through
    /// same-origin frames.
    const SELECTION: &str = "(() => { let d = document, a = d.activeElement;         try { while (a && a.contentDocument) { d = a.contentDocument; a = d.activeElement; } } catch {}         if (a && /^(INPUT|TEXTAREA)$/.test(a.tagName) && typeof a.selectionStart === 'number')         return a.value.slice(a.selectionStart, a.selectionEnd);         return String(d.getSelection() || ''); })()";

    impl Source for Page {
        fn name(&self) -> Value {
            json!({"kind": "browser", "page_id": self.page})
        }

        fn rate(&mut self, fps: u32) {
            self.pace.rate(fps);
        }

        fn refresh(&mut self) {
            self.refresh = true;
        }

        fn capture(&mut self, want: Want) -> Result<Option<Picture>> {
            match self.take(want)? {
                Some(picture) => {
                    self.last = Some((want, picture.clone()));
                    self.refresh = false;
                    Ok(Some(picture))
                }
                None if self.refresh => {
                    self.refresh = false;
                    Ok(self
                        .last
                        .as_ref()
                        .filter(|(kind, _)| *kind == want)
                        .map(|(_, picture)| super::unchanged(picture.clone())))
                }
                None => Ok(None),
            }
        }

        fn input(&mut self, event: &Value) -> Result<()> {
            match event["type"].as_str() {
                Some("mouse") => {
                    let (x, y) = (
                        fraction(event, "x")? * self.size.0,
                        fraction(event, "y")? * self.size.1,
                    );
                    self.pointer = (x, y);
                    let (button, mask) = match event["button"].as_str() {
                        Some("right") => ("right", 2),
                        Some("middle") => ("middle", 4),
                        _ => ("left", 1),
                    };
                    let kind = match event["action"].as_str() {
                        Some("down") => {
                            self.buttons |= mask;
                            "mousePressed"
                        }
                        Some("up") => {
                            self.buttons &= !mask;
                            "mouseReleased"
                        }
                        Some("wheel") => "mouseWheel",
                        _ => "mouseMoved",
                    };
                    let mut params = json!({"type": kind, "x": x, "y": y, "modifiers": self.modifiers, "buttons": self.buttons});
                    if kind == "mousePressed" || kind == "mouseReleased" {
                        params["button"] = json!(button);
                        params["clickCount"] =
                            json!(event["count"].as_u64().unwrap_or(1).clamp(1, 3));
                    }
                    if kind == "mouseWheel" {
                        params["deltaX"] = json!(event["dx"].as_f64().unwrap_or(0.0));
                        params["deltaY"] = json!(event["dy"].as_f64().unwrap_or(0.0));
                    }
                    self.command("Input.dispatchMouseEvent", params)
                }
                Some("key") => {
                    let key = keys::of(event).ok_or_else(|| unknown(event))?;
                    let down = event["action"] != "up";
                    if down {
                        self.modifiers |= key.modifier();
                    } else {
                        self.modifiers &= !key.modifier();
                    }
                    // The key as the viewer's layout names it, as Chrome reports it to the page.
                    let name = event["key"]
                        .as_str()
                        .filter(|k| !k.is_empty())
                        .unwrap_or(key.code)
                        .to_string();
                    let mut params = json!({"key": name, "code": key.code,
                        "windowsVirtualKeyCode": key.chrome_vk(), "nativeVirtualKeyCode": key.chrome_vk(),
                        "location": key.location(), "modifiers": self.modifiers});
                    self.held.retain(|held| held["code"] != key.code);
                    if down {
                        let mut up = params.clone();
                        up["type"] = json!("keyUp");
                        self.held.push(up);
                        // Enter types a line break unless Ctrl, Alt or Meta is held.
                        let enter = matches!(key.code, "Enter" | "NumpadEnter");
                        if enter && self.modifiers & 0b0111 == 0 {
                            params["type"] = json!("keyDown");
                            params["text"] = json!("\r");
                            params["unmodifiedText"] = json!("\r");
                        } else {
                            params["type"] = json!("rawKeyDown");
                        }
                    } else {
                        params["type"] = json!("keyUp");
                    }
                    self.command("Input.dispatchKeyEvent", params)
                }
                Some("text") => {
                    let text = event["text"].as_str().unwrap_or_default();
                    if text.len() > 4096 {
                        return Err("text is limited to 4096 bytes".into());
                    }
                    self.command("Input.insertText", json!({"text": text}))
                }
                // The page laid out at the size the viewer has room for, so it
                // fills the viewer instead of being scaled into it.
                Some("viewport") => {
                    let side = |name: &str, low: u64, high: u64| {
                        event[name].as_u64().map(|v| v.clamp(low, high))
                    };
                    match (side("width", 320, 3840), side("height", 240, 2160)) {
                        (Some(width), Some(height)) => self.command(
                            "Emulation.setDeviceMetricsOverride",
                            json!({"width": width, "height": height, "deviceScaleFactor": 1, "mobile": false}),
                        ),
                        _ => Err("a viewport needs a width and a height".into()),
                    }
                }
                _ => Err("unknown event type".into()),
            }
        }

        /// What is selected in the page. A copy there goes to the clipboard of
        /// this machine (or of no one, headless), so a viewer copying from the
        /// page is given the text the copy took.
        fn clipboard(&mut self) -> Result<Value> {
            let answer = self.call(
                "Runtime.evaluate",
                json!({"expression": SELECTION, "returnByValue": true}),
            )?;
            let text = answer["result"]["value"].as_str().filter(|t| !t.is_empty());
            let characters = text.map_or(0, |t| t.chars().count());
            let text: Option<String> =
                text.map(|t| t.chars().take(super::CLIPBOARD_CHARACTERS).collect());
            Ok(
                json!({"type": "clipboard", "text": text, "characters": characters,
                "truncated": characters > super::CLIPBOARD_CHARACTERS}),
            )
        }

        fn transfers(&self) -> bool {
            true
        }

        fn paste(&mut self, clip: Clip, _press: Press) -> Started {
            let held = self.modifiers;
            Started::Done(page_clip::paste(
                &mut |method, params| self.long_call(method, params),
                held,
                &clip,
            ))
        }

        /// The page copies what is selected, and the clipboard is read; where
        /// the clipboard cannot be read, the selected text.
        fn copied(&mut self) -> Result<Copied> {
            let held = self.modifiers;
            if let Some(copied) =
                page_clip::copied(&mut |method, params| self.long_call(method, params), held)
            {
                return Ok(copied);
            }
            let selected = self.clipboard()?;
            Ok(Copied {
                text: selected["text"].as_str().map(str::to_string),
                ..Copied::default()
            })
        }

        fn release(&mut self) {
            for mut up in std::mem::take(&mut self.held).into_iter().rev() {
                let key = up["code"].as_str().and_then(keys::by_code);
                self.modifiers &= !key.map_or(0, keys::Key::modifier);
                up["modifiers"] = json!(self.modifiers);
                let _ = self.command("Input.dispatchKeyEvent", up);
            }
            self.modifiers = 0;
            for (button, mask) in [("left", 1), ("right", 2), ("middle", 4)] {
                if self.buttons & mask != 0 {
                    self.buttons &= !mask;
                    let (x, y) = self.pointer;
                    let _ = self.command(
                        "Input.dispatchMouseEvent",
                        json!({"type": "mouseReleased", "x": x, "y": y, "button": button,
                               "buttons": self.buttons, "clickCount": 1}),
                    );
                }
            }
        }
    }
}

/// The error for a key message no key matches.
fn unknown(event: &Value) -> String {
    let named = event["code"]
        .as_str()
        .or(event["key"].as_str())
        .unwrap_or_default();
    format!("unknown key {named:?}")
}

/// The desktop of this system, from its platform crate.
mod desktop {
    use super::{
        fraction, keys, unknown, Clip, Copied, Pace, Picture, Press, Result, Source, Started, Want,
        CLIPBOARD_CHARACTERS,
    };
    pub use aad_platform::Area;
    use aad_platform::{Button, Input, MouseAction};
    use serde_json::{json, Value};

    #[cfg(target_os = "linux")]
    use aad_linux as os;
    #[cfg(target_os = "macos")]
    use aad_macos as os;
    #[cfg(windows)]
    use aad_windows as os;

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    mod os {
        use super::{Area, Result, Value};
        const ONLY: &str = "available on Windows, Linux (X11) and macOS";

        pub fn screens() -> Result<Value> {
            Err(format!("listing screens is {ONLY}"))
        }

        pub fn open(area: &Area) -> Result<Box<dyn aad_platform::Desktop>> {
            Err(format!(
                "sharing {area} is {ONLY}; use --browser-port for a browser page"
            ))
        }
    }

    pub fn screens() -> Result<Value> {
        os::screens()
    }

    pub fn open(fps: u32, area: &Area) -> Result<Box<dyn Source>> {
        Ok(Box::new(Desktop {
            pace: Pace::new(fps),
            desktop: os::open(area)?,
        }))
    }

    struct Desktop {
        pace: Pace,
        desktop: Box<dyn aad_platform::Desktop>,
    }

    #[cfg(target_os = "linux")]
    pub struct Wayland(Pace, aad_linux::wayland_portal::MonitorCapture);

    #[cfg(target_os = "linux")]
    impl Wayland {
        pub fn start(fps: u32, max_fps: u32, stop: &super::AtomicBool) -> Result<Self> {
            Ok(Self(
                Pace::new(fps),
                aad_linux::wayland_portal::MonitorCapture::start(max_fps, stop)?,
            ))
        }
    }

    #[cfg(target_os = "linux")]
    impl Source for Wayland {
        fn check(&mut self) -> Result<()> {
            self.1.check()
        }
        fn name(&self) -> Value {
            json!({"kind":"desktop", "capture":"wayland-portal-monitor"})
        }
        fn rate(&mut self, fps: u32) {
            self.0.rate(fps);
        }
        fn capture(&mut self, _: Want) -> Result<Option<Picture>> {
            if self.0.due() {
                Ok(self.1.capture()?.map(Picture::Raw))
            } else {
                Ok(None)
            }
        }
        fn refresh(&mut self) {
            self.1.refresh();
        }
        fn input(&mut self, _: &Value) -> Result<()> {
            Err("the Wayland screencast is read-only".into())
        }
    }

    /// A viewer's input message, checked.
    fn input(event: &Value) -> Result<Input> {
        match event["type"].as_str() {
            Some("mouse") => {
                let (x, y) = (fraction(event, "x")?, fraction(event, "y")?);
                let button = match event["button"].as_str() {
                    Some("right") => Button::Right,
                    Some("middle") => Button::Middle,
                    _ => Button::Left,
                };
                let action = match event["action"].as_str() {
                    Some("down") => MouseAction::Down,
                    Some("up") => MouseAction::Up,
                    Some("wheel") => MouseAction::Wheel {
                        dx: event["dx"].as_f64().unwrap_or(0.0),
                        dy: event["dy"].as_f64().unwrap_or(0.0),
                    },
                    _ => MouseAction::Move,
                };
                let count = event["count"].as_i64().unwrap_or(1);
                Ok(Input::Mouse {
                    action,
                    button,
                    x,
                    y,
                    count,
                })
            }
            Some("key") => Ok(Input::Key {
                key: keys::of(event).ok_or_else(|| unknown(event))?,
                down: event["action"] != "up",
            }),
            Some("text") => {
                let text = event["text"].as_str().unwrap_or_default();
                if text.len() > 4096 {
                    return Err("text is limited to 4096 bytes".into());
                }
                Ok(Input::Text(text.to_string()))
            }
            _ => Err("unknown event type".into()),
        }
    }

    impl Source for Desktop {
        fn name(&self) -> Value {
            let mut name = self.desktop.name();
            name.insert("kind".into(), json!("desktop"));
            Value::Object(name)
        }

        fn rate(&mut self, fps: u32) {
            self.pace.rate(fps);
        }

        /// Raw pixels whatever is wanted: pictures are encoded off this thread.
        fn capture(&mut self, _want: Want) -> Result<Option<Picture>> {
            if !self.pace.due() {
                return Ok(None);
            }
            Ok(self.desktop.capture()?.map(Picture::Raw))
        }

        fn cursor(&mut self, fresh: bool) -> Option<Value> {
            self.desktop.cursor(fresh)
        }

        fn refresh(&mut self) {
            self.desktop.refresh();
        }

        fn input(&mut self, event: &Value) -> Result<()> {
            let input = input(event)?;
            match &input {
                Input::Text(text) if event["committed"] == true => self.desktop.commit_text(text),
                _ => self.desktop.input(&input),
            }
        }

        fn release(&mut self) {
            self.desktop.release();
        }

        fn clipboard(&mut self) -> Result<Value> {
            self.desktop.clipboard(CLIPBOARD_CHARACTERS)
        }

        fn transfers(&self) -> bool {
            self.desktop.transfers()
        }

        fn paste(&mut self, clip: Clip, press: Press) -> Started {
            match self.desktop.paste(clip, press) {
                Ok(thread) => Started::Thread(thread),
                Err(error) => Started::Done(Err(error)),
            }
        }

        fn copied(&mut self) -> Result<Copied> {
            self.desktop.copied()
        }
    }
}

/// A minimal viewer, for using `aad assist` directly in a browser. Hosts such
/// as omem draw their own from the same messages.
const VIEWER: &str = include_str!("assist/viewer.html");

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::path::Path;

    /// A source that only keeps the input it was given.
    #[derive(Default)]
    struct Keys(Vec<String>);

    impl Source for Keys {
        fn name(&self) -> Value {
            json!({"kind": "test"})
        }
        fn capture(&mut self, _want: Want) -> Result<Option<Picture>> {
            Ok(None)
        }
        fn rate(&mut self, _fps: u32) {}
        fn input(&mut self, event: &Value) -> Result<()> {
            self.0.push(match event["type"].as_str() {
                Some("key") => format!(
                    "{} {}",
                    event["action"].as_str().unwrap(),
                    event["code"].as_str().unwrap()
                ),
                other => other.unwrap_or_default().to_string(),
            });
            Ok(())
        }
        fn refresh(&mut self) {}
    }

    #[test]
    fn plain_text_the_clipboard_could_not_carry_is_typed() {
        let mut source = Keys::default();
        let report = json!({"pasted": false, "reason": "contended", "type_instead": true});
        let long = "长".repeat(3000);
        let answer = finish_paste(&mut source, "p1", Ok(report.clone()), Some(&long));
        assert_eq!(answer["state"], "pasted");
        assert_eq!(answer["typed"], true);
        assert_eq!(answer["code"], "contended");
        // 9000 bytes go as three pieces of at most 4096, cut between characters.
        assert_eq!(source.0, ["text", "text", "text"]);

        // Not plain text (or too long to type): the viewer is told why.
        let mut source = Keys::default();
        let mut not_text = report;
        not_text["type_instead"] = json!(false);
        let answer = finish_paste(&mut source, "p2", Ok(not_text), Some("x"));
        assert_eq!(answer["state"], "failed");
        assert_eq!(answer["code"], "contended");
        assert!(source.0.is_empty());
        let answer = finish_paste(
            &mut source,
            "p3",
            Ok(json!({"pasted": false, "reason": "lost", "type_instead": true})),
            None,
        );
        assert_eq!(answer["code"], "lost");
        // A platform that does not say why: the program in front did not ask.
        let answer = pasted("p4", Ok(json!({"pasted": false})));
        assert_eq!(answer["code"], "not_asked");
        let answer = pasted("p5", Ok(json!({"pasted": true, "formats": ["text"]})));
        assert_eq!(answer["state"], "pasted");
        assert!(answer.get("typed").is_none());
    }

    #[test]
    fn a_shortcut_arrives_whole_when_its_modifier_press_did_not() {
        let (mut source, mut held) = (Keys::default(), Held::default());
        // Only the combined key, as when the page got the focus with Ctrl already down.
        let key = |action: &str, mods: Value| json!({"type": "key", "action": action, "key": "a", "code": "KeyA", "modifiers": mods});
        held.apply(&mut source, &key("down", json!(["Control"])))
            .unwrap();
        held.apply(&mut source, &key("up", json!(["Control"])))
            .unwrap();
        // Text goes with nothing held: Control is let go before it is typed.
        held.apply(
            &mut source,
            &json!({"type": "text", "text": "x", "modifiers": []}),
        )
        .unwrap();
        assert_eq!(
            source.0,
            [
                "down ControlLeft",
                "down KeyA",
                "up KeyA",
                "up ControlLeft",
                "text"
            ]
        );
    }

    #[test]
    fn a_modifier_the_viewer_pressed_itself_is_not_pressed_twice() {
        let (mut source, mut held) = (Keys::default(), Held::default());
        let shift = |action: &str, mods: Value| json!({"type": "key", "action": action, "key": "Shift", "code": "ShiftLeft", "modifiers": mods});
        held.apply(&mut source, &shift("down", json!(["Shift"])))
            .unwrap();
        held.apply(&mut source, &json!({"type": "key", "action": "down", "key": "ArrowLeft", "code": "ArrowLeft", "modifiers": ["Shift"]})).unwrap();
        held.apply(&mut source, &shift("up", json!([]))).unwrap();
        // Events without the field (older viewers) change nothing.
        held.apply(
            &mut source,
            &json!({"type": "mouse", "action": "move", "x": 0.5, "y": 0.5}),
        )
        .unwrap();
        assert_eq!(
            source.0,
            ["down ShiftLeft", "down ArrowLeft", "up ShiftLeft", "mouse"]
        );
    }

    #[test]
    fn fragmented_messages_are_joined_and_pings_pass_between() {
        fn frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
            let mut bytes = vec![u8::from(fin) << 7 | opcode, 0x80 | payload.len() as u8];
            bytes.extend_from_slice(&[1, 2, 3, 4]);
            bytes.extend(
                payload
                    .iter()
                    .enumerate()
                    .map(|(i, b)| b ^ [1, 2, 3, 4][i % 4]),
            );
            bytes
        }
        let mut wire = frame(false, 2, b"AADP");
        wire.extend(frame(true, 9, b"ping"));
        wire.extend(frame(false, 0, b"-one-"));
        wire.extend(frame(true, 0, b"two"));
        wire.extend(frame(true, 1, b"{}"));
        let mut incoming = Incoming::new(std::io::Cursor::new(wire), 64);
        assert_eq!(incoming.next().unwrap(), Some((9, b"ping".to_vec())));
        assert_eq!(
            incoming.next().unwrap(),
            Some((2, b"AADP-one-two".to_vec()))
        );
        assert_eq!(incoming.next().unwrap(), Some((1, b"{}".to_vec())));
        assert_eq!(incoming.next().unwrap(), None);
        // Fragments together may not pass the limit either.
        let mut wire = frame(false, 2, &[0; 40]);
        wire.extend(frame(true, 0, &[0; 40]));
        assert!(Incoming::new(std::io::Cursor::new(wire), 64)
            .next()
            .is_err());
    }

    #[test]
    fn a_frame_header_carries_what_a_decoder_needs() {
        let frame = Frame {
            codec: Codec::H264,
            keyframe: true,
            data: vec![0, 0, 0, 1, 0x67],
            width: 1536,
            height: 960,
            regions: None,
        };
        let message = encode(&frame, 1234);
        assert_eq!(message.len(), HEADER_LEN + 5);
        assert_eq!(&message[..4], &[1, 3, 1, 0]);
        assert_eq!(u32::from_be_bytes(message[4..8].try_into().unwrap()), 1536);
        assert_eq!(u32::from_be_bytes(message[8..12].try_into().unwrap()), 960);
        assert_eq!(
            usize::from(u16::from_be_bytes(message[12..14].try_into().unwrap())),
            HEADER_LEN
        );
        assert_eq!(
            u64::from_be_bytes(message[16..24].try_into().unwrap()),
            1234
        );
        assert_eq!(&message[HEADER_LEN..], &[0, 0, 0, 1, 0x67]);
    }

    #[test]
    fn regions_grow_the_header_and_old_readers_skip_them() {
        let frame = Frame {
            codec: Codec::H264,
            keyframe: false,
            data: vec![9, 9],
            width: 100,
            height: 50,
            regions: Some(vec![damage::Rect {
                x: 1,
                y: 2,
                w: 3,
                h: 4,
            }]),
        };
        let message = encode(&frame, 7);
        assert_eq!(message[2], 2);
        let skip = usize::from(u16::from_be_bytes(message[12..14].try_into().unwrap()));
        assert_eq!(skip, HEADER_LEN + 2 + 8);
        assert_eq!(&message[24..26], &[0, 1]);
        assert_eq!(&message[26..34], &[0, 1, 0, 2, 0, 3, 0, 4]);
        assert_eq!(&message[skip..], &[9, 9]);
        let many = Frame {
            regions: Some(
                (0..MAX_REGIONS as u32 + 1)
                    .map(|i| damage::Rect {
                        x: i,
                        y: i,
                        w: 1,
                        h: 1,
                    })
                    .collect(),
            ),
            ..frame
        };
        let message = encode(&many, 7);
        // Too many are joined into one around them all.
        assert_eq!(&message[24..34], &[0, 1, 0, 0, 0, 0, 1, 1, 1, 1]);
    }

    #[test]
    fn the_viewer_connects_next_to_wherever_it_was_served() {
        // A host proxies the page below its own prefix, often over https: an
        // address built from location.host alone would leave both behind.
        assert!(!VIEWER.contains("location.host"));
        assert!(VIEWER.contains("new URL(`ws?token="));
        assert!(VIEWER.contains("location.href.replace(/^http/,'ws')"));
    }

    #[test]
    fn the_viewer_picks_among_the_offered_codecs() {
        let pictures = [Codec::Webp, Codec::Jpeg];
        assert_eq!(choose(&[json!("jpeg")], &pictures), Some(Codec::Jpeg));
        assert_eq!(
            choose(&[json!("h264"), json!("webp")], &pictures),
            Some(Codec::Webp)
        );
        assert_eq!(choose(&[json!("h264")], &pictures), None);
        let all = [Codec::Webp, Codec::Jpeg, Codec::H264];
        assert_eq!(
            choose(&[json!("h264"), json!("webp")], &all),
            Some(Codec::H264)
        );
    }

    #[test]
    fn codecs_are_offered_only_when_they_can_be_sent() {
        let none = video::Probe::default();
        let auto = offered(&["auto".into()], &none).unwrap();
        assert_eq!(auto, vec![Codec::Webp, Codec::Jpeg, Codec::Tiles]);
        let found = video::Probe {
            chosen: vec![(Codec::Av1, "libsvtav1".into())],
            ..video::Probe::default()
        };
        assert_eq!(
            offered(&["auto".into()], &found).unwrap(),
            vec![Codec::Webp, Codec::Jpeg, Codec::Tiles, Codec::Av1]
        );
        assert_eq!(
            offered(&["av1".into(), "webp".into(), "av1".into()], &found).unwrap(),
            vec![Codec::Av1, Codec::Webp]
        );
        assert!(offered(&["h264".into()], &none)
            .unwrap_err()
            .contains("ffmpeg"));
        assert!(offered(&["png".into()], &none).is_err());
    }

    #[test]
    fn pictures_shrink_to_fit_and_report_their_real_size() {
        assert_eq!(fit(3840, 2160, 1600, 0), (1600, 900));
        assert_eq!(fit(800, 600, 1600, 0), (800, 600));
        assert_eq!(fit(800, 600, 0, 300), (400, 300));
        let raw = Raw {
            pixels: Arc::new([255, 0, 0, 255].repeat(40 * 20)),
            width: 40,
            height: 20,
            format: PixelFormat::Rgba,
            damage: None,
        };
        let frame = picture(&raw, Codec::Jpeg, 80, (20, 0)).unwrap();
        assert_eq!((frame.width, frame.height), (20, 10));
        assert_eq!(&frame.data[..3], &[0xff, 0xd8, 0xff]);
        let decoded = image::load_from_memory(&frame.data).unwrap().to_rgb8();
        // Red stays red: the channel order of RGBA input is respected.
        let pixel = decoded.get_pixel(10, 5);
        assert!(pixel[0] > 200 && pixel[2] < 60, "{pixel:?}");
        let webp = picture(&raw, Codec::Webp, 80, (0, 0)).unwrap();
        assert_eq!(&webp.data[8..12], b"WEBP");
    }

    #[test]
    fn tiles_with_video_become_adaptive() {
        let all = [Codec::Webp, Codec::Tiles, Codec::H264, Codec::Av1];
        let accept = [json!("tiles"), json!("av1"), json!("h264"), json!("webp")];
        assert_eq!(
            Mode::of(Codec::Tiles, &accept, &all),
            Mode::Adaptive(Codec::Av1)
        );
        assert_eq!(Mode::of(Codec::Tiles, &[json!("tiles")], &all), Mode::Tiles);
        assert_eq!(
            Mode::of(Codec::H264, &accept, &all),
            Mode::Video(Codec::H264)
        );
        assert_eq!(
            Mode::of(Codec::Webp, &accept, &all),
            Mode::Picture(Codec::Webp)
        );
        // Video the server does not offer is not used.
        let pictures = [Codec::Tiles, Codec::Webp];
        assert_eq!(Mode::of(Codec::Tiles, &accept, &pictures), Mode::Tiles);
    }

    #[cfg(unix)]
    fn video_settings() -> video::Settings {
        video::Settings {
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

    /// A pipeline whose probe cache chose `vp9_qsv`, with a fake ffmpeg that
    /// fails to open a stream for each encoder in `broken`.
    #[cfg(unix)]
    fn failing_video(dir: &Path, broken: &[&str]) -> (Config, PathBuf, PathBuf) {
        let log = dir.join("runs.log");
        let ffmpeg = video::fake::ffmpeg(dir, &log, broken);
        let settings = video_settings();
        let cache = dir.join("probe.json");
        let probed = video::probe_cached(
            Some(&ffmpeg),
            &[Codec::Vp9],
            &[],
            &settings,
            false,
            Some(&cache),
        )
        .unwrap();
        assert_eq!(probed.probe.encoder(Codec::Vp9), Some("vp9_qsv"));
        let config = Config {
            offered: vec![Codec::Vp9, Codec::Webp],
            probe: Mutex::new(probed.probe),
            cache: Some(cache.clone()),
            encoders: Vec::new(),
            video: settings,
            quality: 80,
            max_width: 0,
            max_height: 0,
            fps: None,
            view_only: false,
            video_area: 30,
            video_rate: 8,
            hide_cursor: true,
            no_clipboard: true,
            max_viewers: 1,
            limits: transfer::Limits::new(0),
        };
        (config, cache, log)
    }

    #[cfg(unix)]
    fn raw_picture(width: u32, height: u32) -> Picture {
        Picture::Raw(Raw {
            pixels: Arc::new(vec![0x30; (width * height * 4) as usize]),
            width,
            height,
            format: PixelFormat::Bgra,
            damage: None,
        })
    }

    #[cfg(unix)]
    fn outbox() -> Outbox {
        let (sender, _) = mpsc::channel();
        Outbox {
            sender,
            frames: Arc::new(AtomicUsize::new(0)),
            failed: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(unix)]
    fn wait_error(pipeline: &mut Pipeline) -> String {
        for _ in 0..300 {
            match pipeline.poll() {
                Err(error) => return error,
                Ok(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        panic!("the encoder did not fail");
    }

    #[cfg(unix)]
    fn wait_frame(pipeline: &mut Pipeline) -> Frame {
        for _ in 0..300 {
            match pipeline.poll().unwrap() {
                Some(Output::Frame(frame)) => return frame,
                Some(Output::Text(_)) | None => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        panic!("no frame came out");
    }

    #[test]
    #[cfg(unix)]
    fn a_failed_stream_tries_the_next_encoder_and_forgets_the_cache() {
        // Held until the pipeline and its fake ffmpeg are gone.
        let _lock = video::tests::fake_ffmpeg_lock();
        let dir = tempfile::tempdir().unwrap();
        let (config, cache, log) = failing_video(dir.path(), &["vp9_qsv"]);
        let mut pipeline = Pipeline::new(&config, Mode::Video(Codec::Vp9));
        pipeline.feed(raw_picture(64, 64)).unwrap();
        // The chosen encoder opened for the trial but not for the stream.
        let error = wait_error(&mut pipeline);
        assert!(error.contains("vp9_qsv"), "{error}");
        pipeline.fail(&error, &outbox()).unwrap();
        assert!(!cache.exists());
        assert_eq!(config.encoder(Codec::Vp9).as_deref(), Some("libvpx-vp9"));
        assert_eq!(pipeline.mode, Mode::Video(Codec::Vp9));
        let frame = wait_frame(&mut pipeline);
        assert_eq!(frame.codec, Codec::Vp9);
        assert!(std::fs::read_to_string(&log)
            .unwrap()
            .contains("libvpx-vp9"));
    }

    #[test]
    #[cfg(unix)]
    fn all_stream_encoders_failing_falls_back_to_pictures() {
        // Held until the pipeline and its fake ffmpeg are gone.
        let _lock = video::tests::fake_ffmpeg_lock();
        let dir = tempfile::tempdir().unwrap();
        let (config, cache, _) = failing_video(dir.path(), &["vp9_qsv", "libvpx-vp9"]);
        let mut pipeline = Pipeline::new(&config, Mode::Video(Codec::Vp9));
        pipeline.feed(raw_picture(64, 64)).unwrap();
        let first = wait_error(&mut pipeline);
        pipeline.fail(&first, &outbox()).unwrap();
        assert_eq!(pipeline.mode, Mode::Video(Codec::Vp9));
        let second = wait_error(&mut pipeline);
        pipeline.fail(&second, &outbox()).unwrap();
        assert_eq!(pipeline.mode, Mode::Picture(Codec::Webp));
        assert!(!cache.exists());
        assert_eq!(config.encoder(Codec::Vp9), None);
    }
}
