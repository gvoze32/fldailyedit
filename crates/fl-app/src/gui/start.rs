//! Which graphics to start with, and what to try after a start that failed.

use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::PathBuf;

use eframe::wgpu::DeviceType;

/// The graphics to start with, in the order they are tried. No Vulkan: a PC
/// where only Vulkan works is rare, and it loads the Vulkan parts of game
/// overlays and recorders into the app, which can crash it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Graphics {
    /// DirectX 12 on Windows, wgpu's own choice elsewhere.
    Default,
    /// For older graphics cards without DirectX 12.
    OpenGl,
    /// Last: the software renderer that comes with Windows 10. Works without a
    /// fitting graphics card, but scrolling can be slow.
    Cpu,
}

impl Graphics {
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Default, Self::OpenGl, Self::Cpu]
            .into_iter()
            .find(|g| g.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "dx12",
            Self::OpenGl => "glow",
            Self::Cpu => "cpu",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default if cfg!(windows) => "DirectX 12",
            Self::Default => "Default graphics",
            Self::OpenGl => "OpenGL",
            Self::Cpu => "CPU",
        }
    }

    /// What to try when this one can't start.
    pub fn next(self) -> Option<Self> {
        match self {
            Self::Default => Some(Self::OpenGl),
            Self::OpenGl => Some(Self::Cpu),
            Self::Cpu => None,
        }
    }

    /// Order to pick a graphics card in, lowest first; `None` never picks it.
    /// An editor needs no gaming GPU, so the power-saving one goes first.
    pub fn rank(self, device: DeviceType) -> Option<u8> {
        match (self == Self::Cpu, device) {
            (true, DeviceType::Cpu) => Some(0),
            (true, _) | (false, DeviceType::Cpu) => None,
            (false, DeviceType::IntegratedGpu) => Some(0),
            (false, DeviceType::DiscreteGpu) => Some(1),
            (false, _) => Some(2),
        }
    }
}

/// How the last start went.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LastStart {
    Worked(Graphics),
    /// The app was gone before its window was up, e.g. a graphics driver crash.
    Unfinished(Graphics),
}

/// A small file that says which graphics are being started. A crash in a
/// graphics driver ends the app on the spot, so only the next start can tell.
/// The file stays locked during the start: a second window opened meanwhile
/// doesn't take it for a crash. Once the default works there is no file.
pub struct StartRecord {
    file: File,
    path: PathBuf,
    graphics: Graphics,
}

impl StartRecord {
    /// `None` when another window is starting or the file can't be used.
    pub fn open(path: PathBuf) -> Option<(Self, Option<LastStart>)> {
        std::fs::create_dir_all(path.parent()?).ok()?;
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .ok()?;
        file.try_lock().ok()?;
        let mut text = String::new();
        // Not our text: the same as no record.
        let _ = file.read_to_string(&mut text);
        Some((
            Self {
                file,
                path,
                graphics: Graphics::Default,
            },
            parse(&text),
        ))
    }

    pub fn begin(&mut self, graphics: Graphics) {
        self.graphics = graphics;
        self.write("starting");
    }

    /// The window is up: start with these graphics next time too.
    pub fn worked(mut self) {
        if self.graphics == Graphics::Default {
            self.clear()
        } else {
            self.write("worked")
        }
    }

    /// The next start begins with the default again.
    pub fn clear(self) {
        drop(self.file);
        let _ = std::fs::remove_file(self.path);
    }

    fn write(&mut self, state: &str) {
        let text = format!(
            "{} {} {state}\n",
            env!("CARGO_PKG_VERSION"),
            self.graphics.name()
        );
        let _ = self
            .file
            .set_len(0)
            .and_then(|()| self.file.rewind())
            .and_then(|()| self.file.write_all(text.as_bytes()))
            .and_then(|()| self.file.sync_data());
    }
}

/// A record of another version doesn't count, so an update tries the default again.
fn parse(text: &str) -> Option<LastStart> {
    let mut words = text.split_whitespace();
    if words.next()? != env!("CARGO_PKG_VERSION") {
        return None;
    }
    let graphics = Graphics::from_name(words.next()?)?;
    match words.next()? {
        "worked" => Some(LastStart::Worked(graphics)),
        "starting" => Some(LastStart::Unfinished(graphics)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("fldailyedit-start-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn failed_start_tries_opengl_then_the_cpu() {
        assert_eq!(Graphics::Default.next(), Some(Graphics::OpenGl));
        assert_eq!(Graphics::OpenGl.next(), Some(Graphics::Cpu));
        assert_eq!(Graphics::Cpu.next(), None);
        assert_eq!(Graphics::from_name("glow"), Some(Graphics::OpenGl));
        assert_eq!(Graphics::from_name("vulkan"), None);
    }

    #[test]
    fn software_renderer_is_only_for_the_cpu_step() {
        assert_eq!(Graphics::Default.rank(DeviceType::Cpu), None);
        assert!(
            Graphics::Default.rank(DeviceType::IntegratedGpu)
                < Graphics::Default.rank(DeviceType::DiscreteGpu)
        );
        assert_eq!(Graphics::Cpu.rank(DeviceType::DiscreteGpu), None);
        assert!(Graphics::Cpu.rank(DeviceType::Cpu).is_some());
    }

    #[test]
    fn a_crash_and_the_graphics_that_worked_are_remembered() {
        let path = temp("remember");
        let (mut record, last) = StartRecord::open(path.clone()).unwrap();
        assert_eq!(last, None);
        record.begin(Graphics::Default);
        // Another window opened during the start sees no crash.
        assert!(StartRecord::open(path.clone()).is_none());
        drop(record);

        let (mut record, last) = StartRecord::open(path.clone()).unwrap();
        assert_eq!(last, Some(LastStart::Unfinished(Graphics::Default)));
        record.begin(Graphics::OpenGl);
        record.worked();

        let (mut record, last) = StartRecord::open(path.clone()).unwrap();
        assert_eq!(last, Some(LastStart::Worked(Graphics::OpenGl)));
        record.begin(Graphics::Default);
        record.worked();
        assert!(!path.exists());
    }

    #[test]
    fn a_record_of_another_version_or_garbage_is_ignored() {
        assert_eq!(parse("0.0.1 glow worked"), None);
        assert_eq!(parse(""), None);
        assert_eq!(
            parse(&format!("{} vulkan worked", env!("CARGO_PKG_VERSION"))),
            None
        );
    }
}
