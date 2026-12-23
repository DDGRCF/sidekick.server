//! 根据 DRM 连接器推断显示输出，不将它视为编码器设备标识。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::desktop) enum DisplayGpu {
    Nvidia,
    Intel,
    Amd,
    #[default]
    Unknown,
}

impl DisplayGpu {
    pub(in crate::desktop) fn name(self) -> &'static str {
        match self {
            Self::Nvidia => "nvidia",
            Self::Intel => "intel",
            Self::Amd => "amd",
            Self::Unknown => "unknown",
        }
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

pub(in crate::desktop) fn display_gpu(root: &std::path::Path) -> DisplayGpu {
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
        assert_eq!(intel.name(), "intel");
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
}
