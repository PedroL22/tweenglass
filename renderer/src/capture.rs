// SPDX-License-Identifier: GPL-3.0-or-later
//! PipeWire window capture: negotiate BGRx/BGRA video (linear dma-buf first,
//! shared memory as the fallback), receive frames, drop repeats, and measure
//! the cadence (delivered vs unique fps).

use anyhow::{Context, Result};
use pipewire as pw;
use pw::{properties::properties, spa};
use spa::pod::Pod;
use crate::present::Source;
use std::cell::{Cell, RefCell};
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Bytes hashed per frame to spot duplicates (cursor/UI damage with no new content).
const HASH_SAMPLES: usize = 4096;

/// Where captured frames go (the presenter), plus its own numbers for the stats line.
pub trait FrameSink {
    /// A frame with new content (BGRx/BGRA). Returns once the source buffer is
    /// no longer needed, so it can go back to PipeWire.
    /// Returns false when a dma-buf frame repeated the previous one.
    fn frame(&self, width: u32, height: u32, src: Source, arrived: Instant) -> Result<bool>;
    /// Whether the presenting GPU can import dma-bufs.
    fn dmabuf_import(&self) -> bool;
    /// The stream renegotiated: drop anything cached per buffer.
    fn forget_buffers(&self);
    fn stats(&self) -> serde_json::Value;
}

#[derive(Default)]
struct Stats {
    format: Option<(u32, u32, String)>,
    arrivals: Vec<Instant>,
    unique: Vec<Instant>,
    last_hash: Option<u64>,
    dups: u64,
    data_type: Option<String>,
    hash_us: u64,
    upload_errors: u64,
}

impl Stats {
    fn window(ts: &[Instant], now: Instant, secs: f64) -> Vec<Instant> {
        ts.iter().copied().filter(|t| now.duration_since(*t).as_secs_f64() <= secs).collect()
    }

    fn report(&mut self) -> serde_json::Value {
        let now = Instant::now();
        let recent = Self::window(&self.arrivals, now, 2.0);
        let unique = Self::window(&self.unique, now, 2.0);
        let mut gaps: Vec<f64> = recent.windows(2).map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0).collect();
        gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let pct = |p: f64| gaps.get(((gaps.len() as f64 - 1.0) * p).round() as usize).copied();
        // keep the history bounded
        let keep = |v: &mut Vec<Instant>| {
            let cut = v.iter().position(|t| now.duration_since(*t) < Duration::from_secs(5)).unwrap_or(v.len());
            v.drain(..cut);
        };
        keep(&mut self.arrivals);
        keep(&mut self.unique);
        let in_last_second = |v: &[Instant]| v.iter().filter(|t| now.duration_since(**t) <= Duration::from_secs(1)).count();
        serde_json::json!({
            "type": "stats",
            "capture_1s": in_last_second(&recent),
            "unique_1s": in_last_second(&unique),
            "capture": recent.len() as f64 / 2.0,
            "unique": unique.len() as f64 / 2.0,
            "interval_ms_median": pct(0.5),
            "interval_ms_p95": pct(0.95),
            "dups_total": self.dups,
            "size": self.format.as_ref().map(|f| [f.0, f.1]),
            "format": self.format.as_ref().map(|f| f.2.clone()),
            "memory": self.data_type,
            "hash_ms": self.hash_us as f64 / 1000.0,
            "upload_errors": self.upload_errors,
        })
    }
}

fn sample_hash(bytes: &[u8]) -> u64 {
    // FNV-1a over evenly spaced bytes: cheap, and enough to spot repeats.
    let step = (bytes.len() / HASH_SAMPLES).max(1);
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes.iter().step_by(step) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

const DRM_FORMAT_MOD_LINEAR: i64 = 0;

/// EnumFormat params: a linear dma-buf variant first when `dmabuf` (the
/// presenting dGPU can't read the iGPU's tiled layouts), then plain shared
/// memory, which KWin picks when it can't do the former.
fn format_params(dmabuf: bool) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if dmabuf {
        out.push(format_param(true));
    }
    out.push(format_param(false));
    out
}

fn format_param(dmabuf: bool) -> Vec<u8> {
    use pw::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use pw::spa::param::video::VideoFormat;
    let mut obj = pw::spa::pod::object!(
        pw::spa::utils::SpaTypes::ObjectParamFormat,
        pw::spa::param::ParamType::EnumFormat,
        pw::spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        pw::spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        pw::spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA
        ),
        pw::spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            pw::spa::utils::Rectangle { width: 1920, height: 1080 },
            pw::spa::utils::Rectangle { width: 1, height: 1 },
            pw::spa::utils::Rectangle { width: 8192, height: 8192 }
        ),
        // Window casts are damage-driven: framerate 0/1, with a max-framerate.
        pw::spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            pw::spa::utils::Fraction { num: 0, denom: 1 },
            pw::spa::utils::Fraction { num: 0, denom: 1 },
            pw::spa::utils::Fraction { num: 1000, denom: 1 }
        ),
    );
    if dmabuf {
        obj.properties.push(pw::spa::pod::Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: pw::spa::pod::PropertyFlags::MANDATORY,
            value: pw::spa::pod::Value::Long(DRM_FORMAT_MOD_LINEAR),
        });
    }
    serialize(pw::spa::pod::Value::Object(obj))
}

fn serialize(value: pw::spa::pod::Value) -> Vec<u8> {
    pw::spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &value)
        .expect("serialize pod")
        .0
        .into_inner()
}

/// ParamBuffers asking for the buffer kind that matches the negotiated format.
fn buffers_param(dmabuf: bool) -> Vec<u8> {
    let types = if dmabuf {
        1 << pw::spa::sys::SPA_DATA_DmaBuf
    } else {
        (1 << pw::spa::sys::SPA_DATA_MemFd) | (1 << pw::spa::sys::SPA_DATA_MemPtr)
    };
    serialize(pw::spa::pod::Value::Object(pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: pw::spa::param::ParamType::Buffers.as_raw(),
        properties: vec![pw::spa::pod::Property {
            key: pw::spa::sys::SPA_PARAM_BUFFERS_dataType,
            flags: pw::spa::pod::PropertyFlags::empty(),
            value: pw::spa::pod::Value::Int(types as i32),
        }],
    }))
}

pub fn run(
    fd: Option<OwnedFd>,
    target: Option<String>,
    seconds: f64,
    sink: Option<Rc<dyn FrameSink>>,
    allow_dmabuf: bool,
    quit: Arc<AtomicBool>,
) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).context("pipewire main loop")?;
    let context = pw::context::ContextRc::new(&mainloop, None).context("pipewire context")?;
    let core = match fd {
        Some(fd) => context.connect_fd_rc(fd, None).context("connect to the portal's PipeWire remote")?,
        None => context.connect_rc(None).context("connect to PipeWire")?,
    };

    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        // never silently fall back to another source (e.g. the webcam)
        "node.dont-fallback" => "true",
        "node.dont-reconnect" => "true",
    };
    if let Some(t) = &target {
        props.insert("target.object", t.as_str());
    }
    let stream = pw::stream::StreamBox::new(&core, "tweenglass-renderer", props).context("create stream")?;

    let stats = Rc::new(RefCell::new(Stats::default()));
    let s_param = stats.clone();
    let s_proc = stats.clone();
    let sink_proc = sink.clone();
    let sink_param = sink.clone();
    let use_dmabuf = allow_dmabuf && sink.as_ref().is_some_and(|s| s.dmabuf_import());
    let dmabuf_failed = Rc::new(Cell::new(false));
    let failed_proc = dmabuf_failed.clone();

    let _listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(|_, _, old, new| eprintln!("[renderer] stream state {old:?} -> {new:?}"))
        .param_changed(move |stream, _, id, param| {
            let Some(param) = param else { return };
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let mut info = pw::spa::param::video::VideoInfoRaw::default();
            if info.parse(param).is_ok() {
                let size = info.size();
                let fmt = format!("{:?}", info.format());
                let dmabuf = info.flags().bits() & pw::spa::sys::SPA_VIDEO_FLAG_MODIFIER != 0;
                eprintln!(
                    "[renderer] format {fmt} {}x{} max-framerate {}/{} {}",
                    size.width,
                    size.height,
                    info.max_framerate().num,
                    info.max_framerate().denom,
                    if dmabuf { format!("dma-buf modifier {:#x}", info.modifier()) } else { "shared memory".into() }
                );
                s_param.borrow_mut().format = Some((size.width, size.height, fmt));
                println!("{}", serde_json::json!({"type": "format", "width": size.width, "height": size.height, "dmabuf": dmabuf}));
                // New buffers are coming: forget the old ones' imports.
                if let Some(sink) = &sink_param {
                    sink.forget_buffers();
                }
                let buffers = buffers_param(dmabuf);
                if let Some(pod) = Pod::from_bytes(&buffers) {
                    if let Err(e) = stream.update_params(&mut [pod]) {
                        eprintln!("[renderer] buffer params: {e}");
                    }
                }
            }
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let now = Instant::now();
            let datas = buffer.datas_mut();
            let Some(d) = datas.first_mut() else { return };
            let mut st = s_proc.borrow_mut();
            st.data_type = Some(format!("{:?}", d.type_()));
            let size = d.chunk().size() as usize;
            let chunk_stride = d.chunk().stride();
            st.arrivals.push(now);
            let Some((w, hgt, _)) = st.format.as_ref().map(|f| (f.0, f.1, ())) else { return };
            let stride = match chunk_stride {
                s if s > 0 => s as u32,
                _ => w * 4,
            };
            let is_dmabuf = d.type_() == pw::spa::buffer::DataType::DmaBuf;
            let offset = d.chunk().offset();
            let fd = d.fd();
            if size == 0 && !is_dmabuf {
                return; // metadata-only buffer (e.g. cursor update)
            }
            // Duplicates (same content, e.g. cursor/UI damage) never reach the
            // presenter: lsfg-vk would "interpolate" between identical frames.
            // Shared memory is hashed here; dma-buf frames are sampled by the
            // GPU during the upload (CPU reads of a dma-buf cost ~9 ms).
            let t_hash = Instant::now();
            if !is_dmabuf {
                let hash = d.data().map(|b| sample_hash(&b[..size.min(b.len())]));
                st.hash_us = t_hash.elapsed().as_micros() as u64;
                if hash.is_some() && st.last_hash == hash {
                    st.dups += 1;
                    return;
                }
                st.last_hash = hash;
            }
            let Some(sink) = sink_proc.as_ref() else {
                st.unique.push(now);
                return;
            };
            drop(st);
            let result = if is_dmabuf {
                sink.frame(w, hgt, Source::DmaBuf { fd, offset, stride }, now)
            } else {
                match d.data() {
                    Some(bytes) => sink.frame(w, hgt, Source::Shm { bytes: &bytes[..size.min(bytes.len())], stride }, now),
                    None => Ok(true),
                }
            };
            let mut st = s_proc.borrow_mut();
            match &result {
                Ok(true) => st.unique.push(now),
                Ok(false) => st.dups += 1,
                Err(_) => {}
            }
            drop(st);
            if let Err(e) = result {
                s_proc.borrow_mut().upload_errors += 1;
                if is_dmabuf && !failed_proc.get() {
                    // The GPU can't take KWin's buffers: renegotiate shared memory.
                    failed_proc.set(true);
                    eprintln!("[renderer] dma-buf frame failed ({e:#}); switching to shared memory");
                    let shm = format_param(false);
                    if let Some(pod) = Pod::from_bytes(&shm) {
                        let _ = stream.update_params(&mut [pod]);
                    }
                } else {
                    eprintln!("[renderer] frame upload failed: {e:#}");
                }
            }
        })
        .register()
        .context("register stream listener")?;

    let values = format_params(use_dmabuf);
    let mut params: Vec<&Pod> = values.iter().map(|v| Pod::from_bytes(v).context("format pod")).collect::<Result<_>>()?;
    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .context("connect stream")?;

    // Every 100 ms: honour a quit request; once a second: report. Quit after
    // --seconds if given.
    let started = Instant::now();
    let ml = mainloop.clone();
    let s_tick = stats.clone();
    let sink_tick = sink.clone();
    let ticks = Cell::new(0u32);
    let timer = mainloop.loop_().add_timer(move |_| {
        if quit.load(Ordering::Relaxed) {
            ml.quit();
            return;
        }
        ticks.set(ticks.get() + 1);
        if ticks.get() % 10 != 0 {
            return;
        }
        let mut line = s_tick.borrow_mut().report();
        if let (Some(sink), Some(obj)) = (sink_tick.as_ref(), line.as_object_mut()) {
            if let Some(extra) = sink.stats().as_object() {
                obj.extend(extra.clone());
            }
        }
        println!("{line}");
        if seconds > 0.0 && started.elapsed().as_secs_f64() >= seconds {
            ml.quit();
        }
    });
    timer
        .update_timer(Some(Duration::from_millis(100)), Some(Duration::from_millis(100)))
        .into_sync_result()
        .context("arm stats timer")?;

    mainloop.run();
    Ok(())
}
