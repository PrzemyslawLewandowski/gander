use crate::common::{apply_encoder_bitrate, configure_hw_rate_control, parser_element, sw_encoder_element};
#[cfg(target_os = "linux")]
use crate::probe::{has_element, pick_linux_hw_decoder, pick_linux_hw_encoder};
#[cfg(target_os = "windows")]
use crate::probe::{pick_win_hw_decoder, pick_win_hw_encoder};
use crate::probe::{pick_sw_h264_decoder, probe_capabilities};
use anyhow::{Result, bail};
use gander_core::bitrate::{BitrateInput, QualityPreset, TransportPath, compute_bitrate};
use gander_core::codec::{Codec, CodecChoice};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

struct BenchResult {
    label: String,
    fps: f64,
    kbps: f64,
    cpu_pct: f64,
    wall_secs: f64,
    frames: u64,
}

/// Run synthetic 1080p encode -> parse -> decode benchmarks across all available HW & SW codecs.
pub fn run_bench(duration_secs: u64) -> Result<()> {
    let caps = probe_capabilities()?;
    let duration_secs = duration_secs.max(1);

    let mut targets: Vec<CodecChoice> = Vec::new();
    for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
        if caps.hw_encoders.contains(&codec) && caps.hw_decoders.contains(&codec) {
            targets.push(CodecChoice::hw(codec));
        }
    }
    if caps.sw_encoders.contains(&Codec::H264) && caps.sw_decoders.contains(&Codec::H264) {
        targets.push(CodecChoice::sw(Codec::H264));
    }

    if targets.is_empty() {
        println!("No complete encoder+decoder codec pairs installed to benchmark.");
        println!("Detected capabilities: {}", serde_json::to_string(&caps)?);
        return Ok(());
    }

    println!("Benchmarking 1920x1080 synthetic loop ({duration_secs}s per codec)...");
    println!(
        "{:<10} {:>8} {:>10} {:>10} {:>9}",
        "CODEC", "FRAMES", "FPS", "BITRATE", "CPU%"
    );
    println!("{}", "-".repeat(52));

    for choice in targets {
        match bench_one(choice, duration_secs) {
            Ok(r) => {
                println!(
                    "{:<10} {:>8} {:>10.1} {:>7.0} kbps {:>7.1}%",
                    r.label, r.frames, r.fps, r.kbps, r.cpu_pct
                );
                let _ = r.wall_secs;
            }
            Err(e) => {
                println!("{:<10} FAILED: {e:#}", choice.to_string());
            }
        }
    }

    Ok(())
}

fn bench_one(choice: CodecChoice, duration_secs: u64) -> Result<BenchResult> {
    let fps = if choice.tx_hw { 30u64 } else { 24u64 };
    let num_buffers = fps * duration_secs;
    let plan = compute_bitrate(BitrateInput {
        width: 1920,
        height: 1080,
        fps: fps as u32,
        codec: choice,
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Auto,
    });

    let (enc, parse, dec) = build_elements_desc(choice, plan.target_kbps, fps as u32)?;
    let pre = bench_pre_encoder_stage(&enc, choice.tx_hw);

    let pipeline_str = format!(
        "videotestsrc is-live=false num-buffers={num_buffers} pattern=smpte ! \
         video/x-raw,width=1920,height=1080,framerate={fps}/1 ! \
         {pre} ! {enc} ! {parse} name=wire_parse ! {dec} ! fakesink sync=false"
    );

    let pipeline = gst::parse::launch(&pipeline_str)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("expected GstPipeline"))?;

    if let Some(enc_el) = pipeline.by_name("enc") {
        if choice.tx_hw {
            let _ = configure_hw_rate_control(&enc_el, fps as u32);
        }
        let _ = apply_encoder_bitrate(&enc_el, plan, false);
    }

    let frames = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));

    if let Some(parse_el) = pipeline.by_name("wire_parse")
        && let Some(src_pad) = parse_el.static_pad("src")
    {
        let f_ref = Arc::clone(&frames);
        let b_ref = Arc::clone(&bytes);
        src_pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(gst::PadProbeData::Buffer(ref buf)) = info.data {
                f_ref.fetch_add(1, Ordering::Relaxed);
                b_ref.fetch_add(buf.size() as u64, Ordering::Relaxed);
            }
            gst::PadProbeReturn::Ok
        });
    }

    let cpu_before = process_cpu_secs();
    let wall_start = Instant::now();

    pipeline.set_state(gst::State::Playing)?;
    let bus = pipeline
        .bus()
        .ok_or_else(|| anyhow::anyhow!("missing GStreamer bus"))?;

    while let Some(msg) = bus.timed_pop(gst::ClockTime::NONE) {
        use gst::MessageView;
        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                let _ = pipeline.set_state(gst::State::Null);
                bail!(
                    "{} ({:?})",
                    err.error(),
                    err.debug().as_deref().unwrap_or("")
                );
            }
            _ => {}
        }
    }

    let wall_secs = wall_start.elapsed().as_secs_f64().max(0.001);
    let cpu_secs = (process_cpu_secs() - cpu_before).max(0.0);
    let _ = pipeline.set_state(gst::State::Null);

    let total_frames = frames.load(Ordering::Relaxed);
    let total_bytes = bytes.load(Ordering::Relaxed);

    Ok(BenchResult {
        label: choice.to_string(),
        fps: total_frames as f64 / wall_secs,
        kbps: (total_bytes as f64 * 8.0 / 1000.0) / wall_secs,
        cpu_pct: (cpu_secs / wall_secs) * 100.0,
        wall_secs,
        frames: total_frames,
    })
}

fn bench_pre_encoder_stage(enc: &str, tx_hw: bool) -> &'static str {
    #[cfg(target_os = "linux")]
    if tx_hw {
        if enc.starts_with("va") {
            return "vapostproc";
        }
        if enc.starts_with("nv") && has_element("cudaupload") && has_element("cudaconvertscale") {
            return "cudaupload ! cudaconvertscale";
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (enc, tx_hw);
    "videoconvert"
}

fn build_elements_desc(
    choice: CodecChoice,
    target_kbps: u32,
    fps: u32,
) -> Result<(String, &'static str, String)> {
    match (choice.codec, choice.tx_hw) {
        #[cfg(target_os = "linux")]
        (codec, true) => {
            let enc = pick_linux_hw_encoder(codec)
                .ok_or_else(|| anyhow::anyhow!("no Linux HW encoder found for {codec}"))?;
            let dec = pick_linux_hw_decoder(codec)
                .ok_or_else(|| anyhow::anyhow!("no Linux HW decoder found for {codec}"))?;
            Ok((format!("{enc} name=enc"), parser_element(codec), dec.into()))
        }
        #[cfg(target_os = "macos")]
        (Codec::Hevc, true) => Ok((
            "vtenc_h265 name=enc realtime=true allow-frame-reordering=false".into(),
            "h265parse",
            "vtdec_hw".into(),
        )),
        #[cfg(target_os = "macos")]
        (Codec::H264, true) => Ok((
            "vtenc_h264 name=enc realtime=true allow-frame-reordering=false".into(),
            "h264parse",
            "vtdec_hw".into(),
        )),
        #[cfg(target_os = "windows")]
        (codec, true) => {
            let enc = pick_win_hw_encoder(codec)
                .ok_or_else(|| anyhow::anyhow!("no Windows HW encoder found for {codec}"))?;
            let dec = pick_win_hw_decoder(codec)
                .ok_or_else(|| anyhow::anyhow!("no Windows HW decoder found for {codec}"))?;
            Ok((format!("{enc} name=enc"), parser_element(codec), dec.into()))
        }
        (Codec::H264, false) => {
            let enc = sw_encoder_element(target_kbps, fps, 2)?;
            let dec = match pick_sw_h264_decoder() {
                Some("avdec_h264") => "avdec_h264 max-threads=2",
                Some("openh264dec") => "openh264dec",
                _ => bail!("no SW H.264 decoder found"),
            };
            Ok((enc, "h264parse", dec.into()))
        }
        _ => bail!("unsupported benchmark target {choice}"),
    }
}

fn process_cpu_secs() -> f64 {
    #[cfg(unix)]
    {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: `getrusage(RUSAGE_SELF, ...)` writes into our stack-allocated `rusage`.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } == 0 {
            // SAFETY: initialized by `getrusage` returning 0.
            let u = unsafe { usage.assume_init() };
            let user = u.ru_utime.tv_sec as f64 + (u.ru_utime.tv_usec as f64 / 1_000_000.0);
            let sys = u.ru_stime.tv_sec as f64 + (u.ru_stime.tv_usec as f64 / 1_000_000.0);
            return user + sys;
        }
    }

    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

        let mut creation = std::mem::MaybeUninit::<FILETIME>::zeroed();
        let mut exit = std::mem::MaybeUninit::<FILETIME>::zeroed();
        let mut kernel = std::mem::MaybeUninit::<FILETIME>::zeroed();
        let mut user = std::mem::MaybeUninit::<FILETIME>::zeroed();
        // SAFETY: All four `FILETIME` structs are stack-allocated and written by `GetProcessTimes`.
        if unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                creation.as_mut_ptr(),
                exit.as_mut_ptr(),
                kernel.as_mut_ptr(),
                user.as_mut_ptr(),
            )
        } != 0
        {
            let to_secs = |ft: FILETIME| {
                let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
                ticks as f64 / 10_000_000.0
            };
            // SAFETY: initialized by `GetProcessTimes` returning non-zero.
            let k = unsafe { kernel.assume_init() };
            let u = unsafe { user.assume_init() };
            return to_secs(k) + to_secs(u);
        }
    }

    0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_pre_encoder_stage_matches_encoder_family() {
        gst::init().unwrap();
        assert_eq!(bench_pre_encoder_stage("x264enc name=enc", false), "videoconvert");
        #[cfg(target_os = "linux")]
        {
            assert_eq!(bench_pre_encoder_stage("vah264enc name=enc", true), "vapostproc");
            assert_ne!(bench_pre_encoder_stage("nvh264enc name=enc", true), "vapostproc");
        }
    }
}
