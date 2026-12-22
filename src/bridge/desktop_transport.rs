//! 单向视频调度。接收端 RTCP 反馈控制码率，画面变化和可用码率共同决定分辨率。
use super::{Pipeline, Result};
use gst::prelude::*;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering},
    mpsc,
};
use std::time::Duration;

// 从完整帧率的最低档开始，避免首个 RTCP 报告到达前就占满窄链路。
const START: u32 = 1400;
const WARM_TARGET: u32 = 2200;
const MIN: u32 = 350;
const MAX: u32 = 5000;

#[derive(Default)]
struct Feedback {
    sequence: Option<u32>,
    good: u8,
    warmup_done: bool,
    base_rtt: Option<f64>,
    recent: [f64; 4],
    samples: u8,
}

impl Feedback {
    fn adjust(&mut self, rate: u32, seq: u32, loss: f64, rtt: f64) -> u32 {
        if self
            .sequence
            .is_some_and(|prev| seq.wrapping_sub(prev) as i32 <= 0)
            || !(0.0..=1.0).contains(&loss)
            || !rtt.is_finite()
            || rtt < 0.0
        {
            return rate;
        }
        self.sequence = Some(seq);
        // 用相对排队延迟判断拥堵，避免高基础时延的 VPN 被反复降到最低码率。
        let base = self.base_rtt.unwrap_or(rtt).min(rtt);
        self.base_rtt = Some(base);
        let queued = rtt - base;
        // 对最近四个不同报告做等间隔线性拟合。至少三段连续增长才提前退让。
        self.recent.rotate_left(1);
        self.recent[3] = rtt;
        self.samples = self.samples.saturating_add(1);
        let [a, b, c, d] = self.recent;
        let slope = (3.0 * (d - a) + c - b) / 10.0;
        let growing =
            self.samples >= 4 && queued >= 0.06 && slope >= 0.015 && a < b && b < c && c < d;
        if loss >= 0.01 || queued >= 0.015 || rate >= WARM_TARGET {
            self.warmup_done = true;
        }
        if loss >= 0.08 || queued >= 0.25 {
            self.good = 0;
            return (rate * 60 / 100).max(MIN);
        }
        if loss >= 0.025 || queued >= 0.12 || growing {
            self.good = 0;
            return (rate * 82 / 100).max(MIN);
        }
        if loss < 0.01 && queued < 0.05 {
            self.good += 1;
            if !self.warmup_done && self.good >= 2 {
                self.good = 0;
                return (rate + 400).min(WARM_TARGET);
            }
            if self.good >= 3 {
                self.good = 0;
                return (rate + rate / 10 + 50).min(MAX);
            }
        } else {
            self.good = 0;
        }
        rate
    }
}

// 采样不读取本地地址、SDP 或媒体内容。只处理主视频流最近一次接收报告。
fn report(rtc: &gst::Element) -> Option<(u32, f64, f64)> {
    let (tx, rx) = mpsc::sync_channel(1);
    let promise = gst::Promise::with_change_func(move |response| {
        let value = response.ok().flatten().and_then(|stats| {
            stats.iter().find_map(|(_, value)| {
                let row = value.get::<gst::Structure>().ok()?;
                let loss = row.get::<f64>("fraction-lost").ok()?;
                let rtt = row.get::<f64>("round-trip-time").ok()?;
                let source = row.get::<gst::Structure>("gst-rtpsource-stats").ok()?;
                Some((source.get::<u32>("rb-exthighestseq").ok()?, loss, rtt))
            })
        });
        let _ = tx.try_send(value);
    });
    rtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &promise]);
    match rx.recv_timeout(Duration::from_millis(100)) {
        Ok(sample) => sample,
        Err(_) => {
            promise.interrupt();
            None
        }
    }
}

// 1440p BGRx 可直接比较。超限时仅比较缩放后的可读帧，绝不为判重回读显存。
const MAX_REFERENCE: usize = 16 * 1024 * 1024;
#[derive(Default)]
struct Frames {
    last: Option<gst::Buffer>,
    pts: Option<u64>,
    scaled: bool,
    sample: Option<[u8; 256]>,
    motion_frames: u16,
    waiting: bool,
    primed: bool,
}

impl Frames {
    fn readable(mem: &gst::MemoryRef) -> bool {
        mem.is_type("SystemMemory") || (mem.is_type("fd") && !mem.is_type("dmabuf"))
    }

    fn inspect(&mut self, buffer: &gst::Buffer, rate: u32, scaled: bool) -> bool {
        // 协商只需要首帧确定编码参数。接收端尚未就绪时不积压原始帧。
        if self.waiting {
            if scaled {
                return false;
            }
            return std::mem::replace(&mut self.primed, true);
        }
        // 两个探针之间只有同步缩放、转色，按相同顺序一进一出。
        if !scaled {
            let defer = buffer.size() > MAX_REFERENCE
                || buffer.n_memory() != 1
                || !Self::readable(buffer.peek_memory(0));
            if defer != self.scaled || buffer.flags().contains(gst::BufferFlags::DISCONT) {
                *self = Self {
                    scaled: defer,
                    ..Default::default()
                };
            }
        }
        if self.scaled != scaled {
            return false;
        }
        self.skip(buffer, rate)
    }

    // 采样只用于快速证明两帧不同。连续变化时不持有桌面缓冲区。
    // 只有完整像素相同或共享同一只读内存时才允许按静帧跳过。
    fn duplicate(&mut self, buffer: &gst::Buffer) -> bool {
        if buffer.n_memory() != 1 || buffer.size() > MAX_REFERENCE {
            self.last = None;
            return false;
        }
        let mem = buffer.peek_memory(0);
        if self
            .last
            .as_ref()
            .is_some_and(|b| std::ptr::eq(b.peek_memory(0), mem))
        {
            return true;
        }
        if !Self::readable(mem) {
            self.last = None;
            return false;
        }
        let Ok(data) = mem.map_readable() else {
            self.last = None;
            return false;
        };
        let raw = data.as_slice();
        if raw.len() >= 4096 {
            // 以素数步长错开采样列，避免宽度对齐时只命中相同的几列。
            let span = raw.len() / 256;
            let sample = std::array::from_fn(|i| raw[span * i + (i * 7919) % span]);
            if let Some(old) = self.sample.replace(sample)
                && old != sample
            {
                // 只估计变化范围，不把采样相同当成静帧。孤立文字输入不触发降分辨率。
                let changed = old
                    .iter()
                    .zip(&sample)
                    .filter(|(a, b)| a.abs_diff(**b) > 8)
                    .take(4)
                    .count();
                if changed >= 4 {
                    self.motion_frames = self.motion_frames.saturating_add(1);
                }
                self.last = None;
                return false;
            }
        }
        if let Some(last) = &self.last
            && let Ok(before) = last.peek_memory(0).map_readable()
            && before.as_slice() == raw
        {
            return true;
        }
        self.last = Some(buffer.clone());
        false
    }

    fn skip(&mut self, buffer: &gst::Buffer, rate: u32) -> bool {
        let Some(pts) = buffer.pts().map(|v| v.nseconds()) else {
            return false;
        };
        let elapsed = self
            .pts
            .and_then(|last| pts.checked_sub(last))
            .unwrap_or(u64::MAX);
        let interval = match rate {
            0..=699 => 98_000_000,
            700..=1399 => 64_000_000,
            _ => 0,
        };
        if elapsed < interval {
            return true;
        }
        if self.duplicate(buffer) && elapsed < 1_000_000_000 {
            return true;
        }
        self.pts = Some(pts);
        false
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Size {
    #[default]
    Full,
    Medium,
    Low,
}

impl Size {
    fn dimensions(self, width: i32, height: i32) -> (i32, i32) {
        let (long, short) = match self {
            Self::Full => (1280, 720),
            Self::Medium => (960, 540),
            Self::Low => (640, 360),
        };
        let (w, h) = if width >= height {
            (long, short)
        } else {
            (short, long)
        };
        // 用偶数尺寸适配 4:2:0；极窄窗口保留最小编码边长，剩余区域由 videoscale 补边。
        let scale =
            (f64::from(w) / f64::from(width.max(1))).min(f64::from(h) / f64::from(height.max(1)));
        let fit = |v| (((f64::from(v) * scale / 2.0).round() as i32) * 2).max(128);
        (fit(width).max(160), fit(height))
    }
}

#[derive(Default)]
struct Quality {
    current: Size,
    pending: Option<Size>,
}

impl Quality {
    // 降档、回升使用不同的带宽门限，连续两次作出相同选择后才重配编码器。
    fn select(&mut self, rate: u32, motion: bool) -> Option<Size> {
        let next = if !motion || rate >= 1650 {
            Size::Full
        } else if rate < 650 || (self.current == Size::Low && rate < 950) {
            Size::Low
        } else if rate < 1200 || self.current != Size::Full {
            Size::Medium
        } else {
            Size::Full
        };
        if next == self.current {
            self.pending = None;
            return None;
        }
        if self.pending.replace(next) != Some(next) {
            return None;
        }
        self.pending = None;
        self.current = next;
        Some(next)
    }
}

pub(super) struct Transport {
    encoder: gst::Element,
    frames: Arc<Mutex<Frames>>,
    hardware: bool,
    rate: Arc<AtomicU32>,
    feedback: Feedback,
    input: gst::Pad,
    geometry: gst::Element,
    dimensions: (i32, i32),
    quality: Quality,
    ceiling: (Size, u32),
}

impl Transport {
    pub(super) fn attach(pipeline: &gst::Pipeline, hardware: bool) -> Result<Self> {
        let encoder = pipeline.by_name("encoder").ok_or("encoder")?;
        let rate = Arc::new(AtomicU32::new(START));
        let frames = Arc::new(Mutex::new(Frames {
            waiting: true,
            ..Default::default()
        }));
        let gate = pipeline.by_name("gate").ok_or("frame gate")?;
        for (scaled, pad) in [
            (false, gate.static_pad("src")),
            (
                true,
                pipeline
                    .by_name("scaled")
                    .ok_or("scaled gate")?
                    .static_pad("sink"),
            ),
        ] {
            let limit = rate.clone();
            let frames = frames.clone();
            pad.ok_or("frame gate pad")?
                .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    if let Some(buffer) = info.buffer()
                        && let Ok(mut state) = frames.lock()
                        && state.inspect(buffer, limit.load(Ordering::Relaxed), scaled)
                    {
                        return gst::PadProbeReturn::Drop;
                    }
                    gst::PadProbeReturn::Ok
                })
                .ok_or("frame probe")?;
        }
        Ok(Self {
            encoder,
            frames,
            hardware,
            rate,
            feedback: Feedback::default(),
            input: gate.static_pad("sink").ok_or("capture format")?,
            dimensions: (1280, 720),
            geometry: pipeline.by_name("geometry").ok_or("video caps")?,
            quality: Quality::default(),
            ceiling: (Size::Full, MAX),
        })
    }

    pub(super) fn connected(&self) -> Result<()> {
        let event = gst::event::CustomUpstream::new(
            gst::Structure::builder("GstForceKeyUnit")
                .field("running-time", gst::ClockTime::NONE)
                .field("all-headers", true)
                .field("count", 0_u32)
                .build(),
        );
        let _ = self.encoder.send_event(event);
        *self.frames.lock().map_err(|_| "frame gate")? = Frames::default();
        Ok(())
    }

    fn set_rate(&self, rate: u32) {
        if rate != self.rate.load(Ordering::Relaxed) {
            if self.hardware {
                self.encoder.set_property("bitrate", rate);
            } else {
                self.encoder
                    .set_property("target-bitrate", (rate * 1000) as i32);
            }
            self.rate.store(rate, Ordering::Relaxed);
        }
    }

    // 手机只给出上限，弱网仍可降档。解除限速时从起步码率恢复，避免突发。
    pub(super) fn profile(&mut self, command: &str) -> Result<()> {
        let next = match command {
            "A" => (Size::Full, MAX),
            "B" => (Size::Medium, 2200),
            "C" => (Size::Low, 1100),
            "D" => (Size::Low, 640),
            _ => return Err("profile".into()),
        };
        if next == self.ceiling {
            return Ok(());
        }
        let old = self.rate.load(Ordering::Relaxed);
        let rate = if old == self.ceiling.1 {
            old.max(START)
        } else {
            old
        };
        self.ceiling = next;
        self.set_rate(rate.min(next.1));
        self.fit();
        Ok(())
    }

    pub(super) fn update(&mut self, rtc: &gst::Element) -> Option<u32> {
        // 即使暂时没有接收报告，也按时结束本次画面统计，确保停止滚动后能恢复清晰度。
        let old = self.rate.load(Ordering::Relaxed);
        let rate = report(rtc).map_or(old, |(seq, loss, rtt)| {
            self.feedback.adjust(old, seq, loss, rtt)
        });
        let rate = rate.min(self.ceiling.1);
        self.set_rate(rate);
        let motion = {
            let mut state = self.frames.lock().ok()?;
            std::mem::take(&mut state.motion_frames) >= 4
        };
        // 手机主动限流不能作为带宽不足的证据，否则退出小窗要多重建一次解码器。
        self.quality
            .select(if rate == self.ceiling.1 { MAX } else { rate }, motion);
        self.fit();
        Some(rate)
    }

    // 只在实际捕获尺寸变化后重配，避免拉伸窗口时逐帧重建解码器。
    pub(super) fn fit(&mut self) -> Option<()> {
        let input = self.input.current_caps()?;
        let video = input.structure(0)?;
        let (width, height) = self
            .quality
            .current
            .max(self.ceiling.0)
            .dimensions(video.get("width").ok()?, video.get("height").ok()?);
        if (width, height) != self.dimensions {
            self.dimensions = (width, height);
            let mut caps = self.geometry.property::<gst::Caps>("caps");
            let raw = caps.make_mut().structure_mut(0)?;
            raw.set("width", width);
            raw.set("height", height);
            // 属性更新会同步触发管线重协商，不能持有帧探针锁。
            self.geometry.set_property("caps", caps);
            if let Ok(mut state) = self.frames.lock() {
                *state = Frames {
                    waiting: state.waiting,
                    primed: state.primed,
                    ..Frames::default()
                };
            }
        }
        Some(())
    }
}

pub(super) fn encoding(hardware: bool) -> String {
    if hardware {
        format!(
            "nvh264enc name=encoder preset=p1 tune=ultra-low-latency rc-mode=cbr bitrate={START} gop-size=60 zerolatency=true bframes=0 repeat-sequence-header=true vbv-buffer-size=400 \
          ! video/x-h264,profile=constrained-baseline ! rtph264pay config-interval=-1 aggregate-mode=zero-latency mtu=1150 pt=96 \
          ! application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000"
        )
    } else {
        format!(
            "vp8enc name=encoder deadline=1 cpu-used=8 threads=2 lag-in-frames=0 end-usage=cbr buffer-size=300 buffer-initial-size=100 buffer-optimal-size=200 keyframe-max-dist=60 target-bitrate={START}000 \
          ! rtpvp8pay mtu=1150 pt=96 ! application/x-rtp,media=video,encoding-name=VP8,payload=96,clock-rate=90000"
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum VideoPath {
    #[default]
    Vp8,
    Nvenc,
    Cuda,
}

impl VideoPath {
    pub(super) fn processing(self) -> String {
        let (scale, format) = match self {
            Self::Cuda => (
                "cudaupload ! cudaconvertscale add-borders=true",
                "video/x-raw(memory:CUDAMemory),format=NV12",
            ),
            Self::Nvenc => (
                "videoscale ! videoconvert",
                "video/x-raw,format={BGRx,BGRA,RGBx,RGBA,NV12}",
            ),
            Self::Vp8 => ("videoscale ! videoconvert", "video/x-raw,format=I420"),
        };
        format!(
            r#"{scale} ! capsfilter name=geometry caps="{format},width=1280,height=720,framerate=30/1,pixel-aspect-ratio=1/1""#
        )
    }
}

// 驱动和插件注册表可能不同步。只用合成画面实测缩放、转色、编码和打包。
pub(super) fn hardware_path() -> VideoPath {
    let Ok(_plugin) = gst::Plugin::load_by_name("nvcodec") else {
        return VideoPath::Vp8;
    };
    if gst::ElementFactory::find("nvh264enc").is_none() {
        return VideoPath::Vp8;
    }
    if gst::ElementFactory::find("cudaconvertscale").is_some() && probe(VideoPath::Cuda) {
        VideoPath::Cuda
    } else if probe(VideoPath::Nvenc) {
        VideoPath::Nvenc
    } else {
        VideoPath::Vp8
    }
}

fn probe(path: VideoPath) -> bool {
    let Ok(element) = gst::parse::launch(&format!(
        "videotestsrc num-buffers=1 ! video/x-raw,format=BGRx,width=1600,height=900,framerate=30/1 ! {} ! {} ! fakesink",
        path.processing(),
        encoding(true)
    )) else {
        return false;
    };
    let Ok(pipeline) = element.downcast::<gst::Pipeline>() else {
        return false;
    };
    let probe = Pipeline(pipeline);
    let Some(bus) = probe.0.bus() else {
        return false;
    };
    probe.0.set_state(gst::State::Playing).is_ok()
        && bus
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(3),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .is_some_and(|m| m.type_() == gst::MessageType::Eos)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn geometry_preserves_portrait_ultrawide_and_standard_sources() {
        assert_eq!(Size::Full.dimensions(1080, 1920), (720, 1280));
        assert_eq!(Size::Full.dimensions(3840, 1080), (1280, 360));
        assert_eq!(Size::Medium.dimensions(1600, 1200), (720, 540));
        assert_eq!(Size::Low.dimensions(1920, 1080), (640, 360));
    }

    #[test]
    fn text_keeps_detail_and_motion_waits_for_sustained_pressure() {
        let mut quality = Quality::default();
        for _ in 0..10 {
            assert_eq!(quality.select(450, false), None);
        }
        assert_eq!(quality.select(450, true), None);
        assert_eq!(quality.select(450, true), Some(Size::Low));
        for _ in 0..3 {
            assert_eq!(quality.select(850, true), None);
        }
        assert_eq!(quality.select(450, false), None);
        assert_eq!(quality.select(450, false), Some(Size::Full));
        assert_eq!(quality.select(900, true), None);
        assert_eq!(quality.select(900, true), Some(Size::Medium));
        assert_eq!(quality.select(1350, true), None);
        assert_eq!(quality.select(2100, true), None);
        assert_eq!(quality.select(2100, true), Some(Size::Full));
    }

    #[test]
    fn startup_needs_distinct_clean_reports() {
        let mut control = Feedback::default();
        assert_eq!(START, 1400);
        assert_eq!(control.adjust(START, 1, 0.0, 0.1), START);
        assert_eq!(control.adjust(START, 1, 0.0, 0.1), START);
        assert_eq!(control.adjust(START, 2, 0.0, 0.1), 1800);
        assert_eq!(control.adjust(1800, 3, 0.0, 0.1), 1800);
        assert_eq!(control.adjust(1800, 4, 0.0, 0.1), 2200);
        assert_eq!(control.adjust(2200, 5, 0.0, 0.1), 2200);
        assert_eq!(control.adjust(2200, 6, 0.0, 0.1), 2200);
        assert_eq!(control.adjust(2200, 7, 0.0, 0.1), 2470);
    }

    #[test]
    fn startup_keeps_motion_at_30_fps() -> Result<()> {
        gst::init()?;
        let mut gate = Frames::default();
        for value in 0..30_u8 {
            let mut frame = raw_frame(&[value])?;
            frame
                .make_mut()
                .set_pts(gst::ClockTime::from_mseconds(u64::from(value) * 1000 / 30));
            assert!(!gate.skip(&frame, START), "motion frame {value}");
        }
        Ok(())
    }

    #[test]
    fn growing_queue_slows_before_loss_but_a_single_spike_does_not() {
        let mut control = Feedback::default();
        let mut rate = START;
        for (seq, rtt) in [0.10, 0.13, 0.16, 0.19].into_iter().enumerate() {
            rate = control.adjust(rate, seq as u32, 0.0, rtt);
        }
        assert!(rate < START);
        let mut control = Feedback::default();
        assert_eq!(control.adjust(START, 0, 0.0, 0.1), START);
        assert_eq!(control.adjust(START, 1, 0.0, 0.19), START);
        assert_eq!(control.adjust(START, 2, 0.0, 0.10), START);
    }
    #[test]
    fn one_cut_per_report_and_slow_recovery() {
        let mut control = Feedback::default();
        let low = control.adjust(START, 1, 0.12, 0.05);
        assert!(low < START);
        assert_eq!(control.adjust(low, 1, 0.12, 0.05), low);
        for seq in 2..4 {
            assert_eq!(control.adjust(low, seq, 0.0, 0.05), low);
        }
        assert!(control.adjust(low, 4, 0.0, 0.05) > low);
        assert!(control.adjust(low, 5, 0.0, 0.45) < low);
        assert_eq!(control.adjust(MIN, 6, 1.0, 0.4), MIN);
        assert_eq!(control.adjust(MAX, 7, f64::NAN, 0.0), MAX);
    }
    #[test]
    fn delayed_reports_are_ignored_across_sequence_wrap() {
        let mut control = Feedback::default();
        assert_eq!(control.adjust(START, u32::MAX - 1, 0.0, 0.0), START);
        let reduced = control.adjust(START, 1, 0.10, 0.0);
        assert!(reduced < START);
        assert_eq!(control.adjust(reduced, u32::MAX, 1.0, 0.5), reduced);
        assert_eq!(control.adjust(reduced, 1, 1.0, 0.5), reduced);
    }

    #[test]
    fn stable_vpn_and_congestion_bounds() {
        let mut control = Feedback::default();
        let mut rate = START;
        for i in 1..=80 {
            rate = control.adjust(rate, i, 0.0, 0.26);
        }
        assert_eq!(rate, MAX);
        assert!(control.adjust(rate, 81, 0.0, 0.41) < rate);
        for i in 82..=99 {
            rate = control.adjust(rate, i, 0.12, 0.32);
        }
        assert_eq!(rate, MIN);
    }
    fn raw_frame(bytes: &[u8]) -> Result<gst::Buffer> {
        let mut frame = gst::Buffer::with_size(bytes.len())?;
        frame
            .make_mut()
            .copy_from_slice(0, bytes)
            .map_err(|_| "test frame")?;
        Ok(frame)
    }

    #[test]
    fn handshake_passes_one_frame_without_retaining_pixels() -> Result<()> {
        gst::init()?;
        let mut frames = Frames {
            waiting: true,
            ..Default::default()
        };
        let mut first = raw_frame(&[1; 128])?;
        first.make_mut().set_pts(gst::ClockTime::ZERO);
        assert!(!frames.inspect(&first, START, false));
        assert!(!frames.inspect(&first, START, true));
        assert!(frames.inspect(&first, START, false));
        assert!(frames.last.is_none() && frames.sample.is_none() && frames.pts.is_none());
        frames = Frames::default();
        assert!(!frames.inspect(&first, START, false));
        Ok(())
    }

    #[test]
    fn sampling_never_hides_a_single_changed_pixel() -> Result<()> {
        gst::init()?;
        let mut frames = Frames::default();
        let black = raw_frame(&[0u8; 8192])?;
        assert!(!frames.duplicate(&black));
        let mut pixels = vec![0u8; 8192];
        pixels[121] = 1;
        let changed = raw_frame(&pixels)?;
        assert!(!frames.duplicate(&changed));
        assert!(frames.duplicate(&changed));
        let large = gst::Buffer::with_size(MAX_REFERENCE + 1)?;
        assert!(!frames.inspect(&large, START, false));
        assert!(frames.scaled && frames.last.is_none());
        Ok(())
    }

    #[test]
    fn small_edits_and_motion_are_counted_separately() -> Result<()> {
        gst::init()?;
        let mut frames = Frames::default();
        let mut bytes = [0; 8192];
        assert!(!frames.duplicate(&raw_frame(&bytes)?));
        bytes[0] = 255;
        assert!(!frames.duplicate(&raw_frame(&bytes)?));
        assert_eq!(frames.motion_frames, 0);
        bytes.fill(128);
        assert!(!frames.duplicate(&raw_frame(&bytes)?));
        assert_eq!(frames.motion_frames, 1);
        Ok(())
    }

    #[test]
    fn changing_samples_release_the_reference() -> Result<()> {
        gst::init()?;
        let mut frames = Frames::default();
        assert!(!frames.duplicate(&raw_frame(&[0; 8192])?));
        assert!(!frames.duplicate(&raw_frame(&[1; 8192])?));
        assert!(frames.last.is_none());
        assert!(!frames.duplicate(&raw_frame(&[1; 8192])?));
        assert!(frames.duplicate(&raw_frame(&[1; 8192])?));
        Ok(())
    }

    #[test]
    fn static_refresh_and_motion_resume() -> Result<()> {
        gst::init()?;
        let mut gate = Frames::default();
        for (ms, value, rate, drop) in [
            (0, 1, START, false),
            (33, 1, START, true),
            (1000, 1, START, false),
            (1033, 2, START, false),
            (1066, 3, MIN, true),
            (1133, 3, MIN, false),
            (10, 3, MIN, false),
        ] {
            let mut frame = raw_frame(&[value])?;
            frame.make_mut().set_pts(gst::ClockTime::from_mseconds(ms));
            assert_eq!(gate.skip(&frame, rate), drop, "timestamp {ms}");
        }
        Ok(())
    }
}
