//! GStreamer 管线预热与 WebRTC 协商。开始协商后不重复发送 offer。
use super::{Pipeline, Result, capture, encoder, send, transport};
use gst::glib;
use gst::prelude::*;
use gst_webrtc::{
    WebRTCICEGatheringState as Ice, WebRTCPeerConnectionState as Peer,
    WebRTCSessionDescription as Description,
};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
fn describe(rtc: &gst::Element, action: &str, description: &Description) -> Result<()> {
    let promise = gst::Promise::new();
    rtc.emit_by_name::<()>(action, &[description, &promise]);
    if promise.wait() != gst::PromiseResult::Replied
        || promise.get_reply().is_some_and(|v| v.has_field("error"))
    {
        return Err("description rejected".into());
    }
    Ok(())
}

#[derive(Default)]
struct DisconnectGrace(Option<Instant>);

impl DisconnectGrace {
    fn expired(&mut self, state: Peer, now: Instant) -> bool {
        match state {
            Peer::Connected => self.0 = None,
            Peer::Disconnected => {
                self.0.get_or_insert(now);
            }
            Peer::Closed | Peer::Failed => return true,
            _ => {}
        }
        self.0
            .is_some_and(|since| now.duration_since(since) >= Duration::from_secs(8))
    }
}

pub(super) struct Ready {
    pipeline: Pipeline,
    transport: transport::Transport,
    selector: Option<gst::Element>,
    displays: Vec<gst::Element>,
    rtc: gst::Element,
    pad: gst::Pad,
    handshake: gst::PadProbeId,
    bus: gst::Bus,
    count: usize,
}

pub(super) fn warm(sources: &[String], path: encoder::VideoPath, pattern: bool) -> Result<Ready> {
    let hardware = path != encoder::VideoPath::Vp8;
    let processing = path.processing(sources.len() > 1);
    let codec = encoder::encoding(path);

    if pattern {
        eprintln!("test path {path:?}");
    }
    // 每条输入单独命名，启动和切换后暂停非活动来源。
    let (source, branches) = if sources.len() == 1 {
        (sources[0].clone(), String::new())
    } else {
        let inputs = sources
            .iter()
            .enumerate()
            .map(|(i, source)| {
                let (factory, options) = source.split_once(' ').unwrap_or((source, ""));
                format!(
                    "{factory} name=display{i} {options}{} ! screens.sink_{i}",
                    path.source_import()
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        (
            "input-selector name=screens sync-streams=false cache-buffers=false".to_owned(),
            inputs,
        )
    };
    // 仅调试版的合成画面可以注入丢包，正常桌面路径没有额外媒体节点。
    let simulation =
        if cfg!(debug_assertions) && pattern && std::env::var_os("SIDEKICK_TEST_LOSS").is_some() {
            "identity name=loss !"
        } else {
            ""
        };
    // 只排队已缩放的帧，限制高分辨率输入的驻留。队列在编码器前，不能丢弃压缩参考帧。
    let pipeline = Pipeline(
        gst::parse::launch(&format!(
            "{source} \
             ! videorate name=gate drop-only=true ! {processing} \
             ! queue name=scaled max-size-buffers=1 leaky=downstream \
             ! {codec} ! {simulation} webrtcbin name=rtc bundle-policy=max-bundle {branches}"
        ))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "pipeline")?,
    );
    let mut transport = transport::Transport::attach(&pipeline.0, hardware)?;
    let selector = pipeline.0.by_name("screens");
    if let Some(switch) = &selector {
        switch.set_property("active-pad", switch.static_pad("sink_0").ok_or("source")?);
    }
    let displays = (0..sources.len())
        .filter_map(|i| pipeline.0.by_name(&format!("display{i}")))
        .collect::<Vec<_>>();
    // VA 变换后尺寸已是输出尺寸，必须从源 pad 读取当前屏幕的原始宽高。
    if let Some(first) = displays.first() {
        transport.select_source(first)?;
    }

    let rtc = pipeline.0.by_name("rtc").ok_or("rtc")?;
    // 只使用已有接口上的直连候选，禁止 libnice 在路由器创建 UPnP 映射。
    let ice = rtc.property::<glib::Object>("ice-agent");
    if ice.find_property("agent").is_some() {
        let agent = ice.property::<glib::Object>("agent");
        if agent.find_property("upnp").is_some() {
            agent.set_property("upnp", false);
        }
    }
    let bus = pipeline.0.bus().ok_or("bus")?;
    let transceiver = rtc
        .emit_by_name::<Option<gst_webrtc::WebRTCRTPTransceiver>>("get-transceiver", &[&0i32])
        .ok_or("transceiver")?;
    transceiver.set_property("do-nack", true);
    transceiver.set_direction(gst_webrtc::WebRTCRTPTransceiverDirection::Sendonly);
    let pad = rtc.static_pad("sink_0").ok_or("pad")?;
    // 协商需要 RTP caps，但首帧在授权和握手结束时已过期。只拦媒体，保留格式事件。
    let handshake = pad
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            |_, _| gst::PadProbeReturn::Drop,
        )
        .ok_or("handshake probe")?;
    pipeline.0.set_state(gst::State::Playing)?;
    for display in displays.iter().skip(1) {
        let _ = display.set_state(gst::State::Paused);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while pad.current_caps().is_none() {
        if Instant::now() > deadline {
            return Err("source timeout".into());
        }
        tick(&bus, 8)?;
    }
    transport.format_ready()?;

    Ok(Ready {
        pipeline,
        transport,
        selector,
        displays,
        rtc,
        pad,
        handshake,
        bus,
        count: sources.len(),
    })
}

pub(super) fn connect(
    ready: Ready,
    remembered: bool,
    pointer: Option<capture::Input>,
    answer: mpsc::Receiver<String>,
    pattern: bool,
) -> Result<()> {
    let Ready {
        pipeline,
        mut transport,
        selector,
        displays,
        rtc,
        pad,
        handshake,
        bus,
        count,
    } = ready;
    let mut active = 0;
    let trickle = std::env::args().any(|arg| arg == "--trickle");
    let channel = pointer.map(|target| target.attach(&rtc)).transpose()?;
    let promise = gst::Promise::new();
    rtc.emit_by_name::<()>("create-offer", &[&None::<gst::Structure>, &promise]);
    if promise.wait() != gst::PromiseResult::Replied {
        return Err("offer".into());
    }
    let offer = promise
        .get_reply()
        .ok_or("no offer")?
        .get::<Description>("offer")?;
    if trickle {
        let sent = std::sync::atomic::AtomicUsize::new(0);
        rtc.connect("on-ice-candidate", false, move |values| {
            if values.get(1)?.get::<u32>().ok()? == 0
                && let Ok(value) = values.get(2)?.get::<String>()
                && value.starts_with("candidate:")
                && value.len() <= 1024
                && !value.contains(char::is_control)
                && sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32
            {
                let _ = send(&format!("ice {value}"));
            }
            None
        });
    }
    describe(&rtc, "set-local-description", &offer)?;
    let local = if trickle {
        offer
    } else {
        // 独立媒体冒烟工具没有候选回传通道。
        let deadline = Instant::now() + Duration::from_secs(5);
        while rtc.property::<Ice>("ice-gathering-state") != Ice::Complete
            && Instant::now() < deadline
        {
            tick(&bus, 8)?;
        }
        rtc.property::<Option<Description>>("local-description")
            .ok_or("no local")?
    };
    send(&serde_json::to_string(&local.sdp().as_text()?)?)?;
    let text = answer.recv_timeout(Duration::from_secs(20))?;
    let sdp = gst_sdp::SDPMessage::parse_buffer(text.as_bytes())?;
    if sdp.medias_len() != if channel.is_some() { 2 } else { 1 }
        || (channel.is_some() && sdp.media(1).and_then(|m| m.media()) != Some("application"))
        || sdp.media(0).and_then(|m| m.media()) != Some("video")
    {
        return Err("invalid media".into());
    }
    describe(
        &rtc,
        "set-remote-description",
        &Description::new(gst_webrtc::WebRTCSDPType::Answer, sdp),
    )?;
    let deadline = Instant::now() + Duration::from_secs(18);
    let mut handshake = Some(handshake);
    let mut grace = DisconnectGrace::default();
    let mut _inhibitor = None;
    let mut sample = Instant::now();
    let mut started = None;
    let mut switched = false;
    let loss = pipeline.0.by_name("loss");
    let mut settling = pipeline.0.by_name("settle");
    loop {
        // 优先唤醒切屏指令，空闲时维持原有的总线检查频率。
        let wait = if switched {
            66
        } else if started.is_some() {
            200
        } else {
            8
        };
        if channel.is_some() {
            glib::MainContext::default().iteration(false);
        }
        let command = answer.recv_timeout(Duration::from_millis(wait));
        tick(&bus, 0)?;
        if std::mem::take(&mut switched) {
            transport.fit();
        }
        match command {
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Ok(command) if command.starts_with("candidate:") => {
                rtc.emit_by_name::<()>("add-ice-candidate", &[&0_u32, &command]);
            }
            Ok(command) if matches!(command.as_str(), "A" | "B" | "C" | "D") => {
                transport.profile(&command)?;
            }
            Ok(index) => {
                let index = index.parse::<usize>()?.checked_sub(1).ok_or("source")?;
                let switch = selector.as_ref().ok_or("selector")?;
                let pad = switch
                    .static_pad(&format!("sink_{index}"))
                    .ok_or("source")?;
                if index == active {
                    continue;
                }
                let next = displays.get(index).ok_or("source")?;
                next.set_state(gst::State::Playing)?;
                switch.set_property("active-pad", pad);
                if let Some(old) = displays.get(active) {
                    let _ = old.set_state(gst::State::Paused);
                }
                transport.select_source(next)?;
                active = index;
                // 先让新输入协商格式，再调整输出比例，避免硬编连续重配。
                switched = true;
                transport.connected()?;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if started.is_some() {
            transport.feedback(&rtc);
        }
        if started.is_some() && sample.elapsed() >= Duration::from_secs(1) {
            sample = Instant::now();
            if started.is_some_and(|start: Instant| start.elapsed() >= Duration::from_secs(11))
                && let Some(source) = settling.take()
            {
                source.set_property_from_str("pattern", "smpte75");
            }
            if let (Some(element), Some(start)) = (&loss, started) {
                let seconds = sample.duration_since(start).as_secs();
                element.set_property(
                    "drop-probability",
                    if (3..8).contains(&seconds) {
                        0.10_f32
                    } else {
                        0.0_f32
                    },
                );
            }
            if let Some(rate) = transport.update()
                && pattern
            {
                eprintln!("test video target {rate} kbps");
            }
        }
        let state = rtc.property::<Peer>("connection-state");
        if started.is_some() && grace.expired(state, Instant::now()) {
            return send("interrupted");
        }
        match state {
            Peer::Connected => {
                let Some(probe) = handshake.take() else {
                    continue;
                };
                transport.fit();
                pad.remove_probe(probe);
                transport.connected()?;
                send(&format!("live {} {remembered}", count))?;
                if !pattern {
                    _inhibitor = capture::inhibit_stream();
                }
                sample = Instant::now();
                started = Some(sample);
            }
            Peer::Closed | Peer::Failed => return Err("disconnected".into()),
            _ if started.is_none() && Instant::now() > deadline => return Err("timeout".into()),
            _ => {}
        }
    }
}

fn tick(bus: &gst::Bus, millis: u64) -> Result<()> {
    if bus
        .timed_pop_filtered(
            gst::ClockTime::from_mseconds(millis),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        )
        .is_some()
    {
        return Err("media stopped".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_disconnect_grace_is_bounded_and_resets() {
        let now = Instant::now();
        let mut grace = DisconnectGrace::default();
        assert!(!grace.expired(Peer::Disconnected, now));
        assert!(!grace.expired(Peer::Connecting, now + Duration::from_secs(5)));
        assert!(grace.expired(Peer::Disconnected, now + Duration::from_secs(8)));
        assert!(!grace.expired(Peer::Connected, now + Duration::from_secs(9)));
        assert!(!grace.expired(Peer::Disconnected, now + Duration::from_secs(10)));
        assert!(grace.expired(Peer::Failed, now));
        assert!(grace.expired(Peer::Closed, now));
    }
}
