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
