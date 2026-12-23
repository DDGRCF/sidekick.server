//! Linux 投屏编码管线与合成帧探测。传输控制不依赖显卡类型。
use super::{Pipeline, transport::START};
use gst::prelude::*;

/// VP8 采用面向桌面共享的静态阈值，减少小画面线程同步。
pub(super) fn encoding(path: VideoPath) -> String {
    if path != VideoPath::Vp8 {
        let encoder = if matches!(path, VideoPath::Va | VideoPath::VaLp) {
            format!(
                "{} name=encoder rate-control=cbr bitrate={START} key-int-max=60 b-frames=0 target-usage=7",
                path.element()
            )
        } else if path == VideoPath::VaSystem {
            // 没有可用 VA 后处理器时，以系统内存 NV12 输入，省去可选驱动参数。
            format!("vah264enc name=encoder bitrate={START} key-int-max=60 b-frames=0")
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
    VaSystem,
}

impl VideoPath {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Cuda => "cuda",
            Self::Nvenc => "nvenc",
            Self::Va => "va",
            Self::VaLp => "valp",
            Self::VaSystem => "va-system",
            Self::Vp8 => "vp8",
        }
    }
    fn element(self) -> &'static str {
        match self {
            Self::Va | Self::VaSystem => "vah264enc",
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
            Self::VaSystem => ("videoscale ! videoconvert", "video/x-raw,format=NV12"),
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
    Intel,
    Amd,
    #[default]
    Unknown,
}

impl DisplayGpu {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Nvidia => "nvidia",
            Self::Intel => "intel",
            Self::Amd => "amd",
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
            "0x8086" => DisplayGpu::Intel,
            "0x1002" => DisplayGpu::Amd,
            _ => DisplayGpu::Unknown,
        };
        Some((enabled, gpu))
    }))
}

/// 即使显示器接在核显上，也先尝试独显缩放和编码。
const HARDWARE_ORDER: [VideoPath; 5] = [
    VideoPath::Cuda,
    VideoPath::Nvenc,
    VideoPath::Va,
    VideoPath::VaLp,
    VideoPath::VaSystem,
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
    #[test]
    fn amd_output_has_its_own_cache_key() -> std::io::Result<()> {
        use std::fs;
        let root = std::env::temp_dir().join(format!("docklet-drm-{}", std::process::id()));
        fs::create_dir(&root)?;
        fs::create_dir_all(root.join("card2/device"))?;
        fs::create_dir(root.join("card2-DP-1"))?;
        fs::write(root.join("card2-DP-1/status"), "connected\n")?;
        fs::write(root.join("card2-DP-1/enabled"), "enabled\n")?;
        fs::write(root.join("card2/device/vendor"), "0x1002\n")?;
        let amd = display_gpu(&root);
        fs::write(root.join("card2/device/vendor"), "0x8086\n")?;
        let intel = display_gpu(&root);
        fs::remove_dir_all(root)?;
        assert_eq!(amd.name(), "amd");
        assert_ne!(amd, intel);
        assert_eq!(amd.cached("amd:va"), Some(VideoPath::Va));
        assert_eq!(intel.cached("amd:va"), None);
        Ok(())
    }

    /// 输出类型只决定缓存归属。
    #[test]
    fn output_owner_tracks_enabled_displays() {
        use DisplayGpu::{Intel, Nvidia, Unknown};
        for (outputs, expected) in [
            (vec![], Unknown),
            (vec![(false, Nvidia)], Nvidia),
            (vec![(true, Intel), (false, Nvidia)], Intel),
            (vec![(false, Intel), (true, Nvidia)], Nvidia),
            (vec![(true, Nvidia), (true, Nvidia)], Nvidia),
            (vec![(true, Nvidia), (true, Intel)], Unknown),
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
        use DisplayGpu::{Intel, Nvidia, Unknown};
        assert_eq!(Nvidia.cached("nvidia:va"), Some(VideoPath::Va));
        assert_eq!(Intel.cached("nvidia:cuda"), None);
        assert_eq!(Nvidia.cached("intel:vp8"), None);
        assert_eq!(Unknown.cached("unknown:vp8"), Some(VideoPath::Vp8));
        assert_eq!(Unknown.cached("unknown:invalid"), None);
    }

    #[test]
    fn va_system_memory_fallback_still_encodes_h264() {
        use VideoPath::{Va, VaSystem, Vp8};
        let available = |p| matches!(p, Va | VaSystem);
        assert_eq!(choose_encoder(None, available, |_| true), Va);
        assert_eq!(choose_encoder(None, available, |p| p == VaSystem), VaSystem);
        assert_eq!(choose_encoder(None, available, |_| false), Vp8);
        assert!(VaSystem.source_import().is_empty());
        assert!(
            VaSystem
                .processing(false)
                .contains("video/x-raw,format=NV12")
        );
        assert!(encoding(VaSystem).starts_with("vah264enc "));
        assert_eq!(DisplayGpu::Amd.cached("amd:va-system"), Some(VaSystem));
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
}
