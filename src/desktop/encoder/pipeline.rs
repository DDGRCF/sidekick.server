//! 投屏编码器、转色与缩放管线。传输控制不依赖显卡类型。
use super::super::transport::START;

/// VP8 采用面向桌面共享的静态阈值，减少小画面线程同步。
pub(in crate::desktop) fn encoding(path: VideoPath) -> String {
    let encoder = match path {
        VideoPath::Va | VideoPath::VaLp => {
            format!(
                "{} name=encoder rate-control=cbr bitrate={START} key-int-max=60 b-frames=0 target-usage=7",
                path.element()
            )
        }
        VideoPath::VaSystem => {
            // 没有可用 VA 后处理器时，以系统内存 NV12 输入，省去可选驱动参数。
            format!("vah264enc name=encoder bitrate={START} key-int-max=60 b-frames=0")
        }
        VideoPath::Cuda | VideoPath::Nvenc => {
            format!(
                "nvh264enc name=encoder preset=p1 tune=ultra-low-latency rc-mode=cbr bitrate={START} gop-size=60 zerolatency=true bframes=0 repeat-sequence-header=true vbv-buffer-size=400"
            )
        }
        VideoPath::Vp8 => {
            return format!(
                "vp8enc name=encoder deadline=1 cpu-used=8 threads=1 static-threshold=100 lag-in-frames=0 end-usage=cbr buffer-size=300 buffer-initial-size=100 buffer-optimal-size=200 keyframe-max-dist=60 target-bitrate={START}000 \
          ! rtpvp8pay mtu=1150 pt=96 ! application/x-rtp,media=video,encoding-name=VP8,payload=96,clock-rate=90000"
            );
        }
    };
    format!(
        "{encoder} ! video/x-h264,profile=constrained-baseline ! rtph264pay config-interval=-1 aggregate-mode=zero-latency mtu=1150 pt=96 ! application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000"
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::desktop) enum VideoPath {
    #[default]
    Vp8,
    Nvenc,
    Cuda,
    Va,
    VaLp,
    VaSystem,
}

impl VideoPath {
    pub(in crate::desktop) fn name(self) -> &'static str {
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
    pub(super) fn available(self) -> bool {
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
    pub(in crate::desktop) fn source_import(self) -> String {
        match self {
            Self::Va | Self::VaLp => format!(
                " ! videorate drop-only=true max-rate=30 ! {}",
                Self::VA_PROCESS
            ),
            _ => String::new(),
        }
    }

    pub(in crate::desktop) fn processing(self, multi: bool) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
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
