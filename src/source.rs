//! Reads a rectangle of every frame through the ffmpeg command, converted to
//! AviUtl's PIXEL_YC scale.
//!
//! ffmpeg only crops; chroma is upsampled here the way AviUtl sees it, since
//! the chroma of the logo is only as good as that interpolation:
//! horizontally the samples sit on the even pixels and the odd pixels take the
//! mean of their neighbours (AviUtl's YUY2 -> YC48), vertically 4:2:0 is
//! interpolated within each field for interlaced material.

use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// A command for `ffmpeg` or `ffprobe`: a copy next to our own executable or
/// in an `ffmpeg` folder beside it (as the Windows package ships it), else
/// whatever PATH finds. On Windows it never opens a console window.
pub fn tool(name: &str) -> Command {
    let exe = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    let beside = dir.and_then(|d| [d.join(&exe), d.join("ffmpeg").join(&exe)].into_iter().find(|p| p.is_file()));
    #[allow(unused_mut)]
    let mut cmd = Command::new(beside.unwrap_or_else(|| exe.into()));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Clone, Debug)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub frame_rate: f64,
    /// Seconds; 0 when the container does not say.
    pub duration: f64,
    /// The container's start time in seconds: what every time given here
    /// is counted from.
    pub start_time: f64,
    pub pix_fmt: String,
    pub interlaced: bool,
}

pub fn probe(path: &Path) -> io::Result<VideoInfo> {
    let out = tool("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,avg_frame_rate,r_frame_rate,pix_fmt,field_order:format=duration,start_time",
            "-of",
            "default=nw=1",
        ])
        .arg(path)
        .output()
        .map_err(|e| io::Error::other(format!("cannot run ffprobe (put ffmpeg and ffprobe on PATH or next to this program): {e}")))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut info = VideoInfo { width: 0, height: 0, frame_rate: 0.0, duration: 0.0, start_time: 0.0, pix_fmt: String::new(), interlaced: false };
    let rate = |s: &str| -> f64 {
        let mut it = s.split('/');
        let n: f64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        let d: f64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(1.0);
        if d > 0.0 { n / d } else { 0.0 }
    };
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "width" => info.width = v.parse().unwrap_or(0),
            "height" => info.height = v.parse().unwrap_or(0),
            "r_frame_rate" if info.frame_rate == 0.0 => info.frame_rate = rate(v),
            "avg_frame_rate" if rate(v) > 0.0 => info.frame_rate = rate(v),
            "pix_fmt" => info.pix_fmt = v.to_string(),
            "duration" => info.duration = v.parse().unwrap_or(0.0),
            "start_time" => info.start_time = v.parse().unwrap_or(0.0),
            "field_order" => info.interlaced = matches!(v, "tt" | "bb" | "tb" | "bt"),
            _ => {}
        }
    }
    if info.width == 0 || info.height == 0 {
        return Err(io::Error::other(format!("ffprobe found no video stream in {}", path.display())));
    }
    Ok(info)
}

/// Seconds decoded and thrown away before a seek target, so the frame there
/// has its references (a seek into MPEG-2 can land past the I picture).
const PRE_ROLL: f64 = 2.0;

/// Reads from `start` seconds for `duration`: options before the input, a
/// filter to put first in the chain, and options after the input.
///
/// Frames are picked by their own timestamps, kept as they are in the file
/// (-copyts), less the container's start time. ffmpeg's -ss after the input
/// does not keep to that clock: near the beginning of a broadcast recording
/// the seek before the input is dropped and the frames come out up to a
/// second early, and elsewhere still some frames early. trim, unlike
/// select, also ends the decoding at the end of the range.
fn window_args(info: &VideoInfo, start: Option<f64>, duration: Option<f64>) -> (Vec<String>, Option<String>, Vec<String>) {
    // Half a millisecond early, so a frame exactly on the edge counts.
    const EDGE: f64 = 0.0005;
    match start {
        Some(s) => {
            let s = s.max(0.0);
            let from = info.start_time + s - EDGE;
            let pick = match duration {
                Some(d) => format!("trim=start={from:.6}:end={:.6}", from + d),
                None => format!("trim=start={from:.6}"),
            };
            let input = vec!["-ss".into(), format!("{:.3}", (s - PRE_ROLL).max(0.0)), "-copyts".into()];
            (input, Some(pick), Vec::new())
        }
        None => (Vec::new(), None, duration.map(|d| vec!["-t".into(), format!("{d:.3}")]).unwrap_or_default()),
    }
}

/// The time in the file of the first picture that decodes: frame 0, as
/// AviSynth counts (the pictures before it at the start of a recording
/// refer to ones that are not there).
pub fn first_picture(path: &Path) -> io::Result<f64> {
    let out = tool("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-read_intervals", "%+#60", "-show_entries", "frame=pts_time", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .map_err(|e| io::Error::other(format!("cannot run ffprobe: {e}")))?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.trim().trim_end_matches(',').parse().ok())
        .ok_or_else(|| io::Error::other(format!("no picture decodes at the start of {}", path.display())))
}

/// The frame at `at` seconds (counted from the container's start, as all
/// times here are), numbered by the clock from the picture at `first`.
pub fn clock_frame(info: &VideoInfo, first: f64, at: f64) -> u64 {
    ((info.start_time + at - first) * info.frame_rate).round().max(0.0) as u64
}

/// A frame rate as ffmpeg takes it: the NTSC rates as fractions.
fn rate_text(fps: f64) -> String {
    for (n, d) in [(24000, 1001), (30000, 1001), (60000, 1001)] {
        if (fps - n as f64 / d as f64).abs() < 1e-3 {
            return format!("{n}/{d}");
        }
    }
    format!("{fps:.6}")
}

/// The matrix AviUtl would pick for this picture: BT.709 from 720 lines up.
pub fn is_hd(info: &VideoInfo) -> bool {
    info.height >= 720
}

/// One whole frame at `at` seconds as packed RGB, for display.
pub fn grab_rgb(path: &Path, info: &VideoInfo, at: f64) -> io::Result<Vec<u8>> {
    let matrix = if is_hd(info) { "bt709" } else { "bt601" };
    let (input, pick, _) = window_args(info, Some(at), None);
    let mut vf = format!("scale=in_color_matrix={matrix}:in_range=tv:out_range=pc:flags=bilinear,format=rgb24");
    if let Some(p) = pick {
        vf = format!("{p},{vf}");
    }
    let out = tool("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        .args(input)
        .arg("-noautorotate")
        .arg("-i")
        .arg(path)
        .args(["-map", "0:v:0", "-frames:v", "1", "-an", "-sn", "-dn", "-fps_mode", "passthrough"])
        .args(["-vf", &vf])
        .args(["-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| io::Error::other(format!("cannot run ffmpeg: {e}")))?;
    let want = (info.width * info.height * 3) as usize;
    if out.stdout.len() < want {
        return Err(io::Error::other(format!("no frame at {at:.3}s")));
    }
    let mut v = out.stdout;
    v.truncate(want);
    Ok(v)
}

/// Frame `n` (counted from `start`, or from the beginning) as packed RGB,
/// for display: picked by number, as the moving-logo analysis counts them.
pub fn grab_rgb_frame(path: &Path, info: &VideoInfo, start: Option<f64>, n: u64) -> io::Result<Vec<u8>> {
    let matrix = if is_hd(info) { "bt709" } else { "bt601" };
    let (input, pick, _) = window_args(info, start, None);
    let mut cmd = tool("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    cmd.args(input);
    cmd.arg("-noautorotate").arg("-i").arg(path);
    let mut vf = format!("select='eq(n\\,{n})',scale=in_color_matrix={matrix}:in_range=tv:out_range=pc:flags=bilinear,format=rgb24");
    if let Some(p) = pick {
        vf = format!("{p},{vf}");
    }
    let out = cmd
        .args(["-map", "0:v:0", "-an", "-sn", "-dn", "-vf", &vf, "-fps_mode", "passthrough", "-frames:v", "1"])
        .args(["-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| io::Error::other(format!("cannot run ffmpeg: {e}")))?;
    let want = (info.width * info.height * 3) as usize;
    if out.stdout.len() < want {
        return Err(io::Error::other(format!("no frame {n}")));
    }
    let mut v = out.stdout;
    v.truncate(want);
    Ok(v)
}

/// One frame of the rectangle, planar Y/Cb/Cr in PIXEL_YC units.
pub struct Frame {
    pub y: Vec<i16>,
    pub cb: Vec<i16>,
    pub cr: Vec<i16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scan {
    Auto,
    Progressive,
    Interlaced,
}

pub struct ReadOptions {
    pub start: Option<f64>,
    pub duration: Option<f64>,
    pub step: u32,
    pub threads: u32,
    pub scan: Scan,
    /// One frame per frame of time rather than per picture: a picture
    /// that repeats a field (shown for a frame and a half) is sometimes
    /// handed over twice, so frame numbers follow the clock.
    pub on_the_clock: bool,
}

impl ReadOptions {
    /// A range that can be read: from no earlier than the beginning, and
    /// ending after it starts.
    pub fn check(&self) -> Result<(), String> {
        if self.start.is_some_and(|s| !(s.is_finite() && s >= 0.0)) {
            return Err("範囲の始まりは 0 秒以降にしてください".into());
        }
        if self.duration.is_some_and(|d| !(d.is_finite() && d > 0.0)) {
            return Err("範囲の終わりは始まりより後にしてください".into());
        }
        Ok(())
    }
}

pub struct Reader {
    child: Child,
    stdout: BufReader<ChildStdout>,
    /// ffmpeg's last messages, and the thread that reads them.
    errors: Arc<Mutex<Vec<String>>>,
    drain: Option<JoinHandle<()>>,
    rect: Rect,
    /// The area ffmpeg hands over: the rectangle plus a margin for the
    /// chroma interpolation, aligned so chroma rows keep their parity.
    area: Rect,
    /// Chroma subsampling shifts.
    sx: u32,
    sy: u32,
    /// 2 bytes per sample instead of 1.
    wide: bool,
    /// Value of one 8-bit level in the samples ffmpeg writes.
    unit: f64,
    interlaced: bool,
    buf: Vec<u8>,
}

impl Reader {
    pub fn open(path: &Path, info: &VideoInfo, rect: Rect, opt: &ReadOptions) -> io::Result<Reader> {
        let (right, bottom) = (rect.x as u64 + rect.w as u64, rect.y as u64 + rect.h as u64);
        if rect.w == 0 || rect.h == 0 || right > info.width as u64 || bottom > info.height as u64 {
            return Err(io::Error::other(format!(
                "rectangle {}x{}+{}+{} lies outside the {}x{} picture",
                rect.w, rect.h, rect.x, rect.y, info.width, info.height
            )));
        }
        let pf = info.pix_fmt.as_str();
        let (sx, sy) = if pf.starts_with("yuv420") || pf.starts_with("yuvj420") || pf.starts_with("nv12") || pf.starts_with("p010") {
            (1, 1)
        } else if pf.starts_with("yuv422") || pf.starts_with("yuvj422") {
            (1, 0)
        } else {
            (0, 0)
        };
        // More than 8 bits: yuv420p10le and the like, or p010/p210/p410
        // (not nv12, whose 12 is not a depth).
        let high = ["p9", "p10", "p12", "p14", "p16"].iter().any(|d| pf.contains(d))
            || ["p0", "p2", "p4"].iter().any(|d| pf.starts_with(d));
        let out_fmt = match (sx, sy, high) {
            (1, 1, false) => "yuv420p",
            (1, 0, false) => "yuv422p",
            (_, _, false) => "yuv444p",
            (1, 1, true) => "yuv420p16le",
            (1, 0, true) => "yuv422p16le",
            (_, _, true) => "yuv444p16le",
        };
        let (wide, unit) = if high { (true, 256.0) } else { (false, 1.0) };
        let interlaced = match opt.scan {
            Scan::Auto => info.interlaced && sy == 1,
            Scan::Progressive => false,
            Scan::Interlaced => sy == 1,
        };
        // Margin of two luma pixels each way; rows aligned to 4 so the field
        // parity of chroma rows survives the crop.
        let ax = (rect.x.saturating_sub(2)) & !1;
        let ay = (rect.y.saturating_sub(4)) & !3;
        let ar = (rect.x + rect.w + 2).min(info.width);
        let ab = (rect.y + rect.h + 4).min(info.height);
        let aw = ((ar - ax + 1) & !1).min(info.width - ax);
        let ah = ((ab - ay + 3) & !3).min(info.height - ay);
        let area = Rect { x: ax, y: ay, w: aw, h: ah };
        let mut vf = format!("crop={aw}:{ah}:{ax}:{ay}:exact=1,format={out_fmt}");
        if opt.on_the_clock && info.frame_rate > 0.0 {
            // A grid of frames from the first picture that decodes: the
            // first one read, or, with a start, laid from that picture's
            // time in the file's own clock (-copyts).
            let rate = rate_text(info.frame_rate);
            vf = match opt.start {
                None => format!("{vf},fps=fps={rate}"),
                Some(s) => {
                    let first = first_picture(path)?;
                    let origin = first + clock_frame(info, first, s) as f64 / info.frame_rate;
                    format!("{vf},fps=fps={rate}:start_time={origin:.6}")
                }
            };
        }
        if opt.step > 1 {
            vf = format!("select='not(mod(n\\,{}))',{vf}", opt.step);
        }
        let (input, pick, output) = window_args(info, opt.start, opt.duration);
        if let Some(p) = pick {
            vf = format!("{p},{vf}");
        }
        let mut cmd = tool("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
        cmd.args(["-threads", &opt.threads.to_string()]);
        cmd.args(input);
        cmd.arg("-noautorotate").arg("-i").arg(path);
        cmd.args(output);
        cmd.args(["-map", "0:v:0", "-an", "-sn", "-dn", "-vf", &vf, "-fps_mode", "passthrough"]);
        cmd.args(["-f", "rawvideo", "pipe:1"]);
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| io::Error::other(format!("cannot run ffmpeg: {e}")))?;
        let stdout = BufReader::with_capacity(1 << 20, child.stdout.take().unwrap());
        // ffmpeg's messages still reach our stderr as before; the last few
        // are kept to explain a failure (the window has no console).
        let errors = Arc::new(Mutex::new(Vec::new()));
        let stderr = child.stderr.take().unwrap();
        let keep = Arc::clone(&errors);
        let drain = std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("{line}");
                let mut k = keep.lock().unwrap();
                if k.len() == 8 {
                    k.remove(0);
                }
                k.push(line);
            }
        });
        let (cw, ch) = (aw.div_ceil(1 << sx), ah.div_ceil(1 << sy));
        let bytes = (aw * ah + 2 * cw * ch) as usize * if wide { 2 } else { 1 };
        Ok(Reader { child, stdout, errors, drain: Some(drain), rect, area, sx, sy, wide, unit, interlaced, buf: vec![0; bytes] })
    }

    /// At the end of the output: an error if ffmpeg failed or stopped in
    /// the middle of a frame, with what it said.
    fn finish(&mut self, partial: bool) -> io::Result<()> {
        let status = self.child.wait()?;
        if let Some(d) = self.drain.take() {
            let _ = d.join();
        }
        if status.success() && !partial {
            return Ok(());
        }
        let said = self.errors.lock().unwrap().join("\n");
        let what = if status.success() { "ffmpeg stopped in the middle of a frame".to_string() } else { format!("ffmpeg failed ({status})") };
        Err(io::Error::other(if said.is_empty() { what } else { format!("{what}: {said}") }))
    }

    pub fn next_frame(&mut self) -> io::Result<Option<Frame>> {
        let mut got = 0;
        while got < self.buf.len() {
            match self.stdout.read(&mut self.buf[got..]) {
                Ok(0) => {
                    self.finish(got > 0)?;
                    return Ok(None);
                }
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        let (aw, ah) = (self.area.w as usize, self.area.h as usize);
        let (cw, ch) = (aw.div_ceil(1 << self.sx), ah.div_ceil(1 << self.sy));
        let get = |i: usize| -> f64 {
            if self.wide {
                u16::from_le_bytes([self.buf[i * 2], self.buf[i * 2 + 1]]) as f64 / self.unit
            } else {
                self.buf[i] as f64
            }
        };
        let (ox, oy) = ((self.rect.x - self.area.x) as usize, (self.rect.y - self.area.y) as usize);
        let (w, h) = (self.rect.w as usize, self.rect.h as usize);
        // AviUtl's YUY2 -> PIXEL_YC: y = (Y-16)*4096/219, c = (C-128)*4096/224.
        let luma = |v: f64| ((v - 16.0) * (4096.0 / 219.0)).round() as i16;
        let chroma = |v: f64| ((v - 128.0) * (4096.0 / 224.0)).round() as i16;
        let mut y = Vec::with_capacity(w * h);
        for r in 0..h {
            for c in 0..w {
                y.push(luma(get((oy + r) * aw + ox + c)));
            }
        }
        let mut planes = [Vec::with_capacity(w * h), Vec::with_capacity(w * h)];
        for (p, out) in planes.iter_mut().enumerate() {
            let base = aw * ah + p * cw * ch;
            let at = |cx: usize, cy: usize| get(base + cy.min(ch - 1) * cw + cx.min(cw - 1));
            for r in 0..h {
                let ly = oy + r;
                // Vertical position as two chroma rows and a weight.
                let (r0, r1, t) = if self.sy == 0 {
                    (ly, ly, 0.0)
                } else if self.interlaced {
                    // Field f holds chroma rows 2k+f, sited a quarter (top)
                    // or three quarters (bottom) between its luma rows 2k, 2k+1.
                    let f = ly & 1;
                    let fl = (ly >> 1) as f64;
                    let pos = (fl - if f == 0 { 0.25 } else { 0.75 }) / 2.0;
                    let k0 = pos.floor().max(0.0);
                    let t = (pos - k0).clamp(0.0, 1.0);
                    let k0 = k0 as usize;
                    // At the bottom of the picture, the last row of the
                    // same field rather than one of the other.
                    let last = if ch > f { ch - 1 - ((ch - 1 + f) & 1) } else { ch - 1 };
                    ((2 * k0 + f).min(last), (2 * (k0 + 1) + f).min(last), t)
                } else {
                    // MPEG-2 progressive: chroma between luma rows 2k, 2k+1.
                    let pos = (ly as f64 - 0.5) / 2.0;
                    let k0 = pos.floor().max(0.0);
                    let t = (pos - k0).clamp(0.0, 1.0);
                    (k0 as usize, k0 as usize + 1, t)
                };
                let row = |cx: usize| at(cx, r0) * (1.0 - t) + at(cx, r1) * t;
                for c in 0..w {
                    let lx = ox + c;
                    let v = if self.sx == 0 {
                        row(lx)
                    } else if lx & 1 == 0 {
                        row(lx >> 1)
                    } else {
                        (row(lx >> 1) + row((lx >> 1) + 1)) / 2.0
                    };
                    out.push(chroma(v));
                }
            }
        }
        let [cb, cr] = planes;
        Ok(Some(Frame { y, cb, cr }))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
