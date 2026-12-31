use crate::common::{
    AdaptiveBitrateController, PipelineTelemetry, TX_PRE_ENC_QUEUE, WorkerArgs, WorkerMode,
    attach_appsink_telemetry, attach_rx_probes, attach_tx_probes, configure_hw_rate_control,
    get_appsrc, parser_element, preferred_tx_raw_format, run_ipc_pipeline_loop_with_telemetry,
    set_i32_prop_if_matching, sw_decoder_element, sw_encoder_element, sw_scale_caps,
};
use anyhow::{Result, bail};
use gander_core::bitrate::{BitrateInput, compute_bitrate};
use gander_core::codec::Codec;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video::prelude::*;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEvent, NSResponder,
    NSScreen, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{NSNotification, NSObjectProtocol, NSRect};
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::Arc;
use tokio::sync::mpsc;

pub fn run_macos(args: WorkerArgs) -> Result<()> {
    gst::init()?;
    match args.mode {
        WorkerMode::Tx => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(run_tx(args))
        }
        WorkerMode::Rx => gst::macos_main(move || run_rx_main_thread(args)),
    }
}

fn format_macos_hw_tx_pipeline(
    enc: &str,
    parse: &str,
    fps: u32,
    max_height: u32,
    raw_format: Option<&str>,
) -> String {
    let scale_caps = if max_height > 0 {
        format!("video/x-raw,height=[1,{max_height}],pixel-aspect-ratio=1/1")
    } else {
        "video/x-raw,pixel-aspect-ratio=1/1".to_string()
    };
    let fmt_caps = match raw_format {
        Some(fmt) => format!("video/x-raw,format={fmt} ! "),
        None => String::new(),
    };
    format!(
        "macosscreencapturesrc name=capsrc ! video/x-raw,framerate={fps}/1 ! \
         videoscale ! {scale_caps} ! videoconvert ! {fmt_caps}{TX_PRE_ENC_QUEUE} ! \
         {enc} ! {parse} name=parse ! appsink name=sink sync=false drop=true max-buffers=4"
    )
}

fn format_macos_rx_pipeline(parse: &str, dec: &str) -> String {
    format!(
        "appsrc name=src ! {parse} name=parse ! {dec} name=dec ! videoconvert ! osxvideosink name=vsink sync=false"
    )
}

async fn run_tx(args: WorkerArgs) -> Result<()> {
    let parse = parser_element(args.choice.codec);
    let initial_plan = compute_bitrate(BitrateInput {
        width: 0,
        height: 0,
        fps: args.fps,
        codec: args.choice,
        path: args.transport_path,
        quality: args.quality,
    });
    let pipeline_str = if args.choice.tx_hw {
        let enc = match args.choice.codec {
            Codec::Hevc => "vtenc_h265 name=enc realtime=true allow-frame-reordering=false",
            Codec::H264 => "vtenc_h264 name=enc realtime=true allow-frame-reordering=false",
            Codec::Av1 => bail!("Apple Silicon M1-M4 lack hardware AV1 encoders"),
        };
        let effective_max_height = if !args.choice.rx_hw {
            if args.max_height > 0 {
                args.max_height
            } else {
                1080
            }
        } else {
            args.max_height
        };
        let raw_format = preferred_tx_raw_format(args.choice.codec, args.hevc_profile);
        format_macos_hw_tx_pipeline(enc, parse, args.fps, effective_max_height, raw_format)
    } else {
        let sw_max_height = if args.max_height > 0 {
            args.max_height
        } else {
            1080
        };
        let enc = sw_encoder_element(initial_plan.target_kbps, args.fps, args.threads)?;
        let scale_caps = sw_scale_caps(sw_max_height);
        format!(
            "macosscreencapturesrc name=capsrc ! video/x-raw,framerate={}/1 ! videoscale ! \
             {scale_caps} ! videoconvert ! {TX_PRE_ENC_QUEUE} ! {enc} ! \
             {parse} name=parse ! appsink name=sink sync=false drop=true max-buffers=2",
            args.fps
        )
    };

    tracing::info!("macOS TX pipeline: {pipeline_str}");
    let pipeline = gst::parse::launch(&pipeline_str)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("expected GstPipeline"))?;

    let rate_control = if args.choice.tx_hw {
        pipeline
            .by_name("enc")
            .map(|enc_el| configure_hw_rate_control(&enc_el, args.fps))
            .unwrap_or_else(|| "default".to_string())
    } else {
        "sw".to_string()
    };

    if let Some(parse_el) = pipeline.by_name("parse") {
        set_i32_prop_if_matching(&parse_el, "config-interval", -1);
    }

    let (controller, info_rx) = AdaptiveBitrateController::attach(
        &pipeline,
        args.choice,
        args.fps,
        args.transport_path,
        args.quality,
        rate_control,
    )
    .map(|(c, rx)| (Some(c), Some(rx)))
    .unwrap_or((None, None));

    let telemetry = Arc::new(PipelineTelemetry::new_tx());
    attach_tx_probes(&pipeline, &telemetry);
    let (tx, rx) = mpsc::channel(32);
    let appsink =
        attach_appsink_telemetry(&pipeline, args.choice.codec, tx, Arc::clone(&telemetry))?;
    run_ipc_pipeline_loop_with_telemetry(
        &args.socket,
        pipeline,
        Some(appsink),
        None,
        rx,
        None,
        controller,
        info_rx,
        Some(telemetry),
    )
    .await
}

struct ViewerIvars {
    close_tx: RefCell<Option<mpsc::UnboundedSender<()>>>,
}

define_class!(
    #[unsafe(super(NSView, NSResponder, objc2_foundation::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ViewerIvars]
    struct GanderVideoView;

    unsafe impl NSObjectProtocol for GanderVideoView {}

    unsafe impl NSWindowDelegate for GanderVideoView {
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, sender: &NSWindow) -> bool {
            self.notify_closed();
            // Hide the window but keep the NSView alive until `osxvideosink` finishes
            // `pipeline.set_state(Null)` in the worker thread.
            sender.orderOut(None);
            false
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            self.notify_closed();
        }
    }

    impl GanderVideoView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let key_code = event.keyCode();
            // macOS virtual key codes: 53 = Esc, 3 = F
            if key_code == 53 {
                self.notify_closed();
                if let Some(win) = self.window() {
                    win.orderOut(None);
                }
            } else if key_code == 3 {
                if let Some(win) = self.window() {
                    win.toggleFullScreen(None);
                }
            }
        }
    }
);

impl GanderVideoView {
    fn notify_closed(&self) {
        if let Some(tx) = self.ivars().close_tx.borrow_mut().take() {
            let _ = tx.send(());
        }
    }

    fn new(mtm: MainThreadMarker, frame: NSRect, close_tx: mpsc::UnboundedSender<()>) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(ViewerIvars {
            close_tx: RefCell::new(Some(close_tx)),
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

fn run_rx_main_thread(args: WorkerArgs) -> Result<()> {
    let mtm = MainThreadMarker::new().ok_or_else(|| anyhow::anyhow!("not on macOS main thread"))?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

    let parse = parser_element(args.choice.codec);
    let dec = if args.choice.rx_hw {
        "vtdec_hw".to_string()
    } else {
        if args.choice.codec != Codec::H264 {
            bail!("software RX fallback only supports H.264");
        }
        sw_decoder_element(args.threads)?
    };

    let pipeline_str = format_macos_rx_pipeline(parse, &dec);
    let pipeline = gst::parse::launch(&pipeline_str)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("expected GstPipeline"))?;

    let telemetry = Arc::new(PipelineTelemetry::new_rx());
    attach_rx_probes(&pipeline, &telemetry);
    let appsrc = get_appsrc(&pipeline, args.choice.codec)?;
    let (close_tx, close_rx) = mpsc::unbounded_channel::<()>();

    let frame = NSScreen::mainScreen(mtm)
        .map(|s| s.frame())
        .unwrap_or_else(|| NSRect::new(Default::default(), objc2_foundation::NSSize::new(1280.0, 720.0)));

    let view = GanderVideoView::new(mtm, frame, close_tx);
    let style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Resizable
        | NSWindowStyleMask::Miniaturizable;
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            frame,
            style,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    window.setContentView(Some(&view));
    window.setDelegate(Some(ProtocolObject::from_ref(&*view)));
    let _ = window.makeFirstResponder(Some(&view));
    window.makeKeyAndOrderFront(None);

    // Bind `osxvideosink` to our NSView via GstVideoOverlay.
    if let Some(vsink) = pipeline.by_name("vsink")
        && let Ok(overlay) = vsink.dynamic_cast::<gstreamer_video::VideoOverlay>()
    {
        let view_ptr: *const GanderVideoView = Retained::as_ptr(&view);
        unsafe {
            overlay.set_window_handle(view_ptr as *mut c_void as usize);
        }
    }

    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (_tx, rx) = mpsc::channel(1);
        match rt.block_on(run_ipc_pipeline_loop_with_telemetry(
            &args.socket,
            pipeline,
            None,
            Some(appsrc),
            rx,
            Some(close_rx),
            None,
            None,
            Some(telemetry),
        )) {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                eprintln!("gander-video-worker macOS RX error: {e:#}");
                std::process::exit(1);
            }
        }
    });

    app.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_hw_tx_and_rx_pipelines_include_scaler_and_post_decoder_converter() {
        let tx = format_macos_hw_tx_pipeline(
            "vtenc_h264 name=enc realtime=true allow-frame-reordering=false",
            "h264parse",
            60,
            0,
            Some("NV12"),
        );
        assert!(tx.contains(
            "videoscale ! video/x-raw,pixel-aspect-ratio=1/1 ! videoconvert ! video/x-raw,format=NV12 !"
        ));

        let rx = format_macos_rx_pipeline("h265parse", "vtdec_hw");
        assert_eq!(
            rx,
            "appsrc name=src ! h265parse name=parse ! vtdec_hw name=dec ! videoconvert ! osxvideosink name=vsink sync=false"
        );
    }
}
