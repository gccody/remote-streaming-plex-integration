//! Video files: what is in them, and how to turn one into something every
//! device plays.
//!
//! The result is always an MP4 with the index in front: H.264 (or HEVC /
//! AV1) video, stereo AAC first and, if there was one, a 5.1 Dolby Digital
//! track second. Video that already qualifies is copied, not re-encoded.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tracing::{info, warn};

use super::lang;
use super::settings::{Encoder, Transcode, VideoCodec};

/// Kill a conversion that makes no progress for this long.
const STALL: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Video {
    #[serde(skip)]
    pub index: u32,
    pub codec: String,
    #[serde(skip)]
    pub profile: String,
    #[serde(skip)]
    pub level: i64,
    pub width: u32,
    pub height: u32,
    pub pix_fmt: String,
    /// Not square pixels (e.g. an anamorphic DVD).
    #[serde(skip)]
    pub anamorphic: bool,
    #[serde(skip)]
    pub interlaced: bool,
    pub hdr: bool,
    /// The Dolby Vision profile, if any.
    #[serde(skip)]
    pub dolby_vision: Option<u32>,
    #[serde(skip)]
    pub kbps: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Audio {
    #[serde(skip)]
    pub index: u32,
    pub codec: String,
    pub channels: u32,
    pub lang: Option<&'static str>,
    #[serde(skip)]
    pub default: bool,
    /// Commentary, or audio description.
    #[serde(skip)]
    pub extra: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SubtitleTrack {
    #[serde(skip)]
    pub index: u32,
    pub codec: String,
    pub lang: Option<&'static str>,
    pub forced: bool,
    pub hearing_impaired: bool,
}

impl SubtitleTrack {
    /// Text, not pictures.
    pub fn is_text(&self) -> bool {
        matches!(
            self.codec.as_str(),
            "subrip" | "ass" | "ssa" | "mov_text" | "webvtt" | "text"
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Info {
    /// Seconds.
    pub duration: f64,
    pub size: u64,
    pub video: Option<Video>,
    pub audio: Vec<Audio>,
    pub subtitles: Vec<SubtitleTrack>,
}

/// Read a file's streams with ffprobe.
///
/// Fails with [`Unreadable`] if it is the file's fault.
pub async fn probe(path: &Path) -> Result<Info> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-print_format", "json"])
        .args(["-show_format", "-show_streams"])
        .arg(file_arg(path))
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(120), out)
        .await
        .map_err(|_| anyhow!("ffprobe got stuck on {}", path.display()))?
        .context("running ffprobe (is ffmpeg installed?)")?;
    if !out.status.success() {
        // It may just not be there, or not for us.
        std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        return Err(Unreadable(format!(
            "{} isn't a readable video: {}",
            path.display(),
            last_line(&String::from_utf8_lossy(&out.stderr))
        ))
        .into());
    }
    let v: Value = serde_json::from_slice(&out.stdout).context("ffprobe's answer")?;
    let mut info = read_probe(&v);
    if info.size == 0 {
        info.size = tokio::fs::metadata(path).await.map_or(0, |m| m.len());
    }
    Ok(info)
}

/// A path as an ffmpeg input, however it is named (`-x.mkv`, `a:b.mkv`).
fn file_arg(path: &Path) -> std::ffi::OsString {
    let mut s = std::ffi::OsString::from("file:");
    s.push(path);
    s
}

fn read_probe(v: &Value) -> Info {
    let number = |v: &Value| -> Option<f64> {
        v.as_f64()
            .or_else(|| v.as_str()?.parse().ok())
            .filter(|n| n.is_finite())
    };
    let mut info = Info {
        duration: number(&v["format"]["duration"]).unwrap_or(0.0),
        size: number(&v["format"]["size"]).unwrap_or(0.0) as u64,
        ..Info::default()
    };
    let mut other_kbps = 0;
    for s in v["streams"].as_array().into_iter().flatten() {
        let index = s["index"].as_u64().unwrap_or(0) as u32;
        let codec = s["codec_name"].as_str().unwrap_or("").to_owned();
        let tag = |k: &str| {
            s["tags"]
                .as_object()
                .into_iter()
                .flatten()
                .find(|(name, _)| name.eq_ignore_ascii_case(k))
                .and_then(|(_, v)| v.as_str())
        };
        let flag = |k: &str| s["disposition"][k].as_u64() == Some(1);
        let language = tag("language").and_then(lang::code2);
        let title = tag("title").unwrap_or("").to_lowercase();
        let kbps = number(&s["bit_rate"])
            .or_else(|| tag("BPS").and_then(|b| b.parse().ok()))
            .map(|b| (b / 1000.0) as u32);
        match s["codec_type"].as_str() {
            Some("video") if !flag("attached_pic") && info.video.is_none() => {
                let transfer = s["color_transfer"].as_str().unwrap_or("");
                info.video = Some(Video {
                    index,
                    codec,
                    profile: s["profile"].as_str().unwrap_or("").to_owned(),
                    level: s["level"].as_i64().unwrap_or(0),
                    width: s["width"].as_u64().unwrap_or(0) as u32,
                    height: s["height"].as_u64().unwrap_or(0) as u32,
                    pix_fmt: s["pix_fmt"].as_str().unwrap_or("").to_owned(),
                    anamorphic: !matches!(
                        s["sample_aspect_ratio"].as_str(),
                        None | Some("1:1" | "0:1" | "N/A")
                    ),
                    interlaced: matches!(
                        s["field_order"].as_str(),
                        Some("tt" | "bb" | "tb" | "bt")
                    ),
                    hdr: matches!(transfer, "smpte2084" | "arib-std-b67"),
                    dolby_vision: s["side_data_list"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find_map(|d| d["dv_profile"].as_u64())
                        .map(|p| p as u32),
                    kbps,
                });
            }
            Some("audio") => {
                other_kbps += kbps.unwrap_or(0);
                info.audio.push(Audio {
                    index,
                    codec,
                    channels: s["channels"].as_u64().unwrap_or(2) as u32,
                    lang: language,
                    default: flag("default"),
                    extra: flag("comment")
                        || flag("visual_impaired")
                        || title.contains("commentary")
                        || title.contains("descriptive"),
                });
            }
            Some("subtitle") => info.subtitles.push(SubtitleTrack {
                index,
                codec,
                lang: language,
                forced: flag("forced") || title.contains("forced"),
                hearing_impaired: flag("hearing_impaired") || title.contains("sdh"),
            }),
            _ => {}
        }
    }
    // Matroska rarely says: what the audio leaves of the total.
    if let Some(video) = &mut info.video
        && video.kbps.is_none()
        && info.duration > 1.0
    {
        let total = (info.size as f64 * 8.0 / 1000.0 / info.duration) as u32;
        video.kbps = Some(total.saturating_sub(other_kbps));
    }
    info
}

/// What to do with a file.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// None = copy the video as it is.
    pub encode: Option<Encode>,
    /// Copying the video would also give a playable file: used when encoding
    /// turns out not to save anything.
    pub copyable: bool,
    pub video_index: u32,
    pub audio: Vec<AudioOut>,
    /// Why, for the log.
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Encode {
    /// Output size.
    pub width: u32,
    pub height: u32,
    pub scale: bool,
    pub deinterlace: bool,
    pub tonemap: bool,
    pub max_kbps: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioOut {
    pub index: u32,
    pub kind: AudioKind,
    pub lang: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioKind {
    Copy,
    /// AAC, two channels.
    Stereo,
    /// Dolby Digital 5.1.
    Surround,
}

/// Bitrate ceiling for a picture size, from the one for 1080p. Smaller
/// pictures need more bits per pixel.
fn max_kbps(cfg: &Transcode, width: u32, height: u32) -> u32 {
    let pixels = f64::from(width) * f64::from(height) / (1920.0 * 1080.0);
    let codec = match cfg.codec {
        VideoCodec::H264 => 1.0,
        VideoCodec::Hevc => 0.65,
        VideoCodec::Av1 => 0.5,
    };
    ((f64::from(cfg.max_kbps_1080p) * pixels.powf(0.75) * codec) as u32).max(300)
}

/// The ceiling for a file of `source` kbit/s: below its own, or a small HEVC
/// file would grow as H.264. But never so low that the picture falls apart.
fn no_bigger(limit: u32, source: u32) -> u32 {
    (source / 10 * 9).clamp(limit / 4, limit)
}

/// Decide what a file needs. `original` is the title's original language.
pub fn plan(info: &Info, cfg: &Transcode, original: Option<&str>) -> Result<Plan> {
    let v = info.video.as_ref().context("the file has no video")?;
    if v.dolby_vision == Some(5) {
        bail!("Dolby Vision profile 5 can't be converted without wrong colors");
    }
    if v.width == 0 || v.height == 0 {
        bail!("the video has no size");
    }

    // The picture must fit a 16:9 box of the allowed height; a wide film at
    // 1080p is 1920x800.
    let (box_w, box_h) = (cfg.max_height * 16 / 9, cfg.max_height);
    let ratio = (f64::from(box_w) / f64::from(v.width))
        .min(f64::from(box_h) / f64::from(v.height))
        .min(1.0);
    // A little over (1088 lines, 1920x1090) isn't worth an encode.
    let too_big = ratio < 0.98;
    let even = |n: f64| ((n / 2.0).round() as u32 * 2).max(2);
    let (width, height) = if too_big {
        (
            even(f64::from(v.width) * ratio),
            even(f64::from(v.height) * ratio),
        )
    } else {
        (even(f64::from(v.width)), even(f64::from(v.height)))
    };

    let mut must = Vec::new();
    let playable = match cfg.codec {
        VideoCodec::H264 => {
            v.codec == "h264"
                && v.pix_fmt == "yuv420p"
                && v.level <= if cfg.max_height > 1080 { 52 } else { 42 }
        }
        // Whoever picked HEVC or AV1 has devices that play the simpler ones.
        VideoCodec::Hevc => {
            v.codec == "hevc" && matches!(v.pix_fmt.as_str(), "yuv420p" | "yuv420p10le")
        }
        VideoCodec::Av1 => {
            v.codec == "av1" && matches!(v.pix_fmt.as_str(), "yuv420p" | "yuv420p10le")
        }
    };
    if !playable {
        must.push(format!("{} {}", v.codec, v.pix_fmt));
    }
    if too_big {
        must.push(format!("{}x{}", v.width, v.height));
    }
    if v.interlaced {
        must.push("interlaced".into());
    }
    if v.hdr {
        must.push("HDR".into());
    }
    if v.anamorphic {
        must.push("not square pixels".into());
    }
    let limit = max_kbps(cfg, width, height);
    let copyable = must.is_empty();
    // Some slack: re-encoding costs quality, too.
    let heavy = v.kbps.is_some_and(|k| k > limit + limit / 10);
    if heavy {
        must.push(format!("{} kbit/s", v.kbps.unwrap_or(0)));
    }
    let encode = (!must.is_empty()).then_some(Encode {
        width,
        height,
        scale: too_big || v.anamorphic || width != v.width || height != v.height,
        deinterlace: v.interlaced,
        tonemap: v.hdr,
        max_kbps: v.kbps.map_or(limit, |k| no_bigger(limit, k)),
    });
    Ok(Plan {
        copyable,
        video_index: v.index,
        audio: plan_audio(info, cfg, original),
        reason: if must.is_empty() {
            "already fine, copying the video".into()
        } else {
            format!("encoding: {}", must.join(", "))
        },
        encode,
    })
}

/// One track per wanted language: stereo AAC for everything, and 5.1 for
/// the main one if there is any. The main track comes first.
fn plan_audio(info: &Info, cfg: &Transcode, original: Option<&str>) -> Vec<AudioOut> {
    let mut usable: Vec<&Audio> = info.audio.iter().filter(|a| !a.extra).collect();
    if usable.is_empty() {
        usable = info.audio.iter().collect();
    }
    let wants = |l: &str| cfg.audio_languages.iter().any(|w| w == l);
    let mut order: Vec<&str> = cfg.audio_languages.iter().map(String::as_str).collect();
    order.extend(original);
    let mut picked: Vec<&Audio> = Vec::new();
    for l in order {
        if picked.iter().any(|p| p.lang == Some(l)) {
            continue;
        }
        // The one with most channels per language.
        let mut best: Option<&Audio> = None;
        for a in usable.iter().filter(|a| a.lang == Some(l)) {
            if best.is_none_or(|b| a.channels > b.channels) {
                best = Some(a);
            }
        }
        picked.extend(best);
    }
    // Untagged, or none of the wanted languages: the file's own choice.
    if !picked.iter().any(|p| p.lang.is_some_and(wants)) {
        let own = usable
            .iter()
            .find(|a| a.default)
            .or(usable.first())
            .copied();
        if let Some(a) = own
            && !picked.contains(&a)
        {
            picked.insert(0, a);
        }
    }
    let mut out = Vec::new();
    for (i, a) in picked.iter().enumerate() {
        out.push(AudioOut {
            index: a.index,
            kind: if a.codec == "aac" && a.channels <= 2 {
                AudioKind::Copy
            } else {
                AudioKind::Stereo
            },
            lang: a.lang,
        });
        if i == 0 && cfg.keep_surround && a.channels > 2 {
            out.push(AudioOut {
                index: a.index,
                kind: if matches!(a.codec.as_str(), "ac3" | "eac3") && a.channels <= 6 {
                    AudioKind::Copy
                } else {
                    AudioKind::Surround
                },
                lang: a.lang,
            });
        }
    }
    out
}

/// ffmpeg arguments for a plan (input and output included).
pub fn arguments(
    plan: &Plan,
    cfg: &Transcode,
    encoder: Encoder,
    input: &Path,
    output: &Path,
) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = Vec::new();
    let mut push = |args: &[&str]| a.extend(args.iter().map(Into::into));
    push(&["-hide_banner", "-nostdin", "-y", "-v", "error"]);
    push(&["-progress", "pipe:1", "-nostats"]);
    if encoder == Encoder::Vaapi && plan.encode.is_some() {
        push(&["-vaapi_device", "/dev/dri/renderD128"]);
    }
    // Make up missing timestamps (joined HLS segments, old AVIs).
    push(&["-fflags", "+genpts"]);
    a.push("-i".into());
    a.push(file_arg(input));
    let mut push = |args: &[&str]| a.extend(args.iter().map(Into::into));
    push(&["-map", &format!("0:{}", plan.video_index)]);
    for t in &plan.audio {
        push(&["-map", &format!("0:{}", t.index)]);
    }
    push(&["-sn", "-dn", "-map_metadata", "-1", "-map_chapters", "0"]);

    match &plan.encode {
        None => push(&["-c:v", "copy"]),
        Some(e) => {
            push(&["-vf", &filters(e, cfg, encoder)]);
            push_encoder(&mut push, e, cfg, encoder);
        }
    }
    // Apple players want this name for HEVC.
    if cfg.codec == VideoCodec::Hevc {
        push(&["-tag:v", "hvc1"]);
    }
    for (i, t) in plan.audio.iter().enumerate() {
        let codec = format!("-c:a:{i}");
        let rate = format!("-b:a:{i}");
        let channels = format!("-ac:a:{i}");
        match t.kind {
            AudioKind::Copy => push(&[&codec, "copy"]),
            AudioKind::Stereo => {
                push(&[&codec, "aac", &rate, "192k", &channels, "2"]);
                push(&[&format!("-ar:a:{i}"), "48000"]);
            }
            AudioKind::Surround => {
                push(&[&codec, "ac3", &rate, "640k", &channels, "6"]);
                push(&[&format!("-ar:a:{i}"), "48000"]);
            }
        }
        if let Some(l) = t.lang.and_then(lang::code3) {
            push(&[&format!("-metadata:s:a:{i}"), &format!("language={l}")]);
        }
        let default = if i == 0 { "default" } else { "0" };
        push(&[&format!("-disposition:a:{i}"), default]);
    }
    push(&["-max_muxing_queue_size", "4096"]);
    push(&["-movflags", "+faststart", "-f", "mp4"]);
    a.push(file_arg(output));
    a
}

fn filters(e: &Encode, cfg: &Transcode, encoder: Encoder) -> String {
    let mut f = Vec::new();
    if e.deinterlace {
        f.push("bwdif=mode=send_frame".to_string());
    }
    if e.scale {
        f.push(format!(
            "scale={}:{}:flags=lanczos,setsar=1",
            e.width, e.height
        ));
    }
    if e.tonemap {
        f.push(
            "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,\
             tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv"
                .to_string(),
        );
    }
    let ten_bit = cfg.codec != VideoCodec::H264 && matches!(encoder, Encoder::Software);
    f.push(match encoder {
        Encoder::Vaapi => "format=nv12,hwupload".into(),
        _ if ten_bit => "format=yuv420p10le".into(),
        _ => "format=yuv420p".to_string(),
    });
    f.join(",")
}

fn push_encoder(push: &mut impl FnMut(&[&str]), e: &Encode, cfg: &Transcode, encoder: Encoder) {
    let q = cfg.quality.to_string();
    let max = format!("{}k", e.max_kbps);
    let buf = format!("{}k", e.max_kbps * 2);
    let limits = ["-maxrate", &max, "-bufsize", &buf];
    push(&["-c:v", ffmpeg_encoder(cfg.codec, encoder)]);
    match encoder {
        Encoder::Nvenc => {
            push(&["-preset", "p5", "-tune", "hq", "-rc", "vbr", "-cq", &q]);
            push(&["-b:v", "0", "-spatial-aq", "1", "-rc-lookahead", "20"]);
            push(&limits);
        }
        Encoder::Qsv => {
            push(&["-preset", "slow", "-global_quality", &q]);
            push(&limits);
        }
        Encoder::Vaapi => {
            push(&["-rc_mode", "CQP", "-qp", &q]);
        }
        Encoder::Software | Encoder::Auto => match cfg.codec {
            VideoCodec::H264 | VideoCodec::Hevc => {
                push(&["-preset", "medium", "-crf", &q]);
                push(&limits);
                if cfg.codec == VideoCodec::Hevc {
                    push(&["-x265-params", "log-level=error"]);
                }
            }
            VideoCodec::Av1 => {
                // Its scale runs to 63.
                let crf = (cfg.quality + 8).min(63).to_string();
                push(&["-preset", "6", "-crf", &crf]);
            }
        },
    }
    if cfg.codec == VideoCodec::H264 {
        push(&["-profile:v", "high"]);
        // The level tells old devices they can play it.
        if encoder == Encoder::Software {
            let level = if e.height > 1088 || e.width > 1920 {
                "5.1"
            } else {
                "4.1"
            };
            push(&["-level:v", level]);
        }
    }
    // Seeking lands on key frames: one at least every ten seconds or so.
    push(&["-g", "250"]);
    if e.tonemap {
        push(&["-colorspace", "bt709", "-color_primaries", "bt709"]);
        push(&["-color_trc", "bt709"]);
    }
}

fn ffmpeg_encoder(codec: VideoCodec, encoder: Encoder) -> &'static str {
    use Encoder::*;
    match (codec, encoder) {
        (VideoCodec::H264, Nvenc) => "h264_nvenc",
        (VideoCodec::H264, Qsv) => "h264_qsv",
        (VideoCodec::H264, Vaapi) => "h264_vaapi",
        (VideoCodec::H264, _) => "libx264",
        (VideoCodec::Hevc, Nvenc) => "hevc_nvenc",
        (VideoCodec::Hevc, Qsv) => "hevc_qsv",
        (VideoCodec::Hevc, Vaapi) => "hevc_vaapi",
        (VideoCodec::Hevc, _) => "libx265",
        (VideoCodec::Av1, Nvenc) => "av1_nvenc",
        (VideoCodec::Av1, Qsv) => "av1_qsv",
        (VideoCodec::Av1, Vaapi) => "av1_vaapi",
        (VideoCodec::Av1, _) => "libsvtav1",
    }
}

/// Runs ffmpeg, remembering which encoders work on this machine.
#[derive(Default)]
pub struct Transcoder {
    works: Mutex<HashMap<(Encoder, &'static str), bool>>,
}

impl Transcoder {
    /// The encoder to use: the chosen one if it works, else software.
    pub async fn encoder(&self, cfg: &Transcode) -> Encoder {
        let tries: &[Encoder] = match cfg.encoder {
            Encoder::Auto => &[Encoder::Nvenc, Encoder::Qsv, Encoder::Vaapi],
            Encoder::Software => &[],
            Encoder::Nvenc => &[Encoder::Nvenc],
            Encoder::Qsv => &[Encoder::Qsv],
            Encoder::Vaapi => &[Encoder::Vaapi],
        };
        for &e in tries {
            if self.works(cfg, e).await {
                return e;
            }
        }
        if !matches!(cfg.encoder, Encoder::Auto | Encoder::Software) {
            warn!(
                "{:?} doesn't work on this machine; using software",
                cfg.encoder
            );
        }
        Encoder::Software
    }

    /// Encode a second of nothing to find out.
    async fn works(&self, cfg: &Transcode, e: Encoder) -> bool {
        let key = (e, ffmpeg_encoder(cfg.codec, e));
        if let Some(&known) = self.works.lock().unwrap().get(&key) {
            return known;
        }
        let mut args: Vec<String> = Vec::new();
        let mut push = |a: &[&str]| args.extend(a.iter().map(|s| s.to_string()));
        push(&["-hide_banner", "-nostdin", "-v", "error"]);
        if e == Encoder::Vaapi {
            push(&["-vaapi_device", "/dev/dri/renderD128"]);
        }
        push(&["-f", "lavfi", "-i", "color=c=gray:s=640x360:r=25:d=1"]);
        let test = Encode {
            width: 640,
            height: 360,
            scale: false,
            deinterlace: false,
            tonemap: false,
            max_kbps: 2000,
        };
        push(&["-vf", &filters(&test, cfg, e)]);
        push_encoder(&mut push, &test, cfg, e);
        push(&["-f", "null", "-"]);
        let run = Command::new("ffmpeg")
            .args(&args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        let ok = matches!(
            tokio::time::timeout(Duration::from_secs(30), run).await,
            Ok(Ok(o)) if o.status.success()
        );
        info!(
            "encoder {}: {}",
            key.1,
            if ok { "works" } else { "not available" }
        );
        self.works.lock().unwrap().insert(key, ok);
        ok
    }

    /// Convert `input` to `output`. `progress` gets 0 to 1.
    pub async fn run(
        &self,
        input: &Path,
        output: &Path,
        info: &Info,
        plan: &Plan,
        cfg: &Transcode,
        progress: impl Fn(f64),
    ) -> Result<Info> {
        let encoder = match plan.encode {
            Some(_) => self.encoder(cfg).await,
            None => Encoder::Software,
        };
        let first = ffmpeg(
            arguments(plan, cfg, encoder, input, output),
            info.duration,
            &progress,
        )
        .await;
        if let Err(e) = first {
            if encoder == Encoder::Software {
                return Err(e);
            }
            // Drivers fail on odd input, or run out of sessions.
            warn!(
                "{encoder:?} failed on {}, trying software: {e:#}",
                input.display()
            );
            ffmpeg(
                arguments(plan, cfg, Encoder::Software, input, output),
                info.duration,
                &progress,
            )
            .await?;
        }
        let result = check(output, info).await?;
        // A heavy but playable file that didn't get smaller: just copy it.
        if plan.encode.is_some() && plan.copyable && result.size >= info.size {
            info!(
                "encoding {} saved nothing; copying the video",
                input.display()
            );
            let copy = Plan {
                encode: None,
                ..plan.clone()
            };
            ffmpeg(
                arguments(&copy, cfg, Encoder::Software, input, output),
                info.duration,
                &progress,
            )
            .await?;
            return check(output, info).await;
        }
        Ok(result)
    }
}

/// The converted file must be whole: same length, with video and audio.
async fn check(output: &Path, source: &Info) -> Result<Info> {
    let made = probe(output).await.context("checking the converted file")?;
    if made.video.is_none() || made.audio.is_empty() != source.audio.is_empty() {
        return Err(Unreadable("the converted file lost its video or audio".into()).into());
    }
    let slack = (source.duration * 0.02).max(1.0);
    if source.duration > 0.0 && made.duration < source.duration - slack {
        return Err(Unreadable(format!(
            "the converted file is cut short ({:.0} of {:.0} s): the source is damaged",
            made.duration, source.duration
        ))
        .into());
    }
    Ok(made)
}

/// A file ffmpeg can't make sense of, as opposed to trouble with ffmpeg or
/// the disk.
#[derive(Debug)]
pub struct Unreadable(pub String);

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unreadable {}

async fn ffmpeg(
    args: Vec<std::ffi::OsString>,
    duration: f64,
    progress: &impl Fn(f64),
) -> Result<()> {
    tracing::debug!("ffmpeg {args:?}");
    // At low priority: Plex may be transcoding for someone right now.
    let mut child = Command::new("nice")
        .args(["-n", "10", "ffmpeg"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("running ffmpeg")?;
    let mut lines = BufReader::new(child.stdout.take().context("no stdout")?).lines();
    let mut stderr = child.stderr.take().context("no stderr")?;
    // Damaged files can log a line per frame: keep the end only.
    let errors = tokio::spawn(async move {
        let mut tail = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = stderr.read(&mut buf).await {
            tail.extend_from_slice(&buf[..n]);
            if tail.len() > 16_384 {
                tail.drain(..tail.len() - 8192);
            }
        }
        String::from_utf8_lossy(&tail).into_owned()
    });
    let mut last = (String::new(), tokio::time::Instant::now());
    loop {
        let line = match tokio::time::timeout_at(last.1 + STALL, lines.next_line()).await {
            Ok(l) => l?,
            Err(_) => {
                let _ = child.kill().await;
                bail!("ffmpeg got stuck");
            }
        };
        let Some(line) = line else { break };
        if let Some(us) = line.strip_prefix("out_time_us=") {
            // It keeps reporting even when it doesn't advance.
            if us != last.0 {
                last = (us.to_owned(), tokio::time::Instant::now());
            }
            if let Ok(us) = us.parse::<f64>()
                && duration > 0.0
            {
                progress((us / 1e6 / duration).clamp(0.0, 1.0));
            }
        } else if last.1.elapsed() > STALL {
            let _ = child.kill().await;
            bail!("ffmpeg got stuck");
        }
    }
    let status = child.wait().await?;
    let errors = errors.await.unwrap_or_default();
    if !status.success() {
        let e = format!("ffmpeg failed ({status}): {}", last_line(&errors));
        // `nice` exits with 126 or 127 when it can't run it; no code means
        // it was killed (out of memory, or shutting down).
        if matches!(status.code(), None | Some(126 | 127)) {
            bail!(e);
        }
        return Err(Unreadable(e).into());
    }
    Ok(())
}

fn last_line(s: &str) -> &str {
    s.trim().lines().last().unwrap_or("no message").trim()
}

/// Save text subtitle track `index` of `input` as SRT.
pub async fn extract_subtitle(input: &Path, index: u32, output: &Path) -> Result<()> {
    let run = Command::new("ffmpeg")
        .args(["-hide_banner", "-nostdin", "-y", "-v", "error", "-i"])
        .arg(file_arg(input))
        .args(["-map", &format!("0:{index}"), "-c:s", "srt", "-f", "srt"])
        .arg(file_arg(output))
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(30 * 60), run)
        .await
        .map_err(|_| anyhow!("ffmpeg got stuck"))??;
    if !out.status.success() {
        bail!("{}", last_line(&String::from_utf8_lossy(&out.stderr)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hd() -> Info {
        Info {
            duration: 6000.0,
            size: 3_000_000_000,
            video: Some(Video {
                index: 0,
                codec: "h264".into(),
                level: 41,
                width: 1920,
                height: 800,
                pix_fmt: "yuv420p".into(),
                kbps: Some(4000),
                ..Video::default()
            }),
            audio: vec![Audio {
                index: 1,
                codec: "aac".into(),
                channels: 2,
                lang: Some("en"),
                default: true,
                extra: false,
            }],
            subtitles: vec![],
        }
    }

    fn text(p: &Plan, cfg: &Transcode, e: Encoder) -> String {
        arguments(p, cfg, e, Path::new("/in.mkv"), Path::new("/out.mp4"))
            .iter()
            .map(|s| s.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn copies_what_is_fine() {
        let cfg = Transcode::default();
        let p = plan(&hd(), &cfg, Some("en")).unwrap();
        assert_eq!(p.encode, None);
        assert_eq!(p.audio.len(), 1);
        assert_eq!(p.audio[0].kind, AudioKind::Copy);
        let t = text(&p, &cfg, Encoder::Software);
        assert!(t.contains("-c:v copy") && t.contains("+faststart") && !t.contains("-vf"));
    }

    #[test]
    fn encodes_what_is_not() {
        let cfg = Transcode::default();
        let with = |f: &dyn Fn(&mut Video)| {
            let mut i = hd();
            f(i.video.as_mut().unwrap());
            plan(&i, &cfg, None).unwrap()
        };
        let p = with(&|v| v.codec = "hevc".into());
        assert!(p.encode.is_some() && !p.copyable);
        let p = with(&|v| v.kbps = Some(20_000));
        assert!(p.encode.is_some() && p.copyable);
        let p = with(&|v| v.pix_fmt = "yuv420p10le".into());
        assert!(!p.copyable);

        let p = with(&|v| {
            (v.width, v.height, v.hdr) = (3840, 1600, true);
            v.codec = "hevc".into();
        });
        let e = p.encode.clone().unwrap();
        assert_eq!(
            (e.width, e.height, e.scale, e.tonemap),
            (1920, 800, true, true)
        );
        let t = text(&p, &cfg, Encoder::Software);
        assert!(t.contains("tonemap") && t.contains("scale=1920:800"));
        assert!(t.contains("libx264") && t.contains("-level:v 4.1"));
        assert!(text(&p, &cfg, Encoder::Vaapi).contains("hwupload"));

        let mut i = hd();
        i.video.as_mut().unwrap().dolby_vision = Some(5);
        assert!(plan(&i, &cfg, None).is_err());
        i.video = None;
        assert!(plan(&i, &cfg, None).is_err());
    }

    #[test]
    fn picks_audio() {
        let cfg = Transcode::default();
        let track = |index, codec: &str, channels, lang, extra| Audio {
            index,
            codec: codec.into(),
            channels,
            lang,
            default: index == 1,
            extra,
        };
        let mut i = hd();
        i.audio = vec![
            track(1, "dts", 6, Some("ja"), false),
            track(2, "truehd", 8, Some("en"), false),
            track(3, "ac3", 2, Some("en"), true),
            track(4, "ac3", 6, Some("fr"), false),
        ];
        let out = |i: &Info, original| {
            plan(i, &cfg, original)
                .unwrap()
                .audio
                .iter()
                .map(|a| (a.index, a.kind))
                .collect::<Vec<_>>()
        };
        use AudioKind::*;
        assert_eq!(
            out(&i, Some("ja")),
            [(2, Stereo), (2, Surround), (1, Stereo)]
        );
        // Only languages nobody asked for: keep the default one.
        i.audio = vec![
            track(1, "ac3", 6, Some("fr"), false),
            track(2, "aac", 2, Some("de"), false),
        ];
        assert_eq!(out(&i, None), [(1, Stereo), (1, Copy)]);
        i.audio = vec![track(1, "mp3", 2, None, false)];
        assert_eq!(out(&i, Some("en")), [(1, Stereo)]);
        i.audio.clear();
        assert_eq!(out(&i, None), []);
    }

    #[test]
    fn reads_ffprobe() {
        let v = json!({
            "format": { "duration": "100.0", "size": "10000000" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "mjpeg", "disposition": { "attached_pic": 1 } },
                { "index": 1, "codec_type": "video", "codec_name": "hevc", "width": 3840, "height": 2160,
                  "pix_fmt": "yuv420p10le", "color_transfer": "smpte2084", "sample_aspect_ratio": "1:1",
                  "side_data_list": [{ "dv_profile": 8 }] },
                { "index": 2, "codec_type": "audio", "codec_name": "ac3", "channels": 6, "bit_rate": "448000",
                  "tags": { "language": "eng" }, "disposition": { "default": 1 } },
                { "index": 3, "codec_type": "subtitle", "codec_name": "subrip",
                  "tags": { "language": "eng", "title": "English (SDH)" } }
            ]
        });
        let i = read_probe(&v);
        let video = i.video.unwrap();
        assert_eq!(
            (video.index, video.hdr, video.dolby_vision),
            (1, true, Some(8))
        );
        assert_eq!(video.kbps, Some(800 - 448));
        assert_eq!(i.audio[0].lang, Some("en"));
        assert!(i.subtitles[0].hearing_impaired && i.subtitles[0].is_text());
    }

    #[test]
    fn conversions_dont_grow_a_file() {
        assert_eq!(no_bigger(8000, 40_000), 8000);
        assert_eq!(no_bigger(8000, 4000), 3600);
        assert_eq!(no_bigger(8000, 500), 2000);
    }

    /// Needs ffmpeg.
    #[tokio::test]
    async fn converts_a_real_file() {
        let dir = std::env::temp_dir().join(format!("plexstream-media-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src, out) = (dir.join("in: 1.mkv"), dir.join("out.mp4"));
        let made = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y"])
            .args(["-f", "lavfi", "-i", "testsrc2=s=2560x1440:r=10:d=6"])
            .args(["-f", "lavfi", "-i", "sine=d=6"])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p10le",
            ])
            .args([
                "-c:a",
                "flac",
                "-ac",
                "6",
                "-metadata:s:a:0",
                "language=eng",
            ])
            .arg(file_arg(&src))
            .status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("skipped: no ffmpeg");
            return;
        }
        let cfg = Transcode {
            encoder: Encoder::Software,
            ..Transcode::default()
        };
        let info = probe(&src).await.unwrap();
        let p = plan(&info, &cfg, None).unwrap();
        let seen = Mutex::new(0.0f64);
        let got = Transcoder::default()
            .run(&src, &out, &info, &p, &cfg, |v| *seen.lock().unwrap() = v)
            .await
            .unwrap();
        let v = got.video.unwrap();
        assert_eq!((v.codec.as_str(), v.pix_fmt.as_str()), ("h264", "yuv420p"));
        assert_eq!((v.width, v.height), (1920, 1080));
        let audio: Vec<_> = got
            .audio
            .iter()
            .map(|a| (a.codec.as_str(), a.channels, a.lang))
            .collect();
        assert_eq!(audio, [("aac", 2, Some("en")), ("ac3", 6, Some("en"))]);
        assert!(*seen.lock().unwrap() > 0.5);

        // A truncated source is noticed.
        let bytes = std::fs::read(&src).unwrap();
        std::fs::write(&src, &bytes[..bytes.len() / 3]).unwrap();
        let r = Transcoder::default()
            .run(&src, &out, &info, &p, &cfg, |_| {})
            .await;
        assert!(r.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
