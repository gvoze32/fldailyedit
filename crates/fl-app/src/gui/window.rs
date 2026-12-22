//! Opening the window, whatever the PC's graphics can do.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use eframe::Renderer;
use eframe::egui::{self, Ui};
use eframe::egui_wgpu::WgpuSetup;
use eframe::wgpu::Backends;

use super::start::{Graphics, LastStart, StartRecord};
use super::{App, Services, theme};

/// Graphics to use: `dx12`, `glow` (OpenGL) or `cpu`. Set by hand, only that
/// one is tried. Also how a failed start hands over to the next one.
const GRAPHICS_VAR: &str = "FLDAILYEDIT_RENDERER";
/// Errors of the tries before this one; set only by a failed start.
const ERRORS_VAR: &str = "FLDAILYEDIT_START_ERRORS";
/// In the state folder.
const RECORD_FILE: &str = "start";
/// Frames to draw before the start counts as done: a driver can still crash
/// on the first ones.
const START_FRAMES: u32 = 3;

/// Open the window and run until it closes. A start that fails before the
/// window is up is tried again with the next graphics, in a new process
/// because the event loop can't be created twice; that returns `Ok` too.
/// `Err` is the message for the user.
///
/// Call it before starting any thread: it changes the environment.
pub fn run(services: Services) -> Result<(), String> {
    let chosen = std::env::var(GRAPHICS_VAR)
        .ok()
        .and_then(|name| Graphics::from_name(&name));
    let mut earlier = std::env::var(ERRORS_VAR).ok();
    let by_hand = chosen.is_some() && earlier.is_none();
    if earlier.is_some() {
        // "Update and restart" passes the environment on, and the new version
        // should try the default again.
        // SAFETY: called before any other thread exists.
        unsafe {
            std::env::remove_var(GRAPHICS_VAR);
            std::env::remove_var(ERRORS_VAR);
        }
    }

    let path = (!by_hand).then(|| services.env.state_dir.join(RECORD_FILE));
    let (mut record, last) = path.and_then(StartRecord::open).unzip();
    let graphics = match (chosen, last.flatten()) {
        (Some(graphics), _) | (None, Some(LastStart::Worked(graphics))) => graphics,
        (None, Some(LastStart::Unfinished(graphics))) => {
            earlier = Some(format!(
                "{}: the last start didn't finish",
                graphics.label()
            ));
            graphics.next().unwrap_or(Graphics::Default)
        }
        (None, None) => Graphics::Default,
    };
    if let Some(record) = &mut record {
        record.begin(graphics);
    }

    let start = Arc::new(Start {
        done: AtomicBool::new(false),
        record: Mutex::new(record),
    });
    let Err(error) = open(services, graphics, start.clone()) else {
        // Closed before the start counted as done: it worked all the same.
        start.finish();
        return Ok(());
    };
    let error = format!("{}: {error}", graphics.label());
    eprintln!("{error}");
    if let Some(record) = start.take_record() {
        record.clear();
    }

    if start.done.load(Ordering::Relaxed) {
        return Err(format!(
            "The app ran into a problem and has to close.\n\n{error}"
        ));
    }
    let errors = earlier.map_or(error.clone(), |e| format!("{e}\n\n{error}"));
    if !by_hand
        && graphics
            .next()
            .is_some_and(|next| restart_with(next, &errors))
    {
        return Ok(());
    }
    Err(format!(
        "The app could not open its window. Updating the graphics driver often fixes this.\n\n{errors}"
    ))
}

/// The start in progress.
struct Start {
    done: AtomicBool,
    record: Mutex<Option<StartRecord>>,
}

impl Start {
    fn take_record(&self) -> Option<StartRecord> {
        self.record
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn finish(&self) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(record) = self.take_record() {
            record.worked();
        }
    }
}

/// The app, plus noticing when its window is up.
struct Window {
    app: App,
    start: Arc<Start>,
    frames: u32,
}

impl eframe::App for Window {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.app.logic(ctx, frame);
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        if self.frames <= START_FRAMES {
            if self.frames == START_FRAMES {
                self.start.finish();
            }
            self.frames += 1;
            ui.ctx().request_repaint();
        }
        self.app.ui(ui, frame);
    }
}

/// Runs the window until it closes. Panics come back as errors.
fn open(services: Services, graphics: Graphics, start: Arc<Start>) -> Result<(), String> {
    let panic_text = Arc::new(Mutex::new(String::new()));
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new({
        let panic_text = panic_text.clone();
        move |info| {
            if let Ok(mut text) = panic_text.lock() {
                *text = info.to_string();
            }
            default_hook(info);
        }
    }));

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("FL Daily Edit")
        .with_inner_size([780.0, 780.0])
        .with_min_inner_size([640.0, 540.0]);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon.png")) {
        viewport = viewport.with_icon(icon);
    }
    let renderer = if graphics == Graphics::OpenGl {
        Renderer::Glow
    } else {
        Renderer::Wgpu
    };
    let mut options = eframe::NativeOptions {
        viewport,
        renderer,
        ..Default::default()
    };
    if let WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        setup.native_adapter_selector = Some(Arc::new(move |adapters, surface| {
            adapters
                .iter()
                .filter(|a| surface.is_none_or(|s| a.is_surface_supported(s)))
                .filter_map(|a| Some((graphics.rank(a.get_info().device_type)?, a)))
                .min_by_key(|(rank, _)| *rank)
                .map(|(_, a)| a.clone())
                .ok_or_else(|| "no fitting graphics card found".to_owned())
        }));
        // wgpu would try Vulkan first.
        if cfg!(windows) {
            setup.instance_descriptor.backends = Backends::from_env().unwrap_or(Backends::DX12);
        }
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        eframe::run_native(
            "FL Daily Edit",
            options,
            Box::new(move |cc| {
                theme::apply(&cc.egui_ctx);
                Ok(Box::new(Window {
                    app: App::new(services),
                    start,
                    frames: 0,
                }))
            }),
        )
    }));
    match result {
        Ok(result) => result.map_err(|e| e.to_string()),
        Err(_) => Err(panic_text.lock().map(|t| t.clone()).unwrap_or_default()),
    }
}

/// Starts the app again with other graphics; false when that isn't possible.
fn restart_with(graphics: Graphics, errors: &str) -> bool {
    // An environment variable can't hold a NUL.
    let errors = errors.replace('\0', "");
    std::env::current_exe()
        .and_then(|exe| {
            Command::new(exe)
                .args(std::env::args_os().skip(1))
                .env(GRAPHICS_VAR, graphics.name())
                .env(ERRORS_VAR, errors)
                .spawn()
        })
        .is_ok()
}
