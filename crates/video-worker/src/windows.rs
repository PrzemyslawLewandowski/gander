use crate::common::{
    AdaptiveBitrateController, PipelineTelemetry, TX_PRE_ENC_QUEUE, WorkerArgs, WorkerMode,
    attach_appsink_telemetry, attach_rx_probes, attach_tx_probes, configure_hw_rate_control,
    get_appsrc, parser_element, preferred_tx_raw_format, run_ipc_pipeline_loop_with_telemetry,
    set_bool_prop_if_matching, set_i32_prop_if_matching, sw_decoder_element, sw_encoder_element,
    sw_scale_caps,
};
use crate::probe::{
    has_element, pick_win_capture_src_for_encoder, pick_win_hw_decoder, pick_win_hw_encoder,
    pick_win_video_sink, win_encoder_uses_d3d11_zero_copy,
};
use anyhow::{Context, Result, bail};
use gander_core::bitrate::{BitrateInput, compute_bitrate};
use gander_core::codec::Codec;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video::prelude::*;
use std::ffi::c_void;
use std::sync::Arc;
use tokio::sync::mpsc;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BLACK_BRUSH, GetMonitorInfoW, GetStockObject, HBRUSH, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_F};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, GWL_STYLE, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW,
    GetWindowPlacement, HWND_TOP, IDC_ARROW, IsWindow, LoadCursorW, MSG, PostMessageW,
    PostQuitMessage, RegisterClassExW, SW_HIDE, SW_SHOW, SWP_FRAMECHANGED, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SetProcessDPIAware,
    SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, ShowWindow, TranslateMessage,
    WINDOWPLACEMENT, WM_APP, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_NCCREATE, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
};

/// Posted by the RX worker thread after `pipeline.set_state(Null)` completes so `DestroyWindow`
/// runs only after `d3d12videosink` / `d3d11videosink` have released the `HWND`.
const WM_APP_WORKER_DONE: u32 = WM_APP + 1;

pub fn run_windows(args: WorkerArgs) -> Result<()> {
    gst::init()?;
    match args.mode {
        WorkerMode::Tx => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(run_tx(args))
        }
        WorkerMode::Rx => run_rx_main_thread(args),
    }
}

#[allow(clippy::too_many_arguments)]
fn format_win_hw_tx_pipeline(
    cap_src: &str,
    enc: &str,
    parse: &str,
    fps: u32,
    max_height: u32,
    has_d3d12convert: bool,
    has_d3d11convert: bool,
    has_d3d12download: bool,
    has_d3d11download: bool,
    raw_format: Option<&str>,
) -> String {
    if cap_src == "d3d12screencapturesrc" && enc.starts_with("d3d12") && has_d3d12convert {
        let mut fields = Vec::new();
        if let Some(fmt) = raw_format {
            fields.push(format!("format={fmt}"));
        }
        if max_height > 0 {
            fields.push(format!("height=[1,{max_height}]"));
        }
        fields.push("pixel-aspect-ratio=1/1".to_string());
        let scale_caps = format!("video/x-raw(memory:D3D12Memory),{} ! ", fields.join(","));
        format!(
            "{cap_src} name=capsrc ! video/x-raw(memory:D3D12Memory),framerate={fps}/1 ! \
             d3d12convert ! {scale_caps}{TX_PRE_ENC_QUEUE} ! {enc} name=enc ! {parse} name=parse ! \
             appsink name=sink sync=false drop=true max-buffers=4"
        )
    } else if cap_src == "d3d11screencapturesrc"
        && win_encoder_uses_d3d11_zero_copy(enc)
        && has_d3d11convert
    {
        let mut fields = Vec::new();
        if let Some(fmt) = raw_format {
            fields.push(format!("format={fmt}"));
        }
        if max_height > 0 {
            fields.push(format!("height=[1,{max_height}]"));
        }
        fields.push("pixel-aspect-ratio=1/1".to_string());
        let d3d11_caps = format!("video/x-raw(memory:D3D11Memory),{}", fields.join(","));
        format!(
            "{cap_src} name=capsrc ! video/x-raw(memory:D3D11Memory),framerate={fps}/1 ! \
             d3d11convert ! {d3d11_caps} ! \
             {TX_PRE_ENC_QUEUE} ! {enc} name=enc ! {parse} name=parse ! \
             appsink name=sink sync=false drop=true max-buffers=4"
        )
    } else {
        let download = if cap_src == "d3d12screencapturesrc" && has_d3d12download {
            "d3d12download"
        } else if cap_src == "d3d11screencapturesrc" && has_d3d11download {
            "d3d11download"
        } else {
            "videoconvert"
        };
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
            "{cap_src} name=capsrc ! {download} ! video/x-raw,framerate={fps}/1 ! \
             videoscale ! {scale_caps} ! videoconvert ! {fmt_caps}{TX_PRE_ENC_QUEUE} ! {enc} name=enc ! {parse} name=parse ! \
             appsink name=sink sync=false drop=true max-buffers=4"
        )
    }
}

fn build_tx_pipeline_str(args: &WorkerArgs) -> Result<String> {
    let parse = parser_element(args.choice.codec);
    let initial_plan = compute_bitrate(BitrateInput {
        width: 0,
        height: 0,
        fps: args.fps,
        codec: args.choice,
        path: args.transport_path,
        quality: args.quality,
    });

    if std::env::var_os("GANDER_FAKE_VIDEO").is_some() {
        let enc = if args.choice.tx_hw {
            let hw_enc = pick_win_hw_encoder(args.choice.codec)
                .ok_or_else(|| anyhow::anyhow!("no Windows HW encoder for {}", args.choice.codec))?;
            format!("{hw_enc} name=enc")
        } else {
            sw_encoder_element(initial_plan.target_kbps, args.fps, args.threads)?
        };
        return Ok(format!(
            "videotestsrc name=capsrc is-live=true pattern=ball ! video/x-raw,width=1280,height=720,framerate={}/1 ! \
             videoconvert ! {TX_PRE_ENC_QUEUE} ! {enc} ! {parse} name=parse ! \
             appsink name=sink sync=false drop=true max-buffers=4",
            args.fps
        ));
    }

    if args.choice.tx_hw {
        let enc = pick_win_hw_encoder(args.choice.codec).ok_or_else(|| {
            anyhow::anyhow!("no Windows HW encoder found for {}", args.choice.codec)
        })?;
        let cap_src = pick_win_capture_src_for_encoder(Some(enc)).ok_or_else(|| {
            anyhow::anyhow!(
                "no Windows screen capture element found (install GStreamer d3d12 or d3d11 plugins)"
            )
        })?;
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
        Ok(format_win_hw_tx_pipeline(
            cap_src,
            enc,
            parse,
            args.fps,
            effective_max_height,
            has_element("d3d12convert"),
            has_element("d3d11convert"),
            has_element("d3d12download"),
            has_element("d3d11download"),
            raw_format,
        ))
    } else {
        let cap_src = pick_win_capture_src_for_encoder(None).ok_or_else(|| {
            anyhow::anyhow!(
                "no Windows screen capture element found (install GStreamer d3d12 or d3d11 plugins)"
            )
        })?;
        let download = if cap_src == "d3d12screencapturesrc" && has_element("d3d12download") {
            "d3d12download"
        } else if cap_src == "d3d11screencapturesrc" && has_element("d3d11download") {
            "d3d11download"
        } else {
            "videoconvert"
        };
        let sw_max_height = if args.max_height > 0 {
            args.max_height
        } else {
            1080
        };
        let enc = sw_encoder_element(initial_plan.target_kbps, args.fps, args.threads)?;
        let scale_caps = sw_scale_caps(sw_max_height);
        Ok(format!(
            "{cap_src} name=capsrc ! {download} ! video/x-raw,framerate={}/1 ! \
             videoscale ! {scale_caps} ! videoconvert ! {TX_PRE_ENC_QUEUE} ! {enc} ! \
             {parse} name=parse ! appsink name=sink sync=false drop=true max-buffers=2",
            args.fps
        ))
    }
}

async fn run_tx(args: WorkerArgs) -> Result<()> {
    let pipeline_str = build_tx_pipeline_str(&args)?;
    tracing::info!("windows TX pipeline: {pipeline_str}");
    let pipeline = gst::parse::launch(&pipeline_str)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("expected GstPipeline"))?;

    if let Some(cap_el) = pipeline.by_name("capsrc") {
        set_bool_prop_if_matching(&cap_el, "show-cursor", true);
    }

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

struct SendHwnd(isize);

impl SendHwnd {
    fn from_hwnd(hwnd: HWND) -> Self {
        Self(hwnd as isize)
    }

    fn as_hwnd(&self) -> HWND {
        self.0 as HWND
    }
}

struct ViewerState {
    close_tx: Option<mpsc::UnboundedSender<()>>,
    is_fullscreen: bool,
    saved_placement: WINDOWPLACEMENT,
}

impl ViewerState {
    fn notify_closed(&mut self) {
        if let Some(tx) = self.close_tx.take() {
            let _ = tx.send(());
        }
    }
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Toggle borderless fullscreen on the monitor containing `hwnd` (matching macOS `F` behavior).
///
/// Uses raw pointer field accesses scoped strictly outside Win32 calls (`SetWindowLongPtrW`,
/// `SetWindowPos`, `SetWindowPlacement`) so no `&mut ViewerState` reference is ever live across
/// synchronous re-entrant `viewer_wnd_proc` invocations.
unsafe fn toggle_fullscreen(hwnd: HWND, state_ptr: *mut ViewerState) {
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let is_fullscreen = (*state_ptr).is_fullscreen;
        if !is_fullscreen {
            let mut placement: WINDOWPLACEMENT = std::mem::zeroed();
            placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            let _ = GetWindowPlacement(hwnd, &mut placement);
            (*state_ptr).saved_placement = placement;

            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if GetMonitorInfoW(monitor, &mut mi) != 0 {
                let r = mi.rcMonitor;
                let new_style = (style & !WS_OVERLAPPEDWINDOW) | WS_POPUP | WS_VISIBLE;
                (*state_ptr).is_fullscreen = true;
                SetWindowLongPtrW(hwnd, GWL_STYLE, new_style as isize);
                SetWindowPos(
                    hwnd,
                    HWND_TOP,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                );
            }
        } else {
            let saved = (*state_ptr).saved_placement;
            let new_style = (style & !WS_POPUP) | WS_OVERLAPPEDWINDOW | WS_VISIBLE;
            (*state_ptr).is_fullscreen = false;
            SetWindowLongPtrW(hwnd, GWL_STYLE, new_style as isize);
            let _ = SetWindowPlacement(hwnd, &saved);
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
        }
    }
}

unsafe extern "system" fn viewer_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_NCCREATE => {
                let cs = lparam as *const CREATESTRUCTW;
                if !cs.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_KEYDOWN => {
                let vk = wparam as u16;
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ViewerState;
                if !ptr.is_null() {
                    if vk == VK_ESCAPE {
                        (*ptr).notify_closed();
                        // Hide immediately but defer `DestroyWindow` until `WM_APP_WORKER_DONE`
                        // so `d3d12videosink`/`d3d11videosink` finish `State::Null` with a live
                        // message pump and valid HWND.
                        ShowWindow(hwnd, SW_HIDE);
                        return 0;
                    } else if vk == VK_F {
                        toggle_fullscreen(hwnd, ptr);
                        return 0;
                    }
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_CLOSE => {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ViewerState;
                if !ptr.is_null() {
                    (*ptr).notify_closed();
                }
                ShowWindow(hwnd, SW_HIDE);
                0
            }
            WM_APP_WORKER_DONE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn format_win_rx_pipeline(
    parse: &str,
    dec: &str,
    vsink_name: &str,
    has_d3d12convert: bool,
    has_d3d11convert: bool,
) -> String {
    let post_dec = if dec.starts_with("d3d12") && vsink_name == "d3d12videosink" {
        if has_d3d12convert {
            "d3d12convert ! "
        } else {
            ""
        }
    } else if dec.starts_with("d3d11") && vsink_name == "d3d11videosink" {
        if has_d3d11convert {
            "d3d11convert ! "
        } else {
            ""
        }
    } else {
        "videoconvert ! "
    };
    format!(
        "appsrc name=src ! {parse} name=parse ! {dec} name=dec ! {post_dec}{vsink_name} name=vsink sync=false"
    )
}

fn run_rx_main_thread(args: WorkerArgs) -> Result<()> {
    let parse = parser_element(args.choice.codec);
    let dec = if args.choice.rx_hw {
        pick_win_hw_decoder(args.choice.codec)
            .ok_or_else(|| {
                anyhow::anyhow!("no Windows HW decoder found for {}", args.choice.codec)
            })?
            .to_string()
    } else {
        if args.choice.codec != Codec::H264 {
            bail!("software RX fallback only supports H.264");
        }
        sw_decoder_element(args.threads)?
    };
    let vsink_name = pick_win_video_sink();
    let pipeline_str = format_win_rx_pipeline(
        parse,
        &dec,
        vsink_name,
        has_element("d3d12convert"),
        has_element("d3d11convert"),
    );
    tracing::info!("windows RX pipeline: {pipeline_str}");
    let pipeline = gst::parse::launch(&pipeline_str)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("expected GstPipeline"))?;

    let telemetry = Arc::new(PipelineTelemetry::new_rx());
    attach_rx_probes(&pipeline, &telemetry);
    let appsrc = get_appsrc(&pipeline, args.choice.codec)?;
    let (close_tx, close_rx) = mpsc::unbounded_channel::<()>();

    // Keep `state` owned on the main thread for the entire lifetime of the Win32 message loop.
    let mut state = Box::new(ViewerState {
        close_tx: Some(close_tx),
        is_fullscreen: false,
        saved_placement: unsafe { std::mem::zeroed() },
    });

    let hwnd = unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
            let _ = SetProcessDPIAware();
        }

        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = wide_null("GanderVideoViewerWindow");
        let title = wide_null("gander");

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(viewer_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: GetStockObject(BLACK_BRUSH) as HBRUSH,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        if RegisterClassExW(&wc) == 0 {
            bail!("Win32 RegisterClassExW failed");
        }

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1280,
            720,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            (&mut *state as *mut ViewerState).cast::<c_void>(),
        );
        if hwnd.is_null() {
            bail!("Win32 CreateWindowExW failed");
        }

        ShowWindow(hwnd, SW_SHOW);
        toggle_fullscreen(hwnd, &mut *state as *mut ViewerState);
        let _ = SetForegroundWindow(hwnd);
        hwnd
    };

    // Bind `d3d12videosink` / `d3d11videosink` to our Win32 HWND via GstVideoOverlay.
    if let Some(vsink) = pipeline.by_name("vsink")
        && let Ok(overlay) = vsink.dynamic_cast::<gstreamer_video::VideoOverlay>()
    {
        unsafe {
            overlay.set_window_handle(hwnd as usize);
        }
    }

    struct PostWorkerDone(SendHwnd);
    impl Drop for PostWorkerDone {
        fn drop(&mut self) {
            unsafe {
                let h = self.0.as_hwnd();
                if IsWindow(h) != 0 {
                    let _ = PostMessageW(h, WM_APP_WORKER_DONE, 0, 0);
                }
            }
        }
    }

    let send_hwnd = SendHwnd::from_hwnd(hwnd);
    let worker_thread = std::thread::spawn(move || {
        let _notify_done = PostWorkerDone(send_hwnd);
        let rt = tokio::runtime::Runtime::new().context("tokio runtime")?;
        let (_tx, rx) = mpsc::channel(1);
        rt.block_on(run_ipc_pipeline_loop_with_telemetry(
            &args.socket,
            pipeline,
            None,
            Some(appsrc),
            rx,
            Some(close_rx),
            None,
            None,
            Some(telemetry),
        ))
    });

    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    drop(state);
    match worker_thread.join() {
        Ok(res) => res,
        Err(_) => bail!("windows RX worker thread panicked"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hw_tx_pipeline_uses_zero_copy_d3d11_and_respects_raw_format() {
        for (enc, parse) in [
            ("nvd3d11h265enc", "h265parse"),
            ("qsvh264enc", "h264parse"),
            ("amfh264enc", "h264parse"),
        ] {
            let native = format_win_hw_tx_pipeline(
                "d3d11screencapturesrc",
                enc,
                parse,
                60,
                0,
                true,
                true,
                true,
                true,
                Some("NV12"),
            );
            assert!(native.contains("d3d11screencapturesrc name=capsrc"));
            assert!(native.contains("video/x-raw(memory:D3D11Memory),framerate=60/1"));
            assert!(native.contains(
                "d3d11convert ! video/x-raw(memory:D3D11Memory),format=NV12,pixel-aspect-ratio=1/1 !"
            ));
            assert!(native.contains(TX_PRE_ENC_QUEUE));
            assert!(native.contains(&format!("{enc} name=enc")));
            assert!(!native.contains("height=[1,"));
            assert!(!native.contains("d3d12download"));
            assert!(!native.contains("videoconvert"));

            let unconstrained_444 = format_win_hw_tx_pipeline(
                "d3d11screencapturesrc",
                enc,
                parse,
                60,
                0,
                true,
                true,
                true,
                true,
                None,
            );
            assert!(unconstrained_444.contains(
                "d3d11convert ! video/x-raw(memory:D3D11Memory),pixel-aspect-ratio=1/1 !"
            ));
            assert!(!unconstrained_444.contains("format=NV12"));

            let downscale = format_win_hw_tx_pipeline(
                "d3d11screencapturesrc",
                enc,
                parse,
                60,
                1080,
                true,
                true,
                true,
                true,
                Some("NV12"),
            );
            assert!(downscale.contains(
                "d3d11convert ! video/x-raw(memory:D3D11Memory),format=NV12,height=[1,1080],pixel-aspect-ratio=1/1 !"
            ));
            assert!(downscale.contains(TX_PRE_ENC_QUEUE));
            assert!(!downscale.contains("videoscale"));
        }
    }

    #[test]
    fn hw_tx_pipeline_uses_zero_copy_d3d12_and_queue_for_d3d12enc() {
        let native = format_win_hw_tx_pipeline(
            "d3d12screencapturesrc",
            "d3d12h264enc",
            "h264parse",
            60,
            0,
            true,
            true,
            true,
            true,
            Some("NV12"),
        );
        assert!(native.contains("d3d12screencapturesrc name=capsrc"));
        assert!(native.contains("video/x-raw(memory:D3D12Memory),framerate=60/1"));
        assert!(native.contains(
            "d3d12convert ! video/x-raw(memory:D3D12Memory),format=NV12,pixel-aspect-ratio=1/1 !"
        ));
        assert!(!native.contains("height=[1,"));
        assert!(!native.contains("d3d12download"));

        let downscale = format_win_hw_tx_pipeline(
            "d3d12screencapturesrc",
            "d3d12h264enc",
            "h264parse",
            60,
            1080,
            true,
            true,
            true,
            true,
            Some("NV12"),
        );
        assert!(downscale.contains(
            "d3d12convert ! video/x-raw(memory:D3D12Memory),format=NV12,height=[1,1080],pixel-aspect-ratio=1/1 !"
        ));
        assert!(downscale.contains(TX_PRE_ENC_QUEUE));
        assert!(!downscale.contains("videoscale"));
    }

    #[test]
    fn hw_tx_pipeline_falls_back_cleanly_for_non_d3d_encoders() {
        let native = format_win_hw_tx_pipeline(
            "d3d12screencapturesrc",
            "mfh265enc",
            "h265parse",
            30,
            0,
            true,
            true,
            true,
            true,
            Some("NV12"),
        );
        assert!(native.contains("d3d12download"));
        assert!(native.contains(
            "videoscale ! video/x-raw,pixel-aspect-ratio=1/1 ! videoconvert ! video/x-raw,format=NV12 !"
        ));
        assert!(native.contains(TX_PRE_ENC_QUEUE));
        assert!(native.contains("mfh265enc name=enc"));
        assert!(!native.contains("height=[1,"));

        let downscale = format_win_hw_tx_pipeline(
            "d3d12screencapturesrc",
            "mfh265enc",
            "h265parse",
            30,
            1080,
            true,
            true,
            true,
            true,
            Some("NV12"),
        );
        assert!(downscale.contains("d3d12download"));
        assert!(downscale.contains(
            "videoscale ! video/x-raw,height=[1,1080],pixel-aspect-ratio=1/1 ! videoconvert ! video/x-raw,format=NV12 !"
        ));
        assert!(downscale.contains("mfh265enc name=enc"));
    }

    #[test]
    fn rx_pipeline_selects_matching_converter_for_d3d_and_sw_decoders() {
        assert_eq!(
            format_win_rx_pipeline("h265parse", "d3d12h265dec", "d3d12videosink", true, true),
            "appsrc name=src ! h265parse name=parse ! d3d12h265dec name=dec ! d3d12convert ! d3d12videosink name=vsink sync=false"
        );
        assert_eq!(
            format_win_rx_pipeline("h265parse", "d3d11h265dec", "d3d11videosink", true, true),
            "appsrc name=src ! h265parse name=parse ! d3d11h265dec name=dec ! d3d11convert ! d3d11videosink name=vsink sync=false"
        );
        assert_eq!(
            format_win_rx_pipeline("h264parse", "avdec_h264 max-threads=4", "d3d12videosink", true, true),
            "appsrc name=src ! h264parse name=parse ! avdec_h264 max-threads=4 name=dec ! videoconvert ! d3d12videosink name=vsink sync=false"
        );
    }
}
