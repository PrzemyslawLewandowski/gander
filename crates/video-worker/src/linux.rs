use crate::common::{
    WorkerArgs, WorkerMode, attach_appsink, get_appsrc, parser_element, run_ipc_pipeline_loop,
    sw_decoder_element, sw_encoder_element,
};
use anyhow::{Context, Result, bail};
use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use gander_core::codec::Codec;
use gander_core::paths::{AppPaths, write_private_file};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::os::fd::AsRawFd;
use tokio::sync::mpsc;

pub async fn run_linux(args: WorkerArgs) -> Result<()> {
    gst::init()?;
    match args.mode {
        WorkerMode::Tx => run_tx(args).await,
        WorkerMode::Rx => run_rx(args).await,
    }
}

async fn run_tx(args: WorkerArgs) -> Result<()> {
    if std::env::var_os("GANDER_FAKE_VIDEO").is_some() {
        let parse = parser_element(args.choice.codec);
        let enc = match args.choice.codec {
            Codec::Av1 => "vaav1enc",
            Codec::Hevc => "vah265enc",
            Codec::H264 => "vah264enc",
        };
        let pipeline_str = format!(
            "videotestsrc is-live=true pattern=ball ! video/x-raw,width=1280,height=720,framerate={}/1 ! \
             vapostproc ! {enc} name=enc ! {parse} name=parse ! \
             appsink name=sink sync=false drop=true max-buffers=8",
            args.fps
        );
        return launch_tx_pipeline(&args, &pipeline_str).await;
    }

    let paths = AppPaths::resolve()?;
    let token_path = paths.wayland_token_path();
    let saved_token = std::fs::read_to_string(&token_path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let proxy = Screencast::new()
        .await
        .context("failed to connect to xdg-desktop-portal Screencast")?;
    let session = proxy
        .create_session()
        .await
        .context("failed to create Wayland screencast session")?;

    proxy
        .select_sources(
            &session,
            CursorMode::Embedded,
            SourceType::Monitor | SourceType::Window,
            false,
            saved_token.as_deref(),
            PersistMode::ExplicitlyRevoked,
        )
        .await
        .context("Wayland portal select_sources failed")?;

    let response = proxy
        .start(&session, None)
        .await
        .context("Wayland portal start failed")?
        .response()
        .context("Wayland portal screencast cancelled or denied")?;

    if let Some(new_token) = response.restore_token() {
        let _ = write_private_file(&token_path, format!("{new_token}\n").as_bytes());
    }

    let stream = response
        .streams()
        .first()
        .context("Wayland portal returned no video streams")?;
    let node_id = stream.pipe_wire_node_id();
    let pw_fd = proxy
        .open_pipe_wire_remote(&session)
        .await
        .context("failed to open PipeWire remote fd")?;

    let parse = parser_element(args.choice.codec);
    let pipeline_str = if args.choice.hw {
        let enc = match args.choice.codec {
            Codec::Av1 => "vaav1enc",
            Codec::Hevc => "vah265enc",
            Codec::H264 => "vah264enc",
        };
        format!(
            "pipewiresrc fd={} path={node_id} do-timestamp=true keepalive-time=1000 ! \
             video/x-raw,max-framerate={}/1 ! vapostproc ! {enc} name=enc ! \
             {parse} name=parse ! appsink name=sink sync=false drop=true max-buffers=8",
            pw_fd.as_raw_fd(),
            args.fps
        )
    } else {
        let enc = sw_encoder_element(args.bitrate_kbps, args.threads)?;
        format!(
            "pipewiresrc fd={} path={node_id} do-timestamp=true keepalive-time=1000 ! \
             video/x-raw,max-framerate={}/1 ! videoscale ! \
             video/x-raw,height=[1,{}] ! videoconvert ! {enc} ! \
             {parse} name=parse ! appsink name=sink sync=false drop=true max-buffers=2",
            pw_fd.as_raw_fd(),
            args.fps,
            args.max_height
        )
    };

    let res = launch_tx_pipeline(&args, &pipeline_str).await;
    drop(pw_fd);
    let _ = session.close().await;
    res
}

async fn launch_tx_pipeline(args: &WorkerArgs, pipeline_str: &str) -> Result<()> {
    tracing::info!("linux TX pipeline: {pipeline_str}");
    let pipeline = gst::parse::launch(pipeline_str)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("expected GstPipeline"))?;

    // Apply low-latency properties safely where supported by the element.
    if let Some(enc_el) = pipeline.by_name("enc") {
        if enc_el.has_property("bitrate") {
            enc_el.set_property("bitrate", args.bitrate_kbps);
        }
        if enc_el.has_property("b-frames") {
            enc_el.set_property("b-frames", 0u32);
        }
        if enc_el.has_property("key-int-max") {
            enc_el.set_property("key-int-max", 120u32);
        }
    }
    if let Some(parse_el) = pipeline.by_name("parse")
        && parse_el.has_property("config-interval")
    {
        parse_el.set_property("config-interval", -1i32);
    }

    let (tx, rx) = mpsc::channel(32);
    let appsink = attach_appsink(&pipeline, tx)?;
    run_ipc_pipeline_loop(&args.socket, pipeline, Some(appsink), None, rx, None).await
}

async fn run_rx(args: WorkerArgs) -> Result<()> {
    let parse = parser_element(args.choice.codec);
    let dec = if args.choice.hw {
        match args.choice.codec {
            Codec::Av1 => "vaav1dec".to_string(),
            Codec::Hevc => "vah265dec".to_string(),
            Codec::H264 => "vah264dec".to_string(),
        }
    } else {
        if args.choice.codec != Codec::H264 {
            bail!("software RX fallback only supports H.264");
        }
        sw_decoder_element(args.threads)?
    };

    let pipeline_str = format!(
        "appsrc name=src ! {parse} ! {dec} ! waylandsink fullscreen=true sync=false"
    );
    tracing::info!("linux RX pipeline: {pipeline_str}");
    let pipeline = gst::parse::launch(&pipeline_str)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("expected GstPipeline"))?;

    let appsrc = get_appsrc(&pipeline, args.choice.codec)?;
    let (_tx, rx) = mpsc::channel(1);
    run_ipc_pipeline_loop(&args.socket, pipeline, None, Some(appsrc), rx, None).await
}
