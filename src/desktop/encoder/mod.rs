//! 编码路径选择、合成帧探测和协商前的单次降级。
mod display;
mod pipeline;
use super::Pipeline;
pub(super) use display::{DisplayGpu, display_gpu};
use gst::prelude::*;
pub(super) use pipeline::{VideoPath, encoding};

impl DisplayGpu {
    /// 缓存只对相同输出类型生效，不能改变编码器优先级。
    fn cached(self, value: &str) -> Option<VideoPath> {
        let (owner, path) = value.split_once(':')?;
        if owner != self.name() {
            return None;
        }
        candidates(self)
            .chain([VideoPath::Vp8])
            .find(|p| p.name() == path)
    }
}

const NVIDIA: [VideoPath; 2] = [VideoPath::Cuda, VideoPath::Nvenc];
const VA: [VideoPath; 3] = [VideoPath::Va, VideoPath::VaLp, VideoPath::VaSystem];

/// 输出厂商只影响探测顺序，最终设备取决于插件和驱动。
fn candidates(gpu: DisplayGpu) -> impl Iterator<Item = VideoPath> {
    let groups = if gpu == DisplayGpu::Amd {
        [VA.as_slice(), NVIDIA.as_slice()]
    } else {
        [NVIDIA.as_slice(), VA.as_slice()]
    };
    groups.into_iter().flatten().copied()
}

/// 仅跳过已验证且仍可用的同一路径的探测。
fn choose_encoder(
    gpu: DisplayGpu,
    cached: Option<VideoPath>,
    available: impl Fn(VideoPath) -> bool,
    test: impl Fn(VideoPath) -> bool,
) -> VideoPath {
    candidates(gpu)
        .find(|&path| available(path) && (Some(path) == cached || test(path)))
        .unwrap_or_default()
}

/// 驱动和插件注册表可能不同步。只用合成画面实测缩放、转色、编码和打包。
pub(super) fn hardware_path() -> (VideoPath, DisplayGpu) {
    let gpu = display_gpu(std::path::Path::new("/sys/class/drm"));
    if let Ok(name) = std::env::var("SIDEKICK_VIDEO_PATH")
        && let Some(path) = candidates(gpu)
            .chain([VideoPath::Vp8])
            .find(|p| p.name() == name && p.available())
    {
        return (path, gpu);
    }
    let cached = std::env::var("SIDEKICK_VIDEO_CACHE")
        .ok()
        .and_then(|value| gpu.cached(&value));
    let path = choose_encoder(gpu, cached, VideoPath::available, probe);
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

/// 此阶段未消费输入通道、未发出 SDP，允许使用同一授权重新准备一次。
pub(super) fn prepare<T, E>(
    path: VideoPath,
    software: bool,
    mut warm: impl FnMut(VideoPath) -> Result<T, E>,
) -> Result<(VideoPath, T), E> {
    match warm(path) {
        Ok(ready) => Ok((path, ready)),
        Err(_) if software && path != VideoPath::Vp8 => {
            warm(VideoPath::Vp8).map(|ready| (VideoPath::Vp8, ready))
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amd_prefers_va_but_does_not_exclude_other_devices() {
        use VideoPath::{Cuda, Va, VaSystem};
        let select = |test: fn(VideoPath) -> bool| {
            choose_encoder(DisplayGpu::Amd, Some(Cuda), |_| true, test)
        };
        assert_eq!(select(|_| true), Va);
        assert_eq!(select(|p| p == VaSystem), VaSystem);
        assert_eq!(select(|_| false), Cuda);
        assert_eq!(DisplayGpu::Intel.cached("amd:va"), None);
    }

    #[test]
    fn retry_only_before_negotiation_and_only_once() {
        use VideoPath::{Va, Vp8};
        for (first, software, expected) in [
            (Va, true, vec![Va, Vp8]),
            (Va, false, vec![Va]),
            (Vp8, true, vec![Vp8]),
        ] {
            let mut attempts = Vec::new();
            let result = prepare(first, software, |p| {
                attempts.push(p);
                Err::<(), _>(p)
            });
            assert!(result.is_err());
            assert_eq!(attempts, expected);
        }
        assert_eq!(
            prepare(Va, true, |path| if path == Va { Err(()) } else { Ok(42) }),
            Ok((Vp8, 42))
        );
        assert_eq!(prepare(Va, true, Ok::<_, ()>), Ok((Va, Va)));
    }
    /// 低优先级缓存不能遮蔽独显，插件消失或探测失败时按顺序降级。
    #[test]
    fn discrete_gpu_precedes_va_and_software_even_with_cache() {
        use VideoPath::{Cuda, Nvenc, Va, VaLp, Vp8};
        for cached in [None, Some(Va), Some(Vp8)] {
            assert_eq!(
                choose_encoder(DisplayGpu::Unknown, cached, |_| true, |_| true),
                Cuda
            );
        }
        assert_eq!(
            choose_encoder(DisplayGpu::Unknown, Some(Va), |_| true, |p| p != Cuda),
            Nvenc
        );
        assert_eq!(
            choose_encoder(DisplayGpu::Unknown, Some(Cuda), |p| p == Va, |_| true),
            Va
        );
        assert_eq!(
            choose_encoder(DisplayGpu::Unknown, Some(Va), |_| true, |_| false),
            Va
        );
        assert_eq!(
            choose_encoder(DisplayGpu::Unknown, None, |_| true, |p| p == VaLp),
            VaLp
        );
        assert_eq!(
            choose_encoder(DisplayGpu::Unknown, None, |_| true, |_| false),
            Vp8
        );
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
        assert_eq!(
            choose_encoder(DisplayGpu::Unknown, None, available, |_| true),
            Va
        );
        assert_eq!(
            choose_encoder(DisplayGpu::Unknown, None, available, |p| p == VaSystem),
            VaSystem
        );
        assert_eq!(
            choose_encoder(DisplayGpu::Unknown, None, available, |_| false),
            Vp8
        );
        assert!(VaSystem.source_import().is_empty());
        assert!(
            VaSystem
                .processing(false)
                .contains("video/x-raw,format=NV12")
        );
        assert!(encoding(VaSystem).starts_with("vah264enc "));
        assert_eq!(DisplayGpu::Amd.cached("amd:va-system"), Some(VaSystem));
    }
}
