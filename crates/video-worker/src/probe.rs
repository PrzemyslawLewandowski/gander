use gander_core::codec::{Capabilities, Codec};
use gstreamer as gst;

pub fn has_element(name: &str) -> bool {
    gst::ElementFactory::find(name).is_some()
}

pub fn pick_sw_h264_encoder() -> Option<&'static str> {
    if has_element("x264enc") {
        Some("x264enc")
    } else if has_element("openh264enc") {
        Some("openh264enc")
    } else {
        None
    }
}

pub fn pick_sw_h264_decoder() -> Option<&'static str> {
    if has_element("avdec_h264") {
        Some("avdec_h264")
    } else if has_element("openh264dec") {
        Some("openh264dec")
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
pub fn pick_win_hw_encoder(codec: Codec) -> Option<&'static str> {
    let candidates: &[&str] = match codec {
        Codec::Av1 => &[
            "d3d12av1enc",
            "nvd3d11av1enc",
            "nvav1enc",
            "qsvav1enc",
            "amfav1enc",
            "mfav1enc",
        ],
        Codec::Hevc => &[
            "d3d12h265enc",
            "nvd3d11h265enc",
            "nvh265enc",
            "qsvh265enc",
            "amfh265enc",
            "mfh265enc",
        ],
        Codec::H264 => &[
            "d3d12h264enc",
            "nvd3d11h264enc",
            "nvh264enc",
            "qsvh264enc",
            "amfh264enc",
            "mfh264enc",
        ],
    };
    candidates.iter().copied().find(|name| has_element(name))
}

#[cfg(target_os = "windows")]
pub fn pick_win_hw_decoder(codec: Codec) -> Option<&'static str> {
    let candidates: &[&str] = match codec {
        Codec::Av1 => &["d3d12av1dec", "d3d11av1dec", "nvav1dec"],
        Codec::Hevc => &["d3d12h265dec", "d3d11h265dec", "nvh265dec"],
        Codec::H264 => &["d3d12h264dec", "d3d11h264dec", "nvh264dec"],
    };
    candidates.iter().copied().find(|name| has_element(name))
}

#[cfg(target_os = "windows")]
pub fn pick_win_capture_src_for_encoder(enc: Option<&str>) -> Option<&'static str> {
    let prefer_d3d11 = enc
        .map(|name| name.starts_with("nvd3d11") || name.starts_with("d3d11"))
        .unwrap_or(false);
    let candidates: [&str; 2] = if prefer_d3d11 {
        ["d3d11screencapturesrc", "d3d12screencapturesrc"]
    } else {
        ["d3d12screencapturesrc", "d3d11screencapturesrc"]
    };
    candidates.into_iter().find(|name| has_element(name))
}

#[cfg(target_os = "windows")]
pub fn pick_win_video_sink() -> &'static str {
    ["d3d12videosink", "d3d11videosink"]
        .into_iter()
        .find(|name| has_element(name))
        .unwrap_or("autovideosink")
}

/// Probe locally available hardware and software GStreamer video codecs.
pub fn probe_capabilities() -> anyhow::Result<Capabilities> {
    gst::init()?;

    let mut hw_encoders = Vec::new();
    let mut hw_decoders = Vec::new();
    let mut sw_encoders = Vec::new();
    let mut sw_decoders = Vec::new();

    #[cfg(target_os = "linux")]
    {
        for (factory, codec) in [
            ("vaav1enc", Codec::Av1),
            ("vah265enc", Codec::Hevc),
            ("vah264enc", Codec::H264),
        ] {
            if has_element(factory) {
                hw_encoders.push(codec);
            }
        }
        for (factory, codec) in [
            ("vaav1dec", Codec::Av1),
            ("vah265dec", Codec::Hevc),
            ("vah264dec", Codec::H264),
        ] {
            if has_element(factory) {
                hw_decoders.push(codec);
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        // Apple Silicon M1-M4 lack hardware AV1 encoders; advertise HEVC & H.264 only.
        for (factory, codec) in [("vtenc_h265", Codec::Hevc), ("vtenc_h264", Codec::H264)] {
            if has_element(factory) {
                hw_encoders.push(codec);
            }
        }
        if let Some(vtdec) = gst::ElementFactory::find("vtdec_hw") {
            let templates = vtdec.static_pad_templates();
            let supports_media = |media: &str| {
                templates.iter().any(|t| {
                    t.direction() == gst::PadDirection::Sink
                        && t.caps().iter().any(|s| s.name() == media)
                })
            };
            if supports_media("video/x-av1") {
                hw_decoders.push(Codec::Av1);
            }
            if supports_media("video/x-h265") {
                hw_decoders.push(Codec::Hevc);
            }
            if supports_media("video/x-h264") {
                hw_decoders.push(Codec::H264);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
            if pick_win_hw_encoder(codec).is_some() {
                hw_encoders.push(codec);
            }
            if pick_win_hw_decoder(codec).is_some() {
                hw_decoders.push(codec);
            }
        }
    }

    if pick_sw_h264_encoder().is_some() {
        sw_encoders.push(Codec::H264);
    }
    if pick_sw_h264_decoder().is_some() {
        sw_decoders.push(Codec::H264);
    }

    Ok(Capabilities {
        hw_encoders,
        hw_decoders,
        sw_encoders,
        sw_decoders,
    })
}
