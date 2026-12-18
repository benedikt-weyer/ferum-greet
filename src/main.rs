//! ferum-greet: a GPU-rendered login manager greeter for greetd.
//!
//! Renders directly to a KMS/DRM scanout buffer with wgpu (no Wayland/X11
//! compositor involved) and reads keyboard input straight from evdev.

mod app;
mod background;
mod config;
mod drm_backend;
mod greetd_client;
mod input;
mod keymap;
mod power;
mod renderer;
mod session;
mod text_field;
mod vt;

use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::Result;

use app::Outcome;
use config::Config;
use drm_backend::DrmBackend;
use input::{InputControl, InputEvent};
use renderer::{Gpu, Renderer};
use vt::Vt;

/// How often the screens are redrawn with no input, so the clock (if any)
/// stays fresh.
const HEARTBEAT: Duration = Duration::from_secs(30);
/// How often the active VT is checked, to notice being switched away from
/// (by `chvt` or the like) and back to.
const VT_POLL: Duration = Duration::from_millis(250);
/// How long a switch we asked for may take before we assume the kernel
/// refused it and take the displays and input back.
const VT_SWITCH_TIMEOUT: Duration = Duration::from_secs(2);

/// How long to wait for every connected display to report its modes before
/// starting on just the ones that already have them.
const DISPLAY_SETTLE: Duration = Duration::from_secs(10);

/// Delay between attempts to open the displays.
const DISPLAY_RETRY: Duration = Duration::from_millis(500);

fn main() -> std::process::ExitCode {
    let config_path = std::env::args()
        .nth(1)
        .filter(|a| a == "--config")
        .and_then(|_| std::env::args().nth(2))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(config::DEFAULT_CONFIG_PATH));
    let cfg = Config::load(&config_path);

    // greetd runs the greeter attached to its VT, like it would a TUI
    // greeter - our stderr ends up on that VT, not in the systemd journal.
    // Log to a file next to the other state we keep instead, so `journalctl
    // -u greetd` isn't the only way to see what happened.
    init_logging(&cfg.state_dir.join("ferum-greet.log"));

    match run(cfg) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            log::error!("fatal: {err:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn init_logging(log_file: &std::path::Path) {
    let builder_with_env =
        || env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));

    if let Some(parent) = log_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::OpenOptions::new().create(true).append(true).open(log_file) {
        Ok(file) => builder_with_env()
            .target(env_logger::Target::Pipe(Box::new(file)))
            .init(),
        Err(err) => {
            builder_with_env().init();
            log::warn!(
                "could not open log file {} ({err}), logging to stderr instead",
                log_file.display()
            );
        }
    }
}

/// Everything needed to draw and present one connected display: its own
/// wgpu render target (outputs can have different resolutions) and
/// background texture, matched by index to a `DrmBackend` output.
struct OutputSurface {
    renderer: Renderer,
    background_tex: renderer::BackgroundTexture,
}

fn run(cfg: Config) -> Result<()> {
    let vt = match Vt::from_stdio() {
        Ok(vt) => {
            log::info!("running on VT {}", vt.number());
            Some(vt)
        }
        Err(err) => {
            log::warn!("VT switching disabled: {err}");
            None
        }
    };
    // greetd restarts the greeter on its VT as soon as a session ends, even
    // while another VT is in front (with `terminal.switch = false` it doesn't
    // switch there either). Taking the displays and keyboards right away
    // would then freeze the console someone is using, so only start once
    // our VT is actually shown.
    let mut drm = open_displays(&cfg.drm_device, vt.as_ref());
    let gpu = Gpu::new()?;

    let mut surfaces = Vec::with_capacity(drm.output_count());
    for idx in 0..drm.output_count() {
        let (width, height) = (drm.width(idx), drm.height(idx));
        log::info!("display {idx}: {width}x{height} @ {}Hz", drm.refresh_hz(idx));

        let renderer = Renderer::new(&gpu, width, height);
        let bg_image = background::load(&cfg.background, width, height)?;
        let background_tex = renderer.upload_background(&gpu, width, height, bg_image.as_raw());
        surfaces.push(OutputSurface { renderer, background_tex });
    }

    let mut app = app::App::new(cfg);

    // Cursor position, tracked in output 0's pixel space and scaled to each
    // output's own resolution when drawing (see below) so a mirrored setup
    // shows the pointer at the same relative spot everywhere. `None` until
    // a pointer device actually reports motion, so a mouseless greeter
    // never draws or hit-tests a cursor at all.
    let (ref_w, ref_h) = (drm.width(0) as f32, drm.height(0) as f32);
    let mut cursor: Option<(f32, f32)> = None;

    let control = Arc::new(InputControl::default());
    let (tx, rx) = mpsc::channel::<InputEvent>();
    input::spawn_keyboard_readers(tx.clone(), &control);
    input::spawn_pointer_readers(tx, &control);

    // Whether another VT is in front: the displays and input devices are
    // then left to it, and nothing is drawn.
    let mut away = false;
    let mut warned_reacquire = false;
    // A switch we asked for that hasn't happened yet. VT_ACTIVATE only
    // queues it, so until then our own VT still reads as active and must
    // not be mistaken for having been switched back to.
    let mut switching: Option<(u16, Instant)> = None;

    // Render once immediately so the screens aren't blank while waiting for
    // the first keypress, then redraw after input plus a slow heartbeat. The
    // same App state drives every output, so all monitors mirror the same UI.
    let mut redraw = true;
    let mut last_draw = Instant::now();
    loop {
        if let Some(vt) = &vt {
            let active = vt.active();
            if let Some((target, since)) = switching
                && (active == Some(target) || since.elapsed() >= VT_SWITCH_TIMEOUT)
            {
                if active != Some(target) {
                    log::warn!("switch to VT {target} didn't happen");
                }
                switching = None;
            }
            match active {
                _ if switching.is_some() => {}
                Some(active) if active != vt.number() && !away => {
                    log::info!("VT {active} is in front, releasing displays and input");
                    step_away(&drm, &control);
                    away = true;
                }
                Some(active) if active == vt.number() && away => match drm.acquire_master() {
                    Ok(()) => {
                        log::info!("back on VT {active}, taking displays and input back");
                        control.resume();
                        away = false;
                        warned_reacquire = false;
                        redraw = true;
                    }
                    // Someone still holds master; retried on the next poll.
                    Err(err) if !warned_reacquire => {
                        log::warn!("{err:#}, retrying");
                        warned_reacquire = true;
                    }
                    Err(_) => {}
                },
                _ => {}
            }
        }

        if !away && (redraw || last_draw.elapsed() >= HEARTBEAT) {
            for (idx, surface) in surfaces.iter_mut().enumerate() {
                let (out_w, out_h) = (surface.renderer.width() as f32, surface.renderer.height() as f32);
                let out_cursor = cursor.map(|(x, y)| (x / ref_w * out_w, y / ref_h * out_h));
                let (panels, labels) = app.draw(&gpu, &mut surface.renderer, out_cursor);
                let frame = surface
                    .renderer
                    .render_frame(&gpu, &surface.background_tex, &panels, &labels)?;
                drm.present(idx, &frame.data, frame.bytes_per_row)?;
            }
            redraw = false;
            last_draw = Instant::now();
        }

        let timeout = if vt.is_some() { VT_POLL } else { HEARTBEAT };
        match rx.recv_timeout(timeout) {
            Ok(event) => {
                // Drain any additional buffered events so fast typing/mouse
                // motion doesn't cause one redraw per queued event.
                let mut pending = vec![event];
                while let Ok(event) = rx.try_recv() {
                    pending.push(event);
                }
                for event in pending {
                    // Queued before we stepped away; not meant for us now.
                    if away {
                        continue;
                    }
                    redraw = true;
                    match event {
                        InputEvent::Key(key) => {
                            if let Outcome::Exit = app.handle_key(key) {
                                return Ok(());
                            }
                        }
                        InputEvent::MouseMove { dx, dy } => {
                            let (x, y) = cursor.get_or_insert((ref_w / 2.0, ref_h / 2.0));
                            *x = (*x + dx).clamp(0.0, ref_w);
                            *y = (*y + dy).clamp(0.0, ref_h);
                        }
                        InputEvent::MouseButton { pressed: true } => {
                            if let Some((x, y)) = cursor {
                                app.handle_click(x, y, ref_w, ref_h);
                            }
                        }
                        InputEvent::MouseButton { pressed: false } => {}
                        InputEvent::SwitchVt(target) => {
                            let Some(vt) = &vt else { continue };
                            if target == vt.number() {
                                continue;
                            }
                            log::info!("switching to VT {target}");
                            // Hand everything over first, so the target VT
                            // can draw and read the keyboard as soon as it's
                            // in front.
                            step_away(&drm, &control);
                            away = true;
                            match vt.activate(target) {
                                Ok(()) => switching = Some((target, Instant::now())),
                                // Still in front: the next poll takes the
                                // displays and input back.
                                Err(err) => log::warn!("could not switch to VT {target}: {err}"),
                            }
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("all input threads exited unexpectedly");
            }
        }
    }
}

/// Opens the displays, retrying until it works instead of exiting: right
/// after boot the GPU driver may still be probing, and a greeter that exits
/// makes greetd restart it until systemd's start limit stops it for good,
/// leaving only a text console. For the first `DISPLAY_SETTLE` every
/// connected display must report its modes; after that the greeter starts on
/// whichever displays are ready, and keeps retrying while there are none.
fn open_displays(device: &str, vt: Option<&Vt>) -> DrmBackend {
    let start = Instant::now();
    let mut last_error = String::new();
    loop {
        if let Some(vt) = vt {
            wait_until_active(vt);
        }
        let wait_for_modes = start.elapsed() < DISPLAY_SETTLE;
        match DrmBackend::open(device, wait_for_modes) {
            Ok(drm) => {
                if !last_error.is_empty() {
                    log::info!("displays ready after {:.1}s", start.elapsed().as_secs_f32());
                }
                return drm;
            }
            Err(err) => {
                // Log each distinct error once, not every retry.
                let err = format!("{err:#}");
                if err != last_error {
                    log::warn!("could not open displays ({err}), retrying");
                    last_error = err;
                }
            }
        }
        std::thread::sleep(DISPLAY_RETRY);
    }
}

/// Blocks until `vt` is the VT in front (or its state can't be read).
fn wait_until_active(vt: &Vt) {
    let mut logged = false;
    loop {
        match vt.active() {
            Some(active) if active != vt.number() => {
                if !logged {
                    log::info!("VT {active} is in front, waiting for VT {} before starting", vt.number());
                    logged = true;
                }
                std::thread::sleep(VT_POLL);
            }
            _ => return,
        }
    }
}

/// Lets go of the displays and input devices for another VT.
fn step_away(drm: &DrmBackend, control: &InputControl) {
    control.pause();
    drm.release_master();
}
