//! 2026-12-22 优化上传前判重、多屏 VA 导入和 VP8 实时编码。
//! 2026-12-22 依据 RTP 格式就绪状态结束预热，兼容多帧启动的编码器，优先 NVIDIA 硬编。
//! 单向视频调度。接收端 RTCP 反馈控制码率，画面变化和可用码率共同决定分辨率。
use super::{Pipeline, Result};
use gst::prelude::*;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

// 从完整帧率的最低档开始，避免首个 RTCP 报告到达前就占满窄链路。
const START: u32 = 1400;
const WARM_TARGET: u32 = 2200;
const MIN: u32 = 350;
const MAX: u32 = 5000;

#[derive(Default)]
struct Feedback {
    sequence: Option<u32>,
    good: u8,
    clean: u8,
    proven_rate: u32,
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
        // 只向曾经无排队接收过的速率快速恢复。新网络尚未证明容量时仍小步探测。
        if loss == 0.0 && queued < 0.015 {
            self.clean = self.clean.saturating_add(1);
            if self.clean >= 2 {
                self.proven_rate = self.proven_rate.max(rate.min(1650));
            }
        } else {
            self.clean = 0;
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
                let normal = (rate + rate / 10 + 50).min(MAX);
                if self.clean >= 3 && rate < self.proven_rate {
                    return normal.max((rate + rate / 4 + 80).min(self.proven_rate));
                }
                return normal;
            }
        } else {
            self.good = 0;
        }
        rate
    }
}

// 采样不读取本地地址、SDP 或媒体内容。只处理主视频流最近一次接收报告。
type Report = (u32, f64, f64);
struct PendingReport {
    promise: gst::Promise,
    reply: mpsc::Receiver<Option<Report>>,
    since: Instant,
}

impl PendingReport {
    fn request(rtc: &gst::Element) -> Self {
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
        Self {
            promise,
            reply: rx,
            since: Instant::now(),
        }
    }
}

impl Drop for PendingReport {
    fn drop(&mut self) {
        self.promise.interrupt();
    }
}

// 1440p BGRx 可直接比较。超限时仅比较缩放后的可读帧，绝不为判重回读显存。
const MAX_REFERENCE: usize = 16 * 1024 * 1024;
/// 从开始采集到直连成功，预热和暂停都不保留判重帧。
#[derive(Clone, Copy, Default)]
enum VideoPhase {
    Warming,
    Negotiating,
    #[default]
    Live,
}

#[derive(Default)]
struct Frames {
    last: Option<gst::Buffer>,
    pts: Option<u64>,
    scaled: bool,
    sample: Option<[u8; 256]>,
    hot: usize,
    motion_frames: u16,
    phase: VideoPhase,
}

impl Frames {
    fn readable(mem: &gst::MemoryRef) -> bool {
        mem.is_type("SystemMemory") || (mem.is_type("fd") && !mem.is_type("dmabuf"))
    }

    /// 返回是否丢弃此帧。硬编可能需要多帧才能公布 RTP 格式。
    fn inspect(&mut self, buffer: &gst::Buffer, rate: u32, scaled: bool) -> bool {
        match self.phase {
            VideoPhase::Warming => return false,
            VideoPhase::Negotiating => return true,
            VideoPhase::Live => {}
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
    /// 先查热点，再按大块比较，变化时只细分命中的块。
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
        {
            let old = before.as_slice();
            // PipeWire 未提供变化矩形时优先检查上次变化的 4 KiB 区域。
            // 只有完整比较一致才允许跳帧，避免漏掉细小文字或光标变化。
            if old.len() == raw.len() {
                let start = self.hot.min(raw.len());
                let end = (start + 4096).min(raw.len());
                if old[start..end] == raw[start..end] {
                    const BLOCK: usize = 32 * 1024;
                    let changed = old
                        .chunks(BLOCK)
                        .zip(raw.chunks(BLOCK))
                        .enumerate()
                        .find(|(_, (a, b))| a != b);
                    let Some((index, (a, b))) = changed else {
                        return true;
                    };
                    if let Some(page) = a.chunks(4096).zip(b.chunks(4096)).position(|(x, y)| x != y)
                    {
                        self.hot = index * BLOCK + page * 4096;
                    }
                }
            }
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
    pending: Option<PendingReport>,
    next_report: Instant,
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
            phase: VideoPhase::Warming,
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
            pending: None,
            next_report: Instant::now(),
            input: gate.static_pad("sink").ok_or("capture format")?,
            dimensions: (1280, 720),
            geometry: pipeline.by_name("geometry").ok_or("video caps")?,
            quality: Quality::default(),
            ceiling: (Size::Full, MAX),
        })
    }

    /// RTP 格式已就绪，暂停后续输入直到连接成功。
    pub(super) fn format_ready(&self) -> Result<()> {
        self.frames.lock().map_err(|_| "frame gate")?.phase = VideoPhase::Negotiating;
        Ok(())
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

    // 最多一个未完成请求，统计超时不阻塞切屏和键鼠控制。
    pub(super) fn feedback(&mut self, rtc: &gst::Element) {
        if let Some(pending) = &self.pending {
            match pending.reply.try_recv() {
                Ok(Some((seq, loss, rtt))) => {
                    let old = self.rate.load(Ordering::Relaxed);
                    let rate = self.feedback.adjust(old, seq, loss, rtt);
                    self.set_rate(rate.min(self.ceiling.1));
                }
                Err(mpsc::TryRecvError::Empty)
                    if pending.since.elapsed() < Duration::from_millis(800) =>
                {
                    return;
                }
                _ => {}
            }
            self.pending = None;
        }
        let now = Instant::now();
        if now >= self.next_report {
            self.pending = Some(PendingReport::request(rtc));
            let fast = !self.feedback.warmup_done || self.rate.load(Ordering::Relaxed) < START;
            self.next_report = now + Duration::from_millis(if fast { 400 } else { 1000 });
        }
    }

    pub(super) fn update(&mut self) -> Option<u32> {
        let rate = self.rate.load(Ordering::Relaxed);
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
    pub(super) fn select_source(&mut self, source: &gst::Element) -> Result<()> {
        self.input = source.static_pad("src").ok_or("capture source")?;
        Ok(())
    }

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
                    phase: state.phase,
                    ..Frames::default()
                };
            }
        }
        Some(())
    }
}

/// VP8 采用面向桌面共享的静态阈值，减少小画面线程同步。
pub(super) fn encoding(path: VideoPath) -> String {
    if path != VideoPath::Vp8 {
        let encoder = if matches!(path, VideoPath::Va | VideoPath::VaLp) {
            format!(
                "{} name=encoder rate-control=cbr bitrate={START} key-int-max=60 b-frames=0 target-usage=7",
                path.element()
            )
        } else {
            format!(
                "nvh264enc name=encoder preset=p1 tune=ultra-low-latency rc-mode=cbr bitrate={START} gop-size=60 zerolatency=true bframes=0 repeat-sequence-header=true vbv-buffer-size=400"
            )
        };
        format!(
            "{encoder} ! video/x-h264,profile=constrained-baseline ! rtph264pay config-interval=-1 aggregate-mode=zero-latency mtu=1150 pt=96 ! application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000"
        )
    } else {
        format!(
            "vp8enc name=encoder deadline=1 cpu-used=8 threads=1 static-threshold=100 lag-in-frames=0 end-usage=cbr buffer-size=300 buffer-initial-size=100 buffer-optimal-size=200 keyframe-max-dist=60 target-bitrate={START}000 \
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
    Va,
    VaLp,
}

impl VideoPath {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Cuda => "cuda",
            Self::Nvenc => "nvenc",
            Self::Va => "va",
            Self::VaLp => "valp",
            Self::Vp8 => "vp8",
        }
    }
    fn element(self) -> &'static str {
        match self {
            Self::Va => "vah264enc",
            Self::VaLp => "vah264lpenc",
            Self::Cuda | Self::Nvenc => "nvh264enc",
            Self::Vp8 => "vp8enc",
        }
    }
    fn available(self) -> bool {
        // CUDA 转换元素在 nvcodec 加载驱动后才动态注册。先查询注册表会误判。
        if matches!(self, Self::Cuda | Self::Nvenc) && gst::Plugin::load_by_name("nvcodec").is_err()
        {
            return false;
        }
        let has = |name| gst::ElementFactory::find(name).is_some();
        has(self.element())
            && match self {
                Self::Va | Self::VaLp => has("vapostproc"),
                Self::Cuda => has("cudaconvertscale") && has("cudaupload"),
                _ => true,
            }
    }

    const VA_PROCESS: &'static str = r#"capsfilter caps="video/x-raw(memory:DMABuf),format=DMA_DRM;video/x-raw(memory:DMABuf);video/x-raw(memory:VAMemory);video/x-raw" ! vapostproc add-borders=true"#;
    // 每个来源使用独立的 VA 导入池，避免复用另一屏的帧尺寸和步幅。
    // 只用于多屏，单屏仍在同一个处理器内完成导入、缩放和转色。
    /// 多屏 VA 在缩放前丢弃超出输出上限的帧，保持每屏独立导入。
    pub(super) fn source_import(self) -> String {
        match self {
            Self::Va | Self::VaLp => format!(
                " ! videorate drop-only=true max-rate=30 ! {}",
                Self::VA_PROCESS
            ),
            _ => String::new(),
        }
    }

    pub(super) fn processing(self, multi: bool) -> String {
        let (scale, format) = match self {
            Self::Va | Self::VaLp => (
                if multi { "" } else { Self::VA_PROCESS },
                "video/x-raw(memory:VAMemory),format=NV12",
            ),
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
        let join = if scale.is_empty() { "" } else { " ! " };
        format!(
            r#"{scale}{join}capsfilter name=geometry caps="{format},width=1280,height=720,framerate=30/1,pixel-aspect-ratio=1/1""#
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum DisplayGpu {
    Nvidia,
    Va,
    #[default]
    Unknown,
}

impl DisplayGpu {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Nvidia => "nvidia",
            Self::Va => "va",
            Self::Unknown => "unknown",
        }
    }

    /// 缓存只对相同输出类型生效，不能改变编码器优先级。
    fn cached(self, value: &str) -> Option<VideoPath> {
        let (owner, path) = value.split_once(':')?;
        if owner != self.name() {
            return None;
        }
        HARDWARE_ORDER
            .into_iter()
            .chain([VideoPath::Vp8])
            .find(|p| p.name() == path)
    }
}

// 息屏时全部输出可能暂时 disabled。只在没有启用输出时参考已连接的接口。
fn output_owner(outputs: impl IntoIterator<Item = (bool, DisplayGpu)>) -> DisplayGpu {
    let mut owners = [None; 2];
    for (enabled, gpu) in outputs {
        let owner = &mut owners[usize::from(enabled)];
        *owner = Some(match *owner {
            Some(previous) if previous != gpu => DisplayGpu::Unknown,
            _ => gpu,
        });
    }
    owners[1].or(owners[0]).unwrap_or_default()
}

pub(super) fn display_gpu(root: &std::path::Path) -> DisplayGpu {
    let Ok(entries) = std::fs::read_dir(root) else {
        return DisplayGpu::Unknown;
    };
    output_owner(entries.flatten().take(256).filter_map(|entry| {
        let name = entry.file_name();
        let (card, _) = name.to_str()?.split_once('-')?;
        card.strip_prefix("card")?.parse::<u32>().ok()?;
        let read = |file| std::fs::read_to_string(entry.path().join(file)).ok();
        if read("status")?.trim() != "connected" {
            return None;
        }
        let enabled = read("enabled").is_some_and(|v| v.trim() == "enabled");
        let vendor =
            std::fs::read_to_string(root.join(card).join("device/vendor")).unwrap_or_default();
        let gpu = match vendor.trim() {
            "0x10de" => DisplayGpu::Nvidia,
            "0x8086" | "0x1002" => DisplayGpu::Va,
            _ => DisplayGpu::Unknown,
        };
        Some((enabled, gpu))
    }))
}

/// 即使显示器接在核显上，也先尝试独显缩放和编码。
const HARDWARE_ORDER: [VideoPath; 4] = [
    VideoPath::Cuda,
    VideoPath::Nvenc,
    VideoPath::Va,
    VideoPath::VaLp,
];

/// 仅跳过已验证且仍可用的同一路径的探测。
fn choose_encoder(
    cached: Option<VideoPath>,
    available: impl Fn(VideoPath) -> bool,
    test: impl Fn(VideoPath) -> bool,
) -> VideoPath {
    HARDWARE_ORDER
        .into_iter()
        .find(|&path| available(path) && (Some(path) == cached || test(path)))
        .unwrap_or_default()
}

/// 驱动和插件注册表可能不同步。只用合成画面实测缩放、转色、编码和打包。
pub(super) fn hardware_path() -> (VideoPath, DisplayGpu) {
    let gpu = display_gpu(std::path::Path::new("/sys/class/drm"));
    if let Ok(name) = std::env::var("SIDEKICK_VIDEO_PATH")
        && let Some(path) = HARDWARE_ORDER
            .into_iter()
            .chain([VideoPath::Vp8])
            .find(|p| p.name() == name && p.available())
    {
        return (path, gpu);
    }
    let cached = std::env::var("SIDEKICK_VIDEO_CACHE")
        .ok()
        .and_then(|value| gpu.cached(&value));
    let path = choose_encoder(cached, VideoPath::available, probe);
    (path, gpu)
}

fn probe(path: VideoPath) -> bool {
    let Ok(element) = gst::parse::launch(&format!(
        "videotestsrc num-buffers=1 ! video/x-raw,format=BGRx,width=1600,height=900,framerate=30/1 ! {} ! {} ! fakesink",
        path.processing(false),
        encoding(path)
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
    /// 输出类型只决定缓存归属。
    #[test]
    fn output_owner_tracks_enabled_displays() {
        use DisplayGpu::{Nvidia, Unknown, Va};
        for (outputs, expected) in [
            (vec![], Unknown),
            (vec![(false, Nvidia)], Nvidia),
            (vec![(true, Va), (false, Nvidia)], Va),
            (vec![(false, Va), (true, Nvidia)], Nvidia),
            (vec![(true, Nvidia), (true, Nvidia)], Nvidia),
            (vec![(true, Nvidia), (true, Va)], Unknown),
            (vec![(true, Unknown), (true, Nvidia)], Unknown),
        ] {
            assert_eq!(output_owner(outputs), expected);
        }
    }

    /// 低优先级缓存不能遮蔽独显，插件消失或探测失败时按顺序降级。
    #[test]
    fn discrete_gpu_precedes_va_and_software_even_with_cache() {
        use VideoPath::{Cuda, Nvenc, Va, VaLp, Vp8};
        for cached in [None, Some(Va), Some(Vp8)] {
            assert_eq!(choose_encoder(cached, |_| true, |_| true), Cuda);
        }
        assert_eq!(choose_encoder(Some(Va), |_| true, |p| p != Cuda), Nvenc);
        assert_eq!(choose_encoder(Some(Cuda), |p| p == Va, |_| true), Va);
        assert_eq!(choose_encoder(Some(Va), |_| true, |_| false), Va);
        assert_eq!(choose_encoder(None, |_| true, |p| p == VaLp), VaLp);
        assert_eq!(choose_encoder(None, |_| true, |_| false), Vp8);
    }

    #[test]
    fn cache_tracks_output_family_including_software_fallback() {
        use DisplayGpu::{Nvidia, Unknown, Va};
        assert_eq!(Nvidia.cached("nvidia:va"), Some(VideoPath::Va));
        assert_eq!(Va.cached("nvidia:cuda"), None);
        assert_eq!(Nvidia.cached("va:vp8"), None);
        assert_eq!(Unknown.cached("unknown:vp8"), Some(VideoPath::Vp8));
        assert_eq!(Unknown.cached("unknown:invalid"), None);
    }

    /// 多屏先限帧再启动 VA，软件路径保持实时单线程。
    #[test]
    fn limit_before_va_and_avoid_vp8_thread_sync() {
        for path in [VideoPath::Va, VideoPath::VaLp] {
            assert!(
                path.source_import()
                    .starts_with(" ! videorate drop-only=true max-rate=30 ! ")
            );
        }
        assert!(encoding(VideoPath::Vp8).contains("threads=1 static-threshold=100"));
    }

    #[test]
    fn multi_display_import_is_scoped_to_va_sources() {
        for path in [VideoPath::Va, VideoPath::VaLp] {
            assert!(path.source_import().contains("vapostproc"));
            assert!(path.source_import().contains("memory:DMABuf"));
            assert!(!path.processing(true).contains("vapostproc"));
            assert!(path.processing(true).contains("memory:VAMemory"));
        }
        for path in [VideoPath::Cuda, VideoPath::Nvenc, VideoPath::Vp8] {
            assert!(path.source_import().is_empty());
        }
    }

    #[test]
    fn va_keeps_scaled_frames_in_video_memory() {
        for path in [VideoPath::Va, VideoPath::VaLp] {
            let processing = path.processing(false);
            assert!(processing.contains("memory:VAMemory"));
            assert!(processing.contains("memory:DMABuf"));
            assert!(encoding(path).contains("b-frames=0"));
            assert!(encoding(path).starts_with(path.element()));
        }
    }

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
    fn clean_recovery_is_capped_and_queueing_disables_it() {
        let mut control = Feedback::default();
        let mut rate = 1800;
        for i in 1..=2 {
            rate = control.adjust(rate, i, 0.0, 0.10);
        }
        for i in 3..=7 {
            rate = control.adjust(rate, i, 0.1, 0.10);
        }
        assert_eq!(rate, MIN);
        for i in 8..=10 {
            rate = control.adjust(rate, i, 0.0, 0.12);
        }
        assert_eq!(rate, 435);
        for i in 11..=22 {
            rate = control.adjust(rate, i, 0.0, 0.10);
        }
        assert!((1400..=1650).contains(&rate));
        assert!(control.adjust(rate, 23, 0.08, 0.10) < rate);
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

    /// 编码器预热可能跨越多帧，暂停期的在途帧也必须丢弃。
    #[test]
    fn handshake_warms_until_format_then_pauses_until_connected() -> Result<()> {
        gst::init()?;
        let mut frames = Frames {
            phase: VideoPhase::Warming,
            ..Default::default()
        };
        let mut first = raw_frame(&[1; 128])?;
        first.make_mut().set_pts(gst::ClockTime::ZERO);
        for _ in 0..6 {
            assert!(!frames.inspect(&first, START, false));
            assert!(!frames.inspect(&first, START, true));
        }
        frames.phase = VideoPhase::Negotiating;
        assert!(frames.inspect(&first, START, false));
        assert!(frames.inspect(&first, START, true));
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
        pixels[7001] = 1;
        assert!(!frames.duplicate(&raw_frame(&pixels)?));
        assert_eq!(frames.hot, 4096);
        pixels[7002] = 1;
        assert!(!frames.duplicate(&raw_frame(&pixels)?));
        assert!(frames.duplicate(&raw_frame(&pixels)?));
        let large = gst::Buffer::with_size(MAX_REFERENCE + 1)?;
        assert!(!frames.inspect(&large, START, false));
        assert!(frames.scaled && frames.last.is_none());
        Ok(())
    }

    /// 最后不足一页的像素也需要精确判断。
    #[test]
    fn upload_detects_changes_in_partial_last_block() -> Result<()> {
        gst::init()?;
        let mut frames = Frames::default();
        let mut data = vec![0; 65537];
        assert!(!frames.duplicate(&raw_frame(&data)?));
        data[65536] = 1;
        assert!(!frames.duplicate(&raw_frame(&data)?));
        assert_eq!(frames.hot, 65536);
        assert!(frames.duplicate(&raw_frame(&data)?));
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
