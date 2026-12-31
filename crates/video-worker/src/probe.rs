use gander_core::codec::{Capabilities, Codec, HEVC_PROFILE_PRIORITY, HevcProfile};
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

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn win_encoder_uses_d3d11_zero_copy(enc: &str) -> bool {
    enc.starts_with("nvd3d11")
        || enc.starts_with("d3d11")
        || enc.starts_with("qsv")
        || enc.starts_with("amf")
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn linux_hw_encoder_candidates(codec: Codec) -> &'static [&'static str] {
    match codec {
        Codec::Av1 => &["vaav1enc", "nvautogpuav1enc", "nvav1enc"],
        Codec::Hevc => &["vah265enc", "nvautogpuh265enc", "nvh265enc"],
        Codec::H264 => &["vah264enc", "nvautogpuh264enc", "nvh264enc"],
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn linux_hw_decoder_candidates(codec: Codec) -> &'static [&'static str] {
    match codec {
        Codec::Av1 => &["vaav1dec", "nvav1dec"],
        Codec::Hevc => &["vah265dec", "nvh265dec"],
        Codec::H264 => &["vah264dec", "nvh264dec"],
    }
}

#[cfg(target_os = "linux")]
pub fn pick_linux_hw_encoder(codec: Codec) -> Option<&'static str> {
    linux_hw_encoder_candidates(codec)
        .iter()
        .copied()
        .find(|name| has_element(name))
}

#[cfg(target_os = "linux")]
pub fn pick_linux_hw_decoder(codec: Codec) -> Option<&'static str> {
    linux_hw_decoder_candidates(codec)
        .iter()
        .copied()
        .find(|name| has_element(name))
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
    let prefer_d3d11 = enc.map(win_encoder_uses_d3d11_zero_copy).unwrap_or(false);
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

fn inspect_hevc_profiles_from_caps(caps: &gst::Caps) -> (Vec<HevcProfile>, bool) {
    let mut found = Vec::new();
    let mut saw_unconstrained = false;

    for s in caps.iter() {
        if s.name() != "video/x-h265" {
            continue;
        }
        if let Ok(profile) = s.get::<String>("profile") {
            if let Some(p) = HevcProfile::from_gst_profile(&profile) {
                found.push(p);
            }
        } else if let Ok(list) = s.get::<gst::List>("profile") {
            for val in list.iter() {
                if let Ok(profile) = val.get::<String>()
                    && let Some(p) = HevcProfile::from_gst_profile(&profile)
                {
                    found.push(p);
                }
            }
        } else {
            saw_unconstrained = true;
        }
    }

    let ordered = HEVC_PROFILE_PRIORITY
        .into_iter()
        .filter(|p| found.contains(p))
        .collect();
    (ordered, saw_unconstrained)
}

#[cfg(test)]
fn probe_hevc_profiles_from_caps(caps: &gst::Caps) -> Vec<HevcProfile> {
    let (profiles, saw_unconstrained) = inspect_hevc_profiles_from_caps(caps);
    if profiles.is_empty() && saw_unconstrained {
        // Wildcard video/x-h265 caps: advertise only the universal 8-bit 4:2:0 baseline.
        return vec![HevcProfile::Main];
    }
    profiles
}

fn probe_hevc_profiles(factory_name: &str, direction: gst::PadDirection) -> Vec<HevcProfile> {
    let Some(factory) = gst::ElementFactory::find(factory_name) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut saw_unconstrained = false;
    for tmpl in factory.static_pad_templates() {
        if tmpl.direction() != direction {
            continue;
        }
        let (profiles, unconstrained) = inspect_hevc_profiles_from_caps(&tmpl.caps());
        found.extend(profiles);
        saw_unconstrained |= unconstrained;
    }
    if found.is_empty() {
        if saw_unconstrained {
            return vec![HevcProfile::Main];
        }
        return Vec::new();
    }
    HEVC_PROFILE_PRIORITY
        .into_iter()
        .filter(|p| found.contains(p))
        .collect()
}

/// Probe locally available hardware and software GStreamer video codecs.
pub fn probe_capabilities() -> anyhow::Result<Capabilities> {
    gst::init()?;

    let mut hw_encoders = Vec::new();
    let mut hw_decoders = Vec::new();
    let mut sw_encoders = Vec::new();
    let mut sw_decoders = Vec::new();
    let mut hevc_enc_profiles = Vec::new();
    let mut hevc_dec_profiles = Vec::new();

    #[cfg(target_os = "linux")]
    {
        for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
            if let Some(enc) = pick_linux_hw_encoder(codec) {
                if codec == Codec::Hevc {
                    let profiles = probe_hevc_profiles(enc, gst::PadDirection::Src);
                    if !profiles.is_empty() {
                        hw_encoders.push(codec);
                        hevc_enc_profiles = profiles;
                    }
                } else {
                    hw_encoders.push(codec);
                }
            }
            if let Some(dec) = pick_linux_hw_decoder(codec) {
                if codec == Codec::Hevc {
                    let profiles = probe_hevc_profiles(dec, gst::PadDirection::Sink);
                    if !profiles.is_empty() {
                        hw_decoders.push(codec);
                        hevc_dec_profiles = profiles;
                    }
                } else {
                    hw_decoders.push(codec);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        // Apple Silicon M1-M4 lack hardware AV1 encoders; advertise HEVC & H.264 only.
        for (factory, codec) in [("vtenc_h265", Codec::Hevc), ("vtenc_h264", Codec::H264)] {
            if has_element(factory) {
                if codec == Codec::Hevc {
                    let profiles = probe_hevc_profiles(factory, gst::PadDirection::Src);
                    if !profiles.is_empty() {
                        hw_encoders.push(codec);
                        hevc_enc_profiles = profiles;
                    }
                } else {
                    hw_encoders.push(codec);
                }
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
                let profiles = probe_hevc_profiles("vtdec_hw", gst::PadDirection::Sink);
                if !profiles.is_empty() {
                    hw_decoders.push(Codec::Hevc);
                    hevc_dec_profiles = profiles;
                }
            }
            if supports_media("video/x-h264") {
                hw_decoders.push(Codec::H264);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
            if let Some(enc) = pick_win_hw_encoder(codec) {
                if codec == Codec::Hevc {
                    let profiles = probe_hevc_profiles(enc, gst::PadDirection::Src);
                    if !profiles.is_empty() {
                        hw_encoders.push(codec);
                        hevc_enc_profiles = profiles;
                    }
                } else {
                    hw_encoders.push(codec);
                }
            }
            if let Some(dec) = pick_win_hw_decoder(codec) {
                if codec == Codec::Hevc {
                    let profiles = probe_hevc_profiles(dec, gst::PadDirection::Sink);
                    if !profiles.is_empty() {
                        hw_decoders.push(codec);
                        hevc_dec_profiles = profiles;
                    }
                } else {
                    hw_decoders.push(codec);
                }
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
        hevc_enc_profiles,
        hevc_dec_profiles,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_encoder_d3d11_zero_copy_matches_expected_families() {
        for enc in [
            "nvd3d11h264enc",
            "nvd3d11h265enc",
            "nvd3d11av1enc",
            "d3d11h264enc",
            "qsvh264enc",
            "qsvh265enc",
            "qsvav1enc",
            "amfh264enc",
            "amfh265enc",
            "amfav1enc",
        ] {
            assert!(win_encoder_uses_d3d11_zero_copy(enc), "{enc} should use D3D11 zero-copy");
        }
        for enc in ["d3d12h264enc", "d3d12av1enc", "mfh265enc", "nvh264enc", "nvav1enc"] {
            assert!(!win_encoder_uses_d3d11_zero_copy(enc), "{enc} should not use D3D11 zero-copy");
        }
    }

    #[test]
    fn probe_hevc_profiles_extracts_exact_tiers_and_wildcard_fallback() {
        gst::init().unwrap();
        let main_only: gst::Caps =
            "video/x-h265, profile=(string){ main, main-intra, main-still-picture }"
                .parse()
                .unwrap();
        assert_eq!(probe_hevc_profiles_from_caps(&main_only), vec![HevcProfile::Main]);

        let with_444: gst::Caps =
            "video/x-h265, profile=(string){ main, main-10, main-444, main-444-10 }"
                .parse()
                .unwrap();
        assert_eq!(
            probe_hevc_profiles_from_caps(&with_444),
            vec![
                HevcProfile::Main444,
                HevcProfile::Main,
                HevcProfile::Main10,
                HevcProfile::Main444_10
            ]
        );

        let wildcard: gst::Caps = "video/x-h265, stream-format=(string)byte-stream"
            .parse()
            .unwrap();
        assert_eq!(probe_hevc_profiles_from_caps(&wildcard), vec![HevcProfile::Main]);

        // Explicit unrecognized profiles must NOT falsely default to `[Main]`.
        let unsupported_only: gst::Caps =
            "video/x-h265, profile=(string){ main-intra, main-12 }"
                .parse()
                .unwrap();
        assert_eq!(probe_hevc_profiles_from_caps(&unsupported_only), Vec::<HevcProfile>::new());
    }

    #[test]
    fn linux_hw_candidates_include_vaapi_and_nvidia() {
        for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
            let encs = linux_hw_encoder_candidates(codec);
            assert!(encs.iter().any(|e| e.starts_with("va")), "missing VA-API encoder for {codec}");
            assert!(encs.iter().any(|e| e.starts_with("nv")), "missing NVIDIA encoder for {codec}");

            let decs = linux_hw_decoder_candidates(codec);
            assert!(decs.iter().any(|d| d.starts_with("va")), "missing VA-API decoder for {codec}");
            assert!(decs.iter().any(|d| d.starts_with("nv")), "missing NVIDIA decoder for {codec}");
        }
    }
}
