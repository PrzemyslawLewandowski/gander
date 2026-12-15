use crate::common::{
    WorkerArgs, WorkerMode, attach_appsink, get_appsrc, parser_element, run_ipc_pipeline_loop,
    sw_decoder_element, sw_encoder_element,
};
use crate::probe::{
    has_element, pick_win_capture_src, pick_win_hw_decoder, pick_win_hw_encoder,
    pick_win_video_sink,
};
use anyhow::{Context, Result, bail};
use gander_core::codec::Codec;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video::prelude::*;
use std::ffi::c_void;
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
    PostQuitMessage, RegisterClassExW, SW_SHOW, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOOWNERZORDER,
    SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SetProcessDPIAware, SetWindowLongPtrW,
    SetWindowPlacement, SetWindowPos, ShowWindow, TranslateMessage, WINDOWPLACEMENT, WM_CLOSE,
    WM_DESTROY, WM_KEYDOWN, WM_NCCREATE, WNDCLASSEXW, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
};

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

fn build_tx_pipeline_str(args: &WorkerArgs) -> Result<String> {
    let parse = parser_element(args.choice.codec);

    if std::env::var_os("GANDER_FAKE_VIDEO").is_some() {
        let enc = if args.choice.hw {
            let hw_enc = pick_win_hw_encoder(args.choice.codec)
                .ok_or_else(|| anyhow::anyhow!("no Windows HW encoder for {}", args.choice.codec))?;
            format!("{hw_enc} name=enc")
        } else {
            sw_encoder_element(args.bitrate_kbps, args.threads)?
        };
        return Ok(format!(
            "videotestsrc is-live=true pattern=ball ! video/x-raw,width=1280,height=720,framerate={}/1 ! \
             videoconvert ! {enc} ! {parse} name=parse ! \
             appsink name=sink sync=false drop=true max-buffers=4",
            args.fps
        ));
    }

    let cap_src = pick_win_capture_src().ok_or_else(|| {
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

    if args.choice.hw {
        let enc = pick_win_hw_encoder(args.choice.codec).ok_or_else(|| {
            anyhow::anyhow!("no Windows HW encoder found for {}", args.choice.codec)
        })?;

        if cap_src == "d3d12screencapturesrc"
            && enc.starts_with("d3d12")
            && has_element("d3d12convert")
        {
            Ok(format!(
                "{cap_src} name=capsrc ! video/x-raw(memory:D3D12Memory),framerate={}/1 ! \
                 d3d12convert ! {enc} name=enc ! {parse} name=parse ! \
                 appsink name=sink sync=false drop=true max-buffers=4",
                args.fps
            ))
        } else if cap_src == "d3d11screencapturesrc"
            && enc.starts_with("nvd3d11")
            && has_element("d3d11convert")
        {
            Ok(format!(
                "{cap_src} name=capsrc ! video/x-raw(memory:D3D11Memory),framerate={}/1 ! \
                 d3d11convert ! {enc} name=enc ! {parse} name=parse ! \
                 appsink name=sink sync=false drop=true max-buffers=4",
                args.fps
            ))
        } else {
            Ok(format!(
                "{cap_src} name=capsrc ! {download} ! video/x-raw,framerate={}/1 ! \
                 videoconvert ! {enc} name=enc ! {parse} name=parse ! \
                 appsink name=sink sync=false drop=true max-buffers=4",
                args.fps
            ))
        }
    } else {
        let enc = sw_encoder_element(args.bitrate_kbps, args.threads)?;
        Ok(format!(
            "{cap_src} name=capsrc ! {download} ! video/x-raw,framerate={}/1 ! \
             videoscale ! video/x-raw,height=[1,{}] ! videoconvert ! {enc} ! \
             {parse} name=parse ! appsink name=sink sync=false drop=true max-buffers=2",
            args.fps, args.max_height
        ))
    }
}

fn set_u32_prop_if_matching(el: &gst::Element, name: &str, value: u32) {
    if let Some(pspec) = el.find_property(name)
        && pspec.value_type() == u32::static_type()
    {
        el.set_property(name, value);
    }
}

fn set_i32_prop_if_matching(el: &gst::Element, name: &str, value: i32) {
    if let Some(pspec) = el.find_property(name)
        && pspec.value_type() == i32::static_type()
    {
        el.set_property(name, value);
    }
}

fn set_bool_prop_if_matching(el: &gst::Element, name: &str, value: bool) {
    if let Some(pspec) = el.find_property(name)
        && pspec.value_type() == bool::static_type()
    {
        el.set_property(name, value);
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

    if let Some(enc_el) = pipeline.by_name("enc") {
        set_u32_prop_if_matching(&enc_el, "bitrate", args.bitrate_kbps);
        set_u32_prop_if_matching(&enc_el, "b-frames", 0);
        set_u32_prop_if_matching(&enc_el, "bframes", 0);
        set_u32_prop_if_matching(&enc_el, "gop-size", 120);
        set_i32_prop_if_matching(&enc_el, "gop-size", 120);
        set_u32_prop_if_matching(&enc_el, "key-int-max", 120);
        set_bool_prop_if_matching(&enc_el, "low-latency", true);
        set_bool_prop_if_matching(&enc_el, "zerolatency", true);
    }

    if let Some(parse_el) = pipeline.by_name("parse") {
        set_i32_prop_if_matching(&parse_el, "config-interval", -1);
    }

    let (tx, rx) = mpsc::channel(32);
    let appsink = attach_appsink(&pipeline, tx)?;
    run_ipc_pipeline_loop(&args.socket, pipeline, Some(appsink), None, rx, None).await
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
unsafe fn toggle_fullscreen(hwnd: HWND, state: &mut ViewerState) {
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if !state.is_fullscreen {
            state.saved_placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            let _ = GetWindowPlacement(hwnd, &mut state.saved_placement);

            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if GetMonitorInfoW(monitor, &mut mi) != 0 {
                let r = mi.rcMonitor;
                let new_style = (style & !WS_OVERLAPPEDWINDOW) | WS_POPUP | WS_VISIBLE;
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
                state.is_fullscreen = true;
            }
        } else {
            let new_style = (style & !WS_POPUP) | WS_OVERLAPPEDWINDOW | WS_VISIBLE;
            SetWindowLongPtrW(hwnd, GWL_STYLE, new_style as isize);
            let _ = SetWindowPlacement(hwnd, &state.saved_placement);
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
            state.is_fullscreen = false;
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
                    let state = &mut *ptr;
                    if vk == VK_ESCAPE {
                        state.notify_closed();
                        DestroyWindow(hwnd);
                        return 0;
                    } else if vk == VK_F {
                        toggle_fullscreen(hwnd, state);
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

fn run_rx_main_thread(args: WorkerArgs) -> Result<()> {
    let parse = parser_element(args.choice.codec);
    let dec = if args.choice.hw {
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
    let pipeline_str = format!(
        "appsrc name=src ! {parse} ! {dec} ! {vsink_name} name=vsink sync=false"
    );
    tracing::info!("windows RX pipeline: {pipeline_str}");
    let pipeline = gst::parse::launch(&pipeline_str)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("expected GstPipeline"))?;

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
        toggle_fullscreen(hwnd, &mut state);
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

    let send_hwnd = SendHwnd::from_hwnd(hwnd);
    let worker_thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().context("tokio runtime")?;
        let (_tx, rx) = mpsc::channel(1);
        let res = rt.block_on(run_ipc_pipeline_loop(
            &args.socket,
            pipeline,
            None,
            Some(appsrc),
            rx,
            Some(close_rx),
        ));
        unsafe {
            let h = send_hwnd.as_hwnd();
            if IsWindow(h) != 0 {
                let _ = PostMessageW(h, WM_CLOSE, 0, 0);
            }
        }
        res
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
