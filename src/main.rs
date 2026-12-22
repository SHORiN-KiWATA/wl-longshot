mod capture;
mod stitch;

use capture::{
    FrameCapturer, OverlayConfig, PreviewConfig, PreviewCropDrag, PreviewCropEdge, PreviewOptions,
    Rect, parse_color,
};
use image::{
    ExtendedColorType, ImageEncoder, ImageFormat,
    codecs::png::{CompressionType, FilterType, PngEncoder},
    imageops::{self, FilterType as ResizeFilterType},
};
use std::env;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use stitch::{Edge, Image, StitchResult, StitchStatus, Stitcher};

const APP_NAME: &str = "wl-longshot";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_FPS: u32 = 60;
const PREVIEW_UI_TICK: Duration = Duration::from_millis(8);
const STOP_MENU_ATTEMPTS: u32 = 10;
const CLIPBOARD_MAX_PIXELS: u64 = 24_000_000;
const CLIPBOARD_MAX_HEIGHT: u32 = 16_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Backend {
    Frame,
    Grim,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GrimMode {
    Auto,
    Manual,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ControlMode {
    Stdin,
    Menu,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GrimAction {
    Next,
    Finish,
    Abort,
}

#[derive(Clone, Copy)]
struct UiText {
    capture_next: &'static str,
    finish: &'static str,
    abort: &'static str,
    stop: &'static str,
    recording: &'static str,
    grim_mode: &'static str,
}

#[derive(Debug)]
struct Config {
    output: Option<String>,
    geometry: Option<String>,
    backend: Backend,
    fps: u32,
    copy: bool,
    open: bool,
    edit: bool,
    debug_dir: Option<PathBuf>,
    debug_timing: bool,
    show_border: bool,
    border_color: Option<[u8; 3]>,
    preview: bool,
    preview_width: u32,
    stream: Option<PathBuf>,
    stream_keep_frames: bool,
    stream_every: usize,
    grim_mode: GrimMode,
    grim_fixed_width: bool,
    grim_dedup: bool,
    control: ControlMode,
    menu_cmd: Option<String>,
}

#[derive(Debug, Default)]
struct TimingStats {
    capture: Duration,
    stitch: Duration,
    write_png: Duration,
    post_process: Duration,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let config = parse_args(env::args().skip(1).collect())?;
    let output_path = match &config.output {
        Some(output) if output == "-" => OutputTarget::Stdout,
        Some(output) => OutputTarget::File(PathBuf::from(output)),
        None => OutputTarget::File(default_output_path()?),
    };

    match config.backend {
        Backend::Frame => run_frame_backend(&config, &output_path),
        Backend::Grim => run_grim_backend(&config, &output_path),
    }
}

enum OutputTarget {
    File(PathBuf),
    Stdout,
}

/// What the preview shows of the stitched image.
#[derive(Debug)]
struct PreviewView {
    zoomed: bool,
    scrub_pos: u32,
    following: bool,
    frame_len: u32,
    edge: Option<Edge>,
    capture_pos: u32,
    capture_len: u32,
    crop_top: u32,
    crop_bottom: u32,
}

impl Default for PreviewView {
    fn default() -> Self {
        Self {
            zoomed: false,
            scrub_pos: 0,
            following: true,
            frame_len: 0,
            edge: None,
            capture_pos: 0,
            capture_len: 0,
            crop_top: 0,
            crop_bottom: 0,
        }
    }
}

impl PreviewView {
    /// Moves on to a new frame; `height` is that of the stitched image.
    fn follow(&mut self, outcome: StitchResult, height: u32) {
        self.capture_pos = (outcome.position.max(0) as u32).min(height.saturating_sub(1));
        self.capture_len = outcome.frame_len;
        if !outcome.accepted() {
            return;
        }
        self.following = true;
        self.scrub_pos = self.capture_pos;
        self.frame_len = outcome.frame_len;
        self.edge = outcome.edge;
        // A cut stays at the same content while the image grows behind it.
        match outcome.edge {
            Some(Edge::Start) if self.crop_top > 0 => self.crop_top += outcome.added,
            Some(Edge::End) if self.crop_bottom > 0 => self.crop_bottom += outcome.added,
            _ => {}
        }
    }

    /// Scrolls by a wheel movement; `visible` is the number of rows in view.
    fn scroll(&mut self, delta: f32, visible: u32, height: u32) {
        let notches = (delta.abs() / 15.0).max(0.6);
        let amount = (notches * (visible / 5).max(24) as f32).round() as u32;
        self.scrub_pos = if delta < 0.0 {
            self.scrub_pos.saturating_sub(amount)
        } else {
            self.scrub_pos.saturating_add(amount)
        }
        .min(height.saturating_sub(1));
        self.following = false;
    }

    fn drag_crop(&mut self, height: u32, drag: PreviewCropDrag) {
        match drag.edge {
            PreviewCropEdge::Top => {
                self.crop_top = drag
                    .source_y
                    .min(height.saturating_sub(self.crop_bottom + 1));
            }
            PreviewCropEdge::Bottom => {
                let bottom = drag.source_y.max(self.crop_top + 1).min(height);
                self.crop_bottom = height - bottom;
            }
        }
    }

    fn options(&self, width: u32) -> PreviewOptions {
        PreviewOptions {
            width,
            zoomed: self.zoomed,
            source_pos: self.scrub_pos,
            frame_len: if self.following { self.frame_len } else { 0 },
            edge: self.edge.filter(|_| self.following),
            capture_pos: self.capture_pos,
            capture_len: self.capture_len,
            crop_top: self.crop_top,
            crop_bottom: self.crop_bottom,
        }
    }
}

/// Writes the growing image to a directory for other programs to show. Works
/// on its own thread, as encoding takes longer than there is between frames;
/// updates that arrive meanwhile are combined.
struct StreamWriter {
    dir: PathBuf,
    keep_frames: bool,
    every: usize,
    index: usize,
    updates: usize,
    pending: bool,
    worker: Option<JoinHandle<Result<(), String>>>,
}

impl StreamWriter {
    fn new(dir: PathBuf, keep_frames: bool, every: usize) -> Result<Self, String> {
        let created = if keep_frames {
            dir.join("frames")
        } else {
            dir.clone()
        };
        fs::create_dir_all(&created)
            .map_err(|error| format!("failed to create {}: {error}", created.display()))?;
        Ok(Self {
            dir,
            keep_frames,
            every,
            index: 0,
            updates: 0,
            pending: false,
            worker: None,
        })
    }

    /// To be called for every frame; `accepted` tells whether it was added.
    fn update(&mut self, stitcher: &Stitcher, accepted: bool) -> Result<(), String> {
        if accepted {
            self.updates += 1;
            self.pending |= self.updates.is_multiple_of(self.every);
        }
        if self.pending && self.worker.as_ref().is_none_or(JoinHandle::is_finished) {
            self.write(stitcher)?;
        }
        Ok(())
    }

    fn finish(&mut self, stitcher: &Stitcher) -> Result<(), String> {
        if self.pending {
            self.write(stitcher)?;
        }
        self.wait()
    }

    fn wait(&mut self) -> Result<(), String> {
        match self.worker.take().map(JoinHandle::join) {
            Some(Ok(result)) => result,
            Some(Err(_)) => Err("stream writer panicked".to_string()),
            None => Ok(()),
        }
    }

    fn write(&mut self, stitcher: &Stitcher) -> Result<(), String> {
        self.wait()?;
        let Some(image) = stitcher.image().cloned() else {
            return Ok(());
        };
        self.pending = false;
        self.index += 1;
        let dir = self.dir.clone();
        let frame = self
            .keep_frames
            .then(|| format!("frames/{:06}.png", self.index));
        let manifest = format!(
            "{{\n  \"version\": 1,\n  \"index\": {},\n  \"latest\": \"latest.png\",\n  \"frame\": {},\n  \"width\": {},\n  \"height\": {},\n  \"frames\": {},\n  \"accepted\": {},\n  \"updated_at_ms\": {}\n}}\n",
            self.index,
            match &frame {
                Some(frame) => format!("\"{frame}\""),
                None => "null".to_string(),
            },
            image.width(),
            image.height(),
            stitcher.frames(),
            stitcher.accepted(),
            now_millis(),
        );
        self.worker = Some(thread::spawn(move || {
            let png =
                encode_png(&image).map_err(|error| format!("failed to encode PNG: {error}"))?;
            if let Some(frame) = frame {
                write_atomic(&png, &dir.join(frame))?;
            }
            write_atomic(&png, &dir.join("latest.png"))?;
            write_atomic(manifest.as_bytes(), &dir.join("manifest.json"))
        }));
        Ok(())
    }
}

fn parse_args(args: Vec<String>) -> Result<Config, String> {
    let mut config = Config {
        output: None,
        geometry: None,
        backend: Backend::Frame,
        fps: DEFAULT_FPS,
        copy: true,
        open: false,
        edit: false,
        debug_dir: None,
        debug_timing: false,
        show_border: true,
        border_color: None,
        preview: true,
        preview_width: 320,
        stream: None,
        stream_keep_frames: false,
        stream_every: 1,
        grim_mode: GrimMode::Auto,
        grim_fixed_width: true,
        grim_dedup: true,
        control: ControlMode::Stdin,
        menu_cmd: None,
    };

    let mut copy = None;
    let mut positional = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            "-v" | "--version" => {
                println!("{APP_NAME} {VERSION}");
                std::process::exit(0);
            }
            "-o" | "--output" => {
                index += 1;
                config.output = Some(take_arg(&args, index, "--output")?);
            }
            "-g" | "--geometry" => {
                index += 1;
                config.geometry = Some(take_arg(&args, index, "--geometry")?);
            }
            "-b" | "--backend" => {
                index += 1;
                config.backend = parse_backend(&take_arg(&args, index, "--backend")?)?;
            }
            "-f" | "--fps" => {
                index += 1;
                let value = take_arg(&args, index, "--fps")?;
                config.fps = value
                    .parse::<u32>()
                    .map_err(|_| "fps must be an integer".to_string())?;
                if !(1..=120).contains(&config.fps) {
                    return Err("fps must be in 1..120".to_string());
                }
            }
            "-c" | "--copy" => copy = Some(true),
            "--no-copy" => copy = Some(false),
            "--open" => config.open = true,
            "--edit" => config.edit = true,
            "--debug-dir" => {
                index += 1;
                config.debug_dir = Some(PathBuf::from(take_arg(&args, index, "--debug-dir")?));
            }
            "--debug-timing" => config.debug_timing = true,
            // "boarder" is how these were spelled at first.
            "--no-border" | "--no-boarder" => config.show_border = false,
            "--border-color" | "--boarder-color" => {
                index += 1;
                let value = take_arg(&args, index, "--border-color")?;
                config.border_color = Some(
                    parse_color(&value).ok_or_else(|| format!("invalid border color: {value}"))?,
                );
            }
            "--preview" => config.preview = true,
            "--no-preview" => config.preview = false,
            "--preview-width" => {
                index += 1;
                let value = take_arg(&args, index, "--preview-width")?;
                config.preview_width = value
                    .parse::<u32>()
                    .map_err(|_| "preview width must be an integer".to_string())?;
                if !(80..=1200).contains(&config.preview_width) {
                    return Err("preview width must be in 80..1200".to_string());
                }
            }
            "--stream" => {
                index += 1;
                config.stream = Some(PathBuf::from(take_arg(&args, index, "--stream")?));
            }
            "--stream-keep-frames" => config.stream_keep_frames = true,
            "--stream-every" => {
                index += 1;
                let value = take_arg(&args, index, "--stream-every")?;
                config.stream_every = value
                    .parse::<usize>()
                    .map_err(|_| "stream every must be an integer".to_string())?;
                if config.stream_every == 0 {
                    return Err("stream every must be greater than 0".to_string());
                }
            }
            "--grim-mode" => {
                index += 1;
                config.grim_mode = parse_grim_mode(&take_arg(&args, index, "--grim-mode")?)?;
            }
            "--grim-fixed-width" => config.grim_fixed_width = true,
            "--no-grim-fixed-width" => config.grim_fixed_width = false,
            "--grim-dedup" => config.grim_dedup = true,
            "--no-grim-dedup" => config.grim_dedup = false,
            "--control" => {
                index += 1;
                config.control = parse_control_mode(&take_arg(&args, index, "--control")?)?;
            }
            "--menu-cmd" => {
                index += 1;
                config.menu_cmd = Some(take_arg(&args, index, "--menu-cmd")?);
            }
            "--list-backends" => {
                println!("frame");
                println!("grim");
                std::process::exit(0);
            }
            value if value.starts_with('-') && value != "-" => {
                return Err(format!("unknown option: {value}"));
            }
            value => positional.push(value.to_string()),
        }
        index += 1;
    }

    if positional.len() > 1 {
        return Err("too many output files".to_string());
    }
    if config.output.is_none() {
        config.output = positional.pop();
    }
    // Copying is the default only where it is possible.
    config.copy = copy.unwrap_or(config.output.as_deref() != Some("-"));
    if config.copy && config.output.as_deref() == Some("-") {
        return Err("--copy cannot be used with stdout output".to_string());
    }
    if config.open && config.output.as_deref() == Some("-") {
        return Err("--open cannot be used with stdout output".to_string());
    }
    if config.edit && config.output.as_deref() == Some("-") {
        return Err("--edit cannot be used with stdout output".to_string());
    }
    Ok(config)
}

fn take_arg(args: &[String], index: usize, option: &str) -> Result<String, String> {
    args.get(index)
        .cloned()
        .ok_or_else(|| format!("missing argument for {option}"))
}

fn parse_backend(value: &str) -> Result<Backend, String> {
    match value {
        "frame" | "frame-helper" => Ok(Backend::Frame),
        "grim" => Ok(Backend::Grim),
        _ => Err(format!("invalid backend: {value}")),
    }
}

fn parse_grim_mode(value: &str) -> Result<GrimMode, String> {
    match value {
        "auto" => Ok(GrimMode::Auto),
        "manual" => Ok(GrimMode::Manual),
        _ => Err(format!("invalid grim mode: {value}")),
    }
}

fn parse_control_mode(value: &str) -> Result<ControlMode, String> {
    match value {
        "stdin" => Ok(ControlMode::Stdin),
        "menu" => Ok(ControlMode::Menu),
        _ => Err(format!("invalid control mode: {value}")),
    }
}

fn print_help() {
    println!("Usage: wl-longshot [options] [output-file]");
    println!();
    println!("A scrolling screenshot tool for Wayland compositors.");
    println!();
    println!("Options:");
    println!("  -h, --help              Show help message and quit.");
    println!("  -v, --version           Show version and quit.");
    println!("  -g, --geometry <geo>    Capture region, e.g. \"10,20 800x1200\".");
    println!(
        "  -o, --output <file>     Write PNG to file; use '-' for stdout. Defaults to $XDG_PICTURES_DIR/Screenshots/longshots."
    );
    println!("  -b, --backend <name>    Backend: frame, grim. Defaults to frame.");
    println!("      --list-backends     Print available backends and quit.");
    println!("  -f, --fps <n>           Highest capture rate. Defaults to {DEFAULT_FPS}.");
    println!("                         Fast scrolling needs a high rate: frames have to overlap.");
    println!("      --no-border         Hide the capture border overlay.");
    println!("      --border-color <c>  Set border color, e.g. '#d2c973'.");
    println!(
        "      --preview           Show a live layer-shell preview beside the capture region. Enabled by default."
    );
    println!("      --no-preview        Disable the live layer-shell preview.");
    println!("      --preview-width <n> Preview content width in pixels. Defaults to 320.");
    println!("                         Left-click preview to zoom; use mouse wheel to scroll.");
    println!("      --stream <dir>      Write accepted intermediate PNGs to a stream directory.");
    println!("      --stream-keep-frames  Also keep numbered PNG snapshots under frames/.");
    println!("      --stream-every <n>  Stream after every N accepted updates, or as fast as");
    println!("                         they can be written. Defaults to 1.");
    println!("      --grim-mode <mode>  Grim mode: auto, manual. Defaults to auto.");
    println!("      --no-grim-fixed-width  Allow manual grim captures to change width.");
    println!("      --no-grim-dedup     Append manual grim captures without overlap dedup.");
    println!("      --control <mode>    Control mode: stdin, menu. Defaults to stdin.");
    println!("      --menu-cmd <cmd>    Menu command for --control menu.");
    println!(
        "  -c, --copy              Copy result to clipboard with wl-copy. Enabled by default, except for stdout."
    );
    println!("      --no-copy           Do not copy result to clipboard.");
    println!("      --open              Open result with xdg-open.");
    println!("      --edit              Open result with satty.");
    println!("      --debug-dir <dir>   Dump captured frames and stitch logs.");
    println!("      --debug-timing      Print timing breakdown to stderr.");
}

fn default_output_path() -> Result<PathBuf, String> {
    let pictures = env::var_os("XDG_PICTURES_DIR")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join("Pictures")))
        .ok_or_else(|| "HOME is not set".to_string())?;
    let dir = pictures.join("Screenshots").join("longshots");
    fs::create_dir_all(&dir)
        .map_err(|error| format!("failed to create {}: {error}", dir.display()))?;
    Ok(dir.join(format!("longshot_{}.png", timestamp_compact())))
}

fn timestamp_compact() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    seconds.to_string()
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

fn write_png_atomic(image: &Image, path: &Path) -> Result<(), String> {
    let png = encode_png(image)
        .map_err(|error| format!("failed to encode {}: {error}", path.display()))?;
    write_atomic(&png, path)
}

fn write_atomic(content: &[u8], path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, content)
        .map_err(|error| format!("failed to write {}: {error}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|error| {
        format!(
            "failed to rename {} to {}: {error}",
            tmp.display(),
            path.display()
        )
    })
}

/// What a capture consists of, whichever backend delivers the frames.
struct Session<'a> {
    config: &'a Config,
    /// Also draws the border and the preview. Absent if there is nothing to do.
    capturer: Option<FrameCapturer>,
    stitcher: Stitcher,
    view: PreviewView,
    stream: Option<StreamWriter>,
    log: Option<DebugLog>,
    timing: TimingStats,
}

impl<'a> Session<'a> {
    fn new(config: &'a Config, capturer: Option<FrameCapturer>) -> Result<Self, String> {
        Ok(Self {
            config,
            capturer,
            stitcher: Stitcher::new(),
            view: PreviewView::default(),
            stream: config
                .stream
                .clone()
                .map(|dir| StreamWriter::new(dir, config.stream_keep_frames, config.stream_every))
                .transpose()?,
            log: config.debug_dir.as_deref().map(DebugLog::new).transpose()?,
            timing: TimingStats::default(),
        })
    }

    /// Stitches frames until the user stops, at the configured rate.
    fn record(
        &mut self,
        stop: &Stop,
        mut capture: impl FnMut(&mut Self) -> Result<Option<Image>, String>,
    ) -> Result<(), String> {
        let interval = Duration::from_secs_f64(1.0 / self.config.fps as f64);
        while !stop.requested() {
            let start = Instant::now();
            let next = start + interval;
            let frame = capture(self)?;
            self.timing.capture += start.elapsed();
            let Some(frame) = frame else {
                break;
            };
            self.add_frame(frame)?;
            while !stop.requested() {
                let left = next.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                thread::sleep(left.min(PREVIEW_UI_TICK));
                self.poll_preview()?;
            }
        }
        Ok(())
    }

    /// Replaces an error by `otherwise` if there is an image worth keeping.
    fn salvage<T>(&self, result: Result<T, String>, otherwise: T) -> Result<T, String> {
        match result {
            Err(error) if self.stitcher.image().is_some() => {
                eprintln!("error: {error}");
                Ok(otherwise)
            }
            result => result,
        }
    }

    fn add_frame(&mut self, frame: Image) -> Result<(), String> {
        if let Some(log) = &mut self.log {
            log.save_frame(&frame)?;
        }
        let start = Instant::now();
        let outcome = self.stitcher.push_frame(frame);
        self.timing.stitch += start.elapsed();
        self.publish(outcome)
    }

    /// Lets the log, the stream and the preview know about a new frame.
    fn publish(&mut self, outcome: StitchResult) -> Result<(), String> {
        let Some(image) = self.stitcher.image() else {
            return Ok(());
        };
        if let Some(log) = &mut self.log {
            log.write(outcome, image.height())?;
        }
        if let Some(stream) = &mut self.stream {
            stream.update(&self.stitcher, outcome.accepted())?;
        }
        // Other frames leave the image as it is.
        if !matches!(
            outcome.status,
            StitchStatus::Unchanged | StitchStatus::NoMatch
        ) {
            self.view.follow(outcome, image.height());
            self.draw_preview()?;
        }
        self.poll_preview()
    }

    fn draw_preview(&mut self) -> Result<(), String> {
        match (&mut self.capturer, self.stitcher.image()) {
            (Some(capturer), Some(image)) if self.config.preview => {
                capturer.update_preview(image, self.view.options(self.config.preview_width))
            }
            _ => Ok(()),
        }
    }

    /// Reacts to clicks, scrolling and dragging on the preview.
    fn poll_preview(&mut self) -> Result<(), String> {
        let (Some(capturer), Some(image)) = (&mut self.capturer, self.stitcher.image()) else {
            return Ok(());
        };
        let events = capturer.take_preview_events()?;
        let height = image.height();
        let scrolled = events.scroll_delta.abs() >= f32::EPSILON;
        if let Some(drag) = events.crop_drag {
            self.view.drag_crop(height, drag);
        }
        if !events.toggle_zoom && !scrolled && events.crop_drag.is_none() {
            return Ok(());
        }
        if events.toggle_zoom {
            self.view.zoomed = !self.view.zoomed;
        }
        if scrolled {
            self.view
                .scroll(events.scroll_delta, capturer.preview_rows(), height);
        }
        if events.dragging_crop && scrolled {
            let options = self.view.options(self.config.preview_width);
            if let Some(drag) = capturer.refresh_crop_drag(image, options) {
                self.view.drag_crop(height, drag);
            }
        }
        self.draw_preview()
    }

    /// Runs a task on another thread and keeps the preview responsive meanwhile.
    fn wait_for<T: Send + 'static>(
        &mut self,
        task: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, String> {
        let task = thread::spawn(task);
        while !task.is_finished() {
            thread::sleep(PREVIEW_UI_TICK);
            self.poll_preview()?;
        }
        task.join()
            .map_err(|_| "worker thread panicked".to_string())
    }

    fn capture_with_grim(&mut self, rect: Rect) -> Result<Image, String> {
        self.wait_for(move || grim_capture(rect))?
    }

    fn finish(mut self, output: &OutputTarget) -> Result<(), String> {
        if let Some(stream) = &mut self.stream {
            let result = stream.finish(&self.stitcher);
            if let Err(error) = result {
                eprintln!("error: {error}");
            }
        }
        let (frames, stitched) = (self.stitcher.frames(), self.stitcher.accepted());
        let image = self
            .stitcher
            .into_image()
            .ok_or_else(|| "no frames captured".to_string())?;
        eprintln!(
            "frames={frames} stitched={stitched} height={}",
            image.height()
        );
        // The overlays are of no use any more, and encoding may take a moment.
        self.capturer = None;
        let image = crop_image_vertical(image, self.view.crop_top, self.view.crop_bottom);
        let start = Instant::now();
        let png = encode_png(&image).map_err(|error| format!("failed to encode PNG: {error}"))?;
        write_output(&png, output)?;
        self.timing.write_png = start.elapsed();
        let start = Instant::now();
        post_process(self.config, output, &image, png)?;
        self.timing.post_process = start.elapsed();
        if self.config.debug_timing {
            print_timing(&self.timing);
        }
        Ok(())
    }
}

/// Writes captured frames and what became of them for finding stitch errors.
struct DebugLog {
    dir: PathBuf,
    log: File,
    index: usize,
}

impl DebugLog {
    fn new(dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(dir)
            .map_err(|error| format!("failed to create {}: {error}", dir.display()))?;
        let path = dir.join("stitch.log");
        let log = File::create(&path)
            .map_err(|error| format!("failed to create {}: {error}", path.display()))?;
        Ok(Self {
            dir: dir.to_path_buf(),
            log,
            index: 0,
        })
    }

    fn save_frame(&mut self, frame: &Image) -> Result<(), String> {
        self.index += 1;
        write_png_atomic(
            frame,
            &self.dir.join(format!("capture_{:05}.png", self.index)),
        )
    }

    fn write(&mut self, outcome: StitchResult, height: u32) -> Result<(), String> {
        writeln!(
            self.log,
            "{:05} {:?} position={} added={} height={height}",
            self.index, outcome.status, outcome.position, outcome.added
        )
        .map_err(|error| format!("failed to write stitch log: {error}"))
    }
}

/// Region from the command line or from slurp. None if the user cancelled.
fn select_region(config: &Config) -> Result<Option<Rect>, String> {
    let geometry = match &config.geometry {
        Some(geometry) => geometry.clone(),
        None => run_slurp()?,
    };
    if geometry.trim().is_empty() {
        return Ok(None);
    }
    Rect::parse(&geometry).map(Some)
}

fn overlay_config(config: &Config, border: bool) -> OverlayConfig {
    OverlayConfig {
        enabled: border,
        color: config.border_color,
        preview: PreviewConfig {
            enabled: config.preview,
            width: config.preview_width,
        },
    }
}

fn run_frame_backend(config: &Config, output: &OutputTarget) -> Result<(), String> {
    let Some(rect) = select_region(config)? else {
        return Ok(());
    };
    let capturer = FrameCapturer::new(rect, overlay_config(config, config.show_border))?;
    capturer.require_screencopy()?;
    let mut session = Session::new(config, Some(capturer))?;
    let stop = Stop::new(config)?;
    let result = session.record(&stop, |session| match &mut session.capturer {
        Some(capturer) => capturer.capture_frame(|| stop.requested(), &stop.wake),
        None => Ok(None),
    });
    session.salvage(result, ())?;
    session.finish(output)
}

fn run_grim_backend(config: &Config, output: &OutputTarget) -> Result<(), String> {
    let Some(rect) = select_region(config)? else {
        return Ok(());
    };
    let border = config.show_border && config.grim_mode == GrimMode::Auto;
    let capturer = if border || config.preview {
        let capturer = FrameCapturer::new(rect, overlay_config(config, border))?;
        thread::sleep(Duration::from_millis(50));
        Some(capturer)
    } else {
        None
    };
    let mut session = Session::new(config, capturer)?;
    match config.grim_mode {
        GrimMode::Auto => {
            let stop = Stop::new(config)?;
            let result = session.record(&stop, |session| session.capture_with_grim(rect).map(Some));
            session.salvage(result, ())?;
        }
        GrimMode::Manual => {
            let result = capture_selections(&mut session, rect);
            if !session.salvage(result, true)? {
                return Ok(());
            }
        }
    }
    session.finish(output)
}

/// Captures one selected region after the other. False if the user aborted.
fn capture_selections(session: &mut Session, first: Rect) -> Result<bool, String> {
    let config = session.config;
    let menu_cmd = match config.control {
        ControlMode::Stdin => None,
        ControlMode::Menu => Some(resolve_menu_cmd(config.menu_cmd.as_deref())?),
    };
    let mut rect = first;
    loop {
        let frame = session.capture_with_grim(rect)?;
        let outcome = if config.grim_dedup {
            session.stitcher.push_selection(frame)
        } else {
            session.stitcher.append_whole(frame)
        };
        session.publish(outcome)?;

        rect = loop {
            let menu_cmd = menu_cmd.clone();
            let action = session.wait_for(move || match menu_cmd {
                Some(menu_cmd) => menu_select_grim_action(&menu_cmd),
                None => Ok(read_grim_action()),
            })??;
            match action {
                GrimAction::Next => {}
                GrimAction::Finish => return Ok(true),
                GrimAction::Abort => return Ok(false),
            }
            let selected = run_slurp()?;
            if !selected.is_empty() {
                break Rect::parse(&selected)?;
            }
        };
        if config.grim_fixed_width {
            rect.x = first.x;
            rect.width = first.width;
        }
    }
}

fn grim_capture(rect: Rect) -> Result<Image, String> {
    // PPM saves compressing and decompressing every frame.
    let output = Command::new("grim")
        .args(["-t", "ppm", "-g"])
        .arg(rect.to_string())
        .arg("-")
        .output()
        .map_err(|error| format!("failed to start grim: {error}"))?;
    if !output.status.success() {
        return Err("grim failed to capture image".to_string());
    }
    let image = image::load_from_memory_with_format(&output.stdout, ImageFormat::Pnm)
        .map_err(|error| format!("failed to decode grim image: {error}"))?;
    Ok(image.to_rgba8())
}

fn run_slurp() -> Result<String, String> {
    let output = Command::new("slurp")
        .output()
        .map_err(|error| format!("failed to start slurp: {error}"))?;
    if !output.status.success() {
        return Ok(String::new());
    }
    String::from_utf8(output.stdout)
        .map(|text| text.trim().to_string())
        .map_err(|_| "slurp returned invalid UTF-8".to_string())
}

/// Set once the user asks to stop capturing.
struct Stop {
    flag: Arc<AtomicBool>,
    /// Becomes readable at the same moment, to interrupt waiting for a frame.
    wake: UnixStream,
}

impl Stop {
    /// Starts waiting for the user on another thread.
    fn new(config: &Config) -> Result<Self, String> {
        let (wake, mut write_end) = UnixStream::pair()
            .map_err(|error| format!("failed to create stop wake socket: {error}"))?;
        let menu_cmd = match config.control {
            ControlMode::Stdin => None,
            ControlMode::Menu => Some(resolve_menu_cmd(config.menu_cmd.as_deref())?),
        };
        let flag = Arc::new(AtomicBool::new(false));
        let stop = Self {
            flag: flag.clone(),
            wake,
        };
        thread::spawn(move || {
            match menu_cmd {
                None => {
                    eprintln!("Press Enter to stop capturing.");
                    let _ = io::stdin().read_line(&mut String::new());
                }
                Some(menu_cmd) => {
                    // Without a menu, nothing could stop the capture.
                    if let Err(error) = wait_for_stop_menu(&menu_cmd) {
                        eprintln!("error: {error}");
                    }
                }
            }
            flag.store(true, Ordering::SeqCst);
            let _ = write_end.write_all(&[1]);
        });
        Ok(stop)
    }

    fn requested(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

fn read_grim_action() -> GrimAction {
    eprintln!("Press Enter to capture next, 'f' then Enter to finish, 'q' then Enter to abort.");
    let mut input = String::new();
    match io::stdin().read_line(&mut input) {
        Ok(bytes) if bytes > 0 => match input.trim() {
            "f" | "finish" => GrimAction::Finish,
            "q" | "abort" => GrimAction::Abort,
            _ => GrimAction::Next,
        },
        _ => GrimAction::Finish,
    }
}

fn crop_image_vertical(image: Image, top: u32, bottom: u32) -> Image {
    if top == 0 && bottom == 0 {
        return image;
    }
    let height = image.height();
    let top = top.min(height.saturating_sub(1));
    let bottom = bottom.min(height.saturating_sub(top + 1));
    imageops::crop_imm(&image, 0, top, image.width(), height - top - bottom).to_image()
}

fn resolve_menu_cmd(menu_cmd: Option<&str>) -> Result<String, String> {
    if let Some(cmd) = menu_cmd.filter(|cmd| !cmd.trim().is_empty()) {
        return Ok(cmd.to_string());
    }
    for cmd in ["fuzzel", "rofi", "wofi"] {
        if Command::new("sh")
            .arg("-c")
            .arg(format!("command -v {cmd} >/dev/null 2>&1"))
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
        {
            return Ok(cmd.to_string());
        }
    }
    Err("no menu command found for --control menu".to_string())
}

/// Shows the stop menu until its entry is chosen; dismissing it opens it again.
fn wait_for_stop_menu(menu_cmd: &str) -> Result<(), String> {
    let ui = ui_text();
    let mut failures = 0;
    while failures < STOP_MENU_ATTEMPTS {
        let start = Instant::now();
        let choice = menu_select(menu_cmd, ui.recording, &[ui.stop], true)?;
        if choice.as_deref() == Some(ui.stop) {
            return Ok(());
        }
        // Nobody dismisses a menu that fast, so it did not even open.
        failures = if start.elapsed() < Duration::from_millis(200) {
            failures + 1
        } else {
            0
        };
        thread::sleep(Duration::from_millis(100));
    }
    Err(format!("menu command '{menu_cmd}' keeps failing"))
}

fn menu_select_grim_action(menu_cmd: &str) -> Result<GrimAction, String> {
    let ui = ui_text();
    let choice = menu_select(
        menu_cmd,
        ui.grim_mode,
        &[ui.capture_next, ui.finish, ui.abort],
        false,
    )?;
    Ok(match choice.as_deref() {
        Some(value) if value == ui.capture_next => GrimAction::Next,
        Some(value) if value == ui.abort => GrimAction::Abort,
        _ => GrimAction::Finish,
    })
}

fn ui_text() -> UiText {
    let lang = env::var("LANG").unwrap_or_default().to_ascii_lowercase();
    if lang.contains("zh") {
        UiText {
            capture_next: "截取下一张",
            finish: "完成",
            abort: "放弃",
            stop: "停止",
            recording: "录制中",
            grim_mode: "Grim 模式",
        }
    } else {
        UiText {
            capture_next: "Capture Next",
            finish: "Finish",
            abort: "Abort",
            stop: "Stop",
            recording: "Recording",
            grim_mode: "Grim Mode",
        }
    }
}

fn menu_select(
    menu_cmd: &str,
    prompt: &str,
    items: &[&str],
    stop_menu: bool,
) -> Result<Option<String>, String> {
    let input = items.join("\n") + "\n";
    let lines = items.len().max(1).to_string();
    let prompt_colon = format!("{prompt}: ");
    let mut command = if menu_cmd == "fuzzel" {
        let mut command = Command::new("fuzzel");
        command.args(["-d", "--anchor", "top", "--y-margin", "20"]);
        if stop_menu {
            command.args(["--lines", "1", "--width", "12", "-p", &format!("{prompt} ")]);
        } else {
            command.args(["--lines", &lines, "--width", "20", "-p", &prompt_colon]);
        }
        command
    } else if menu_cmd == "rofi" {
        let mut command = Command::new("rofi");
        command.args(["-dmenu", "-disable-history", "-p", prompt]);
        if stop_menu {
            command.args([
                "-location",
                "2",
                "-yoffset",
                "20",
                "-theme-str",
                "window {width: 250px;}",
                "-l",
                "1",
            ]);
        } else {
            command.args(["-theme-str", "window {width: 230px;}"]);
        }
        command
    } else if menu_cmd == "wofi" {
        let mut command = Command::new("wofi");
        command.args(["-d", "-i", "-p", prompt, "--cache-file", "/dev/null"]);
        if stop_menu {
            command.args([
                "-l", "top", "-y", "20", "-W", "250", "-H", "45", "--lines", "1",
            ]);
        } else {
            command.args(["--lines", &lines, "-W", "230"]);
        }
        command
    } else {
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(format!("{} -p '{}: '", menu_cmd, prompt));
        command
    };
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to start menu command '{menu_cmd}': {error}"))?;
    if let Some(stdin) = child.stdin.as_mut() {
        // A menu may exit without reading this; its exit status tells more.
        let _ = stdin.write_all(input.as_bytes());
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("failed to read menu output: {error}"))?;
    // How a shell reports a command that is missing or not executable.
    if let Some(126 | 127) = output.status.code() {
        return Err(format!("failed to start menu command '{menu_cmd}'"));
    }
    if !output.status.success() {
        return Ok(None);
    }
    let choice = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if choice.is_empty() {
        Ok(None)
    } else {
        Ok(Some(choice))
    }
}

fn print_timing(timing: &TimingStats) {
    eprintln!(
        "timing capture={}ms stitch={}ms write_png={}ms post_process={}ms total={}ms",
        timing.capture.as_millis(),
        timing.stitch.as_millis(),
        timing.write_png.as_millis(),
        timing.post_process.as_millis(),
        (timing.capture + timing.stitch + timing.write_png + timing.post_process).as_millis(),
    );
}

fn write_output(png: &[u8], target: &OutputTarget) -> Result<(), String> {
    match target {
        OutputTarget::File(path) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
            }
            fs::write(path, png)
                .map_err(|error| format!("failed to write {}: {error}", path.display()))
        }
        OutputTarget::Stdout => {
            let mut stdout = io::stdout().lock();
            stdout
                .write_all(png)
                .and_then(|()| stdout.flush())
                .map_err(|error| format!("failed to write PNG to stdout: {error}"))
        }
    }
}

fn encode_png(image: &Image) -> image::ImageResult<Vec<u8>> {
    let mut png = Vec::new();
    // Row filters make screenshots several times smaller, which even saves time.
    let encoder =
        PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Adaptive);
    let (width, height) = image.dimensions();
    // Only selections of different widths leave transparent areas.
    if image.pixels().all(|pixel| pixel[3] == 255) {
        let rgb: Vec<u8> = image
            .pixels()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
            .collect();
        encoder.write_image(&rgb, width, height, ExtendedColorType::Rgb8)?;
    } else {
        encoder.write_image(image.as_raw(), width, height, ExtendedColorType::Rgba8)?;
    }
    Ok(png)
}

/// The file is saved at this point, so one failing step does not stop the others.
fn post_process(
    config: &Config,
    output: &OutputTarget,
    image: &Image,
    png: Vec<u8>,
) -> Result<(), String> {
    let OutputTarget::File(path) = output else {
        return Ok(());
    };
    let mut result = Ok(());
    if config.copy {
        result = result.and(copy_to_clipboard(image, png));
    }
    if config.open {
        result = result.and(spawn_detached(Command::new("xdg-open").arg(path)));
    }
    if config.edit {
        result = result.and(spawn_detached(Command::new("satty").arg("-f").arg(path)));
    }
    result
}

/// Copies the saved PNG, or a smaller one if the image is too large to paste.
fn copy_to_clipboard(image: &Image, png: Vec<u8>) -> Result<(), String> {
    let png = match clipboard_size(image.width(), image.height()) {
        Some((width, height)) => {
            let small = imageops::resize(image, width, height, ResizeFilterType::Triangle);
            encode_png(&small)
                .map_err(|error| format!("failed to encode clipboard PNG: {error}"))?
        }
        None => png,
    };
    let mut child = Command::new("wl-copy")
        .args(["--foreground", "-t", "image/png"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("failed to start wl-copy: {error}"))?;
    child
        .stdin
        .take()
        .ok_or_else(|| "failed to open wl-copy stdin".to_string())?
        .write_all(&png)
        .map_err(|error| format!("failed to write image to wl-copy: {error}"))
}

/// The size to reduce an image to for the clipboard, unless it is small enough.
fn clipboard_size(width: u32, height: u32) -> Option<(u32, u32)> {
    let pixels = width as u64 * height as u64;
    if pixels <= CLIPBOARD_MAX_PIXELS && height <= CLIPBOARD_MAX_HEIGHT {
        return None;
    }
    let scale = (CLIPBOARD_MAX_PIXELS as f64 / pixels as f64)
        .sqrt()
        .min(CLIPBOARD_MAX_HEIGHT as f64 / height as f64);
    let scaled = |length: u32| ((length as f64 * scale).round() as u32).max(1);
    Some((scaled(width), scaled(height)))
}

fn spawn_detached(command: &mut Command) -> Result<(), String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| {
            let program = command.get_program().to_string_lossy();
            format!("failed to start {program}: {error}")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn image(width: u32, height: u32) -> Image {
        Image::from_fn(width, height, |x, y| Rgba([x as u8, y as u8, 7, 255]))
    }

    fn outcome(
        status: StitchStatus,
        edge: Option<Edge>,
        position: i32,
        added: u32,
    ) -> StitchResult {
        StitchResult {
            status,
            added,
            edge,
            position,
            frame_len: 80,
        }
    }

    fn parse(args: &[&str]) -> Result<Config, String> {
        parse_args(args.iter().map(|arg| arg.to_string()).collect())
    }

    #[test]
    fn crop_image_vertical_keeps_middle_rows() {
        let cropped = crop_image_vertical(image(4, 10), 2, 3);
        assert_eq!(cropped.height(), 5);
        assert_eq!(cropped.get_pixel(0, 0)[1], 2);
        assert_eq!(cropped.get_pixel(0, 4)[1], 6);
    }

    #[test]
    fn preview_follows_the_edge_that_grows() {
        let mut view = PreviewView::default();
        view.follow(outcome(StitchStatus::FirstFrame, None, 0, 80), 80);
        view.follow(
            outcome(StitchStatus::Appended, Some(Edge::End), 60, 60),
            140,
        );
        assert_eq!((view.capture_pos, view.scrub_pos), (60, 60));
        assert_eq!(view.edge, Some(Edge::End));

        // Within the image only the indicator moves.
        view.follow(outcome(StitchStatus::NoProgress, None, 30, 0), 140);
        assert_eq!((view.capture_pos, view.scrub_pos), (30, 60));

        view.follow(
            outcome(StitchStatus::Appended, Some(Edge::Start), 0, 20),
            160,
        );
        assert_eq!((view.capture_pos, view.scrub_pos), (0, 0));
        assert_eq!(view.options(320).edge, Some(Edge::Start));
    }

    #[test]
    fn crop_stays_at_the_same_content_while_the_image_grows() {
        let mut view = PreviewView::default();
        let drag = |edge, source_y| PreviewCropDrag { edge, source_y };
        view.drag_crop(100, drag(PreviewCropEdge::Top, 10));
        view.drag_crop(100, drag(PreviewCropEdge::Bottom, 70));
        assert_eq!((view.crop_top, view.crop_bottom), (10, 30));
        view.follow(outcome(StitchStatus::Appended, Some(Edge::End), 0, 5), 105);
        view.follow(
            outcome(StitchStatus::Appended, Some(Edge::Start), 0, 7),
            112,
        );
        assert_eq!((view.crop_top, view.crop_bottom), (17, 35));
    }

    #[test]
    fn encoded_png_keeps_pixels_and_transparency() {
        let mut picture = image(5, 3);
        for expected in [image::ColorType::Rgb8, image::ColorType::Rgba8] {
            let png = encode_png(&picture).expect("PNG");
            let decoded = image::load_from_memory(&png).expect("decoded");
            assert_eq!(decoded.color(), expected);
            assert_eq!(decoded.to_rgba8(), picture);
            picture.put_pixel(1, 1, Rgba([0, 0, 0, 0]));
        }
    }

    #[test]
    fn only_huge_images_are_reduced_for_the_clipboard() {
        assert_eq!(clipboard_size(1000, 16_000), None);
        assert_eq!(clipboard_size(1000, 32_000), Some((500, 16_000)));
        let (width, height) = clipboard_size(4000, 12_000).expect("reduced");
        assert!(width as u64 * height as u64 <= CLIPBOARD_MAX_PIXELS + 12_000);
    }

    #[test]
    fn stdout_output_is_not_copied() {
        for args in [&["-o", "-"][..], &["-"]] {
            let config = parse(args).expect("config");
            assert_eq!(config.output.as_deref(), Some("-"));
            assert!(!config.copy);
        }
        assert!(parse(&["-o", "-", "--copy"]).is_err());
        assert!(parse(&[]).expect("config").copy);
        assert!(!parse(&["--no-copy"]).expect("config").copy);
    }

    #[test]
    fn both_spellings_of_border_work() {
        for option in ["--no-border", "--no-boarder"] {
            assert!(!parse(&[option]).expect("config").show_border);
        }
        for option in ["--border-color", "--boarder-color"] {
            let config = parse(&[option, "#0102ff"]).expect("config");
            assert_eq!(config.border_color, Some([1, 2, 255]));
        }
    }

    #[test]
    fn stream_ends_with_the_whole_image() {
        let dir = env::temp_dir().join(format!("wl-longshot-test-{}", std::process::id()));
        let mut stream = StreamWriter::new(dir.clone(), true, 1).expect("stream");
        let mut stitcher = Stitcher::new();
        for _ in 0..5 {
            let outcome = stitcher.append_whole(image(40, 30));
            stream
                .update(&stitcher, outcome.accepted())
                .expect("update");
        }
        stream.finish(&stitcher).expect("finish");
        let latest = image::open(dir.join("latest.png")).expect("latest.png");
        let manifest = fs::read_to_string(dir.join("manifest.json")).expect("manifest");
        fs::remove_dir_all(&dir).expect("clean up");
        assert_eq!(latest.height(), 150);
        assert!(manifest.contains("\"height\": 150"), "{manifest}");
    }
}
